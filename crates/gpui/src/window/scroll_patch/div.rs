//! Scroll-only frames of a `div` scroller: the wheel moves the content of a scroller that is not a list, and the
//! frame that follows moves what its roots recorded and builds nothing, as it does for the rows of a list.
//!
//! A relocatable root painted inside a scroller is a run, as a row of a list is, numbered by the order the scroller
//! prepaints its children in. The scroller leaves a [`DivFrame`] in the frame: the offset it was built at, the clip
//! around its children, the children it culled (with where culling found each) and what it holds that no root does.
//! A frame that is a pure move of the scroller is one where every operation and hitbox of the content is in a run, or
//! is a hitbox of a plain element that moves with it, and every child that was culled stays culled where the move puts
//! it: anything else needs a build, and the frame is built whole (the causes under
//! [`ScrollPatchReason::NotRelocatable`]).
//!
//! **A culled root that comes into reach.** A child that is a relocatable root and was culled has a run with nothing in it
//! ([`Culled::run`]). When a scroll puts it where culling would keep it, and the owner knows how to build it
//! ([`Window::set_scroll_patch_builder`], [`crate::ScrollPatchBuilder::knows`]), the root is built again at the box it has, under the
//! surroundings captured at the root when it was culled and painted ([`DivFrame::captured`]: the root can be in any box of the scroller),
//! and put in the place of the empty run, as a row of a list that is built again is (`rebuild.rs`). A child that is not a root, or
//! the owner does not know, holds the frame as before ([`ScrollPatchCause::Entered`]).
//!
//! **A root whose recording runs out.** A root that is not culled is built again the same way when the scroll puts it where its
//! recording does not cover ([`ScrollMiss::Region`]) or under another clip ([`ScrollMiss::Clip`]), as a row of a list is: the scroller
//! keeps the surroundings of every root while a builder is installed, and the build records the root again around where it is now.

#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
use std::cell::{OnceCell, RefCell};

use super::*;
use crate::elements::snap_scroll_offset;
use crate::scene::Primitive;
use crate::TransformationMatrix;
use crate::ScrollHandle;
use crate::window::reach_is_apart_from_mask;

/// What a frame that moved the content of a scroller in place tells the owner of the scroller.
pub struct ScrollTranslation {
    /// How far the content moved.
    pub shift: Point<Pixels>,
    /// The roots the frame moved from their recordings: what they hold is moved with them, and what is between the
    /// scroller and them is not.
    pub roots: Vec<GlobalElementId>,
}

/// Tells the owner of a scroller that a frame moved its content in place, without building it (see
/// [`crate::InteractiveElement::on_scroll_translated`]).
#[derive(Clone)]
pub struct ScrollTranslated {
    /// Whether the owner can be told now. A translate that finds it cannot is declined before it writes anything
    /// ([`ScrollApplyDecline::Window`]), and the frame is built whole.
    pub ready: Rc<dyn Fn() -> bool>,
    pub run: Rc<dyn Fn(&mut Window, &mut App, ScrollTranslation)>,
}

/// What a scroller says of its prepaint to the frame it leaves, see [`Window::scroll_patch_end_div`].
pub(crate) struct DivScroll {
    /// The layout node of the scroller.
    pub(crate) layout: LayoutId,
    pub(crate) offset: Rc<RefCell<Point<Pixels>>>,
    pub(crate) handle: Option<ScrollHandle>,
    pub(crate) translated: Option<ScrollTranslated>,
    /// Its children are not painted in the order they are prepainted in, or are lifted into a stacking context.
    pub(crate) reorders: bool,
}

/// Where the children of a scroller begin in the frame being built.
pub(crate) struct DivMark {
    hitboxes: usize,
    stickies: u32,
    escapes: u32,
}

pub(crate) struct DivPaint {
    id: ScrollerId,
    start: usize,
}

/// What the content of a scroller painted that no root holds.
#[derive(Default)]
struct Loose {
    /// The operations (by place in the frame) that a scroll moves by the shift: see [`moves_with_the_content`].
    moves: Vec<usize>,
    /// How many paint something that stays where it is or that a scroll cannot say where it ends up.
    stuck: usize,
    /// A layer that is not empty or a widening of the groups is among them: the bounds it holds stay where they are.
    marks: bool,
}

/// Whether the operation is a quad or a shadow painted under the clip of the scroller, as a plain box of its content is:
/// a frame built at the new offset paints it the shift further, under the same clip, and in the same place in the order.
/// One painted under another mask or a transform is cut or placed by something that is not the scroller.
fn moves_with_the_content(operation: &PaintOperation, clip: &ContentMask<ScaledPixels>) -> bool {
    let plain = |mask: &ContentMask<ScaledPixels>, transformation: &TransformationMatrix, local_clip: &ContentMask<ScaledPixels>| {
        mask == clip && *transformation == TransformationMatrix::unit() && *local_clip == ContentMask::unbounded()
    };
    match operation {
        PaintOperation::Quad(quad) | PaintOperation::Primitive(Primitive::Quad(quad)) => {
            plain(&quad.content_mask, &quad.transformation, &quad.local_clip)
        }
        PaintOperation::Primitive(Primitive::Shadow(shadow)) => plain(&shadow.content_mask, &shadow.transformation, &shadow.local_clip),
        _ => false,
    }
}

/// Moves what [`moves_with_the_content`] says moves by `delta`, and leaves the clip around it where it is.
pub(super) fn move_with_the_content(operation: &mut PaintOperation, delta: Point<ScaledPixels>) {
    match operation {
        PaintOperation::Quad(quad) | PaintOperation::Primitive(Primitive::Quad(quad)) => {
            let mask = quad.content_mask;
            quad.translate(delta);
            quad.content_mask = mask;
        }
        PaintOperation::Primitive(Primitive::Shadow(shadow)) => {
            let mask = shadow.content_mask;
            shadow.translate(delta);
            shadow.content_mask = mask;
        }
        _ => unreachable!("only a quad or a shadow moves with the content"),
    }
}

/// Where culling looked for a child, in window space, and the clip it compared them with: what a scroll that moves the content has
/// to find still apart from the clip for culling to leave the child out of a frame built at the new offset.
pub(super) struct Reaches {
    reaches: Vec<Bounds<Pixels>>,
    mask: Bounds<Pixels>,
}

impl Reaches {
    /// What culling measures a child by: its box, and what is painted below it. A child that was not culled has both only when its box
    /// was clear of the clip and the owner said where the rest of it paints.
    const MEASURES: usize = 2;

    /// Whether culling would leave the child out of a frame that has the content moved by `shift`.
    fn stays_apart(&self, shift: Point<Pixels>) -> bool {
        self.reaches.iter().all(|reach| reach_is_apart_from_mask(self.mask, Bounds::new(reach.origin + shift, reach.size)))
    }

    fn shift(&mut self, shift: Point<Pixels>) {
        for reach in &mut self.reaches {
            reach.origin += shift;
        }
    }
}

/// A child that culling left out of the frame: what it measured it against, which a scroll that moves the content
/// has to find still apart from the clip.
pub(super) struct Culled {
    reaches: Reaches,
    /// The root of the child, when the child is a relocatable root that is the one run its culled prepaint left, and the scroller
    /// captured the surroundings it was prepainted in ([`DivFrame::captured`]).
    run: Option<GlobalElementId>,
}

/// The surroundings a culled root is prepainted and painted in, which a scroll that puts it into reach builds it in again. They are
/// those of the box that holds it, whichever box that is.
pub(super) struct CapturedRun {
    prepaint: Rc<RowSurroundings>,
    paint: Option<Rc<RowSurroundings>>,
    /// What culling measured the root against when it was kept, if it measured both ways: the scroll that puts the root clear of the clip
    /// leaves it as the frame built whole leaves a root that is replayed there, a run that paints nothing.
    reaches: Option<Reaches>,
}

impl DivFrame {
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn captured_ids(&self) -> impl Iterator<Item = &GlobalElementId> {
        self.captured.keys()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn culled_ids(&self) -> impl Iterator<Item = &GlobalElementId> {
        self.culled.iter().filter_map(|culled| culled.run.as_ref())
    }

    /// The surroundings the culled root `run` is prepainted and painted in, if the scroller captured both.
    pub(super) fn run_surroundings(&self, run: &GlobalElementId) -> Option<(Rc<RowSurroundings>, Rc<RowSurroundings>)> {
        let place = self.captured.get(run)?;
        Some((place.prepaint.clone(), place.paint.clone()?))
    }

    /// Whether culling would leave the root `run` out of a frame that has the content moved by `shift`, as far as the scroller knows.
    fn run_stays_apart(&self, run: &GlobalElementId, shift: Point<Pixels>) -> bool {
        let reaches = match self.culled.iter().find(|culled| culled.run.as_ref() == Some(run)) {
            Some(culled) => Some(&culled.reaches),
            None => self.captured.get(run).and_then(|place| place.reaches.as_ref()),
        };
        reaches.is_some_and(|reaches| reaches.stays_apart(shift))
    }
}

/// What culling tested for the child it is looking at, noted by [`Window::lies_outside_the_mask`].
#[derive(Default)]
pub(super) struct CullTrace {
    mask: Bounds<Pixels>,
    reaches: Vec<Bounds<Pixels>>,
}

impl CullTrace {
    pub(super) fn reset(&mut self) {
        self.reaches.clear();
    }

    pub(super) fn begin(&mut self, mask: Bounds<Pixels>) {
        self.mask = mask;
        self.reaches.clear();
    }

    pub(super) fn note(&mut self, reach: Bounds<Pixels>) {
        self.reaches.push(reach);
    }

    fn take(&mut self) -> Reaches {
        Reaches { reaches: mem::take(&mut self.reaches), mask: self.mask }
    }
}

/// Which phase of the frame the surroundings of a root are captured in.
#[derive(Clone, Copy)]
enum Place {
    Prepaint,
    Paint,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many times the surroundings of the roots of a scroller were captured, in the prepaint and in the paint.
    pub(crate) static RUN_CAPTURES: Cell<[u64; 2]> = const { Cell::new([0; 2]) };
}

/// Which child of a scroller is about to be prepainted, culled or not, see [`Window::scroll_patch_note_culled`] and
/// [`Window::scroll_patch_note_kept`].
pub(crate) struct ChildMark(Option<ChildRoot>);

struct ChildRoot {
    /// Where its entry is among the ones culling left out, if it was left out, and how many runs the frame had before it.
    culled: Option<usize>,
    runs: usize,
    /// The surroundings the child is prepainted in, captured when it is a relocatable root and a builder is installed.
    surroundings: Option<Rc<RowSurroundings>>,
    /// What culling measured a child that it kept against.
    reaches: Option<Reaches>,
}

/// A scroller that is a `div` as the frame shown has it.
pub(crate) struct DivFrame {
    pub(super) id: ScrollerId,
    offset: Rc<RefCell<Point<Pixels>>>,
    handle: Option<ScrollHandle>,
    translated: Option<ScrollTranslated>,
    /// The offset the content was built at, as prepaint left it.
    scrolled: Point<Pixels>,
    /// Where each root was prepainted and painted, for it to be built there when a scroll puts it into reach or its recording runs
    /// out of the region it was made for.
    captured: FxHashMap<GlobalElementId, CapturedRun>,
    /// The offset the surroundings were captured at, which the element offset in them is of.
    pub(super) captured_at: Point<Pixels>,
    /// The element offset around the scroller and the origin phase around its children, which with the scroll offset put the boxes of
    /// layout where the window has them (`Window::layout_unsnapped_bounds`).
    outer: Point<Pixels>,
    phase: Point<Pixels>,
    /// Where the layout of the page had the scroller then: the nodes of its content are placed from it, as it is of the same layout
    /// as `outer` and `phase`.
    place: ScrollerPlace,
    /// The clip around the children.
    clip: ContentMask<Pixels>,
    culled: Vec<Culled>,
    /// The hitboxes the content inserted that no root holds.
    unrooted: Vec<HitboxId>,
    /// The scene operations the children left where the scroller painted them, and where its stacking context painted
    /// the children that were lifted and are not roots: the runs that are among them are what is not unrooted.
    ops: Range<usize>,
    lifted_ops: Vec<Range<usize>>,
    /// Why the content is not only what the runs hold, if it is something else that cannot be moved in place.
    blocked: Option<ScrollPatchCause>,
    /// A splice of the frame moved what the range above are of.
    pub(super) stale: bool,
}

/// `range` once the operations of `part` are replaced by as many more or fewer (`by`), or `None` when it is not clear which of
/// its ends that moves: a range that holds part of the part.
fn moved_over(range: &Range<usize>, part: &Range<usize>, by: isize) -> Option<Range<usize>> {
    if range.end <= part.start {
        Some(range.clone())
    } else if range.start >= part.end {
        Some(shifted(range, by))
    } else if range.start <= part.start && part.end <= range.end {
        Some(range.start..(range.end as isize + by) as usize)
    } else {
        None
    }
}

impl DivFrame {
    /// The operations of `part` were replaced by as many more or fewer (`by`): the ranges the frame keeps of what its
    /// content painted follow, or the frame is stale when one of them holds a part of it.
    pub(super) fn splice_operations(&mut self, part: &Range<usize>, by: isize) {
        if by == 0 {
            return;
        }
        let moved: Option<Vec<Range<usize>>> =
            std::iter::once(&self.ops).chain(&self.lifted_ops).map(|range| moved_over(range, part, by)).collect();
        match moved {
            Some(moved) => {
                let mut moved = moved.into_iter();
                self.ops = moved.next().expect("the frame keeps the operations of its content");
                for (range, moved) in self.lifted_ops.iter_mut().zip(moved) {
                    *range = moved;
                }
            }
            None => self.stale = true,
        }
    }

    /// Whether the scroller is at another offset than the one its content was built at.
    pub(super) fn moved(&self) -> bool {
        *self.offset.borrow() != self.scrolled
    }
}

impl ScrollFrame {
    /// Notes that something that scrolls or paints in its own right opened inside the divs that are open: what they
    /// hold is not all rows or children.
    pub(super) fn mark_nested(&mut self) {
        for open in &mut self.open {
            open.nested |= open.div;
        }
    }

    fn div_of_open(&self) -> Option<&OpenList> {
        self.open.last().filter(|open| open.div)
    }
}

impl Window {
    /// How many sticky boxes were placed since the window was made that no root of a scroller placed: a scroller that places one among
    /// its children has them where its stuck offset is, which no translate says. A root that places one holds what it needs for a
    /// translate to say where it ends up ([`ScrollMiss::Unmovable`]).
    fn stickies_outside_roots(&self) -> u32 {
        self.retained.sticky.get().wrapping_sub(self.retained.sticky_in_roots.get())
    }

    /// A scroller that is a `div` begins to prepaint its children. `None` when the frame being built does not note it: its
    /// scroll patch is off, it only lays out, it is in a subtree that is recorded or culled.
    pub(crate) fn scroll_patch_begin_div(&mut self, id: ScrollerId) -> Option<DivMark> {
        if !self.scroll_patch_records() || self.is_recording_any_relocation() || self.is_culling() {
            return None;
        }
        let mark = DivMark {
            hitboxes: self.next_frame.hitboxes.len(),
            stickies: self.stickies_outside_roots(),
            escapes: self.escapes_prepainted(),
        };
        let frame = &mut self.next_frame.scroll;
        match frame.open.last() {
            Some(open) if open.id == id => {
                frame.runs.truncate(open.start);
                if let Some(open) = frame.open.last_mut() {
                    open.clipped = false;
                    open.anchored = false;
                }
            }
            _ => {
                frame.mark_nested();
                let start = frame.runs.len();
                frame.open.push(OpenList { id, start, div: true, nested: false, clipped: false, anchored: false, culled: Vec::new(), captured: FxHashMap::default(), lifted_hitboxes: Vec::new() });
            }
        }
        Some(mark)
    }

    pub(crate) fn scroll_patch_end_div(&mut self, mark: DivMark, div: DivScroll) {
        let clip = self.content_mask();
        let (stickies, escapes) = (self.stickies_outside_roots(), self.escapes_prepainted());
        let (viewport, scale_factor, mouse) = (self.viewport_size, self.scale_factor, self.mouse_position);
        let (element_offset, phase) = (self.element_offset(), self.element_origin_phase());
        let flow = mark.hitboxes..self.next_frame.hitboxes.len();
        let frame = &mut self.next_frame.scroll;
        let Some(open) = frame.open.pop() else {
            return;
        };
        let place = self.layout_engine_mut().scroller_place(div.layout, scale_factor);
        let frame = &mut self.next_frame.scroll;
        // What the content inserted that no root holds: the hitboxes of the elements between them.
        let held: FxHashSet<HitboxId> =
            frame.runs[open.start..].iter().filter(|run| run.list == open.id).flat_map(|run| run.hitbox_ids.iter().copied()).collect();
        let unrooted: Vec<HitboxId> = self.next_frame.hitboxes[flow]
            .iter()
            .map(|hitbox| hitbox.id)
            .chain(open.lifted_hitboxes.iter().copied())
            .filter(|id| !held.contains(id))
            .collect();
        let frame = &mut self.next_frame.scroll;
        let blocked = if open.nested || open.clipped {
            Some(ScrollPatchCause::Nested)
        } else if open.anchored {
            Some(ScrollPatchCause::Unrooted)
        } else if div.reorders || stickies != mark.stickies || escapes != mark.escapes {
            Some(ScrollPatchCause::Layered)
        } else {
            None
        };
        frame.viewport = viewport;
        frame.scale_factor = scale_factor;
        frame.mouse = mouse;
        let scrolled = *div.offset.borrow();
        let outer = element_offset - snap_scroll_offset(scrolled, scale_factor);
        frame.divs.retain(|earlier| earlier.id != open.id);
        frame.divs.push(DivFrame {
            id: open.id,
            offset: div.offset,
            handle: div.handle,
            translated: div.translated,
            scrolled,
            outer,
            phase,
            place,
            clip,
            captured: open.captured,
            captured_at: scrolled,
            culled: open.culled,
            unrooted,
            ops: 0..0,
            lifted_ops: Vec::new(),
            blocked,
            stale: false,
        });
    }

    /// An element pushed a content mask in prepaint. Under a scroller that is a `div`, outside every root, it clips what the
    /// scroller does not move: a quad or a root under it was recorded under the mask the clip of the scroller leaves, which is
    /// the clip of the scroller when the nested one covers all of it, and a translate would draw it past the edge of the
    /// nested one where a frame built whole cuts it. What a root records does not count: it is replayed under the mask around it.
    #[inline]
    pub(crate) fn scroll_patch_note_clip(&mut self) {
        if self.next_frame.scroll.open.is_empty() || self.is_recording_any_relocation() || self.is_culling() {
            return;
        }
        if let Some(open) = self.next_frame.scroll.open.last_mut().filter(|open| open.div) {
            open.clipped = true;
        }
    }

    /// An anchored element that is not deferred prepaints its children. It places them against the window (flipped and
    /// snapped to it), not against what the scroller moves, so a translate that moves what is in it by the shift puts it
    /// where a frame built whole does not: a scroller that holds one outside every root holds the translate. A deferred
    /// one is prepainted after the scrollers close, and what a root records is replayed where the root is put.
    #[inline]
    pub(crate) fn scroll_patch_note_anchored(&mut self) {
        if self.next_frame.scroll.open.is_empty() || self.is_recording_any_relocation() || self.is_culling() {
            return;
        }
        if let Some(open) = self.next_frame.scroll.open.last_mut().filter(|open| open.div) {
            open.anchored = true;
        }
    }

    /// The scroller begins to paint its children, which its frame (left by prepaint) holds the operations of.
    pub(crate) fn scroll_patch_begin_div_paint(&mut self, id: ScrollerId) -> Option<DivPaint> {
        if !self.scroll_patch_records() || !self.next_frame.scroll.divs.iter().any(|div| div.id == id) {
            return None;
        }
        self.next_frame.scroll.painting = Some(id);
        Some(DivPaint { id, start: self.next_frame.scene.len() })
    }

    pub(crate) fn scroll_patch_end_div_paint(&mut self, paint: DivPaint) {
        let end = self.next_frame.scene.len();
        self.next_frame.scroll.painting = None;
        if let Some(div) = self.next_frame.scroll.divs.iter_mut().find(|div| div.id == paint.id) {
            div.ops = paint.start..end;
        }
    }

    /// Whether the scroller being built is a `div`, whose roots take their reach.
    pub(crate) fn scroll_patch_in_div(&self) -> bool {
        self.next_frame.scroll.div_of_open().is_some()
    }

    /// What culling is about to test, if a scroller that is a `div` is open: the clip it compares with.
    pub(crate) fn scroll_patch_begin_cull(&mut self, mask: Bounds<Pixels>) -> bool {
        let tracing = self.next_frame.scroll.div_of_open().is_some();
        if tracing {
            self.next_frame.scroll.cull.begin(mask);
        }
        tracing
    }

    pub(crate) fn scroll_patch_note_cull_reach(&mut self, reach: Bounds<Pixels>) {
        self.next_frame.scroll.cull.note(reach);
    }

    /// A child of a scroller that is a `div` was prepainted and is about to be handed to a stacking context. A root has its
    /// own run; what is not a root paints where the context does, which the scroller keeps an eye on: the ids of what it
    /// inserted, and (when the context paints it, see [`Window::scroll_patch_lifted_painted`]) what it painted.
    ///
    /// What a root that is built in this frame hands to a stacking context of its own is the root's: its recording holds it
    /// (the root's run, which the paint of the root notes), and the operations it paints are numbered in the recording
    /// it is painted into, not in the frame.
    pub(crate) fn scroll_patch_note_lifted_child(&mut self, ticket: &mut LiftTicket, root: bool, z: i32) {
        if self.is_recording_any_relocation() {
            return;
        }
        if root {
            self.next_frame.scroll.note_lifted_runs(ticket.runs_start, z);
            // A root that a stacking context holds is built again inside the lift it was prepainted in, which the context paints.
            if self.scroll_patch_keeps_run_surroundings() && self.next_frame.scroll.runs.len() == ticket.runs_start + 1 {
                let frame = &mut self.next_frame.scroll;
                let (run, around) = (frame.runs[ticket.runs_start].id.clone(), frame.runs[ticket.runs_start].around.clone());
                if let (Some(around), Some(open)) = (around, frame.open.last_mut().filter(|open| open.div)) {
                    open.captured.insert(run, CapturedRun { prepaint: around.clone(), paint: Some(around), reaches: None });
                }
            }
            return;
        }
        let Some(open) = self.next_frame.scroll.open.last_mut().filter(|open| open.div) else {
            return;
        };
        open.lifted_hitboxes.extend(self.next_frame.hitboxes[ticket.hitboxes_start..].iter().map(|hitbox| hitbox.id));
        ticket.scroll_owner = Some(open.id);
    }

    /// The stacking context painted a lifted child of the scroller `owner` that is not a root, from the operation `start`.
    pub(crate) fn scroll_patch_lifted_painted(&mut self, owner: ScrollerId, start: usize) {
        let end = self.next_frame.scene.len();
        if let Some(div) = self.next_frame.scroll.divs.iter_mut().find(|div| div.id == owner) {
            div.lifted_ops.push(start..end);
        }
    }

    /// The child just tested was culled: where culling looked for it is what the scroller keeps of it. `root` says it is a
    /// relocatable root, whose surroundings are kept for a builder to build it in. The child is prepainted next, and
    /// [`Window::scroll_patch_note_child_root`] is told what came of it.
    pub(crate) fn scroll_patch_note_culled(&mut self, root: bool) -> ChildMark {
        let frame = &mut self.next_frame.scroll;
        if frame.cull.reaches.is_empty() || self.retained.relocation.is_some() {
            return ChildMark(None);
        }
        let reaches = frame.cull.take();
        let runs = frame.runs.len();
        let Some(open) = frame.open.last_mut().filter(|open| open.div) else {
            return ChildMark(None);
        };
        open.culled.push(Culled { reaches, run: None });
        let culled = open.culled.len() - 1;
        let surroundings = match (root && self.scroll_patch.builder.is_some(), self.next_frame.dispatch_tree.active_node_id()) {
            (true, Some(node)) => self.run_surroundings(Place::Prepaint, node),
            _ => None,
        };
        ChildMark(Some(ChildRoot { culled: Some(culled), runs, surroundings, reaches: None }))
    }

    /// Whether the roots of the scroller that is a `div` and is open are kept with the surroundings they are built in: the owner can
    /// build them ([`Window::set_scroll_patch_builder`]), and this is a frame that is noted.
    pub(crate) fn scroll_patch_keeps_run_surroundings(&self) -> bool {
        self.scroll_patch.builder.is_some()
            && self.next_frame.scroll.open.last().is_some_and(|open| open.div)
            && self.retained.relocation.is_none()
            && !self.is_culling()
    }

    /// A child of the scroller that is a `div` that culling did not leave out is about to be prepainted. `root` says it is a relocatable
    /// root, whose surroundings are kept for a builder to build it in when its recording runs out of its region. `tested` says culling
    /// looked at the child, and what it measured is what a scroll that puts the child clear of the clip is judged by.
    pub(crate) fn scroll_patch_note_kept(&mut self, root: bool, tested: bool) -> ChildMark {
        let runs = self.next_frame.scroll.runs.len();
        let surroundings = match (root, self.next_frame.dispatch_tree.active_node_id()) {
            (true, Some(node)) => self.run_surroundings(Place::Prepaint, node),
            _ => None,
        };
        let reaches = (tested && root).then(|| self.next_frame.scroll.cull.take()).filter(|reaches| reaches.reaches.len() == Reaches::MEASURES);
        ChildMark(Some(ChildRoot { culled: None, runs, surroundings, reaches }))
    }

    /// The child `mark` is of was prepainted: when it left exactly one run, that is its own (empty if it was culled, as the root was),
    /// which a scroll builds again where it is.
    pub(crate) fn scroll_patch_note_child_root(&mut self, mark: ChildMark) {
        let Some(child) = mark.0 else { return };
        let Some(prepaint) = child.surroundings else { return };
        let reaches = child.reaches;
        let frame = &mut self.next_frame.scroll;
        if frame.runs.len() != child.runs + 1 {
            return;
        }
        let run = frame.runs[child.runs].id.clone();
        if let Some(open) = frame.open.last_mut().filter(|open| open.div) {
            if let Some(culled) = child.culled.and_then(|entry| open.culled.get_mut(entry)) {
                culled.run = Some(run.clone());
            }
            open.captured.insert(run, CapturedRun { prepaint, paint: None, reaches });
        }
    }

    /// Whether the scroller paints its children now, and so keeps what the roots of a box are painted under.
    pub(crate) fn scroll_patch_keeps_run_paints(&self) -> bool {
        self.next_frame.scroll.painting.is_some()
    }

    /// The root `id` is about to be painted by the box that holds it, which the scroller that paints now keeps the surroundings
    /// of for the root to be built in.
    pub(crate) fn scroll_patch_note_run_painted(&mut self, id: &GlobalElementId, box_node: DispatchNodeId) {
        let Some(scroller) = self.next_frame.scroll.painting else { return };
        let kept = self.next_frame.scroll.divs.iter().find(|div| div.id == scroller).is_some_and(|div| div.captured.contains_key(id));
        if !kept {
            return;
        }
        let Some(paint) = self.run_surroundings(Place::Paint, box_node) else { return };
        if let Some(place) = self.next_frame.scroll.divs.iter_mut().find(|div| div.id == scroller).and_then(|div| div.captured.get_mut(id)) {
            place.paint = Some(paint);
        }
    }

    /// The surroundings of the box whose children are being prepainted or painted, shared by the roots of that box that culling
    /// leaves out. A box is told apart from the others of the frame by its node in the dispatch tree, which the caller says: the
    /// node that is open when the children begin and not the one that is open at the child, which is inside the child before it.
    fn run_surroundings(&mut self, place: Place, box_node: DispatchNodeId) -> Option<Rc<RowSurroundings>> {
        if let Some((held, surroundings)) = &self.next_frame.scroll.box_surroundings[place as usize]
            && *held == box_node
        {
            return Some(surroundings.clone());
        }
        #[cfg(any(test, feature = "test-support"))]
        RUN_CAPTURES.with(|captures| {
            let mut now = captures.get();
            now[place as usize] += 1;
            captures.set(now);
        });
        // The node a root's own nodes hang off is the open one of the splice that builds it (`EntryPoint`), and not what was open when the
        // surroundings were captured: there is none to keep.
        let surroundings = self.capture_row_surroundings_under(None)?;
        self.next_frame.scroll.box_surroundings[place as usize] = Some((box_node, surroundings.clone()));
        Some(surroundings)
    }

    /// Says that the scroller of `view` that is a `div` (or a list) was scrolled by something other than a list's own
    /// wheel: the next draw asks whether the frame it draws moves the content of the frame shown and builds nothing,
    /// as [`Window::note_list_scrolled`] says it for a list.
    pub fn note_scroll_moved(&mut self, view: EntityId) {
        self.note_list_scrolled(view);
    }

    /// Whether a scroller that is a `div` was scrolled since the frame shown was built.
    pub(super) fn a_div_scrolled(&self) -> bool {
        self.rendered_frame.scroll.divs.iter().any(DivFrame::moved)
    }

    /// The runs of the scroller `id` in the frame shown, with where the frame has each.
    fn div_runs(&self, id: ScrollerId) -> impl Iterator<Item = (usize, &ScrollRun)> {
        self.rendered_frame.scroll.runs.iter().enumerate().filter(move |(_, run)| run.list == id)
    }

    /// Sorts the operations in `range` that are not in one of `held` (the ranges of the runs, sorted) into what a scroll moves
    /// ([`Loose::moves`]) and what paints something it cannot move ([`Loose::stuck`]).
    fn loose_operations(&self, range: &Range<usize>, held: &[&Range<usize>], clip: &ContentMask<ScaledPixels>, loose: &mut Loose) {
        let operations = &self.rendered_frame.scene.paint_operations;
        let mut at = held.partition_point(|held| held.end <= range.start);
        for ix in range.clone() {
            while held.get(at).is_some_and(|held| held.end <= ix) {
                at += 1;
            }
            if held.get(at).is_some_and(|held| held.start <= ix) {
                continue;
            }
            let Some(operation) = operations.get(ix) else { continue };
            if moves_with_the_content(operation, clip) {
                loose.moves.push(ix);
                continue;
            }
            match operation.extent() {
                Extent::Nowhere => {}
                Extent::Mark => loose.marks |= !operation.changes_no_pixel_or_order(),
                _ => loose.stuck += 1,
            }
        }
    }

    pub(super) fn hitbox_places(&self) -> FxHashMap<HitboxId, usize> {
        self.rendered_frame.hitboxes.iter().enumerate().map(|(ix, hitbox)| (hitbox.id, ix)).collect()
    }

    /// Where the frame holds the hitboxes with these ids, for the few a translate looks for that no root's range says.
    fn hitboxes_with_ids(&self, ids: &[HitboxId]) -> FxHashMap<HitboxId, usize> {
        let wanted: FxHashSet<HitboxId> = ids.iter().copied().collect();
        let mut found = FxHashMap::with_capacity_and_hasher(ids.len(), Default::default());
        for (ix, hitbox) in self.rendered_frame.hitboxes.iter().enumerate() {
            if wanted.contains(&hitbox.id) {
                found.insert(hitbox.id, ix);
            }
        }
        found
    }

    /// Classifies the frame drawn after the scroll of a `div`, as [`Window::scroll_verdict`] does for a list.
    pub(super) fn div_verdict(&self, view: EntityId, cx: &App) -> Verdict {
        use ScrollPatchReason as Reason;

        let shown = &self.rendered_frame.scroll;
        let mut moved = shown.divs.iter().filter(|div| div.moved());
        let (first, second) = (moved.next(), moved.next());
        let translating = first.filter(|_| second.is_none()).map(|div| div.id);
        let mut gate = self.scroll_patch.gate.as_ref().and_then(|gate| gate(self, cx, translating));
        // A commit that only took children out, or put some in, is not an edit when every child that left is a root of the scroller and
        // every group that came in has a root of the scroller beside it that a stacking context holds.
        let mut leaving = Vec::new();
        let mut entering = Vec::new();
        if gate == Some(Reason::Edited)
            && let Some(removals) = self.scroll_patch.removals.as_ref().and_then(|removals| removals(self, cx, translating))
            && let Some(div) = translating.and_then(|id| shown.divs.iter().find(|div| div.id == id))
        {
            let runs: Vec<&ScrollRun> = self.div_runs(div.id).map(|(_, run)| run).collect();
            let roots: Option<Vec<GlobalElementId>> = removals
                .removed
                .iter()
                .map(|id| runs.iter().find(|run| run.id.last() == Some(id)).map(|run| run.id.clone()))
                .collect();
            let neighbors: Option<Vec<GlobalElementId>> = removals
                .entered
                .iter()
                .map(|group| {
                    let run = runs.iter().find(|run| run.id.last() == Some(&group.neighbor))?;
                    // The roots of the group are handed to the context the neighbor is handed to, which orders them by the z-index
                    // of the neighbor: a child that is ordered by another is not where a scroll puts it. A child that is a run of the
                    // scroller already is not one that came in.
                    let in_the_context = group.children.iter().all(|child| {
                        run.lift_z == Some(child.lift_z) && !runs.iter().any(|held| held.id.last() == Some(&child.id))
                    });
                    let stays = run.lifted && run.around.is_some() && !run.hitbox_ids.is_empty() && !group.children.is_empty() && in_the_context;
                    stays.then(|| run.id.clone())
                })
                .collect();
            if let (Some(roots), Some(neighbors)) = (roots, neighbors)
                && !(roots.is_empty() && neighbors.is_empty())
                && neighbors.iter().all(|neighbor| !roots.contains(neighbor))
            {
                leaving = roots;
                entering = removals.entered;
                gate = removals.gate;
            }
        }
        // A row that a patch repainted is shown as the patch painted it, and its recording is of the paint before.
        if self.scroll_patch.gate.is_none()
            || gate == Some(Reason::Other)
            || self.patch.recordings_stale
            || shown.viewport != self.viewport_size
            || shown.scale_factor != self.scale_factor
        {
            return Verdict::other();
        }
        let (Some(div), None) = (first, second) else {
            return Verdict::other();
        };
        if div.stale || shown.lists.iter().any(|list| list.state.scrolled() != list.scrolled) {
            return Verdict::other();
        }
        let offset = *div.offset.borrow();
        let in_range = div.handle.as_ref().is_some_and(|handle| {
            let max = handle.max_offset();
            offset.x >= -max.x && offset.y >= -max.y && offset.x <= px(0.) && offset.y <= px(0.)
        });
        if !in_range {
            return Verdict::other();
        }

        let mut held = Held::default();
        if gate == Some(Reason::Edited) || self.refreshing || self.views_other_than(view) {
            held.reason(Reason::Edited);
        }

        let (now, before) = (snap_scroll_offset(offset, self.scale_factor), snap_scroll_offset(div.scrolled, self.scale_factor));
        let shift = now - before;

        // A culled root that comes into reach is built where it is, if the owner knows how to build it; any other child that does holds the frame.
        // A root that leaves is taken out of the frame, whatever it comes to: it is not built.
        let mut rebuilding = Vec::new();
        let staying = div.culled.iter().filter(|culled| culled.run.as_ref().is_none_or(|run| !leaving.contains(run)));
        for culled in staying.filter(|culled| !culled.reaches.stays_apart(shift)) {
            match culled.run.as_ref().filter(|run| self.run_is_buildable(div, run, false, cx)) {
                Some(run) => rebuilding.push(run.clone()),
                None => held.cause(ScrollPatchCause::Entered),
            }
        }

        // A root with a sticky box in it is where the box is stuck, which is not a distance from its recording: it is put as the content moves
        // where every box moves with the content (none is stuck at the scrollport or pushed out by its parent before the scroll and after it),
        // and built where it is when one does not.
        let mut sticky_roots: Vec<(&GlobalElementId, bool)> = Vec::new();
        let mut stuck: Vec<GlobalElementId> = Vec::new();
        for (_, run) in self.div_runs(div.id).filter(|(_, run)| !leaving.contains(&run.id) && !rebuilding.contains(&run.id)) {
            if !self.peek_element_state(&run.id, |state: &RetainedState| state.is_sticky()).unwrap_or(false) {
                continue;
            }
            let clear = self.sticky_run_moves_with_the_content(run, shift);
            if !clear && self.run_is_buildable(div, &run.id, true, cx) {
                stuck.push(run.id.clone());
            } else {
                sticky_roots.push((&run.id, clear));
            }
        }
        rebuilding.extend(stuck);
        let mut apart = 0;
        let mut places: Vec<(&ScrollRun, Point<Pixels>, Result<(), ScrollMiss>)> = self
            .div_runs(div.id)
            .filter(|(_, run)| !leaving.contains(&run.id) && !rebuilding.contains(&run.id))
            .map(|(_, run)| {
                let total = run.delta + shift;
                let sticky_decided = sticky_roots.iter().any(|(id, clear)| **id == run.id && *clear);
                let place = self
                    .peek_element_state(&run.id, |state: &RetainedState| {
                        let reach = run.reach.map(|reach| Bounds::new(reach.origin + shift, reach.size));
                        state.would_place(total, &run.ambient, run.exact_clips, reach, sticky_decided)
                    })
                    .unwrap_or(Err(ScrollMiss::Unrecorded));
                let place = match place {
                    Err(ScrollMiss::Region(_)) if self.is_hidden_past_region(run, total, shift) => {
                        apart += 1;
                        Ok(())
                    }
                    place => place,
                };
                (run, total, place)
            })
            .collect();
        // A root whose recording does not cover where the scroll puts it, or whose clip is not the one it was recorded under, is built
        // there, as a row of a list is, when culling would keep it there. One that culling would leave out is not: nothing of it is in
        // reach, so what its recording lacks is not seen, and it is put where it is clipped away, as a frame built whole replays a root that
        // is culled. A culled one that stays apart is not built either: it is not in reach, and what it holds is not what is built.
        let mut uncovered: Vec<GlobalElementId> = Vec::new();
        places.retain_mut(|(run, _, place)| {
            if !matches!(place, Err(ScrollMiss::Region(_) | ScrollMiss::Clip)) {
                return true;
            }
            if div.run_stays_apart(&run.id, shift) {
                *place = Ok(());
                apart += 1;
                return true;
            }
            let sticky = sticky_roots.iter().any(|(id, _)| **id == run.id);
            let builds = !div.culled.iter().any(|culled| culled.run.as_ref() == Some(&run.id)) && self.run_is_buildable(div, &run.id, sticky, cx);
            if builds {
                uncovered.push(run.id.clone());
            }
            !builds
        });
        rebuilding.extend(uncovered.iter().cloned());
        if places.is_empty() && rebuilding.is_empty() {
            held.cause(ScrollPatchCause::NoRun);
        }
        for (_, _, place) in &places {
            match place {
                Ok(()) => {}
                Err(ScrollMiss::Unrecorded) => held.cause(ScrollPatchCause::NoRecording),
                Err(ScrollMiss::Unmovable) => held.cause(ScrollPatchCause::Unmovable),
                Err(ScrollMiss::Place) => held.reason(Reason::Place),
                Err(ScrollMiss::Region(UncoveredEdge::Top)) => held.cause(ScrollPatchCause::RegionTop),
                Err(ScrollMiss::Region(UncoveredEdge::Bottom)) => held.cause(ScrollPatchCause::RegionBottom),
                Err(ScrollMiss::Region(UncoveredEdge::Side)) => held.cause(ScrollPatchCause::RegionSide),
                Err(ScrollMiss::Clip) => held.reason(Reason::Clip),
            }
        }
        if let Some(blocked) = div.blocked {
            held.cause(blocked);
        }

        // Whatever the content painted that no root holds has to move with it, and only a hitbox of a plain
        // element and a quad or shadow of one do: the box moves, and the clip around it stays.
        let mut held_ops: Vec<&Range<usize>> = self.div_runs(div.id).map(|(_, run)| &run.ops).collect();
        held_ops.sort_by_key(|range| range.start);
        let clip = self.snapped_mask(div.clip);
        let mut loose = Loose::default();
        for range in std::iter::once(&div.ops).chain(&div.lifted_ops) {
            self.loose_operations(range, &held_ops, &clip, &mut loose);
        }
        if !loose.moves.is_empty() && loose.marks {
            loose.stuck += 1;
        }
        loose.moves.sort_unstable();
        loose.moves.dedup();
        if loose.stuck > 0 {
            held.cause(ScrollPatchCause::Unrooted);
        } else if !div.unrooted.is_empty() {
            let at = self.hitboxes_with_ids(&div.unrooted);
            let movable = div.unrooted.iter().all(|id| {
                at.get(id).is_some_and(|ix| {
                    let hitbox = &self.rendered_frame.hitboxes[*ix];
                    hitbox.content_mask == div.clip && hitbox.scrolled_by(shift).is_some()
                })
            });
            if !movable {
                held.cause(ScrollPatchCause::Unrooted);
            }
        }

        if self.mouse_position != shown.mouse {
            held.reason(Reason::Hover);
        }
        if self.a11y.is_active() {
            held.reason(Reason::A11y);
        }
        match gate {
            Some(Reason::ScrollAnimation) => held.reason(Reason::ScrollAnimation),
            Some(Reason::Thumb) => held.reason(Reason::Thumb),
            _ => {}
        }
        // The roots of a `div` are moved from their recordings, which are of the paint before what runs in a row.
        let runs_in_rows = self.scroll_patch.running.as_ref().is_some_and(|running| !running(self, cx).is_empty());
        if gate == Some(Reason::Clock) || self.scroll_patch.ticked || runs_in_rows {
            held.reason(Reason::Clock);
        }
        let thumbs = self.plan_thumbs(&mut held);

        if held.first().is_some() {
            return Verdict { held, prediction: None };
        }
        Verdict {
            held,
            prediction: Some(Prediction {
                list: div.id,
                scrolled: Pixels::ZERO,
                shift,
                removes: false,
                shown: 0..0,
                rows: 0..0,
                rebuilds: Vec::new(),
                deltas: places.into_iter().map(|(run, total, _)| (run.id.clone(), total)).collect(),
                loose: loose.moves,
                thumbs,
                div: Some(offset),
                entering,
                leaving,
                rebuilding,
                uncovered,
                apart,
            }),
        }
    }

    /// Whether the root `run` of the scroller `div` can be built where it is: the owner knows it, the scroller kept the surroundings it
    /// is built in, and it is not lifted into a stacking context unless `lifted` says that one may be (the sticky box of a scroller is).
    fn run_is_buildable(&self, div: &DivFrame, run: &GlobalElementId, lifted: bool, cx: &App) -> bool {
        self.scroll_patch.builder.as_ref().is_some_and(|builder| builder.knows(run, cx))
            && div.run_surroundings(run).is_some()
            && self.div_runs(div.id).any(|(_, held)| held.id == *run && (lifted || !held.lifted))
    }

    /// Whether every sticky box in the root `run` moves with the content from where the frame shown has it to where the content moved by
    /// `shift` puts it: it is as far from its natural place at both, which is none for a box that is not at the scrollport's edge (a
    /// box below the clip, one clear of the clip above it that the end of its parent pushes out). Only such a box is where the recording
    /// moved by the scroll puts it; one that is stuck to the scrollport or being pushed out is where the scroll puts it, which is a
    /// build. Whether the clip cuts it away is no matter: a box stuck at a line outside the clip is as far from where the content has
    /// it as a box stuck inside, and its bounds, hitboxes and the translation the owner is told are not what a move says. A root that
    /// noted no sticky box (it was replayed, or the frame was not noted) is not known to.
    fn sticky_run_moves_with_the_content(&self, run: &ScrollRun, shift: Point<Pixels>) -> bool {
        !run.stickies.is_empty() && run.stickies.iter().all(|placement| placement.moves_with_the_content(run.delta, run.delta + shift))
    }

    /// Whether a root of a `div` that the region of its recording does not cover at `total` may be put there all the
    /// same: it is clipped away where it is and where it goes, and so is everything that its recording left out (what
    /// culling and the glyph skips of the region omitted), which lies within the reach of the root. A build of the
    /// frame does not cull such a root either (its owner's outset reaches the overscan of the scroller), it paints it
    /// clipped away, so its operations and hitboxes are what the translate leaves. Not when the reach is not known.
    fn is_hidden_past_region(&self, run: &ScrollRun, total: Point<Pixels>, shift: Point<Pixels>) -> bool {
        let Some(reach) = run.reach else {
            return false;
        };
        let moved = Bounds::new(reach.origin + shift, reach.size);
        let apart = |mask: Bounds<Pixels>| {
            let mask = if mask.is_empty() { mask } else { mask.dilate(px(1.)) };
            reach_is_apart_from_mask(mask, reach) && reach_is_apart_from_mask(mask, moved)
        };
        if !apart(run.ambient.bounds) || !apart(run.paint_mask.bounds) {
            return false;
        }
        let Some(source) = self.peek_element_state(&run.id, |state: &RetainedState| {
            state.clips_fit_past_region(total, &run.ambient).then(|| state.scroll_source()).flatten()
        }).flatten() else {
            return false;
        };
        let clip = self.replay_clip(&run.paint_mask);
        let (before, after) = (run.delta.scale(self.scale_factor), total.scale(self.scale_factor));
        run.is_clipped_away_at(&source, before, &clip) && run.is_clipped_away_at(&source, after, &clip)
    }

    /// Where the owner of each bar of the frame shown puts its thumb at the new position, or what stops it.
    pub(super) fn plan_thumbs(&self, held: &mut Held) -> Vec<(usize, Option<Bounds<Pixels>>)> {
        let mut thumbs = Vec::new();
        for (index, thumb) in self.rendered_frame.scroll.thumbs.iter().enumerate() {
            if matches!(thumb.paint, ThumbPaint::Untracked) {
                held.cause(ScrollPatchCause::ThumbTrack);
                continue;
            }
            let drawn = match thumb.paint {
                ThumbPaint::Quad { bounds, .. } => Some(bounds),
                ThumbPaint::Nothing | ThumbPaint::Untracked => None,
            };
            match (thumb.plan)(self, drawn) {
                Ok(bounds) => thumbs.push((index, bounds)),
                Err(miss) => held.cause(miss.cause()),
            }
        }
        thumbs
    }

    /// How the content of the scroller of `prediction` moves, worked out and not written: the runs, the hitboxes no root
    /// holds and the thumbs.
    pub(super) fn plan_div_moves(
        &self,
        prediction: &Prediction,
    ) -> Result<(Vec<ScrollMove>, Vec<ThumbMove>, MembershipPlan), ScrollApplyDecline> {
        let div = self
            .rendered_frame
            .scroll
            .divs
            .iter()
            .find(|div| div.id == prediction.list)
            .ok_or(ScrollApplyDecline::Runs)?;
        if div.translated.as_ref().is_some_and(|owner| !(owner.ready)()) {
            return Err(ScrollApplyDecline::Window);
        }
        // Of every hitbox of the frame, which only a root that a stacking context took the hitboxes of, one that comes in, and
        // one that leaves need: the other roots are found by the range they hold.
        let places = OnceCell::new();
        let mut moves = Vec::new();
        let mut membership = MembershipPlan { runs_apart: prediction.apart, ..MembershipPlan::default() };
        for (index, run) in self.div_runs(div.id) {
            if prediction.leaving.contains(&run.id) {
                let part = self
                    .peek_element_state(&run.id, |state: &RetainedState| state.frame_part(self))
                    .flatten()
                    .ok_or(ScrollApplyDecline::Row)?;
                let edit = RunEdit { from: index, removed: 1, added: Vec::new(), by_position: true };
                let removal = self
                    .plan_root_removal(&part, run.lifted.then(|| places.get_or_init(|| self.hitbox_places())), edit, false, run.lifted.then_some(run.lift_z).flatten())
                    .ok_or(ScrollApplyDecline::Splice)?;
                membership.removals.push(removal);
                membership.removed += 1;
                continue;
            }
            if prediction.rebuilding.contains(&run.id) {
                let (removal, again) = self.plan_run_again(div, prediction, index, run, &places)?;
                membership.removals.push(removal);
                membership.rebuilding.push(again);
                membership.runs_rebuilt += 1;
                membership.runs_uncovered += usize::from(prediction.uncovered.contains(&run.id));
                continue;
            }
            moves.push(self.plan_run_move(index, run, prediction.shift, Some(&places))?);
        }
        if moves.is_empty() && membership.rebuilding.is_empty() {
            return Err(ScrollApplyDecline::Runs);
        }
        for (group, entering) in prediction.entering.iter().enumerate() {
            let (index, run) = self
                .div_runs(div.id)
                .find(|(_, run)| run.id.last() == Some(&entering.neighbor))
                .ok_or(ScrollApplyDecline::Runs)?;
            let part = self
                .peek_element_state(&run.id, |state: &RetainedState| state.frame_part(self))
                .flatten()
                .ok_or(ScrollApplyDecline::Row)?;
            let at = self.plan_root_entry(&part, places.get_or_init(|| self.hitbox_places()), entering.follows).ok_or(ScrollApplyDecline::Splice)?;
            let (around, lift_z) = run.around.clone().zip(run.lift_z).ok_or(ScrollApplyDecline::Row)?;
            let anchor = match entering.follows {
                true => (*run.hitbox_ids.last().ok_or(ScrollApplyDecline::Hitboxes)?, true),
                false => (*run.hitbox_ids.first().ok_or(ScrollApplyDecline::Hitboxes)?, false),
            };
            let runs_from = index + usize::from(entering.follows);
            // Where a rebuilt frame at the offset the frame shown has would put the boxes of layout.
            let layout_to_window =
                self.pixel_snap_point(div.outer + snap_scroll_offset(div.scrolled, self.scale_factor)) + div.phase;
            membership.entering.push(EnterIn {
                group,
                around,
                lift_z,
                at,
                anchor,
                runs_from,
                layout_to_window,
                scroller: div.place,
                offset: div.offset.clone(),
            });
        }
        let thumbs = self.plan_thumb_moves(prediction)?;
        let unrooted = self.hitboxes_with_ids(&div.unrooted);
        for id in &div.unrooted {
            let ix = *unrooted.get(id).ok_or(ScrollApplyDecline::Hitboxes)?;
            let moved = self.rendered_frame.hitboxes[ix].scrolled_by(prediction.shift).ok_or(ScrollApplyDecline::Hitboxes)?;
            membership.scrolled_hitboxes.push((*id, moved));
        }
        Ok((moves, thumbs, membership))
    }

    /// Writes what a translate of a scroller's content leaves outside its runs, once the runs are moved: the hitboxes no
    /// root holds, what the scroller's own state says of its offset, and what its owner does for the move.
    pub(super) fn write_div_moved(
        &mut self,
        prediction: &Prediction,
        scrolled_hitboxes: Vec<(HitboxId, Hitbox)>,
    ) -> Option<(ScrollTranslated, ScrollTranslation)> {
        // By id: a root that was taken out of the frame took its hitboxes with it, and the places moved.
        if !scrolled_hitboxes.is_empty() {
            let ids: Vec<HitboxId> = scrolled_hitboxes.iter().map(|(id, _)| *id).collect();
            let places = self.hitboxes_with_ids(&ids);
            for (id, hitbox) in scrolled_hitboxes {
                let ix = *places.get(&id).expect("a hitbox no root holds is still in the frame the translate writes");
                self.rendered_frame.hitboxes[ix] = hitbox;
            }
        }
        let offset = prediction.div?;
        let div = self.rendered_frame.scroll.divs.iter_mut().find(|div| div.id == prediction.list)?;
        let shift = prediction.shift;
        // A root that was built again is not culled any more: it is a run like the others, and is built again where it is if its recording
        // runs out, from the surroundings the frame built whole captured.
        let (built, culled): (Vec<Culled>, Vec<Culled>) =
            mem::take(&mut div.culled).into_iter().partition(|culled| culled.run.as_ref().is_some_and(|run| prediction.rebuilding.contains(run)));
        div.culled = culled;
        // The roots that left are not in the frame any more: what was kept to build them is not, and a culled one is not left out of it.
        div.culled.retain(|culled| culled.run.as_ref().is_none_or(|run| !prediction.leaving.contains(run)));
        div.captured.retain(|run, _| !prediction.leaving.contains(run));
        // What the root was culled by is what a recording that runs out is judged by while it is kept.
        for entry in built {
            if let Some(place) = entry.run.as_ref().and_then(|run| div.captured.get_mut(run)) {
                place.reaches = Some(entry.reaches);
            }
        }
        // What culling measured the children against moved with the content, which the next scroll is judged from.
        for culled in &mut div.culled {
            culled.reaches.shift(shift);
        }
        for place in div.captured.values_mut() {
            if let Some(reaches) = &mut place.reaches {
                reaches.shift(shift);
            }
        }
        div.scrolled = offset;
        if let Some(handle) = &div.handle {
            handle.note_scrolled_in_place(offset);
        }
        let translated = div.translated.clone()?;
        let roots = self.div_runs(prediction.list).map(|(_, run)| run.id.clone()).collect();
        Some((translated, ScrollTranslation { shift, roots }))
    }

    /// Whether the runs of the scroller the frame built are what a translate predicted: the same ones, each put from
    /// its recording the distance that was said.
    pub(super) fn div_prediction_held(&self, prediction: &Prediction) -> bool {
        let built = &self.rendered_frame.scroll;
        built.divs.iter().any(|div| div.id == prediction.list)
            && built.runs_of(prediction.list).count() == prediction.deltas.len() + prediction.rebuilding.len()
            && built.runs_of(prediction.list).all(|run| {
                prediction.rebuilding.contains(&run.id)
                    || (run.replayed
                        && prediction.deltas.iter().any(|(id, delta)| {
                            *id == run.id && (delta.x - run.delta.x).abs() < px(0.01) && (delta.y - run.delta.y).abs() < px(0.01)
                        }))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_moves_with_the_operations_that_were_taken_out_before_it() {
        let part = 10..13;
        assert_eq!(moved_over(&(0..10), &part, -3), Some(0..10));
        assert_eq!(moved_over(&(13..20), &part, -3), Some(10..17));
        assert_eq!(moved_over(&(5..30), &part, -3), Some(5..27), "a range that holds the part shrinks with it");
        assert_eq!(moved_over(&(0..0), &part, -3), Some(0..0), "a range not painted yet stays");
    }

    #[test]
    fn a_range_that_holds_a_part_of_the_part_is_not_told() {
        let part = 10..13;
        assert_eq!(moved_over(&(5..11), &part, -3), None);
        assert_eq!(moved_over(&(12..20), &part, -3), None);
    }
}
