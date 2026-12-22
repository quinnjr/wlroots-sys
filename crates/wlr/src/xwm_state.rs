//! The state that an X11 window asks for before it is mapped.
//!
//! # The loss
//!
//! A client asks for its first state by setting `_NET_WM_STATE` before it maps
//! its window. wlroots reads the property when it is told of a change, which it
//! asks the X server to do once it has heard of the window. A client that
//! creates the window, sets the property and maps the window in one go, as most
//! do, is quicker. As the window is mapped, wlroots then writes the property
//! anew from what it knows, which is nothing, and what the client asked for is
//! gone before anything reads it.
//!
//! # The remedy
//!
//! [`adopt_requested_state`] reads the property when the client asks for the
//! window to be mapped, which is before wlroots lets it be, and notes the state
//! where wlroots would have. So wlroots writes back the same state, and the
//! client's other hints in it, such as to skip the taskbar, last as well.
//!
//! It waits for the X server's answer, as wlroots does for every property. It
//! is called from within wlroots' own handling of X11 events, which goes on to
//! those that libxcb queues meanwhile: the stall that `xwm_wake` is about
//! cannot come of it.
//!
//! The xcb functions are declared here for the reason that `xwm_wake` gives.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr::NonNull;

use crate::sys;

/// `xcb_intern_atom_cookie_t` and `xcb_get_property_cookie_t`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Cookie {
    sequence: c_uint,
}

/// `xcb_intern_atom_reply_t`.
#[repr(C)]
struct InternAtomReply {
    response_type: u8,
    pad0: u8,
    sequence: u16,
    length: u32,
    atom: u32,
}

/// `xcb_get_property_reply_t`.
#[repr(C)]
struct GetPropertyReply {
    response_type: u8,
    format: u8,
    sequence: u16,
    length: u32,
    type_: u32,
    bytes_after: u32,
    value_len: u32,
    pad0: [u8; 12],
}

// Read from `<xcb/xcb.h>` and `<xcb/xproto.h>` (libxcb 1.17). Keep this list
// minimal: each line is an unchecked claim about libxcb's ABI. The replies are
// the caller's to `free`.
unsafe extern "C" {
    fn xcb_connection_has_error(c: *mut sys::xcb_connection_t) -> c_int;
    fn xcb_intern_atom(
        c: *mut sys::xcb_connection_t,
        only_if_exists: u8,
        name_len: u16,
        name: *const c_char,
    ) -> Cookie;
    fn xcb_intern_atom_reply(
        c: *mut sys::xcb_connection_t,
        cookie: Cookie,
        error: *mut *mut c_void,
    ) -> *mut InternAtomReply;
    fn xcb_get_property(
        c: *mut sys::xcb_connection_t,
        delete: u8,
        window: u32,
        property: u32,
        type_: u32,
        long_offset: u32,
        long_length: u32,
    ) -> Cookie;
    fn xcb_get_property_reply(
        c: *mut sys::xcb_connection_t,
        cookie: Cookie,
        error: *mut *mut c_void,
    ) -> *mut GetPropertyReply;
    fn xcb_get_property_value(reply: *const GetPropertyReply) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

/// `XCB_ATOM_ATOM`, the type of the property.
const ATOM: u32 = 4;

/// How many states are read of a window, far more than there are.
const MOST_STATES: u32 = 64;

/// The property, and the states that wlroots keeps, in the order of [`note`].
const NAMES: [&str; 13] = [
    "_NET_WM_STATE",
    "_NET_WM_STATE_MODAL",
    "_NET_WM_STATE_FULLSCREEN",
    "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ",
    "_NET_WM_STATE_HIDDEN",
    "_NET_WM_STATE_STICKY",
    "_NET_WM_STATE_SHADED",
    "_NET_WM_STATE_SKIP_TASKBAR",
    "_NET_WM_STATE_SKIP_PAGER",
    "_NET_WM_STATE_ABOVE",
    "_NET_WM_STATE_BELOW",
    "_NET_WM_STATE_DEMANDS_ATTENTION",
];

/// Have `surface` keep the state that its client asks for in the window's
/// property, and none that is not in it. See the module docs. Does nothing if
/// the X server does not answer, as when the window is gone.
///
/// # Safety
///
/// `xwayland` must be a live `wlr_xwayland` and `surface` a live window of it,
/// used on the event-loop thread.
pub(crate) unsafe fn adopt_requested_state(
    xwayland: NonNull<sys::wlr_xwayland>,
    surface: NonNull<sys::wlr_xwayland_surface>,
) {
    // SAFETY: per this function's contract; the connection, when there is one,
    // is the window manager's own. Each reply is asked for once, is null or
    // libxcb's allocation, and is freed once, after its last use.
    unsafe {
        let conn = sys::wlr_xwayland_get_xwm_connection(xwayland.as_ptr());
        if conn.is_null() || xcb_connection_has_error(conn) != 0 {
            return;
        }
        let asked = NAMES.map(|name| {
            // Every name is a few dozen bytes long.
            xcb_intern_atom(conn, 0, name.len() as u16, name.as_ptr().cast())
        });
        let atoms = asked.map(|cookie| {
            let reply = xcb_intern_atom_reply(conn, cookie, std::ptr::null_mut());
            if reply.is_null() {
                return 0;
            }
            let atom = (*reply).atom;
            free(reply.cast());
            atom
        });
        if atoms.contains(&0) {
            return;
        }
        let window = (*surface.as_ptr()).window_id;
        let cookie = xcb_get_property(conn, 0, window, atoms[0], ATOM, 0, MOST_STATES);
        let reply = xcb_get_property_reply(conn, cookie, std::ptr::null_mut());
        if reply.is_null() {
            return;
        }
        let states: &[u32] = if (*reply).type_ == ATOM && (*reply).format == 32 {
            // For this format the length counts words, which are aligned as the
            // reply is.
            let value = xcb_get_property_value(reply).cast::<u32>();
            std::slice::from_raw_parts(value, (*reply).value_len as usize)
        } else {
            // There is no such property, or it is of another type.
            &[]
        };
        note(
            surface,
            std::array::from_fn(|n| states.contains(&atoms[n + 1])),
        );
        free(reply.cast());
    }
}

/// # Safety
///
/// `surface` must be live.
unsafe fn note(surface: NonNull<sys::wlr_xwayland_surface>, asked: [bool; NAMES.len() - 1]) {
    // SAFETY: by the contract; these are plain `bool` fields, which wlroots sets
    // from the same property.
    unsafe {
        let surface = surface.as_ptr();
        [
            (*surface).modal,
            (*surface).fullscreen,
            (*surface).maximized_vert,
            (*surface).maximized_horz,
            (*surface).minimized,
            (*surface).sticky,
            (*surface).shaded,
            (*surface).skip_taskbar,
            (*surface).skip_pager,
            (*surface).above,
            (*surface).below,
            (*surface).demands_attention,
        ] = asked;
    }
}
