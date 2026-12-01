// todo("windows"): remove
#![cfg_attr(windows, allow(dead_code))]

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::shrink::clear_shrinking;
use crate::{
    Anchor, AtlasTextureId, AtlasTile, Background, BackgroundTile, Bounds, ContentMask, CornerRadii, Corners, Edges,
    GroupEffect, Hsla, MAX_GROUP_EXTENT, Pixels, Point, Radians, RenderGlyphParams, ResolvedFilter, ScaledPixels, Size,
    bounds_tree::BoundsTree, composition::{NativeSurfacePlaceholder, OrderRange}, filter_margin, point, visual_bounds,
};
use scheduler::Instant;
mod split;

use std::{
    fmt::Debug,
    iter::Peekable,
    mem,
    ops::{Add, Range, Sub},
    rc::Rc,
    slice,
};

#[allow(non_camel_case_types, unused)]
#[expect(missing_docs)]
pub type PathVertex_ScaledPixels = PathVertex<ScaledPixels>;

#[expect(missing_docs)]
pub type DrawOrder = u32;

/// A boolean stored as a `u32` so that GPU-facing structs contain no
/// compiler-inserted padding bytes, which would be undefined behavior to
/// reinterpret as `&[u8]` when writing instance buffers. Guaranteed to be
/// `0` or `1` by construction; shaders read it as a `u32`/`uint`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct PaddedBool32(u32);

impl From<bool> for PaddedBool32 {
    fn from(value: bool) -> Self {
        PaddedBool32(value as u32)
    }
}

#[derive(Default)]
#[expect(missing_docs)]
pub struct Scene {
    pub(crate) paint_operations: Vec<PaintOperation>,
    primitive_bounds: BoundsTree<ScaledPixels>,
    layer_stack: Vec<DrawOrder>,
    /// For each layer pushed and not popped, its bounds if it opened one in `layer_stack`.
    open_layers: Vec<Option<Bounds<ScaledPixels>>>,
    pub shadows: Vec<Shadow>,
    pub quads: Vec<Quad>,
    pub paths: Vec<Path<ScaledPixels>>,
    pub underlines: Vec<Underline>,
    pub monochrome_sprites: Vec<MonochromeSprite>,
    pub subpixel_sprites: Vec<SubpixelSprite>,
    pub polychrome_sprites: Vec<PolychromeSprite>,
    pub surfaces: Vec<PaintSurface>,
    /// Offscreen effect groups, each a scene of its own composited into this one.
    pub groups: Vec<EffectGroup>,
    /// What the visible native surfaces painted, by order. See [`NativeSurfacePlaceholder`].
    pub native_surfaces: Vec<NativeSurfacePlaceholder>,
    /// Placeholders painted inside an effect group, which take their order once the outermost
    /// group is in the scene.
    pending_native_surfaces: Vec<NativeSurfacePlaceholder>,
    effect_groups_enabled: bool,
    /// A scene nested in a group has no paint operations of its own: the root records them all.
    is_sub_scene: bool,
    group_stack: Vec<GroupBuilder>,
    /// Without effect groups, the opacities of the groups being drawn flat into the scene.
    flat_opacities: Vec<f32>,
    text_clips: Vec<TextClip>,
    next_group_id: u64,
    hidden: bool,
    /// What the primitives inserted now are counted as in `counts`.
    inserting: PrimitiveCount,
    /// Primitives routed into this scene since it was made, which `clear` keeps.
    pub(crate) counts: crate::FrameWorkCounters,
    /// What this scene put in its bounds tree since `clear`, in order, and the order each got.
    order_log: Vec<OrderEntry>,
    /// The log of an earlier build of this scene that the inserts are being compared with: while
    /// they are the same bounds in the same sequence, the orders are the same, and the tree is not
    /// asked. See [`Scene::rebuild_from_operations`].
    order_reuse: Option<OrderReuse>,
    /// Set when the inserts of a scene that reuses a log are not the log's.
    order_reuse_failed: bool,
    /// The tree does not hold what `order_log` says was inserted: a rebuild that reused the orders
    /// left it as it was.
    tree_stale: bool,
    /// The log of each group that ended since `clear`, by id, and the first id given since.
    group_logs: std::collections::HashMap<u64, Vec<OrderEntry>>,
    group_base: u64,
    /// The logs of the groups of the build being reused, taken by the groups of this one.
    group_reuse: Option<std::collections::HashMap<u64, Vec<OrderEntry>>>,
    /// Where in the typed vectors the primitive of each operation sits, for the scene a rebuild
    /// made last and nothing has changed since but what [`Scene::patch_in_place`] wrote. See
    /// [`OpSlot`].
    op_slots: Option<Vec<OpSlot>>,
    /// Set while a rebuild works `op_slots` out, until [`Scene::finish`] sorts the vectors.
    slot_tracker: Option<SlotTracker>,
    /// While a rebuild puts the operations of this scene's own log into it again: how many it has
    /// put. The log is the one the rebuild takes the operations from, so an operation is counted
    /// and not recorded, which would be a copy of every primitive and a drop of the old one.
    rebuilt: Option<usize>,
    /// How many times the scene was cleared, which is what a rebuild does first: a rebuild that
    /// changes what it shows has to be accounted for by whoever tracks the damage of the picture
    /// (see [`crate::window::damage`]), and one that is not is seen by this having moved.
    revision: u64,
    /// Set by [`Scene::set_bulk_runs`] to put recorded primitives in one at a time, so that a test
    /// can compare the two paths.
    bulk_runs_off: bool,
}

/// Where the primitive an operation painted is in the sorted typed vectors of the scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpSlot {
    /// The operation put nothing in them: a primitive the content mask clips away, a pending
    /// glyph, or an operation that is not a primitive.
    Nothing,
    /// The operation put something in the scene that is not one primitive of its own: a piece
    /// of a quad that was split around its interior, a primitive inside an effect group (which
    /// has a scene of its own) or a text clip, or one faded flat.
    Elsewhere,
    /// The primitive is `index` in the vector of this kind.
    At(PrimitiveKind, u32),
}

/// What a rebuild keeps to work `op_slots` out: the operation of each primitive in the order the
/// typed vectors got them, which the sort of each vector then moves.
struct SlotTracker {
    slots: Vec<OpSlot>,
    inserted: [Vec<u32>; PrimitiveKind::PLACED.len()],
}

impl SlotTracker {
    /// Stands for a primitive in `inserted` that no operation owns the slot of.
    const NO_OP: u32 = u32::MAX;

    fn new(operations: usize) -> Self {
        Self { slots: vec![OpSlot::Nothing; operations], inserted: Default::default() }
    }
}

/// A bounds a scene put in its tree, and the order the tree gave it.
#[derive(Clone, Copy)]
struct OrderEntry {
    bounds: Bounds<ScaledPixels>,
    order: DrawOrder,
}

struct OrderReuse {
    log: Vec<OrderEntry>,
    cursor: usize,
}

/// How a primitive a scene takes is counted, see [`crate::FrameWorkCounters`].
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PrimitiveCount {
    #[default]
    Painted,
    Replayed,
    /// The primitive was counted already, when a scene of its own took it.
    Uncounted,
}

/// A group under construction: its content goes to its own scene until the group ends.
struct GroupBuilder {
    id: u64,
    effect: GroupEffect,
    content_mask: ContentMask<ScaledPixels>,
    reserved: Option<Bounds<ScaledPixels>>,
    reserved_order: Option<DrawOrder>,
    scene: Scene,
}

/// Glyphs painted while a text clip is open are also kept here, for `background-clip: text`.
struct TextClip {
    scene: Scene,
    group_id: Option<u64>,
}

/// A group of primitives drawn on their own and composited into the scene they are in, which is
/// how opacity, filters, masks and clip paths apply to the group as a whole.
#[expect(missing_docs)]
pub struct EffectGroup {
    pub id: u64,
    pub order: DrawOrder,
    /// Where the group paints in the enclosing scene: its content plus what the filters add,
    /// in whole device pixels. The group's own scene has its origin here.
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub effect: GroupEffect,
    pub scene: Scene,
    /// The glyphs the group is multiplied by, for `background-clip: text`.
    pub text_mask: Option<Scene>,
}

#[expect(missing_docs)]
impl Scene {
    pub fn clear(&mut self) {
        self.revision += 1;
        clear_shrinking(&mut self.paint_operations);
        self.primitive_bounds.clear();
        self.layer_stack.clear();
        self.open_layers.clear();
        clear_shrinking(&mut self.paths);
        clear_shrinking(&mut self.shadows);
        clear_shrinking(&mut self.quads);
        clear_shrinking(&mut self.underlines);
        clear_shrinking(&mut self.monochrome_sprites);
        clear_shrinking(&mut self.subpixel_sprites);
        clear_shrinking(&mut self.polychrome_sprites);
        clear_shrinking(&mut self.surfaces);
        self.groups.clear();
        self.native_surfaces.clear();
        self.pending_native_surfaces.clear();
        self.group_stack.clear();
        self.flat_opacities.clear();
        self.text_clips.clear();
        clear_shrinking(&mut self.order_log);
        self.order_reuse = None;
        self.order_reuse_failed = false;
        self.tree_stale = false;
        self.group_logs.clear();
        self.group_reuse = None;
        self.op_slots = None;
        self.slot_tracker = None;
        self.group_base = self.next_group_id;
    }

    /// The order the bounds tree gives `bounds`, or the order the build this one reuses gave the
    /// same bounds at this point of the same sequence, which is the same by what an order is: one
    /// more than the greatest of the bounds inserted before that intersect. Once the sequence is
    /// not the one reused the orders are not worked out at all: the build is made again without
    /// reuse.
    fn insert_bounds(&mut self, bounds: Bounds<ScaledPixels>) -> DrawOrder {
        if self.order_reuse_failed {
            return 0;
        }
        let order = match &mut self.order_reuse {
            Some(reuse) => match reuse.log.get(reuse.cursor).filter(|entry| entry.bounds == bounds) {
                Some(entry) => {
                    reuse.cursor += 1;
                    entry.order
                }
                None => {
                    self.order_reuse_failed = true;
                    return 0;
                }
            },
            None => {
                self.materialize_tree();
                self.counts.bounds_inserts += 1;
                self.primitive_bounds.insert(bounds)
            }
        };
        self.order_log.push(OrderEntry { bounds, order });
        order
    }

    /// Puts into the tree what the log says was, for the inserts a rebuild did not make.
    fn materialize_tree(&mut self) {
        if !mem::replace(&mut self.tree_stale, false) {
            return;
        }
        self.primitive_bounds.clear();
        for entry in &self.order_log {
            self.primitive_bounds.insert(entry.bounds);
        }
    }

    pub fn len(&self) -> usize {
        self.paint_operations.len()
    }

    /// Whether the renderer composites offscreen groups. Without it, a group is drawn straight
    /// into the scene with only its opacity applied, one primitive at a time.
    pub fn set_effect_groups_enabled(&mut self, enabled: bool) {
        self.effect_groups_enabled = enabled;
    }

    pub fn effect_groups_enabled(&self) -> bool {
        self.effect_groups_enabled
    }

    fn sub_scene() -> Scene {
        Scene {
            is_sub_scene: true,
            ..Scene::default()
        }
    }

    /// Appends the operation `make` builds to the log, which is not built at all by a scene that
    /// has no log, or one that is being rebuilt from its own.
    fn record_with(&mut self, make: impl FnOnce() -> PaintOperation) {
        if self.is_sub_scene {
            return;
        }
        match &mut self.rebuilt {
            Some(count) => *count += 1,
            None => self.paint_operations.push(make()),
        }
    }

    /// The length of the log as the operations recorded so far make it.
    fn logged(&self) -> usize {
        self.rebuilt.unwrap_or(self.paint_operations.len())
    }

    /// The scene primitives currently go to: the innermost open group's, or this one.
    fn current_mut(&mut self) -> &mut Scene {
        if self.group_stack.is_empty() {
            self
        } else {
            let group = self.group_stack.last_mut();
            &mut group.expect("the stack is not empty").scene
        }
    }

    /// Opens a layer over `bounds`. Empty bounds are recorded but open no layer, as a layer that
    /// is clipped away: see [`Scene::insert_primitive`].
    pub fn push_layer(&mut self, bounds: Bounds<ScaledPixels>) {
        let opened = !bounds.is_empty();
        // Whatever the empty bounds were cut to, a layer clipped away is recorded one way: a replay
        // and a painter must record the same operations.
        let bounds = if opened { bounds } else { Bounds::default() };
        self.record_with(|| PaintOperation::StartLayer(bounds));
        let current = self.current_mut();
        current.open_layers.push(opened.then_some(bounds));
        if opened {
            let order = current.insert_bounds(bounds);
            current.layer_stack.push(order);
        }
    }

    pub fn pop_layer(&mut self) {
        self.record_with(|| PaintOperation::EndLayer);
        let current = self.current_mut();
        if current.open_layers.pop().flatten().is_some() {
            current.layer_stack.pop();
        }
    }

    /// A scene to record the operations of a painter in, instead of this one: it renders as this
    /// one would, and is hidden when this one is.
    pub(crate) fn recorder(&self) -> Scene {
        Scene {
            effect_groups_enabled: self.effect_groups_enabled,
            hidden: self.hidden,
            ..Scene::default()
        }
    }

    /// Makes a scene that was a recorder before a recorder of `parent` again: as empty as
    /// [`Scene::recorder`] makes one, with the room its vectors grew to.
    pub(crate) fn become_recorder_of(&mut self, parent: &Scene) {
        self.clear();
        self.counts = Default::default();
        self.effect_groups_enabled = parent.effect_groups_enabled;
        self.hidden = parent.hidden;
    }

    /// The operations that were recorded, to be put into another scene.
    pub(crate) fn into_operations(self) -> Vec<PaintOperation> {
        self.paint_operations
    }

    /// The operations that were recorded, moved to a recording. The scene keeps the room of its
    /// log, which is empty.
    pub(crate) fn take_operations(&mut self) -> Rc<[PaintOperation]> {
        self.paint_operations.drain(..).collect()
    }

    /// Marks the start of what is painted under a content mask that replaces the one around it,
    /// see [`PaintOperation::Replaced`].
    pub(crate) fn begin_replaced(&mut self, derived: bool) {
        self.record_with(|| PaintOperation::Replaced { derived });
    }

    pub(crate) fn end_replaced(&mut self) {
        self.record_with(|| PaintOperation::EndReplaced);
    }

    /// While hidden, primitives are dropped (`visibility: hidden`): the element keeps its box in
    /// the layout, and effect groups and layers still open and close around nothing.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub fn insert_primitive(&mut self, primitive: impl Into<Primitive>) {
        self.insert(primitive.into(), true);
    }

    /// Inserts an image. Unlike the sprite of an emoji, which is a glyph, it is not part of
    /// what a text clip masks by.
    pub fn insert_image(&mut self, sprite: PolychromeSprite) {
        self.insert(sprite.into(), false);
    }

    /// Records a glyph that the content mask clips away without a sprite: see [`PendingGlyph`].
    pub(crate) fn insert_pending_glyph(&mut self, glyph: PendingGlyph) {
        if self.hidden {
            return;
        }
        assert!(
            glyph.is_clipped_away(),
            "a pending glyph is clipped away by its mask, which a replay moves it with and only narrows"
        );
        self.record_with(|| PaintOperation::PendingGlyph(glyph));
    }

    fn insert(&mut self, primitive: Primitive, glyph: bool) {
        if self.hidden {
            return;
        }
        self.place(&primitive, glyph, Some(self.logged()));
        self.record_with(|| PaintOperation::of(primitive, glyph));
    }

    /// [`Scene::insert`] of a recorded primitive that stays where it is, as a replay finds it: the
    /// log gets the one copy it needs, and a scene that records nothing gets none.
    fn replay_primitive(&mut self, primitive: &Primitive) {
        if self.hidden {
            return;
        }
        self.place(primitive, true, Some(self.logged()));
        self.record_with(|| PaintOperation::Primitive(primitive.clone()));
    }

    /// [`Scene::replay_primitive`] of a recorded primitive that `translate` moves first. It is
    /// copied once into the slot the log keeps it in, moved there, and placed from there: the
    /// typed vector gets the one other copy. A scene with no log of its own, or one being
    /// rebuilt from it, has no slot to move it in.
    fn replay_primitive_moved(&mut self, source: &Primitive, translate: impl FnOnce(&mut Primitive)) {
        if self.hidden {
            return;
        }
        if self.is_sub_scene || self.rebuilt.is_some() {
            let mut primitive = source.clone();
            translate(&mut primitive);
            self.replay_primitive(&primitive);
            return;
        }
        // The log is out of the scene while the primitive is placed from it, which the scene
        // does not read: the index is the one the operation takes.
        let mut log = mem::take(&mut self.paint_operations);
        let op = log.len();
        log.push(PaintOperation::Primitive(source.clone()));
        let PaintOperation::Primitive(primitive) = &mut log[op] else {
            unreachable!("the operation that was just pushed is a primitive")
        };
        translate(primitive);
        self.place(primitive, true, Some(op));
        self.paint_operations = log;
    }

    /// Routes a primitive unless the content mask clips it away. One that is clipped away is
    /// recorded all the same: whether one slides under the mask must not change how many
    /// operations an element paints, which is what a patch holds the recording to. `op` is the
    /// index in the log of the operation that records the primitive, for `op_slots`.
    fn place(&mut self, primitive: &Primitive, glyph: bool, op: Option<usize>) {
        let window_bounds = primitive.window_bounds();
        if window_bounds.intersect(&primitive.content_mask().bounds).is_empty() {
            return;
        }
        self.route_within(primitive, glyph, window_bounds, op);
    }

    /// Puts an already recorded primitive where it is drawn: opacity of a flat group, the open text
    /// clips, and the scene of the innermost open group.
    fn route(&mut self, primitive: &Primitive, glyph: bool, op: Option<usize>) {
        self.route_within(primitive, glyph, primitive.window_bounds(), op);
    }

    /// [`Scene::route`] of a primitive whose [`Primitive::window_bounds`] are known, which opacity
    /// and the glyph mask leave as they are.
    fn route_within(&mut self, primitive: &Primitive, glyph: bool, window_bounds: Bounds<ScaledPixels>, op: Option<usize>) {
        let faded;
        let mut primitive = primitive;
        let mut flat = false;
        if !self.effect_groups_enabled {
            let opacity: f32 = self.flat_opacities.iter().product();
            if opacity < 1. {
                let mut copy = primitive.clone();
                copy.apply_opacity(opacity);
                faded = copy;
                primitive = &faded;
                flat = true;
            }
        }
        let op = if flat || !self.group_stack.is_empty() || !self.text_clips.is_empty() {
            self.note_elsewhere(op);
            None
        } else {
            op
        };
        if glyph && !self.text_clips.is_empty() && let Some(glyph) = primitive.as_glyph_mask() {
            for clip in &mut self.text_clips {
                clip.scene.insert_primitive_local(&glyph, window_bounds, None);
            }
        }
        match self.inserting {
            PrimitiveCount::Painted => self.counts.painted_primitives += 1,
            PrimitiveCount::Replayed => self.counts.replayed_primitives += 1,
            PrimitiveCount::Uncounted => {}
        }
        self.current_mut().insert_primitive_local(primitive, window_bounds, op);
    }

    /// Says that operation `op` put something in the scene that `op_slots` cannot point at.
    fn note_elsewhere(&mut self, op: Option<usize>) {
        if let (Some(tracker), Some(op)) = (&mut self.slot_tracker, op) {
            tracker.slots[op] = OpSlot::Elsewhere;
        }
    }

    /// Adds what a recorder scene counted to this one's, which the recorder's primitives are
    /// put into.
    pub(crate) fn absorb_counts(&mut self, recorder: &Scene) {
        self.counts.add(&recorder.counts);
    }

    /// Inserts a quad. One with no background is split around its empty interior, so that the
    /// shader does not shade every transparent pixel inside a large outline. The split is made
    /// here and not by the painter because the pieces are cut out of the quad's content mask,
    /// which a recording that is put elsewhere only knows once it is.
    pub(crate) fn insert_quad(&mut self, quad: Quad) {
        if self.hidden {
            return;
        }
        self.record_with(|| PaintOperation::Quad(quad));
        self.place_recorded_quad(quad);
    }

    /// Records a text caret, which the renderer draws as the opaque quad it holds until a platform
    /// shows it another way: see [`Caret`]. Whether a layer may show it is also withdrawn by an
    /// effect group or text clip that is open here, which a recording replayed under one is.
    ///
    /// Returns whether the caret is blinked by its painter, which this scene's groups may make so.
    pub(crate) fn insert_caret(&mut self, mut caret: Caret) -> bool {
        if self.hidden {
            return false;
        }
        // A recording made outside a group may be replayed in one, which cannot hide its quad.
        let grouped = self.in_effect_group();
        caret.layer_allowed &= !grouped;
        caret.painter_blinks |= grouped;
        if caret.painter_blinks && !caret.lit {
            caret.quad.background = crate::transparent_black().into();
        }
        self.record_with(|| PaintOperation::Caret(caret));
        self.place_recorded_quad(caret.quad);
        caret.painter_blinks
    }

    /// Whether what is inserted now is painted inside an effect group, a flat opacity or a text clip,
    /// which composite it with what is around it.
    pub(crate) fn in_effect_group(&self) -> bool {
        !self.group_stack.is_empty() || !self.flat_opacities.is_empty() || !self.text_clips.is_empty()
    }

    /// Routes the quad that the operation just recorded paints.
    fn place_recorded_quad(&mut self, quad: Quad) {
        if quad.window_bounds().intersect(&quad.content_mask.bounds).is_empty() {
            return;
        }
        let op = self.logged().checked_sub(1);
        let Some(strips) = border_strips(&quad) else {
            self.route(&quad.into(), true, op);
            return;
        };
        self.note_elsewhere(op);
        for strip in strips {
            let content_mask_bounds = quad.content_mask.bounds.intersect(&strip);
            if !content_mask_bounds.is_empty() {
                let piece = Quad {
                    content_mask: ContentMask {
                        bounds: content_mask_bounds,
                        corner_radii: Corners::default(),
                        corner_radii_y: Corners::default(),
                    },
                    ..quad
                };
                self.route(&piece.into(), true, None);
            }
        }
    }

    /// Records what an element painted for a native surface. The surface is drawn by the platform,
    /// so nothing is routed to a typed vector: the placeholder gets an order like a primitive,
    /// which tells what is below and above it.
    pub(crate) fn insert_native_surface(&mut self, placeholder: NativeSurfacePlaceholder) {
        if self.hidden {
            return;
        }
        self.record_with(|| PaintOperation::NativeSurface(placeholder.clone()));
        if placeholder.is_clipped_away() {
            return;
        }
        let mut placeholder = placeholder;
        if self.effect_groups_enabled {
            let mut opacity = 1.;
            for group in &self.group_stack {
                if group.effect.opacity <= 0. {
                    return;
                }
                opacity *= group.effect.opacity;
            }
            placeholder.opacity *= opacity;
            if !self.group_stack.is_empty() {
                if self.splits_at_native_surface() {
                    self.split_groups_at_native_surface(placeholder);
                } else {
                    self.pending_native_surfaces.push(placeholder);
                }
                return;
            }
        } else {
            let opacity: f32 = self.flat_opacities.iter().product();
            if opacity <= 0. {
                return;
            }
            placeholder.opacity *= opacity;
        }
        self.place_native_surface(placeholder);
    }

    fn place_native_surface(&mut self, mut placeholder: NativeSurfacePlaceholder) {
        placeholder.order = self
            .layer_stack
            .last()
            .copied()
            .unwrap_or_else(|| self.insert_bounds(placeholder.visible_bounds()));
        self.native_surfaces.push(placeholder);
    }

    /// Stores the primitive in this scene with an order, without recording or routing it. `op` is
    /// the operation that recorded it when this scene is the root, for `op_slots`.
    fn insert_primitive_local(&mut self, primitive: &Primitive, window_bounds: Bounds<ScaledPixels>, op: Option<usize>) {
        let mask = primitive.content_mask().bounds;
        let clipped_bounds = window_bounds.intersect(&mask);
        // What a primitive draws beyond its bounds is ordered against what it overlaps there.
        let drawn_bounds = match primitive {
            Primitive::Shadow(shadow) => shadow.drawn_bounds().intersect(&mask),
            _ => clipped_bounds,
        };

        if clipped_bounds.is_empty() || drawn_bounds.is_empty() {
            return;
        }

        let order = self
            .layer_stack
            .last()
            .copied()
            .unwrap_or_else(|| self.insert_bounds(drawn_bounds));
        if let Some(tracker) = &mut self.slot_tracker {
            let op = op.map_or(SlotTracker::NO_OP, |op| op as u32);
            tracker.inserted[primitive.kind() as usize].push(op);
        }
        match primitive {
            Primitive::Shadow(shadow) => {
                self.shadows.push(Shadow { order, ..*shadow });
            }
            Primitive::Quad(quad) => {
                self.quads.push(Quad { order, ..*quad });
            }
            Primitive::Path(path) => {
                let mut path = path.clone();
                path.order = order;
                path.id = PathId(self.paths.len());
                self.paths.push(path);
            }
            Primitive::Underline(underline) => {
                self.underlines.push(Underline { order, ..*underline });
            }
            Primitive::MonochromeSprite(sprite) => {
                self.monochrome_sprites.push(MonochromeSprite { order, ..*sprite });
            }
            Primitive::SubpixelSprite(sprite) => {
                self.subpixel_sprites.push(SubpixelSprite { order, ..*sprite });
            }
            Primitive::PolychromeSprite(sprite) => {
                self.polychrome_sprites.push(PolychromeSprite { order, ..*sprite });
            }
            Primitive::Surface(surface) => {
                let mut surface = surface.clone();
                surface.order = order;
                self.surfaces.push(surface);
            }
        }
    }

    /// How many primitives and groups this scene holds.
    fn item_count(&self) -> usize {
        self.shadows.len()
            + self.quads.len()
            + self.paths.len()
            + self.underlines.len()
            + self.monochrome_sprites.len()
            + self.subpixel_sprites.len()
            + self.polychrome_sprites.len()
            + self.surfaces.len()
            + self.groups.len()
    }

    /// The area this scene paints, each primitive clipped to its content mask.
    fn content_bounds(&self) -> Option<Bounds<ScaledPixels>> {
        let mut union: Option<Bounds<ScaledPixels>> = None;
        let mut add = |bounds: Bounds<ScaledPixels>, mask: &ContentMask<ScaledPixels>| {
            let clipped = bounds.intersect(&mask.bounds);
            if !clipped.is_empty() {
                union = Some(union.map_or(clipped, |union| union.union(&clipped)));
            }
        };
        for shadow in &self.shadows {
            add(shadow.drawn_bounds(), &shadow.content_mask);
        }
        for quad in &self.quads {
            add(quad.window_bounds(), &quad.content_mask);
        }
        for path in &self.paths {
            add(path.bounds, &path.content_mask);
        }
        for underline in &self.underlines {
            add(underline.window_bounds(), &underline.content_mask);
        }
        for sprite in &self.monochrome_sprites {
            add(sprite.window_bounds(), &sprite.content_mask);
        }
        for sprite in &self.subpixel_sprites {
            add(transformed_bounds(&sprite.transformation, sprite.bounds), &sprite.content_mask);
        }
        for sprite in &self.polychrome_sprites {
            add(sprite.window_bounds(), &sprite.content_mask);
        }
        for surface in &self.surfaces {
            add(surface.window_bounds(), &surface.content_mask);
        }
        for group in &self.groups {
            add(group.bounds, &group.content_mask);
        }
        union
    }

    /// The only primitive of a scene that holds exactly one and no groups.
    fn take_only_primitive(&mut self) -> Option<Primitive> {
        // A surface can't be faded in place: its pixels are the platform's to draw.
        if self.item_count() != 1 || !self.groups.is_empty() || !self.surfaces.is_empty() {
            return None;
        }
        if let Some(shadow) = self.shadows.pop() {
            return Some(Primitive::Shadow(shadow));
        }
        if let Some(quad) = self.quads.pop() {
            return Some(Primitive::Quad(quad));
        }
        if let Some(path) = self.paths.pop() {
            return Some(Primitive::Path(path));
        }
        if let Some(underline) = self.underlines.pop() {
            return Some(Primitive::Underline(underline));
        }
        if let Some(sprite) = self.monochrome_sprites.pop() {
            return Some(Primitive::MonochromeSprite(sprite));
        }
        if let Some(sprite) = self.subpixel_sprites.pop() {
            return Some(Primitive::SubpixelSprite(sprite));
        }
        if let Some(sprite) = self.polychrome_sprites.pop() {
            return Some(Primitive::PolychromeSprite(sprite));
        }
        None
    }

    /// Moves everything in the scene, so a group's content can be drawn into a texture that
    /// starts at the group's origin.
    fn translate(&mut self, delta: Point<ScaledPixels>) {
        for shadow in &mut self.shadows {
            shadow.translate(delta);
        }
        for quad in &mut self.quads {
            quad.translate(delta);
        }
        for path in &mut self.paths {
            path.translate(delta);
        }
        for underline in &mut self.underlines {
            underline.translate(delta);
        }
        for sprite in &mut self.monochrome_sprites {
            sprite.translate(delta);
        }
        for sprite in &mut self.subpixel_sprites {
            sprite.translate(delta);
        }
        for sprite in &mut self.polychrome_sprites {
            sprite.translate(delta);
        }
        for surface in &mut self.surfaces {
            surface.translate(delta);
        }
        for group in &mut self.groups {
            group.bounds.origin = group.bounds.origin + delta;
            translate_mask(&mut group.content_mask, delta);
        }
    }

    /// Opens a group. Until [`Scene::end_group`], primitives go to a scene of their own that is
    /// composited with `effect` into this one. `reserved` fixes where the group sits in the
    /// stacking order up front rather than by what it ends up covering, for a group that must
    /// stay below what is painted after it.
    pub fn start_group(
        &mut self,
        effect: GroupEffect,
        content_mask: ContentMask<ScaledPixels>,
        reserved: Option<Bounds<ScaledPixels>>,
    ) {
        self.record_with(|| PaintOperation::StartGroup {
            effect: effect.clone(),
            content_mask,
            reserved,
        });
        if !self.effect_groups_enabled {
            self.flat_opacities.push(effect.opacity);
            return;
        }
        self.open_group(effect, content_mask, reserved);
    }

    /// [`Scene::start_group`] without recording it.
    fn open_group(
        &mut self,
        effect: GroupEffect,
        content_mask: ContentMask<ScaledPixels>,
        reserved: Option<Bounds<ScaledPixels>>,
    ) {
        let reserved_order = reserved.map(|bounds| {
            let current = self.current_mut();
            current
                .layer_stack
                .last()
                .copied()
                .unwrap_or_else(|| current.insert_bounds(bounds))
        });
        let id = self.next_group_id;
        self.next_group_id += 1;
        let mut scene = Scene::sub_scene();
        if let Some(logs) = &mut self.group_reuse {
            scene.order_reuse = Some(OrderReuse {
                log: logs.remove(&id).unwrap_or_default(),
                cursor: 0,
            });
            scene.tree_stale = true;
        }
        self.group_stack.push(GroupBuilder {
            id,
            effect,
            content_mask,
            reserved,
            reserved_order,
            scene,
        });
    }

    /// Lets the open groups composite where `escaped` is, for a box that escaped the clip of
    /// the elements between it and its containing block. The group's own primitives keep the mask
    /// they were painted with, so only what the filters spread of the clipped part is let past
    /// the clip.
    pub fn widen_groups(&mut self, escaped: ContentMask<ScaledPixels>) {
        self.record_with(|| PaintOperation::WidenGroups(escaped));
        for builder in &mut self.group_stack {
            let union = builder.content_mask.bounds.union(&escaped.bounds);
            if union != builder.content_mask.bounds {
                builder.content_mask = ContentMask {
                    bounds: union,
                    corner_radii: Corners::default(),
                    corner_radii_y: Corners::default(),
                };
            }
        }
    }

    pub fn end_group(&mut self) {
        self.close_group();
        if self.group_stack.is_empty() {
            // After the group, so that a surface that overlaps what the group painted is above it.
            for placeholder in mem::take(&mut self.pending_native_surfaces) {
                self.place_native_surface(placeholder);
            }
        }
    }

    fn close_group(&mut self) {
        self.record_with(|| PaintOperation::EndGroup);
        if !self.effect_groups_enabled {
            self.flat_opacities.pop();
            return;
        }
        self.finish_group();
    }

    /// [`Scene::end_group`]'s closing of the innermost open group, without recording it.
    fn finish_group(&mut self) {
        let Some(builder) = self.group_stack.pop() else {
            return;
        };
        let GroupBuilder {
            id,
            mut effect,
            content_mask,
            reserved: _,
            reserved_order,
            mut scene,
        } = builder;

        self.counts.bounds_inserts += scene.counts.bounds_inserts;
        let reused_all = scene.order_reuse.as_ref().is_none_or(|reuse| reuse.cursor == reuse.log.len());
        if scene.order_reuse_failed || !reused_all {
            self.order_reuse_failed = true;
        }
        self.group_logs.insert(id, mem::take(&mut scene.order_log));

        // Nothing of a fully faded group shows, whatever it filters or sits over.
        if effect.opacity <= 0. {
            return;
        }
        let has_backdrop = !effect.backdrop_filters.is_empty();
        if scene.item_count() == 0 && !has_backdrop {
            return;
        }
        if effect.is_opacity_only() && reserved_order.is_none() {
            if let Some(mut only) = scene.take_only_primitive() {
                only.apply_opacity(effect.opacity);
                let window_bounds = only.window_bounds();
                self.current_mut().insert_primitive_local(&only, window_bounds, None);
                return;
            }
        }

        let mut visual = scene
            .content_bounds()
            .map(|content| visual_bounds(content, &effect.filters));
        if has_backdrop || effect.text_mask {
            // Only the part of the element's box inside the content mask is ever composited, and
            // the box can be arbitrarily large.
            let reference = visual_bounds(effect.reference_window_bounds().intersect(&content_mask.bounds), &[]);
            if !reference.is_empty() {
                visual = Some(visual.map_or(reference, |visual| visual.union(&reference)));
            }
        }
        let Some(visual) = visual else {
            return;
        };
        let Some(visual) = limit_group_bounds(visual, &content_mask, &effect.filters) else {
            return;
        };

        let delta = Point::new(ScaledPixels(-visual.origin.x.0), ScaledPixels(-visual.origin.y.0));
        scene.translate(delta);
        scene.finish();
        effect.translate(delta);
        if let Some(layers) = &mut effect.mask {
            let local = Bounds::new(point(ScaledPixels(0.), ScaledPixels(0.)), visual.size);
            // The sprites keep their content mask: it is the rounded clip of the layer.
            for quad in layers.iter_mut().flat_map(|layer| &mut layer.quads) {
                quad.content_mask = ContentMask {
                    bounds: local,
                    corner_radii: Corners::default(),
                    corner_radii_y: Corners::default(),
                };
            }
        }

        if effect.text_mask {
            if let Some(clip) = self
                .text_clips
                .iter_mut()
                .rev()
                .find(|clip| clip.group_id.is_none())
            {
                clip.group_id = Some(id);
            }
        }

        self.current_mut().insert_group_local(
            EffectGroup {
                id,
                order: 0,
                bounds: visual,
                content_mask,
                effect,
                scene,
                text_mask: None,
            },
            reserved_order,
        );
    }

    fn insert_group_local(&mut self, mut group: EffectGroup, reserved_order: Option<DrawOrder>) {
        let clipped = group.bounds.intersect(&group.content_mask.bounds);
        if clipped.is_empty() {
            return;
        }
        group.order = reserved_order.unwrap_or_else(|| {
            self.layer_stack
                .last()
                .copied()
                .unwrap_or_else(|| self.insert_bounds(clipped))
        });
        self.groups.push(group);
    }

    /// Starts keeping a copy of every glyph painted from now until [`Scene::end_text_clip`]. The
    /// next group opened with a text mask is multiplied by the glyphs' alpha.
    pub fn start_text_clip(&mut self) {
        self.record_with(|| PaintOperation::StartTextClip);
        if self.effect_groups_enabled {
            self.text_clips.push(TextClip {
                scene: Scene::sub_scene(),
                group_id: None,
            });
        }
    }

    pub fn end_text_clip(&mut self) {
        self.record_with(|| PaintOperation::EndTextClip);
        if !self.effect_groups_enabled {
            return;
        }
        let Some(clip) = self.text_clips.pop() else {
            return;
        };
        let Some(group_id) = clip.group_id else {
            return;
        };
        let mut glyphs = clip.scene;
        let current = self.current_mut();
        if let Some(group) = current.groups.iter_mut().rev().find(|group| group.id == group_id) {
            glyphs.translate(Point::new(
                ScaledPixels(-group.bounds.origin.x.0),
                ScaledPixels(-group.bounds.origin.y.0),
            ));
            glyphs.finish();
            group.text_mask = Some(glyphs);
        }
    }

    /// The quads of this scene and of the groups inside it, in this scene's coordinates.
    pub fn quads_with_groups(&self) -> Vec<Quad> {
        let mut quads = self.quads.clone();
        for group in &self.groups {
            for mut quad in group.scene.quads_with_groups() {
                quad.translate(group.bounds.origin);
                quads.push(quad);
            }
        }
        quads
    }

    /// The image sprites of this scene and of the groups inside it, in this scene's coordinates.
    pub fn polychrome_sprites_with_groups(&self) -> Vec<PolychromeSprite> {
        let mut sprites = self.polychrome_sprites.clone();
        for group in &self.groups {
            for mut sprite in group.scene.polychrome_sprites_with_groups() {
                sprite.translate(group.bounds.origin);
                sprites.push(sprite);
            }
        }
        sprites
    }

    /// The underlines of this scene and of the groups inside it, in this scene's coordinates.
    pub fn underlines_with_groups(&self) -> Vec<Underline> {
        let mut underlines = self.underlines.clone();
        for group in &self.groups {
            for mut underline in group.scene.underlines_with_groups() {
                underline.translate(group.bounds.origin);
                underlines.push(underline);
            }
        }
        underlines
    }

    /// The shadows of this scene and of the groups inside it, in this scene's coordinates.
    pub fn shadows_with_groups(&self) -> Vec<Shadow> {
        let mut shadows = self.shadows.clone();
        for group in &self.groups {
            for mut shadow in group.scene.shadows_with_groups() {
                shadow.translate(group.bounds.origin);
                shadows.push(shadow);
            }
        }
        shadows
    }

    /// The operations in `range`, as text without their draw order, for the comparison of two
    /// frames that painted them at different places in the order. `loose` leaves out whether a
    /// replaced content mask was cut from the masks inside the recording, which a recording
    /// put in a region of its own has and a build of the same subtree does not.
    pub(crate) fn describe_operations(&self, range: Range<usize>, loose: bool) -> String {
        self.describe_operations_with(range, true, loose)
    }

    /// The primitives of the scene with their draw orders, in the order they are drawn in, and the
    /// groups with theirs: what the scene paints, which the operations it was made from do not
    /// say (an operation holds no order). A group is described by what it paints and not by its id.
    pub(crate) fn describe_primitives(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        for shadow in &self.shadows {
            writeln!(out, "{shadow:?}").ok();
        }
        for quad in &self.quads {
            writeln!(out, "{quad:?}").ok();
        }
        for path in &self.paths {
            writeln!(out, "{path:?}").ok();
        }
        for underline in &self.underlines {
            writeln!(out, "{underline:?}").ok();
        }
        for sprite in &self.monochrome_sprites {
            writeln!(out, "{sprite:?}").ok();
        }
        for sprite in &self.subpixel_sprites {
            writeln!(out, "{sprite:?}").ok();
        }
        for sprite in &self.polychrome_sprites {
            writeln!(out, "{sprite:?}").ok();
        }
        for surface in &self.surfaces {
            writeln!(out, "{surface:?}").ok();
        }
        for placeholder in &self.native_surfaces {
            writeln!(out, "{:?}", PaintedSurface(placeholder)).ok();
        }
        for group in &self.groups {
            writeln!(out, "group {:?} {:?} {:?}", group.order, group.bounds, group.content_mask).ok();
            out.push_str(&group.scene.describe_primitives());
        }
        out
    }

    /// The operations of the whole scene that are drawn: all but the marks that only say how a
    /// recording of them is put under another content mask.
    pub(crate) fn describe_drawn(&self) -> String {
        self.describe_operations_with(0..self.paint_operations.len(), false, false)
    }

    /// [`Scene::describe_operations`] for the retention verifier, which does not tell a primitive under
    /// a rounded content mask from the same one under its rectangle where its reach is clear of every
    /// corner (see [`without_arcs_if_clear`]).
    pub(crate) fn describe_operations_modulo_arcs(&self, range: Range<usize>, loose: bool) -> String {
        Self::describe_operation_slice_with(self.paint_operations.get(range).unwrap_or_default(), true, loose, true)
    }

    /// [`Scene::describe_drawn`] with the arcs that cut nothing left out, as
    /// [`Scene::describe_operations_modulo_arcs`] does.
    pub(crate) fn describe_drawn_modulo_arcs(&self) -> String {
        Self::describe_operation_slice_with(&self.paint_operations, false, false, true)
    }

    /// [`Scene::describe_drawn`] of `operations`.
    pub(crate) fn describe_drawn_operations(operations: &[PaintOperation]) -> String {
        Self::describe_operation_slice(operations, false, false)
    }

    fn describe_operations_with(&self, range: Range<usize>, marks: bool, loose: bool) -> String {
        Self::describe_operation_slice(self.paint_operations.get(range).unwrap_or_default(), marks, loose)
    }

    fn describe_operation_slice(operations: &[PaintOperation], marks: bool, loose: bool) -> String {
        Self::describe_operation_slice_with(operations, marks, loose, false)
    }

    fn describe_operation_slice_with(operations: &[PaintOperation], marks: bool, loose: bool, modulo_arcs: bool) -> String {
        use std::fmt::Write as _;

        fn text<P: Cut + Clone + Debug>(primitive: &P, modulo_arcs: bool) -> String {
            if modulo_arcs && primitive.mask_ref().has_arcs() {
                let mut primitive = primitive.clone();
                let reach = primitive.reach();
                without_arcs_if_clear(primitive.mask(), reach);
                return format!("{primitive:?}");
            }
            format!("{primitive:?}")
        }

        let mut out = String::new();
        // Whether each open layer is a clipped away one, which an element that is culled does not
        // paint at all.
        let mut layers: Vec<bool> = Vec::new();
        for operation in operations {
            if !marks && matches!(operation, PaintOperation::Replaced { .. } | PaintOperation::EndReplaced) {
                continue;
            }
            if operation.is_clipped_away() {
                continue;
            }
            match operation {
                PaintOperation::StartLayer(bounds) if bounds.is_empty() => {
                    layers.push(true);
                    continue;
                }
                PaintOperation::StartLayer(_) => layers.push(false),
                PaintOperation::EndLayer if layers.pop() == Some(true) => continue,
                _ => {}
            }
            match operation {
                PaintOperation::Primitive(Primitive::Shadow(shadow)) => write!(out, "{}", text(shadow, modulo_arcs)),
                PaintOperation::Primitive(Primitive::Quad(quad)) | PaintOperation::Quad(quad) => {
                    write!(out, "{}", text(quad, modulo_arcs))
                }
                PaintOperation::Caret(caret) => write!(
                    out,
                    "caret {} {:?} {}",
                    text(&caret.quad, modulo_arcs),
                    caret.blink_anchor,
                    caret.layer_allowed
                ),
                PaintOperation::Primitive(Primitive::Path(path)) => write!(out, "{}", text(path, modulo_arcs)),
                PaintOperation::Primitive(Primitive::Underline(underline)) => write!(out, "{}", text(underline, modulo_arcs)),
                PaintOperation::Primitive(Primitive::MonochromeSprite(sprite)) => write!(out, "{}", text(sprite, modulo_arcs)),
                PaintOperation::Primitive(Primitive::SubpixelSprite(sprite)) => write!(out, "{}", text(sprite, modulo_arcs)),
                PaintOperation::Primitive(Primitive::PolychromeSprite(sprite)) | PaintOperation::Image(sprite) => {
                    write!(out, "{}", text(sprite, modulo_arcs))
                }
                PaintOperation::Primitive(Primitive::Surface(surface)) => write!(out, "{surface:?}"),
                PaintOperation::PendingGlyph(glyph) => write!(out, "{glyph:?}"),
                PaintOperation::NativeSurface(placeholder) => write!(out, "{:?}", PaintedSurface(placeholder)),
                PaintOperation::StartLayer(bounds) => write!(out, "layer {bounds:?}"),
                PaintOperation::EndLayer => write!(out, "end layer"),
                PaintOperation::StartGroup { content_mask, reserved, .. } => {
                    write!(out, "group {content_mask:?} {reserved:?}")
                }
                PaintOperation::EndGroup => write!(out, "end group"),
                PaintOperation::WidenGroups(mask) => write!(out, "widen {mask:?}"),
                PaintOperation::StartTextClip => write!(out, "text clip"),
                PaintOperation::EndTextClip => write!(out, "end text clip"),
                PaintOperation::Replaced { .. } if loose => write!(out, "replaced"),
                PaintOperation::Replaced { derived } => write!(out, "replaced {derived}"),
                PaintOperation::EndReplaced => write!(out, "end replaced"),
            }
            .ok();
            out.push('\n');
        }
        out
    }

    pub fn replay(&mut self, range: Range<usize>, prev_scene: &Scene) {
        self.replay_operations(&prev_scene.paint_operations[range], PrimitiveCount::Replayed);
    }

    /// Makes the scene what painting `operations` in order makes of an empty one: the log, the
    /// typed vectors and the draw orders, the way a frame that had painted them would have. For a
    /// log in which some operations were overwritten in place (see
    /// [`Window::repaint_in_place`]). Not counted as work.
    ///
    /// What a patch changes is how operations paint, which is seldom where: the bounds the scene
    /// puts in its tree are then the ones it put there when it was built, in the same sequence,
    /// and so are the orders, which are all the tree is for. The scene is made again from the log
    /// of those (its own and that of each group) and the tree is not asked, which is the cost of
    /// the page and not of the operations a patch changed. A patch that moves something is made
    /// again with the tree.
    pub(crate) fn rebuild_from_operations(&mut self) {
        let operations = mem::take(&mut self.paint_operations);
        let log = mem::take(&mut self.order_log);
        let groups = mem::take(&mut self.group_logs);
        let group_base = self.group_base;
        self.rebuild(&operations, Some((log, groups)), group_base, true);
        if self.order_reuse_failed {
            self.rebuild(&operations, None, group_base, true);
        }
        self.paint_operations = operations;
    }

    /// `track` works `op_slots` out as the scene is sorted, which a rebuild that a patch does is
    /// for, so that the next one can write into the vectors.
    fn rebuild(
        &mut self,
        operations: &[PaintOperation],
        reuse: Option<(Vec<OrderEntry>, std::collections::HashMap<u64, Vec<OrderEntry>>)>,
        group_base: u64,
        track: bool,
    ) {
        self.clear();
        if track {
            self.slot_tracker = Some(SlotTracker::new(operations.len()));
        }
        self.rebuilt = Some(0);
        self.next_group_id = group_base;
        self.group_base = group_base;
        if let Some((log, groups)) = reuse {
            self.order_reuse = Some(OrderReuse { log, cursor: 0 });
            self.group_reuse = Some(groups);
            self.tree_stale = true;
        }
        self.replay_operations(operations, PrimitiveCount::Uncounted);
        debug_assert!(
            self.is_sub_scene || self.rebuilt == Some(operations.len()),
            "an operation of the log is replayed as one operation"
        );
        self.rebuilt = None;
        if self.order_reuse.as_ref().is_some_and(|reuse| reuse.cursor != reuse.log.len()) {
            self.order_reuse_failed = true;
        }
        self.order_reuse = None;
        self.group_reuse = None;
        if !self.order_reuse_failed {
            self.finish();
        }
    }

    /// Whether a replay may put a run of recorded primitives in with [`Scene::replay_run`]: only
    /// where the scene places a primitive as a plain push to the typed vector of its kind, under
    /// the order of the layer it is in, and keeps no record of where each primitive went.
    fn can_replay_runs(&self) -> bool {
        !self.bulk_runs_off
            && !self.is_sub_scene
            && self.rebuilt.is_none()
            && self.slot_tracker.is_none()
            && !self.hidden
            && self.group_stack.is_empty()
            && self.text_clips.is_empty()
            && (self.effect_groups_enabled || self.flat_opacities.is_empty())
            && !self.layer_stack.is_empty()
    }

    /// Turns on or off putting a run of recorded primitives into the scene in one pass, which
    /// leaves the scene as putting them in one at a time does. On unless a test turns it off.
    pub(crate) fn set_bulk_runs(&mut self, enabled: bool) {
        self.bulk_runs_off = !enabled;
    }

    /// [`Scene::replay_primitive_moved`] of every primitive of `run`, which holds only kinds that
    /// are plain data (see [`PaintOperation::is_bulk_primitive`]), for a scene that
    /// [`Scene::can_replay_runs`]. The run is copied into the log at once, and each primitive is
    /// moved and cut where it lies there and then pushed to its typed vector, with what
    /// [`Scene::place`] and [`Scene::insert_primitive_local`] would do for it in such a scene: it
    /// shows unless its content mask clips it away, and its order is that of the layer it is in.
    fn replay_run(
        &mut self,
        run: &[PaintOperation],
        delta: Point<ScaledPixels>,
        clip: &ReplayClip,
        clipped: bool,
        memo: &mut ClipMemo,
    ) {
        debug_assert!(self.can_replay_runs());
        let start = self.paint_operations.len();
        self.paint_operations.extend_from_slice(run);
        let order = *self.layer_stack.last().expect("a layer is open");
        let mut shown = 0u64;
        for operation in &mut self.paint_operations[start..] {
            let PaintOperation::Primitive(primitive) = operation else {
                unreachable!("a run holds primitives")
            };
            primitive.translate_replayed(delta);
            if clipped {
                memo.cut(primitive.content_mask_mut(), &clip.snapped);
            }
            if primitive.window_bounds().intersect(&primitive.content_mask().bounds).is_empty() {
                continue;
            }
            shown += 1;
            match primitive {
                Primitive::Underline(underline) => {
                    let mut copy = *underline;
                    copy.order = order;
                    self.underlines.push(copy);
                }
                Primitive::MonochromeSprite(sprite) => {
                    let mut copy = *sprite;
                    copy.order = order;
                    self.monochrome_sprites.push(copy);
                }
                Primitive::SubpixelSprite(sprite) => {
                    let mut copy = *sprite;
                    copy.order = order;
                    self.subpixel_sprites.push(copy);
                }
                Primitive::PolychromeSprite(sprite) => {
                    let mut copy = *sprite;
                    copy.order = order;
                    self.polychrome_sprites.push(copy);
                }
                _ => unreachable!("a run holds the kinds that are plain data"),
            }
        }
        match self.inserting {
            PrimitiveCount::Painted => self.counts.painted_primitives += shown,
            PrimitiveCount::Replayed => self.counts.replayed_primitives += shown,
            PrimitiveCount::Uncounted => {}
        }
        self.counts.bulk_runs += 1;
        self.counts.bulk_primitives += shown;
    }

    fn replay_operations(&mut self, operations: &[PaintOperation], count: PrimitiveCount) {
        // The recorded operations already left out whatever was hidden when they were recorded.
        let hidden = mem::take(&mut self.hidden);
        let inserting = mem::replace(&mut self.inserting, count);
        if !self.is_sub_scene && self.rebuilt.is_none() {
            self.paint_operations.reserve(operations.len());
        }
        for operation in operations {
            self.replay_operation(operation);
        }
        self.inserting = inserting;
        self.hidden = hidden;
    }

    /// Paints a recorded operation again. The one copy of its primitive goes to the log, where it
    /// is recorded: the typed vectors get theirs from the recording itself.
    fn replay_operation(&mut self, operation: &PaintOperation) {
        match operation {
            PaintOperation::Primitive(primitive) => self.replay_primitive(primitive),
            PaintOperation::Quad(quad) => self.insert_quad(*quad),
            PaintOperation::Caret(caret) => { self.insert_caret(*caret); }
            PaintOperation::Image(sprite) => self.insert_image(*sprite),
            PaintOperation::PendingGlyph(glyph) => self.insert_pending_glyph(glyph.clone()),
            PaintOperation::NativeSurface(placeholder) => self.insert_native_surface(placeholder.clone()),
            PaintOperation::StartLayer(bounds) => self.push_layer(*bounds),
            PaintOperation::EndLayer => self.pop_layer(),
            PaintOperation::StartGroup {
                effect,
                content_mask,
                reserved,
            } => self.start_group(effect.clone(), *content_mask, *reserved),
            PaintOperation::EndGroup => self.end_group(),
            PaintOperation::WidenGroups(escaped) => self.widen_groups(*escaped),
            PaintOperation::StartTextClip => self.start_text_clip(),
            PaintOperation::EndTextClip => self.end_text_clip(),
            PaintOperation::Replaced { derived } => self.begin_replaced(*derived),
            PaintOperation::EndReplaced => self.end_replaced(),
        }
    }

    /// Puts recorded `operations` into this scene `delta` away from where they were recorded,
    /// clipped by `clip`, the content mask around the place they are put in, which they were
    /// recorded without: their masks hold the region they were recorded in. What this gives is
    /// what painting at the new place under `clip` gives, when a painter's decisions do not
    /// depend on where the clip is: see [`Window::replay_key`].
    pub(crate) fn replay_translated(
        &mut self,
        operations: &[PaintOperation],
        delta: Point<ScaledPixels>,
        clip: &ReplayClip,
        count: PrimitiveCount,
    ) {
        // The recorded operations already left out whatever was hidden when they were recorded.
        let hidden = mem::take(&mut self.hidden);
        let inserting = mem::replace(&mut self.inserting, count);
        if !self.is_sub_scene {
            self.paint_operations.reserve(operations.len());
        }
        TranslatedOperations::new(operations, delta, clip).replay_into(self);
        self.inserting = inserting;
        self.hidden = hidden;
    }

    /// Puts `new` in the place of the operations in `range` and makes the scene again from the log with
    /// the draw orders worked out again: for a patch that painted a part of the page with other
    /// operations than it had, which moves the ones after it and changes the draw order of what
    /// comes after, so that neither the slots nor the order log of the scene are what it holds.
    pub(crate) fn splice_operations(&mut self, range: Range<usize>, new: Vec<PaintOperation>) {
        self.paint_operations.splice(range, new);
        let operations = mem::take(&mut self.paint_operations);
        let group_base = self.group_base;
        self.rebuild(&operations, None, group_base, true);
        self.paint_operations = operations;
    }

    /// Makes the scene what painting its operations in order makes of an empty one, with the draw
    /// orders worked out again, for a log in which some operations were moved (see
    /// [`Scene::rebuild_from_operations`], which reuses the orders of the log and so is for
    /// operations that were not).
    pub(crate) fn rebuild_moved(&mut self) {
        let operations = mem::take(&mut self.paint_operations);
        let group_base = self.group_base;
        self.rebuild(&operations, None, group_base, false);
        self.paint_operations = operations;
    }

    /// Makes the scene again from its operations if it has no slots yet, so that a patch can write
    /// in it. The retention verifier does this ahead of a patch, which would otherwise never find
    /// any: the frame it follows with is built whole.
    pub(crate) fn track_slots(&mut self) {
        if self.op_slots.is_none() {
            self.rebuild_from_operations();
        }
    }

    /// Whether a patch can put `edits`, each the new operation for the log's index, into the scene
    /// without making it again: every one paints the same kind of primitive over the same bounds
    /// as the one it replaces, so that its draw order and its place in the sorted vector are the
    /// same, and the primitive of the operation it replaces is one that this scene holds as
    /// `op_slots` says (the scene is the one the last [`Scene::rebuild_from_operations`] made). If
    /// so, the primitives are written over their slots, which is what the scene made again would
    /// hold, and so are the operations.
    ///
    /// A `false` can come after some of the writes (a sprite whose atlas tile changed would sort
    /// somewhere else): the scene is then left to be made again, which a patch does with the
    /// operations written over the log.
    pub(crate) fn patch_in_place<'a>(
        &mut self,
        edits: impl Iterator<Item = (usize, &'a PaintOperation)> + Clone,
        written: &mut u64,
    ) -> bool {
        let Some(slots) = self.op_slots.take() else {
            return false;
        };
        let fits = edits.clone().all(|(at, new)| match (slots[at], new.placement()) {
            (OpSlot::Nothing, Placement::Nowhere) => true,
            (OpSlot::At(kind, _), Placement::Slot { kind: new_kind, drawn }) => {
                kind == new_kind
                    && matches!(
                        self.paint_operations[at].placement(),
                        Placement::Slot { kind: old_kind, drawn: old_drawn } if old_kind == kind && old_drawn == drawn
                    )
            }
            _ => false,
        });
        if !fits {
            self.op_slots = Some(slots);
            return false;
        }
        let mut retiled = Vec::new();
        for (at, new) in edits {
            if let OpSlot::At(kind, index) = slots[at] {
                if self.put_primitive(index as usize, new) {
                    retiled.push((kind, index as usize));
                }
                *written += 1;
            }
            self.paint_operations[at].clone_from(new);
        }
        let sorted = retiled.into_iter().all(|(kind, index)| match kind {
            PrimitiveKind::MonochromeSprite => key_is_between_neighbors(&self.monochrome_sprites, index, sprite_key),
            PrimitiveKind::SubpixelSprite => key_is_between_neighbors(&self.subpixel_sprites, index, sprite_key),
            PrimitiveKind::PolychromeSprite => key_is_between_neighbors(&self.polychrome_sprites, index, sprite_key),
            _ => unreachable!("only a sprite is sorted by more than its order"),
        });
        if sorted {
            self.op_slots = Some(slots);
        }
        sorted
    }

    /// Writes the primitive that `operation` paints over the one at `index` of its vector, which
    /// keeps its draw order. Returns whether a sprite got an atlas tile that sorts it differently
    /// among the sprites of its order.
    fn put_primitive(&mut self, index: usize, operation: &PaintOperation) -> bool {
        let copy;
        let primitive = match operation {
            PaintOperation::Primitive(primitive) => primitive,
            PaintOperation::Quad(quad) => {
                copy = Primitive::Quad(*quad);
                &copy
            }
            PaintOperation::Caret(caret) => {
                copy = Primitive::Quad(caret.quad);
                &copy
            }
            PaintOperation::Image(sprite) => {
                copy = Primitive::PolychromeSprite(*sprite);
                &copy
            }
            _ => unreachable!("an operation that has a slot paints a primitive"),
        };
        match primitive {
            Primitive::Shadow(shadow) => {
                self.shadows[index] = Shadow { order: self.shadows[index].order, ..*shadow };
            }
            Primitive::Quad(quad) => {
                self.quads[index] = Quad { order: self.quads[index].order, ..*quad };
            }
            Primitive::Path(path) => {
                let old = &self.paths[index];
                let mut path = path.clone();
                (path.order, path.id) = (old.order, old.id);
                self.paths[index] = path;
            }
            Primitive::Underline(underline) => {
                self.underlines[index] = Underline { order: self.underlines[index].order, ..*underline };
            }
            Primitive::MonochromeSprite(sprite) => {
                let old = &self.monochrome_sprites[index];
                let retiled = old.tile.texture_id != sprite.tile.texture_id;
                self.monochrome_sprites[index] = MonochromeSprite { order: old.order, ..*sprite };
                return retiled;
            }
            Primitive::SubpixelSprite(sprite) => {
                let old = &self.subpixel_sprites[index];
                let retiled = old.tile.texture_id != sprite.tile.texture_id;
                self.subpixel_sprites[index] = SubpixelSprite { order: old.order, ..*sprite };
                return retiled;
            }
            Primitive::PolychromeSprite(sprite) => {
                let old = &self.polychrome_sprites[index];
                let retiled = old.tile.texture_id != sprite.tile.texture_id;
                self.polychrome_sprites[index] = PolychromeSprite { order: old.order, ..*sprite };
                return retiled;
            }
            Primitive::Surface(surface) => {
                let mut surface = surface.clone();
                surface.order = self.surfaces[index].order;
                self.surfaces[index] = surface;
            }
        }
        false
    }

    /// Sorts the typed vectors by draw order, and when the scene is made to be patched notes where
    /// the primitive of each operation went.
    ///
    /// A sprite is ordered by its order and the texture of its tile, and the sort is stable:
    /// primitives of one order do not overlap (the bounds tree gives an overlapping one a higher
    /// order), so which of two is painted first is not seen, and the texture is what the renderer
    /// batches by. Upstream breaks the tie with the id of the tile.
    pub fn finish(&mut self) {
        let mut tracker = self.slot_tracker.take();
        sort_items(&mut self.shadows, |shadow| shadow.order.into(), placed_in(&mut tracker, PrimitiveKind::Shadow));
        sort_items(&mut self.quads, |quad| quad.order.into(), placed_in(&mut tracker, PrimitiveKind::Quad));
        sort_items(&mut self.paths, |path| path.order.into(), placed_in(&mut tracker, PrimitiveKind::Path));
        sort_items(&mut self.underlines, |underline| underline.order.into(), placed_in(&mut tracker, PrimitiveKind::Underline));
        sort_items(&mut self.monochrome_sprites, sprite_sort_key, placed_in(&mut tracker, PrimitiveKind::MonochromeSprite));
        sort_items(&mut self.subpixel_sprites, sprite_sort_key, placed_in(&mut tracker, PrimitiveKind::SubpixelSprite));
        sort_items(&mut self.polychrome_sprites, sprite_sort_key, placed_in(&mut tracker, PrimitiveKind::PolychromeSprite));
        sort_items(&mut self.surfaces, |surface| surface.order.into(), placed_in(&mut tracker, PrimitiveKind::Surface));
        self.op_slots = tracker.map(|tracker| tracker.slots);
        self.groups.sort_by_key(|group| group.order);
        self.native_surfaces.sort_by_key(|placeholder| placeholder.order);
    }

    #[cfg_attr(
        all(
            any(target_os = "linux", target_os = "freebsd"),
            not(any(feature = "x11", feature = "wayland"))
        ),
        allow(dead_code)
    )]
    pub fn batches(&self) -> impl Iterator<Item = PrimitiveBatch> + '_ {
        self.batches_in(OrderRange::ALL)
    }

    /// [`Scene::batches`] of the primitives and groups whose order is in `orders`. The ranges of
    /// the batches index the scene's vectors, not a slice of them, so a renderer draws them as it
    /// would those of `batches`.
    pub fn batches_in(&self, orders: OrderRange) -> impl Iterator<Item = PrimitiveBatch> + '_ {
        let (shadows_start, shadows) = within(&self.shadows, orders, |item| item.order);
        let (quads_start, quads) = within(&self.quads, orders, |item| item.order);
        let (paths_start, paths) = within(&self.paths, orders, |item| item.order);
        let (underlines_start, underlines) = within(&self.underlines, orders, |item| item.order);
        let (monochrome_sprites_start, monochrome_sprites) =
            within(&self.monochrome_sprites, orders, |item| item.order);
        let (subpixel_sprites_start, subpixel_sprites) =
            within(&self.subpixel_sprites, orders, |item| item.order);
        let (polychrome_sprites_start, polychrome_sprites) =
            within(&self.polychrome_sprites, orders, |item| item.order);
        let (surfaces_start, surfaces) = within(&self.surfaces, orders, |item| item.order);
        let (groups_start, groups) = within(&self.groups, orders, |item| item.order);
        BatchIterator {
            shadows_start,
            shadows_iter: shadows.iter().peekable(),
            quads_start,
            quads_iter: quads.iter().peekable(),
            paths_start,
            paths_iter: paths.iter().peekable(),
            underlines_start,
            underlines_iter: underlines.iter().peekable(),
            monochrome_sprites_start,
            monochrome_sprites_iter: monochrome_sprites.iter().peekable(),
            subpixel_sprites_start,
            subpixel_sprites_iter: subpixel_sprites.iter().peekable(),
            polychrome_sprites_start,
            polychrome_sprites_iter: polychrome_sprites.iter().peekable(),
            surfaces_start,
            surfaces_iter: surfaces.iter().peekable(),
            groups_start,
            groups_iter: groups.iter().peekable(),
        }
    }

    /// Whether `orders` holds no primitive or group: [`Scene::batches_in`] yields nothing, so a
    /// renderer draws nothing for it. A binary search per kind, not a walk of the scene.
    pub fn is_empty_in(&self, orders: OrderRange) -> bool {
        fn none<T>(items: &[T], orders: OrderRange, order: impl Fn(&T) -> DrawOrder) -> bool {
            within(items, orders, order).1.is_empty()
        }
        none(&self.shadows, orders, |item| item.order)
            && none(&self.quads, orders, |item| item.order)
            && none(&self.paths, orders, |item| item.order)
            && none(&self.underlines, orders, |item| item.order)
            && none(&self.monochrome_sprites, orders, |item| item.order)
            && none(&self.subpixel_sprites, orders, |item| item.order)
            && none(&self.polychrome_sprites, orders, |item| item.order)
            && none(&self.surfaces, orders, |item| item.order)
            && none(&self.groups, orders, |item| item.order)
    }

    /// Whether `orders` holds a path: [`Scene::batches_in`] yields a [`PrimitiveBatch::Paths`]
    /// exactly when it does. A binary search, not a walk of the batches.
    pub fn has_paths_in(&self, orders: OrderRange) -> bool {
        !within(&self.paths, orders, |item| item.order).1.is_empty()
    }

    /// How many primitives and groups have an order in `orders`.
    pub fn len_in(&self, orders: OrderRange) -> usize {
        self.batches_in(orders)
            .map(|batch| match batch {
                PrimitiveBatch::Shadows(range) | PrimitiveBatch::Quads(range) | PrimitiveBatch::Paths(range)
                | PrimitiveBatch::Underlines(range) | PrimitiveBatch::Surfaces(range)
                | PrimitiveBatch::EffectGroups(range) => range.len(),
                PrimitiveBatch::MonochromeSprites { range, .. }
                | PrimitiveBatch::SubpixelSprites { range, .. }
                | PrimitiveBatch::PolychromeSprites { range, .. } => range.len(),
            })
            .sum()
    }
}

/// The items of `items`, sorted by order, whose order is in `orders`, and the index of the first.
fn within<T>(items: &[T], orders: OrderRange, order: impl Fn(&T) -> DrawOrder) -> (usize, &[T]) {
    let start = items.partition_point(|item| order(item) <= orders.after);
    let end = start + items[start..].partition_point(|item| order(item) <= orders.through);
    (start, &items[start..end])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Default)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
pub(crate) enum PrimitiveKind {
    Shadow,
    #[default]
    Quad,
    Path,
    Underline,
    MonochromeSprite,
    SubpixelSprite,
    PolychromeSprite,
    Surface,
    EffectGroup,
}

impl PrimitiveKind {
    /// The kinds that are a [`Primitive`], which a rebuild notes the slots of: all but the group.
    const PLACED: [PrimitiveKind; 8] = [
        PrimitiveKind::Shadow,
        PrimitiveKind::Quad,
        PrimitiveKind::Path,
        PrimitiveKind::Underline,
        PrimitiveKind::MonochromeSprite,
        PrimitiveKind::SubpixelSprite,
        PrimitiveKind::PolychromeSprite,
        PrimitiveKind::Surface,
    ];
}

/// A text caret, which blinks. It is an operation of its own so that a platform that can show it
/// as a layer animated by the compositor can, without the scene being drawn for each blink: until
/// then it is the opaque quad `quad` holds, which the renderer draws and a recording moves like
/// any quad (the bounds as painted, the content mask, the colour with the element's opacity and
/// the placement under a transform).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Caret {
    pub(crate) quad: Quad,
    /// When the blink was last restarted: the caret is lit for the first half second of every
    /// second from here.
    pub(crate) blink_anchor: Instant,
    /// Whether a layer may show the caret in the place of the quad. Not under a general
    /// transform, an element opacity below 1 or inside an effect group: a layer is neither
    /// transformed nor composited with what is around it.
    pub(crate) layer_allowed: bool,
    /// Whether the window cannot blink the caret, so the painter does: `quad` is then drawn lit or
    /// transparent as the phase was when it was painted (`lit`), and the painter has to paint it
    /// again at each change of phase. A window cannot blink what its renderer cannot be told to
    /// leave out (a composed window, a platform without hidden quads) or what an effect group or
    /// text clip composites with what is around it.
    pub(crate) painter_blinks: bool,
    /// The phase of the blink when it was painted.
    pub(crate) lit: bool,
}

// What a platform reads at present to show the caret as a layer: nothing reads it until it can.
#[allow(dead_code)]
impl Caret {
    pub(crate) fn bounds(&self) -> Bounds<ScaledPixels> {
        self.quad.bounds
    }

    pub(crate) fn content_mask(&self) -> &ContentMask<ScaledPixels> {
        &self.quad.content_mask
    }

    pub(crate) fn color(&self) -> Hsla {
        self.quad.background.as_solid().expect("a caret is painted with a solid colour")
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PaintOperation {
    Primitive(Primitive),
    /// A quad before a border-only one is split around its empty interior, which depends on the
    /// content mask it ends up with: see [`Scene::insert_quad`].
    Quad(Quad),
    Caret(Caret),
    Image(PolychromeSprite),
    /// A glyph of a patchable root that the content mask clips away: it holds what the sprite
    /// would, without the atlas tile, which painting it would have rasterized.
    PendingGlyph(PendingGlyph),
    /// What a native surface painted: see [`Scene::insert_native_surface`].
    NativeSurface(NativeSurfacePlaceholder),
    StartLayer(Bounds<ScaledPixels>),
    EndLayer,
    StartGroup {
        effect: GroupEffect,
        content_mask: ContentMask<ScaledPixels>,
        reserved: Option<Bounds<ScaledPixels>>,
    },
    EndGroup,
    WidenGroups(ContentMask<ScaledPixels>),
    StartTextClip,
    EndTextClip,
    /// What follows, until the matching [`PaintOperation::EndReplaced`], was painted under a
    /// content mask that replaced the one around it. `derived` says that it was cut from the
    /// masks inside the subtree that painted it, and not an absolute one such as the viewport's.
    /// A recording put under another content mask cuts the first by that mask and not the second.
    Replaced {
        derived: bool,
    },
    EndReplaced,
}

impl PaintOperation {
    /// What [`Scene::insert`] records for `primitive`: an image keeps its kind, which a replay
    /// puts back as one.
    fn of(primitive: Primitive, glyph: bool) -> PaintOperation {
        match primitive {
            Primitive::PolychromeSprite(sprite) if !glyph => PaintOperation::Image(sprite),
            primitive => PaintOperation::Primitive(primitive),
        }
    }

    /// Whether this is a primitive of a kind that is plain data and is put in a typed vector as it
    /// is, which [`Scene::replay_run`] puts in by the run: the sprites a line of text is made of
    /// and its underlines.
    fn is_bulk_primitive(&self) -> bool {
        matches!(
            self,
            PaintOperation::Primitive(
                Primitive::Underline(_)
                    | Primitive::MonochromeSprite(_)
                    | Primitive::SubpixelSprite(_)
                    | Primitive::PolychromeSprite(_)
            )
        )
    }

    /// Whether the content mask clips the primitive away, which draws nothing: what a painter
    /// records, and an element that is culled does not paint.
    fn is_clipped_away(&self) -> bool {
        match self {
            PaintOperation::Primitive(primitive) => {
                primitive.window_bounds().intersect(&primitive.content_mask().bounds).is_empty()
            }
            PaintOperation::Quad(quad) => quad.window_bounds().intersect(&quad.content_mask.bounds).is_empty(),
            PaintOperation::Caret(caret) => {
                caret.quad.window_bounds().intersect(&caret.quad.content_mask.bounds).is_empty()
            }
            PaintOperation::Image(sprite) => sprite.window_bounds().intersect(&sprite.content_mask.bounds).is_empty(),
            PaintOperation::PendingGlyph(glyph) => glyph.is_clipped_away(),
            PaintOperation::NativeSurface(placeholder) => placeholder.is_clipped_away(),
            _ => false,
        }
    }

    /// Whether `other` is the same kind of operation: what a patch must keep, since the operations
    /// around it are not rebuilt.
    pub(crate) fn same_kind(&self, other: &PaintOperation) -> bool {
        // A glyph that slides into the mask is a sprite where it was a pending glyph, and back.
        if self.is_glyph_slot() && other.is_glyph_slot() {
            return true;
        }
        mem::discriminant(self) == mem::discriminant(other)
    }

    fn is_glyph_slot(&self) -> bool {
        matches!(
            self,
            PaintOperation::PendingGlyph(_)
                | PaintOperation::Primitive(Primitive::MonochromeSprite(_) | Primitive::PolychromeSprite(_))
        )
    }

    /// Whether the operations paint differently, compared field by field through their debug
    /// form: most of what they hold has no equality, and an effect that fades is not a box.
    pub(crate) fn differs_from(&self, other: &PaintOperation) -> bool {
        self.differs(other, true)
    }

    /// [`differs_from`](Self::differs_from) for comparing a recording with the frame built whole, which a
    /// phase change cannot repaint: the `lit` of a caret that the window blinks is only the clock at the
    /// paint there, so it is left out. A patch keeps comparing it, since a caret painted outside the group
    /// it is spliced into is blinked by its painter at the group's replay although it does not say so.
    pub(crate) fn differs_as_built(&self, other: &PaintOperation) -> bool {
        self.differs(other, false)
    }

    fn differs(&self, other: &PaintOperation, window_phase_is_content: bool) -> bool {
        if !self.same_kind(other) {
            return true;
        }
        // Most operations of a root are glyphs, quads and markers that are as they were, and are known to be by
        // their fields: formatting two of them costs a hundred thousand instructions, a root of a hundred
        // operations several million. A kind whose fields are all compared says so either way, and the debug form
        // tells apart only the kinds that are not.
        if let Some(equal) = self.fields_equal(other, window_phase_is_content) {
            return !equal;
        }
        match (self, other) {
            (PaintOperation::NativeSurface(left), PaintOperation::NativeSurface(right)) => {
                !same_debug_form(&PaintedSurface(left), &PaintedSurface(right))
            }
            _ => !same_debug_form(self, other),
        }
    }
}

impl PaintOperation {
    /// Whether the fields of the operations are equal, for a kind whose fields are all compared here: `None` for any
    /// other kind, which the debug form decides. A field that is not equal to itself (a NaN) makes the operations
    /// differ, which at worst has a patch write an operation again.
    fn fields_equal(&self, other: &PaintOperation, window_phase_is_content: bool) -> Option<bool> {
        match (self, other) {
            (PaintOperation::Primitive(Primitive::MonochromeSprite(a)), PaintOperation::Primitive(Primitive::MonochromeSprite(b))) => {
                // Every field of `MonochromeSprite`, in the order it declares them.
                Some(
                    a.order == b.order
                        && a.pad == b.pad
                        && a.bounds == b.bounds
                        && a.content_mask == b.content_mask
                        && a.color == b.color
                        && a.tile == b.tile
                        && a.transformation == b.transformation
                        && a.local_clip == b.local_clip
                        && a.clip_transformation == b.clip_transformation,
                )
            }
            (PaintOperation::Quad(a), PaintOperation::Quad(b)) => Some(quads_equal(a, b)),
            (PaintOperation::Caret(a), PaintOperation::Caret(b)) => {
                Some(
                    quads_equal(&a.quad, &b.quad)
                        && a.blink_anchor == b.blink_anchor
                        && a.layer_allowed == b.layer_allowed
                        && a.painter_blinks == b.painter_blinks
                        && ((!window_phase_is_content && !a.painter_blinks) || a.lit == b.lit),
                )
            }
            (PaintOperation::StartLayer(a), PaintOperation::StartLayer(b)) => Some(a == b),
            (PaintOperation::WidenGroups(a), PaintOperation::WidenGroups(b)) => Some(a == b),
            // Whether the mask was cut from masks inside the subtree is how a recording is put elsewhere. A recording that
            // is put elsewhere has it, and a build at its own place does not: both paint the same, and a patch keeps the
            // recording's.
            (PaintOperation::Replaced { .. }, PaintOperation::Replaced { .. }) => Some(true),
            (PaintOperation::EndLayer, PaintOperation::EndLayer)
            | (PaintOperation::EndGroup, PaintOperation::EndGroup)
            | (PaintOperation::StartTextClip, PaintOperation::StartTextClip)
            | (PaintOperation::EndTextClip, PaintOperation::EndTextClip)
            | (PaintOperation::EndReplaced, PaintOperation::EndReplaced) => Some(true),
            _ => None,
        }
    }
}

/// Every field of `Quad`, in the order it declares them.
fn quads_equal(a: &Quad, b: &Quad) -> bool {
    a.order == b.order
        && a.border_styles == b.border_styles
        && a.bounds == b.bounds
        && a.content_mask == b.content_mask
        && a.background == b.background
        && a.border_colors == b.border_colors
        && a.border_inner_colors == b.border_inner_colors
        && a.corner_radii == b.corner_radii
        && a.corner_radii_y == b.corner_radii_y
        && a.border_widths == b.border_widths
        && a.background_tile == b.background_tile
        && a.transformation == b.transformation
        && a.local_clip == b.local_clip
}

/// What a native surface placeholder paints, which is all of it but the hitbox: a build of the same
/// subtree inserts the hitbox again, with a new id, and a patched frame keeps the old one.
struct PaintedSurface<'a>(&'a NativeSurfacePlaceholder);

impl Debug for PaintedSurface<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let placeholder = self.0;
        write!(
            f,
            "native surface {:?} {:?} {:?} {} {:?} {:?} {}",
            placeholder.surface,
            placeholder.bounds,
            placeholder.content_mask,
            placeholder.opacity,
            placeholder.corner_radius,
            placeholder.overflow,
            placeholder.captures_pointer,
        )
    }
}

/// Whether `left` and `right` have the same debug form, which is formatted for `right` and only
/// compared with as `left` is formatted, so that operations that differ early are not formatted
/// to their end.
fn same_debug_form(left: &impl Debug, right: &impl Debug) -> bool {
    use std::fmt::Write as _;

    struct Compare<'a> {
        rest: &'a str,
        same: bool,
    }
    impl std::fmt::Write for Compare<'_> {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            match self.rest.strip_prefix(text) {
                Some(rest) => {
                    self.rest = rest;
                    Ok(())
                }
                None => {
                    self.same = false;
                    Err(std::fmt::Error)
                }
            }
        }
    }

    let expected = format!("{right:?}");
    let mut compare = Compare { rest: &expected, same: true };
    write!(compare, "{left:?}").ok();
    compare.same && compare.rest.is_empty()
}

/// Where the primitives of one vector came from, for [`sort_items`] to note where it puts them.
struct Placed<'a> {
    /// The operation of each item before the sort.
    inserted: &'a [u32],
    kind: PrimitiveKind,
    slots: &'a mut [OpSlot],
}

fn placed_in(tracker: &mut Option<SlotTracker>, kind: PrimitiveKind) -> Option<Placed<'_>> {
    tracker
        .as_mut()
        .map(|tracker| Placed { inserted: &tracker.inserted[kind as usize], kind, slots: &mut tracker.slots })
}

/// Sorts `items` by `key`, equal keys in the order they were in. The keys are sorted with the
/// index of their item, which is the low half of a number that compares as one, where an item is
/// up to 240 bytes, and each item is moved once, to where its number went. `placed` notes where
/// the primitive of each operation went.
fn sort_items<T>(items: &mut [T], key: impl Fn(&T) -> u128, placed: Option<Placed<'_>>) {
    const INDEX_BITS: u32 = 32;
    const INDEX: u128 = (1 << INDEX_BITS) - 1;
    if items.len() < 2 && placed.is_none() {
        return;
    }
    let mut gather: Vec<u128> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let key = key(item);
            debug_assert!(key >> (128 - INDEX_BITS) == 0, "a key leaves room for the index");
            key << INDEX_BITS | index as u128
        })
        .collect();
    // The numbers of a frame are a dozen sorted runs (a row of a list at a time), which the stable
    // sort finds and merges where the unstable one sorts them over.
    gather.sort();
    if let Some(placed) = placed {
        debug_assert_eq!(items.len(), placed.inserted.len());
        for (to, number) in gather.iter().enumerate() {
            let op = placed.inserted[(number & INDEX) as usize];
            if op != SlotTracker::NO_OP {
                placed.slots[op as usize] = OpSlot::At(placed.kind, to as u32);
            }
        }
    }
    // Moves each item to where `gather` says, a cycle at a time, with no second vector of items: the
    // first of a cycle is held aside while the others are moved one place, and goes in the place left.
    for first in 0..gather.len() {
        let mut to = first;
        let mut from = (mem::replace(&mut gather[to], to as u128) & INDEX) as usize;
        if from == first {
            continue;
        }
        let items = items.as_mut_ptr();
        // SAFETY: `gather` holds each index once, so the cycle is a loop of distinct places of `items`,
        // each read once and written once: `from` is read before it is written (it is the next `to`), the
        // value of `first` is read before the first write, and written where the cycle ends. Nothing in
        // between can panic, so no item is dropped or left twice.
        unsafe {
            let held = std::ptr::read(items.add(first));
            loop {
                std::ptr::copy_nonoverlapping(items.add(from), items.add(to), 1);
                to = from;
                from = (mem::replace(&mut gather[to], to as u128) & INDEX) as usize;
                if from == first {
                    break;
                }
            }
            std::ptr::write(items.add(to), held);
        }
    }
}

/// [`sprite_key`] as a number that compares as the key does: the order, then the index of the
/// texture, then its kind.
fn sprite_sort_key<S: SpriteOrder>(sprite: &S) -> u128 {
    let (order, texture) = sprite.key();
    (order as u128) << 34 | (texture.index as u128) << 2 | texture.kind as u128
}

/// What a sprite is ordered by in [`Scene::finish`].
fn sprite_key<S: SpriteOrder>(sprite: &S) -> (DrawOrder, AtlasTextureId) {
    sprite.key()
}

trait SpriteOrder {
    fn key(&self) -> (DrawOrder, AtlasTextureId);
}

macro_rules! sprite_order {
    ($($sprite:ty),*) => {
        $(impl SpriteOrder for $sprite {
            fn key(&self) -> (DrawOrder, AtlasTextureId) {
                (self.order, self.tile.texture_id)
            }
        })*
    };
}
sprite_order!(MonochromeSprite, SubpixelSprite, PolychromeSprite);

/// Whether the item at `index` sorts strictly after the one before it and before the one after,
/// which puts it where a stable sort of all of the items would, whatever order they were in.
fn key_is_between_neighbors<T, K: Ord>(items: &[T], index: usize, key: impl Fn(&T) -> K) -> bool {
    let key_at = key(&items[index]);
    (index == 0 || key(&items[index - 1]) < key_at) && (index + 1 == items.len() || key_at < key(&items[index + 1]))
}

/// What an operation puts in the typed vectors of a scene.
enum Placement {
    /// Nothing: the content mask clips the primitive away, or the operation is a pending glyph.
    Nowhere,
    /// One primitive of `kind`, ordered against the others by `drawn`.
    Slot {
        kind: PrimitiveKind,
        drawn: Bounds<ScaledPixels>,
    },
    /// Anything else: a mark, a group, a native surface, a quad drawn as strips.
    Other,
}

impl PaintOperation {
    /// What [`Scene::insert_primitive_local`] would do with the primitive this paints, when the
    /// scene it is painted in has no group or text clip open.
    fn placement(&self) -> Placement {
        match self {
            PaintOperation::Primitive(primitive) => primitive_placement(primitive),
            PaintOperation::Quad(quad) => {
                if quad.window_bounds().intersect(&quad.content_mask.bounds).is_empty() {
                    Placement::Nowhere
                } else if border_strips(quad).is_some() {
                    Placement::Other
                } else {
                    primitive_placement(&Primitive::Quad(*quad))
                }
            }
            PaintOperation::Caret(caret) => primitive_placement(&Primitive::Quad(caret.quad)),
            PaintOperation::Image(sprite) => primitive_placement(&Primitive::PolychromeSprite(*sprite)),
            PaintOperation::PendingGlyph(_) => Placement::Nowhere,
            _ => Placement::Other,
        }
    }
}

fn primitive_placement(primitive: &Primitive) -> Placement {
    let mask = primitive.content_mask().bounds;
    let clipped = primitive.window_bounds().intersect(&mask);
    let drawn = match primitive {
        Primitive::Shadow(shadow) => shadow.drawn_bounds().intersect(&mask),
        _ => clipped,
    };
    if clipped.is_empty() || drawn.is_empty() {
        Placement::Nowhere
    } else {
        Placement::Slot { kind: primitive.kind(), drawn }
    }
}

/// Where an operation draws, for the damage of a picture (see [`crate::window::damage`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Extent {
    /// Nothing: the content mask clips the primitive away, or it is a pending glyph.
    Nowhere,
    /// Pixels inside this area, in window space and device pixels, and none outside it.
    Area(Bounds<ScaledPixels>),
    /// A mark (a layer, a mask, a text clip): it draws nothing, and sets how the primitives around it
    /// are ordered and clipped.
    Mark,
    /// A group, a native surface or a surface of video frames: what it does to the pixels is not a box.
    Unknown,
}

impl PaintOperation {
    pub(crate) fn extent(&self) -> Extent {
        match self {
            PaintOperation::Primitive(Primitive::Surface(_)) => Extent::Unknown,
            PaintOperation::Primitive(primitive) => slot_extent(primitive_placement(primitive)),
            // A quad that is drawn as strips draws inside the box it is a part of.
            PaintOperation::Quad(quad) => {
                let clipped = quad.window_bounds().intersect(&quad.content_mask.bounds);
                if clipped.is_empty() { Extent::Nowhere } else { Extent::Area(clipped) }
            }
            PaintOperation::Caret(caret) => {
                let clipped = caret.quad.window_bounds().intersect(&caret.quad.content_mask.bounds);
                if clipped.is_empty() { Extent::Nowhere } else { Extent::Area(clipped) }
            }
            PaintOperation::Image(sprite) => slot_extent(primitive_placement(&Primitive::PolychromeSprite(*sprite))),
            PaintOperation::PendingGlyph(_) => Extent::Nowhere,
            PaintOperation::NativeSurface(_) | PaintOperation::StartGroup { .. } | PaintOperation::EndGroup => Extent::Unknown,
            PaintOperation::StartLayer(_)
            | PaintOperation::EndLayer
            | PaintOperation::WidenGroups(_)
            | PaintOperation::StartTextClip
            | PaintOperation::EndTextClip
            | PaintOperation::Replaced { .. }
            | PaintOperation::EndReplaced => Extent::Mark,
        }
    }
}

/// Where recorded operations draw or open a layer, as one box in the space they were recorded in, so that whether a
/// translate puts every one of them outside a clip is told without translating them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RecordedReach {
    /// A group, a widening of the groups, a native surface, a surface, or a mask that replaces the one around it:
    /// where it ends up is not told by a box.
    Unsaid,
    /// Every operation is clipped away or a mark that has no box.
    Nothing,
    Area(Bounds<ScaledPixels>),
}

impl RecordedReach {
    pub(crate) fn of(operations: &[PaintOperation]) -> Self {
        let mut reach = RecordedReach::Nothing;
        // As a translate tracks it: what is under a mask that replaced the one around is cut by the clip only if
        // that mask was cut from the masks inside the recording.
        let mut clipping: Vec<bool> = Vec::new();
        for operation in operations {
            let area = match operation {
                PaintOperation::Replaced { derived } => {
                    clipping.push(*derived);
                    continue;
                }
                PaintOperation::EndReplaced => {
                    clipping.pop();
                    continue;
                }
                // A layer that is not clipped away is put in the draw order, which what it holds overlapping is
                // ordered by, so it counts as drawing where it is.
                PaintOperation::StartLayer(bounds) if !bounds.is_empty() => *bounds,
                // It unions its bounds, empty or not, into the content mask of every open group, so the box it was
                // recorded with is not the place it is felt at.
                PaintOperation::WidenGroups(_) => return RecordedReach::Unsaid,
                operation => match operation.extent() {
                    Extent::Unknown => return RecordedReach::Unsaid,
                    Extent::Nowhere | Extent::Mark => continue,
                    Extent::Area(area) => area,
                },
            };
            if !clipping.last().copied().unwrap_or(true) {
                return RecordedReach::Unsaid;
            }
            reach = match reach {
                RecordedReach::Area(held) => RecordedReach::Area(held.union(&area)),
                _ => RecordedReach::Area(area),
            };
        }
        reach
    }

    /// Whether the operations put `delta` away and cut by `clip` (see [`TranslatedOperations`]) are all clipped
    /// away or marks: a translate of them then writes what it finds. It is told with a pixel to spare, which only
    /// leaves out an operation that a rounding could have kept.
    pub(crate) fn is_clipped_away_by(&self, delta: Point<ScaledPixels>, clip: &ReplayClip) -> bool {
        match self {
            RecordedReach::Unsaid => false,
            RecordedReach::Nothing => true,
            RecordedReach::Area(area) => {
                let moved = Bounds::new(area.origin + delta, area.size);
                moved.intersect(&clip.snapped.dilate(ScaledPixels(1.))).is_empty()
            }
        }
    }
}

impl PaintOperation {
    /// Whether the operation draws nothing, opens no layer that a primitive is ordered by, and widens no group (any
    /// `WidenGroups` does, an empty box too: it still unions its origin into the groups' content masks): what the
    /// frame holds of a root that a translate leaves unwritten.
    pub(crate) fn changes_no_pixel_or_order(&self) -> bool {
        match self {
            PaintOperation::StartLayer(bounds) => bounds.is_empty(),
            PaintOperation::WidenGroups(_) => false,
            operation => matches!(operation.extent(), Extent::Nowhere | Extent::Mark),
        }
    }
}

fn slot_extent(placement: Placement) -> Extent {
    match placement {
        Placement::Nowhere => Extent::Nowhere,
        Placement::Slot { drawn, .. } => Extent::Area(drawn),
        Placement::Other => Extent::Unknown,
    }
}

impl Scene {
    /// How many times the scene was cleared since it was made.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the scene holds something whose pixels are not a function of its primitives drawn
    /// inside a box: an effect group (which reads and writes the picture around it), a native
    /// surface or a surface of video frames.
    pub(crate) fn has_unboxed_content(&self) -> bool {
        !self.groups.is_empty() || !self.native_surfaces.is_empty() || !self.surfaces.is_empty()
    }
}

/// The four rectangles a quad with no background is drawn as, around its empty interior, so that
/// the shader does not shade every transparent pixel inside a large outline; none when it is
/// drawn whole.
pub(crate) fn border_strips(quad: &Quad) -> Option<[Bounds<ScaledPixels>; 4]> {
    // Without a border there is nothing to cut around: a transparent quad that has none is the
    // background `Style::keep_transparent_background` keeps, and it stays one operation that a
    // patch can write a colour over.
    if !quad.background.is_transparent() || !quad.border_widths.any(|width| width.0 > 0.) {
        return None;
    }
    let outer_bounds = quad.bounds;
    let inner_bounds = largest_border_interior(quad);

    // A strip narrows the mask to a different rectangle, which would drop the mask's rounded
    // corners, so a rounded mask paints the whole quad.
    // The strips are cut out of the window-space mask, which is the quad's own space only
    // when nothing transforms it.
    if inner_bounds.is_empty()
        || quad.content_mask.corner_radii != Corners::default()
        || quad.transformation != TransformationMatrix::unit()
    {
        return None;
    }

    Some([
        // Top
        Bounds::from_corners(
            outer_bounds.origin,
            point(outer_bounds.right(), inner_bounds.top()),
        ),
        // Bottom
        Bounds::from_corners(
            point(outer_bounds.left(), inner_bounds.bottom()),
            outer_bounds.bottom_right(),
        ),
        // Left
        Bounds::from_corners(
            point(outer_bounds.left(), inner_bounds.top()),
            inner_bounds.bottom_left(),
        ),
        // Right
        Bounds::from_corners(
            inner_bounds.top_right(),
            point(outer_bounds.right(), inner_bounds.bottom()),
        ),
    ])
}

fn largest_border_interior(quad: &Quad) -> Bounds<ScaledPixels> {
    let horizontal = &quad.corner_radii;
    let vertical = CornerRadii {
        x: quad.corner_radii,
        y: quad.corner_radii_y,
    }
    .explicit_y();
    let widths = &quad.border_widths;
    // How far in from each edge a rounded corner reaches: the vertical radius from the top and
    // bottom, the horizontal one from the left and right.
    let edge_radii = Edges {
        top: vertical.top_left.max(vertical.top_right),
        right: horizontal.top_right.max(horizontal.bottom_right),
        bottom: vertical.bottom_left.max(vertical.bottom_right),
        left: horizontal.top_left.max(horizontal.bottom_left),
    };

    let antialias_inset = point(ScaledPixels(1.0), ScaledPixels(1.0));
    let inset_bounds = |top_left_inset, bottom_right_inset| {
        Bounds::from_corners(
            quad.bounds.origin + top_left_inset + antialias_inset,
            quad.bounds.bottom_right() - bottom_right_inset - antialias_inset,
        )
    };

    // Rounded corners need only be excluded on one axis. Either candidate
    // is empty of border pixels, so use the larger interior.
    let horizontal_band = inset_bounds(
        point(widths.left, widths.top.max(edge_radii.top)),
        point(widths.right, widths.bottom.max(edge_radii.bottom)),
    );
    let vertical_band = inset_bounds(
        point(widths.left.max(edge_radii.left), widths.top),
        point(widths.right.max(edge_radii.right), widths.bottom),
    );

    let area = |bounds: &Bounds<ScaledPixels>| {
        bounds.size.width.0.max(0.) * bounds.size.height.0.max(0.)
    };
    if area(&horizontal_band) >= area(&vertical_band) {
        horizontal_band
    } else {
        vertical_band
    }
}

/// Where a group can paint: what its content mask lets through, grown by what its filters spread.
pub(crate) fn group_reach(mask: Bounds<ScaledPixels>, filters: &[ResolvedFilter]) -> Bounds<ScaledPixels> {
    let margin = filter_margin(filters);
    mask.extend(Edges {
        top: ScaledPixels(margin.top),
        right: ScaledPixels(margin.right),
        bottom: ScaledPixels(margin.bottom),
        left: ScaledPixels(margin.left),
    })
}

/// Keeps a group's bounds to what can show: what the content mask lets through, plus what the
/// filters spread before it is cut, and never beyond what a texture can hold.
fn limit_group_bounds(
    bounds: Bounds<ScaledPixels>,
    content_mask: &ContentMask<ScaledPixels>,
    filters: &[ResolvedFilter],
) -> Option<Bounds<ScaledPixels>> {
    let reach = group_reach(content_mask.bounds, filters);
    let mut limited = bounds.intersect(&reach);
    if limited.is_empty() {
        return None;
    }
    limited.size.width = ScaledPixels(limited.size.width.0.min(MAX_GROUP_EXTENT));
    limited.size.height = ScaledPixels(limited.size.height.0.min(MAX_GROUP_EXTENT));
    Some(limited)
}

#[derive(Clone, Debug)]
#[expect(missing_docs)]
pub enum Primitive {
    Shadow(Shadow),
    Quad(Quad),
    Path(Path<ScaledPixels>),
    Underline(Underline),
    MonochromeSprite(MonochromeSprite),
    SubpixelSprite(SubpixelSprite),
    PolychromeSprite(PolychromeSprite),
    Surface(PaintSurface),
}

#[expect(missing_docs)]
impl Primitive {
    pub(crate) fn kind(&self) -> PrimitiveKind {
        match self {
            Primitive::Shadow(_) => PrimitiveKind::Shadow,
            Primitive::Quad(_) => PrimitiveKind::Quad,
            Primitive::Path(_) => PrimitiveKind::Path,
            Primitive::Underline(_) => PrimitiveKind::Underline,
            Primitive::MonochromeSprite(_) => PrimitiveKind::MonochromeSprite,
            Primitive::SubpixelSprite(_) => PrimitiveKind::SubpixelSprite,
            Primitive::PolychromeSprite(_) => PrimitiveKind::PolychromeSprite,
            Primitive::Surface(_) => PrimitiveKind::Surface,
        }
    }

    pub fn bounds(&self) -> &Bounds<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.bounds,
            Primitive::Quad(quad) => &quad.bounds,
            Primitive::Path(path) => &path.bounds,
            Primitive::Underline(underline) => &underline.bounds,
            Primitive::MonochromeSprite(sprite) => &sprite.bounds,
            Primitive::SubpixelSprite(sprite) => &sprite.bounds,
            Primitive::PolychromeSprite(sprite) => &sprite.bounds,
            Primitive::Surface(surface) => &surface.bounds,
        }
    }

    /// The area the primitive covers in the window: its bounds, or for a primitive with a
    /// transformation the bounding box of the bounds after it.
    pub fn window_bounds(&self) -> Bounds<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => shadow.window_bounds(),
            Primitive::Quad(quad) => quad.window_bounds(),
            Primitive::Underline(underline) => underline.window_bounds(),
            Primitive::MonochromeSprite(sprite) => sprite.window_bounds(),
            Primitive::SubpixelSprite(sprite) => {
                transformed_bounds(&sprite.transformation, sprite.bounds)
            }
            Primitive::PolychromeSprite(sprite) => sprite.window_bounds(),
            Primitive::Surface(surface) => surface.window_bounds(),
            Primitive::Path(_) => *self.bounds(),
        }
    }

    /// The area the primitive draws in the window: [`Primitive::window_bounds`], and for a shadow
    /// the blur around it.
    pub fn drawn_bounds(&self) -> Bounds<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => shadow.drawn_bounds(),
            _ => self.window_bounds(),
        }
    }

    /// Scales the primitive's alpha, as a group's opacity does when it is drawn flat.
    pub fn apply_opacity(&mut self, opacity: f32) {
        match self {
            Primitive::Shadow(shadow) => shadow.color = shadow.color.opacity(opacity),
            Primitive::Quad(quad) => {
                quad.background = quad.background.opacity(opacity);
                quad.border_colors = quad.border_colors.map(|color| color.opacity(opacity));
                quad.border_inner_colors =
                    quad.border_inner_colors.map(|color| color.opacity(opacity));
            }
            Primitive::Path(path) => path.color = path.color.opacity(opacity),
            Primitive::Underline(underline) => {
                underline.color = underline.color.opacity(opacity)
            }
            Primitive::MonochromeSprite(sprite) => sprite.color = sprite.color.opacity(opacity),
            Primitive::SubpixelSprite(sprite) => sprite.color = sprite.color.opacity(opacity),
            Primitive::PolychromeSprite(sprite) => sprite.opacity *= opacity,
            Primitive::Surface(_) => {}
        }
    }

    /// A glyph as it counts for a text clip: opaque, so it masks by its shape alone.
    fn as_glyph_mask(&self) -> Option<Primitive> {
        match self {
            Primitive::MonochromeSprite(sprite) => {
                let mut sprite = *sprite;
                sprite.color = Hsla {
                    h: 0.,
                    s: 0.,
                    l: 1.,
                    a: 1.,
                };
                Some(Primitive::MonochromeSprite(sprite))
            }
            Primitive::SubpixelSprite(sprite) => {
                let mut sprite = *sprite;
                sprite.color = Hsla {
                    h: 0.,
                    s: 0.,
                    l: 1.,
                    a: 1.,
                };
                Some(Primitive::SubpixelSprite(sprite))
            }
            Primitive::PolychromeSprite(sprite) => Some(Primitive::PolychromeSprite(*sprite)),
            _ => None,
        }
    }

    /// Makes `self` a copy of `source`, which is a copy of the primitive's bytes when both are of
    /// one kind and `Copy`, where `clone` builds a temporary first.
    fn copy_from(&mut self, source: &Primitive) {
        match (&mut *self, source) {
            (Primitive::Shadow(held), Primitive::Shadow(source)) => *held = *source,
            (Primitive::Quad(held), Primitive::Quad(source)) => *held = *source,
            (Primitive::Underline(held), Primitive::Underline(source)) => *held = *source,
            (Primitive::MonochromeSprite(held), Primitive::MonochromeSprite(source)) => *held = *source,
            (Primitive::SubpixelSprite(held), Primitive::SubpixelSprite(source)) => *held = *source,
            (Primitive::PolychromeSprite(held), Primitive::PolychromeSprite(source)) => *held = *source,
            _ => *self = source.clone(),
        }
    }

    /// Moves the primitive by `delta`, the way a painter that painted it there would have put it
    /// where it ends up on screen.
    fn translate_replayed(&mut self, delta: Point<ScaledPixels>) {
        match self {
            Primitive::Shadow(shadow) => shadow.translate(delta),
            Primitive::Quad(quad) => quad.translate(delta),
            Primitive::Path(path) => path.translate(delta),
            Primitive::Underline(underline) => underline.translate(delta),
            Primitive::MonochromeSprite(sprite) => sprite.translate(delta),
            Primitive::SubpixelSprite(sprite) => sprite.translate(delta),
            Primitive::PolychromeSprite(sprite) => sprite.translate(delta),
            Primitive::Surface(surface) => surface.translate(delta),
        }
    }

    /// Cuts the primitive by `clip`, as painting under it would have.
    fn clip_to(&mut self, clip: &ReplayClip) {
        match self {
            Primitive::Path(path) => clip_mask(&mut path.content_mask, &clip.plain),
            Primitive::Shadow(shadow) => clip_mask(&mut shadow.content_mask, &clip.snapped),
            Primitive::Quad(quad) => clip_mask(&mut quad.content_mask, &clip.snapped),
            Primitive::Underline(underline) => {
                clip_mask(&mut underline.content_mask, &clip.snapped)
            }
            Primitive::MonochromeSprite(sprite) => {
                clip_mask(&mut sprite.content_mask, &clip.snapped)
            }
            Primitive::SubpixelSprite(sprite) => {
                clip_mask(&mut sprite.content_mask, &clip.snapped)
            }
            Primitive::PolychromeSprite(sprite) => {
                clip_mask(&mut sprite.content_mask, &clip.snapped)
            }
            Primitive::Surface(surface) => clip_mask(&mut surface.content_mask, &clip.snapped),
        }
    }

    fn content_mask_mut(&mut self) -> &mut ContentMask<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &mut shadow.content_mask,
            Primitive::Quad(quad) => &mut quad.content_mask,
            Primitive::Path(path) => &mut path.content_mask,
            Primitive::Underline(underline) => &mut underline.content_mask,
            Primitive::MonochromeSprite(sprite) => &mut sprite.content_mask,
            Primitive::SubpixelSprite(sprite) => &mut sprite.content_mask,
            Primitive::PolychromeSprite(sprite) => &mut sprite.content_mask,
            Primitive::Surface(surface) => &mut surface.content_mask,
        }
    }

    pub fn content_mask(&self) -> &ContentMask<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.content_mask,
            Primitive::Quad(quad) => &quad.content_mask,
            Primitive::Path(path) => &path.content_mask,
            Primitive::Underline(underline) => &underline.content_mask,
            Primitive::MonochromeSprite(sprite) => &sprite.content_mask,
            Primitive::SubpixelSprite(sprite) => &sprite.content_mask,
            Primitive::PolychromeSprite(sprite) => &sprite.content_mask,
            Primitive::Surface(surface) => &surface.content_mask,
        }
    }
}


/// The content mask around the place a recording is put in, in device pixels, as the painters
/// that made the recording would have cut it: `snapped` is what most of them cut by (the mask
/// grown to whole pixels), and `plain` what a path is cut by (the mask scaled).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReplayClip {
    pub(crate) snapped: Bounds<ScaledPixels>,
    pub(crate) plain: Bounds<ScaledPixels>,
}

/// The shortest run of recorded primitives that is put in at once: a shorter one does not pay for
/// looking for it.
const BULK_RUN_MIN: usize = 4;

/// The last mask [`clip_mask`] cut and what it made of it, for a run of primitives that share a
/// mask, as the glyphs of a line of text do. Masks are compared by their bits, so that a mask
/// that only equals the last one (`0.0` and `-0.0`) is cut, and shows what it would have shown.
#[derive(Default)]
struct ClipMemo {
    last: Option<([u32; 12], ContentMask<ScaledPixels>)>,
}

impl ClipMemo {
    fn cut(&mut self, mask: &mut ContentMask<ScaledPixels>, clip: &Bounds<ScaledPixels>) {
        let bits = mask_bits(mask);
        match &self.last {
            Some((before, after)) if *before == bits => *mask = *after,
            _ => {
                clip_mask(mask, clip);
                self.last = Some((bits, *mask));
            }
        }
    }
}

fn mask_bits(mask: &ContentMask<ScaledPixels>) -> [u32; 12] {
    let corners = |corners: &Corners<ScaledPixels>| {
        [corners.top_left.0.to_bits(), corners.top_right.0.to_bits(), corners.bottom_right.0.to_bits(), corners.bottom_left.0.to_bits()]
    };
    let [a, b, c, d] = corners(&mask.corner_radii);
    let [e, f, g, h] = corners(&mask.corner_radii_y);
    [
        mask.bounds.origin.x.0.to_bits(),
        mask.bounds.origin.y.0.to_bits(),
        mask.bounds.size.width.0.to_bits(),
        mask.bounds.size.height.0.to_bits(),
        a, b, c, d, e, f, g, h,
    ]
}

/// Recorded operations `delta` away from where they were recorded, clipped by `clip`: what
/// [`Scene::replay_translated`] puts into a scene, one operation at a time.
pub(crate) struct TranslatedOperations<'a> {
    operations: std::slice::Iter<'a, PaintOperation>,
    delta: Point<ScaledPixels>,
    clip: &'a ReplayClip,
    /// The masks that replaced the one around them in the recording are not cut by the one
    /// around the place the recording is put, unless they were cut from the masks inside it.
    /// Whether what is put now is cut by `clip`: inside a mask that replaced the one around
    /// it, until one that was cut from the masks inside the recording (a box handed to a
    /// stacking context inside it, painted under the mask it was handed over with) replaces
    /// that in turn.
    clipping: Vec<bool>,
}

impl<'a> TranslatedOperations<'a> {
    pub(crate) fn new(operations: &'a [PaintOperation], delta: Point<ScaledPixels>, clip: &'a ReplayClip) -> Self {
        Self { operations: operations.iter(), delta, clip, clipping: Vec::new() }
    }
}

impl TranslatedOperations<'_> {
    /// Puts what is left of the operations into `scene`, which is what iterating them and
    /// replaying each does, except that a primitive is built where the scene takes it from and not
    /// passed through an operation, which is a copy of it for each step.
    fn replay_into(mut self, scene: &mut Scene) {
        let mut memo = ClipMemo::default();
        loop {
            if scene.can_replay_runs() {
                let rest = self.operations.as_slice();
                let run = rest.iter().take_while(|operation| operation.is_bulk_primitive()).count();
                if run >= BULK_RUN_MIN {
                    let clipped = self.clipping.last().copied().unwrap_or(true);
                    scene.replay_run(&rest[..run], self.delta, self.clip, clipped, &mut memo);
                    self.operations = rest[run..].iter();
                    continue;
                }
            }
            let Some(operation) = self.operations.next() else { break };
            match operation {
                PaintOperation::Primitive(primitive) => {
                    scene.replay_primitive_moved(primitive, |moved| self.translate_primitive(moved));
                }
                operation => scene.replay_operation(&self.translate(operation)),
            }
        }
    }

    /// Writes the operations over `slots`, one for each, which is what iterating them into the
    /// slots does without the vector the iteration would collect.
    pub(crate) fn overwrite(mut self, slots: &mut [PaintOperation]) {
        for slot in slots {
            let Some(operation) = self.operations.next() else { break };
            match (operation, &mut *slot) {
                // The same kind of primitive as the slot held is copied over it and moved there.
                (PaintOperation::Primitive(primitive), PaintOperation::Primitive(held)) => {
                    held.copy_from(primitive);
                    self.translate_primitive(held);
                }
                (operation, slot) => *slot = self.translate(operation),
            }
        }
    }

    fn translate_primitive(&self, primitive: &mut Primitive) {
        primitive.translate_replayed(self.delta);
        if self.clipping.last().copied().unwrap_or(true) {
            primitive.clip_to(self.clip);
        }
    }

    fn translated_primitive(&self, primitive: &Primitive) -> Primitive {
        let mut primitive = primitive.clone();
        self.translate_primitive(&mut primitive);
        primitive
    }

    fn translate(&mut self, operation: &PaintOperation) -> PaintOperation {
        let (delta, clip) = (self.delta, self.clip);
        let clipped = self.clipping.last().copied().unwrap_or(true);
        match operation {
            PaintOperation::Primitive(primitive) => {
                PaintOperation::Primitive(self.translated_primitive(primitive))
            }
            PaintOperation::Quad(quad) => {
                let mut quad = *quad;
                quad.translate(delta);
                if clipped {
                    clip_mask(&mut quad.content_mask, &clip.snapped);
                }
                PaintOperation::Quad(quad)
            }
            PaintOperation::Caret(caret) => {
                let mut caret = *caret;
                caret.quad.translate(delta);
                if clipped {
                    clip_mask(&mut caret.quad.content_mask, &clip.snapped);
                }
                PaintOperation::Caret(caret)
            }
            PaintOperation::Image(sprite) => {
                let mut sprite = *sprite;
                sprite.translate(delta);
                if clipped {
                    clip_mask(&mut sprite.content_mask, &clip.snapped);
                }
                PaintOperation::Image(sprite)
            }
            PaintOperation::PendingGlyph(glyph) => {
                let mut glyph = glyph.clone();
                glyph.translate(delta);
                if clipped {
                    clip_mask(&mut glyph.content_mask, &clip.snapped);
                }
                PaintOperation::PendingGlyph(glyph)
            }
            PaintOperation::NativeSurface(placeholder) => {
                let mut placeholder = placeholder.clone();
                placeholder.translate(delta);
                if clipped {
                    clip_mask(&mut placeholder.content_mask, &clip.snapped);
                }
                PaintOperation::NativeSurface(placeholder)
            }
            PaintOperation::StartLayer(bounds) => {
                let mut bounds = *bounds;
                translate_bounds(&mut bounds, delta);
                if clipped {
                    bounds = bounds.intersect(&clip.snapped);
                }
                PaintOperation::StartLayer(bounds)
            }
            PaintOperation::StartGroup {
                effect,
                content_mask,
                reserved,
            } => {
                let mut effect = effect.clone();
                // The group of an exact clip has no box of its own: its effect is a default.
                if !effect.exact_clip {
                    effect.translate(delta);
                }
                let mut content_mask = *content_mask;
                translate_mask(&mut content_mask, delta);
                if clipped {
                    clip_mask(&mut content_mask, &clip.snapped);
                }
                let reserved = reserved.map(|mut bounds| {
                    translate_bounds(&mut bounds, delta);
                    bounds
                });
                PaintOperation::StartGroup { effect, content_mask, reserved }
            }
            PaintOperation::WidenGroups(escaped) => {
                let mut escaped = *escaped;
                translate_mask(&mut escaped, delta);
                if clipped {
                    clip_mask(&mut escaped, &clip.snapped);
                }
                PaintOperation::WidenGroups(escaped)
            }
            PaintOperation::Replaced { derived } => {
                self.clipping.push(*derived);
                PaintOperation::Replaced { derived: *derived }
            }
            PaintOperation::EndReplaced => {
                self.clipping.pop();
                PaintOperation::EndReplaced
            }
            PaintOperation::EndLayer => PaintOperation::EndLayer,
            PaintOperation::EndGroup => PaintOperation::EndGroup,
            PaintOperation::StartTextClip => PaintOperation::StartTextClip,
            PaintOperation::EndTextClip => PaintOperation::EndTextClip,
        }
    }
}

impl Iterator for TranslatedOperations<'_> {
    type Item = PaintOperation;

    fn next(&mut self) -> Option<PaintOperation> {
        let operation = self.operations.next()?;
        Some(self.translate(operation))
    }
}

/// A primitive of the scene, which a replay under a rounded content mask paints under the rectangle of
/// it.
pub(crate) trait Cut {
    /// Where the primitive paints, with what it spreads past its bounds.
    fn reach(&self) -> Bounds<ScaledPixels>;
    fn mask(&mut self) -> &mut ContentMask<ScaledPixels>;
    fn mask_ref(&self) -> &ContentMask<ScaledPixels>;
    fn order(&self) -> DrawOrder;
    fn set_order(&mut self, order: DrawOrder);
}

macro_rules! cut {
    ($($primitive:ty),*) => {$(
        impl Cut for $primitive {
            fn reach(&self) -> Bounds<ScaledPixels> {
                self.bounds
            }
            fn mask(&mut self) -> &mut ContentMask<ScaledPixels> {
                &mut self.content_mask
            }
            fn mask_ref(&self) -> &ContentMask<ScaledPixels> {
                &self.content_mask
            }
            fn order(&self) -> DrawOrder {
                self.order
            }
            fn set_order(&mut self, order: DrawOrder) {
                self.order = order;
            }
        }
    )*};
}

cut!(Quad, Underline, MonochromeSprite, SubpixelSprite, PolychromeSprite, Path<ScaledPixels>);

impl Cut for Shadow {
    // The shader draws a shadow out to three times its blur radius.
    fn reach(&self) -> Bounds<ScaledPixels> {
        self.bounds.dilate(self.blur_radius * 3.)
    }
    fn mask(&mut self) -> &mut ContentMask<ScaledPixels> {
        &mut self.content_mask
    }
    fn mask_ref(&self) -> &ContentMask<ScaledPixels> {
        &self.content_mask
    }
    fn order(&self) -> DrawOrder {
        self.order
    }
    fn set_order(&mut self, order: DrawOrder) {
        self.order = order;
    }
}

impl ContentMask<ScaledPixels> {
    fn has_arcs(&self) -> bool {
        self.corner_radii != Corners::default() || self.corner_radii_y != Corners::default()
    }
}

/// `mask` without its radii where `reach` is clear of every corner of it: painting under that mask
/// and under its rectangle make the same pixels, and a replay paints under the rectangle. A
/// primitive that reaches a corner keeps its radii, so that a replay that put one there shows as a
/// difference.
pub(crate) fn without_arcs_if_clear(mask: &mut ContentMask<ScaledPixels>, reach: Bounds<ScaledPixels>) {
    let pixels = |value: ScaledPixels| crate::px(value.0);
    let in_pixels = |bounds: Bounds<ScaledPixels>| {
        Bounds::new(
            crate::point(pixels(bounds.origin.x), pixels(bounds.origin.y)),
            crate::size(pixels(bounds.size.width), pixels(bounds.size.height)),
        )
    };
    let rounded = ContentMask {
        bounds: in_pixels(mask.bounds),
        corner_radii: mask.corner_radii.map(|radius| pixels(*radius)),
        corner_radii_y: mask.corner_radii_y.map(|radius| pixels(*radius)),
    };
    if rounded.is_rounded() && rounded.is_clear_of_rounded_corners(in_pixels(reach)) {
        mask.corner_radii = Corners::default();
        mask.corner_radii_y = Corners::default();
    }
}

/// Cuts `mask` by the plain rectangle `clip`, as [`ContentMask::intersect`] does: a rounded corner
/// stays where the result still has the corner.
fn clip_mask(mask: &mut ContentMask<ScaledPixels>, clip: &Bounds<ScaledPixels>) {
    let bounds = mask.bounds.intersect(clip);
    let keep = |anchor: Anchor| !bounds.is_empty() && mask.bounds.corner(anchor) == bounds.corner(anchor);
    let radii = |corners: &Corners<ScaledPixels>| Corners {
        top_left: if keep(Anchor::TopLeft) { corners.top_left } else { ScaledPixels(0.) },
        top_right: if keep(Anchor::TopRight) { corners.top_right } else { ScaledPixels(0.) },
        bottom_right: if keep(Anchor::BottomRight) {
            corners.bottom_right
        } else {
            ScaledPixels(0.)
        },
        bottom_left: if keep(Anchor::BottomLeft) { corners.bottom_left } else { ScaledPixels(0.) },
    };
    let corner_radii = radii(&mask.corner_radii);
    let corner_radii_y = radii(&mask.corner_radii_y);
    *mask = ContentMask {
        bounds,
        corner_radii,
        corner_radii_y,
    };
}

/// Moves what `transformation` draws by `delta`, when it is not the unit matrix. A primitive with
/// one has its bounds and its local clip in its own space, which `delta` does not concern.
fn move_through(transformation: &mut TransformationMatrix, delta: Point<ScaledPixels>) -> bool {
    if *transformation == TransformationMatrix::unit() {
        return false;
    }
    *transformation = transformation.moved_by([delta.x.0, delta.y.0]);
    true
}

/// Moves the window the clip of a sprite drawn untransformed is found through (see
/// [`MonochromeSprite::clip_transformation`]) by `delta`: the sprite's bounds moved by it, so a
/// window position is that much further along than the position it had in the clip's space.
fn move_clip_through(clip_transformation: &mut TransformationMatrix, delta: Point<ScaledPixels>) {
    if *clip_transformation == TransformationMatrix::unit() {
        return;
    }
    *clip_transformation = clip_transformation.with_input_moved_by([delta.x.0, delta.y.0]);
}

fn translate_bounds(bounds: &mut Bounds<ScaledPixels>, delta: Point<ScaledPixels>) {
    bounds.origin = bounds.origin + delta;
}

fn translate_mask(mask: &mut ContentMask<ScaledPixels>, delta: Point<ScaledPixels>) {
    translate_bounds(&mut mask.bounds, delta);
}

#[expect(missing_docs)]
impl Quad {
    /// A quad with a transformation is moved through it: its bounds and the tile origin are in
    /// its own space, which `delta` does not concern.
    pub fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if move_through(&mut self.transformation, delta) {
            return;
        }
        translate_bounds(&mut self.bounds, delta);
        if self.background_tile.width > 0. {
            self.background_tile.origin_x += delta.x.0;
            self.background_tile.origin_y += delta.y.0;
        }
    }
}

impl Shadow {
    pub(crate) fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if move_through(&mut self.transformation, delta) {
            return;
        }
        translate_bounds(&mut self.bounds, delta);
        translate_bounds(&mut self.element_bounds, delta);
    }

    /// The area of the shadow's rectangle in the window; the blur beyond it is not counted, see
    /// [`Shadow::drawn_bounds`] for that.
    pub fn window_bounds(&self) -> Bounds<ScaledPixels> {
        transformed_bounds(&self.transformation, self.bounds)
    }

    /// The area the shader draws in the window. An outer shadow is drawn over its rectangle grown
    /// by the gaussian tail on every side, and an inset one over the box of its element, which
    /// the hole it is the complement of need not cover.
    pub fn drawn_bounds(&self) -> Bounds<ScaledPixels> {
        if self.inset != 0 {
            return transformed_bounds(&self.transformation, self.element_bounds);
        }
        // `shadow_vertex` in the shaders leaves this much room around the rectangle.
        let tail = ScaledPixels(SHADOW_TAIL_SIGMAS * self.blur_radius.0);
        transformed_bounds(&self.transformation, self.bounds.dilate(tail))
    }
}

/// How many times the blur radius a shadow is drawn beyond its rectangle, which is as far as the
/// fragment shader integrates the gaussian. The shadow vertex shaders repeat it, so change them together.
const SHADOW_TAIL_SIGMAS: f32 = 3.;

impl Underline {
    pub(crate) fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if !move_through(&mut self.transformation, delta) {
            translate_bounds(&mut self.bounds, delta);
        }
    }

    /// The area the underline covers in the window, see [`Primitive::window_bounds`].
    pub fn window_bounds(&self) -> Bounds<ScaledPixels> {
        transformed_bounds(&self.transformation, self.bounds)
    }
}

impl MonochromeSprite {
    fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if !move_through(&mut self.transformation, delta) {
            translate_bounds(&mut self.bounds, delta);
            move_clip_through(&mut self.clip_transformation, delta);
        }
    }

    /// The area the sprite covers in the window, see [`Primitive::window_bounds`].
    pub fn window_bounds(&self) -> Bounds<ScaledPixels> {
        transformed_bounds(&self.transformation, self.bounds)
    }
}

impl SubpixelSprite {
    fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if !move_through(&mut self.transformation, delta) {
            translate_bounds(&mut self.bounds, delta);
        }
    }
}

impl PolychromeSprite {
    pub(crate) fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if !move_through(&mut self.transformation, delta) {
            translate_bounds(&mut self.bounds, delta);
            move_clip_through(&mut self.clip_transformation, delta);
        }
    }

    /// The area the sprite covers in the window, see [`Primitive::window_bounds`].
    pub fn window_bounds(&self) -> Bounds<ScaledPixels> {
        transformed_bounds(&self.transformation, self.bounds)
    }
}

impl PaintSurface {
    fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if !move_through(&mut self.transformation, delta) {
            translate_bounds(&mut self.bounds, delta);
        }
    }

    /// The area the surface covers in the window, see [`Primitive::window_bounds`].
    pub fn window_bounds(&self) -> Bounds<ScaledPixels> {
        transformed_bounds(&self.transformation, self.bounds)
    }
}

/// The triangles of a path (three vertices each), cut to where `matrix` puts a point in front of the
/// eye. The cut is made in the path's own space, where the coordinates the rasterizer interpolates
/// are linear, so a vertex it adds takes the exact ones.
fn triangles_in_front(
    vertices: &[PathVertex<ScaledPixels>],
    matrix: &TransformationMatrix,
) -> Vec<PathVertex<ScaledPixels>> {
    debug_assert_eq!(vertices.len() % 3, 0, "a path is a list of triangles");
    let w_of = |vertex: &PathVertex<ScaledPixels>| {
        matrix.homogeneous(vertex.xy_position.x.0, vertex.xy_position.y.0)[2]
    };
    let mut kept = Vec::with_capacity(vertices.len());
    for triangle in vertices.chunks_exact(3) {
        let mut polygon: Vec<PathVertex<ScaledPixels>> = Vec::with_capacity(4);
        for (index, current) in triangle.iter().enumerate() {
            let previous = &triangle[(index + 2) % 3];
            let (current_w, previous_w) = (w_of(current), w_of(previous));
            let current_in_front = current_w >= crate::transform::MIN_W;
            if current_in_front != (previous_w >= crate::transform::MIN_W) {
                let along = (crate::transform::MIN_W - previous_w) / (current_w - previous_w);
                let lerp = |from: f32, to: f32| from + (to - from) * along;
                polygon.push(PathVertex {
                    xy_position: point(
                        ScaledPixels(lerp(previous.xy_position.x.0, current.xy_position.x.0)),
                        ScaledPixels(lerp(previous.xy_position.y.0, current.xy_position.y.0)),
                    ),
                    st_position: Point::new(
                        lerp(previous.st_position.x, current.st_position.x),
                        lerp(previous.st_position.y, current.st_position.y),
                    ),
                    content_mask: current.content_mask.clone(),
                });
            }
            if current_in_front {
                polygon.push(current.clone());
            }
        }
        for corner in 2..polygon.len() {
            kept.extend([polygon[0].clone(), polygon[corner - 1].clone(), polygon[corner].clone()]);
        }
    }
    kept
}

impl Path<ScaledPixels> {
    /// Places the path where a transform puts it, in the vertices: the rasterizer draws triangles,
    /// which take any affine matrix, and the antialiasing of the curves follows the screen-space
    /// gradient of their coordinates. The bounds become those of the placed vertices.
    ///
    /// A matrix with perspective maps the vertices, so the edges of the triangles stay straight
    /// and exact; the curve of a Bezier triangle is not exact, as the rasterizer interpolates the
    /// coordinates its antialiasing uses linearly on the screen and not in perspective. What of a
    /// triangle is behind the eye is cut off first.
    pub(crate) fn place(&mut self, offset: Point<ScaledPixels>, matrix: &TransformationMatrix) {
        if !matrix.is_affine() && !self.vertices.is_empty() {
            self.vertices = triangles_in_front(&self.vertices, matrix);
            if self.vertices.is_empty() {
                self.bounds = Bounds::default();
                return;
            }
        }
        if self.vertices.is_empty() {
            self.bounds = matrix.bounding_box_scaled(self.bounds);
            translate_bounds(&mut self.bounds, offset);
            return;
        }
        let mut low = [f32::INFINITY; 2];
        let mut high = [f32::NEG_INFINITY; 2];
        for vertex in &mut self.vertices {
            let placed = matrix.apply_xy(vertex.xy_position.x.0, vertex.xy_position.y.0);
            vertex.xy_position = point(ScaledPixels(placed[0]), ScaledPixels(placed[1])) + offset;
            low = [low[0].min(vertex.xy_position.x.0), low[1].min(vertex.xy_position.y.0)];
            high = [high[0].max(vertex.xy_position.x.0), high[1].max(vertex.xy_position.y.0)];
        }
        self.bounds = Bounds::from_corners(
            point(ScaledPixels(low[0]), ScaledPixels(low[1])),
            point(ScaledPixels(high[0]), ScaledPixels(high[1])),
        );
    }

    fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_bounds(&mut self.bounds, delta);
        translate_mask(&mut self.content_mask, delta);
        for vertex in &mut self.vertices {
            vertex.xy_position = vertex.xy_position + delta;
            translate_mask(&mut vertex.content_mask, delta);
        }
    }
}

#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
struct BatchIterator<'a> {
    shadows_start: usize,
    shadows_iter: Peekable<slice::Iter<'a, Shadow>>,
    quads_start: usize,
    quads_iter: Peekable<slice::Iter<'a, Quad>>,
    paths_start: usize,
    paths_iter: Peekable<slice::Iter<'a, Path<ScaledPixels>>>,
    underlines_start: usize,
    underlines_iter: Peekable<slice::Iter<'a, Underline>>,
    monochrome_sprites_start: usize,
    monochrome_sprites_iter: Peekable<slice::Iter<'a, MonochromeSprite>>,
    subpixel_sprites_start: usize,
    subpixel_sprites_iter: Peekable<slice::Iter<'a, SubpixelSprite>>,
    polychrome_sprites_start: usize,
    polychrome_sprites_iter: Peekable<slice::Iter<'a, PolychromeSprite>>,
    surfaces_start: usize,
    surfaces_iter: Peekable<slice::Iter<'a, PaintSurface>>,
    groups_start: usize,
    groups_iter: Peekable<slice::Iter<'a, EffectGroup>>,
}

impl<'a> Iterator for BatchIterator<'a> {
    type Item = PrimitiveBatch;

    fn next(&mut self) -> Option<Self::Item> {
        let mut orders_and_kinds = [
            (
                self.shadows_iter.peek().map(|s| s.order),
                PrimitiveKind::Shadow,
            ),
            (self.quads_iter.peek().map(|q| q.order), PrimitiveKind::Quad),
            (self.paths_iter.peek().map(|q| q.order), PrimitiveKind::Path),
            (
                self.underlines_iter.peek().map(|u| u.order),
                PrimitiveKind::Underline,
            ),
            (
                self.monochrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::MonochromeSprite,
            ),
            (
                self.subpixel_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::SubpixelSprite,
            ),
            (
                self.polychrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::PolychromeSprite,
            ),
            (
                self.surfaces_iter.peek().map(|s| s.order),
                PrimitiveKind::Surface,
            ),
            (
                self.groups_iter.peek().map(|group| group.order),
                PrimitiveKind::EffectGroup,
            ),
        ];
        orders_and_kinds.sort_by_key(|(order, kind)| (order.unwrap_or(u32::MAX), *kind));

        let first = orders_and_kinds[0];
        let second = orders_and_kinds[1];
        let (batch_kind, max_order_and_kind) = if first.0.is_some() {
            (first.1, (second.0.unwrap_or(u32::MAX), second.1))
        } else {
            return None;
        };

        match batch_kind {
            PrimitiveKind::Shadow => {
                let shadows_start = self.shadows_start;
                let mut shadows_end = shadows_start + 1;
                self.shadows_iter.next();
                while self
                    .shadows_iter
                    .next_if(|shadow| (shadow.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    shadows_end += 1;
                }
                self.shadows_start = shadows_end;
                Some(PrimitiveBatch::Shadows(shadows_start..shadows_end))
            }
            PrimitiveKind::Quad => {
                let quads_start = self.quads_start;
                let mut quads_end = quads_start + 1;
                self.quads_iter.next();
                while self
                    .quads_iter
                    .next_if(|quad| (quad.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    quads_end += 1;
                }
                self.quads_start = quads_end;
                Some(PrimitiveBatch::Quads(quads_start..quads_end))
            }
            PrimitiveKind::Path => {
                let paths_start = self.paths_start;
                let mut paths_end = paths_start + 1;
                self.paths_iter.next();
                while self
                    .paths_iter
                    .next_if(|path| (path.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    paths_end += 1;
                }
                self.paths_start = paths_end;
                Some(PrimitiveBatch::Paths(paths_start..paths_end))
            }
            PrimitiveKind::Underline => {
                let underlines_start = self.underlines_start;
                let mut underlines_end = underlines_start + 1;
                self.underlines_iter.next();
                while self
                    .underlines_iter
                    .next_if(|underline| (underline.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    underlines_end += 1;
                }
                self.underlines_start = underlines_end;
                Some(PrimitiveBatch::Underlines(underlines_start..underlines_end))
            }
            PrimitiveKind::MonochromeSprite => {
                let texture_id = self.monochrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.monochrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.monochrome_sprites_iter.next();
                while self
                    .monochrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.monochrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::SubpixelSprite => {
                let texture_id = self.subpixel_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.subpixel_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.subpixel_sprites_iter.next();
                while self
                    .subpixel_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.subpixel_sprites_start = sprites_end;
                Some(PrimitiveBatch::SubpixelSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::PolychromeSprite => {
                let texture_id = self.polychrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.polychrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.polychrome_sprites_iter.next();
                while self
                    .polychrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.polychrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::Surface => {
                let surfaces_start = self.surfaces_start;
                let mut surfaces_end = surfaces_start + 1;
                self.surfaces_iter.next();
                while self
                    .surfaces_iter
                    .next_if(|surface| (surface.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    surfaces_end += 1;
                }
                self.surfaces_start = surfaces_end;
                Some(PrimitiveBatch::Surfaces(surfaces_start..surfaces_end))
            }
            PrimitiveKind::EffectGroup => {
                let groups_start = self.groups_start;
                let mut groups_end = groups_start + 1;
                self.groups_iter.next();
                while self
                    .groups_iter
                    .next_if(|group| (group.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    groups_end += 1;
                }
                self.groups_start = groups_end;
                Some(PrimitiveBatch::EffectGroups(groups_start..groups_end))
            }
        }
    }
}

#[derive(Debug)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
#[allow(missing_docs)]
pub enum PrimitiveBatch {
    Shadows(Range<usize>),
    Quads(Range<usize>),
    Paths(Range<usize>),
    Underlines(Range<usize>),
    MonochromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    SubpixelSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    PolychromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    Surfaces(Range<usize>),
    EffectGroups(Range<usize>),
}

impl PrimitiveBatch {
    #[expect(missing_docs)]
    pub fn label(&self) -> String {
        match self {
            Self::Shadows(range) => format!("shadows ({})", range.len()),
            Self::Quads(range) => format!("quads ({})", range.len()),
            Self::Paths(range) => format!("paths ({})", range.len()),
            Self::Underlines(range) => format!("underlines ({})", range.len()),
            Self::MonochromeSprites { texture_id, range } => {
                format!(
                    "monochrome sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::SubpixelSprites { texture_id, range } => {
                format!(
                    "subpixel sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::PolychromeSprites { texture_id, range } => {
                format!(
                    "polychrome sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::Surfaces(range) => format!("surfaces ({})", range.len()),
            Self::EffectGroups(range) => format!("effect groups ({})", range.len()),
        }
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Quad {
    pub order: DrawOrder,
    /// What the shaders draw on each side. `Inset` and `Outset` are solid sides with shaded
    /// colors, so they never appear here (see `border_style::resolve_edge`).
    pub border_styles: Edges<BorderStyle>,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub background: Background,
    pub border_colors: Edges<Hsla>,
    /// The color of the inner half of a `Groove` or `Ridge` side, whose `border_colors` entry
    /// is the outer half. Equal to `border_colors` for every other style.
    pub border_inner_colors: Edges<Hsla>,
    pub corner_radii: Corners<ScaledPixels>,
    /// The vertical radii of the corners; zero for the same as `corner_radii`.
    pub corner_radii_y: Corners<ScaledPixels>,
    pub border_widths: Edges<ScaledPixels>,
    pub background_tile: BackgroundTile,
    /// Where the quad's own space (`bounds`, radii, borders, `local_clip`) is in the window, in
    /// device pixels. The unit matrix for content that no transform applies to.
    pub transformation: TransformationMatrix,
    /// A clip in the quad's own space, which a window-space `content_mask` can't be under a
    /// rotation. Unbounded unless a transform has one.
    pub local_clip: ContentMask<ScaledPixels>,
}

impl Default for Quad {
    fn default() -> Self {
        Self {
            order: 0,
            border_styles: Edges::default(),
            bounds: Bounds::default(),
            content_mask: ContentMask::default(),
            background: Background::default(),
            border_colors: Edges::default(),
            border_inner_colors: Edges::default(),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
            border_widths: Edges::default(),
            background_tile: BackgroundTile::default(),
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
        }
    }
}

impl Quad {
    /// The area the quad covers in the window, see [`Primitive::window_bounds`].
    pub fn window_bounds(&self) -> Bounds<ScaledPixels> {
        transformed_bounds(&self.transformation, self.bounds)
    }
}

impl ContentMask<ScaledPixels> {
    /// A clip that cuts nothing within any area the renderer draws.
    pub fn unbounded() -> Self {
        const EXTENT: f32 = 2e6;
        ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(-EXTENT / 2.), ScaledPixels(-EXTENT / 2.)),
                size: Size {
                    width: ScaledPixels(EXTENT),
                    height: ScaledPixels(EXTENT),
                },
            },
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        }
    }
}

/// `bounds` after `transformation`, with the pixel the shaders add around a transformed
/// primitive for antialiasing. Untouched under the unit matrix, which the shaders draw as is.
fn transformed_bounds(
    transformation: &TransformationMatrix,
    bounds: Bounds<ScaledPixels>,
) -> Bounds<ScaledPixels> {
    if *transformation == TransformationMatrix::unit() {
        return bounds;
    }
    // A primitive all behind the eye shows nowhere: its bounds stay empty, not grown by the pixel.
    transformation
        .try_bounding_box_scaled(bounds)
        .map_or_else(Bounds::default, |window| window.dilate(ScaledPixels(1.)))
}

impl From<Quad> for Primitive {
    fn from(quad: Quad) -> Self {
        Primitive::Quad(quad)
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Underline {
    pub order: DrawOrder,
    pub pad: u32, // align to 8 bytes
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub thickness: ScaledPixels,
    /// A `SHAPE_*` code of `text_decoration.rs`.
    pub style: u32,
    /// For the dotted and dashed shapes: the length of a mark and the distance between
    /// the starts of two marks.
    pub mark_length: ScaledPixels,
    pub mark_period: ScaledPixels,
    /// See [`Quad::transformation`].
    pub transformation: TransformationMatrix,
    /// See [`Quad::local_clip`].
    pub local_clip: ContentMask<ScaledPixels>,
}

impl From<Underline> for Primitive {
    fn from(underline: Underline) -> Self {
        Primitive::Underline(underline)
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
#[expect(missing_docs)]
pub struct Shadow {
    pub order: DrawOrder,
    pub blur_radius: ScaledPixels,
    pub bounds: Bounds<ScaledPixels>,
    pub corner_radii: Corners<ScaledPixels>,
    /// The vertical radii of the corners; zero for the same as `corner_radii`.
    pub corner_radii_y: Corners<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub element_bounds: Bounds<ScaledPixels>,
    pub element_corner_radii: Corners<ScaledPixels>,
    /// The vertical radii of the element's corners; zero for the same as `element_corner_radii`.
    pub element_corner_radii_y: Corners<ScaledPixels>,
    /// 0 = drop shadow (rendered outside the element), 1 = inset shadow (rendered inside).
    pub inset: u32,
    pub pad: u32, // align to 8 bytes
    /// See [`Quad::transformation`].
    pub transformation: TransformationMatrix,
    /// See [`Quad::local_clip`].
    pub local_clip: ContentMask<ScaledPixels>,
}

impl From<Shadow> for Primitive {
    fn from(shadow: Shadow) -> Self {
        Primitive::Shadow(shadow)
    }
}

/// The style of one side of a border, as CSS `border-style` names them. `none` and `hidden`
/// are a width of zero, not a style.
///
/// `shaders.metal`, `shaders.wgsl` and `shaders.hlsl` repeat the numbers of `Dashed` to
/// `Ridge`, so change them together.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub enum BorderStyle {
    /// A solid border.
    #[default]
    Solid = 0,
    /// Dashes of two border widths with a gap of one.
    Dashed = 1,
    /// Round dots, one border width across, two apart.
    Dotted = 2,
    /// Two lines with a gap between them, a third of the border width each.
    Double = 3,
    /// The outer half is shaded like an `Inset` border and the inner half like an `Outset` one.
    Groove = 4,
    /// The outer half is shaded like an `Outset` border and the inner half like an `Inset` one.
    Ridge = 5,
    /// The top and left sides are darker than the color, the bottom and right ones lighter.
    Inset = 6,
    /// The bottom and right sides are darker than the color, the top and left ones lighter.
    Outset = 7,
}

/// A projective transformation of the plane, the z = 0 plane of a 4x4 transform: it takes a point
/// `(x, y)` of a primitive's own space to the window point `(X / W, Y / W)`, where `(X, Y, W)` is
/// the matrix applied to `(x, y, 1)`. An affine matrix has the bottom row `(0, 0, 1)`; every
/// transform that does not look at perspective is one.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct TransformationMatrix {
    /// The 3x3 matrix, stored row-major and applied to the column `(x, y, 1)`.
    pub rows: [[f32; 3]; 3],
}

impl Eq for TransformationMatrix {}

impl TransformationMatrix {
    /// The unit matrix, has no effect.
    pub fn unit() -> Self {
        Self::affine([[1.0, 0.0], [0.0, 1.0]], [0.0, 0.0])
    }

    /// The affine matrix of a 2x2 linear part (row-major) and a translation.
    pub fn affine(linear: [[f32; 2]; 2], translation: [f32; 2]) -> Self {
        Self {
            rows: [
                [linear[0][0], linear[0][1], translation[0]],
                [linear[1][0], linear[1][1], translation[1]],
                [0.0, 0.0, 1.0],
            ],
        }
    }

    /// The 2x2 linear part, row-major. For a projective matrix it is the one of the first
    /// derivative at the origin only up to the bottom row, so read it of affine matrices.
    #[inline]
    pub fn linear(&self) -> [[f32; 2]; 2] {
        [
            [self.rows[0][0], self.rows[0][1]],
            [self.rows[1][0], self.rows[1][1]],
        ]
    }

    /// The translation column of the first two rows: where the origin goes for an affine matrix.
    #[inline]
    pub fn translation(&self) -> [f32; 2] {
        [self.rows[0][2], self.rows[1][2]]
    }

    /// Whether the bottom row is `(0, 0, 1)`: the matrix keeps parallel lines parallel and `W` is 1.
    #[inline]
    pub fn is_affine(&self) -> bool {
        self.rows[2] == [0.0, 0.0, 1.0]
    }

    /// Move the origin by a given point
    pub fn translate(self, point: Point<ScaledPixels>) -> Self {
        self.compose(Self::affine([[1.0, 0.0], [0.0, 1.0]], [point.x.0, point.y.0]))
    }

    /// Clockwise rotation in radians around the origin
    pub fn rotate(self, angle: Radians) -> Self {
        self.compose(Self::affine(
            [
                [angle.0.cos(), -angle.0.sin()],
                [angle.0.sin(), angle.0.cos()],
            ],
            [0.0, 0.0],
        ))
    }

    /// Scale around the origin
    pub fn scale(self, size: Size<f32>) -> Self {
        self.compose(Self::affine(
            [[size.width, 0.0], [0.0, size.height]],
            [0.0, 0.0],
        ))
    }

    /// Perform matrix multiplication with another transformation
    /// to produce a new transformation that is the result of
    /// applying both transformations: first, `other`, then `self`.
    #[inline]
    pub fn compose(self, other: TransformationMatrix) -> TransformationMatrix {
        if other == Self::unit() {
            return self;
        }
        if self.is_affine() && other.is_affine() {
            let [[a0, a1], [a2, a3]] = self.linear();
            let [[b0, b1], [b2, b3]] = other.linear();
            let own = self.translation();
            let next = other.translation();
            return Self::affine(
                [
                    [a0 * b0 + a1 * b2, a0 * b1 + a1 * b3],
                    [a2 * b0 + a3 * b2, a2 * b1 + a3 * b3],
                ],
                [
                    own[0] + a0 * next[0] + a1 * next[1],
                    own[1] + a2 * next[0] + a3 * next[1],
                ],
            );
        }
        let mut rows = [[0.0; 3]; 3];
        for (row, output_row) in rows.iter_mut().enumerate() {
            for (column, output_cell) in output_row.iter_mut().enumerate() {
                for k in 0..3 {
                    *output_cell += self.rows[row][k] * other.rows[k][column];
                }
            }
        }
        TransformationMatrix { rows }
    }

    /// Apply transformation to a point, mainly useful for debugging
    pub fn apply(&self, point: Point<Pixels>) -> Point<Pixels> {
        let output = self.apply_xy(point.x.0, point.y.0);
        Point::new(output[0].into(), output[1].into())
    }
}

impl Default for TransformationMatrix {
    fn default() -> Self {
        Self::unit()
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct MonochromeSprite {
    pub order: DrawOrder,
    pub pad: u32,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub tile: AtlasTile,
    /// Where the sprite's own space (`bounds`, `local_clip`) is in the window: an SVG's own
    /// transformation, with the one of the element it is in after it. The unit matrix for a glyph
    /// that nothing transforms.
    pub transformation: TransformationMatrix,
    /// A clip in the sprite's own space, see [`Quad::local_clip`].
    pub local_clip: ContentMask<ScaledPixels>,
    /// From the window to the space `local_clip` is in, for a sprite that is drawn untransformed
    /// (`transformation` is the unit matrix, `bounds` are in the window) inside a transform with a
    /// clip: a glyph rasterized through the matrix. The unit matrix for every other sprite.
    pub clip_transformation: TransformationMatrix,
}

/// What the sprite of a glyph holds but its atlas tile: the glyph of a patchable root that the
/// content mask clips away is recorded as this, so that the operations of the root do not depend
/// on the mask and no glyph out of view is rasterized. A glyph is made of this by
/// [`PendingGlyph::sprite`] once painting finds it in the mask.
///
/// A replay moves it together with the mask it was recorded under and only narrows that, so a
/// recorded one stays clipped away: none is ever routed, and none is made a sprite by a replay.
#[derive(Clone, Debug)]
pub(crate) struct PendingGlyph {
    pub params: RenderGlyphParams,
    /// The origin of the sprite and the most it can cover: the raster bounds of the glyph, and the
    /// pixel the rasterizer adds to its tile at a subpixel position. The sprite is as large as the
    /// tile it gets, so a glyph clipped away by these bounds has a sprite that is.
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    /// The color of a monochrome glyph, with the opacity of its element.
    pub color: Hsla,
    /// The opacity of an emoji.
    pub opacity: f32,
    /// How big a pixel of the tile is in the space of the sprite: 1 but for a glyph rasterized
    /// larger than it is drawn.
    pub tile_scale: f32,
    pub transformation: TransformationMatrix,
    pub clip_transformation: TransformationMatrix,
    pub local_clip: ContentMask<ScaledPixels>,
}

impl PendingGlyph {
    pub(crate) fn window_bounds(&self) -> Bounds<ScaledPixels> {
        transformed_bounds(&self.transformation, self.bounds)
    }

    pub(crate) fn is_clipped_away(&self) -> bool {
        self.window_bounds().intersect(&self.content_mask.bounds).is_empty()
    }

    fn translate(&mut self, delta: Point<ScaledPixels>) {
        translate_mask(&mut self.content_mask, delta);
        if !move_through(&mut self.transformation, delta) {
            translate_bounds(&mut self.bounds, delta);
            move_clip_through(&mut self.clip_transformation, delta);
        }
    }

    /// The sprite of the glyph, whose tile is `tile`.
    pub(crate) fn sprite(&self, tile: AtlasTile) -> Primitive {
        let size: Size<ScaledPixels> = tile
            .bounds
            .size
            .map(|extent| ScaledPixels(extent.0 as f32 * self.tile_scale));
        debug_assert!(
            size.width <= self.bounds.size.width && size.height <= self.bounds.size.height,
            "the tile of a glyph is no larger than the bounds its sprite was held to"
        );
        let bounds = Bounds {
            origin: self.bounds.origin,
            size,
        };
        if self.params.is_emoji {
            Primitive::PolychromeSprite(PolychromeSprite {
                order: 0,
                nearest_neighbor: false.into(),
                grayscale: false.into(),
                opacity: self.opacity,
                bounds,
                content_mask: self.content_mask,
                corner_radii: Default::default(),
                corner_radii_y: Default::default(),
                tile,
                transformation: self.transformation,
                local_clip: self.local_clip,
                clip_transformation: self.clip_transformation,
            })
        } else {
            Primitive::MonochromeSprite(MonochromeSprite {
                order: 0,
                pad: 0,
                bounds,
                content_mask: self.content_mask,
                color: self.color,
                tile,
                transformation: self.transformation,
                local_clip: self.local_clip,
                clip_transformation: self.clip_transformation,
            })
        }
    }
}

impl From<MonochromeSprite> for Primitive {
    fn from(sprite: MonochromeSprite) -> Self {
        Primitive::MonochromeSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct SubpixelSprite {
    pub order: DrawOrder,
    pub pad: u32, // align to 8 bytes
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub color: Hsla,
    pub tile: AtlasTile,
    pub transformation: TransformationMatrix,
}

impl From<SubpixelSprite> for Primitive {
    fn from(sprite: SubpixelSprite) -> Self {
        Primitive::SubpixelSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PolychromeSprite {
    pub order: DrawOrder,
    pub nearest_neighbor: PaddedBool32,
    pub grayscale: PaddedBool32,
    pub opacity: f32,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub corner_radii: Corners<ScaledPixels>,
    /// The vertical radii of the corners; zero for the same as `corner_radii`.
    pub corner_radii_y: Corners<ScaledPixels>,
    pub tile: AtlasTile,
    /// See [`Quad::transformation`].
    pub transformation: TransformationMatrix,
    /// See [`Quad::local_clip`].
    pub local_clip: ContentMask<ScaledPixels>,
    /// See [`MonochromeSprite::clip_transformation`].
    pub clip_transformation: TransformationMatrix,
}

impl From<PolychromeSprite> for Primitive {
    fn from(sprite: PolychromeSprite) -> Self {
        Primitive::PolychromeSprite(sprite)
    }
}

#[derive(Clone)]
#[allow(missing_docs)]
pub struct PaintSurface {
    pub order: DrawOrder,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    /// Where the surface's own space (`bounds`, `local_clip`) is in the window, see
    /// [`Quad::transformation`].
    pub transformation: TransformationMatrix,
    /// A clip in the surface's own space, see [`Quad::local_clip`].
    pub local_clip: ContentMask<ScaledPixels>,
    #[cfg(target_os = "macos")]
    pub image_buffer: core_video::pixel_buffer::CVPixelBuffer,
    /// Type-erased GPU texture (`Arc<wgpu::Texture>`). Ported from gpui-ce
    /// ([#39](https://github.com/gpui-ce/gpui-ce/commit/6d043b22e477)).
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub texture: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub texture_size: Size<crate::DevicePixels>,
}

impl std::fmt::Debug for PaintSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("PaintSurface");
        debug
            .field("order", &self.order)
            .field("bounds", &self.bounds)
            .field("content_mask", &self.content_mask)
            .field("transformation", &self.transformation)
            .field("local_clip", &self.local_clip);
        #[cfg(target_os = "macos")]
        debug.field("image_buffer", &self.image_buffer);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        debug.field("texture_size", &self.texture_size);
        debug.finish_non_exhaustive()
    }
}

impl From<PaintSurface> for Primitive {
    fn from(surface: PaintSurface) -> Self {
        Primitive::Surface(surface)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[expect(missing_docs)]
pub struct PathId(pub usize);

/// A line made up of a series of vertices and control points.
#[derive(Clone, Debug)]
#[expect(missing_docs)]
pub struct Path<P: Clone + Debug + Default + PartialEq> {
    pub id: PathId,
    pub order: DrawOrder,
    pub bounds: Bounds<P>,
    pub content_mask: ContentMask<P>,
    pub vertices: Vec<PathVertex<P>>,
    pub color: Background,
    start: Point<P>,
    current: Point<P>,
    contour_count: usize,
}

impl Path<Pixels> {
    /// Create a new path with the given starting point.
    pub fn new(start: Point<Pixels>) -> Self {
        Self {
            id: PathId(0),
            order: DrawOrder::default(),
            vertices: Vec::new(),
            start,
            current: start,
            bounds: Bounds {
                origin: start,
                size: Default::default(),
            },
            content_mask: Default::default(),
            color: Default::default(),
            contour_count: 0,
        }
    }

    /// Scale this path by the given factor.
    pub fn scale(&self, factor: f32) -> Path<ScaledPixels> {
        Path {
            id: self.id,
            order: self.order,
            bounds: self.bounds.scale(factor),
            content_mask: self.content_mask.scale(factor),
            vertices: self
                .vertices
                .iter()
                .map(|vertex| vertex.scale(factor))
                .collect(),
            start: self.start.map(|start| start.scale(factor)),
            current: self.current.scale(factor),
            contour_count: self.contour_count,
            color: self.color,
        }
    }

    /// Move the start, current point to the given point.
    pub fn move_to(&mut self, to: Point<Pixels>) {
        self.contour_count += 1;
        self.start = to;
        self.current = to;
    }

    /// Draw a straight line from the current point to the given point.
    pub fn line_to(&mut self, to: Point<Pixels>) {
        self.contour_count += 1;
        if self.contour_count > 1 {
            self.push_triangle(
                (self.start, self.current, to),
                (point(0., 1.), point(0., 1.), point(0., 1.)),
            );
        }
        self.current = to;
    }

    /// Draw a curve from the current point to the given point, using the given control point.
    pub fn curve_to(&mut self, to: Point<Pixels>, ctrl: Point<Pixels>) {
        self.contour_count += 1;
        if self.contour_count > 1 {
            self.push_triangle(
                (self.start, self.current, to),
                (point(0., 1.), point(0., 1.), point(0., 1.)),
            );
        }

        self.push_triangle(
            (self.current, ctrl, to),
            (point(0., 0.), point(0.5, 0.), point(1., 1.)),
        );
        self.current = to;
    }

    /// Push a triangle to the Path.
    pub fn push_triangle(
        &mut self,
        xy: (Point<Pixels>, Point<Pixels>, Point<Pixels>),
        st: (Point<f32>, Point<f32>, Point<f32>),
    ) {
        self.bounds = self
            .bounds
            .union(&Bounds {
                origin: xy.0,
                size: Default::default(),
            })
            .union(&Bounds {
                origin: xy.1,
                size: Default::default(),
            })
            .union(&Bounds {
                origin: xy.2,
                size: Default::default(),
            });

        self.vertices.push(PathVertex {
            xy_position: xy.0,
            st_position: st.0,
            content_mask: Default::default(),
        });
        self.vertices.push(PathVertex {
            xy_position: xy.1,
            st_position: st.1,
            content_mask: Default::default(),
        });
        self.vertices.push(PathVertex {
            xy_position: xy.2,
            st_position: st.2,
            content_mask: Default::default(),
        });
    }
}

impl<T> Path<T>
where
    T: Clone + Debug + Default + PartialEq + PartialOrd + Add<T, Output = T> + Sub<Output = T>,
{
    #[allow(unused)]
    #[expect(missing_docs)]
    pub fn clipped_bounds(&self) -> Bounds<T> {
        self.bounds.intersect(&self.content_mask.bounds)
    }
}

impl From<Path<ScaledPixels>> for Primitive {
    fn from(path: Path<ScaledPixels>) -> Self {
        Primitive::Path(path)
    }
}

#[derive(Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathVertex<P: Clone + Debug + Default + PartialEq> {
    pub xy_position: Point<P>,
    pub st_position: Point<f32>,
    pub content_mask: ContentMask<P>,
}

#[expect(missing_docs)]
impl PathVertex<Pixels> {
    pub fn scale(&self, factor: f32) -> PathVertex<ScaledPixels> {
        PathVertex {
            xy_position: self.xy_position.scale(factor),
            st_position: self.st_position,
            content_mask: self.content_mask.scale(factor),
        }
    }
}

#[cfg(test)]
mod split_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AtlasTextureKind, FrameWorkCounters, GroupEffect, ResolvedFilter, TileId, TransformationMatrix, red, size,
    };

    /// `sort_items` is a stable sort by key, for items that own memory, and notes where each went.
    #[test]
    fn sort_items_is_a_stable_sort_that_says_where_each_item_went() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        for length in [0usize, 1, 2, 3, 7, 64, 500] {
            for keys in [1u64, 3, 40, 100_000] {
                let items: Vec<(u64, String)> =
                    (0..length).map(|index| (next(keys), format!("item {index}"))).collect();
                let mut expected = items.clone();
                expected.sort_by_key(|item| item.0);

                let mut sorted = items.clone();
                let operations: Vec<u32> = (0..length as u32).collect();
                let mut slots = vec![OpSlot::Nothing; length];
                let placed = Placed { inserted: &operations, kind: PrimitiveKind::Quad, slots: &mut slots };
                sort_items(&mut sorted, |item| item.0 as u128, Some(placed));
                assert_eq!(sorted, expected, "{length} items with {keys} keys");
                for (index, item) in items.iter().enumerate() {
                    let OpSlot::At(PrimitiveKind::Quad, to) = slots[index] else { panic!("{:?}", slots[index]) };
                    assert_eq!(sorted[to as usize], *item);
                }

                let mut unplaced = items.clone();
                sort_items(&mut unplaced, |item| item.0 as u128, None);
                assert_eq!(unplaced, expected);
            }
        }
    }

    const WINDOW: f32 = 400.;

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds::new(
            point(ScaledPixels(x), ScaledPixels(y)),
            size(ScaledPixels(width), ScaledPixels(height)),
        )
    }

    fn mask() -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: bounds(0., 0., WINDOW, WINDOW),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        }
    }

    fn quad(x: f32, y: f32, width: f32, height: f32) -> Quad {
        Quad {
            bounds: bounds(x, y, width, height),
            content_mask: mask(),
            background: red().into(),
            ..Quad::default()
        }
    }

    fn glyph(x: f32, y: f32) -> MonochromeSprite {
        MonochromeSprite {
            order: 0,
            pad: 0,
            bounds: bounds(x, y, 8., 8.),
            content_mask: mask(),
            color: Hsla {
                h: 0.,
                s: 0.,
                l: 0.,
                a: 0.,
            },
            tile: AtlasTile {
                texture_id: AtlasTextureId {
                    index: 0,
                    kind: AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(0),
                padding: 0,
                bounds: Bounds::default(),
            },
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            clip_transformation: TransformationMatrix::unit(),
        }
    }

    fn scene() -> Scene {
        let mut scene = Scene::default();
        scene.set_effect_groups_enabled(true);
        scene
    }

    fn fade(opacity: f32) -> GroupEffect {
        GroupEffect {
            opacity,
            ..GroupEffect::default()
        }
    }

    fn blurred() -> GroupEffect {
        GroupEffect {
            filters: vec![ResolvedFilter::blur(2.)],
            ..GroupEffect::default()
        }
    }

    /// A page of `count` quads and as many glyphs.
    fn paint_page(scene: &mut Scene, count: usize) {
        for index in 0..count {
            let x = (index % 40) as f32 * 10.;
            scene.insert_primitive(quad(x, 0., 8., 8.));
            scene.insert_primitive(glyph(x, 20.));
        }
        scene.finish();
    }

    fn capacities(scene: &Scene) -> [usize; 3] {
        [scene.paint_operations.capacity(), scene.quads.capacity(), scene.monochrome_sprites.capacity()]
    }

    #[test]
    fn a_scene_gives_back_the_room_of_a_big_page_when_a_small_one_clears_it() {
        let mut scene = scene();
        paint_page(&mut scene, 20_000);
        let peak = capacities(&scene);
        scene.clear();
        assert_eq!(capacities(&scene), peak, "the page just cleared was as big as the room");

        paint_page(&mut scene, 100);
        scene.clear();
        let [operations, quads, glyphs] = capacities(&scene);
        assert!(operations < peak[0] / 20 && quads < peak[1] / 20 && glyphs < peak[2] / 20, "{operations} {quads} {glyphs}");
        assert!(quads >= 200 && glyphs >= 200, "room for twice the page is kept");
    }

    #[test]
    fn a_scene_keeps_its_room_for_a_page_that_stays_the_size_it_is() {
        let mut scene = scene();
        paint_page(&mut scene, 20_000);
        scene.clear();
        paint_page(&mut scene, 6_000);
        scene.clear();
        let capacity = capacities(&scene);
        assert!(capacity[1] > 6_000);

        for _ in 0..3 {
            paint_page(&mut scene, 6_000);
            scene.clear();
            assert_eq!(capacities(&scene), capacity);
        }
        // A page not 4x smaller than the room does not move it.
        paint_page(&mut scene, 3_500);
        scene.clear();
        assert_eq!(capacities(&scene), capacity);
    }

    #[test]
    fn a_small_scene_never_reallocates() {
        let mut scene = scene();
        paint_page(&mut scene, 50);
        scene.clear();
        let capacity = capacities(&scene);
        paint_page(&mut scene, 2);
        scene.clear();
        assert_eq!(capacities(&scene), capacity);
    }

    #[test]
    fn a_group_keeps_its_primitives_in_a_scene_of_its_own() {
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(quad(20., 30., 10., 10.));
        scene.insert_primitive(quad(25., 35., 10., 10.));
        scene.end_group();
        scene.finish();

        assert!(scene.quads.is_empty());
        assert_eq!(scene.groups.len(), 1);
        let group = &scene.groups[0];
        assert_eq!(group.bounds, bounds(20., 30., 15., 15.));
        // The group's content is drawn from its own origin.
        let inner: Vec<_> = group.scene.quads.iter().map(|quad| quad.bounds.origin).collect();
        assert_eq!(
            inner,
            vec![
                point(ScaledPixels(0.), ScaledPixels(0.)),
                point(ScaledPixels(5.), ScaledPixels(5.))
            ]
        );
        // Overlapping content is ordered inside the group, not against the rest of the scene.
        assert!(group.scene.quads[1].order > group.scene.quads[0].order);
    }

    #[test]
    fn filters_grow_the_group_beyond_its_content() {
        let mut scene = scene();
        scene.start_group(blurred(), mask(), None);
        scene.insert_primitive(quad(50., 50., 20., 20.));
        scene.end_group();
        // Two sigma of 2 reach 6 pixels each way.
        assert_eq!(scene.groups[0].bounds, bounds(44., 44., 32., 32.));
        assert_eq!(
            scene.groups[0].scene.quads[0].bounds.origin,
            point(ScaledPixels(6.), ScaledPixels(6.))
        );
    }

    fn shadow(rect: Bounds<ScaledPixels>, blur: f32) -> Shadow {
        Shadow {
            order: 0,
            blur_radius: ScaledPixels(blur),
            bounds: rect,
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
            content_mask: mask(),
            color: red(),
            element_bounds: rect,
            element_corner_radii: Corners::default(),
            element_corner_radii_y: Corners::default(),
            inset: 0,
            pad: 0,
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
        }
    }

    #[test]
    fn a_group_holds_the_whole_blur_of_a_shadow() {
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        // A box of 50 by 50 at (100, 100), shadowed with offset (10, 5) and spread 4: the rectangle
        // is the box moved and grown, and the blur adds three times its radius around it.
        scene.insert_primitive(shadow(bounds(106., 101., 58., 58.), 8.));
        scene.insert_primitive(quad(100., 100., 50., 50.));
        scene.end_group();
        assert_eq!(scene.groups[0].bounds, bounds(82., 77., 106., 106.));
        assert_eq!(
            scene.groups[0].scene.shadows[0].bounds,
            bounds(24., 24., 58., 58.),
            "the shadow keeps its place in the group's texture"
        );
    }

    #[test]
    fn a_group_holds_the_whole_blur_of_a_transformed_shadow() {
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        let mut scaled = shadow(bounds(100., 100., 50., 50.), 5.);
        scaled.transformation = TransformationMatrix::from_css([2., 0., 0., 2., 0., 0.]);
        scene.insert_primitive(scaled);
        scene.insert_primitive(quad(20., 20., 4., 4.));
        scene.end_group();
        // The blur is added in the shadow's own space (15 each way), then the matrix doubles it,
        // and the pixel the shader adds around a transformed primitive is on top of that.
        let group = scene.groups[0].bounds;
        assert_eq!(group.origin, point(ScaledPixels(20.), ScaledPixels(20.)));
        assert_eq!(group.bottom_right(), point(ScaledPixels(331.), ScaledPixels(331.)));
    }

    #[test]
    fn a_group_holds_the_ring_of_an_inset_shadow() {
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        let mut inset = shadow(bounds(110., 110., 30., 30.), 4.);
        inset.element_bounds = bounds(100., 100., 50., 50.);
        inset.inset = 1;
        scene.insert_primitive(inset);
        // Inside the hole, which the shadow is not drawn in.
        scene.insert_primitive(quad(120., 120., 10., 10.));
        scene.end_group();
        assert_eq!(scene.groups[0].bounds, bounds(100., 100., 50., 50.));
    }

    #[test]
    fn a_group_without_a_shadow_is_as_big_as_its_content() {
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(quad(100., 100., 50., 50.));
        scene.insert_primitive(quad(120., 130., 60., 10.));
        scene.end_group();
        assert_eq!(scene.groups[0].bounds, bounds(100., 100., 80., 50.));
    }

    #[test]
    fn a_shadow_is_above_what_its_blur_reaches_that_was_painted_before_it() {
        let mut scene = scene();
        scene.insert_primitive(quad(0., 0., 100., 100.));
        // The rectangle is clear of the quad, the tail of 60 is not.
        scene.insert_primitive(shadow(bounds(140., 0., 60., 100.), 20.));
        scene.finish();
        assert!(scene.shadows[0].order > scene.quads[0].order);
    }

    #[test]
    fn a_shadow_is_below_what_is_painted_after_it_over_its_blur() {
        let mut scene = scene();
        scene.insert_primitive(quad(140., 0., 60., 100.));
        scene.insert_primitive(shadow(bounds(140., 0., 60., 100.), 20.));
        // Over the tail of the shadow but clear of its rectangle.
        scene.insert_primitive(quad(60., 0., 60., 100.));
        scene.finish();
        assert!(scene.quads.iter().all(|quad| quad.order > 0));
        let later = scene.quads.iter().find(|quad| quad.bounds.origin.x.0 == 60.).unwrap();
        assert!(later.order > scene.shadows[0].order);
    }

    #[test]
    fn a_fade_over_a_single_primitive_needs_no_group() {
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(quad(10., 10., 20., 20.));
        scene.end_group();

        assert!(scene.groups.is_empty());
        assert_eq!(scene.quads.len(), 1);
        assert_eq!(scene.quads[0].bounds, bounds(10., 10., 20., 20.));
        assert_eq!(scene.quads[0].background.as_solid().unwrap().a, 0.5);
    }

    #[test]
    fn a_group_kept_for_its_clip_stays_a_group_around_a_single_primitive() {
        let mut scene = scene();
        let clip = GroupEffect {
            exact_clip: true,
            ..GroupEffect::default()
        };
        let mut inner = quad(10., 10., 20., 20.);
        inner.content_mask.bounds = bounds(0., 0., 300., 300.);
        scene.start_group(clip, narrow(), None);
        scene.insert_primitive(inner);
        scene.end_group();

        assert!(scene.quads.is_empty());
        assert_eq!(scene.groups.len(), 1);
        // The group composites under the mask it started with, the primitive keeps its own.
        assert_eq!(scene.groups[0].content_mask, narrow());
        assert_eq!(
            scene.groups[0].scene.quads[0].content_mask.bounds,
            bounds(-10., -10., 300., 300.)
        );
    }

    #[test]
    fn two_overlapping_primitives_make_a_real_group() {
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(quad(10., 10., 20., 20.));
        scene.insert_primitive(quad(15., 15., 20., 20.));
        scene.end_group();
        assert_eq!(scene.groups.len(), 1);
        // Each primitive keeps its own alpha: the fade is applied to the composite.
        assert_eq!(scene.groups[0].scene.quads[0].background.as_solid().unwrap().a, 1.);
    }

    #[test]
    fn empty_groups_paint_nothing_unless_they_filter_the_backdrop() {
        let mut scene = scene();
        scene.start_group(blurred(), mask(), None);
        scene.end_group();
        assert!(scene.groups.is_empty());

        let backdrop = GroupEffect {
            backdrop_filters: vec![ResolvedFilter::blur(2.)],
            reference: bounds(10., 10., 50., 50.),
            ..GroupEffect::default()
        };
        scene.start_group(backdrop, mask(), None);
        scene.end_group();
        assert_eq!(scene.groups.len(), 1);
        assert_eq!(scene.groups[0].bounds, bounds(10., 10., 50., 50.));
    }

    #[test]
    fn a_group_is_ordered_by_what_it_covers() {
        let mut scene = scene();
        scene.insert_primitive(quad(0., 0., 100., 100.));
        scene.start_group(blurred(), mask(), None);
        scene.insert_primitive(quad(40., 40., 20., 20.));
        scene.end_group();
        scene.insert_primitive(quad(45., 45., 10., 10.));
        scene.finish();

        let below = scene.quads.iter().find(|quad| quad.bounds.size.width.0 == 100.).unwrap();
        let above = scene.quads.iter().find(|quad| quad.bounds.size.width.0 == 10.).unwrap();
        let group = &scene.groups[0];
        assert!(below.order < group.order);
        assert!(group.order < above.order);
    }

    #[test]
    fn a_reserved_group_stays_below_what_is_painted_after_it() {
        let mut scene = scene();
        let region = bounds(0., 0., 100., 100.);
        scene.start_group(blurred(), mask(), Some(region));
        scene.insert_primitive(quad(10., 10., 20., 20.));
        scene.end_group();
        scene.insert_primitive(quad(10., 10., 20., 20.));
        scene.finish();

        assert!(scene.groups[0].order < scene.quads[0].order);
    }

    #[test]
    fn nested_groups_composite_into_the_group_around_them() {
        let mut scene = scene();
        scene.start_group(blurred(), mask(), None);
        scene.insert_primitive(quad(100., 100., 40., 40.));
        scene.start_group(blurred(), mask(), None);
        scene.insert_primitive(quad(110., 110., 10., 10.));
        scene.insert_primitive(quad(112., 112., 10., 10.));
        scene.end_group();
        scene.end_group();

        assert_eq!(scene.groups.len(), 1);
        let outer = &scene.groups[0];
        assert_eq!(outer.scene.groups.len(), 1);
        assert_eq!(outer.scene.quads.len(), 1);
        let inner = &outer.scene.groups[0];
        assert_eq!(inner.scene.quads.len(), 2);
        // The inner group's position is relative to the outer group's origin.
        assert_eq!(
            inner.bounds.origin.x.0 + outer.bounds.origin.x.0,
            110. - 6.
        );
        // The outer group covers the inner one and the margin around both.
        assert_eq!(outer.bounds, bounds(94., 94., 52., 52.));
    }

    #[test]
    fn replaying_operations_rebuilds_the_same_groups() {
        let mut previous = scene();
        previous.insert_primitive(quad(0., 0., 10., 10.));
        let start = previous.len();
        previous.start_group(blurred(), mask(), None);
        previous.insert_primitive(quad(40., 40., 20., 20.));
        previous.insert_primitive(quad(45., 45., 20., 20.));
        previous.end_group();
        let end = previous.len();
        previous.finish();

        let mut next = scene();
        next.replay(start..end, &previous);
        next.finish();

        assert!(next.quads.is_empty());
        assert_eq!(next.groups.len(), 1);
        assert_eq!(next.groups[0].bounds, previous.groups[0].bounds);
        assert_eq!(next.groups[0].scene.quads.len(), 2);
        assert_eq!(next.len(), end - start);
    }

    fn narrow() -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: bounds(0., 0., 50., 50.),
            ..mask()
        }
    }

    fn painted_around_an_escaped_quad(scene: &mut Scene) {
        scene.start_group(fade(0.5), narrow(), None);
        let mut inside = quad(10., 10., 20., 20.);
        inside.content_mask = narrow();
        scene.insert_primitive(inside);
        scene.widen_groups(mask());
        scene.insert_primitive(quad(100., 100., 20., 20.));
        scene.end_group();
    }

    #[test]
    fn a_group_widens_to_the_mask_of_an_escaped_primitive() {
        let mut scene = scene();
        painted_around_an_escaped_quad(&mut scene);
        scene.finish();

        assert_eq!(scene.groups[0].bounds, bounds(10., 10., 110., 110.));
        assert_eq!(scene.groups[0].content_mask.bounds, mask().bounds);
    }

    #[test]
    fn a_group_that_is_not_widened_stays_cut_to_its_start_mask() {
        let mut scene = scene();
        scene.start_group(fade(0.5), narrow(), None);
        scene.insert_primitive(quad(10., 10., 20., 20.));
        scene.insert_primitive(quad(100., 100., 20., 20.));
        scene.end_group();

        assert_eq!(scene.groups[0].bounds, bounds(10., 10., 40., 40.));
        assert_eq!(scene.groups[0].content_mask, narrow());
    }

    #[test]
    fn a_replayed_group_is_widened_too() {
        let mut previous = scene();
        painted_around_an_escaped_quad(&mut previous);
        let end = previous.len();
        previous.finish();

        let mut next = scene();
        next.replay(0..end, &previous);
        next.finish();

        assert_eq!(next.groups[0].bounds, previous.groups[0].bounds);
        assert_eq!(next.groups[0].content_mask, previous.groups[0].content_mask);
    }

    #[test]
    fn without_group_support_the_opacity_is_applied_per_primitive() {
        let mut scene = Scene::default();
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(quad(0., 0., 10., 10.));
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(quad(20., 0., 10., 10.));
        scene.end_group();
        scene.end_group();
        scene.insert_primitive(quad(40., 0., 10., 10.));

        assert!(scene.groups.is_empty());
        let alphas: Vec<f32> = scene
            .quads
            .iter()
            .map(|quad| quad.background.as_solid().unwrap().a)
            .collect();
        assert_eq!(alphas, vec![0.5, 0.25, 1.]);
    }

    #[test]
    fn a_replay_fades_what_it_puts_without_group_support_as_painting_it_there_does() {
        let mut sprite = glyph(10., 10.);
        sprite.color = red();
        let primitives: [Primitive; 3] = [quad(0., 0., 10., 10.).into(), sprite.into(), quad(900., 900., 10., 10.).into()];
        let mut recorded = Scene::default();
        for primitive in &primitives {
            recorded.insert_primitive(primitive.clone());
        }
        let fading = || {
            let mut scene = Scene::default();
            scene.start_group(fade(0.5), mask(), None);
            scene
        };
        let mut painted = fading();
        for primitive in &primitives {
            painted.insert_primitive(primitive.clone());
        }
        let mut replayed = fading();
        replayed.replay(0..recorded.len(), &recorded);
        let mut moved = fading();
        moved.replay_translated(
            &recorded.paint_operations,
            point(ScaledPixels(0.), ScaledPixels(0.)),
            &clip(-1000., -1000., 3000., 3000.),
            PrimitiveCount::Replayed,
        );

        for scene in [&mut painted, &mut replayed, &mut moved] {
            scene.finish();
        }
        for scene in [&replayed, &moved] {
            assert_eq!(describe(scene), describe(&painted));
            assert_eq!(scene.quads.len(), 1, "the quad the mask clips away is recorded and not put");
            assert_eq!(scene.quads[0].background.as_solid().unwrap().a, painted.quads[0].background.as_solid().unwrap().a);
            assert_eq!(scene.monochrome_sprites[0].color.a, painted.monochrome_sprites[0].color.a);
            assert_eq!(scene.monochrome_sprites[0].color.a, 0.5);
            assert_eq!(scene.monochrome_sprites[0].order, painted.monochrome_sprites[0].order);
        }
    }

    #[test]
    fn text_clips_keep_a_copy_of_the_glyphs_for_the_group_before_them() {
        let mut scene = scene();
        let region = bounds(0., 0., 100., 50.);
        scene.start_text_clip();
        let effect = GroupEffect {
            text_mask: true,
            reference: region,
            ..GroupEffect::default()
        };
        scene.start_group(effect, mask(), Some(region));
        scene.insert_primitive(quad(0., 0., 100., 50.));
        scene.end_group();
        scene.insert_primitive(glyph(10., 10.));
        scene.insert_primitive(glyph(20., 10.));
        scene.end_text_clip();
        // Glyphs painted once the clip is over don't count.
        scene.insert_primitive(glyph(30., 10.));
        scene.finish();

        assert_eq!(scene.monochrome_sprites.len(), 3, "the glyphs still paint normally");
        let mask_scene = scene.groups[0].text_mask.as_ref().expect("the group has a text mask");
        assert_eq!(mask_scene.monochrome_sprites.len(), 2);
        // Opaque, whatever colour the text has.
        assert_eq!(mask_scene.monochrome_sprites[0].color.a, 1.);
    }

    #[test]
    fn a_text_clip_masks_by_an_emoji_but_not_by_an_image() {
        let mut scene = scene();
        let region = bounds(0., 0., 100., 50.);
        scene.start_text_clip();
        let effect = GroupEffect {
            text_mask: true,
            reference: region,
            ..GroupEffect::default()
        };
        scene.start_group(effect, mask(), Some(region));
        scene.insert_primitive(quad(0., 0., 100., 50.));
        scene.end_group();
        let sprite = PolychromeSprite {
            order: 0,
            nearest_neighbor: false.into(),
            grayscale: false.into(),
            opacity: 1.,
            bounds: bounds(10., 10., 8., 8.),
            content_mask: mask(),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
            tile: glyph(0., 0.).tile,
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            clip_transformation: TransformationMatrix::unit(),
        };
        scene.insert_primitive(sprite);
        scene.insert_image(sprite);
        scene.end_text_clip();
        scene.finish();

        assert_eq!(scene.polychrome_sprites.len(), 2, "both paint");
        let mask_scene = scene.groups[0].text_mask.as_ref().expect("the group has a text mask");
        assert_eq!(mask_scene.polychrome_sprites.len(), 1);
    }

    #[test]
    fn groups_are_batched_in_order_with_the_primitives() {
        let mut scene = scene();
        scene.insert_primitive(quad(0., 0., 100., 100.));
        scene.start_group(blurred(), mask(), None);
        scene.insert_primitive(quad(40., 40., 20., 20.));
        scene.end_group();
        scene.insert_primitive(quad(45., 45., 10., 10.));
        scene.finish();

        let batches: Vec<String> = scene.batches().map(|batch| batch.label()).collect();
        assert_eq!(
            batches,
            vec!["quads (1)", "effect groups (1)", "quads (1)"]
        );
    }

    #[test]
    fn painted_quads_include_the_ones_inside_groups() {
        let mut scene = scene();
        scene.start_group(blurred(), mask(), None);
        scene.insert_primitive(quad(100., 120., 20., 20.));
        scene.end_group();
        let quads = scene.quads_with_groups();
        assert_eq!(quads.len(), 1);
        assert_eq!(quads[0].bounds, bounds(100., 120., 20., 20.));
    }

    #[test]
    fn a_hidden_scene_drops_primitives_and_replays_what_was_recorded() {
        let mut recorded = scene();
        recorded.insert_primitive(quad(0., 0., 10., 10.));
        recorded.set_hidden(true);
        recorded.insert_primitive(quad(20., 0., 10., 10.));
        recorded.set_hidden(false);
        recorded.insert_primitive(quad(40., 0., 10., 10.));
        assert_eq!(recorded.quads.len(), 2);

        let mut replayed = scene();
        replayed.set_hidden(true);
        replayed.replay(0..recorded.len(), &recorded);
        assert!(replayed.hidden, "replay leaves the flag as it found it");
        replayed.set_hidden(false);
        assert_eq!(replayed.quads.len(), 2);
    }

    #[test]
    fn a_huge_backdrop_box_is_cut_to_the_content_mask() {
        let mut scene = scene();
        let backdrop = GroupEffect {
            backdrop_filters: vec![ResolvedFilter::blur(crate::MAX_BLUR_SIGMA)],
            reference: bounds(-1.0e7, -1.0e7, 2.0e7, 2.0e7),
            ..GroupEffect::default()
        };
        scene.start_group(backdrop, mask(), None);
        scene.end_group();
        assert_eq!(scene.groups.len(), 1);
        assert_eq!(scene.groups[0].bounds, bounds(0., 0., WINDOW, WINDOW));
    }

    #[test]
    fn a_huge_blur_only_reaches_a_bounded_margin() {
        let mut scene = scene();
        let effect = GroupEffect {
            filters: vec![crate::FilterFunction::Blur(crate::px(1.0e9)).resolve(1.)],
            ..GroupEffect::default()
        };
        scene.start_group(effect, mask(), None);
        scene.insert_primitive(quad(0., 0., WINDOW, WINDOW));
        scene.end_group();
        let bounds = scene.groups[0].bounds;
        let reach = 3. * crate::MAX_BLUR_SIGMA;
        assert_eq!(bounds.origin.x.0, -reach);
        assert_eq!(bounds.size.width.0, WINDOW + 2. * reach);
        assert!(bounds.size.height.0 <= crate::MAX_GROUP_EXTENT);
    }

    #[test]
    fn a_group_never_exceeds_the_largest_texture() {
        let mut scene = scene();
        let wide = ContentMask {
            bounds: bounds(0., 0., 1.0e6, 1.0e6),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        };
        let mut huge = quad(0., 0., 1.0e6, 1.0e6);
        huge.content_mask = wide;
        scene.start_group(blurred(), wide, None);
        scene.insert_primitive(huge);
        scene.end_group();
        let bounds = scene.groups[0].bounds;
        assert_eq!(bounds.size.width.0, crate::MAX_GROUP_EXTENT);
        assert_eq!(bounds.size.height.0, crate::MAX_GROUP_EXTENT);
    }

    #[test]
    fn a_fully_faded_group_paints_nothing_even_over_a_backdrop() {
        let mut scene = scene();
        let effect = GroupEffect {
            opacity: 0.,
            backdrop_filters: vec![ResolvedFilter::blur(2.)],
            reference: bounds(10., 10., 50., 50.),
            ..GroupEffect::default()
        };
        scene.start_group(effect, mask(), None);
        scene.insert_primitive(quad(10., 10., 20., 20.));
        scene.insert_primitive(quad(15., 15., 20., 20.));
        scene.end_group();
        scene.finish();
        assert!(scene.groups.is_empty());
        assert!(scene.quads.is_empty());
    }

    fn clip(x: f32, y: f32, width: f32, height: f32) -> ReplayClip {
        ReplayClip {
            snapped: bounds(x, y, width, height),
            plain: bounds(x, y, width, height),
        }
    }

    fn masked(content_mask: ContentMask<ScaledPixels>, shift: f32, clip: &Bounds<ScaledPixels>) -> ContentMask<ScaledPixels> {
        let mut mask = content_mask;
        translate_mask(&mut mask, point(ScaledPixels(0.), ScaledPixels(shift)));
        clip_mask(&mut mask, clip);
        mask
    }

    fn describe(scene: &Scene) -> String {
        scene.describe_operations(0..scene.len(), false)
    }

    #[test]
    fn a_translated_replay_is_the_scene_painted_where_it_lands() {
        let region = ContentMask {
            bounds: bounds(0., 0., WINDOW, 3. * WINDOW),
            ..mask()
        };
        let mut recorded = scene();
        let mut rows = [quad(10., 10., 50., 20.), quad(10., 120., 50., 20.), quad(10., 700., 50., 20.)];
        for row in &mut rows {
            row.content_mask = region;
            recorded.insert_quad(*row);
        }
        recorded.push_layer(bounds(0., 100., 100., 100.));
        let mut sprite = glyph(20., 130.);
        sprite.content_mask = region;
        recorded.insert_primitive(sprite);
        recorded.pop_layer();
        recorded.push_layer(bounds(0., 800., 100., 100.));
        recorded.pop_layer();

        // The viewport slid up by 100 px: what was at 120 is at 20.
        let viewport = clip(0., 0., WINDOW, 150.);
        let mut replayed = scene();
        replayed.replay_translated(
            &recorded.paint_operations,
            point(ScaledPixels(0.), ScaledPixels(-100.)),
            &viewport,
            PrimitiveCount::Replayed,
        );

        let mut painted = scene();
        for row in &rows {
            let mut row = *row;
            row.bounds.origin.y.0 -= 100.;
            row.content_mask = masked(region, -100., &viewport.snapped);
            painted.insert_quad(row);
        }
        painted.push_layer(bounds(0., 0., 100., 100.));
        let mut sprite = glyph(20., 30.);
        sprite.content_mask = masked(region, -100., &viewport.snapped);
        painted.insert_primitive(sprite);
        painted.pop_layer();
        painted.push_layer(Bounds::default());
        painted.pop_layer();

        assert_eq!(describe(&replayed), describe(&painted));
        assert_eq!(replayed.quads.len(), 1, "the rows at 10 and 700 are clipped away");
        replayed.finish();
        painted.finish();
        let orders = |scene: &Scene| scene.quads.iter().map(|quad| quad.order).collect::<Vec<_>>();
        assert_eq!(orders(&replayed), orders(&painted));
    }

    /// A recording with a quad, glyphs, a layer and a group.
    fn varied_recording() -> Vec<PaintOperation> {
        let mut recorded = scene();
        recorded.insert_quad(quad(10., 10., 50., 20.));
        recorded.push_layer(bounds(0., 100., 100., 100.));
        recorded.insert_primitive(glyph(20., 130.));
        recorded.pop_layer();
        recorded.start_group(fade(0.5), mask(), None);
        recorded.insert_primitive(glyph(40., 40.));
        recorded.end_group();
        recorded.insert_primitive(glyph(60., 60.));
        recorded.into_operations()
    }

    #[test]
    fn operations_written_over_slots_are_the_operations_iterated_whatever_the_slots_held() {
        let recording = varied_recording();
        let delta = point(ScaledPixels(5.), ScaledPixels(-3.));
        let viewport = clip(0., 0., 80., 90.);
        let iterated: Vec<PaintOperation> = TranslatedOperations::new(&recording, delta, &viewport).collect();

        // Slots of the same kinds, of other kinds, and of ones that are not primitives.
        let other_kinds = || {
            let mut other = scene();
            other.insert_primitive(glyph(300., 300.));
            other.insert_quad(quad(1., 1., 2., 2.));
            other.push_layer(bounds(0., 0., 5., 5.));
            other.pop_layer();
            other.insert_primitive(glyph(310., 310.));
            let mut operations = other.into_operations();
            operations.resize(recording.len(), PaintOperation::EndLayer);
            operations
        };
        for mut slots in [recording.clone(), other_kinds()] {
            TranslatedOperations::new(&recording, delta, &viewport).overwrite(&mut slots);
            let text = |operations: &[PaintOperation]| {
                let mut scene = scene();
                scene.paint_operations = operations.to_vec();
                describe(&scene)
            };
            assert_eq!(text(&slots), text(&iterated));
        }
    }

    #[test]
    fn a_translated_replay_inside_an_open_group_places_what_painting_there_places() {
        let recording = varied_recording();
        let delta = point(ScaledPixels(5.), ScaledPixels(-3.));
        let viewport = clip(0., 0., 80., 90.);
        for effect_groups in [true, false] {
            let mut replayed = scene();
            replayed.set_effect_groups_enabled(effect_groups);
            replayed.insert_quad(quad(0., 0., 10., 10.));
            replayed.start_group(fade(0.5), mask(), None);
            replayed.replay_translated(&recording, delta, &viewport, PrimitiveCount::Replayed);
            replayed.end_group();
            replayed.finish();

            let mut painted = scene();
            painted.set_effect_groups_enabled(effect_groups);
            painted.insert_quad(quad(0., 0., 10., 10.));
            painted.start_group(fade(0.5), mask(), None);
            for operation in TranslatedOperations::new(&recording, delta, &viewport) {
                painted.replay_operation(&operation);
            }
            painted.end_group();
            painted.finish();

            assert_eq!(describe(&replayed), describe(&painted));
            assert_eq!(drawn(&replayed), drawn(&painted));
        }
    }

    #[test]
    fn sprites_are_sorted_by_order_then_texture_and_equal_ones_keep_their_places() {
        let kinds = [AtlasTextureKind::Monochrome, AtlasTextureKind::Polychrome, AtlasTextureKind::Subpixel];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for count in [0, 1, 2, 17, 300] {
            let mut sprites: Vec<MonochromeSprite> = (0..count)
                .map(|at| {
                    let mut sprite = glyph(at as f32, 0.);
                    sprite.order = next(6) as DrawOrder;
                    sprite.tile.texture_id = AtlasTextureId { index: next(4) as u32, kind: kinds[next(3) as usize] };
                    sprite
                })
                .collect();
            let mut expected = sprites.clone();
            expected.sort_by_key(sprite_key);
            sort_items(&mut sprites, sprite_sort_key, None);
            let places = |sprites: &[MonochromeSprite]| sprites.iter().map(|sprite| sprite.bounds.origin.x.0 as u32).collect::<Vec<_>>();
            assert_eq!(places(&sprites), places(&expected), "{count} sprites");
        }
    }

    #[test]
    fn a_recorder_that_was_used_records_as_a_new_one_does_and_keeps_its_room() {
        let mut parent = scene();
        parent.set_hidden(false);
        let mut recorder = parent.recorder();
        for operation in varied_recording().iter() {
            recorder.replay_operation(operation);
        }
        let first = recorder.take_operations();
        let text = |operations: &[PaintOperation]| {
            let mut scene = scene();
            scene.paint_operations = operations.to_vec();
            describe(&scene)
        };
        assert_eq!(text(&first), text(&varied_recording()));
        assert!(recorder.paint_operations.is_empty());
        let room = recorder.paint_operations.capacity();
        assert!(room >= first.len(), "the log keeps the room it grew to");
        assert!(recorder.counts.bounds_inserts > 0);

        parent.set_effect_groups_enabled(false);
        recorder.become_recorder_of(&parent);
        assert_eq!(recorder.counts.bounds_inserts, 0, "what the last recording counted is not counted again");
        assert!(!recorder.effect_groups_enabled());
        for operation in varied_recording().iter() {
            recorder.replay_operation(operation);
        }
        let mut fresh = parent.recorder();
        for operation in varied_recording().iter() {
            fresh.replay_operation(operation);
        }
        assert_eq!(describe(&recorder), describe(&fresh));
        assert_eq!(recorder.paint_operations.capacity(), room);
        assert_eq!(drawn(&recorder), drawn(&fresh));
    }

    #[test]
    fn a_translated_sprite_keeps_its_place_under_its_transformation() {
        let rotated = TransformationMatrix::unit().rotate(crate::Radians(0.5)).scale(size(2., 3.));
        let draws_at = |sprite: &MonochromeSprite| {
            let origin = sprite.bounds.origin;
            sprite.transformation.apply(Point::new(origin.x.0.into(), origin.y.0.into()).map(|v: crate::Pixels| v))
        };
        let mut recorded = scene();
        let mut sprite = glyph(10., 10.);
        sprite.transformation = rotated;
        recorded.insert_primitive(sprite);

        let delta = point(ScaledPixels(7.), ScaledPixels(-4.));
        let mut replayed = scene();
        replayed.replay_translated(&recorded.paint_operations, delta, &clip(-100., -100., 1000., 1000.), PrimitiveCount::Replayed);
        let moved = replayed.monochrome_sprites[0];
        let before = draws_at(&sprite);
        let after = draws_at(&moved);
        assert!((after.x.0 - before.x.0 - delta.x.0).abs() < 1e-4);
        assert!((after.y.0 - before.y.0 - delta.y.0).abs() < 1e-4);
    }

    #[test]
    fn a_translated_replay_clips_inside_the_exact_group_by_its_own_mask_only() {
        let inner = ContentMask {
            bounds: bounds(0., 0., 500., 500.),
            ..mask()
        };
        let mut recorded = scene();
        recorded.start_group(
            GroupEffect {
                exact_clip: true,
                ..GroupEffect::default()
            },
            mask(),
            None,
        );
        recorded.begin_replaced(false);
        let mut inside = quad(10., 10., 20., 20.);
        inside.content_mask = inner;
        recorded.insert_quad(inside);
        recorded.end_replaced();
        recorded.end_group();

        let mut replayed = scene();
        replayed.replay_translated(
            &recorded.paint_operations,
            point(ScaledPixels(0.), ScaledPixels(0.)),
            &clip(0., 0., 100., 100.),
            PrimitiveCount::Replayed,
        );
        assert_eq!(replayed.groups.len(), 1);
        assert_eq!(replayed.groups[0].content_mask.bounds, bounds(0., 0., 100., 100.));
        assert_eq!(replayed.groups[0].scene.quads[0].content_mask.bounds.size.width.0 > 0., true);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_fade_over_a_lone_surface_keeps_the_group() {
        use core_video::pixel_buffer::CVPixelBuffer;
        let image_buffer = CVPixelBuffer::new(
            core_video::pixel_buffer::kCVPixelFormatType_32BGRA,
            4,
            4,
            None,
        )
        .unwrap();
        let mut scene = scene();
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(PaintSurface {
            order: 0,
            bounds: bounds(10., 10., 20., 20.),
            content_mask: mask(),
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            image_buffer,
        });
        scene.end_group();
        assert_eq!(scene.groups.len(), 1);
        assert!(scene.surfaces.is_empty());
        assert_eq!(scene.groups[0].scene.surfaces.len(), 1);
    }

    /// Everything a renderer reads of a scene, with the draw orders, groups included.
    fn drawn(scene: &Scene) -> String {
        let mut text = format!("{:?}\n{:?}\n{:?}\n", scene.quads, scene.monochrome_sprites, scene.shadows);
        for group in &scene.groups {
            text.push_str(&format!(
                "group {} {} {:?} {:?}\n{}",
                group.id,
                group.order,
                group.bounds,
                group.effect,
                drawn(&group.scene)
            ));
        }
        text
    }

    /// A page: a card, a faded group of two overlapping quads over it, a layer and text on top.
    /// `accent` and `moved` are what a patch changes.
    fn page(accent: Hsla, moved: f32) -> Scene {
        let mut scene = scene();
        scene.insert_primitive(quad(0., 0., 300., 200.));
        scene.start_group(fade(0.5), mask(), None);
        scene.insert_primitive(Quad { background: accent.into(), ..quad(20., 20., 60., 60.) });
        scene.insert_primitive(quad(40. + moved, 40., 60., 60.));
        scene.end_group();
        scene.push_layer(bounds(120., 20., 100., 100.));
        scene.insert_primitive(quad(130., 30., 20., 20.));
        scene.insert_primitive(quad(140., 40., 20., 20.));
        scene.pop_layer();
        for column in 0..6 {
            scene.insert_primitive(glyph(10. + column as f32 * 9., 150.));
        }
        scene.start_group(fade(0.25), mask(), None);
        scene.insert_primitive(quad(200., 150., 40., 40.));
        scene.end_group();
        scene.finish();
        scene
    }

    /// The operations of `page(accent, moved)` where a patch wrote the ones of `patched`.
    fn patched_page(accent: Hsla, patched_accent: Hsla, moved: f32) -> Scene {
        let mut scene = page(accent, 0.);
        let operations = page(patched_accent, moved).into_operations();
        assert_eq!(operations.len(), scene.paint_operations.len());
        for (slot, painted) in scene.paint_operations.iter_mut().zip(operations) {
            slot.clone_from(&painted);
        }
        scene
    }

    #[test]
    fn a_scene_made_again_with_other_colors_is_the_scene_painted_so_without_the_tree() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        let mut scene = patched_page(red(), green, 0.);
        let inserts = scene.counts.bounds_inserts;
        scene.rebuild_from_operations();
        assert_eq!(drawn(&scene), drawn(&page(green, 0.)));
        assert_eq!(scene.counts.bounds_inserts, inserts, "no order was worked out");
    }

    #[test]
    fn a_scene_made_again_after_something_moved_is_the_scene_painted_so() {
        let mut scene = patched_page(red(), red(), 30.);
        let inserts = scene.counts.bounds_inserts;
        scene.rebuild_from_operations();
        assert_eq!(drawn(&scene), drawn(&page(red(), 30.)));
        assert!(scene.counts.bounds_inserts > inserts, "the orders were worked out again");
    }

    #[test]
    fn a_scene_made_again_keeps_the_log_it_is_made_from_and_does_not_record_it_again() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        for moved in [0., 30.] {
            for orders_reused in [true, false] {
                let mut scene = patched_page(red(), green, moved);
                let log = scene.paint_operations.as_ptr();
                let operations = scene.describe_operations(0..scene.len(), false);
                if orders_reused {
                    scene.rebuild_from_operations();
                } else {
                    scene.rebuild_moved();
                }
                assert_eq!(scene.paint_operations.as_ptr(), log, "the log is the one that was there");
                assert_eq!(scene.describe_operations(0..scene.len(), false), operations);
                assert_eq!(scene.rebuilt, None);
                assert_eq!(drawn(&scene), drawn(&page(green, moved)));
            }
        }
    }

    #[test]
    fn a_scene_made_again_from_orders_takes_what_is_painted_in_it_after_as_one_painted_so() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        let mut scene = patched_page(red(), green, 0.);
        scene.rebuild_from_operations();
        scene.rebuild_from_operations();
        scene.insert_primitive(quad(5., 5., 100., 100.));
        scene.finish();
        let mut painted = page(green, 0.);
        painted.insert_primitive(quad(5., 5., 100., 100.));
        painted.finish();
        assert_eq!(drawn(&scene), drawn(&painted));
    }

    /// What a page paints that a patch can change: a card, two quads in a layer, a row of glyphs
    /// with the atlas texture each has, a border-only quad (drawn as strips) and a quad in a group.
    struct Flat {
        card: Hsla,
        layered: Hsla,
        textures: [u32; 6],
        glyph_x: f32,
        card_width: f32,
        group: Hsla,
        border: Hsla,
    }

    impl Flat {
        fn new() -> Self {
            Self {
                card: red(),
                layered: red(),
                textures: [1, 2, 3, 4, 5, 6],
                glyph_x: 10.,
                card_width: 300.,
                group: red(),
                border: red(),
            }
        }

        fn scene(&self) -> Scene {
            let mut scene = scene();
            scene.insert_primitive(Quad { background: self.card.into(), ..quad(0., 0., self.card_width, 200.) });
            scene.push_layer(bounds(120., 20., 100., 100.));
            scene.insert_primitive(Quad { background: self.layered.into(), ..quad(130., 30., 20., 20.) });
            scene.insert_primitive(quad(140., 40., 20., 20.));
            scene.pop_layer();
            for (column, texture) in self.textures.into_iter().enumerate() {
                let mut sprite = glyph(self.glyph_x + column as f32 * 9., 150.);
                sprite.tile.texture_id.index = texture;
                scene.insert_primitive(sprite);
            }
            scene.insert_quad(Quad {
                background: Hsla::transparent_black().into(),
                border_widths: Edges::all(ScaledPixels(2.)),
                border_colors: Edges::all(self.border),
                ..quad(220., 150., 60., 40.)
            });
            scene.start_group(fade(0.5), mask(), None);
            scene.insert_primitive(Quad { background: self.group.into(), ..quad(200., 250., 40., 40.) });
            scene.end_group();
            scene.finish();
            scene
        }
    }

    /// A scene made again from `shown`'s log, as the first patch does, and the patch of it to what
    /// `painted` paints: whether it was written in place. As a patch does, the others are made
    /// again from the log.
    fn patched(shown: &Flat, painted: &Flat) -> (Scene, bool) {
        let mut scene = shown.scene();
        scene.rebuild_from_operations();
        let painted_operations = painted.scene().into_operations();
        let edits: Vec<(usize, &PaintOperation)> = painted_operations
            .iter()
            .enumerate()
            .filter(|(at, operation)| operation.differs_from(&scene.paint_operations[*at]))
            .collect();
        let mut written = 0;
        let in_place = scene.patch_in_place(edits.iter().copied(), &mut written);
        if !in_place {
            for (slot, operation) in scene.paint_operations.iter_mut().zip(&painted_operations) {
                slot.clone_from(operation);
            }
            scene.rebuild_from_operations();
        }
        (scene, in_place)
    }

    #[test]
    fn a_patch_that_only_recolors_writes_the_primitives_in_place() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        let painted = Flat { card: green, layered: green, ..Flat::new() };
        let mut scene = Flat::new().scene();
        scene.rebuild_from_operations();
        let inserts = scene.counts.bounds_inserts;
        let operations = painted.scene().into_operations();
        let edits: Vec<_> = operations
            .iter()
            .enumerate()
            .filter(|(at, operation)| operation.differs_from(&scene.paint_operations[*at]))
            .collect();
        assert_eq!(edits.len(), 2);
        let mut written = 0;
        assert!(scene.patch_in_place(edits.iter().copied(), &mut written));
        assert_eq!(written, 2);
        assert_eq!(scene.counts.bounds_inserts, inserts);
        assert_eq!(scene.describe_primitives(), painted.scene().describe_primitives());
        assert_eq!(scene.describe_drawn(), painted.scene().describe_drawn());
    }

    #[test]
    fn a_scene_patched_in_place_is_patched_again_in_place() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        let mut scene = Flat::new().scene();
        scene.rebuild_from_operations();
        for color in [green, red(), green] {
            let painted = Flat { card: color, ..Flat::new() };
            let operations = painted.scene().into_operations();
            let edits: Vec<_> = operations
                .iter()
                .enumerate()
                .filter(|(at, operation)| operation.differs_from(&scene.paint_operations[*at]))
                .collect();
            assert!(scene.patch_in_place(edits.iter().copied(), &mut 0));
            assert_eq!(scene.describe_primitives(), painted.scene().describe_primitives());
        }
    }

    #[test]
    fn operations_are_told_apart_by_their_fields_and_a_marker_by_its_kind() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        let flat = Flat::new().scene().into_operations();
        let other = Flat { card: green, ..Flat::new() }.scene().into_operations();
        assert_eq!(flat.len(), other.len());
        for (a, b) in flat.iter().zip(&flat) {
            assert!(!a.differs_from(b), "an operation does not differ from itself: {a:?}");
        }
        assert!(
            flat.iter().zip(&other).any(|(a, b)| a.differs_from(b)),
            "the card of another colour paints differently"
        );
        // How a recording is put elsewhere is not how it paints.
        assert!(!PaintOperation::Replaced { derived: true }.differs_from(&PaintOperation::Replaced { derived: false }));
        assert!(PaintOperation::Replaced { derived: true }.differs_from(&PaintOperation::EndReplaced));
    }

    #[test]
    fn a_scene_not_made_again_has_no_slots_to_write_in() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        let mut scene = Flat::new().scene();
        let operations = Flat { card: green, ..Flat::new() }.scene().into_operations();
        assert!(!scene.patch_in_place([(0, &operations[0])].into_iter(), &mut 0));
    }

    #[test]
    fn a_patch_that_moves_a_primitive_is_made_again_from_the_log() {
        let painted = Flat { card_width: 250., ..Flat::new() };
        let (scene, in_place) = patched(&Flat::new(), &painted);
        assert!(!in_place);
        assert_eq!(scene.describe_primitives(), painted.scene().describe_primitives());
    }

    #[test]
    fn a_patch_of_a_primitive_in_a_group_or_drawn_as_strips_is_made_again_from_the_log() {
        let green = Hsla { h: 0.33, s: 1., l: 0.5, a: 1. };
        for (name, painted) in [("group", Flat { group: green, ..Flat::new() }), ("border", Flat { border: green, ..Flat::new() })] {
            let (scene, in_place) = patched(&Flat::new(), &painted);
            assert!(!in_place, "{name}");
            assert_eq!(scene.describe_primitives(), painted.scene().describe_primitives());
        }
    }

    #[test]
    fn a_glyph_that_gets_a_texture_that_sorts_it_elsewhere_is_made_again_from_the_log() {
        // Same order, so the texture decides: 3 to 9 passes 4, 5 and 6.
        let passes = Flat { textures: [1, 2, 9, 4, 5, 6], ..Flat::new() };
        let (scene, in_place) = patched(&Flat::new(), &passes);
        assert!(!in_place);
        assert_eq!(scene.describe_primitives(), passes.scene().describe_primitives());
    }

    #[test]
    fn a_glyph_that_gets_a_texture_between_its_neighbors_is_written_in_place() {
        let shown = Flat { textures: [10, 20, 30, 40, 50, 60], ..Flat::new() };
        let painted = Flat { textures: [10, 20, 35, 40, 50, 60], ..Flat::new() };
        let (scene, in_place) = patched(&shown, &painted);
        assert!(in_place);
        assert_eq!(scene.describe_primitives(), painted.scene().describe_primitives());
    }

    fn glyph_in(texture: u32, tile: u32, x: f32) -> MonochromeSprite {
        let mut sprite = glyph(x, 150.);
        sprite.tile.texture_id.index = texture;
        sprite.tile.tile_id = TileId(tile);
        sprite
    }

    #[test]
    fn sprites_of_one_order_keep_the_order_they_were_painted_in_within_a_texture_and_group_by_texture() {
        // Eight glyphs side by side get one order. The tile ids run the other way from the paint order.
        let mut scene = scene();
        for (column, texture) in [1, 0, 1, 0, 1, 0, 1, 0].into_iter().enumerate() {
            scene.insert_primitive(glyph_in(texture, 100 - column as u32, 10. + column as f32 * 10.));
        }
        scene.finish();
        let sorted: Vec<(u32, f32)> = scene
            .monochrome_sprites
            .iter()
            .map(|sprite| (sprite.tile.texture_id.index, sprite.bounds.origin.x.0))
            .collect();
        assert_eq!(
            sorted,
            [(0, 20.), (0, 40.), (0, 60.), (0, 80.), (1, 10.), (1, 30.), (1, 50.), (1, 70.)],
            "grouped by texture, painted order within one"
        );
        let batches = scene.batches().count();
        assert_eq!(batches, 2, "one batch for each texture");
    }

    #[test]
    fn a_sprite_over_another_is_painted_after_it_whatever_its_texture() {
        let mut scene = scene();
        scene.insert_primitive(glyph_in(5, 1, 10.));
        scene.insert_primitive(glyph_in(0, 2, 12.));
        scene.finish();
        let textures: Vec<u32> = scene.monochrome_sprites.iter().map(|sprite| sprite.tile.texture_id.index).collect();
        assert_eq!(textures, [5, 0], "the order of an overlapping sprite is higher, and the key leads with it");
    }

    #[test]
    fn sorting_in_place_moves_every_kind_to_where_a_stable_sort_puts_it() {
        let mut scene = scene();
        // Quads that overlap get rising orders; a quad apart from them shares the first one's.
        for index in 0..40 {
            let x = (index % 8) as f32 * 40.;
            let y = (index / 8) as f32 * 40.;
            scene.insert_primitive(Quad { background: Hsla { h: index as f32 / 40., s: 1., l: 0.5, a: 1. }.into(), ..quad(x, y, 30., 30.) });
            scene.insert_primitive(glyph_in(index % 3, 100 - index, x + 2.));
        }
        scene.insert_primitive(quad(0., 0., 400., 400.));
        scene.finish();
        assert!(scene.quads.windows(2).all(|pair| pair[0].order <= pair[1].order));
        assert!(scene
            .monochrome_sprites
            .windows(2)
            .all(|pair| (pair[0].order, pair[0].tile.texture_id) <= (pair[1].order, pair[1].tile.texture_id)));
        // Equal keys keep their paint order: the glyphs of a texture, in one order, run by x.
        for pair in scene.monochrome_sprites.windows(2) {
            if (pair[0].order, pair[0].tile.texture_id) == (pair[1].order, pair[1].tile.texture_id) {
                let (a, b) = (&pair[0].bounds.origin, &pair[1].bounds.origin);
                assert!((a.y.0, a.x.0) < (b.y.0, b.x.0), "painted in the order inserted");
            }
        }
    }

    #[test]
    fn operations_that_paint_the_same_have_no_difference() {
        let same = PaintOperation::Quad(quad(0., 0., 10., 10.));
        assert!(!same.differs_from(&PaintOperation::Quad(quad(0., 0., 10., 10.))));
        assert!(same.differs_from(&PaintOperation::Quad(quad(0., 0., 10., 11.))));
        assert!(same.differs_from(&PaintOperation::Quad(Quad { background: crate::blue().into(), ..quad(0., 0., 10., 10.) })));
        assert!(same.differs_from(&PaintOperation::EndLayer));
    }

    fn replay_clip(bounds: Bounds<ScaledPixels>) -> ReplayClip {
        ReplayClip { snapped: bounds, plain: bounds }
    }

    #[test]
    fn what_is_put_where_the_clip_cuts_all_of_it_is_clipped_away() {
        let operations = [PaintOperation::Quad(quad(0., 100., 10., 10.)), PaintOperation::StartLayer(bounds(0., 100., 10., 10.))];
        let reach = RecordedReach::of(&operations);
        let clip = replay_clip(bounds(0., 0., 50., 50.));
        assert!(!reach.is_clipped_away_by(point(ScaledPixels(0.), ScaledPixels(-60.)), &clip));
        assert!(reach.is_clipped_away_by(point(ScaledPixels(0.), ScaledPixels(-30.)), &clip));
        assert!(RecordedReach::of(&[PaintOperation::EndLayer]).is_clipped_away_by(point(ScaledPixels(0.), ScaledPixels(0.)), &clip));
    }

    #[test]
    fn what_is_painted_under_a_mask_the_clip_does_not_cut_is_not_told_by_a_box() {
        let under = |derived: bool| {
            [PaintOperation::Replaced { derived }, PaintOperation::Quad(quad(0., 100., 10., 10.)), PaintOperation::EndReplaced]
        };
        assert_eq!(RecordedReach::of(&under(false)), RecordedReach::Unsaid);
        assert!(matches!(RecordedReach::of(&under(true)), RecordedReach::Area(_)));
        let clipped = [PaintOperation::Replaced { derived: false }, PaintOperation::Quad(quad(0., 0., 0., 0.)), PaintOperation::EndReplaced];
        assert_eq!(RecordedReach::of(&clipped), RecordedReach::Nothing);
        // An empty box still unions its origin into the groups' content masks, so where it is told by no box.
        let widened = |bounds| [PaintOperation::WidenGroups(ContentMask { bounds, ..mask() })];
        assert_eq!(RecordedReach::of(&widened(bounds(5., 5., 0., 0.))), RecordedReach::Unsaid);
        assert_eq!(RecordedReach::of(&widened(bounds(5., 5., 10., 10.))), RecordedReach::Unsaid);
        assert!(!widened(bounds(5., 5., 0., 0.))[0].changes_no_pixel_or_order());
    }

    /// What `differs_from` says without the debug form, which is `fields_equal` having an answer.
    fn told_by_fields(left: &PaintOperation, right: &PaintOperation) -> Option<bool> {
        left.fields_equal(right, true).map(|equal| !equal)
    }

    #[test]
    fn a_quad_or_a_sprite_that_differs_in_any_one_field_differs_without_the_debug_form() {
        let base = quad(0., 0., 10., 10.);
        let moved = ScaledPixels(3.);
        let quads = [
            Quad { order: 1, ..base },
            Quad { border_styles: Edges { top: BorderStyle::Dashed, ..Edges::default() }, ..base },
            Quad { bounds: bounds(0., 0., 10., 11.), ..base },
            Quad { content_mask: ContentMask { bounds: bounds(0., 0., 5., 5.), ..mask() }, ..base },
            Quad { background: crate::blue().into(), ..base },
            Quad { border_colors: Edges::all(crate::blue()), ..base },
            Quad { border_inner_colors: Edges::all(crate::blue()), ..base },
            Quad { corner_radii: Corners::all(moved), ..base },
            Quad { corner_radii_y: Corners::all(moved), ..base },
            Quad { border_widths: Edges::all(moved), ..base },
            Quad { background_tile: BackgroundTile { width: 4., ..BackgroundTile::default() }, ..base },
            Quad { transformation: TransformationMatrix::unit().translate(Point { x: moved, y: moved }), ..base },
            Quad { local_clip: ContentMask { bounds: bounds(0., 0., 5., 5.), ..mask() }, ..base },
        ];
        let base = PaintOperation::Quad(base);
        assert_eq!(told_by_fields(&base, &base), Some(false));
        for (field, changed) in quads.into_iter().enumerate() {
            let changed = PaintOperation::Quad(changed);
            assert_eq!(told_by_fields(&base, &changed), Some(true), "quad field {field}");
            assert!(base.differs_from(&changed) && changed.differs_from(&base), "quad field {field}");
        }

        let base = glyph(0., 0.);
        let other_tile = AtlasTile { tile_id: TileId(9), ..base.tile };
        let unit_moved = TransformationMatrix::unit().translate(Point { x: moved, y: moved });
        let sprites = [
            MonochromeSprite { order: 1, ..base },
            MonochromeSprite { pad: 1, ..base },
            MonochromeSprite { bounds: bounds(0., 0., 9., 8.), ..base },
            MonochromeSprite { content_mask: ContentMask { bounds: bounds(0., 0., 5., 5.), ..mask() }, ..base },
            MonochromeSprite { color: crate::blue(), ..base },
            MonochromeSprite { tile: other_tile, ..base },
            MonochromeSprite { transformation: unit_moved, ..base },
            MonochromeSprite { local_clip: ContentMask { bounds: bounds(0., 0., 5., 5.), ..mask() }, ..base },
            MonochromeSprite { clip_transformation: unit_moved, ..base },
        ];
        let base = PaintOperation::Primitive(Primitive::MonochromeSprite(base));
        assert_eq!(told_by_fields(&base, &base), Some(false));
        for (field, changed) in sprites.into_iter().enumerate() {
            let changed = PaintOperation::Primitive(Primitive::MonochromeSprite(changed));
            assert_eq!(told_by_fields(&base, &changed), Some(true), "sprite field {field}");
            assert!(base.differs_from(&changed) && changed.differs_from(&base), "sprite field {field}");
        }

        let (layer, other_layer) = (PaintOperation::StartLayer(bounds(0., 0., 4., 4.)), PaintOperation::StartLayer(bounds(0., 0., 4., 5.)));
        assert_eq!(told_by_fields(&layer, &layer), Some(false));
        assert_eq!(told_by_fields(&layer, &other_layer), Some(true));
        let (widen, other_widen) = (PaintOperation::WidenGroups(mask()), PaintOperation::WidenGroups(ContentMask { bounds: bounds(0., 0., 5., 5.), ..mask() }));
        assert_eq!(told_by_fields(&widen, &widen), Some(false));
        assert_eq!(told_by_fields(&widen, &other_widen), Some(true));

        // A kind with no arm is left to the debug form.
        let pending = PaintOperation::PendingGlyph(pending_glyph(0., 0., mask()));
        assert_eq!(told_by_fields(&pending, &pending), None);
    }

    #[test]
    fn a_native_surface_painted_again_with_a_new_hitbox_paints_the_same() {
        let surface = |hitbox: crate::HitboxId, opacity: f32| {
            PaintOperation::NativeSurface(NativeSurfacePlaceholder {
                surface: crate::CompositionSurfaceId(3),
                bounds: bounds(10., 10., 100., 50.),
                content_mask: ContentMask { bounds: bounds(0., 0., WINDOW, WINDOW), ..ContentMask::default() },
                opacity,
                corner_radius: ScaledPixels(0.),
                overflow: crate::NativeSurfaceOverflow::Clip,
                captures_pointer: false,
                hitbox,
                order: 0,
            })
        };
        let kept = crate::HitboxId::placeholder();
        assert!(!surface(kept, 1.).differs_from(&surface(kept.next(), 1.)), "only the hitbox id differs");
        assert!(surface(kept, 1.).differs_from(&surface(kept, 0.5)), "an opacity that differs is a difference");
    }

    fn pending_glyph(x: f32, y: f32, content_mask: ContentMask<ScaledPixels>) -> PendingGlyph {
        PendingGlyph {
            params: RenderGlyphParams {
                font_id: crate::FontId(0),
                glyph_id: crate::GlyphId(1),
                font_size: crate::px(10.),
                subpixel_variant: Point::default(),
                scale_factor: 1.,
                is_emoji: false,
                subpixel_rendering: false,
                luminance_bucket: 0,
                font_smoothing: crate::FontSmoothing::Auto,
                transform: crate::GlyphTransform::IDENTITY,
            },
            bounds: bounds(x, y, 8., 8.),
            content_mask,
            color: red(),
            opacity: 1.,
            tile_scale: 1.,
            transformation: TransformationMatrix::unit(),
            clip_transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
        }
    }

    fn tile_of(glyph: &PendingGlyph) -> AtlasTile {
        AtlasTile {
            texture_id: AtlasTextureId { index: 0, kind: AtlasTextureKind::Monochrome },
            tile_id: TileId(7),
            padding: 0,
            bounds: Bounds {
                origin: Point::default(),
                size: glyph.bounds.size.map(|extent| crate::DevicePixels(extent.0 as i32)),
            },
        }
    }

    #[test]
    fn a_pending_glyph_is_recorded_and_never_drawn() {
        let narrow = ContentMask { bounds: bounds(0., 0., 50., 50.), ..mask() };
        let mut scene = scene();
        scene.insert_primitive(glyph(10., 10.));
        scene.insert_pending_glyph(pending_glyph(100., 10., narrow));
        scene.finish();
        assert_eq!(scene.len(), 2, "both are operations");
        assert_eq!(scene.monochrome_sprites.len(), 1, "and the pending one is no sprite");
        assert_eq!(scene.describe_drawn().lines().count(), 1, "nor is it described as drawn");
    }

    #[test]
    fn a_pending_glyph_is_the_same_kind_as_a_sprite_that_differs_from_it() {
        let narrow = ContentMask { bounds: bounds(0., 0., 50., 50.), ..mask() };
        let pending = PaintOperation::PendingGlyph(pending_glyph(100., 10., narrow));
        let sprite = PaintOperation::Primitive(glyph(10., 10.).into());
        assert!(pending.same_kind(&sprite) && sprite.same_kind(&pending));
        assert!(pending.differs_from(&sprite) && sprite.differs_from(&pending));
        assert!(!pending.differs_from(&PaintOperation::PendingGlyph(pending_glyph(100., 10., narrow))));
        assert!(pending.differs_from(&PaintOperation::PendingGlyph(pending_glyph(101., 10., narrow))));
        assert!(!pending.same_kind(&PaintOperation::Quad(quad(0., 0., 10., 10.))));
        assert!(!pending.same_kind(&PaintOperation::EndLayer));
    }

    #[test]
    fn replays_move_a_pending_glyph_with_its_mask_and_it_stays_pending() {
        let region = ContentMask { bounds: bounds(0., 0., WINDOW, 3. * WINDOW), ..mask() };
        let mut recorded = scene();
        let mut visible = glyph(20., 130.);
        visible.content_mask = region;
        recorded.insert_primitive(visible);
        // Below the region, as the glyph of a long line is.
        recorded.insert_pending_glyph(pending_glyph(20., 1300., region));
        recorded.insert_pending_glyph(pending_glyph(20., -300., region));

        let mut again = scene();
        again.replay(0..recorded.len(), &recorded);
        let mut rebuilt = scene();
        rebuilt.replay(0..recorded.len(), &recorded);
        rebuilt.rebuild_from_operations();
        let delta = point(ScaledPixels(0.), ScaledPixels(-100.));
        // The viewport is wide enough to show what is at 1300 - 100, and the region still ends at 1100.
        let viewport = clip(0., 0., WINDOW, 1500.);
        let mut moved = scene();
        moved.replay_translated(&recorded.paint_operations, delta, &viewport, PrimitiveCount::Replayed);
        for scene in [&mut again, &mut rebuilt, &mut moved] {
            scene.finish();
            assert_eq!(scene.len(), 3);
            assert_eq!(scene.monochrome_sprites.len(), 1);
            assert!(scene.paint_operations.iter().filter(|operation| matches!(operation, PaintOperation::PendingGlyph(_))).count() == 2);
        }
    }

    #[test]
    fn a_pending_glyph_becomes_the_sprite_that_painting_it_in_the_mask_gives() {
        let glyph = pending_glyph(10., 10., mask());
        let Primitive::MonochromeSprite(sprite) = glyph.sprite(tile_of(&glyph)) else {
            panic!("a glyph that is not an emoji is a monochrome sprite")
        };
        assert_eq!((sprite.bounds, sprite.content_mask, sprite.color), (glyph.bounds, glyph.content_mask, glyph.color));
        let mut emoji = pending_glyph(10., 10., mask());
        emoji.params.is_emoji = true;
        emoji.opacity = 0.5;
        let Primitive::PolychromeSprite(sprite) = emoji.sprite(tile_of(&emoji)) else {
            panic!("an emoji is a polychrome sprite")
        };
        assert_eq!((sprite.bounds, sprite.opacity), (emoji.bounds, 0.5));
    }
    /// The content mask of a rounded panel, WINDOW wide, with corners of radius 10.
    fn rounded_mask() -> ContentMask<ScaledPixels> {
        ContentMask {
            corner_radii: Corners::all(ScaledPixels(10.)),
            ..mask()
        }
    }

    fn verifier_text(primitive: PaintOperation) -> String {
        Scene::describe_operation_slice_with(&[primitive], false, false, true)
    }

    #[test]
    fn the_verifier_text_ignores_a_rounded_mask_only_on_a_primitive_clear_of_its_corners() {
        let sprite_under = |mask| {
            let mut sprite = glyph(40., 40.);
            sprite.content_mask = mask;
            PaintOperation::Primitive(Primitive::MonochromeSprite(sprite))
        };
        let quad_under = |mask| {
            let mut quad = quad(0., 0., 30., 30.);
            quad.content_mask = mask;
            PaintOperation::Primitive(Primitive::Quad(quad))
        };

        assert_eq!(verifier_text(sprite_under(mask())), verifier_text(sprite_under(rounded_mask())), "a glyph in the middle");
        assert_ne!(
            Scene::describe_operation_slice(&[sprite_under(mask())], false, false),
            Scene::describe_operation_slice(&[sprite_under(rounded_mask())], false, false),
            "which the text of the operations tells apart"
        );

        // This quad covers the top left corner square: under the rounded mask the arc cuts it, and not under the rectangle.
        assert_ne!(verifier_text(quad_under(mask())), verifier_text(quad_under(rounded_mask())), "a quad that reaches a corner");

        let mut narrower = rounded_mask();
        narrower.bounds = bounds(0., 0., WINDOW - 1., WINDOW);
        assert_ne!(
            verifier_text(sprite_under(mask())),
            verifier_text(sprite_under(narrower)),
            "masks of other bounds differ whatever their radii"
        );
    }

    fn caret(x: f32, y: f32) -> Caret {
        Caret { quad: quad(x, y, 2., 16.), blink_anchor: Instant::now(), layer_allowed: true, painter_blinks: false, lit: true }
    }

    fn caret_bounds(scene: &Scene) -> Vec<Bounds<ScaledPixels>> {
        scene
            .paint_operations
            .iter()
            .filter_map(|operation| match operation {
                PaintOperation::Caret(caret) => Some(caret.bounds()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_caret_is_logged_as_itself_and_drawn_as_its_quad() {
        let mut scene = Scene::default();
        let caret = caret(10., 20.);
        scene.insert_caret(caret);
        scene.finish();
        assert_eq!(scene.paint_operations.len(), 1);
        assert!(matches!(scene.paint_operations[0], PaintOperation::Caret(_)));
        assert_eq!(scene.quads.len(), 1);
        assert_eq!((scene.quads[0].bounds, scene.quads[0].background), (caret.bounds(), caret.quad.background));
        assert_eq!(caret.color(), red());
        assert!(matches!(scene.paint_operations[0].extent(), Extent::Area(area) if area == caret.bounds()));
    }

    #[test]
    fn a_caret_replays_and_is_rebuilt_from_the_log_like_a_quad() {
        let mut recorded = Scene::default();
        recorded.insert_quad(quad(0., 0., 30., 30.));
        recorded.insert_caret(caret(10., 20.));
        recorded.insert_quad(quad(5., 5., 30., 30.));
        let mut replayed = Scene::default();
        replayed.replay(0..recorded.len(), &recorded);
        let mut rebuilt = Scene::default();
        rebuilt.replay(0..recorded.len(), &recorded);
        rebuilt.rebuild_from_operations();
        for scene in [&mut recorded, &mut replayed, &mut rebuilt] {
            scene.finish();
        }
        for scene in [&replayed, &rebuilt] {
            assert_eq!(describe(scene), describe(&recorded));
            assert_eq!(scene.quads.len(), 3);
            assert_eq!(caret_bounds(scene), vec![bounds(10., 20., 2., 16.)]);
            assert!(
                scene.quads.iter().map(|quad| quad.order).eq(recorded.quads.iter().map(|quad| quad.order)),
                "the caret is ordered as the quad it is"
            );
        }
    }

    #[test]
    fn a_caret_is_translated_and_clipped_like_a_quad() {
        let mut recorded = Scene::default();
        recorded.insert_caret(caret(10., 20.));
        let delta = point(ScaledPixels(7.), ScaledPixels(-5.));
        let mut moved = Scene::default();
        moved.replay_translated(&recorded.paint_operations, delta, &clip(0., 0., 11., 400.), PrimitiveCount::Replayed);
        moved.finish();
        // The clip ends at x 11, so the 2 wide caret at 17 is cut away; the bounds moved all the same.
        assert_eq!(caret_bounds(&moved), vec![bounds(17., 15., 2., 16.)]);
        assert!(moved.quads.is_empty());

        let mut moved = Scene::default();
        moved.replay_translated(&recorded.paint_operations, delta, &clip(0., 0., 400., 400.), PrimitiveCount::Replayed);
        moved.finish();
        assert_eq!(caret_bounds(&moved), vec![bounds(17., 15., 2., 16.)]);
        assert_eq!(moved.quads[0].bounds, bounds(17., 15., 2., 16.));

        let mut overwritten = vec![PaintOperation::EndLayer];
        TranslatedOperations::new(&recorded.paint_operations, delta, &clip(0., 0., 400., 400.)).overwrite(&mut overwritten);
        let PaintOperation::Caret(written) = &overwritten[0] else { panic!("the slot holds the caret") };
        assert_eq!(written.bounds(), bounds(17., 15., 2., 16.));
        assert!(written.layer_allowed);
    }

    #[test]
    fn a_caret_is_spliced_like_a_quad() {
        let mut scene = Scene::default();
        scene.insert_quad(quad(0., 0., 30., 30.));
        scene.insert_caret(caret(10., 20.));
        scene.insert_quad(quad(5., 5., 30., 30.));
        scene.finish();
        scene.splice_operations(1..2, vec![PaintOperation::Caret(caret(40., 50.)), PaintOperation::Quad(quad(60., 60., 4., 4.))]);
        scene.finish();
        assert_eq!(scene.paint_operations.len(), 4);
        assert_eq!(caret_bounds(&scene), vec![bounds(40., 50., 2., 16.)]);
        assert_eq!(scene.quads.len(), 4);
        assert!(scene.quads.iter().any(|quad| quad.bounds == bounds(40., 50., 2., 16.)));
    }

    #[test]
    fn a_caret_that_the_mask_clips_away_is_recorded_and_draws_nothing() {
        let mut scene = Scene::default();
        let mut hidden = caret(10., 20.);
        hidden.quad.content_mask.bounds = bounds(100., 100., 5., 5.);
        scene.insert_caret(hidden);
        scene.finish();
        assert_eq!(scene.paint_operations.len(), 1);
        assert!(scene.quads.is_empty());
        assert!(matches!(scene.paint_operations[0].extent(), Extent::Nowhere));
    }

    #[test]
    fn a_caret_in_an_effect_group_is_not_for_a_layer() {
        for effects in [true, false] {
            let mut scene = Scene::default();
            scene.set_effect_groups_enabled(effects);
            assert!(!scene.insert_caret(caret(10., 20.)));
            scene.start_group(GroupEffect { opacity: 0.5, ..GroupEffect::default() }, mask(), None);
            assert!(scene.insert_caret(caret(10., 20.)), "the painter blinks what a group composites");
            scene.end_group();
            let allowed: Vec<bool> = scene
                .paint_operations
                .iter()
                .filter_map(|operation| match operation {
                    PaintOperation::Caret(caret) => Some(caret.layer_allowed),
                    _ => None,
                })
                .collect();
            assert_eq!(allowed, vec![true, false], "effect groups enabled: {effects}");
        }
    }

    #[test]
    fn carets_that_differ_in_any_field_differ() {
        let base = caret(10., 20.);
        let same = PaintOperation::Caret(base);
        assert_eq!(told_by_fields(&same, &same), Some(false));
        let later = Instant::now() + std::time::Duration::from_millis(5);
        for (field, changed) in [
            Caret { quad: quad(11., 20., 2., 16.), ..base },
            Caret { blink_anchor: later, ..base },
            Caret { layer_allowed: false, ..base },
            Caret { painter_blinks: true, ..base },
            Caret { lit: false, ..base },
        ]
        .into_iter()
        .enumerate()
        {
            let changed = PaintOperation::Caret(changed);
            assert_eq!(told_by_fields(&same, &changed), Some(true), "caret field {field}");
        }
        assert!(!same.same_kind(&PaintOperation::Quad(base.quad)));
        // Against the frame built whole, the phase of a caret that the window blinks is not what it paints.
        let dark = PaintOperation::Caret(Caret { lit: false, ..base });
        assert!(!same.differs_as_built(&dark));
        let painted = PaintOperation::Caret(Caret { painter_blinks: true, ..base });
        let painted_dark = PaintOperation::Caret(Caret { painter_blinks: true, lit: false, ..base });
        assert!(painted.differs_as_built(&painted_dark));
    }

    fn subpixel_glyph(x: f32, y: f32) -> SubpixelSprite {
        let glyph = glyph(x, y);
        SubpixelSprite {
            order: 0,
            pad: 0,
            bounds: glyph.bounds,
            content_mask: glyph.content_mask,
            color: red(),
            tile: glyph.tile,
            transformation: TransformationMatrix::unit(),
        }
    }

    fn image(x: f32, y: f32) -> PolychromeSprite {
        PolychromeSprite {
            order: 0,
            nearest_neighbor: false.into(),
            grayscale: false.into(),
            opacity: 1.,
            bounds: bounds(x, y, 8., 8.),
            content_mask: mask(),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
            tile: glyph(0., 0.).tile,
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            clip_transformation: TransformationMatrix::unit(),
        }
    }

    fn underline(x: f32, y: f32) -> Underline {
        Underline {
            order: 0,
            pad: 0,
            bounds: bounds(x, y, 20., 2.),
            content_mask: mask(),
            color: red(),
            thickness: ScaledPixels(1.),
            style: 0,
            mark_length: ScaledPixels(0.),
            mark_period: ScaledPixels(0.),
            transformation: TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
        }
    }

    /// A line of `count` glyphs, alternating between the kinds a run holds, under `region`, which
    /// the clip of a replay cuts differently than it cuts the glyphs that stand outside it.
    fn line(scene: &mut Scene, x: f32, y: f32, count: usize, region: ContentMask<ScaledPixels>) {
        for index in 0..count {
            let x = x + index as f32 * 9.;
            match index % 5 {
                0 | 1 => {
                    let mut sprite = glyph(x, y);
                    sprite.content_mask = region;
                    scene.insert_primitive(sprite);
                }
                2 => {
                    let mut sprite = subpixel_glyph(x, y);
                    sprite.content_mask = region;
                    scene.insert_primitive(sprite);
                }
                3 => {
                    let mut sprite = image(x, y);
                    sprite.content_mask = region;
                    scene.insert_primitive(sprite);
                }
                _ => {
                    let mut line = underline(x, y + 9.);
                    line.content_mask = region;
                    scene.insert_primitive(line);
                }
            }
        }
    }

    fn rounded_region(width: f32, height: f32) -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: bounds(0., 0., width, height),
            corner_radii: Corners::all(ScaledPixels(6.)),
            corner_radii_y: Corners::default(),
        }
    }

    /// Masks that are one rectangle and differ in what is rounded, so that a run that cuts them
    /// by the memo of the last one cut tells them apart.
    fn alternating_masks() -> [ContentMask<ScaledPixels>; 3] {
        let region = rounded_region(120., 400.);
        let sharper = ContentMask { corner_radii: Corners::all(ScaledPixels(3.)), ..region };
        let elliptical = ContentMask { corner_radii_y: Corners::all(ScaledPixels(9.)), ..region };
        [region, sharper, elliptical]
    }

    /// The recordings of the cases: layers of text, with what a replay clips away, cuts by a
    /// rounded mask, moves through a matrix and splits by marks.
    fn bulk_recordings() -> Vec<(&'static str, Vec<PaintOperation>)> {
        let wide = ContentMask { bounds: bounds(0., 0., 3. * WINDOW, 3. * WINDOW), ..mask() };
        let mut recordings = Vec::new();

        let mut lines = scene();
        lines.insert_quad(quad(0., 0., 300., 120.));
        for row in 0..4 {
            lines.push_layer(bounds(0., row as f32 * 40., 300., 30.));
            line(&mut lines, 4., row as f32 * 40. + 4., 24, wide);
            line(&mut lines, 4., row as f32 * 40. + 14., 9, mask());
            line(&mut lines, 4., row as f32 * 40. + 24., 7, rounded_region(120., 400.));
            for index in 0..9 {
                line(&mut lines, 4. + index as f32, row as f32 * 40. + 5., 1, alternating_masks()[index % 3]);
            }
            lines.pop_layer();
        }
        recordings.push(("lines of text under layers", lines.into_operations()));

        let mut broken = scene();
        broken.push_layer(bounds(0., 0., 300., 300.));
        line(&mut broken, 4., 4., 3, wide);
        broken.insert_quad(quad(0., 0., 50., 50.));
        line(&mut broken, 4., 24., 4, wide);
        broken.insert_image(image(4., 40.));
        line(&mut broken, 4., 44., 9, wide);
        broken.insert_primitive(quad(5., 5., 10., 10.));
        line(&mut broken, 4., 64., 6, wide);
        broken.pop_layer();
        recordings.push(("runs split by other operations and a short run", broken.into_operations()));

        let mut transformed = scene();
        transformed.push_layer(bounds(0., 0., 300., 300.));
        for index in 0..8 {
            let x = 10. + index as f32 * 12.;
            let mut sprite = glyph(x, 20.);
            sprite.content_mask = wide;
            if index % 2 == 0 {
                sprite.transformation = TransformationMatrix::affine([[0.9, 0.2], [-0.2, 0.9]], [3., 4.]);
                sprite.clip_transformation = TransformationMatrix::affine([[1., 0.], [0., 1.]], [2., 0.]);
            }
            transformed.insert_primitive(sprite);
        }
        let mut line_through = underline(10., 50.);
        line_through.transformation = TransformationMatrix::affine([[1., 0.3], [0., 1.]], [0., 0.]);
        line_through.content_mask = wide;
        transformed.insert_primitive(line_through);
        let mut sprite = subpixel_glyph(90., 20.);
        sprite.transformation = TransformationMatrix::affine([[0.5, 0.], [0., 0.5]], [10., 10.]);
        sprite.content_mask = wide;
        transformed.insert_primitive(sprite);
        transformed.pop_layer();
        recordings.push(("transformed sprites", transformed.into_operations()));

        let mut nested = scene();
        nested.push_layer(bounds(0., 0., 300., 300.));
        line(&mut nested, 4., 4., 6, wide);
        nested.push_layer(Bounds::default());
        line(&mut nested, 4., 24., 6, wide);
        nested.pop_layer();
        nested.push_layer(bounds(20., 20., 100., 100.));
        nested.push_layer(bounds(30., 30., 40., 40.));
        nested.pop_layer();
        line(&mut nested, 4., 44., 8, wide);
        nested.push_layer(bounds(40., 40., 40., 40.));
        line(&mut nested, 4., 64., 5, wide);
        nested.pop_layer();
        line(&mut nested, 4., 84., 5, wide);
        nested.pop_layer();
        nested.push_layer(bounds(0., 300., 10., 10.));
        nested.pop_layer();
        recordings.push(("nested and empty layers", nested.into_operations()));

        let mut replaced = scene();
        replaced.push_layer(bounds(0., 0., 300., 300.));
        line(&mut replaced, 4., 4., 6, wide);
        replaced.begin_replaced(false);
        line(&mut replaced, 4., 24., 6, wide);
        replaced.end_replaced();
        line(&mut replaced, 4., 44., 6, wide);
        replaced.begin_replaced(true);
        line(&mut replaced, 4., 64., 6, wide);
        replaced.begin_replaced(false);
        line(&mut replaced, 4., 84., 6, wide);
        replaced.end_replaced();
        line(&mut replaced, 4., 104., 6, wide);
        replaced.end_replaced();
        replaced.pop_layer();
        recordings.push(("runs around replaced masks", replaced.into_operations()));

        let mut bare = scene();
        line(&mut bare, 4., 4., 12, wide);
        recordings.push(("a run outside any layer", bare.into_operations()));

        recordings
    }

    /// The state of a scene that a comparison of two replays reads, which the bulk path must leave
    /// as the one-at-a-time path does.
    fn state_of(scene: &mut Scene) -> Vec<String> {
        let mut state = vec![format!("{:?}", scene.paint_operations)];
        let orders = |scene: &Scene| scene.order_log.iter().map(|entry| format!("{:?} {}", entry.bounds, entry.order)).collect::<Vec<_>>();
        let counts = |scene: &Scene| FrameWorkCounters { bulk_runs: 0, bulk_primitives: 0, ..scene.counts };
        for finished in [false, true] {
            if finished {
                scene.finish();
            }
            state.push(scene.describe_primitives());
            state.push(orders(scene).join("\n"));
            state.push(format!("{:?} {:?} {:?}", counts(scene), scene.layer_stack, scene.open_layers));
        }
        state
    }

    /// Replays `recording` into two scenes made the same way, one with the bulk path and one
    /// without, and asserts they are the same. Returns how many runs the bulk path put in.
    fn replay_both_ways(
        name: &str,
        recording: &[PaintOperation],
        delta: Point<ScaledPixels>,
        clip: &ReplayClip,
        effect_groups: bool,
        around: &dyn Fn(&mut Scene, &mut dyn FnMut(&mut Scene)),
    ) -> u64 {
        let mut runs = 0;
        let mut states = Vec::new();
        for bulk in [true, false] {
            let mut target = scene();
            target.set_effect_groups_enabled(effect_groups);
            target.set_bulk_runs(bulk);
            target.insert_quad(quad(0., 0., 10., 10.));
            around(&mut target, &mut |target| {
                target.replay_translated(recording, delta, clip, PrimitiveCount::Replayed);
            });
            if bulk {
                runs = target.counts.bulk_runs;
                assert!(
                    target.counts.bulk_primitives <= target.counts.replayed_primitives,
                    "{name}: a bulk primitive is a replayed one"
                );
            } else {
                assert_eq!(target.counts.bulk_runs, 0, "{name}: the switch turns the bulk path off");
            }
            states.push(state_of(&mut target));
            // The log the scene keeps is the one a rebuild from it makes the same scene of.
            target.rebuild_from_operations();
            states.push(state_of(&mut target));
        }
        let (bulk, plain) = states.split_at(2);
        assert_eq!(bulk, plain, "{name}: bulk and one at a time");
        runs
    }

    fn nowhere(scene: &mut Scene, replay: &mut dyn FnMut(&mut Scene)) {
        replay(scene);
    }

    #[test]
    fn a_bulk_replay_leaves_the_scene_as_a_replay_one_at_a_time_does() {
        let clips = [
            clip(0., 0., WINDOW, WINDOW),
            clip(20., 10., 90., 60.),
            clip(-1000., -1000., 10., 10.),
            clip(0.5, 0.25, 60.5, 300.),
        ];
        let deltas = [(0., 0.), (5., -3.), (-40., 20.), (0.5, 1.25), (900., 900.)];
        for (name, recording) in bulk_recordings() {
            for clip in &clips {
                for (x, y) in deltas {
                    let delta = point(ScaledPixels(x), ScaledPixels(y));
                    for effect_groups in [true, false] {
                        replay_both_ways(name, &recording, delta, clip, effect_groups, &nowhere);
                    }
                }
            }
        }
    }

    #[test]
    fn a_bulk_replay_is_taken_where_a_layer_is_open_and_nowhere_else() {
        let recordings = bulk_recordings();
        let by_name = |name: &str| &recordings.iter().find(|(known, _)| *known == name).expect("a recording").1;
        let delta = point(ScaledPixels(5.), ScaledPixels(-3.));
        let viewport = clip(0., 0., WINDOW, WINDOW);

        let lines = by_name("lines of text under layers");
        let runs = replay_both_ways("layers", lines, delta, &viewport, true, &nowhere);
        assert_eq!(runs, 4, "the glyphs of a row are one run in its layer");

        let bare = by_name("a run outside any layer");
        assert_eq!(replay_both_ways("no layer", bare, delta, &viewport, true, &nowhere), 0, "no order to take");
        let in_layer = |scene: &mut Scene, replay: &mut dyn FnMut(&mut Scene)| {
            scene.push_layer(bounds(0., 0., 200., 200.));
            replay(scene);
            scene.pop_layer();
        };
        assert_eq!(replay_both_ways("in a layer", bare, delta, &viewport, true, &in_layer), 1);
        let in_empty_layer = |scene: &mut Scene, replay: &mut dyn FnMut(&mut Scene)| {
            scene.push_layer(Bounds::default());
            replay(scene);
            scene.pop_layer();
        };
        assert_eq!(replay_both_ways("in an empty layer", bare, delta, &viewport, true, &in_empty_layer), 0);

        let in_group = |scene: &mut Scene, replay: &mut dyn FnMut(&mut Scene)| {
            scene.start_group(fade(0.5), mask(), None);
            replay(scene);
            scene.end_group();
        };
        let in_text_clip = |scene: &mut Scene, replay: &mut dyn FnMut(&mut Scene)| {
            scene.start_text_clip();
            replay(scene);
            scene.end_text_clip();
        };
        for (name, recording) in &recordings {
            assert_eq!(replay_both_ways(name, recording, delta, &viewport, true, &in_group), 0, "{name}: in a group");
            assert_eq!(replay_both_ways(name, recording, delta, &viewport, false, &in_group), 0, "{name}: in a flat group");
            assert_eq!(
                replay_both_ways(name, recording, delta, &viewport, true, &in_text_clip),
                0,
                "{name}: in a text clip"
            );
            // Without effect groups a text clip keeps nothing, so it does not stand in the way.
            assert_eq!(
                replay_both_ways(name, recording, delta, &viewport, false, &in_text_clip),
                replay_both_ways(name, recording, delta, &viewport, false, &nowhere),
                "{name}: in a text clip that keeps nothing"
            );
            let in_layer_in_group = |scene: &mut Scene, replay: &mut dyn FnMut(&mut Scene)| {
                scene.push_layer(bounds(0., 0., 200., 200.));
                in_group(scene, replay);
                scene.pop_layer();
            };
            assert_eq!(
                replay_both_ways(name, recording, delta, &viewport, false, &in_layer_in_group),
                0,
                "{name}: in a layer around a flat group"
            );
        }
    }

    #[test]
    fn a_bulk_replay_cuts_what_replaced_masks_leave_alone_as_a_replay_one_at_a_time_does() {
        let recordings = bulk_recordings();
        let (_, replaced) = recordings.iter().find(|(name, _)| *name == "runs around replaced masks").expect("recording");
        let delta = point(ScaledPixels(0.), ScaledPixels(0.));
        let viewport = clip(0., 0., 60., 60.);
        let mut target = scene();
        target.replay_translated(replaced, delta, &viewport, PrimitiveCount::Replayed);
        assert_eq!(target.counts.bulk_runs, 6, "the marks split the lines and each run is long enough");
        let cut = |sprite: &MonochromeSprite| sprite.content_mask.bounds.size.width.0 <= 60.;
        assert!(target.monochrome_sprites.iter().any(|sprite| !cut(sprite)), "a derived mask is cut by the clip, an absolute one is not");
        replay_both_ways("replaced masks", replaced, delta, &viewport, true, &nowhere);
    }
}
