//! Scroll-only frames, slice 1: the bookkeeping and a classifier, no change to a pixel.
//!
//! Every wheel event over a virtual list draws a whole frame, though the only thing that changed
//! is where the rows are. A frame that could instead move the rows of the frame shown by the
//! scroll has to know, before it builds anything, that this is the case. This module records what
//! such a move needs and decides, for the first draw after a list scrolled, whether the frame
//! would have been a pure translate of the rows. It counts the first reason it would not, and
//! draws the frame whole whatever it finds.
//!
//! **Runs.** For each relocatable retained root painted inside a list (its rows, see
//! [`crate::Retained::relocatable`]) the frame keeps a [`ScrollRun`]: the root, its row, the
//! hitboxes and scene operations it left in the frame, how far from its recording it was put, and
//! the content mask around it. The hooks are in `Retained::prepaint` and `paint`, and a list notes
//! itself and its rows (`scroll_patch_*`). A list also keeps a [`ListFrame`]: the rows it built, how
//! far it was scrolled and the viewport.
//!
//! **Classifier.** [`Window::draw`] asks it after a list scroll ([`Window::note_list_scrolled`]),
//! before anything of the new frame is built. The list that moved, how far the rows move (the
//! difference of the scroll positions rounded to a device pixel, as the list places its rows) and
//! the runs of the frame shown are enough to ask each of the checks that a translate depends on.
//! The first that fails is the reason; see [`ScrollPatchReason`]. A frame that passes all of them
//! is predicted, and when it is drawn whole all the same the frame that is then built is compared
//! with the prediction ([`ScrollPatchCounters::mispredicted`]).
//!
//! **Translate.** The rows are put where a replay of their recordings at the new position puts
//! them, not where the frame shown moved by the offset puts them: the operations and hitboxes of
//! each row are made again from its recording (cut by the content mask around it, as a replay
//! cuts them), written over the ones it has in the frame, and the scene is made again from the
//! log. Everything is worked out before anything is written, and a row that cannot be put so
//! declines the whole translate ([`ScrollApplyDecline`]) and the frame is drawn whole.
//!
//! **Rows that leave and come in.** A scroll that changes which rows show is a translate as well, when every
//! row that comes in has a size the list measured. The rows that leave are taken out of the frame (their part of
//! it, which is more than their recordings: [`crate::elements::RowEntry`] notes where each row's part is, and
//! every splice of the frame moves those places). The rows that come in are built as the list builds them
//! (its own builder, kept for the purpose, called with the window around the list restored), laid out as roots
//! of their own at the width the list gives its rows, prepainted where the new position puts each, and painted,
//! in a frame of scratch; what that left is put in the frame at the head or the tail of the rows, as the
//! frame built whole has it, with the recording each made and a run. A row of another height than the list
//! measured, one that does what a recording cannot repeat and a frame that does not hold what a row recorded
//! where it recorded it decline the translate.
//!
//! **The accessibility tree.** With a screen reader connected a translate edits the tree the frame shown sent
//! (`window/a11y/scroll.rs`): the nodes of the rows that stay are put where a replay puts them, those of the rows
//! that leave are cut out, and those of the rows that come in (recorded in the scratch frame, which has a tree
//! builder of its own for the purpose) are put in, and the platform is told of what changed. A tree that cannot
//! be edited so declines the translate ([`ScrollApplyDecline::A11y`]).
//!
//! **Thumbs.** A list's overlay scrollbar paints a thumb that a scroll moves, so the owner notes
//! each bar it paints for a list ([`Window::paint_scroll_thumb`]): the quad it painted, as the one
//! operation it left in the frame, and two closures. Before the frame is built the first says,
//! for the new position, where the thumb goes or why it cannot go there (the bar would show where
//! it did not, fade a step, thicken, or lie elsewhere: [`ScrollThumbMiss`], counted as the causes
//! of [`ScrollPatchReason::Thumb`]). When the rows are moved the quad is made again at the new
//! bounds the way the owner would paint it (snapped to the device pixel, placed by the offset the
//! painted one had) and written over the operation, and the second tells the owner the bar moved.
//! The hitbox of the bar is its track, which a scroll does not move.
//!
//! **A thumb that fades with no scroll.** A bar that only changes the alpha of its thumb (the end of its
//! hold, a step of its fade) paints a frame of its own, though the rows have not moved, and a frame
//! built whole after a translate puts the rows from recordings made where they were: the rows are
//! relocated, and a patch of one is declined. The owner says, for each bar it noted, what the thumb is
//! painted as now ([`ScrollThumbRepainter`]), [`Window::plan_scroll_thumb_repaints`] asks every bar before
//! anything is written, and [`Window::repaint_scroll_thumbs`] writes the new color over the operation of
//! the thumb in the frame shown, in place when the scene allows. Nothing else of the frame is touched.

use super::*;
use super::patch::Surroundings;
use super::patch_splice::{EntryPoint, HITBOXES, LiftedAgain, OPERATIONS, RowPart, Splice};
use super::a11y::{A11yFate, A11yRowEdit, A11yRowParts, A11yScrollEdit};
use super::retained::Effects;
use crate::elements::{ListFrame, ReplayHook, RetainedState, ScrollMiss, ScrollSource};
use crate::scene::{Extent, PaintOperation, RecordedReach, ReplayClip, TranslatedOperations};
use crate::scroll_routing::ScrollerId;
pub(crate) use crate::taffy::ScrollerPlace;
use crate::{DefiniteLength, ListState};
use rebuild::RunAgain;
use shift::ShiftPlan;
use std::cell::OnceCell;

mod div;
mod rebuild;
mod shift;

pub(crate) use div::{DivFrame, DivScroll};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use div::RUN_CAPTURES;
use div::move_with_the_content;
pub use div::{ScrollTranslated, ScrollTranslation};

/// Why a frame drawn after a list scroll is not a pure translate of the frame shown, the first of
/// them, in the order the checks run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScrollPatchReason {
    /// Something other than the scroll changed since the frame shown: a commit of the tree, a view
    /// notified besides the list's, a refresh. The owner says it (see
    /// [`Window::set_scroll_patch_gate`]) or the window does.
    Edited,
    /// The rows the new position shows cannot be had from the frame shown by moving some, taking some
    /// out and building the ones that come in: a row has no measured size, or none of the rows stays.
    /// [`ScrollPatchCause`] says which.
    Membership,
    /// The pointer moved since the frame shown. A pointer that did not move is not a reason
    /// whatever the rows come to be under it: the hover under a still pointer is the owner's to
    /// follow once the scroll ends, as a browser's is.
    Hover,
    /// A row's recording cannot be put there: what it reads of its surroundings differs in more
    /// than where it is (a scale factor that is not a power of two, an exact clip, a rounded clip
    /// around).
    Place,
    /// A row's recording does not cover the part of it that shows there.
    Region,
    /// A rounded clip in a row meets the clip around it differently there.
    Clip,
    /// The focus is in a row the list builds for it alone.
    Focus,
    /// The frame shown has no accessibility tree for a translate to edit: it was built with none and a
    /// screen reader is connected now, or the other way round. Or a `div` scroller's frame is drawn while a
    /// tree is built, which has no rows to say what its offset moves.
    A11y,
    /// A smooth scroll or a scrollbar fade has frames of its own to run.
    ScrollAnimation,
    /// Something that follows the clock has a frame to draw: a tick was requested for this draw
    /// ([`Window::request_tick`]: a transition, a keyframe animation, a motion value, a caret, a
    /// hover paint) or the owner says its last frame asked for another (see
    /// [`Window::set_scroll_patch_gate`]). A translate builds nothing, so the tick would be taken
    /// and nothing would ask for the next one.
    Clock,
    /// The thumb of a bar cannot be put where the scroll puts it: the owner says it for a bar of
    /// a list it painted no thumb for or whose bar it cannot place (see
    /// [`Window::paint_scroll_thumb`]), or for any other bar it cannot predict. Which of the two
    /// is in [`ScrollPatchCause`].
    Thumb,
    /// A row of the frame shown has no recording that can be put elsewhere: it is not a
    /// relocatable root, or one that was built late or could not be recorded.
    NotRelocatable,
    /// The frame shown has no lists, more than one list moved, the list is settling its position,
    /// the window was resized, or the owner has no whole frame to translate.
    Other,
}

impl ScrollPatchReason {
    /// Every reason, in the order the checks run.
    pub const ALL: [ScrollPatchReason; 13] = [
        ScrollPatchReason::Edited,
        ScrollPatchReason::Membership,
        ScrollPatchReason::Hover,
        ScrollPatchReason::Place,
        ScrollPatchReason::Region,
        ScrollPatchReason::Clip,
        ScrollPatchReason::Focus,
        ScrollPatchReason::A11y,
        ScrollPatchReason::ScrollAnimation,
        ScrollPatchReason::Clock,
        ScrollPatchReason::Thumb,
        ScrollPatchReason::NotRelocatable,
        ScrollPatchReason::Other,
    ];

    fn index(self) -> usize {
        self as usize
    }
}

/// What lies behind a [`ScrollPatchReason`] that more than one thing can cause, counted in
/// [`ScrollPatchCounters::held_cause`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScrollPatchCause {
    /// [`ScrollPatchReason::NotRelocatable`]: a row of the frame shown is not a root of its own, or
    /// holds several (the number of runs is not the number of rows).
    NoRun,
    /// [`ScrollPatchReason::NotRelocatable`]: a root has no recording.
    NoRecording,
    /// [`ScrollPatchReason::NotRelocatable`]: a root has a recording that cannot be put elsewhere.
    Unmovable,
    /// [`ScrollPatchReason::Region`]: the region of a root leaves the top of the content mask around
    /// it uncovered once it is moved: it moved down further than the overscan.
    RegionTop,
    /// [`ScrollPatchReason::Region`]: the same at the bottom: it moved up further than the overscan.
    RegionBottom,
    /// [`ScrollPatchReason::Region`]: the same at a side.
    RegionSide,
    /// [`ScrollPatchReason::Thumb`]: the thumb would not be the size the frame shown painted, or
    /// the bar would end or begin to be painted.
    ThumbSize,
    /// [`ScrollPatchReason::Thumb`]: the bar would be painted at another alpha, a fade step.
    ThumbAlpha,
    /// [`ScrollPatchReason::Thumb`]: the bar is not painted in the frame shown and the scroll
    /// would show it.
    ThumbAppear,
    /// [`ScrollPatchReason::Thumb`]: the track of the bar is not the one the frame shown painted,
    /// or the thumb it painted cannot be moved in place (it was painted under a transform, or
    /// inside the recording of a row).
    ThumbTrack,
    /// [`ScrollPatchReason::Membership`]: the list is settling its position (a pending adjustment or
    /// following its tail), or does not fill its viewport at the new one.
    Settles,
    /// [`ScrollPatchReason::Membership`]: a row that shows at the new position has no measured size,
    /// so that a layout would measure it.
    Unmeasured,
    /// [`ScrollPatchReason::Membership`]: a row in the overdraw has no measured size: a layout would
    /// measure it, which builds nothing to show but moves the extent of the list.
    UnmeasuredOverdraw,
    /// [`ScrollPatchReason::Membership`]: none of the rows of the frame shown shows at the new position.
    Disjoint,
    /// [`ScrollPatchReason::Membership`]: rows come in and the list did not note how it builds them
    /// (the window around it could not be restored).
    NoBuilder,
    /// [`ScrollPatchReason::NotRelocatable`]: a child of a `div` scroller that was culled would not be at the new
    /// position, so it has to be built.
    Entered,
    /// [`ScrollPatchReason::NotRelocatable`]: a `div` scroller's content holds something no root holds that is not a
    /// hitbox that moves with it: an operation, or a hitbox with a clip of its own.
    Unrooted,
    /// [`ScrollPatchReason::NotRelocatable`]: a list or another scroller is inside the `div` scroller.
    Nested,
    /// [`ScrollPatchReason::NotRelocatable`]: the `div` scroller paints its children in a stacking context or in an
    /// order of its own, or holds a sticky or escaping box, which a scroll does not move as the rest.
    Layered,
}

impl ScrollPatchCause {
    /// Every cause.
    pub const ALL: [ScrollPatchCause; 19] = [
        ScrollPatchCause::NoRun,
        ScrollPatchCause::NoRecording,
        ScrollPatchCause::Unmovable,
        ScrollPatchCause::RegionTop,
        ScrollPatchCause::RegionBottom,
        ScrollPatchCause::RegionSide,
        ScrollPatchCause::ThumbSize,
        ScrollPatchCause::ThumbAlpha,
        ScrollPatchCause::ThumbAppear,
        ScrollPatchCause::ThumbTrack,
        ScrollPatchCause::Settles,
        ScrollPatchCause::Unmeasured,
        ScrollPatchCause::UnmeasuredOverdraw,
        ScrollPatchCause::Disjoint,
        ScrollPatchCause::NoBuilder,
        ScrollPatchCause::Entered,
        ScrollPatchCause::Unrooted,
        ScrollPatchCause::Nested,
        ScrollPatchCause::Layered,
    ];

    /// The reason it is a cause of.
    pub fn reason(self) -> ScrollPatchReason {
        match self {
            ScrollPatchCause::NoRun
            | ScrollPatchCause::NoRecording
            | ScrollPatchCause::Unmovable
            | ScrollPatchCause::Entered
            | ScrollPatchCause::Unrooted
            | ScrollPatchCause::Nested
            | ScrollPatchCause::Layered => ScrollPatchReason::NotRelocatable,
            ScrollPatchCause::RegionTop | ScrollPatchCause::RegionBottom | ScrollPatchCause::RegionSide => {
                ScrollPatchReason::Region
            }
            ScrollPatchCause::ThumbSize
            | ScrollPatchCause::ThumbAlpha
            | ScrollPatchCause::ThumbAppear
            | ScrollPatchCause::ThumbTrack => ScrollPatchReason::Thumb,
            ScrollPatchCause::Settles
            | ScrollPatchCause::Unmeasured
            | ScrollPatchCause::UnmeasuredOverdraw
            | ScrollPatchCause::Disjoint
            | ScrollPatchCause::NoBuilder => ScrollPatchReason::Membership,
        }
    }

    /// The name of the cause under its reason.
    pub fn name(self) -> &'static str {
        match self {
            ScrollPatchCause::NoRun => "noRun",
            ScrollPatchCause::NoRecording => "noRecording",
            ScrollPatchCause::Unmovable => "unmovable",
            ScrollPatchCause::RegionTop => "top",
            ScrollPatchCause::RegionBottom => "bottom",
            ScrollPatchCause::RegionSide => "side",
            ScrollPatchCause::ThumbSize => "size",
            ScrollPatchCause::ThumbAlpha => "alpha",
            ScrollPatchCause::ThumbAppear => "appear",
            ScrollPatchCause::ThumbTrack => "track",
            ScrollPatchCause::Settles => "settles",
            ScrollPatchCause::Unmeasured => "unmeasured",
            ScrollPatchCause::UnmeasuredOverdraw => "unmeasuredOverdraw",
            ScrollPatchCause::Disjoint => "disjoint",
            ScrollPatchCause::NoBuilder => "noBuilder",
            ScrollPatchCause::Entered => "entered",
            ScrollPatchCause::Unrooted => "unrooted",
            ScrollPatchCause::Nested => "nested",
            ScrollPatchCause::Layered => "layered",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Why a frame the classifier called a translate was drawn whole all the same: something a row
/// needs to be put elsewhere was not as the frame shown left it. Found before anything is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScrollApplyDecline {
    /// A row has no recording to make its operations and hitboxes from: its state is gone, or it
    /// hands elements to a stacking context.
    Recording,
    /// The scene operations a row left in the frame shown are not as many as it recorded, which a
    /// hidden row is: they cannot be written over by the recording's.
    Operations,
    /// The hitboxes a row left in the frame shown are not the ones it recorded.
    Hitboxes,
    /// The runs of the list are not what the classifier saw, or there is nothing to translate.
    Runs,
    /// The operation a thumb painted in the frame shown is not the quad it noted.
    Thumb,
    /// The window is in a state a frame is not swapped in: it only lays out, measures, or an
    /// input is being dispatched. Or the owner of a scroller cannot be told of the move now.
    Window,
    /// A row that comes in was built and is not a relocatable root with a recording and a run, or a row
    /// that leaves has none to take out.
    Row,
    /// A row that comes in has another size than the list measured it at: the rows after it are put
    /// elsewhere, as only a layout does.
    Height,
    /// What a row that comes in did cannot be repeated by a recording: it asked for a frame, scrolled
    /// something into view, deferred a draw or reported what it laid out to its owner ahead of paint.
    Effects,
    /// The frame shown does not hold what a row recorded where it recorded it (a stacking context moved
    /// it), or the rows to take out do not follow one another.
    Splice,
    /// The accessibility tree is built and cannot be edited to what the translate makes: a row has no nodes
    /// recorded for it, the tree the frame shown sent is not what the rows say it is, a row that leaves or
    /// comes in holds the focus or has an author id that a relation names, a row that comes in names a
    /// relation or asks to be the active descendant of a focus around the rows, or the tree has an active
    /// descendant already (see `window/a11y/scroll.rs`).
    A11y,
}

impl ScrollApplyDecline {
    /// Every reason.
    pub const ALL: [ScrollApplyDecline; 11] = [
        ScrollApplyDecline::Recording,
        ScrollApplyDecline::Operations,
        ScrollApplyDecline::Hitboxes,
        ScrollApplyDecline::Runs,
        ScrollApplyDecline::Thumb,
        ScrollApplyDecline::Window,
        ScrollApplyDecline::Row,
        ScrollApplyDecline::Height,
        ScrollApplyDecline::Effects,
        ScrollApplyDecline::Splice,
        ScrollApplyDecline::A11y,
    ];

    fn index(self) -> usize {
        self as usize
    }
}

/// How the frames drawn after a list scroll were drawn by translating the rows of the frame shown
/// or would have been, since the window was made.
#[derive(Clone, Debug, Default)]
pub struct ScrollPatchCounters {
    /// Frames drawn after a list scroll that were classified.
    pub frames: u64,
    /// Of those, frames that would have been a pure translate.
    pub eligible: u64,
    /// Of the eligible ones, frames whose build was not what the prediction said: a row built
    /// where a recording was to be put, a delta other than the translate, other rows.
    pub mispredicted: u64,
    /// Of the frames not eligible, those that only the pointer having moved stops: they would be
    /// eligible with the pointer where the frame shown had it.
    pub hover_only: u64,
    /// Of the eligible ones, frames drawn by moving the rows of the frame shown.
    pub patched: u64,
    /// Of those, the frames that a patch drawn in the same draw (the roots a tick repainted, see
    /// [`Window::repaint_in_place`]) came first: the rows were moved from the frame the patch left.
    pub composed: u64,
    /// Of those, the frames that built rows that came in or took out rows that left.
    pub membership_frames: u64,
    /// The rows those frames built: the ones that came in, and the ones that stayed and were built again
    /// because their recording no longer fits the list's clip.
    pub rows_built: u64,
    /// Of those, the rows that stayed.
    pub rows_rebuilt: u64,
    /// The rows those frames took out of the frame because they left.
    pub rows_removed: u64,
    /// The roots of a `div` scroller that those frames built again where they were (see [`Window::set_scroll_patch_builder`]): a culled
    /// one that the scroll put into reach, a sticky one that is stuck to the scrollport or pushed out by its parent where the scroll
    /// puts it, and one whose recording ran out of the region it was made for or whose clip was not the one it was recorded under
    /// (`runs_uncovered`). Not counted in `rows_built`.
    pub runs_rebuilt: u64,
    /// Of those, the roots whose recording ran out of the region it was made for or whose clip was not the one it was recorded under,
    /// where culling would keep them: the others came into reach out of culling.
    pub runs_uncovered: u64,
    /// The roots whose recording does not cover where the scroll put them and that stayed clear of the clip, which the frames moved as
    /// they were and did not build.
    pub runs_apart: u64,
    /// The roots those frames found clipped away where they were and where they went, and the operations of theirs that
    /// the scene did not replay in the frame (they stay in the log).
    pub roots_unpainted: u64,
    pub operations_unplayed: u64,
    /// The presentations whose damage carried a shift (see [`crate::FrameDamage`]), not the copies made: a platform
    /// may draw such a frame whole (a window that is not opaque, a composed window, a target that is not valid, a
    /// shift that does not fit the target).
    pub shifted: u64,
    apply_declines: [u64; ScrollApplyDecline::ALL.len()],
    reasons: [u64; ScrollPatchReason::ALL.len()],
    held: [u64; ScrollPatchReason::ALL.len()],
    held_causes: [u64; ScrollPatchCause::ALL.len()],
}

impl ScrollPatchCounters {
    /// How many frames were not a pure translate, first for this reason.
    pub fn reasons(&self, reason: ScrollPatchReason) -> u64 {
        self.reasons[reason.index()]
    }

    /// How many frames this reason held for, first or not, eligible ones included for a reason that
    /// does not block ([`ScrollPatchReason::blocks`]).
    pub fn held(&self, reason: ScrollPatchReason) -> u64 {
        self.held[reason.index()]
    }

    /// How many frames this cause held for: a row of the frame had it, whether or not the reason
    /// was the first.
    pub fn held_cause(&self, cause: ScrollPatchCause) -> u64 {
        self.held_causes[cause.index()]
    }

    /// How many eligible frames were drawn whole because the translate declined for this reason.
    pub fn apply_declines(&self, reason: ScrollApplyDecline) -> u64 {
        self.apply_declines[reason.index()]
    }
}

/// What a splice of rows does to the places of the rows of a list: the `removed` places from `from` are
/// dropped, and `added` (as they are once the splice is made) put there, among those that the splice
/// moved. Each is where a row's part of the prepaint and of the paint begins.
pub(super) struct PlaceEdit {
    pub(super) list: ScrollerId,
    pub(super) from: usize,
    pub(super) removed: usize,
    pub(super) added: Vec<([usize; FIELDS], [usize; FIELDS])>,
}

/// What a splice of rows does to the runs of the frame, which are in the order of the frame: the `removed`
/// runs from `from` are taken out, and `added` (as they are in the frame once it is spliced) put there.
pub(super) struct RunEdit {
    pub(super) from: usize,
    pub(super) removed: usize,
    pub(super) added: Vec<ScrollRun>,
    /// The roots that are taken out are children of a `div` scroller, whose runs are not in the order of the frame's vectors
    /// (a stacking context paints what it lifts where it paints it): the ranges the frame's other runs and scrollers keep
    /// move by where they are, and not by the runs' place among the runs.
    pub(super) by_position: bool,
}

impl RunEdit {
    /// The runs that come in were made for the operations of the frame as they were planned, and `by` operations were put in the flow before
    /// them since.
    pub(super) fn move_painted_ops(&mut self, by: isize) {
        for run in &mut self.added {
            run.ops = shifted(&run.ops, by);
        }
    }
}

/// A retained root painted inside a list.
pub(super) struct ScrollRun {
    list: ScrollerId,
    /// The row of the list the root is.
    row: usize,
    id: GlobalElementId,
    /// Where its hitboxes and its scene operations are in the frame.
    hitboxes: Range<usize>,
    ops: Range<usize>,
    /// The ids of its hitboxes, for a root in a `div` scroller: a root that is lifted into a stacking context has its
    /// hitboxes taken out of where `hitboxes` was noted, and the context puts them elsewhere.
    hitbox_ids: Vec<HitboxId>,
    /// The root is lifted into a stacking context: its hitboxes are where the context put them and its recording's
    /// place among the hitboxes is where it was prepainted, so what takes the root out of the frame finds them by id.
    lifted: bool,
    /// The z-index the context orders the lifted root by.
    lift_z: Option<i32>,
    /// Where the root of a `div` scroller that is lifted was prepainted, for a sibling that comes in to be built where the
    /// context would have it.
    around: Option<Rc<RowSurroundings>>,
    /// How far from its recording it was put.
    delta: Point<Pixels>,
    /// The content mask around the root in prepaint, and whether an exact clip cut it.
    ambient: ContentMask<Pixels>,
    exact_clips: bool,
    /// Where the root paints (see [`Window::painted_reach`]), for a root of a `div` and for a root under a rounded
    /// `ambient`, and `None` when that is not known or neither is the case. A scroll puts a root under a rounded
    /// `ambient` where it is not clear of the corners only if it is built; a root of a `div` that a Region miss
    /// would leave is put anyway only where this reach is clipped away.
    reach: Option<Bounds<Pixels>>,
    /// The content mask around the root in paint, which cuts its operations: the list's clip is in
    /// it and not in `ambient`.
    paint_mask: ContentMask<Pixels>,
    /// Where the sticky boxes the root placed were held, as they were when it was prepainted (from its recording, which `delta` says how
    /// far the root was put since). A root that was replayed placed none.
    stickies: Vec<crate::sticky::Placement>,
    /// The root was put from its recording, and not built.
    replayed: bool,
    /// Tells the owner of the root that it moved.
    hook: Option<ReplayHook>,
    /// Where the recording paints, worked out the first time a scroll moves the root and kept for as long as the
    /// recording is the same one.
    recorded_reach: RefCell<Option<(Rc<[PaintOperation]>, RecordedReach)>>,
    /// The translate that last moved the root found it clipped away where it was and where it went, so the frame
    /// holds operations of it that draw nothing and order nothing (see `write_scroll_moves`). Only that translate
    /// says so: it is cleared at the start of the next, whichever roots it moves.
    unpainted: bool,
}

impl ScrollRun {
    /// Whether the root is clipped away at `delta` from its recording, and so were it where it is put: every operation
    /// of it that the frame holds is then too, and a move to `delta` writes the same.
    fn is_clipped_away_at(&self, source: &ScrollSource, delta: Point<ScaledPixels>, clip: &ReplayClip) -> bool {
        let mut cached = self.recorded_reach.borrow_mut();
        let reach = match &*cached {
            Some((operations, reach)) if Rc::ptr_eq(operations, &source.operations) => *reach,
            _ => {
                let reach = RecordedReach::of(&source.operations);
                *cached = Some((source.operations.clone(), reach));
                reach
            }
        };
        reach.is_clipped_away_by(delta, clip)
    }

    /// The content mask that cuts the hitboxes of the root where a scroll puts it: the rectangle of
    /// `ambient`, as a replay and the build the verifier compares with cut by (a root is only put
    /// where it is clear of the corners of `ambient`, see `Window::clears_rounded_corners`).
    fn surroundings(&self) -> ContentMask<Pixels> {
        ContentMask::from_bounds(self.ambient.bounds)
    }
}

/// Why the thumb of a bar cannot be put where a scroll puts it, as the owner says it of the bar
/// of a list (see [`Window::paint_scroll_thumb`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollThumbMiss {
    /// The thumb would be thicker or longer than the one painted, or the bar would stop having one.
    Size,
    /// The bar would be painted at another alpha.
    Alpha,
    /// The bar was not painted and would be.
    Appear,
    /// The track of the bar is not the one painted.
    Track,
}

impl ScrollThumbMiss {
    fn cause(self) -> ScrollPatchCause {
        match self {
            ScrollThumbMiss::Size => ScrollPatchCause::ThumbSize,
            ScrollThumbMiss::Alpha => ScrollPatchCause::ThumbAlpha,
            ScrollThumbMiss::Appear => ScrollPatchCause::ThumbAppear,
            ScrollThumbMiss::Track => ScrollPatchCause::ThumbTrack,
        }
    }
}

/// What the owner says of a bar, once the list is scrolled and before the frame is built: the
/// bounds its thumb is painted at, if they are not the ones it is drawn at now, or why it cannot
/// be put there. The second argument is where the thumb is drawn now: where the frame shown
/// painted it, or where the last translate put it (`None` when the bar has no thumb quad).
pub type ScrollThumbPlan = Rc<dyn Fn(&Window, Option<Bounds<Pixels>>) -> Result<Option<Bounds<Pixels>>, ScrollThumbMiss>>;

/// Tells the owner that a frame moved the rows without building the bar: what its prepaint would
/// have taken from the new position.
pub type ScrollThumbMoved = Rc<dyn Fn(&mut Window, &mut App)>;

/// What the thumb of a bar is painted as, where it is, when only its color differs from the frame
/// shown.
pub struct ScrollThumbRepaint {
    /// The color the owner would paint the thumb with: nothing else of the quad is taken from it.
    pub background: Background,
    /// Runs once the thumb is written: what the owner's prepaint and paint would have taken from the
    /// new color.
    pub done: Box<dyn FnOnce(&mut Window, &mut App)>,
}

/// What the owner says of a bar when no scroll moved the rows: the color its thumb is painted with now,
/// if it is not the one it is drawn with, or why the thumb cannot be repainted alone. The second
/// argument is where the thumb is drawn now, as for [`ScrollThumbPlan`]. A bar whose thumb would move,
/// grow or shrink, or whose track differs, says so as a miss.
pub type ScrollThumbRepainter =
    Rc<dyn Fn(&Window, Option<Bounds<Pixels>>) -> Result<Option<ScrollThumbRepaint>, ScrollThumbMiss>>;

/// The thumbs of the frame shown with the color each is repainted with, worked out and not yet written.
pub struct ScrollThumbRepaints {
    /// The color each thumb is written with, by the bar it belongs to and not by where the frame keeps it: a splice
    /// between the plan and the write moves the thumbs of the frame.
    /// The repainter of each is the one the thumb had at the plan: a splice that put the scroller since replaced it with the
    /// scratch frame's, which is painted in the color of now, so the write is dropped.
    writes: Vec<(ThumbKey, ScrollThumbRepainter, Background)>,
    /// A thumb is written with no color at all: the frame built whole paints none there.
    vanishes: bool,
    done: Vec<Box<dyn FnOnce(&mut Window, &mut App)>>,
}

impl ScrollThumbRepaints {
    /// Whether no thumb differs from the frame shown.
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.done.is_empty()
    }
}

/// What a bar painted for its thumb in the frame shown.
#[derive(Clone, Copy)]
enum ThumbPaint {
    /// Nothing: the bar was not shown, or has no thumb.
    Nothing,
    /// The quad at this operation, painted at these bounds under this element opacity.
    Quad { op: usize, bounds: Bounds<Pixels>, opacity: f32 },
    /// Something that is not one quad that can be written over.
    Untracked,
}

/// Which thumb of the frame a bar noted: the scroller, and the place of the thumb among the ones that scroller noted (one
/// per axis, x then y, noted every frame whether the bar shows it or not, so a thumb keeps its place).
#[derive(Clone, Copy, PartialEq, Debug)]
struct ThumbKey {
    scroller: ScrollerId,
    axis: usize,
}

/// The bar of a list as the frame shown painted it.
pub(crate) struct ScrollThumb {
    list: ScrollerId,
    paint: ThumbPaint,
    plan: ScrollThumbPlan,
    moved: ScrollThumbMoved,
    repaint: ScrollThumbRepainter,
}

/// A thumb of the frame shown with where the scroll puts it.
struct ThumbMove {
    thumb: usize,
    /// The new quad, if the thumb moves: it is written over the operation the thumb has once the rows are
    /// where they go.
    quad: Option<(Quad, Bounds<Pixels>)>,
}

struct OpenList {
    id: ScrollerId,
    start: usize,
    /// The scroller is a `div` and its roots are children, not rows.
    div: bool,
    /// Something that scrolls or paints in its own right opened inside it.
    nested: bool,
    /// An element that is not in a root pushed a content mask inside it, which a translate cannot move: see
    /// [`Window::scroll_patch_note_clip`].
    clipped: bool,
    /// An anchored element that is not in a root is placed inside it, against the window: see
    /// [`Window::scroll_patch_note_anchored`].
    anchored: bool,
    /// The children of a scroller that culling left out.
    culled: Vec<div::Culled>,
    /// The surroundings captured at each root of a `div` scroller, for it to be built again where it is.
    captured: FxHashMap<GlobalElementId, div::CapturedRun>,
    /// The hitboxes of the children that are lifted and are not roots.
    lifted_hitboxes: Vec<HitboxId>,
}

/// The window around the rows of a list where it builds them, for a frame that scrolls the list to build
/// the rows that come in as the list does.
pub(crate) struct RowSurroundings {
    surroundings: Surroundings,
    /// The scope the layout requests of the rows are numbered under.
    layout_scope: u64,
    /// The dispatch node that is open there, which the rows' nodes hang off. It moves when a splice puts
    /// nodes before it in the dispatch tree.
    dispatch_parent: Cell<Option<DispatchNodeId>>,
}

impl RowSurroundings {
    pub(crate) fn dispatch_parent(&self) -> &Cell<Option<DispatchNodeId>> {
        &self.dispatch_parent
    }
}

/// Where a root of a scroller begins to prepaint.
pub(crate) struct RootMark {
    hitboxes: usize,
    stickies: u32,
    /// How many sticky boxes the frame had placed, and how many scroll containers held the root.
    placements: usize,
    depth: u32,
}

/// What a frame knows for the frame after it to be translated from.
#[derive(Default)]
pub(crate) struct ScrollFrame {
    lists: Vec<ListFrame>,
    runs: Vec<ScrollRun>,
    thumbs: Vec<ScrollThumb>,
    divs: Vec<DivFrame>,
    open: Vec<OpenList>,
    row: Option<usize>,
    /// What culling tested for the child it last culled, see [`Window::scroll_patch_note_culled`].
    cull: div::CullTrace,
    /// The surroundings of the box whose culled roots were last prepainted and painted, which the roots of one box share
    /// ([`Window::scroll_patch_note_run_painted`]), and the scroller that is painting its children.
    box_surroundings: [Option<(DispatchNodeId, Rc<RowSurroundings>)>; 2],
    painting: Option<ScrollerId>,
    /// The runs that a stacking context holds and has not painted yet, by id: where among the runs each is. The context paints them after
    /// the roots around them, which come after them among the runs, so the paint of a root that is no run does not look for its run.
    lifted_unpainted: FxHashMap<GlobalElementId, usize>,
    /// Where each sticky box prepainted in the frame was held, in the order they were placed in.
    sticky_placements: RefCell<Vec<crate::sticky::Placement>>,
    /// Where in `runs` the paint of the roots is.
    painted: usize,
    viewport: Size<Pixels>,
    scale_factor: f32,
    mouse: Point<Pixels>,
}

impl ScrollFrame {
    pub(crate) fn clear(&mut self) {
        self.lists.clear();
        self.runs.clear();
        self.thumbs.clear();
        self.divs.clear();
        self.open.clear();
        self.row = None;
        self.painted = 0;
        self.cull.reset();
        self.box_surroundings = Default::default();
        self.painting = None;
        self.sticky_placements.get_mut().clear();
        self.lifted_unpainted.clear();
    }

    pub(crate) fn note_sticky_placement(&self, placement: crate::sticky::Placement) {
        self.sticky_placements.borrow_mut().push(placement);
    }

    /// The sticky boxes placed after the first `from`, which the root prepainted at `depth` scroll containers held.
    fn sticky_placements_since(&self, from: usize, depth: u32) -> Vec<crate::sticky::Placement> {
        self.sticky_placements.borrow()[from..].iter().map(|placement| placement.inside_root_at(depth)).collect()
    }

    /// Moves the places in the vectors of the frame that the runs hold, after a patch put other items in
    /// the place of some. `run` moves the hitboxes and the operations of a run and says whether it is
    /// still a run of the frame.
    pub(crate) fn remap_runs(&mut self, run: &mut dyn FnMut(&mut Range<usize>, &mut Range<usize>) -> bool) {
        self.runs.retain_mut(|scroll| run(&mut scroll.hitboxes, &mut scroll.ops));
        // What a div holds besides its runs is not remapped: a splice leaves it to a frame built whole.
        for div in &mut self.divs {
            div.stale = true;
        }
    }

    pub(crate) fn run_count(&self) -> usize {
        self.runs.len()
    }

    /// The roots the scrollers that are a `div` keep the surroundings to build, and the children they keep as culled, by element id.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn roots_kept_to_build(&self) -> (Vec<ElementId>, Vec<ElementId>) {
        let captured = self.divs.iter().flat_map(|div| div.captured_ids());
        let culled = self.divs.iter().flat_map(|div| div.culled_ids());
        (captured.filter_map(|id| id.last().cloned()).collect(), culled.filter_map(|id| id.last().cloned()).collect())
    }

    /// The roots of the scrollers' content that a stacking context holds, and the ones that are painted in the flow. The first are painted
    /// after the second, whatever their order among the runs.
    pub(super) fn runs_lifted(&self) -> (FxHashSet<GlobalElementId>, FxHashSet<GlobalElementId>) {
        // Nothing is painted apart from the flow when no root is lifted, which is most scrollers: the ids are not copied for nothing.
        if !self.runs.iter().any(|run| run.lifted) {
            return Default::default();
        }
        let (lifted, flow) = self.runs.iter().partition::<Vec<_>, _>(|run| run.lifted);
        (lifted.into_iter().map(|run| run.id.clone()).collect(), flow.into_iter().map(|run| run.id.clone()).collect())
    }

    /// The runs from `from` on were handed to a stacking context.
    pub(crate) fn note_lifted_runs(&mut self, from: usize, z: i32) {
        for (at, run) in self.runs.iter_mut().enumerate().skip(from) {
            run.lifted = true;
            run.lift_z = Some(z);
            self.lifted_unpainted.insert(run.id.clone(), at);
        }
    }

    /// Calls `f` with the cell that holds the dispatch node each list's rows hang off.
    pub(super) fn for_each_dispatch_parent(&self, f: impl Fn(&Cell<Option<DispatchNodeId>>)) {
        for list in &self.lists {
            if let Some(parent) = list.dispatch_parent() {
                f(parent);
            }
        }
    }

    /// Moves the places of the rows of every list that a splice shifted, with `shift` (which says whether a
    /// place is still one: a splice that replaced a part with places inside it leaves the list with no
    /// way to put rows in it), after `edit` dropped the places of the rows that left, and puts in
    /// those of the rows that came in.
    pub(super) fn edit_places(
        &mut self,
        mut edit: Option<PlaceEdit>,
        shift: &mut dyn FnMut(&mut [usize; FIELDS], &mut [usize; FIELDS]) -> bool,
    ) {
        for list in &mut self.lists {
            let Some(entry) = list.entry.as_mut() else { continue };
            let list_edit = edit.take_if(|edit| edit.list == list.id);
            if entry.paint_places.len() != entry.prepaint_places.len() {
                list.entry = None;
                continue;
            }
            if let Some(edit) = &list_edit {
                entry.prepaint_places.drain(edit.from..edit.from + edit.removed);
                entry.paint_places.drain(edit.from..edit.from + edit.removed);
            }
            let moved = entry
                .prepaint_places
                .iter_mut()
                .zip(entry.paint_places.iter_mut())
                .all(|(pre, paint)| shift(pre, paint));
            if !moved {
                list.entry = None;
                continue;
            }
            if let Some(edit) = list_edit {
                let (pre, paint): (Vec<_>, Vec<_>) = edit.added.into_iter().unzip();
                entry.prepaint_places.splice(edit.from..edit.from, pre);
                entry.paint_places.splice(edit.from..edit.from, paint);
            }
        }
    }

    /// Takes out and puts in the runs of rows that left and came in, and moves the ones after them by how
    /// much the hitboxes and the operations of the frame grew or shrank.
    ///
    /// With `paint_apart` the part is painted by a stacking context, after the roots in the flow around it: a root in the flow that has no
    /// operations where the part is put is before it, whatever its place among the runs.
    pub(super) fn edit_runs(&mut self, edit: RunEdit, hitboxes: isize, operations: isize, part: (&Range<usize>, &Range<usize>), paint_apart: bool) {
        let after = edit.from + edit.added.len();
        for div in &mut self.divs {
            if edit.by_position {
                div.splice_operations(part.1, operations);
            } else {
                div.stale = true;
            }
        }
        if edit.by_position {
            // The runs that come in are made as they are in the frame once it is spliced. A run with nothing in it where the part is
            // put is told from the ones before the part and after it by where it is among the runs.
            let follows_from = edit.from + edit.removed;
            for (at, run) in self.runs.iter_mut().enumerate() {
                run.hitboxes = moved_past(&run.hitboxes, part.0, hitboxes, at >= follows_from);
                run.ops = moved_past(&run.ops, part.1, operations, at >= follows_from && (run.lifted || !paint_apart));
            }
            self.runs.splice(edit.from..edit.from + edit.removed, edit.added);
            return;
        }
        self.runs.splice(edit.from..edit.from + edit.removed, edit.added);
        for run in &mut self.runs[after..] {
            run.hitboxes = shifted(&run.hitboxes, hitboxes);
            run.ops = shifted(&run.ops, operations);
        }
    }

    /// The scrollers whose thumb is painted by one of the operations in `operations`, each once.
    pub(crate) fn thumb_owners_in(&self, operations: &Range<usize>) -> Vec<ScrollerId> {
        let mut owners = Vec::new();
        for thumb in &self.thumbs {
            if matches!(thumb.paint, ThumbPaint::Quad { op, .. } if operations.contains(&op)) && !owners.contains(&thumb.list) {
                owners.push(thumb.list);
            }
        }
        owners
    }

    /// Whether a thumb of one of the `scrollers` is one quad painted outside `operations`: a scroller put in a part
    /// whose bar was painted elsewhere in the frame (a scroller reparented from one root to another in a patch), so
    /// what the part replaces does not hold the whole of it.
    pub(crate) fn thumb_outside(&self, operations: &Range<usize>, scrollers: &[ScrollerId]) -> bool {
        self.thumbs.iter().any(|thumb| {
            scrollers.contains(&thumb.list) && matches!(thumb.paint, ThumbPaint::Quad { op, .. } if !operations.contains(&op))
        })
    }

    /// The thumbs the frame keeps for the scroller, with the operation of each that is one quad.
    #[cfg(test)]
    pub(crate) fn thumb_entries(&self, scroller: ScrollerId) -> Vec<Option<usize>> {
        self.thumbs
            .iter()
            .filter(|thumb| thumb.list == scroller)
            .map(|thumb| match thumb.paint {
                ThumbPaint::Quad { op, .. } => Some(op),
                ThumbPaint::Nothing | ThumbPaint::Untracked => None,
            })
            .collect()
    }

    /// The operations the thumbs of the scroller are painted by.
    #[cfg(test)]
    pub(crate) fn thumb_operations(&self, scroller: ScrollerId) -> Vec<usize> {
        self.thumb_entries(scroller).into_iter().flatten().collect()
    }

    /// Where the operations of each run are in the frame.
    #[cfg(test)]
    pub(crate) fn run_operations(&self) -> Vec<Range<usize>> {
        self.runs.iter().map(|run| run.ops.clone()).collect()
    }

    /// Whether the scroller is a list, whose rows and runs a splice does not carry over from the scratch
    /// frame.
    pub(crate) fn is_list(&self, scroller: ScrollerId) -> bool {
        self.lists.iter().any(|list| list.id == scroller)
    }

    /// Whether a thumb is noted for the scroller.
    pub(crate) fn holds_thumb_of(&self, scroller: ScrollerId) -> bool {
        self.thumbs.iter().any(|thumb| thumb.list == scroller)
    }

    fn thumb_key(&self, index: usize) -> ThumbKey {
        let scroller = self.thumbs[index].list;
        ThumbKey { scroller, axis: self.thumbs[..index].iter().filter(|thumb| thumb.list == scroller).count() }
    }

    /// Where the frame keeps the thumb `key` names now.
    fn thumb_index(&self, key: ThumbKey) -> Option<usize> {
        self.thumbs.iter().enumerate().filter(|(_, thumb)| thumb.list == key.scroller).nth(key.axis).map(|(index, _)| index)
    }

    /// Takes out the thumbs noted for one of the `scrollers` or painted by one of the operations in `operations`, with
    /// the operation of each counted from where `operations` begins. A quad of a scroller in `scrollers` lies inside
    /// `operations`: [`Self::thumb_outside`] is false.
    pub(crate) fn take_thumbs(&mut self, operations: &Range<usize>, scrollers: &[ScrollerId]) -> Vec<ScrollThumb> {
        let (mut taken, kept): (Vec<ScrollThumb>, Vec<ScrollThumb>) =
            std::mem::take(&mut self.thumbs).into_iter().partition(|thumb| {
                scrollers.contains(&thumb.list) || matches!(thumb.paint, ThumbPaint::Quad { op, .. } if operations.contains(&op))
            });
        self.thumbs = kept;
        for thumb in &mut taken {
            if let ThumbPaint::Quad { op, bounds, opacity } = thumb.paint {
                thumb.paint = ThumbPaint::Quad { op: op - operations.start, bounds, opacity };
            }
        }
        taken
    }

    /// Moves the operation of each thumb after a splice put `put` (thumbs of the scratch frame, their operations
    /// counted from the start of the part) in the place of the part `operations`: `shift` is how much the operations after
    /// the part moved. Every thumb the frame kept for a scroller `put` holds is replaced, whatever it painted, so that a bar
    /// that was off, or painted more than one quad, leaves nothing behind; a thumb painted inside the part for a scroller
    /// `put` has none of is one that cannot be put elsewhere. The thumbs of a scroller take the place of its first, so the
    /// frame keeps its thumbs in the order it had them.
    pub(crate) fn splice_thumbs(&mut self, operations: &Range<usize>, shift: isize, mut put: Vec<ScrollThumb>) {
        for thumb in &mut put {
            if let ThumbPaint::Quad { op, bounds, opacity } = thumb.paint {
                thumb.paint = ThumbPaint::Quad { op: op + operations.start, bounds, opacity };
            }
        }
        let mut thumbs = Vec::with_capacity(self.thumbs.len() + put.len());
        let replaced: Vec<ScrollerId> = put.iter().map(|put| put.list).collect();
        let mut put_in: Vec<ScrollerId> = Vec::new();
        for mut thumb in std::mem::take(&mut self.thumbs) {
            if replaced.contains(&thumb.list) {
                if !put_in.contains(&thumb.list) {
                    put_in.push(thumb.list);
                    let (mine, rest): (Vec<_>, Vec<_>) = put.into_iter().partition(|put| put.list == thumb.list);
                    thumbs.extend(mine);
                    put = rest;
                }
                continue;
            }
            if let ThumbPaint::Quad { op, bounds, opacity } = thumb.paint {
                if op >= operations.end {
                    thumb.paint = ThumbPaint::Quad { op: (op as isize + shift) as usize, bounds, opacity };
                } else if op >= operations.start {
                    thumb.paint = ThumbPaint::Untracked;
                }
            }
            thumbs.push(thumb);
        }
        thumbs.extend(put);
        self.thumbs = thumbs;
    }

    fn runs_of(&self, list: ScrollerId) -> impl Iterator<Item = &ScrollRun> {
        self.runs.iter().filter(move |run| run.list == list)
    }
}

/// `range` after `by` items were put in the place of those of `part`: moved if it is after the part. A range with nothing in it that
/// begins where the part ends is after it only if `follows` says so.
fn moved_past(range: &Range<usize>, part: &Range<usize>, by: isize, follows: bool) -> Range<usize> {
    if by == 0 || range.start < part.end || (range.is_empty() && range.start == part.end && !follows) {
        return range.clone();
    }
    shifted(range, by)
}

fn shifted(range: &Range<usize>, by: isize) -> Range<usize> {
    (range.start as isize + by) as usize..(range.end as isize + by) as usize
}

/// What the checks found for a frame: the reasons that hold, in the order of
/// [`ScrollPatchReason::ALL`], and what lies behind some of them.
#[derive(Clone, Copy, Default)]
struct Held {
    reasons: u16,
    causes: u32,
}

impl Held {
    fn reason(&mut self, reason: ScrollPatchReason) {
        self.reasons |= 1 << reason.index();
    }

    fn cause(&mut self, cause: ScrollPatchCause) {
        self.reasons |= 1 << cause.reason().index();
        self.causes |= 1 << cause.index();
    }

    fn first(self) -> Option<ScrollPatchReason> {
        ScrollPatchReason::ALL.into_iter().find(|reason| self.reasons & 1 << reason.index() != 0)
    }
}

/// The list a scroll moved, and what the owner said of the frame.
struct ScrolledList<'a> {
    list: &'a ListFrame,
    gate: Option<ScrollPatchReason>,
}

/// What the checks of a frame came to.
struct Verdict {
    held: Held,
    /// Set when no reason that blocks holds.
    prediction: Option<Prediction>,
}

impl Verdict {
    fn other() -> Self {
        let mut held = Held::default();
        held.reason(ScrollPatchReason::Other);
        Self { held, prediction: None }
    }
}

/// What the frame drawn after the scroll has to be to be what was predicted.
struct Prediction {
    list: ScrollerId,
    /// Where the list is scrolled to, as [`ListState::scrolled`] reads it, and how far the rows
    /// move from where the frame shown has them.
    scrolled: Pixels,
    shift: Point<Pixels>,
    /// The rows that leave are taken out of the frame: the list says where they are. Otherwise they are
    /// moved with the others and stay clipped, and no row comes in.
    removes: bool,
    /// The rows the frame shown has, and the rows the new position shows: the ones that are in both are
    /// moved, the ones only in the first are taken out and the ones only in the second are built.
    shown: Range<usize>,
    rows: Range<usize>,
    /// The rows that stay whose recording cannot be put at the new position (it was recorded further
    /// from it than the region it covers, or a clip meets it differently there): each is taken out and
    /// built where it is, as a row that comes in is. Ascending.
    rebuilds: Vec<usize>,
    /// How far from its recording each row is put.
    deltas: Vec<(GlobalElementId, Point<Pixels>)>,
    /// Where each bar of the frame shown has its thumb once the rows are moved: the index of the
    /// bar, and the bounds if the thumb moves.
    thumbs: Vec<(usize, Option<Bounds<Pixels>>)>,
    /// For the scroll of a `div`: the offset it is at, and `list` is the scroller. Its content moves by `shift`.
    div: Option<Point<Pixels>>,
    /// For the scroll of a `div`: the operations no root holds that move by `shift` as they are, by place in the frame, ascending.
    loose: Vec<usize>,
    /// For the scroll of a `div`: the children the commit put in.
    entering: Vec<ScrollEntering>,
    /// For the scroll of a `div`: the roots of the content that the commit took out, which the frame takes out of the
    /// frame shown. The roots in `deltas` are the ones that stay.
    leaving: Vec<GlobalElementId>,
    /// For the scroll of a `div`: the culled roots that the scroll puts into reach, which the frame builds where they are. They are
    /// in neither `deltas` nor `leaving`.
    rebuilding: Vec<GlobalElementId>,
    /// For the scroll of a `div`: those of `rebuilding` that are not culled roots coming into reach but roots whose recording runs out where
    /// the scroll puts them, and how many such roots the scroll leaves as they are because culling would leave them out there.
    uncovered: Vec<GlobalElementId>,
    apart: usize,
}

pub(crate) type ScrollPatchGate = Rc<dyn Fn(&Window, &App, Option<crate::ScrollKey>) -> Option<ScrollPatchReason>>;
pub(crate) type ScrollPatchRemovals = Rc<dyn Fn(&Window, &App, Option<crate::ScrollKey>) -> Option<ScrollRemovals>>;

/// What the owner says of a commit that did nothing but take children out of the tree, when the frame drawn after a
/// scroll of a `div` is asked whether it can be a translate with those children removed (see
/// [`Window::set_scroll_patch_removals`]).
pub struct ScrollRemovals {
    /// The retained roots of the children that left, by the id each was built with. Nothing else of the frame
    /// changed: what stays is where the frame shown has it, once the scroll has moved it.
    pub removed: Vec<ElementId>,
    /// The children that came in, in groups that follow one another in the tree. Each is built as its own root in a scratch frame
    /// and put in the frame next to the root that stays beside it.
    pub entered: Vec<ScrollEntering>,
    /// What [`Window::set_scroll_patch_gate`] says of the frame when the commit is not counted as an edit.
    pub gate: Option<ScrollPatchReason>,
}
/// Children of a `div` scroller's content that a commit created, and where they go: a run of children that follow one another,
/// next to one that stays (see [`ScrollRemovals::entered`]).
pub struct ScrollEntering {
    /// The retained root that stays beside the group, by the id it was built with: a root of the scroller that the frame shown
    /// holds, lifted into the stacking context that the group is.
    pub neighbor: ElementId,
    /// The group comes after the neighbor in the tree, or before it.
    pub follows: bool,
    /// The children of the group, in the order of the tree.
    pub children: Vec<ScrollEntered>,
}

/// A child that came in, built as the root of its own as the frame would build it.
pub struct ScrollEntered {
    /// The retained id the child is built with.
    pub id: ElementId,
    /// Builds the retained root of the child, as the tree has it now.
    pub build: Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>,
    /// The size it comes out at: the translate declines when it comes out otherwise, which is a layout of what holds it.
    pub size: Size<Pixels>,
    /// Where the top left of its box is put in the frame shown.
    pub origin: ScrollEnteredOrigin,
    /// The scroll moves the child with the content (it is not fixed to the viewport).
    pub scrolls: bool,
    /// The z-index the stacking context orders the root of the child by (0 for `auto`). The root is handed to the context the neighbor is
    /// in, whose z-index the roots of the group take, so a child with another z-index is not built by a scroll.
    pub lift_z: i32,
}

/// Where a child that came in is put.
#[derive(Clone, Copy, Debug)]
pub enum ScrollEnteredOrigin {
    /// At this point of the window of the frame shown, in logical pixels, laid out in `available`.
    Window { origin: Point<Pixels>, available: Size<AvailableSpace> },
    /// Where the layout of the page puts a child that is absolute in a block of the frame shown, for a child that scrolls with the
    /// content. It is laid out in the area of the holder in device pixels as layout has it, which the window reads (no round trip
    /// through logical pixels in the owner), and the height of its content.
    InHolder(ScrollEnteredInHolder),
}

/// A child that is absolute in `holder`, a block of the layout of the frame shown, and named no margin and no inset but these.
/// The window reads the layout of the holder and places the child as taffy does for a frame built whole
/// ([`TaffyLayoutEngine::absolute_child_origin`]), whatever the offset of the page: nothing of the holder is handed over as a number.
#[derive(Clone, Copy, Debug)]
pub struct ScrollEnteredInHolder {
    /// The layout node of the parent of the child, as the frame shown laid it out. The translate declines if it is not a block that
    /// runs from the left, or its layout is gone or has changed.
    pub holder: LayoutId,
    /// The `top` of the child, in logical pixels or a fraction of the holder's content area (not a `calc`).
    pub top: DefiniteLength,
    /// The `left` of the child, in the same units; `None` for `auto`, where the content of the holder begins.
    pub left: Option<DefiniteLength>,
}

impl Window {
    /// The size that the absolute children of the block `holder` are sized against and their percentages are of, as layout left it,
    /// in logical pixels: `None` for a node that is not a block that runs from the left, or not laid out. Meant for the checks of the
    /// owner that works out a [`ScrollEntered`]; the width a child is laid out in is read from the layout by the window, in device pixels.
    pub fn absolute_area_of(&self, holder: LayoutId) -> Option<Size<Pixels>> {
        let area = self.layout_engine.as_ref().expect("the layout engine is out only while a pass runs").absolute_area(holder)?;
        Some(Size { width: Pixels(area.width / self.scale_factor), height: Pixels(area.height / self.scale_factor) })
    }
}

impl ScrollEntered {
    /// Where the layout of the page puts the box of the child, in device pixels and the coordinates of the page's layout root.
    /// `to_window` is how far the window is from layout around the content of the scroller.
    fn page_origin(&self, window: &mut Window, scroller: &ScrollerPlace, to_window: Point<Pixels>) -> Option<Point<f32>> {
        match self.origin {
            ScrollEnteredOrigin::Window { origin, .. } => {
                let page = origin - to_window;
                Some(point(page.x.0 * window.scale_factor, page.y.0 * window.scale_factor))
            }
            ScrollEnteredOrigin::InHolder(in_holder) => {
                let (rem_size, scale_factor) = (window.rem_size(), window.scale_factor);
                window.layout_engine_mut().absolute_child_origin(in_holder.holder, scroller, in_holder.top, in_holder.left, rem_size, scale_factor)
            }
        }
    }

    /// What the root of the child is laid out in. A child in a holder is sized as taffy sizes an absolute child, against the area of the
    /// holder, which layout has in device pixels: the logical width handed to the layout of the root is the one that the layout
    /// multiplies by the scale back to that area, where there is one.
    pub(super) fn available_space(&self, window: &Window) -> Option<Size<AvailableSpace>> {
        match self.origin {
            ScrollEnteredOrigin::Window { available, .. } => Some(available),
            ScrollEnteredOrigin::InHolder(in_holder) => {
                let area = window.layout_engine.as_ref().expect("the layout engine is out only while a pass runs").absolute_area(in_holder.holder)?;
                let scale = window.scale_factor;
                let logical = area.width / scale;
                // No width that multiplies back to the area is a layout that is not the page's at this scale: nothing is guessed.
                let width = [logical, logical.next_down(), logical.next_up()].into_iter().find(|width| width * scale == area.width)?;
                Some(Size { width: AvailableSpace::Definite(Pixels(width)), height: AvailableSpace::MinContent })
            }
        }
    }

    /// Where the box of the child is in the window of the frame shown, as a frame built whole at the offset it has would put it
    /// (`Window::layout_unsnapped_bounds`: the layout origin in logical pixels, then the window's distance from layout).
    fn window_origin(&self, page: Point<f32>, scale: f32, to_window: Point<Pixels>) -> Point<Pixels> {
        match self.origin {
            ScrollEnteredOrigin::Window { origin, .. } => origin,
            ScrollEnteredOrigin::InHolder(_) => point(Pixels(page.x / scale), Pixels(page.y / scale)) + to_window,
        }
    }
}

pub(crate) type ScrollPatchSettled = Rc<dyn Fn(&mut Window, &mut App, crate::ScrollKey)>;
pub(crate) type ScrollPatchRegistries = Rc<dyn Fn(&Window) -> String>;
pub(crate) type ScrollPatchRunning = Rc<dyn Fn(&Window, &App) -> Vec<ElementId>>;
pub(crate) type ScrollPatchMoved = Rc<dyn Fn(&mut Window, &mut App, Point<Pixels>, &[GlobalElementId])>;

/// What the owner of a window gives it to build the retained roots of a `div` scroller where they are, see
/// [`Window::set_scroll_patch_builder`].
pub trait ScrollPatchBuilder {
    /// Whether [`Self::build`] has an element for the root `id`, the id the root is kept under (the ids of the elements around it
    /// and its own, last). Asked when a scroll is classified, before anything is built: a culled root that comes into reach and the
    /// owner does not know holds the frame whole ([`ScrollPatchCause::Entered`]) at no cost.
    fn knows(&self, id: &GlobalElementId, cx: &App) -> bool;

    /// The element for the root `id`, as its tree has it now; `None` if the owner cannot build it after all, which declines the translate.
    fn build(&self, id: &GlobalElementId, window: &mut Window, cx: &mut App) -> Option<AnyElement>;
}

#[derive(Default)]
pub(crate) struct ScrollPatchWindow {
    enabled: bool,
    settled: Option<ScrollPatchSettled>,
    registries: Option<ScrollPatchRegistries>,
    /// A list scrolled since the last draw, and the view it notified.
    pub(crate) scrolled: Option<EntityId>,
    /// A tick was requested for the draw being classified (taken by [`Window::draw`] before it).
    ticked: bool,
    gate: Option<ScrollPatchGate>,
    removals: Option<ScrollPatchRemovals>,
    running: Option<ScrollPatchRunning>,
    builder: Option<Rc<dyn ScrollPatchBuilder>>,
    moved: Option<ScrollPatchMoved>,
    /// The rows being built are built to be measured and not painted ([`Window::is_measuring_rows`]).
    measuring_rows: bool,
    predicted: Option<Prediction>,
    counters: ScrollPatchCounters,
}

impl ScrollPatchWindow {
    pub(crate) fn note_composed(&mut self, patch_drawn: bool) {
        self.counters.composed += u64::from(patch_drawn);
    }

    pub(crate) fn note_presented(&mut self, damage: Option<&crate::FrameDamage>) {
        self.counters.shifted += u64::from(damage.is_some_and(|damage| damage.shift.is_some()));
    }
}

impl Window {
    /// Turns the recording of the runs and the classification of the frames after a list scroll on
    /// or off. Off, a draw pays one check.
    pub fn set_scroll_patch(&mut self, enabled: bool) {
        self.scroll_patch.enabled = enabled;
        self.scroll_patch.scrolled = None;
        self.scroll_patch.predicted = None;
    }

    /// Lets the owner of the window say what only it knows about a frame drawn after a list
    /// scroll: [`ScrollPatchReason::Edited`] when its tree, or anything else it builds from that is
    /// not the scroll, changed since the frame shown, [`ScrollPatchReason::ScrollAnimation`] when
    /// an animation of its own has frames to run, [`ScrollPatchReason::Clock`] when something
    /// that follows the clock asked for the next frame and [`ScrollPatchReason::Other`] when it
    /// has no whole frame shown. It runs once per classified frame, before the frame is built,
    /// with the [`App`] for the entities that hold what it reads, and the key of the scroller the
    /// frame would be a move of, if exactly one scroller that the frame shown knows has moved: a
    /// scroller it does not know (one inside a recorded subtree) moves nothing, so what the owner
    /// finds moved besides that scroller is an edit.
    pub fn set_scroll_patch_gate(
        &mut self,
        gate: Option<Rc<dyn Fn(&Window, &App, Option<crate::ScrollKey>) -> Option<ScrollPatchReason>>>,
    ) {
        self.scroll_patch.gate = gate;
    }

    /// Lets the owner of the window say, for a frame drawn after a scroll of a `div` that its gate called
    /// [`ScrollPatchReason::Edited`], that the edit was only children taken out of the tree, and which: the frame is
    /// then a translate that takes their roots out of the frame shown, if every child that left is a run of the
    /// scroller. The owner promises that nothing that stays is moved or restyled by the commit: the roots that stay
    /// are put where the scroll takes them and not laid out again. Asked with the same arguments as the gate, and
    /// only when the gate said `Edited`.
    pub fn set_scroll_patch_removals(&mut self, removals: Option<Rc<dyn Fn(&Window, &App, Option<crate::ScrollKey>) -> Option<ScrollRemovals>>>) {
        self.scroll_patch.removals = removals;
    }

    /// Lets the owner of the window name the retained roots that hold something running that only paints (a colour
    /// transition), which its gate does not hold the frame for ([`ScrollPatchReason::Clock`]). A row of the list that
    /// scrolled that is among them is built again at its new place, at the instant of the draw, instead of moved from its
    /// recording, which is of the paint before; a frame that moves the content of a `div` is held by any of them, since
    /// the roots of a `div` are not built again by a translate. Asked once per classified frame, after the gate.
    pub fn set_scroll_patch_running(&mut self, running: Option<Rc<dyn Fn(&Window, &App) -> Vec<ElementId>>>) {
        self.scroll_patch.running = running;
    }

    /// Lets the owner of the window build a retained root of a `div` scroller by the id it is kept under (the ids of the elements around it
    /// and its own, last), as its tree has it now,
    /// so that a frame that moves the content of the scroller can build a root that the scroll brings into reach after culling left it
    /// out, instead of being built whole ([`ScrollPatchCause::Entered`]). The root is built at the box layout has for it: the
    /// element is asked to lay out onto the node the root has (a build that asks for another node or another layout declines the
    /// translate, [`ScrollApplyDecline::Height`]), is prepainted and painted in the surroundings of the box that held the root, which
    /// the scroller captured at the root when it left it out (the root need not be a child of the scroller), and is recorded as it is
    /// when a frame built whole builds it. The owner promises that what it builds is what the frame would build for the same id, which
    /// the scroll did not touch. A root the builder does not [know](ScrollPatchBuilder::knows) holds the frame; one it cannot
    /// build after all declines the translate. Surroundings are captured only while a builder is installed, so one installed after a
    /// frame is built has no effect until the next.
    pub fn set_scroll_patch_builder(&mut self, builder: Option<Rc<dyn ScrollPatchBuilder>>) {
        self.scroll_patch.builder = builder;
    }

    /// Lets the owner of the window move what it keeps outside the frame for the roots a translate moves, once per translate and
    /// not once per root: `moved` is given how far each of them moved from where the frame shown had it (the same for all), and
    /// the roots, in the order of the frame, among them the ones that are clipped away where they were and where they go. Only a
    /// root that has a replay hook ([`Retained::on_replay_translated`]) is among them. It runs after the callbacks of the thumbs
    /// and before the `on_scroll_translated` callback of a scroller of a `div`; the registries of the owner are as the frame shown
    /// left them until it runs.
    pub fn set_scroll_patch_moved(&mut self, moved: Option<Rc<dyn Fn(&mut Window, &mut App, Point<Pixels>, &[GlobalElementId])>>) {
        self.scroll_patch.moved = moved;
    }

    /// Whether the rows being built are built to be measured and not painted: the overdraw of the list that scrolled, before a frame
    /// that moves the rows is classified (its frame callbacks are dropped), and the rows a list's layout measures without keeping
    /// them to paint (the overdraw, the rows above the first that shows, and the rows `layout_all_items` measures through `measure_unshown`). A row that wants the next frame asked for by it must not
    /// note that it did.
    pub fn is_measuring_rows(&self) -> bool {
        self.scroll_patch.measuring_rows
    }

    /// Runs `build` with [`Window::is_measuring_rows`] set when `measuring` is, and what it was after.
    pub(crate) fn while_measuring_rows<R>(&mut self, measuring: bool, build: impl FnOnce(&mut Self) -> R) -> R {
        let outer = self.scroll_patch.measuring_rows;
        self.scroll_patch.measuring_rows = outer || measuring;
        let built = build(self);
        self.scroll_patch.measuring_rows = outer;
        built
    }

    /// Whether a scroll was noted that no draw has classified yet: the draw that comes may translate what the scroll moved,
    /// and an owner that commits before it can leave that to it.
    pub fn scroll_patch_pending(&self) -> bool {
        self.scroll_patch.enabled && self.scroll_patch.scrolled.is_some()
    }

    /// Lets the owner of the window follow a frame that moved the rows in place: `settled` runs
    /// after the draw (as a callback deferred from it), for what the owner does after a frame
    /// that built the content under the pointer, such as following a hover once a scroll that
    /// ended has moved the rows. It is given the key of the scroller whose content the frame moved.
    pub fn set_scroll_patch_settled(&mut self, settled: Option<Rc<dyn Fn(&mut Window, &mut App, crate::ScrollKey)>>) {
        self.scroll_patch.settled = settled;
    }

    /// Lets the owner of the window say what it keeps outside the frame for the rows of a list
    /// (the boxes and regions registered for them), as text, for the check of a patched frame
    /// against the frame built whole after it (see [`Window::set_retention_verifier`]).
    pub fn set_scroll_patch_registries(&mut self, registries: Option<Rc<dyn Fn(&Window) -> String>>) {
        self.scroll_patch.registries = registries;
    }

    /// How the frames drawn after a list scroll were classified since the window was made.
    pub fn scroll_patch_counters(&self) -> ScrollPatchCounters {
        self.scroll_patch.counters.clone()
    }

    /// Says that the list of the view `view` was scrolled by something other than a wheel (a write of its
    /// offset), as [`ListState::scroll`] says it for one: the next draw asks whether the frame it draws
    /// moves the rows of the frame shown, builds the ones that come in and takes out the ones that
    /// leave, so that no frame is built whole for it. It asks for that draw itself, as
    /// [`Window::request_tick`] does and without a tick: no view is queued and no invalidation counted, so a
    /// patch prepared for the window is not discarded by it, and a patch that the draw makes is followed
    /// by the translate in the same draw. An embedder that writes the offset does not notify the view; when
    /// the rows cannot be moved the draw builds the view whole.
    pub fn note_list_scrolled(&mut self, view: EntityId) {
        if self.scroll_patch.enabled {
            self.scroll_patch.scrolled = Some(view);
            self.invalidator.request_tick();
        }
    }

    /// Whether the frame being built records runs: a pass that only lays out is thrown away.
    pub(crate) fn scroll_patch_records(&self) -> bool {
        self.scroll_patch.enabled && !self.layout_only
    }

    /// A list begins to prepaint its rows. A list that does it again (its first try was rolled
    /// back) drops the runs of the first.
    pub(crate) fn scroll_patch_begin_list(&mut self, id: ScrollerId) {
        if !self.scroll_patch_records() {
            return;
        }
        let frame = &mut self.next_frame.scroll;
        frame.thumbs.retain(|thumb| thumb.list != id);
        match frame.open.last() {
            Some(open) if open.id == id => frame.runs.truncate(open.start),
            _ => {
                frame.mark_nested();
                frame.open.push(OpenList { id, start: frame.runs.len(), div: false, nested: false, clipped: false, anchored: false, culled: Vec::new(), captured: FxHashMap::default(), lifted_hitboxes: Vec::new() })
            }
        }
    }

    pub(crate) fn scroll_patch_row(&mut self, row: usize) {
        if self.scroll_patch_records() {
            self.next_frame.scroll.row = Some(row);
        }
    }

    pub(crate) fn scroll_patch_end_list(&mut self, list: ListFrame) {
        let viewport = self.viewport_size;
        let scale_factor = self.scale_factor;
        let mouse = self.mouse_position;
        let frame = &mut self.next_frame.scroll;
        frame.open.pop();
        frame.row = None;
        frame.viewport = viewport;
        frame.scale_factor = scale_factor;
        frame.mouse = mouse;
        frame.lists.push(list);
    }

    /// Where the rows of a list that is being prepainted or painted are built, if that can be restored.
    pub(crate) fn capture_row_surroundings(&self) -> Option<Rc<RowSurroundings>> {
        self.capture_row_surroundings_under(self.next_frame.dispatch_tree.active_node_id())
    }

    /// [`Self::capture_row_surroundings`] with `dispatch_parent` as the node the rows' nodes hang off.
    pub(crate) fn capture_row_surroundings_under(&self, dispatch_parent: Option<DispatchNodeId>) -> Option<Rc<RowSurroundings>> {
        if !self.scroll_patch_records() {
            return None;
        }
        Some(Rc::new(RowSurroundings {
            surroundings: self.capture_surroundings()?,
            layout_scope: self.layout_scope,
            dispatch_parent: Cell::new(dispatch_parent),
        }))
    }

    /// The list `list` paints its rows under `paint`, in the parts of the frame `places` say, which its
    /// frame notes.
    pub(crate) fn scroll_patch_list_painted(
        &mut self,
        list: ScrollerId,
        paint: Option<Rc<RowSurroundings>>,
        places: Vec<[usize; FIELDS]>,
    ) {
        if let Some(frame) = self.next_frame.scroll.lists.iter_mut().find(|frame| frame.id == list) {
            frame.painted(paint, places);
        }
    }

    /// Where the frame being built is, in each vector its prepaint writes to.
    pub(crate) fn prepaint_place(&self) -> [usize; FIELDS] {
        self.prepaint_index().positions()
    }

    /// Where the frame being built is, in each vector its paint writes to.
    pub(crate) fn paint_place(&self) -> [usize; FIELDS] {
        self.paint_index().positions()
    }

    /// Children of the `div` scroller `div` come in, in the scratch frame: their roots are runs of its content.
    pub(crate) fn scroll_patch_begin_entering(&mut self, div: ScrollerId) {
        let frame = &mut self.next_frame.scroll;
        let start = frame.runs.len();
        frame.open.push(OpenList { id: div, start, div: true, nested: false, clipped: false, anchored: false, culled: Vec::new(), captured: FxHashMap::default(), lifted_hitboxes: Vec::new() });
    }

    /// The runs of the children the scratch frame prepainted for a `div` scroller.
    fn scroll_patch_end_entering(&mut self) -> Vec<ScrollRun> {
        let frame = &mut self.next_frame.scroll;
        frame.open.pop();
        mem::take(&mut frame.runs)
    }

    /// The rows the scratch frame prepainted for a list, and painted: their runs.
    fn scroll_patch_end_rows(&mut self) -> Vec<ScrollRun> {
        let frame = &mut self.next_frame.scroll;
        frame.open.pop();
        frame.row = None;
        mem::take(&mut frame.runs)
    }

    /// A relocatable root is about to prepaint: where its hitboxes begin, if it is a row of a list
    /// that is being prepainted. A root inside the recording of another is no row: it keeps no
    /// recording of its own, and the recording around it is what a scroll moves.
    pub(crate) fn scroll_patch_begin_root(&self) -> Option<RootMark> {
        let frame = &self.next_frame.scroll;
        (self.scroll_patch_records()
            && frame.open.last().is_some_and(|open| open.div || frame.row.is_some())
            && !self.is_recording_any_relocation())
        .then(|| RootMark {
            hitboxes: self.next_frame.hitboxes.len(),
            stickies: self.retained.sticky.get(),
            placements: frame.sticky_placements.borrow().len(),
            depth: crate::sticky::current().depth(),
        })
    }

    pub(crate) fn scroll_patch_end_root_prepaint(
        &mut self,
        id: &GlobalElementId,
        mark: RootMark,
        replayed: bool,
        hook: Option<ReplayHook>,
        reach: Option<Bounds<Pixels>>,
    ) {
        // The sticky boxes the root placed are the root's, which the recording holds and a translate decides by: they are not what the
        // scroller holds besides its roots ([`Window::scroll_patch_end_div`]).
        let stickies = self.retained.sticky.get().wrapping_sub(mark.stickies);
        self.retained.sticky_in_roots.set(self.retained.sticky_in_roots.get().wrapping_add(stickies));
        let hitboxes_start = mark.hitboxes;
        let delta = if replayed {
            let placed = self.peek_element_state(id, |state: &RetainedState| state.placed_by());
            match placed.flatten() {
                Some(delta) => delta,
                None => return,
            }
        } else {
            Point::default()
        };
        let ambient = self.content_mask();
        let exact_clips = self.exact_clips.is_some();
        let hitboxes = hitboxes_start..self.next_frame.hitboxes.len();
        let in_div = self.next_frame.scroll.open.last().is_some_and(|open| open.div);
        // A root that a stacking context takes is built where the context has it for a sibling that comes in.
        let around = if in_div && self.lifting() { self.capture_row_surroundings() } else { None };
        let hitbox_ids: Vec<HitboxId> = match in_div {
            true => self.next_frame.hitboxes[hitboxes.clone()].iter().map(|hitbox| hitbox.id).collect(),
            false => Vec::new(),
        };
        let frame = &mut self.next_frame.scroll;
        let stickies = frame.sticky_placements_since(mark.placements, mark.depth);
        let Some(open) = frame.open.last() else {
            return;
        };
        // A child of a div is numbered by the order it is put in.
        let Some(row) = (match open.div {
            true => Some(frame.runs.len() - open.start),
            false => frame.row,
        }) else {
            return;
        };
        let list = open.id;
        frame.runs.push(ScrollRun {
            list,
            row,
            id: id.clone(),
            hitboxes,
            ops: 0..0,
            hitbox_ids,
            lifted: false,
            lift_z: None,
            around,
            delta,
            paint_mask: ambient,
            stickies,
            ambient,
            exact_clips,
            reach,
            replayed,
            hook,
            recorded_reach: RefCell::new(None),
            unpainted: false,
        });
    }

    /// A relocatable root is about to paint: where its scene operations begin, if it prepainted as
    /// a row of a list.
    pub(crate) fn scroll_patch_begin_paint(&self) -> Option<usize> {
        let frame = &self.next_frame.scroll;
        (self.scroll_patch_records() && !frame.runs.is_empty()).then(|| self.next_frame.scene.len())
    }

    pub(crate) fn scroll_patch_end_root_paint(&mut self, id: &GlobalElementId, ops_start: usize) {
        let end = self.next_frame.scene.len();
        let paint_mask = self.content_mask();
        let frame = &mut self.next_frame.scroll;
        let from = frame.painted;
        if let Some(offset) = frame.runs[from..].iter().position(|run| run.id == *id) {
            frame.runs[from + offset].ops = ops_start..end;
            frame.runs[from + offset].paint_mask = paint_mask;
            frame.painted = from + offset + 1;
        } else if let Some(at) = frame.lifted_unpainted.remove(id)
            && let Some(run) = frame.runs.get_mut(at).filter(|run| run.id == *id && run.ops.is_empty())
        {
            // A root that a stacking context paints is painted after the ones in the flow around it, which come after it in the order they
            // are prepainted in.
            run.ops = ops_start..end;
            run.paint_mask = paint_mask;
        }
    }

    /// Paints the thumb of a bar over the list or scroller `scroller` (`None` when the bar paints none: it is not shown, or
    /// the content fits) and notes the bar for a frame that moves the rows without building it.
    /// `plan` says, once the list is scrolled and before the frame is built, where the thumb goes
    /// or why it cannot go there, and `moved` runs after the rows were moved with the thumb.
    /// `repaint` says, with no scroll, whether the thumb is to be painted another color (see
    /// [`Window::plan_scroll_thumb_repaints`]). Returns whether the frame being built notes the bar: a
    /// window whose scroll patch is off, a pass that only lays out, or a bar inside a recording (a root that a
    /// translate moves as a whole holds it), does not, and then nothing repaints the thumb. A
    /// bar that does not note itself is not known to a translate, which would leave its thumb
    /// where it was: a list whose bar is painted that way is declined for by the owner (see
    /// [`Window::set_scroll_patch_gate`]).
    pub fn paint_scroll_thumb(
        &mut self,
        scroller: crate::ScrollKey,
        thumb: Option<PaintQuad>,
        plan: ScrollThumbPlan,
        moved: ScrollThumbMoved,
        repaint: ScrollThumbRepainter,
    ) -> bool {
        let first = self.next_frame.scene.len();
        let opacity = self.element_opacity();
        let bounds = thumb.as_ref().map(|quad| quad.bounds);
        if let Some(quad) = thumb {
            self.paint_quad(quad);
        }
        // A bar inside a recording moves with what holds it: the roots that hold it are moved as a whole, and it is no
        // scroller of the frame shown, so a translate has nothing to plan for it.
        if !self.scroll_patch_records() || self.is_recording_any_relocation() {
            return false;
        }
        let end = self.next_frame.scene.len();
        let one_quad = end == first + 1
            && matches!(self.next_frame.scene.paint_operations[first], PaintOperation::Quad(_))
            && !self.placement().general;
        let paint = match bounds {
            _ if end == first => ThumbPaint::Nothing,
            Some(bounds) if one_quad => ThumbPaint::Quad { op: first, bounds, opacity },
            _ => ThumbPaint::Untracked,
        };
        self.next_frame.scroll.thumbs.push(ScrollThumb { list: scroller, paint, plan, moved, repaint });
        true
    }

    /// What each bar noted in the frame shown says of its thumb when no scroll moved the rows, worked
    /// out and not written: the quad each thumb that changes is painted as now, over the one in the
    /// frame shown. A bar that says it cannot be repainted alone (its thumb would move, grow or appear,
    /// or it was not noted as one quad) is the miss, and nothing is written. Changes nothing.
    pub fn plan_scroll_thumb_repaints(&self) -> Result<ScrollThumbRepaints, ScrollThumbMiss> {
        let frame = &self.rendered_frame;
        let mut repaints = ScrollThumbRepaints { writes: Vec::new(), vanishes: false, done: Vec::new() };
        for (index, thumb) in frame.scroll.thumbs.iter().enumerate() {
            // A thumb that is not one quad that can be written over only fails the plan if it changed:
            // the frame is built whole as long as one is shown otherwise.
            let (drawn, quad) = match thumb.paint {
                ThumbPaint::Nothing => (None, None),
                ThumbPaint::Untracked => (None, None),
                ThumbPaint::Quad { op, bounds, opacity } => match frame.scene.paint_operations.get(op) {
                    Some(PaintOperation::Quad(old)) => (Some(bounds), Some((op, *old, opacity))),
                    _ => (None, None),
                },
            };
            let writable = matches!(thumb.paint, ThumbPaint::Nothing) || quad.is_some();
            let Some(repaint) = (thumb.repaint)(self, drawn)? else { continue };
            if !writable {
                return Err(ScrollThumbMiss::Track);
            }
            let Some((_, _, opacity)) = quad else {
                return Err(ScrollThumbMiss::Appear);
            };
            repaints.vanishes |= repaint.background.is_transparent();
            let background = repaint.background.opacity(opacity).scale_gradient(self.scale_factor);
            repaints.writes.push((frame.scroll.thumb_key(index), thumb.repaint.clone(), background));
            repaints.done.push(repaint.done);
        }
        Ok(repaints)
    }

    /// Writes what [`Window::plan_scroll_thumb_repaints`] worked out over the operations of the thumbs in
    /// the frame shown, makes the scene again only if the primitives cannot be written where they are,
    /// and tells each owner. The frame is presented.
    pub fn repaint_scroll_thumbs(&mut self, repaints: ScrollThumbRepaints, cx: &mut App) {
        let ScrollThumbRepaints { writes, vanishes, done } = repaints;
        // The thumbs are found by the bar they belong to, as a splice since the plan may have moved them (or put a new
        // quad where one was). One that is not a quad of the scene any more is left as it is.
        let edits: Vec<(usize, PaintOperation)> = writes
            .into_iter()
            .filter_map(|(key, repaint, background)| {
                let index = self.rendered_frame.scroll.thumb_index(key)?;
                let thumb = &self.rendered_frame.scroll.thumbs[index];
                if !Rc::ptr_eq(&thumb.repaint, &repaint) {
                    return None;
                }
                let ThumbPaint::Quad { op, .. } = thumb.paint else { return None };
                let PaintOperation::Quad(current) = &self.rendered_frame.scene.paint_operations[op] else { return None };
                Some((op, PaintOperation::Quad(Quad { background, ..*current })))
            })
            .collect();
        if !edits.is_empty() {
            self.patch.counters.thumb_repaints += edits.len() as u64;
            let scene = &mut self.rendered_frame.scene;
            self.damage.begin(scene);
            for (op, new) in &edits {
                self.damage.add_change(&scene.paint_operations[*op], new);
            }
            let mut written = 0;
            if scene.patch_in_place(edits.iter().map(|(op, new)| (*op, new)), &mut written) {
                self.patch.counters.in_place_primitives += written;
            } else {
                for (op, new) in &edits {
                    scene.paint_operations[*op].clone_from(new);
                }
                if self.patch.translate_follows {
                    self.patch.scene_deferred = true;
                } else {
                    scene.rebuild_from_operations();
                    self.patch.counters.scene_rebuilds += 1;
                }
            }
            self.damage.end(scene);
            self.patch.thumb_vanished |= vanishes;
            let vanished = self.patch.thumb_vanished;
            if let Some(trace) = &mut self.patch.trace {
                trace.thumb_vanished = vanished;
                if trace.in_place_scene.is_some() {
                    trace.in_place_scene = Some(self.rendered_frame.scene.describe_primitives());
                }
            }
            self.needs_present.set(true);
        }
        for done in done {
            done(self, cx);
        }
    }

    /// Classifies the frame about to be drawn if a list scrolled since the last one, and counts it.
    /// `ticked` says a tick was requested for this draw.
    pub(crate) fn classify_scroll_patch(&mut self, ticked: bool, cx: &mut App) {
        self.scroll_patch.predicted = None;
        self.scroll_patch.ticked = ticked;
        let Some(view) = self.scroll_patch.scrolled.take() else {
            return;
        };
        if !self.scroll_patch.enabled {
            return;
        }
        let measured = self.measure_scrolled_overdraw(view, cx);
        let verdict = self.scroll_verdict(view, measured, cx);
        let counters = &mut self.scroll_patch.counters;
        counters.frames += 1;
        match verdict.prediction {
            Some(prediction) => {
                counters.eligible += 1;
                self.scroll_patch.predicted = Some(prediction);
            }
            None => {
                let reason = verdict.held.first().expect("a frame is rejected for a reason");
                counters.reasons[reason.index()] += 1;
                counters.hover_only += u64::from(verdict.held.reasons == 1 << ScrollPatchReason::Hover.index());
            }
        }
        for reason in ScrollPatchReason::ALL {
            counters.held[reason.index()] += u64::from(verdict.held.reasons & 1 << reason.index() != 0);
        }
        for cause in ScrollPatchCause::ALL {
            counters.held_causes[cause.index()] += u64::from(verdict.held.causes & 1 << cause.index() != 0);
        }
    }

    /// The list that scrolled, when the frame about to be drawn may be a translate of it: what is not about
    /// the list's rows (the gate, a resize, a list settling its position) settles it whatever they are.
    /// `measured` is how far the rows above the scroll position grew or shrank since the frame shown was
    /// drawn, by being measured.
    fn scrolled_list(&self, measured: Pixels, cx: &App) -> Result<ScrolledList<'_>, Verdict> {
        let shown = &self.rendered_frame.scroll;
        let mut moved = shown.lists.iter().filter(|list| list.state.scrolled() != list.scrolled + measured);
        let (first, second) = (moved.next(), moved.next());
        let gate = self.scroll_patch.gate.as_ref().and_then(|gate| gate(self, cx, first.filter(|_| second.is_none()).map(|list| list.id)));
        // A row that a patch repainted is shown as the patch painted it, and its recording is of the paint
        // before: a translate would put that back.
        if self.scroll_patch.gate.is_none() || gate == Some(ScrollPatchReason::Other) || shown.lists.is_empty() || self.patch.recordings_stale {
            return Err(Verdict::other());
        }
        if shown.viewport != self.viewport_size || shown.scale_factor != self.scale_factor {
            return Err(Verdict::other());
        }
        let (Some(list), None) = (first, second) else {
            return Err(Verdict::other());
        };
        if list.state.is_settling() {
            return Err(Verdict::other());
        }
        Ok(ScrolledList { list, gate })
    }

    /// Measures the rows of the overdraw of the list that scrolled as a frame built whole would
    /// (`ListState::measure_overdraw`), before the classifier reads the list: the extent of the list, the
    /// clamp of a wheel and the thumb are then what that frame leaves. Returns how far that moved the scroll
    /// position in pixels, which is the rows above it measured at another height than they were hinted.
    ///
    /// Not done when the frame is built whole for something besides the scroll (it measures at the layout of
    /// its own), nor when the translate cannot apply to this window.
    fn measure_scrolled_overdraw(&mut self, view: EntityId, cx: &mut App) -> Pixels {
        let measure_now = !(cx.mode.skip_drawing() || self.layout_only || self.measuring || self.dispatch_depth.get() > 0);
        if !measure_now {
            return Pixels::ZERO;
        }
        let Ok(subject) = self.scrolled_list(Pixels::ZERO, cx) else {
            return Pixels::ZERO;
        };
        if subject.gate == Some(ScrollPatchReason::Edited) || self.refreshing || self.views_other_than(view) {
            return Pixels::ZERO;
        }
        let list = subject.list;
        let Some(entry) = list.entry.as_ref() else {
            return Pixels::ZERO;
        };
        let (state, render_item, prepaint, content_width) =
            (list.state.clone(), entry.render_item.clone(), entry.prepaint.clone(), entry.content_width);
        let (height, padding) = (list.viewport.size.height, list.padding);
        let before = state.scrolled();
        if state.measure_declared_overdraw(height, &padding, content_width) {
            return state.scrolled() - before;
        }

        // What `build_row_group` does around rows it builds: the rows are laid out inside what holds them.
        self.requested_autoscroll = None;
        let outside_pass = mem::replace(&mut self.draw_pass, 1);
        let scratch = self.begin_scratch(cx);
        let callbacks_from = self.next_frame_callbacks.borrow().len();
        let saved = self.enter_surroundings_in(prepaint.layout_scope, &prepaint.surroundings);
        self.invalidator.set_phase(DrawPhase::Prepaint);
        self.while_measuring_rows(true, |window| {
            state.measure_overdraw(height, &padding, content_width, &mut *render_item.borrow_mut(), window, cx)
        });
        self.leave_surroundings(saved);
        let callbacks = callbacks_from..self.next_frame_callbacks.borrow().len();
        self.forget_frame_callbacks(&[callbacks]);
        self.clear_scratch_pass(scratch.layouts, cx, false);
        self.a11y.resume(scratch.a11y_was_active);
        self.draw_pass = outside_pass;
        state.scrolled() - before
    }

    fn scroll_verdict(&self, view: EntityId, measured: Pixels, cx: &App) -> Verdict {
        use ScrollPatchReason as Reason;

        if self.a_div_scrolled() {
            return self.div_verdict(view, cx);
        }

        let shown = &self.rendered_frame.scroll;
        let (list, gate) = match self.scrolled_list(measured, cx) {
            Ok(subject) => (subject.list, subject.gate),
            Err(verdict) => return verdict,
        };

        // Every check runs, whatever an earlier one found: the first in the order of
        // `ScrollPatchReason::ALL` is the reason, and the others say what else would have stopped it.
        let mut held = Held::default();
        if gate == Some(Reason::Edited) || self.refreshing || self.views_other_than(view) {
            held.reason(Reason::Edited);
        }

        let scrolled = list.state.scrolled();
        let needed = list.state.rows_needed(scrolled, list.viewport.size.height, &list.padding, self, cx);
        let kept = list.rows.start.max(needed.rows.start)..list.rows.end.min(needed.rows.end);
        let enters = needed.rows.start < list.rows.start || list.rows.end < needed.rows.end;
        if needed.settles {
            held.cause(ScrollPatchCause::Settles);
        }
        if needed.unmeasured_visible {
            held.cause(ScrollPatchCause::Unmeasured);
        }
        if needed.unmeasured_overdraw {
            held.cause(ScrollPatchCause::UnmeasuredOverdraw);
        }
        if kept.is_empty() {
            held.cause(ScrollPatchCause::Disjoint);
        }
        if enters && !list.entry.as_ref().is_some_and(|entry| entry.paint.is_some()) {
            held.cause(ScrollPatchCause::NoBuilder);
        }

        let scale_factor = self.scale_factor;
        let snap = |length: Pixels| crate::elements::round_to_device_half_up(length, scale_factor);
        let shift = point(Pixels::ZERO, snap(list.scrolled + measured) - snap(scrolled));

        let places: Vec<(&ScrollRun, Point<Pixels>, Result<(), ScrollMiss>)> = shown
            .runs_of(list.id)
            .map(|run| {
                let total = run.delta + shift;
                let place = self
                    .peek_element_state(&run.id, |state: &RetainedState| {
                        let reach = run.reach.map(|reach| Bounds::new(reach.origin + shift, reach.size));
                        state.would_place(total, &run.ambient, run.exact_clips, reach, false)
                    })
                    .unwrap_or(Err(ScrollMiss::Unrecorded));
                (run, total, place)
            })
            .collect();

        // A row that leaves is taken out of the frame and not put anywhere, when the list says where its rows are.
        let removes = list.entry.is_some();
        // A row that stays and cannot be put at its place is built there, when the list says how.
        let builds = list.entry.as_ref().is_some_and(|entry| entry.paint.is_some());
        // A row that holds something running that only paints has the paint of the instant it was recorded at, which a
        // move would show at the new place: it is built there at the instant of this draw.
        let running = self.scroll_patch.running.as_ref().map(|running| running(self, cx)).unwrap_or_default();
        let runs_here = |run: &ScrollRun| run.id.last().is_some_and(|id| running.contains(id));
        let rebuilds: Vec<usize> = match builds {
            true => places
                .iter()
                .filter(|(run, _, place)| {
                    needed.rows.contains(&run.row)
                        && (matches!(place, Err(ScrollMiss::Region(_) | ScrollMiss::Clip)) || runs_here(run))
                })
                .map(|(run, _, _)| run.row)
                .collect(),
            false => Vec::new(),
        };

        if self.mouse_position != shown.mouse {
            held.reason(Reason::Hover);
        }

        for (run, _, place) in &places {
            let Err(miss) = place else { continue };
            if removes && !needed.rows.contains(&run.row) || rebuilds.contains(&run.row) {
                continue;
            }
            match miss {
                ScrollMiss::Unrecorded => held.cause(ScrollPatchCause::NoRecording),
                ScrollMiss::Unmovable => held.cause(ScrollPatchCause::Unmovable),
                ScrollMiss::Place => held.reason(Reason::Place),
                ScrollMiss::Region(UncoveredEdge::Top) => held.cause(ScrollPatchCause::RegionTop),
                ScrollMiss::Region(UncoveredEdge::Bottom) => held.cause(ScrollPatchCause::RegionBottom),
                ScrollMiss::Region(UncoveredEdge::Side) => held.cause(ScrollPatchCause::RegionSide),
                ScrollMiss::Clip => held.reason(Reason::Clip),
            }
        }
        if list.off_screen_focus || needed.off_screen_focus {
            held.reason(Reason::Focus);
        }
        if !self.a11y.can_follow_scroll() {
            held.reason(Reason::A11y);
        }
        match gate {
            Some(Reason::ScrollAnimation) => held.reason(Reason::ScrollAnimation),
            Some(Reason::Thumb) => held.reason(Reason::Thumb),
            _ => {}
        }
        if gate == Some(Reason::Clock) || self.scroll_patch.ticked || (!builds && places.iter().any(|(run, ..)| runs_here(run))) {
            held.reason(Reason::Clock);
        }
        if places.len() != list.rows.len() {
            held.cause(ScrollPatchCause::NoRun);
        }
        let thumbs = self.plan_thumbs(&mut held);

        if held.first().is_some() {
            return Verdict { held, prediction: None };
        }
        Verdict {
            held,
            prediction: Some(Prediction {
                list: list.id,
                scrolled,
                shift,
                removes,
                shown: list.rows.clone(),
                rows: needed.rows,
                rebuilds,
                deltas: places.into_iter().map(|(run, total, _)| (run.id.clone(), total)).collect(),
                thumbs,
                div: None,
                loose: Vec::new(),
                entering: Vec::new(),
                leaving: Vec::new(),
                rebuilding: Vec::new(),
                uncovered: Vec::new(),
                apart: 0,
            }),
        }
    }

    /// Whether the only view queued to render is the one the list that scrolled since the last draw notified. A
    /// patch drawn with it queued is followed by the translate of that scroll in the same draw
    /// ([`PatchWindow::translate_follows`]), which draws the view; a patch declines for any other queued view
    /// ([`PatchDecline::PendingView`]).
    pub(crate) fn only_the_scrolled_list_is_queued(&self) -> bool {
        self.scroll_patch.enabled
            && self.scroll_patch.scrolled.is_some_and(|list| self.invalidator.has_views() && !self.views_other_than(list))
    }

    /// Whether a view other than `view` is queued to render.
    fn views_other_than(&self, view: EntityId) -> bool {
        let views = self.invalidator.take_views();
        let other = views.iter().any(|queued| *queued != view);
        self.invalidator.replace_views(views);
        other
    }

    /// Compares the frame that was just built with the prediction made before it.
    pub(crate) fn settle_scroll_patch(&mut self) {
        let Some(prediction) = self.scroll_patch.predicted.take() else {
            return;
        };
        let built = &self.rendered_frame.scroll;
        if prediction.div.is_some() {
            if !self.div_prediction_held(&prediction) {
                self.scroll_patch.counters.mispredicted += 1;
            }
            return;
        }
        let same = built.lists.iter().find(|list| list.id == prediction.list).is_some_and(|list| {
            list.rows == prediction.rows
                && built.runs_of(list.id).count() == list.rows.len()
                && built.runs_of(list.id).all(|run| {
                    // A row that comes in is built, and no delta is predicted for it.
                    !prediction.shown.contains(&run.row)
                        || prediction.rebuilds.contains(&run.row)
                        || (run.replayed
                            && prediction.deltas.iter().any(|(id, delta)| {
                                *id == run.id
                                    && (delta.x - run.delta.x).abs() < px(0.01)
                                    && (delta.y - run.delta.y).abs() < px(0.01)
                            }))
                })
        });
        if !same {
            self.scroll_patch.counters.mispredicted += 1;
        }
    }
}

/// What a draw that tried to move the rows of the frame shown did.
pub(crate) enum ScrollPatchDraw {
    /// Nothing was written: the frame is built whole.
    Declined,
    /// The rows were moved, and the frame is the frame shown.
    Done,
    /// The rows were moved, and the frame is built whole as well to be compared with.
    Verify(ScrollPatchTrace),
}

/// The frame a translate made, as text, for the frame built whole after it to be compared with.
pub(crate) struct ScrollPatchTrace {
    /// The scene's primitives with their draw orders.
    scene: String,
    /// The frame as [`Window::describe_frame`] says it, without the draw orders.
    frame: String,
    registries: String,
    /// The tree the platform has, if a frame sent one.
    a11y: Option<String>,
}

/// One row put where the new position puts it: everything that can decline is checked before
/// anything is written, and the operations and hitboxes are made as they are written over the
/// ones the frame has.
struct ScrollMove {
    run: usize,
    total: Point<Pixels>,
    source: ScrollSource,
    clip: ReplayClip,
    /// Where each hitbox of the root is in the frame shown, when the run's range does not say it.
    hitbox_at: Option<Vec<usize>>,
}

/// How the rows of a list that leave and come in are taken out of the frame shown and put in it, planned
/// against the frame as it is.
#[derive(Default)]
struct MembershipPlan {
    /// The splices that take the rows that leave out.
    removals: Vec<Splice>,
    /// How many rows leave.
    removed: usize,
    /// How many rows that stay are taken out to be built where they are.
    rebuilt: usize,
    /// The rows that are built, in the order of the list, with where they are put.
    groups: Vec<RowsIn>,
    /// The groups of children of a `div` scroller that are built and put beside a root the frame holds.
    entering: Vec<EnterIn>,
    /// The culled roots of a `div` scroller that are built where they are.
    rebuilding: Vec<RunAgain>,
    /// How many there are, which a build that fails or declines does not change, and how many of them are roots whose recording ran
    /// out and not culled ones that came into reach.
    runs_rebuilt: usize,
    runs_uncovered: usize,
    /// The roots whose recording does not cover where the scroll puts them, and that it puts clear of the clip, as they are.
    runs_apart: usize,
    /// The hitboxes of a `div` scroller's content that no root holds, and where the scroll puts each.
    scrolled_hitboxes: Vec<(HitboxId, Hitbox)>,
    /// What each row of the frame shown gave the accessibility tree and what the translate does to it,
    /// when the tree is built.
    a11y: Vec<A11yShown>,
}

/// A row of the frame shown as the accessibility tree has it.
struct A11yShown {
    row: usize,
    parts: A11yRowParts,
    /// How far from its recording the row is put, if it stays.
    stays: Option<Point<Pixels>>,
}

/// Rows that are built, and where in the frame shown they are put: after `at` in the vectors, and among the
/// runs from `runs_from`.
struct RowsIn {
    list: ScrollerId,
    rows: Range<usize>,
    at: ([usize; FIELDS], [usize; FIELDS]),
    runs_from: usize,
    /// Where among the places of the list the places of the rows are put.
    places_from: usize,
}

/// A group of children of a `div` scroller that come in, and where they are put.
struct EnterIn {
    /// The group, by its place among those the prediction holds.
    group: usize,
    /// Where the neighbor was prepainted, which the children are built from.
    around: Rc<RowSurroundings>,
    lift_z: i32,
    at: EntryPoint,
    /// The hitbox of the neighbor that the hitboxes of the children are put next to, and whether after it.
    anchor: (HitboxId, bool),
    runs_from: usize,
    /// How far the window has the boxes of the layout of the page from where layout has them, around the content of the scroller in
    /// the frame shown.
    layout_to_window: Point<Pixels>,
    /// Where the page had the scroller in that layout, which the places of the nodes of its content are summed from.
    scroller: ScrollerPlace,
    /// The offset of the scroller, which the roots are put in the content of.
    offset: Rc<RefCell<Point<Pixels>>>,
}

/// What the scratch frame left for rows that come in.
struct RowsBuilt {
    /// The node the roots of a patch hang off, when it is not the one of the list.
    dispatch_parent: Option<Option<DispatchNodeId>>,
    splice: Splice,
    patchable: Vec<(ElementId, Option<Rc<PatchUnit>>)>,
    relocated: Vec<ElementId>,
    rows: usize,
    /// What each of the rows gave the accessibility tree, when it is built.
    a11y: Vec<(usize, A11yRowParts)>,
}

/// A row that comes in, built and laid out as its own root, waiting to be prepainted.
struct RowIn {
    row: usize,
    top: Pixels,
    element: AnyElement,
}

impl Window {
    /// Draws the frame after a list scroll that the classifier called a translate by moving the
    /// rows of the frame shown, if every row can be: the operations and hitboxes of each are made
    /// from its recording at the new place and written over the ones it has, the scene is made
    /// again from the log, and what the roots hold outside the frame is moved (their handles, the
    /// owner's registries through the listener of each). The rows that leave are taken out of the
    /// frame, and the rows that come in are built as the list builds them, in a frame of scratch, and
    /// put into the frame at their place. A row that cannot be put so declines the whole translate before
    /// anything of the frame is written, and the frame is drawn whole.
    pub(crate) fn apply_scroll_patch(&mut self, cx: &mut App) -> ScrollPatchDraw {
        let Some(prediction) = self.scroll_patch.predicted.take() else {
            return ScrollPatchDraw::Declined;
        };
        // The wheel of a frame built whole picks its anchor from the layout of the frame before it, which has the roots that the
        // translates before this one put in, and not the ones this one does.
        self.layout_engine_mut().lay_out_entered_roots_of_scrollers_that_moved();
        let planned = if cx.mode.skip_drawing() || self.layout_only || self.measuring || self.dispatch_depth.get() > 0 {
            Err(ScrollApplyDecline::Window)
        } else {
            self.plan_scroll_moves(&prediction)
        };
        let (moves, thumbs, mut membership) = match planned {
            Ok(planned) => planned,
            Err(decline) => {
                self.scroll_patch.counters.apply_declines[decline.index()] += 1;
                self.scroll_patch.predicted = Some(prediction);
                return ScrollPatchDraw::Declined;
            }
        };
        let built = match self.build_rows_in(&prediction, &mut membership, cx) {
            Ok(built) => built,
            Err(decline) => {
                self.scroll_patch.counters.apply_declines[decline.index()] += 1;
                self.scroll_patch.predicted = Some(prediction);
                return ScrollPatchDraw::Declined;
            }
        };
        let a11y = match self.plan_a11y_scroll(&prediction, &membership.a11y, &built) {
            Ok(a11y) => a11y,
            Err(decline) => {
                self.forget_built(&built);
                self.scroll_patch.counters.apply_declines[decline.index()] += 1;
                self.scroll_patch.predicted = Some(prediction);
                return ScrollPatchDraw::Declined;
            }
        };
        self.scroll_patch.counters.patched += 1;
        self.write_scroll_moves(moves, thumbs, membership, built, a11y, &prediction, cx);

        // The frame is the frame shown, which is current: what a draw does when it is over.
        self.invalidator.set_dirty(false);
        self.invalidator.mark_layout_current();
        // The view the scroll notified is drawn: left queued, it would make the next tick decline
        // (`PatchDecline::PendingView`) and be drawn whole. The classifier found no view but the list's.
        // The frame that checks the translate builds the page whole and takes the views itself.
        if self.retained.verifier.is_none() {
            drop(self.invalidator.take_views());
        }
        self.measured_at = None;
        self.needs_present.set(true);
        self.reset_cursor_style(cx);
        if let Some(settled) = self.scroll_patch.settled.clone() {
            let moved = prediction.list;
            self.defer(cx, move |window, cx| settled(window, cx, moved));
        }
        if !self.drawing_for_frame_request {
            self.platform_window.schedule_frame();
        }
        match self.retained.verifier {
            Some(_) => ScrollPatchDraw::Verify(self.scroll_trace()),
            None => ScrollPatchDraw::Done,
        }
    }

    fn plan_scroll_moves(
        &self,
        prediction: &Prediction,
    ) -> Result<(Vec<ScrollMove>, Vec<ThumbMove>, MembershipPlan), ScrollApplyDecline> {
        if prediction.div.is_some() {
            return self.plan_div_moves(prediction);
        }
        let shown = &self.rendered_frame.scroll;
        let list = shown
            .lists
            .iter()
            .find(|list| list.id == prediction.list)
            .ok_or(ScrollApplyDecline::Runs)?;
        let runs: Vec<(usize, &ScrollRun)> = shown.runs.iter().enumerate().filter(|(_, run)| run.list == list.id).collect();
        if runs.is_empty() || runs.len() != list.rows.len() {
            return Err(ScrollApplyDecline::Runs);
        }
        let first_run = runs[0].0;
        let in_order = runs
            .iter()
            .enumerate()
            .all(|(offset, (index, run))| *index == first_run + offset && run.row == list.rows.start + offset);
        if !in_order {
            return Err(ScrollApplyDecline::Runs);
        }
        let mut moves = Vec::with_capacity(runs.len());
        let mut leaving: Vec<(usize, RowPart)> = Vec::new();
        let mut replaced: Vec<(usize, RowPart)> = Vec::new();
        let mut a11y = Vec::new();
        for (index, run) in &runs {
            let rebuilt = prediction.rebuilds.contains(&run.row);
            if self.a11y.is_active() {
                let parts = self
                    .peek_element_state(&run.id, |state: &RetainedState| state.a11y_parts())
                    .flatten()
                    .ok_or(ScrollApplyDecline::A11y)?;
                let leaves = prediction.removes && !prediction.rows.contains(&run.row) || rebuilt;
                a11y.push(A11yShown { row: run.row, parts, stays: (!leaves).then(|| run.delta + prediction.shift) });
            }
            if prediction.removes && !prediction.rows.contains(&run.row) || rebuilt {
                let part = self
                    .peek_element_state(&run.id, |state: &RetainedState| state.frame_part(self))
                    .flatten()
                    .ok_or(ScrollApplyDecline::Row)?;
                match rebuilt {
                    true => replaced.push((run.row, part)),
                    false => leaving.push((run.row, part)),
                }
                continue;
            }
            moves.push(self.plan_run_move(*index, run, prediction.shift, None)?);
        }
        let thumbs = self.plan_thumb_moves(prediction)?;

        let mut membership = MembershipPlan { a11y, ..MembershipPlan::default() };
        if !prediction.removes || prediction.rows == list.rows && replaced.is_empty() {
            return Ok((moves, thumbs, membership));
        }
        // Where each row's part of the frame is, which is more than its recording.
        let entry = list.entry.as_ref().ok_or(ScrollApplyDecline::Row)?;
        let (pre, paint) = (&entry.prepaint_places, &entry.paint_places);
        if pre.len() != runs.len() + 1 || paint.len() != pre.len() {
            return Err(ScrollApplyDecline::Row);
        }
        for is_tail in [false, true] {
            let leaves = |row: usize| (row >= prediction.rows.end) == is_tail;
            let parts: Vec<RowPart> = leaving.iter().filter(|(row, _)| leaves(*row)).map(|(_, part)| part.clone()).collect();
            if parts.is_empty() {
                continue;
            }
            let count = parts.len();
            // The rows that leave are the first of the list or the last: their parts are what lies between two places.
            let (first, last) = if is_tail { (runs.len() - count, runs.len()) } else { (0, count) };
            let edit = RunEdit { from: first_run + first, removed: count, added: Vec::new(), by_position: false };
            // The place where the rows that stay begin or end is the one the part leaves, and moves with the
            // splice. The places of the rows that leave go, those of their ends with them.
            let places = PlaceEdit {
                list: list.id,
                from: if is_tail { first + 1 } else { 0 },
                removed: count,
                added: Vec::new(),
            };
            membership.removed += count;
            let footprint = (pre[first]..pre[last], paint[first]..paint[last]);
            membership.removals.push(self.plan_removal(&parts, footprint, edit, places, false).ok_or(ScrollApplyDecline::Splice)?);
        }

        // The rows that are built: those that come in, and those that stay and are built again. Each group is
        // rows that follow one another, put where the rows of the frame shown that they replace were: the
        // places `from..to` of the rows of the list, which are none for rows that only come in.
        membership.rebuilt = replaced.len();
        let mut groups: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        for (row, _) in &replaced {
            let place = row - list.rows.start;
            match groups.last_mut() {
                Some((replacing, rows)) if replacing.end == place => {
                    replacing.end += 1;
                    rows.end += 1;
                }
                _ => groups.push((place..place + 1, *row..*row + 1)),
            }
        }
        if prediction.rows.start < list.rows.start {
            let rows = prediction.rows.start..list.rows.start;
            match groups.first_mut() {
                Some((replacing, group)) if replacing.start == 0 => group.start = rows.start,
                _ => groups.insert(0, (0..0, rows)),
            }
        }
        if list.rows.end < prediction.rows.end {
            let rows = list.rows.end..prediction.rows.end;
            match groups.last_mut() {
                Some((replacing, group)) if replacing.end == runs.len() => group.end = rows.end,
                _ => groups.push((runs.len()..runs.len(), rows)),
            }
        }
        for (replacing, rows) in groups {
            if !replacing.is_empty() {
                let count = replacing.len();
                let first_row = list.rows.start + replacing.start;
                let parts: Vec<RowPart> =
                    replaced.iter().filter(|(row, _)| (first_row..first_row + count).contains(row)).map(|(_, part)| part.clone()).collect();
                let edit = RunEdit { from: first_run + replacing.start, removed: count, added: Vec::new(), by_position: false };
                let places = PlaceEdit { list: list.id, from: replacing.start, removed: count, added: Vec::new() };
                let footprint = (pre[replacing.start]..pre[replacing.end], paint[replacing.start]..paint[replacing.end]);
                membership.removals.push(self.plan_removal(&parts, footprint, edit, places, true).ok_or(ScrollApplyDecline::Splice)?);
            }
            membership.groups.push(RowsIn {
                list: list.id,
                rows,
                at: (pre[replacing.start], paint[replacing.start]),
                runs_from: first_run + replacing.start,
                places_from: replacing.start,
            });
        }
        Ok((moves, thumbs, membership))
    }

    /// How the run at `index` is put `shift` further: made from its recording, and checked before anything is written.
    /// `places` is, for a root of a `div`, where the frame holds each of its hitboxes, made when a root needs it: a root
    /// whose hitboxes are in the range its run holds, in order, is put by the range as a row of a list is.
    fn plan_run_move(
        &self,
        index: usize,
        run: &ScrollRun,
        shift: Point<Pixels>,
        places: Option<&OnceCell<FxHashMap<HitboxId, usize>>>,
    ) -> Result<ScrollMove, ScrollApplyDecline> {
        let total = run.delta + shift;
        let source = self.peek_element_state(&run.id, |state: &RetainedState| {
            state.scroll_source().or_else(|| state.is_recorded_culled().then(ScrollSource::nothing))
        });
        let source = source.flatten().ok_or(ScrollApplyDecline::Recording)?;
        if source.operations.len() != run.ops.len() {
            return Err(ScrollApplyDecline::Operations);
        }
        let clip = self.replay_clip(&run.paint_mask);
        let hitboxes = &self.rendered_frame.hitboxes;
        let by_range = places.is_none()
            || hitboxes.get(run.hitboxes.clone()).is_some_and(|held| {
                held.len() == run.hitbox_ids.len() && held.iter().zip(&run.hitbox_ids).all(|(hitbox, id)| hitbox.id == *id)
            });
        let hitbox_at = match places.filter(|_| !by_range) {
            None => {
                if source.hitboxes.hitboxes.len() != run.hitboxes.len() {
                    return Err(ScrollApplyDecline::Hitboxes);
                }
                for (recorded, shown) in source.hitboxes.hitboxes.iter().zip(&hitboxes[run.hitboxes.clone()]) {
                    if recorded.id != shown.id || (recorded.unclipped && !total.is_zero()) {
                        return Err(ScrollApplyDecline::Hitboxes);
                    }
                }
                None
            }
            Some(places) => {
                if source.hitboxes.hitboxes.len() != run.hitbox_ids.len() {
                    return Err(ScrollApplyDecline::Hitboxes);
                }
                let places = places.get_or_init(|| self.hitbox_places());
                let mut at = Vec::with_capacity(run.hitbox_ids.len());
                for (recorded, id) in source.hitboxes.hitboxes.iter().zip(&run.hitbox_ids) {
                    match places.get(id) {
                        Some(ix) if recorded.id == *id && !(recorded.unclipped && !total.is_zero()) => at.push(*ix),
                        _ => return Err(ScrollApplyDecline::Hitboxes),
                    }
                }
                Some(at)
            }
        };
        Ok(ScrollMove { run: index, total, source, clip, hitbox_at })
    }

    /// Where each thumb that the scroll moves is put, as the owner's bar would paint it.
    fn plan_thumb_moves(&self, prediction: &Prediction) -> Result<Vec<ThumbMove>, ScrollApplyDecline> {
        let shown = &self.rendered_frame.scroll;
        let mut thumbs = Vec::with_capacity(prediction.thumbs.len());
        for (index, bounds) in &prediction.thumbs {
            let quad = match (bounds, shown.thumbs[*index].paint) {
                (Some(bounds), ThumbPaint::Quad { op, bounds: painted, .. }) => {
                    let PaintOperation::Quad(old) = &self.rendered_frame.scene.paint_operations[op] else {
                        return Err(ScrollApplyDecline::Thumb);
                    };
                    // The quad is made as `device_quad` makes it: snapped to the device pixel, and
                    // placed by the offset the painted one had.
                    let offset = old.bounds.origin - self.snap_bounds(painted).origin;
                    let mut quad = *old;
                    quad.bounds = Bounds { origin: self.snap_bounds(*bounds).origin + offset, size: self.snap_bounds(*bounds).size };
                    Some((quad, *bounds))
                }
                (None, _) | (Some(_), ThumbPaint::Nothing) => None,
                (Some(_), ThumbPaint::Untracked) => return Err(ScrollApplyDecline::Thumb),
            };
            thumbs.push(ThumbMove { thumb: *index, quad });
        }
        Ok(thumbs)
    }

    /// Builds the rows of the plan that come in, as the list builds them, in the scratch frame: each is
    /// requested, laid out as a root of its own at the width the list gives its rows, and prepainted where
    /// the new position puts it; then they are painted, and what they left is taken out for the splice
    /// that puts it in the frame shown. Nothing of the frame shown is written. Declines when a row is not
    /// as the list measured it, when a row does what a recording cannot repeat, or when it is not a root
    /// that a scroll can put elsewhere.
    fn build_rows_in(
        &mut self,
        prediction: &Prediction,
        membership: &mut MembershipPlan,
        cx: &mut App,
    ) -> Result<Vec<RowsBuilt>, ScrollApplyDecline> {
        enum Step {
            Rows(RowsIn),
            Enter(EnterIn),
            Again(RunAgain),
        }
        let steps = mem::take(&mut membership.groups)
            .into_iter()
            .map(Step::Rows)
            .chain(mem::take(&mut membership.entering).into_iter().map(Step::Enter))
            .chain(mem::take(&mut membership.rebuilding).into_iter().map(Step::Again));
        let mut built = Vec::new();
        for step in steps {
            let rows = match step {
                Step::Rows(group) => self.build_row_group(prediction, group, cx),
                Step::Enter(group) => self.build_enter_group(prediction, group, cx),
                Step::Again(group) => self.build_run_again(prediction, group, cx),
            };
            match rows {
                Ok(rows) => built.push(rows),
                Err(decline) => {
                    self.forget_built(&built);
                    return Err(decline);
                }
            }
        }
        Ok(built)
    }

    /// What the rows of the groups built so far recorded is of a frame that is not shown.
    fn forget_built(&mut self, built: &[RowsBuilt]) {
        for rows in built {
            self.forget_recordings(rows.splice.recordings().to_vec());
        }
    }

    /// What the tree the platform has becomes when the rows are moved, taken out and put in, found before
    /// anything is written. None when no tree is built.
    fn plan_a11y_scroll(
        &self,
        prediction: &Prediction,
        shown: &[A11yShown],
        built: &[RowsBuilt],
    ) -> Result<Option<A11yScrollEdit>, ScrollApplyDecline> {
        if !self.a11y.is_active() {
            return Ok(None);
        }
        let list = self
            .rendered_frame
            .scroll
            .lists
            .iter()
            .find(|list| list.id == prediction.list)
            .ok_or(ScrollApplyDecline::Runs)?;
        let rows = match prediction.removes {
            true => list.rows.start.min(prediction.rows.start)..list.rows.end.max(prediction.rows.end),
            false => list.rows.clone(),
        };
        let mut edits = Vec::with_capacity(rows.len());
        for row in rows {
            let shown = shown.iter().find(|shown| shown.row == row);
            let built = built.iter().flat_map(|rows| &rows.a11y).find(|(built, _)| *built == row).map(|(_, parts)| parts);
            edits.push(match (shown, built) {
                (Some(A11yShown { parts, stays: Some(total), .. }), _) => {
                    A11yRowEdit { shown: Some(parts.clone()), fate: A11yFate::Moved(*total) }
                }
                (Some(A11yShown { parts, .. }), Some(built)) => {
                    A11yRowEdit { shown: Some(parts.clone()), fate: A11yFate::Built(built.clone()) }
                }
                (Some(A11yShown { parts, .. }), None) => A11yRowEdit { shown: Some(parts.clone()), fate: A11yFate::Gone },
                (None, Some(built)) => A11yRowEdit { shown: None, fate: A11yFate::Built(built.clone()) },
                (None, None) => return Err(ScrollApplyDecline::A11y),
            });
        }
        self.a11y.plan_scroll(edits, self.scale_factor).map(Some).ok_or(ScrollApplyDecline::A11y)
    }

    /// The recordings of rows built for a translate that is declined are of no frame: a frame built whole
    /// builds the rows again.
    fn forget_recordings(&mut self, recordings: Vec<((GlobalElementId, TypeId), Rc<Origin>)>) {
        for (key, origin) in recordings {
            origin.drop_placement();
            self.update_element_state(&key.0, |state: &mut RetainedState| state.forget_recording());
        }
    }

    fn build_row_group(&mut self, prediction: &Prediction, group: RowsIn, cx: &mut App) -> Result<RowsBuilt, ScrollApplyDecline> {
        let list = self
            .rendered_frame
            .scroll
            .lists
            .iter()
            .find(|list| list.id == prediction.list)
            .ok_or(ScrollApplyDecline::Runs)?;
        let entry = list.entry.as_ref().ok_or(ScrollApplyDecline::Row)?;
        let paint = entry.paint.clone().ok_or(ScrollApplyDecline::Row)?;
        let (render_item, prepaint, clip, content_width) =
            (entry.render_item.clone(), entry.prepaint.clone(), entry.clip, entry.content_width);
        let state = list.state.clone();
        let rows_origin = state.rows_origin().ok_or(ScrollApplyDecline::Row)?;
        let scrolled = crate::elements::round_to_device_half_up(prediction.scrolled, self.scale_factor);

        // What draw does before it builds: the rows are built as in the first pass of a frame, which records them.
        self.requested_autoscroll = None;
        let outside_pass = mem::replace(&mut self.draw_pass, 1);
        let scratch = self.begin_scratch(cx);
        // A row records what it gives the tree, which the translate writes into the tree of the frame shown.
        let a11y_scratch = scratch.a11y_was_active.then(|| self.a11y.begin_rows_scratch());
        let callbacks_from = self.next_frame_callbacks.borrow().len();
        let built = self.build_row_group_in(
            prediction.list,
            &group,
            (&state, &render_item, &prepaint, &paint),
            clip,
            content_width,
            point(rows_origin.x, rows_origin.y - scrolled),
            cx,
        );
        // What the rows cached in the scratch frame is not where the frame shown has it.
        let serial = self.building_serial();
        crate::view::remap_cached_views(&mut self.element_states, serial, &mut |_, _| false);
        if built.is_err() {
            let recordings = mem::take(&mut self.next_frame.retained_recordings);
            self.forget_recordings(recordings);
        }
        // What the rows asked for the next frame is not asked of the frame that follows, which builds them again.
        let callbacks = callbacks_from..self.next_frame_callbacks.borrow().len();
        self.forget_frame_callbacks(&[callbacks]);
        // The scratch frame laid out some of the rows of the page: the nodes of the others are not garbage.
        self.clear_scratch_pass(scratch.layouts, cx, false);
        if let Some(saved) = a11y_scratch {
            self.a11y.end_rows_scratch(saved);
        }
        self.a11y.resume(scratch.a11y_was_active);
        self.draw_pass = outside_pass;
        built
    }

    /// Builds the children of a `div` scroller that come in, as the scroller would build them, in the scratch frame: each is
    /// requested and laid out as a root of its own in what the commit says (and declined when it comes out otherwise), and
    /// prepainted where the scroll puts it, handed to the stacking context that holds the root they come in beside, which
    /// paints it; then what they left is taken out for the splice that puts it in the frame shown next to that root. Nothing of
    /// the frame shown is written.
    fn build_enter_group(&mut self, prediction: &Prediction, group: EnterIn, cx: &mut App) -> Result<RowsBuilt, ScrollApplyDecline> {
        // The roots were laid out as roots, which is not the layout of the page they are put in.
        self.build_roots_in_scratch(true, cx, |window, cx| {
            window.build_enter_group_in(prediction.list, prediction.shift, &prediction.entering[group.group], &group, cx)
        })
    }

    /// Runs `build`, which builds roots of a `div` scroller for a translate in the scratch frame, and leaves the window as it was but for
    /// the layout nodes the roots asked for. `laid_out_as_roots` says that the roots were laid out as roots of their own and not onto the nodes
    /// they have in the page. What the roots asked for the next frame is not asked of the frame that follows, which builds them again.
    pub(super) fn build_roots_in_scratch(
        &mut self,
        laid_out_as_roots: bool,
        cx: &mut App,
        build: impl FnOnce(&mut Self, &mut App) -> Result<RowsBuilt, ScrollApplyDecline>,
    ) -> Result<RowsBuilt, ScrollApplyDecline> {
        self.requested_autoscroll = None;
        let outside_pass = mem::replace(&mut self.draw_pass, 1);
        let scratch = self.begin_scratch(cx);
        let callbacks_from = self.next_frame_callbacks.borrow().len();
        let built = build(self, cx);
        let serial = self.building_serial();
        crate::view::remap_cached_views(&mut self.element_states, serial, &mut |_, _| false);
        if built.is_err() {
            let recordings = mem::take(&mut self.next_frame.retained_recordings);
            self.forget_recordings(recordings);
        }
        let callbacks = callbacks_from..self.next_frame_callbacks.borrow().len();
        self.forget_frame_callbacks(&[callbacks]);
        if laid_out_as_roots {
            self.layout_engine_mut().mark_computed_unplaced();
        }
        self.clear_scratch_pass(scratch.layouts, cx, false);
        self.a11y.resume(scratch.a11y_was_active);
        self.draw_pass = outside_pass;
        built
    }

    fn build_enter_group_in(
        &mut self,
        div: ScrollerId,
        shift: Point<Pixels>,
        entering: &ScrollEntering,
        group: &EnterIn,
        cx: &mut App,
    ) -> Result<RowsBuilt, ScrollApplyDecline> {
        debug_assert!(!self.a11y.is_active(), "the roots are built in a scratch frame, which the accessibility tree is suspended in");
        let prepaint_start = self.prepaint_index();
        let saved = self.enter_surroundings_in(group.around.layout_scope, &group.around.surroundings);
        let drawn = self.draw_entering(div, shift, entering, group, cx);
        self.leave_surroundings(saved);
        let (effects, prepaint_end, paint_start, paint_end) = drawn?;

        let after = self.effects().without_root_escapes(&effects);
        if effects.reasons(&after) != 0 || self.redraw_before_present || self.requested_autoscroll.is_some() {
            return Err(ScrollApplyDecline::Effects);
        }
        let mut runs = self.scroll_patch_end_entering();
        let children = &entering.children;
        if runs.len() != children.len() || runs.iter().zip(children).any(|(run, child)| run.id.last() != Some(&child.id) || !run.lifted) {
            return Err(ScrollApplyDecline::Row);
        }
        for run in &runs {
            if self.peek_element_state(&run.id, |state: &RetainedState| state.is_scroll_movable()) != Some(true) {
                return Err(ScrollApplyDecline::Row);
            }
        }
        let (hitboxes_at, operations_at) = (group.at.prepaint[HITBOXES], group.at.paint[OPERATIONS]);
        for run in &mut runs {
            run.hitboxes = run.hitboxes.start + hitboxes_at..run.hitboxes.end + hitboxes_at;
            run.ops = run.ops.start + operations_at..run.ops.end + operations_at;
        }
        let operations = mem::take(&mut self.next_frame.scene.paint_operations);
        let edit = RunEdit { from: group.runs_from, removed: 0, added: runs, by_position: true };
        let splice = self
            .plan_lifted_insertion(&group.at, group.anchor, &prepaint_start..&prepaint_end, &paint_start..&paint_end, operations, edit, group.lift_z)
            .ok_or(ScrollApplyDecline::Splice)?;
        // The roots that a patch repaints hang off the node their parent's own node is, as the roots of the frame built whole do.
        Ok(RowsBuilt {
            splice,
            patchable: self.next_frame.patchable.drain().collect(),
            relocated: self.next_frame.relocated.drain().collect(),
            rows: children.len(),
            // A `div` scroller is held whole while a screen reader is on (`Window::div_verdict`).
            a11y: Vec::new(),
            dispatch_parent: Some(group.at.dispatch_parent),
        })
    }

    /// Lays out, prepaints and paints the children of `entering` in the window as the neighbor's surroundings left it.
    fn draw_entering(
        &mut self,
        div: ScrollerId,
        shift: Point<Pixels>,
        entering: &ScrollEntering,
        group: &EnterIn,
        cx: &mut App,
    ) -> Result<(Effects, PrepaintStateIndex, PaintIndex, PaintIndex), ScrollApplyDecline> {
        // The neighbor was prepainted inside the lift it is handed to the context by, which the surroundings count.
        self.lifts_open = self.lifts_open.checked_sub(1).ok_or(ScrollApplyDecline::Row)?;
        self.invalidator.set_phase(DrawPhase::Prepaint);
        let before = self.effects();
        let mut elements = Vec::with_capacity(entering.children.len());
        let mut origins = Vec::with_capacity(entering.children.len());
        for child in &entering.children {
            let available = child.available_space(self).ok_or(ScrollApplyDecline::Row)?;
            let mut element = (child.build)(self, cx);
            let measured = element.layout_as_root_unsnapped(available, self, cx);
            if (measured.width - child.size.width).abs() > px(0.01) || (measured.height - child.size.height).abs() > px(0.01) {
                return Err(ScrollApplyDecline::Height);
            }
            // The layout of the page puts the root where the frame shown has it, less how far the window is from layout there. The
            // scroll anchor of the next layout is picked from that box, as it is in a frame built whole.
            let page = child.page_origin(self, &group.scroller, group.layout_to_window).ok_or(ScrollApplyDecline::Row)?;
            let origin = child.window_origin(page, self.scale_factor, group.layout_to_window);
            if child.scrolls {
                let offset = *group.offset.borrow();
                let layout_id = self.layout_engine().last_computed().expect("the root of a child was just laid out");
                self.layout_engine_mut().note_entered_origin(layout_id, page, &group.offset, offset);
            }
            origins.push(origin);
            elements.push(element);
        }
        // The layout the children ran is not one nested in what they paint.
        let effects = before.counting_layout_runs_of(&self.effects());
        self.scroll_patch_begin_entering(div);
        let hitboxes_start = self.next_frame.hitboxes.len();
        for ((child, element), origin) in entering.children.iter().zip(&mut elements).zip(origins) {
            let origin = if child.scrolls { origin + shift } else { origin };
            // Where the page puts the root is not on a device pixel: it is painted on the one the origin rounds to, and what it reports of
            // its box and snaps its edges from is the origin itself, as a row of a list is placed.
            self.with_fractional_element_origin(origin, |window| {
                window.with_positioned_frame(|window| {
                    let root = element.downcast_mut::<crate::Retained>().is_some_and(|root| root.is_relocatable());
                    let mut ticket = window.begin_lift();
                    element.prepaint(window, cx);
                    window.scroll_patch_note_lifted_child(&mut ticket, root, group.lift_z);
                    let handed = mem::replace(element, crate::Empty.into_any_element());
                    window.finish_lift(ticket, group.lift_z, handed);
                })
            });
            if self.take_autoscroll().is_some() {
                return Err(ScrollApplyDecline::Effects);
            }
        }
        let mut lifted = self.end_stacking_context(hitboxes_start);
        if lifted.len() != elements.len() || lifted.iter().any(|entry| entry.z != group.lift_z) {
            return Err(ScrollApplyDecline::Row);
        }
        let prepaint_end = self.prepaint_index();
        let (paint_start, paint_end) = self.paint_lifted_in_scratch(lifted, cx)?;
        Ok((effects, prepaint_end, paint_start, paint_end))
    }

    /// Paints what the roots of the scratch frame handed to the stacking context they were prepainted in, as the context paints it, and
    /// says where the paint begins and ends. The scratch frame has no node open where the context is: the node the context paints the
    /// roots from is a stand-in, made after what the roots prepainted and taken out of the frame with it. A root that registered a tab
    /// stop is declined: where the context puts it in the tab order is not told by a frame of the roots alone.
    pub(super) fn paint_lifted_in_scratch(&mut self, mut lifted: Vec<LiftedElement>, cx: &mut App) -> Result<(PaintIndex, PaintIndex), ScrollApplyDecline> {
        self.invalidator.set_phase(DrawPhase::Paint);
        let paint_start = self.paint_index();
        let context_node = self.next_frame.dispatch_tree.push_node();
        self.begin_lift_paint();
        for entry in &mut lifted {
            self.paint_lifted(entry, context_node, cx);
        }
        let log = self.next_frame.tab_stops.paint_index();
        self.end_lift_paint(log..log);
        self.next_frame.dispatch_tree.pop_node();
        let paint_end = self.paint_index();
        if !self.next_frame.tab_stops.insertion_history.is_empty() {
            return Err(ScrollApplyDecline::Row);
        }
        Ok((paint_start, paint_end))
    }

    fn build_row_group_in(
        &mut self,
        list: ScrollerId,
        group: &RowsIn,
        (state, render_item, prepaint, paint): (&ListState, &Rc<RefCell<crate::elements::RenderItemFn>>, &Rc<RowSurroundings>, &Rc<RowSurroundings>),
        clip: ContentMask<Pixels>,
        content_width: Pixels,
        origin: Point<Pixels>,
        cx: &mut App,
    ) -> Result<RowsBuilt, ScrollApplyDecline> {
        let prepaint_start = self.prepaint_index();
        let saved = self.enter_surroundings_in(prepaint.layout_scope, &prepaint.surroundings);
        let prepainted = self.prepaint_rows(list, group, state, render_item, clip, content_width, origin, cx);
        self.leave_surroundings(saved);
        let (mut elements, effects, prepaint_places) = prepainted?;
        let prepaint_end = self.prepaint_index();

        let saved = self.enter_surroundings_in(paint.layout_scope, &paint.surroundings);
        self.invalidator.set_phase(DrawPhase::Paint);
        let paint_start = self.paint_index();
        let mut paint_places = Vec::with_capacity(elements.len());
        for row in &mut elements {
            paint_places.push(self.paint_place());
            row.element.paint(self, cx);
        }
        let paint_end = self.paint_index();
        self.leave_surroundings(saved);

        let after = self.effects().without_root_escapes(&effects);
        if effects.reasons(&after) != 0 || self.redraw_before_present || self.requested_autoscroll.is_some() {
            return Err(ScrollApplyDecline::Effects);
        }
        let mut runs = self.scroll_patch_end_rows();
        let rows = group.rows.clone();
        if runs.len() != rows.len() || runs.iter().zip(rows.clone()).any(|(run, row)| run.row != row) {
            return Err(ScrollApplyDecline::Row);
        }
        for run in &runs {
            if self.peek_element_state(&run.id, |state: &RetainedState| state.is_scroll_movable()) != Some(true) {
                return Err(ScrollApplyDecline::Row);
            }
        }
        let (hitboxes_at, operations_at) = (group.at.0[HITBOXES], group.at.1[OPERATIONS]);
        for run in &mut runs {
            run.hitboxes = run.hitboxes.start + hitboxes_at..run.hitboxes.end + hitboxes_at;
            run.ops = run.ops.start + operations_at..run.ops.end + operations_at;
        }
        let a11y = match self.a11y.is_active() {
            true => runs
                .iter()
                .map(|run| {
                    self.peek_element_state(&run.id, |state: &RetainedState| state.a11y_parts())
                        .flatten()
                        .map(|parts| (run.row, parts))
                        .ok_or(ScrollApplyDecline::A11y)
                })
                .collect::<Result<Vec<_>, _>>()?,
            false => Vec::new(),
        };
        let operations = mem::take(&mut self.next_frame.scene.paint_operations);
        let dispatch_parent = prepaint.dispatch_parent().get();
        let edit = RunEdit { from: group.runs_from, removed: 0, added: runs, by_position: false };
        // Where each of the rows begins once the splice is made: the places of the scratch frame, from where the
        // rows are put.
        let added = prepaint_places
            .iter()
            .zip(&paint_places)
            .map(|(pre, paint)| {
                (
                    std::array::from_fn(|field| group.at.0[field] + pre[field]),
                    std::array::from_fn(|field| group.at.1[field] + paint[field]),
                )
            })
            .collect();
        let places = PlaceEdit { list: group.list, from: group.places_from, removed: 0, added };
        let splice = self
            .plan_insertion(
                (&group.at.0, &group.at.1),
                dispatch_parent,
                &prepaint_start..&prepaint_end,
                &paint_start..&paint_end,
                operations,
                edit,
                Some(places),
            )
            .ok_or(ScrollApplyDecline::Splice)?;
        Ok(RowsBuilt {
            splice,
            patchable: self.next_frame.patchable.drain().collect(),
            relocated: self.next_frame.relocated.drain().collect(),
            rows: rows.len(),
            dispatch_parent: None,
            a11y,
        })
    }

    /// Requests and lays out each of the rows of `group` as the list does, and prepaints them one after the
    /// other at the places the new position gives them. `origin` is where the top of the rows is at the new
    /// position, from the first.
    fn prepaint_rows(
        &mut self,
        list: ScrollerId,
        group: &RowsIn,
        state: &ListState,
        render_item: &Rc<RefCell<crate::elements::RenderItemFn>>,
        clip: ContentMask<Pixels>,
        content_width: Pixels,
        origin: Point<Pixels>,
        cx: &mut App,
    ) -> Result<(Vec<RowIn>, Effects, Vec<[usize; FIELDS]>), ScrollApplyDecline> {
        self.invalidator.set_phase(DrawPhase::Prepaint);
        let before = self.effects();
        let available = size(AvailableSpace::Definite(content_width), AvailableSpace::MinContent);
        let mut elements = Vec::with_capacity(group.rows.len());
        for row in group.rows.clone() {
            let (stored, top) = state.measured_row(row).ok_or(ScrollApplyDecline::Row)?;
            let mut element = (render_item.borrow_mut())(row, self, cx);
            let measured = element.layout_as_root_unsnapped(available, self, cx);
            if measured != stored {
                return Err(ScrollApplyDecline::Height);
            }
            elements.push(RowIn { row, top, element });
        }
        // The layout the rows ran is not one nested in what they paint.
        let effects = before.counting_layout_runs_of(&self.effects());
        self.scroll_patch_begin_list(list);
        let mut places = Vec::with_capacity(elements.len());
        for row in &mut elements {
            places.push(self.prepaint_place());
            let at = point(origin.x, origin.y + row.top);
            self.with_exact_hit_mask(Some(clip), |window| {
                window.scroll_patch_row(row.row);
                row.element.prepaint_at_fractional(at, window, cx);
            });
            if self.take_autoscroll().is_some() {
                return Err(ScrollApplyDecline::Effects);
            }
        }
        Ok((elements, effects, places))
    }

    fn write_scroll_moves(
        &mut self,
        moves: Vec<ScrollMove>,
        thumbs: Vec<ThumbMove>,
        membership: MembershipPlan,
        built: Vec<RowsBuilt>,
        a11y: Option<A11yScrollEdit>,
        prediction: &Prediction,
        cx: &mut App,
    ) {
        let scale_factor = self.scale_factor;
        let mut roots = Vec::with_capacity(moves.len());
        for run in &mut self.rendered_frame.scroll.runs {
            run.unpainted = false;
        }
        self.damage.begin(&self.rendered_frame.scene);
        // What the rows paint before and after, which is the damage unless the translate is a shift of the list's
        // pixels: then it is told to the ledger as that, with the rest of the scene that is not a copy.
        let shift = ShiftPlan::new(self, &moves, prediction);
        let mut moved_extents = Vec::new();
        let mut moved_ranges = Vec::with_capacity(moves.len());
        for movement in moves {
            let frame = &mut self.rendered_frame;
            let run = &mut frame.scroll.runs[movement.run];
            let (before, after) = (run.delta.scale(scale_factor), movement.total.scale(scale_factor));
            // A root that is clipped away where it was and where it goes is left as it is: what the frame holds of
            // it is clipped away and draws nothing, and the move to where it is clipped away writes the same. The
            // total it is put at when it comes in is made from its recording, so nothing of the stale operations
            // is carried.
            let hidden = run.is_clipped_away_at(&movement.source, before, &movement.clip)
                && run.is_clipped_away_at(&movement.source, after, &movement.clip);
            if hidden {
                debug_assert!(
                    frame.scene.paint_operations[run.ops.clone()].iter().all(PaintOperation::changes_no_pixel_or_order),
                    "the frame holds operations of a root that is clipped away that change the picture"
                );
                debug_assert!(
                    crate::scene::operations_are_balanced(&frame.scene.paint_operations[run.ops.clone()]),
                    "a root's operations open what they close"
                );
                run.unpainted = true;
            } else {
                moved_extents.extend(frame.scene.paint_operations[run.ops.clone()].iter().map(PaintOperation::extent));
                TranslatedOperations::new(&movement.source.operations, after, &movement.clip)
                    .overwrite(&mut frame.scene.paint_operations[run.ops.clone()]);
                moved_extents.extend(frame.scene.paint_operations[run.ops.clone()].iter().map(PaintOperation::extent));
            }
            moved_ranges.push(run.ops.clone());
            let recorded = movement.source.hitboxes.hitboxes.iter();
            match &movement.hitbox_at {
                None => {
                    for (slot, recorded) in frame.hitboxes[run.hitboxes.clone()].iter_mut().zip(recorded) {
                        let mut moved = recorded.relocated(movement.total, &run.surroundings());
                        moved.parent = slot.parent;
                        *slot = moved;
                    }
                }
                Some(at) => {
                    for (ix, recorded) in at.iter().zip(recorded) {
                        let slot = &mut frame.hitboxes[*ix];
                        let mut moved = recorded.relocated(movement.total, &run.surroundings());
                        moved.parent = slot.parent;
                        *slot = moved;
                    }
                }
            }
            // The reach is where the root paints in the frame shown, and the next scroll is judged from this frame.
            let moved_by = movement.total - run.delta;
            run.reach = run.reach.map(|reach| Bounds::new(reach.origin + moved_by, reach.size));
            run.delta = movement.total;
            roots.push((run.id.clone(), movement.total, run.hook.is_some()));
        }
        for ix in &prediction.loose {
            let operation = &mut self.rendered_frame.scene.paint_operations[*ix];
            moved_extents.push(operation.extent());
            move_with_the_content(operation, prediction.shift.scale(scale_factor));
            moved_extents.push(operation.extent());
            moved_ranges.push(*ix..*ix + 1);
        }
        let shifted = shift
            .filter(|shift| shift.holds(&moved_extents))
            .and_then(|shift| Some((shift.residual(&self.rendered_frame.scene, moved_ranges)?, shift)));
        match shifted {
            Some((residual, shift)) => shift.report(&mut self.damage, residual),
            None => self.damage.add_extents(moved_extents),
        }

        let rows_removed = membership.removed as u64;
        self.scroll_patch.counters.rows_rebuilt += membership.rebuilt as u64;
        self.scroll_patch.counters.runs_rebuilt += membership.runs_rebuilt as u64;
        self.scroll_patch.counters.runs_uncovered += membership.runs_uncovered as u64;
        self.scroll_patch.counters.runs_apart += membership.runs_apart as u64;
        if rows_removed != 0 || !built.is_empty() {
            let mut splices = membership.removals;
            let mut units = Vec::new();
            for rows in built {
                self.scroll_patch.counters.rows_built += rows.rows as u64;
                let parent = rows.dispatch_parent;
                units.extend(rows.patchable.into_iter().map(|unit| (unit, parent)));
                self.rendered_frame.relocated.extend(rows.relocated);
                splices.push(rows.splice);
            }
            self.scroll_patch.counters.membership_frames += 1;
            self.scroll_patch.counters.rows_removed += rows_removed;
            self.splice_rows(splices);

            // After the splices, which forget the units of the rows they take out: a row that is built again
            // is taken out and put back. The rows hang off the dispatch node the list does, as the ones the
            // frame built whole do, wherever the splices left it.
            let dispatch_parent = self
                .rendered_frame
                .scroll
                .lists
                .iter()
                .find(|list| list.id == prediction.list)
                .and_then(|list| list.dispatch_parent().map(Cell::get))
                .flatten();
            for ((id, unit), parent) in units {
                use std::collections::hash_map::Entry;
                if let Some(unit) = &unit {
                    unit.dispatch_parent.set(parent.unwrap_or(dispatch_parent));
                }
                match self.rendered_frame.patchable.entry(id) {
                    Entry::Vacant(entry) => {
                        entry.insert(unit);
                    }
                    Entry::Occupied(mut entry) => {
                        entry.insert(None);
                    }
                }
            }
        }

        let mut bars = Vec::with_capacity(thumbs.len());
        for movement in thumbs {
            let thumb = &mut self.rendered_frame.scroll.thumbs[movement.thumb];
            if let Some((quad, bounds)) = movement.quad {
                let ThumbPaint::Quad { op, opacity, .. } = thumb.paint else {
                    unreachable!("a thumb that moves has the quad it painted")
                };
                thumb.paint = ThumbPaint::Quad { op, bounds, opacity };
                let written = PaintOperation::Quad(quad);
                self.damage.add_change(&self.rendered_frame.scene.paint_operations[op], &written);
                self.rendered_frame.scene.paint_operations[op] = written;
            }
            bars.push(thumb.moved.clone());
        }
        let translated = match prediction.div {
            Some(_) => self.write_div_moved(prediction, membership.scrolled_hitboxes),
            None => None,
        };
        let tab_stops = self.rendered_frame.tab_stops.tab_stop_count();
        if let Some(update) = a11y.and_then(|edit| self.a11y.apply_scroll(edit, tab_stops)) {
            self.platform_window.a11y_tree_update(update);
        }
        let frame = &mut self.rendered_frame;
        // After the splices, which move the operations of the roots that stay. The roots that were put in by them are
        // built, and none is flagged.
        let mut unpainted: Vec<Range<usize>> =
            frame.scroll.runs.iter().filter(|run| run.unpainted && !run.ops.is_empty()).map(|run| run.ops.clone()).collect();
        unpainted.sort_unstable_by_key(|range| range.start);
        frame.scene.rebuild_moved(&unpainted);
        self.scroll_patch.counters.roots_unpainted += unpainted.len() as u64;
        self.scroll_patch.counters.operations_unplayed += unpainted.iter().map(Range::len).sum::<usize>() as u64;
        self.damage.end(&frame.scene);
        frame.hitboxes_changed();
        if let Some(list) = frame.scroll.lists.iter_mut().find(|list| list.id == prediction.list) {
            list.scrolled = prediction.scrolled;
            if prediction.removes {
                list.rows = prediction.rows.clone();
            }
        }
        if !self.pointer_outside {
            self.mouse_hit_test = self.rendered_frame.hit_test(self.mouse_position, self.dom_hit_testing);
        }
        for moved in bars {
            moved(self, cx);
        }
        let mut hooked = Vec::with_capacity(roots.len());
        for (id, total, has_hook) in roots {
            let key = (id, TypeId::of::<RetainedState>());
            self.retained_state_mut(&key)
                .expect("a root that a scroll patch moves has its state")
                .scrolled_to(total);
            if has_hook {
                hooked.push(key.0);
            }
        }
        if let Some(moved) = self.scroll_patch.moved.clone() {
            moved(self, cx, prediction.shift, &hooked);
        }
        if let Some((owner, translation)) = translated {
            (owner.run)(self, cx, translation);
        }
    }

    /// The element id of the `nth` row run of the rendered frame.
    #[cfg(test)]
    pub(crate) fn scroll_run_id(&self, nth: usize) -> GlobalElementId {
        self.rendered_frame.scroll.runs[nth].id.clone()
    }

    /// The rows each list of the rendered frame shows.
    #[cfg(any(test, feature = "test-support"))]
    pub fn scroll_patch_rows(&self) -> Vec<Range<usize>> {
        self.rendered_frame.scroll.lists.iter().map(|list| list.rows.clone()).collect()
    }

    /// Whether the runs of the rendered frame are where a translate needs them: one for each row of
    /// each list, in order, each holding the hitboxes and operations its recording says, in the
    /// vectors of the frame, with no two sharing a place. Says what is not.
    #[cfg(any(test, feature = "test-support"))]
    pub fn check_scroll_runs(&self) -> Result<(), String> {
        let frame = &self.rendered_frame;
        let (mut hitboxes_end, mut ops_end) = (0, 0);
        for list in &frame.scroll.lists {
            let runs: Vec<&ScrollRun> = frame.scroll.runs_of(list.id).collect();
            if runs.len() != list.rows.len() {
                return Err(format!("list {:?} has {} rows and {} runs", list.id, list.rows.len(), runs.len()));
            }
            for (run, row) in runs.iter().zip(list.rows.clone()) {
                if run.row != row {
                    return Err(format!("the run of row {row} is of row {}", run.row));
                }
                if run.hitboxes.start < hitboxes_end || run.ops.start < ops_end {
                    return Err(format!("row {row}: hitboxes {:?} or operations {:?} are not after the run before", run.hitboxes, run.ops));
                }
                if run.hitboxes.end > frame.hitboxes.len() || run.ops.end > frame.scene.paint_operations.len() {
                    return Err(format!("row {row}: hitboxes {:?} of {} or operations {:?} of {} are out of the frame", run.hitboxes, frame.hitboxes.len(), run.ops, frame.scene.paint_operations.len()));
                }
                (hitboxes_end, ops_end) = (run.hitboxes.end, run.ops.end);
                // A row that has none is one a frame that was built twice left, or one that cannot be recorded:
                // the frame after is not a translate.
                let Some(source) = self.peek_element_state(&run.id, |state: &RetainedState| state.scroll_source()).flatten() else {
                    continue;
                };
                if source.operations.len() != run.ops.len() || source.hitboxes.hitboxes.len() != run.hitboxes.len() {
                    return Err(format!("row {row}: its run holds {} hitboxes and {} operations, its recording {} and {}", run.hitboxes.len(), run.ops.len(), source.hitboxes.hitboxes.len(), source.operations.len()));
                }
                for (recorded, shown) in source.hitboxes.hitboxes.iter().zip(&frame.hitboxes[run.hitboxes.clone()]) {
                    if recorded.id != shown.id {
                        return Err(format!("row {row}: the frame has the hitbox {:?} where the row recorded {:?}", shown.id, recorded.id));
                    }
                }
                let part = self
                    .peek_element_state(&run.id, |state: &RetainedState| state.frame_part(self))
                    .flatten()
                    .ok_or_else(|| format!("row {row}: its recording is not placed in the frame"))?;
                if part.paint.start.scene_index() != run.ops.start || part.paint.end.scene_index() != run.ops.end {
                    return Err(format!("row {row}: its recording says its operations are {}..{}, its run {:?}", part.paint.start.scene_index(), part.paint.end.scene_index(), run.ops));
                }
                if let Some(entry) = &list.entry {
                    let at = row - list.rows.start;
                    let (pre, paint) = (&entry.prepaint_places, &entry.paint_places);
                    if pre.len() != list.rows.len() + 1 || paint.len() != pre.len() {
                        return Err(format!("list {:?} has {} rows and {} places", list.id, list.rows.len(), pre.len()));
                    }
                    let within = |start: [usize; FIELDS], end: [usize; FIELDS], from: &[usize; FIELDS], to: &[usize; FIELDS]| {
                        (0..FIELDS).all(|field| from[field] <= start[field] && end[field] <= to[field])
                    };
                    if !within(part.prepaint.start.positions(), part.prepaint.end.positions(), &pre[at], &pre[at + 1])
                        || !within(part.paint.start.positions(), part.paint.end.positions(), &paint[at], &paint[at + 1])
                    {
                        return Err(format!(
                            "row {row}: its recording is {:?}..{:?} and {:?}..{:?}, the part of the frame its list says it has {:?}..{:?} and {:?}..{:?}",
                            part.prepaint.start.positions(), part.prepaint.end.positions(), part.paint.start.positions(), part.paint.end.positions(),
                            pre[at], pre[at + 1], paint[at], paint[at + 1],
                        ));
                    }
                }
                let recorded_hitboxes = part.prepaint.start.hitboxes_index..part.prepaint.end.hitboxes_index;
                if recorded_hitboxes != run.hitboxes {
                    return Err(format!("row {row}: its recording says its hitboxes are {recorded_hitboxes:?}, its run {:?}", run.hitboxes));
                }
            }
        }
        Ok(())
    }

    /// The rendered frame as text, in the forms a translate is compared with the frame built whole.
    fn scroll_trace(&mut self) -> ScrollPatchTrace {
        // `describe_frame` reads the frame being built.
        mem::swap(&mut self.rendered_frame, &mut self.next_frame);
        let scene = self.next_frame.scene.describe_primitives();
        let frame = self.describe_frame(false);
        mem::swap(&mut self.rendered_frame, &mut self.next_frame);
        let registries = self.scroll_patch.registries.as_ref().map_or_else(String::new, |describe| describe(self));
        let a11y = self.a11y.describe_shown();
        ScrollPatchTrace { scene, frame, registries, a11y }
    }

    /// Compares the frame a translate made with the frame built whole at the same instant.
    pub(crate) fn verify_scroll_patch(&mut self, patched: ScrollPatchTrace) {
        self.retained.counters.verified += 1;
        let built = self.scroll_trace();
        let mut differences = Vec::new();
        for (what, patched, built) in [
            ("the scene with its draw orders", &patched.scene, &built.scene),
            ("the frame", &patched.frame, &built.frame),
            ("what the owner keeps outside the frame", &patched.registries, &built.registries),
        ] {
            if patched != built {
                differences.push(format!("{what}\n{}", super::retained::first_difference(patched, built)));
            }
        }
        if patched.a11y != built.a11y {
            differences.push(format!(
                "the accessibility tree\n{}",
                super::retained::first_difference(patched.a11y.as_deref().unwrap_or("no tree"), built.a11y.as_deref().unwrap_or("no tree"))
            ));
        }
        if differences.is_empty() {
            return;
        }
        self.retained.counters.mismatches += 1;
        let message = format!(
            "a frame that translated the rows of a list differs from the frame built whole in {} places\n{}",
            differences.len(),
            differences.join("\n")
        );
        eprintln!("[retained] {message}");
        if self.retained.mismatches.len() < 32 {
            self.retained.mismatches.push(message);
        }
    }
}
