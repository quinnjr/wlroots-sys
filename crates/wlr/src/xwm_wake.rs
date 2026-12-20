//! A wake-up for wlroots' X11 window manager after it read from X outside its
//! own event handler.
//!
//! # The stall
//!
//! When an X11 window's Wayland surface arrives, wlroots associates the two
//! (`xwayland_surface_associate`) and reads the window's properties there with
//! blocking replies. That runs from a *Wayland* event, not from the handler on
//! the window manager's X11 socket. While libxcb waits for those replies it
//! reads every event the X server sent meanwhile into its own queue, so the
//! socket is no longer readable afterwards. wlroots up to 0.20.3 looks at that
//! queue only when the socket becomes readable (upstream fixed it in
//! wlroots!5520, not yet in a 0.20 release), so an event such as the window's
//! `MapRequest` stays queued until unrelated X traffic arrives: on a quiet
//! display, possibly forever, and the window never appears.
//!
//! # The wake
//!
//! [`wake_xwm`] sends the window manager one `ClientMessage` through the X
//! server. It goes to the root window with `SubstructureRedirect` as its only
//! mask, which exactly one client can select: the window manager. Its arrival
//! makes the socket readable, and wlroots then handles everything queued ahead
//! of it. The message has type `None`, which means nothing to wlroots (a
//! wlroots with the fix just ignores one more message) or to anyone else.
//!
//! # Why the xcb functions are declared here
//!
//! `wlr-sys` binds `wlr_.*` only, so `xcb_connection_t` is bound but no xcb
//! function is. As with pixman in `region.rs`, the few entry points needed are
//! declared below rather than widening `wlr-sys`' frozen surface, and
//! `crates/wlr/build.rs` probes `xcb` to put `-lxcb` on the link line.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr::NonNull;

use crate::sys;

/// The first field of `xcb_screen_t`, the only one read here.
#[repr(C)]
struct ScreenHead {
    root: u32,
}

/// `xcb_screen_iterator_t`.
#[repr(C)]
struct ScreenIterator {
    data: *const ScreenHead,
    rem: c_int,
    index: c_int,
}

/// `xcb_void_cookie_t`.
#[repr(C)]
struct VoidCookie {
    _sequence: c_uint,
}

// Read from `<xcb/xcb.h>` and `<xcb/xproto.h>` (libxcb 1.17). Keep this list
// minimal: each line is an unchecked claim about libxcb's ABI.
unsafe extern "C" {
    fn xcb_connection_has_error(c: *mut sys::xcb_connection_t) -> c_int;
    fn xcb_get_setup(c: *mut sys::xcb_connection_t) -> *const c_void;
    fn xcb_setup_roots_iterator(setup: *const c_void) -> ScreenIterator;
    fn xcb_send_event(
        c: *mut sys::xcb_connection_t,
        propagate: u8,
        destination: u32,
        event_mask: u32,
        event: *const c_char,
    ) -> VoidCookie;
    fn xcb_flush(c: *mut sys::xcb_connection_t) -> c_int;
}

/// `XCB_CLIENT_MESSAGE`.
const CLIENT_MESSAGE: u8 = 33;
/// `XCB_EVENT_MASK_SUBSTRUCTURE_REDIRECT`.
const SUBSTRUCTURE_REDIRECT: u32 = 1 << 20;

/// The `ClientMessage` [`wake_xwm`] sends: type `None`, format 32, no data.
fn wake_message(root: u32) -> [u8; 32] {
    let mut event = [0u8; 32];
    event[0] = CLIENT_MESSAGE;
    event[1] = 32;
    // Bytes 2..4 are the sequence number, which the server fills in.
    event[4..8].copy_from_slice(&root.to_ne_bytes());
    // Bytes 8..12 are the type, `None`; the 20 data bytes stay zero.
    event
}

/// Make wlroots' window manager handle whatever libxcb has queued for it. See
/// the module docs. Does nothing while the window manager isn't running.
///
/// # Safety
///
/// `xwayland` must be a live `wlr_xwayland`, used on the event-loop thread.
pub(crate) unsafe fn wake_xwm(xwayland: NonNull<sys::wlr_xwayland>) {
    // SAFETY: per this function's contract; the connection, when there is
    // one, is the window manager's own and lives as long as `xwayland`'s xwm.
    unsafe {
        let conn = sys::wlr_xwayland_get_xwm_connection(xwayland.as_ptr());
        if conn.is_null() || xcb_connection_has_error(conn) != 0 {
            return;
        }
        let setup = xcb_get_setup(conn);
        if setup.is_null() {
            return;
        }
        let screens = xcb_setup_roots_iterator(setup);
        if screens.rem < 1 || screens.data.is_null() {
            return;
        }
        let event = wake_message((*screens.data).root);
        xcb_send_event(
            conn,
            0,
            (*screens.data).root,
            SUBSTRUCTURE_REDIRECT,
            event.as_ptr().cast(),
        );
        xcb_flush(conn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_is_a_client_message_of_no_type_to_the_root() {
        let event = wake_message(0x1234_5678);
        assert_eq!(event[0], CLIENT_MESSAGE);
        assert_eq!(event[1], 32, "format");
        assert_eq!(&event[4..8], &0x1234_5678u32.to_ne_bytes(), "window");
        assert!(event[8..].iter().all(|b| *b == 0), "type None, no data");
    }
}
