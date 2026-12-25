//! Replacing the renderer of a running compositor.
//!
//! What wlroots leaves to the compositor, and why it is not a pair of pointer
//! writes:
//!
//! * The old renderer has to be **destroyed**, not only put aside: everything
//!   that caches one of its textures lets go of it on the renderer's `destroy`
//!   signal, and nothing else tells it to.
//! * It cannot be destroyed where its loss is reported. `events.lost` is emitted
//!   from inside the renderer (`gles2_begin_buffer_pass`), and a handler that
//!   hears of it may be running under a commit that still uses the renderer. So
//!   a switch has two halves: [`Runtime::replace_renderer`] makes and checks the
//!   new pair, which touches nothing that is in use, and the run loop puts it to
//!   use ([`Runtime::apply_pending_renderer`]) once neither a handler nor a
//!   wlroots call is on the stack. The first half can fail, the second cannot.
//! * wlroots uploads a client's pixels when the client commits, and forgets them
//!   with the texture. A client with nothing new to draw commits nothing, so its
//!   window would stay empty. The textures are therefore made anew here.

use std::cell::Cell;
use std::collections::HashSet;
use std::ptr::NonNull;
use std::rc::Rc;

use crate::buffer::{DRM_FORMAT_ABGR8888, create_pixel_buffer};
use crate::surface_buffers::Shown;
use crate::{Backend, Error, Region, RendererKind, Result, Runtime, sys};

/// `DRM_FORMAT_XBGR8888`: as [`DRM_FORMAT_ABGR8888`], with the fourth byte
/// meaning nothing.
const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;

/// `DRM_FORMAT_XRGB8888`: what outputs are drawn in unless told otherwise. Every
/// renderer knows it.
const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;

/// Which renderer [`Runtime::init_graphics_with`] and
/// [`Runtime::replace_renderer`] make.
///
/// Added in 0.20.42.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum RendererChoice {
    /// What wlroots picks for the backend, honouring `WLR_RENDERER` and
    /// `WLR_RENDER_DRM_DEVICE`.
    ///
    /// On a machine with a GPU this is a GPU renderer or an error: wlroots falls
    /// back to the CPU only where there is no render node at all.
    #[default]
    Auto,
    /// The CPU renderer, whatever `WLR_RENDERER` says. Needs no GPU.
    Pixman,
}

/// A renderer and its allocator that nothing uses yet, destroyed on drop unless
/// [`into_raw`](RenderPair::into_raw) hands them over.
pub(crate) struct RenderPair {
    renderer: NonNull<sys::wlr_renderer>,
    allocator: NonNull<sys::wlr_allocator>,
}

impl RenderPair {
    /// # Errors
    ///
    /// [`Error::Create`] naming the constructor that failed.
    ///
    /// # Safety
    ///
    /// `backend` must be live.
    unsafe fn create(backend: NonNull<sys::wlr_backend>, choice: RendererChoice) -> Result<Self> {
        // SAFETY: the caller guarantees the backend, and neither constructor
        // keeps or frees it. The renderer is destroyed where no allocator could
        // be made for it, and nothing else has seen it.
        unsafe {
            let (renderer, what) = match choice {
                RendererChoice::Auto => (
                    sys::wlr_renderer_autocreate(backend.as_ptr()),
                    "wlr_renderer_autocreate",
                ),
                RendererChoice::Pixman => (
                    sys::wlr_pixman_renderer_create(),
                    "wlr_pixman_renderer_create",
                ),
            };
            let renderer = NonNull::new(renderer).ok_or(Error::Create(what))?;
            let allocator = sys::wlr_allocator_autocreate(backend.as_ptr(), renderer.as_ptr());
            let Some(allocator) = NonNull::new(allocator) else {
                sys::wlr_renderer_destroy(renderer.as_ptr());
                return Err(Error::Create("wlr_allocator_autocreate"));
            };
            Ok(RenderPair {
                renderer,
                allocator,
            })
        }
    }

    pub(crate) fn renderer(&self) -> NonNull<sys::wlr_renderer> {
        self.renderer
    }

    /// Whether `output` can be drawn to with this pair, by the very test
    /// `wlr_output_init_render` makes before it changes anything.
    ///
    /// # Safety
    ///
    /// `output` must be live.
    pub(crate) unsafe fn fits(&self, output: NonNull<sys::wlr_output>) -> bool {
        // SAFETY: the pair is live as long as this value, the caller guarantees
        // the output, whose backend outlives it, and these are plain reads.
        unsafe {
            let allocator = (*self.allocator.as_ptr()).buffer_caps;
            (*(*output.as_ptr()).backend).buffer_caps & allocator != 0
                && (*self.renderer.as_ptr()).render_buffer_caps & allocator != 0
        }
    }

    pub(crate) fn into_raw(self) -> (NonNull<sys::wlr_renderer>, NonNull<sys::wlr_allocator>) {
        let pair = std::mem::ManuallyDrop::new(self);
        (pair.renderer, pair.allocator)
    }
}

impl Drop for RenderPair {
    fn drop(&mut self) {
        // SAFETY: this value owns both. The allocator goes first, as in every
        // compositor's teardown: a GBM one was made from the renderer's formats.
        // Nothing listens to either any more, which wlroots asserts: whoever
        // links into them does it after `into_raw`, or leaves on `destroy`.
        unsafe {
            sys::wlr_allocator_destroy(self.allocator.as_ptr());
            sys::wlr_renderer_destroy(self.renderer.as_ptr());
        }
    }
}

/// The backend that graphics were made for, and whether it still lives.
pub(crate) struct GraphicsBackend {
    raw: NonNull<sys::wlr_backend>,
    alive: Rc<Cell<bool>>,
}

impl GraphicsBackend {
    pub(crate) fn new(backend: &Backend<'_>) -> Result<Self> {
        backend.alive_or_err()?;
        Ok(GraphicsBackend {
            raw: NonNull::new(backend.as_ptr()).ok_or(Error::Destroyed("wlr_backend"))?,
            alive: backend.alive_flag(),
        })
    }

    pub(crate) fn create_pair(&self, choice: RendererChoice) -> Result<RenderPair> {
        if !self.alive.get() {
            return Err(Error::Destroyed("wlr_backend"));
        }
        // SAFETY: the flag is cleared before wlroots frees the backend.
        unsafe { RenderPair::create(self.raw, choice) }
    }
}

/// A consumer lock on one of this crate's pixel buffers.
///
/// A scene releases a buffer once it has uploaded it, after which a GPU's memory
/// has the only copy, and that goes with the GPU. This keeps the pixels, from
/// which the scene uploads them again by itself: `scene_buffer_get_texture`
/// falls back to the node's buffer, which is there as long as it is locked.
pub(crate) struct PixelLock(NonNull<sys::wlr_buffer>);

impl PixelLock {
    /// # Safety
    ///
    /// `buffer` must be live.
    pub(crate) unsafe fn new(buffer: *mut sys::wlr_buffer) -> Option<Self> {
        // SAFETY: forwarded; null is answered with null.
        NonNull::new(unsafe { sys::wlr_buffer_lock(buffer) }).map(PixelLock)
    }
}

impl Drop for PixelLock {
    fn drop(&mut self) {
        // SAFETY: the lock this value took, released once. A node that still
        // shows the buffer forgets it on its `release`, and keeps the texture.
        unsafe { sys::wlr_buffer_unlock(self.0.as_ptr()) };
    }
}

/// Offer `linux-dmabuf` to clients if `renderer` can take such buffers.
///
/// The half of `wlr_renderer_init_wl_display` after `wl_shm`, under the same
/// conditions. Apart because that one does not say which global it made, and a
/// switch to the CPU has to withdraw it.
///
/// # Safety
///
/// `display` and `renderer` must be live.
pub(crate) unsafe fn offer_dmabufs(
    display: *mut sys::wl_display,
    renderer: NonNull<sys::wlr_renderer>,
) -> Result<Option<NonNull<sys::wlr_linux_dmabuf_v1>>> {
    // SAFETY: forwarded.
    unsafe {
        if !imports_dmabufs(renderer) {
            return Ok(None);
        }
        let global = sys::wlr_linux_dmabuf_v1_create_with_renderer(display, 4, renderer.as_ptr());
        NonNull::new(global)
            .map(Some)
            .ok_or(Error::Create("wlr_linux_dmabuf_v1_create_with_renderer"))
    }
}

/// # Safety
///
/// `renderer` must be live.
unsafe fn imports_dmabufs(renderer: NonNull<sys::wlr_renderer>) -> bool {
    // SAFETY: forwarded; both only read.
    unsafe {
        let caps = sys::wlr_buffer_cap::WLR_BUFFER_CAP_DMABUF.0;
        !sys::wlr_renderer_get_texture_formats(renderer.as_ptr(), caps).is_null()
            && sys::wlr_renderer_get_drm_fd(renderer.as_ptr()) >= 0
    }
}

/// Say yes to every dmabuf. See [`Runtime::withdraw_dmabufs`].
unsafe extern "C" fn accept_dmabuf(
    _attribs: *mut sys::wlr_dmabuf_attributes,
    _data: *mut std::ffi::c_void,
) -> bool {
    true
}

/// What `texture` shows: its width, its height and its pixels, R, G, B and A.
///
/// The last means nothing where the texture is opaque: a renderer remembers that
/// of it, and hands out whatever the client left there.
///
/// # Safety
///
/// `texture` must be live, and its renderer still work.
unsafe fn read_back(texture: *mut sys::wlr_texture) -> Option<(u32, u32, Vec<u8>)> {
    // SAFETY: the caller guarantees the texture. The vector has room for all of
    // its rows at the stride given, which is what the call writes.
    unsafe {
        let (width, height) = ((*texture).width, (*texture).height);
        let stride = width.checked_mul(4)?;
        let mut pixels = vec![0u8; (stride as usize).checked_mul(height as usize)?];
        if pixels.is_empty() {
            return None;
        }
        let options = sys::wlr_texture_read_pixels_options {
            data: pixels.as_mut_ptr().cast(),
            format: DRM_FORMAT_ABGR8888,
            stride,
            dst_x: 0,
            dst_y: 0,
            src_box: sys::wlr_box {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
        };
        sys::wlr_texture_read_pixels(texture, &raw const options).then_some((width, height, pixels))
    }
}

/// Make a texture with `renderer` of the pixels a client left in `source`.
///
/// `None` where they cannot be mapped, as in a dmabuf, or where the renderer
/// does not know the format.
///
/// A copy, not `wlr_texture_from_buffer`: the client got its buffer back long
/// ago and may be drawing into it, and the CPU renderer would lock it, which
/// ends in a second `wl_buffer.release` that the client does not expect.
///
/// # Safety
///
/// Both must be live, and no mapping of `source` open.
unsafe fn upload_source(
    renderer: NonNull<sys::wlr_renderer>,
    source: *mut sys::wlr_buffer,
) -> *mut sys::wlr_texture {
    let mut data = std::ptr::null_mut();
    let mut format = 0;
    let mut stride = 0;
    // SAFETY: the caller guarantees both. The pixels are read between `begin`
    // and `end` only, where wlroots survives a client that truncated its file:
    // `wlr_texture_from_pixels` copies them before it returns.
    unsafe {
        let read = sys::wlr_buffer_data_ptr_access_flag::WLR_BUFFER_DATA_PTR_ACCESS_READ.0;
        if !sys::wlr_buffer_begin_data_ptr_access(
            source,
            read,
            &raw mut data,
            &raw mut format,
            &raw mut stride,
        ) {
            return std::ptr::null_mut();
        }
        let (width, height) = ((*source).width, (*source).height);
        let texture = match (
            u32::try_from(stride),
            u32::try_from(width),
            u32::try_from(height),
        ) {
            (Ok(stride @ 1..), Ok(width @ 1..), Ok(height @ 1..)) if !data.is_null() => {
                sys::wlr_texture_from_pixels(renderer.as_ptr(), format, stride, width, height, data)
            }
            _ => std::ptr::null_mut(),
        };
        sys::wlr_buffer_end_data_ptr_access(source);
        texture
    }
}

/// Give `client` a texture of `renderer` in place of the one it has, and say
/// whether it has one now. `opaque` says that its fourth channel means nothing,
/// and `shown` is what is known of the client's buffer that it shows.
///
/// Left alone where there are no pixels to be had, for the old renderer's
/// `destroy` to take its texture away. No node may show it then: the scene asks
/// for another frame whenever there is no texture to draw, without end.
///
/// # Safety
///
/// `renderer`, `client` and `shown.buffer` must be live, `client`'s texture null
/// or of a renderer that is still live, which must work unless `lost`, and no
/// mapping of `shown.buffer` or of its source open.
unsafe fn move_client_buffer(
    renderer: NonNull<sys::wlr_renderer>,
    client: NonNull<sys::wlr_client_buffer>,
    shown: Shown,
    opaque: bool,
    lost: bool,
) -> bool {
    let client = client.as_ptr();
    // SAFETY: the caller guarantees the buffer. Its `renderer_destroy` listener
    // is linked, if only to itself, from its creation until it is freed, with
    // the callback that unlinks it and drops the texture, so moving it to the
    // new renderer leaves the buffer as `wlr_client_buffer_create` would have
    // made it. The texture belongs to it alone.
    unsafe {
        let old = (*client).texture;
        if old.is_null() {
            return false;
        }
        if (*old).renderer == renderer.as_ptr() {
            return true;
        }
        // What is shown now, if it can still be asked for. The client's buffer
        // may hold half of its next frame.
        let mut texture = std::ptr::null_mut();
        if !lost && let Some((width, height, pixels)) = read_back(old) {
            texture = sys::wlr_texture_from_pixels(
                renderer.as_ptr(),
                if opaque {
                    DRM_FORMAT_XBGR8888
                } else {
                    DRM_FORMAT_ABGR8888
                },
                width * 4,
                width,
                height,
                pixels.as_ptr().cast(),
            );
        }
        // One of another size was committed since, and could not be uploaded.
        let size = ((*client).base.width, (*client).base.height);
        let buffer = shown.buffer.filter(|buffer| {
            let buffer = buffer.as_ptr();
            ((*buffer).width, (*buffer).height) == size
        });
        if texture.is_null()
            && let Some(buffer) = buffer
        {
            texture = upload_source(renderer, buffer.as_ptr());
        }
        // The scene draws this one without a texture, but not in a node that is
        // made from now on, and takes a buffer without one for a failed upload.
        if texture.is_null()
            && let Some(pixel) = shown.pixel.filter(|_| size == (1, 1))
        {
            let data = pixel.as_ptr().cast();
            let format = DRM_FORMAT_ABGR8888;
            texture = sys::wlr_texture_from_pixels(renderer.as_ptr(), format, 4, 1, 1, data);
        }
        // The first that was uploaded into the texture, which may be old.
        if texture.is_null() && !(*client).source.is_null() {
            texture = upload_source(renderer, (*client).source);
        }
        if texture.is_null() {
            return false;
        }
        let listener = &raw mut (*client).WLR_PRIVATE.renderer_destroy;
        crate::backend::remove_listener(listener);
        (*client).texture = texture;
        sys::wlr_texture_destroy(old);
        sys::wl_signal_add(&raw mut (*renderer.as_ptr()).events.destroy, listener);
        true
    }
}

/// Whether `renderer` can draw into buffers of `format`.
///
/// # Safety
///
/// `renderer` must be live.
unsafe fn draws_format(renderer: NonNull<sys::wlr_renderer>, format: u32) -> bool {
    // SAFETY: the caller guarantees the renderer, whose set lives as long. That
    // one is null for a renderer that draws nothing.
    unsafe {
        let Some(formats) = (*(*renderer.as_ptr()).WLR_PRIVATE.impl_).get_render_formats else {
            return false;
        };
        let formats = formats(renderer.as_ptr());
        !formats.is_null() && !sys::wlr_drm_format_set_get(formats, format).is_null()
    }
}

/// Whether `renderer` can make a texture of `buffer`.
///
/// # Safety
///
/// Both must be live, and no mapping of `buffer` open.
unsafe fn takes_buffer(renderer: NonNull<sys::wlr_renderer>, buffer: *mut sys::wlr_buffer) -> bool {
    // SAFETY: forwarded; the texture is not used by anybody else.
    unsafe {
        let texture = sys::wlr_texture_from_buffer(renderer.as_ptr(), buffer);
        let is_taken = !texture.is_null();
        sys::wlr_texture_destroy(texture);
        is_taken
    }
}

/// The device number of the node that `renderer` draws with.
///
/// # Safety
///
/// `renderer` must be live.
unsafe fn device_of(renderer: NonNull<sys::wlr_renderer>) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: forwarded; the descriptor is the renderer's, which outlives the
    // borrow, and is not negative.
    let fd = unsafe {
        let fd = sys::wlr_renderer_get_drm_fd(renderer.as_ptr());
        (fd >= 0).then(|| std::os::fd::BorrowedFd::borrow_raw(fd))?
    };
    let node = std::fs::File::from(fd.try_clone_to_owned().ok()?);
    Some(node.metadata().ok()?.rdev())
}

/// Collect the buffer nodes under `node`, hidden ones too.
///
/// # Safety
///
/// `node` must be live.
unsafe fn buffer_nodes(
    node: *mut sys::wlr_scene_node,
    found: &mut Vec<NonNull<sys::wlr_scene_buffer>>,
) {
    // SAFETY: the caller guarantees the node, so its children are live, each
    // cast follows its type tag, and nothing here changes the lists it walks.
    unsafe {
        if (*node).type_ == sys::wlr_scene_node_type::WLR_SCENE_NODE_BUFFER {
            found.extend(NonNull::new(sys::wlr_scene_buffer_from_node(node)));
        } else if (*node).type_ == sys::wlr_scene_node_type::WLR_SCENE_NODE_TREE {
            let head = &raw mut (*sys::wlr_scene_tree_from_node(node)).children;
            let mut link = (*head).next;
            while link != head {
                let child = link
                    .byte_sub(std::mem::offset_of!(sys::wlr_scene_node, link))
                    .cast::<sys::wlr_scene_node>();
                buffer_nodes(child, found);
                link = (*link).next;
            }
        }
    }
}

/// The scene outputs of `scene`.
///
/// # Safety
///
/// `scene` must be live.
unsafe fn scene_outputs(scene: NonNull<sys::wlr_scene>) -> Vec<NonNull<sys::wlr_scene_output>> {
    let mut found = Vec::new();
    // SAFETY: the list head lives in the scene, and every link in it in a live
    // scene output, which unlinks itself before it is freed. Only read.
    unsafe {
        let head = &raw mut (*scene.as_ptr()).outputs;
        let mut link = (*head).next;
        while link != head {
            let output = link
                .byte_sub(std::mem::offset_of!(sys::wlr_scene_output, link))
                .cast::<sys::wlr_scene_output>();
            found.extend(NonNull::new(output));
            link = (*link).next;
        }
    }
    found
}

/// Have `scene_output` drawn anew from edge to edge, with fences if `renderer`
/// signals them and without if it never does.
///
/// # Safety
///
/// Both must be live, the latter the renderer of the former's output.
unsafe fn refresh_scene_output(
    scene_output: NonNull<sys::wlr_scene_output>,
    renderer: NonNull<sys::wlr_renderer>,
) {
    let scene_output = scene_output.as_ptr();
    // SAFETY: the caller guarantees both, and a scene output's output is live.
    // The timelines are the scene output's own references, or null, which
    // `wlr_scene_output_destroy` and the frame code both check for; they are
    // given up as the former does it, and unreferencing null does nothing. The
    // points go on counting, which suits a new timeline too. The damage lives
    // through the emission.
    unsafe {
        // Made at its creation if the renderer of the time could signal them. A
        // frame then waits for one whatever renderer drew it, and with one that
        // signals none the kernel would refuse or never show it.
        if !(*renderer.as_ptr()).features.timeline {
            let private = &raw mut (*scene_output).WLR_PRIVATE;
            for timeline in [
                &raw mut (*private).in_timeline,
                &raw mut (*private).out_timeline,
            ] {
                let old = std::mem::replace(&mut *timeline, std::ptr::null_mut());
                if !old.is_null() {
                    sys::wlr_drm_syncobj_timeline_signal(old, u64::MAX);
                    sys::wlr_drm_syncobj_timeline_unref(old);
                }
            }
        } else if (*scene_output).WLR_PRIVATE.in_timeline.is_null() {
            // As `wlr_scene_output_create` makes them. It works without, too, so
            // that they cannot be made is no failure here.
            let private = &raw mut (*scene_output).WLR_PRIVATE;
            let backend = (*(*scene_output).output).backend;
            let fd = sys::wlr_backend_get_drm_fd(backend);
            if fd >= 0 && (*backend).features.timeline {
                let in_timeline = sys::wlr_drm_syncobj_timeline_create(fd);
                let out_timeline = sys::wlr_drm_syncobj_timeline_create(fd);
                if in_timeline.is_null() || out_timeline.is_null() {
                    sys::wlr_drm_syncobj_timeline_unref(in_timeline);
                    sys::wlr_drm_syncobj_timeline_unref(out_timeline);
                } else {
                    (*private).in_timeline = in_timeline;
                    (*private).out_timeline = out_timeline;
                }
            }
        }

        let output = (*scene_output).output;
        let (mut width, mut height) = (0, 0);
        sys::wlr_output_transformed_resolution(output, &raw mut width, &raw mut height);
        if width <= 0 || height <= 0 {
            return;
        }
        let damage = Region::from_box(crate::Box2D {
            x: 0,
            y: 0,
            width,
            height,
        });
        let mut event = sys::wlr_output_event_damage {
            output,
            damage: damage.as_ptr(),
        };
        sys::wl_signal_emit_mutable(&raw mut (*output).events.damage, (&raw mut event).cast());
    }
}

impl Runtime {
    /// Which renderer is in use: `None` before
    /// [`init_graphics`](Runtime::init_graphics).
    ///
    /// Prefer this to `renderer_ref().kind()` in a compositor that switches: a
    /// renderer that was lent out by [`renderer_ref`](Runtime::renderer_ref)
    /// cannot be freed. Added in 0.20.42.
    pub fn renderer_kind(&self) -> Option<RendererKind> {
        let renderer = self.renderer_ptr()?;
        // SAFETY: the runtime's own renderer, live while it is in `Graphics`.
        Some(unsafe { crate::render::kind_of(renderer.as_ptr()) })
    }

    /// Replace the renderer and the allocator of a running compositor, and
    /// return which renderer it will be.
    ///
    /// For [`OutputHandler::renderer_lost`](crate::OutputHandler::renderer_lost),
    /// after which nothing can be drawn with the old one, and just as well for a
    /// working one:
    ///
    /// ```no_run
    /// # struct App { quit: bool, losses: u32 }
    /// use wlr::{RendererChoice, RendererKind, Runtime};
    ///
    /// impl wlr::OutputHandler for App {
    ///     fn renderer_lost(&mut self, rt: &Runtime) {
    ///         // The GPU again if it is back, else the CPU. That for good if the
    ///         // GPU does not stay, as it might be lost by every frame.
    ///         self.losses += 1;
    ///         let first = match self.losses {
    ///             1 => RendererChoice::Auto,
    ///             _ => RendererChoice::Pixman,
    ///         };
    ///         let replaced = rt
    ///             .replace_renderer(first)
    ///             .or_else(|_| rt.replace_renderer(RendererChoice::Pixman));
    ///         if let Err(error) = replaced {
    ///             eprintln!("no renderer: {error}");
    ///             self.quit = true;
    ///         }
    ///     }
    ///
    ///     fn renderer_replaced(&mut self, _rt: &Runtime, kind: RendererKind) {
    ///         eprintln!("drawing with {kind:?} now");
    ///     }
    /// }
    /// ```
    ///
    /// # When
    ///
    /// The new renderer is made and checked against every output here, so every
    /// error is reported here and leaves everything as it was. It is **put to
    /// use** at the end of the current turn of
    /// [`Backend::run_all`](crate::Backend::run_all), or of the first turn of the
    /// next one, when no handler is running; then
    /// [`renderer_replaced`](crate::OutputHandler::renderer_replaced) is called.
    /// That makes this safe to call from any handler, `renderer_lost` included.
    /// Clients are served between two switches, even if every new renderer is lost
    /// at once. Until then [`renderer_kind`](Runtime::renderer_kind) and
    /// [`commit_output`](Runtime::commit_output) go on with the old one. Another
    /// call before that takes the place of this one.
    ///
    /// It waits as long as a mapping from
    /// [`Buffer::begin_data_ptr_access`](crate::Buffer::begin_data_ptr_access)
    /// is open.
    ///
    /// # What becomes of what is on the screen
    ///
    /// * Outputs, also ones that come later, use the new renderer, and are drawn
    ///   anew in full. One that was given a format with
    ///   [`OutputState::set_render_format`](crate::OutputState::set_render_format)
    ///   which the new renderer cannot draw goes back to `XRGB8888`.
    /// * Windows, popups, layer surfaces and lock surfaces stay mapped, and keep
    ///   their contents without the client doing anything: read back from the old
    ///   renderer, or if that is lost, from the shared memory the client drew
    ///   into.
    /// * After a loss that leaves nothing to show for a **dmabuf**, for a client
    ///   that has destroyed its buffer (unless that was a single pixel), and for a
    ///   pixel format the new renderer does not know. Without a loss the same goes for a dmabuf in a format that
    ///   a GPU can only sample (external-only, as video often is), which cannot be
    ///   read back. Such a window is mapped but invisible, with what is behind it
    ///   in its place, until the client commits a buffer the new renderer can take.
    /// * Buffers of [`add_buffer`](Runtime::add_buffer) and its relatives are
    ///   shown again from a copy this crate keeps. One given to
    ///   [`create_scene_buffer`](Runtime::create_scene_buffer) or
    ///   [`set_scene_buffer`](Runtime::set_scene_buffer) is read back from the
    ///   old renderer; after a loss set it again from `renderer_replaced`.
    /// * The runtime's cursor is set again. A consumer's own
    ///   [`OutputCursor`](crate::OutputCursor) has lost its image.
    ///
    /// # From the GPU to the CPU, for clients that draw with the GPU
    ///
    /// The CPU renderer cannot read a dmabuf. The `linux-dmabuf` global is
    /// withdrawn, so that clients started from now on use shared memory. Clients
    /// that already bound it are not told, because the protocol has no way to:
    /// they stay connected and mapped. A client that draws nothing new keeps its
    /// contents as said above. The next dmabuf it commits cannot be shown: from
    /// wlroots 0.20.3 on its window is invisible then, and before it keeps
    /// showing the last contents. That ends when the client is restarted or a GPU
    /// renderer is back.
    ///
    /// The `wl_shm` global is not touched, and goes on naming the formats of the
    /// renderer that [`init_graphics`](Runtime::init_graphics) made. Every
    /// renderer takes `ARGB8888`, `XRGB8888` and most others with 8 bits per
    /// channel. A buffer in one of the rest that only the first renderer knew,
    /// such as 16-bit floats after a switch to the CPU, or `BGRA8888` after one
    /// from it to OpenGL, cannot be shown either, with the same result.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] before [`init_graphics`](Runtime::init_graphics), or
    /// if an output cannot show what the new allocator makes;
    /// [`Error::Destroyed`] if the backend is gone; [`Error::Create`] naming the
    /// constructor that failed.
    ///
    /// Added in 0.20.42.
    pub fn replace_renderer(&self, choice: RendererChoice) -> Result<RendererKind> {
        let pair = {
            let graphics = self.inner.graphics.borrow();
            let graphics = graphics.as_ref().ok_or(Error::Operation(
                "Runtime::replace_renderer before init_graphics",
            ))?;
            graphics.backend.create_pair(choice)?
        };
        for output in self.outputs_to_draw() {
            // SAFETY: live, as that says.
            if !unsafe { pair.fits(output) } {
                return Err(Error::Operation(
                    "Runtime::replace_renderer: an output cannot show the new buffers",
                ));
            }
        }
        // SAFETY: the pair is live.
        let kind = unsafe { crate::render::kind_of(pair.renderer().as_ptr()) };
        let superseded = self.inner.pending_renderer.borrow_mut().replace(pair);
        // Outside of the borrow: destroying it emits signals.
        drop(superseded);
        Ok(kind)
    }

    /// Every live output that may hold the renderer: those announced to this
    /// runtime and those in its scene.
    fn outputs_to_draw(&self) -> HashSet<NonNull<sys::wlr_output>> {
        let mut outputs: HashSet<_> = self.inner.known_outputs.borrow().keys().copied().collect();
        if let Some(scene) = self.scene_ptr() {
            // SAFETY: the scene is this runtime's own, never freed, and the
            // output of a live scene output is live.
            unsafe {
                for scene_output in scene_outputs(scene) {
                    outputs.extend(NonNull::new((*scene_output.as_ptr()).output));
                }
            }
        }
        outputs
    }

    /// Listen to the renderer's `lost` signal for the run that is going on, if
    /// there are both.
    ///
    /// Called when either of them starts to be, and when the renderer changes.
    pub(crate) fn watch_renderer(&self) {
        let watch = match (self.renderer_ptr(), self.inner.lost_delivery.get()) {
            (Some(renderer), Some((notify, session))) => {
                // SAFETY: the renderer is live, and this registration is dropped
                // before it is destroyed (`apply_pending_renderer`), which a null
                // liveness flag asserts. `notify` and `session` are a pair of the
                // run's, which takes both away before the session goes.
                Some(unsafe {
                    crate::backend::Registration::link_bare(
                        &raw mut (*renderer.as_ptr()).events.lost,
                        notify,
                        session,
                        std::ptr::null(),
                    )
                })
            }
            _ => None,
        };
        *self.inner.lost_watch.borrow_mut() = watch;
    }

    /// Put the renderer to use that [`replace_renderer`](Runtime::replace_renderer)
    /// left, if any.
    ///
    /// # Safety
    ///
    /// No handler may be running, and no wlroots call be on the stack.
    pub(crate) unsafe fn apply_pending_renderer(&self) -> Option<RendererKind> {
        if crate::buffer::any_data_ptr_access_open() {
            return None;
        }
        let (renderer, allocator) = self.inner.pending_renderer.borrow_mut().take()?.into_raw();
        let lost = self.inner.renderer_is_lost.replace(false);
        // Not borrowed past this statement: what follows emits signals.
        let (old_renderer, old_allocator, scene) = {
            let mut graphics = self.inner.graphics.borrow_mut();
            let graphics = graphics.as_mut()?;
            (
                std::mem::replace(&mut graphics.renderer, renderer),
                std::mem::replace(&mut graphics.allocator, allocator),
                graphics.scene,
            )
        };
        self.watch_renderer();

        // SAFETY: both pairs are live until the last step. The scene, the
        // compositor and the outputs are live, as their owners guarantee,
        // and nobody is walking or drawing any of it, as this function's caller
        // guarantees. No mapping is open, which was asked above.
        unsafe {
            self.move_textures(scene, renderer, lost);

            if let Some(compositor) = *self.inner.compositor.borrow() {
                sys::wlr_compositor_set_renderer(compositor.as_ptr(), renderer.as_ptr());
            }
            for output in self.outputs_to_draw() {
                // One without a renderer was never given to `init_output`.
                if !(*output.as_ptr()).renderer.is_null() {
                    // It fails only for buffers that do not fit, which was asked
                    // for this output when the pair was made, or when it came
                    // (`init_output`), and it frees the swapchains of the old
                    // allocator.
                    let fits = sys::wlr_output_init_render(
                        output.as_ptr(),
                        allocator.as_ptr(),
                        renderer.as_ptr(),
                    );
                    debug_assert!(fits, "the output was checked against this pair");
                    // What a consumer had it drawn in, such as one with 16 bits
                    // per channel. With one that the renderer does not know every
                    // commit fails, and nothing says so before that.
                    let format = &raw mut (*output.as_ptr()).render_format;
                    if !draws_format(renderer, *format) {
                        *format = DRM_FORMAT_XRGB8888;
                    }
                }
            }
            self.move_dmabufs(old_renderer, renderer);
            self.retire_renderer(old_renderer, old_allocator);

            for scene_output in scene_outputs(scene) {
                if (*(*scene_output.as_ptr()).output).renderer == renderer.as_ptr() {
                    refresh_scene_output(scene_output, renderer);
                }
            }
            self.show_cursor_again();
            Some(crate::render::kind_of(renderer.as_ptr()))
        }
    }

    /// Give everything in the scene a texture of `renderer`.
    ///
    /// # Safety
    ///
    /// `scene` must be this runtime's, `renderer` live, and the textures those of
    /// a live renderer, which works unless `lost`. Nothing may be walking the
    /// scene, and no mapping be open.
    unsafe fn move_textures(
        &self,
        scene: NonNull<sys::wlr_scene>,
        renderer: NonNull<sys::wlr_renderer>,
        lost: bool,
    ) {
        // SAFETY: the caller guarantees the scene and that its nodes stay. A
        // node's buffer is live or null, and so is a surface's, which leaves the
        // table before it is freed.
        unsafe {
            // First, as only a surface still knows whether its buffer was opaque
            // and which one it was. Also those that no node shows, such as a
            // cursor's.
            let surfaces: Vec<_> = {
                let surfaces = self.inner.surface_buffers.borrow();
                let shown = surfaces
                    .iter()
                    .map(|(raw, buffers)| (*raw, buffers.shown()));
                shown.collect()
            };
            for (surface, shown) in surfaces {
                let surface = surface.as_ptr();
                let Some(client) = NonNull::new((*surface).buffer) else {
                    continue;
                };
                let opaque = (*surface).WLR_PRIVATE.opaque;
                if !move_client_buffer(renderer, client, shown, opaque, lost) {
                    // As wlroots leaves a surface whose upload failed. The lock is
                    // the surface's own.
                    (*surface).buffer = std::ptr::null_mut();
                    sys::wlr_buffer_unlock(&raw mut (*client.as_ptr()).base);
                }
            }

            let mut nodes = Vec::new();
            buffer_nodes(&raw mut (*scene.as_ptr()).tree.node, &mut nodes);
            for node in nodes {
                let raw = node.as_ptr();
                let opaque = (*raw).WLR_PRIVATE.buffer_is_opaque;
                let buffer = (*raw).buffer;
                if !buffer.is_null()
                    && let Some(client) = NonNull::new(sys::wlr_client_buffer_get(buffer))
                {
                    if !move_client_buffer(renderer, client, Shown::default(), opaque, lost) {
                        sys::wlr_scene_buffer_set_buffer(raw, std::ptr::null_mut());
                    }
                    continue;
                }
                let texture = (*raw).WLR_PRIVATE.texture;
                if (texture.is_null() && buffer.is_null()) || self.keeps_pixels_of(node) {
                    // Nothing to show, or uploaded from the buffer when drawn.
                    continue;
                }
                let read = if lost || texture.is_null() {
                    None
                } else {
                    read_back(texture)
                };
                if let Some((width, height, mut pixels)) = read {
                    if opaque {
                        for pixel in pixels.as_chunks_mut::<4>().0 {
                            pixel[3] = 0xff;
                        }
                    }
                    let (Ok(width), Ok(height)) = (i32::try_from(width), i32::try_from(height))
                    else {
                        continue;
                    };
                    // The handover that `buffer.rs` describes.
                    let copy = create_pixel_buffer(width, height, &pixels);
                    sys::wlr_scene_buffer_set_buffer(raw, copy);
                    sys::wlr_buffer_drop(copy);
                } else if !buffer.is_null() && takes_buffer(renderer, buffer) {
                    // Somebody holds it, which may be the old texture only. Set
                    // again, it is the node's until the next upload.
                    let held = PixelLock::new(buffer);
                    sys::wlr_scene_buffer_set_buffer(raw, buffer);
                    drop(held);
                } else {
                    // Told, the scene shows what is behind it.
                    sys::wlr_scene_buffer_set_buffer(raw, std::ptr::null_mut());
                }
            }
        }
    }

    /// Whether the buffer that `node` shows is one that this crate keeps.
    ///
    /// # Safety
    ///
    /// `node` must be live.
    unsafe fn keeps_pixels_of(&self, node: NonNull<sys::wlr_scene_buffer>) -> bool {
        // SAFETY: forwarded; a plain read.
        let shown = unsafe { (*node.as_ptr()).buffer };
        let buffers = self.inner.buffers.borrow();
        buffers.values().any(|entry| {
            let kept = entry.pixels.as_ref();
            entry.node == node && kept.is_some_and(|kept| kept.0.as_ptr() == shown)
        })
    }

    /// Offer `linux-dmabuf` to clients or withdraw it, as `new` can or cannot
    /// take such buffers.
    ///
    /// # Safety
    ///
    /// Both must be live, and so must the display.
    unsafe fn move_dmabufs(
        &self,
        old: NonNull<sys::wlr_renderer>,
        new: NonNull<sys::wlr_renderer>,
    ) {
        // SAFETY: forwarded. The display is the one the graphics were made on,
        // which outlives them.
        unsafe {
            // The same GPU back again offers the same formats. Not another one of
            // the machine's.
            let same = crate::render::kind_of(old.as_ptr()) == crate::render::kind_of(new.as_ptr())
                && device_of(old) == device_of(new);
            if same && self.inner.linux_dmabuf.get().is_some() == imports_dmabufs(new) {
                return;
            }
            self.withdraw_dmabufs();
            let display = self.inner.pinned_display.get() as *mut sys::wl_display;
            // Without it GPU clients fall back to shared memory: not worth the
            // switch, which is past the point where it could fail.
            let offered = offer_dmabufs(display, new).unwrap_or(None);
            self.inner.linux_dmabuf.set(offered);
        }
    }

    /// Hide the `linux-dmabuf` global from clients that have not bound it.
    ///
    /// Those that have can still send buffers. wlroots would test them on the
    /// GPU that is gone, and disconnect a client whose buffer fails: Mesa asks
    /// in the way that has no other answer (`create_immed`). So they all pass,
    /// and the upload fails instead, which leaves the client connected: its window
    /// is invisible then, or before wlroots 0.20.3 stays as it is.
    ///
    /// # Safety
    ///
    /// The display must be live.
    unsafe fn withdraw_dmabufs(&self) {
        use sys::wayland_sys::ffi_dispatch;
        // Unused under the `dlopen` expansion of `ffi_dispatch!`, as in
        // `remove_listener`.
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;
        let Some(dmabuf) = self.inner.linux_dmabuf.take() else {
            return;
        };
        // SAFETY: wlroots frees it, and destroys the global, with the display.
        // Removed and not destroyed, as a client may be binding it right now;
        // libwayland allows that once per global, and `take` sees to it.
        unsafe {
            sys::wlr_linux_dmabuf_v1_set_check_dmabuf_callback(
                dmabuf.as_ptr(),
                Some(accept_dmabuf),
                std::ptr::null_mut(),
            );
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_global_remove,
                (*dmabuf.as_ptr()).global.cast()
            );
        }
    }

    /// Destroy the renderer and the allocator that were replaced.
    ///
    /// Unless something of a consumer's may still point at them, which Rust does
    /// not know of: a [`RendererRef`](crate::RendererRef) or an
    /// [`AllocatorRef`](crate::AllocatorRef) is `Copy` and good for as long as
    /// the borrow of the `Runtime`, and a [`SceneTimer`](crate::SceneTimer) holds
    /// a query of the renderer that drew last. Then both are leaked, after the
    /// signal that has wlroots let go of the textures.
    ///
    /// # Safety
    ///
    /// Both must be live, no longer in `Graphics`, and never be used again.
    unsafe fn retire_renderer(
        &self,
        renderer: NonNull<sys::wlr_renderer>,
        allocator: NonNull<sys::wlr_allocator>,
    ) {
        let lent = self.inner.renderer_lent.replace(false);
        // SAFETY: forwarded. The compositor's listener has moved to the new one
        // and the `lost` listener is gone, the rest leave on `destroy`, so the
        // lists are empty as wlroots asserts.
        unsafe {
            if lent || crate::scene::scene_timers_exist() {
                sys::wl_signal_emit_mutable(
                    &raw mut (*renderer.as_ptr()).events.destroy,
                    renderer.as_ptr().cast(),
                );
            } else {
                drop(RenderPair {
                    renderer,
                    allocator,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_defaults_to_what_wlroots_picks() {
        assert_eq!(RendererChoice::default(), RendererChoice::Auto);
    }

    #[test]
    fn the_opaque_format_is_the_other_one_without_alpha() {
        assert_eq!(DRM_FORMAT_XBGR8888, u32::from_le_bytes(*b"XB24"));
        assert_eq!(DRM_FORMAT_ABGR8888, u32::from_le_bytes(*b"AB24"));
    }
}
