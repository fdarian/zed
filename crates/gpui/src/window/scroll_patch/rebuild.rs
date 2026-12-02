//! A translate of a `div` scroller that builds a culled root again where it is: the roots that culling left out of the frame are
//! runs with nothing in them, and a scroll that puts one where culling would keep it has the owner of the window build it
//! ([`Window::set_scroll_patch_builder`]), at the box layout has for it, in the surroundings that were captured at the root itself
//! (the ids above it, the offset, the clip, the hitbox parent: [`DivFrame::places`]), and splices what that left in the place of the
//! empty run, as a row of a list that is built again is (`Window::build_row_group`). See [`super::div`] for how a run is chosen.

use super::*;
use super::div::DivFrame;
use crate::elements::snap_scroll_offset;

/// A culled root of a `div` scroller that is built again where it is, and where the frame shown has it.
pub(super) struct RunAgain {
    div: ScrollerId,
    /// The run among those of the frame shown, and the root and row it is.
    index: usize,
    id: GlobalElementId,
    row: usize,
    /// Where the frame shown has what the root left, which what it is built into is put in the place of.
    at: EntryPoint,
    prepaint: Rc<RowSurroundings>,
    paint: Rc<RowSurroundings>,
    /// How far the scroller has been moved since it captured `prepaint`, which holds the offset the root was prepainted at.
    moved_by: Point<Pixels>,
}

impl Window {
    /// What the translate does for the culled root `run` of the scroller `div`, which the scroll puts into reach: the splice that takes
    /// its empty run out, and the build that puts the root in its place at the draw. Declines when the frame shown does not hold the
    /// run, or the surroundings of the root were not captured.
    pub(super) fn plan_run_again(
        &self,
        div: &DivFrame,
        prediction: &Prediction,
        index: usize,
        run: &ScrollRun,
    ) -> Result<(Splice, RunAgain), ScrollApplyDecline> {
        let part = self.peek_element_state(&run.id, |state: &RetainedState| state.frame_part(self)).flatten().ok_or(ScrollApplyDecline::Row)?;
        let edit = RunEdit { from: index, removed: 1, added: Vec::new(), by_position: true };
        let (removal, at) = self.plan_root_replacement(&part, edit).ok_or(ScrollApplyDecline::Splice)?;
        let (prepaint, paint) = div.run_surroundings(&run.id).ok_or(ScrollApplyDecline::Row)?;
        let moved_by = snap_scroll_offset(prediction.div.ok_or(ScrollApplyDecline::Runs)?, self.scale_factor)
            - snap_scroll_offset(div.captured_at, self.scale_factor);
        Ok((removal, RunAgain { div: div.id, index, id: run.id.clone(), row: run.row, at, prepaint, paint, moved_by }))
    }

    /// Builds the culled root of a `div` scroller that the scroll puts into reach, where the frame shown has it: the root is
    /// requested to lay out onto the node it has, prepainted in the surroundings the scroller left with the offset the scroll gives
    /// it, built and recorded as a frame built whole builds it (and not replayed from the recording of a root that was culled), and
    /// painted; then what it left is taken out for the splice that puts it in the place of the run it replaces. Nothing of the frame
    /// shown is written.
    pub(super) fn build_run_again(&mut self, prediction: &Prediction, group: RunAgain, cx: &mut App) -> Result<RowsBuilt, ScrollApplyDecline> {
        debug_assert!(prediction.div.is_some(), "only the translate of a `div` builds its roots again");
        self.requested_autoscroll = None;
        let outside_pass = mem::replace(&mut self.draw_pass, 1);
        let scratch = self.begin_scratch(cx);
        let callbacks_from = self.next_frame_callbacks.borrow().len();
        let built = self.build_run_again_in(&group, cx);
        let serial = self.building_serial();
        crate::view::remap_cached_views(&mut self.element_states, serial, &mut |_, _| false);
        if built.is_err() {
            let recordings = mem::take(&mut self.next_frame.retained_recordings);
            self.forget_recordings(recordings);
        }
        let callbacks = callbacks_from..self.next_frame_callbacks.borrow().len();
        self.forget_frame_callbacks(&[callbacks]);
        self.clear_scratch_pass(scratch.layouts, cx, false);
        self.a11y.resume(scratch.a11y_was_active);
        self.draw_pass = outside_pass;
        built
    }

    fn build_run_again_in(&mut self, group: &RunAgain, cx: &mut App) -> Result<RowsBuilt, ScrollApplyDecline> {
        debug_assert!(!self.a11y.is_active(), "the roots are built in a scratch frame, which the accessibility tree is suspended in");
        let builder = self.scroll_patch.builder.clone().ok_or(ScrollApplyDecline::Row)?;
        let prepaint_start = self.prepaint_index();
        let saved = self.enter_surroundings_in(group.prepaint.layout_scope, &group.prepaint.surroundings);
        let prepainted = self.prepaint_run_again(&builder, group, cx);
        self.leave_surroundings(saved);
        let (mut element, effects) = prepainted?;
        let prepaint_end = self.prepaint_index();

        let saved = self.enter_surroundings_in(group.paint.layout_scope, &group.paint.surroundings);
        self.invalidator.set_phase(DrawPhase::Paint);
        let paint_start = self.paint_index();
        element.paint(self, cx);
        let paint_end = self.paint_index();
        self.leave_surroundings(saved);

        let after = self.effects().without_root_escapes(&effects);
        if effects.reasons(&after) != 0 || effects.blockers(&after) != 0 || self.redraw_before_present || self.requested_autoscroll.is_some() {
            return Err(ScrollApplyDecline::Effects);
        }
        let mut runs = self.scroll_patch_end_entering();
        if runs.len() != 1 || runs[0].id != group.id || self.peek_element_state(&group.id, |state: &RetainedState| state.is_scroll_movable()) != Some(true) {
            return Err(ScrollApplyDecline::Row);
        }
        let (hitboxes_at, operations_at) = (group.at.prepaint[HITBOXES], group.at.paint[OPERATIONS]);
        for run in &mut runs {
            run.row = group.row;
            run.hitboxes = run.hitboxes.start + hitboxes_at..run.hitboxes.end + hitboxes_at;
            run.ops = run.ops.start + operations_at..run.ops.end + operations_at;
        }
        let operations = mem::take(&mut self.next_frame.scene.paint_operations);
        let edit = RunEdit { from: group.index, removed: 0, added: runs, by_position: true };
        let splice = self
            .plan_insertion(
                (&group.at.prepaint, &group.at.paint),
                group.at.dispatch_parent,
                &prepaint_start..&prepaint_end,
                &paint_start..&paint_end,
                operations,
                edit,
                None,
            )
            .ok_or(ScrollApplyDecline::Splice)?;
        Ok(RowsBuilt {
            splice,
            patchable: self.next_frame.patchable.drain().collect(),
            relocated: self.next_frame.relocated.drain().collect(),
            // Counted by `Prediction::rebuilding`, not as a row that came in.
            rows: 0,
            a11y: Vec::new(),
            dispatch_parent: Some(group.at.dispatch_parent),
        })
    }

    /// Asks the owner for the root of the run, lays it out onto the node it has and prepaints it as the scroller would, at the offset
    /// the scroll gives. The element comes back with the effects the layout it asked for left out.
    fn prepaint_run_again(
        &mut self,
        builder: &Rc<dyn ScrollPatchBuilder>,
        group: &RunAgain,
        cx: &mut App,
    ) -> Result<(AnyElement, Effects), ScrollApplyDecline> {
        self.invalidator.set_phase(DrawPhase::Prepaint);
        let before = self.effects();
        let name = group.id.last().ok_or(ScrollApplyDecline::Row)?;
        let mut element = builder.build(name, self, cx).ok_or(ScrollApplyDecline::Row)?;
        let root = self.peek_element_state(&group.id, |state: &RetainedState| state.layout_root()).ok_or(ScrollApplyDecline::Row)?;
        if !self.layout_node_alive(root) {
            return Err(ScrollApplyDecline::Height);
        }
        let dirty_generation = self.layout_dirty_generation(root);
        let (counters, unstable, escapable) = (self.engine_counters(), self.unstable_layout_requests(), self.escapable_layout_requests());
        let laid_out = element.request_layout(self, cx);
        let after = self.engine_counters();
        // The root is built where it is: a layout that asked for another node, or changed this one, is a layout of the page.
        let relaid = laid_out != root
            || after.nodes_created != counters.nodes_created
            || after.styles_set != counters.styles_set
            || after.children_set != counters.children_set
            || self.layout_dirty_generation(root) != dirty_generation
            || self.layout_is_dirty(root)
            || self.unstable_layout_requests() != unstable
            || self.layout_requests_escape(root, escapable);
        if relaid {
            return Err(ScrollApplyDecline::Height);
        }
        let effects = before.counting_layout_runs_of(&self.effects());
        self.scroll_patch_begin_entering(group.div);
        self.retained.build_next_skipped = true;
        self.retained.rebuild_mismatched = false;
        self.with_element_offset(group.moved_by, |window| {
            element.prepaint(window, cx);
        });
        self.retained.build_next_skipped = false;
        if mem::take(&mut self.retained.rebuild_mismatched) {
            return Err(ScrollApplyDecline::Height);
        }
        if self.take_autoscroll().is_some() {
            return Err(ScrollApplyDecline::Effects);
        }
        // What a root hands to a stacking context outside it is not recorded to be put elsewhere, and nothing paints the scratch lists.
        if self.lift_lists.iter().flatten().any(|list| list.next_ordinal != 0) {
            return Err(ScrollApplyDecline::Row);
        }
        Ok((element, effects))
    }
}
