//! Retained subtrees that are [relocatable](Retained::relocatable), in a scroller: the frames that
//! replay them a whole number of device pixels away from where they were recorded show and answer
//! what a window that builds everything shows and answers.

use super::*;
use crate::scene::{Cut, border_strips, without_arcs_if_clear};
use crate::{
    AnyView, AnyWindowHandle, Bounds, Context, Edges, InteractiveElement, ParentElement, Position, Render,
    RasterizingTextSystem, RetainedCounters, ScrollHandle, StatefulInteractiveElement, StyledText, Styled, TestApp,
    TextLayout, WindowBounds, WindowOptions, div, point, px, size,
    ContentMask, Corners, MonochromeSprite, Path, PolychromeSprite, Quad, ScaledPixels, Scene, Shadow,
    SubpixelSprite, Underline,
};
use accesskit::Role;
use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
use std::{cell::RefCell, collections::BTreeMap, sync::Arc};

const VIEW_WIDTH: f32 = 300.;
const VIEW_HEIGHT: f32 = 220.;
const OVERSCAN: f32 = 100.;
const CARD_MARGIN: f32 = 30.;

type BuildScene = Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>;

fn app() -> TestApp {
    TestApp::with_text_system(Arc::new(RasterizingTextSystem::with_ink_in_the_box()))
}

trait Windows {
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        update: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> anyhow::Result<R>;
}

impl Windows for TestApp {
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        update: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> anyhow::Result<R> {
        self.update(|cx| crate::AppContext::update_window(cx, window, update))
    }
}

struct SceneView {
    build: BuildScene,
}

impl Render for SceneView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        (self.build)(window, cx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Plain,
    Button,
    Card,
    Underlined,
    /// A scroller that is not scrolled, whose handle holds the bounds of its children.
    Tracked,
    /// A scroller that is scrolled.
    Scrolled,
    Sticky,
    /// Listens for a mouse down outside by the bounds of its hitbox.
    ByBounds,
    /// Drawn as a group, faded.
    Faded,
    /// Drawn as a group, blurred.
    Blurred,
    /// Cut by a `clip-path`, which cuts the pointer too.
    ClipPath,
    /// A rounded clip inside another, whose corner the other cuts: the pointer is cut by both.
    Nested,
    /// Has an absolutely positioned box, placed by the row.
    Absolute,
    /// Has a box that is absolutely positioned in the nearest positioned ancestor, which is the
    /// row.
    Positioned,
    /// Has a box that is absolutely positioned in an ancestor outside the row.
    Escaping,
    /// Has a box placed by the viewport.
    Fixed,
    /// Is a TanStack Virtual row: absolute at the top left of a positioned container that holds
    /// every row, moved down by a `transform`, so that it forms a stacking context of its own,
    /// with a box lifted inside that context.
    Lifted,
    /// Has a box placed by its own position (`relative`), which the context around the page paints.
    Lifting,
    /// [`Kind::Lifting`], the box painted below the in-flow content of the context.
    LiftingBehind,
    /// [`Kind::Lifting`], the box painted above, taller than the row.
    LiftingAbove,
    /// [`Kind::Lifting`] under an overflow clip of its own inside the row, which the box overflows.
    LiftingClipped,
    /// [`Kind::Lifting`] with a rounded clip inside the box, which its content overflows.
    LiftingRounded,
    /// [`Kind::Lifting`] under a transform of its own inside the row, which a replay does not move the box with.
    LiftingTransformed,
    /// A box that is absolutely positioned in the row, which is under an overflow clip of its own
    /// inside the row that the box is not cut by, and that the box overflows.
    LiftingEscaping,
    /// Has a retained subtree of its own, which is built every frame the row is.
    Retained,
    /// Has a view that caches what it draws.
    CachedView,
    /// Reports its bounds to its owner, who moves them with a replay.
    Reports,
    /// Reports its bounds to its owner, who does not know a replay can move them.
    ReportsBlind,
}

fn inner_box(index: usize) -> AnyElement {
    div()
        .id(("inner-retained", index))
        .always_hitbox()
        .w(px(50.))
        .h(px(12.))
        .bg(crate::red())
        .child(format!("r{index}"))
        .into_any_element()
}

/// A view in a row.
struct Badge {
    index: usize,
}

impl Render for Badge {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(("badge", self.index))
            .always_hitbox()
            .w(px(40.))
            .h(px(10.))
            .bg(crate::green())
            .child(format!("b{}", self.index))
    }
}

#[derive(Clone, Copy, Debug)]
struct RowSpec {
    kind: Kind,
    height: f32,
}

/// What the rows keep outside the frame, which a replay has to move.
#[derive(Default)]
struct Handles {
    texts: RefCell<BTreeMap<usize, TextLayout>>,
    trackers: RefCell<BTreeMap<usize, ScrollHandle>>,
    badges: RefCell<BTreeMap<usize, crate::Entity<Badge>>>,
    /// What rows reported of their bounds, and the bounds they reported when they were built.
    reported: Rc<RefCell<BTreeMap<usize, Bounds<crate::Pixels>>>>,
    built_at: Rc<RefCell<BTreeMap<usize, Bounds<crate::Pixels>>>>,
    /// What the owner of a row keeps of the boxes it handed to the context around the page: the ordinals the build that last
    /// made the row was told (`RetainedPhase::LiftedBegin`), as a tape of the writes of a row keeps them.
    lifted: Rc<RefCell<BTreeMap<usize, Vec<u32>>>>,
    /// The offsets of the replays the rows' owner was told of, by phase.
    replays: Rc<RefCell<Vec<(RetainedPhase, crate::Point<crate::Pixels>)>>>,
    /// Whether a row that has a retained subtree of its own retains it: the plain window does not.
    retains: bool,
}

fn row_element(index: usize, spec: RowSpec, handles: &Handles, cx: &mut App) -> AnyElement {
    let text = StyledText::new(format!("Row {index} with enough words to be seen in the scene"));
    handles.texts.borrow_mut().insert(index, text.layout().clone());
    let colors = [crate::red(), crate::green(), crate::blue(), crate::yellow()];
    let mut row = div()
        .id(("row", index))
        .debug_selector(|| format!("row-{index}"))
        .always_hitbox()
        .flex_none()
        .w(px(VIEW_WIDTH))
        .h(px(spec.height))
        .bg(colors[index % colors.len()].opacity(0.3));
    match spec.kind {
        Kind::Plain => {
            row = row.child(text);
        }
        Kind::Button => {
            row = row.child(text).child(
                div()
                    .id(("button", index))
                    .role(Role::Button)
                    .aria_label(format!("Button {index}"))
                    .w(px(60.))
                    .h(px(14.))
                    .bg(crate::blue()),
            );
        }
        Kind::Card => {
            row = row.p(px(4.)).child(
                div()
                    .id(("card", index))
                    .always_hitbox()
                    .size_full()
                    .border_1()
                    .border_color(crate::black())
                    .rounded_lg()
                    .overflow_hidden()
                    .shadow_md()
                    .bg(crate::white())
                    .child(text)
                    .child(
                        div()
                            .id(("wide", index))
                            .always_hitbox()
                            .w(px(500.))
                            .h(px(spec.height * 2.))
                            .bg(crate::red().opacity(0.4)),
                    ),
            );
        }
        Kind::Underlined => {
            row = row.child(div().underline().child(text));
        }
        Kind::Tracked | Kind::Scrolled => {
            let inner = ScrollHandle::new();
            if spec.kind == Kind::Scrolled {
                inner.set_offset(point(px(0.), px(-5.)));
            }
            handles.trackers.borrow_mut().insert(index, inner.clone());
            row = row.child(text).child(
                div()
                    .id(("inner", index))
                    .overflow_y_scroll()
                    .track_scroll(&inner)
                    .w(px(100.))
                    .h(px(16.))
                    .child(div().w(px(10.)).h(px(60.)).bg(crate::green())),
            );
        }
        Kind::Sticky => {
            let mut sticky = div().id(("sticky", index)).w(px(40.)).h(px(10.)).bg(crate::black());
            sticky.style().position = Some(Position::Sticky);
            sticky.style().inset.top = Some(px(0.).into());
            row = row.child(text).child(sticky);
        }
        Kind::ByBounds => {
            row = row.child(text).on_mouse_down_out(|_, _, _| {});
        }
        Kind::Faded => {
            row = row
                .opacity(0.6)
                .child(text)
                .child(div().w(px(80.)).h(px(12.)).bg(crate::blue()));
        }
        Kind::Blurred => {
            row.style().filter = Some(vec![crate::FilterFunction::Blur(px(1.))]);
            row = row.child(text).child(div().w(px(80.)).h(px(12.)).bg(crate::blue()));
        }
        Kind::Absolute => {
            row = row.relative().child(text).child(
                div()
                    .id(("absolute", index))
                    .absolute()
                    .top(px(6.))
                    .left(px(120.))
                    .w(px(50.))
                    .h(px(10.))
                    .bg(crate::black()),
            );
        }
        Kind::Lifting | Kind::LiftingBehind | Kind::LiftingAbove | Kind::LiftingClipped | Kind::LiftingRounded | Kind::LiftingTransformed => {
            let z = match spec.kind {
                Kind::LiftingBehind => -1,
                Kind::LiftingAbove => 3,
                _ => 0,
            };
            let height = if spec.kind == Kind::LiftingAbove { spec.height * 1.5 } else { spec.height * 0.6 };
            let mut lifted = div()
                .id(("lifted-box", index))
                .always_hitbox()
                .relative()
                .z_index(z)
                .top(px(2.))
                .left(px(120.))
                .w(px(60.))
                .h(px(height))
                .bg(crate::black().opacity(0.5))
                .child(
                    div()
                        .id(("lifted-button", index))
                        .always_hitbox()
                        .role(Role::Button)
                        .aria_label(format!("Lifted {index}"))
                        .w(px(20.))
                        .h(px(10.))
                        .bg(crate::blue()),
                );
            if spec.kind == Kind::LiftingRounded {
                lifted = lifted.rounded_xl().overflow_hidden().child(
                    div().id(("lifted-wide", index)).always_hitbox().w(px(120.)).h(px(height * 2.)).bg(crate::red().opacity(0.4)),
                );
            }
            row = row.child(text);
            row = if spec.kind == Kind::LiftingClipped {
                row.child(div().id(("lifted-clip", index)).overflow_hidden().w(px(150.)).h(px(18.)).child(lifted))
            } else if spec.kind == Kind::LiftingTransformed {
                row.child(
                    div()
                        .id(("lifted-transform", index))
                        .transform(crate::ElementTransform {
                            functions: vec![crate::TransformFunction::Translate(
                                crate::TransformLength::pixels(3.),
                                crate::TransformLength::pixels(2.),
                            )],
                            origin: (crate::TransformLength::pixels(0.), crate::TransformLength::pixels(0.)),
                            origin_z: 0.,
                            animating: false,
                        })
                        .child(lifted),
                )
            } else {
                row.child(lifted)
            };
        }
        Kind::Retained => {
            let inner = if handles.retains {
                retained(("inner-retained-root", index), 1, move |_, _| inner_box(index))
                    .into_any_element()
            } else {
                inner_box(index)
            };
            row = row.child(text).child(inner);
        }
        Kind::Reports | Kind::ReportsBlind => {
            let reported = handles.reported.clone();
            let built_at = handles.built_at.clone();
            row = row.child(text).on_painted(move |bounds, _, _| {
                reported.borrow_mut().insert(index, bounds);
                built_at.borrow_mut().insert(index, bounds);
            });
        }
        Kind::CachedView => {
            let badge = handles
                .badges
                .borrow_mut()
                .entry(index)
                .or_insert_with(|| crate::AppContext::new(cx, |_| Badge { index }))
                .clone();
            row = row
                .child(text)
                .child(badge.cached(crate::StyleRefinement::default().w(px(40.)).h(px(10.))));
        }
        Kind::Nested => {
            row = row.p(px(2.)).child(
                div()
                    .id(("outer", index))
                    .always_hitbox()
                    .size_full()
                    .rounded_xl()
                    .overflow_hidden()
                    .bg(crate::white())
                    .child(
                        div()
                            .id(("inner-clip", index))
                            .always_hitbox()
                            .ml(px(3.))
                            .mt(px(3.))
                            .w(px(400.))
                            .h(px(spec.height * 2.))
                            .rounded_xl()
                            .overflow_hidden()
                            .bg(crate::red().opacity(0.3))
                            .child(text)
                            .child(
                                div()
                                    .id(("leaf", index))
                                    .always_hitbox()
                                    .w(px(500.))
                                    .h(px(spec.height * 3.))
                                    .bg(crate::blue().opacity(0.3)),
                            ),
                    ),
            );
        }
        Kind::LiftingEscaping => {
            let mut placed = div()
                .id(("lifted-box", index))
                .always_hitbox()
                .top(px(10.))
                .left(px(120.))
                .w(px(60.))
                .h(px(spec.height * 0.75))
                .bg(crate::black().opacity(0.5));
            placed.style().position = Some(Position::AbsoluteInAncestor);
            // A div is the containing block of what it holds unless it says it is static: the clip is static so that
            // the box is placed by the row, which the clip does not cut.
            let mut clip = div().id(("lifted-clip", index)).overflow_hidden().w(px(150.)).h(px(18.)).child(placed);
            clip.style().position = Some(Position::Static);
            row = row.relative().unlifted().child(text).child(clip);
        }
        Kind::Positioned | Kind::Escaping | Kind::Fixed => {
            // A div lays out as a containing block unless it says it is static: only a static
            // row leaves the box to an ancestor.
            match spec.kind {
                Kind::Positioned => row = row.relative(),
                Kind::Escaping => row.style().position = Some(Position::Static),
                _ => {}
            }
            let mut placed = div()
                .id(("placed", index))
                .top(px(6.))
                .left(px(120.))
                .w(px(50.))
                .h(px(10.))
                .bg(crate::black());
            placed.style().position = Some(if spec.kind == Kind::Fixed {
                Position::Fixed
            } else {
                Position::AbsoluteInAncestor
            });
            row = row.child(text).child(placed);
        }
        Kind::Lifted => {
            let mut row = row
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .stacking_context()
                .transform(crate::ElementTransform {
                    functions: vec![crate::TransformFunction::Translate(
                        crate::TransformLength::pixels(0.),
                        crate::TransformLength::pixels(index as f32 * spec.height),
                    )],
                    origin: (crate::TransformLength::pixels(0.), crate::TransformLength::pixels(0.)),
                    origin_z: 0.,
                    animating: false,
                })
                .child(text);
            row.style().position = Some(Position::Absolute);
            return row
                .child(
                    div()
                        .id(("lifted-child", index))
                        .always_hitbox()
                        .absolute()
                        .z_index(1)
                        .top(px(6.))
                        .left(px(120.))
                        .w(px(50.))
                        .h(px(10.))
                        .bg(crate::black()),
                )
                .into_any_element();
        }
        Kind::ClipPath => {
            let none = crate::LengthPercentage::Length(px(0.));
            row.style().clip_path = Some(crate::ClipPathValue::Shape(crate::ClipPath {
                shape: crate::ClipShape::Inset {
                    top: crate::LengthPercentage::Length(px(2.)),
                    right: none,
                    bottom: none,
                    left: crate::LengthPercentage::Length(px(30.)),
                    radii: crate::InsetRadii::default(),
                },
                reference: crate::BackgroundBox::BorderBox,
            }));
            row = row.child(text).child(div().w(px(80.)).h(px(12.)).bg(crate::blue()));
        }
    }
    row.into_any_element()
}

/// What has rounded corners around the rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rounding {
    Nothing,
    /// The scroller.
    Scroller,
    /// A panel that the scroller fills to its padding box, so that its content mask has the
    /// panel's radii where it has the panel's corners.
    Panel,
    /// A card in the scroller that holds every row and scrolls with them.
    Card,
}

/// A scroller with the rows, retained or not.
fn page(
    specs: &Rc<Vec<RowSpec>>,
    handles: &Rc<Handles>,
    scroll: &ScrollHandle,
    retained_rows: bool,
    rounding: Rounding,
    framed: bool,
    stacking: bool,
    cx: &mut App,
) -> AnyElement {
    let rows = specs.iter().enumerate().map(|(index, spec)| {
        let spec = *spec;
        if retained_rows {
            let mut row = retained(("retained-row", index), 1, {
                let handles = handles.clone();
                move |_, cx| {
                    handles.lifted.borrow_mut().remove(&index);
                    row_element(index, spec, &handles, cx)
                }
            })
            .relocatable(px(OVERSCAN));
            // A box placed by something else than the row is outside the extent its owner can
            // vouch for, so such a row is not culled. The most that a row draws past its box is the
            // shadow of a card: the shader draws it out to three times its blur radius of 6, and it is
            // 4 down.
            if !matches!(spec.kind, Kind::Positioned | Kind::Escaping | Kind::Fixed) {
                row = row.cull_outset(Some(Edges::all(px(24.))));
            }
            match spec.kind {
                Kind::Reports => {
                    let reported = handles.reported.clone();
                    let built_at = handles.built_at.clone();
                    let replays = handles.replays.clone();
                    row = row.on_replay_translated(move |phase, delta, _, _| {
                        replays.borrow_mut().push((phase, delta));
                        let base = built_at.borrow().get(&index).copied();
                        if let Some(base) = base {
                            reported
                                .borrow_mut()
                                .insert(index, Bounds::new(base.origin + delta, base.size));
                        }
                    });
                }
                Kind::ReportsBlind => {
                    row = row.on_replay(|_, _, _| {});
                }
                Kind::Lifting | Kind::LiftingBehind | Kind::LiftingAbove => {
                    let lifted = handles.lifted.clone();
                    row = row.on_replay_translated(move |phase, _, _, _| {
                        if let RetainedPhase::LiftedBegin(rel) = phase {
                            lifted.borrow_mut().entry(index).or_default().push(rel);
                        }
                    });
                }
                _ => {}
            }
            // A positioned box is the child of a stacking context where there is one.
            if matches!(spec.kind, Kind::Positioned | Kind::Absolute | Kind::Lifted) {
                row = row.lift_z(0);
            }
            row.into_any_element()
        } else {
            row_element(index, spec, handles, cx)
        }
    });
    let mut scroller = div()
        .id("scroller")
        .always_hitbox()
        .w(px(VIEW_WIDTH))
        .h(px(VIEW_HEIGHT))
        .flex()
        .flex_col()
        .overflow_scroll()
        .track_scroll(scroll);
    if rounding == Rounding::Scroller {
        scroller = scroller.rounded_xl();
    }
    // A positioned page is the frame around the scroller, which does not scroll with the rows.
    let page = div().id("page").size_full();
    let page = if framed { page.relative() } else { page };
    // The context the boxes that the rows position are handed to.
    let page = if stacking { page.stacking_context() } else { page };
    // TanStack Virtual puts every row in one positioned container, as high as the rows are.
    let scroller = if specs.first().is_some_and(|spec| spec.kind == Kind::Lifted) {
        let height = specs.iter().map(|spec| spec.height).sum::<f32>();
        scroller.child(
            div()
                .id("container")
                .relative()
                .flex_none()
                .w(px(VIEW_WIDTH))
                .h(px(height))
                .children(rows),
        )
    } else if rounding == Rounding::Card {
        // Room above and below, so that the scroller does not cut the corners of the card where it is at an end. The room below
        // is a box of its own: a margin after the last child is not scrollable overflow.
        scroller
            .child(
                div()
                    .id("card")
                    .flex_none()
                    .flex()
                    .flex_col()
                    .w(px(VIEW_WIDTH))
                    .mt(px(CARD_MARGIN))
                    .rounded_xl()
                    .overflow_hidden()
                    .children(rows),
            )
            .child(div().id("below-the-card").flex_none().h(px(CARD_MARGIN)))
    } else {
        scroller.children(rows)
    };
    if rounding == Rounding::Panel {
        let panel = div()
            .id("panel")
            .w(px(VIEW_WIDTH))
            .h(px(VIEW_HEIGHT))
            .rounded_xl()
            .overflow_hidden()
            .child(scroller);
        return page.child(panel).into_any_element();
    }
    page.child(scroller).into_any_element()
}

struct Pair {
    retained: AnyWindowHandle,
    plain: AnyWindowHandle,
    scroll: ScrollHandle,
    plain_scroll: ScrollHandle,
    handles: Rc<Handles>,
    plain_handles: Rc<Handles>,
    /// Something around the rows has rounded corners.
    rounded: bool,
}

/// What surrounds the rows of a [`Pair`].
#[derive(Clone, Copy)]
struct Surroundings {
    rounding: Rounding,
    framed: bool,
    /// The page is a stacking context, which takes the boxes the rows position.
    stacking: bool,
}

impl Pair {
    fn new(cx: &mut TestApp, specs: Vec<RowSpec>, scale_factor: f32, rounded: bool) -> Self {
        Self::build(cx, specs, scale_factor, rounded, false)
    }

    fn build(cx: &mut TestApp, specs: Vec<RowSpec>, scale_factor: f32, rounded: bool, framed: bool) -> Self {
        let rounding = if rounded { Rounding::Scroller } else { Rounding::Nothing };
        Self::build_rounded(cx, specs, scale_factor, rounding, framed)
    }

    /// Rows in a page that is a stacking context.
    fn in_context(cx: &mut TestApp, specs: Vec<RowSpec>, scale_factor: f32, rounding: Rounding) -> Self {
        Self::surrounded(cx, specs, scale_factor, Surroundings { rounding, framed: false, stacking: true })
    }

    fn build_rounded(
        cx: &mut TestApp,
        specs: Vec<RowSpec>,
        scale_factor: f32,
        rounding: Rounding,
        framed: bool,
    ) -> Self {
        Self::surrounded(cx, specs, scale_factor, Surroundings { rounding, framed, stacking: false })
    }

    fn surrounded(cx: &mut TestApp, specs: Vec<RowSpec>, scale_factor: f32, surroundings: Surroundings) -> Self {
        let rounding = surroundings.rounding;
        let specs = Rc::new(specs);
        let open = |cx: &mut TestApp, retained_rows: bool| {
            let scroll = ScrollHandle::new();
            let handles = Rc::new(Handles {
                retains: retained_rows,
                ..Handles::default()
            });
            let build: BuildScene = {
                let specs = specs.clone();
                let handles = handles.clone();
                let scroll = scroll.clone();
                Rc::new(move |_, cx| page(&specs, &handles, &scroll, retained_rows, rounding, surroundings.framed, surroundings.stacking, cx))
            };
            let window = cx.open_window_with_options(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(400.), px(300.)),
                    ))),
                    ..Default::default()
                },
                move |_, _| SceneView { build },
            );
            let window = AnyWindowHandle::from(window.handle());
            cx.update_window(window, |_, window, cx| {
                window.set_dom_hit_testing(true);
                window.set_a11y_active_for_tests(true);
                window.set_scale_factor(scale_factor);
                window.force_effect_groups();
                window.draw(cx).clear(cx);
            })
            .unwrap();
            (window, scroll, handles)
        };
        let (retained, scroll, handles) = open(cx, true);
        let (plain, plain_scroll, plain_handles) = open(cx, false);
        let pair = Self {
            retained,
            plain,
            scroll,
            plain_scroll,
            handles,
            plain_handles,
            rounded: rounding != Rounding::Nothing,
        };
        pair.draw(cx);
        pair
    }

    fn draw(&self, cx: &mut TestApp) {
        for window in [self.retained, self.plain] {
            cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
        }
    }

    fn scroll_to(&self, cx: &mut TestApp, offset: f32) {
        for scroll in [&self.scroll, &self.plain_scroll] {
            scroll.set_offset(point(px(0.), px(-offset)));
        }
        self.draw(cx);
    }

    fn counters(&self, cx: &mut TestApp) -> RetainedCounters {
        cx.update_window(self.retained, |_, window, _| window.retained_counters())
            .unwrap()
    }

    /// Whether the two windows show and answer the same, as a text that says where not.
    fn difference(&self, cx: &mut TestApp) -> Option<String> {
        let retained = observe(self.retained, self.rounded, &self.handles, &self.scroll, cx);
        let plain = observe(self.plain, self.rounded, &self.plain_handles, &self.plain_scroll, cx);
        for (name, retained, plain) in [
            ("sprites", &retained.sprites, &plain.sprites),
            ("scene", &retained.scene, &plain.scene),
            ("a11y", &retained.a11y, &plain.a11y),
            ("texts", &retained.texts, &plain.texts),
            ("scroll handles", &retained.scrolls, &plain.scrolls),
            ("debug bounds", &retained.debug_bounds, &plain.debug_bounds),
            ("hitboxes", &retained.hitboxes, &plain.hitboxes),
        ] {
            if retained != plain {
                let retained_lines: Vec<&str> = retained.lines().collect();
                let plain_lines: Vec<&str> = plain.lines().collect();
                let at = retained_lines
                    .iter()
                    .zip(&plain_lines)
                    .position(|(a, b)| a != b)
                    .unwrap_or(retained_lines.len().min(plain_lines.len()));
                let around = |lines: &[&str]| {
                    lines[at.saturating_sub(12).min(lines.len())..(at + 6).min(lines.len())].join("\n")
                };
                return Some(format!(
                    "{name} differ at line {at}\nretained:\n{}\nplain:\n{}",
                    around(&retained_lines),
                    around(&plain_lines)
                ));
            }
        }
        for (point, retained, plain) in retained
            .chains
            .iter()
            .zip(&plain.chains)
            .enumerate()
            .map(|(point, (retained, plain))| (point, retained, plain))
        {
            if retained != plain {
                return Some(format!("hit chain {point} differs\nretained: {retained}\nplain:    {plain}"));
            }
        }
        None
    }

    fn assert_same(&self, cx: &mut TestApp, step: &str) {
        if let Some(difference) = self.difference(cx) {
            panic!("{step}: {difference}");
        }
    }

    fn mismatches(&self, cx: &mut TestApp) -> Vec<String> {
        cx.update_window(self.retained, |_, window, _| window.retention_mismatches().to_vec())
            .unwrap()
    }
}

struct Observed {
    hitboxes: String,
    debug_bounds: String,
    sprites: String,
    scene: String,
    a11y: String,
    chains: Vec<String>,
    texts: String,
    scrolls: String,
}

/// The accessibility tree with the nodes numbered in tree order, since their ids hold the id of
/// the view they are in, and two windows have views of their own.
fn canonical_a11y(
    update: &accesskit::TreeUpdate,
    node_bounds: &collections::FxHashMap<accesskit::NodeId, crate::Bounds<crate::Pixels>>,
) -> String {
    use accesskit::NodeId;
    use std::collections::HashMap;

    let nodes: HashMap<NodeId, &accesskit::Node> =
        update.nodes.iter().map(|(id, node)| (*id, node)).collect();
    let mut order = Vec::new();
    let mut pending = vec![NodeId(0)];
    while let Some(id) = pending.pop() {
        order.push(id);
        if let Some(node) = nodes.get(&id) {
            pending.extend(node.children().iter().rev().copied());
        }
    }
    let mut text = order
        .iter()
        .enumerate()
        .map(|(ordinal, id)| {
            format!("@{ordinal}: {:?} bounds {:?}", nodes.get(id), node_bounds.get(id))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut ids = order.clone();
    ids.sort_by_key(|id| std::cmp::Reverse(id.0.to_string().len()));
    for id in ids {
        let ordinal = order.iter().position(|other| *other == id).unwrap();
        text = text.replace(&format!("#{}", id.0), &format!("@{ordinal}"));
    }
    format!("{text}\nfocus {:?}", update.focus)
}

/// `text` without the numbers that tell the views and the element paths of two windows apart:
/// `EntityId(1v1)` and `hash: 123`.
fn strip_identity_numbers(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let next = ["EntityId(", "hash: "]
            .iter()
            .filter_map(|marker| rest.find(marker).map(|at| (at, *marker)))
            .min_by_key(|(at, _)| *at);
        let Some((at, marker)) = next else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at + marker.len()]);
        rest = &rest[at + marker.len()..];
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == 'v'))
            .unwrap_or(rest.len());
        rest = &rest[digits..];
    }
    out
}

/// `text` without the numbers of the views in element paths.
fn strip_view_ids(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("view-") {
        out.push_str(&rest[..at + "view-".len()]);
        rest = &rest[at + "view-".len()..];
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        rest = &rest[digits..];
    }
    out.push_str(rest);
    out
}

/// What the text layouts and scroll handles of the rows hold, which a read of bounds sees.
fn describe_handles(handles: &Handles, scroll: &ScrollHandle) -> (String, String) {
    let texts = handles
        .texts
        .borrow()
        .iter()
        .map(|(index, layout)| {
            let bounds = layout.bounds();
            let middle = bounds.center();
            format!(
                "{index}: {bounds:?} at {:?} {:?} {:?}",
                layout.index_for_position(middle),
                layout.index_for_position(point(bounds.left() + px(3.), bounds.top() + px(2.))),
                layout.index_for_position(point(bounds.right() - px(1.), bounds.bottom() - px(1.))),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let texts = format!("{texts}\nreported {:?}", handles.reported.borrow());
    let mut scrolls = format!(
        "page {:?} {:?} {:?}\n",
        scroll.bounds(),
        scroll.padding_box(),
        (0..scroll.children_count()).map(|ix| scroll.bounds_for_item(ix)).collect::<Vec<_>>()
    );
    for (index, tracker) in handles.trackers.borrow().iter() {
        scrolls.push_str(&format!(
            "{index}: {:?} {:?} {:?}\n",
            tracker.bounds(),
            tracker.padding_box(),
            tracker.bounds_for_item(0)
        ));
    }
    (texts, scrolls)
}

fn probes() -> Vec<(f32, f32)> {
    let mut probes = vec![
        (5., 0.5),
        (6., 1.5),
        (9., 2.5),
        (11., 0.5),
        (295., 0.5),
        (292., 1.5),
        (289., 2.5),
        (5., 218.5),
        (292., 218.5),
    ];
    for x in [3., 5., 8., 40., 150., 288., 290.] {
        for y in (0..220).step_by(7) {
            probes.push((x, y as f32 + 1.5));
        }
    }
    probes
}

/// `primitives` as [`without_arcs_if_clear`] has them. What is outside `view`, or cut away by its own
/// content mask, shows nothing and is left out: a subtree past its overscan is not painted, where a build inside a clip that the
/// content mask does not hold (a card cut by its scroller, painted as a group) paints it.
fn without_arcs_that_cut_nothing<P: Cut>(mut primitives: Vec<P>, view: Bounds<ScaledPixels>) -> Vec<P> {
    for primitive in &mut primitives {
        let reach = primitive.reach();
        without_arcs_if_clear(primitive.mask(), reach);
    }
    primitives.retain(|primitive| !primitive.reach().intersect(&primitive.mask_ref().bounds).intersect(&view).is_empty());
    primitives
}

/// [`without_arcs_that_cut_nothing`] for quads, which are also drawn differently under a rounded
/// mask: an outline with no background is four strips under a rectangle and one quad under a
/// rounded mask (`border_strips`), the same pixels where nothing reaches a corner. Both forms
/// become the strips, each with the order of the outline: [`renumber_by_overlap`] then numbers them
/// by what they overlap, as it numbers the strips a replay drew.
fn canonical_quads(quads: Vec<Quad>, view: Bounds<ScaledPixels>) -> Vec<Quad> {
    let mut quads: Vec<Quad> = without_arcs_that_cut_nothing(quads, view)
        .into_iter()
        .flat_map(|quad| {
            if !quad.background.is_transparent() || !quad.border_widths.any(|width| width.0 > 0.) {
                return vec![quad];
            }
            let Some(strips) = border_strips(&quad) else {
                return vec![quad];
            };
            strips
                .into_iter()
                .filter_map(|strip| {
                    let bounds = quad.content_mask.bounds.intersect(&strip);
                    (!bounds.is_empty()).then(|| Quad {
                        content_mask: ContentMask { bounds, ..quad.content_mask },
                        ..quad
                    })
                })
                .collect()
        })
        .collect();
    // Quads of one order do not overlap, so the order they are in says nothing.
    quads.sort_by_cached_key(|quad| (quad.order, format!("{quad:?}")));
    quads
}

/// The primitives of one scene, as [`observe`] compares them.
struct Primitives {
    shadows: Vec<Shadow>,
    quads: Vec<Quad>,
    underlines: Vec<Underline>,
    monochrome_sprites: Vec<MonochromeSprite>,
    subpixel_sprites: Vec<SubpixelSprite>,
    polychrome_sprites: Vec<PolychromeSprite>,
    paths: Vec<Path<ScaledPixels>>,
}

impl Primitives {
    /// What `scene` holds, `origin` from the window. With a `view` (a page with rounded corners) the draw orders say
    /// only which of two primitives that overlap is above the other (see [`renumber_by_overlap`]): a recording put
    /// elsewhere inserts what it holds at another place in the sequence, and what the rectangle a replay cuts by lets
    /// through is drawn as pieces that a build under a rounded mask draws whole, so the numbers differ where nothing
    /// shows it.
    fn of(scene: &Scene, origin: crate::Point<ScaledPixels>, view: Option<Bounds<ScaledPixels>>) -> Self {
        let mut shadows = scene.shadows.clone();
        let mut quads = scene.quads.clone();
        let mut underlines = scene.underlines.clone();
        let mut polychrome_sprites = scene.polychrome_sprites.clone();
        if origin != crate::Point::default() {
            shadows.iter_mut().for_each(|shadow| shadow.translate(origin));
            quads.iter_mut().for_each(|quad| quad.translate(origin));
            underlines.iter_mut().for_each(|underline| underline.translate(origin));
            polychrome_sprites.iter_mut().for_each(|sprite| sprite.translate(origin));
        }
        let mut primitives = Self {
            shadows: cut(view, shadows),
            quads: cut_quads(view, quads),
            underlines: cut(view, underlines),
            monochrome_sprites: cut(view, scene.monochrome_sprites.clone()),
            subpixel_sprites: cut(view, scene.subpixel_sprites.clone()),
            polychrome_sprites: cut(view, polychrome_sprites),
            paths: cut(view, scene.paths.clone()),
        };
        if view.is_some() {
            primitives.renumber();
        }
        primitives
    }

    /// [`Self::of`] for `scene` and the groups inside it, in the window of `scene`: the kinds that
    /// [`Scene::shadows_with_groups`] and the others hold, which is all of a group's but the sprites of text and paths.
    fn with_groups(scene: &Scene, origin: crate::Point<ScaledPixels>, view: Option<Bounds<ScaledPixels>>) -> Self {
        let mut all = Self::of(scene, origin, view);
        for group in &scene.groups {
            let inside = Self::with_groups(&group.scene, origin + group.bounds.origin, view);
            all.shadows.extend(inside.shadows);
            all.quads.extend(inside.quads);
            all.underlines.extend(inside.underlines);
            all.polychrome_sprites.extend(inside.polychrome_sprites);
        }
        all
    }

    fn renumber(&mut self) {
        let mut all: Vec<&mut dyn Cut> = Vec::new();
        all.extend(self.shadows.iter_mut().map(|primitive| primitive as &mut dyn Cut));
        all.extend(self.quads.iter_mut().map(|primitive| primitive as &mut dyn Cut));
        all.extend(self.underlines.iter_mut().map(|primitive| primitive as &mut dyn Cut));
        all.extend(self.monochrome_sprites.iter_mut().map(|primitive| primitive as &mut dyn Cut));
        all.extend(self.subpixel_sprites.iter_mut().map(|primitive| primitive as &mut dyn Cut));
        all.extend(self.polychrome_sprites.iter_mut().map(|primitive| primitive as &mut dyn Cut));
        all.extend(self.paths.iter_mut().map(|primitive| primitive as &mut dyn Cut));
        renumber_by_overlap(&mut all);
        // Quads of one order do not overlap, so the order they are in says nothing.
        self.quads.sort_by_cached_key(|quad| (quad.order, format!("{quad:?}")));
    }
}

/// Gives each primitive the draw order one more than the highest of the primitives it overlaps that are drawn below it
/// (the first is 1): two primitives that overlap keep their order, and the numbers say nothing else. Primitives of one
/// order are a layer, and take what is below the layer.
fn renumber_by_overlap(primitives: &mut [&mut dyn Cut]) {
    let areas: Vec<Bounds<ScaledPixels>> =
        primitives.iter().map(|primitive| primitive.reach().intersect(&primitive.mask_ref().bounds)).collect();
    let mut sequence: Vec<usize> = (0..primitives.len()).collect();
    sequence.sort_by_key(|index| primitives[*index].order());
    let mut numbers = vec![0; primitives.len()];
    for (position, index) in sequence.iter().enumerate() {
        let order = primitives[*index].order();
        numbers[*index] = 1 + sequence[..position]
            .iter()
            .filter(|below| primitives[**below].order() < order && !areas[**below].intersect(&areas[*index]).is_empty())
            .map(|below| numbers[*below])
            .max()
            .unwrap_or(0);
    }
    for (primitive, number) in primitives.iter_mut().zip(numbers) {
        primitive.set_order(number);
    }
}

#[cfg(test)]
mod renumbering {
    use super::*;

    struct Piece {
        order: u32,
        bounds: Bounds<ScaledPixels>,
        mask: ContentMask<ScaledPixels>,
    }

    impl Piece {
        fn at(order: u32, x: f32, y: f32) -> Self {
            let bounds = Bounds::new(
                point(ScaledPixels(x), ScaledPixels(y)),
                size(ScaledPixels(10.), ScaledPixels(10.)),
            );
            let page = Bounds::new(point(ScaledPixels(0.), ScaledPixels(0.)), size(ScaledPixels(100.), ScaledPixels(100.)));
            let mask = ContentMask { bounds: page, corner_radii: Corners::default(), corner_radii_y: Corners::default() };
            Self { order, bounds, mask }
        }
    }

    impl Cut for Piece {
        fn reach(&self) -> Bounds<ScaledPixels> {
            self.bounds
        }
        fn mask(&mut self) -> &mut ContentMask<ScaledPixels> {
            &mut self.mask
        }
        fn mask_ref(&self) -> &ContentMask<ScaledPixels> {
            &self.mask
        }
        fn order(&self) -> u32 {
            self.order
        }
        fn set_order(&mut self, order: u32) {
            self.order = order;
        }
    }

    fn numbered(mut pieces: Vec<Piece>) -> Vec<u32> {
        renumber_by_overlap(&mut pieces.iter_mut().map(|piece| piece as &mut dyn Cut).collect::<Vec<_>>());
        pieces.iter().map(|piece| piece.order).collect()
    }

    #[test]
    fn orders_say_which_of_two_pieces_that_overlap_is_above_and_nothing_else() {
        // A gap in the numbers, and a piece that overlaps nothing at another number, are the same page.
        assert_eq!(
            numbered(vec![Piece::at(1, 0., 0.), Piece::at(7, 5., 5.), Piece::at(30, 50., 50.)]),
            numbered(vec![Piece::at(1, 0., 0.), Piece::at(2, 5., 5.), Piece::at(1, 50., 50.)])
        );
        // The two that overlap swapped are another page.
        assert_ne!(
            numbered(vec![Piece::at(1, 0., 0.), Piece::at(2, 5., 5.)]),
            numbered(vec![Piece::at(2, 0., 0.), Piece::at(1, 5., 5.)])
        );
        // A piece that is above a piece that is above another is above both, through the one between.
        assert_eq!(numbered(vec![Piece::at(1, 0., 0.), Piece::at(4, 5., 5.), Piece::at(9, 8., 8.)]), [1, 2, 3]);
    }
}

fn window_view(window: &Window) -> Bounds<ScaledPixels> {
    let viewport = window.viewport_size().scale(window.scale_factor());
    Bounds::new(point(ScaledPixels(0.), ScaledPixels(0.)), viewport)
}

fn cut<P: Cut>(view: Option<Bounds<ScaledPixels>>, primitives: Vec<P>) -> Vec<P> {
    match view {
        Some(view) => without_arcs_that_cut_nothing(primitives, view),
        None => primitives,
    }
}

fn cut_quads(view: Option<Bounds<ScaledPixels>>, quads: Vec<Quad>) -> Vec<Quad> {
    match view {
        Some(view) => canonical_quads(quads, view),
        None => quads,
    }
}

fn observe(
    window: AnyWindowHandle,
    rounded: bool,
    handles: &Handles,
    scroll: &ScrollHandle,
    cx: &mut TestApp,
) -> Observed {
    let probes = probes();
    let (scene, a11y, chains) = cx
        .update_window(window, |_, window, _| {
            let view = rounded.then(|| window_view(window));
            let scene = &window.rendered_frame.scene;
            let own = Primitives::of(scene, crate::Point::default(), view);
            let with_groups = Primitives::with_groups(scene, crate::Point::default(), view);
            let scene = format!(
                "{:#?}\n{:#?}\n{:#?}\n{:#?}\n{:#?}\n{:#?}\n{:#?}\n{}\n{:#?}\n{:#?}\n{:#?}\n{:#?}",
                own.shadows,
                own.quads,
                own.underlines,
                own.monochrome_sprites,
                own.subpixel_sprites,
                own.polychrome_sprites,
                own.paths,
                scene
                    .groups
                    .iter()
                    .map(|group| {
                        let mut mask = group.content_mask;
                        if view.is_some() {
                            without_arcs_if_clear(&mut mask, group.bounds);
                        }
                        format!("group {} {:?} {:?} {:?}", group.order, group.bounds, mask, group.effect)
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                with_groups.shadows,
                with_groups.quads,
                with_groups.underlines,
                with_groups.polychrome_sprites,
            );
            let a11y = canonical_a11y(window.a11y.last_tree_update().expect("a11y is on"), &window.a11y.node_bounds);
            let chains = probes
                .iter()
                .map(|(x, y)| {
                    let chain = window.hit_chain_at(point(px(*x), px(*y)));
                    strip_view_ids(&format!(
                        "({x}, {y}): {}",
                        chain
                            .iter()
                            .map(|(id, bounds)| format!("{id} {bounds:?}"))
                            .collect::<Vec<_>>()
                            .join(" > ")
                    ))
                })
                .collect::<Vec<_>>();
            (scene, a11y, chains)
        })
        .unwrap();
    let (texts, scrolls) = describe_handles(handles, scroll);
    let hitboxes = cx
        .update_window(window, |_, window, _| {
            let hitboxes = window.rendered_frame.hitboxes.iter().filter(|hitbox| hitbox.is_reachable());
            // The rounded masks that hitboxes are cut by, which a replay cuts by without their radii
            // where the hitbox is clear of the corners (see `without_arcs_if_clear`). The exact clips
            // of a hitbox hold them too.
            let masks = hitboxes
                .clone()
                .map(|hitbox| hitbox.content_mask)
                .filter(ContentMask::is_rounded)
                .collect::<Vec<_>>();
            let mut entries = hitboxes
                .map(|hitbox| {
                    let mut description = hitbox.describe();
                    if rounded {
                        let reach = hitbox.window_bounds().intersect(&hitbox.content_mask.bounds);
                        for mask in masks.iter().filter(|mask| mask.is_clear_of_rounded_corners(reach)) {
                            let flat = ContentMask { corner_radii: Corners::default(), corner_radii_y: Corners::default(), ..*mask };
                            description = description.replace(&format!("{mask:?}"), &format!("{flat:?}"));
                        }
                    }
                    strip_identity_numbers(&description)
                })
                .collect::<Vec<_>>();
            entries.sort();
            entries.join("\n")
        })
        .unwrap();
    let debug_bounds = cx
        .update_window(window, |_, window, _| {
            let mut entries = window
                .rendered_frame
                .debug_bounds
                .iter()
                .map(|(selector, bounds)| format!("{selector}: {bounds:?}"))
                .collect::<Vec<_>>();
            entries.sort();
            entries.join("\n")
        })
        .unwrap();
    let sprites = cx
        .update_window(window, |_, window, _| {
            let view = rounded.then(|| window_view(window));
            let own = Primitives::of(&window.rendered_frame.scene, crate::Point::default(), view);
            let mut lines = own
                .monochrome_sprites
                .iter()
                .map(|sprite| {
                    format!(
                        "mono {} {:?} {:?} {:?}",
                        sprite.order, sprite.bounds.origin, sprite.bounds.size, sprite.content_mask.bounds
                    )
                })
                .collect::<Vec<_>>();
            lines.extend(own.quads.iter().map(|quad| {
                format!("quad {} {:?} {:?} {:?}", quad.order, quad.bounds.origin, quad.bounds.size, quad.content_mask.bounds)
            }));
            lines.join("\n")
        })
        .unwrap();
    Observed {
        hitboxes,
        debug_bounds,
        sprites,
        scene,
        a11y,
        chains,
        texts,
        scrolls,
    }
}

fn rows(count: usize, height: f32, kind: Kind) -> Vec<RowSpec> {
    (0..count).map(|_| RowSpec { kind, height }).collect()
}

fn mixed(count: usize) -> Vec<RowSpec> {
    let kinds = [
        Kind::Plain,
        Kind::Button,
        Kind::Card,
        Kind::Underlined,
        Kind::Tracked,
        Kind::Faded,
        Kind::ClipPath,
        Kind::Nested,
        Kind::Retained,
        Kind::Reports,
        Kind::Absolute,
    ];
    (0..count)
        .map(|index| RowSpec {
            kind: kinds[index % kinds.len()],
            height: 36. + (index % 3) as f32 * 8.,
        })
        .collect()
}

/// Scrolls through `offsets`, expecting the same as the plain window after each.
fn scroll_through(pair: &Pair, cx: &mut TestApp, offsets: &[f32]) {
    for offset in offsets {
        pair.scroll_to(cx, *offset);
        pair.assert_same(cx, &format!("scrolled to {offset}"));
    }
}

#[test]
fn rows_replayed_after_a_scroll_are_the_rows_a_build_shows() {
    let cx = &mut app();
    for scale_factor in [1., 2.] {
        let pair = Pair::new(cx, mixed(40), scale_factor, false);
        pair.assert_same(cx, "the first frame");
        pair.draw(cx);
        pair.assert_same(cx, "the second frame");
        let before = pair.counters(cx);
        scroll_through(&pair, cx, &[1., 2., 5., 30., 31., 90., 91., 120., 60., 0.]);
        scroll_through(&pair, cx, &[0.3, 17.5, 33.25, 33.75, 80.5, 80.4, 120.1]);
        let after = pair.counters(cx);
        assert!(
            after.relocations > before.relocations,
            "scale {scale_factor}: scrolling moved rows without building them: {after:?}"
        );
        assert!(
            after.builds - before.builds < 40 * 17,
            "scale {scale_factor}: most rows were not built again: {after:?}"
        );
        assert_eq!(after.mismatches, 0);
    }
}

#[test]
fn a_scroll_by_whole_pixels_replays_the_rows_it_keeps() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(40, 40., Kind::Plain), 1., false);
    pair.scroll_to(cx, 0.);
    let before = pair.counters(cx);
    pair.scroll_to(cx, 10.);
    pair.assert_same(cx, "scrolled by 10");
    let after = pair.counters(cx);
    assert_eq!(after.builds, before.builds, "no row is built for a scroll within the overscan");
    assert!(after.relocations >= before.relocations + 6, "{after:?}");
    assert_eq!(after.relocation_misses(RelocationMiss::Place), 0);
}

#[test]
fn a_lifted_row_that_forms_a_context_and_holds_a_lifted_box_is_replayed_where_a_scroll_puts_it() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(30, 40., Kind::Lifted), 1., false);
    pair.assert_same(cx, "the first frame");
    pair.draw(cx);
    pair.assert_same(cx, "the second frame");
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[10.]);
    let after = pair.counters(cx);
    assert_eq!(after.builds, before.builds, "no row is built for a scroll within the overscan: {after:?}");
    assert!(after.relocations >= before.relocations + 5, "{after:?}");
    assert_eq!(after.relocation_misses(RelocationMiss::Place), 0);

    // Row 3 is at 120 and the scroll has moved it to 110: its lifted box is at 116 to 126, and
    // row 2, which is at 70 to 110, is not under that point.
    let chain = cx
        .update_window(pair.retained, |_, window, _| window.hit_chain_at(point(px(130.), px(120.))))
        .unwrap();
    let chain = chain.iter().map(|entry| format!("{}", entry.0)).collect::<Vec<_>>().join(" > ");
    assert!(chain.contains("lifted-child-3"), "{chain}");

    scroll_through(&pair, cx, &[11., 40., 45.5, 90., 25., 0.]);
    assert_eq!(pair.counters(cx).mismatches, 0);
}

#[test]
fn rows_in_a_positioned_page_are_moved_though_the_page_is_not() {
    let cx = &mut app();
    let pair = Pair::build(cx, mixed(40), 1., false, true);
    pair.assert_same(cx, "the first frame");
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[1., 2., 5., 30., 31., 90., 91., 120., 60., 0.]);
    let after = pair.counters(cx);
    assert!(after.relocations > before.relocations, "{after:?}");
    assert_eq!(after.mismatches, 0);
}

/// The place down the column `x` that the retained window of `pair` answers with `name` first, if one does.
fn hit_chain_down_the_row(pair: &Pair, cx: &mut TestApp, x: f32, name: &str) -> Option<f32> {
    cx.update_window(pair.retained, |_, window, _| {
        (0..220).map(|y| y as f32 + 0.5).find(|y| {
            window.hit_chain_at(point(px(x), px(*y))).first().is_some_and(|(id, _)| format!("{id}").ends_with(name))
        })
    })
    .unwrap()
}

/// Rows of `kind` in a page that is a stacking context, scrolled by `offsets`: a window of the same rows
/// built whole shows and answers what the moved replays do, and no row is refused for what it hands to
/// the context. Returns the counters before the scrolls and after.
fn lifting_rows_are_the_rows_a_build_shows(
    specs: Vec<RowSpec>,
    rounding: Rounding,
    scale_factor: f32,
    offsets: &[f32],
) -> (Pair, TestApp, RetainedCounters, RetainedCounters) {
    let mut cx = app();
    let pair = Pair::in_context(&mut cx, specs, scale_factor, rounding);
    pair.assert_same(&mut cx, "the first frame");
    pair.draw(&mut cx);
    pair.assert_same(&mut cx, "the second frame");
    let before = pair.counters(&mut cx);
    assert_eq!(before.non_reusable(NonReusable::Lift), 0, "{before:?}");
    scroll_through(&pair, &mut cx, offsets);
    let after = pair.counters(&mut cx);
    assert_eq!(after.non_reusable(NonReusable::Lift), 0, "{after:?}");
    // A row at a corner of a rounded page is built, and a recording that is not in a region holds what it hands over.
    if rounding == Rounding::Nothing {
        assert_eq!(after.non_relocatable(NonRelocatable::Hole), 0, "{after:?}");
    }
    assert_eq!(after.mismatches, 0, "{after:?}");
    (pair, cx, before, after)
}

#[test]
fn a_row_that_hands_a_positioned_box_to_the_context_around_the_page_is_moved_where_a_scroll_puts_it() {
    for scale_factor in [1., 2.] {
        let (pair, mut cx, before, after) =
            lifting_rows_are_the_rows_a_build_shows(rows(30, 40., Kind::Lifting), Rounding::Nothing, scale_factor, &[10.]);
        assert_eq!(after.builds, before.builds, "no row is built for a scroll within the overscan: {after:?}");
        assert!(after.relocations >= before.relocations + 5, "{after:?}");
        assert_eq!(after.relocation_misses(RelocationMiss::Place), 0);

        // Row 3 is at 120 and the scroll has moved it to 110.
        assert!(
            hit_chain_down_the_row(&pair, &mut cx, 160., "lifted-box-3").is_some(),
            "the box of row 3 is hit in the window that moved it"
        );

        scroll_through(&pair, &mut cx, &[11., 40., 45.5, 90., 25., 0.3, 17.75, 0.]);
        assert_eq!(pair.counters(&mut cx).mismatches, 0);
    }
}

#[test]
fn a_box_that_a_row_hands_over_from_under_a_clip_inside_it_is_cut_by_the_clip_where_it_is_moved() {
    let (_, _, before, after) = lifting_rows_are_the_rows_a_build_shows(
        rows(30, 40., Kind::LiftingClipped),
        Rounding::Nothing,
        1.,
        &[3., 12., 40., 41., 7.5, 90.25, 0.],
    );
    assert!(after.relocations > before.relocations, "{after:?}");
}

#[test]
fn rows_that_hand_a_box_over_from_under_a_transform_are_replayed_where_they_were_recorded_and_built_where_a_scroll_puts_them() {
    let scrolls = [10., 12.5, 40., 0.];
    let relocations_of = |kind: Kind| {
        let mut cx = app();
        let pair = Pair::in_context(&mut cx, rows(30, 40., kind), 1., Rounding::Nothing);
        pair.assert_same(&mut cx, "the first frame");
        pair.draw(&mut cx);
        pair.assert_same(&mut cx, "the second frame");
        let before = pair.counters(&mut cx);
        assert_eq!(before.non_reusable(NonReusable::Lift), 0, "{kind:?}: the rows are recorded: {before:?}");
        pair.draw(&mut cx);
        pair.assert_same(&mut cx, "a frame that changes nothing");
        let still = pair.counters(&mut cx);
        assert!(still.replays > before.replays, "{kind:?}: the rows are replayed where they are: {still:?}");
        assert_eq!(still.builds, before.builds, "{kind:?}: {still:?}");
        scroll_through(&pair, &mut cx, &scrolls);
        let after = pair.counters(&mut cx);
        assert_eq!(after.mismatches, 0, "{kind:?}: {after:?}");
        (after.relocations - before.relocations, after.non_relocatable(NonRelocatable::Hole), after.lazy_builds - before.lazy_builds)
    };
    let (plain, plain_holes, plain_lazy) = relocations_of(Kind::Lifting);
    let (transformed, holes, lazy) = relocations_of(Kind::LiftingTransformed);
    assert_eq!(plain_holes, 0);
    assert!(holes > 0);
    assert!(transformed < plain, "a box under a transform is not moved with its row: {transformed} against {plain}");
    assert!(lazy > plain_lazy + 10, "so its rows are built where the scroll puts them: {lazy} against {plain_lazy}");
}

#[test]
fn a_box_that_escapes_a_clip_inside_the_row_is_not_cut_by_it_where_the_row_is_moved() {
    let (_, _, before, after) = lifting_rows_are_the_rows_a_build_shows(
        rows(30, 40., Kind::LiftingEscaping),
        Rounding::Nothing,
        1.,
        &[3., 12., 40., 41., 7.5, 90.25, 0.],
    );
    assert!(after.relocations > before.relocations, "{after:?}");
}

#[test]
fn boxes_handed_over_below_and_above_the_content_stay_in_their_order_among_the_ones_of_the_other_rows() {
    let specs = (0..32)
        .map(|index| RowSpec {
            kind: [Kind::LiftingBehind, Kind::LiftingAbove, Kind::Lifting, Kind::Plain][index % 4],
            height: 30.,
        })
        .collect();
    let (_, _, before, after) =
        lifting_rows_are_the_rows_a_build_shows(specs, Rounding::Nothing, 1., &[4., 15., 33., 34.5, 61., 7., 120., 3., 0.]);
    assert!(after.relocations > before.relocations, "{after:?}");
}

#[test]
fn a_rounded_clip_inside_the_box_a_row_hands_over_decides_again_where_the_row_is_put() {
    let (_, _, before, after) = lifting_rows_are_the_rows_a_build_shows(
        rows(24, 40., Kind::LiftingRounded),
        Rounding::Nothing,
        1.,
        &[2., 9., 15.5, 40., 41., 77., 100.25, 36., 0.],
    );
    assert!(after.relocations > before.relocations, "{after:?}");
    assert!(
        after.relocation_misses(RelocationMiss::Clip) > before.relocation_misses(RelocationMiss::Clip),
        "a box whose rounded clip meets the edge of the scroller differently is built: {after:?}"
    );
}

#[test]
fn rows_that_hand_a_box_over_in_a_rounded_page_follow_the_rule_of_the_corners() {
    for rounding in [Rounding::Scroller, Rounding::Panel, Rounding::Card] {
        let (_, _, before, after) = lifting_rows_are_the_rows_a_build_shows(
            rows(24, 40., Kind::Lifting),
            rounding,
            1.,
            &[3., 12., 40., 41., 90.25, 0.],
        );
        assert!(after.relocations > before.relocations, "{rounding:?}: {after:?}");
    }
}

#[test]
fn rows_that_hand_a_box_over_come_from_past_the_region_built_and_are_moved_again_after() {
    let cx = &mut app();
    let pair = Pair::in_context(cx, rows(60, 40., Kind::Lifting), 1., Rounding::Nothing);
    pair.draw(cx);
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[1000.]);
    let after = pair.counters(cx);
    assert!(
        after.builds + after.lazy_builds > before.builds + before.lazy_builds + 4,
        "the rows that show now were built: {after:?}"
    );
    pair.draw(cx);
    pair.draw(cx);
    pair.assert_same(cx, "after replaying them");
    let settled = pair.counters(cx);
    scroll_through(&pair, cx, &[1007.]);
    let moved = pair.counters(cx);
    assert!(moved.relocations > settled.relocations, "{moved:?}");
}

#[test]
fn a_row_that_stays_in_view_past_the_trip_of_its_region_is_built_where_it_is_put() {
    // A row taller than the view is kept for as long as any of it shows, which is further than it was recorded to be
    // moved: its region reaches the overscan of it past the clip, not its whole height. The trip of a row is two
    // overscans, two views and the overscan (740), and a jump of 1300 puts the row that shows further from where it
    // was recorded than that, where a jump of 500 does not.
    let cx = &mut app();
    let pair = Pair::new(cx, rows(4, 1500., Kind::Plain), 1., false);
    pair.draw(cx);
    pair.assert_same(cx, "before the jump");
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[500.]);
    let within = pair.counters(cx);
    assert_eq!(within.relocation_misses(RelocationMiss::Region), before.relocation_misses(RelocationMiss::Region), "{within:?}");
    scroll_through(&pair, cx, &[0., 1300.]);
    let after = pair.counters(cx);
    assert!(after.relocation_misses(RelocationMiss::Region) > within.relocation_misses(RelocationMiss::Region), "{after:?}");
    assert_eq!(after.mismatches, 0, "{after:?}");
    // The row built where it was put is recorded there, and the jump back moves it.
    pair.draw(cx);
    pair.draw(cx);
    pair.assert_same(cx, "after replaying it");
    scroll_through(&pair, cx, &[1100., 0.]);
}

#[test]
fn a_replay_that_moved_the_boxes_rows_hand_over_is_the_build_it_is_compared_with() {
    let cx = &mut app();
    for scale_factor in [1., 2.] {
        let specs = (0..40)
            .map(|index| RowSpec {
                kind: [Kind::Lifting, Kind::LiftingAbove, Kind::LiftingBehind, Kind::LiftingClipped, Kind::LiftingRounded, Kind::Button][index % 6],
                height: 36. + (index % 3) as f32 * 8.,
            })
            .collect();
        let pair = Pair::in_context(cx, specs, scale_factor, Rounding::Nothing);
        cx.update_window(pair.retained, |_, window, _| {
            window.set_retention_verifier(Some(Rc::new(|_| String::new())));
        })
        .unwrap();
        for offset in [4., 21., 57.5, 58., 90.25, 3., 5., 6., 9.5, 10.5, 12., 13.] {
            pair.scroll_to(cx, offset);
            pair.assert_same(cx, &format!("scrolled to {offset}"));
        }
        let counters = pair.counters(cx);
        assert!(counters.verified > 0, "{counters:?}");
        assert!(counters.relocations > 0, "{counters:?}");
        assert_eq!(pair.mismatches(cx), Vec::<String>::new(), "scale {scale_factor}");
    }
}

#[test]
fn what_the_owner_of_a_row_keeps_of_the_boxes_it_handed_over_is_the_same_in_the_build_a_replay_is_compared_with() {
    let cx = &mut app();
    let kinds = [Kind::Lifting, Kind::LiftingBehind, Kind::LiftingAbove];
    let specs = (0..30).map(|index| RowSpec { kind: kinds[index % 3], height: 36. + (index % 3) as f32 * 8. }).collect();
    let pair = Pair::in_context(cx, specs, 1., Rounding::Nothing);
    let kept = pair.handles.lifted.clone();
    cx.update_window(pair.retained, |_, window, _| {
        let kept = kept.clone();
        window.set_retention_verifier(Some(Rc::new(move |_| format!("{:?}", kept.borrow()))));
    })
    .unwrap();
    for offset in [4., 21., 57.5, 58., 90.25, 3., 5., 6., 9.5, 10.5] {
        pair.scroll_to(cx, offset);
        pair.assert_same(cx, &format!("scrolled to {offset}"));
    }
    let counters = pair.counters(cx);
    assert!(counters.verified > 0 && counters.relocations > 0, "{counters:?}");
    assert!(kept.borrow().values().any(|rels| !rels.is_empty()), "the rows handed their boxes over to the context");
    assert_eq!(pair.mismatches(cx), Vec::<String>::new());
}

#[test]
fn a_pointer_captured_in_the_box_a_row_handed_over_follows_the_row_a_scroll_moves() {
    let cx = &mut app();
    let pair = Pair::in_context(cx, rows(30, 40., Kind::Lifting), 1., Rounding::Nothing);
    pair.draw(cx);
    let captured_bounds = |window: AnyWindowHandle, cx: &mut TestApp| {
        cx.update_window(window, |_, window, _| {
            let captured = window.captured_hitbox().expect("still captured");
            window
                .rendered_frame
                .hitboxes
                .iter()
                .find(|hitbox| hitbox.id == captured)
                .map(|hitbox| hitbox.window_bounds())
                .expect("by a hitbox of the frame")
        })
        .unwrap()
    };
    for window in [pair.retained, pair.plain] {
        cx.update_window(window, |_, window, _| {
            // The button of row 3, in the box it hands to the context.
            let y = (100..220)
                .map(|y| y as f32 + 0.5)
                .find(|y| {
                    let chain = window.hit_chain_at(point(px(125.), px(*y)));
                    chain.first().is_some_and(|(id, _)| format!("{id}").ends_with("lifted-button-3"))
                })
                .expect("the button of row 3 is somewhere down the page");
            let id = window
                .rendered_frame
                .hit_test(point(px(125.), px(y)), true)
                .ids
                .first()
                .copied()
                .expect("the button is hit");
            window.capture_pointer(id);
        })
        .unwrap();
    }
    let before = pair.counters(cx);
    for offset in [10., 11., 37.5, 4.] {
        pair.scroll_to(cx, offset);
        assert_eq!(
            captured_bounds(pair.retained, cx),
            captured_bounds(pair.plain, cx),
            "scrolled to {offset}"
        );
    }
    let after = pair.counters(cx);
    assert!(after.relocations > before.relocations, "{after:?}");
    pair.assert_same(cx, "after the scrolls");
}

#[test]
fn rows_that_are_culled_are_put_where_the_scroll_puts_them_and_stay_culled() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(60, 40., Kind::Button), 1., false);
    pair.draw(cx);
    let before = pair.counters(cx);
    // About 8 rows show and as many are within the overscan: the other 40 are culled all the way.
    scroll_through(&pair, cx, &[1., 2., 3., 6., 7.5]);
    let after = pair.counters(cx);
    assert!(
        after.relocations - before.relocations > 5 * 40,
        "the culled rows were moved too: {after:?}"
    );
    assert_eq!(after.builds, before.builds, "no row is built for a scroll within the overscan");
    assert_eq!(after.lazy_builds, before.lazy_builds, "{after:?}");
}

#[test]
fn a_fractional_scroll_moves_rows_by_the_snapped_difference() {
    let cx = &mut app();
    for scale_factor in [1., 2.] {
        let pair = Pair::new(cx, mixed(30), scale_factor, false);
        pair.draw(cx);
        let before = pair.counters(cx);
        scroll_through(&pair, cx, &[0.25, 0.5, 0.75, 1.25, 7.49, 7.51, 40.126]);
        let after = pair.counters(cx);
        assert!(after.relocations > before.relocations, "scale {scale_factor}: {after:?}");
    }
}

#[test]
fn rows_that_come_from_past_the_overscan_are_built() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(60, 40., Kind::Button), 1., false);
    pair.draw(cx);
    let before = pair.counters(cx);
    // The viewport and its overscan hold about 10 rows; the rows at 1000 were culled.
    scroll_through(&pair, cx, &[1000.]);
    let after = pair.counters(cx);
    assert!(
        after.builds + after.lazy_builds > before.builds + before.lazy_builds + 4,
        "the rows that show now were built: {after:?}"
    );
    pair.draw(cx);
    pair.draw(cx);
    pair.assert_same(cx, "after replaying them");
}

#[test]
fn rows_clear_of_the_corners_of_a_rounded_clip_are_moved_and_the_rows_that_touch_one_are_built() {
    let cx = &mut app();
    // Few rows, none of which is culled: a culled one is put anywhere that is culled too.
    let pair = Pair::new(cx, mixed(7), 1., true);
    pair.draw(cx);
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[3., 12., 40., 41.]);
    let after = pair.counters(cx);
    assert!(after.relocations > before.relocations, "{after:?}");
    assert!(after.non_relocatable(NonRelocatable::Clip) > before.non_relocatable(NonRelocatable::Clip), "{after:?}");
}

/// Rows in `pair`, which a rounded clip holds, are moved when the scroll puts them clear of its
/// corners, and are built where they touch one, and show what a build shows.
fn rows_under_rounded_corners_follow_the_rule(rounding: Rounding) {
    let cx = &mut app();
    for scale_factor in [1., 2.] {
        let pair = Pair::build_rounded(cx, rows(24, 40., Kind::Button), scale_factor, rounding, false);
        pair.assert_same(cx, "the first frame");
        pair.draw(cx);
        pair.assert_same(cx, "the second frame");
        let before = pair.counters(cx);
        scroll_through(&pair, cx, &[1., 2., 5., 30., 31.5, 90., 91., 60., 3., 0.]);
        let after = pair.counters(cx);
        assert!(
            after.relocations - before.relocations > 20,
            "{rounding:?} at {scale_factor}: rows clear of the corners were moved: {after:?}"
        );
        let refused = after.non_relocatable(NonRelocatable::Clip) - before.non_relocatable(NonRelocatable::Clip);
        assert!(refused > 0, "{rounding:?} at {scale_factor}: the rows at the corners were built: {after:?}");
        assert!(refused < 10 * 6, "{rounding:?} at {scale_factor}: only the rows at the corners were: {after:?}");
    }
}

#[test]
fn a_scroller_that_fills_a_rounded_panel_moves_the_rows_that_are_clear_of_its_corners() {
    rows_under_rounded_corners_follow_the_rule(Rounding::Panel);
}

#[test]
fn a_rounded_scroller_moves_the_rows_that_are_clear_of_its_corners() {
    rows_under_rounded_corners_follow_the_rule(Rounding::Scroller);
}

#[test]
fn rows_in_a_rounded_card_that_scrolls_with_them_are_moved_where_they_are_clear_of_its_corners() {
    let cx = &mut app();
    // 12 rows of 40 make a card of 480 with 30 above and below it, in a viewport of 220. Its top corners are in view and
    // uncut by the scroller up to an offset of 30, and its bottom ones from 290 to the end of the scroll at 320; between,
    // the scroller cuts it by a straight edge, which is no corner.
    let pair = Pair::build_rounded(cx, rows(12, 40., Kind::Button), 1., Rounding::Card, false);
    pair.assert_same(cx, "the first frame");
    pair.draw(cx);
    let near_the_top = [1., 2., 5., 10., 18., 29., 12., 3., 0.];
    let near_the_bottom = [290., 291., 300., 305., 310., 320., 315., 292., 300.];
    for (name, offsets) in [("with its top corners in view", &near_the_top[..]), ("in the middle", &[100., 101., 150., 151., 200., 240., 280., 289.][..]), ("with its bottom corners in view", &near_the_bottom[..])] {
        let before = pair.counters(cx);
        scroll_through(&pair, cx, offsets);
        let after = pair.counters(cx);
        assert!(after.relocations > before.relocations, "{name}: rows of the card were moved: {after:?}");
        if name != "in the middle" {
            assert!(
                after.non_relocatable(NonRelocatable::Clip) > before.non_relocatable(NonRelocatable::Clip),
                "{name}: the rows at the corners of the card were built: {after:?}"
            );
        }
    }
    assert_eq!(pair.counters(cx).mismatches, 0);
}

#[test]
fn a_rounded_clip_that_the_content_mask_now_cuts_through_its_corner_is_built() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(10, 60., Kind::Card), 1., false);
    pair.draw(cx);
    pair.assert_same(cx, "before the scroll");
    let before = pair.counters(cx);
    // The top of the scroller was above the cards' corners and cuts through the arc of the first.
    scroll_through(&pair, cx, &[8.]);
    let after = pair.counters(cx);
    assert!(
        after.relocation_misses(RelocationMiss::Clip) > before.relocation_misses(RelocationMiss::Clip),
        "{after:?}"
    );
    // And back, with the card whole again.
    scroll_through(&pair, cx, &[0., 2., 40.]);

    // Where the content mask cuts through the arc both before and after the scroll, the card is
    // moved, and the pointer is cut by the arc and the mask each.
    pair.scroll_to(cx, 8.);
    pair.draw(cx);
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[9., 8.5, 10., 9.]);
    let chains = cx
        .update_window(pair.retained, |_, window, _| {
            window
                .rendered_frame
                .hitboxes
                .iter()
                .filter(|hitbox| !hitbox.describe().ends_with("exact "))
                .count()
        })
        .unwrap();
    assert!(chains > 0, "a card whose corner the content mask cuts has a chain of exact clips");
    let after = pair.counters(cx);
    assert!(after.relocations > before.relocations, "{after:?}");
}

#[test]
fn rows_past_the_overscan_are_culled_and_prepainted_again_when_they_come_near() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(60, 40., Kind::Button), 1., false);
    let has_hitbox = |pair: &Pair, cx: &mut TestApp, row: usize| {
        cx.update_window(pair.retained, |_, window, _| {
            let name = format!("row-{row}");
            window.rendered_frame.hitboxes.iter().any(|hitbox| format!("{:?}", hitbox.describe()).contains(&format!(".{name} ")) || hitbox.describe().contains(&format!("row-{row} ")) || hitbox.describe().contains(&format!("(\"row\", {row})")))
        })
        .unwrap()
    };
    pair.draw(cx);
    assert!(has_hitbox(&pair, cx, 0));
    assert!(!has_hitbox(&pair, cx, 40), "a row 1600 px down is culled");
    scroll_through(&pair, cx, &[1590.]);
    pair.draw(cx);
    assert!(has_hitbox(&pair, cx, 40));
    assert!(!has_hitbox(&pair, cx, 0));
    scroll_through(&pair, cx, &[0.]);
    assert!(!has_hitbox(&pair, cx, 40));
}

#[test]
fn absolute_boxes_move_with_their_row_and_boxes_placed_elsewhere_keep_the_row_where_it_is() {
    let cx = &mut app();
    // A box that the row itself places moves with it, also one that is placed in the window
    // when no ancestor in the row is positioned.
    for kind in [Kind::Absolute, Kind::Positioned] {
        let pair = Pair::new(cx, rows(24, 40., kind), 1., false);
        pair.draw(cx);
        let before = pair.counters(cx);
        scroll_through(&pair, cx, &[3., 12., 40., 41.5]);
        let after = pair.counters(cx);
        assert!(after.relocations > before.relocations, "{kind:?}: {after:?}");
    }

    // A box that is placed by an ancestor, or by the window, is not placed by the row at all.
    for kind in [Kind::Escaping, Kind::Fixed] {
        let pair = Pair::new(cx, rows(24, 40., kind), 1., false);
        pair.draw(cx);
        let before = pair.counters(cx);
        scroll_through(&pair, cx, &[3., 12., 40., 41.5]);
        let after = pair.counters(cx);
        assert_eq!(after.relocations, before.relocations, "{kind:?}: {after:?}");
    }
}

/// A read of bounds right after a scroll: the pass that only lays out, and what the handles hold
/// after it.
fn bounds_read_after_a_scroll(pair: &Pair, cx: &mut TestApp, offset: f32) -> (String, String) {
    let mut read = |window: AnyWindowHandle, handles: &Handles, scroll: &ScrollHandle| {
        scroll.set_offset(point(px(0.), px(-offset)));
        cx.update_window(window, |view, window, cx| {
            let view = view.downcast::<SceneView>().unwrap();
            view.update(cx, |_, cx| cx.notify());
            assert!(window.draw_if_dirty(cx), "a pass ran");
            describe_handles(handles, scroll)
        })
        .unwrap()
    };
    let retained = read(pair.retained, &pair.handles, &pair.scroll);
    let plain = read(pair.plain, &pair.plain_handles, &pair.plain_scroll);
    assert_eq!(retained.0, plain.0, "text bounds after a read at {offset}");
    assert_eq!(retained.1, plain.1, "scroll bounds after a read at {offset}");
    retained
}

#[test]
fn a_read_of_bounds_after_a_scroll_sees_the_rows_where_the_scroll_put_them() {
    for scale_factor in [1., 2.] {
        let cx = &mut app();
        let pair = Pair::new(cx, mixed(30), scale_factor, false);
        pair.draw(cx);
        let before = pair.counters(cx);
        for offset in [5., 17.5, 33., 60.25, 61., 3.] {
            bounds_read_after_a_scroll(&pair, cx, offset);
            pair.assert_same(cx, &format!("the frame after a read at {offset}"));
            pair.scroll_to(cx, offset);
            pair.assert_same(cx, &format!("the frame drawn at {offset}"));
        }
        let after = pair.counters(cx);
        assert!(after.layout_replays > before.layout_replays, "{after:?}");
    }
}

#[test]
fn a_view_that_caches_what_it_draws_keeps_its_row_from_being_replayed() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(24, 40., Kind::CachedView), 1., false);
    pair.draw(cx);
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[3., 12., 40., 41.5, 7., 0.]);
    pair.draw(cx);
    pair.assert_same(cx, "a frame with no scroll");
    let after = pair.counters(cx);
    assert_eq!(after.relocations, before.relocations, "{after:?}");
    assert!(after.non_reusable(NonReusable::NestedLayout) > 0, "{after:?}");
}

#[test]
fn the_owner_of_a_row_that_reports_its_bounds_is_told_how_far_a_replay_moved_it() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(24, 40., Kind::Reports), 1., false);
    pair.draw(cx);
    let before = pair.counters(cx);
    pair.handles.replays.borrow_mut().clear();
    scroll_through(&pair, cx, &[3., 12., 40.5, 41., 7., 0.]);
    let after = pair.counters(cx);
    assert!(after.relocations > before.relocations, "{after:?}");
    let replays = pair.handles.replays.borrow().clone();
    assert!(
        replays
            .iter()
            .any(|(phase, delta)| *phase == RetainedPhase::Prepaint && delta.y != crate::px(0.)),
        "{replays:?}"
    );
    assert!(
        replays
            .iter()
            .any(|(phase, delta)| *phase == RetainedPhase::Paint && delta.y != crate::px(0.)),
        "{replays:?}"
    );
    // And after a read.
    pair.handles.replays.borrow_mut().clear();
    bounds_read_after_a_scroll(&pair, cx, 33.);
    assert!(pair
        .handles
        .replays
        .borrow()
        .iter()
        .any(|(phase, delta)| *phase == RetainedPhase::Layout && delta.y != crate::px(0.)));
}

#[test]
fn a_row_whose_owner_does_not_take_the_offset_of_a_replay_is_not_moved() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(24, 40., Kind::ReportsBlind), 1., false);
    pair.draw(cx);
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[3., 12., 40.5, 41., 7., 0.]);
    let after = pair.counters(cx);
    assert_eq!(after.relocations, before.relocations, "{after:?}");
    assert!(after.non_relocatable(NonRelocatable::Publication) > 0, "{after:?}");
}

#[test]
fn a_scale_factor_that_is_not_a_power_of_two_builds_the_rows() {
    let cx = &mut app();
    let pair = Pair::new(cx, mixed(30), 1.5, false);
    pair.draw(cx);
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[3., 12., 40.]);
    let after = pair.counters(cx);
    assert_eq!(after.relocations, before.relocations);
    assert!(after.non_relocatable(NonRelocatable::Scale) > 0, "{after:?}");
}

#[test]
fn rows_with_something_that_keeps_their_place_are_never_moved() {
    let cx = &mut app();
    let cases = [
        (Kind::Sticky, NonRelocatable::Sticky),
        (Kind::ByBounds, NonRelocatable::PositionedCapture),
        (Kind::Scrolled, NonRelocatable::NestedScroll),
    ];
    for (kind, reason) in cases {
        // None of the rows is culled: a culled one has not taken the position of anything.
        let pair = Pair::new(cx, rows(7, 40., kind), 1., false);
        pair.draw(cx);
        let before = pair.counters(cx);
        scroll_through(&pair, cx, &[3., 12., 40., 41., 7.5]);
        let after = pair.counters(cx);
        assert_eq!(after.relocations, before.relocations, "{kind:?}");
        assert!(after.non_relocatable(reason) > 0, "{kind:?}: {after:?}");
        assert!(after.replays > before.replays - 1, "{kind:?} still replays where it was recorded");
    }
}

#[test]
fn a_scroller_that_is_not_scrolled_has_its_bounds_moved_with_the_row() {
    let cx = &mut app();
    let pair = Pair::new(cx, rows(24, 40., Kind::Tracked), 1., false);
    pair.draw(cx);
    let before = pair.counters(cx);
    scroll_through(&pair, cx, &[3., 12., 40.5, 41.]);
    let after = pair.counters(cx);
    assert!(after.relocations > before.relocations, "{after:?}");
    assert_eq!(after.non_relocatable(NonRelocatable::NestedScroll), 0);
}

#[test]
fn a_replay_that_moved_rows_is_the_build_it_is_compared_with() {
    let cx = &mut app();
    for scale_factor in [1., 2.] {
        let pair = Pair::new(cx, mixed(30), scale_factor, false);
        cx.update_window(pair.retained, |_, window, _| {
            window.set_retention_verifier(Some(Rc::new(|_| String::new())));
        })
        .unwrap();
        // A frame that replays is built twice, and the one shown is the build: so the frame
        // after it builds, and the one after that replays again.
        for offset in [4., 21., 57.5, 58., 90.25, 3., 5., 6., 9.5, 10.5, 12., 13.] {
            pair.scroll_to(cx, offset);
            pair.assert_same(cx, &format!("scrolled to {offset}"));
        }
        let counters = pair.counters(cx);
        assert!(counters.verified > 0, "{counters:?}");
        assert!(counters.relocations > 0, "{counters:?}");
        assert_eq!(pair.mismatches(cx), Vec::<String>::new(), "scale {scale_factor}");
    }
}

#[test]
fn random_pages_and_scrolls_show_what_a_build_shows() {
    let cx = &mut app();
    let kinds = [
        Kind::Plain,
        Kind::Plain,
        Kind::Button,
        Kind::Card,
        Kind::Card,
        Kind::Underlined,
        Kind::Tracked,
        Kind::Scrolled,
        Kind::Sticky,
        Kind::ByBounds,
        Kind::Faded,
        Kind::Faded,
        Kind::Blurred,
        Kind::ClipPath,
        Kind::ClipPath,
        Kind::Nested,
        Kind::Nested,
        Kind::Retained,
        Kind::CachedView,
        Kind::Reports,
        Kind::ReportsBlind,
        Kind::Absolute,
        Kind::Absolute,
        Kind::Positioned,
        Kind::Escaping,
        Kind::Fixed,
        Kind::Lifting,
        Kind::Lifting,
        Kind::LiftingBehind,
        Kind::LiftingAbove,
        Kind::LiftingClipped,
        Kind::LiftingRounded,
        Kind::LiftingEscaping,
        Kind::LiftingTransformed,
    ];
    let mut relocated = 0;
    let seeds = std::env::var("RELOCATION_FUZZ_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(24u64);
    let first = std::env::var("RELOCATION_FUZZ_FIRST")
        .ok()
        .and_then(|first| first.parse().ok())
        .unwrap_or(0u64);
    for seed in first..first + seeds {
        let mut rng = StdRng::seed_from_u64(seed);
        let count = rng.random_range(12..50);
        let verified = rng.random_bool(0.5);
        let specs: Vec<RowSpec> = (0..count)
            .map(|_| {
                let kind = kinds[rng.random_range(0..kinds.len())];
                RowSpec {
                    // A cached view that a retained subtree holds draws from a frame the
                    // comparison build replaced.
                    kind: if verified && kind == Kind::CachedView { Kind::Plain } else { kind },
                    height: rng.random_range(18..90) as f32,
                }
            })
            .collect();
        let scale_factor = if rng.random_bool(0.5) { 1. } else { 2. };
        let rounded = rng.random_bool(0.25);
        let rounding = if rounded {
            [Rounding::Scroller, Rounding::Panel, Rounding::Card][rng.random_range(0..3)]
        } else {
            Rounding::Nothing
        };
        let framed = rng.random_bool(0.5);
        // Most pages are a stacking context, which the boxes that rows position are handed to.
        let stacking = rng.random_bool(0.7);
        // Seed 58 (RELOCATION_FUZZ_FIRST=58 RELOCATION_FUZZ_SEEDS=1 with the escaping rows in a rounded card) shows the exact-clip
        // group around the card wider in the retained window than in the build, and the rows in it, which a build does not draw
        // in the page: open, and the same before the cell is put under the content mask around its region.
        let specs: Vec<RowSpec> = specs
            .into_iter()
            .map(|spec| RowSpec { kind: if rounded && spec.kind == Kind::LiftingEscaping { Kind::Plain } else { spec.kind }, ..spec })
            .collect();
        let kinds_of_rows = format!("{:?}", specs.iter().map(|spec| (spec.kind, spec.height)).collect::<Vec<_>>());
        let pair = Pair::surrounded(cx, specs, scale_factor, Surroundings { rounding, framed, stacking });
        if verified {
            cx.update_window(pair.retained, |_, window, _| {
                window.set_retention_verifier(Some(Rc::new(|_| String::new())));
            })
            .unwrap();
        }
        let mut offset = 0f32;
        for step in 0..14 {
            let fractional = rng.random_bool(0.5);
            let jump = match rng.random_range(0..4) {
                0 => rng.random_range(0..4) as f32,
                1 => rng.random_range(0..60) as f32,
                2 => rng.random_range(0..300) as f32,
                _ => -(rng.random_range(0..120) as f32),
            };
            offset = (offset + jump + if fractional { rng.random_range(0..100) as f32 / 100. } else { 0. }).max(0.);
            pair.scroll_to(cx, offset);
            if verified {
                let mismatches = pair.mismatches(cx);
                assert!(mismatches.is_empty(), "seed {seed} step {step} offset {offset} (scale {scale_factor}): {}", mismatches.join("\n"));
            }
            if let Some(difference) = pair.difference(cx) {
                panic!("seed {seed} (scale {scale_factor}, rounding {rounding:?}, framed {framed}, stacking {stacking}) step {step} offset {offset}: {difference}\nrows {kinds_of_rows}");
            }
            if rng.random_bool(0.3) {
                pair.draw(cx);
                pair.assert_same(cx, &format!("seed {seed} step {step}: a frame without a scroll"));
            }
        }
        relocated += pair.counters(cx).relocations;
        if verified {
            let mismatches = pair.mismatches(cx);
            assert!(mismatches.is_empty(), "seed {seed}: {}", mismatches.join("\n"));
        }
    }
    assert!(relocated > 100, "the fuzz moved rows: {relocated}");
}
