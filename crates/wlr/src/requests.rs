//! Seeing to requests of wlroots' own objects before it does.
//!
//! wlroots 0.20.3 crashes on some requests that any client may send. There is no hook
//! before them, but libwayland can call one function for all requests of an object, a
//! dispatcher, and wlroots' own functions can be called from there.

use std::ffi::{CStr, c_int, c_void};

use crate::sys;
use sys::wayland_sys::common::{wl_argument, wl_interface, wl_message};
use sys::wayland_sys::ffi_dispatch;
// The macro takes the functions from here, unless libwayland is loaded at run time.
#[allow(unused_imports)]
use sys::wayland_sys::server::*;

pub(crate) type Client = sys::wayland_sys::server::wl_client;
pub(crate) type Resource = sys::wayland_sys::server::wl_resource;

/// What libwayland calls for each request: with wlroots' implementation, the resource,
/// the number of the request, and its arguments.
pub(crate) type Dispatcher = unsafe extern "C" fn(
    *const c_void,
    *mut c_void,
    u32,
    *const wl_message,
    *const wl_argument,
) -> c_int;

/// The start of a `wl_resource`, as `wayland-server.h` has it. libwayland can't change
/// that, as programs were built with it.
#[repr(C)]
struct ResourceStart {
    interface: *const c_void,
    implementation: *const c_void,
    id: u32,
    destroy: Option<sys::wayland_sys::server::wl_resource_destroy_func_t>,
}

/// Have the requests of this object go by `dispatcher`, or leave it as it is if it is
/// not what is expected: of the interface of this name, and with no destructor, which
/// wlroots sets for none of those that this is for.
///
/// # Safety
/// `resource` must be live, and one whose implementation wlroots has just set. The
/// dispatcher must be for that interface.
pub(crate) unsafe fn take(
    resource: *mut sys::wl_resource,
    interface: &CStr,
    dispatcher: Dispatcher,
) {
    // libwayland goes by the name.
    let interface = wl_interface {
        name: interface.as_ptr(),
        version: 0,
        request_count: 0,
        requests: std::ptr::null(),
        event_count: 0,
        events: std::ptr::null(),
    };
    let resource = resource.cast::<Resource>();
    // SAFETY: the resource is live, and begins as said. libwayland is asked whether the
    // implementation read is what it has, and nothing is changed if not. What it has is
    // kept: the implementation, by which wlroots knows its own, and the data.
    unsafe {
        let start = &*resource.cast::<ResourceStart>();
        let implementation = start.implementation;
        if start.destroy.is_some()
            || ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_instance_of,
                resource,
                &raw const interface,
                implementation
            ) == 0
        {
            return;
        }
        let data = ffi_dispatch!(
            sys::wayland_sys::server::wayland_server_handle(),
            wl_resource_get_user_data,
            resource
        );
        ffi_dispatch!(
            sys::wayland_sys::server::wayland_server_handle(),
            wl_resource_set_dispatcher,
            resource,
            dispatcher,
            implementation,
            data,
            None
        );
    }
}

/// What a [`Dispatcher`] is called with, for wlroots' own function.
pub(crate) struct Request {
    pub(crate) client: *mut Client,
    pub(crate) resource: *mut Resource,
    args: *const wl_argument,
}

impl Request {
    /// # Safety
    /// What libwayland calls a dispatcher with, and only during that call.
    pub(crate) unsafe fn new(target: *mut c_void, args: *const wl_argument) -> Self {
        let resource = target.cast::<Resource>();
        // SAFETY: the target of a request is its resource, which is live.
        let client = unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_get_client,
                resource
            )
        };
        Self {
            client,
            resource,
            args,
        }
    }

    /// The resource of the object that argument `n` is.
    ///
    /// # Safety
    /// It must be one by the protocol, by which libwayland has checked it.
    pub(crate) unsafe fn object(&self, n: usize) -> *mut Resource {
        // SAFETY: the caller's.
        unsafe { (*self.args.add(n)).o.cast_mut().cast() }
    }

    /// # Safety
    /// As for [`object`](Self::object), with `uint`.
    pub(crate) unsafe fn uint(&self, n: usize) -> u32 {
        // SAFETY: the caller's.
        unsafe { (*self.args.add(n)).u }
    }

    /// # Safety
    /// As for [`object`](Self::object), with `int`.
    pub(crate) unsafe fn int(&self, n: usize) -> i32 {
        // SAFETY: the caller's.
        unsafe { (*self.args.add(n)).i }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::Write;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

    use super::*;

    thread_local! {
        static CALLED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    fn called(what: &'static str) {
        CALLED.with_borrow_mut(|called| called.push(what));
    }

    unsafe extern "C" fn theirs(_: *mut Client, _: *mut Resource) {
        called("theirs");
    }

    unsafe extern "C" fn destructor(_: *mut Resource) {
        called("destructor");
    }

    unsafe extern "C" fn ours(
        _: *const c_void,
        _: *mut c_void,
        _: u32,
        _: *const wl_message,
        _: *const wl_argument,
    ) -> c_int {
        called("ours");
        0
    }

    /// Who is called for a request of an object, and at its end, after `take` for one
    /// of this name.
    fn who(name: &CStr, destroy: Option<wl_resource_destroy_func_t>) -> Vec<&'static str> {
        let message = wl_message {
            name: c"ask".as_ptr(),
            signature: c"".as_ptr(),
            types: std::ptr::null(),
        };
        let interface = wl_interface {
            name: c"thing".as_ptr(),
            version: 1,
            request_count: 1,
            requests: &raw const message,
            event_count: 0,
            events: std::ptr::null(),
        };
        let implementation: [unsafe extern "C" fn(*mut Client, *mut Resource); 1] = [theirs];
        let display = crate::Display::new().expect("display");
        let (mut client, server) = UnixStream::pair().expect("a pair of sockets");
        // SAFETY: all that libwayland is given stays until the client is destroyed, and
        // it takes the socket. An object of id 2 is the first that a client can make.
        unsafe {
            let raw = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_create,
                display.as_ptr().cast(),
                server.into_raw_fd()
            );
            let resource = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_create,
                raw,
                &raw const interface,
                1,
                2
            );
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_set_implementation,
                resource,
                implementation.as_ptr().cast(),
                std::ptr::null_mut(),
                destroy
            );
            take(resource.cast(), name, ours);
            for word in [2_u32, 8 << 16] {
                client.write_all(&word.to_ne_bytes()).expect("a request");
            }
            let event_loop = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_display_get_event_loop,
                display.as_ptr().cast()
            );
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_event_loop_dispatch,
                event_loop,
                1000
            );
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_destroy,
                raw
            );
        }
        CALLED.take()
    }

    /// If wlroots, or how libwayland begins a resource, were to change, it would be as
    /// without this module.
    // Mutation checks: do not look at the destructor; take one of another name; take
    // none.
    #[test]
    fn only_what_is_as_expected_is_taken() {
        assert_eq!(who(c"thing", None), ["ours"]);
        assert_eq!(who(c"another", None), ["theirs"]);
        assert_eq!(who(c"thing", Some(destructor)), ["theirs", "destructor"]);
    }
}
