//! Which buffer of a client's a surface shows.
//!
//! wlroots forgets. It uploads a buffer when a commit is applied and gives it
//! back to the client. The next buffer goes into the same texture if nobody else
//! holds that, and `wlr_client_buffer.source` still names the first. A client
//! that draws into two buffers in turns so leaves an old frame there, and the one
//! that is on the screen nowhere. Nothing needs to know until the texture is
//! gone, with the GPU: then the client's memory is all that is left of it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::rc::Rc;

use crate::backend::{Registration, context_of};
use crate::runtime::RuntimeInner;
use crate::{Runtime, sys};

/// A client's buffer, for as long as there is one. It is not locked: the client
/// is to get it back, and would wait for it.
struct WeakBuffer(Box<Watched>);

struct Watched {
    /// R, G, B and A of a buffer that has only that, one of
    /// `wp_single_pixel_buffer_manager_v1`. A client need not keep it, and
    /// wlroots goes on to draw it from memory just the same.
    pixel: Option<[u8; 4]>,
    buffer: Cell<Option<NonNull<sys::wlr_buffer>>>,
    destroy: RefCell<Option<Registration>>,
}

impl WeakBuffer {
    /// # Safety
    ///
    /// `buffer` must be live.
    unsafe fn new(buffer: NonNull<sys::wlr_buffer>) -> Self {
        // SAFETY: the caller guarantees the buffer; null says it is another kind.
        let single =
            unsafe { sys::wlr_single_pixel_buffer_v1_try_from_buffer(buffer.as_ptr()).as_ref() };
        let pixel = single.map(|single| {
            [single.r, single.g, single.b, single.a]
                .map(|full| (u64::from(full) * 0xff / u64::from(u32::MAX)) as u8)
        });
        let watched = Box::new(Watched {
            pixel,
            buffer: Cell::new(Some(buffer)),
            destroy: RefCell::new(None),
        });
        // SAFETY: the caller guarantees the buffer. The listener goes with the
        // box that it names or, before the buffer does, in its callback.
        let destroy = unsafe {
            Registration::link_bare(
                &raw mut (*buffer.as_ptr()).events.destroy,
                on_buffer_destroy,
                (&raw const *watched).cast(),
                std::ptr::null(),
            )
        };
        *watched.destroy.borrow_mut() = Some(destroy);
        WeakBuffer(watched)
    }
}

unsafe extern "C" fn on_buffer_destroy(l: *mut sys::wl_listener, _: *mut std::ffi::c_void) {
    // SAFETY: linked by `WeakBuffer::new` with the box that holds it. Unlinking
    // the firing listener is sound: libwayland's walk has moved past it.
    unsafe {
        let watched = &*context_of(l).cast::<Watched>();
        watched.buffer.set(None);
        let destroy = watched.destroy.take();
        drop(destroy);
    }
}

/// Where to get from what a surface shows, but for its texture.
#[derive(Clone, Copy, Default)]
pub(crate) struct Shown {
    /// The client's buffer, if there still is one.
    pub(crate) buffer: Option<NonNull<sys::wlr_buffer>>,
    /// All of its pixels, if that is one. R, G, B and A.
    pub(crate) pixel: Option<[u8; 4]>,
}

/// The buffers of one surface.
pub(crate) struct SurfaceBuffers {
    runtime: *const RuntimeInner,
    surface: NonNull<sys::wlr_surface>,
    /// Those that were committed, oldest first, by the number of the commit. One
    /// may be applied much later, as that of a synchronised subsurface.
    committed: RefCell<VecDeque<(u32, Option<WeakBuffer>)>>,
    /// That of the last commit that was applied.
    shown: RefCell<Option<WeakBuffer>>,
    /// The surface's `client_commit`, `commit` and `destroy`.
    watch: RefCell<Option<[Registration; 3]>>,
}

impl SurfaceBuffers {
    /// What is known of the pixels that are on the screen.
    pub(crate) fn shown(&self) -> Shown {
        match self.shown.borrow().as_ref() {
            Some(WeakBuffer(watched)) => Shown {
                buffer: watched.buffer.get(),
                pixel: watched.pixel,
            },
            None => Shown::default(),
        }
    }
}

/// Follow the buffers of every surface that `compositor` makes from here on.
///
/// # Safety
///
/// `compositor` must be live, and no client have a surface yet.
pub(crate) unsafe fn watch_compositor(runtime: &Runtime, compositor: NonNull<sys::wlr_compositor>) {
    let inner = Rc::as_ptr(&runtime.inner).cast();
    // SAFETY: the compositor is live, and the runtime outlives its own cell,
    // which holds the registrations until the compositor goes.
    let watch = unsafe {
        let events = &raw mut (*compositor.as_ptr()).events;
        let null = std::ptr::null();
        [
            Registration::link_bare(&raw mut (*events).new_surface, on_new_surface, inner, null),
            Registration::link_bare(
                &raw mut (*events).destroy,
                on_compositor_destroy,
                inner,
                null,
            ),
        ]
    };
    *runtime.inner.compositor_watch.borrow_mut() = Some(watch);
}

/// It goes with its display, and wlroots asserts that nobody listens to it then.
unsafe extern "C" fn on_compositor_destroy(l: *mut sys::wl_listener, _: *mut std::ffi::c_void) {
    // SAFETY: linked by `watch_compositor` with the runtime that holds the
    // registration. For the unlinking see `on_buffer_destroy`.
    unsafe {
        let watch = (*context_of(l).cast::<RuntimeInner>())
            .compositor_watch
            .take();
        drop(watch);
    }
}

unsafe extern "C" fn on_new_surface(l: *mut sys::wl_listener, data: *mut std::ffi::c_void) {
    // SAFETY: as in `on_compositor_destroy`. The data is the new surface, whose
    // signals are initialised. The registrations go with the box they name,
    // which the table keeps until the surface goes, or the runtime.
    unsafe {
        let runtime = context_of(l).cast::<RuntimeInner>();
        let Some(surface) = NonNull::new(data.cast::<sys::wlr_surface>()) else {
            return;
        };
        let buffers = Box::new(SurfaceBuffers {
            runtime,
            surface,
            committed: RefCell::new(VecDeque::new()),
            shown: RefCell::new(None),
            watch: RefCell::new(None),
        });
        let context = (&raw const *buffers).cast();
        let events = &raw mut (*surface.as_ptr()).events;
        let null = std::ptr::null();
        *buffers.watch.borrow_mut() = Some([
            Registration::link_bare(
                &raw mut (*events).client_commit,
                on_client_commit,
                context,
                null,
            ),
            Registration::link_bare(&raw mut (*events).commit, on_commit, context, null),
            Registration::link_bare(&raw mut (*events).destroy, on_destroy, context, null),
        ]);
        let displaced = (*runtime)
            .surface_buffers
            .borrow_mut()
            .insert(surface, buffers);
        drop(displaced);
    }
}

/// Whether `state` comes with another buffer, or with none in place of one.
fn has_buffer_change(state: &sys::wlr_surface_state) -> bool {
    state.committed & sys::wlr_surface_state_field::WLR_SURFACE_STATE_BUFFER.0 != 0
}

/// The last moment to see what the client commits: once it is applied and
/// uploaded, `current.buffer` is null.
unsafe extern "C" fn on_client_commit(l: *mut sys::wl_listener, _: *mut std::ffi::c_void) {
    // SAFETY: linked by `on_new_surface` with the box that holds it, whose
    // surface is live. A pending buffer is locked by the pending state.
    unsafe {
        let buffers = &*context_of(l).cast::<SurfaceBuffers>();
        let pending = &(*buffers.surface.as_ptr()).pending;
        let mut committed = buffers.committed.borrow_mut();
        // A commit that was rejected left its number to this one.
        committed.retain(|(seq, _)| *seq != pending.seq);
        if has_buffer_change(pending) {
            let buffer = NonNull::new(pending.buffer).map(|buffer| WeakBuffer::new(buffer));
            committed.push_back((pending.seq, buffer));
        }
    }
}

unsafe extern "C" fn on_commit(l: *mut sys::wl_listener, _: *mut std::ffi::c_void) {
    // SAFETY: as in `on_client_commit`.
    unsafe {
        let buffers = &*context_of(l).cast::<SurfaceBuffers>();
        let current = &(*buffers.surface.as_ptr()).current;
        if !has_buffer_change(current) {
            return;
        }
        let mut committed = buffers.committed.borrow_mut();
        // They are applied in the order they were made in.
        while let Some((seq, buffer)) = committed.pop_front() {
            if seq == current.seq {
                *buffers.shown.borrow_mut() = buffer;
                break;
            }
        }
    }
}

unsafe extern "C" fn on_destroy(l: *mut sys::wl_listener, _: *mut std::ffi::c_void) {
    // SAFETY: as in `on_client_commit`; the runtime holds the box. It is freed
    // here, with this listener, so neither is touched after that.
    unsafe {
        let buffers = &*context_of(l).cast::<SurfaceBuffers>();
        let (runtime, surface) = (buffers.runtime, buffers.surface);
        let gone = (*runtime).surface_buffers.borrow_mut().remove(&surface);
        drop(gone);
    }
}
