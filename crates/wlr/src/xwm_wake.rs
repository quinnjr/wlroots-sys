//! A wake-up for wlroots' X11 window manager when libxcb may hold events that it
//! has not looked at.
//!
//! # The stall
//!
//! libxcb reads whatever the X server sent, events too, not only when it is asked
//! for events: also while it waits for a reply, and while it writes
//! (`xcb_flush`). It keeps those events in a queue of its own, and the socket is
//! no longer readable afterwards. wlroots up to 0.20.3 looks at that queue only
//! when the socket is readable (upstream fixed it in wlroots!5520, not yet in a
//! 0.20 release). So a window's `MapRequest`, or the news that an X11 program
//! copied something, stays there until unrelated X traffic arrives: on a quiet
//! display, possibly for ever.
//!
//! wlroots writes to X from nearly every call that touches an X11 window, and
//! waits for replies when the window's surface arrives. Those need not come from
//! its own handling of X11 events, which empties the queue at its end but for
//! what its last flush reads.
//!
//! # The wake
//!
//! There is no asking libxcb whether its queue is empty, but there is for how
//! many bytes it has read. [`watch`] notes that number at every event wlroots
//! takes from the queue, which it does until none is left. A larger number later
//! says that something was read since. [`wake_xwm`] compares the two before each
//! turn of the loop, which may block, and then sends the window manager one
//! `ClientMessage` through the X server. It goes to the root window with
//! `SubstructureRedirect` as its only mask, which exactly one client can select:
//! the window manager. Its arrival makes the socket readable, and wlroots then
//! handles everything queued ahead of it.
//!
//! What was read may have been a reply only, and then the message was sent for
//! nothing. It never causes another one: it is noted as any event is, and is kept
//! from wlroots, which would ask for the name of its type when logging. The same
//! goes for a wlroots with the fix. As it is the window manager's own connection
//! that is used, an Xwayland without clients still ends when it is due.
//!
//! # Never waiting for X
//!
//! `xcb_flush` waits until everything is written, and the X server may not be
//! reading, as it is busy or stopped. So as wlroots does, this
//! writes only if the socket has room, and otherwise says that the wake is
//! still to be sent, for the loop to come back soon.
//!
//! Room for some of it is room for all. Linux reports a socket as writable while
//! at most a quarter of its buffer is taken, which is 208 KiB unless configured
//! otherwise, and libxcb holds back 16 KiB at most.
//!
//! # Why the xcb functions are declared here
//!
//! `wlr-sys` binds `wlr_.*` only, so `xcb_connection_t` is bound but no xcb
//! function is. As with pixman in `region.rs`, the few entry points needed are
//! declared below rather than widening `wlr-sys`' frozen surface, and
//! `crates/wlr/build.rs` probes `xcb` to put `-lxcb` on the link line.

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_short, c_uint, c_ulong, c_void};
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
    fn xcb_get_file_descriptor(c: *mut sys::xcb_connection_t) -> c_int;
    fn xcb_flush(c: *mut sys::xcb_connection_t) -> c_int;
    // Since libxcb 1.14.
    fn xcb_total_read(c: *mut sys::xcb_connection_t) -> u64;
}

/// `struct pollfd`.
#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

// From `<poll.h>`.
unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
}

const POLLOUT: c_short = 4;

/// Whether what libxcb has to write can be written without waiting.
///
/// # Safety
///
/// `conn` must be a live connection without an error.
unsafe fn has_room(conn: *mut sys::xcb_connection_t) -> bool {
    // SAFETY: the caller guarantees the connection, which owns the descriptor, and
    // `poll` is given one entry.
    unsafe {
        let mut socket = PollFd {
            fd: xcb_get_file_descriptor(conn),
            events: POLLOUT,
            revents: 0,
        };
        poll(&raw mut socket, 1, 0) == 1 && socket.revents & POLLOUT != 0
    }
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

/// Whether `event` is what [`wake_message`] makes, as it arrives.
fn is_wake(event: &[u8; 32]) -> bool {
    // The top bit says that a client sent it.
    event[0] == CLIENT_MESSAGE | 0x80 && event[1] == 32 && event[8..].iter().all(|b| *b == 0)
}

/// What is known of the bytes that libxcb has read for the window manager. In
/// the `data` of its `wlr_xwayland`, which frees it at its end.
#[repr(C)]
struct Watch {
    /// First, so that a pointer to it is one to the whole.
    destroy: sys::wl_listener,
    /// How many there were when wlroots last took an event. All events that came
    /// with those have been handled by the end of that turn of the loop.
    handled: Cell<u64>,
    /// How many there were when the last wake was sent. As long as there are no
    /// more, it is on its way.
    woken: Cell<Option<u64>>,
}

impl Watch {
    fn new() -> Self {
        Self {
            destroy: sys::wl_listener {
                link: sys::wl_list {
                    prev: std::ptr::null_mut(),
                    next: std::ptr::null_mut(),
                },
                notify: on_xwayland_destroy,
            },
            handled: Cell::new(0),
            woken: Cell::new(None),
        }
    }
}

/// Prepare for [`wake_xwm`].
///
/// # Safety
///
/// `xwayland` must be a live `wlr_xwayland` that is new, and used on the
/// event-loop thread.
pub(crate) unsafe fn watch(xwayland: NonNull<sys::wlr_xwayland>) {
    let xwayland = xwayland.as_ptr();
    let watch = Box::into_raw(Box::new(Watch::new()));
    // SAFETY: the caller guarantees `xwayland`, whose `data` and event handler
    // are for its creator to use. The watch lives until its `destroy`.
    unsafe {
        (*xwayland).data = watch.cast();
        (*xwayland).user_event_handler = Some(on_event);
        sys::wl_signal_add(
            &raw mut (*xwayland).events.destroy,
            &raw mut (*watch).destroy,
        );
    }
}

unsafe extern "C" fn on_xwayland_destroy(l: *mut sys::wl_listener, _: *mut c_void) {
    // SAFETY: `watch` linked the first field of a `Watch` that came from a box,
    // and nothing uses that after this.
    unsafe {
        crate::backend::remove_listener(l);
        drop(Box::from_raw(l.cast::<Watch>()));
    }
}

/// wlroots took `event` from the queue, and handles it unless this returns true.
unsafe extern "C" fn on_event(
    xwayland: *mut sys::wlr_xwayland,
    event: *mut sys::xcb_generic_event_t,
) -> bool {
    // SAFETY: wlroots calls this with an `xwayland` that `watch` was given, with
    // a window manager, and with an event, which has at least 32 bytes.
    unsafe {
        let watch = (*xwayland).data.cast::<Watch>();
        let conn = sys::wlr_xwayland_get_xwm_connection(xwayland);
        (*watch).handled.set(xcb_total_read(conn));
        is_wake(&*event.cast::<[u8; 32]>())
    }
}

/// Make wlroots' window manager handle whatever libxcb may have queued for it.
/// See the module docs. Does nothing while the window manager isn't running.
///
/// Returns whether that is still to be done, as X takes nothing at the moment.
/// Then call this again soon, whether or not anything happens.
///
/// # Safety
///
/// `xwayland` must be a live `wlr_xwayland` that [`watch`] was given, used on the
/// event-loop thread outside its handling of X11 events.
#[must_use]
pub(crate) unsafe fn wake_xwm(xwayland: NonNull<sys::wlr_xwayland>) -> bool {
    // SAFETY: per this function's contract; the connection, when there is
    // one, is the window manager's own and lives as long as `xwayland`'s xwm.
    unsafe {
        let conn = sys::wlr_xwayland_get_xwm_connection(xwayland.as_ptr());
        wake_if_read(conn, &*(*xwayland.as_ptr()).data.cast::<Watch>())
    }
}

/// [`wake_xwm`] for its connection.
///
/// # Safety
///
/// `conn` must be null or a live connection, and `watch` be kept for it.
unsafe fn wake_if_read(conn: *mut sys::xcb_connection_t, watch: &Watch) -> bool {
    // SAFETY: the caller guarantees the connection. The setup and the screens in
    // it are its own, and live as long.
    unsafe {
        if conn.is_null() || xcb_connection_has_error(conn) != 0 {
            // The next one counts from zero.
            watch.handled.set(0);
            watch.woken.set(None);
            return false;
        }
        let read = xcb_total_read(conn);
        if read == watch.handled.get() || Some(read) == watch.woken.get() {
            return false;
        }
        let setup = xcb_get_setup(conn);
        if setup.is_null() {
            return false;
        }
        let screens = xcb_setup_roots_iterator(setup);
        if screens.rem < 1 || screens.data.is_null() {
            return false;
        }
        if !has_room(conn) {
            return true;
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
        // Not from before: what that read came ahead of the wake, which another
        // one would only read into the queue again.
        watch.woken.set(Some(xcb_total_read(conn)));
        false
    }
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::*;

    unsafe extern "C" {
        fn xcb_connect_to_fd(fd: c_int, auth: *mut c_void) -> *mut sys::xcb_connection_t;
        fn xcb_disconnect(c: *mut sys::xcb_connection_t);
    }

    /// A connection to an X server that is this test.
    struct Fake {
        conn: *mut sys::xcb_connection_t,
        server: UnixStream,
    }

    impl Fake {
        fn new() -> Self {
            let (mut server, client) = UnixStream::pair().expect("a pair");
            // Version 11, with a screen as the 18 words after the fixed 8, and in
            // that no more than the root.
            let mut setup = vec![0u8; 8 + 32 + 40];
            setup[0] = 1;
            setup[2..4].copy_from_slice(&11u16.to_ne_bytes());
            setup[6..8].copy_from_slice(&18u16.to_ne_bytes());
            setup[16..20].copy_from_slice(&0x1f_ffffu32.to_ne_bytes());
            setup[26..28].copy_from_slice(&u16::MAX.to_ne_bytes());
            setup[28] = 1;
            setup[40..44].copy_from_slice(&0x123u32.to_ne_bytes());
            let answers = std::thread::spawn(move || {
                server.read_exact(&mut [0; 12]).expect("the question");
                server.write_all(&setup).expect("send");
                server
            });
            // SAFETY: a socket that the connection owns from here on.
            let conn = unsafe { xcb_connect_to_fd(client.into_raw_fd(), std::ptr::null_mut()) };
            // SAFETY: never null, and live until this is dropped.
            assert_eq!(unsafe { xcb_connection_has_error(conn) }, 0);
            let server = answers.join().expect("it answers");
            server.set_nonblocking(true).expect("nonblocking");
            Self { conn, server }
        }

        /// Send an event. Any will do.
        fn event(&mut self) {
            self.server.write_all(&wake_message(0)).expect("send");
        }

        fn read(&self) -> u64 {
            // SAFETY: the connection is live.
            unsafe { xcb_total_read(self.conn) }
        }

        /// How many wakes `watch` has it send.
        fn wakes(&mut self, watch: &Watch) -> usize {
            // SAFETY: the connection is live, and the only one of `watch`.
            let unsent = unsafe { wake_if_read(self.conn, watch) };
            assert!(!unsent, "there is room");
            self.received()
        }

        /// How many events it has sent since the last time.
        fn received(&mut self) -> usize {
            let mut sent = Vec::new();
            let end = self.server.read_to_end(&mut sent).expect_err("still open");
            assert_eq!(end.kind(), ErrorKind::WouldBlock);
            assert_eq!(sent.len() % 44, 0, "`SendEvent`s");
            sent.len() / 44
        }
    }

    impl Fake {
        /// Send an event, but for writing it.
        fn send(&self) {
            // SAFETY: the connection is live, and an event has 32 bytes.
            unsafe { xcb_send_event(self.conn, 0, 1, 0, wake_message(1).as_ptr().cast()) };
        }

        fn has_room(&self) -> bool {
            // SAFETY: the connection is live.
            unsafe { has_room(self.conn) }
        }

        /// Write events until there is no more room, and return how many.
        fn fill(&self) -> usize {
            let mut sent = 0;
            while self.has_room() {
                self.send();
                // SAFETY: the connection is live, and there is room.
                unsafe { xcb_flush(self.conn) };
                sent += 1;
            }
            sent
        }

        /// What [`wake_if_read`] returns, and whether it did so by itself. If not,
        /// the server makes room after a while.
        fn wakes_at_once(&self, watch: &Watch) -> (bool, bool) {
            let mut server = self.server.try_clone().expect("another");
            let (done, is_done) = std::sync::mpsc::channel();
            let rescue = std::thread::spawn(move || {
                let in_time = is_done.recv_timeout(Duration::from_secs(5)).is_ok();
                if !in_time {
                    let _ = server.read_to_end(&mut Vec::new());
                }
                in_time
            });
            // SAFETY: the connection is live, and the only one of `watch`.
            let unsent = unsafe { wake_if_read(self.conn, watch) };
            let _ = done.send(());
            (unsent, rescue.join().expect("the rescue"))
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            // SAFETY: the connection is live, and not used again.
            unsafe { xcb_disconnect(self.conn) };
        }
    }

    #[test]
    fn there_is_one_wake_for_what_was_read_unhandled() {
        let mut x = Fake::new();
        let watch = Watch::new();
        watch.handled.set(x.read());
        assert_eq!(x.wakes(&watch), 0, "nothing was read");

        watch.handled.set(1);
        // This one is read as the wake is written, and so comes ahead of it.
        x.event();
        let before = x.read();
        assert_eq!(x.wakes(&watch), 1);
        assert_eq!(x.read(), before + 32, "read by the flush");
        assert_eq!(x.wakes(&watch), 0, "it is on its way");

        watch.handled.set(x.read());
        assert_eq!(x.wakes(&watch), 0, "all is handled");
        // The next is not missed for having been woken before.
        watch.handled.set(1);
        watch.woken.set(Some(before));
        assert_eq!(x.wakes(&watch), 1);
    }

    #[test]
    fn a_wake_waits_for_room_without_blocking() {
        let mut x = Fake::new();
        let watch = Watch::new();
        watch.handled.set(1);
        let sent = x.fill();
        // This has to wait, too.
        x.send();
        for _ in 0..3 {
            assert_eq!(x.wakes_at_once(&watch), (true, true));
        }
        assert_eq!(watch.woken.get(), None);
        assert_eq!(x.received(), sent, "nothing was written");

        assert_eq!(x.wakes(&watch), 2, "what waited, and the wake");
        assert_eq!(x.wakes(&watch), 0);
    }

    /// The least room there can be, for the most that libxcb keeps.
    #[test]
    fn a_wake_that_finds_room_takes_all_that_waits_along() {
        let mut x = Fake::new();
        let watch = Watch::new();
        watch.handled.set(1);
        let mut sent = x.fill();
        let mut one = [0; 44];
        while !x.has_room() {
            x.server.read_exact(&mut one).expect("there is more");
            sent -= 1;
        }
        // Of 16384 bytes, with the wake.
        let waiting = 16384 / 44 - 1;
        for _ in 0..waiting {
            x.send();
        }
        assert_eq!(x.wakes_at_once(&watch), (false, true));
        assert_eq!(x.received(), sent + waiting + 1);
    }

    #[test]
    fn the_wake_is_a_client_message_of_no_type_to_the_root() {
        let event = wake_message(0x1234_5678);
        assert_eq!(event[0], CLIENT_MESSAGE);
        assert_eq!(event[1], 32, "format");
        assert_eq!(&event[4..8], &0x1234_5678u32.to_ne_bytes(), "window");
        assert!(event[8..].iter().all(|b| *b == 0), "type None, no data");
        assert!(!is_wake(&event), "not sent yet");
        let mut arrived = event;
        arrived[0] |= 0x80;
        arrived[2] = 7;
        assert!(is_wake(&arrived));
        arrived[8] = 1;
        assert!(!is_wake(&arrived), "of a type");
    }
}
