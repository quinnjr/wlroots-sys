//! Which keys a client is still to be told of, and in what order.
//!
//! Every key goes through [`KeyQueue`], and normally leaves it again before
//! wlroots' key signal returns. It stays there while
//!
//! * the handler has not answered yet, as another handler is running. What comes
//!   after it waits behind it, so that the order is kept.
//! * the compositor holds keys back, with [`Runtime::hold_keys`].
//!
//! What has to be right for a client in the end:
//!
//! * It is sent a release for every press, and in between nothing takes it to
//!   have the key down that was not told so. So the release of a queued press
//!   waits too, and any other goes ahead at once: that press was sent. When a
//!   queued press is dropped, its release will be as well ([`KeyQueue::withheld`]).
//! * A surface that is given the focus is told which keys are down, and
//!   [`KeyQueue::unsent`] says which of them it is not to hear of there.
//! * Modifiers are a state, which counts for the keys after it. So a change of
//!   them is queued like a key while there is any ahead of it.

use std::collections::VecDeque;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use crate::runtime::LoopTimer;
use crate::{Runtime, sys};

/// More presses than anybody types ahead. What comes after is dropped.
const MOST_PRESSES: usize = 128;

/// `struct wlr_keyboard_modifiers`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ModifierState {
    pub(crate) depressed: u32,
    pub(crate) latched: u32,
    pub(crate) locked: u32,
    pub(crate) group: u32,
}

impl ModifierState {
    /// # Safety
    ///
    /// `keyboard` must be live.
    pub(crate) unsafe fn of(keyboard: NonNull<sys::wlr_keyboard>) -> Self {
        // SAFETY: the caller guarantees it.
        let raw = unsafe { &(*keyboard.as_ptr()).modifiers };
        Self {
            depressed: raw.depressed,
            latched: raw.latched,
            locked: raw.locked,
            group: raw.group,
        }
    }

    pub(crate) fn to_raw(self) -> sys::wlr_keyboard_modifiers {
        sys::wlr_keyboard_modifiers {
            depressed: self.depressed,
            latched: self.latched,
            locked: self.locked,
            group: self.group,
        }
    }
}

/// A key of one keyboard, by the keyboard's address.
type Key = (usize, u32);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Status {
    /// The handler is yet to be called.
    Waiting,
    /// It is running. `held` says whether keys were held when it was called: the
    /// key that has a handler begin with that is not held itself.
    Handled { held: bool },
    /// It let the key pass.
    Passed { held: bool },
}

#[derive(Debug)]
struct QueuedKey {
    id: u64,
    key: Key,
    pressed: bool,
    time_msec: u32,
    /// A release whose press is not queued any more, or never was. It does not
    /// wait for its turn. Of any other the press is ahead of it in the queue.
    ahead: bool,
    status: Status,
}

#[derive(Debug)]
enum Entry {
    Key(QueuedKey),
    Modifiers(ModifierState),
}

/// What to do next about a client.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Step {
    Key {
        keycode: u32,
        pressed: bool,
        time_msec: u32,
        /// The handler took it. There is something to note, but nothing to send.
        consumed: bool,
    },
    Modifiers(ModifierState),
}

struct Hold {
    until: Instant,
    timer: Option<LoopTimer>,
}

/// See the module docs.
#[derive(Default)]
pub(crate) struct KeyQueue {
    entries: VecDeque<Entry>,
    hold: Option<Hold>,
    /// Keys that are down, of which no client is told: not of the release either.
    withheld: Vec<Key>,
    /// What the modifiers were ahead of `entries`, if there are any.
    before: ModifierState,
    next: u64,
    /// Whether there is a run, without which no key comes and no hold would end.
    running: bool,
}

impl KeyQueue {
    /// A key came. Returns what to call it when the handler is called.
    /// `modifiers` are those that it does not count for yet.
    fn push(
        &mut self,
        key: Key,
        pressed: bool,
        time_msec: u32,
        modifiers: ModifierState,
    ) -> Option<u64> {
        let queued = |entry: &Entry| match entry {
            Entry::Key(queued) if queued.key == key => Some(queued.pressed),
            _ => None,
        };
        // Whether the last that is queued of this key is its press.
        let down = self.entries.iter().rev().find_map(queued) == Some(true);
        let withheld = self.withheld.iter().position(|other| *other == key);
        if let Some(at) = withheld {
            self.withheld.swap_remove(at);
            if !pressed {
                return None;
            }
        }
        if pressed && self.presses() >= MOST_PRESSES {
            self.withheld.push(key);
            return None;
        }
        if self.entries.is_empty() {
            self.before = modifiers;
        }
        self.next += 1;
        self.entries.push_back(Entry::Key(QueuedKey {
            id: self.next,
            key,
            pressed,
            time_msec,
            ahead: !pressed && !down,
            status: Status::Waiting,
        }));
        Some(self.next)
    }

    fn presses(&self) -> usize {
        let press = |entry: &&Entry| matches!(entry, Entry::Key(key) if key.pressed);
        self.entries.iter().filter(press).count()
    }

    /// The modifiers changed. Returns them if that is to be sent now.
    fn push_modifiers(&mut self, modifiers: ModifierState) -> Option<ModifierState> {
        match self.entries.back_mut() {
            None => return Some(modifiers),
            // Nothing was typed with those.
            Some(Entry::Modifiers(last)) => *last = modifiers,
            Some(Entry::Key(_)) => self.entries.push_back(Entry::Modifiers(modifiers)),
        }
        None
    }

    fn position(&self, id: u64) -> Option<usize> {
        let same = |entry: &Entry| matches!(entry, Entry::Key(key) if key.id == id);
        self.entries.iter().position(same)
    }

    /// The handler is about to be called for this key.
    fn begin(&mut self, id: u64) {
        let held = self.hold.is_some();
        if let Some(at) = self.position(id)
            && let Entry::Key(key) = &mut self.entries[at]
        {
            key.status = Status::Handled { held };
        }
    }

    /// The handler answered. Returns what does not have to wait.
    fn answer(&mut self, id: u64, consumed: bool) -> Option<Step> {
        // It may have been dropped since.
        let at = self.position(id)?;
        let Entry::Key(key) = &mut self.entries[at] else {
            return None;
        };
        let held = key.status == Status::Handled { held: true };
        // The client is going to get the press of a release that is not `ahead`,
        // and so gets that too, whatever the handler says.
        if !key.ahead && !(key.pressed && consumed) {
            key.status = Status::Passed { held };
            return None;
        }
        let (name, pressed) = (key.key, key.pressed);
        let step = Step::Key {
            keycode: name.1,
            pressed,
            time_msec: key.time_msec,
            consumed,
        };
        self.entries.remove(at);
        if pressed {
            self.settle_release(at, name, held);
        }
        Some(step)
    }

    /// The press of `name` that was at `at` is no longer queued. If it is
    /// `withheld`, no client is to be told of its release. Otherwise that need not
    /// wait any more.
    fn settle_release(&mut self, at: usize, name: Key, withheld: bool) {
        let release = self
            .entries
            .range(at..)
            .position(|entry| matches!(entry, Entry::Key(key) if key.key == name));
        match release {
            Some(after) if withheld => {
                self.entries.remove(at + after);
            }
            Some(after) => {
                if let Entry::Key(key) = &mut self.entries[at + after] {
                    key.ahead = true;
                }
            }
            None if withheld => self.withheld.push(name),
            None => {}
        }
    }

    /// Take what is next in order, if it need not wait.
    fn next(&mut self) -> Option<Step> {
        let mut press = None;
        let step = match self.entries.front()? {
            Entry::Modifiers(modifiers) => {
                self.before = *modifiers;
                Step::Modifiers(*modifiers)
            }
            Entry::Key(key) => match key.status {
                Status::Passed { held } if !held || self.hold.is_none() => {
                    press = key.pressed.then_some(key.key);
                    Step::Key {
                        keycode: key.key.1,
                        pressed: key.pressed,
                        time_msec: key.time_msec,
                        consumed: false,
                    }
                }
                _ => return None,
            },
        };
        self.entries.pop_front();
        if let Some(name) = press {
            self.settle_release(0, name, false);
        }
        Some(step)
    }

    /// Forget what is queued, and return whether modifiers were among it. If
    /// `keep_current`, the key that the handler is running for is not.
    fn clear(&mut self, keep_current: bool) -> bool {
        let mut modifiers = false;
        let mut kept = VecDeque::new();
        let mut current = None;
        for entry in std::mem::take(&mut self.entries) {
            match entry {
                Entry::Modifiers(_) => modifiers = true,
                Entry::Key(key) if key.ahead => kept.push_back(Entry::Key(key)),
                Entry::Key(key)
                    if keep_current
                        && key.pressed
                        && matches!(key.status, Status::Handled { .. }) =>
                {
                    current = Some(key.key);
                    kept.push_back(Entry::Key(key));
                }
                // Its release, if that came already.
                Entry::Key(key) if !key.pressed && current == Some(key.key) => {
                    current = None;
                    kept.push_back(Entry::Key(key));
                }
                Entry::Key(key) if key.pressed => self.withheld.push(key.key),
                Entry::Key(key) => self.withheld.retain(|other| *other != key.key),
            }
        }
        self.entries = kept;
        modifiers
    }

    /// The keys that a surface is not to be told are down as it gets the focus:
    /// it is sent the press later, or nobody is.
    fn unsent(&self, keyboard: usize) -> Vec<u32> {
        let queued = self.entries.iter().filter_map(|entry| match entry {
            // One that is not held was always told of here.
            Entry::Key(key) if key.status == Status::Handled { held: false } => None,
            Entry::Key(key) => key.pressed.then_some(key.key),
            Entry::Modifiers(_) => None,
        });
        queued
            .chain(self.withheld.iter().copied())
            .filter(|(source, _)| *source == keyboard)
            .map(|(_, keycode)| keycode)
            .collect()
    }

    /// The modifiers that the last key sent had, if they have changed since.
    fn earlier_modifiers(&self) -> Option<ModifierState> {
        let modifiers = |entry: &Entry| matches!(entry, Entry::Modifiers(_));
        self.entries.iter().any(modifiers).then_some(self.before)
    }
}

impl Runtime {
    /// The longest that [`hold_keys`](Runtime::hold_keys) holds keys back.
    pub const MAX_KEY_HOLD: Duration = Duration::from_secs(10);

    /// Hold back the keys that are typed from now on, for something that is about
    /// to have the keyboard focus.
    ///
    /// A menu that is opened with a key takes a moment to appear, and what is
    /// typed in that moment is meant for it and not for the window below. So hold
    /// the keys when you start the menu, and when you have given it the focus,
    /// send them on with [`send_held_keys`](Runtime::send_held_keys):
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use wlr::{KeyEvent, LayerSurfaceId, Runtime};
    ///
    /// struct Compositor {
    ///     runtime: Runtime,
    ///     menu: Option<LayerSurfaceId>,
    /// }
    ///
    /// # fn start_menu() {}
    /// impl wlr::SeatHandler for Compositor {
    ///     fn key(&mut self, event: &KeyEvent<'_>) -> bool {
    ///         const SPACE: u32 = 0x20;
    ///         const ESCAPE: u32 = 0xff1b;
    ///         if !event.pressed() {
    ///             return false;
    ///         }
    ///         if event.modifiers().logo() && event.keysym() == SPACE {
    ///             start_menu();
    ///             // If it is not there by then, what was typed is dropped.
    ///             self.runtime.hold_keys(Duration::from_secs(2));
    ///             return true;
    ///         }
    ///         if event.keysym() == ESCAPE && self.runtime.is_holding_keys() {
    ///             self.runtime.drop_held_keys();
    ///             return true;
    ///         }
    ///         false
    ///     }
    /// }
    ///
    /// impl wlr::ToplevelHandler for Compositor {
    ///     fn layer_surface_mapped(&mut self, id: LayerSurfaceId) {
    ///         if self.menu == Some(id) {
    ///             self.runtime.focus_layer_keyboard(id);
    ///             self.runtime.send_held_keys();
    ///         }
    ///     }
    /// }
    /// ```
    ///
    /// Until then [`SeatHandler::key`](crate::SeatHandler::key) is called for each
    /// key when it is typed, as ever, and one that it consumes is not held. So
    /// shortcuts work. This goes for all keyboards, virtual ones included, and
    /// for an input method that has grabbed the keyboard, which is sent the held
    /// keys as it is others.
    ///
    /// The key whose handler calls this is not held. If the handler does not
    /// consume it, it goes where it would have gone without.
    ///
    /// The release of a key that was pressed before goes to the client at once.
    /// Held keys do not repeat, as clients do that by themselves: one that is still
    /// down when it is sent on begins to repeat then. A window that keeps the focus
    /// goes on repeating what was pressed before and is still down.
    ///
    /// # How it ends
    ///
    /// With [`send_held_keys`](Runtime::send_held_keys) or
    /// [`drop_held_keys`](Runtime::drop_held_keys), or by itself, so that the
    /// keyboard is not dead for good if you forget. Then the held keys are dropped
    /// and never sent to anything:
    ///
    /// * after `limit`, which is [`MAX_KEY_HOLD`](Runtime::MAX_KEY_HOLD) at most
    /// * when the session is locked
    /// * when the seat's current keyboard goes, or one that a held key is from
    /// * when the run ends
    ///
    /// Of more than 128 presses the rest is dropped.
    ///
    /// If keys are held already, they stay so, and `limit` counts from now.
    ///
    /// `None` if there is nothing that could be held, and so nothing is: there is
    /// no seat, no run, or the session is locked.
    ///
    /// Added in 0.20.43.
    pub fn hold_keys(&self, limit: Duration) -> Option<()> {
        self.end_overdue_hold();
        let seat = self.seat_ptr()?;
        if self.is_session_locked() || !self.inner.key_queue.borrow().running {
            return None;
        }
        // A timer of 0 would never fire.
        let limit = limit.clamp(Duration::from_millis(1), Self::MAX_KEY_HOLD);
        let mut queue = self.inner.key_queue.borrow_mut();
        let timer = match queue.hold.take().and_then(|hold| hold.timer) {
            Some(timer) => timer,
            // SAFETY: the seat's display and its loop are live during a run, whose
            // end drops the timer, and `inner` owns that.
            None => unsafe {
                LoopTimer::new(
                    crate::display::event_loop_of((*seat.as_ptr()).display),
                    on_hold_overdue,
                    self.inner_ptr(),
                )?
            },
        };
        timer.arm(i32::try_from(limit.as_millis()).unwrap_or(i32::MAX));
        queue.hold = Some(Hold {
            until: Instant::now() + limit,
            timer: Some(timer),
        });
        Some(())
    }

    /// Whether keys are held back. See [`hold_keys`](Runtime::hold_keys).
    ///
    /// Added in 0.20.43.
    pub fn is_holding_keys(&self) -> bool {
        self.end_overdue_hold();
        self.inner.key_queue.borrow().hold.is_some()
    }

    /// No longer hold keys back, and send those that are held to what has the
    /// keyboard focus now, in the order and with the modifiers that they were typed
    /// with. See [`hold_keys`](Runtime::hold_keys).
    ///
    /// Call this after you have given that the focus. If nothing has it, the keys
    /// are lost.
    ///
    /// Returns how many presses there were. `None` if no keys were held, as when
    /// `limit` has passed.
    ///
    /// Added in 0.20.43.
    pub fn send_held_keys(&self) -> Option<usize> {
        self.end_overdue_hold();
        let (earlier, presses) = {
            let mut queue = self.inner.key_queue.borrow_mut();
            queue.hold.take()?;
            let held = |entry: &&Entry| {
                matches!(entry, Entry::Key(key)
                    if key.pressed && key.status == Status::Passed { held: true })
            };
            let presses = queue.entries.iter().filter(held).count();
            (queue.earlier_modifiers(), presses)
        };
        // An input method that grabbed the keyboard meanwhile was told the newest.
        if let Some(earlier) = earlier {
            self.forward_modifiers(earlier);
        }
        self.send_queued_keys();
        // Another keyboard may have become the seat's.
        let last = {
            let queue = self.inner.key_queue.borrow();
            (earlier.is_some() && queue.entries.is_empty()).then_some(queue.before)
        };
        if last.is_some_and(|last| Some(last) != self.current_modifiers()) {
            self.catch_up_with_modifiers();
        }
        Some(presses)
    }

    /// No longer hold keys back, and forget those that are held. No client is told
    /// of them, nor of their releases. See [`hold_keys`](Runtime::hold_keys).
    ///
    /// Called from the handler of a key, this does not decide about that key. The
    /// handler does.
    ///
    /// Returns how many presses there were. `None` if no keys were held.
    ///
    /// Added in 0.20.43.
    pub fn drop_held_keys(&self) -> Option<usize> {
        self.end_overdue_hold();
        self.inner.key_queue.borrow().hold.as_ref()?;
        Some(self.end_key_hold(true))
    }

    /// End the hold, if there is one, and forget every key that is queued. Unless
    /// `keep_current` that includes the one that a handler is running for.
    fn end_key_hold(&self, keep_current: bool) -> usize {
        let (presses, modifiers) = {
            let mut queue = self.inner.key_queue.borrow_mut();
            queue.hold = None;
            let presses = queue.presses();
            let modifiers = queue.clear(keep_current);
            (presses - queue.presses(), modifiers)
        };
        if modifiers {
            self.catch_up_with_modifiers();
        }
        presses
    }

    /// Drop every key that no client was told of yet.
    pub(crate) fn drop_queued_keys(&self) {
        self.end_key_hold(false);
    }

    fn end_overdue_hold(&self) {
        let overdue = |hold: &Hold| Instant::now() >= hold.until;
        let is_overdue = {
            let queue = self.inner.key_queue.borrow();
            queue.hold.as_ref().is_some_and(overdue)
        };
        if is_overdue {
            self.end_key_hold(false);
        }
    }

    /// A run begins, or ends.
    pub(crate) fn set_keys_running(&self, running: bool) {
        self.end_key_hold(false);
        let mut queue = self.inner.key_queue.borrow_mut();
        queue.entries.clear();
        queue.withheld.clear();
        queue.running = running;
    }

    /// `keyboard` is going, and has released all of its keys.
    pub(crate) fn forget_keys_of(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        let gone = keyboard.as_ptr() as usize;
        // wlroots may have told the seat first.
        let current = self.seat_keyboard().is_none_or(|kb| kb == keyboard);
        let of_it = |entry: &Entry| matches!(entry, Entry::Key(key) if key.key.0 == gone);
        let ends = {
            let queue = self.inner.key_queue.borrow();
            queue.entries.iter().any(of_it) || (current && queue.hold.is_some())
        };
        if ends {
            self.end_key_hold(false);
        }
        let mut queue = self.inner.key_queue.borrow_mut();
        queue.withheld.retain(|key| key.0 != gone);
    }

    /// The seat's keyboard sent a key. Returns what the handler's answer is to be
    /// given with.
    ///
    /// # Safety
    ///
    /// `current` must be live. `source` is the keyboard that it came from.
    pub(crate) unsafe fn queue_key(
        &self,
        source: usize,
        current: NonNull<sys::wlr_keyboard>,
        keycode: u32,
        pressed: bool,
        time_msec: u32,
    ) -> Option<u64> {
        self.end_overdue_hold();
        // SAFETY: the caller guarantees it.
        let modifiers = unsafe { ModifierState::of(current) };
        let mut queue = self.inner.key_queue.borrow_mut();
        queue.push((source, keycode), pressed, time_msec, modifiers)
    }

    /// Call the handler, which returns whether it consumed the key, and send what
    /// need not wait after that.
    pub(crate) fn ask_about_key(&self, id: Option<u64>, handler: impl FnOnce() -> bool) {
        let Some(id) = id else {
            // Whatever it says.
            handler();
            return;
        };
        self.inner.key_queue.borrow_mut().begin(id);
        let consumed = handler();
        let step = self.inner.key_queue.borrow_mut().answer(id, consumed);
        if let Some(step) = step {
            self.forward(step);
        }
        self.send_queued_keys();
    }

    /// The modifiers of the seat's keyboard changed.
    pub(crate) fn queue_modifiers(&self, modifiers: ModifierState) {
        let now = self.inner.key_queue.borrow_mut().push_modifiers(modifiers);
        if let Some(modifiers) = now {
            self.forward_modifiers(modifiers);
        }
    }

    fn send_queued_keys(&self) {
        loop {
            // In a statement of its own, for the borrow to end.
            let step = self.inner.key_queue.borrow_mut().next();
            let Some(step) = step else {
                return;
            };
            self.forward(step);
        }
    }

    fn forward(&self, step: Step) {
        match step {
            Step::Modifiers(modifiers) => self.forward_modifiers(modifiers),
            Step::Key {
                keycode,
                pressed,
                time_msec,
                consumed,
            } => crate::backend::forward_key(self, keycode, pressed, time_msec, consumed),
        }
    }

    fn forward_modifiers(&self, modifiers: ModifierState) {
        crate::backend::forward_modifiers(self, modifiers);
    }

    fn seat_keyboard(&self) -> Option<NonNull<sys::wlr_keyboard>> {
        // SAFETY: the seat is live, and so is its keyboard.
        NonNull::new(unsafe { sys::wlr_seat_get_keyboard(self.seat_ptr()?.as_ptr()) })
    }

    fn current_modifiers(&self) -> Option<ModifierState> {
        // SAFETY: the seat's keyboard is live.
        self.seat_keyboard()
            .map(|keyboard| unsafe { ModifierState::of(keyboard) })
    }

    fn catch_up_with_modifiers(&self) {
        if let Some(modifiers) = self.current_modifiers() {
            self.forward_modifiers(modifiers);
        }
    }

    /// Give `surface` the keyboard focus of `seat`, and tell it which keys are
    /// down, but for those that it is sent later.
    ///
    /// # Safety
    ///
    /// Both must be live.
    pub(crate) unsafe fn notify_keyboard_enter(
        &self,
        seat: NonNull<sys::wlr_seat>,
        surface: *mut sys::wlr_surface,
    ) {
        // SAFETY: the caller guarantees the seat and the surface. The seat's
        // keyboard is live, if there is one, and has as many keycodes as it says.
        unsafe {
            let Some(keyboard) = NonNull::new(sys::wlr_seat_get_keyboard(seat.as_ptr())) else {
                sys::wlr_seat_keyboard_notify_enter(
                    seat.as_ptr(),
                    surface,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                );
                return;
            };
            let (unsent, earlier) = {
                let queue = self.inner.key_queue.borrow();
                let unsent = queue.unsent(keyboard.as_ptr() as usize);
                (unsent, queue.earlier_modifiers())
            };
            let raw = keyboard.as_ptr();
            let mut down = (&(*raw).keycodes)[..(*raw).num_keycodes].to_vec();
            down.retain(|keycode| !unsent.contains(keycode));
            let modifiers = earlier
                .unwrap_or_else(|| ModifierState::of(keyboard))
                .to_raw();
            sys::wlr_seat_keyboard_notify_enter(
                seat.as_ptr(),
                surface,
                down.as_ptr(),
                down.len(),
                &raw const modifiers,
            );
        }
    }
}

unsafe extern "C" fn on_hold_overdue(inner: *mut std::ffi::c_void) -> std::ffi::c_int {
    // SAFETY: the timer is owned by this runtime, which so is live.
    unsafe { Runtime::from_inner(inner.cast()) }.end_key_hold(false);
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// A client, the user's fingers and a compositor, that do as `random` says.
    struct Model {
        queue: KeyQueue,
        random: u32,
        /// The keys that are down on the keyboard.
        fingers: BTreeSet<Key>,
        /// Those that the client takes to be.
        client: BTreeSet<Key>,
        /// Those that it may be told the release of and not have heard of, as the
        /// handler took the press or another window had it.
        excused: BTreeSet<Key>,
        /// Keys that the handler is yet to be called for, in order.
        events: VecDeque<(Option<u64>, Key, bool)>,
        /// How many keys the client was told of.
        sent: usize,
    }

    impl Model {
        fn random(&mut self, below: u32) -> u32 {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 17;
            self.random ^= self.random << 5;
            self.random % below
        }

        fn toggle(&mut self, key: Key) {
            let pressed = self.fingers.insert(key);
            if !pressed {
                self.fingers.remove(&key);
            }
            let id = self.queue.push(key, pressed, 0, ModifierState::default());
            self.events.push_back((id, key, pressed));
        }

        fn handle(&mut self) {
            let Some((id, key, pressed)) = self.events.pop_front() else {
                return;
            };
            let Some(id) = id else {
                return;
            };
            self.queue.begin(id);
            match self.random(12) {
                0 => self.hold(),
                1 => self.queue.hold = None,
                2 => self.drop_all(true),
                3 => self.drop_all(false),
                _ => {}
            }
            // A compositor that takes the release of what it let pass has the key
            // stay down, unless that was held.
            let consumed = pressed && self.random(4) == 0;
            if consumed {
                self.excused.insert(key);
            } else if pressed {
                self.excused.remove(&key);
            }
            if let Some(step) = self.queue.answer(id, consumed) {
                self.tell(step, key.0);
            }
            self.send();
        }

        fn hold(&mut self) {
            self.queue.hold = Some(Hold {
                until: Instant::now(),
                timer: None,
            });
        }

        fn drop_all(&mut self, keep_current: bool) {
            self.queue.hold = None;
            self.queue.clear(keep_current);
        }

        fn send(&mut self) {
            loop {
                // For its keyboard, which a step does not tell.
                let keyboard = match self.queue.entries.front() {
                    Some(Entry::Key(key)) => key.key.0,
                    _ => 0,
                };
                let Some(step) = self.queue.next() else {
                    return;
                };
                self.tell(step, keyboard);
            }
        }

        fn tell(&mut self, step: Step, keyboard: usize) {
            let Step::Key {
                keycode,
                pressed,
                consumed: false,
                ..
            } = step
            else {
                return;
            };
            self.sent += 1;
            let key = (keyboard, keycode);
            if pressed {
                assert!(self.client.insert(key), "pressed twice");
            } else {
                let known = self.client.remove(&key) || self.excused.contains(&key);
                assert!(known, "released, but was not pressed");
            }
        }

        /// The focus goes to another window.
        fn enter(&mut self) {
            // The release of one may be on its way.
            self.excused.append(&mut self.client);
            for keyboard in [1, 2] {
                let unsent = self.queue.unsent(keyboard);
                let down = |key: &&Key| key.0 == keyboard && !unsent.contains(&key.1);
                self.client.extend(self.fingers.iter().filter(down));
            }
            // This tells of those too.
            self.excused.extend(self.fingers.iter());
        }
    }

    /// Another keyboard may come to be at its address.
    #[test]
    fn a_keyboard_that_goes_leaves_nothing() {
        let runtime = Runtime::new().expect("runtime");
        let keyboard = NonNull::<sys::wlr_keyboard>::dangling();
        let key = (keyboard.as_ptr() as usize, 30);
        runtime.inner.key_queue.borrow_mut().withheld = vec![key, (0, 30)];
        runtime.forget_keys_of(keyboard);
        let queue = runtime.inner.key_queue.borrow();
        assert_eq!(queue.withheld, [(0, 30)]);
    }

    /// Whatever happens, a client is told of a press once, and of its release.
    #[test]
    fn no_key_stays_down() {
        let mut sent = 0;
        for seed in 1..=3000 {
            let mut model = Model {
                queue: KeyQueue::default(),
                random: seed * 7919,
                fingers: BTreeSet::new(),
                client: BTreeSet::new(),
                excused: BTreeSet::new(),
                events: VecDeque::new(),
                sent: 0,
            };
            for _ in 0..60 {
                match model.random(16) {
                    0 => model.hold(),
                    1 => {
                        model.queue.hold = None;
                        model.send();
                    }
                    2 => model.drop_all(true),
                    3 => model.enter(),
                    4..10 => {
                        let key = (1 + model.random(2) as usize, model.random(3));
                        model.toggle(key);
                    }
                    _ => model.handle(),
                }
            }
            for key in model.fingers.clone() {
                model.toggle(key);
            }
            while !model.events.is_empty() {
                model.handle();
            }
            model.queue.hold = None;
            model.send();
            assert!(model.client.is_empty(), "stuck with seed {seed}");
            assert!(model.queue.entries.is_empty(), "left with seed {seed}");
            assert!(model.queue.withheld.is_empty(), "withheld with seed {seed}");
            sent += model.sent;
        }
        assert!(sent > 10_000, "{sent} were sent");
    }
}
