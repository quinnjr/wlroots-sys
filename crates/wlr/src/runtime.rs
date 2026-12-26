//! The long-lived side of a compositor: everything a run wires up, and every
//! operation that names an object by id.
//!
//! # Why this type exists
//!
//! Handles cannot be stored (see the crate docs), handlers receive only
//! `&mut S`, and a `Dispatcher<S>` exists only for the duration of one
//! [`Backend::run_all`](crate::Backend::run_all) call. Three consequences
//! follow, and this type is the answer to all three:
//!
//! 1. An fd source cannot be registered against the event loop before a run,
//!    because the C callback has no dispatcher to reach. So sources are
//!    *declared* here and **registered by each run**, torn down when it
//!    returns, and re-armed by the next one — the same lifetime the per-output
//!    listeners already have.
//! 2. A mutation that names an object by id (`set_toplevel_size`, and its
//!    siblings from 0.20.2 on) has to be callable from a handler, which can
//!    reach nothing but its own `&mut S`. So `Runtime` is `Clone` and cheap:
//!    a consumer keeps a clone in their state and calls through it.
//! 3. The tables that turn an id back into a live object outlive any one
//!    handler call but must be readable during one, so they are `RefCell`s.
//!    **No borrow may be held across a call into consumer code.** Copy the
//!    pointer out, drop the borrow, then call — `backend.rs`'s `with_output`
//!    is the pattern. A double borrow inside an `extern "C"` frame is an
//!    abort, not a caught panic.
//!
//! `Runtime` is `!Send`/`!Sync` (its `Rc` and `NonNull` fields see to that),
//! which the thread-scoped dispatch guard in `dispatch.rs` depends on.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::rc::Rc;

#[cfg(wlr_has_xwayland)]
use crate::XwaylandSurfaceId;
use crate::buffer::create_pixel_buffer;
use crate::decoration::{DecorationEntry, DecorationMode};
use crate::id::{SourceId, find_id, next_id};
use crate::layer::Layer;
use crate::owned_handle::dangling_usize_test_id;
use crate::renderer_switch::{
    GraphicsBackend, PixelLock, RenderPair, RendererChoice, offer_dmabufs,
};
use crate::scene::output::SceneOutputEntry;
use crate::scene::{
    LegacyId, NodeId, NodeKind, SceneBuffer, SceneBufferOptions, SceneNode, SceneOutput,
    SceneOutputId, SceneOutputStateOptions, SceneRect, SceneSurface, SceneTree, attach_node_id,
    find_node_id, timespec_of,
};
use crate::{
    AllocatorRef, Backend, Box2D, Buffer, BufferId, CursorShape, Display, Edges, Error, FBox,
    Interest, LayerSurfaceId, Output, OutputId, Popup, PopupId, PopupParent, RectId, Region,
    RendererRef, Result, Surface, SurfaceId, Toplevel, ToplevelId, Transform, WmCapabilities, sys,
};
use crate::{ColorEncoding, ColorRange, FilterMode, NamedPrimaries, TransferFunction};

/// Mint one opaque id newtype: the struct, its `Debug`, and its test-only
/// dangling constructor, all with byte-identical behavior to the hand-written
/// blocks this replaces (same derives, same `Debug` strings, same banding).
///
/// Every arm shares one policy, stated once here instead of once per type:
/// no `PartialOrd`/`Ord` (an opaque id's ordering would promise a
/// creation-order semantics nobody asked for, and this API is frozen within
/// the wlroots minor), a redacted `Debug` for address-keyed ids (the wrapped
/// value is a heap address — printing it would hand out an ASLR oracle), and
/// a dangling band parked where live values never sit. The per-type docs —
/// what the id names, what keys its map, when it is evicted — stay at each
/// call site, where a reader looking at one id finds them; only the repeated
/// shape lives here.
///
/// The four arms are the four keyings this file needs, and no more:
/// - `address, nth`: the wrapped value is an object address, `usize::MAX - n`
///   can never be one handed out here (heap addresses never sit at the top
///   of the address space), so no banding is needed. This is deliberately
///   *not* the [`dangling_test_id`](crate::id::dangling_test_id) band: that
///   band serves `u64` counter ids, and these spellings are frozen public API
///   within the 0.20.x line (see `owned_handle.rs`'s own note).
/// - `address, singleton`: the same keying, but the type's tests need only
///   one dangling value (`n = 0` of the shape above).
/// - `wire, nth`: the wrapped value is a small wire integer, not an address,
///   so `Debug` is derived (printing it leaks no layout) and the band is
///   `i32::MAX - n`, which no driver-issued slot reaches.
/// - `address, generational`: the wrapped value is an address *plus* a
///   runtime generation counter, so allocator reuse of a freed address mints
///   a strictly new id and the old one still misses.
macro_rules! opaque_id {
    ($(#[ $struct_meta:meta ])* $name:ident, address, nth, $(#[ $dangling_meta:meta ])*) => {
        $(#[$struct_meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name(pub(crate) usize);

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }

        impl $name {
            $(#[$dangling_meta])*
            #[doc(hidden)]
            pub fn dangling_nth_for_test(n: usize) -> Self {
                Self(dangling_usize_test_id(n))
            }
        }
    };
    ($(#[ $struct_meta:meta ])* $name:ident, address, singleton, $(#[ $dangling_meta:meta ])*) => {
        $(#[$struct_meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name(pub(crate) usize);

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }

        impl $name {
            $(#[$dangling_meta])*
            #[doc(hidden)]
            pub fn dangling() -> Self {
                Self(dangling_usize_test_id(0))
            }
        }
    };
    ($(#[ $struct_meta:meta ])* $name:ident, wire, nth, $(#[ $dangling_meta:meta ])*) => {
        $(#[$struct_meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub struct $name(pub(crate) i32);

        impl $name {
            $(#[$dangling_meta])*
            #[doc(hidden)]
            pub fn dangling_nth_for_test(n: usize) -> Self {
                Self(i32::MAX - n as i32)
            }
        }
    };
    ($(#[ $struct_meta:meta ])* $name:ident, address, generational, $(#[ $dangling_meta:meta ])*) => {
        $(#[$struct_meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name(pub(crate) usize, pub(crate) u64);

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }

        impl $name {
            $(#[$dangling_meta])*
            #[doc(hidden)]
            pub fn dangling_nth_for_test(n: usize) -> Self {
                Self(dangling_usize_test_id(n), u64::MAX - n as u64)
            }
        }
    };
}

/// The Wayland **implicit pointer grab**: the surface that owns pointer
/// input for as long as a button is held, and the reference frame its
/// surface-local coordinates are measured from.
///
/// While this is set, `backend.rs`'s motion paths stop asking the scene
/// graph what the cursor is over and send every motion to `surface`
/// instead. The coordinates come from the same delta model sway's
/// `seatop_down` uses: whatever surface-local point the `enter` established
/// (`ref_sx`, `ref_sy`), displaced by however far the cursor has travelled
/// in layout coordinates since (`ref_lx`, `ref_ly`).
///
/// The model deliberately does **not** track the surface moving underneath
/// the held pointer: a window dragged, resized or reordered mid-press keeps
/// reporting coordinates relative to where it was when the button went
/// down. sway has the same limitation, and the alternative — re-deriving
/// the offset from the surface's live scene position every motion — would
/// make an interactive move (which moves the window *because* the pointer
/// moved) feed back on itself.
///
/// `surface` is a borrowed wlroots pointer, never owned. It is only ever
/// dereferenced after being compared equal to the seat's *current*
/// `focused_surface`, which wlroots itself nulls when the surface is
/// destroyed — so a grab left behind by a destroyed surface fails that
/// comparison and is dropped rather than followed.
#[derive(Clone, Copy)]
pub(crate) struct PointerGrab {
    /// The surface the press landed on and every subsequent event goes to.
    pub(crate) surface: *mut sys::wlr_surface,
    /// The cursor's layout position when the button went down.
    pub(crate) ref_lx: f64,
    /// The cursor's layout position when the button went down.
    pub(crate) ref_ly: f64,
    /// The surface-local coordinates the enter established at that point.
    pub(crate) ref_sx: f64,
    /// The surface-local coordinates the enter established at that point.
    pub(crate) ref_sy: f64,
}

impl PointerGrab {
    /// The surface-local coordinates to report for a cursor now at layout
    /// position `(x, y)`.
    ///
    /// Pure, and the whole of the grab's coordinate model — which is why it
    /// is a function rather than three lines inlined into two nearly
    /// identical motion handlers.
    pub(crate) fn surface_coords(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.ref_sx + (x - self.ref_lx),
            self.ref_sy + (y - self.ref_ly),
        )
    }
}

/// A declared fd source: the descriptor, what it wants, and its id.
///
/// Owns the `OwnedFd` so the descriptor cannot be closed while a run has it
/// registered with the event loop — the one hazard a `RawFd` parameter would
/// have left open, and one no amount of documentation prevents.
pub(crate) struct FdSource {
    pub(crate) fd: OwnedFd,
    pub(crate) interest: Interest,
    pub(crate) id: SourceId,
}

/// One tracked `zwp_text_input_v3` object: an editable field a client has
/// declared. Keyed in [`RuntimeInner::text_inputs`] by its destroy-listener
/// address, so the destroy handler can find and evict its own entry.
///
/// `raw` is a borrowed wlroots pointer, never owned — wlroots frees the
/// `wlr_text_input_v3` with its client resource, and the `destroy` listener
/// (held in `_listeners`) is what removes this entry before that happens.
/// `client` is retained so the relay can match a text-input to the seat and
/// input-method sharing its client. The four listeners (`enable`, `commit`,
/// `disable`, `destroy`) are parked in `_listeners` purely to keep them
/// linked for this entry's lifetime; they are unlinked when it is dropped.
pub(crate) struct TextInputEntry {
    pub(crate) raw: NonNull<sys::wlr_text_input_v3>,
    pub(crate) client: *mut sys::wl_client,
    pub(crate) _listeners: [crate::backend::Registration; 4],
}

/// The client the user last did something in, for as long as it has the seat.
/// Comparing pointers alone would take a new client at the address of an old
/// one for it.
pub(crate) struct InputClient {
    /// Clears `alive`, so it goes first.
    _destroy: crate::backend::Registration,
    client: *mut sys::wl_client,
    alive: Rc<std::cell::Cell<bool>>,
}

/// The single tracked `zwp_input_method_v2` object (decision #3: at most one
/// per seat). Held as [`RuntimeInner::input_method`]'s `Some` while an
/// input-method is bound.
///
/// `raw` is a borrowed wlroots pointer, never owned — freed with its client
/// resource, with the `destroy` listener (in `_listeners`) clearing this slot
/// first. `focused_text_input` is the [`RuntimeInner::text_inputs`] map key of
/// the text-input currently driving activation, or `None` when no enabled
/// text-input is focused (the resting state until a later task wires
/// activation). `keyboard_grab` is the active
/// `wlr_input_method_keyboard_grab_v2`, a borrowed pointer, once the method
/// grabs the keyboard. The listeners vary in number over the relay's tasks,
/// so they live in a `Vec` rather than a fixed array.
pub(crate) struct InputMethodEntry {
    pub(crate) raw: NonNull<sys::wlr_input_method_v2>,
    pub(crate) focused_text_input: Option<usize>,
    /// The active `wlr_input_method_keyboard_grab_v2`, a borrowed pointer set by
    /// `on_input_method_grab_keyboard` and cleared on the grab's own destroy (or
    /// when this entry drops). Read in `on_key`/`on_modifiers` (A11): while it is
    /// `Some`, physical key and modifier events are forwarded to the grab instead
    /// of the seat's keyboard, after the compositor's keybinding dispatch.
    pub(crate) keyboard_grab: Option<NonNull<sys::wlr_input_method_keyboard_grab_v2>>,
    /// Held keys went past this grab, as the input method was not active, and what
    /// is typed after them does too. Until it is active again, or grabs again.
    pub(crate) is_grab_bypassed: bool,
    /// The registration for the active keyboard grab's `destroy` signal, held
    /// only while a grab is bound (`Some` iff `keyboard_grab` is `Some`).
    ///
    /// Its `Drop` unlinks the listener, so it must be taken — and so dropped —
    /// from inside the grab's own destroy emission, which is what
    /// `on_input_method_grab_destroy` does; leaving it to unlink from freed grab
    /// memory would be a use-after-free. The invariant "set iff the grab is
    /// alive" makes dropping it when this whole entry drops (on the IME's own
    /// destroy) sound too: the grab is still alive then, so the listener is
    /// unlinked while its owner stands.
    pub(crate) keyboard_grab_destroy: Option<crate::backend::Registration>,
    /// The keys `keyboard_grab` was sent the press of, and no release yet.
    /// Only those are released for it; the others are the seat's.
    pub(crate) grab_keys: Vec<u32>,
    pub(crate) _listeners: Vec<crate::backend::Registration>,
}

opaque_id! {
    /// A stable handle for one tracked `zwp_input_method_v2` popup surface — the key
    /// under which its `InputPopupEntry` lives in the runtime's `input_method_popups`
    /// table.
    ///
    /// Opaque to consumers, exactly like [`PopupId`](crate::PopupId): the compositor
    /// receives one when a popup is announced and hands it back to the crate to
    /// place or query that popup. The wrapped value is the popup's destroy-listener
    /// address, which is what keys the map (the destroy handler recovers the same
    /// key from the firing listener), but that is an implementation detail the
    /// newtype hides.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`PopupId`](crate::PopupId): an
    /// opaque id's ordering would promise a creation-order semantics nobody asked
    /// for, and this API is frozen within the wlroots minor.
    ///
    /// `Debug` is redacted on purpose: the wrapped value is a heap address (the
    /// popup's destroy-listener address, which keys the map), and every other id
    /// in this crate is a counter that leaks nothing — printing this one would
    /// hand out an ASLR/heap-layout oracle to anyone holding the logs.
    InputPopupSurfaceId, address, nth,
    /// An id that names no popup, for negative tests: `usize::MAX - n` can
    /// never be a listener address handed out here (heap addresses never sit
    /// at the top of the address space). Mirrors
    /// `ToplevelId::dangling_nth_for_test`.
}

/// One tracked `zwp_input_method_v2` popup surface — a candidate-list surface an
/// input-method offers to sit near the text cursor.
///
/// `raw` is a borrowed wlroots pointer, never owned; it is freed with its client
/// resource, with the `_destroy` listener evicting this entry from
/// [`RuntimeInner::input_method_popups`] first. `node` is the scene node the
/// popup is placed under by [`Runtime::add_input_popup_in_band`] — `None`
/// until placed. Kept in a map keyed by the destroy-listener address, the same
/// destroy-keying discipline [`TextInputEntry`] and the pointer-constraint
/// table use, so identity never depends on a signal `data`.
pub(crate) struct InputPopupEntry {
    pub(crate) raw: NonNull<sys::wlr_input_popup_surface_v2>,
    pub(crate) node: Option<NodeId>,
    pub(crate) _destroy: crate::backend::Registration,
}

/// A staged preedit string an input-method offered but has not committed: the
/// text plus the cursor span inside it the client should render as composing.
///
/// Mirrors `wlr_input_method_v2_preedit_string`. Constructed only by the crate
/// from a live input-method (`pub(crate)` constructor); fields `pub` for read.
/// `None` at the [`PendingImeState`]/[`CommittedImeState`] level means the
/// input-method staged no preedit text at all (null `text`) — distinct from an
/// empty string, which the relay still forwards (see `on_input_method_commit`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImePreedit {
    /// The composing text, copied out of wlroots-owned memory.
    pub text: String,
    /// Byte index into `text` where the composing cursor starts.
    pub cursor_begin: i32,
    /// Byte index into `text` where the composing cursor ends.
    pub cursor_end: i32,
}

impl ImePreedit {
    /// Copy the C preedit out, or `None` when its `text` is null (no preedit
    /// staged — the same population check `on_input_method_commit` applies
    /// before forwarding). Non-UTF-8 bytes are replaced per `to_string_lossy`
    /// — spec-violating input only, since Wayland requires valid UTF-8.
    pub(crate) fn from_raw(raw: &sys::wlr_input_method_v2_preedit_string) -> Option<Self> {
        if raw.text.is_null() {
            return None;
        }
        // SAFETY: `text` is null-checked above and wlroots owns the C string
        // for the state's lifetime; it is copied out here, never freed.
        let text = unsafe {
            std::ffi::CStr::from_ptr(raw.text)
                .to_string_lossy()
                .into_owned()
        };
        Some(Self {
            text,
            cursor_begin: raw.cursor_begin,
            cursor_end: raw.cursor_end,
        })
    }
}

/// Copy a wlroots-owned nullable C string into an owned `String`, `None` for
/// null. The null-guarded copy every snapshot field of this shape shares,
/// including the `ext` protocol modules' handle accessors. Non-UTF-8 bytes are
/// replaced per `to_string_lossy` — spec-violating input only, since the Wayland
/// protocol requires strings to be valid UTF-8.
pub(crate) fn copy_nullable_string(text: *const std::ffi::c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: null-checked above; the C string is wlroots-owned and only read
    // up to its terminator, then copied out — never freed here.
    unsafe {
        Some(
            std::ffi::CStr::from_ptr(text)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// Copy an IME's staged delete-surrounding-text lengths out: `(before, after)`.
/// Zero/zero means nothing staged — the same population check the relay
/// applies before forwarding (see `on_input_method_commit`).
fn delete_lengths(delete: &sys::wlr_input_method_v2_delete_surrounding_text) -> (u32, u32) {
    (delete.before_length, delete.after_length)
}

/// The staged (`pending`) half of a `wlr_input_method_v2`'s double-buffered
/// state: what the input-method offered but has not committed.
///
/// Mirrors `wlr_input_method_v2_state` as read from the input-method's
/// `pending` field. Constructed only by the crate from a live input-method
/// (`pub(crate)` constructor, called by [`Runtime::pending_ime_state`]);
/// fields `pub` for read, all owned (`String`/`Option`/lengths) so no raw
/// pointer escapes. A distinct type from [`CommittedImeState`] so staged data
/// can never be mistaken for committed — the re-forward path (M8-2) takes the
/// committed generation, and passing this is a type error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingImeState {
    /// The staged preedit, or `None` when none was offered; see [`ImePreedit`].
    pub preedit: Option<ImePreedit>,
    /// The staged commit text, or `None` when none was offered.
    pub commit_text: Option<String>,
    /// How many bytes before the cursor the staged delete removes.
    pub delete_before: u32,
    /// How many bytes after the cursor the staged delete removes.
    pub delete_after: u32,
}

impl PendingImeState {
    /// Copy the C state out. `state` must point at a live
    /// `wlr_input_method_v2_state` for the read — the callers
    /// ([`Runtime::pending_ime_state`]) establish that.
    pub(crate) fn from_state(state: &sys::wlr_input_method_v2_state) -> Self {
        let (delete_before, delete_after) = delete_lengths(&state.delete);
        Self {
            preedit: ImePreedit::from_raw(&state.preedit),
            commit_text: copy_nullable_string(state.commit_text),
            delete_before,
            delete_after,
        }
    }
}

/// The committed (`current`) half of a `wlr_input_method_v2`'s double-buffered
/// state: the generation the input-method last committed.
///
/// Same shape as [`PendingImeState`], read from the input-method's `current`
/// field instead — the generation the relay forwards (M8-2) and the overlay
/// renders. Constructed only by the crate (`pub(crate)` constructor, called by
/// [`Runtime::committed_ime_state`]); fields `pub` for read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedImeState {
    /// The committed preedit, or `None` when none was committed.
    pub preedit: Option<ImePreedit>,
    /// The committed commit text, or `None` when none was committed.
    pub commit_text: Option<String>,
    /// How many bytes before the cursor the committed delete removes.
    pub delete_before: u32,
    /// How many bytes after the cursor the committed delete removes.
    pub delete_after: u32,
}

impl CommittedImeState {
    /// Copy the C state out. `state` must point at a live
    /// `wlr_input_method_v2_state` for the read — the callers
    /// ([`Runtime::committed_ime_state`]) establish that.
    pub(crate) fn from_state(state: &sys::wlr_input_method_v2_state) -> Self {
        let (delete_before, delete_after) = delete_lengths(&state.delete);
        Self {
            preedit: ImePreedit::from_raw(&state.preedit),
            commit_text: copy_nullable_string(state.commit_text),
            delete_before,
            delete_after,
        }
    }
}

/// The staged (`pending`) half of a `wlr_text_input_v3`'s double-buffered
/// state: the surrounding text, content type and change cause an editable
/// field offered but has not committed.
///
/// Mirrors `wlr_text_input_v3_state` as read from the activation-driving
/// text-input's `pending` field (see [`Runtime::pending_text_input_state`]).
/// Constructed only by the crate (`pub(crate)` constructor); fields `pub` for
/// read, all owned so no raw pointer escapes. A distinct type from
/// [`CommittedTextInputState`] so staged data can never be mistaken for
/// committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTextInputState {
    /// The staged surrounding text, or `None` when the client left it null
    /// (advertising the feature does not promise the pointer — see
    /// `forward_text_input_state_to_ime`).
    pub surrounding_text: Option<String>,
    /// Cursor byte index into `surrounding_text`, when present.
    pub surrounding_cursor: u32,
    /// Anchor byte index into `surrounding_text`, when present.
    pub surrounding_anchor: u32,
    /// The staged content hint, forwarded verbatim — never interpreted.
    pub content_hint: u32,
    /// The staged content purpose, forwarded verbatim — never interpreted.
    pub content_purpose: u32,
    /// Why the client says the text changed; wlroots defaults it to
    /// `INPUT_CHANGE` (0) when the client sends no cause.
    pub text_change_cause: u32,
}

impl PendingTextInputState {
    /// Copy the C state out. `state` must point at a live
    /// `wlr_text_input_v3_state` for the read — the callers
    /// ([`Runtime::pending_text_input_state`]) establish that.
    pub(crate) fn from_state(state: &sys::wlr_text_input_v3_state) -> Self {
        Self {
            surrounding_text: copy_nullable_string(state.surrounding.text),
            surrounding_cursor: state.surrounding.cursor,
            surrounding_anchor: state.surrounding.anchor,
            content_hint: state.content_type.hint,
            content_purpose: state.content_type.purpose,
            text_change_cause: state.text_change_cause,
        }
    }
}

/// The committed (`current`) half of a `wlr_text_input_v3`'s double-buffered
/// state: the generation an editable field last committed, including the
/// cursor rectangle a compositor positions an input-method popup against.
///
/// Same scalar fields as [`PendingTextInputState`], read from the
/// activation-driving text-input's `current` field instead, plus the committed
/// cursor rectangle. Constructed only by the crate (`pub(crate)` constructor,
/// called by [`Runtime::committed_text_input_state`]); fields `pub` for read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedTextInputState {
    /// The committed surrounding text, or `None` when the client left it null.
    pub surrounding_text: Option<String>,
    /// Cursor byte index into `surrounding_text`, when present.
    pub surrounding_cursor: u32,
    /// Anchor byte index into `surrounding_text`, when present.
    pub surrounding_anchor: u32,
    /// The committed content hint, forwarded verbatim — never interpreted.
    pub content_hint: u32,
    /// The committed content purpose, forwarded verbatim — never interpreted.
    pub content_purpose: u32,
    /// Why the client says the text changed.
    pub text_change_cause: u32,
    /// The committed cursor rectangle — the popup-placement anchor.
    pub cursor_rectangle: Box2D,
}

impl CommittedTextInputState {
    /// Copy the C state out. `state` must point at a live
    /// `wlr_text_input_v3_state` for the read — the callers
    /// ([`Runtime::committed_text_input_state`]) establish that.
    pub(crate) fn from_state(state: &sys::wlr_text_input_v3_state) -> Self {
        let rect = state.cursor_rectangle;
        Self {
            surrounding_text: copy_nullable_string(state.surrounding.text),
            surrounding_cursor: state.surrounding.cursor,
            surrounding_anchor: state.surrounding.anchor,
            content_hint: state.content_type.hint,
            content_purpose: state.content_type.purpose,
            text_change_cause: state.text_change_cause,
            cursor_rectangle: Box2D::new(rect.x, rect.y, rect.width, rect.height),
        }
    }
}

/// The live keyboard's committed state: modifiers, LEDs, keymap and repeat
/// info, copied out of a live `wlr_keyboard`.
///
/// Mirrors `wlr_keyboard` fields as read at emission time (like
/// [`CommittedImeState`] mirrors `wlr_input_method_v2_state.current`).
/// Distinct from [`PendingKeyboardState`] so staged data can never be mistaken
/// for committed — the pair exists for the same reason the IME snapshots do.
/// Constructed only by the crate (`pub(crate)` ctor, called by
/// [`Runtime::keyboard_state`]); fields `pub` for read, all owned so no raw
/// pointer escapes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardState {
    /// Modifiers derived from `wlr_keyboard_get_modifiers` at the moment of
    /// the snapshot (Logo/Ctrl/Alt/Shift).
    pub modifiers: crate::seat::Modifiers,
    /// LED mask (`wlr_keyboard.leds`).
    pub leds: u32,
    /// Null-guarded copy of `wlr_keyboard.keymap_string` — `None` when the
    /// keyboard has no keymap yet (null pointer). The C string is copied with
    /// `to_string_lossy` so spec-violating bytes are replaced rather than
    /// rejected.
    pub keymap: Option<String>,
    /// `wlr_keyboard.repeat_info.rate`.
    pub repeat_rate: i32,
    /// `wlr_keyboard.repeat_info.delay`.
    pub repeat_delay: i32,
}

impl KeyboardState {
    /// Copy the C keyboard out. `kb` must point at a live `wlr_keyboard`.
    pub(crate) fn from_raw(kb: &sys::wlr_keyboard) -> Self {
        // SAFETY: `kb` is a live `wlr_keyboard` per the caller; `wlr_keyboard_get_modifiers`
        // only reads inline fields and returns a mask.
        let modifiers_raw = unsafe { sys::wlr_keyboard_get_modifiers(kb as *const _ as *mut _) };
        Self {
            modifiers: crate::seat::Modifiers::from_mask(modifiers_raw),
            leds: kb.leds,
            keymap: copy_nullable_string(kb.keymap_string),
            repeat_rate: kb.repeat_info.rate,
            repeat_delay: kb.repeat_info.delay,
        }
    }
}

/// The staged keyboard state: the same shape as [`KeyboardState`] but read as
/// the `pending` generation would be if wlroots double-buffered keyboards.
/// wlroots 0.20 does not double-buffer `wlr_keyboard` — `current`/`pending` do
/// not exist on that struct — so this is a distinct type for the pending/committed
/// pair contract (see spec §3) that today reads the live keyboard identically
/// to [`KeyboardState`]. A distinct type keeps the API honest for a future
/// wlroots that does double-buffer, without breaking downstream handlers that
/// already pattern-match on the two states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingKeyboardState {
    /// Modifiers at snapshot time.
    pub modifiers: crate::seat::Modifiers,
    /// LED mask at snapshot time.
    pub leds: u32,
    /// Null-guarded keymap copy at snapshot time.
    pub keymap: Option<String>,
    /// Repeat rate at snapshot time.
    pub repeat_rate: i32,
    /// Repeat delay at snapshot time.
    pub repeat_delay: i32,
}

impl PendingKeyboardState {
    /// Copy the C keyboard out as a pending snapshot.
    pub(crate) fn from_raw(kb: &sys::wlr_keyboard) -> Self {
        // SAFETY: as for `KeyboardState::from_raw`.
        let modifiers_raw = unsafe { sys::wlr_keyboard_get_modifiers(kb as *const _ as *mut _) };
        Self {
            modifiers: crate::seat::Modifiers::from_mask(modifiers_raw),
            leds: kb.leds,
            keymap: copy_nullable_string(kb.keymap_string),
            repeat_rate: kb.repeat_info.rate,
            repeat_delay: kb.repeat_info.delay,
        }
    }
}

opaque_id! {
    /// A stable handle for one tracked `wlr_keyboard_group`.
    ///
    /// Opaque to consumers, like [`InputPopupSurfaceId`]: the compositor receives
    /// one when a group is created and hands it back to query it. The wrapped value
    /// is the group's own address, which keys the map — creation names the object
    /// directly (`create_keyboard_group` mints the group itself, no signal `data`
    /// to recover), hiding that detail.
    ///
    /// Eviction is explicit-destroy-only: the entry stands until
    /// [`Runtime::destroy_keyboard_group`] removes it (or the whole runtime
    /// drops). A `wlr_keyboard_group` exposes no public per-object destroy
    /// signal this crate listens on, so unlike the listener-keyed tables there
    /// is no destroy listener that could evict it — and a stale id misses
    /// cleanly for exactly that reason.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`InputPopupSurfaceId`]: an
    /// opaque id's ordering would promise creation-order semantics nobody asked for.
    ///
    /// `Debug` is redacted: the wrapped value is a heap address and every other id
    /// is a counter that leaks nothing — printing this would hand out an ASLR oracle.
    KeyboardGroupId, address, nth,
    /// An id that names no group, for negative tests.
}

/// One tracked `wlr_keyboard_group`.
pub(crate) struct KeyboardGroupEntry {
    pub(crate) raw: NonNull<sys::wlr_keyboard_group>,
}

opaque_id! {
    /// A stable handle for one tracked `wlr_keyboard_shortcuts_inhibitor_v1`.
    ///
    /// Opaque to consumers, like [`KeyboardGroupId`]: the compositor receives one
    /// when an inhibitor is created and hands it back to query it. The wrapped
    /// value is the inhibitor's destroy-listener address, which keys the map
    /// (the destroy handler recovers the same key from the firing listener).
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`KeyboardGroupId`]:
    /// an opaque id's ordering would promise creation-order semantics nobody
    /// asked for.
    ///
    /// `Debug` is redacted: the wrapped value is a heap address and every other
    /// id is a counter that leaks nothing — printing this would hand out an
    /// ASLR oracle.
    ShortcutsInhibitorId, address, nth,
    /// An id that names no inhibitor, for negative tests.
}

/// Compatibility alias for the `InhibitorId` spelling
/// `tests/keyboard.rs`'s alias harness uses: the canonical name is
/// [`ShortcutsInhibitorId`], which new code should prefer. Kept through the
/// 0.20.x line; remove in 0.21.
pub type InhibitorId = ShortcutsInhibitorId;

/// One tracked `wlr_keyboard_shortcuts_inhibitor_v1`.
pub(crate) struct ShortcutsInhibitorEntry {
    pub(crate) raw: NonNull<sys::wlr_keyboard_shortcuts_inhibitor_v1>,
    pub(crate) active: bool,
}

opaque_id! {
    /// A stable handle for one tracked tablet tool.
    ///
    /// Opaque to consumers, like [`ShortcutsInhibitorId`]: the wrapped value is
    /// the hardware `wlr_tablet_tool`'s address — the identity every tablet-tool
    /// signal (`axis`, `proximity`, `tip`, `button`) carries in its event, so a
    /// handler recovers the id from the event itself rather than from a signal
    /// `data` that may be NULL (FIX-3, the same discipline the inhibitor ids
    /// follow).
    ///
    /// Keyed by the hardware tool rather than the `wlr_tablet_v2_tablet_tool`
    /// the crate creates for it: the v2 object exposes no public destroy signal
    /// (only `set_cursor`), so nothing could evict a v2-keyed entry, while the
    /// hardware tool's lifetime ends with its tablet device's — whose destroy
    /// handler sweeps these entries synchronously.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`KeyboardGroupId`]: an
    /// opaque id's ordering would promise creation-order semantics nobody asked
    /// for.
    ///
    /// `Debug` is redacted: the wrapped value is a heap address and every other
    /// id is a counter that leaks nothing — printing this would hand out an
    /// ASLR oracle.
    TabletToolId, address, nth,
    /// An id that names no tool, for negative tests.
}

/// Compatibility alias for the `ToolId` spelling `tests/keyboard.rs`'s
/// alias harness uses: the canonical name is [`TabletToolId`], which new
/// code should prefer. Kept through the 0.20.x line; remove in 0.21.
pub type ToolId = TabletToolId;

opaque_id! {
    /// A stable handle for one tracked tablet pad.
    ///
    /// Opaque to consumers, like [`TabletToolId`]: the wrapped value is the
    /// hardware `wlr_tablet_pad`'s address. Pad signals (`button`, `ring`,
    /// `strip`) carry no pad pointer in their events — unlike the tool signals,
    /// which name their tool — so per-pad listeners recover it from the
    /// listener slot set at link time instead (the same reason the text-input
    /// listeners carry their object there). Evicted
    /// synchronously by the pad device's own destroy handler.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, and redacted `Debug`, for the same
    /// reasons [`TabletToolId`]'s doc gives.
    TabletPadId, address, nth,
    /// An id that names no pad, for negative tests.
}

opaque_id! {
    /// A stable handle for one tracked `wlr_virtual_keyboard_v1`.
    ///
    /// Opaque to consumers, like [`TabletToolId`]: the wrapped value is the
    /// virtual keyboard's own address — the identity the manager's
    /// `new_virtual_keyboard` signal carries in its `data`, so creation
    /// recovery needs no side channel. There is no public per-object destroy
    /// signal on a virtual keyboard (only the embedded keyboard's base input
    /// device emits `destroy`, watched by the run's input teardown), so the
    /// entry is evicted by the device-destroy sweep in
    /// `Runtime::forget_virtual_keyboards_for_keyboard`, the same backstop
    /// discipline the tablet-tool table uses.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, and redacted `Debug`, for the same
    /// reasons [`TabletToolId`]'s doc gives.
    VirtualKeyboardId, address, nth,
    /// An id that names no virtual keyboard, for negative tests.
}

opaque_id! {
    /// A stable handle for one tracked `wlr_virtual_pointer_v1`.
    ///
    /// Opaque to consumers, like [`VirtualKeyboardId`]: the wrapped value is the
    /// virtual pointer's own address — the identity the manager's
    /// `new_virtual_pointer` signal carries inside its event `data` — and the
    /// entry is evicted by the device-destroy sweep in
    /// `Runtime::forget_virtual_pointers_for_pointer`, since a virtual
    /// pointer exposes no public per-object destroy signal of its own.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, and redacted `Debug`, for the same
    /// reasons [`TabletToolId`]'s doc gives.
    VirtualPointerId, address, nth,
    /// An id that names no virtual pointer, for negative tests.
}

opaque_id! {
    /// A stable handle for one tracked `wlr_transient_seat_v1` seat request.
    ///
    /// Opaque to consumers, like [`VirtualKeyboardId`]: the id carries the
    /// transient seat's own address *plus* a runtime generation counter — the
    /// address is the identity the manager's `create_seat` signal carries in
    /// its `data`, so creation recovery needs no side channel, and the
    /// generation is what makes the id safe against allocator reuse: wlroots
    /// may free a request and allocate the next one at the very same address,
    /// and a bare-address id would then still resolve — granting a new client's
    /// seat to whoever holds the old id. The generation is bumped on every
    /// record, so a re-recorded address mints a strictly new id and the old
    /// one misses. The id names the *pending request*, not a lasting object:
    /// answering it — [`Runtime::ready_transient_seat`] or
    /// [`Runtime::destroy_transient_seat`] — consumes the entry, and the id
    /// misses afterwards; so does a request whose client went away or whose
    /// manager died first (both evict — see `TransientSeatEntry`'s own doc).
    /// There is
    /// no public per-object destroy signal on a transient seat to evict
    /// anything by, which is exactly why the resource and manager listeners
    /// exist.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, and redacted `Debug`, for the same
    /// reasons [`TabletToolId`]'s doc gives.
    TransientSeatId, address, generational,
    /// An id that names no transient seat, for negative tests.
}

/// What answering a pending transient-seat request settled as.
///
/// [`Runtime::ready_transient_seat`] used to answer a bare `bool`, which
/// collapsed two very different failures into one `false`: an id that
/// names no pending request (fatal — retrying it can never succeed) and a
/// request that is still pending but has no seat to offer yet (retryable —
/// the entry is kept). Callers that treated the collapse as "missing, drop
/// it" silently dropped retryable requests; callers that treated it as
/// "not yet, retry" retried dead ids forever. The three variants keep the
/// two apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientSeatAnswer {
    /// The request was answered, and its entry was consumed — the id misses
    /// from then on. With this runtime's seat, or with a refusal if the client
    /// is not let see that.
    Answered,
    /// The request is still pending but this runtime has no seat to offer
    /// yet. Nothing was consumed: keep the id and retry after creating the
    /// seat.
    NoSeatYet,
    /// The id names no pending request — never announced, or already
    /// answered — and nothing changed. Retrying the same id will never
    /// succeed: drop it.
    Unknown,
}

/// One keyboard the backend announced.
pub(crate) struct KeyboardEntry {
    pub(crate) raw: NonNull<sys::wlr_keyboard>,
    /// Whether the run that would hear of its destruction is still there, and
    /// `raw` is so known to be live.
    pub(crate) watched: bool,
}

/// One tracked `wlr_virtual_keyboard_v1`: the embedded `wlr_keyboard` its
/// device-destroy sweep matches on.
///
/// Keyed in the map by the virtual keyboard's own address (the
/// [`VirtualKeyboardId`] wraps that key directly, so lookup is a membership
/// check, not a search). The keyboard is the entry's payload rather than
/// the key because the sweep in `backend.rs`'s `on_input_destroy` arrives
/// holding the dying *device*, from which only the keyboard (stored in the
/// run's input entry) is reachable — never the virtual keyboard itself.
pub(crate) struct VirtualKeyboardEntry {
    pub(crate) keyboard: NonNull<sys::wlr_keyboard>,
    pub(crate) source: crate::virtual_input::VirtualSource,
}

/// One tracked `wlr_virtual_pointer_v1`: the embedded `wlr_pointer` its
/// device-destroy sweep matches on. Same keying and sweep discipline as
/// [`VirtualKeyboardEntry`].
pub(crate) struct VirtualPointerEntry {
    pub(crate) pointer: NonNull<sys::wlr_pointer>,
    pub(crate) source: crate::virtual_input::VirtualSource,
    pub(crate) buttons: RefCell<crate::virtual_input::VirtualButtons>,
}

/// One tracked `wlr_transient_seat_v1` seat request.
///
/// Keyed in the map by the transient seat's own address paired with the
/// generation [`TransientSeatId`] carries: the address is what the
/// manager's `create_seat` signal and the resource-destroy listener both
/// name the request by, and the generation is what keeps a freed-then-
/// reused address from resolving under an id minted for its predecessor.
/// `raw` is a borrowed
/// wlroots pointer, never owned — the entry is evicted by whichever comes
/// first: the compositor's answer ([`Runtime::ready_transient_seat`] or
/// [`Runtime::destroy_transient_seat`]), the client's resource dying
/// (`backend.rs`'s resource-destroy listener, held here so that it is there
/// for as long as the entry, which evicts by address and so takes whatever
/// generation stands), or
/// the manager itself going away (`backend.rs`'s manager-destroy listener
/// clears the whole table). No entry outlives its object, but one may outlive
/// the run that recorded it, and be answered then.
pub(crate) struct TransientSeatEntry {
    pub(crate) raw: NonNull<sys::wlr_transient_seat_v1>,
    /// Evicts the entry when the request goes. `None` only for a unit test's
    /// request, which has no client.
    _watch: Option<crate::backend::Registration>,
}

opaque_id! {
    /// A stable handle for this runtime's `wlr_cursor`.
    ///
    /// Opaque to consumers, like [`KeyboardGroupId`]: the wrapped value is the
    /// cursor's own address — the identity [`Runtime::create_seat`] minted it
    /// under, so creation names the object directly and lookup is a membership
    /// check, not a search. There is exactly one cursor per runtime (created
    /// alongside the seat), so the id is how a compositor names *that* cursor to
    /// [`Runtime::try_cursor`]; [`Runtime::cursor_state`] answers the same
    /// snapshot without one.
    ///
    /// Evicted by `backend.rs`'s `on_seat_destroy` — the cursor is created with
    /// the seat and dies with it, and a `wlr_cursor` exposes no public
    /// per-object destroy signal of its own to listen on.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`KeyboardGroupId`]: an
    /// opaque id's ordering would promise creation-order semantics nobody asked
    /// for.
    ///
    /// `Debug` is redacted: the wrapped value is a heap address and every other
    /// id is a counter that leaks nothing — printing this would hand out an
    /// ASLR oracle.
    CursorId, address, singleton,
    /// An id that names no cursor, for negative tests: `usize::MAX` can
    /// never be a cursor address handed out here (heap addresses never sit
    /// at the top of the address space). Mirrors
    /// `InputPopupSurfaceId::dangling_nth_for_test`.
}

/// This runtime's tracked `wlr_cursor`: a borrowed wlroots pointer, never
/// owned — created by [`Runtime::create_seat`], freed with the display, with
/// `backend.rs`'s `on_seat_destroy` evicting this entry first.
///
/// Keyed in the map by the cursor's own address (which [`CursorId`] wraps
/// directly), the same creation-names-the-object discipline
/// [`KeyboardGroupEntry`] follows.
#[derive(Clone, Copy)]
pub(crate) struct CursorEntry {
    pub(crate) raw: NonNull<sys::wlr_cursor>,
}

/// What image the cursor is showing.
///
/// The buffer/surface variants arrive with the consumer wiring that sets
/// them (a follow-up task); until then only `Hidden` and `Xcursor` are
/// produced — `Hidden` before [`Runtime::create_seat`] and before the first
/// image is applied, `Xcursor` once `ensure_cursor_image` has applied the
/// theme image. The variants exist now so the snapshot's data model already
/// covers the whole attachment surface the spec names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorImage {
    /// No image: the cursor is hidden.
    Hidden,
    /// An xcursor theme image (the default `left_ptr` or a shape named
    /// through [`Runtime::set_cursor_shape`]).
    Xcursor,
    /// A buffer set through `wlr_cursor_set_buffer`.
    Buffer,
    /// A client surface set through `wlr_cursor_set_surface`.
    Surface,
}

/// The cursor's aggregate state: mapping, attachment and position, copied
/// out of the live cursor and this crate's own tracking.
///
/// `wlr_cursor_state` itself is opaque in wlroots 0.20 (a forward-declared
/// struct whose fields are `WLR_PRIVATE`), so this reads the cursor's public
/// fields (`x`, `y`) plus what this crate's own map/image wrappers recorded
/// — the same owned-fields, null-guarded snapshot discipline
/// [`KeyboardState`] follows. Constructed only by the crate from a live
/// cursor (`pub(crate)` constructor, called by [`Runtime::cursor_state`] and
/// [`Runtime::try_cursor`]); fields `pub` for read, all owned/`Copy` so no
/// raw pointer escapes.
///
/// `mapped_output` is the id named at map time; like every id here it may
/// not resolve after the run that mapped it ended (the output table is
/// per-run, while the mapping itself persists in wlroots). It is cleared
/// when the mapped output is destroyed, so it never names a dead output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorState {
    /// The cursor's position in layout coordinates, live-read from the
    /// cursor (`x`, `y`) — the same value [`Runtime::pointer_position`]
    /// reports.
    pub position: (f64, f64),
    /// The output the cursor is mapped to, or `None` for the whole layout.
    pub mapped_output: Option<OutputId>,
    /// The layout region the cursor is mapped to, or `None` for
    /// unconstrained.
    pub mapped_region: Option<Box2D>,
    /// What image the cursor is showing; see [`CursorImage`].
    pub image: CursorImage,
    /// The attachment hotspot in logical pixels: meaningful for the
    /// buffer/surface attachments, `(0, 0)` for `Hidden`/`Xcursor` (whose
    /// hotspot lives inside the theme image).
    pub hotspot: (i32, i32),
}

impl CursorState {
    /// Copy the live cursor out. `cursor` must point at a live `wlr_cursor`
    /// for the read — the callers ([`Runtime::cursor_state`],
    /// [`Runtime::try_cursor`]) resolve it from the tracked table, whose
    /// entry is evicted before wlroots frees the cursor. The mapping and
    /// image are this crate's own recorded tracking, passed in by the
    /// caller; the position is the only field read through the pointer.
    pub(crate) fn from_raw(
        cursor: &sys::wlr_cursor,
        mapped_output: Option<OutputId>,
        mapped_region: Option<Box2D>,
        image: CursorImage,
        hotspot: (i32, i32),
    ) -> Self {
        Self {
            position: (cursor.x, cursor.y),
            mapped_output,
            mapped_region,
            image,
            hotspot,
        }
    }
}

opaque_id! {
    /// A stable handle for an xcursor theme this runtime loaded.
    ///
    /// Opaque to consumers, like [`CursorId`]: the wrapped value is the theme's
    /// own address — the identity `wlr_xcursor_theme_load` returned, so creation
    /// names the object directly (the [`VirtualKeyboardId`] discipline) and
    /// lookup is a membership check. It names a theme held in this runtime's
    /// xcursor management (loaded by [`Runtime::load_xcursor_theme`], released
    /// by [`Runtime::destroy_xcursor_theme`]) — not the `wlr_xcursor_manager`
    /// [`Runtime::create_seat`] owns, which is singleton state and needs no id.
    ///
    /// Eviction is explicit-destroy-only: a `wlr_xcursor_theme` exposes no
    /// public per-object destroy signal to listen on, so unlike the
    /// listener-keyed tables there is no destroy listener that could evict it —
    /// and a stale id misses cleanly for exactly that reason (the same shape as
    /// [`KeyboardGroupId`]).
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`CursorId`]: an opaque id's
    /// ordering would promise creation-order semantics nobody asked for.
    ///
    /// `Debug` is redacted: the wrapped value is a heap address — printing it
    /// would hand out an ASLR oracle.
    XcursorManagerId, address, singleton,
    /// An id that names no theme, for negative tests: `usize::MAX` can
    /// never be a theme address handed out here. Mirrors
    /// [`CursorId::dangling`].
}

/// One theme loaded through [`Runtime::load_xcursor_theme`].
///
/// `raw` is owned by this runtime — `wlr_xcursor_theme_load` allocates, and
/// [`Runtime::destroy_xcursor_theme`] frees with `wlr_xcursor_theme_destroy`
/// — which is the opposite of every other entry in this file (borrowed
/// wlroots pointers evicted by destroy listeners). Owned because no signal
/// announces a theme's death: nothing else could release it.
pub(crate) struct XcursorThemeEntry {
    pub(crate) raw: NonNull<sys::wlr_xcursor_theme>,
}

opaque_id! {
    /// A stable handle for one tracked `wlr_pointer_constraint_v1`.
    ///
    /// Opaque to consumers, like [`CursorId`]: the wrapped value is the
    /// constraint's own address — the identity `backend.rs`'s
    /// `on_new_pointer_constraint` recovers from the firing listener's matched
    /// entry (FIX-3), so creation names the object and no signal `data` is
    /// trusted. Notification-only: the handler learns *which* constraint
    /// committed through
    /// [`SeatHandler::pointer_constraint_committed`](crate::SeatHandler::pointer_constraint_committed),
    /// and a deferred delivery may name a constraint destroyed in between — the
    /// id then only tells the handler which one it was, exactly as
    /// [`InputPopupSurfaceId`] behaves after its entry is evicted. There is no
    /// resolver: the constraint table lives on the per-run `Session`, not on
    /// this runtime, so nothing outlives the run to resolve against.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`CursorId`]: an opaque id's
    /// ordering would promise creation-order semantics nobody asked for.
    ///
    /// `Debug` is redacted: the wrapped value is a heap address — printing it
    /// would hand out an ASLR oracle.
    ConstraintId, address, nth,
    /// An id that names no constraint, for negative tests: `usize::MAX - n`
    /// can never be a constraint address handed out here (heap addresses
    /// never sit at the top of the address space). Mirrors
    /// [`CursorId::dangling`].
}

opaque_id! {
    /// A stable handle for a pointer gesture in flight — a swipe, pinch or hold
    /// a hardware pointer announced.
    ///
    /// Opaque to consumers, like [`ConstraintId`]: the wrapped value is the
    /// announcing `wlr_pointer`'s own address — the identity every pointer-gesture
    /// signal (`swipe_begin`, `pinch_update`, `hold_end`, …) carries in its event,
    /// so a handler recovers the id from the event itself rather than from a
    /// signal `data` that may be NULL (FIX-3, the same discipline the tablet-tool
    /// ids follow). Notification-only: the handler learns that a gesture began or
    /// ended through [`SeatHandler::gesture_began`](crate::SeatHandler::gesture_began) /
    /// [`SeatHandler::gesture_ended`](crate::SeatHandler::gesture_ended), while the
    /// full-fidelity forward to gesture clients (kind, deltas, scale, rotation)
    /// goes through the `GesturePhase` token's `send_*`, driven separately.
    ///
    /// Deliberately no `PartialOrd`/`Ord`, and redacted `Debug`, for the same
    /// reasons [`ConstraintId`]'s doc gives.
    GestureId, address, nth,
    /// An id that names no gesture, for negative tests: `usize::MAX - n` can
    /// never be a pointer address handed out here. Mirrors
    /// [`ConstraintId::dangling_nth_for_test`].
}

/// One tracked hardware tablet tool: the tablet device that announced it,
/// and whether its client-facing `wlr_tablet_v2_tablet_tool` was created.
///
/// Keyed in the map by the hardware tool's own address (the [`TabletToolId`]
/// wraps that key directly, so lookup is a membership check, not a search).
/// The `wlr_tablet_v2_tablet_tool` the crate creates for clients is
/// deliberately *not* stored: wlroots owns it and frees it with the hardware
/// tool, and no public destroy signal could evict a v2-keyed entry — while
/// this entry is evicted synchronously by the tablet device's destroy
/// handler (hardware tools live and die with their device) via
/// [`Runtime::forget_tablet_tools_for_tablet`].
///
/// `v2_created` remembers whether the v2 object exists, so a later
/// [`Runtime::ensure_tablet_tool`] — after the manager or the seat finally
/// exists — re-attempts the creation an earlier call had to skip instead
/// of early-returning on the tracked id forever.
pub(crate) struct TabletToolEntry {
    pub(crate) tablet: NonNull<sys::wlr_tablet>,
    pub(crate) v2_created: bool,
}

/// One tracked hardware tablet pad: whether its client-facing
/// `wlr_tablet_v2_tablet_pad` was created.
///
/// The pad *is* its device, so the device-destroy handler recovers the key
/// from the device pointer itself — the map key stays the pad's address
/// (which [`TabletPadId`] wraps directly), and this payload exists only so
/// a later [`Runtime::ensure_tablet_pad`] can re-attempt a creation an
/// earlier call had to skip, the same retry [`TabletToolEntry`]'s
/// `v2_created` gives tools.
pub(crate) struct TabletPadEntry {
    pub(crate) v2_created: bool,
}

/// Copy relay text into a C string for a token send, truncating at the first
/// NUL. The wire serialisation reads C strings to their terminator, so a
/// truncating copy sends exactly what passing the untruncated pointer would.
/// Non-UTF-8 input arrives already replaced per `to_string_lossy` at the
/// snapshot layer — spec-violating input only, since Wayland requires strings
/// to be valid UTF-8; valid UTF-8 is byte-identical.
fn relay_cstring(text: &str) -> std::ffi::CString {
    let truncated = text.split('\0').next().unwrap_or("");
    // `truncated` contains no NUL by construction, so this cannot fail; the
    // `expect` names the invariant rather than handling an error.
    std::ffi::CString::new(truncated).expect("NUL-truncated relay text contains no NUL")
}

/// A live input-method relay session toward the bound input-method.
///
/// `ImeActivation` is the session-typed proof that the single tracked
/// input-method is still bound: every send resolves the
/// [`RuntimeInner::input_method`] slot and no-ops when it is gone (stale —
/// the IME was destroyed), preserving each call site's guard. It carries no
/// key — decision #3 tracks at most one input-method, so the slot itself is
/// the identity — and no borrow: each method copies the raw pointer out,
/// drops the borrow, then emits, so no table borrow is ever held across FFI.
/// `Clone`, not `Copy`: the handle holds a `Runtime` (an `Rc`), which cannot
/// be `Copy`, and a clone is the same cheap handle.
///
/// `finish`/`deactivate` pairing is by convention at the call sites
/// (`on_text_input_enable`, `on_text_input_commit`, `on_text_input_disable`,
/// `on_text_input_destroy`, `relay_keyboard_focus`): dropping a session
/// without finishing sends nothing and still compiles — the type guides, it
/// does not enforce. The relay handlers never touch the raw IME sends.
#[derive(Clone)]
pub(crate) struct ImeActivation {
    runtime: Runtime,
}

impl std::fmt::Debug for ImeActivation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redacted like `InputPopupSurfaceId`: the runtime holds heap
        // addresses, and an id-shaped debug line promises nothing here.
        f.write_str("ImeActivation(..)")
    }
}

impl ImeActivation {
    /// The live activation session, or `None` when no input-method is bound
    /// (stale — every caller no-ops, preserving the relay guards).
    #[must_use]
    pub(crate) fn of(runtime: &Runtime) -> Option<Self> {
        if runtime.inner.input_method.borrow().is_none() {
            return None;
        }
        Some(Self {
            runtime: runtime.clone(),
        })
    }

    /// Announce the input-method's activation for the focused text-input.
    pub(crate) fn send_activate(&self) {
        let Some(raw) = self.runtime.input_method_raw() else {
            return;
        };
        // SAFETY: `raw` names a live input-method per `input_method_raw`; the
        // table borrow ended inside that call, so no borrow crosses this emit.
        unsafe { sys::wlr_input_method_v2_send_activate(raw.as_ptr()) };
    }

    /// Forward surrounding text, exactly as offered (`None` — the client
    /// advertised the feature but left `text` null — sends as empty, matching
    /// the old forward helper's valid empty C string).
    pub(crate) fn send_surrounding(&self, text: &str, cursor: u32, anchor: u32) {
        let Some(raw) = self.runtime.input_method_raw() else {
            return;
        };
        let text = relay_cstring(text);
        // SAFETY: as for `send_activate`. `text` is a live local for the
        // call, which is all the send reads before copying it into the wire
        // message.
        unsafe {
            sys::wlr_input_method_v2_send_surrounding_text(
                raw.as_ptr(),
                text.as_ptr(),
                cursor,
                anchor,
            )
        };
    }

    /// Forward the content hint and purpose verbatim — the compositor never
    /// interprets them.
    pub(crate) fn send_content_type(&self, hint: u32, purpose: u32) {
        let Some(raw) = self.runtime.input_method_raw() else {
            return;
        };
        // SAFETY: as for `send_activate`.
        unsafe { sys::wlr_input_method_v2_send_content_type(raw.as_ptr(), hint, purpose) };
    }

    /// Forward why the client says the text changed, verbatim.
    pub(crate) fn send_change_cause(&self, cause: u32) {
        let Some(raw) = self.runtime.input_method_raw() else {
            return;
        };
        // SAFETY: as for `send_activate`.
        unsafe { sys::wlr_input_method_v2_send_text_change_cause(raw.as_ptr(), cause) };
    }

    /// Forward an app-side text-input generation to the bound input-method,
    /// honouring the client's advertised feature set: `surrounding_text` only
    /// when the text-input negotiated
    /// `WLR_TEXT_INPUT_V3_FEATURE_SURROUNDING_TEXT`, and `content_type` only
    /// when it negotiated `WLR_TEXT_INPUT_V3_FEATURE_CONTENT_TYPE`. The
    /// feature bits stay on the live text-input — the snapshots deliberately
    /// do not carry them — so callers read `features` off `current` and pass
    /// the snapshot for the payload. Does **not** send `done`; the caller
    /// pairs this with [`finish`](ImeActivation::finish), exactly as the old
    /// `forward_text_input_state_to_ime` paired with `send_done`.
    pub(crate) fn send_text_input_state(&self, state: &CommittedTextInputState, features: u32) {
        if features & sys::wlr_text_input_v3_features::WLR_TEXT_INPUT_V3_FEATURE_SURROUNDING_TEXT.0
            != 0
        {
            self.send_surrounding(
                state.surrounding_text.as_deref().unwrap_or(""),
                state.surrounding_cursor,
                state.surrounding_anchor,
            );
        }
        if features & sys::wlr_text_input_v3_features::WLR_TEXT_INPUT_V3_FEATURE_CONTENT_TYPE.0 != 0
        {
            self.send_content_type(state.content_hint, state.content_purpose);
        }
    }

    /// Deactivate the IME (`deactivate` + `done`) and consume the session:
    /// the conventional path to `send_deactivate`, used by `disable`, the
    /// text-input-destroy path, and the focus-leave path. The slot cannot
    /// empty between the two sends — nothing re-enters on this thread — so
    /// the `done` half still goes out when the `deactivate` half did.
    pub(crate) fn deactivate(self) {
        let Some(raw) = self.runtime.input_method_raw() else {
            return;
        };
        // SAFETY: as for `send_activate`; both sends read only the live object.
        unsafe { sys::wlr_input_method_v2_send_deactivate(raw.as_ptr()) };
        self.finish();
    }

    /// Complete the activation (`done`) and consume the session: the
    /// conventional path to `send_done` on this side — every enable/commit-site
    /// `done` flows through here (or through `deactivate`).
    pub(crate) fn finish(self) {
        let Some(raw) = self.runtime.input_method_raw() else {
            return;
        };
        // SAFETY: as for `send_activate`.
        unsafe { sys::wlr_input_method_v2_send_done(raw.as_ptr()) };
    }

    /// Refuse a second input-method: send `unavailable` to the newcomer,
    /// which is never tracked. An associated function, not a session method —
    /// the refused object has no session. Lives on this impl so the raw-send
    /// audit (sends only inside token impls) stays clean.
    ///
    /// # Safety
    ///
    /// `im` must point at a live `wlr_input_method_v2` for the call.
    pub(crate) unsafe fn refuse(im: *mut sys::wlr_input_method_v2) {
        // SAFETY: live per the caller's contract; the send only reads the
        // object before copying the reply into the wire message.
        unsafe { sys::wlr_input_method_v2_send_unavailable(im) };
    }
}

/// A live relay session toward one entered text-input (an editable field).
///
/// `EnteredTextInput` is the session-typed proof that the text-input under
/// `ti` — its [`RuntimeInner::text_inputs`] map key — is still tracked:
/// every send resolves the entry and no-ops when it is gone (stale — the
/// text-input was destroyed), preserving each call site's guard. Same
/// no-borrow-across-FFI discipline as [`ImeActivation`].
///
/// `finish` pairing is by convention at the call sites
/// (`on_input_method_commit`, `relay_keyboard_focus`, `on_new_text_input`):
/// dropping a session without finishing sends nothing and still compiles —
/// the type guides, it does not enforce. The relay handlers never touch the
/// raw text-input sends.
#[derive(Clone)]
pub(crate) struct EnteredTextInput {
    runtime: Runtime,
    /// Key into [`RuntimeInner::text_inputs`].
    ti: usize,
}

impl std::fmt::Debug for EnteredTextInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redacted like `ImeActivation`: the key is a heap address.
        f.write_str("EnteredTextInput(..)")
    }
}

impl EnteredTextInput {
    /// The live session for the tracked text-input under `key`, or `None`
    /// when its entry is gone (stale — every caller no-ops).
    #[must_use]
    pub(crate) fn of(runtime: &Runtime, key: usize) -> Option<Self> {
        if !runtime.inner.text_inputs.borrow().contains_key(&key) {
            return None;
        }
        Some(Self {
            runtime: runtime.clone(),
            ti: key,
        })
    }

    /// The live text-input pointer, or `None` when the entry emptied since
    /// `of` (stale — the send no-ops). Copies the pointer out and releases
    /// the borrow before return, so callers never hold it across FFI.
    fn raw(&self) -> Option<NonNull<sys::wlr_text_input_v3>> {
        let raw = self.runtime.inner.text_inputs.borrow().get(&self.ti)?.raw;
        // SAFETY: the entry is evicted by its own `destroy` listener before
        // wlroots frees the `wlr_text_input_v3`, so a resolvable key names a
        // live object; callers only hand it to the sends below.
        Some(raw)
    }

    /// Send `enter` for the incoming focus surface. While the session is locked
    /// that is a lock screen's, and nothing is sent: an input method would read
    /// what is typed there, and could write it. After the unlock the focus goes to
    /// another surface.
    ///
    /// # Safety
    ///
    /// `surface` must be a live, non-null `wlr_surface`.
    pub(crate) unsafe fn send_enter(&self, surface: *mut sys::wlr_surface) {
        if self.runtime.is_session_locked() {
            return;
        }
        let Some(raw) = self.raw() else {
            return;
        };
        // SAFETY: `raw` names a live text-input per `raw()`; `surface` is
        // live per the caller's contract. The table borrow ended inside
        // `raw()`, so no borrow crosses this emit.
        unsafe { sys::wlr_text_input_v3_send_enter(raw.as_ptr(), surface) };
    }

    /// Send `leave` for the outgoing focus surface. The caller establishes
    /// the wlroots leave-assertion (`focused_surface` non-null) before
    /// building the session, as the focus relay does.
    pub(crate) fn send_leave(&self) {
        let Some(raw) = self.raw() else {
            return;
        };
        // SAFETY: `raw` names a live text-input per `raw()`; the table borrow
        // ended inside that call, so no borrow crosses this emit.
        unsafe { sys::wlr_text_input_v3_send_leave(raw.as_ptr()) };
    }

    /// Forward the committed preedit string, exactly as the input-method
    /// offered it — including an empty string, which the relay still forwards.
    pub(crate) fn send_preedit(&self, preedit: &ImePreedit) {
        let Some(raw) = self.raw() else {
            return;
        };
        let text = relay_cstring(&preedit.text);
        // SAFETY: as for `send_leave`. `text` is a live local for the call,
        // which is all the send reads before copying it into the wire message.
        unsafe {
            sys::wlr_text_input_v3_send_preedit_string(
                raw.as_ptr(),
                text.as_ptr(),
                preedit.cursor_begin,
                preedit.cursor_end,
            )
        };
    }

    /// Forward the committed commit string.
    pub(crate) fn send_commit(&self, text: &str) {
        let Some(raw) = self.raw() else {
            return;
        };
        let text = relay_cstring(text);
        // SAFETY: as for `send_preedit`.
        unsafe { sys::wlr_text_input_v3_send_commit_string(raw.as_ptr(), text.as_ptr()) };
    }

    /// Forward the committed delete-surrounding-text lengths.
    pub(crate) fn send_delete(&self, before: u32, after: u32) {
        let Some(raw) = self.raw() else {
            return;
        };
        // SAFETY: as for `send_leave`.
        unsafe { sys::wlr_text_input_v3_send_delete_surrounding_text(raw.as_ptr(), before, after) };
    }

    /// Complete the relay (`done`) and consume the session, handing back the
    /// text-input's serial after the send. `CommitSerial(0)` when stale —
    /// nothing went out, so there is no serial for it.
    pub(crate) fn finish(self) -> CommitSerial {
        let Some(raw) = self.raw() else {
            return CommitSerial(0);
        };
        // SAFETY: as for `send_leave`.
        unsafe { sys::wlr_text_input_v3_send_done(raw.as_ptr()) };
        // SAFETY: `raw` still names the live text-input; `current_serial` is
        // an inline field read, borrowed memory this crate never owns.
        let serial = unsafe { (*raw.as_ptr()).current_serial };
        CommitSerial(serial)
    }
}

/// The text-input serial a relay `done` send advanced to.
///
/// [`EnteredTextInput::finish`] hands one back per completed relay so a later
/// slice can order generations; `pub(crate)` in this slice — the observable
/// contract is the unchanged wire behavior, not the marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommitSerial(pub u32);

/// One pointer input event's outgoing seat sends: every
/// `wlr_seat_pointer_notify_*` for a single motion, button or axis event,
/// closed by the `notify_frame` that groups them on the wire.
///
/// `PointerFrame` is the session-typed proof that the seat is still live:
/// every send resolves this runtime's seat slot and no-ops when it is gone
/// (stale — the seat was destroyed), preserving each call site's guard. It
/// carries no borrow: each method copies the seat pointer out, drops the
/// borrow, then emits — the same discipline [`ImeActivation`] follows — so
/// resolving per send (rather than once at [`of`](PointerFrame::of)) stays
/// sound even across the handler delivery between capture and use.
///
/// Produced only by the motion/button/axis paths (`backend.rs`'s
/// `on_pointer_motion`, `on_pointer_motion_absolute`, `on_pointer_button`,
/// `on_pointer_axis`); only its methods emit `send_motion`/`send_button`
/// (and the enter/axis notifies that share the frame), and
/// [`finish`](PointerFrame::finish) is the only path to `send_frame` — the
/// relay handlers never touch the raw notifies. Dropping a frame without
/// finishing sends nothing and still compiles (the locked-pointer path does
/// exactly that: relative motion went out, absolute motion is frozen, so
/// there is no frame to close) — the type guides, it does not enforce.
///
/// `Clone`, not `Copy`: the handle holds a `Runtime` (an `Rc`), which cannot
/// be `Copy`, and a clone is the same cheap handle.
#[derive(Clone)]
pub(crate) struct PointerFrame {
    runtime: Runtime,
}

impl std::fmt::Debug for PointerFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redacted like `ImeActivation`: the runtime holds heap addresses.
        f.write_str("PointerFrame(..)")
    }
}

impl PointerFrame {
    /// The live frame for one input event. Infallible — a missing seat is
    /// not an error here but a per-send no-op below, so callers keep their
    /// shape (the handler event is still delivered; only the client forward
    /// is skipped).
    #[must_use]
    pub(crate) fn of(runtime: &Runtime) -> Self {
        Self {
            runtime: runtime.clone(),
        }
    }

    /// The seat this frame targets, for the helpers that need more than a
    /// notify (grab bookkeeping reads the seat's `pointer_state`; constraint
    /// activation compares against it). Resolved live per call, like every
    /// send below; `None` means "no seat": those helpers return early,
    /// exactly as their `if let Some(seat)` callers did before the token
    /// existed.
    pub(crate) fn seat(&self) -> Option<NonNull<sys::wlr_seat>> {
        self.runtime.seat_ptr()
    }

    /// Forward a motion to the focused client.
    pub(crate) fn send_motion(&self, time_msec: u32, sx: f64, sy: f64) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: `seat` is this runtime's own live seat (evicted by the
        // seat-destroy handler before wlroots frees it); the table borrow
        // ended inside `seat_ptr`, so no borrow crosses this emit.
        unsafe { sys::wlr_seat_pointer_notify_motion(seat.as_ptr(), time_msec, sx, sy) };
    }

    /// Forward a button press or release to the focused client. The serial
    /// the notify returns is of no use here: nothing in this crate cites it,
    /// and a client that needs it reads it off its own `wl_pointer.button`.
    pub(crate) fn send_button(
        &self,
        time_msec: u32,
        button: u32,
        state: sys::wl_pointer_button_state,
    ) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: as for `send_motion`; a focused surface is a live one.
        unsafe {
            if state == sys::wl_pointer_button_state::WL_POINTER_BUTTON_STATE_PRESSED {
                let focused = (*seat.as_ptr()).pointer_state.focused_surface;
                self.runtime.record_input_client(focused);
            }
            let _ = sys::wlr_seat_pointer_notify_button(seat.as_ptr(), time_msec, button, state);
        }
    }

    /// Forward a scroll to the focused client.
    ///
    /// Seven parameters counting `&self`, one for each field a `wl_pointer`
    /// scroll carries — the same shape `SeatHandler::pointer_axis` documents,
    /// and for the same reason: no subset groups meaningfully.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_axis(
        &self,
        time_msec: u32,
        axis: crate::seat::PointerAxis,
        delta: f64,
        delta_discrete: i32,
        source: crate::seat::AxisSource,
        relative_direction: crate::seat::AxisRelativeDirection,
    ) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: as for `send_motion`; the scalars are plain values.
        unsafe {
            sys::wlr_seat_pointer_notify_axis(
                seat.as_ptr(),
                time_msec,
                axis.to_raw(),
                delta,
                delta_discrete,
                source.to_raw(),
                relative_direction.to_raw(),
            )
        };
    }

    /// Move pointer focus to `surface` at surface-local `(sx, sy)`.
    ///
    /// # Safety
    ///
    /// `surface` must be a live, non-null `wlr_surface` from this runtime's
    /// scene — the hit test's contract, which the callers uphold.
    pub(crate) unsafe fn send_enter(&self, surface: *mut sys::wlr_surface, sx: f64, sy: f64) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: `seat` as for `send_motion`; `surface` is live per the
        // caller's contract.
        unsafe { sys::wlr_seat_pointer_notify_enter(seat.as_ptr(), surface, sx, sy) };
    }

    /// Clear pointer focus: the cursor is over nothing.
    pub(crate) fn clear_focus(&self) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: as for `send_motion`.
        unsafe { sys::wlr_seat_pointer_notify_clear_focus(seat.as_ptr()) };
    }

    /// Close the frame (`notify_frame`) and consume it: the conventional path
    /// to `send_frame` — every motion/button/axis path's frame flows through
    /// here, and nowhere else sends one.
    pub(crate) fn finish(self) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: as for `send_motion`.
        unsafe { sys::wlr_seat_pointer_notify_frame(seat.as_ptr()) };
    }
}

/// A live gesture-forwarding session toward the bound gesture clients.
///
/// `GesturePhase` is the session-typed proof that the pointer-gestures
/// manager *and* the seat it forwards on are both still live: every send
/// resolves both and no-ops when either is gone (stale — the manager was
/// never created, or the seat was destroyed), preserving each call site's
/// guard. Same no-borrow-across-FFI discipline as [`PointerFrame`]: each
/// method copies both pointers out, drops the borrows, then emits.
///
/// Produced on swipe/pinch/hold `begin` ([`of`](GesturePhase::of) plus a
/// `send_*_begin`); only its methods emit the `update` sends; consumed on
/// `end` — `send_*_end(self, …, cancelled)` takes the session, so a cancelled
/// gesture consumes exactly like a completed one. Pairing is by convention at
/// the call sites (`backend.rs`'s gesture handlers): dropping a session
/// without ending sends nothing and still compiles — the type guides, it
/// does not enforce. The relay handlers never touch the raw gesture sends.
///
/// `Clone`, not `Copy`: the handle holds a `Runtime` (an `Rc`), which cannot
/// be `Copy`, and a clone is the same cheap handle.
#[derive(Clone)]
pub(crate) struct GesturePhase {
    runtime: Runtime,
}

impl std::fmt::Debug for GesturePhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redacted like `ImeActivation`: the runtime holds heap addresses.
        f.write_str("GesturePhase(..)")
    }
}

impl GesturePhase {
    /// Where [`RuntimeInner::gestures`] keeps each kind of gesture.
    const SWIPE: usize = 0;
    const PINCH: usize = 1;
    const HOLD: usize = 2;

    /// Cancel the gestures in progress for the client that has them. What
    /// follows of them is not forwarded: it would reach another client, which
    /// never saw them begin.
    pub(crate) fn cancel_all(runtime: &Runtime) {
        let Some(phase) = Self::of(runtime) else {
            return;
        };
        let [swipe, pinch, hold] = runtime.inner.gestures.get();
        if let Some(time_msec) = swipe {
            phase.clone().send_swipe_end(time_msec, true);
        }
        if let Some(time_msec) = pinch {
            phase.clone().send_pinch_end(time_msec, true);
        }
        if let Some(time_msec) = hold {
            phase.send_hold_end(time_msec, true);
        }
    }

    /// The live forwarding session, or `None` when there is no gestures
    /// manager or no seat to forward on (stale — every caller no-ops, while
    /// the handler event is still delivered so shell-side gesture mapping
    /// works without gesture clients).
    #[must_use]
    pub(crate) fn of(runtime: &Runtime) -> Option<Self> {
        if runtime.pointer_gestures_manager_ptr().is_none() || runtime.seat_ptr().is_none() {
            return None;
        }
        Some(Self {
            runtime: runtime.clone(),
        })
    }

    /// Both ends of the forward, copied out with no borrow held: the gestures
    /// manager (display-owned, live as long as this runtime) and this
    /// runtime's seat. `None` when either went away since `of` (stale — the
    /// send no-ops).
    fn ends(
        &self,
    ) -> Option<(
        NonNull<sys::wlr_pointer_gestures_v1>,
        NonNull<sys::wlr_seat>,
    )> {
        Some((
            self.runtime.pointer_gestures_manager_ptr()?,
            self.runtime.seat_ptr()?,
        ))
    }

    /// Forward a swipe begin for `fingers` fingers.
    pub(crate) fn send_swipe_begin(&self, time_msec: u32, fingers: u32) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        self.runtime.note_gesture(Self::SWIPE, Some(time_msec));
        // SAFETY: both ends are live per `ends()`; the table borrows ended
        // inside that call, so no borrow crosses this emit.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_swipe_begin(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                fingers,
            )
        };
    }

    /// Forward a swipe update: the gesture centre's displacement since the
    /// previous update.
    pub(crate) fn send_swipe_update(&self, time_msec: u32, dx: f64, dy: f64) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        if self.runtime.inner.gestures.get()[Self::SWIPE].is_none() {
            return;
        }
        self.runtime.note_gesture(Self::SWIPE, Some(time_msec));
        // SAFETY: as for `send_swipe_begin`.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_swipe_update(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                dx,
                dy,
            )
        };
    }

    /// Forward a swipe end and consume the session. `cancelled` is whether
    /// the hardware cancelled the gesture rather than completing it — a
    /// cancel consumes exactly like a completion.
    pub(crate) fn send_swipe_end(self, time_msec: u32, cancelled: bool) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        if self.runtime.note_gesture(Self::SWIPE, None).is_none() {
            return;
        }
        // SAFETY: as for `send_swipe_begin`.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_swipe_end(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                cancelled,
            )
        };
    }

    /// Forward a pinch begin for `fingers` fingers.
    pub(crate) fn send_pinch_begin(&self, time_msec: u32, fingers: u32) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        self.runtime.note_gesture(Self::PINCH, Some(time_msec));
        // SAFETY: as for `send_swipe_begin`.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_pinch_begin(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                fingers,
            )
        };
    }

    /// Forward a pinch update: the gesture centre's displacement since the
    /// previous update, the absolute scale since begin, and the relative
    /// rotation in degrees clockwise since the previous update.
    ///
    /// Six parameters counting `&self`, one for each field the wire update
    /// carries — the same shape `PointerFrame::send_axis` documents, and for
    /// the same reason: no subset groups meaningfully.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_pinch_update(
        &self,
        time_msec: u32,
        dx: f64,
        dy: f64,
        scale: f64,
        rotation: f64,
    ) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        if self.runtime.inner.gestures.get()[Self::PINCH].is_none() {
            return;
        }
        self.runtime.note_gesture(Self::PINCH, Some(time_msec));
        // SAFETY: as for `send_swipe_begin`.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_pinch_update(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                dx,
                dy,
                scale,
                rotation,
            )
        };
    }

    /// Forward a pinch end and consume the session, on the same
    /// complete-or-cancel terms as
    /// [`send_swipe_end`](GesturePhase::send_swipe_end).
    pub(crate) fn send_pinch_end(self, time_msec: u32, cancelled: bool) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        if self.runtime.note_gesture(Self::PINCH, None).is_none() {
            return;
        }
        // SAFETY: as for `send_swipe_begin`.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_pinch_end(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                cancelled,
            )
        };
    }

    /// Forward a hold begin for `fingers` fingers (a hold has no update: the
    /// fingers went down and have not moved).
    pub(crate) fn send_hold_begin(&self, time_msec: u32, fingers: u32) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        self.runtime.note_gesture(Self::HOLD, Some(time_msec));
        // SAFETY: as for `send_swipe_begin`.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_hold_begin(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                fingers,
            )
        };
    }

    /// Forward a hold end and consume the session, on the same
    /// complete-or-cancel terms as
    /// [`send_swipe_end`](GesturePhase::send_swipe_end).
    pub(crate) fn send_hold_end(self, time_msec: u32, cancelled: bool) {
        let Some((gestures, seat)) = self.ends() else {
            return;
        };
        if self.runtime.note_gesture(Self::HOLD, None).is_none() {
            return;
        }
        // SAFETY: as for `send_swipe_begin`.
        unsafe {
            sys::wlr_pointer_gestures_v1_send_hold_end(
                gestures.as_ptr(),
                seat.as_ptr(),
                time_msec,
                cancelled,
            )
        };
    }
}

opaque_id! {
    /// A stable handle for one touch point in flight — a finger down on a touch
    /// device.
    ///
    /// Unlike every other id in this file this wraps the wire identity, not an
    /// object address: a `wlr_touch_point` is allocated by wlroots per down and
    /// freed per up, so its address aliases across sequential touches, while the
    /// `touch_id` the down/motion/up events carry is the protocol's own slot
    /// identity — the same value a client uses to match a down to its up. The
    /// handler learns *which* point moved through
    /// [`SeatHandler::touch_down`](crate::SeatHandler::touch_down) /
    /// [`SeatHandler::touch_up`](crate::SeatHandler::touch_up); there is no
    /// resolver, on the same notification-only terms as [`GestureId`].
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`ConstraintId`]: an opaque
    /// id's ordering would promise a creation-order semantics nobody asked for.
    ///
    /// `Debug` is *not* redacted, unlike every address-keyed id: the wrapped
    /// value is a small wire integer, not a heap address, so printing it leaks
    /// no layout.
    TouchId, wire, nth,
    /// An id that names no live point, for negative tests: `i32::MAX - n`
    /// can never be a driver-issued touch id handed out here (drivers number
    /// slots from zero). Mirrors
    /// [`ConstraintId::dangling_nth_for_test`].
}

opaque_id! {
    /// A stable handle for one tracked switch device — a laptop lid, a
    /// tablet-mode hinge sensor, a keypad slide.
    ///
    /// Opaque to consumers, like [`ConstraintId`]: the wrapped value is the
    /// `wlr_switch`'s own address — the identity `backend.rs`'s switch-toggle
    /// listener slot carries (FIX-3: a `wlr_switch_toggle_event` names no
    /// device at all, only time, type and state, so identity rides the listener
    /// set at link time, the same discipline the tablet-pad listeners keep).
    /// Notification-only: the handler learns the new position through
    /// [`SeatHandler::switch_toggled`](crate::SeatHandler::switch_toggled), and
    /// the aggregate through [`Runtime::switch_state`].
    ///
    /// Deliberately no `PartialOrd`/`Ord`, matching [`ConstraintId`]: an opaque
    /// id's ordering would promise creation-order semantics nobody asked for.
    ///
    /// `Debug` is redacted: the wrapped value is a heap address — printing it
    /// would hand out an ASLR oracle.
    SwitchId, address, nth,
    /// An id that names no switch, for negative tests: `usize::MAX - n` can
    /// never be a switch address handed out here (heap addresses never sit
    /// at the top of the address space). Mirrors
    /// [`ConstraintId::dangling_nth_for_test`].
}

/// One touch point down on the seat: the wire slot and the last position
/// wlroots reported for it.
///
/// Constructed only by the crate from the live seat (`pub(crate)`
/// constructor, called by [`Runtime::touch_state`]); fields `pub` for read,
/// all owned/`Copy` so no raw pointer escapes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchPoint {
    /// The wire touch id: stable for this point from its down to its up,
    /// and what [`TouchId`] wraps in the down/up events for it — the value
    /// a compositor matches pairs on.
    pub id: i32,
    /// The last-notified position, surface-local to the point's focus
    /// surface — the `(sx, sy)` the matching down or motion carried, copied
    /// out of the live point. The focus surface itself is deliberately not
    /// named (no raw pointers escape), so without the compositor's own
    /// focus model this is a delta source, not a layout position.
    pub position: (f64, f64),
}

/// The seat's aggregate touch state: which points are down and whether a
/// grab owns them.
///
/// Mirrors the seat's `touch_state` as read at snapshot time (the same
/// owned-fields, null-guarded snapshot discipline [`KeyboardState`]
/// follows). Constructed only by the crate from the live seat (`pub(crate)`
/// constructor, called by [`Runtime::touch_state`]); fields `pub` for read.
/// Empty `points` with `has_grab == false` is the resting state — fingers
/// up, no drag in flight — which is what makes the consumer's
/// `touch_active` a one-line emptiness check.
#[derive(Debug, Clone, PartialEq)]
pub struct TouchState {
    /// Every touch point currently down on the seat, in wlroots' own list
    /// order.
    pub points: Vec<TouchPoint>,
    /// Whether the seat holds a touch grab other than the default one
    /// (`wlr_seat_touch_has_grab`): a drag, a popup grab, an IME grab.
    pub has_grab: bool,
}

impl TouchState {
    /// Copy the live seat's touch state out. `seat` must be this runtime's
    /// own live seat — the caller ([`Runtime::touch_state`]) resolves it
    /// from the seat slot, which is cleared before wlroots frees the seat.
    pub(crate) fn from_seat(seat: NonNull<sys::wlr_seat>) -> Self {
        // SAFETY: `seat` is this runtime's own live seat per the caller; the
        // table borrow ended inside `seat_ptr`, so no borrow crosses this
        // emit-free read.
        let has_grab = unsafe { sys::wlr_seat_touch_has_grab(seat.as_ptr()) };
        let mut points = Vec::new();
        // SAFETY: `seat` as above. `touch_points` is the seat's own
        // initialised list head, and every node is a live `wlr_touch_point`:
        // wlroots unlinks a point from this list before freeing it (on up,
        // on surface destroy, on client disconnect), and nothing emits — and
        // so nothing mutates the list — while this synchronous read runs.
        // Only inline scalars and the list links are read; the point's
        // surface and client pointers are never dereferenced.
        unsafe {
            let head = &raw const (*seat.as_ptr()).touch_state.touch_points;
            let mut link = (*head).next;
            while link != head.cast_mut() {
                let point = (link as *const u8)
                    .sub(std::mem::offset_of!(sys::wlr_touch_point, link))
                    as *const sys::wlr_touch_point;
                points.push(TouchPoint {
                    id: (*point).touch_id,
                    position: ((*point).sx, (*point).sy),
                });
                link = (*link).next;
            }
        }
        Self { points, has_grab }
    }
}

/// The last switch position the runtime observed: which switch toggled, to
/// what, and the lid-close reading derived from the pair.
///
/// A `wlr_switch` retains no state — the toggle event carries it — so the
/// runtime records each toggle and this reports the latest one (the same
/// "crate's own tracking plus live reads" shape [`CursorState`] keeps for
/// its mapping). Constructed only by the crate (`pub(crate)` constructor);
/// fields `pub` for read, all `Copy` so no raw pointer escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SwitchState {
    /// Which kind of switch last toggled.
    pub switch_type: crate::seat::SwitchType,
    /// The position it toggled to: `true` is on (lid closed, tablet mode
    /// engaged), `false` is off.
    pub on: bool,
    /// Whether the lid is closed: `switch_type == Lid && on`. The
    /// compositor's session/lock signal reads this, not the raw pair.
    pub lid_closed: bool,
}

impl SwitchState {
    /// Record a toggle. `on` is whether the wire state is
    /// `WLR_SWITCH_STATE_ON` — the caller
    /// (`backend.rs`'s switch-toggle handler) decodes that comparison at
    /// emission time, so a deferred delivery still reports the transition
    /// that actually happened.
    pub(crate) fn from_toggle(switch_type: crate::seat::SwitchType, on: bool) -> Self {
        Self {
            switch_type,
            on,
            lid_closed: matches!(switch_type, crate::seat::SwitchType::Lid) && on,
        }
    }
}

/// How long a pointer constraint lives.
///
/// Mirrors `zwp_pointer_constraints_v1_lifetime`: a oneshot constraint dies
/// with the gesture that requested it, a persistent one stands until the
/// client destroys it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConstraintLifetime {
    /// The constraint stands until destroyed.
    Persistent,
    /// The constraint dies with its gesture.
    Oneshot,
}

impl ConstraintLifetime {
    /// Decode the wire lifetime. Total for the same reason as
    /// [`crate::seat::PointerAxis::from_raw`]; an unknown value — which no
    /// wlroots 0.20 build can produce — falls back to
    /// [`ConstraintLifetime::Persistent`], the fail-closed choice: a
    /// constraint that stands is re-checked, one that silently lapses is
    /// not.
    pub(crate) fn from_raw(raw: sys::zwp_pointer_constraints_v1_lifetime) -> Self {
        use sys::zwp_pointer_constraints_v1_lifetime as W;
        match raw {
            W::ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_ONESHOT => ConstraintLifetime::Oneshot,
            // Includes `ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT` itself.
            _ => ConstraintLifetime::Persistent,
        }
    }
}

/// What a pointer constraint does to the pointer.
///
/// Mirrors `wlr_pointer_constraint_v1_type`: a locked pointer is frozen
/// (relative motion still flows — the FPS case), a confined one is clamped
/// into its region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConstraintType {
    /// The cursor is frozen; only relative motion flows.
    Locked,
    /// The cursor is clamped into [`PointerConstraintState::region`].
    Confined,
}

impl ConstraintType {
    /// Decode the wire type. Total for the same reason as
    /// [`ConstraintLifetime::from_raw`]; an unknown value — which no
    /// wlroots 0.20 build can produce — falls back to
    /// [`ConstraintType::Confined`], matching the enforcement in
    /// `backend.rs`'s motion paths (which freeze only on `LOCKED` and
    /// clamp on anything else): the snapshot then agrees with what the
    /// pointer actually does, instead of reporting a freeze the backend
    /// will not apply.
    pub(crate) fn from_raw(raw: sys::wlr_pointer_constraint_v1_type) -> Self {
        use sys::wlr_pointer_constraint_v1_type as W;
        match raw {
            W::WLR_POINTER_CONSTRAINT_V1_LOCKED => ConstraintType::Locked,
            // Includes `WLR_POINTER_CONSTRAINT_V1_CONFINED` itself.
            _ => ConstraintType::Confined,
        }
    }
}

/// A pointer constraint's settled state: what it does, how long it lives,
/// and where it holds the pointer.
///
/// Mirrors the constraint's `current` generation — the settled state, on the
/// same committed/current terms as [`CommittedImeState`] (the region commit
/// lands in `pending`; it becomes this on the surface commit). Constructed
/// only by the crate from a live constraint (`pub(crate)` constructor,
/// called by [`Runtime::constraint_state_for_surface`]); fields `pub` for
/// read, all owned/`Copy` so no raw pointer escapes.
///
/// The surface itself is not carried: the reader names it
/// ([`ConstraintSurface`]), so carrying it back would be redundant — the
/// same "key names it, snapshot carries the rest" split every by-id
/// accessor in this crate keeps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerConstraintState {
    /// How long the constraint lives.
    pub lifetime: ConstraintLifetime,
    /// What the constraint does to the pointer.
    pub constraint_type: ConstraintType,
    /// The committed region's extents, in layout coordinates. Empty when no
    /// region was set — a locked constraint needs none.
    pub region: Box2D,
    /// The committed cursor hint: where the client suggests warping on
    /// (de)activation. `None` when the client offered none.
    pub cursor_hint: Option<(f64, f64)>,
}

impl PointerConstraintState {
    /// Copy the live constraint out. `constraint` must point at a live
    /// `wlr_pointer_constraint_v1` for the read — the caller
    /// ([`Runtime::constraint_state_for_surface`]) resolves it through
    /// wlroots' own surface lookup, which answers null for a destroyed
    /// constraint, and the per-run table's destroy handler evicts entries
    /// before wlroots frees them.
    pub(crate) fn from_constraint(constraint: NonNull<sys::wlr_pointer_constraint_v1>) -> Self {
        // SAFETY: `constraint` is live per the caller; only inline fields
        // are read (`type_`, `lifetime`, the committed region's extents box
        // and the committed cursor hint), and everything is copied out —
        // the region itself is never retained.
        let raw = unsafe { &*constraint.as_ptr() };
        let extents = raw.current.region.extents;
        let hint = raw.current.cursor_hint;
        Self {
            lifetime: ConstraintLifetime::from_raw(raw.lifetime),
            constraint_type: ConstraintType::from_raw(raw.type_),
            region: Box2D::new(
                extents.x1,
                extents.y1,
                // Saturated, exactly like `region.rs::box_from_pixman`: the
                // extents corners are client-controlled, and the difference
                // of two `i32` corners does not always fit in an `i32` — a
                // plain subtraction panics in debug builds and wraps to a
                // negative extent in release ones.
                extents.x2.saturating_sub(extents.x1),
                extents.y2.saturating_sub(extents.y1),
            ),
            cursor_hint: hint.enabled.then_some((hint.x, hint.y)),
        }
    }
}

/// Which surface a pointer-constraint lookup names.
///
/// A constraint binds exactly one surface, and surfaces of every role can
/// carry one — a game confining to its toplevel, a panel locking to its
/// layer surface, a menu to its popup — so the lookup takes the role id the
/// compositor already holds. The same "which surface" question
/// [`PopupParent`](crate::PopupParent) answers for popups, asked here for
/// constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConstraintSurface {
    /// An `xdg_toplevel`.
    Toplevel(ToplevelId),
    /// A `zwlr_layer_surface_v1`.
    Layer(LayerSurfaceId),
    /// An `xdg_popup`.
    Popup(PopupId),
}

/// One touch input event's outgoing seat sends: every
/// `wlr_seat_touch_notify_*` for a single down, motion or up event, closed
/// by the `notify_frame` that groups them on the wire.
///
/// `TouchFrame` is the session-typed proof that the seat is still live, on
/// the same terms as [`PointerFrame`]: every send resolves this runtime's
/// seat slot and no-ops when it is gone (stale — the seat was destroyed),
/// preserving each call site's guard. It carries no borrow: each method
/// copies the seat pointer out, drops the borrow, then emits. Produced by
/// the touch handlers (`backend.rs`'s `on_touch_down`, `on_touch_motion`,
/// `on_touch_up`, `on_touch_cancel`, `on_touch_frame`) and by the
/// `inject_touch_*` test helpers; only its methods emit the touch notifies
/// — the relay handlers never touch the raw notifies. Dropping a frame
/// without finishing sends nothing and still compiles — the type guides, it
/// does not enforce.
///
/// The down/up notifies hand back the serial wlroots minted (a valid touch
/// grab serial — the drag path cites it), which is why these return `u32`
/// where [`PointerFrame::send_button`] discards its own: nothing in this
/// crate cites a pointer-button serial, and a client that needs it reads it
/// off its own wire events.
///
/// `Clone`, not `Copy`: the handle holds a `Runtime` (an `Rc`), which cannot
/// be `Copy`, and a clone is the same cheap handle.
#[derive(Clone)]
pub(crate) struct TouchFrame {
    runtime: Runtime,
}

impl std::fmt::Debug for TouchFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redacted like `PointerFrame`: the runtime holds heap addresses.
        f.write_str("TouchFrame(..)")
    }
}

impl TouchFrame {
    /// The live frame for one input event. Infallible — a missing seat is
    /// not an error here but a per-send no-op below, so callers keep their
    /// shape. Whether the handler event follows a skipped forward is each
    /// relay's own decision: the down/up relays skip it (a `0` serial names
    /// no point), the cancel relay still emits (clearing must not depend on
    /// the client forward).
    #[must_use]
    pub(crate) fn of(runtime: &Runtime) -> Self {
        Self {
            runtime: runtime.clone(),
        }
    }

    /// Forward a touch-down to the client owning `surface`, registering the
    /// point `touch_id` at surface-local `(sx, sy)`. A lock surface gets the
    /// keyboard with that, as from a button press. Hands back the down
    /// serial, or `0` when stale (no seat — nothing went out, so there is no
    /// serial for it).
    ///
    /// # Safety
    ///
    /// `surface` must be a live, non-null `wlr_surface` from this runtime's
    /// scene — the hit test's contract, which the callers uphold.
    pub(crate) unsafe fn send_down(
        &self,
        surface: *mut sys::wlr_surface,
        time_msec: u32,
        touch_id: i32,
        sx: f64,
        sy: f64,
    ) -> u32 {
        let Some(seat) = self.runtime.seat_ptr() else {
            return 0;
        };
        // SAFETY: `seat` is this runtime's own live seat (evicted by the
        // seat-destroy handler before wlroots frees it); `surface` is live
        // per the caller's contract. The table borrow ended inside
        // `seat_ptr`, so no borrow crosses this emit.
        unsafe {
            self.runtime.focus_pressed_lock_surface(surface);
            sys::wlr_seat_touch_notify_down(seat.as_ptr(), surface, time_msec, touch_id, sx, sy)
        }
    }

    /// Forward a touch-motion for the point `touch_id` at surface-local
    /// `(sx, sy)`.
    pub(crate) fn send_motion(&self, time_msec: u32, touch_id: i32, sx: f64, sy: f64) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: `seat` as for `send_down`; the scalars are plain values.
        unsafe { sys::wlr_seat_touch_notify_motion(seat.as_ptr(), time_msec, touch_id, sx, sy) };
    }

    /// Forward a touch-up for the point `touch_id`, removing it. Hands back
    /// the up serial, or `0` when stale — on the same terms as
    /// [`send_down`](TouchFrame::send_down).
    pub(crate) fn send_up(&self, time_msec: u32, touch_id: i32) -> u32 {
        let Some(seat) = self.runtime.seat_ptr() else {
            return 0;
        };
        // SAFETY: as for `send_motion`. A drag that the seat names is live.
        unsafe {
            // wlroots looks into the source of a drag that is let go of over
            // nothing, and a drag within one client need not have any. End it
            // first, which is what is to become of it.
            let drag = (*seat.as_ptr()).drag;
            if !drag.is_null()
                && (*drag).source.is_null()
                && (*drag).focus_client.is_null()
                && (*seat.as_ptr()).touch_state.grab == &raw mut (*drag).touch_grab
                && (*drag).grab_touch_id == touch_id
            {
                sys::wlr_seat_touch_end_grab(seat.as_ptr());
            }
            sys::wlr_seat_touch_notify_up(seat.as_ptr(), time_msec, touch_id)
        }
    }

    /// Close the frame (`notify_frame`) and consume it: the conventional path
    /// to `send_frame` — the touch-frame handler's frame flows through here,
    /// and nowhere else sends one.
    pub(crate) fn send_frame(self) {
        let Some(seat) = self.runtime.seat_ptr() else {
            return;
        };
        // SAFETY: as for `send_motion`.
        unsafe { sys::wlr_seat_touch_notify_frame(seat.as_ptr()) };
    }

    /// Cancel the point `touch_id`'s gesture and consume the frame: the
    /// conventional path to `send_cancel`. The cancel notify addresses the
    /// point's *client*, so the point is resolved first — a stale id (the
    /// point already up, or never down) resolves to nothing and this no-ops,
    /// while the `TouchCancelled` event is still delivered. The device plays
    /// no role on the relay path (`send_cancel` takes no device), so a null
    /// device flows through this same shape.
    ///
    /// Returns which miss fired, or [`CancelOutcome::Cancelled`] when the
    /// notify went out: `NoSeat` when there is no seat, `UnknownPoint` when
    /// `touch_id` names no live point, `ClientlessPoint` when the point
    /// names no client (a live point always has one — wlroots sets it at
    /// creation — so that last miss is a programming error, loud in debug
    /// builds and a quiet miss in release). Callers that only need the
    /// fire-and-forget shape keep ignoring the answer.
    pub(crate) fn send_cancel(self, touch_id: i32) -> CancelOutcome {
        let Some(seat) = self.runtime.seat_ptr() else {
            return CancelOutcome::NoSeat;
        };
        // SAFETY: `seat` as for `send_down`. The lookup only reads the seat;
        // a null answer (unknown point) misses below. The table borrow ended
        // inside `seat_ptr`, so no borrow crosses either call.
        let point = unsafe { sys::wlr_seat_touch_get_point(seat.as_ptr(), touch_id) };
        if point.is_null() {
            return CancelOutcome::UnknownPoint;
        }
        // SAFETY: `point` names a live touch point per the lookup's own
        // contract (null was checked); `client` is only handed to the cancel
        // below, never dereferenced here.
        let client = unsafe { (*point).client };
        if client.is_null() {
            debug_assert!(
                false,
                "a live touch point with no client: wlroots sets it at creation"
            );
            return CancelOutcome::ClientlessPoint;
        }
        // SAFETY: `seat` as above; `client` is the point's live client.
        unsafe { sys::wlr_seat_touch_notify_cancel(seat.as_ptr(), client) };
        CancelOutcome::Cancelled
    }
}

/// What [`TouchFrame::send_cancel`] did with the cancel: the notify went
/// out, or exactly which of the three misses fired.
///
/// `bool` conflated all three misses, and a caller clearing compositor state
/// after a degraded forward could not tell "no seat" from "stale id" from
/// "programming error". `pub(crate)`-only like the frame itself, so this
/// names no published surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum CancelOutcome {
    /// The cancel notify went out to the point's client.
    Cancelled,
    /// No seat: nothing to emit on.
    NoSeat,
    /// `touch_id` names no live point (never announced, or already gone).
    UnknownPoint,
    /// The point names no client — a programming error (wlroots sets the
    /// client at creation), loud in debug builds and a quiet miss in
    /// release.
    ClientlessPoint,
}

pub(crate) struct RuntimeInner {
    pub(crate) sources: RefCell<Vec<FdSource>>,

    /// The scene graph, the output layout it is attached to, and the renderer
    /// and allocator every output has to be initialised against.
    ///
    /// `None` until [`Runtime::init_graphics`] runs, and every field is set
    /// together at that point — there is no state in which one exists but
    /// another does not. This is a deliberate departure from creating the
    /// scene eagerly in [`Runtime::new`]: nothing in this crate can start a
    /// backend (and so nothing can trigger `new_output`) before a consumer
    /// calls [`Backend::run`](crate::Backend::run) or
    /// [`Backend::run_all`](crate::Backend::run_all) — `wlr_backend_start`,
    /// which is what actually announces outputs, is deferred to those calls
    /// (see `backend.rs`'s `ensure_started`) — so there is no window in which
    /// an output could arrive before `init_graphics` has had the chance to
    /// run. Deferring also gives [`Runtime::add_rect`] an honest
    /// [`Error::Create`] before `init_graphics`, instead of a rect silently
    /// attached to a scene no output will ever be attached to.
    pub(crate) graphics: RefCell<Option<Graphics>>,

    /// What [`Runtime::replace_renderer`] made, until the run loop puts it to
    /// use.
    pub(crate) pending_renderer: RefCell<Option<RenderPair>>,

    /// This run's callback for the renderer's `lost` signal, and the session it
    /// is for. `None` between runs. Kept to follow the renderer when it changes.
    pub(crate) lost_delivery: std::cell::Cell<Option<LostDelivery>>,

    /// The listener made of that. See [`Runtime::watch_renderer`].
    pub(crate) lost_watch: RefCell<Option<crate::backend::Registration>>,

    /// Whether the renderer in use has said that it is lost. Nothing can be read
    /// back from it then.
    pub(crate) renderer_is_lost: std::cell::Cell<bool>,

    /// Whether [`Runtime::renderer_ref`] or [`Runtime::allocator_ref`] ever lent
    /// out the pair in use, which can then never be freed.
    pub(crate) renderer_lent: std::cell::Cell<bool>,

    /// The buffers that the clients' surfaces show. See `surface_buffers.rs`.
    pub(crate) surface_buffers:
        RefCell<HashMap<NonNull<sys::wlr_surface>, Box<crate::surface_buffers::SurfaceBuffers>>>,

    /// The listeners that fill it.
    pub(crate) compositor_watch: RefCell<Option<[crate::backend::Registration; 2]>>,

    /// The `linux-dmabuf` global that is on offer. Display-owned.
    pub(crate) linux_dmabuf: std::cell::Cell<Option<NonNull<sys::wlr_linux_dmabuf_v1>>>,

    pub(crate) rects: RefCell<HashMap<RectId, RectEntry>>,

    /// Every scene node this runtime has issued a [`NodeId`] for.
    ///
    /// Written by `ensure_node_id` (which is where every id in the crate is
    /// minted) and purged by [`crate::scene::NodePurge`]'s `Drop`, which
    /// wlroots runs from the dying node's own addon set — including for every
    /// node of a recursive destroy cascade. That is why this table needs no
    /// parent tracking of its own, unlike `rects`/`buffers`, whose published
    /// id types predate the mechanism.
    pub(crate) nodes: RefCell<HashMap<NodeId, NodeEntry>>,

    /// How many [`Runtime::with_node`] borrows and [`Runtime::for_each_buffer`]
    /// walks are live on this thread.
    ///
    /// A [`SceneNode`](crate::SceneNode) handle holds a raw pointer, so a
    /// destroy reached from inside the closure that was handed the handle
    /// would leave it dangling for the rest of that call; a destroy reached
    /// from inside a `for_each_buffer` visitor is worse still, because wlroots
    /// is mid-`wl_list_for_each` over the very list the node sits in. Rather
    /// than documenting the hazard away, every call that can free or unlink a
    /// node refuses while this is non-zero. `Cell`, not `RefCell`: it is read
    /// from paths that must not be able to fail.
    pub(crate) node_borrows: std::cell::Cell<usize>,

    /// Every live RGBA pixel-buffer scene node. Same shape and same purge
    /// rules as `rects` — see [`BufferEntry`]'s own doc.
    pub(crate) buffers: RefCell<HashMap<BufferId, BufferEntry>>,

    /// The live run's scene-buffer observer, or `None` when no run is on the
    /// stack.
    ///
    /// Installed by `run_inner` for exactly the duration of one
    /// [`Backend::run_all`](crate::Backend::run_all) call and cleared by its
    /// guard on every exit path — see [`SceneObserver`] for why the indirection
    /// exists at all. `Cell`, not `RefCell`: it is read from
    /// [`Runtime::observe_scene_buffer`] and friends, which must not be able to
    /// fail on a borrow.
    pub(crate) scene_observer: std::cell::Cell<Option<SceneObserver>>,

    /// The live run's ability to deliver a foreign-toplevel request to its
    /// handler, or `None` when no run is on the stack.
    ///
    /// Installed and cleared alongside [`scene_observer`](Self::scene_observer)
    /// by `run_inner`'s guard, for the same reason: the request listeners belong
    /// to the owned [`ForeignToplevelHandle`](crate::ForeignToplevelHandle),
    /// which outlives any one run, while delivery needs a run's session. A
    /// request arriving with no run installed is dropped.
    pub(crate) foreign_toplevel_observer:
        std::cell::Cell<Option<crate::foreign_toplevel::ForeignToplevelObserver>>,

    /// The scene outputs each observed buffer node was last reported to be
    /// displayed on.
    ///
    /// Snapshotted by `backend.rs`'s `on_scene_buffer_outputs_update` when the
    /// signal fires, because the C array it carries is valid only for that
    /// emission, and read back by [`Runtime::scene_buffer_active_outputs`].
    /// Purged when the node dies (`on_scene_buffer_node_destroy`) and when a
    /// consumer stops observing it.
    pub(crate) scene_buffer_outputs: RefCell<HashMap<NodeId, Vec<SceneOutputId>>>,

    /// Every scene output this runtime has issued a [`SceneOutputId`] for.
    ///
    /// Written by `record_scene_output` — reached from
    /// [`Runtime::init_output`], [`Runtime::add_scene_output`] and the lookup
    /// in [`Runtime::scene_output`] — and purged by each row's own destroy
    /// listener, which wlroots runs from inside `wlr_scene_output_destroy`.
    /// Deliberately **not** cleared per run, unlike `outputs`: a scene output
    /// belongs to the scene rather than to a `Backend::run_all` call, and its
    /// watch belongs to this runtime, so it stays truthful across runs. See
    /// `scene/output.rs`'s module doc for why the id needs a listener where
    /// every other id in this crate needs only an addon.
    pub(crate) scene_outputs: RefCell<HashMap<SceneOutputId, SceneOutputEntry>>,

    /// Every live output that was announced to this runtime, whatever the run,
    /// and what it shows while the session is locked. Unlike `outputs`, which is
    /// for ids and cleared per run: `locked` waits for all of these that are on.
    pub(crate) known_outputs: RefCell<HashMap<NonNull<sys::wlr_output>, KnownOutput>>,

    /// The output that is given a frame of the scene right now, while the
    /// session is locked. It tells such a commit from any other.
    painting_locked: std::cell::Cell<Option<NonNull<sys::wlr_output>>>,

    /// Every fd source currently registered with the event loop, keyed by
    /// the id its declaration in `sources` carries.
    ///
    /// Populated by `backend.rs`'s `register_fd_sources` right after each
    /// source is handed to `wl_event_loop_add_fd`, and cleared by
    /// `run_inner`'s teardown guard when that call returns — the same
    /// "declared here, registered and unregistered per run" split
    /// `sources` documents on [`Runtime::add_fd`]. [`Runtime::remove_fd`]
    /// consults this to decide whether a live registration needs
    /// `wl_event_source_remove` in addition to dropping the declaration:
    /// a source declared but not yet registered (no run has started, or
    /// the removal races the read of this table before a run's
    /// `register_fd_sources` runs) has nothing here to remove.
    pub(crate) live_sources: RefCell<HashMap<SourceId, NonNull<sys::wl_event_source>>>,

    /// Descriptors [`Runtime::remove_fd`] has withdrawn but not yet closed,
    /// because the call happened from inside a handler and closing
    /// synchronously could invalidate a [`BorrowedFd`](std::os::fd::BorrowedFd)
    /// that handler's own [`FdHandler::fd_ready`](crate::FdHandler::fd_ready)
    /// call — or one further up the same synchronous call stack — is still
    /// holding.
    ///
    /// Drained by `backend.rs`'s `run_inner`, once per dispatch turn,
    /// immediately after `wl_event_loop_dispatch` returns: at that point
    /// every callback invoked during the turn has returned, so no
    /// `BorrowedFd` handed out during it can still be alive, and closing is
    /// safe. See [`Runtime::remove_fd`]'s own doc for the full argument.
    pub(crate) pending_close: RefCell<Vec<OwnedFd>>,

    /// Foreign-toplevel handles dropped from inside a handler delivery, whose
    /// wlroots destroy is deferred to the turn's drain.
    ///
    /// A client request reaches `ToplevelHandler` from inside wlroots'
    /// `wlr_signal_emit_safe` on the handle's own request signal. Freeing the
    /// handle there would free that signal mid-emission, which wlroots' safe
    /// emitter cannot survive (its cursor/end markers still point into the
    /// freed list). So `ForeignToplevelHandle`'s `Drop` unlinks its listeners
    /// at once — safe, they still live — but queues the handle pointer here for
    /// [`Runtime::drain_pending_foreign_toplevel_destroys`], which runs at the
    /// same per-turn point as `pending_close`: after every callback of the turn
    /// has returned.
    ///
    /// Deliberately **not** released when this runtime drops. A queued handle
    /// belongs to a manager that may already be freed (display teardown), so
    /// calling destroy from `RuntimeInner`'s own drop would be the very
    /// use-after-free this queue exists to avoid; leaking the one handle is the
    /// safe answer.
    pub(crate) pending_foreign_toplevel_destroys:
        RefCell<Vec<NonNull<sys::wlr_foreign_toplevel_handle_v1>>>,

    /// The xdg shell, once created. `Option` because a consumer that only
    /// wants a scene never makes one, and because a second one would
    /// advertise a second `xdg_wm_base` global.
    pub(crate) xdg_shell: RefCell<Option<NonNull<sys::wlr_xdg_shell>>>,

    /// The version passed to [`Runtime::create_xdg_shell`], or `None` before
    /// the shell exists. Kept so the toplevel setters whose wlroots calls
    /// assert a minimum xdg-shell version can refuse a call that would trip the
    /// assert instead of aborting the compositor: `wlr_xdg_toplevel_set_tiled`
    /// requires >= 2, `set_bounds` >= 4, `set_wm_capabilities` >= 5,
    /// `set_suspended` >= 6 and `set_constrained` >= 7. The assert is on
    /// `shell->version`, which is exactly the value stored here; the client's
    /// own bound version does not enter into it.
    pub(crate) xdg_shell_version: std::cell::Cell<Option<u32>>,

    /// The xdg-decoration manager, once created. `Option` for the same
    /// reason `xdg_shell` is: a consumer that never negotiates decorations
    /// never calls [`Runtime::create_xdg_decoration_manager`], and a second
    /// call would advertise a second `zxdg_decoration_manager_v1` global.
    pub(crate) xdg_decoration_manager: RefCell<Option<NonNull<sys::wlr_xdg_decoration_manager_v1>>>,

    /// The primary-selection (`zwp_primary_selection_device_manager_v1`)
    /// manager, once created — middle-click paste. `Option` for the same
    /// reason `xdg_decoration_manager` is: a consumer that never calls
    /// [`Runtime::create_primary_selection_manager`] never advertises the
    /// global, and a second call would advertise a second one.
    pub(crate) primary_selection_manager:
        RefCell<Option<NonNull<sys::wlr_primary_selection_v1_device_manager>>>,

    /// The data-control (`zwlr_data_control_manager_v1`) manager, once
    /// created — lets a clipboard manager observe and set the selection.
    /// `Option`, same rationale as the other manager globals.
    pub(crate) data_control_manager: RefCell<Option<NonNull<sys::wlr_data_control_manager_v1>>>,

    /// The virtual-keyboard (`zwp_virtual_keyboard_manager_v1`) manager, once
    /// created — lets a client inject a keyboard, e.g. an on-screen keyboard,
    /// remote-input bridge, or a test harness that needs a real input serial.
    /// `Option`, same rationale as the other manager globals.
    pub(crate) virtual_keyboard_manager:
        RefCell<Option<NonNull<sys::wlr_virtual_keyboard_manager_v1>>>,

    /// The virtual-pointer (`zwlr_virtual_pointer_manager_v1`) manager, once
    /// created — lets a client inject a pointer, e.g. a remote-input bridge
    /// or a test harness that needs a real input serial. `Option`, same
    /// rationale as the other manager globals.
    pub(crate) virtual_pointer_manager:
        RefCell<Option<NonNull<sys::wlr_virtual_pointer_manager_v1>>>,

    /// Every live `wlr_virtual_keyboard_v1` this runtime tracks, keyed by the
    /// virtual keyboard's own address — the identity the manager's
    /// `new_virtual_keyboard` signal carries in its `data` (creation = data,
    /// so no side channel). Empty until a client injects a keyboard; pruned
    /// by the device-destroy sweep in
    /// [`Runtime::forget_virtual_keyboards_for_keyboard`], since a virtual
    /// keyboard exposes no public per-object destroy signal of its own.
    pub(crate) virtual_keyboards: RefCell<HashMap<usize, VirtualKeyboardEntry>>,

    /// Every live `wlr_virtual_pointer_v1` this runtime tracks, keyed by the
    /// virtual pointer's own address — the identity the manager's
    /// `new_virtual_pointer` signal carries inside its event `data`. Same
    /// sweep discipline as `virtual_keyboards` (see
    /// [`Runtime::forget_virtual_pointers_for_pointer`]).
    pub(crate) virtual_pointers: RefCell<HashMap<usize, VirtualPointerEntry>>,

    /// What the seat could do for a virtual device alone that went while the
    /// session was locked. It still can until that ends: a client has no say in
    /// what the lock screen has.
    pub(crate) kept_capabilities: std::cell::Cell<u32>,

    /// The `wp_transient_seat_manager_v1` global, once created — lets a
    /// client ask for a seat of its own (per-test seat isolation in a
    /// harness, e.g.), which the compositor answers with
    /// [`Runtime::ready_transient_seat`] or refuses with
    /// [`Runtime::destroy_transient_seat`]. `Option`, same rationale as the
    /// other manager globals.
    pub(crate) transient_seat_manager: RefCell<Option<NonNull<sys::wlr_transient_seat_manager_v1>>>,

    /// Every *pending* `wlr_transient_seat_v1` seat request, keyed by the
    /// transient seat's own address paired with the generation its
    /// [`TransientSeatId`] carries — the address is the identity the
    /// manager's `create_seat` signal carries in its `data`, and the
    /// generation (from [`RuntimeInner::transient_seat_gen`]) is what keeps
    /// a reused address from resolving under a stale id. Answering a request
    /// consumes its entry, so this never holds an answered one (see
    /// [`TransientSeatEntry`]).
    pub(crate) transient_seats: RefCell<HashMap<(usize, u64), TransientSeatEntry>>,

    /// The generation counter the next [`Runtime::record_transient_seat`]
    /// mints its [`TransientSeatId`] with. Bumped on every record (wrapping)
    /// so no two records — even of the same address — ever share an id;
    /// `0` is a valid first generation, since only exact `(address,
    /// generation)` pairs resolve and the `dangling_nth_for_test` ids sit at
    /// the top of both ranges. `Cell`, not `RefCell`: it is written from
    /// `record_transient_seat`, which must not be able to fail on a borrow.
    pub(crate) transient_seat_gen: std::cell::Cell<u64>,

    /// The screencopy (`zwlr_screencopy_manager_v1`) manager, once created —
    /// lets a client capture an output's rendered contents (screenshots,
    /// screen sharing). `Option`, same rationale as the other manager globals.
    pub(crate) screencopy_manager: RefCell<Option<NonNull<sys::wlr_screencopy_manager_v1>>>,

    /// The idle-notifier (`ext_idle_notifier_v1`) global, once created — lets
    /// a client (e.g. swayidle) be told when the seat has been idle for a
    /// timeout. `Option`, same rationale as the other manager globals.
    pub(crate) idle_notifier: RefCell<Option<NonNull<sys::wlr_idle_notifier_v1>>>,

    /// The idle-inhibit (`zwp_idle_inhibit_manager_v1`) manager, once
    /// created — lets a client (e.g. a video player) inhibit idling while a
    /// surface is visible. `Option`, same rationale as the other manager
    /// globals.
    pub(crate) idle_inhibit_manager: RefCell<Option<NonNull<sys::wlr_idle_inhibit_manager_v1>>>,

    /// The pointer-constraints (`zwp_pointer_constraints_v1`) manager, once
    /// created — lets a client confine or lock the pointer to a region of a
    /// surface. `Option`, same rationale as the other manager globals.
    pub(crate) pointer_constraints_manager:
        RefCell<Option<NonNull<sys::wlr_pointer_constraints_v1>>>,

    /// The relative-pointer (`zwp_relative_pointer_manager_v1`) manager, once
    /// created — lets a client receive unaccelerated relative pointer motion
    /// events, independent of absolute cursor position. `Option`, same
    /// rationale as the other manager globals.
    pub(crate) relative_pointer_manager:
        RefCell<Option<NonNull<sys::wlr_relative_pointer_manager_v1>>>,

    /// The pointer-gestures (`zwp_pointer_gestures_v1`) manager, once created —
    /// lets a client receive swipe/pinch/hold gesture events, which this crate
    /// forwards from the hardware pointers through the [`GesturePhase`] token.
    /// `Option`, same rationale as the other manager globals.
    pub(crate) pointer_gestures_manager: RefCell<Option<NonNull<sys::wlr_pointer_gestures_v1>>>,

    /// The cursor-shape (`wp_cursor_shape_manager_v1`) manager, once created —
    /// lets a client name the cursor image it wants instead of drawing its
    /// own. `Option`, same rationale as the other manager globals.
    pub(crate) cursor_shape_manager: RefCell<Option<NonNull<sys::wlr_cursor_shape_manager_v1>>>,

    /// The xdg-activation (`xdg_activation_v1`) manager, once created — lets a
    /// client request that one of its surfaces be given focus. `Option`, same
    /// rationale as the other manager globals.
    pub(crate) xdg_activation_manager: RefCell<Option<NonNull<sys::wlr_xdg_activation_v1>>>,

    /// The xdg-dialog (`xdg_wm_dialog_v1`) manager, once created — lets a
    /// client mark a toplevel as a modal dialog. `Option`, same rationale as
    /// the other manager globals.
    pub(crate) xdg_dialog_manager: RefCell<Option<NonNull<sys::wlr_xdg_wm_dialog_v1>>>,

    /// The xdg-system-bell (`xdg_system_bell_v1`) manager, once created — lets
    /// a client ask the compositor to ring the system bell. `Option`, same
    /// rationale as the other manager globals.
    pub(crate) xdg_system_bell: RefCell<Option<NonNull<sys::wlr_xdg_system_bell_v1>>>,

    /// The xdg-toplevel-icon (`xdg_toplevel_icon_manager_v1`) manager, once
    /// created — lets a client assign a per-toplevel icon. Display-owned;
    /// `Option`, same rationale as the other manager globals.
    pub(crate) xdg_toplevel_icon_manager:
        RefCell<Option<NonNull<sys::wlr_xdg_toplevel_icon_manager_v1>>>,

    /// The xdg-toplevel-tag (`xdg_toplevel_tag_manager_v1`) manager, once
    /// created — lets a client tag a toplevel for persistence. Display-owned;
    /// `Option`, same rationale as the other manager globals.
    pub(crate) xdg_toplevel_tag_manager:
        RefCell<Option<NonNull<sys::wlr_xdg_toplevel_tag_manager_v1>>>,

    /// The xdg-foreign registry, once created — the shared table the v1 and v2
    /// managers export into and import from. Display-owned, so this crate only
    /// borrows it. `Option`, same rationale as the other manager globals.
    pub(crate) xdg_foreign_registry: RefCell<Option<NonNull<sys::wlr_xdg_foreign_registry>>>,

    /// The xdg-foreign v1 (`zxdg_exporter_v1`/`zxdg_importer_v1`) manager, once
    /// created against the registry. Display-owned; `Option`, same rationale as
    /// the other manager globals.
    pub(crate) xdg_foreign_v1: RefCell<Option<NonNull<sys::wlr_xdg_foreign_v1>>>,

    /// The xdg-foreign v2 (`zxdg_exporter_v2`/`zxdg_importer_v2`) manager, once
    /// created against the registry. Display-owned; `Option`, same rationale as
    /// the other manager globals.
    pub(crate) xdg_foreign_v2: RefCell<Option<NonNull<sys::wlr_xdg_foreign_v2>>>,

    /// The foreign-toplevel-management (`zwlr_foreign_toplevel_manager_v1`)
    /// manager, once created — lets a taskbar or dock observe and drive the
    /// toplevels this compositor exports. Display-owned; `Option`, same
    /// rationale as the other manager globals.
    ///
    /// Cleared by the manager's `destroy` watch (see
    /// `foreign_toplevel_manager_alive`): after display teardown this is
    /// `None`, so [`Runtime::create_foreign_toplevel`] misses instead of
    /// dereferencing freed memory.
    pub(crate) foreign_toplevel_manager:
        RefCell<Option<NonNull<sys::wlr_foreign_toplevel_manager_v1>>>,

    /// Whether the foreign-toplevel manager is still alive.
    ///
    /// Set true by
    /// [`create_foreign_toplevel_manager`](Runtime::create_foreign_toplevel_manager)
    /// once the teardown watch is linked, and set false by that watch when the
    /// manager's `events.destroy` fires (display teardown). The flag is what
    /// [`Runtime::create_foreign_toplevel`] consults before touching the
    /// stored pointer, and what the watch's own [`Registration`](crate::backend::Registration)
    /// consults in its `Drop` to skip unlinking from the freed signal list.
    /// The cell lives in this `Rc`-allocated struct, whose heap address never
    /// moves, so the raw pointer handed to the watch stays valid for the
    /// registration's whole life. Init `false` (no manager yet).
    pub(crate) foreign_toplevel_manager_alive: std::cell::Cell<bool>,

    /// The foreign-toplevel manager's `destroy` watch, linked at creation into
    /// the manager's `events.destroy`.
    ///
    /// Unlinked by its own callback (display teardown, while the manager
    /// memory is still valid) or by this runtime's drop while the manager
    /// still stands — never from freed memory, because the callback clears the
    /// liveness flag first and `Drop` skips the unlink once it reads false.
    /// `None` until
    /// [`create_foreign_toplevel_manager`](Runtime::create_foreign_toplevel_manager)
    /// runs, and again after the watch has fired.
    pub(crate) foreign_toplevel_manager_destroy: RefCell<Option<crate::backend::Registration>>,

    /// The `ext_foreign_toplevel_list_v1` list, once created — lets a client
    /// observe the toplevels this compositor exports through the standardized
    /// `ext` protocol. Display-owned; `Option`, same rationale as the other
    /// manager globals.
    ///
    /// Cleared by the list's `destroy` watch (see
    /// `ext_foreign_toplevel_list_alive`): after display teardown this is
    /// `None`, so [`Runtime::create_ext_foreign_toplevel`] misses instead of
    /// dereferencing freed memory.
    pub(crate) ext_foreign_toplevel_list:
        RefCell<Option<NonNull<sys::wlr_ext_foreign_toplevel_list_v1>>>,

    /// Whether the ext-foreign-toplevel list is still alive.
    ///
    /// The list side of the same teardown-watch shape
    /// [`foreign_toplevel_manager_alive`](Self::foreign_toplevel_manager_alive)
    /// documents: set true by
    /// [`create_ext_foreign_toplevel_list`](Runtime::create_ext_foreign_toplevel_list)
    /// once the watch is linked, set false by that watch on display teardown.
    /// Init `false` (no list yet).
    pub(crate) ext_foreign_toplevel_list_alive: std::cell::Cell<bool>,

    /// The ext-foreign-toplevel list's `destroy` watch, linked at creation
    /// into the list's `events.destroy`.
    ///
    /// The list side of the same shape
    /// [`foreign_toplevel_manager_destroy`](Self::foreign_toplevel_manager_destroy)
    /// documents. `None` until
    /// [`create_ext_foreign_toplevel_list`](Runtime::create_ext_foreign_toplevel_list)
    /// runs, and again after the watch has fired.
    pub(crate) ext_foreign_toplevel_list_destroy: RefCell<Option<crate::backend::Registration>>,

    /// The `ext_workspace_manager_v1` manager, once created — lets a taskbar or
    /// dock list and drive the compositor's workspaces. Display-owned; `Option`,
    /// same rationale as the other manager globals.
    ///
    /// Cleared by the manager's `destroy` watch (see
    /// `ext_workspace_manager_alive`): after display teardown this is
    /// `None`, so [`Runtime::create_workspace_group`] and
    /// [`Runtime::create_workspace`] miss instead of dereferencing freed
    /// memory — and so the double-create guard resets, letting a fresh
    /// display install a new manager on the same runtime.
    pub(crate) ext_workspace_manager: RefCell<Option<NonNull<sys::wlr_ext_workspace_manager_v1>>>,

    /// Whether the ext-workspace manager is still alive.
    ///
    /// Set true by
    /// [`create_ext_workspace_manager`](Runtime::create_ext_workspace_manager)
    /// once the teardown watch is linked, and set false by that watch when the
    /// manager's `events.destroy` fires (display teardown). The flag is what
    /// [`Runtime::create_workspace_group`] and [`Runtime::create_workspace`]
    /// consult before touching the stored pointer, and what the watch's own
    /// [`Registration`](crate::backend::Registration) consults in its `Drop`
    /// to skip unlinking from the freed signal list. The cell lives in this
    /// `Rc`-allocated struct, whose heap address never moves, so the raw
    /// pointer handed to the watch stays valid for the registration's whole
    /// life. Init `false` (no manager yet).
    pub(crate) ext_workspace_manager_alive: std::cell::Cell<bool>,

    /// The ext-workspace manager's `destroy` watch, linked at creation into
    /// the manager's `events.destroy`.
    ///
    /// Unlinked by its own callback (display teardown, while the manager
    /// memory is still valid) or by this runtime's drop while the manager
    /// still stands — never from freed memory, because the callback clears the
    /// liveness flag first and `Drop` skips the unlink once it reads false.
    /// `None` until
    /// [`create_ext_workspace_manager`](Runtime::create_ext_workspace_manager)
    /// runs, and again after the watch has fired.
    pub(crate) ext_workspace_manager_destroy: RefCell<Option<crate::backend::Registration>>,

    /// The gamma-control (`zwlr_gamma_control_manager_v1`) manager, once
    /// created — lets a client (a night-light tool such as `wlsunset` or
    /// `gammastep`) set a per-output gamma ramp. `Option`, same rationale as
    /// the other manager globals. Wired into this runtime's scene the moment
    /// it is created — see [`Runtime::create_gamma_control_manager`] — so the
    /// scene applies every ramp and signals `failed`/`destroy` itself.
    pub(crate) gamma_control_manager: RefCell<Option<NonNull<sys::wlr_gamma_control_manager_v1>>>,

    /// The `zwp_text_input_manager_v3` global, once created — lets a client
    /// declare an editable field whose state the crate relays to the bound
    /// input-method. `Option`, same rationale as the other manager globals.
    pub(crate) text_input_manager: RefCell<Option<NonNull<sys::wlr_text_input_manager_v3>>>,

    /// The `wp_tearing_control_manager_v1` global, once created — lets
    /// clients hint at tearing presentation per surface. `Option`, same
    /// rationale as the other manager globals. `Runtime::surface` and
    /// `backend::with_surface` cache it onto each [`Surface`] handle so the
    /// tearing accessors can read a hint.
    pub(crate) tearing_control_manager:
        RefCell<Option<NonNull<sys::wlr_tearing_control_manager_v1>>>,

    /// The `zwp_input_method_manager_v2` global, once created — lets an
    /// input-method client (an IME) offer composed text back to focused
    /// fields. `Option`, same rationale as the other manager globals.
    pub(crate) input_method_manager: RefCell<Option<NonNull<sys::wlr_input_method_manager_v2>>>,

    /// Every live `zwp_text_input_v3` object, keyed by its destroy-listener
    /// address so the destroy handler can evict its own entry. Empty until a
    /// client binds a text-input. See [`TextInputEntry`].
    pub(crate) text_inputs: RefCell<HashMap<usize, TextInputEntry>>,

    /// The single tracked `zwp_input_method_v2` object, or `None` when no
    /// input-method is bound (decision #3: at most one per seat). See
    /// [`InputMethodEntry`].
    pub(crate) input_method: RefCell<Option<InputMethodEntry>>,

    /// Every live `zwp_input_method_v2` popup surface, keyed by its
    /// destroy-listener address so the destroy handler can evict its own entry
    /// — the same discipline [`RuntimeInner::text_inputs`] uses. Empty until the
    /// bound input-method creates a popup. The map lives on the runtime, not on
    /// the [`InputMethodEntry`], so a popup's destroy registration is only ever
    /// dropped by its own destroy handler removing it here; see
    /// [`InputPopupEntry`]. See A10 for scene placement.
    pub(crate) input_method_popups: RefCell<HashMap<usize, InputPopupEntry>>,

    /// The pointer constraint currently activated on the focused surface, or
    /// `None` when the pointer is unconstrained. `backend.rs`'s
    /// `on_pointer_constraint_destroy` clears this the moment the active
    /// constraint is destroyed (so enforcement stops); the activation policy —
    /// which constraint becomes active on a focus change — lands in a follow-up
    /// task. Init `None`.
    pub(crate) active_constraint: std::cell::Cell<Option<NonNull<sys::wlr_pointer_constraint_v1>>>,

    /// The implicit pointer grab in force, or `None` when no button is
    /// held. Written only by `backend.rs`'s button handler (set on the
    /// press that takes the button count from zero, cleared on the release
    /// that returns it to zero) and by the motion paths when the grab stops
    /// applying. `Cell`, like `active_constraint`: it is read from
    /// `extern "C"` frames that must not be able to fail on a borrow.
    pub(crate) pointer_grab: std::cell::Cell<Option<PointerGrab>>,

    /// The surface of each idle inhibitor there is, with the listener that takes it
    /// out. The surface is live, as the inhibitor goes with it.
    pub(crate) idle_inhibitors:
        RefCell<Vec<(NonNull<sys::wlr_surface>, crate::backend::Registration)>>,

    /// The `ext_session_lock_manager_v1` global, once created — lets a locker
    /// (e.g. a lock screen) lock the session. `Option`, same rationale as the
    /// other manager globals: a consumer that never calls
    /// [`create_session_lock_manager`](Runtime::create_session_lock_manager)
    /// never advertises the global, and a second call would advertise a
    /// second one.
    pub(crate) session_lock_manager: RefCell<Option<NonNull<sys::wlr_session_lock_manager_v1>>>,

    /// The `wp_security_context_v1` manager, once created — lets a sandbox
    /// engine attach security metadata to the connections it spawns. `Option`,
    /// same rationale as the other manager globals: a consumer that never calls
    /// [`create_security_context_manager`](Runtime::create_security_context_manager)
    /// never advertises the global, and a second call would advertise a second
    /// one.
    ///
    /// Cleared by the manager's `destroy` watch (see
    /// `security_context_manager_alive`): after display teardown this is
    /// `None`, so [`Runtime::lookup_security_context`] misses instead of
    /// dereferencing freed memory.
    pub(crate) security_context_manager:
        RefCell<Option<NonNull<sys::wlr_security_context_manager_v1>>>,

    /// Whether the security-context manager is still alive.
    ///
    /// Set true by
    /// [`create_security_context_manager`](Runtime::create_security_context_manager)
    /// once the teardown watch is linked, and set false by that watch when the
    /// manager's `events.destroy` fires (display teardown). The flag is what
    /// [`Runtime::lookup_security_context`] consults before touching the
    /// stored pointer, and what the watch's own [`Registration`](crate::backend::Registration)
    /// consults in its `Drop` to skip unlinking from the freed signal list.
    /// The cell lives in this `Rc`-allocated struct, whose heap address never
    /// moves, so the raw pointer handed to the watch stays valid for the
    /// registration's whole life. Init `false` (no manager yet).
    pub(crate) security_context_manager_alive: std::cell::Cell<bool>,

    /// The security-context manager's `destroy` watch, linked at creation into
    /// the manager's `events.destroy`.
    ///
    /// Unlinked by its own callback (display teardown, while the manager
    /// memory is still valid) or by this runtime's drop while the manager
    /// still stands — never from freed memory, because the callback clears the
    /// liveness flag first and `Drop` skips the unlink once it reads false.
    /// `None` until
    /// [`create_security_context_manager`](Runtime::create_security_context_manager)
    /// runs, and again after the watch has fired.
    pub(crate) security_context_manager_destroy: RefCell<Option<crate::backend::Registration>>,

    /// The `wlr_fixes` global, once created — wlroots' core `wl_fixes`
    /// implementation (global/registry lifetime). `Option`, same rationale as
    /// the other manager globals.
    pub(crate) fixes: RefCell<Option<NonNull<sys::wlr_fixes>>>,

    /// The `zwlr_output_manager_v1` global, once created — lets a client
    /// (e.g. a display-settings app) enumerate output heads and request an
    /// atomic reconfiguration. `Option`, same rationale as the other manager
    /// globals: a consumer that never calls
    /// [`create_output_manager`](Runtime::create_output_manager) never
    /// advertises the global, and a second call would advertise a second one.
    pub(crate) output_manager: RefCell<Option<NonNull<sys::wlr_output_manager_v1>>>,

    /// The `zwlr_output_power_manager_v1` global, once created — lets a
    /// client (e.g. a screen locker or power daemon) request an output power
    /// mode. `Option`, same rationale as the other manager globals. Mode
    /// requests arrive on [`crate::OutputHandler::output_power_mode_requested`];
    /// acting on them is the compositor's call.
    pub(crate) power_manager: RefCell<Option<NonNull<sys::wlr_output_power_manager_v1>>>,

    /// The `wp_viewporter` global, once created — lets a client crop/scale
    /// its buffer via a viewport, applied by the scene at render time.
    /// `Option`, same rationale as the other manager globals.
    pub(crate) viewporter: RefCell<Option<NonNull<sys::wlr_viewporter>>>,

    /// The `wp_single_pixel_buffer_manager_v1` global, once created — lets a
    /// client create a cheap solid-colour buffer without a shm/dmabuf pool.
    /// `Option`, same rationale as the other manager globals.
    pub(crate) single_pixel_buffer_manager:
        RefCell<Option<NonNull<sys::wlr_single_pixel_buffer_manager_v1>>>,

    /// The `wp_content_type_manager_v1` global, once created — lets a client
    /// tag a surface's content type (video, game, ...) as hint metadata.
    /// `Option`, same rationale as the other manager globals.
    pub(crate) content_type_manager: RefCell<Option<NonNull<sys::wlr_content_type_manager_v1>>>,

    /// The `zxdg_output_manager_v1` global, once created — advertises
    /// read-only per-output logical geometry to clients (many panels and
    /// toolkits read this). `Option`, same rationale as the other manager
    /// globals.
    pub(crate) xdg_output_manager: RefCell<Option<NonNull<sys::wlr_xdg_output_manager_v1>>>,

    /// The `wp_fractional_scale_manager_v1` global, once created — lets a
    /// client learn its preferred fractional output scale so it can render a
    /// sharp buffer. `Option`, same rationale as the other manager globals.
    pub(crate) fractional_scale_manager:
        RefCell<Option<NonNull<sys::wlr_fractional_scale_manager_v1>>>,

    /// The `wp_presentation` global, once created — lets a client request
    /// presentation feedback (when its buffer was actually presented, and at
    /// what refresh). `Option`, same rationale as the other manager globals.
    pub(crate) presentation: RefCell<Option<NonNull<sys::wlr_presentation>>>,

    /// The `wlr_subcompositor` global this runtime created in
    /// [`Runtime::init_graphics`]. Display-owned like the compositor, so there
    /// is nothing this crate destroys — stored so the `wlr_subcompositor`
    /// type stays referenced by the safe crate (see `coverage/wrapped.toml`).
    /// `None` until graphics is initialised.
    pub(crate) subcompositor: RefCell<Option<NonNull<sys::wlr_subcompositor>>>,

    /// The `wlr_compositor` this runtime created in
    /// [`Runtime::init_graphics`]. Stored — unlike the renderer/allocator, kept
    /// inside [`Graphics`] — because `Runtime::create_xwayland` needs it after
    /// the fact, and [`Runtime::replace_renderer`] to give it the new renderer.
    /// `None` until graphics is initialised.
    pub(crate) compositor: RefCell<Option<NonNull<sys::wlr_compositor>>>,

    /// The `wlr_xwayland` manager, once created — advertises the X server and
    /// bridges X11 windows into the compositor. `Option`, same rationale as the
    /// other manager globals: a consumer that never calls
    /// [`Runtime::create_xwayland`] never starts Xwayland, and it is
    /// display/runtime-owned (no `Drop`, torn down with the display, matching
    /// the session-lock and idle managers).
    #[cfg(wlr_has_xwayland)]
    pub(crate) xwayland: RefCell<Option<NonNull<sys::wlr_xwayland>>>,

    /// Every live Xwayland surface (X11 window): the role object and its scene
    /// tree once associated. Mirrors [`toplevels`](RuntimeInner::toplevels) in
    /// shape and lifetime — populated by `backend.rs`'s `on_new_xwayland_surface`,
    /// the tree filled in on `associate` and cleared on `unassociate`, and the
    /// whole entry removed by `on_xwayland_surface_destroy` before wlroots frees
    /// the surface.
    ///
    /// Keyed by [`XwaylandSurfaceId`] rather than by a raw pointer for the same
    /// reason every by-id table here is: a raw pointer can alias a freed-then-
    /// reused object across a destroy, an id cannot.
    #[cfg(wlr_has_xwayland)]
    pub(crate) xwayland_surfaces: RefCell<HashMap<XwaylandSurfaceId, XwaylandSurfaceEntry>>,

    /// Whether the session is currently locked. **The security bit.** Set true
    /// the instant a locker takes a lock (`backend.rs`'s
    /// `take_session_lock`) and cleared **only** on a genuine unlock
    /// (`on_watched_session_unlock`) — a locker that dies without unlocking
    /// leaves this true (`on_watched_session_lock_destroy`), which is exactly
    /// what keeps the screen locked when the lock process crashes. Read by
    /// [`Runtime::is_session_locked`] and by every focus/hit-test entry point
    /// in this crate to refuse input to normal clients while locked. Init
    /// `false`.
    pub(crate) session_locked: std::cell::Cell<bool>,

    /// The active `wlr_session_lock_v1`, for as long as it lives: in the run
    /// that it was taken in, in later ones, and between them. `None` before any
    /// lock and between a lock dying and the next taking over — note
    /// [`session_locked`](RuntimeInner::session_locked) can be `true` while
    /// this is `None` (a locker died without unlocking; the session stays
    /// locked until a new locker unlocks). Set by `take_session_lock`,
    /// cleared by [`forget_session_lock`](RuntimeInner::forget_session_lock)
    /// alone: while it is `Some`, no other locker is let in.
    pub(crate) session_lock: RefCell<Option<SessionLockEntry>>,

    /// What the handler was last told of [`session_locked`]. A run that finds
    /// them to differ as it begins tells its own.
    ///
    /// [`session_locked`]: RuntimeInner::session_locked
    pub(crate) told_locked: std::cell::Cell<bool>,

    /// What the handler was last told of
    /// [`Runtime::session_lock_is_presented`].
    pub(crate) told_presented: std::cell::Cell<bool>,

    /// Whether a run takes the locks that clients ask for. The runtime itself
    /// has them wait when none is there.
    pub(crate) run_takes_locks: std::cell::Cell<bool>,

    /// The locks that were asked for while no run was there, in that order. The
    /// next one asks its handler about them. Each goes with its lock, by the
    /// runtime's own listener on its `destroy`.
    pub(crate) waiting_locks: RefCell<
        Vec<(
            NonNull<sys::wlr_session_lock_v1>,
            crate::backend::Registration,
        )>,
    >,

    /// The runtime's own listeners on the lock manager's `new_lock` and
    /// `destroy`.
    pub(crate) session_lock_manager_watch: RefCell<Option<[crate::backend::Registration; 2]>>,

    /// The client the user last did something in. See
    /// [`Runtime::focus_popup_keyboard`].
    pub(crate) last_input_client: RefCell<Option<InputClient>>,

    /// What had the keyboard, null for nothing, before the popups that took it
    /// since. Only to be compared with; forgotten when the surface goes.
    pub(crate) focus_before_popup: std::cell::Cell<Option<*mut sys::wlr_surface>>,

    /// Where a tablet tool was last, in the layout.
    pub(crate) tablet_tool_at: std::cell::Cell<Option<(f64, f64)>>,

    /// When clients were last told that somebody is there while the session is
    /// locked. `None` if the next input is to be told of at once.
    pub(crate) locked_activity_told: std::cell::Cell<Option<std::time::Instant>>,

    /// Whether a grab ended that the handler was not told of yet.
    pub(crate) grab_end_due: std::cell::Cell<bool>,

    /// The popups that were let have the grab that they asked for, which is not
    /// over. One that is gone may be left: only look up those on a grab, which
    /// are put in or taken out as they ask for it.
    pub(crate) popups_with_grab: RefCell<HashSet<NonNull<sys::wlr_xdg_popup>>>,

    /// When each gesture in progress was last heard of, by the indices in
    /// [`GesturePhase`].
    pub(crate) gestures: std::cell::Cell<[Option<u32>; 3]>,

    /// Whether `wlr_session_lock_v1_send_locked` has already been sent for the
    /// active lock. The protocol's `locked` event is sent exactly once per
    /// lock, only after every output has presented a frame of the locked scene;
    /// this guards that "once". Reset when a fresh lock is taken and when a
    /// lock is destroyed. Init `false`.
    pub(crate) session_locked_sent: std::cell::Cell<bool>,

    /// What each output that the locker shows on is covered with, the first that
    /// it asked for first. An entry is added by `follow_lock_surface`, and
    /// removed by its own watch **before** wlroots frees the surface and the
    /// tree with it, in a run or not. All go on unlock and on lock destroy. Kept
    /// in place by [`Runtime::arrange_lock_surfaces`].
    pub(crate) lock_surfaces: RefCell<Vec<LockSurfaceEntry>>,

    /// The runtime's own listeners on the output layout's `change` and
    /// `destroy`.
    pub(crate) output_layout_watch: RefCell<Option<[crate::backend::Registration; 2]>>,

    /// The children of the scene root that are hidden only because the session
    /// is locked. They are shown again when it is unlocked. Kept by
    /// [`Runtime::hide_desktop`].
    pub(crate) hidden_by_lock: RefCell<HashSet<NodeId>>,

    /// Every live toplevel: the role object, its scene tree, and the surface
    /// its id addon lives on.
    pub(crate) toplevels: RefCell<HashMap<ToplevelId, ToplevelEntry>>,

    /// Every live generic `wlr_surface` this crate has minted a [`SurfaceId`]
    /// for. Written by `backend.rs`'s `install_surface_listeners` at each
    /// announce site, purged synchronously by `on_surface_destroy_generic`
    /// (and by the xwayland dissociate path) before wlroots frees the surface,
    /// and cleared wholesale by [`Runtime::clear_surfaces`] when the `run_all`
    /// call that populated it returns — the identical two-level discipline
    /// `toplevels`/`popups` follow, and for the identical reason.
    pub(crate) surfaces: RefCell<HashMap<SurfaceId, SurfaceEntry>>,

    /// Every live popup: the role object, its scene subtree, and the parent it
    /// was announced under.
    ///
    /// Purged per-popup by [`Runtime::forget_popup`] (from
    /// `on_popup_destroy`, before wlroots frees the popup) and wholesale by
    /// [`Runtime::clear_popups`] when the `run_all` call that announced them
    /// returns — the identical two-level discipline `toplevels` has, and for
    /// the identical reason.
    pub(crate) popups: RefCell<HashMap<PopupId, PopupEntry>>,

    /// Every live decoration object, keyed by the toplevel it was created
    /// for. At most one entry per [`ToplevelId`] — a client can only ever
    /// hold one `zxdg_toplevel_decoration_v1` per toplevel, since wlroots
    /// itself refuses a second `get_toplevel_decoration` on the same
    /// surface.
    ///
    /// A decoration and its toplevel can die in either order (a decoration
    /// resource outlives its toplevel if the client destroys the toplevel
    /// first, and wlroots merely clears `decoration->toplevel` to null when
    /// that happens), so this table is purged from two independent places:
    /// [`Runtime::forget_decoration`], called when the decoration's own
    /// `destroy` fires, and [`Runtime::forget_toplevel`], which also drops
    /// any entry here for the toplevel it is forgetting.
    pub(crate) decorations: RefCell<HashMap<ToplevelId, DecorationEntry>>,

    /// The layer shell, once created. `Option` for the same reason
    /// `xdg_shell` is: a consumer that never calls
    /// [`Runtime::create_layer_shell`] never advertises
    /// `zwlr_layer_shell_v1`, and a second call would advertise a second
    /// one.
    pub(crate) layer_shell: RefCell<Option<NonNull<sys::wlr_layer_shell_v1>>>,

    /// Every live layer surface: the role object and the scene tree
    /// [`wlr_scene_layer_surface_v1_create`](sys::wlr_scene_layer_surface_v1_create)
    /// created for it. Mirrors `toplevels` in shape and in lifetime — purged
    /// synchronously by `backend.rs`'s `on_layer_surface_destroy` before
    /// wlroots frees the role object, and cleared wholesale by
    /// `LayerSurfaceTableGuard` when the `run_all` call that populated it
    /// returns, the same "an id is only good for the call that announced it"
    /// rule every other by-id table here follows.
    pub(crate) layer_surfaces: RefCell<HashMap<LayerSurfaceId, LayerSurfaceEntry>>,

    /// Layer-surface destroys asked for from inside a handler frame, whose
    /// wlroots destroy is deferred to the turn's drain.
    ///
    /// Freeing a layer surface runs the destroy emission while wlroots may
    /// still be walking that same surface (a `layer_surface_commit` handler
    /// asking to close the surface it was just handed, say), which is a
    /// use-after-free. So [`Runtime::destroy_layer_surface`] queues the id
    /// here when [`crate::dispatch::in_handler`] is set, and the queue drains
    /// with [`Runtime::drain_pending_foreign_toplevel_destroys`], at the same
    /// per-turn point and for the same reason: after every callback of the
    /// turn has returned, no emission is in flight.
    ///
    /// Ids, not raw pointers (unlike `pending_foreign_toplevel_destroys`):
    /// the drain re-resolves each one, so a surface that died on its own
    /// before the drain simply misses and is skipped. Nothing here can
    /// dangle, and there is nothing to leak when the runtime drops.
    pub(crate) pending_layer_destroys: RefCell<Vec<LayerSurfaceId>>,

    /// Reverse lookup for the scene hit test, which finds a `wlr_scene_tree`
    /// and has to name the toplevel it belongs to. Keyed by the tree pointer
    /// because that is what `wlr_scene_node_at` walks back to.
    ///
    /// Read by [`Runtime::toplevel_at`], the hit test that turns a
    /// `wlr_scene_node_at` result back into a `ToplevelId`, added in 0.20.4
    /// alongside seat and pointer input. Kept in step with `toplevels` since
    /// 0.20.2 — `record_toplevel`/`forget_toplevel`/`clear_toplevels` write
    /// both together — rather than added alongside the hit test itself, so a
    /// toplevel announced under 0.20.2 was already indexed by the time
    /// 0.20.4 started reading this table.
    pub(crate) tree_to_toplevel: RefCell<HashMap<usize, ToplevelId>>,

    /// The seat, once [`Runtime::create_seat`] has run. `None` for a
    /// consumer that only wants a scene and never takes input.
    pub(crate) seat: RefCell<Option<NonNull<sys::wlr_seat>>>,
    /// Keys that no client was told of yet.
    pub(crate) key_queue: RefCell<crate::key_queue::KeyQueue>,
    /// The cursor, created alongside the seat and attached to this runtime's
    /// output layout. `None` exactly when `seat` is.
    pub(crate) cursor: RefCell<Option<NonNull<sys::wlr_cursor>>>,
    /// Whether [`Runtime::create_seat`] found an output layout to attach the
    /// cursor to. wlroots asserts one wherever it moves or maps the cursor.
    pub(crate) cursor_has_layout: std::cell::Cell<bool>,
    /// Where the cursor was when its surface was last told where on it that is.
    pub(crate) cursor_told_at: std::cell::Cell<(f64, f64)>,
    /// The xcursor theme manager, created alongside the seat. `None` exactly
    /// when `seat` is.
    pub(crate) xcursor: RefCell<Option<NonNull<sys::wlr_xcursor_manager>>>,
    /// Whether [`Runtime::create_seat`] has already asked the xcursor
    /// manager to load its theme at the default scale — done once, lazily,
    /// on the first pointer event rather than eagerly in `create_seat`,
    /// since loading a theme touches the filesystem and a consumer that
    /// never gets a pointer device should not pay for it.
    pub(crate) cursor_image_loaded: std::cell::Cell<bool>,
    /// The shape a `cursor-shape-v1` client named through
    /// [`Runtime::set_cursor_shape`], and which
    /// [`Runtime::ensure_cursor_image`] must therefore *not* stomp back to
    /// `left_ptr` on the next pointer motion. `None` means "no shape is
    /// named" — the default `left_ptr` image — which is both the initial
    /// state and what a pointer-focus change resets to (see `backend.rs`'s
    /// `on_pointer_focus_change`).
    pub(crate) named_cursor: std::cell::Cell<Option<CursorShape>>,
    /// What was last handed to `wlr_cursor_set_xcursor`, in the same
    /// encoding as `named_cursor` (`Some(None)` = the default `left_ptr`).
    /// The outer `None` means nothing has been applied yet, so the very
    /// first call always reaches wlroots. Purely an FFI short-circuit:
    /// wlroots' own `wlr_cursor_set_xcursor` already early-returns on an
    /// unchanged manager+name pair, so this only saves the call itself —
    /// but it is also what makes "the image was not stomped" observable to
    /// this crate's own tests.
    pub(crate) applied_cursor: std::cell::Cell<Option<Option<CursorShape>>>,

    /// This runtime's `wlr_cursor`, recorded by [`Runtime::create_seat`]
    /// keyed by the cursor's own address (which [`CursorId`] wraps
    /// directly) and evicted by `backend.rs`'s `on_seat_destroy`. At most
    /// one entry: exactly one cursor exists per runtime. Empty before the
    /// seat exists, which is what makes [`Runtime::cursor_state`] and
    /// [`Runtime::try_cursor`] miss with `None` there.
    pub(crate) cursors: RefCell<HashMap<usize, CursorEntry>>,

    /// The output [`Runtime::map_cursor_to_output`] last mapped the cursor
    /// to, or `None` for the whole layout (the initial state, and what a
    /// region map leaves alone — output and region mappings are recorded
    /// independently, as wlroots keeps them). Cleared when the mapped
    /// output is destroyed and with the cursor itself, so
    /// [`CursorState::mapped_output`] never names a dead output.
    pub(crate) cursor_mapped_output: RefCell<Option<OutputId>>,

    /// The layout region [`Runtime::map_cursor_to_region`] last mapped the
    /// cursor to, or `None` for unconstrained (the initial state).
    pub(crate) cursor_mapped_region: RefCell<Option<Box2D>>,

    /// What image the cursor is showing; see [`CursorImage`]. `Hidden`
    /// until [`Runtime::ensure_cursor_image`] applies the theme image
    /// through `apply_cursor` — the single funnel that also records here,
    /// so the snapshot cannot drift from what was last handed to wlroots.
    pub(crate) cursor_image: std::cell::Cell<CursorImage>,

    /// The hotspot of the current buffer/surface attachment in logical
    /// pixels; `(0, 0)` for `Hidden`/`Xcursor`. Recorded alongside
    /// [`cursor_image`](RuntimeInner::cursor_image) when an attachment
    /// carrying a hotspot is applied (the buffer/surface setters land with
    /// the consumer wiring).
    pub(crate) cursor_hotspot: std::cell::Cell<(i32, i32)>,

    /// Every theme [`Runtime::load_xcursor_theme`] loaded, keyed by the
    /// theme's own address (which [`XcursorManagerId`] wraps directly).
    /// Owned by this runtime and released only by
    /// [`Runtime::destroy_xcursor_theme`] — a theme exposes no destroy
    /// signal, so this table has no listener; see [`XcursorThemeEntry`].
    pub(crate) xcursor_themes: RefCell<HashMap<usize, XcursorThemeEntry>>,

    /// Every live keyboard the backend has announced, so capabilities can be
    /// recomputed as devices arrive and leave.
    ///
    /// Its length, read by [`Runtime::has_keyboard`], decides whether the seat
    /// should advertise the keyboard capability, and without a seat the first
    /// that is still watched answers [`Runtime::keyboard_state`]. Pruned by
    /// `backend.rs`'s
    /// `on_input_destroy` — the same per-device destroy watch that unlinks
    /// the keyboard's `key`/`modifiers` listeners before wlroots' own
    /// `wlr_keyboard_finish` asserts they are gone — so this never carries a
    /// stale entry in the run that announced it; after that run, nothing says
    /// when the device goes, and the entry is only counted.
    pub(crate) keyboards: RefCell<Vec<KeyboardEntry>>,

    /// Every live pointer the backend has announced. Same shape and same
    /// pruning as `keyboards`, for [`Runtime::has_pointer`].
    pub(crate) pointers: RefCell<Vec<NonNull<sys::wlr_pointer>>>,

    /// Every live touch device the backend has announced. Same shape and
    /// same pruning as `pointers`, for [`Runtime::has_touch`] — which feeds
    /// both the seat-capability recompute (`backend.rs`'s
    /// `update_seat_capabilities`) and [`Runtime::touch_state`]'s gate.
    pub(crate) touches: RefCell<Vec<NonNull<sys::wlr_touch>>>,

    /// Every live switch device the backend has announced. Same shape and
    /// same pruning as `touches`, for [`Runtime::has_switch`] — which gates
    /// [`Runtime::switch_state`]. Switches carry no seat capability, so
    /// unlike `touches` this feeds no capability recompute.
    pub(crate) switches: RefCell<Vec<NonNull<sys::wlr_switch>>>,

    /// The last switch toggle the backend observed, as `(type, on)`. A
    /// `wlr_switch` retains no state — the toggle event carries it — so the
    /// backend records each toggle here for [`Runtime::switch_state`] to
    /// report. `None` until the first toggle; never cleared (a destroyed
    /// switch drops the whole snapshot through [`Runtime::has_switch`],
    /// not by clearing this).
    pub(crate) last_switch: std::cell::Cell<Option<(crate::seat::SwitchType, bool)>>,

    /// Every live `wlr_keyboard_group` this runtime tracks, keyed by the
    /// group's own address — the identity `create_keyboard_group` minted it
    /// under, so lookup is a membership check, not a search. Empty until a
    /// group is created; evicted only by an explicit
    /// [`Runtime::destroy_keyboard_group`] (the group exposes no public
    /// per-object destroy signal to listen on), never by a listener.
    pub(crate) keyboard_groups: RefCell<HashMap<usize, KeyboardGroupEntry>>,

    /// The `zwp_keyboard_shortcuts_inhibit_manager_v1` global, once created —
    /// lets a client ask that the compositor not handle its own shortcuts
    /// while a surface has focus. `Option` for the same reason
    /// `xdg_shell` is: a consumer that never calls
    /// [`Runtime::create_shortcuts_inhibit_manager`] never advertises the
    /// global.
    pub(crate) shortcuts_inhibit_manager:
        RefCell<Option<NonNull<sys::wlr_keyboard_shortcuts_inhibit_manager_v1>>>,

    /// Every live `wlr_keyboard_shortcuts_inhibitor_v1` this runtime tracks,
    /// keyed by the inhibitor's destroy-listener address (the same discipline
    /// as `keyboard_groups` and `text_inputs`). Empty until an inhibitor is
    /// created; pruned via listener address (FIX-3).
    pub(crate) shortcuts_inhibitors: RefCell<HashMap<usize, ShortcutsInhibitorEntry>>,

    /// The `zwp_tablet_manager_v2` global, once created — bridges tablet
    /// tools and pads to the compositor. `Option` for the same reason as the
    /// other manager globals.
    pub(crate) tablet_manager: RefCell<Option<NonNull<sys::wlr_tablet_manager_v2>>>,

    /// Every hardware tablet tool announced via a tablet device's
    /// `proximity`/`axis`/`tip`/`button` signals, keyed by the hardware
    /// tool's own address (which [`TabletToolId`] wraps directly). The entry
    /// names the tablet device that announced it, for the device-destroy
    /// sweep — hardware tools live and die with their device, so the sweep
    /// in [`Runtime::forget_tablet_tools_for_tablet`] evicts them
    /// synchronously and no entry outlives its tool.
    pub(crate) tablet_tools: RefCell<HashMap<usize, TabletToolEntry>>,

    /// Every hardware tablet pad announced as an input device, keyed by its
    /// address (which [`TabletPadId`] wraps directly). The pad *is* its
    /// device, so the device-destroy handler recovers the key from the
    /// device pointer itself. The payload records whether the client-facing
    /// v2 pad was created, so [`Runtime::ensure_tablet_pad`] re-attempts a
    /// skipped creation once the manager and seat exist.
    pub(crate) tablet_pads: RefCell<HashMap<usize, TabletPadEntry>>,

    /// Test-only: whether [`Runtime::enable_test_touch`] has been called.
    /// There is no touch input device and never will be one recorded here —
    /// unlike `keyboards`/`pointers`, this is not counting anything real, it
    /// is a standing request that `backend.rs`'s `update_seat_capabilities`
    /// OR the touch bit into every capability recompute it does from now on,
    /// so the bit survives a keyboard or pointer later being hot-plugged or
    /// unplugged instead of being clobbered by the next recompute. Default
    /// `false`, so a consumer that never calls `enable_test_touch` gets
    /// byte-identical capability behaviour to a build without this field.
    pub(crate) test_touch_enabled: std::cell::Cell<bool>,

    /// Every output this run has announced, so a by-id mutator
    /// ([`Runtime::output_layout_box`], [`Runtime::set_output_position`])
    /// can resolve an [`OutputId`] back to the `*mut wlr_output` it names.
    ///
    /// Mirrors `toplevels` exactly, including its lifetime: recorded by
    /// `backend.rs`'s `on_new_output` before the handler is told, purged
    /// synchronously by `on_output_destroy` before wlroots frees the
    /// output, and cleared wholesale when the `run_all` call that populated
    /// it returns (`OutputTableGuard`, the same "per-run, not per-`Runtime`"
    /// rule `ToplevelTableGuard` enforces — see that guard's own doc). An
    /// `OutputId` kept past that point reports `None` here rather than
    /// resolving to a pointer wlroots may have already reused or freed.
    pub(crate) outputs: RefCell<HashMap<OutputId, NonNull<sys::wlr_output>>>,

    /// The outputs that [`Runtime::remove_from_layout`] took out of the layout,
    /// and where output manager clients are told that they are.
    out_of_layout: RefCell<HashMap<OutputId, (i32, i32)>>,

    /// The drag icon's scene tree, while a drag with a visible icon is in
    /// progress — the tree `wlr_scene_drag_icon_create` returns from
    /// `backend.rs`'s `on_start_drag`. `None` when no drag is active, or the
    /// active drag carries no icon (`on_start_drag` returns early on a null
    /// icon without ever populating this).
    ///
    /// Contrary to what an earlier revision of this doc claimed, upstream
    /// `wlr_scene_drag_icon` does **not** self-track the pointer/touch
    /// position — its only reposition listener fires on the icon surface's
    /// own buffer-commit deltas, never on cursor motion (verified against
    /// wlroots 0.20.2's own C source). So this crate's own motion handlers
    /// write to the tree's position on every motion — see
    /// [`Runtime::reposition_drag_icon`] and its callers — and this cell is
    /// what makes that possible: it exists both so those handlers have
    /// something to reposition and so [`Runtime::drag_icon_position`] can
    /// read the result back for observability (chiefly tests asserting the
    /// icon renders and follows the input).
    ///
    /// Cleared back to `None` by the per-drag-icon destroy listener
    /// `on_start_drag` registers on `(*(*drag).icon).events.destroy` — see
    /// that function's own doc for why the *icon's* destroy, not the drag's,
    /// is the listener that has to run here. That listener is the only thing
    /// standing between this cell and a dangling pointer: the scene tree is
    /// owned by wlroots and freed when the icon is destroyed, so a stale
    /// `Some` here past that point would be a use-after-free waiting to
    /// happen on the next read. See [`Runtime::drag_icon_position`]'s SAFETY
    /// comment for the full argument.
    pub(crate) drag_icon_tree: RefCell<Option<NonNull<sys::wlr_scene_tree>>>,

    /// The `wl_display` [`Runtime::init_graphics`] was given, as a `usize`
    /// — `0` before `init_graphics` has run. See `Runtime`'s own doc for
    /// the obligation this exists to catch a violation of: every clone of
    /// this handle must not outlive the `Display` it was initialised
    /// against, since wlroots frees the output layout (and the scene-output
    /// layout attached to it) when that display dies, and the graphics
    /// mutators dereference a pointer that shares the layout's lifetime.
    ///
    /// Read, not just written, at four sites — deliberately not *every*
    /// graphics mutator:
    ///
    /// - [`Backend::run_all`](crate::Backend::run_all), at entry, compares
    ///   this against the `Display` it is about to drive (its authoritative
    ///   argument, so the comparison is direct, not via
    ///   [`current_display`](crate::dispatch::current_display)). This is the
    ///   listener-linking choke point: a `run_all` for the wrong `Display`
    ///   would link the cached shell/decoration/layer-shell listeners into a
    ///   freed display's `wl_list`s.
    /// - [`Runtime::add_rect`], [`Runtime::add_rect_in_band`] and
    ///   [`Runtime::commit_output`] each `debug_assert_eq!` this against
    ///   [`current_display`](crate::dispatch::current_display) — the
    ///   `wl_display` [`Backend::run_all`](crate::Backend::run_all) is
    ///   *currently* driving on this thread, pinned for the call's duration
    ///   by [`crate::dispatch::DisplayPinGuard`]. A `0` there means "no live
    ///   `run_all` to compare against", and is skipped rather than treated as
    ///   agreement.
    ///
    /// A mismatch at any of them means this `Runtime` clone is being driven by
    /// a `run_all` call for a *different* `Display` than the one it was
    /// initialised against — exactly the misuse this field exists to catch.
    /// These four are the choke points where such a reuse first becomes
    /// observable: `run_all` is where the freed-display listeners would be
    /// linked, and `add_rect`/`add_rect_in_band`/`commit_output` are the
    /// per-run graphics calls a scene is first established through. Every
    /// other graphics mutator (`init_output`, the `add_*_in_toplevel`
    /// helpers, the `set_rect_*`/`set_buffer_*` setters) runs only *after*
    /// one of these has already fired for the same run, so it would catch the
    /// identical mismatch a beat later and no earlier — the check is not
    /// duplicated onto them to avoid that redundancy, not because they are
    /// exempt from the invariant.
    ///
    /// `debug_assert_eq!` rather than a real check: this is a bug detector for
    /// a mistake nothing here can recover from cleanly (the layout may already
    /// be freed), not a recoverable error a release build should pay to guard
    /// — see each assert site's own comment. Because it fires from inside
    /// handler callbacks, which this crate reaches across `extern "C"` frames,
    /// a tripped assertion unwinds into a C frame and so (Rust 1.81+) is
    /// turned into a process **abort**, not a catchable unwind — it terminates
    /// the compositor rather than propagating. One accepted blind spot: the
    /// comparison is of `wl_display` addresses as `usize`, so a `Display`
    /// freed and a new one allocated at the very same address would compare
    /// equal and pass falsely (ABA) — tolerable for a debug-only detector that
    /// makes no safety guarantee a release build relies on.
    pub(crate) pinned_display: std::cell::Cell<usize>,
}

#[derive(Clone, Copy)]
pub(crate) struct ToplevelEntry {
    pub(crate) raw: NonNull<sys::wlr_xdg_toplevel>,
    pub(crate) tree: NonNull<sys::wlr_scene_tree>,
}

/// One live generic `wlr_surface` as this crate tracks it: the raw pointer its
/// [`SurfaceId`] resolves to.
///
/// Deliberately minimal. Unlike [`ToplevelEntry`] it owns no scene tree and
/// carries no role: a surface's role object (if any) is tracked by its own
/// table, and this is the fallback identity for every surface — a plain
/// subsurface, or a role surface viewed through the generic API.
#[derive(Clone, Copy)]
pub(crate) struct SurfaceEntry {
    pub(crate) raw: NonNull<sys::wlr_surface>,
}

/// One live Xwayland surface (X11 window) as this crate tracks it.
///
/// `tree` is `None` until the surface associates a `wlr_surface` — an X11
/// window exists before it has content — and returns to `None` on unassociate.
/// Like [`crate::runtime::LockSurfaceEntry`]'s tree, it is created by
/// `wlr_scene_subsurface_tree_create` and **never destroyed by this crate**:
/// wlroots owns the subsurface tree and frees it together with the `wlr_surface`
/// it was built from, so the crate only ever stores and drops the pointer.
#[cfg(wlr_has_xwayland)]
pub(crate) struct XwaylandSurfaceEntry {
    pub(crate) raw: NonNull<sys::wlr_xwayland_surface>,
    /// The scene tree the surface renders through while associated. Read by
    /// [`Runtime::set_xwayland_surface_position`]/`_visible`/`raise_xwayland_surface`
    /// to move, hide or restack what is drawn, but never freed here — wlroots
    /// owns the subsurface tree and frees it together with the `wlr_surface`.
    pub(crate) tree: std::cell::Cell<Option<NonNull<sys::wlr_scene_tree>>>,
}

/// How far an output has got with showing the locked session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LockedFrame {
    /// The last frame that it was given may show the desktop.
    Missing,
    /// It was given frames of the locked scene only since the commit of this
    /// number, of which none was reported as presented yet.
    Committed(u32),
    /// One of them was on the screen, and no other frame was given since.
    Presented,
}

/// An output that was announced to this runtime and is live.
pub(crate) struct KnownOutput {
    /// Its `destroy`, `commit` and `present`. The runtime's, not a run's.
    watch: [crate::backend::Registration; 3],
    frame: std::cell::Cell<LockedFrame>,
    /// Has it asked for another frame, while the session is locked and it has
    /// not presented one of that.
    retry: std::cell::OnceCell<LoopTimer>,
}

/// How often clients are told at most that somebody is there while the session is
/// locked: too seldom to tell of the keys of a password.
const LOCKED_ACTIVITY: std::time::Duration = std::time::Duration::from_secs(5);

/// How long to wait for a frame of the locked scene to be presented before
/// asking for another one, in milliseconds.
const LOCKED_FRAME_RETRY: std::ffi::c_int = 100;

/// A timer on an event loop, for something that ends before the loop does.
pub(crate) struct LoopTimer(NonNull<sys::wayland_sys::server::wl_event_source>);

impl LoopTimer {
    /// `None` without a loop, or without memory.
    ///
    /// # Safety
    ///
    /// `event_loop` must be null or live, for as long as the timer is, and
    /// `overdue` sound to call with `inner` until then.
    pub(crate) unsafe fn new(
        event_loop: *mut sys::wayland_sys::server::wl_event_loop,
        overdue: unsafe extern "C" fn(*mut std::ffi::c_void) -> std::ffi::c_int,
        inner: *const RuntimeInner,
    ) -> Option<Self> {
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;
        if event_loop.is_null() {
            return None;
        }
        // SAFETY: the caller guarantees the loop.
        let source = unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_event_loop_add_timer,
                event_loop,
                overdue,
                inner.cast_mut().cast()
            )
        };
        NonNull::new(source).map(Self)
    }

    /// Have it call once, in so many milliseconds. Never for 0.
    pub(crate) fn arm(&self, milliseconds: std::ffi::c_int) {
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;
        // SAFETY: the source is live until `self` is dropped.
        unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_event_source_timer_update,
                self.0.as_ptr(),
                milliseconds
            );
        }
    }
}

impl Drop for LoopTimer {
    fn drop(&mut self) {
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;
        // SAFETY: this is the one removal, and the loop is live: see the type.
        unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_event_source_remove,
                self.0.as_ptr()
            );
        }
    }
}

unsafe extern "C" fn on_locked_frame_overdue(inner: *mut std::ffi::c_void) -> std::ffi::c_int {
    // SAFETY: the timer is owned by this runtime, which so is live.
    unsafe { Runtime::from_inner(inner.cast()) }.ask_for_locked_frames();
    0
}

/// One lock surface, and so the output that it covers. See
/// [`RuntimeInner::lock_surfaces`].
pub(crate) struct LockSurfaceEntry {
    pub(crate) raw: NonNull<sys::wlr_session_lock_surface_v1>,
    pub(crate) output: NonNull<sys::wlr_output>,
    pub(crate) surface: NonNull<sys::wlr_surface>,
    /// What it is shown with, a child of [`Band::Lock`]. wlroots owns it, and
    /// frees it together with the surface.
    pub(crate) tree: NonNull<sys::wlr_scene_tree>,
    /// The size it was last asked to have.
    pub(crate) asked: std::cell::Cell<Option<(i32, i32)>>,
    /// Where it is in the layout, if its output is there.
    pub(crate) at: std::cell::Cell<Option<sys::wlr_box>>,
    /// Removes this entry when the lock surface goes. The runtime's, not a
    /// run's.
    pub(crate) watch: crate::backend::Registration,
}

/// The session lock that is held, and what tells of its end. The listeners are
/// the runtime's and not a run's, as whether the session is locked is.
pub(crate) struct SessionLockEntry {
    raw: NonNull<sys::wlr_session_lock_v1>,
    /// Its `unlock` and its `destroy`.
    _watch: [crate::backend::Registration; 2],
}

/// One of the popups on a seat's popup grab.
struct PopupOnGrab {
    raw: NonNull<sys::wlr_xdg_popup>,
    /// Whether the grab that it asked for was denied, or is over.
    over: bool,
}

impl PopupOnGrab {
    /// # Safety
    ///
    /// The popup must be live.
    unsafe fn client(&self) -> *mut sys::wl_client {
        // SAFETY: a live popup has a live `base`, and that a surface.
        unsafe { Runtime::surface_client((*(*self.raw.as_ptr()).base).surface) }
    }
}

/// A live layer surface: the role object, the scene tree
/// `wlr_scene_layer_surface_v1_create` created for it, and any configure
/// size waiting for this surface's initial commit to become safe to send.
///
/// One live popup as this crate tracks it.
///
/// Not `Copy`, unlike [`ToplevelEntry`]: `configured` is a `Cell`, and `Cell` is
/// never `Copy` regardless of what it holds. Every accessor that needs `raw` or
/// `tree` outside a held borrow copies just that field out —
/// [`Runtime::popup_raw`]/[`Runtime::popup_tree`] — the same narrowing
/// `LayerSurfaceEntry`'s accessors do for the identical reason.
///
/// `tree` is the subtree `wlr_scene_xdg_surface_create` built **under the
/// parent's tree**, which is what makes a popup stack with its parent for free
/// and what makes `leaf_surface_at` resolve clicks on it — including the
/// session-lock isolation gate — without a line of new code. It is stored and
/// dropped, **never destroyed**: wlroots frees a tree's children recursively
/// with the tree, so destroying a child of a dying parent is a double free (see
/// [`Runtime::forget_toplevel`]'s own comment).
pub(crate) struct PopupEntry {
    pub(crate) raw: NonNull<sys::wlr_xdg_popup>,
    pub(crate) tree: NonNull<sys::wlr_scene_tree>,
    /// The parent recorded at announcement time. A layer popup's
    /// `(*popup).parent` is NULL then, so this is the only place the answer
    /// exists — see [`PopupParent`]'s own doc.
    pub(crate) parent: PopupParent,
    /// Whether [`Runtime::configure_popup`] has ever sent a configure for this
    /// popup. Read by nothing in P1's own logic; it is the flag a compositor's
    /// reactive-reposition pass needs to tell "never placed" from "placed and
    /// due a re-place", and it is cheaper to record here, at the one site that
    /// knows, than to reconstruct downstream.
    pub(crate) configured: std::cell::Cell<bool>,
}

/// Not `Copy`, unlike [`ToplevelEntry`]: `staged_configure` is a `Cell`, and
/// `Cell` is never `Copy` regardless of what it holds. Every accessor that
/// needs to read `raw`/`scene_tree` outside a held borrow copies just that
/// field out — `layer_surface_ptr`/`layer_surface_scene_ptr` — the same
/// narrowing [`crate::decoration::DecorationEntry`]'s own accessors do for
/// the identical reason.
pub(crate) struct LayerSurfaceEntry {
    pub(crate) raw: NonNull<sys::wlr_layer_surface_v1>,
    pub(crate) scene_tree: NonNull<sys::wlr_scene_tree>,

    /// The `wlr_scene_layer_surface_v1` helper `scene_tree` belongs to.
    ///
    /// Kept alongside the tree rather than recovered from it: the tree is the
    /// helper's first field, so a `container_of` cast would work today, but it
    /// would be an unchecked layout assumption about a struct this crate does
    /// not own for the sake of eight bytes. wlroots frees this together with
    /// the layer surface, so it is live for exactly as long as the entry is.
    /// [`Runtime::configure_scene_layer_surface`] is what needs it.
    pub(crate) scene: NonNull<sys::wlr_scene_layer_surface_v1>,

    /// A size [`Runtime::configure_layer_surface`] recorded instead of
    /// sending, because the surface was not yet initialized when the call
    /// was made. See `layer.rs`'s own module doc for the full argument, and
    /// `backend.rs`'s `on_layer_surface_commit` for where this is taken and
    /// actually sent.
    pub(crate) staged_configure: std::cell::Cell<Option<(u32, u32)>>,

    /// The band [`scene_tree`](LayerSurfaceEntry::scene_tree) is currently
    /// parented under — set at creation to the layer the client asked for,
    /// and updated by [`Runtime::reparent_layer_surface_if_changed`]
    /// whenever a later commit reports a different
    /// [`Layer`](crate::Layer). This is what lets that method tell "the
    /// client changed layers" apart from "the client committed again with
    /// the same layer it already had", so an unchanged layer never pays for
    /// a `wlr_scene_node_reparent` call it does not need.
    pub(crate) band: std::cell::Cell<Layer>,
}

/// A named scene band a rect (or, in principle, anything else this crate
/// later parents by band) can live in — the same six stacking bands
/// `Graphics` creates, plus [`Band::Toplevel`] for the band every
/// toplevel's own tree lives in.
///
/// Deliberately **not** [`Layer`]: `Layer` is the public four-variant
/// protocol vocabulary a layer-shell client speaks
/// (`Background`/`Bottom`/`Top`/`Overlay`, `layer.rs`'s own type), and
/// reusing it here would either strand `Band::Toplevel` outside that
/// vocabulary or force a fifth variant onto a type whose four variants are
/// already frozen as of 0.20.x's layer-shell surface. `Band` is a new,
/// separate enum instead, covering exactly the six bands
/// [`Runtime::add_rect_in_band`] can target — [`Band::Lock`] included.
///
/// That Lock is targetable is deliberate: a compositor can draw something of
/// its own there, a clock under the lock surfaces say, and it is the only band
/// that is shown while the session is locked.
///
/// It is not a way past the lock either: this API is compositor-facing and
/// no client can reach it. The boundary the lock defends is
/// compositor-vs-client, and a compositor drawing into its own lock band is
/// its own business.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Band {
    /// Beneath everything — `Graphics::background_band`.
    Background,
    /// Above `Background`, beneath every toplevel — `Graphics::bottom_band`.
    Bottom,
    /// Where every toplevel's own tree lives — `Graphics::toplevel_band`.
    Toplevel,
    /// Above every toplevel, beneath `Overlay` — `Graphics::top_band`.
    Top,
    /// Above everything except `Lock` — `Graphics::overlay_band`.
    Overlay,
    /// Above `Overlay` — the session-lock band, which lock surfaces render in.
    /// Nothing else of the scene is shown while the session is locked.
    /// `Graphics::lock_band`.
    Lock,
}

/// Which scene tree a [`RectEntry`] is parented into, and so how (or
/// whether) it is purged when something else dies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RectParent {
    /// A root rect [`Runtime::add_rect`] created, parented into the scene's
    /// root tree. Outlives every toplevel; only [`Runtime::remove_rect`] or
    /// tearing down the whole scene destroys it.
    Root,
    /// A rect [`Runtime::add_rect_in_toplevel`] created, parented into that
    /// toplevel's own scene tree. Destroyed automatically when the
    /// toplevel is — see [`Runtime::forget_toplevel`] and
    /// [`Runtime::clear_toplevels`], which purge (without destroying) the
    /// table row for one of these, since wlroots is about to (or already
    /// did) free the node itself as part of freeing the toplevel's tree
    /// recursively.
    Toplevel(ToplevelId),
    /// A rect [`Runtime::add_rect_in_band`] created, parented into the
    /// named band's tree — a sibling of every toplevel/layer-surface tree
    /// in that band, not a descendant of any single one of them. Like
    /// `Root`, a band rect is never purged by a toplevel's death (a band
    /// outlives every toplevel that ever lived in it); only
    /// [`Runtime::remove_rect`] or tearing down the scene destroys it.
    Band(Band),
}

/// A live scene rect: the node wlroots created for it, and which tree it is
/// parented into.
#[derive(Clone, Copy)]
pub(crate) struct RectEntry {
    pub(crate) raw: NonNull<sys::wlr_scene_rect>,
    /// See [`RectParent`]. Read by [`Runtime::forget_toplevel`] and
    /// [`Runtime::clear_toplevels`] to purge every rect that dies along
    /// with a destroyed toplevel's tree, without double-destroying the
    /// node wlroots is about to free recursively — and, symmetrically, to
    /// leave `Root`/`Band` rects alone, since neither dies with any
    /// toplevel.
    pub(crate) parent: RectParent,
}

/// A live RGBA pixel-buffer scene node: the node wlroots created for it, and
/// which toplevel (if any) it is parented into.
///
/// Mirrors [`RectEntry`] exactly, including the parent tracking and its
/// purge rules: see [`Runtime::forget_toplevel`] and
/// [`Runtime::clear_toplevels`], both of which purge buffer entries
/// alongside rect entries, without destroying the node — wlroots already
/// destroys it recursively as part of freeing the parent tree.
pub(crate) struct BufferEntry {
    pub(crate) node: NonNull<sys::wlr_scene_buffer>,
    /// `Some(id)` for a buffer [`Runtime::add_buffer_in_toplevel`] created,
    /// parented into that toplevel's own scene tree. `None` for a root
    /// buffer [`Runtime::add_buffer`] created, parented into the scene's
    /// root tree instead.
    pub(crate) parent: Option<ToplevelId>,
    /// The pixels, for [`Runtime::replace_renderer`]: once uploaded, the scene
    /// has no further use for them. `None` only if there are none.
    pub(crate) pixels: Option<PixelLock>,
}

/// The live run's ability to watch a scene buffer node for this runtime.
///
/// The five signals a `wlr_scene_buffer` emits go to a **handler**, so the
/// listeners that carry them must belong to a
/// [`Backend::run_all`](crate::Backend::run_all) call — that is where the
/// `&mut S` and the delivery function live. But the *nodes* belong to the
/// runtime, and so does the by-id API a consumer uses to ask for one to be
/// watched. This is the join: `run_all` plants its own erased `Session`
/// pointer and three functions instantiated at its own `S`, and
/// [`Runtime::observe_scene_buffer`] calls through them.
///
/// `Copy`, so reading it out of the `Cell` leaves the `Cell` populated — the
/// hook must survive the call that used it.
#[derive(Clone, Copy)]
pub(crate) struct SceneObserver {
    /// An erased `*const Session<'_, S>`, valid for exactly as long as this
    /// value is installed. `run_inner`'s guard is what makes that true.
    pub(crate) session: *const (),
    /// Links the six listeners, or does nothing if they are already linked.
    ///
    /// # Safety
    ///
    /// The caller must pass `session` verbatim and a live `wlr_scene_buffer`
    /// whose node carries the given [`NodeId`].
    pub(crate) watch: unsafe fn(*const (), NodeId, *mut sys::wlr_scene_buffer),
    /// Unlinks them again. `# Safety`: `session` must be passed verbatim.
    pub(crate) unwatch: unsafe fn(*const (), NodeId),
    /// Whether they are linked. `# Safety`: as for `unwatch`.
    pub(crate) is_watching: unsafe fn(*const (), NodeId) -> bool,
}

/// Where a tracked scene node came from, and therefore what may be done to it.
///
/// See [`crate::scene`]'s module docs for the argument; this is that
/// three-way split as a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeOrigin {
    /// Created through this crate's own node or rect/buffer API. Fully
    /// mutable.
    Owned,
    /// The scene root or one of the six bands. Readable, and
    /// [`Runtime::set_node_enabled`] works; nothing may destroy, restack or
    /// reparent one.
    Protected,
    /// A node wlroots or another part of this crate owns, which got an id
    /// because something observed it. Read-only through the node API.
    Foreign,
}

/// A scene node this runtime has an id for.
///
/// Not `Copy`: `alive` is an [`Rc`] shared with the node's own addon payload,
/// which clears it from wlroots' destroy hook. That flag, not this row, is the
/// authority on whether `raw` still points at anything — the row's removal is
/// best-effort (see [`crate::scene::NodePurge`]'s `Drop`).
#[derive(Clone)]
pub(crate) struct NodeEntry {
    pub(crate) raw: NonNull<sys::wlr_scene_node>,
    pub(crate) origin: NodeOrigin,
    pub(crate) alive: Rc<std::cell::Cell<bool>>,
}

/// A callback for the renderer's `lost` signal, and the session it is for.
pub(crate) type LostDelivery = (sys::wl_notify_func_t, *const ());

/// The scene graph, output layout, renderer and allocator — everything
/// [`Runtime::init_graphics`] creates in one call and every later graphics
/// operation reads.
///
/// No `Drop`, but not for one uniform reason — each field's real fate
/// differs:
///
/// - `layout` is destroyed *by wlroots* when the display dies:
///   `wlr_output_layout_create` registers its own destroy listener on the
///   display it is given (confirmed empirically — see the comment on the
///   call in [`Runtime::init_graphics`] explaining why `display`, not null,
///   is passed). `wlr_scene_attach_output_layout`'s own doc says
///   `scene_layout` is destroyed along with whichever of `scene` or
///   `layout` dies first, so it goes with `layout` here. This is exactly
///   why [`Runtime`] must not outlive the [`Display`](crate::Display) it
///   was initialised against (see `Runtime`'s own doc): once the display
///   drops, `layout` and `scene_layout` are already freed, and every
///   pointer this struct holds to them is dangling.
/// - `renderer` and `allocator` can be replaced, by
///   [`Runtime::replace_renderer`], which does destroy the old ones.
/// - `scene`, `renderer` and `allocator` are **not** torn down by anything
///   in wlroots. `wlr_renderer_destroy`/`wlr_allocator_destroy` exist and a
///   well-behaved compositor calls them on shutdown (tinywl does); a scene
///   is torn down with `wlr_scene_node_destroy` on its root node, not
///   automatically. This crate leaks all three for the process's life
///   instead — deliberately, not by oversight: there is exactly one
///   `Runtime` per process, modelling one compositor's whole-process state,
///   so the OS reclaims the leak at exit exactly as a `Drop` run a moment
///   earlier would have. A future `Drop` impl, should the crate grow
///   support for a `Runtime` that does not simply outlive its process,
///   would need to call `wlr_renderer_destroy`, `wlr_allocator_destroy` and
///   `wlr_scene_node_destroy` on the scene's root node — and *not* touch
///   `layout`, which wlroots may already have freed by then.
pub(crate) struct Graphics {
    pub(crate) scene: NonNull<sys::wlr_scene>,
    pub(crate) layout: NonNull<sys::wlr_output_layout>,
    pub(crate) scene_layout: NonNull<sys::wlr_scene_output_layout>,
    pub(crate) renderer: NonNull<sys::wlr_renderer>,
    pub(crate) allocator: NonNull<sys::wlr_allocator>,
    /// What to make another renderer for.
    pub(crate) backend: GraphicsBackend,

    /// The six stacking bands, direct children of `scene.tree` (the scene
    /// root) in exactly this order — bottom to top:
    /// `background_band`, `bottom_band`, `toplevel_band`, `top_band`,
    /// `overlay_band`, `lock_band`. Created once, together, right after `scene` itself
    /// (see [`Runtime::init_graphics`]), and never reordered or reparented
    /// afterward.
    ///
    /// This is the design 0.20.11 ships with, chosen over a two-band
    /// approximation that was caught and replaced before publish — never
    /// released (see `layer.rs`'s [`Layer`](crate::Layer) doc for the full
    /// argument): every toplevel now lives inside `toplevel_band`
    /// (`backend.rs`'s `on_new_toplevel`) instead of directly under the
    /// scene root, and every layer surface lives inside the band matching
    /// its own [`Layer`](crate::Layer) (`on_new_layer_surface`, reparented
    /// by `on_layer_surface_commit` if the client changes layers later).
    /// Because `wlr_scene_tree_create`'s own `scene_node_init` appends each
    /// new sibling at the *end* of its parent's children list
    /// (`wl_list_insert(parent->children.prev, ...)`), creating these six
    /// in this order at start-of-day is what fixes their relative stacking
    /// order permanently: nothing a consumer or a client does afterward can
    /// move `toplevel_band` above `top_band`/`overlay_band`, or below
    /// `background_band`/`bottom_band`, because
    /// `wlr_scene_node_raise_to_top`/`_lower_to_bottom` only reorder
    /// *siblings*, and a toplevel's or layer surface's own node is never a
    /// sibling of a band — it is a descendant, several levels down, of
    /// exactly one.
    ///
    /// [`Runtime::add_rect`]/[`Runtime::add_buffer`] deliberately do **not**
    /// go through a band: they are parented directly into `scene.tree`
    /// itself, as siblings of these five trees, exactly as before this
    /// field existed. A plain root rect/buffer therefore still lands above
    /// everything by default (it is created after every band, so it starts
    /// at the end of the root's own children list, above all six bands),
    /// and [`Runtime::lower_rect_to_bottom`]/[`lower_buffer_to_bottom`](Runtime::lower_buffer_to_bottom)
    /// still put it beneath everything, `background_band` included, because
    /// "everything" is still just its root-level siblings — the bands
    /// themselves never move, so lowering a rect below all of them lowers
    /// it below every toplevel and every layer surface too, exactly as a
    /// background rect needs.
    pub(crate) background_band: NonNull<sys::wlr_scene_tree>,
    pub(crate) bottom_band: NonNull<sys::wlr_scene_tree>,
    pub(crate) toplevel_band: NonNull<sys::wlr_scene_tree>,
    pub(crate) top_band: NonNull<sys::wlr_scene_tree>,
    pub(crate) overlay_band: NonNull<sys::wlr_scene_tree>,
    pub(crate) lock_band: NonNull<sys::wlr_scene_tree>,
}

impl Graphics {
    /// The scene tree `band` names. Total — every [`Band`] variant maps to
    /// exactly one of the six fields above.
    pub(crate) fn band_tree(&self, band: Band) -> NonNull<sys::wlr_scene_tree> {
        match band {
            Band::Background => self.background_band,
            Band::Bottom => self.bottom_band,
            Band::Toplevel => self.toplevel_band,
            Band::Top => self.top_band,
            Band::Overlay => self.overlay_band,
            Band::Lock => self.lock_band,
        }
    }
}

/// Raises `RuntimeInner::node_borrows` for the life of a scene-node borrow or
/// of a [`Runtime::for_each_buffer`] walk.
///
/// A [`SceneNode`] handle is a raw pointer with a lifetime; the lifetime stops
/// it escaping the closure, but nothing in the type system stops that closure
/// from calling [`Runtime::destroy_node`] on the very node it was handed. This
/// guard is what does: while it is held, every call that can free a node
/// refuses. `Drop` lowers the count on every path, including an unwind, so a
/// panicking closure cannot leave a runtime permanently unable to destroy
/// anything.
///
/// [`Runtime::for_each_buffer`] raises the same guard for a sharper reason than
/// a dangling handle: wlroots walks each tree's child list with
/// `wl_list_for_each`, not the `_safe` form, so it reads the current node's
/// `link.next` *after* the visitor returns. Freeing or unlinking that node from
/// inside the visitor is a use-after-free inside wlroots' own recursion, not
/// merely a stale Rust handle.
struct NodeBorrowGuard<'a> {
    inner: &'a RuntimeInner,
}

impl<'a> NodeBorrowGuard<'a> {
    fn enter(inner: &'a RuntimeInner) -> NodeBorrowGuard<'a> {
        // Saturating, not wrapping: a count that wrapped to zero would silently
        // re-permit destroys mid-borrow. It cannot happen — each live borrow is
        // a stack frame — but the failure mode is bad enough to spell out.
        inner
            .node_borrows
            .set(inner.node_borrows.get().saturating_add(1));
        NodeBorrowGuard { inner }
    }
}

impl Drop for NodeBorrowGuard<'_> {
    fn drop(&mut self) {
        self.inner
            .node_borrows
            .set(self.inner.node_borrows.get().saturating_sub(1));
    }
}

/// Handle to a compositor's long-lived wlroots state.
///
/// Cheap to clone (one `Rc` bump). Every clone names the same underlying
/// state, so a clone kept in a consumer's own state and the one passed to
/// [`Backend::run_all`](crate::Backend::run_all) are interchangeable.
///
/// # Lifetime obligation
///
/// Once [`init_graphics`](Runtime::init_graphics) has run, this handle (and
/// every clone of it) must not outlive the [`Display`](crate::Display) it
/// was given. wlroots frees the output layout — and, with it, the
/// scene-output layout attached to it — when the display is destroyed
/// (`wlr_output_layout_create` registers its own destroy listener on the
/// display it is given), and every later call through this `Runtime` that
/// touches either one (`init_output` directly;
/// `commit_output` and the rect methods indirectly, since they read the
/// scene that shares the layout's lifetime) dereferences whatever pointer
/// `init_graphics` stored, live or not. **This crate detects, but does not
/// prevent, a violation** (0.20.12): `init_graphics` pins the `wl_display`
/// pointer it was given (`RuntimeInner::pinned_display`), and
/// [`add_rect`](Runtime::add_rect), [`add_rect_in_band`](Runtime::add_rect_in_band)
/// and [`commit_output`](Runtime::commit_output) each `debug_assert_eq!`
/// that pin against the `Display` the current
/// [`Backend::run_all`](crate::Backend::run_all) call is actually driving.
/// This is a debug-only bug detector, not a safety net a release build can
/// rely on — `debug_assert!` compiles out entirely under `--release` (see
/// each assert site's own comment) — so it catches a consumer's mistake in
/// a debug build and does nothing to stop it in a release one. Reachability
/// is narrow in practice regardless — a handle to either type only exists
/// inside a handler call, so violating this means a consumer deliberately
/// kept a `Runtime` clone somewhere the `Display` does not reach and used
/// it afterward — but the obligation is real, is not *prevented*, and is
/// the caller's to keep.
#[derive(Clone)]
pub struct Runtime {
    pub(crate) inner: Rc<RuntimeInner>,
}

impl Runtime {
    /// Another handle on the runtime that `inner` is of.
    ///
    /// # Safety
    ///
    /// `inner` must come from [`Rc::as_ptr`] on a runtime's, which is still
    /// there.
    pub(crate) unsafe fn from_inner(inner: *const RuntimeInner) -> Runtime {
        // SAFETY: the pointer is an `Rc`'s that is alive, per the contract, and
        // the count taken here is the new handle's.
        unsafe {
            Rc::increment_strong_count(inner);
            Runtime {
                inner: Rc::from_raw(inner),
            }
        }
    }
}

impl Runtime {
    /// For [`from_inner`](Runtime::from_inner), by what `inner` owns.
    pub(crate) fn inner_ptr(&self) -> *const RuntimeInner {
        Rc::as_ptr(&self.inner)
    }
}

impl RuntimeInner {
    /// Forget one pending transient-seat request by its address, whatever the
    /// generation, or nothing if there is none: its client's object is going.
    pub(crate) fn forget_transient_seat(&self, key: usize) {
        self.transient_seats
            .borrow_mut()
            .retain(|(a, _), _| *a != key);
    }

    /// Forget the output that the listener at `watch` is for, which is going.
    pub(crate) fn forget_known_output(&self, watch: usize) {
        self.known_outputs
            .borrow_mut()
            .retain(|_, known| known.watch[0].listener_addr() != watch);
    }

    /// Forget the lock surface that the listener at `watch` is for, which is
    /// going. wlroots owns and frees its scene tree itself, so this must never
    /// destroy that.
    pub(crate) fn forget_lock_surface(&self, watch: usize) {
        self.lock_surfaces
            .borrow_mut()
            .retain(|entry| entry.watch.listener_addr() != watch);
    }

    /// Forget the active lock, which is going: unlocked, or with its locker.
    /// **Never** touches [`session_locked`](RuntimeInner::session_locked): only
    /// [`Runtime::unlock_session`] ends that, so a locker that dies leaves the
    /// session locked by construction. This is the security invariant.
    pub(crate) fn forget_session_lock(&self) {
        *self.session_lock.borrow_mut() = None;
        self.lock_surfaces.borrow_mut().clear();
        self.session_locked_sent.set(false);
    }
}

/// Refuse a protocol version newer than the `max` wlroots implements, which
/// its constructor asserts on. `max` is a private `#define` in each protocol's
/// C file, so it is repeated at each call.
pub(crate) fn check_version(version: u32, max: u32, refusal: &'static str) -> Result<()> {
    if version > max {
        return Err(Error::Operation(refusal));
    }
    Ok(())
}

/// Whether two parts of the layout, if both are there, have some in common.
fn boxes_overlap(a: Option<sys::wlr_box>, b: Option<sys::wlr_box>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    // Wide enough for any position and size.
    let meet = |a: i32, a_len: i32, b: i32, b_len: i32| {
        i64::from(a) < i64::from(b) + i64::from(b_len)
            && i64::from(b) < i64::from(a) + i64::from(a_len)
    };
    meet(a.x, a.width, b.x, b.width) && meet(a.y, a.height, b.y, b.height)
}

/// How many outputs one scene can hold. `wlr_scene_output_create` gives each
/// the lowest free index and asserts it is below this, because an index is a
/// bit in a `uint64_t`.
const MAX_SCENE_OUTPUTS: usize = 64;

/// Whether `node` is a tree with a subsurface tree at or under it, which is what
/// `wlr_scene_subsurface_tree_set_clip` looks for.
///
/// wlroots marks those trees with an addon of its own. What shows from here is
/// the scene surface each has as a direct child, from its creation until its
/// destruction, and no scene surface in this crate's scenes is made any other
/// way.
///
/// # Safety
///
/// `node` must be live.
unsafe fn holds_a_subsurface_tree(node: *mut sys::wlr_scene_node) -> bool {
    // SAFETY: the caller guarantees the node, so its children are live, each
    // cast follows its type tag, and nothing here changes the lists it walks.
    unsafe {
        if (*node).type_ != sys::wlr_scene_node_type::WLR_SCENE_NODE_TREE {
            return false;
        }
        let tree = sys::wlr_scene_tree_from_node(node);
        let head = &raw mut (*tree).children;
        let mut link = (*head).next;
        while link != head {
            let child = link
                .byte_sub(std::mem::offset_of!(sys::wlr_scene_node, link))
                .cast::<sys::wlr_scene_node>();
            let found = if (*child).type_ == sys::wlr_scene_node_type::WLR_SCENE_NODE_BUFFER {
                let buffer = sys::wlr_scene_buffer_from_node(child);
                !sys::wlr_scene_surface_try_from_buffer(buffer).is_null()
            } else {
                holds_a_subsurface_tree(child)
            };
            if found {
                return true;
            }
            link = (*link).next;
        }
        false
    }
}

/// Whether wlroots can build a frame for `scene_output`: its output has a
/// renderer and a size, `swapchain`, when there is one, is of that size, and
/// there is no `transform` when the output has an image description. It
/// dereferences the first unchecked and asserts the others.
///
/// # Safety
///
/// `scene_output` must be live, and `swapchain` null or live.
unsafe fn scene_output_can_render(
    scene_output: *mut sys::wlr_scene_output,
    swapchain: *const sys::wlr_swapchain,
    transform: *const sys::wlr_color_transform,
) -> bool {
    // SAFETY: a live scene output's output is live, and the rest are plain
    // reads of what the caller guarantees.
    unsafe {
        let output = (*scene_output).output;
        let size = ((*output).width, (*output).height);
        !(*output).renderer.is_null()
            && size.0 > 0
            && size.1 > 0
            && (swapchain.is_null() || ((*swapchain).width, (*swapchain).height) == size)
            && (transform.is_null() || (*output).image_description.is_null())
    }
}

/// Whether `resource` is an object of the `interface` a client can bind.
/// wlroots' `*_from_resource` lookups assert it rather than answer null.
///
/// # Safety
///
/// `resource` must be live.
unsafe fn resource_is(resource: NonNull<sys::wl_resource>, interface: &std::ffi::CStr) -> bool {
    use sys::wayland_sys::ffi_dispatch;
    // Unused under the `dlopen` expansion of `ffi_dispatch!`, as in
    // `remove_listener`.
    #[allow(unused_imports)]
    use sys::wayland_sys::server::*;
    // SAFETY: the caller guarantees the resource, whose class is the static
    // name its interface was generated with.
    unsafe {
        let class = ffi_dispatch!(
            sys::wayland_sys::server::wayland_server_handle(),
            wl_resource_get_class,
            resource.as_ptr().cast()
        );
        !class.is_null() && std::ffi::CStr::from_ptr(class) == interface
    }
}

/// Whether `scene` holds as many outputs as it can.
///
/// # Safety
///
/// `scene` must be a live scene.
unsafe fn scene_is_full(scene: NonNull<sys::wlr_scene>) -> bool {
    // SAFETY: the list head lives in the scene, and every link in it in a live
    // scene output, which unlinks itself before it is freed. Only read.
    unsafe {
        let head = &raw const (*scene.as_ptr()).outputs;
        let mut count = 0;
        let mut link: *const sys::wl_list = (*head).next;
        while !std::ptr::eq(link, head) {
            count += 1;
            link = (*link).next;
        }
        count >= MAX_SCENE_OUTPUTS
    }
}

impl Runtime {
    /// Create an empty runtime.
    ///
    /// # Errors
    ///
    /// None today. It returns [`Result`] so widening this crate's own
    /// fallible setup later — the scene and output layout now live behind
    /// [`init_graphics`](Runtime::init_graphics), which already has real work
    /// that can fail — is never a breaking change to this signature.
    pub fn new() -> Result<Runtime> {
        Ok(Runtime {
            inner: Rc::new(RuntimeInner {
                sources: RefCell::new(Vec::new()),
                graphics: RefCell::new(None),
                pending_renderer: RefCell::new(None),
                lost_delivery: std::cell::Cell::new(None),
                lost_watch: RefCell::new(None),
                surface_buffers: RefCell::new(HashMap::new()),
                compositor_watch: RefCell::new(None),
                renderer_is_lost: std::cell::Cell::new(false),
                renderer_lent: std::cell::Cell::new(false),
                linux_dmabuf: std::cell::Cell::new(None),
                rects: RefCell::new(HashMap::new()),
                nodes: RefCell::new(HashMap::new()),
                node_borrows: std::cell::Cell::new(0),
                buffers: RefCell::new(HashMap::new()),
                scene_observer: std::cell::Cell::new(None),
                foreign_toplevel_observer: std::cell::Cell::new(None),
                scene_buffer_outputs: RefCell::new(HashMap::new()),
                scene_outputs: RefCell::new(HashMap::new()),
                out_of_layout: RefCell::new(HashMap::new()),
                known_outputs: RefCell::new(HashMap::new()),
                painting_locked: std::cell::Cell::new(None),
                live_sources: RefCell::new(HashMap::new()),
                pending_close: RefCell::new(Vec::new()),
                pending_foreign_toplevel_destroys: RefCell::new(Vec::new()),
                pending_layer_destroys: RefCell::new(Vec::new()),
                xdg_shell: RefCell::new(None),
                xdg_shell_version: std::cell::Cell::new(None),
                xdg_decoration_manager: RefCell::new(None),
                primary_selection_manager: RefCell::new(None),
                data_control_manager: RefCell::new(None),
                virtual_keyboard_manager: RefCell::new(None),
                virtual_pointer_manager: RefCell::new(None),
                virtual_keyboards: RefCell::new(HashMap::new()),
                virtual_pointers: RefCell::new(HashMap::new()),
                kept_capabilities: std::cell::Cell::new(0),
                transient_seat_manager: RefCell::new(None),
                transient_seats: RefCell::new(HashMap::new()),
                transient_seat_gen: std::cell::Cell::new(0),
                screencopy_manager: RefCell::new(None),
                pointer_constraints_manager: RefCell::new(None),
                relative_pointer_manager: RefCell::new(None),
                pointer_gestures_manager: RefCell::new(None),
                cursor_shape_manager: RefCell::new(None),
                xdg_activation_manager: RefCell::new(None),
                xdg_dialog_manager: RefCell::new(None),
                xdg_system_bell: RefCell::new(None),
                xdg_toplevel_icon_manager: RefCell::new(None),
                xdg_toplevel_tag_manager: RefCell::new(None),
                xdg_foreign_registry: RefCell::new(None),
                xdg_foreign_v1: RefCell::new(None),
                xdg_foreign_v2: RefCell::new(None),
                foreign_toplevel_manager: RefCell::new(None),
                foreign_toplevel_manager_alive: std::cell::Cell::new(false),
                foreign_toplevel_manager_destroy: RefCell::new(None),
                ext_foreign_toplevel_list: RefCell::new(None),
                ext_foreign_toplevel_list_alive: std::cell::Cell::new(false),
                ext_foreign_toplevel_list_destroy: RefCell::new(None),
                ext_workspace_manager: RefCell::new(None),
                ext_workspace_manager_alive: std::cell::Cell::new(false),
                ext_workspace_manager_destroy: RefCell::new(None),
                gamma_control_manager: RefCell::new(None),
                text_input_manager: RefCell::new(None),
                tearing_control_manager: RefCell::new(None),
                input_method_manager: RefCell::new(None),
                text_inputs: RefCell::new(HashMap::new()),
                input_method: RefCell::new(None),
                input_method_popups: RefCell::new(HashMap::new()),
                active_constraint: std::cell::Cell::new(None),
                pointer_grab: std::cell::Cell::new(None),
                idle_notifier: RefCell::new(None),
                idle_inhibit_manager: RefCell::new(None),
                idle_inhibitors: RefCell::new(Vec::new()),
                session_lock_manager: RefCell::new(None),
                security_context_manager: RefCell::new(None),
                security_context_manager_alive: std::cell::Cell::new(false),
                security_context_manager_destroy: RefCell::new(None),
                fixes: RefCell::new(None),
                output_manager: RefCell::new(None),
                power_manager: RefCell::new(None),
                viewporter: RefCell::new(None),
                single_pixel_buffer_manager: RefCell::new(None),
                content_type_manager: RefCell::new(None),
                xdg_output_manager: RefCell::new(None),
                fractional_scale_manager: RefCell::new(None),
                presentation: RefCell::new(None),
                subcompositor: RefCell::new(None),
                compositor: RefCell::new(None),
                #[cfg(wlr_has_xwayland)]
                xwayland: RefCell::new(None),
                #[cfg(wlr_has_xwayland)]
                xwayland_surfaces: RefCell::new(HashMap::new()),
                session_locked: std::cell::Cell::new(false),
                session_lock: RefCell::new(None),
                told_locked: std::cell::Cell::new(false),
                told_presented: std::cell::Cell::new(false),
                run_takes_locks: std::cell::Cell::new(false),
                waiting_locks: RefCell::new(Vec::new()),
                session_lock_manager_watch: RefCell::new(None),
                last_input_client: RefCell::new(None),
                focus_before_popup: std::cell::Cell::new(None),
                popups_with_grab: RefCell::new(HashSet::new()),
                grab_end_due: std::cell::Cell::new(false),
                locked_activity_told: std::cell::Cell::new(None),
                tablet_tool_at: std::cell::Cell::new(None),
                gestures: std::cell::Cell::new([None; 3]),
                session_locked_sent: std::cell::Cell::new(false),
                lock_surfaces: RefCell::new(Vec::new()),
                output_layout_watch: RefCell::new(None),
                hidden_by_lock: RefCell::new(HashSet::new()),
                toplevels: RefCell::new(HashMap::new()),
                surfaces: RefCell::new(HashMap::new()),
                popups: RefCell::new(HashMap::new()),
                decorations: RefCell::new(HashMap::new()),
                layer_shell: RefCell::new(None),
                layer_surfaces: RefCell::new(HashMap::new()),
                tree_to_toplevel: RefCell::new(HashMap::new()),
                seat: RefCell::new(None),
                key_queue: RefCell::default(),
                cursor: RefCell::new(None),
                cursor_has_layout: std::cell::Cell::new(false),
                cursor_told_at: std::cell::Cell::new((0.0, 0.0)),
                xcursor: RefCell::new(None),
                cursor_image_loaded: std::cell::Cell::new(false),
                named_cursor: std::cell::Cell::new(None),
                applied_cursor: std::cell::Cell::new(None),
                cursors: RefCell::new(HashMap::new()),
                cursor_mapped_output: RefCell::new(None),
                cursor_mapped_region: RefCell::new(None),
                cursor_image: std::cell::Cell::new(CursorImage::Hidden),
                cursor_hotspot: std::cell::Cell::new((0, 0)),
                xcursor_themes: RefCell::new(HashMap::new()),
                keyboards: RefCell::new(Vec::new()),
                pointers: RefCell::new(Vec::new()),
                touches: RefCell::new(Vec::new()),
                switches: RefCell::new(Vec::new()),
                last_switch: std::cell::Cell::new(None),
                keyboard_groups: RefCell::new(HashMap::new()),
                shortcuts_inhibit_manager: RefCell::new(None),
                shortcuts_inhibitors: RefCell::new(HashMap::new()),
                tablet_manager: RefCell::new(None),
                tablet_tools: RefCell::new(HashMap::new()),
                tablet_pads: RefCell::new(HashMap::new()),
                test_touch_enabled: std::cell::Cell::new(false),
                outputs: RefCell::new(HashMap::new()),
                drag_icon_tree: RefCell::new(None),
                pinned_display: std::cell::Cell::new(0),
            }),
        })
    }

    /// Declare `fd` as an event source, watched for `interest`.
    ///
    /// The runtime takes ownership of the descriptor and closes it when the
    /// last clone of this handle drops. Handlers get it back as a
    /// [`BorrowedFd`](std::os::fd::BorrowedFd) in
    /// [`FdHandler::fd_ready`](crate::FdHandler::fd_ready).
    ///
    /// Registration with the event loop happens inside
    /// [`Backend::run_all`](crate::Backend::run_all) and lives for exactly
    /// that call, so declaring a source during a run has no effect until the
    /// next one. [`Runtime::remove_fd`] (0.20.5) withdraws a source before
    /// its runtime drops.
    pub fn add_fd(&self, fd: OwnedFd, interest: Interest) -> SourceId {
        let id = SourceId(next_id());
        self.inner
            .sources
            .borrow_mut()
            .push(FdSource { fd, interest, id });
        id
    }

    /// Remove `id`'s declaration, and — if a run currently has it
    /// registered with the event loop — the installed `wl_event_source`
    /// too, so no further [`FdHandler::fd_ready`](crate::FdHandler::fd_ready)
    /// fires for it.
    ///
    /// The descriptor itself is closed as a consequence — it is owned by the
    /// declaration this removes from `sources` — but **not necessarily
    /// synchronously**. Safe to call from inside `id`'s own `fd_ready`
    /// callback, which is the motivating case, and that is exactly what
    /// makes synchronous closing wrong: `fd_ready` is handed a
    /// [`BorrowedFd`](std::os::fd::BorrowedFd) whose contract is that the
    /// descriptor stays open for the whole call, and closing it out from
    /// under a live `BorrowedFd` is unsound even though nothing here is
    /// `unsafe`. So when this is called from inside a handler
    /// (`fd_ready`'s or, defensively, any other's), the descriptor is
    /// queued and closed only once `backend.rs`'s `run_inner` finishes the
    /// dispatch turn currently on the stack — by which point every
    /// `BorrowedFd` that turn could have handed out is gone. Called
    /// outside a handler (no run in progress, or between turns), no
    /// `BorrowedFd` can be live, so the descriptor closes immediately.
    ///
    /// `wl_event_source_remove` itself is documented safe to call on the
    /// very source whose callback is calling it, and this method takes no
    /// borrow that a re-entrant call into this `Runtime` would conflict
    /// with.
    ///
    /// `None` if this runtime never issued `id`, or `id` was already
    /// removed — the second call of a double removal misses cleanly.
    pub fn remove_fd(&self, id: SourceId) -> Option<()> {
        let removed = {
            let mut sources = self.inner.sources.borrow_mut();
            let pos = sources.iter().position(|s| s.id == id)?;
            sources.remove(pos)
        };
        // Deferred while a handler could be holding a `BorrowedFd` into
        // this exact descriptor (see this method's own doc); closed
        // immediately otherwise, so a consumer calling this outside a run
        // still sees the descriptor closed synchronously, matching the
        // pre-0.20.5 behaviour for every case that isn't this one's new
        // re-entrant hazard.
        //
        // `in_delivery()`, not `in_handler()`. The latter is also raised by
        // the scene borrow guards, which cannot be holding an fd borrow — that
        // borrow exists only for the duration of an `fd_ready` call. Asking
        // the broad question made `rt.with_node(id, |_| rt.remove_fd(src))`
        // with no run on the stack queue the fd against `drain_pending_closes`,
        // which only a run performs, so it was never closed at all.
        if crate::dispatch::in_delivery() {
            self.inner.pending_close.borrow_mut().push(removed.fd);
        } else {
            drop(removed.fd);
        }
        if let Some(source) = self.take_live_source(id) {
            use sys::wayland_sys::ffi_dispatch;
            // `ffi_dispatch!`'s non-`dlopen` expansion calls the wrapped function as a
            // bare name, so this glob import is load-bearing there; its `dlopen`
            // expansion instead goes through a function-pointer table on the handle
            // and never references the name, so the same import is unused there.
            // `allow` (not `expect`) because the non-`dlopen` build is the default —
            // the one `cargo test`, `cargo clippy`, and CI's primary lint gate all
            // exercise — and the import genuinely is used there. `expect` would
            // break that everyday build. Do not "upgrade" this to `expect`.
            // (Same rationale as `display.rs`'s `wl_display_create` site.)
            #[allow(unused_imports)]
            use sys::wayland_sys::server::*;
            // SAFETY: `source` came from `wl_event_loop_add_fd` (recorded by
            // `register_fd_sources`), and `take_live_source` returning
            // `Some` here is the one and only removal of this id from
            // `live_sources` for this source's whole life — `FdRegistration`'s
            // own `Drop` makes the identical call through the identical
            // `take_live_source` at end-of-run, and finding this id already
            // gone is exactly what stops it repeating this call on a source
            // this branch has already removed (see that `Drop` impl's own
            // comment). So `source` has not been removed yet.
            let _ = unsafe {
                ffi_dispatch!(
                    sys::wayland_sys::server::wayland_server_handle(),
                    wl_event_source_remove,
                    source.as_ptr()
                )
            };
        }
        Some(())
    }

    /// Record a source `backend.rs`'s `register_fd_sources` just registered
    /// with the event loop, so [`remove_fd`](Runtime::remove_fd) and
    /// `backend.rs`'s `FdRegistration` teardown can find — and claim — it.
    pub(crate) fn record_live_source(&self, id: SourceId, source: NonNull<sys::wl_event_source>) {
        self.inner.live_sources.borrow_mut().insert(id, source);
    }

    /// Remove and return `id`'s live registration, if it still has one.
    ///
    /// The single choke point both removers of a live source go through —
    /// [`remove_fd`](Runtime::remove_fd), for a mid-run removal, and
    /// `backend.rs`'s `FdRegistration::drop`, for the run's own end-of-call
    /// teardown — so that whichever runs first is the one that actually
    /// calls `wl_event_source_remove`, and the other sees `None` and does
    /// nothing. Without a single shared table to race on, both sites would
    /// each call `wl_event_source_remove` on the same source: the second
    /// call is a use-after-free, since libwayland has already freed the
    /// `wl_event_source` the first call removed.
    pub(crate) fn take_live_source(&self, id: SourceId) -> Option<NonNull<sys::wl_event_source>> {
        self.inner.live_sources.borrow_mut().remove(&id)
    }

    /// Forget every live source, called once by `backend.rs`'s `run_inner`
    /// when the run that registered them returns. In the ordinary case
    /// there is nothing left to forget — every entry `record_live_source`
    /// added has already been claimed by exactly one call to
    /// [`take_live_source`](Runtime::take_live_source) by this point, from
    /// either `remove_fd` or `FdRegistration`'s own `Drop` (dropped before
    /// this guard runs; see `run_inner`'s declaration order). This exists
    /// as the belt for that suspenders: a table entry surviving past its
    /// registering run would let a later [`remove_fd`](Runtime::remove_fd)
    /// call resolve a stale `SourceId` to a pointer libwayland may since
    /// have reused, the same hazard
    /// [`clear_toplevels`](Runtime::clear_toplevels) closes for toplevels.
    pub(crate) fn clear_live_sources(&self) {
        self.inner.live_sources.borrow_mut().clear();
    }

    /// Close every descriptor [`remove_fd`](Runtime::remove_fd) deferred,
    /// called once per turn by `backend.rs`'s `run_inner`, immediately
    /// after `wl_event_loop_dispatch` returns — the point at which every
    /// handler invoked during that turn has returned, so no
    /// [`BorrowedFd`](std::os::fd::BorrowedFd) into any of these
    /// descriptors can still be alive. Dropping each `OwnedFd` is what
    /// actually closes it; an empty list (the ordinary case — most turns
    /// remove nothing) drops nothing and costs one empty `Vec::clear`.
    pub(crate) fn drain_pending_closes(&self) {
        self.inner.pending_close.borrow_mut().clear();
    }

    /// Queue a foreign-toplevel handle's wlroots destroy until the turn ends.
    ///
    /// Called by [`ForeignToplevelHandle`](crate::ForeignToplevelHandle)'s
    /// `Drop` when it runs inside a handler delivery; see the field's own doc
    /// for why the destroy cannot happen there.
    pub(crate) fn defer_foreign_toplevel_destroy(
        &self,
        raw: NonNull<sys::wlr_foreign_toplevel_handle_v1>,
    ) {
        self.inner
            .pending_foreign_toplevel_destroys
            .borrow_mut()
            .push(raw);
    }

    /// Release every handle whose destroy was deferred this turn, plus every
    /// layer-surface destroy [`destroy_layer_surface`](Self::destroy_layer_surface)
    /// deferred this turn.
    ///
    /// Runs at the same point as [`drain_pending_closes`](Self::drain_pending_closes):
    /// after `wl_event_loop_dispatch` returns, so the request signal that
    /// produced the drop is no longer being emitted and the handle memory can
    /// be freed. An empty list is the ordinary case.
    ///
    /// The layer-surface queue shares this drain point rather than growing its
    /// own hook in `backend.rs`'s `run_inner`: the safety property is the
    /// same ("no wlroots emission in flight"), so one per-turn drain covers
    /// both. Each queued id is re-resolved and a surface that died on its own
    /// before the drain simply misses — ids cannot dangle, so unlike the
    /// handle queue below there is no liveness flag to consult first.
    ///
    /// When the manager died with its display after a handle was queued — the
    /// teardown watch cleared `foreign_toplevel_manager_alive` between the
    /// deferral and this drain — the queued pointers are dropped without
    /// destroying: wlroots freed the handles with the manager, so destroying
    /// into it would dereference freed memory. Leaking the queue entries is
    /// the safe answer (they are bare pointers, not allocations this crate
    /// owns), and the handles' own listeners were already unlinked by their
    /// manager-death watches.
    pub(crate) fn drain_pending_foreign_toplevel_destroys(&self) {
        let pending_layers: Vec<LayerSurfaceId> = self
            .inner
            .pending_layer_destroys
            .borrow_mut()
            .drain(..)
            .collect();
        for id in pending_layers {
            self.destroy_layer_surface_now(id);
        }
        let pending: Vec<NonNull<sys::wlr_foreign_toplevel_handle_v1>> = self
            .inner
            .pending_foreign_toplevel_destroys
            .borrow_mut()
            .drain(..)
            .collect();
        if !self.inner.foreign_toplevel_manager_alive.get() {
            return;
        }
        for raw in pending {
            // SAFETY: each pointer was a live handle whose owner dropped it
            // during this turn's dispatch and deferred the release; the
            // liveness flag above is true, so the manager that owns it is
            // alive. `wlr_foreign_toplevel_handle_v1_destroy` removes the
            // handle from the manager and frees it exactly once.
            unsafe { sys::wlr_foreign_toplevel_handle_v1_destroy(raw.as_ptr()) };
        }
    }

    /// The descriptor `id` names, borrowed for the callback that resolves it.
    ///
    /// Returns `None` for an id this runtime never issued, which delivery
    /// treats as "drop the event" rather than as a fault — the same rule
    /// output delivery follows for a destroyed output.
    pub(crate) fn with_fd<R>(
        &self,
        id: SourceId,
        f: impl FnOnce(std::os::fd::BorrowedFd<'_>) -> R,
    ) -> Option<R> {
        // The borrow ends before `f` runs: `f` is consumer code, which can
        // call back into this runtime and take the same `RefCell` mutably.
        let raw = {
            let sources = self.inner.sources.borrow();
            sources
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.fd.as_raw_fd())
        }?;
        // SAFETY: `raw` came from an `OwnedFd` this runtime owns. `f` runs
        // from inside a handler (this is only ever called from
        // `backend.rs`'s `on_fd_ready`), so `crate::dispatch::in_handler()`
        // is true for the whole call — including if `f` calls
        // `Runtime::remove_fd` on this very id, the motivating case that
        // method documents. `remove_fd` checks that same flag and defers
        // closing the descriptor rather than dropping it synchronously,
        // specifically so this `OwnedFd` — and so `raw` — stays valid for
        // the whole of `f`'s call, only closing once `run_inner`'s
        // end-of-turn drain runs after `f` has already returned.
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(raw) };
        Some(f(borrowed))
    }

    /// Create the scene graph and output layout, the renderer and allocator,
    /// and register the protocol globals every client needs before it can
    /// even bind a surface.
    ///
    /// Specifically: `wlr_scene_create`, five `wlr_scene_tree_create` calls
    /// for the stacking bands (see `Graphics::background_band`'s own doc),
    /// `wlr_output_layout_create`, `wlr_scene_attach_output_layout`,
    /// `wlr_renderer_autocreate`, `wlr_allocator_autocreate`,
    /// what `wlr_renderer_init_wl_display` does (which is what advertises
    /// `wl_shm` and the dmabuf formats), `wlr_compositor_create` at version 6,
    /// `wlr_subcompositor_create` and `wlr_data_device_manager_create`.
    ///
    /// Bundled into one call rather than exposed piecemeal, because there is
    /// no order or subset of them that works: a compositor missing any one of
    /// them is a compositor no client can connect to, and the failure is
    /// silence rather than an error. Version 6 is wl_compositor's current
    /// version in wlroots 0.20 and is fixed here for the same reason — a
    /// version parameter is a knob whose only wrong settings are "lower".
    ///
    /// Call once, after [`Backend::autocreate`](crate::Backend::autocreate)
    /// and before the first `run`; `backend` must be the alive backend that
    /// call returned; a run has not started, so it necessarily still is.
    /// Calling twice returns [`Error::Operation`] rather than leaking a
    /// second renderer.
    ///
    /// A successful call binds `self` to `display`'s lifetime: see
    /// [`Runtime`]'s own doc for the obligation this creates (the output
    /// layout wlroots creates here is freed when `display` is, and this
    /// handle must not be used past that point).
    ///
    /// # Errors
    ///
    /// [`Error::Create`] naming whichever wlroots constructor returned null;
    /// [`Error::Operation`] for a second call, or if
    /// `wlr_renderer_init_wl_shm` failed.
    ///
    /// [`Error::Destroyed`] if `backend` is gone.
    pub fn init_graphics(&self, display: &Display, backend: &Backend<'_>) -> Result<()> {
        self.init_graphics_with(display, backend, RendererChoice::Auto)
    }

    /// As [`init_graphics`](Runtime::init_graphics), with the renderer of the
    /// caller's choice.
    ///
    /// For a compositor that is told to draw on the CPU, or that tries the GPU
    /// first: a call that fails for want of a renderer leaves nothing behind, so
    /// it can be made again.
    ///
    /// ```no_run
    /// # fn f(rt: &wlr::Runtime, display: &wlr::Display, backend: &wlr::Backend<'_>)
    /// # -> wlr::Result<()> {
    /// use wlr::RendererChoice;
    ///
    /// rt.init_graphics_with(display, backend, RendererChoice::Auto)
    ///     .or_else(|_| rt.init_graphics_with(display, backend, RendererChoice::Pixman))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As for [`init_graphics`](Runtime::init_graphics).
    ///
    /// Added in 0.20.42.
    pub fn init_graphics_with(
        &self,
        display: &Display,
        backend: &Backend<'_>,
        choice: RendererChoice,
    ) -> Result<()> {
        if self.inner.graphics.borrow().is_some() {
            return Err(Error::Operation("Runtime::init_graphics called twice"));
        }
        // First, as what most likely fails, and before anything that belongs to
        // the display and would stay. Destroyed on an early return.
        let backend = GraphicsBackend::new(backend)?;
        let pair = backend.create_pair(choice)?;
        let renderer = pair.renderer();
        // Frees `scene` (and every band already attached to it) if this
        // function returns early via `?` anywhere after the scene is
        // created. Nothing else does: `Graphics` has no `Drop`, and none of
        // the fallible steps below (the six bands, the output layout, the
        // renderer, the allocator, `wlr_renderer_init_wl_display`, the three
        // protocol globals) undoes an earlier one's work on its own way out
        // — without this, a mid-build failure would leak the scene tree and
        // whichever bands had already been created under it. `disarm`'d
        // just before `Graphics` is assembled, once every fallible step has
        // succeeded and `self` is about to take ownership going forward (see
        // `Graphics`'s own doc on that handoff).
        struct SceneGuard(Option<NonNull<sys::wlr_scene>>);
        impl Drop for SceneGuard {
            fn drop(&mut self) {
                if let Some(scene) = self.0 {
                    // SAFETY: this guard is only ever constructed with a
                    // `scene` pointer this function itself just got back
                    // from a successful `wlr_scene_create`, and is only
                    // still armed (this branch only runs) if `init_graphics`
                    // is unwinding via an early `?` return before handing
                    // `scene` off to `Graphics` — so nothing else has taken
                    // a reference to it, taken ownership of it, or freed it
                    // yet. `wlr_scene_node_destroy` on the scene's own root
                    // node recursively destroys every band already parented
                    // under it (`wlr_scene_tree_create` makes each band a
                    // child of `scene.tree`), which is exactly what needs
                    // undoing here.
                    unsafe {
                        sys::wlr_scene_node_destroy(&raw mut (*scene.as_ptr()).tree.node);
                    }
                }
            }
        }
        // Declared outside the `unsafe` block below so it stays in scope —
        // and so keeps firing its `Drop` — across every early `?` return
        // inside that block, not just the ones textually after it.
        let mut scene_guard = SceneGuard(None);
        // SAFETY: `backend` and `display` are live for this call (the backend
        // is necessarily alive, since no run — the only thing that can start
        // it and let it die — has happened yet), and each pointer is
        // null-checked before use. What happens to each object afterward is
        // not uniform — see `Graphics`'s own doc for the detail — but
        // nothing here is a double free, because nothing created here is
        // ever freed by this crate at all. What this call *does* establish,
        // per `Graphics`'s doc and restated on `Runtime` itself: `self` must
        // not outlive `display` from this point on.
        let graphics = unsafe {
            let scene = sys::wlr_scene_create();
            let scene = NonNull::new(scene).ok_or(Error::Create("wlr_scene_create"))?;
            // Armed the moment the scene exists — every `?` from here to the
            // end of this block must now go through the guard on its way
            // out.
            scene_guard.0 = Some(scene);

            // The six stacking bands, created in bottom-to-top order right
            // after the scene itself and before anything else can be
            // inserted — see `Graphics::background_band`'s own doc for why
            // this order is what fixes the stacking order permanently.
            let background_band = sys::wlr_scene_tree_create(&raw mut (*scene.as_ptr()).tree);
            let background_band = NonNull::new(background_band)
                .ok_or(Error::Create("wlr_scene_tree_create (background band)"))?;
            let bottom_band = sys::wlr_scene_tree_create(&raw mut (*scene.as_ptr()).tree);
            let bottom_band = NonNull::new(bottom_band)
                .ok_or(Error::Create("wlr_scene_tree_create (bottom band)"))?;
            let toplevel_band = sys::wlr_scene_tree_create(&raw mut (*scene.as_ptr()).tree);
            let toplevel_band = NonNull::new(toplevel_band)
                .ok_or(Error::Create("wlr_scene_tree_create (toplevel band)"))?;
            let top_band = sys::wlr_scene_tree_create(&raw mut (*scene.as_ptr()).tree);
            let top_band =
                NonNull::new(top_band).ok_or(Error::Create("wlr_scene_tree_create (top band)"))?;
            let overlay_band = sys::wlr_scene_tree_create(&raw mut (*scene.as_ptr()).tree);
            let overlay_band = NonNull::new(overlay_band)
                .ok_or(Error::Create("wlr_scene_tree_create (overlay band)"))?;
            let lock_band = sys::wlr_scene_tree_create(&raw mut (*scene.as_ptr()).tree);
            let lock_band = NonNull::new(lock_band)
                .ok_or(Error::Create("wlr_scene_tree_create (lock band)"))?;

            // A live display, not null: this wlroots build has
            // `wlr_output_layout_create` register a destroy listener on the
            // display it is given (so the layout is torn down with it), and
            // it dereferences that pointer unconditionally — passing null
            // segfaults inside `wl_display_add_destroy_listener` rather than
            // producing a documented failure.
            let layout = sys::wlr_output_layout_create(display.as_ptr());
            let layout = NonNull::new(layout).ok_or(Error::Create("wlr_output_layout_create"))?;

            let scene_layout = sys::wlr_scene_attach_output_layout(scene.as_ptr(), layout.as_ptr());
            let scene_layout = NonNull::new(scene_layout)
                .ok_or(Error::Create("wlr_scene_attach_output_layout"))?;

            // `wlr_renderer_init_wl_display` in its two halves.
            if !sys::wlr_renderer_init_wl_shm(renderer.as_ptr(), display.as_ptr()) {
                return Err(Error::Operation("wlr_renderer_init_wl_shm"));
            }
            let linux_dmabuf = offer_dmabufs(display.as_ptr(), renderer)?;
            self.inner.linux_dmabuf.set(linux_dmabuf);

            let compositor = sys::wlr_compositor_create(display.as_ptr(), 6, renderer.as_ptr());
            let compositor =
                NonNull::new(compositor).ok_or(Error::Create("wlr_compositor_create"))?;
            *self.inner.compositor.borrow_mut() = Some(compositor);
            crate::surface_buffers::watch_compositor(self, compositor);
            // Display-owned like the compositor and `wlr_data_device_manager`,
            // so there is nothing this crate destroys; the pointer is kept
            // so the `wlr_subcompositor` type stays referenced by the safe
            // crate (see `coverage/wrapped.toml`).
            let subcompositor = sys::wlr_subcompositor_create(display.as_ptr());
            let subcompositor =
                NonNull::new(subcompositor).ok_or(Error::Create("wlr_subcompositor_create"))?;
            *self.inner.subcompositor.borrow_mut() = Some(subcompositor);
            if sys::wlr_data_device_manager_create(display.as_ptr()).is_null() {
                return Err(Error::Create("wlr_data_device_manager_create"));
            }

            // Every fallible step above has now succeeded: `self` is about
            // to take ownership of `scene` via `Graphics` below, so the
            // guard must not free it out from under that on the way out of
            // this block.
            scene_guard.0 = None;
            let (renderer, allocator) = pair.into_raw();

            Graphics {
                scene,
                layout,
                scene_layout,
                renderer,
                allocator,
                backend,
                background_band,
                bottom_band,
                toplevel_band,
                top_band,
                overlay_band,
                lock_band,
            }
        };
        // Records the Display this handle is now pinned to (see
        // `RuntimeInner::pinned_display`'s own doc). If a `run_all` call is
        // already driving this thread — unusual (init_graphics is normally
        // called before the first run) but not impossible if a consumer
        // calls it from inside a handler — it must be driving the same
        // `display` this call was just given: `init_graphics` is handed the
        // authoritative `Display` directly, so this is the one call site
        // that can compare against genuinely live ground truth rather than
        // a value another call recorded earlier.
        let display_ptr = display.as_ptr() as usize;
        if let Some(current) = crate::dispatch::current_display() {
            debug_assert_eq!(
                display_ptr, current,
                "Runtime::init_graphics called with a different Display than \
                 the run_all call currently driving this thread"
            );
        }
        self.inner.pinned_display.set(display_ptr);
        let scene = graphics.scene;
        let bands = [
            graphics.background_band,
            graphics.bottom_band,
            graphics.toplevel_band,
            graphics.top_band,
            graphics.overlay_band,
            graphics.lock_band,
        ];
        let layout = graphics.layout;
        *self.inner.graphics.borrow_mut() = Some(graphics);
        self.watch_renderer();
        // SAFETY: just created, so live.
        unsafe { crate::backend::watch_output_layout(self, layout) };
        // Ids for the seven nodes a consumer can name but must not restructure:
        // the scene root and the six bands.
        // Attached *after* the fallible section, so `SceneGuard`'s rollback
        // never has to unwind a half-populated node table: on that path the
        // scene is destroyed before any id exists.
        //
        // SAFETY: the scene root and the six band trees were created above
        // and are live; none carries a node payload yet (this runs once —
        // `init_graphics` refuses a second call). `Protected` is what stops
        // `destroy_node`/`reparent_node` reaching them.
        unsafe {
            self.record_node(
                &raw mut (*scene.as_ptr()).tree.node,
                NodeOrigin::Protected,
                None,
            );
            for band in bands {
                self.record_node(&raw mut (*band.as_ptr()).node, NodeOrigin::Protected, None);
            }
        }
        Ok(())
    }

    /// Give an announced output a renderer and put it in the scene.
    ///
    /// Call from [`OutputHandler::new_output`](crate::OutputHandler::new_output),
    /// after [`Output::enable_with_preferred_mode`](crate::Output::enable_with_preferred_mode).
    /// Does `wlr_output_init_render`, `wlr_output_layout_add_auto`,
    /// `wlr_scene_output_create` and `wlr_scene_output_layout_add_output` —
    /// after which the output produces `frame` events and
    /// [`commit_output`](Runtime::commit_output) has something to commit.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] if [`init_graphics`](Runtime::init_graphics) has
    /// not run, if the scene already has 64 outputs, which is all it can
    /// hold, or if `wlr_output_init_render` failed;
    /// [`Error::Create`] if wlroots could not place the output in the layout
    /// or the scene.
    pub fn init_output(&self, output: &Output<'_>) -> Result<()> {
        // Copied out and the borrow dropped before any wlroots call: wlroots
        // can emit a signal from inside these, and a handler reached that way
        // may call back in here.
        let (renderer, allocator, layout, scene, scene_layout) = {
            let g = self.inner.graphics.borrow();
            match g.as_ref() {
                Some(g) => (g.renderer, g.allocator, g.layout, g.scene, g.scene_layout),
                None => {
                    return Err(Error::Operation(
                        "Runtime::init_output before init_graphics",
                    ));
                }
            }
        };

        // `wlr_scene_output_create` may be called at most once per (scene,
        // output) pair: it plants an addon keyed by that pair, and a second
        // call reaches `wlr_addon_init`'s
        // `assert(0 && "Can't have two addons of the same type with the same
        // owner")`, which Arch compiles in — so the process dies rather than
        // returning an error.
        //
        // `add_scene_output` has probed for this since it was written; this
        // path never did, and it is the one every doc and example tells a
        // compositor to call from `new_output`. A second `new_output` for one
        // output (a re-plug racing a slow first init, or a consumer that also
        // calls it from its own setup) took the process down.
        //
        // Reported rather than silently accepted: a consumer that init'd the
        // same output twice has a bookkeeping bug, and hiding it behind `Ok`
        // would leave them wondering why the second output never renders.
        // SAFETY: the handle's lifetime guarantees the output is live, and the
        // scene is this runtime's own.
        if !unsafe { sys::wlr_scene_get_scene_output(scene.as_ptr(), output.as_ptr()) }.is_null() {
            return Err(Error::Operation("Runtime::init_output called twice"));
        }
        // Before the output is given a renderer or a place in the layout, so a
        // refusal leaves nothing half done.
        // SAFETY: the scene is this runtime's own.
        if unsafe { scene_is_full(scene) } {
            return Err(Error::Operation("Runtime::init_output past 64 outputs"));
        }

        // The one that is about to replace that renderer, too: it is put to use
        // where nothing can fail any more.
        let suits_pending = match self.inner.pending_renderer.borrow().as_ref() {
            // SAFETY: the handle's lifetime guarantees the output is live.
            Some(pair) => unsafe { pair.fits(NonNull::new_unchecked(output.as_ptr())) },
            None => true,
        };
        if !suits_pending {
            return Err(Error::Operation("wlr_output_init_render"));
        }

        // SAFETY: the handle's lifetime guarantees the output is live; the
        // renderer and allocator are the ones in use, which are only destroyed
        // between the turns of a run; the layout, scene and scene layout are
        // this runtime's own and outlive the call.
        unsafe {
            if !sys::wlr_output_init_render(output.as_ptr(), allocator.as_ptr(), renderer.as_ptr())
            {
                return Err(Error::Operation("wlr_output_init_render"));
            }
            let layout_output = sys::wlr_output_layout_add_auto(layout.as_ptr(), output.as_ptr());
            let layout_output =
                NonNull::new(layout_output).ok_or(Error::Create("wlr_output_layout_add_auto"))?;

            let scene_output = sys::wlr_scene_output_create(scene.as_ptr(), output.as_ptr());
            let scene_output =
                NonNull::new(scene_output).ok_or(Error::Create("wlr_scene_output_create"))?;

            sys::wlr_scene_output_layout_add_output(
                scene_layout.as_ptr(),
                layout_output.as_ptr(),
                scene_output.as_ptr(),
            );

            // Since 0.20.19: give the scene output an id, and start watching it
            // for destruction, so a consumer can reach it by id
            // (`Runtime::scene_output`) and so a stale one misses cleanly. Done
            // last, after every fallible step: on an early return above there
            // is no scene output to watch.
            //
            // SAFETY: `scene_output` is the one wlroots just created in this
            // runtime's own scene, so it is live and nothing watches it yet.
            self.record_scene_output(scene_output);
        }
        Ok(())
    }

    /// Render and present this output's scene, then tell its surfaces they may
    /// draw again.
    ///
    /// The whole body of an
    /// [`OutputHandler::frame`](crate::OutputHandler::frame) implementation.
    /// Does `wlr_scene_output_commit` and `wlr_scene_output_send_frame_done`
    /// with the current time — the latter because a client that is never
    /// sent frame-done renders exactly one frame and then waits forever.
    ///
    /// Deliberately does **not** call `wlr_output_schedule_frame`. The scene
    /// watches its own damage — a rect moved, resized, recoloured, or a
    /// surface repainted — and reschedules the output itself once there is
    /// something new to draw (`wlr_scene_output_needs_frame`, which
    /// `wlr_scene_output_commit` consults, and the scene's own
    /// `output_needs_frame` listener). Rescheduling unconditionally from
    /// here would defeat that: a compositor whose content never changes
    /// would render forever regardless, which is exactly the "motionless
    /// desktop burns power in a loop" behaviour `wlr_scene_output_commit`'s
    /// own legitimate skip (see `wlr_scene.h`'s `wlr_scene_output_needs_frame`
    /// doc) exists to avoid. A consumer whose output has otherwise gone
    /// idle and needs a one-time kick — most notably right after
    /// [`init_output`](Runtime::init_output), to receive the very first
    /// `frame` — calls
    /// [`Output::schedule_frame`](crate::Output::schedule_frame) themselves;
    /// this call does not do it on their behalf on every commit.
    ///
    /// # Errors
    ///
    /// [`Error::Destroyed`] if this output has no scene output, which means
    /// it was never passed to [`init_output`](Runtime::init_output) (or its
    /// scene output has already gone). [`Error::Operation`] if
    /// [`init_graphics`](Runtime::init_graphics) has not run, or if wlroots
    /// rejected the commit — a genuine failure, not the routine case:
    /// `wlr_scene_output_commit` reports `Ok(())` when it legitimately finds
    /// nothing new to draw and skips the commit (see `wlr_scene.h`'s
    /// `wlr_scene_output_needs_frame` doc), so an `Err` here always means the
    /// commit was attempted and wlroots said no.
    ///
    /// [`Error::Operation`] too, without an attempt, when there is something
    /// to draw and the output has no renderer, because
    /// [`add_scene_output`](Runtime::add_scene_output) put it in the scene
    /// instead of `init_output`, or has no size yet, because no mode was ever
    /// set. wlroots assumes both.
    ///
    /// [`Error::Operation`] also while any mapping opened by
    /// [`Buffer::begin_data_ptr_access`](crate::Buffer::begin_data_ptr_access)
    /// is live on this thread. A commit textures whatever buffers the scene
    /// graph holds, which this crate cannot enumerate to check one by one, and
    /// texturing a shared-memory buffer opens wlroots' own data-pointer
    /// bracket on it — whose entry `assert(!buffer->accessing_data_ptr)` would
    /// abort the process if the scene happened to hold the mapped buffer.
    /// Refusing every commit while a mapping is open is the conservative
    /// reading of a question that cannot be asked precisely; drop the guard
    /// before committing.
    pub fn commit_output(&self, output: &Output<'_>) -> Result<()> {
        if crate::buffer::any_data_ptr_access_open() {
            return Err(Error::Operation("Runtime::commit_output"));
        }
        // Debug-only bug detector, not a safety mechanism a release build
        // relies on — see `RuntimeInner::pinned_display`'s own doc and
        // `add_rect`'s identical check.
        if let Some(current) = crate::dispatch::current_display() {
            debug_assert_eq!(
                self.inner.pinned_display.get(),
                current,
                "Runtime reused across a different Display"
            );
        }
        let scene = {
            let g = self.inner.graphics.borrow();
            match g.as_ref() {
                Some(g) => g.scene,
                None => {
                    return Err(Error::Operation(
                        "Runtime::commit_output before init_graphics",
                    ));
                }
            }
        };
        if !self.hide_desktop() {
            return Err(Error::Operation("Runtime::commit_output"));
        }
        // SAFETY: the handle's lifetime guarantees the output is live, and the
        // scene is this runtime's own. `wlr_scene_get_scene_output` returns
        // null for an output that was never added, which is checked.
        unsafe {
            let scene_output = sys::wlr_scene_get_scene_output(scene.as_ptr(), output.as_ptr());
            if scene_output.is_null() {
                return Err(Error::Destroyed("wlr_scene_output"));
            }
            if sys::wlr_scene_output_needs_frame(scene_output)
                && !scene_output_can_render(scene_output, std::ptr::null(), std::ptr::null())
            {
                return Err(Error::Operation("Runtime::commit_output"));
            }
            if !self.commit_scene(scene_output, std::ptr::null()) {
                return Err(Error::Operation("wlr_scene_output_commit"));
            }
            // `SystemTime` rather than `clock_gettime`: `wlr-sys`'s bindings
            // do not bind libc's `clock_gettime`/`CLOCK_MONOTONIC`, and this
            // avoids adding a `libc` dependency for one call. This is wall
            // clock, not monotonic, so unlike a real compositor's timestamp
            // it can step backwards or forwards under an NTP correction — a
            // client that measures the gap between two `frame_done`
            // timestamps spanning such a step sees a bogus duration.
            // Accepted because this crate never consumes this value itself
            // (`frame_done`'s whole job is handing clients a timestamp, not
            // reading one back), so the failure mode is a wrong number in a
            // client's own frame-pacing statistics, not anything this crate
            // can observe or get wrong.
            let now_dur = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let mut now = timespec_of(now_dur);
            sys::wlr_scene_output_send_frame_done(scene_output, &raw mut now);
        }
        Ok(())
    }

    /// The output's box in layout coordinates: `(x, y, width, height)`.
    /// Added in 0.20.10, alongside [`set_output_position`](Runtime::set_output_position).
    ///
    /// `None` on an unknown or stale id — **an [`OutputId`] is only good for
    /// the [`Backend::run_all`](crate::Backend::run_all) call that announced
    /// it**, the same rule [`set_toplevel_size`](Runtime::set_toplevel_size)
    /// documents for [`ToplevelId`] — or on an id this crate does know but
    /// whose output was never placed in the layout: neither
    /// [`init_output`](Runtime::init_output) (auto placement) nor
    /// [`set_output_position`](Runtime::set_output_position) (explicit
    /// placement) has run for it yet, or
    /// [`init_graphics`](Runtime::init_graphics) itself has not run.
    /// `wlr_output_layout_get_box` reports that case as an empty box —
    /// `width == 0 && height == 0` — rather than a null pointer or an error
    /// code, so that is what this checks to turn it into `None`.
    ///
    /// That check is necessarily ambiguous: this cannot tell "never placed"
    /// apart from "placed, but its current mode is itself `0x0`" — both
    /// report the identical empty box, and so both come back `None` here.
    /// An output has no mode at all until its first successful commit, so
    /// calling this before that point (even after a successful
    /// [`init_output`](Runtime::init_output) or
    /// [`set_output_position`](Runtime::set_output_position)) can observe
    /// the same `None` a placement failure would. Callers that need to know
    /// specifically whether *placement* succeeded should trust
    /// [`set_output_position`](Runtime::set_output_position)'s own return
    /// value for that, rather than inferring it from this method, and should
    /// otherwise wait to call this until after the output's first successful
    /// mode commit.
    pub fn output_layout_box(&self, id: OutputId) -> Option<(i32, i32, i32, i32)> {
        let raw = self.output_ptr(id)?;
        // Copied out and the borrow dropped before the wlroots call below,
        // matching `init_output`/`commit_output`: nothing here can re-enter
        // this crate, but holding a `RefCell` borrow across an FFI call this
        // crate does not control is the one habit worth never forming.
        let layout = self.inner.graphics.borrow().as_ref().map(|g| g.layout)?;

        // SAFETY: a present `outputs` entry names an output still linked
        // into that table — removed synchronously, before wlroots frees it,
        // by `forget_output` — so `raw` is live; `layout` is this runtime's
        // own, created by `init_graphics` and never freed by this crate
        // (see [`Graphics`]'s own doc). `wlr_output_layout_get_box` always
        // fully initialises `dest_box`, including the empty-box case, so
        // reading it back after the call is sound regardless of whether
        // `raw` is in the layout.
        let wbox = unsafe {
            let mut wbox = std::mem::MaybeUninit::<sys::wlr_box>::uninit();
            sys::wlr_output_layout_get_box(layout.as_ptr(), raw.as_ptr(), wbox.as_mut_ptr());
            wbox.assume_init()
        };
        if wbox.width == 0 && wbox.height == 0 {
            None
        } else {
            Some((wbox.x, wbox.y, wbox.width, wbox.height))
        }
    }

    /// Pin the output at an explicit layout position, `(x, y)`, removing
    /// auto placement for it — `wlr_output_layout_add`'s own doc: an output
    /// already in the layout "will become manually configured and will be
    /// moved to the specified coordinates".
    ///
    /// `None` on an unknown or stale id (see
    /// [`output_layout_box`](Runtime::output_layout_box)'s own doc for that
    /// rule) or if [`init_graphics`](Runtime::init_graphics) has not run, or
    /// if wlroots itself rejected the placement. Also `None` before
    /// [`init_output`](Runtime::init_output), which gives the output the
    /// renderer wlroots asserts when it draws the cursor on an output of the
    /// layout.
    ///
    /// Puts back one that [`remove_from_layout`](Runtime::remove_from_layout)
    /// took out, its place in the scene included.
    pub fn set_output_position(&self, id: OutputId, x: i32, y: i32) -> Option<()> {
        let raw = self.output_ptr(id)?;
        // SAFETY: live, as an id only resolves to a tracked output.
        if unsafe { (*raw.as_ptr()).renderer }.is_null() {
            return None;
        }
        let layout = self.inner.graphics.borrow().as_ref().map(|g| g.layout)?;

        // SAFETY: as for `output_layout_box`.
        let layout_output =
            unsafe { sys::wlr_output_layout_add(layout.as_ptr(), raw.as_ptr(), x, y) };
        let layout_output = NonNull::new(layout_output)?;
        if self.inner.out_of_layout.borrow_mut().remove(&id).is_some() {
            self.link_scene_output(raw, layout_output);
        }
        Some(())
    }

    /// Have the scene output of `raw`, if it has one, follow `layout_output`, as
    /// [`init_output`](Runtime::init_output) does. wlroots undoes that when an
    /// output leaves the layout.
    fn link_scene_output(
        &self,
        raw: NonNull<sys::wlr_output>,
        layout_output: NonNull<sys::wlr_output_layout_output>,
    ) {
        let graphics = self.inner.graphics.borrow();
        let graphics = graphics.as_ref().map(|g| (g.scene, g.scene_layout));
        let Some((scene, scene_layout)) = graphics else {
            return;
        };
        // SAFETY: the scene and the scene layout are this runtime's own, and
        // both outputs are live. The caller has just added `layout_output`
        // anew, so nothing is linked to it, nor is the scene output to another:
        // that link went with the layout output before.
        unsafe {
            let scene_output = sys::wlr_scene_get_scene_output(scene.as_ptr(), raw.as_ptr());
            if !scene_output.is_null() {
                sys::wlr_scene_output_layout_add_output(
                    scene_layout.as_ptr(),
                    layout_output.as_ptr(),
                    scene_output,
                );
            }
        }
    }

    /// Take an output out of the layout, as for one that the user disabled: the
    /// pointer does not get there any more, and nothing is captured of it. It
    /// stays in the scene, and [`set_output_position`](Runtime::set_output_position)
    /// puts it back.
    ///
    /// Clients of the output manager are told that it is at `(x, y)`, which
    /// they do not see of one that is disabled, but which one that enables it
    /// without a place then asks for. If they apply something while it stays
    /// disabled, it stays out of the layout, and what they say of its place
    /// replaces that.
    ///
    /// wlroots takes away its `wl_output` global with that. So this is not for
    /// one that is only powered off: clients need the global to power it on.
    ///
    /// `None` on an unknown or stale id, or if
    /// [`init_graphics`](Runtime::init_graphics) has not run. Calling it again
    /// only changes the place.
    pub fn remove_from_layout(&self, id: OutputId, x: i32, y: i32) -> Option<()> {
        let raw = self.output_ptr(id)?;
        let layout = self.inner.graphics.borrow().as_ref().map(|g| g.layout)?;
        self.inner.out_of_layout.borrow_mut().insert(id, (x, y));
        // SAFETY: as for `output_layout_box`. It does nothing if the output is
        // not in the layout.
        unsafe { sys::wlr_output_layout_remove(layout.as_ptr(), raw.as_ptr()) };
        Some(())
    }

    /// Whether [`remove_from_layout`](Runtime::remove_from_layout) took it out.
    pub(crate) fn is_out_of_layout(&self, id: OutputId) -> bool {
        self.inner.out_of_layout.borrow().contains_key(&id)
    }

    /// Ask wlroots to fire [`OutputHandler::frame`](crate::OutputHandler::frame)
    /// for the output this [`OutputId`] names, resolving the id back to its
    /// `*mut wlr_output` the same way
    /// [`output_layout_box`](Runtime::output_layout_box) and
    /// [`set_output_position`](Runtime::set_output_position) do.
    ///
    /// This is the id-keyed sibling of
    /// [`Output::schedule_frame`](crate::Output::schedule_frame): identical
    /// effect (`wlr_output_schedule_frame`), for the callers that hold only an
    /// [`OutputId`] and no live [`Output`](crate::Output) handle — most
    /// notably an output re-enabled through
    /// [`OutputHandler::output_configuration_applied`](crate::OutputHandler::output_configuration_applied),
    /// which is handed heads and ids but no `Output`, and still needs the
    /// one-time kick so a freshly re-enabled output that draws nothing gets its
    /// first `frame` callback and commit.
    ///
    /// Returns `None` on an unknown or stale id (see
    /// [`output_layout_box`](Runtime::output_layout_box)'s own doc for that
    /// rule); `Some(())` once the frame has been scheduled. Infallible past the
    /// id lookup, because `wlr_output_schedule_frame` returns nothing.
    pub fn schedule_frame(&self, id: OutputId) -> Option<()> {
        let raw = self.output_ptr(id)?;
        // SAFETY: a present `outputs` entry names an output still linked into
        // that table (removed synchronously by `forget_output` before wlroots
        // frees it), so `raw` is live. `wlr_output_schedule_frame` only marks
        // the output for a frame; it does not dispatch or re-enter this crate.
        unsafe { sys::wlr_output_schedule_frame(raw.as_ptr()) };
        Some(())
    }

    /// Schedule a frame on every live output, returning how many were kicked.
    ///
    /// The [`schedule_frame`](Runtime::schedule_frame) sibling for the case
    /// where the caller has no particular output in mind and wants the frame
    /// clock advanced everywhere — used to flush pending `wl_surface.frame`
    /// callbacks that would otherwise starve on an undamaged, headless output
    /// (an xwayland window renders its first buffer only once its initial
    /// bufferless commit's frame callback is answered).
    pub fn schedule_frame_all(&self) -> usize {
        let outputs = self.inner.outputs.borrow();
        for raw in outputs.values() {
            // SAFETY: as `schedule_frame` — every value in `outputs` names a
            // live wlr_output (removed synchronously by `forget_output` before
            // wlroots frees it); the call only marks the output for a frame.
            unsafe { sys::wlr_output_schedule_frame(raw.as_ptr()) };
        }
        outputs.len()
    }

    /// Add a solid-colour rect to the scene, at the root, in RGBA where each
    /// channel is 0.0–1.0 and the colour is premultiplied.
    ///
    /// Positioned at (0, 0) until [`set_rect_position`](Runtime::set_rect_position)
    /// says otherwise, and on top of everything already in the scene — call
    /// [`lower_rect_to_bottom`](Runtime::lower_rect_to_bottom) for a
    /// background. And stays above them: root rects are siblings of the
    /// stacking bands (see [`Layer`](crate::Layer)'s banded-tree doc), so
    /// unlike pre-band versions of this scene, a later toplevel no longer
    /// appends above one — an un-lowered root rect now sits permanently
    /// above every toplevel and every layer surface, `Overlay` included.
    ///
    /// **That also swallows pointer input over the rect's area.** Hit
    /// testing resolves to the topmost node, and a scene rect is not a
    /// surface, so a hit on one yields no surface at all: the seat's pointer
    /// focus is cleared and click-to-focus does not reach whatever is drawn
    /// underneath. For a transient overlay (a drag preview) that is usually
    /// harmless, because the consumer's own drag machine is consuming
    /// motion for the rect's whole lifetime; for a *persistent* translucent
    /// overlay it makes the covered area permanently unclickable, and there
    /// is no way to express "above the toplevels, below `Overlay`" through
    /// this method. [`add_rect_in_band`](Runtime::add_rect_in_band)
    /// (0.20.12) is the fix: a rect parented into a band stacks *with* that
    /// band instead of sitting above every band unconditionally. Until a
    /// consumer moves to it, lower a persistent root rect or keep it
    /// transient.
    ///
    /// # Errors
    ///
    /// [`Error::Create`] if wlroots could not create the node, or if
    /// [`init_graphics`](Runtime::init_graphics) has not run yet (there is no
    /// scene to attach the rect to — in that case the payload names this
    /// call rather than a C function, since none ran; match on the variant,
    /// as this doc already tells you to).
    ///
    /// [`Error::Operation`] for a negative `width` or `height`, which
    /// `wlr_scene_rect_create` asserts against.
    pub fn add_rect(&self, width: i32, height: i32, color: [f32; 4]) -> Result<RectId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return Err(Error::Reentrant("scene insertion during a walk"));
        }
        if !Self::non_negative_extent(width, height) {
            return Err(Error::Operation("Runtime::add_rect with a negative size"));
        }
        let scene = {
            let g = self.inner.graphics.borrow();
            match g.as_ref() {
                Some(g) => g.scene,
                // Not `wlr_scene_rect_create`: that call never runs without a
                // scene to attach to, and naming it here would claim a call
                // that did not happen. `Error::Create`'s payload is usually a
                // C function name; this is the one exception, and it names
                // the Rust entry point instead.
                None => return Err(Error::Create("Runtime::add_rect before init_graphics")),
            }
        };
        // Debug-only bug detector, not a safety mechanism a release build
        // relies on — see `RuntimeInner::pinned_display`'s own doc. Skipped
        // entirely (not "passes vacuously") when no `run_all` call is on
        // this thread, since there is then nothing live to compare against.
        if let Some(current) = crate::dispatch::current_display() {
            debug_assert_eq!(
                self.inner.pinned_display.get(),
                current,
                "Runtime reused across a different Display"
            );
        }
        // SAFETY: the scene is this runtime's own and outlives the call;
        // `color` is a live four-float array for the duration of the call,
        // which is all `wlr_scene_rect_create` reads (it copies the value).
        let raw = unsafe {
            sys::wlr_scene_rect_create(
                &raw mut (*scene.as_ptr()).tree,
                width,
                height,
                color.as_ptr(),
            )
        };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_scene_rect_create"))?;
        let id = RectId(next_id());
        self.inner.rects.borrow_mut().insert(
            id,
            RectEntry {
                raw,
                parent: RectParent::Root,
            },
        );
        // SAFETY: `raw` is the node wlroots just created, so it is live and
        // carries no payload of this kind yet. The payload is what drops the
        // row above when a cascade frees the node — see `NodePurge`.
        unsafe {
            self.record_node(
                &raw mut (*raw.as_ptr()).node,
                NodeOrigin::Owned,
                Some(LegacyId::Rect(id)),
            );
        }
        Ok(id)
    }

    /// Add a solid-colour rect parented into `toplevel`'s own scene tree,
    /// in the same premultiplied RGBA [`add_rect`](Runtime::add_rect)
    /// takes. Coordinates given to
    /// [`set_rect_position`](Runtime::set_rect_position) afterward are
    /// relative to the tree's own origin — the same origin
    /// [`set_toplevel_position`](Runtime::set_toplevel_position) moves —
    /// not the scene root's.
    ///
    /// The rect is destroyed automatically when `toplevel` is: wlroots
    /// frees every child of a scene tree recursively when the tree itself
    /// is destroyed, and this crate destroys a toplevel's tree as part of
    /// tearing the toplevel down. Once that happens the returned
    /// [`RectId`] goes stale, the same way a
    /// [`ToplevelId`](crate::ToplevelId) does — every mutator on this page
    /// reports `None` for it from then on, including
    /// [`remove_rect`](Runtime::remove_rect).
    ///
    /// `None` if this runtime has no live toplevel with that id (including
    /// a stale one — see [`set_toplevel_size`](Runtime::set_toplevel_size)'s
    /// doc), for a negative `width` or `height`, or if wlroots could not
    /// create the node.
    pub fn add_rect_in_toplevel(
        &self,
        toplevel: ToplevelId,
        width: i32,
        height: i32,
        color: [f32; 4],
    ) -> Option<RectId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return None;
        }
        if !Self::non_negative_extent(width, height) {
            return None;
        }
        let entry = self.toplevel_entry(toplevel)?;
        // SAFETY: a present entry names a live tree (its destroy callback
        // removes the entry before wlroots frees it); `color` is a live
        // four-float array for the duration of the call, which is all
        // `wlr_scene_rect_create` reads (it copies the value).
        let raw = unsafe {
            sys::wlr_scene_rect_create(entry.tree.as_ptr(), width, height, color.as_ptr())
        };
        let raw = NonNull::new(raw)?;
        let id = RectId(next_id());
        self.inner.rects.borrow_mut().insert(
            id,
            RectEntry {
                raw,
                parent: RectParent::Toplevel(toplevel),
            },
        );
        // SAFETY: as in `add_rect` — a freshly created, live node.
        unsafe {
            self.record_node(
                &raw mut (*raw.as_ptr()).node,
                NodeOrigin::Owned,
                Some(LegacyId::Rect(id)),
            );
        }
        Some(id)
    }

    /// Add a solid-colour rect parented into `band`'s own scene tree, in the
    /// same premultiplied RGBA [`add_rect`](Runtime::add_rect) takes.
    ///
    /// Unlike [`add_rect`](Runtime::add_rect) — which is parented directly
    /// into the scene root, above every band, and so both sits above
    /// everything and swallows pointer input over its area (see that
    /// method's own doc) — a banded rect is a sibling of every
    /// toplevel/layer-surface tree already living in `band`, and so stacks
    /// *with* them: a `Band::Top` rect sits above every toplevel and every
    /// `Background`/`Bottom` layer surface, exactly where a `Top` layer
    /// surface itself would, but still beneath `Band::Overlay`.
    ///
    /// Coordinates given to [`set_rect_position`](Runtime::set_rect_position)
    /// afterward are relative to the band tree's own origin, which for every
    /// band is the scene root's origin (`init_graphics` never positions a
    /// band tree away from `(0, 0)`) — so in practice these coordinates
    /// read the same as [`add_rect`](Runtime::add_rect)'s.
    ///
    /// Removed by [`remove_rect`](Runtime::remove_rect), exactly like a root
    /// rect — **never** by a toplevel dying, even a `Band::Toplevel` rect:
    /// the toplevel band tree itself outlives every toplevel that is ever
    /// parented into it, so a rect parented into the band (a sibling of
    /// each toplevel's own tree) is never a descendant of any one of them.
    ///
    /// # Errors
    ///
    /// [`Error::Create`] if wlroots could not create the node, or if
    /// [`init_graphics`](Runtime::init_graphics) has not run yet — the
    /// identical shape [`add_rect`](Runtime::add_rect)'s own doc describes
    /// for the same case.
    ///
    /// [`Error::Operation`] for a negative `width` or `height`, as for
    /// [`add_rect`](Runtime::add_rect).
    pub fn add_rect_in_band(
        &self,
        band: Band,
        width: i32,
        height: i32,
        color: [f32; 4],
    ) -> Result<RectId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return Err(Error::Reentrant("scene insertion during a walk"));
        }
        if !Self::non_negative_extent(width, height) {
            return Err(Error::Operation(
                "Runtime::add_rect_in_band with a negative size",
            ));
        }
        // Same reasoning as `add_rect`'s identical branch: no
        // `wlr_scene_rect_create` ran, so the payload names this Rust entry
        // point rather than a C function that was never called.
        let tree = self.band_ptr(band).ok_or(Error::Create(
            "Runtime::add_rect_in_band before init_graphics",
        ))?;
        // Debug-only bug detector, not a safety mechanism a release build
        // relies on — see `RuntimeInner::pinned_display`'s own doc and
        // `add_rect`'s identical check just above it in this file.
        if let Some(current) = crate::dispatch::current_display() {
            debug_assert_eq!(
                self.inner.pinned_display.get(),
                current,
                "Runtime reused across a different Display"
            );
        }
        // SAFETY: `tree` names one of the six band trees `init_graphics`
        // created and this runtime owns; it outlives this call. `color` is
        // a live four-float array for the duration of the call, which is
        // all `wlr_scene_rect_create` reads (it copies the value).
        let raw =
            unsafe { sys::wlr_scene_rect_create(tree.as_ptr(), width, height, color.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_scene_rect_create"))?;
        let id = RectId(next_id());
        self.inner.rects.borrow_mut().insert(
            id,
            RectEntry {
                raw,
                parent: RectParent::Band(band),
            },
        );
        // SAFETY: as in `add_rect` — a freshly created, live node.
        unsafe {
            self.record_node(
                &raw mut (*raw.as_ptr()).node,
                NodeOrigin::Owned,
                Some(LegacyId::Rect(id)),
            );
        }
        Ok(id)
    }

    /// Destroy a rect's scene node — a root rect from
    /// [`add_rect`](Runtime::add_rect), one parented into a toplevel via
    /// [`add_rect_in_toplevel`](Runtime::add_rect_in_toplevel), or one
    /// parented into a band via
    /// [`add_rect_in_band`](Runtime::add_rect_in_band).
    ///
    /// `None` if this runtime never issued `rect`, including a rect already
    /// removed (by this call or by its parent toplevel's own teardown) —
    /// double-removal misses cleanly rather than double-destroying the
    /// node.
    ///
    /// Also `None`, having removed nothing, while a
    /// [`with_node`](Runtime::with_node) borrow or a
    /// [`for_each_buffer`](Runtime::for_each_buffer) walk is live — that
    /// borrow's handle would otherwise dangle for the rest of the closure, and
    /// that walk would read a freed `wl_list` link. Only code inside such a
    /// closure can observe this, so it is additive to the published 0.20.5
    /// behaviour rather than a change to it.
    pub fn remove_rect(&self, rect: RectId) -> Option<()> {
        if self.scene_is_being_walked() {
            return None;
        }
        let entry = self.inner.rects.borrow_mut().remove(&rect)?;
        // SAFETY: `entry.raw` came from `add_rect`/`add_rect_in_toplevel`/
        // `add_rect_in_band`, and the table entry naming it is only ever
        // removed once — by this call, or (without a matching destroy; see
        // their own comments) by `forget_toplevel`'s per-toplevel purge or
        // `clear_toplevels`' run-granularity purge (neither of which ever
        // touches a band rect's entry — see `RectParent::Band`'s own doc) —
        // so the node has not been destroyed yet.
        unsafe { sys::wlr_scene_node_destroy(&raw mut (*entry.raw.as_ptr()).node) };
        Some(())
    }

    /// Move a rect. `None` if this runtime never issued `rect`.
    pub fn set_rect_position(&self, rect: RectId, x: i32, y: i32) -> Option<()> {
        let raw = self.rect_ptr(rect)?;
        // SAFETY: `rect_ptr` resolving `rect` means its `RectEntry` is
        // still in the table — the *only* three places that remove a row
        // (`remove_rect`, `forget_toplevel`'s per-toplevel purge, and
        // `clear_toplevels`' run-granularity purge) all drop the row before
        // or at the moment they establish the node is going away, and none
        // of them destroy a node while leaving its row behind. So a
        // resolvable id names a node wlroots has not yet destroyed,
        // regardless of whether it came from `add_rect` or
        // `add_rect_in_toplevel`.
        unsafe { sys::wlr_scene_node_set_position(&raw mut (*raw.as_ptr()).node, x, y) };
        Some(())
    }

    /// Raise a rect above its siblings in whatever tree it is parented into —
    /// the node counterpart of [`raise_toplevel`](Runtime::raise_toplevel), for
    /// a band-parented decoration rect that has to ride its window's z-order.
    /// `None` if this runtime never issued `rect`, and (also `None`, raising
    /// nothing) while a scene walk is live, for the same
    /// [`raise_toplevel`](Runtime::raise_toplevel) reason.
    pub fn raise_rect(&self, rect: RectId) -> Option<()> {
        if self.scene_is_being_walked() {
            return None;
        }
        let raw = self.rect_ptr(rect)?;
        // SAFETY: as for `set_rect_position` — a resolvable id names a node
        // wlroots has not destroyed.
        unsafe { sys::wlr_scene_node_raise_to_top(&raw mut (*raw.as_ptr()).node) };
        Some(())
    }

    /// Resize a rect. `None` if this runtime never issued `rect`, or for a
    /// negative `width` or `height`, which `wlr_scene_rect_set_size` asserts
    /// against; the rect then keeps its size.
    pub fn set_rect_size(&self, rect: RectId, width: i32, height: i32) -> Option<()> {
        if !Self::non_negative_extent(width, height) {
            return None;
        }
        let raw = self.rect_ptr(rect)?;
        // SAFETY: as for `set_rect_position` — see that call's own comment
        // for the current (post-`remove_rect`) argument.
        unsafe { sys::wlr_scene_rect_set_size(raw.as_ptr(), width, height) };
        Some(())
    }

    /// Recolour a rect, in the same premultiplied RGBA
    /// [`add_rect`](Runtime::add_rect) takes. `None` if this runtime never
    /// issued `rect`.
    pub fn set_rect_color(&self, rect: RectId, color: [f32; 4]) -> Option<()> {
        let raw = self.rect_ptr(rect)?;
        // SAFETY: as for `set_rect_position`; `color` is additionally live
        // for the call and wlroots copies it rather than retaining the
        // pointer.
        unsafe { sys::wlr_scene_rect_set_color(raw.as_ptr(), color.as_ptr()) };
        Some(())
    }

    /// Put a rect behind everything else in the scene. `None` if this runtime
    /// never issued `rect`.
    pub fn lower_rect_to_bottom(&self, rect: RectId) -> Option<()> {
        // Refused while a scene borrow or buffer walk is live. wlroots
        // iterates with `wl_list_for_each`, not the `_safe` variant, so
        // unlinking a node and reinserting it elsewhere mid-walk leaves the
        // iteration reading `link.next` from where the node used to be — it
        // silently stops early rather than crashing, which is worse. The
        // destroy calls refuse for this reason; the restacks unlink just as
        // thoroughly and did not, until this was added alongside them.
        if self.scene_is_being_walked() {
            return None;
        }
        let raw = self.rect_ptr(rect)?;
        // SAFETY: as for `set_rect_position`.
        unsafe { sys::wlr_scene_node_lower_to_bottom(&raw mut (*raw.as_ptr()).node) };
        Some(())
    }

    /// The rect `id` names, with the table borrow released before returning —
    /// every caller then re-enters wlroots, which can emit a signal, which can
    /// take this same `RefCell` mutably.
    fn rect_ptr(&self, id: RectId) -> Option<NonNull<sys::wlr_scene_rect>> {
        self.inner.rects.borrow().get(&id).map(|e| e.raw)
    }

    /// Test-only: whether `rect`'s own node is currently parented directly
    /// under `band`'s tree. `false` for an unknown `rect`, mirroring every
    /// other by-id query in this crate rather than panicking.
    ///
    /// `#[cfg(test)]` rather than exported: this is the same "read
    /// `node.parent` back" assertion
    /// `reparent_layer_surface_if_changed_moves_the_tree_only_when_the_layer_changed`
    /// makes for a layer surface's tree, applied to a rect's node instead,
    /// and every caller of it lives in this module's own `mod tests` (which
    /// can already reach private fields directly — this exists purely to
    /// give `add_rect_in_band`'s own test a name to call through `Runtime`,
    /// the same surface its assertion is really about).
    #[cfg(test)]
    fn rect_is_in_band(&self, rect: RectId, band: NonNull<sys::wlr_scene_tree>) -> bool {
        let Some(raw) = self.rect_ptr(rect) else {
            return false;
        };
        // SAFETY: `rect_ptr` resolving `rect` means its node has not been
        // destroyed yet — the same argument `set_rect_position`'s own
        // comment makes for reading a resolvable rect's node.
        unsafe { (*raw.as_ptr()).node.parent == band.as_ptr() }
    }

    /// Add a scene node showing owned RGBA8888 pixels (bytes R, G, B, A per
    /// pixel, row-major, stride = `width * 4`), at the root, at (0, 0) until
    /// [`set_buffer_position`](Runtime::set_buffer_position) says otherwise
    /// and on top of everything already in the scene — call
    /// [`lower_buffer_to_bottom`](Runtime::lower_buffer_to_bottom) for a
    /// background. And stays above them: root buffers are siblings of the
    /// stacking bands (see [`Layer`](crate::Layer)'s banded-tree doc), so
    /// unlike pre-band versions of this scene, a later toplevel no longer
    /// appends above one — an un-lowered root buffer now sits permanently
    /// above every toplevel and every layer surface, `Overlay` included,
    /// and swallows pointer input over its area exactly as an un-lowered
    /// root rect does. See [`add_rect`](Runtime::add_rect)'s own paragraph
    /// on that (and on the planned additive `add_rect_in_band` fix); the
    /// mechanism and the consequence are identical for buffers.
    ///
    /// Pixels are copied: `rgba` need not outlive this call.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] if `rgba.len() != (width * height * 4) as usize`,
    /// either dimension is less than 1, or `width` is large enough that
    /// `width * 4` would overflow `i32` (`> i32::MAX / 4`, around 512M
    /// pixels wide) — all checked before anything is allocated or handed to
    /// wlroots. [`Error::Create`] if
    /// [`init_graphics`](Runtime::init_graphics) has not run yet (mirroring
    /// [`add_rect`](Runtime::add_rect); see that method's own doc for why
    /// this names the Rust entry point rather than a C function), or if
    /// wlroots could not create the node.
    pub fn add_buffer(&self, width: i32, height: i32, rgba: &[u8]) -> Result<BufferId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return Err(Error::Reentrant("scene insertion during a walk"));
        }
        if !crate::buffer::validate_pixels(width, height, rgba.len()) {
            return Err(Error::Operation("pixel buffer dimensions or length"));
        }
        let scene = {
            let g = self.inner.graphics.borrow();
            match g.as_ref() {
                Some(g) => g.scene,
                None => return Err(Error::Create("Runtime::add_buffer before init_graphics")),
            }
        };
        let buf = create_pixel_buffer(width, height, rgba);
        // SAFETY: the scene is this runtime's own and outlives the call;
        // `buf` is a freshly leaked, fully initialised `wlr_buffer` from
        // `create_pixel_buffer`, at `n_locks == 0` and not yet dropped. On
        // success `wlr_scene_buffer_create` takes its own consumer lock on
        // `buf` before this returns; on failure it never does. Either way
        // `wlr_buffer_drop` below is the correct, unconditional next call —
        // see `buffer.rs`'s own "Refcount story" doc for the full argument,
        // including why this never leaks or double-frees on the failure
        // path.
        let node = unsafe { sys::wlr_scene_buffer_create(&raw mut (*scene.as_ptr()).tree, buf) };
        // SAFETY: as above — releases this call's own producer reference,
        // regardless of whether `wlr_scene_buffer_create` succeeded.
        let pixels = unsafe {
            let pixels = PixelLock::new(buf);
            sys::wlr_buffer_drop(buf);
            pixels
        };
        let node = NonNull::new(node).ok_or(Error::Create("wlr_scene_buffer_create"))?;
        let id = BufferId(next_id());
        self.inner.buffers.borrow_mut().insert(
            id,
            BufferEntry {
                node,
                parent: None,
                pixels,
            },
        );
        // SAFETY: as in `add_rect` — a freshly created, live node.
        unsafe {
            self.record_node(
                &raw mut (*node.as_ptr()).node,
                NodeOrigin::Owned,
                Some(LegacyId::Buffer(id)),
            );
        }
        Ok(id)
    }

    /// Add a pixel buffer parented into `toplevel`'s own scene tree, in the
    /// same RGBA shape [`add_buffer`](Runtime::add_buffer) takes.
    /// Coordinates given to
    /// [`set_buffer_position`](Runtime::set_buffer_position) afterward are
    /// relative to the tree's own origin, not the scene root's.
    ///
    /// The buffer node is destroyed automatically when `toplevel` is, the
    /// same way [`add_rect_in_toplevel`](Runtime::add_rect_in_toplevel)'s
    /// rects are — see that method's own doc for the detail. Once that
    /// happens the returned [`BufferId`] goes stale, and every mutator on
    /// this page reports `None` for it from then on.
    ///
    /// `None` if this runtime has no live toplevel with that id (including a
    /// stale one), or on any of [`add_buffer`](Runtime::add_buffer)'s error
    /// conditions (wrong pixel length, a non-positive or overflow-prone
    /// dimension, or wlroots refusing to create the node).
    pub fn add_buffer_in_toplevel(
        &self,
        toplevel: ToplevelId,
        width: i32,
        height: i32,
        rgba: &[u8],
    ) -> Option<BufferId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return None;
        }
        // Resolve `toplevel` before validating pixels: a stale/unknown id is
        // the routine, expected `None` this method's own doc promises, but a
        // caller passing bad dimensions or a mismatched `rgba` length against
        // a *live* toplevel is a caller bug. Validating first would collapse
        // both into the same silent `None`, hiding the caller bug behind the
        // benign one; resolving the id first keeps the two apart — the
        // `debug_assert!` below is what actually surfaces the caller-bug
        // case in a debug build (mirrors `create_pixel_buffer`'s own
        // precedent).
        let entry = self.toplevel_entry(toplevel)?;
        debug_assert!(
            crate::buffer::validate_pixels(width, height, rgba.len()),
            "add_buffer_in_toplevel called with invalid pixel dimensions or length"
        );
        if !crate::buffer::validate_pixels(width, height, rgba.len()) {
            return None;
        }
        let buf = create_pixel_buffer(width, height, rgba);
        // SAFETY: a present entry names a live tree (its destroy callback
        // removes the entry before wlroots frees it); the refcount argument
        // for the `wlr_buffer_drop` pairing is identical to `add_buffer`'s —
        // see that method's own comment and `buffer.rs`'s module doc.
        let node = unsafe { sys::wlr_scene_buffer_create(entry.tree.as_ptr(), buf) };
        // SAFETY: as for `add_buffer`.
        let pixels = unsafe {
            let pixels = PixelLock::new(buf);
            sys::wlr_buffer_drop(buf);
            pixels
        };
        let node = NonNull::new(node)?;
        let id = BufferId(next_id());
        self.inner.buffers.borrow_mut().insert(
            id,
            BufferEntry {
                node,
                parent: Some(toplevel),
                pixels,
            },
        );
        // SAFETY: as in `add_rect` — a freshly created, live node.
        unsafe {
            self.record_node(
                &raw mut (*node.as_ptr()).node,
                NodeOrigin::Owned,
                Some(LegacyId::Buffer(id)),
            );
        }
        Some(id)
    }

    /// Add a pixel buffer parented into `band`'s own scene tree, the buffer
    /// counterpart of [`add_rect_in_band`](Runtime::add_rect_in_band). Like a
    /// band rect — and unlike [`add_buffer_in_toplevel`](Runtime::add_buffer_in_toplevel) —
    /// it is a sibling of every toplevel/xwayland/layer-surface tree in that
    /// band, so it stacks *with* them, and it is **never** purged by a toplevel
    /// dying: only [`remove_buffer`](Runtime::remove_buffer) or tearing down the
    /// scene destroys it (its `parent` is recorded as `None`, exactly as a root
    /// buffer's is, since neither is a descendant of any single toplevel).
    ///
    /// This is what lets a compositor paint server-side decorations for an X11
    /// window, whose scene node lives directly in [`Band::Toplevel`] rather than
    /// in a per-toplevel tree.
    ///
    /// Coordinates given to [`set_buffer_position`](Runtime::set_buffer_position)
    /// afterward are relative to the band tree's own origin, which for every
    /// band is the scene root's origin.
    ///
    /// `None` on any of [`add_buffer`](Runtime::add_buffer)'s error conditions
    /// (wrong pixel length, a non-positive or overflow-prone dimension, no
    /// graphics yet, or wlroots refusing the node), and refused (also `None`)
    /// while a scene walk is live, for the identical reason
    /// [`add_buffer_in_toplevel`](Runtime::add_buffer_in_toplevel) is.
    pub fn add_buffer_in_band(
        &self,
        band: Band,
        width: i32,
        height: i32,
        rgba: &[u8],
    ) -> Option<BufferId> {
        if self.scene_is_being_walked() {
            return None;
        }
        if !crate::buffer::validate_pixels(width, height, rgba.len()) {
            return None;
        }
        let band_tree = self.band_ptr(band)?;
        let buf = create_pixel_buffer(width, height, rgba);
        // SAFETY: the band tree is created by `init_graphics` and lives for the
        // whole scene's life; the `wlr_buffer_drop` pairing is identical to
        // `add_buffer`'s — see that method's own comment and `buffer.rs`.
        let node = unsafe { sys::wlr_scene_buffer_create(band_tree.as_ptr(), buf) };
        // SAFETY: as for `add_buffer`.
        let pixels = unsafe {
            let pixels = PixelLock::new(buf);
            sys::wlr_buffer_drop(buf);
            pixels
        };
        let node = NonNull::new(node)?;
        let id = BufferId(next_id());
        self.inner.buffers.borrow_mut().insert(
            id,
            BufferEntry {
                node,
                parent: None,
                pixels,
            },
        );
        // SAFETY: as in `add_rect` — a freshly created, live node.
        unsafe {
            self.record_node(
                &raw mut (*node.as_ptr()).node,
                NodeOrigin::Owned,
                Some(LegacyId::Buffer(id)),
            );
        }
        Some(id)
    }

    /// Replace a buffer node's pixels (and intrinsic size) with a fresh
    /// copy, in the same RGBA shape [`add_buffer`](Runtime::add_buffer)
    /// takes.
    ///
    /// `None` if this runtime never issued `buffer`, or on
    /// [`add_buffer`](Runtime::add_buffer)'s validation error conditions
    /// (wrong pixel length, or a non-positive or overflow-prone dimension).
    ///
    /// Safe to call from a handler at any point, including while a frame is
    /// mid-render: the swap this performs (`wlr_scene_buffer_set_buffer`,
    /// below) can never land inside a renderer's own
    /// `begin_data_ptr_access`/`end_data_ptr_access` bracket on the *old*
    /// buffer, because this crate's whole event loop is single-threaded and
    /// no renderer call that opens such a bracket re-enters handler code —
    /// see `buffer.rs`'s module doc for the fuller argument. If either of
    /// those two facts ever stopped holding (a second thread, or a render
    /// callback that calls back into a handler), this call could race a
    /// renderer reading through the pointer `pixel_begin_data_ptr_access`
    /// handed out for the buffer being replaced.
    pub fn update_buffer(
        &self,
        buffer: BufferId,
        width: i32,
        height: i32,
        rgba: &[u8],
    ) -> Option<()> {
        // Resolve `buffer` before validating pixels — same reasoning as
        // `add_buffer_in_toplevel`'s identical reordering: a stale id must
        // stay a silent `None`, but bad dimensions against a *live* buffer
        // is a caller bug the `debug_assert!` below surfaces in a debug
        // build instead of silently folding into the same `None`.
        let node = self.buffer_ptr(buffer)?;
        debug_assert!(
            crate::buffer::validate_pixels(width, height, rgba.len()),
            "update_buffer called with invalid pixel dimensions or length"
        );
        if !crate::buffer::validate_pixels(width, height, rgba.len()) {
            return None;
        }
        let buf = create_pixel_buffer(width, height, rgba);
        // SAFETY: `buffer_ptr` resolving `buffer` means its `BufferEntry` is
        // still in the table, so `node` names a node wlroots has not yet
        // destroyed (see `buffer_ptr`'s own doc for the fuller argument,
        // mirroring `rect_ptr`'s). `wlr_scene_buffer_set_buffer` locks `buf`
        // (its own new consumer reference) and unlocks whatever buffer the
        // node held before, exactly mirroring the create-time handoff —
        // see `buffer.rs`'s module doc. That unlock cannot race a renderer
        // still reading the old buffer's data pointer — see this method's
        // own doc above.
        unsafe { sys::wlr_scene_buffer_set_buffer(node.as_ptr(), buf) };
        // SAFETY: as above — releases this call's own producer reference, once
        // there is a lock.
        let pixels = unsafe {
            let pixels = PixelLock::new(buf);
            sys::wlr_buffer_drop(buf);
            pixels
        };
        let old = {
            let mut buffers = self.inner.buffers.borrow_mut();
            let entry = buffers.get_mut(&buffer);
            entry.and_then(|entry| std::mem::replace(&mut entry.pixels, pixels))
        };
        drop(old);
        Some(())
    }

    /// Move a buffer node. `None` if this runtime never issued `buffer`.
    pub fn set_buffer_position(&self, buffer: BufferId, x: i32, y: i32) -> Option<()> {
        let node = self.buffer_ptr(buffer)?;
        // SAFETY: as for `update_buffer`.
        unsafe { sys::wlr_scene_node_set_position(&raw mut (*node.as_ptr()).node, x, y) };
        Some(())
    }

    /// Raise a buffer node above its siblings — the buffer counterpart of
    /// [`raise_rect`](Runtime::raise_rect), for a band-parented decoration
    /// glyph/title buffer that has to ride its window's z-order. `None` if this
    /// runtime never issued `buffer`, and (also `None`) while a scene walk is
    /// live.
    pub fn raise_buffer(&self, buffer: BufferId) -> Option<()> {
        if self.scene_is_being_walked() {
            return None;
        }
        let node = self.buffer_ptr(buffer)?;
        // SAFETY: as for `set_buffer_position`.
        unsafe { sys::wlr_scene_node_raise_to_top(&raw mut (*node.as_ptr()).node) };
        Some(())
    }

    /// Scale a buffer node's on-screen size independently of its pixel
    /// size. `None` if this runtime never issued `buffer`, **or if either
    /// `width` or `height` is negative** — `wlr_scene_buffer_set_dest_size`
    /// asserts both are non-negative, and an assert failure aborts the
    /// process, so this is checked first rather than handed through. (Zero
    /// is accepted and passed on: wlroots documents zero as "use the
    /// buffer's own size", not as an error.)
    pub fn set_buffer_dest_size(&self, buffer: BufferId, width: i32, height: i32) -> Option<()> {
        if width < 0 || height < 0 {
            return None;
        }
        let node = self.buffer_ptr(buffer)?;
        // SAFETY: as for `update_buffer`. `width`/`height` are checked
        // non-negative just above, which is `wlr_scene_buffer_set_dest_size`'s
        // own precondition (violating it is an assert-abort in wlroots, not
        // memory-unsafety, but this crate's own "panic-free public fn" rule
        // treats an abort the same way a panic would be).
        unsafe { sys::wlr_scene_buffer_set_dest_size(node.as_ptr(), width, height) };
        Some(())
    }

    /// Put a buffer node behind everything else in the scene. `None` if
    /// this runtime never issued `buffer`.
    pub fn lower_buffer_to_bottom(&self, buffer: BufferId) -> Option<()> {
        // Refused while a scene borrow or buffer walk is live. wlroots
        // iterates with `wl_list_for_each`, not the `_safe` variant, so
        // unlinking a node and reinserting it elsewhere mid-walk leaves the
        // iteration reading `link.next` from where the node used to be — it
        // silently stops early rather than crashing, which is worse. The
        // destroy calls refuse for this reason; the restacks unlink just as
        // thoroughly and did not, until this was added alongside them.
        if self.scene_is_being_walked() {
            return None;
        }
        let node = self.buffer_ptr(buffer)?;
        // SAFETY: as for `update_buffer`.
        unsafe { sys::wlr_scene_node_lower_to_bottom(&raw mut (*node.as_ptr()).node) };
        Some(())
    }

    /// Destroy a buffer node's scene node, whether it is a root buffer from
    /// [`add_buffer`](Runtime::add_buffer) or one parented into a toplevel
    /// via [`add_buffer_in_toplevel`](Runtime::add_buffer_in_toplevel).
    ///
    /// `None` if this runtime never issued `buffer`, including one already
    /// removed (by this call or by its parent toplevel's own teardown) —
    /// double-removal misses cleanly rather than double-destroying the
    /// node.
    ///
    /// Also `None`, having removed nothing, while a
    /// [`with_node`](Runtime::with_node) borrow or a
    /// [`for_each_buffer`](Runtime::for_each_buffer) walk is live — see
    /// [`remove_rect`](Runtime::remove_rect)'s own note.
    pub fn remove_buffer(&self, buffer: BufferId) -> Option<()> {
        if self.scene_is_being_walked() {
            return None;
        }
        let entry = self.inner.buffers.borrow_mut().remove(&buffer)?;
        // SAFETY: `entry.node` came from `add_buffer`/`add_buffer_in_toplevel`
        // and the table entry naming it is only ever removed once — by this
        // call, or (without a matching destroy; see their own comments) by
        // `forget_toplevel`'s per-toplevel purge or `clear_toplevels`'
        // run-granularity purge — so the node has not been destroyed yet.
        // Destroying the node unlocks its buffer, which — since this
        // module's own handoff already dropped the producer's reference —
        // is what finally frees it (see `buffer.rs`'s module doc).
        unsafe { sys::wlr_scene_node_destroy(&raw mut (*entry.node.as_ptr()).node) };
        Some(())
    }

    /// The buffer node `id` names, with the table borrow released before
    /// returning — every caller then re-enters wlroots, which can emit a
    /// signal, which can take this same `RefCell` mutably.
    fn buffer_ptr(&self, id: BufferId) -> Option<NonNull<sys::wlr_scene_buffer>> {
        self.inner.buffers.borrow().get(&id).map(|e| e.node)
    }

    // ---------------------------------------------------------------------
    // Scene nodes (0.20.19)
    //
    // Every id in this section is addon-backed: the node carries a payload
    // whose `Drop` wlroots runs when it frees the node, including for every
    // node of a recursive destroy cascade. That is what makes a stale
    // `NodeId` miss cleanly rather than name freed memory, and it is why none
    // of these methods needs the parent tracking `RectEntry` still carries
    // for the frozen 0.20.1 rect API.
    // ---------------------------------------------------------------------

    /// Attach a fresh [`NodeId`] to `node` and record it.
    ///
    /// `None` only for a null `node`, which is how wlroots reports a failed
    /// constructor.
    ///
    /// # Safety
    ///
    /// A non-null `node` must point at a live `wlr_scene_node` that does not
    /// already carry one of this crate's node payloads — `wlr_addon_init`
    /// `assert()`s on a duplicate and aborts (see `addon.rs`).
    unsafe fn record_node(
        &self,
        node: *mut sys::wlr_scene_node,
        origin: NodeOrigin,
        legacy: Option<LegacyId>,
    ) -> Option<NodeId> {
        let raw = NonNull::new(node)?;
        // SAFETY: forwarded from this function's own contract.
        let (id, alive) = unsafe { attach_node_id(node, &self.inner, legacy) };
        self.inner
            .nodes
            .borrow_mut()
            .insert(id, NodeEntry { raw, origin, alive });
        Some(id)
    }

    /// The id attached to `node`, minting one if it has none.
    ///
    /// Idempotent, and that is a requirement rather than an optimisation:
    /// [`node_at`](Runtime::node_at) and the children walk reach nodes that
    /// may already be tracked, and a second `wlr_addon_init` under the same
    /// `(owner, impl)` pair aborts the process.
    ///
    /// # Safety
    ///
    /// `node` must point at a live `wlr_scene_node`.
    unsafe fn ensure_node_id(
        &self,
        node: *mut sys::wlr_scene_node,
        origin: NodeOrigin,
    ) -> Option<NodeId> {
        // SAFETY: forwarded.
        if let Some(id) = unsafe { find_node_id(node) } {
            return Some(id);
        }
        // SAFETY: forwarded; the lookup above established that `node` carries
        // no payload of this kind yet.
        unsafe { self.record_node(node, origin, None) }
    }

    /// The row `id` names, or `None` if the node is gone.
    ///
    /// The liveness flag, not the row's presence, is the authority: the row
    /// removal in the destroy hook is best-effort, the flag is not (see
    /// `NodePurge`'s own `Drop`).
    fn node_entry(&self, id: NodeId) -> Option<NodeEntry> {
        let entry = self.inner.nodes.borrow().get(&id).cloned()?;
        entry.alive.get().then_some(entry)
    }

    /// `id`'s node, whatever it belongs to. Reads only; see the
    /// [`scene`](crate::scene) module docs for what that excludes.
    fn node_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_node>> {
        Some(self.node_entry(id)?.raw)
    }

    /// `id`'s node, if this crate created it on a consumer's instruction.
    ///
    /// The gate on every *structural* change. Restacking or destroying a node
    /// wlroots owns — a toplevel's tree, a layer surface's tree, a drag icon —
    /// would desynchronise the placement bookkeeping
    /// [`raise_toplevel`](Runtime::raise_toplevel) and
    /// `reparent_layer_surface_if_changed` maintain, and destroying a band or
    /// the scene root would invalidate half this crate's tables at once.
    fn owned_node_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_node>> {
        let entry = self.node_entry(id)?;
        if self.is_locked_lock_band_descendant(entry.raw) {
            return None;
        }
        (entry.origin == NodeOrigin::Owned).then_some(entry.raw)
    }

    /// Whether the scene graph must not be restructured right now.
    ///
    /// Two independent reasons, and every gate needs both — which is why they
    /// are asked in one place. This test was hand-copied into twenty-one
    /// methods, each with its own comment, and the copies were where the gaps
    /// lived: the ones that unlink a node had it, the ones that insert one did
    /// not, and neither kind knew about foreign frames at all.
    ///
    /// A **live handle borrow** (`node_borrows`): a closure is holding a
    /// `SceneNode<'_>` or a sibling, and destroying the node it names leaves it
    /// dangling.
    ///
    /// A **foreign frame** ([`crate::dispatch::in_foreign_frame`]): wlroots is
    /// running our code from inside one of its own calls — a `for_each_buffer`
    /// visitor, a scene-output commit, a timeline waiter — and its list walks
    /// use `wl_list_for_each`, not the `_safe` form. Its cursor holds a raw
    /// `next`, so unlinking is a use-after-free inside its recursion and
    /// inserting silently rewires the tail it is about to reach.
    pub(crate) fn scene_is_being_walked(&self) -> bool {
        self.inner.node_borrows.get() != 0 || crate::dispatch::in_foreign_frame()
    }

    /// Whether `raw` is the [`Band::Lock`] band or anything beneath it, while
    /// a lock is actually held.
    ///
    /// Lock surfaces, and whatever the compositor shows with them, live in that
    /// band, and hiding or destroying one leaves the user at a blank screen.
    /// Safe code reaches them in two calls: `band_node(Band::Lock)` and
    /// `node_children`.
    ///
    /// Walks wlroots' own `parent` chain rather than this crate's tables,
    /// because that chain is what actually decides what draws over what — a
    /// node reparented into the band by any route inherits the rule.
    fn is_locked_lock_band_descendant(&self, raw: NonNull<sys::wlr_scene_node>) -> bool {
        if !self.is_session_locked() {
            return false;
        }
        let Some(band) = self.band_ptr(Band::Lock) else {
            return false;
        };
        // SAFETY: `band_ptr` returns this runtime's own scene tree, live for as
        // long as its graphics are; taking the address of its embedded `node`
        // reads nothing.
        let band_node: *mut sys::wlr_scene_node = unsafe { &raw mut (*band.as_ptr()).node };
        let mut cursor: *mut sys::wlr_scene_node = raw.as_ptr();
        loop {
            if std::ptr::eq(cursor, band_node) {
                return true;
            }
            // SAFETY: `cursor` is a live node — the caller resolved it, and each
            // step moves to its parent tree, which outlives its children.
            let parent = unsafe { (*cursor).parent };
            if parent.is_null() {
                return false;
            }
            // SAFETY: `parent` is a live `wlr_scene_tree` whose `node` is
            // embedded by value.
            cursor = unsafe { &raw mut (*parent).node };
        }
    }

    /// `id`'s node, if moving or restyling it is allowed — nodes this crate
    /// created, and only those.
    ///
    /// Excludes `Protected` because a band tree's origin is `(0, 0)` by
    /// construction and [`add_rect_in_band`](Runtime::add_rect_in_band)'s
    /// documented coordinate space depends on it staying there.
    ///
    /// Excludes `Foreign` because those nodes belong to wlroots or to another
    /// part of this crate — a toplevel's tree, a layer surface's tree, a
    /// client's surface node — and this crate keeps placement bookkeeping for
    /// them that a direct move would silently invalidate. `scene`'s module
    /// doc has always promised that "every mutator on a protected or foreign
    /// node returns `None`"; this used to test only for `Protected`, so the
    /// promise held for half the nodes it named and
    /// [`set_node_position`](Runtime::set_node_position) could walk a
    /// toplevel's own tree out from under
    /// [`set_toplevel_position`](Runtime::set_toplevel_position) and
    /// [`raise_toplevel`](Runtime::raise_toplevel). Restack those through the
    /// toplevel and layer APIs, which update the bookkeeping as they go.
    fn movable_node_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_node>> {
        let entry = self.node_entry(id)?;
        if self.is_locked_lock_band_descendant(entry.raw) {
            return None;
        }
        (entry.origin == NodeOrigin::Owned).then_some(entry.raw)
    }

    /// `id`'s node as a tree, or `None` if it is not one.
    fn node_tree_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_tree>> {
        let raw = self.node_ptr(id)?;
        // SAFETY: a resolvable id names a live node.
        if NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ }) != Some(NodeKind::Tree) {
            return None;
        }
        // SAFETY: the tag says this node is a tree, which is
        // `wlr_scene_tree_from_node`'s whole precondition.
        NonNull::new(unsafe { sys::wlr_scene_tree_from_node(raw.as_ptr()) })
    }

    /// `id`'s node as a rect, if it is one and may be restyled.
    fn movable_rect_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_rect>> {
        let raw = self.movable_node_ptr(id)?;
        // SAFETY: a resolvable id names a live node.
        if NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ }) != Some(NodeKind::Rect) {
            return None;
        }
        // SAFETY: the tag says this node is a rect.
        NonNull::new(unsafe { sys::wlr_scene_rect_from_node(raw.as_ptr()) })
    }

    /// `id`'s node as a buffer node, if it is one and may be restyled.
    fn movable_scene_buffer_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_buffer>> {
        let raw = self.movable_node_ptr(id)?;
        // SAFETY: a resolvable id names a live node.
        if NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ }) != Some(NodeKind::Buffer) {
            return None;
        }
        // SAFETY: the tag says this node is a buffer node.
        NonNull::new(unsafe { sys::wlr_scene_buffer_from_node(raw.as_ptr()) })
    }

    /// The scene root's id. `None` before
    /// [`init_graphics`](Runtime::init_graphics) has run.
    ///
    /// Readable, and [`set_node_enabled`](Runtime::set_node_enabled) works on
    /// it; nothing may destroy, restack or reparent it.
    pub fn scene_root_node(&self) -> Option<NodeId> {
        let scene = self.scene_ptr()?;
        // SAFETY: the scene is this runtime's own and lives for the process.
        unsafe { find_node_id(&raw const (*scene.as_ptr()).tree.node) }
    }

    /// `band`'s tree, as a node id. `None` before
    /// [`init_graphics`](Runtime::init_graphics) has run.
    ///
    /// This is the parent to hand
    /// [`create_tree_under`](Runtime::create_tree_under) or
    /// [`create_rect`](Runtime::create_rect) when the new node should stack
    /// *with* a band rather than float above every one of them — see
    /// [`add_rect`](Runtime::add_rect)'s own doc for that trap.
    pub fn band_node(&self, band: Band) -> Option<NodeId> {
        let tree = self.band_ptr(band)?;
        // SAFETY: a band tree is this runtime's own and lives for the process.
        unsafe { find_node_id(&raw const (*tree.as_ptr()).node) }
    }

    /// The node id of a rect made with the 0.20.1 API.
    ///
    /// [`RectId`]'s representation is frozen and is not a node id, but the
    /// node underneath one is tracked like any other — this is the bridge, so
    /// a rect from [`add_rect`](Runtime::add_rect) can be restacked and
    /// reparented through the node API. `None` for an unknown or stale
    /// `rect`.
    pub fn rect_node(&self, rect: RectId) -> Option<NodeId> {
        let raw = self.rect_ptr(rect)?;
        // SAFETY: `rect_ptr` resolving means the node has not been destroyed —
        // the same argument `set_rect_position`'s own comment makes.
        unsafe { find_node_id(&raw const (*raw.as_ptr()).node) }
    }

    /// The node id of a pixel buffer made with the 0.20.3 API.
    ///
    /// The [`BufferId`] half of [`rect_node`](Runtime::rect_node); see that
    /// method's doc. `None` for an unknown or stale `buffer`.
    pub fn buffer_node(&self, buffer: BufferId) -> Option<NodeId> {
        let raw = self.buffer_ptr(buffer)?;
        // SAFETY: `buffer_ptr` resolving means the node has not been destroyed.
        unsafe { find_node_id(&raw const (*raw.as_ptr()).node) }
    }

    /// Create an empty scene tree as a direct child of `band`.
    ///
    /// The new tree is that band's topmost child until something says
    /// otherwise: wlroots appends every new node at the end of its parent's
    /// child list.
    ///
    /// `None` before [`init_graphics`](Runtime::init_graphics) has run, or if
    /// wlroots could not create the tree.
    pub fn create_tree_in_band(&self, band: Band) -> Option<NodeId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return None;
        }
        let parent = self.band_ptr(band)?;
        // SAFETY: `parent` is one of the six band trees `init_graphics`
        // created and this runtime owns; it outlives the call.
        let tree = unsafe { sys::wlr_scene_tree_create(parent.as_ptr()) };
        let tree = NonNull::new(tree)?;
        // SAFETY: `tree` is the tree wlroots just created, so nothing has had
        // the chance to attach a payload of this kind to it.
        unsafe { self.record_node(&raw mut (*tree.as_ptr()).node, NodeOrigin::Owned, None) }
    }

    /// Create an empty scene tree as a direct child of `parent`.
    ///
    /// `None` if `parent` is unknown, stale, or not a tree — a rect and a
    /// buffer node have no children, and asking is not an error.
    pub fn create_tree_under(&self, parent: NodeId) -> Option<NodeId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return None;
        }
        let parent = self.node_tree_ptr(parent)?;
        // SAFETY: a resolvable id names a live tree.
        let tree = unsafe { sys::wlr_scene_tree_create(parent.as_ptr()) };
        let tree = NonNull::new(tree)?;
        // SAFETY: as in `create_tree_in_band`.
        unsafe { self.record_node(&raw mut (*tree.as_ptr()).node, NodeOrigin::Owned, None) }
    }

    /// Destroy `node` and, recursively, every descendant.
    ///
    /// wlroots has no "orphan the children" mode; the cascade is the only
    /// behaviour. Every descendant's id misses cleanly afterwards — each node
    /// carries the addon payload whose destructor drops its row, and wlroots
    /// runs those for the whole cascade.
    ///
    /// `None`, having destroyed nothing, when:
    ///
    /// * `node` is unknown or already destroyed — a double destroy misses
    ///   cleanly rather than double-freeing;
    /// * `node` is the scene root or one of the six bands;
    /// * `node` is one wlroots owns (a toplevel's tree, a layer surface's
    ///   tree, a drag icon) — tear those down through the object that owns
    ///   them;
    /// * a [`with_node`](Runtime::with_node) borrow is live, which would leave
    ///   the handle that borrow produced dangling;
    /// * a [`for_each_buffer`](Runtime::for_each_buffer) walk is live, which
    ///   would leave wlroots' own `wl_list_for_each` reading a freed link.
    pub fn destroy_node(&self, node: NodeId) -> Option<()> {
        if self.scene_is_being_walked() {
            return None;
        }
        let raw = self.owned_node_ptr(node)?;
        // SAFETY: a resolvable id names a node wlroots has not freed — its
        // addon payload would have cleared the liveness flag otherwise — and
        // this crate created it, so nothing else destroys it in parallel. The
        // rows for this node and every descendant are dropped from the inside,
        // by those payloads' own destructors, during this call.
        unsafe { sys::wlr_scene_node_destroy(raw.as_ptr()) };
        Some(())
    }

    /// Show or hide `node` and, implicitly, everything under it.
    ///
    /// Disabling does not change any descendant's own flag; wlroots composes
    /// them at draw time, which is why re-enabling restores exactly what the
    /// subtree looked like. `None` for an unknown or stale id.
    ///
    /// While the session is locked, only [`Band::Lock`] is shown of the scene
    /// root's children. Enabling another one then, or disabling it, counts from
    /// the unlock on, and [`node_enabled`](Runtime::node_enabled) answers with
    /// what was asked for. [`Band::Lock`] and what is in it cannot be disabled
    /// meanwhile, nor can the scene root, which would hide the lock screen too:
    /// that is refused with `None`. The band and the root are enabled by a lock,
    /// if they were not, and stay so.
    pub fn set_node_enabled(&self, node: NodeId, enabled: bool) -> Option<()> {
        let raw = self.node_ptr(node)?;
        if !enabled && self.is_session_locked() {
            let is_root = self.scene_root_node() == Some(node);
            if is_root || self.is_locked_lock_band_descendant(raw) {
                return None;
            }
        }
        if self.inner.hidden_by_lock.borrow().contains(&node) {
            if !enabled {
                self.inner.hidden_by_lock.borrow_mut().remove(&node);
            }
            return Some(());
        }
        // SAFETY: a resolvable id names a live node.
        unsafe { sys::wlr_scene_node_set_enabled(raw.as_ptr(), enabled) };
        Some(())
    }

    /// Move `node` to `(x, y)` **relative to its parent**.
    ///
    /// `None` for an unknown or stale id, and for the scene root and the five
    /// bands: their origin is `(0, 0)` by construction and
    /// [`add_rect_in_band`](Runtime::add_rect_in_band)'s documented coordinate
    /// space depends on it.
    pub fn set_node_position(&self, node: NodeId, x: i32, y: i32) -> Option<()> {
        let raw = self.movable_node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        unsafe { sys::wlr_scene_node_set_position(raw.as_ptr(), x, y) };
        Some(())
    }

    /// Put `node` directly above `sibling` in their shared parent.
    ///
    /// `None` — with nothing moved — when either id is unknown or stale, when
    /// they name the same node, when they do not share a parent, or when
    /// `node` is not one this crate created for the consumer.
    /// `wlr_scene_node_place_above` **asserts** the first three, and Arch
    /// ships wlroots with assertions enabled, so an unchecked call would be a
    /// process abort rather than a recoverable error.
    ///
    /// `sibling` may be any node, including a toplevel's own tree: putting a
    /// rect directly above one particular window inside the toplevel band is
    /// exactly what this is for.
    pub fn place_node_above(&self, node: NodeId, sibling: NodeId) -> Option<()> {
        self.place_node(node, sibling, true)
    }

    /// Put `node` directly below `sibling` in their shared parent. The mirror
    /// of [`place_node_above`](Runtime::place_node_above), with the same
    /// refusals for the same reasons.
    pub fn place_node_below(&self, node: NodeId, sibling: NodeId) -> Option<()> {
        self.place_node(node, sibling, false)
    }

    /// The shared body of [`place_node_above`](Runtime::place_node_above) and
    /// [`place_node_below`](Runtime::place_node_below): one copy of the three
    /// assert-avoiding checks, so they cannot drift apart.
    fn place_node(&self, node: NodeId, sibling: NodeId, above: bool) -> Option<()> {
        // Refused while a scene borrow or buffer walk is live. wlroots
        // iterates with `wl_list_for_each`, not the `_safe` variant, so
        // unlinking a node and reinserting it elsewhere mid-walk leaves the
        // iteration reading `link.next` from where the node used to be — it
        // silently stops early rather than crashing, which is worse. The
        // destroy calls refuse for this reason; the restacks unlink just as
        // thoroughly and did not, until this was added alongside them.
        if self.scene_is_being_walked() {
            return None;
        }
        if node == sibling {
            return None;
        }
        let raw = self.owned_node_ptr(node)?;
        let other = self.node_ptr(sibling)?;
        if raw == other {
            return None;
        }
        // SAFETY: both ids resolve, so both name live nodes; this reads their
        // `parent` fields and nothing else.
        let shared = unsafe { (*raw.as_ptr()).parent == (*other.as_ptr()).parent };
        if !shared {
            return None;
        }
        // SAFETY: the checks above are exactly `wlr_scene_node_place_*`'s own
        // asserts — distinct nodes, same parent — and both nodes are live.
        unsafe {
            if above {
                sys::wlr_scene_node_place_above(raw.as_ptr(), other.as_ptr());
            } else {
                sys::wlr_scene_node_place_below(raw.as_ptr(), other.as_ptr());
            }
        }
        Some(())
    }

    /// Make `node` the topmost of its siblings.
    ///
    /// Siblings only: this cannot lift a node out of the band it lives in,
    /// which is what makes this crate's band ordering permanent (see
    /// `Graphics`' own doc). `None` for an unknown or stale id, or one this
    /// crate did not create for the consumer.
    pub fn raise_node_to_top(&self, node: NodeId) -> Option<()> {
        // Refused while a scene borrow or buffer walk is live. wlroots
        // iterates with `wl_list_for_each`, not the `_safe` variant, so
        // unlinking a node and reinserting it elsewhere mid-walk leaves the
        // iteration reading `link.next` from where the node used to be — it
        // silently stops early rather than crashing, which is worse. The
        // destroy calls refuse for this reason; the restacks unlink just as
        // thoroughly and did not, until this was added alongside them.
        if self.scene_is_being_walked() {
            return None;
        }
        let raw = self.owned_node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        unsafe { sys::wlr_scene_node_raise_to_top(raw.as_ptr()) };
        Some(())
    }

    /// Make `node` the bottommost of its siblings. The mirror of
    /// [`raise_node_to_top`](Runtime::raise_node_to_top).
    pub fn lower_node_to_bottom(&self, node: NodeId) -> Option<()> {
        // Refused while a scene borrow or buffer walk is live. wlroots
        // iterates with `wl_list_for_each`, not the `_safe` variant, so
        // unlinking a node and reinserting it elsewhere mid-walk leaves the
        // iteration reading `link.next` from where the node used to be — it
        // silently stops early rather than crashing, which is worse. The
        // destroy calls refuse for this reason; the restacks unlink just as
        // thoroughly and did not, until this was added alongside them.
        if self.scene_is_being_walked() {
            return None;
        }
        let raw = self.owned_node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        unsafe { sys::wlr_scene_node_lower_to_bottom(raw.as_ptr()) };
        Some(())
    }

    /// Move `node` under `new_parent`, keeping its own position.
    ///
    /// `None` — with nothing moved — when either id is unknown or stale, when
    /// `new_parent` is not a tree, when `node` is not one this crate created
    /// for the consumer, when a [`with_node`](Runtime::with_node) borrow or a
    /// [`for_each_buffer`](Runtime::for_each_buffer) walk is live, or when the
    /// move would make a cycle (`new_parent` is `node` itself or one of its
    /// descendants). wlroots asserts the cycle case, and an assert here is a
    /// process abort; a reparent mid-walk would unlink the node out of the very
    /// `wl_list` wlroots is iterating.
    ///
    /// Reparenting changes which destroy cascade owns the node, so the parent
    /// tracking the frozen [`RectId`]/[`BufferId`] tables still carry is
    /// recomputed for every row afterwards. Without that, a rect moved out of
    /// a toplevel's tree would still be purged when that toplevel died, and
    /// one moved *into* it would not be.
    pub fn reparent_node(&self, node: NodeId, new_parent: NodeId) -> Option<()> {
        if self.scene_is_being_walked() {
            return None;
        }
        if node == new_parent {
            return None;
        }
        let raw = self.owned_node_ptr(node)?;
        let parent = self.node_tree_ptr(new_parent)?;
        // SAFETY: both ids resolve, so both name live nodes; this walks
        // `parent` pointers, every one of which is a live tree or null.
        let cycles = unsafe {
            let mut cursor: *mut sys::wlr_scene_tree = parent.as_ptr();
            let mut hit = false;
            while !cursor.is_null() {
                if std::ptr::eq(&raw const (*cursor).node, raw.as_ptr()) {
                    hit = true;
                    break;
                }
                cursor = (*cursor).node.parent;
            }
            hit
        };
        if cycles {
            return None;
        }
        // SAFETY: `raw` and `parent` are live, and the walk above ruled out
        // exactly the cycle `wlr_scene_node_reparent` asserts against.
        unsafe { sys::wlr_scene_node_reparent(raw.as_ptr(), parent.as_ptr()) };
        // Its parent now says whether it is shown, unless that is the root.
        if Some(new_parent) != self.scene_root_node()
            && self.inner.hidden_by_lock.borrow_mut().remove(&node)
        {
            // SAFETY: as above.
            unsafe { sys::wlr_scene_node_set_enabled(raw.as_ptr(), true) };
        }
        self.reclassify_legacy_parents();
        Some(())
    }

    /// Recompute the parent tracking of every [`RectId`]/[`BufferId`] row.
    ///
    /// Those two id types predate [`NodeId`] and their tables purge by
    /// parentage rather than by addon, so a reparent that moved a rect (or an
    /// ancestor of one) between a toplevel's tree and a band leaves the
    /// recorded parent lying. Recomputing all of them is O(rows × depth) with
    /// a handful of rows and no FFI, which is cheaper than tracking exactly
    /// which subtree a reparent moved — and it cannot be subtly wrong.
    ///
    /// Deliberately walks each node's own ancestor chain rather than trusting
    /// what was recorded: that is the property being restored.
    fn reclassify_legacy_parents(&self) {
        // Copy the pointers out before classifying: `classify_parent` borrows
        // `tree_to_toplevel` and `graphics`, and no borrow of `rects`/
        // `buffers` may be held while another of this runtime's tables is
        // read.
        let rects: Vec<(RectId, NonNull<sys::wlr_scene_rect>)> = self
            .inner
            .rects
            .borrow()
            .iter()
            .map(|(id, entry)| (*id, entry.raw))
            .collect();
        let buffers: Vec<(BufferId, NonNull<sys::wlr_scene_buffer>)> = self
            .inner
            .buffers
            .borrow()
            .iter()
            .map(|(id, entry)| (*id, entry.node))
            .collect();

        let mut rect_parents = Vec::with_capacity(rects.len());
        for (id, raw) in rects {
            // SAFETY: a row in `rects` names a node wlroots has not destroyed
            // (see `set_rect_position`'s own comment), so its `parent` chain
            // is walkable.
            let parent = unsafe { self.classify_parent((*raw.as_ptr()).node.parent) };
            rect_parents.push((id, parent));
        }
        let mut buffer_parents = Vec::with_capacity(buffers.len());
        for (id, raw) in buffers {
            // SAFETY: as above, for `buffers`.
            let parent = unsafe { self.classify_parent((*raw.as_ptr()).node.parent) };
            buffer_parents.push((
                id,
                match parent {
                    RectParent::Toplevel(toplevel) => Some(toplevel),
                    RectParent::Root | RectParent::Band(_) => None,
                },
            ));
        }

        let mut table = self.inner.rects.borrow_mut();
        for (id, parent) in rect_parents {
            if let Some(entry) = table.get_mut(&id) {
                entry.parent = parent;
            }
        }
        drop(table);
        let mut table = self.inner.buffers.borrow_mut();
        for (id, parent) in buffer_parents {
            if let Some(entry) = table.get_mut(&id) {
                entry.parent = parent;
            }
        }
    }

    /// Which purge class a node parented under `tree` belongs to.
    ///
    /// Walks upward and takes the first answer: a toplevel's tree beats a
    /// band, because a node inside a toplevel dies with that toplevel even
    /// though the band it sits in outlives it.
    ///
    /// # Safety
    ///
    /// `tree` must be null or point at a live `wlr_scene_tree` whose ancestor
    /// chain is walkable.
    unsafe fn classify_parent(&self, tree: *mut sys::wlr_scene_tree) -> RectParent {
        let bands: [(Band, NonNull<sys::wlr_scene_tree>); 6] = {
            let g = self.inner.graphics.borrow();
            match g.as_ref() {
                Some(g) => [
                    (Band::Background, g.background_band),
                    (Band::Bottom, g.bottom_band),
                    (Band::Toplevel, g.toplevel_band),
                    (Band::Top, g.top_band),
                    (Band::Overlay, g.overlay_band),
                    (Band::Lock, g.lock_band),
                ],
                // No graphics means no bands and no toplevels either, so every
                // row can only be a root one.
                None => return RectParent::Root,
            }
        };

        let mut cursor = tree;
        while !cursor.is_null() {
            let found = self
                .inner
                .tree_to_toplevel
                .borrow()
                .get(&(cursor as usize))
                .copied();
            if let Some(toplevel) = found {
                return RectParent::Toplevel(toplevel);
            }
            if let Some((band, _)) = bands.iter().find(|(_, tree)| tree.as_ptr() == cursor) {
                return RectParent::Band(*band);
            }
            // SAFETY: the caller guarantees the chain is walkable; every
            // `parent` in a scene is a live tree or null at the root.
            cursor = unsafe { (*cursor).node.parent };
        }
        RectParent::Root
    }

    /// `node`'s layout-local coordinates.
    ///
    /// `None` when the id is unknown or stale, **and** when the node or any
    /// ancestor is disabled, as all but [`Band::Lock`] is while the session is
    /// locked — wlroots reports the latter as a `false` return
    /// rather than a coordinate, and flattening the two into `(0, 0)` would
    /// lose exactly the distinction a caller checking visibility needs.
    pub fn node_coords(&self, node: NodeId) -> Option<(i32, i32)> {
        let raw = self.node_ptr(node)?;
        let mut lx = 0;
        let mut ly = 0;
        // SAFETY: a resolvable id names a live node; both out-parameters are
        // live stack locals.
        let found = unsafe { sys::wlr_scene_node_coords(raw.as_ptr(), &raw mut lx, &raw mut ly) };
        found.then_some((lx, ly))
    }

    /// `node`'s position relative to its parent. `None` for an unknown or
    /// stale id.
    pub fn node_position(&self, node: NodeId) -> Option<(i32, i32)> {
        let raw = self.node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        Some(unsafe { ((*raw.as_ptr()).x, (*raw.as_ptr()).y) })
    }

    /// Whether `node` is enabled in itself — not whether it is visible, for
    /// which see [`node_coords`](Runtime::node_coords). A session lock hides
    /// the desktop without changing this. `None` for an unknown or stale id.
    pub fn node_enabled(&self, node: NodeId) -> Option<bool> {
        let raw = self.node_ptr(node)?;
        if self.inner.hidden_by_lock.borrow().contains(&node) {
            return Some(true);
        }
        // SAFETY: a resolvable id names a live node.
        Some(unsafe { (*raw.as_ptr()).enabled })
    }

    /// What `node` is. `None` for an unknown or stale id, or for a node type
    /// this build does not know.
    pub fn node_kind(&self, node: NodeId) -> Option<NodeKind> {
        let raw = self.node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ })
    }

    /// The id of `node`'s parent tree.
    ///
    /// `None` for an unknown or stale id, and at the scene root, which has no
    /// parent. The parent is given an id if it did not have one.
    pub fn node_parent(&self, node: NodeId) -> Option<NodeId> {
        let raw = self.node_ptr(node)?;
        // SAFETY: a resolvable id names a live node, and its `parent` is a
        // live tree or null at the root.
        unsafe {
            let parent = (*raw.as_ptr()).parent;
            if parent.is_null() {
                return None;
            }
            self.ensure_node_id(&raw mut (*parent).node, NodeOrigin::Foreign)
        }
    }

    /// `node`'s children, bottom to top.
    ///
    /// Sibling order **is** stacking order — wlroots appends each new child at
    /// the end — so the last element is the topmost. Every child gets an id if
    /// it did not have one, so a toplevel's tree living in a band shows up
    /// here as a read-only foreign node rather than being silently skipped.
    ///
    /// `None` when the id is unknown, stale, or not a tree.
    pub fn node_children(&self, node: NodeId) -> Option<Vec<NodeId>> {
        let tree = self.node_tree_ptr(node)?;
        // Collect the raw children before minting any id: `ensure_node_id`
        // calls into wlroots, and `wl_list_iter`'s contract forbids disturbing
        // the list ahead of its cursor while one is outstanding.
        let mut raws = Vec::new();
        // SAFETY: a resolvable id names a live tree, so `children` is an
        // initialised list head whose entries are live `wlr_scene_node`s, and
        // nothing in this loop modifies the list.
        unsafe {
            for child in sys::wl_list_iter::<sys::wlr_scene_node>::new(
                &raw mut (*tree.as_ptr()).children,
                std::mem::offset_of!(sys::wlr_scene_node, link),
            ) {
                raws.push(child);
            }
        }
        let mut out = Vec::with_capacity(raws.len());
        for child in raws {
            // SAFETY: `child` was just read out of a live tree's child list,
            // and nothing since could have freed it — no wlroots call emitting
            // a signal has run, and `ensure_node_id` only touches addon sets.
            if let Some(id) = unsafe { self.ensure_node_id(child, NodeOrigin::Foreign) } {
                out.push(id);
            }
        }
        Some(out)
    }

    /// Whether layer surface `id` asks for the keyboard whatever else has it,
    /// as a launcher does, and not only
    /// [on demand](crate::LayerSurface::keyboard_interactive). `false` for an
    /// unknown id, and before its first commit.
    pub fn layer_surface_wants_keyboard_now(&self, id: LayerSurfaceId) -> bool {
        use sys::zwlr_layer_surface_v1_keyboard_interactivity as Mode;
        self.layer_surface_ptr(id).is_some_and(|raw| {
            // SAFETY: a present entry names a live layer surface.
            let mode = unsafe { (*raw.as_ptr()).current.keyboard_interactive };
            mode == Mode::ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_EXCLUSIVE
        })
    }

    /// The topmost node at layout coordinates `(x, y)`, with the coordinates
    /// relative to that node.
    ///
    /// Surface nodes respect their input region, so this answers "what would
    /// receive a click here" rather than "what is painted here". The struck
    /// node gets an id if it did not have one, which is how a client's own
    /// surface node — one this crate never created — becomes nameable.
    ///
    /// `None` when nothing is there, or before
    /// [`init_graphics`](Runtime::init_graphics) has run.
    ///
    /// This is **not** the query to forward input with:
    /// [`toplevel_at`](Runtime::toplevel_at) is, because a hit on a popup's
    /// surface node reports that node rather than the window it belongs to.
    pub fn node_at(&self, x: f64, y: f64) -> Option<(NodeId, f64, f64)> {
        let scene = self.scene_ptr()?;
        let mut nx = 0.0;
        let mut ny = 0.0;
        // SAFETY: the scene is this runtime's own and outlives the call; both
        // out-parameters are live stack locals.
        let node = unsafe {
            sys::wlr_scene_node_at(
                &raw mut (*scene.as_ptr()).tree.node,
                x,
                y,
                &raw mut nx,
                &raw mut ny,
            )
        };
        if node.is_null() {
            return None;
        }
        // SAFETY: wlroots returned a node belonging to this scene, so it is
        // live.
        let id = unsafe { self.ensure_node_id(node, NodeOrigin::Foreign) }?;
        Some((id, nx, ny))
    }

    /// Visit every buffer node in `node`'s subtree, in render order.
    ///
    /// Root to leaves, which is back to front. `f` receives each buffer node's
    /// id and its layout-local position.
    ///
    /// `None` for an unknown or stale id.
    ///
    /// While the walk is running nothing may free or move a node underneath it:
    /// [`destroy_node`](Runtime::destroy_node),
    /// [`reparent_node`](Runtime::reparent_node),
    /// [`remove_rect`](Runtime::remove_rect) and
    /// [`remove_buffer`](Runtime::remove_buffer) all return `None` without
    /// acting when called from inside `f`, on this runtime or on any clone of
    /// it — the same guard [`with_node`](Runtime::with_node) raises, and for a
    /// sharper reason. wlroots walks each tree's child list with
    /// `wl_list_for_each`, **not** the `_safe` form: it reads the current
    /// node's `link.next` *after* `f` returns, so destroying the node `f` was
    /// just handed (or any ancestor of it, which frees the list heads the walk
    /// is standing in) is a use-after-free inside wlroots' own recursion.
    ///
    /// **Creating** a node is refused for the same reason, which this doc used
    /// to say the opposite of. Appending to the tree the cursor is standing in
    /// rewires the `next` it is about to read, so the walk never reaches the
    /// end: `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
    /// allocates without bound from entirely safe code. It was true that a
    /// tree the walk has *not reached* is harmless — but nothing here can tell
    /// the caller which trees those are, so the permission could not be acted
    /// on safely and is withdrawn.
    ///
    /// # Panics
    ///
    /// A panic escaping `f` is caught, the remaining nodes are skipped, and
    /// the panic is resumed once wlroots' own iteration has returned — an
    /// unwind straight out of the `extern "C"` frame wlroots calls `f` from
    /// would abort the process instead.
    pub fn for_each_buffer(&self, node: NodeId, f: impl FnMut(NodeId, i32, i32)) -> Option<()> {
        let raw = self.node_ptr(node)?;
        self.buffer_walk(f, |iterator, user_data| {
            // SAFETY: a resolvable id names a live node; the iterator has
            // `wlr_scene_buffer_iterator_func_t`'s signature and `user_data`
            // outlives the call, both guaranteed by `buffer_walk`.
            unsafe { sys::wlr_scene_node_for_each_buffer(raw.as_ptr(), iterator, user_data) };
        });
        Some(())
    }

    /// The body [`for_each_buffer`](Runtime::for_each_buffer) and
    /// [`scene_output_for_each_buffer`](Runtime::scene_output_for_each_buffer)
    /// share: one visitor trampoline, one borrow guard, one panic hand-off.
    ///
    /// `run` performs the wlroots call, handed the C iterator and the erased
    /// context to pass through. It must not do anything else with either.
    fn buffer_walk(
        &self,
        f: impl FnMut(NodeId, i32, i32),
        run: impl FnOnce(sys::wlr_scene_buffer_iterator_func_t, *mut std::ffi::c_void),
    ) {
        struct Ctx<'a> {
            runtime: &'a Runtime,
            f: &'a mut dyn FnMut(NodeId, i32, i32),
            panic: Option<Box<dyn std::any::Any + Send + 'static>>,
        }

        unsafe extern "C" fn visit(
            buffer: *mut sys::wlr_scene_buffer,
            sx: std::os::raw::c_int,
            sy: std::os::raw::c_int,
            user_data: *mut std::ffi::c_void,
        ) {
            // SAFETY: `user_data` is the `&mut Ctx` handed to
            // `wlr_scene_node_for_each_buffer` below, which wlroots calls this
            // from synchronously, so the borrow is live and unaliased.
            // `buffer` is a live node of the subtree being walked.
            unsafe {
                let ctx = &mut *user_data.cast::<Ctx<'_>>();
                if ctx.panic.is_some() {
                    return;
                }
                let Some(id) = ctx
                    .runtime
                    .ensure_node_id(&raw mut (*buffer).node, NodeOrigin::Foreign)
                else {
                    return;
                };
                // The closure is a consumer's, so it may panic, and this frame
                // is `extern "C"`, where an unwind aborts. Catch here and
                // resume after wlroots has finished walking.
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (ctx.f)(id, sx, sy)))
                {
                    Ok(()) => {}
                    Err(payload) => ctx.panic = Some(payload),
                }
            }
        }

        let mut f = f;
        let mut ctx = Ctx {
            runtime: self,
            f: &mut f,
            panic: None,
        };
        // Named through the C typedef rather than passed inline: that is what
        // makes the compiler check `visit`'s signature against wlroots' own
        // `wlr_scene_buffer_iterator_func_t` instead of against whatever
        // `wlr_scene_node_for_each_buffer`'s parameter happens to be spelled
        // as today.
        let iterator: sys::wlr_scene_buffer_iterator_func_t = Some(visit);
        // Raised for the whole walk, and lowered by `Drop` even if `f` panicked
        // (the panic is caught above and resumed below, so the guard falls with
        // this frame either way). wlroots iterates with `wl_list_for_each`, so
        // a node freed or unlinked by `f` leaves the walk reading `link.next`
        // out of reclaimed memory — see the callers' own docs.
        let _guard = NodeBorrowGuard::enter(&self.inner);
        // The borrow guard only makes *this crate's* by-id destroys refuse. It
        // says nothing to wlroots, which frees nodes on its own schedule the
        // moment the event loop runs — and the closure can drive that loop, by
        // holding a `&Display` or an `&EventLoop`. A client unmapping its
        // window mid-closure would then free the subtree under a live handle.
        // `ForeignFrame` sets the same flag a real handler delivery does, so
        // `EventLoop::dispatch` refuses for the life of the borrow and that
        // window cannot open.
        let _frame = crate::dispatch::ForeignFrame::enter();
        run(iterator, (&raw mut ctx).cast::<std::ffi::c_void>());
        if let Some(payload) = ctx.panic {
            std::panic::resume_unwind(payload);
        }
    }

    /// Borrow `node` as a [`SceneNode`] handle for the duration of `f`.
    ///
    /// The handle cannot escape `f` — that is what its lifetime is for — and
    /// while it is live nothing may free the node underneath it:
    /// [`destroy_node`](Runtime::destroy_node),
    /// [`reparent_node`](Runtime::reparent_node),
    /// [`remove_rect`](Runtime::remove_rect) and
    /// [`remove_buffer`](Runtime::remove_buffer) all return `None` without
    /// acting when called from inside `f`, on this runtime or on any clone of
    /// it. Nesting borrows is fine; they are read-only.
    ///
    /// Those refusals are only half of it, because they bind this crate and
    /// wlroots frees nodes on its own schedule. The other half is that
    /// [`EventLoop::dispatch`](crate::EventLoop::dispatch) also refuses for
    /// the life of the borrow: without that, a closure holding a `&Display`
    /// could drive the loop, a client could unmap its window, and wlroots
    /// would free the subtree under a handle that is still live — with no
    /// `unsafe` written anywhere.
    ///
    /// `None`, without calling `f`, for an unknown or stale id.
    pub fn with_node<R>(&self, node: NodeId, f: impl FnOnce(&SceneNode<'_>) -> R) -> Option<R> {
        let raw = self.node_ptr(node)?;
        // Raised before the handle is minted and lowered by `Drop`, so a panic
        // escaping `f` cannot leave the runtime permanently refusing destroys.
        let _guard = NodeBorrowGuard::enter(&self.inner);
        // The borrow guard only makes *this crate's* by-id destroys refuse. It
        // says nothing to wlroots, which frees nodes on its own schedule the
        // moment the event loop runs — and the closure can drive that loop, by
        // holding a `&Display` or an `&EventLoop`. A client unmapping its
        // window mid-closure would then free the subtree under a live handle.
        // `ForeignFrame` sets the same flag a real handler delivery does, so
        // `EventLoop::dispatch` refuses for the life of the borrow and that
        // window cannot open.
        let _frame = crate::dispatch::ForeignFrame::enter();
        // SAFETY: a resolvable id names a live node, and the guard above is
        // what keeps it live for the whole of `f` — every call that could free
        // it refuses while the guard is held.
        let handle = unsafe { SceneNode::from_raw_with_id(raw.as_ptr(), node) };
        Some(f(&handle))
    }

    /// Borrow `node` as a [`SceneTree`] handle, if it is a tree.
    ///
    /// The [`with_node`](Runtime::with_node) contract applies verbatim,
    /// including the destroy refusals while the borrow is live. `None`,
    /// without calling `f`, when the id is unknown, stale, or not a tree.
    pub fn with_tree<R>(&self, node: NodeId, f: impl FnOnce(&SceneTree<'_>) -> R) -> Option<R> {
        let raw = self.node_tree_ptr(node)?;
        let _guard = NodeBorrowGuard::enter(&self.inner);
        // The borrow guard only makes *this crate's* by-id destroys refuse. It
        // says nothing to wlroots, which frees nodes on its own schedule the
        // moment the event loop runs — and the closure can drive that loop, by
        // holding a `&Display` or an `&EventLoop`. A client unmapping its
        // window mid-closure would then free the subtree under a live handle.
        // `ForeignFrame` sets the same flag a real handler delivery does, so
        // `EventLoop::dispatch` refuses for the life of the borrow and that
        // window cannot open.
        let _frame = crate::dispatch::ForeignFrame::enter();
        // SAFETY: as in `with_node`; `node_tree_ptr` additionally checked the
        // node's tag, which is `wlr_scene_tree_from_node`'s precondition.
        let handle = unsafe { SceneTree::from_raw_with_id(raw.as_ptr(), node) };
        Some(f(&handle))
    }

    /// Borrow `node` as a [`SceneRect`] handle, if it is a rect.
    ///
    /// The [`with_node`](Runtime::with_node) contract applies verbatim.
    pub fn with_rect<R>(&self, node: NodeId, f: impl FnOnce(&SceneRect<'_>) -> R) -> Option<R> {
        let raw = self.node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        if NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ }) != Some(NodeKind::Rect) {
            return None;
        }
        let _guard = NodeBorrowGuard::enter(&self.inner);
        // The borrow guard only makes *this crate's* by-id destroys refuse. It
        // says nothing to wlroots, which frees nodes on its own schedule the
        // moment the event loop runs — and the closure can drive that loop, by
        // holding a `&Display` or an `&EventLoop`. A client unmapping its
        // window mid-closure would then free the subtree under a live handle.
        // `ForeignFrame` sets the same flag a real handler delivery does, so
        // `EventLoop::dispatch` refuses for the life of the borrow and that
        // window cannot open.
        let _frame = crate::dispatch::ForeignFrame::enter();
        // SAFETY: as in `with_node`, plus the tag check just above, which is
        // `wlr_scene_rect_from_node`'s precondition.
        let handle = unsafe {
            SceneRect::from_raw_with_id(sys::wlr_scene_rect_from_node(raw.as_ptr()), node)
        };
        Some(f(&handle))
    }

    /// Borrow `node` as a [`SceneBuffer`] handle, if it is a buffer node.
    ///
    /// The [`with_node`](Runtime::with_node) contract applies verbatim.
    pub fn with_scene_buffer<R>(
        &self,
        node: NodeId,
        f: impl FnOnce(&SceneBuffer<'_>) -> R,
    ) -> Option<R> {
        let raw = self.node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        if NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ }) != Some(NodeKind::Buffer) {
            return None;
        }
        let _guard = NodeBorrowGuard::enter(&self.inner);
        // The borrow guard only makes *this crate's* by-id destroys refuse. It
        // says nothing to wlroots, which frees nodes on its own schedule the
        // moment the event loop runs — and the closure can drive that loop, by
        // holding a `&Display` or an `&EventLoop`. A client unmapping its
        // window mid-closure would then free the subtree under a live handle.
        // `ForeignFrame` sets the same flag a real handler delivery does, so
        // `EventLoop::dispatch` refuses for the life of the borrow and that
        // window cannot open.
        let _frame = crate::dispatch::ForeignFrame::enter();
        // SAFETY: as in `with_node`, plus the tag check just above.
        let handle = unsafe {
            SceneBuffer::from_raw_with_id(sys::wlr_scene_buffer_from_node(raw.as_ptr()), node)
        };
        Some(f(&handle))
    }

    /// Create a solid-colour rect under `parent`, in the **premultiplied**
    /// RGBA [`add_rect`](Runtime::add_rect) takes.
    ///
    /// `None` if `parent` is unknown, stale or not a tree, if either dimension
    /// is negative, or if wlroots could not create the node.
    pub fn create_rect(
        &self,
        parent: NodeId,
        width: i32,
        height: i32,
        color: [f32; 4],
    ) -> Option<NodeId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return None;
        }
        if width < 0 || height < 0 {
            return None;
        }
        let tree = self.node_tree_ptr(parent)?;
        // SAFETY: a resolvable id names a live tree; `color` is a live
        // four-float array for the call, which wlroots copies.
        let rect =
            unsafe { sys::wlr_scene_rect_create(tree.as_ptr(), width, height, color.as_ptr()) };
        let rect = NonNull::new(rect)?;
        // SAFETY: `rect` is the node wlroots just created, so nothing has had
        // the chance to attach a payload of this kind to it.
        unsafe { self.record_node(&raw mut (*rect.as_ptr()).node, NodeOrigin::Owned, None) }
    }

    /// Resize a rect node.
    ///
    /// `None` if the id is unknown, stale, not a rect, names a band or the
    /// scene root, or either dimension is negative —
    /// `wlr_scene_rect_set_size` asserts non-negative and an assert is a
    /// process abort.
    pub fn set_node_rect_size(&self, node: NodeId, width: i32, height: i32) -> Option<()> {
        if width < 0 || height < 0 {
            return None;
        }
        let raw = self.movable_rect_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live rect, and the
        // dimensions were checked against wlroots' own assert just above.
        unsafe { sys::wlr_scene_rect_set_size(raw.as_ptr(), width, height) };
        Some(())
    }

    /// Recolour a rect node, in the same premultiplied RGBA
    /// [`add_rect`](Runtime::add_rect) takes. `None` if the id is unknown,
    /// stale, not a rect, or not a node this crate created for you — every
    /// rect node in the scene is one this crate made, so the last case only
    /// arises for an id naming something else.
    pub fn set_node_rect_color(&self, node: NodeId, color: [f32; 4]) -> Option<()> {
        let raw = self.movable_rect_ptr(node)?;
        // SAFETY: as for `set_node_rect_size`; `color` is live for the call
        // and wlroots copies it rather than retaining the pointer.
        unsafe { sys::wlr_scene_rect_set_color(raw.as_ptr(), color.as_ptr()) };
        Some(())
    }

    /// Create a buffer node under `parent`, optionally showing `buffer`.
    ///
    /// A node with no buffer is legal and useful: it draws nothing until
    /// [`set_scene_buffer`](Runtime::set_scene_buffer) gives it pixels.
    ///
    /// The buffer is **borrowed**. wlroots takes its own lock on it and this
    /// call does not release the caller's reference, unlike
    /// [`add_buffer`](Runtime::add_buffer), which owns the pixels it uploads —
    /// see `buffer.rs`'s "Refcount story" for what the two references mean.
    ///
    /// `None` if `parent` is unknown, stale or not a tree, or if wlroots could
    /// not create the node.
    pub fn create_scene_buffer(
        &self,
        parent: NodeId,
        buffer: Option<&Buffer<'_>>,
    ) -> Option<NodeId> {
        // Refused while a node borrow or a scene walk is live.
        //
        // The borrow gate was added to every call that *unlinks* a node and to
        // none that *inserts* one, which left the more dangerous half open:
        // wlroots walks with `wl_list_for_each`, not the `_safe` variant, so
        // its cursor holds a raw `next` pointer. Unlinking mid-walk was
        // refused; appending rewires the tail the cursor is about to reach,
        // and `for_each_buffer` then never terminates —
        // `rt.for_each_buffer(t, |..| { rt.create_scene_buffer(t, None); })`
        // allocates without bound, from entirely safe code.
        //
        // Refused for any live borrow rather than only for the tree the walk
        // is standing in, because which tree the cursor has reached is not
        // knowable from here — and a rule that holds only sometimes is the
        // one that gets relied on.
        if self.scene_is_being_walked() {
            return None;
        }
        let tree = self.node_tree_ptr(parent)?;
        let buf = buffer.map_or(std::ptr::null_mut(), |b| b.as_ptr());
        // SAFETY: a resolvable id names a live tree; `buf` is null or a live
        // buffer the caller's own reference keeps alive across this call, and
        // wlroots takes its own lock on it.
        let node = unsafe { sys::wlr_scene_buffer_create(tree.as_ptr(), buf) };
        let node = NonNull::new(node)?;
        // SAFETY: `node` is the node wlroots just created.
        unsafe { self.record_node(&raw mut (*node.as_ptr()).node, NodeOrigin::Owned, None) }
    }

    /// Replace what a buffer node shows.
    ///
    /// `buffer` is borrowed, exactly as in
    /// [`create_scene_buffer`](Runtime::create_scene_buffer); `None` clears
    /// the node. `options` carries the damage hint and the explicit-sync wait
    /// point.
    ///
    /// `None` if the id is unknown, stale or not a buffer node, or if `buffer`
    /// is `None` while `options` carries a damage region —
    /// `wlr_scene_buffer_set_buffer_with_options` asserts
    /// `buffer || !options->damage`, and an assert is a process abort. A damage
    /// region is in buffer-local coordinates, so with no buffer there is
    /// nothing to scale it by; clearing a node and damaging it are separate
    /// requests.
    ///
    /// Also `None` for a node this crate did not create for you — a client's
    /// own surface node from [`node_at`](Runtime::node_at), say. Unlike the
    /// appearance setters, replacing the *buffer* of a node wlroots is filling
    /// from a surface is not a change to how it looks, it is taking the
    /// content away from wlroots, which refills it on the client's next
    /// commit.
    pub fn set_scene_buffer(
        &self,
        node: NodeId,
        buffer: Option<&Buffer<'_>>,
        options: &SceneBufferOptions<'_>,
    ) -> Option<()> {
        if buffer.is_none() && options.has_damage() {
            return None;
        }
        let raw = self.movable_scene_buffer_ptr(node)?;
        let buf = buffer.map_or(std::ptr::null_mut(), |b| b.as_ptr());
        let opts = options.as_c();
        // SAFETY: a resolvable id of the right tag names a live buffer node;
        // `buf` is null or a live buffer; `opts` borrows the region and the
        // timeline from `options`, both of which outlive this call.
        unsafe {
            sys::wlr_scene_buffer_set_buffer_with_options(raw.as_ptr(), buf, &raw const opts)
        };
        Some(())
    }

    /// Declare which part of a buffer node is fully opaque.
    ///
    /// An optimisation hint: wlroots may skip drawing whatever is behind it.
    /// `None` clears the hint. Over-declaring leaves stale pixels on screen
    /// rather than producing an error, so this is a promise, not a request.
    ///
    /// Returns `None` if the id is unknown, stale or not a buffer node.
    pub fn set_scene_buffer_opaque_region(
        &self,
        node: NodeId,
        region: Option<&Region>,
    ) -> Option<()> {
        // Refused while a node borrow is live, unlike its sibling appearance
        // setters, because this one *frees memory a live handle can be
        // pointing into*. `SceneBuffer::opaque_region` hands out a
        // `RegionRef` borrowed from the node's embedded `pixman_region32`,
        // and `wlr_scene_buffer_set_opaque_region` copies over it —
        // `pixman_region32_copy` frees the old box array, so a `RegionRef`
        // iterator taken earlier in the same closure reads freed memory.
        //
        // `NodeBorrowGuard` keeps the *node* alive and says nothing about
        // that: the node is fine, its region's heap block is not. Every other
        // appearance setter writes a scalar into the node and is safe to leave
        // open.
        if self.scene_is_being_walked() {
            return None;
        }
        let raw = self.restylable_scene_buffer_ptr(node)?;
        let ptr = region.map_or(std::ptr::null(), |r| r.as_ptr());
        // SAFETY: a resolvable id of the right tag names a live buffer node;
        // `ptr` is null or a live region wlroots copies out of.
        unsafe { sys::wlr_scene_buffer_set_opaque_region(raw.as_ptr(), ptr) };
        Some(())
    }

    /// Crop a buffer node to `source`, in buffer-local coordinates. `None`
    /// samples the whole buffer, which is the default.
    ///
    /// Returns `None` if the id is unknown, stale or not a buffer node, or if
    /// any of `source`'s four fields is negative or `NaN`.
    /// `wlr_scene_buffer_set_source_box` asserts all four are `>= 0`, and the
    /// comparison it compiles to (`comisd`/`jb`) fails on an unordered operand
    /// too, so a `NaN` aborts exactly as `-1.0` does.
    pub fn set_scene_buffer_source_box(&self, node: NodeId, source: Option<FBox>) -> Option<()> {
        if let Some(b) = source {
            // `v >= 0.0` rather than `!(v < 0.0)`: `NaN` fails every comparison,
            // so this refuses it, which is what the C does too.
            if ![b.x, b.y, b.width, b.height].iter().all(|v| *v >= 0.0) {
                return None;
            }
        }
        let raw = self.restylable_scene_buffer_ptr(node)?;
        let ptr = source.as_ref().map_or(std::ptr::null(), FBox::as_c);
        // SAFETY: a resolvable id of the right tag names a live buffer node;
        // `ptr` is null or points at `source`, a live local for this call,
        // which wlroots copies out of.
        unsafe { sys::wlr_scene_buffer_set_source_box(raw.as_ptr(), ptr) };
        Some(())
    }

    /// Scale a buffer node's on-screen size independently of its pixel size.
    ///
    /// Zero means "use the buffer's own size", which is wlroots' documented
    /// default rather than an error. A negative dimension is refused:
    /// `wlr_scene_buffer_set_dest_size` asserts non-negative.
    ///
    /// `None` if the id is unknown, stale or not a buffer node.
    pub fn set_scene_buffer_dest_size(&self, node: NodeId, width: i32, height: i32) -> Option<()> {
        if width < 0 || height < 0 {
            return None;
        }
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node,
        // and the dimensions were checked against wlroots' assert above.
        unsafe { sys::wlr_scene_buffer_set_dest_size(raw.as_ptr(), width, height) };
        Some(())
    }

    /// Apply a transform to a buffer node's contents. `None` if the id is
    /// unknown, stale or not a buffer node.
    pub fn set_scene_buffer_transform(&self, node: NodeId, transform: Transform) -> Option<()> {
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node.
        unsafe { sys::wlr_scene_buffer_set_transform(raw.as_ptr(), transform.into()) };
        Some(())
    }

    /// Set a buffer node's opacity multiplier.
    ///
    /// `None` if the id is unknown, stale or not a buffer node, or if
    /// `opacity` is outside `0.0..=1.0` — including `NaN`, which no comparison
    /// accepts. wlroots does not range-check, and an out-of-range multiplier
    /// renders as a silently wrong image rather than as an error.
    pub fn set_scene_buffer_opacity(&self, node: NodeId, opacity: f32) -> Option<()> {
        if !(0.0..=1.0).contains(&opacity) {
            return None;
        }
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node.
        unsafe { sys::wlr_scene_buffer_set_opacity(raw.as_ptr(), opacity) };
        Some(())
    }

    /// Choose how a buffer node is sampled when scaled. `None` if the id is
    /// unknown, stale or not a buffer node.
    pub fn set_scene_buffer_filter(&self, node: NodeId, filter: FilterMode) -> Option<()> {
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node.
        unsafe { sys::wlr_scene_buffer_set_filter_mode(raw.as_ptr(), filter.into()) };
        Some(())
    }

    /// Declare a buffer node's electro-optical transfer function. `None` if
    /// the id is unknown, stale or not a buffer node.
    pub fn set_scene_buffer_transfer_function(
        &self,
        node: NodeId,
        transfer_function: TransferFunction,
    ) -> Option<()> {
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node.
        unsafe {
            sys::wlr_scene_buffer_set_transfer_function(raw.as_ptr(), transfer_function.into());
        }
        Some(())
    }

    /// Declare a buffer node's colour primaries.
    ///
    /// Takes a *named* colour volume rather than a
    /// [`ColorPrimaries`](crate::ColorPrimaries): the C setter's parameter is
    /// `enum wlr_color_named_primaries`, not the full chromaticity struct.
    ///
    /// `None` if the id is unknown, stale or not a buffer node.
    pub fn set_scene_buffer_primaries(
        &self,
        node: NodeId,
        primaries: NamedPrimaries,
    ) -> Option<()> {
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node.
        unsafe { sys::wlr_scene_buffer_set_primaries(raw.as_ptr(), primaries.into()) };
        Some(())
    }

    /// Declare the matrix coefficients a buffer node's YCbCr encoding uses.
    /// `None` if the id is unknown, stale or not a buffer node.
    pub fn set_scene_buffer_color_encoding(
        &self,
        node: NodeId,
        encoding: ColorEncoding,
    ) -> Option<()> {
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node.
        unsafe { sys::wlr_scene_buffer_set_color_encoding(raw.as_ptr(), encoding.into()) };
        Some(())
    }

    /// Declare whether a buffer node's encoding uses the full or the limited
    /// value range. `None` if the id is unknown, stale or not a buffer node.
    pub fn set_scene_buffer_color_range(&self, node: NodeId, range: ColorRange) -> Option<()> {
        let raw = self.restylable_scene_buffer_ptr(node)?;
        // SAFETY: a resolvable id of the right tag names a live buffer node.
        unsafe { sys::wlr_scene_buffer_set_color_range(raw.as_ptr(), range.into()) };
        Some(())
    }

    // ---------------------------------------------------------------------
    // Scene-buffer observation (0.20.19)
    // ---------------------------------------------------------------------

    /// Install the live run's observer hook. Called only by `run_inner`.
    pub(crate) fn set_scene_observer(&self, observer: SceneObserver) {
        self.inner.scene_observer.set(Some(observer));
    }

    /// Clear it again, which `run_inner`'s guard does on every exit path.
    pub(crate) fn clear_scene_observer(&self) {
        self.inner.scene_observer.set(None);
        // The foreign-toplevel hook goes with it: its session pointer names this
        // same run, so leaving it installed would dangle.
        self.clear_foreign_toplevel_observer();
        // The snapshots go with it: they name scene outputs by id, which stay
        // valid, but nothing can refresh them once the listeners are gone, and
        // a stale set answered after the run had ended would be worse than a
        // miss.
        self.inner.scene_buffer_outputs.borrow_mut().clear();
    }

    /// Install the live run's foreign-toplevel delivery hook.
    ///
    /// Called by the same run-inner hook that installs the scene observer; no
    /// run on the stack means no `ToplevelHandler` to deliver to, so a request
    /// arriving then is dropped.
    pub(crate) fn set_foreign_toplevel_observer(
        &self,
        observer: crate::foreign_toplevel::ForeignToplevelObserver,
    ) {
        self.inner.foreign_toplevel_observer.set(Some(observer));
    }

    /// Clear it again, which `run_inner`'s guard does on every exit path.
    pub(crate) fn clear_foreign_toplevel_observer(&self) {
        self.inner.foreign_toplevel_observer.set(None);
    }

    /// `id`'s node as a buffer node, if changing how it *looks* is allowed.
    ///
    /// Accepts a foreign node, unlike
    /// [`movable_scene_buffer_ptr`](Runtime::movable_scene_buffer_ptr). The
    /// Owned-only rule exists for one reason — this crate keeps placement
    /// bookkeeping for the nodes it hands out ids to, and a direct move would
    /// invalidate it behind `set_toplevel_position` and `raise_toplevel`'s
    /// backs. None of the appearance setters touch that bookkeeping: opacity,
    /// filter, transform, the colour metadata, the source box, the
    /// destination size and the opaque region change what a node looks like,
    /// not where it sits or what it sits above.
    ///
    /// Applying the placement rule to them made the single most ordinary
    /// compositor operation — fading a client's window, from the `NodeId`
    /// `node_at` just returned — come back `None` with no diagnostic, and
    /// contradicted each of those methods' own documented `None` cases
    /// ("unknown, stale, or not a buffer node").
    ///
    /// Note that wlroots itself sets several of these on a
    /// `wlr_scene_surface`'s buffer node on every surface commit, so a value
    /// written to a client's node may not survive the client's next frame.
    /// That is wlroots' behaviour showing through, not a refusal, and the
    /// caller can see it.
    ///
    /// `set_scene_buffer_buffer_with_options` deliberately does **not** use
    /// this: replacing the buffer of a node wlroots is filling from a surface
    /// is not an appearance change, it is fighting wlroots for ownership of
    /// the content.
    fn restylable_scene_buffer_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_buffer>> {
        self.scene_buffer_ptr(id)
    }

    /// `id`'s node as a buffer node, whoever owns it.
    ///
    /// Unlike [`movable_scene_buffer_ptr`](Runtime::movable_scene_buffer_ptr)
    /// this accepts a foreign node: observing a client's own surface node is
    /// the main thing anyone wants to do with these signals, and observation
    /// mutates nothing.
    fn scene_buffer_ptr(&self, id: NodeId) -> Option<NonNull<sys::wlr_scene_buffer>> {
        let raw = self.node_ptr(id)?;
        // SAFETY: a resolvable id names a live node.
        if NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ }) != Some(NodeKind::Buffer) {
            return None;
        }
        // SAFETY: the tag says this node is a buffer node.
        NonNull::new(unsafe { sys::wlr_scene_buffer_from_node(raw.as_ptr()) })
    }

    /// Start delivering `node`'s scene-buffer signals to the handler.
    ///
    /// Until this is called for a given node, none of the five
    /// [`OutputHandler`](crate::OutputHandler) scene-buffer methods fire for
    /// it. That is opt-in on purpose: these signals are per node, a scene holds
    /// as many buffer nodes as there are mapped surfaces, and linking six
    /// listeners into every one of them to deliver events nobody asked for
    /// would be a cost with no buyer.
    ///
    /// `node` may be any buffer node, including a client's own surface node
    /// found with [`node_at`](Runtime::node_at) — observation mutates nothing.
    /// Calling this twice for the same node is harmless and links nothing the
    /// second time, so a handler may call it unconditionally.
    ///
    /// The listeners belong to the [`Backend::run_all`](crate::Backend::run_all)
    /// call that was running when this was called, and are unlinked when it
    /// returns; a later run does not re-establish them.
    ///
    /// `None`, having linked nothing, when the id is unknown, stale or not a
    /// buffer node, or when **no `run_all` call is running** — there is no
    /// handler to deliver to, and no session to own the listeners.
    /// [`Backend::run`](crate::Backend::run) does not count: its handler bound
    /// is [`OutputHandler`](crate::OutputHandler) alone, and it installs no
    /// observer.
    pub fn observe_scene_buffer(&self, node: NodeId) -> Option<()> {
        let raw = self.scene_buffer_ptr(node)?;
        let observer = self.inner.scene_observer.get()?;
        // SAFETY: `session` and `watch` are the pair `run_inner` installed
        // together, so the erased pointer is the `Session` `watch` was
        // instantiated for and is live for as long as the hook is installed —
        // which is this call. `raw` is a live buffer node carrying `node` as
        // its id, which is what `scene_buffer_ptr` just established.
        unsafe { (observer.watch)(observer.session, node, raw.as_ptr()) };
        Some(())
    }

    /// Stop delivering `node`'s scene-buffer signals.
    ///
    /// `None` when no run is running or the node was not being observed. A node
    /// that is destroyed stops being observed on its own — the listeners are
    /// unlinked from inside its destroy emission — so this is for a compositor
    /// that has simply stopped caring.
    pub fn unobserve_scene_buffer(&self, node: NodeId) -> Option<()> {
        let observer = self.inner.scene_observer.get()?;
        // SAFETY: as in `observe_scene_buffer`.
        let watched = unsafe { (observer.is_watching)(observer.session, node) };
        if !watched {
            return None;
        }
        // SAFETY: as above.
        unsafe { (observer.unwatch)(observer.session, node) };
        self.forget_scene_buffer_outputs(node);
        Some(())
    }

    /// Whether `node`'s scene-buffer signals are being delivered.
    pub fn scene_buffer_observed(&self, node: NodeId) -> bool {
        let Some(observer) = self.inner.scene_observer.get() else {
            return false;
        };
        // SAFETY: as in `observe_scene_buffer`.
        unsafe { (observer.is_watching)(observer.session, node) }
    }

    /// The scene outputs `node` is currently displayed on.
    ///
    /// The payload
    /// [`OutputHandler::scene_buffer_outputs_update`](crate::OutputHandler::scene_buffer_outputs_update)
    /// does not carry, because wlroots hands that signal an array valid only
    /// for its own emission and this crate's events carry ids and scalars so a
    /// deferred one cannot name freed memory. The array is snapshotted when the
    /// signal fires, and this reads that snapshot back.
    ///
    /// So the honest description of what this returns is **the most recent set
    /// wlroots reported**, which for a handler called synchronously is the
    /// current one, and for a deferred delivery may be a later one than the
    /// event that woke it named. A set that has been superseded is the only
    /// thing a deferred event could honestly report; the alternative is a
    /// snapshot of a state that no longer holds.
    ///
    /// `None` when nothing has been reported for `node` — it is not observed,
    /// no update has fired yet, or the run that was observing it has ended. An
    /// empty `Vec` is different, and means the node is displayed nowhere.
    /// `None` also when the last emission named a scene output this crate
    /// could not resolve — briefly true at hotplug, because wlroots updates a
    /// node's output set from inside `wlr_scene_output_create`, before this
    /// crate has given the new output an id. A shortened list is not a smaller
    /// truth: it is the same shape as a correct answer with a monitor missing
    /// from it, so the snapshot is dropped instead and the next emission
    /// refreshes it.
    pub fn scene_buffer_active_outputs(&self, node: NodeId) -> Option<Vec<SceneOutputId>> {
        self.inner.scene_buffer_outputs.borrow().get(&node).cloned()
    }

    /// Record what an `outputs_update` emission reported. Called from
    /// `backend.rs` at emission time.
    pub(crate) fn record_scene_buffer_outputs(&self, node: NodeId, active: Vec<SceneOutputId>) {
        // `try_borrow_mut`: this is reached from an `extern "C"` frame, where a
        // panic is an abort. No borrow of this table is ever held across a call
        // into wlroots, so it cannot fail; if it ever did, the snapshot is
        // simply not refreshed.
        if let Ok(mut table) = self.inner.scene_buffer_outputs.try_borrow_mut() {
            table.insert(node, active);
        }
    }

    /// Drop `node`'s snapshot. Called when it is destroyed or unobserved.
    pub(crate) fn forget_scene_buffer_outputs(&self, node: NodeId) {
        // `try_borrow_mut` for the reason `record_scene_buffer_outputs` gives:
        // one caller is a destroy callback under an `extern "C"` frame.
        if let Ok(mut table) = self.inner.scene_buffer_outputs.try_borrow_mut() {
            table.remove(&node);
        }
    }

    // ---------------------------------------------------------------------
    // Scene outputs (0.20.19)
    //
    // A scene output is the viewport that turns the scene into pixels on one
    // `wlr_output`. Unlike everything above, its id is backed by a destroy
    // listener rather than by an addon — `wlr_scene_output` has no addon set
    // for one to live in — and it therefore survives the `Backend::run_all`
    // call that created it, because the listener does. See `scene/output.rs`.
    // ---------------------------------------------------------------------

    /// `id`'s scene output, or `None` if it has been destroyed.
    ///
    /// The liveness flag, not the row's presence, is the authority: the row
    /// removal in the destroy callback is best-effort, the flag is not.
    fn scene_output_ptr(&self, id: SceneOutputId) -> Option<NonNull<sys::wlr_scene_output>> {
        let table = self.inner.scene_outputs.borrow();
        let entry = table.get(&id)?;
        entry.alive.get().then_some(entry.raw)
    }

    /// The id this runtime already has for `raw`, if any.
    ///
    /// A linear scan, deliberately: a compositor has as many scene outputs as
    /// it has monitors, and a reverse table keyed by pointer would be a second
    /// thing for the destroy callback to keep in step for no measurable gain.
    pub(crate) fn scene_output_id_of(
        &self,
        raw: NonNull<sys::wlr_scene_output>,
    ) -> Option<SceneOutputId> {
        self.inner
            .scene_outputs
            .borrow()
            .iter()
            .find(|(_, entry)| entry.raw == raw && entry.alive.get())
            .map(|(id, _)| *id)
    }

    /// Give `raw` an id and start watching it for destruction.
    ///
    /// Idempotent: a scene output this runtime already knows keeps the id it
    /// has, which matters because a second watch would purge the row twice.
    ///
    /// # Safety
    ///
    /// `raw` must point at a live `wlr_scene_output` belonging to this
    /// runtime's scene.
    pub(crate) unsafe fn record_scene_output(
        &self,
        raw: NonNull<sys::wlr_scene_output>,
    ) -> SceneOutputId {
        if let Some(id) = self.scene_output_id_of(raw) {
            return id;
        }
        let id = SceneOutputId(next_id());
        // SAFETY: forwarded from this function's own contract, plus the lookup
        // above, which established this runtime does not already watch `raw`.
        let entry = unsafe { crate::scene::output::watch(raw, &self.inner, id) };
        self.inner.scene_outputs.borrow_mut().insert(id, entry);
        id
    }

    /// The scene output showing this runtime's scene on `output`.
    ///
    /// `None` before [`init_graphics`](Runtime::init_graphics) has run, for an
    /// unknown or stale [`OutputId`], and for an output that has never been
    /// added to the scene — [`init_output`](Runtime::init_output) is what adds
    /// one, and [`add_scene_output`](Runtime::add_scene_output) is the way to
    /// add an output that should not go in the layout.
    ///
    /// An output added to the scene by this crate already has an id; one added
    /// through the raw pointers gets one here.
    pub fn scene_output(&self, output: OutputId) -> Option<SceneOutputId> {
        let raw = self.output_ptr(output)?;
        let scene = self.scene_ptr()?;
        // SAFETY: a present `outputs` entry names a live output (removed by
        // `forget_output` before wlroots frees it), and the scene is this
        // runtime's own. `wlr_scene_get_scene_output` returns null for an
        // output the scene does not have, which is checked.
        let so = unsafe { sys::wlr_scene_get_scene_output(scene.as_ptr(), raw.as_ptr()) };
        let so = NonNull::new(so)?;
        // SAFETY: wlroots returned a scene output of this runtime's own scene,
        // so it is live.
        Some(unsafe { self.record_scene_output(so) })
    }

    /// Add `output` to the scene without putting it in the output layout.
    ///
    /// [`init_output`](Runtime::init_output) is what a compositor normally
    /// calls — it initialises the renderer, places the output in the layout and
    /// adds it here, all of which an output that should actually be displayed
    /// needs. This is the narrower call for an output whose position the
    /// consumer intends to drive themselves with
    /// [`set_scene_output_position`](Runtime::set_scene_output_position).
    /// It does not give the output a renderer, without which the scene cannot
    /// be committed to it. Only `init_output` does, and that refuses an output
    /// already in the scene, so for an output to be drawn on call it first and
    /// [`destroy_scene_output`](Runtime::destroy_scene_output) after it.
    ///
    /// `None`, having added nothing, before
    /// [`init_graphics`](Runtime::init_graphics) has run, for an unknown or
    /// stale id, **or when the output is already in the scene** —
    /// `wlr_scene_output_create`'s own documentation is that an output can be
    /// added only once, and wlroots asserts it, which on this distribution's
    /// build is a process abort rather than an error. Use
    /// [`scene_output`](Runtime::scene_output) to ask for the existing one.
    /// `None` as well once the scene has 64 outputs, which is all it can hold.
    pub fn add_scene_output(&self, output: OutputId) -> Option<SceneOutputId> {
        let raw = self.output_ptr(output)?;
        let scene = self.scene_ptr()?;
        // SAFETY: as in `scene_output`.
        let existing = unsafe { sys::wlr_scene_get_scene_output(scene.as_ptr(), raw.as_ptr()) };
        if !existing.is_null() {
            return None;
        }
        // SAFETY: the scene is this runtime's own.
        if unsafe { scene_is_full(scene) } {
            return None;
        }
        // SAFETY: as above; the checks just made are `wlr_scene_output_create`'s
        // own preconditions, "only once" and room for one more.
        let so = unsafe { sys::wlr_scene_output_create(scene.as_ptr(), raw.as_ptr()) };
        let so = NonNull::new(so)?;
        // SAFETY: wlroots just created this scene output in this runtime's
        // scene, so it is live and unwatched.
        Some(unsafe { self.record_scene_output(so) })
    }

    /// Destroy a scene output, so the scene stops rendering to that output.
    ///
    /// The `wlr_output` itself is untouched — this removes the viewport, not
    /// the monitor. Every [`SceneOutputId`] naming it misses cleanly
    /// afterwards, including this one.
    ///
    /// `None`, having destroyed nothing, for an unknown or already-destroyed
    /// id — a double destroy misses rather than double-freeing.
    pub fn destroy_scene_output(&self, scene_output: SceneOutputId) -> Option<()> {
        // Refused while any scene-node or scene-output borrow is live, for the
        // reason `remove_rect` documents: the handle held by the closure that
        // is calling us would dangle for the rest of that closure, and a
        // `scene_output_for_each_buffer` walk would read a freed list link.
        if self.scene_is_being_walked() {
            return None;
        }
        let raw = self.scene_output_ptr(scene_output)?;
        // SAFETY: a resolvable id names a scene output wlroots has not freed —
        // its destroy listener would have cleared the liveness flag otherwise.
        // The row is dropped from the inside, by that listener, during this
        // call, which is also what unlinks the listener itself.
        unsafe { sys::wlr_scene_output_destroy(raw.as_ptr()) };
        Some(())
    }

    /// Place a scene output's viewport at `(lx, ly)` in layout coordinates.
    ///
    /// For an output [`init_output`](Runtime::init_output) placed, the scene
    /// output layout already keeps this in step with the output layout, and
    /// [`set_output_position`](Runtime::set_output_position) is the call that
    /// moves both together. This is the lower-level one, for an output added
    /// with [`add_scene_output`](Runtime::add_scene_output).
    ///
    /// `None` for an unknown or destroyed id.
    pub fn set_scene_output_position(
        &self,
        scene_output: SceneOutputId,
        lx: i32,
        ly: i32,
    ) -> Option<()> {
        let raw = self.scene_output_ptr(scene_output)?;
        // SAFETY: a resolvable id names a live scene output.
        unsafe { sys::wlr_scene_output_set_position(raw.as_ptr(), lx, ly) };
        Some(())
    }

    /// A scene output's viewport position in layout coordinates. `None` for an
    /// unknown or destroyed id.
    pub fn scene_output_position(&self, scene_output: SceneOutputId) -> Option<(i32, i32)> {
        let raw = self.scene_output_ptr(scene_output)?;
        // SAFETY: a resolvable id names a live scene output.
        Some(unsafe { ((*raw.as_ptr()).x, (*raw.as_ptr()).y) })
    }

    /// Whether the scene has anything new to draw on this output.
    ///
    /// `false` means [`commit_scene_output`](Runtime::commit_scene_output)
    /// would skip, and a compositor pacing itself off frame events can skip
    /// too. `None` for an unknown or destroyed id.
    pub fn scene_output_needs_frame(&self, scene_output: SceneOutputId) -> Option<bool> {
        let raw = self.scene_output_ptr(scene_output)?;
        // SAFETY: a resolvable id names a live scene output.
        Some(unsafe { sys::wlr_scene_output_needs_frame(raw.as_ptr()) })
    }

    /// Render and present this scene output, with options.
    ///
    /// The lower-level half of [`commit_output`](Runtime::commit_output):
    /// that one is the whole body of a `frame` handler (commit, then
    /// frame-done), while this one commits and nothing else, and takes the
    /// timer, colour transform and swapchain
    /// [`SceneOutputStateOptions`](crate::SceneOutputStateOptions) carries.
    ///
    /// `Ok(true)` means a frame was rendered and presented. `Ok(false)` means
    /// wlroots legitimately skipped, because nothing had changed since the last
    /// one — not a failure, and the case a compositor rendering on a timer will
    /// see most often. The distinction is not in the C return value, which is
    /// `true` for both; it comes from asking
    /// [`scene_output_needs_frame`](Runtime::scene_output_needs_frame)
    /// immediately before, which is exactly the test
    /// `wlr_scene_output_commit` makes for itself (verified by disassembling
    /// `libwlroots-0.20.so`: the commit's first act is that call, returning
    /// `true` at once when it is false).
    ///
    /// # Errors
    ///
    /// [`Error::Destroyed`] for an unknown or destroyed id.
    /// [`Error::Operation`] if wlroots rejected the commit — a genuine failure.
    /// Also, without calling wlroots, for a swapchain whose dimensions do not
    /// match the output, for a colour transform on an output that has an image
    /// description, and for an output without a renderer or a size, as for
    /// [`commit_output`](Runtime::commit_output); a commit with nothing to
    /// draw skips before any of that matters. It is also what a commit
    /// attempted while any
    /// mapping opened by
    /// [`Buffer::begin_data_ptr_access`](crate::Buffer::begin_data_ptr_access)
    /// is live on this thread returns, for the reason
    /// [`commit_output`](Runtime::commit_output) gives.
    pub fn commit_scene_output(
        &self,
        scene_output: SceneOutputId,
        options: &SceneOutputStateOptions<'_>,
    ) -> Result<bool> {
        if crate::buffer::any_data_ptr_access_open() {
            return Err(Error::Operation("Runtime::commit_scene_output"));
        }
        let Some(raw) = self.scene_output_ptr(scene_output) else {
            return Err(Error::Destroyed("wlr_scene_output"));
        };
        if !self.hide_desktop() {
            return Err(Error::Operation("Runtime::commit_scene_output"));
        }
        let opts = options.as_c();
        // SAFETY: a resolvable id names a live scene output; `opts` borrows the
        // timer, transform and swapchain from `options`, all of which outlive
        // this call.
        unsafe {
            let needed = sys::wlr_scene_output_needs_frame(raw.as_ptr());
            if needed
                && !scene_output_can_render(raw.as_ptr(), opts.swapchain, opts.color_transform)
            {
                return Err(Error::Operation("Runtime::commit_scene_output"));
            }
            if !self.commit_scene(raw.as_ptr(), &raw const opts) {
                return Err(Error::Operation("wlr_scene_output_commit"));
            }
            Ok(needed)
        }
    }

    /// Tell every surface this scene output rendered that it may draw again.
    ///
    /// `when` is the presentation timestamp handed to the clients, as a
    /// duration since whatever epoch the compositor's clock uses.
    /// [`commit_output`](Runtime::commit_output) does this itself with the
    /// current time; this is the call for a compositor driving the two halves
    /// separately. `None` for an unknown or destroyed id.
    pub fn send_scene_output_frame_done(
        &self,
        scene_output: SceneOutputId,
        when: std::time::Duration,
    ) -> Option<()> {
        let raw = self.scene_output_ptr(scene_output)?;
        let mut now = timespec_of(when);
        // SAFETY: a resolvable id names a live scene output, and `now` is a
        // live local for the call.
        unsafe { sys::wlr_scene_output_send_frame_done(raw.as_ptr(), &raw mut now) };
        Some(())
    }

    /// Visit every buffer node **visible on this output**, in render order.
    ///
    /// The scene-output half of
    /// [`for_each_buffer`](Runtime::for_each_buffer): same root-to-leaves
    /// order, same layout-local positions, and the same rule that nothing may
    /// free or move a node from inside `f` — every call that could refuses
    /// while the walk is running. The difference is the filter: this visits
    /// what is actually on screen for this output, so a node scrolled off it,
    /// or on another monitor, is not visited.
    ///
    /// `None` for an unknown or destroyed id.
    ///
    /// # Panics
    ///
    /// As for [`for_each_buffer`](Runtime::for_each_buffer): a panic escaping
    /// `f` is caught, the remaining nodes are skipped, and it is resumed once
    /// wlroots' own iteration has returned.
    pub fn scene_output_for_each_buffer(
        &self,
        scene_output: SceneOutputId,
        f: impl FnMut(NodeId, i32, i32),
    ) -> Option<()> {
        let raw = self.scene_output_ptr(scene_output)?;
        self.buffer_walk(f, |iterator, user_data| {
            // SAFETY: a resolvable id names a live scene output; the iterator
            // has `wlr_scene_buffer_iterator_func_t`'s signature and
            // `user_data` outlives the call, both guaranteed by `buffer_walk`.
            unsafe { sys::wlr_scene_output_for_each_buffer(raw.as_ptr(), iterator, user_data) };
        });
        Some(())
    }

    /// Borrow a scene output as a [`SceneOutput`] handle for the duration of
    /// `f`.
    ///
    /// The handle cannot escape `f`, and neither can the
    /// [`DamageRingRef`](crate::DamageRingRef) reached through it — which is
    /// the point: that ring is embedded in the scene output and dies with it.
    ///
    /// `None`, without calling `f`, for an unknown or destroyed id.
    pub fn with_scene_output<R>(
        &self,
        scene_output: SceneOutputId,
        f: impl FnOnce(&SceneOutput<'_>) -> R,
    ) -> Option<R> {
        let raw = self.scene_output_ptr(scene_output)?;
        // Raised before the handle is minted and lowered by `Drop`, so a panic
        // escaping `f` cannot leave the runtime permanently refusing destroys.
        let _guard = NodeBorrowGuard::enter(&self.inner);
        // The borrow guard only makes *this crate's* by-id destroys refuse. It
        // says nothing to wlroots, which frees nodes on its own schedule the
        // moment the event loop runs — and the closure can drive that loop, by
        // holding a `&Display` or an `&EventLoop`. A client unmapping its
        // window mid-closure would then free the subtree under a live handle.
        // `ForeignFrame` sets the same flag a real handler delivery does, so
        // `EventLoop::dispatch` refuses for the life of the borrow and that
        // window cannot open.
        let _frame = crate::dispatch::ForeignFrame::enter();
        // SAFETY: a resolvable id names a live scene output, and the guard
        // above is what keeps it live for the whole of `f`.
        //
        // Reasoning about what `SceneOutput`'s own methods can do is not
        // enough, and was the bug here: `f` captures the `Runtime` it was
        // called on, so it can call `destroy_scene_output` directly — the
        // hazard arrives through the closure's captures, not through the
        // handle. `destroy_scene_output` consults this guard for that reason.
        let handle = unsafe { SceneOutput::from_raw_with_id(raw.as_ptr(), scene_output) };
        Some(f(&handle))
    }

    // ---------------------------------------------------------------------
    // Scene surfaces and the helpers built on them (0.20.19)
    // ---------------------------------------------------------------------

    /// Borrow `node` as a [`SceneSurface`] handle, if it is a buffer node whose
    /// pixels come from a client surface.
    ///
    /// The [`with_node`](Runtime::with_node) contract applies verbatim,
    /// including the destroy refusals while the borrow is live. `None`,
    /// without calling `f`, when the id is unknown, stale, not a buffer node,
    /// or a buffer node this crate uploaded pixels into rather than a client's.
    ///
    /// This is how a hit test becomes a surface: feed it the [`NodeId`]
    /// [`node_at`](Runtime::node_at) returned. `wlr_scene_surface_try_from_buffer`
    /// answers with null rather than misbehaving on a node that is not one, so
    /// asking is always safe.
    pub fn with_scene_surface<R>(
        &self,
        node: NodeId,
        f: impl FnOnce(&SceneSurface<'_>) -> R,
    ) -> Option<R> {
        let raw = self.scene_surface_ptr(node)?;
        let _guard = NodeBorrowGuard::enter(&self.inner);
        // The borrow guard only makes *this crate's* by-id destroys refuse. It
        // says nothing to wlroots, which frees nodes on its own schedule the
        // moment the event loop runs — and the closure can drive that loop, by
        // holding a `&Display` or an `&EventLoop`. A client unmapping its
        // window mid-closure would then free the subtree under a live handle.
        // `ForeignFrame` sets the same flag a real handler delivery does, so
        // `EventLoop::dispatch` refuses for the life of the borrow and that
        // window cannot open.
        let _frame = crate::dispatch::ForeignFrame::enter();
        // SAFETY: `scene_surface_ptr` resolved the node and asked wlroots
        // whether it is surface-backed, so `raw` is a live `wlr_scene_surface`;
        // the guard is what keeps its buffer node alive for the whole of `f`.
        let handle = unsafe { SceneSurface::from_raw_with_node(raw.as_ptr(), node) };
        Some(f(&handle))
    }

    /// `node`'s scene surface, if it has one.
    ///
    /// The shared resolution step: tag-check the node, downcast it to a buffer
    /// node, then ask wlroots whether that buffer is surface-backed.
    fn scene_surface_ptr(&self, node: NodeId) -> Option<NonNull<sys::wlr_scene_surface>> {
        let raw = self.node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        if NodeKind::from_raw(unsafe { (*raw.as_ptr()).type_ }) != Some(NodeKind::Buffer) {
            return None;
        }
        // SAFETY: the tag check above is `wlr_scene_buffer_from_node`'s whole
        // precondition, and `wlr_scene_surface_try_from_buffer` reports "not a
        // surface" as null rather than as undefined behaviour.
        unsafe {
            let buffer = sys::wlr_scene_buffer_from_node(raw.as_ptr());
            NonNull::new(sys::wlr_scene_surface_try_from_buffer(buffer))
        }
    }

    /// Tell one surface it may draw again, if it is visible.
    ///
    /// [`send_scene_output_frame_done`](Runtime::send_scene_output_frame_done)
    /// is the usual call — it covers every surface an output rendered. This one
    /// is for a compositor answering a single surface, and wlroots skips it
    /// silently when that surface is not actually on screen.
    ///
    /// `None` when the id is unknown, stale, or not a surface-backed buffer
    /// node.
    pub fn send_scene_surface_frame_done(
        &self,
        node: NodeId,
        when: std::time::Duration,
    ) -> Option<()> {
        let raw = self.scene_surface_ptr(node)?;
        let now = timespec_of(when);
        // SAFETY: a resolvable surface-backed node names a live scene surface,
        // and `now` is a live local wlroots reads out of.
        unsafe { sys::wlr_scene_surface_send_frame_done(raw.as_ptr(), &raw const now) };
        Some(())
    }

    /// Fire one buffer node's own `frame_done` signal.
    ///
    /// The signal a consumer watching a scene buffer
    /// ([`observe_scene_buffer`](Runtime::observe_scene_buffer)) receives as
    /// [`OutputHandler::scene_buffer_frame_done`](crate::OutputHandler::scene_buffer_frame_done).
    /// Unlike [`send_scene_surface_frame_done`](Runtime::send_scene_surface_frame_done)
    /// this sends the client nothing — it is the scene's own notification, for
    /// a buffer node whose pixels a compositor produces itself.
    ///
    /// `None` when either id is unknown or stale, or when `node` is not a
    /// buffer node.
    pub fn send_scene_buffer_frame_done(
        &self,
        node: NodeId,
        scene_output: SceneOutputId,
        when: std::time::Duration,
    ) -> Option<()> {
        let raw = self.restylable_scene_buffer_ptr(node)?;
        let output = self.scene_output_ptr(scene_output)?;
        let mut event = sys::wlr_scene_frame_done_event {
            output: output.as_ptr(),
            when: timespec_of(when),
        };
        // SAFETY: both ids resolve, so both name live objects, and `event` is a
        // live local wlroots reads out of and passes to its listeners.
        unsafe { sys::wlr_scene_buffer_send_frame_done(raw.as_ptr(), &raw mut event) };
        Some(())
    }

    /// Crop every subsurface tree beneath `node` to `clip`.
    ///
    /// The clip is in the coordinate space of the **root surface** of each
    /// subsurface tree, not of `node`, and `None` (or an empty box) disables
    /// clipping. This is what makes a window that is larger than the space a
    /// compositor wants to give it render cropped rather than overflowing —
    /// the scene applies it to the client's subsurfaces as well as to its main
    /// surface, which hand-positioning each node cannot do.
    ///
    /// `None`, having clipped nothing, for an unknown or stale id, and for a
    /// node that is not a tree with a client surface somewhere under it: a
    /// rect, a buffer (a surface's own included), or a tree without one.
    /// wlroots asserts that it found something to clip.
    pub fn set_subsurface_tree_clip(&self, node: NodeId, clip: Option<Box2D>) -> Option<()> {
        let raw = self.node_ptr(node)?;
        // SAFETY: a resolvable id names a live node.
        if !unsafe { holds_a_subsurface_tree(raw.as_ptr()) } {
            return None;
        }
        let ptr = clip.as_ref().map_or(std::ptr::null(), Box2D::as_c);
        // SAFETY: as above, and a subsurface tree is under it, which wlroots
        // asserts; `ptr` is null or points at `clip`, a live local whose layout
        // is pinned to `wlr_box`, which wlroots copies out of.
        unsafe { sys::wlr_scene_subsurface_tree_set_clip(raw.as_ptr(), ptr) };
        Some(())
    }

    /// Position and configure a layer surface from its own anchoring state, and
    /// subtract what it claims from `usable`.
    ///
    /// This is wlroots' own layer-shell arithmetic, which
    /// [`configure_layer_surface`](Runtime::configure_layer_surface) (a raw
    /// "tell the client this size") deliberately does not do: it reads the
    /// surface's anchors, margins and exclusive zone, moves its scene node,
    /// sends the configure, and **mutates `usable` in place** so the next layer
    /// surface sees what is left. Thread one `usable` through every layer
    /// surface of an output, in order, starting from the output's own box:
    ///
    /// ```ignore
    /// let full = Box2D::new(0, 0, width, height);
    /// let mut usable = full;
    /// for id in my_layer_surfaces_in_order {
    ///     runtime.configure_scene_layer_surface(id, full, &mut usable);
    /// }
    /// ```
    ///
    /// `None`, having configured nothing and left `usable` untouched, when the
    /// id is unknown or stale, or when the surface is **not yet initialized** —
    /// wlroots' `wlr_layer_surface_v1_configure`, which this reaches, asserts
    /// `initialized`, and this distribution's build of wlroots turns that into
    /// a process abort. Unlike
    /// [`configure_layer_surface`](Runtime::configure_layer_surface) there is
    /// nothing to stage for later here: the call also moves the scene node and
    /// rewrites `usable`, neither of which can be replayed at the surface's
    /// next commit without the caller's boxes. Call this from
    /// [`ToplevelHandler::layer_surface_commit`](crate::ToplevelHandler::layer_surface_commit),
    /// which runs after that first commit, rather than from
    /// `new_layer_surface`.
    pub fn configure_scene_layer_surface(
        &self,
        id: LayerSurfaceId,
        full: Box2D,
        usable: &mut Box2D,
    ) -> Option<()> {
        let (raw, scene) = {
            let table = self.inner.layer_surfaces.borrow();
            let entry = table.get(&id)?;
            (entry.raw, entry.scene)
        };
        // SAFETY: an entry is removed by `on_layer_surface_destroy` before
        // wlroots frees the layer surface, so a present entry names a live one.
        if !unsafe { (*raw.as_ptr()).initialized } {
            return None;
        }
        // SAFETY: as above for `scene`, which wlroots frees together with the
        // layer surface. `full` is read and `usable` is written through, both
        // live locals of the caller's whose layout is pinned to `wlr_box`, and
        // the `initialized` check above is the assert this call would otherwise
        // abort on.
        unsafe {
            sys::wlr_scene_layer_surface_v1_configure(
                scene.as_ptr(),
                full.as_c(),
                (&raw mut *usable).cast::<sys::wlr_box>(),
            );
        }
        Some(())
    }

    /// Advertise `xdg_wm_base` at `version`.
    ///
    /// **Call [`init_graphics`](Runtime::init_graphics) first.** A shell
    /// created before graphics exist would leave every toplevel a client
    /// creates with nowhere in the scene to go — `on_new_toplevel` cannot
    /// answer with a configure, and a client that is never configured never
    /// maps, so the visible symptom is a hung client rather than an error.
    /// This is checked and refused below rather than left as a silent trap.
    ///
    /// Registration of the `new_toplevel` listener happens inside
    /// [`Backend::run_all`](crate::Backend::run_all) and lives for that call,
    /// so creating the shell after a run has started has no effect until the
    /// next one — the same rule fd sources follow, and for the same reason.
    ///
    /// `version` is a parameter rather than fixed because a compositor
    /// deliberately advertising an older xdg-shell (to work around a client)
    /// is a real thing to want; pass 6 unless you know otherwise.
    ///
    /// # One `Runtime` per `Display`, per process
    ///
    /// **The pointer cached by this call belongs to `display` and is never
    /// taken back.** The shell object is owned by the `Display` and dies
    /// with it, while the `Runtime` goes on holding the raw pointer — and
    /// the "called twice" guard below refuses to re-create against a
    /// replacement `Display`, so there is no way to refresh it. A consumer
    /// that drops its `Display`, builds a new one, and reuses the same
    /// `Runtime` will therefore have `Backend::run_all` link its listeners
    /// into freed `wl_list`s: a use-after-free with no recovery path. The
    /// same is true of the pointers cached by
    /// [`create_xdg_decoration_manager`](Runtime::create_xdg_decoration_manager)
    /// and [`create_layer_shell`](Runtime::create_layer_shell).
    ///
    /// Build one `Runtime` per `Display`, and (because the graphics and
    /// backend state hanging off a `Runtime` is process-global in wlroots)
    /// one `Display` per process. This cannot be enforced by signature
    /// without a breaking change, so 0.20.x states it rather than checks it.
    /// A debug-only detector does back the invariant, though it cannot make
    /// the type system carry it:
    /// [`init_graphics`](Runtime::init_graphics) records (pins) the `Display`
    /// it is given, and both [`Backend::run_all`](crate::Backend::run_all) —
    /// at entry, before it links the listeners this paragraph warns about —
    /// and the graphics mutators [`add_rect`](Runtime::add_rect),
    /// [`add_rect_in_band`](Runtime::add_rect_in_band) and
    /// [`commit_output`](Runtime::commit_output) `debug_assert` that the
    /// `Display` currently in play matches the pinned one. Reusing a
    /// `Runtime` against a replacement `Display` therefore trips a debug
    /// assertion at the next `run_all` or graphics call rather than silently
    /// linking into freed `wl_list`s. Its limits: it is compiled out of
    /// release builds, and it is a bug detector, not a recovery mechanism —
    /// see `RuntimeInner::pinned_display`'s own (crate-internal) doc for
    /// exactly which sites are covered and why per-setter duplication past
    /// those choke points would be redundant.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] if a shell already exists on this runtime, or if
    /// [`init_graphics`](Runtime::init_graphics) has not run yet;
    /// [`Error::Create`] if wlroots could not create the shell.
    ///
    /// A `version` above 7, the newest this wlroots implements, is
    /// [`Error::Operation`](crate::Error::Operation), with nothing created:
    /// wlroots asserts on it.
    pub fn create_xdg_shell(&self, display: &Display, version: u32) -> Result<()> {
        if self.inner.xdg_shell.borrow().is_some() {
            return Err(Error::Operation("Runtime::create_xdg_shell called twice"));
        }
        if self.inner.graphics.borrow().is_none() {
            return Err(Error::Operation(
                "Runtime::create_xdg_shell before init_graphics",
            ));
        }
        check_version(version, 7, "Runtime::create_xdg_shell above version 7")?;
        // SAFETY: `display` is live for the call; the returned shell is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_xdg_shell_create(display.as_ptr(), version) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_xdg_shell_create"))?;
        // Cached for the lifetime of this `Runtime`, but only valid for the
        // lifetime of *this* `display` — see the "One `Runtime` per
        // `Display`" section above. Nothing here can tell a second call
        // apart by display, which is why the guard above rejects it
        // outright rather than refreshing.
        *self.inner.xdg_shell.borrow_mut() = Some(raw);
        self.inner.xdg_shell_version.set(Some(version));
        Ok(())
    }

    pub(crate) fn xdg_shell_ptr(&self) -> Option<NonNull<sys::wlr_xdg_shell>> {
        *self.inner.xdg_shell.borrow()
    }

    /// The version passed to [`create_xdg_shell`](Runtime::create_xdg_shell),
    /// or `None` before the shell exists. `pub(crate)` rather than public:
    /// it exists only so the toplevel setters can enforce wlroots' own
    /// version asserts, and a consumer that wants to know the version already
    /// has the value it passed in.
    pub(crate) fn xdg_shell_version(&self) -> Option<u32> {
        self.inner.xdg_shell_version.get()
    }

    /// Whether this runtime's xdg shell was created at version `min` or newer.
    ///
    /// `false` when no shell exists, which is the right answer for a version
    /// question and also cannot be reached with a live toplevel.
    fn xdg_shell_at_least(&self, min: u32) -> bool {
        self.xdg_shell_version().is_some_and(|v| v >= min)
    }

    /// The extent guard shared by the toplevel setters whose wlroots call
    /// asserts `width >= 0 && height >= 0` — `set_size` and `set_bounds`.
    /// Refusing here is what keeps that assert (live, because this
    /// distribution ships wlroots without `NDEBUG`) from aborting the
    /// compositor on a bad extent.
    fn non_negative_extent(width: i32, height: i32) -> bool {
        width >= 0 && height >= 0
    }

    /// The version gate, entry lookup and `initialized` check every toplevel
    /// staging setter shares.
    ///
    /// Version table (each the `*_SINCE_VERSION` of the state the setter
    /// stages, matching wlroots' own asserts): tiled 2, bounds 4,
    /// wm_capabilities 5, suspended 6, constrained 7. Setters for older
    /// states pass `min_version: None`.
    ///
    /// Checks run version, then extent, then liveness, then `initialized`: an
    /// old shell reports `None` without touching the extent, a bad extent
    /// without touching the table.
    ///
    /// The last check is here because every `wlr_xdg_toplevel_set_*` ends in
    /// `wlr_xdg_surface_schedule_configure`, which asserts
    /// `surface->initialized`. That flag is false until the client's first
    /// commit and again after an unmap, so without the check each setter
    /// aborts the process on a toplevel that is live but not configurable.
    fn with_live_toplevel(
        &self,
        id: ToplevelId,
        min_version: Option<u32>,
        check_extent: Option<(i32, i32)>,
        f: impl FnOnce(NonNull<sys::wlr_xdg_toplevel>),
    ) -> Option<()> {
        if let Some(min) = min_version
            && !self.xdg_shell_at_least(min)
        {
            return None;
        }
        if let Some((width, height)) = check_extent
            && !Self::non_negative_extent(width, height)
        {
            return None;
        }
        let entry = self.toplevel_entry(id)?;
        // SAFETY: an entry is removed by the destroy callback, which wlroots
        // runs before it frees the toplevel, so a present entry names a live
        // one, whose `base` is non-null (see `configure_toplevel`).
        if !unsafe { (*(*entry.raw.as_ptr()).base).initialized } {
            return None;
        }
        f(entry.raw);
        Some(())
    }

    /// Advertise `zxdg_decoration_manager_v1`.
    ///
    /// Call once, after [`create_xdg_shell`](Runtime::create_xdg_shell) —
    /// decorations are negotiated per toplevel, so a decoration manager with
    /// no shell to hand out toplevels has nothing to attach to. Not checked
    /// here (unlike `create_xdg_shell`'s own `init_graphics` prerequisite):
    /// `wlr_xdg_decoration_manager_v1_create` does not itself require a
    /// shell to exist yet, only that a client's later
    /// `get_toplevel_decoration` name a real toplevel, which is enforced by
    /// wlroots at that point, not by this call.
    ///
    /// Registration of the `new_toplevel_decoration` listener happens inside
    /// [`Backend::run_all`](crate::Backend::run_all) and lives for that
    /// call, so creating the manager after a run has started has no effect
    /// until the next one — the same rule [`create_xdg_shell`](Runtime::create_xdg_shell)
    /// follows.
    ///
    /// The pointer cached here is tied to `display` for good: see
    /// [`create_xdg_shell`](Runtime::create_xdg_shell)'s *One `Runtime` per
    /// `Display`* section, which applies verbatim to this manager.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] if a manager already exists on this runtime;
    /// [`Error::Create`] if wlroots could not create it.
    pub fn create_xdg_decoration_manager(&self, display: &Display) -> Result<()> {
        if self.inner.xdg_decoration_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_xdg_decoration_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is
        // owned by the display and destroyed with it, so this crate never
        // frees it.
        let raw = unsafe { sys::wlr_xdg_decoration_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_xdg_decoration_manager_v1_create"))?;
        *self.inner.xdg_decoration_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    pub(crate) fn xdg_decoration_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_xdg_decoration_manager_v1>> {
        *self.inner.xdg_decoration_manager.borrow()
    }

    /// Advertise `zwp_primary_selection_device_manager_v1` (middle-click
    /// paste). The seat's `request_set_primary_selection` event is wired to
    /// honor it in `backend.rs`'s per-run registration. Errors if called
    /// twice — a second call would advertise a second global.
    pub fn create_primary_selection_manager(&self, display: &Display) -> Result<()> {
        if self.inner.primary_selection_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_primary_selection_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is
        // owned by the display and destroyed with it, so this crate never
        // frees it.
        let raw = unsafe { sys::wlr_primary_selection_v1_device_manager_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create(
            "wlr_primary_selection_v1_device_manager_create",
        ))?;
        *self.inner.primary_selection_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Advertise `zwlr_data_control_manager_v1` so a clipboard manager can
    /// observe and set the selection. wlroots wires it to the seat's
    /// selection automatically; no per-run listener of ours is required.
    /// Errors if called twice.
    pub fn create_data_control_manager(&self, display: &Display) -> Result<()> {
        if self.inner.data_control_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_data_control_manager called twice",
            ));
        }
        // SAFETY: as above — display-owned, never freed by this crate.
        let raw = unsafe { sys::wlr_data_control_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_data_control_manager_v1_create"))?;
        *self.inner.data_control_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Advertise `zwp_virtual_keyboard_manager_v1` so a client can inject a
    /// keyboard input device. The manager's `new_virtual_keyboard` event is
    /// wired in `backend.rs`'s per-run registration to attach the injected
    /// keyboard to the seat (so the seat gains keyboard capability and its
    /// key/enter events mint serials, exactly as a physical keyboard would).
    /// Errors if called twice.
    pub fn create_virtual_keyboard_manager(&self, display: &Display) -> Result<()> {
        if self.inner.virtual_keyboard_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_virtual_keyboard_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_virtual_keyboard_manager_v1_create(display.as_ptr()) };
        let raw =
            NonNull::new(raw).ok_or(Error::Create("wlr_virtual_keyboard_manager_v1_create"))?;
        *self.inner.virtual_keyboard_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    pub(crate) fn virtual_keyboard_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_virtual_keyboard_manager_v1>> {
        *self.inner.virtual_keyboard_manager.borrow()
    }

    /// Advertise `zwlr_virtual_pointer_manager_v1` so a client can inject a
    /// pointer input device. The manager's `new_virtual_pointer` event is
    /// wired in `backend.rs`'s per-run registration to attach the injected
    /// pointer to the seat (so the seat gains pointer capability and its
    /// motion/button events mint serials, exactly as a physical pointer
    /// would). Errors if called twice.
    pub fn create_virtual_pointer_manager(&self, display: &Display) -> Result<()> {
        if self.inner.virtual_pointer_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_virtual_pointer_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_virtual_pointer_manager_v1_create(display.as_ptr()) };
        let raw =
            NonNull::new(raw).ok_or(Error::Create("wlr_virtual_pointer_manager_v1_create"))?;
        *self.inner.virtual_pointer_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `zwlr_screencopy_manager_v1` global, letting clients capture
    /// an output's rendered contents (grim, wf-recorder, screen-sharing
    /// portals). wlroots implements the whole capture flow — buffer
    /// negotiation, the copy, damage, and the `ready`/`failed` result — so
    /// there is nothing further to wire. Errors if called twice.
    pub fn create_screencopy_manager(&self, display: &Display) -> Result<()> {
        if self.inner.screencopy_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_screencopy_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_screencopy_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_screencopy_manager_v1_create"))?;
        *self.inner.screencopy_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `zwp_pointer_constraints_v1` global, letting clients confine
    /// or lock the pointer to a region of a surface. Errors if called twice.
    ///
    /// Constraints end with the [`Backend::run_all`](crate::Backend::run_all)
    /// that they were made in. The active one is deactivated then, and the
    /// client has to make a new one to have the pointer again.
    pub fn create_pointer_constraints_manager(&self, display: &Display) -> Result<()> {
        if self.inner.pointer_constraints_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_pointer_constraints_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_pointer_constraints_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_pointer_constraints_v1_create"))?;
        *self.inner.pointer_constraints_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `zwp_pointer_constraints_v1` manager, once created via
    /// [`Runtime::create_pointer_constraints_manager`] — read by `backend.rs`'s
    /// `register_toplevel_and_input` to link the `new_constraint` listener.
    pub(crate) fn pointer_constraints_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_pointer_constraints_v1>> {
        *self.inner.pointer_constraints_manager.borrow()
    }

    /// Create the `zwp_text_input_manager_v3` global. Apps bind it to declare
    /// an editable field; the crate relays their state to the bound
    /// input-method. Errors if called twice.
    ///
    /// A text input ends with the
    /// [`Backend::run_all`](crate::Backend::run_all) that it was made in: what
    /// the client does with it later is not heard, and it has to make a new one.
    ///
    /// Input methods do not work at the lock screen: no text input is entered while
    /// the session is locked, not even one of the locker, and what it asks for is
    /// not passed on.
    pub fn create_text_input_manager(&self, display: &Display) -> Result<()> {
        if self.inner.text_input_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_text_input_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_text_input_manager_v3_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_text_input_manager_v3_create"))?;
        *self.inner.text_input_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `zwp_input_method_manager_v2` global. At most one client per
    /// seat is tracked (decision #3); a second is sent `unavailable`. Errors
    /// if called twice.
    ///
    /// Input methods do not carry over between runs. When the
    /// [`Backend::run_all`](crate::Backend::run_all) that one was made in
    /// returns, the keys that its grab holds are released, it is deactivated,
    /// and it is sent `unavailable`; the client has to make a new one. The
    /// handler is not told, as its run is over.
    ///
    /// Nor do they work at the lock screen. While the session is locked an input
    /// method is told of no text input and of no key, what it commits is dropped,
    /// and its popups are not shown. For another way to type a password there, see
    /// [`SeatHandler::virtual_input_while_locked`](crate::SeatHandler::virtual_input_while_locked).
    pub fn create_input_method_manager(&self, display: &Display) -> Result<()> {
        if self.inner.input_method_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_input_method_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_input_method_manager_v2_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_input_method_manager_v2_create"))?;
        *self.inner.input_method_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `wp_tearing_control_manager_v1` global, so clients can
    /// hint at tearing presentation. `version` is the protocol version to
    /// advertise (1 is current). Errors if called twice.
    ///
    /// Once created, a surface's effective hint is readable through
    /// [`Surface::tearing_hint`] (and its by-id form [`Runtime::tearing_hint`]).
    ///
    /// A `version` above 1, the newest this wlroots implements, is
    /// [`Error::Operation`](crate::Error::Operation), with nothing created:
    /// wlroots asserts on it.
    pub fn create_tearing_control_manager(&self, display: &Display, version: u32) -> Result<()> {
        if self.inner.tearing_control_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_tearing_control_manager called twice",
            ));
        }
        check_version(
            version,
            1,
            "Runtime::create_tearing_control_manager above version 1",
        )?;
        // SAFETY: `display` is live for the call; the returned manager is
        // owned by the display and destroyed with it, so this crate never
        // frees it.
        let raw = unsafe { sys::wlr_tearing_control_manager_v1_create(display.as_ptr(), version) };
        let raw =
            NonNull::new(raw).ok_or(Error::Create("wlr_tearing_control_manager_v1_create"))?;
        *self.inner.tearing_control_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `wp_tearing_control_manager_v1` global, once created via
    /// [`Runtime::create_tearing_control_manager`], or `None`.
    ///
    /// Read by [`Runtime::surface`] and `backend.rs`'s `with_surface` to cache
    /// the manager on every [`Surface`] handle, so the tearing accessors can
    /// read a surface's hint. Copied out with the `RefCell` borrow released
    /// before returning, so a caller that then re-enters wlroots cannot
    /// double-borrow it.
    pub(crate) fn tearing_control_manager(
        &self,
    ) -> Option<NonNull<sys::wlr_tearing_control_manager_v1>> {
        *self.inner.tearing_control_manager.borrow()
    }

    /// The `zwp_text_input_manager_v3` manager, once created via
    /// [`Runtime::create_text_input_manager`] — read by `backend.rs` to link
    /// the `new_text_input` listener that populates
    /// [`RuntimeInner::text_inputs`].
    pub(crate) fn text_input_manager_ptr(&self) -> Option<NonNull<sys::wlr_text_input_manager_v3>> {
        *self.inner.text_input_manager.borrow()
    }

    /// The `zwp_input_method_manager_v2` manager, once created via
    /// [`Runtime::create_input_method_manager`] — read by `backend.rs` to link
    /// the `new_input_method` listener that sets [`RuntimeInner::input_method`].
    pub(crate) fn input_method_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_input_method_manager_v2>> {
        *self.inner.input_method_manager.borrow()
    }

    /// Debug accessor: the number of tracked `zwp_text_input_v3` objects.
    ///
    /// Exists only so the `tests/input_method.rs` integration test — which
    /// cannot see the `pub(crate)` [`RuntimeInner::text_inputs`] map — can
    /// assert the relay's resting state. `#[doc(hidden)]` keeps it out of the
    /// public surface; it is not part of the crate's API.
    #[doc(hidden)]
    pub fn rt_debug_text_input_count(&self) -> usize {
        self.inner.text_inputs.borrow().len()
    }

    /// Debug accessor: the number of tracked `zwp_input_method_v2` popup
    /// surfaces.
    ///
    /// Exists for the same reason [`Runtime::rt_debug_text_input_count`] does —
    /// so `tests/input_method.rs` can assert the popup table's resting state
    /// without seeing the `pub(crate)` [`RuntimeInner::input_method_popups`]
    /// map. `#[doc(hidden)]` keeps it out of the public surface; it is not part
    /// of the crate's API.
    #[doc(hidden)]
    pub fn rt_debug_input_popup_count(&self) -> usize {
        self.inner.input_method_popups.borrow().len()
    }

    /// The scene node a placed input-method popup's entry tracks, for tests:
    /// lets a behavioural test capture the node while the popup is placed and
    /// assert it is gone after teardown (the regression tripwire for destroying
    /// the node on popup destroy). `None` for an unknown id, a destroyed
    /// popup, or a popup placed without a node. `#[doc(hidden)]` keeps it out
    /// of the public surface; it is not part of the crate's API.
    #[doc(hidden)]
    pub fn rt_debug_input_popup_node(&self, popup: InputPopupSurfaceId) -> Option<NodeId> {
        self.inner.input_method_popups.borrow().get(&popup.0)?.node
    }

    /// The client `wlr_surface` an input-method popup renders, for the
    /// compositor's placement math.
    ///
    /// `None` if this runtime has no popup under `popup` (an unknown id, or one
    /// whose popup has already been destroyed — its entry is evicted from the
    /// runtime's `input_method_popups` table by the popup's own `destroy`
    /// listener before wlroots frees it), or if the popup has not yet been
    /// given a surface: a live-entry lookup does not promise a mapped surface,
    /// only that the popup object stands.
    pub fn input_popup_surface(&self, popup: InputPopupSurfaceId) -> Option<*mut sys::wlr_surface> {
        let surface = unsafe { (*self.input_popup_raw(popup)?.as_ptr()).surface };
        if surface.is_null() {
            return None;
        }
        Some(surface)
    }

    /// The committed size of an input-method popup's client surface, in
    /// surface-local pixels — the extent a compositor re-places the popup's
    /// node against on [`SeatHandler::popup_repositioned`](crate::SeatHandler::popup_repositioned).
    ///
    /// Reads the surface's committed `current` size, the same state a mapped
    /// check would consult: `(0, 0)` before the client commits a buffer, not
    /// `None` — `None` is reserved for "no popup under `popup`" (an unknown
    /// id, or one whose popup has already been destroyed) and for a popup
    /// with no surface yet, the identical miss contract
    /// [`input_popup_surface`](Runtime::input_popup_surface) documents.
    pub fn input_popup_size(&self, popup: InputPopupSurfaceId) -> Option<(i32, i32)> {
        let surface = self.input_popup_surface(popup)?;
        // SAFETY: `input_popup_surface` resolved a live entry's non-null client
        // surface — live by the argument `input_popup_raw`'s own doc gives
        // (the entry stands only while the popup does, and the client keeps
        // the surface past the popup's destroy). Reading its committed
        // `current` size reads borrowed memory this crate never owns and
        // copies two integers out.
        let (width, height) = unsafe { ((*surface).current.width, (*surface).current.height) };
        Some((width, height))
    }

    /// The live `wlr_input_popup_surface_v2` behind `popup`, `None` for an
    /// unknown or destroyed id. The single site encoding the miss semantics
    /// every popup accessor shares.
    fn input_popup_raw(
        &self,
        popup: InputPopupSurfaceId,
    ) -> Option<NonNull<sys::wlr_input_popup_surface_v2>> {
        let raw = self.inner.input_method_popups.borrow().get(&popup.0)?.raw;
        // SAFETY: the entry is removed only by the popup's own `destroy`
        // listener, which fires before wlroots frees the popup, so `raw` names a
        // live `wlr_input_popup_surface_v2`; reading its `surface` field reads
        // borrowed memory this crate never owns and copies nothing out.
        Some(raw)
    }

    /// The tracked popup id for a client `wlr_surface`, or `None` when this
    /// runtime tracks no popup under it.
    ///
    /// Wraps `wlr_input_popup_surface_v2_try_from_wlr_surface` (the downcast)
    /// and matches the resulting popup against the tracked entries' `raw`
    /// pointers — the reverse lookup the downcast enables. `None` for a null
    /// surface (never dereferenced — the null check comes first), for a
    /// surface with a different role or a destroyed popup (both of which the
    /// downcast reports as null), and for a live popup this runtime does not
    /// track.
    ///
    /// # Safety
    ///
    /// `surface` must be null or point at a live `wlr_surface`: a non-null
    /// argument is read by the downcast to decide the surface's role, so a
    /// dangling pointer is undefined behaviour. In practice callers pass back
    /// surfaces [`input_popup_surface`](Runtime::input_popup_surface) handed
    /// out, which are live while their entry stands.
    pub unsafe fn try_input_popup_surface(
        &self,
        surface: *mut sys::wlr_surface,
    ) -> Option<InputPopupSurfaceId> {
        if surface.is_null() {
            return None;
        }
        // SAFETY: `surface` is non-null per the check above. The downcast only
        // reads the surface's role to decide whether it backs a popup and
        // returns null for anything else, which `NonNull::new` turns into the
        // miss below; the returned popup is borrowed, never freed here.
        let popup = unsafe { sys::wlr_input_popup_surface_v2_try_from_wlr_surface(surface) };
        let popup = NonNull::new(popup)?;
        // Borrow, scan, copy the id out, drop the borrow: the FFI call above
        // already returned, so no borrow crosses it.
        self.inner
            .input_method_popups
            .borrow()
            .iter()
            .find_map(|(&key, entry)| (entry.raw == popup).then_some(InputPopupSurfaceId(key)))
    }

    /// The id of the tracked output behind a client resource, if it names
    /// one of this runtime's outputs.
    ///
    /// `None` for a null resource, a resource that is not an output, or an
    /// output this runtime does not track (already destroyed, or announced
    /// while no run was active).
    ///
    /// # Safety
    ///
    /// `resource` must be null or point at a live `wl_resource`: a non-null
    /// argument is read by the downcast, so a dangling pointer is undefined
    /// behaviour. In practice callers pass back resources wlroots handed
    /// out, which are live while their object stands.
    pub unsafe fn try_output_from_resource(
        &self,
        resource: *mut sys::wl_resource,
    ) -> Option<OutputId> {
        let resource = NonNull::new(resource)?;
        // SAFETY: `resource` is live per the caller's contract.
        if !unsafe { resource_is(resource, c"wl_output") } {
            return None;
        }
        // SAFETY: as above, and it is a `wl_output`, which wlroots asserts. The
        // answer is null for one whose output has gone, which `NonNull::new`
        // turns into the miss below; it is borrowed, never freed here.
        let output = unsafe { sys::wlr_output_from_resource(resource.as_ptr()) };
        let output = NonNull::new(output)?;
        // Borrow, scan, copy the id out, drop the borrow: the FFI call above
        // already returned, so no borrow crosses it.
        self.inner
            .outputs
            .borrow()
            .iter()
            .find_map(|(&id, raw)| (*raw == output).then_some(id))
    }

    /// Place an input-method popup's client surface in the scene under `band`,
    /// returning the [`NodeId`] of the created subsurface tree.
    ///
    /// Wraps `wlr_scene_subsurface_tree_create` over the popup's own
    /// `wlr_surface`, so the crate keeps every scene-graph FFI on its side and
    /// the compositor stays pure geometry: it hands back a node the compositor
    /// then positions with [`set_node_position`](Runtime::set_node_position)
    /// (the node is `NodeOrigin::Owned`, like every other node this API
    /// creates). The [`NodeId`] is also stored back on the popup's entry so a
    /// later reposition can find it. Popups belong in [`Band::Top`] per the
    /// relay plan, but any band is accepted other than [`Band::Lock`]: no input
    /// method gets to show something on the lock screen. In the others it is hidden
    /// for as long as the session is locked.
    ///
    /// `None` for [`Band::Lock`], if this runtime has no popup under `popup`, if the
    /// popup has no surface yet (both via `input_popup_surface`), before
    /// [`init_graphics`](Runtime::init_graphics) has run, if wlroots refuses
    /// the node, or — the one retryable case — while a
    /// [`with_node`](Runtime::with_node) borrow or a
    /// [`for_each_buffer`](Runtime::for_each_buffer) walk is live: inserting a
    /// node mid-walk rewires the tail wlroots is about to reach (the same
    /// scene-insertion gate [`add_rect_in_band`](Runtime::add_rect_in_band)
    /// carries, and for the identical reason), so a caller that gets `None`
    /// mid-walk retries after it. Every other `None` is final for this id.
    pub fn add_input_popup_in_band(
        &self,
        popup: InputPopupSurfaceId,
        band: Band,
    ) -> Option<NodeId> {
        // Refused while a node borrow or a scene walk is live — see
        // `add_rect_in_band`'s own comment for the full argument: inserting a
        // node mid-walk rewires the tail wlroots' `wl_list_for_each` cursor is
        // about to reach.
        if band == Band::Lock || self.scene_is_being_walked() {
            return None;
        }
        let surface = self.input_popup_surface(popup)?;
        if surface.is_null() {
            return None;
        }
        let tree = self.band_ptr(band)?;
        // SAFETY: `tree` is one of the six band trees `init_graphics` created and
        // this runtime owns; it outlives the call. `surface` is the popup's live
        // client surface (resolved from a live entry just above, and null-checked)
        // — `wlr_scene_subsurface_tree_create` builds a scene subtree under `tree`
        // tracking that surface and its subsurfaces.
        let scene_tree = unsafe { sys::wlr_scene_subsurface_tree_create(tree.as_ptr(), surface) };
        let scene_tree = NonNull::new(scene_tree)?;
        // SAFETY: `scene_tree` is the tree wlroots just created, so nothing has
        // had the chance to attach a payload of this kind to its node yet.
        let id = unsafe {
            self.record_node(
                &raw mut (*scene_tree.as_ptr()).node,
                NodeOrigin::Owned,
                None,
            )
        }?;
        // Store the node back on the popup's entry so a later reposition (B7/A12)
        // can find it. A repeat placement destroys the previous tree first:
        // overwriting the handle would orphan a still-visible subtree the
        // popup-destroy teardown could never reach afterwards. The borrow ends
        // with this block, before the destroy below.
        let previous = {
            let mut popups = self.inner.input_method_popups.borrow_mut();
            let Some(entry) = popups.get_mut(&popup.0) else {
                // The entry was evicted between the resolve above and this
                // write — in single-threaded emission that is a destroy racing
                // this call. Assert rather than returning a `Some` id the
                // popup table does not track.
                debug_assert!(
                    false,
                    "input popup entry evicted between resolve and node store-back"
                );
                return None;
            };
            entry.node.replace(id)
        };
        if let Some(previous) = previous {
            // Cannot refuse: the live-walk gate at the top of this function
            // already returned `None`, and the id was live in this table.
            let _ = self.destroy_node(previous);
        }
        Some(id)
    }

    /// Tell an input-method popup the anchor rectangle its candidate list should
    /// sit against — the `text_input_rectangle` the protocol carries.
    ///
    /// `rect` is in the coordinate space the popup's own surface uses, exactly
    /// as the input-method-v2 protocol defines it. Wraps
    /// `wlr_input_popup_surface_v2_send_text_input_rectangle`.
    ///
    /// `None` (sending nothing) if this runtime has no popup under `popup`.
    pub fn send_input_popup_rectangle(
        &self,
        popup: InputPopupSurfaceId,
        rect: Box2D,
    ) -> Option<()> {
        let raw = self.input_popup_raw(popup)?;
        let mut sbox = sys::wlr_box {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        };
        // SAFETY: `raw` names a live popup — see `input_popup_surface` for the
        // liveness argument. `sbox` is a live local for the duration of the call,
        // which is all the send reads before copying it into the wire message; the
        // C parameter is `*mut` but the send only reads through it.
        unsafe {
            sys::wlr_input_popup_surface_v2_send_text_input_rectangle(raw.as_ptr(), &raw mut sbox);
        }
        Some(())
    }

    /// The cursor rectangle the currently-focused text-input last committed —
    /// the anchor a compositor positions an input-method popup against.
    ///
    /// Reads the active `zwp_input_method_v2`'s focused text-input (its
    /// `focused_text_input` key into the runtime's `text_inputs` table) and returns
    /// that text-input's `current.cursor_rectangle`. `None` when no input-method
    /// is bound, when none of its text-inputs is the activation-driving focus, or
    /// when that focus names a text-input this runtime no longer tracks.
    pub fn focused_text_input_cursor_rectangle(&self) -> Option<Box2D> {
        let key = self
            .inner
            .input_method
            .borrow()
            .as_ref()?
            .focused_text_input?;
        let raw = self.inner.text_inputs.borrow().get(&key)?.raw;
        // SAFETY: a `text_inputs` entry is evicted by its own `destroy` listener
        // before wlroots frees the `wlr_text_input_v3`, so a resolvable key names
        // a live object; reading its `current.cursor_rectangle` (a `wlr_box` held
        // by value) only reads borrowed memory this crate never owns.
        let b = unsafe { (*raw.as_ptr()).current.cursor_rectangle };
        Some(Box2D::new(b.x, b.y, b.width, b.height))
    }

    /// The live `wlr_input_method_v2` this runtime tracks, `None` when no
    /// input-method is bound. The single site encoding the miss semantics the
    /// IME-state readers share — `input_popup_raw`'s role for popups.
    fn input_method_raw(&self) -> Option<NonNull<sys::wlr_input_method_v2>> {
        let raw = self.inner.input_method.borrow().as_ref()?.raw;
        // SAFETY: the entry is cleared only by the input-method's own `destroy`
        // listener, which fires before wlroots frees it, so a resolvable entry
        // names a live `wlr_input_method_v2`; callers read only its inline
        // `pending`/`current` fields — borrowed memory this crate never owns,
        // copied out, never freed.
        Some(raw)
    }

    /// The staged IME state: what the bound input-method offered but has not
    /// committed, copied out of its `pending` field.
    ///
    /// `None` when no input-method is bound. The staged half of the
    /// pending/committed pair — never feed this to the re-forward path, which
    /// takes [`CommittedImeState`]; the types make that mix-up a compile error.
    pub fn pending_ime_state(&self) -> Option<PendingImeState> {
        let raw = self.input_method_raw()?;
        // SAFETY: live per `input_method_raw`; `pending` is an inline field, so
        // borrowing it borrows the live input-method for the copy below.
        let state = unsafe { &(*raw.as_ptr()).pending };
        Some(PendingImeState::from_state(state))
    }

    /// The committed IME state: the generation the bound input-method last
    /// committed, copied out of its `current` field.
    ///
    /// `None` when no input-method is bound. This is the generation the relay
    /// forwards (M8-2) and the preedit overlay renders.
    pub fn committed_ime_state(&self) -> Option<CommittedImeState> {
        let raw = self.input_method_raw()?;
        // SAFETY: live per `input_method_raw`; `current` is an inline field, so
        // borrowing it borrows the live input-method for the copy below.
        let state = unsafe { &(*raw.as_ptr()).current };
        Some(CommittedImeState::from_state(state))
    }

    /// The staged text-input state: what the activation-driving text-input
    /// offered but has not committed, copied out of its `pending` field.
    ///
    /// `None` when no input-method is bound, when none of its text-inputs is
    /// the activation-driving focus, or when that focus names a text-input
    /// this runtime no longer tracks — the same miss chain as
    /// [`focused_text_input_cursor_rectangle`](Runtime::focused_text_input_cursor_rectangle).
    pub fn pending_text_input_state(&self) -> Option<PendingTextInputState> {
        let key = self
            .inner
            .input_method
            .borrow()
            .as_ref()?
            .focused_text_input?;
        let raw = self.inner.text_inputs.borrow().get(&key)?.raw;
        // SAFETY: a `text_inputs` entry is evicted by its own `destroy` listener
        // before wlroots frees the `wlr_text_input_v3`, so a resolvable key
        // names a live object; `pending` is read by value out of it.
        let state = unsafe { &(*raw.as_ptr()).pending };
        Some(PendingTextInputState::from_state(state))
    }

    /// The committed text-input state: the generation the activation-driving
    /// text-input last committed, copied out of its `current` field, including
    /// the cursor rectangle.
    ///
    /// Same miss chain as [`pending_text_input_state`](Runtime::pending_text_input_state).
    /// This is the generation the relay forwards to the input-method (M8-2).
    pub fn committed_text_input_state(&self) -> Option<CommittedTextInputState> {
        let key = self
            .inner
            .input_method
            .borrow()
            .as_ref()?
            .focused_text_input?;
        let raw = self.inner.text_inputs.borrow().get(&key)?.raw;
        // SAFETY: a `text_inputs` entry is evicted by its own `destroy` listener
        // before wlroots frees the `wlr_text_input_v3`, so a resolvable key
        // names a live object; `current` is read by value out of it.
        let state = unsafe { &(*raw.as_ptr()).current };
        Some(CommittedTextInputState::from_state(state))
    }

    /// Destroy the input-method's active keyboard grab, if one is held.
    ///
    /// Wraps `wlr_input_method_keyboard_grab_v2_destroy`: the explicit-teardown
    /// shape of [`destroy_node`](Runtime::destroy_node). `true` when a grab was
    /// held and is now destroyed; `false` when no input-method is bound or no
    /// grab is held. The grab's `destroy` registration is taken (unlinking the
    /// crate's listener while the grab still stands) before the destructor
    /// runs, so its synchronous `destroy` emission reaches no crate listener —
    /// and even a stale fire would no-op on the address check in
    /// `on_input_method_grab_destroy`.
    pub fn destroy_keyboard_grab(&self) -> bool {
        let grab = {
            let mut ime = self.inner.input_method.borrow_mut();
            let Some(entry) = ime.as_mut() else {
                return false;
            };
            let Some(grab) = entry.keyboard_grab.take() else {
                return false;
            };
            entry.keyboard_grab_destroy = None;
            grab
        };
        // SAFETY: the entry holds `Some` only while the grab is alive (cleared
        // by the grab's own destroy, and the entry itself outlives the grab),
        // so `grab` names a live
        // `wlr_input_method_keyboard_grab_v2` the destructor takes ownership
        // of. The table borrow ended with the block above, so the
        // destructor's synchronous `destroy` emission cannot observe a held
        // borrow.
        unsafe { sys::wlr_input_method_keyboard_grab_v2_destroy(grab.as_ptr()) };
        true
    }

    /// The live keyboard's committed state, or `None` when no keyboard is
    /// tracked (no device announced, or every keyboard unplugged). The
    /// committed half of the pending/committed pair — never feed the staged
    /// half to a committed-only path, the types make that a compile error.
    /// Copied out of the seat's active keyboard when a seat exists, otherwise
    /// the first tracked keyboard, matching `on_key`'s own `wlr_seat_get_keyboard`
    /// resolution; `None` mirrors the IME state readers' miss shape.
    pub fn keyboard_state(&self) -> Option<KeyboardState> {
        let kb = self.keyboard_raw()?;
        // SAFETY: `keyboard_raw` returned a live keyboard; reading its fields is a
        // borrowed read of wlroots-owned memory, never freed by this crate.
        let kb_ref = unsafe { &*kb.as_ptr() };
        Some(KeyboardState::from_raw(kb_ref))
    }

    /// The staged keyboard state, or `None` when no keyboard is tracked.
    ///
    /// Same miss chain as [`Runtime::keyboard_state`]. wlroots 0.20 does not
    /// double-buffer `wlr_keyboard`, so this currently reads the same live
    /// keyboard as the committed side — a distinct type keeps the pending/committed
    /// contract honest without adding a wlroots field that does not exist.
    pub fn pending_keyboard_state(&self) -> Option<PendingKeyboardState> {
        let kb = self.keyboard_raw()?;
        // SAFETY: as for `keyboard_state`.
        let kb_ref = unsafe { &*kb.as_ptr() };
        Some(PendingKeyboardState::from_raw(kb_ref))
    }

    /// The `wlr_keyboard` behind a tracked [`KeyboardGroupId`], or `None` for
    /// an unknown or destroyed id. The group owns a `wlr_keyboard` as its
    /// first field (`wlr_keyboard_group.keyboard`), so the group's committed
    /// state is that keyboard's state — see [`KeyboardState`].
    /// Miss `None` matches every other by-id accessor in this crate (FIX-3).
    pub fn keyboard_group_state(&self, id: KeyboardGroupId) -> Option<KeyboardState> {
        let raw = self.keyboard_group_raw(id)?;
        // SAFETY: entry is live until the group's destroy listener evicts it before
        // wlroots frees the group; `keyboard` is an inline field, borrowing it borrows the live group.
        let kb = unsafe { &(*raw.as_ptr()).keyboard };
        Some(KeyboardState::from_raw(kb))
    }

    /// The live `wlr_keyboard_group` behind `id`, or `None` for an unknown id.
    fn keyboard_group_raw(&self, id: KeyboardGroupId) -> Option<NonNull<sys::wlr_keyboard_group>> {
        let raw = self.inner.keyboard_groups.borrow().get(&id.0)?.raw;
        Some(raw)
    }

    /// Reverse lookup: the [`KeyboardGroupId`] for a live `wlr_keyboard_group`,
    /// or `None` when this runtime tracks no group under it. A direct
    /// membership check on the group's own address — the map key — so the
    /// same shape as [`Runtime::try_tablet_tool`]: `None` for null, for a
    /// group this runtime does not track, and for a dangling pointer
    /// (which is UB to pass — see `# Safety`).
    ///
    /// # Safety
    ///
    /// `group` must be null or point at a live `wlr_keyboard_group`.
    pub unsafe fn try_keyboard_group(
        &self,
        group: *mut sys::wlr_keyboard_group,
    ) -> Option<KeyboardGroupId> {
        let key = NonNull::new(group)?.as_ptr() as usize;
        self.inner
            .keyboard_groups
            .borrow()
            .contains_key(&key)
            .then_some(KeyboardGroupId(key))
    }

    /// Debug accessor: number of tracked keyboard groups.
    #[doc(hidden)]
    pub fn rt_debug_keyboard_group_count(&self) -> usize {
        self.inner.keyboard_groups.borrow().len()
    }

    /// Resolve the live keyboard for snapshots: the seat's active keyboard when
    /// a seat exists (the same `wlr_seat_get_keyboard` `on_key` funnels through),
    /// otherwise the first device in [`RuntimeInner::keyboards`].
    fn keyboard_raw(&self) -> Option<NonNull<sys::wlr_keyboard>> {
        if let Some(seat) = self.seat_ptr() {
            // SAFETY: `seat` is live per `seat_ptr`; `wlr_seat_get_keyboard` returns a
            // borrowed `wlr_keyboard` or null, which this crate never frees.
            let kb = unsafe { sys::wlr_seat_get_keyboard(seat.as_ptr()) };
            if let Some(kb) = NonNull::new(kb) {
                return Some(kb);
            }
        }
        // Copy the entry out, drop the borrow before return — no borrow crosses FFI.
        let keyboards = self.inner.keyboards.borrow();
        keyboards.iter().find(|kb| kb.watched).map(|kb| kb.raw)
    }

    /// Create a `wlr_keyboard_group` and track it under a fresh
    /// [`KeyboardGroupId`] keyed by the group's address. Returns `None` if
    /// wlroots could not allocate the group.
    pub fn create_keyboard_group(&self) -> Option<KeyboardGroupId> {
        // SAFETY: `wlr_keyboard_group_create` returns a freshly allocated group.
        let raw = unsafe { sys::wlr_keyboard_group_create() };
        let raw = NonNull::new(raw)?;
        let key = raw.as_ptr() as usize;
        self.inner
            .keyboard_groups
            .borrow_mut()
            .insert(key, KeyboardGroupEntry { raw });
        Some(KeyboardGroupId(key))
    }

    /// Destroy a tracked keyboard group. `true` when a group was tracked under
    /// `id` and is now destroyed; `false` for unknown or already-destroyed.
    pub fn destroy_keyboard_group(&self, id: KeyboardGroupId) -> bool {
        let entry = {
            let mut groups = self.inner.keyboard_groups.borrow_mut();
            match groups.remove(&id.0) {
                Some(e) => e,
                None => return false,
            }
        };
        // SAFETY: `entry.raw` is live per the table invariant. No borrow held across FFI.
        unsafe { sys::wlr_keyboard_group_destroy(entry.raw.as_ptr()) };
        true
    }

    /// Create the `wp_cursor_shape_manager_v1` global, letting clients name
    /// the cursor image they want instead of drawing their own. Errors if
    /// called twice.
    ///
    /// wlroots does not apply the request itself — its own doc on
    /// `wlr_cursor_shape_manager_v1` says a compositor should handle the
    /// `request_set_shape` event "in the same way as
    /// `wlr_seat.events.request_set_cursor`" — so this only advertises the
    /// global and wires each request through to
    /// [`crate::SeatHandler::request_set_shape`]; applying it is
    /// [`Runtime::set_cursor_shape`], called from that handler.
    pub fn create_cursor_shape_manager(&self, display: &Display) -> Result<()> {
        if self.inner.cursor_shape_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_cursor_shape_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        // `2` is the newest version this build's headers support —
        // `wp_cursor_shape_device_v1_shape`'s `DND_ASK`/`ALL_RESIZE` variants
        // were both added in cursor-shape-v1 version 2, and both are present
        // in the bound enum (see `CursorShape::from_raw`).
        let raw = unsafe { sys::wlr_cursor_shape_manager_v1_create(display.as_ptr(), 2) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_cursor_shape_manager_v1_create"))?;
        *self.inner.cursor_shape_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `wp_cursor_shape_manager_v1` manager, once created via
    /// [`Runtime::create_cursor_shape_manager`] — read by `backend.rs`'s
    /// `register_toplevel_and_input` to link the `request_set_shape` listener.
    pub(crate) fn cursor_shape_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_cursor_shape_manager_v1>> {
        *self.inner.cursor_shape_manager.borrow()
    }

    /// Create the `xdg_activation_v1` global, letting a client request that
    /// one of its surfaces be given focus. Errors if called twice.
    ///
    /// wlroots validates every request before it reaches
    /// [`crate::SeatHandler::request_activate`] — see [`crate::ActivationToken`]'s
    /// own doc — so that handler only ever sees issuance wlroots itself
    /// accepted. Applying (or refusing) the activation is entirely the
    /// compositor's own focus-steal policy; this crate neither steals focus
    /// nor blocks the request on its own.
    pub fn create_xdg_activation_manager(&self, display: &Display) -> Result<()> {
        if self.inner.xdg_activation_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_xdg_activation_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        // `wlr_xdg_activation_v1_create` takes no version argument — the
        // protocol has had exactly one interface version since it was
        // introduced.
        let raw = unsafe { sys::wlr_xdg_activation_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_xdg_activation_v1_create"))?;
        *self.inner.xdg_activation_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `xdg_activation_v1` manager, once created via
    /// [`Runtime::create_xdg_activation_manager`] — read by `backend.rs`'s
    /// `register_toplevel_and_input` to link the `request_activate` listener.
    pub(crate) fn xdg_activation_manager_ptr(&self) -> Option<NonNull<sys::wlr_xdg_activation_v1>> {
        *self.inner.xdg_activation_manager.borrow()
    }

    /// Create the `zwlr_gamma_control_manager_v1` global, letting a client
    /// (a night-light tool such as `wlsunset` or `gammastep`) set a per-output
    /// gamma ramp. Errors if called twice, or if [`Runtime::init_graphics`]
    /// has not run yet — there is no scene to wire the manager into before
    /// that.
    ///
    /// Wired straight into this runtime's scene via
    /// `wlr_scene_set_gamma_control_manager_v1` — wlroots' own header
    /// documents this as *the* way to handle `gamma_control_v1` for a scene
    /// ("Handles gamma_control_v1 for all outputs in the scene"), and this
    /// crate always renders through a scene. Nothing here reimplements the
    /// apply/fail/destroy dance by hand: this wlroots build exposes no public
    /// `wlr_output_state` gamma-LUT setter to reimplement it *with* — only
    /// `wlr_gamma_control_v1_apply(control, output_state)`, which the scene
    /// integration already calls on the compositor's behalf during its own
    /// commit. A compositor that wants to know when an output's gamma
    /// changed overrides [`crate::OutputHandler::gamma_control_changed`]; it
    /// is a notification alongside the scene's automatic apply, not a hook
    /// this crate expects it to drive the apply through.
    pub fn create_gamma_control_manager(&self, display: &Display) -> Result<()> {
        if self.inner.gamma_control_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_gamma_control_manager called twice",
            ));
        }
        let scene = self.scene_ptr().ok_or(Error::Operation(
            "Runtime::create_gamma_control_manager called before Runtime::init_graphics",
        ))?;
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_gamma_control_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_gamma_control_manager_v1_create"))?;
        // SAFETY: `scene` is this runtime's own live scene, created by
        // `init_graphics` and never freed while `self` lives; `raw` was just
        // null-checked and is owned by `display`, which outlives `scene`
        // (both are freed when `display` is). `wlr_scene_set_gamma_control_manager_v1`
        // asserts a scene has no manager set yet — the double-create guard
        // above is what makes that true, since this is the only call site.
        unsafe {
            sys::wlr_scene_set_gamma_control_manager_v1(scene.as_ptr(), raw.as_ptr());
        }
        *self.inner.gamma_control_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `zwlr_gamma_control_manager_v1` manager, once created via
    /// [`Runtime::create_gamma_control_manager`] — read by `backend.rs`'s
    /// `register_toplevel_and_input` to link the `set_gamma` notification
    /// listener.
    pub(crate) fn gamma_control_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_gamma_control_manager_v1>> {
        *self.inner.gamma_control_manager.borrow()
    }

    /// Create the `zwlr_output_manager_v1` global, letting clients enumerate
    /// output heads and request an atomic reconfiguration. Errors if called
    /// twice.
    pub fn create_output_manager(&self, display: &Display) -> Result<()> {
        if self.inner.output_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_output_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_output_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_output_manager_v1_create"))?;
        *self.inner.output_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `zwlr_output_manager_v1` manager, once created via
    /// [`Runtime::create_output_manager`] — read by `backend.rs`'s
    /// manager-setup block to link the `apply`/`test` listeners, and by
    /// [`update_output_manager_state`](Runtime::update_output_manager_state).
    pub(crate) fn output_manager_ptr(&self) -> Option<NonNull<sys::wlr_output_manager_v1>> {
        *self.inner.output_manager.borrow()
    }

    /// Create the `zwlr_output_power_manager_v1` global, letting clients
    /// request an output power mode. Errors if called twice.
    ///
    /// Create before [`Backend::run_all`](crate::Backend::run_all): the
    /// `set_mode` listener is linked during run setup, so a manager created
    /// mid-run takes effect on the next run.
    pub fn create_power_manager(&self, display: &Display) -> Result<()> {
        if self.inner.power_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_power_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_output_power_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_output_power_manager_v1_create"))?;
        *self.inner.power_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `zwlr_output_power_manager_v1` manager, once created via
    /// [`Runtime::create_power_manager`] — read by `backend.rs`'s
    /// manager-setup block to link the `set_mode` listener.
    pub(crate) fn power_manager_ptr(&self) -> Option<NonNull<sys::wlr_output_power_manager_v1>> {
        *self.inner.power_manager.borrow()
    }

    /// Broadcast the compositor's current output layout to
    /// `zwlr_output_manager_v1` clients.
    ///
    /// Builds a fresh `wlr_output_configuration_v1` describing every output
    /// this runtime knows of — one config head per output, pre-filled by
    /// wlroots from the output's committed state (enabled/mode/scale/transform)
    /// and given its layout position from
    /// [`output_layout_box`](Runtime::output_layout_box), or the one that
    /// [`remove_from_layout`](Runtime::remove_from_layout) was given — then hands it to
    /// `wlr_output_manager_v1_set_configuration`, which takes ownership and
    /// sends the current state to bound clients.
    ///
    /// A no-op when no manager has been created (a compositor that never called
    /// [`create_output_manager`](Runtime::create_output_manager)). Compositors
    /// call this after any output change — hotplug, or applying a persisted
    /// layout — so clients see an up-to-date view.
    pub fn update_output_manager_state(&self) {
        let Some(manager) = self.output_manager_ptr() else {
            return;
        };

        // Snapshot the (id, raw) pairs before any wlroots call below, so no
        // `outputs` borrow is held across FFI, matching every other method
        // here. `output_layout_box` borrows `graphics`, not `outputs`, so
        // querying positions after the snapshot is borrow-safe.
        let outputs: Vec<(OutputId, NonNull<sys::wlr_output>)> = self
            .inner
            .outputs
            .borrow()
            .iter()
            .map(|(id, raw)| (*id, *raw))
            .collect();

        // SAFETY: `wlr_output_configuration_v1_create` allocates a fresh,
        // owned configuration. Each recorded `raw` names an output still live
        // in this run — `forget_output` removes an entry synchronously before
        // wlroots frees the output — so passing it to
        // `wlr_output_configuration_head_v1_create` (which reads the output and
        // links a head into the config) is sound. The head it returns is owned
        // by the config; writing its `state.x`/`.y` is a plain field
        // assignment. `set_configuration` takes ownership of the config and
        // frees it, so this crate never touches it again.
        unsafe {
            let config = sys::wlr_output_configuration_v1_create();
            if config.is_null() {
                return;
            }
            for (id, raw) in outputs {
                let head = sys::wlr_output_configuration_head_v1_create(config, raw.as_ptr());
                if head.is_null() {
                    continue;
                }
                // `head_v1_create` pre-fills mode/scale/transform/enabled but
                // not position; supply it from the layout box.
                let out = self.inner.out_of_layout.borrow().get(&id).copied();
                let is_in = || self.output_layout_box(id).map(|(x, y, _, _)| (x, y));
                if let Some((x, y)) = out.or_else(is_in) {
                    (*head).state.x = x;
                    (*head).state.y = y;
                }
            }
            sys::wlr_output_manager_v1_set_configuration(manager.as_ptr(), config);
        }
    }

    /// Create the `wp_viewporter` global. Clients crop/scale their buffers
    /// via a viewport; wlroots' scene applies it at render time, so no
    /// handler is needed. Errors if called twice.
    pub fn create_viewporter(&self, display: &Display) -> Result<()> {
        if self.inner.viewporter.borrow().is_some() {
            return Err(Error::Operation("Runtime::create_viewporter called twice"));
        }
        // SAFETY: `display` is live for the call; the returned viewporter is
        // owned by the display and destroyed with it, so this crate never
        // frees it.
        let raw = unsafe { sys::wlr_viewporter_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_viewporter_create"))?;
        *self.inner.viewporter.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `wp_single_pixel_buffer_manager_v1` global, letting a
    /// client create a cheap solid-colour buffer without a shm/dmabuf pool.
    /// The renderer consumes the buffer type automatically. Errors if called
    /// twice.
    pub fn create_single_pixel_buffer_manager(&self, display: &Display) -> Result<()> {
        if self.inner.single_pixel_buffer_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_single_pixel_buffer_manager called twice",
            ));
        }
        // SAFETY: as `create_viewporter`.
        let raw = unsafe { sys::wlr_single_pixel_buffer_manager_v1_create(display.as_ptr()) };
        let raw =
            NonNull::new(raw).ok_or(Error::Create("wlr_single_pixel_buffer_manager_v1_create"))?;
        *self.inner.single_pixel_buffer_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `wp_content_type_manager_v1` global, at protocol version 1
    /// (the only version this wlroots supports). Content-type is surface
    /// metadata wlroots attaches; no handler is required to make use of it.
    /// Errors if called twice.
    pub fn create_content_type_manager(&self, display: &Display) -> Result<()> {
        if self.inner.content_type_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_content_type_manager called twice",
            ));
        }
        // SAFETY: as `create_viewporter`.
        let raw = unsafe { sys::wlr_content_type_manager_v1_create(display.as_ptr(), 1) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_content_type_manager_v1_create"))?;
        *self.inner.content_type_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `zxdg_output_manager_v1` global — read-only per-output
    /// logical geometry that many panels and toolkits read. Distinct from
    /// this crate's `zwlr_output_manager_v1` wrapper
    /// ([`create_output_manager`](Runtime::create_output_manager)), which is
    /// the output-*management* (reconfiguration) protocol. Needs the scene's
    /// output layout, so call after
    /// [`init_graphics`](Runtime::init_graphics). Errors if called twice or
    /// before graphics init.
    pub fn create_xdg_output_manager(&self, display: &Display) -> Result<()> {
        if self.inner.xdg_output_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_xdg_output_manager called twice",
            ));
        }
        // Copied out and the borrow dropped before the wlroots call below,
        // matching every other graphics accessor here: nothing in this call
        // can re-enter this crate, but holding a `RefCell` borrow across an
        // FFI call this crate does not control is the one habit worth never
        // forming.
        let layout = self
            .inner
            .graphics
            .borrow()
            .as_ref()
            .map(|g| g.layout)
            .ok_or(Error::Operation(
                "Runtime::create_xdg_output_manager before init_graphics",
            ))?;
        // SAFETY: `display` is live for the call; `layout` is this runtime's
        // own, created by `init_graphics` and never freed by this crate (see
        // [`Graphics`]'s own doc). The returned manager is owned by the
        // display and destroyed with it, so this crate never frees it.
        let raw =
            unsafe { sys::wlr_xdg_output_manager_v1_create(display.as_ptr(), layout.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_xdg_output_manager_v1_create"))?;
        *self.inner.xdg_output_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Create the `wp_fractional_scale_manager_v1` global, at protocol
    /// version 1 (the only version this wlroots supports). wlroots' scene
    /// sends each surface its preferred fractional scale on output-enter, so
    /// a client can render a sharp buffer for a fractional output scale
    /// (e.g. 1.5). Errors if called twice.
    pub fn create_fractional_scale_manager(&self, display: &Display) -> Result<()> {
        if self.inner.fractional_scale_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_fractional_scale_manager called twice",
            ));
        }
        // SAFETY: as `create_viewporter`.
        let raw = unsafe { sys::wlr_fractional_scale_manager_v1_create(display.as_ptr(), 1) };
        let raw =
            NonNull::new(raw).ok_or(Error::Create("wlr_fractional_scale_manager_v1_create"))?;
        *self.inner.fractional_scale_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Notify a client of `surface`'s current preferred fractional scale.
    ///
    /// wlroots' scene already sends this automatically for every surface it
    /// draws (`wlr_scene_surface_create`'s own documented behaviour — see
    /// [`SceneSurface`]'s module doc), so a compositor built entirely on the
    /// scene never needs to call this. It exists as a fallback for a surface
    /// this crate did not put in the scene, or for a compositor that wants to
    /// force an out-of-band update — harmless if called redundantly, since
    /// `wlr_fractional_scale_v1_notify_scale` only (re)sends the event to
    /// whatever `wp_fractional_scale_v1` object the client already bound, if
    /// any.
    pub fn notify_fractional_scale(&self, surface: &SceneSurface<'_>, scale: f64) {
        // SAFETY: `surface` borrows a live `wlr_scene_surface` for the
        // duration of this call (its own lifetime guarantees that), and its
        // `surface` field is the `wlr_surface` it wraps, non-null for as long
        // as the scene surface itself is live. `wlr_fractional_scale_v1_notify_scale`
        // only looks up the client's already-bound `wp_fractional_scale_v1`
        // resource (if any) and sends an event on it; it takes no ownership
        // and stores nothing past the call.
        unsafe {
            sys::wlr_fractional_scale_v1_notify_scale((*surface.as_ptr()).surface, scale);
        }
    }

    /// Create the `wp_presentation` global, letting a client request
    /// presentation feedback (when its buffer was actually presented, and at
    /// what refresh), at protocol version 2 (the max this wlroots supports).
    ///
    /// Unlike `zwp_linux_dmabuf_v1` feedback, which needs an explicit
    /// `wlr_scene_set_linux_dmabuf_v1` wiring call, wp_presentation_time has
    /// none in this wlroots version — `wlr_scene_surface_create`'s own
    /// documented behaviour lists it as one of the protocols a compositor
    /// "just needs to enable": every scene surface reports feedback
    /// automatically once this global exists. See
    /// [`set_scene_presentation`](Runtime::set_scene_presentation)'s own doc
    /// for the consequence. Errors if called twice.
    pub fn create_presentation(&self, display: &Display, backend: &Backend<'_>) -> Result<()> {
        if self.inner.presentation.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_presentation called twice",
            ));
        }
        // SAFETY: `display` and `backend` are live for the call; the returned
        // presentation global is owned by the display and destroyed with it,
        // so this crate never frees it.
        let raw = unsafe { sys::wlr_presentation_create(display.as_ptr(), backend.as_ptr(), 2) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_presentation_create"))?;
        *self.inner.presentation.borrow_mut() = Some(raw);
        Ok(())
    }

    /// Confirm the scene is ready to report `wp_presentation` feedback.
    ///
    /// This wlroots version has **no** `wlr_scene_set_presentation` (or
    /// equivalent) wiring call to make — confirmed against both the
    /// installed `wlr_scene.h`/`wlr_presentation_time.h` headers and the
    /// generated bindings: `struct wlr_scene` carries no presentation field,
    /// and no such symbol exists to bind. wp_presentation_time is one of the
    /// protocols `wlr_scene_surface_create` documents as needing nothing
    /// beyond the global existing (see
    /// [`create_presentation`](Runtime::create_presentation)'s own doc), so
    /// there is no per-scene registration to perform. This method exists to
    /// enforce the ordering contract a consumer would otherwise have to track
    /// by hand — call after both
    /// [`init_graphics`](Runtime::init_graphics) and
    /// [`create_presentation`](Runtime::create_presentation) — and to give a
    /// stable name a future wlroots wiring requirement could grow real work
    /// under without an API break. Errors if either precondition is missing.
    pub fn set_scene_presentation(&self) -> Result<()> {
        if self.inner.presentation.borrow().is_none() {
            return Err(Error::Operation(
                "Runtime::set_scene_presentation before create_presentation",
            ));
        }
        if self.scene_ptr().is_none() {
            return Err(Error::Operation(
                "Runtime::set_scene_presentation before init_graphics",
            ));
        }
        Ok(())
    }

    /// The pointer constraint currently activated on the focused surface, or
    /// `None` when unconstrained. Read by the enforcement path (a follow-up
    /// task); cleared by `backend.rs`'s `on_pointer_constraint_destroy` when
    /// the active constraint is destroyed.
    pub(crate) fn active_constraint(&self) -> Option<NonNull<sys::wlr_pointer_constraint_v1>> {
        self.inner.active_constraint.get()
    }

    /// The implicit pointer grab in force, or `None` when no button is held.
    ///
    /// See [`PointerGrab`] for the model. Read by `backend.rs`'s motion and
    /// button paths, which are also its only writers.
    pub(crate) fn pointer_grab(&self) -> Option<PointerGrab> {
        self.inner.pointer_grab.get()
    }

    /// Install or clear the implicit pointer grab.
    pub(crate) fn set_pointer_grab(&self, grab: Option<PointerGrab>) {
        self.inner.pointer_grab.set(grab);
    }

    /// The cursor's current position in layout coordinates, or `(0.0, 0.0)`
    /// when no seat cursor exists (a consumer that never called
    /// [`create_seat`](Runtime::create_seat)). Read-only; the enforcement path
    /// and tests consult it to observe where the pointer is relative to any
    /// active constraint's region.
    ///
    /// A one-line delegate to [`pointer_position`](Runtime::pointer_position),
    /// the pre-existing accessor for the exact same value: keeping a single
    /// source of truth rather than two divergent bodies. The name is retained
    /// because tests and the `DbCommand` layer reference it.
    pub fn cursor_position(&self) -> (f64, f64) {
        self.pointer_position()
    }

    /// Whether the layout point `(x, y)` lies inside `region`, decided by
    /// wlroots' own predicate: [`wlr_region_confine`] returns `true` exactly
    /// when its *start* point is in the region (it `floor`s the start to
    /// integer pixels and asks `pixman_region32_contains_point`), so a
    /// zero-length confine from the point to itself is a containment test that
    /// uses the very same rounding the confine path uses. This is why the
    /// enforcement path can rely on it: the answer here matches what
    /// [`confine_motion`](Runtime::confine_motion) will decide for a motion
    /// starting at the same point. (The dedicated `pixman_region32_*`
    /// predicates are not exposed by `wlr-sys`'s `wlr_*`/`WLR_*` bindgen
    /// allowlist; `wlr_region_confine` is, and is the wlroots-consistent
    /// substitute.)
    ///
    /// # Safety
    ///
    /// `region` must point to a live `pixman_region32_t` (e.g. the `region`
    /// field of a live `wlr_pointer_constraint_v1`).
    pub(crate) unsafe fn region_contains_point(
        &self,
        region: *const sys::pixman_region32_t,
        x: f64,
        y: f64,
    ) -> bool {
        let mut ox = x;
        let mut oy = y;
        // SAFETY: `region` is live per the contract; the two out-params are
        // live stack locals. A start==end confine writes the start back into
        // the out-params on `true` and leaves them untouched on `false`; only
        // the bool is consulted.
        unsafe { sys::wlr_region_confine(region, x, y, x, y, &mut ox, &mut oy) }
    }

    /// Confine a motion from `(from_x, from_y)` to the intended `(to_x, to_y)`
    /// against `region`, returning the confined layout point when the *old*
    /// position `(from_x, from_y)` is inside the region, or `None` when it is
    /// not (the ray never entered the region). This is a thin, safe wrapper
    /// over [`wlr_region_confine`] that turns its `bool`/out-param contract
    /// into an `Option`: on `false` `wlr_region_confine` leaves the out-params
    /// untouched, so the caller must never read them — returning `None` makes
    /// that impossible to get wrong.
    ///
    /// # Safety
    ///
    /// `region` must point to a live `pixman_region32_t`.
    pub(crate) unsafe fn confine_motion(
        &self,
        region: *const sys::pixman_region32_t,
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
    ) -> Option<(f64, f64)> {
        // Initialised before the call so a spurious read can never see
        // uninitialised memory; on `false` they are simply discarded.
        let mut cx = to_x;
        let mut cy = to_y;
        // SAFETY: `region` is live per the contract; out-params are live locals.
        let ok = unsafe {
            sys::wlr_region_confine(region, from_x, from_y, to_x, to_y, &mut cx, &mut cy)
        };
        if ok { Some((cx, cy)) } else { None }
    }

    /// The seat's cursor, if it has the output layout that wlroots asserts
    /// before it moves the cursor or maps a device's coordinates through it.
    pub(crate) fn placed_cursor_ptr(&self) -> Option<NonNull<sys::wlr_cursor>> {
        self.cursor_ptr()
            .filter(|_| self.inner.cursor_has_layout.get())
    }

    /// Warp the cursor to the layout point `(x, y)`, clamping to the nearest
    /// in-layout point if it falls outside the output layout
    /// (`wlr_cursor_warp_closest`, which — unlike `wlr_cursor_warp` —
    /// always moves the cursor rather than no-op'ing on an out-of-bounds
    /// target). Passes a null device so no device mapping re-constrains the
    /// already-computed target. A no-op with no seat cursor, or one with no
    /// layout, and for coordinates that are not finite.
    ///
    /// For a compositor that moves its outputs: the cursor stays where it is
    /// in the layout, which is then on another output or none. Only the cursor
    /// moves. No motion is announced and the pointer focus stays as it is
    /// until the next one.
    pub fn warp_cursor(&self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let Some(cursor) = self.placed_cursor_ptr() else {
            return;
        };
        // SAFETY: `cursor` is this runtime's own live cursor from `create_seat`;
        // a null device is explicitly allowed and means "ignore device mapping".
        unsafe { sys::wlr_cursor_warp_closest(cursor.as_ptr(), std::ptr::null_mut(), x, y) };
    }

    /// Send a relative-motion event to any `zwp_relative_pointer_v1` clients on
    /// `seat`, converting the event's millisecond timestamp to the microseconds
    /// the protocol carries. A no-op when no relative-pointer manager was
    /// created. Emitted on *every* pointer motion — constrained or not — since a
    /// relative-pointer client (a game, say) wants the raw deltas regardless of
    /// where the absolute cursor is, or whether it moved at all under a lock.
    ///
    /// # Safety
    ///
    /// `seat` must be a live `wlr_seat`.
    pub(crate) unsafe fn send_relative_pointer_motion(
        &self,
        seat: *mut sys::wlr_seat,
        time_msec: u32,
        dx: f64,
        dy: f64,
        unaccel_dx: f64,
        unaccel_dy: f64,
    ) {
        let Some(mgr) = self.relative_pointer_manager() else {
            return;
        };
        // SAFETY: `mgr` is the display-owned manager from
        // `create_relative_pointer_manager`, live as long as this runtime;
        // `seat` is live per the contract.
        unsafe {
            sys::wlr_relative_pointer_manager_v1_send_relative_motion(
                mgr.as_ptr(),
                seat,
                (time_msec as u64) * 1000,
                dx,
                dy,
                unaccel_dx,
                unaccel_dy,
            );
        }
    }

    /// Restore the confine invariant for `constraint`: if the cursor has ended
    /// up *outside* the constraint's region, warp it to a point genuinely
    /// inside, returning that point (so the caller can re-enter the surface
    /// under it). Returns `None` when no warp was needed or possible (cursor
    /// already inside, or the region is empty).
    ///
    /// This exists because [`wlr_region_confine`]'s `bool` keys off the *old*
    /// cursor position: a cursor left outside the region makes every future
    /// confine return `false`, wedging the pointer forever — and a client can
    /// trigger exactly that by moving its region off the cursor via
    /// `set_region` while the constraint is live. Re-anchoring the moment that
    /// can happen keeps the motion-path `false` arm effectively unreachable.
    ///
    /// The region is a set of rectangles that need not fill its bounding box,
    /// so clamping into the extents can land in a hole (inside the extents,
    /// outside the region) for a client-crafted L-shaped/split region. The
    /// extents-clamp is therefore only a *candidate*: if it is still outside,
    /// this falls back to clamping into the region's first rectangle, which is
    /// inside by construction. Rectangular regions — the common case — resolve
    /// on the first candidate, since a single rect's extents *is* the rect.
    ///
    /// # Safety
    ///
    /// `constraint` must point to a live `wlr_pointer_constraint_v1`.
    pub(crate) unsafe fn reanchor_cursor_into_region(
        &self,
        constraint: NonNull<sys::wlr_pointer_constraint_v1>,
    ) -> Option<(f64, f64)> {
        // SAFETY: `constraint` is live per the contract; `region` is an inline
        // field of it, and `data`/`extents` are plain fields of the
        // `pixman_region32_t` there.
        unsafe {
            let region = &raw const (*constraint.as_ptr()).region;
            let (cx, cy) = self.pointer_position();
            if self.region_contains_point(region, cx, cy) {
                // Invariant already holds — nothing to do.
                return None;
            }

            let ext = (*constraint.as_ptr()).region.extents;
            // Empty-region guard: pixman keeps an empty region's extents as a
            // degenerate box, so there is nowhere valid to put the cursor.
            // Never feed a garbage coordinate to the warp.
            if ext.x2 <= ext.x1 || ext.y2 <= ext.y1 {
                return None;
            }

            // Candidate 1: clamp into the extents box. Pixman boxes are
            // half-open `[x1, x2)`, so the inclusive upper bound is `x2 - 1`
            // (a non-empty box has `x2 > x1`, so `x2 - 1 >= x1` and the clamp
            // range is valid).
            let cand_x = cx.clamp(ext.x1 as f64, (ext.x2 - 1) as f64);
            let cand_y = cy.clamp(ext.y1 as f64, (ext.y2 - 1) as f64);
            let (wx, wy) = if self.region_contains_point(region, cand_x, cand_y) {
                (cand_x, cand_y)
            } else {
                // The extents-clamp landed in a hole; fall back to the first
                // rectangle, which is inside the region by construction.
                let rect = first_region_rect(region, ext);
                (
                    cx.clamp(rect.x1 as f64, (rect.x2 - 1) as f64),
                    cy.clamp(rect.y1 as f64, (rect.y2 - 1) as f64),
                )
            };

            self.warp_cursor(wx, wy);
            Some((wx, wy))
        }
    }

    /// Create the `zwp_relative_pointer_manager_v1` global, letting clients
    /// receive unaccelerated relative pointer motion events, independent of
    /// absolute cursor position. Errors if called twice.
    pub fn create_relative_pointer_manager(&self, display: &Display) -> Result<()> {
        if self.inner.relative_pointer_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_relative_pointer_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_relative_pointer_manager_v1_create(display.as_ptr()) };
        let raw =
            NonNull::new(raw).ok_or(Error::Create("wlr_relative_pointer_manager_v1_create"))?;
        *self.inner.relative_pointer_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `zwp_relative_pointer_manager_v1` manager, once created via
    /// [`Runtime::create_relative_pointer_manager`] — used internally by
    /// [`send_relative_pointer_motion`](Runtime::send_relative_pointer_motion)
    /// to forward raw deltas to relative-pointer clients on every motion.
    pub(crate) fn relative_pointer_manager(
        &self,
    ) -> Option<NonNull<sys::wlr_relative_pointer_manager_v1>> {
        *self.inner.relative_pointer_manager.borrow()
    }

    /// Create the `zwp_pointer_gestures_v1` global, letting clients receive
    /// swipe/pinch/hold gesture events. This crate forwards the hardware
    /// pointers' gesture signals to it through the `GesturePhase` token;
    /// without this call that forward no-ops while the handler events
    /// (`SeatHandler::gesture_began/ended`) still fire. Errors if called
    /// twice.
    pub fn create_pointer_gestures_manager(&self, display: &Display) -> Result<()> {
        if self.inner.pointer_gestures_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_pointer_gestures_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_pointer_gestures_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_pointer_gestures_v1_create"))?;
        *self.inner.pointer_gestures_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `zwp_pointer_gestures_v1` manager, once created via
    /// [`Runtime::create_pointer_gestures_manager`] — used internally by the
    /// [`GesturePhase`] token to forward hardware gestures to gesture
    /// clients.
    pub(crate) fn pointer_gestures_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_pointer_gestures_v1>> {
        *self.inner.pointer_gestures_manager.borrow()
    }

    /// Create the `ext_idle_notifier_v1` global. Clients (e.g. swayidle) bind
    /// `ext_idle_notification_v1` to be told when the seat has been idle for a
    /// timeout; this crate feeds it input activity from the seat handlers, and
    /// wlroots drives the client-facing timers. Errors if called twice.
    ///
    /// While the session is locked, clients are told that somebody is there once in
    /// 5 seconds at most, since 0.20.43. Any client may ask for a timeout of a few
    /// milliseconds, and would see each key of the password otherwise: how many there
    /// are, and their rhythm. The first input after the lock is told at once, and so
    /// is the first after an output was turned off, so a dark screen wakes. The time
    /// until someone is idle can begin up to 5 seconds early meanwhile, so a timeout
    /// for the lock screen should be longer than that. If something dims the screen
    /// with the output on, and does so sooner, the first input may not end that.
    ///
    /// Your own handlers, such as [`SeatHandler::key`](crate::SeatHandler::key), are
    /// called for all input as ever.
    pub fn create_idle_notifier(&self, display: &Display) -> Result<()> {
        if self.inner.idle_notifier.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_idle_notifier called twice",
            ));
        }
        // SAFETY: display live for the call; notifier is display-owned and freed
        // with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_idle_notifier_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_idle_notifier_v1_create"))?;
        *self.inner.idle_notifier.borrow_mut() = Some(raw);
        Ok(())
    }

    pub(crate) fn idle_notifier(&self) -> Option<NonNull<sys::wlr_idle_notifier_v1>> {
        *self.inner.idle_notifier.borrow()
    }

    /// Feed the idle notifier a user-activity event on the current seat, if
    /// both exist. Called from every seat-input dispatch in `backend.rs` (and
    /// the touch injectors in `runtime.rs`/test harness) so wlroots' idle
    /// timers reset on real activity. A no-op with no idle notifier or no
    /// seat — a consumer that never calls
    /// [`create_idle_notifier`](Runtime::create_idle_notifier) pays nothing
    /// for it.
    ///
    /// While the session is locked, it ends any popup or drag grab as well: a
    /// client can start one at any time, and the input is the lock screen's. And
    /// it tells of no more than one input in [`LOCKED_ACTIVITY`].
    pub(crate) fn notify_seat_activity(&self) {
        if self.is_session_locked() {
            self.end_explicit_grabs();
        }
        let (Some(notifier), Some(seat)) = (self.idle_notifier(), self.seat_ptr()) else {
            return;
        };
        if self.is_session_locked() {
            let told = &self.inner.locked_activity_told;
            if told.get().is_some_and(|at| at.elapsed() < LOCKED_ACTIVITY) {
                return;
            }
            told.set(Some(std::time::Instant::now()));
        }
        // SAFETY: `notifier` is display-owned and lives as long as this
        // runtime; `seat` was created by `create_seat` and lives as long as
        // this runtime.
        unsafe { sys::wlr_idle_notifier_v1_notify_activity(notifier.as_ptr(), seat.as_ptr()) };
    }

    /// Create the `zwp_idle_inhibit_manager_v1` global. With it a client, e.g. a
    /// video player, keeps those that
    /// [`create_idle_notifier`](Runtime::create_idle_notifier) is for from taking
    /// the session for idle. Errors if called twice.
    ///
    /// Each inhibitor counts for as long as it is there, whether its surface can be
    /// seen or not. But while the session is locked only those of the lock screen
    /// count, since 0.20.43: nothing else can be seen then, for which the protocol
    /// has an inhibitor do nothing. The others count again after the unlock. As
    /// either changes whether the session can be idle, the time until it is begins
    /// anew.
    pub fn create_idle_inhibit_manager(&self, display: &Display) -> Result<()> {
        if self.inner.idle_inhibit_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_idle_inhibit_manager called twice",
            ));
        }
        // SAFETY: display live for the call; the manager is display-owned and
        // freed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_idle_inhibit_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_idle_inhibit_v1_create"))?;
        *self.inner.idle_inhibit_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    pub(crate) fn idle_inhibit_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_idle_inhibit_manager_v1>> {
        *self.inner.idle_inhibit_manager.borrow()
    }

    /// Whether `surface` is one of the active lock's, or on one.
    ///
    /// # Safety
    ///
    /// `surface` must be live.
    unsafe fn is_of_lock_screen(&self, surface: NonNull<sys::wlr_surface>) -> bool {
        // SAFETY: the caller's.
        let root = unsafe { sys::wlr_surface_get_root_surface(surface.as_ptr()) };
        let surfaces = self.inner.lock_surfaces.borrow();
        surfaces.iter().any(|entry| entry.surface.as_ptr() == root)
    }

    /// Tell the idle notifier whether an idle inhibitor counts. Called when there is
    /// another one or one less, and when others count. wlroots begins the time until
    /// someone is idle anew if that changes something, and only then.
    pub(crate) fn refresh_idle_inhibited(&self) {
        if let Some(notifier) = self.idle_notifier() {
            let inhibitors = self.inner.idle_inhibitors.borrow();
            let inhibited = inhibitors.iter().any(|(surface, _)| {
                // SAFETY: the surface is live. This only reads it and its role.
                !self.is_session_locked() || unsafe { self.is_of_lock_screen(*surface) }
            });
            drop(inhibitors);
            // SAFETY: `notifier` is display-owned and lives as long as this
            // runtime.
            unsafe { sys::wlr_idle_notifier_v1_set_inhibited(notifier.as_ptr(), inhibited) };
        }
    }

    /// Create the `zwp_keyboard_shortcuts_inhibit_manager_v1` global.
    /// A client can bind it to inhibit the compositor's own shortcuts
    /// while a surface has focus. Errors if called twice.
    pub fn create_shortcuts_inhibit_manager(&self, display: &Display) -> Result<()> {
        if self.inner.shortcuts_inhibit_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_shortcuts_inhibit_manager called twice",
            ));
        }
        // SAFETY: display live for the call; the manager is display-owned and
        // freed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_keyboard_shortcuts_inhibit_v1_create(display.as_ptr()) };
        let raw =
            NonNull::new(raw).ok_or(Error::Create("wlr_keyboard_shortcuts_inhibit_v1_create"))?;
        *self.inner.shortcuts_inhibit_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    pub(crate) fn shortcuts_inhibit_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_keyboard_shortcuts_inhibit_manager_v1>> {
        *self.inner.shortcuts_inhibit_manager.borrow()
    }

    pub(crate) fn record_shortcuts_inhibitor(
        &self,
        id: ShortcutsInhibitorId,
        raw: NonNull<sys::wlr_keyboard_shortcuts_inhibitor_v1>,
        active: bool,
    ) {
        self.inner
            .shortcuts_inhibitors
            .borrow_mut()
            .insert(id.0, ShortcutsInhibitorEntry { raw, active });
    }

    pub(crate) fn forget_shortcuts_inhibitor(&self, id: ShortcutsInhibitorId) {
        self.inner.shortcuts_inhibitors.borrow_mut().remove(&id.0);
    }

    /// Drive a tracked inhibitor's wire state: call wlroots'
    /// `wlr_keyboard_shortcuts_inhibitor_v1_{activate,deactivate}` and record
    /// the outcome, so [`Runtime::shortcuts_inhibited`] stays truthful.
    /// Returns `false` — changing nothing — for an unknown or destroyed id,
    /// the same miss contract every by-id accessor in this crate keeps
    /// (FIX-3).
    ///
    /// This announces nothing itself: the caller just set the state, so it
    /// already knows it — the `ShortcutsInhibitorToggled` event announces
    /// *lifecycle* (creation with its birth state, destroy with `false`), not
    /// transitions the compositor drove. A compositor that gates bindings off
    /// the event arm alone should therefore activate through creation focus
    /// (which the backend does) or store what it set here itself.
    pub fn set_shortcuts_inhibitor_active(&self, id: ShortcutsInhibitorId, active: bool) -> bool {
        let raw = {
            let mut inhibitors = self.inner.shortcuts_inhibitors.borrow_mut();
            let Some(entry) = inhibitors.get_mut(&id.0) else {
                return false;
            };
            entry.active = active;
            entry.raw
        };
        // SAFETY: `raw` was live per the table invariant a moment ago, and
        // the entry still stands — nothing between the lookup and this call
        // could have destroyed the inhibitor (destruction runs on this same
        // thread, through the run's destroy listener, which evicts first).
        // No borrow is held across the FFI call: the map borrow ended above.
        unsafe {
            if active {
                sys::wlr_keyboard_shortcuts_inhibitor_v1_activate(raw.as_ptr());
            } else {
                sys::wlr_keyboard_shortcuts_inhibitor_v1_deactivate(raw.as_ptr());
            }
        }
        true
    }

    /// Whether any shortcuts inhibitor is currently active. Used by the
    /// compositor to decide whether to skip its own key bindings.
    pub fn shortcuts_inhibited(&self) -> bool {
        self.inner
            .shortcuts_inhibitors
            .borrow()
            .values()
            .any(|e| e.active)
    }

    /// Create the `zwp_tablet_manager_v2` global, bridging tablet tools and
    /// pads to the compositor. Errors if called twice.
    pub fn create_tablet_manager(&self, display: &Display) -> Result<()> {
        if self.inner.tablet_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_tablet_manager called twice",
            ));
        }
        // SAFETY: display live for the call; the manager is display-owned and
        // freed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_tablet_v2_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_tablet_v2_create"))?;
        *self.inner.tablet_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    pub(crate) fn tablet_manager_ptr(&self) -> Option<NonNull<sys::wlr_tablet_manager_v2>> {
        *self.inner.tablet_manager.borrow()
    }

    pub(crate) fn record_tablet_tool(
        &self,
        tool: NonNull<sys::wlr_tablet_tool>,
        tablet: NonNull<sys::wlr_tablet>,
        v2_created: bool,
    ) {
        self.inner.tablet_tools.borrow_mut().insert(
            tool.as_ptr() as usize,
            TabletToolEntry { tablet, v2_created },
        );
    }

    /// The [`TabletToolId`] for a hardware tool this runtime tracks, or
    /// `None` for null, for a tool announced by no tracked tablet, and for
    /// one whose device has since been destroyed (which sweeps it via
    /// `forget_tablet_tools_for_tablet`). The same miss shape
    /// every by-id accessor in this crate keeps (FIX-3).
    ///
    /// # Safety
    ///
    /// `tool` must be null or point at a live `wlr_tablet_tool` — the
    /// address is compared, never dereferenced, but a dangling address
    /// could compare equal to a recycled one.
    pub unsafe fn try_tablet_tool(&self, tool: *mut sys::wlr_tablet_tool) -> Option<TabletToolId> {
        let key = NonNull::new(tool)?.as_ptr() as usize;
        self.inner
            .tablet_tools
            .borrow()
            .contains_key(&key)
            .then_some(TabletToolId(key))
    }

    /// Forget one hardware tool, called synchronously from its own destroy
    /// emission before wlroots frees it.
    pub(crate) fn forget_tablet_tool(&self, tool: NonNull<sys::wlr_tablet_tool>) {
        self.inner
            .tablet_tools
            .borrow_mut()
            .remove(&(tool.as_ptr() as usize));
    }

    /// Forget every tool a tablet device announced, returning their
    /// addresses so the caller can drop their run-scoped destroy listeners
    /// too. Called synchronously from that device's own destroy handler
    /// before wlroots frees anything — the backstop for tools that never
    /// got their own destroy emission.
    pub(crate) fn take_tablet_tools_for_tablet(
        &self,
        tablet: NonNull<sys::wlr_tablet>,
    ) -> Vec<NonNull<sys::wlr_tablet_tool>> {
        let mut tools = Vec::new();
        self.inner.tablet_tools.borrow_mut().retain(|key, entry| {
            if entry.tablet == tablet {
                // SAFETY: keys are addresses recorded from live `NonNull`s,
                // compared and re-wrapped here but never dereferenced, and
                // this `retain` removes the entry in the same breath.
                tools.push(unsafe { NonNull::new_unchecked(*key as *mut sys::wlr_tablet_tool) });
                false
            } else {
                true
            }
        });
        tools
    }

    /// Debug accessor: number of tracked tablet tools.
    #[doc(hidden)]
    pub fn rt_debug_tablet_tool_count(&self) -> usize {
        self.inner.tablet_tools.borrow().len()
    }
    /// Record a hardware tablet pad the backend announced, alongside whether
    /// its client-facing v2 pad was created. The pad *is* its device, so
    /// the address alone keys the set; only the address is stored, never
    /// dereferenced, and the device-destroy handler evicts it before wlroots
    /// frees the device.
    pub(crate) fn record_tablet_pad(&self, pad: NonNull<sys::wlr_tablet_pad>, v2_created: bool) {
        self.inner
            .tablet_pads
            .borrow_mut()
            .insert(pad.as_ptr() as usize, TabletPadEntry { v2_created });
    }

    /// Track a hardware tablet pad, creating its client-facing
    /// `wlr_tablet_v2_tablet_pad` when the tablet manager and a seat both
    /// exist. The pad is always recorded, even when no v2 object could be
    /// created (no manager, no seat, or wlroots refused): notification must
    /// never depend on the protocol side, and the v2 object is
    /// wlroots-owned (freed with the device) so nothing here retains it. A
    /// later call re-attempts a skipped creation once the manager and seat
    /// exist — the `v2_created` flag is what remembers it was skipped.
    pub(crate) fn ensure_tablet_pad(
        &self,
        device: NonNull<sys::wlr_input_device>,
        pad: NonNull<sys::wlr_tablet_pad>,
    ) {
        if self
            .inner
            .tablet_pads
            .borrow()
            .get(&(pad.as_ptr() as usize))
            .is_some_and(|entry| entry.v2_created)
        {
            return;
        }
        let mut v2_created = false;
        if let (Some(manager), Some(seat)) = (self.tablet_manager_ptr(), self.seat_ptr()) {
            // SAFETY: manager and seat are live (display-owned and
            // runtime-owned respectively) and `device` is the live pad
            // device just announced. The created v2 pad is wlroots-owned —
            // freed with the device — so this crate never frees it, and a
            // null return (refusal) is fine: the hardware pad is still
            // recorded below, and a later `ensure` retries. No borrow is
            // held across the call.
            let created = unsafe {
                sys::wlr_tablet_pad_create(manager.as_ptr(), seat.as_ptr(), device.as_ptr())
            };
            v2_created = !created.is_null();
        }
        if let Some(entry) = self
            .inner
            .tablet_pads
            .borrow_mut()
            .get_mut(&(pad.as_ptr() as usize))
        {
            entry.v2_created |= v2_created;
        } else {
            self.record_tablet_pad(pad, v2_created);
        }
    }

    /// The [`TabletPadId`] for a hardware pad this runtime tracks, or `None`
    /// for null, for an unannounced pad, and for one whose device has since
    /// been destroyed (which evicts it via `forget_tablet_pad`).
    ///
    /// # Safety
    ///
    /// As for [`Runtime::try_tablet_tool`].
    pub unsafe fn try_tablet_pad(&self, pad: *mut sys::wlr_tablet_pad) -> Option<TabletPadId> {
        let key = NonNull::new(pad)?.as_ptr() as usize;
        self.inner
            .tablet_pads
            .borrow()
            .contains_key(&key)
            .then_some(TabletPadId(key))
    }

    /// Forget a tablet pad, called synchronously from its device's own
    /// destroy handler before wlroots frees the device.
    pub(crate) fn forget_tablet_pad(&self, pad: NonNull<sys::wlr_tablet_pad>) {
        self.inner
            .tablet_pads
            .borrow_mut()
            .remove(&(pad.as_ptr() as usize));
    }

    /// Track a hardware tablet tool, creating its client-facing
    /// `wlr_tablet_v2_tablet_tool` when the tablet manager and a seat both
    /// exist, and return its [`TabletToolId`]. Already-tracked tools return
    /// their existing id — creation is idempotent, so every tool-signal
    /// handler can call this unconditionally. A tracked tool whose v2
    /// object was skipped (no manager, no seat, or wlroots refused) gets
    /// its creation re-attempted here once both exist — the `v2_created`
    /// flag is what remembers it was skipped — while the returned id never
    /// changes.
    ///
    /// The hardware tool is always recorded, even when no v2 object could be
    /// created (no manager, no seat, or wlroots refused): notification must
    /// never depend on the protocol side, and the v2 object is wlroots-owned
    /// (freed with the hardware tool) so nothing here retains it.
    ///
    /// A hardware tool shared by two tablets records under the first tablet
    /// that announced it; the second `ensure` early-returns the same id
    /// without creating a second v2 object. One object is the correct shape
    /// — wlroots addresses a v2 tool to one seat — and the duplicate
    /// announce is still notified through the shared id.
    pub(crate) fn ensure_tablet_tool(
        &self,
        tool: NonNull<sys::wlr_tablet_tool>,
        tablet: NonNull<sys::wlr_tablet>,
    ) -> TabletToolId {
        let key = tool.as_ptr() as usize;
        if self
            .inner
            .tablet_tools
            .borrow()
            .get(&key)
            .is_some_and(|entry| entry.v2_created)
        {
            // SAFETY: `tool` is live per the caller's signal emission (the
            // address is compared, never dereferenced), so the `try_`
            // contract holds.
            return unsafe { self.try_tablet_tool(tool.as_ptr()) }
                .expect("tracked tool with a v2 object resolves");
        }
        let mut v2_created = false;
        if let (Some(manager), Some(seat)) = (self.tablet_manager_ptr(), self.seat_ptr()) {
            // SAFETY: manager and seat are live (display-owned and
            // runtime-owned respectively) and `tool` is the live hardware
            // tool just announced. The created v2 tool is wlroots-owned —
            // freed with the hardware tool — so this crate never frees it,
            // and a null return (refusal) is fine: the hardware tool is
            // still recorded below, and a later `ensure` retries.
            // No borrow is held across the call: the lookups above copied
            // their pointers out and released their borrows.
            let created = unsafe {
                sys::wlr_tablet_tool_create(manager.as_ptr(), seat.as_ptr(), tool.as_ptr())
            };
            v2_created = !created.is_null();
        }
        if let Some(entry) = self.inner.tablet_tools.borrow_mut().get_mut(&key) {
            entry.v2_created |= v2_created;
        } else {
            self.record_tablet_tool(tool, tablet, v2_created);
        }
        TabletToolId(key)
    }

    /// Debug accessor: number of tracked tablet pads.
    #[doc(hidden)]
    pub fn rt_debug_tablet_pad_count(&self) -> usize {
        self.inner.tablet_pads.borrow().len()
    }

    /// Create the `ext_session_lock_manager_v1` global. A locker (a lock
    /// screen) binds it to lock the session; wlroots then drives the
    /// `ext-session-lock-v1` protocol and this crate's
    /// `backend.rs` handlers (`on_new_session_lock` and friends) enforce the
    /// state machine — the screen locks, input is refused to normal clients
    /// while locked, and a locker that dies without unlocking leaves the
    /// session locked. Errors if called twice.
    ///
    /// **Call this before the [`Backend::run_all`](crate::Backend::run_all) that
    /// is to serve it.** A run does not hear of a manager that is created while
    /// it goes on: a client can bind it, but its lock waits for the next run, and
    /// the session is not locked until then.
    ///
    /// While the session is locked, nothing of the scene is painted but
    /// [`Band::Lock`], on any output, whenever that was plugged in or enabled:
    /// it is black where no lock surface is.
    ///
    /// The locker is told that the session is locked once every enabled output
    /// has presented a frame of that, as the protocol demands: it may suspend
    /// the system then, and nothing else must be on a screen or come back with
    /// it. That is at once if no output is enabled. It does not wait for the
    /// lock surfaces, for which the protocol gives no other reason than not to
    /// show a blank frame, and that has been shown by then.
    ///
    /// Only a frame painted by [`commit_output`](Runtime::commit_output) or
    /// [`commit_scene_output`](Runtime::commit_scene_output) after the lock
    /// counts, once the backend reports it as presented, as each of wlroots'
    /// does. [`OutputHandler::frame`](crate::OutputHandler::frame) is called
    /// again, about ten times a second, until there is one. A run does not call
    /// it for an output that an earlier one announced: paint that by its
    /// [`SceneOutputId`], which lasts. So **a locker waits
    /// for as long as an enabled output is not painted by one of the two**, as
    /// this crate cannot tell what is on it: because the compositor renders it
    /// itself or not at all, or because every commit fails. The session is locked
    /// meanwhile, as [`is_session_locked`](Runtime::is_session_locked) says.
    /// While another virtual terminal is shown there is no such wait: wlroots'
    /// DRM backend destroys its outputs as the user switches to it, so the
    /// locker is told at once, and makes new ones on the way back, which are
    /// black until the locker shows on them.
    ///
    /// Each lock surface is kept at the place of its output in the layout, and
    /// is asked for the logical size of that again whenever it changes. The
    /// first one has the keyboard, until the user presses on another one or it
    /// goes with its output. Where outputs overlap the newest one is on top, and
    /// has it instead.
    ///
    /// A lock lasts for as long as its locker, not for a run: until it is gone
    /// no other is let in, and an unlock counts whenever it comes. A lock that
    /// a client asks for between two runs waits for the next
    /// [`Backend::run_all`](crate::Backend::run_all), which takes it as it
    /// begins, if the client is still there and the handler lets it. A run whose handler was last told otherwise calls
    /// [`session_lock_changed`](crate::SeatHandler::session_lock_changed) then.
    ///
    /// **Any client may lock the session, and so unlock it once the first locker
    /// is dead**, unless the handler says who may: see
    /// [`session_lock_requested`](crate::SeatHandler::session_lock_requested).
    pub fn create_session_lock_manager(&self, display: &Display) -> Result<()> {
        if self.inner.session_lock_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_session_lock_manager called twice",
            ));
        }
        // SAFETY: display live for the call; the manager is display-owned and
        // freed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_session_lock_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_session_lock_manager_v1_create"))?;
        *self.inner.session_lock_manager.borrow_mut() = Some(raw);
        // SAFETY: just created, so live.
        unsafe { crate::backend::watch_session_lock_manager(self, raw) };
        Ok(())
    }

    pub(crate) fn session_lock_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_session_lock_manager_v1>> {
        *self.inner.session_lock_manager.borrow()
    }

    /// Start Xwayland, so X11 clients can run on this compositor.
    ///
    /// Creates a `wlr_xwayland` over this runtime's own `wlr_compositor` (from
    /// [`init_graphics`](Runtime::init_graphics), which must have been called —
    /// this errors otherwise), advertising a `DISPLAY` that X11 clients connect
    /// to. With `lazy = true` the `Xwayland` process is spawned only when the
    /// first client connects, so a session with no X11 clients pays nothing.
    ///
    /// The manager is display/runtime-owned — no `Drop`, torn down with the
    /// display, matching the session-lock and idle managers — so this never
    /// frees it. Errors if called twice, or if graphics is not yet initialised,
    /// or if `wlr_xwayland_create` fails (the `Xwayland` binary is absent, most
    /// commonly — the caller is expected to treat that as non-fatal and run
    /// Wayland-only).
    ///
    /// Nothing happens on the wire until a [`Backend::run_all`](crate::Backend::run_all)
    /// drives the same `display`: that is what links the `ready`/`new_surface`
    /// listeners, exactly as for the other manager globals. On `ready` the crate
    /// points Xwayland at this runtime's seat itself (so the clipboard/DND
    /// bridge comes up), then calls
    /// [`ToplevelHandler::xwayland_ready`](crate::ToplevelHandler::xwayland_ready).
    #[cfg(wlr_has_xwayland)]
    pub fn create_xwayland(&self, display: &Display, lazy: bool) -> Result<()> {
        if self.inner.xwayland.borrow().is_some() {
            return Err(Error::Operation("Runtime::create_xwayland called twice"));
        }
        let compositor = self.inner.compositor.borrow().ok_or(Error::Operation(
            "Runtime::create_xwayland requires init_graphics first",
        ))?;
        // SAFETY: `display` is live for the call; `compositor` is this runtime's
        // own `wlr_compositor`, created by `init_graphics` over the same
        // display and never freed by this crate. The returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_xwayland_create(display.as_ptr(), compositor.as_ptr(), lazy) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_xwayland_create"))?;
        // SAFETY: it was made just now, and no event has been handled yet.
        unsafe { crate::xwm_wake::watch(raw) };
        *self.inner.xwayland.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `wlr_xwayland` manager, once created — read by `backend.rs` to link
    /// the `ready`/`new_surface` listeners.
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn xwayland_ptr(&self) -> Option<NonNull<sys::wlr_xwayland>> {
        *self.inner.xwayland.borrow()
    }

    /// The `DISPLAY` name (`:N`) Xwayland advertises, or `None` before it is up
    /// (or if no Xwayland was created). This is the value a compositor exports
    /// as `DISPLAY` so X11 children connect here; valid only after
    /// [`ToplevelHandler::xwayland_ready`](crate::ToplevelHandler::xwayland_ready)
    /// has fired, since lazy start leaves it unset until then.
    #[cfg(wlr_has_xwayland)]
    pub fn xwayland_display_name(&self) -> Option<String> {
        let xwayland = self.xwayland_ptr()?;
        // SAFETY: `xwayland` is this runtime's own live manager; `display_name`
        // is a wlroots-owned C string (or null before the server is up), read
        // and copied out, never freed here.
        unsafe {
            let name = (*xwayland.as_ptr()).display_name;
            if name.is_null() {
                return None;
            }
            Some(
                std::ffi::CStr::from_ptr(name)
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    /// Point Xwayland at this runtime's seat, so wlroots' `xwm` bridges the X11
    /// CLIPBOARD/PRIMARY selections and XDND to the Wayland seat. Called by the
    /// crate itself on `ready`; also public so a compositor can re-assert it
    /// after recreating the seat. A no-op if there is no Xwayland or no seat.
    #[cfg(wlr_has_xwayland)]
    pub fn set_xwayland_seat(&self) {
        let (Some(xwayland), Some(seat)) = (self.xwayland_ptr(), self.seat_ptr()) else {
            return;
        };
        // SAFETY: both are this runtime's own live objects, owned by the
        // display for as long as this runtime lives.
        unsafe { sys::wlr_xwayland_set_seat(xwayland.as_ptr(), seat.as_ptr()) };
    }

    /// Record a freshly-announced Xwayland surface. Called by
    /// `on_new_xwayland_surface`; the scene tree is filled in later, on
    /// `associate`.
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn record_xwayland_surface(
        &self,
        id: XwaylandSurfaceId,
        raw: NonNull<sys::wlr_xwayland_surface>,
    ) {
        self.inner.xwayland_surfaces.borrow_mut().insert(
            id,
            XwaylandSurfaceEntry {
                raw,
                tree: std::cell::Cell::new(None),
            },
        );
    }

    /// Store (or clear, with `None`) an Xwayland surface's scene tree — set on
    /// `associate`, cleared on `unassociate`. A miss (unknown id) is a no-op.
    /// The tree is never destroyed by this crate; see [`XwaylandSurfaceEntry`].
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn set_xwayland_surface_tree(
        &self,
        id: XwaylandSurfaceId,
        tree: Option<NonNull<sys::wlr_scene_tree>>,
    ) {
        if let Some(entry) = self.inner.xwayland_surfaces.borrow().get(&id) {
            entry.tree.set(tree);
        }
    }

    /// Forget `id`. Called from `on_xwayland_surface_destroy` before the
    /// surface is freed. Dropping the entry drops the stored (wlroots-owned)
    /// tree pointer without destroying it.
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn forget_xwayland_surface(&self, id: XwaylandSurfaceId) {
        self.inner.xwayland_surfaces.borrow_mut().remove(&id);
    }

    /// The raw `wlr_xwayland_surface` `id` names, with the table borrow
    /// released before returning — the caller re-enters wlroots, which can
    /// take this same `RefCell`. `None` if this runtime knows no such surface.
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn xwayland_surface_ptr(
        &self,
        id: XwaylandSurfaceId,
    ) -> Option<NonNull<sys::wlr_xwayland_surface>> {
        self.inner
            .xwayland_surfaces
            .borrow()
            .get(&id)
            .map(|e| e.raw)
    }

    /// Position and size the X11 window `id` names — the SSD content rect for a
    /// managed window, or the raw geometry for an override-redirect one. A miss
    /// (unknown id) is a no-op. Values are clamped into the `i16`/`u16` ranges
    /// the X11 wire carries.
    #[cfg(wlr_has_xwayland)]
    pub fn configure_xwayland_surface(&self, id: XwaylandSurfaceId, geometry: Box2D) {
        let Some(raw) = self.xwayland_surface_ptr(id) else {
            return;
        };
        let x = geometry.x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let y = geometry.y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let w = geometry.width.clamp(0, u16::MAX as i32) as u16;
        let h = geometry.height.clamp(0, u16::MAX as i32) as u16;
        // SAFETY: `raw` is a live surface — the entry is removed by
        // `on_xwayland_surface_destroy` before wlroots frees it, so a present
        // entry names a live one — and this only sends an X11 ConfigureNotify.
        unsafe { sys::wlr_xwayland_surface_configure(raw.as_ptr(), x, y, w, h) };
    }

    /// Send X11 focus-in/out to the window `id` names, so the client sees it as
    /// (de)activated. Paired with the seat's keyboard-enter path, which routes
    /// the actual keystrokes. A miss (unknown id) is a no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn activate_xwayland_surface(&self, id: XwaylandSurfaceId, activated: bool) {
        let Some(raw) = self.xwayland_surface_ptr(id) else {
            return;
        };
        // SAFETY: `raw` is a live surface (see `configure_xwayland_surface`).
        unsafe { sys::wlr_xwayland_surface_activate(raw.as_ptr(), activated) };
    }

    /// Ask the X11 window `id` names to close (`WM_DELETE_WINDOW`, or a kill if
    /// it does not support the protocol) — backing the compositor's
    /// close-window action. A miss (unknown id) is a no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn close_xwayland_surface(&self, id: XwaylandSurfaceId) {
        let Some(raw) = self.xwayland_surface_ptr(id) else {
            return;
        };
        // SAFETY: `raw` is a live surface (see `configure_xwayland_surface`).
        unsafe { sys::wlr_xwayland_surface_close(raw.as_ptr()) };
    }

    /// Reflect maximized state back to the X11 window `id` names, updating its
    /// `_NET_WM_STATE` so the client agrees with the compositor's model. wlroots
    /// carries horizontal and vertical maximization separately; the WM maximizes
    /// on both axes together, so this sets both. A miss (unknown id) is a no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn set_xwayland_surface_maximized(&self, id: XwaylandSurfaceId, maximized: bool) {
        let Some(raw) = self.xwayland_surface_ptr(id) else {
            return;
        };
        // SAFETY: `raw` is a live surface (see `configure_xwayland_surface`);
        // this only updates `_NET_WM_STATE` on the X11 window.
        unsafe { sys::wlr_xwayland_surface_set_maximized(raw.as_ptr(), maximized, maximized) };
    }

    /// Reflect fullscreen state back to the X11 window `id` names, updating its
    /// `_NET_WM_STATE_FULLSCREEN`. A miss (unknown id) is a no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn set_xwayland_surface_fullscreen(&self, id: XwaylandSurfaceId, fullscreen: bool) {
        let Some(raw) = self.xwayland_surface_ptr(id) else {
            return;
        };
        // SAFETY: `raw` is a live surface (see `configure_xwayland_surface`).
        unsafe { sys::wlr_xwayland_surface_set_fullscreen(raw.as_ptr(), fullscreen) };
    }

    /// Reflect minimized (iconified) state back to the X11 window `id` names,
    /// updating its `WM_STATE`/`_NET_WM_STATE_HIDDEN`. A miss (unknown id) is a
    /// no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn set_xwayland_surface_minimized(&self, id: XwaylandSurfaceId, minimized: bool) {
        let Some(raw) = self.xwayland_surface_ptr(id) else {
            return;
        };
        // SAFETY: `raw` is a live surface (see `configure_xwayland_surface`).
        unsafe { sys::wlr_xwayland_surface_set_minimized(raw.as_ptr(), minimized) };
    }

    /// Restack the X11 window `id` names for Z-order parity with the WM's stack.
    ///
    /// With `sibling` set, the window is stacked directly above (`above`) or
    /// below the named sibling; with `sibling` `None` it moves to the top or the
    /// bottom of the whole stack. This is the X11 counterpart of raising a
    /// managed window in the scene graph. A miss (unknown id) is a no-op; an
    /// unknown `sibling` id is treated as `None` (stack to the top/bottom),
    /// never as a dangling pointer.
    ///
    /// Also a no-op when the window, or a known `sibling`, is not in wlroots'
    /// stack: an override-redirect window, which the window manager does not
    /// stack, or one the X server has not mapped, which wlroots puts at the
    /// bottom of the stack when it is. wlroots asserts the first for the
    /// window. A window the X server mapped as override-redirect, and which
    /// became managed before its Wayland surface was mapped, is outside the
    /// stack as well, and stays there until the X server maps it again. The
    /// rest it takes, and then drops the window from the
    /// `_NET_CLIENT_LIST_STACKING` it publishes, or names a window that does
    /// not exist to the X server. A window can become override-redirect while
    /// it is live, so check
    /// [`override_redirect`](crate::XwaylandSurface::override_redirect) when
    /// it matters whether the call took effect.
    #[cfg(wlr_has_xwayland)]
    pub fn restack_xwayland_surface(
        &self,
        id: XwaylandSurfaceId,
        sibling: Option<XwaylandSurfaceId>,
        above: bool,
    ) {
        let Some(raw) = self.xwayland_surface_ptr(id) else {
            return;
        };
        // SAFETY: `raw` is a live surface (see `configure_xwayland_surface`).
        if !unsafe { Self::xwayland_surface_is_stacked(raw) } {
            return;
        }
        // A sibling we no longer know is resolved to null rather than a stale
        // pointer, so restack degrades to a plain top/bottom move.
        let sibling = sibling.and_then(|s| self.xwayland_surface_ptr(s));
        // SAFETY: as for `raw`.
        if sibling.is_some_and(|s| !unsafe { Self::xwayland_surface_is_stacked(s) }) {
            return;
        }
        let sibling_ptr = sibling.map_or(std::ptr::null_mut(), |s| s.as_ptr());
        let mode = if above {
            sys::xcb_stack_mode_t::XCB_STACK_MODE_ABOVE
        } else {
            sys::xcb_stack_mode_t::XCB_STACK_MODE_BELOW
        };
        // SAFETY: `raw` is a live surface (see `configure_xwayland_surface`)
        // and stacked, so managed, which wlroots asserts; `sibling_ptr` is
        // either null or another live surface from this same table, stacked as
        // well, and wlroots accepts null to mean "top/bottom of the stack".
        unsafe { sys::wlr_xwayland_surface_restack(raw.as_ptr(), sibling_ptr, mode) };
    }

    /// Whether wlroots has `raw` in its stacking order, which holds managed
    /// windows from when the X server maps them until it unmaps them.
    ///
    /// Outside it a window's `stack_link` points at itself, and
    /// `wlr_xwayland_surface_restack` does not look: a window put next to such
    /// a sibling leaves the stack to join it, and one raised while the stack is
    /// empty is put above whatever the list head's neighbouring bytes are.
    ///
    /// # Safety
    ///
    /// `raw` must be a live surface.
    #[cfg(wlr_has_xwayland)]
    unsafe fn xwayland_surface_is_stacked(raw: NonNull<sys::wlr_xwayland_surface>) -> bool {
        // SAFETY: plain field reads on a live surface; the link is only
        // compared with its own address.
        unsafe {
            let link = &raw const (*raw.as_ptr()).stack_link;
            !(*raw.as_ptr()).override_redirect && !std::ptr::eq((*link).next, link)
        }
    }

    /// The scene tree the Xwayland surface `id` renders through, or `None` if
    /// this runtime knows no such surface or it has no associated surface yet
    /// (the tree is set on `associate`, cleared on `unassociate`). The `Cell`
    /// borrow is released before returning, so the caller may re-enter wlroots.
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn xwayland_surface_tree_ptr(
        &self,
        id: XwaylandSurfaceId,
    ) -> Option<NonNull<sys::wlr_scene_tree>> {
        self.inner
            .xwayland_surfaces
            .borrow()
            .get(&id)
            .and_then(|e| e.tree.get())
    }

    /// Move the Xwayland surface `id`'s scene node. Coordinates are the scene's,
    /// which for a single output at the layout origin are the output's own —
    /// the same space [`set_toplevel_position`](Runtime::set_toplevel_position)
    /// works in. This is a compositor-side move of what is drawn; the X11 client
    /// is told its own geometry separately, via
    /// [`configure_xwayland_surface`](Runtime::configure_xwayland_surface). A
    /// miss (unknown id, or no associated surface yet) is a no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn set_xwayland_surface_position(&self, id: XwaylandSurfaceId, x: i32, y: i32) {
        let Some(tree) = self.xwayland_surface_tree_ptr(id) else {
            return;
        };
        // SAFETY: the tree is the surface's scene node, created on `associate`
        // and cleared from the entry on `unassociate` before wlroots frees it,
        // so a present pointer names a live node.
        unsafe { sys::wlr_scene_node_set_position(&raw mut (*tree.as_ptr()).node, x, y) };
    }

    /// Show or hide the Xwayland surface `id`'s scene node — hiding, not
    /// unmapping, the same distinction
    /// [`set_toplevel_visible`](Runtime::set_toplevel_visible) draws: a window
    /// on an inactive workspace keeps its buffer and is simply not drawn. A
    /// miss is a no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn set_xwayland_surface_visible(&self, id: XwaylandSurfaceId, visible: bool) {
        let Some(tree) = self.xwayland_surface_tree_ptr(id) else {
            return;
        };
        // SAFETY: as for `set_xwayland_surface_position`.
        unsafe { sys::wlr_scene_node_set_enabled(&raw mut (*tree.as_ptr()).node, visible) };
    }

    /// Raise the Xwayland surface `id`'s scene node above its siblings in the
    /// toplevel band — the X11 counterpart of
    /// [`raise_toplevel`](Runtime::raise_toplevel), and, like it, refused while
    /// a scene walk is live (wlroots iterates the band with the non-`_safe`
    /// `wl_list_for_each`, so unlinking and reinserting a node mid-walk would
    /// silently truncate the iteration). A miss is a no-op.
    #[cfg(wlr_has_xwayland)]
    pub fn raise_xwayland_surface(&self, id: XwaylandSurfaceId) {
        if self.scene_is_being_walked() {
            return;
        }
        let Some(tree) = self.xwayland_surface_tree_ptr(id) else {
            return;
        };
        // SAFETY: as for `set_xwayland_surface_position`.
        unsafe { sys::wlr_scene_node_raise_to_top(&raw mut (*tree.as_ptr()).node) };
    }

    /// Point the seat's keyboard at the Xwayland surface `id` names — the X11
    /// counterpart of [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard),
    /// and subject to the same lock gate: while the session is locked no normal
    /// surface may take keyboard focus, so this returns `None`. Also `None` for
    /// an unknown id, a surface with no `wlr_surface` yet, or one whose surface
    /// is not mapped, and while a popup or a drag holds the keyboard. The paired X11 focus-in/out is sent separately by
    /// [`activate_xwayland_surface`](Runtime::activate_xwayland_surface).
    #[cfg(wlr_has_xwayland)]
    pub fn focus_xwayland_surface_keyboard(&self, id: XwaylandSurfaceId) -> Option<()> {
        // Input isolation while locked — see `focus_toplevel_keyboard`.
        if self.is_session_locked() {
            return None;
        }
        let seat = (*self.inner.seat.borrow())?;
        let xsurface = self.xwayland_surface_ptr(id)?;
        // SAFETY: a present entry names a live surface (its destroy listener
        // removes the entry before wlroots frees it). `surface` is null until
        // `associate`; the enter call tolerates a null keyboard by taking no
        // keycodes.
        unsafe {
            let surface = (*xsurface.as_ptr()).surface;
            if surface.is_null() {
                return None;
            }
            if !(*surface).mapped {
                return None;
            }
            if (*seat.as_ptr()).keyboard_state.focused_surface == surface {
                return Some(());
            }
            // A popup or drag grab would drop the enter, so there is no focus
            // change, and none to relay.
            if sys::wlr_seat_keyboard_has_grab(seat.as_ptr()) {
                return None;
            }
            // Relay text-input enter/leave off the focus change (decision #4),
            // before the seat notify so the outgoing surface is still current.
            self.relay_keyboard_focus(surface);
            self.enter_keyboard(seat, surface, sys::wlr_seat_keyboard_notify_enter);
        }
        Some(())
    }

    /// The transient-parent (`WM_TRANSIENT_FOR`) of the Xwayland surface `id`
    /// names, as one of this runtime's own [`XwaylandSurfaceId`]s — the value a
    /// compositor centers a managed dialog over.
    ///
    /// `None` when `id` is unknown or stale, when the window set no parent, or
    /// when its parent is a surface this runtime no longer tracks (a stale
    /// pointer is never followed). The reverse lookup — raw pointer to id — is
    /// a scan of this runtime's small live-surface table.
    #[cfg(wlr_has_xwayland)]
    pub fn xwayland_surface_parent(&self, id: XwaylandSurfaceId) -> Option<XwaylandSurfaceId> {
        let raw = self.xwayland_surface_ptr(id)?;
        // SAFETY: a present entry names a live surface (its destroy listener
        // removes the entry before wlroots frees it); `parent` is a plain
        // pointer field, null when the window set no `WM_TRANSIENT_FOR`.
        let parent = unsafe { (*raw.as_ptr()).parent };
        if parent.is_null() {
            return None;
        }
        // Resolve the parent pointer back to an id we still track, so a caller
        // never receives an id for a freed surface.
        self.inner
            .xwayland_surfaces
            .borrow()
            .iter()
            .find(|(_, entry)| entry.raw.as_ptr() == parent)
            .map(|(pid, _)| *pid)
    }

    /// Reparent the Xwayland surface `id`'s scene tree into `band` — the seam a
    /// compositor drives to lift an override-redirect pop-up above
    /// [`Band::Toplevel`](crate::Band::Toplevel) (into
    /// [`Band::Top`](crate::Band::Top)), and to move a surface back down when it
    /// flips between the managed and unmanaged paths at runtime.
    ///
    /// The crate parents every Xwayland surface's tree into
    /// [`Band::Toplevel`](crate::Band::Toplevel) on `associate` (managed-window
    /// placement); an override-redirect surface belongs above it, and there is
    /// no per-surface way to know that at associate time (the flag can even flip
    /// after map), so band choice is the compositor's, applied through here.
    ///
    /// `None` when `id` is unknown or stale, when it has no associated surface
    /// yet (its tree is created on `associate`), or before
    /// [`init_graphics`](Runtime::init_graphics). Refused while a scene walk is
    /// live, for the same reason [`raise_xwayland_surface`](Runtime::raise_xwayland_surface)
    /// is — a reparent unlinks and reinserts the node, which corrupts wlroots'
    /// non-`_safe` band walk.
    #[cfg(wlr_has_xwayland)]
    pub fn reparent_xwayland_surface_to_band(
        &self,
        id: XwaylandSurfaceId,
        band: Band,
    ) -> Option<()> {
        if self.scene_is_being_walked() {
            return None;
        }
        let tree = self.xwayland_surface_tree_ptr(id)?;
        let band_tree = self.band_ptr(band)?;
        // SAFETY: `tree` is the surface's own scene node, created on `associate`
        // and cleared from the entry on `unassociate` before wlroots frees it,
        // so a present pointer names a live node; `band_tree` is one of the six
        // band trees created once in `init_graphics` and never destroyed while
        // this runtime lives.
        unsafe { sys::wlr_scene_node_reparent(&raw mut (*tree.as_ptr()).node, band_tree.as_ptr()) };
        Some(())
    }

    /// The Xwayland surface `id`'s scene-node position, relative to its parent
    /// band — the compositor-side placement last applied by
    /// [`set_xwayland_surface_position`](Runtime::set_xwayland_surface_position).
    /// `None` when `id` is unknown, stale, or has no associated surface yet.
    ///
    /// Read-only introspection, for tests that prove an override-redirect pop-up
    /// really landed at its client-requested coordinates.
    #[cfg(wlr_has_xwayland)]
    pub fn xwayland_surface_scene_position(&self, id: XwaylandSurfaceId) -> Option<(i32, i32)> {
        let tree = self.xwayland_surface_tree_ptr(id)?;
        // SAFETY: as for `set_xwayland_surface_position` — a present tree
        // pointer names a live node.
        Some(unsafe { ((*tree.as_ptr()).node.x, (*tree.as_ptr()).node.y) })
    }

    /// Which [`Band`](crate::Band) the Xwayland surface `id`'s scene tree is
    /// parented directly under, or `None` when `id` is unknown, stale, has no
    /// associated surface yet, or its tree is parented somewhere that is not one
    /// of the six bands.
    ///
    /// Read-only introspection, for tests that prove an override-redirect pop-up
    /// stacks in the band above managed toplevels.
    #[cfg(wlr_has_xwayland)]
    pub fn xwayland_surface_scene_parent_band(&self, id: XwaylandSurfaceId) -> Option<Band> {
        let tree = self.xwayland_surface_tree_ptr(id)?;
        // SAFETY: a present tree pointer names a live node; `parent` is a live
        // tree or null (never null here — a band-parented node always has one).
        let parent = unsafe { (*tree.as_ptr()).node.parent };
        if parent.is_null() {
            return None;
        }
        let g = self.inner.graphics.borrow();
        let g = g.as_ref()?;
        [
            Band::Background,
            Band::Bottom,
            Band::Toplevel,
            Band::Top,
            Band::Overlay,
            Band::Lock,
        ]
        .into_iter()
        .find(|&band| g.band_tree(band).as_ptr() == parent)
    }

    /// Whether the seat's keyboard is currently focused on the Xwayland surface
    /// `id` names. `None` when `id` is unknown, stale, or has no associated
    /// surface yet; `Some(false)` when the seat points elsewhere (or nowhere).
    ///
    /// Read-only introspection, for tests that prove a focus-taking
    /// override-redirect pop-up (a keyboard-navigable menu) actually holds the
    /// keyboard.
    #[cfg(wlr_has_xwayland)]
    pub fn xwayland_surface_has_keyboard_focus(&self, id: XwaylandSurfaceId) -> Option<bool> {
        let seat = (*self.inner.seat.borrow())?;
        let xsurface = self.xwayland_surface_ptr(id)?;
        // SAFETY: a present entry names a live surface; `surface` is null until
        // `associate`. Reading the seat's focused-surface pointer and comparing
        // it dereferences neither.
        unsafe {
            let surface = (*xsurface.as_ptr()).surface;
            if surface.is_null() {
                return None;
            }
            Some((*seat.as_ptr()).keyboard_state.focused_surface == surface)
        }
    }

    /// Drop every Xwayland surface this runtime knows of, without touching
    /// wlroots — the Xwayland counterpart of
    /// [`clear_toplevels`](Runtime::clear_toplevels), called by `run_inner`
    /// when the run that announced them returns. Ids are only meaningful for
    /// the run that announced them; the per-surface destroy listeners that
    /// would otherwise remove a stale entry are torn down with that run's
    /// `Session`.
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn clear_xwayland_surfaces(&self) {
        self.inner.xwayland_surfaces.borrow_mut().clear();
    }

    /// Mint the next Xwayland surface id from the crate's process-wide counter.
    /// Called by `on_new_xwayland_surface`; separate so the counter stays the
    /// single source in [`crate::id`].
    #[cfg(wlr_has_xwayland)]
    pub(crate) fn next_xwayland_surface_id(&self) -> XwaylandSurfaceId {
        XwaylandSurfaceId(next_id())
    }

    /// Whether the session is currently locked.
    ///
    /// `true` from the instant a locker takes a lock until a **genuine**
    /// unlock — a locker that crashes or is killed without unlocking leaves
    /// this `true`, which is exactly what keeps the screen locked when the
    /// lock process dies. While this is `true`, this crate refuses keyboard
    /// and pointer focus to every normal toplevel and layer surface (see
    /// [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard),
    /// [`focus_layer_keyboard`](Runtime::focus_layer_keyboard) and
    /// [`toplevel_at`](Runtime::toplevel_at), and the crate-internal pointer
    /// hit test), so a consumer can observe the lock but never has to enforce
    /// it. Tests read this to prove the state machine.
    ///
    /// It says nothing of what is on a screen: see
    /// [`session_lock_is_presented`](Runtime::session_lock_is_presented).
    pub fn is_session_locked(&self) -> bool {
        self.inner.session_locked.get()
    }

    /// Whether the session is locked and every enabled output has presented a
    /// frame of that, and no other frame since: nothing of the desktop is on a
    /// screen. Wait for this before the system is suspended, or it may come back
    /// with the desktop on one.
    /// [`session_lock_presented`](crate::SeatHandler::session_lock_presented)
    /// tells of each change.
    ///
    /// It is `true` with no output enabled, as there is no screen then to show
    /// anything. It can turn `false` while the session stays locked: when an
    /// output is plugged in or enabled, and when one is given a frame by
    /// anything but [`commit_output`](Runtime::commit_output) or
    /// [`commit_scene_output`](Runtime::commit_scene_output), as by a mode set
    /// that comes without one. Then
    /// [`OutputHandler::frame`](crate::OutputHandler::frame) is called about ten
    /// times a second until each of them has presented such a frame, whether
    /// there still is a locker or not. The same outputs count, and the same
    /// limits apply, as for the `locked` event: see
    /// [`create_session_lock_manager`](Runtime::create_session_lock_manager).
    ///
    /// A blank screen will do, so it does not tell whether a lock surface shows.
    pub fn session_lock_is_presented(&self) -> bool {
        self.is_session_locked() && self.all_outputs_show_the_lock()
    }

    /// Whether the tracked input-method is currently activated for a focused,
    /// enabled text-input. Read-only oracle for the relay; mirrors
    /// `is_session_locked`'s shape.
    pub fn input_method_active(&self) -> bool {
        self.inner
            .input_method
            .borrow()
            .as_ref()
            .is_some_and(|e| e.focused_text_input.is_some())
    }

    /// The [`RuntimeInner::text_inputs`] map key of the tracked text-input whose
    /// wlroots pointer is `ti`, or `None` if this runtime is not tracking that
    /// text-input. The enable relay uses it to record, by key, which text-input
    /// drove the input-method's activation, so the destroy handler can later
    /// clear that back-reference by the same key.
    ///
    /// `ti` is only ever compared, never dereferenced, so any pointer value is
    /// accepted; that is why this is a safe method taking a raw pointer.
    pub(crate) fn text_input_key_for(&self, ti: *mut sys::wlr_text_input_v3) -> Option<usize> {
        self.inner
            .text_inputs
            .borrow()
            .iter()
            .find(|(_, entry)| entry.raw.as_ptr() == ti)
            .map(|(key, _)| *key)
    }

    pub(crate) fn session_lock_ptr(&self) -> Option<NonNull<sys::wlr_session_lock_v1>> {
        self.inner
            .session_lock
            .borrow()
            .as_ref()
            .map(|entry| entry.raw)
    }

    /// Set when the gesture of `kind` was last heard of, `None` for its end,
    /// and return what it was before.
    fn note_gesture(&self, kind: usize, time_msec: Option<u32>) -> Option<u32> {
        let mut gestures = self.inner.gestures.get();
        let before = std::mem::replace(&mut gestures[kind], time_msec);
        self.inner.gestures.set(gestures);
        before
    }

    /// Note which client the user last did something in; none for a null
    /// `surface`.
    ///
    /// # Safety
    ///
    /// `surface` must be null or a live `wlr_surface`.
    pub(crate) unsafe fn record_input_client(&self, surface: *mut sys::wlr_surface) {
        // SAFETY: a live surface carries a live resource.
        let client = unsafe { Self::surface_client(surface) };
        if !client.is_null() && self.is_last_input_client(client) {
            return;
        }
        // The popups' turn is over with that.
        self.inner.focus_before_popup.set(None);
        let seat_client = match self.seat_ptr() {
            // SAFETY: the seat and the client are live; the call only looks
            // the client up.
            Some(seat) if !client.is_null() => unsafe {
                sys::wlr_seat_client_for_wl_client(seat.as_ptr(), client)
            },
            _ => std::ptr::null_mut(),
        };
        // SAFETY: a client found on the seat is live, and so is its signal.
        let record = NonNull::new(seat_client).map(|found| unsafe {
            let alive = Rc::new(std::cell::Cell::new(true));
            InputClient {
                _destroy: crate::backend::Registration::link_owner_destroy(
                    &raw mut (*found.as_ptr()).events.destroy,
                    Rc::as_ptr(&alive),
                ),
                client,
                alive,
            }
        });
        *self.inner.last_input_client.borrow_mut() = record;
    }

    /// Whether `client` is the one the user last did something in.
    fn is_last_input_client(&self, client: *mut sys::wl_client) -> bool {
        self.inner
            .last_input_client
            .borrow()
            .as_ref()
            .is_some_and(|last| last.alive.get() && last.client == client)
    }

    /// The popup grab of `seat`, whether or not it is in force, if there is
    /// one: wlroots keeps it for as long as a popup belongs to it.
    fn popup_grab(&self, seat: NonNull<sys::wlr_seat>) -> Option<NonNull<sys::wlr_xdg_popup_grab>> {
        let shell = (*self.inner.xdg_shell.borrow())?;
        // SAFETY: the shell is this runtime's own, live here. Its list holds
        // `wlr_xdg_popup_grab`s by their `link`, and nothing here changes it.
        unsafe {
            let head = &raw mut (*shell.as_ptr()).popup_grabs;
            let mut link = (*head).next;
            while link != head {
                let grab = link
                    .byte_sub(std::mem::offset_of!(sys::wlr_xdg_popup_grab, link))
                    .cast::<sys::wlr_xdg_popup_grab>();
                if (*grab).seat == seat.as_ptr() {
                    return NonNull::new(grab);
                }
                link = (*link).next;
            }
        }
        None
    }

    /// The popups that are on `grab`, the last that asked for it first. Also
    /// one that is not announced, as it has no parent yet: a layer surface's
    /// gets that later.
    ///
    /// # Safety
    ///
    /// `grab` must be live.
    unsafe fn popups_on_grab(&self, grab: NonNull<sys::wlr_xdg_popup_grab>) -> Vec<PopupOnGrab> {
        let with_grab = self.inner.popups_with_grab.borrow();
        let mut popups = Vec::new();
        // SAFETY: the list of a live grab holds live popups, by their
        // `grab_link`, and nothing here changes it.
        unsafe {
            let head = &raw mut (*grab.as_ptr()).popups;
            let mut link = (*head).next;
            while link != head {
                let raw = NonNull::new_unchecked(
                    link.byte_sub(std::mem::offset_of!(sys::wlr_xdg_popup, grab_link))
                        .cast::<sys::wlr_xdg_popup>(),
                );
                let over = !with_grab.contains(&raw);
                popups.push(PopupOnGrab { raw, over });
                link = (*link).next;
            }
        }
        popups
    }

    /// Put right what a second `xdg_popup.grab` of a popup does to the list of
    /// its grab, `head`: wlroots links it once more without unlinking it, and the list
    /// then goes round in a circle. Returns whether that was so.
    ///
    /// # Safety
    ///
    /// `head` must be of a live list, and at most one popup linked twice, as the last.
    unsafe fn mend_popup_list(head: *mut sys::wl_list) -> bool {
        // SAFETY: all that is linked is live. What comes after the twice linked
        // one is only found from the end, as that one's `next` is overwritten.
        unsafe {
            let mut links = Vec::new();
            let mut link = (*head).next;
            while link != head && !links.contains(&link) {
                links.push(link);
                link = (*link).next;
            }
            if link == head {
                return false;
            }
            let front = links.len();
            let mut link = (*head).prev;
            while link != head && !links.contains(&link) {
                links.insert(front, link);
                link = (*link).prev;
            }
            let mut last = head;
            for link in links {
                (*last).next = link;
                (*link).prev = last;
                last = link;
            }
            (*last).next = head;
            (*head).prev = last;
        }
        true
    }

    /// Judge the grab that a popup just asked for, if `touch` is a popup's:
    /// it is in force at once, also if the popup is never shown.
    pub(crate) fn popup_grab_began(&self, touch: *mut sys::wlr_seat_touch_grab) {
        let Some((seat, grab)) = self
            .seat_ptr()
            .and_then(|seat| Some((seat, self.popup_grab(seat)?)))
        else {
            return;
        };
        // SAFETY: the grab is live, and so are the popups on it.
        unsafe {
            if &raw mut (*grab.as_ptr()).touch_grab != touch {
                return;
            }
            let twice = Self::mend_popup_list(&raw mut (*grab.as_ptr()).popups);
            let popups = self.popups_on_grab(grab);
            let Some(popup) = popups.first() else {
                return;
            };
            if twice {
                // Also gives the others on the grab the pointer back.
                self.deny_popup_grab(popup.raw, seat, grab);
                // Ends the client.
                crate::popup::post_invalid_grab(popup.raw);
                return;
            }
            if self.popup_may_grab(popup.raw, seat, grab) {
                self.inner.popups_with_grab.borrow_mut().insert(popup.raw);
            } else {
                self.deny_popup_grab(popup.raw, seat, grab);
            }
        }
    }

    /// Whether `popup` may have the grab that it asked for: its client has the
    /// keyboard, or is the one the user last did something in, or has another
    /// popup with that grab. None may while the session is locked.
    ///
    /// # Safety
    ///
    /// `popup` must be on `grab`, and that be `seat`'s.
    unsafe fn popup_may_grab(
        &self,
        popup: NonNull<sys::wlr_xdg_popup>,
        seat: NonNull<sys::wlr_seat>,
        grab: NonNull<sys::wlr_xdg_popup_grab>,
    ) -> bool {
        // SAFETY: the caller guarantees the grab, and so the popups on it, and
        // the seat, with the surface that it has in focus.
        unsafe {
            let client = Self::surface_client((*(*popup.as_ptr()).base).surface);
            let focused = (*seat.as_ptr()).keyboard_state.focused_surface;
            let has_menu =
                |other: &PopupOnGrab| !other.over && other.raw != popup && other.client() == client;
            !self.is_session_locked()
                && (Self::surface_client(focused) == client
                    || self.is_last_input_client(client)
                    || self.popups_on_grab(grab).iter().any(has_menu))
        }
    }

    /// Note that the grab on the keyboard ended: none of the popups it was for
    /// gets the keyboard again. wlroots keeps them on it until they go off
    /// screen, and so for the next grab.
    pub(crate) fn popup_grab_ended(&self) {
        let Some(seat) = self.seat_ptr() else {
            return;
        };
        // SAFETY: the seat is this runtime's own. Its `drag` is set for as long
        // as the drag has a grab, and has the live surface that it is over for
        // its `focus` then. The popup grab is live, and so are the popups on
        // it: no grab's end frees one.
        unsafe {
            let drag = (*seat.as_ptr()).drag;
            if !drag.is_null() && (*drag).dropped {
                // Where the user let go, and not where they pressed: that
                // client may ask what to do in a menu.
                self.record_input_client((*drag).focus);
            }
            let Some(grab) = self.popup_grab(seat) else {
                return;
            };
            let mut popups = self.popups_on_grab(grab);
            popups.retain(|popup| !popup.over);
            // It was a drag's, which had taken the keyboard from the popups,
            // and the pointer or touch but not both.
            if !drag.is_null() && !popups.is_empty() {
                let grab = grab.as_ptr();
                if (*seat.as_ptr()).pointer_state.grab == &raw mut (*grab).pointer_grab {
                    sys::wlr_seat_pointer_end_grab(seat.as_ptr());
                } else {
                    // Only the end of the pointer's tells the clients.
                    for popup in &popups {
                        crate::popup::send_popup_done(popup.raw);
                    }
                    if (*seat.as_ptr()).touch_state.grab == &raw mut (*grab).touch_grab {
                        sys::wlr_seat_touch_end_grab(seat.as_ptr());
                    }
                }
            }
            let mut with_grab = self.inner.popups_with_grab.borrow_mut();
            for popup in popups {
                with_grab.remove(&popup.raw);
            }
        }
    }

    /// Note that popup `id` goes off screen, and its grab with that.
    pub(crate) fn popup_leaves_grab(&self, id: PopupId) {
        if let Some(popup) = self.popup_raw(id) {
            self.inner.popups_with_grab.borrow_mut().remove(&popup);
        }
    }

    /// End the popup grab if only popups that had their time are left on it:
    /// wlroots would wait for those to close as well. Called once in each turn
    /// of the event loop, as not every popup is announced, and a drag may have
    /// a part of the grab until then.
    pub(crate) fn end_finished_popup_grab(&self) {
        let Some((seat, grab)) = self
            .seat_ptr()
            .and_then(|seat| Some((seat, self.popup_grab(seat)?)))
        else {
            return;
        };
        // SAFETY: the seat and the grab are live, also after the end of the
        // latter, which only goes when its popups do. Each call does nothing
        // if the one before has ended that one too.
        unsafe {
            let popups = self.popups_on_grab(grab);
            let finished = !popups.is_empty() && popups.iter().all(|popup| popup.over);
            if !finished || !(*seat.as_ptr()).drag.is_null() {
                return;
            }
            let (seat, grab) = (seat.as_ptr(), grab.as_ptr());
            if (*seat).keyboard_state.grab == &raw mut (*grab).keyboard_grab {
                sys::wlr_seat_keyboard_end_grab(seat);
            }
            if (*seat).pointer_state.grab == &raw mut (*grab).pointer_grab {
                sys::wlr_seat_pointer_end_grab(seat);
            }
            if (*seat).touch_state.grab == &raw mut (*grab).touch_grab {
                sys::wlr_seat_touch_end_grab(seat);
            }
        }
    }

    /// Deny `popup` the grab it asked for, and tell its client. The grab stays
    /// with the others on it, or if there are none, ends.
    ///
    /// # Safety
    ///
    /// `popup` must be on `grab`, and that be `seat`'s.
    unsafe fn deny_popup_grab(
        &self,
        popup: NonNull<sys::wlr_xdg_popup>,
        seat: NonNull<sys::wlr_seat>,
        grab: NonNull<sys::wlr_xdg_popup_grab>,
    ) {
        // SAFETY: the caller guarantees the grab, and so the popups on it.
        unsafe {
            let mut popups = self.popups_on_grab(grab);
            self.inner.popups_with_grab.borrow_mut().remove(&popup);
            popups.retain(|other| !other.over && other.raw != popup);
            // wlroots gave the pointer to the one that asked. The topmost has
            // it, as it has the keyboard.
            if let Some(topmost) = popups.first() {
                (*grab.as_ptr()).client = topmost.client();
                crate::popup::send_popup_done(popup);
            } else {
                sys::wlr_seat_keyboard_end_grab(seat.as_ptr());
            }
        }
    }

    /// Where the surface with the keyboard focus is in the scene, or `None` if
    /// there is none on screen.
    ///
    /// That is the origin of its surface-local coordinates, such as those of
    /// [`focused_text_input_cursor_rectangle`](Runtime::focused_text_input_cursor_rectangle):
    /// the corner of its buffer, not of its window geometry, which leaves out
    /// the shadow a client draws around itself.
    pub fn keyboard_focus_position(&self) -> Option<(i32, i32)> {
        let seat = self.seat_ptr()?;
        // SAFETY: the seat is this runtime's own, live here.
        self.surface_position(unsafe { (*seat.as_ptr()).keyboard_state.focused_surface })
    }

    /// Where `surface` is in the scene, or `None` if it is not on screen. It is
    /// only compared with.
    pub(crate) fn surface_position(&self, surface: *mut sys::wlr_surface) -> Option<(i32, i32)> {
        struct Search {
            surface: *mut sys::wlr_surface,
            found: Option<(i32, i32)>,
        }
        unsafe extern "C" fn visit(
            buffer: *mut sys::wlr_scene_buffer,
            _sx: std::ffi::c_int,
            _sy: std::ffi::c_int,
            data: *mut std::ffi::c_void,
        ) {
            // SAFETY: `data` is the `Search` below, and `buffer` a live node of
            // the scene, whose parent is the tree of the surface it shows. The
            // buffer may itself be offset in there, by a clip.
            unsafe {
                let search = data.cast::<Search>();
                let shown = sys::wlr_scene_surface_try_from_buffer(buffer);
                if shown.is_null() || (*shown).surface != (*search).surface {
                    return;
                }
                let (mut x, mut y) = (0, 0);
                let tree = (*buffer).node.parent;
                if sys::wlr_scene_node_coords(&raw mut (*tree).node, &raw mut x, &raw mut y) {
                    (*search).found = Some((x, y));
                }
            }
        }
        if surface.is_null() {
            return None;
        }
        let scene = self.scene_ptr()?;
        let mut search = Search {
            surface,
            found: None,
        };
        // SAFETY: the scene is this runtime's own, and `visit` changes nothing
        // in it.
        unsafe {
            sys::wlr_scene_node_for_each_buffer(
                &raw mut (*scene.as_ptr()).tree.node,
                Some(visit),
                (&raw mut search).cast(),
            );
        }
        search.found
    }

    /// Where the window geometry of toplevel `id` is in its surface: past the
    /// shadow, if its client draws one. The scene places a toplevel by its
    /// window geometry, while xdg-shell counts a popup's place, and wlroots the
    /// box of [`configure_popup`](Runtime::configure_popup), from the surface.
    ///
    /// `None` for an unknown id.
    pub fn toplevel_geometry_offset(&self, id: ToplevelId) -> Option<(i32, i32)> {
        let raw = self.inner.toplevels.borrow().get(&id)?.raw;
        // SAFETY: a recorded toplevel is live, and so is its `base`.
        unsafe {
            let geometry = (*(*raw.as_ptr()).base).geometry;
            Some((geometry.x, geometry.y))
        }
    }

    /// End whatever grabs are on the seat. A popup chain holding one is sent
    /// `popup_done`; a drag is cancelled.
    pub(crate) fn end_explicit_grabs(&self) {
        let Some(seat) = *self.inner.seat.borrow() else {
            return;
        };
        // SAFETY: the seat is owned by the display and live for as long as
        // this runtime can be used. Each call is a no-op without a grab, which
        // is what makes it safe for one grab's `cancel` to end the others.
        unsafe {
            // Ends the drag, and unlike the grab's end tells its source so.
            let drag = (*seat.as_ptr()).drag;
            if !drag.is_null() {
                sys::wlr_data_source_destroy((*drag).source);
            }
            sys::wlr_seat_pointer_end_grab(seat.as_ptr());
            sys::wlr_seat_keyboard_end_grab(seat.as_ptr());
            sys::wlr_seat_touch_end_grab(seat.as_ptr());
        }
    }

    /// Take every touch point from its client, and forget it: what follows of
    /// it is not delivered. Returns whether there was any.
    pub(crate) fn cancel_all_touch(&self) -> bool {
        let Some(seat) = self.seat_ptr() else {
            return false;
        };
        let points = TouchState::from_seat(seat).points;
        for point in &points {
            // Takes the client's other points along, which then are unknown.
            let _ = TouchFrame::of(self).send_cancel(point.id);
        }
        !points.is_empty()
    }

    /// Enter the locked state for a freshly-taken lock: mark the session
    /// locked, reset the per-lock flags, record the lock, and take keyboard
    /// focus away from whatever normal client had it. Called synchronously
    /// from `backend.rs`'s `take_session_lock` — the state change is applied
    /// here, immediately, not deferred behind the handler notification.
    ///
    /// `watch` is the runtime's own listeners on the lock's `unlock` and
    /// `destroy`.
    pub(crate) fn begin_session_lock(
        &self,
        lock: NonNull<sys::wlr_session_lock_v1>,
        watch: [crate::backend::Registration; 2],
    ) {
        // They were typed for something else than the locker.
        self.drop_queued_keys();
        self.inner.session_locked.set(true);
        self.inner.session_locked_sent.set(false);
        self.inner.locked_activity_told.set(None);
        *self.inner.session_lock.borrow_mut() = Some(SessionLockEntry {
            raw: lock,
            _watch: watch,
        });
        self.refresh_idle_inhibited();
        // No normal client keeps keyboard focus across a lock. A popup or drag
        // grab would: it drops the clear below, and the lock surface's enter.
        self.end_explicit_grabs();
        self.clear_keyboard_focus();
        // Nor the pointer, which a button still held would leave it.
        self.set_pointer_grab(None);
        GesturePhase::cancel_all(self);
        PointerFrame::of(self).clear_focus();
        // Whether that did it is asked again by whatever paints.
        let _ = self.hide_desktop();
        // There may be no output that is on, and none that was painted since an
        // earlier lock.
        self.send_locked_if_presented();
        self.ask_for_locked_frames();
    }

    /// While the session is locked, hide every child of the scene root but
    /// [`Band::Lock`], so that an output is black wherever no lock surface is.
    ///
    /// Called before each time the scene is painted, as well as when the
    /// session is locked. So it does not matter what has become of the outputs
    /// or of the scene in between.
    ///
    /// Returns whether the scene may be painted. If not, the session is locked
    /// and something of the desktop may be in the scene still.
    #[must_use]
    fn hide_desktop(&self) -> bool {
        if !self.is_session_locked() {
            return true;
        }
        let (Some(root), Some(lock_band)) = (self.scene_root_node(), self.band_node(Band::Lock))
        else {
            return false;
        };
        let (Some(root_raw), Some(children)) = (self.node_ptr(root), self.node_children(root))
        else {
            return false;
        };
        for node in children {
            // Hiding the one before may have called a handler.
            let Some(raw) = self.node_ptr(node) else {
                continue;
            };
            let shown = node == lock_band;
            // SAFETY: a resolvable id names a live node.
            unsafe {
                if (*raw.as_ptr()).enabled == shown {
                    continue;
                }
                if !shown {
                    self.inner.hidden_by_lock.borrow_mut().insert(node);
                }
                sys::wlr_scene_node_set_enabled(raw.as_ptr(), shown);
            }
        }
        // As it is now: not every child need have been listed, and a handler may
        // have made another one.
        //
        // SAFETY: the scene is this runtime's own, its root is a tree, and
        // nothing in this loop modifies the list.
        unsafe {
            let tree = sys::wlr_scene_tree_from_node(root_raw.as_ptr());
            for child in sys::wl_list_iter::<sys::wlr_scene_node>::new(
                &raw mut (*tree).children,
                std::mem::offset_of!(sys::wlr_scene_node, link),
            ) {
                if (*child).enabled && find_node_id(child) != Some(lock_band) {
                    return false;
                }
            }
            sys::wlr_scene_node_set_enabled(root_raw.as_ptr(), true);
        }
        true
    }

    /// `wlr_scene_output_commit`, whose frame counts as one of the locked
    /// session if that is what it is. Call [`hide_desktop`](Runtime::hide_desktop)
    /// first, and this only if that succeeds.
    ///
    /// # Safety
    ///
    /// As for `wlr_scene_output_commit`.
    unsafe fn commit_scene(
        &self,
        scene_output: *mut sys::wlr_scene_output,
        options: *const sys::wlr_scene_output_state_options,
    ) -> bool {
        // SAFETY: by this function's contract; a live scene output has a live
        // output.
        unsafe {
            if self.is_session_locked() {
                let output = NonNull::new((*scene_output).output);
                self.inner.painting_locked.set(output);
            }
            let committed = sys::wlr_scene_output_commit(scene_output, options);
            self.inner.painting_locked.set(None);
            committed
        }
    }

    /// Undo [`hide_desktop`](Runtime::hide_desktop).
    fn show_desktop(&self) {
        let hidden = self.inner.hidden_by_lock.take();
        for raw in hidden.into_iter().filter_map(|node| self.node_ptr(node)) {
            // SAFETY: a resolvable id names a live node.
            unsafe { sys::wlr_scene_node_set_enabled(raw.as_ptr(), true) };
        }
    }

    /// Show a lock surface on its output, from now on.
    pub(crate) fn record_lock_surface(&self, entry: LockSurfaceEntry) {
        self.inner.lock_surfaces.borrow_mut().push(entry);
        self.arrange_lock_surfaces();
        // The surface may have had one before it was this.
        self.refresh_idle_inhibited();
        self.focus_a_lock_surface();
    }

    /// Where `output` is in the layout, in logical size. `None` if it is not in
    /// it, or has no size.
    ///
    /// `output` must be live, as that of a recorded lock surface is.
    fn layout_box(&self, output: NonNull<sys::wlr_output>) -> Option<sys::wlr_box> {
        let layout = self.inner.graphics.borrow().as_ref().map(|g| g.layout)?;
        let mut bounds = std::mem::MaybeUninit::<sys::wlr_box>::uninit();
        // SAFETY: the layout is this runtime's own, and only compares the
        // output with those in it; the box is always written.
        let bounds = unsafe {
            sys::wlr_output_layout_get_box(layout.as_ptr(), output.as_ptr(), bounds.as_mut_ptr());
            bounds.assume_init()
        };
        (bounds.width > 0 && bounds.height > 0).then_some(bounds)
    }

    /// The place of the lock surface that has the keyboard among them.
    fn focused_lock_surface(&self) -> Option<usize> {
        // SAFETY: the seat is live.
        let focused = unsafe { (*self.seat_ptr()?.as_ptr()).keyboard_state.focused_surface };
        let surfaces = self.inner.lock_surfaces.borrow();
        surfaces.iter().position(|e| e.surface.as_ptr() == focused)
    }

    /// Put each lock surface where its output is in the layout, ask it for the
    /// size that the output has there, if that is news to it, and keep what it
    /// shows meanwhile off the outputs beside it.
    ///
    /// Called when there is another lock surface, and on every change of the
    /// layout, which is also made by an output's mode, scale and transform.
    ///
    /// If another one comes to be over the one with the keyboard by that, as on
    /// a mirrored output, the topmost gets it: the user would type into what
    /// cannot be seen. One that was over it before does not, as the user may
    /// have pressed on what is left of the one below.
    pub(crate) fn arrange_lock_surfaces(&self) {
        let count = self.inner.lock_surfaces.borrow().len();
        let places = || -> Vec<_> {
            let surfaces = self.inner.lock_surfaces.borrow();
            surfaces.iter().map(|entry| entry.at.get()).collect()
        };
        let before = places();
        for index in 0..count {
            // No borrow is held over the calls, which can reach a handler.
            let (raw, tree, bounds, asked) = {
                let surfaces = self.inner.lock_surfaces.borrow();
                let Some(entry) = surfaces.get(index) else {
                    return;
                };
                // The output of a live lock surface is live, as wlroots destroys
                // that first.
                let bounds = self.layout_box(entry.output);
                entry.at.set(bounds);
                let Some(bounds) = bounds else {
                    continue;
                };
                let size = Some((bounds.width, bounds.height));
                let asked = entry.asked.replace(size) == size;
                (entry.raw, entry.tree, bounds, asked)
            };
            let clip = sys::wlr_box {
                x: 0,
                y: 0,
                ..bounds
            };
            // SAFETY: the entry's own watch removes it before wlroots frees the
            // lock surface or the tree, and nothing above does. The tree is a
            // subsurface tree, and the clip is copied.
            unsafe {
                let node = &raw mut (*tree.as_ptr()).node;
                sys::wlr_scene_node_set_position(node, bounds.x, bounds.y);
                sys::wlr_scene_subsurface_tree_set_clip(node, &raw const clip);
                if !asked {
                    // Positive, as checked above.
                    let (width, height) = (bounds.width as u32, bounds.height as u32);
                    sys::wlr_session_lock_surface_v1_configure(raw.as_ptr(), width, height);
                }
            }
        }
        let Some(focused) = self.focused_lock_surface() else {
            return;
        };
        let after = places();
        let over = |at: &[Option<sys::wlr_box>], n: usize| boxes_overlap(at[focused], at[n]);
        let above = focused + 1..after.len();
        if above.clone().any(|n| over(&after, n) && !over(&before, n))
            && let Some(top) = above.rev().find(|n| over(&after, *n))
        {
            let surface = self.inner.lock_surfaces.borrow()[top].surface;
            // SAFETY: live, as its entry is there.
            unsafe { self.focus_lock_surface_keyboard(surface.as_ptr()) };
        }
    }

    /// See that one of the lock surfaces has the keyboard: if none has it, the
    /// first, or the topmost of those that are over it. The one that had it may
    /// have gone with its output.
    pub(crate) fn focus_a_lock_surface(&self) {
        if self.focused_lock_surface().is_some() {
            return;
        }
        let chosen = {
            let surfaces = self.inner.lock_surfaces.borrow();
            // Later ones are above earlier ones.
            let top = surfaces.first().and_then(|first| {
                let mut above = surfaces.iter().rev();
                above.find(|e| e.raw == first.raw || boxes_overlap(first.at.get(), e.at.get()))
            });
            top.map(|entry| entry.surface)
        };
        if let Some(surface) = chosen {
            // SAFETY: live, as its entry was there.
            unsafe { self.focus_lock_surface_keyboard(surface.as_ptr()) };
        }
    }

    /// Give the keyboard to the lock surface that the user pressed on, if
    /// `pressed` is one or in one. A compositor cannot, as its `focus_*` calls
    /// are refused while the session is locked.
    ///
    /// # Safety
    ///
    /// `pressed` must be null or a live `wlr_surface`.
    pub(crate) unsafe fn focus_pressed_lock_surface(&self, pressed: *mut sys::wlr_surface) {
        if pressed.is_null() {
            return;
        }
        // SAFETY: live, per the contract, and so is what it is part of.
        unsafe {
            let root = sys::wlr_surface_get_root_surface(pressed);
            let surfaces = self.inner.lock_surfaces.borrow();
            let known = surfaces.iter().any(|e| e.surface.as_ptr() == root);
            drop(surfaces);
            if known {
                self.focus_lock_surface_keyboard(root);
            }
        }
    }

    /// Whether every live output that is on has presented a frame of the locked
    /// scene, and was given no other since. This is the precondition for
    /// sending the protocol's `locked` event.
    ///
    /// With no output on, nothing is on any screen, and the answer is `true`. A
    /// locker would else wait for as long as the screens are off. That is no
    /// promise too much, as the desktop is not painted while the session is
    /// locked, by [`hide_desktop`](Runtime::hide_desktop): an output that is
    /// enabled or plugged in later is black until the locker shows on it.
    ///
    /// The outputs are those of every run so far, as each announces only the
    /// new ones. One that comes between two runs is announced to nobody, so
    /// nothing was painted on it.
    pub(crate) fn all_outputs_show_the_lock(&self) -> bool {
        let outputs = self.inner.known_outputs.borrow();
        outputs.iter().all(|(output, known)| {
            // SAFETY: a known output is live, by its own watch.
            let on = unsafe { (*output.as_ptr()).enabled };
            !on || known.frame.get() == LockedFrame::Presented
        })
    }

    /// Send the protocol's `locked` event exactly once, if every output now
    /// shows it and it has not already been sent. Called whenever that may have
    /// come true: as the session is locked, and as an output commits, presents
    /// or goes. The `session_locked_sent` guard makes the repeated calls
    /// idempotent.
    pub(crate) fn send_locked_if_presented(&self) {
        let Some(lock) = self.session_lock_ptr() else {
            return;
        };
        if self.inner.session_locked_sent.get() || !self.all_outputs_show_the_lock() {
            return;
        }
        // SAFETY: `lock` is the active lock recorded by `begin_session_lock`
        // and cleared by its own watch before wlroots frees it, so
        // it is live here. `wlr_session_lock_v1_send_locked` is exactly the
        // call the protocol requires once every output is locked.
        unsafe { sys::wlr_session_lock_v1_send_locked(lock.as_ptr()) };
        self.inner.session_locked_sent.set(true);
    }

    /// While the session is locked, ask every output that is on and has not
    /// presented a frame of that to be given one, even if nothing changed, and
    /// do so again in a while. Not only for a locker that waits:
    /// [`session_lock_is_presented`](Runtime::session_lock_is_presented) would
    /// stay `false` after a frame that was discarded.
    ///
    /// Called as the session is locked, and by the timer of each such output,
    /// which is also armed by each commit that leaves it one.
    pub(crate) fn ask_for_locked_frames(&self) {
        let outputs: Vec<_> = self.inner.known_outputs.borrow().keys().copied().collect();
        for output in outputs {
            // The one before may have called a handler, and this one be gone.
            if self.await_locked_frame(output) {
                // SAFETY: live, as it is known still.
                unsafe { sys::wlr_output_schedule_frame(output.as_ptr()) };
            }
        }
    }

    /// Arm the timer of `output` if the session is locked, and the output is on
    /// and has not presented a frame of that. Returns whether that is so.
    fn await_locked_frame(&self, output: NonNull<sys::wlr_output>) -> bool {
        let outputs = self.inner.known_outputs.borrow();
        let Some(known) = outputs.get(&output) else {
            return false;
        };
        // SAFETY: a known output is live, by its own watch.
        let on = unsafe { (*output.as_ptr()).enabled };
        if !self.is_session_locked() || !on || known.frame.get() == LockedFrame::Presented {
            return false;
        }
        if known.retry.get().is_none() {
            // SAFETY: the output is live and this runtime's, as is its entry, which
            // goes with it. wlroots destroys the backend at the end of the loop.
            let timer = unsafe {
                let event_loop = (*output.as_ptr()).event_loop.cast();
                LoopTimer::new(event_loop, on_locked_frame_overdue, self.inner_ptr())
            };
            if let Some(timer) = timer {
                let _ = known.retry.set(timer);
            }
        }
        if let Some(retry) = known.retry.get() {
            retry.arm(LOCKED_FRAME_RETRY);
        }
        true
    }

    /// `output` committed a state, with a `new_frame` or without one. Called
    /// from the runtime's own watch, in a run or not.
    pub(crate) fn output_committed(&self, output: NonNull<sys::wlr_output>, new_frame: bool) {
        // Taken, as a listener after this one could commit something else.
        let locked = self.inner.painting_locked.take() == Some(output);
        {
            let outputs = self.inner.known_outputs.borrow();
            let Some(known) = outputs.get(&output) else {
                return;
            };
            // SAFETY: a known output is live, by its own watch.
            let (on, seq) = unsafe { ((*output.as_ptr()).enabled, (*output.as_ptr()).commit_seq) };
            if !on || (new_frame && !locked) {
                known.frame.set(LockedFrame::Missing);
            } else if new_frame && known.frame.get() == LockedFrame::Missing {
                known.frame.set(LockedFrame::Committed(seq));
            }
        }
        // Not asked for one at once: whatever paints it otherwise would be asked
        // again by its own commit.
        self.await_locked_frame(output);
        // It may have been turned off.
        self.send_locked_if_presented();
    }

    /// `output` reported on its commit number `seq`: whether it was `presented`.
    /// Called from the runtime's own watch, in a run or not. If it was not, the
    /// timer armed by the commit asks for another frame.
    ///
    /// The X11 backend, for a compositor nested in an X server, reports the
    /// number from before the commit that it is about. So the first frame is
    /// taken for the one before it, and it is the next one, which the timer asks
    /// for, that counts: `locked` comes about 100 ms late there.
    pub(crate) fn output_presented(
        &self,
        output: NonNull<sys::wlr_output>,
        seq: u32,
        presented: bool,
    ) {
        {
            let outputs = self.inner.known_outputs.borrow();
            let Some(known) = outputs.get(&output) else {
                return;
            };
            let LockedFrame::Committed(first) = known.frame.get() else {
                return;
            };
            // The number wraps around. One before it is of the desktop.
            if seq.wrapping_sub(first) > u32::MAX / 2 {
                return;
            }
            known.frame.set(if presented {
                LockedFrame::Presented
            } else {
                LockedFrame::Missing
            });
        }
        self.send_locked_if_presented();
    }

    /// Handle a **genuine** unlock request from the active locker: drop the lock
    /// surfaces, and leave the session unlocked. Called synchronously from
    /// `on_watched_session_unlock`, in a run or not. The handler is told by the
    /// run, or by the next one.
    pub(crate) fn unlock_session(&self) {
        self.inner.lock_surfaces.borrow_mut().clear();
        self.inner.session_locked.set(false);
        self.inner.session_locked_sent.set(false);
        // A locker *dying* never reaches here (`forget_session_lock` keeps the
        // session locked), so the desktop correctly stays hidden after a crash.
        self.show_desktop();
        self.readmit_virtual_input();
        self.refresh_idle_inhibited();
    }

    /// Give the keyboard focus to a lock surface's underlying `wlr_surface`.
    ///
    /// Unlike [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard)
    /// and [`focus_layer_keyboard`](Runtime::focus_layer_keyboard), this is
    /// **not** gated on the lock state — it is the one surface class allowed
    /// focus while locked, so the lock screen can receive keystrokes.
    /// A no-op with no seat or a null surface.
    ///
    /// # Safety
    ///
    /// `surface` must be null or a live `wlr_surface`.
    pub(crate) unsafe fn focus_lock_surface_keyboard(&self, surface: *mut sys::wlr_surface) {
        let seat = *self.inner.seat.borrow();
        let Some(seat) = seat else { return };
        if surface.is_null() {
            return;
        }
        // SAFETY: `surface` is live per this method's contract;
        // `wlr_seat_get_keyboard` returns null when no keyboard is attached,
        // which the enter call tolerates by taking no keycodes — the identical
        // shape `focus_toplevel_keyboard` follows.
        unsafe {
            if (*seat.as_ptr()).keyboard_state.focused_surface == surface {
                return;
            }
            // A client can still start a grab while the session is locked.
            self.end_explicit_grabs();
            self.enter_keyboard(seat, surface, sys::wlr_seat_keyboard_notify_enter);
        }
    }

    pub(crate) fn virtual_pointer_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_virtual_pointer_manager_v1>> {
        *self.inner.virtual_pointer_manager.borrow()
    }

    /// Record a virtual keyboard the manager announced, and hand back its
    /// stable [`VirtualKeyboardId`]. Called from `backend.rs`'s
    /// `on_new_virtual_keyboard` with the `data` object the manager's
    /// `new_virtual_keyboard` signal carried (creation = data, so no side
    /// channel). Recording is idempotent — a second record of the same
    /// object refreshes the same id — mirroring `ensure_tablet_tool`.
    pub(crate) fn record_virtual_keyboard(
        &self,
        vk: NonNull<sys::wlr_virtual_keyboard_v1>,
    ) -> VirtualKeyboardId {
        let key = vk.as_ptr() as usize;
        // SAFETY: `vk` names a live virtual keyboard per the creation
        // emission; `keyboard` is its inline first field, so borrowing it
        // borrows the live object. Only the address is stored, never read.
        let keyboard = unsafe { NonNull::new_unchecked(&raw mut (*vk.as_ptr()).keyboard) };
        let id = VirtualKeyboardId(key);
        let device = crate::VirtualDevice::Keyboard(id);
        // SAFETY: as above, and it is of a live resource.
        let source = unsafe {
            crate::virtual_input::VirtualSource::of(self, (*vk.as_ptr()).resource, device)
        };
        self.inner
            .virtual_keyboards
            .borrow_mut()
            .insert(key, VirtualKeyboardEntry { keyboard, source });
        id
    }

    /// The [`VirtualKeyboardId`] for a live `wlr_virtual_keyboard_v1` this
    /// runtime tracks, or `None` for null, for an unannounced object, and
    /// for one whose device has since been destroyed (which sweeps it via
    /// `Runtime::forget_virtual_keyboards_for_keyboard`). The same miss
    /// shape every by-id accessor in this crate keeps (FIX-3).
    ///
    /// # Safety
    ///
    /// `vk` must be null or point at a live `wlr_virtual_keyboard_v1` — the
    /// address is compared, never dereferenced, but a dangling address
    /// could compare equal to a recycled one.
    pub unsafe fn try_virtual_keyboard(
        &self,
        vk: *mut sys::wlr_virtual_keyboard_v1,
    ) -> Option<VirtualKeyboardId> {
        let key = NonNull::new(vk)?.as_ptr() as usize;
        self.inner
            .virtual_keyboards
            .borrow()
            .contains_key(&key)
            .then_some(VirtualKeyboardId(key))
    }

    /// The [`VirtualKeyboardId`] for the virtual keyboard behind a client
    /// `wl_resource`, or `None` when the resource names no tracked virtual
    /// keyboard (a foreign or destroyed one). The miss contract covers both:
    /// a resource of another interface is refused before
    /// `wlr_virtual_keyboard_v1_from_resource`, which asserts it is not one,
    /// and the id lookup misses for a keyboard this runtime never recorded.
    ///
    /// # Safety
    ///
    /// `resource` must be null or point at a live `wl_resource`. A live
    /// resource is only ever *read* by the lookup wlroots performs; the
    /// returned object is compared, never dereferenced.
    pub unsafe fn try_virtual_keyboard_from_resource(
        &self,
        resource: *mut sys::wl_resource,
    ) -> Option<VirtualKeyboardId> {
        let resource = NonNull::new(resource)?;
        // SAFETY: `resource` is live per the caller's contract.
        if !unsafe { resource_is(resource, c"zwp_virtual_keyboard_v1") } {
            return None;
        }
        // SAFETY: `resource` is live per the caller's contract; the lookup
        // only reads it, and a null answer (destroyed keyboard) misses below.
        // No borrow is held across the call: the table is only touched after
        // it returns.
        let vk = unsafe { sys::wlr_virtual_keyboard_v1_from_resource(resource.as_ptr()) };
        // SAFETY: the answer is null or a live virtual keyboard per wlroots'
        // own contract for this lookup, which is what `try_virtual_keyboard`
        // requires.
        unsafe { self.try_virtual_keyboard(vk) }
    }

    /// Forget every virtual keyboard whose embedded keyboard is `kb`, called
    /// synchronously from `backend.rs`'s `on_input_destroy` — the virtual
    /// keyboard dies with its device, and exposes no public per-object
    /// destroy signal of its own, so this sweep *is* its destroy path (the
    /// same backstop discipline `take_tablet_tools_for_tablet` keeps).
    pub(crate) fn forget_virtual_keyboards_for_keyboard(&self, kb: NonNull<sys::wlr_keyboard>) {
        self.inner
            .virtual_keyboards
            .borrow_mut()
            .retain(|_, entry| entry.keyboard != kb);
    }

    /// Debug accessor: number of tracked virtual keyboards.
    #[doc(hidden)]
    pub fn rt_debug_virtual_keyboard_count(&self) -> usize {
        self.inner.virtual_keyboards.borrow().len()
    }

    /// Debug accessor: the keyboards of the tracked virtual keyboards, for tests
    /// to have one send a key at a time of their choice.
    #[doc(hidden)]
    pub fn rt_debug_virtual_keyboards(&self) -> Vec<NonNull<sys::wlr_keyboard>> {
        let entries = self.inner.virtual_keyboards.borrow();
        entries.values().map(|entry| entry.keyboard).collect()
    }

    /// Record a virtual pointer the manager announced, and hand back its
    /// stable [`VirtualPointerId`]. Same creation = data discipline as
    /// [`Runtime::record_virtual_keyboard`].
    pub(crate) fn record_virtual_pointer(
        &self,
        vp: NonNull<sys::wlr_virtual_pointer_v1>,
    ) -> VirtualPointerId {
        let key = vp.as_ptr() as usize;
        // SAFETY: as for `record_virtual_keyboard` — `pointer` is the live
        // object's inline field; only the address is stored, never read.
        let pointer = unsafe { NonNull::new_unchecked(&raw mut (*vp.as_ptr()).pointer) };
        let id = VirtualPointerId(key);
        let device = crate::VirtualDevice::Pointer(id);
        // SAFETY: as above, and it is of a live resource.
        let source = unsafe {
            crate::virtual_input::VirtualSource::of(self, (*vp.as_ptr()).resource, device)
        };
        let buttons = RefCell::default();
        self.inner.virtual_pointers.borrow_mut().insert(
            key,
            VirtualPointerEntry {
                pointer,
                source,
                buttons,
            },
        );
        id
    }

    /// The [`VirtualPointerId`] for a live `wlr_virtual_pointer_v1` this
    /// runtime tracks, or `None` for null, for an unannounced object, and
    /// for one whose device has since been destroyed. Same miss shape as
    /// [`Runtime::try_virtual_keyboard`].
    ///
    /// # Safety
    ///
    /// `vp` must be null or point at a live `wlr_virtual_pointer_v1`.
    pub unsafe fn try_virtual_pointer(
        &self,
        vp: *mut sys::wlr_virtual_pointer_v1,
    ) -> Option<VirtualPointerId> {
        let key = NonNull::new(vp)?.as_ptr() as usize;
        self.inner
            .virtual_pointers
            .borrow()
            .contains_key(&key)
            .then_some(VirtualPointerId(key))
    }

    /// Forget every virtual pointer whose embedded pointer is `p`; see
    /// [`Runtime::forget_virtual_keyboards_for_keyboard`].
    pub(crate) fn forget_virtual_pointers_for_pointer(&self, p: NonNull<sys::wlr_pointer>) {
        self.inner
            .virtual_pointers
            .borrow_mut()
            .retain(|_, entry| entry.pointer != p);
    }

    /// Debug accessor: number of tracked virtual pointers.
    #[doc(hidden)]
    pub fn rt_debug_virtual_pointer_count(&self) -> usize {
        self.inner.virtual_pointers.borrow().len()
    }

    /// Advertise `wp_transient_seat_manager_v1` so a client can ask for a
    /// seat of its own. The manager's `create_seat` event is wired in
    /// `backend.rs`'s per-run registration to record the request and fan it
    /// out to [`crate::SeatHandler::transient_seat_requested`], which the
    /// compositor answers with [`Runtime::ready_transient_seat`] or refuses
    /// with [`Runtime::destroy_transient_seat`]. Errors if called twice.
    pub fn create_transient_seat_manager(&self, display: &Display) -> Result<()> {
        if self.inner.transient_seat_manager.borrow().is_some() {
            return Err(Error::Operation(
                "Runtime::create_transient_seat_manager called twice",
            ));
        }
        // SAFETY: `display` is live for the call; the returned manager is owned
        // by the display and destroyed with it, so this crate never frees it.
        let raw = unsafe { sys::wlr_transient_seat_manager_v1_create(display.as_ptr()) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_transient_seat_manager_v1_create"))?;
        *self.inner.transient_seat_manager.borrow_mut() = Some(raw);
        Ok(())
    }

    /// The `wp_transient_seat_manager_v1` manager, once created via
    /// [`Runtime::create_transient_seat_manager`] — read by `backend.rs`'s
    /// `register_toplevel_and_input` to link the `create_seat` listener.
    pub(crate) fn transient_seat_manager_ptr(
        &self,
    ) -> Option<NonNull<sys::wlr_transient_seat_manager_v1>> {
        *self.inner.transient_seat_manager.borrow()
    }

    /// Record a transient-seat request the manager announced, and hand back
    /// its stable [`TransientSeatId`]. Called from `backend.rs`'s
    /// `on_new_transient_seat` with the `data` object the manager's
    /// `create_seat` signal carried (creation = data). The id names the
    /// *pending* request: answering it consumes the entry, so a later
    /// record of the same address mints a strictly new id (the generation
    /// is bumped on every record) and the old id misses — allocator reuse
    /// can never grant a new client's seat to whoever holds the old id.
    /// A record for an address that already has a pending entry replaces
    /// it: at most one generation stands per address, so the replaced id
    /// misses from then on.
    pub(crate) fn record_transient_seat(
        &self,
        ts: NonNull<sys::wlr_transient_seat_v1>,
        watch: Option<crate::backend::Registration>,
    ) -> TransientSeatId {
        let addr = ts.as_ptr() as usize;
        let generation = self.inner.transient_seat_gen.get().wrapping_add(1);
        self.inner.transient_seat_gen.set(generation);
        let mut seats = self.inner.transient_seats.borrow_mut();
        seats.retain(|(a, _), _| *a != addr);
        seats.insert(
            (addr, generation),
            TransientSeatEntry {
                raw: ts,
                _watch: watch,
            },
        );
        TransientSeatId(addr, generation)
    }

    /// The [`TransientSeatId`] for a pending `wlr_transient_seat_v1`
    /// request, or `None` for null, for an unannounced object, and for one
    /// already answered (answering consumes the entry). A re-recorded
    /// address resolves under its *new* generation only — the old id is
    /// gone with its entry. Same miss shape as
    /// [`Runtime::try_virtual_keyboard`].
    ///
    /// # Safety
    ///
    /// `ts` must be null or point at a live `wlr_transient_seat_v1`.
    pub unsafe fn try_transient_seat(
        &self,
        ts: *mut sys::wlr_transient_seat_v1,
    ) -> Option<TransientSeatId> {
        let addr = NonNull::new(ts)?.as_ptr() as usize;
        self.inner
            .transient_seats
            .borrow()
            .keys()
            .find(|(a, _)| *a == addr)
            .map(|&(a, g)| TransientSeatId(a, g))
    }

    /// Answer a pending transient-seat request with this runtime's seat, and
    /// forget the request.
    ///
    /// [`TransientSeatAnswer::Answered`] means the request went out and its
    /// entry was consumed. [`TransientSeatAnswer::Unknown`] means the id
    /// names no pending request — never announced, or already answered —
    /// and nothing changed; the verdict is final, so drop the id rather
    /// than retrying it. [`TransientSeatAnswer::NoSeatYet`] means the
    /// request is still pending but this runtime has no seat to offer (the
    /// compositor answers from `transient_seat_requested` before it ever
    /// called `create_seat`, e.g.); nothing was consumed, so keep the id
    /// and retry after creating the seat.
    ///
    /// A client that a global filter keeps from seeing the seat cannot be told
    /// its name. It is refused, as by
    /// [`destroy_transient_seat`](Runtime::destroy_transient_seat), and that is
    /// [`TransientSeatAnswer::Answered`] too.
    ///
    /// Answering consumes the entry, and the id misses from then on, as it does
    /// once the client has destroyed the request, in a run or between two.
    ///
    /// The seat stays this runtime's. The protocol means a transient seat to go
    /// when the client destroys the object, and wlroots would destroy the seat
    /// it was answered with; this one has other clients, so it is kept, and
    /// [`destroy_seat`](Runtime::destroy_seat) may equally come first.
    pub fn ready_transient_seat(&self, id: TransientSeatId) -> TransientSeatAnswer {
        let raw = {
            let seats = self.inner.transient_seats.borrow();
            let Some(entry) = seats.get(&(id.0, id.1)) else {
                return TransientSeatAnswer::Unknown;
            };
            entry.raw
        };
        let Some(seat) = self.seat_ptr() else {
            return TransientSeatAnswer::NoSeatYet;
        };
        // SAFETY: the request and the seat are live, as below, and so are the
        // object's client and the seat's global.
        let name = unsafe {
            use sys::wayland_sys::ffi_dispatch;
            #[allow(unused_imports)]
            use sys::wayland_sys::server::*;
            let client = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_get_client,
                (*raw.as_ptr()).resource.cast()
            );
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_global_get_name,
                (*seat.as_ptr()).global.cast(),
                client
            )
        };
        // wlroots asserts that it is not.
        if name == 0 {
            self.destroy_transient_seat(id);
            return TransientSeatAnswer::Answered;
        }
        self.inner
            .transient_seats
            .borrow_mut()
            .remove(&(id.0, id.1));
        // SAFETY: `raw` is live, as its entry was there until just now and goes
        // before the request does, and `seat` is live per `seat_ptr`. No borrow
        // is held across the call.
        //
        // wlroots takes the seat over: it destroys it with the client's object,
        // and if the seat goes first it frees the request and leaves the object
        // to dereference null when it goes in turn. Both hang on the two things
        // the call has just set, so they are put back: without a seat wlroots
        // frees the request with its object, and nothing else.
        unsafe {
            let raw = raw.as_ptr();
            sys::wlr_transient_seat_v1_ready(raw, seat.as_ptr());
            (*raw).seat = std::ptr::null_mut();
            let seat_destroy = &raw mut (*raw).WLR_PRIVATE.seat_destroy;
            crate::backend::remove_listener(seat_destroy);
            sys::wayland_sys::server::wl_list_init(&raw mut (*seat_destroy).link);
        }
        TransientSeatAnswer::Answered
    }

    /// Refuse a pending transient-seat request, and forget it. Returns
    /// `false` — changing nothing — for an unknown or already-answered id,
    /// the same miss contract [`Runtime::ready_transient_seat`] reports as
    /// [`TransientSeatAnswer::Unknown`].
    /// Refusing consumes the entry, as answering does.
    pub fn destroy_transient_seat(&self, id: TransientSeatId) -> bool {
        let entry = {
            let mut seats = self.inner.transient_seats.borrow_mut();
            match seats.remove(&(id.0, id.1)) {
                Some(e) => e,
                None => return false,
            }
        };
        // SAFETY: `entry.raw` is live per the table invariant. No borrow
        // held across FFI: the map borrow ended with the block above, so a
        // synchronous `destroy` emission from the deny cannot observe a
        // held borrow.
        unsafe { sys::wlr_transient_seat_v1_deny(entry.raw.as_ptr()) };
        true
    }

    /// Debug accessor: number of pending transient-seat requests.
    #[doc(hidden)]
    pub fn rt_debug_transient_seat_count(&self) -> usize {
        self.inner.transient_seats.borrow().len()
    }

    /// Forget every pending transient-seat request. Called from
    /// `backend.rs`'s manager-destroy listener: the manager's death takes
    /// its objects with it, so any entry naming one would dangle.
    pub(crate) fn clear_transient_seats(&self) {
        self.inner.transient_seats.borrow_mut().clear();
    }

    /// The scene's root tree, for the callbacks in `backend.rs` that insert a
    /// toplevel into it.
    ///
    /// `None` if [`init_graphics`](Runtime::init_graphics) has not run.
    /// Nothing stops a consumer calling
    /// [`create_xdg_shell`](Runtime::create_xdg_shell) without ever calling
    /// `init_graphics` — the two are independent — and `on_new_toplevel` runs
    /// underneath an `extern "C"` frame reached the moment a client connects
    /// and creates a surface, which a consumer's own mistake does not
    /// prevent. So this reports absence rather than panicking, and the
    /// caller drops the announcement instead of aborting the process for it.
    pub(crate) fn scene_ptr(&self) -> Option<NonNull<sys::wlr_scene>> {
        self.inner.graphics.borrow().as_ref().map(|g| g.scene)
    }

    /// The renderer in use, as a **non-owning** view.
    ///
    /// `None` before `init_graphics` has run.
    ///
    /// One that was lent out like this goes on to exist after
    /// [`replace_renderer`](Runtime::replace_renderer) took it out of use, with
    /// all its memory, for the sake of views that are still around. Ask
    /// [`renderer_kind`](Runtime::renderer_kind) if that is all you want to know.
    ///
    /// Borrowed rather than owned, and that is the whole point of the separate
    /// type: this renderer is the runtime's to destroy, so handing out
    /// a [`Renderer`](crate::Renderer) — which destroys what it holds — would
    /// make a double free one `drop` away. A renderer this crate's consumer
    /// owns comes from [`Renderer::autocreate`](crate::Renderer::autocreate)
    /// instead.
    ///
    /// The `&self` borrow is what bounds the view: it cannot outlive the
    /// `Runtime` handle it was taken from, and every clone of that handle names
    /// the same graphics.
    pub fn renderer_ref(&self) -> Option<RendererRef<'_>> {
        let raw = self.inner.graphics.borrow().as_ref().map(|g| g.renderer)?;
        self.inner.renderer_lent.set(true);
        // SAFETY: `retire_renderer` is what would destroy it, and does not once
        // the flag above is set, so it is live for the whole process, which
        // outlives this borrow. The view cannot free it.
        Some(unsafe { RendererRef::from_raw(raw.as_ptr()) })
    }

    /// The allocator in use, as a **non-owning** view. `None` before
    /// [`init_graphics`](Runtime::init_graphics) has run.
    ///
    /// Borrowed, for the same reason [`renderer_ref`](Runtime::renderer_ref) is,
    /// and like that one, once lent out, never freed: after
    /// [`replace_renderer`](Runtime::replace_renderer) both the old allocator and
    /// the old renderer stay in memory.
    pub fn allocator_ref(&self) -> Option<AllocatorRef<'_>> {
        let raw = self.inner.graphics.borrow().as_ref().map(|g| g.allocator)?;
        self.inner.renderer_lent.set(true);
        // SAFETY: as in `renderer_ref`; the flag is for both.
        Some(unsafe { AllocatorRef::from_raw(raw.as_ptr()) })
    }

    /// The renderer in use, for this crate's own calls, which do not keep it.
    pub(crate) fn renderer_ptr(&self) -> Option<NonNull<sys::wlr_renderer>> {
        self.inner.graphics.borrow().as_ref().map(|g| g.renderer)
    }

    /// The scene tree every toplevel's own tree is parented into — see
    /// `Graphics::background_band`'s own doc for the full argument.
    /// `None` before [`init_graphics`](Runtime::init_graphics) has run.
    pub(crate) fn toplevel_band_ptr(&self) -> Option<NonNull<sys::wlr_scene_tree>> {
        self.inner
            .graphics
            .borrow()
            .as_ref()
            .map(|g| g.toplevel_band)
    }

    /// The scene tree `layer`'s own band — `background`/`bottom`/`top`/
    /// `overlay` — a layer surface belongs under. `None` before
    /// [`init_graphics`](Runtime::init_graphics) has run.
    pub(crate) fn layer_band_ptr(&self, layer: Layer) -> Option<NonNull<sys::wlr_scene_tree>> {
        let g = self.inner.graphics.borrow();
        let g = g.as_ref()?;
        Some(match layer {
            Layer::Background => g.background_band,
            Layer::Bottom => g.bottom_band,
            Layer::Top => g.top_band,
            Layer::Overlay => g.overlay_band,
        })
    }

    /// The scene tree `band` names — any of the six bands, including
    /// [`Band::Toplevel`], which [`layer_band_ptr`](Runtime::layer_band_ptr)
    /// cannot express since [`Layer`] has no toplevel variant. `None`
    /// before [`init_graphics`](Runtime::init_graphics) has run.
    pub(crate) fn band_ptr(&self, band: Band) -> Option<NonNull<sys::wlr_scene_tree>> {
        self.inner
            .graphics
            .borrow()
            .as_ref()
            .map(|g| g.band_tree(band))
    }

    /// Record a newly-announced toplevel under `id`, in both the id table and
    /// the tree-to-id reverse lookup.
    pub(crate) fn record_toplevel(
        &self,
        id: ToplevelId,
        raw: NonNull<sys::wlr_xdg_toplevel>,
        tree: NonNull<sys::wlr_scene_tree>,
    ) {
        self.inner
            .toplevels
            .borrow_mut()
            .insert(id, ToplevelEntry { raw, tree });
        self.inner
            .tree_to_toplevel
            .borrow_mut()
            .insert(tree.as_ptr() as usize, id);
    }

    /// Remove `id` from both tables. Called from `on_toplevel_destroy` before
    /// the toplevel is freed.
    pub(crate) fn forget_toplevel(&self, id: ToplevelId) {
        // Every rect `add_rect_in_toplevel` parented into this toplevel's
        // tree dies with that tree: wlroots destroys a scene tree's
        // children recursively when the tree itself is destroyed, which is
        // about to happen (this runs from `on_toplevel_destroy`, before
        // wlroots frees the toplevel and its tree). So these entries are
        // dropped from the table here, without calling
        // `wlr_scene_node_destroy` on any of them — the node is destroyed
        // once, by wlroots, as part of destroying the parent tree; calling
        // it again here would be a double free of memory wlroots has
        // already reclaimed.
        self.inner
            .rects
            .borrow_mut()
            .retain(|_, entry| entry.parent != RectParent::Toplevel(id));
        // Same reasoning, for buffer nodes `add_buffer_in_toplevel` parented
        // into this toplevel's tree — see `BufferEntry`'s own doc.
        self.inner
            .buffers
            .borrow_mut()
            .retain(|_, entry| entry.parent != Some(id));

        let entry = self.inner.toplevels.borrow_mut().remove(&id);
        if let Some(entry) = entry {
            self.inner
                .tree_to_toplevel
                .borrow_mut()
                .remove(&(entry.tree.as_ptr() as usize));
        }

        // The toplevel dying first is one of the two orders a decoration and
        // its toplevel can die in (see `RuntimeInner::decorations`'s own
        // doc); this is the half of that purge owned by the toplevel side.
        // wlroots does free the decoration in this order too — it posts the
        // `orphaned` protocol error and destroys the resource — but only
        // *after* this callback returns and wlroots' own internal
        // `toplevel_destroy` listener on the decoration runs, which is
        // registered after this crate's own (`get_toplevel_decoration` runs
        // after `on_new_toplevel`, and `wl_signal_add` appends), so this
        // crate's purge — of both this table and, at the call site, the
        // session's decoration registrations — is guaranteed to run first.
        // That ordering is what this table entry existing at all depends
        // on: it must be gone before wlroots frees the decoration, not
        // merely before this function returns.
        self.inner.decorations.borrow_mut().remove(&id);
    }

    /// The entry `id` names, with the borrow released before returning — the
    /// caller then re-enters wlroots, which can emit a signal, which can take
    /// this same `RefCell` mutably.
    pub(crate) fn toplevel_entry(&self, id: ToplevelId) -> Option<ToplevelEntry> {
        self.inner.toplevels.borrow().get(&id).copied()
    }

    /// Drop every toplevel this runtime knows of, without touching wlroots.
    ///
    /// Called once, by `backend.rs`'s `run_inner`, when the `run_all` call
    /// that populated these tables returns — on every exit path, including
    /// an early `?` return or a panic (see that call site's own doc for why).
    /// Toplevel ids are only meaningful for the call that announced them:
    /// the per-toplevel destroy listener that would otherwise remove a stale
    /// entry is itself torn down with that call's `Session`, the same rule
    /// already documented for outputs ("outputs announced during one `run`
    /// are not re-announced by the next one"). Without this, a consumer who
    /// kept a `Runtime` clone and drove `EventLoop::dispatch` after `run_all`
    /// returned could see a client destroy its toplevel, then call a by-id
    /// mutator that resolves the now-stale entry and dereferences memory
    /// wlroots already freed.
    ///
    /// Also purges every rect [`Runtime::add_rect_in_toplevel`] parented
    /// into one of these toplevels — mirroring [`forget_toplevel`]'s own
    /// purge, and for the identical reason, just at run granularity instead
    /// of per-toplevel: a `RectId` is only as good as the `ToplevelId` it
    /// was parented under, and that id is going stale in the very next
    /// statement. Without this, a `RectEntry` whose `parent` names a
    /// toplevel this call is about to forget would outlive the run with no
    /// listener left to purge it later — `forget_toplevel`'s own purge only
    /// ever runs while that toplevel's destroy listener is still installed,
    /// which ends here — so if that toplevel's tree is freed afterward
    /// (wlroots frees a toplevel's tree, and every child node in it,
    /// whenever the toplevel itself is eventually destroyed, in this run or
    /// a later one), the row would keep naming a node wlroots has already
    /// destroyed, and [`Runtime::remove_rect`] would call
    /// `wlr_scene_node_destroy` on it a second time.
    pub(crate) fn clear_toplevels(&self) {
        self.inner
            .rects
            .borrow_mut()
            .retain(|_, entry| !matches!(entry.parent, RectParent::Toplevel(_)));
        // Mirrors the rect purge just above, for buffer entries — the
        // identical hazard `RectEntry` closes applies verbatim to
        // `BufferEntry`: a `BufferId` is only as good as the `ToplevelId`
        // it was parented under, and that id is going stale in the very
        // next statement.
        self.inner
            .buffers
            .borrow_mut()
            .retain(|_, entry| entry.parent.is_none());
        self.inner.toplevels.borrow_mut().clear();
        self.inner.tree_to_toplevel.borrow_mut().clear();
        // Mirrors `forget_toplevel`'s own decoration purge, at run
        // granularity instead of per-toplevel — see that method's comment.
        self.inner.decorations.borrow_mut().clear();
    }

    /// Record a newly-announced surface under `id`.
    ///
    /// Called from `backend.rs`'s `install_surface_listeners`, before the
    /// announcement reaches a handler, mirroring
    /// [`record_toplevel`](Runtime::record_toplevel).
    pub(crate) fn record_surface(&self, id: SurfaceId, raw: NonNull<sys::wlr_surface>) {
        self.inner
            .surfaces
            .borrow_mut()
            .insert(id, SurfaceEntry { raw });
    }

    /// Remove `id`'s entry. Called from `backend.rs`'s
    /// `on_surface_destroy_generic` (and its xwayland dissociate path) before
    /// wlroots frees the surface, mirroring
    /// [`forget_toplevel`](Runtime::forget_toplevel).
    pub(crate) fn forget_surface(&self, id: SurfaceId) {
        let gone = self.inner.surfaces.borrow_mut().remove(&id);
        let before = &self.inner.focus_before_popup;
        // Another surface may get its address.
        if gone.is_some_and(|entry| before.get() == Some(entry.raw.as_ptr())) {
            before.set(Some(std::ptr::null_mut()));
        }
    }

    /// This id's recorded raw surface, with the borrow released before
    /// returning — the caller then re-enters wlroots, which can emit a signal,
    /// which can take this same `RefCell` mutably. See
    /// [`toplevel_entry`](Runtime::toplevel_entry)'s own doc for why that
    /// matters.
    pub(crate) fn surface_ptr(&self, id: SurfaceId) -> Option<NonNull<sys::wlr_surface>> {
        self.inner.surfaces.borrow().get(&id).map(|e| e.raw)
    }

    /// Forget the client objects that this runtime names by address and that
    /// only the listeners of a run watch: the active pointer constraint, the
    /// icon of a drag, the text inputs and the input method. A keyboard still
    /// counts, but is not read any more. **Not** the session lock, which has a
    /// watch of its own: to forget one that is alive would let another client
    /// take it over and unlock the session.
    ///
    /// Called by `backend.rs`'s `run_inner` when it returns, on every exit
    /// path, while its `Session` is still there. The event loop can free any of
    /// them before the next run, or in it, as none is announced a second time.
    /// The input method's entries also hold listeners that name the `Session`.
    ///
    /// The input method is let go of as when it loses its seat: its keys are
    /// released, it is deactivated, and it is told that it is `unavailable`,
    /// which leaves its object inert. It would otherwise wait for keys while
    /// the next run lets another client have its place.
    pub(crate) fn forget_run_objects(&self) {
        self.inner.run_takes_locks.set(false);
        self.set_keys_running(false);
        if let Some(constraint) = self.inner.active_constraint.take() {
            // SAFETY: live, as its destroy listener, which is still linked,
            // takes it from the cell first. This may destroy a one-shot one.
            unsafe { sys::wlr_pointer_constraint_v1_send_deactivated(constraint.as_ptr()) };
        }
        let popups = std::mem::take(&mut *self.inner.input_method_popups.borrow_mut());
        for node in popups.into_values().filter_map(|popup| popup.node) {
            self.destroy_node(node);
        }
        crate::backend::release_input_method_keys(self);
        if self.input_method_active()
            && let Some(activation) = ImeActivation::of(self)
        {
            activation.deactivate();
        }
        let input_method = self.inner.input_method.borrow_mut().take();
        if let Some(entry) = input_method {
            let raw = entry.raw;
            // Its listeners first: they are not to hear of what follows.
            drop(entry);
            // SAFETY: live, as its destroy listener, linked until just now,
            // takes the entry out first.
            unsafe { ImeActivation::refuse(raw.as_ptr()) };
        }
        self.inner.text_inputs.borrow_mut().clear();
        *self.inner.drag_icon_tree.borrow_mut() = None;
        for keyboard in self.inner.keyboards.borrow_mut().iter_mut() {
            keyboard.watched = false;
        }
    }

    /// Drop every surface this runtime knows of, without touching wlroots.
    ///
    /// Called once by `backend.rs`'s `run_inner` when the `run_all` call that
    /// populated the table returns, on every exit path — mirroring
    /// [`clear_toplevels`](Runtime::clear_toplevels) exactly, and for the
    /// identical reason: a `SurfaceId` is only meaningful for the call that
    /// announced it, because the per-surface destroy listener that would
    /// remove a stale row is itself torn down with that call's `Session`.
    /// Without this, a consumer who kept a `Runtime` clone could resolve a
    /// stale id and hand wlroots memory it had already freed.
    pub(crate) fn clear_surfaces(&self) {
        self.inner.surfaces.borrow_mut().clear();
    }

    /// The generic handle for `id`, or `None` if no live surface has it.
    ///
    /// The by-id miss every id type in this crate promises: an id held past
    /// its surface's destruction resolves to nothing rather than to a
    /// use-after-free.
    pub fn surface(&self, id: SurfaceId) -> Option<Surface<'_>> {
        let raw = self.surface_ptr(id)?;
        // SAFETY: an entry is removed before wlroots frees the surface, so a
        // present entry names a live one; the borrow above is released before
        // the handle is built. The tearing manager is copied out of its cell
        // (not borrowed across the return) so the handle's tearing accessors
        // can use it without re-borrowing while a handler runs.
        let tearing_manager = self.tearing_control_manager();
        let seat = *self.inner.seat.borrow();
        Some(
            unsafe { Surface::from_raw_with_id(raw.as_ptr(), id) }
                .with_tearing_manager(tearing_manager)
                .with_seat(seat),
        )
    }

    /// The borrowed handle for `id`, or `None` if no live output has it.
    ///
    /// The by-id miss, matching [`surface`](Runtime::surface): an id held past
    /// its output's destruction resolves to nothing. The handle borrows the
    /// runtime for its lifetime and is only meaningful while the run that
    /// announced the output is on the stack.
    pub fn output(&self, id: OutputId) -> Option<Output<'_>> {
        let raw = self.output_ptr(id)?;
        // SAFETY: an entry is removed before wlroots frees the output, so a
        // present entry names a live one; the borrow above is released before
        // the handle is built.
        Some(unsafe { Output::from_raw_with_id(raw.as_ptr(), id) })
    }

    /// The maximum popup nesting this crate will walk.
    ///
    /// wlroots cannot produce a cycle — a popup's parent is fixed when the role
    /// object is created and a client cannot re-parent one — and no real menu
    /// is anywhere near this deep. The cap is not about correctness of the
    /// happy path; it is about the failure mode. Every walk here runs on the
    /// compositor's input path, and an unbounded walk over a corrupted table
    /// would hang the session, which a user cannot distinguish from a freeze. A
    /// bounded walk returns a wrong-but-finite answer instead, and the tests
    /// that forge a cycle pin that it does.
    pub(crate) const MAX_POPUP_DEPTH: usize = 64;

    /// Record a newly-announced popup under `id`.
    ///
    /// Called from `backend.rs`'s `on_new_popup`, before the handler is told,
    /// mirroring [`record_toplevel`](Runtime::record_toplevel).
    pub(crate) fn record_popup(
        &self,
        id: PopupId,
        raw: NonNull<sys::wlr_xdg_popup>,
        tree: NonNull<sys::wlr_scene_tree>,
        parent: PopupParent,
    ) {
        self.inner.popups.borrow_mut().insert(
            id,
            PopupEntry {
                raw,
                tree,
                parent,
                configured: std::cell::Cell::new(false),
            },
        );
    }

    /// Remove `id`'s entry. Called from `on_popup_destroy` before the popup is
    /// freed, mirroring [`forget_toplevel`](Runtime::forget_toplevel).
    ///
    /// **Does not destroy the scene tree**, and must never grow that: a popup's
    /// tree is a child of its parent's, wlroots frees a tree's children
    /// recursively, and this runs while the parent may already be dying. See
    /// [`PopupEntry`]'s own doc.
    ///
    /// Children of this popup are **not** removed here. wlroots destroys a
    /// popup's own children first and emits a `destroy` for each, so each child
    /// removes itself through this same path; sweeping them here would race
    /// that and drop rows a still-pending emission is about to use.
    pub(crate) fn forget_popup(&self, id: PopupId) {
        let gone = self.inner.popups.borrow_mut().remove(&id);
        if let Some(entry) = gone {
            let mut with_grab = self.inner.popups_with_grab.borrow_mut();
            with_grab.remove(&entry.raw);
        }
    }

    /// This id's recorded raw popup, with the borrow released before returning
    /// — see [`toplevel_entry`](Runtime::toplevel_entry)'s own doc for why that
    /// is not optional.
    pub(crate) fn popup_raw(&self, id: PopupId) -> Option<NonNull<sys::wlr_xdg_popup>> {
        self.inner.popups.borrow().get(&id).map(|e| e.raw)
    }

    /// This id's recorded scene subtree, as [`popup_raw`](Runtime::popup_raw).
    pub(crate) fn popup_tree(&self, id: PopupId) -> Option<NonNull<sys::wlr_scene_tree>> {
        self.inner.popups.borrow().get(&id).map(|e| e.tree)
    }

    /// Mark this popup as having been configured at least once.
    pub(crate) fn mark_popup_configured(&self, id: PopupId) {
        if let Some(entry) = self.inner.popups.borrow().get(&id) {
            entry.configured.set(true);
        }
    }

    /// Drop every popup this runtime knows of, without touching wlroots.
    ///
    /// Called once by `backend.rs`'s `run_inner` when the `run_all` call that
    /// populated the table returns, on every exit path — mirroring
    /// [`clear_toplevels`](Runtime::clear_toplevels) exactly, and for the
    /// identical reason: a popup id is only meaningful for the call that
    /// announced it, because the per-popup destroy listener that would remove a
    /// stale row is itself torn down with that call's `Session`. Without this, a
    /// consumer who kept a `Runtime` clone could resolve a stale id and hand
    /// wlroots memory it had already freed.
    ///
    /// The grab of one that is left is over with the run, and ends in the next.
    pub(crate) fn clear_popups(&self) {
        self.inner.popups.borrow_mut().clear();
        self.inner.popups_with_grab.borrow_mut().clear();
    }

    /// Borrow the popup `id` names, for as long as the borrow lasts.
    ///
    /// `None` once the popup is gone — the by-id miss every id type in this
    /// crate promises.
    pub fn popup(&self, id: PopupId) -> Option<Popup<'_>> {
        let (raw, parent) = {
            let popups = self.inner.popups.borrow();
            let entry = popups.get(&id)?;
            (entry.raw, entry.parent)
        };
        // SAFETY: an entry is removed by `on_popup_destroy`, which wlroots runs
        // before it frees the popup, so a present entry names a live one. The
        // borrow above is released before the handle is built, because the
        // caller will re-enter wlroots, which can emit a signal, which can take
        // the same `RefCell` mutably.
        Some(unsafe { Popup::from_raw_with_id(raw.as_ptr(), id, parent) })
    }

    /// What this popup hangs off, or `None` if it is gone.
    pub fn popup_parent(&self, id: PopupId) -> Option<PopupParent> {
        self.inner.popups.borrow().get(&id).map(|e| e.parent)
    }

    /// The **direct** children of `parent`, in creation order.
    ///
    /// Creation order is the z-order tiebreak among siblings, so this is the
    /// order a compositor's own popup stack should record them in.
    pub fn popups_of(&self, parent: PopupParent) -> Vec<PopupId> {
        let popups = self.inner.popups.borrow();
        let mut out: Vec<PopupId> = popups
            .iter()
            .filter(|(_, entry)| entry.parent == parent)
            .map(|(id, _)| *id)
            .collect();
        // The table is a `HashMap`, so iteration order is arbitrary; ids come
        // from a monotonic counter, so sorting by the id *is* sorting by
        // creation order. This is the one place in the crate that orders ids,
        // and it does so through the raw `u64` rather than an `Ord` impl on
        // `PopupId` precisely so the public type keeps promising nothing about
        // ordering (see `ToplevelId`'s own doc).
        out.sort_unstable_by_key(|id| id.0);
        out
    }

    /// Every popup in the subtree under `parent`, parents before their own
    /// children, deepest last.
    ///
    /// Breadth-first over [`popups_of`](Runtime::popups_of), capped at
    /// `Runtime::MAX_POPUP_DEPTH` levels (private, so not linked here) and
    /// de-duplicated,
    /// so a corrupted table yields a finite list with no id twice rather than a
    /// hang or a double destroy. Reverse this for the order xdg-shell requires
    /// popups to be destroyed in.
    pub fn popup_chain(&self, parent: PopupParent) -> Vec<PopupId> {
        let mut out: Vec<PopupId> = Vec::new();
        let mut frontier = vec![parent];
        for _ in 0..Self::MAX_POPUP_DEPTH {
            if frontier.is_empty() {
                break;
            }
            let mut next = Vec::new();
            for p in frontier.drain(..) {
                for child in self.popups_of(p) {
                    if out.contains(&child) {
                        continue;
                    }
                    out.push(child);
                    next.push(PopupParent::Popup(child));
                }
            }
            frontier = next;
        }
        out
    }

    /// Place `id` inside `constraint` and answer its configure.
    ///
    /// Two wlroots calls in sequence — `wlr_xdg_popup_unconstrain_from_box`,
    /// which rewrites `scheduled.geometry` from the client's rules, then
    /// `wlr_xdg_surface_schedule_configure`, which is the only way to actually
    /// send it. There is no `wlr_xdg_popup_set_size`/`_configure`; this pair is
    /// the whole placement API.
    ///
    /// **`constraint` is in the root toplevel/layer parent surface's coordinate
    /// system**, not layout or output space. wlroots' own header says so, and
    /// getting it wrong places every popup at an offset rather than failing
    /// loudly. The compositor is what translates its output's usable area into
    /// that space.
    ///
    /// `false` when the popup is gone, or when its surface is not yet
    /// `initialized`.
    ///
    /// The C function `wlr_xdg_popup_unconstrain_from_box` reaches into
    /// `wlr_xdg_surface_schedule_configure` **itself**, unconditionally, with
    /// no guard of its own; that function asserts `surface->initialized` and
    /// this distribution ships wlroots **without `NDEBUG`**, so on an
    /// uninitialized surface it `abort()`s the process. It is not the "costs
    /// nothing, touches no wire" no-op an earlier draft of this method assumed.
    /// Both [`Popup::unconstrain`](crate::Popup::unconstrain) and
    /// [`Popup::send_configure`](crate::Popup::send_configure) therefore carry
    /// the `initialized` guard, and this method checks it a third time so it
    /// can report `false` instead of silently doing nothing. A real popup
    /// announced over the wire has the flag set well before a caller could
    /// reach this method from a live event, so nothing a compositor does with
    /// an already-mapped popup changes; it is this crate's own scratch
    /// fixtures — and any other caller reaching for `configure_popup` a tick
    /// too early — that this turns away instead of aborting.
    pub fn configure_popup(&self, id: PopupId, constraint: &Box2D) -> bool {
        // SAFETY: `raw` names a live `wlr_xdg_popup` (see `popup_raw`'s own
        // doc); `base` is only compared against null and, if non-null, only
        // has its plain `bool` field read — no call into wlroots yet.
        let initialized = match self.popup_raw(id) {
            Some(raw) => unsafe {
                let base = (*raw.as_ptr()).base;
                !base.is_null() && (*base).initialized
            },
            None => return false,
        };
        if !initialized {
            return false;
        }
        let Some(popup) = self.popup(id) else {
            return false;
        };
        popup.unconstrain(constraint);
        if popup.send_configure() == 0 {
            return false;
        }
        self.mark_popup_configured(id);
        true
    }

    /// This popup's position in its **parent surface's** coordinates, or `None`
    /// if it is gone. See [`Popup::position`].
    pub fn popup_position(&self, id: PopupId) -> Option<(f64, f64)> {
        Some(self.popup(id)?.position())
    }

    /// Destroy `id` and every popup under it, **deepest first**, and report how
    /// many were destroyed.
    ///
    /// Deepest-first is not a preference: `xdg_popup.destroy` on a popup that
    /// still has live children is a protocol error, and wlroots enforces it.
    ///
    /// Each destroy sends `xdg_popup.popup_done` and makes the resource inert;
    /// wlroots emits `events.destroy` from inside the call, which runs
    /// `on_popup_destroy`, which is what actually removes the row. Nothing here
    /// touches a scene tree.
    pub fn dismiss_popup(&self, id: PopupId) -> usize {
        // `id` goes at the *front*, not the back: `popup_chain` is
        // shallow-first over the descendants only, so the whole subtree
        // shallow-first is `[id]` followed by that chain. Pushing `id` last
        // and reversing would have put `id` first in the destroy order —
        // parent before children, the protocol error this method exists to
        // avoid — and it would under-count, because destroying the parent
        // sweeps every descendant row before the loop reaches it. Caught by
        // `icedtea`'s `compositor/tests/popups.rs`
        // `destroying_a_parent_destroys_its_popup_chain_without_a_double_free`,
        // which is the only place a real chain can be built.
        let mut order = vec![id];
        order.extend(self.popup_chain(PopupParent::Popup(id)));
        let mut destroyed = 0;
        // Reversed: `order` is shallow-first, and destroying a parent
        // before its children is the protocol error above.
        for victim in order.into_iter().rev() {
            let Some(popup) = self.popup(victim) else {
                // Already gone — wlroots destroys a popup's children with it,
                // so a deeper row may have been swept by an earlier iteration's
                // own destroy emission. A miss here is expected, not an error.
                continue;
            };
            popup.destroy();
            destroyed += 1;
        }
        destroyed
    }

    /// Destroy every popup hanging off `parent`, chains and all, deepest first.
    /// Returns how many were destroyed.
    ///
    /// This is what a compositor calls when the window or layer surface a menu
    /// belongs to goes away, and what P2's "a click outside dismisses the whole
    /// chain" path falls back to for **non-grabbing** popups (a grabbing chain
    /// is wlroots' own to dismiss — see [`Popup::grab_requested`]).
    pub fn dismiss_popups_of(&self, parent: PopupParent) -> usize {
        let mut destroyed = 0;
        for child in self.popups_of(parent) {
            destroyed += self.dismiss_popup(child);
        }
        destroyed
    }

    /// `(*popup).seat != NULL` — whether this popup's client sent
    /// `xdg_popup.grab`.
    ///
    /// `false` for an unknown id. See [`Popup::grab_requested`], and this
    /// crate's `popup` module doc, for what a `true` means the compositor must
    /// **not** do.
    pub fn popup_is_grabbing(&self, id: PopupId) -> bool {
        self.popup(id).is_some_and(|p| p.grab_requested())
    }

    /// Whether the grab that popup `id` asked for with `xdg_popup.grab` was let
    /// have, and is not over. `false` for an unknown id.
    ///
    /// Unlike [`popup_is_grabbing`](Runtime::popup_is_grabbing), which tells
    /// whether it asked.
    pub fn popup_has_grab(&self, id: PopupId) -> bool {
        let grab = self.seat_ptr().and_then(|seat| self.popup_grab(seat));
        let (Some(grab), Some(raw)) = (grab, self.popup_raw(id)) else {
            return false;
        };
        // SAFETY: the grab was just found on the live shell.
        let popups = unsafe { self.popups_on_grab(grab) };
        popups.iter().any(|popup| popup.raw == raw && !popup.over)
    }

    /// Whether *some* explicit seat grab is in force right now —
    /// `wlr_seat_pointer_has_grab(seat) || wlr_seat_keyboard_has_grab(seat)`.
    ///
    /// An xdg-popup grab is one; a drag-and-drop grab is another. This is the
    /// single fact a compositor's focus synchronisation needs: while it is
    /// `true`, wlroots is routing pointer, keyboard and touch itself and will
    /// dismiss the popup chain on a press outside it, and the keyboard focus
    /// stays where it is whatever the `focus_*` methods ask for —
    /// [`focus_popup_keyboard`](Runtime::focus_popup_keyboard) excepted.
    ///
    /// `false` with no seat: this is called from focus paths that run before
    /// [`create_seat`](Runtime::create_seat) has, and answering "no grab" there
    /// is both true and safe.
    pub fn seat_has_explicit_grab(&self) -> bool {
        let seat = *self.inner.seat.borrow();
        let Some(seat) = seat else {
            return false;
        };
        // SAFETY: `seat` is this runtime's own `wlr_seat`, created by
        // `create_seat` and live for as long as the runtime; both predicates
        // only read `seat->{pointer,keyboard}_state.grab`.
        unsafe {
            sys::wlr_seat_pointer_has_grab(seat.as_ptr())
                || sys::wlr_seat_keyboard_has_grab(seat.as_ptr())
        }
    }

    /// Record a newly-announced output's raw pointer under `id`.
    ///
    /// Called from `backend.rs`'s `on_new_output`, before the handler is
    /// told, mirroring [`record_toplevel`](Runtime::record_toplevel).
    pub(crate) fn record_output(&self, id: OutputId, raw: NonNull<sys::wlr_output>) {
        self.inner.outputs.borrow_mut().insert(id, raw);
    }

    /// Count `raw` among the outputs that a session lock waits for, until the
    /// first of `watch` fires, the runtime's own listeners on its `destroy`, its
    /// `commit` and its `present`.
    pub(crate) fn record_known_output(
        &self,
        raw: NonNull<sys::wlr_output>,
        watch: [crate::backend::Registration; 3],
    ) {
        let known = KnownOutput {
            watch,
            frame: std::cell::Cell::new(LockedFrame::Missing),
            retry: std::cell::OnceCell::new(),
        };
        self.inner.known_outputs.borrow_mut().insert(raw, known);
    }

    /// Debug accessor: the live outputs that were announced to this runtime.
    #[doc(hidden)]
    pub fn rt_debug_known_outputs(&self) -> Vec<*mut sys::wlr_output> {
        let known = self.inner.known_outputs.borrow();
        known.keys().map(|output| output.as_ptr()).collect()
    }

    /// Debug accessor: whether the locker was told that the session is locked.
    #[doc(hidden)]
    pub fn rt_debug_locked_sent(&self) -> bool {
        self.inner.session_locked_sent.get()
    }

    /// Remove `id` from the output table. Called from `on_output_destroy`
    /// before the output is freed, mirroring
    /// [`forget_toplevel`](Runtime::forget_toplevel).
    ///
    /// Also nulls this output's raw pointer out of any layer surface still
    /// holding it. [`set_layer_surface_output`](Runtime::set_layer_surface_output)
    /// plants the `*mut wlr_output` directly in the role object's `output`
    /// field, and wlroots never clears it when the output dies; without this
    /// purge, [`LayerSurface::output_id`](crate::LayerSurface::output_id)
    /// would dereference a freed output after a hotplug removal (it reads
    /// `(*output).addons`). This is the single choke point on the destroy
    /// path — `on_output_destroy` always runs it, and nothing else calls
    /// `forget_output` — so nulling here covers every layer surface that
    /// could name the dying output. Sway and the tinywl derivatives null
    /// `layer_surface->output` on output destroy for the identical reason.
    pub(crate) fn forget_output(&self, id: OutputId) {
        // Take the pointer out of the table by the same `remove` that forgets
        // the id, so the comparison below uses the exact `*mut wlr_output`
        // identity `set_layer_surface_output` planted (both come from this
        // `outputs` table). `remove` returns the entry, so no second lookup.
        self.inner.out_of_layout.borrow_mut().remove(&id);
        let dying = self.inner.outputs.borrow_mut().remove(&id);
        if let Some(dying) = dying {
            let dying = dying.as_ptr();
            // Distinct `RefCell` from `outputs` (whose borrow above has already
            // been released by the time this borrow is taken), so no borrow
            // conflict. `values()` reads each entry's `raw` without mutating
            // the table.
            for entry in self.inner.layer_surfaces.borrow().values() {
                let ls = entry.raw.as_ptr();
                // SAFETY: a present `layer_surfaces` entry names a live layer
                // surface — its destroy callback removes the entry before
                // wlroots frees it, the same invariant
                // `set_layer_surface_output` relies on — so `ls` is a valid,
                // dereferenceable `*mut wlr_layer_surface_v1` for this call.
                // `output` is a plain `*mut wlr_output` field; writing null to
                // it is a raw-field assignment, not a call into wlroots, so
                // there is no reentrancy hazard.
                unsafe {
                    if (*ls).output == dying {
                        (*ls).output = std::ptr::null_mut();
                    }
                }
            }
        }
    }

    /// This id's recorded raw output, with the borrow released before
    /// returning — see [`toplevel_entry`](Runtime::toplevel_entry)'s own
    /// doc for why.
    pub(crate) fn output_ptr(&self, id: OutputId) -> Option<NonNull<sys::wlr_output>> {
        self.inner.outputs.borrow().get(&id).copied()
    }

    /// Drop every output this runtime knows of, without touching wlroots.
    ///
    /// Called once, by `backend.rs`'s `run_inner`, when the `run_all` call
    /// that populated this table returns — the exact rule
    /// [`clear_toplevels`](Runtime::clear_toplevels) documents for
    /// toplevels, and for the identical reason: an `OutputId` is only
    /// meaningful for the call that announced it, because the per-output
    /// destroy listener that would otherwise remove a stale entry is torn
    /// down with that call's `Session`.
    pub(crate) fn clear_outputs(&self) {
        self.inner.out_of_layout.borrow_mut().clear();
        self.inner.outputs.borrow_mut().clear();
    }

    /// Record a newly-announced decoration under the id of the toplevel it
    /// was created for.
    pub(crate) fn record_decoration(
        &self,
        id: ToplevelId,
        raw: NonNull<sys::wlr_xdg_toplevel_decoration_v1>,
    ) {
        self.inner.decorations.borrow_mut().insert(
            id,
            DecorationEntry {
                raw,
                mode_set_this_dispatch: std::cell::Cell::new(false),
                staged: std::cell::Cell::new(None),
                answered: std::cell::Cell::new(false),
            },
        );
    }

    /// Remove `id`'s decoration entry. Called from `on_toplevel_decoration_destroy`
    /// before the decoration is freed — the other half of the two-sided
    /// purge `RuntimeInner::decorations` documents.
    pub(crate) fn forget_decoration(&self, id: ToplevelId) {
        self.inner.decorations.borrow_mut().remove(&id);
    }

    /// The decoration `id`'s toplevel names, with the table borrow released
    /// before returning — the same "copy the pointer, drop the borrow"
    /// discipline every other by-id lookup here follows.
    pub(crate) fn decoration_ptr(
        &self,
        id: ToplevelId,
    ) -> Option<NonNull<sys::wlr_xdg_toplevel_decoration_v1>> {
        self.inner.decorations.borrow().get(&id).map(|e| e.raw)
    }

    /// The decoration mode currently **applied** to this toplevel's
    /// decoration — `wlr_xdg_toplevel_decoration_v1_state.mode`, copied out.
    ///
    /// This is the mode the client has acked, not the one last configured; for
    /// the in-flight answer use
    /// [`decoration_configure`](Runtime::decoration_configure). `None` when
    /// the id is unknown or stale, or names a toplevel with no decoration.
    #[must_use]
    pub fn decoration_state(&self, id: ToplevelId) -> Option<DecorationMode> {
        let raw = self.decoration_ptr(id)?;
        // SAFETY: a present entry names a live decoration — it is removed
        // before wlroots frees it — and `current` is a plain embedded
        // `wlr_xdg_toplevel_decoration_v1_state`.
        let state: &sys::wlr_xdg_toplevel_decoration_v1_state = unsafe { &(*raw.as_ptr()).current };
        DecorationMode::from_raw(state.mode.0)
    }

    /// The decoration mode queued in the **next** configure for this
    /// toplevel's decoration, read from the head of wlroots' configure list.
    ///
    /// `None` conflates two cases: nothing is queued (the common case between
    /// configures) or the id names no decoration. An empty queue on a live id
    /// and a stale id read identically here — there is no logging facade in
    /// this crate to tell them apart, and a richer return would cost every
    /// caller ergonomics for a diagnostic. To tell them apart, pair this with
    /// [`decoration_state`](Runtime::decoration_state): `Some` there means the
    /// id is live, so a `None` here means "nothing queued". The record's
    /// `link` is its first field, so the list node *is* the record pointer;
    /// see [`DecorationMode`] for the wire values.
    #[must_use]
    pub fn decoration_configure(&self, id: ToplevelId) -> Option<DecorationMode> {
        let raw = self.decoration_ptr(id)?;
        // SAFETY: a present entry names a live decoration; its `configure_list`
        // is a wlroots-initialised circular `wl_list`, and any queued
        // `configure` node is a live `wlr_xdg_toplevel_decoration_v1_configure`
        // whose `link` field is at offset 0, so the node pointer and the
        // record pointer coincide.
        unsafe {
            let list = &(*raw.as_ptr()).configure_list;
            let head = list as *const sys::wl_list as *mut sys::wl_list;
            if list.next == head {
                return None;
            }
            let record = list
                .next
                .cast::<sys::wlr_xdg_toplevel_decoration_v1_configure>();
            DecorationMode::from_raw((*record).mode.0)
        }
    }

    /// Clear the "a mode was set for the request currently in flight" flag
    /// on `id`'s decoration, if it has one. Called right before this
    /// toplevel's `request_mode` event is delivered — see
    /// [`DecorationEntry`](crate::decoration::DecorationEntry)'s own doc for
    /// the full mechanism this is one half of.
    pub(crate) fn clear_decoration_dispatch_flag(&self, id: ToplevelId) {
        if let Some(entry) = self.inner.decorations.borrow().get(&id) {
            entry.mode_set_this_dispatch.set(false);
        }
    }

    /// Whether [`Runtime::set_decoration_mode`] has already answered the
    /// request currently in flight for `id`. `false` for an id with no
    /// decoration, which is the correct answer for "nothing has set a mode
    /// on it" whether that is because none was requested or because the
    /// decoration is gone.
    pub(crate) fn decoration_dispatch_flag(&self, id: ToplevelId) -> bool {
        self.inner
            .decorations
            .borrow()
            .get(&id)
            .map(|e| e.mode_set_this_dispatch.get())
            .unwrap_or(false)
    }

    /// Take (and clear) the mode staged for `id`'s decoration by a
    /// [`Runtime::set_decoration_mode`] call that landed before the surface
    /// was initialized. `None` if nothing is staged — no decoration, or
    /// every staged decision has already been flushed. Called by
    /// `backend.rs`'s `on_surface_commit` at the toplevel's initial commit;
    /// see [`DecorationEntry`](crate::decoration::DecorationEntry)'s own doc
    /// for the full mechanism.
    pub(crate) fn take_staged_decoration_mode(&self, id: ToplevelId) -> Option<DecorationMode> {
        self.inner
            .decorations
            .borrow()
            .get(&id)
            .and_then(|e| e.staged.take())
    }

    /// Whether `id`'s decoration has ever been given a mode — staged or
    /// sent, by the handler or by the dispatch layer's own default — since
    /// it was created.
    ///
    /// This is the guard on both synthetic "the client never asked" paths
    /// (`on_surface_commit`'s initial-commit block and
    /// `on_new_toplevel_decoration`'s late-creation block). `false` for an
    /// id with no decoration, which correctly stops either path from
    /// emitting for a toplevel that has nothing to answer — both check for
    /// a decoration's existence separately.
    ///
    /// See [`DecorationEntry::answered`](crate::decoration::DecorationEntry)
    /// for why this exists rather than reusing `staged`/`mode_set_this_dispatch`.
    pub(crate) fn decoration_answered(&self, id: ToplevelId) -> bool {
        self.inner
            .decorations
            .borrow()
            .get(&id)
            .map(|e| e.answered.get())
            .unwrap_or(false)
    }

    /// Whether `id` has a decoration, and if so, the client's current
    /// stated preference for it — read fresh from
    /// `wlr_xdg_toplevel_decoration_v1::requested_mode` through
    /// [`crate::decoration::client_side_preference`], not cached, since the
    /// only caller (`on_surface_commit`'s "nothing has ever asked for this
    /// decoration" path) wants whatever is true *now*.
    pub(crate) fn decoration_requested_preference(
        &self,
        id: ToplevelId,
    ) -> Option<Option<DecorationMode>> {
        let raw = self.decoration_ptr(id)?;
        // SAFETY: a present `decorations` entry names a decoration still
        // linked into the table — removed synchronously, before wlroots
        // frees it, by whichever of `forget_decoration`/`forget_toplevel`
        // runs first (see `RuntimeInner::decorations`'s own doc) — so `raw`
        // is live.
        let requested = unsafe { (*raw.as_ptr()).requested_mode };
        Some(crate::decoration::requested_preference(requested))
    }

    /// Stage a size on the toplevel's next configure, in **content**
    /// (client-owned) pixels.
    ///
    /// Staged, not sent: wlroots coalesces every state change made in one
    /// event-loop turn into a single configure, so setting a size, an
    /// activation and a maximized flag in the same handler produces one
    /// configure carrying all three rather than three configures.
    ///
    /// `None` if this runtime has no live toplevel with that id. **A
    /// `ToplevelId` is only good for the [`Backend::run_all`](crate::Backend::run_all)
    /// call that announced it** — every mutator on this page shares that
    /// rule. The table this and every sibling mutator below reads is cleared
    /// when that call returns, the same way an [`OutputId`](crate::OutputId)
    /// stops resolving to anything once its announcing `run` has returned,
    /// so an id kept past that point — even one whose client is still
    /// connected — reports `None` here rather than resolving to a stale
    /// pointer.
    ///
    /// A negative `width` or `height` returns `None` without calling into
    /// wlroots: `wlr_xdg_toplevel_set_size` asserts
    /// `width >= 0 && height >= 0`, and this distribution ships wlroots
    /// **without `NDEBUG`**, so the assert is a process abort rather than a
    /// no-op. [`set_toplevel_bounds`](Runtime::set_toplevel_bounds) uses the
    /// same shared extent guard.
    ///
    /// **Refused while the toplevel cannot be configured**: before the
    /// client's first commit, and from an unmap until it commits again. It
    /// returns `None` and stages nothing, so the state has to be set again
    /// later; [`initial_commit`](crate::ToplevelHandler::initial_commit) is
    /// the first point at which it can be, both times. wlroots asserts the
    /// surface is initialized when it schedules the configure, which every
    /// `set_toplevel_*` state setter does, so all of them share this rule.
    ///
    /// The refusal starts when wlroots has finished the unmap, which is after
    /// [`unmapped`](crate::ToplevelHandler::unmapped) runs: there a setter
    /// still stages and returns `Some`, and the configure it scheduled is
    /// cancelled. What was staged, there or at any time before, outlives the
    /// unmap and goes out with the first configure after the client commits
    /// again. So a window unmapped while maximized is asked to be maximized
    /// when it comes back, although the client's own requests were forgotten.
    /// To start it afresh, set each state again from `initial_commit`, which
    /// is in time for that configure.
    ///
    /// `None` causes, in check order: (1) a negative `width` or `height`
    /// (bad extent); (2) an unknown or stale id; (3) a toplevel that cannot
    /// be configured yet. No shell-version guard applies to sizing — every
    /// xdg-shell version carries it.
    pub fn set_toplevel_size(&self, id: ToplevelId, width: i32, height: i32) -> Option<()> {
        self.with_live_toplevel(id, None, Some((width, height)), |raw| {
            // SAFETY: an entry is removed by the destroy callback, which wlroots
            // runs before it frees the toplevel, so a present entry names a live
            // one. `with_live_toplevel` checked `initialized`, which the
            // configure this schedules asserts.
            unsafe { sys::wlr_xdg_toplevel_set_size(raw.as_ptr(), width, height) };
        })
    }

    /// Stage the `activated` state — the one a client renders its own title
    /// bar and focus ring from. `None` for an unknown or stale id, or a
    /// toplevel that cannot be configured yet; see `set_toplevel_size`'s doc.
    /// No shell-version or extent guard applies to this state.
    pub fn set_toplevel_activated(&self, id: ToplevelId, activated: bool) -> Option<()> {
        self.with_live_toplevel(id, None, None, |raw| {
            // SAFETY: as for `set_toplevel_size`.
            unsafe { sys::wlr_xdg_toplevel_set_activated(raw.as_ptr(), activated) };
        })
    }

    /// Stage the `maximized` state. `None` for an unknown or stale id, or a
    /// toplevel that cannot be configured yet; see `set_toplevel_size`'s doc.
    /// No shell-version or extent guard applies to this state.
    pub fn set_toplevel_maximized(&self, id: ToplevelId, maximized: bool) -> Option<()> {
        self.with_live_toplevel(id, None, None, |raw| {
            // SAFETY: as above.
            unsafe { sys::wlr_xdg_toplevel_set_maximized(raw.as_ptr(), maximized) };
        })
    }

    /// Stage the `fullscreen` state. `None` for an unknown or stale id, or a
    /// toplevel that cannot be configured yet; see `set_toplevel_size`'s doc.
    /// No shell-version or extent guard applies to this state.
    pub fn set_toplevel_fullscreen(&self, id: ToplevelId, fullscreen: bool) -> Option<()> {
        self.with_live_toplevel(id, None, None, |raw| {
            // SAFETY: as above.
            unsafe { sys::wlr_xdg_toplevel_set_fullscreen(raw.as_ptr(), fullscreen) };
        })
    }

    /// Stage a recommended **bounds** for the client's window geometry.
    ///
    /// A hint, not a size: the client is free to exceed it, and the compositor
    /// reads the client's own size back through
    /// [`Toplevel::current_size`](crate::Toplevel::current_size). `(0, 0)`
    /// clears the bounds.
    ///
    /// Requires xdg-shell version >= 4
    /// (`XDG_TOPLEVEL_CONFIGURE_BOUNDS_SINCE_VERSION`); `None` if the shell
    /// was created older. A negative extent also returns `None` — wlroots
    /// asserts `width >= 0 && height >= 0` here too. `None` for an unknown or
    /// stale id as well; see `set_toplevel_size`'s doc.
    ///
    /// `None` causes, in check order: (1) a shell older than version 4
    /// (old shell); (2) a negative extent; (3) an unknown or stale id; (4) a
    /// toplevel that cannot be configured yet.
    pub fn set_toplevel_bounds(&self, id: ToplevelId, width: i32, height: i32) -> Option<()> {
        self.with_live_toplevel(id, Some(4), Some((width, height)), |raw| {
            // SAFETY: as for `set_toplevel_size`.
            unsafe { sys::wlr_xdg_toplevel_set_bounds(raw.as_ptr(), width, height) };
        })
    }

    /// Stage which edges the client should treat as **constrained** — not
    /// resizable from. `constrained_edges` is encoded through
    /// [`Edges`](crate::Edges), whose four booleans map to wlroots'
    /// `wlr_edges` bits.
    ///
    /// Requires xdg-shell version >= 7
    /// (`XDG_TOPLEVEL_STATE_CONSTRAINED_LEFT_SINCE_VERSION`); `None` if the
    /// shell was created older, rather than reaching wlroots' own assert and
    /// aborting. `None` for an unknown or stale id as well; see
    /// `set_toplevel_size`'s doc.
    ///
    /// `None` causes, in check order: (1) a shell older than version 7
    /// (old shell); (2) an unknown or stale id; (3) a toplevel that cannot
    /// be configured yet. No extent guard applies to this state.
    pub fn set_toplevel_constrained(&self, id: ToplevelId, constrained_edges: Edges) -> Option<()> {
        self.with_live_toplevel(id, Some(7), None, |raw| {
            // SAFETY: as for `set_toplevel_size`, and the version guard above
            // discharged wlroots' other assert.
            unsafe {
                sys::wlr_xdg_toplevel_set_constrained(raw.as_ptr(), constrained_edges.to_xdg())
            };
        })
    }

    /// Stage which edges of the client sit in a tiled layout. Same
    /// [`Edges`] encoding and `None` contract as
    /// [`set_toplevel_constrained`](Runtime::set_toplevel_constrained).
    ///
    /// Requires xdg-shell version >= 2
    /// (`XDG_TOPLEVEL_STATE_TILED_LEFT_SINCE_VERSION`); `None` if the shell
    /// was created older. (Verified against the shipped wlroots binary, whose
    /// `wlr_xdg_toplevel_set_tiled` compares `shell->version` against 2 — not
    /// the 6 that the sibling suspended state needs.)
    ///
    /// `None` causes, in check order: (1) a shell older than version 2
    /// (old shell); (2) an unknown or stale id; (3) a toplevel that cannot
    /// be configured yet. No extent guard applies to this state.
    pub fn set_toplevel_tiled(&self, id: ToplevelId, tiled_edges: Edges) -> Option<()> {
        self.with_live_toplevel(id, Some(2), None, |raw| {
            // SAFETY: as for `set_toplevel_size`, and the version guard above
            // discharged wlroots' other assert.
            unsafe { sys::wlr_xdg_toplevel_set_tiled(raw.as_ptr(), tiled_edges.to_xdg()) };
        })
    }

    /// Stage whether the client is being interactively resized. `None` for an
    /// unknown or stale id, or a toplevel that cannot be configured yet; see
    /// `set_toplevel_size`'s doc. No shell-version or extent guard applies to
    /// this state.
    pub fn set_toplevel_resizing(&self, id: ToplevelId, resizing: bool) -> Option<()> {
        self.with_live_toplevel(id, None, None, |raw| {
            // SAFETY: as for `set_toplevel_size`.
            unsafe { sys::wlr_xdg_toplevel_set_resizing(raw.as_ptr(), resizing) };
        })
    }

    /// Stage whether the client is suspended (kept out of view).
    ///
    /// Requires xdg-shell version >= 6
    /// (`XDG_TOPLEVEL_STATE_SUSPENDED_SINCE_VERSION`); `None` if the shell was
    /// created older, rather than reaching wlroots' own assert and aborting.
    /// `None` for an unknown or stale id as well; see `set_toplevel_size`'s
    /// doc.
    ///
    /// `None` causes, in check order: (1) a shell older than version 6
    /// (old shell); (2) an unknown or stale id; (3) a toplevel that cannot
    /// be configured yet. No extent guard applies to this state.
    pub fn set_toplevel_suspended(&self, id: ToplevelId, suspended: bool) -> Option<()> {
        self.with_live_toplevel(id, Some(6), None, |raw| {
            // SAFETY: as for `set_toplevel_size`, and the version guard above
            // discharged wlroots' other assert.
            unsafe { sys::wlr_xdg_toplevel_set_suspended(raw.as_ptr(), suspended) };
        })
    }

    /// Stage the window-manager capabilities the compositor advertises to the
    /// client — whether it can show a window menu, maximize, fullscreen or
    /// minimize.
    ///
    /// Requires xdg-shell version >= 5
    /// (`XDG_TOPLEVEL_WM_CAPABILITIES_SINCE_VERSION`); `None` if the shell was
    /// created older, rather than reaching wlroots' own assert and aborting.
    /// `None` for an unknown or stale id as well; see `set_toplevel_size`'s
    /// doc.
    ///
    /// `None` causes, in check order: (1) a shell older than version 5
    /// (old shell); (2) an unknown or stale id; (3) a toplevel that cannot
    /// be configured yet. No extent guard applies to this state.
    pub fn set_toplevel_wm_capabilities(&self, id: ToplevelId, caps: WmCapabilities) -> Option<()> {
        self.with_live_toplevel(id, Some(5), None, |raw| {
            // SAFETY: as for `set_toplevel_size`, and the version guard above
            // discharged wlroots' other assert.
            unsafe { sys::wlr_xdg_toplevel_set_wm_capabilities(raw.as_ptr(), caps.bits()) };
        })
    }

    /// Set (or clear) this toplevel's parent toplevel.
    ///
    /// `parent: None` clears it. Returns `Some(false)` when wlroots refuses the
    /// assignment because it would create a parent loop, `Some(true)` on
    /// success, and `None` when either the toplevel or a named parent is
    /// unknown or stale — the same by-id miss contract every setter shares.
    /// See `set_toplevel_size`'s doc for what "stale" means.
    pub fn set_toplevel_parent(&self, id: ToplevelId, parent: Option<ToplevelId>) -> Option<bool> {
        let entry = self.toplevel_entry(id)?;
        let parent_raw = match parent {
            Some(parent) => self.toplevel_entry(parent)?.raw.as_ptr(),
            None => std::ptr::null_mut(),
        };
        // SAFETY: a present entry names a live toplevel, and a named parent's
        // present entry names a live one too; wlroots only reads both and
        // writes parent bookkeeping.
        let ok = unsafe { sys::wlr_xdg_toplevel_set_parent(entry.raw.as_ptr(), parent_raw) };
        Some(ok)
    }

    /// Resolve a generic [`SurfaceId`] to its [`Toplevel`] role, if it has one.
    ///
    /// The downcast counterpart of [`Runtime::surface`], wrapping
    /// `wlr_xdg_toplevel_try_from_wlr_surface`. `None` for a surface that is
    /// not a toplevel, for an unknown or stale surface id, or — defensively —
    /// for a surface this crate never attached a toplevel id to.
    #[must_use]
    pub fn toplevel_of(&self, id: SurfaceId) -> Option<Toplevel<'_>> {
        // Single downcast site: the try_from + null check + id lookup live in
        // `Toplevel::from_surface`, probed here through a by-id `Surface`
        // handle. The probe cannot be returned directly — its handle borrows
        // a temporary, while this return borrows `self` — so the verified
        // raw/id pair is re-wrapped below, which is exactly what the
        // previous inline downcast constructed.
        let surface = self.surface(id)?;
        let probe = Toplevel::from_surface(&surface)?;
        let (raw, toplevel_id) = (probe.as_ptr(), probe.id());
        // SAFETY: the probe just verified `raw` is a live toplevel whose
        // surface carries the addon that produced `toplevel_id` (see
        // `Toplevel::from_surface`); re-wrapping names the same live pair
        // with this method's own borrow instead of the temporary's.
        Some(unsafe { Toplevel::from_raw_with_id(raw, toplevel_id) })
    }

    /// Resolve a generic [`SurfaceId`] to its [`Popup`] role, if it has one.
    ///
    /// The popup counterpart of [`toplevel_of`](Runtime::toplevel_of). Unlike
    /// that downcast this one **is** runtime-bound: a layer-shell popup is
    /// created with a NULL xdg parent and reparented afterwards, so the
    /// popup's own struct cannot answer "what does this hang off?" — only the
    /// parent recorded at announcement time can, and that lives in this
    /// runtime's table (see [`PopupParent`]).
    #[must_use]
    pub fn popup_of(&self, id: SurfaceId) -> Option<Popup<'_>> {
        let raw = self.surface_ptr(id)?;
        // SAFETY: `surface_ptr` only returns a live surface; the `try_from`
        // and the addon read are reads.
        let popup_id = unsafe {
            let popup = sys::wlr_xdg_popup_try_from_wlr_surface(raw.as_ptr());
            if popup.is_null() {
                return None;
            }
            PopupId(find_id(&raw const (*raw.as_ptr()).addons)?)
        };
        // Copied out before the handle is built, because the borrow must be
        // released before the caller re-enters wlroots.
        let parent = self.inner.popups.borrow().get(&popup_id)?.parent;
        let raw = self.popup_raw(popup_id)?;
        // SAFETY: a present table entry names a live popup; see `popup`.
        Some(unsafe { Popup::from_raw_with_id(raw.as_ptr(), popup_id, parent) })
    }

    /// Move the toplevel's scene node. Coordinates are the scene's, which for
    /// a single output at the layout origin are the output's own.
    ///
    /// This is a compositor-side move only: it repositions what is drawn and
    /// where the pointer hit test finds it, and sends the client nothing (a
    /// client does not know where it is, by design in xdg-shell).
    ///
    /// `None` for an unknown or stale id; see `set_toplevel_size`'s doc.
    pub fn set_toplevel_position(&self, id: ToplevelId, x: i32, y: i32) -> Option<()> {
        let entry = self.toplevel_entry(id)?;
        // SAFETY: the tree is created by this crate when the toplevel is
        // announced and destroyed with it, so a present entry names a live
        // tree.
        unsafe { sys::wlr_scene_node_set_position(&raw mut (*entry.tree.as_ptr()).node, x, y) };
        Some(())
    }

    /// Show or hide the toplevel's scene node.
    ///
    /// Hiding is not unmapping: the client keeps its buffer and its configure
    /// state, it is simply not drawn and not hit-tested. That is what a
    /// window on an inactive workspace needs.
    ///
    /// `None` for an unknown or stale id; see `set_toplevel_size`'s doc.
    pub fn set_toplevel_visible(&self, id: ToplevelId, visible: bool) -> Option<()> {
        let entry = self.toplevel_entry(id)?;
        // SAFETY: as for `set_toplevel_position`.
        unsafe { sys::wlr_scene_node_set_enabled(&raw mut (*entry.tree.as_ptr()).node, visible) };
        Some(())
    }

    /// Raise the toplevel above every other toplevel. `None` for an unknown
    /// or stale id; see `set_toplevel_size`'s doc.
    ///
    /// **Published-behavior note:** since the banded-tree scene design (see
    /// [`Layer`](crate::Layer)'s own doc), this raises the toplevel only
    /// within `toplevel_band` — above every *other toplevel*, never above a
    /// `Top` or `Overlay` layer surface. That is now correct and intended,
    /// not a limitation to work around: `wlr_scene_node_raise_to_top`
    /// reorders siblings, and after the banded-tree fix a toplevel's node is
    /// never a sibling of a layer surface's — it is several levels below
    /// `toplevel_band`, which is itself a fixed root-level sibling of
    /// `top_band`/`overlay_band` that this call never touches. A panel or
    /// launcher placed in `Top`/`Overlay` therefore stays above every
    /// toplevel unconditionally, with no raise call of its own needed —
    /// see [`Layer`](crate::Layer)'s doc for why `raise_layer_surface` does
    /// not exist and is not needed.
    pub fn raise_toplevel(&self, id: ToplevelId) -> Option<()> {
        // Refused while a scene borrow or buffer walk is live. wlroots
        // iterates with `wl_list_for_each`, not the `_safe` variant, so
        // unlinking a node and reinserting it elsewhere mid-walk leaves the
        // iteration reading `link.next` from where the node used to be — it
        // silently stops early rather than crashing, which is worse. The
        // destroy calls refuse for this reason; the restacks unlink just as
        // thoroughly and did not, until this was added alongside them.
        if self.scene_is_being_walked() {
            return None;
        }
        let entry = self.toplevel_entry(id)?;
        // SAFETY: as above.
        unsafe { sys::wlr_scene_node_raise_to_top(&raw mut (*entry.tree.as_ptr()).node) };
        Some(())
    }

    /// Schedules a bare configure — the protocol-required answer to a state
    /// request ([`ToplevelHandler::request_maximize`](crate::ToplevelHandler::request_maximize)
    /// / [`request_fullscreen`](crate::ToplevelHandler::request_fullscreen))
    /// the compositor declines, or otherwise ignores.
    ///
    /// "Schedules", not "sends", same as every configure this crate
    /// produces: it goes out from an idle source, and wlroots coalesces
    /// this with any configure already staged by
    /// `Runtime::set_toplevel_*` in the same turn into one wire message
    /// rather than two — so calling this after already staging state is
    /// harmless, not a duplicate send.
    ///
    /// `None` for an unknown or stale id; see `set_toplevel_size`'s doc.
    ///
    /// A no-op — returning `Some(())`, not `None` — if the toplevel's
    /// surface has not had its initial commit yet. A client is free to send
    /// `xdg_toplevel.set_maximized`/`set_fullscreen` (and so trigger
    /// [`ToplevelHandler::request_maximize`](crate::ToplevelHandler::request_maximize)/
    /// [`request_fullscreen`](crate::ToplevelHandler::request_fullscreen), whose
    /// dispatch-layer follow-up calls this) before that first commit;
    /// wlroots asserts `surface->initialized` inside
    /// `wlr_xdg_surface_schedule_configure`, and that flag only flips true
    /// during the first commit, so calling through unconditionally would
    /// abort wlroots on that (legal) client ordering. Nothing is lost by
    /// skipping instead: `backend.rs`'s `on_surface_commit` unconditionally
    /// schedules a configure of its own once that first commit lands, and
    /// there is no staged state to flush, because `set_toplevel_*` refuses
    /// until then too.
    pub fn configure_toplevel(&self, id: ToplevelId) -> Option<()> {
        let entry = self.toplevel_entry(id)?;
        // SAFETY: an entry is removed by the destroy callback, which
        // wlroots runs before it frees the toplevel, so a present entry
        // names a live one, and a live `wlr_xdg_toplevel` always has a
        // non-null `base` (its owning `wlr_xdg_surface`), set once at
        // role-object creation and never cleared while the toplevel is
        // alive — the same argument `Toplevel::current_size` documents.
        unsafe {
            let base = (*entry.raw.as_ptr()).base;
            if !(*base).initialized {
                return Some(());
            }
            sys::wlr_xdg_surface_schedule_configure(base);
        }
        Some(())
    }

    /// Ask the client to close.
    ///
    /// A request, not a destruction: a well-behaved client may prompt the
    /// user and decline. The toplevel goes away — and
    /// [`ToplevelHandler::toplevel_destroyed`](crate::ToplevelHandler::toplevel_destroyed)
    /// fires — only if and when the client actually destroys it.
    ///
    /// `None` for an unknown or stale id; see `set_toplevel_size`'s doc.
    pub fn close_toplevel(&self, id: ToplevelId) -> Option<()> {
        let entry = self.toplevel_entry(id)?;
        // SAFETY: as for `set_toplevel_size`; this only sends a protocol
        // event and cannot free the toplevel synchronously.
        unsafe { sys::wlr_xdg_toplevel_send_close(entry.raw.as_ptr()) };
        Some(())
    }

    /// Set the decoration mode for a toplevel that has a decoration object.
    ///
    /// Call this from
    /// [`ToplevelHandler::request_decoration_mode`](crate::ToplevelHandler::request_decoration_mode)
    /// to answer the client's request. `mode` is the answer to send, named
    /// rather than encoded: the same [`DecorationMode`] the handler received
    /// the client's preference in, so honoring that preference is passing it
    /// straight through and nothing has to be remembered about which way a
    /// `bool` points. Calling this marks the request currently in flight as
    /// answered, so the dispatch layer's server-side default (see
    /// `request_decoration_mode`'s own doc) does not also fire once the
    /// handler returns.
    ///
    /// **Staged, not always sent.** wlroots asserts `surface->initialized`
    /// inside `wlr_xdg_surface_schedule_configure`, which
    /// `wlr_xdg_toplevel_decoration_v1_set_mode` calls internally, and that
    /// flag only flips true during the toplevel's first role commit — which
    /// has not necessarily happened yet: the normal client sequence calls
    /// `set_mode` (firing `request_decoration_mode`) *before* its initial
    /// `wl_surface.commit`. So this method sends immediately only if the
    /// surface is already initialized; otherwise it records `mode`
    /// for `backend.rs`'s `on_surface_commit` to send for real at the
    /// toplevel's initial commit — overwriting whatever was staged before,
    /// the same "last write wins" shape [`set_toplevel_size`](Runtime::set_toplevel_size)
    /// already has for the base configure. Either way this returns
    /// `Some(())` and marks the request answered; the difference is
    /// invisible to a caller and exists only to keep this crate from
    /// aborting wlroots on the ordinary decoration-negotiation sequence.
    ///
    /// `None` if `id` is unknown, stale, or names a toplevel with no
    /// decoration object — a client that never created one, or whose
    /// decoration has since been destroyed. See `set_toplevel_size`'s own
    /// doc for what "stale" means for a `ToplevelId` in general.
    pub fn set_decoration_mode(&self, id: ToplevelId, mode: DecorationMode) -> Option<()> {
        let raw = self.decoration_ptr(id)?;
        let entry = self.toplevel_entry(id)?;
        // SAFETY: a present `decorations` entry implies a live toplevel too
        // — both halves of `RuntimeInner::decorations`' purge remove the
        // decoration entry the moment either object dies — and a live
        // `wlr_xdg_toplevel` always has a non-null `base`; see
        // `configure_toplevel`'s identical argument for that second claim.
        let initialized = unsafe { (*(*entry.raw.as_ptr()).base).initialized };

        if initialized {
            // SAFETY: a present entry names a decoration that is still
            // linked into `self.inner.decorations` — removed synchronously,
            // before wlroots frees it, by
            // `forget_decoration`/`forget_toplevel` (see
            // `RuntimeInner::decorations`'s own doc) — so `raw` is live,
            // and `initialized` being true means the
            // `assert(surface->initialized)` this method's own doc
            // describes cannot fire.
            unsafe { sys::wlr_xdg_toplevel_decoration_v1_set_mode(raw.as_ptr(), mode.to_raw()) };
            // This call is now the authoritative, on-the-wire answer, so
            // any earlier staged-but-unflushed decision must not survive
            // it — otherwise `on_surface_commit`'s flush (or a second call
            // to this method after this one, in either order relative to
            // the flush) would resend a stale value and silently override
            // whatever was just sent here. `mark_decoration_answered` is
            // what closes that window: an immediate send always clears
            // `staged`, whether or not one was pending — see its own doc
            // for why this is pulled out rather than inlined here.
            self.mark_decoration_answered(id);
        } else if let Some(entry) = self.inner.decorations.borrow().get(&id) {
            entry.staged.set(Some(mode));
        }

        if let Some(entry) = self.inner.decorations.borrow().get(&id) {
            entry.mode_set_this_dispatch.set(true);
            // Latched here, on both branches, because "a mode was chosen"
            // is true whether it went out on the wire or is waiting for the
            // initial commit to send it. This is what stops either
            // synthetic "the client never asked" path from later
            // overriding this decision with the server-side default; see
            // `DecorationEntry::answered`'s own doc.
            entry.answered.set(true);
        }
        Some(())
    }

    /// The bookkeeping half of an *immediate* decoration answer — clearing
    /// any value staged by an earlier, not-yet-flushed call — pulled out of
    /// [`set_decoration_mode`](Runtime::set_decoration_mode)'s immediate
    /// branch into its own method for exactly one reason: so it can be
    /// exercised by a test without going through the real
    /// `wlr_xdg_toplevel_decoration_v1_set_mode` FFI call, which asserts
    /// `surface->initialized` and then reaches deep enough into wlroots
    /// (`configure_list`, the surface's real `wl_resource`) that a
    /// fabricated surface segfaults rather than merely misbehaving — this
    /// was verified empirically, not assumed, before this method existed as
    /// a separate, safely-testable unit. Every real caller reaches this
    /// only from `set_decoration_mode`'s immediate branch, i.e. only after
    /// the FFI call has actually run; this method itself makes no such
    /// claim and cannot enforce it, so it stays private to this module
    /// (visible to `tests` as a descendant of it) rather than becoming a
    /// second public entry point a consumer could call out of order.
    fn mark_decoration_answered(&self, id: ToplevelId) {
        if let Some(entry) = self.inner.decorations.borrow().get(&id) {
            entry.staged.set(None);
        }
    }

    /// Advertise `zwlr_layer_shell_v1`.
    ///
    /// Call once at boot, after [`create_xdg_shell`](Runtime::create_xdg_shell)
    /// — nothing here actually requires an xdg shell to exist (layer surfaces
    /// are independent of it), but this crate places layer surfaces into the
    /// same scene [`init_graphics`](Runtime::init_graphics) creates, and
    /// pairing the two calls keeps a compositor's boot sequence in one
    /// order. Unlike `create_xdg_shell`, `init_graphics` having run is
    /// *not* checked here: a scene is only needed once a client actually
    /// creates a surface (`backend.rs`'s `on_new_layer_surface` drops the
    /// announcement if there is none yet), not at the point the global
    /// itself is advertised — mirroring
    /// [`create_xdg_decoration_manager`](Runtime::create_xdg_decoration_manager)'s
    /// own reasoning for the same omission.
    ///
    /// Registration of the `new_surface` listener happens inside
    /// [`Backend::run_all`](crate::Backend::run_all) and lives for that
    /// call, so creating the shell after a run has started has no effect
    /// until the next one — the rule every global-advertising call in this
    /// crate follows.
    ///
    /// `version` is a parameter for the same reason
    /// [`create_xdg_shell`](Runtime::create_xdg_shell)'s is; pass 4 unless
    /// you know otherwise.
    ///
    /// The pointer cached here is tied to `display` for good: see
    /// [`create_xdg_shell`](Runtime::create_xdg_shell)'s *One `Runtime` per
    /// `Display`* section, which applies verbatim to this shell.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] if a layer shell already exists on this runtime;
    /// [`Error::Create`] if wlroots could not create it.
    ///
    /// A `version` above 5, the newest this wlroots implements, is
    /// [`Error::Operation`](crate::Error::Operation), with nothing created:
    /// wlroots asserts on it.
    pub fn create_layer_shell(&self, display: &Display, version: u32) -> Result<()> {
        if self.inner.layer_shell.borrow().is_some() {
            return Err(Error::Operation("Runtime::create_layer_shell called twice"));
        }
        check_version(version, 5, "Runtime::create_layer_shell above version 5")?;
        // SAFETY: `display` is live for the call; the returned shell is
        // owned by the display and destroyed with it, so this crate never
        // frees it.
        let raw = unsafe { sys::wlr_layer_shell_v1_create(display.as_ptr(), version) };
        let raw = NonNull::new(raw).ok_or(Error::Create("wlr_layer_shell_v1_create"))?;
        *self.inner.layer_shell.borrow_mut() = Some(raw);
        Ok(())
    }

    pub(crate) fn layer_shell_ptr(&self) -> Option<NonNull<sys::wlr_layer_shell_v1>> {
        *self.inner.layer_shell.borrow()
    }

    /// Record a newly-announced layer surface under `id`. `band` is the
    /// layer its scene tree was placed under at creation (`backend.rs`'s
    /// `on_new_layer_surface`) — the starting point
    /// [`reparent_layer_surface_if_changed`](Runtime::reparent_layer_surface_if_changed)
    /// compares every later commit's layer against.
    pub(crate) fn record_layer_surface(
        &self,
        id: LayerSurfaceId,
        raw: NonNull<sys::wlr_layer_surface_v1>,
        scene_tree: NonNull<sys::wlr_scene_tree>,
        scene: NonNull<sys::wlr_scene_layer_surface_v1>,
        band: Layer,
    ) {
        self.inner.layer_surfaces.borrow_mut().insert(
            id,
            LayerSurfaceEntry {
                raw,
                scene_tree,
                scene,
                staged_configure: std::cell::Cell::new(None),
                band: std::cell::Cell::new(band),
            },
        );
    }

    /// Remove `id`'s entry. Called from `on_layer_surface_destroy` before
    /// the layer surface is freed, mirroring
    /// [`forget_toplevel`](Runtime::forget_toplevel).
    pub(crate) fn forget_layer_surface(&self, id: LayerSurfaceId) {
        self.inner.layer_surfaces.borrow_mut().remove(&id);
    }

    /// This id's recorded raw layer surface, with the borrow released before
    /// returning — see [`toplevel_entry`](Runtime::toplevel_entry)'s own doc
    /// for why.
    pub(crate) fn layer_surface_ptr(
        &self,
        id: LayerSurfaceId,
    ) -> Option<NonNull<sys::wlr_layer_surface_v1>> {
        self.inner.layer_surfaces.borrow().get(&id).map(|e| e.raw)
    }

    /// This id's recorded scene tree, with the borrow released before
    /// returning — as [`layer_surface_ptr`](Runtime::layer_surface_ptr).
    pub(crate) fn layer_surface_scene_ptr(
        &self,
        id: LayerSurfaceId,
    ) -> Option<NonNull<sys::wlr_scene_tree>> {
        self.inner
            .layer_surfaces
            .borrow()
            .get(&id)
            .map(|e| e.scene_tree)
    }

    /// Move `id`'s scene tree into the band matching `layer`, but only if
    /// that differs from the band it is already parented under — called by
    /// `backend.rs`'s `on_layer_surface_commit` on every commit with the
    /// layer that commit just made current.
    ///
    /// A client is free to send `zwlr_layer_surface_v1.set_layer` (protocol
    /// version 2+) after its surface is already mapped, and unlike `anchor`/
    /// `exclusive_zone`/size, which this crate leaves the handler to notice
    /// and act on itself, a stale *band* would misstack the surface with no
    /// way for a consumer to fix it — there is no `raise_layer_surface`, and
    /// there does not need to be one; see [`Layer`](crate::Layer)'s own doc.
    /// So this runs unconditionally from the dispatch layer rather than
    /// waiting on a handler to ask for it.
    ///
    /// `None` if this runtime has no live layer surface with that id
    /// (including a stale one). Reparenting itself never fails: a live
    /// entry's `scene_tree` is a real node in this runtime's own scene, and
    /// [`layer_band_ptr`](Runtime::layer_band_ptr) resolving to `None` here
    /// would mean `init_graphics` was undone after this surface's tree was
    /// created, which cannot happen — the tree could not have been created
    /// without it in the first place.
    pub(crate) fn reparent_layer_surface_if_changed(
        &self,
        id: LayerSurfaceId,
        layer: Layer,
    ) -> Option<()> {
        let (tree, changed) = {
            let surfaces = self.inner.layer_surfaces.borrow();
            let entry = surfaces.get(&id)?;
            let changed = entry.band.get() != layer;
            if changed {
                entry.band.set(layer);
            }
            (entry.scene_tree, changed)
        };
        if !changed {
            return Some(());
        }
        let Some(band) = self.layer_band_ptr(layer) else {
            return Some(());
        };
        // SAFETY: `tree` came from a live `LayerSurfaceEntry` (the table
        // lookup above just resolved it), so it names a scene node this
        // runtime's own scene still owns; `band` is one of the six band
        // trees created once in `init_graphics` and never destroyed while
        // this runtime is.
        unsafe { sys::wlr_scene_node_reparent(&raw mut (*tree.as_ptr()).node, band.as_ptr()) };
        Some(())
    }

    /// Record a size for `id` to send once its surface is initialized,
    /// overwriting whatever was staged before — the same "last write wins"
    /// shape [`set_toplevel_size`](Runtime::set_toplevel_size) has for the
    /// base xdg-shell configure.
    fn stage_layer_configure(&self, id: LayerSurfaceId, width: u32, height: u32) {
        if let Some(entry) = self.inner.layer_surfaces.borrow().get(&id) {
            entry.staged_configure.set(Some((width, height)));
        }
    }

    /// Take (and clear) the size staged for `id`, if any. Called by
    /// `backend.rs`'s `on_layer_surface_commit` at the surface's initial
    /// commit, and by [`configure_layer_surface`](Runtime::configure_layer_surface)'s
    /// own immediate branch — see that method's own doc for why an
    /// immediate send also clears this.
    pub(crate) fn take_staged_layer_configure(&self, id: LayerSurfaceId) -> Option<(u32, u32)> {
        self.inner
            .layer_surfaces
            .borrow()
            .get(&id)
            .and_then(|e| e.staged_configure.take())
    }

    /// Drop every layer surface this runtime knows of, without touching
    /// wlroots. Called once, by `backend.rs`'s `run_inner`, when the
    /// `run_all` call that populated this table returns — mirroring
    /// [`clear_toplevels`](Runtime::clear_toplevels), and for the identical
    /// reason.
    pub(crate) fn clear_layer_surfaces(&self) {
        self.inner.layer_surfaces.borrow_mut().clear();
    }

    /// Answer a layer surface's (re)configure with the size the compositor
    /// chose, in surface-local pixels.
    ///
    /// **Staged, not always sent, because the early call would abort the
    /// process otherwise.** See `layer.rs`'s own module doc for the full
    /// argument: `wlr_layer_surface_v1_configure` asserts
    /// `surface->initialized` (`types/wlr_layer_shell_v1.c:318`,
    /// `assert(surface->initialized)`, confirmed compiled into the shipped
    /// `libwlroots-0.20.so` — the distribution does not build wlroots with
    /// `NDEBUG`), and that flag only flips true during the surface's first
    /// commit, so calling this before that commit and sending unconditionally
    /// would abort the whole compositor process on an entirely legal client
    /// ordering. This method sends immediately only if the surface is
    /// already initialized; otherwise it records `width`/`height` for
    /// `backend.rs`'s `on_layer_surface_commit` to send for real at the
    /// surface's initial commit. Either way this returns `Some(())`; the
    /// difference is invisible to a caller.
    ///
    /// The same guard also protects a second window this crate mirrors
    /// without being told to by wlroots' own docs: `initialized` is reset
    /// to `false` again on the surface's *unmap* commit
    /// (`layer_surface_reset`, invoked from `layer_surface_role_commit`),
    /// so a layer surface re-enters the uninitialized state after every
    /// unmap. A call to this method made from
    /// [`ToplevelHandler::layer_surface_unmapped`](crate::ToplevelHandler::layer_surface_unmapped)
    /// (or from any point after an unmap and before the surface's next
    /// commit) would abort exactly the same way without this staging — this
    /// is not incidental, and the staging must never be simplified away to
    /// an unconditional send.
    ///
    /// The immediate branch also clears any earlier staged value (there
    /// should not be one — a caller only reaches the immediate branch once
    /// `initialized` has gone true, at which point `on_layer_surface_commit`
    /// has either already flushed whatever was staged or found nothing to
    /// flush — but doing so unconditionally is what stops a stale staged
    /// size from being sent a second time by a *later* commit if this
    /// method is ever called more than once for the same surface before its
    /// first commit lands).
    ///
    /// `None` if this runtime has no live layer surface with that id. **A
    /// `LayerSurfaceId` is only good for the
    /// [`Backend::run_all`](crate::Backend::run_all) call that announced
    /// it** — the same rule every by-id mutator in this crate follows; see
    /// [`set_toplevel_size`](Runtime::set_toplevel_size)'s own doc.
    ///
    /// **If nothing ever calls this for a given layer surface, that
    /// surface's client blocks forever** — unlike xdg-shell, nothing in this
    /// crate's dispatch layer sends a fallback configure, because there is
    /// no universally sane default size to invent for a surface that asked
    /// for `0x0`. Call this from
    /// [`ToplevelHandler::new_layer_surface`](crate::ToplevelHandler::new_layer_surface)
    /// or [`ToplevelHandler::layer_surface_commit`](crate::ToplevelHandler::layer_surface_commit)
    /// for every layer surface this crate hands you; see `layer.rs`'s "Answering
    /// `new_layer_surface` is mandatory" module section for the full argument.
    pub fn configure_layer_surface(
        &self,
        id: LayerSurfaceId,
        width: u32,
        height: u32,
    ) -> Option<()> {
        let raw = self.layer_surface_ptr(id)?;
        // SAFETY: an entry is removed by `on_layer_surface_destroy`, which
        // wlroots runs before it frees the layer surface, so a present
        // entry names a live one.
        let initialized = unsafe { (*raw.as_ptr()).initialized };
        if initialized {
            // SAFETY: `initialized` being true is exactly the precondition
            // this method's own doc describes as making the call safe.
            unsafe { sys::wlr_layer_surface_v1_configure(raw.as_ptr(), width, height) };
            self.take_staged_layer_configure(id);
        } else {
            self.stage_layer_configure(id, width, height);
        }
        Some(())
    }

    /// Destroy a layer surface, telling the client it has been closed.
    ///
    /// wlr-layer-shell's own doc: the client is notified the surface has been
    /// closed and the `wlr_layer_surface_v1` is freed, rendering its resource
    /// inert. wlroots runs this crate's destroy callback before the free, so
    /// the id stops resolving immediately afterwards and the generic surface
    /// event stream reports the surface destroyed as on any other path.
    ///
    /// `None` for an unknown or stale id, the by-id miss every mutator in this
    /// crate keeps.
    ///
    /// Safe to call from inside a handler — including
    /// [`LoopHandler::should_stop`](crate::LoopHandler::should_stop), which
    /// runs as a handler frame: while a handler is on the stack
    /// (`dispatch::in_handler`) the destroy is queued and runs at the turn's
    /// drain, after every callback of the turn has returned, rather than
    /// freeing the surface wlroots may still be walking. `Some(())` is still
    /// returned — the destroy was accepted, not refused — but the surface
    /// stays live until the drain, so a commit handler that closes its own
    /// surface must not assume the id is gone on return.
    pub fn destroy_layer_surface(&self, id: LayerSurfaceId) -> Option<()> {
        // Resolve first so a stale id misses without touching the queue.
        self.layer_surface_ptr(id)?;
        if crate::dispatch::in_handler() {
            // A commit handler closing its own surface would otherwise free
            // the surface wlroots is still emitting for. Queue the id; the
            // turn drain re-resolves it and destroys what is still live.
            self.inner.pending_layer_destroys.borrow_mut().push(id);
            return Some(());
        }
        self.destroy_layer_surface_now(id)
    }

    /// Destroy `id`'s layer surface synchronously. `id` was resolved by the
    /// caller; the entry may still be gone (a destroy queued behind a death),
    /// in which case this is a miss.
    fn destroy_layer_surface_now(&self, id: LayerSurfaceId) -> Option<()> {
        let raw = self.layer_surface_ptr(id)?;
        // SAFETY: a present `layer_surfaces` entry names a live layer surface
        // (its destroy callback removes the entry before wlroots frees it), and
        // no borrow of the table is held across this call. wlroots emits the
        // layer destroy signal synchronously, which removes the entry, so the
        // copy of `raw` is never dereferenced after the free.
        unsafe { sys::wlr_layer_surface_v1_destroy(raw.as_ptr()) };
        Some(())
    }

    /// Position the layer surface's scene node in layout coordinates.
    ///
    /// This is a compositor-side move only, exactly like
    /// [`set_toplevel_position`](Runtime::set_toplevel_position): it
    /// repositions what is drawn and where the pointer hit test finds it,
    /// and sends the client nothing. A compositor implementing anchoring
    /// itself calls this from
    /// [`ToplevelHandler::layer_surface_commit`](crate::ToplevelHandler::layer_surface_commit),
    /// after reading [`LayerSurface::anchor`](crate::LayerSurface::anchor)
    /// and the surface's actual size.
    ///
    /// `None` for an unknown or stale id; see
    /// [`set_toplevel_size`](Runtime::set_toplevel_size)'s own doc for what
    /// "stale" means.
    pub fn set_layer_surface_position(&self, id: LayerSurfaceId, x: i32, y: i32) -> Option<()> {
        let tree = self.layer_surface_scene_ptr(id)?;
        // SAFETY: the tree is created by this crate when the layer surface
        // is announced and destroyed with it (wlroots' own
        // `wlr_scene_layer_surface_v1` links its tree's destruction to the
        // layer surface's own), so a present entry names a live tree.
        unsafe { sys::wlr_scene_node_set_position(&raw mut (*tree.as_ptr()).node, x, y) };
        Some(())
    }

    /// Give the keyboard focus to `id`.
    ///
    /// Mirrors [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard)
    /// exactly, targeting a layer surface's `wlr_surface` instead of a
    /// toplevel's — same idempotence, same modifier/held-key replay on
    /// enter, and the same reasons for each. The next call to
    /// [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard) or
    /// [`clear_keyboard_focus`](Runtime::clear_keyboard_focus) replaces
    /// this focus, exactly as it would replace another toplevel's — this
    /// crate's model has no separate "layer focus" slot, only "whatever the
    /// seat's keyboard focus currently is".
    ///
    /// `None` if this runtime has no seat, no live layer surface with that
    /// id, a popup or a drag holds the keyboard, or the surface is **not
    /// currently mapped** — the identical
    /// "resolves or it does not" reasoning
    /// [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard)'s own
    /// doc gives for its toplevel counterpart, checked against
    /// `wlr_surface::mapped` here too rather than tracked separately.
    pub fn focus_layer_keyboard(&self, id: LayerSurfaceId) -> Option<()> {
        // Input isolation: while the session is locked, no normal layer
        // surface may take keyboard focus either — see
        // [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard).
        if self.is_session_locked() {
            return None;
        }
        let seat = *self.inner.seat.borrow();
        let seat = seat?;
        let raw = self.layer_surface_ptr(id)?;

        // SAFETY: a present entry names a live layer surface (its destroy
        // callback removes the entry before wlroots frees it), so
        // `.surface` is either null (checked below) or a live surface.
        // `wlr_seat_get_keyboard` returns null when no keyboard is
        // attached, which the enter call tolerates by taking no keycodes —
        // the identical shape `focus_toplevel_keyboard` follows.
        unsafe {
            let surface = (*raw.as_ptr()).surface;
            if surface.is_null() {
                return None;
            }
            if !(*surface).mapped {
                return None;
            }
            if (*seat.as_ptr()).keyboard_state.focused_surface == surface {
                return Some(());
            }
            // A popup or drag grab would drop the enter, so there is no focus
            // change, and none to relay.
            if sys::wlr_seat_keyboard_has_grab(seat.as_ptr()) {
                return None;
            }
            // Relay text-input enter/leave off the focus change (decision #4),
            // before the seat notify so the outgoing surface is still current.
            self.relay_keyboard_focus(surface);
            self.enter_keyboard(seat, surface, sys::wlr_seat_keyboard_notify_enter);
        }
        Some(())
    }

    /// Assign `id`'s layer surface to `output`.
    ///
    /// Discharges the responsibility wlr-layer-shell's own doc for
    /// `wlr_layer_shell_v1::events::new_surface` states plainly — "the
    /// output may be NULL. In this case, it is your responsibility to
    /// assign an output before returning" (see
    /// [`LayerSurface::output_id`](crate::LayerSurface::output_id)'s own
    /// doc, which named this exact gap and deferred it here). Call it from
    /// [`ToplevelHandler::new_layer_surface`](crate::ToplevelHandler::new_layer_surface)
    /// when [`LayerSurface::output_id`](crate::LayerSurface::output_id)
    /// reports `None` for a surface that just arrived — typically picking
    /// whichever output currently has the seat's cursor, or simply the
    /// first output this runtime knows of for a single-output compositor.
    ///
    /// Sets the role object's `output` field directly
    /// (`(*raw).output = output_ptr`) rather than going through a wlroots
    /// setter function: `wlr_layer_shell_v1.h` exposes none — `output` is a
    /// plain `struct wlr_output *` on `wlr_layer_surface_v1`, assigned by
    /// convention rather than through an accessor (confirmed against the
    /// installed 0.20 header; every in-tree wlroots compositor that
    /// implements this same responsibility, e.g. tinywl, assigns the field
    /// the identical way). No `wlr_scene_layer_surface_v1` re-arrange
    /// follows: this crate's whole layer-surface model is manual
    /// positioning — [`set_layer_surface_position`](Runtime::set_layer_surface_position)'s
    /// own doc — so nothing here auto-arranges by output layout either; a
    /// consumer that anchors to the output reads its size itself (from
    /// wherever it tracks `output_layout_box`/output mode) and calls
    /// [`set_layer_surface_position`](Runtime::set_layer_surface_position),
    /// exactly as it already does for the anchor-driven case.
    ///
    /// `None` if this runtime has no live layer surface with that id
    /// (including a stale one; see
    /// [`set_toplevel_size`](Runtime::set_toplevel_size)'s own doc for what
    /// "stale" means) or no live output with that id. The layer-surface id
    /// is resolved first, so an unknown/stale `output` is only ever
    /// reached — and only ever the reason for a `None` — once the layer
    /// surface itself is known to be live.
    pub fn set_layer_surface_output(&self, id: LayerSurfaceId, output: OutputId) -> Option<()> {
        let raw = self.layer_surface_ptr(id)?;
        let out = self.output_ptr(output)?;
        // SAFETY: a present `layer_surfaces` entry names a live layer
        // surface (its destroy callback removes the entry before wlroots
        // frees it), and a present `outputs` entry names a live output
        // (the identical rule `output_ptr`'s own doc states) — both
        // outlive this call. This assigns a raw field, not a call into
        // wlroots, so there is no reentrancy hazard to guard against here.
        unsafe {
            (*raw.as_ptr()).output = out.as_ptr();
        }
        Some(())
    }

    /// Create the seat, its cursor, and the cursor theme.
    ///
    /// One call rather than three for the same reason
    /// [`init_graphics`](Runtime::init_graphics) bundles its six: a seat with
    /// no cursor attached to the output layout produces pointer coordinates
    /// that mean nothing, and there is no useful compositor that wants one
    /// without the other.
    ///
    /// Works whether or not [`init_graphics`](Runtime::init_graphics) has run
    /// yet — a compositor is free to create its seat first — but a cursor
    /// created before graphics has no output layout to attach to, and it never
    /// moves: whatever a pointer, tablet or finger does, its position stays
    /// where it is, a touch hits nothing, and buttons and scrolling still
    /// arrive. (`wlr_cursor_attach_output_layout`'s own doc promises such a
    /// cursor "infinite movement", but wlroots asserts a layout when it is
    /// moved.) This crate does not attach one retroactively if `init_graphics`
    /// runs later; call
    /// `init_graphics` first if that matters to you.
    ///
    /// The seat's capabilities are recomputed as devices arrive (see
    /// `backend.rs`'s `on_new_input`), so a session with no keyboard yet does
    /// not advertise one.
    ///
    /// # Errors
    ///
    /// [`Error::Operation`] if a seat already exists on this runtime;
    /// [`Error::Create`] naming whichever wlroots constructor returned null.
    pub fn create_seat(&self, display: &Display, name: &str) -> Result<()> {
        if self.inner.seat.borrow().is_some() {
            return Err(Error::Operation("Runtime::create_seat called twice"));
        }
        let layout = self.inner.graphics.borrow().as_ref().map(|g| g.layout);
        let c_name = std::ffi::CString::new(name)
            .map_err(|_| Error::Operation("Runtime::create_seat name contains a NUL"))?;

        // SAFETY: `display` is live for the call; the seat and the cursor are
        // owned by wlroots and torn down with the display; each pointer is
        // null-checked before use. `layout`, when present, is this runtime's
        // own from `init_graphics` and outlives the call (see `Graphics`'s
        // own doc); when absent, `wlr_cursor_attach_output_layout` is simply
        // not called, which is the documented "no layout attached" state.
        unsafe {
            let seat = sys::wlr_seat_create(display.as_ptr(), c_name.as_ptr());
            let seat = NonNull::new(seat).ok_or(Error::Create("wlr_seat_create"))?;

            let cursor = sys::wlr_cursor_create();
            let cursor = NonNull::new(cursor).ok_or(Error::Create("wlr_cursor_create"))?;
            if let Some(layout) = layout {
                sys::wlr_cursor_attach_output_layout(cursor.as_ptr(), layout.as_ptr());
            }

            let xcursor = sys::wlr_xcursor_manager_create(std::ptr::null(), 24);
            let xcursor =
                NonNull::new(xcursor).ok_or(Error::Create("wlr_xcursor_manager_create"))?;

            *self.inner.seat.borrow_mut() = Some(seat);
            *self.inner.cursor.borrow_mut() = Some(cursor);
            self.inner.cursor_has_layout.set(layout.is_some());
            *self.inner.xcursor.borrow_mut() = Some(xcursor);
            // Keyed by the cursor's own address: creation names the object
            // directly (the `KeyboardGroupId` discipline), and `on_seat_destroy`
            // evicts it — the cursor dies with the seat and exposes no destroy
            // signal of its own.
            self.inner
                .cursors
                .borrow_mut()
                .insert(cursor.as_ptr() as usize, CursorEntry { raw: cursor });
        }
        Ok(())
    }

    /// Give the keyboard focus to `id`.
    ///
    /// Sends the client the modifier state and the currently-held keys along
    /// with the enter, which is what stops a newly-focused client believing
    /// no keys are down when one is. Idempotent: focusing the already-focused
    /// surface sends nothing, so a compositor may call this on every geometry
    /// sync without churning leave/enter pairs at the client.
    ///
    /// `None` while a popup or a drag holds the keyboard, see
    /// [`focus_popup_keyboard`](Runtime::focus_popup_keyboard).
    ///
    /// `None` too if this runtime has no seat, no live toplevel with that id, or
    /// the toplevel is **not currently mapped**. The last case is the ledger
    /// entry this method exists to close: this crate's own model has no
    /// concept of "unmapped" visible to a by-id caller (an id resolves or it
    /// does not), but wlroots does — a toplevel can exist, and be announced,
    /// before its client ever attaches a buffer, and again after that buffer
    /// is withdrawn — and asking wlroots to focus an unmapped surface's
    /// keyboard is not something this crate lets through silently. Checked
    /// directly against `wlr_surface::mapped`, which is wlroots' own flag,
    /// rather than tracked separately here, so it can never drift out of
    /// step with the map/unmap events
    /// [`ToplevelHandler`](crate::ToplevelHandler) delivers.
    pub fn focus_toplevel_keyboard(&self, id: ToplevelId) -> Option<()> {
        // Input isolation: while the session is locked, no normal toplevel may
        // take keyboard focus, whatever a consumer asks for. This is one of
        // the two focus gates that make the lock safe — see
        // [`is_session_locked`](Runtime::is_session_locked).
        if self.is_session_locked() {
            return None;
        }
        let seat = *self.inner.seat.borrow();
        let seat = seat?;
        let entry = self.toplevel_entry(id)?;

        // SAFETY: a present entry names a live toplevel (its destroy callback
        // removes the entry before wlroots frees it), so `base->surface` is a
        // live surface. `wlr_seat_get_keyboard` returns null when no keyboard
        // is attached, which the enter call tolerates by taking no keycodes.
        unsafe {
            let base = (*entry.raw.as_ptr()).base;
            if base.is_null() {
                return None;
            }
            let surface = (*base).surface;
            if surface.is_null() {
                return None;
            }
            // The unmapped check: see this method's own doc for why.
            if !(*surface).mapped {
                return None;
            }
            if (*seat.as_ptr()).keyboard_state.focused_surface == surface {
                return Some(());
            }
            // A popup or drag grab would drop the enter, so there is no focus
            // change, and none to relay.
            if sys::wlr_seat_keyboard_has_grab(seat.as_ptr()) {
                return None;
            }
            // Relay text-input enter/leave off the focus change (decision #4),
            // before the seat notify so the outgoing surface is still current.
            self.relay_keyboard_focus(surface);
            self.enter_keyboard(seat, surface, sys::wlr_seat_keyboard_notify_enter);
        }
        Some(())
    }

    /// Give the keyboard focus to the popup `id`, whose client must have asked
    /// for it with `xdg_popup.grab`.
    ///
    /// xdg-shell promises that "the top most grabbing popup will always have
    /// keyboard focus", and wlroots leaves keeping that promise to the
    /// compositor: its popup grab holds the focus wherever it already is —
    /// normally on the surface the popup hangs off — and drops every enter
    /// sent through the seat's `notify` API, the other `focus_*` methods'
    /// included, until it ends. This method goes past the grab. The usual
    /// place to call it is [`ToplevelHandler::popup_mapped`](
    /// crate::ToplevelHandler::popup_mapped), and again for the popup beneath
    /// when the topmost one closes. Once the last is gone so is the grab, and
    /// the other `focus_*` methods work again.
    ///
    /// Otherwise as [`focus_toplevel_keyboard`](Runtime::focus_toplevel_keyboard):
    /// the same idempotence, and the same modifier and held-key replay.
    ///
    /// wlroots does not check the serial a grab is asked for with, so a client
    /// the user did nothing in is denied it: it must have the keyboard already,
    /// or the last click, touch, key press or drop, or an open menu. A
    /// panel that is clicked on qualifies, though it takes no keyboard itself,
    /// and so does the next menu it opens. Focusing a surface that is not a
    /// popup ends that, unless it gives back what a popup had.
    ///
    /// That is judged once, as the popup asks, and not again here. A denied
    /// grab ends as it is asked for, or goes back to the popup that has the
    /// keyboard, and the client is told. Close the popup when it is shown all
    /// the same, with [`dismiss_popup`](Runtime::dismiss_popup):
    /// [`popup_has_grab`](Runtime::popup_has_grab) tells.
    ///
    /// `None` if this runtime has no seat, the session is locked, there is no
    /// live popup with that id, the popup is not currently mapped, its client
    /// did not ask for a grab ([`Popup::grab_requested`]), that grab is over,
    /// as it is from a click outside on, though the popup may live longer, or
    /// was denied.
    pub fn focus_popup_keyboard(&self, id: PopupId) -> Option<()> {
        // Input isolation, as in `focus_toplevel_keyboard`.
        if self.is_session_locked() {
            return None;
        }
        let seat = *self.inner.seat.borrow();
        let seat = seat?;
        let raw = self.popup_raw(id)?;
        if !self.popup_has_grab(id) {
            return None;
        }

        // SAFETY: a present entry names a live popup (its destroy callback
        // removes the entry before wlroots frees it), so `base->surface` is a
        // live surface once the null checks pass. `wlr_seat_get_keyboard`
        // returns null when no keyboard is attached, which the enter call
        // tolerates by taking no keycodes.
        unsafe {
            if (*raw.as_ptr()).seat != seat.as_ptr() {
                return None;
            }
            let base = (*raw.as_ptr()).base;
            if base.is_null() {
                return None;
            }
            let grab = self.popup_grab(seat)?;
            // A drag may have taken the keyboard over.
            if (*seat.as_ptr()).keyboard_state.grab != &raw mut (*grab.as_ptr()).keyboard_grab {
                return None;
            }
            let surface = (*base).surface;
            if surface.is_null() || !(*surface).mapped {
                return None;
            }
            let focused = (*seat.as_ptr()).keyboard_state.focused_surface;
            let client = Self::surface_client(surface);
            if focused == surface {
                (*grab.as_ptr()).client = client;
                return Some(());
            }
            // wlroots hands the pointer to the last client that asked for a
            // grab, whether or not it got the keyboard.
            (*grab.as_ptr()).client = client;
            let before = self.inner.focus_before_popup.get().unwrap_or(focused);
            self.relay_keyboard_focus(surface);
            // For the rest of the chain, when this popup goes and leaves the
            // keyboard with nobody.
            self.record_input_client(surface);
            self.inner.focus_before_popup.set(Some(before));
            // Not `wlr_seat_keyboard_notify_enter`: the popup's own grab
            // swallows that one.
            self.enter_keyboard(seat, surface, sys::wlr_seat_keyboard_enter);
        }
        Some(())
    }

    /// Take the keyboard focus away from whatever has it.
    ///
    /// Harmless when nothing is focused, which matters: this is what every
    /// "nothing is focused now" path calls, unconditionally. While a popup or a
    /// drag holds the keyboard, it only takes it from a surface that is no
    /// longer mapped.
    pub fn clear_keyboard_focus(&self) {
        let seat = *self.inner.seat.borrow();
        let Some(seat) = seat else { return };
        // SAFETY: the seat is owned by the display and live for as long as
        // this runtime can be used, and a focused surface is a live one.
        unsafe {
            if sys::wlr_seat_keyboard_has_grab(seat.as_ptr()) {
                let focused = (*seat.as_ptr()).keyboard_state.focused_surface;
                if !focused.is_null() && !(*focused).mapped {
                    self.relay_keyboard_focus(std::ptr::null_mut());
                    // Not `notify`, which the grab swallows.
                    sys::wlr_seat_keyboard_clear_focus(seat.as_ptr());
                }
                return;
            }
        }
        // Drive text-input leave/deactivate off the focus loss *before* the
        // seat clears its focus, so the relay still sees the outgoing surface
        // (decision #4). Incoming is null: focus goes to nothing.
        self.relay_keyboard_focus(std::ptr::null_mut());
        // What gets it next does not get it back from a popup.
        self.inner.focus_before_popup.set(None);
        // SAFETY: the seat is owned by the display and live for as long as
        // this runtime can be used; the call is a no-op when nothing has
        // focus.
        unsafe { sys::wlr_seat_keyboard_notify_clear_focus(seat.as_ptr()) };
    }

    /// Look up the `wl_client` owning `surface`, or null when `surface` is null
    /// (or has no resource). Mirrors the `wl_resource_get_client` reach-through
    /// `on_new_text_input` uses, since the wlroots bindings do not expose it.
    ///
    /// # Safety
    /// `surface`, when non-null, must be a live `wlr_surface` whose `resource`
    /// (when non-null) is a live `wl_resource`; the call only reads it.
    pub(crate) unsafe fn surface_client(surface: *mut sys::wlr_surface) -> *mut sys::wl_client {
        use sys::wayland_sys::ffi_dispatch;
        // As in `remove_fd` above (and `display.rs`'s `wl_display_create`
        // site): `ffi_dispatch!`'s `dlopen` expansion never references the
        // glob-imported name, so the import is unused there — `allow`, not
        // `expect`, since the default non-`dlopen` build genuinely uses it.
        // Do not "upgrade" this to `expect`.
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        if surface.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: caller guarantees a non-null `surface` is live.
        let resource = unsafe { (*surface).resource };
        if resource.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `resource` is a live `wl_resource`; `wl_resource_get_client`
        // only reads it and returns its owning client.
        unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_get_client,
                resource
            )
        }
    }

    /// Drive text-input enter/leave off a keyboard-focus change (decision #4).
    ///
    /// `new_surface` is the surface about to gain keyboard focus, or null on
    /// clear. Called from each keyboard-focus mutator *before* it notifies the
    /// seat, so the seat's current `focused_surface` is still the outgoing one.
    ///
    /// Outgoing: every text-input whose client owns the outgoing surface gets a
    /// `leave`, and if the IME was activated for one of them it is deactivated.
    /// Incoming: every text-input whose client owns `new_surface` gets an
    /// `enter`. Activation waits for that text-input's own `enable` (decision
    /// #5), so no `send_activate` here.
    ///
    /// The leave-path deactivate sends but never notifies: this type holds no
    /// `Session`, so it has no dispatcher to emit
    /// `Event::InputMethodDeactivated` through. Callers with a session
    /// (`on_new_session_lock`, `on_session_lock_destroy`) snapshot
    /// [`Runtime::input_method_active`] around their focus pull and emit when
    /// it settled a deactivate; compositor-driven `focus_*` calls stay silent.
    pub(crate) fn relay_keyboard_focus(&self, new_surface: *mut sys::wlr_surface) {
        let Some(seat) = *self.inner.seat.borrow() else {
            return;
        };
        // SAFETY: the seat is owned by the display and live for the runtime's
        // lifetime; reading `keyboard_state.focused_surface` is a field read.
        let old_surface = unsafe { (*seat.as_ptr()).keyboard_state.focused_surface };
        if old_surface == new_surface {
            return;
        }
        // Collect the session keys to drive while holding the tables, then
        // release every borrow before emitting below: no borrow crosses FFI.
        // `leaving` is in table order — the wire order the old loop sent in —
        // and `driving` names the leaving key the IME is activated for, if
        // any, so the emit loop replays the old leave→deactivate→done→leave
        // order exactly.
        let mut leaving: Vec<usize> = Vec::new();
        // The user's attention goes with the focus, unless it comes back from
        // a popup. `focus_popup_keyboard` sets both again for one it focuses.
        if !new_surface.is_null() && self.inner.focus_before_popup.take() != Some(new_surface) {
            *self.inner.last_input_client.borrow_mut() = None;
        }
        let mut driving: Option<usize> = None;
        if !old_surface.is_null() {
            // SAFETY: a live focused surface carries a live resource.
            let old_client = unsafe { Self::surface_client(old_surface) };
            if !old_client.is_null() {
                let tis = self.inner.text_inputs.borrow();
                let im = self.inner.input_method.borrow();
                for (key, ti) in tis.iter() {
                    if ti.client != old_client {
                        continue;
                    }
                    // `focused_surface` (the wlroots C field) is the single
                    // source of truth for "is this text-input entered".
                    // `send_leave` asserts it is non-null, so a text-input
                    // that was never entered on `old_surface` — one created on
                    // an already-focused window, say — must be skipped
                    // entirely: no leave, no paired IME-deactivate. Only leave
                    // the text-input actually entered on the surface being left.
                    // SAFETY: `ti.raw` names a live text-input — its destroy
                    // listener removes the entry before wlroots frees it; this
                    // is a field read.
                    let entered_surface = unsafe { (*ti.raw.as_ptr()).focused_surface };
                    if entered_surface != old_surface {
                        continue;
                    }
                    leaving.push(*key);
                    if im
                        .as_ref()
                        .is_some_and(|entry| entry.focused_text_input == Some(*key))
                    {
                        driving = Some(*key);
                    }
                }
            }
        }

        // Incoming: collect the keys to enter, in the same table order the
        // old loop sent in.
        let mut entering: Vec<usize> = Vec::new();
        if !new_surface.is_null() {
            // SAFETY: the incoming surface is live (checked by the caller).
            let new_client = unsafe { Self::surface_client(new_surface) };
            if !new_client.is_null() {
                let tis = self.inner.text_inputs.borrow();
                for (key, ti) in tis.iter() {
                    if ti.client != new_client {
                        continue;
                    }
                    // Defensive dedup: skip a text-input already entered on
                    // `new_surface` to avoid a redundant re-enter. `focused_surface`
                    // is the source of truth for whether it is already entered.
                    // SAFETY: `ti.raw` is live; this is a field read.
                    let entered_surface = unsafe { (*ti.raw.as_ptr()).focused_surface };
                    if entered_surface == new_surface {
                        continue;
                    }
                    entering.push(*key);
                }
            }
        }

        // Emit phase: every borrow above has ended. Each session resolves its
        // own object and no-ops when stale. The entries cannot empty between
        // collect and emit — nothing re-enters on this thread — so every
        // collected key still resolves.
        for key in leaving {
            if let Some(entered) = EnteredTextInput::of(self, key) {
                // SAFETY: `entered` resolved a live text-input whose
                // `focused_surface` was non-null (equal to `old_surface`) when
                // collected above, so the wlroots leave-assertion holds.
                entered.send_leave();
            }
            if driving == Some(key) {
                // The IME was activated for this text-input: deactivate it,
                // then clear the back-reference so it never points at a stale
                // key. Cleared before emitting — the borrow must end before
                // the sends — while the wire order (leave, deactivate, done)
                // matches the old loop exactly.
                {
                    let mut im = self.inner.input_method.borrow_mut();
                    if let Some(entry) = im.as_mut()
                        && entry.focused_text_input == Some(key)
                    {
                        entry.focused_text_input = None;
                    }
                }
                if let Some(activation) = ImeActivation::of(self) {
                    activation.deactivate();
                }
            }
        }
        for key in entering {
            if let Some(entered) = EnteredTextInput::of(self, key) {
                // SAFETY: `entered` resolved a live text-input; `new_surface`
                // is the live incoming surface.
                unsafe { entered.send_enter(new_surface) };
            }
        }
    }

    /// The topmost **toplevel** at scene coordinates `(x, y)`, and the
    /// position of `(x, y)` **within that toplevel** — relative to the same
    /// origin [`set_toplevel_position`](Runtime::set_toplevel_position) sets,
    /// so a caller that has just been handed a click never has to look the
    /// window's position up and subtract it itself.
    ///
    /// Both halves name the same thing on purpose. `wlr_scene_node_at`'s own
    /// out-parameters are relative to the *leaf node it struck* — a
    /// subsurface's or a popup's buffer node, several levels below the
    /// toplevel's root — which is a different surface from the one the
    /// returned id names whenever the hit is not on the toplevel's own
    /// buffer. Reporting those raw would make the tuple mean two
    /// unrelated things at once, and a caller computing a drag offset from
    /// them would see the window jump the moment a click landed on a
    /// client-side decoration. The leaf offset is subtracted back out here:
    /// the toplevel's scene tree is a direct child of `toplevel_band` (see
    /// `backend.rs`'s `wlr_scene_xdg_surface_create` call), and
    /// `toplevel_band` itself is never repositioned away from the scene
    /// root's own origin (see `Graphics::background_band`'s doc), so its
    /// node's `x`/`y` *are* still its scene-absolute origin, and `(x, y)`
    /// minus that is the window-relative position regardless of how deep
    /// the struck leaf was.
    ///
    /// This is **not** the method pointer forwarding uses, and a caller must
    /// not build one out of it: notifying the toplevel's own root surface
    /// when the hit landed on a popup delivers the click to the wrong
    /// surface (a popup menu gets no input at all). `backend.rs` uses
    /// `leaf_surface_at` for that, which resolves the actual struck surface.
    /// This method answers "which window, and where in it" — raising,
    /// focusing or starting a move on whatever is under the pointer.
    ///
    /// Walks the scene with `wlr_scene_node_at` and then walks *up* from
    /// whatever node it found to the tree this crate created for a toplevel.
    ///
    /// `None` when nothing is there, which includes hitting the background
    /// rect, and when [`init_graphics`](Runtime::init_graphics) has not run
    /// (there is no scene to test against).
    pub fn toplevel_at(&self, x: f64, y: f64) -> Option<(ToplevelId, f64, f64)> {
        // Input isolation: while the session is locked, no normal toplevel is
        // ever "under the pointer" as far as click-to-focus/raise/move is
        // concerned — only lock surfaces exist to the pointer, and they carry
        // no [`ToplevelId`]. Returning `None` unconditionally here keeps a
        // consumer's own pointer routing from ever resolving a toplevel while
        // locked, the pointer half of the same guarantee the keyboard gates
        // give. Pointer *forwarding* to the lock surface itself still works —
        // that goes through [`leaf_surface_at`](Runtime::leaf_surface_at),
        // which is restricted to the lock band rather than disabled.
        if self.is_session_locked() {
            return None;
        }
        let scene = self.scene_ptr()?;
        let mut nx = 0.0;
        let mut ny = 0.0;
        // SAFETY: the scene is this runtime's own and outlives the call; the
        // two out-parameters are live stack locals.
        let node = unsafe {
            sys::wlr_scene_node_at(
                &raw mut (*scene.as_ptr()).tree.node,
                x,
                y,
                &raw mut nx,
                &raw mut ny,
            )
        };
        if node.is_null() {
            return None;
        }
        // `nx`/`ny` are leaf-relative and deliberately go unused: see this
        // method's own doc for why they are not what a caller is given.
        let _ = (nx, ny);

        // The borrow is taken and released inside the loop rather than held
        // across it: nothing in the loop calls out, but the rule is absolute.
        // SAFETY: `node` is a live node in this scene, and every `parent`
        // pointer in a scene is either a live tree or null at the root.
        let mut tree = unsafe { (*node).parent };
        while !tree.is_null() {
            let found = self
                .inner
                .tree_to_toplevel
                .borrow()
                .get(&(tree as usize))
                .copied();
            if let Some(id) = found {
                // SAFETY: `tree` is a live scene tree — it is in this
                // runtime's table, whose entries are removed when the
                // toplevel is destroyed, and it was just reached by walking
                // live parent pointers.
                let (tx, ty) = unsafe { ((*tree).node.x, (*tree).node.y) };
                return Some((id, x - f64::from(tx), y - f64::from(ty)));
            }
            // SAFETY: as above.
            tree = unsafe { (*tree).node.parent };
        }
        None
    }

    /// The drag icon's current layout position, if a drag with a visible icon
    /// is in progress. `None` when no drag is active, or the active drag
    /// carries no icon. Intended for tests asserting the icon renders and
    /// tracks the input; the position is the scene node's layout coordinates
    /// (`wlr_scene_node_coords`).
    ///
    /// Contrary to what an earlier revision of this doc claimed,
    /// `wlr_scene_drag_icon` does **not** self-track the pointer/touch
    /// position — verified against wlroots 0.20.2's own C source, its only
    /// reposition listener fires on the icon surface's own buffer-commit
    /// deltas, never on cursor motion. Left alone, the icon renders once at
    /// `(0, 0)` and never moves. So this crate repositions the node itself,
    /// on every pointer/touch motion, for as long as a drag icon is active —
    /// see `backend.rs`'s `on_pointer_motion`, `on_pointer_motion_absolute`,
    /// and [`inject_touch_motion`](Runtime::inject_touch_motion), all three
    /// of which call `reposition_drag_icon` (crate-internal)
    /// with the cursor's/touch point's own layout coordinates after updating
    /// them. A `Some` returned here always reflects that live position, not
    /// a stale snapshot from when the drag started. The icon's own hotspot
    /// offset is applied separately, by wlroots' internal `surface_tree`
    /// commit handler on the node this tree parents — this crate positions
    /// the *outer* tree at the raw cursor, matching tinywl's own
    /// `wlr_scene_node_set_position(&drag_icon->node, cursor->x, cursor->y)`.
    pub fn drag_icon_position(&self) -> Option<(i32, i32)> {
        let tree = (*self.inner.drag_icon_tree.borrow())?;
        let mut lx = 0;
        let mut ly = 0;
        // SAFETY: a `Some` stored here is always a live `wlr_scene_tree` —
        // `backend.rs`'s `on_start_drag` populates this cell with the tree
        // `wlr_scene_drag_icon_create` just returned, and the destroy
        // listener it registers on the icon's `events.destroy` clears the
        // cell back to `None` before wlroots frees the tree. Reads only
        // ever happen on the thread driving this runtime's event loop, the
        // same thread every listener above runs on, so there is no window in
        // which this could observe a tree mid-teardown.
        let found = unsafe {
            sys::wlr_scene_node_coords(&raw mut (*tree.as_ptr()).node, &raw mut lx, &raw mut ly)
        };
        found.then_some((lx, ly))
    }

    /// Move the drag-icon scene node to `(x, y)` — layout coordinates, the
    /// same space [`drag_icon_position`](Runtime::drag_icon_position) reads
    /// back — if a drag icon is currently active. A no-op with no active
    /// drag icon.
    ///
    /// Called from `backend.rs`'s `on_pointer_motion`/
    /// `on_pointer_motion_absolute` and from
    /// [`inject_touch_motion`](Runtime::inject_touch_motion), each time
    /// *after* they have already updated the cursor's/touch point's own
    /// position for the motion, with that same freshly-updated position —
    /// this is the fix for `wlr_scene_drag_icon` not self-tracking input;
    /// see [`drag_icon_position`](Runtime::drag_icon_position)'s own doc for
    /// the full story. `pub(crate)`, not part of this crate's public
    /// surface: a consumer never calls this directly, it is wired into the
    /// crate's own motion handlers.
    pub(crate) fn reposition_drag_icon(&self, x: i32, y: i32) {
        // The `NonNull` is copied out and the borrow dropped *before* the
        // FFI call, rather than held across it: `wlr_scene_node_set_position`
        // does not re-enter this crate today, but nothing about this method
        // depends on that staying true, and every other call site in this
        // crate that touches a `RefCell`-guarded pointer across an FFI call
        // follows the same "copy out, then call" discipline to avoid a
        // future re-entrant borrow panicking.
        let Some(tree) = *self.inner.drag_icon_tree.borrow() else {
            return;
        };
        // SAFETY: `tree` is a live `wlr_scene_tree` for the same reason
        // `drag_icon_position`'s SAFETY comment gives — a `Some` here is
        // always live, guaranteed by the destroy listener `on_start_drag`
        // registers on the icon's own `events.destroy`.
        unsafe { sys::wlr_scene_node_set_position(&raw mut (*tree.as_ptr()).node, x, y) };
    }

    /// The actual surface under `(x, y)`, and the position within *that*
    /// surface — as opposed to [`toplevel_at`](Runtime::toplevel_at), which
    /// answers "which window, and where in that window". A hit on a popup
    /// belonging to a toplevel is reported here as the popup's own surface
    /// and the popup's own local coordinates; `toplevel_at` reports the
    /// owning window and a position relative to the window.
    ///
    /// A hit inside a subsurface or a popup lands on a different
    /// `wlr_surface` than the toplevel's own root, at different local
    /// coordinates; this resolves the node `wlr_scene_node_at` struck all
    /// the way down to the specific surface it belongs to
    /// (`wlr_scene_buffer_from_node` then `wlr_scene_surface_try_from_buffer`
    /// — the pattern wlroots' own `tinywl` uses), which is what pointer
    /// forwarding needs: notifying the wrong surface either loses the input
    /// entirely (a popup menu that never receives a click) or delivers it at
    /// a skewed offset (a subsurface notified with its parent's coordinates).
    ///
    /// `None` when nothing is there, or the struck node is not a buffer —
    /// confirmed against wlroots 0.20's own `wlr_scene.c`, a hit can also
    /// land on a `WLR_SCENE_NODE_RECT` (this crate's own background rect,
    /// say), which `wlr_scene_buffer_from_node` documents itself as
    /// undefined behaviour to call on — or the buffer is not backed by any
    /// surface at all.
    pub(crate) fn leaf_surface_at(
        &self,
        x: f64,
        y: f64,
    ) -> Option<(*mut sys::wlr_surface, f64, f64)> {
        let scene = self.scene_ptr()?;
        let mut nx = 0.0;
        let mut ny = 0.0;
        // Input isolation: while the session is locked, restrict the hit test
        // to the lock band, so the only surfaces the pointer can ever resolve
        // to are the locker's own — a normal toplevel or layer surface under
        // the cursor is never returned, and so never receives pointer
        // enter/motion (this method is the sole pointer-focus path, via
        // `backend.rs`'s `enter_surface_under_cursor`). The lock band's own
        // node is the hit-test root then; unlocked, it is the scene root as
        // before. If there is no lock band (graphics never initialised) while
        // somehow locked, nothing is hittable and the pointer resolves to
        // nothing — fail closed.
        let root = if self.is_session_locked() {
            let lock_band = self.band_ptr(Band::Lock)?;
            // SAFETY: `lock_band` is this runtime's own scene tree from
            // `init_graphics`, live for the call.
            unsafe { &raw mut (*lock_band.as_ptr()).node }
        } else {
            // SAFETY: the scene is this runtime's own and outlives the call.
            unsafe { &raw mut (*scene.as_ptr()).tree.node }
        };
        // SAFETY: `root` is a live scene node (either the scene root or the
        // lock band, both this runtime's own); the two out-parameters are live
        // stack locals.
        let node = unsafe { sys::wlr_scene_node_at(root, x, y, &raw mut nx, &raw mut ny) };
        if node.is_null() {
            return None;
        }
        // SAFETY: `node` is a live node in this scene (just returned by
        // `wlr_scene_node_at` above); reading `type_` is always sound, and
        // the check below is exactly what makes the following
        // `wlr_scene_buffer_from_node` call legal — its own doc requires the
        // node to represent a `wlr_scene_buffer`, which only
        // `WLR_SCENE_NODE_BUFFER` does (a hit can also land on
        // `WLR_SCENE_NODE_RECT`, per `wlr_scene.c`'s own hit-test
        // candidates, which this guards against).
        unsafe {
            if (*node).type_ != sys::wlr_scene_node_type::WLR_SCENE_NODE_BUFFER {
                return None;
            }
            let buffer = sys::wlr_scene_buffer_from_node(node);
            let scene_surface = sys::wlr_scene_surface_try_from_buffer(buffer);
            if scene_surface.is_null() {
                // A buffer node not backed by a surface at all (a plain
                // texture, say) — nothing for the seat to notify.
                return None;
            }
            let surface = (*scene_surface).surface;
            if surface.is_null() {
                return None;
            }
            Some((surface, nx, ny))
        }
    }

    /// The surface under `(x, y)`, or the one that it is a subsurface of.
    fn root_surface_at(&self, x: f64, y: f64) -> Option<*mut sys::wlr_surface> {
        let (surface, _, _) = self.leaf_surface_at(x, y)?;
        // SAFETY: the hit test only returns live surfaces.
        Some(unsafe { sys::wlr_surface_get_root_surface(surface) })
    }

    /// The popup that a click at `(x, y)` goes to, if it goes to one rather
    /// than to its window, or to anything else. `None` while the session is
    /// locked.
    ///
    /// [`toplevel_at`](Runtime::toplevel_at) answers with the popup's window.
    pub fn popup_at(&self, x: f64, y: f64) -> Option<PopupId> {
        let surface = self.root_surface_at(x, y)?;
        let popups = self.inner.popups.borrow();
        let hit = popups.iter().find(|(_, entry)| {
            // SAFETY: a present entry names a live popup.
            unsafe {
                let base = (*entry.raw.as_ptr()).base;
                !base.is_null() && (*base).surface == surface
            }
        });
        hit.map(|(id, _)| *id)
    }

    /// The X11 window that a click at `(x, y)` goes to, if it goes to one.
    /// `None` while the session is locked. A window that lets clicks through is
    /// not one.
    #[cfg(wlr_has_xwayland)]
    pub fn xwayland_surface_at(&self, x: f64, y: f64) -> Option<XwaylandSurfaceId> {
        let surface = self.root_surface_at(x, y)?;
        let windows = self.inner.xwayland_surfaces.borrow();
        // SAFETY: a present entry names a live X11 window.
        let mut hit = windows
            .iter()
            .filter(|(_, entry)| unsafe { (*entry.raw.as_ptr()).surface } == surface);
        hit.next().map(|(id, _)| *id)
    }

    /// The layer surface that a click at `(x, y)` goes to, if it goes to one,
    /// and not to a popup of it. `None` while the session is locked.
    pub fn layer_surface_at(&self, x: f64, y: f64) -> Option<LayerSurfaceId> {
        let surface = self.root_surface_at(x, y)?;
        let layers = self.inner.layer_surfaces.borrow();
        // SAFETY: a present entry names a live layer surface.
        let mut hit = layers
            .iter()
            .filter(|(_, entry)| unsafe { (*entry.raw.as_ptr()).surface } == surface);
        hit.next().map(|(id, _)| *id)
    }

    /// Test-only: synthesize a touch-down at `(x, y)` so a headless test can
    /// drive a touch drag. Resolves the struck surface and its local
    /// coordinates via [`leaf_surface_at`](Runtime::leaf_surface_at) — the
    /// same hit test pointer forwarding uses — and forwards to
    /// `wlr_seat_touch_notify_down`, which defers to any active touch grab.
    /// Returns the down serial (a valid touch grab serial) on success,
    /// `None` when there is no seat or nothing under `(x, y)`.
    ///
    /// No production caller — there is no virtual-touch Wayland protocol,
    /// so this exists solely for a headless harness to synthesize touch
    /// input in tests.
    #[doc(hidden)]
    pub fn inject_touch_down(&self, x: f64, y: f64, id: i32, time_msec: u32) -> Option<u32> {
        self.notify_seat_activity();
        self.seat_ptr()?;
        let (surface, sx, sy) = self.leaf_surface_at(x, y)?;
        // SAFETY: `surface` was just resolved from a hit test against this
        // runtime's own live scene and is therefore live and non-null —
        // `leaf_surface_at` answers `None` for a miss — which is what
        // `TouchFrame::send_down` requires.
        Some(unsafe { TouchFrame::of(self).send_down(surface, time_msec, id, sx, sy) })
    }

    /// Test-only: synthesize a touch-motion to `(x, y)` for the touch point
    /// `id`, continuing a drag started with
    /// [`inject_touch_down`](Runtime::inject_touch_down). Re-resolves the
    /// surface-local coordinates at the new position via
    /// [`leaf_surface_at`](Runtime::leaf_surface_at) and forwards to
    /// `wlr_seat_touch_notify_motion`. It also calls
    /// `wlr_seat_touch_point_focus` first, so the touch point's focus
    /// surface tracks whatever is under it as it moves — required for a
    /// drag, whose destination surface differs from the touch-down one
    /// (see the SAFETY note for detail).
    ///
    /// `wlr_seat_touch_notify_motion` takes no surface parameter — it
    /// addresses the touch point `id` already registered by the matching
    /// `notify_down` and delivers to whichever client owns it. When `(x,
    /// y)` has moved off every surface, there is nothing to resolve
    /// coordinates against, so this is a deliberate no-op rather than
    /// notifying with stale or zeroed coordinates: a drag that exits scene
    /// bounds simply stops updating position until it re-enters one.
    ///
    /// No production caller — see [`inject_touch_down`](Runtime::inject_touch_down).
    #[doc(hidden)]
    pub fn inject_touch_motion(&self, x: f64, y: f64, id: i32, time_msec: u32) {
        self.notify_seat_activity();
        let Some(seat) = self.seat_ptr() else {
            return;
        };
        let Some((surface, sx, sy)) = self.leaf_surface_at(x, y) else {
            return;
        };
        // SAFETY: `seat` is this runtime's own live seat; `surface` was
        // just resolved from a hit test against this runtime's own live
        // scene and is therefore live too; `sx`/`sy` are read by value and
        // not retained.
        //
        // `wlr_seat_touch_point_focus` first: unlike a pointer, a touch
        // point's `focus_surface` is not recomputed on every motion --
        // `wlr_seat_touch_notify_motion` alone keeps delivering to whatever
        // surface last held focus (the down surface, absent a call here),
        // which is fine for plain touch input but wrong for a drag, where
        // the destination surface under the point changes as it moves.
        // Calling this every motion (not only when the surface changes) is
        // deliberate and cheap -- wlroots' own touch_point_focus is a no-op
        // when `surface` already matches the point's current focus, so this
        // just keeps `focus_surface`/`sx`/`sy` in sync with the hit test
        // unconditionally rather than this crate tracking "did it change"
        // itself and risking drift from wlroots' own idea of the same
        // question.
        //
        // Focus bookkeeping, not a client forward, so it stays a direct
        // call: the motion itself goes through the frame below, keeping the
        // "only path to `send_motion`" claim true.
        unsafe {
            sys::wlr_seat_touch_point_focus(seat.as_ptr(), surface, time_msec, id, sx, sy);
        }
        TouchFrame::of(self).send_motion(time_msec, id, sx, sy);

        // `(x, y)` are already layout coordinates — this method's own doc
        // says so — so no conversion is needed before handing them to
        // `reposition_drag_icon`, unlike the pointer motion handlers, which
        // read layout coordinates back out of `wlr_cursor` first. `.round()`,
        // not truncation: matches the pointer handlers, and for the same
        // reason — truncating toward zero on an f64 that lands just under a
        // whole pixel leaves the icon a pixel short of where the point
        // actually is.
        self.reposition_drag_icon(x.round() as i32, y.round() as i32);
    }

    /// Test-only: synthesize a touch-up for the touch point `id`, ending a
    /// drag started with [`inject_touch_down`](Runtime::inject_touch_down).
    /// Forwards to `wlr_seat_touch_notify_up`, which defers to any active
    /// touch grab and removes the touch point. A no-op when there is no
    /// seat.
    ///
    /// No production caller — see [`inject_touch_down`](Runtime::inject_touch_down).
    #[doc(hidden)]
    pub fn inject_touch_up(&self, id: i32, time_msec: u32) {
        self.notify_seat_activity();
        if self.seat_ptr().is_none() {
            return;
        }
        // The up serial cites nothing in this crate (the drag path cites
        // down serials, not up ones), so it is discarded here — the same
        // reason `PointerFrame::send_button` discards its own.
        TouchFrame::of(self).send_up(time_msec, id);
    }

    /// Where the cursor is, in scene coordinates. `(0.0, 0.0)` with no seat.
    pub fn pointer_position(&self) -> (f64, f64) {
        let cursor = *self.inner.cursor.borrow();
        let Some(cursor) = cursor else {
            return (0.0, 0.0);
        };
        // SAFETY: the cursor was created by `create_seat` and lives as long
        // as this runtime.
        unsafe { ((*cursor.as_ptr()).x, (*cursor.as_ptr()).y) }
    }

    pub(crate) fn seat_ptr(&self) -> Option<NonNull<sys::wlr_seat>> {
        *self.inner.seat.borrow()
    }

    pub(crate) fn cursor_ptr(&self) -> Option<NonNull<sys::wlr_cursor>> {
        *self.inner.cursor.borrow()
    }

    /// Push `shape` at the `wlr_cursor`, where `None` means the crate's
    /// default `left_ptr` image and `Some(s)` the xcursor
    /// `wlr_cursor_shape_v1_name(s)` names.
    ///
    /// Loads the theme on the first call — lazily, from a pointer event
    /// rather than eagerly in `create_seat`, so a consumer that never gets a
    /// pointer device never touches the filesystem for a theme it does not
    /// need — and then short-circuits when the same value is already
    /// applied.
    ///
    /// The theme load is deliberately *above* the short-circuit: a load that
    /// failed must be retried on the next pointer event, and with nothing
    /// named `applied_cursor` reaches its steady state after one call, so a
    /// short-circuit placed first would make the retry unreachable and leave
    /// a themeless system with no cursor image forever.
    ///
    /// A no-op with no seat: there is no `wlr_cursor`/`wlr_xcursor_manager`
    /// pair to set an image on before [`Runtime::create_seat`] has run.
    fn apply_cursor(&self, shape: Option<CursorShape>) {
        let (Some(cursor), Some(xcursor)) = (self.cursor_ptr(), *self.inner.xcursor.borrow())
        else {
            return;
        };
        if !self.inner.cursor_image_loaded.get() {
            // The `bool` is the load's own success. Latching `true`
            // regardless would turn a themeless system (no cursor theme
            // installed, or `XCURSOR_THEME` naming one that is not there)
            // into a permanent no-image cursor, because no later call would
            // ever retry the load.
            //
            // No log on failure: this crate binds no Rust-side logging
            // symbol (wlroots' own `wlr_log` is a `static inline` macro over
            // an unbound `_wlr_log`, and the crate deliberately has no
            // `log`/`tracing` dependency), so the retry *is* the report — a
            // theme that appears later is picked up.
            //
            // SAFETY: `xcursor` was created by `create_seat` and lives as
            // long as this runtime; `wlr_xcursor_manager_load` is safe to
            // call more than once (idempotent per its own header doc).
            if unsafe { sys::wlr_xcursor_manager_load(xcursor.as_ptr(), 1.0) } {
                self.inner.cursor_image_loaded.set(true);
            }
        }
        if self.inner.applied_cursor.get() == Some(shape) {
            return;
        }
        // SAFETY: both pointers were created together by `create_seat` and
        // live as long as this runtime. `wlr_cursor_shape_v1_name` returns a
        // pointer into a static, null-terminated table for every shape
        // `CursorShape::to_raw` can produce — it never returns null for a
        // value this crate's own enum encodes. `wlr_cursor_set_xcursor` is
        // safe to call unconditionally.
        unsafe {
            let name = match shape {
                Some(shape) => sys::wlr_cursor_shape_v1_name(shape.to_raw()),
                None => c"left_ptr".as_ptr(),
            };
            sys::wlr_cursor_set_xcursor(cursor.as_ptr(), xcursor.as_ptr(), name);
        }
        self.inner.applied_cursor.set(Some(shape));
        // The single funnel for theme-image sets, so the snapshot records
        // here: `CursorState.image` cannot drift from what wlroots shows.
        self.inner.cursor_image.set(CursorImage::Xcursor);
    }

    /// Make sure the cursor has an image, loading the default xcursor theme
    /// on the first call and setting the `left_ptr` image whenever the
    /// cursor has none. Called from every pointer motion/button callback in
    /// `backend.rs` rather than once at `create_seat` time, so a consumer
    /// that never gets a pointer device pays nothing for a theme it never
    /// needed.
    ///
    /// "Whenever the cursor has none" is load-bearing: a shape named through
    /// [`Runtime::set_cursor_shape`] survives every pointer motion until the
    /// pointer focus changes (`backend.rs`'s `on_pointer_focus_change`) or
    /// the consumer names [`CursorShape::Default`]. Before 0.20.26 this
    /// forced `left_ptr` unconditionally, so a named shape lived exactly
    /// until the client's next motion event.
    ///
    /// A no-op with no seat.
    pub(crate) fn ensure_cursor_image(&self) {
        self.apply_cursor(self.inner.named_cursor.get());
    }

    /// Set the cursor image to the xcursor `wlr_cursor_shape_v1_name(shape)`
    /// names, loaded from the theme [`Runtime::create_seat`] already set up.
    /// The intended caller is a compositor's own
    /// [`crate::SeatHandler::request_set_shape`] override, applying the shape
    /// a `cursor-shape-v1` client asked for.
    ///
    /// The shape *persists*: it survives every subsequent pointer motion and
    /// button event, and is reset — to the default `left_ptr` — only when
    /// wlroots' pointer focus moves to a different surface (or to none at
    /// all, which is what a client disconnecting produces), or when a caller
    /// names [`CursorShape::Default`] here. A consumer therefore never has
    /// to hit-test its own model geometry to work out when to "un-set" a
    /// client's cursor. Read the current state back with
    /// [`Runtime::cursor_shape`].
    ///
    /// [`CursorShape::Default`] is the one shape that does not become the
    /// named cursor: it *clears* the named cursor, restoring exactly the
    /// pre-0.20.26 behaviour for a consumer that never names anything else.
    /// `CursorShape::Pointer` is a distinct shape — `cursor-shape-v1`
    /// defines it as "pointer that indicates a link or another interactive
    /// element", i.e. the hand cursor — not an alias for
    /// [`CursorShape::Default`], so it persists like any other named shape.
    ///
    /// Naming the shape that is already the named cursor is a no-op.
    ///
    /// The focus-change reset described above is installed only if
    /// [`Runtime::create_seat`] ran *before* the backend registered this
    /// run's listeners; a seat created later gets shape persistence but no
    /// reset, and its consumer is back to deciding for itself when a named
    /// shape stops applying. This is the same pre-existing ordering
    /// constraint the seat's other signals live under —
    /// `request_set_cursor`, `request_set_selection` and `start_drag` are
    /// likewise only wired for a seat that already exists at registration
    /// time — so a compositor that creates its seat in `main` before running
    /// the backend, which is the documented shape of a consumer, is
    /// unaffected.
    ///
    /// A no-op with no seat — mirrors `Runtime::ensure_cursor_image`'s own
    /// "no seat, nothing to set" rule, for the same reason: there is no
    /// `wlr_cursor`/`wlr_xcursor_manager` pair to set an image on before
    /// [`Runtime::create_seat`] has run.
    pub fn set_cursor_shape(&self, shape: CursorShape) {
        if self.cursor_ptr().is_none() {
            return;
        }
        let named = match shape {
            CursorShape::Default => None,
            shape => Some(shape),
        };
        if self.inner.named_cursor.get() == named && self.inner.applied_cursor.get().is_some() {
            return;
        }
        self.inner.named_cursor.set(named);
        self.apply_cursor(named);
    }

    /// The shape a `cursor-shape-v1` client named through
    /// [`Runtime::set_cursor_shape`] and that is still in force, or `None`
    /// when the cursor is showing the default `left_ptr` image.
    ///
    /// This is the crate's own record of the state described on
    /// [`Runtime::set_cursor_shape`]: it goes back to `None` on a
    /// pointer-focus change and on [`CursorShape::Default`], so a consumer
    /// can render or assert on "is a client naming the cursor right now?"
    /// without tracking focus itself.
    pub fn cursor_shape(&self) -> Option<CursorShape> {
        self.inner.named_cursor.get()
    }

    /// Drop any named cursor and go back to the default `left_ptr` image.
    ///
    /// Called from `backend.rs`'s `on_pointer_focus_change` — wlroots emits
    /// `wlr_seat.pointer_state.events.focus_change` both when the pointer
    /// enters a different surface and when it leaves for none at all
    /// (including when the naming client dies, since wlroots clears pointer
    /// focus as part of tearing a client's surfaces down), so this one hook
    /// covers every way the shape a client named stops applying.
    pub(crate) fn reset_named_cursor(&self) {
        if self.inner.named_cursor.get().is_none() {
            return;
        }
        self.inner.named_cursor.set(None);
        self.apply_cursor(None);
    }

    /// Test-only: what was last handed to `wlr_cursor_set_xcursor`, in
    /// `named_cursor`'s encoding (`Some(None)` = the default `left_ptr`,
    /// outer `None` = nothing applied yet).
    ///
    /// `#[cfg(test)]` rather than exported: the image actually on the cursor
    /// is wlroots' private state (`wlr_cursor.state` is `WLR_PRIVATE`), so
    /// this is the only way for a test to distinguish "`ensure_cursor_image`
    /// left the named shape alone" from "it stomped it back to `left_ptr`",
    /// which is the whole point of the 0.20.26 change. Consumers get
    /// [`Runtime::cursor_shape`], which is about intent rather than about
    /// which FFI calls were made.
    #[cfg(test)]
    pub(crate) fn applied_cursor(&self) -> Option<Option<CursorShape>> {
        self.inner.applied_cursor.get()
    }

    /// The id of this runtime's cursor, or `None` before
    /// [`create_seat`](Runtime::create_seat) has run (and after the seat —
    /// and with it the cursor — is destroyed). The handle
    /// [`try_cursor`](Runtime::try_cursor) resolves; a consumer that only
    /// wants the aggregate state calls [`cursor_state`](Runtime::cursor_state)
    /// instead and never needs this.
    pub fn cursor_id(&self) -> Option<CursorId> {
        let (&key, _) = self.inner.cursors.borrow().iter().next()?;
        Some(CursorId(key))
    }

    /// The cursor's aggregate state, or `None` when no cursor is tracked
    /// (no seat yet, or the seat destroyed). `None` mirrors the IME and
    /// keyboard readers' miss shape.
    pub fn cursor_state(&self) -> Option<CursorState> {
        let id = self.cursor_id()?;
        self.try_cursor(id)
    }

    /// The cursor's aggregate state behind `id`, or `None` for an unknown
    /// id. Miss `None` matches every other by-id accessor in this crate
    /// (FIX-3): a deferred delivery naming a destroyed cursor resolves to
    /// nothing rather than to a reused object.
    pub fn try_cursor(&self, id: CursorId) -> Option<CursorState> {
        // Copy out, drop the borrow, then read: no table borrow is held
        // across the snapshot below (which takes none, but the discipline
        // is unconditional in this file).
        let entry = *self.inner.cursors.borrow().get(&id.0)?;
        Some(self.snapshot_cursor(entry.raw))
    }

    /// Copy the live cursor out into a [`CursorState`]. `cursor` must name
    /// the tracked cursor — callers resolve it from the table, whose entry
    /// is evicted before wlroots frees the cursor.
    fn snapshot_cursor(&self, cursor: NonNull<sys::wlr_cursor>) -> CursorState {
        // SAFETY: `cursor` names the live tracked cursor per the caller; the
        // position read borrows wlroots-owned memory without freeing it, and
        // the mapping/image tracking is copied out of this crate's own cells
        // (each borrow ended) before constructing the snapshot.
        let cursor_ref = unsafe { &*cursor.as_ptr() };
        CursorState::from_raw(
            cursor_ref,
            *self.inner.cursor_mapped_output.borrow(),
            *self.inner.cursor_mapped_region.borrow(),
            self.inner.cursor_image.get(),
            self.inner.cursor_hotspot.get(),
        )
    }

    /// Load the named xcursor theme at `size` pixels for direct cursor-image
    /// use (e.g. a grab cursor while moving a window — the
    /// `wlr_xcursor_theme_load` doc's own example), returning the handle
    /// [`destroy_xcursor_theme`](Runtime::destroy_xcursor_theme) releases.
    ///
    /// `None` for two distinct reasons: the name contains a NUL (a
    /// programming error — no Wayland string can carry one — loud in debug
    /// builds and a quiet miss in release), or wlroots loads nothing (no
    /// theme installed, not even a fallback).
    ///
    /// The theme is owned by this runtime, independent of the seat and of
    /// any run: loading needs no seat, and the entry stands until
    /// explicitly destroyed.
    pub fn load_xcursor_theme(&self, name: &str, size: i32) -> Option<XcursorManagerId> {
        let c_name = match std::ffi::CString::new(name) {
            Ok(c_name) => c_name,
            Err(_) => {
                debug_assert!(
                    false,
                    "xcursor theme name contains a NUL: no Wayland string can carry one"
                );
                return None;
            }
        };
        // SAFETY: `c_name` is a live NUL-terminated string for the call;
        // `wlr_xcursor_theme_load` copies what it needs and returns an owned
        // theme or null on failure — null is the documented "no theme"
        // outcome, not a fault.
        let theme = unsafe { sys::wlr_xcursor_theme_load(c_name.as_ptr(), size) };
        let theme = NonNull::new(theme)?;
        let id = XcursorManagerId(theme.as_ptr() as usize);
        self.inner
            .xcursor_themes
            .borrow_mut()
            .insert(id.0, XcursorThemeEntry { raw: theme });
        Some(id)
    }

    /// Release a theme [`load_xcursor_theme`](Runtime::load_xcursor_theme)
    /// loaded. Returns `false` — and releases nothing — for an unknown id,
    /// so double-destroy and dangling ids are harmless no-ops rather than
    /// double-frees.
    pub fn destroy_xcursor_theme(&self, id: XcursorManagerId) -> bool {
        // Removed, not merely looked up: the entry owns the theme, and
        // dropping the entry after the destroy keeps ownership single.
        // The borrow ends with this statement, before the FFI call below.
        let removed = self.inner.xcursor_themes.borrow_mut().remove(&id.0);
        let Some(entry) = removed else {
            return false;
        };
        // SAFETY: `entry` was removed from the only table holding it, so
        // this is the single destroy of a live theme; no borrow is held.
        unsafe { sys::wlr_xcursor_theme_destroy(entry.raw.as_ptr()) };
        true
    }

    /// Map the cursor to `output`, constraining all its motion to that
    /// output (which must belong to the cursor's output layout). Records the
    /// mapping for [`CursorState::mapped_output`].
    ///
    /// `None` when there is no seat cursor, or `output` names no live
    /// output of the current run — the same miss shape as the other by-id
    /// mutators. A compositor calls this with an output announced by the
    /// current run (e.g. from an output handler), where the output table is
    /// populated.
    pub fn map_cursor_to_output(&self, output: OutputId) -> Option<()> {
        let cursor = self.cursor_ptr()?;
        // Copy out, drop the borrow, then emit: no table borrow crosses FFI.
        let target = *self.inner.outputs.borrow().get(&output)?;
        // SAFETY: `cursor` is this runtime's own live cursor from
        // `create_seat`; `target` is live — its entry stands, and
        // `on_output_destroy` evicts entries before wlroots frees them.
        unsafe { sys::wlr_cursor_map_to_output(cursor.as_ptr(), target.as_ptr()) };
        *self.inner.cursor_mapped_output.borrow_mut() = Some(output);
        Some(())
    }

    /// Map the cursor to an arbitrary layout `region`. Records the region
    /// for [`CursorState::mapped_region`].
    ///
    /// `None` when there is no seat cursor; otherwise always applies (a
    /// region needs no table resolution).
    pub fn map_cursor_to_region(&self, region: Box2D) -> Option<()> {
        let cursor = self.cursor_ptr()?;
        // SAFETY: `cursor` is this runtime's own live cursor; `region.as_c`
        // is a layout-identical view of `region`, live for the call.
        unsafe { sys::wlr_cursor_map_to_region(cursor.as_ptr(), region.as_c()) };
        *self.inner.cursor_mapped_region.borrow_mut() = Some(region);
        Some(())
    }

    /// Drop the recorded output mapping when it names `output`, called from
    /// `backend.rs`'s `on_output_destroy` before the output is freed, so
    /// [`CursorState::mapped_output`] never names a dead output. Takes the
    /// id rather than the pointer: the output is dying, and only the id is
    /// needed to compare.
    pub(crate) fn clear_cursor_mapping_for_output(&self, output: OutputId) {
        if *self.inner.cursor_mapped_output.borrow() == Some(output) {
            *self.inner.cursor_mapped_output.borrow_mut() = None;
        }
    }

    /// Evict the tracked cursor and reset its mapping/image tracking,
    /// called from `backend.rs`'s `on_seat_destroy`: the cursor dies with
    /// the seat, so from here on [`cursor_id`](Runtime::cursor_id),
    /// [`cursor_state`](Runtime::cursor_state) and
    /// [`try_cursor`](Runtime::try_cursor) miss again. Clearing only drops
    /// borrowed pointers, never dereferences them.
    pub(crate) fn forget_cursor(&self) {
        self.inner.cursors.borrow_mut().clear();
        *self.inner.cursor_mapped_output.borrow_mut() = None;
        *self.inner.cursor_mapped_region.borrow_mut() = None;
        self.inner.cursor_image.set(CursorImage::Hidden);
        self.inner.cursor_hotspot.set((0, 0));
    }

    /// Set the cursor's image again after a switch of the renderer, which took
    /// the old one along.
    pub(crate) fn show_cursor_again(&self) {
        let (Some(cursor), Some(shape)) = (self.cursor_ptr(), self.inner.applied_cursor.get())
        else {
            return;
        };
        // wlroots does nothing if told to set the image that it has.
        // SAFETY: the runtime's own live cursor.
        unsafe { sys::wlr_cursor_unset_image(cursor.as_ptr()) };
        self.inner.applied_cursor.set(None);
        self.apply_cursor(shape);
    }

    /// Record a keyboard the backend announced, for
    /// [`has_keyboard`](Runtime::has_keyboard) to count.
    pub(crate) fn record_keyboard(&self, kb: NonNull<sys::wlr_keyboard>) {
        self.inner.keyboards.borrow_mut().push(KeyboardEntry {
            raw: kb,
            watched: true,
        });
    }

    /// Forget a keyboard, called from `backend.rs`'s `on_input_destroy` once
    /// its device's own destroy has fired, so
    /// [`has_keyboard`](Runtime::has_keyboard) stops counting a device that
    /// is gone.
    pub(crate) fn forget_keyboard(&self, kb: NonNull<sys::wlr_keyboard>) {
        self.inner
            .keyboards
            .borrow_mut()
            .retain(|recorded| recorded.raw != kb);
    }

    /// Whether this runtime currently has a live keyboard. Used to decide
    /// whether the seat should advertise the keyboard capability.
    pub(crate) fn has_keyboard(&self) -> bool {
        let keyboards = self.inner.keyboards.borrow();
        keyboards
            .iter()
            .any(|it| self.keyboard_is_announced(it.raw))
    }

    /// Record a pointer the backend announced, for
    /// [`has_pointer`](Runtime::has_pointer) to count.
    pub(crate) fn record_pointer(&self, p: NonNull<sys::wlr_pointer>) {
        self.inner.pointers.borrow_mut().push(p);
    }

    /// Forget a pointer; see [`forget_keyboard`](Runtime::forget_keyboard).
    pub(crate) fn forget_pointer(&self, p: NonNull<sys::wlr_pointer>) {
        self.inner
            .pointers
            .borrow_mut()
            .retain(|&recorded| recorded != p);
    }

    /// Whether this runtime currently has a live pointer. Used to decide
    /// whether the seat should advertise the pointer capability — mirroring
    /// [`has_keyboard`](Runtime::has_keyboard), which the original release of
    /// this method advertised the pointer capability unconditionally instead
    /// of gating on: a seat with no pointer attached was still telling
    /// clients it had one.
    pub(crate) fn has_pointer(&self) -> bool {
        let pointers = self.inner.pointers.borrow();
        pointers.iter().any(|it| self.pointer_is_announced(*it))
    }

    /// Record a touch device the backend announced, for
    /// [`has_touch`](Runtime::has_touch) to count.
    pub(crate) fn record_touch(&self, touch: NonNull<sys::wlr_touch>) {
        self.inner.touches.borrow_mut().push(touch);
    }

    /// Forget a touch device; see [`forget_keyboard`](Runtime::forget_keyboard).
    pub(crate) fn forget_touch(&self, touch: NonNull<sys::wlr_touch>) {
        self.inner
            .touches
            .borrow_mut()
            .retain(|&recorded| recorded != touch);
    }

    /// Whether this runtime currently has a live touch device. Used to decide
    /// whether the seat should advertise the touch capability — mirroring
    /// [`has_pointer`](Runtime::has_pointer) — and to gate
    /// [`touch_state`](Runtime::touch_state).
    pub(crate) fn has_touch(&self) -> bool {
        !self.inner.touches.borrow().is_empty()
    }

    /// Record a switch device the backend announced, for
    /// [`has_switch`](Runtime::has_switch) to count.
    pub(crate) fn record_switch(&self, switch: NonNull<sys::wlr_switch>) {
        self.inner.switches.borrow_mut().push(switch);
    }

    /// Forget a switch device; see [`forget_keyboard`](Runtime::forget_keyboard).
    pub(crate) fn forget_switch(&self, switch: NonNull<sys::wlr_switch>) {
        self.inner
            .switches
            .borrow_mut()
            .retain(|&recorded| recorded != switch);
    }

    /// Whether this runtime currently has a live switch device. Gates
    /// [`switch_state`](Runtime::switch_state): with no switch there is no
    /// position to report.
    pub(crate) fn has_switch(&self) -> bool {
        !self.inner.switches.borrow().is_empty()
    }

    /// Record a switch toggle for [`switch_state`](Runtime::switch_state) to
    /// report. Called from `backend.rs`'s switch-toggle handler at emission
    /// time, so a deferred delivery still reports the transition that
    /// actually happened.
    pub(crate) fn note_switch_toggle(&self, switch_type: crate::seat::SwitchType, on: bool) {
        self.inner.last_switch.set(Some((switch_type, on)));
    }

    /// Whether [`enable_test_touch`](Runtime::enable_test_touch) has been
    /// called. Read by `backend.rs`'s `update_seat_capabilities` on every
    /// recompute, exactly as `has_keyboard`/`has_pointer` are.
    pub(crate) fn test_touch_enabled(&self) -> bool {
        self.inner.test_touch_enabled.get()
    }

    /// Test-only: make the seat advertise `WL_SEAT_CAPABILITY_TOUCH` so
    /// headless clients can bind `wl_touch` and injected touch points
    /// ([`inject_touch_down`](Runtime::inject_touch_down) and friends) are
    /// accepted. There is no touch input device; this exists purely so
    /// `inject_touch_*` work in a test harness. No production caller.
    ///
    /// wlroots' own `wlr_seat_touch.c` (`touch_point_create`) refuses to
    /// create a touch point unless the target surface's client already
    /// holds a `wl_touch` resource, and a client can only obtain one via
    /// `wl_seat.get_touch`, which wlroots gates server-side on the seat
    /// having advertised the touch capability. Nothing in this crate ever
    /// sets that bit otherwise — `on_new_input` has no
    /// `WLR_INPUT_DEVICE_TOUCH` arm, since there is no virtual-touch
    /// Wayland protocol to receive one from — so without this method a
    /// headless seat driven only by `inject_touch_*` can never produce a
    /// touch point at all.
    ///
    /// Sets the flag `update_seat_capabilities` now reads on every future
    /// recompute (see [`RuntimeInner::test_touch_enabled`]'s own doc for why
    /// that matters — a one-shot capability set here would be clobbered by
    /// the very next keyboard or pointer hot-plug), then immediately
    /// triggers a recompute itself, so a seat that already exists starts
    /// advertising touch right away rather than waiting for some unrelated
    /// device event to happen to fire one.
    #[doc(hidden)]
    pub fn enable_test_touch(&self) {
        self.inner.test_touch_enabled.set(true);
        crate::backend::update_seat_capabilities(self);
    }

    /// The seat's aggregate touch state, or `None` when there is none to
    /// report: no seat yet (or the seat destroyed), or a seat with no touch
    /// capability — neither a tracked touch device nor the
    /// [`enable_test_touch`](Runtime::enable_test_touch) stand-in. `None`
    /// mirrors the IME and keyboard readers' miss shape.
    ///
    /// The capability gate is load-bearing, not incidental: without touch
    /// capability wlroots refuses to create touch points at all (see
    /// [`enable_test_touch`](Runtime::enable_test_touch)), so a touchless
    /// seat has no touch state to snapshot — reporting `Some` with empty
    /// points would promise a touch surface that does not exist.
    pub fn touch_state(&self) -> Option<TouchState> {
        let seat = self.seat_ptr()?;
        if !self.has_touch() && !self.test_touch_enabled() {
            return None;
        }
        Some(TouchState::from_seat(seat))
    }

    /// The last switch position observed, or `None` when there is none to
    /// report: no seat yet (or the seat destroyed), no switch device
    /// tracked, or no toggle observed since the switch arrived. `None`
    /// mirrors [`touch_state`](Runtime::touch_state)'s miss shape.
    pub fn switch_state(&self) -> Option<SwitchState> {
        self.seat_ptr()?;
        if !self.has_switch() {
            return None;
        }
        let (switch_type, on) = self.inner.last_switch.get()?;
        Some(SwitchState::from_toggle(switch_type, on))
    }

    /// The settled constraint state on `surface`, or `None` when there is
    /// none: no seat, no pointer-constraints manager, an unknown surface id,
    /// or no live constraint on that surface. `None` mirrors
    /// [`touch_state`](Runtime::touch_state)'s miss shape.
    ///
    /// Resolved through wlroots' own
    /// `wlr_pointer_constraints_v1_constraint_for_surface` at call time, so
    /// this always reports the live constraint — a surface whose constraint
    /// was destroyed since the last commit reads `None` rather than a
    /// reused object (FIX-3).
    pub fn constraint_state_for_surface(
        &self,
        surface: ConstraintSurface,
    ) -> Option<PointerConstraintState> {
        let seat = self.seat_ptr()?;
        let manager = self.pointer_constraints_manager_ptr()?;
        let raw_surface = self.constraint_surface_ptr(surface)?;
        // SAFETY: `manager` is this runtime's own display-owned manager and
        // `seat` its own live seat; `raw_surface` was just resolved from a
        // live entry (whose destroy handler evicts it before wlroots frees
        // the surface). A null answer — no live constraint on that surface —
        // misses below. The table borrows ended inside the resolvers, so no
        // borrow crosses this call.
        let constraint = unsafe {
            sys::wlr_pointer_constraints_v1_constraint_for_surface(
                manager.as_ptr(),
                raw_surface,
                seat.as_ptr(),
            )
        };
        let constraint = NonNull::new(constraint)?;
        Some(PointerConstraintState::from_constraint(constraint))
    }

    /// The live `wlr_surface` behind a [`ConstraintSurface`], or `None` for
    /// an unknown id. The entry stands exactly while its surface lives —
    /// each role's destroy path evicts before wlroots frees — so a resolved
    /// pointer is live for this synchronous read.
    pub(crate) fn constraint_surface_ptr(
        &self,
        surface: ConstraintSurface,
    ) -> Option<*mut sys::wlr_surface> {
        match surface {
            ConstraintSurface::Toplevel(id) => {
                let entry = self.toplevel_entry(id)?;
                // SAFETY: a present entry names a live toplevel (its destroy
                // callback removes the entry before wlroots frees it) — the
                // same reach-through `focus_toplevel_keyboard` uses.
                unsafe {
                    let base = (*entry.raw.as_ptr()).base;
                    if base.is_null() {
                        return None;
                    }
                    NonNull::new((*base).surface).map(|surface| surface.as_ptr())
                }
            }
            ConstraintSurface::Layer(id) => {
                // Copy out, drop the borrow, then read: no table borrow is
                // held across the surface read below.
                let raw = self.inner.layer_surfaces.borrow().get(&id).map(|e| e.raw)?;
                // SAFETY: as for the toplevel arm — a present layer entry
                // names a live layer surface, evicted before it is freed.
                unsafe { NonNull::new((*raw.as_ptr()).surface).map(|s| s.as_ptr()) }
            }
            ConstraintSurface::Popup(id) => {
                // Copy out, drop the borrow, then read, as for the layer arm.
                let raw = self.inner.popups.borrow().get(&id).map(|e| e.raw)?;
                // SAFETY: as for the toplevel arm — a present popup entry
                // names a live popup, evicted before it is freed.
                unsafe {
                    let base = (*raw.as_ptr()).base;
                    if base.is_null() {
                        return None;
                    }
                    NonNull::new((*base).surface).map(|s| s.as_ptr())
                }
            }
        }
    }

    /// Rename this runtime's seat, broadcasting the new name to all clients
    /// (`wlr_seat_set_name` sends it).
    ///
    /// Returns `false` — renaming nothing — when there is no seat yet, or
    /// the name contains a NUL (which no Wayland string can carry).
    pub fn set_seat_name(&self, name: &str) -> bool {
        let Some(seat) = self.seat_ptr() else {
            return false;
        };
        let Ok(c_name) = std::ffi::CString::new(name) else {
            return false;
        };
        // SAFETY: `seat` is this runtime's own live seat; `c_name` is a live
        // NUL-terminated string for the call, which wlroots copies before
        // broadcasting. The table borrow ended inside `seat_ptr`, so no
        // borrow crosses this call.
        unsafe { sys::wlr_seat_set_name(seat.as_ptr(), c_name.as_ptr()) };
        true
    }

    /// Destroy this runtime's seat and its cursor, clearing every tracking
    /// entry that named them, so [`cursor_state`](Runtime::cursor_state),
    /// [`touch_state`](Runtime::touch_state) and
    /// [`switch_state`](Runtime::switch_state) miss again from here on.
    ///
    /// Returns `false` — destroying nothing — for two distinct reasons:
    /// there is no seat (nothing to destroy), or this is called from inside
    /// a handler (an illegal context — defer the destroy until the run
    /// returns instead; loud in debug builds, a quiet miss in release).
    /// The handler refusal is the
    /// soundness gate, not an inconvenience: a run holds seat listeners
    /// with null liveness flags (the display-outlives-the-run reasoning in
    /// `backend.rs`'s registration hook), so destroying mid-run would leave
    /// the run's teardown unlinking listeners out of freed seat memory. Runs
    /// are synchronous, so on this thread "a run is active" and "a handler
    /// is on the stack" coincide — and `Runtime` is `!Send`, so no other
    /// thread can hold a run concurrently.
    ///
    /// The cursor goes with the seat — it was created with it, and the
    /// cursor id's own doc promises it dies with it — while attached input
    /// devices live on (they are backend-owned): wlroots detaches them as
    /// part of the cursor destroy, and this crate's device vectors keep
    /// counting them, so a seat recreated afterwards re-resolves its
    /// capabilities on the next device change. The xcursor manager object is
    /// inert data with no listeners and is freed with the display; it is
    /// left standing.
    pub fn destroy_seat(&self) -> bool {
        let Some(seat) = self.seat_ptr() else {
            return false;
        };
        if crate::dispatch::in_handler() {
            debug_assert!(
                false,
                "destroy_seat called from inside a handler: defer it until the run returns"
            );
            return false;
        }
        let cursor = self.cursor_ptr();
        // SAFETY: no run is on this thread's stack (checked above), so no
        // run holds listeners into either object — every registration a run
        // ever linked was unlinked again by that run's teardown — and both
        // objects are this runtime's own, display-owned and live here. The
        // seat-destroy emission fires no handler of ours (none is linked
        // outside a run), so the bookkeeping below runs exactly once, here.
        unsafe { sys::wlr_seat_destroy(seat.as_ptr()) };
        if let Some(cursor) = cursor {
            // SAFETY: as for the seat — this runtime's own live cursor, with
            // no run holding listeners into it.
            unsafe { sys::wlr_cursor_destroy(cursor.as_ptr()) };
        }
        *self.inner.seat.borrow_mut() = None;
        *self.inner.cursor.borrow_mut() = None;
        self.forget_cursor();
        true
    }

    /// The live seat plus the caller's validated pointer behind every
    /// seat-client query: `None` when there is no seat yet (or it was
    /// destroyed) or the pointer is null. The four `seat_*` accessors share
    /// this guard so "no seat" and "null" miss identically everywhere; what
    /// differs per caller is only the wlroots lookup run afterwards.
    fn live_seat_with<T>(&self, ptr: *mut T) -> Option<(NonNull<sys::wlr_seat>, NonNull<T>)> {
        Some((self.seat_ptr()?, NonNull::new(ptr)?))
    }

    /// Whether `client` has a client object on this runtime's seat — the
    /// thin check behind "is this client speaking to my seat".
    ///
    /// `false` for null, for a foreign client, and when there is no seat.
    ///
    /// # Safety
    ///
    /// `client` must be null or point at a live `wl_client`. A live client
    /// is only ever *read* by the lookup wlroots performs; the answer is
    /// compared, never dereferenced.
    pub unsafe fn seat_has_client(&self, client: *mut sys::wl_client) -> bool {
        let Some((seat, client)) = self.live_seat_with(client) else {
            return false;
        };
        // SAFETY: `client` is live per the caller's contract and `seat` is
        // this runtime's own live seat; the lookup only reads both, and a
        // null answer (foreign client) misses below. No borrow is held
        // across the call: the table is only touched before it.
        unsafe { !sys::wlr_seat_client_for_wl_client(seat.as_ptr(), client.as_ptr()).is_null() }
    }

    /// Whether the seat client behind a pointer `resource` exists — the
    /// pointer-resource twin of
    /// [`seat_has_client`](Runtime::seat_has_client), for callers holding a
    /// `wl_pointer` resource rather than a `wl_client`.
    ///
    /// `false` for null, for a foreign or inert resource, and when there is
    /// no seat.
    ///
    /// # Safety
    ///
    /// `resource` must be null or point at a live `wl_resource`, on the same
    /// read-only terms as [`seat_has_client`](Runtime::seat_has_client).
    pub unsafe fn seat_has_client_for_pointer_resource(
        &self,
        resource: *mut sys::wl_resource,
    ) -> bool {
        let Some((_seat, resource)) = self.live_seat_with(resource) else {
            return false;
        };
        // SAFETY: `resource` is live per the caller's contract.
        if !unsafe { resource_is(resource, c"wl_pointer") } {
            return false;
        }
        // SAFETY: as above; the lookup only reads the resource, and a null
        // answer (inert resource) misses below.
        unsafe { !sys::wlr_seat_client_from_pointer_resource(resource.as_ptr()).is_null() }
    }

    /// Mint a fresh serial for the seat client behind `resource`, recording
    /// it as valid for that client — what every programmatic input event
    /// must carry so
    /// [`seat_client_validate_serial`](Runtime::seat_client_validate_serial)
    /// accepts the request serials built on it.
    ///
    /// `None` for null, for a foreign resource, and when there is no seat.
    /// The lookup is resource-keyed, so the serial is minted on whichever
    /// seat owns the resource's client.
    ///
    /// # Safety
    ///
    /// `resource` must be null or point at a live `wl_resource`, on the same
    /// read-only terms as [`seat_has_client`](Runtime::seat_has_client).
    pub unsafe fn seat_client_next_serial(&self, resource: *mut sys::wl_resource) -> Option<u32> {
        let (_seat, resource) = self.live_seat_with(resource)?;
        // SAFETY: `resource` is live per the caller's contract.
        if !unsafe { resource_is(resource, c"wl_seat") } {
            return None;
        }
        // SAFETY: as above; the lookup only reads the resource, and a null
        // answer (inert resource) misses below.
        let client = unsafe { sys::wlr_seat_client_from_resource(resource.as_ptr()) };
        let client = NonNull::new(client)?;
        // SAFETY: `client` is live per wlroots' own lookup contract; minting
        // only advances its serial ring.
        Some(unsafe { sys::wlr_seat_client_next_serial(client.as_ptr()) })
    }

    /// Whether `serial` could have been minted by
    /// [`seat_client_next_serial`](Runtime::seat_client_next_serial) for the
    /// seat client behind `resource` and is still live — the serial gate a
    /// compositor applies before honouring a client's grab or selection
    /// request.
    ///
    /// `false` for null, for a foreign resource, and when there is no seat.
    ///
    /// # Safety
    ///
    /// `resource` must be null or point at a live `wl_resource`, on the same
    /// read-only terms as [`seat_has_client`](Runtime::seat_has_client).
    pub unsafe fn seat_client_validate_serial(
        &self,
        resource: *mut sys::wl_resource,
        serial: u32,
    ) -> bool {
        let Some((_seat, resource)) = self.live_seat_with(resource) else {
            return false;
        };
        // SAFETY: `resource` is live per the caller's contract.
        if !unsafe { resource_is(resource, c"wl_seat") } {
            return false;
        }
        // SAFETY: as for
        // [`seat_client_next_serial`](Runtime::seat_client_next_serial).
        let client = unsafe { sys::wlr_seat_client_from_resource(resource.as_ptr()) };
        let Some(client) = NonNull::new(client) else {
            return false;
        };
        // SAFETY: `client` is live per wlroots' own lookup contract; the
        // check only reads its serial ring.
        unsafe { sys::wlr_seat_client_validate_event_serial(client.as_ptr(), serial) }
    }
}

/// The first rectangle of a pixman region, guaranteed inside the region by
/// construction — the re-anchor fallback for a non-rectangular region whose
/// extents-clamp landed in a hole.
///
/// A pixman region is either a single rectangle equal to its `extents` (when
/// `data` is null) or a `data` header immediately followed by its rectangle
/// array (pixman's decades-stable `PIXREGION_BOXPTR` layout — the boxes start
/// one `pixman_region32_data` past `data`). The exact field layout this reads
/// (`pixman_region32` / `pixman_region32_data` / `pixman_box32`) is pinned by
/// `wlr-sys`'s own `const _` layout assertions, so this is not a guess about an
/// opaque type. `extents` is passed in (already read by the caller) as the
/// null-`data` answer and the `numRects == 0` backstop.
///
/// # Safety
///
/// `region` must point to a live `pixman_region32_t`; `extents` must be its
/// (non-empty) extents box, so the fallback is only ever taken for a
/// genuinely non-empty region.
unsafe fn first_region_rect(
    region: *const sys::pixman_region32_t,
    extents: sys::pixman_box32,
) -> sys::pixman_box32 {
    // SAFETY: `region` is live per the contract. `data` null ⇒ the region is a
    // single rect equal to `extents`. Otherwise the boxes follow the header:
    // `(data as *const pixman_region32_data).add(1)` is exactly pixman's
    // `PIXREGION_BOXPTR`, and a non-empty region has `numRects >= 1`, so the
    // first box is initialised. The `numRects == 0` arm cannot arise for the
    // non-empty region the caller guarantees, but is handled for total safety.
    unsafe {
        let data = (*region).data;
        if data.is_null() || (*data).numRects == 0 {
            extents
        } else {
            let boxes =
                (data as *const sys::pixman_region32_data).add(1) as *const sys::pixman_box32;
            *boxes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use static_assertions::assert_not_impl_any;

    // The premise `dispatch.rs`'s thread-local guard rests on. An `Rc` and a
    // `RefCell` give this incidentally today; a future `Arc` field, or a
    // well-meant `unsafe impl Send`, would void the guard in silence.
    assert_not_impl_any!(Runtime: Send, Sync);

    /// The lid-close derivation the session/lock signal reads: only a lid
    /// in the on position counts. A tablet-mode switch fully on is not a
    /// closed lid, and neither is a lid toggled back off.
    #[test]
    fn switch_state_derives_lid_closed_from_type_and_position() {
        use crate::seat::SwitchType;
        let closed = SwitchState::from_toggle(SwitchType::Lid, true);
        assert!(closed.on);
        assert!(closed.lid_closed);

        let open = SwitchState::from_toggle(SwitchType::Lid, false);
        assert!(!open.on);
        assert!(!open.lid_closed);

        let tablet = SwitchState::from_toggle(SwitchType::TabletMode, true);
        assert!(tablet.on);
        assert!(
            !tablet.lid_closed,
            "tablet mode engaged must not read as a closed lid"
        );
    }

    /// The constraint wire enums decode totally: every known value maps to
    /// its variant, and anything else fails closed rather than panicking
    /// out of an `extern "C"` frame.
    #[test]
    fn constraint_wire_enums_decode_and_fail_closed() {
        assert_eq!(
            ConstraintLifetime::from_raw(
                sys::zwp_pointer_constraints_v1_lifetime::ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_ONESHOT
            ),
            ConstraintLifetime::Oneshot
        );
        assert_eq!(
            ConstraintLifetime::from_raw(
                sys::zwp_pointer_constraints_v1_lifetime::ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT
            ),
            ConstraintLifetime::Persistent
        );
        assert_eq!(
            ConstraintLifetime::from_raw(sys::zwp_pointer_constraints_v1_lifetime(99)),
            ConstraintLifetime::Persistent
        );

        assert_eq!(
            ConstraintType::from_raw(
                sys::wlr_pointer_constraint_v1_type::WLR_POINTER_CONSTRAINT_V1_LOCKED
            ),
            ConstraintType::Locked
        );
        assert_eq!(
            ConstraintType::from_raw(
                sys::wlr_pointer_constraint_v1_type::WLR_POINTER_CONSTRAINT_V1_CONFINED
            ),
            ConstraintType::Confined
        );
        assert_eq!(
            ConstraintType::from_raw(sys::wlr_pointer_constraint_v1_type(99)),
            ConstraintType::Confined
        );
    }

    /// The region extents are client-controlled corners, and the difference
    /// of two `i32` corners does not always fit in an `i32`. A region
    /// spanning nearly the whole coordinate space must saturate to a
    /// non-negative extent — the same `saturating_sub` discipline
    /// `region.rs::box_from_pixman` keeps — rather than panic in debug
    /// builds or wrap to a negative extent in release ones.
    #[test]
    fn constraint_extents_saturate_rather_than_panic_or_wrap() {
        use crate::test_support::Scratch;

        let scratch = Scratch::<sys::wlr_pointer_constraint_v1>::new(
            |ptr| {
                // SAFETY: `ptr` is a fresh, exclusively-owned, zeroed
                // allocation sized for a whole `wlr_pointer_constraint_v1`;
                // only plain fields are written, and the allocation outlives
                // the snapshot below.
                unsafe {
                    (*ptr).lifetime =
                        sys::zwp_pointer_constraints_v1_lifetime::ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT;
                    (*ptr).type_ =
                        sys::wlr_pointer_constraint_v1_type::WLR_POINTER_CONSTRAINT_V1_CONFINED;
                    (*ptr).current.region.extents = sys::pixman_box32 {
                        x1: i32::MIN,
                        y1: i32::MIN,
                        x2: i32::MAX,
                        y2: i32::MAX,
                    };
                }
            },
            |_| {},
        );
        let constraint = NonNull::new(scratch.ptr).expect("scratch allocation is non-null");
        let state = PointerConstraintState::from_constraint(constraint);
        assert_eq!(
            state.region,
            Box2D::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            "a full-space region saturates to the widest representable extent"
        );
        assert!(
            state.region.width >= 0 && state.region.height >= 0,
            "saturated extents are never negative: {:?}",
            state.region
        );
    }

    /// The one policy the `opaque_id!` macro mints for every address-keyed
    /// id: `dangling_nth_for_test(n)` is `usize::MAX - n`, and the
    /// singletons are `n = 0` of that same shape. Every address-keyed id
    /// type must agree on the wrapped value for the same `n` — if any one
    /// drifts, the "one policy" claim in the macro docs is a lie — and the
    /// redacted `Debug` strings must still name their own type. The wire
    /// (`TouchId`) and generational (`TransientSeatId`) keyings keep their
    /// own bands, pinned here alongside so a change to any arm shows up in
    /// exactly one place.
    #[test]
    fn opaque_ids_share_one_dangling_band_policy() {
        for n in [0usize, 1, 7, 100] {
            let band = usize::MAX - n;
            for id in [
                InputPopupSurfaceId::dangling_nth_for_test(n).0,
                KeyboardGroupId::dangling_nth_for_test(n).0,
                ShortcutsInhibitorId::dangling_nth_for_test(n).0,
                TabletToolId::dangling_nth_for_test(n).0,
                TabletPadId::dangling_nth_for_test(n).0,
                VirtualKeyboardId::dangling_nth_for_test(n).0,
                VirtualPointerId::dangling_nth_for_test(n).0,
                ConstraintId::dangling_nth_for_test(n).0,
                GestureId::dangling_nth_for_test(n).0,
                SwitchId::dangling_nth_for_test(n).0,
            ] {
                assert_eq!(
                    id, band,
                    "every address-keyed nth id shares one band for n = {n}"
                );
            }
            assert_eq!(
                TouchId::dangling_nth_for_test(n).0,
                i32::MAX - n as i32,
                "the wire band is i32::MAX - n for n = {n}"
            );
            let transient = TransientSeatId::dangling_nth_for_test(n);
            assert_eq!(
                transient.0, band,
                "the generational address half shares the band for n = {n}"
            );
            assert_eq!(
                transient.1,
                u64::MAX - n as u64,
                "the generational counter half sits at the top for n = {n}"
            );
        }
        assert_eq!(
            CursorId::dangling().0,
            ConstraintId::dangling_nth_for_test(0).0,
            "the singleton is n = 0 of the nth shape"
        );
        assert_eq!(
            XcursorManagerId::dangling().0,
            ConstraintId::dangling_nth_for_test(0).0,
            "the singleton is n = 0 of the nth shape"
        );
        assert_eq!(
            format!("{:?}", ConstraintId::dangling_nth_for_test(1)),
            "ConstraintId(..)"
        );
        assert_eq!(
            format!("{:?}", GestureId::dangling_nth_for_test(1)),
            "GestureId(..)"
        );
        assert_eq!(
            format!("{:?}", SwitchId::dangling_nth_for_test(1)),
            "SwitchId(..)"
        );
    }

    /// `send_cancel` answers what the cancel forward did: `NoSeat` with no
    /// seat (nothing to emit on) and `UnknownPoint` for a stale touch id on
    /// a live seat (no such point — nothing went out, so no client could
    /// have been notified). The `TouchCancelled` handler event is delivered
    /// regardless; this answers only the client-forward half.
    ///
    /// The `Cancelled` arm is deliberately unpinned here: it needs a live touch
    /// point *with a client* — `send_cancel` resolves the point through
    /// `wlr_seat_touch_get_point` and notifies its `wlr_seat_client`, which
    /// wlroots only creates when a real Wayland client binds the seat and
    /// holds a `wl_touch` resource (see `enable_test_touch`'s doc for why a
    /// headless seat never grows one on its own). Unit scope has no client,
    /// and synthesising either pointer would be unsound: a dangling
    /// `wlr_seat_client` is dereferenced by the notify, and a point
    /// fabricated with a null client exercises the *clientless* arm instead
    /// (pinned by `send_cancel_reports_a_clientless_point_as_unemitted`).
    /// An integration leg for the `Cancelled` arm needs a hardware cancel
    /// signal, which no headless source produces — `spawn_touch_client`
    /// (tests/common/client.rs) covers down/up legs; cancel stays
    /// documented-until-covered rather than faked.
    #[test]
    fn send_cancel_reports_each_miss_distinctly() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        assert_eq!(
            TouchFrame::of(&runtime).send_cancel(7),
            CancelOutcome::NoSeat,
            "no seat, so no cancel notify could have been emitted"
        );
        runtime.create_seat(&display, "seat0").expect("seat");
        assert_eq!(
            TouchFrame::of(&runtime).send_cancel(7),
            CancelOutcome::UnknownPoint,
            "no touch point with this id, so nothing was emitted"
        );
    }

    /// The third `send_cancel` miss: the id names a live point, but the
    /// point names no client — a programming error (wlroots sets the client
    /// at creation), loud in debug builds and a quiet miss in release.
    ///
    /// The point is honestly constructible here because `send_cancel`
    /// resolves it through the seat's own `touch_points` list
    /// (`wlr_seat_touch_get_point` walks that list comparing `touch_id`):
    /// the seat is this runtime's own live one, and the point is a
    /// test-owned zeroed allocation — client null by construction — linked
    /// into that list and unlinked again before asserting, so nothing
    /// wlroots frees later ever names it. No garbage pointer is
    /// dereferenced: the lookup reads only the list links and the `touch_id`
    /// this test wrote, and the null client is compared, never followed.
    /// The `Cancelled` arm needs the same list entry with a *live*
    /// `wlr_seat_client`, which only a real Wayland client grows — that is
    /// why it stays documented-only (see the test above).
    #[test]
    fn send_cancel_reports_a_clientless_point_as_unemitted() {
        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let runtime = Runtime::new().expect("runtime");
        runtime.create_seat(&display, "seat0").expect("seat");
        let seat = runtime.seat_ptr().expect("seat");

        let layout = std::alloc::Layout::new::<sys::wlr_touch_point>();
        // SAFETY: `wlr_touch_point` is non-zero-sized, so `alloc_zeroed`
        // returns either null (checked below) or a suitably aligned, zeroed
        // allocation of exactly that size, exclusively owned by this test.
        let point = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<sys::wlr_touch_point>();
        assert!(!point.is_null(), "allocation failed");
        // SAFETY: `point` is live and exclusively owned; `seat` is this
        // runtime's own live seat, whose `touch_points` is an initialised
        // list head. Only `touch_id` is written and the `link` is inserted
        // — the insert touches the head and the link, both live — and the
        // entry is unlinked again below before anything is asserted, so the
        // seat never outlives the entry.
        unsafe {
            (*point).touch_id = 7;
            sys::wayland_sys::server::wl_list_insert(
                &raw mut (*seat.as_ptr()).touch_state.touch_points,
                &raw mut (*point).link,
            );
        }
        let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            TouchFrame::of(&runtime).send_cancel(7)
        }));
        // SAFETY: the entry was linked above and nothing else could have
        // unlinked it (no emission ran in between that touches the list —
        // the caught attempt returns before any notify); removing it here
        // restores the seat to exactly the state `create_seat` left it in,
        // before any assertion can fail and skip the cleanup.
        unsafe {
            sys::wayland_sys::server::wl_list_remove(&raw mut (*point).link);
            std::alloc::dealloc(point.cast::<u8>(), layout);
        }
        if cfg!(debug_assertions) {
            let message = attempt.expect_err("the debug gate must fire, not emit");
            let message = message
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| message.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_else(|| "(non-string panic)".to_string());
            assert!(
                message.contains("no client"),
                "the gate names the fault: {message}"
            );
        } else {
            assert_eq!(
                attempt.expect("no panic in release"),
                CancelOutcome::ClientlessPoint,
                "a clientless point names nothing to notify"
            );
        }
    }

    /// A NUL in the xcursor theme name can never load: no Wayland string can
    /// carry one. That is a loud programming error in debug builds — the
    /// `debug_assert!` in `load_xcursor_theme` fires before the `None` is
    /// reached — so the attempt is caught: debug observes the gate's
    /// message, release observes the quiet `None`. Needs no seat, no
    /// display and no theme installed, so this pins the gate at unit scope;
    /// the integration twin lives in `tests/pointer.rs`.
    #[test]
    fn xcursor_theme_nul_name_is_refused_in_both_modes() {
        let runtime = Runtime::new().expect("runtime");
        let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.load_xcursor_theme("def\0ault", 24)
        }));
        if cfg!(debug_assertions) {
            let message = attempt.expect_err("the debug gate must fire, not load");
            let message = message
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| message.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_else(|| "(non-string panic)".to_string());
            assert!(
                message.contains("NUL"),
                "the gate names the fault: {message}"
            );
        } else {
            assert!(
                attempt.expect("no panic in release").is_none(),
                "a NUL name never loads"
            );
        }
    }

    fn pipe_read_end() -> OwnedFd {
        let (read, _write) = rustix::pipe::pipe().expect("pipe");
        read
    }

    /// The lossy boundary every snapshot string copy shares: null misses,
    /// valid UTF-8 round-trips byte-identical, invalid bytes become
    /// U+FFFD rather than aborting. Snapshot field mapping (`KeyboardState`
    /// and friends) builds on this plus plain field copies, which need no
    /// separate oracle.
    #[test]
    fn copy_nullable_string_maps_null_valid_and_invalid() {
        use std::ffi::CString;
        assert_eq!(copy_nullable_string(std::ptr::null()), None);
        let valid = CString::new("us").expect("CString");
        assert_eq!(copy_nullable_string(valid.as_ptr()), Some("us".to_string()));
        // Invalid UTF-8 by design: replacement, not abort or rejection.
        let bytes: &[u8] = &[b'x', 0xFF, b'y', 0];
        // SAFETY: nul-terminated by construction; only read to the terminator.
        let invalid = unsafe { std::ffi::CStr::from_bytes_with_nul_unchecked(bytes) };
        assert_eq!(
            copy_nullable_string(invalid.as_ptr()),
            Some("x\u{FFFD}y".to_string())
        );
    }

    #[test]
    fn ids_are_unique_and_resolve_to_the_fd_they_were_issued_for() {
        let rt = Runtime::new().expect("runtime");
        let a = rt.add_fd(pipe_read_end(), Interest::READABLE);
        let b = rt.add_fd(pipe_read_end(), Interest::READABLE);
        assert_ne!(a, b);

        let a_raw = rt.with_fd(a, |fd| fd.as_raw_fd()).expect("a resolves");
        let b_raw = rt.with_fd(b, |fd| fd.as_raw_fd()).expect("b resolves");
        assert_ne!(a_raw, b_raw, "each id names its own descriptor");
    }

    #[test]
    fn an_unknown_id_resolves_to_nothing_rather_than_panicking() {
        let rt = Runtime::new().expect("runtime");
        assert!(rt.with_fd(SourceId(u64::MAX), |_| ()).is_none());
    }

    /// Clones must share state, or a consumer's stored clone and the one
    /// `run_all` was given would disagree about which sources exist.
    #[test]
    fn a_clone_sees_sources_added_through_the_original() {
        let rt = Runtime::new().expect("runtime");
        let clone = rt.clone();
        let id = rt.add_fd(pipe_read_end(), Interest::READABLE);
        assert!(clone.with_fd(id, |_| ()).is_some());
    }

    /// The primitive `backend.rs`'s `ToplevelTableGuard` calls when a run
    /// returns: everything a run recorded must stop resolving.
    ///
    /// This cannot be exercised against a real `wlr_xdg_toplevel` without a
    /// live client (see the crate's own integration test's doc for why), but
    /// `record_toplevel`/`toplevel_entry`/`clear_toplevels` never dereference
    /// the pointers they store — they only insert, look up and clear by
    /// `ToplevelId` — so a dangling `NonNull` exercises the real code path
    /// exactly as a live one would, without wlroots in the loop at all.
    #[test]
    fn clear_toplevels_makes_every_recorded_id_resolve_to_nothing() {
        let rt = Runtime::new().expect("runtime");
        let id = ToplevelId(next_id());
        let raw = NonNull::<sys::wlr_xdg_toplevel>::dangling();
        let tree = NonNull::<sys::wlr_scene_tree>::dangling();

        rt.record_toplevel(id, raw, tree);
        assert!(
            rt.toplevel_entry(id).is_some(),
            "record_toplevel must make the id resolve"
        );

        rt.clear_toplevels();
        assert!(
            rt.toplevel_entry(id).is_none(),
            "clear_toplevels must make every previously-recorded id miss, \
             the same outcome an id from a run that has already returned \
             must produce"
        );
    }

    /// Mirrors the test above, for the additional purge `clear_toplevels`
    /// performs: a rect parented into a toplevel via
    /// `add_rect_in_toplevel` must not survive its announcing run once the
    /// toplevel owning its tree is forgotten, or a later `remove_rect`
    /// could call `wlr_scene_node_destroy` on a node wlroots already freed
    /// along with that tree. Dangling pointers throughout, for the same
    /// reason the test above uses one: `clear_toplevels` never
    /// dereferences a `RectEntry`'s pointer, only inserts/removes rows by
    /// id, so this exercises the real code path without a live wlroots
    /// object.
    #[test]
    fn clear_toplevels_also_purges_rects_parented_into_those_toplevels() {
        let rt = Runtime::new().expect("runtime");
        let toplevel = ToplevelId(next_id());
        let raw = NonNull::<sys::wlr_xdg_toplevel>::dangling();
        let tree = NonNull::<sys::wlr_scene_tree>::dangling();
        rt.record_toplevel(toplevel, raw, tree);

        let rect = RectId(next_id());
        rt.inner.rects.borrow_mut().insert(
            rect,
            RectEntry {
                raw: NonNull::<sys::wlr_scene_rect>::dangling(),
                parent: RectParent::Toplevel(toplevel),
            },
        );
        assert!(
            rt.inner.rects.borrow().contains_key(&rect),
            "the rect must be recorded before the purge"
        );

        rt.clear_toplevels();

        assert!(
            !rt.inner.rects.borrow().contains_key(&rect),
            "clear_toplevels must purge a rect parented into a toplevel it \
             just forgot, the same way forget_toplevel does within a \
             single run"
        );
    }

    /// One of the two orders a decoration and its toplevel can die in: the
    /// decoration dies first (the client destroys the resource). Only
    /// `forget_decoration`'s own table is purged; the toplevel is
    /// untouched. `record_decoration`/`forget_decoration` never dereference
    /// the pointer they store, only insert/remove by id (the same argument
    /// `clear_toplevels_makes_every_recorded_id_resolve_to_nothing` makes
    /// for `record_toplevel`), so a dangling `NonNull` exercises the real
    /// code path without a live wlroots object.
    #[test]
    fn forget_decoration_purges_the_decoration_entry_and_leaves_the_toplevel_alone() {
        let rt = Runtime::new().expect("runtime");
        let id = ToplevelId(next_id());
        rt.record_toplevel(
            id,
            NonNull::<sys::wlr_xdg_toplevel>::dangling(),
            NonNull::<sys::wlr_scene_tree>::dangling(),
        );
        rt.record_decoration(
            id,
            NonNull::<sys::wlr_xdg_toplevel_decoration_v1>::dangling(),
        );
        assert!(rt.decoration_ptr(id).is_some(), "must be recorded first");

        rt.forget_decoration(id);

        assert!(
            rt.decoration_ptr(id).is_none(),
            "forget_decoration must make the id resolve to no decoration"
        );
        assert!(
            rt.toplevel_entry(id).is_some(),
            "the decoration dying first must not touch the toplevel table"
        );
    }

    /// The other order: the toplevel dies first. `forget_toplevel` must
    /// purge the decoration table too — see `RuntimeInner::decorations`'s
    /// own doc for why this is load-bearing rather than tidiness (wlroots'
    /// own destroy handler for the decoration asserts its listener lists
    /// are empty, which is `backend.rs`'s job, but this is the data-side
    /// half of the same purge).
    #[test]
    fn forget_toplevel_also_purges_its_decoration_entry() {
        let rt = Runtime::new().expect("runtime");
        let id = ToplevelId(next_id());
        rt.record_toplevel(
            id,
            NonNull::<sys::wlr_xdg_toplevel>::dangling(),
            NonNull::<sys::wlr_scene_tree>::dangling(),
        );
        rt.record_decoration(
            id,
            NonNull::<sys::wlr_xdg_toplevel_decoration_v1>::dangling(),
        );
        assert!(rt.decoration_ptr(id).is_some(), "must be recorded first");

        rt.forget_toplevel(id);

        assert!(
            rt.toplevel_entry(id).is_none(),
            "forget_toplevel must make the id resolve to no toplevel"
        );
        assert!(
            rt.decoration_ptr(id).is_none(),
            "forget_toplevel must also purge the decoration recorded under \
             the same id — the toplevel-first half of the two-sided purge"
        );
    }

    /// `clear_toplevels` (the run-granularity purge, not the per-toplevel
    /// one) must take decorations with it too, for the identical reason it
    /// takes rects and buffers: a `ToplevelId` is going stale in the very
    /// next statement, and a decoration entry keyed by it must not outlive
    /// that.
    #[test]
    fn clear_toplevels_also_purges_decorations() {
        let rt = Runtime::new().expect("runtime");
        let id = ToplevelId(next_id());
        rt.record_toplevel(
            id,
            NonNull::<sys::wlr_xdg_toplevel>::dangling(),
            NonNull::<sys::wlr_scene_tree>::dangling(),
        );
        rt.record_decoration(
            id,
            NonNull::<sys::wlr_xdg_toplevel_decoration_v1>::dangling(),
        );

        rt.clear_toplevels();

        assert!(
            rt.decoration_ptr(id).is_none(),
            "clear_toplevels must purge decorations at run granularity too"
        );
    }

    /// Recording a virtual keyboard makes it resolve, and the device-destroy
    /// sweep makes it miss again — the virtual keyboard's whole destroy
    /// path, since it exposes no public destroy signal of its own.
    ///
    /// The keyboard is a scratch fixture, not a live wlroots object:
    /// zeroed heap memory (`alloc_zeroed`, never materialised as a value —
    /// these structs embed listeners whose bare function pointers are UB to
    /// zero-materialise, for the reason the decoration-staging test
    /// documents). `record`/`try`/`forget` only take addresses and compare
    /// them, so no wlroots state is ever read; the allocation is freed once
    /// the sweep has evicted the entry naming it.
    #[test]
    fn virtual_keyboard_record_resolves_and_device_sweep_evicts() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let rt = Runtime::new().expect("runtime");
        // SAFETY: the layout is non-zero-sized, so `alloc_zeroed` returns
        // either null (checked below) or a suitably aligned, zeroed
        // allocation of exactly that size, live until the `dealloc` at the
        // end of this test.
        let vk = unsafe { alloc_zeroed(Layout::new::<sys::wlr_virtual_keyboard_v1>()) }
            .cast::<sys::wlr_virtual_keyboard_v1>();
        assert!(!vk.is_null(), "allocation failed");
        // SAFETY: non-null per the assert above; no reference is ever formed
        // through it, only raw field addresses taken by `record` below.
        let vk_nn = unsafe { NonNull::new_unchecked(vk) };

        let id = rt.record_virtual_keyboard(vk_nn);
        assert_eq!(rt.rt_debug_virtual_keyboard_count(), 1);
        // SAFETY: `vk` is live; the address is compared, never dereferenced.
        unsafe {
            assert_eq!(rt.try_virtual_keyboard(vk_nn.as_ptr()), Some(id));
        }

        // The embedded keyboard is what `on_input_destroy` holds: sweeping
        // for it must evict exactly this entry.
        // SAFETY: as above — a raw field address through live scratch
        // memory, compared but never read.
        let kb = unsafe { NonNull::new_unchecked(&raw mut (*vk_nn.as_ptr()).keyboard) };
        rt.forget_virtual_keyboards_for_keyboard(kb);
        assert_eq!(rt.rt_debug_virtual_keyboard_count(), 0);
        // SAFETY: as above.
        unsafe {
            assert!(rt.try_virtual_keyboard(vk_nn.as_ptr()).is_none());
        }
        // SAFETY: the sweep above evicted the only entry naming this
        // allocation, so nothing resolves to it past this point; same
        // layout as allocated.
        unsafe { dealloc(vk.cast(), Layout::new::<sys::wlr_virtual_keyboard_v1>()) };
    }

    /// wlroots asserts a resource is of the interface it looks up.
    #[test]
    fn a_resource_of_another_interface_misses() {
        use std::os::fd::IntoRawFd;
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let rt = Runtime::new().expect("runtime");
        rt.create_seat(&display, "seat0").expect("seat");
        let interface = sys::wayland_sys::common::wl_interface {
            name: c"wlr_test".as_ptr(),
            version: 1,
            request_count: 0,
            requests: std::ptr::null(),
            event_count: 0,
            events: std::ptr::null(),
        };
        let (server, _client) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        // SAFETY: the display is live and libwayland takes over the socket; the
        // client and the interface outlive the resource, which is destroyed
        // with its client below.
        unsafe {
            let client = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_create,
                display.as_ptr().cast(),
                server.into_raw_fd()
            );
            let resource = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_create,
                client,
                &raw const interface,
                1,
                0
            )
            .cast::<sys::wl_resource>();
            assert!(!resource.is_null());

            assert_eq!(rt.try_output_from_resource(resource), None);
            assert_eq!(rt.try_virtual_keyboard_from_resource(resource), None);
            assert!(!rt.seat_has_client_for_pointer_resource(resource));
            assert_eq!(rt.seat_client_next_serial(resource), None);
            assert!(!rt.seat_client_validate_serial(resource, 0));
            let live = NonNull::new(resource).expect("checked above");
            assert!(resource_is(live, c"wlr_test"));

            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_destroy,
                client
            );
        }
    }

    /// The listeners that watch these are gone with the run, and between two of
    /// them the event loop can free any.
    #[test]
    fn what_a_run_watched_is_not_read_after_it() {
        use crate::test_support::Scratch;
        use std::os::fd::IntoRawFd;
        use sys::wayland_sys::common::{wl_interface, wl_message};
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let rt = Runtime::new().expect("runtime");

        let keyboard = Scratch::<sys::wlr_keyboard>::new(|_| {}, |_| {});
        rt.record_keyboard(NonNull::new(keyboard.ptr).expect("allocated"));
        assert!(rt.keyboard_state().is_some());
        *rt.inner.drag_icon_tree.borrow_mut() = Some(NonNull::dangling());

        // As `zwp_locked_pointer_v1`: event 1 tells of the unlock.
        let event = |name: &'static std::ffi::CStr| wl_message {
            name: name.as_ptr(),
            signature: c"".as_ptr(),
            types: std::ptr::null(),
        };
        let events = [event(c"locked"), event(c"unlocked")];
        let interface = wl_interface {
            name: c"wlr_test_lock".as_ptr(),
            version: 1,
            request_count: 0,
            requests: std::ptr::null(),
            event_count: 2,
            events: events.as_ptr(),
        };
        let (server, client_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let constraint = Scratch::<sys::wlr_pointer_constraint_v1>::new(|_| {}, |_| {});
        // SAFETY: the display is live and libwayland takes over the socket; the
        // client and the interface outlive the resource, which goes with its
        // client. The constraint is live, and of it only these fields are read:
        // it is not a one-shot one, which would be destroyed.
        unsafe {
            let client = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_create,
                display.as_ptr().cast(),
                server.into_raw_fd()
            );
            let resource = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_create,
                client,
                &raw const interface,
                1,
                0
            );
            (*constraint.ptr).resource = resource.cast();
            (*constraint.ptr).type_ =
                sys::wlr_pointer_constraint_v1_type::WLR_POINTER_CONSTRAINT_V1_LOCKED;
            (*constraint.ptr).lifetime = sys::zwp_pointer_constraints_v1_lifetime::ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_PERSISTENT;
            rt.inner.active_constraint.set(NonNull::new(constraint.ptr));

            rt.forget_run_objects();

            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_flush,
                client
            );
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_destroy,
                client
            );
        }
        assert!(rt.active_constraint().is_none());
        let mut sent = Vec::new();
        std::io::Read::read_to_end(&mut { client_end }, &mut sent).expect("read the events");
        assert_eq!(sent.len(), 8, "one event without arguments");
        assert_eq!(sent[4], 1, "the client is told that it is unlocked");
        assert!(rt.drag_icon_position().is_none());
        assert!(rt.keyboard_state().is_none());
        assert!(rt.has_keyboard(), "the seat still has one");
    }

    /// One request or event as it goes over the wire.
    fn wire(object: u32, opcode: u32, args: &[u32]) -> Vec<u32> {
        let size = 8 + 4 * u32::try_from(args.len()).expect("small");
        [&[object, size << 16 | opcode], args].concat()
    }

    /// The object, the opcode and the arguments of each message in `words`.
    fn unwire(words: &[u32]) -> Vec<(u32, u32, &[u32])> {
        let (mut messages, mut at) = (Vec::new(), 0);
        while at < words.len() {
            let len = (words[at + 1] >> 18) as usize;
            let args = &words[at + 2..at + len];
            messages.push((words[at], words[at + 1] & 0xffff, args));
            at += len;
        }
        messages
    }

    /// A client that is a bare socket, for the protocols whose bindings are not
    /// among the test dependencies.
    struct WireClient(std::os::unix::net::UnixStream);

    impl WireClient {
        fn connect(display: &crate::Display) -> Self {
            use std::os::fd::IntoRawFd;
            use sys::wayland_sys::ffi_dispatch;
            #[allow(unused_imports)]
            use sys::wayland_sys::server::*;

            let (server, client) = std::os::unix::net::UnixStream::pair().expect("socket pair");
            client.set_nonblocking(true).expect("nonblocking");
            // SAFETY: the display is live, and libwayland takes over the socket.
            unsafe {
                ffi_dispatch!(
                    sys::wayland_sys::server::wayland_server_handle(),
                    wl_client_create,
                    display.as_ptr().cast(),
                    server.into_raw_fd()
                );
            }
            Self(client)
        }

        fn send(&self, messages: &[Vec<u32>]) {
            let words = messages.concat();
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
            std::io::Write::write_all(&mut &self.0, &bytes).expect("send");
        }

        fn receive(&self) -> Vec<u32> {
            let mut bytes = vec![0; 1 << 16];
            let len = std::io::Read::read(&mut &self.0, &mut bytes).unwrap_or(0);
            bytes[..len]
                .chunks(4)
                .map(|w| u32::from_ne_bytes(w.try_into().expect("whole words")))
                .collect()
        }

        /// The request for `registry` to bind `interface`, version 1, as `id`.
        fn bind(globals: &[u32], registry: u32, interface: &str, id: u32) -> Vec<u32> {
            for (_, _, args) in unwire(globals) {
                let name: Vec<u8> = args[2..args.len() - 1]
                    .iter()
                    .flat_map(|w| w.to_ne_bytes())
                    .take(interface.len())
                    .collect();
                if args[1] as usize == interface.len() + 1 && name == interface.as_bytes() {
                    let named = &args[..args.len() - 1];
                    return wire(registry, 0, &[named, &[1, id]].concat());
                }
            }
            panic!("no {interface}");
        }
    }

    /// Hears a drag being asked for before the run does, and notes the surface
    /// that it is from, and when the drag is freed.
    #[repr(C)]
    struct DragWatch {
        asked: sys::wl_listener,
        freed: sys::wl_listener,
        origin: *mut sys::wlr_surface,
        /// How many drags were asked for, and how many of them were freed.
        drags: (usize, usize),
    }

    /// # Safety
    ///
    /// `listener` must be linked.
    unsafe fn unlink_test_listener(listener: *mut sys::wl_listener) {
        // SAFETY: by the contract.
        unsafe {
            let link = &raw mut (*listener).link;
            (*(*link).prev).next = (*link).next;
            (*(*link).next).prev = (*link).prev;
        }
    }

    unsafe extern "C" fn on_drag_asked(l: *mut sys::wl_listener, data: *mut std::ffi::c_void) {
        // SAFETY: `l` is the first field of a live `DragWatch`, and `data` the
        // event, with its live drag.
        unsafe {
            let watch = l.cast::<DragWatch>();
            let event = data.cast::<sys::wlr_seat_request_start_drag_event>();
            (*watch).origin = (*event).origin;
            (*watch).drags.0 += 1;
            let destroy = &raw mut (*(*event).drag).events.destroy;
            sys::wl_signal_add(destroy, &raw mut (*watch).freed);
        }
    }

    unsafe extern "C" fn on_drag_freed(l: *mut sys::wl_listener, _: *mut std::ffi::c_void) {
        // SAFETY: `l` is the `freed` of a live `DragWatch`. wlroots asserts that
        // nothing listens any more after this.
        unsafe {
            unlink_test_listener(l);
            let watch = l.byte_sub(std::mem::offset_of!(DragWatch, freed));
            (*watch.cast::<DragWatch>()).drags.1 += 1;
        }
    }

    /// A client need not give a drag a source, if it is within the client.
    /// Refusing such a one frees it as well, and letting go of it over another
    /// client ends it.
    #[test]
    fn a_drag_without_a_source_is_freed() {
        let _serialised = crate::id::id_test_lock();
        struct App;
        impl crate::OutputHandler for App {}
        impl crate::ToplevelHandler for App {}
        impl crate::SeatHandler for App {}
        impl crate::FdHandler for App {}
        impl crate::LoopHandler for App {}

        const REGISTRY: u32 = 2;
        const SEAT: u32 = 3;
        const MANAGER: u32 = 4;
        const COMPOSITOR: u32 = 5;
        const DEVICE: u32 = 6;
        const ORIGIN: u32 = 7;
        const ICON: u32 = 8;
        const TOUCH: u32 = 9;

        let _guard = crate::test_support::test_display_guard();
        crate::interest::tests::headless_env();
        let display = crate::Display::new().expect("display");
        let backend = crate::Backend::autocreate(&display.event_loop()).expect("backend");
        let rt = Runtime::new().expect("runtime");
        rt.init_graphics(&display, &backend).expect("graphics");
        rt.create_seat(&display, "seat0").expect("seat");
        rt.enable_test_touch();
        let seat = rt.seat_ptr().expect("seat").as_ptr();
        let run = || {
            backend
                .run_all(&display, &mut App, &rt, crate::Until::Turns(5))
                .expect("run_all");
        };
        let unlinked = |notify| sys::wl_listener {
            link: sys::wl_list {
                prev: std::ptr::null_mut(),
                next: std::ptr::null_mut(),
            },
            notify,
        };
        let watch = Box::into_raw(Box::new(DragWatch {
            asked: unlinked(on_drag_asked),
            freed: unlinked(on_drag_freed),
            origin: std::ptr::null_mut(),
            drags: (0, 0),
        }));
        // SAFETY: the seat is live, and the watch until it is unlinked.
        unsafe {
            let signal = &raw mut (*seat).events.request_start_drag;
            sys::wl_signal_add(signal, &raw mut (*watch).asked);
        }
        // SAFETY: as above.
        let drags = || unsafe { (*watch).drags };

        let drag = |icon, serial| wire(DEVICE, 0, &[0, ORIGIN, icon, serial]);
        // With a surface that is known by the drag it asks for.
        let connect = || {
            let client = WireClient::connect(&display);
            client.send(&[wire(1, 1, &[REGISTRY])]);
            run();
            let globals = client.receive();
            let bind = |interface, id| WireClient::bind(&globals, REGISTRY, interface, id);
            client.send(&[
                bind("wl_seat", SEAT),
                bind("wl_data_device_manager", MANAGER),
                bind("wl_compositor", COMPOSITOR),
                wire(MANAGER, 1, &[DEVICE, SEAT]),
                wire(COMPOSITOR, 0, &[ORIGIN]),
                wire(COMPOSITOR, 0, &[ICON]),
                wire(SEAT, 2, &[TOUCH]),
                drag(0, 0xbad),
            ]);
            run();
            // SAFETY: as above.
            (client, unsafe { (*watch).origin })
        };
        let (_other, elsewhere) = connect();
        let (client, origin) = connect();
        assert_eq!(drags(), (2, 2), "of no input");
        rt.inner.session_locked.set(true);
        client.send(&[drag(ICON, 0xbad)]);
        run();
        rt.inner.session_locked.set(false);
        assert_eq!(drags(), (3, 3), "locked");

        // SAFETY: the client keeps its surface.
        let serial = unsafe { TouchFrame::of(&rt).send_down(origin, 0, 1, 0.0, 0.0) };
        client.send(&[drag(ICON, serial)]);
        run();
        assert_eq!(drags(), (4, 3), "it started");
        // SAFETY: as above, of the other client.
        unsafe { sys::wlr_seat_touch_point_focus(seat, elsewhere, 0, 1, 0.0, 0.0) };
        TouchFrame::of(&rt).send_up(0, 2);
        assert_eq!(drags(), (4, 3), "another finger");
        TouchFrame::of(&rt).send_up(0, 1);
        assert_eq!(drags(), (4, 4), "let go of");
        run();
        assert!(!rt.seat_has_explicit_grab());

        // SAFETY: linked above, and boxed there. No drag is left to be heard.
        unsafe {
            unlink_test_listener(&raw mut (*watch).asked);
            drop(Box::from_raw(watch));
        }
    }

    /// The seat is left free by a locker that dies, whatever took a grab on it
    /// since the lock, so that the next one gets the keys.
    #[test]
    fn a_grab_ends_with_the_locker_it_was_behind() {
        let _serialised = crate::id::id_test_lock();
        struct App;
        impl crate::OutputHandler for App {}
        impl crate::ToplevelHandler for App {}
        impl crate::SeatHandler for App {}
        impl crate::FdHandler for App {}
        impl crate::LoopHandler for App {}

        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let backend = crate::Backend::autocreate(&display.event_loop()).expect("backend");
        let rt = Runtime::new().expect("runtime");
        rt.init_graphics(&display, &backend).expect("graphics");
        rt.create_seat(&display, "seat0").expect("seat");
        rt.create_session_lock_manager(&display).expect("manager");
        let run = || {
            backend
                .run_all(&display, &mut App, &rt, crate::Until::Turns(5))
                .expect("run_all");
        };

        const REGISTRY: u32 = 2;
        const MANAGER: u32 = 3;
        const LOCK: u32 = 4;
        let client = WireClient::connect(&display);
        client.send(&[wire(1, 1, &[REGISTRY])]);
        run();
        let manager = "ext_session_lock_manager_v1";
        client.send(&[
            WireClient::bind(&client.receive(), REGISTRY, manager, MANAGER),
            wire(MANAGER, 1, &[LOCK]),
        ]);
        run();
        assert!(rt.session_lock_ptr().is_some());

        let seat = rt.seat_ptr().expect("seat").as_ptr();
        // SAFETY: the seat is live. A grab that does as the default one does,
        // but is another, stands in for a drag's or a menu's. It outlives its
        // time on the seat, which is over below.
        let (interface, mut grab) = unsafe {
            let default = (*seat).keyboard_state.default_grab;
            (
                std::ptr::read((*default).interface),
                std::ptr::read(default),
            )
        };
        grab.interface = &raw const interface;
        // SAFETY: as above.
        unsafe { (*seat).keyboard_state.grab = &raw mut grab };
        assert!(rt.seat_has_explicit_grab());
        drop(client);
        run();
        assert!(rt.session_lock_ptr().is_none());
        assert!(rt.is_session_locked());
        let grabbed = rt.seat_has_explicit_grab();
        // SAFETY: as above.
        unsafe { sys::wlr_seat_keyboard_end_grab(seat) };
        assert!(!grabbed);
    }

    /// A client that is found dead only as the last of a run is sent takes the
    /// grab on the seat with it, and the handler is still told.
    #[test]
    fn a_grab_that_ends_as_the_run_does_is_told() {
        let _serialised = crate::id::id_test_lock();
        struct App {
            /// Closed when asked whether to stop.
            client: Option<WireClient>,
            stop: Box<dyn Fn()>,
            told: bool,
        }
        impl crate::OutputHandler for App {}
        impl crate::ToplevelHandler for App {}
        impl crate::SeatHandler for App {
            fn grab_ended(&mut self) {
                self.told = true;
            }
        }
        impl crate::FdHandler for App {}
        impl crate::LoopHandler for App {
            fn should_stop(&mut self) -> bool {
                let last = self.client.take().is_some();
                if last {
                    (self.stop)();
                }
                last
            }
        }

        let _guard = crate::test_support::test_display_guard();
        crate::interest::tests::headless_env();
        let display = std::rc::Rc::new(crate::Display::new().expect("display"));
        let backend = crate::Backend::autocreate(&display.event_loop()).expect("backend");
        let rt = Runtime::new().expect("runtime");
        rt.init_graphics(&display, &backend).expect("graphics");
        rt.create_seat(&display, "seat0").expect("seat");
        rt.create_session_lock_manager(&display).expect("manager");
        let (shell, on) = (rt.clone(), std::rc::Rc::downgrade(&display));
        let mut app = App {
            client: None,
            // Every client is told of a new global.
            stop: Box::new(move || {
                let display = on.upgrade().expect("live");
                shell.create_xdg_shell(&display, 3).expect("shell");
            }),
            told: false,
        };
        let run = |app: &mut App| {
            backend
                .run_all(&display, app, &rt, crate::Until::Turns(5))
                .expect("run_all");
        };

        const REGISTRY: u32 = 2;
        const MANAGER: u32 = 3;
        let client = WireClient::connect(&display);
        client.send(&[wire(1, 1, &[REGISTRY])]);
        run(&mut app);
        let manager = "ext_session_lock_manager_v1";
        client.send(&[
            WireClient::bind(&client.receive(), REGISTRY, manager, MANAGER),
            wire(MANAGER, 1, &[4]),
        ]);
        run(&mut app);
        assert!(rt.session_lock_ptr().is_some());

        let seat = rt.seat_ptr().expect("seat").as_ptr();
        // SAFETY: the seat is live, and the grab a copy of the default one, as
        // in the test above. It outlives its time on the seat.
        let mut grab = unsafe { std::ptr::read((*seat).keyboard_state.default_grab) };
        // SAFETY: as above.
        let interface = unsafe { std::ptr::read(grab.interface) };
        grab.interface = &raw const interface;
        // SAFETY: as above.
        unsafe { (*seat).keyboard_state.grab = &raw mut grab };
        app.client = Some(client);
        run(&mut app);
        assert!(rt.session_lock_ptr().is_none(), "the client is gone");
        assert!(!rt.seat_has_explicit_grab());
        assert!(app.told);
    }

    /// An input method that outlives its run lets go of its keys, is
    /// deactivated and told that it is over, and a run later there is place for
    /// another. Its popups' nodes go too. wlroots asserts that none of the
    /// listeners is left. The client is a bare socket, as the bindings for this
    /// protocol are not among the test dependencies.
    #[test]
    fn the_input_method_is_let_go_of_with_its_run() {
        use crate::test_support::Scratch;

        let _serialised = crate::id::id_test_lock();
        /// Holds a key for the grab, and has a text input active, at the end.
        struct App(Runtime);
        impl crate::OutputHandler for App {}
        impl crate::ToplevelHandler for App {}
        impl crate::SeatHandler for App {}
        impl crate::FdHandler for App {}
        impl crate::LoopHandler for App {
            fn should_stop(&mut self) -> bool {
                if let Some(entry) = self.0.inner.input_method.borrow_mut().as_mut() {
                    entry.grab_keys = vec![30];
                    entry.focused_text_input = Some(1);
                }
                false
            }
        }

        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let backend = crate::Backend::autocreate(&display.event_loop()).expect("backend");
        let rt = Runtime::new().expect("runtime");
        rt.init_graphics(&display, &backend).expect("graphics");
        rt.create_seat(&display, "seat0").expect("seat");
        rt.create_input_method_manager(&display).expect("manager");
        let run = || {
            backend
                .run_all(&display, &mut App(rt.clone()), &rt, crate::Until::Turns(5))
                .expect("run_all");
        };

        let client = WireClient::connect(&display);
        const REGISTRY: u32 = 2;
        const SEAT: u32 = 3;
        const MANAGER: u32 = 4;
        const METHOD: u32 = 5;
        const GRAB: u32 = 6;
        client.send(&[wire(1, 1, &[REGISTRY])]);
        run();
        let globals = client.receive();
        let bind = |interface, id| WireClient::bind(&globals, REGISTRY, interface, id);
        client.send(&[
            bind("wl_seat", SEAT),
            bind("zwp_input_method_manager_v2", MANAGER),
            wire(MANAGER, 0, &[SEAT, METHOD]),
            wire(METHOD, 5, &[GRAB]),
        ]);

        let node = rt.create_tree_in_band(Band::Top).expect("tree");
        let popup = Scratch::<sys::wlr_input_popup_surface_v2>::new(|_| {}, |_| {});
        let fired = std::cell::Cell::new(false);
        // SAFETY: a zeroed scratch object, whose signal is initialised before it
        // is linked to. It and the flag outlive the listener.
        unsafe {
            let destroy = &raw mut (*popup.ptr).events.destroy;
            sys::wl_signal_init(destroy);
            rt.inner.input_method_popups.borrow_mut().insert(
                1,
                InputPopupEntry {
                    raw: NonNull::new(popup.ptr).expect("allocated"),
                    node: Some(node),
                    _destroy: crate::backend::Registration::link_flag(destroy, &fired),
                },
            );
            run();
            sys::wl_signal_emit_mutable(destroy, std::ptr::null_mut());
        }
        assert!(!fired.get(), "nothing listens any more");
        assert_eq!(rt.rt_debug_input_popup_count(), 0);
        assert_eq!(rt.node_position(node), None, "the node is gone");
        assert!(rt.inner.input_method.borrow().is_none());

        display.flush_clients().expect("not in a handler");
        let events = client.receive();
        let events: Vec<_> = unwire(&events)
            .into_iter()
            .filter(|(object, ..)| [METHOD, GRAB].contains(object))
            .map(|(object, opcode, args)| (object, opcode, args.last().copied()))
            .collect();
        // `key` with a state, `deactivate`, `done` and `unavailable`.
        let end = [
            (GRAB, 1, Some(0)),
            (METHOD, 1, None),
            (METHOD, 5, None),
            (METHOD, 6, None),
        ];
        assert_eq!(events, end);

        // Its object is still the client's to use, and is inert.
        client.send(&[wire(METHOD, 3, &[0]), wire(MANAGER, 0, &[SEAT, GRAB + 1])]);
        run();
        display.flush_clients().expect("not in a handler");
        let events = client.receive();
        let events = unwire(&events);
        assert!(events.iter().all(|(object, ..)| *object != 1), "{events:?}");
        assert!(
            events.contains(&(GRAB + 1, 1, &[])),
            "the next was let in, and ended with its run: {events:?}"
        );
    }

    /// wlroots asserts that the client can be told the name of the seat.
    #[test]
    fn a_transient_seat_is_refused_to_a_client_that_is_not_let_see_the_seat() {
        use crate::test_support::Scratch;
        use std::os::fd::IntoRawFd;
        use sys::wayland_sys::common::{wl_interface, wl_message};
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        unsafe extern "C" fn hide(
            _: *const wl_client,
            _: *const wl_global,
            _: *mut std::ffi::c_void,
        ) -> bool {
            false
        }

        let _guard = crate::test_support::test_display_guard();
        let display = crate::Display::new().expect("display");
        let rt = Runtime::new().expect("runtime");
        rt.create_seat(&display, "seat0").expect("seat");

        // As `ext_transient_seat_v1`.
        let event =
            |name: &'static std::ffi::CStr, signature: &'static std::ffi::CStr| wl_message {
                name: name.as_ptr(),
                signature: signature.as_ptr(),
                types: std::ptr::null(),
            };
        let events = [event(c"ready", c"u"), event(c"denied", c"")];
        let interface = wl_interface {
            name: c"wlr_test_seat".as_ptr(),
            version: 1,
            request_count: 0,
            requests: std::ptr::null(),
            event_count: 2,
            events: events.as_ptr(),
        };
        let (server, client_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let request = Scratch::<sys::wlr_transient_seat_v1>::new(|_| {}, |_| {});
        // SAFETY: the display is live and libwayland takes over the socket; the
        // client and the interface outlive the resource, which goes with its
        // client. Of the live, zeroed request only the resource is read.
        unsafe {
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_display_set_global_filter,
                display.as_ptr().cast(),
                hide,
                std::ptr::null_mut()
            );
            let client = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_create,
                display.as_ptr().cast(),
                server.into_raw_fd()
            );
            let resource = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_resource_create,
                client,
                &raw const interface,
                1,
                0
            );
            (*request.ptr).resource = resource.cast();
            let raw = NonNull::new(request.ptr).expect("allocated");
            let id = rt.record_transient_seat(raw, None);
            assert_eq!(rt.ready_transient_seat(id), TransientSeatAnswer::Answered);
            assert_eq!(rt.ready_transient_seat(id), TransientSeatAnswer::Unknown);
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_flush,
                client
            );
            ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_client_destroy,
                client
            );
        }
        let mut sent = Vec::new();
        std::io::Read::read_to_end(&mut { client_end }, &mut sent).expect("read the events");
        assert_eq!(sent.len(), 8, "one event without arguments: denied");
    }

    /// Only a frame of the locked scene that was presented tells a locker that
    /// an output shows it, and only an output that is there and on has to. The
    /// runtime's own watches hear of that when no run is there.
    #[test]
    fn only_a_presented_frame_of_the_locked_scene_counts() {
        use crate::test_support::Scratch;

        let rt = Runtime::new().expect("runtime");
        assert!(rt.all_outputs_show_the_lock(), "none is known");
        let scratch = [(); 2].map(|()| Scratch::<sys::wlr_output>::new(|_| {}, |_| {}));
        let [one, other] = [0, 1].map(|n| NonNull::new(scratch[n].ptr).expect("allocated"));
        // SAFETY: zeroed scratch objects, whose signals are initialised before
        // they are linked to, and which outlive the listeners.
        unsafe {
            for output in [one.as_ptr(), other.as_ptr()] {
                sys::wl_signal_init(&raw mut (*output).events.destroy);
                sys::wl_signal_init(&raw mut (*output).events.commit);
                sys::wl_signal_init(&raw mut (*output).events.present);
            }
            (*one.as_ptr()).enabled = true;
            crate::backend::watch_output(&rt, one);
            crate::backend::watch_output(&rt, other);
        }
        let commit = |output: NonNull<sys::wlr_output>, locked: bool, new_frame: bool| {
            // SAFETY: as above, with an event such as wlroots sends.
            unsafe {
                let mut state: sys::wlr_output_state = std::mem::zeroed();
                if new_frame {
                    state.committed = sys::wlr_output_state_field::WLR_OUTPUT_STATE_BUFFER.0;
                }
                let mut event: sys::wlr_output_event_commit = std::mem::zeroed();
                event.output = output.as_ptr();
                event.state = &raw const state;
                let seq = &raw mut (*output.as_ptr()).commit_seq;
                *seq = (*seq).wrapping_add(1);
                if locked {
                    rt.inner.painting_locked.set(Some(output));
                }
                let signal = &raw mut (*output.as_ptr()).events.commit;
                sys::wl_signal_emit_mutable(signal, (&raw mut event).cast());
                *seq
            }
        };
        let present = |output: NonNull<sys::wlr_output>, seq: u32, presented: bool| {
            // SAFETY: as above.
            unsafe {
                let mut event: sys::wlr_output_event_present = std::mem::zeroed();
                event.output = output.as_ptr();
                event.commit_seq = seq;
                event.presented = presented;
                let signal = &raw mut (*output.as_ptr()).events.present;
                sys::wl_signal_emit_mutable(signal, (&raw mut event).cast());
            }
        };
        let turn = |output: NonNull<sys::wlr_output>, on: bool| {
            // SAFETY: as above.
            unsafe { (*output.as_ptr()).enabled = on };
            commit(output, false, false);
        };
        let locked = || rt.all_outputs_show_the_lock();

        // The number of the commit wraps around on the way.
        // SAFETY: as above.
        unsafe { (*one.as_ptr()).commit_seq = u32::MAX - 1 };
        let desktop = commit(one, false, true);
        let first = commit(one, true, true);
        assert_eq!((desktop, first), (u32::MAX, 0));
        assert!(!locked(), "not presented");
        present(one, desktop, true);
        assert!(!locked(), "that was the desktop");
        present(one, desktop, false);
        present(one, first, true);
        assert!(locked());

        // Not if there was nothing to paint, and something else paints next.
        // SAFETY: as above. Of the scene output, wlroots reads whether there is
        // any damage, which an empty region says there is not, and its output.
        unsafe {
            let scene_output = Scratch::<sys::wlr_scene_output>::new(|_| {}, |_| {});
            let mut nothing: sys::pixman_region32_data_t = std::mem::zeroed();
            (*scene_output.ptr).WLR_PRIVATE.pending_commit_damage.data = &raw mut nothing;
            (*scene_output.ptr).output = one.as_ptr();
            rt.inner.session_locked.set(true);
            assert!(rt.commit_scene(scene_output.ptr, std::ptr::null()));
        }
        let foreign = commit(one, false, true);
        present(one, foreign, true);
        assert!(!locked(), "it may show anything");
        let seq = commit(one, true, true);
        let foreign = commit(one, false, true);
        present(one, seq, true);
        present(one, foreign, true);
        assert!(!locked(), "it was painted over");
        let seq = commit(one, true, true);
        present(one, seq, true);
        assert!(locked());

        // Another frame of the scene or a commit without one changes nothing,
        // but one that something else painted does.
        commit(one, true, true);
        commit(one, false, false);
        assert!(locked());
        let foreign = commit(one, false, true);
        present(one, foreign, true);
        assert!(!locked(), "it may show anything");

        // One that was not presented is of no use, and asks for another one.
        let discarded = commit(one, true, true);
        present(one, discarded, false);
        assert!(!locked());
        present(one, discarded, true);
        assert!(!locked());
        // A later one will do.
        commit(one, true, true);
        let later = commit(one, true, true);
        present(one, later, true);
        assert!(locked());

        // Only what is on counts, and that anew.
        turn(other, true);
        assert!(!locked());
        turn(other, false);
        assert!(locked());
        turn(one, false);
        turn(one, true);
        assert!(!locked(), "nothing was painted since");
        // SAFETY: as above.
        unsafe {
            let gone = &raw mut (*one.as_ptr()).events.destroy;
            sys::wl_signal_emit_mutable(gone, one.as_ptr().cast());
        }
        let known: Vec<_> = rt.inner.known_outputs.borrow().keys().copied().collect();
        assert_eq!(known, [other]);
        assert!(locked());
        drop(rt);
    }

    /// While the session is locked, every output that has yet to present that is
    /// asked for a frame again and again, though nothing changes on it.
    #[test]
    fn outputs_are_asked_for_a_locked_frame_until_there_is_one() {
        use crate::test_support::Scratch;
        use sys::wayland_sys::ffi_dispatch;
        #[allow(unused_imports)]
        use sys::wayland_sys::server::*;

        unsafe extern "C" fn ignore(_: *mut sys::wl_listener, _: *mut std::ffi::c_void) {}

        let display = crate::Display::new().expect("display");
        let rt = Runtime::new().expect("runtime");
        let scratch = [(); 2].map(|()| Scratch::<sys::wlr_output>::new(|_| {}, |_| {}));
        let lock = Scratch::<sys::wlr_session_lock_v1>::new(|_| {}, |_| {});
        let [one, other] = [0, 1].map(|n| NonNull::new(scratch[n].ptr).expect("allocated"));
        // SAFETY: zeroed scratch objects, whose signals are initialised before
        // they are linked to, and which outlive the listeners. With a frame
        // pending wlroots does no more than note that one is needed.
        unsafe {
            let event_loop = ffi_dispatch!(
                sys::wayland_sys::server::wayland_server_handle(),
                wl_display_get_event_loop,
                display.as_ptr().cast()
            );
            for output in [one, other] {
                let output = output.as_ptr();
                sys::wl_signal_init(&raw mut (*output).events.destroy);
                sys::wl_signal_init(&raw mut (*output).events.commit);
                sys::wl_signal_init(&raw mut (*output).events.present);
                sys::wl_signal_init(&raw mut (*output).events.needs_frame);
                (*output).event_loop = event_loop.cast();
                (*output).frame_pending = true;
            }
            (*one.as_ptr()).enabled = true;
            crate::backend::watch_output(&rt, one);
            crate::backend::watch_output(&rt, other);
        }
        // SAFETY: as above.
        let asked = |output: NonNull<sys::wlr_output>| unsafe {
            std::mem::take(&mut (*output.as_ptr()).needs_frame)
        };
        let wait = || {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(250);
            while std::time::Instant::now() < end {
                display.event_loop().dispatch(10).expect("dispatch");
            }
        };
        rt.ask_for_locked_frames();
        wait();
        assert!(!asked(one), "not locked");

        // SAFETY: as above.
        unsafe {
            let events = &raw mut (*lock.ptr).events;
            sys::wl_signal_init(&raw mut (*events).unlock);
            sys::wl_signal_init(&raw mut (*events).destroy);
            let watch = [&raw mut (*events).unlock, &raw mut (*events).destroy].map(|signal| {
                crate::backend::Registration::link_bare(
                    signal,
                    ignore,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            });
            rt.begin_session_lock(NonNull::new(lock.ptr).expect("allocated"), watch);
        }
        assert!(asked(one), "at once");
        for _ in 0..2 {
            wait();
            assert!(asked(one) && !asked(other));
        }
        // SAFETY: as above.
        unsafe { (*other.as_ptr()).enabled = true };
        rt.inner.known_outputs.borrow()[&one]
            .frame
            .set(LockedFrame::Presented);
        wait();
        assert!(!asked(one) && asked(other));
        // Once each has presented one, none is asked, until one is given
        // something else.
        rt.inner.known_outputs.borrow()[&other]
            .frame
            .set(LockedFrame::Presented);
        wait();
        asked(other);
        wait();
        assert!(!asked(one) && !asked(other));
        rt.output_committed(one, true);
        assert!(!asked(one), "it may be painted by something else");
        for _ in 0..2 {
            wait();
            assert!(asked(one) && !asked(other));
        }
        // That goes on when the locker is gone, and when another output is.
        rt.inner.forget_session_lock();
        // SAFETY: as above.
        unsafe {
            let gone = &raw mut (*other.as_ptr()).events.destroy;
            sys::wl_signal_emit_mutable(gone, other.as_ptr().cast());
        }
        asked(one);
        wait();
        assert!(asked(one));
        // But not after an unlock, nor for a runtime that is gone.
        rt.unlock_session();
        wait();
        asked(one);
        wait();
        rt.output_committed(one, true);
        wait();
        assert!(!asked(one));
        rt.inner.session_locked.set(true);
        rt.output_committed(one, true);
        drop(rt);
        wait();
        assert!(!asked(one));
    }

    /// A scene output needs a renderer, a size and a swapchain of that size.
    /// The size is the one a backend with modes starts without, which headless
    /// never does.
    #[test]
    fn a_scene_output_without_a_renderer_or_a_size_cannot_render() {
        use crate::test_support::Scratch;

        let output = Scratch::<sys::wlr_output>::new(|_| {}, |_| {});
        let scene_output = Scratch::<sys::wlr_scene_output>::new(|_| {}, |_| {});
        let swapchain = Scratch::<sys::wlr_swapchain>::new(|_| {}, |_| {});
        let (output, scene_output) = (output.ptr, scene_output.ptr);
        let swapchain = swapchain.ptr;
        // SAFETY: live, zeroed scratch objects of which only these plain fields
        // are read; the renderer is compared with null and no more.
        unsafe {
            (*scene_output).output = output;
            let can = |renderer: bool, size: (i32, i32), swapchain_size: Option<(i32, i32)>| {
                (*output).renderer = if renderer {
                    NonNull::dangling().as_ptr()
                } else {
                    std::ptr::null_mut()
                };
                ((*output).width, (*output).height) = size;
                let of = swapchain_size.map_or(std::ptr::null(), |size| {
                    ((*swapchain).width, (*swapchain).height) = size;
                    swapchain.cast_const()
                });
                scene_output_can_render(scene_output, of, std::ptr::null())
            };
            assert!(can(true, (8, 6), None));
            assert!(can(true, (8, 6), Some((8, 6))));
            assert!(!can(false, (8, 6), None));
            assert!(!can(true, (0, 6), None));
            assert!(!can(true, (8, 0), None));
            assert!(!can(true, (8, 6), Some((6, 8))));

            // The transform is compared with null and no more.
            ((*output).width, (*output).height) = (8, 6);
            (*output).renderer = NonNull::dangling().as_ptr();
            let transform = NonNull::dangling().as_ptr();
            let can =
                |transform| scene_output_can_render(scene_output, std::ptr::null(), transform);
            assert!(can(transform));
            (*output).image_description = NonNull::dangling().as_ptr();
            assert!(!can(transform));
            assert!(can(std::ptr::null_mut()));
        }
    }

    /// Same record/resolve/sweep round-trip for virtual pointers.
    #[test]
    fn virtual_pointer_record_resolves_and_device_sweep_evicts() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let rt = Runtime::new().expect("runtime");
        // SAFETY: as in the keyboard test above.
        let vp = unsafe { alloc_zeroed(Layout::new::<sys::wlr_virtual_pointer_v1>()) }
            .cast::<sys::wlr_virtual_pointer_v1>();
        assert!(!vp.is_null(), "allocation failed");
        // SAFETY: as above.
        let vp_nn = unsafe { NonNull::new_unchecked(vp) };

        let id = rt.record_virtual_pointer(vp_nn);
        assert_eq!(rt.rt_debug_virtual_pointer_count(), 1);
        // SAFETY: `vp` is live; compared, never dereferenced.
        unsafe {
            assert_eq!(rt.try_virtual_pointer(vp_nn.as_ptr()), Some(id));
        }

        // SAFETY: as above.
        let p = unsafe { NonNull::new_unchecked(&raw mut (*vp_nn.as_ptr()).pointer) };
        rt.forget_virtual_pointers_for_pointer(p);
        assert_eq!(rt.rt_debug_virtual_pointer_count(), 0);
        // SAFETY: as above.
        unsafe {
            assert!(rt.try_virtual_pointer(vp_nn.as_ptr()).is_none());
        }
        // SAFETY: as above — swept first, so nothing resolves past here.
        unsafe { dealloc(vp.cast(), Layout::new::<sys::wlr_virtual_pointer_v1>()) };
    }

    /// Recording a transient-seat request makes it resolve. Answering is
    /// the request's end — not exercised here, since `ready`/`deny` send on
    /// a live client resource this test cannot fabricate — but the pending
    /// half (record, resolve, count) is plain table bookkeeping over
    /// scratch memory, like the virtual-device tests above.
    #[test]
    fn transient_seat_record_resolves_while_pending() {
        use std::alloc::{Layout, alloc_zeroed};

        let rt = Runtime::new().expect("runtime");
        // SAFETY: as in the virtual-device tests above.
        let ts = unsafe { alloc_zeroed(Layout::new::<sys::wlr_transient_seat_v1>()) }
            .cast::<sys::wlr_transient_seat_v1>();
        assert!(!ts.is_null(), "allocation failed");
        // SAFETY: as above.
        let ts_nn = unsafe { NonNull::new_unchecked(ts) };

        let id = rt.record_transient_seat(ts_nn, None);
        assert_eq!(rt.rt_debug_transient_seat_count(), 1);
        // SAFETY: `ts` is live; compared, never dereferenced.
        unsafe {
            assert_eq!(rt.try_transient_seat(ts_nn.as_ptr()), Some(id));
        }
        // The allocation outlives the test without a `dealloc`: the entry
        // still names it, and only an answer (`ready`/`deny` on a live
        // client resource, untestable here) consumes the entry — so freeing
        // first would leave the table naming freed memory. The runtime (and
        // its table) drops with the test; the scratch bytes go with the
        // process, like the decoration fixture's.
    }

    /// Forgetting a transient-seat request evicts exactly its key, and
    /// forgetting a missing key is a harmless no-op — the contract the
    /// resource-destroy listener relies on, since an answered request is
    /// already gone by the time its resource dies.
    ///
    /// This drives the evict function directly rather than firing a real
    /// resource-destroy emission through the listener: no headless test in
    /// this crate fabricates a live `wl_client`/`wl_resource` (that needs a
    /// display connection), and the nearest emission precedent — the
    /// tablet-destroy test — only drives `wl_signal`-based emissions, which
    /// a resource's libwayland-private destroy list is not. The evict is
    /// the whole of the listener's runtime effect, so this exercises the
    /// load-bearing half exactly.
    #[test]
    fn forget_transient_seat_evicts_only_its_key_and_missing_is_noop() {
        use std::alloc::{Layout, alloc_zeroed};

        let rt = Runtime::new().expect("runtime");
        // SAFETY: as in the virtual-device tests above — scratch memory,
        // addresses only, never read or passed to FFI.
        let alloc = |ty: Layout| unsafe { alloc_zeroed(ty) };
        let a =
            alloc(Layout::new::<sys::wlr_transient_seat_v1>()).cast::<sys::wlr_transient_seat_v1>();
        let b =
            alloc(Layout::new::<sys::wlr_transient_seat_v1>()).cast::<sys::wlr_transient_seat_v1>();
        assert!(!a.is_null() && !b.is_null(), "allocation failed");
        // SAFETY: non-null per the assert; no reference is ever formed.
        let (a_nn, b_nn) = unsafe { (NonNull::new_unchecked(a), NonNull::new_unchecked(b)) };

        let a_id = rt.record_transient_seat(a_nn, None);
        let b_id = rt.record_transient_seat(b_nn, None);
        assert_eq!(rt.rt_debug_transient_seat_count(), 2);

        // Evicting a key that was never recorded changes nothing.
        rt.inner.forget_transient_seat(usize::MAX - 7);
        assert_eq!(
            rt.rt_debug_transient_seat_count(),
            2,
            "evict-missing must be a harmless no-op"
        );

        rt.inner.forget_transient_seat(a_id.0);
        assert_eq!(rt.rt_debug_transient_seat_count(), 1);
        // SAFETY: both allocations are live; compared, never dereferenced.
        unsafe {
            assert!(rt.try_transient_seat(a).is_none(), "evicted key must miss");
            assert_eq!(
                rt.try_transient_seat(b),
                Some(b_id),
                "the surviving request must keep resolving"
            );
        }

        // Double-evict is the same no-op — the answer-then-destroy ordering.
        rt.inner.forget_transient_seat(a_id.0);
        assert_eq!(rt.rt_debug_transient_seat_count(), 1);

        // The manager-destroy path clears whatever is still pending.
        rt.clear_transient_seats();
        assert_eq!(rt.rt_debug_transient_seat_count(), 0);
        // SAFETY: as above.
        unsafe {
            assert!(rt.try_transient_seat(b).is_none());
        }
    }

    /// Allocator reuse must not resurrect a stale transient-seat id: record,
    /// evict (the answer's table effect, without the sends a live client
    /// resource would need), re-record the same address, and the old id
    /// must miss while the new one resolves.
    #[test]
    fn transient_seat_id_does_not_survive_address_reuse() {
        use std::alloc::{Layout, alloc_zeroed};

        let rt = Runtime::new().expect("runtime");
        // SAFETY: non-zero layout; null-checked below; scratch memory whose
        // address is only ever compared, never read or passed to FFI.
        let ts = unsafe { alloc_zeroed(Layout::new::<sys::wlr_transient_seat_v1>()) }
            .cast::<sys::wlr_transient_seat_v1>();
        assert!(!ts.is_null(), "allocation failed");
        // SAFETY: non-null per the assert; no reference is ever formed.
        let ts_nn = unsafe { NonNull::new_unchecked(ts) };

        let old = rt.record_transient_seat(ts_nn, None);
        // The answer consumes the entry; `forget` is that consumption's
        // table effect (the `ready`/`deny` sends need a live client
        // resource no headless test can fabricate). Evicting, then
        // re-recording the same address, is exactly what allocator reuse
        // looks like to this table.
        rt.inner.forget_transient_seat(old.0);
        let new = rt.record_transient_seat(ts_nn, None);
        assert_eq!(
            old.0, new.0,
            "the test re-recorded the same address, so only the generation differs"
        );
        assert_ne!(old, new, "a re-recorded address must mint a new id");

        // The stale id misses without touching FFI: the miss path returns
        // before any pointer is read, so this is safe on scratch memory.
        assert_eq!(
            rt.ready_transient_seat(old),
            TransientSeatAnswer::Unknown,
            "the pre-reuse id must miss after address reuse"
        );
        // SAFETY: `ts` is live; compared, never dereferenced.
        unsafe {
            assert_eq!(
                rt.try_transient_seat(ts),
                Some(new),
                "the address resolves under its new generation only"
            );
        }
    }

    /// Creating a keyboard group tracks it under its own address: it
    /// resolves, its embedded keyboard snapshots, and destroying it evicts
    /// it — a second destroy misses, like every other by-id destroy here.
    #[test]
    fn keyboard_group_create_try_state_destroy_round_trip() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let rt = Runtime::new().expect("runtime");
        let id = rt
            .create_keyboard_group()
            .expect("wlroots allocates a keyboard group");
        assert_eq!(
            rt.rt_debug_keyboard_group_count(),
            1,
            "creating a group must track exactly one"
        );

        // The table key is the group's own address: peek it out the same
        // way the destroy handler would recover it, so `try` is driven
        // against the real object rather than a fabrication.
        let raw = rt
            .inner
            .keyboard_groups
            .borrow()
            .get(&id.0)
            .expect("just created")
            .raw;
        // SAFETY: `raw` is live — the entry stands until the destroy below.
        // The address is compared, never dereferenced.
        unsafe {
            assert_eq!(
                rt.try_keyboard_group(raw.as_ptr()),
                Some(id),
                "the created group must resolve to its id"
            );
        }
        assert!(
            rt.keyboard_group_state(id).is_some(),
            "the group's embedded keyboard must snapshot"
        );

        assert!(
            rt.destroy_keyboard_group(id),
            "destroying a tracked group must report success"
        );
        assert_eq!(rt.rt_debug_keyboard_group_count(), 0);
        assert!(
            rt.keyboard_group_state(id).is_none(),
            "a destroyed group's id must miss"
        );
        // SAFETY: `try` compares the address without dereferencing it, and
        // nothing recycled it in between — the entry is gone, so this must
        // miss rather than resolve stale.
        unsafe {
            assert!(
                rt.try_keyboard_group(raw.as_ptr()).is_none(),
                "a destroyed group's address must miss"
            );
        }
        assert!(
            !rt.destroy_keyboard_group(id),
            "destroying the same group twice must miss the second time"
        );

        // Null misses without touching anything.
        // SAFETY: null is the documented miss case for the lookup.
        unsafe {
            assert!(rt.try_keyboard_group(std::ptr::null_mut()).is_none());
        }
        // A live-but-untracked group misses too: allocated like the
        // virtual-device fixtures (never materialised as a value, for the
        // reason `record_toplevel_with_surface` documents), recorded
        // nowhere, freed at the end of this test.
        // SAFETY: non-zero layout; null-checked; the address is only ever
        // compared, never read or passed to FFI.
        let stray = unsafe { alloc_zeroed(Layout::new::<sys::wlr_keyboard_group>()) }
            .cast::<sys::wlr_keyboard_group>();
        assert!(!stray.is_null(), "allocation failed");
        // SAFETY: `stray` is live and untracked; compared, never
        // dereferenced.
        unsafe {
            assert!(
                rt.try_keyboard_group(stray).is_none(),
                "an untracked group must miss"
            );
        }
        // SAFETY: `stray` was never recorded, so nothing resolves to it
        // past this point; same layout as allocated.
        unsafe { dealloc(stray.cast(), Layout::new::<sys::wlr_keyboard_group>()) };

        // A dangling id misses on both id-taking accessors.
        let dangling = KeyboardGroupId::dangling_nth_for_test(1);
        assert!(
            rt.keyboard_group_state(dangling).is_none(),
            "an unknown group id must snapshot to nothing"
        );
        assert!(
            !rt.destroy_keyboard_group(dangling),
            "destroying an unknown group must miss"
        );
    }

    /// The keyboard snapshot's Some-path: a scratch `wlr_keyboard` with a
    /// valid keymap string snapshots byte-identical, a null keymap snapshots
    /// to `None`, and spec-violating bytes degrade to replacement characters
    /// rather than aborting the read — while `leds` and the repeat pair
    /// round-trip verbatim.
    ///
    /// The keyboard is a scratch fixture, not a live wlroots object:
    /// zeroed heap memory (`alloc_zeroed`, never materialised as a value —
    /// the struct embeds a `wlr_input_device` with listeners, for the
    /// reason the decoration-staging test documents). Only `leds`,
    /// `keymap_string` and `repeat_info` are ever written, and
    /// `wlr_keyboard_get_modifiers` only reads the inline modifier fields
    /// (verified against this build's wlroots: no `xkb_state` deref), so a
    /// zeroed scratch answers it with `0`. The allocation is freed at the
    /// end of this test; the snapshots own everything they return.
    #[test]
    fn keyboard_snapshot_copies_keymap_leds_and_repeat_verbatim() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};
        use std::ffi::CString;

        // SAFETY: the layout is non-zero-sized, so `alloc_zeroed` returns
        // either null (checked below) or a suitably aligned, zeroed
        // allocation of exactly that size, live until the `dealloc` at the
        // end of this test.
        let kb =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_keyboard>()) }.cast::<sys::wlr_keyboard>();
        assert!(!kb.is_null(), "allocation failed");

        // A valid keymap, held alive for the whole test: the snapshot copies
        // it out, so every assertion below reads owned `String`s.
        let keymap = CString::new("xkb_keymap { test };").expect("no interior NUL");
        // SAFETY: `kb` is a live, exclusively-owned allocation; `leds`,
        // `keymap_string` and `repeat_info` are in bounds, and the pointer
        // stored is the live `keymap` above.
        unsafe {
            (*kb).leds = 0b101;
            (*kb).repeat_info.rate = 25;
            (*kb).repeat_info.delay = 600;
            (*kb).keymap_string = keymap.as_ptr().cast_mut();
        }
        // SAFETY: `kb` is live; forming the shared borrow reads only the
        // fields staged above plus the zeroed modifier words.
        let kb_ref = unsafe { &*kb };
        let committed = KeyboardState::from_raw(kb_ref);
        let pending = PendingKeyboardState::from_raw(kb_ref);
        assert_eq!(
            committed.keymap,
            Some("xkb_keymap { test };".to_string()),
            "a valid keymap must snapshot byte-identical"
        );
        assert_eq!(
            pending.keymap, committed.keymap,
            "the pending half reads the same live keyboard"
        );
        assert_eq!(committed.leds, 0b101, "leds must round-trip verbatim");
        assert_eq!(
            (committed.repeat_rate, committed.repeat_delay),
            (25, 600),
            "the repeat pair must round-trip verbatim"
        );
        assert_eq!(
            (pending.repeat_rate, pending.repeat_delay),
            (25, 600),
            "and so must the pending half's"
        );
        assert_eq!(
            committed.modifiers,
            crate::seat::Modifiers::default(),
            "a zeroed scratch holds no modifiers"
        );

        // Null keymap: no keymap yet.
        // SAFETY: as above; storing null is the documented `None` case.
        unsafe {
            (*kb).keymap_string = std::ptr::null_mut();
        }
        // SAFETY: as above.
        let snap = KeyboardState::from_raw(unsafe { &*kb });
        assert_eq!(
            snap.keymap, None,
            "a null keymap pointer must snapshot to None"
        );

        // Spec-violating bytes: Wayland requires valid UTF-8, so these only
        // ever arrive from a broken client — replaced, not rejected.
        let bad = b"\xff\xfe invalid \x80\0";
        // SAFETY: as above; `bad` is live and NUL-terminated.
        unsafe {
            (*kb).keymap_string = bad.as_ptr() as *mut _;
        }
        // SAFETY: as above. Reaching the assertion past this call is the
        // no-abort proof: a strict decode would panic here instead.
        let snap = KeyboardState::from_raw(unsafe { &*kb });
        let keymap = snap.keymap.expect("invalid UTF-8 must still snapshot");
        assert!(
            keymap.contains('\u{FFFD}'),
            "spec-violating bytes must degrade to replacement characters, got {keymap:?}"
        );
        assert!(
            keymap.contains("invalid"),
            "the valid span must survive verbatim, got {keymap:?}"
        );

        drop(keymap);
        // SAFETY: the snapshots above own their strings, so nothing borrows
        // this allocation past this point; same layout as allocated.
        unsafe { dealloc(kb.cast(), Layout::new::<sys::wlr_keyboard>()) };
    }

    /// The shortcuts-inhibitor table half: recording makes
    /// `set_shortcuts_inhibitor_active` drive `shortcuts_inhibited`, and an
    /// unknown id changes nothing.
    ///
    /// The inhibitor is scratch (`alloc_zeroed`, for the reason the
    /// keyboard-snapshot test documents). `set_..._active` also sends the
    /// client's wire event — e2e-only, like every other send here — so this
    /// stages the C struct's own `active` flag to match each call: wlroots'
    /// `activate`/`deactivate` early-return when the flag already holds, and
    /// the early-return path touches no `resource` (a null one would trap
    /// in `wl_resource_post_event`). What this pins is the table
    /// bookkeeping around that no-op send: gutting the `entry.active` store
    /// or the `inhibited()` scan fails it; deleting the send itself does
    /// not (that half needs a live client).
    #[test]
    fn shortcuts_inhibitor_table_drives_inhibited_without_wire() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let rt = Runtime::new().expect("runtime");
        // SAFETY: non-zero layout; null-checked below; scratch memory whose
        // `active` field is staged through the raw pointer only.
        let raw =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_keyboard_shortcuts_inhibitor_v1>()) }
                .cast::<sys::wlr_keyboard_shortcuts_inhibitor_v1>();
        assert!(!raw.is_null(), "allocation failed");
        // SAFETY: non-null per the assert; no reference is ever formed.
        let raw_nn = unsafe { NonNull::new_unchecked(raw) };

        let id = ShortcutsInhibitorId(next_id() as usize);
        rt.record_shortcuts_inhibitor(id, raw_nn, false);
        assert!(
            !rt.shortcuts_inhibited(),
            "a freshly recorded, inactive inhibitor inhibits nothing"
        );

        // Stage the C flag to match: `activate` then early-returns instead
        // of sending on the null resource.
        // SAFETY: `raw` is live and exclusively owned; `active` is in
        // bounds.
        unsafe {
            (*raw).active = true;
        }
        assert!(
            rt.set_shortcuts_inhibitor_active(id, true),
            "activating a tracked inhibitor must report success"
        );
        assert!(
            rt.shortcuts_inhibited(),
            "an active inhibitor must read back as inhibited"
        );

        // SAFETY: as above.
        unsafe {
            (*raw).active = false;
        }
        assert!(
            rt.set_shortcuts_inhibitor_active(id, false),
            "deactivating a tracked inhibitor must report success"
        );
        assert!(
            !rt.shortcuts_inhibited(),
            "no active inhibitor must read back as uninhibited"
        );

        // Unknown ids miss without changing anything.
        let dangling = ShortcutsInhibitorId::dangling_nth_for_test(1);
        assert!(
            !rt.set_shortcuts_inhibitor_active(dangling, true),
            "driving an unknown inhibitor must miss"
        );
        assert!(
            !rt.shortcuts_inhibited(),
            "the miss must not have activated anything"
        );

        rt.forget_shortcuts_inhibitor(id);
        // SAFETY: the only entry naming this allocation is gone, so nothing
        // resolves to it past this point; same layout as allocated.
        unsafe {
            dealloc(
                raw.cast(),
                Layout::new::<sys::wlr_keyboard_shortcuts_inhibitor_v1>(),
            )
        };
    }

    /// `ready` with a pending id but no seat answers `NoSeatYet` and keeps
    /// the request: the id stays retryable rather than dying with the
    /// compositor's too-early answer.
    ///
    /// The `Answered` half is e2e-only: answering sends on the request's
    /// client resource (`wl_resource_get_client` unconditionally reads it),
    /// and a `wl_resource` is opaque even to this crate's own bindings, so
    /// no headless test can fabricate one — the same reason the popup tests
    /// pin their destroy counting downstream instead of here.
    #[test]
    fn ready_transient_seat_without_seat_keeps_the_request_pending() {
        use std::alloc::{Layout, alloc_zeroed};

        let rt = Runtime::new().expect("runtime");
        // No seat was ever created on this runtime, so every answer must
        // take the retryable path.
        // SAFETY: as in the virtual-device tests — scratch memory, address
        // only, never read or passed to FFI (the `NoSeatYet` path returns
        // before any pointer is read).
        let ts = unsafe { alloc_zeroed(Layout::new::<sys::wlr_transient_seat_v1>()) }
            .cast::<sys::wlr_transient_seat_v1>();
        assert!(!ts.is_null(), "allocation failed");
        // SAFETY: non-null per the assert; no reference is ever formed.
        let ts_nn = unsafe { NonNull::new_unchecked(ts) };

        let id = rt.record_transient_seat(ts_nn, None);
        assert_eq!(
            rt.ready_transient_seat(id),
            TransientSeatAnswer::NoSeatYet,
            "a pending request with no seat to offer must stay retryable"
        );
        assert_eq!(
            rt.rt_debug_transient_seat_count(),
            1,
            "the retryable answer must consume nothing"
        );
        // SAFETY: `ts` is live; compared, never dereferenced.
        unsafe {
            assert_eq!(
                rt.try_transient_seat(ts),
                Some(id),
                "the retained request must keep resolving under its id"
            );
        }

        // An id that was never announced is final, not retryable.
        assert_eq!(
            rt.ready_transient_seat(TransientSeatId::dangling_nth_for_test(1)),
            TransientSeatAnswer::Unknown,
            "an unknown id must miss as unknown, not as retryable"
        );
        // The allocation outlives the test without a `dealloc`: the entry
        // still names it (see `transient_seat_record_resolves_while_pending`
        // for why freeing first would leave the table naming freed memory).
    }

    /// Recording the same virtual keyboard twice refreshes the same id
    /// rather than tracking it twice — the same idempotence
    /// `ensure_tablet_tool` keeps for hardware tools.
    #[test]
    fn double_record_virtual_keyboard_refreshes_the_same_id() {
        use std::alloc::{Layout, alloc_zeroed, dealloc};

        let rt = Runtime::new().expect("runtime");
        // SAFETY: as in `virtual_keyboard_record_resolves_and_device_sweep_evicts`.
        let vk = unsafe { alloc_zeroed(Layout::new::<sys::wlr_virtual_keyboard_v1>()) }
            .cast::<sys::wlr_virtual_keyboard_v1>();
        assert!(!vk.is_null(), "allocation failed");
        // SAFETY: non-null per the assert above; no reference is ever formed
        // through it, only raw field addresses taken by `record` below.
        let vk_nn = unsafe { NonNull::new_unchecked(vk) };

        let first = rt.record_virtual_keyboard(vk_nn);
        let second = rt.record_virtual_keyboard(vk_nn);
        assert_eq!(
            first, second,
            "a second record of the same object must refresh the same id"
        );
        assert_eq!(
            rt.rt_debug_virtual_keyboard_count(),
            1,
            "a second record must not track a second entry"
        );
        // SAFETY: `vk` is live; the address is compared, never dereferenced.
        unsafe {
            assert_eq!(
                rt.try_virtual_keyboard(vk_nn.as_ptr()),
                Some(first),
                "the object must resolve under the refreshed id"
            );
        }

        // Sweep through the device path so the entry is gone before the
        // allocation is freed.
        // SAFETY: as in the sweep test — a raw field address through live
        // scratch memory, compared but never read.
        let kb = unsafe { NonNull::new_unchecked(&raw mut (*vk_nn.as_ptr()).keyboard) };
        rt.forget_virtual_keyboards_for_keyboard(kb);
        assert_eq!(rt.rt_debug_virtual_keyboard_count(), 0);
        // SAFETY: the sweep evicted the only entry naming this allocation;
        // same layout as allocated.
        unsafe { dealloc(vk.cast(), Layout::new::<sys::wlr_virtual_keyboard_v1>()) };
    }

    /// `set_decoration_mode`'s central hazard (see its own doc): calling
    /// straight through to `wlr_xdg_toplevel_decoration_v1_set_mode` before
    /// the toplevel's surface is initialized asserts inside wlroots. This
    /// cannot be exercised end-to-end without a live client (same
    /// limitation the crate's own integration test doc states), but the
    /// staging decision itself is plain Rust bookkeeping — it reads
    /// `toplevel->base->initialized` and, when false, never dereferences
    /// the decoration pointer at all — so a fake but real (zeroed,
    /// heap-allocated) `wlr_xdg_surface`/`wlr_xdg_toplevel` pair exercises
    /// it exactly, with a dangling decoration pointer standing in safely
    /// for the reason `forget_decoration_purges_the_decoration_entry_and_leaves_the_toplevel_alone`
    /// already relies on: nothing on this path reads through it.
    #[test]
    fn set_decoration_mode_stages_rather_than_sends_before_the_surface_is_initialized() {
        use std::alloc::{Layout, alloc_zeroed};

        let rt = Runtime::new().expect("runtime");
        let id = ToplevelId(next_id());

        // Allocated rather than `std::mem::zeroed`-ed, for the reason
        // `backend.rs`'s `ScratchOutput` documents: both structs embed
        // `wl_listener`s whose bare function pointers are UB to
        // *materialise* as a zero value, so the bytes are only ever
        // touched through a raw pointer, and `initialized`/`base` are the
        // only two fields this test — or the code path it exercises — ever
        // reads.
        //
        // SAFETY: both layouts are non-zero-sized, so `alloc_zeroed`
        // returns either null (checked below) or a suitably aligned, zeroed
        // allocation of exactly that size, for the duration of this test
        // (leaked deliberately; a scratch fixture, not a `wlr_*` object
        // this crate ever tears down).
        let surface = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_surface>()) }
            .cast::<sys::wlr_xdg_surface>();
        assert!(!surface.is_null(), "allocation failed");
        let toplevel = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_toplevel>()) }
            .cast::<sys::wlr_xdg_toplevel>();
        assert!(!toplevel.is_null(), "allocation failed");
        // SAFETY: both allocations are freshly zeroed and exclusively owned;
        // `initialized` (a `bool`) and `base` (a `*mut wlr_xdg_surface`) are
        // both in bounds, and zero is already their correct starting value
        // for this test (`initialized = false`) or is about to be
        // overwritten (`base`).
        unsafe {
            (*surface).initialized = false;
            (*toplevel).base = surface;
        }

        let toplevel_raw = NonNull::new(toplevel).expect("allocation succeeded, so non-null");
        rt.record_toplevel(id, toplevel_raw, NonNull::<sys::wlr_scene_tree>::dangling());
        rt.record_decoration(
            id,
            NonNull::<sys::wlr_xdg_toplevel_decoration_v1>::dangling(),
        );

        assert_eq!(
            rt.set_decoration_mode(id, DecorationMode::ServerSide),
            Some(()),
            "staging still reports success to the caller"
        );
        assert!(
            rt.decoration_dispatch_flag(id),
            "the request-answered flag is set even when the send is only staged"
        );
        assert_eq!(
            rt.take_staged_decoration_mode(id),
            Some(DecorationMode::ServerSide),
            "the staged decision must be retrievable, and must be the value passed in"
        );
        assert_eq!(
            rt.take_staged_decoration_mode(id),
            None,
            "taking it clears it, so a second flush cannot resend a stale decision"
        );
    }

    /// The exact regression the fix closes: an immediate answer (the
    /// surface already initialized) must clear any earlier staged decision,
    /// or a later flush resends it and silently overrides whatever was just
    /// sent.
    ///
    /// This calls the real production code that enforces it —
    /// [`Runtime::mark_decoration_answered`], the bookkeeping
    /// `set_decoration_mode`'s immediate branch calls right after its FFI
    /// send — rather than the public method itself, which cannot be driven
    /// here: an earlier version of this test called `set_decoration_mode`
    /// directly, against a real `wl_client`/`wl_resource` and a `initialized
    /// = true` (but otherwise blank) `wlr_xdg_surface`, and it segfaulted
    /// inside wlroots' real `wlr_xdg_surface_schedule_configure` — verified
    /// empirically, not assumed, before `mark_decoration_answered` was
    /// pulled out into its own, separately-callable unit specifically so
    /// this invariant could be pinned without that crash. See that
    /// method's own doc for the full argument.
    #[test]
    fn mark_decoration_answered_clears_any_staged_decision() {
        let rt = Runtime::new().expect("runtime");
        let id = ToplevelId(next_id());
        rt.record_toplevel(
            id,
            NonNull::<sys::wlr_xdg_toplevel>::dangling(),
            NonNull::<sys::wlr_scene_tree>::dangling(),
        );
        rt.record_decoration(
            id,
            NonNull::<sys::wlr_xdg_toplevel_decoration_v1>::dangling(),
        );

        // Stage a pre-commit decision, exactly as `set_decoration_mode`'s
        // own staging branch does when a `request_mode` fires before the
        // initial commit — the scenario the review traced: a consumer's
        // `initial_commit` handler later answers explicitly (the immediate
        // branch, reached because the surface is initialized by then),
        // while this earlier staged value is still sitting in the table.
        rt.inner
            .decorations
            .borrow()
            .get(&id)
            .expect("just recorded")
            .staged
            .set(Some(DecorationMode::ServerSide));
        assert_eq!(
            rt.inner.decorations.borrow().get(&id).unwrap().staged.get(),
            Some(DecorationMode::ServerSide),
            "the stage must be visible before `mark_decoration_answered` \
             runs, or this test would not be exercising the hazard at all"
        );

        rt.mark_decoration_answered(id);

        assert_eq!(
            rt.take_staged_decoration_mode(id),
            None,
            "an answered request must leave nothing staged behind — a \
             non-empty `staged` here is exactly the bug: `on_surface_commit`'s \
             later flush would resend it and override the answer that was \
             just sent on the immediate branch"
        );
    }

    /// Record a toplevel with a heap-allocated `wlr_xdg_surface` whose
    /// `initialized` flag is `init`, plus a decoration for it, and return
    /// the id.
    ///
    /// `alloc_zeroed` rather than `Box::new(mem::zeroed())`, for the reason
    /// the staged-decision test above already documents: both structs embed
    /// `wl_listener`s whose bare function pointers are UB to *materialise*
    /// as a zero value, so the bytes are only ever touched through a raw
    /// pointer. `initialized` and `base` are the only fields these tests, or
    /// the code paths they exercise, ever read.
    ///
    /// Both allocations are deliberately leaked. These tests never enter
    /// wlroots, so nothing frees them, and an allocation reclaimed at end of
    /// scope would leave the table holding a dangling `base` for any later
    /// assertion.
    fn record_toplevel_with_surface(rt: &Runtime, init: bool) -> ToplevelId {
        use std::alloc::{Layout, alloc_zeroed};

        let id = ToplevelId(next_id());
        // SAFETY: both layouts are non-zero-sized, so `alloc_zeroed` returns
        // either null (checked) or a suitably aligned, zeroed allocation of
        // exactly that size.
        let surface = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_surface>()) }
            .cast::<sys::wlr_xdg_surface>();
        assert!(!surface.is_null(), "allocation failed");
        let toplevel = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_toplevel>()) }
            .cast::<sys::wlr_xdg_toplevel>();
        assert!(!toplevel.is_null(), "allocation failed");
        // SAFETY: both allocations are freshly zeroed and exclusively owned;
        // `initialized` (a `bool`) and `base` (a `*mut wlr_xdg_surface`) are
        // both in bounds.
        unsafe {
            (*surface).initialized = init;
            (*toplevel).base = surface;
        }
        rt.record_toplevel(
            id,
            NonNull::new(toplevel).expect("allocation succeeded"),
            NonNull::<sys::wlr_scene_tree>::dangling(),
        );
        rt.record_decoration(
            id,
            NonNull::<sys::wlr_xdg_toplevel_decoration_v1>::dangling(),
        );
        id
    }

    /// Each setter would abort the test binary here if it reached wlroots:
    /// `wlr_xdg_surface_schedule_configure` asserts `initialized`, and before
    /// that reads a client this blank surface does not have.
    #[test]
    fn toplevel_setters_without_a_version_gate_refuse_an_uninitialized_surface() {
        let rt = Runtime::new().expect("runtime");
        let id = record_toplevel_with_surface(&rt, false);

        assert_eq!(rt.set_toplevel_size(id, 100, 100), None);
        assert_eq!(rt.set_toplevel_activated(id, true), None);
        assert_eq!(rt.set_toplevel_maximized(id, true), None);
        assert_eq!(rt.set_toplevel_fullscreen(id, true), None);
        assert_eq!(rt.set_toplevel_resizing(id, true), None);
        assert_eq!(
            rt.configure_toplevel(id),
            Some(()),
            "the bare configure stays an accepted no-op"
        );
    }

    /// wlroots asserts `!override_redirect` before it touches anything else,
    /// so without the guard this aborts the test binary.
    #[cfg(wlr_has_xwayland)]
    #[test]
    fn restacking_an_override_redirect_window_is_a_no_op() {
        use std::alloc::{Layout, alloc_zeroed};

        let rt = Runtime::new().expect("runtime");
        let id = XwaylandSurfaceId(next_id());
        // SAFETY: the layout is non-zero-sized, so `alloc_zeroed` returns
        // null (checked below) or a suitably aligned, zeroed allocation,
        // which is leaked. `override_redirect` is a `bool` in bounds.
        let window = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xwayland_surface>()) }
            .cast::<sys::wlr_xwayland_surface>();
        let window = NonNull::new(window).expect("allocation succeeded");
        unsafe { (*window.as_ptr()).override_redirect = true };
        rt.record_xwayland_surface(id, window);

        rt.restack_xwayland_surface(id, None, true);
        rt.restack_xwayland_surface(id, None, false);
    }

    /// The same assert through the toplevel form. The tree is never reached.
    #[test]
    fn a_rect_in_a_toplevel_with_a_negative_size_is_refused() {
        let rt = Runtime::new().expect("runtime");
        let id = record_toplevel_with_surface(&rt, true);
        assert_eq!(rt.add_rect_in_toplevel(id, -1, 4, [0.0; 4]), None);
        assert_eq!(rt.add_rect_in_toplevel(id, 4, -1, [0.0; 4]), None);
    }

    /// A blank window whose `stack_link` is either in a list of its own, as
    /// wlroots leaves one it is not stacking, or in one with a second link.
    /// Leaked, like every fabricated object here.
    #[cfg(wlr_has_xwayland)]
    fn record_xwayland_window(rt: &Runtime, stacked: bool) -> XwaylandSurfaceId {
        use std::alloc::{Layout, alloc_zeroed};

        // SAFETY: both layouts are non-zero-sized, so `alloc_zeroed` returns
        // null (checked) or a suitably aligned, zeroed allocation, which stays
        // exclusively owned; the links written are in bounds.
        unsafe {
            let window = alloc_zeroed(Layout::new::<sys::wlr_xwayland_surface>())
                .cast::<sys::wlr_xwayland_surface>();
            let head = alloc_zeroed(Layout::new::<sys::wl_list>()).cast::<sys::wl_list>();
            assert!(!window.is_null() && !head.is_null(), "allocation failed");
            let link = &raw mut (*window).stack_link;
            let neighbour = if stacked { head } else { link };
            (*link).next = neighbour;
            (*link).prev = neighbour;
            (*head).next = link;
            (*head).prev = link;
            let id = XwaylandSurfaceId(next_id());
            rt.record_xwayland_surface(id, NonNull::new(window).expect("checked"));
            id
        }
    }

    /// wlroots does not check that either window is in its stack. These blank
    /// ones have no X connection, so a call that got through would crash.
    #[cfg(wlr_has_xwayland)]
    #[test]
    fn restacking_involving_a_window_outside_the_stack_is_a_no_op() {
        let rt = Runtime::new().expect("runtime");
        let stacked = record_xwayland_window(&rt, true);
        let unmapped = record_xwayland_window(&rt, false);
        let menu = record_xwayland_window(&rt, false);
        let raw = rt.xwayland_surface_ptr(menu).expect("just recorded");
        // SAFETY: the leaked allocation above.
        unsafe { (*raw.as_ptr()).override_redirect = true };

        for above in [true, false] {
            rt.restack_xwayland_surface(unmapped, None, above);
            rt.restack_xwayland_surface(unmapped, Some(stacked), above);
            rt.restack_xwayland_surface(stacked, Some(unmapped), above);
            rt.restack_xwayland_surface(stacked, Some(menu), above);
        }
        let predicate = |id| {
            let raw = rt.xwayland_surface_ptr(id).expect("just recorded");
            // SAFETY: as above.
            unsafe { Runtime::xwayland_surface_is_stacked(raw) }
        };
        assert!(predicate(stacked), "or the guard would refuse everything");
    }

    /// H2, at the table level: a decision staged before the initial commit
    /// marks the decoration answered, and stays answered after the flush
    /// takes it.
    ///
    /// `on_surface_commit` picks between "flush the staged decision" and
    /// "nobody has answered, so ask the handler" — and in 0.20.8 the second
    /// arm's guard was "nothing is staged", which the flush itself has just
    /// made true. `decoration_answered` is the guard that survives the
    /// flush; this pins that it does.
    #[test]
    fn a_staged_decision_marks_the_decoration_answered_and_stays_answered_after_the_flush() {
        let rt = Runtime::new().expect("runtime");
        let id = record_toplevel_with_surface(&rt, false);

        assert!(
            !rt.decoration_answered(id),
            "a freshly recorded decoration has been answered by nobody"
        );

        rt.set_decoration_mode(id, DecorationMode::ClientSide);
        assert!(
            rt.decoration_answered(id),
            "staging is answering — the decision exists, it is merely not on the wire yet"
        );

        assert_eq!(
            rt.take_staged_decoration_mode(id),
            Some(DecorationMode::ClientSide),
            "the flush must retrieve exactly what was staged"
        );
        assert!(
            rt.decoration_answered(id),
            "and taking the staged value must NOT un-answer the decoration: this is \
             the 0.20.8 bug — `on_surface_commit` would fall through to the \
             synthetic-request arm and override a real decision with the server-side default"
        );
    }

    /// H2's other half: an *immediate* answer (surface already initialized,
    /// so nothing is ever staged) also marks the decoration answered.
    ///
    /// This is the sequence that actually bit — a handler answering from
    /// `initial_commit`, where `initialized` is already true. `staged` is
    /// empty the whole way through, so a staged-only guard cannot tell this
    /// apart from a decoration nobody touched.
    ///
    /// Driven through `mark_decoration_answered` plus the latch rather than
    /// through `set_decoration_mode`, because the immediate branch makes a
    /// real FFI call that segfaults on a fabricated surface — see
    /// `mark_decoration_answered`'s own doc for why that is established
    /// empirically rather than assumed.
    #[test]
    fn an_immediate_answer_leaves_nothing_staged_but_still_reads_as_answered() {
        let rt = Runtime::new().expect("runtime");
        let id = record_toplevel_with_surface(&rt, true);

        {
            let decorations = rt.inner.decorations.borrow();
            let entry = decorations.get(&id).expect("just recorded");
            entry.answered.set(true);
            entry.mode_set_this_dispatch.set(true);
        }
        rt.mark_decoration_answered(id);

        assert_eq!(
            rt.take_staged_decoration_mode(id),
            None,
            "an immediate answer stages nothing"
        );
        assert!(
            rt.decoration_answered(id),
            "yet the decoration is answered — the distinction a staged-only guard \
             cannot make, and the reason `answered` exists"
        );
    }

    /// H3, at the table level: a decoration created after its toplevel's
    /// initial commit starts out unanswered on an already-initialized
    /// surface, which is exactly the condition
    /// `on_new_toplevel_decoration`'s late-creation branch tests before
    /// giving the handler its say.
    ///
    /// Without that branch such a decoration is never answered by anything
    /// — `on_surface_commit`'s once-only path has already run — and a client
    /// that never calls `set_mode` waits forever for a configure.
    #[test]
    fn a_decoration_created_after_the_initial_commit_starts_unanswered() {
        let rt = Runtime::new().expect("runtime");
        let id = record_toplevel_with_surface(&rt, true);

        let entry = rt.toplevel_entry(id).expect("recorded");
        // SAFETY: `record_toplevel_with_surface` leaked a live, non-null
        // `base` for this id and nothing has freed it.
        let initialized = unsafe {
            let base = (*entry.raw.as_ptr()).base;
            !base.is_null() && (*base).initialized
        };
        assert!(
            initialized,
            "the premise of the late-creation branch: the commit has already happened"
        );
        assert!(
            !rt.decoration_answered(id),
            "and nothing has answered this decoration — so the branch must fire, \
             or this client never gets a decoration configure at all"
        );

        // Once answered, the branch must not fire again on any later
        // trigger. The latch is set directly rather than through
        // `set_decoration_mode`: this surface is `initialized`, so that call
        // would take the immediate branch and make the real
        // `wlr_xdg_toplevel_decoration_v1_set_mode` FFI call, which
        // segfaults on a fabricated surface — see `mark_decoration_answered`'s
        // own doc. `set_decoration_mode`'s latching on both branches is
        // covered by the staged test above.
        rt.inner
            .decorations
            .borrow()
            .get(&id)
            .expect("recorded")
            .answered
            .set(true);
        assert!(
            rt.decoration_answered(id),
            "the latch holds, so a second announcement cannot re-ask and override"
        );
    }

    /// `answered` is per-decoration, not global: answering one toplevel's
    /// decoration must not suppress the synthetic request for another's.
    #[test]
    fn answered_is_scoped_to_one_decoration() {
        let rt = Runtime::new().expect("runtime");
        let a = record_toplevel_with_surface(&rt, false);
        let b = record_toplevel_with_surface(&rt, false);

        rt.set_decoration_mode(a, DecorationMode::ClientSide);

        assert!(rt.decoration_answered(a), "the one that was answered");
        assert!(
            !rt.decoration_answered(b),
            "must not answer for its neighbour, or a second window silently \
             loses its negotiation"
        );
    }

    /// A decoration with no entry at all reads as unanswered.
    ///
    /// Both callers check for the decoration's existence separately, so this
    /// is the safe default: it can only lead to *not* suppressing a request
    /// that was never going to be emitted.
    #[test]
    fn decoration_answered_is_false_for_an_unknown_id() {
        let rt = Runtime::new().expect("runtime");
        assert!(!rt.decoration_answered(ToplevelId(next_id())));
    }

    // M-2 — banded scene trees.
    //
    // Every test below needs a real `wlr_scene` (band creation and
    // `wlr_scene_node_reparent`/`raise_to_top` walk and mutate real
    // intrusive `wl_list`s, which a dangling pointer cannot stand in for),
    // so each one brings up a headless backend and calls `init_graphics`
    // for real, exactly like `tests/scene.rs` does. What each test does
    // *not* need is a real client: a toplevel's or a layer surface's own
    // scene tree is created directly with `wlr_scene_tree_create`, parented
    // where `on_new_toplevel`/`on_new_layer_surface` would parent it, and
    // recorded with `record_toplevel`/`record_layer_surface` exactly as
    // those callbacks do — which is enough to exercise the real mutators
    // (`raise_toplevel`, `reparent_layer_surface_if_changed`) against a real
    // scene without needing a client library in this crate's own test
    // suite (see `tests/layers.rs`'s own doc for why that is out of reach
    // here).

    /// Ensures `WLR_BACKENDS`/`WLR_HEADLESS_OUTPUTS` are set exactly once for
    /// this whole `--lib` unit-test binary.
    ///
    /// Delegates to `interest::tests::headless_env`, the one shared
    /// `Once`-guarded writer for this binary — see that function's own doc
    /// for why a second, independent `Once` here would race it rather than
    /// merely duplicate it. Mirrors the integration tests' own per-binary
    /// `headless_env` helper (`tests/scene.rs`, `tests/layers.rs`, ...),
    /// which each need their own copy because each integration-test file is
    /// a separate binary; this `--lib` binary has exactly one.
    fn headless_env() {
        crate::interest::tests::headless_env();
    }

    /// A runtime with a real scene, brought up exactly the way a consumer's
    /// `main` does: `Display::new`, `Backend::autocreate`, `init_graphics`.
    ///
    /// The `Display` and `Backend` are deliberately leaked (`Box::leak`)
    /// rather than returned to the caller: [`Runtime`]'s own doc requires
    /// both to outlive it, and this crate's own `Graphics` already leaks
    /// the scene, renderer and allocator for the identical "one per
    /// process, the OS reclaims it at exit" reason (see `Graphics`'s own
    /// doc) — a short-lived unit test process is exactly that "process"
    /// with nothing else asking for the memory back before it exits.
    /// Returning owned `Display`/`Backend` values instead would require
    /// giving each caller a way to keep them alive for exactly as long as
    /// `rt`, which is more machinery than any test below needs.
    fn headless_runtime() -> Runtime {
        headless_env();
        let display: &'static crate::Display =
            Box::leak(Box::new(crate::Display::new().expect("display")));
        let backend: &'static Backend<'static> = Box::leak(Box::new(
            Backend::autocreate(&display.event_loop()).expect("backend"),
        ));
        let rt = Runtime::new().expect("runtime");
        rt.init_graphics(display, backend).expect("init_graphics");
        rt
    }

    /// Every node directly under `tree`, in scene-child order (oldest/
    /// bottom-most first) — the same order `wlr_scene_node_at`'s hit
    /// testing and the compositor's own paint walk see. Identifies each
    /// child by the address of its own `node.link` — a `wl_list` entry's
    /// address is stable and unique for the life of the node, so comparing
    /// these addresses is exactly as precise as comparing the nodes
    /// themselves, without needing a `container_of`-style cast back to
    /// whatever concrete type each child actually is (a mix of
    /// `wlr_scene_tree`, `wlr_scene_rect`, `wlr_scene_buffer`, ... in the
    /// general case).
    fn scene_children(tree: NonNull<sys::wlr_scene_tree>) -> Vec<*const sys::wl_list> {
        // SAFETY: `tree` is a live scene tree for the whole of this call
        // (every caller below holds the runtime, and so the scene, alive
        // throughout); `children` is `wl_list`, valid as long as the tree
        // is, and this only reads `next` pointers, never mutates.
        unsafe {
            let head = &raw const (*tree.as_ptr()).children;
            let mut out = Vec::new();
            let mut cur = (*head).next;
            while cur != head.cast_mut() {
                out.push(cur as *const sys::wl_list);
                cur = (*cur).next;
            }
            out
        }
    }

    /// The frozen fix for M-2: the six bands exist, are direct children of
    /// the scene root, and are created in exactly this bottom-to-top order,
    /// which is what makes every later toplevel/layer-surface placement
    /// stack correctly with no further bookkeeping — see
    /// `Graphics::background_band`'s own doc for the mechanism.
    #[test]
    fn scene_bands_are_created_bottom_to_top_in_a_fixed_order() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();

        let scene = rt.scene_ptr().expect("scene");
        // SAFETY: `scene` is live for the whole of this call (owned by `rt`,
        // which outlives it).
        let root = NonNull::from(unsafe { &(*scene.as_ptr()).tree });
        let actual = scene_children(root);

        let g = rt.inner.graphics.borrow();
        let g = g.as_ref().expect("graphics");
        let band_link = |t: NonNull<sys::wlr_scene_tree>| -> *const sys::wl_list {
            // SAFETY: every band tree is live for the whole of this call.
            unsafe { &raw const (*t.as_ptr()).node.link }
        };
        let expected = vec![
            band_link(g.background_band),
            band_link(g.bottom_band),
            band_link(g.toplevel_band),
            band_link(g.top_band),
            band_link(g.overlay_band),
            band_link(g.lock_band),
        ];

        assert_eq!(
            actual, expected,
            "the six bands must be the scene root's first six children, \
             in Background < Bottom < toplevels < Top < Overlay < Lock order"
        );

        let overlay_pos = actual
            .iter()
            .position(|&p| p == band_link(g.overlay_band))
            .expect("overlay band is a root child");
        let lock_pos = actual
            .iter()
            .position(|&p| p == band_link(g.lock_band))
            .expect("lock band is a root child");
        assert!(
            overlay_pos < lock_pos,
            "the lock band must sit above the overlay band: session-lock \
             surfaces must cover even Overlay layer-shell content while the \
             session is locked"
        );
    }

    /// A layer surface whose `layer` changes on a later commit is
    /// reparented into the new band — the fix for the "Top panel pushed
    /// below the next toplevel" failure M-2 describes for the old
    /// once-at-creation placement. A commit that reports the *same* layer
    /// it already has must not touch the scene at all.
    #[test]
    fn reparent_layer_surface_if_changed_moves_the_tree_only_when_the_layer_changed() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();

        let background = rt.layer_band_ptr(Layer::Background).expect("background");
        let top = rt.layer_band_ptr(Layer::Top).expect("top");

        // Stands in for the tree `wlr_scene_layer_surface_v1_create` would
        // have handed `on_new_layer_surface`, parented under `Background`
        // exactly as that callback would for a surface that asked for it.
        // SAFETY: `background` is a live tree owned by `rt`'s own scene.
        let tree =
            NonNull::new(unsafe { sys::wlr_scene_tree_create(background.as_ptr()) }).unwrap();

        let id = LayerSurfaceId(next_id());
        rt.record_layer_surface(
            id,
            NonNull::<sys::wlr_layer_surface_v1>::dangling(),
            tree,
            NonNull::<sys::wlr_scene_layer_surface_v1>::dangling(),
            Layer::Background,
        );

        // Same layer again: no-op.
        rt.reparent_layer_surface_if_changed(id, Layer::Background);
        assert_eq!(
            unsafe { (*tree.as_ptr()).node.parent },
            background.as_ptr(),
            "an unchanged layer must not be reparented"
        );

        // The client asked for `Top` on a later commit: must move.
        rt.reparent_layer_surface_if_changed(id, Layer::Top);
        assert_eq!(
            unsafe { (*tree.as_ptr()).node.parent },
            top.as_ptr(),
            "a changed layer must reparent the surface's tree into the new band"
        );

        // Asking for `Top` again, now that it is already there: no-op,
        // proven by the parent staying exactly `top` (a bogus second
        // reparent onto the same tree would not be observable by this
        // assertion alone, but this at minimum proves nothing moved it
        // *out* of `top`).
        rt.reparent_layer_surface_if_changed(id, Layer::Top);
        assert_eq!(unsafe { (*tree.as_ptr()).node.parent }, top.as_ptr());
    }

    /// `reparent_layer_surface_if_changed` misses cleanly for an id this
    /// runtime never recorded, the same "unknown id is not a fault" rule
    /// every other by-id operation in this crate follows.
    #[test]
    fn reparent_layer_surface_if_changed_is_none_for_an_unknown_id() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let dead = LayerSurfaceId::dangling_for_test();
        assert_eq!(rt.reparent_layer_surface_if_changed(dead, Layer::Top), None);
    }

    /// `raise_toplevel` reorders a toplevel only among its own siblings
    /// inside the toplevel band — it must never promote the toplevel's node
    /// out of that band, and the band order itself (toplevel band still
    /// below the top band) must be completely unaffected by the raise. This
    /// is the frozen, tested claim behind `raise_toplevel`'s
    /// published-behavior doc note: a `Top`/`Overlay` layer surface stays
    /// above every toplevel unconditionally, raise or no raise.
    #[test]
    fn raise_toplevel_reorders_only_within_the_toplevel_band() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();

        let toplevel_band = rt.toplevel_band_ptr().expect("toplevel band");
        let top_band = rt.layer_band_ptr(Layer::Top).expect("top band");

        // Two toplevels' own trees, standing in for what `on_new_toplevel`
        // would have created for two real windows.
        // SAFETY: `toplevel_band` is a live tree owned by `rt`'s own scene.
        let win_a =
            NonNull::new(unsafe { sys::wlr_scene_tree_create(toplevel_band.as_ptr()) }).unwrap();
        let win_b =
            NonNull::new(unsafe { sys::wlr_scene_tree_create(toplevel_band.as_ptr()) }).unwrap();

        let id_a = ToplevelId(next_id());
        rt.record_toplevel(id_a, NonNull::<sys::wlr_xdg_toplevel>::dangling(), win_a);
        let id_b = ToplevelId(next_id());
        rt.record_toplevel(id_b, NonNull::<sys::wlr_xdg_toplevel>::dangling(), win_b);

        // `win_a` was created first, so it starts below `win_b` in the
        // toplevel band; raise it above its sibling.
        rt.raise_toplevel(id_a).expect("id_a is known");

        assert_eq!(
            unsafe { (*win_a.as_ptr()).node.parent },
            toplevel_band.as_ptr(),
            "raising a toplevel must not change which band it is parented \
             under"
        );
        assert_eq!(
            scene_children(toplevel_band),
            vec![
                // SAFETY: both are live trees for the whole of this call.
                unsafe { &raw const (*win_b.as_ptr()).node.link },
                unsafe { &raw const (*win_a.as_ptr()).node.link },
            ],
            "within the band, the raised toplevel must now be the topmost \
             sibling"
        );

        // The band order itself — the actual guarantee a `Top` panel relies
        // on — is a root-level property this raise call never touches.
        let scene = rt.scene_ptr().expect("scene");
        // SAFETY: `scene` is live for the whole of this call.
        let root = NonNull::from(unsafe { &(*scene.as_ptr()).tree });
        let root_children = scene_children(root);
        let toplevel_band_link = unsafe { &raw const (*toplevel_band.as_ptr()).node.link };
        let top_band_link = unsafe { &raw const (*top_band.as_ptr()).node.link };
        let toplevel_pos = root_children
            .iter()
            .position(|&p| p == toplevel_band_link)
            .expect("toplevel band is a root child");
        let top_pos = root_children
            .iter()
            .position(|&p| p == top_band_link)
            .expect("top band is a root child");
        assert!(
            toplevel_pos < top_pos,
            "raising a toplevel must never move the toplevel band above the \
             top band: a Top layer surface must stay above every toplevel \
             regardless of any raise_toplevel call"
        );
    }

    /// The frozen fix for M-3 task 1: `add_rect_in_band` parents the rect
    /// into the named band's own tree, not the scene root — the whole
    /// point of the method versus [`Runtime::add_rect`] (see that method's
    /// own doc on the "swallows pointer input, sits above everything"
    /// tradeoff `add_rect_in_band` exists to avoid).
    #[test]
    fn add_rect_in_band_parents_into_the_named_band() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let rect = rt
            .add_rect_in_band(Band::Overlay, 4, 4, [1.0, 0.0, 0.0, 1.0])
            .expect("rect");
        let overlay = rt.inner.graphics.borrow().as_ref().unwrap().overlay_band;
        assert!(
            rt.rect_is_in_band(rect, overlay),
            "a Band::Overlay rect must be a direct child of the overlay band"
        );
        assert_eq!(rt.remove_rect(rect), Some(()));
    }

    /// `add_rect_in_band` must not parent into a *different* band than the
    /// one asked for — the only way the assertion above could pass
    /// vacuously is if every band happened to share a tree, which they do
    /// not (see `scene_bands_are_created_bottom_to_top_in_a_fixed_order`).
    #[test]
    fn add_rect_in_band_does_not_parent_into_a_different_band() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let rect = rt
            .add_rect_in_band(Band::Background, 4, 4, [0.0, 1.0, 0.0, 1.0])
            .expect("rect");
        let overlay = rt.inner.graphics.borrow().as_ref().unwrap().overlay_band;
        assert!(
            !rt.rect_is_in_band(rect, overlay),
            "a Band::Background rect must not be parented into the overlay band"
        );
        assert_eq!(rt.remove_rect(rect), Some(()));
    }

    /// `add_rect_in_band` before `init_graphics` must error, exactly like
    /// `add_rect` does, rather than panicking on the missing scene.
    #[test]
    fn add_rect_in_band_before_init_graphics_errors() {
        let rt = Runtime::new().expect("runtime");
        assert!(
            rt.add_rect_in_band(Band::Overlay, 8, 8, [0.0, 0.0, 0.0, 1.0])
                .is_err()
        );
    }

    /// A rect parented into `Band::Toplevel` survives `clear_toplevels` —
    /// the band tree itself outlives every toplevel ever parented into it,
    /// so a rect that is a *sibling* of toplevel trees (not a descendant of
    /// any one of them) must never be purged just because some toplevel
    /// died. This is the property `RectParent::Band` exists to keep
    /// distinct from `RectParent::Toplevel`.
    #[test]
    fn clear_toplevels_does_not_purge_a_band_rect() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let toplevel_band = rt.toplevel_band_ptr().expect("toplevel band");
        let tree =
            NonNull::new(unsafe { sys::wlr_scene_tree_create(toplevel_band.as_ptr()) }).unwrap();
        let toplevel = ToplevelId(next_id());
        rt.record_toplevel(toplevel, NonNull::<sys::wlr_xdg_toplevel>::dangling(), tree);

        let rect = rt
            .add_rect_in_band(Band::Toplevel, 4, 4, [0.0, 0.0, 1.0, 1.0])
            .expect("rect");

        rt.clear_toplevels();

        assert!(
            rt.inner.rects.borrow().contains_key(&rect),
            "a Band::Toplevel rect must survive clear_toplevels: it is a \
             sibling of toplevel trees, not a child of one"
        );
        assert_eq!(rt.remove_rect(rect), Some(()));
    }

    /// `set_layer_surface_output` on a dead layer-surface id must be `None`
    /// without ever reaching output resolution — proven by handing it an
    /// `OutputId` this runtime never issued either (an unresolvable id on
    /// both sides still misses cleanly, and the layer-surface check must
    /// short-circuit before touching the outputs table at all).
    #[test]
    fn set_layer_surface_output_on_a_dead_layer_id_is_none() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let dead_layer = LayerSurfaceId::dangling_for_test();
        let dead_output = OutputId(next_id());
        assert_eq!(rt.set_layer_surface_output(dead_layer, dead_output), None);
    }

    /// `set_layer_surface_output` assigns the raw `output` field on a live
    /// layer surface — the sanctioned mechanism `layer.rs`'s
    /// `LayerSurface::output_id` doc now points back to (there is no
    /// wlroots setter function; see `set_layer_surface_output`'s own doc).
    #[test]
    fn set_layer_surface_output_assigns_the_raw_output_field() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();

        // A zeroed, stack-local `wlr_layer_surface_v1` stands in for a live
        // one: `set_layer_surface_output` only ever writes `(*raw).output`,
        // and this test only ever reads that one field back, so a zeroed
        // value (rather than a real wlroots object) is enough — the same
        // "never dereferenced beyond one known field" trick
        // `raise_toplevel_reorders_only_within_the_toplevel_band` and
        // friends use for dangling `wlr_xdg_toplevel`/`wlr_scene_tree`
        // pointers.
        //
        // SAFETY: `wlr_layer_surface_v1` is a plain `repr(C)` struct of
        // pointers/integers/bools with no validity invariant tighter than
        // "well-defined bit pattern" for any of them (a null pointer, a `0`
        // integer and `false` are all valid), so its all-zero bit pattern
        // is a valid value of the type. Every field but `output` stays
        // zero/null for this test's whole life and is never read.
        let mut layer_surface: sys::wlr_layer_surface_v1 = unsafe { std::mem::zeroed() };
        let raw = NonNull::from(&mut layer_surface);
        let id = LayerSurfaceId(next_id());
        rt.record_layer_surface(
            id,
            raw,
            NonNull::<sys::wlr_scene_tree>::dangling(),
            NonNull::<sys::wlr_scene_layer_surface_v1>::dangling(),
            Layer::Background,
        );

        let output_raw = NonNull::<sys::wlr_output>::dangling();
        let output_id = OutputId(next_id());
        rt.record_output(output_id, output_raw);

        assert_eq!(rt.set_layer_surface_output(id, output_id), Some(()));
        assert_eq!(layer_surface.output, output_raw.as_ptr());
    }

    /// M1 regression: `forget_output` — the single choke point
    /// `on_output_destroy` runs before wlroots frees an output — must null
    /// this output's raw pointer out of every layer surface still holding
    /// it, or [`LayerSurface::output_id`](crate::LayerSurface::output_id)
    /// would later dereference the freed output (it reads
    /// `(*output).addons`). A layer surface assigned to a *different* output
    /// must be left untouched.
    #[test]
    fn forget_output_nulls_the_planted_pointer_only_in_matching_layer_surfaces() {
        use std::alloc::{Layout, alloc_zeroed};

        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();

        // Two heap-allocated, zeroed `wlr_output`s at distinct addresses
        // stand in for two live outputs. `forget_output` never dereferences
        // an output pointer — it only compares its identity and writes null —
        // so a zeroed region never read beyond that comparison is enough.
        // `alloc_zeroed` (touched only through a raw pointer, never
        // *materialised* as a `wlr_output` value) rather than
        // `mem::zeroed()`, for the reason `record_toplevel_with_surface`
        // documents: `wlr_output` embeds function pointers that must be
        // non-null, so producing one by value is UB even if it is never read.
        // `NonNull::dangling()` cannot serve either: it is alignment-derived
        // and so identical for both, which would defeat the "different output
        // left untouched" half. Deliberately leaked — a scratch fixture this
        // crate never tears down.
        //
        // SAFETY: the layout is non-zero-sized, so `alloc_zeroed` returns
        // either null (checked) or a suitably aligned zeroed allocation; the
        // bytes are only ever read as an opaque pointer identity, never as a
        // `wlr_output`.
        let out_a = {
            let p =
                unsafe { alloc_zeroed(Layout::new::<sys::wlr_output>()) }.cast::<sys::wlr_output>();
            NonNull::new(p).expect("allocation failed")
        };
        let out_b = {
            let p =
                unsafe { alloc_zeroed(Layout::new::<sys::wlr_output>()) }.cast::<sys::wlr_output>();
            NonNull::new(p).expect("allocation failed")
        };
        let id_a = OutputId(next_id());
        let id_b = OutputId(next_id());
        rt.record_output(id_a, out_a);
        rt.record_output(id_b, out_b);

        // Two zeroed layer surfaces whose only ever-touched field is
        // `output` — as the assign-the-raw-field test above.
        // SAFETY: as that test.
        let mut ls_on_a: sys::wlr_layer_surface_v1 = unsafe { std::mem::zeroed() };
        let mut ls_on_b: sys::wlr_layer_surface_v1 = unsafe { std::mem::zeroed() };
        let ls_a = LayerSurfaceId(next_id());
        let ls_b = LayerSurfaceId(next_id());
        rt.record_layer_surface(
            ls_a,
            NonNull::from(&mut ls_on_a),
            NonNull::<sys::wlr_scene_tree>::dangling(),
            NonNull::<sys::wlr_scene_layer_surface_v1>::dangling(),
            Layer::Background,
        );
        rt.record_layer_surface(
            ls_b,
            NonNull::from(&mut ls_on_b),
            NonNull::<sys::wlr_scene_tree>::dangling(),
            NonNull::<sys::wlr_scene_layer_surface_v1>::dangling(),
            Layer::Top,
        );

        // Plant each output's pointer through the real assignment path, so
        // the identity `forget_output` compares against is exactly the one
        // production code stores.
        assert_eq!(rt.set_layer_surface_output(ls_a, id_a), Some(()));
        assert_eq!(rt.set_layer_surface_output(ls_b, id_b), Some(()));
        assert_eq!(ls_on_a.output, out_a.as_ptr());
        assert_eq!(ls_on_b.output, out_b.as_ptr());

        // Destroy output A. Its pointer must be nulled out of the surface
        // that named it; the surface on B must be left alone.
        rt.forget_output(id_a);
        assert!(
            ls_on_a.output.is_null(),
            "the dying output's pointer must be nulled out of its layer surface"
        );
        assert_eq!(
            ls_on_b.output,
            out_b.as_ptr(),
            "a layer surface assigned to a different output must be untouched"
        );

        // And the id itself is gone — set_layer_surface_output can no longer
        // resolve it, confirming the same call also forgot the output.
        assert_eq!(rt.set_layer_surface_output(ls_a, id_a), None);
    }

    /// No drag has ever started, so `drag_icon_tree` is still the `None`
    /// [`Runtime::new`] initialised it to — this is as much of
    /// [`Runtime::drag_icon_position`] as a unit test can exercise cheaply.
    /// Driving a real drag end-to-end (a visible icon rendered as a scene
    /// node, then following injected pointer motion) needs a client and a
    /// running seat, which is exactly what the downstream icedtea-wm harness
    /// render/follow test — not this crate's unit tests — covers.
    #[test]
    fn drag_icon_position_is_none_with_no_active_drag() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        assert_eq!(rt.drag_icon_position(), None);
    }

    /// The fix this whole chain of doc corrections exists to justify:
    /// `reposition_drag_icon` actually moves the node, and
    /// `drag_icon_position` reads the move back. Does not need a real drag —
    /// `reposition_drag_icon` only ever touches whatever tree
    /// `drag_icon_tree` names, so a real scene tree planted directly (the
    /// same "stands in for the tree a callback would have handed a
    /// production code path" trick
    /// `reparent_layer_surface_if_changed_moves_the_tree_only_when_the_layer_changed`
    /// uses) is enough to exercise it without a client or a running seat.
    #[test]
    fn reposition_drag_icon_moves_the_tree_and_drag_icon_position_reads_it_back() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();

        // Stands in for the tree `on_start_drag` would have stored, parented
        // under the same Overlay band that function uses.
        // SAFETY: `overlay` is a live tree owned by `rt`'s own scene.
        let overlay = rt.band_ptr(Band::Overlay).expect("overlay band");
        let tree = NonNull::new(unsafe { sys::wlr_scene_tree_create(overlay.as_ptr()) }).unwrap();
        *rt.inner.drag_icon_tree.borrow_mut() = Some(tree);

        assert_eq!(rt.drag_icon_position(), Some((0, 0)));

        rt.reposition_drag_icon(42, 17);
        assert_eq!(rt.drag_icon_position(), Some((42, 17)));

        // A second move overwrites rather than accumulates — layout
        // coordinates, not a delta.
        rt.reposition_drag_icon(3, 900);
        assert_eq!(rt.drag_icon_position(), Some((3, 900)));
    }

    /// With no active drag icon, `reposition_drag_icon` is a documented
    /// no-op — this is what makes it safe for `on_pointer_motion` and
    /// `inject_touch_motion` to call unconditionally on every motion, active
    /// drag or not, rather than checking first.
    #[test]
    fn reposition_drag_icon_is_a_no_op_with_no_active_drag() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        rt.reposition_drag_icon(5, 5);
        assert_eq!(rt.drag_icon_position(), None);
    }

    /// The claim the whole node-id scheme rests on, checked against wlroots
    /// rather than assumed: destroying a tree runs the addon destructor of
    /// **every** node beneath it, not only of the node named.
    ///
    /// If that were ever untrue, a descendant's row would survive its node and
    /// the next `set_node_position` on it would write through a freed pointer.
    ///
    /// The witness is per-thread (see `scene::NODE_DESTROY_COUNT`), so this
    /// delta measures this cascade and not whatever another test running beside
    /// it happened to destroy.
    #[test]
    fn destroying_a_tree_runs_every_descendants_addon_destructor() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let band = rt.band_node(Band::Overlay).expect("overlay band");
        let top = rt.create_tree_in_band(Band::Overlay).expect("top tree");
        let middle = rt.create_tree_under(top).expect("middle tree");
        let leaf = rt
            .create_rect(middle, 4, 4, [1.0, 0.0, 0.0, 1.0])
            .expect("leaf");

        let before = crate::scene::node_destroy_count();
        assert_eq!(rt.destroy_node(top), Some(()));
        assert_eq!(
            crate::scene::node_destroy_count() - before,
            3,
            "the cascade must free the payload of the tree, its child tree \
             and the rect — not only the node destroy_node was handed"
        );

        for stale in [top, middle, leaf] {
            assert_eq!(rt.node_kind(stale), None, "every descendant id is stale");
            assert_eq!(rt.set_node_position(stale, 1, 1), None);
            assert_eq!(rt.destroy_node(stale), None, "and misses, not double-frees");
        }
        assert!(
            rt.node_children(band).expect("band is a tree").is_empty(),
            "the band is empty again"
        );
    }

    /// The bridge in the other direction: a rect from the frozen 0.20.1 API
    /// carries a node id, and destroying it through the node API purges the
    /// `RectId` row too — which is what stops `remove_rect` afterwards from
    /// calling `wlr_scene_node_destroy` on memory wlroots already reclaimed.
    #[test]
    fn destroying_a_legacy_rect_by_node_id_purges_its_rect_row() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let rect = rt
            .add_rect_in_band(Band::Top, 8, 8, [0.0, 0.0, 1.0, 1.0])
            .expect("rect");
        let node = rt.rect_node(rect).expect("a legacy rect has a node id");

        assert_eq!(rt.destroy_node(node), Some(()));

        assert!(
            !rt.inner.rects.borrow().contains_key(&rect),
            "the addon destructor must drop the RectId row as well"
        );
        assert_eq!(rt.remove_rect(rect), None, "and remove_rect now misses");
        assert_eq!(rt.node_kind(node), None);
    }

    /// Nothing under a held lock is mutable through the `NodeId` API, not
    /// just the band itself.
    ///
    /// What a compositor puts there is `Owned`, and lock surfaces are reached
    /// in two public calls, `band_node(Band::Lock)` and `node_children`.
    #[test]
    fn nothing_under_a_held_lock_is_mutable_through_the_node_api() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        rt.add_rect_in_band(Band::Lock, 8, 8, [0.0, 0.0, 0.0, 1.0])
            .expect("fill");
        let band = rt.band_node(Band::Lock).expect("lock band");
        let fill = *rt
            .node_children(band)
            .expect("band children")
            .first()
            .expect("the fill is a child of the lock band");

        // Unlocked, the fill is an ordinary owned rect.
        assert_eq!(rt.set_node_enabled(fill, false), Some(()));
        assert_eq!(rt.set_node_enabled(fill, true), Some(()));

        rt.inner.session_locked.set(true);
        assert_eq!(
            rt.set_node_enabled(fill, false),
            None,
            "hiding it is refused as hiding the band is"
        );
        assert_eq!(
            rt.set_node_position(fill, 99_999, 99_999),
            None,
            "walking it off-screen hides it by another route"
        );
        assert_eq!(
            rt.destroy_node(fill),
            None,
            "and destroying it outright certainly is"
        );
        // The band itself is still covered by the same rule.
        assert_eq!(rt.set_node_enabled(band, false), None);

        // A node outside the lock band is untouched by any of this.
        let elsewhere = rt
            .add_rect_in_band(Band::Top, 4, 4, [1.0, 0.0, 0.0, 1.0])
            .expect("rect");
        let elsewhere = rt.rect_node(elsewhere).expect("node id");
        assert_eq!(rt.set_node_enabled(elsewhere, false), Some(()));
        assert_eq!(rt.set_node_position(elsewhere, 5, 5), Some(()));

        rt.inner.session_locked.set(false);
        // And once unlocked the fill is ordinary again — the refusal is scoped
        // to the lock, not a permanent quarantine.
        assert_eq!(rt.set_node_enabled(fill, false), Some(()));
    }

    /// A lock hides all of the root's children but its own band, those that
    /// come later too, and the unlock leaves each as it was last asked to be.
    #[test]
    fn a_lock_hides_the_desktop_and_an_unlock_shows_what_was_shown() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let raw_enabled = |node| {
            let raw = rt.node_ptr(node).expect("live");
            // SAFETY: a resolvable id names a live node.
            unsafe { (*raw.as_ptr()).enabled }
        };
        let rect = || {
            let rect = rt.add_rect(4, 4, [1.0; 4]).expect("rect");
            rt.rect_node(rect).expect("node")
        };
        let [shown, hidden, turned_off, moved, gone] = std::array::from_fn(|_| rect());
        let lock = rt.band_node(Band::Lock).expect("band");
        let top = rt.band_node(Band::Top).expect("band");
        assert_eq!(rt.set_node_enabled(hidden, false), Some(()));
        let root = rt.scene_root_node().expect("root");
        for node in [lock, root] {
            assert_eq!(rt.set_node_enabled(node, false), Some(()));
        }

        assert!(rt.hide_desktop());
        assert!(raw_enabled(shown), "not locked");
        assert!(!raw_enabled(root), "not locked");

        rt.inner.session_locked.set(true);
        assert!(rt.hide_desktop());
        let late = rect();
        assert!(rt.hide_desktop());
        assert!(raw_enabled(root), "the lock screen is in it");
        assert_eq!(rt.set_node_enabled(root, false), None);
        assert!(raw_enabled(root));
        assert_eq!(rt.set_node_enabled(root, true), Some(()));
        for node in rt.node_children(root).expect("a tree") {
            assert_eq!(raw_enabled(node), node == lock);
            assert_eq!(rt.node_enabled(node), Some(node != hidden));
        }
        assert_eq!(rt.set_node_enabled(shown, true), Some(()));
        assert!(!raw_enabled(shown), "not before the unlock");
        assert_eq!(rt.set_node_enabled(turned_off, false), Some(()));
        assert_eq!(rt.node_enabled(turned_off), Some(false));
        assert_eq!(rt.reparent_node(moved, top), Some(()));
        assert!(raw_enabled(moved), "the band hides it");
        assert_eq!(rt.set_node_enabled(moved, false), Some(()));
        assert_eq!(rt.destroy_node(gone), Some(()));

        rt.unlock_session();
        for (node, enabled) in [
            (shown, true),
            (hidden, false),
            (turned_off, false),
            (moved, false),
            (late, true),
            (top, true),
            (lock, true),
        ] {
            assert_eq!(raw_enabled(node), enabled);
            assert_eq!(rt.node_enabled(node), Some(enabled));
        }
    }

    /// Nothing is painted if the desktop may still be in the scene.
    #[test]
    fn a_locked_scene_that_cannot_be_hidden_is_not_painted() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let root = rt.scene_root_node().expect("root");
        let rect = rt.add_rect(4, 4, [1.0; 4]).expect("rect");
        let rect = rt.rect_node(rect).expect("node");
        rt.inner.session_locked.set(true);
        for lost in [root, rect] {
            assert!(rt.hide_desktop());
            let raw = rt.node_ptr(rect).expect("live");
            // SAFETY: a resolvable id names a live node.
            unsafe { sys::wlr_scene_node_set_enabled(raw.as_ptr(), true) };
            let row = rt.inner.nodes.borrow_mut().remove(&lost).expect("known");
            assert!(!rt.hide_desktop());
            rt.inner.session_locked.set(false);
            assert!(rt.hide_desktop(), "nothing is to be hidden");
            rt.inner.session_locked.set(true);
            rt.inner.nodes.borrow_mut().insert(lost, row);
        }
        assert!(rt.hide_desktop());
    }

    /// Neither way of painting an output goes on in that case.
    #[test]
    fn an_output_is_not_painted_while_the_desktop_cannot_be_hidden() {
        struct App(Runtime, usize, std::time::Instant);
        impl crate::OutputHandler for App {
            fn new_output(&mut self, output: &crate::Output<'_>) {
                output.enable_with_preferred_mode().expect("enable");
                self.0.init_output(output).expect("init_output");
            }

            fn frame(&mut self, output: &crate::Output<'_>) {
                let rt = &self.0;
                let options = crate::SceneOutputStateOptions::new();
                let scene_output = rt.scene_output(output.id()).expect("in the scene");
                let root = rt.scene_root_node().expect("root");
                rt.inner.session_locked.set(true);
                let row = rt.inner.nodes.borrow_mut().remove(&root).expect("known");
                assert!(rt.commit_output(output).is_err());
                assert!(rt.commit_scene_output(scene_output, &options).is_err());
                rt.inner.nodes.borrow_mut().insert(root, row);
                assert_eq!(rt.commit_output(output), Ok(()));
                assert!(rt.commit_scene_output(scene_output, &options).is_ok());
                self.1 += 1;
            }
        }
        impl crate::ToplevelHandler for App {}
        impl crate::SeatHandler for App {}
        impl crate::FdHandler for App {}
        impl crate::LoopHandler for App {
            fn should_stop(&mut self) -> bool {
                assert!(self.2.elapsed().as_secs() < 10, "no frame");
                self.1 > 0
            }
        }

        let _serialised = crate::id::id_test_lock();
        let _guard = crate::test_support::test_display_guard();
        crate::interest::tests::headless_env();
        let display = crate::Display::new().expect("display");
        let backend = crate::Backend::autocreate(&display.event_loop()).expect("backend");
        let rt = Runtime::new().expect("runtime");
        rt.init_graphics(&display, &backend).expect("graphics");
        rt.create_seat(&display, "seat0").expect("seat");
        let mut app = App(rt.clone(), 0, std::time::Instant::now());
        backend
            .run_all(&display, &mut app, &rt, crate::Until::Stop)
            .expect("run_all");
    }

    /// A foreign frame refuses scene restructuring on its own, with no
    /// `NodeBorrowGuard` beside it.
    ///
    /// Seven of the eight sites that enter a `ForeignFrame` pair it with a
    /// `NodeBorrowGuard`, and that pairing was what actually refused destroys
    /// — the frame itself refused only the event loop. `render::sync`'s
    /// timeline waiter is the eighth and has no runtime to raise a guard on,
    /// so a callback there could commit a scene output and, because no
    /// dispatcher is in dispatch, have `output_sample` delivered synchronously
    /// into a handler that destroys a node mid-commit. wlroots asserts on
    /// that, which on Arch is a dead process.
    ///
    /// Tested directly rather than through the timeline: that path needs a DRM
    /// node, so it self-skips on a GPU-less runner and would prove nothing
    /// there. The property is the frame, not the caller.
    #[test]
    fn a_foreign_frame_alone_refuses_scene_restructuring() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let band = rt.band_node(Band::Overlay).expect("band");
        let doomed = rt.create_tree_under(band).expect("tree");

        assert!(
            !rt.scene_is_being_walked(),
            "nothing is walking the scene yet"
        );

        {
            // Exactly what sync.rs's waiter enters, and nothing else.
            let _frame = crate::dispatch::ForeignFrame::enter();
            assert!(rt.scene_is_being_walked());
            assert_eq!(
                rt.destroy_node(doomed),
                None,
                "wlroots may be mid-wl_list_for_each; unlinking is a UAF in its recursion"
            );
            assert_eq!(
                rt.create_tree_under(band).map(|_| ()),
                None,
                "and inserting rewires the tail its cursor is about to read"
            );
            // Restacking relinks, so it is refused for the same reason.
            let sibling = rt.band_node(Band::Top).expect("band");
            assert_eq!(rt.reparent_node(doomed, sibling), None);

            // Position is *not* refused, and should not be:
            // `wlr_scene_node_set_position` writes x/y into the node and
            // touches no list, so it cannot disturb a cursor. The rule is
            // about relinking, not about mutation in general.
            assert_eq!(rt.set_node_position(doomed, 1, 1), Some(()));
        }

        // The frame is a scope, not a latch.
        assert!(!rt.scene_is_being_walked());
        assert_eq!(rt.destroy_node(doomed), Some(()));
    }

    /// The Lock band cannot be hidden while a lock is held.
    ///
    /// Every lock surface lives in it, so the user would be left at a blank
    /// screen. `set_node_enabled` accepts protected nodes by
    /// design (the module doc says so), which is exactly why this one band
    /// needs the explicit refusal.
    #[test]
    fn the_lock_band_cannot_be_hidden_while_the_session_is_locked() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let band = rt.band_node(Band::Lock).expect("lock band");

        // Unlocked, the band is ordinary: an empty band nothing is relying on.
        assert_eq!(rt.set_node_enabled(band, false), Some(()));
        assert_eq!(rt.set_node_enabled(band, true), Some(()));

        rt.inner.session_locked.set(true);
        assert_eq!(
            rt.set_node_enabled(band, false),
            None,
            "hiding the lock band while locked hides the lock screen"
        );
        // Re-enabling is always allowed — it can only ever make the lock more
        // complete, never less.
        assert_eq!(rt.set_node_enabled(band, true), Some(()));

        // Only this band. Every other band stays hideable under a lock.
        for other in [Band::Background, Band::Bottom, Band::Top, Band::Overlay] {
            let node = rt.band_node(other).expect("band");
            assert_eq!(
                rt.set_node_enabled(node, false),
                Some(()),
                "{other:?} is not the lock band"
            );
            assert_eq!(rt.set_node_enabled(node, true), Some(()));
        }
        rt.inner.session_locked.set(false);
    }

    /// Appearance setters reach a foreign node; placement ones still do not.
    ///
    /// The Owned-only rule exists for this crate's placement bookkeeping,
    /// which `set_toplevel_position` and `raise_toplevel` maintain. Applying
    /// it to the appearance setters made fading a client's window — from the
    /// very `NodeId` `node_at` hands back — return `None` with no diagnostic,
    /// and contradicted each of those methods' own documented `None` cases.
    #[test]
    fn appearance_setters_reach_a_foreign_node_but_placement_does_not() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let band = rt.band_node(Band::Overlay).expect("band");
        let owned = rt.create_scene_buffer(band, None).expect("buffer node");

        // Re-observing an owned node through the child walk yields the same
        // id, so to get a genuinely foreign one this forces the origin
        // directly — the same state `node_at` on a client surface produces.
        rt.inner
            .nodes
            .borrow_mut()
            .get_mut(&owned)
            .expect("row")
            .origin = NodeOrigin::Foreign;

        assert_eq!(
            rt.set_scene_buffer_opacity(owned, 0.5),
            Some(()),
            "fading a client's window is the ordinary case"
        );
        assert_eq!(
            rt.set_scene_buffer_filter(owned, FilterMode::Nearest),
            Some(())
        );
        assert_eq!(
            rt.set_scene_buffer_transform(owned, Transform::R90),
            Some(())
        );
        assert_eq!(rt.set_scene_buffer_dest_size(owned, 8, 8), Some(()));

        assert_eq!(
            rt.set_node_position(owned, 1, 1),
            None,
            "placement still goes through the toplevel and layer APIs"
        );
    }

    /// The reverse pairing: the published `remove_rect` path must leave no
    /// node row behind either, or `node_children` would keep reporting a node
    /// wlroots has freed.
    #[test]
    fn remove_rect_purges_the_node_row() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let rect = rt
            .add_rect_in_band(Band::Top, 8, 8, [0.0, 1.0, 0.0, 1.0])
            .expect("rect");
        let node = rt.rect_node(rect).expect("node id");
        assert_eq!(rt.remove_rect(rect), Some(()));
        assert_eq!(rt.node_kind(node), None);
        assert_eq!(rt.node_parent(node), None);
    }

    /// A rect moved out of a toplevel's tree must stop being purged with that
    /// toplevel, and one moved in must start — the parent tracking the frozen
    /// `RectId` table still carries is recomputed by `reparent_node`, and this
    /// is the property that recomputation exists for.
    #[test]
    fn reparenting_a_legacy_rect_moves_it_between_purge_classes() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let toplevel_band = rt.toplevel_band_ptr().expect("toplevel band");
        // SAFETY: `toplevel_band` is a live tree owned by `rt`'s own scene.
        let tree =
            NonNull::new(unsafe { sys::wlr_scene_tree_create(toplevel_band.as_ptr()) }).unwrap();
        let toplevel = ToplevelId(next_id());
        rt.record_toplevel(toplevel, NonNull::<sys::wlr_xdg_toplevel>::dangling(), tree);

        let rect = rt
            .add_rect_in_band(Band::Toplevel, 4, 4, [1.0, 1.0, 1.0, 1.0])
            .expect("rect");
        let node = rt.rect_node(rect).expect("node id");
        assert_eq!(
            rt.inner.rects.borrow()[&rect].parent,
            RectParent::Band(Band::Toplevel)
        );

        // SAFETY: `tree` is the live tree recorded just above.
        let into =
            unsafe { rt.ensure_node_id(&raw mut (*tree.as_ptr()).node, NodeOrigin::Foreign) }
                .expect("the toplevel's tree gets an id on demand");
        assert_eq!(rt.reparent_node(node, into), Some(()));
        assert_eq!(
            rt.inner.rects.borrow()[&rect].parent,
            RectParent::Toplevel(toplevel),
            "a rect moved into a toplevel's tree must now die with it"
        );

        // And back out again.
        let band = rt.band_node(Band::Toplevel).expect("band id");
        assert_eq!(rt.reparent_node(node, band), Some(()));
        assert_eq!(
            rt.inner.rects.borrow()[&rect].parent,
            RectParent::Band(Band::Toplevel),
            "and one moved back out must stop dying with it"
        );
        assert_eq!(rt.remove_rect(rect), Some(()));
    }

    /// Restacking is refused mid-walk, like destroying already was.
    ///
    /// `for_each_buffer`'s doc forbids freeing *or moving* a node during the
    /// walk, but only the destroys enforced it. wlroots iterates with
    /// `wl_list_for_each` rather than the `_safe` variant, so a node unlinked
    /// and reinserted elsewhere leaves the walk following `link.next` into
    /// where it used to be — the iteration stops early and silently, which is
    /// the failure mode that does not announce itself.
    #[test]
    fn restacking_during_a_buffer_walk_is_refused() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let a = rt
            .add_rect_in_band(Band::Overlay, 4, 4, [1.0, 0.0, 0.0, 1.0])
            .expect("rect a");
        let b = rt
            .add_rect_in_band(Band::Overlay, 4, 4, [0.0, 1.0, 0.0, 1.0])
            .expect("rect b");
        let node_a = rt.rect_node(a).expect("node a");
        let node_b = rt.rect_node(b).expect("node b");
        // A rect is not a buffer node, so a walk over rects alone visits
        // nothing and the assertion below would hold vacuously. Give the walk
        // something to actually visit.
        let pixels = vec![0xffu8; 4 * 4 * 4];
        let buffer = rt.add_buffer(4, 4, &pixels).expect("pixel buffer");

        let mut refusals = Vec::new();
        let root = rt.scene_root_node().expect("scene root");
        rt.for_each_buffer(root, |_, _, _| {
            refusals.push(rt.raise_node_to_top(node_a));
            refusals.push(rt.lower_node_to_bottom(node_a));
            refusals.push(rt.place_node_above(node_a, node_b));
            refusals.push(rt.lower_rect_to_bottom(a));
        })
        .expect("the scene root is walkable");

        assert!(
            !refusals.is_empty(),
            "the walk must have visited the buffer node, or this proves nothing"
        );
        assert!(
            refusals.iter().all(|r| r.is_none()),
            "no restack may succeed inside a walk: {refusals:?}"
        );

        // Outside the walk they work again, so the refusal is scoped.
        assert_eq!(rt.raise_node_to_top(node_a), Some(()));
        assert_eq!(rt.lower_rect_to_bottom(a), Some(()));
        assert_eq!(rt.remove_buffer(buffer), Some(()));
    }

    /// A foreign node refuses the mutators, as `scene`'s module doc promises.
    ///
    /// It promised it for protected *and* foreign nodes, but the check tested
    /// only for protected — so this half was documented and not enforced, and
    /// `set_node_position` could move a toplevel's own tree while
    /// `set_toplevel_position` and `raise_toplevel` went on believing they
    /// knew where it was.
    ///
    /// `set_node_enabled` is deliberately still allowed: its own doc grants it
    /// on every origin, and hiding a node breaks no bookkeeping.
    #[test]
    fn a_foreign_node_refuses_the_mutators_but_still_hides() {
        let _guard = crate::test_support::test_display_guard();
        let rt = headless_runtime();
        let band = rt.band_ptr(Band::Toplevel).expect("band");
        // SAFETY: the band tree is this runtime's own and lives for the process.
        let tree = unsafe { sys::wlr_scene_tree_create(band.as_ptr()) };
        let tree = NonNull::new(tree).expect("tree");

        // SAFETY: `tree` was just created and is live.
        let foreign =
            unsafe { rt.ensure_node_id(&raw mut (*tree.as_ptr()).node, NodeOrigin::Foreign) }
                .expect("a foreign node gets an id on demand");

        assert_eq!(
            rt.set_node_position(foreign, 5, 5),
            None,
            "moving a node this crate does not own must be refused"
        );
        assert_eq!(
            rt.set_node_enabled(foreign, false),
            Some(()),
            "but hiding it is allowed on every origin"
        );
    }

    /// A runtime with a real seat — and so a real `wlr_cursor` and
    /// `wlr_xcursor_manager` — for the cursor-shape tests below. The
    /// `Display` is leaked for exactly the reason `headless_runtime`'s own
    /// doc gives.
    fn seated_runtime() -> Runtime {
        headless_env();
        let display: &'static crate::Display =
            Box::leak(Box::new(crate::Display::new().expect("display")));
        let rt = Runtime::new().expect("runtime");
        rt.create_seat(display, "seat0").expect("seat");
        rt
    }

    /// The bug this release exists for: before 0.20.26 `ensure_cursor_image`
    /// pushed `left_ptr` unconditionally from all three pointer callbacks,
    /// so a shape a `cursor-shape-v1` client named survived exactly until
    /// that client's next motion event. It must now leave a named shape
    /// alone — its own doc always claimed it only set an image "whenever the
    /// cursor has none".
    ///
    /// Asserted through `applied_cursor` rather than by reading the image
    /// off the cursor: `wlr_cursor.state` is `WLR_PRIVATE`, so what was last
    /// handed to `wlr_cursor_set_xcursor` is the only observable proxy.
    #[test]
    fn ensure_cursor_image_does_not_stomp_a_named_shape() {
        let _guard = crate::test_support::test_display_guard();
        let rt = seated_runtime();
        rt.set_cursor_shape(CursorShape::Text);
        assert_eq!(rt.cursor_shape(), Some(CursorShape::Text));
        assert_eq!(rt.applied_cursor(), Some(Some(CursorShape::Text)));

        // Three motions' worth of the call every pointer callback makes.
        rt.ensure_cursor_image();
        rt.ensure_cursor_image();
        rt.ensure_cursor_image();

        assert_eq!(
            rt.cursor_shape(),
            Some(CursorShape::Text),
            "a named shape must survive pointer motion"
        );
        assert_eq!(
            rt.applied_cursor(),
            Some(Some(CursorShape::Text)),
            "ensure_cursor_image must not push left_ptr over a named shape"
        );
    }

    /// With nothing named, `ensure_cursor_image` still does what it always
    /// did: give the cursor the default `left_ptr` image.
    #[test]
    fn ensure_cursor_image_still_applies_the_default_when_nothing_is_named() {
        let _guard = crate::test_support::test_display_guard();
        let rt = seated_runtime();
        assert_eq!(rt.cursor_shape(), None);
        rt.ensure_cursor_image();
        assert_eq!(rt.applied_cursor(), Some(None));
    }

    /// A failed theme load must be retried on the next pointer event.
    ///
    /// The trap this pins: with nothing named, `applied_cursor` reaches its
    /// steady state (`Some(None)`) after one call, so an `apply_cursor` that
    /// short-circuited on it *before* attempting the load would never retry
    /// — and a machine with no cursor theme at the moment the compositor
    /// starts would keep a blank cursor for the rest of the session.
    ///
    /// The two `Cell`s are set by hand to exactly the state a first call
    /// whose load failed leaves behind (`cursor_image_loaded == false`,
    /// `applied_cursor == Some(None)`); a second `ensure_cursor_image` must
    /// then still reach the load and latch it.
    ///
    /// Self-gating: the assertion only means anything where a cursor theme
    /// is actually installed, so a control runtime establishes that first
    /// and the test returns early where it is not (a bare CI container).
    #[test]
    fn a_failed_theme_load_is_retried_on_the_next_pointer_event() {
        let _guard = crate::test_support::test_display_guard();
        let control = seated_runtime();
        control.ensure_cursor_image();
        if !control.inner.cursor_image_loaded.get() {
            // No cursor theme on this machine: `wlr_xcursor_manager_load`
            // cannot succeed, so "the retry latched it" is unobservable.
            return;
        }

        let rt = seated_runtime();
        rt.ensure_cursor_image();
        assert_eq!(rt.applied_cursor(), Some(None));

        // Rewind to "the first call's load failed".
        rt.inner.cursor_image_loaded.set(false);
        assert_eq!(
            rt.applied_cursor(),
            Some(None),
            "the short-circuit's condition is satisfied, which is the point"
        );

        rt.ensure_cursor_image();
        assert!(
            rt.inner.cursor_image_loaded.get(),
            "a second pointer event must re-attempt the theme load even \
             though the image it would apply is already applied"
        );
    }

    /// What `backend.rs`'s `on_pointer_focus_change` calls: the named shape
    /// goes away and the default image comes back, so a consumer never has
    /// to hit-test its own geometry to decide when a client's cursor stops
    /// applying.
    #[test]
    fn resetting_the_named_cursor_restores_the_default_image() {
        let _guard = crate::test_support::test_display_guard();
        let rt = seated_runtime();
        rt.set_cursor_shape(CursorShape::Text);
        rt.reset_named_cursor();
        assert_eq!(rt.cursor_shape(), None);
        assert_eq!(rt.applied_cursor(), Some(None));
        // And a later motion keeps it there rather than resurrecting Text.
        rt.ensure_cursor_image();
        assert_eq!(rt.applied_cursor(), Some(None));
    }

    /// Naming the shape that is already in force must not reach wlroots at
    /// all. Observed by planting a different value in `applied_cursor` and
    /// checking the second `set_cursor_shape` leaves it there: an
    /// un-short-circuited call would overwrite it with `Some(Some(Text))`.
    #[test]
    fn naming_the_shape_already_in_force_is_a_no_op() {
        let _guard = crate::test_support::test_display_guard();
        let rt = seated_runtime();
        rt.set_cursor_shape(CursorShape::Text);
        assert_eq!(rt.applied_cursor(), Some(Some(CursorShape::Text)));

        rt.inner.applied_cursor.set(Some(None));
        rt.set_cursor_shape(CursorShape::Text);
        assert_eq!(
            rt.applied_cursor(),
            Some(None),
            "the equality short-circuit must skip the wlroots call entirely"
        );
    }

    /// `CursorShape::Default` is the "un-name it" value: it clears the named
    /// cursor rather than becoming it, so a consumer that never names
    /// anything else sees exactly the pre-0.20.26 behaviour.
    #[test]
    fn naming_the_default_shape_clears_the_named_cursor() {
        let _guard = crate::test_support::test_display_guard();
        let rt = seated_runtime();
        rt.set_cursor_shape(CursorShape::Text);
        rt.set_cursor_shape(CursorShape::Default);
        assert_eq!(rt.cursor_shape(), None);
        assert_eq!(rt.applied_cursor(), Some(None));
    }

    /// `CursorShape::Pointer` is a distinct shape (`cursor-shape-v1`'s
    /// "pointer that indicates a link or another interactive element" — the
    /// hand cursor), not an alias for `CursorShape::Default`, so unlike
    /// `Default` it is a real named shape and must persist.
    #[test]
    fn the_explicit_pointer_shape_is_named_rather_than_clearing() {
        let _guard = crate::test_support::test_display_guard();
        let rt = seated_runtime();
        rt.set_cursor_shape(CursorShape::Pointer);
        assert_eq!(rt.cursor_shape(), Some(CursorShape::Pointer));
        rt.ensure_cursor_image();
        assert_eq!(rt.applied_cursor(), Some(Some(CursorShape::Pointer)));
    }

    /// Record a popup with a heap-allocated `wlr_xdg_popup`/`wlr_xdg_surface`
    /// pair, and return the id.
    ///
    /// `alloc_zeroed` behind a raw pointer and deliberately leaked, for the
    /// reasons `record_toplevel_with_surface` above already documents in full:
    /// the structs embed `wl_listener`s whose function pointers are UB to
    /// materialise as zero, and these tests never enter wlroots' lifecycle so
    /// nothing frees them.
    fn record_scratch_popup(rt: &Runtime, parent: PopupParent, initialized: bool) -> PopupId {
        use std::alloc::{Layout, alloc_zeroed};

        let id = PopupId(next_id());
        // SAFETY: both layouts are non-zero-sized, so `alloc_zeroed` returns
        // either null (checked) or a suitably aligned zeroed allocation.
        let base = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_surface>()) }
            .cast::<sys::wlr_xdg_surface>();
        assert!(!base.is_null(), "allocation failed");
        let popup = unsafe { alloc_zeroed(Layout::new::<sys::wlr_xdg_popup>()) }
            .cast::<sys::wlr_xdg_popup>();
        assert!(!popup.is_null(), "allocation failed");
        // A zeroed `wlr_surface` with a null `role` is a real, if roleless,
        // surface — `wlr_xdg_surface_try_from_wlr_surface` reads `role` and
        // returns `NULL` when it does not match, so this stops
        // `wlr_xdg_popup_get_toplevel_coords`'s parent walk cleanly instead of
        // dereferencing a null `parent`, which `wlr_xdg_popup_unconstrain_from_box`
        // (called by `configure_popup` even on an uninitialized surface) reaches
        // into unconditionally — a real popup always has `parent` set at
        // creation, before `initialized` is ever true, so this only patches the
        // scratch fixture up to that same invariant.
        let parent_surface =
            unsafe { alloc_zeroed(Layout::new::<sys::wlr_surface>()) }.cast::<sys::wlr_surface>();
        assert!(!parent_surface.is_null(), "allocation failed");
        // SAFETY: both allocations are freshly zeroed and exclusively owned.
        unsafe {
            (*base).initialized = initialized;
            (*popup).base = base;
            (*popup).parent = parent_surface;
        }
        rt.record_popup(
            id,
            NonNull::new(popup).expect("allocation succeeded"),
            NonNull::<sys::wlr_scene_tree>::dangling(),
            parent,
        );
        id
    }

    #[test]
    fn an_unknown_popup_id_misses_rather_than_dereferencing() {
        let rt = Runtime::new().expect("runtime");
        let dead = PopupId::dangling_for_test();
        assert!(rt.popup(dead).is_none());
        assert_eq!(rt.popup_parent(dead), None);
        assert!(rt.popup_chain(PopupParent::Popup(dead)).is_empty());
        assert!(rt.popups_of(PopupParent::Popup(dead)).is_empty());
    }

    /// Direct children only, in creation order — which is also the z-order
    /// tiebreak the compositor's own stack relies on.
    #[test]
    fn popups_of_lists_direct_children_in_creation_order() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let a = record_scratch_popup(&rt, window, false);
        let b = record_scratch_popup(&rt, window, false);
        let nested = record_scratch_popup(&rt, PopupParent::Popup(a), false);

        assert_eq!(rt.popups_of(window), vec![a, b]);
        assert_eq!(rt.popups_of(PopupParent::Popup(a)), vec![nested]);
        assert!(rt.popups_of(PopupParent::Popup(b)).is_empty());
    }

    /// The whole subtree, deepest last — the order a caller iterates to paint,
    /// and the *reverse* of the order it must destroy in.
    #[test]
    fn popup_chain_walks_the_whole_subtree_deepest_last() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let menu = record_scratch_popup(&rt, window, false);
        let submenu = record_scratch_popup(&rt, PopupParent::Popup(menu), false);
        let subsub = record_scratch_popup(&rt, PopupParent::Popup(submenu), false);
        let sibling = record_scratch_popup(&rt, window, false);

        let chain = rt.popup_chain(window);
        assert_eq!(chain.len(), 4, "every popup under the window: {chain:?}");
        assert_eq!(
            chain[0], menu,
            "a direct child comes before its own children"
        );
        assert!(
            chain.iter().position(|p| *p == submenu) < chain.iter().position(|p| *p == subsub),
            "a parent must precede its child: {chain:?}"
        );
        assert!(chain.contains(&sibling));

        assert_eq!(
            rt.popup_chain(PopupParent::Popup(menu)),
            vec![submenu, subsub]
        );
        assert!(rt.popup_chain(PopupParent::Popup(subsub)).is_empty());
    }

    /// `root` walks `Popup(_)` links down to the window or layer at the bottom.
    #[test]
    fn a_popup_parent_resolves_to_the_window_or_layer_at_the_root() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let menu = record_scratch_popup(&rt, window, false);
        let submenu = record_scratch_popup(&rt, PopupParent::Popup(menu), false);

        assert_eq!(window.root(&rt), Some(window));
        assert_eq!(PopupParent::Popup(menu).root(&rt), Some(window));
        assert_eq!(PopupParent::Popup(submenu).root(&rt), Some(window));

        let layer = PopupParent::Layer(LayerSurfaceId::dangling_for_test());
        let panel_menu = record_scratch_popup(&rt, layer, false);
        assert_eq!(PopupParent::Popup(panel_menu).root(&rt), Some(layer));
    }

    /// A link already dead resolves to nothing rather than to a wrong window —
    /// the by-id contract every other accessor in this crate carries.
    #[test]
    fn a_root_walk_through_a_dead_link_is_none() {
        let rt = Runtime::new().expect("runtime");
        assert_eq!(
            PopupParent::Popup(PopupId::dangling_for_test()).root(&rt),
            None
        );
    }

    /// A cycle cannot arise from wlroots — a popup's parent is fixed at
    /// creation and a client cannot re-parent one — but `root` must terminate
    /// on a corrupted table anyway, because a hang in a compositor's input path
    /// is indistinguishable from a freeze to the user. The depth cap is what
    /// guarantees it.
    #[test]
    fn a_root_walk_terminates_even_on_a_cyclic_table() {
        let rt = Runtime::new().expect("runtime");
        let a = record_scratch_popup(
            &rt,
            PopupParent::Toplevel(ToplevelId::dangling_for_test()),
            false,
        );
        let b = record_scratch_popup(&rt, PopupParent::Popup(a), false);
        // Forge the cycle a -> b -> a directly in the table.
        rt.inner
            .popups
            .borrow_mut()
            .get_mut(&a)
            .expect("recorded")
            .parent = PopupParent::Popup(b);

        assert_eq!(PopupParent::Popup(a).root(&rt), None, "cap, not hang");
    }

    /// A chain walk over the same cyclic table must terminate too, and must not
    /// return the same id twice — a caller destroying what it returns would
    /// double-destroy.
    #[test]
    fn a_chain_walk_terminates_and_never_repeats_an_id_on_a_cyclic_table() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let a = record_scratch_popup(&rt, window, false);
        let b = record_scratch_popup(&rt, PopupParent::Popup(a), false);
        rt.inner
            .popups
            .borrow_mut()
            .get_mut(&a)
            .expect("recorded")
            .parent = PopupParent::Popup(b);

        let chain = rt.popup_chain(PopupParent::Popup(a));
        let mut seen = chain.clone();
        seen.sort_unstable_by_key(|p| p.0);
        seen.dedup();
        assert_eq!(seen.len(), chain.len(), "no id twice: {chain:?}");
    }

    /// Forgetting one popup leaves its siblings and its parent alone, and does
    /// **not** touch the scene tree: a popup's tree is a child of its parent's,
    /// and wlroots frees a tree's children recursively — the double free
    /// `forget_toplevel`'s own comment spells out.
    #[test]
    fn forgetting_a_popup_removes_only_that_row() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let a = record_scratch_popup(&rt, window, false);
        let b = record_scratch_popup(&rt, window, false);

        rt.forget_popup(a);
        assert!(rt.popup(a).is_none());
        assert_eq!(rt.popups_of(window), vec![b]);
        assert_eq!(rt.popup_parent(b), Some(window));
    }

    /// A popup that asks for its grab twice is linked twice by wlroots, at which
    /// every later walk of the list would go on for ever.
    #[test]
    fn a_popup_linked_twice_on_a_grab_is_put_right() {
        // As `wl_list_insert` does it, at the front.
        unsafe fn insert(head: *mut sys::wl_list, link: *mut sys::wl_list) {
            // SAFETY: only called with the live links below.
            unsafe {
                (*link).prev = head;
                (*link).next = (*head).next;
                (*head).next = link;
                (*(*link).next).prev = link;
            }
        }
        for twice in [None, Some(0), Some(1), Some(2), Some(3)] {
            let unlinked = || sys::wl_list {
                prev: std::ptr::null_mut(),
                next: std::ptr::null_mut(),
            };
            let mut head = unlinked();
            let head = &raw mut head;
            let mut links = [unlinked(), unlinked(), unlinked(), unlinked()];
            let links = links.as_mut_ptr();
            // SAFETY: the links and the head outlive the list.
            unsafe {
                (*head).next = head;
                (*head).prev = head;
                for i in 0..4 {
                    insert(head, links.add(i));
                }
                if let Some(i) = twice {
                    insert(head, links.add(i));
                }
                let mended = Runtime::mend_popup_list(head);
                assert_eq!(mended, twice.is_some());

                let mut expected = vec![3, 2, 1, 0];
                if let Some(i) = twice {
                    expected.retain(|&other| other != i);
                    expected.insert(0, i);
                }
                let (mut forth, mut back) = (Vec::new(), Vec::new());
                let mut link = (*head).next;
                while link != head && forth.len() < 9 {
                    forth.push(link.offset_from(links) as usize);
                    link = (*link).next;
                }
                let mut link = (*head).prev;
                while link != head && back.len() < 9 {
                    back.insert(0, link.offset_from(links) as usize);
                    link = (*link).prev;
                }
                assert_eq!(forth, expected, "with {twice:?} linked twice");
                assert_eq!(back, expected, "with {twice:?} linked twice");
            }
        }
    }

    /// `clear_popups` is the run-granularity purge `run_inner` calls when
    /// `run_all` returns, mirroring `clear_toplevels`: popup ids are only
    /// meaningful for the call that announced them, because the per-popup
    /// destroy listener that would otherwise remove a stale row is torn down
    /// with that call's `Session`.
    #[test]
    fn clear_popups_empties_the_table() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let a = record_scratch_popup(&rt, window, false);
        record_scratch_popup(&rt, PopupParent::Popup(a), false);
        let raw = rt.popup_raw(a).expect("recorded");
        rt.inner.popups_with_grab.borrow_mut().insert(raw);

        rt.clear_popups();
        // By address, which a popup of a later run may have.
        assert!(rt.inner.popups_with_grab.borrow().is_empty());
        assert!(rt.popups_of(window).is_empty());
        assert!(rt.popup(a).is_none());
    }

    /// A popup whose surface is not yet `initialized` cannot be configured:
    /// `Popup::send_configure` skips the call (see its own doc — this
    /// distribution's wlroots asserts on that flag and aborts), so
    /// `configure_popup` must report `false` rather than claiming success.
    ///
    /// `configure_popup` checks `initialized` itself and returns `false`
    /// *before* ever calling `popup.unconstrain(constraint)`. The C function
    /// `wlr_xdg_popup_unconstrain_from_box` has no `initialized` guard of its
    /// own and calls `wlr_xdg_surface_schedule_configure` unconditionally,
    /// which asserts that flag and aborts on this NDEBUG-less build. So for
    /// this test the unconstrain half never runs at all; skipping it here is
    /// what keeps this call safe rather than merely making it report failure.
    /// `Popup::unconstrain` carries the same guard for callers who reach it
    /// directly — pinned by
    /// `unconstraining_an_uninitialized_popup_is_a_no_op_rather_than_an_abort`.
    #[test]
    fn configuring_an_uninitialized_popup_reports_false() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let id = record_scratch_popup(&rt, window, false);
        assert!(!rt.configure_popup(id, &Box2D::new(0, 0, 800, 600)));
    }

    /// `Popup::unconstrain` is safe, public, and reachable from inside
    /// `ToplevelHandler::new_popup` — which is precisely where `initialized` is
    /// still false, because the popup has not committed yet. Without its own
    /// guard this call would run `wlr_xdg_popup_unconstrain_from_box`, which
    /// unconditionally calls `wlr_xdg_surface_schedule_configure`, whose
    /// `assert(surface->initialized)` is live on this NDEBUG-less wlroots: the
    /// whole compositor process dies. Reaching the assertions below at all is
    /// the real assertion — mutation-verified by deleting the guard, which
    /// turns this test into a `SIGSEGV` of the whole test binary (the scratch
    /// fixture's zeroed parent surface faults inside the unconstrain walk a
    /// step before the `initialized` assert a live popup would hit).
    #[test]
    fn unconstraining_an_uninitialized_popup_is_a_no_op_rather_than_an_abort() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let id = record_scratch_popup(&rt, window, false);
        let popup = rt.popup(id).expect("just recorded");

        popup.unconstrain(&Box2D::new(0, 0, 800, 600));

        assert_eq!(
            popup.geometry(),
            Box2D::default(),
            "the skipped call leaves the zeroed scheduled/current state alone"
        );
        assert_eq!(popup.send_configure(), 0, "and still nothing was sent");
    }

    #[test]
    fn configuring_an_unknown_popup_reports_false_rather_than_dereferencing() {
        let rt = Runtime::new().expect("runtime");
        assert!(!rt.configure_popup(PopupId::dangling_for_test(), &Box2D::new(0, 0, 800, 600)));
        assert_eq!(rt.popup_position(PopupId::dangling_for_test()), None);
        assert!(!rt.popup_is_grabbing(PopupId::dangling_for_test()));
    }

    /// `dismiss_popup` returns how many popups it destroyed, and destroys the
    /// whole subtree under `id` as well as `id` itself.
    ///
    /// **Cannot run against this crate's scratch popups.** An earlier draft of
    /// this test assumed `Popup::destroy` on an unwired scratch popup was a
    /// harmless no-op ("nothing is actually freed and no destroy signal
    /// fires"); it is not. Traced by disassembling `libwlroots-0.20.so`:
    /// `wlr_xdg_popup_destroy` walks `base->popups` (a real `wl_list`, which a
    /// zeroed scratch struct does not have — the first crash this hits), then
    /// unconditionally calls `wl_resource_post_event(popup->resource, ...)` to
    /// send `xdg_popup.popup_done`, then `destroy_xdg_popup` goes on to touch
    /// `base->surface` and `wl_resource_set_user_data(popup->resource, NULL)`.
    /// Every one of those needs a genuine, wire-created object: `wl_resource`
    /// is opaque even to this crate's own bindings (no `struct` definition to
    /// fake), and a `wlr_surface` can only be produced by wlroots' own
    /// `wlr_compositor` global answering a real client's `wl_surface` request
    /// — there is no public `wlr_surface_create`. None of that is
    /// constructible from a bare unit test.
    ///
    /// So this is `#[ignore]`d rather than passing or being deleted: the
    /// *count and order* logic it describes is real and still needs coverage,
    /// but only the harness-driven `compositor/tests/popups.rs` (P2), which
    /// runs a genuine client against a genuine xdg-shell, can actually exercise
    /// `Popup::destroy`'s FFI without crashing the test process.
    ///
    /// **Replaced by** `compositor/tests/popups.rs`'s
    /// `a_grabbing_popup_chain_is_dismissed_whole_by_a_click_outside_it`
    /// (contract §2.4), which asserts the same "the popup and its whole subtree,
    /// counted once" property against a live chain.
    #[test]
    #[ignore = "needs a live wl_resource/wlr_surface chain a scratch popup can't fake; see compositor/tests/popups.rs (P2)"]
    fn dismissing_a_popup_counts_itself_and_its_whole_subtree() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let menu = record_scratch_popup(&rt, window, false);
        let submenu = record_scratch_popup(&rt, PopupParent::Popup(menu), false);
        record_scratch_popup(&rt, PopupParent::Popup(submenu), false);
        let sibling = record_scratch_popup(&rt, window, false);

        assert_eq!(
            rt.dismiss_popup(menu),
            3,
            "the menu and its two descendants"
        );
        assert_eq!(
            rt.popups_of(window),
            vec![sibling],
            "a sibling chain is untouched"
        );
    }

    #[test]
    fn dismissing_an_unknown_popup_destroys_nothing() {
        let rt = Runtime::new().expect("runtime");
        assert_eq!(rt.dismiss_popup(PopupId::dangling_for_test()), 0);
        assert_eq!(
            rt.dismiss_popups_of(PopupParent::Popup(PopupId::dangling_for_test())),
            0
        );
    }

    /// See [`dismissing_a_popup_counts_itself_and_its_whole_subtree`]'s doc:
    /// same real-FFI-destroy hazard, since this also bottoms out in
    /// `dismiss_popup`.
    ///
    /// **Replaced by** `compositor/tests/popups.rs`'s
    /// `destroying_a_parent_destroys_its_popup_chain_without_a_double_free`
    /// (contract §2.4), which drives every chain under one parent through a real
    /// destroy.
    #[test]
    #[ignore = "needs a live wl_resource/wlr_surface chain a scratch popup can't fake; see compositor/tests/popups.rs (P2)"]
    fn dismissing_a_parents_popups_covers_every_chain_under_it() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let a = record_scratch_popup(&rt, window, false);
        record_scratch_popup(&rt, PopupParent::Popup(a), false);
        record_scratch_popup(&rt, window, false);

        assert_eq!(rt.dismiss_popups_of(window), 3);
        assert!(rt.popups_of(window).is_empty());
    }

    /// The destruction order is deepest-first, which is what xdg-shell requires
    /// (`xdg_popup.destroy` on a popup with live children is a protocol error).
    /// The order is observable here because `dismiss_popup` forgets each row as
    /// it goes: a shallow-first implementation would find the deeper rows
    /// already unreachable and under-count.
    ///
    /// See [`dismissing_a_popup_counts_itself_and_its_whole_subtree`]'s doc:
    /// same real-FFI-destroy hazard.
    ///
    /// **Replaced by** `compositor/tests/popups.rs`'s nested-chain dismissal
    /// test `destroying_a_parent_destroys_its_popup_chain_without_a_double_free`
    /// (contract §2.4), which is the test that must fail when `dismiss_popup`'s
    /// `.rev()` is dropped — a shallow-first destroy is a live xdg-shell
    /// protocol error there, which is exactly what this order assertion stands
    /// in for and cannot prove here.
    #[test]
    #[ignore = "needs a live wl_resource/wlr_surface chain a scratch popup can't fake; see compositor/tests/popups.rs (P2)"]
    fn dismissal_is_deepest_first() {
        let rt = Runtime::new().expect("runtime");
        let window = PopupParent::Toplevel(ToplevelId::dangling_for_test());
        let a = record_scratch_popup(&rt, window, false);
        let b = record_scratch_popup(&rt, PopupParent::Popup(a), false);
        let c = record_scratch_popup(&rt, PopupParent::Popup(b), false);

        let order = rt.popup_chain(PopupParent::Popup(a));
        assert_eq!(order, vec![b, c], "chain order is shallow-first…");
        assert_eq!(
            rt.dismiss_popup(a),
            3,
            "…and dismissal reverses it, so every row is still present when its \
             own destroy runs"
        );
    }

    /// With no seat created there is no grab to observe, and asking must be a
    /// plain `false` rather than a null dereference — a compositor calls this
    /// from `sync_seat_focus`, which runs before a seat exists during startup.
    #[test]
    fn a_runtime_without_a_seat_has_no_explicit_grab() {
        let rt = Runtime::new().expect("runtime");
        assert!(!rt.seat_has_explicit_grab());
    }
}
