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
use std::ffi::{CStr, CString};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

#[cfg(wlr_has_xwayland)]
use crate::XwaylandSurfaceId;
use crate::runtime::LoopTimer;
use crate::{LayerSurfaceId, PopupId, Runtime, ToplevelId, sys};

/// More presses than anybody types ahead. What comes after is dropped.
const MOST_PRESSES: usize = 128;

/// More keys than are down at a time. A client with a virtual keyboard may press
/// any number of them, of which the oldest are forgotten.
const MOST_DOWN: usize = 256;

/// Something that can have the keyboard focus, for
/// [`Runtime::send_held_keys`]. Each of the ids converts into it.
///
/// Added in 0.20.43.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeyboardTarget {
    /// An `xdg_toplevel`.
    Toplevel(ToplevelId),
    /// A `zwlr_layer_surface_v1`.
    Layer(LayerSurfaceId),
    /// An `xdg_popup`.
    Popup(PopupId),
    /// A window of an X11 client.
    #[cfg(wlr_has_xwayland)]
    Xwayland(XwaylandSurfaceId),
}

impl From<ToplevelId> for KeyboardTarget {
    fn from(id: ToplevelId) -> Self {
        Self::Toplevel(id)
    }
}

impl From<LayerSurfaceId> for KeyboardTarget {
    fn from(id: LayerSurfaceId) -> Self {
        Self::Layer(id)
    }
}

impl From<PopupId> for KeyboardTarget {
    fn from(id: PopupId) -> Self {
        Self::Popup(id)
    }
}

#[cfg(wlr_has_xwayland)]
impl From<XwaylandSurfaceId> for KeyboardTarget {
    fn from(id: XwaylandSurfaceId) -> Self {
        Self::Xwayland(id)
    }
}

/// `struct wlr_keyboard_modifiers`, and whose.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ModifierState {
    /// The keyboard's address, as it may be gone by the time that this is sent on.
    pub(crate) keyboard: usize,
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
            keyboard: keyboard.as_ptr() as usize,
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
pub(crate) type Key = (usize, u32);

/// Keys that are down, each once, the oldest first.
#[derive(Debug, Default)]
struct KeySet(VecDeque<Key>);

impl KeySet {
    /// Returns whether it was there already.
    fn insert(&mut self, key: Key) -> bool {
        if self.0.contains(&key) {
            return true;
        }
        if self.0.len() >= MOST_DOWN {
            self.0.pop_front();
        }
        self.0.push_back(key);
        false
    }

    /// Returns whether it was there.
    fn remove(&mut self, key: Key) -> bool {
        let at = self.0.iter().position(|other| *other == key);
        at.and_then(|at| self.0.remove(at)).is_some()
    }
}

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
    /// Those that it was typed with.
    modifiers: ModifierState,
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
        key: Key,
        pressed: bool,
        time_msec: u32,
        /// Those that it was typed with, on the keyboard whose keymap it is to be read by.
        modifiers: ModifierState,
        /// The handler took it. There is something to note, but nothing to send.
        consumed: bool,
    },
    Modifiers(ModifierState),
}

struct Hold {
    until: Instant,
    timer: Option<LoopTimer>,
    /// The keymap that gives the held keys their meaning, once there is one.
    keymap: Option<CString>,
}

/// See the module docs.
#[derive(Default)]
pub(crate) struct KeyQueue {
    entries: VecDeque<Entry>,
    hold: Option<Hold>,
    /// Keys that are down, of which no client is told: not of the release either.
    withheld: KeySet,
    /// All keys that are down, but for those that are `refused`.
    down: KeySet,
    /// Keys of virtual keyboards that were pressed, or let go for them, while the
    /// session was locked. Nobody is told of the release.
    refused: KeySet,
    /// Keys that an input method sent on past its own grab, and that are down. Their
    /// releases go the same way.
    past_grab: KeySet,
    /// See [`Runtime::is_sharing_locks`].
    is_sharing: bool,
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
        if self.withheld.remove(key) && !pressed {
            return None;
        }
        if pressed && self.presses() >= MOST_PRESSES {
            self.withheld.insert(key);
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
            modifiers,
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
            key: name,
            pressed,
            time_msec: key.time_msec,
            modifiers: key.modifiers,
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
            None if withheld => {
                self.withheld.insert(name);
            }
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
                    if key.pressed {
                        press = Some(key.key);
                        self.before = key.modifiers;
                    }
                    Step::Key {
                        key: key.key,
                        pressed: key.pressed,
                        time_msec: key.time_msec,
                        modifiers: key.modifiers,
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

    /// Forget what is queued, and return the last modifiers that were among it. If
    /// `keep_current`, the key that the handler is running for is not.
    fn clear(&mut self, keep_current: bool) -> Option<ModifierState> {
        let mut modifiers = None;
        let mut kept = VecDeque::new();
        let mut current = None;
        for entry in std::mem::take(&mut self.entries) {
            match entry {
                Entry::Modifiers(last) => modifiers = Some(last),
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
                Entry::Key(key) if key.pressed => {
                    self.withheld.insert(key.key);
                }
                Entry::Key(key) => {
                    self.withheld.remove(key.key);
                }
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
            .chain(self.withheld.0.iter().copied())
            .chain(self.refused.0.iter().copied())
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
    ///             // Drops them if the menu was not given the focus.
    ///             self.runtime.send_held_keys(id);
    ///         }
    ///     }
    /// }
    /// ```
    ///
    /// Until then [`SeatHandler::key`](crate::SeatHandler::key) is called for each
    /// key when it is typed, as ever, and one that it consumes is not held. So
    /// shortcuts work. This goes for all keyboards, virtual ones included, and
    /// for an input method that has grabbed the keyboard. That is sent the held keys
    /// if it is active then, for a text field of what has the focus. Otherwise they
    /// go to what has the focus themselves, and so does all that is typed later,
    /// until the input method is active or grabs the keyboard again. One that holds
    /// a grab for good and is never active gets no more keys after that.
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
    /// * when the seat's keyboard gets another keymap, or another keyboard with
    ///   another one becomes the seat's, as the held keys would mean something else
    ///   then. A switch to another layout of the same keymap is no such change.
    /// * when the run ends
    ///
    /// What is typed after that goes to what has the focus, as ever.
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
        let keymap = self.seat_keymap();
        // A timer of 0 would never fire.
        let limit = limit.clamp(Duration::from_millis(1), Self::MAX_KEY_HOLD);
        let mut queue = self.inner.key_queue.borrow_mut();
        let (timer, keymap) = match queue.hold.take() {
            Some(hold) => (hold.timer, hold.keymap.or(keymap)),
            None => (None, keymap),
        };
        let timer = match timer {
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
            keymap,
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

    /// No longer hold keys back, and send those that are held to `target`, in the
    /// order and with the modifiers that they were typed with. See
    /// [`hold_keys`](Runtime::hold_keys).
    ///
    /// `target` must have the keyboard focus, so call this after you have given it
    /// that. **If it has not, the held keys are dropped**, and so is the key that you
    /// call this from the handler of: a popup or a drag may have the keyboard, for
    /// which the likes of
    /// [`focus_layer_keyboard`](Runtime::focus_layer_keyboard) refuse. What was
    /// typed for `target`, a password perhaps, is never sent to the window that has
    /// the focus instead.
    ///
    /// Returns how many presses there were. `None` if none can have been sent: no
    /// keys were held, as when `limit` has passed, or they were dropped.
    ///
    /// Added in 0.20.43.
    pub fn send_held_keys(&self, target: impl Into<KeyboardTarget>) -> Option<usize> {
        self.end_overdue_hold();
        if !self.has_keyboard_focus(target.into()) {
            if self.is_holding_keys() {
                self.end_key_hold(false);
            }
            return None;
        }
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
        // One that is not active is about to let go of its grab, and does nothing
        // with what comes until then, this or later: the focus that it had has just
        // gone to `target`.
        if !self.input_method_active()
            && let Some(input_method) = self.inner.input_method.borrow_mut().as_mut()
        {
            input_method.is_grab_bypassed = input_method.keyboard_grab.is_some();
        }
        // An input method that grabbed the keyboard meanwhile was told the newest.
        if let Some(earlier) = earlier {
            crate::backend::forward_modifiers(self, earlier);
        }
        self.send_queued_keys();
        // Another keyboard may have become the seat's.
        let last = {
            let queue = self.inner.key_queue.borrow();
            (earlier.is_some() && queue.entries.is_empty()).then_some(queue.before)
        };
        if let Some(last) = last {
            let now = self.modifiers_since(last);
            if let Some(now) = now.filter(|now| *now != last) {
                self.forward_modifiers(now);
            }
        }
        Some(presses)
    }

    fn has_keyboard_focus(&self, target: KeyboardTarget) -> bool {
        // SAFETY: what an id is known for is live, and so is the seat.
        unsafe {
            let of_xdg = |base: *mut sys::wlr_xdg_surface| base.as_ref().map(|base| base.surface);
            let surface = match target {
                KeyboardTarget::Toplevel(id) => self
                    .toplevel_entry(id)
                    .and_then(|entry| of_xdg((*entry.raw.as_ptr()).base)),
                KeyboardTarget::Layer(id) => self
                    .layer_surface_ptr(id)
                    .map(|raw| (*raw.as_ptr()).surface),
                KeyboardTarget::Popup(id) => self
                    .popup_raw(id)
                    .and_then(|raw| of_xdg((*raw.as_ptr()).base)),
                #[cfg(wlr_has_xwayland)]
                KeyboardTarget::Xwayland(id) => self
                    .xwayland_surface_ptr(id)
                    .map(|raw| (*raw.as_ptr()).surface),
            };
            let (Some(surface), Some(seat)) = (surface, self.seat_ptr()) else {
                return false;
            };
            !surface.is_null() && (*seat.as_ptr()).keyboard_state.focused_surface == surface
        }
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
        if let Some(now) = modifiers.and_then(|last| self.modifiers_since(last)) {
            self.forward_modifiers(now);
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
        queue.withheld = KeySet::default();
        queue.down = KeySet::default();
        queue.refused = KeySet::default();
        queue.past_grab = KeySet::default();
        queue.is_sharing = false;
        queue.running = running;
    }

    /// `keyboard` is going, and has released all of its keys.
    pub(crate) fn forget_keys_of(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        let gone = keyboard.as_ptr() as usize;
        // wlroots may have told the seat first.
        // One of an input method goes with the focus of a text field, or with the input method,
        // and nothing that is held was typed on it.
        let current = self.seat_keyboard().is_none_or(|kb| kb == keyboard)
            && !self.is_of_input_method(keyboard)
            && !self.hands_keys_back(keyboard);
        let of_it = |entry: &Entry| matches!(entry, Entry::Key(key) if key.key.0 == gone);
        let ends = {
            let queue = self.inner.key_queue.borrow();
            queue.entries.iter().any(of_it) || (current && queue.hold.is_some())
        };
        if ends {
            self.end_key_hold(false);
        }
        let mut queue = self.inner.key_queue.borrow_mut();
        queue.withheld.0.retain(|key| key.0 != gone);
        queue.down.0.retain(|key| key.0 != gone);
        queue.refused.0.retain(|key| key.0 != gone);
        queue.past_grab.0.retain(|key| key.0 != gone);
    }

    /// `keyboard` lets go of all of its keys, though it says so only later. Returns
    /// which they are, of those that the handler knows of.
    pub(crate) fn let_go_of_keys(&self, keyboard: NonNull<sys::wlr_keyboard>) -> Vec<u32> {
        let source = keyboard.as_ptr() as usize;
        let mut queue = self.inner.key_queue.borrow_mut();
        let queue = &mut *queue;
        let down = queue.down.0.iter().copied();
        let mut of_it: Vec<Key> = down.filter(|key| key.0 == source).collect();
        for key in &of_it {
            queue.down.remove(*key);
            queue.withheld.remove(*key);
            queue.refused.insert(*key);
        }
        of_it.retain(|key| !queue.past_grab.remove(*key));
        of_it.into_iter().map(|key| key.1).collect()
    }

    /// Whether this key is one that the input method sends on, and so goes to what has
    /// the focus at once: to its grab it would only go again, and the handler was called
    /// for it as it was typed. No hold keeps it back either, which only has what was
    /// typed after this.
    pub(crate) fn is_past_grab(
        &self,
        keyboard: NonNull<sys::wlr_keyboard>,
        keycode: u32,
        pressed: bool,
        repeated: bool,
    ) -> bool {
        let key = (keyboard.as_ptr() as usize, keycode);
        let sent_on =
            pressed && !repeated && self.has_receiving_grab() && self.is_of_input_method(keyboard);
        let past = &mut self.inner.key_queue.borrow_mut().past_grab;
        if sent_on {
            self.note_handed_back(keyboard);
            past.insert(key);
        }
        if pressed {
            past.0.contains(&key)
        } else {
            past.remove(key)
        }
    }

    /// The modifiers that a key on `keyboard` is typed with. The user's keyboards with the same
    /// keymap are as one: a modifier that is held on any of them counts. (What is locked they
    /// share: [`share_locks`](Self::share_locks).)
    ///
    /// # Safety
    ///
    /// `keyboard` must be live.
    pub(crate) unsafe fn modifiers_of(
        &self,
        keyboard: NonNull<sys::wlr_keyboard>,
    ) -> ModifierState {
        // SAFETY: the caller's, and those that are alike are live.
        unsafe {
            let mut modifiers = ModifierState::of(keyboard);
            for other in self.alike(keyboard) {
                let other = ModifierState::of(other);
                modifiers.depressed |= other.depressed;
                modifiers.latched |= other.latched;
            }
            modifiers
        }
    }

    /// The modifiers of `keyboard` changed: what is locked on it, and the layout, are those of
    /// all that are alike, with their lights.
    ///
    /// # Safety
    ///
    /// `keyboard` must be live.
    pub(crate) unsafe fn share_locks(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        for other in self.alike(keyboard) {
            // SAFETY: the caller's, and those that are alike are live.
            unsafe { self.copy_locks(keyboard, other) };
        }
    }

    /// `keyboard` is another one, or has another keymap: it gets what is locked on one that it is
    /// like now.
    ///
    /// # Safety
    ///
    /// `keyboard` must be live.
    pub(crate) unsafe fn adopt_locks(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        let other = self.alike(keyboard).into_iter().find(|it| *it != keyboard);
        if let Some(other) = other {
            // SAFETY: the caller's, and those that are alike are live.
            unsafe { self.copy_locks(other, keyboard) };
        }
    }

    /// # Safety
    ///
    /// Both must be live.
    unsafe fn copy_locks(&self, from: NonNull<sys::wlr_keyboard>, to: NonNull<sys::wlr_keyboard>) {
        // SAFETY: the caller's.
        let (from, old) = unsafe { (ModifierState::of(from), ModifierState::of(to)) };
        if (from.locked, from.group) == (old.locked, old.group) {
            return;
        }
        self.inner.key_queue.borrow_mut().is_sharing = true;
        // SAFETY: the caller's.
        unsafe {
            sys::wlr_keyboard_notify_modifiers(
                to.as_ptr(),
                old.depressed,
                old.latched,
                from.locked,
                from.group,
            );
        }
        self.inner.key_queue.borrow_mut().is_sharing = false;
    }

    /// Whether the modifiers of a keyboard change only because those of another one did.
    pub(crate) fn is_sharing_locks(&self) -> bool {
        self.inner.key_queue.borrow().is_sharing
    }

    /// A key that is no modifier was pressed on `keyboard`: what is latched on the others was for
    /// that one. wlroots sees to its own.
    ///
    /// # Safety
    ///
    /// `keyboard` must be live.
    pub(crate) unsafe fn spend_latches(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        for other in self
            .alike(keyboard)
            .into_iter()
            .filter(|it| *it != keyboard)
        {
            // SAFETY: those that are alike are live.
            unsafe {
                let old = ModifierState::of(other);
                if old.latched != 0 {
                    let other = other.as_ptr();
                    sys::wlr_keyboard_notify_modifiers(
                        other,
                        old.depressed,
                        0,
                        old.locked,
                        old.group,
                    );
                }
            }
        }
    }

    /// Whether to go on with a key. `counts` tells whether its keyboard does now.
    pub(crate) fn admit_key(&self, key: Key, pressed: bool, counts: bool) -> bool {
        let mut queue = self.inner.key_queue.borrow_mut();
        let was_refused = queue.refused.remove(key);
        if pressed && !counts {
            queue.refused.insert(key);
        }
        counts && (pressed || !was_refused)
    }

    /// A keyboard sent a key, by its own address. Returns whether that is another
    /// press of one that is down.
    pub(crate) fn note_key(&self, key: Key, pressed: bool) -> bool {
        let mut queue = self.inner.key_queue.borrow_mut();
        if pressed {
            return queue.down.insert(key);
        }
        queue.down.remove(key);
        false
    }

    /// The seat's keyboard may have another keymap than before. If so the held keys
    /// would come to be other ones than were typed.
    pub(crate) fn check_keymap_of_held_keys(&self) {
        let now = self.seat_keymap();
        let changed = {
            let mut queue = self.inner.key_queue.borrow_mut();
            // A virtual keyboard has none at first.
            let (Some(hold), Some(now)) = (&mut queue.hold, now) else {
                return;
            };
            *hold.keymap.get_or_insert_with(|| now.clone()) != now
        };
        if changed {
            self.end_key_hold(false);
        }
    }

    fn seat_keymap(&self) -> Option<CString> {
        let keyboard = self.seat_keyboard()?;
        // SAFETY: the seat's keyboard is live, and its string is null or one that
        // ends.
        unsafe {
            let keymap = (*keyboard.as_ptr()).keymap_string;
            (!keymap.is_null()).then(|| CStr::from_ptr(keymap).to_owned())
        }
    }

    /// A keyboard sent a key. Returns what the handler's answer is to be given with.
    ///
    /// # Safety
    ///
    /// `keyboard` must be live. It is the one that `key` is of.
    pub(crate) unsafe fn queue_key(
        &self,
        key: Key,
        keyboard: NonNull<sys::wlr_keyboard>,
        pressed: bool,
        time_msec: u32,
    ) -> Option<u64> {
        self.end_overdue_hold();
        // SAFETY: the caller guarantees it.
        let modifiers = unsafe { self.modifiers_of(keyboard) };
        let mut queue = self.inner.key_queue.borrow_mut();
        queue.push(key, pressed, time_msec, modifiers)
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

    /// The modifiers changed.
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
            Step::Modifiers(modifiers) => {
                crate::backend::forward_modifiers(self, modifiers);
            }
            Step::Key {
                key,
                pressed,
                time_msec,
                modifiers,
                consumed,
            } => {
                crate::backend::forward_key(self, key, pressed, time_msec, modifiers, consumed);
            }
        }
    }

    fn forward_modifiers(&self, modifiers: ModifierState) {
        crate::backend::forward_modifiers(self, modifiers);
    }

    /// Whatever modifiers are sent to is another one than before.
    pub(crate) fn repeat_modifiers(&self) {
        if let Some(keyboard) = self.typed_on() {
            // SAFETY: a keyboard that is there is live.
            self.queue_modifiers(unsafe { self.modifiers_of(keyboard) });
        }
    }

    pub(crate) fn seat_keyboard(&self) -> Option<NonNull<sys::wlr_keyboard>> {
        // SAFETY: the seat is live, and so is its keyboard.
        NonNull::new(unsafe { sys::wlr_seat_get_keyboard(self.seat_ptr()?.as_ptr()) })
    }

    /// What the modifiers are now, of the same keyboard if that is there still.
    fn modifiers_since(&self, last: ModifierState) -> Option<ModifierState> {
        let keyboard = self
            .keyboard_at(last.keyboard)
            .or_else(|| self.typed_on())?;
        // SAFETY: a keyboard that is there is live.
        Some(unsafe { self.modifiers_of(keyboard) })
    }

    /// Give `surface` the keyboard focus of `seat` with `enter`, and tell it which
    /// keys are down, but for those that it is sent later.
    ///
    /// # Safety
    ///
    /// Both must be live.
    pub(crate) unsafe fn enter_keyboard(
        &self,
        seat: NonNull<sys::wlr_seat>,
        surface: *mut sys::wlr_surface,
        enter: Enter,
    ) {
        // SAFETY: the caller guarantees the seat and the surface. The seat's
        // keyboard is live, if there is one, and has as many keycodes as it says.
        unsafe {
            let Some(keyboard) = NonNull::new(sys::wlr_seat_get_keyboard(seat.as_ptr())) else {
                let none = std::ptr::null();
                enter(seat.as_ptr(), surface, none, 0, std::ptr::null());
                return;
            };
            let earlier = self.inner.key_queue.borrow().earlier_modifiers();
            let mut down: Vec<u32> = Vec::new();
            for keyboard in self.alike(keyboard) {
                let queue = self.inner.key_queue.borrow();
                let unsent = queue.unsent(keyboard.as_ptr() as usize);
                let raw = keyboard.as_ptr();
                for keycode in &(&(*raw).keycodes)[..(*raw).num_keycodes] {
                    if !unsent.contains(keycode) && !down.contains(keycode) {
                        down.push(*keycode);
                    }
                }
            }
            let modifiers = earlier
                .unwrap_or_else(|| self.modifiers_of(keyboard))
                .to_raw();
            enter(
                seat.as_ptr(),
                surface,
                down.as_ptr(),
                down.len(),
                &raw const modifiers,
            );
        }
    }
}

/// `wlr_seat_keyboard_notify_enter`, or `wlr_seat_keyboard_enter` for the surface
/// of a grab.
type Enter = unsafe extern "C" fn(
    *mut sys::wlr_seat,
    *mut sys::wlr_surface,
    *const u32,
    usize,
    *const sys::wlr_keyboard_modifiers,
);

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
                keymap: None,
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
                key: (_, keycode),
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
        runtime.inner.key_queue.borrow_mut().withheld = KeySet([key, (0, 30)].into());
        runtime.note_key(key, true);
        runtime.forget_keys_of(keyboard);
        assert!(!runtime.note_key(key, true), "of another keyboard");
        let queue = runtime.inner.key_queue.borrow();
        assert_eq!(queue.withheld.0, [(0, 30)]);
    }

    /// However many keys a client presses and never releases.
    #[test]
    fn the_keys_that_are_down_are_few() {
        let mut set = KeySet::default();
        for keycode in 0..1000 {
            assert!(!set.insert((0, keycode)));
            assert!(set.insert((0, keycode)), "once");
        }
        assert_eq!(set.0.len(), MOST_DOWN);
        assert!(!set.remove((0, 0)), "the oldest is forgotten");
        assert!(set.remove((0, 999)) && !set.remove((0, 999)));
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
            assert!(
                model.queue.withheld.0.is_empty(),
                "withheld with seed {seed}"
            );
            sent += model.sent;
        }
        assert!(sent > 10_000, "{sent} were sent");
    }
}
