//! A translate of a `div` scroller that builds a culled root again where it is: the roots that culling left out of the frame are
//! runs with nothing in them, and a scroll that puts one where culling would keep it has the owner of the window build it
//! ([`Window::set_scroll_patch_builder`]), at the box layout has for it, in the surroundings that were captured at the root itself
//! (the ids above it, the offset, the clip, the hitbox parent: [`DivFrame::places`]), and splices what that left in the place of the
//! empty run, as a row of a list that is built again is (`Window::build_row_group`). See [`super::div`] for how a run is chosen.
//!
//! A root that a stacking context holds (the sticky box of a scroller is one) is built again inside the lift it was prepainted in, and
//! painted by the context, as a child that comes in beside a root is (`Window::draw_entering`).

use std::cell::OnceCell;

use super::*;
use super::div::DivFrame;
use crate::elements::snap_scroll_offset;

/// Where the frame shown has what a root left, which what it is built into is put in the place of, and what it is painted under.
enum Standing {
    Flow { at: EntryPoint, paint: Rc<RowSurroundings> },
    /// A root of a stacking context, which orders it by `z`.
    Lifted { again: LiftedAgain, z: i32 },
}

/// A root of a `div` scroller that is built again where it is, and where the frame shown has it.
pub(super) struct RunAgain {
    div: ScrollerId,
    /// The run among those of the frame shown, and the root and row it is.
    index: usize,
    id: GlobalElementId,
    row: usize,
    standing: Standing,
    prepaint: Rc<RowSurroundings>,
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
        hitbox_places: &OnceCell<FxHashMap<HitboxId, usize>>,
    ) -> Result<(Splice, RunAgain), ScrollApplyDecline> {
        let part = self.peek_element_state(&run.id, |state: &RetainedState| state.frame_part(self)).flatten().ok_or(ScrollApplyDecline::Row)?;
        let edit = RunEdit { from: index, removed: 1, added: Vec::new(), by_position: true };
        let (prepaint, paint) = div.run_surroundings(&run.id).ok_or(ScrollApplyDecline::Row)?;
        let (removal, standing) = if run.lifted {
            let z = run.lift_z.ok_or(ScrollApplyDecline::Row)?;
            let (removal, again) = self
                .plan_lifted_root_replacement(&part, hitbox_places.get_or_init(|| self.hitbox_places()), edit, z)
                .ok_or(ScrollApplyDecline::Splice)?;
            (removal, Standing::Lifted { again, z })
        } else {
            let (removal, at) = self.plan_root_replacement(&part, edit).ok_or(ScrollApplyDecline::Splice)?;
            (removal, Standing::Flow { at, paint })
        };
        let moved_by = snap_scroll_offset(prediction.div.ok_or(ScrollApplyDecline::Runs)?, self.scale_factor)
            - snap_scroll_offset(div.captured_at, self.scale_factor);
        Ok((removal, RunAgain { div: div.id, index, id: run.id.clone(), row: run.row, standing, prepaint, moved_by }))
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
        let built = self.build_run_again_in(group, cx);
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

    fn build_run_again_in(&mut self, group: RunAgain, cx: &mut App) -> Result<RowsBuilt, ScrollApplyDecline> {
        debug_assert!(!self.a11y.is_active(), "the roots are built in a scratch frame, which the accessibility tree is suspended in");
        let builder = self.scroll_patch.builder.clone().ok_or(ScrollApplyDecline::Row)?;
        let prepaint_start = self.prepaint_index();
        let (effects, prepaint_end, paint_start, paint_end) = match &group.standing {
            Standing::Flow { paint, .. } => {
                let saved = self.enter_surroundings_in(group.prepaint.layout_scope, &group.prepaint.surroundings);
                let prepainted = self.prepaint_run_again(&builder, &group, cx);
                self.leave_surroundings(saved);
                let (mut element, effects) = prepainted?;
                let prepaint_end = self.prepaint_index();

                let saved = self.enter_surroundings_in(paint.layout_scope, &paint.surroundings);
                self.invalidator.set_phase(DrawPhase::Paint);
                let paint_start = self.paint_index();
                element.paint(self, cx);
                let paint_end = self.paint_index();
                self.leave_surroundings(saved);
                (effects, prepaint_end, paint_start, paint_end)
            }
            Standing::Lifted { z, .. } => {
                let saved = self.enter_surroundings_in(group.prepaint.layout_scope, &group.prepaint.surroundings);
                let drawn = self.draw_lifted_run_again(&builder, &group, *z, cx);
                self.leave_surroundings(saved);
                drawn?
            }
        };

        let after = self.effects().without_root_escapes(&effects);
        // A sticky box in the root is what the build is for: where it ends up is what the prepaint says.
        if effects.reasons(&after) != 0 || effects.blockers_but_sticky(&after) != 0 || self.redraw_before_present || self.requested_autoscroll.is_some() {
            return Err(ScrollApplyDecline::Effects);
        }
        let mut runs = self.scroll_patch_end_entering();
        let lifted = matches!(group.standing, Standing::Lifted { .. });
        let holds = |state: &RetainedState| state.is_scroll_movable() || state.is_sticky();
        if runs.len() != 1 || runs[0].id != group.id || runs[0].lifted != lifted || self.peek_element_state(&group.id, holds) != Some(true) {
            return Err(ScrollApplyDecline::Row);
        }
        let (hitboxes_at, operations_at) = match &group.standing {
            Standing::Flow { at, .. } => (at.prepaint[HITBOXES], at.paint[OPERATIONS]),
            Standing::Lifted { again, .. } => (again.at.prepaint[HITBOXES], again.at.paint[OPERATIONS]),
        };
        for run in &mut runs {
            run.row = group.row;
            run.hitboxes = run.hitboxes.start + hitboxes_at..run.hitboxes.end + hitboxes_at;
            run.ops = run.ops.start + operations_at..run.ops.end + operations_at;
        }
        let operations = mem::take(&mut self.next_frame.scene.paint_operations);
        let edit = RunEdit { from: group.index, removed: 0, added: runs, by_position: true };
        let (splice, dispatch_parent) = match group.standing {
            Standing::Flow { at, .. } => {
                let parent = at.dispatch_parent;
                let splice = self.plan_insertion(
                    (&at.prepaint, &at.paint),
                    at.dispatch_parent,
                    &prepaint_start..&prepaint_end,
                    &paint_start..&paint_end,
                    operations,
                    edit,
                    None,
                );
                (splice, parent)
            }
            Standing::Lifted { again, .. } => {
                let parent = again.at.dispatch_parent;
                let splice = self.plan_lifted_reinsertion(again, &prepaint_start..&prepaint_end, &paint_start..&paint_end, operations, edit);
                (splice, parent)
            }
        };
        Ok(RowsBuilt {
            splice: splice.ok_or(ScrollApplyDecline::Splice)?,
            patchable: self.next_frame.patchable.drain().collect(),
            relocated: self.next_frame.relocated.drain().collect(),
            // Counted by `Prediction::rebuilding`, not as a row that came in.
            rows: 0,
            a11y: Vec::new(),
            dispatch_parent: Some(dispatch_parent),
        })
    }

    /// Asks the owner for the root of the run and lays it out onto the node it has. The element comes back with the effects the layout
    /// it asked for left out.
    fn layout_run_again(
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
        Ok((element, before.counting_layout_runs_of(&self.effects())))
    }

    /// Prepaints the root as the scroller would, at the offset the scroll gives it. A sticky box in it is held to the rectangles of the box
    /// that holds the root, which moved with the content.
    fn prepaint_again_at(&mut self, element: &mut AnyElement, group: &RunAgain, cx: &mut App, prepaint: impl FnOnce(&mut Window, &mut AnyElement, &mut App)) -> Result<(), ScrollApplyDecline> {
        self.scroll_patch_begin_entering(group.div);
        self.retained.build_next_skipped = true;
        self.retained.rebuild_mismatched = false;
        let held = crate::sticky::replace(crate::sticky::current().content_moved(group.moved_by));
        self.with_element_offset(group.moved_by, |window| prepaint(window, element, cx));
        crate::sticky::replace(held);
        self.retained.build_next_skipped = false;
        if mem::take(&mut self.retained.rebuild_mismatched) {
            return Err(ScrollApplyDecline::Height);
        }
        if self.take_autoscroll().is_some() {
            return Err(ScrollApplyDecline::Effects);
        }
        Ok(())
    }

    fn prepaint_run_again(
        &mut self,
        builder: &Rc<dyn ScrollPatchBuilder>,
        group: &RunAgain,
        cx: &mut App,
    ) -> Result<(AnyElement, Effects), ScrollApplyDecline> {
        let (mut element, effects) = self.layout_run_again(builder, group, cx)?;
        self.prepaint_again_at(&mut element, group, cx, |window, element, cx| {
            element.prepaint(window, cx);
        })?;
        // What a root hands to a stacking context outside it is not recorded to be put elsewhere, and nothing paints the scratch lists.
        if self.lift_lists.iter().flatten().any(|list| list.next_ordinal != 0) {
            return Err(ScrollApplyDecline::Row);
        }
        Ok((element, effects))
    }

    /// [`Self::prepaint_run_again`] and the paint of a root that a stacking context holds: it is prepainted in the lift it was, handed to
    /// the context, and painted by it (under a stand-in for the node the context paints from, which the splice leaves out).
    fn draw_lifted_run_again(
        &mut self,
        builder: &Rc<dyn ScrollPatchBuilder>,
        group: &RunAgain,
        z: i32,
        cx: &mut App,
    ) -> Result<(Effects, PrepaintStateIndex, PaintIndex, PaintIndex), ScrollApplyDecline> {
        // The root was prepainted inside the lift it is handed to the context by, which the surroundings count.
        self.lifts_open = self.lifts_open.checked_sub(1).ok_or(ScrollApplyDecline::Row)?;
        let (mut element, effects) = self.layout_run_again(builder, group, cx)?;
        let hitboxes_start = self.next_frame.hitboxes.len();
        let mut handed = false;
        self.prepaint_again_at(&mut element, group, cx, |window, element, cx| {
            let root = element.downcast_mut::<crate::Retained>().is_some_and(|root| root.is_relocatable());
            let mut ticket = window.begin_lift();
            element.prepaint(window, cx);
            window.scroll_patch_note_lifted_child(&mut ticket, root, z);
            let taken = mem::replace(element, crate::Empty.into_any_element());
            window.finish_lift(ticket, z, taken);
            handed = true;
        })?;
        debug_assert!(handed, "the root is handed to the context it was prepainted in");
        let mut lifted = self.end_stacking_context(hitboxes_start);
        if lifted.len() != 1 || lifted[0].z != z {
            return Err(ScrollApplyDecline::Row);
        }
        let prepaint_end = self.prepaint_index();

        self.invalidator.set_phase(DrawPhase::Paint);
        let paint_start = self.paint_index();
        // The scratch frame has no node open where the context is: the node the context paints the root from is a stand-in, made after
        // what the root prepainted and taken out of the frame with it.
        let context_node = self.next_frame.dispatch_tree.push_node();
        self.begin_lift_paint();
        for entry in &mut lifted {
            self.paint_lifted(entry, context_node, cx);
        }
        let log = self.next_frame.tab_stops.paint_index();
        self.end_lift_paint(log..log);
        self.next_frame.dispatch_tree.pop_node();
        let paint_end = self.paint_index();
        Ok((effects, prepaint_end, paint_start, paint_end))
    }
}
