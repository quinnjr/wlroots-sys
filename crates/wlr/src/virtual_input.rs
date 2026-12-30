//! Keyboards and pointers that clients bring along, and what becomes of them
//! while the session is locked.
//!
//! With one of them any program can type at the lock screen: try one password
//! after the other, or have the account locked by wrong ones. Just by making a
//! keyboard it gives the seat its own keymap, by which the user's password is read
//! then. So while the session is locked they do not count, unless
//! [`SeatHandler::virtual_input_while_locked`](crate::SeatHandler::virtual_input_while_locked)
//! lets one: it is not the seat's keyboard, nothing that it sends goes anywhere, not
//! to the handler either, and it is nobody being there.
//!
//! What is right for a client and for the handler in the end:
//!
//! * What such a device has down as the session is locked is let go then, for the
//!   seat and for the handler. Its own release is not heard of any more.
//! * What was pressed on it meanwhile is not down after that, and its release is not
//!   heard of either, whenever it comes. The next press is one like any other.

use std::cell::Cell;
use std::ffi::CStr;
use std::ptr::NonNull;
use std::rc::Rc;

use crate::key_queue::ModifierState;
use crate::runtime::{VirtualKeyboardEntry, VirtualPointerEntry};
use crate::security_context::{SecurityContext, client_of, credentials};
use crate::{Runtime, VirtualKeyboardId, VirtualPointerId, sys};

/// More buttons than are down at a time. A client may press any number, of which
/// the oldest are forgotten.
const MOST_DOWN: usize = 64;

/// Which device a [`VirtualInput`] is.
///
/// Added in 0.20.43.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VirtualDevice {
    /// A `zwp_virtual_keyboard_v1`.
    Keyboard(VirtualKeyboardId),
    /// A `zwlr_virtual_pointer_v1`.
    Pointer(VirtualPointerId),
}

/// A keyboard or a pointer that a client brought along, as
/// [`SeatHandler::virtual_input_while_locked`](crate::SeatHandler::virtual_input_while_locked)
/// is asked about it.
///
/// Added in 0.20.43.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VirtualInput {
    device: VirtualDevice,
    pid: Option<u32>,
    uid: u32,
    gid: u32,
    security_context: Option<SecurityContext>,
}

impl VirtualInput {
    /// `None` if it is of no client.
    ///
    /// # Safety
    ///
    /// `resource` must be null or live.
    unsafe fn of(
        runtime: &Runtime,
        resource: *mut sys::wl_resource,
        device: VirtualDevice,
    ) -> Option<Self> {
        // SAFETY: the caller guarantees the resource, whose client is live then.
        unsafe {
            let client = client_of(resource)?;
            let (pid, uid, gid) = credentials(client);
            Some(Self {
                device,
                pid: pid.filter(|pid| *pid != 0),
                uid,
                gid,
                security_context: runtime.lookup_security_context(client.as_ptr()),
            })
        }
    }

    /// Which one it is.
    #[must_use]
    pub fn device(&self) -> VirtualDevice {
        self.device
    }

    /// The process that made the client's socket, unless it has no number in the
    /// compositor's pid namespace. It need not be the one that uses the connection:
    /// see [`LayerSurface::pid`](crate::LayerSurface::pid) for what this proves.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The user that the process ran as.
    #[must_use]
    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// The group that the process ran as.
    #[must_use]
    pub fn gid(&self) -> u32 {
        self.gid
    }

    /// The security context of the client, as it was when it made the device.
    /// Never one without
    /// [`create_security_context_manager`](Runtime::create_security_context_manager),
    /// so `None` does not show that the client is outside of any sandbox.
    #[must_use]
    pub fn security_context(&self) -> Option<&SecurityContext> {
        self.security_context.as_ref()
    }
}

/// What is known of a virtual device from when it was made.
pub(crate) struct VirtualSource {
    input: Option<Rc<VirtualInput>>,
    /// Whether it counts while the session is locked.
    allowed: Cell<bool>,
    /// Whether the seat can do what it can for it. Not so for one that came while
    /// the session was locked, until it is not.
    announced: Cell<bool>,
}

impl VirtualSource {
    /// # Safety
    ///
    /// As for [`VirtualInput::of`].
    pub(crate) unsafe fn of(
        runtime: &Runtime,
        resource: *mut sys::wl_resource,
        device: VirtualDevice,
    ) -> Self {
        Self {
            // SAFETY: the caller's.
            input: unsafe { VirtualInput::of(runtime, resource, device) }.map(Rc::new),
            allowed: Cell::new(false),
            announced: Cell::new(!runtime.is_session_locked()),
        }
    }
}

/// The buttons of a virtual pointer.
#[derive(Default)]
pub(crate) struct VirtualButtons {
    down: Vec<u32>,
    /// Those that were pressed, or let go for it, while it did not count.
    refused: Vec<u32>,
}

impl VirtualButtons {
    fn insert(buttons: &mut Vec<u32>, button: u32) {
        if !buttons.contains(&button) {
            if buttons.len() >= MOST_DOWN {
                buttons.remove(0);
            }
            buttons.push(button);
        }
    }

    fn remove(buttons: &mut Vec<u32>, button: u32) -> bool {
        let at = buttons.iter().position(|other| *other == button);
        at.map(|at| buttons.remove(at)).is_some()
    }

    /// Returns whether to go on with it.
    fn note(&mut self, button: u32, pressed: bool, counts: bool) -> bool {
        let was_refused = Self::remove(&mut self.refused, button);
        match (pressed, counts) {
            (true, true) => Self::insert(&mut self.down, button),
            (true, false) => Self::insert(&mut self.refused, button),
            (false, _) => {
                Self::remove(&mut self.down, button);
            }
        }
        counts && (pressed || !was_refused)
    }

    /// Returns those that were down.
    fn let_go(&mut self) -> Vec<u32> {
        let down = std::mem::take(&mut self.down);
        for button in &down {
            Self::insert(&mut self.refused, *button);
        }
        down
    }
}

impl Runtime {
    /// Of what is attached to the seat, only a virtual device that is refused does
    /// not count.
    fn source_counts(&self, source: &VirtualSource) -> bool {
        !self.is_session_locked() || source.allowed.get()
    }

    /// Whether anything is to be done about what this keyboard sends, and whether it
    /// may be the seat's.
    pub(crate) fn keyboard_counts(&self, keyboard: NonNull<sys::wlr_keyboard>) -> bool {
        self.if_virtual_keyboard(keyboard, |it| self.source_counts(&it.source))
    }

    /// `true` if it is none, or what `f` says.
    fn if_virtual_keyboard(
        &self,
        keyboard: NonNull<sys::wlr_keyboard>,
        f: impl Fn(&VirtualKeyboardEntry) -> bool,
    ) -> bool {
        let entries = self.inner.virtual_keyboards.borrow();
        entries
            .values()
            .find(|it| it.keyboard == keyboard)
            .is_none_or(f)
    }

    /// `true` if it is none, or what `f` says.
    fn if_virtual_pointer(
        &self,
        pointer: *mut sys::wlr_pointer,
        f: impl Fn(&VirtualPointerEntry) -> bool,
    ) -> bool {
        let entries = self.inner.virtual_pointers.borrow();
        entries
            .values()
            .find(|it| it.pointer.as_ptr() == pointer)
            .is_none_or(f)
    }

    /// Whether anything is to be done about what this pointer sends.
    pub(crate) fn pointer_counts(&self, pointer: *mut sys::wlr_pointer) -> bool {
        self.if_virtual_pointer(pointer, |it| self.source_counts(&it.source))
    }

    /// Whether anything is to be done about this button.
    pub(crate) fn note_button(
        &self,
        pointer: *mut sys::wlr_pointer,
        button: u32,
        pressed: bool,
    ) -> bool {
        self.if_virtual_pointer(pointer, |it| {
            let counts = self.source_counts(&it.source);
            it.buttons.borrow_mut().note(button, pressed, counts)
        })
    }

    /// Whether the seat is a keyboard for this one.
    pub(crate) fn keyboard_is_announced(&self, keyboard: NonNull<sys::wlr_keyboard>) -> bool {
        self.if_virtual_keyboard(keyboard, |it| it.source.announced.get())
    }

    /// Whether the seat is a pointer for this one.
    pub(crate) fn pointer_is_announced(&self, pointer: NonNull<sys::wlr_pointer>) -> bool {
        self.if_virtual_pointer(pointer.as_ptr(), |it| it.source.announced.get())
    }

    /// Whether `keyboard` is one that a client brought along.
    pub(crate) fn is_virtual_keyboard(&self, keyboard: NonNull<sys::wlr_keyboard>) -> bool {
        !self.if_virtual_keyboard(keyboard, |_| false)
    }

    /// Whether `pointer` is one that a client brought along.
    pub(crate) fn is_virtual_pointer(&self, pointer: NonNull<sys::wlr_pointer>) -> bool {
        !self.if_virtual_pointer(pointer.as_ptr(), |_| false)
    }

    /// Every virtual device, for the handler to be asked about.
    pub(crate) fn virtual_devices(&self) -> Vec<VirtualDevice> {
        let keyboards = self.inner.virtual_keyboards.borrow();
        let pointers = self.inner.virtual_pointers.borrow();
        let keyboards = keyboards
            .keys()
            .map(|key| VirtualDevice::Keyboard(VirtualKeyboardId(*key)));
        let pointers = pointers
            .keys()
            .map(|key| VirtualDevice::Pointer(VirtualPointerId(*key)));
        keyboards.chain(pointers).collect()
    }

    fn with_source<T>(
        &self,
        device: VirtualDevice,
        f: impl FnOnce(&VirtualSource) -> T,
    ) -> Option<T> {
        match device {
            VirtualDevice::Keyboard(id) => {
                let entries = self.inner.virtual_keyboards.borrow();
                entries.get(&id.0).map(|entry| f(&entry.source))
            }
            VirtualDevice::Pointer(id) => {
                let entries = self.inner.virtual_pointers.borrow();
                entries.get(&id.0).map(|entry| f(&entry.source))
            }
        }
    }

    /// `None` if it is gone, or of no client.
    pub(crate) fn virtual_input(&self, device: VirtualDevice) -> Option<Rc<VirtualInput>> {
        self.with_source(device, |source| source.input.clone())?
    }

    /// Note what the handler said about one while the session is locked.
    pub(crate) fn allow_virtual_input(&self, device: VirtualDevice, allowed: bool) {
        self.with_source(device, |source| {
            source.allowed.set(allowed);
            source
                .announced
                .set(source.announced.get() || allowed || !self.is_session_locked());
        });
    }

    /// The session is not locked any more, so all of them count.
    pub(crate) fn readmit_virtual_input(&self) {
        for device in self.virtual_devices() {
            self.allow_virtual_input(device, false);
        }
        self.inner.kept_capabilities.set(0);
        self.settle_seat_keyboard();
        crate::backend::update_seat_capabilities(self);
    }

    /// Let go of what the devices that do not count have down, and return that, for
    /// the handler to be told.
    pub(crate) fn let_go_of_refused(&self) -> (Vec<(NonNull<sys::wlr_keyboard>, u32)>, Vec<u32>) {
        let mut keys = Vec::new();
        let refused = |entry: &&VirtualKeyboardEntry| !self.source_counts(&entry.source);
        for entry in self
            .inner
            .virtual_keyboards
            .borrow()
            .values()
            .filter(refused)
        {
            let of_it = self.let_go_of_keys(entry.keyboard);
            keys.extend(of_it.into_iter().map(|key| (entry.keyboard, key)));
        }
        let mut buttons = Vec::new();
        let refused = |entry: &&VirtualPointerEntry| !self.source_counts(&entry.source);
        for entry in self
            .inner
            .virtual_pointers
            .borrow()
            .values()
            .filter(refused)
        {
            buttons.extend(entry.buttons.borrow_mut().let_go());
        }
        (keys, buttons)
    }

    /// Whether `keyboard` is one with which the input method sends on what it does not
    /// use itself of what was typed. It is no other source of keys than the keyboard
    /// that those came from.
    pub(crate) fn is_of_input_method(&self, keyboard: NonNull<sys::wlr_keyboard>) -> bool {
        let input_method = self.inner.input_method.borrow().as_ref().map(|it| it.raw);
        let Some(input_method) = input_method else {
            return false;
        };
        let entries = self.inner.virtual_keyboards.borrow();
        let Some(key) = entries
            .iter()
            .find_map(|(key, it)| (it.keyboard == keyboard).then_some(*key))
        else {
            return false;
        };
        let virtual_keyboard = key as *mut sys::wlr_virtual_keyboard_v1;
        // SAFETY: both are live, as they are taken out before they go, and so are their
        // resources.
        unsafe {
            let client = client_of((*input_method.as_ptr()).resource);
            client.is_some() && client == client_of((*virtual_keyboard).resource)
        }
    }

    /// Whether this is a keyboard that an input method has sent keys or modifiers on with, past
    /// its grab. That is so also once the grab or the input method is gone.
    pub(crate) fn hands_keys_back(&self, keyboard: NonNull<sys::wlr_keyboard>) -> bool {
        self.is_virtual_keyboard(keyboard)
            && self.if_virtual_keyboard(keyboard, |it| it.hands_back.get())
    }

    pub(crate) fn note_handed_back(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        self.if_virtual_keyboard(keyboard, |it| !it.hands_back.replace(true));
    }

    /// `keyboard`, and the user's other ones if it is one of them and they have the same keymap.
    /// One that a client brought along is on its own.
    pub(crate) fn alike(
        &self,
        keyboard: NonNull<sys::wlr_keyboard>,
    ) -> Vec<NonNull<sys::wlr_keyboard>> {
        let mut all = vec![keyboard];
        if self.is_virtual_keyboard(keyboard) {
            return all;
        }
        // SAFETY: the caller has a live one, and those that are watched are live.
        let keymap_of = |it: NonNull<sys::wlr_keyboard>| unsafe { (*it.as_ptr()).keymap };
        let keymap = keymap_of(keyboard);
        if !keymap.is_null() {
            let keyboards = self.inner.keyboards.borrow();
            let others = keyboards.iter().filter(|it| it.watched).map(|it| it.raw);
            all.extend(others.filter(|it| {
                *it != keyboard && keymap_of(*it) == keymap && !self.is_virtual_keyboard(*it)
            }));
        }
        all
    }

    /// The user's own keyboard: the seat's, or the last if that is one that a client brought
    /// along.
    pub(crate) fn own_keyboard(&self) -> Option<NonNull<sys::wlr_keyboard>> {
        let is_own = |it: &NonNull<_>| !self.is_virtual_keyboard(*it);
        let current = self.seat_keyboard().filter(is_own);
        current.or_else(|| self.last_keyboard(|it| is_own(&it)))
    }

    /// The keyboard at that address, if it is there and counts.
    pub(crate) fn keyboard_at(&self, address: usize) -> Option<NonNull<sys::wlr_keyboard>> {
        self.last_keyboard(|it| it.as_ptr() as usize == address)
    }

    /// The last that was attached of those that count and that `f` holds for.
    fn last_keyboard(
        &self,
        f: impl Fn(NonNull<sys::wlr_keyboard>) -> bool,
    ) -> Option<NonNull<sys::wlr_keyboard>> {
        let keyboards = self.inner.keyboards.borrow();
        // Of those of an earlier run it is not known whether they are there still.
        let mut watched = keyboards.iter().rev().filter(|it| it.watched);
        watched
            .find(|it| self.keyboard_counts(it.raw) && f(it.raw))
            .map(|it| it.raw)
    }

    /// Whether `keyboard` can be the seat's, or an input method's, before anything is
    /// typed on it. A virtual one has no keymap at first, and nobody can read a key
    /// without one.
    fn is_ready(&self, keyboard: NonNull<sys::wlr_keyboard>) -> bool {
        // SAFETY: the caller has it from the keyboards that are there.
        let has_keymap = unsafe { !(*keyboard.as_ptr()).keymap.is_null() };
        (has_keymap || !self.is_virtual_keyboard(keyboard)) && !self.is_of_input_method(keyboard)
    }

    /// The keyboard that the user types on, as far as is known: the seat's, but not one
    /// of the input method.
    pub(crate) fn typed_on(&self) -> Option<NonNull<sys::wlr_keyboard>> {
        let seat = self.seat_ptr()?;
        // SAFETY: the seat is live.
        let current = NonNull::new(unsafe { sys::wlr_seat_get_keyboard(seat.as_ptr()) });
        current
            .filter(|it| self.keyboard_counts(*it) && !self.is_of_input_method(*it))
            .or_else(|| self.last_keyboard(|it| self.is_ready(it)))
    }

    /// There is another keyboard, which has a keymap: it becomes the seat's, until
    /// another one is typed on. It does not if it is the input method's, or does not
    /// count.
    pub(crate) fn begin_keyboard(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        if self.keyboard_counts(keyboard) && self.is_ready(keyboard) {
            // SAFETY: the caller has just been told of it.
            unsafe { self.set_seat_keyboard(Some(keyboard)) };
        } else {
            self.settle_seat_keyboard();
        }
    }

    /// Have the seat and the input method have a keyboard that is there and counts, if
    /// there is any. Called when there is one less, or when others count.
    pub(crate) fn settle_seat_keyboard(&self) {
        let Some(seat) = self.seat_ptr() else {
            return;
        };
        // SAFETY: the seat is live, and so are its keyboard and those that are watched.
        unsafe {
            let current = NonNull::new(sys::wlr_seat_get_keyboard(seat.as_ptr()));
            let next = self
                .last_keyboard(|it| Some(it) == current)
                .or_else(|| self.last_keyboard(|it| self.is_ready(it)))
                .or(current.filter(|it| self.keyboard_counts(*it)));
            if next != current {
                self.set_seat_keyboard(next);
            }
            crate::backend::settle_input_method_grab_keyboard(self);
        }
    }

    /// # Safety
    ///
    /// `keyboard` must be live.
    unsafe fn set_seat_keyboard(&self, keyboard: Option<NonNull<sys::wlr_keyboard>>) {
        let Some(seat) = self.seat_ptr() else {
            return;
        };
        let raw = keyboard.map_or(std::ptr::null_mut(), NonNull::as_ptr);
        // SAFETY: the seat is live, and the caller guarantees the keyboard.
        unsafe {
            sys::wlr_seat_set_keyboard(seat.as_ptr(), raw);
            if let Some(keyboard) = keyboard {
                // It has told of those on this one alone.
                let modifiers = self.modifiers_of(keyboard);
                if modifiers != ModifierState::of(keyboard) {
                    let modifiers = modifiers.to_raw();
                    sys::wlr_seat_keyboard_notify_modifiers(seat.as_ptr(), &raw const modifiers);
                }
                crate::backend::resync_input_method_grab_keyboard(self, raw);
            }
        }
        self.check_keymap_of_held_keys();
    }

    /// If another keyboard has the same keymap, have this one have the very same. The
    /// seat tells clients of a keymap whenever it goes from one to another, and it goes
    /// by that. A client takes a while to read one.
    ///
    /// # Safety
    ///
    /// `keyboard` must be live.
    pub(crate) unsafe fn share_keymap(&self, keyboard: NonNull<sys::wlr_keyboard>) {
        // SAFETY: the caller's, and those that are watched are live. The string of a
        // keymap is one that ends, or null.
        unsafe {
            let own = &*keyboard.as_ptr();
            if own.keymap_string.is_null() {
                return;
            }
            let text = CStr::from_ptr(own.keymap_string);
            let same = {
                let keyboards = self.inner.keyboards.borrow();
                keyboards
                    .iter()
                    .filter(|it| it.watched && it.raw != keyboard)
                    .map(|it| &*it.raw.as_ptr())
                    .find(|it| {
                        !it.keymap_string.is_null() && CStr::from_ptr(it.keymap_string) == text
                    })
                    .map(|it| it.keymap)
            };
            if let Some(same) = same.filter(|it| *it != own.keymap) {
                sys::wlr_keyboard_set_keymap(keyboard.as_ptr(), same);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::VirtualButtons;

    #[test]
    fn a_button_that_did_not_count_is_not_let_go_of_later() {
        let mut buttons = VirtualButtons::default();
        assert!(buttons.note(1, true, true));
        assert!(buttons.note(2, true, true));
        assert!(buttons.note(2, false, true));
        assert_eq!(buttons.let_go(), [1]);
        assert_eq!(buttons.let_go(), [0; 0], "once");
        assert!(!buttons.note(3, true, false));
        assert!(!buttons.note(4, true, false));
        assert!(!buttons.note(4, false, false));
        // All count again.
        assert!(!buttons.note(1, false, true), "it was let go of");
        assert!(!buttons.note(3, false, true), "nobody heard of the press");
        assert!(buttons.note(3, false, true), "as ever");
        assert!(buttons.note(3, true, true));
        assert!(buttons.note(3, false, true));

        assert!(!buttons.note(5, true, false));
        assert!(buttons.note(5, true, true), "another press");
        assert!(buttons.note(5, false, true));

        for button in 0..1000 {
            buttons.note(button, true, true);
        }
        assert_eq!(buttons.let_go().len(), super::MOST_DOWN);
        assert_eq!(buttons.refused.len(), super::MOST_DOWN);
    }
}
