//! Which globals a client sees, and may bind.

use std::borrow::Cow;
use std::ffi::{CStr, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::rc::{Rc, Weak};

use sys::wayland_sys::server::{wl_client, wl_global};

use crate::runtime::RuntimeInner;
use crate::security_context::credentials;
use crate::{Display, Error, Result, Runtime, sys};

unsafe extern "C" {
    /// libwayland's, which `wayland-sys` lacks. Since 1.2.
    fn wl_global_get_interface(
        global: *const wl_global,
    ) -> *const sys::wayland_sys::common::wl_interface;
}

type Filter = dyn Fn(&GlobalRequest<'_>) -> bool + Send;

/// What [`Runtime::set_global_filter`] was given. The display owns it.
pub(crate) struct GlobalFilter {
    runtime: Weak<RuntimeInner>,
    filter: Box<Filter>,
}

/// A client that is about to be told of a global, or to bind it, as the filter of
/// [`Runtime::set_global_filter`] is asked about it.
///
/// Added in 0.20.43.
pub struct GlobalRequest<'a> {
    interface: &'a str,
    client: NonNull<wl_client>,
    context: Option<SecurityContextRef<'a>>,
}

impl std::fmt::Debug for GlobalRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalRequest")
            .field("interface", &self.interface)
            .field("security_context", &self.context)
            .finish_non_exhaustive()
    }
}

impl<'a> GlobalRequest<'a> {
    /// The name of the global's interface, as in `zwlr_screencopy_manager_v1`.
    #[must_use]
    pub fn interface(&self) -> &'a str {
        self.interface
    }

    /// The security context that a sandbox attached to the client's connection.
    /// Never one without
    /// [`create_security_context_manager`](Runtime::create_security_context_manager),
    /// so `None` does not show that the client is outside of any sandbox.
    #[must_use]
    pub fn security_context(&self) -> Option<SecurityContextRef<'a>> {
        self.context
    }

    /// The process that made the client's socket, unless it has no number in the
    /// compositor's pid namespace. It need not be the one that uses the connection:
    /// see [`LayerSurface::pid`](crate::LayerSurface::pid) for what this proves.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.credentials().0.filter(|pid| *pid != 0)
    }

    /// The user that the process ran as.
    #[must_use]
    pub fn uid(&self) -> u32 {
        self.credentials().1
    }

    /// The group that the process ran as.
    #[must_use]
    pub fn gid(&self) -> u32 {
        self.credentials().2
    }

    fn credentials(&self) -> (Option<u32>, u32, u32) {
        // SAFETY: libwayland asks about a client that is live, and stays so for the
        // call, which `self` does not outlive.
        unsafe { credentials(self.client.cast()) }
    }
}

/// What a [`SecurityContext`](crate::SecurityContext) says, borrowed instead of
/// copied. It is what the sandbox claims: see there.
///
/// Added in 0.20.43.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityContextRef<'a> {
    sandbox_engine: Option<&'a CStr>,
    app_id: Option<&'a CStr>,
    instance_id: Option<&'a CStr>,
}

impl<'a> SecurityContextRef<'a> {
    /// The sandbox engine's reverse-DNS name, e.g. `"org.flatpak"`.
    #[must_use]
    pub fn sandbox_engine(&self) -> Option<Cow<'a, str>> {
        self.sandbox_engine.map(CStr::to_string_lossy)
    }

    /// The sandbox-specific application id.
    #[must_use]
    pub fn app_id(&self) -> Option<Cow<'a, str>> {
        self.app_id.map(CStr::to_string_lossy)
    }

    /// The sandbox-specific running-instance id.
    #[must_use]
    pub fn instance_id(&self) -> Option<Cow<'a, str>> {
        self.instance_id.map(CStr::to_string_lossy)
    }

    /// # Safety
    ///
    /// `state` must be live for `'a`, with strings that are null or end.
    unsafe fn of(state: &'a sys::wlr_security_context_v1_state) -> Self {
        // SAFETY: the caller's.
        let text = |raw: *const c_char| (!raw.is_null()).then(|| unsafe { CStr::from_ptr(raw) });
        Self {
            sandbox_engine: text(state.sandbox_engine),
            app_id: text(state.app_id),
            instance_id: text(state.instance_id),
        }
    }
}

impl Runtime {
    /// Have `filter` decide which globals a client sees. For one that it returns
    /// `false` for, the client is not told that the global is there, and it is
    /// disconnected if it tries to bind it all the same, by a name that it guessed.
    /// That there is one it can find out in this way, by what the error says if it
    /// guesses the wrong interface.
    ///
    /// That is for keeping what is meant for the desktop itself from an app in a
    /// sandbox:
    ///
    /// ```no_run
    /// # fn main() -> wlr::Result<()> {
    /// # let display = wlr::Display::new()?;
    /// # let runtime = wlr::Runtime::new()?;
    /// // Without this no client has a security context.
    /// runtime.create_security_context_manager(&display)?;
    /// runtime.set_global_filter(&display, |request| {
    ///     const FOR_THE_DESKTOP: [&str; 2] =
    ///         ["zwlr_layer_shell_v1", "zwlr_screencopy_manager_v1"];
    ///     request.security_context().is_none() || !FOR_THE_DESKTOP.contains(&request.interface())
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// It goes for every global of the display, also for one that is created later,
    /// and for every client, also Xwayland. Without a filter all of them see all.
    ///
    /// Call this before a client can connect, as what one has bound already it keeps.
    /// **The answer for a client and an interface must always be the same.** A client
    /// that was told of a global is not told that it goes if it may no longer see it.
    ///
    /// The filter is called for each global when a client asks what there is, for
    /// each client when a global is made or goes, and each time that one is bound. So
    /// have it be quick. It is `Send`, and so cannot use a `Runtime`: libwayland goes
    /// through its lists meanwhile. If it panics, the client does not see the global.
    /// Nor does one see any once every clone of this `Runtime` is gone.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] if `display` has a filter already.
    ///
    /// Added in 0.20.43.
    pub fn set_global_filter(
        &self,
        display: &Display,
        filter: impl Fn(&GlobalRequest<'_>) -> bool + Send + 'static,
    ) -> Result<()> {
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        let filter = Box::new(GlobalFilter {
            runtime: Rc::downgrade(&self.inner),
            filter: Box::new(filter),
        });
        let data = (&raw const *filter).cast_mut().cast::<c_void>();
        if display.global_filter.set(filter).is_err() {
            return Err(Error::Operation("Runtime::set_global_filter called twice"));
        }
        // SAFETY: the display is live. It owns the filter, never replaces it, and
        // drops it only after it has destroyed the `wl_display`. The box has its own
        // place on the heap, wherever the display is moved to.
        unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_display_set_global_filter,
                display.as_ptr().cast(),
                may_see,
                data
            );
        }
        Ok(())
    }
}

/// libwayland asks whether `client` may see `global`.
unsafe extern "C" fn may_see(
    client: *const wl_client,
    global: *const wl_global,
    data: *mut c_void,
) -> bool {
    // SAFETY: `data` is what `set_global_filter` gave, which is there for as long as
    // the display is. The client and the global are live for the call, and so are
    // the interface and the context, neither of which anything here can end.
    unsafe {
        let filter = &*data.cast_const().cast::<GlobalFilter>();
        let Some(inner) = filter.runtime.upgrade() else {
            return false;
        };
        let runtime = Runtime { inner };
        let Some(client) = NonNull::new(client.cast_mut()) else {
            return false;
        };
        let Ok(interface) = CStr::from_ptr((*wl_global_get_interface(global)).name).to_str() else {
            return false;
        };
        let context = runtime.security_context_manager_ptr().and_then(|manager| {
            let state = sys::wlr_security_context_manager_v1_lookup_client(
                manager.as_ptr(),
                client.as_ptr().cast(),
            );
            state.as_ref().map(|state| SecurityContextRef::of(state))
        });
        let request = GlobalRequest {
            interface,
            client,
            context,
        };
        // An unwind would end the process here.
        catch_unwind(AssertUnwindSafe(|| (filter.filter)(&request))).unwrap_or(false)
    }
}
