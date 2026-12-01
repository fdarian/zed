//! A list scroll that changes which rows are shown is still a translate (see [`super::scroll_patch`]):
//! the rows that stay are moved, the rows that leave are taken out of the frame, and the rows that come
//! in are built as the list builds them, in a frame of scratch, and put into the frame at their place.
//! The frame it leaves is the frame built whole: what it paints, what the pointer hits, which listener a
//! click reaches, the tab order and the dispatch tree. A row that cannot be built so declines the
//! translate, and the frame is built whole.

use crate::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, ElementId, EntityId, FocusHandle, InteractiveElement,
    IntoElement, ListAlignment, ListState, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, PatchDecline, PlatformInput, Point, Render, ScrollApplyDecline, ScrollDelta, ScrollPatchCause,
    ScrollPatchReason, ScrollWheelEvent, StatefulInteractiveElement as _, Styled, TestAppContext, Window, blue, deferred,
    div, green, list, point, px, red, retained, size,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

const ROWS: usize = 200;
const UNIT: &str = "unit";
/// Where the list is, under a unit of its own that patches.
const LIST_TOP: f32 = 100.;
const LIST_H: f32 = 500.;
const LIST_W: f32 = 120.;
/// Where the pointer rests: over the middle of the list, which no step of a few rows reaches.
const POINTER: (f32, f32) = (60., LIST_TOP + 250.);
/// The rows with a focus handle.
const FOCUSABLE: usize = 10;

/// The rows have different heights, 20 to 44.
fn height(ix: usize) -> f32 {
    20. + (ix * 5 % 7) as f32 * 4.
}

/// How far the top of row `ix` is below the top of the first.
fn top(ix: usize) -> f32 {
    (0..ix).map(height).sum()
}

struct Shared {
    state: ListState,
    key: Cell<u64>,
    log: RefCell<Vec<String>>,
    /// The rows the list asked its builder for, in order.
    asked: RefCell<Vec<usize>>,
    focus: Vec<FocusHandle>,
    green: RefCell<BTreeSet<usize>>,
    /// A row the builder makes 10 taller than the list measured it.
    taller: Cell<Option<usize>>,
    /// A row that defers the draw of a child.
    deferred: Cell<Option<usize>>,
    kids: Cell<usize>,
    /// How many boxes with a background of their own each row holds, the height of the row between them.
    row_kids: Cell<usize>,
    /// How many small boxes with a background each row holds, which wrap inside it: a row with many primitives
    /// that are not on top of one another.
    small_kids: Cell<usize>,
    /// The page has boxes painted before the list, after it and lifted above it, each over some of the rows.
    layers: Cell<bool>,
    /// The rows are nodes of the accessibility tree, with an action each, and the page is a list.
    a11y: Cell<bool>,
    /// Each row has the author id `row-id-N`, as a DOM `id` is one.
    author_ids: Cell<bool>,
    /// A node outside the list that a relation of its own points at the author id of this row.
    described_row: Cell<Option<usize>>,
    /// The page is inside a container that a focus handle tracks, around the node the rows hang off.
    wrapper_focus: Cell<bool>,
    wrapper: FocusHandle,
    /// The row that asks to be the active descendant of the focused container around it.
    asking_row: Cell<Option<usize>>,
    /// The key of the unit, which moves when what it holds does.
    version: Cell<u64>,
    patch_unit: Cell<bool>,
    patch_row: Cell<Option<usize>>,
    seen: RefCell<Vec<Result<(), PatchDecline>>>,
    /// How far past the clip a row records what it paints, which is how far it can be moved from where it
    /// was recorded before it is built again.
    overscan: f32,
}

impl Shared {
    fn new(cx: &mut TestAppContext, measure_all: bool) -> Rc<Self> {
        Self::with_overdraw(cx, measure_all, 0., 5000.)
    }

    fn with_overdraw(cx: &mut TestAppContext, measure_all: bool, overdraw: f32, overscan: f32) -> Rc<Self> {
        let focus = cx.update(|cx| (0..ROWS / FOCUSABLE).map(|_| cx.focus_handle().tab_stop(true)).collect());
        let state = ListState::new(ROWS, ListAlignment::Top, px(overdraw));
        Rc::new(Self {
            // A row that is not measured has the height of a hint, which is what the list scrolls by.
            state: if measure_all { state.measure_all() } else { state.with_uniform_item_height(px(32.)) },
            key: Cell::new(1),
            log: RefCell::new(Vec::new()),
            asked: RefCell::new(Vec::new()),
            focus,
            green: RefCell::new(BTreeSet::new()),
            taller: Cell::new(None),
            deferred: Cell::new(None),
            kids: Cell::new(3),
            row_kids: Cell::new(0),
            small_kids: Cell::new(0),
            layers: Cell::new(false),
            a11y: Cell::new(false),
            author_ids: Cell::new(false),
            described_row: Cell::new(None),
            wrapper_focus: Cell::new(false),
            wrapper: cx.update(|cx| cx.focus_handle()),
            asking_row: Cell::new(None),
            version: Cell::new(0),
            patch_unit: Cell::new(false),
            patch_row: Cell::new(None),
            seen: RefCell::new(Vec::new()),
            overscan,
        })
    }

    /// What the list knows of its rows and its extent, which a frame built whole leaves: the heights it
    /// measured, how far it scrolls and where it is.
    fn list_text(&self) -> String {
        let state = &self.state;
        let sizes: Vec<_> = (0..ROWS).map(|ix| state.measured_row(ix).map(|(size, top)| (size.height, top))).collect();
        format!(
            "list max {:?} offset {:?} top {:?} extent {:?}\nmeasured {sizes:?}",
            state.max_offset_for_scrollbar(),
            state.scroll_px_offset_for_scrollbar(),
            state.logical_scroll_top(),
            state.averaged_scroll_extent(),
        )
    }

    fn handle(&self, ix: usize) -> Option<&FocusHandle> {
        (ix % FOCUSABLE == 3).then(|| &self.focus[ix / FOCUSABLE])
    }

    /// What a row is, as the subtree of its retained root.
    fn row_inner(self: &Rc<Self>, ix: usize) -> AnyElement {
        let log = self.clone();
        let extra = if self.taller.get() == Some(ix) { 10. } else { 0. };
        let mut row = div()
            .id(("row", ix))
            .w_full()
            .h(px(height(ix) + extra))
            .bg(if self.green.borrow().contains(&ix) { green() } else { blue() })
            .always_hitbox()
            .on_mouse_down(MouseButton::Left, move |_, _, _| log.log.borrow_mut().push(format!("down {ix}")));
        if let Some(handle) = self.handle(ix) {
            let keys = self.clone();
            row = row
                .track_focus(handle)
                .tab_stop(true)
                .on_key_down(move |event, _, _| keys.log.borrow_mut().push(format!("row {ix} key {}", event.keystroke.key)));
        }
        if self.a11y.get() {
            let acted = self.clone();
            row = row
                .role(accesskit::Role::ListItem)
                .aria_label(format!("Row {ix}"))
                .on_a11y_action(accesskit::Action::Click, move |_, _, _| acted.log.borrow_mut().push(format!("action {ix}")));
        }
        if self.author_ids.get() {
            row = row.accessibility_id(format!("row-id-{ix}"));
        }
        if self.asking_row.get() == Some(ix) {
            row = row.aria_active_descendant();
        }
        if self.small_kids.get() > 0 {
            row = row.flex().flex_wrap().content_start().overflow_hidden();
        }
        let kids = self.row_kids.get();
        if kids > 0 {
            row = row.child(format!("Row {ix}"));
        }
        for kid in 0..kids {
            let color = if self.green.borrow().contains(&ix) { red() } else { green() };
            row = row.child(div().id(("part", ix * 100 + kid)).w_full().h(px((height(ix) + extra) / kids as f32)).bg(color));
        }
        for kid in 0..self.small_kids.get() {
            let color = if kid % 2 == 0 { red() } else { green() };
            row = row.child(div().id(("small", ix * 100 + kid)).w(px(9.)).h(px(5.)).bg(color));
        }
        if self.deferred.get() == Some(ix) {
            row = row.child(deferred(div().id(("tip", ix)).w(px(10.)).h(px(10.)).bg(red())));
        }
        row.into_any_element()
    }

    fn row(self: &Rc<Self>, ix: usize) -> AnyElement {
        let build = self.clone();
        retained(("row", ix), self.key.get(), move |_, _| build.row_inner(ix))
            .relocatable(px(self.overscan))
            .patchable()
            .into_any_element()
    }

    fn unit(self: &Rc<Self>) -> AnyElement {
        let mut unit = div().id(UNIT).w(px(LIST_W)).h(px(LIST_TOP)).flex_none().overflow_hidden().bg(blue());
        for kid in 0..self.kids.get() {
            let log = self.clone();
            unit = unit.child(
                div()
                    .id(("kid", kid))
                    .h(px(10.))
                    .flex_none()
                    .bg(red())
                    .always_hitbox()
                    .on_mouse_down(MouseButton::Left, move |_, _, _| log.log.borrow_mut().push(format!("kid {kid}"))),
            );
        }
        unit.into_any_element()
    }
}

/// What a node is called in a dump that two windows are compared by: its label, or its role.
fn node_name(nodes: &[(accesskit::NodeId, accesskit::Node)], id: accesskit::NodeId) -> String {
    match nodes.iter().find(|(node, _)| *node == id) {
        Some((_, node)) => node.label().map_or_else(|| format!("{:?}", node.role()), str::to_owned),
        None => format!("(no node {id:?})"),
    }
}

/// The nodes as text by name: what each is, where, and what it lists as its children.
fn nodes_text(nodes: &[(accesskit::NodeId, accesskit::Node)]) -> Vec<String> {
    nodes
        .iter()
        .map(|(id, node)| {
            let children: Vec<_> = node.children().iter().map(|child| node_name(nodes, *child)).collect();
            format!("{} {:?} {:?} children {children:?}", node_name(nodes, *id), node.role(), node.bounds())
        })
        .collect()
}

/// The tree the frame shown sent and what the window answers a screen reader from, by the names of the nodes.
fn a11y_text(window: &Window) -> String {
    let tree = window.a11y.last_tree_update().expect("the tree is built");
    let name = |id: &accesskit::NodeId| node_name(&tree.nodes, *id);
    let mut bounds: Vec<_> = window.a11y.node_bounds.iter().map(|(id, bounds)| (name(id), *bounds)).collect();
    bounds.sort_by(|a, b| a.0.cmp(&b.0));
    let mut focusable: Vec<_> = window.a11y.focus_ids.keys().map(name).collect();
    focusable.sort();
    let mut actions: Vec<_> = window
        .a11y
        .action_listeners
        .iter()
        .map(|(id, listeners)| (name(id), listeners.iter().map(|(action, _)| *action).collect::<Vec<_>>()))
        .collect();
    actions.sort_by(|a, b| a.0.cmp(&b.0));
    format!(
        "a11y nodes {:#?}\nfocus {}\nbounds {bounds:?}\nfocusable {focusable:?}\nactions {actions:?}",
        nodes_text(&tree.nodes),
        name(&tree.focus),
    )
}

struct Page(Rc<Shared>);

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let shared = self.0.clone();
        let build = shared.clone();
        let unit = retained(UNIT, 1_000 + shared.version.get(), move |_, _| build.unit()).patchable_relayout();
        let builder = shared.clone();
        let rows = list(shared.state.clone(), move |ix, _, _| {
            builder.asked.borrow_mut().push(ix);
            builder.row(ix)
        })
        .w(px(LIST_W))
        .h(px(LIST_H));
        let mut page = div().id("page").w(px(400.)).h(px(LIST_TOP + LIST_H + 20.)).flex().flex_col();
        if shared.a11y.get() {
            page = page.role(accesskit::Role::List);
        }
        if let Some(row) = shared.described_row.get() {
            page = page.child(
                div()
                    .id("describer")
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(px(1.))
                    .h(px(1.))
                    .role(accesskit::Role::Group)
                    .a11y_relation(crate::A11yRelation::DescribedBy, [format!("row-id-{row}").into()]),
            );
        }
        if shared.layers.get() {
            // Under the list, and over its top rows only: what a row is ordered against depends on where the row is.
            page = page.child(div().id("under").absolute().top(px(LIST_TOP + 40.)).left(px(0.)).w(px(LIST_W)).h(px(90.)).bg(blue()));
        }
        page = page.child(unit).child(rows).child(div().id("footer").w(px(60.)).h(px(20.)).flex_none().bg(green()));
        if shared.layers.get() {
            page = page
                .child(div().id("over").absolute().top(px(LIST_TOP + 200.)).left(px(20.)).w(px(60.)).h(px(70.)).bg(red()))
                .child(div().id("over-small").absolute().top(px(LIST_TOP + 420.)).left(px(90.)).w(px(20.)).h(px(20.)).bg(blue()))
                .child(deferred(div().id("lifted").absolute().top(px(LIST_TOP + 120.)).left(px(10.)).w(px(40.)).h(px(130.)).bg(green())));
        }
        if shared.wrapper_focus.get() {
            return div()
                .id("wrapper")
                .role(accesskit::Role::Group)
                .track_focus(&shared.wrapper)
                .child(page)
                .into_any_element();
        }
        page.into_any_element()
    }
}

struct Fixture {
    window: AnyWindowHandle,
    view: EntityId,
    shared: Rc<Shared>,
    /// The nodes of the tree the platform has, as [`Fixture::platform_tree`] keeps them.
    platform: RefCell<std::collections::BTreeMap<accesskit::NodeId, accesskit::Node>>,
}

impl Fixture {
    fn new(cx: &mut TestAppContext, patch: bool) -> Self {
        let shared = Shared::new(cx, true);
        Self::open(cx, patch, shared)
    }

    /// A list whose rows have no measured size until the list lays them out: it hints 32 for each, and
    /// measures `overdraw` pixels past the rows it shows.
    fn estimated(cx: &mut TestAppContext, patch: bool, overdraw: f32, overscan: f32) -> Self {
        let shared = Shared::with_overdraw(cx, false, overdraw, overscan);
        Self::open(cx, patch, shared)
    }

    fn open(cx: &mut TestAppContext, patch: bool, shared: Rc<Shared>) -> Self {
        let window = cx.open_window(size(px(400.), px(LIST_TOP + LIST_H + 20.)), {
            let shared = shared.clone();
            move |_, _| Page(shared)
        });
        let window = AnyWindowHandle::from(window);
        let view = cx
            .update_window(window, |view, window, cx| {
                window.set_dom_hit_testing(true);
                window.set_a11y_active_for_tests(shared.a11y.get());
                window.set_contained_patches(true);
                window.set_scroll_patch(patch);
                window.set_scroll_patch_gate(Some(Rc::new(|_, _, _| None)));
                let patched = shared.clone();
                window.set_frame_patcher(Some(Rc::new(move |window: &mut Window, cx: &mut App| {
                    let mut units = Vec::new();
                    if patched.patch_unit.get() {
                        units.push((ElementId::from(UNIT), patched.unit()));
                    }
                    if let Some(row) = patched.patch_row.get() {
                        units.push((ElementId::from(("row", row)), patched.row_inner(row)));
                    }
                    if units.is_empty() {
                        return false;
                    }
                    let outcome = window.repaint_in_place(units, cx, |_, _| true);
                    patched.seen.borrow_mut().push(outcome.as_ref().map(|_| ()).map_err(|decline| *decline));
                    outcome.is_ok()
                })));
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                view.entity_id()
            })
            .unwrap();
        let fixture = Self { window, view, shared, platform: RefCell::default() };
        fixture.point_at(cx, POINTER);
        fixture.draw(cx);
        fixture
    }

    fn draw(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| window.draw(cx).clear(cx)).unwrap();
    }

    fn point_at(&self, cx: &mut TestAppContext, at: (f32, f32)) {
        let at = point(px(at.0), px(at.1));
        cx.update_window(self.window, |_, window, cx| {
            let moved = MouseMoveEvent { position: at, pressed_button: None, modifiers: Default::default() };
            window.dispatch_event(PlatformInput::MouseMove(moved), cx);
        })
        .unwrap();
        self.draw(cx);
    }

    /// A wheel event at the pointer that moves the rows up by `by`: the frame it draws is the frame shown.
    fn wheel(&self, cx: &mut TestAppContext, by: f32) {
        self.wheel_after(cx, by, |_| {});
    }

    /// [`Self::wheel`], with `before` done to the window in the same update, so that nothing draws between.
    fn wheel_after(&self, cx: &mut TestAppContext, by: f32, before: impl FnOnce(&mut Window)) {
        cx.update_window(self.window, |_, window, cx| {
            before(window);
            let event = ScrollWheelEvent {
                position: point(px(POINTER.0), px(POINTER.1)),
                delta: ScrollDelta::Pixels(point(px(0.), px(-by))),
                ..Default::default()
            };
            window.dispatch_event(PlatformInput::ScrollWheel(event), cx);
        })
        .unwrap();
    }

    /// Writes the offset of the list as an embedder does, without a wheel, and says it scrolled: the frame
    /// it draws is the frame shown.
    fn write_offset(&self, cx: &mut TestAppContext, to: f32) {
        let state = self.shared.state.clone();
        let view = self.view;
        cx.update_window(self.window, move |_, window, cx| {
            state.set_offset_from_scrollbar(point(px(0.), px(-to)));
            window.note_list_scrolled(view);
            cx.notify(view);
        })
        .unwrap();
    }

    /// Writes the offset as an embedder that scrolls with no notification does: the list is said to have
    /// scrolled, and nothing else is invalidated.
    fn write_offset_quietly(&self, cx: &mut TestAppContext, to: f32) {
        let state = self.shared.state.clone();
        let view = self.view;
        cx.update_window(self.window, move |_, window, _| {
            state.set_offset_from_scrollbar(point(px(0.), px(-to)));
            window.note_list_scrolled(view);
        })
        .unwrap();
    }

    /// How many frames this window has swapped in: a patch and a translate swap none.
    fn built_whole(&self, cx: &mut TestAppContext) -> u64 {
        self.with_window(cx, |window, _| window.rendered_serial())
    }

    fn scrolled(&self) -> f32 {
        f32::from(self.shared.state.scrolled())
    }

    fn rows(&self, cx: &mut TestAppContext) -> std::ops::Range<usize> {
        cx.update_window(self.window, |_, window, _| window.scroll_patch_rows()[0].clone()).unwrap()
    }

    /// The scroll position that has `count` rows more at the bottom than the rows shown, one pixel of the last.
    fn bringing_in_below(&self, cx: &mut TestAppContext, count: usize) -> f32 {
        let rows = self.rows(cx);
        top(rows.end + count - 1) - LIST_H + 1.
    }

    /// The scroll position that has `count` rows more at the top, one pixel of the first.
    fn bringing_in_above(&self, cx: &mut TestAppContext, count: usize) -> f32 {
        let rows = self.rows(cx);
        top(rows.start - count + 1) - 1.
    }

    fn scroll_to(&self, cx: &mut TestAppContext, to: f32) {
        self.wheel(cx, to - self.scrolled());
    }

    fn counters(&self, cx: &mut TestAppContext) -> crate::ScrollPatchCounters {
        cx.update_window(self.window, |_, window, _| window.scroll_patch_counters()).unwrap()
    }

    /// Focuses `handle` and draws the frame that has the focus.
    fn focus(&self, cx: &mut TestAppContext, handle: &FocusHandle) {
        self.with_window(cx, |window, cx| window.focus(handle, cx));
        self.draw(cx);
    }

    fn with_window<R>(&self, cx: &mut TestAppContext, f: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        cx.update_window(self.window, |_, window, cx| f(window, cx)).unwrap()
    }

    fn click(window: &mut Window, at: Point<crate::Pixels>, cx: &mut App) {
        let down = MouseDownEvent { button: MouseButton::Left, position: at, modifiers: Modifiers::default(), click_count: 1, first_mouse: false };
        window.dispatch_event(PlatformInput::MouseDown(down), cx);
        let up = MouseUpEvent { button: MouseButton::Left, position: at, modifiers: Modifiers::default(), click_count: 1 };
        window.dispatch_event(PlatformInput::MouseUp(up), cx);
    }

    /// What the rendered frame is and answers with no event sent to the window: the frame, the places the
    /// pointer would hit, the tab order and the dispatch tree. Not equal across windows until
    /// [`same_window`] has the identities out of it.
    fn observe(&self, cx: &mut TestAppContext) -> String {
        let shared = self.shared.clone();
        cx.update_window(self.window, |_, window, _| {
            let mut text = frame_text(window);
            if let Err(wrong) = window.check_scroll_runs() {
                text.push_str(&format!("\nthe runs are wrong: {wrong}"));
            }
            for y in [5., 60., 105., 150., 250., 330., 400., 495., 530.] {
                let at = point(px(60.), px(y + if y < 520. { LIST_TOP } else { 0. }));
                let hits: Vec<String> = window.rendered_frame.hit_test(at, true).ids.iter().map(|id| name_of(window, *id)).collect();
                text.push_str(&format!("\n{at:?}: hits {hits:?}"));
            }
            let tabs = &window.rendered_frame.tab_stops;
            let label = |handle: &FocusHandle| shared.focus.iter().position(|focusable| focusable.id == handle.id);
            let mut forward = Vec::new();
            let mut at = tabs.next(None);
            for _ in 0..24 {
                let Some(handle) = at else { break };
                forward.push(label(&handle));
                at = tabs.next(Some(&handle.id));
            }
            let mut backward = Vec::new();
            let mut at = tabs.prev(None);
            for _ in 0..24 {
                let Some(handle) = at else { break };
                backward.push(label(&handle));
                at = tabs.prev(Some(&handle.id));
            }
            text.push_str(&format!("\ntab order {forward:?} back {backward:?}"));
            text.push_str(&format!("\n{}", shared.list_text()));
            if shared.a11y.get() {
                // The ids of the nodes differ from one window to the other: the tree is said by the names of its nodes.
                text = text.lines().filter(|line| !line.starts_with("a11y ")).collect::<Vec<_>>().join("\n");
                text.push_str(&format!("\n{}", a11y_text(window)));
            }
            same_window(&text)
        })
        .unwrap()
    }

    /// Which listener a click at some points of the list reaches, and the pointer back where it rests.
    fn clicks(&self, cx: &mut TestAppContext) -> String {
        let shared = self.shared.clone();
        let out = cx.update_window(self.window, |_, window, cx| {
            let mut out = Vec::new();
            for y in [10., 90., 160., 260., 330., 410., 490.] {
                let at = point(px(60.), px(LIST_TOP + y));
                shared.log.borrow_mut().clear();
                window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position: at, pressed_button: None, modifiers: Default::default() }), cx);
                Self::click(window, at, cx);
                out.push(format!("{at:?} click {:?}", shared.log.borrow()));
            }
            // And in the unit above the list.
            let at = point(px(60.), px(5.));
            shared.log.borrow_mut().clear();
            Self::click(window, at, cx);
            out.push(format!("{at:?} click {:?}", shared.log.borrow()));
            out.join("\n")
        })
        .unwrap();
        self.point_at(cx, POINTER);
        out
    }

    /// Settles the frame shown as a frame built whole: the rows are recorded again from where they are.
    fn draw_whole(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .unwrap();
    }

    /// A tick, which patches if it can.
    fn tick(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            window.request_tick();
            window.draw(cx).clear(cx);
        })
        .unwrap();
    }
}

/// What the rendered frame is, as a frame being built is described, and what holds the rows apart.
fn frame_text(window: &mut Window) -> String {
    std::mem::swap(&mut window.rendered_frame, &mut window.next_frame);
    let described = window.describe_frame(false);
    let primitives = window.next_frame.scene.describe_primitives();
    std::mem::swap(&mut window.rendered_frame, &mut window.next_frame);
    let frame = &window.rendered_frame;
    let name = |id: crate::HitboxId| {
        frame
            .hitboxes
            .iter()
            .find(|hitbox| hitbox.id == id)
            .map_or_else(|| "(none)".to_owned(), |hitbox| format!("{:?}", hitbox.identity))
    };
    let cursors: Vec<_> = frame
        .cursor_styles
        .iter()
        .map(|request| (request.hitbox_id.map(name), request.style))
        .collect();
    format!(
        "{described}\n{primitives}\ncursors {cursors:?}\ntooltips {}\nhitbox count {}\ndeferred {}",
        frame.tooltip_requests.len(),
        frame.hitboxes.len(),
        frame.deferred_draws.len()
    )
}

fn name_of(window: &Window, id: crate::HitboxId) -> String {
    window
        .rendered_frame
        .hitboxes
        .iter()
        .find(|hitbox| hitbox.id == id)
        .map_or_else(|| "(none)".to_owned(), |hitbox| format!("{:?}", hitbox.identity.as_ref().and_then(|identity| identity.ids.last())))
}

/// `text` without what two windows of one test do not share: the entity of the view, the focus handles and
/// the hashes of element ids hold them.
fn same_window(text: &str) -> String {
    let mut out = text.to_owned();
    for marker in ["EntityId(", "FocusId(", "hash: "] {
        let mut stripped = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(at) = rest.find(marker) {
            stripped.push_str(&rest[..at + marker.len()]);
            rest = &rest[at + marker.len()..];
            let end = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
            rest = &rest[end..];
        }
        stripped.push_str(rest);
        out = stripped;
    }
    out
}

#[track_caller]
fn assert_same(translated: &str, built: &str, what: &str) {
    if translated != built {
        std::fs::write("/tmp/z3d-translated.txt", translated).ok();
        std::fs::write("/tmp/z3d-built.txt", built).ok();
    }
    assert!(translated == built, "{what}\n{}", super::retained::first_difference(translated, built));
}

/// A step of two windows that do the same, the one translating and the other building every frame whole.
struct Pair {
    translated: Fixture,
    built: Fixture,
}

impl Pair {
    fn new(cx: &mut TestAppContext) -> Self {
        Self { translated: Fixture::new(cx, true), built: Fixture::new(cx, false) }
    }

    fn estimated(cx: &mut TestAppContext, overdraw: f32, overscan: f32) -> Self {
        Self {
            translated: Fixture::estimated(cx, true, overdraw, overscan),
            built: Fixture::estimated(cx, false, overdraw, overscan),
        }
    }

    /// Rows with text and parts, under, over and below a lifted box, which a row is ordered against by where it is.
    fn layered(cx: &mut TestAppContext) -> Self {
        let open = |cx: &mut TestAppContext, patch: bool| {
            let shared = Shared::with_overdraw(cx, true, 0., 5000.);
            shared.layers.set(true);
            shared.row_kids.set(2);
            Fixture::open(cx, patch, shared)
        };
        Self { translated: open(cx, true), built: open(cx, false) }
    }

    fn with_overscan(cx: &mut TestAppContext, overscan: f32) -> Self {
        let open = |cx: &mut TestAppContext, patch: bool| {
            let shared = Shared::with_overdraw(cx, true, 0., overscan);
            Fixture::open(cx, patch, shared)
        };
        Self { translated: open(cx, true), built: open(cx, false) }
    }

    /// Both windows are wheeled by `by` pixels at the pointer.
    fn wheel(&self, cx: &mut TestAppContext, by: f32) {
        self.translated.wheel(cx, by);
        self.built.wheel(cx, by);
    }

    #[track_caller]
    fn same(&self, cx: &mut TestAppContext, what: &str) {
        let (translated, built) = (self.translated.observe(cx), self.built.observe(cx));
        assert_same(&translated, &built, what);
    }

    /// Both windows scroll to `to`.
    fn scroll_to(&self, cx: &mut TestAppContext, to: f32) {
        self.translated.scroll_to(cx, to);
        self.built.scroll_to(cx, to);
    }
}

fn no_declines(counters: &crate::ScrollPatchCounters) {
    for decline in ScrollApplyDecline::ALL {
        assert_eq!(counters.apply_declines(decline), 0, "{decline:?}: {counters:?}");
    }
}

#[gpui::test]
fn rows_that_come_in_at_the_bottom_and_then_at_the_top_are_translates(cx: &mut TestAppContext) {
    for count in [1, 2, 5] {
        let pair = Pair::new(cx);
        pair.same(cx, "before any scroll");
        let rows = pair.translated.rows(cx);
        assert_eq!(rows.start, 0, "{rows:?}");

        // Down: `count` rows come in at the bottom, and rows leave at the top, until there are rows to come in above.
        let mut frames = 0;
        let mut step = 0;
        while pair.translated.rows(cx).start < 4 * count + 1 {
            step += 1;
            let to = pair.translated.bringing_in_below(cx, count);
            let before = pair.translated.rows(cx);
            pair.scroll_to(cx, to);
            frames += 1;
            let after = pair.translated.rows(cx);
            assert_eq!(after.end - before.end, count, "step {step} down by {count}: {before:?} to {after:?}");
            let counters = pair.translated.counters(cx);
            assert_eq!((counters.frames, counters.patched, counters.membership_frames), (frames, frames, frames), "{counters:?}");
            assert_eq!(counters.rows_built, (frames as usize * count) as u64, "{counters:?}");
            assert_eq!(counters.mispredicted, 0, "{counters:?}");
            no_declines(&counters);
            pair.same(cx, &format!("down by {count} rows, step {step}"));
        }
        assert!(pair.translated.rows(cx).start > 0);

        // Back up: `count` rows come in at the top.
        for step in 1..=3 {
            let to = pair.translated.bringing_in_above(cx, count);
            let before = pair.translated.rows(cx);
            pair.scroll_to(cx, to);
            frames += 1;
            let after = pair.translated.rows(cx);
            assert_eq!(before.start - after.start, count, "step {step} up by {count}: {before:?} to {after:?}");
            let counters = pair.translated.counters(cx);
            assert_eq!((counters.frames, counters.patched, counters.membership_frames), (frames, frames, frames), "{counters:?}");
            no_declines(&counters);
            pair.same(cx, &format!("up by {count} rows, step {step}"));
        }
        let counters = pair.translated.counters(cx);
        assert!(counters.rows_removed >= count as u64, "{counters:?}");
        assert_eq!(pair.built.counters(cx).frames, 0);
    }
}

#[gpui::test]
fn a_click_and_the_hit_test_reach_the_rows_a_translate_put_in(cx: &mut TestAppContext) {
    let translated = Fixture::new(cx, true);
    let built = Fixture::new(cx, false);
    for fixture in [&translated, &built] {
        let to = top(7) + 5.;
        fixture.scroll_to(cx, to);
    }
    let counters = translated.counters(cx);
    assert_eq!((counters.frames, counters.patched), (1, 1), "{counters:?}");
    assert!(counters.rows_built >= 1, "{counters:?}");
    // The rows 3 and 13 have focus handles: row 3 has left, row 13 is below.
    assert_same(&translated.observe(cx), &built.observe(cx), "after the scroll");
    let (a, b) = (translated.clicks(cx), built.clicks(cx));
    assert_eq!(a, b, "which listener a click reaches");
    assert!(a.contains("down"), "a click reached a row: {a}");
}

#[gpui::test]
fn the_tab_order_goes_through_the_rows_that_came_in(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    // Rows with a focus handle are every ten from 3: scroll until some come in and others have left.
    for _ in 0..8 {
        let to = pair.translated.bringing_in_below(cx, 5);
        pair.scroll_to(cx, to);
    }
    let counters = pair.translated.counters(cx);
    assert!(counters.membership_frames >= 1, "{counters:?}");
    pair.same(cx, "tab order and dispatch tree after rows came in and left");
    let observed = pair.translated.observe(cx);
    assert!(observed.contains("tab order [Some("), "a row that came in has a tab stop: {}", observed.lines().last().unwrap());
}

#[gpui::test]
fn a_programmatic_offset_write_through_the_entry_point_is_the_same_translate(cx: &mut TestAppContext) {
    let translated = Fixture::new(cx, true);
    let built = Fixture::new(cx, false);
    // As a wheel without one: only the offset is written and the list is said to have scrolled.
    for count in [1, 2, 5] {
        let to = translated.bringing_in_below(cx, count);
        translated.write_offset(cx, to);
        built.write_offset(cx, to);
        let counters = translated.counters(cx);
        assert_eq!(counters.patched, counters.frames, "{counters:?}");
        assert!(counters.membership_frames >= 1, "{counters:?}");
        no_declines(&counters);
        assert_same(&translated.observe(cx), &built.observe(cx), &format!("a write that brings in {count} rows"));
    }
    let to = translated.bringing_in_above(cx, 2);
    translated.write_offset(cx, to);
    built.write_offset(cx, to);
    assert_same(&translated.observe(cx), &built.observe(cx), "a write that brings in rows at the top");

    // Without the entry point the write is no scroll the window knows of: a frame is built whole.
    let before = translated.counters(cx).frames;
    let state = translated.shared.state.clone();
    let view = translated.view;
    let to = translated.bringing_in_below(cx, 1);
    translated.with_window(cx, move |_, cx| {
        state.set_offset_from_scrollbar(point(px(0.), px(-to)));
        cx.notify(view);
    });
    assert_eq!(translated.counters(cx).frames, before);
}

#[gpui::test]
fn an_entering_row_with_no_measured_size_is_a_membership_change_and_is_drawn_whole(cx: &mut TestAppContext) {
    let open = |cx: &mut TestAppContext, patch: bool| {
        let shared = Shared::new(cx, false);
        Fixture::open(cx, patch, shared)
    };
    let (translated, built) = (open(cx, true), open(cx, false));
    assert_same(&translated.observe(cx), &built.observe(cx), "before any scroll");
    let to = translated.scrolled() + 60.;
    translated.scroll_to(cx, to);
    built.scroll_to(cx, to);
    let counters = translated.counters(cx);
    assert_eq!((counters.frames, counters.eligible, counters.patched), (1, 0, 0), "{counters:?}");
    assert_eq!(counters.reasons(ScrollPatchReason::Membership), 1, "{counters:?}");
    assert_eq!(counters.held_cause(ScrollPatchCause::Unmeasured), 1, "{counters:?}");
    assert_same(&translated.observe(cx), &built.observe(cx), "the frame built whole");
}

#[gpui::test]
fn an_entering_row_that_is_not_the_height_it_was_measured_at_declines_and_is_drawn_whole(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let rows = pair.translated.rows(cx);
    let entering = rows.end;
    for fixture in [&pair.translated, &pair.built] {
        fixture.shared.taller.set(Some(entering));
    }
    let to = pair.translated.bringing_in_below(cx, 1);
    pair.scroll_to(cx, to);
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.eligible, counters.patched), (1, 0), "{counters:?}");
    assert_eq!(counters.apply_declines(ScrollApplyDecline::Height), 1, "{counters:?}");
    assert_eq!(counters.mispredicted, 0, "{counters:?}");
    pair.same(cx, "a row that has another height than it was measured at");
    // The state of the window is as a frame built whole leaves it: a later translate works.
    let to = pair.translated.bringing_in_below(cx, 1);
    pair.scroll_to(cx, to);
    pair.same(cx, "the frame after");
}

#[gpui::test]
fn a_row_that_defers_a_draw_declines_and_is_drawn_whole(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let entering = pair.translated.rows(cx).end;
    for fixture in [&pair.translated, &pair.built] {
        fixture.shared.deferred.set(Some(entering));
        fixture.shared.key.set(2);
        fixture.draw_whole(cx);
        fixture.draw(cx);
    }
    let before = pair.translated.counters(cx);
    let to = pair.translated.bringing_in_below(cx, 1);
    pair.scroll_to(cx, to);
    let counters = pair.translated.counters(cx);
    assert_eq!(counters.frames - before.frames, 1, "{counters:?}");
    assert_eq!(counters.apply_declines(ScrollApplyDecline::Effects), 1, "{counters:?}");
    pair.same(cx, "a row that defers a draw");
}

#[gpui::test]
fn a_row_that_comes_in_under_a_still_pointer_is_still_a_translate(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    // The rows come in at the bottom, where the pointer is.
    for fixture in [&pair.translated, &pair.built] {
        fixture.point_at(cx, (60., LIST_TOP + LIST_H - 4.));
    }
    let before = pair.translated.counters(cx);
    let to = pair.translated.bringing_in_below(cx, 2);
    for fixture in [&pair.translated, &pair.built] {
        let by = to - fixture.scrolled();
        cx.update_window(fixture.window, |_, window, cx| {
            let event = ScrollWheelEvent {
                position: point(px(60.), px(LIST_TOP + LIST_H - 4.)),
                delta: ScrollDelta::Pixels(point(px(0.), px(-by))),
                ..Default::default()
            };
            window.dispatch_event(PlatformInput::ScrollWheel(event), cx);
        })
        .unwrap();
    }
    let counters = pair.translated.counters(cx);
    assert_eq!(counters.frames - before.frames, 1, "{counters:?}");
    assert_eq!(counters.patched - before.patched, 1, "{counters:?}");
    no_declines(&counters);
    pair.same(cx, "a row under the pointer");
}

#[gpui::test]
fn a_translate_with_rows_is_followed_by_a_relayout_patch_of_the_root_before_the_list(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let to = pair.translated.bringing_in_below(cx, 2);
    pair.scroll_to(cx, to);
    let to = pair.translated.bringing_in_below(cx, 3);
    pair.scroll_to(cx, to);
    pair.same(cx, "after the translates");
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.patched, counters.membership_frames), (2, 2), "{counters:?}");

    // The unit before the list holds more boxes: its part of the frame grows, and the rows after it move in
    // every vector with the recordings of the rows that came in.
    for kids in [7, 1, 5] {
        for fixture in [&pair.translated, &pair.built] {
            fixture.shared.kids.set(kids);
            fixture.shared.version.set(fixture.shared.version.get() + 1);
        }
        pair.translated.shared.patch_unit.set(true);
        pair.translated.tick(cx);
        pair.translated.shared.patch_unit.set(false);
        pair.built.draw_whole(cx);
        let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
        assert!(patches.relayout_patches >= 1, "{patches:?}");
        assert_eq!(pair.translated.shared.seen.borrow().last(), Some(&Ok(())), "{:?}", pair.translated.shared.seen);
        pair.same(cx, &format!("a unit with {kids} boxes"));
        // And the rows are translated from the frame the patch left.
        let to = pair.translated.bringing_in_below(cx, 1);
        pair.scroll_to(cx, to);
        pair.same(cx, &format!("a translate after the patch of {kids} boxes"));
    }
    let counters = pair.translated.counters(cx);
    assert!(counters.patched >= 3, "{counters:?}");
    assert_eq!(counters.mispredicted, 0, "{counters:?}");
}

#[gpui::test]
fn a_row_that_came_in_is_patched_for_a_restyle(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let to = pair.translated.bringing_in_below(cx, 2);
    pair.scroll_to(cx, to);
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.patched, counters.membership_frames), (1, 1), "{counters:?}");
    let entered = pair.translated.rows(cx).end - 1;
    for fixture in [&pair.translated, &pair.built] {
        fixture.shared.green.borrow_mut().insert(entered);
    }
    pair.translated.shared.patch_row.set(Some(entered));
    pair.translated.tick(cx);
    pair.translated.shared.patch_row.set(None);
    pair.built.draw_whole(cx);
    let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
    assert_eq!(pair.translated.shared.seen.borrow().last(), Some(&Ok(())), "{:?} {patches:?}", pair.translated.shared.seen);
    assert_eq!(patches.patched_units, 1, "{patches:?}");
    pair.same(cx, "a row that came in, restyled in place");
}

#[gpui::test]
fn fifty_steps_up_and_down_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    pair.translated.with_window(cx, |window, _| {
        window.set_retention_verifier(Some(Rc::new(|_| String::new())));
    });
    let counts = [1, 2, 5, 3, 1, 4];
    let mut down = true;
    let mut changed = 0;
    for step in 0..50 {
        let count = counts[step % counts.len()];
        if step % 9 == 0 {
            down = !down;
        }
        let rows = pair.translated.rows(cx);
        let to = if down || rows.start < count {
            pair.translated.bringing_in_below(cx, count)
        } else {
            pair.translated.bringing_in_above(cx, count)
        };
        pair.scroll_to(cx, to);
        pair.same(cx, &format!("step {step}"));
        changed += 1;
    }
    assert_eq!(changed, 50);
    let counters = pair.translated.counters(cx);
    assert!(counters.patched >= 15, "{counters:?}");
    assert_eq!(counters.mispredicted, 0, "{counters:?}");
    pair.translated.with_window(cx, |window, _| {
        assert_eq!(window.retention_mismatches(), &[] as &[String]);
        assert!(window.retained_counters().verified >= 15);
    });
}

#[gpui::test]
fn fifty_steps_up_and_down_in_a_row_of_translates_are_the_frames_built_whole(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let counts = [1, 2, 5, 3, 1, 4];
    let mut down = true;
    for step in 0..50 {
        let count = counts[step % counts.len()];
        if step % 9 == 0 {
            down = !down;
        }
        let rows = pair.translated.rows(cx);
        let to = if down || rows.start < count {
            pair.translated.bringing_in_below(cx, count)
        } else {
            pair.translated.bringing_in_above(cx, count)
        };
        pair.scroll_to(cx, to);
        pair.same(cx, &format!("step {step}"));
    }
    let counters = pair.translated.counters(cx);
    assert_eq!(counters.patched, counters.frames, "{counters:?}");
    assert_eq!(counters.mispredicted, 0, "{counters:?}");
    no_declines(&counters);
    // After all that the rows are put from their recordings by a frame built whole, and it is the same.
    pair.translated.draw_whole(cx);
    pair.built.draw_whole(cx);
    pair.same(cx, "the frame built whole after the translates");
    assert_eq!(pair.translated.shared.asked.borrow().len() > 0, true);
}

#[gpui::test]
fn a_jump_that_keeps_none_of_the_rows_is_a_membership_change_and_is_drawn_whole(cx: &mut TestAppContext) {
    let translated = Fixture::new(cx, true);
    let built = Fixture::new(cx, false);
    let to = top(100);
    translated.write_offset(cx, to);
    built.write_offset(cx, to);
    let counters = translated.counters(cx);
    assert_eq!((counters.frames, counters.eligible, counters.patched), (1, 0, 0), "{counters:?}");
    assert_eq!(counters.reasons(ScrollPatchReason::Membership), 1, "{counters:?}");
    assert_eq!(counters.held_cause(ScrollPatchCause::Disjoint), 1, "{counters:?}");
    assert_same(&translated.observe(cx), &built.observe(cx), "the frame built whole after a jump");
    // And the next scroll is a translate from that frame.
    let to = translated.bringing_in_below(cx, 2);
    translated.scroll_to(cx, to);
    built.scroll_to(cx, to);
    let counters = translated.counters(cx);
    assert_eq!((counters.frames, counters.patched), (2, 1), "{counters:?}");
    assert_same(&translated.observe(cx), &built.observe(cx), "the translate after the jump");
}

/// The two windows of a step that restyles rows and scrolls the list: the one patches the rows and translates
/// the list in one draw, the other builds the frame whole.
impl Pair {
    /// Restyles the rows `rows` (green or back) and writes the offset `to` in one draw of the window that patches.
    /// `to` of `None` restyles without scrolling.
    fn restyle_and_scroll(&self, cx: &mut TestAppContext, rows: &[usize], green: bool, to: Option<f32>) {
        self.restyle_and_scroll_with_view(cx, rows, green, to, false)
    }

    /// As [`Pair::restyle_and_scroll`]; `notify_list` queues the view of the list, as the notify of a wheel event does.
    fn restyle_and_scroll_with_view(&self, cx: &mut TestAppContext, rows: &[usize], green: bool, to: Option<f32>, notify_list: bool) {
        for fixture in [&self.translated, &self.built] {
            for row in rows {
                let mut set = fixture.shared.green.borrow_mut();
                if green { set.insert(*row) } else { set.remove(row) };
            }
        }
        self.translated.shared.patch_row.set(None);
        let patched = rows.first().copied();
        self.translated.shared.patch_row.set(patched);
        assert!(rows.len() <= 1, "the patcher of this fixture repaints one row");
        // One update, so that nothing draws between the tick and the write.
        let (state, view) = (self.translated.shared.state.clone(), self.translated.view);
        cx.update_window(self.translated.window, move |_, window, cx| {
            window.request_tick();
            if let Some(to) = to {
                state.set_offset_from_scrollbar(point(px(0.), px(-to)));
                window.note_list_scrolled(view);
                if notify_list {
                    window.invalidator.queue_view(view);
                }
            }
            window.draw(cx).clear(cx);
        })
        .unwrap();
        self.translated.shared.patch_row.set(None);

        cx.update_window(self.built.window, |_, window, _| window.refresh()).unwrap();
        match to {
            Some(to) => self.built.write_offset(cx, to),
            None => {}
        }
        self.built.draw(cx);
    }
}

fn visible_row(fixture: &Fixture, cx: &mut TestAppContext, nth: usize) -> usize {
    fixture.rows(cx).start + nth
}

#[gpui::test]
fn a_restyle_and_a_scroll_in_one_draw_are_a_patch_then_a_translate(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    // The rows are moved once first, so that the row restyled is one that is put elsewhere than it was recorded.
    let first = pair.translated.bringing_in_below(cx, 1);
    pair.scroll_to(cx, first);
    pair.same(cx, "after a first scroll");
    let row = visible_row(&pair.translated, cx, 3);
    let before = pair.translated.counters(cx);
    let serial = pair.translated.built_whole(cx);
    let rows = pair.translated.rows(cx);

    let to = pair.translated.scrolled() + 2.;
    pair.restyle_and_scroll(cx, &[row], true, Some(to));

    let counters = pair.translated.counters(cx);
    assert_eq!(pair.translated.rows(cx), rows, "no row comes in or leaves");
    assert_eq!(counters.patched - before.patched, 1, "{counters:?}");
    assert_eq!(counters.composed, 1, "{counters:?}");
    assert_eq!(counters.membership_frames, before.membership_frames, "{counters:?}");
    assert_eq!(pair.translated.built_whole(cx), serial, "no frame was built whole");
    let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
    assert_eq!((patches.patched_frames, patches.total_declines()), (1, 0), "{patches:?}");
    assert_eq!(pair.translated.shared.seen.borrow().last(), Some(&Ok(())));
    no_declines(&counters);
    pair.same(cx, "a restyle and a scroll of 2 pixels");
}

#[gpui::test]
fn a_restyle_and_a_scroll_that_notified_the_list_are_still_a_patch_then_a_translate(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let first = pair.translated.bringing_in_below(cx, 1);
    pair.scroll_to(cx, first);
    pair.same(cx, "after a first scroll");
    let row = visible_row(&pair.translated, cx, 3);
    let before = pair.translated.counters(cx);
    let serial = pair.translated.built_whole(cx);

    let to = pair.translated.scrolled() + 2.;
    pair.restyle_and_scroll_with_view(cx, &[row], true, Some(to), true);

    let counters = pair.translated.counters(cx);
    assert_eq!((counters.patched - before.patched, counters.composed), (1, 1), "{counters:?}");
    assert_eq!(pair.translated.built_whole(cx), serial, "no frame was built whole");
    let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
    assert_eq!((patches.patched_frames, patches.total_declines()), (1, 0), "{patches:?}");
    assert!(!pair.translated.with_window(cx, |window, _| window.invalidator.has_views()), "the translate drew the list's view");
    no_declines(&counters);
    pair.same(cx, "a restyle and a scroll of 2 pixels, with the list notified");
}

#[gpui::test]
fn a_view_besides_the_scrolled_list_declines_the_patch_that_would_precede_the_translate(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let first = pair.translated.bringing_in_below(cx, 1);
    pair.scroll_to(cx, first);
    let row = visible_row(&pair.translated, cx, 3);
    pair.translated.shared.green.borrow_mut().insert(row);
    pair.translated.shared.patch_row.set(Some(row));
    let (state, view) = (pair.translated.shared.state.clone(), pair.translated.view);
    let to = pair.translated.scrolled() + 2.;
    pair.translated.with_window(cx, move |window, cx| {
        let other = cx.new(|_| ()).entity_id();
        window.request_tick();
        state.set_offset_from_scrollbar(point(px(0.), px(-to)));
        window.note_list_scrolled(view);
        window.invalidator.queue_view(view);
        window.invalidator.queue_view(other);
        window.draw(cx).clear(cx);
    });
    let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
    assert_eq!((patches.patched_frames, patches.declines(PatchDecline::PendingView)), (0, 1), "{patches:?}");
    assert_eq!(pair.translated.counters(cx).composed, 0);
}

#[gpui::test]
fn a_restyle_of_a_row_that_stays_and_rows_that_come_in_are_one_patch_and_one_translate(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let row = visible_row(&pair.translated, cx, 2);
    for count in [1, 2] {
        let before = pair.translated.counters(cx);
        let serial = pair.translated.built_whole(cx);
        let to = pair.translated.bringing_in_below(cx, count);
        pair.restyle_and_scroll(cx, &[row], count == 1, Some(to));
        let counters = pair.translated.counters(cx);
        assert_eq!(counters.composed - before.composed, 1, "{counters:?} {:?}", pair.translated.shared.seen);
        assert_eq!(counters.membership_frames - before.membership_frames, 1, "{counters:?}");
        assert_eq!(pair.translated.built_whole(cx), serial, "no frame was built whole");
        no_declines(&counters);
        assert_eq!(pair.translated.shared.seen.borrow().last(), Some(&Ok(())));
        pair.same(cx, &format!("a restyle and {count} rows in"));
    }
    assert!(pair.translated.rows(cx).start == 0 || pair.translated.rows(cx).contains(&row), "the restyled row stays");
}

#[gpui::test]
fn a_relayout_patch_prepared_before_a_scroll_write_is_finished_and_the_rows_are_translated(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    for kids in [7, 2] {
        for fixture in [&pair.translated, &pair.built] {
            fixture.shared.kids.set(kids);
            fixture.shared.version.set(fixture.shared.version.get() + 1);
        }
        let before = pair.translated.counters(cx);
        let serial = pair.translated.built_whole(cx);
        let to = pair.translated.bringing_in_below(cx, 1);
        let (shared, state, view) = (pair.translated.shared.clone(), pair.translated.shared.state.clone(), pair.translated.view);
        // One update, so that nothing draws between the tick and the draw, as the work of a commit and its frame.
        let units = pair.translated.with_window(cx, move |window, cx| {
            window.request_tick();
            let patch = shared.clone();
            let prepared = window.prepare_patch(cx, move |_, _| vec![(ElementId::from(UNIT), patch.unit())]);
            assert_eq!(prepared, Ok(()));
            state.set_offset_from_scrollbar(point(px(0.), px(-to)));
            window.note_list_scrolled(view);
            let units = window.prepared_patch_units();
            shared.patch_unit.set(true);
            window.draw(cx).clear(cx);
            shared.patch_unit.set(false);
            units
        });
        assert_eq!(units, Some(vec![ElementId::from(UNIT)]), "a scroll write does not discard what was prepared");
        let counters = pair.translated.counters(cx);
        assert_eq!(counters.composed - before.composed, 1, "{counters:?}");
        assert_eq!(pair.translated.built_whole(cx), serial, "no frame was built whole");
        let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
        assert!(patches.relayout_patches >= 1 && patches.total_declines() == 0, "{patches:?}");
        no_declines(&counters);

        pair.built.write_offset(cx, to);
        pair.built.draw_whole(cx);
        pair.same(cx, &format!("a unit with {kids} boxes prepared before the scroll"));
    }
}

#[gpui::test]
fn a_restyle_then_a_translate_then_a_restyle_of_the_same_row_are_all_patches(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let row = visible_row(&pair.translated, cx, 3);
    let serial = pair.translated.built_whole(cx);
    pair.restyle_and_scroll(cx, &[row], true, None);
    pair.same(cx, "restyled in place");
    // A translate puts the row elsewhere than it was recorded, with the new paint.
    let to = pair.translated.scrolled() + 9.;
    pair.scroll_to(cx, to);
    pair.same(cx, "translated after the restyle");
    // And a restyle of the row where it is now patches it there.
    pair.restyle_and_scroll(cx, &[row], false, None);
    pair.same(cx, "restyled where it was put");
    let to = pair.translated.scrolled() + 9.;
    pair.restyle_and_scroll(cx, &[row], true, Some(to));
    pair.same(cx, "restyled and translated again");

    assert_eq!(pair.translated.built_whole(cx), serial, "no frame was built whole");
    let counters = pair.translated.counters(cx);
    assert_eq!(counters.composed, 1, "{counters:?}");
    assert_eq!(counters.patched, 2, "{counters:?}");
    no_declines(&counters);
    let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
    assert_eq!((patches.patched_frames, patches.total_declines()), (3, 0), "{patches:?}");
    assert!(patches.rewritten_recordings >= 3, "{patches:?}");
    // The frame built whole from the recordings the patches left is the same as well.
    pair.translated.draw_whole(cx);
    pair.built.draw_whole(cx);
    pair.same(cx, "the frame built whole after them");
}

#[gpui::test]
fn fifty_steps_of_restyles_and_scrolls_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
    restyles_and_scrolls_under_the_verifier(cx, 0, 0., 5000., false);
}

#[gpui::test]
fn fifty_steps_of_restyles_and_scrolls_of_rows_with_parts_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
    restyles_and_scrolls_under_the_verifier(cx, 4, 0., 5000., false);
}

#[gpui::test]
fn fifty_steps_of_restyles_and_scrolls_the_frame_builds_again_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
    restyles_and_scrolls_under_the_verifier(cx, 4, 0., 5000., true);
}

#[gpui::test]
fn fifty_steps_of_restyles_and_scrolls_with_overdraw_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
    restyles_and_scrolls_under_the_verifier(cx, 4, 120., 5000., true);
}

#[gpui::test]
fn fifty_steps_of_restyles_and_scrolls_of_rows_with_a_short_overscan_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
    restyles_and_scrolls_under_the_verifier(cx, 4, 0., 24., true);
}

fn restyles_and_scrolls_under_the_verifier(cx: &mut TestAppContext, parts: usize, overdraw: f32, overscan: f32, rekey: bool) {
    let open = |cx: &mut TestAppContext, patch: bool| {
        let shared = Shared::with_overdraw(cx, true, overdraw, overscan);
        Fixture::open(cx, patch, shared)
    };
    let pair = Pair { translated: open(cx, true), built: open(cx, false) };
    for fixture in [&pair.translated, &pair.built] {
        fixture.shared.row_kids.set(parts);
        fixture.draw_whole(cx);
    }
    pair.translated.with_window(cx, |window, _| {
        window.set_retention_verifier(Some(Rc::new(|_| String::new())));
    });
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % bound as u64) as usize
    };
    let mut composed_expected = 0;
    for step in 0..50 {
        let rows = pair.translated.rows(cx);
        let row = rows.start + next(4);
        let restyle = next(3) != 0;
        let scroll = next(3) != 0;
        let to = scroll.then(|| match next(3) {
            0 if rows.start > 2 => pair.translated.bringing_in_above(cx, 1 + next(2)),
            1 => pair.translated.bringing_in_below(cx, 1 + next(2)),
            _ => pair.translated.scrolled() + 3. + next(24) as f32 * 0.5,
        });
        let green = !pair.translated.shared.green.borrow().contains(&row);
        match (restyle, to) {
            (true, to) => {
                composed_expected += u64::from(to.is_some());
                if rekey {
                    // The frame that follows the patch builds the row again, as a frame does for a row whose key changed.
                    for fixture in [&pair.translated, &pair.built] {
                        fixture.shared.key.set(fixture.shared.key.get() + 1);
                    }
                }
                pair.restyle_and_scroll(cx, &[row], green, to);
            }
            (false, Some(to)) => pair.scroll_to(cx, to),
            (false, None) => {}
        }
        pair.same(cx, &format!("step {step}"));
    }
    let counters = pair.translated.counters(cx);
    assert!(counters.composed >= 1, "{counters:?} of {composed_expected} steps that restyled and scrolled");
    assert_eq!(counters.mispredicted, 0, "{counters:?}");
    let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
    assert!(patches.patched_frames >= 20 && patches.rewritten_recordings >= 1, "{patches:?}");
    pair.translated.with_window(cx, |window, _| {
        assert_eq!(window.retention_mismatches(), &[] as &[String]);
    });
}

#[gpui::test]
fn a_restyle_with_a_scroll_that_cannot_be_a_translate_is_the_patch_and_a_frame_built_whole(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    let row = visible_row(&pair.translated, cx, 3);
    // A jump that keeps none of the rows: the translate declines, the patch has been made, and the frame built whole
    // after it draws the list from the offset written, with no view notified.
    pair.restyle_and_scroll(cx, &[row], true, Some(top(100)));
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.frames, counters.patched, counters.composed), (1, 0, 0), "{counters:?}");
    assert_eq!(counters.held_cause(ScrollPatchCause::Disjoint), 1, "{counters:?}");
    let patches = pair.translated.with_window(cx, |window, _| window.patch_counters());
    assert_eq!((patches.patched_frames, patches.scene_rebuilds), (1, 0), "the frame built whole replaced the scene: {patches:?}");
    pair.same(cx, "the frame built whole after a patch");
    // And the translate that follows is made from it.
    let to = pair.translated.bringing_in_below(cx, 1);
    pair.restyle_and_scroll(cx, &[row + 50], true, Some(to));
    pair.same(cx, "the translate after it");
}

/// A list that hints each row's height: the rows past the ones it shows have no measured size, and a layout
/// measures those in the overdraw as it goes.
mod overdraw {
    use super::*;

    const OVERDRAW: f32 = 512.;

    fn assert_translates(pair: &Pair, cx: &mut TestAppContext, frames: u64, serial: u64, what: &str) {
        let counters = pair.translated.counters(cx);
        assert_eq!((counters.frames, counters.patched), (frames, frames), "{what}: {counters:?}");
        assert_eq!(pair.translated.built_whole(cx), serial, "{what}: a frame was built whole");
        assert_eq!(counters.held_cause(ScrollPatchCause::UnmeasuredOverdraw), 0, "{what}: {counters:?}");
        assert_eq!(counters.mispredicted, 0, "{what}: {counters:?}");
        no_declines(&counters);
    }

    #[gpui::test]
    fn scrolling_down_over_rows_with_no_measured_size_and_back_up_is_all_translates(cx: &mut TestAppContext) {
        for overscan in [5000., 120.] {
            let pair = Pair::estimated(cx, OVERDRAW, overscan);
            pair.same(cx, "before any scroll");
            let serial = pair.translated.built_whole(cx);
            assert!(pair.translated.shared.state.measured_row(40).is_none(), "the rows far below are not measured");

            let mut frames = 0;
            for step in 0..30 {
                pair.wheel(cx, 150.);
                frames += 1;
                assert_translates(&pair, cx, frames, serial, &format!("overscan {overscan}, down, step {step}"));
                pair.same(cx, &format!("overscan {overscan}, down, step {step}"));
            }
            let counters = pair.translated.counters(cx);
            assert!(pair.translated.rows(cx).start > 100, "scrolled past many viewports: {:?}", pair.translated.rows(cx));
            assert!(counters.rows_built >= 100, "{counters:?}");
            // A row is recorded in a region that covers the view wherever it is kept, so none is built again where it is put.
            assert_eq!(counters.rows_rebuilt, 0, "overscan {overscan}: {counters:?}");

            for step in 0..30 {
                pair.wheel(cx, -150.);
                frames += 1;
                assert_translates(&pair, cx, frames, serial, &format!("overscan {overscan}, up, step {step}"));
                pair.same(cx, &format!("overscan {overscan}, up, step {step}"));
            }
            assert_eq!(pair.translated.rows(cx).start, 0);
            assert_eq!(pair.built.counters(cx).frames, 0);
        }
    }

    #[gpui::test]
    fn the_extent_and_the_wheel_clamp_are_what_the_frames_built_whole_leave(cx: &mut TestAppContext) {
        let pair = Pair::estimated(cx, OVERDRAW, 5000.);
        // Down to the end of the list: the rows are measured on the way, and the clamp of the wheel is the one
        // of the heights measured so far.
        for step in 0..120 {
            pair.wheel(cx, 400.);
            pair.same(cx, &format!("step {step}"));
        }
        assert_eq!(pair.translated.rows(cx).end, ROWS);
        assert_eq!(pair.translated.scrolled(), pair.built.scrolled());
        assert_eq!(f32::from(pair.translated.shared.state.max_offset_for_scrollbar().y), top(ROWS) - LIST_H);
    }

    #[gpui::test]
    fn rows_above_the_scroll_position_measured_by_the_translate_move_it_as_a_whole_frame_does(cx: &mut TestAppContext) {
        let pair = Pair::estimated(cx, OVERDRAW, 5000.);
        for _ in 0..12 {
            pair.wheel(cx, 150.);
        }
        let above = pair.translated.rows(cx).start - 2;
        // A row in the leading overdraw is measured again, at another height than it had.
        for fixture in [&pair.translated, &pair.built] {
            fixture.shared.taller.set(Some(above));
            fixture.shared.state.remeasure_items(above..above + 1);
        }
        let before = pair.translated.scrolled();
        let serial = pair.translated.built_whole(cx);
        let frames = pair.translated.counters(cx).frames;
        for fixture in [&pair.translated, &pair.built] {
            let to = fixture.scrolled() + 70.;
            fixture.write_offset(cx, to);
        }
        assert!(
            pair.translated.scrolled() > before + 70.,
            "the row above grew by 10 and the scroll position with it: {before} to {}",
            pair.translated.scrolled()
        );
        assert_translates(&pair, cx, frames + 1, serial, "a row above measured");
        pair.same(cx, "a row above the scroll position measured by the translate");
        // Written, not wheeled: the wheel of a frame moves from where that frame was drawn.
        for fixture in [&pair.translated, &pair.built] {
            let to = fixture.scrolled() + 150.;
            fixture.write_offset(cx, to);
        }
        pair.same(cx, "the translate after it");
    }

    #[gpui::test]
    fn a_row_with_no_measured_size_that_shows_is_still_drawn_whole(cx: &mut TestAppContext) {
        let pair = Pair::estimated(cx, 0., 5000.);
        pair.wheel(cx, 90.);
        let counters = pair.translated.counters(cx);
        assert_eq!((counters.frames, counters.patched), (1, 0), "{counters:?}");
        assert_eq!(counters.held_cause(ScrollPatchCause::Unmeasured), 1, "{counters:?}");
        pair.same(cx, "the frame built whole");
    }

    #[gpui::test]
    fn kept_rows_are_moved_over_their_whole_trip_and_never_built_where_they_are(cx: &mut TestAppContext) {
        let pair = Pair::with_overscan(cx, 100.);
        pair.same(cx, "before any scroll");
        let serial = pair.translated.built_whole(cx);
        let mut frames = 0;
        // Each step moves the rows a little: after a few they have moved much further than the overscan
        // they were kept for, and across the view, and the region they were recorded in still covers it.
        for step in 0..30 {
            pair.wheel(cx, 40.);
            frames += 1;
            let counters = pair.translated.counters(cx);
            assert_eq!((counters.frames, counters.patched), (frames, frames), "step {step}: {counters:?}");
            assert_eq!(counters.held(ScrollPatchReason::Region), 0, "step {step}: {counters:?}");
            assert_eq!(pair.translated.built_whole(cx), serial);
            no_declines(&counters);
            pair.same(cx, &format!("step {step}"));
        }
        let counters = pair.translated.counters(cx);
        assert_eq!(counters.rows_rebuilt, 0, "{counters:?}");
        assert!(counters.membership_frames >= 5, "{counters:?}");
        assert_eq!(counters.mispredicted, 0, "{counters:?}");
        // And up again.
        for step in 0..30 {
            pair.wheel(cx, -40.);
            pair.same(cx, &format!("up, step {step}"));
        }
        let counters = pair.translated.counters(cx);
        assert_eq!(counters.patched, counters.frames, "{counters:?}");
        assert_eq!(pair.translated.built_whole(cx), serial);
        // The frame built whole from the recordings the translates left is the same.
        pair.translated.draw_whole(cx);
        pair.built.draw_whole(cx);
        pair.same(cx, "the frame built whole after the translates");
    }

    #[gpui::test]
    fn a_kept_row_moved_under_the_pointer_is_still_one_frame(cx: &mut TestAppContext) {
        let pair = Pair::with_overscan(cx, 60.);
        for step in 0..10 {
            pair.wheel(cx, 25.);
            pair.same(cx, &format!("step {step}"));
        }
        let counters = pair.translated.counters(cx);
        assert_eq!(counters.rows_rebuilt, 0, "{counters:?}");
        // What a click reaches in the rows moved is what it reaches in a frame built whole.
        assert_eq!(pair.translated.clicks(cx), pair.built.clicks(cx));
    }

    #[gpui::test]
    fn fifty_random_steps_over_unmeasured_rows_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
        let pair = Pair::estimated(cx, OVERDRAW, 150.);
        pair.translated.with_window(cx, |window, _| {
            window.set_retention_verifier(Some(Rc::new(|_| String::new())));
        });
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for step in 0..50 {
            let by = match next(4) {
                0 => -(1. + next(120) as f32),
                _ => 1. + next(220) as f32,
            };
            // Writes only: the wheel of a frame moves from where that frame was drawn, which a write between two
            // translates is not.
            let offset = (pair.translated.scrolled() + by).max(0.);
            pair.translated.write_offset(cx, offset);
            pair.built.write_offset(cx, offset);
            pair.same(cx, &format!("step {step}"));
        }
        let counters = pair.translated.counters(cx);
        assert!(counters.patched >= 20, "{counters:?}");
        assert_eq!(counters.rows_rebuilt, 0, "{counters:?}");
        assert_eq!(counters.mispredicted, 0, "{counters:?}");
        pair.translated.with_window(cx, |window, _| {
            assert_eq!(window.retention_mismatches(), &[] as &[String]);
        });
    }
}

#[gpui::test]
fn a_wheel_after_a_programmatic_write_goes_on_from_the_write(cx: &mut TestAppContext) {
    let pair = Pair::new(cx);
    for fixture in [&pair.translated, &pair.built] {
        fixture.wheel(cx, 100.);
        fixture.wheel(cx, 100.);
        let to = fixture.scrolled() + 70.;
        fixture.write_offset(cx, to);
        assert_eq!(fixture.scrolled(), 270.);
        fixture.wheel(cx, 100.);
        assert_eq!(fixture.scrolled(), 370.);
        fixture.draw(cx);
    }
    pair.same(cx, "a wheel after a write");
}

#[gpui::test]
fn translates_with_boxes_under_over_and_lifted_above_the_list_are_the_frames_built_whole(cx: &mut TestAppContext) {
    let pair = Pair::layered(cx);
    pair.same(cx, "before any scroll");
    let serial = pair.translated.built_whole(cx);
    let mut frames = 0;
    // Down by one and two rows at a time, so that every row is under the boxes and over them on its way.
    for step in 0..16 {
        let to = pair.translated.bringing_in_below(cx, 1 + step % 2);
        pair.scroll_to(cx, to);
        frames += 1;
        pair.same(cx, &format!("down, step {step}"));
    }
    // By a few pixels, where no row comes in or leaves.
    for step in 0..10 {
        pair.wheel(cx, 7.5 + step as f32);
        frames += 1;
        pair.same(cx, &format!("by pixels, step {step}"));
    }
    for step in 0..14 {
        let to = pair.translated.bringing_in_above(cx, 1 + step % 2);
        pair.scroll_to(cx, to);
        frames += 1;
        pair.same(cx, &format!("up, step {step}"));
    }
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.frames, counters.patched), (frames, frames), "{counters:?}");
    assert_eq!(pair.translated.built_whole(cx), serial, "a frame was built whole");
    assert_eq!(counters.mispredicted, 0, "{counters:?}");
    no_declines(&counters);
    assert!(counters.membership_frames >= 20, "{counters:?}");
}

#[gpui::test]
fn a_patch_and_a_translate_in_one_draw_make_the_scene_once_and_are_the_frame_built_whole(cx: &mut TestAppContext) {
    for layers in [false, true] {
        let pair = match layers {
            true => Pair::layered(cx),
            false => Pair::new(cx),
        };
        // A translate leaves the scene with no slots, so the patch after it cannot write over the primitives.
        let first = pair.translated.bringing_in_below(cx, 1);
        pair.scroll_to(cx, first);
        pair.same(cx, "after a first scroll");
        let before = pair.translated.with_window(cx, |window, _| window.patch_counters());
        let serial = pair.translated.built_whole(cx);
        for step in 0..12 {
            let row = visible_row(&pair.translated, cx, 1 + step % 4);
            let to = match step % 3 {
                0 => pair.translated.bringing_in_below(cx, 1),
                1 => pair.translated.scrolled() + 3.,
                _ => pair.translated.bringing_in_above(cx, 1),
            };
            let green = !pair.translated.shared.green.borrow().contains(&row);
            pair.restyle_and_scroll(cx, &[row], green, Some(to));
            pair.same(cx, &format!("layers {layers}, step {step}"));
        }
        let after = pair.translated.with_window(cx, |window, _| window.patch_counters());
        assert_eq!(pair.translated.built_whole(cx), serial, "a frame was built whole");
        assert_eq!(after.patched_frames - before.patched_frames, 12, "{after:?}");
        assert_eq!(after.deferred_scene_rebuilds - before.deferred_scene_rebuilds, 12, "{after:?}");
        assert_eq!(after.scene_rebuilds, before.scene_rebuilds, "the translate made the scene again, not the patch: {after:?}");
        assert_eq!(pair.translated.counters(cx).composed, 12);
    }
}

/// A list whose owner declares what its rows measure, as a list of rows with a definite height does:
/// compared with a window of the same list that measures them by layout.
mod exact_sizes {
    use super::*;

    const OVERDRAW: f32 = 512.;

    /// The size of a row as its style fixes it.
    fn declare(shared: &Rc<Shared>) {
        let declared = shared.clone();
        shared.state.set_exact_item_size(move |ix, width| {
            Some(size(width?, px(height(ix) + if declared.taller.get() == Some(ix) { 10. } else { 0. })))
        });
    }

    /// A pair where the translating window has the sizes declared and the other lays them out.
    fn pair(cx: &mut TestAppContext, measure_all: bool, overscan: f32) -> Pair {
        let open = |cx: &mut TestAppContext, patch: bool| {
            let shared = Shared::with_overdraw(cx, measure_all, OVERDRAW, overscan);
            if patch {
                declare(&shared);
            }
            Fixture::open(cx, patch, shared)
        };
        Pair { translated: open(cx, true), built: open(cx, false) }
    }

    /// The rows the window shows at some point of the test, which are the rows that may be rendered when the
    /// sizes are declared.
    fn shown_ever(fixture: &Fixture, cx: &mut TestAppContext, shown: &mut BTreeSet<usize>) {
        shown.extend(fixture.rows(cx));
    }

    #[gpui::test]
    fn wheels_and_writes_over_rows_with_declared_sizes_are_the_frames_of_rows_measured_by_layout(cx: &mut TestAppContext) {
        let pair = pair(cx, false, 5000.);
        pair.same(cx, "before any scroll");
        let serial = pair.translated.built_whole(cx);
        let mut shown = BTreeSet::new();
        shown_ever(&pair.translated, cx, &mut shown);

        let mut frames = 0;
        for step in 0..30 {
            pair.wheel(cx, 150.);
            frames += 1;
            shown_ever(&pair.translated, cx, &mut shown);
            pair.same(cx, &format!("down, step {step}"));
        }
        for step in 0..8 {
            let to = pair.translated.bringing_in_below(cx, 1 + step % 3);
            for fixture in [&pair.translated, &pair.built] {
                fixture.write_offset(cx, to);
            }
            frames += 1;
            shown_ever(&pair.translated, cx, &mut shown);
            pair.same(cx, &format!("written down, step {step}"));
        }
        for step in 0..38 {
            pair.wheel(cx, -150.);
            frames += 1;
            shown_ever(&pair.translated, cx, &mut shown);
            pair.same(cx, &format!("up, step {step}"));
        }
        assert_eq!(pair.translated.rows(cx).start, 0);

        let counters = pair.translated.counters(cx);
        assert!(counters.frames >= frames - 8, "{counters:?}");
        assert_eq!(counters.patched, counters.frames, "{counters:?}");
        assert_eq!(pair.translated.built_whole(cx), serial, "a frame was built whole");
        assert_eq!(counters.held_cause(ScrollPatchCause::UnmeasuredOverdraw), 0, "{counters:?}");
        no_declines(&counters);

        let asked = pair.translated.shared.asked.borrow();
        assert!(asked.iter().all(|ix| shown.contains(ix)), "a row that never showed was rendered: {asked:?}");
        let laid_out = pair.built.shared.asked.borrow();
        assert!(laid_out.iter().any(|ix| !shown.contains(ix)), "the window that lays rows out measures rows that do not show");

        let declared = pair.translated.shared.state.measure_counters();
        let measured = pair.built.shared.state.measure_counters();
        assert_eq!((declared.by_layout, declared.exact_size_mismatches), (0, 0), "{declared:?}");
        assert!(declared.by_exact_size > 100, "{declared:?}");
        assert_eq!((measured.by_exact_size, measured.by_layout > 100), (0, true), "{measured:?}");
    }

    #[gpui::test]
    fn a_list_that_measures_all_its_rows_renders_none_that_do_not_show_when_sizes_are_declared(cx: &mut TestAppContext) {
        let pair = pair(cx, true, 5000.);
        pair.same(cx, "before any scroll");
        let shown: BTreeSet<usize> = pair.translated.rows(cx).collect();
        let asked = pair.translated.shared.asked.borrow().iter().copied().collect::<BTreeSet<_>>();
        assert!(asked.is_subset(&shown), "{asked:?} against {shown:?}");
        assert_eq!(pair.built.shared.asked.borrow().iter().copied().collect::<BTreeSet<_>>().len(), ROWS);

        let state = &pair.translated.shared.state;
        assert_eq!(f32::from(state.max_offset_for_scrollbar().y), top(ROWS) - LIST_H);
        for ix in 0..ROWS {
            assert_eq!(state.measured_row(ix).map(|(size, _)| f32::from(size.height)), Some(height(ix)), "row {ix}");
        }
        for step in 0..6 {
            pair.wheel(cx, 200.);
            pair.same(cx, &format!("step {step}"));
        }
    }

    #[gpui::test]
    fn the_extent_and_the_wheel_clamp_with_declared_sizes_are_what_layout_leaves(cx: &mut TestAppContext) {
        let pair = pair(cx, false, 5000.);
        for step in 0..120 {
            pair.wheel(cx, 400.);
            pair.same(cx, &format!("step {step}"));
        }
        assert_eq!(pair.translated.rows(cx).end, ROWS);
        assert_eq!(pair.translated.scrolled(), pair.built.scrolled());
        assert_eq!(f32::from(pair.translated.shared.state.max_offset_for_scrollbar().y), top(ROWS) - LIST_H);
    }

    #[gpui::test]
    fn a_row_remeasured_or_spliced_is_declared_again_without_being_rendered(cx: &mut TestAppContext) {
        let pair = pair(cx, false, 5000.);
        for _ in 0..12 {
            pair.wheel(cx, 150.);
        }
        let state = pair.translated.shared.state.clone();
        let below = pair.translated.rows(cx).end + 2;
        assert!(state.measured_row(below).is_some(), "a row in the overdraw is measured at its declared height");
        let asked = pair.translated.shared.asked.borrow().len();
        for invalidate in [0, 1] {
            match invalidate {
                0 => state.remeasure_items(below..below + 1),
                _ => state.splice(below..below + 1, 1),
            }
            assert!(state.measured_row(below).is_none());
            pair.translated.write_offset(cx, pair.translated.scrolled() + 1.);
            assert_eq!(state.measured_row(below).map(|(size, _)| f32::from(size.height)), Some(height(below)));
        }
        let asked = pair.translated.shared.asked.borrow()[asked..].to_vec();
        assert!(!asked.contains(&below), "{asked:?}");
    }

    #[gpui::test]
    #[should_panic(expected = "its owner declared")]
    fn a_row_that_shows_at_another_size_than_declared_is_the_owners_bug(cx: &mut TestAppContext) {
        let pair = pair(cx, false, 5000.);
        // The owner declares row 2 shorter than the builder makes it.
        let shared = pair.translated.shared.clone();
        shared.state.set_exact_item_size(|ix, width| Some(size(width?, px(height(ix) - if ix == 2 { 4. } else { 0. }))));
        shared.state.remeasure_items(0..ROWS);
        pair.translated.draw_whole(cx);
    }
}

/// A translate in a scene of about 2000 primitives, one row coming in and one leaving per step.
/// `GPUI_BENCH_ROUNDS` sets how many rounds of 20 steps are timed (default 5).
/// `cargo test -p gpui --release --features test-support --lib -- --ignored --nocapture translate_scene_bench`
#[gpui::test]
#[ignore]
fn translate_scene_bench(cx: &mut TestAppContext) {
    let rounds: usize = std::env::var("GPUI_BENCH_ROUNDS").ok().and_then(|rounds| rounds.parse().ok()).unwrap_or(5);
    let shared = Shared::with_overdraw(cx, true, 0., 5000.);
    shared.small_kids.set(60);
    let fixture = Fixture::open(cx, true, shared);
    let (primitives, operations) = fixture.with_window(cx, |window, _| {
        let scene = &window.rendered_frame.scene;
        (scene.quads.len() + scene.monochrome_sprites.len(), scene.paint_operations.len())
    });
    for (name, step) in [("a row in and a row out", true), ("no row in or out", false), ("a restyled row and a row in and out", true)] {
        let restyles = name.starts_with("a restyled");
        let before = fixture.counters(cx);
        let mut total = std::time::Duration::ZERO;
        let mut steps = 0;
        for round in 0..=rounds {
            for ix in 0..20 {
                // Down for ten steps and up for ten, so that the rows stay within the list.
                let down = ix < 10;
                let start_row = fixture.rows(cx).start;
                let by = match (step, down) {
                    (true, true) => top(start_row + 1) + 1. - fixture.scrolled(),
                    (true, false) => top(start_row) - 1. - fixture.scrolled(),
                    (false, down) => if down { 1. } else { -1. },
                };
                let start = std::time::Instant::now();
                match restyles {
                    false => fixture.wheel(cx, by),
                    true => {
                        // One update that ticks and writes the offset, as a commit that scrolls does.
                        let row = start_row + 2;
                        let shared = fixture.shared.clone();
                        let green = !shared.green.borrow().contains(&row);
                        match green {
                            true => shared.green.borrow_mut().insert(row),
                            false => shared.green.borrow_mut().remove(&row),
                        };
                        shared.patch_row.set(Some(row));
                        let (state, view) = (shared.state.clone(), fixture.view);
                        let to = fixture.scrolled() + by;
                        cx.update_window(fixture.window, move |_, window, cx| {
                            window.request_tick();
                            state.set_offset_from_scrollbar(point(px(0.), px(-to)));
                            window.note_list_scrolled(view);
                            window.draw(cx).clear(cx);
                        })
                        .unwrap();
                        shared.patch_row.set(None);
                    }
                }
                if round > 0 {
                    total += start.elapsed();
                    steps += 1;
                }
            }
        }
        let counters = fixture.counters(cx);
        let patches = fixture.with_window(cx, |window, _| window.patch_counters());
        println!(
            "translate_scene_bench: {name}: {:?} per step, {primitives} primitives, {operations} operations; frames {} patched {} membership {} whole {}; patch frames {} scene rebuilds {} deferred {}",
            total / steps,
            counters.frames - before.frames,
            counters.patched - before.patched,
            counters.membership_frames - before.membership_frames,
            fixture.built_whole(cx),
            patches.patched_frames,
            patches.scene_rebuilds,
            patches.deferred_scene_rebuilds,
        );
    }
}

/// A scroll down a row at a time over rows whose sizes the list has not measured, in a scene of about
/// 2000 primitives: each step brings a row in and measures the next one in the overdraw, by layout or from
/// the size declared for it. `GPUI_BENCH_STEPS` sets how many steps are timed (default 100).
/// `cargo test -p gpui --release --features test-support --lib -- --ignored --nocapture exact_size_scroll_bench`
#[gpui::test]
#[ignore]
fn exact_size_scroll_bench(cx: &mut TestAppContext) {
    let steps: usize = std::env::var("GPUI_BENCH_STEPS").ok().and_then(|steps| steps.parse().ok()).unwrap_or(100);
    let open = |cx: &mut TestAppContext, declared: bool| {
        let shared = Shared::with_overdraw(cx, false, 512., 5000.);
        shared.small_kids.set(60);
        if declared {
            let sized = shared.clone();
            sized.state.set_exact_item_size(|ix, width| Some(size(width?, px(height(ix)))));
        }
        Fixture::open(cx, true, shared)
    };
    // Alternating, so that the machine's state is the same for both.
    let mut results = Vec::new();
    for _ in 0..3 {
        for declared in [false, true] {
            let fixture = open(cx, declared);
            let mut total = std::time::Duration::ZERO;
            for _ in 0..steps {
                let by = top(fixture.rows(cx).start + 1) + 1. - fixture.scrolled();
                let start = std::time::Instant::now();
                fixture.wheel(cx, by);
                total += start.elapsed();
            }
            let counters = fixture.counters(cx);
            let measured = fixture.shared.state.measure_counters();
            println!(
                "exact_size_scroll_bench: declared {declared}: {:?} per step; frames {} patched {} membership {} whole {}; measured by layout {} by declared size {}; rows asked {}",
                total / steps as u32,
                counters.frames,
                counters.patched,
                counters.membership_frames,
                fixture.built_whole(cx),
                measured.by_layout,
                measured.by_exact_size,
                fixture.shared.asked.borrow().len(),
            );
            results.push((declared, total / steps as u32));
        }
    }
    for declared in [false, true] {
        let mut times: Vec<_> = results.iter().filter(|result| result.0 == declared).map(|result| result.1).collect();
        times.sort();
        println!("exact_size_scroll_bench: declared {declared}: median {:?} per step", times[times.len() / 2]);
    }
}

/// What a translate that builds rows and takes rows out tells the platform: a shift of the list, with the rows that come
/// in drawn where they are built (see [`super::scroll_patch`]).
#[gpui::test]
fn rows_that_come_and_go_are_drawn_over_a_shift_of_the_list(cx: &mut TestAppContext) {
    use super::scroll_patch_tests::shift::assert_the_shift_explains_the_difference;
    let fixture = Fixture::new(cx, true);
    let present = |cx: &mut TestAppContext| fixture.with_window(cx, |window, _| window.present());
    let draws = |cx: &mut TestAppContext| {
        fixture.with_window(cx, |window, _| window.platform_window.as_test().unwrap().damage_draws())
    };
    present(cx);
    let (mut explained, mut membership) = (0, 0);
    for step in 0..14 {
        // Down by a row and a bit, and then up.
        let to = if step < 8 { fixture.bringing_in_below(cx, 1) } else { fixture.bringing_in_above(cx, 1) };
        let before = fixture.counters(cx);
        fixture.scroll_to(cx, to);
        present(cx);
        let after = fixture.counters(cx);
        if after.patched == before.patched {
            continue;
        }
        let draws = draws(cx);
        let [.., previous, last] = draws.as_slice() else { panic!("two frames were presented") };
        assert!(after.shifted > before.shifted, "step {step}: the translate has a shift: {after:?} {:?}", last.damage);
        assert_the_shift_explains_the_difference(previous, last);
        explained += 1;
        membership += after.membership_frames - before.membership_frames;
    }
    let counters = fixture.counters(cx);
    assert!(explained >= 10 && membership >= 10, "{explained} {membership} {counters:?}");
    assert!(counters.rows_built >= 10 && counters.rows_removed >= 1, "{counters:?}");
}

// With the accessibility tree built, a translate edits the tree the frame shown sent: the rows that stay have
// the bounds a replay gives them, the rows that leave are out of it and the rows that come in are in it.

impl Pair {
    /// Rows that are nodes of the accessibility tree, under a list node, with a screen reader connected.
    fn a11y(cx: &mut TestAppContext, overscan: f32) -> Self {
        Self::a11y_with(cx, overscan, |_| {})
    }

    /// [`Self::a11y`], with the page `configure`d before it is drawn.
    fn a11y_with(cx: &mut TestAppContext, overscan: f32, configure: impl Fn(&Shared)) -> Self {
        let open = |cx: &mut TestAppContext, patch: bool| {
            let shared = Shared::with_overdraw(cx, true, 0., overscan);
            shared.a11y.set(true);
            configure(&shared);
            let fixture = Fixture::open(cx, patch, shared);
            fixture.with_window(cx, |window, _| {
                window.platform_window.as_test().expect("a test window").record_a11y_updates();
            });
            fixture.draw_whole(cx);
            fixture
        };
        Self { translated: open(cx, true), built: open(cx, false) }
    }

    /// What the platform of each window holds, which is the same tree.
    #[track_caller]
    fn same_platform_tree(&self, cx: &mut TestAppContext, what: &str) {
        let (translated, built) = (self.translated.platform_tree(cx), self.built.platform_tree(cx));
        assert_same(&translated, &built, what);
    }
}

impl Fixture {
    /// The tree an adapter has made of the updates sent so far: a whole tree replaces what it had, a partial one
    /// replaces the nodes it holds, and what the root no longer reaches is gone. As text, in the order of the ids.
    fn platform_tree(&self, cx: &mut TestAppContext) -> String {
        let updates = self.with_window(cx, |window, _| window.platform_window.as_test().expect("a test window").take_a11y_updates());
        let mut held = self.platform.borrow_mut();
        for update in updates {
            if update.tree.is_some() {
                held.clear();
            }
            held.extend(update.nodes);
            let mut reached = BTreeSet::new();
            let mut pending = vec![accesskit::NodeId(0)];
            while let Some(id) = pending.pop() {
                if reached.insert(id.0) {
                    let node = held.get(&id).unwrap_or_else(|| panic!("the tree has no node {id:?}, which a node of it lists as a child"));
                    pending.extend(node.children().iter().copied());
                }
            }
            held.retain(|id, _| reached.contains(&id.0));
        }
        let nodes: Vec<_> = held.iter().map(|(id, node)| (*id, node.clone())).collect();
        let mut lines = nodes_text(&nodes);
        lines.sort();
        format!("{lines:#?}")
    }

    /// The labels of the nodes the tree has, in its order.
    fn tree_labels(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.with_window(cx, |window, _| {
            window.a11y.last_tree_update().expect("the tree is built").nodes.iter().filter_map(|(_, node)| node.label().map(str::to_owned)).collect()
        })
    }

    /// Asks the node of the row `ix` for its action, as a screen reader does, and says what ran.
    fn press(&self, cx: &mut TestAppContext, ix: usize) -> Vec<String> {
        self.shared.log.borrow_mut().clear();
        let label = format!("Row {ix}");
        let target = self.with_window(cx, |window, _| {
            window.a11y.last_tree_update().expect("the tree is built").nodes.iter().find(|(_, node)| node.label() == Some(label.as_str())).map(|(id, _)| *id)
        });
        let Some(target) = target else {
            return vec![format!("no node for row {ix}")];
        };
        self.with_window(cx, |window, cx| {
            let request = accesskit::ActionRequest { action: accesskit::Action::Click, target_tree: accesskit::TreeId::ROOT, target_node: target, data: None };
            window.handle_a11y_action(request, cx);
        });
        self.shared.log.borrow().clone()
    }
}

#[gpui::test]
fn with_the_accessibility_tree_built_rows_that_come_in_and_leave_are_a_translate_and_the_tree_is_the_frame_built_whole(cx: &mut TestAppContext) {
    for count in [1, 2, 5] {
        let pair = Pair::a11y(cx, 5000.);
        pair.same(cx, "before any scroll");
        pair.same_platform_tree(cx, "the tree the platform has before any scroll");
        let before = pair.translated.tree_labels(cx);
        assert!(before.contains(&"Row 0".to_owned()), "{before:?}");

        let mut frames = 0;
        for step in 1..=12 {
            let to = pair.translated.bringing_in_below(cx, count);
            pair.scroll_to(cx, to);
            frames += 1;
            let counters = pair.translated.counters(cx);
            assert_eq!((counters.frames, counters.patched, counters.membership_frames), (frames, frames, frames), "{counters:?}");
            assert_eq!(counters.reasons(ScrollPatchReason::A11y), 0, "{counters:?}");
            no_declines(&counters);
            pair.same(cx, &format!("down by {count} rows, step {step}"));
            pair.same_platform_tree(cx, &format!("the tree the platform has, down by {count} rows, step {step}"));
        }
        let labels = pair.translated.tree_labels(cx);
        assert!(!labels.contains(&"Row 0".to_owned()), "a row that left is out of the tree: {labels:?}");
        let rows = pair.translated.rows(cx);
        assert!(labels.contains(&format!("Row {}", rows.end - 1)), "a row that came in is in it: {labels:?}");

        for step in 1..=4 {
            let to = pair.translated.bringing_in_above(cx, count);
            pair.scroll_to(cx, to);
            frames += 1;
            let counters = pair.translated.counters(cx);
            assert_eq!(counters.patched, frames, "{counters:?}");
            no_declines(&counters);
            pair.same(cx, &format!("up by {count} rows, step {step}"));
            pair.same_platform_tree(cx, &format!("the tree the platform has, up by {count} rows, step {step}"));
        }
        assert_eq!(pair.built.counters(cx).frames, 0);
    }
}

#[gpui::test]
fn an_action_of_a_row_that_a_translate_put_in_or_moved_reaches_its_listener(cx: &mut TestAppContext) {
    let pair = Pair::a11y(cx, 5000.);
    let to = pair.translated.bringing_in_below(cx, 3);
    pair.scroll_to(cx, to);
    let counters = pair.translated.counters(cx);
    assert_eq!(counters.patched, 1, "{counters:?}");
    let rows = pair.translated.rows(cx);
    for ix in [rows.start, rows.start + 2, rows.end - 3, rows.end - 1] {
        let (translated, built) = (pair.translated.press(cx, ix), pair.built.press(cx, ix));
        assert_eq!(translated, built, "the action of row {ix}");
        assert_eq!(translated, vec![format!("action {ix}")], "row {ix} is in the tree");
    }
    pair.same(cx, "after the actions");
}

#[gpui::test]
fn fifty_steps_with_the_accessibility_tree_built_are_the_frames_built_whole_under_the_verifier(cx: &mut TestAppContext) {
    for overscan in [5000., 100.] {
        let pair = Pair::a11y(cx, overscan);
        pair.translated.with_window(cx, |window, _| {
            window.set_retention_verifier(Some(Rc::new(|_| String::new())));
        });
        let counts = [1, 2, 5, 3, 1, 4];
        let mut down = true;
        for step in 0..50 {
            let count = counts[step % counts.len()];
            if step % 9 == 0 {
                down = !down;
            }
            let rows = pair.translated.rows(cx);
            let to = if down || rows.start < count {
                pair.translated.bringing_in_below(cx, count)
            } else {
                pair.translated.bringing_in_above(cx, count)
            };
            pair.scroll_to(cx, to);
            pair.same(cx, &format!("step {step}, overscan {overscan}"));
            pair.same_platform_tree(cx, &format!("the platform's tree, step {step}, overscan {overscan}"));
        }
        let counters = pair.translated.counters(cx);
        assert!(counters.patched >= 15, "{counters:?}");
        assert_eq!(counters.mispredicted, 0, "{counters:?}");
        assert_eq!(counters.reasons(ScrollPatchReason::A11y), 0, "{counters:?}");
        no_declines(&counters);
        assert_eq!(counters.rows_rebuilt, 0, "overscan {overscan}: {counters:?}");
        pair.translated.with_window(cx, |window, _| {
            assert_eq!(window.retention_mismatches(), &[] as &[String]);
            assert!(window.retained_counters().verified >= 15);
        });
    }
}

#[gpui::test]
fn a_screen_reader_that_comes_or_goes_between_two_scrolls_is_a_frame_built_whole_and_the_next_is_a_translate(cx: &mut TestAppContext) {
    let fixture = Fixture::new(cx, true);
    let step = |cx: &mut TestAppContext, before: &dyn Fn(&mut Window)| {
        let by = fixture.bringing_in_below(cx, 2) - fixture.scrolled();
        fixture.wheel_after(cx, by, |window| before(window));
    };
    step(cx, &|_| {});
    assert_eq!(fixture.counters(cx).patched, 1);

    // The screen reader comes in the update that wheels: the frame shown was built with no tree, so there is none to edit.
    step(cx, &|window| window.set_a11y_active_for_tests(true));
    let counters = fixture.counters(cx);
    assert_eq!((counters.frames, counters.patched), (2, 1), "the frame that has the tree built for the first time is built whole: {counters:?}");
    assert_eq!(counters.held(ScrollPatchReason::A11y), 1, "{counters:?}");
    assert!(fixture.with_window(cx, |window, _| window.a11y.last_tree_update().is_some()));

    step(cx, &|_| {});
    let counters = fixture.counters(cx);
    assert_eq!((counters.frames, counters.patched), (3, 2), "the next is a translate that edits the tree: {counters:?}");
    no_declines(&counters);

    // And it goes: the next frame is built whole, with none, and the one after is a translate.
    step(cx, &|window| window.set_a11y_active_for_tests(false));
    let counters = fixture.counters(cx);
    assert_eq!((counters.frames, counters.patched), (4, 2), "{counters:?}");
    assert_eq!(counters.held(ScrollPatchReason::A11y), 2, "{counters:?}");
    step(cx, &|_| {});
    assert_eq!(fixture.counters(cx).patched, 3);
}

#[gpui::test]
fn rows_with_an_author_id_that_no_relation_names_are_a_translate_and_the_tree_is_the_frame_built_whole(cx: &mut TestAppContext) {
    let pair = Pair::a11y_with(cx, 5000., |shared| shared.author_ids.set(true));
    for step in 1..=10 {
        let to = pair.translated.bringing_in_below(cx, 2);
        pair.scroll_to(cx, to);
        pair.same(cx, &format!("step {step}"));
        pair.same_platform_tree(cx, &format!("the platform's tree, step {step}"));
    }
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.frames, counters.patched), (10, 10), "{counters:?}");
    assert_eq!(counters.apply_declines(ScrollApplyDecline::A11y), 0, "{counters:?}");
}

#[gpui::test]
fn a_row_whose_author_id_another_node_relates_to_is_a_frame_built_whole_when_it_leaves(cx: &mut TestAppContext) {
    let pair = Pair::a11y_with(cx, 5000., |shared| {
        shared.author_ids.set(true);
        shared.described_row.set(Some(3));
    });
    let mut declined_at = None;
    for step in 1..=8 {
        let before = pair.translated.counters(cx).apply_declines(ScrollApplyDecline::A11y);
        let to = pair.translated.bringing_in_below(cx, 1);
        pair.scroll_to(cx, to);
        let after = pair.translated.counters(cx).apply_declines(ScrollApplyDecline::A11y);
        if after > before {
            declined_at = Some(pair.translated.rows(cx));
            assert!(pair.translated.rows(cx).start > 3, "the step that takes row 3 out");
        }
        pair.same(cx, &format!("step {step}"));
        pair.same_platform_tree(cx, &format!("the platform's tree, step {step}"));
    }
    assert!(declined_at.is_some(), "the translate that took the row out declined: {:?}", pair.translated.counters(cx));
    let counters = pair.translated.counters(cx);
    assert_eq!(counters.apply_declines(ScrollApplyDecline::A11y), 1, "{counters:?}");
    assert!(counters.patched >= 5, "the steps that took no row that is named out are translates: {counters:?}");
    // The relation resolves to the node of the row while it is there, as in the frame built whole.
    let labels = pair.translated.tree_labels(cx);
    assert!(!labels.contains(&"Row 3".to_owned()), "{labels:?}");
}

#[gpui::test]
fn a_row_with_no_nodes_recorded_declines_the_translate_and_is_drawn_whole(cx: &mut TestAppContext) {
    let pair = Pair::a11y(cx, 5000.);
    // A row recorded while no tree was built, and no tree built since: it has nothing to move.
    pair.translated.with_window(cx, |window, _| {
        let id = window.scroll_run_id(1);
        window.update_element_state(&id, |state: &mut crate::elements::RetainedState| state.forget_a11y_recording());
    });
    let serial = pair.translated.built_whole(cx);
    let to = pair.translated.bringing_in_below(cx, 1);
    pair.scroll_to(cx, to);
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.frames, counters.eligible, counters.patched), (1, 1, 0), "{counters:?}");
    assert_eq!(counters.apply_declines(ScrollApplyDecline::A11y), 1, "{counters:?}");
    assert_eq!(counters.apply_declines(ScrollApplyDecline::Recording), 0, "{counters:?}");
    // The frame is built whole, in the same draw: what the page holds is drawn from the rows' recordings, and the row
    // that had none made here replays as it was recorded, so the frames are not compared.
    assert!(pair.translated.built_whole(cx) > serial, "a frame was swapped in");
}

#[gpui::test]
fn a_row_named_by_a_relation_before_it_is_built_declines_when_it_comes_in(cx: &mut TestAppContext) {
    // The relation names an author id that no node has when the frame is built: `resolve_relations` keeps it all the same.
    let pair = Pair::a11y_with(cx, 5000., |shared| {
        shared.author_ids.set(true);
        shared.described_row.set(Some(25));
    });
    let mut declines = Vec::new();
    for step in 1..=12 {
        let before = pair.translated.counters(cx).apply_declines(ScrollApplyDecline::A11y);
        let to = pair.translated.bringing_in_below(cx, 1);
        pair.scroll_to(cx, to);
        if pair.translated.counters(cx).apply_declines(ScrollApplyDecline::A11y) > before {
            declines.push(pair.translated.rows(cx));
        }
        pair.same(cx, &format!("step {step}"));
        pair.same_platform_tree(cx, &format!("the platform's tree, step {step}"));
    }
    assert_eq!(declines.len(), 1, "{declines:?}");
    assert!(declines[0].contains(&25), "the translate that brought the row in declined: {declines:?}");
    let counters = pair.translated.counters(cx);
    assert!(counters.patched >= 10, "the others are translates: {counters:?}");
}

#[gpui::test]
fn a_focused_container_around_the_list_declines_only_for_a_row_that_comes_in_and_asks_for_the_active_descendant(cx: &mut TestAppContext) {
    let open = |asking: Option<usize>, cx: &mut TestAppContext| {
        let pair = Pair::a11y_with(cx, 5000., |shared| {
            shared.wrapper_focus.set(true);
            shared.asking_row.set(asking);
        });
        for fixture in [&pair.translated, &pair.built] {
            let handle = fixture.shared.wrapper.clone();
            fixture.focus(cx, &handle);
        }
        pair
    };

    // No row asks: the focus around the list costs nothing.
    let pair = open(None, cx);
    for step in 1..=8 {
        let to = pair.translated.bringing_in_below(cx, 2);
        pair.scroll_to(cx, to);
        pair.same(cx, &format!("no row asks, step {step}"));
    }
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.frames, counters.patched), (8, 8), "{counters:?}");
    assert_eq!(counters.apply_declines(ScrollApplyDecline::A11y), 0, "{counters:?}");

    // A row that comes in asks: it is the active descendant of the focused container in a frame built whole.
    let pair = open(Some(25), cx);
    let (mut declined_at, mut entered_at) = (None, None);
    for step in 1..=12 {
        let (rows_before, declines_before) =
            (pair.translated.rows(cx), pair.translated.counters(cx).apply_declines(ScrollApplyDecline::A11y));
        let to = pair.translated.bringing_in_below(cx, 1);
        pair.scroll_to(cx, to);
        if pair.translated.rows(cx).contains(&25) && !rows_before.contains(&25) {
            entered_at.get_or_insert(step);
        }
        if pair.translated.counters(cx).apply_declines(ScrollApplyDecline::A11y) > declines_before {
            declined_at.get_or_insert(step);
        }
        pair.same(cx, &format!("a row asks, step {step}"));
    }
    assert!(entered_at.is_some(), "the steps bring row 25 in");
    assert_eq!(declined_at, entered_at, "the first decline is the step that brings the row that asks in, and no step before it declined");
}

#[gpui::test]
fn a_focus_in_a_row_that_stays_is_a_translate_with_the_tree_built(cx: &mut TestAppContext) {
    let pair = Pair::a11y(cx, 5000.);
    // Row 3 has a focus handle.
    for fixture in [&pair.translated, &pair.built] {
        let handle = fixture.shared.focus[0].clone();
        fixture.focus(cx, &handle);
    }
    pair.same(cx, "after the focus");
    for step in 1..=3 {
        let to = pair.translated.bringing_in_below(cx, 1);
        pair.scroll_to(cx, to);
        assert!(pair.translated.rows(cx).contains(&3), "row 3 stays");
        pair.same(cx, &format!("step {step}"));
        pair.same_platform_tree(cx, &format!("the platform's tree, step {step}"));
    }
    let counters = pair.translated.counters(cx);
    assert_eq!((counters.frames, counters.patched), (3, 3), "{counters:?}");
    assert_eq!(counters.apply_declines(ScrollApplyDecline::A11y), 0, "{counters:?}");
}
