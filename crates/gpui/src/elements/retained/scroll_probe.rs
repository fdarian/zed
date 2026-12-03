//! What the scroll-only patch (`window::scroll_patch`) asks of a relocatable root's recording:
//! how it was last put where it is, whether the same recording would be put another delta away,
//! and what puts it there. Ghia-only; it changes nothing the root does.

use super::*;
use crate::ContentMask;
use crate::UncoveredEdge;
use crate::scene::PaintOperation;
use crate::window::{RecordedHitboxes, RowPart};

/// What a recording holds of a root that a scroll patch puts elsewhere without building it.
pub(crate) struct ScrollSource {
    pub(crate) operations: Rc<[PaintOperation]>,
    pub(crate) hitboxes: Rc<RecordedHitboxes>,
}

impl ScrollSource {
    /// What a root that was culled holds.
    pub(crate) fn nothing() -> Self {
        Self { operations: Rc::from(Vec::new()), hitboxes: Rc::new(RecordedHitboxes::new(Vec::new(), None)) }
    }
}

impl RetainedState {
    /// The layout node of the root, which a scroll patch that builds the root where it is lays it out onto.
    pub(crate) fn layout_root(&self) -> LayoutId {
        self.root
    }

    /// How far from its recording the root was last put, if it has one.
    pub(crate) fn placed_by(&self) -> Option<Point<Pixels>> {
        self.recorded.as_ref().map(|recorded| recorded.delta)
    }

    /// The operations and hitboxes the recording holds as they were recorded, in the region, if it
    /// is one a scroll can put elsewhere and hands no element to a stacking context.
    pub(crate) fn scroll_source(&self) -> Option<ScrollSource> {
        let recorded = self.recorded.as_ref()?;
        let paint = recorded.paint.as_ref()?;
        if recorded.prepaint.lifts.is_some() || !paint.lift_markers.is_empty() {
            return None;
        }
        Some(ScrollSource { operations: paint.operations.clone()?, hitboxes: recorded.prepaint.hitboxes.clone() })
    }

    /// What the recording gave the accessibility tree: its nodes and the listeners of their actions. None
    /// when the root has no recording or was recorded while no tree was built.
    pub(crate) fn a11y_parts(&self) -> Option<crate::window::a11y::A11yRowParts> {
        let recorded = self.recorded.as_ref()?;
        Some(crate::window::a11y::A11yRowParts::new(
            recorded.prepaint.a11y_recording()?,
            recorded.paint.as_ref()?.a11y_recording()?,
        ))
    }

    /// Makes the recording one that was made while no tree was built.
    #[cfg(test)]
    pub(crate) fn forget_a11y_recording(&mut self) {
        self.recorded.as_mut().expect("the root has its recording").prepaint.forget_a11y();
    }

    /// Whether the root was recorded where culling left it out: it painted and hit nothing, and is put wherever the
    /// scroll takes it with nothing to move.
    pub(crate) fn is_recorded_culled(&self) -> bool {
        self.recorded.as_ref().is_some_and(|recorded| recorded.relocation.as_ref().is_some_and(|relocation| relocation.culled))
    }

    /// Whether the recording is one a scroll can put elsewhere: it can be moved, and holds what a
    /// translate puts (see [`Self::scroll_source`]).
    pub(crate) fn is_scroll_movable(&self) -> bool {
        self.recorded.as_ref().is_some_and(|recorded| recorded.movable && recorded.relocation.is_some())
            && self.scroll_source().is_some()
    }

    /// Whether a sticky box in the recording is the only thing that holds it from being moved, and it holds what a translate puts. Where
    /// such a box is stuck is not a distance from the recording, so a scroll puts the root elsewhere only where it knows that the box
    /// does not change its place by more than the scroll moves it, and builds it where the box may have.
    pub(crate) fn is_sticky(&self) -> bool {
        self.recorded.as_ref().is_some_and(|recorded| recorded.sticky_only && recorded.relocation.is_some()) && self.scroll_source().is_some()
    }

    /// Where the recording of the root is in the rendered frame, and what it recorded there, if the root
    /// was placed in it.
    pub(crate) fn frame_part(&self, window: &Window) -> Option<RowPart> {
        let recorded = self.recorded.as_ref()?;
        let paint = recorded.paint.as_ref()?;
        recorded.is_placed_in(window.rendered_serial()).then(|| RowPart {
            id: self.id.clone(),
            prepaint: recorded.prepaint.range_now(),
            paint: paint.range_now(),
            hitboxes: recorded.prepaint.hitboxes.clone(),
            tab_stops: paint.tab_stops.clone(),
        })
    }

    /// The line layouts the root shaped were given back to the text system: a replay carries none.
    pub(crate) fn forget_line_layouts(&mut self) {
        if let Some(recorded) = self.recorded.as_mut() {
            recorded.prepaint.forget_line_layouts();
            if let Some(paint) = recorded.paint.as_mut() {
                paint.forget_line_layouts();
            }
        }
    }

    /// Whether the root lies wholly outside `mask`: its box where the frame has it, which is where it was recorded and how far a
    /// scroll moved it since, with what the owner says it draws outside it, has no area in common with the mask.
    pub(crate) fn lies_outside(&self, mask: &ContentMask<Pixels>, outset: Option<Edges<Pixels>>) -> bool {
        let Some(recorded) = self.recorded.as_ref() else {
            return false;
        };
        let place = Bounds::new(recorded.key.bounds.origin + recorded.delta, recorded.key.bounds.size);
        let reach = outset.map_or(place, |outset| place.extend(outset));
        !reach.intersects(&mask.bounds)
    }

    /// Notes that a scroll patch put the root `delta` from its recording, and moves what it holds
    /// outside the frame there (the handles of [`Relocation`]), as a replay at that place does.
    pub(crate) fn scrolled_to(&mut self, delta: Point<Pixels>) {
        let recorded = self.recorded.as_mut().expect("a root that a scroll patch moves has its recording");
        recorded.delta = delta;
        if let Some(relocation) = &recorded.relocation {
            relocation.apply(delta);
        }
    }

    /// Whether `Recorded::place` would put the root `delta` away from where it was recorded,
    /// under `ambient`, when nothing of its surroundings differs but the offset of the scroller
    /// around it. `exact_clips` is whether the surroundings are cut by an exact clip, and `reach`
    /// where the root would paint there (see [`Window::painted_reach`]), which a rounded `ambient`
    /// needs known.
    ///
    /// A recording that a sticky box in it alone holds from being moved is put if `sticky_decided` says the translate found where
    /// the box ends up (see [`Self::is_sticky`]).
    pub(crate) fn would_place(
        &self,
        delta: Point<Pixels>,
        ambient: &ContentMask<Pixels>,
        exact_clips: bool,
        reach: Option<Bounds<Pixels>>,
        sticky_decided: bool,
    ) -> Result<(), ScrollMiss> {
        let recorded = self.recorded.as_ref().ok_or(ScrollMiss::Unrecorded)?;
        if !(recorded.movable || (sticky_decided && recorded.sticky_only)) {
            return Err(ScrollMiss::Unmovable);
        }
        if exact_clips || !recorded.key.relocates_by(delta) {
            return Err(ScrollMiss::Place);
        }
        let relocation = recorded
            .relocation
            .as_ref()
            .expect("a recording that can be moved has its relocation");
        if relocation.culled {
            return Ok(());
        }
        if ambient.is_rounded() && !reach.is_some_and(|reach| ambient.is_clear_of_rounded_corners(reach)) {
            return Err(ScrollMiss::Clip);
        }
        relocation.info.fits(delta, ambient).map_err(|miss| match miss {
            RelocationMiss::Place => ScrollMiss::Place,
            RelocationMiss::Region => ScrollMiss::Region(relocation.info.uncovered_edge(delta, ambient)),
            RelocationMiss::Clip => ScrollMiss::Clip,
            // The root's own clip decisions do not say it: the boxes it handed over do.
            RelocationMiss::Lifted => ScrollMiss::Unmovable,
        })
    }
}

impl RetainedState {
    /// Whether the clips of the recording fit `delta` away under `ambient`, which [`Self::would_place`] does not say
    /// of a recording whose region misses the mask there. Only meaningful when the recording is one that can be moved.
    pub(crate) fn clips_fit_past_region(&self, delta: Point<Pixels>, ambient: &ContentMask<Pixels>) -> bool {
        self.recorded
            .as_ref()
            .and_then(|recorded| recorded.relocation.as_ref())
            .is_some_and(|relocation| relocation.info.clips_fit(delta, ambient))
    }
}

/// Why a recording would not be put elsewhere by a scroll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollMiss {
    /// The root has no recording: a nested root, or one that could not be recorded.
    Unrecorded,
    /// The recording cannot be put elsewhere at all (built late, a hole, a position kept past the
    /// frame).
    Unmovable,
    /// What the root reads of its surroundings differs in more than the offset.
    Place,
    /// The region the root was recorded in does not cover the content mask around it there.
    Region(UncoveredEdge),
    /// A rounded clip in the root meets the content mask around it differently there, or the root
    /// reaches a corner square of a rounded content mask around it there, which a replay cuts by
    /// the rectangle of.
    Clip,
}
