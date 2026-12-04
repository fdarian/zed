#[cfg(feature = "profiler")]
use crate::DebugFrameOverlayMode;
#[cfg(any(feature = "inspector", debug_assertions))]
use crate::Inspector;
#[cfg(feature = "profiler")]
use crate::profiler;
use crate::element::Culled;
use crate::shrink::clear_shrinking;
use crate::{
    Action, Anchor, AnyDrag, AnyElement, AnyImageCache, AnyTooltip, AnyView, App, AppContext, Arena, Asset,
    AsyncWindowContext, AtlasTile, AvailableSpace, Background, BackgroundTile, BorderStyle, GroupEffect, Bounds, BoxShadow,
    Capslock, Caret, Context, CornerRadii, Corners, CursorHideMode, CursorStyle, Escape, Decorations, DevicePixels,
    DispatchActionListener, DispatchNodeId, DispatchTree, DisplayId, DragOperation, Edges, Effect, Entity,
    EntityId, ellipse_corner_sdf, EventEmitter, FileDropEvent, FontId, FontSmoothing, Global, GlobalElementId, GlyphId, GlyphTransform, GpuSpecs,
    Hsla, InputHandler, IsZero, KeyBinding, KeyContext, KeyDownEvent, KeyEvent, KeyListener,
    Keystroke, KeystrokeEvent, LayoutCounters, LayoutId, LayoutInsets, LineLayoutIndex, MeasureRun, MeasuredLeaf, Modifiers, ModifiersChangedEvent,
    MonochromeSprite, MouseButton, MouseEvent, MouseMoveEvent, MouseUpEvent, NativeKey, OverlineStyle, Path, Pixels,
    PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow, Point,
    PendingGlyph, PolychromeSprite, Priority, PromptButton, PromptLevel, Quad, Render, RenderGlyphParams,
    RenderImage, RenderImageParams, RenderSvgParams, Replay, ResizeEdge, ResolvedClipPath, SMOOTH_SVG_SCALE_FACTOR,
    SUBPIXEL_VARIANTS_X, SUBPIXEL_VARIANTS_Y, ScaledPixels, Scene, Shadow, SharedString, Size,
    StrikethroughStyle, Style, SubpixelSprite, SubscriberSet, Subscription, SystemWindowTab,
    SharedLayoutEngine, SystemWindowTabController, TabStopMap, TaffyLayoutEngine, Task, TextRenderingMode, TextStyle,
    DecorationThickness, TextDecorationStyle, TextStyleRefinement, ThermalState, TransformationMatrix, Matrix3d, ElementSpace, Underline, UnderlineStyle, Visibility,
    WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowControls, WindowDecorations,
    WindowInsets, WindowOptions, WindowParams, WindowTextSystem, point, prelude::*, px, rems, size,
    transparent_black,
};

use crate::border_style::resolve_borders;
use crate::text_decoration::{DecorationKind, decoration_geometry};
use anyhow::{Context as _, Result, anyhow};
use collections::{FxHashMap, FxHashSet};
#[cfg(target_os = "macos")]
use core_video::pixel_buffer::CVPixelBuffer;
use derive_more::{Deref, DerefMut};
use futures::FutureExt;
use futures::channel::oneshot;
use gpui_util::post_inc;
use gpui_util::{ResultExt, measure};
use itertools::FoldWhile::{Continue, Done};
use itertools::Itertools;
use parking_lot::RwLock;
use raw_window_handle::{HandleError, HasDisplayHandle, HasWindowHandle};
use refineable::Refineable;
use scheduler::Instant;
use slotmap::SlotMap;
use smallvec::SmallVec;
use std::{
    any::{Any, TypeId},
    borrow::Cow,
    cell::{Cell, OnceCell, RefCell},
    cmp,
    fmt::{Debug, Display},
    hash::{Hash, Hasher},
    marker::PhantomData,
    mem,
    ops::Range,
    rc::Rc,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use uuid::Uuid;

pub(crate) mod a11y;
mod caret;
pub(crate) mod damage;
mod patch;
mod patch_splice;
#[cfg(test)]
mod contained_patch_tests;
#[cfg(test)]
mod hover_patch_tests;
#[cfg(test)]
mod damage_tests;
#[cfg(test)]
mod membership_patch_tests;
#[cfg(test)]
mod patch_tests;
#[cfg(test)]
mod transform_tests;
#[cfg(test)]
mod caret_tests;
mod prompts;
mod retained;
mod scroll_patch;
#[cfg(test)]
mod scroll_patch_tests;
#[cfg(test)]
mod scroll_patch_div_tests;
#[cfg(test)]
mod scroll_patch_pending_glyph_tests;
#[cfg(test)]
mod splice_patch_tests;

pub use a11y::{A11yRelation, A11ySubtreeBuilder};
pub use caret::{CARET_BLINK, CaretLayer, caret_visible, until_phase_change};
#[cfg(any(test, feature = "test-support"))]
pub use damage::{DamageDraw, DamageSteps};
pub use damage::{FrameDamage, Shift};
pub use patch::{PatchCounters, PatchDecline, PatchOutcome, ScrollExtentChange};
pub use retained::{FrameWorkCounters, NonReusable, NonRelocatable, RelocationMiss, RetainedCounters};
pub use scroll_patch::{
    ScrollApplyDecline, ScrollPatchCause, ScrollPatchCounters, ScrollPatchReason, ScrollThumbMiss, ScrollThumbMoved,
    ScrollEntered, ScrollEnteredInHolder, ScrollEnteredOrigin, ScrollEntering, ScrollPatchBuilder, ScrollRemovals, ScrollThumbPlan, ScrollThumbRepaint, ScrollThumbRepainter, ScrollThumbRepaints, ScrollTranslated, ScrollTranslation,
};
pub(crate) use scroll_patch::DivScroll;
pub(crate) use patch::{PatchSource, PatchUnit, PatchWindow, PatchedFrame, RecordingRewrite};
pub(crate) use patch_splice::{FIELDS, Positions, RowPart};
pub(crate) use scroll_patch::{RowSurroundings, ScrollFrame, ScrollPatchDraw, ScrollPatchWindow};
pub(crate) use retained::{
    HandleList, LiftOwner, PaintRecord, PlainPaint, PrepaintRecord, RecordedHitboxes, Relocation, ReplayKey,
    Origin, RetainedWindow, StateOwner, SubtreeText, UncoveredEdge, blocker_bit, first_blocker,
};

#[cfg(any(test, feature = "test-support"))]
pub(crate) use retained::PLACEMENTS;

use self::a11y::A11y;
#[cfg(not(target_family = "wasm"))]
use self::a11y::ROOT_NODE_ID;
use crate::tab_stop::{LiftedMarker, LiftedTabStops, PaintedChild, TabStopOperation};
use crate::util::{
    atomic_incr_if_not_zero, ceil_to_device_pixel, floor_to_device_pixel, round_half_down,
    round_half_up,
    round_half_toward_zero_f64, round_stroke_to_device_pixel, round_thickness_to_device_pixel,
    round_to_device_pixel, round_to_device_pixel_down, snap_border_width_to_device_pixel,
    split_glyph_origin,
};
pub use prompts::*;

/// Default window size used when no explicit size is provided.
pub const DEFAULT_WINDOW_SIZE: Size<Pixels> = size(px(1536.), px(1095.));

/// A 6:5 aspect ratio minimum window size to be used for functional,
/// additional-to-main-Zed windows, like the settings and rules library windows.
pub const DEFAULT_ADDITIONAL_WINDOW_SIZE: Size<Pixels> = Size {
    width: Pixels(900.),
    height: Pixels(750.),
};

/// Represents the two different phases when dispatching events.
#[derive(Default, Copy, Clone, Debug, Eq, PartialEq)]
pub enum DispatchPhase {
    /// After the capture phase comes the bubble phase, in which mouse event listeners are
    /// invoked front to back and keyboard event listeners are invoked from the focused element
    /// to the root of the element tree. This is the phase you'll most commonly want to use when
    /// registering event listeners.
    #[default]
    Bubble,
    /// During the initial capture phase, mouse event listeners are invoked back to front, and keyboard
    /// listeners are invoked from the root of the tree downward toward the focused element. This phase
    /// is used for special purposes such as clearing the "pressed" state for click events. If
    /// you stop event propagation during this phase, you need to know what you're doing. Handlers
    /// outside of the immediate region may rely on detecting non-local events during this phase.
    Capture,
}

impl DispatchPhase {
    /// Returns true if this represents the "bubble" phase.
    #[inline]
    pub fn bubble(self) -> bool {
        self == DispatchPhase::Bubble
    }

    /// Returns true if this represents the "capture" phase.
    #[inline]
    pub fn capture(self) -> bool {
        self == DispatchPhase::Capture
    }
}

/// Which counter of the [`LayoutStamp`] an invalidation moves.
#[derive(Clone, Copy)]
pub(crate) enum Counted {
    /// A layout invalidation: anything may have changed in the layout.
    Layout,
    /// The frame of a running animation (see [`Window::request_animation_frame`]): it stales the
    /// layout like a layout invalidation, but what it changes in the boxes shows in the box counters.
    AnimationFrame,
    /// Declared paint-only.
    Nothing,
}

/// See [`Window::layout_stamp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutStamp {
    layout_invalidations: usize,
    animation_frames: usize,
    boxes: u64,
    nested_boxes: u64,
}

impl LayoutStamp {
    /// Whether no layout invalidation came between the two stamps. The frames of running
    /// animations are not invalidations here: they are counted apart (see [`Counted::AnimationFrame`]),
    /// and two stamps that are equal as a whole also saw none.
    pub fn same_invalidations(&self, other: &Self) -> bool {
        self.layout_invalidations == other.layout_invalidations
    }

    /// Whether no box of the window, a nested engine's included, moved or changed size between
    /// the two stamps.
    pub fn same_boxes(&self, other: &Self) -> bool {
        self.boxes == other.boxes && self.nested_boxes == other.nested_boxes
    }
}

struct WindowInvalidatorInner {
    #[cfg(feature = "profiler")]
    pub window_id: WindowId,
    pub dirty: bool,
    pub draw_phase: DrawPhase,
    pub dirty_views: FxHashSet<EntityId>,
    pub update_count: usize,
    /// How many of those invalidations were not declared paint-only: see [`Window::layout_stamp`].
    pub layout_invalidations: usize,
    /// How many of them were the frames of running animations: see [`Counted::AnimationFrame`].
    pub animation_frames: usize,
    /// The `update_count` the layout the window last built was computed at, if nothing but
    /// paint-only invalidations came since. See [`WindowInvalidator::layout_is_current`].
    pub layout_current_at: Option<usize>,
    /// Like `layout_current_at` for what a scroll query reads (the extent and size of a scroller,
    /// not where the boxes sit): a scroll offset write leaves it current. Never behind the record
    /// of the layout.
    pub scroll_metrics_current_at: Option<usize>,
    #[cfg(feature = "profiler")]
    pub frame_dirty: FrameDirtyAccumulator,
    pub platform_waker: Option<Rc<dyn Fn()>>,
}

/// Per-frame invalidation bookkeeping, drained at draw time and emitted to the
/// frame profiler. Tracks when the current frame first became dirty and how
/// many invalidations were coalesced into it, whenever the profiler is
/// compiled in. Retention of the resulting per-frame records is what
/// `profiler::trace_enabled()` controls, not this measurement.
#[cfg(feature = "profiler")]
#[derive(Default)]
struct FrameDirtyAccumulator {
    dirty_at: Option<Instant>,
    invalidations: u64,
}

#[derive(Clone)]
pub(crate) struct WindowInvalidator {
    inner: Rc<RefCell<WindowInvalidatorInner>>,
}

impl WindowInvalidator {
    pub fn new(#[allow(unused_variables)] window_id: WindowId) -> Self {
        WindowInvalidator {
            inner: Rc::new(RefCell::new(WindowInvalidatorInner {
                #[cfg(feature = "profiler")]
                window_id,
                dirty: true,
                draw_phase: DrawPhase::None,
                dirty_views: FxHashSet::default(),
                update_count: 0,
                layout_invalidations: 0,
                animation_frames: 0,
                layout_current_at: None,
                scroll_metrics_current_at: None,
                #[cfg(feature = "profiler")]
                frame_dirty: FrameDirtyAccumulator::default(),
                platform_waker: None,
            })),
        }
    }

    pub fn invalidate_view(&self, entity: EntityId, cx: &mut App) -> bool {
        self.invalidate_view_as(entity, cx, Counted::Layout)
    }

    /// [`WindowInvalidator::invalidate_view`] counted as `counted` in the [`LayoutStamp`].
    pub(crate) fn invalidate_view_as(&self, entity: EntityId, cx: &mut App, counted: Counted) -> bool {
        let mut inner = self.inner.borrow_mut();
        inner.update_count += 1;
        match counted {
            Counted::Layout => inner.layout_invalidations += 1,
            Counted::AnimationFrame => inner.animation_frames += 1,
            Counted::Nothing => {}
        }
        inner.dirty_views.insert(entity);
        if inner.draw_phase == DrawPhase::None {
            #[cfg(feature = "profiler")]
            let dirty_at = Self::record_frame_dirty(&mut inner);
            let became_dirty = !inner.dirty;
            inner.dirty = true;
            let waker = became_dirty.then(|| inner.platform_waker.clone()).flatten();
            #[cfg(feature = "profiler")]
            let window_id = inner.window_id;
            drop(inner);
            #[cfg(feature = "profiler")]
            if became_dirty {
                profiler::journal::record_frame_pending(window_id, dirty_at);
            }
            cx.push_effect(Effect::Notify { emitter: entity });
            if let Some(waker) = waker {
                waker();
            }
            true
        } else {
            false
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.inner.borrow().dirty
    }

    /// Marks the window dirty for a frame whose layout is the one already built: no view is
    /// queued and the update count does not move, so a layout read between the tick and the
    /// frame finds the layout current.
    pub fn request_tick(&self) {
        let mut inner = self.inner.borrow_mut();
        let became_dirty = !inner.dirty;
        inner.dirty = true;
        let waker = became_dirty.then(|| inner.platform_waker.clone()).flatten();
        drop(inner);
        if let Some(waker) = waker {
            waker();
        }
    }

    /// Queues `entity` to render again in the next frame, as an invalidation does, without counting one.
    pub fn queue_view(&self, entity: EntityId) {
        self.inner.borrow_mut().dirty_views.insert(entity);
    }

    /// Whether a view is queued to render again in the next frame.
    pub fn has_views(&self) -> bool {
        !self.inner.borrow().dirty_views.is_empty()
    }

    pub fn set_dirty(&self, dirty: bool) {
        let mut inner = self.inner.borrow_mut();
        let became_dirty = dirty && !inner.dirty;
        inner.dirty = dirty;
        if dirty {
            inner.update_count += 1;
            inner.layout_invalidations += 1;
        }
        #[cfg(feature = "profiler")]
        let dirty_at = dirty.then(|| Self::record_frame_dirty(&mut inner));
        let waker = became_dirty.then(|| inner.platform_waker.clone()).flatten();
        #[cfg(feature = "profiler")]
        let window_id = inner.window_id;
        drop(inner);
        #[cfg(feature = "profiler")]
        if became_dirty && let Some(dirty_at) = dirty_at {
            profiler::journal::record_frame_pending(window_id, dirty_at);
        }
        if let Some(waker) = waker {
            waker();
        }
    }

    pub fn set_platform_waker(&self, waker: Option<Rc<dyn Fn()>>) {
        let mut inner = self.inner.borrow_mut();
        inner.platform_waker = waker;
        let waker = inner.dirty.then(|| inner.platform_waker.clone()).flatten();
        drop(inner);
        if let Some(waker) = waker {
            waker();
        }
    }

    /// Wakes the platform's frame-request source so a frame request is
    /// delivered even if the platform stops requesting frames for idle
    /// windows. No-op on platforms without a frame waker.
    pub fn wake_platform(&self) {
        let waker = self.inner.borrow().platform_waker.clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    pub fn set_phase(&self, phase: DrawPhase) {
        self.inner.borrow_mut().draw_phase = phase
    }

    pub fn update_count(&self) -> usize {
        self.inner.borrow().update_count
    }

    pub fn layout_invalidation_count(&self) -> usize {
        self.inner.borrow().layout_invalidations
    }

    pub fn animation_frame_count(&self) -> usize {
        self.inner.borrow().animation_frames
    }

    /// Records that the layout being built now is the one the invalidations so far describe.
    /// An invalidation that arrives while it is built (`update_count` moves) is not covered.
    pub fn mark_layout_current(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.layout_current_at = Some(inner.update_count);
        inner.scroll_metrics_current_at = Some(inner.update_count);
    }

    /// Declares the scroll metrics current at this invalidation, without the layout: the
    /// invalidation moved nothing a scroll query reads.
    pub fn mark_scroll_metrics_current(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.scroll_metrics_current_at = Some(inner.update_count);
    }

    /// Whether every invalidation since the last layout was paint-only or a scroll offset write
    /// (see [`App::notify_scroll_only`]), so the size and extent of every scroller are those of
    /// the last layout. The boxes are not: they moved with the scroll offset.
    pub fn scroll_metrics_are_current(&self) -> bool {
        let inner = self.inner.borrow();
        inner.scroll_metrics_current_at == Some(inner.update_count)
    }

    /// Whether every invalidation since the last layout was declared paint-only (see
    /// [`App::notify_paint_only`]), so the boxes published by that layout are still the
    /// boxes of the window. Any other invalidation moves `update_count` past the record.
    pub fn layout_is_current(&self) -> bool {
        let inner = self.inner.borrow();
        inner.layout_current_at == Some(inner.update_count)
    }

    #[cfg(feature = "profiler")]
    fn record_frame_dirty(inner: &mut WindowInvalidatorInner) -> Instant {
        let dirty_at = *inner.frame_dirty.dirty_at.get_or_insert_with(Instant::now);
        inner.frame_dirty.invalidations += 1;
        dirty_at
    }

    #[cfg(feature = "profiler")]
    fn take_frame_dirty(&self) -> FrameDirtyAccumulator {
        mem::take(&mut self.inner.borrow_mut().frame_dirty)
    }

    pub fn take_views(&self) -> FxHashSet<EntityId> {
        mem::take(&mut self.inner.borrow_mut().dirty_views)
    }

    pub fn replace_views(&self, views: FxHashSet<EntityId>) {
        self.inner.borrow_mut().dirty_views = views;
    }

    pub fn not_drawing(&self) -> bool {
        self.inner.borrow().draw_phase == DrawPhase::None
    }

    #[track_caller]
    pub fn debug_assert_paint(&self) {
        debug_assert!(
            matches!(self.inner.borrow().draw_phase, DrawPhase::Paint),
            "this method can only be called during paint"
        );
    }

    #[track_caller]
    pub fn debug_assert_prepaint(&self) {
        debug_assert!(
            matches!(self.inner.borrow().draw_phase, DrawPhase::Prepaint),
            "this method can only be called during request_layout, or prepaint"
        );
    }

    #[track_caller]
    pub fn debug_assert_paint_or_prepaint(&self) {
        debug_assert!(
            matches!(
                self.inner.borrow().draw_phase,
                DrawPhase::Paint | DrawPhase::Prepaint
            ),
            "this method can only be called during request_layout, prepaint, or paint"
        );
    }
}

type AnyObserver = Box<dyn FnMut(&mut Window, &mut App) -> bool + 'static>;

pub(crate) type AnyWindowFocusListener =
    Box<dyn FnMut(&WindowFocusEvent, &mut Window, &mut App) -> bool + 'static>;

pub(crate) struct WindowFocusEvent {
    pub(crate) previous_focus_path: SmallVec<[FocusId; 8]>,
    pub(crate) current_focus_path: SmallVec<[FocusId; 8]>,
}

impl WindowFocusEvent {
    pub fn is_focus_in(&self, focus_id: FocusId) -> bool {
        !self.previous_focus_path.contains(&focus_id) && self.current_focus_path.contains(&focus_id)
    }

    pub fn is_focus_out(&self, focus_id: FocusId) -> bool {
        self.previous_focus_path.contains(&focus_id) && !self.current_focus_path.contains(&focus_id)
    }
}

/// This is provided when subscribing for `Context::on_focus_out` events.
pub struct FocusOutEvent {
    /// A weak focus handle representing what was blurred.
    pub blurred: WeakFocusHandle,
}

slotmap::new_key_type! {
    /// A globally unique identifier for a focusable element.
    pub struct FocusId;
}

thread_local! {
    /// Fallback arena used when no app-specific arena is active.
    /// In production, each window draw sets CURRENT_ELEMENT_ARENA to the app's arena.
    pub(crate) static ELEMENT_ARENA: RefCell<Arena> = RefCell::new(Arena::new(1024 * 1024));

    /// Points to the current App's element arena during draw operations.
    /// This allows multiple test Apps to have isolated arenas, preventing
    /// cross-session corruption when the scheduler interleaves their tasks.
    static CURRENT_ELEMENT_ARENA: Cell<Option<*const RefCell<Arena>>> = const { Cell::new(None) };
}

/// Whether a window draw is currently in progress on this thread.
///
/// This holds exactly while an `ElementArenaScope` is active: nested scopes
/// restore the previous (still set) arena pointer, so `CURRENT_ELEMENT_ARENA`
/// is `Some` from the outermost draw's start to its end.
///
/// The `on_request_frame` callback uses this to defer draw requests that
/// arrive re-entrantly while a draw is already on the stack (e.g. via nested
/// message pumping in the Windows window procedure), instead of running a
/// nested draw or panicking on the already-borrowed App.
fn draw_in_progress() -> bool {
    CURRENT_ELEMENT_ARENA.with(|current| current.get().is_some())
}

/// Allocates an element in the current arena. Uses the app-specific arena if one
/// is active (during draw), otherwise falls back to the thread-local ELEMENT_ARENA.
pub(crate) fn with_element_arena<R>(f: impl FnOnce(&mut Arena) -> R) -> R {
    CURRENT_ELEMENT_ARENA.with(|current| {
        if let Some(arena_ptr) = current.get() {
            // SAFETY: The pointer is valid for the duration of the draw operation
            // that set it, and we're being called during that same draw.
            let arena_cell = unsafe { &*arena_ptr };
            f(&mut arena_cell.borrow_mut())
        } else {
            ELEMENT_ARENA.with_borrow_mut(f)
        }
    })
}

/// Scope guard that sets CURRENT_ELEMENT_ARENA for the duration of a draw
/// operation and tracks the arena's scope depth, so that a nested draw's
/// `ArenaClearNeeded::clear` is deferred rather than freeing memory the outer
/// draw still references (see `Arena::clear`).
///
/// Call [`ElementArenaScope::exit`] with the same arena that was entered to
/// obtain the [`ArenaClearNeeded`] token the draw now owes; requiring `exit`
/// makes it impossible to request a clear before the scope has ended. The
/// scope's teardown — restoring the thread-local and balancing `begin_scope`
/// with `end_scope` — happens in `Drop`, so the arena's scope depth stays
/// balanced on every path, including when a panic unwinds a draw before `exit`
/// is reached. (If teardown lived only in `exit`, such a panic would leave the
/// scope depth permanently elevated and defer every future clear, leaking
/// memory unboundedly.)
pub(crate) struct ElementArenaScope {
    /// The entered arena: compared against the argument in `exit`, and
    /// dereferenced in `Drop` to end its scope (see the SAFETY note there).
    entered: *const RefCell<Arena>,
    previous: Option<*const RefCell<Arena>>,
    exited: bool,
}

impl ElementArenaScope {
    /// Enter a scope where element allocations use the given arena.
    pub(crate) fn enter(arena: &RefCell<Arena>) -> Self {
        arena.borrow_mut().begin_scope();
        let previous = CURRENT_ELEMENT_ARENA.with(|current| {
            let prev = current.get();
            current.set(Some(arena as *const RefCell<Arena>));
            prev
        });
        Self {
            entered: arena as *const RefCell<Arena>,
            previous,
            exited: false,
        }
    }

    /// End the scope: restores the previously-current arena and ends the
    /// arena's clear-deferral scope. Returns the token for the arena clear the
    /// draw now owes; producing it here makes it impossible to request a clear
    /// before the scope has ended (which would be silently deferred forever).
    ///
    /// Panics if passed a different arena than was entered: ending the scope
    /// of the wrong arena would unbalance two arenas' scope depths, allowing
    /// one of them to clear while a draw still references its memory.
    pub(crate) fn exit(mut self, arena: &RefCell<Arena>) -> ArenaClearNeeded {
        assert!(
            std::ptr::eq(self.entered, arena),
            "ElementArenaScope::exit called with a different arena than was entered"
        );
        self.exited = true;
        // Teardown (restoring the thread-local and ending the arena's
        // clear-deferral scope) runs in `Drop`, which fires both here — `self`
        // is dropped as `exit` returns, before the token reaches the caller —
        // and when a panic unwinds the draw before `exit` is reached.
        ArenaClearNeeded::new(arena)
    }
}

impl Drop for ElementArenaScope {
    fn drop(&mut self) {
        // Teardown lives here (rather than in `exit`) so it runs exactly once on
        // every path: `exit` consumes and drops the guard on the normal path,
        // and unwinding drops it on the panic path. Balancing `begin_scope` here
        // keeps the arena's scope depth correct even when a draw panics; if this
        // only happened in `exit`, a panic between `enter` and `exit` would leave
        // the depth elevated and defer every future clear.
        CURRENT_ELEMENT_ARENA.with(|current| {
            current.set(self.previous);
        });
        // SAFETY: `entered` came from a `&RefCell<Arena>` in `enter`, and the
        // arena (owned by the `App` being drawn) outlives this guard on both the
        // normal and unwinding paths, since the guard is a local of the draw.
        unsafe { &*self.entered }.borrow_mut().end_scope();
        if !self.exited && !std::thread::panicking() {
            debug_assert!(false, "ElementArenaScope dropped without calling exit()");
            log::error!(
                "ElementArenaScope dropped without calling exit(); \
                 the arena clear for this draw was never requested"
            );
        }
    }
}

/// Returned when the element arena has been used and so must be cleared before the next draw.
#[must_use]
pub struct ArenaClearNeeded {
    /// Identity of the arena that was drawn into. Only ever compared against
    /// another pointer in `clear`; never dereferenced.
    arena: *const RefCell<Arena>,
}

impl ArenaClearNeeded {
    /// Create a new ArenaClearNeeded token for the App whose arena was drawn
    /// into. Private: the only way to obtain one is [`ElementArenaScope::exit`].
    fn new(arena: &RefCell<Arena>) -> Self {
        Self {
            arena: arena as *const RefCell<Arena>,
        }
    }

    /// Clear the element arena of the App the draw ran against. If an enclosing
    /// draw is still in progress (this draw was nested inside it), the clear is
    /// deferred to the enclosing draw's own `ArenaClearNeeded` so that its live
    /// allocations aren't freed.
    ///
    /// Panics if passed a different App than the draw ran against, since
    /// clearing another App's arena could free memory its draws still
    /// reference.
    pub fn clear(self, cx: &mut App) {
        assert!(
            std::ptr::eq(self.arena, &*cx.element_arena),
            "ArenaClearNeeded::clear called with a different App than the draw ran against"
        );
        RefCell::borrow_mut(&cx.element_arena).clear();
    }
}

pub(crate) type FocusMap = RwLock<SlotMap<FocusId, FocusRef>>;
pub(crate) struct FocusRef {
    pub(crate) ref_count: AtomicUsize,
    pub(crate) tab_index: isize,
    pub(crate) tab_stop: bool,
}

impl FocusId {
    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        window.focus == Some(*self)
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        window
            .focused(cx)
            .is_some_and(|focused| self.contains(focused.id, window))
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &App) -> bool {
        let focused = window.focused(cx);
        focused.is_some_and(|focused| focused.id.contains(*self, window))
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub(crate) fn contains(&self, other: Self, window: &Window) -> bool {
        window
            .rendered_frame
            .dispatch_tree
            .focus_contains(*self, other)
    }
}

/// A handle which can be used to track and manipulate the focused element in a window.
pub struct FocusHandle {
    pub(crate) id: FocusId,
    handles: Arc<FocusMap>,
    /// The index of this element in the tab order.
    pub tab_index: isize,
    /// Whether this element can be focused by tab navigation.
    pub tab_stop: bool,
}

impl std::fmt::Debug for FocusHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("FocusHandle({:?})", self.id))
    }
}

impl FocusHandle {
    pub(crate) fn new(handles: &Arc<FocusMap>) -> Self {
        let id = handles.write().insert(FocusRef {
            ref_count: AtomicUsize::new(1),
            tab_index: 0,
            tab_stop: false,
        });

        Self {
            id,
            tab_index: 0,
            tab_stop: false,
            handles: handles.clone(),
        }
    }

    pub(crate) fn for_id(id: FocusId, handles: &Arc<FocusMap>) -> Option<Self> {
        let lock = handles.read();
        let focus = lock.get(id)?;
        if atomic_incr_if_not_zero(&focus.ref_count) == 0 {
            return None;
        }
        Some(Self {
            id,
            tab_index: focus.tab_index,
            tab_stop: focus.tab_stop,
            handles: handles.clone(),
        })
    }

    /// Sets the tab index of the element associated with this handle.
    pub fn tab_index(mut self, index: isize) -> Self {
        self.tab_index = index;
        if let Some(focus) = self.handles.write().get_mut(self.id) {
            focus.tab_index = index;
        }
        self
    }

    /// Sets whether the element associated with this handle is a tab stop.
    ///
    /// When `false`, the element will not be included in the tab order.
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        if let Some(focus) = self.handles.write().get_mut(self.id) {
            focus.tab_stop = tab_stop;
        }
        self
    }

    /// Converts this focus handle into a weak variant, which does not prevent it from being released.
    pub fn downgrade(&self) -> WeakFocusHandle {
        WeakFocusHandle {
            id: self.id,
            handles: Arc::downgrade(&self.handles),
        }
    }

    /// Moves the focus to the element associated with this handle.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(self, cx)
    }

    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        self.id.is_focused(window)
    }

    /// The id used by the window's tab-stop map.
    pub fn id(&self) -> FocusId {
        self.id
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.id.contains_focused(window, cx)
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &mut App) -> bool {
        self.id.within_focused(window, cx)
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub fn contains(&self, other: &Self, window: &Window) -> bool {
        self.id.contains(other.id, window)
    }

    /// Dispatch an action on the element that rendered this focus handle
    pub fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut App) {
        if let Some(node_id) = window
            .rendered_frame
            .dispatch_tree
            .focusable_node_id(self.id)
        {
            window.dispatch_action_on_node(node_id, action, cx)
        }
    }
}

impl Clone for FocusHandle {
    fn clone(&self) -> Self {
        Self::for_id(self.id, &self.handles).unwrap()
    }
}

impl PartialEq for FocusHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for FocusHandle {}

impl Drop for FocusHandle {
    fn drop(&mut self) {
        self.handles
            .read()
            .get(self.id)
            .unwrap()
            .ref_count
            .fetch_sub(1, SeqCst);
    }
}

/// A weak reference to a focus handle.
#[derive(Clone, Debug)]
pub struct WeakFocusHandle {
    pub(crate) id: FocusId,
    pub(crate) handles: Weak<FocusMap>,
}

impl WeakFocusHandle {
    /// Attempts to upgrade the [WeakFocusHandle] to a [FocusHandle].
    pub fn upgrade(&self) -> Option<FocusHandle> {
        let handles = self.handles.upgrade()?;
        FocusHandle::for_id(self.id, &handles)
    }
}

impl PartialEq for WeakFocusHandle {
    fn eq(&self, other: &WeakFocusHandle) -> bool {
        self.id == other.id
    }
}

impl Eq for WeakFocusHandle {}

impl PartialEq<FocusHandle> for WeakFocusHandle {
    fn eq(&self, other: &FocusHandle) -> bool {
        self.id == other.id
    }
}

impl PartialEq<WeakFocusHandle> for FocusHandle {
    fn eq(&self, other: &WeakFocusHandle) -> bool {
        self.id == other.id
    }
}

/// Focusable allows users of your view to easily
/// focus it (using window.focus_view(cx, view))
pub trait Focusable: 'static {
    /// Returns the focus handle associated with this view.
    fn focus_handle(&self, cx: &App) -> FocusHandle;
}

impl<V: Focusable> Focusable for Entity<V> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }
}

/// ManagedView is a view (like a Modal, Popover, Menu, etc.)
/// where the lifecycle of the view is handled by another view.
pub trait ManagedView: Focusable + EventEmitter<DismissEvent> + Render {}

impl<M: Focusable + EventEmitter<DismissEvent> + Render> ManagedView for M {}

/// Emitted by implementers of [`ManagedView`] to indicate the view should be dismissed, such as when a view is presented as a modal.
pub struct DismissEvent;

type FrameCallback = Box<dyn FnOnce(&mut Window, &mut App)>;

/// A mouse listener, with the space it was registered in.
pub(crate) struct MouseListener {
    /// Takes the window to local matrix of the listener's space, if it has one, to map the position
    /// of the event by.
    handler: Box<
        dyn FnMut(&dyn Any, Option<&TransformationMatrix>, DispatchPhase, &mut Window, &mut App)
            + 'static,
    >,
    /// `None` outside any transform.
    space: Option<Rc<HitSpace>>,
}

impl MouseListener {
    fn call(
        &mut self,
        event: &dyn Any,
        phase: DispatchPhase,
        window: &mut Window,
        cx: &mut App,
    ) {
        match &self.space {
            None => (self.handler)(event, None, phase, window, cx),
            // Nothing in a space that is flat can be pointed at.
            Some(space) => {
                if let Some(to_local) = &space.to_local {
                    (self.handler)(event, Some(to_local), phase, window, cx)
                }
            }
        }
    }
}

/// What [`Window::line_height`] reads of a paint, kept for a handler that resolves it later.
pub(crate) struct LineHeightSource {
    text_style: TextStyle,
    rem_size: Pixels,
    scale_factor: f32,
}

impl LineHeightSource {
    pub(crate) fn line_height(&self, window: &Window) -> Pixels {
        window
            .text_system()
            .line_height(&self.text_style, self.rem_size, self.scale_factor)
            .round()
    }
}

#[derive(Clone)]
pub(crate) struct CursorStyleRequest {
    pub(crate) hitbox_id: Option<HitboxId>,
    pub(crate) style: CursorStyle,
}

/// The hitboxes at `range` of a frame, for [`Frame::hit_test_replacing`] to take as `with`.
pub(crate) struct HitboxReplacement<'a> {
    pub(crate) range: Range<usize>,
    pub(crate) with: &'a [Hitbox],
}

#[derive(Default, Clone)]
pub(crate) struct HitTest {
    pub(crate) ids: SmallVec<[HitboxId; 8]>,
    pub(crate) hover_hitbox_count: usize,
    /// Parallel to `ids`, filled only in DOM hit testing mode.
    chain: SmallVec<[HitChainLink; 8]>,
}

impl PartialEq for HitTest {
    fn eq(&self, other: &Self) -> bool {
        self.ids == other.ids && self.hover_hitbox_count == other.hover_hitbox_count
    }
}

impl Eq for HitTest {}

#[derive(Clone)]
struct HitChainLink {
    identity: Option<GlobalElementId>,
    bounds: Bounds<Pixels>,
    window_bounds: Bounds<Pixels>,
    space: Option<Rc<HitSpace>>,
}

/// One hitbox of [`Window::hit_chain_entries`].
pub struct HitChainEntry<'a> {
    /// The element id the hitbox was inserted under.
    pub id: &'a GlobalElementId,
    /// The bounds of the hitbox in the space of the element, see [`Hitbox::bounds`].
    pub bounds: Bounds<Pixels>,
    /// The bounding box of `bounds` in the window.
    pub window_bounds: Bounds<Pixels>,
    space: Option<&'a Rc<HitSpace>>,
}

impl HitChainEntry<'_> {
    /// Where the window point `position` is in the space of the hitbox, see [`Hitbox::to_local`].
    pub fn to_local(&self, position: Point<Pixels>) -> Option<Point<Pixels>> {
        match self.space {
            None => Some(position),
            Some(space) => space.to_local.as_ref().and_then(|to_local| map_point(to_local, position)),
        }
    }
}

/// A type of window control area that corresponds to the platform window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowControlArea {
    /// An area that allows dragging of the platform window.
    Drag,
    /// An area that allows closing of the platform window.
    Close,
    /// An area that allows maximizing of the platform window.
    Max,
    /// An area that allows minimizing of the platform window.
    Min,
}

/// What a hitbox registered with the window stands for: a platform control area, or a hole in
/// the control areas below it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowRegion {
    Control(WindowControlArea),
    Client,
}

/// An identifier for a [Hitbox] which also includes [HitboxBehavior].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct HitboxId(u64);

#[cfg(feature = "test-support")]
impl HitboxId {
    /// A placeholder HitboxId exclusively for integration testing API's that
    /// need a hitbox but where the value of the hitbox does not matter. The
    /// alternative is to make the Hitbox optional but that complicates the
    /// implementation.
    pub const fn placeholder() -> Self {
        Self(0)
    }
}

impl HitboxId {
    /// Checks if the hitbox with this ID is currently hovered. Returns `false` during keyboard
    /// input modality so that keyboard navigation suppresses hover highlights. Except when handling
    /// `ScrollWheelEvent`, this is typically what you want when determining whether to handle mouse
    /// events or paint hover styles.
    ///
    /// See [`Hitbox::is_hovered`] for details.
    pub fn is_hovered(self, window: &Window) -> bool {
        if window.captured_hitbox.is_some() {
            return window.captured_hitbox == Some(self);
        }
        if window.last_input_was_keyboard() {
            return false;
        }
        self.hit_test(window)
    }

    /// Checks if the hitbox with this ID is currently hovered, regardless of the last
    /// input modality used.
    ///
    /// See [`HitboxId::is_hovered`] for more details.
    pub(crate) fn is_hovered_ignoring_last_input(self, window: &Window) -> bool {
        if window.captured_hitbox.is_some() {
            return window.captured_hitbox == Some(self);
        }
        self.hit_test(window)
    }

    fn hit_test(self, window: &Window) -> bool {
        let hit_test = &window.mouse_hit_test;
        for id in hit_test.ids.iter().take(hit_test.hover_hitbox_count) {
            if self == *id {
                return true;
            }
        }
        false
    }

    /// Checks if the hitbox with this ID contains the mouse and should handle scroll events.
    /// Typically this should only be used when handling `ScrollWheelEvent`, and otherwise
    /// `is_hovered` should be used. See the documentation of `Hitbox::is_hovered` for details about
    /// this distinction.
    pub fn should_handle_scroll(self, window: &Window) -> bool {
        window.mouse_hit_test.ids.contains(&self)
    }

    pub(crate) fn next(mut self) -> HitboxId {
        HitboxId(self.0.wrapping_add(1))
    }
}

/// A rectangular region that potentially blocks hitboxes inserted prior.
/// See [Window::insert_hitbox] for more details.
#[derive(Clone, Debug, Deref)]
pub struct Hitbox {
    /// A unique identifier for the hitbox.
    pub id: HitboxId,
    /// The bounds of the hitbox, in its own space: the one of the element, which is the window
    /// unless the hitbox was inserted inside a transform, see [`Hitbox::to_local`].
    #[deref]
    pub bounds: Bounds<Pixels>,
    /// The content mask when the hitbox was inserted, in window space. A clip pushed inside a
    /// general transform is not in it but in the local clip, see [`Window::with_transform`].
    pub content_mask: ContentMask<Pixels>,
    /// Flags that specify hitbox behavior.
    pub behavior: HitboxBehavior,
    /// The radii of the rounded corners of `bounds`, already clamped to fit them. The pointer
    /// does not hit the hitbox in the rounded-away corners, and unlike a `clip-path` or an
    /// overflow clip this does not reach the hitboxes inside it.
    pub corner_radii: CornerRadii<Pixels>,
    identity: Option<GlobalElementId>,
    parent: Option<HitboxId>,
    clip: Option<Rc<ResolvedClipPath>>,
    exact_clips: Option<Rc<ExactClips>>,
    /// Inserted in a box that escaped to an absolute content mask, which a subtree recorded in a
    /// region of its own does not cut by the content mask around the region.
    unclipped: bool,
    /// `None` outside any transform.
    space: Option<Rc<HitSpace>>,
    /// The clip pushed inside a general transform, in the hitbox's own space.
    local_clip: Option<ContentMask<Pixels>>,
}

/// The `overflow` clips around a hitbox that `content_mask` is only an approximation of, as a
/// list of masks the pointer has to be inside every one of. A hitbox gets them when a nested clip
/// is not exactly the intersection of its two masks, see [`Window::with_exact_hit_mask`].
#[derive(Debug, PartialEq)]
struct ExactClips {
    mask: ContentMask<Pixels>,
    outer: Option<Rc<ExactClips>>,
    /// The mask is the one the clips started from, which the surroundings of a recorded subtree
    /// replace when it is put elsewhere, see [`Hitbox::relocated`].
    from_surroundings: bool,
}

impl ExactClips {
    fn depth(&self) -> usize {
        1 + self.outer.as_ref().map_or(0, |outer| outer.depth())
    }

    fn contains(&self, position: Point<Pixels>) -> bool {
        self.mask.contains(&position)
            && self.outer.as_ref().is_none_or(|outer| outer.contains(position))
    }

    fn relocated(&self, delta: Point<Pixels>, surroundings: &ContentMask<Pixels>) -> ExactClips {
        let mut mask = self.mask.translated(delta);
        if self.from_surroundings {
            mask = mask.intersect(surroundings);
        }
        ExactClips {
            mask,
            outer: self
                .outer
                .as_ref()
                .map(|outer| Rc::new(outer.relocated(delta, surroundings))),
            from_surroundings: self.from_surroundings,
        }
    }

    fn describe(&self) -> String {
        match &self.outer {
            Some(outer) => format!("{:?} in {}", self.mask, outer.describe()),
            None => format!("{:?}", self.mask),
        }
    }
}

impl Hitbox {
    /// The hitbox this one was inserted inside of.
    pub(crate) fn parent_id(&self) -> Option<HitboxId> {
        self.parent
    }

    /// The hitbox of a subtree that was recorded in a region and is put `delta` away from where it
    /// was recorded, inside `surroundings`: moved, and cut by the content mask around it, which
    /// the region stood in for when it was recorded.
    pub(crate) fn relocated(&self, delta: Point<Pixels>, surroundings: &ContentMask<Pixels>) -> Hitbox {
        if self.unclipped {
            // Placed by what the subtree is not part of: it stays where it is.
            debug_assert!(delta.is_zero(), "a subtree with a box that escapes is not moved");
            return self.clone();
        }
        // Under a transform that is more than a translation the hitbox keeps its own space and the
        // transform carries it to the new place, as it does a primitive.
        let moves_in_place = self.space.as_ref().is_none_or(|space| space.is_translation());
        let mut bounds = self.bounds;
        let mut clip = self.clip.clone();
        let mut space = self.space.clone();
        if moves_in_place {
            bounds.origin += delta;
            clip = self.clip.as_ref().map(|clip| {
                let mut clip = (**clip).clone();
                clip.translate(point(delta.x.0, delta.y.0));
                Rc::new(clip)
            });
        } else if let Some(current) = &self.space {
            space = Some(Rc::new(current.moved(delta)));
        }
        Hitbox {
            id: self.id,
            bounds,
            content_mask: self.content_mask.translated(delta).intersect(surroundings),
            behavior: self.behavior,
            corner_radii: self.corner_radii,
            identity: self.identity.clone(),
            parent: self.parent,
            clip,
            exact_clips: self
                .exact_clips
                .as_ref()
                .map(|clips| Rc::new(clips.relocated(delta, surroundings))),
            unclipped: false,
            space,
            local_clip: self.local_clip,
        }
    }

    /// The hitbox of an element that a scroller moved by `shift` while the clip around it stayed: its box
    /// moved and everything else as it was. `None` for a hitbox that has more than a box and a mask to
    /// move (a clip path, nested clips, a transform), which only a build puts there.
    pub(crate) fn scrolled_by(&self, shift: Point<Pixels>) -> Option<Hitbox> {
        if self.unclipped
            || self.clip.is_some()
            || self.exact_clips.is_some()
            || self.space.is_some()
            || self.local_clip.is_some()
        {
            return None;
        }
        let mut moved = self.clone();
        moved.bounds.origin += shift;
        Some(moved)
    }

    /// The hitbox as text, for comparing the frames of two builds of the same subtree. A rounded content
    /// mask is left out where the hitbox is clear of its corners, as the primitives of a subtree are
    /// (`without_arcs_if_clear`): a replay of a recording made in a region puts the hitbox under the
    /// rectangle of the mask, and a pointer on a hitbox that touches no corner square is cut by the
    /// same straight edges either way (`contains_point`).
    pub(crate) fn describe(&self) -> String {
        let mut content_mask = self.content_mask.clone();
        if content_mask.is_rounded() && content_mask.is_clear_of_rounded_corners(self.window_bounds()) {
            content_mask.corner_radii = Corners::default();
            content_mask.corner_radii_y = Corners::default();
        }
        format!(
            "{:?} {:?} {:?} {:?} {:?} clip {:?} exact {} space {:?} local clip {:?}",
            self.identity,
            self.bounds,
            content_mask,
            self.behavior,
            self.corner_radii,
            self.clip,
            self.exact_clips.as_ref().map_or_else(String::new, |clips| clips.describe()),
            self.space,
            self.local_clip,
        )
    }

    /// Whether the pointer can be on the hitbox anywhere, which a hitbox cut away by its mask
    /// cannot.
    pub(crate) fn is_reachable(&self) -> bool {
        !self.window_bounds().intersect(&self.content_mask.bounds).is_empty()
    }

    /// Where the window point `position` is in the space of the hitbox, the one `bounds` is in:
    /// `position` itself outside any transform. `None` when a transform that flattens the plane
    /// is around the hitbox, where nothing can be hit, or when `position` is where a perspective
    /// puts the horizon or what is behind the eye. This is the offset of the pointer in the
    /// element, as `offsetX` and `offsetY` are in the DOM, once `bounds.origin` is taken off.
    pub fn to_local(&self, position: Point<Pixels>) -> Option<Point<Pixels>> {
        match &self.space {
            None => Some(position),
            Some(space) => space.to_local.as_ref().and_then(|to_local| map_point(to_local, position)),
        }
    }

    /// The bounds of the hitbox in the window: the bounding box of its corners after the
    /// transform it was inserted in.
    pub fn window_bounds(&self) -> Bounds<Pixels> {
        match &self.space {
            None => self.bounds,
            Some(space) => space.to_window.bounding_box(self.bounds),
        }
    }

    /// Whether the window point `position` is inside `bounds`, ignoring the content mask, the
    /// rounded corners and what is in front: the plain geometry that `bounds.contains(&position)`
    /// is for a hitbox that is not inside a transform.
    pub fn contains_window_point(&self, position: Point<Pixels>) -> bool {
        self.to_local(position).is_some_and(|local| self.bounds.contains(&local))
    }
}

/// Whether `point` is inside `bounds` with its corners rounded by `radii`, each corner a quarter
/// ellipse. The radii must already fit the bounds (see [`CornerRadii::new`]); a zero vertical
/// radius is the same as the horizontal one.
pub fn point_in_rounded_rect(
    point: Point<Pixels>,
    bounds: Bounds<Pixels>,
    radii: CornerRadii<Pixels>,
) -> bool {
    if !bounds.contains(&point) {
        return false;
    }
    let center = bounds.center();
    // The corner the point is nearest to, and the direction from that corner towards the inside.
    let (anchor, toward_x, toward_y) = match (point.x < center.x, point.y < center.y) {
        (true, true) => (Anchor::TopLeft, 1., 1.),
        (false, true) => (Anchor::TopRight, -1., 1.),
        (false, false) => (Anchor::BottomRight, -1., -1.),
        (true, false) => (Anchor::BottomLeft, 1., -1.),
    };
    let corner = bounds.corner(anchor);
    let radius_x = radii.x.corner(anchor).0;
    let radius_y = radii.explicit_y().corner(anchor).0;
    if radius_x <= 0. || radius_y <= 0. {
        return true;
    }
    let from_centre = Point::new(
        radius_x - (point.x.0 - corner.x.0) * toward_x,
        radius_y - (point.y.0 - corner.y.0) * toward_y,
    );
    // Past the ellipse's centre on either axis the point is along a straight edge.
    from_centre.x <= 0.
        || from_centre.y <= 0.
        || ellipse_corner_sdf(from_centre, Size::new(radius_x, radius_y)) <= 0.
}

impl Hitbox {
    /// Whether `position` is on this hitbox: inside its bounds, its rounded corners and the
    /// content mask it was inserted under. A `clip-path` is not part of this, as it also cuts the
    /// hitboxes inside, see `Frame::clipped_out`.
    fn contains_point(&self, position: Point<Pixels>) -> bool {
        // The content mask is in window space and everything else in the space of the hitbox.
        if !self.content_mask.bounds.contains(&position)
            || !match &self.exact_clips {
                Some(clips) => clips.contains(position),
                None => self.content_mask.contains(&position),
            }
        {
            return false;
        }
        let Some(local) = self.to_local(position) else {
            return false;
        };
        self.bounds.contains(&local)
            && self.local_clip.as_ref().is_none_or(|clip| clip.contains(&local))
            && point_in_rounded_rect(local, self.bounds, self.corner_radii)
    }

    /// The innermost hitbox that enclosed this one when it was inserted, see
    /// [`Window::with_hitbox_parent`]. A deferred draw starts a new hitbox root, so the outermost
    /// hitboxes of a deferred layer have no parent, like content portaled to `body` in the DOM.
    pub fn parent(&self) -> Option<HitboxId> {
        self.parent
    }

    /// Checks if the hitbox is currently hovered. Returns `false` during keyboard input modality
    /// so that keyboard navigation suppresses hover highlights. Except when handling
    /// `ScrollWheelEvent`, this is typically what you want when determining whether to handle mouse
    /// events or paint hover styles.
    ///
    /// This can return `false` even when the hitbox contains the mouse, if a hitbox in front of
    /// this sets `HitboxBehavior::BlockMouse` (`InteractiveElement::occlude`) or
    /// `HitboxBehavior::BlockMouseExceptScroll` (`InteractiveElement::block_mouse_except_scroll`),
    /// or if the current input modality is keyboard (see [`Window::last_input_was_keyboard`]).
    ///
    /// Handling of `ScrollWheelEvent` should typically use `should_handle_scroll` instead.
    /// Concretely, this is due to use-cases like overlays that cause the elements under to be
    /// non-interactive while still allowing scrolling. More abstractly, this is because
    /// `is_hovered` is about element interactions directly under the mouse - mouse moves, clicks,
    /// hover styling, etc. In contrast, scrolling is about finding the current outer scrollable
    /// container.
    pub fn is_hovered(&self, window: &Window) -> bool {
        self.id.is_hovered(window)
    }

    /// Checks if the hitbox contains the mouse and should handle scroll events. Typically this
    /// should only be used when handling `ScrollWheelEvent`, and otherwise `is_hovered` should be
    /// used. See the documentation of `Hitbox::is_hovered` for details about this distinction.
    ///
    /// This can return `false` even when the hitbox contains the mouse, if a hitbox in front of
    /// this sets `HitboxBehavior::BlockMouse` (`InteractiveElement::occlude`).
    pub fn should_handle_scroll(&self, window: &Window) -> bool {
        self.id.should_handle_scroll(window)
    }
}

/// How the hitbox affects mouse behavior.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum HitboxBehavior {
    /// Normal hitbox mouse behavior, doesn't affect mouse handling for other hitboxes.
    #[default]
    Normal,

    /// All hitboxes behind this hitbox will be ignored and so will have `hitbox.is_hovered() ==
    /// false` and `hitbox.should_handle_scroll() == false`. Typically for elements this causes
    /// skipping of all mouse events, hover styles, and tooltips. This flag is set by
    /// [`InteractiveElement::occlude`].
    ///
    /// For mouse handlers that check those hitboxes, this behaves the same as registering a
    /// bubble-phase handler for every mouse event type:
    ///
    /// ```ignore
    /// window.on_mouse_event(move |_: &EveryMouseEventTypeHere, phase, window, cx| {
    ///     if phase == DispatchPhase::Capture && hitbox.is_hovered(window) {
    ///         cx.stop_propagation();
    ///     }
    /// })
    /// ```
    ///
    /// This has effects beyond event handling - any use of hitbox checking, such as hover
    /// styles and tooltips. These other behaviors are the main point of this mechanism. An
    /// alternative might be to not affect mouse event handling - but this would allow
    /// inconsistent UI where clicks and moves interact with elements that are not considered to
    /// be hovered.
    BlockMouse,

    /// All hitboxes behind this hitbox will have `hitbox.is_hovered() == false`, even when
    /// `hitbox.should_handle_scroll() == true`. Typically for elements this causes all mouse
    /// interaction except scroll events to be ignored - see the documentation of
    /// [`Hitbox::is_hovered`] for details. This flag is set by
    /// [`InteractiveElement::block_mouse_except_scroll`].
    ///
    /// For mouse handlers that check those hitboxes, this behaves the same as registering a
    /// bubble-phase handler for every mouse event type **except** `ScrollWheelEvent`:
    ///
    /// ```ignore
    /// window.on_mouse_event(move |_: &EveryMouseEventTypeExceptScroll, phase, window, cx| {
    ///     if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
    ///         cx.stop_propagation();
    ///     }
    /// })
    /// ```
    ///
    /// See the documentation of [`Hitbox::is_hovered`] for details of why `ScrollWheelEvent` is
    /// handled differently than other mouse events. If also blocking these scroll events is
    /// desired, then a `cx.stop_propagation()` handler like the one above can be used.
    ///
    /// This has effects beyond event handling - this affects any use of `is_hovered`, such as
    /// hover styles and tooltips. These other behaviors are the main point of this mechanism.
    /// An alternative might be to not affect mouse event handling - but this would allow
    /// inconsistent UI where clicks and moves interact with elements that are not considered to
    /// be hovered.
    BlockMouseExceptScroll,

    /// Never the target of hit testing, like CSS `pointer-events: none`. In DOM hit testing mode
    /// (see [`Window::set_dom_hit_testing`]) the hitbox is still part of the hover chain when a
    /// descendant is hit. Outside DOM mode the hitbox is skipped entirely.
    PassThrough,
}

/// An identifier for a tooltip.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TooltipId(usize);

impl TooltipId {
    /// Checks if the tooltip is currently hovered.
    pub fn is_hovered(&self, window: &Window) -> bool {
        window
            .tooltip_bounds
            .as_ref()
            .is_some_and(|tooltip_bounds| {
                tooltip_bounds.id == *self
                    && tooltip_bounds.bounds.contains(&window.mouse_position())
            })
    }
}

pub(crate) struct TooltipBounds {
    id: TooltipId,
    bounds: Bounds<Pixels>,
}

#[derive(Clone)]
pub(crate) struct TooltipRequest {
    id: TooltipId,
    tooltip: AnyTooltip,
}

/// The content mask and element offset the children of a positioned element are drawn with: the
/// ones an absolutely positioned descendant is placed in, whatever static boxes sit between.
#[derive(Clone, Copy)]
pub(crate) struct PositionedFrame {
    content_mask: ContentMask<Pixels>,
    element_offset: Point<Pixels>,
    /// The content mask and element offset of the nearest box with layout containment, itself
    /// included, which a `position: fixed` descendant is placed in. `None`: the viewport.
    fixed: Option<(ContentMask<Pixels>, Point<Pixels>)>,
}

/// What an element that is prepainted or painted away from its place in the tree still needs
/// from the elements around it.
#[derive(Clone)]
pub(crate) struct PaintContext {
    current_view: EntityId,
    element_id_stack: SmallVec<[ElementId; 32]>,
    text_style_stack: Vec<TextStyleRefinement>,
    rem_size: Pixels,
    visibility: Visibility,
}

impl PaintContext {
    fn capture(window: &Window) -> Self {
        Self {
            current_view: window.current_view(),
            element_id_stack: window.element_id_stack.clone(),
            text_style_stack: window.text_style_stack.clone(),
            rem_size: window.rem_size(),
            visibility: window.visibility,
        }
    }
}

/// An element that its parent handed over to the nearest stacking context because it is
/// positioned: the context paints it, and hit tests its hitboxes, in z-index order after (or
/// before) its in-flow content. Everything a normal paint of the element from its place in the tree
/// would have seen is captured when it is handed over.
pub(crate) struct LiftedElement {
    /// The `div` scroller whose content this is, when a frame that moves the content in place has to count what
    /// it paints (see [`Window::scroll_patch_note_lifted_child`]).
    scroll_owner: Option<crate::scroll_routing::ScrollerId>,
    content: LiftedContent,
    pub(crate) z: i32,
    /// Position in the tree among the elements handed over to the same context.
    ordinal: u32,
    /// Moved to the context's place in `Frame::hitboxes` once the context has all its entries.
    hitboxes: Vec<Hitbox>,
    context: PaintContext,
    /// The transforms the element was prepainted inside, innermost last. Its context paints it
    /// inside the same ones, whichever of them are not around the context.
    transforms: Vec<AmbientTransform>,
    content_mask: ContentMask<Pixels>,
    /// `content_mask` before a recording in a region cut it by the content mask around the region:
    /// what a regional cell paints under, since its recording is cut where it is put.
    uncut_mask: ContentMask<Pixels>,
    /// Whether `content_mask` is cut from the region of the subtree being recorded in one, as the
    /// masks inside the subtree are, and so is cut by the content mask where the recording is put.
    derived_mask: bool,
    /// The content mask the recording that handed the element to this context is put under, when
    /// it was recorded in a region: what the element paints under masks cut from the region is
    /// cut by it.
    cut: Option<ContentMask<Pixels>>,
    image_cache: Option<AnyImageCache>,
    /// Set when the element is a retained subtree that paints itself from its own recording,
    /// which the recording of a subtree around it can then do without, see [`Hole`].
    hole: Option<Hole>,
    /// Set when a recording is open around the element and it is not a hole: what it paints is
    /// recorded here, for the recordings around to put into the frame again.
    cell: Option<Rc<PlainPaint>>,
    /// The recordings that were open around the element when it was handed over.
    owners: SmallVec<[LiftOwner; 2]>,
}

/// What a stacking context paints for an element that was handed to it.
pub(crate) enum LiftedContent {
    Element(AnyElement),
    /// The element was not built: a retained subtree around it was replayed, and this puts what
    /// the element painted into the frame again.
    Replay(Option<Box<dyn FnOnce(&mut Window, &mut App)>>),
}

/// Puts `entries` in paint order: by z-index, then by place in the tree.
///
/// Elements are handed over when their prepaint ends, so a parent follows its children where the
/// tree order has it first, and nearly every context has to move entries. An entry is several
/// hundred bytes, so the order is found on small keys and each entry is moved once, where sorting
/// the entries themselves moves them at every pass.
fn sort_lifted(entries: &mut [LiftedElement]) {
    sort_by_distinct_key(entries, |entry| (entry.z, entry.ordinal));
}

/// A sort by a key no two items share, for items that are costly to move.
fn sort_by_distinct_key<T, K: Ord>(items: &mut [T], key: impl Fn(&T) -> K) {
    if items.windows(2).all(|pair| key(&pair[0]) <= key(&pair[1])) {
        return;
    }
    let mut source: Vec<u32> = (0..items.len() as u32).collect();
    source.sort_unstable_by_key(|&at| key(&items[at as usize]));
    // `source[to]` is where the item that belongs at `to` is now: follow each cycle of the
    // permutation, placing what belongs at `to` with one swap.
    for start in 0..source.len() {
        let mut to = start;
        loop {
            let from = source[to] as usize;
            source[to] = to as u32;
            if from == start {
                break;
            }
            items.swap(to, from);
            to = from;
        }
    }
}

#[derive(Default)]
struct LiftList {
    entries: Vec<LiftedElement>,
    next_ordinal: u32,
}

/// Whether culling leaves out what is painted within `reach`: it does not touch `mask`. A mask with no area hides
/// everything, whatever touches its edge: a box wholly below an `overflow: hidden` clip has the clip's mask cut down to a
/// line at its top edge.
pub(crate) fn reach_is_apart_from_mask(mask: Bounds<Pixels>, reach: Bounds<Pixels>) -> bool {
    mask.size.width <= px(0.)
        || mask.size.height <= px(0.)
        || reach.right() < mask.left()
        || reach.left() > mask.right()
        || reach.bottom() < mask.top()
        || reach.top() > mask.bottom()
}

/// Where an element being lifted started, see [`Window::begin_lift`].
pub(crate) struct LiftTicket {
    ordinal: u32,
    hitboxes_start: usize,
    /// How many runs the frame being built had, for the roots the element holds that are runs to be told from the others.
    runs_start: usize,
    /// The scroller whose child this is, when the child is not a root: its stacking context paints it, and the scroller keeps
    /// an eye on what it paints (see [`Window::scroll_patch_note_lifted_child`]).
    scroll_owner: Option<crate::scroll_routing::ScrollerId>,
}

/// Identifies a lifted element that is a retained subtree whose paint is replayed from its own
/// recording, see [`Window::pending_hole`].
#[derive(Clone)]
pub(crate) struct Hole {
    pub(crate) id: GlobalElementId,
    pub(crate) hook: Option<crate::elements::ReplayHook>,
}

pub(crate) struct DeferredDraw {
    context: PaintContext,
    priority: usize,
    parent_node: DispatchNodeId,
    /// The innermost positioned frame where the draw was deferred, so a box inside the layer still
    /// finds its containing block.
    positioned_frame: Option<PositionedFrame>,
    /// Window space: the content mask is not in the local space of `transforms`.
    content_mask: Option<ContentMask<Pixels>>,
    /// The transforms the draw was deferred inside, innermost last, which it is prepainted and
    /// painted inside again unless `in_window_space`. The local clip is kept only when there is a
    /// content mask: a draw without one is not clipped by what is around its place.
    transforms: Vec<AmbientTransform>,
    /// A portal: the draw is in window space, and `transforms` are only what
    /// [`Window::bounds_from_deferral_site`] maps by.
    in_window_space: bool,
    element: Option<AnyElement>,
    /// The engine the element's layout ids are in, when it is not the window's own.
    layout_engine: Option<SharedLayoutEngine>,
    absolute_offset: Point<Pixels>,
    prepaint_range: Range<PrepaintStateIndex>,
    paint_range: Range<PaintIndex>,
    /// The entities the deferred element accessed while it was last drawn, in
    /// any phase, restored when its prepaint is reused.
    accessed_entities: FxHashSet<EntityId>,
}

type LayoutPublication = Box<dyn FnOnce(&mut Window, &mut App)>;

/// The layout root of a window's view, and the space it was laid out in.
#[derive(Clone, Copy)]
pub(crate) struct WindowRootLayout {
    pub(crate) id: LayoutId,
    /// The engine the id is in: see [`Window::layout_engine_id`].
    pub(crate) engine: u64,
    pub(crate) size: Size<Pixels>,
}

pub(crate) struct Frame {
    pub(crate) focus: Option<FocusId>,
    pub(crate) window_active: bool,
    pub(crate) accessed_element_states: Vec<(GlobalElementId, TypeId)>,
    pub(crate) mouse_listeners: Vec<Option<MouseListener>>,
    root_key_listeners: Vec<Option<KeyListener>>,
    pub(crate) dispatch_tree: DispatchTree,
    pub(crate) scene: Scene,
    pub(crate) hitboxes: Vec<Hitbox>,
    /// Derived from `hitboxes`: every code path that changes `hitboxes` must call
    /// `Frame::hitboxes_changed`.
    clip_index: OnceCell<Option<ClipIndex>>,
    /// In paint order.
    pub(crate) window_control_hitboxes: Vec<(WindowRegion, Hitbox)>,
    pub(crate) deferred_draws: Vec<DeferredDraw>,
    pub(crate) input_handlers: Vec<Option<PlatformInputHandler>>,
    pub(crate) tooltip_requests: Vec<Option<TooltipRequest>>,
    pub(crate) cursor_styles: Vec<CursorStyleRequest>,
    /// What a layout-only pass publishes once the whole tree is prepainted. See
    /// [`Window::publish_layout`].
    layout_publications: Vec<LayoutPublication>,
    /// The scrollers prepainted this frame, for a patch to move the range of the ones that
    /// contain what it repaints (see [`Window::move_scroll_ranges`]).
    scrollers: Vec<crate::elements::ScrollerRecord>,
    /// The element states of the retained subtrees (see [`crate::retained`]) recorded this
    /// frame, so that a rolled-back prepaint can drop the recordings it made.
    retained_recordings: Vec<((GlobalElementId, TypeId), Rc<Origin>)>,
    /// The lists and the relocatable roots in them, see [`scroll_patch`].
    pub(crate) scroll: ScrollFrame,
    /// The layout root of the window's view and the space it was laid out in, which a patch that
    /// lays out again does the same with.
    pub(crate) root_layout: Option<WindowRootLayout>,
    /// The retained roots of this frame that [`Window::repaint_in_place`] can repaint, by the id
    /// of the root; `None` for an id that two of them have. Good for the frame that holds it, and
    /// only while it is the rendered one.
    pub(crate) patchable: FxHashMap<ElementId, Option<Rc<PatchUnit>>>,
    /// The patchable roots of this frame that a replay put elsewhere than they were recorded, which
    /// a patch declines as such (`PatchDecline::Relocated`).
    pub(crate) relocated: FxHashSet<ElementId>,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) debug_bounds: FxHashMap<String, Bounds<Pixels>>,
    /// Every insertion into `debug_bounds`, in order, for a replay to repeat.
    #[cfg(any(test, feature = "test-support"))]
    debug_bounds_log: Vec<(String, Bounds<Pixels>)>,
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) next_inspector_instance_ids: FxHashMap<Rc<crate::InspectorElementPath>, usize>,
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) inspector_hitboxes: FxHashMap<HitboxId, crate::InspectorElementId>,
    pub(crate) tab_stops: TabStopMap,
}

#[derive(Clone, Default)]
pub(crate) struct PrepaintStateIndex {
    hitboxes_index: usize,
    tooltips_index: usize,
    deferred_draws_index: usize,
    dispatch_tree_index: usize,
    accessed_element_states_index: usize,
    layout_publications_index: usize,
    scrollers_index: usize,
    retained_recordings_index: usize,
    line_layout_index: LineLayoutIndex,
    /// The innermost enclosing hitbox when the snapshot was taken.
    hitbox_parent: Option<HitboxId>,
}

impl PrepaintStateIndex {
    /// Where the index `self`, which is inside the range that started at `from`, is once that
    /// range was copied to `to`.
    pub(crate) fn moved(&self, from: &Self, to: &Self) -> Self {
        let moved = |index: usize, from: usize, to: usize| index + to - from;
        Self {
            hitboxes_index: moved(self.hitboxes_index, from.hitboxes_index, to.hitboxes_index),
            tooltips_index: moved(self.tooltips_index, from.tooltips_index, to.tooltips_index),
            deferred_draws_index: moved(self.deferred_draws_index, from.deferred_draws_index, to.deferred_draws_index),
            dispatch_tree_index: moved(self.dispatch_tree_index, from.dispatch_tree_index, to.dispatch_tree_index),
            accessed_element_states_index: moved(
                self.accessed_element_states_index,
                from.accessed_element_states_index,
                to.accessed_element_states_index,
            ),
            layout_publications_index: moved(
                self.layout_publications_index,
                from.layout_publications_index,
                to.layout_publications_index,
            ),
            scrollers_index: moved(self.scrollers_index, from.scrollers_index, to.scrollers_index),
            retained_recordings_index: moved(
                self.retained_recordings_index,
                from.retained_recordings_index,
                to.retained_recordings_index,
            ),
            line_layout_index: self.line_layout_index.moved(&from.line_layout_index, &to.line_layout_index),
            hitbox_parent: self.hitbox_parent,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct PaintIndex {
    scene_index: usize,
    mouse_listeners_index: usize,
    root_key_listeners_index: usize,
    input_handlers_index: usize,
    cursor_styles_index: usize,
    accessed_element_states_index: usize,
    tab_handle_index: usize,
    #[cfg(any(test, feature = "test-support"))]
    debug_bounds_index: usize,
    line_layout_index: LineLayoutIndex,
}

impl PaintIndex {
    /// Where the scene of the frame is, in operations.
    pub(crate) fn scene_index(&self) -> usize {
        self.scene_index
    }

    /// Where the index `self`, which is inside the range that started at `from`, is once that
    /// range was copied to `to`.
    pub(crate) fn moved(&self, from: &Self, to: &Self) -> Self {
        let moved = |index: usize, from: usize, to: usize| index + to - from;
        Self {
            scene_index: moved(self.scene_index, from.scene_index, to.scene_index),
            mouse_listeners_index: moved(self.mouse_listeners_index, from.mouse_listeners_index, to.mouse_listeners_index),
            root_key_listeners_index: moved(
                self.root_key_listeners_index,
                from.root_key_listeners_index,
                to.root_key_listeners_index,
            ),
            input_handlers_index: moved(self.input_handlers_index, from.input_handlers_index, to.input_handlers_index),
            cursor_styles_index: moved(self.cursor_styles_index, from.cursor_styles_index, to.cursor_styles_index),
            accessed_element_states_index: moved(
                self.accessed_element_states_index,
                from.accessed_element_states_index,
                to.accessed_element_states_index,
            ),
            tab_handle_index: moved(self.tab_handle_index, from.tab_handle_index, to.tab_handle_index),
            #[cfg(any(test, feature = "test-support"))]
            debug_bounds_index: moved(self.debug_bounds_index, from.debug_bounds_index, to.debug_bounds_index),
            line_layout_index: self.line_layout_index.moved(&from.line_layout_index, &to.line_layout_index),
        }
    }
}

/// For each hitbox of a frame, the nearest hitbox enclosing it that has a `clip-path`. Built from
/// the parent links the frame ends up with rather than recorded at insert time, because
/// `Window::reuse_prepaint` re-parents the hitboxes of a cached prepaint under the current parent.
struct ClipIndex {
    enclosing_clip: Vec<Option<u32>>,
}

impl ClipIndex {
    fn new(hitboxes: &[Hitbox]) -> Option<Self> {
        Self::over(hitboxes.len(), |ix| &hitboxes[ix])
    }

    /// [`Self::new`] for the `len` hitboxes that `hitbox_at` gives for the indices `0..len`.
    fn over<'h>(len: usize, hitbox_at: impl Fn(usize) -> &'h Hitbox) -> Option<Self> {
        if !(0..len).any(|ix| hitbox_at(ix).clip.is_some()) {
            return None;
        }
        let positions: FxHashMap<HitboxId, usize> = (0..len).map(|ix| (hitbox_at(ix).id, ix)).collect();
        // A hitbox can sit before its parent: a z-indexed element is moved to where it paints.
        let mut enclosing_clip: Vec<Option<Option<u32>>> = vec![None; len];
        let mut unresolved = Vec::new();
        for start in 0..len {
            let mut current = start;
            let resolved = loop {
                if let Some(known) = enclosing_clip[current] {
                    break known;
                }
                unresolved.push(current);
                let Some(parent) = hitbox_at(current)
                    .parent
                    .and_then(|parent| positions.get(&parent).copied())
                else {
                    break None;
                };
                if hitbox_at(parent).clip.is_some() {
                    break Some(parent as u32);
                }
                current = parent;
            };
            // Every hitbox on the walk has the same nearest clip: the ones between were unclipped.
            for ix in unresolved.drain(..) {
                enclosing_clip[ix] = Some(resolved);
            }
        }
        Some(Self {
            enclosing_clip: enclosing_clip.into_iter().map(Option::unwrap).collect(),
        })
    }
}

impl Frame {
    pub(crate) fn new(dispatch_tree: DispatchTree) -> Self {
        Frame {
            focus: None,
            window_active: false,
            accessed_element_states: Vec::new(),
            mouse_listeners: Vec::new(),
            root_key_listeners: Vec::new(),
            dispatch_tree,
            scene: Scene::default(),
            hitboxes: Vec::new(),
            clip_index: OnceCell::new(),
            window_control_hitboxes: Vec::new(),
            deferred_draws: Vec::new(),
            input_handlers: Vec::new(),
            tooltip_requests: Vec::new(),
            cursor_styles: Vec::new(),
            layout_publications: Vec::new(),
            scrollers: Vec::new(),
            retained_recordings: Vec::new(),
            scroll: ScrollFrame::default(),
            patchable: FxHashMap::default(),
            relocated: FxHashSet::default(),
            root_layout: None,

            #[cfg(any(test, feature = "test-support"))]
            debug_bounds: FxHashMap::default(),

            #[cfg(any(test, feature = "test-support"))]
            debug_bounds_log: Vec::new(),

            #[cfg(any(feature = "inspector", debug_assertions))]
            next_inspector_instance_ids: FxHashMap::default(),

            #[cfg(any(feature = "inspector", debug_assertions))]
            inspector_hitboxes: FxHashMap::default(),
            tab_stops: TabStopMap::default(),
        }
    }

    pub(crate) fn clear(&mut self) {
        clear_shrinking(&mut self.accessed_element_states);
        clear_shrinking(&mut self.mouse_listeners);
        self.root_key_listeners.clear();
        self.dispatch_tree.clear();
        self.scene.clear();
        self.input_handlers.clear();
        self.tooltip_requests.clear();
        clear_shrinking(&mut self.cursor_styles);
        self.layout_publications.clear();
        self.scrollers.clear();
        clear_shrinking(&mut self.retained_recordings);
        self.scroll.clear();
        clear_shrinking(&mut self.patchable);
        self.relocated.clear();
        self.root_layout = None;
        clear_shrinking(&mut self.hitboxes);
        self.hitboxes_changed();
        self.window_control_hitboxes.clear();
        self.deferred_draws.clear();
        self.tab_stops.clear();
        self.focus = None;

        #[cfg(any(test, feature = "test-support"))]
        {
            self.debug_bounds.clear();
            self.debug_bounds_log.clear();
        }

        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            self.next_inspector_instance_ids.clear();
            self.inspector_hitboxes.clear();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn insert_debug_bounds(&mut self, selector: String, bounds: Bounds<Pixels>) {
        self.debug_bounds_log.push((selector.clone(), bounds));
        self.debug_bounds.insert(selector, bounds);
    }

    pub(crate) fn cursor_style(&self, window: &Window) -> Option<CursorStyle> {
        self.cursor_styles
            .iter()
            .rev()
            .fold_while(None, |style, request| match request.hitbox_id {
                None => Done(Some(request.style)),
                Some(hitbox_id) => Continue(style.or_else(|| {
                    hitbox_id
                        .is_hovered_ignoring_last_input(window)
                        .then_some(request.style)
                })),
            })
            .into_inner()
    }

    pub(crate) fn hit_test(&self, position: Point<Pixels>, dom_hit_testing: bool) -> HitTest {
        let hitbox_at = |ix: usize| &self.hitboxes[ix];
        self.hit_test_over(position, dom_hit_testing, self.hitboxes.len(), self.clip_index(), hitbox_at)
    }

    /// [`Self::hit_test`] of the frame with the hitboxes at each range of `replacements` taken out
    /// and the replacement put in their place, which is what a patch that splices roots has: the
    /// frame it paints in is hit tested before the rendered frame has the new hitboxes. The ranges
    /// are in order and do not overlap.
    pub(crate) fn hit_test_replacing(
        &self,
        position: Point<Pixels>,
        dom_hit_testing: bool,
        replacements: &[HitboxReplacement],
    ) -> HitTest {
        // Where each replacement starts among the hitboxes after the earlier ones are replaced, and
        // how far the hitboxes after it are from where the frame has them.
        let mut placed = Vec::with_capacity(replacements.len());
        let mut shift = 0isize;
        for replacement in replacements {
            let start = (replacement.range.start as isize + shift) as usize;
            shift += replacement.with.len() as isize - replacement.range.len() as isize;
            placed.push((start, shift));
        }
        let len = (self.hitboxes.len() as isize + shift) as usize;
        let hitbox_at = |ix: usize| {
            let before = placed.partition_point(|(start, _)| *start <= ix);
            let Some(at) = before.checked_sub(1) else {
                return &self.hitboxes[ix];
            };
            let (start, shift) = placed[at];
            match replacements[at].with.get(ix - start) {
                Some(hitbox) => hitbox,
                None => &self.hitboxes[(ix as isize - shift) as usize],
            }
        };
        let clips = ClipIndex::over(len, hitbox_at);
        self.hit_test_over(position, dom_hit_testing, len, clips.as_ref(), hitbox_at)
    }

    fn hit_test_over<'h>(
        &self,
        position: Point<Pixels>,
        dom_hit_testing: bool,
        len: usize,
        clips: Option<&ClipIndex>,
        hitbox_at: impl Fn(usize) -> &'h Hitbox,
    ) -> HitTest {
        if dom_hit_testing {
            return self.dom_hit_test_over(position, len, clips, hitbox_at);
        }
        let mut set_hover_hitbox_count = false;
        let mut hit_test = HitTest::default();
        for ix in (0..len).rev() {
            let hitbox = hitbox_at(ix);
            if hitbox.behavior == HitboxBehavior::PassThrough {
                continue;
            }
            if hitbox.contains_point(position)
                && !clips.is_some_and(|clips| self.clipped_out_by(clips, ix, position, &hitbox_at))
            {
                hit_test.ids.push(hitbox.id);
                if !set_hover_hitbox_count
                    && hitbox.behavior == HitboxBehavior::BlockMouseExceptScroll
                {
                    hit_test.hover_hitbox_count = hit_test.ids.len();
                    set_hover_hitbox_count = true;
                }
                if hitbox.behavior == HitboxBehavior::BlockMouse {
                    break;
                }
            }
        }
        if !set_hover_hitbox_count {
            hit_test.hover_hitbox_count = hit_test.ids.len();
        }
        hit_test
    }

    fn hitboxes_changed(&mut self) {
        self.clip_index.take();
    }

    /// `None` when no hitbox of the frame has a clip, which is the common case: hit testing then
    /// pays one scan per frame and nothing per candidate.
    fn clip_index(&self) -> Option<&ClipIndex> {
        self.clip_index
            .get_or_init(|| ClipIndex::new(&self.hitboxes))
            .as_ref()
    }

    /// Whether `position` is outside the `clip-path` of the hitbox at `ix` or of one of the
    /// hitboxes that enclose it. A clip path cuts away the hit area of its whole subtree, as in
    /// CSS.
    fn clipped_out_by<'h>(
        &self,
        clips: &ClipIndex,
        ix: usize,
        position: Point<Pixels>,
        hitbox_at: impl Fn(usize) -> &'h Hitbox,
    ) -> bool {
        debug_assert!(ix < clips.enclosing_clip.len());
        let clipped = |ix: usize| {
            let hitbox = hitbox_at(ix);
            hitbox.clip.as_ref().is_some_and(|clip| match hitbox.to_local(position) {
                Some(local) => !clip.contains(Point::new(local.x.0, local.y.0)),
                None => true,
            })
        };
        if clipped(ix) {
            return true;
        }
        let mut current = clips.enclosing_clip[ix];
        while let Some(clipping) = current {
            if clipped(clipping as usize) {
                return true;
            }
            current = clips.enclosing_clip[clipping as usize];
        }
        false
    }

    /// [`Self::hit_test_over`] in the DOM model: the topmost non-`PassThrough` hitbox containing the
    /// point, then its chain of parents. Parents are included wherever the point is: an ancestor is
    /// hovered by a descendant that overflows it, or that was deferred out of it.
    fn dom_hit_test_over<'h>(
        &self,
        position: Point<Pixels>,
        len: usize,
        clips: Option<&ClipIndex>,
        hitbox_at: impl Fn(usize) -> &'h Hitbox,
    ) -> HitTest {
        let mut hit_test = HitTest::default();
        let mut next = (0..len).rev().find(|ix| {
            let hitbox = hitbox_at(*ix);
            hitbox.behavior != HitboxBehavior::PassThrough
                && hitbox.contains_point(position)
                && !clips.is_some_and(|clips| self.clipped_out_by(clips, *ix, position, &hitbox_at))
        });
        while let Some(index) = next {
            let hitbox = hitbox_at(index);
            hit_test.ids.push(hitbox.id);
            hit_test.chain.push(HitChainLink {
                identity: hitbox.identity.clone(),
                bounds: hitbox.bounds,
                window_bounds: hitbox.window_bounds(),
                space: hitbox.space.clone(),
            });
            // A parent is inserted before its children unless a z-indexed element moved the
            // child, so look behind first and then ahead.
            next = hitbox.parent.map(|parent| {
                (0..index)
                    .rev()
                    .find(|candidate| hitbox_at(*candidate).id == parent)
                    .or_else(|| (index + 1..len).find(|candidate| hitbox_at(*candidate).id == parent))
                    .expect("hitbox parent is missing from the frame")
            });
        }
        hit_test.hover_hitbox_count = hit_test.ids.len();
        hit_test
    }

    pub(crate) fn focus_path(&self) -> SmallVec<[FocusId; 8]> {
        self.focus
            .map(|focus_id| self.dispatch_tree.focus_path(focus_id))
            .unwrap_or_default()
    }

    pub(crate) fn finish(&mut self) {
        self.scene.finish();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
enum InputModality {
    Mouse,
    Keyboard,
    Touch,
}

/// How far the pointer must travel from where keyboard input began before a
/// mouse move ends keyboard modality. A hand resting on a trackpad or a bumped
/// mouse jitters by a few pixels and should not hide focus-visible styles.
const KEYBOARD_MODALITY_MOUSE_SLOP: Pixels = px(8.);

/// Raises [`Window::dispatch_depth`] for as long as it lives, which includes unwinding.
struct DispatchScope(Rc<Cell<usize>>);

impl DispatchScope {
    fn enter(depth: &Rc<Cell<usize>>) -> Self {
        depth.set(depth.get() + 1);
        Self(depth.clone())
    }
}

impl Drop for DispatchScope {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// Holds the state for a specific window.
pub struct Window {
    pub(crate) handle: AnyWindowHandle,
    pub(crate) invalidator: WindowInvalidator,
    pub(crate) removed: bool,
    pub(crate) platform_window: Box<dyn PlatformWindow>,
    display_id: Option<DisplayId>,
    is_resizable: bool,
    is_minimizable: bool,
    sprite_atlas: Arc<dyn PlatformAtlas>,
    text_system: Arc<WindowTextSystem>,
    text_rendering_mode: Rc<Cell<TextRenderingMode>>,
    rem_size: Pixels,
    /// The stack of override values for the window's rem size.
    ///
    /// This is used by `with_rem_size` to allow rendering an element tree with
    /// a given rem size.
    rem_size_override_stack: SmallVec<[Pixels; 8]>,
    pub(crate) viewport_size: Size<Pixels>,
    layout_engine: Option<TaffyLayoutEngine>,
    /// The handle of `layout_engine` while an element's own engine is swapped in for the window's,
    /// see [`Window::with_layout_engine`].
    borrowed_layout_engine: Option<SharedLayoutEngine>,
    pub(crate) root: Option<AnyView>,
    pub(crate) element_id_stack: SmallVec<[ElementId; 32]>,
    /// [`GlobalElementId::scope_hash`] of the element being drawn, or of the nearest ancestor of
    /// it that has an id: what the layout nodes it requests are keyed by.
    pub(crate) layout_scope: u64,
    pub(crate) text_style_stack: Vec<TextStyleRefinement>,
    visibility: Visibility,
    pub(crate) rendered_entity_stack: Vec<EntityId>,
    pub(crate) element_offset_stack: Vec<Point<Pixels>>,
    /// How far each atomic inline being prepainted is from the device pixel it is painted on (see
    /// [`Window::with_unsnapped_element_origin`]), innermost last.
    pub(crate) origin_phase_stack: Vec<Point<Pixels>>,
    /// How far the element about to be prepainted is from the device pixel it is painted on, for
    /// the layout root it is: taken by the first element prepainted, see
    /// [`Window::with_fractional_element_origin`].
    root_seed: Option<Point<Pixels>>,
    /// How far the element about to be prepainted or painted is stretched by the layout animation
    /// around it, taken by the first element that reaches it: see [`Window::with_projection_scale`].
    projection_scale: Option<[f32; 2]>,
    pub(crate) element_opacity: f32,
    pub(crate) content_mask_stack: Vec<ContentMask<Pixels>>,
    /// The transforms [`Window::with_transform`] is inside, innermost last. Empty for none.
    transform_stack: Vec<AmbientTransform>,
    /// The innermost transform of the place the window-space deferred draw being prepainted or
    /// painted was deferred from.
    deferral_site: Option<AmbientTransform>,
    /// How many boxes were prepainted so far that sit outside the clip they were prepainted in,
    /// see [`Window::note_escape`].
    escapes_prepainted: u32,
    /// The root of the retained subtree being recorded or patched that is `position: absolute`
    /// against a block outside it, and how many of the escapes counted were its own, which no
    /// recording or patch of it is kept from (see [`Window::note_escape`]).
    pub(crate) root_escape: Option<LayoutId>,
    root_escapes_prepainted: u32,
    exact_clips: Option<Rc<ExactClips>>,
    /// What the children of each positioned element see, innermost last. Only prepaint reads it.
    pub(crate) positioned_frames: Vec<PositionedFrame>,
    /// How many elements being prepainted are going to be handed to a stacking context when they
    /// are done (see [`Window::begin_lift`]).
    pub(crate) lifts_open: usize,
    /// The content mask around the place a recording made in a region is put, while an element it
    /// handed to a stacking context outside is painted: the masks cut from the region that this
    /// paints under are cut by it, as a replay would cut them.
    paint_cut: Option<ContentMask<Pixels>>,
    #[cfg(any(test, feature = "test-support"))]
    effect_groups_forced: bool,
    /// The elements lifted into each stacking context being prepainted, innermost last. `None`
    /// marks a layout root: nothing is lifted out of it.
    lift_lists: Vec<Option<LiftList>>,
    /// Where the tab stops of the lifted elements were painted, for each stacking context being
    /// painted, innermost last.
    lift_paints: Vec<LiftedTabStops>,
    pub(crate) requested_autoscroll: Option<Bounds<Pixels>>,
    pub(crate) image_cache_stack: Vec<AnyImageCache>,
    pub(crate) rendered_frame: Frame,
    pub(crate) next_frame: Frame,
    pub(crate) composition: crate::composition::WindowComposition,
    /// The state of the elements, by the id of the element and the type of the state. It outlives
    /// the frames: a state is dropped when a frame that is presented has neither accessed it nor
    /// kept it through the retained subtree it belongs to, see [`StateOwner`].
    pub(crate) element_states: FxHashMap<(GlobalElementId, TypeId), ElementStateBox>,
    next_hitbox_id: HitboxId,
    pub(crate) next_tooltip_id: TooltipId,
    pub(crate) tooltip_bounds: Option<TooltipBounds>,
    pub(crate) next_frame_callbacks: Rc<RefCell<Vec<FrameCallback>>>,
    pub(crate) dirty_views: FxHashSet<EntityId>,
    focus_listeners: SubscriberSet<(), AnyWindowFocusListener>,
    pub(crate) focus_lost_listeners: SubscriberSet<(), AnyObserver>,
    focus_lost_path: SmallVec<[FocusId; 8]>,
    default_prevented: bool,
    drag_operation: Option<DragOperation>,
    mouse_position: Point<Pixels>,
    mouse_hit_test: HitTest,
    /// Buttons the platform reported down and not yet up. A move that reports no pressed button
    /// clears it, so a mouse-up the window never saw cannot leave a button stuck.
    pressed_mouse_buttons: SmallVec<[MouseButton; 3]>,
    /// Whether the first button of the press now held went down over a window drag area (see
    /// [`Window::window_control_area_at`]). The arrow then lasts until the last button is up.
    press_began_in_drag_area: bool,
    dom_hit_testing: bool,
    /// See [`WindowOptions::skips_tab_bar_state`].
    skips_tab_bar_state: bool,
    /// Hitboxes whose element is currently being prepainted, innermost last.
    hitbox_parent_stack: Vec<HitboxId>,
    /// The platform reported the pointer leaving the window and it has not moved
    /// back. `mouse_position` is then the last place it was inside, which would
    /// keep that element hovered, so nothing is hit while this is set.
    pointer_outside: bool,
    modifiers: Modifiers,
    capslock: Capslock,
    scale_factor: f32,
    pub(crate) bounds_observers: SubscriberSet<(), AnyObserver>,
    appearance: WindowAppearance,
    pub(crate) appearance_observers: SubscriberSet<(), AnyObserver>,
    pointer_locked: bool,
    pointer_lock_observers: SubscriberSet<(), AnyObserver>,
    pub(crate) button_layout_observers: SubscriberSet<(), AnyObserver>,
    active: Rc<Cell<bool>>,
    focus_emulation: bool,
    hovered: Rc<Cell<bool>>,
    pub(crate) needs_present: Rc<Cell<bool>>,
    /// Whether the draw that is running answers the platform's frame request, which presents it.
    drawing_for_frame_request: bool,
    /// Tracks recent input event timestamps to determine if input is arriving at a high rate.
    /// Used to selectively enable VRR optimization only when input rate exceeds 60fps.
    pub(crate) input_rate_tracker: Rc<RefCell<InputRateTracker>>,
    #[cfg(feature = "profiler")]
    window_profiler: profiler::WindowProfiler,
    last_input_modality: InputModality,
    keyboard_modality_mouse_origin: Point<Pixels>,
    pub(crate) refreshing: bool,
    /// Counts the input events being dispatched, which is more than one only when a handler
    /// causes another. While it is not zero, [`Window::paint_if_dirty`] runs a layout pass instead
    /// of drawing: see [`Window::layout_pass`].
    dispatch_depth: Rc<Cell<usize>>,
    /// Counts the events dispatched, so that a listener registered by many elements can tell one
    /// event from the next.
    dispatch_serial: u64,
    /// The invalidator's update count after the last layout pass, and whether it painted, so
    /// that a window nothing invalidated since is not laid out again. Reset by every draw.
    measured_at: Option<(usize, bool)>,
    /// Asked at the start of a draw whether the frame is to be preceded by a layout pass: see
    /// [`Window::set_commit_survey`].
    commit_survey: Option<Rc<dyn Fn(&Window) -> bool>>,
    /// See [`Window::set_frame_steps`].
    frame_steps: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    /// A layout pass is running, so a view must not read or write the frame caches.
    pub(crate) measuring: bool,
    /// The pass running is one that does not paint: see [`Window::draw_if_dirty`].
    layout_only: bool,
    layout_passes: u64,
    /// How many boxes the nested layout engines (see `with_layout_engine`) were laid out to another
    /// one of, which the window's engine does not count; it is in [`Self::layout_stamp`].
    nested_box_changes: u64,
    /// A culled subtree is being prepainted: see [`Element::cull_outset`].
    culling: bool,
    /// The next element prepainted is the top of that subtree.
    cull_root_next: bool,
    /// How many patchable roots are being painted: see [`Window::with_every_glyph_painted`].
    every_glyph_painted: u32,
    /// How many subtrees have been culled over the life of the window.
    culled_subtrees: u64,
    /// How many times one draw may build the frame before it presents. See
    /// [`Window::set_max_draw_passes`].
    pub(crate) max_draw_passes: usize,
    /// The pass being built, from 1, or 0 outside a build.
    draw_pass: usize,
    /// Set during a pass by [`Window::request_redraw_before_present`].
    redraw_before_present: bool,
    /// The last pass was the one the cap allows and still asked for another: it was presented,
    /// and the window draws again right after.
    redraw_unsettled: bool,
    pub(crate) activation_observers: SubscriberSet<(), AnyObserver>,
    pub(crate) focus: Option<FocusId>,
    focus_enabled: bool,
    /// Incremented every time focus moves. Used to invalidate a
    /// pending keyboard activation state when focus changes.
    pub(crate) focus_generation: u64,
    pending_input: Option<PendingInput>,
    pending_modifier: ModifierState,
    pub(crate) pending_input_observers: SubscriberSet<(), AnyObserver>,
    prompt: Option<RenderablePromptHandle>,
    pub(crate) client_inset: Option<Pixels>,
    /// The hitbox that has captured the pointer, if any.
    /// While captured, mouse events route to this hitbox regardless of hit testing.
    captured_hitbox: Option<HitboxId>,
    /// Stable element identity for the captured hitbox. Hitbox IDs are per-frame;
    /// this is rebound to the new hitbox when the same element is painted again.
    captured_identity: Option<GlobalElementId>,
    #[cfg(any(feature = "inspector", debug_assertions))]
    inspector: Option<Entity<Inspector>>,
    #[cfg(feature = "profiler")]
    debug_frame_overlay: crate::debug_overlay::DebugFrameOverlay,
    pub(crate) a11y: A11y,
    pub(crate) retained: RetainedWindow,
    pub(crate) patch: PatchWindow,
    pub(crate) damage: damage::DamageLedger,
    pub(crate) caret: caret::CaretPresenter,
    /// What the frames drawn after a list scroll are classified by, see [`scroll_patch`].
    pub(crate) scroll_patch: ScrollPatchWindow,
}

#[derive(Clone, Debug, Default)]
struct ModifierState {
    modifiers: Modifiers,
    saw_other_input: bool,
}

/// Tracks input event timestamps to determine if input is arriving at a high rate.
/// Used for selective VRR (Variable Refresh Rate) optimization.
#[derive(Clone, Debug)]
pub(crate) struct InputRateTracker {
    timestamps: Vec<Instant>,
    window: Duration,
    inputs_per_second: u32,
    sustain_until: Instant,
    sustain_duration: Duration,
}

impl Default for InputRateTracker {
    fn default() -> Self {
        Self {
            timestamps: Vec::new(),
            window: Duration::from_millis(100),
            inputs_per_second: 60,
            sustain_until: Instant::now(),
            sustain_duration: Duration::from_secs(1),
        }
    }
}

impl InputRateTracker {
    pub fn record_input(&mut self) {
        let now = Instant::now();
        self.timestamps.push(now);
        self.prune_old_timestamps(now);

        let min_events = self.inputs_per_second as u128 * self.window.as_millis() / 1000;
        if self.timestamps.len() as u128 >= min_events {
            self.sustain_until = now + self.sustain_duration;
        }
    }

    pub fn is_high_rate(&self) -> bool {
        Instant::now() < self.sustain_until
    }

    fn prune_old_timestamps(&mut self, now: Instant) {
        self.timestamps
            .retain(|&t| now.duration_since(t) <= self.window);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DrawPhase {
    None,
    Prepaint,
    Paint,
    Focus,
}

#[derive(Default, Debug)]
struct PendingInput {
    keystrokes: SmallVec<[Keystroke; 1]>,
    focus: Option<FocusId>,
    timer: Option<Task<()>>,
    needs_timeout: bool,
}

pub(crate) struct ElementStateBox {
    pub(crate) inner: Box<dyn Any>,
    #[cfg(debug_assertions)]
    pub(crate) type_name: &'static str,
    /// The pass that last accessed the state, see [`Window::release_unused_element_states`].
    pub(crate) stamp: u64,
    /// The retained subtree that was being built when the state was last accessed there.
    pub(crate) owner: Option<Rc<StateOwner>>,
}

fn default_bounds(display_id: Option<DisplayId>, cx: &mut App) -> WindowBounds {
    // TODO, BUG: if you open a window with the currently active window
    // on the stack, this will erroneously fallback to `None`
    //
    // TODO these should be the initial window bounds not considering maximized/fullscreen
    let active_window_bounds = cx
        .active_window()
        .and_then(|w| w.update(cx, |_, window, _| window.window_bounds()).ok());

    const CASCADE_OFFSET: f32 = 25.0;

    let display = display_id
        .map(|id| cx.find_display(id))
        .unwrap_or_else(|| cx.primary_display());

    let default_placement = || Bounds::new(point(px(0.), px(0.)), DEFAULT_WINDOW_SIZE);

    // Use visible_bounds to exclude taskbar/dock areas
    let display_bounds = display
        .as_ref()
        .map(|d| d.visible_bounds())
        .unwrap_or_else(default_placement);

    let (
        Bounds {
            origin: base_origin,
            size: base_size,
        },
        window_bounds_ctor,
    ): (_, fn(Bounds<Pixels>) -> WindowBounds) = match active_window_bounds {
        Some(bounds) => match bounds {
            WindowBounds::Windowed(bounds) => (bounds, WindowBounds::Windowed),
            WindowBounds::Maximized(bounds) => (bounds, WindowBounds::Maximized),
            WindowBounds::Fullscreen(bounds) => (bounds, WindowBounds::Fullscreen),
        },
        None => (
            display
                .as_ref()
                .map(|d| d.default_bounds())
                .unwrap_or_else(default_placement),
            WindowBounds::Windowed,
        ),
    };

    let cascade_offset = point(px(CASCADE_OFFSET), px(CASCADE_OFFSET));
    let proposed_origin = base_origin + cascade_offset;
    let proposed_bounds = Bounds::new(proposed_origin, base_size);

    let display_right = display_bounds.origin.x + display_bounds.size.width;
    let display_bottom = display_bounds.origin.y + display_bounds.size.height;
    let window_right = proposed_bounds.origin.x + proposed_bounds.size.width;
    let window_bottom = proposed_bounds.origin.y + proposed_bounds.size.height;

    let fits_horizontally = window_right <= display_right;
    let fits_vertically = window_bottom <= display_bottom;

    let final_origin = match (fits_horizontally, fits_vertically) {
        (true, true) => proposed_origin,
        (false, true) => point(display_bounds.origin.x, base_origin.y),
        (true, false) => point(base_origin.x, display_bounds.origin.y),
        (false, false) => display_bounds.origin,
    };
    window_bounds_ctor(Bounds::new(final_origin, base_size))
}

impl Window {
    pub(crate) fn new(
        handle: AnyWindowHandle,
        options: WindowOptions,
        cx: &mut App,
    ) -> Result<Self> {
        let WindowOptions {
            window_bounds,
            titlebar,
            focus,
            show,
            kind,
            is_movable,
            app_owns_titlebar_drag,
            inactive_frame_interval,
            is_resizable,
            is_minimizable,
            display_id,
            window_background,
            app_id,
            window_min_size,
            window_decorations,
            #[cfg_attr(
                not(any(target_os = "linux", target_os = "freebsd")),
                allow(unused_variables)
            )]
            icon,
            #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
            tabbing_identifier,
            skips_tab_bar_state,
        } = options;

        let initial_window_title = titlebar
            .as_ref()
            .and_then(|titlebar| titlebar.title.clone());

        let window_bounds = window_bounds.unwrap_or_else(|| default_bounds(display_id, cx));
        let mut platform_window = cx.platform.open_window(
            handle,
            WindowParams {
                bounds: window_bounds.get_bounds(),
                titlebar,
                kind,
                is_movable,
                app_owns_titlebar_drag,
                is_resizable,
                is_minimizable,
                focus,
                show,
                display_id,
                window_min_size,
                app_id: app_id.clone(),
                icon,
                #[cfg(target_os = "macos")]
                tabbing_identifier,
            },
        )?;

        if !skips_tab_bar_state {
            let tab_bar_visible = platform_window.tab_bar_visible();
            SystemWindowTabController::init_visible(cx, tab_bar_visible);
        }
        if let Some(tabs) = platform_window.tabbed_windows() {
            SystemWindowTabController::add_tab(cx, handle.window_id(), tabs);
        }

        let display_id = platform_window.display().map(|display| display.id());
        let sprite_atlas = platform_window.sprite_atlas();
        let mouse_position = platform_window.mouse_position();
        let modifiers = platform_window.modifiers();
        let capslock = platform_window.capslock();
        let content_size = platform_window.content_size();
        let scale_factor = platform_window.scale_factor();
        let appearance = platform_window.appearance();
        let text_system = Arc::new(WindowTextSystem::new(cx.text_system().clone()));
        text_system.set_scale_factor(scale_factor);
        let invalidator = WindowInvalidator::new(handle.window_id());
        let active = Rc::new(Cell::new(platform_window.is_active()));
        let hovered = Rc::new(Cell::new(platform_window.is_hovered()));
        let needs_present = Rc::new(Cell::new(false));
        let next_frame_callbacks: Rc<RefCell<Vec<FrameCallback>>> = Default::default();
        let input_rate_tracker = Rc::new(RefCell::new(InputRateTracker::default()));
        let last_frame_time = Rc::new(Cell::new(None));

        platform_window
            .request_decorations(window_decorations.unwrap_or(WindowDecorations::Server));
        platform_window.set_background_appearance(window_background);

        match window_bounds {
            WindowBounds::Fullscreen(_) => platform_window.toggle_fullscreen(),
            WindowBounds::Maximized(_) => platform_window.zoom(),
            WindowBounds::Windowed(_) => {}
        }

        let accessibility_force_disabled = cx.accessibility_force_disabled;
        let a11y_active_flag = Arc::new(AtomicBool::new(false));

        #[cfg(not(target_family = "wasm"))]
        if !accessibility_force_disabled {
            let mut initial_root_node = accesskit::Node::new(accesskit::Role::Window);
            if let Some(title) = &initial_window_title {
                initial_root_node.set_label(title.to_string());
            }
            let initial_tree = accesskit::TreeUpdate {
                nodes: vec![(ROOT_NODE_ID, initial_root_node)],
                tree: Some(accesskit::Tree::new(ROOT_NODE_ID)),
                tree_id: accesskit::TreeId::ROOT,
                focus: ROOT_NODE_ID,
            };
            let (activation_sender, activation_receiver) = async_channel::unbounded::<()>();
            let (deactivation_sender, deactivation_receiver) = async_channel::unbounded::<()>();
            let (action_sender, action_receiver) =
                async_channel::unbounded::<accesskit::ActionRequest>();

            platform_window.a11y_init(crate::A11yCallbacks {
                activation: {
                    let active_flag = a11y_active_flag.clone();
                    Box::new(move || {
                        log::info!("Accessibility activated");
                        active_flag.store(true, SeqCst);
                        activation_sender.send_blocking(()).log_err();
                        Some(initial_tree.clone())
                    })
                },
                action: Box::new(move |request| {
                    action_sender.send_blocking(request).log_err();
                }),
                deactivation: {
                    let active_flag = a11y_active_flag.clone();
                    Box::new(move || {
                        log::info!("Accessibility deactivated");
                        active_flag.store(false, SeqCst);
                        deactivation_sender.send_blocking(()).log_err();
                    })
                },
            });

            // A11y can be activated at any time, and so we cannot compute a
            // correct `TreeUpdate` on-demand. When this happens, we return a
            // default empty `TreeUpdate`.
            //
            // So we force a new frame, which will then send a correct `TreeUpdate`.
            let mut async_cx = cx.to_async();
            cx.foreground_executor()
                .spawn(async move {
                    while activation_receiver.recv().await.is_ok() {
                        handle
                            .update(&mut async_cx, |_, window, _| window.refresh())
                            .log_err();
                    }
                })
                .detach();

            let mut async_cx = cx.to_async();
            cx.foreground_executor()
                .spawn(async move {
                    while deactivation_receiver.recv().await.is_ok() {
                        handle
                            .update(&mut async_cx, |_, window, _| window.refresh())
                            .log_err();
                    }
                })
                .detach();

            let mut async_cx = cx.to_async();
            cx.foreground_executor()
                .spawn(async move {
                    while let Ok(request) = action_receiver.recv().await {
                        handle
                            .update(&mut async_cx, |_, window, cx| {
                                window.handle_a11y_action(request, cx);
                            })
                            .log_err();
                    }
                })
                .detach();
        }

        platform_window.on_close(Box::new({
            let window_id = handle.window_id();
            let mut cx = cx.to_async();
            move || {
                let _ = handle.update(&mut cx, |_, window, _| window.remove_window());
                let _ = cx.update(|cx| {
                    SystemWindowTabController::remove_tab(cx, window_id);
                });
            }
        }));
        platform_window.on_request_frame(Box::new({
            let mut cx = cx.to_async();
            let invalidator = invalidator.clone();
            let active = active.clone();
            let needs_present = needs_present.clone();
            let next_frame_callbacks = next_frame_callbacks.clone();
            let input_rate_tracker = input_rate_tracker.clone();
            let mut deferred_force_render = false;
            move |request_frame_options| {
                #[cfg(feature = "profiler")]
                let _foreground_turn = profiler::journal::foreground_turn();
                // This must be checked before anything else: if this request
                // arrived re-entrantly while a draw is on this thread's stack
                // (e.g. via a nested message pump in the Windows window
                // procedure), drawing would nest draws, and even touching the
                // App would panic on its already-mutable borrow. Skip instead;
                // the platform leaves the window invalidated (or re-invalidates
                // it), so a fresh request arrives once the in-progress draw
                // unwinds. Remember force_render so the deferred frame still
                // bypasses the view cache.
                //
                // Returning here skips `complete_frame`, which on Wayland would
                // stall the window's frame callbacks (no `surface.commit()`) —
                // but calling it would hit the App borrow panic above, and this
                // branch is unreachable there in practice: only Windows pumps
                // platform events (and thus requests frames) mid-draw.
                if draw_in_progress() {
                    log::debug!("deferring re-entrant window draw request");
                    deferred_force_render |= request_frame_options.force_render;
                    return;
                }
                // Take the deferred flag first: `||` short-circuits, and leaving
                // the flag set when this request already forces a render would
                // force a second, redundant render on the next frame.
                let force_render =
                    mem::take(&mut deferred_force_render) || request_frame_options.force_render;

                let thermal_state = handle
                    .update(&mut cx, |_, _, cx| cx.thermal_state())
                    .log_err();

                // Throttle frame rate based on conditions:
                // - Thermal pressure (Serious/Critical): cap to ~60fps
                // - Inactive window (not focused): cap to ~30fps to save energy
                let min_frame_interval = if request_frame_options.require_presentation
                    || (!request_frame_options.force_render
                        && next_frame_callbacks.borrow().is_empty())
                {
                    None
                } else if !active.get() && !input_rate_tracker.borrow_mut().is_high_rate() {
                    inactive_frame_interval
                } else if let Some(ThermalState::Critical | ThermalState::Serious) = thermal_state {
                    Some(Duration::from_micros(16667))
                } else {
                    None
                };

                let now = Instant::now();
                if let Some(min_interval) = min_frame_interval {
                    if let Some(last_frame) = last_frame_time.get()
                        && now.duration_since(last_frame) < min_interval
                    {
                        // Don't lose a pending forced render to throttling.
                        deferred_force_render |= force_render;
                        // Deferred by throttling: ask demand-driven platforms to retry.
                        handle
                            .update(&mut cx, |_, window, _| {
                                window.platform_window.schedule_frame();
                            })
                            .log_err();
                        // The demand that entered this branch (a deferred forced
                        // render or pending next-frame callbacks) is still
                        // unserved; platforms that stop requesting frames for
                        // idle windows need a wakeup to deliver the retry.
                        invalidator.wake_platform();
                        return;
                    }
                }
                last_frame_time.set(Some(now));

                let pending_next_frame_callbacks = next_frame_callbacks.take();
                if !pending_next_frame_callbacks.is_empty() {
                    handle
                        .update(&mut cx, |_, window, cx| {
                            for callback in pending_next_frame_callbacks {
                                callback(window, cx);
                            }
                        })
                        .log_err();
                }

                // Keep presenting if input was recently arriving at a high rate (>= 60fps).
                // Once high-rate input is detected, we sustain presentation for 1 second
                // to prevent display underclocking during active input.
                let needs_present = request_frame_options.require_presentation
                    || needs_present.get()
                    || input_rate_tracker.borrow_mut().is_high_rate();

                if invalidator.is_dirty() || force_render {
                    measure("frame duration", || {
                        handle
                            .update(&mut cx, |_, window, cx| {
                                if force_render {
                                    // Bypass cached view reuse so we don't replay stale
                                    // atlas tile references after a GPU device recovery.
                                    window.refresh();
                                }
                                window.drawing_for_frame_request = true;
                                let arena_clear_needed = window.draw(cx);
                                crate::frame_kind::note_draw();
                                window.drawing_for_frame_request = false;
                                // A tick that patched nothing visible leaves the last picture
                                // as it is.
                                if window.needs_present.get() || request_frame_options.require_presentation {
                                    window.present();
                                }
                                arena_clear_needed.clear(cx);
                            })
                            .log_err();
                    })
                } else if needs_present {
                    handle
                        .update(&mut cx, |_, window, _| window.present())
                        .log_err();
                }

                handle
                    .update(&mut cx, |_, window, cx| {
                        if window.invalidator.is_dirty()
                            || !window.next_frame_callbacks.borrow().is_empty()
                        {
                            window.platform_window.schedule_frame();
                        }
                        window.arm_caret_blink(cx);
                    })
                    .log_err();

                // Platforms that stop requesting frames for idle windows only
                // deliver another request after a wakeup. If demand remains
                // after this frame (the window was re-invalidated mid-draw, or
                // animations scheduled next-frame callbacks), re-arm the frame
                // source explicitly.
                if invalidator.is_dirty() || !next_frame_callbacks.borrow().is_empty() {
                    invalidator.wake_platform();
                }
            }
        }));
        invalidator.set_platform_waker(platform_window.frame_waker());
        platform_window.on_resize(Box::new({
            let mut cx = cx.to_async();
            move |_, _| {
                handle
                    .update(&mut cx, |_, window, cx| window.bounds_changed(cx))
                    .log_err();
            }
        }));
        platform_window.on_moved(Box::new({
            let mut cx = cx.to_async();
            move || {
                handle
                    .update(&mut cx, |_, window, cx| window.bounds_changed(cx))
                    .log_err();
            }
        }));
        platform_window.on_appearance_changed(Box::new({
            let cx = cx.to_async();
            let foreground_executor = cx.foreground_executor().clone();
            move || {
                let mut cx = cx.clone();
                // Defer the update because changing the AppKit appearance may
                // synchronously invoke this callback while App is already borrowed.
                foreground_executor
                    .spawn(async move {
                        handle
                            .update(&mut cx, |_, window, cx| window.appearance_changed(cx))
                            .log_err();
                    })
                    .detach();
            }
        }));
        platform_window.on_button_layout_changed(Box::new({
            let mut cx = cx.to_async();
            move || {
                handle
                    .update(&mut cx, |_, window, cx| window.button_layout_changed(cx))
                    .log_err();
            }
        }));
        platform_window.on_active_status_change(Box::new({
            let mut cx = cx.to_async();
            move |active| {
                handle
                    .update(&mut cx, |_, window, cx| {
                        window.active_status_changed(active, cx)
                    })
                    .log_err();
            }
        }));
        platform_window.on_hover_status_change(Box::new({
            let mut cx = cx.to_async();
            move |active| {
                handle
                    .update(&mut cx, |_, window, _| {
                        window.hovered.set(active);
                        window.refresh();
                    })
                    .log_err();
            }
        }));
        platform_window.on_input({
            let mut cx = cx.to_async();
            Box::new(move |event| {
                handle
                    .update(&mut cx, |_, window, cx| window.dispatch_event(event, cx))
                    .log_err()
                    .unwrap_or(DispatchEventResult::default())
            })
        });
        platform_window.on_hit_test_window_control({
            let mut cx = cx.to_async();
            Box::new(move |position| {
                handle
                    .update(&mut cx, |_, window, _cx| {
                        // Only the rect-based DOM lookup needs this: hit testing already finds
                        // nothing for a pointer outside.
                        if window.dom_hit_testing && window.pointer_outside {
                            return None;
                        }
                        window.window_control_area_at(position)
                    })
                    .log_err()
                    .unwrap_or(None)
            })
        });
        platform_window.on_move_tab_to_new_window({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::move_tab_to_new_window(cx, handle.window_id());
                    })
                    .log_err();
            })
        });
        platform_window.on_merge_all_windows({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::merge_all_windows(cx, handle.window_id());
                    })
                    .log_err();
            })
        });
        platform_window.on_select_next_tab({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::select_next_tab(cx, handle.window_id());
                    })
                    .log_err();
            })
        });
        platform_window.on_select_previous_tab({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, _window, cx| {
                        SystemWindowTabController::select_previous_tab(cx, handle.window_id())
                    })
                    .log_err();
            })
        });
        platform_window.on_toggle_tab_bar({
            let mut cx = cx.to_async();
            Box::new(move || {
                handle
                    .update(&mut cx, |_, window, cx| {
                        if window.skips_tab_bar_state {
                            return;
                        }
                        let tab_bar_visible = window.platform_window.tab_bar_visible();
                        SystemWindowTabController::set_visible(cx, tab_bar_visible);
                    })
                    .log_err();
            })
        });

        if let Some(app_id) = app_id {
            platform_window.set_app_id(&app_id);
        }

        platform_window.map_window().unwrap();

        Ok(Window {
            handle,
            invalidator,
            removed: false,
            platform_window,
            display_id,
            is_resizable,
            is_minimizable,
            sprite_atlas,
            text_system,
            text_rendering_mode: cx.text_rendering_mode.clone(),
            rem_size: px(16.),
            rem_size_override_stack: SmallVec::new(),
            viewport_size: content_size,
            layout_engine: Some(TaffyLayoutEngine::new()),
            borrowed_layout_engine: None,
            root: None,
            element_id_stack: SmallVec::default(),
            layout_scope: 0,
            text_style_stack: Vec::new(),
            visibility: Visibility::Visible,
            rendered_entity_stack: Vec::new(),
            element_offset_stack: Vec::new(),
            origin_phase_stack: Vec::new(),
            root_seed: None,
            projection_scale: None,
            content_mask_stack: Vec::new(),
            transform_stack: Vec::new(),
            deferral_site: None,
            escapes_prepainted: 0,
            root_escape: None,
            root_escapes_prepainted: 0,
            exact_clips: None,
            positioned_frames: Vec::new(),
            lifts_open: 0,
            paint_cut: None,
            #[cfg(any(test, feature = "test-support"))]
            effect_groups_forced: false,
            lift_lists: Vec::new(),
            lift_paints: Vec::new(),
            element_opacity: 1.0,
            requested_autoscroll: None,
            rendered_frame: Frame::new(DispatchTree::new(cx.keymap.clone(), cx.actions.clone())),
            next_frame: Frame::new(DispatchTree::new(cx.keymap.clone(), cx.actions.clone())),
            composition: Default::default(),
            element_states: FxHashMap::default(),
            next_frame_callbacks,
            next_hitbox_id: HitboxId(0),
            next_tooltip_id: TooltipId::default(),
            tooltip_bounds: None,
            dirty_views: FxHashSet::default(),
            focus_listeners: SubscriberSet::new(),
            focus_lost_listeners: SubscriberSet::new(),
            focus_lost_path: SmallVec::new(),
            default_prevented: true,
            drag_operation: None,
            mouse_position,
            mouse_hit_test: HitTest::default(),
            pressed_mouse_buttons: SmallVec::new(),
            press_began_in_drag_area: false,
            dom_hit_testing: false,
            skips_tab_bar_state,
            hitbox_parent_stack: Vec::new(),
            pointer_outside: false,
            modifiers,
            capslock,
            scale_factor,
            bounds_observers: SubscriberSet::new(),
            appearance,
            appearance_observers: SubscriberSet::new(),
            pointer_locked: false,
            pointer_lock_observers: SubscriberSet::new(),
            button_layout_observers: SubscriberSet::new(),
            active,
            focus_emulation: false,
            hovered,
            needs_present,
            drawing_for_frame_request: false,
            input_rate_tracker,
            #[cfg(feature = "profiler")]
            window_profiler: profiler::WindowProfiler::new(handle.window_id())?,
            last_input_modality: InputModality::Mouse,
            keyboard_modality_mouse_origin: mouse_position,
            refreshing: false,
            dispatch_depth: Rc::new(Cell::new(0)),
            dispatch_serial: 0,
            measured_at: None,
            commit_survey: None,
            frame_steps: None,
            measuring: false,
            layout_only: false,
            layout_passes: 0,
            nested_box_changes: 0,
            culling: false,
            cull_root_next: false,
            every_glyph_painted: 0,
            culled_subtrees: 0,
            max_draw_passes: 1,
            draw_pass: 0,
            redraw_before_present: false,
            redraw_unsettled: false,
            activation_observers: SubscriberSet::new(),
            focus: None,
            focus_enabled: true,
            focus_generation: 0,
            pending_input: None,
            pending_modifier: ModifierState::default(),
            pending_input_observers: SubscriberSet::new(),
            prompt: None,
            client_inset: None,
            image_cache_stack: Vec::new(),
            captured_hitbox: None,
            captured_identity: None,
            #[cfg(any(feature = "inspector", debug_assertions))]
            inspector: None,
            #[cfg(feature = "profiler")]
            debug_frame_overlay: crate::debug_overlay::DebugFrameOverlay::new(),
            a11y: A11y::new(
                a11y_active_flag,
                accessibility_force_disabled,
                initial_window_title,
            ),
            retained: RetainedWindow::default(),
            patch: PatchWindow::default(),
            damage: damage::DamageLedger::new(),
            caret: caret::CaretPresenter::new(cx.background_executor().clone()),
            scroll_patch: ScrollPatchWindow::default(),
        })
    }

    pub(crate) fn new_focus_listener(
        &self,
        value: AnyWindowFocusListener,
    ) -> (Subscription, impl FnOnce() + use<>) {
        self.focus_listeners.insert((), value)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[expect(missing_docs)]
pub struct DispatchEventResult {
    pub propagate: bool,
    pub default_prevented: bool,
    /// What the window picked for the files being dragged over it, if a handler picked one.
    /// A platform that can tell the drag source answers with it.
    pub drag_operation: Option<DragOperation>,
}

/// How far, in logical pixels, a point may lie outside a mask and still count as inside it when
/// [`ContentMask::intersection_is_exact`] tests whether one mask's corner fits inside another.
const EXACT_TOLERANCE: f32 = 0.01;

/// How far, in device pixels, a translation may be from a whole number of them and still be one
/// that only moves what is painted: the matrices that make it are `f32` products, whose noise
/// grows with the position of the element.
const WHOLE_DEVICE_PIXEL_TOLERANCE: f32 = 0.01;

/// The points between the two ends of a corner's arc that [`ContentMask::intersection_is_exact`]
/// tests.
const EXACT_ARC_SAMPLES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransformKind {
    /// Only moves, by a whole number of device pixels: painted content is placed, not transformed.
    Translation,
    /// Everything else, a translation by a fraction of a device pixel included: Chrome draws a box
    /// moved by one with antialiased edges and text on a subpixel position, which the primitives
    /// do through the matrix.
    General,
}

/// One [`Window::with_transform`], with everything the painters need of it.
#[derive(Clone, Debug)]
struct AmbientTransform {
    /// From the local space to the window, in logical pixels, the transforms inside each other
    /// multiplied out.
    matrix: TransformationMatrix,
    kind: TransformKind,
    /// The translation of a `Translation`, whole device pixels, in logical pixels.
    offset: Point<Pixels>,
    /// `offset` in device pixels.
    device_offset: Point<ScaledPixels>,
    /// The clip in the local space of a `General` transform, in logical pixels.
    local_clip: Option<ContentMask<Pixels>>,
    /// What a hitbox or mouse listener registered inside the transform keeps of it.
    space: Rc<HitSpace>,
    /// Whether this transform or one around it is animating: text inside is rasterized at a
    /// scale kept across the animation and drawn through the matrix, as a compositor keeps the
    /// raster scale of an animating layer, and not rasterized through every matrix of the run.
    animating: bool,
    /// From the space the 3D rendering context this transform is in starts in (the space of the
    /// parent of the context's root) to the window: the flat transforms around the context
    /// multiplied out. For a transform not in a 3D context, it is the transform around it.
    outer: TransformationMatrix,
    /// From the local space to the space `outer` takes, the 4x4 transforms of the 3D rendering context
    /// multiplied out: `matrix` is `outer` after the flattening of this.
    accumulated: Matrix3d,
    /// The element's children are planes of its 3D rendering context (`transform-style: preserve-3d`).
    preserve_3d: bool,
    /// The perspective the element puts in front of the transform of each child.
    child_perspective: Option<Matrix3d>,
    /// Nothing inside is drawn or hit: this transform or one around it has `backface-visibility: hidden`
    /// and faces away from the viewer. The window mask is empty inside, which does it.
    hidden: bool,
}

impl AmbientTransform {
    fn bounds_in_window(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        match self.kind {
            TransformKind::Translation => Bounds::new(bounds.origin + self.offset, bounds.size),
            TransformKind::General => self.matrix.bounding_box(bounds),
        }
    }
}

/// See [`Window::outset_space`].
pub(crate) struct OutsetSpace {
    stretch: f32,
    /// From the own space of the node to the space around it, when it has a transform of its own.
    own: Option<TransformationMatrix>,
}

impl OutsetSpace {
    /// The box of the node in the space around it, where its transform of its own puts it.
    pub(crate) fn own_box(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        match &self.own {
            Some(own) => own.bounding_box(bounds),
            None => bounds,
        }
    }

    /// `bounds` (in the window) grown by `outset`, in the own space of the node, by as far as that
    /// reaches there, and by `slack`.
    pub(crate) fn inflate(&self, bounds: Bounds<Pixels>, outset: Edges<Pixels>, slack: Pixels) -> Bounds<Pixels> {
        Bounds::from_corners(
            point(
                bounds.origin.x - outset.left * self.stretch - slack,
                bounds.origin.y - outset.top * self.stretch - slack,
            ),
            point(
                bounds.right() + outset.right * self.stretch + slack,
                bounds.bottom() + outset.bottom * self.stretch + slack,
            ),
        )
    }
}

/// See [`Window::enter_space`].
struct Entered {
    outer: TransformationMatrix,
    accumulated: Matrix3d,
    /// From the local space to the window.
    matrix: TransformationMatrix,
    /// From the local space to the space around it, when the element is flattened onto it: `None`
    /// for a plane of the parent's 3D rendering context, which is somewhere else in space.
    step: Option<TransformationMatrix>,
    hidden: bool,
}

/// How a point maps between the window and the local space of a hitbox or mouse listener that
/// was registered inside a transform. A translation maps by the rounded offset that painted
/// content is placed by, so that the pointer hits what is on screen.
#[derive(Clone, Debug)]
pub(crate) struct HitSpace {
    to_window: TransformationMatrix,
    /// `None` when the transform flattens the plane: nothing inside it can be hit.
    to_local: Option<TransformationMatrix>,
}

impl HitSpace {
    fn new(to_window: TransformationMatrix) -> Self {
        Self {
            to_window,
            to_local: to_window.inverse(),
        }
    }

    /// Whether it only moves, so that a subtree moved by `delta` in the window is moved by
    /// `delta` in the local space as well.
    fn is_translation(&self) -> bool {
        self.to_window.is_translation()
    }

    /// The space after everything in it was moved by `delta` in the window.
    fn moved(&self, delta: Point<Pixels>) -> HitSpace {
        HitSpace::new(self.to_window.moved_by([delta.x.0, delta.y.0]))
    }
}

/// `position` after `matrix`, or `None` when the matrix puts it at the horizon or behind the
/// eye: a point there is on nothing the plane shows.
fn map_point(matrix: &TransformationMatrix, position: Point<Pixels>) -> Option<Point<Pixels>> {
    let mapped = matrix.project(position.x.0, position.y.0)?;
    Some(point(px(mapped[0]), px(mapped[1])))
}

/// What a recording reads of the transform around it: what the primitives and hitboxes of the
/// subtree are drawn and hit through.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AmbientKey {
    matrix: TransformationMatrix,
    kind: TransformKind,
    local_clip: Option<ContentMask<Pixels>>,
    animating: bool,
    // What a transform inside this one is composed with: two ambients with the same matrix put a
    // child with a 3D transform in different places when one is in a 3D context and the other is not.
    outer: TransformationMatrix,
    accumulated: Matrix3d,
    preserve_3d: bool,
    child_perspective: Option<Matrix3d>,
    hidden: bool,
}

impl AmbientKey {
    /// Whether painting through it needs more than moving by whole device pixels.
    pub(crate) fn is_general(&self) -> bool {
        self.kind == TransformKind::General
    }
}

/// What a primitive takes from the ambient transform.
struct Placement {
    /// Added to the snapped bounds, in device pixels.
    offset: Point<ScaledPixels>,
    transformation: TransformationMatrix,
    local_clip: ContentMask<ScaledPixels>,
    /// Whether the transform is a general one, which the primitives carry as a matrix.
    general: bool,
    /// The ambient matrix in logical pixels, with no translation rounded: where a glyph's origin
    /// is in the window under a general transform.
    logical: TransformationMatrix,
    /// See [`Window::with_transform_animating`]; only ever set for a general transform.
    animating: bool,
}

/// What [`Window::surface_placement`] decides for a surface.
pub(crate) struct SurfacePlacement {
    pub(crate) bounds: Bounds<ScaledPixels>,
    pub(crate) transformation: TransformationMatrix,
    pub(crate) local_clip: ContentMask<ScaledPixels>,
}

/// A clip a sprite is given, in the space it is clipped in.
pub(crate) enum SpriteClip {
    /// The content mask of the window, as it is under any transform.
    Window(ContentMask<ScaledPixels>),
    /// A rectangle in the local space of what is being painted, as the clip of a mask layer is.
    Local(ContentMask<ScaledPixels>),
}

impl Placement {
    fn shift(&self, bounds: Bounds<ScaledPixels>) -> Bounds<ScaledPixels> {
        Bounds {
            origin: bounds.origin + self.offset,
            size: bounds.size,
        }
    }

    /// The matrix from the local space to the window with the rounded translation in it, for a
    /// primitive that can't just have its bounds moved.
    fn matrix(&self) -> TransformationMatrix {
        self.transformation.moved_by([self.offset.x.0, self.offset.y.0])
    }

    /// The local clip of a primitive whose own space is `own` inside the space the clip is in.
    fn local_clip_through(&self, own: &TransformationMatrix) -> ContentMask<ScaledPixels> {
        if *own == TransformationMatrix::unit() || self.local_clip == ContentMask::unbounded() {
            return self.local_clip;
        }
        match own.inverse() {
            Some(inverse) => self.local_clip.mapped_loosely(&inverse),
            None => ContentMask::unbounded(),
        }
    }
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            offset: Point::default(),
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            general: false,
            logical: TransformationMatrix::unit(),
            animating: false,
        }
    }
}

/// The longest side, in device pixels, of a glyph that is rasterized through a transform or at a
/// raster scale: a glyph that would be larger is rasterized smaller and drawn through the matrix.
const MAX_TRANSFORMED_GLYPH: f32 = 1024.;

/// The scale an animating transform's text is rasterized at, relative to the window's: `scale`
/// (how many pixels a unit of length covers after the matrix) rounded up to the next power of
/// the square root of two within [1/4, 8], so that an animation re-rasters a glyph a few times
/// and each raster is at least as detailed as it is drawn.
pub(crate) fn animating_raster_scale(scale: f32) -> f32 {
    if !scale.is_finite() || scale <= 0. {
        return 1.;
    }
    // The few thousandths keep a scale of exactly a power from rounding up a step.
    let steps = (scale.log2() * 2. - 1e-3).ceil();
    2f32.powf(steps / 2.).clamp(0.25, 8.)
}

/// How a glyph reaches the pixels of the window, see [`Window::glyph_drawing`].
struct GlyphDrawing {
    /// What the glyph is rasterized through, on top of `raster_scale`.
    transform: GlyphTransform,
    /// The scale factor the glyph is rasterized at: the window's, or more when the glyph is drawn
    /// through a matrix that animates.
    raster_scale: f32,
    /// How many times larger than the window's pixels the raster of a glyph drawn through a matrix
    /// that animates (or has perspective) is: `raster_scale` is the window's times this, which is
    /// 1 for every other glyph.
    bucket: f32,
    /// The whole pixel of the raster the glyph's origin is in, and the subpixel variant it is at.
    integer_origin: Point<ScaledPixels>,
    subpixel_variant: Point<u8>,
    /// How big a pixel of the raster is in the space of the sprite: 1 but for text that is
    /// rasterized larger than it is drawn.
    tile_scale: f32,
    /// The sprite's matrix and the one its fragments find their local clip through, see
    /// [`MonochromeSprite::clip_transformation`].
    transformation: TransformationMatrix,
    clip_transformation: TransformationMatrix,
}

impl GlyphDrawing {
    /// The origin of the sprite and the most it can cover, in the space of the sprite: the raster
    /// bounds of the glyph, and the pixel the rasterizer adds to its tile at a subpixel position.
    fn sprite_bounds(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Bounds<ScaledPixels> {
        let padding = |variant: u8| DevicePixels(i32::from(variant > 0));
        let origin = self.integer_origin + raster_bounds.origin.map(Into::into);
        let extent: Size<ScaledPixels> = size(
            raster_bounds.size.width + padding(params.subpixel_variant.x),
            raster_bounds.size.height + padding(params.subpixel_variant.y),
        )
        .map(Into::into);
        Bounds {
            origin: point(ScaledPixels(origin.x.0 * self.tile_scale), ScaledPixels(origin.y.0 * self.tile_scale)),
            size: size(
                ScaledPixels(extent.width.0 * self.tile_scale),
                ScaledPixels(extent.height.0 * self.tile_scale),
            ),
        }
    }
}

/// Indicates which region of the window is visible. Content falling outside of this mask will not be
/// rendered. The mask is a rectangle whose corners may be rounded, which is how `overflow: hidden`
/// clips to a rounded padding box.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ContentMask<P: Clone + Debug + Default + PartialEq> {
    /// The bounds
    pub bounds: Bounds<P>,
    /// The horizontal radii of the rounded corners of `bounds`. All zero for a plain rectangle.
    pub corner_radii: Corners<P>,
    /// The vertical radii of the rounded corners; zero for the same as `corner_radii`.
    pub corner_radii_y: Corners<P>,
}

impl ContentMask<Pixels> {
    /// A rectangular mask with square corners.
    pub fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        ContentMask {
            bounds,
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        }
    }

    /// A mask of `bounds` with its corners rounded by `radii`, which must already fit it.
    pub fn rounded(bounds: Bounds<Pixels>, radii: CornerRadii<Pixels>) -> Self {
        ContentMask {
            bounds,
            corner_radii: radii.x,
            corner_radii_y: radii.y,
        }
    }

    /// The mask moved by `delta`.
    pub(crate) fn translated(&self, delta: Point<Pixels>) -> Self {
        ContentMask {
            bounds: Bounds::new(self.bounds.origin + delta, self.bounds.size),
            ..*self
        }
    }

    /// The radii of the rounded corners.
    pub fn radii(&self) -> CornerRadii<Pixels> {
        CornerRadii {
            x: self.corner_radii,
            y: self.corner_radii_y,
        }
    }

    /// Scale the content mask's pixel units by the given scaling factor.
    pub fn scale(&self, factor: f32) -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: self.bounds.scale(factor),
            corner_radii: self.corner_radii.scale(factor),
            corner_radii_y: self.corner_radii_y.scale(factor),
        }
    }

    /// Whether the point is inside the mask, rounded corners included.
    pub fn contains(&self, position: &Point<Pixels>) -> bool {
        point_in_rounded_rect(*position, self.bounds, self.fitted_radii())
    }

    fn fitted_radii(&self) -> CornerRadii<Pixels> {
        CornerRadii::new(self.corner_radii, self.corner_radii_y, self.bounds.size)
    }

    pub(crate) fn is_rounded(&self) -> bool {
        let radii = &self.corner_radii;
        [radii.top_left, radii.top_right, radii.bottom_right, radii.bottom_left]
            .iter()
            .any(|radius| radius.0 > 0.)
    }

    /// Whether `bounds` is clear of every rounded corner of the mask: it overlaps none of the
    /// squares, one at each corner with a radius, that the corner's arc is cut out of. A box that
    /// is clear is cut by straight edges only, whatever the radii say, so that painting under
    /// this mask and under its bounds alone make the same pixels of it.
    ///
    /// The squares are the shader's, not the fitted radii of [`Self::contains`]: it reads the raw
    /// radii of the quadrant a point is in, so a corner reaches at most to the middle of the mask
    /// on each axis, however large its radius.
    pub(crate) fn is_clear_of_rounded_corners(&self, bounds: Bounds<Pixels>) -> bool {
        let frame = self.bounds;
        let half = Size::new(frame.size.width / 2., frame.size.height / 2.);
        let radii_y = self.corner_radii_y;
        // `(horizontal, vertical)` of the corner as the shader reads it, within its quadrant.
        let reach = |anchor: Anchor| {
            let horizontal = self.corner_radii.corner(anchor);
            if horizontal.0 <= 0. {
                return (Pixels::ZERO, Pixels::ZERO);
            }
            let vertical = radii_y.corner(anchor);
            let vertical = if vertical.0 <= 0. { horizontal } else { vertical };
            (horizontal.min(half.width), vertical.min(half.height))
        };
        [Anchor::TopLeft, Anchor::TopRight, Anchor::BottomRight, Anchor::BottomLeft]
            .into_iter()
            .all(|anchor| {
                let (width, height) = reach(anchor);
                if width.0 <= 0. || height.0 <= 0. {
                    return true;
                }
                let corner = frame.corner(anchor);
                let left = if matches!(anchor, Anchor::TopLeft | Anchor::BottomLeft) { corner.x } else { corner.x - width };
                let top = if matches!(anchor, Anchor::TopLeft | Anchor::TopRight) { corner.y } else { corner.y - height };
                bounds.right() <= left || bounds.left() >= left + width || bounds.bottom() <= top || bounds.top() >= top + height
            })
    }

    /// Whether `position` is inside the mask grown by [`EXACT_TOLERANCE`], so that a point
    /// computed to lie on the mask's edge counts as inside it. Growing the bounds and every
    /// round corner's radii by the same amount grows the whole shape by that much.
    fn contains_within_tolerance(&self, position: Point<Pixels>) -> bool {
        let radii = self.fitted_radii();
        let grow = |radius: &Pixels| {
            if radius.0 > 0. {
                Pixels(radius.0 + EXACT_TOLERANCE)
            } else {
                *radius
            }
        };
        point_in_rounded_rect(
            position,
            self.bounds.dilate(Pixels(EXACT_TOLERANCE)),
            CornerRadii {
                x: radii.x.map(grow),
                y: radii.y.map(grow),
            },
        )
    }

    /// The horizontal and vertical radius of the corner at `anchor` as it is drawn, both zero when
    /// the corner is square.
    fn ellipse_at(&self, anchor: Anchor) -> (f32, f32) {
        let radii = self.fitted_radii();
        (radii.x.corner(anchor).0, radii.explicit_y().corner(anchor).0)
    }

    /// Whether `self` lies within `outer` and clear of the corner boxes that `outer` rounds, so
    /// that `outer` is a plain rectangle wherever `self` is.
    fn is_within_the_straight_part_of(&self, outer: &Self) -> bool {
        let inner = self.bounds;
        let frame = outer.bounds;
        if inner.origin.x < frame.origin.x
            || inner.origin.y < frame.origin.y
            || inner.right() > frame.right()
            || inner.bottom() > frame.bottom()
        {
            return false;
        }
        let radii = outer.fitted_radii();
        let radii_y = radii.explicit_y();
        [
            (radii.x.top_left, radii_y.top_left, false, false),
            (radii.x.top_right, radii_y.top_right, true, false),
            (radii.x.bottom_right, radii_y.bottom_right, true, true),
            (radii.x.bottom_left, radii_y.bottom_left, false, true),
        ]
        .into_iter()
        .all(|(radius_x, radius_y, right, bottom)| {
            // The corner box is the rectangle from the corner to where the arc meets the edges.
            let clear_x = if right {
                inner.origin.x >= frame.right() - radius_x
            } else {
                inner.right() <= frame.origin.x + radius_x
            };
            let clear_y = if bottom {
                inner.origin.y >= frame.bottom() - radius_y
            } else {
                inner.bottom() <= frame.origin.y + radius_y
            };
            radius_x.0 <= 0. || clear_x || clear_y
        })
    }

    /// Whether every point of the corner at `anchor`, a round arc or a square point, is inside
    /// `other`, checked at the arc's two ends and [`EXACT_ARC_SAMPLES`] points between them.
    fn corner_is_inside(&self, anchor: Anchor, other: &Self) -> bool {
        let corner = self.bounds.corner(anchor);
        let (radius_x, radius_y) = self.ellipse_at(anchor);
        if radius_x <= 0. {
            return other.contains_within_tolerance(corner);
        }
        // The direction from the corner towards the inside of the mask on each axis.
        let (toward_x, toward_y) = match anchor {
            Anchor::TopLeft => (1., 1.),
            Anchor::TopRight => (-1., 1.),
            Anchor::BottomRight => (-1., -1.),
            _ => (1., -1.),
        };
        let centre = point(
            corner.x.0 + toward_x * radius_x,
            corner.y.0 + toward_y * radius_y,
        );
        (0..=EXACT_ARC_SAMPLES).all(|step| {
            let angle = std::f32::consts::FRAC_PI_2 * step as f32 / EXACT_ARC_SAMPLES as f32;
            other.contains_within_tolerance(point(
                Pixels(centre.x - toward_x * radius_x * angle.cos()),
                Pixels(centre.y - toward_y * radius_y * angle.sin()),
            ))
        })
    }

    /// Whether [`ContentMask::intersect`] of the two masks is their true intersection, so that
    /// painting under it clips exactly like painting under both masks.
    ///
    /// Judged per corner of the intersection's bounds. Where both masks have their corner, the
    /// result keeps the larger radii, which is the intersection only when one mask's radii are at
    /// least the other's on both axes. Where one mask has its corner, the result keeps its arc,
    /// which is the intersection only when that arc lies inside the other mask. Where neither
    /// does, the result is square, which is the intersection only when that point lies inside both.
    ///
    /// An arc is sampled rather than solved for, so a sliver of the other mask's edge that crosses
    /// it between two samples (a few hundredths of a percent of the radius) goes unnoticed, and a
    /// point within [`EXACT_TOLERANCE`] of an edge counts as inside it.
    pub fn intersection_is_exact(&self, other: &Self) -> bool {
        if !self.is_rounded() && !other.is_rounded() {
            return true;
        }
        // A mask that sits inside the other without touching a rounded corner of it, the usual
        // nesting, is cut by nothing but straight edges.
        if self.is_within_the_straight_part_of(other) || other.is_within_the_straight_part_of(self)
        {
            return true;
        }
        let bounds = self.bounds.intersect(&other.bounds);
        if bounds.is_empty() {
            return true;
        }
        [
            Anchor::TopLeft,
            Anchor::TopRight,
            Anchor::BottomRight,
            Anchor::BottomLeft,
        ]
        .into_iter()
        .all(|anchor| {
            let corner = bounds.corner(anchor);
            match (
                self.bounds.corner(anchor) == corner,
                other.bounds.corner(anchor) == corner,
            ) {
                (true, true) => {
                    let own = self.ellipse_at(anchor);
                    let theirs = other.ellipse_at(anchor);
                    (own.0 >= theirs.0 && own.1 >= theirs.1)
                        || (theirs.0 >= own.0 && theirs.1 >= own.1)
                }
                (true, false) => self.corner_is_inside(anchor, other),
                (false, true) => other.corner_is_inside(anchor, self),
                (false, false) => {
                    self.contains_within_tolerance(corner) && other.contains_within_tolerance(corner)
                }
            }
        })
    }

    /// Intersect the content mask with the given content mask.
    ///
    /// The bounds are the rectangle intersection. A corner of the result keeps the radii of
    /// whichever input has a corner at the same point (the larger ones if both do), and is square
    /// otherwise. That is exact when masks are nested, the usual case, where a child's rounded
    /// corner lies inside its parent's. It is approximate when one mask's straight edge cuts
    /// through the other's rounded corner: the cut corner comes out square instead of keeping the
    /// arc's remaining part. [`ContentMask::intersection_is_exact`] tells which it is, and
    /// [`Window::with_exact_content_mask`] paints the inexact case through a group.
    pub fn intersect(&self, other: &Self) -> Self {
        let bounds = self.bounds.intersect(&other.bounds);
        // The horizontal and vertical radius of a corner, `None` unless the mask has the corner
        // where the result has it. A result that shows nothing has no corners, wherever the
        // empty intersection lies: cutting a mask in two steps leaves it somewhere else than
        // cutting it in one.
        let radius = |mask: &Self, anchor: Anchor| {
            (!bounds.is_empty() && mask.bounds.corner(anchor) == bounds.corner(anchor)).then(|| {
                let horizontal = mask.corner_radii.corner(anchor);
                let vertical = mask.corner_radii_y.corner(anchor);
                (horizontal, if vertical == Pixels::ZERO { horizontal } else { vertical })
            })
        };
        let merged = |anchor: Anchor| match (radius(self, anchor), radius(other, anchor)) {
            (Some(own), Some(theirs)) => (own.0.max(theirs.0), own.1.max(theirs.1)),
            (Some(radii), None) | (None, Some(radii)) => radii,
            (None, None) => (Pixels::ZERO, Pixels::ZERO),
        };
        let top_left = merged(Anchor::TopLeft);
        let top_right = merged(Anchor::TopRight);
        let bottom_right = merged(Anchor::BottomRight);
        let bottom_left = merged(Anchor::BottomLeft);
        ContentMask {
            bounds,
            corner_radii: Corners {
                top_left: top_left.0,
                top_right: top_right.0,
                bottom_right: bottom_right.0,
                bottom_left: bottom_left.0,
            },
            corner_radii_y: Corners {
                top_left: top_left.1,
                top_right: top_right.1,
                bottom_right: bottom_right.1,
                bottom_left: bottom_left.1,
            },
        }
    }
}

impl Window {
    fn mark_view_dirty(&mut self, view_id: EntityId) {
        // Mark ancestor views as dirty. If already in the `dirty_views` set, then all its ancestors
        // should already be dirty.
        for view_id in self
            .rendered_frame
            .dispatch_tree
            .view_path_reversed(view_id)
        {
            if !self.dirty_views.insert(view_id) {
                break;
            }
        }
    }

    /// Registers a callback to be invoked when the window appearance changes.
    pub fn observe_window_appearance(
        &self,
        mut callback: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        let (subscription, activate) = self.appearance_observers.insert(
            (),
            Box::new(move |window, cx| {
                callback(window, cx);
                true
            }),
        );
        activate();
        subscription
    }

    /// Registers a callback to be invoked when the window button layout changes.
    pub fn observe_button_layout_changed(
        &self,
        mut callback: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        let (subscription, activate) = self.button_layout_observers.insert(
            (),
            Box::new(move |window, cx| {
                callback(window, cx);
                true
            }),
        );
        activate();
        subscription
    }

    /// Replaces the root entity of the window with a new one.
    pub fn replace_root<E>(
        &mut self,
        cx: &mut App,
        build_view: impl FnOnce(&mut Window, &mut Context<E>) -> E,
    ) -> Entity<E>
    where
        E: 'static + Render,
    {
        let view = cx.new(|cx| build_view(self, cx));
        self.root = Some(view.clone().into());
        self.refresh();
        view
    }

    /// Returns the root entity of the window, if it has one.
    pub fn root<E>(&self) -> Option<Option<Entity<E>>>
    where
        E: 'static + Render,
    {
        self.root
            .as_ref()
            .map(|view| view.clone().downcast::<E>().ok())
    }

    /// Obtain a handle to the window that belongs to this context.
    pub fn window_handle(&self) -> AnyWindowHandle {
        self.handle
    }

    /// Mark the window as dirty, scheduling it to be redrawn on the next frame.
    pub fn refresh(&mut self) {
        if self.invalidator.not_drawing() {
            self.refreshing = true;
            self.retained.refresh_epoch += 1;
            self.invalidator.set_dirty(true);
        }
    }

    /// Lets one [`Window::draw`] build the frame up to `passes` times before presenting, for a
    /// tree whose content depends on the layout it produces (a container query). 1, the default,
    /// builds once and makes [`Window::request_redraw_before_present`] a request for a following
    /// frame.
    ///
    /// More than 1 turns the view cache off for the window: a pass that is thrown away must not
    /// have taken the cached prepaint and paint of a view out of the frame it replaces.
    pub fn set_max_draw_passes(&mut self, passes: usize) {
        self.max_draw_passes = passes.max(1);
    }

    /// Asks for the frame being built to be built again before anything is presented, because
    /// what it was built from no longer matches what layout produced. Call it while the frame is
    /// built, laid out or prepainted (an element's prepaint listener, a view's `render`).
    ///
    /// The pass is abandoned as soon as layout and prepaint are over, or as soon as the root has
    /// requested its layout when the request came from `render`: it paints nothing, its
    /// hitboxes, listeners, a11y updates and scene are dropped, and `render` runs again. Nothing
    /// is presented from an abandoned pass. After [`Window::set_max_draw_passes`] passes the last
    /// one is painted and presented anyway, and the window draws once more.
    ///
    /// Everything that paint reports is therefore reported by the presented pass only. What
    /// `render` and prepaint publish outside the frame is published by every pass, so it has to
    /// be idempotent.
    pub fn request_redraw_before_present(&mut self) {
        self.retained.redraw_requests = self.retained.redraw_requests.wrapping_add(1);
        self.redraw_before_present = true;
    }

    /// The pass the frame is being built in, counted from 1, or 0 outside a draw. A request made
    /// in the last pass the window allows is not honoured before present.
    pub fn draw_pass(&self) -> usize {
        self.draw_pass
    }

    /// Close this window.
    pub fn remove_window(&mut self) {
        self.removed = true;
    }

    /// Obtain the currently focused [`FocusHandle`]. If no elements are focused, returns `None`.
    pub fn focused(&self, cx: &App) -> Option<FocusHandle> {
        self.focus
            .and_then(|id| FocusHandle::for_id(id, &cx.focus_handles))
    }

    /// While focus-lost listeners are being dispatched, returns the closest ancestor of the
    /// previously focused element that can still receive focus, making it a suitable target
    /// for focus restoration. Returns `None` at all other times, or when no such ancestor exists.
    pub fn focus_lost_restore_target(&self, cx: &App) -> Option<FocusHandle> {
        let (_leaf, ancestors) = self.focus_lost_path.split_last()?;
        ancestors.iter().rev().find_map(|id| {
            self.rendered_frame.dispatch_tree.focusable_node_id(*id)?;
            FocusHandle::for_id(*id, &cx.focus_handles)
        })
    }

    /// Move focus to the element associated with the given [`FocusHandle`].
    pub fn focus(&mut self, handle: &FocusHandle, cx: &mut App) {
        if !self.focus_enabled || self.focus == Some(handle.id) {
            return;
        }

        self.focus = Some(handle.id);
        self.focus_generation = self.focus_generation.wrapping_add(1);
        self.clear_pending_keystrokes();

        // Avoid re-entrant entity updates by deferring observer notifications to the end of the
        // current effect cycle, and only for this window.
        let window_handle = self.handle;
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    window.pending_input_changed(cx);
                })
                .ok();
        });

        self.refresh();
    }

    /// Requests platform text input for the element handling the current gesture.
    pub fn request_text_input(&self) {
        self.platform_window.request_text_input();
    }

    /// Remove focus from all elements within this context's window.
    pub fn blur(&mut self) {
        if !self.focus_enabled {
            return;
        }

        if self.focus.is_some() {
            self.focus_generation = self.focus_generation.wrapping_add(1);
        }
        self.focus = None;
        self.refresh();
    }

    /// Blur the window and don't allow anything in it to be focused again.
    pub fn disable_focus(&mut self) {
        self.blur();
        self.focus_enabled = false;
    }

    /// Move focus to next tab stop.
    pub fn focus_next(&mut self, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        if let Some(handle) = self.rendered_frame.tab_stops.next(self.focus.as_ref()) {
            self.focus(&handle, cx)
        }
    }

    /// The tab stop [`Self::focus_next`] would move to, without moving.
    pub fn next_tab_stop(&self) -> Option<FocusHandle> {
        if !self.focus_enabled {
            return None;
        }
        self.rendered_frame.tab_stops.next(self.focus.as_ref())
    }

    /// The tab stop [`Self::focus_prev`] would move to, without moving.
    pub fn prev_tab_stop(&self) -> Option<FocusHandle> {
        if !self.focus_enabled {
            return None;
        }
        self.rendered_frame.tab_stops.prev(self.focus.as_ref())
    }

    /// Move focus to previous tab stop.
    pub fn focus_prev(&mut self, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        if let Some(handle) = self.rendered_frame.tab_stops.prev(self.focus.as_ref()) {
            self.focus(&handle, cx)
        }
    }

    /// Move focus to the next painted tab stop accepted by `allowed`.
    /// Wraps inside that set. Hidden or unpainted handles are already absent
    /// from the rendered tab map.
    pub fn focus_next_among(&mut self, allowed: impl FnMut(&FocusId) -> bool, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }
        if let Some(handle) = self
            .rendered_frame
            .tab_stops
            .next_among(self.focus.as_ref(), allowed)
        {
            self.focus(&handle, cx)
        }
    }

    /// Move focus to the previous painted tab stop accepted by `allowed`.
    pub fn focus_prev_among(&mut self, allowed: impl FnMut(&FocusId) -> bool, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }
        if let Some(handle) = self
            .rendered_frame
            .tab_stops
            .prev_among(self.focus.as_ref(), allowed)
        {
            self.focus(&handle, cx)
        }
    }

    /// Accessor for the text system.
    pub fn text_system(&self) -> &Arc<WindowTextSystem> {
        &self.text_system
    }

    /// The current text style. Which is composed of all the style refinements provided to `with_text_style`.
    pub fn text_style(&self) -> TextStyle {
        let mut style = TextStyle::default();
        for refinement in &self.text_style_stack {
            style.refine_nested(refinement);
        }
        style
    }

    /// Check if the platform window is maximized.
    ///
    /// On some platforms (namely Windows) this is different than the bounds being the size of the display
    pub fn is_maximized(&self) -> bool {
        self.platform_window.is_maximized()
    }

    /// request a certain window decoration (Wayland)
    pub fn request_decorations(&self, decorations: WindowDecorations) {
        self.platform_window.request_decorations(decorations);
    }

    /// Set the exclusive zone for a layer-shell surface: how much screen space it
    /// reserves so other surfaces avoid occluding it (e.g. a panel reserving space).
    /// Positive values reserve that distance from the anchored edge, 0 lets the
    /// surface be moved out of others' exclusive zones, and -1 ignores reserved
    /// space and may extend under other surfaces. (Wayland layer-shell windows only)
    pub fn set_exclusive_zone(&self, zone: Pixels) {
        self.platform_window.set_exclusive_zone(zone);
    }

    /// Set which anchored edge a layer-shell surface's exclusive zone applies to.
    /// This is only needed to disambiguate a corner-anchored surface; otherwise the
    /// edge is deduced from the anchor. The edge must be a single edge the surface
    /// is anchored to, or it is ignored. (Wayland layer-shell windows only)
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub fn set_exclusive_edge(&self, edge: crate::layer_shell::Anchor) {
        self.platform_window.set_exclusive_edge(edge);
    }

    /// Start an interactive window resize operation if this window is resizable.
    pub fn start_window_resize(&self, edge: ResizeEdge) {
        if self.is_resizable {
            self.platform_window.start_window_resize(edge);
        }
    }

    /// Linux (wayland) only: Set the window's input region, the area that receives pointer
    /// and touch input. Events outside it pass through to whatever is below the window.
    ///
    /// - `Some(rects)` restricts input to the union of `rects`, in window coordinates.
    /// - `Some(&[])` is an empty region, so the window receives no pointer or touch input.
    /// - `None` resets the region to the default, so the whole window receives input again.
    pub fn set_input_region(&self, region: Option<&[Bounds<Pixels>]>) {
        self.platform_window.set_input_region(region);
    }

    /// Return the `WindowBounds` to indicate that how a window should be opened
    /// after it has been closed
    pub fn window_bounds(&self) -> WindowBounds {
        self.platform_window.window_bounds()
    }

    /// Return the `WindowBounds` excluding insets (Wayland and X11)
    pub fn inner_window_bounds(&self) -> WindowBounds {
        self.platform_window.inner_window_bounds()
    }

    /// Dispatch the given action on the currently focused element.
    pub fn dispatch_action(&mut self, action: Box<dyn Action>, cx: &mut App) {
        let focus_id = self.focused(cx).map(|handle| handle.id);

        let window = self.handle;
        cx.defer(move |cx| {
            window
                .update(cx, |_, window, cx| {
                    let node_id = window.focus_node_id_in_rendered_frame(focus_id);
                    window.dispatch_action_on_node(node_id, action.as_ref(), cx);
                })
                .log_err();
        })
    }

    pub(crate) fn dispatch_keystroke_observers(
        &mut self,
        event: &dyn Any,
        action: Option<Box<dyn Action>>,
        context_stack: Vec<KeyContext>,
        cx: &mut App,
    ) {
        let Some(key_down_event) = event.downcast_ref::<KeyDownEvent>() else {
            return;
        };

        cx.keystroke_observers.clone().retain(&(), move |callback| {
            (callback)(
                &KeystrokeEvent {
                    keystroke: key_down_event.keystroke.clone(),
                    action: action.as_ref().map(|action| action.boxed_clone()),
                    context_stack: context_stack.clone(),
                    is_held: key_down_event.is_held,
                    native_key: key_down_event.native_key.clone(),
                    is_composing: key_down_event.is_composing,
                },
                self,
                cx,
            )
        });
    }

    fn dispatch_ime_keystroke_observers(&mut self, event: &KeyDownEvent, cx: &mut App) {
        let context_stack = self.context_stack();
        cx.ime_keystroke_observers.clone().retain(&(), move |callback| {
            (callback)(
                &KeystrokeEvent {
                    keystroke: event.keystroke.clone(),
                    action: None,
                    context_stack: context_stack.clone(),
                    is_held: event.is_held,
                    native_key: event.native_key.clone(),
                    is_composing: event.is_composing,
                },
                self,
                cx,
            )
        });
    }

    pub(crate) fn dispatch_keystroke_interceptors(
        &mut self,
        event: &dyn Any,
        context_stack: Vec<KeyContext>,
        cx: &mut App,
    ) {
        let Some(key_down_event) = event.downcast_ref::<KeyDownEvent>() else {
            return;
        };

        cx.keystroke_interceptors
            .clone()
            .retain(&(), move |callback| {
                (callback)(
                    &KeystrokeEvent {
                        keystroke: key_down_event.keystroke.clone(),
                        action: None,
                        context_stack: context_stack.clone(),
                        is_held: key_down_event.is_held,
                        native_key: key_down_event.native_key.clone(),
                        is_composing: key_down_event.is_composing,
                    },
                    self,
                    cx,
                )
            });
    }

    /// Schedules the given function to be run at the end of the current effect cycle, allowing entities
    /// that are currently on the stack to be returned to the app.
    pub fn defer(&self, cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
        let handle = self.handle;
        cx.defer(move |cx| {
            handle.update(cx, |_, window, cx| f(window, cx)).ok();
        });
    }

    /// Subscribe to events emitted by a entity.
    /// The entity to which you're subscribing must implement the [`EventEmitter`] trait.
    /// The callback will be invoked a handle to the emitting entity, the event, and a window context for the current window.
    pub fn observe<T: 'static>(
        &mut self,
        observed: &Entity<T>,
        cx: &mut App,
        mut on_notify: impl FnMut(Entity<T>, &mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        let entity_id = observed.entity_id();
        let observed = observed.downgrade();
        let window_handle = self.handle;
        cx.new_observer(
            entity_id,
            Box::new(move |cx| {
                window_handle
                    .update(cx, |_, window, cx| {
                        if let Some(handle) = observed.upgrade() {
                            on_notify(handle, window, cx);
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false)
            }),
        )
    }

    /// Subscribe to events emitted by a entity.
    /// The entity to which you're subscribing must implement the [`EventEmitter`] trait.
    /// The callback will be invoked a handle to the emitting entity, the event, and a window context for the current window.
    pub fn subscribe<Emitter, Evt>(
        &mut self,
        entity: &Entity<Emitter>,
        cx: &mut App,
        mut on_event: impl FnMut(Entity<Emitter>, &Evt, &mut Window, &mut App) + 'static,
    ) -> Subscription
    where
        Emitter: EventEmitter<Evt>,
        Evt: 'static,
    {
        let entity_id = entity.entity_id();
        let handle = entity.downgrade();
        let window_handle = self.handle;
        cx.new_subscription(
            entity_id,
            (
                TypeId::of::<Evt>(),
                Box::new(move |event, cx| {
                    window_handle
                        .update(cx, |_, window, cx| {
                            if let Some(entity) = handle.upgrade() {
                                let event = event.downcast_ref().expect("invalid event type");
                                on_event(entity, event, window, cx);
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false)
                }),
            ),
        )
    }

    /// Register a callback to be invoked when the given `Entity` is released.
    pub fn observe_release<T>(
        &self,
        entity: &Entity<T>,
        cx: &mut App,
        mut on_release: impl FnOnce(&mut T, &mut Window, &mut App) + 'static,
    ) -> Subscription
    where
        T: 'static,
    {
        let entity_id = entity.entity_id();
        let window_handle = self.handle;
        let (subscription, activate) = cx.release_listeners.insert(
            entity_id,
            Box::new(move |entity, cx| {
                let entity = entity.downcast_mut().expect("invalid entity type");
                let _ = window_handle.update(cx, |_, window, cx| on_release(entity, window, cx));
            }),
        );
        activate();
        subscription
    }

    /// Creates an [`AsyncWindowContext`], which has a static lifetime and can be held across
    /// await points in async code.
    pub fn to_async(&self, cx: &App) -> AsyncWindowContext {
        AsyncWindowContext::new_context(cx.to_async(), self.handle)
    }

    /// Schedule the given closure to be run directly after the current frame is rendered.
    pub fn on_next_frame(&self, callback: impl FnOnce(&mut Window, &mut App) + 'static) {
        RefCell::borrow_mut(&self.next_frame_callbacks).push(Box::new(callback));
        self.platform_window.schedule_frame();
        // Next-frame callbacks create frame demand without dirtying the
        // window, so the platform's frame source must be woken explicitly.
        self.invalidator.wake_platform();
    }

    /// Schedule a frame to be drawn on the next animation frame.
    ///
    /// This is useful for elements that need to animate continuously, such as a video player or an animated GIF.
    /// It will cause the window to redraw on the next frame, even if no other changes have occurred.
    ///
    /// If called from within a view, it will notify that view on the next frame. Otherwise, it will refresh the entire window.
    ///
    /// Callers driving purely decorative animations (spinners, pulses, and the
    /// like) should prefer [`AnimationExt::with_animation`](crate::AnimationExt::with_animation),
    /// which automatically respects [`App::reduce_motion`]. When using this
    /// method directly for decorative motion, check [`App::reduce_motion`]
    /// and skip the frame request when it is set.
    pub fn request_animation_frame(&self) {
        self.request_animation_frame_of(self.current_view());
    }

    /// [`Self::request_animation_frame`] for the view `entity`, which an owner that asks outside the draw (deferred from it) has no
    /// rendered view to take.
    pub fn request_animation_frame_of(&self, entity: EntityId) {
        self.on_next_frame(move |_, cx| cx.notify_animation_frame(entity));
    }

    /// Runs all callbacks scheduled via [`Self::on_next_frame`], returning how many ran.
    ///
    /// Tests have no platform frame loop, so this simulates the delivery of the
    /// next frame.
    #[cfg(any(test, feature = "test-support"))]
    pub fn simulate_next_frame(&mut self, cx: &mut App) -> usize {
        let callbacks = self.next_frame_callbacks.take();
        let count = callbacks.len();
        for callback in callbacks {
            callback(self, cx);
        }
        count
    }

    /// Spawn the future returned by the given closure on the application thread pool.
    /// The closure is provided a handle to the current window and an `AsyncWindowContext` for
    /// use within your future.
    #[track_caller]
    pub fn spawn<AsyncFn, R>(&self, cx: &App, f: AsyncFn) -> Task<R>
    where
        R: 'static,
        AsyncFn: AsyncFnOnce(&mut AsyncWindowContext) -> R + 'static,
    {
        let handle = self.handle;
        cx.spawn(async move |app| {
            let mut async_window_cx = AsyncWindowContext::new_context(app.clone(), handle);
            f(&mut async_window_cx).await
        })
    }

    /// Spawn the future returned by the given closure on the application thread
    /// pool, with the given priority. The closure is provided a handle to the
    /// current window and an `AsyncWindowContext` for use within your future.
    #[track_caller]
    pub fn spawn_with_priority<AsyncFn, R>(
        &self,
        priority: Priority,
        cx: &App,
        f: AsyncFn,
    ) -> Task<R>
    where
        R: 'static,
        AsyncFn: AsyncFnOnce(&mut AsyncWindowContext) -> R + 'static,
    {
        let handle = self.handle;
        cx.spawn_with_priority(priority, async move |app| {
            let mut async_window_cx = AsyncWindowContext::new_context(app.clone(), handle);
            f(&mut async_window_cx).await
        })
    }

    /// Notify the window that its bounds have changed.
    ///
    /// This updates internal state like `viewport_size` and `scale_factor` from
    /// the platform window, then notifies observers. Normally called automatically
    /// by the platform's resize callback, but exposed publicly for test infrastructure.
    pub fn bounds_changed(&mut self, cx: &mut App) {
        self.apply_scale_factor(self.platform_window.scale_factor());
        self.viewport_size = self.platform_window.content_size();
        self.display_id = self.platform_window.display().map(|display| display.id());
        self.mouse_position = self.platform_window.mouse_position();

        self.refresh();

        self.bounds_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    /// Returns the bounds of the current window in the global coordinate space, which could span across multiple displays.
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.platform_window.bounds()
    }

    /// Regions currently obscured by system UI, including the software keyboard.
    pub fn insets(&self) -> WindowInsets {
        self.platform_window.insets()
    }

    /// Renders the current frame's scene to a texture and returns the pixel data as an RGBA image.
    /// This does not present the frame to screen - useful for visual testing where we want
    /// to capture what would be rendered without displaying it or requiring the window to be visible.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_to_image(&self) -> anyhow::Result<image::RgbaImage> {
        self.platform_window
            .render_to_image(&self.rendered_frame.scene)
    }

    /// The picture the platform keeps for a window that draws only what changed
    /// (see [`crate::window::damage`]): what the frames drawn in part added up to. It is what
    /// [`Window::render_to_image`] draws when the damage was right.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shown_picture(&self) -> anyhow::Result<Option<image::RgbaImage>> {
        self.platform_window.shown_picture()
    }

    /// Returns the quads in the most recently rendered frame's scene, so tests can assert on
    /// painted output without rasterizing the frame. Quad bounds are in scaled pixels and are
    /// not clipped; each quad carries the content mask it will be clipped to when drawn. Quads
    /// whose bounds don't intersect their content mask are culled at paint time and won't appear.
    #[cfg(any(test, feature = "test-support"))]
    pub fn painted_quads(&self) -> Vec<Quad> {
        self.rendered_frame.scene.quads_with_groups()
    }

    /// The images, as polychrome sprites, in the most recently rendered frame's scene. Bounds are
    /// in scaled pixels and are not clipped; each sprite carries the content mask it is clipped to.
    #[cfg(any(test, feature = "test-support"))]
    pub fn painted_sprites(&self) -> Vec<crate::PolychromeSprite> {
        self.rendered_frame.scene.polychrome_sprites_with_groups()
    }

    /// The text decoration lines, as underline primitives, in the most recently rendered
    /// frame's scene. Bounds are in scaled pixels and are not clipped.
    #[cfg(any(test, feature = "test-support"))]
    pub fn painted_underlines(&self) -> Vec<Underline> {
        self.rendered_frame.scene.underlines_with_groups()
    }

    /// The box shadows, as shadow primitives, in the most recently rendered frame's scene.
    /// Bounds are in scaled pixels and are not clipped.
    #[cfg(any(test, feature = "test-support"))]
    pub fn painted_shadows(&self) -> Vec<Shadow> {
        self.rendered_frame.scene.shadows_with_groups()
    }

    /// Surfaces in the most recently rendered frame. Used by tests to assert a
    /// texture was composited without rasterizing.
    #[cfg(any(test, feature = "test-support"))]
    pub fn painted_surfaces(&self) -> Vec<crate::PaintSurface> {
        self.rendered_frame.scene.surfaces.clone()
    }

    /// Set the content size of the window.
    pub fn resize(&mut self, size: Size<Pixels>) {
        self.platform_window.resize(size);
    }

    /// Returns whether or not the window is currently fullscreen
    pub fn is_fullscreen(&self) -> bool {
        self.platform_window.is_fullscreen()
    }

    /// Returns whether the window is currently in simple (borderless) fullscreen,
    /// where it covers the entire screen including the menu bar and notch area.
    /// Always `false` on platforms other than macOS.
    pub fn is_simple_fullscreen(&self) -> bool {
        self.platform_window.is_simple_fullscreen()
    }

    /// Asks the platform to lock the pointer: the cursor is hidden and stops moving, and mouse
    /// movement is reported through [`Window::last_mouse_movement`]. Returns whether the lock is
    /// held. It fails on platforms without pointer lock and on windows that are not active.
    ///
    /// The lock is released by [`Window::exit_pointer_lock`], and by the platform when the window
    /// deactivates or closes. Observers registered with [`Window::observe_pointer_lock`] are
    /// notified of every change.
    pub fn request_pointer_lock(&mut self, cx: &mut App) -> bool {
        self.platform_window.set_pointer_lock(true);
        self.sync_pointer_lock(cx);
        self.pointer_locked
    }

    /// Releases the pointer lock taken by [`Window::request_pointer_lock`]. Does nothing when
    /// the pointer is not locked.
    pub fn exit_pointer_lock(&mut self, cx: &mut App) {
        self.platform_window.set_pointer_lock(false);
        self.sync_pointer_lock(cx);
    }

    /// Whether the pointer is locked to this window.
    pub fn is_pointer_locked(&self) -> bool {
        self.pointer_locked
    }

    /// The `(deltaX, deltaY)` of the latest mouse move, in pixels. Available whether or not the
    /// pointer is locked; zero on platforms that do not report relative movement.
    pub fn last_mouse_movement(&self) -> Point<Pixels> {
        self.platform_window.last_mouse_movement()
    }

    /// Registers a callback invoked when the pointer lock is taken, released, or lost (for
    /// example because the window deactivated). Read the new state with
    /// [`Window::is_pointer_locked`].
    pub fn observe_pointer_lock(
        &self,
        mut callback: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        let (subscription, activate) = self.pointer_lock_observers.insert(
            (),
            Box::new(move |window, cx| {
                callback(window, cx);
                true
            }),
        );
        activate();
        subscription
    }

    /// Compares the platform's lock state with the last one observers saw, and notifies them on
    /// a difference. The platform can drop the lock without being asked.
    fn sync_pointer_lock(&mut self, cx: &mut App) {
        let locked = self.platform_window.is_pointer_locked();
        if locked == self.pointer_locked {
            return;
        }
        self.pointer_locked = locked;
        self.pointer_lock_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    pub(crate) fn appearance_changed(&mut self, cx: &mut App) {
        self.appearance = self.platform_window.appearance();

        self.appearance_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    pub(crate) fn button_layout_changed(&mut self, cx: &mut App) {
        self.button_layout_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    /// Returns the appearance of the current window.
    pub fn appearance(&self) -> WindowAppearance {
        self.appearance
    }

    /// Returns the size of the drawable area within the window.
    pub fn viewport_size(&self) -> Size<Pixels> {
        self.viewport_size
    }

    /// Returns whether this window is focused by the operating system (receiving key events),
    /// or reports itself so under [`Window::set_focus_emulation`]. This is what the focus path
    /// of a frame, and so `on_focus` and `on_blur`, follow. The platform's own value, which
    /// frame throttling and the cursor use, is not affected by emulation.
    pub fn is_window_active(&self) -> bool {
        self.active.get() || self.focus_emulation
    }

    /// Makes the window behave as active for focus (see [`Window::is_window_active`]) without
    /// asking the platform to activate it: the window does not become key, the application is
    /// not activated, and everything that reads the platform's state (frame throttling, the
    /// cursor, `is_window_hovered`) keeps the real value. It is Chrome's
    /// `Emulation.setFocusEmulationEnabled`, for a window that runs behind the user's work.
    ///
    /// A real activation change while emulating notifies nothing, as the window was already
    /// active for focus, and turning emulation off while the window is not active blurs it.
    pub fn set_focus_emulation(&mut self, enabled: bool, cx: &mut App) {
        if self.focus_emulation == enabled {
            return;
        }
        let was_active = self.is_window_active();
        self.focus_emulation = enabled;
        if was_active != self.is_window_active() {
            self.activation_observers
                .clone()
                .retain(&(), |callback| callback(self, cx));
        }
        self.refresh();
    }

    /// Whether [`Window::set_focus_emulation`] is on.
    pub fn focus_emulation(&self) -> bool {
        self.focus_emulation
    }

    /// Returns whether this window is considered to be the window
    /// that currently owns the mouse cursor.
    /// On mac, this is whether the window is key, which focus emulation does not change.
    pub fn is_window_hovered(&self) -> bool {
        if cfg!(any(
            target_os = "windows",
            target_os = "linux",
            target_os = "freebsd"
        )) {
            self.hovered.get()
        } else {
            self.active.get()
        }
    }

    /// Toggle zoom on the window.
    pub fn zoom_window(&self) {
        self.platform_window.zoom();
    }

    /// Opens the native title bar context menu, useful when implementing client side decorations (Wayland and X11)
    pub fn show_window_menu(&self, position: Point<Pixels>) {
        self.platform_window.show_window_menu(position)
    }

    /// Handle window movement for Linux and macOS.
    /// Tells the compositor to take control of window movement (Wayland and X11)
    ///
    /// Events may not be received during a move operation. On macOS the call hands the move to
    /// the WindowServer and returns right away, and the mouse-up that ends it may not be sent.
    pub fn start_window_move(&mut self, cx: &mut App) {
        self.platform_window.start_window_move();
        // The platform takes the pointer for the move, and the release may never reach the
        // window, so the left press is over as far as GPUI is concerned.
        self.pressed_mouse_buttons
            .retain(|button| *button != MouseButton::Left);
        self.end_press_if_none_held();
        self.reset_cursor_style(cx);
    }

    /// When using client side decorations, set this to the width of the invisible decorations (Wayland and X11)
    pub fn set_client_inset(&mut self, inset: Pixels) {
        self.client_inset = Some(inset);
        self.platform_window.set_client_inset(inset);
    }

    /// Returns the client_inset value by [`Self::set_client_inset`].
    pub fn client_inset(&self) -> Option<Pixels> {
        self.client_inset
    }

    /// Returns whether the title bar window controls need to be rendered by the application (Wayland and X11)
    pub fn window_decorations(&self) -> Decorations {
        self.platform_window.window_decorations()
    }

    /// Returns whether this window is resizable.
    pub fn is_resizable(&self) -> bool {
        self.is_resizable
    }

    /// Returns whether this window is minimizable.
    pub fn is_minimizable(&self) -> bool {
        self.is_minimizable
    }

    /// Returns the controls supported by the platform.
    pub fn window_controls(&self) -> WindowControls {
        self.platform_window.window_controls()
    }

    /// Updates the window's title at the platform level.
    pub fn set_window_title(&mut self, title: &str) {
        self.platform_window.set_title(title);
        self.a11y.set_window_title(title.to_string());
    }

    /// Sets the position of the macOS traffic light buttons.
    #[cfg(target_os = "macos")]
    pub fn set_traffic_light_position(&self, position: Point<Pixels>) {
        self.platform_window.set_traffic_light_position(position);
    }

    /// Sets the application identifier.
    pub fn set_app_id(&mut self, app_id: &str) {
        self.platform_window.set_app_id(app_id);
    }

    /// Sets the window background appearance.
    pub fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        self.platform_window
            .set_background_appearance(background_appearance);
    }

    /// Mark the window as dirty at the platform level.
    pub fn set_window_edited(&mut self, edited: bool) {
        self.platform_window.set_edited(edited);
    }

    /// Set the path of the file this window represents.
    /// On macOS, this sets the window's accessibility document property (AXDocument).
    pub fn set_document_path(&self, path: Option<&std::path::Path>) {
        self.platform_window.set_document_path(path);
    }

    /// Determine the display on which the window is visible.
    pub fn display(&self, cx: &App) -> Option<Rc<dyn PlatformDisplay>> {
        cx.platform
            .displays()
            .into_iter()
            .find(|display| Some(display.id()) == self.display_id)
    }

    /// Show the platform character palette.
    pub fn show_character_palette(&self) {
        self.platform_window.show_character_palette();
    }

    /// The scale factor of the display associated with the window. For example, it could
    /// return 2.0 for a "retina" display, indicating that each logical pixel should actually
    /// be rendered as two pixels on screen.
    pub fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// Overrides the display scale factor for tests. The platform window keeps it across
    /// resizes and screen changes, and sizes its drawable by it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        self.platform_window.force_scale_factor(scale_factor);
        self.apply_scale_factor(scale_factor);
        self.refresh();
    }

    /// The text of the window is shaped for the scale it paints at, so the two change together.
    fn apply_scale_factor(&mut self, scale_factor: f32) {
        self.scale_factor = scale_factor;
        self.text_system.set_scale_factor(scale_factor);
    }

    /// The size of an em for the base font of the application. Adjusting this value allows the
    /// UI to scale, just like zooming a web page.
    pub fn rem_size(&self) -> Pixels {
        self.rem_size_override_stack
            .last()
            .copied()
            .unwrap_or(self.rem_size)
    }

    /// Sets the size of an em for the base font of the application. Adjusting this value allows the
    /// UI to scale, just like zooming a web page.
    ///
    /// Everything that was sized in rems is laid out again, also what a retained subtree or a
    /// cached view would have kept from the last frame.
    pub fn set_rem_size(&mut self, rem_size: impl Into<Pixels>) {
        let rem_size = rem_size.into();
        if self.rem_size != rem_size {
            self.rem_size = rem_size;
            self.refresh();
        }
    }

    /// Acquire a globally unique identifier for the given ElementId.
    /// Only valid for the duration of the provided closure.
    pub fn with_global_id<R>(
        &mut self,
        element_id: ElementId,
        f: impl FnOnce(&GlobalElementId, &mut Self) -> R,
    ) -> R {
        self.with_id(element_id, |this| {
            let global_id = GlobalElementId::new(&this.element_id_stack);

            f(&global_id, this)
        })
    }

    /// Calls the provided closure with the element ID pushed on the stack.
    #[inline]
    pub fn with_id<R>(
        &mut self,
        element_id: impl Into<ElementId>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.element_id_stack.push(element_id.into());
        let result = f(self);
        self.element_id_stack.pop();
        result
    }

    /// Executes the provided function with the specified rem size.
    ///
    /// This method must only be called as part of element drawing.
    // This function is called in a highly recursive manner in editor
    // prepainting, make sure its inlined to reduce the stack burden
    #[inline]
    pub fn with_rem_size<F, R>(&mut self, rem_size: Option<impl Into<Pixels>>, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.invalidator.debug_assert_paint_or_prepaint();

        if let Some(rem_size) = rem_size {
            self.rem_size_override_stack.push(rem_size.into());
            let result = f(self);
            self.rem_size_override_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// The line height associated with the current text style.
    pub fn line_height(&self) -> Pixels {
        self.line_height_source().line_height(self)
    }

    /// Captures what [`Self::line_height`] reads of the paint in progress (the text-style stack
    /// and the rem size are not valid in an event handler), so the line height can be resolved
    /// later, or never. Resolving a `normal` line height loads the style's font, which a handler
    /// that rarely needs the value should not make every frame pay for.
    pub(crate) fn line_height_source(&self) -> LineHeightSource {
        LineHeightSource {
            text_style: self.text_style(),
            rem_size: self.rem_size(),
            scale_factor: self.scale_factor(),
        }
    }

    /// Rounds a logical value to the nearest device pixel.
    #[inline]
    pub fn pixel_snap(&self, value: Pixels) -> Pixels {
        px(round_to_device_pixel(value.0, self.scale_factor()) / self.scale_factor())
    }

    /// f64 variant of [`Self::pixel_snap`].
    #[inline]
    pub fn pixel_snap_f64(&self, value: f64) -> f64 {
        let scale_factor = f64::from(self.scale_factor());
        round_half_toward_zero_f64(value * scale_factor) / scale_factor
    }

    /// Snaps a bounds' origin and size to the nearest device pixel.
    #[inline]
    pub fn pixel_snap_bounds(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        bounds.map(|c| self.pixel_snap(c))
    }

    /// Snaps a point's coordinates to the nearest device pixel.
    #[inline]
    pub fn pixel_snap_point(&self, position: Point<Pixels>) -> Point<Pixels> {
        position.map(|c| self.pixel_snap(c))
    }

    #[inline]
    pub(crate) fn snap_bounds(&self, bounds: Bounds<Pixels>) -> Bounds<ScaledPixels> {
        let scale_factor = self.scale_factor();
        let left = round_to_device_pixel_down(bounds.left().0, scale_factor);
        let top = round_to_device_pixel_down(bounds.top().0, scale_factor);
        let right = round_to_device_pixel_down(bounds.right().0, scale_factor).max(left);
        let bottom = round_to_device_pixel_down(bounds.bottom().0, scale_factor).max(top);
        Bounds::from_corners(
            point(ScaledPixels(left), ScaledPixels(top)),
            point(ScaledPixels(right), ScaledPixels(bottom)),
        )
    }

    /// The length of a line along its direction, rounded half-to-zero, at least 1 dp unless none.
    #[inline]
    fn snap_stroke(&self, value: Pixels) -> ScaledPixels {
        ScaledPixels(round_stroke_to_device_pixel(value.0, self.scale_factor()))
    }

    /// A computed `auto` or `from-font` thickness is fractional. Chrome fills a solid or
    /// double line with the thickness floored to a device pixel and strokes a dotted or
    /// dashed one with it rounded, as it does a length.
    #[inline]
    fn snap_decoration_thickness(
        &self,
        thickness: Pixels,
        kind: DecorationThickness,
        style: TextDecorationStyle,
    ) -> ScaledPixels {
        let floors = kind != DecorationThickness::Length
            && matches!(style, TextDecorationStyle::Solid | TextDecorationStyle::Double);
        if floors {
            ScaledPixels(floor_to_device_pixel(thickness.0, self.scale_factor()).max(1.0))
        } else {
            ScaledPixels(round_thickness_to_device_pixel(thickness.0, self.scale_factor()))
        }
    }

    #[inline]
    fn snap_border_widths(&self, edges: Edges<Pixels>) -> Edges<ScaledPixels> {
        edges.map(|e| ScaledPixels(snap_border_width_to_device_pixel(e.0, self.scale_factor())))
    }

    /// Floors the near edge and ceils the far edge, producing a strict superset of the raw region.
    #[inline]
    fn cover_bounds(&self, bounds: Bounds<Pixels>) -> Bounds<ScaledPixels> {
        let scale_factor = self.scale_factor();
        let left = floor_to_device_pixel(bounds.left().0, scale_factor);
        let top = floor_to_device_pixel(bounds.top().0, scale_factor);
        let right = ceil_to_device_pixel(bounds.right().0, scale_factor).max(left);
        let bottom = ceil_to_device_pixel(bounds.bottom().0, scale_factor).max(top);
        Bounds::from_corners(
            point(ScaledPixels(left), ScaledPixels(top)),
            point(ScaledPixels(right), ScaledPixels(bottom)),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    fn effect_groups_forced(&self) -> bool {
        self.effect_groups_forced
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn effect_groups_forced(&self) -> bool {
        false
    }

    /// Builds the scene with effect groups even though the test platform has no renderer for
    /// them, so a test can look at the groups in [`Window::painted_group_masks`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn force_effect_groups(&mut self) {
        self.effect_groups_forced = true;
    }

    /// The content mask each effect group of the most recently rendered frame composites with, in
    /// scaled pixels.
    #[cfg(any(test, feature = "test-support"))]
    pub fn painted_group_masks(&self) -> Vec<ContentMask<ScaledPixels>> {
        self.rendered_frame
            .scene
            .groups
            .iter()
            .map(|group| group.content_mask)
            .collect()
    }

    /// The effect of each effect group of the most recently rendered frame, in the group's own
    /// coordinates.
    #[cfg(any(test, feature = "test-support"))]
    pub fn painted_group_effects(&self) -> Vec<GroupEffect> {
        self.rendered_frame
            .scene
            .groups
            .iter()
            .map(|group| group.effect.clone())
            .collect()
    }

    #[inline]
    pub(crate) fn snapped_content_mask(&self) -> ContentMask<ScaledPixels> {
        self.snapped_mask(self.content_mask())
    }

    /// `content_mask` in device pixels, with its bounds grown to whole pixels.
    pub(crate) fn snapped_mask(&self, content_mask: ContentMask<Pixels>) -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: self.cover_bounds(content_mask.bounds),
            corner_radii: content_mask.corner_radii.scale(self.scale_factor()),
            corner_radii_y: content_mask.corner_radii_y.scale(self.scale_factor()),
        }
    }

    /// Call to prevent the default action of an event. Currently only used to prevent
    /// parent elements from becoming focused on mouse down.
    pub fn prevent_default(&mut self) {
        self.default_prevented = true;
    }

    /// Picks what dropping the files being dragged over the window would do, for the event
    /// currently being dispatched. The platform reports it to the drag source (the cursor
    /// badge on macOS). Without a pick the platform keeps its own default.
    pub fn set_drag_operation(&mut self, operation: DragOperation) {
        self.drag_operation = Some(operation);
    }

    /// Obtain whether default has been prevented for the event currently being dispatched.
    pub fn default_prevented(&self) -> bool {
        self.default_prevented
    }

    /// Determine whether the given action is available along the dispatch path to the currently focused element.
    pub fn is_action_available(&self, action: &dyn Action, cx: &App) -> bool {
        let node_id =
            self.focus_node_id_in_rendered_frame(self.focused(cx).map(|handle| handle.id));
        self.rendered_frame
            .dispatch_tree
            .is_action_available(action, node_id)
    }

    /// Determine whether the given action is available along the dispatch path to the given focus_handle.
    pub fn is_action_available_in(&self, action: &dyn Action, focus_handle: &FocusHandle) -> bool {
        let node_id = self.focus_node_id_in_rendered_frame(Some(focus_handle.id));
        self.rendered_frame
            .dispatch_tree
            .is_action_available(action, node_id)
    }

    /// The position of the mouse relative to the window.
    pub fn mouse_position(&self) -> Point<Pixels> {
        self.mouse_position
    }

    /// Captures the pointer for the given hitbox. While captured, only that
    /// element's current-frame hitbox is hovered, so move and up continue after
    /// the pointer leaves its bounds. Capture is rebound across redraws by
    /// element identity and released on mouse up or when the element is not painted.
    pub fn capture_pointer(&mut self, hitbox_id: HitboxId) {
        self.captured_hitbox = Some(hitbox_id);
        self.captured_identity = self
            .rendered_frame
            .hitboxes
            .iter()
            .chain(self.next_frame.hitboxes.iter())
            .find(|hitbox| hitbox.id == hitbox_id)
            .and_then(|hitbox| hitbox.identity.clone());
    }

    /// Switches hit testing to the DOM model, off by default. Every hitbox records the hitbox
    /// that enclosed it (see [`Window::with_hitbox_parent`]), and the pointer hits the topmost
    /// hitbox that is not [`HitboxBehavior::PassThrough`] together with its chain of parents.
    /// That chain, and nothing else, is hovered and handles scroll; `BlockMouse` and
    /// `BlockMouseExceptScroll` have no effect. Pointer capture is unchanged.
    pub fn set_dom_hit_testing(&mut self, enabled: bool) {
        if self.dom_hit_testing != enabled {
            self.dom_hit_testing = enabled;
            self.refresh();
        }
    }

    /// Gives back the spare drawables of the window's swap chain once it has presented no frame
    /// for a second, off by default. The window keeps showing its last frame; the next frame asks
    /// for a drawable again, which costs a little CPU on the first frame after the idle spell.
    /// Only the macOS Metal backend has anything to give back (a layer keeps three drawables of
    /// the window's size after a burst of frames, one of which is the picture on screen); other
    /// platforms ignore it. The check is one deferred task per burst of frames, never a timer
    /// that runs while the window is idle.
    pub fn set_release_idle_drawables(&mut self, enabled: bool) {
        self.platform_window.set_release_idle_drawables(enabled);
    }

    /// Whether [`Window::set_dom_hit_testing`] is on.
    pub fn dom_hit_testing(&self) -> bool {
        self.dom_hit_testing
    }

    /// The hitboxes under the pointer in DOM hit testing mode, target first, each with the
    /// element id it was inserted under and its bounds. It is the geometric hit and ignores pointer
    /// capture. Empty when the mode is off or the pointer is outside the window.
    ///
    /// Hitboxes inserted outside any element id are left out, and an element without an id of its
    /// own reports the id of its nearest ancestor that has one.
    ///
    /// The bounds are those in the window: the bounding box of a transformed hitbox. See
    /// [`Window::hit_chain_entries`] for the bounds of the element and the position in them.
    pub fn hit_chain(&self) -> impl Iterator<Item = (&GlobalElementId, Bounds<Pixels>)> {
        self.hit_chain_entries().map(|entry| (entry.id, entry.window_bounds))
    }

    /// [`Window::hit_chain`] with the space of each hitbox, which maps the pointer into the
    /// hitbox for `offsetX` and `offsetY`.
    pub fn hit_chain_entries(&self) -> impl Iterator<Item = HitChainEntry<'_>> {
        self.mouse_hit_test.chain.iter().filter_map(|link| {
            Some(HitChainEntry {
                id: link.identity.as_ref()?,
                bounds: link.bounds,
                window_bounds: link.window_bounds,
                space: link.space.as_ref(),
            })
        })
    }

    /// Releases any active pointer capture.
    pub fn release_pointer(&mut self) {
        self.captured_hitbox = None;
        self.captured_identity = None;
    }

    /// Returns the hitbox that has captured the pointer, if any.
    pub fn captured_hitbox(&self) -> Option<HitboxId> {
        self.captured_hitbox
    }

    /// The current state of the keyboard's modifiers
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    /// Returns true if the last input event was keyboard-based (key press, tab navigation, etc.)
    /// This is used for focus-visible styling to show focus indicators only for keyboard navigation.
    pub fn last_input_was_keyboard(&self) -> bool {
        self.last_input_modality == InputModality::Keyboard
    }

    /// The current state of the keyboard's capslock
    pub fn capslock(&self) -> Capslock {
        self.capslock
    }

    /// Lays out the pending changes now, so a caller that needs current layout (a bounds or
    /// scroll query) does not read the previous frame. Like a browser forcing layout, this
    /// never paints.
    ///
    /// Renders the views, computes layout and prepaints, which is where scroll positions are
    /// clamped, sticky offsets resolved and the sizes elements report produced. What element
    /// listeners publish from their painted bounds (`on_painted`,
    /// `on_painted_layout`) is published from prepaint during this pass,
    /// see [`Window::publish_layout`]. The frame is thrown away and the window stays dirty, so
    /// the next frame draws and presents once, however many reads came before it.
    ///
    /// Returns true if a pass ran, and false without running one when the window is clean (the
    /// last draw is current), when nothing was invalidated since the previous pass, when every
    /// invalidation since the last layout was paint-only (see [`App::notify_paint_only`]), or
    /// when a draw is already running on this thread.
    ///
    /// The pass does not swap frames, so it is safe while an input event is being dispatched:
    /// the dispatch is reading the rendered frame, and a swap would pull it out from under
    /// the handlers. See [`Window::layout_pass`].
    pub fn draw_if_dirty(&mut self, cx: &mut App) -> bool {
        if !self.invalidator.is_dirty()
            || draw_in_progress()
            || self.invalidator.layout_is_current()
        {
            return false;
        }
        self.layout_pass(cx, false, false)
    }

    /// [`Window::draw_if_dirty`] for a caller that reads boxes through the transforms of the tree as it
    /// stands, after a change of one that was declared paint-only (see [`App::notify_paint_only`]) or a
    /// write the frame has not drawn yet (see [`Window::request_tick`]): the boxes are where they were,
    /// but a transform is read from the build, and prepaint reports it with the box. Lays out and
    /// prepaints once more whether the layout is current or not, and again for every call (the caller
    /// knows when its reading is stale).
    pub fn draw_for_transforms(&mut self, cx: &mut App) -> bool {
        if draw_in_progress() {
            return false;
        }
        self.layout_pass(cx, false, true)
    }

    /// [`Window::draw_if_dirty`] for a caller that reads the size and extent of a scroller
    /// and its own offset (`scrollHeight`, `clientHeight`, `scrollTop`) and not any box: a
    /// scroll offset write does not make it lay out, as writing `scrollTop` in a browser
    /// changes paint properties and never layout. See [`App::notify_scroll_only`].
    pub fn draw_if_scroll_metrics_dirty(&mut self, cx: &mut App) -> bool {
        if !self.invalidator.is_dirty()
            || draw_in_progress()
            || self.scroll_metrics_are_current()
        {
            return false;
        }
        self.layout_pass(cx, false, false)
    }

    /// Whether every invalidation since the last layout was paint-only or a scroll offset write
    /// (see [`App::notify_scroll_only`]), so the size and extent of every scroller are those of the
    /// last layout: what [`Window::draw_if_scroll_metrics_dirty`] checks before it lays out. A
    /// caller that writes a scroll offset asks it to know whether the offset can be clamped to the
    /// extent now, instead of keeping its own record of the layout.
    pub fn scroll_metrics_are_current(&self) -> bool {
        self.invalidator.scroll_metrics_are_current()
    }

    /// Draws now if the window has pending changes, for a caller that needs what a frame
    /// paints (the painted text of a test) and not only where things are.
    ///
    /// Does not present: `needs_present` is set and the platform's next frame
    /// request presents what this drew, without drawing again. Returns false
    /// without drawing when the window is clean or a draw is already running
    /// on this thread.
    ///
    /// While an input event is being dispatched this lays out and paints the
    /// current tree without swapping frames (see [`Window::layout_pass`]), and the window stays
    /// dirty for the next real draw. Returns false there too when nothing was invalidated
    /// since the last such pass.
    pub fn paint_if_dirty(&mut self, cx: &mut App) -> bool {
        if !self.invalidator.is_dirty() || draw_in_progress() {
            return false;
        }
        if self.dispatch_depth.get() > 0 {
            return self.layout_pass(cx, true, false);
        }
        self.draw(cx).clear(cx);
        // The frame request that was waiting on the dirty flag may already have
        // fired; wake the platform so something presents this frame.
        self.invalidator.wake_platform();
        true
    }

    /// Whether the element being drawn is in a culled subtree, which lies outside the content
    /// mask and is drawn through [`Element::prepaint_culled`] and [`Element::paint_culled`].
    /// Only prepaint knows: paint reads what prepaint decided.
    pub fn is_culling(&self) -> bool {
        self.culling
    }

    /// How many subtrees this window has culled, see [`Element::cull_outset`].
    pub fn culled_subtree_count(&self) -> u64 {
        self.culled_subtrees
    }

    /// Whether text paints the glyphs that lie far outside the content mask too, which it
    /// leaves out to save the work of looking them up. They are painted as [`PendingGlyph`]s,
    /// which cost no raster.
    pub(crate) fn paints_glyphs_outside_the_mask(&self) -> bool {
        self.every_glyph_painted > 0
    }

    /// Calls `f` with the glyphs outside the content mask painted: the root of a patch is
    /// painted so, whether it is recorded or patched, because a glyph that a transform moves
    /// out of or into the mask would otherwise change how many operations it paints.
    pub(crate) fn with_every_glyph_painted<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.every_glyph_painted += 1;
        let result = f(self);
        self.every_glyph_painted -= 1;
        result
    }

    pub(crate) fn begin_culling(&mut self) {
        debug_assert!(!self.culling, "a culled subtree is not culled again");
        self.culling = true;
        self.cull_root_next = true;
        self.culled_subtrees += 1;
    }

    pub(crate) fn end_culling(&mut self) {
        self.culling = false;
        self.cull_root_next = false;
    }

    pub(crate) fn take_culled(&mut self) -> Culled {
        if self.cull_root_next {
            self.cull_root_next = false;
            Culled::Root
        } else if self.culling {
            Culled::Inside
        } else {
            Culled::No
        }
    }

    /// How an outset in the own space of the layout node `layout_id`, with border box `bounds`,
    /// reaches in the window, which is what culling and [`Self::painted_reach`] trust a subtree to
    /// stay within: `None` when one number does not bound it, as under perspective or in a plane
    /// of a 3D rendering context, which is not where a transform of its own puts a box.
    pub(crate) fn outset_space(&self, layout_id: LayoutId, bounds: Bounds<Pixels>) -> Option<OutsetSpace> {
        let space = self.layout_engine.as_ref().unwrap().element_space(layout_id, bounds);
        let (composed, own) = match &space {
            Some(space) => {
                let entered = self.enter_space(space);
                (entered.matrix, Some(entered.step?))
            }
            None => (self.transform(), None),
        };
        composed.is_affine().then(|| OutsetSpace {
            stretch: if composed.is_translation() { 1. } else { composed.stretch_bound() },
            own,
        })
    }

    /// Whether the child whose layout node is `layout_id`, with border box `bounds`, lies
    /// outside the content mask for good: its box and the scrollable overflow of what is below
    /// it, inflated by `outset` (and a pixel, for snapping), do not touch the mask.
    ///
    /// A mask with no area is touched by nothing. Content that escapes the mask is not held to it:
    /// a subtree with a box placed outside what [`TaffyLayoutEngine::painted_extent`] can say is
    /// never outside.
    ///
    /// Not while the pointer is captured by an element, which has to keep its hitbox. An
    /// accessibility tree does not stop it: a culled subtree still pushes its nodes, as clipped
    /// content stays in the tree.
    ///
    /// `kept_as_root` says that a scroller keeps a record of the child if culling leaves it in (a root it may build again): a scroll that
    /// moves the content is judged by the same two tests, so what is painted below the child is measured for it even when its own box
    /// is clear of the mask.
    pub(crate) fn lies_outside_the_mask(
        &mut self,
        layout_id: LayoutId,
        bounds: Bounds<Pixels>,
        outset: Edges<Pixels>,
        kept_as_root: bool,
    ) -> bool {
        let mask = self.content_mask().bounds;
        let slack = px(1.);
        let tracing = self.scroll_patch_begin_cull(mask);
        let Some(space) = self.outset_space(layout_id, bounds) else {
            return false;
        };
        let inflate = |bounds: Bounds<Pixels>| space.inflate(bounds, outset, slack);
        let apart = |reach: Bounds<Pixels>| reach_is_apart_from_mask(mask, reach);
        let reach = inflate(self.bounds_in_window(space.own_box(bounds)));
        // Noted before the capture is looked at: a layout record made while an element holds the
        // capture is skipped after it lets go.
        self.note_cull_reach(reach);
        if tracing {
            self.scroll_patch_note_cull_reach(reach);
        }
        if self.captured_identity.is_some() || self.captured_hitbox.is_some() {
            return false;
        }
        // Most children are inside the mask, and their own box says so before anything below
        // them is looked at.
        if !apart(reach) {
            if tracing && kept_as_root {
                if let Some(extent) = self.cull_extent_reach(layout_id, &space, outset) {
                    self.scroll_patch_note_cull_reach(extent);
                }
            }
            return false;
        }
        let Some(extent) = self.cull_extent_reach(layout_id, &space, outset) else {
            return false;
        };
        self.note_cull_reach(extent);
        if tracing {
            self.scroll_patch_note_cull_reach(extent);
        }
        apart(extent)
    }

    /// Where what is painted below the layout node `layout_id` reaches in the window, which the second test of
    /// [`Self::lies_outside_the_mask`] compares with the content mask: `None` when it is not known.
    fn cull_extent_reach(&mut self, layout_id: LayoutId, space: &OutsetSpace, outset: Edges<Pixels>) -> Option<Bounds<Pixels>> {
        let snapped_offset = self.pixel_snap_point(self.element_offset());
        let scale_factor = self.scale_factor();
        let mut extent = self.layout_engine.as_mut().unwrap().painted_extent(layout_id, scale_factor)?;
        extent.origin += snapped_offset;
        Some(space.inflate(self.bounds_in_window(extent), outset, px(1.)))
    }

    /// How many layout-only passes this window has run, see [`Window::draw_if_dirty`].
    pub fn layout_pass_count(&self) -> u64 {
        self.layout_passes
    }

    /// Where the window's layout stands: the invalidations it has had and the boxes its layout
    /// engine has put its nodes in. Two equal stamps mean nothing was invalidated and no box moved
    /// or changed size in between, so what the last pass published (boxes, scroll metrics) is still
    /// what a pass would publish, even when frames were drawn in between and the window is dirty.
    ///
    /// An invalidation declared paint-only (see [`App::notify_paint_only`]) leaves the stamp, as
    /// it leaves the layout: it moves no box and no extent. So does a frame that draws it, and any
    /// other build that gives every node the box it had. A frame that moves a box without an
    /// invalidation, as one that ticks an animation of a width does, moves it. The boxes of the
    /// nested engines of the atomic inlines count, as the window's own do.
    pub fn layout_stamp(&self) -> LayoutStamp {
        LayoutStamp {
            layout_invalidations: self.invalidator.layout_invalidation_count(),
            animation_frames: self.invalidator.animation_frame_count(),
            boxes: self.layout_engine.as_ref().expect("the layout engine is out only while a pass runs").box_generation(),
            nested_boxes: self.nested_box_changes,
        }
    }

    /// Where the layout node `id` of the window's engine is on the page, as a number that changes
    /// when the node, or one above it, is laid out to another box and not when a box elsewhere
    /// moves, or one inside the node. `None` for an id that the engine has freed the node of.
    ///
    /// A node of a nested engine (an atomic inline's) has no stamp: use [`LayoutStamp::same_boxes`].
    /// Meant for the id a pass published, asked after the pass: see [`Self::is_window_layout_engine`].
    pub fn box_stamp(&self, id: LayoutId) -> Option<u64> {
        self.layout_engine.as_ref().expect("the layout engine is out only while a pass runs").box_stamp(id)
    }

    /// Whether the layout ids now asked for are the window's own, not those of the nested engine of
    /// an atomic inline: only those have a [`Self::box_stamp`].
    pub fn is_window_layout_engine(&self) -> bool {
        self.borrowed_layout_engine.is_none()
    }

    /// Whether the pass being built is a layout-only one, whose frame is thrown away without
    /// painting. An element that publishes something from paint publishes it from
    /// prepaint in such a pass: see [`Window::publish_layout`].
    pub fn is_layout_pass(&self) -> bool {
        self.layout_only
    }

    /// Whether prepaint reports the boxes that paint would report: a pass that only lays out, or a
    /// patch prepared ahead of its draw, see [`Window::prepare_patch`].
    pub(crate) fn publishes_from_prepaint(&self) -> bool {
        self.layout_only || self.patch.preparing
    }

    /// In a layout-only pass, runs `publish` once the whole tree is prepainted: layout is final
    /// and every text and element has its bounds, which an element's own prepaint may not yet
    /// have for what comes after it. Does nothing in a pass that paints, where paint publishes.
    ///
    /// What a listener queued here sees is what paint would have shown it, minus the content
    /// mask, which is gone by then. A `List` that prepaints a row range and rolls it back
    /// takes what the rolled-back rows queued with it.
    ///
    /// A layout id is only good under the layout engine it was requested in, so `publish` runs
    /// under the one that was current when it was queued, which is not the window's own inside
    /// an atomic inline.
    pub fn publish_layout(&mut self, publish: impl FnOnce(&mut Window, &mut App) + 'static) {
        if self.publishes_from_prepaint() {
            // A patch that is prepared runs what it queues at once, which no recording of it has to repeat.
            if self.layout_only {
                self.note_publication();
            }
            let publication: LayoutPublication = match self.borrowed_layout_engine.clone() {
                Some(engine) => Box::new(move |window, cx| {
                    window.with_layout_engine(&engine, |window| publish(window, cx));
                }),
                None => Box::new(publish),
            };
            self.next_frame.layout_publications.push(publication);
        }
    }

    /// Lays out and prepaints the current tree into `next_frame`, and paints it when `paint`
    /// is set, then throws the frame away, so that what layout publishes outside the frame
    /// (painted bounds, scroll handle metrics, element states) is current while
    /// `rendered_frame` stays exactly as the input being dispatched found it: its dispatch
    /// tree, listeners, hitboxes, cursor styles and input handlers, and the hit test, pointer
    /// capture and tooltip that were taken from it.
    ///
    /// What the pass leaves undone is what only a presented frame needs, and the next draw
    /// does it: the window stays dirty, and views stay marked dirty and are not recorded as
    /// observers. Nothing is cached across the pass: views render in full instead of reusing
    /// their last prepaint and paint, which would move listeners out of `rendered_frame`, and
    /// the element states a view cache keeps point into the frame they were made for. Retained
    /// subtrees (see [`crate::retained`]) are skipped when the presented frame recorded them as
    /// the same, and are not replayed into the frame: their owner publishes what they reported,
    /// and their recordings stay for the draw that follows. Neither
    /// the focus path nor the input handler is touched, and no accessibility tree is built.
    ///
    /// A pass that was run for the invalidations so far is not run again, unless `again` says the
    /// reader has seen a change that is not one of them.
    fn layout_pass(&mut self, cx: &mut App, paint: bool, again: bool) -> bool {
        if cx.mode.skip_drawing() {
            return false;
        }
        if self.patch.prepared.is_some() {
            // A patch prepared for these invalidations has already laid out and published what the
            // pass would: a read is answered from it. A pass that paints, or one that follows another
            // invalidation, builds in the frame the prepared patch holds.
            if !paint && self.prepared_patch_is_current() {
                return false;
            }
            self.discard_prepared_patch(cx);
        }
        let invalidations = self.invalidator.update_count();
        if !again
            && self
                .measured_at
                .is_some_and(|(count, painted)| count == invalidations && (painted || !paint))
        {
            return false;
        }

        let arena_scope = ElementArenaScope::enter(&cx.element_arena);
        cx.entities.clear_accessed();
        debug_assert!(self.rendered_entity_stack.is_empty());
        self.requested_autoscroll = None;
        self.invalidator.mark_layout_current();

        let mouse_hit_test = self.mouse_hit_test.clone();
        let captured_hitbox = self.captured_hitbox;
        let captured_identity = self.captured_identity.clone();
        let tooltip_bounds = self.tooltip_bounds.take();
        let a11y_was_active = self.a11y.suspend();
        self.measuring = true;
        self.layout_only = !paint;
        // The draw that follows takes these from the invalidator; a subtree that read one of
        // them is not the one the last presented frame recorded.
        let pending_views = self.invalidator.take_views();
        self.retained.notified.clear();
        self.retained.notified.extend(pending_views.iter().copied());
        self.invalidator.replace_views(pending_views);

        self.build_next_frame(cx);

        self.measuring = false;
        self.layout_only = false;
        self.redraw_unsettled = false;
        self.a11y.resume(a11y_was_active);
        self.tooltip_bounds = tooltip_bounds;
        self.captured_identity = captured_identity;
        self.captured_hitbox = captured_hitbox;
        self.mouse_hit_test = mouse_hit_test;

        self.layout_engine.as_mut().unwrap().end_pass();
        self.next_frame.clear();
        self.invalidator.set_phase(DrawPhase::None);
        self.measured_at = Some((self.invalidator.update_count(), paint));
        if !paint {
            self.layout_passes += 1;
        }

        arena_scope.exit(&cx.element_arena).clear(cx);
        true
    }

    /// Lets the owner of the window ask for a layout pass before a draw. `wants` runs at the start of
    /// every draw (a patched tick has no commit to ask about); when it answers yes, the tree the draw is about to
    /// build is laid out once without painting first, unless a pass already did for these invalidations.
    /// A pass samples time at the instant of the last draw, so the owner reads where a commit put the
    /// boxes before the frame's own animation ticks moved them, as a browser measures a render apart
    /// from the animation frame that follows.
    pub fn set_commit_survey(&mut self, wants: Option<Rc<dyn Fn(&Window) -> bool>>) {
        self.commit_survey = wants;
    }

    /// Lets the owner of the window run its steps of "update the rendering" before a draw: `steps`
    /// runs first in every [`Window::draw`], before the commit survey, so what it changes (a scroll
    /// offset, the tree an event handler edits) is what that draw builds and paints. It does not run
    /// in a layout pass, nor in a draw nested in another one. None by default.
    ///
    /// Nesting is judged by the arena of a draw that is running, which the steps run before: a draw
    /// that the steps themselves cause (a handler they call reads layout, and that read draws) is
    /// not nested in another one, so it runs `steps` again. A steps function that calls into code
    /// which can draw has to guard against its own re-entry.
    ///
    /// Every draw runs them, not only the one that answers a frame request: an owner that wants
    /// them once per frame asks [`Window::drawing_for_frame_request`] and
    /// [`Window::has_pending_draw`].
    pub fn set_frame_steps(&mut self, steps: Option<Rc<dyn Fn(&mut Window, &mut App)>>) {
        self.frame_steps = steps;
    }

    /// Whether the draw that is running answers the platform's frame request (the display link),
    /// as opposed to one an update, a read or a test makes outside a frame.
    pub fn drawing_for_frame_request(&self) -> bool {
        self.drawing_for_frame_request
    }

    /// Whether something invalidated the window since its last draw, so that the frame request
    /// being served will draw.
    pub fn has_pending_draw(&self) -> bool {
        self.invalidator.is_dirty()
    }

    /// Produces a new frame and assigns it to `rendered_frame`. To actually show
    /// the contents of the new [`Scene`], use [`Self::present`].
    #[profiling::function]
    pub fn draw(&mut self, cx: &mut App) -> ArenaClearNeeded {
        if !draw_in_progress()
            && let Some(steps) = self.frame_steps.clone()
        {
            steps(self, cx);
        }
        if !draw_in_progress()
            && self.invalidator.is_dirty()
            && self.commit_survey.clone().is_some_and(|wants| wants(self))
        {
            self.layout_pass(cx, false, false);
        }

        // Drain every draw in profiler builds so a previous frame's
        // first-invalidation timestamp can't be attributed to this one.
        #[cfg(feature = "profiler")]
        let frame_dirty = self.invalidator.take_frame_dirty();
        #[cfg(feature = "profiler")]
        self.window_profiler.begin_draw();

        // Set up the per-App arena for element allocation during this draw.
        // This ensures that multiple test Apps have isolated arenas.
        let arena_scope = ElementArenaScope::enter(&cx.element_arena);

        let mut patched = None;
        let ticked = mem::take(&mut self.patch.tick);
        // The tick is taken by the patch that draws it: what is left of the frame is a list scroll, which
        // the frame the patch made is translated by, and nothing follows the clock for it.
        let mut clock_ticked = ticked;
        let mut patch_drawn = false;
        if ticked {
            // A list scroll noted before the draw is applied by the translate after the patch (or the
            // whole frame, when it declines), which both make the scene again.
            self.patch.translate_follows = self.scroll_patch.scrolled.is_some();
            let outcome = self.patch_frame(cx);
            self.patch.translate_follows = false;
            let scene_deferred = mem::take(&mut self.patch.scene_deferred);
            match outcome {
                PatchedFrame::Declined => {}
                PatchedFrame::Patched => {
                    if self.scroll_patch.scrolled.is_none() {
                        if scene_deferred {
                            self.damage.begin(&self.rendered_frame.scene);
                            self.rendered_frame.scene.rebuild_from_operations();
                            self.damage.end(&self.rendered_frame.scene);
                        }
                        #[cfg(feature = "profiler")]
                        {
                            let draw_duration = self
                                .window_profiler
                                .end_draw(frame_dirty.dirty_at, frame_dirty.invalidations);
                            self.debug_frame_overlay.record_frame(draw_duration);
                        }
                        return arena_scope.exit(&cx.element_arena);
                    }
                    (clock_ticked, patch_drawn) = (false, true);
                }
                PatchedFrame::Verify(trace) => {
                    patched = Some(trace);
                    (clock_ticked, patch_drawn) = (false, true);
                }
            }
        }
        // What was prepared for a patch that did not draw this frame is not what it shows.
        self.discard_prepared_patch(cx);

        let scrolled_view = self.scroll_patch.scrolled;
        // What the patch painted is where the list was before the scroll, and the frame built whole after it
        // is where the scroll puts the rows: the two are not compared.
        if scrolled_view.is_some() {
            patched = None;
        }
        self.classify_scroll_patch(clock_ticked, cx);
        let mut translated = None;
        match self.apply_scroll_patch(cx) {
            ScrollPatchDraw::Declined => {
                // The list was scrolled by a write that notified no view: the frame built whole
                // draws the list again.
                if let Some(view) = scrolled_view {
                    self.invalidator.queue_view(view);
                }
            }
            ScrollPatchDraw::Done => {
                self.scroll_patch.note_composed(patch_drawn);
                #[cfg(feature = "profiler")]
                {
                    let draw_duration = self
                        .window_profiler
                        .end_draw(frame_dirty.dirty_at, frame_dirty.invalidations);
                    self.debug_frame_overlay.record_frame(draw_duration);
                }
                return arena_scope.exit(&cx.element_arena);
            }
            ScrollPatchDraw::Verify(trace) => {
                self.scroll_patch.note_composed(patch_drawn);
                translated = Some(trace);
            }
        }
        self.invalidate_entities();
        cx.entities.clear_accessed();
        debug_assert!(self.rendered_entity_stack.is_empty());
        self.invalidator.set_dirty(false);
        self.invalidator.mark_layout_current();
        self.measured_at = None;
        self.requested_autoscroll = None;

        // Restore the previously-used input handler.
        // Place it back into a None slot (left by a previous .take()) so that
        // cached paint_range indices in reuse_paint find the handler at the
        // expected position.
        if let Some(input_handler) = self.platform_window.take_input_handler() {
            if let Some(slot) = self
                .rendered_frame
                .input_handlers
                .iter_mut()
                .rev()
                .find(|h| h.is_none())
            {
                *slot = Some(input_handler);
            } else {
                self.rendered_frame.input_handlers.push(Some(input_handler));
            }
        }
        // The frame that checks a patch builds every subtree, as the one a replay is compared with.
        self.retained.reference |= patched.is_some() || translated.is_some();
        if !cx.mode.skip_drawing() {
            self.build_next_frame(cx);
        }
        if patched.is_some() || translated.is_some() {
            self.retained.reference = false;
        }
        self.dirty_views.clear();
        self.next_frame.window_active = self.is_window_active();

        // Register requested input handler with the platform window.
        // Use .take() instead of .pop() to preserve Vec length, so that cached
        // paint_range indices remain valid for reuse_paint on the next frame.
        // Search backwards to find the last Some entry, since reuse_paint may
        // have copied None slots from the previous frame. (Fixes #50456)
        if let Some(input_handler) = self
            .next_frame
            .input_handlers
            .iter_mut()
            .rev()
            .find_map(|h| h.take())
        {
            self.platform_window.set_input_handler(input_handler);
        }

        self.layout_engine.as_mut().unwrap().end_frame();
        self.text_system().finish_frame();
        self.release_unused_element_states();
        self.next_frame.finish();

        self.invalidator.set_phase(DrawPhase::Focus);
        let previous_focus_path = self.rendered_frame.focus_path();
        let previous_window_active = self.rendered_frame.window_active;
        mem::swap(&mut self.rendered_frame, &mut self.next_frame);
        self.damage.frame_built(&self.rendered_frame.scene);
        self.retained.rendered_serial += 1;
        self.patch.recordings_stale = false;
        self.patch.thumb_vanished = false;
        self.patch.discarded.clear();
        self.next_frame.clear();
        self.settle_scroll_patch();
        if let Some(trace) = patched {
            self.verify_patch(trace);
        }
        if let Some(trace) = translated {
            self.verify_scroll_patch(trace);
        }
        let current_focus_path = self.rendered_frame.focus_path();
        let current_window_active = self.rendered_frame.window_active;
        let mut focus_before_listeners = self.focus;

        if previous_focus_path != current_focus_path
            || previous_window_active != current_window_active
        {
            if !previous_focus_path.is_empty() && current_focus_path.is_empty() {
                self.focus_lost_path = previous_focus_path.clone();
                self.focus_lost_listeners
                    .clone()
                    .retain(&(), |listener| listener(self, cx));
                self.focus_lost_path = SmallVec::new();
                // The focus-lost fallback (e.g. a workspace refocusing itself) may target
                // an element that isn't part of the element tree, in which case scheduling
                // a redraw below would dispatch focus-lost again, looping forever. Only
                // track focus movement caused by the focus listeners.
                focus_before_listeners = self.focus;
            }

            let event = WindowFocusEvent {
                previous_focus_path: if previous_window_active {
                    previous_focus_path
                } else {
                    Default::default()
                },
                current_focus_path: if current_window_active {
                    current_focus_path
                } else {
                    Default::default()
                },
            };
            self.focus_listeners
                .clone()
                .retain(&(), |listener| listener(&event, self, cx));
        }

        debug_assert!(self.rendered_entity_stack.is_empty());
        self.record_entities_accessed(cx);
        self.reset_cursor_style(cx);
        self.refreshing = false;
        self.invalidator.set_phase(DrawPhase::None);
        // The pass limit was reached with the tree still out of step with its layout. What was
        // built is presented, and the next frame builds from the sizes it produced.
        if mem::take(&mut self.redraw_unsettled) {
            self.refresh();
        }
        // Focus listeners may move focus (e.g. a dock forwarding focus to its active
        // panel). `Window::focus` suppresses `refresh` while a draw is in progress, so
        // schedule another frame here to render the new focus state and dispatch the
        // resulting focus events.
        if self.focus != focus_before_listeners {
            self.refresh();
        }
        self.needs_present.set(true);
        // A draw outside a frame request leaves a picture that only a frame request presents,
        // and a platform that stops its frame source when idle has to be asked for one.
        if !self.drawing_for_frame_request {
            self.platform_window.schedule_frame();
        }

        #[cfg(feature = "profiler")]
        {
            let draw_duration = self
                .window_profiler
                .end_draw(frame_dirty.dirty_at, frame_dirty.invalidations);
            self.debug_frame_overlay.record_frame(draw_duration);
        }

        // Exit the scope to obtain the arena-clear token this draw owes; the
        // scope's teardown itself happens in `ElementArenaScope::drop`.
        arena_scope.exit(&cx.element_arena)
    }

    /// Fills `next_frame` from the root view: [`Window::draw`] and [`Window::layout_pass`] differ in
    /// what they do with it afterwards.
    ///
    /// Builds again, up to [`Window::set_max_draw_passes`] times, while a pass asks for it with
    /// [`Window::request_redraw_before_present`]. A pass that is built again is discarded the way
    /// a layout pass is, so `next_frame` holds only the last one.
    fn build_next_frame(&mut self, cx: &mut App) {
        self.draw_pass = 0;
        // What the first pass left of the subtrees it replayed, while the pass that builds every
        // subtree runs in its place for the comparison.
        let mut shown: Option<(Vec<(GlobalElementId, TypeId)>, Vec<SubtreeText>, String, String, bool)> = None;
        loop {
            if shown.is_none() {
                self.draw_pass += 1;
            }
            self.redraw_before_present = false;
            self.retained.replayed.clear();
            self.retained.recorded_relocatably = 0;
            self.retained.relocated_replays = 0;
            if self.build_pass(cx) {
                match shown.take() {
                    Some((subtrees, shown, registries, frame, relocated)) => {
                        // The registries are described by what the pass that built them left.
                        let built = self.describe_replayed(&subtrees);
                        let built_registries = self.describe_registries();
                        let built_frame = self.describe_frame(relocated);
                        self.retained.reference = false;
                        self.compare_with_reference(
                            &subtrees,
                            shown,
                            built,
                            (registries, built_registries),
                            (frame, built_frame),
                        );
                        break;
                    }
                    // A pass that recorded subtrees to be put elsewhere is not built again for the
                    // comparison: the frame shown would be the build, whose recordings can only be
                    // replayed where they were made, and a page with something that replays every
                    // frame would never replay a subtree elsewhere. The frame after this one
                    // replays them, and is compared.
                    None if self.draw_pass == 1
                        && self.retained.verifier.is_some()
                        && !self.retained.replayed.is_empty()
                        && self.retained.recorded_relocatably == 0 =>
                    {
                        let subtrees = std::mem::take(&mut self.retained.replayed);
                        let described = self.describe_replayed(&subtrees);
                        let relocated = self.retained.relocated_replays > 0;
                        shown = Some((subtrees, described, self.describe_registries(), self.describe_frame(relocated), relocated));
                        self.discard_pass(cx);
                        self.retained.reference = true;
                        continue;
                    }
                    None => break,
                }
            }
            if shown.take().is_some() {
                self.retained.reference = false;
            }
            self.discard_pass(cx);
        }
        self.redraw_unsettled = mem::take(&mut self.redraw_before_present);
        self.draw_pass = 0;
    }

    /// Whether the pass being built is thrown away and built again.
    fn pass_is_abandoned(&self) -> bool {
        self.redraw_before_present && self.draw_pass < self.max_draw_passes
    }

    /// One build of `next_frame`. Returns false when the pass was abandoned before paint.
    fn build_pass(&mut self, cx: &mut App) -> bool {
        self.retained.state_pass += 1;
        self.retained.reference_passes += u64::from(self.retained.reference);
        self.retained.layout_reference_passes += u64::from(self.retained.reference && self.layout_only);
        self.captured_hitbox = None;
        let effect_groups = self.platform_window.supports_effect_groups() || self.effect_groups_forced();
        self.next_frame
            .scene
            .set_effect_groups_enabled(effect_groups);
        if !self.draw_roots(cx) {
            return false;
        }
        if self.captured_identity.is_some() && self.captured_hitbox.is_none() {
            self.captured_identity = None;
        }
        #[cfg(feature = "profiler")]
        if !self.layout_only {
            let viewport_size = self.viewport_size;
            let scale_factor = self.scale_factor();
            self.debug_frame_overlay
                .paint(&mut self.next_frame.scene, viewport_size, scale_factor);
        }
        true
    }

    /// Throws an abandoned pass away so the next one starts from what the frame before it left.
    /// What a pass publishes outside the frame stays published.
    fn discard_pass(&mut self, cx: &mut App) {
        self.layout_engine.as_mut().unwrap().end_pass();
        self.next_frame.clear();
        self.tooltip_bounds.take();
        self.requested_autoscroll = None;
        cx.entities.clear_accessed();
        self.invalidator.set_phase(DrawPhase::None);
    }

    fn record_entities_accessed(&mut self, cx: &mut App) {
        let entities = cx.entities.take_accessed();
        let handle = self.handle;
        cx.record_entities_accessed(
            handle,
            // Try moving window invalidator into the Window
            self.invalidator.clone(),
            &entities,
        );
        cx.entities.restore_accessed(entities);
    }

    fn invalidate_entities(&mut self) {
        let mut views = self.invalidator.take_views();
        self.retained.notified.clear();
        self.retained.notified.extend(views.iter().copied());
        for entity in views.drain() {
            self.mark_view_dirty(entity);
        }
        self.invalidator.replace_views(views);
    }

    #[profiling::function]
    fn present(&mut self) {
        #[cfg(feature = "profiler")]
        let _foreground_turn = profiler::journal::foreground_turn();
        #[cfg(feature = "profiler")]
        let present_start = Instant::now();
        if crate::frame_kind::enabled() {
            crate::frame_kind::note_present(self.patch.counters, &self.scroll_patch_counters());
        }
        crate::composition::present(self);
        #[cfg(feature = "profiler")]
        self.window_profiler.record_present(
            present_start,
            Instant::now(),
            self.active.get(),
            !self.next_frame_callbacks.borrow().is_empty(),
        );
        self.needs_present.set(false);
        profiling::finish_frame!();
    }

    /// Presents the current scene again without drawing or invalidating views.
    ///
    /// This is intended for stable scenes whose external GPU resources changed,
    /// such as an atlas image updated in place.
    pub fn present_cached_frame(&mut self) {
        self.damage.everything();
        self.present();
    }

    /// Presents the most recently drawn frame if it hasn't been presented yet.
    ///
    /// Benchmarks drive drawing synchronously rather than through a platform
    /// frame-request loop, so they call this after each measured update to
    /// submit the frame like production presentation would.
    #[cfg(any(feature = "bench", feature = "test-support", all(test, feature = "profiler")))]
    pub fn present_if_needed(&mut self) {
        if self.needs_present.get() {
            self.present();
        }
    }

    /// Returns a snapshot of the current input-latency histograms.
    #[cfg(feature = "profiler")]
    pub fn input_latency_snapshot(&self) -> profiler::InputLatencySnapshot {
        self.window_profiler.input_latency_snapshot()
    }

    /// Returns a snapshot of the current frame-duration histograms.
    #[cfg(feature = "profiler")]
    pub fn frame_duration_snapshot(&self) -> profiler::FrameDurationSnapshot {
        self.window_profiler.frame_duration_snapshot()
    }

    /// Returns the current mode of the debug frame overlay.
    #[cfg(feature = "profiler")]
    pub fn debug_frame_overlay_mode(&self) -> DebugFrameOverlayMode {
        self.debug_frame_overlay.mode()
    }

    /// Sets the mode of the debug frame overlay and schedules a redraw.
    #[cfg(feature = "profiler")]
    pub fn set_debug_frame_overlay_mode(&mut self, mode: DebugFrameOverlayMode) {
        self.debug_frame_overlay.set_mode(mode);
        self.refresh();
    }

    /// Advances the debug frame overlay through its hidden, frame-time-only,
    /// and detailed modes.
    #[cfg(feature = "profiler")]
    pub fn cycle_debug_frame_overlay_mode(&mut self) {
        self.set_debug_frame_overlay_mode(self.debug_frame_overlay.mode().next());
    }

    /// Clears the debug frame overlay's frame-time statistics, except for the
    /// total frame count, and schedules a redraw.
    #[cfg(feature = "profiler")]
    pub fn reset_debug_frame_overlay_stats(&mut self) {
        self.debug_frame_overlay.reset_stats();
        self.refresh();
    }

    #[cfg(feature = "profiler")]
    #[allow(missing_docs)]
    pub fn debug_frame_overlay_stats(&self) -> crate::DebugFrameOverlayStats {
        self.debug_frame_overlay.stats()
    }

    /// Returns false when the pass was abandoned before paint (see
    /// [`Window::request_redraw_before_present`]).
    fn draw_roots(&mut self, cx: &mut App) -> bool {
        debug_assert!(self.lift_lists.is_empty());
        self.invalidator.set_phase(DrawPhase::Prepaint);
        self.tooltip_bounds.take();

        self.a11y.sync_active_flag();
        if self.a11y.is_active() {
            self.a11y.begin_frame();
        }

        let _inspector_width: Pixels = rems(30.0).to_pixels(self.rem_size());
        let root_size = {
            #[cfg(any(feature = "inspector", debug_assertions))]
            {
                if self.inspector.is_some() {
                    let mut size = self.viewport_size;
                    size.width = (size.width - _inspector_width).max(px(0.0));
                    size
                } else {
                    self.viewport_size
                }
            }
            #[cfg(not(any(feature = "inspector", debug_assertions)))]
            {
                self.viewport_size
            }
        };

        // Layout all root elements. Like the root element on the web, which
        // stretches to fill the viewport unless explicitly sized, window roots
        // fill the window when their size is `auto`.
        let scale_factor = self.scale_factor();
        let mut root_element = self.root.as_ref().unwrap().clone().into_any_element();
        let root_layout_id = root_element.request_layout(self, cx);
        // The root view's `render` has run: a request it made means the layout about to be
        // computed would be of a tree that is already out of date.
        if self.pass_is_abandoned() {
            return self.abandon_roots();
        }
        self.layout_engine
            .as_mut()
            .unwrap()
            .stretch_auto_size_to_fill(root_layout_id, root_size, scale_factor);
        self.next_frame.root_layout = Some(WindowRootLayout {
            id: root_layout_id,
            engine: self.layout_engine_id(),
            size: root_size,
        });
        root_element.prepaint_as_root(Point::default(), root_size.into(), self, cx);

        #[cfg(any(feature = "inspector", debug_assertions))]
        let inspector_element = self.prepaint_inspector(_inspector_width, cx);

        self.prepaint_deferred_draws(cx);

        let mut prompt_element = None;
        let mut active_drag_element = None;
        let mut tooltip_element = None;
        if let Some(prompt) = self.prompt.take() {
            let mut element = prompt.view.any_view().into_any_element();
            let prompt_layout_id = element.request_layout(self, cx);
            self.layout_engine
                .as_mut()
                .unwrap()
                .stretch_auto_size_to_fill(prompt_layout_id, root_size, scale_factor);
            element.prepaint_as_root(Point::default(), root_size.into(), self, cx);
            prompt_element = Some(element);
            self.prompt = Some(prompt);
        } else if let Some(active_drag) = cx.active_drag.take() {
            let mut element = active_drag.view.clone().into_any_element();
            let offset = self.mouse_position() - active_drag.cursor_offset;
            element.prepaint_as_root(offset, AvailableSpace::min_size(), self, cx);
            active_drag_element = Some(element);
            cx.active_drag = Some(active_drag);
        } else {
            tooltip_element = self.prepaint_tooltip(cx);
        }

        // Layout and prepaint have produced the sizes a tree built from earlier ones may have
        // assumed. Nothing has been painted, so nothing needs to be unpainted.
        if self.pass_is_abandoned() {
            return self.abandon_roots();
        }

        if self.layout_only {
            for publish in mem::take(&mut self.next_frame.layout_publications) {
                publish(self, cx);
            }
            return true;
        }

        self.mouse_hit_test = if self.pointer_outside {
            HitTest::default()
        } else {
            self.next_frame
                .hit_test(self.mouse_position, self.dom_hit_testing)
        };

        // Now actually paint the elements.
        self.invalidator.set_phase(DrawPhase::Paint);
        root_element.paint(self, cx);

        #[cfg(any(feature = "inspector", debug_assertions))]
        self.paint_inspector(inspector_element, cx);

        self.paint_deferred_draws(cx);

        if let Some(mut prompt_element) = prompt_element {
            prompt_element.paint(self, cx);
        } else if let Some(mut drag_element) = active_drag_element {
            drag_element.paint(self, cx);
        } else if let Some(mut tooltip_element) = tooltip_element {
            tooltip_element.paint(self, cx);
        }

        #[cfg(any(feature = "inspector", debug_assertions))]
        self.paint_inspector_hitbox(cx);

        // a11y may have been activated/deactivated halfway through the frame
        let a11y_active_start_of_frame = self.a11y.is_active();
        self.a11y.sync_active_flag();
        let a11y_active_end_of_frame = self.a11y.is_active();

        let should_send_a11y_update = a11y_active_start_of_frame && a11y_active_end_of_frame;
        self.a11y.note_tree_sent(should_send_a11y_update);

        if a11y_active_start_of_frame {
            // Harvest frame metadata for the debug dump while the live window
            // and frame are still in scope.
            let frame_info = crate::window::a11y::debug::FrameDebugInfo {
                viewport_size: self.viewport_size,
                scale_factor: self.scale_factor,
                tab_stop_count: self.next_frame.tab_stops.tab_stop_count(),
            };
            // clear the builder state regardless
            let tree_update = self.a11y.end_frame(frame_info);

            if should_send_a11y_update {
                log::debug!(
                    "Sending a11y tree update: {} nodes",
                    tree_update.nodes.len()
                );
                self.platform_window.a11y_tree_update(tree_update);
            }
        }
        true
    }

    /// Ends an abandoned pass of [`Window::draw_roots`]: the a11y builder is closed and its
    /// update dropped, since the pass it describes is not the frame.
    fn abandon_roots(&mut self) -> bool {
        if self.a11y.is_active() {
            let frame_info = crate::window::a11y::debug::FrameDebugInfo {
                viewport_size: self.viewport_size,
                scale_factor: self.scale_factor,
                tab_stop_count: self.next_frame.tab_stops.tab_stop_count(),
            };
            drop(self.a11y.end_frame(frame_info));
        }
        false
    }

    fn prepaint_tooltip(&mut self, cx: &mut App) -> Option<AnyElement> {
        // Use indexing instead of iteration to avoid borrowing self for the duration of the loop.
        for tooltip_request_index in (0..self.next_frame.tooltip_requests.len()).rev() {
            let Some(Some(tooltip_request)) = self
                .next_frame
                .tooltip_requests
                .get(tooltip_request_index)
                .cloned()
            else {
                log::error!("Unexpectedly absent TooltipRequest");
                continue;
            };
            let mut element = tooltip_request.tooltip.view.clone().into_any_element();
            let mouse_position = tooltip_request.tooltip.mouse_position;
            let tooltip_size = element.layout_as_root(AvailableSpace::min_size(), self, cx);

            let mut tooltip_bounds =
                Bounds::new(mouse_position + point(px(1.), px(1.)), tooltip_size);
            let window_bounds = Bounds {
                origin: Point::default(),
                size: self.viewport_size(),
            };

            if tooltip_bounds.right() > window_bounds.right() {
                let new_x = mouse_position.x - tooltip_bounds.size.width - px(1.);
                if new_x >= Pixels::ZERO {
                    tooltip_bounds.origin.x = new_x;
                } else {
                    tooltip_bounds.origin.x = cmp::max(
                        Pixels::ZERO,
                        tooltip_bounds.origin.x - tooltip_bounds.right() - window_bounds.right(),
                    );
                }
            }

            if tooltip_bounds.bottom() > window_bounds.bottom() {
                let new_y = mouse_position.y - tooltip_bounds.size.height - px(1.);
                if new_y >= Pixels::ZERO {
                    tooltip_bounds.origin.y = new_y;
                } else {
                    tooltip_bounds.origin.y = cmp::max(
                        Pixels::ZERO,
                        tooltip_bounds.origin.y - tooltip_bounds.bottom() - window_bounds.bottom(),
                    );
                }
            }

            // It's possible for an element to have an active tooltip while not being painted (e.g.
            // via the `visible_on_hover` method). Since mouse listeners are not active in this
            // case, instead update the tooltip's visibility here.
            let is_visible =
                (tooltip_request.tooltip.check_visible_and_update)(tooltip_bounds, self, cx);
            if !is_visible {
                continue;
            }

            self.with_absolute_element_offset(tooltip_bounds.origin, |window| {
                element.prepaint(window, cx)
            });

            self.tooltip_bounds = Some(TooltipBounds {
                id: tooltip_request.id,
                bounds: tooltip_bounds,
            });
            return Some(element);
        }
        None
    }

    fn prepaint_deferred_draws(&mut self, cx: &mut App) {
        assert_eq!(self.element_id_stack.len(), 0);
        debug_assert!(self.hitbox_parent_stack.is_empty());
        // A deferred layer is painted above everything, so nothing in it joins a stacking context
        // of the tree it was deferred from.
        assert!(self.lift_lists.is_empty());

        // Process deferred draws in multiple rounds to support nesting.
        // Each round processes all current deferred draws, which may push new ones.
        //
        // The draws are processed in place rather than being moved out of
        // `next_frame.deferred_draws`: `prepaint_index` snapshots that vector's
        // length, so any prepaint range recorded during a round (view caches,
        // nested deferred draws) must index the same vector `reuse_prepaint`
        // slices on the next frame. Moving the draws out and re-appending them
        // shifts the indices of nested draws, causing reused subtrees to graft
        // the wrong deferred draws and panic in the dispatch tree.
        let mut round_start = 0;
        let mut depth = 0;
        loop {
            let round_end = self.next_frame.deferred_draws.len();
            if round_start == round_end {
                break;
            }
            // Limit maximum nesting depth to prevent infinite loops.
            assert!(depth < 10, "Exceeded maximum (10) deferred depth");
            depth += 1;

            // Sort this round by priority.
            let mut traversal_order = (round_start..round_end).collect::<SmallVec<[usize; 8]>>();
            traversal_order.sort_by_key(|ix| self.next_frame.deferred_draws[*ix].priority);

            for deferred_draw_ix in traversal_order {
                let (
                    element,
                    parent_node,
                    current_view,
                    rem_size,
                    absolute_offset,
                    positioned_frame,
                    prepaint_range,
                    visibility,
                    layout_engine,
                    space,
                ) = {
                    let deferred_draw = &mut self.next_frame.deferred_draws[deferred_draw_ix];
                    self.element_id_stack
                        .clone_from(&deferred_draw.context.element_id_stack);
                    self.text_style_stack
                        .clone_from(&deferred_draw.context.text_style_stack);
                    (
                        deferred_draw.element.take(),
                        deferred_draw.parent_node,
                        deferred_draw.context.current_view,
                        deferred_draw.context.rem_size,
                        deferred_draw.absolute_offset,
                        deferred_draw.positioned_frame,
                        deferred_draw.prepaint_range.clone(),
                        deferred_draw.context.visibility,
                        deferred_draw.layout_engine.clone(),
                        (
                            deferred_draw.transforms.clone(),
                            deferred_draw.in_window_space,
                            deferred_draw.content_mask,
                        ),
                    )
                };
                self.next_frame.dispatch_tree.set_active_node(parent_node);

                let prepaint_start = self.prepaint_index();
                if let Some(mut element) = element {
                    debug_assert!(self.positioned_frames.is_empty());
                    self.positioned_frames.extend(positioned_frame);
                    let ((), accessed_entities) = cx.detect_accessed_entities(|cx| {
                        self.with_layout_engine_if(layout_engine.as_ref(), |window| {
                            window.with_rendered_view(current_view, |window| {
                                window.with_visibility(visibility, |window| {
                                    window.with_rem_size(Some(rem_size), |window| {
                                        window.with_deferred_space(&space.0, space.1, space.2, |window| {
                                            window.with_absolute_element_offset(absolute_offset, |window| {
                                                element.prepaint(window, cx);
                                            });
                                        });
                                    });
                                });
                            });
                        });
                    });
                    self.positioned_frames.clear();
                    self.next_frame.deferred_draws[deferred_draw_ix].accessed_entities =
                        accessed_entities;
                    self.next_frame.deferred_draws[deferred_draw_ix].element = Some(element);
                } else {
                    cx.entities.extend_accessed(
                        self.next_frame.deferred_draws[deferred_draw_ix]
                            .accessed_entities
                            .iter()
                            .copied(),
                    );
                    self.reuse_prepaint(prepaint_range);
                }
                let prepaint_end = self.prepaint_index();
                self.next_frame.deferred_draws[deferred_draw_ix].prepaint_range =
                    prepaint_start..prepaint_end;
            }

            self.element_id_stack.clear();
            self.text_style_stack.clear();
            round_start = round_end;
        }
    }

    fn paint_deferred_draws(&mut self, cx: &mut App) {
        assert_eq!(self.element_id_stack.len(), 0);

        // Paint all deferred draws in priority order.
        // Since prepaint has already processed nested deferreds, we just paint them all.
        if self.next_frame.deferred_draws.len() == 0 {
            return;
        }

        let traversal_order = self.deferred_draw_traversal_order();
        let mut deferred_draws = mem::take(&mut self.next_frame.deferred_draws);
        for deferred_draw_ix in traversal_order {
            let mut deferred_draw = &mut deferred_draws[deferred_draw_ix];
            self.element_id_stack
                .clone_from(&deferred_draw.context.element_id_stack);
            self.next_frame
                .dispatch_tree
                .set_active_node(deferred_draw.parent_node);

            let paint_start = self.paint_index();
            let content_mask = deferred_draw.content_mask;
            if let Some(element) = deferred_draw.element.as_mut() {
                let ((), accessed_entities) = cx.detect_accessed_entities(|cx| {
                    self.with_layout_engine_if(deferred_draw.layout_engine.as_ref(), |window| {
                        window.with_rendered_view(deferred_draw.context.current_view, |window| {
                            window.with_visibility(deferred_draw.context.visibility, |window| {
                                window.with_deferred_space(
                                    &deferred_draw.transforms,
                                    deferred_draw.in_window_space,
                                    content_mask,
                                    |window| {
                                        window.with_rem_size(Some(deferred_draw.context.rem_size), |window| {
                                            element.paint(window, cx);
                                        });
                                    },
                                )
                            })
                        })
                    })
                });
                deferred_draw.accessed_entities.extend(accessed_entities);
            } else {
                self.reuse_paint(deferred_draw.paint_range.clone());
            }
            let paint_end = self.paint_index();
            deferred_draw.paint_range = paint_start..paint_end;
        }
        self.next_frame.deferred_draws = deferred_draws;
        self.element_id_stack.clear();
    }

    /// Runs `f` as a deferred draw is prepainted and painted: inside the transforms it was
    /// deferred inside, so that it is still the element in place, or with none when it is in
    /// window space. `mask` is in window space.
    fn with_deferred_space<R>(
        &mut self,
        transforms: &[AmbientTransform],
        in_window_space: bool,
        mask: Option<ContentMask<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        debug_assert!(self.transform_stack.is_empty() && self.deferral_site.is_none());
        let flat = !in_window_space
            && transforms.last().is_some_and(|ambient| {
                ambient.kind == TransformKind::General && ambient.matrix.inverse().is_none()
            });
        if in_window_space {
            self.deferral_site = transforms.last().cloned();
        } else {
            self.transform_stack.extend_from_slice(transforms);
        }
        // The window mask a flat transform sets is not part of what a draw deferred inside it
        // captured, so it paints nothing here as well.
        let result = self.with_optional_window_mask(flat.then(ContentMask::default), |window| {
            window.with_optional_window_mask(mask, f)
        });
        self.transform_stack.clear();
        self.deferral_site = None;
        result
    }

    fn with_optional_window_mask<R>(
        &mut self,
        mask: Option<ContentMask<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        match mask {
            Some(mask) => self.with_window_content_mask(mask, f),
            None => f(self),
        }
    }

    fn deferred_draw_traversal_order(&mut self) -> SmallVec<[usize; 8]> {
        let deferred_count = self.next_frame.deferred_draws.len();
        let mut sorted_indices = (0..deferred_count).collect::<SmallVec<[_; 8]>>();
        sorted_indices.sort_by_key(|ix| self.next_frame.deferred_draws[*ix].priority);
        sorted_indices
    }

    pub(crate) fn prepaint_index(&self) -> PrepaintStateIndex {
        PrepaintStateIndex {
            hitboxes_index: self.next_frame.hitboxes.len(),
            tooltips_index: self.next_frame.tooltip_requests.len(),
            deferred_draws_index: self.next_frame.deferred_draws.len(),
            dispatch_tree_index: self.next_frame.dispatch_tree.len(),
            accessed_element_states_index: self.next_frame.accessed_element_states.len(),
            layout_publications_index: self.next_frame.layout_publications.len(),
            scrollers_index: self.next_frame.scrollers.len(),
            retained_recordings_index: self.next_frame.retained_recordings.len(),
            line_layout_index: self.text_system.layout_index(),
            hitbox_parent: self.hitbox_parent_stack.last().copied(),
        }
    }

    pub(crate) fn reuse_prepaint(&mut self, range: Range<PrepaintStateIndex>) {
        self.reuse_prepaint_with(range, None, true);
    }

    /// [`Self::reuse_prepaint`], taking the hitboxes from `recorded` instead of from the range of
    /// the rendered frame when it is `Some`: a recording that must outlive the frame's reordering
    /// of its hitboxes holds them by value.
    ///
    /// The element states the range accessed are kept when `carry_states`. A retained subtree
    /// leaves that to its owner of states (see [`StateOwner`]).
    pub(crate) fn reuse_prepaint_with(
        &mut self,
        range: Range<PrepaintStateIndex>,
        recorded: Option<(&RecordedHitboxes, Option<&(Point<Pixels>, ContentMask<Pixels>)>)>,
        carry_states: bool,
    ) {
        // Hitboxes keep their ids across frames but the enclosing hitbox is re-inserted, with a
        // new id, every time its element prepaints. The reused hitboxes that hung off the old
        // enclosing hitbox move to the current one.
        let current_parent = self.hitbox_parent_stack.last().copied();
        let stale_parent = range.start.hitbox_parent;
        self.next_frame.hitboxes_changed();
        match recorded {
            Some((recorded, relocated)) => {
                self.insert_recorded_hitboxes(recorded, current_parent, relocated)
            }
            None => self.next_frame.hitboxes.extend(
                self.rendered_frame.hitboxes[range.start.hitboxes_index..range.end.hitboxes_index]
                    .iter()
                    .cloned()
                    .map(|mut hitbox| {
                        if hitbox.parent == stale_parent {
                            hitbox.parent = current_parent;
                        }
                        hitbox
                    }),
            ),
        }
        self.next_frame.tooltip_requests.extend(
            self.rendered_frame.tooltip_requests
                [range.start.tooltips_index..range.end.tooltips_index]
                .iter_mut()
                .map(|request| request.take()),
        );
        if carry_states {
            self.carry_element_states(
                range.start.accessed_element_states_index..range.end.accessed_element_states_index,
            );
        }
        self.text_system
            .reuse_layouts(range.start.line_layout_index..range.end.line_layout_index);

        let reused_subtree = self.next_frame.dispatch_tree.reuse_subtree(
            range.start.dispatch_tree_index..range.end.dispatch_tree_index,
            &mut self.rendered_frame.dispatch_tree,
            self.focus,
        );

        if reused_subtree.contains_focus() {
            self.next_frame.focus = self.focus;
        }

        self.next_frame
            .scrollers
            .extend_from_slice(&self.rendered_frame.scrollers[range.start.scrollers_index..range.end.scrollers_index]);

        self.next_frame.deferred_draws.extend(
            self.rendered_frame.deferred_draws
                [range.start.deferred_draws_index..range.end.deferred_draws_index]
                .iter()
                .map(|deferred_draw| DeferredDraw {
                    context: deferred_draw.context.clone(),
                    parent_node: reused_subtree.refresh_node_id(deferred_draw.parent_node),
                    positioned_frame: deferred_draw.positioned_frame,
                    content_mask: deferred_draw.content_mask,
                    transforms: deferred_draw.transforms.clone(),
                    in_window_space: deferred_draw.in_window_space,
                    priority: deferred_draw.priority,
                    element: None,
                    layout_engine: deferred_draw.layout_engine.clone(),
                    absolute_offset: deferred_draw.absolute_offset,
                    prepaint_range: deferred_draw.prepaint_range.clone(),
                    paint_range: deferred_draw.paint_range.clone(),
                    accessed_entities: deferred_draw.accessed_entities.clone(),
                }),
        );
    }

    pub(crate) fn paint_index(&self) -> PaintIndex {
        PaintIndex {
            scene_index: self.next_frame.scene.len(),
            mouse_listeners_index: self.next_frame.mouse_listeners.len(),
            root_key_listeners_index: self.next_frame.root_key_listeners.len(),
            input_handlers_index: self.next_frame.input_handlers.len(),
            cursor_styles_index: self.next_frame.cursor_styles.len(),
            accessed_element_states_index: self.next_frame.accessed_element_states.len(),
            tab_handle_index: self.next_frame.tab_stops.paint_index(),
            #[cfg(any(test, feature = "test-support"))]
            debug_bounds_index: self.next_frame.debug_bounds_log.len(),
            line_layout_index: self.text_system.layout_index(),
        }
    }

    pub(crate) fn reuse_paint(&mut self, range: Range<PaintIndex>) {
        self.reuse_paint_with(range, None, true, true);
    }

    /// [`Self::reuse_paint`], taking the tab stops from `recorded` instead of from the range of
    /// the rendered frame when it is `Some`: the stacking context that holds a recording moves
    /// the tab stops it painted about once it is done.
    ///
    /// The element states the range accessed are kept when `carry_states`, see
    /// [`Self::reuse_prepaint_with`].
    pub(crate) fn reuse_paint_with(
        &mut self,
        range: Range<PaintIndex>,
        recorded_tab_stops: Option<&[TabStopOperation]>,
        from_scene: bool,
        carry_states: bool,
    ) {
        self.next_frame.cursor_styles.extend(
            self.rendered_frame.cursor_styles
                [range.start.cursor_styles_index..range.end.cursor_styles_index]
                .iter()
                .cloned(),
        );
        self.next_frame.input_handlers.extend(
            self.rendered_frame.input_handlers
                [range.start.input_handlers_index..range.end.input_handlers_index]
                .iter_mut()
                .map(|handler| handler.take()),
        );
        self.next_frame.mouse_listeners.extend(
            self.rendered_frame.mouse_listeners
                [range.start.mouse_listeners_index..range.end.mouse_listeners_index]
                .iter_mut()
                .map(|listener| listener.take()),
        );
        self.next_frame.root_key_listeners.extend(
            self.rendered_frame.root_key_listeners
                [range.start.root_key_listeners_index..range.end.root_key_listeners_index]
                .iter_mut()
                .map(|listener| listener.take()),
        );
        if carry_states {
            self.carry_element_states(
                range.start.accessed_element_states_index..range.end.accessed_element_states_index,
            );
        }
        self.next_frame.tab_stops.replay(match recorded_tab_stops {
            Some(operations) => operations,
            None => {
                &self.rendered_frame.tab_stops.insertion_history
                    [range.start.tab_handle_index..range.end.tab_handle_index]
            }
        });
        #[cfg(any(test, feature = "test-support"))]
        if from_scene {
            for (selector, bounds) in &self.rendered_frame.debug_bounds_log
                [range.start.debug_bounds_index..range.end.debug_bounds_index]
            {
                self.next_frame.insert_debug_bounds(selector.clone(), *bounds);
            }
        }

        self.text_system
            .reuse_layouts(range.start.line_layout_index..range.end.line_layout_index);
        if from_scene {
            self.next_frame.scene.replay(
                range.start.scene_index..range.end.scene_index,
                &self.rendered_frame.scene,
            );
        }
    }

    /// Push a text style onto the stack, and call a function with that style active.
    /// Use [`Window::text_style`] to get the current, combined text style. This method
    /// should only be called as part of element drawing.
    pub fn with_text_style<F, R>(&mut self, style: Option<TextStyleRefinement>, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.invalidator.debug_assert_paint_or_prepaint();
        if let Some(style) = style {
            self.text_style_stack.push(style);
            let result = f(self);
            self.text_style_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// The visibility the element being drawn inherits, which is `Visibility::Hidden` inside a
    /// hidden element unless a nearer one is `Visible`.
    pub fn visibility(&self) -> Visibility {
        self.visibility
    }

    /// Call a function with `visibility` as the inherited one. While it is `Hidden` nothing the
    /// function paints reaches the scene, though the elements keep their layout. This method
    /// should only be called as part of element drawing.
    pub fn with_visibility<R>(
        &mut self,
        visibility: Visibility,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        let previous = mem::replace(&mut self.visibility, visibility);
        self.sync_scene_hidden();
        let result = f(self);
        self.visibility = previous;
        self.sync_scene_hidden();
        result
    }

    /// The scene drops primitives while the visibility is hidden and while the element being drawn
    /// is faded out to nothing: a `visible` element inside an `opacity: 0` one shows no more than
    /// the one it is inside, and the other way round.
    fn sync_scene_hidden(&mut self) {
        let hidden = self.visibility == Visibility::Hidden || self.element_opacity == 0.;
        self.next_frame.scene.set_hidden(hidden);
    }

    /// Whether what is painted now reaches no scene, because the visibility is hidden or the element
    /// is faded out to nothing. A painter returns before it looks up a glyph or an image that would
    /// only be dropped.
    #[inline]
    pub(crate) fn paints_nothing(&self) -> bool {
        self.next_frame.scene.is_hidden()
    }

    /// [`Self::with_faded_out`] if `faded_out`, else just `f`.
    pub(crate) fn with_faded_out_if<R>(&mut self, faded_out: bool, f: impl FnOnce(&mut Self) -> R) -> R {
        if faded_out { self.with_faded_out(f) } else { f(self) }
    }

    /// Call a function with the element faded out to nothing (`opacity: 0`). Unlike an effect
    /// group that is thrown away when it ends, the scene takes none of what `f` paints, while
    /// everything else it does, like hitboxes, listeners and cursor styles, goes on.
    pub(crate) fn with_faded_out<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        let previous = mem::replace(&mut self.element_opacity, 0.);
        self.sync_scene_hidden();
        let result = f(self);
        self.element_opacity = previous;
        self.sync_scene_hidden();
        result
    }

    /// Updates the cursor style at the platform level. This method should only be called
    /// during the paint phase of element drawing.
    pub fn set_cursor_style(&mut self, style: CursorStyle, hitbox: &Hitbox) {
        self.invalidator.debug_assert_paint();
        self.next_frame.cursor_styles.push(CursorStyleRequest {
            hitbox_id: Some(hitbox.id),
            style,
        });
    }

    /// Updates the cursor style for the entire window at the platform level. A cursor
    /// style using this method will have precedence over any cursor style set using
    /// `set_cursor_style`. This method should only be called during the paint
    /// phase of element drawing.
    pub fn set_window_cursor_style(&mut self, style: CursorStyle) {
        self.invalidator.debug_assert_paint();
        self.next_frame.cursor_styles.push(CursorStyleRequest {
            hitbox_id: None,
            style,
        })
    }

    /// Sets a tooltip to be rendered for the upcoming frame. This method should only be called
    /// during the paint phase of element drawing.
    pub fn set_tooltip(&mut self, tooltip: AnyTooltip) -> TooltipId {
        self.invalidator.debug_assert_prepaint();
        let id = TooltipId(post_inc(&mut self.next_tooltip_id.0));
        self.next_frame
            .tooltip_requests
            .push(Some(TooltipRequest { id, tooltip }));
        id
    }

    /// Invoke the given function with the given content mask after intersecting it
    /// with the current mask. This method should only be called during element drawing.
    // This function is called in a highly recursive manner in editor
    // prepainting, make sure its inlined to reduce the stack burden
    #[inline]
    pub fn with_content_mask<R>(
        &mut self,
        mask: Option<ContentMask<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        if let Some(mask) = mask {
            if let Some(ambient) = self.transform_stack.last() {
                let (kind, offset) = (ambient.kind, ambient.offset);
                return self.with_transformed_content_mask(kind, offset, mask, f);
            }
            self.with_window_content_mask(mask, f)
        } else {
            f(self)
        }
    }

    #[inline]
    fn with_window_content_mask<R>(
        &mut self,
        mask: ContentMask<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let mask = mask.intersect(&self.content_mask());
        if mask.is_rounded() && self.retained.relocation.is_some() {
            self.note_rounded_mask(mask);
        }
        self.scroll_patch_note_clip();
        self.content_mask_stack.push(mask);
        let result = f(self);
        self.content_mask_stack.pop();
        result
    }

    /// [`Window::with_content_mask`] inside a transform, where `mask` is in the local space of
    /// the element. Under a translation the window mask takes it, moved by the rounded
    /// translation; under a general transform the window mask stays what it is, since its
    /// rectangle is not one in the local space, and the mask joins the local clip.
    fn with_transformed_content_mask<R>(
        &mut self,
        kind: TransformKind,
        offset: Point<Pixels>,
        mask: ContentMask<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        match kind {
            TransformKind::Translation => self.with_window_content_mask(mask.translated(offset), f),
            TransformKind::General => {
                let previous = self.set_local_clip(|clip| {
                    Some(match clip {
                        Some(clip) => mask.intersect(&clip),
                        None => mask,
                    })
                });
                let result = f(self);
                self.set_local_clip(|_| previous);
                result
            }
        }
    }

    /// `mask`, from the local space of what is being painted, in window space, or `None` when
    /// a general transform leaves it no window-space rectangle.
    fn window_space_mask(&self, mask: ContentMask<Pixels>) -> Option<ContentMask<Pixels>> {
        match self.transform_stack.last() {
            None => Some(mask),
            Some(ambient) => match ambient.kind {
                TransformKind::Translation => Some(mask.translated(ambient.offset)),
                TransformKind::General => None,
            },
        }
    }

    /// Replaces the local clip of the innermost transform with what `change` makes of it and
    /// returns the old one.
    fn set_local_clip(
        &mut self,
        change: impl FnOnce(Option<ContentMask<Pixels>>) -> Option<ContentMask<Pixels>>,
    ) -> Option<ContentMask<Pixels>> {
        let Some(ambient) = self.transform_stack.last_mut() else {
            panic!("a local clip needs a transform");
        };
        let previous = ambient.local_clip;
        ambient.local_clip = change(previous);
        previous
    }

    /// Runs `f` with `matrix` applied to everything painted and prepainted in it: `matrix` takes
    /// the local space of the elements inside to the space they are in now, in logical pixels,
    /// and composes onto the transform already in effect.
    ///
    /// Inside a transform that only translates by whole device pixels, nothing is drawn
    /// transformed: the translation moves the bounds after they are snapped, so the output is the
    /// same pixels as the content placed there, and masks pushed inside are moved into window
    /// space. Inside any other transform, a translation by a fraction of a device pixel included,
    /// primitives carry the matrix and the shaders draw them through it: a box is where layout
    /// snaps it, moved by exactly the translation, as Chrome draws the paint offset of a
    /// transformed element and its transform.
    ///
    /// The clips follow one model. [`Window::content_mask`] is always in window space and is not
    /// changed by a general transform, so what is painted is still cut by the hardware clip and
    /// the rounded coverage at the window position. A mask pushed with
    /// [`Window::with_content_mask`] inside a general transform goes into a separate local clip,
    /// in the local space, which the shader evaluates with the local position. When a general
    /// transform is entered inside another one with a local clip, the clip is mapped into the
    /// new local space exactly if `matrix` only scales and moves; otherwise it is replaced by its
    /// bounding box in window space, intersected into the window mask, with its corner radii
    /// dropped. That makes deeply nested rotations under a clipping rotated ancestor clip to the
    /// bounding box of the ancestor's clip.
    ///
    /// A matrix that flattens the plane paints nothing.
    ///
    /// The matrix may be a homography (a bottom row other than `0 0 1`): primitives carry it, the
    /// shaders draw them through it with perspective-correct interpolation and what is behind the
    /// eye is not drawn, and a pointer is mapped back through its inverse with the divide by `W`,
    /// missing where that is at the horizon or behind the eye. The text inside is rasterized at a
    /// scale and drawn through the matrix, never rasterized through its linear part.
    pub fn with_transform<R>(
        &mut self,
        matrix: TransformationMatrix,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.with_transform_animating(matrix, false, f)
    }

    /// [`Window::with_transform`] for a transform that `animating` says is being animated. The
    /// text inside it, and inside any transform in it, is then rasterized upright at a scale that
    /// holds across a range of matrices (see [`animating_raster_scale`]) and drawn through the
    /// matrix, where inside a static transform it is rasterized through the matrix itself.
    pub fn with_transform_animating<R>(
        &mut self,
        matrix: TransformationMatrix,
        animating: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.with_element_space(
            ElementSpace {
                matrix: Matrix3d::from_2d(&matrix),
                animating,
                ..ElementSpace::default()
            },
            f,
        )
    }

    /// [`Window::with_transform`] for an element's whole [`ElementSpace`]: a 4x4 transform, the
    /// `perspective` it puts in front of its children, and its `transform-style` and
    /// `backface-visibility`.
    ///
    /// The transform of an element that is not in a 3D rendering context (its parent's
    /// `transform-style` is flat) is flattened onto the plane of the transform around it: the
    /// matrix the element's primitives are drawn through is that of the parent times the z = 0 plane of
    /// the element's 4x4, with the parent's `perspective` in front of it. When the parent
    /// has `preserve-3d`, the element is a plane of the parent's 3D rendering context: the 4x4s of the
    /// chain multiply out, and are flattened once, at the primitives. The context starts at the first
    /// element of the chain whose parent is flat, and what is in it is drawn in paint order, not
    /// sorted by depth, and not cut where planes intersect.
    ///
    /// An element with `backface-visibility: hidden` draws nothing, and is not hit, nor is anything in
    /// it, while the 4x4 it has accumulated within its 3D rendering context shows its back (see
    /// [`Matrix3d::shows_backface`]).
    pub fn with_element_space<R>(&mut self, space: ElementSpace, f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        let parent = self.transform_stack.last();
        let parent_shapes_children = parent.is_some_and(|parent| parent.preserve_3d || parent.child_perspective.is_some());
        if space.matrix.is_identity() && !space.preserve_3d && !space.backface_hidden && space.child_perspective.is_none() && !parent_shapes_children {
            return f(self);
        }
        let parent_matrix = self.transform();
        let carried_clip = parent.and_then(|parent| parent.local_clip);
        let entered = self.enter_space(&space);
        let (accumulated, composed, step, hidden, outer) =
            (entered.accumulated, entered.matrix, entered.step, entered.hidden, entered.outer);

        let scale_factor = self.scale_factor();
        let whole_device_pixels = composed.is_translation()
            && composed.translation().iter().all(|axis| {
                let device = axis * scale_factor;
                (device - device.round()).abs() < WHOLE_DEVICE_PIXEL_TOLERANCE
            });
        let animating = space.animating || parent.is_some_and(|parent| parent.animating);
        let (kind, offset, device_offset) = if whole_device_pixels {
            let device = point(
                ScaledPixels((composed.translation()[0] * scale_factor).round()),
                ScaledPixels((composed.translation()[1] * scale_factor).round()),
            );
            let offset = point(Pixels(device.x.0 / scale_factor), Pixels(device.y.0 / scale_factor));
            (TransformKind::Translation, offset, device)
        } else {
            (TransformKind::General, Point::default(), Point::default())
        };

        let flat = kind == TransformKind::General && composed.inverse().is_none();
        let mut local_clip = None;
        let mut window_clip = (flat || hidden).then(ContentMask::default);
        if let Some(clip) = carried_clip {
            // The clip is in the plane of the parent; a plane of the same 3D context is somewhere else
            // in space, so the clip goes to the window as its bounding box.
            let in_new_space = match (kind, step.and_then(|step| step.inverse())) {
                (TransformKind::General, Some(inverse)) => clip.mapped_exactly(&inverse),
                _ => None,
            };
            match in_new_space {
                Some(mapped) => local_clip = Some(mapped),
                None => {
                    let in_window = clip.mapped_loosely(&parent_matrix);
                    window_clip = Some(match window_clip {
                        Some(flat) => flat.intersect(&in_window),
                        None => in_window,
                    });
                }
            }
        }

        let hit_space = match kind {
            TransformKind::Translation => {
                let mut to_window = TransformationMatrix::unit();
                to_window.rows[0][2] = offset.x.0;
                to_window.rows[1][2] = offset.y.0;
                HitSpace::new(to_window)
            }
            TransformKind::General => HitSpace::new(composed),
        };
        self.transform_stack.push(AmbientTransform {
            matrix: composed,
            kind,
            offset,
            device_offset,
            local_clip,
            space: Rc::new(hit_space),
            animating,
            outer,
            accumulated,
            preserve_3d: space.preserve_3d,
            child_perspective: space.child_perspective,
            hidden,
        });
        let result = match window_clip {
            Some(clip) => self.with_window_content_mask(clip, f),
            None => f(self),
        };
        self.transform_stack.pop();
        result
    }

    /// What entering `space` inside the transform in effect makes of the ambient transform.
    fn enter_space(&self, space: &ElementSpace) -> Entered {
        let parent = self.transform_stack.last();
        let own = match parent.and_then(|parent| parent.child_perspective) {
            Some(perspective) => perspective.compose(space.matrix),
            None => space.matrix,
        };
        let (outer, accumulated, step) = match parent {
            Some(parent) if parent.preserve_3d => (parent.outer, parent.accumulated.compose(own), None),
            _ => (self.transform(), own, Some(own.flatten())),
        };
        Entered {
            outer,
            matrix: outer.compose(accumulated.flatten()),
            hidden: parent.is_some_and(|parent| parent.hidden)
                || (space.backface_hidden && accumulated.shows_backface()),
            accumulated,
            step,
        }
    }

    pub(crate) fn ambient_key(&self) -> Option<AmbientKey> {
        self.transform_stack.last().map(|ambient| AmbientKey {
            matrix: ambient.matrix,
            kind: ambient.kind,
            local_clip: ambient.local_clip,
            // Only a general transform rasterizes text by it.
            animating: ambient.animating && ambient.kind == TransformKind::General,
            outer: ambient.outer,
            accumulated: ambient.accumulated,
            preserve_3d: ambient.preserve_3d,
            child_perspective: ambient.child_perspective,
            hidden: ambient.hidden,
        })
    }

    /// The transform in effect, from the local space of what is being painted to the window, in
    /// logical pixels. The unit matrix outside [`Window::with_transform`].
    pub fn transform(&self) -> TransformationMatrix {
        self.transform_stack
            .last()
            .map_or_else(TransformationMatrix::unit, |ambient| ambient.matrix)
    }

    /// Whether `bounds`, in the local space of what is being painted, can show under the clips
    /// around it. The content mask is in window space, so a box that a transform moved is
    /// tested where the window has it, and not where it was laid out: a glyph in a box moved
    /// by -80 inside an `overflow: hidden` is under a mask that moved with it.
    pub fn reaches_content_mask(&self, bounds: Bounds<Pixels>) -> bool {
        let Some(ambient) = self.transform_stack.last() else {
            return bounds.intersects(&self.content_mask().bounds);
        };
        // How far a box reaches under perspective is not one number; it is not culled.
        if ambient.kind == TransformKind::General && !ambient.matrix.is_affine() {
            return true;
        }
        if !ambient.bounds_in_window(bounds).intersects(&self.content_mask().bounds) {
            return false;
        }
        match (ambient.kind, &ambient.local_clip) {
            (TransformKind::General, Some(clip)) => bounds.intersects(&clip.bounds),
            _ => true,
        }
    }

    /// The clip a general transform in effect keeps in its local space, as the window has it: the
    /// bounding box of its corners. `None` outside a general transform, and when it has no clip
    /// (a translation moves its masks into the window mask).
    pub fn local_clip_in_window(&self) -> Option<Bounds<Pixels>> {
        let ambient = self.transform_stack.last()?;
        let clip = ambient.local_clip.as_ref()?;
        Some(ambient.bounds_in_window(clip.bounds))
    }

    /// `bounds`, in the local space of what is being painted, as the window has them: moved by
    /// the rounded translation, or the bounding box of the transformed corners.
    pub(crate) fn bounds_in_window(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        match self.transform_stack.last() {
            None => bounds,
            Some(ambient) => ambient.bounds_in_window(bounds),
        }
    }

    /// `bounds` in the local space of the place the window-space deferred draw being prepainted
    /// was deferred from, as the window has them. Unchanged outside such a draw. This is the box
    /// `getBoundingClientRect` reports for an element a portal's content belongs to.
    pub(crate) fn bounds_from_deferral_site(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        match &self.deferral_site {
            None => bounds,
            Some(ambient) => ambient.bounds_in_window(bounds),
        }
    }

    /// `bounds`, in the window, as the local space of what is being prepainted has them: the
    /// bounding box of the corners taken back through the transform. `None` when the transform
    /// flattens the plane, where nothing is painted.
    pub(crate) fn window_bounds_in_local(&self, bounds: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
        match self.transform_stack.last() {
            None => Some(bounds),
            Some(ambient) => match ambient.kind {
                TransformKind::Translation => {
                    Some(Bounds::new(bounds.origin - ambient.offset, bounds.size))
                }
                TransformKind::General => ambient.matrix.inverse().map(|inverse| inverse.bounding_box(bounds)),
            },
        }
    }

    /// What a primitive painted now carries of the ambient transform.
    #[inline]
    fn placement(&self) -> Placement {
        let Some(ambient) = self.transform_stack.last() else {
            return Placement::default();
        };
        match ambient.kind {
            TransformKind::Translation => Placement {
                offset: ambient.device_offset,
                ..Placement::default()
            },
            TransformKind::General => Placement {
                offset: Point::default(),
                transformation: ambient.matrix.scaled(self.scale_factor()),
                local_clip: ambient
                    .local_clip
                    .map_or_else(ContentMask::unbounded, |clip| clip.scale(self.scale_factor())),
                general: true,
                logical: ambient.matrix,
                animating: ambient.animating,
            },
        }
    }

    /// Like [`Window::with_content_mask`], but the clip is exactly the intersection of the two
    /// masks, which a single rounded rectangle cannot always be: where one mask's straight edge
    /// cuts through the other's rounded corner, or their corner radii differ in shape, the
    /// intersection is not a rounded rectangle (see [`ContentMask::intersection_is_exact`]).
    ///
    /// When it is not one, `f` is painted as an offscreen group under the current mask, with
    /// `mask` in place of it on every primitive, so the primitives are cut by `mask`'s shape and
    /// the group's composite is cut by the current mask's. That costs one offscreen pass, paid
    /// only then. Without renderer support for groups, the clip stays the approximate
    /// intersection.
    ///
    /// Boxes inside `f` that escape the clip (see [`Window::with_escaped_content_mask`]) would
    /// widen the group past the current mask and lose it for the rest of `f`, so a caller that
    /// knows of one inside uses [`Window::with_content_mask`] instead.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn with_exact_content_mask<R>(
        &mut self,
        mask: Option<ContentMask<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint();
        let Some(mask) = mask else {
            return f(self);
        };
        // The exact intersection needs both masks in one space, which a general transform has
        // none of; there the local clip is the approximate intersection.
        let Some(window_mask) = self.window_space_mask(mask) else {
            return self.with_content_mask(Some(mask), f);
        };
        let current = self.content_mask();
        if !self.next_frame.scene.effect_groups_enabled() || self.clip_is_exact(&window_mask, &current) {
            return self.with_content_mask(Some(mask), f);
        }
        let effect = GroupEffect {
            exact_clip: true,
            ..GroupEffect::default()
        };
        self.with_effect_group(effect, None, |window| window.with_replaced_content_mask(window_mask, f))
    }

    /// Like [`Window::with_content_mask`] for the prepaint of a clip, but a hitbox inserted
    /// inside is clipped by `mask` and the current mask each, not by their approximate
    /// intersection, when [`ContentMask::intersection_is_exact`] says that would differ. The
    /// pointer then misses exactly where the clip cuts, which costs nothing unless a nested clip
    /// cuts the corner of another.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn with_exact_hit_mask<R>(
        &mut self,
        mask: Option<ContentMask<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();
        let Some(mask) = mask else {
            return f(self);
        };
        let Some(window_mask) = self.window_space_mask(mask) else {
            return self.with_content_mask(Some(mask), f);
        };
        let current = self.content_mask();
        // Inside an inexact clip the approximate mask of a hitbox is not consulted for its
        // corners, so every clip that rounds one has to be in the list from there on.
        let exact = self.exact_clips.is_none() && self.clip_is_exact(&window_mask, &current);
        if exact {
            return self.with_content_mask(Some(mask), f);
        }
        let previous = self.exact_clips.take();
        let outer = match previous.clone() {
            Some(clips) => Some(clips),
            None => Some(Rc::new(ExactClips {
                mask: current,
                outer: None,
                from_surroundings: true,
            })),
        };
        self.exact_clips = Some(Rc::new(ExactClips {
            mask: window_mask,
            outer,
            from_surroundings: false,
        }));
        let result = self.with_content_mask(Some(mask), f);
        self.exact_clips = previous;
        result
    }

    /// [`Window::with_exact_content_mask`] unless `escape_inside`, otherwise
    /// [`Window::with_content_mask`]: the paint of an element's `overflow` clip, `escape_inside`
    /// being whether prepaint found a box inside it that escapes the clip.
    pub(crate) fn with_overflow_clip<R>(
        &mut self,
        mask: Option<ContentMask<Pixels>>,
        escape_inside: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if escape_inside {
            self.with_content_mask(mask, f)
        } else {
            self.with_exact_content_mask(mask, f)
        }
    }

    /// Notes during prepaint that a box is placed outside the clip around it. It is what
    /// [`Window::escapes_prepainted`] counts.
    ///
    /// The box that is the root of the subtree being recorded or patched is counted as well as the
    /// others, for the clip around it to know, and apart too: the root of a patch unit is never
    /// replayed under the clip it escapes, so it does not make its own recording unusable.
    pub(crate) fn note_escape(&mut self, layout_id: LayoutId, escaped: &ContentMask<Pixels>, derived: bool) {
        let mut clip = self.content_mask().bounds;
        let mut escaped = escaped.bounds;
        // The region of a subtree recorded to be put elsewhere stands in for the content mask
        // around it, which is what a box escapes. A mask cut from the region is cut from that.
        if let Some(relocation) = self.retained.relocation.as_ref().filter(|relocation| relocation.regional()) {
            clip = clip.intersect(&relocation.ambient.bounds);
            if derived {
                escaped = escaped.intersect(&relocation.ambient.bounds);
            }
        }
        if clip.union(&escaped) != clip {
            self.escapes_prepainted = self.escapes_prepainted.wrapping_add(1);
            if self.root_escape == Some(layout_id) {
                self.root_escapes_prepainted = self.root_escapes_prepainted.wrapping_add(1);
            }
        }
    }

    /// A number that changes whenever a box prepainted after the last reading escaped the clip it
    /// is in, so a clip that reads it before and after prepainting its children knows whether one
    /// of them did.
    pub(crate) fn escapes_prepainted(&self) -> u32 {
        self.escapes_prepainted
    }

    /// Invoke the given function with the given content mask in place of the current one, not
    /// intersected with it. A box that escapes the overflow clip of its ancestors is drawn with
    /// this. This method should only be called during element drawing.
    pub fn with_replaced_content_mask<R>(
        &mut self,
        mask: ContentMask<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.with_replaced_mask(mask, false, f)
    }

    /// [`Window::with_replaced_content_mask`] where `derived` says that the mask comes from the
    /// content masks inside the subtree being recorded in a region of its own (see
    /// [`crate::Retained::relocatable`]), and so is cut by the content mask around the region where
    /// the recording is put, as the masks inside it are.
    fn with_replaced_mask<R>(
        &mut self,
        mask: ContentMask<Pixels>,
        derived: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        let mask = self.cut_derived(mask, derived);
        self.next_frame.scene.begin_replaced(derived);
        self.content_mask_stack.push(mask);
        self.begin_escaped_prepaint(derived);
        let result = f(self);
        self.end_escaped_prepaint(derived);
        self.content_mask_stack.pop();
        self.next_frame.scene.end_replaced();
        result
    }

    fn cut_derived(&self, mask: ContentMask<Pixels>, derived: bool) -> ContentMask<Pixels> {
        match self.paint_cut {
            Some(cut) if derived => mask.intersect(&cut),
            _ => mask,
        }
    }

    /// Like [`Window::with_replaced_content_mask`] for the paint of a box that escaped its
    /// ancestors' clip. An effect group (opacity, filter, mask, clip path) around it composites
    /// the box with the rest of the group, so the group is widened to the box's mask instead of
    /// cutting the box to the mask it started with. `derived` is as for
    /// [`Window::with_replaced_mask`].
    pub(crate) fn with_escaped_content_mask<R>(
        &mut self,
        mask: ContentMask<Pixels>,
        derived: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let scale_factor = self.scale_factor();
        let mask = self.cut_derived(mask, derived);
        self.next_frame.scene.begin_replaced(derived);
        self.next_frame.scene.widen_groups(ContentMask {
            bounds: self.cover_bounds(mask.bounds),
            corner_radii: mask.corner_radii.scale(scale_factor),
            corner_radii_y: mask.corner_radii_y.scale(scale_factor),
        });
        let result = self.with_replaced_mask(mask, derived, f);
        self.next_frame.scene.end_replaced();
        result
    }

    /// Runs `f`, the drawing of the children of a positioned element, so that its content mask and
    /// element offset are what an absolutely positioned descendant escapes to. Call it inside the
    /// element's own overflow mask and scroll offset.
    pub(crate) fn with_positioned_frame<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.with_frame(false, f)
    }

    /// [`Self::with_positioned_frame`] for an element that may also have layout containment
    /// (`contains_fixed`), which makes the frame the one that `position: fixed` descendants are
    /// placed in.
    pub(crate) fn with_frame<R>(
        &mut self,
        contains_fixed: bool,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();
        let content_mask = self.content_mask();
        let element_offset = self.element_offset();
        let fixed = if contains_fixed {
            Some((content_mask, element_offset))
        } else {
            self.positioned_frames.last().and_then(|frame| frame.fixed)
        };
        let frame = PositionedFrame {
            content_mask,
            element_offset,
            fixed,
        };
        self.positioned_frames.push(frame);
        let result = f(self);
        self.positioned_frames.pop();
        result
    }

    /// The content mask and element offset a box that escapes to `escape` is drawn with.
    pub(crate) fn escape_frame(&self, escape: Escape) -> (ContentMask<Pixels>, Point<Pixels>) {
        self.note_escape_frame(escape);
        let viewport = ContentMask::from_bounds(Bounds::new(Point::default(), self.viewport_size));
        match escape {
            Escape::Viewport => match self.positioned_frames.last().and_then(|frame| frame.fixed.as_ref()) {
                Some((content_mask, element_offset)) => (*content_mask, *element_offset),
                None => (viewport, Point::default()),
            },
            Escape::ContainingBlock => match self.positioned_frames.last() {
                Some(frame) => (frame.content_mask, frame.element_offset),
                None => (viewport, Point::default()),
            },
        }
    }

    /// Whether a positioned element prepainted now is handed over to a stacking context.
    pub(crate) fn lifting(&self) -> bool {
        matches!(self.lift_lists.last(), Some(Some(_)))
    }

    /// The ordinal the stacking context that elements are handed to now gives the next one, or 0
    /// when there is none.
    pub(crate) fn ambient_lift_ordinal(&self) -> u32 {
        match self.lift_lists.last() {
            Some(Some(list)) => list.next_ordinal,
            _ => 0,
        }
    }

    /// How many lists of elements handed to a stacking context are open, and which of them are
    /// stacking contexts (the last 64 of them) and which layout roots.
    pub(crate) fn lift_shape(&self) -> (usize, u64) {
        let bits = self
            .lift_lists
            .iter()
            .rev()
            .take(64)
            .enumerate()
            .fold(0u64, |bits, (at, list)| bits | (u64::from(list.is_some()) << at));
        (self.lift_lists.len(), bits)
    }

    /// Whether the element being prepainted is inside a stacking context, however many layout
    /// roots away. What is recorded by position in `Frame::hitboxes` and in the tab stop log is
    /// then moved when the context finishes.
    pub(crate) fn in_stacking_context(&self) -> bool {
        self.lift_lists.iter().any(Option::is_some)
    }

    /// Runs `f`, the prepaint of a layout root, so that nothing it prepaints is lifted out of it.
    pub(crate) fn with_lift_barrier<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_prepaint();
        self.lift_lists.push(None);
        let result = f(self);
        let barrier = self.lift_lists.pop();
        debug_assert!(matches!(barrier, Some(None)));
        result
    }

    /// Starts the stacking context whose children are about to be prepainted. Pair with
    /// [`Window::end_stacking_context`].
    pub(crate) fn begin_stacking_context(&mut self) {
        self.invalidator.debug_assert_prepaint();
        self.lift_lists.push(Some(LiftList::default()));
    }

    /// Ends the context started last and returns its lifted elements in paint order. Their
    /// hitboxes go where hit testing must find them: those below the in-flow content right
    /// after `children_hitboxes_start`, the hitboxes of everything the context prepainted, and
    /// those above it at the end.
    pub(crate) fn end_stacking_context(
        &mut self,
        children_hitboxes_start: usize,
    ) -> Vec<LiftedElement> {
        self.invalidator.debug_assert_prepaint();
        let mut entries = match self.lift_lists.pop() {
            Some(Some(list)) => list.entries,
            _ => panic!("end_stacking_context without begin_stacking_context"),
        };
        sort_lifted(&mut entries);
        let first_above = entries.partition_point(|entry| entry.z < 0);
        let hitboxes = &mut self.next_frame.hitboxes;
        let mut below = Vec::new();
        for entry in &mut entries[..first_above] {
            below.append(&mut entry.hitboxes);
        }
        for entry in &mut entries[first_above..] {
            hitboxes.append(&mut entry.hitboxes);
        }
        hitboxes.splice(children_hitboxes_start..children_hitboxes_start, below);
        self.next_frame.hitboxes_changed();
        entries
    }

    /// Call before prepainting an element whose parent will hand it to the stacking context, so
    /// that it counts in tree order before the elements inside it.
    pub(crate) fn begin_lift(&mut self) -> LiftTicket {
        self.invalidator.debug_assert_prepaint();
        let list = match self.lift_lists.last_mut() {
            Some(Some(list)) => list,
            _ => panic!("begin_lift outside a stacking context"),
        };
        let ordinal = list.next_ordinal;
        list.next_ordinal += 1;
        self.retained.pending_hole = None;
        self.lifts_open += 1;
        LiftTicket {
            ordinal,
            hitboxes_start: self.next_frame.hitboxes.len(),
            runs_start: self.next_frame.scroll.run_count(),
            scroll_owner: None,
        }
    }

    /// Hands the prepainted `element` to the stacking context with its hitboxes, and returns the
    /// ordinal its parent identifies it by. Call where the element was prepainted: what is
    /// captured here is what its parent's children are painted with.
    pub(crate) fn finish_lift(&mut self, ticket: LiftTicket, z: i32, element: AnyElement) -> u32 {
        self.invalidator.debug_assert_prepaint();
        self.lifts_open -= 1;
        let hitboxes = self.next_frame.hitboxes.split_off(ticket.hitboxes_start);
        self.next_frame.hitboxes_changed();
        let hole = self.retained.pending_hole.take();
        let owners = self.lift_owners(ticket.ordinal);
        // A recording in a region of its own keeps what the element paints in the region too (a regional
        // cell), to put it where the recording is moved. The build a replay is compared with, and a
        // culled subtree, are not replayed from the frame.
        let open = self.retained.relocation.as_ref();
        let recordable = open.is_none_or(Relocation::regional);
        let cell = (hole.is_none() && !owners.is_empty() && recordable).then(|| {
            let descendants = self.ambient_lift_ordinal() - (ticket.ordinal + 1);
            Rc::new(PlainPaint::new(descendants, open.map(Relocation::reopened)))
        });
        // The build a replay is compared with keeps no cell, but the owners are still told what the element paints: what
        // they keep of it outside the frame is compared with what the replay put back, which the build that recorded it made
        // under their notice. A culled subtree is recorded and compared without it.
        let told = cell.is_some() || (hole.is_none() && open.is_some_and(|open| open.direct && !open.culled));
        let content_mask = self.content_mask();
        let entry = LiftedElement {
            scroll_owner: ticket.scroll_owner,
            content: LiftedContent::Element(element),
            z,
            ordinal: ticket.ordinal,
            hitboxes,
            context: PaintContext::capture(self),
            transforms: self.transform_stack.clone(),
            content_mask,
            uncut_mask: content_mask,
            derived_mask: self.content_mask_is_derived(),
            cut: None,
            image_cache: self.image_cache_stack.last().cloned(),
            hole,
            owners: if told { owners } else { SmallVec::new() },
            cell,
        };
        match self.lift_lists.last_mut() {
            Some(Some(list)) => list.entries.push(entry),
            _ => unreachable!("begin_lift checked for the list"),
        }
        ticket.ordinal
    }

    /// Starts the paint of the content of a stacking context. Pair with
    /// [`Window::end_lift_paint`].
    pub(crate) fn begin_lift_paint(&mut self) {
        self.invalidator.debug_assert_paint();
        self.lift_paints.push(LiftedTabStops {
            start: self.next_frame.tab_stops.paint_index(),
            ..Default::default()
        });
    }

    /// Notes that the parent painting now skips the lifted element `ordinal`, which is where it
    /// belongs in tab order.
    pub(crate) fn mark_lifted(&mut self, ordinal: u32) {
        self.invalidator.debug_assert_paint();
        let position = self.next_frame.tab_stops.paint_index();
        let lifted = self
            .lift_paints
            .last_mut()
            .expect("a lifted element is skipped while its stacking context paints");
        lifted.markers.push(LiftedMarker {
            within: lifted.painting,
            position,
            ordinal,
        });
    }

    /// How many lifted elements the stacking context being painted has seen skipped so far.
    pub(crate) fn lift_marker_count(&self) -> usize {
        self.lift_paints.last().map_or(0, |lifted| lifted.markers.len())
    }

    /// Puts the tab stops that `children`, painted from log position `start` on, registered back
    /// in document order. See [`TabStopMap::restore_children_order`].
    pub(crate) fn restore_children_tab_order(&mut self, start: usize, children: &[PaintedChild]) {
        self.invalidator.debug_assert_paint();
        self.next_frame
            .tab_stops
            .restore_children_order(start, children, self.lift_paints.last_mut());
    }

    /// Ends the paint of a stacking context whose in-flow children registered the tab stops in
    /// `in_flow`, and puts the tab stops of the lifted elements where they belong.
    pub(crate) fn end_lift_paint(&mut self, in_flow: Range<usize>) {
        self.invalidator.debug_assert_paint();
        let mut lifted = self
            .lift_paints
            .pop()
            .expect("end_lift_paint without begin_lift_paint");
        lifted.in_flow = Some(in_flow);
        self.next_frame.tab_stops.restore_lifted_order(&lifted);
    }

    /// Paints an element that was lifted out of the tree as it would have been painted from its
    /// place there. `context_node` is the dispatch node of the stacking context painting it, made
    /// the active node again afterwards.
    pub(crate) fn paint_lifted(
        &mut self,
        entry: &mut LiftedElement,
        context_node: DispatchNodeId,
        cx: &mut App,
    ) {
        self.invalidator.debug_assert_paint();
        self.notify_lift_owners(&entry.owners, true, cx);
        let tab_stops_start = self.next_frame.tab_stops.paint_index();
        let outer = self
            .lift_paints
            .last_mut()
            .expect("a lifted element is painted by its stacking context")
            .painting
            .replace(entry.ordinal);
        mem::swap(
            &mut self.element_id_stack,
            &mut entry.context.element_id_stack,
        );
        mem::swap(
            &mut self.text_style_stack,
            &mut entry.context.text_style_stack,
        );
        mem::swap(&mut self.transform_stack, &mut entry.transforms);
        let current_view = entry.context.current_view;
        let rem_size = entry.context.rem_size;
        let visibility = entry.context.visibility;
        let content_mask = entry.content_mask;
        let uncut_mask = entry.uncut_mask;
        let derived_mask = entry.derived_mask;
        let cell = entry.cell.as_deref();
        let regional = cell.is_some_and(PlainPaint::is_regional);
        // A regional cell is painted under masks that nothing cuts, and what it painted is put
        // under the content mask around its region and not under the mask of the box it was handed
        // over under: a box that escapes that box's clip is cut by the clip it escapes to, which
        // the operations hold, and not by the clip it left.
        let emitted_mask = match entry.cut {
            Some(cut) if regional && derived_mask => cut,
            _ => content_mask,
        };
        let outer_cut = entry.cut.filter(|_| !regional).map(|cut| self.paint_cut.replace(cut));
        let image_cache = entry.image_cache.take();
        let scroll_ops = entry.scroll_owner.map(|owner| (owner, self.next_frame.scene.len()));
        let content = &mut entry.content;
        let owners = &entry.owners;
        let ordinal = entry.ordinal;
        self.with_rendered_view(current_view, |window| {
            window.with_visibility(visibility, |window| {
                window.with_rem_size(Some(rem_size), |window| {
                    window.with_image_cache(image_cache, |window| {
                        window.with_replaced_mask(emitted_mask, derived_mask, |window| match content {
                            LiftedContent::Element(element) => match cell {
                                Some(cell) => window.record_plain_paint(
                                    cell,
                                    ordinal,
                                    owners,
                                    (uncut_mask, derived_mask),
                                    cx,
                                    |window, cx| element.paint(window, cx),
                                ),
                                None => element.paint(window, cx),
                            },
                            LiftedContent::Replay(replay) => {
                                let replay = replay.take().expect("a lifted element is painted once");
                                replay(window, cx)
                            }
                        })
                    })
                })
            })
        });
        if let Some(outer_cut) = outer_cut {
            self.paint_cut = outer_cut;
        }
        if let Some((owner, start)) = scroll_ops {
            self.scroll_patch_lifted_painted(owner, start);
        }
        mem::swap(&mut self.transform_stack, &mut entry.transforms);
        mem::swap(
            &mut self.element_id_stack,
            &mut entry.context.element_id_stack,
        );
        mem::swap(
            &mut self.text_style_stack,
            &mut entry.context.text_style_stack,
        );
        let tab_stops_end = self.next_frame.tab_stops.paint_index();
        let lifted = self.lift_paints.last_mut().expect("checked above");
        lifted.painting = outer;
        lifted
            .painted
            .push((entry.ordinal, tab_stops_start..tab_stops_end));
        self.next_frame.dispatch_tree.set_active_node(context_node);
        self.notify_lift_owners(&entry.owners, false, cx);
    }

    /// Updates the global element offset relative to the current offset. This is used to implement
    /// scrolling. This method should only be called during the prepaint phase of element drawing.
    pub fn with_element_offset<R>(
        &mut self,
        offset: Point<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();

        if offset.is_zero() {
            return f(self);
        };

        let abs_offset = self.element_offset() + offset;
        self.with_absolute_element_offset(abs_offset, f)
    }

    /// Updates the global element offset based on the given offset. This is used to implement
    /// drag handles and other manual painting of elements. This method should only be called during
    /// the prepaint phase of element drawing.
    pub fn with_absolute_element_offset<R>(
        &mut self,
        offset: Point<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();
        self.element_offset_stack.push(offset);
        let result = f(self);
        self.element_offset_stack.pop();
        result
    }

    /// Runs `f`, the prepaint of an element placed at `origin`, the window position its layout
    /// puts it at before it is snapped to a device pixel, as an atomic inline is placed on its
    /// line. A box is painted where its position rounds half up to a device pixel, as Chrome
    /// paints one, and [`Self::layout_unsnapped_bounds`] keeps the fraction: the element offset
    /// is the device pixel and [`Self::element_origin_phase`] is what is left of `origin`. This
    /// method should only be called during the prepaint phase of element drawing.
    pub fn with_unsnapped_element_origin<R>(
        &mut self,
        origin: Point<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        let snapped = origin.map(|c| px(round_half_up(c.0 * scale_factor) / scale_factor));
        self.origin_phase_stack.push(origin - snapped);
        let result = self.with_absolute_element_offset(snapped, f);
        self.origin_phase_stack.pop();
        result
    }

    /// Runs `f`, the prepaint of a layout root placed at `origin`, the window position a block
    /// flow puts it at before it is snapped to a device pixel, such as a row of a list. The root
    /// is painted at the device pixel `origin` rounds half up to, and the edges of it and of
    /// everything below it snap from `origin` itself, as the edges of a box in a block at a
    /// fractional position do: two roots that touch at `origin` and `origin + height` touch
    /// when painted. [`Self::layout_unsnapped_bounds`] reports from `origin`. This method should
    /// only be called during the prepaint phase of element drawing.
    pub fn with_fractional_element_origin<R>(
        &mut self,
        origin: Point<Pixels>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        let snapped = origin.map(|c| px(round_half_up(c.0 * scale_factor) / scale_factor));
        self.root_seed = Some((origin - snapped).map(|c| px(c.0 * scale_factor)));
        // The seed puts the fraction in the layout engine, which `layout_unsnapped_bounds`
        // reads: an enclosing atomic inline's own fraction must not be added to it again.
        self.origin_phase_stack.push(Point::default());
        let result = self.with_absolute_element_offset(snapped, f);
        self.origin_phase_stack.pop();
        self.root_seed = None;
        result
    }

    /// Runs `f`, in which the first element to be prepainted or painted is told that the transform
    /// around it stretches it by `scale` (x and y). It paints its own corner radii and box shadows
    /// divided by that, so that they come out the size it asked for on the screen, as Motion's
    /// scale correctors do for a layout animation. The boxes inside it are stretched along with
    /// it. This method should only be called during the prepaint and paint phases of element
    /// drawing.
    pub fn with_projection_scale<R>(&mut self, scale: [f32; 2], f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.projection_scale = Some(scale);
        let result = f(self);
        self.projection_scale = None;
        result
    }

    pub(crate) fn take_projection_scale(&mut self) -> Option<[f32; 2]> {
        self.projection_scale.take()
    }

    /// Hands the layout root being prepainted the fraction of its origin that
    /// [`Self::with_fractional_element_origin`] holds, if it holds one.
    pub(crate) fn seed_layout_root(&mut self, layout_id: LayoutId) {
        if let Some(seed) = self.root_seed.take() {
            self.layout_engine
                .as_mut()
                .unwrap()
                .set_origin_seed(layout_id, seed.map(|c| c.0).into());
        }
    }

    /// How far the atomic inline being prepainted is from the device pixel it is painted on, see
    /// [`Self::with_unsnapped_element_origin`]. Zero outside one.
    pub(crate) fn element_origin_phase(&self) -> Point<Pixels> {
        self.origin_phase_stack.last().copied().unwrap_or_default()
    }

    /// Paints `f` as a group that is composited as a whole with `effect`: its opacity, filters,
    /// mask and clip path apply to everything `f` paints, not to each primitive. `reserved` pins
    /// the group's place in the stacking order to those bounds rather than to what it covers
    /// once finished. Without renderer support only the opacity applies, per primitive.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    ///
    /// Inside a transform, `effect` is in the local space and the group is composited in the
    /// window: the content is drawn through the matrix, so the group covers the bounding box of
    /// what it paints. A `clip-path` is mapped through the matrix. The `backdrop-filter` is
    /// clipped to the exact outline of the element's box, rotated with it, and the blur of a
    /// filter is scaled by the matrix (see [`ResolvedFilter::through`]).
    pub fn with_effect_group<R>(
        &mut self,
        mut effect: GroupEffect,
        reserved: Option<Bounds<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint();
        let content_mask = self.snapped_content_mask();
        let placement = self.placement();
        let reserved = reserved.map(|bounds| {
            if placement.general {
                self.cover_bounds(self.bounds_in_window(bounds))
            } else {
                placement.shift(self.cover_bounds(bounds))
            }
        });
        self.place_group_effect(&placement, &mut effect);
        self.next_frame
            .scene
            .start_group(effect, content_mask, reserved);
        self.caret.ambient_effects += 1;
        let result = f(self);
        self.caret.ambient_effects -= 1;
        self.next_frame.scene.end_group();
        result
    }

    /// Moves what an effect holds in the local space into the window. The layers of a mask are
    /// not touched: they were made by painters that put them where they go.
    fn place_group_effect(&self, placement: &Placement, effect: &mut GroupEffect) {
        if placement.general {
            effect.reference_transformation = placement.transformation;
            let centre = effect.reference.center();
            let filter_matrix = placement.transformation.linearized_at(centre.x.0, centre.y.0);
            for filter in effect.filters.iter_mut().chain(&mut effect.backdrop_filters) {
                *filter = filter.through(&filter_matrix);
            }
            if let Some(clip_path) = &mut effect.clip_path {
                *clip_path = clip_path.transformed(&placement.transformation);
            }
        } else if placement.offset != Point::default() {
            effect.reference.origin = effect.reference.origin + placement.offset;
            if let Some(clip_path) = &mut effect.clip_path {
                clip_path.translate(Point::new(placement.offset.x.0, placement.offset.y.0));
            }
        }
    }

    /// Runs `f` while keeping a copy of every glyph it paints. The first group opened inside with
    /// [`GroupEffect::text_mask`] is multiplied by those glyphs' alpha once `f` is done, which is
    /// how `background-clip: text` fills text with a background.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn with_text_clip<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_paint();
        self.next_frame.scene.start_text_clip();
        self.caret.ambient_effects += 1;
        let result = f(self);
        self.caret.ambient_effects -= 1;
        self.next_frame.scene.end_text_clip();
        result
    }

    pub(crate) fn with_element_opacity<R>(
        &mut self,
        opacity: Option<f32>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.invalidator.debug_assert_paint_or_prepaint();

        let Some(opacity) = opacity else {
            return f(self);
        };

        let previous_opacity = self.element_opacity;
        self.element_opacity = previous_opacity * opacity;
        let result = f(self);
        self.element_opacity = previous_opacity;
        result
    }

    /// Perform prepaint on child elements in a "retryable" manner, so that any side effects
    /// of prepaints can be discarded before prepainting again. This is used to support autoscroll
    /// where we need to prepaint children to detect the autoscroll bounds, then adjust the
    /// element offset and prepaint again. See [`crate::List`] for an example. This method should only be
    /// called during the prepaint phase of element drawing.
    pub fn transact<T, U>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, U>) -> Result<T, U> {
        self.invalidator.debug_assert_prepaint();
        let index = self.prepaint_index();
        let result = f(self);
        if result.is_err() {
            self.next_frame.hitboxes.truncate(index.hitboxes_index);
            self.next_frame.hitboxes_changed();
            self.next_frame
                .tooltip_requests
                .truncate(index.tooltips_index);
            self.next_frame
                .deferred_draws
                .truncate(index.deferred_draws_index);
            self.next_frame
                .dispatch_tree
                .truncate(index.dispatch_tree_index);
            self.next_frame
                .accessed_element_states
                .truncate(index.accessed_element_states_index);
            self.next_frame
                .layout_publications
                .truncate(index.layout_publications_index);
            self.next_frame.scrollers.truncate(index.scrollers_index);
            // What a retained subtree recorded in the attempt indexes the vectors truncated above.
            for (key, origin) in self
                .next_frame
                .retained_recordings
                .drain(index.retained_recordings_index..)
            {
                self.element_states.remove(&key);
                origin.drop_placement();
            }
            self.text_system.truncate_layouts(index.line_layout_index);
        }
        result
    }

    /// When you call this method during [`Element::prepaint`], containing elements will attempt to
    /// scroll to cause the specified bounds to become visible. When they decide to autoscroll, they will call
    /// [`Element::prepaint`] again with a new set of bounds. See [`crate::List`] for an example of an element
    /// that supports this method being called on the elements it contains. This method should only be
    /// called during the prepaint phase of element drawing.
    pub fn request_autoscroll(&mut self, bounds: Bounds<Pixels>) {
        self.invalidator.debug_assert_prepaint();
        self.retained.autoscroll_requests = self.retained.autoscroll_requests.wrapping_add(1);
        self.requested_autoscroll = Some(bounds);
    }

    /// This method can be called from a containing element such as [`crate::List`] to support the autoscroll behavior
    /// described in [`Self::request_autoscroll`].
    pub fn take_autoscroll(&mut self) -> Option<Bounds<Pixels>> {
        self.invalidator.debug_assert_prepaint();
        self.requested_autoscroll.take()
    }

    /// Asynchronously load an asset, if the asset hasn't finished loading this will return None.
    /// Your view will be re-drawn once the asset has finished loading.
    ///
    /// Note that the multiple calls to this method will only result in one `Asset::load` call at a
    /// time.
    pub fn use_asset<A: Asset>(&mut self, source: &A::Source, cx: &mut App) -> Option<A::Output> {
        let (task, is_first) = cx.fetch_asset::<A>(source);
        task.clone().now_or_never().or_else(|| {
            self.note_pending_asset();
            if is_first {
                let entity_id = self.current_view();
                self.spawn(cx, {
                    let task = task.clone();
                    async move |cx| {
                        task.await;

                        cx.on_next_frame(move |_, cx| {
                            cx.notify(entity_id);
                        });
                    }
                })
                .detach();
            }

            None
        })
    }

    /// Asynchronously load an asset, if the asset hasn't finished loading or doesn't exist this will return None.
    /// Your view will not be re-drawn once the asset has finished loading.
    ///
    /// Note that the multiple calls to this method will only result in one `Asset::load` call at a
    /// time.
    pub fn get_asset<A: Asset>(&mut self, source: &A::Source, cx: &mut App) -> Option<A::Output> {
        let (task, _) = cx.fetch_asset::<A>(source);
        let output = task.now_or_never();
        if output.is_none() {
            self.note_pending_asset();
        }
        output
    }

    /// Says that what is being drawn read an asset that has not loaded, so a retained subtree it is
    /// in is not final and is built again next frame.
    pub(crate) fn note_pending_asset(&mut self) {
        self.retained.pending_assets = self.retained.pending_assets.wrapping_add(1);
    }
    /// Obtain the current element offset. This method should only be called during the
    /// prepaint phase of element drawing.
    pub fn element_offset(&self) -> Point<Pixels> {
        self.invalidator.debug_assert_prepaint();
        self.element_offset_stack
            .last()
            .copied()
            .unwrap_or_default()
    }

    /// Obtain the current element opacity. This method should only be called during the
    /// prepaint phase of element drawing.
    #[inline]
    pub(crate) fn element_opacity(&self) -> f32 {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.element_opacity
    }

    /// Obtain the current content mask. This method should only be called during element drawing.
    pub fn content_mask(&self) -> ContentMask<Pixels> {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.content_mask_stack
            .last()
            .cloned()
            .unwrap_or_else(|| {
                ContentMask::from_bounds(Bounds {
                    origin: Point::default(),
                    size: self.viewport_size,
                })
            })
    }

    /// Provide elements in the called function with a new namespace in which their identifiers must be unique.
    /// This can be used within a custom element to distinguish multiple sets of child elements.
    pub fn with_element_namespace<R>(
        &mut self,
        element_id: impl Into<ElementId>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.element_id_stack.push(element_id.into());
        let result = f(self);
        self.element_id_stack.pop();
        result
    }

    /// Use a piece of state that exists as long this element is being rendered in consecutive frames.
    pub fn use_keyed_state<S: 'static>(
        &mut self,
        key: impl Into<ElementId>,
        cx: &mut App,
        init: impl FnOnce(&mut Self, &mut Context<S>) -> S,
    ) -> Entity<S> {
        let current_view = self.current_view();
        self.with_global_id(key.into(), |global_id, window| {
            window.with_element_state(global_id, |state: Option<Entity<S>>, window| {
                if let Some(state) = state {
                    (state.clone(), state)
                } else {
                    let new_state = cx.new(|cx| init(window, cx));
                    cx.observe(&new_state, move |_, cx| {
                        cx.notify(current_view);
                    })
                    .detach();
                    (new_state.clone(), new_state)
                }
            })
        })
    }

    /// Use a piece of state that exists as long this element is being rendered in consecutive frames, without needing to specify a key
    ///
    /// NOTE: This method uses the location of the caller to generate an ID for this state.
    ///       If this is not sufficient to identify your state (e.g. you're rendering a list item),
    ///       you can provide a custom ElementID using the `use_keyed_state` method.
    #[track_caller]
    pub fn use_state<S: 'static>(
        &mut self,
        cx: &mut App,
        init: impl FnOnce(&mut Self, &mut Context<S>) -> S,
    ) -> Entity<S> {
        self.use_keyed_state(
            ElementId::CodeLocation(*core::panic::Location::caller()),
            cx,
            init,
        )
    }

    /// Updates or initializes state for an element with the given id that lives across multiple
    /// frames. If an element with this ID existed in the rendered frame, its state will be passed
    /// to the given closure. The state returned by the closure will be stored so it can be referenced
    /// when drawing the next frame. This method should only be called as part of element drawing.
    pub fn with_element_state<S, R>(
        &mut self,
        global_id: &GlobalElementId,
        f: impl FnOnce(Option<S>, &mut Self) -> (R, S),
    ) -> R
    where
        S: 'static,
    {
        self.invalidator.debug_assert_paint_or_prepaint();

        let probe = (global_id.clone(), TypeId::of::<S>());
        let existing = self.element_states.remove_entry(&probe);
        // `with_global_id` builds the id again at every call, so `global_id` shares no storage with
        // the one the state map holds. The id the state was first stored under is the one kept and
        // recorded, so that every access to it in every frame holds that one path and moving the
        // state between frames compares ids by pointer.
        let key = match &existing {
            Some((stored, _)) => stored.clone(),
            None => probe,
        };
        self.next_frame.accessed_element_states.push(key.clone());
        let stamp = self.retained.state_pass;

        if let Some((_, any)) = existing {
            let ElementStateBox {
                inner,
                #[cfg(debug_assertions)]
                type_name,
                owner: previous_owner,
                ..
            } = any;
            // Using the extra inner option to avoid needing to reallocate a new box.
            let mut state_box = inner
                .downcast::<Option<S>>()
                .map_err(|_| {
                    #[cfg(debug_assertions)]
                    {
                        anyhow::anyhow!(
                            "invalid element state type for id, requested {:?}, actual: {:?}",
                            std::any::type_name::<S>(),
                            type_name
                        )
                    }

                    #[cfg(not(debug_assertions))]
                    {
                        anyhow::anyhow!(
                            "invalid element state type for id, requested {:?}",
                            std::any::type_name::<S>(),
                        )
                    }
                })
                .unwrap();

            let state = state_box.take().expect(
                "reentrant call to with_element_state for the same state type and element id",
            );
            let (result, state) = f(Some(state), self);
            state_box.replace(state);
            let owner = self.state_owner_after_access(previous_owner);
            self.element_states.insert(
                key,
                ElementStateBox {
                    inner: state_box,
                    #[cfg(debug_assertions)]
                    type_name,
                    stamp,
                    owner,
                },
            );
            result
        } else {
            let (result, state) = f(None, self);
            let owner = self.state_owner_after_access(None);
            self.element_states.insert(
                key,
                ElementStateBox {
                    inner: Box::new(Some(state)),
                    #[cfg(debug_assertions)]
                    type_name: std::any::type_name::<S>(),
                    stamp,
                    owner,
                },
            );
            result
        }
    }

    /// A variant of `with_element_state` that allows the element's id to be optional. This is a convenience
    /// method for elements where the element id may or may not be assigned. Prefer using `with_element_state`
    /// when the element is guaranteed to have an id.
    ///
    /// The first option means 'no ID provided'
    /// The second option means 'not yet initialized'
    pub fn with_optional_element_state<S, R>(
        &mut self,
        global_id: Option<&GlobalElementId>,
        f: impl FnOnce(Option<Option<S>>, &mut Self) -> (R, Option<S>),
    ) -> R
    where
        S: 'static,
    {
        self.invalidator.debug_assert_paint_or_prepaint();

        if let Some(global_id) = global_id {
            self.with_element_state(global_id, |state, cx| {
                let (result, state) = f(Some(state), cx);
                let state =
                    state.expect("you must return some state when you pass some element id");
                (result, state)
            })
        } else {
            let (result, state) = f(None, self);
            debug_assert!(
                state.is_none(),
                "you must not return an element state when passing None for the global id"
            );
            result
        }
    }

    /// Executes the given closure within the context of a tab group.
    #[inline]
    pub fn with_tab_group<R>(&mut self, index: Option<isize>, f: impl FnOnce(&mut Self) -> R) -> R {
        if let Some(index) = index {
            self.next_frame.tab_stops.begin_group(index);
            let result = f(self);
            self.next_frame.tab_stops.end_group();
            result
        } else {
            f(self)
        }
    }

    /// Defers the drawing of the given element, scheduling it to be painted on top of the currently-drawn tree
    /// at a later time. The `priority` parameter determines the drawing order relative to other deferred elements,
    /// with higher values being drawn on top.
    ///
    /// When `content_mask` is provided, in window space like [`Window::content_mask`], the deferred
    /// element will be clipped to that region during both prepaint and paint, and by the local
    /// clip of the transform it is deferred inside. When `None`, no additional clipping is applied.
    ///
    /// Inside [`Window::with_transform`] the element is still the element in place: it is
    /// prepainted and painted inside the same transforms, and its hitboxes are hit through them.
    ///
    /// The deferred element starts a new hitbox root: its outermost hitboxes have no
    /// [`Hitbox::parent`], so under [`Window::set_dom_hit_testing`] the chain of a hit inside it
    /// does not include the hitboxes around this call.
    ///
    /// The element is prepainted and painted under the layout engine that is current here, so
    /// inside an atomic inline it reads its layout from the engine of the inline.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn defer_draw(
        &mut self,
        element: AnyElement,
        absolute_offset: Point<Pixels>,
        priority: usize,
        content_mask: Option<ContentMask<Pixels>>,
    ) {
        self.defer_draw_in(element, absolute_offset, priority, content_mask, false)
    }

    /// [`Window::defer_draw`] for content that lives elsewhere, as a portal does: the element is
    /// drawn and hit in window space, outside the transforms around this call.
    /// [`Window::bounds_from_deferral_site`] maps a box of this place to where the window has it.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn defer_draw_in_window_space(
        &mut self,
        element: AnyElement,
        absolute_offset: Point<Pixels>,
        priority: usize,
        content_mask: Option<ContentMask<Pixels>>,
    ) {
        self.defer_draw_in(element, absolute_offset, priority, content_mask, true)
    }

    fn defer_draw_in(
        &mut self,
        element: AnyElement,
        absolute_offset: Point<Pixels>,
        priority: usize,
        content_mask: Option<ContentMask<Pixels>>,
        in_window_space: bool,
    ) {
        self.invalidator.debug_assert_prepaint();
        let parent_node = self.next_frame.dispatch_tree.active_node_id().unwrap();
        let mut transforms = self.transform_stack.clone();
        if content_mask.is_none()
            && let Some(ambient) = transforms.last_mut()
        {
            ambient.local_clip = None;
        }
        self.next_frame.deferred_draws.push(DeferredDraw {
            context: PaintContext::capture(self),
            parent_node,
            positioned_frame: self.positioned_frames.last().copied(),
            content_mask,
            transforms,
            in_window_space,
            priority,
            element: Some(element),
            layout_engine: self.borrowed_layout_engine.clone(),
            absolute_offset,
            prepaint_range: PrepaintStateIndex::default()..PrepaintStateIndex::default(),
            paint_range: PaintIndex::default()..PaintIndex::default(),
            accessed_entities: FxHashSet::default(),
        });
    }

    /// Creates a new painting layer for the specified bounds. A "layer" is a batch
    /// of geometry that are non-overlapping and have the same draw order. This is typically used
    /// for performance reasons.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_layer<R>(&mut self, bounds: Bounds<Pixels>, f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_paint();

        let content_mask = self.content_mask();
        let clipped_bounds = self.bounds_in_window(bounds).intersect(&content_mask.bounds);
        // A layer that is clipped away is still pushed, empty, so that the operations painted do
        // not depend on where the content mask is.
        let layer = if clipped_bounds.is_empty() {
            Bounds::default()
        } else {
            self.cover_bounds(clipped_bounds)
        };
        self.next_frame.scene.push_layer(layer);

        let result = f(self);

        self.next_frame.scene.pop_layer();

        result
    }

    /// Paint the drop (non-inset) shadows from `shadows` into the scene at the current
    /// z-index. `bounds` and `corner_radii` are the element's border box: as in CSS
    /// (Backgrounds 3, 7.1.1) a drop shadow is only painted outside of it, so a translucent
    /// fill is not darkened by the shadow beneath it. Inset shadows are skipped; paint those
    /// with [`Self::paint_inset_shadows`] after the element's background so they layer on top
    /// of the fill.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_drop_shadows(
        &mut self,
        bounds: Bounds<Pixels>,
        corner_radii: CornerRadii<Pixels>,
        shadows: &[BoxShadow],
    ) {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return;
        }


        let scale_factor = self.scale_factor();
        let content_mask = self.snapped_content_mask();
        let opacity = self.element_opacity();
        let placement = self.placement();
        let element_bounds = placement.shift(self.cover_bounds(bounds));
        let element_corner_radii = corner_radii.scale(scale_factor);
        for shadow in shadows {
            if shadow.inset {
                continue;
            }
            let shadow_bounds = (bounds + shadow.offset).dilate(shadow.spread_radius);
            self.next_frame.scene.insert_primitive(Shadow {
                order: 0,
                blur_radius: shadow.blur_radius.scale(scale_factor),
                bounds: placement.shift(self.cover_bounds(shadow_bounds)),
                content_mask,
                corner_radii: element_corner_radii.x,
                corner_radii_y: element_corner_radii.y,
                color: shadow.color.opacity(opacity),
                element_bounds,
                element_corner_radii: element_corner_radii.x,
                element_corner_radii_y: element_corner_radii.y,
                inset: 0,
                pad: 0,
                transformation: placement.transformation,
                local_clip: placement.local_clip,
            });
        }
    }

    /// Paint the inset shadows from `shadows` into the scene at the current z-index. Should
    /// be called after the element's background so the shadow layers on top of the fill.
    /// `bounds` and `corner_radii` are the element's padding box: an inset shadow is only
    /// painted inside it, never over the border.
    /// Drop shadows are skipped; paint those with [`Self::paint_drop_shadows`] before the background.
    pub fn paint_inset_shadows(
        &mut self,
        bounds: Bounds<Pixels>,
        corner_radii: CornerRadii<Pixels>,
        shadows: &[BoxShadow],
    ) {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return;
        }


        let scale_factor = self.scale_factor();
        let content_mask = self.snapped_content_mask();
        let opacity = self.element_opacity();
        let placement = self.placement();
        let element_bounds = placement.shift(self.cover_bounds(bounds));
        let element_corner_radii = corner_radii.scale(scale_factor);
        for shadow in shadows {
            if !shadow.inset {
                continue;
            }
            let hole = (bounds + shadow.offset).dilate(-shadow.spread_radius);
            // Clamp at zero so a large spread can't produce negative radii, which would
            // break the SDF in the shader. A corner that reaches zero on one axis is square.
            let hole_corner_radii = corner_radii.shrink(shadow.spread_radius).scale(scale_factor);
            self.next_frame.scene.insert_primitive(Shadow {
                order: 0,
                blur_radius: shadow.blur_radius.scale(scale_factor),
                bounds: placement.shift(self.cover_bounds(hole)),
                content_mask,
                corner_radii: hole_corner_radii.x,
                corner_radii_y: hole_corner_radii.y,
                color: shadow.color.opacity(opacity),
                element_bounds,
                element_corner_radii: element_corner_radii.x,
                element_corner_radii_y: element_corner_radii.y,
                inset: 1,
                pad: 0,
                transformation: placement.transformation,
                local_clip: placement.local_clip,
            });
        }
    }

    /// The quad in device pixels, snapped and masked the way painting it would.
    pub(crate) fn device_quad(&self, quad: PaintQuad, opacity: f32) -> Quad {
        let placement = self.placement();
        let snapped_bounds = placement.shift(self.snap_bounds(quad.bounds));
        let snapped_border_widths = self.snap_border_widths(quad.border_widths);
        let borders = resolve_borders(&quad.border_styles, &quad.border_colors, &snapped_border_widths);
        let mut background_tile = quad.background_tile.scale(self.scale_factor());
        if background_tile.width > 0. {
            background_tile.origin_x += placement.offset.x.0;
            background_tile.origin_y += placement.offset.y.0;
        }
        Quad {
            order: 0,
            bounds: snapped_bounds,
            content_mask: self.snapped_content_mask(),
            background: quad
                .background
                .opacity(opacity)
                .scale_gradient(self.scale_factor()),
            background_tile,
            border_colors: borders.colors.map(|color| color.opacity(opacity)),
            border_inner_colors: borders.inner_colors.map(|color| color.opacity(opacity)),
            corner_radii: quad.corner_radii.x.scale(self.scale_factor()),
            corner_radii_y: quad.corner_radii.y.scale(self.scale_factor()),
            border_widths: snapped_border_widths,
            border_styles: borders.styles,
            transformation: placement.transformation,
            local_clip: placement.local_clip,
        }
    }

    /// Paint one or more quads into the scene for the next frame at the current stacking context.
    /// Quads are colored rectangular regions with an optional background, border, and corner radius.
    /// see [`fill`], [`outline`], and [`quad`] to construct this type.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    ///
    /// Note that the `quad.corner_radii` are allowed to exceed the bounds, creating sharp corners
    /// where the arcs meet. This will not display well when combined with dashed borders.
    /// Use [`CornerRadii::new`] if the radii should fit within the bounds.
    pub fn paint_quad(&mut self, quad: PaintQuad) {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return;
        }


        let opacity = self.element_opacity();
        let quad = self.device_quad(quad, opacity);
        self.next_frame.scene.insert_quad(quad);
    }

    /// Paint a text caret of `color` over `bounds` into the scene for the next frame at the current
    /// stacking context. `blink_anchor` is when its blink last restarted: it is lit for the first
    /// half second of every second from then. The window blinks it, so the painter has no timer
    /// for it: a platform shows it as a layer its compositor animates when nothing is drawn over
    /// it, and the renderer draws it lit or transparent for each frame otherwise.
    ///
    /// A layer may show it only when nothing transforms it beyond a translation, no element opacity
    /// fades it, and no effect group, filter or text clip is open around it.
    ///
    /// A window that cannot blink it (it is composed, its platform cannot leave a quad out of a
    /// frame, or an effect group or text clip is open around it) gets it painted lit or
    /// transparent for the phase it is in now, and this returns `true`: the painter has to paint it
    /// again at each change of phase, [`until_phase_change`] away, which is what
    /// [`Window::caret_needs_ticks`] reports for the frame last presented. It returns `false` when
    /// the window blinks it, and when nothing was painted. A painter that is not told so here, because
    /// it is painted alone by a patch outside the group around it, hears it from `caret_needs_ticks`.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_caret(&mut self, bounds: Bounds<Pixels>, color: Hsla, blink_anchor: Instant) -> bool {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return false;
        }

        let opacity = self.element_opacity();
        let layer_allowed = opacity >= 1. && !self.placement().general;
        let quad = self.device_quad(fill(bounds, color), opacity);
        // A recording is made in a scene of its own, which does not hold the group it will be put under.
        let painter_blinks = !self.blinks_carets() || self.caret.ambient_effects > 0;
        let lit = self.caret_lit_now(blink_anchor);
        self.next_frame.scene.insert_caret(Caret { quad, blink_anchor, layer_allowed, painter_blinks, lit })
    }

    /// Paint the given `Path` into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_path(&mut self, mut path: Path<Pixels>, color: impl Into<Background>) {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return;
        }


        let scale_factor = self.scale_factor();
        let mut content_mask = self.content_mask();
        let opacity = self.element_opacity();
        if let Some(ambient) = self.transform_stack.last()
            && let Some(local_clip) = ambient.local_clip
        {
            // A path is cut by one window-space rectangle, so the local clip is loose here.
            content_mask = content_mask.intersect(&local_clip.mapped_loosely(&ambient.matrix));
        }
        path.content_mask = content_mask;
        let color: Background = color.into();
        path.color = color.opacity(opacity);
        let placement = self.placement();
        let mut path = path.scale(scale_factor);
        if placement.general || placement.offset != Point::default() {
            path.place(placement.offset, &placement.transformation);
        }
        self.next_frame.scene.insert_primitive(path);
    }

    /// Paint an underline into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_underline(
        &mut self,
        origin: Point<Pixels>,
        width: Pixels,
        style: &UnderlineStyle,
    ) {
        self.paint_decoration(
            DecorationKind::Underline,
            origin,
            width,
            style.thickness,
            style.thickness_kind,
            style.color,
            style.style,
        );
    }

    /// Paint a strikethrough into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_strikethrough(
        &mut self,
        origin: Point<Pixels>,
        width: Pixels,
        style: &StrikethroughStyle,
    ) {
        self.paint_decoration(
            DecorationKind::Strikethrough,
            origin,
            width,
            style.thickness,
            style.thickness_kind,
            style.color,
            style.style,
        );
    }

    /// Paint an overline into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_overline(&mut self, origin: Point<Pixels>, width: Pixels, style: &OverlineStyle) {
        self.paint_decoration(
            DecorationKind::Overline,
            origin,
            width,
            style.thickness,
            style.thickness_kind,
            style.color,
            style.style,
        );
    }

    /// `origin` is the top left of the straight line of `thickness`, whatever the style.
    fn paint_decoration(
        &mut self,
        kind: DecorationKind,
        origin: Point<Pixels>,
        width: Pixels,
        thickness: Pixels,
        thickness_kind: DecorationThickness,
        color: Option<Hsla>,
        style: TextDecorationStyle,
    ) {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return;
        }


        let scale_factor = self.scale_factor();
        let thickness = self.snap_decoration_thickness(thickness, thickness_kind, style);
        if thickness.0 == 0. {
            return;
        }
        let width = self.snap_stroke(width);
        let geometry = decoration_geometry(kind, style, thickness.0).fitted(thickness.0, width.0);
        let mut origin =
            origin.map(|c| ScaledPixels(round_to_device_pixel_down(c.0, scale_factor)));
        if kind == DecorationKind::Overline {
            // Chrome puts the bottom edge of an overline on the top of the text, so the line
            // grows upwards from it.
            origin.y -= thickness;
        }
        let color = color.unwrap_or_default().opacity(self.element_opacity());
        let content_mask = self.snapped_content_mask();
        let placement = self.placement();

        for band in geometry.bands() {
            self.next_frame.scene.insert_primitive(Underline {
                order: 0,
                pad: 0,
                bounds: placement.shift(Bounds {
                    origin: point(origin.x, origin.y + ScaledPixels(band.offset)),
                    size: size(width, ScaledPixels(band.height)),
                }),
                content_mask: content_mask.clone(),
                color,
                thickness,
                style: geometry.shape,
                mark_length: ScaledPixels(geometry.mark_length),
                mark_period: ScaledPixels(geometry.mark_period),
                transformation: placement.transformation,
                local_clip: placement.local_clip,
            });
        }
    }

    /// Paints a monochrome (non-emoji) glyph into the scene for the next frame at the current z-index.
    ///
    /// The y component of the origin is the baseline of the glyph.
    /// You should generally prefer to use the [`ShapedLine::paint`](crate::ShapedLine::paint) or
    /// [`WrappedLine::paint`](crate::WrappedLine::paint) methods in the [`TextSystem`](crate::TextSystem).
    /// This method is only useful if you need to paint a single glyph that has already been shaped.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_glyph(
        &mut self,
        origin: Point<Pixels>,
        font_id: FontId,
        glyph_id: GlyphId,
        font_size: Pixels,
        color: Hsla,
        font_smoothing: FontSmoothing,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return Ok(());
        }


        let element_opacity = self.element_opacity();
        let placement = self.placement();
        let Some(drawing) = self.glyph_drawing(&placement, origin, font_size, true) else {
            return Ok(());
        };
        // Subpixel rendering is tied to the pixel grid, which a matrix does not keep.
        let subpixel_rendering =
            !placement.general && self.should_use_subpixel_rendering(font_id, font_size);
        let luminance_bucket = match font_smoothing {
            FontSmoothing::Auto => self.text_system().glyph_luminance_bucket_for_color(color),
            FontSmoothing::Antialiased => 0,
        };
        let params = RenderGlyphParams {
            font_id,
            glyph_id,
            font_size,
            subpixel_variant: drawing.subpixel_variant,
            scale_factor: drawing.raster_scale,
            is_emoji: false,
            subpixel_rendering,
            luminance_bucket,
            font_smoothing,
            transform: drawing.transform,
        };

        let raster_bounds = self.text_system().raster_bounds(&params)?;
        if !raster_bounds.is_zero() {
            let content_mask = self.snapped_content_mask();

            if subpixel_rendering {
                let tile = self.glyph_tile(&params)?;
                self.next_frame.scene.insert_primitive(SubpixelSprite {
                    order: 0,
                    pad: 0,
                    bounds: Bounds {
                        origin: drawing.integer_origin + raster_bounds.origin.map(Into::into),
                        size: tile.bounds.size.map(Into::into),
                    },
                    content_mask,
                    color: color.opacity(element_opacity),
                    tile,
                    transformation: TransformationMatrix::unit(),
                });
            } else {
                let glyph = PendingGlyph {
                    bounds: drawing.sprite_bounds(&params, raster_bounds),
                    tile_scale: drawing.tile_scale,
                    params,
                    content_mask,
                    color: color.opacity(element_opacity),
                    opacity: 1.,
                    transformation: drawing.transformation,
                    clip_transformation: drawing.clip_transformation,
                    local_clip: placement.local_clip,
                };
                self.paint_pending_glyph(glyph)?;
            }
        }
        Ok(())
    }

    /// How a glyph with its origin at `origin` in the local space reaches the window pixels, or
    /// `None` when a transform that flattens the plane leaves nothing to show.
    ///
    /// Without a general transform the glyph is upright at the scale factor of the window. Inside
    /// one that is static it is rasterized through the matrix itself and drawn untransformed, a
    /// tile per device pixel at the origin the matrix maps it to: that origin keeps the subpixel
    /// positions along the baseline when the matrix keeps the baseline on an axis, and is rounded
    /// to the pixel otherwise, as Skia does. Inside an animating one the glyph is rasterized
    /// upright at [`animating_raster_scale`] of the matrix and drawn through the matrix, whatever
    /// it is during the animation.
    fn glyph_drawing(
        &self,
        placement: &Placement,
        origin: Point<Pixels>,
        font_size: Pixels,
        positioned_in_subpixels: bool,
    ) -> Option<GlyphDrawing> {
        let scale_factor = self.scale_factor();
        let (steps_x, steps_y) = if positioned_in_subpixels {
            (SUBPIXEL_VARIANTS_X, SUBPIXEL_VARIANTS_Y)
        } else {
            (1, 1)
        };
        let split = |origin: Point<ScaledPixels>, steps: (u8, u8)| {
            let (integer_x, subpixel_x) = split_glyph_origin(origin.x.0, steps.0);
            let (integer_y, subpixel_y) = split_glyph_origin(origin.y.0, steps.1);
            (
                point(ScaledPixels(integer_x), ScaledPixels(integer_y)),
                Point::new(subpixel_x, subpixel_y),
            )
        };
        if !placement.general {
            let (integer_origin, subpixel_variant) =
                split(origin.scale(scale_factor) + placement.offset, (steps_x, steps_y));
            return Some(GlyphDrawing {
                transform: GlyphTransform::IDENTITY,
                raster_scale: scale_factor,
                bucket: 1.,
                integer_origin,
                subpixel_variant,
                tile_scale: 1.,
                transformation: placement.transformation,
                clip_transformation: TransformationMatrix::unit(),
            });
        }

        // A translation that moves has no raster scale to hold, and a glyph on a new subpixel
        // position at every tick is a raster at every tick: its text moves by whole device pixels
        // while it does, and is on the exact position when it stops.
        if placement.animating && placement.logical.is_translation() {
            let translation = placement.logical.translation();
            let moved = point(
                ScaledPixels((translation[0] * scale_factor).round()),
                ScaledPixels((translation[1] * scale_factor).round()),
            );
            let (integer_origin, subpixel_variant) = split(origin.scale(scale_factor) + moved, (steps_x, steps_y));
            let clipped = placement.local_clip != ContentMask::unbounded();
            return Some(GlyphDrawing {
                transform: GlyphTransform::IDENTITY,
                raster_scale: scale_factor,
                bucket: 1.,
                integer_origin,
                subpixel_variant,
                tile_scale: 1.,
                transformation: TransformationMatrix::unit(),
                clip_transformation: if clipped {
                    TransformationMatrix::unit().moved_by([-moved.x.0, -moved.y.0])
                } else {
                    TransformationMatrix::unit()
                },
            });
        }

        // A projective matrix has no one linear part to rasterize the glyph through, so glyphs
        // under it take the bucketed raster drawn through the matrix, as an animating one does.
        let affine = placement.logical.is_affine();
        let transform = GlyphTransform::quantize(placement.logical.linear());
        let glyph_reach = font_size.0 * scale_factor * placement.logical.stretch_bound();
        let exact = affine && !placement.animating && glyph_reach <= MAX_TRANSFORMED_GLYPH;
        if exact {
            let inverse = placement.transformation.inverse()?;
            let window_origin = placement.logical.apply(origin).scale(scale_factor);
            let steps = if transform.is_axis_aligned() {
                (steps_x, steps_y)
            } else if transform.is_quarter_turn() {
                (steps_y, steps_x)
            } else {
                (1, 1)
            };
            let (integer_origin, subpixel_variant) = split(window_origin, steps);
            let clipped = placement.local_clip != ContentMask::unbounded();
            return Some(GlyphDrawing {
                transform,
                raster_scale: scale_factor,
                bucket: 1.,
                integer_origin,
                subpixel_variant,
                tile_scale: 1.,
                transformation: TransformationMatrix::unit(),
                clip_transformation: if clipped { inverse } else { TransformationMatrix::unit() },
            });
        }

        let local_scale = placement.logical.scale_factor_at(origin.x.0, origin.y.0);
        if local_scale == 0. {
            return None;
        }
        let mut raster = animating_raster_scale(local_scale);
        while raster > 1. && font_size.0 * scale_factor * raster > MAX_TRANSFORMED_GLYPH {
            raster /= std::f32::consts::SQRT_2;
        }
        let raster_scale = scale_factor * raster;
        let (integer_origin, subpixel_variant) = split(origin.scale(raster_scale), (steps_x, steps_y));
        Some(GlyphDrawing {
            transform: GlyphTransform::IDENTITY,
            raster_scale,
            bucket: raster,
            integer_origin,
            subpixel_variant,
            tile_scale: 1. / raster,
            transformation: placement.transformation,
            clip_transformation: TransformationMatrix::unit(),
        })
    }

    /// Puts the glyph into the scene as a sprite, or, when a patchable root is painted and the
    /// content mask clips it away, as a pending glyph that costs no raster.
    fn paint_pending_glyph(&mut self, glyph: PendingGlyph) -> Result<()> {
        if self.paints_glyphs_outside_the_mask() && glyph.is_clipped_away() {
            self.next_frame.scene.insert_pending_glyph(glyph);
            return Ok(());
        }
        let tile = self.glyph_tile(&glyph.params)?;
        self.next_frame.scene.insert_primitive(glyph.sprite(tile));
        Ok(())
    }

    /// The tile of a glyph in the atlas, which is rasterized into it if it is not there.
    fn glyph_tile(&mut self, params: &RenderGlyphParams) -> Result<AtlasTile> {
        let mut rasterized = false;
        let tile = self
            .sprite_atlas
            .get_or_insert_with(&params.clone().into(), &mut || {
                rasterized = true;
                let (size, bytes) = self.text_system().rasterize_glyph(params)?;
                Ok(Some((size, Cow::Owned(bytes))))
            })?
            .expect("Callback above only errors or returns Some");
        if rasterized {
            self.retained.work.rasterized_glyphs += 1;
        }
        Ok(tile)
    }

    fn should_use_subpixel_rendering(&self, font_id: FontId, font_size: Pixels) -> bool {
        if self.platform_window.background_appearance() != WindowBackgroundAppearance::Opaque {
            return false;
        }

        if !self.platform_window.is_subpixel_rendering_supported() {
            return false;
        }

        let mode = match self.text_rendering_mode.get() {
            TextRenderingMode::PlatformDefault => self
                .text_system()
                .recommended_rendering_mode(font_id, font_size),
            mode => mode,
        };

        mode == TextRenderingMode::Subpixel
    }

    /// Paints an emoji glyph into the scene for the next frame at the current z-index.
    ///
    /// The y component of the origin is the baseline of the glyph.
    /// You should generally prefer to use the [`ShapedLine::paint`](crate::ShapedLine::paint) or
    /// [`WrappedLine::paint`](crate::WrappedLine::paint) methods in the [`TextSystem`](crate::TextSystem).
    /// This method is only useful if you need to paint a single emoji that has already been shaped.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_emoji(
        &mut self,
        origin: Point<Pixels>,
        font_id: FontId,
        glyph_id: GlyphId,
        font_size: Pixels,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return Ok(());
        }


        let placement = self.placement();
        let Some(drawing) = self.glyph_drawing(&placement, origin, font_size, false) else {
            return Ok(());
        };
        // An emoji is drawn at the device size of the window, which does not grow in proportion to
        // the size (an emoji is 20 wide at 16 px and 24 at 24), so a bucketed raster is that glyph
        // scaled through the transform and not the glyph of a larger size.
        let (scale_factor, transform) = if drawing.bucket == 1. {
            (drawing.raster_scale, drawing.transform)
        } else {
            (
                self.scale_factor(),
                GlyphTransform::quantize([[drawing.bucket, 0.], [0., drawing.bucket]]),
            )
        };
        let params = RenderGlyphParams {
            font_id,
            glyph_id,
            font_size,
            subpixel_variant: Default::default(),
            scale_factor,
            is_emoji: true,
            subpixel_rendering: false,
            luminance_bucket: 0,
            font_smoothing: FontSmoothing::Auto,
            transform,
        };

        let raster_bounds = self.text_system().raster_bounds(&params)?;
        if !raster_bounds.is_zero() {
            let glyph = PendingGlyph {
                bounds: drawing.sprite_bounds(&params, raster_bounds),
                tile_scale: drawing.tile_scale,
                params,
                content_mask: self.snapped_content_mask(),
                color: Hsla::default(),
                opacity: self.element_opacity(),
                transformation: drawing.transformation,
                clip_transformation: drawing.clip_transformation,
                local_clip: placement.local_clip,
            };
            self.paint_pending_glyph(glyph)?;
        }
        Ok(())
    }

    /// Paint a monochrome SVG into the scene for the next frame at the current stacking context.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn paint_svg(
        &mut self,
        bounds: Bounds<Pixels>,
        path: SharedString,
        mut data: Option<&[u8]>,
        transformation: TransformationMatrix,
        color: Hsla,
        cx: &App,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return Ok(());
        }


        let element_opacity = self.element_opacity();
        let bounds = self.snap_bounds(bounds);

        let params = RenderSvgParams {
            path,
            size: bounds.size.map(|pixels| {
                DevicePixels::from((pixels.0 * SMOOTH_SVG_SCALE_FACTOR).ceil() as i32)
            }),
        };

        let Some(tile) =
            self.sprite_atlas
                .get_or_insert_with(&params.clone().into(), &mut || {
                    let Some((size, bytes)) = cx.svg_renderer.render_alpha_mask(&params, data)?
                    else {
                        return Ok(None);
                    };
                    Ok(Some((size, Cow::Owned(bytes))))
                })?
        else {
            return Ok(());
        };
        let content_mask = self.snapped_content_mask();
        let svg_bounds = Bounds {
            origin: bounds.center()
                - Point::new(
                    ScaledPixels(tile.bounds.size.width.0 as f32 / SMOOTH_SVG_SCALE_FACTOR / 2.),
                    ScaledPixels(tile.bounds.size.height.0 as f32 / SMOOTH_SVG_SCALE_FACTOR / 2.),
                ),
            size: tile
                .bounds
                .size
                .map(|value| ScaledPixels(value.0 as f32 / SMOOTH_SVG_SCALE_FACTOR)),
        };
        let placement = self.placement();
        let final_bounds = svg_bounds
            .map_origin(|value| ScaledPixels(round_half_down(value.0)))
            .map_size(|size| size.ceil());
        // The sprite's own matrix turns around a centre in the local space, so a translation
        // can't just move the bounds under it.
        let (final_bounds, sprite_transformation) = if transformation == TransformationMatrix::unit() {
            (placement.shift(final_bounds), placement.transformation)
        } else {
            (final_bounds, placement.matrix().compose(transformation))
        };

        self.next_frame.scene.insert_primitive(MonochromeSprite {
            order: 0,
            pad: 0,
            bounds: final_bounds,
            content_mask,
            color: color.opacity(element_opacity),
            tile,
            transformation: sprite_transformation,
            local_clip: placement.local_clip_through(&transformation),
            clip_transformation: TransformationMatrix::unit(),
        });

        Ok(())
    }

    /// Paint an image into the scene for the next frame at the current z-index.
    /// This method will panic if the frame_index is not valid
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    /// Paint an image into `bounds`, positioning and scaling it according to `image_bounds`.
    ///
    /// The visible region rendered is `bounds.intersect(&image_bounds)`, with `corner_radii`
    /// applied to `bounds`.
    pub fn paint_image(
        &mut self,
        bounds: Bounds<Pixels>,
        image_bounds: Bounds<Pixels>,
        corner_radii: impl Into<CornerRadii<Pixels>>,
        data: Arc<RenderImage>,
        frame_index: usize,
        grayscale: bool,
    ) -> Result<()> {
        self.paint_image_with_sampling(
            bounds,
            image_bounds,
            corner_radii,
            data,
            frame_index,
            grayscale,
            false,
        )
    }

    /// Paint an image with nearest-neighbor sampling.
    pub fn paint_image_nearest(
        &mut self,
        bounds: Bounds<Pixels>,
        image_bounds: Bounds<Pixels>,
        corner_radii: impl Into<CornerRadii<Pixels>>,
        data: Arc<RenderImage>,
        frame_index: usize,
        grayscale: bool,
    ) -> Result<()> {
        self.paint_image_with_sampling(
            bounds,
            image_bounds,
            corner_radii,
            data,
            frame_index,
            grayscale,
            true,
        )
    }

    fn paint_image_with_sampling(
        &mut self,
        bounds: Bounds<Pixels>,
        image_bounds: Bounds<Pixels>,
        corner_radii: impl Into<CornerRadii<Pixels>>,
        data: Arc<RenderImage>,
        frame_index: usize,
        grayscale: bool,
        nearest_neighbor: bool,
    ) -> Result<()> {
        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return Ok(());
        }

        let sprite = self.image_sprite(
            bounds,
            image_bounds,
            corner_radii,
            data,
            frame_index,
            grayscale,
            nearest_neighbor,
            self.element_opacity(),
            SpriteClip::Window(self.snapped_content_mask()),
        )?;
        if let Some(sprite) = sprite {
            self.next_frame.scene.insert_image(sprite);
        }
        Ok(())
    }

    /// The sprite that draws `image_bounds` of an image cropped to `bounds`, with the image in
    /// the atlas. `None` when nothing of it is visible. It is the caller's job to place it:
    /// `paint_image` inserts it into the scene, and a mask keeps it with the group effect.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn image_sprite(
        &self,
        bounds: Bounds<Pixels>,
        image_bounds: Bounds<Pixels>,
        corner_radii: impl Into<CornerRadii<Pixels>>,
        data: Arc<RenderImage>,
        frame_index: usize,
        grayscale: bool,
        nearest_neighbor: bool,
        opacity: f32,
        clip: SpriteClip,
    ) -> Result<Option<PolychromeSprite>> {
        let visible_bounds = bounds.intersect(&image_bounds);
        if visible_bounds.size.width <= Pixels::ZERO || visible_bounds.size.height <= Pixels::ZERO {
            return Ok(None);
        }
        if image_bounds.size.width <= Pixels::ZERO || image_bounds.size.height <= Pixels::ZERO {
            return Ok(None);
        }

        let params = RenderImageParams {
            image_id: data.id,
            frame_index,
        };

        let tile = self
            .sprite_atlas
            .get_or_insert_with(&params.into(), &mut || {
                Ok(Some((
                    data.size(frame_index),
                    Cow::Borrowed(
                        data.as_bytes(frame_index)
                            .expect("It's the caller's job to pass a valid frame index"),
                    ),
                )))
            })?
            .expect("Callback above only returns Some");

        let placement = self.placement();
        let visible_bounds_snapped = placement.shift(self.snap_bounds(visible_bounds));
        let (content_mask, local_clip) = match clip {
            SpriteClip::Window(mask) => (mask, placement.local_clip),
            SpriteClip::Local(clip) if placement.general => (ContentMask::unbounded(), clip),
            SpriteClip::Local(clip) => (
                ContentMask {
                    bounds: placement.shift(clip.bounds),
                    ..clip
                },
                ContentMask::unbounded(),
            ),
        };

        let sub_tile = if visible_bounds == image_bounds {
            tile
        } else {
            let x_offset_ratio =
                (visible_bounds.origin.x - image_bounds.origin.x) / image_bounds.size.width;
            let y_offset_ratio =
                (visible_bounds.origin.y - image_bounds.origin.y) / image_bounds.size.height;
            let width_ratio = visible_bounds.size.width / image_bounds.size.width;
            let height_ratio = visible_bounds.size.height / image_bounds.size.height;

            let tile_origin_x = tile.bounds.origin.x.0;
            let tile_origin_y = tile.bounds.origin.y.0;
            let tile_width = tile.bounds.size.width.0;
            let tile_height = tile.bounds.size.height.0;

            let sub_origin_x = tile_origin_x + (x_offset_ratio * tile_width as f32).round() as i32;
            let sub_origin_y = tile_origin_y + (y_offset_ratio * tile_height as f32).round() as i32;
            let sub_width = (width_ratio * tile_width as f32).round() as i32;
            let sub_height = (height_ratio * tile_height as f32).round() as i32;

            let max_x = tile_origin_x + tile_width;
            let max_y = tile_origin_y + tile_height;

            let clamped_origin_x = sub_origin_x.clamp(tile_origin_x, max_x);
            let clamped_origin_y = sub_origin_y.clamp(tile_origin_y, max_y);
            let clamped_width = sub_width.min(max_x - clamped_origin_x).max(0);
            let clamped_height = sub_height.min(max_y - clamped_origin_y).max(0);

            AtlasTile {
                bounds: Bounds {
                    origin: point(
                        DevicePixels(clamped_origin_x),
                        DevicePixels(clamped_origin_y),
                    ),
                    size: size(DevicePixels(clamped_width), DevicePixels(clamped_height)),
                },
                ..tile
            }
        };

        let corner_radii = corner_radii.into();
        let corner_radii = CornerRadii::new(corner_radii.x, corner_radii.y, visible_bounds.size)
            .scale(self.scale_factor());

        Ok(Some(PolychromeSprite {
            order: 0,
            nearest_neighbor: nearest_neighbor.into(),
            grayscale: grayscale.into(),
            bounds: visible_bounds_snapped,
            content_mask,
            corner_radii: corner_radii.x,
            corner_radii_y: corner_radii.y,
            tile: sub_tile,
            opacity,
            transformation: placement.transformation,
            local_clip,
            clip_transformation: TransformationMatrix::unit(),
        }))
    }

    /// Where a surface is drawn: its bounds in its own space in device pixels, and the matrix and
    /// local clip that put that space in the window. Under a translation the bounds are moved
    /// there and the matrix is the unit one; under a general transform the surface is drawn
    /// through the matrix, so it is exactly the rotated or skewed shape of its bounds.
    pub(crate) fn surface_placement(&self, bounds: Bounds<Pixels>) -> SurfacePlacement {
        let placement = self.placement();
        SurfacePlacement {
            bounds: placement.shift(self.snap_bounds(bounds)),
            transformation: placement.transformation,
            local_clip: placement.local_clip,
        }
    }

    /// Paint a surface into the scene for the next frame at the current z-index.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    #[cfg(target_os = "macos")]
    pub fn paint_surface(&mut self, bounds: Bounds<Pixels>, image_buffer: CVPixelBuffer) {
        use crate::PaintSurface;

        self.invalidator.debug_assert_paint();
        if self.paints_nothing() {
            return;
        }

        let placement = self.surface_placement(bounds);
        let content_mask = self.snapped_content_mask();
        self.next_frame.scene.insert_primitive(PaintSurface {
            order: 0,
            bounds: placement.bounds,
            content_mask,
            transformation: placement.transformation,
            local_clip: placement.local_clip,
            image_buffer,
        });
    }

    /// Paint a GPU texture into the scene for the next frame at the current z-index.
    ///
    /// `texture` must be `Arc<wgpu::Texture>` created on this window's
    /// [`Self::gpu_context`] device. Ported from gpui-ce
    /// ([#39](https://github.com/gpui-ce/gpui-ce/commit/6d043b22e477),
    /// [#121](https://github.com/gpui-ce/gpui-ce/pull/121)).
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn paint_surface(
        &mut self,
        bounds: Bounds<Pixels>,
        texture: std::sync::Arc<dyn std::any::Any + Send + Sync>,
        texture_size: Size<DevicePixels>,
    ) {
        use crate::PaintSurface;

        self.invalidator.debug_assert_paint();

        if self.paints_nothing() {
            return;
        }

        let scale_factor = self.scale_factor();
        let bounds = self.bounds_in_window(bounds).scale(scale_factor);
        let content_mask = self.content_mask().scale(scale_factor);
        self.next_frame.scene.insert_primitive(PaintSurface {
            order: 0,
            bounds,
            content_mask,
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            texture,
            texture_size,
        });
    }

    /// Uploads new pixels for an image, retaining same-sized atlas tiles when possible.
    ///
    /// `data.id` must match the image already referenced by the current scene. Returns whether
    /// every frame kept its existing atlas tile. When this returns `true`,
    /// [`Self::present_cached_frame`] can present the updated pixels without redrawing.
    pub fn update_image(&mut self, data: Arc<RenderImage>) -> Result<bool> {
        let mut retained_all_tiles = data.frame_count() > 0;
        for frame_index in 0..data.frame_count() {
            let params = RenderImageParams {
                image_id: data.id,
                frame_index,
            };
            let key = params.into();
            let previous_tile = self
                .sprite_atlas
                .get_or_insert_with(&key, &mut || Ok(None))?;
            let bytes = data
                .as_bytes(frame_index)
                .ok_or_else(|| anyhow!("missing image frame {frame_index}"))?;
            let updated_tile = self
                .sprite_atlas
                .update(&key, data.size(frame_index), bytes)?;
            retained_all_tiles &= previous_tile.is_some() && previous_tile == updated_tile;
        }
        Ok(retained_all_tiles)
    }

    /// Removes an image from the sprite atlas.
    pub fn drop_image(&mut self, data: Arc<RenderImage>) -> Result<()> {
        for frame_index in 0..data.frame_count() {
            let params = RenderImageParams {
                image_id: data.id,
                frame_index,
            };

            self.sprite_atlas.remove(&params.clone().into());
        }

        Ok(())
    }

    /// Returns whether every frame of an image is present in the sprite atlas.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_image_atlas_entry(&self, data: &RenderImage) -> bool {
        data.frame_count() > 0
            && (0..data.frame_count()).all(|frame_index| {
                self.sprite_atlas.contains(
                    &RenderImageParams {
                        image_id: data.id,
                        frame_index,
                    }
                    .into(),
                )
            })
    }

    /// Add a node to the layout tree for the current frame. Takes the `Style` of the element for which
    /// layout is being requested, along with the layout ids of any children. This method is called during
    /// calls to the [`Element::request_layout`] trait method and enables any element to participate in layout.
    ///
    /// This method should only be called as part of the request_layout or prepaint phase of element drawing.
    #[must_use]
    pub fn request_layout(
        &mut self,
        style: Style,
        children: impl IntoIterator<Item = LayoutId>,
        cx: &mut App,
    ) -> LayoutId {
        self.invalidator.debug_assert_prepaint();

        cx.layout_id_buffer.clear();
        cx.layout_id_buffer.extend(children);
        let rem_size = self.rem_size();
        let scale_factor = self.scale_factor();

        self.layout_engine.as_mut().unwrap().request_keyed_layout(
            self.layout_scope,
            style,
            rem_size,
            scale_factor,
            &cx.layout_id_buffer,
        )
    }

    /// [`Self::request_layout`] for the host of locked content (see
    /// [`crate::InteractiveElement::locked_content`]): children given while the content is forced are set
    /// aside when a request gives none, so the layout nodes of the content, with the results they
    /// cached, are the ones a later forced request finds. See
    /// [`TaffyLayoutEngine::request_parking_layout`].
    #[must_use]
    pub fn request_layout_parking(
        &mut self,
        style: Style,
        children: impl IntoIterator<Item = LayoutId>,
        cx: &mut App,
    ) -> LayoutId {
        self.invalidator.debug_assert_prepaint();

        cx.layout_id_buffer.clear();
        cx.layout_id_buffer.extend(children);
        let rem_size = self.rem_size();
        let scale_factor = self.scale_factor();

        self.layout_engine.as_mut().unwrap().request_parking_layout(
            self.layout_scope,
            style,
            rem_size,
            scale_factor,
            &cx.layout_id_buffer,
        )
    }

    /// Add a node to the layout tree for the current frame. Instead of taking a `Style` and children,
    /// this variant takes a function that is invoked during layout so you can use arbitrary logic to
    /// determine the element's size. One place this is used internally is when measuring text.
    ///
    /// The given closure is invoked at layout time with the known dimensions and available space and
    /// returns a `Size`, or a [`MeasuredLeaf`] when the node has text and so a first baseline.
    /// [`MeasureRun::Probe`] says the call only asks for a size, which a closure that keeps what it
    /// measured for its paint must not leave in it.
    ///
    /// This method should only be called as part of the request_layout or prepaint phase of element drawing.
    pub fn request_measured_layout<F, R>(&mut self, style: Style, measure: F) -> LayoutId
    where
        F: Fn(Size<Option<Pixels>>, Size<AvailableSpace>, MeasureRun, &mut Window, &mut App) -> R + 'static,
        R: Into<MeasuredLeaf>,
    {
        self.invalidator.debug_assert_prepaint();

        let rem_size = self.rem_size();
        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .request_measured_layout(style, rem_size, scale_factor, move |known, available, run, window, cx| {
                measure(known, available, run, window, cx).into()
            })
    }

    /// [`Self::request_measured_layout`] for a node that the next frame's request with the same
    /// place can find again, as [`Self::request_layout`] does for a node with children, so that the
    /// layout results of the node survive from one frame to the next while nothing changes.
    ///
    /// `measure_key` must be equal between two requests whenever `measure` would give the same
    /// answer to every call with the same arguments: hash everything it reads that is not the
    /// window's scale factor and rem size, which the layout engine adds. When the previous
    /// frame's request had an equal key the node is not measured again for the sizes it was
    /// measured for, so `measure` does not run, and what it would have left in `state` is not
    /// there. In that case this returns the state of the previous request, which holds it, for
    /// the caller to take over.
    ///
    /// This method should only be called as part of the request_layout or prepaint phase of element drawing.
    pub fn request_keyed_measured_layout<F, R, S>(
        &mut self,
        measure_key: u64,
        style: Style,
        state: S,
        measure: F,
    ) -> (LayoutId, Option<S>)
    where
        F: Fn(Size<Option<Pixels>>, Size<AvailableSpace>, MeasureRun, &mut Window, &mut App) -> R + 'static,
        R: Into<MeasuredLeaf>,
        S: 'static,
    {
        self.invalidator.debug_assert_prepaint();

        let rem_size = self.rem_size();
        let scale_factor = self.scale_factor();
        self.layout_engine.as_mut().unwrap().request_keyed_measured_layout(
            self.layout_scope,
            measure_key,
            style,
            rem_size,
            scale_factor,
            state,
            move |known, available, run, window, cx| measure(known, available, run, window, cx).into(),
        )
    }

    /// Compute the layout for the given id within the given available space.
    /// This method is called for its side effect, typically by the framework prior to painting.
    /// After calling it, you can request the bounds of the given layout node id or any descendant.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn compute_layout(
        &mut self,
        layout_id: LayoutId,
        available_space: Size<AvailableSpace>,
        cx: &mut App,
    ) {
        self.invalidator.debug_assert_prepaint();

        let mut layout_engine = self.layout_engine.take().unwrap();
        layout_engine.compute_layout(layout_id, available_space, self, cx);
        self.layout_engine = Some(layout_engine);
    }

    /// [`Self::compute_layout`] for a patch, see
    /// [`TaffyLayoutEngine::compute_layout_tracking_changes`].
    pub(crate) fn compute_layout_tracking_changes(
        &mut self,
        layout_id: LayoutId,
        available_space: Size<AvailableSpace>,
        cx: &mut App,
    ) {
        self.invalidator.debug_assert_prepaint();

        let mut layout_engine = self.layout_engine.take().unwrap();
        layout_engine.compute_layout_tracking_changes(layout_id, available_space, self, cx);
        self.layout_engine = Some(layout_engine);
    }

    /// Like [`Self::compute_layout`] for a root whose percentages are of `containing_width`, which
    /// is `None` while that is not known, rather than of the available space. For a box laid out
    /// at a width of its own, such as an atomic inline, that is not the width it is a percentage of.
    pub(crate) fn compute_layout_in_containing_width(
        &mut self,
        layout_id: LayoutId,
        available_space: Size<AvailableSpace>,
        containing_width: Option<Pixels>,
        cx: &mut App,
    ) {
        self.invalidator.debug_assert_prepaint();

        let mut layout_engine = self.layout_engine.take().unwrap();
        layout_engine.compute_layout_in(
            layout_id,
            available_space,
            Some(containing_width),
            self,
            cx,
        );
        self.layout_engine = Some(layout_engine);
    }

    /// Runs `f` with `engine` as the layout engine of the window, in place of the one it has or,
    /// during `compute_layout`, the lack of one. The nodes `f` requests are in `engine`, and
    /// their layout ids are only good with it, so an element laid out as a root of its own, such
    /// as an atomic inline, keeps its engine and swaps it in for everything it does.
    ///
    /// What `f` queues for later, a publication or a deferred draw, is run under `engine` again:
    /// they remember the engine that was current when they were queued.
    pub(crate) fn with_layout_engine<R>(
        &mut self,
        engine: &SharedLayoutEngine,
        f: impl FnOnce(&mut Window) -> R,
    ) -> R {
        let outer = std::mem::replace(&mut self.layout_engine, engine.borrow_mut().take());
        let outer_handle = self.borrowed_layout_engine.replace(engine.clone());
        let boxes_before = self.layout_engine.as_ref().map(|engine| engine.box_generation());
        let result = f(self);
        let boxes_after = self.layout_engine.as_ref().map(|engine| engine.box_generation());
        if boxes_before != boxes_after {
            // Counted here and not in the engine of the window, which `compute_layout` has taken out
            // while the nested ones measure.
            self.nested_box_changes += 1;
        }
        self.borrowed_layout_engine = outer_handle;
        *engine.borrow_mut() = std::mem::replace(&mut self.layout_engine, outer);
        result
    }

    fn with_layout_engine_if<R>(
        &mut self,
        engine: Option<&SharedLayoutEngine>,
        f: impl FnOnce(&mut Window) -> R,
    ) -> R {
        match engine {
            Some(engine) => self.with_layout_engine(engine, f),
            None => f(self),
        }
    }

    /// See [`TaffyLayoutEngine::peek_keyed_state`], for the keyed measured request that the
    /// element being laid out makes next.
    pub(crate) fn peek_keyed_measure_state<S: 'static, R>(
        &self,
        read: impl FnOnce(&S) -> R,
    ) -> Option<R> {
        self.layout_engine
            .as_ref()
            .unwrap()
            .peek_keyed_state(self.layout_scope, read)
    }

    /// Which pass of which engine is laying out, for what one request must not claim twice.
    pub(crate) fn layout_engine_pass(&self) -> (u64, u64) {
        let engine = self.layout_engine.as_ref().unwrap();
        (engine.id(), engine.pass())
    }

    /// The engine that lays out the element being prepainted, for the readers of layout that walk
    /// the nodes themselves (scroll anchoring).
    pub(crate) fn layout_engine_mut(&mut self) -> &mut TaffyLayoutEngine {
        self.layout_engine.as_mut().unwrap()
    }

    /// See [`TaffyLayoutEngine::has_percent_width_limits`].
    pub(crate) fn layout_has_percent_width_limits(&self, layout_id: LayoutId) -> bool {
        self.layout_engine
            .as_ref()
            .unwrap()
            .has_percent_width_limits(layout_id)
    }

    /// See [`TaffyLayoutEngine::set_forced_width`].
    pub(crate) fn set_layout_forced_width(&mut self, layout_id: LayoutId, width: Option<Pixels>) {
        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .set_forced_width(layout_id, width, scale_factor);
    }

    /// Obtain the bounds computed for the given LayoutId relative to the window. This method will usually be invoked by
    /// GPUI itself automatically in order to pass your element its `Bounds` automatically.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_bounds(&mut self, layout_id: LayoutId) -> Bounds<Pixels> {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        let mut bounds = self
            .layout_engine
            .as_mut()
            .unwrap()
            .layout_bounds(layout_id, scale_factor)
            .map(Into::into);
        let snapped_offset = self.pixel_snap_point(self.element_offset());
        bounds.origin += snapped_offset;
        bounds
    }

    /// Bounds of the layout parent of `layout_id`, relative to the window, if it has a parent.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_parent_bounds(&mut self, layout_id: LayoutId) -> Option<Bounds<Pixels>> {
        let parent = self.layout_engine.as_ref().unwrap().layout_parent(layout_id)?;
        Some(self.layout_bounds(parent))
    }

    /// Notes a scroller prepainted in this frame for [`Window::move_scroll_ranges`]. One in an atomic
    /// inline is in an engine of its own, whose ids a patch cannot look up.
    pub(crate) fn record_scroller(&mut self, scroller: crate::elements::ScrollerRecord) {
        self.invalidator.debug_assert_prepaint();

        if self.borrowed_layout_engine.is_none() {
            self.next_frame.scrollers.push(scroller);
        }
    }

    /// Marks a layout node as belonging to another layer, like a popup or a portal: it and its
    /// subtree add nothing to the scrollable overflow of the scrollers they sit in.
    pub(crate) fn mark_layout_detached(&mut self, layout_id: LayoutId) {
        self.invalidator.debug_assert_prepaint();

        self.layout_engine.as_mut().unwrap().mark_detached(layout_id);
    }

    /// Where the scrollable overflow of the given layout node's descendants ends, relative to
    /// the window: the far corner of their border boxes, descending through every node that does
    /// not clip. `None` if no descendant counts. See
    /// [`TaffyLayoutEngine::layout_scrollable_overflow_end`].
    ///
    /// This method should only be called as part of element drawing.
    pub(crate) fn layout_scrollable_overflow_end(
        &mut self,
        layout_id: LayoutId,
    ) -> Option<Point<Pixels>> {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        let snapped_offset = self.pixel_snap_point(self.element_offset());
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_scrollable_overflow_end(layout_id, scale_factor)
            .map(|end| end + snapped_offset)
    }

    /// How far the scrollable overflow of the given layout node's descendants reaches from the
    /// origin of its border box, as layout computed it and before it is snapped to device pixels:
    /// the box a browser reports for `scrollWidth` and `scrollHeight` is this one, less the
    /// border and plus the padding at the far side. `None` if no descendant counts. Which nodes
    /// count is as for [`TaffyLayoutEngine::layout_scrollable_overflow_end`], which scrolling
    /// uses and which is measured from the snapped boxes.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_unsnapped_scrollable_overflow(&mut self, layout_id: LayoutId) -> Option<Size<Pixels>> {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        let engine = self.layout_engine.as_mut().unwrap();
        let end = engine.layout_unsnapped_scrollable_overflow_end(layout_id, scale_factor)?;
        let origin = engine.layout_unsnapped_bounds(layout_id, scale_factor).origin;
        Some((end - origin).into())
    }

    /// How far the grid of the given `display: table` layout node is from the top and from the
    /// bottom of its border box, in logical pixels: the height of its captions above and below
    /// the rows. `None` when it has no caption.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_table_grid_insets(&mut self, layout_id: LayoutId) -> Option<(Pixels, Pixels)> {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_table_grid_insets(layout_id, scale_factor)
    }

    /// Where the column and row lines of the given `display: table` layout node are, in device
    /// pixels from the top left of its border box. `None` unless it was laid out as a table.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_table_lines(&mut self, layout_id: LayoutId) -> Option<crate::TableLines> {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_table_lines(layout_id, scale_factor)
    }

    /// The first baseline of the given `display: table` layout node, in logical pixels from the top of
    /// its border box, see [`TaffyLayoutEngine::layout_table_first_baseline`]. `None` unless it was
    /// laid out as a table with rows.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_table_first_baseline(&mut self, layout_id: LayoutId) -> Option<Pixels> {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_table_first_baseline(layout_id, scale_factor)
    }

    /// The extent of the content of the given layout node, in logical pixels,
    /// measured from its padding-box origin, so it includes padding but not
    /// border. It is the scrollable-overflow extent, so it is independent of how
    /// large the node was laid out to be: a node clamped to zero height still
    /// reports the height its content wants.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_content_size(&mut self, layout_id: LayoutId) -> Size<Pixels> {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_content_size(layout_id, scale_factor)
    }

    /// The border box of the given layout node relative to the window, as layout computed it and
    /// before it is snapped to device pixels, which a browser reports for `getBoundingClientRect`
    /// (to 1/64 of a pixel). Boxes are painted from [`Self::layout_bounds`].
    ///
    /// The scroll offset around the box is the one the box is painted at, snapped to the device
    /// pixel as in [`Self::layout_bounds`], and not the raw one: it is also how far a relocated
    /// replay moves what was recorded (see [`Retained::on_replay_translated`]), so that bounds
    /// kept from the build and moved by it are the ones a build reports. An atomic inline around
    /// the box keeps the fraction of its origin ([`Self::with_unsnapped_element_origin`]), which a
    /// move by whole device pixels leaves as it is.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_unsnapped_bounds(&mut self, layout_id: LayoutId) -> Bounds<Pixels> {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        let mut bounds = self
            .layout_engine
            .as_mut()
            .unwrap()
            .layout_unsnapped_bounds(layout_id, scale_factor);
        bounds.origin += self.pixel_snap_point(self.element_offset()) + self.element_origin_phase();
        bounds
    }

    /// The bottom margin the given layout node was laid out with, in logical pixels, with a percentage and
    /// `auto` resolved.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_margin_bottom(&mut self, layout_id: LayoutId) -> Pixels {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_ref()
            .unwrap()
            .layout_margin_bottom(layout_id, scale_factor)
    }

    /// What the element of the given layout node puts into the ambient transform, for its border box
    /// `border_box` (see [`Window::with_element_space`]): `None` for an element with no `transform`,
    /// `perspective` or `transform-style`. Pass the unsnapped box to get the space a browser reports
    /// geometry through.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_own_space(&self, layout_id: LayoutId, border_box: Bounds<Pixels>) -> Option<ElementSpace> {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.layout_engine.as_ref().unwrap().element_space(layout_id, border_box)
    }

    /// The matrix from the local space of the element of the given layout node to the window, as
    /// it would be inside [`Window::with_element_space`] of [`Window::layout_own_space`]: the
    /// transform in effect, and the element's own, seen through the perspective of its parent, in a 3D
    /// rendering context accumulated with the planes before it. As asked from the element's
    /// prepaint or paint listeners, that is the matrix the element's box is drawn through.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_to_window(&self, layout_id: LayoutId, border_box: Bounds<Pixels>) -> TransformationMatrix {
        match self.layout_own_space(layout_id, border_box) {
            Some(space) => self.enter_space(&space).matrix,
            None => self.transform(),
        }
    }

    /// Whether the back of the element of the given layout node faces the viewer: the 4x4 it accumulates in
    /// its 3D rendering context shows its back (see [`Matrix3d::shows_backface`]). What
    /// `backface-visibility: hidden` hides, which is the element's to say and is not asked here, as for
    /// [`Window::layout_own_space`].
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_faces_away(&self, layout_id: LayoutId, border_box: Bounds<Pixels>) -> bool {
        let space = self.layout_own_space(layout_id, border_box).unwrap_or_default();
        self.enter_space(&space).accumulated.shows_backface()
    }

    /// The size of the given layout node as layout computed it, in logical pixels and before it is
    /// snapped to device pixels. It leaves no bounds behind, so it is safe to ask for a root that
    /// is not placed yet (see [`Self::with_fractional_element_origin`]).
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_unsnapped_size(&mut self, layout_id: LayoutId) -> Size<Pixels> {
        self.invalidator.debug_assert_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_ref()
            .unwrap()
            .layout_unsnapped_size(layout_id, scale_factor)
    }

    /// The padding and border widths the given layout node was laid out with, in
    /// logical pixels. They are the resolved ones: a percentage is a length, and a
    /// style that depends on state (hover, focus) is the state's.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_insets(&mut self, layout_id: LayoutId) -> LayoutInsets {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_insets(layout_id, scale_factor)
    }

    /// The border-box width the given layout node would have if its `width` were `auto`, in
    /// logical pixels and unrounded, in the context it was laid out in. `None` unless the node's
    /// style has `measure_natural_width` and it was laid out this frame.
    ///
    /// `min-width` and `max-width` still apply to it.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_natural_width(&mut self, layout_id: LayoutId) -> Option<Pixels> {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_ref()
            .unwrap()
            .layout_natural_width(layout_id, scale_factor)
    }

    /// What the layout engine of the window has done since the window was made.
    pub fn layout_counters(&self) -> LayoutCounters {
        self.layout_engine.as_ref().unwrap().counters()
    }

    #[cfg(test)]
    pub(crate) fn natural_passes(&self) -> usize {
        self.layout_engine.as_ref().unwrap().natural_passes()
    }

    /// The space the given layout node reserved for scrollbars, in logical pixels: its
    /// `scrollbar_width` on an axis whose `overflow` is `Scroll`, taken from the right and
    /// bottom of its padding box.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_scrollbar_size(&mut self, layout_id: LayoutId) -> Size<Pixels> {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_scrollbar_size(layout_id, scale_factor)
    }

    /// The content box of the given layout node's parent, in logical pixels:
    /// the box a percentage length on the node resolves against. `None` for a
    /// root node.
    ///
    /// This method should only be called as part of element drawing.
    pub fn layout_parent_content_size(&mut self, layout_id: LayoutId) -> Option<Size<Pixels>> {
        self.invalidator.debug_assert_paint_or_prepaint();

        let scale_factor = self.scale_factor();
        self.layout_engine
            .as_mut()
            .unwrap()
            .layout_parent_content_size(layout_id, scale_factor)
    }

    /// This method should be called during `prepaint`. You can use
    /// the returned [Hitbox] during `paint` or in an event handler
    /// to determine whether the inserted hitbox was the topmost.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn insert_hitbox(&mut self, bounds: Bounds<Pixels>, behavior: HitboxBehavior) -> Hitbox {
        self.insert_hitbox_shaped(bounds, behavior, CornerRadii::default(), None)
    }

    /// Like [`Window::insert_hitbox`], for an element with rounded corners and a `clip-path`.
    /// The pointer misses the hitbox in the corners rounded away by `corner_radii` (already
    /// clamped to `bounds`, as the box paints them), and the hitboxes inside it still hit through
    /// their own boxes. It only hits this hitbox, and every hitbox inserted inside it (see
    /// [`Window::with_hitbox_parent`]), where `clip` contains it. `clip` is in the same logical
    /// pixels as `bounds`, so resolve it with a scale factor of 1.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn insert_hitbox_shaped(
        &mut self,
        bounds: Bounds<Pixels>,
        behavior: HitboxBehavior,
        corner_radii: CornerRadii<Pixels>,
        clip: Option<ResolvedClipPath>,
    ) -> Hitbox {
        self.invalidator.debug_assert_prepaint();

        let content_mask = self.content_mask();
        let id = match self.patch.hitbox_ids.as_mut().and_then(|recorded| recorded.next()) {
            Some(id) => id,
            None => {
                let id = self.next_hitbox_id;
                self.next_hitbox_id = self.next_hitbox_id.next();
                id
            }
        };
        let identity = (!self.element_id_stack.is_empty())
            .then(|| GlobalElementId::new(&self.element_id_stack));
        if identity.is_some() && self.captured_identity == identity && self.patch.hitbox_ids.is_none() {
            self.captured_hitbox = Some(id);
        }
        let hitbox = Hitbox {
            id,
            bounds,
            content_mask,
            behavior,
            corner_radii,
            identity,
            parent: self.hitbox_parent_stack.last().copied(),
            clip: clip.map(Rc::new),
            exact_clips: self.exact_clips.clone(),
            unclipped: self.is_prepainting_unclipped(),
            space: self.transform_stack.last().map(|ambient| ambient.space.clone()),
            local_clip: self.transform_stack.last().and_then(|ambient| ambient.local_clip),
        };
        self.next_frame.hitboxes.push(hitbox.clone());
        self.next_frame.hitboxes_changed();
        hitbox
    }

    /// Runs `f` with `parent` as the hitbox enclosing every hitbox it inserts. Elements that insert
    /// a hitbox and then prepaint children must wrap the children in this. `Div` and the other
    /// [`crate::Interactivity`] based elements already do.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn with_hitbox_parent<R>(&mut self, parent: &Hitbox, f: impl FnOnce(&mut Self) -> R) -> R {
        self.invalidator.debug_assert_prepaint();
        self.hitbox_parent_stack.push(parent.id);
        let result = f(self);
        self.hitbox_parent_stack.pop();
        result
    }

    /// Set a hitbox which will act as a control area of the platform window.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn insert_window_control_hitbox(&mut self, area: WindowControlArea, hitbox: Hitbox) {
        self.invalidator.debug_assert_paint();
        self.next_frame
            .window_control_hitboxes
            .push((WindowRegion::Control(area), hitbox));
    }

    /// Set a hitbox which is client area of the platform window: it carves a hole in the
    /// control areas registered before it, see [`Window::window_control_area_at`].
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn insert_window_client_hitbox(&mut self, hitbox: Hitbox) {
        self.invalidator.debug_assert_paint();
        self.next_frame
            .window_control_hitboxes
            .push((WindowRegion::Client, hitbox));
    }

    /// The control area of the platform window at `position`, which is what the platform asks
    /// for when the pointer is over the window (for example to start a window drag).
    ///
    /// With [`Window::set_dom_hit_testing`] on this follows Electron's app-region model
    /// instead of hit testing: it is rect-based and the entry registered last (paint order)
    /// whose hitbox bounds contain `position` wins, a client entry (see
    /// [`Window::insert_window_client_hitbox`]) yielding `None`, and a fullscreen window has no
    /// areas at all, as Electron does not drag one. Content masks, pass-through
    /// behaviour and z-order do not take part, so an overlay without an area over a drag area
    /// still drags, and a drag area is not cut by its parent's overflow clipping.
    ///
    /// With the mode off, it is the first control area whose hitbox is under the mouse
    /// according to hit testing, client entries are ignored and `position` is not used.
    pub fn window_control_area_at(&self, position: Point<Pixels>) -> Option<WindowControlArea> {
        let entries = &self.rendered_frame.window_control_hitboxes;
        if self.dom_hit_testing {
            // Electron does not drag a fullscreen window.
            if self.is_fullscreen() {
                return None;
            }
            return entries
                .iter()
                .rev()
                .find(|(_, hitbox)| hitbox.contains_window_point(position))
                .and_then(|(region, _)| match region {
                    WindowRegion::Control(area) => Some(*area),
                    WindowRegion::Client => None,
                });
        }
        entries.iter().find_map(|(region, hitbox)| match region {
            WindowRegion::Control(area) if self.mouse_hit_test.ids.contains(&hitbox.id) => {
                Some(*area)
            }
            _ => None,
        })
    }

    /// Sets the key context for the current element. This context will be used to translate
    /// keybindings into actions.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn set_key_context(&mut self, context: KeyContext) {
        self.invalidator.debug_assert_paint();
        self.next_frame.dispatch_tree.set_key_context(context);
    }

    /// Sets the focus handle for the current element. This handle will be used to manage focus state
    /// and keyboard event dispatch for the element.
    ///
    /// This method should only be called as part of the prepaint phase of element drawing.
    pub fn set_focus_handle(&mut self, focus_handle: &FocusHandle, _: &App) {
        self.invalidator.debug_assert_prepaint();
        if focus_handle.is_focused(self) {
            self.next_frame.focus = Some(focus_handle.id);
        }
        self.next_frame.dispatch_tree.set_focus_id(focus_handle.id);
    }

    /// Sets the view id for the current element, which will be used to manage view caching.
    ///
    /// This method should only be called as part of element prepaint. We plan on removing this
    /// method eventually when we solve some issues that require us to construct editor elements
    /// directly instead of always using editors via views.
    pub fn set_view_id(&mut self, view_id: EntityId) {
        self.invalidator.debug_assert_prepaint();
        self.next_frame.dispatch_tree.set_view_id(view_id);
    }

    /// Get the entity ID for the currently rendering view
    pub fn current_view(&self) -> EntityId {
        self.invalidator.debug_assert_paint_or_prepaint();
        self.rendered_entity_stack.last().copied().unwrap()
    }

    #[inline]
    pub(crate) fn with_rendered_view<R>(
        &mut self,
        id: EntityId,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.rendered_entity_stack.push(id);
        let result = f(self);
        self.rendered_entity_stack.pop();
        result
    }

    /// Executes the provided function with the specified image cache.
    pub fn with_image_cache<F, R>(&mut self, image_cache: Option<AnyImageCache>, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        if let Some(image_cache) = image_cache {
            self.image_cache_stack.push(image_cache);
            let result = f(self);
            self.image_cache_stack.pop();
            result
        } else {
            f(self)
        }
    }

    /// Sets an input handler, such as [`ElementInputHandler`][element_input_handler], which interfaces with the
    /// platform to receive textual input with proper integration with concerns such
    /// as IME interactions. This handler will be active for the upcoming frame until the following frame is
    /// rendered.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    ///
    /// [element_input_handler]: crate::ElementInputHandler
    pub fn handle_input(
        &mut self,
        focus_handle: &FocusHandle,
        input_handler: impl InputHandler,
        cx: &App,
    ) {
        self.invalidator.debug_assert_paint();

        if focus_handle.is_focused(self) {
            let cx = self.to_async(cx);
            self.next_frame
                .input_handlers
                .push(Some(PlatformInputHandler::new(cx, Box::new(input_handler))));
        }
    }

    /// Register a mouse event listener on the window for the next frame. The type of event
    /// is determined by the first parameter of the given listener. When the next frame is rendered
    /// the listener will be cleared.
    ///
    /// A listener registered inside [`Window::with_transform`] is given the position of the event
    /// in the local space it was registered in, and is not called at all when that space is flat.
    /// [`Window::mouse_position`] stays in the window.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_mouse_event<Event: MouseEvent>(
        &mut self,
        mut listener: impl FnMut(&Event, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame.mouse_listeners.push(Some(MouseListener {
            handler: Box::new(
                move |event: &dyn Any,
                      to_local: Option<&TransformationMatrix>,
                      phase: DispatchPhase,
                      window: &mut Window,
                      cx: &mut App| {
                    let Some(event) = event.downcast_ref::<Event>() else {
                        return;
                    };
                    match to_local {
                        None => listener(event, phase, window, cx),
                        Some(to_local) => {
                            let on_the_plane = Cell::new(true);
                            let local = event.with_position_mapped(&|position| {
                                map_point(to_local, position).unwrap_or_else(|| {
                                    on_the_plane.set(false);
                                    position
                                })
                            });
                            if on_the_plane.get() {
                                listener(&local, phase, window, cx)
                            }
                        }
                    }
                },
            ),
            space: self.transform_stack.last().map(|ambient| ambient.space.clone()),
        }));
    }

    /// Register a key event listener on this node for the next frame. The type of event
    /// is determined by the first parameter of the given listener. When the next frame is rendered
    /// the listener will be cleared.
    ///
    /// This is a fairly low-level method, so prefer using event handlers on elements unless you have
    /// a specific need to register a listener yourself.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_key_event<Event: KeyEvent>(
        &mut self,
        listener: impl Fn(&Event, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame.dispatch_tree.on_key_event(Rc::new(
            move |event: &dyn Any, phase, window: &mut Window, cx: &mut App| {
                if let Some(event) = event.downcast_ref::<Event>() {
                    listener(event, phase, window, cx)
                }
            },
        ));
    }

    /// Register a key event listener on the dispatch root for the next frame.
    /// Unlike [`Window::on_key_event`], this listener receives events regardless
    /// of which element has focus. Key bindings and actions run first and can
    /// consume the event. Otherwise, the listener participates in normal capture
    /// and bubble propagation for this window.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_root_key_event<Event: KeyEvent>(
        &mut self,
        listener: impl Fn(&Event, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame.root_key_listeners.push(Some(Rc::new(
            move |event: &dyn Any, phase, window: &mut Window, cx: &mut App| {
                if let Some(event) = event.downcast_ref::<Event>() {
                    listener(event, phase, window, cx)
                }
            },
        )));
    }

    /// Register a modifiers changed event listener on the window for the next frame.
    ///
    /// This is a fairly low-level method, so prefer using event handlers on elements unless you have
    /// a specific need to register a global listener.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_modifiers_changed(
        &mut self,
        listener: impl Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame.dispatch_tree.on_modifiers_changed(Rc::new(
            move |event: &ModifiersChangedEvent, window: &mut Window, cx: &mut App| {
                listener(event, window, cx)
            },
        ));
    }

    /// Register a listener to be called when the given focus handle or one of its descendants receives focus.
    /// This does not fire if the given focus handle - or one of its descendants - was previously focused.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_in(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if event.is_focus_in(focus_id) {
                    listener(window, cx);
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    /// Register a listener to be called when the given focus handle or one of its descendants loses focus.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_out(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(FocusOutEvent, &mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if let Some(blurred_id) = event.previous_focus_path.last().copied()
                    && event.is_focus_out(focus_id)
                {
                    let event = FocusOutEvent {
                        blurred: WeakFocusHandle {
                            id: blurred_id,
                            handles: Arc::downgrade(&cx.focus_handles),
                        },
                    };
                    listener(event, window, cx)
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    fn reset_cursor_style(&self, cx: &mut App) {
        // Set the cursor only if we're the active window.
        // Over a native surface the cursor is the native view's.
        if self.is_window_hovered() && !crate::composition::pointer_over_native_surface(self) {
            // A drag can start before the next paint records its cursor in the frame.
            let style = match cx.active_drag_cursor_style() {
                Some(drag_style) if !self.drag_area_overrides_cursor() => drag_style,
                _ => self.pointer_cursor_style(),
            };
            cx.platform.set_cursor_style(style);
        }
    }

    /// The cursor the window asks the platform for at the pointer's last hit test: the last
    /// request of the rendered frame whose hitbox is hovered, the arrow over a window drag
    /// area, and the arrow when nothing asks. It changes with a mouse move or a draw, and
    /// whether the platform shows it depends on the window being active, which this does not.
    pub fn pointer_cursor_style(&self) -> CursorStyle {
        if self.drag_area_overrides_cursor() {
            CursorStyle::Arrow
        } else {
            self.rendered_frame
                .cursor_style(self)
                .unwrap_or(CursorStyle::Arrow)
        }
    }

    /// A window drag area shows the arrow whatever the page asks for, as in Electron. While a
    /// button is held, the cursor stays the arrow if the press began in a drag area (the window
    /// is about to move), and otherwise belongs to whatever the gesture is.
    fn drag_area_overrides_cursor(&self) -> bool {
        if !self.dom_hit_testing || self.pointer_outside {
            return false;
        }
        if self.pressed_mouse_buttons.is_empty() {
            self.window_control_area_at(self.mouse_position) == Some(WindowControlArea::Drag)
        } else {
            self.press_began_in_drag_area
        }
    }

    fn end_press_if_none_held(&mut self) {
        if self.pressed_mouse_buttons.is_empty() {
            self.press_began_in_drag_area = false;
        }
    }

    /// Dispatch a given keystroke as though the user had typed it.
    /// You can create a keystroke with Keystroke::parse("").
    pub fn dispatch_keystroke(&mut self, keystroke: Keystroke, cx: &mut App) -> bool {
        self.dispatch_native_keystroke(keystroke, NativeKey::default(), cx)
    }

    /// [`Self::dispatch_keystroke`] for a key whose physical key and layout
    /// character are known, as a platform would report them.
    pub fn dispatch_native_keystroke(
        &mut self,
        keystroke: Keystroke,
        native_key: NativeKey,
        cx: &mut App,
    ) -> bool {
        let keystroke = keystroke.with_simulated_ime();
        let is_composing = self.is_composing(cx);
        let result = self.dispatch_event(
            PlatformInput::KeyDown(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
                native_key,
                is_composing,
            }),
            cx,
        );
        if !result.propagate {
            return true;
        }

        if let Some(input) = keystroke.key_char
            && let Some(mut input_handler) = self.platform_window.take_input_handler()
        {
            input_handler.dispatch_input(&input, self, cx);
            self.platform_window.set_input_handler(input_handler);
            return true;
        }

        false
    }

    /// Whether the focused input handler has marked text, which is what an input
    /// method composition leaves in it.
    pub fn is_composing(&mut self, cx: &mut App) -> bool {
        let mut composing = false;
        self.with_platform_input_handler(cx, |input_handler, window, cx| {
            composing = input_handler.is_composing(window, cx)
        });
        composing
    }

    /// Calls the focused input handler as the platform's input method does while composing:
    /// `input` replaces the marked text, or the selection when nothing is marked, and stays
    /// marked. Returns whether there was an input handler to call.
    pub fn dispatch_marked_text(&mut self, input: &str, cx: &mut App) -> bool {
        self.with_platform_input_handler(cx, |input_handler, window, cx| {
            input_handler.dispatch_marked_input(input, window, cx)
        })
    }

    /// Ends the composition with `input` as the final text, as the input method does when the
    /// user commits. Returns whether there was an input handler to call.
    pub fn dispatch_composed_text(&mut self, input: &str, cx: &mut App) -> bool {
        self.with_platform_input_handler(cx, |input_handler, window, cx| {
            input_handler.dispatch_input(input, window, cx)
        })
    }

    /// Ends the composition and keeps the marked text, as the input method does when it
    /// commits without replacing anything. Returns whether there was an input handler to call.
    pub fn dispatch_unmark_text(&mut self, cx: &mut App) -> bool {
        self.with_platform_input_handler(cx, |input_handler, window, cx| {
            input_handler.dispatch_unmark(window, cx)
        })
    }

    fn with_platform_input_handler(
        &mut self,
        cx: &mut App,
        f: impl FnOnce(&mut PlatformInputHandler, &mut Window, &mut App),
    ) -> bool {
        let Some(mut input_handler) = self.platform_window.take_input_handler() else {
            return false;
        };
        f(&mut input_handler, self, cx);
        self.platform_window.set_input_handler(input_handler);
        true
    }

    /// Return a key binding string for an action, to display in the UI. Uses the highest precedence
    /// binding for the action (last binding added to the keymap).
    pub fn keystroke_text_for(&self, action: &dyn Action) -> String {
        self.highest_precedence_binding_for_action(action)
            .map(|binding| {
                binding
                    .keystrokes()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_else(|| action.name().to_string())
    }

    pub(crate) fn dispatch_serial(&self) -> u64 {
        self.dispatch_serial
    }

    /// Dispatch a mouse or keyboard event on the window.
    #[profiling::function]
    pub fn dispatch_event(&mut self, event: PlatformInput, cx: &mut App) -> DispatchEventResult {
        let _dispatching = DispatchScope::enter(&self.dispatch_depth);
        self.dispatch_serial += 1;
        #[cfg(feature = "profiler")]
        self.window_profiler.begin_input(event.kind_name());
        let update_count_before = self.invalidator.update_count();
        // Track input modality for focus-visible styling and hover suppression.
        // Hover is suppressed during keyboard modality so that keyboard navigation
        // doesn't show hover highlights on the item under the mouse cursor.
        let old_modality = self.last_input_modality;
        self.last_input_modality = match &event {
            PlatformInput::KeyDown(_) | PlatformInput::ImeKeyDown(_) => InputModality::Keyboard,
            // A drag is deliberate; only an idle pointer gets the slop.
            PlatformInput::MouseMove(mouse_move)
                if old_modality == InputModality::Keyboard
                    && mouse_move.pressed_button.is_none()
                    && (mouse_move.position - self.keyboard_modality_mouse_origin).magnitude()
                        <= f64::from(KEYBOARD_MODALITY_MOUSE_SLOP) =>
            {
                InputModality::Keyboard
            }
            PlatformInput::MouseMove(_) | PlatformInput::MouseDown(_) => InputModality::Mouse,
            PlatformInput::Touch(_) => InputModality::Touch,
            _ => self.last_input_modality,
        };
        if self.last_input_modality == InputModality::Keyboard
            && old_modality != InputModality::Keyboard
        {
            self.keyboard_modality_mouse_origin = self.mouse_position;
        }
        if self.last_input_modality != old_modality {
            self.refresh();
        }

        // Handlers may set this to false by calling `stop_propagation`.
        cx.propagate_event = true;
        // Handlers may set this to true by calling `prevent_default`.
        self.default_prevented = false;
        self.drag_operation = None;

        let event = match event {
            // Track the mouse position with our own state, since accessing the platform
            // API for the mouse position can only occur on the main thread.
            PlatformInput::MouseMove(mouse_move) => {
                self.mouse_position = mouse_move.position;
                self.modifiers = mouse_move.modifiers;
                PlatformInput::MouseMove(mouse_move)
            }
            PlatformInput::MouseDown(mouse_down) => {
                self.mouse_position = mouse_down.position;
                self.modifiers = mouse_down.modifiers;
                PlatformInput::MouseDown(mouse_down)
            }
            PlatformInput::MouseUp(mouse_up) => {
                self.mouse_position = mouse_up.position;
                self.modifiers = mouse_up.modifiers;
                PlatformInput::MouseUp(mouse_up)
            }
            PlatformInput::MousePressure(mouse_pressure) => {
                PlatformInput::MousePressure(mouse_pressure)
            }
            PlatformInput::MouseExited(mouse_exited) => {
                self.modifiers = mouse_exited.modifiers;
                PlatformInput::MouseExited(mouse_exited)
            }
            PlatformInput::ModifiersChanged(modifiers_changed) => {
                self.modifiers = modifiers_changed.modifiers;
                self.capslock = modifiers_changed.capslock;
                PlatformInput::ModifiersChanged(modifiers_changed)
            }
            PlatformInput::ScrollWheel(scroll_wheel) => {
                self.mouse_position = scroll_wheel.position;
                self.modifiers = scroll_wheel.modifiers;
                PlatformInput::ScrollWheel(scroll_wheel)
            }
            PlatformInput::Pinch(pinch) => {
                self.mouse_position = pinch.position;
                self.modifiers = pinch.modifiers;
                PlatformInput::Pinch(pinch)
            }
            // Translate dragging and dropping of external files from the operating system
            // to internal drag and drop events.
            PlatformInput::FileDrop(file_drop) => match file_drop {
                FileDropEvent::Entered { position, paths } => {
                    self.mouse_position = position;
                    let source_window = self.handle.window_id();
                    if !cx.restore_platform_drag(source_window) && cx.active_drag.is_none() {
                        cx.active_drag = Some(AnyDrag {
                            value: Arc::new(paths.clone()),
                            view: cx.new(|_| paths).into(),
                            cursor_offset: position,
                            cursor_style: None,
                            external_payload_source: None,
                        });
                    }
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::default(),
                    })
                }
                FileDropEvent::Pending { position } => {
                    self.mouse_position = position;
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::default(),
                    })
                }
                FileDropEvent::Submit { position } => {
                    cx.activate(true);
                    self.mouse_position = position;
                    PlatformInput::MouseUp(MouseUpEvent {
                        button: MouseButton::Left,
                        position,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                    })
                }
                FileDropEvent::Exited => {
                    if !cx.hand_restored_drag_to_platform(self.handle.window_id()) {
                        cx.active_drag.take();
                    }
                    self.refresh();
                    PlatformInput::FileDrop(FileDropEvent::Exited)
                }
                FileDropEvent::Ended => {
                    cx.end_platform_drag(self.handle.window_id());
                    self.refresh();
                    PlatformInput::FileDrop(FileDropEvent::Ended)
                }
            },
            PlatformInput::Touch(touch) => PlatformInput::Touch(touch),
            PlatformInput::KeyDown(_) | PlatformInput::KeyUp(_) | PlatformInput::ImeKeyDown(_) => {
                event
            }
        };

        match &event {
            PlatformInput::MouseDown(mouse_down) => {
                if self.pressed_mouse_buttons.is_empty() {
                    self.press_began_in_drag_area = self.dom_hit_testing
                        && self.window_control_area_at(mouse_down.position)
                            == Some(WindowControlArea::Drag);
                }
                if !self.pressed_mouse_buttons.contains(&mouse_down.button) {
                    self.pressed_mouse_buttons.push(mouse_down.button);
                }
            }
            PlatformInput::MouseUp(mouse_up) => {
                self.pressed_mouse_buttons
                    .retain(|button| *button != mouse_up.button);
                self.end_press_if_none_held();
            }
            PlatformInput::MouseMove(mouse_move) => {
                match mouse_move.pressed_button {
                    Some(button) => {
                        if !self.pressed_mouse_buttons.contains(&button) {
                            self.pressed_mouse_buttons.push(button);
                        }
                    }
                    None => self.pressed_mouse_buttons.clear(),
                }
                self.end_press_if_none_held();
            }
            _ => {}
        }

        match &event {
            PlatformInput::MouseExited(_) => {
                self.pointer_outside = true;
                // Hover styles are read at paint, and nothing else repaints for an exit.
                if !self.mouse_hit_test.ids.is_empty() {
                    self.refresh();
                }
            }
            PlatformInput::MouseMove(_)
            | PlatformInput::MouseDown(_)
            | PlatformInput::MouseUp(_)
            | PlatformInput::ScrollWheel(_)
            | PlatformInput::Pinch(_) => self.pointer_outside = false,
            _ => {}
        }

        if let Some(any_mouse_event) = event.mouse_event() {
            self.dispatch_mouse_event(any_mouse_event, cx);
        } else if let Some(any_key_event) = event.keyboard_event() {
            self.dispatch_key_event(any_key_event, cx);
        } else if let PlatformInput::ImeKeyDown(key_down_event) = &event {
            self.dispatch_ime_keystroke_observers(key_down_event, cx);
        }

        // Must run after the move is dispatched: the platform owns the gesture afterwards, so this
        // is the last chance for drag listeners to see the pointer leave and reset their state.
        self.promote_external_drag_to_platform(&event, cx);

        let caused_invalidation = self.invalidator.update_count() > update_count_before;
        if caused_invalidation {
            self.input_rate_tracker.borrow_mut().record_input();
        }
        #[cfg(feature = "profiler")]
        self.window_profiler.end_input(caused_invalidation);

        DispatchEventResult {
            propagate: cx.propagate_event,
            default_prevented: self.default_prevented,
            drag_operation: self.drag_operation,
        }
    }

    fn promote_external_drag_to_platform(&mut self, event: &PlatformInput, cx: &mut App) {
        let PlatformInput::MouseMove(mouse_move) = event else {
            return;
        };
        if mouse_move.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if Bounds::new(Point::default(), self.viewport_size).contains(&mouse_move.position) {
            return;
        }
        if !self.platform_window.can_start_external_drag() {
            return;
        }
        let Some(payload_source) = cx
            .active_drag
            .as_mut()
            .and_then(|drag| drag.external_payload_source.take())
        else {
            return;
        };
        let Some(payload) = payload_source(self, cx) else {
            return;
        };
        if self.platform_window.start_external_drag(&payload)
            && cx.hand_active_drag_to_platform(self.handle.window_id())
        {
            self.refresh();
        }
    }

    fn dispatch_mouse_event(&mut self, event: &dyn Any, cx: &mut App) {
        let hit_test = if self.pointer_outside {
            HitTest::default()
        } else {
            self.rendered_frame
                .hit_test(self.mouse_position(), self.dom_hit_testing)
        };
        self.mouse_hit_test = hit_test;

        #[cfg(any(feature = "inspector", debug_assertions))]
        if self.is_inspector_picking(cx) {
            self.reset_cursor_style(cx);
            self.handle_inspector_mouse_event(event, cx);
            // When inspector is picking, all other mouse handling is skipped.
            return;
        }

        let mut mouse_listeners = mem::take(&mut self.rendered_frame.mouse_listeners);

        // Capture phase, events bubble from back to front. Handlers for this phase are used for
        // special purposes, such as detecting events outside of a given Bounds.
        for listener in &mut mouse_listeners {
            let listener = listener.as_mut().unwrap();
            listener.call(event, DispatchPhase::Capture, self, cx);
            if !cx.propagate_event {
                break;
            }
        }

        // Bubble phase, where most normal handlers do their work.
        if cx.propagate_event {
            for listener in mouse_listeners.iter_mut().rev() {
                let listener = listener.as_mut().unwrap();
                listener.call(event, DispatchPhase::Bubble, self, cx);
                if !cx.propagate_event {
                    break;
                }
            }
        }

        self.rendered_frame.mouse_listeners = mouse_listeners;

        if cx.has_active_drag() {
            if event.is::<MouseMoveEvent>() {
                // If this was a mouse move event, redraw the window so that the
                // active drag can follow the mouse cursor.
                self.refresh();
            } else if event.is::<MouseUpEvent>() {
                // If this was a mouse up event, cancel the active drag and redraw
                // the window.
                cx.active_drag = None;
                self.refresh();
            }
        }

        // Auto-release pointer capture on mouse up
        if event.is::<MouseUpEvent>() && self.captured_hitbox.is_some() {
            self.release_pointer();
        }

        // Runs after the listeners so that a drag they start takes effect in this event. Resolving
        // the cursor any earlier would briefly select whatever is under the pointer instead.
        self.reset_cursor_style(cx);
    }

    fn dispatch_key_event(&mut self, event: &dyn Any, cx: &mut App) {
        if self.invalidator.is_dirty() {
            self.draw(cx).clear(cx);
        }

        let node_id = self.focus_node_id_in_rendered_frame(self.focus);
        let dispatch_path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);

        let mut keystroke: Option<Keystroke> = None;

        if let Some(event) = event.downcast_ref::<ModifiersChangedEvent>() {
            if event.modifiers.number_of_modifiers() == 0
                && self.pending_modifier.modifiers.number_of_modifiers() == 1
                && !self.pending_modifier.saw_other_input
            {
                let key = match self.pending_modifier.modifiers {
                    modifiers if modifiers.shift => Some("shift"),
                    modifiers if modifiers.control => Some("control"),
                    modifiers if modifiers.alt => Some("alt"),
                    modifiers if modifiers.platform => Some("platform"),
                    modifiers if modifiers.function => Some("function"),
                    _ => None,
                };
                if let Some(key) = key {
                    keystroke = Some(Keystroke {
                        key: key.to_string(),
                        key_char: None,
                        modifiers: Modifiers::default(),
                    });
                }
            }

            if self.pending_modifier.modifiers.number_of_modifiers() == 0
                && event.modifiers.number_of_modifiers() == 1
            {
                self.pending_modifier.saw_other_input = false
            } else if event.modifiers.number_of_modifiers() > 1 {
                self.pending_modifier.saw_other_input = true
            }
            self.pending_modifier.modifiers = event.modifiers
        } else if let Some(key_down_event) = event.downcast_ref::<KeyDownEvent>() {
            self.pending_modifier.saw_other_input = true;
            keystroke = Some(key_down_event.keystroke.clone());
            if key_down_event.keystroke.key_char.is_some()
                && matches!(
                    cx.cursor_hide_mode,
                    CursorHideMode::OnTyping | CursorHideMode::OnTypingAndAction
                )
            {
                cx.platform.hide_cursor_until_mouse_moves();
            }
        }

        let Some(keystroke) = keystroke else {
            self.finish_dispatch_key_event(event, dispatch_path, self.context_stack(), cx);
            return;
        };

        cx.propagate_event = true;
        self.dispatch_keystroke_interceptors(event, self.context_stack(), cx);
        if !cx.propagate_event {
            self.finish_dispatch_key_event(event, dispatch_path, self.context_stack(), cx);
            return;
        }

        let mut currently_pending = self.pending_input.take().unwrap_or_default();
        if currently_pending.focus.is_some() && currently_pending.focus != self.focus {
            currently_pending = PendingInput::default();
        }

        let match_result = self.rendered_frame.dispatch_tree.dispatch_key(
            currently_pending.keystrokes,
            keystroke,
            &dispatch_path,
        );

        if !match_result.to_replay.is_empty() {
            self.replay_pending_input(match_result.to_replay, cx);
            cx.propagate_event = true;
        }

        if !match_result.pending.is_empty() {
            currently_pending.timer.take();
            currently_pending.keystrokes = match_result.pending;
            currently_pending.focus = self.focus;

            let text_input_requires_timeout = event
                .downcast_ref::<KeyDownEvent>()
                .filter(|key_down| key_down.keystroke.key_char.is_some())
                .and_then(|_| self.platform_window.take_input_handler())
                .map_or(false, |mut input_handler| {
                    let accepts = input_handler.accepts_text_input(self, cx);
                    self.platform_window.set_input_handler(input_handler);
                    accepts
                });

            currently_pending.needs_timeout |=
                match_result.pending_has_binding || text_input_requires_timeout;

            if currently_pending.needs_timeout {
                currently_pending.timer = Some(self.spawn(cx, async move |cx| {
                    cx.background_executor.timer(Duration::from_secs(1)).await;
                    cx.update(move |window, cx| {
                        let Some(currently_pending) = window
                            .pending_input
                            .take()
                            .filter(|pending| pending.focus == window.focus)
                        else {
                            return;
                        };

                        let node_id = window.focus_node_id_in_rendered_frame(window.focus);
                        let dispatch_path =
                            window.rendered_frame.dispatch_tree.dispatch_path(node_id);

                        let to_replay = window
                            .rendered_frame
                            .dispatch_tree
                            .flush_dispatch(currently_pending.keystrokes, &dispatch_path);

                        window.pending_input_changed(cx);
                        window.replay_pending_input(to_replay, cx)
                    })
                    .log_err();
                }));
            } else {
                currently_pending.timer = None;
            }
            self.pending_input = Some(currently_pending);
            self.pending_input_changed(cx);
            cx.propagate_event = false;
            return;
        }

        let skip_bindings = event
            .downcast_ref::<KeyDownEvent>()
            .filter(|key_down_event| key_down_event.prefer_character_input)
            .map(|_| {
                self.platform_window
                    .take_input_handler()
                    .map_or(false, |mut input_handler| {
                        let accepts = input_handler.accepts_text_input(self, cx);
                        self.platform_window.set_input_handler(input_handler);
                        // If modifiers are not excessive (e.g. AltGr), and the input handler is accepting text input,
                        // we prefer the text input over bindings.
                        accepts
                    })
            })
            .unwrap_or(false);

        if !skip_bindings {
            for binding in match_result.bindings {
                self.dispatch_action_on_node(node_id, binding.action.as_ref(), cx);
                if !cx.propagate_event {
                    self.dispatch_keystroke_observers(
                        event,
                        Some(binding.action),
                        match_result.context_stack,
                        cx,
                    );
                    self.pending_input_changed(cx);
                    return;
                }
            }
        }

        self.finish_dispatch_key_event(event, dispatch_path, match_result.context_stack, cx);
        self.pending_input_changed(cx);
    }

    fn finish_dispatch_key_event(
        &mut self,
        event: &dyn Any,
        dispatch_path: SmallVec<[DispatchNodeId; 32]>,
        context_stack: Vec<KeyContext>,
        cx: &mut App,
    ) {
        self.dispatch_key_down_up_event(event, &dispatch_path, cx);
        if !cx.propagate_event {
            return;
        }

        self.dispatch_modifiers_changed_event(event, &dispatch_path, cx);
        if !cx.propagate_event {
            return;
        }

        self.dispatch_keystroke_observers(event, None, context_stack, cx);
    }

    pub(crate) fn pending_input_changed(&mut self, cx: &mut App) {
        self.pending_input_observers
            .clone()
            .retain(&(), |callback| callback(self, cx));
    }

    fn dispatch_key_down_up_event(
        &mut self,
        event: &dyn Any,
        dispatch_path: &SmallVec<[DispatchNodeId; 32]>,
        cx: &mut App,
    ) {
        let root_key_listeners = self
            .rendered_frame
            .root_key_listeners
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();

        // Capture phase
        for listener in &root_key_listeners {
            listener(event, DispatchPhase::Capture, self, cx);
            if !cx.propagate_event {
                return;
            }
        }
        for node_id in dispatch_path {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);

            for key_listener in node.key_listeners().to_vec() {
                key_listener(event, DispatchPhase::Capture, self, cx);
                if !cx.propagate_event {
                    return;
                }
            }
        }

        // Bubble phase
        for node_id in dispatch_path.iter().rev() {
            // Handle low level key events
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for key_listener in node.key_listeners().to_vec() {
                key_listener(event, DispatchPhase::Bubble, self, cx);
                if !cx.propagate_event {
                    return;
                }
            }
        }
        for listener in &root_key_listeners {
            listener(event, DispatchPhase::Bubble, self, cx);
            if !cx.propagate_event {
                return;
            }
        }
    }

    fn dispatch_modifiers_changed_event(
        &mut self,
        event: &dyn Any,
        dispatch_path: &SmallVec<[DispatchNodeId; 32]>,
        cx: &mut App,
    ) {
        let Some(event) = event.downcast_ref::<ModifiersChangedEvent>() else {
            return;
        };
        for node_id in dispatch_path.iter().rev() {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for listener in node.modifiers_changed_listeners().to_vec() {
                listener(event, self, cx);
                if !cx.propagate_event {
                    return;
                }
            }
        }
    }

    /// Pending input that can still complete a binding. Input left over from a previous focus can
    /// never complete one.
    fn active_pending_input(&self) -> Option<&PendingInput> {
        self.pending_input
            .as_ref()
            .filter(|pending_input| pending_input.focus == self.focus)
    }

    /// Determine whether a potential multi-stroke key binding is in progress on this window.
    pub fn has_pending_keystrokes(&self) -> bool {
        self.active_pending_input().is_some()
    }

    pub(crate) fn clear_pending_keystrokes(&mut self) {
        self.pending_input.take();
    }

    /// Returns the currently pending input keystrokes that might result in a multi-stroke key binding.
    pub fn pending_input_keystrokes(&self) -> Option<&[Keystroke]> {
        self.active_pending_input()
            .map(|pending_input| pending_input.keystrokes.as_slice())
    }

    fn replay_pending_input(&mut self, replays: SmallVec<[Replay; 1]>, cx: &mut App) {
        let node_id = self.focus_node_id_in_rendered_frame(self.focus);
        let dispatch_path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);

        'replay: for replay in replays {
            let event = KeyDownEvent {
                keystroke: replay.keystroke.clone(),
                is_held: false,
                prefer_character_input: true,
                native_key: NativeKey::default(),
                is_composing: false,
            };

            cx.propagate_event = true;
            for binding in replay.bindings {
                self.dispatch_action_on_node(node_id, binding.action.as_ref(), cx);
                if !cx.propagate_event {
                    self.dispatch_keystroke_observers(
                        &event,
                        Some(binding.action),
                        Vec::default(),
                        cx,
                    );
                    continue 'replay;
                }
            }

            self.dispatch_key_down_up_event(&event, &dispatch_path, cx);
            if !cx.propagate_event {
                continue 'replay;
            }
            if let Some(input) = replay.keystroke.key_char.as_ref().cloned()
                && let Some(mut input_handler) = self.platform_window.take_input_handler()
            {
                input_handler.dispatch_input(&input, self, cx);
                self.platform_window.set_input_handler(input_handler)
            }
        }
    }

    fn focus_node_id_in_rendered_frame(&self, focus_id: Option<FocusId>) -> DispatchNodeId {
        focus_id
            .and_then(|focus_id| {
                self.rendered_frame
                    .dispatch_tree
                    .focusable_node_id(focus_id)
            })
            .unwrap_or_else(|| self.rendered_frame.dispatch_tree.root_node_id())
    }

    fn dispatch_action_on_node(
        &mut self,
        node_id: DispatchNodeId,
        action: &dyn Action,
        cx: &mut App,
    ) {
        self.dispatch_action_on_node_inner(node_id, action, cx);

        if !cx.propagate_event
            && cx.cursor_hide_mode == CursorHideMode::OnTypingAndAction
            && self.last_input_was_keyboard()
        {
            cx.platform.hide_cursor_until_mouse_moves();
        }
    }

    fn dispatch_action_on_node_inner(
        &mut self,
        node_id: DispatchNodeId,
        action: &dyn Action,
        cx: &mut App,
    ) {
        let dispatch_path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);

        // Capture phase for global actions.
        cx.propagate_event = true;
        if let Some(mut global_listeners) = cx
            .global_action_listeners
            .remove(&action.as_any().type_id())
        {
            for listener in &global_listeners {
                #[cfg(feature = "profiler")]
                self.window_profiler.begin_action_handler(action, cx);
                listener(action.as_any(), DispatchPhase::Capture, cx);
                #[cfg(feature = "profiler")]
                self.window_profiler.end_action_handler();
                if !cx.propagate_event {
                    break;
                }
            }

            global_listeners.extend(
                cx.global_action_listeners
                    .remove(&action.as_any().type_id())
                    .unwrap_or_default(),
            );

            cx.global_action_listeners
                .insert(action.as_any().type_id(), global_listeners);
        }

        if !cx.propagate_event {
            return;
        }

        // Capture phase for window actions.
        for node_id in &dispatch_path {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for DispatchActionListener {
                action_type,
                listener,
            } in node.action_listeners().to_vec()
            {
                let any_action = action.as_any();
                if action_type == any_action.type_id() {
                    #[cfg(feature = "profiler")]
                    self.window_profiler.begin_action_handler(action, cx);
                    listener(any_action, DispatchPhase::Capture, self, cx);
                    #[cfg(feature = "profiler")]
                    self.window_profiler.end_action_handler();

                    if !cx.propagate_event {
                        return;
                    }
                }
            }
        }

        // Bubble phase for window actions.
        for node_id in dispatch_path.iter().rev() {
            let node = self.rendered_frame.dispatch_tree.node(*node_id);
            for DispatchActionListener {
                action_type,
                listener,
            } in node.action_listeners().to_vec()
            {
                let any_action = action.as_any();
                if action_type == any_action.type_id() {
                    cx.propagate_event = false; // Actions stop propagation by default during the bubble phase
                    #[cfg(feature = "profiler")]
                    self.window_profiler.begin_action_handler(action, cx);
                    listener(any_action, DispatchPhase::Bubble, self, cx);
                    #[cfg(feature = "profiler")]
                    self.window_profiler.end_action_handler();

                    if !cx.propagate_event {
                        return;
                    }
                }
            }
        }

        // Bubble phase for global actions.
        if let Some(mut global_listeners) = cx
            .global_action_listeners
            .remove(&action.as_any().type_id())
        {
            for listener in global_listeners.iter().rev() {
                cx.propagate_event = false; // Actions stop propagation by default during the bubble phase

                #[cfg(feature = "profiler")]
                self.window_profiler.begin_action_handler(action, cx);
                listener(action.as_any(), DispatchPhase::Bubble, cx);
                #[cfg(feature = "profiler")]
                self.window_profiler.end_action_handler();
                if !cx.propagate_event {
                    break;
                }
            }

            global_listeners.extend(
                cx.global_action_listeners
                    .remove(&action.as_any().type_id())
                    .unwrap_or_default(),
            );

            cx.global_action_listeners
                .insert(action.as_any().type_id(), global_listeners);
        }
    }

    /// Register the given handler to be invoked whenever the global of the given type
    /// is updated.
    pub fn observe_global<G: Global>(
        &mut self,
        cx: &mut App,
        f: impl Fn(&mut Window, &mut App) + 'static,
    ) -> crate::Subscription {
        let window_handle = self.handle;
        let (subscription, activate) = cx.global_observers.insert(
            TypeId::of::<G>(),
            Box::new(move |cx| {
                window_handle
                    .update(cx, |_, window, cx| f(window, cx))
                    .is_ok()
            }),
        );
        cx.defer(move |_| activate());
        subscription
    }

    /// Focus the current window and bring it to the foreground at the platform level.
    pub fn activate_window(&self) {
        self.platform_window.activate();
    }

    /// Requests that the operating system draw attention to this window.
    pub fn request_attention(&self) {
        self.platform_window.request_attention();
    }

    /// Minimize the current window at the platform level.
    pub fn minimize_window(&self) {
        self.platform_window.minimize();
    }

    /// Toggle full screen status on the current window at the platform level.
    pub fn toggle_fullscreen(&self) {
        self.platform_window.toggle_fullscreen();
    }

    /// Toggle simple (borderless) fullscreen, where the window covers the entire
    /// screen including the menu bar and, on notched displays, the area around the
    /// notch. Unlike [`Window::toggle_fullscreen`], this does not move the window
    /// into its own Mission Control space. Only has an effect on macOS.
    pub fn toggle_simple_fullscreen(&self) {
        self.platform_window.toggle_simple_fullscreen();
    }

    /// Updates the IME panel position suggestions for languages like japanese, chinese.
    pub fn invalidate_character_coordinates(&self) {
        self.on_next_frame(|window, cx| {
            if let Some(mut input_handler) = window.platform_window.take_input_handler() {
                if let Some(bounds) = input_handler.selected_bounds(window, cx) {
                    window.platform_window.update_ime_position(bounds);
                }
                window.platform_window.set_input_handler(input_handler);
            }
        });
    }

    /// Present a platform dialog.
    /// The provided message will be presented, along with buttons for each answer.
    /// When a button is clicked, the returned Receiver will receive the index of the clicked button.
    pub fn prompt<T>(
        &mut self,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[T],
        cx: &mut App,
    ) -> oneshot::Receiver<usize>
    where
        T: Clone + Into<PromptButton>,
    {
        let prompt_builder = cx.prompt_builder.take();
        let Some(prompt_builder) = prompt_builder else {
            unreachable!("Re-entrant window prompting is not supported by GPUI");
        };

        let answers = answers
            .iter()
            .map(|answer| answer.clone().into())
            .collect::<Vec<_>>();

        let receiver = match &prompt_builder {
            PromptBuilder::Default => self
                .platform_window
                .prompt(level, message, detail, &answers)
                .unwrap_or_else(|| {
                    self.build_custom_prompt(&prompt_builder, level, message, detail, &answers, cx)
                }),
            PromptBuilder::Custom(_) => {
                self.build_custom_prompt(&prompt_builder, level, message, detail, &answers, cx)
            }
        };

        cx.prompt_builder = Some(prompt_builder);

        receiver
    }

    fn build_custom_prompt(
        &mut self,
        prompt_builder: &PromptBuilder,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
        cx: &mut App,
    ) -> oneshot::Receiver<usize> {
        let (sender, receiver) = oneshot::channel();
        let handle = PromptHandle::new(sender);
        let handle = (prompt_builder)(level, message, detail, answers, handle, self, cx);
        self.prompt = Some(handle);
        receiver
    }

    /// Returns whether a prompt rendered by GPUI is currently active in this window.
    ///
    /// This is only true for prompts rendered in the window (see
    /// [`App::set_prompt_builder`]), not for platform-native prompt dialogs.
    pub fn has_active_prompt(&self) -> bool {
        self.prompt.is_some()
    }

    /// Returns the current context stack.
    pub fn context_stack(&self) -> Vec<KeyContext> {
        let node_id = self.focus_node_id_in_rendered_frame(self.focus);
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        dispatch_tree
            .dispatch_path(node_id)
            .iter()
            .filter_map(move |&node_id| dispatch_tree.node(node_id).context().cloned())
            .collect()
    }

    /// Returns all available actions for the focused element.
    pub fn available_actions(&self, cx: &App) -> Vec<Box<dyn Action>> {
        let node_id = self.focus_node_id_in_rendered_frame(self.focus);
        let mut actions = self.rendered_frame.dispatch_tree.available_actions(node_id);
        for action_type in cx.global_action_listeners.keys() {
            if let Err(ix) = actions.binary_search_by_key(action_type, |a| a.as_any().type_id()) {
                let action = cx.actions.build_action_type(action_type).ok();
                if let Some(action) = action {
                    actions.insert(ix, action);
                }
            }
        }
        actions
    }

    /// Returns key bindings that invoke an action on the currently focused element. Bindings are
    /// returned in the order they were added. For display, the last binding should take precedence.
    pub fn bindings_for_action(&self, action: &dyn Action) -> Vec<KeyBinding> {
        self.rendered_frame
            .dispatch_tree
            .bindings_for_action(action, &self.rendered_frame.dispatch_tree.context_stack)
    }

    /// Returns the highest precedence key binding that invokes an action on the currently focused
    /// element. This is more efficient than getting the last result of `bindings_for_action`.
    pub fn highest_precedence_binding_for_action(&self, action: &dyn Action) -> Option<KeyBinding> {
        self.rendered_frame
            .dispatch_tree
            .highest_precedence_binding_for_action(
                action,
                &self.rendered_frame.dispatch_tree.context_stack,
            )
    }

    /// Returns the key bindings for an action in a context.
    pub fn bindings_for_action_in_context(
        &self,
        action: &dyn Action,
        context: KeyContext,
    ) -> Vec<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        dispatch_tree.bindings_for_action(action, &[context])
    }

    /// Returns the highest precedence key binding for an action in a context. This is more
    /// efficient than getting the last result of `bindings_for_action_in_context`.
    pub fn highest_precedence_binding_for_action_in_context(
        &self,
        action: &dyn Action,
        context: KeyContext,
    ) -> Option<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        dispatch_tree.highest_precedence_binding_for_action(action, &[context])
    }

    /// Returns any bindings that would invoke an action on the given focus handle if it were
    /// focused. Bindings are returned in the order they were added. For display, the last binding
    /// should take precedence.
    pub fn bindings_for_action_in(
        &self,
        action: &dyn Action,
        focus_handle: &FocusHandle,
    ) -> Vec<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        let Some(context_stack) = self.context_stack_for_focus_handle(focus_handle) else {
            return vec![];
        };
        dispatch_tree.bindings_for_action(action, &context_stack)
    }

    /// Returns the highest precedence key binding that would invoke an action on the given focus
    /// handle if it were focused. This is more efficient than getting the last result of
    /// `bindings_for_action_in`.
    pub fn highest_precedence_binding_for_action_in(
        &self,
        action: &dyn Action,
        focus_handle: &FocusHandle,
    ) -> Option<KeyBinding> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        let context_stack = self.context_stack_for_focus_handle(focus_handle)?;
        dispatch_tree.highest_precedence_binding_for_action(action, &context_stack)
    }

    /// Find the bindings that can follow the current input sequence for the current context stack.
    pub fn possible_bindings_for_input(&self, input: &[Keystroke]) -> Vec<KeyBinding> {
        self.rendered_frame
            .dispatch_tree
            .possible_next_bindings_for_input(input, &self.context_stack())
    }

    fn context_stack_for_focus_handle(
        &self,
        focus_handle: &FocusHandle,
    ) -> Option<Vec<KeyContext>> {
        let dispatch_tree = &self.rendered_frame.dispatch_tree;
        let node_id = dispatch_tree.focusable_node_id(focus_handle.id)?;
        let context_stack: Vec<_> = dispatch_tree
            .dispatch_path(node_id)
            .into_iter()
            .filter_map(|node_id| dispatch_tree.node(node_id).context().cloned())
            .collect();
        Some(context_stack)
    }

    /// Returns a generic event listener that invokes the given listener with the view and context associated with the given view handle.
    pub fn listener_for<T: 'static, E>(
        &self,
        view: &Entity<T>,
        f: impl Fn(&mut T, &E, &mut Window, &mut Context<T>) + 'static,
    ) -> impl Fn(&E, &mut Window, &mut App) + 'static {
        let view = view.downgrade();
        move |e: &E, window: &mut Window, cx: &mut App| {
            view.update(cx, |view, cx| f(view, e, window, cx)).ok();
        }
    }

    /// Returns a generic handler that invokes the given handler with the view and context associated with the given view handle.
    pub fn handler_for<E: 'static, Callback: Fn(&mut E, &mut Window, &mut Context<E>) + 'static>(
        &self,
        entity: &Entity<E>,
        f: Callback,
    ) -> impl Fn(&mut Window, &mut App) + 'static {
        let entity = entity.downgrade();
        move |window: &mut Window, cx: &mut App| {
            entity.update(cx, |entity, cx| f(entity, window, cx)).ok();
        }
    }

    /// Register a callback that can interrupt the closing of the current window based the returned boolean.
    /// If the callback returns false, the window won't be closed.
    pub fn on_window_should_close(
        &self,
        cx: &App,
        f: impl Fn(&mut Window, &mut App) -> bool + 'static,
    ) {
        let mut cx = self.to_async(cx);
        self.platform_window.on_should_close(Box::new(move || {
            cx.update(|window, cx| f(window, cx)).unwrap_or(true)
        }))
    }

    /// Register an action listener on this node for the next frame. The type of action
    /// is determined by the first parameter of the given listener. When the next frame is rendered
    /// the listener will be cleared.
    ///
    /// This is a fairly low-level method, so prefer using action handlers on elements unless you have
    /// a specific need to register a listener yourself.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_action(
        &mut self,
        action_type: TypeId,
        listener: impl Fn(&dyn Any, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        self.next_frame
            .dispatch_tree
            .on_action(action_type, Rc::new(listener));
    }

    /// Register a capturing action listener on this node for the next frame if the condition is true.
    /// The type of action is determined by the first parameter of the given listener. When the next
    /// frame is rendered the listener will be cleared.
    ///
    /// This is a fairly low-level method, so prefer using action handlers on elements unless you have
    /// a specific need to register a listener yourself.
    ///
    /// This method should only be called as part of the paint phase of element drawing.
    pub fn on_action_when(
        &mut self,
        condition: bool,
        action_type: TypeId,
        listener: impl Fn(&dyn Any, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        self.invalidator.debug_assert_paint();

        if condition {
            self.next_frame
                .dispatch_tree
                .on_action(action_type, Rc::new(listener));
        }
    }

    /// Read information about the GPU backing this window.
    /// Currently returns None on Mac and Windows.
    pub fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.platform_window.gpu_specs()
    }

    /// Returns the GPU context (device + queue) if available.
    /// The returned `Box` contains `(Arc<wgpu::Device>, Arc<wgpu::Queue>)`.
    ///
    /// Ported from gpui-ce
    /// ([#39](https://github.com/gpui-ce/gpui-ce/commit/6d043b22e477)).
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn gpu_context(&self) -> Option<Box<dyn std::any::Any>> {
        self.platform_window.gpu_context()
    }

    /// Whether the GPU device backing this window has been lost (recovery
    /// happens on a subsequent platform draw). `None` when the backend
    /// cannot know. Embedders that captured the device from
    /// [`Self::gpu_context`] should stop submitting while this is
    /// `Some(true)` and re-acquire the device once it reads `Some(false)`.
    ///
    /// Ported from gpui-ce
    /// ([#78](https://github.com/gpui-ce/gpui-ce/pull/78)).
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn gpu_device_lost(&self) -> Option<bool> {
        self.platform_window.gpu_device_lost()
    }

    /// Perform titlebar double-click action.
    /// This is macOS specific.
    pub fn titlebar_double_click(&self) {
        self.platform_window
            .titlebar_double_click(self.is_resizable, self.is_minimizable);
    }

    /// Gets the window's title at the platform level.
    /// This is macOS specific.
    pub fn window_title(&self) -> String {
        self.platform_window.get_title()
    }

    /// Returns a list of all tabbed windows and their titles.
    /// This is macOS specific.
    pub fn tabbed_windows(&self) -> Option<Vec<SystemWindowTab>> {
        self.platform_window.tabbed_windows()
    }

    /// Returns the tab bar visibility.
    /// This is macOS specific. `false` for a window that opted out with
    /// [`WindowOptions::skips_tab_bar_state`].
    pub fn tab_bar_visible(&self) -> bool {
        if self.skips_tab_bar_state {
            return false;
        }
        self.platform_window.tab_bar_visible()
    }

    /// Merges all open windows into a single tabbed window.
    /// This is macOS specific.
    pub fn merge_all_windows(&self) {
        self.platform_window.merge_all_windows()
    }

    /// Moves the tab to a new containing window.
    /// This is macOS specific.
    pub fn move_tab_to_new_window(&self) {
        self.platform_window.move_tab_to_new_window()
    }

    /// Shows or hides the window tab overview.
    /// This is macOS specific.
    pub fn toggle_window_tab_overview(&self) {
        self.platform_window.toggle_window_tab_overview()
    }

    /// Sets the tabbing identifier for the window.
    /// This is macOS specific.
    pub fn set_tabbing_identifier(&self, tabbing_identifier: Option<String>) {
        self.platform_window
            .set_tabbing_identifier(tabbing_identifier)
    }

    /// Request the OS to play an alert sound. On some platforms this is associated
    /// with the window, for others it's just a simple global function call.
    pub fn play_system_bell(&self) {
        self.platform_window.play_system_bell()
    }

    /// Returns whether accessibility features are active for this frame,
    /// i.e. whether assistive technology (such as a screen reader) is
    /// connected and an accessibility tree is being built.
    ///
    /// Use this to skip computing data during rendering that is only
    /// observable through the accessibility tree. When accessibility is
    /// activated, a redraw is forced, so gated work is recomputed before the
    /// next tree update is sent to the platform.
    ///
    /// See the [accessibility guide](crate::_accessibility) for an overview.
    pub fn is_a11y_active(&self) -> bool {
        self.a11y.is_active()
    }

    /// Debug representation of the last frame's accessibility information.
    pub fn debug_a11y_tree_json(&self) -> Option<String> {
        self.a11y.debug_tree_json()
    }

    /// Pretend a screen reader is connected so the next frame builds an
    /// accessibility tree. Visual tests have no VoiceOver / UIA client, so
    /// without this `debug_a11y_tree_json` stays empty.
    pub fn set_a11y_active_for_tests(&mut self, active: bool) {
        self.a11y.set_active_for_tests(active);
        self.refresh();
    }

    /// Report the window as active without asking the platform to activate it.
    /// An offscreen test window is never key, so focus and blur listeners
    /// never fire; activating it for real would take the user's keyboard.
    pub fn set_active_for_tests(&mut self, active: bool, cx: &mut App) {
        self.active_status_changed(active, cx);
    }

    fn active_status_changed(&mut self, active: bool, cx: &mut App) {
        self.active.set(active);
        self.modifiers = self.platform_window.modifiers();
        self.capslock = self.platform_window.capslock();
        if !self.focus_emulation {
            self.activation_observers
                .clone()
                .retain(&(), |callback| callback(self, cx));
        }

        self.sync_pointer_lock(cx);
        self.bounds_changed(cx);
        self.refresh();

        SystemWindowTabController::update_last_active(cx, self.handle.id);
    }

    /// Register a listener for an accessibility action on a specific node.
    /// The listener will be called when a screen reader requests the given
    /// action on the node identified by `node_id`.
    ///
    /// See the [accessibility guide](crate::_accessibility) for an overview.
    pub fn on_a11y_action(
        &mut self,
        node_id: accesskit::NodeId,
        action: accesskit::Action,
        listener: impl FnMut(Option<&accesskit::ActionData>, &mut Window, &mut App) + 'static,
    ) {
        self.a11y.add_action_listener(
            node_id,
            action,
            Rc::new(RefCell::new(listener)),
        );
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn handle_a11y_action(&mut self, request: accesskit::ActionRequest, cx: &mut App) {
        // The listeners are cloned out of the map so the closures can borrow Window mutably.
        let matching: SmallVec<[a11y::A11yActionListener; 1]> = self
            .a11y
            .action_listeners
            .get(&request.target_node)
            .into_iter()
            .flatten()
            .filter(|(action, _)| *action == request.action)
            .map(|(_, listener)| listener.clone())
            .collect();
        if !matching.is_empty() {
            let extra_data = request.data.as_ref();
            for listener in matching {
                // A listener that is running has the request that reached it handled.
                if let Ok(mut listener) = listener.try_borrow_mut() {
                    listener(extra_data, self, cx);
                }
            }
            return;
        }

        // Fall back to built-in action handling.
        match request.action {
            accesskit::Action::Click => {
                if let Some(bounds) = self.a11y.node_bounds.get(&request.target_node).copied() {
                    let center = bounds.center();
                    let mouse_down = PlatformInput::MouseDown(crate::MouseDownEvent {
                        button: MouseButton::Left,
                        position: center,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    });
                    let mouse_up = PlatformInput::MouseUp(MouseUpEvent {
                        button: MouseButton::Left,
                        position: center,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                    });
                    self.dispatch_event(mouse_down, cx);
                    self.dispatch_event(mouse_up, cx);
                }
            }
            accesskit::Action::Focus => {
                if let Some(focus_id) = self.a11y.focus_ids.get(&request.target_node).copied()
                    && let Some(handle) = FocusHandle::for_id(focus_id, &cx.focus_handles)
                {
                    self.focus(&handle, cx);
                }
            }
            accesskit::Action::Blur => {
                self.blur();
            }
            _ => {
                log::debug!(
                    "Unhandled a11y action: {:?} on {:?}",
                    request.action,
                    request.target_node
                );
            }
        }
    }

    /// Toggles the inspector mode on this window.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub fn toggle_inspector(&mut self, cx: &mut App) {
        self.inspector = match self.inspector {
            None => Some(cx.new(|_| Inspector::new())),
            Some(_) => None,
        };
        self.refresh();
    }

    /// Returns true if the window is in inspector mode.
    pub fn is_inspector_picking(&self, _cx: &App) -> bool {
        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            if let Some(inspector) = &self.inspector {
                return inspector.read(_cx).is_picking();
            }
        }
        false
    }

    /// Executes the provided function with mutable access to an inspector state.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub fn with_inspector_state<T: 'static, R>(
        &mut self,
        _inspector_id: Option<&crate::InspectorElementId>,
        cx: &mut App,
        f: impl FnOnce(&mut Option<T>, &mut Self) -> R,
    ) -> R {
        if let Some(inspector_id) = _inspector_id
            && let Some(inspector) = &self.inspector
        {
            let inspector = inspector.clone();
            let active_element_id = inspector.read(cx).active_element_id();
            if Some(inspector_id) == active_element_id {
                return inspector.update(cx, |inspector, _cx| {
                    inspector.with_active_element_state(self, f)
                });
            }
        }
        f(&mut None, self)
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) fn build_inspector_element_id(
        &mut self,
        path: crate::InspectorElementPath,
    ) -> crate::InspectorElementId {
        self.invalidator.debug_assert_paint_or_prepaint();
        let path = Rc::new(path);
        let next_instance_id = self
            .next_frame
            .next_inspector_instance_ids
            .entry(path.clone())
            .or_insert(0);
        let instance_id = *next_instance_id;
        *next_instance_id += 1;
        crate::InspectorElementId { path, instance_id }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn prepaint_inspector(&mut self, inspector_width: Pixels, cx: &mut App) -> Option<AnyElement> {
        if let Some(inspector) = self.inspector.take() {
            let mut inspector_element = AnyView::from(inspector.clone()).into_any_element();
            inspector_element.prepaint_as_root(
                point(self.viewport_size.width - inspector_width, px(0.0)),
                size(inspector_width, self.viewport_size.height).into(),
                self,
                cx,
            );
            self.inspector = Some(inspector);
            Some(inspector_element)
        } else {
            None
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn paint_inspector(&mut self, mut inspector_element: Option<AnyElement>, cx: &mut App) {
        if let Some(mut inspector_element) = inspector_element {
            inspector_element.paint(self, cx);
        };
    }

    /// Registers a hitbox that can be used for inspector picking mode, allowing users to select and
    /// inspect UI elements by clicking on them.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub fn insert_inspector_hitbox(
        &mut self,
        hitbox_id: HitboxId,
        inspector_id: Option<&crate::InspectorElementId>,
        cx: &App,
    ) {
        self.invalidator.debug_assert_paint_or_prepaint();
        if !self.is_inspector_picking(cx) {
            return;
        }
        if let Some(inspector_id) = inspector_id {
            self.next_frame
                .inspector_hitboxes
                .insert(hitbox_id, inspector_id.clone());
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn paint_inspector_hitbox(&mut self, cx: &App) {
        if let Some(inspector) = self.inspector.as_ref() {
            let inspector = inspector.read(cx);
            if let Some((hitbox_id, _)) = self.hovered_inspector_hitbox(inspector, &self.next_frame)
                && let Some(hitbox) = self
                    .next_frame
                    .hitboxes
                    .iter()
                    .find(|hitbox| hitbox.id == hitbox_id)
            {
                self.paint_quad(crate::fill(hitbox.window_bounds(), crate::rgba(0x61afef4d)));
            }
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn handle_inspector_mouse_event(&mut self, event: &dyn Any, cx: &mut App) {
        let Some(inspector) = self.inspector.clone() else {
            return;
        };
        if event.downcast_ref::<MouseMoveEvent>().is_some() {
            inspector.update(cx, |inspector, _cx| {
                if let Some((_, inspector_id)) =
                    self.hovered_inspector_hitbox(inspector, &self.rendered_frame)
                {
                    inspector.hover(inspector_id, self);
                }
            });
        } else if event.downcast_ref::<crate::MouseDownEvent>().is_some() {
            inspector.update(cx, |inspector, _cx| {
                if let Some((_, inspector_id)) =
                    self.hovered_inspector_hitbox(inspector, &self.rendered_frame)
                {
                    inspector.select(inspector_id, self);
                }
            });
        } else if let Some(event) = event.downcast_ref::<crate::ScrollWheelEvent>() {
            // This should be kept in sync with SCROLL_LINES in x11 platform.
            const SCROLL_LINES: f32 = 3.0;
            const SCROLL_PIXELS_PER_LAYER: f32 = 36.0;
            let delta_y = event
                .delta
                .pixel_delta(px(SCROLL_PIXELS_PER_LAYER / SCROLL_LINES))
                .y;
            if let Some(inspector) = self.inspector.clone() {
                inspector.update(cx, |inspector, _cx| {
                    if let Some(depth) = inspector.pick_depth.as_mut() {
                        *depth += f32::from(delta_y) / SCROLL_PIXELS_PER_LAYER;
                        let max_depth = self.mouse_hit_test.ids.len() as f32 - 0.5;
                        if *depth < 0.0 {
                            *depth = 0.0;
                        } else if *depth > max_depth {
                            *depth = max_depth;
                        }
                        if let Some((_, inspector_id)) =
                            self.hovered_inspector_hitbox(inspector, &self.rendered_frame)
                        {
                            inspector.set_active_element_id(inspector_id, self);
                        }
                    }
                });
            }
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    fn hovered_inspector_hitbox(
        &self,
        inspector: &Inspector,
        frame: &Frame,
    ) -> Option<(HitboxId, crate::InspectorElementId)> {
        if let Some(pick_depth) = inspector.pick_depth {
            let depth = (pick_depth as i64).try_into().unwrap_or(0);
            let max_skipped = self.mouse_hit_test.ids.len().saturating_sub(1);
            let skip_count = (depth as usize).min(max_skipped);
            for hitbox_id in self.mouse_hit_test.ids.iter().skip(skip_count) {
                if let Some(inspector_id) = frame.inspector_hitboxes.get(hitbox_id) {
                    return Some((*hitbox_id, inspector_id.clone()));
                }
            }
        }
        None
    }

    /// For testing: set the current modifier keys state.
    /// This does not generate any events.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_modifiers(&mut self, modifiers: Modifiers) {
        self.modifiers = modifiers;
    }

    /// For testing: simulate a mouse move event to the given position.
    /// This dispatches the event through the normal event handling path,
    /// which will trigger hover states and tooltips.
    #[cfg(any(test, feature = "test-support"))]
    pub fn simulate_mouse_move(&mut self, position: Point<Pixels>, cx: &mut App) {
        let event = PlatformInput::MouseMove(MouseMoveEvent {
            position,
            modifiers: self.modifiers,
            pressed_button: None,
        });
        let _ = self.dispatch_event(event, cx);
    }
}

// #[derive(Clone, Copy, Eq, PartialEq, Hash)]
slotmap::new_key_type! {
    /// A unique identifier for a window.
    pub struct WindowId;
}

impl WindowId {
    /// Converts this window ID to a `u64`.
    pub fn as_u64(&self) -> u64 {
        self.0.as_ffi()
    }
}

impl From<u64> for WindowId {
    fn from(value: u64) -> Self {
        WindowId(slotmap::KeyData::from_ffi(value))
    }
}

/// A handle to a window with a specific root view type.
/// Note that this does not keep the window alive on its own.
#[derive(Deref, DerefMut)]
pub struct WindowHandle<V> {
    #[deref]
    #[deref_mut]
    pub(crate) any_handle: AnyWindowHandle,
    state_type: PhantomData<fn(V) -> V>,
}

impl<V> Debug for WindowHandle<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowHandle")
            .field("any_handle", &self.any_handle.id.as_u64())
            .finish()
    }
}

impl<V: 'static + Render> WindowHandle<V> {
    /// Creates a new handle from a window ID.
    /// This does not check if the root type of the window is `V`.
    pub fn new(id: WindowId) -> Self {
        WindowHandle {
            any_handle: AnyWindowHandle {
                id,
                state_type: TypeId::of::<V>(),
                root_entity_type_name: std::any::type_name::<V>(),
            },
            state_type: PhantomData,
        }
    }

    /// Get the root view out of this window.
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn root<C>(&self, cx: &mut C) -> Result<Entity<V>>
    where
        C: AppContext,
    {
        cx.update_window(self.any_handle, |root_view, _, _| {
            root_view
                .downcast::<V>()
                .map_err(|_| anyhow!("the type of the window's root view has changed"))
        })?
    }

    /// Updates the root view of this window.
    ///
    /// This will fail if the window has been closed or if the root view's type does not match
    pub fn update<C, R>(
        &self,
        cx: &mut C,
        update: impl FnOnce(&mut V, &mut Window, &mut Context<V>) -> R,
    ) -> Result<R>
    where
        C: AppContext,
    {
        cx.update_window(self.any_handle, |root_view, window, cx| {
            let view = root_view
                .downcast::<V>()
                .map_err(|_| anyhow!("the type of the window's root view has changed"))?;

            Ok(view.update(cx, |view, cx| update(view, window, cx)))
        })?
    }

    /// Read the root view out of this window.
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    pub fn read<'a>(&self, cx: &'a App) -> Result<&'a V> {
        let x = cx
            .windows
            .get(self.id)
            .and_then(|window| {
                window
                    .as_deref()
                    .and_then(|window| window.root.clone())
                    .map(|root_view| root_view.downcast::<V>())
            })
            .context("window not found")?
            .map_err(|_| anyhow!("the type of the window's root view has changed"))?;

        Ok(x.read(cx))
    }

    /// Read the root view out of this window, with a callback
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    pub fn read_with<C, R>(&self, cx: &C, read_with: impl FnOnce(&V, &App) -> R) -> Result<R>
    where
        C: AppContext,
    {
        cx.read_window(self, |root_view, cx| read_with(root_view.read(cx), cx))
    }

    /// Read the root view pointer off of this window.
    ///
    /// This will fail if the window is closed or if the root view's type does not match `V`.
    pub fn entity<C>(&self, cx: &C) -> Result<Entity<V>>
    where
        C: AppContext,
    {
        cx.read_window(self, |root_view, _cx| root_view)
    }

    /// Check if this window is 'active'.
    ///
    /// Will return `None` if the window is closed or currently
    /// borrowed.
    pub fn is_active(&self, cx: &mut App) -> Option<bool> {
        cx.update_window(self.any_handle, |_, window, _| window.is_window_active())
            .ok()
    }
}

impl<V> Copy for WindowHandle<V> {}

impl<V> Clone for WindowHandle<V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> PartialEq for WindowHandle<V> {
    fn eq(&self, other: &Self) -> bool {
        self.any_handle == other.any_handle
    }
}

impl<V> Eq for WindowHandle<V> {}

impl<V> Hash for WindowHandle<V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.any_handle.hash(state);
    }
}

impl<V: 'static> From<WindowHandle<V>> for AnyWindowHandle {
    fn from(val: WindowHandle<V>) -> Self {
        val.any_handle
    }
}

/// A handle to a window with any root view type, which can be downcast to a window with a specific root view type.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct AnyWindowHandle {
    pub(crate) id: WindowId,
    state_type: TypeId,
    root_entity_type_name: &'static str,
}

impl AnyWindowHandle {
    /// Get the ID of this window.
    pub fn window_id(&self) -> WindowId {
        self.id
    }

    /// Returns the name of the window's declared root entity type.
    pub fn root_entity_type_name(&self) -> &'static str {
        self.root_entity_type_name
    }

    /// Attempt to convert this handle to a window handle with a specific root view type.
    /// If the types do not match, this will return `None`.
    pub fn downcast<T: 'static>(&self) -> Option<WindowHandle<T>> {
        if TypeId::of::<T>() == self.state_type {
            Some(WindowHandle {
                any_handle: *self,
                state_type: PhantomData,
            })
        } else {
            None
        }
    }

    /// Updates the state of the root view of this window.
    ///
    /// This will fail if the window has been closed.
    pub fn update<C, R>(
        self,
        cx: &mut C,
        update: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R>
    where
        C: AppContext,
    {
        cx.update_window(self, update)
    }

    /// Read the state of the root view of this window.
    ///
    /// This will fail if the window has been closed.
    pub fn read<T, C, R>(self, cx: &C, read: impl FnOnce(Entity<T>, &App) -> R) -> Result<R>
    where
        C: AppContext,
        T: 'static,
    {
        let view = self
            .downcast::<T>()
            .context("the type of the window's root view has changed")?;

        cx.read_window(&view, read)
    }
}

impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<raw_window_handle::WindowHandle<'_>, HandleError> {
        self.platform_window.window_handle()
    }
}

impl HasDisplayHandle for Window {
    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, HandleError> {
        self.platform_window.display_handle()
    }
}

/// An identifier for an [`Element`].
///
/// Can be constructed with a string, a number, or both, as well
/// as other internal representations.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ElementId {
    /// The ID of a View element
    View(EntityId),
    /// An integer ID.
    Integer(u64),
    /// A string based ID.
    Name(SharedString),
    /// A UUID.
    Uuid(Uuid),
    /// An ID that's equated with a focus handle.
    FocusHandle(FocusId),
    /// A combination of a name and an integer.
    NamedInteger(SharedString, u64),
    /// A path.
    Path(Arc<std::path::Path>),
    /// A code location.
    CodeLocation(core::panic::Location<'static>),
    /// A labeled child of an element.
    NamedChild(Arc<ElementId>, SharedString),
    /// A byte array ID (used for text-anchors)
    OpaqueId([u8; 20]),
}

impl ElementId {
    /// Constructs an `ElementId::NamedInteger` from a name and `usize`.
    pub fn named_usize(name: impl Into<SharedString>, integer: usize) -> ElementId {
        Self::NamedInteger(name.into(), integer as u64)
    }
}

impl Display for ElementId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ElementId::View(entity_id) => write!(f, "view-{}", entity_id)?,
            ElementId::Integer(ix) => write!(f, "{}", ix)?,
            ElementId::Name(name) => write!(f, "{}", name)?,
            ElementId::FocusHandle(_) => write!(f, "FocusHandle")?,
            ElementId::NamedInteger(s, i) => write!(f, "{}-{}", s, i)?,
            ElementId::Uuid(uuid) => write!(f, "{}", uuid)?,
            ElementId::Path(path) => write!(f, "{}", path.display())?,
            ElementId::CodeLocation(location) => write!(f, "{}", location)?,
            ElementId::NamedChild(id, name) => write!(f, "{}-{}", id, name)?,
            ElementId::OpaqueId(opaque_id) => write!(f, "{:x?}", opaque_id)?,
        }

        Ok(())
    }
}

impl TryInto<SharedString> for ElementId {
    type Error = anyhow::Error;

    fn try_into(self) -> anyhow::Result<SharedString> {
        if let ElementId::Name(name) = self {
            Ok(name)
        } else {
            anyhow::bail!("element id is not string")
        }
    }
}

impl From<usize> for ElementId {
    fn from(id: usize) -> Self {
        ElementId::Integer(id as u64)
    }
}

impl From<i32> for ElementId {
    fn from(id: i32) -> Self {
        Self::Integer(id as u64)
    }
}

impl From<SharedString> for ElementId {
    fn from(name: SharedString) -> Self {
        ElementId::Name(name)
    }
}

impl From<String> for ElementId {
    fn from(name: String) -> Self {
        ElementId::Name(name.into())
    }
}

impl From<Arc<str>> for ElementId {
    fn from(name: Arc<str>) -> Self {
        ElementId::Name(name.into())
    }
}

impl From<Arc<std::path::Path>> for ElementId {
    fn from(path: Arc<std::path::Path>) -> Self {
        ElementId::Path(path)
    }
}

impl From<&'static str> for ElementId {
    fn from(name: &'static str) -> Self {
        ElementId::Name(SharedString::new_static(name))
    }
}

impl<'a> From<&'a FocusHandle> for ElementId {
    fn from(handle: &'a FocusHandle) -> Self {
        ElementId::FocusHandle(handle.id)
    }
}

impl From<(&'static str, EntityId)> for ElementId {
    fn from((name, id): (&'static str, EntityId)) -> Self {
        ElementId::NamedInteger(SharedString::new_static(name), id.as_u64())
    }
}

impl From<(&'static str, usize)> for ElementId {
    fn from((name, id): (&'static str, usize)) -> Self {
        ElementId::NamedInteger(SharedString::new_static(name), id as u64)
    }
}

impl From<(SharedString, usize)> for ElementId {
    fn from((name, id): (SharedString, usize)) -> Self {
        ElementId::NamedInteger(name, id as u64)
    }
}

impl From<(&'static str, u64)> for ElementId {
    fn from((name, id): (&'static str, u64)) -> Self {
        ElementId::NamedInteger(SharedString::new_static(name), id)
    }
}

impl From<Uuid> for ElementId {
    fn from(value: Uuid) -> Self {
        Self::Uuid(value)
    }
}

impl From<(&'static str, u32)> for ElementId {
    fn from((name, id): (&'static str, u32)) -> Self {
        ElementId::NamedInteger(SharedString::new_static(name), u64::from(id))
    }
}

impl<T: Into<SharedString>> From<(ElementId, T)> for ElementId {
    fn from((id, name): (ElementId, T)) -> Self {
        ElementId::NamedChild(Arc::new(id), name.into())
    }
}

impl From<&'static core::panic::Location<'static>> for ElementId {
    fn from(location: &'static core::panic::Location<'static>) -> Self {
        ElementId::CodeLocation(*location)
    }
}

impl From<[u8; 20]> for ElementId {
    fn from(opaque_id: [u8; 20]) -> Self {
        ElementId::OpaqueId(opaque_id)
    }
}

/// A rectangle to be rendered in the window at the given position and size.
/// Passed as an argument [`Window::paint_quad`].
#[derive(Clone)]
pub struct PaintQuad {
    /// The bounds of the quad within the window.
    pub bounds: Bounds<Pixels>,
    /// The radii of the quad's corners.
    pub corner_radii: CornerRadii<Pixels>,
    /// The background color of the quad.
    pub background: Background,
    /// The widths of the quad's borders.
    pub border_widths: Edges<Pixels>,
    /// The color of each side's border.
    pub border_colors: Edges<Hsla>,
    /// The style of each side's border.
    pub border_styles: Edges<BorderStyle>,
    /// Where a gradient background draws its image and how it repeats. The default has no tile
    /// and the background spans the quad.
    pub background_tile: BackgroundTile,
}

impl PaintQuad {
    /// Places and repeats the background, as for a CSS background layer.
    pub fn background_tile(self, background_tile: BackgroundTile) -> Self {
        PaintQuad {
            background_tile,
            ..self
        }
    }

    /// Sets the corner radii of the quad.
    pub fn corner_radii(self, corner_radii: impl Into<CornerRadii<Pixels>>) -> Self {
        PaintQuad {
            corner_radii: corner_radii.into(),
            ..self
        }
    }

    /// Sets the border widths of the quad.
    pub fn border_widths(self, border_widths: impl Into<Edges<Pixels>>) -> Self {
        PaintQuad {
            border_widths: border_widths.into(),
            ..self
        }
    }

    /// Sets the border color of all four sides of the quad.
    pub fn border_color(self, border_color: impl Into<Hsla>) -> Self {
        PaintQuad {
            border_colors: Edges::all(border_color.into()),
            ..self
        }
    }

    /// Sets the border color of each side of the quad separately.
    pub fn border_colors(self, border_colors: Edges<Hsla>) -> Self {
        PaintQuad {
            border_colors,
            ..self
        }
    }

    /// Sets the border style of all four sides of the quad.
    pub fn border_style(self, border_style: BorderStyle) -> Self {
        PaintQuad {
            border_styles: Edges::all(border_style),
            ..self
        }
    }

    /// Sets the border style of each side of the quad separately.
    pub fn border_styles(self, border_styles: Edges<BorderStyle>) -> Self {
        PaintQuad {
            border_styles,
            ..self
        }
    }

    /// Sets the background color of the quad.
    pub fn background(self, background: impl Into<Background>) -> Self {
        PaintQuad {
            background: background.into(),
            ..self
        }
    }
}

/// Creates a quad with the given parameters.
pub fn quad(
    bounds: Bounds<Pixels>,
    corner_radii: impl Into<CornerRadii<Pixels>>,
    background: impl Into<Background>,
    border_widths: impl Into<Edges<Pixels>>,
    border_color: impl Into<Hsla>,
    border_style: BorderStyle,
) -> PaintQuad {
    PaintQuad {
        bounds,
        corner_radii: corner_radii.into(),
        background: background.into(),
        border_widths: border_widths.into(),
        border_colors: Edges::all(border_color.into()),
        border_styles: Edges::all(border_style),
        background_tile: BackgroundTile::default(),
    }
}

/// Creates a filled quad with the given bounds and background color.
pub fn fill(bounds: impl Into<Bounds<Pixels>>, background: impl Into<Background>) -> PaintQuad {
    PaintQuad {
        bounds: bounds.into(),
        corner_radii: (0.).into(),
        background: background.into(),
        border_widths: (0.).into(),
        border_colors: Edges::all(transparent_black()),
        border_styles: Edges::default(),
        background_tile: BackgroundTile::default(),
    }
}

/// Creates a rectangle outline with the given bounds, border color, and a 1px border width
pub fn outline(
    bounds: impl Into<Bounds<Pixels>>,
    border_color: impl Into<Hsla>,
    border_style: BorderStyle,
) -> PaintQuad {
    PaintQuad {
        bounds: bounds.into(),
        corner_radii: (0.).into(),
        background: transparent_black().into(),
        border_widths: (1.).into(),
        border_colors: Edges::all(border_color.into()),
        border_styles: Edges::all(border_style),
        background_tile: BackgroundTile::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::point_in_rounded_rect;

    #[crate::test]
    fn a_window_that_skips_the_tab_bar_state_is_never_asked_and_sets_nothing(
        cx: &mut crate::TestAppContext,
    ) {
        let skipping = cx
            .update(|cx| {
                cx.open_window(
                    crate::WindowOptions {
                        skips_tab_bar_state: true,
                        ..Default::default()
                    },
                    |_, cx| cx.new(|_| crate::Empty),
                )
            })
            .unwrap();
        let reads = |cx: &mut crate::TestAppContext| {
            skipping
                .update(cx, |_, window, _| {
                    (
                        window.platform_window.as_test().unwrap().tab_bar_visible_reads(),
                        window.tab_bar_visible(),
                    )
                })
                .unwrap()
        };
        assert_eq!(reads(cx), (0, false), "not asked at creation, and not by tab_bar_visible");
        cx.update(|cx| {
            assert!(!cx.global::<crate::SystemWindowTabController>().is_visible());
        });

        // The value is still unset, so the next window that does not skip sets it.
        let reading = cx.add_empty_window();
        assert_eq!(
            reading.update(|window, _| window.platform_window.as_test().unwrap().tab_bar_visible_reads()),
            1
        );
    }

    #[crate::test]
    fn release_idle_drawables_is_off_until_a_window_asks_and_reaches_the_platform(
        cx: &mut crate::TestAppContext,
    ) {
        let cx = cx.add_empty_window();
        let platform_state = |cx: &mut crate::VisualTestContext| {
            cx.update(|window, _| window.platform_window.as_test().unwrap().release_idle_drawables())
        };
        assert!(!platform_state(cx), "off by default");
        cx.update(|window, _| window.set_release_idle_drawables(true));
        assert!(platform_state(cx));
        cx.update(|window, _| window.set_release_idle_drawables(false));
        assert!(!platform_state(cx));
    }

    #[test]
    fn sorting_by_a_distinct_key_in_place_agrees_with_the_standard_sort() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for length in [0usize, 1, 2, 3, 7, 64, 250] {
            let mut items: Vec<(i32, u32, [u8; 40])> = (0..length as u32)
                .map(|ordinal| ((next() % 4) as i32 - 1, ordinal, [ordinal as u8; 40]))
                .collect();
            for at in (1..items.len()).rev() {
                items.swap(at, (next() % (at as u64 + 1)) as usize);
            }
            let mut expected = items.iter().map(|item| (item.0, item.1)).collect::<Vec<_>>();
            expected.sort();
            super::sort_by_distinct_key(&mut items, |item| (item.0, item.1));
            let sorted = items.iter().map(|item| (item.0, item.1)).collect::<Vec<_>>();
            assert_eq!(sorted, expected);
            assert!(items.iter().all(|item| item.2 == [item.1 as u8; 40]));
        }
    }

    use crate::{ContentMask, CornerRadii, FontId, GlyphId, ScaledPixels, UnderlineStyle};
    use std::{
        cell::{Cell, RefCell},
        path::PathBuf,
        rc::Rc,
    };

    use super::{Frame, Hitbox, HitboxId};
    use crate::util::FluentBuilder as _;
    use crate::{
        ActionRegistry, AnyWindowHandle, App, AppContext as _, Bounds, Context, Corners, CursorStyle,
        DispatchTree, DragMoveEvent, DragOperation, Empty, ExternalDragPayload, ExternalPaths, FileDragPaths,
        FileDropEvent, FocusHandle, HitboxBehavior, InputEvent as _, InteractiveElement as _,
        IntoElement, Keymap, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, NativeKey, ParentElement, Pixels,
        Point, Render, RequestFrameOptions, ResolvedClipPath, StatefulInteractiveElement as _,
        Styled, TestAppContext, Window, WindowAppearance, WindowOptions, canvas, div, point, px,
        size,
    };

    struct EmptyView;

    impl Render for EmptyView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    struct OpensWindowOnPaint {
        opened: Rc<Cell<bool>>,
    }

    impl Render for OpensWindowOnPaint {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let opened = self.opened.clone();
            div()
                .size_full()
                .child(canvas(
                    |_, _, _| {},
                    move |_, _, _window, cx| {
                        if !opened.replace(true) {
                            cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| EmptyView))
                                .unwrap();
                        }
                    },
                ))
                // Siblings painted after the canvas: their elements were
                // allocated in the arena before the nested draw, so they detect
                // a mid-draw arena clear when painted afterwards.
                .child(div().child("after"))
        }
    }

    /// Opening a window synchronously draws it and requests an element arena
    /// clear. When that happens from within another window's draw (here: from
    /// an element's paint), the clear must be deferred until the outer draw
    /// finishes, or the outer draw's arena-allocated elements would be freed
    /// out from under it.
    #[test]
    fn test_window_opened_during_draw_defers_arena_clear() {
        let mut cx = TestAppContext::single();

        let opened = Rc::new(Cell::new(false));
        // add_window draws once, which runs the nested open_window mid-draw.
        let window = cx.add_window({
            let opened = opened.clone();
            move |_, _| OpensWindowOnPaint { opened }
        });

        assert!(opened.get());
        assert_eq!(cx.windows().len(), 2);

        // The deferred clear must actually run once the outer draw unwinds:
        // subsequent draws of both windows work against a fresh arena.
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
    }

    /// Platforms that stop requesting frames for idle windows (currently web)
    /// rely on the frame waker firing whenever frame demand arises; a demand
    /// source that skips the waker shows up there as a window that silently
    /// stops repainting until unrelated activity wakes it.
    #[gpui::test]
    fn test_frame_waker_fires_on_frame_demand(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| EmptyView);
        let test_window = cx.test_window(window.into());

        // Windows start dirty, and that can predate waker installation;
        // installing the waker must deliver the pending wake or the first
        // frame would never be requested.
        assert!(
            test_window.frame_wake_count() >= 1,
            "opening a window must wake the frame source for the initial frame"
        );

        // Serve outstanding demand (present the frame drawn by `add_window`).
        test_window.simulate_frame_request(RequestFrameOptions::default());

        // An idle window must not wake on clean frames or plain updates, or
        // the frame source could never stop.
        let baseline = test_window.frame_wake_count();
        test_window.simulate_frame_request(RequestFrameOptions::default());
        window.update(cx, |_, _, _| {}).unwrap();
        assert_eq!(
            test_window.frame_wake_count(),
            baseline,
            "clean frames and non-notifying updates must not wake the frame source"
        );

        // Notifying a view in an idle window is the core demand signal.
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        assert!(
            test_window.frame_wake_count() > baseline,
            "notifying a view in an idle window must wake the frame source"
        );

        // Serving that demand returns to idle without further wakes.
        test_window.simulate_frame_request(RequestFrameOptions::default());
        let baseline = test_window.frame_wake_count();
        test_window.simulate_frame_request(RequestFrameOptions::default());
        assert_eq!(
            test_window.frame_wake_count(),
            baseline,
            "serving demand must return the window to idle"
        );

        // Next-frame callbacks create demand without dirtying the window.
        window
            .update(cx, |_, window, _| window.on_next_frame(|_, _| {}))
            .unwrap();
        assert!(
            test_window.frame_wake_count() > baseline,
            "scheduling a next-frame callback in an idle window must wake the frame source"
        );
    }

    /// A frame request that arrives while next-frame callbacks are pending
    /// must never strand them: either the frame runs them, or (when the
    /// inactive-window frame-rate throttle defers the frame) the waker fires
    /// so another request is delivered.
    #[gpui::test]
    fn test_pointer_lock_notifies_observers_and_survives_lost_lock(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| EmptyView);
        let test_window = cx.test_window(window.into());
        let notifications = Rc::new(RefCell::new(Vec::new()));
        let _subscription = window
            .update(cx, |_, window, _| {
                let notifications = notifications.clone();
                window.observe_pointer_lock(move |window, _| {
                    notifications.borrow_mut().push(window.is_pointer_locked());
                })
            })
            .unwrap();

        window
            .update(cx, |_, window, cx| {
                assert!(!window.is_pointer_locked());
                assert!(window.request_pointer_lock(cx));
                assert!(window.is_pointer_locked());
                // A second request changes nothing, so observers stay quiet.
                assert!(window.request_pointer_lock(cx));
            })
            .unwrap();
        assert_eq!(*notifications.borrow(), [true]);

        window
            .update(cx, |_, window, cx| window.exit_pointer_lock(cx))
            .unwrap();
        assert_eq!(*notifications.borrow(), [true, false]);

        window
            .update(cx, |_, window, cx| {
                window.request_pointer_lock(cx);
                test_window.simulate_pointer_lock_lost();
                assert!(
                    window.is_pointer_locked(),
                    "lost locks are only noticed on sync"
                );
                window.set_active_for_tests(false, cx);
                assert!(!window.is_pointer_locked());
            })
            .unwrap();
        assert_eq!(*notifications.borrow(), [true, false, true, false]);
    }

    #[gpui::test]
    fn test_last_mouse_movement_reports_platform_delta(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| EmptyView);
        let test_window = cx.test_window(window.into());
        test_window.simulate_mouse_movement(point(px(3.), px(-2.)));
        window
            .update(cx, |_, window, _| {
                assert_eq!(window.last_mouse_movement(), point(px(3.), px(-2.)));
            })
            .unwrap();
    }

    #[gpui::test]
    fn test_pending_next_frame_callbacks_are_not_stranded(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| EmptyView);
        let test_window = cx.test_window(window.into());
        // Establish a recent last-frame time so the inactive-window throttle
        // can engage on the next request.
        test_window.simulate_frame_request(RequestFrameOptions::default());

        let callback_ran = Rc::new(Cell::new(false));
        window
            .update(cx, {
                let callback_ran = callback_ran.clone();
                move |_, window, _| {
                    window.on_next_frame(move |_, _| callback_ran.set(true));
                }
            })
            .unwrap();

        let baseline = test_window.frame_wake_count();
        test_window.simulate_frame_request(RequestFrameOptions::default());
        // The test window is inactive, so this request throttles to ~30fps
        // when it lands within the throttle interval of the previous frame
        // (the common case here, but timing-dependent): the callback is
        // deferred and the waker must re-arm the frame source. On a slow run
        // the request instead lands outside the interval and runs the
        // callback directly.
        assert!(
            test_window.frame_wake_count() > baseline || callback_ran.get(),
            "a frame request with pending next-frame callbacks must either run them or re-arm the frame source"
        );
    }

    #[gpui::test]
    fn test_small_mouse_move_keeps_keyboard_modality(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| EmptyView);
        let cx = &mut crate::VisualTestContext::from_window(window.into(), cx);
        let is_keyboard = |cx: &mut crate::VisualTestContext| {
            cx.update(|window, _| window.last_input_was_keyboard())
        };
        let origin = point(px(100.), px(100.));
        cx.simulate_mouse_move(origin, None, crate::Modifiers::default());
        cx.simulate_keystrokes("a");
        assert!(is_keyboard(cx));

        cx.simulate_mouse_move(point(px(105.), px(105.)), None, crate::Modifiers::default());
        assert!(
            is_keyboard(cx),
            "jitter within the slop keeps keyboard modality"
        );

        cx.simulate_mouse_move(
            point(px(101.), px(101.)),
            MouseButton::Left,
            crate::Modifiers::default(),
        );
        assert!(!is_keyboard(cx), "a drag ends keyboard modality at once");

        cx.simulate_keystrokes("a");
        cx.simulate_mouse_move(point(px(110.), px(101.)), None, crate::Modifiers::default());
        assert!(!is_keyboard(cx), "slop is measured from where typing began");
    }

    #[gpui::test]
    fn test_window_reports_no_raw_handle_instead_of_panicking(cx: &mut TestAppContext) {
        use raw_window_handle::{HandleError, HasDisplayHandle as _, HasWindowHandle as _};

        let window = cx.add_window(|_, _| EmptyView);
        window
            .update(cx, |_, window, _| {
                assert!(matches!(
                    window.window_handle(),
                    Err(HandleError::NotSupported)
                ));
                assert!(matches!(
                    window.display_handle(),
                    Err(HandleError::NotSupported)
                ));
            })
            .unwrap();
    }

    #[gpui::test]
    fn test_appearance_change_runs_after_app_update(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| EmptyView);
        let observed_appearance = Rc::new(Cell::new(None));
        let _subscription = window
            .update(cx, {
                let observed_appearance = observed_appearance.clone();
                move |_, window, _| {
                    window.observe_window_appearance(move |window, _| {
                        observed_appearance.set(Some(window.appearance()));
                    })
                }
            })
            .unwrap();
        let test_window = cx.test_window(window.into());

        cx.update(|_| {
            test_window.simulate_appearance_change(WindowAppearance::Dark);
            assert_eq!(observed_appearance.get(), None);
        });
        cx.run_until_parked();

        assert_eq!(observed_appearance.get(), Some(WindowAppearance::Dark));
    }

    #[gpui::test]
    fn queued_frame_callback_wakes_a_parked_render_loop(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Empty);
        let test_window = cx.test_window(window.into());

        assert!(test_window.simulate_scheduled_frame());
        assert!(test_window.simulate_scheduled_frame());
        assert!(!test_window.frame_scheduled());

        cx.update_window(window.into(), |_, window, _| {
            window.active.set(true);
            window.on_next_frame(|_, _| {});
        })
        .unwrap();
        assert!(
            test_window.frame_scheduled(),
            "queuing work on a parked window must wake the render loop"
        );

        assert!(test_window.simulate_scheduled_frame());
        assert!(
            test_window.frame_scheduled(),
            "presenting the frame must await one compositor callback"
        );
        assert!(test_window.simulate_scheduled_frame());
        assert!(!test_window.frame_scheduled());
    }

    #[gpui::test]
    fn pending_presentation_wakes_a_parked_render_loop(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Empty);
        let test_window = cx.test_window(window.into());

        assert!(test_window.simulate_scheduled_frame());
        assert!(test_window.simulate_scheduled_frame());
        assert!(!test_window.frame_scheduled());

        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();

        assert!(
            test_window.frame_scheduled(),
            "a rendered scene awaiting presentation must wake the render loop"
        );
    }

    /// The platform's frame source may be stopped while the window is idle, so every way of
    /// giving the next frame request work has to ask for one itself, and not rely on the
    /// `flush_effects` that ends the update (which is what the tests above see).
    #[gpui::test]
    fn test_a_draw_outside_a_frame_request_asks_for_a_frame(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Empty);
        let test_window = cx.test_window(window.into());
        while test_window.simulate_scheduled_frame() {}
        assert!(!test_window.frame_scheduled());

        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.needs_present.get());
            assert!(
                test_window.frame_scheduled(),
                "a draw leaves a picture that only a frame request presents"
            );
        })
        .unwrap();
    }

    #[gpui::test]
    fn test_on_next_frame_asks_for_a_frame(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Empty);
        let test_window = cx.test_window(window.into());
        while test_window.simulate_scheduled_frame() {}
        assert!(!test_window.frame_scheduled());
        let wakes = test_window.frame_wake_count();

        cx.update_window(window.into(), |_, window, _| {
            window.on_next_frame(|_, _| {});
            assert!(test_window.frame_scheduled());
            assert!(test_window.frame_wake_count() > wakes);
        })
        .unwrap();
    }

    #[gpui::test]
    fn callback_queued_during_a_frame_requests_a_follow_up(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Empty);
        let test_window = cx.test_window(window.into());

        let callback_ran = Rc::new(Cell::new(false));
        cx.update_window(window.into(), |_, window, _| {
            // Inactive windows are frame-rate throttled, which would defer the
            // ticks this test drives manually.
            window.active.set(true);
            let callback_ran = callback_ran.clone();
            window.on_next_frame(move |window, _| {
                window.on_next_frame(move |_, _| callback_ran.set(true));
            });
        })
        .unwrap();

        assert!(test_window.simulate_scheduled_frame());
        assert!(!callback_ran.get());
        assert!(
            test_window.frame_scheduled(),
            "a callback queued mid-frame must schedule a follow-up before the loop parks"
        );

        assert!(test_window.simulate_scheduled_frame());
        assert!(callback_ran.get());
    }

    struct RootView {
        explicit_size: bool,
        child_bounds: Rc<Cell<Bounds<Pixels>>>,
    }

    impl Render for RootView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let child_bounds = self.child_bounds.clone();
            let root = div().flex().flex_col().child(
                canvas(
                    move |bounds, _, _| child_bounds.set(bounds),
                    |_, _, _, _| {},
                )
                .size_full(),
            );
            if self.explicit_size {
                root.w(px(300.)).h(px(200.))
            } else {
                root
            }
        }
    }

    #[test]
    fn auto_sized_window_root_fills_the_window() {
        let mut cx = TestAppContext::single();
        let child_bounds = Rc::new(Cell::new(Bounds::default()));
        let window = cx.add_window({
            let child_bounds = child_bounds.clone();
            move |_, _| RootView {
                explicit_size: false,
                child_bounds,
            }
        });

        let viewport_size = cx
            .update_window(window.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                window.viewport_size()
            })
            .unwrap();

        assert_eq!(child_bounds.get().size, viewport_size);
    }

    #[test]
    fn explicitly_sized_window_root_keeps_its_size() {
        let mut cx = TestAppContext::single();
        let child_bounds = Rc::new(Cell::new(Bounds::default()));
        let window = cx.add_window({
            let child_bounds = child_bounds.clone();
            move |_, _| RootView {
                explicit_size: true,
                child_bounds,
            }
        });

        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();

        assert_eq!(child_bounds.get().size, size(px(300.), px(200.)));
    }

    struct FileDragView {
        path: PathBuf,
        observed_drag_moves: Rc<RefCell<Vec<Point<Pixels>>>>,
        observed_drops: Rc<RefCell<Vec<PathBuf>>>,
    }

    impl Render for FileDragView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("file-drag")
                .size_full()
                .on_drag(self.path.clone(), |_, _, _, cx| cx.new(|_| Empty))
                .external_drag_payload(|path: &PathBuf, _, _| {
                    Some(ExternalDragPayload::Files(FileDragPaths::new([(
                        path.clone(),
                        true,
                    )])))
                })
                .on_drag_move({
                    let observed_drag_moves = self.observed_drag_moves.clone();
                    move |event: &DragMoveEvent<PathBuf>, _, _| {
                        observed_drag_moves.borrow_mut().push(event.event.position);
                    }
                })
                .on_drop({
                    let observed_drops = self.observed_drops.clone();
                    move |path: &PathBuf, _, _| observed_drops.borrow_mut().push(path.clone())
                })
        }
    }

    #[gpui::test]
    fn file_drag_is_promoted_once_and_restored_in_source_window(cx: &mut TestAppContext) {
        struct Drag {
            window: AnyWindowHandle,
            observed_drag_moves: Rc<RefCell<Vec<Point<Pixels>>>>,
            observed_drops: Rc<RefCell<Vec<PathBuf>>>,
        }

        fn start_drag(cx: &mut TestAppContext, path: PathBuf, platform_result: bool) -> Drag {
            let observed_drag_moves = Rc::new(RefCell::new(Vec::new()));
            let observed_drops = Rc::new(RefCell::new(Vec::new()));
            let window: AnyWindowHandle = cx
                .add_window({
                    let observed_drag_moves = observed_drag_moves.clone();
                    let observed_drops = observed_drops.clone();
                    move |_, _| FileDragView {
                        path,
                        observed_drag_moves,
                        observed_drops,
                    }
                })
                .into();
            cx.test_window(window)
                .set_start_external_drag_result(platform_result);

            let update_result = cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_event(
                    MouseDownEvent {
                        position: point(px(10.), px(10.)),
                        button: MouseButton::Left,
                        modifiers: Default::default(),
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    MouseMoveEvent {
                        position: point(px(20.), px(20.)),
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Default::default(),
                    }
                    .to_platform_input(),
                    cx,
                );
                assert!(cx.active_drag.is_some());
            });
            assert!(
                update_result.is_ok(),
                "failed to start drag: {update_result:?}"
            );

            assert!(cx.test_window(window).external_drag_files().is_empty());
            Drag {
                window,
                observed_drag_moves,
                observed_drops,
            }
        }

        let successful_path = PathBuf::from("/tmp/successful-drag");
        let successful = start_drag(cx, successful_path.clone(), true);
        let outside_position = point(px(-1.), px(20.));
        let update_result = cx.update_window(successful.window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: outside_position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.active_drag.is_none());
        });
        assert!(
            update_result.is_ok(),
            "failed to promote drag: {update_result:?}"
        );
        assert_eq!(
            cx.test_window(successful.window).external_drag_files(),
            [(successful_path.clone(), true)]
        );
        // Views must still see the move that leaves the window, otherwise they never learn to tear
        // down the drag state they built up while the pointer was inside.
        assert_eq!(
            successful.observed_drag_moves.borrow().last(),
            Some(&outside_position)
        );

        let destination: AnyWindowHandle = cx.add_window(|_, _| EmptyView).into();
        let reentry_position = point(px(30.), px(30.));
        let external_paths = || ExternalPaths([successful_path.clone()].into_iter().collect());
        let update_result = cx.update_window(destination, |_, window, cx| {
            window.dispatch_event(
                FileDropEvent::Entered {
                    position: reentry_position,
                    paths: external_paths(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(
                cx.active_drag
                    .as_ref()
                    .is_some_and(|drag| drag.value.downcast_ref::<ExternalPaths>().is_some())
            );
            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(cx.active_drag.is_none());
        });
        assert!(
            update_result.is_ok(),
            "failed to handle drag in destination window: {update_result:?}"
        );

        let update_result = cx.update_window(successful.window, |_, window, cx| {
            window.dispatch_event(
                FileDropEvent::Entered {
                    position: reentry_position,
                    paths: external_paths(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(
                cx.active_drag
                    .as_ref()
                    .is_some_and(|drag| drag.value.downcast_ref::<PathBuf>().is_some())
            );
            assert_eq!(
                successful.observed_drag_moves.borrow().last(),
                Some(&reentry_position)
            );

            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(cx.active_drag.is_none());

            window.dispatch_event(
                FileDropEvent::Entered {
                    position: reentry_position,
                    paths: external_paths(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(
                cx.active_drag
                    .as_ref()
                    .is_some_and(|drag| drag.value.downcast_ref::<PathBuf>().is_some())
            );

            window.dispatch_event(
                FileDropEvent::Submit {
                    position: reentry_position,
                }
                .to_platform_input(),
                cx,
            );
            assert_eq!(
                successful.observed_drops.borrow().as_slice(),
                std::slice::from_ref(&successful_path)
            );
            assert!(cx.active_drag.is_none());

            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(cx.active_drag.is_none());
            window.dispatch_event(FileDropEvent::Ended.to_platform_input(), cx);
            assert!(cx.active_drag.is_none());

            window.dispatch_event(
                FileDropEvent::Entered {
                    position: reentry_position,
                    paths: external_paths(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(
                cx.active_drag
                    .as_ref()
                    .is_some_and(|drag| drag.value.downcast_ref::<ExternalPaths>().is_some())
            );
            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
        });
        assert!(
            update_result.is_ok(),
            "failed to restore drag in source window: {update_result:?}"
        );

        let cancelled_path = PathBuf::from("/tmp/cancelled-drag");
        let cancelled = start_drag(cx, cancelled_path.clone(), true);
        let update_result = cx.update_window(cancelled.window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: outside_position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.active_drag.is_none());

            window.dispatch_event(
                FileDropEvent::Entered {
                    position: reentry_position,
                    paths: ExternalPaths([cancelled_path].into_iter().collect()),
                }
                .to_platform_input(),
                cx,
            );
            assert!(
                cx.active_drag
                    .as_ref()
                    .is_some_and(|drag| drag.value.downcast_ref::<PathBuf>().is_some())
            );
            assert!(cx.stop_active_drag(window));
            assert!(cx.active_drag.is_none());
        });
        assert!(
            update_result.is_ok(),
            "failed to cancel restored drag: {update_result:?}"
        );
        assert!(!cx.update(|cx| cx.end_platform_drag(cancelled.window.window_id())));

        let removed_path = PathBuf::from("/tmp/removed-window-drag");
        let removed = start_drag(cx, removed_path, true);
        let removed_window_id = removed.window.window_id();
        let update_result = cx.update_window(removed.window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: outside_position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.active_drag.is_none());
            window.remove_window();
        });
        assert!(
            update_result.is_ok(),
            "failed to remove drag source window: {update_result:?}"
        );
        assert!(!cx.update(|cx| cx.end_platform_drag(removed_window_id)));

        let failed_path = PathBuf::from("/tmp/failed-drag");
        let failed = start_drag(cx, failed_path.clone(), false);
        let update_result = cx.update_window(failed.window, |_, window, cx| {
            for x_position in [-1., -2.] {
                window.dispatch_event(
                    MouseMoveEvent {
                        position: point(px(x_position), px(20.)),
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Default::default(),
                    }
                    .to_platform_input(),
                    cx,
                );
            }
            assert!(cx.active_drag.is_some());
        });
        assert!(
            update_result.is_ok(),
            "failed to retain drag after platform failure: {update_result:?}"
        );
        assert_eq!(
            cx.test_window(failed.window).external_drag_files(),
            [(failed_path, true)]
        );
    }

    struct FocusForwarder {
        a: FocusHandle,
        b: FocusHandle,
    }

    impl Render for FocusForwarder {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(div().w(px(50.)).h(px(50.)).track_focus(&self.a))
                .child(div().w(px(50.)).h(px(50.)).track_focus(&self.b))
        }
    }

    /// When a focus listener moves focus again (e.g. a dock forwarding focus to its
    /// active panel), the resulting focus events must be dispatched without waiting
    /// for an unrelated redraw of the window.
    struct DragOperationView {
        operation: Rc<Cell<Option<DragOperation>>>,
    }

    impl Render for DragOperationView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let operation = self.operation.clone();
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    let operation = operation.clone();
                    window.on_mouse_event(move |_: &MouseMoveEvent, _, window, _| {
                        if let Some(operation) = operation.get() {
                            window.set_drag_operation(operation);
                        }
                    });
                },
            )
            .size_full()
        }
    }

    #[gpui::test]
    fn a_file_drag_event_returns_the_operation_its_handler_picked(cx: &mut TestAppContext) {
        let operation = Rc::new(Cell::new(None));
        let window: AnyWindowHandle = cx
            .add_window({
                let operation = operation.clone();
                move |_, _| DragOperationView { operation }
            })
            .into();
        let position = point(px(10.), px(10.));
        let paths = || ExternalPaths(["/tmp/a".into()].into_iter().collect());

        let mut dispatch = |event: FileDropEvent| {
            cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.dispatch_event(event.to_platform_input(), cx)
            })
            .unwrap()
        };

        let entered = dispatch(FileDropEvent::Entered {
            position,
            paths: paths(),
        });
        assert_eq!(entered.drag_operation, None);

        operation.set(Some(DragOperation::Move));
        let pending = dispatch(FileDropEvent::Pending { position });
        assert_eq!(pending.drag_operation, Some(DragOperation::Move));

        operation.set(Some(DragOperation::None));
        let refused = dispatch(FileDropEvent::Pending { position });
        assert_eq!(refused.drag_operation, Some(DragOperation::None));

        operation.set(None);
        let unpicked = dispatch(FileDropEvent::Pending { position });
        assert_eq!(
            unpicked.drag_operation, None,
            "a pick does not outlive its event"
        );
    }

    #[gpui::test]
    fn test_focus_moved_by_focus_listener_is_dispatched(cx: &mut TestAppContext) {
        let b_focus_count = Rc::new(Cell::new(0));
        let window = cx.add_window({
            let b_focus_count = b_focus_count.clone();
            move |window, cx| {
                let a = cx.focus_handle();
                let b = cx.focus_handle();
                cx.on_focus(&a, window, |this: &mut FocusForwarder, window, cx| {
                    let b = this.b.clone();
                    window.focus(&b, cx);
                })
                .detach();
                cx.on_focus(&b, window, move |_, _, _| {
                    b_focus_count.set(b_focus_count.get() + 1);
                })
                .detach();
                FocusForwarder { a, b }
            }
        });

        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.executor().run_until_parked();

        window
            .update(cx, |this, window, cx| {
                let a = this.a.clone();
                window.focus(&a, cx);
            })
            .unwrap();
        cx.executor().run_until_parked();

        window
            .update(cx, |this, window, _| {
                assert!(this.b.is_focused(window));
            })
            .unwrap();
        assert_eq!(b_focus_count.get(), 1);
    }

    struct FocusLog {
        handle: FocusHandle,
    }

    impl Render for FocusLog {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(div().w(px(50.)).h(px(50.)).track_focus(&self.handle))
        }
    }

    fn count_activations(window: &mut Window, count: Rc<Cell<usize>>) -> crate::Subscription {
        let (subscription, activate) = window.activation_observers.insert(
            (),
            Box::new(move |_, _| {
                count.set(count.get() + 1);
                true
            }),
        );
        activate();
        subscription
    }

    fn add_focus_log_window(
        cx: &mut TestAppContext,
        focused: &Rc<Cell<usize>>,
        blurred: &Rc<Cell<usize>>,
    ) -> crate::WindowHandle<FocusLog> {
        cx.add_window({
            let focused = focused.clone();
            let blurred = blurred.clone();
            move |window, cx| {
                let handle = cx.focus_handle();
                let on_focus = focused.clone();
                cx.on_focus(&handle, window, move |_, _, _| {
                    on_focus.set(on_focus.get() + 1)
                })
                .detach();
                let on_blur = blurred.clone();
                cx.on_blur(&handle, window, move |_, _, _| {
                    on_blur.set(on_blur.get() + 1)
                })
                .detach();
                FocusLog { handle }
            }
        })
    }

    #[gpui::test]
    fn focus_emulation_makes_an_inactive_window_active_for_focus(cx: &mut TestAppContext) {
        let focused = Rc::new(Cell::new(0));
        let blurred = Rc::new(Cell::new(0));
        let window = add_focus_log_window(cx, &focused, &blurred);
        let any: AnyWindowHandle = window.into();
        let handle = window.update(cx, |view, _, _| view.handle.clone()).unwrap();

        cx.update_window(any, |_, window, cx| {
            window.focus(&handle, cx);
            window.draw(cx).clear(cx);
            assert!(!window.is_window_active());
            assert!(!window.rendered_frame.window_active);
        })
        .unwrap();
        assert_eq!((focused.get(), blurred.get()), (0, 0));

        cx.update_window(any, |_, window, cx| {
            window.set_focus_emulation(true, cx);
            assert!(window.focus_emulation());
            assert!(window.is_window_active());
            window.draw(cx).clear(cx);
            assert!(window.rendered_frame.window_active);
        })
        .unwrap();
        assert_eq!((focused.get(), blurred.get()), (1, 0));
    }

    #[gpui::test]
    fn a_real_activation_change_does_not_clobber_focus_emulation(cx: &mut TestAppContext) {
        let focused = Rc::new(Cell::new(0));
        let blurred = Rc::new(Cell::new(0));
        let window = add_focus_log_window(cx, &focused, &blurred);
        let any: AnyWindowHandle = window.into();
        let handle = window.update(cx, |view, _, _| view.handle.clone()).unwrap();
        let activations = Rc::new(Cell::new(0));
        let _subscription = cx
            .update_window(any, |_, window, _| {
                count_activations(window, activations.clone())
            })
            .unwrap();

        cx.update_window(any, |_, window, cx| {
            window.set_focus_emulation(true, cx);
            window.focus(&handle, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!((focused.get(), blurred.get()), (1, 0));
        let observed = activations.get();

        cx.update_window(any, |_, window, cx| {
            window.set_active_for_tests(true, cx);
            window.draw(cx).clear(cx);
            window.set_active_for_tests(false, cx);
            assert!(window.is_window_active());
            window.draw(cx).clear(cx);
            assert!(window.rendered_frame.window_active);
        })
        .unwrap();
        assert_eq!(
            (focused.get(), blurred.get()),
            (1, 0),
            "activating a window that already emulates focus is not a second focus"
        );
        assert_eq!(activations.get(), observed, "activation observers stay quiet");
    }

    #[gpui::test]
    fn turning_focus_emulation_off_restores_the_real_state(cx: &mut TestAppContext) {
        let focused = Rc::new(Cell::new(0));
        let blurred = Rc::new(Cell::new(0));
        let window = add_focus_log_window(cx, &focused, &blurred);
        let any: AnyWindowHandle = window.into();
        let handle = window.update(cx, |view, _, _| view.handle.clone()).unwrap();
        let activations = Rc::new(Cell::new(0));
        let _subscription = cx
            .update_window(any, |_, window, _| {
                count_activations(window, activations.clone())
            })
            .unwrap();
        let initial = activations.get();

        cx.update_window(any, |_, window, cx| {
            window.set_focus_emulation(true, cx);
            window.focus(&handle, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(activations.get(), initial + 1);

        cx.update_window(any, |_, window, cx| {
            window.set_focus_emulation(false, cx);
            assert!(!window.is_window_active());
            window.draw(cx).clear(cx);
            assert!(!window.rendered_frame.window_active);
        })
        .unwrap();
        assert_eq!((focused.get(), blurred.get()), (1, 1));
        assert_eq!(activations.get(), initial + 2);

        cx.update_window(any, |_, window, cx| {
            window.set_active_for_tests(true, cx);
            window.set_focus_emulation(true, cx);
            window.set_focus_emulation(false, cx);
            assert!(window.is_window_active(), "a window that is really active stays so");
        })
        .unwrap();
    }

    #[gpui::test]
    fn focus_emulation_leaves_the_platform_state_alone(cx: &mut TestAppContext) {
        let focused = Rc::new(Cell::new(0));
        let blurred = Rc::new(Cell::new(0));
        let window = add_focus_log_window(cx, &focused, &blurred);
        let any: AnyWindowHandle = window.into();

        cx.update_window(any, |_, window, cx| {
            window.set_focus_emulation(true, cx);
            assert!(window.is_window_active());
            assert!(!window.active.get());
            assert!(!window.is_window_hovered(), "the cursor follows the real state");
        })
        .unwrap();
    }

    struct DialogAndNeighbour {
        dialog_open: bool,
        dialog_focus: FocusHandle,
        dialog_key_downs: Rc<Cell<usize>>,
        neighbour_bounds: Rc<Cell<Bounds<Pixels>>>,
    }

    impl Render for DialogAndNeighbour {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let neighbour_bounds = self.neighbour_bounds.clone();
            div()
                .size_full()
                .flex()
                .flex_col()
                .when(self.dialog_open, |root| {
                    root.child(
                        div()
                            .id("dialog")
                            .track_focus(&self.dialog_focus)
                            .w(px(100.))
                            .h(px(50.))
                            .on_key_down(cx.listener(|this, _, _, _| {
                                this.dialog_key_downs.set(this.dialog_key_downs.get() + 1);
                            })),
                    )
                })
                .child(
                    canvas(
                        move |bounds, _, _| neighbour_bounds.set(bounds),
                        |_, _, _, _| {},
                    )
                    .w(px(100.))
                    .h(px(10.)),
                )
        }
    }

    /// A keystroke interceptor that closes a dialog and then reads where its neighbour went
    /// draws mid-dispatch. The key must still reach the dialog it was dispatched to, through the
    /// path the frame it started on gave it, and the read must see the neighbour's new place.
    #[gpui::test]
    fn test_key_dispatch_survives_a_draw_requested_by_an_interceptor(cx: &mut TestAppContext) {
        let key_downs = Rc::new(Cell::new(0));
        let neighbour_bounds = Rc::new(Cell::new(Bounds::default()));
        let (view, cx) = cx.add_window_view({
            let key_downs = key_downs.clone();
            let neighbour_bounds = neighbour_bounds.clone();
            move |_, cx| DialogAndNeighbour {
                dialog_open: true,
                dialog_focus: cx.focus_handle(),
                dialog_key_downs: key_downs,
                neighbour_bounds,
            }
        });
        cx.update(|window, cx| {
            let focus = view.read(cx).dialog_focus.clone();
            window.focus(&focus, cx);
        });
        cx.run_until_parked();
        assert_eq!(neighbour_bounds.get().origin.y, px(50.));

        let seen_by_interceptor = Rc::new(Cell::new(None));
        cx.update(|_, cx| {
            let view = view.clone();
            let seen_by_interceptor = seen_by_interceptor.clone();
            let neighbour_bounds = neighbour_bounds.clone();
            cx.intercept_keystrokes(move |_, window, cx| {
                view.update(cx, |this, cx| {
                    this.dialog_open = false;
                    cx.notify();
                });
                window.draw_if_dirty(cx);
                seen_by_interceptor.set(Some(neighbour_bounds.get().origin.y));
            })
            .detach();
        });

        cx.simulate_keystrokes("a");

        assert_eq!(seen_by_interceptor.get(), Some(px(0.)));
        assert_eq!(
            key_downs.get(),
            1,
            "the key goes to the dialog it was dispatched to"
        );
        assert_eq!(neighbour_bounds.get().origin.y, px(0.));
        cx.update(|window, _| assert_eq!(window.dispatch_depth.get(), 0));
    }

    #[gpui::test]
    fn dispatch_native_keystroke_hands_the_native_key_to_interceptors_and_observers(
        cx: &mut TestAppContext,
    ) {
        let (_, cx) = cx.add_window_view(|_, _| EmptyView);
        let intercepted = Rc::new(RefCell::new(Vec::new()));
        let observed = Rc::new(RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let intercepted = intercepted.clone();
            cx.intercept_keystrokes(move |event, _, _| {
                intercepted.borrow_mut().push(event.native_key.clone());
            })
            .detach();
            let observed = observed.clone();
            cx.observe_keystrokes(move |event, _, _| {
                observed.borrow_mut().push(event.native_key.clone());
            })
            .detach();
        });

        let native_key = NativeKey {
            key_code: Some(0),
            layout_char: Some("ф".to_string()),
        };
        cx.update(|window, cx| {
            window.dispatch_native_keystroke(
                Keystroke::parse("a").unwrap(),
                native_key.clone(),
                cx,
            );
            window.dispatch_keystroke(Keystroke::parse("b").unwrap(), cx);
        });

        assert_eq!(*intercepted.borrow(), [native_key.clone(), NativeKey::default()]);
        assert_eq!(*observed.borrow(), [native_key, NativeKey::default()]);
    }

    struct HoverProbe {
        prepaints: Rc<Cell<usize>>,
        paints: Rc<Cell<usize>>,
        on_capture: Rc<dyn Fn(&mut Window, &mut App)>,
        bubbled_hovered: Rc<RefCell<Vec<bool>>>,
    }

    impl Render for HoverProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let prepaints = self.prepaints.clone();
            let paints = self.paints.clone();
            let on_capture = self.on_capture.clone();
            let bubbled_hovered = self.bubbled_hovered.clone();
            div().size_full().child(
                canvas(
                    move |bounds, window, _| {
                        prepaints.set(prepaints.get() + 1);
                        window.insert_hitbox(bounds, HitboxBehavior::Normal)
                    },
                    move |_, hitbox, window, _| {
                        paints.set(paints.get() + 1);
                        let on_capture = on_capture.clone();
                        let bubbled_hovered = bubbled_hovered.clone();
                        window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                            if phase.capture() {
                                on_capture(window, cx);
                            } else {
                                bubbled_hovered.borrow_mut().push(hitbox.is_hovered(window));
                            }
                        });
                    },
                )
                .size_full(),
            )
        }
    }

    #[derive(Default)]
    struct Probed {
        prepaints: Rc<Cell<usize>>,
        paints: Rc<Cell<usize>>,
    }

    fn hover_probe<'a>(
        cx: &'a mut TestAppContext,
        probed: &Probed,
        on_capture: impl Fn(&mut Window, &mut App) + 'static,
    ) -> (Rc<RefCell<Vec<bool>>>, &'a mut crate::VisualTestContext) {
        let bubbled_hovered = Rc::new(RefCell::new(Vec::new()));
        let (_view, cx) = cx.add_window_view({
            let prepaints = probed.prepaints.clone();
            let paints = probed.paints.clone();
            let bubbled_hovered = bubbled_hovered.clone();
            move |_, _| HoverProbe {
                prepaints,
                paints,
                on_capture: Rc::new(on_capture),
                bubbled_hovered,
            }
        });
        (bubbled_hovered, cx)
    }

    /// A capture-phase listener that draws mid-dispatch must leave the bubble phase what the
    /// frame the event started on gave it: the hover it hit, and the listeners themselves,
    /// which dispatch holds out of the frame and writes back when it is done.
    fn capture_listener_draws_mid_dispatch(
        cx: &mut TestAppContext,
        draw: impl Fn(&mut Window, &mut App) + 'static,
        painted_by_the_draw: bool,
    ) {
        let draws = Rc::new(Cell::new(true));
        let probed = Probed::default();
        let (bubbled_hovered, cx) = hover_probe(cx, &probed, {
            let draws = draws.clone();
            move |window, cx| {
                if draws.get() {
                    window.refresh();
                    draw(window, cx);
                }
            }
        });
        let position = point(px(10.), px(10.));
        cx.simulate_mouse_move(position, None, crate::Modifiers::default());
        let listeners_before = cx.update(|window, _| window.rendered_frame.mouse_listeners.len());
        let prepaints_before = probed.prepaints.get();
        let paints_before = probed.paints.get();

        cx.simulate_mouse_down(position, MouseButton::Left, crate::Modifiers::default());

        assert_eq!(*bubbled_hovered.borrow(), vec![true]);
        assert!(
            probed.prepaints.get() > prepaints_before,
            "the capture listener's draw laid out"
        );
        // The test app draws the window dirtied by the press when the press's update ends, which
        // paints once. A draw that painted mid-dispatch paints one more time.
        let painted_mid_dispatch = probed.paints.get() - paints_before > 1;
        assert_eq!(painted_mid_dispatch, painted_by_the_draw);
        cx.update(|window, _| {
            assert_eq!(
                window.rendered_frame.mouse_listeners.len(),
                listeners_before
            );
            assert!(
                window
                    .rendered_frame
                    .mouse_listeners
                    .iter()
                    .all(|listener| listener.is_some())
            );
            assert_eq!(window.dispatch_depth.get(), 0);
        });

        // The listeners the first press left in place take the next one.
        draws.set(false);
        cx.simulate_mouse_down(position, MouseButton::Left, crate::Modifiers::default());
        assert_eq!(*bubbled_hovered.borrow(), vec![true, true]);
    }

    #[gpui::test]
    fn test_mouse_dispatch_survives_a_layout_requested_by_a_capture_listener(
        cx: &mut TestAppContext,
    ) {
        capture_listener_draws_mid_dispatch(
            cx,
            |window, cx| {
                window.draw_if_dirty(cx);
            },
            false,
        );
    }

    #[gpui::test]
    fn test_mouse_dispatch_survives_a_draw_requested_by_a_capture_listener(
        cx: &mut TestAppContext,
    ) {
        capture_listener_draws_mid_dispatch(
            cx,
            |window, cx| {
                window.paint_if_dirty(cx);
            },
            true,
        );
    }

    /// Reads that follow one another with nothing invalidated in between share one layout pass,
    /// which paints nothing, and the window stays due for a real draw that swaps the frames.
    #[gpui::test]
    fn test_reads_during_dispatch_lay_out_once_per_invalidation(cx: &mut TestAppContext) {
        let probed = Probed::default();
        let observed = Rc::new(RefCell::new(None));
        let (_, cx) = hover_probe(cx, &probed, {
            let prepaints = probed.prepaints.clone();
            let paints = probed.paints.clone();
            let observed = observed.clone();
            move |window, cx| {
                let before = prepaints.get();
                let paints_before = paints.get();
                window.refresh();
                let reads = [(); 3].map(|_| window.draw_if_dirty(cx));
                let prepaints_after_reads = prepaints.get() - before;
                window.refresh();
                let read_after_invalidation = window.draw_if_dirty(cx);
                *observed.borrow_mut() = Some((
                    reads,
                    prepaints_after_reads,
                    read_after_invalidation,
                    prepaints.get() - before,
                    paints.get() - paints_before,
                    window.invalidator.is_dirty(),
                ));
            }
        });
        let position = point(px(10.), px(10.));
        cx.simulate_mouse_move(position, None, crate::Modifiers::default());
        let paints_before_press = probed.paints.get();

        cx.simulate_mouse_down(position, MouseButton::Left, crate::Modifiers::default());

        assert_eq!(
            *observed.borrow(),
            Some(([true, false, false], 1, true, 2, 0, true)),
            "one layout pass per invalidation, none of them painted, and the window is still dirty"
        );
        // The test app draws a dirty window when the press's update ends: the passes left
        // it dirty, and that draw is the real one, and the only one to paint.
        assert_eq!(probed.paints.get() - paints_before_press, 1);
        assert!(!cx.update(|window, _| window.invalidator.is_dirty()));
        assert_eq!(cx.update(|window, _| window.layout_pass_count()), 2);
    }

    /// A read on a clean window has nothing to lay out.
    #[gpui::test]
    fn test_a_read_on_a_clean_window_does_not_lay_out(cx: &mut TestAppContext) {
        let probed = Probed::default();
        let (_, cx) = hover_probe(cx, &probed, |_, _| {});
        let prepaints = probed.prepaints.get();

        let ran = cx.update(|window, cx| window.draw_if_dirty(cx));

        assert!(!ran);
        assert_eq!(probed.prepaints.get(), prepaints);
        assert_eq!(cx.update(|window, _| window.layout_pass_count()), 0);
    }

    /// A read after a change sees the changed layout without a paint, outside dispatch too.
    #[gpui::test]
    fn test_a_read_after_a_change_sees_the_new_layout_without_painting(cx: &mut TestAppContext) {
        struct Resized {
            height: Pixels,
            seen: Rc<Cell<Bounds<Pixels>>>,
            paints: Rc<Cell<usize>>,
        }
        impl Render for Resized {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let seen = self.seen.clone();
                let paints = self.paints.clone();
                div().size_full().child(
                    div()
                        .w(px(100.))
                        .h(self.height)
                        .on_painted(move |bounds, window, _| {
                            if !window.is_layout_pass() {
                                paints.set(paints.get() + 1);
                            }
                            seen.set(bounds);
                        }),
                )
            }
        }
        let seen = Rc::new(Cell::new(Bounds::default()));
        let paints = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view({
            let seen = seen.clone();
            let paints = paints.clone();
            move |_, _| Resized {
                height: px(20.),
                seen,
                paints,
            }
        });
        assert_eq!(seen.get().size.height, px(20.));
        let paints_before = paints.get();

        // `update` on the view only marks the window dirty: the test app draws when the
        // effects flush, so suspend that by reading inside the same update.
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.height = px(70.);
                cx.notify();
            });
            assert!(window.draw_if_dirty(cx));
            assert_eq!(seen.get().size.height, px(70.));
            assert_eq!(paints.get(), paints_before, "the read did not paint");
            assert!(window.invalidator.is_dirty());
        });
    }

    /// A scroll offset write leaves the scroll metrics current and the boxes stale: a read of
    /// `scrollHeight` after any number of writes lays out nothing, a read of bounds lays out,
    /// and any other invalidation, before or between the writes, makes the metrics stale.
    #[gpui::test]
    fn test_a_scroll_write_only_makes_the_boxes_stale(cx: &mut TestAppContext) {
        struct Page;
        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(div().w(px(100.)).h(px(20.)))
            }
        }
        let (view, cx) = cx.add_window_view(|_, _| Page);
        let id = view.entity_id();
        cx.update(|window, cx| {
            assert!(!window.draw_if_scroll_metrics_dirty(cx));
            let passes = window.layout_pass_count();

            cx.notify_scroll_only(id);
            cx.notify_scroll_only(id);
            assert!(!window.draw_if_scroll_metrics_dirty(cx), "scroll writes lay nothing out");
            assert_eq!(window.layout_pass_count(), passes);
            assert!(window.draw_if_dirty(cx), "the boxes moved with the offset");
            assert_eq!(window.layout_pass_count(), passes + 1);

            cx.notify_scroll_only(id);
            cx.notify_paint_only(id);
            assert!(!window.draw_if_scroll_metrics_dirty(cx), "a paint-only write moves no extent");
            assert!(window.draw_if_dirty(cx));

            cx.notify(id);
            cx.notify_scroll_only(id);
            assert!(window.draw_if_scroll_metrics_dirty(cx), "a write after a change is on stale metrics");

            cx.notify_scroll_only(id);
            assert!(!window.draw_if_scroll_metrics_dirty(cx), "the pass made them current");
        });
    }

    /// A paint-only invalidation leaves the layout current, so a read of boxes lays out nothing; a read
    /// of the transforms they are seen through lays out once more, and as often as it is asked to.
    #[gpui::test]
    fn test_a_read_of_transforms_lays_out_while_the_layout_is_current(cx: &mut TestAppContext) {
        struct Page;
        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(div().w(px(100.)).h(px(20.)))
            }
        }
        let (view, cx) = cx.add_window_view(|_, _| Page);
        let id = view.entity_id();
        cx.update(|window, cx| {
            let passes = window.layout_pass_count();

            cx.notify_paint_only(id);
            assert!(!window.draw_if_dirty(cx), "a paint-only change leaves the layout current");
            assert_eq!(window.layout_pass_count(), passes);
            assert!(window.draw_for_transforms(cx), "the transforms are read from the build");
            assert_eq!(window.layout_pass_count(), passes + 1);
            assert!(!window.draw_if_dirty(cx), "and the layout is still current");

            assert!(window.draw_for_transforms(cx), "a reader that knows of a change lays out again");
            assert_eq!(window.layout_pass_count(), passes + 2);
        });
    }

    /// The stamp moves with every layout invalidation and with every box laid out to another place
    /// or size, and with nothing else: a pass or a frame that gives every node the box it had leaves it.
    #[gpui::test]
    fn test_the_layout_stamp_moves_with_layout_invalidations_and_boxes(cx: &mut TestAppContext) {
        struct Page {
            width: Rc<Cell<f32>>,
            height: Rc<Cell<f32>>,
        }
        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(div().w(px(self.width.get())).h(px(self.height.get())))
                    .child(div().w(px(100.)).h(px(20.)))
            }
        }
        let width = Rc::new(Cell::new(100.));
        let height = Rc::new(Cell::new(20.));
        let (view, cx) = cx.add_window_view({
            let (width, height) = (width.clone(), height.clone());
            |_, _| Page { width, height }
        });
        let id = view.entity_id();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let clean = window.layout_stamp();
            assert_eq!(window.layout_stamp(), clean);

            cx.notify(id);
            let invalidated = window.layout_stamp();
            assert_ne!(invalidated, clean, "an invalidation moves it");
            assert_eq!(window.layout_stamp(), invalidated, "and reading it does not");

            assert!(window.draw_if_dirty(cx));
            assert_eq!(window.layout_stamp(), invalidated, "a layout pass that moves no box leaves it");
            assert!(!window.draw_if_dirty(cx), "no pass runs on a window laid out");

            let _ = window.draw(cx);
            assert_eq!(window.layout_stamp(), invalidated, "and so does a frame");

            cx.notify_paint_only(id);
            assert_eq!(window.layout_stamp(), invalidated, "a paint-only invalidation moves no box and leaves it");
            let _ = window.draw(cx);
            assert_eq!(window.layout_stamp(), invalidated, "and the frame that draws it");

            window.request_tick();
            assert_eq!(window.layout_stamp(), invalidated, "a tick is no invalidation");
            let _ = window.draw(cx);
            assert_eq!(window.layout_stamp(), invalidated, "and a frame that ticks nothing a box depends on leaves it");

            width.set(150.);
            window.request_tick();
            let _ = window.draw(cx);
            let widened = window.layout_stamp();
            assert_ne!(widened, invalidated, "a tick that changes a width moves it, with no invalidation");

            // The box below it only moves.
            height.set(40.);
            window.request_tick();
            let _ = window.draw(cx);
            let grown = window.layout_stamp();
            assert_ne!(grown, widened, "a box moved by the growth of its sibling moves it");
            let _ = window.draw(cx);
            assert_eq!(window.layout_stamp(), grown);

            cx.notify(id);
            assert_ne!(window.layout_stamp(), grown, "and a layout invalidation moves it again");
            assert!(!window.layout_stamp().same_invalidations(&grown));

            let _ = window.draw(cx);
            let settled = window.layout_stamp();
            cx.notify_animation_frame(id);
            let framed = window.layout_stamp();
            assert_ne!(framed, settled, "the frame of an animation moves the stamp");
            assert!(framed.same_invalidations(&settled), "but it is no layout invalidation");
            assert!(framed.same_boxes(&settled));
            assert!(!window.invalidator.layout_is_current(), "it still stales the layout");
        });
    }

    /// A node's stamp moves when the node, or one above it, is laid out to another box: a box
    /// inside it, or in a subtree beside it that leaves it where it was, does not.
    #[gpui::test]
    fn test_the_box_stamp_of_a_node_moves_with_its_own_box_and_those_above_it(cx: &mut TestAppContext) {
        struct Page {
            sizes: Rc<[Cell<f32>; 5]>,
            host: Rc<Cell<Option<crate::LayoutId>>>,
        }
        const TOP: usize = 0;
        const BEFORE: usize = 1;
        const HOST: usize = 2;
        const INSIDE: usize = 3;
        const AFTER: usize = 4;
        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let size = |index: usize| px(self.sizes[index].get());
                let host = self.host.clone();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(div().w(px(100.)).h(size(TOP)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .h(px(40.))
                            .child(div().flex_none().w(size(BEFORE)).h(px(20.)))
                            .child(
                                div()
                                    .flex_none()
                                    .w(size(HOST))
                                    .h(px(30.))
                                    .on_painted_layout(move |_, layout_id, _, _| host.set(Some(layout_id)))
                                    .child(div().w(size(INSIDE)).h(px(10.))),
                            )
                            .child(div().flex_none().w(size(AFTER)).h(px(20.))),
                    )
            }
        }
        let sizes = Rc::new([20., 30., 60., 10., 25.].map(Cell::new));
        let host = Rc::new(Cell::new(None));
        let (view, cx) = cx.add_window_view({
            let (sizes, host) = (sizes.clone(), host.clone());
            |_, _| Page { sizes, host }
        });
        let _ = view;
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let host = host.get().expect("the host was painted");
            let stamp = window.box_stamp(host).expect("the node is alive");
            assert_ne!(stamp, 0, "its box was laid out");

            let mut change = |window: &mut Window, index: usize, value: f32| {
                sizes[index].set(value);
                window.request_tick();
                let _ = window.draw(cx);
                window.box_stamp(host).expect("the node is alive")
            };
            assert_eq!(change(window, INSIDE, 20.), stamp, "a box inside it changed size");
            assert_eq!(change(window, AFTER, 35.), stamp, "a box after it in its row changed size");
            let moved = change(window, BEFORE, 40.);
            assert_ne!(moved, stamp, "a box before it grew and moved it");
            assert_eq!(change(window, AFTER, 15.), moved, "and the one after it still leaves it where it is");
            let own = change(window, HOST, 70.);
            assert_ne!(own, moved, "its own width");
            let ancestor = change(window, TOP, 50.);
            assert_ne!(ancestor, own, "the row above it moved down, a box that is not its own");
            assert_eq!(change(window, TOP, 50.), ancestor, "and a layout that moves nothing leaves it");
        });
    }

    struct TestHitbox {
        id: u64,
        parent: Option<u64>,
        pass_through: bool,
        clipped: bool,
    }

    const fn hitbox(id: u64, parent: Option<u64>) -> TestHitbox {
        TestHitbox {
            id,
            parent,
            pass_through: false,
            clipped: false,
        }
    }

    /// A frame of 200 by 200 hitboxes listed in the given order, which is the order they paint
    /// in. A clipped hitbox only lets through the ellipse inscribed in (0, 0, 100, 100).
    fn frame_of(list: &[TestHitbox]) -> Frame {
        let mut frame = Frame::new(DispatchTree::new(
            Rc::new(RefCell::new(Keymap::new(Vec::new()))),
            Rc::new(ActionRegistry::default()),
        ));
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(200.), px(200.)));
        for entry in list {
            frame.hitboxes.push(Hitbox {
                id: HitboxId(entry.id),
                bounds,
                corner_radii: CornerRadii::default(),
                content_mask: ContentMask::from_bounds(bounds),
                behavior: if entry.pass_through {
                    HitboxBehavior::PassThrough
                } else {
                    HitboxBehavior::Normal
                },
                identity: None,
                parent: entry.parent.map(HitboxId),
                clip: entry.clipped.then(|| {
                    Rc::new(ResolvedClipPath::Ellipse {
                        center: point(50., 50.),
                        radii: size(50., 50.),
                    })
                }),
                exact_clips: None,
                unclipped: false,
                space: None,
                local_clip: None,
            });
        }
        frame
    }

    #[test]
    fn a_frame_gives_back_the_room_of_a_big_page_when_a_small_one_clears_it() {
        let page = |count: u64| frame_of(&(0..count).map(|id| hitbox(id, None)).collect::<Vec<_>>()).hitboxes;
        let mut frame = Frame::new(DispatchTree::new(
            Rc::new(RefCell::new(Keymap::new(Vec::new()))),
            Rc::new(ActionRegistry::default()),
        ));
        frame.hitboxes.extend(page(10_000));
        let peak = frame.hitboxes.capacity();
        frame.clear();
        assert_eq!(frame.hitboxes.capacity(), peak, "the page just cleared was as big as the room");

        // Less than 4x smaller than the room: it stays, frame after frame.
        for _ in 0..3 {
            frame.hitboxes.extend(page(5_000));
            frame.clear();
            assert_eq!(frame.hitboxes.capacity(), peak);
        }

        frame.hitboxes.extend(page(500));
        frame.clear();
        let shrunk = frame.hitboxes.capacity();
        assert!((1_000..peak / 8).contains(&shrunk), "{shrunk} of {peak}");
        for _ in 0..3 {
            frame.hitboxes.extend(page(500));
            frame.clear();
            assert_eq!(frame.hitboxes.capacity(), shrunk);
        }
    }

    fn hit_ids(frame: &Frame, x: f32, y: f32, dom: bool) -> Vec<u64> {
        frame
            .hit_test(point(px(x), px(y)), dom)
            .ids
            .iter()
            .map(|id| id.0)
            .collect()
    }

    #[test]
    fn the_hit_chain_finds_a_parent_listed_after_its_child() {
        // 3 paints below its parent 2, which does not take the pointer.
        let frame = frame_of(&[
            hitbox(1, None),
            hitbox(3, Some(2)),
            TestHitbox {
                pass_through: true,
                ..hitbox(2, Some(1))
            },
        ]);

        assert_eq!(hit_ids(&frame, 10., 10., true), [3, 2, 1]);
    }

    #[test]
    fn a_clip_path_cuts_descendants_listed_before_the_hitbox_that_has_it() {
        let frame = frame_of(&[
            hitbox(3, Some(2)),
            TestHitbox {
                pass_through: true,
                ..hitbox(2, Some(1))
            },
            TestHitbox {
                pass_through: true,
                clipped: true,
                ..hitbox(1, None)
            },
        ]);

        for dom in [true, false] {
            assert_eq!(
                hit_ids(&frame, 50., 50., dom).first(),
                Some(&3),
                "dom: {dom}"
            );
            // The corner is outside the ellipse of 1, two parents up from 3.
            assert_eq!(
                hit_ids(&frame, 5., 5., dom),
                Vec::<u64>::new(),
                "dom: {dom}"
            );
        }
    }

    fn painted_decorations(
        cx: &mut crate::VisualTestContext,
        decorate: impl FnOnce(crate::Div) -> crate::Div,
    ) -> Vec<crate::Underline> {
        // Below the top of the window: an overline is drawn above the top of its text.
        cx.draw(point(px(0.), px(10.)), size(px(200.), px(40.)), |_, _| {
            decorate(div().text_size(px(16.))).child("decorated")
        });
        cx.update(|window, _| window.painted_underlines())
    }

    #[gpui::test]
    fn text_decoration_styles_reach_the_scene(cx: &mut TestAppContext) {
        use crate::text_decoration::{SHAPE_DASHED, SHAPE_SOLID, SHAPE_WAVY};
        let cx = cx.add_empty_window();

        let solid = painted_decorations(cx, |el| el.underline());
        assert_eq!(solid.len(), 1);
        assert_eq!(solid[0].style, SHAPE_SOLID);
        assert_eq!(solid[0].bounds.size.height, solid[0].thickness);

        let dotted = painted_decorations(cx, |el| el.underline().text_decoration_dotted());
        assert_eq!(dotted.len(), 1);
        assert!(dotted[0].thickness.0 < 4., "a thin dotted line is square marks");
        assert_eq!(dotted[0].style, SHAPE_DASHED);
        assert_eq!(dotted[0].mark_length, dotted[0].thickness);
        assert_eq!(dotted[0].mark_period.0, dotted[0].thickness.0 * 2.);

        let dashed = painted_decorations(cx, |el| el.underline().text_decoration_dashed());
        assert_eq!(dashed[0].style, SHAPE_DASHED);
        assert!(dashed[0].mark_period > dashed[0].mark_length);

        let wavy = painted_decorations(cx, |el| el.underline().text_decoration_wavy());
        assert_eq!(wavy[0].style, SHAPE_WAVY);
        assert_eq!(wavy[0].bounds.size.height.0, wavy[0].thickness.0 * 3.);

        let double = painted_decorations(cx, |el| el.underline().text_decoration_double());
        assert_eq!(double.len(), 2);
        assert_eq!(double[0].style, SHAPE_SOLID);
        assert_eq!(double[0].bounds.size.width, double[1].bounds.size.width);
        assert_eq!(
            double[1].bounds.origin.y.0 - double[0].bounds.origin.y.0,
            double[0].thickness.0 * 2.,
            "the second line starts one thickness below the first one's bottom"
        );
    }

    #[gpui::test]
    fn an_overline_sits_above_an_underline(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let over = painted_decorations(cx, |el| el.overline());
        let under = painted_decorations(cx, |el| el.underline());
        assert_eq!((over.len(), under.len()), (1, 1));
        assert!(over[0].bounds.origin.y < under[0].bounds.origin.y);
        assert!(over[0].bounds.origin.y.0 >= 0.);
        assert_eq!(over[0].bounds.size.width, under[0].bounds.size.width);
    }

    #[gpui::test]
    fn extra_decorations_paint_beside_the_first_line_of_their_kind(cx: &mut TestAppContext) {
        use crate::text_decoration::{SHAPE_DOTTED, SHAPE_SOLID};
        use crate::{ExtraDecoration, OverlineStyle, UnderlineStyle, blue, red};
        let cx = cx.add_empty_window();

        let lines = painted_decorations(cx, |mut el| {
            el.text_style().underline = Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(red()),
                offset: Some(px(2.)),
                ..Default::default()
            });
            el.text_style().extra_decorations = Some(vec![
                ExtraDecoration::Underline(UnderlineStyle {
                    thickness: px(3.),
                    color: Some(blue()),
                    style: crate::TextDecorationStyle::Dotted,
                    offset: Some(px(2.)),
                    ..Default::default()
                }),
                ExtraDecoration::Overline(OverlineStyle {
                    thickness: px(2.),
                    ..Default::default()
                }),
            ]);
            el
        });

        assert_eq!(lines.len(), 3);
        let solid = lines
            .iter()
            .find(|line| line.style == SHAPE_SOLID && line.color == red());
        let dotted = lines
            .iter()
            .find(|line| line.style == SHAPE_DOTTED)
            .expect("the extra underline");
        let solid = solid.expect("the first underline");
        assert_eq!(dotted.color, blue());
        assert_eq!(dotted.thickness.0, solid.thickness.0 * 3.);
        assert_eq!(
            dotted.bounds.origin.y, solid.bounds.origin.y,
            "both sit at the same offset from the baseline"
        );
        assert_eq!(dotted.bounds.size.width, solid.bounds.size.width);
        let overline = lines
            .iter()
            .find(|line| line.thickness.0 == solid.thickness.0 * 2.)
            .expect("the extra overline");
        assert!(overline.bounds.origin.y < solid.bounds.origin.y);
    }

    #[gpui::test]
    fn extra_decorations_of_one_run_cover_that_run_only(cx: &mut TestAppContext) {
        use crate::{ExtraDecoration, StyledText, TextRun, UnderlineStyle, blue};
        let cx = cx.add_empty_window();
        let extra = vec![ExtraDecoration::Underline(UnderlineStyle {
            thickness: px(2.),
            color: Some(blue()),
            ..Default::default()
        })];
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(40.)), |_, _| {
            let style = crate::TextStyle::default();
            let plain = style.to_run(2);
            let decorated = TextRun {
                extra_decorations: extra.clone(),
                ..style.to_run(2)
            };
            div()
                .text_size(px(16.))
                .child(StyledText::new("abcd").with_runs(vec![plain, decorated]))
        });
        let lines = cx.update(|window, _| window.painted_underlines());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].color, blue());
        assert!(lines[0].bounds.origin.x.0 > 0.);
    }

    #[gpui::test]
    fn a_nested_box_adds_its_decoration_to_the_inherited_one(cx: &mut TestAppContext) {
        use crate::text_decoration::{SHAPE_DOTTED, SHAPE_SOLID};
        use crate::{blue, red};
        let cx = cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(40.)), |_, _| {
            div()
                .text_size(px(16.))
                .underline()
                .text_underline_offset(px(2.))
                .text_decoration_color(red())
                .child(
                    div()
                        .underline()
                        .text_underline_offset(px(2.))
                        .text_decoration_dotted()
                        .text_decoration_2()
                        .text_decoration_color(blue())
                        .child("inner"),
                )
        });
        let lines = cx.update(|window, _| window.painted_underlines());

        assert_eq!(lines.len(), 2);
        let outer = lines
            .iter()
            .find(|line| line.color == red())
            .expect("the outer underline");
        let inner = lines
            .iter()
            .find(|line| line.color == blue())
            .expect("the inner underline");
        assert_eq!((outer.style, inner.style), (SHAPE_SOLID, SHAPE_DOTTED));
        assert_eq!(inner.thickness.0, outer.thickness.0 * 2.);
        assert_eq!(outer.bounds.origin.y, inner.bounds.origin.y);
    }

    #[gpui::test]
    fn a_box_can_stop_the_decoration_of_the_boxes_around_it(cx: &mut TestAppContext) {
        use crate::{blue, red};
        let cx = cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(60.)), |_, _| {
            let mut stopped = div().child("stopped");
            stopped.text_style().reset_decorations = Some(true);
            let mut own = div().underline().text_decoration_color(blue()).child("own");
            own.text_style().reset_decorations = Some(true);
            div()
                .text_size(px(16.))
                .underline()
                .text_decoration_color(red())
                .child("outer")
                .child(stopped)
                .child(own)
        });
        let lines = cx.update(|window, _| window.painted_underlines());
        // The outer text's, and the blue one of the box that declares its own: the red line does
        // not reach "stopped", and it is not drawn beside the blue one either.
        assert_eq!(lines.iter().filter(|line| line.color == red()).count(), 1);
        assert_eq!(lines.iter().filter(|line| line.color == blue()).count(), 1);
    }

    #[gpui::test]
    fn nested_auto_underlines_leave_a_gap_of_their_own_thickness(cx: &mut TestAppContext) {
        use crate::{blue, red};
        let cx = cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(40.)), |_, _| {
            div()
                .text_size(px(16.))
                .underline()
                .text_decoration_color(red())
                .child(
                    div()
                        .underline()
                        .text_decoration_8()
                        .text_decoration_color(blue())
                        .child("inner"),
                )
        });
        let lines = cx.update(|window, _| window.painted_underlines());
        let outer = lines.iter().find(|line| line.color == red()).unwrap();
        let inner = lines.iter().find(|line| line.color == blue()).unwrap();
        let scale = cx.update(|window, _| window.scale_factor());
        // Half of 8px is 4px; half of 1px rounds up to the pixel at least one device pixel.
        let gap = |thickness: f32| (thickness * scale / 2.).ceil().max(1.);
        assert_eq!(
            inner.bounds.origin.y.0 - outer.bounds.origin.y.0,
            gap(8.) - gap(1.)
        );
    }

    /// Every kind of line at `font_size` with the thickness `thickness` of kind `kind`,
    /// in the order underline, overline, line-through.
    fn painted_thickness_lines(
        cx: &mut crate::VisualTestContext,
        font_size: f32,
        thickness: Pixels,
        kind: crate::DecorationThickness,
        style: crate::TextDecorationStyle,
    ) -> Vec<crate::Underline> {
        use crate::{OverlineStyle, StrikethroughStyle, UnderlineStyle};
        cx.draw(point(px(0.), px(50.)), size(px(1000.), px(200.)), |_, _| {
            let mut el = div().text_size(px(font_size));
            el.text_style().underline = Some(UnderlineStyle {
                thickness,
                thickness_kind: kind,
                style,
                ..Default::default()
            });
            el.text_style().overline = Some(OverlineStyle {
                thickness,
                thickness_kind: kind,
                style,
                ..Default::default()
            });
            el.text_style().strikethrough = Some(StrikethroughStyle {
                thickness,
                thickness_kind: kind,
                style,
                ..Default::default()
            });
            el.child("decorated")
        });
        cx.update(|window, _| window.painted_underlines())
    }

    #[gpui::test]
    fn an_auto_thickness_is_floored_to_a_device_pixel_on_a_solid_line(cx: &mut TestAppContext) {
        use crate::{DecorationThickness, TextDecorationStyle};
        let cx = cx.add_empty_window();
        let scale = cx.update(|window, _| window.scale_factor());
        for font_size in [16., 29., 32., 40.] {
            let lines = painted_thickness_lines(
                cx,
                font_size,
                px(font_size / 10.),
                DecorationThickness::Auto,
                TextDecorationStyle::Solid,
            );
            assert_eq!(lines.len(), 3, "{font_size}");
            let expected = (font_size / 10. * scale).floor().max(1.);
            for line in &lines {
                assert_eq!(line.thickness.0, expected, "{font_size}");
                assert_eq!(line.bounds.size.height.0, expected, "{font_size}");
            }
        }
    }

    #[gpui::test]
    fn an_auto_thickness_is_rounded_on_a_dotted_line_and_a_length_always(cx: &mut TestAppContext) {
        use crate::{DecorationThickness, TextDecorationStyle};
        let cx = cx.add_empty_window();
        let scale = cx.update(|window, _| window.scale_factor());
        let dotted = painted_thickness_lines(
            cx,
            29.,
            px(2.9),
            DecorationThickness::Auto,
            TextDecorationStyle::Dotted,
        );
        assert!(dotted.iter().all(|line| line.thickness.0 == (2.9 * scale).round()));
        let length = painted_thickness_lines(
            cx,
            29.,
            px(2.9),
            DecorationThickness::Length,
            TextDecorationStyle::Solid,
        );
        assert!(length.iter().all(|line| line.thickness.0 == (2.9 * scale).round()));
    }

    #[gpui::test]
    fn from_font_uses_the_font_underline_thickness_for_every_line_and_falls_back_to_auto(
        cx: &mut TestAppContext,
    ) {
        use crate::{DecorationThickness, TextDecorationStyle};
        let cx = cx.add_empty_window();
        let scale = cx.update(|window, _| window.scale_factor());
        // The test font's underline is 0.06em, 6px at 100px; the fallback is 10px.
        let lines = painted_thickness_lines(
            cx,
            100.,
            px(10.),
            DecorationThickness::FromFont,
            TextDecorationStyle::Solid,
        );
        assert_eq!(lines.len(), 3);
        for line in &lines {
            assert_eq!(line.thickness.0, (6. * scale).floor());
        }
    }

    #[gpui::test]
    fn an_auto_underline_gap_comes_from_the_unfloored_thickness(cx: &mut TestAppContext) {
        use crate::{DecorationThickness, TextDecorationStyle};
        let cx = cx.add_empty_window();
        let scale = cx.update(|window, _| window.scale_factor());
        let at = |cx: &mut crate::VisualTestContext, font_size: f32, thickness: f32, kind| {
            let lines = painted_thickness_lines(
                cx,
                font_size,
                px(thickness),
                kind,
                TextDecorationStyle::Solid,
            );
            lines[0].bounds.origin.y.0
        };
        // 2.4px at 24px: Chrome's gap is ceil(2.4 / 2), not that of the floored 2.
        let auto = at(cx, 24., 2.4, DecorationThickness::Auto);
        let explicit_two = at(cx, 24., 2., DecorationThickness::Length);
        let gap = |thickness: f32| (thickness * scale / 2.).ceil().max(1.);
        assert_eq!(auto - explicit_two, gap(2.4) - gap(2.));
    }

    #[gpui::test]
    fn a_zero_thickness_decoration_paints_nothing(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let none = painted_decorations(cx, |el| el.underline().text_decoration_0());
        assert!(none.is_empty());
    }

    fn painted_box_shadows(
        cx: &mut crate::VisualTestContext,
        shadows: Vec<crate::BoxShadow>,
        decorate: impl FnOnce(crate::Div) -> crate::Div,
    ) -> (Vec<crate::Shadow>, Vec<crate::Quad>, f32) {
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(200.)), |_, _| {
            decorate(div().w(px(60.)).h(px(40.)).shadow(shadows))
        });
        cx.update(|window, _| {
            (
                window.painted_shadows(),
                window.painted_quads(),
                window.scale_factor(),
            )
        })
    }

    #[gpui::test]
    fn a_drop_shadow_is_cut_out_by_the_border_box(cx: &mut TestAppContext) {
        use crate::{BoxShadow, black, hsla};
        let cx = cx.add_empty_window();
        let shadow = BoxShadow::new(px(4.), px(6.), black())
            .blur_radius(px(8.))
            .spread_radius(px(5.));
        let (shadows, quads, scale) = painted_box_shadows(cx, vec![shadow], |el| {
            el.bg(hsla(0., 0., 1., 0.5)).rounded(px(10.))
        });

        assert_eq!(quads.len(), 1);
        assert_eq!(shadows.len(), 1);
        let painted = &shadows[0];
        assert_eq!(painted.inset, 0);
        assert_eq!(painted.element_bounds, quads[0].bounds);
        assert_eq!(painted.element_corner_radii, quads[0].corner_radii);
        assert_eq!(painted.element_corner_radii.top_left.0, 10. * scale);
        // The shadow's own rect is the offset, spread one; the cut-out is not.
        assert_eq!(painted.bounds.origin.x.0, (4. - 5.) * scale);
        assert_eq!(painted.bounds.origin.y.0, (6. - 5.) * scale);
        assert_eq!(painted.bounds.size.width.0, (60. + 10.) * scale);
        assert_ne!(painted.bounds, painted.element_bounds);
    }

    #[gpui::test]
    fn a_box_with_elliptical_corners_paints_its_quad_and_shadows_with_both_radii(
        cx: &mut TestAppContext,
    ) {
        use crate::{BoxShadow, CornerRadius, black, red};
        let cx = cx.add_empty_window();
        let drop = BoxShadow::new(px(0.), px(2.), black()).blur_radius(px(4.));
        let inset = BoxShadow::new(px(0.), px(0.), black())
            .blur_radius(px(2.))
            .spread_radius(px(2.))
            .inset();
        let (shadows, quads, scale) = painted_box_shadows(cx, vec![drop, inset], |el| {
            el.bg(red()).border(px(4.)).border_color(black()).rounded(CornerRadius {
                x: px(20.).into(),
                y: px(10.).into(),
            })
        });

        assert_eq!(shadows.len(), 2);
        let drop = shadows.iter().find(|shadow| shadow.inset == 0).unwrap();
        let border_box = quads
            .iter()
            .find(|quad| quad.bounds == drop.element_bounds)
            .expect("the border box is painted");
        assert_eq!(border_box.corner_radii.top_left.0, 20. * scale);
        assert_eq!(border_box.corner_radii_y.top_left.0, 10. * scale);
        assert_eq!(drop.corner_radii, border_box.corner_radii);
        assert_eq!(drop.corner_radii_y, border_box.corner_radii_y);
        assert_eq!(drop.element_corner_radii_y, border_box.corner_radii_y);
        // The padding box is inside the 4 wide border, and the hole of the inset shadow is 2 inside
        // that, on each axis.
        let inset = shadows.iter().find(|shadow| shadow.inset == 1).unwrap();
        assert_eq!(inset.element_corner_radii.top_left.0, 16. * scale);
        assert_eq!(inset.element_corner_radii_y.top_left.0, 6. * scale);
        assert_eq!(inset.corner_radii.top_left.0, 14. * scale);
        assert_eq!(inset.corner_radii_y.top_left.0, 4. * scale);
    }

    #[gpui::test]
    fn an_inset_shadow_is_kept_inside_the_padding_box(cx: &mut TestAppContext) {
        use crate::{BoxShadow, black, red};
        let cx = cx.add_empty_window();
        let shadow = BoxShadow::new(px(0.), px(0.), black()).blur_radius(px(4.)).inset();
        let (shadows, _, scale) = painted_box_shadows(cx, vec![shadow], |el| {
            el.border(px(4.)).border_color(red()).rounded(px(10.))
        });

        assert_eq!(shadows.len(), 1);
        let painted = &shadows[0];
        assert_eq!(painted.inset, 1);
        let bounds = painted.element_bounds;
        assert_eq!(bounds.origin.x.0, 4. * scale);
        assert_eq!(bounds.origin.y.0, 4. * scale);
        assert_eq!(bounds.size.width.0, (60. - 8.) * scale);
        assert_eq!(bounds.size.height.0, (40. - 8.) * scale);
        assert_eq!(painted.element_corner_radii.top_left.0, 6. * scale);
        // With no spread or offset the hole is the padding box itself.
        assert_eq!(painted.bounds, painted.element_bounds);
    }

    #[gpui::test]
    fn drop_and_inset_shadows_in_one_list_each_keep_their_own_box(cx: &mut TestAppContext) {
        use crate::{BoxShadow, black};
        let cx = cx.add_empty_window();
        let (shadows, _, scale) = painted_box_shadows(
            cx,
            vec![
                BoxShadow::new(px(0.), px(2.), black()),
                BoxShadow::new(px(0.), px(0.), black()).inset(),
            ],
            |el| el.border(px(2.)),
        );
        assert_eq!(shadows.len(), 2);
        let drop = shadows.iter().find(|shadow| shadow.inset == 0).unwrap();
        let inset = shadows.iter().find(|shadow| shadow.inset == 1).unwrap();
        assert_eq!(drop.element_bounds.size.width.0, 60. * scale);
        assert_eq!(inset.element_bounds.size.width.0, 56. * scale);
    }

    fn painted_border_quad(
        cx: &mut crate::VisualTestContext,
        decorate: impl FnOnce(crate::Div) -> crate::Div,
    ) -> (crate::Quad, f32) {
        cx.draw(point(px(0.), px(0.)), size(px(200.), px(200.)), |_, _| {
            decorate(div().w(px(60.)).h(px(40.)))
        });
        cx.update(|window, _| {
            let quads = window.painted_quads();
            let border = quads
                .iter()
                .find(|quad| quad.border_widths.top.0 > 0.)
                .expect("a quad with a border");
            (*border, window.scale_factor())
        })
    }

    #[gpui::test]
    fn a_border_is_solid_on_every_side_by_default(cx: &mut TestAppContext) {
        use crate::{BorderStyle, Edges, red};
        let cx = cx.add_empty_window();
        let (quad, _) = painted_border_quad(cx, |el| el.border(px(4.)).border_color(red()));
        assert_eq!(quad.border_styles, Edges::all(BorderStyle::Solid));
        assert_eq!(quad.border_inner_colors, quad.border_colors);
    }

    #[gpui::test]
    fn each_side_keeps_its_own_border_style(cx: &mut TestAppContext) {
        use crate::{BorderStyle, Edges, Styled as _, red};
        let cx = cx.add_empty_window();
        let (quad, _) = painted_border_quad(cx, |mut el| {
            el.style().border_styles.top = Some(BorderStyle::Dotted);
            el.style().border_styles.left = Some(BorderStyle::Double);
            el.style().border_styles.bottom = Some(BorderStyle::Dashed);
            el.border(px(6.)).border_color(red())
        });
        assert_eq!(
            quad.border_styles,
            Edges {
                top: BorderStyle::Dotted,
                right: BorderStyle::Solid,
                bottom: BorderStyle::Dashed,
                left: BorderStyle::Double,
            }
        );
    }

    #[gpui::test]
    fn border_dashed_sets_every_side(cx: &mut TestAppContext) {
        use crate::{BorderStyle, Edges, red};
        let cx = cx.add_empty_window();
        let (quad, _) = painted_border_quad(cx, |el| el.border(px(2.)).border_color(red()).border_dashed());
        assert_eq!(quad.border_styles, Edges::all(BorderStyle::Dashed));
    }

    #[gpui::test]
    fn an_outset_border_paints_shaded_solid_sides(cx: &mut TestAppContext) {
        use crate::{BorderStyle, Edges, red};
        let cx = cx.add_empty_window();
        let (quad, _) = painted_border_quad(cx, |el| {
            el.border(px(4.)).border_color(red()).border_style(BorderStyle::Outset)
        });
        assert_eq!(quad.border_styles, Edges::all(BorderStyle::Solid));
        assert_eq!(quad.border_colors.top, red());
        assert_eq!(quad.border_colors.left, red());
        assert_ne!(quad.border_colors.bottom, red());
        assert_eq!(quad.border_colors.bottom, quad.border_colors.right);
    }

    #[gpui::test]
    fn a_groove_border_carries_both_halves(cx: &mut TestAppContext) {
        use crate::{BorderStyle, Edges, red};
        let cx = cx.add_empty_window();
        let (quad, _) = painted_border_quad(cx, |el| {
            el.border(px(4.)).border_color(red()).border_style(BorderStyle::Groove)
        });
        assert_eq!(quad.border_styles, Edges::all(BorderStyle::Groove));
        // Inset outside and outset inside: on the top the outer half is the darker one.
        assert_ne!(quad.border_colors.top, quad.border_inner_colors.top);
        assert_eq!(quad.border_colors.top, quad.border_inner_colors.bottom);
        assert_eq!(quad.border_colors.bottom, quad.border_inner_colors.top);
    }

    #[gpui::test]
    fn a_double_border_under_three_device_pixels_is_painted_solid(cx: &mut TestAppContext) {
        use crate::{BorderStyle, red};
        let cx = cx.add_empty_window();
        let (thin, scale) = painted_border_quad(cx, |el| {
            el.border(px(1.)).border_color(red()).border_style(BorderStyle::Double)
        });
        let device_width = thin.border_widths.top.0;
        let expected = if device_width < 3. { BorderStyle::Solid } else { BorderStyle::Double };
        assert_eq!(thin.border_styles.top, expected, "{device_width} device px at {scale}x");

        let (thick, _) = painted_border_quad(cx, |el| {
            el.border(px(6.)).border_color(red()).border_style(BorderStyle::Double)
        });
        assert_eq!(thick.border_styles.top, BorderStyle::Double);
    }

    #[test]
    fn a_point_in_a_rounded_corner_is_outside_the_rounded_rect() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(60.)));
        let radii = CornerRadii::from(Corners {
            top_left: px(20.),
            top_right: px(10.),
            bottom_right: px(0.),
            bottom_left: px(30.),
        });
        let inside = |x: f32, y: f32| point_in_rounded_rect(point(px(x), px(y)), bounds, radii);

        // Each corner's pixel next to the vertex is cut, unless the corner is square.
        assert!(!inside(11., 21.));
        assert!(!inside(109., 21.));
        assert!(inside(109., 79.));
        assert!(!inside(11., 79.));
        // On the arc: 20 * (1 - cos 45deg) = 5.86 in from the top left vertex.
        assert!(!inside(10. + 5., 20. + 5.));
        assert!(inside(10. + 6.5, 20. + 6.5));
        // Straight edges and the middle are in, and so is the box up to its far edges.
        assert!(inside(60., 21.));
        assert!(inside(11., 50.));
        assert!(inside(60., 50.));
        // Outside the bounds, whatever the radii.
        assert!(!inside(9., 50.));
        assert!(!inside(60., 81.));
    }

    #[test]
    fn a_rounded_rect_without_radii_is_its_bounds() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(40.), px(40.)));
        let contains = |x: f32, y: f32| {
            point_in_rounded_rect(point(px(x), px(y)), bounds, CornerRadii::default())
        };
        assert!(contains(0., 0.));
        assert!(contains(39., 39.));
        assert!(!contains(40., 40.));
    }

    #[test]
    fn a_fully_rounded_box_is_a_circle() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(40.), px(40.)));
        let radii = CornerRadii::all(px(20.));
        let contains = |x: f32, y: f32| point_in_rounded_rect(point(px(x), px(y)), bounds, radii);
        assert!(contains(20., 20.));
        assert!(contains(20., 0.5));
        assert!(contains(0.5, 20.));
        assert!(contains(20. + 14., 20. + 14.));
        assert!(!contains(20. + 15., 20. + 15.));
        assert!(!contains(1., 1.));
    }

    /// A 100 x 60 box at (10, 20), whose corners are quarter ellipses of different shapes; the
    /// bottom left one is square.
    fn elliptical_box() -> (Bounds<Pixels>, CornerRadii<Pixels>) {
        (
            Bounds::new(point(px(10.), px(20.)), size(px(100.), px(60.))),
            CornerRadii {
                x: Corners {
                    top_left: px(40.),
                    top_right: px(20.),
                    bottom_right: px(40.),
                    bottom_left: px(0.),
                },
                y: Corners {
                    top_left: px(20.),
                    top_right: px(40.),
                    bottom_right: px(10.),
                    bottom_left: px(0.),
                },
            },
        )
    }

    #[test]
    fn a_point_in_an_elliptical_corner_is_outside_the_rounded_rect() {
        let (bounds, radii) = elliptical_box();
        let inside = |x: f32, y: f32| point_in_rounded_rect(point(px(x), px(y)), bounds, radii);

        // Top left, an ellipse of 40 x 20 about (50, 40). (30, 20.5) is inside the circle of
        // radius 20 and outside the ellipse; (23, 27) is outside the circle of radius 40 and inside
        // the ellipse.
        assert!(!inside(11.5, 20.5));
        assert!(!inside(16., 24.));
        assert!(!inside(30., 20.5));
        assert!(inside(23., 27.));
        assert!(inside(50., 20.5), "straight edge past the arc's centre");
        assert!(inside(10.5, 40.), "straight edge past the arc's centre");
        // Top right, 20 x 40 about (90, 60).
        assert!(!inside(108., 24.));
        assert!(inside(100., 28.));
        // Bottom right, 40 x 10 about (70, 70).
        assert!(!inside(108., 78.));
        assert!(inside(95., 76.));
        // Bottom left is square.
        assert!(inside(10.5, 79.5));
    }

    #[test]
    fn a_zero_vertical_radius_hits_like_an_equal_one() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(40.), px(40.)));
        let stood_for = CornerRadii::all(px(15.));
        let explicit = CornerRadii {
            x: stood_for.x,
            y: stood_for.x,
        };
        for x in 0..40 {
            for y in 0..40 {
                let at = point(px(x as f32 + 0.5), px(y as f32 + 0.5));
                assert_eq!(
                    point_in_rounded_rect(at, bounds, stood_for),
                    point_in_rounded_rect(at, bounds, explicit),
                );
            }
        }
    }

    #[test]
    fn a_content_mask_with_elliptical_corners_contains_the_points_inside_the_ellipses() {
        let (bounds, radii) = elliptical_box();
        let mask = ContentMask::rounded(bounds, radii);
        assert!(mask.contains(&point(px(23.), px(27.))));
        assert!(!mask.contains(&point(px(30.), px(20.5))));
        assert!(!mask.contains(&point(px(108.), px(24.))));
        assert!(mask.contains(&point(px(100.), px(28.))));
        assert_eq!(mask.radii(), radii);
        // Scaling keeps the proportions of the corners.
        let scaled = mask.scale(2.);
        assert_eq!(scaled.corner_radii.top_left, ScaledPixels(80.));
        assert_eq!(scaled.corner_radii_y.top_left, ScaledPixels(40.));
        assert_eq!(scaled.corner_radii_y.top_right, ScaledPixels(80.));
    }

    #[test]
    fn a_content_mask_intersection_keeps_the_vertical_radius_of_a_corner() {
        let (bounds, radii) = elliptical_box();
        let mask = ContentMask::rounded(bounds, radii);
        // A rectangle covering the whole box shares every corner with it.
        let wide = ContentMask::rounded(
            Bounds::new(point(px(0.), px(0.)), size(px(200.), px(200.))),
            CornerRadii::default(),
        );
        assert_eq!(mask.intersect(&wide).radii(), radii);
        // A zero vertical radius is the horizontal one, also when the other mask has the larger.
        let circular = ContentMask::rounded(bounds, CornerRadii::from(Corners::all(px(10.))));
        let merged = mask.intersect(&circular).radii();
        assert_eq!(merged.x.top_left, px(40.));
        assert_eq!(merged.y.top_left, px(20.));
        assert_eq!(merged.y.top_right, px(40.));
        assert_eq!(merged.x.bottom_left, px(10.));
        assert_eq!(merged.y.bottom_left, px(10.));
    }

    #[test]
    fn corner_squares_follow_the_radii_the_shader_reads_when_they_do_not_fit() {
        // A 100 by 10 box with a top left radius of 12 and a bottom left one of 5. The shader reads
        // each radius as it is, within the quadrant of its corner: the top left corner is cut down
        // to the middle row of the box and the bottom left one is 5 by 5, where fitting the radii
        // would shrink both to 10/17 of themselves and leave this box out of the bottom left one.
        let mask = ContentMask::rounded(
            Bounds::new(point(px(0.), px(0.)), size(px(100.), px(10.))),
            CornerRadii::from(Corners {
                top_left: px(12.),
                top_right: px(0.),
                bottom_right: px(0.),
                bottom_left: px(5.),
            }),
        );
        let at = |x: f32, y: f32| Bounds::new(point(px(x), px(y)), size(px(1.), px(0.5)));
        assert!(!mask.is_clear_of_rounded_corners(at(4., 7.5)));
        assert!(!mask.is_clear_of_rounded_corners(at(4., 1.)));
        // Past the squares, and across from them on the square corners.
        assert!(mask.is_clear_of_rounded_corners(at(6., 7.5)));
        assert!(mask.is_clear_of_rounded_corners(at(95., 1.)));
        assert!(mask.is_clear_of_rounded_corners(at(95., 8.)));
    }

    #[test]
    fn a_hitbox_is_described_without_the_radii_of_a_mask_whose_corners_it_does_not_reach() {
        let rounded = mask(0., 0., 100., 100., (12., 12.));
        let hitbox = |x: f32, y: f32| Hitbox {
            id: HitboxId(0),
            bounds: Bounds::new(point(px(x), px(y)), size(px(40.), px(20.))),
            content_mask: rounded.clone(),
            behavior: HitboxBehavior::Normal,
            corner_radii: CornerRadii::default(),
            identity: None,
            parent: None,
            clip: None,
            exact_clips: None,
            unclipped: false,
            space: None,
            local_clip: None,
        };
        let rectangular = Hitbox { content_mask: ContentMask::from_bounds(rounded.bounds), ..hitbox(30., 40.) };
        assert_eq!(hitbox(30., 40.).describe(), rectangular.describe(), "clear of the corner squares");
        let at_the_corner = Hitbox { content_mask: ContentMask::from_bounds(rounded.bounds), ..hitbox(0., 0.) };
        assert_ne!(hitbox(0., 0.).describe(), at_the_corner.describe(), "a hitbox that reaches a corner keeps the radii");
    }

    fn mask(x: f32, y: f32, width: f32, height: f32, radius: (f32, f32)) -> ContentMask<Pixels> {
        ContentMask::rounded(
            Bounds::new(point(px(x), px(y)), size(px(width), px(height))),
            CornerRadii {
                x: Corners::all(px(radius.0)),
                y: Corners::all(px(radius.1)),
            },
        )
    }

    /// How many points of a quarter-pixel grid `intersect` gets wrong against being inside both.
    fn intersect_mismatches(a: &ContentMask<Pixels>, b: &ContentMask<Pixels>) -> usize {
        let both = a.intersect(b);
        let mut wrong = 0;
        for x in -240..640 {
            for y in -240..640 {
                let at = point(px(x as f32 * 0.25 + 0.125), px(y as f32 * 0.25 + 0.125));
                if both.contains(&at) != (a.contains(&at) && b.contains(&at)) {
                    wrong += 1;
                }
            }
        }
        wrong
    }

    /// Asserts the predicate against what `intersect` really does to the points, both ways.
    fn assert_exactness(a: &ContentMask<Pixels>, b: &ContentMask<Pixels>, exact: bool) {
        assert_eq!(a.intersection_is_exact(b), exact, "{a:?} with {b:?}");
        assert_eq!(b.intersection_is_exact(a), exact, "{b:?} with {a:?}");
        let wrong = intersect_mismatches(a, b);
        assert_eq!(wrong == 0, exact, "{wrong} points differ for {a:?} with {b:?}");
    }

    #[test]
    fn square_content_masks_always_intersect_exactly() {
        let a = mask(0., 0., 100., 100., (0., 0.));
        let b = mask(30., -20., 100., 60., (0., 0.));
        assert_exactness(&a, &b, true);
        let apart = mask(500., 500., 10., 10., (0., 0.));
        assert!(a.intersection_is_exact(&apart));
    }

    #[test]
    fn a_nested_content_mask_with_a_coinciding_corner_is_exact() {
        let parent = mask(0., 0., 100., 100., (20., 20.));
        // Flush with the parent's top-left corner, where the parent's larger radius wins.
        let child = mask(0., 0., 60., 60., (5., 5.));
        assert_exactness(&parent, &child, true);
        // The same mask twice.
        assert_exactness(&parent, &parent, true);
        // A square child over the whole parent.
        assert_exactness(&parent, &mask(0., 0., 100., 100., (0., 0.)), true);
    }

    #[test]
    fn a_child_edge_cutting_the_parents_arc_is_inexact() {
        let parent = mask(0., 0., 100., 100., (16., 16.));
        // The child's square corner at (4, 4) is in the corner the parent rounds away.
        assert_exactness(&parent, &mask(4., 4., 92., 92., (0., 0.)), false);
        // So is a rounded one inset by 2: its arc crosses the parent's.
        assert_exactness(&parent, &mask(2., 2., 96., 96., (8., 8.)), false);
        // A child larger than the parent whose edge slides through the parent's arc.
        assert_exactness(&parent, &mask(3., -50., 200., 200., (0., 0.)), false);
    }

    #[test]
    fn a_child_inset_past_the_parents_arc_is_exact() {
        let parent = mask(0., 0., 100., 100., (16., 16.));
        // (8, 8) is inside the quarter circle of radius 16.
        assert_exactness(&parent, &mask(8., 8., 84., 84., (0., 0.)), true);
        assert_exactness(&parent, &mask(8., 8., 84., 84., (6., 6.)), true);
        assert_exactness(&parent, &mask(20., 20., 60., 60., (10., 10.)), true);
        // Clear of the corner boxes, which end 16 from the parent's edges, to the pixel.
        assert_exactness(&parent, &mask(16., 16., 68., 68., (0., 0.)), true);
        // A hair into a corner box is not yet a cut: only the arc is.
        assert_exactness(&parent, &mask(15.5, 16., 69., 68., (0., 0.)), true);
        // The edge of the arc is on the line: a child flush with where the arc starts.
        assert_exactness(&parent, &mask(0., 16., 100., 68., (0., 0.)), true);
    }

    #[test]
    fn mixed_elliptical_radii_at_a_shared_corner_are_inexact() {
        let wide = mask(0., 0., 100., 100., (20., 5.));
        let tall = mask(0., 0., 100., 100., (5., 20.));
        assert_exactness(&wide, &tall, false);
        // One larger on both axes is exact.
        let circle = mask(0., 0., 100., 100., (20., 20.));
        assert_exactness(&wide, &circle, true);
        assert_exactness(&tall, &circle, true);
    }

    #[test]
    fn a_corner_that_neither_mask_has_is_exact_only_inside_both() {
        let parent = mask(0., 0., 100., 100., (20., 20.));
        // The child's left edge is the parent's and its top edge is 10 down: the corner at
        // (0, 10) is not the parent's and not the child's, and it lies in the rounded-away part.
        let low = mask(-50., 10., 100., 100., (0., 0.));
        assert_exactness(&parent, &low, false);
        // Lower down the same corner is on the parent's straight edge.
        let lower = mask(-50., 30., 100., 100., (0., 0.));
        assert_exactness(&parent, &lower, true);
    }

    /// What a scene of text, lines, images and boxes painted at a spot is, with every
    /// position moved back by `delta`, for comparing it with the same scene painted elsewhere.
    fn scene_moved_back(scene: &crate::Scene, delta: Point<ScaledPixels>) -> Vec<String> {
        fn back(bounds: &mut Bounds<ScaledPixels>, delta: Point<ScaledPixels>) {
            bounds.origin = bounds.origin - delta;
        }
        let mut lines = Vec::new();
        for quad in &scene.quads {
            let mut quad = quad.clone();
            back(&mut quad.bounds, delta);
            back(&mut quad.content_mask.bounds, delta);
            lines.push(format!("{quad:?}"));
        }
        for underline in &scene.underlines {
            let mut underline = *underline;
            back(&mut underline.bounds, delta);
            back(&mut underline.content_mask.bounds, delta);
            lines.push(format!("{underline:?}"));
        }
        for sprite in &scene.monochrome_sprites {
            let mut sprite = sprite.clone();
            back(&mut sprite.bounds, delta);
            back(&mut sprite.content_mask.bounds, delta);
            lines.push(format!("{sprite:?}"));
        }
        for sprite in &scene.polychrome_sprites {
            let mut sprite = sprite.clone();
            back(&mut sprite.bounds, delta);
            back(&mut sprite.content_mask.bounds, delta);
            lines.push(format!("{sprite:?}"));
        }
        lines
    }

    struct SceneAt {
        origin: Rc<Cell<Point<Pixels>>>,
        scale_factor: f32,
    }

    impl Render for SceneAt {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            const SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="7"><rect width="9" height="7"/></svg>"#;
            let origin = self.origin.clone();
            let scale_factor = self.scale_factor;
            canvas(
                |_, _, _| {},
                move |_, _, window, cx| {
                    // The test platform's window is always at 2; a draw puts that back.
                    window.set_scale_factor(scale_factor);
                    let origin = origin.get();
                    let mask = ContentMask {
                        bounds: Bounds::new(
                            origin + point(px(-3.5), px(-1.25)),
                            size(px(400.), px(300.)),
                        ),
                        ..Default::default()
                    };
                    // A shifted scene leaves the window, and what the window's own mask does not
                    // contain is not painted at all.
                    window.content_mask_stack.push(ContentMask {
                        bounds: Bounds::new(
                            point(px(-8192.), px(-8192.)),
                            size(px(16384.), px(16384.)),
                        ),
                        ..Default::default()
                    });
                    window.with_content_mask(Some(mask), |window| {
                        for column in 0..40 {
                            for row in 0..6 {
                                let at = origin
                                    + point(
                                        px(column as f32 * 0.3125 + 0.0625),
                                        px(12. + row as f32 * 18.1875),
                                    );
                                let glyph_font = FontId(0);
                                window
                                    .paint_glyph(at, glyph_font, GlyphId(1), px(16.), crate::black(), crate::FontSmoothing::Auto)
                                    .unwrap();
                                window
                                    .paint_emoji(
                                        at + point(px(0.), px(9.5)),
                                        glyph_font,
                                        GlyphId(2),
                                        px(16.),
                                    )
                                    .unwrap();
                                window.paint_underline(
                                    at + point(px(0.25), px(3.)),
                                    px(7.5 + column as f32 * 0.125),
                                    &UnderlineStyle {
                                        thickness: px(1.),
                                        color: Some(crate::red()),
                                        ..Default::default()
                                    },
                                );
                                window
                                    .paint_svg(
                                        Bounds::new(
                                            at + point(px(1.5), px(-8.)),
                                            size(px(9.), px(7.0625 + row as f32 * 0.25)),
                                        ),
                                        "tick.svg".into(),
                                        Some(SVG),
                                        crate::TransformationMatrix::unit(),
                                        crate::blue(),
                                        cx,
                                    )
                                    .unwrap();
                                window.paint_quad(crate::quad(
                                    Bounds::new(
                                        at + point(px(-0.5), px(-9.5)),
                                        size(
                                            px(5.5 + column as f32 * 0.0625),
                                            px(4.5 + row as f32 * 0.125),
                                        ),
                                    ),
                                    px(2.),
                                    crate::green(),
                                    px(1.),
                                    crate::black(),
                                    crate::BorderStyle::Solid,
                                ));
                            }
                        }
                    });
                    window.content_mask_stack.pop();
                },
            )
            .size_full()
        }
    }

    /// A whole number of device pixels along is a whole number of device pixels along for
    /// everything painted: rounding to the pixel, the subpixel variant of a glyph, the pixel an
    /// emoji or an image sits in. Retained subtrees rely on it to be replayed shifted.
    #[test]
    fn painting_shifted_by_whole_device_pixels_gives_the_primitives_shifted() {
        use crate::{RasterizingTextSystem, TestApp};
        use std::sync::Arc;

        let device_shifts = [
            (-613, 40),
            (-64, -64),
            (-37, 3),
            (-5, -100),
            (-1, 257),
            (1, -1),
            (2, 8),
            (3, -37),
            (8, 21),
            (21, -5),
            (100, 2),
            (257, -613),
        ];
        let origins = [
            point(px(0.), px(0.)),
            point(px(5.5), px(3.25)),
            point(px(-4.75), px(11.125)),
            point(px(-30.), px(-26.5)),
        ];
        for scale_factor in [1., 2.] {
            let origin = Rc::new(Cell::new(point(px(0.), px(0.))));
            let mut app = TestApp::with_text_system(Arc::new(RasterizingTextSystem::new()));
            let mut window = app.open_window({
                let origin = origin.clone();
                move |_, _| SceneAt {
                    origin,
                    scale_factor,
                }
            });
            let paint_at = |window: &mut crate::TestAppWindow<SceneAt>,
                            at: Point<Pixels>,
                            moved_back_by: Point<ScaledPixels>| {
                origin.set(at);
                window.update(|_, _, cx| cx.notify());
                window.draw();
                window.update(|_, window, _| {
                    let scene = &window.rendered_frame.scene;
                    assert!(!scene.quads.is_empty() && !scene.underlines.is_empty());
                    assert!(scene.monochrome_sprites.len() >= 2 * 40 * 6);
                    assert!(!scene.polychrome_sprites.is_empty());
                    scene_moved_back(scene, moved_back_by)
                })
            };
            for base in origins {
                let reference = paint_at(&mut window, base, point(ScaledPixels(0.), ScaledPixels(0.)));
                for (shift_x, shift_y) in device_shifts {
                    let shifted_to = base
                        + point(
                            px(shift_x as f32 / scale_factor),
                            px(shift_y as f32 / scale_factor),
                        );
                    let moved_back = paint_at(
                        &mut window,
                        shifted_to,
                        point(ScaledPixels(shift_x as f32), ScaledPixels(shift_y as f32)),
                    );
                    assert_eq!(moved_back.len(), reference.len());
                    for (index, (moved, expected)) in moved_back.iter().zip(&reference).enumerate()
                    {
                        assert_eq!(
                            moved, expected,
                            "primitive {index}, scale {scale_factor}, from {base:?} by ({shift_x}, {shift_y}) device pixels"
                        );
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn cached_view_follows_inherited_opacity(cx: &mut TestAppContext) {
        struct Child {
            renders: usize,
        }

        impl Render for Child {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders += 1;
                div().size_full().bg(crate::rgb(0xff0000))
            }
        }

        struct Root {
            opacity: f32,
            width: Pixels,
            child: crate::Entity<Child>,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .w(self.width)
                    .h(px(200.))
                    .opacity(self.opacity)
                    .hover(|style| style.opacity(1.))
                    .child(
                        self.child
                            .clone()
                            .cached(crate::StyleRefinement::default().size(px(100.))),
                    )
            }
        }

        /// Updates the root, draws until no more frames are requested, and returns how many
        /// quads the child painted and how many times it has rendered.
        fn update_and_draw(
            window: crate::WindowHandle<Root>,
            child: &crate::Entity<Child>,
            cx: &mut TestAppContext,
            update: impl FnOnce(&mut Root, &mut Window, &mut Context<Root>),
        ) -> (usize, usize) {
            window
                .update(cx, |root, window, cx| {
                    update(root, window, cx);
                    cx.notify();
                })
                .expect("update root");
            for _ in 0..3 {
                let (quads, renders, requested_frames) = cx
                    .update_window(window.into(), |_, window, cx| {
                        window.draw(cx).clear(cx);
                        (
                            window.rendered_frame.scene.quads.len(),
                            child.read(cx).renders,
                            window.simulate_next_frame(cx),
                        )
                    })
                    .expect("draw window");
                if requested_frames == 0 {
                    return (quads, renders);
                }
            }
            panic!("cached child kept requesting frames");
        }

        let child = cx.new(|_| Child { renders: 0 });
        let window = cx.add_window(|_, _| Root {
            opacity: 1.,
            width: px(200.),
            child: child.clone(),
        });
        let outside = point(px(500.), px(500.));
        let inside = point(px(50.), px(50.));
        let beside = point(px(250.), px(50.));

        // Fading the wrapper out hides the child and fading it in shows it again, from the
        // child's cache or not; unchanged opacity reuses the cache.
        let move_outside = |_: &mut Root, window: &mut Window, cx: &mut Context<Root>| {
            window.simulate_mouse_move(outside, cx)
        };
        assert_eq!(update_and_draw(window, &child, cx, move_outside), (1, 1));
        assert_eq!(update_and_draw(window, &child, cx, |_, _, _| {}), (1, 1));
        let fade_out = |root: &mut Root, _: &mut Window, _: &mut Context<Root>| root.opacity = 0.;
        assert_eq!(update_and_draw(window, &child, cx, fade_out), (0, 2));
        assert_eq!(update_and_draw(window, &child, cx, |_, _, _| {}), (0, 2));
        let fade_in = |root: &mut Root, _: &mut Window, _: &mut Context<Root>| root.opacity = 1.;
        assert_eq!(update_and_draw(window, &child, cx, fade_in), (1, 3));

        // The hover style shows the child when the mouse enters and hides it when it leaves.
        assert_eq!(update_and_draw(window, &child, cx, fade_out), (0, 4));
        let move_inside = |_: &mut Root, window: &mut Window, cx: &mut Context<Root>| {
            window.simulate_mouse_move(inside, cx)
        };
        assert_eq!(update_and_draw(window, &child, cx, move_inside).0, 1);
        let move_beside = |_: &mut Root, window: &mut Window, cx: &mut Context<Root>| {
            window.simulate_mouse_move(beside, cx)
        };
        assert_eq!(update_and_draw(window, &child, cx, move_beside).0, 0);

        // Widening the wrapper puts it under a still mouse, so only paint's hit test sees
        // the hover.
        let widen = |root: &mut Root, _: &mut Window, _: &mut Context<Root>| root.width = px(300.);
        assert_eq!(update_and_draw(window, &child, cx, widen).0, 1);
    }

    #[gpui::test]
    fn test_drag_cursor_applies_before_next_paint(cx: &mut TestAppContext) {
        struct ResizeHandle;

        impl Render for ResizeHandle {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().cursor_text().child(
                    div()
                        .id("resize-handle")
                        .w(px(4.))
                        .h_full()
                        .cursor_col_resize()
                        .on_drag((), |_, _, _, cx| cx.new(|_| Empty)),
                )
            }
        }

        let window = cx.add_window(|_, _| ResizeHandle);
        let handle_position = point(px(1.), px(10.));
        let drag_position = point(px(20.), px(10.));
        let cursor_observer = cx.clone();

        let update_result = cx.update_window(window.into(), |_, window, cx| {
            window.hovered.set(true);
            window.active.set(true);
            window.draw(cx).clear(cx);
            window.dispatch_event(
                MouseMoveEvent {
                    position: handle_position,
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseDownEvent {
                    position: handle_position,
                    button: MouseButton::Left,
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseMoveEvent {
                    position: drag_position,
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
            // Asserted here because leaving this update flushes effects, which paints a frame.
            assert_eq!(cursor_observer.active_cursor(), CursorStyle::ResizeColumn);

            window.draw(cx).clear(cx);
            window.dispatch_event(
                MouseUpEvent {
                    position: drag_position,
                    button: MouseButton::Left,
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx).clear(cx);
        });
        assert!(
            update_result.is_ok(),
            "failed to run drag: {update_result:?}"
        );
        assert_eq!(cursor_observer.active_cursor(), CursorStyle::IBeam);
    }
}
