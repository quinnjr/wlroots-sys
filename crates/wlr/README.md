# wlr

Safe bindings to [wlroots](https://gitlab.freedesktop.org/wlroots/wlroots),
built on [`wlr-sys`](https://crates.io/crates/wlr-sys).

`wlr`'s minor version tracks the wlroots minor it binds, so pick the one
matching your system:

| `wlr` | wlroots | Packaged by | Status |
|---|---|---|---|
| `0.20` | 0.20 | Arch | published |
| `0.19` | 0.19 | Ubuntu 26.04 | planned |
| `0.17` | 0.17 | Ubuntu 24.04 | planned |
| `0.15` | 0.15 | Ubuntu 22.04 | planned |

```toml
wlr = "0.20"
```

Only `0.20` exists today. The older lines are named here because
[`wlr-sys`](https://crates.io/crates/wlr-sys) already binds them and `wlr`
follows on the same branches, not because they are on crates.io yet.

The API is held identical across all four, so once they ship, moving between
them is a version change rather than a code change.

## Compatibility policy, and its three recorded exceptions

Releases within a `wlr` minor line are **additive only**: no published item
changes name, signature, or trait bounds, and no published item changes what
it observably does. Everything from `0.20.0` onward has held to the first
half of that without exception — a full public-surface diff across
`0.20.4..0.20.11` shows no renamed, re-signed, or re-bounded item.

**`0.20.11` is a knowing exception to the second half.** The banded scene
tree (see that release's own section below) was necessary — layer-shell
stacking cannot be made correct by bookkeeping alone, and the alternative
was shipping a protocol whose ordering guarantee silently depended on
creation order — but it changed the observable behavior of two things that
already existed:

- **`raise_toplevel`** used to mean "above every sibling in the scene root".
  It now means "above every other toplevel", because toplevels are siblings
  of each other inside the toplevel band rather than siblings of everything.
  A `Top`/`Overlay` layer surface stays above a raised toplevel, which is
  the point.
- **An un-lowered root `add_rect`/`add_buffer` node** used to sit above
  whatever existed when it was created, with later toplevels appending above
  it. It now sits permanently above every toplevel and every layer surface,
  `Overlay` included, because it is a sibling of the fixed bands. It also
  swallows pointer hit-tests over its own area (a scene rect is not a
  surface, so a hit on it clears pointer focus instead of falling through) —
  documented on `add_rect`/`add_buffer` themselves.

Who this can bite: a `0.20.4`-era consumer that used an un-lowered root rect
as an interim decoration band, or that relied on `raise_toplevel` to lift a
window above such a rect. Upgrading to `0.20.11` regresses that silently —
it still compiles, it still runs, it draws in a different order. The
migration is `add_rect_in_toplevel` (`0.20.5`) for anything meant to move
with a window, `lower_rect_to_bottom` for anything meant to be a
background, and `add_rect_in_band` (`0.20.12`) for anything meant to place a
node *between* bands.

This is also the exception's own caveat, made explicit: within this line,
"documented" is standing in for "semver-compatible". A consumer pinning
`^0.20` in their `Cargo.toml` — the normal way to depend on this crate —
picks up the `raise_toplevel` and un-lowered-rect stacking change described
above on a plain `cargo update`, with no version bump of their own to
review against. The disclosure here is what makes that acceptable, not a
guarantee that nothing observable moved.

**`0.20.40` is the second knowing exception**, again to what is observed and
not to any signature. A session lock could leave the desktop on screen and
tell its locker it was locked before that was true, and a run could sleep
with work left to do. Fixing that changed:

- **When `locked` is sent.** The locker hears it once every output that is on
  has presented a frame of the locked session, painted by `commit_output` or
  `commit_scene_output`. A compositor that paints an output another way keeps
  its locker waiting while that output is on.
- **What is painted while locked.** Only the lock screen, each surface on its
  own output, whatever the compositor adds or raises meanwhile.
- **When `should_stop` is asked.** It can be asked without a new event, so one
  that always returns `true` no longer waits for an event first. Have the
  handler set a flag and return that. One that causes an event each time it is
  asked now keeps the CPU busy.
- **Calls that used to abort the process** are refused instead, as listed in
  that release's section.

The caveat above holds here too: `^0.20` picks this up on a plain
`cargo update`.

**`0.20.43` is the third knowing exception**, once more to what is observed and
not to any signature. Any program could type and click at the lock screen, write
into its password field, or follow the rhythm of its keys. Fixing that changed:

- **Virtual keyboards, virtual pointers and input methods** do nothing while the
  session is locked. A lock screen's own on-screen keyboard needs
  `SeatHandler::virtual_input_while_locked` for that.
- **Idle inhibitors** do not count while the session is locked, but for those of
  the lock screen. Clients of the idle notifier hear of input once in 5 seconds
  at most meanwhile.
- **Keys** wait for the answer to the ones before them, as listed in that
  release's section.

The caveat above holds here too: `^0.20` picks this up on a plain
`cargo update`.

No further compatibility exception is sanctioned in the `0.20` line.

## Testing the safe layer

Every milestone is held to the roadmap's six-leg testing standard. The
wrapper's correspondence to wlroots is only as good as the evidence behind
it, and each leg reaches something the others cannot:

1. **Headless integration tests** — `cargo test`. The established style:
   bring up the headless backend (`WLR_BACKENDS=headless`), drive the
   wrapper, assert through scene-node and event observation. The shared
   harness is `tests/common/mod.rs`, whose serialization guard works around
   libwayland-server's process-global state.
2. **Client-driven protocol tests** — `cargo test`. A real `wayland-client`
   thread drives commit/ack sequencing from the client side, which no
   server-only test can reach. The harness lives in
   `tests/common/client.rs`; `tests/client_harness.rs` is the seed.
   `wayland-client` and `wayland-protocols` are dev-dependencies only.
3. **Destroy-order / UAF tests** — `cargo test`. Every handle-owning wrapper
   gets a test that destroys the C object first and asserts the wrapper
   observes it. Miri cannot cross FFI, so these are the memory-safety
   evidence.
4. **Coverage audit** — `cargo xtask coverage --check`. CI also runs the
   `coverage_audit` test under `--all-features` and `--no-default-features`.
5. **Fuzzing** — `cargo +nightly fuzz run operations`, from `fuzz/`. A
   standalone cargo-fuzz crate, excluded from the workspace and nightly-only,
   replays a cumulative operation enum on a headless backend; ASan is the UAF
   oracle. What the committed target reaches is the manager double-create
   guards and the id-resolution/miss contract. The client-driven
   state-machine operations that would exercise the stateful wrappers
   end-to-end are **deferred**: they need a `wayland-client` dependency the
   fuzz crate does not take yet, so the fuzzer claims only the server-side
   surface that is reachable today. CI runs it as a scheduled nightly job
   (also triggerable on demand).
6. **Benchmarks** — `cargo bench -p wlr --bench dispatch`. Criterion runs
   three groups: `handle_borrow` and `scene_op` are safe/raw pairs, each
   measuring a safe call against the raw `wlr-sys` sequence to expose wrapper
   overhead, while `signal_emit` measures the libwayland signal machinery
   rather than the safe layer (no public API drives that observer outside
   `Backend::run_all`). CI records `develop`-push results as artifacts;
   informational, not gating.

## 0.20.21

Pointer constraints and relative pointer motion. All additive.

- `Runtime::create_pointer_constraints_manager(&Display) -> Result<()>` — the
  `zwp_pointer_constraints_v1` global. A client can **lock** the pointer (the
  cursor is frozen in place — for FPS games and 3D viewports) or **confine** it
  (the cursor is clamped to a region of a surface). The crate drives the whole
  enforcement in the pointer path: a constraint activates when its surface holds
  the seat's pointer focus (and deactivates on leave, warping to the client's
  `cursor_hint` on lock release); while locked, the cursor does not move; while
  confined, motion is clamped into the region. When a client moves the confine
  region off the current cursor (via `set_region`), the cursor is re-anchored
  into the new region rather than wedging — so a client cannot freeze its own
  pointer.
- `Runtime::create_relative_pointer_manager(&Display) -> Result<()>` — the
  `zwp_relative_pointer_manager_v1` global. Unaccelerated relative motion
  deltas are delivered to bound clients on every pointer motion, which is what
  makes a locked pointer usable (the cursor is frozen, but the client still
  receives the deltas).
- `Runtime::cursor_position(&self) -> (f64, f64)` — the cursor's layout
  position (a thin alias of `pointer_position`), for observing the cursor.

Errors if either `create_*` is called twice. No existing item's name or
signature changed.

## 0.20.22 — output management, M5 render & scene foundations

Two milestones ship together (0.20.21 predates both). All additive.

### Output management (`zwlr_output_management_v1`)

A compositor can now advertise output management, so any standard tool
(`wlr-randr`, `kanshi`, `wdisplays`, `nwg-displays`, or a bespoke settings app)
can enumerate output heads and request an atomic reconfiguration — resolution,
position, scale, transform, enabled/disabled.

- `Output::modes(&self) -> Vec<Mode>` and the new `Mode { width, height,
  refresh_mhz, preferred }` — enumerate an output's advertised modes.
- `Output::set_mode(width, height, refresh_mhz)`, `set_scale(f32)`,
  `set_transform(Transform)`, `disable()` — output-state setters, each built and
  committed with the same `wlr_output_state` scaffold as
  `enable_with_preferred_mode`.
- `Runtime::create_output_manager(&Display) -> Result<()>` — the
  `zwlr_output_manager_v1` global. `apply`/`test` requests are handled
  synchronously: every head is validated (`wlr_output_test_state`) before any is
  committed, then either all commit and the client is told `succeeded`, or none
  is changed and it is told `failed`; the configuration is destroyed exactly
  once. Position, which `wlr_output_head_v1_state_apply` does not apply, is set
  manually. Errors if called twice.
- `OutputHandler::output_configuration_applied(&mut self, Vec<AppliedHead>)` — a
  defaulted, additive notification carrying **owned** `AppliedHead` data (no
  borrowed protocol object escapes the handler), the compositor's cue to
  re-derive geometry and persist the layout.
- `Runtime::update_output_manager_state(&self)` — re-advertise head state after
  an output is added, removed, or reconfigured.
- `Runtime::schedule_frame(id: OutputId) -> Option<()>` — schedule a frame for an
  output by id (the handle-free counterpart of `Output::schedule_frame`, for a
  re-enabled output whose only identity is its id).

Also fixes a **latent teardown use-after-free** affecting every seat-scoped
manager global (data-control, virtual-keyboard, relative/locked/confined
pointer): `Display::drop` now calls `wl_display_destroy_clients` before
`wl_display_destroy`, so client device resources are torn down while their
manager globals are still alive — matching what every wlroots compositor does.

### Geometry, transforms and regions

- `Box2D` and `FBox` — `wlr_box` and `wlr_fbox`, with the layout pinned to
  wlroots' at compile time so passing one across is a pointer cast. Predicates
  (`empty`, `contains_point`, `contains_box`, `closest_point`, `intersection`,
  `transformed`, `equals`) are FFI calls rather than reimplementations, so the
  edge cases cannot drift: containment is half-open, `contains_box` is false
  when *either* box is empty, and `closest_point` reports `None` where wlroots
  writes NaN. `From`/`Into` for `(x, y, width, height)` tuples, which is what
  the older signatures such as `Runtime::output_layout_box` use.
- `Transform` — the eight `wl_output_transform` values, with `invert`,
  `compose` (documented as non-commutative once a flip is involved),
  `apply_coords`, and lossless conversion to and from
  `wlr-sys`'s `wl_output_transform`, so a `wayland-server` consumer is never
  forced to launder a transform through this crate's type.
  **`apply_coords` is not a point transform** despite its C name: it swaps the
  axes for the four transforms that turn them and does nothing otherwise. Its
  doc says so; `Box2D::transformed` is the real one.
- `Region` and `RegionRef<'_>` — owned and borrowed pixel regions, covering
  both pixman's set operations (`union`, `intersect`, `subtract`, `translated`,
  `rectangles`, `extents`, `contains_point`) and wlroots' own helpers
  (`scaled`, `scaled_xy`, `transformed`, `expanded`, `rotated_bounds`,
  `confine`). No public API takes or returns a raw `pixman_region32`.
  `expanded` takes a `u32`, making wlroots' non-negativity precondition
  unrepresentable; `rotated_bounds` takes **radians**, which the headers do not
  say and which `tests/region.rs` pins.

### Rendering

The one part of wlroots a compositor genuinely *owns*: a renderer, an
allocator, a swapchain, a texture and a render pass are all created by the
compositor and freed by the compositor. Verified rather than assumed — the only
`wlr_renderer_destroy`/`wlr_allocator_destroy` calls inside wlroots 0.20.2 are
for the DRM backend's own internal renderer — so these types have real `Drop`
impls, and there is no "was it destroyed behind my back?" error among their
failures.

- `Renderer` — `autocreate` (whatever wlroots picks for a backend) or `pixman`
  (software, no GPU, no backend needed). Reports `features()`, `buffer_caps()`,
  `texture_formats()` and a **borrowed** `drm_fd()`; registers the buffer
  factory globals with `init_wl_display`/`init_wl_shm`; makes textures, render
  timers and render passes. `is_lost()` latches when the GPU is reset, and a
  compositor driven by `Backend::run_all` hears about the runtime's own renderer
  through the new `OutputHandler::renderer_lost` instead.
- `RendererRef<'_>` and `AllocatorRef<'_>`, from `Runtime::renderer_ref()` and
  `Runtime::allocator_ref()` — **non-owning** views of the pair
  `Runtime::init_graphics` creates, which only `Runtime::replace_renderer` ever
  frees. They carry the same queries with no `Drop` and no way to acquire one,
  because handing out an owning type for those would put a double free one `drop`
  away. A pair that was lent out through either is **leaked** when it is
  replaced, as a view of it may still be around: a compositor that switches asks
  `Runtime::renderer_kind()` instead.
- `Texture<'r>` — borrows the renderer that made it, which is how wlroots'
  "textures must be destroyed separately" stops being a rule to remember and
  becomes a compile error (`tests/ui/texture_outlives_renderer.rs`).
  `update_from_buffer` documents its own **routine** failure: the pixman
  renderer implements no update path at all, and callers must be prepared to
  rebuild the texture instead. `read_pixels` bounds-checks the destination
  slice, which wlroots does not.
- `RenderPass<'r, 'b>`, with `TextureOptions`/`RectOptions` builders,
  `RenderColor`, `BlendMode` and `FilterMode`. **Dropping a pass submits it**:
  `wlr_render_pass_submit` is the only thing that frees a pass, wlroots has no
  cancel, and a forgotten pass leaks GPU memory. `submit()` is the same call
  with the answer returned. One live pass per renderer; a second returns
  `Error::Reentrant`.
- `Allocator<'r>` and `Swapchain<'a>`, with `SWAPCHAIN_CAP`. A swapchain whose
  allocator died reports `Error::Destroyed("wlr_allocator")` from `acquire`
  rather than calling into it — wlroots nulls the field from its own listener,
  so that is a fact rather than a cached guess.
- **`OwnedBuffer` and `LockedBuffer` are not interchangeable.** An allocator
  hands out the *producer* reference (released with `wlr_buffer_drop`); a
  swapchain hands out the *consumer* reference (released with
  `wlr_buffer_unlock`). Mixing them up is a leak in one direction and a
  premature free in the other, and wlroots diagnoses neither — so they are
  different types that both deref to the read-only `Buffer<'_>`.
- `DrmFormat`, `DrmFormatSet` (+ the `Ref` views), `FourCc` and `Modifier`.
  `DrmFormatSet::intersect` returns `Err` for an **empty** intersection as well
  as for a failure, because `wlr_drm_format_set_intersect` reports both as
  `false` and gives nothing to tell them apart; guessing would be wrong half the
  time.
- `DmabufAttributes` / `DmabufAttributesRef<'_>` — owned (closes its
  descriptors) and borrowed (closes none, because `Buffer::dmabuf`'s descriptors
  belong to the buffer). `try_clone` dups. `plane_fd` dups too, rather than
  handing out a descriptor the attributes still own.

Four wlroots assertions are reachable from an obvious safe call here, and every
distro builds wlroots without `NDEBUG`, so tripping one **aborts the process**.
They are checked in Rust instead: a renderer's own listeners are unlinked before
it is destroyed, `texture_from_pixels` rejects a zero dimension or a short
slice, `add_rect` rejects a negative extent, `add_texture` rejects a source box
outside its texture (and a texture belonging to another renderer), and
`Swapchain::create` rejects a non-positive size.

One implementation note worth knowing: `texture_from_pixels` keeps its own copy
of the pixels. wlroots wraps the caller's pointer in a buffer it immediately
drops, and the pixman renderer goes on reading through that *original* pointer —
so a `&[u8]` argument cannot promise what the texture needs.

### Colour

`wlr/render/color.h` in full: the vocabulary the render API speaks, and the
transforms a colour-managed compositor applies. Wrapped here rather than with
the colour-management protocols later, because a render pass cannot be described
without it.

- `NamedPrimaries`, `TransferFunction`, `ColorEncoding`, `ColorRange`,
  `ChromaLocation` and `AlphaMode`, plus the set types `ColorEncodings` and
  `TransferFunctions`. **Three of those C enums are bitmask-valued and three are
  sequential**, and nothing in the Rust shows which — `ColorEncoding::Bt709` is
  2 while `ColorRange::Limited` is 1. `tests/render_color.rs` pins every value
  against wlroots' own constants. The same enum is a *set* on the renderer
  (`Renderer::color_encodings`) and a *single value* on a texture, which is why
  there are two types rather than one.
  `TransferFunction` deliberately has no `Default`: its variants start at
  `1 << 0`, so the "unset" wlroots reads out of a zeroed struct is not a member
  of the enum, and this crate spells it `Option<TransferFunction>`.
- `Cie1931Xy`, `ColorPrimaries` and `ColorLuminances` — `#[repr(C)]` twins with
  their layouts pinned to wlroots'. `ColorPrimaries::named` fills one from a
  well-known volume; `transform_absolute_colorimetric` computes the 3×3
  conversion between two, and refuses a degenerate one rather than letting
  wlroots invert a singular matrix.
- `ColorTransform` — immutable and reference-counted, so `Clone` is a genuine
  second reference and one may outlive every renderer that ever applied it.
  Built from an ICC profile (where wlroots was compiled with lcms2), an inverse
  EOTF, three 1-D lookup tables, a matrix, or a pipeline of other transforms.
  **The matrix is row-major**, verified against `multiply_matrix_vector` in
  wlroots' `render/color.c` rather than guessed from a header that says only
  "a 3×3 matrix" — and it is the same order `transform_absolute_colorimetric`
  produces, so the two compose.
- Three more wlroots assertions are checked in Rust: an empty transform pipeline
  (`init_pipeline` asserts a non-zero length), mismatched or empty lookup
  tables (`init_lut_3x1d` reads `dim` entries from all three pointers whatever
  their real lengths, and a `dim` of 0 makes the evaluator index at `SIZE_MAX`),
  and a degenerate colour volume (`matrix_invert` asserts `det != 0`, and
  `ColorPrimaries::default()` is all zeroes — that one aborted the test binary
  before the check existed).
- The colour setters on `TextureOptions` and `BufferPassOptions` **fail** rather
  than being ignored when the renderer cannot honour them. wlroots' own answer
  is to draw anyway, untagged, which turns a colour-managed compositor into a
  quietly mis-rendering one.

### Explicit synchronisation

- `SyncTimeline` — a reference-counted DRM sync-object timeline, with
  `create`/`import`, `signal`, `check`, `transfer`, `export`, and the sync-file
  pair. `check` collapses wlroots' two-level answer the only way that keeps
  both: `Err` is "the ioctl failed", `Ok(false)` is "not ready yet".
- `SyncFlags::WAIT_FOR_SUBMIT` and `WAIT_AVAILABLE`. These are libdrm's
  `DRM_SYNCOBJ_WAIT_FLAGS_*`, not wlroots symbols, so they are not in `wlr-sys`
  and this crate writes them out — and they are **not** bits 0 and 1, because
  `WAIT_ALL` holds bit 0. `tests/render_sync.rs` reads the installed `drm.h` and
  compares.
- `EventLoop::wait_for_timeline` returns a `SyncWaiter<'_>`: a one-shot wait
  registered on the loop, cancelled by dropping it. `wlr_..._waiter_finish` is
  legal *and required* after the callback has fired — the callback path releases
  nothing — which was verified in wlroots' source rather than inferred from the
  header's word "cancel", since the two readings differ by a leak in one
  direction and a double free in the other. The waiter borrows the loop, so
  outliving the display is a compile error.
- The timeline's DRM descriptor must outlive the timeline: wlroots keeps it and
  uses it to destroy the kernel object. That one is documented rather than
  borrow-checked, on purpose — a lifetime there would make storing a timeline
  beside the renderer it came from a self-referential struct, and wlroots'
  whole reason for reference-counting timelines is that they are stored.

### Backend-specific renderer surfaces

Every `wlr_gles2_*`, `wlr_vk_*` and `wlr_pixman_*` accessor is undefined
behaviour on an object of the wrong kind, and each ships a separate
`wlr_*_is_*` test the caller is trusted to have run. Here the test produces a
value instead: `Renderer::as_pixman`, `as_gles2` and `as_vulkan` answer `Some`
only when it passed, and every backend-specific call hangs off the view. The
precondition is unrepresentable rather than documented.

- `Pixman<'_>`, `Gles2<'_>` and `Vk<'_>`, plus `Texture::pixman_image`,
  `gles2_attribs`, `vulkan_attribs` and `vulkan_has_alpha`, and
  `RenderTimer::is_gles2` (there is no `wlr_render_timer_is_vk` to mirror).
- `Egl`, for a compositor that initialises EGL itself, with
  `Renderer::gles2_from_egl` **consuming** it — that is wlroots' only release
  path, since there is no `wlr_egl_destroy`, so an `Egl` that never reaches a
  renderer leaks. Stated rather than papered over.
- GL names, Vulkan handles, `EGLDisplay` and `pixman_image_t` cross as whatever
  `wlr-sys` generated, from `unsafe` functions, with no `gl`/`ash`/`pixman`
  dependency and no normalisation. This crate wraps wlroots' *use* of those
  libraries; re-typing a handle would put two definitions of it in one process.

### The scene graph

Before M5 the only thing a consumer could put in the scene was a rect or a
pixel buffer, at the root, in a band, or in a toplevel. Now the graph itself is
addressable: trees, nesting, restacking, reparenting and hit testing, all by id.

- `NodeId` — the storable identity of a scene node, and the first id in this
  crate that is **addon-backed for its whole family**. `wlr_scene_node_destroy`
  frees the node *and every descendant* with no announcement; a payload on each
  node's own `wlr_addon_set` is what tells this crate, because wlroots runs an
  addon's destructor for every node it frees, cascade included. So a `NodeId`
  goes stale at exactly the right instant and every call on it misses cleanly
  from then on — see `tests/scene_destroy.rs`, which asserts that for a
  three-deep tree through every entry point.
- `NodeKind` and the borrow-scoped handles `SceneNode<'_>`, `SceneTree<'_>`,
  `SceneRect<'_>`, `SceneBuffer<'_>`, reached through `Runtime::with_node`,
  `with_tree`, `with_rect` and `with_scene_buffer`. Handles are read-only
  observation surfaces; every mutation is a by-id call on `Runtime`. The
  downcasts (`try_as_tree`/`try_as_rect`/`try_as_buffer`) check wlroots' type
  tag first — the C helpers are bare pointer casts and undefined behaviour on a
  mismatch.
- While a handle borrow is live, `destroy_node`, `reparent_node`, `remove_rect`
  and `remove_buffer` all return `None` without acting. A closure that freed
  the node it was just handed would be left holding a dangling handle, and a
  documented rule is weaker than a check.
- Structure: `create_tree_in_band`, `create_tree_under`, `create_rect`,
  `create_scene_buffer`, `destroy_node`, `reparent_node`, `set_node_enabled`,
  `set_node_position`, `place_node_above`, `place_node_below`,
  `raise_node_to_top`, `lower_node_to_bottom`.
- Queries: `node_kind`, `node_position`, `node_coords`, `node_enabled`,
  `node_parent`, `node_children`, `node_at`, `for_each_buffer`,
  `scene_root_node`, `band_node`, `rect_node`, `buffer_node`.
- Buffer nodes: `set_scene_buffer` (with `SceneBufferOptions` carrying a damage
  region and an explicit-sync wait point), plus `set_scene_buffer_dest_size`,
  `_source_box`, `_opaque_region`, `_transform`, `_opacity`, `_filter`,
  `_transfer_function`, `_primaries`, `_color_encoding` and `_color_range`.
- **The scene-node calls check what wlroots asserts, and answer `None`.** Arch
  ships wlroots with assertions enabled, so an unchecked call would abort the
  process rather than fail: `place_node_above`/`_below` refuse a node placed
  against itself and a pair with different parents, `reparent_node` refuses a
  cycle, the size setters refuse a negative dimension, and
  `set_subsurface_tree_clip` refuses a node with no client surface under it.
  `tests/scene_tree.rs` and `tests/subsurfaces.rs` exercise them, and the
  process surviving those tests *is* the assertion. The rest of the crate does
  the same with the result each call has: a `Result` is an `Error::Operation`,
  and a call that returns nothing does nothing. That covers the assertions in
  the wlroots functions this crate calls, checked one by one against 0.20.0; it
  is not a promise about those wlroots reaches on its own, from its listeners
  or a driver.
- Three origins, because not every node in the scene is the consumer's to
  restructure. Nodes this crate created for them are fully mutable; the scene
  root and the six bands are readable and enable-able but never destroyed,
  restacked or reparented; and a node wlroots owns — a toplevel's tree, a layer
  surface's tree, a client's surface node — gets an id when `node_at` or
  `node_children` reaches it, but only reads and property changes. Restack
  those through `raise_toplevel` and its siblings, which keep this crate's own
  placement bookkeeping straight.
- `RectId` and `BufferId` are unchanged and still work exactly as before, but
  the nodes under them now carry the same payload: `rect_node`/`buffer_node`
  bridge to the node API, a cascade that frees such a node drops its row (so
  `remove_rect` afterwards misses instead of double-destroying), and
  `reparent_node` recomputes the parent tracking those two tables still use.

### Cargo features

`wlr` now re-exports `wlr-sys`' feature names one for one — `drm-backend`,
`x11-backend`, `libinput-backend`, `session`, `gles2-renderer`,
`vulkan-renderer`, `xwayland` — with the same default set, and forwards them
rather than letting `wlr-sys` pick its own. They decide which wlroots headers
are bound, and so which of the `wlr_has_*` cfgs are set: building without
`gles2-renderer` removes `Renderer::as_gles2`, `Gles2` and
`RenderTimer::is_gles2`, because the symbols behind them are no longer there.

### Logging

- `LogLevel`, `init_logging` and `log_verbosity`. `init_logging` installs a
  process-global sink (wlroots' callback has no user-data pointer, so there can
  only be one) and sets the verbosity.
- Two things worth knowing before you install one. **wlroots does not apply the
  verbosity filter to a custom callback** — that test lives inside its own
  stderr logger — so this crate applies it in the trampoline, and `level` means
  the same thing either way. And a **panic escaping the sink is caught and
  discarded**: a logger that aborts the process is worse than one that loses a
  line. Everywhere else in this crate a panic aborts, deliberately; this is the
  one exception.
- Lines longer than 4 KiB are truncated. Rust cannot read a `va_list`, so the
  formatting goes back through C's `vsnprintf` into a fixed buffer, and
  two-pass sizing would need `va_copy`, which stable Rust also lacks.

### Internal

- The `wlr_addon` code that backs `OutputId`/`ToplevelId`/`LayerSurfaceId` is
  now a reusable substrate rather than one hand-rolled copy in `id.rs`. No
  public API change; the existing suite passing unchanged is the acceptance
  criterion.

## 0.20.23 — XWayland

An additive XWayland wrapper: a compositor can host X11 clients as
first-class windows, place and decorate them, and handle override-redirect
pop-ups. Gated on the `xwayland` feature (on by default) and the
`wlr_has_xwayland` cfg, so a build without the wlroots xwayland headers is
unaffected. All additive — no existing item's name or signature changed.

### Server lifecycle

- `Runtime::create_xwayland(&Display, lazy: bool) -> Result<()>` — start the
  lazy (or eager) XWayland server. Errors if called twice.
- `Runtime::xwayland_display_name(&self) -> Option<String>` — the reserved
  `:N` display, available as soon as `create_xwayland` returns (the lazy
  manager reserves the socket up front), so `DISPLAY` can be exported before
  the first client connects.
- `Runtime::set_xwayland_seat(&self)` — point XWayland at the runtime's seat,
  wiring the clipboard/primary/DND bridge.

### Surfaces

- `XwaylandSurface<'h>` with read accessors: `id`, `geometry`, `title`,
  `class`, `instance`, `role`, `pid`, `is_modal`, `override_redirect`,
  `override_redirect_wants_focus`, `has_surface`, and `window_type` →
  `XwaylandWindowType` (normal/dialog/splash/utility/…).
- `XwaylandSurfaceId`, plus `dangling_for_test`/`dangling_nth_for_test`
  constructors for consumers' unit tests.
- State setters on `Runtime`, keyed by id:
  `configure_xwayland_surface(Box2D)`, `set_xwayland_surface_position`,
  `set_xwayland_surface_visible`, `activate_xwayland_surface`,
  `set_xwayland_surface_maximized`, `set_xwayland_surface_fullscreen`,
  `set_xwayland_surface_minimized` (the last writes `_NET_WM_STATE_HIDDEN`),
  and `close_xwayland_surface`.

### Placement, stacking and focus

- `Runtime::raise_xwayland_surface`, `restack_xwayland_surface`,
  `reparent_xwayland_surface_to_band(Band)` — move a surface's scene node
  within/between bands (managed toplevels vs the override-redirect band above
  them).
- `focus_xwayland_surface_keyboard`, `xwayland_surface_has_keyboard_focus`,
  `xwayland_surface_parent` (the transient-parent chain, for dialog
  centering).
- Scene observers for tests: `xwayland_surface_scene_parent_band`,
  `xwayland_surface_scene_position`.
- `Runtime::add_buffer_in_band`/`raise_buffer`/`raise_rect` — band-scoped
  scene primitives that let a consumer build server-side decorations as
  siblings of an X11 window's content.

### Handler callbacks (`ToplevelHandler`, all defaulted)

Additive, defaulted methods so existing implementors compile unchanged:
`xwayland_surface_associate`, `xwayland_surface_mapped`, and the
request/configure/activate/minimize seams the xwm drives.

### Map-race fix

Two races could leave a managed X11 window stuck at the map timeout — a
buffer committed before `associate` (wlroots never maps from that path), and
frame-callback starvation on an undamaged headless output. The wrapper maps a
buffered-but-unmapped surface at `associate`, and adds a per-surface
pre-map commit listener that calls the new
`Runtime::schedule_frame_all(&self) -> usize` so XWayland's handshake frame
callback is answered. Bounded to the handshake commits; never busy-loops.

## Unreleased — input methods that hand keys back

### Fixed

- With fcitx5 running, almost no key got to a text field. Such an input method grabs the keyboard, and sends on what it does not use with a virtual keyboard of its own. Those keys and modifiers go to what has the focus now. They used to go to the grab again, so the program got the releases only, and a password field nothing at all.
- An input method that makes its virtual keyboard before it grabs was told that there is no keymap, and could not read a key. A virtual keyboard becomes the seat's once it has a keymap, not as it is made, and the one of the input method not before it sends a key.
- The user's keyboards with the same keymap are as one. A modifier that is held or latched on one counts for keys on the others, and what is locked (Caps Lock, Num Lock) and the layout are the same on all, with their lights, also on one that is plugged in later. Only the modifiers of the keyboard that was attached last were sent on and were in `KeyEvent::modifiers`. Virtual keyboards have their own.
- A window that got the focus was told only of the keys that were down on one of the keyboards.
- A key is read by the keymap of the keyboard that it was typed on. `KeyEvent::keysym` and the client went by that of the keyboard that was attached last, so what a program typed with a keymap of its own came out wrong after another one was attached.

### Changed behaviour

- `SeatHandler::key` is not called for what an input method sends on past its grab, as it was called when the user typed it. It is still called for virtual keyboards of other clients.
- After an unlock the seat keeps the keyboard that it has, until a key comes from another one. It went back to the last that was attached.
- `Runtime::keyboard_state` and `pending_keyboard_state` are of the user's own keyboard, if there is one. They were of a virtual keyboard if that was attached last.
- A client is told of a keymap when what is typed next is by another one. Keyboards with the same keymap count as one.

No public signatures changed.

## 0.20.45 — sliders and menus with the button held

### Fixed

- A client never heard of a release if it had a popup with a grab and the pointer had left the surface that was pressed. A slider in a popup stayed pressed when it was dragged past the edge of the popup, as did a selection of text. The surface that was pressed keeps the pointer until the last button is released now, as it does without a popup. If the press itself opened a popup with a grab, as in a menu bar, the pointer still goes from surface to surface of that client with the button held, and now the one that it was last on gets the release: the user can let go over an item. A press outside closes the popups as before, and a drag-and-drop goes to what it is over.

No public signatures changed.

## 0.20.44 — who draws the title bar, inhibitors that can be seen, and bad popup requests

### New

- `Runtime::create_server_decoration_manager` advertises the KDE protocol for title bars, the only one that GTK knows. Without it GTK programs draw a title bar of their own and do not say so. Give it `ServerDecorationMode::ServerSide` if you draw title bars.
- `ToplevelHandler::server_decoration_changed` says who draws the title bar of a window by that protocol, and `Runtime::server_decoration_mode` says it again. The client decides there, and you cannot answer with another mode. A client may use xdg-decoration as well. Go by that one then, as long as its object is there.
- `ToplevelHandler::decoration_created` and `decoration_destroyed` tell of the xdg-decoration object itself. A client without one draws its own title bar, and one that has it and states no preference leaves that to you. The first comes before `initial_commit`, so in time for the size.
- `ToplevelHandler::request_minimize` is the request to be minimized, which was read into `ToplevelRequested` only. Offer it by `WmCapabilities::MINIMIZE`, or most clients show no button for it.
- `XwaylandSurface::decorations` says whether an X11 window wants a title bar and borders from you (`_MOTIF_WM_HINTS`), and `ToplevelHandler::xwayland_decorations_changed` that it may have changed.
- `Runtime::set_idle_inhibit_by_visibility(true)` has an idle inhibitor count only while its window, popup, panel or subsurface is mapped, as the protocol has it. **Call it**, or a video player that has hidden its window keeps the screen on. One whose surface was never given a role counts all the time: programs without a window make it, which are started to keep the screen on. Without the call each counts for as long as it is there, as before.
- `Runtime::set_toplevel_idle_inhibit` says whether the idle inhibitors of a window count. Say `false` while it is minimized or on a workspace that is not shown. It has no effect without the call above.

### Fixed

- A client could crash the compositor with a long chain of popups on one another, or with one that is its own parent, because wlroots closes them by a call to itself for each. A client that has more than 64 levels of them is disconnected with a protocol error now (`xdg_wm_base.invalid_popup_parent`), as is one that puts a popup on a surface whose own popup it has destroyed. The others go on.
- A client could abort the compositor with `xdg_popup.reposition` before the popup's first commit. The place holds for the first configure now.
- A client could crash the compositor with `zwlr_layer_surface_v1.get_popup` and a popup that was closed already, as it is when the window it was on is hidden. That does nothing now.
- While the session is locked, an idle inhibitor whose surface becomes part of the lock screen later counts at once. It used to count when the next inhibitor came or went.

No public signatures changed.

## 0.20.43 — keys held for a menu, and a lock screen that only the user types at

### Changed behaviour

- Virtual keyboards and pointers do nothing while the session is locked. Any program could try passwords with one, or change the keymap that the user's password is read by. To let one, such as a lock screen's own on-screen keyboard, override `SeatHandler::virtual_input_while_locked`. The default lets none.
- Input methods do not work at the lock screen, and no handler can allow it. A text field there is not told that it has the focus, what an input method commits is dropped, and its popups are not shown. `add_input_popup_in_band` returns `None` for `Band::Lock`, locked or not. After the unlock all is as before.
- Idle inhibitors do not count while the session is locked, unless they are on a surface of the lock screen. A film behind it kept the screen on.
- While the session is locked, clients of the idle notifier are told that somebody is there once in 5 seconds at most. With a timeout of a few milliseconds any client saw each key of the password: how many there are, and their rhythm. The first input after the lock is told at once, and so is the first after an output was turned off, so a dark screen wakes. Give a timeout for the lock screen more than 5 seconds. Your own handlers are called for all input. A client that may capture the screen can still see what the lock screen draws for each key: hide `zwlr_screencopy_manager_v1` with `Runtime::set_global_filter` from those that should not.
- A key that comes while the handler of another one runs waits for the answer of `SeatHandler::key`, and what is typed after it waits as well. It used to be forwarded whatever the handler returned, so a client could get a key that the compositor had consumed. One that is not answered by the time the session is locked is dropped.
- A second press of a key without a release between is not forwarded, whatever the handler returns. The handler is still called for it.

### New

- `Runtime::hold_keys` holds back what is typed, for a menu that takes a moment to appear. `send_held_keys` hands it to the `KeyboardTarget` that you name (the id of a window, layer surface, popup or X11 window will do), and drops it if that one does not have the keyboard focus. `drop_held_keys` forgets it, and `is_holding_keys` tells whether there is a hold. Shortcuts work meanwhile. A hold ends by itself after the time you give, at most `Runtime::MAX_KEY_HOLD`. The keys are dropped as well when the session is locked, and when the keyboard goes or its keymap changes. An input method that keeps a keyboard grab but is never active gets no more keys after a hand-over.
- `SeatHandler::virtual_input_while_locked` decides whether a virtual keyboard or pointer counts at the lock screen. It is given a `VirtualInput`: which `VirtualDevice` it is, and the process, user, group and security context of its client.
- `SeatHandler::session_unlock_requested` can refuse a locker's unlock. The session then stays locked, as after a locker that died: start another one, or the user has no way in. The default accepts, as before.
- `Runtime::set_global_filter` decides which globals a client sees, by the interface and the client's credentials and security context (`GlobalRequest`, `SecurityContextRef`). Use it to keep what is meant for the desktop from an app in a sandbox. Set it before clients connect.
- `Runtime::set_cursor_theme` chooses the theme and the size of the cursor's images, before `create_seat` or while running. If there is no such theme, it is the one named `default`. If the theme has cursors but no ordinary pointer, it returns an error and the old one stays.
- `KeyEvent::keycode` says which key an event is of. `KeyEvent::with_keycode` sets it for tests.
- `LayerSurface::namespace`, `pid` and `security_context` say what a layer surface is for and whose it is. The documentation of `pid` says what it does not prove.

### Fixed

- When the seat's keyboard went away, the seat was left without one, and what was typed on the others was lost. It now goes to the last of the others.
- When an input method let go of its keyboard grab, the window with the focus was not told which modifiers are down.
- An idle inhibitor that went between two runs was counted for ever.
- A seat that was created after `destroy_seat` had no cursor to be seen, and the cursor theme of the one before was never freed.

No public signatures changed.

## 0.20.42 — another renderer while running, and X11 events that got stuck

### New

- `Runtime::replace_renderer` makes another renderer and puts it to use in a running compositor, from the GPU to the CPU or back. Call it from `OutputHandler::renderer_lost` to go on after a lost GPU, which used to end the run. Clients stay connected, and their windows keep their contents where they can be read back; its documentation says what cannot. If the new renderer can't be made, nothing changes.
- `OutputHandler::renderer_replaced` tells when the new renderer is in use. Set your own `OutputCursor` images again there.
- `Runtime::init_graphics_with` takes a `RendererChoice`: what wlroots picks, or the CPU renderer. There is no need to set `WLR_RENDERER` for that.
- `RendererKind` tells the renderers apart. `Runtime::renderer_kind` returns the one in use.

After a switch from the GPU to the CPU, a client that already draws with dmabufs can show nothing new until it is started again. The protocol has no way to tell it.

The switch has been tested with the CPU renderer and with software OpenGL, not yet on the hardware of a GPU.

### Fixed

- A copy in an X11 program sometimes did not reach Wayland programs, and an X11 window did not appear, until something else happened in X. libxcb had read the event at a time when wlroots does not look for any. `run_all` now has wlroots look whenever that may be so, which replaces what 0.20.41 did for the arrival of a window's surface only.
- `renderer_lost` is delivered for a renderer that was made during a run as well.

### Changed

- With Xwayland, libxcb 1.14 (2020) or later is needed.

No public signatures changed.

## 0.20.41 — a lost backend, and outputs that move or go

### New

- `Runtime::warp_cursor` moves the cursor to a point of the layout, or the nearest one on an output. Use it to take the cursor along when you move outputs. It announces no motion and leaves the pointer focus as it is until the next one.
- `Runtime::remove_from_layout` takes an output out of the layout, as for one that the user disabled: the pointer can't get there and nothing is captured of it. `set_output_position` puts it back. Clients of the output manager are still given a place for it, which one that enables it without a place then asks for. wlroots takes away its `wl_output` global meanwhile, so don't use it for an output that is only powered off.

### Fixed

- Losing the backend aborted the process, for example when seatd stopped or the primary GPU went away. A run now ends with `Error::Destroyed`, as documented.
- A click in an X11 window was lost or landed elsewhere if the pointer had got there in a single step after the window had moved. Such a window is now always told where the pointer is, if need be with one more motion that is 1/256 of a pixel off.

No public signatures changed.

## 0.20.40 — no aborts from safe calls, and a session lock that hides the desktop

### Changed behaviour

- `should_stop` can be asked without a new event. The first turn of a run no longer waits, and neither does a turn that follows a handler call, because the handler may have changed the answer. A `should_stop` that always returns `true` used to return after one event; it now returns at once. To run until something happens, have the handler for it set a flag and return that flag.
- A `should_stop` that causes an event on every turn now keeps the CPU busy, where 0.20.39 slept. An example is calling `schedule_frame` in it each time while `frame` commits nothing to that output, or fails to. Call it only when there is something new to draw.

### New

- `SeatHandler::session_lock_requested` lets the compositor say who may lock the session. **Override it.** Whoever locks can also unlock, so without it any client can take the place of a locker that died and unlock without a password. It is given the client's credentials and security context. The default accepts everyone, as before.
- `Runtime::session_lock_is_presented` and `SeatHandler::session_lock_presented` tell when the session is locked and every output that is on shows it. Wait for that before suspending. It is true with no output on, and can turn false when an output is plugged in, enabled or given another frame.
- `XwaylandSurface::requested` returns the maximized, minimized and fullscreen state an X11 window asks for, including before it is mapped. That state used to be lost if the client created and mapped the window in one go.

### Session lock

- Only the lock screen is painted while the session is locked. An output that was plugged in, turned on, resized, rescaled or moved during a lock could show the desktop, as could a root rect added or raised meanwhile. If the desktop can't be hidden, `commit_output` and `commit_scene_output` return an error and paint nothing.
- `locked` is sent once every output that is on has presented a frame of the locked session, so a locker can safely suspend the system on it. It used to be sent before such a frame was painted, and never while an output was off.
- `locked` no longer waits for the lock surfaces: a blank screen is enough.
- Only frames painted by `commit_output` or `commit_scene_output` count. A compositor that renders an output in another way, or not at all, keeps the locker waiting while that output is on. While the session is locked, `OutputHandler::frame` is called about every 100 ms until there is such a frame.
- `session_lock_changed` and `is_session_locked` report the lock as soon as it is accepted, before it is on screen. Do not suspend on them.
- Each lock surface is shown on its own output, at that output's logical size, and follows it when it is moved, resized, rescaled or rotated. All of them used to be painted at the corner of the layout, at the size in pixels.
- The keyboard goes to the lock surface the user presses on. If the one that has it is destroyed or its output goes away, another one gets it, or the next one that appears. It used to go nowhere and not come back. Where outputs overlap, the topmost one has it.
- A lock lasts as long as its locker lives, across runs. A session lock that outlived its run could never be unlocked: the unlock was not heard, and no other locker was let in, even after the first one had gone. If the locker dies, the session stays locked and another locker can take over, if the compositor lets it.
- An unlock between two runs is honoured, and the next run reports it. A lock requested between two runs is taken as the next one begins, but only if the handler accepts it and its client is still there. Until then the session is not locked. Both used to be ignored.
- Call `create_session_lock_manager` before the run that is to serve it. A lock requested through a manager created during a run waits for the next run.
- While locked, `set_node_enabled` on a desktop node takes effect at the unlock, and `node_enabled` returns what was asked for. The scene root can't be disabled meanwhile, and a lock enables it.

### Calls that aborted the process and are now refused

- The toplevel state setters, before the client's first commit and after an unmap, return `None` and stage nothing. Set the state in `initial_commit`.
- Negative rect sizes, negative modes, protocol versions newer than wlroots implements, and a 65th output in the scene.
- `set_subsurface_tree_clip` on a node with no client surface; `Output::set_name` once the output has its global; `Output::lock_attach_render(false)` without a lock; `set_output_position` before `init_output`.
- `OutputCursor::set_buffer` without a renderer or with a mapped buffer; a render format on an output without an allocator; committing a scene to an output without a renderer or size, or through a swapchain of another size.
- A colour transform on an output with an image description.
- `restack_xwayland_surface` on an override-redirect window does nothing. With such a window as the sibling it stacks to the top or bottom; that could drop a window from the client list or send the X server a bad sibling id.
- A transient seat for a client that a global filter hides the seat from is denied.

### Other crashes

- `Popup::position` and `Runtime::popup_position` aborted for layer-shell popups. They work now.
- Moving the cursor of a seat made before the graphics, and looking up a resource of another interface, no longer abort.
- A client could crash the compositor with a touch drag that has no data source, by letting go of it over another client's window.

### Memory safety

- A transient-seat request destroyed after its run could be answered through freed memory. The seat it was answered with was destroyed along with the client's object.
- An activation token dropped by the handler told of its redemption was destroyed twice.
- Pointer constraints, drag icons, text inputs, input methods and keyboards are no longer used after the run that watched them. A popup could be taken for one that had a grab in an earlier run.
- A refused drag without a data source is freed. It used to leak.

### Other

- A run no longer waits with something left to tell the handler or a client. Events caused inside `should_stop` are delivered even if it ends the run, and reach clients at once. They used to wait until something else woke the loop.
- An input method that outlives its run is released, deactivated and told it is `unavailable`.

No public signatures changed. See the compatibility policy above for what
behaves differently.

## 0.20.39 — window geometry, pending configures, layer margins

Additive: three read-only accessors and one new type.

### Added

- **`Toplevel::window_geometry`** — the client's `xdg_surface` window
  geometry, so a compositor can frame the window the client drew rather than
  the size it was configured to (a terminal snaps to its cell grid).
- **`Toplevel::configure_pending`** — whether a configure is scheduled, or
  sent and not yet acked. A compositor that adopts a committed size waits for
  this to clear, so a stale commit cannot undo a resize or a maximize.
- **`LayerSurface::margin`** and **`LayerMargin`** — the client's
  `set_margin` values, which had no accessor.

## 0.20.38 — popup keyboard focus, and an Xwayland map stall

Additive: every new handler method is defaulted, so an existing implementor
compiles unchanged.

### Added

- **Keyboard focus for popups.** `Runtime::focus_popup_keyboard` gives a
  popup the keyboard; `popup_has_grab` tells whether wlroots let a popup take
  its grab.
- **Hit tests by kind.** `popup_at`, `layer_surface_at` and
  `xwayland_surface_at` say which popup, layer surface or X11 window a point
  lands on; `layer_surface_wants_keyboard_now`, `keyboard_focus_position` and
  `toplevel_geometry_offset` round out what a compositor needs to place focus.
- **`SeatHandler::grab_ended`**, delivered at the end of the loop turn once
  wlroots has finished with a keyboard or pointer grab.

### Fixed

- **A popup's grab is judged once, when it is asked for.** It is granted only
  to a client that has keyboard focus, was the last one the user gave input to
  (pen included), or already has a popup on the grab; never while the session
  is locked. A client that asks for the same popup's grab twice is ended
  instead of corrupting wlroots' popup list. A grab whose popups are all gone
  is ended at the end of the turn, and gestures are cancelled at unlock.
- **X11 windows no longer wait forever to map.** wlroots up to 0.20.3 can leave
  a window's `MapRequest` in libxcb's queue after reading the window's
  properties outside its X11 handler (fixed upstream in wlroots!5520). After
  each association the crate sends the window manager a no-op `ClientMessage`
  so wlroots drains the queue. `wlr` now links `xcb` when xwayland is bound.

## 0.20.37 — M7 review pass: input-relay correctness

A correctness pass over 0.20.35's input relays and 0.20.36's shell handles,
from a multi-domain review loop. No trait was added and no public signature
changed: every fix is behaviour, `pub(crate)`-internal, docs, or tests, so an
empty `impl SeatHandler for MyState {}` against any earlier 0.20.x still
compiles and existing callers are unaffected.

### Fixed

- **Touch relays no longer diverge from the seat's state.** `on_touch_up`
  and `on_touch_motion` now gate on the same point-liveness *and* client
  checks the cancel path uses, so an up/motion for a point that was never
  announced (or whose device died mid-gesture) skips both the forward and
  the handler event instead of handing wlroots a clientless point to follow.
  `TouchFrame::send_cancel` returns a `CancelOutcome` (`Cancelled` /
  `NoSeat` / `UnknownPoint` / `ClientlessPoint`) rather than a `bool` that
  conflated the three misses.
- **Relative-motion deltas are validated before they can become wild jumps.**
  `emit_relative_motion` drops non-finite deltas and any whose milli-scaling
  leaves the `i64` range (including the exact `2^63` boundary, where
  `i64::MAX as f64` rounds up) before either the client forward or the
  compositor announce, instead of saturating the cast into a huge jump.
- **Unknown wire values fail toward what is enforced, not away from it.**
  `ConstraintType::from_raw` and `SwitchType::from_raw` fall back to
  `Confined` and `TabletMode`: `Confined` matches the motion path's
  clamp-anything-not-`LOCKED` behaviour, and `TabletMode` cannot trip the
  `lid_closed` derivation for a switch this crate does not recognise.
- **Constraint-region extents saturate** (`saturating_sub`, matching
  `region::box_from_pixman`) instead of overflowing `i32` on a
  client-controlled region spanning most of the coordinate space.
- `load_xcursor_theme` with a NUL in the name, and `destroy_seat` called
  from inside a handler, are loud `debug_assert!`s in debug and quiet
  documented misses in release.

### Additive

- Eleven opaque `*Id` types now share one `opaque_id!` definition (identical
  derives, redacted `Debug`, and dangling-band behaviour); the seat-liveness
  guard behind the client/serial queries is one helper; the gesture and
  session test scaffolds are shared. `DmabufClient`-style harness additions
  are test-only.

### Coverage

- Touch integration now drives a real `wl_touch` client: down and up
  announce with the expected id, and the client-observed forward is asserted.
- Relay-firing tests cover the gesture/touch/switch emits, the
  relative-motion quantisation and its drop boundaries, and the
  seatless/clientless/null-device early returns.
- CI additionally runs the release-only touch-cancel clearing tests
  (`debug_assertions` off), so behaviour pinned only in release builds is
  not behaviour pinned nowhere.

## 0.20.36 — M9 shell completion

The shell-completion milestone. A compositor can now take a handle on any
`wlr_surface` and observe its generic commit/map/unmap/destroy/subsurface
signals; drive per-surface presentation feedback and tearing hints; walk the
subsurface tree; finish the xdg-shell remainder; and serve the long tail
of shell-protocol globals. All additive; the wire behavior is byte-identical
to 0.20.35.

### What you get

- **The `Surface` handle model.** `SurfaceId` and a borrow-scoped
  `Surface<'h>` over any surface the crate tracks, with the queries and
  operations a role or compositor needs: geometry and damage (`extents`,
  `effective_damage`, `buffer_source_box`), identity and role (`id`, `role`,
  `as_toplevel`/`as_layer_surface`), hit-testing (`surface_at`,
  `point_accepts_input`, `accepts_touch`), traversal (`for_each_surface`),
  preferred scale/transform, `send_enter`/`send_leave`/`send_frame_done`, the
  `PendingLock` commit lock, and `unmap`. Every surface the crate sees also
  gets a generic `commit`/`map`/`unmap`/`destroy`/`new_subsurface` listener,
  delivered through new defaulted `ToplevelHandler` methods
  (`surface_committed`/`surface_mapped`/`surface_unmapped`/`surface_destroyed`/
  `new_subsurface`) — additive alongside the role-specific listeners, which
  stay in place.
- **Presentation and tearing.** Per-surface `PresentationFeedback`
  (`send_presented`, plus the `sampled`/`scanned_out_on_output`/
  `textured_on_output` hints, owning the feedback object and released on
  `Drop`) and a borrow-scoped `TearingControl` reached from
  `Surface::tearing_hint`/`tearing_control` — the two wrappers 0.20.34
  deferred on the surface model.
- **Subsurface.** `Surface::subsurface_parent_id`/`subsurface_parent_state`
  over the subcompositor pointer the crate used to discard; the parent
  placement is an owned `SubsurfaceParentState` snapshot, not a handle —
  wlroots frees the role with the parent while the child surface survives.
- **xdg-shell remainder + surface/layer ops.** The `Toplevel`/`Popup` gaps:
  `Runtime::{set_toplevel_bounds, set_toplevel_constrained,
  set_toplevel_parent, set_toplevel_resizing, set_toplevel_suspended,
  set_toplevel_tiled, set_toplevel_wm_capabilities}`, `Toplevel::state`/
  `wm_capabilities`, and the show-window-menu event; the layer-surface
  remainder lands on the same handles.
- **Activation, dialog, foreign, system-bell.** The owned
  `ActivationTokenHandle` (`Runtime::create_activation_token`, the
  `add_activation_token`/`find_activation_token` client-mint and lookup path,
  and `name`/`snapshot`/`is_alive`), the `xdg_dialog` manager with `Dialog`
  access (`toplevel_id`/`modal`), the `xdg_foreign` registry and v1/v2 managers
  with owned `ForeignExported`/`ForeignExportInfo` handles, and the
  `xdg_system_bell` global.
- **Icon and tag.** The refcounted `ToplevelIcon` — a genuine `Clone` per
  reference, `PartialEq` identity — with the icon/tag/description events.
- **Foreign-toplevel and workspace.** Owned `ForeignToplevelHandle` exports
  with the full client request set, `ext_foreign_toplevel_list`, and the
  `ext_workspace` manager/workspace/group handles with batched request
  delivery.
- **Security context and fixes.** The `wp_security_context_v1` manager and the
  owned `SecurityContext` snapshot, and the core `wl_fixes` global
  (`destroy_registry` + `ack_global_remove`, for global/registry lifetime).
- **Lock surface.** The session-lock `LockSurface` handle (`output`,
  `configured_size`, `state`), reached from `Surface::lock_surface`.

### Additive

No `Handlers` supertrait changed and no published item was re-signed. The
generic surface hooks live on the existing `ToplevelHandler` as defaulted
no-ops, so an impl written against 0.20.35 still compiles and still satisfies
`Handlers`. The new `Event` variants ride the `pub(crate)` enum — internal
dispatch, not public surface. `Event` is no longer `Copy` (it now carries the
owned `ToplevelIcon`), which is likewise internal to the crate.

### Coverage

The milestone's 195 wlroots symbols were swept. 150 moved waived → wrapped —
the surface model and its operations, the generic surface events, presentation
feedback, tearing control, the subsurface pair, the xdg-shell remainder, the
activation/dialog/foreign/bell set, icon/tag, foreign-toplevel management,
ext-foreign-toplevel-list, ext-workspace, security-context, `wl_fixes`, and the
lock surface. The rest were re-pointed rather than left in the backlog: 16 to
**M13** (`*_from_resource`, `wlr_compositor_set_renderer`, the
role/synced internals, plus the `wlr_surface_reject_pending` variadic
(`interface-impl-only`)), 4 to **M10** (ext-image-capture-source), 1 to **M12**
(`wlr_surface_get_image_description_v1_data`), 1 to **M11**
(`wlr_surface_get_content_type_v1`), and 23 to non-milestoned `internal`
reasons. Zero `not-yet` rows tagged M9 remain.

## 0.20.35 — M7 pointer/cursor/touch batch

The last of the input stack: a compositor can read its cursor, touch and
switch state as owned snapshots, order its pointer/touch/gesture sends
through session-typed tokens, and hear constraint, gesture, touch and
switch events as id-only handler methods — and keeps paying nothing for
any of it. The wire behavior is byte-identical to 0.20.34. The icedtea
compositor consumes the whole batch (cursor attach/map/image, constraint
gate, touch/gesture/switch plumbing) with both-sides e2e proving the API
before this publish.

### What you get

- **Cursor depth.** `CursorState` (mapped output/region, image/buffer/
  surface attachment, hotspot, warp position — owned fields, null-guarded)
  through `Runtime::{cursor_state, try_cursor}`, `CursorId`/`XcursorManagerId`
  handles, and `load_xcursor_theme`. Images go through the one funnel —
  `wlr_cursor_set_xcursor` via `set_cursor_shape`/`ensure_cursor_image` —
  so the snapshot cannot drift from what wlroots shows. Every device
  attaches to the whole layout at `create_seat`; per-output mapping is
  deliberately not exposed (it would strand multi-output cursors).
- **Pointer protocols.** `PointerFrame` is the only path to
  `send_motion`/`send_button`, consumed by `finish` (the only path to
  `send_frame`); `GesturePhase` carries begin→update→end. Constraints
  settle through `Runtime::constraint_state_for_surface` (reads the
  constraint's settled `current` generation) with
  `pointer_constraint_committed` / `gesture_began` / `gesture_ended` /
  `relative_motion` arriving as id-only events on defaulted handler
  methods. Relative motion broadcasts through the gestures manager, so
  per-client relative-pointer objects are never resolved.
- **Touch + switch + seat core.** `TouchState` (live point list plus grab
  flag — a table was rejected because points die on paths no listener
  sees) and `SwitchState` (type, state, lid-close derived) through
  `Runtime::{touch_state, switch_state}`; `TouchFrame` is the only path to
  `send_down`/`send_motion`/`send_up`, consumed by `send_frame`/
  `send_cancel` (which resolves the point's client, stale-safe).
  `TouchDown`/`TouchUp`/`TouchCancelled`/`SwitchToggled` arrive id-only.
  The seat-core remainder ships as thin wrappers: `set_seat_name`,
  `destroy_seat` (seat *and* cursor, per the crate's own lifecycle), and
  the client/serial queries.
- **No grab vtables, no direct sends.** The crate never takes a wlroots
  seat grab — the implicit press-grab is wlroots-automatic (modeled
  crate-side as `PointerGrab` for drag continuation) — and never issues
  the grab-bypassing `send_*` seats calls: every forward goes through the
  grab-respecting `notify_*` variants behind the tokens above.

### Additive

No trait was added and no supertrait changed. The new hooks live on the
existing `SeatHandler` (and gesture/constraint-adjacent traits) as
defaulted no-ops, so an empty `SeatHandler` impl written against 0.20.34
still compiles and still satisfies `Handlers`. The new `Event` variants
ride the `pub(crate)` enum — internal dispatch, not public surface — and
`PointerFrame`/`TouchFrame`/`GesturePhase` are `pub(crate)` tokens, not
public types. An integration test asserts the additivity as a
compile-time claim.

### Coverage

Forty-seven symbols moved waived → wrapped: the cursor pair
(`wlr_cursor_map_to_output`, `wlr_cursor_map_to_region`), the
pointer-gestures manager set (`wlr_pointer_gestures_v1` + `_create`,
`_send_hold/pinch/swipe_begin/update/end`), the gesture event types, the
xcursor theme trio, the touch set (`wlr_touch`,
`wlr_touch_from_input_device`, the down/motion/up/cancel events, the
touch notify trio plus `get_point` and `has_grab`), the switch set, the
constraint lookup, and the seat-core seven. The remaining fifty-three M7
rows did not move to wrapped — none of them appears in a `sys::` use, and
the gate forbids a wrapped row without one — they were re-pointed from
the M7 blanket note to terminal reasons instead: the grab-bypassing
`send_*` calls and legacy cursor-request signal are `superseded-by` the
`notify_*` / cursor-shape paths this crate wraps; the grab interfaces and
grab start/end calls are `interface-impl-only` (M13 vtable territory);
everything else is `internal` (whole-layout attach, manager-broadcast
relative motion, boot-owned xcursor manager, field-wise struct reads the
audit cannot see). Two wrapped items were renamed to the token that owns
them (`wlr_seat_touch_notify_frame` →
`TouchFrame::send_frame`, `wlr_seat_touch_get_point` →
`TouchFrame::send_cancel`). No dead FFI was added to reach zero-not-yet
on paper.

## 0.20.34 — M6 output rest: swapchain, feedback, protocols

The rest of the output stack: a compositor can manage mode-setting
swapchains, observe output signals, and serve power/tearing clients —
and keeps paying nothing for any of it. The wire behavior is
byte-identical to 0.20.33.

### What you get

- **Swapchain management.** `SwapchainManager` owns the mode-setting
  helper (`new`/`apply`/`Drop` with a backend-liveness flag, so a dead
  backend refuses instead of faulting), and `SwapchainRef` is the
  manager-owned counterpart to `Swapchain` with the same `LockedBuffer`
  acquire. The full repaint loop waits on `prepare` (M13 backend-commit).
- **Output signal delivery.** `commit`, `damage`, `precommit`, `bind`,
  and `request_state` arrive as five `OutputHandler` methods with owned
  payloads snapshotted at emission; damage coalesces by union in a
  registry slot and empty snapshots never wake the compositor.
- **Power + tearing globals.** `create_power_manager` with
  `output_power_mode_requested` delivery (`PowerMode::Off`/`On`,
  unknown modes ignored, not acted on), and
  `create_tearing_control_manager`. Surface-bound feedback
  (`sampled`/`send_presented`/hints) arrived with the surface model in 0.20.36.
- **Request emit + primary formats.** `Output::send_request_state`
  (the emit side of `output_state_requested`, with mismatch/empty
  guards) and `Output::primary_formats` (copied out — `None` means
  unconstrained, not an error).
- **One soundness fix.** `OutputState::copy_from` reinstalls the
  layers clone into the destination; previously the destination kept
  pointing at the source's array (use-after-free on src-drop-first).

## 0.20.33 — M8 remainder: keyboard, inhibit, tablet, virtual, transient

The last of the M8 waived symbols: a compositor can now **read** its
keyboards (live state plus group state, as owned snapshots), gets told
**when** an inhibitor toggles or a tablet tool/pad reports, and can host
client-injected input (virtual keyboards/pointers) plus client-requested
seats (transient) — and keeps paying nothing for any of it. The wire
behavior is byte-identical to 0.20.32.

### What you get

- **Keyboard snapshot pairs + group handles.** Two owned types with
  `pub(crate)` constructors and `pub` fields, so staged data can never be
  mistaken for committed: `KeyboardState` / `PendingKeyboardState`
  (modifiers via `wlr_keyboard_get_modifiers`, `leds`, a null-guarded
  `keymap` copy, `repeat_rate`/`repeat_delay`). wlroots 0.20 does not
  double-buffer `wlr_keyboard`, so the pending half reads the same live
  keyboard today — a distinct type keeps the pending/committed contract
  honest without inventing a wlroots field that does not exist. Read them
  through `Runtime::{keyboard_state, pending_keyboard_state}` (each answers
  `None` when no keyboard is tracked: no device, or every keyboard
  unplugged — the seat's active keyboard wins when a seat exists, otherwise
  the first tracked device) and `Runtime::keyboard_group_state(id)` for one
  `wlr_keyboard_group`'s embedded keyboard. Groups are `KeyboardGroupId`
  handles (`create_keyboard_group` / `destroy_keyboard_group` returning
  `false` on a second call, `try_keyboard_group` with null → `None`, never
  dereferenced), keyed by the group's object address and evicted by explicit
  `destroy_keyboard_group` only, so a stale id misses cleanly.
- **Shortcuts-inhibit + tablet events, all id-only and defaulted.**
  `ShortcutsInhibitorId` (`InhibitorId` alias) with
  `Runtime::create_shortcuts_inhibit_manager`,
  `set_shortcuts_inhibitor_active`, and `shortcuts_inhibited`;
  `TabletToolId` (`ToolId` alias) and `TabletPadId` behind
  `Runtime::create_tablet_manager`. Six notification-only hooks on the
  existing `SeatHandler`, all defaulted no-ops:
  `shortcuts_inhibitor_toggled(id, active)`, `tablet_tool_event(id)`,
  `tablet_pad_event(id)`, `virtual_keyboard_created(id)`,
  `virtual_pointer_created(id)`, `transient_seat_requested(id)`. Per-object
  lifecycle signals emit NULL `data`, so every id is recovered from the
  tracked binding or the listener address (FIX-3) — the tablet tool id is
  keyed by the hardware `wlr_tablet_tool`'s address (the identity every
  tool signal carries), the pad id by its hardware pad (whose signals carry
  no pad pointer, so per-pad listeners carry it instead). A deferred
  delivery may name an id whose device went away in between; like
  `popup_surface_destroyed`, write the arm so an unknown id is harmless.
- **Virtual input + transient seats as opaque handles.**
  `VirtualKeyboardId` / `VirtualPointerId` (`create_virtual_keyboard_manager`
  / `create_virtual_pointer_manager`, plus
  `try_virtual_keyboard_from_resource` with null → `None`), evicted by the
  embedded device-destroy sweep — a virtual keyboard has no public
  per-object destroy signal, so the run's input teardown is the backstop.
  `TransientSeatId` (`create_transient_seat_manager`,
  `ready_transient_seat` answering `TransientSeatAnswer::{Answered,
  NoSeatYet, Unknown}` — a missing seat stays retryable while a dead id
  stays dead — / `destroy_transient_seat` consuming the pending request
  and answering `false` on a second call): answer a
  `transient_seat_requested` announcement with one or the other, or leave
  the client waiting. The id carries a generation alongside the address,
  so a freed-then-reused request address never resolves under a stale id.
- **Blessed lossy strings, carried over.** As in 0.20.32, Wayland requires
  valid UTF-8, so a keymap that is not is spec-violating — and rather than
  failing the snapshot on it, the keymap copy replaces non-UTF-8 bytes per
  `to_string_lossy` at the copy-out boundary. Valid UTF-8 is byte-identical;
  invalid UTF-8 degrades to replacement characters instead of aborting the
  read.
- **Review-blessed lifetime fixes.** Tablet tools are evicted on the
  per-tool destroy signal (keyed by the hardware tool, not the v2 protocol
  object — which exposes no public destroy signal — with the tablet-device
  destroy sweep as the backstop), and transient seats are evicted on the
  per-request resource-destroy signal plus the client/manager destroy sweep,
  so a client that disconnects with a pending request leaves no row behind.

### Additive

No trait was added and no supertrait changed. The six hooks live on the
existing `SeatHandler` as defaulted no-ops, so an empty `SeatHandler` impl
written against 0.20.32 still compiles and still satisfies `Handlers` — adding a
new supertrait to `Handlers` would instead break every downstream consumer that
did not also implement it, which a `0.20.z` patch release may not do (the same
reasoning that dropped a would-be `SessionLockHandler` earlier). The new
`Event` variants ride a `pub(crate)` enum — internal dispatch, not public
surface. `ShortcutsInhibitorId` and `TabletToolId` are the canonical
spellings; `InhibitorId` and `ToolId` are compatibility aliases for the same
types. An integration test asserts the additivity as a compile-time claim.

### Coverage

Twenty-eight symbols moved waived → wrapped: the keyboard group trio
(`wlr_keyboard_group`, `_create`, `_destroy`), the shortcuts-inhibit set
(`wlr_keyboard_shortcuts_inhibit_manager_v1`,
`wlr_keyboard_shortcuts_inhibit_v1_create`,
`wlr_keyboard_shortcuts_inhibitor_v1` + `_activate`/`_deactivate`), the
tablet hardware and event types (`wlr_tablet`,
`wlr_tablet_from_input_device`, `wlr_tablet_pad`, `wlr_tablet_pad_create`,
`wlr_tablet_pad_from_input_device`, `wlr_tablet_tool`,
`wlr_tablet_tool_axis_event`, `wlr_tablet_tool_button_event`,
`wlr_tablet_tool_create`, `wlr_tablet_tool_proximity_event`,
`wlr_tablet_tool_tip_event`), the tablet manager pair
(`wlr_tablet_manager_v2`, `wlr_tablet_v2_create`), the virtual pair
(`wlr_virtual_keyboard_v1_from_resource`, `wlr_virtual_pointer_v1`), and the
transient-seat set (`wlr_transient_seat_manager_v1` + `_create`,
`wlr_transient_seat_v1` + `_deny`/`_ready`). The tablet v2 protocol objects
(`wlr_tablet_v2_tablet_pad`, `wlr_tablet_v2_tablet_tool`) stay waived,
re-pointed from the M8 blanket note to "creation is wrapped, sends land
later" — the same re-reasoning discipline 0.20.29 applied to
`wlr_seat_pointer_send_axis`. No dead FFI was added to reach 100% on paper.

## 0.20.32 — IME/text-input depth (M8)

The relay 0.20.30 stood up and the popups 0.20.31 added get their observable
depth: a compositor can now **read** what both sides said (the double-buffered
IME and text-input states, as owned snapshots), gets told **when** the
interesting moments happen (three notification hooks), and keeps paying nothing
for either — the wire behavior is byte-identical to 0.20.31.

### What you get

- **Snapshot pairs.** Four owned types with `pub(crate)` constructors and `pub`
  fields, so staged data can never be mistaken for committed:
  `PendingImeState` / `CommittedImeState` (the IME side, with `ImePreedit` —
  a `None` preedit means none was offered, distinct from an empty string the
  relay still forwards) and `PendingTextInputState` /
  `CommittedTextInputState` (the editable-field side; the committed half also
  carries the `cursor_rectangle` popup-placement anchor). Read them through
  `Runtime::{pending_ime_state, committed_ime_state, pending_text_input_state,
  committed_text_input_state}` — each answers `None` when nothing is bound or
  the table misses. Plus the two readers the relay needed:
  `Runtime::try_input_popup_surface` (null → `None`, never dereferenced;
  otherwise a reverse lookup over the popup entries) and
  `Runtime::destroy_keyboard_grab` (`true` when a grab registration was taken
  and cleared, `false` when absent).
- **Session-typed relay sends — by convention, not by lock.** The handlers no
  longer call the raw `sys::send_*` sites; everything flows through two
  crate-internal (`pub(crate)`) sessions: `ImeActivation` toward the bound
  input-method (`send_surrounding`, `send_content_type`, `send_change_cause`,
  with `finish` the conventional path to `send_done` and `deactivate` the
  `deactivate` + `done` pair) and `EnteredTextInput` toward one entered
  text-input (`send_preedit`, `send_commit`, `send_delete`, with `finish`
  returning the `CommitSerial`). Honestly stated: dropping a session without
  finishing sends nothing and still compiles — the type guides, it does not
  enforce. What it buys is a single auditable surface: every raw send lives
  inside the token `impl` blocks and every send re-resolves its object through
  the tables, no-op'ing on stale instead of calling into a destroyed object.
  The proof is the relay suite passing unmodified.
- **Three notification hooks, all defaulted no-ops on `SeatHandler`.**
  `popup_repositioned(popup)` — the focused text-input committed, so re-run
  the popup placement math (fresh anchor from
  `focused_text_input_cursor_rectangle`, extent from the new
  `Runtime::input_popup_size`, which answers `Some((w, h))` from the committed
  surface size and `None` for an unknown or destroyed id);
  `input_method_committed` — the bound IME committed, relay already forwarded,
  read what it said via `committed_ime_state`; `input_method_deactivated` —
  `deactivate` + `done` already went out, hide whatever overlay the committed
  state was showing. Notification-only in all three cases: there is nothing
  left for a handler to forward.
- **Blessed lossy strings.** Wayland requires valid UTF-8, so a client that
  sends anything else is spec-violating — and rather than failing the relay on
  it, the snapshots replace non-UTF-8 bytes per `to_string_lossy` at the
  copy-out boundary (and relay text truncates at the first NUL, which is
  exactly what the wire serialisation would send anyway). Valid UTF-8 is
  byte-identical; invalid UTF-8 degrades to replacement characters instead of
  aborting the session.

### Additive

No trait was added and no supertrait changed. The three hooks live on the
existing `SeatHandler` as defaulted no-ops, so an empty `SeatHandler` impl
written against 0.20.31 still compiles and still satisfies `Handlers` — adding a
new supertrait to `Handlers` would instead break every downstream consumer that
did not also implement it, which a `0.20.z` patch release may not do (the same
reasoning that dropped a would-be `SessionLockHandler` earlier). The new
`Event` variants ride a `pub(crate)` enum — internal dispatch, not public
surface — and the token types are `pub(crate)`, so no consumer names them. An
integration test asserts the additivity as a compile-time claim.

### Coverage

The six M8-deferred symbols moved waived → wrapped: the aggregate `_state`
accessors and payload structs (`wlr_input_method_v2_state` →
`PendingImeState`, `wlr_input_method_v2_preedit_string` → `ImePreedit`,
`wlr_input_method_v2_delete_surrounding_text` → `PendingImeState`,
`wlr_text_input_v3_state` → `PendingTextInputState`), the popup downcast
(`wlr_input_popup_surface_v2_try_from_wlr_surface` →
`Runtime::try_input_popup_surface`), and the grab's explicit destroy
(`wlr_input_method_keyboard_grab_v2_destroy` →
`Runtime::destroy_keyboard_grab`). The commit/deactivate notification hooks
added no FFI symbols — Rust-side events and defaulted methods — so the ledgers
did not move for them. No dead FFI was added to reach 100% on paper.

## 0.20.31 — input-method popups + keyboard grab

The second half of the input-method work (A6.2). 0.20.30 stood up the
text-input ↔ input-method relay; this release adds the two pieces an IME needs
to actually compose: the **candidate popup** an IME shows next to the caret,
and the **hardware keyboard grab** it takes to process key events itself (the
CJK compose path).

### What you get

- **Input-method candidate popups.** Two new `SeatHandler` callbacks —
  `new_popup_surface` and `popup_surface_destroyed` — tell a compositor when an
  IME opens or closes a candidate list. `Runtime::add_input_popup_in_band`
  places the popup's surface in the scene and hands back a `NodeId` the
  compositor positions with `set_node_position`; `Runtime::send_input_popup_rectangle`
  tells the popup which text-input rectangle it was anchored against; and
  `Runtime::focused_text_input_cursor_rectangle` reads the caret rectangle to
  anchor it against. The crate destroys the popup's scene node when the popup
  role object is destroyed, and cascades that teardown when the whole
  input-method goes away, so a compositor keeps no scene bookkeeping of its own.
- **The keyboard grab.** When an input method holds a `zwp_input_method_keyboard_grab_v2`,
  physical key and modifier events are forwarded to the grab
  (`wlr_input_method_keyboard_grab_v2_send_key` / `_send_modifiers`) instead of
  the focused surface's `wl_keyboard` — but only *after* the compositor's own
  key dispatch has run, so compositor keybindings still fire during a grab.

### Additive

No trait was added and no supertrait changed. The two popup callbacks live on
the existing `SeatHandler` as defaulted no-ops, so an empty `SeatHandler` impl
written against 0.20.30 still compiles and still satisfies `Handlers` — adding a
new supertrait to `Handlers` would instead break every downstream consumer that
did not also implement it, which a `0.20.z` patch release may not do (the same
reasoning that dropped a would-be `SessionLockHandler` earlier). An
integration test asserts the additivity as a compile-time claim.

### Coverage

The A6.2 hot-path symbols moved `not-yet` → wrapped: the popup rectangle send
(`wlr_input_popup_surface_v2_send_text_input_rectangle`), the grab's
`send_key` / `send_modifiers` / `set_keyboard`, and the scene-node plumbing
behind `add_input_popup_in_band`. The remaining input-method / text-input
symbols the relay design deliberately does **not** use — the
compositor-as-its-own-IME send helpers (`wlr_input_method_v2_preedit_string`,
`_delete_surrounding_text`), the aggregate `_state` accessors on both objects,
the popup surface-downcast helper, and the grab's explicit `_destroy` (the grab
tears down via its client-destroyed listener) — were re-pointed from A6.2 to
**M8** (IME/text-input depth), where they belong. No dead FFI was added to
reach 100% on paper.

## 0.20.30 — input-method / text-input relay

Typing through an input method. Until this release the crate bound neither
`zwp_text_input_v3` nor `zwp_input_method_v2`, so a compositor built on it
advertised no way for an IME (fcitx5, ibus, and the rest) to reach an
application's text field — the two protocols existed in wlroots and nothing
stood the relay between them up. This release does.

### What you get

- `Runtime::create_text_input_manager` and `Runtime::create_input_method_manager`
  — advertise `zwp_text_input_manager_v3` and `zwp_input_method_manager_v2` to
  clients. Call both from your setup; the relay between them is wired
  internally and needs no handler.
- **The full text-input ↔ input-method relay, driven by keyboard focus.** When
  focus moves, entered text-inputs on the newly focused surface receive
  `enter` and the ones leaving receive `leave` (only those actually entered —
  a text-input created on an already-focused window is entered on creation, and
  a `leave` is sent to no text-input that never got an `enter`). A text-input
  `enable` activates the input method and forwards its surrounding text and
  content type; each `commit` re-forwards that state, including the
  `text_change_cause`; `disable` deactivates the method. In the other
  direction, an input-method `commit` relays the preedit string, the commit
  string and any delete-surrounding-text back to the focused application's
  text-input, closed with `done`. A second input method binding while one is
  already active is told `unavailable`, as the protocol requires.

### Additive

No trait changed. The relay is entirely crate-internal — two `Runtime`
constructors and the listeners behind them — so nothing a compositor already
implements against 0.20.29 needs touching, and there is no new handler method to
default. wlroots emits both protocols' per-object `commit`/`destroy` signals
with a **null** `data`, so the listeners recover their object from the tracked
binding rather than the signal, which is why the wiring lives in the crate and
not in a callback surface.

### Coverage

Twenty-one symbols moved `not-yet`/M8 → wrapped: the two managers and their
`_create`, the `wlr_text_input_v3` object and its
`send_{enter,leave,preedit_string,commit_string,delete_surrounding_text,done}`,
`wlr_text_input_v3_features`, the `wlr_input_method_v2` object, and
`wlr_input_method_v2_send_{activate,deactivate,surrounding_text,content_type,text_change_cause,done,unavailable}`
— split across `runtime` (focus routing, the two constructors) and `backend`
(the per-object listeners). The keyboard-grab base type
(`wlr_input_method_keyboard_grab_v2`) is wrapped as a forward-declared field
type — it is the type of `InputMethodEntry`'s always-`None`,
`#[allow(dead_code)]` `keyboard_grab` field, required for the coverage audit —
but its functions (`wlr_input_method_keyboard_grab_v2_send_key` /
`_send_modifiers` / `_destroy` / `_set_keyboard`) stay waived, along with the
input-method popups (`wlr_input_popup_surface_v2*`) and the remaining
preedit/state forwarding pieces, re-pointed from M8 to A6.2.

## 0.20.29 — pointer axis

Scrolling. Until this release nothing in the crate subscribed to a pointer's
`events.axis` or called `wlr_seat_pointer_notify_axis`, so **no client under a
compositor built on this crate had ever received a `wl_pointer.axis` event**.
Wheels, touchpads and trackpoints all reached the compositor and stopped there.

### What you get

- `SeatHandler::pointer_axis(x, y, axis, delta, delta_discrete, source, time_msec)`
  — defaulted, like every other handler method. Override it if you want to
  observe or act on scrolls (a workspace switcher on `Super`+wheel, say).
- `PointerAxis` (`Vertical`/`Horizontal`), `AxisSource`
  (`Wheel`/`Finger`/`Continuous`/`WheelTilt`) and `AxisRelativeDirection`
  (`Identical`/`Inverted`), re-exported from the crate root. `delta` is in
  surface-local pixels; `delta_discrete` is the wire protocol's 1/120-of-a-detent
  wheel count, and is `0` for a continuous source.
- **Forwarding to the focused client, whether or not you implement anything.**
  The scroll goes out unconditionally after the handler returns, followed by the
  `wl_pointer.frame` that closes the group — exactly how buttons already worked,
  and for the same reason: a compositor that wants to swallow a scroll does it by
  not having a client under the pointer, not by filtering.

Both of `on_new_input`'s pointer paths link the listener, so a
`zwlr_virtual_pointer` scrolls too — which is what a test harness injects with.

### It needs no grab bookkeeping, deliberately

Unlike a button, an axis event takes no part in focus. An explicit seat grab (a
popup's, a drag's) has its own `wlr_pointer_grab_interface.axis`, which
`wlr_seat_pointer_notify_axis` routes through inside wlroots; and the implicit
pointer grab 0.20.27 added is established and released by presses and releases
alone, so a scroll mid-chord already lands on the surface that grab pinned. The
axis path therefore records nothing, drops nothing, and re-enters no focus
evaluation. That is a decision, not an omission, and the code says so.

### Additive

`impl SeatHandler for S {}` written against 0.20.28 still compiles unchanged —
`tests/axis.rs` asserts it with an empty impl block, the way `tests/popups.rs`
does for `ToplevelHandler`. The one internal change with any reach is
`Event::PointerAxis`, which carries its delta as `delta_milli: i64` for the same
reason coordinates are `x_milli`: the event enum derives `Eq`, and a single
`f64` field would take that derive away from every variant.

### Coverage

Two symbols moved waived to wrapped: `wlr_seat_pointer_notify_axis` and
`wlr_pointer_axis_event`, both `not-yet`/M7, now `backend` /
`SeatHandler::pointer_axis`. `wlr_seat_pointer_send_axis` stays waived and is
re-reasoned `not-yet`/M7 to `superseded-by`: it is the non-grab-aware form of a
call the crate now makes properly, and no compositor on this crate should use
it.

## 0.20.28 — xdg-popup

Menus, tooltips, dropdowns and popovers. A popup can hang off a toplevel, off a
wlr-layer-shell surface (a panel's menu), or off another popup (a submenu), and
[`Popup::parent`] tells you which.

### Listeners are parent-scoped, and that is not a detail

This crate listens on `wlr_xdg_surface.events.new_popup` (on each toplevel's
`base`, and on each popup's own `base`) and on
`wlr_layer_surface_v1.events.new_popup`. It deliberately does **not** listen on
`wlr_xdg_shell.events.new_popup`.

A layer-shell popup is created by the client as `xdg_surface.get_popup` with
**parent = NULL** and only then reparented by `zwlr_layer_surface_v1.get_popup`,
which the layer-shell protocol requires to happen before the popup's initial
commit. So at shell level a layer popup has no parent at all, and the one case
that most needs classifying is the one case that cannot be classified. The
parent-scoped signals know the answer by construction.

The consequence for you: `ToplevelHandler::new_popup` is the only place the
parent can be classified, `Popup::parent` returns what was recorded there, and
neither this crate nor your compositor should ever read `(*popup).parent` to
tell what a popup hangs off. (`Popup::position` does read it, once the parent is
set, for the geometry of the surface it points at.)

### wlroots owns the grab — do not fight it

When a client sends `xdg_popup.grab`, wlroots builds a `wlr_xdg_popup_grab`,
installs pointer, keyboard **and** touch grabs on the seat, routes all three to
the popup chain, dismisses the chain (`xdg_popup.popup_done`) on a press outside
it, and restores the pre-grab keyboard focus when the grab ends. There is no API
to create, inspect or end one — the export table has no `wlr_xdg_popup_grab_*`
symbol.

So this crate observes rather than drives, and your compositor should too:

- `Popup::grab_requested()` / `Runtime::popup_is_grabbing(id)` — this popup's
  client asked for a grab.
- `Runtime::seat_has_explicit_grab()` — *some* explicit grab (a popup's, a
  drag's) is in force right now. **Return early from your focus synchronisation
  while this is true.** Moving keyboard focus yourself during a popup grab
  fights wlroots' own routing and breaks chain dismissal.
- Do **not** call `wlr_seat_pointer_start_grab` / `_keyboard_start_grab` /
  `_end_grab` for a popup. A second `start_grab` displaces wlroots' own.
- Do **not** add a "focus the popup" call. `wlr_seat_keyboard_notify_enter`
  routes *through* the active keyboard grab, so `Runtime::focus_toplevel_keyboard`
  already does the right thing by construction.

A popup grab says which client gets the pointer, and the implicit pointer grab
0.20.27 added which of its surfaces does while a button is held. That is the one
that was pressed. If a popup got its grab since the press, as a menu does that the
press opened, it is the one under the pointer instead, and the last of them while
there is none. Up to 0.20.44 a popup grab ended the implicit one.

Non-grabbing popups — tooltips, non-modal popovers — get no grab and no focus
restore. Their focus is your compositor's decision, explicitly.

### Placement is two calls, and the box is in an unusual space

There is no `wlr_xdg_popup_set_size` or `_configure`. Placing a popup is
`wlr_xdg_popup_unconstrain_from_box` (which rewrites the scheduled geometry from
the client's positioner rules) followed by a scheduled configure, and
`Runtime::configure_popup(id, &constraint)` is that pair.

**`constraint` is in the ROOT TOPLEVEL PARENT surface's coordinate system** — not
layout space, not output space. wlroots' own header says so. Translating your
output's usable area into that space is your compositor's job; getting it wrong
offsets every popup rather than failing loudly.

`Popup::positioner_rules()` hands you the client's whole positioner, copied out,
and `PositionerRules::{geometry, unconstrain_box}` answer placement questions
without touching a live popup at all — which is what a compositor deciding where
a menu *would* go needs.

**Re-placing is the same call, and it is safe to repeat.** A reactive popup
(`xdg_positioner.set_reactive`, read back as `Popup::is_reactive()`) wants to be
re-unconstrained whenever its parent moves or the usable area changes; call
`Runtime::configure_popup` again with the new box and the client gets a new
`xdg_popup.configure`.

That repeat only works because this crate reseeds the popup's scheduled geometry
from its positioner rules first. Bare `wlr_xdg_popup_unconstrain_from_box` is
**incremental**, not idempotent: it passes `popup->scheduled.geometry` to
`wlr_xdg_positioner_rules_unconstrain_box` as an in/out parameter, and that
function returns immediately when the box it is handed already fits. So a second
call against a different constraint measures the *first* call's flipped or slid
box, finds it fits, and sends a byte-identical configure — a reactive popup that
never moves. wlroots itself resets that field from the rules only at popup
creation and on `xdg_popup.reposition`, which is why a client-driven reposition
worked and compositor-driven re-placement did not. `Popup::unconstrain` does the
same reset (it is a pure function of rules nothing else mutates), so the first
call after creation or a reposition is unchanged and every later one starts from
the rules.

### The scene graph does the stacking and the hit-testing for you

Each popup gets its subtree from `wlr_scene_xdg_surface_create(parent_tree,
popup->base)`, where `parent_tree` is its parent's. So a popup stacks with its
parent automatically, `Runtime::leaf_surface_at` resolves clicks on it, and the
session-lock isolation gate covers it — all without a line of compositor code.

This crate never destroys a popup's scene tree. wlroots frees a tree's children
recursively with the tree, and a popup's tree is a child of its parent's.

### Chains

`Runtime::popups_of(parent)` lists direct children in creation order (which is
the sibling z-order tiebreak); `Runtime::popup_chain(parent)` is the whole
subtree, parents before children. `Runtime::dismiss_popup(id)` destroys a popup
and everything under it **deepest-first**, which is the order xdg-shell requires,
and returns how many it destroyed. `PopupParent::root(&runtime)` walks a nested
chain down to the window or layer surface at the bottom.

That deepest-first dismissal ordering is **verified end-to-end in the compositor
suite**, not in this crate's unit tests: destroying a popup runs real
`wlr_xdg_popup_destroy` FFI, which needs a live `wl_resource` and `wlr_surface`
that no in-crate fixture can fabricate. `compositor/tests/popups.rs`'s
nested-chain dismissal tests
(`a_grabbing_popup_chain_is_dismissed_whole_by_a_click_outside_it`,
`destroying_a_parent_destroys_its_popup_chain_without_a_double_free`) are the
executable proof; `runtime.rs`'s three `#[ignore]`d `dismiss*` tests are the
readable spec they discharge.

All of these are depth-capped and de-duplicated. wlroots cannot produce a cycle,
but every one of them runs on your input path, where an unbounded walk over a
corrupted table is a session freeze.

### Handler methods (`ToplevelHandler`, all defaulted)

`new_popup`, `popup_initial_commit`, `popup_mapped`, `popup_unmapped`,
`popup_reposition`, `popup_destroyed`. All defaulted, so
`impl ToplevelHandler for S {}` written against 0.20.27 still compiles.

If you implement none of them, popups still map: the dispatch layer answers a
popup's initial commit unconditionally, because xdg-shell requires an answer and
a defaulted method has no `Runtime` to send one with. They map where the client's
own positioner asked, unconstrained.

`popup_destroyed`'s id may be one you were never told about — a popup created and
destroyed while another handler was running produces a destroy with no preceding
`new_popup`. `remove` from a map; never index.

[`Popup::parent`]: https://docs.rs/wlr/latest/wlr/struct.Popup.html#method.parent

## 0.20.27 — implicit pointer grab

Fixes a protocol-level bug every consumer inherited: the crate re-evaluated
pointer focus on **every** motion and **every** button, so a press on one
surface followed by a drag off it delivered the release to whatever happened
to be under the cursor. The pressed client never learned the button came back
up and was left with a stuck press — no scrollbar, slider, text selection or
drag handle could work.

wlroots is not the layer that fixes this. `wlr_seat_pointer_notify_enter` and
friends defer only to *explicit* seat grabs (an xdg-popup grab, a
drag-and-drop grab); the **implicit** grab — while any button is held, keep
delivering to the pressed surface and do not change focus — is the
compositor's job, and is what sway spells `seatop_down`. It now lives here,
so every consumer gets it.

- **The grab.** The press that takes the seat's button count from zero
  focuses the surface under the cursor as before, then pins focus to it.
  Every motion until the last button comes up goes to that surface, at
  surface-local coordinates equal to the ones its `enter` established plus
  the cursor's layout-space delta since — so they run past the surface's own
  extent once the cursor leaves it, which is exactly what a client dragging a
  slider needs. No other surface is entered meanwhile.
- **The release.** Delivered to the grabbed surface first; focus is
  re-evaluated only afterwards, which is what gives the surface the cursor
  now sits over its `enter`.
- **Explicit grabs are untouched** (after 0.20.44 those of drags only). While `wlr_seat_pointer_has_grab` is
  true the pre-0.20.27 path runs verbatim, ordering included. A drag needs
  the enter — that is how drag focus moves — and a popup grab needs its own
  filtering.
- **Pointer constraints are untouched.** Constraint activation follows the
  focused surface, and the focused surface is precisely what does not change
  during a grab. Locked/confined enforcement, relative-pointer forwarding and
  drag-icon repositioning all still run on every motion.
- **Limits.** A surface that moves during the press is not tracked;
  coordinates stay relative to where it was when the button went down. sway
  has the same limitation, and the alternative would make an interactive
  move — which moves the window *because* the pointer moved — feed back on
  itself.

No API change: `SeatHandler::pointer_motion` and
`SeatHandler::pointer_button` are still called for every event with the
cursor's real scene position. The grab changes what *clients* see.

## 0.20.26 — cursor-shape focus gating + named-cursor persistence

Fixes what 0.20.25's cursor-shape support forced on every consumer: a
fragile, model-level reconstruction of pointer focus. All additive; the one
behaviour change is that `SeatHandler::request_set_shape` is now delivered
only for the pointer-focused client.

- **Focus gating.** `request_set_shape` compares the request's
  `seat_client` against `wlr_seat.pointer_state.focused_client` and drops
  anything else, which is the check `wlr_cursor_shape_manager_v1`'s own doc
  asks for when it says to handle the event "in the same way as
  `wlr_seat.events.request_set_cursor`". Without it any client bound to the
  global — a surfaceless daemon included — could name the shared cursor. A
  handler may now honour every delivered request unconditionally.
- **A named shape persists.** `ensure_cursor_image` no longer forces
  `left_ptr` from all three pointer callbacks, so a shape set through
  `Runtime::set_cursor_shape` survives the next motion instead of being
  stomped by it — which is what that method's own doc always claimed
  ("whenever the cursor has none"). It also stops latching its
  theme-loaded flag when `wlr_xcursor_manager_load` returns `false`, so a
  themeless system retries instead of ending up with no image at all.
- **The crate resets it on focus change.** A listener on
  `wlr_seat.pointer_state.events.focus_change` clears the named shape and
  restores the default whenever the pointer enters a different surface or
  none — including when the naming client dies, since wlroots clears
  pointer focus while tearing its surfaces down. Consumers no longer
  hit-test their own model geometry to guess "leave".
  `Runtime::cursor_shape(&self) -> Option<CursorShape>` reads the state
  back (`None` = the default `left_ptr`).
- **`set_cursor_shape` short-circuits.** Naming the shape already in force
  is a no-op, and `CursorShape::Default` *clears* the named cursor rather
  than becoming it — so a consumer that never names anything else sees
  exactly the pre-0.20.26 behaviour. `CursorShape::Pointer` is a distinct
  shape (the link/hand cursor), not an alias for `Default`, so it persists;
  its own doc, which called it an explicit spelling of the platform default,
  is corrected to match `cursor-shape-v1`.

No existing item's name or signature changed.

## 0.20.25 — A2 batch-2 request handlers

Three protocols that route a client *request* to a compositor-decided
outcome, rather than passively announcing a global. All additive; new
handler methods defaulted.

- `Runtime::create_cursor_shape_manager(&Display) -> Result<()>` — the
  `wp_cursor_shape_manager_v1` global, letting a client name a cursor by
  shape (`CursorShape`) instead of uploading pixels.
  `Runtime::set_cursor_shape(CursorShape)` applies a shape via
  `wlr_cursor_shape_v1_name`. `SeatHandler::request_set_shape(&mut self,
  device: CursorShapeDevice, serial: u32, shape: CursorShape)` fires on the
  client's `wp_cursor_shape_device_v1.set_shape` request; defaulted to a
  no-op — wlroots does not apply the request itself, so a compositor must
  override this and call `Runtime::set_cursor_shape` to see it on screen.
- `Runtime::create_xdg_activation_manager(&Display) -> Result<()>` — the
  `xdg_activation_v1` global, letting a client request that a surface be
  given focus, with `ActivationToken` carrying the wlroots-validated
  evidence (serial, seat, requesting surface) a focus-steal policy decides
  from. `SeatHandler::request_activate(&mut self, target:
  Option<ToplevelId>, token: ActivationToken)` fires on the client's
  `xdg_activation_v1.activate` request; defaulted to a no-op — wlroots does
  not steal focus itself, so a compositor overrides this to apply its own
  policy.
- `Runtime::create_gamma_control_manager(&Display) -> Result<()>` — the
  `zwlr_gamma_control_manager_v1` global. Unlike the other two, gamma is
  *applied* by wlroots itself: `wlr_scene_set_gamma_control_manager_v1`
  hands the manager to the scene, which handles every output's gamma ramp
  on its own — there is nothing for a compositor to apply.
  `OutputHandler::gamma_control_changed(&mut self, output: OutputId)` is a
  notification only, defaulted to a no-op. `Output::gamma_size(&self) ->
  usize` wraps `wlr_output_get_gamma_size`, returning `0` if the backend has
  no gamma support.

Errors if any `create_*` is called twice. No existing item's name or
signature changed.

## 0.20.24 — A2 batch-1 passive compat protocols

Six small, passive globals a compositor turns on once at startup and never
touches again — no new scene or input surface. All additive.

- `Runtime::create_viewporter(&Display) -> Result<()>` — the `wp_viewporter`
  global, letting clients scale and crop a surface's buffer independently of
  its logical size.
- `Runtime::create_fractional_scale_manager(&Display) -> Result<()>` — the
  `wp_fractional_scale_manager_v1` global, so clients can render at a
  non-integer output scale instead of rounding up and downscaling.
  `Runtime::notify_fractional_scale(...)` is the fallback path: a compositor
  that has not (yet) wired per-surface scale tracking can still push a scale
  to a client directly.
- `Runtime::create_single_pixel_buffer_manager(&Display) -> Result<()>` — the
  `wp_single_pixel_buffer_manager_v1` global, letting a client hand over a
  solid-color 1×1 buffer without allocating shared memory for it.
- `Runtime::create_content_type_manager(&Display) -> Result<()>` — the
  `wp_content_type_manager_v1` global, so a client can hint the kind of
  content a surface carries (video, game, …) for presentation tuning.
- `Runtime::create_presentation(&Display) -> Result<()>` — the
  `wp_presentation` global; in wlroots 0.20, creating this global *is* the
  whole presentation-time integration. `Runtime::set_scene_presentation`
  wraps no `wlr_scene_*` symbol (none exists yet in 0.20) — it only enforces
  create-before-init ordering against the presentation global, and is a
  stable extension point for when wlroots grows a scene-level presentation
  API.
- `Runtime::create_xdg_output_manager(&Display) -> Result<()>` — the
  `zxdg_output_manager_v1` global, exposing each output's logical position
  and size (as distinct from its physical mode) to clients that need it for
  layout, such as a panel or a screen-locker.

Errors if any `create_*` is called twice. No existing item's name or
signature changed.

## 0.20.20

Session locking (`ext-session-lock-v1`) and idle management
(`ext-idle-notify-v1` + `zwp_idle_inhibit`). All additive.

- `Band::Lock` — a new topmost scene band above `Overlay`, appended to the
  `Band` enum. Session-lock surfaces render here so they cover all normal
  content and layer-shell while the session is locked.
- `Runtime::create_session_lock_manager(&Display) -> Result<()>` — the
  `ext_session_lock_manager_v1` global, plus a crate-driven state machine that
  enforces the lock's security in one place: while locked, keyboard and pointer
  focus are refused to normal toplevels/layers and routed only to lock
  surfaces; a second lock requested while one is already live is rejected
  (`finished`); and a locker that *dies without unlocking* leaves the session
  locked (an opaque black fill covers every output) rather than exposing the
  desktop. `Runtime::is_session_locked(&self) -> bool` observes the state.
- `SeatHandler::session_lock_changed(&mut self, locked: bool)` — a new
  defaulted method on the existing `SeatHandler` trait telling the compositor to
  suspend its own focus/layout work while locked. Transparently additive:
  existing `SeatHandler` impls inherit the default, so no code change is
  required.
- `Runtime::create_idle_notifier(&Display) -> Result<()>` — the
  `ext_idle_notifier_v1` global. The seat input path reports activity centrally,
  so wlroots drives clients' idle timers with no per-event wiring.
- `Runtime::create_idle_inhibit_manager(&Display) -> Result<()>` — the
  `zwp_idle_inhibit_manager_v1` global; a live inhibitor sets the notifier
  inhibited so idle pauses (e.g. while a video plays).

Errors if any `create_*` is called twice. No existing item's name or signature
changed.

## 0.20.19

Output capture: the `zwlr_screencopy_manager_v1` global.

- `Runtime::create_screencopy_manager(&Display) -> Result<()>` — creates the
  `zwlr_screencopy_manager_v1` global, letting clients capture an output's
  rendered contents (screenshot tools like grim and wf-recorder, and the
  `xdg-desktop-portal-wlr` screen-share path). wlroots owns the whole capture
  flow — buffer negotiation, the copy, damage, and the `ready`/`failed` result
  — so there is nothing further to wire; this mirrors the other
  `create_*_manager` helpers. Errors if called twice (a second global would be
  advertised). Purely additive; no existing item changed.

## 0.20.18

Drag icons now follow the cursor — a behavior fix — plus an accessor to
observe the drag-icon scene node.

- **Fix (behavior):** a visible drag icon now tracks the pointer/touch as it
  moves. `wlr_scene_drag_icon_create` (contrary to a note this crate carried)
  does **not** self-track the cursor — verified against wlroots 0.20.2's own
  `types/scene/drag_icon.c`, its only reposition listener fires on the icon
  surface's buffer-commit deltas, never on motion. So a drag icon was created
  once at `(0, 0)` and never moved, for **every** consumer, not just in tests.
  `on_pointer_motion`/`on_pointer_motion_absolute` and `inject_touch_motion`
  now reposition the icon's scene node to the cursor's layout position on each
  motion (as tinywl and cage do). This is a knowing observable-behavior change
  within `0.20.x` — the second such exception on record (see the compatibility
  note above and `0.20.11`) — because the prior behavior was simply broken.
  A consumer with no drag in progress is unaffected.
- `Runtime::drag_icon_position() -> Option<(i32, i32)>` — the drag icon's
  current layout position while a drag with a visible icon is active, else
  `None`. Public observability (e.g. for tests asserting the icon renders and
  follows). Backed by a stored scene-tree handle that a destroy listener on the
  drag icon's own `events.destroy` clears, so the read can never touch freed
  memory on either drag-teardown path.
- Additive API surface (the new accessor); the repositioning is the behavior
  fix noted above. No existing item's name or signature changed.

## 0.20.17

Completes headless touch drag-and-drop — the touch-side counterpart to what
`0.20.16` shipped for the pointer. Both additions are test-only
(`#[doc(hidden)]`, no production caller); default behavior is unchanged.

- `Runtime::enable_test_touch` — makes the seat advertise
  `WL_SEAT_CAPABILITY_TOUCH` so a headless client can bind `wl_touch`. The
  crate wires no physical touch device (`on_new_input` has no touch arm), so
  a seat driven only by injection never advertised touch, and wlroots refuses
  to create a touch point for a client that holds no `wl_touch` — no injected
  touch drag could start. The capability is folded into the seat's normal
  capability recompute behind a per-`Runtime` flag, so it survives later
  pointer/keyboard hot-plug. Off by default: with `enable_test_touch`
  uncalled, advertised capabilities are byte-identical to `0.20.16`.
- **`inject_touch_motion` now updates touch-point focus.** It calls
  `wlr_seat_touch_point_focus` before `wlr_seat_touch_notify_motion` so the
  touch point's focus surface follows the point as it moves. A touch point's
  focus (unlike a pointer's) is not recomputed per motion, so without this a
  drag kept delivering to the touch-down surface and the destination never
  received `wl_data_device.enter`.
- Additive within `0.20`; no existing item changed.

## 0.20.16

Drag-and-drop, and the virtual pointer + touch injection that let a headless
test drive one.

- `Runtime::create_virtual_pointer_manager` — the
  `zwp_virtual_pointer_manager_v1` global. Its `new_virtual_pointer` event is
  wired to attach the injected pointer to the seat and cursor exactly as a
  physical one from the backend would be (record it, update capabilities,
  register the motion/button listeners), reusing the input-destroy teardown.
  The pointer analogue of `0.20.15`'s virtual keyboard: it mints the pointer
  button serial a serial-gated `wl_data_device.start_drag` needs.
- **Drag-and-drop wiring.** The seat's `request_start_drag` is now honored:
  the grab serial is validated (`wlr_seat_validate_pointer_grab_serial`, then
  touch) and, on success, the matching `wlr_seat_start_pointer_drag` /
  `wlr_seat_start_touch_drag` begins the drag wlroots then drives end to end
  (offer → enter → motion → drop, and the source→destination transfer). An
  unvalidated serial starts no drag. On `start_drag`, a drag icon is rendered
  as a `wlr_scene_drag_icon` node parented in the overlay band so it draws
  above every window.
- `Runtime::inject_touch_down`/`_motion`/`_up` — **test-only** (`#[doc(hidden)]`,
  no production caller): synthesize a touch point through
  `wlr_seat_touch_notify_*` so a headless test can drive a touch drag, since
  touch has no virtual-input protocol of its own.
- Additive within `0.20`; no existing item changed.

## 0.20.15

Virtual keyboard input, and a latent input-device use-after-free closed.

- `Runtime::create_virtual_keyboard_manager` — the
  `zwp_virtual_keyboard_manager_v1` global. Its `new_virtual_keyboard` event is
  wired to attach the injected keyboard to the seat exactly as a physical one
  from the backend would be, so the seat gains keyboard capability and its
  enter/key events mint input serials. This is what lets on-screen keyboards,
  remote-input bridges, and (notably) a headless test harness drive
  serial-gated requests such as `wl_data_device.set_selection`.
- **Fix (soundness):** `InputDevice`'s `alive` backstop flag (an
  `Rc<Cell<bool>>` that each device `Registration` reads from its own `Drop`)
  was declared before those registrations, so field-drop order freed the cell
  first and the reads were a use-after-free. Harmless by luck on a hot-unplug
  (the freed read happened to be `true`, so the unlink still ran), but a bulk
  drop of the input table at shutdown with a device still attached could read
  `false`, skip the unlink, and trip wlroots' `wlr_input_device_finish`
  list-empty assert — aborting the process. `alive` now drops last.
- Additive within `0.20`; no existing item changed.

## 0.20.14

Selection stack: clipboard + primary-selection + data-control globals.

- `Runtime::create_primary_selection_manager` and
  `Runtime::create_data_control_manager` — the
  `zwp_primary_selection_device_manager_v1` and `zwlr_data_control_manager_v1`
  globals. `wl_data_device_manager` was already created in `init_graphics`.
- The seat's `request_set_selection` / `request_set_primary_selection` events
  are now wired to `wlr_seat_set_selection` / `wlr_seat_set_primary_selection`
  (previously dropped), so a keyboard-focused client can own the clipboard and
  the primary selection. Accepted as wlroots delivers them (a valid client
  grant serial), the standard tinywl/sway behavior. data-control is auto-wired
  to the seat's selection by wlroots; no listener of ours is required.
- Additive; no existing item changed.

## 0.20.13

A latent use-after-free closed and the debug-only `Display` pin widened;
no API change, semver-compatible within `0.20`.

- **Fix (memory safety):** `set_layer_surface_output` (`0.20.12`) plants a
  raw `wlr_output*` into the layer surface's role object. Nothing nulled it
  when that output was destroyed, so `LayerSurface::output_id` could read
  freed memory after an output hotplug removal. `forget_output` — the single
  destroy path, always run from the output `destroy` listener — now nulls the
  planted pointer in every tracked layer surface that referenced the dying
  output; `output_id`'s existing null guard then returns `None`. Reachable
  only by assigning an output, destroying it, then calling `output_id`, but a
  genuine dangling deref where it did occur.
- The debug-only `Display`-pin detector (`0.20.12`) now also fires at
  `Backend::run_all` entry — the listener-linking path `Runtime`'s "Lifetime
  obligation" doc names as an unrecoverable use-after-free, which the initial
  `add_rect`/`add_rect_in_band`/`commit_output` sites did not cover. Still
  compiled out under `--release`; no release behavior change.
- Doc corrections: `create_xdg_shell` and `RuntimeInner::pinned_display` now
  describe the shipped detector accurately (its four covered sites, that a
  trip inside a handler aborts rather than unwinds, and the freed-then-
  reallocated-`Display` address-ABA blind spot). No behavioral change.

## 0.20.12

Scene-band placement and output assignment for layer surfaces; the two gaps
`0.20.11` deferred, both closed additively.

- `Band` and `Runtime::add_rect_in_band` — a solid-colour rect parented into
  a named scene band (`Background`/`Bottom`/`Toplevel`/`Top`/`Overlay`)
  rather than the scene root: it stacks *with* its band instead of sitting
  above everything, and (unlike `add_rect`) does not swallow pointer input
  over its area purely by virtue of being on top. `Band` is a new,
  five-variant enum, not `Layer` reused — `Layer` is the four-variant
  wire vocabulary a layer-shell client speaks, and `Band::Toplevel` (the
  band every toplevel's own tree lives in) has no client-facing
  counterpart. Removed by `Runtime::remove_rect`, exactly like a root rect;
  never purged by a toplevel's death, even for a `Band::Toplevel` rect —
  the toplevel band tree outlives every toplevel ever parented into it.
- `Runtime::set_layer_surface_output` — assigns a layer surface's output,
  discharging the responsibility wlr-layer-shell's own doc for
  `new_surface` states plainly: "the output may be NULL. In this case, it
  is your responsibility to assign an output before returning." Assigns the
  role object's `output` field directly; wlroots exposes no setter function
  for it. `None` on an unknown/stale layer-surface id or output id, the
  layer-surface id resolved first.
- `Runtime` now pins the `wl_display` `init_graphics` was given and
  `debug_assert_eq!`s it, in `add_rect`/`add_rect_in_band`/`commit_output`,
  against whichever `Display` the current `Backend::run_all` call is
  actually driving — a debug-only bug detector (compiled out under
  `--release`) for a `Runtime` clone driven by a `run_all` call for a
  different `Display` than the one it was initialized against. See
  `Runtime`'s own doc, "Lifetime obligation" section.

## 0.20.11

wlr-layer-shell.

- `Runtime::create_layer_shell` — the zwlr_layer_shell_v1 global.
- `Runtime::configure_layer_surface` / `Runtime::set_layer_surface_position`
  / `Runtime::focus_layer_keyboard` — id-keyed mutators for a layer
  surface's size, scene position, and keyboard focus.
- `LayerSurfaceId`, `LayerSurface`, `Layer`, `Anchor` — the borrow-scoped
  handle and its stable id, and the two small value types it exposes.
- `ToplevelHandler::new_layer_surface` / `layer_surface_commit` /
  `layer_surface_mapped` / `layer_surface_unmapped` /
  `layer_surface_destroyed` — additive, defaulted; the same "no `impl`
  written against an earlier 0.20.x has to change" guarantee every prior
  additive release here keeps.

Scene placement uses five fixed scene sub-trees ("bands"), created once at
`init_graphics` time and never reordered: `Background` < `Bottom` <
toplevels < `Top` < `Overlay`. A layer surface is created directly inside
its own band and reparented into a different one if a later commit reports
a different layer; every toplevel lives inside the toplevel band instead of
under the scene root. This makes the stacking order structural — a `Top`
panel stays above every toplevel regardless of creation order or any
`raise_toplevel` call — so there is no `raise_layer_surface` method, and
none is needed. See `Layer`'s own doc for the full design.

One observable delta from banding: a root-level rect/buffer added with
`add_rect`/`add_buffer` and never lowered now sits permanently above every
toplevel and every layer surface, `Overlay` included — because it is a
sibling of the (fixed) bands rather than a sibling of individual toplevels.
Previously a toplevel created after such a rect/buffer would append above
it. `lower_rect_to_bottom`/`lower_buffer_to_bottom` are unaffected either
way and remain the way to get a background.

**Answering `new_layer_surface`/`layer_surface_commit` with
`Runtime::configure_layer_surface` is mandatory, not optional.** Unlike
xdg-shell, nothing in this crate's dispatch layer sends a fallback
configure for a layer surface; a `ToplevelHandler` that ignores every layer
surface it is handed leaves that client permanently unmapped, waiting for a
configure that never comes. See `layer.rs`'s own module doc for the detail.

## 0.20.10

Output layout.

- `Runtime::output_layout_box` — an output's layout-coordinate box, by id.
- `Runtime::set_output_position` — pin an output at an explicit position.

## 0.20.9

xdg-decoration. Supersedes the yanked 0.20.8 — use this one.

- `Runtime::create_xdg_decoration_manager` / `Runtime::set_decoration_mode`
  — the zxdg_decoration_manager_v1 global and per-toplevel mode setting.
- `ToplevelHandler::request_decoration_mode` — additive, defaulted; the
  dispatch layer answers server-side when the handler stays silent.
- `DecorationMode` — `ClientSide` / `ServerSide`, spoken by both halves of
  the negotiation. The client's stated preference arrives as
  `Option<DecorationMode>` (`None` = stated nothing) and the answer takes a
  `DecorationMode`, so honoring the client is passing the value straight
  through. 0.20.8 used a `bool` on each side with *opposite* polarity and is
  yanked for it; see below.
- A decoration's mode is answered at the toplevel's *initial commit*, not
  when the client's request arrives: wlroots cannot be told a mode before
  the surface's first role commit initializes it, so `set_decoration_mode`
  stages the choice and the initial commit flushes it. Last write wins, and
  the staging is invisible to the caller. A toplevel whose client never
  states a preference still gets the handler its say at that commit, with
  `preference: None`; handler silence means server-side.
- A mode chosen from `ToplevelHandler::initial_commit` is now honored. In
  0.20.8 the surface was already initialized at that point, so the answer
  went out immediately and left nothing staged — which the "has this been
  answered?" check misread as "nobody has answered", and the server-side
  default overrode the compositor's choice one step later.
- A decoration created *after* its toplevel's initial commit is now
  answered. That ordering is legal (the protocol only forbids
  `get_toplevel_decoration` once a buffer is attached), and in 0.20.8 such a
  decoration whose client never called `set_mode` was never answered at all,
  so the client waited forever for a configure it never received.
- `Runtime::configure_toplevel` (0.20.7) is now covered by the same
  pre-initialization guard: called before its toplevel's initial commit it
  is a no-op returning `Some(())`, rather than tripping wlroots'
  `surface->initialized` assertion. Nothing is lost — the initial commit
  schedules a configure of its own, carrying any state that was staged.
  Behavior hardening of a documented contract, not a semantic break.

## 0.20.8 — yanked

Never use this version. Its decoration API took a `bool` on both sides of
the negotiation, and the two had opposite polarity: the handler's `true`
meant client-side while the mutator's `true` meant server-side, so the
natural "honor what the client asked for" implementation passed the value
through and silently did the opposite. It compiled without warning. Caught
by review after publication and yanked with no dependents, which is why
0.20.9 is free to replace the surface rather than deprecate around it.
0.20.9 is otherwise the same feature, plus two negotiation fixes.

## 0.20.7

Client-driven state requests.

- `ToplevelHandler::{request_maximize, request_fullscreen, request_move,
  request_resize}` — fully-defaulted, additive. The dispatch layer always
  schedules the protocol-required configure answer for state requests, so
  ignoring a request stays protocol-correct.
- `Edges` — resize-edge flags.
- `Runtime::configure_toplevel` — a bare configure by id.

## 0.20.6

Pixel-buffer scene nodes.

- `BufferId` and the `Runtime::*_buffer` family — scene nodes displaying
  owned RGBA8888 pixels (copied in), at the scene root or inside a
  toplevel's tree; reposition, rescale (`set_buffer_dest_size`), replace
  pixels, lower, remove — all by id, all `Option` on stale ids.
- `add_buffer` errors (`Error::Create`) if `init_graphics` has not run yet,
  symmetric with `add_rect`.

## 0.20.5

Milestone-1 residuals.

- `Runtime::add_rect_in_toplevel` / `Runtime::remove_rect` — rects that live
  inside a toplevel's scene tree and move/raise/die with it; rect removal
  by id for root rects too.
- `Runtime::remove_fd` — fd sources removable by id, live or declared.
- `wl_event_loop_dispatch` is retried on EINTR instead of failing the run.
- `KeyEvent::for_test`, `Toplevel::current_size`, `Toplevel: Debug` — test
  and introspection surface for consumers.
- `Backend::run`'s docs now steer real compositors to `run_all`.

## 0.20.4

Seat, keyboard and pointer input.

- `SeatHandler` gains `key`, `pointer_motion` and `pointer_button`. All
  defaulted, so an empty impl written against 0.20.1 keeps compiling.
- `KeyEvent<'h>` and `Modifiers` — a key's layout-agnostic, unshifted keysym
  and modifier state.
- `Runtime::create_seat`, `focus_toplevel_keyboard`, `clear_keyboard_focus`,
  `toplevel_at` (the scene hit test — the window under a point, and the
  point's position *within that window*, in the same coordinates
  `set_toplevel_position` uses) and `pointer_position`.

`SeatHandler::key` returns `true` to consume a key and keep it from the
focused client. Consumption is best-effort by design: a key that arrives
while another handler is running is forwarded before this can answer, so a
binding must not depend on the client never seeing the key.

`focus_toplevel_keyboard` reports a miss (`None`) for an **unmapped**
toplevel, the same as for an unknown id — there is no unmapped-surface
concept elsewhere in this crate's model, so this is the one place a
by-id caller could otherwise have asked wlroots to focus a surface no
client is rendering to.

**Bug fix, on a frozen surface:** `ToplevelId::dangling_nth_for_test(n)`'s
*value* changes for `n >= 2^32` (previously `u64::MAX - n`, unclamped; now
folded into a fixed 2^32-wide band via `u64::MAX - (n % 2^32)`). `n = 0` and
every `n` this crate's own tests or any reasonable caller would pass
(`n <= 8` is the documented range) are bit-for-bit unaffected — only a caller
already passing `n` in the billions, which no known caller does, would see a
different id than before. Fixed because the unclamped subtraction could wrap
into real-id space for a large enough `n`, contradicting the "no live
toplevel can have this id" guarantee `dangling_nth_for_test`'s own doc makes.

## 0.20.3

Testing utility, no protocol surface.

- `ToplevelId::dangling_nth_for_test(n)`: like `dangling_for_test`, an id no
  live toplevel can ever have, but distinguishable by `n` -- a consumer
  driving handler logic for more than one toplevel without a real client
  needs ids that compare unequal to each other, which a single fixed
  dangling value can't give it. `n = 0` collides with `dangling_for_test`'s
  value on purpose (both sit at the top of the same reserved id band); pass
  `n >= 1` for an id distinct from that one too.

The seat (`SeatHandler`'s methods) is still 0.20.1's empty trait; it did not
land in this release and remains planned for a later 0.20.x.

## 0.20.2

xdg-shell.

- `ToplevelHandler` gains `new_toplevel`, `initial_commit`, `mapped`,
  `unmapped`, `title_changed` and `toplevel_destroyed`. All defaulted, so an
  empty impl written against 0.20.1 keeps compiling.
- `Toplevel<'h>` and `ToplevelId`: borrow-scoped handle, storable id.
- `Runtime::create_xdg_shell`, and the by-id operations —
  `set_toplevel_size`, `set_toplevel_activated`, `set_toplevel_maximized`,
  `set_toplevel_fullscreen`, `set_toplevel_position`, `set_toplevel_visible`,
  `raise_toplevel`, `close_toplevel`.

Toplevels are inserted into the scene graph by the library; the consumer
positions them by id.

Two ordering rules are worth reading before you write against this:
`create_xdg_shell` requires `init_graphics` to have run (it returns
`Error::Operation` rather than leaving you with clients that never map), and
a `ToplevelId` resolves only for the `Backend::run_all` call that announced
it — every by-id operation returns `None` for one held past that point.

## 0.20.1

Event sources and the scene graph.

- `Runtime` — the long-lived handle a compositor keeps: fd sources, the scene
  graph, the output layout, the renderer, and every by-id operation.
- `Interest`, `Readiness`, `SourceId`, `FdHandler` — file-descriptor sources,
  registered by each `run_all` and re-armed by the next one.
- `LoopHandler`, `Until`, `Backend::run_all` — a blocking entry point that
  stops when the consumer says so, and flushes clients every turn.
- `ToplevelHandler` and `SeatHandler` are declared here with no methods, so
  that `Handlers`' supertrait list is fixed from the first release; their
  methods arrive additively in later 0.20.x releases (`ToplevelHandler`'s in
  0.20.2; `SeatHandler`'s are still pending).
- `RectId` and the `Runtime::*_rect` family — solid-colour scene nodes.
- `Output::size`, `Output::schedule_frame`,
  `Output::enable_with_preferred_mode`, `Display::add_socket_auto`,
  `Display::flush_clients`.

`Backend::run` is unchanged and stays forever as the output-only path.
