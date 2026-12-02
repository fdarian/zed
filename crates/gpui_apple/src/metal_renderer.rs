use crate::metal_atlas::MetalAtlas;
use anyhow::{Context as _, Result};
use block::ConcreteBlock;
use cocoa::{
    base::{NO, YES},
    foundation::{NSSize, NSUInteger},
    quartzcore::AutoresizingMask,
};
use gpui::{
    AtlasTextureId, Background, Bounds, ContentMask, DevicePixels, EffectGroup, FrameDamage, IsZero,
    Hsla, MAX_GROUP_EXTENT, MaskComposite, MaskLayer, OrderRange, PaintSurface, Path, Point,
    MonochromeSprite, PolychromeSprite, PrimitiveBatch, Quad, ResolvedClipPath, ResolvedFilter, ScaledPixels, Scene,
    Shadow, Size, TransformationMatrix, Underline, filter_margin, point, size,
};
#[cfg(any(test, feature = "test-support"))]
use image::RgbaImage;

use core_foundation::base::TCFType;
use core_video::{
    metal_texture::CVMetalTextureGetTexture,
    pixel_buffer::kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use foreign_types::{ForeignType, ForeignTypeRef};
use metal::{CAMetalLayer, MTLPixelFormat, MTLResourceOptions, NSRange};
use objc::{self, msg_send, sel, sel_impl};
use parking_lot::Mutex;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::c_void,
    mem,
    mem::MaybeUninit,
    ops::Range,
    ptr,
    rc::Rc,
    slice,
    sync::{Arc, OnceLock},
};

// Exported to metal
pub(crate) type PointF = gpui::Point<f32>;

mod device_state;
#[cfg(test)]
mod partial_bench;
use device_state::DeviceState;

// Use 4x MSAA, all devices support it.
// https://developer.apple.com/documentation/metal/mtldevice/1433355-supportstexturesamplecount
const PATH_SAMPLE_COUNT: u32 = 4;
/// How many drawables the window's layer cycles through.
pub(crate) const WINDOW_DRAWABLE_COUNT: u64 = 3;
/// An overlay layer is window-sized too, so each drawable it holds costs a window of memory; two is
/// the least that lets it draw while the other is on screen.
pub(crate) const OVERLAY_DRAWABLE_COUNT: u64 = 2;
/// Metal requires the offset a buffer is bound at to be 256-byte aligned.
const INSTANCE_BUFFER_ALIGNMENT: usize = 256;
const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;
/// Between the contours of a clip path polygon, so that `polygon_sdf` closes each on its own
/// instead of drawing an edge from one to the next. Any x above the shader's `CONTOUR_BREAK`.
const POLYGON_CONTOUR_BREAK: [f32; 2] = [f32::MAX, f32::MAX];

pub type Context = Arc<Mutex<InstanceBufferPool>>;
pub type Renderer = MetalRenderer;

pub unsafe fn new_renderer(
    context: self::Context,
    _native_window: *mut c_void,
    _native_view: *mut c_void,
    _bounds: gpui::Size<f32>,
    transparent: bool,
) -> Renderer {
    MetalRenderer::new(context, transparent)
}

pub struct InstanceBufferPool {
    buffer_size: usize,
    buffers: Vec<metal::Buffer>,
}

impl Default for InstanceBufferPool {
    fn default() -> Self {
        Self {
            buffer_size: 2 * 1024 * 1024,
            buffers: Vec::new(),
        }
    }
}

pub(crate) struct InstanceBuffer {
    metal_buffer: metal::Buffer,
    size: usize,
}

impl InstanceBufferPool {
    pub(crate) fn reset(&mut self, buffer_size: usize) {
        self.buffer_size = buffer_size;
        self.buffers.clear();
    }

    pub(crate) fn acquire(
        &mut self,
        device: &metal::Device,
        unified_memory: bool,
    ) -> InstanceBuffer {
        let buffer = self.buffers.pop().unwrap_or_else(|| {
            let options = if unified_memory {
                MTLResourceOptions::StorageModeShared
                    // Buffers are write only which can benefit from the combined cache
                    // https://developer.apple.com/documentation/metal/mtlresourceoptions/cpucachemodewritecombined
                    | MTLResourceOptions::CPUCacheModeWriteCombined
            } else {
                MTLResourceOptions::StorageModeManaged
            };

            device.new_buffer(self.buffer_size as u64, options)
        });
        InstanceBuffer {
            metal_buffer: buffer,
            size: self.buffer_size,
        }
    }

    pub(crate) fn release(&mut self, buffer: InstanceBuffer) {
        if buffer.size == self.buffer_size {
            self.buffers.push(buffer.metal_buffer)
        }
    }
}

pub struct MetalRenderer {
    pub(crate) device: metal::Device,
    pub(crate) layer: Option<metal::MetalLayer>,
    /// What this renderer shares with the others of its window.
    pub(crate) shared: Rc<DeviceState>,
    presents_with_transaction: bool,
    /// For headless rendering, tracks whether output should be opaque
    opaque: bool,
    /// How many effect groups deep the scene being encoded is; while it is not zero, the hidden
    /// quads and the scissors of a damaged frame do not apply, because the group is drawn whole
    /// into a texture of its own.
    group_depth: Cell<usize>,
    /// Textures for effect groups and their filters, free to be used again.
    texture_pool: TexturePool<metal::Texture>,
    /// How many bytes of group textures are drawn ahead of the pass that composites them.
    group_texture_budget: u64,
    /// Path rasterization targets for groups, by texture size.
    group_path_intermediates: HashMap<(u32, u32), PathIntermediate>,
    #[allow(clippy::arc_with_non_send_sync)]
    instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>,
    /// Offscreen render target reused across `render_scene` calls when
    /// rendering headlessly without reading pixels back.
    #[cfg(any(test, feature = "test-support"))]
    headless_render_target: Option<metal::Texture>,
    /// How many frames `draw_orders` took a drawable for, for tests.
    #[cfg(any(test, feature = "test-support"))]
    drawn_frames: usize,
    /// The drawable of the last frame drawn and its command buffer, for a test that reads the
    /// picture back after the layer's pool was trimmed.
    #[cfg(test)]
    last_presented: Option<(metal::MetalDrawable, metal::CommandBuffer)>,
    /// Draws every quad, the partial-redraw clear quad included, with the full quad pipeline, as
    /// the reference for the plain pipeline's tests.
    #[cfg(test)]
    full_quads_only: bool,
    /// `PLAIN_RUN_FOLD_AREA` for the tests: 0 folds nothing, so the scenes of the other tests,
    /// which are far smaller than it, still draw their plain quads with the plain pipeline.
    #[cfg(test)]
    plain_run_fold_area: f32,
    partial: PartialRedraw,
    /// The quads of the scene being drawn that are drawn transparent, ascending: for the frame of
    /// `draw_with_damage` that is running, and empty otherwise. It means the quads of the scene
    /// itself, never those of an effect group's own scene.
    hidden_quads: Vec<usize>,
}

/// What [`MetalRenderer::draw_with_damage`] keeps between frames, so that a frame that changes part
/// of the window draws that part: the picture is a texture of its own, and the drawable gets a copy
/// of it, since which drawable a frame gets is not the one the picture was drawn on.
#[derive(Default)]
struct PartialRedraw {
    /// The picture of the last scene drawn, as large as the window.
    target: Option<metal::Texture>,
    /// Whether `target` holds the picture of the scene drawn last. A frame that did not go through it
    /// (a whole draw, one that failed) leaves it stale.
    valid: bool,
    /// While a damaged frame is encoded: the scissors, as x, y, width and height, that every draw
    /// into the target is repeated in, one after the other inside the pass. They do not overlap, so
    /// the order of the repeats does not matter. None at all is a frame drawn whole.
    scissors: RefCell<Vec<[u64; 4]>>,
    /// Whether the first pass of the damaged frame has yet to paint the scissors over, which a pass
    /// that loads what the target holds cannot clear.
    clear_pending: Cell<bool>,
    /// The shift the last frame took the copy of, and how many rectangles it drew, for `GPUI_GPU_TIMES`.
    last_shift: Option<gpui::Point<DevicePixels>>,
    last_rects: usize,
}

#[repr(C)]
pub struct PathRasterizationVertex {
    pub xy_position: Point<ScaledPixels>,
    pub st_position: Point<f32>,
    pub color: Background,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
}

impl MetalRenderer {
    /// Creates a new MetalRenderer with a CAMetalLayer for window-based rendering.
    pub fn new(instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>, transparent: bool) -> Self {
        let device = Self::create_device();

        let layer = Self::new_layer(&device, transparent, WINDOW_DRAWABLE_COUNT);

        Self::new_internal(device, Some(layer), !transparent, instance_buffer_pool)
    }

    pub(crate) fn new_layer(
        device: &metal::Device,
        transparent: bool,
        maximum_drawable_count: u64,
    ) -> metal::MetalLayer {
        let layer = metal::MetalLayer::new();
        layer.set_device(device);
        layer.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
        // Support direct-to-display rendering if the window is not transparent
        // https://developer.apple.com/documentation/metal/managing-your-game-window-for-metal-in-macos
        layer.set_opaque(!transparent);
        layer.set_maximum_drawable_count(maximum_drawable_count);
        // Allow texture reading for visual tests (captures screenshots without ScreenCaptureKit)
        #[cfg(any(test, feature = "test-support"))]
        layer.set_framebuffer_only(false);
        unsafe {
            let _: () = msg_send![&*layer, setAllowsNextDrawableTimeout: NO];
            let _: () = msg_send![&*layer, setNeedsDisplayOnBoundsChange: YES];
            let _: () = msg_send![
                &*layer,
                setAutoresizingMask: AutoresizingMask::WIDTH_SIZABLE
                    | AutoresizingMask::HEIGHT_SIZABLE
            ];
        }
        layer
    }

    /// Creates a new headless MetalRenderer for offscreen rendering without a window.
    ///
    /// This renderer can render scenes to images without requiring a CAMetalLayer,
    /// window, or AppKit. Use `render_scene_to_image()` to render scenes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_headless(instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>) -> Self {
        let device = Self::create_device();
        Self::new_internal(device, None, true, instance_buffer_pool)
    }

    /// A headless renderer whose device state has not started the pipeline prewarm.
    #[cfg(test)]
    fn new_headless_without_prewarm() -> Self {
        Self::new_sharing(
            Rc::new(DeviceState::new_without_prewarm(Self::create_device())),
            None,
            true,
            Default::default(),
        )
    }

    fn create_device() -> metal::Device {
        // Prefer low‐power integrated GPUs on Intel Mac. On Apple
        // Silicon, there is only ever one GPU, so this is equivalent to
        // `metal::Device::system_default()`.
        if let Some(d) = metal::Device::all()
            .into_iter()
            .min_by_key(|d| (d.is_removable(), !d.is_low_power()))
        {
            d
        } else {
            // For some reason `all()` can return an empty list, see https://github.com/zed-industries/zed/issues/37689
            // In that case, we fall back to the system default device.
            log::error!(
                "Unable to enumerate Metal devices; attempting to use system default device"
            );
            metal::Device::system_default().unwrap_or_else(|| {
                log::error!("unable to access a compatible graphics device");
                std::process::exit(1);
            })
        }
    }

    pub(crate) fn new_internal(
        device: metal::Device,
        layer: Option<metal::MetalLayer>,
        opaque: bool,
        instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>,
    ) -> Self {
        Self::new_sharing(
            Rc::new(DeviceState::new(device)),
            layer,
            opaque,
            instance_buffer_pool,
        )
    }

    /// A renderer on the device, pipelines, command queue and atlas of `shared`, which the
    /// renderers of one window have in common.
    pub(crate) fn new_sharing(
        shared: Rc<DeviceState>,
        layer: Option<metal::MetalLayer>,
        opaque: bool,
        instance_buffer_pool: Arc<Mutex<InstanceBufferPool>>,
    ) -> Self {
        Self {
            device: shared.device.clone(),
            layer,
            shared,
            presents_with_transaction: false,
            opaque,
            group_depth: Cell::new(0),
            group_texture_budget: GROUP_TEXTURE_BUDGET,
            texture_pool: TexturePool::default(),
            group_path_intermediates: HashMap::new(),
            instance_buffer_pool,
            #[cfg(any(test, feature = "test-support"))]
            headless_render_target: None,
            #[cfg(any(test, feature = "test-support"))]
            drawn_frames: 0,
            #[cfg(test)]
            last_presented: None,
            #[cfg(test)]
            full_quads_only: false,
            #[cfg(test)]
            plain_run_fold_area: 0.,
            partial: PartialRedraw::default(),
            hidden_quads: Vec::new(),
        }
    }

    pub fn layer(&self) -> Option<&metal::MetalLayerRef> {
        self.layer.as_ref().map(|l| l.as_ref())
    }

    pub fn layer_ptr(&self) -> *mut CAMetalLayer {
        self.layer
            .as_ref()
            .map(|l| l.as_ptr())
            .unwrap_or(ptr::null_mut())
    }

    pub fn sprite_atlas(&self) -> &Arc<MetalAtlas> {
        &self.shared.sprite_atlas
    }

    pub fn presents_with_transaction(&self) -> bool {
        self.presents_with_transaction
    }

    pub fn set_presents_with_transaction(&mut self, presents_with_transaction: bool) {
        self.presents_with_transaction = presents_with_transaction;
        if let Some(layer) = &self.layer {
            layer.set_presents_with_transaction(presents_with_transaction);
        }
    }

    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) {
        if let Some(layer) = &self.layer {
            let ns_size = NSSize {
                width: size.width.0 as f64,
                height: size.height.0 as f64,
            };
            unsafe {
                let _: () = msg_send![
                    layer.as_ref(),
                    setDrawableSize: ns_size
                ];
            }
        }
        self.update_path_intermediate_textures(size);
    }

    /// Gives back the drawables the layer holds, for a layer that is hidden until its next frame.
    /// Shrinking it is not enough: the drawable on screen stays until another is presented, and the
    /// idle one in the layer's pool until another is asked for. Not the path intermediate, which
    /// the other layers share; `update_drawable_size` grows the layer back.
    pub fn release_drawables(&mut self) {
        let Some(layer) = &self.layer else {
            return;
        };
        let ns_size = NSSize {
            width: 1.,
            height: 1.,
        };
        unsafe {
            let _: () = msg_send![layer.as_ref(), setDrawableSize: ns_size];
        }
        if let Some(drawable) = layer.next_drawable() {
            drawable.present();
        }
        drop(layer.next_drawable());
    }

    /// Gives back the drawables the layer pools beyond the one on screen, for a window that has
    /// presented nothing for a while. The layer keeps showing the drawable it last presented (it is
    /// the layer's contents) and nothing is presented here, so the picture does not change, unlike
    /// `release_drawables`, whose presented 1x1 frame blanks a layer that is hidden anyway. A layer
    /// keeps the drawables it handed out until it is asked for one at another size, and drops the
    /// idle ones then: shrinking the size and asking once drops the pool, and the size is put back
    /// for the next frame, which asks for one drawable of the window's size.
    pub fn trim_idle_drawables(&mut self) {
        let Some(layer) = &self.layer else {
            return;
        };
        let size = layer.drawable_size();
        let small = NSSize {
            width: 1.,
            height: 1.,
        };
        unsafe {
            let _: () = msg_send![layer.as_ref(), setDrawableSize: small];
        }
        objc::rc::autoreleasepool(|| {
            let _ = layer.next_drawable();
        });
        unsafe {
            let _: () = msg_send![layer.as_ref(), setDrawableSize: NSSize {
                width: size.width,
                height: size.height,
            }];
        }
    }

    /// The object the layer shows (the drawable it presented last, which stays on screen until another
    /// one is presented), null if it has presented none.
    #[cfg(any(test, feature = "test-support"))]
    pub fn layer_contents(&self) -> *mut objc::runtime::Object {
        let Some(layer) = &self.layer else {
            return ptr::null_mut();
        };
        unsafe { msg_send![layer.as_ref(), contents] }
    }

    /// How many frames `draw_orders` took a drawable of the layer for.
    #[cfg(any(test, feature = "test-support"))]
    pub fn drawn_frames(&self) -> usize {
        self.drawn_frames
    }

    /// Keeps the path intermediate the size of the window if there is one; it is made by
    /// [`Self::prepare_path_intermediate`] for the first frame that draws a path.
    fn update_path_intermediate_textures(&mut self, size: Size<DevicePixels>) {
        self.shared.resize_path_intermediate(size);
    }

    /// Makes the path intermediate for a frame of `orders` that draws a path. It is made before
    /// the frame is encoded, so that the batch of paths finds it. One that exists is kept at the
    /// window's size by [`Self::update_path_intermediate_textures`], which every draw calls first.
    fn prepare_path_intermediate(
        &self,
        scene: &Scene,
        orders: OrderRange,
        size: Size<DevicePixels>,
    ) {
        if self.shared.path_intermediate_exists() {
            return;
        }
        if scene.has_paths_in(orders) {
            self.shared.ensure_path_intermediate(size);
        }
    }

    pub fn update_transparency(&mut self, transparent: bool) {
        self.opaque = !transparent;
        if let Some(layer) = &self.layer {
            layer.set_opaque(!transparent);
        }
    }

    pub fn destroy(&self) {
        // nothing to do
    }

    pub fn draw(&mut self, scene: &Scene) {
        self.draw_orders(scene, OrderRange::ALL);
    }

    /// Draws the primitives and groups of `scene` whose order is in `orders`, clearing the rest.
    pub fn draw_orders(&mut self, scene: &Scene, orders: OrderRange) {
        // The picture is not the persistent target's now.
        self.partial.valid = false;
        self.draw_frame(scene, orders, None);
    }

    /// Draws `scene`, which differs from the scene drawn before only inside `damage` (`None`: anywhere):
    /// the picture is kept in a texture of its own, a damaged frame draws only the damaged part of it
    /// and every frame copies it to the drawable. The scene must not have an effect group, a native
    /// surface or a surface, and the window must be opaque; a scene that does is drawn whole.
    ///
    /// The quads of `scene.quads` at the indices of `hidden_quads` (ascending) are drawn
    /// transparent: the scene is not changed, so a text caret that is dark, or shown by a layer of
    /// the window, is left out of the picture.
    pub fn draw_with_damage(&mut self, scene: &Scene, damage: Option<FrameDamage>, hidden_quads: &[usize]) {
        self.hidden_quads.clear();
        self.hidden_quads.extend_from_slice(hidden_quads);
        if self.draws_in_part(scene) {
            self.draw_frame(scene, OrderRange::ALL, Some(damage));
        } else {
            self.draw_orders(scene, OrderRange::ALL);
        }
        self.hidden_quads.clear();
    }

    /// Whether `scene` can go through the persistent target: an effect group reads and writes the
    /// pixels around it, a surface is not a box, and a transparent window is composited over what is
    /// behind it, which the target's black clear is not.
    fn draws_in_part(&self, scene: &Scene) -> bool {
        self.opaque && scene.groups.is_empty() && scene.surfaces.is_empty()
    }

    /// `damage` is `Some` for a frame that goes through the persistent target.
    fn draw_frame(
        &mut self,
        scene: &Scene,
        orders: OrderRange,
        damage: Option<Option<FrameDamage>>,
    ) {
        let layer = match &self.layer {
            Some(l) => l.clone(),
            None => {
                log::error!(
                    "draw() called on headless renderer - use render_scene_to_image() instead"
                );
                return;
            }
        };
        let viewport_size = layer.drawable_size();
        let viewport_size: Size<DevicePixels> = size(
            (viewport_size.width.ceil() as i32).into(),
            (viewport_size.height.ceil() as i32).into(),
        );
        let stats = render_stats_enabled().then(std::time::Instant::now);
        let gpu_log_started = gpui::frame_kind::enabled().then(std::time::Instant::now);
        let drawable = if let Some(drawable) = layer.next_drawable() {
            drawable
        } else {
            self.partial.valid = false;
            log::error!(
                "failed to retrieve next drawable, drawable size: {:?}",
                viewport_size
            );
            return;
        };
        #[cfg(any(test, feature = "test-support"))]
        {
            self.drawn_frames += 1;
        }
        let stats = stats.map(|started| {
            (
                encoders_opened(),
                started.elapsed(),
                std::time::Instant::now(),
            )
        });

        let command_buffer =
            match self.render_frame_in(scene, orders, drawable.texture(), viewport_size, damage.clone()) {
                Ok(command_buffer) => command_buffer,
                Err(error) => {
                    self.partial.valid = false;
                    log::error!("failed to render: {error:#}");
                    return;
                }
            };
        let encoded = stats.map(|(encoders_before, drawable_time, started)| {
            (
                encoders_opened() - encoders_before,
                drawable_time,
                started.elapsed(),
                std::time::Instant::now(),
            )
        });

        log_presented_time(&drawable);
        if let Some(started) = gpu_log_started {
            let shift = self.partial.last_shift.take();
            let label = match &damage {
                None => "damage=off".to_string(),
                Some(None) => "damage=full".to_string(),
                Some(Some(damage)) => {
                    let area = damage.bounds();
                    let shift = match shift {
                        Some(by) => format!("{},{}", by.x.0, by.y.0),
                        None => "none".to_string(),
                    };
                    format!(
                        "damage={}x{}+{}+{} shift={shift} rects={}",
                        area.size.width.0,
                        area.size.height.0,
                        area.origin.x.0,
                        area.origin.y.0,
                        self.partial.last_rects
                    )
                }
            };
            log_gpu_time(
                &command_buffer,
                gpui::frame_kind::kind(),
                viewport_size,
                started.elapsed().as_secs_f64() * 1e3,
                &label,
            );
        }
        #[cfg(test)]
        {
            self.last_presented = Some((drawable.to_owned(), command_buffer.to_owned()));
        }
        if self.presents_with_transaction {
            command_buffer.commit();
            command_buffer.wait_until_scheduled();
            drawable.present();
        } else {
            command_buffer.present_drawable(drawable);
            command_buffer.commit();
        }
        if let Some((encoders, drawable_time, encode_time, presenting)) = encoded {
            eprintln!(
                "[gpuix-render] encoders={} drawable_ms={:.3} encode_ms={:.3} present_ms={:.3} pool_mb={:.1}",
                encoders,
                drawable_time.as_secs_f64() * 1e3,
                encode_time.as_secs_f64() * 1e3,
                presenting.elapsed().as_secs_f64() * 1e3,
                self.texture_pool.bytes() as f64 / 1e6,
            );
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn render_frame(
        &mut self,
        scene: &Scene,
        texture: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
    ) -> Result<metal::CommandBuffer> {
        self.render_frame_in(scene, OrderRange::ALL, texture, viewport_size, None)
    }

    fn render_frame_in(
        &mut self,
        scene: &Scene,
        orders: OrderRange,
        texture: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
        damage: Option<Option<FrameDamage>>,
    ) -> Result<metal::CommandBuffer> {
        let mut writer = InstanceBufferWriter::new(
            &self.device,
            &self.instance_buffer_pool,
            self.shared.is_unified_memory,
        );
        let command_buffer = match damage {
            None => {
                self.draw_primitives_to_texture(scene, orders, &mut writer, texture, viewport_size)
            }
            Some(damage) => {
                self.draw_through_target(scene, damage, &mut writer, texture, viewport_size)
            }
        };
        self.texture_pool.end_frame();
        let command_buffer = command_buffer?;

        let instance_buffer_pool = self.instance_buffer_pool.clone();
        let instance_buffer = Cell::new(Some(writer.finish()));
        let block = ConcreteBlock::new(move |_| {
            if let Some(instance_buffer) = instance_buffer.take() {
                instance_buffer_pool.lock().release(instance_buffer);
            }
        });
        let block = block.copy();
        command_buffer.add_completed_handler(&block);

        Ok(command_buffer)
    }

    /// Renders the scene to a texture and returns the pixel data as an RGBA image.
    /// This does not present the frame to screen - useful for visual testing
    /// where we want to capture what would be rendered without displaying it.
    ///
    /// Note: This requires a layer-backed renderer. For headless rendering,
    /// use `render_scene_to_image()` instead.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_to_image(&mut self, scene: &Scene) -> Result<RgbaImage> {
        let layer = self
            .layer
            .clone()
            .ok_or_else(|| anyhow::anyhow!("render_to_image requires a layer-backed renderer"))?;
        let viewport_size = layer.drawable_size();
        let viewport_size: Size<DevicePixels> = size(
            (viewport_size.width.ceil() as i32).into(),
            (viewport_size.height.ceil() as i32).into(),
        );
        let drawable = layer
            .next_drawable()
            .ok_or_else(|| anyhow::anyhow!("Failed to get drawable for render_to_image"))?;

        let command_buffer = self.render_frame(scene, drawable.texture(), viewport_size)?;

        // Commit and wait for completion without presenting
        command_buffer.commit();
        command_buffer.wait_until_completed();

        read_texture_to_image(drawable.texture())
    }

    /// The picture of the persistent target, which frames drawn with damage keep (`None` if they
    /// keep none, or the last frame left it stale).
    #[cfg(any(test, feature = "test-support"))]
    pub fn shown_picture(&mut self) -> Result<Option<RgbaImage>> {
        let Some(target) = self.partial.target.as_ref().filter(|_| self.partial.valid) else {
            return Ok(None);
        };
        let descriptor = metal::TextureDescriptor::new();
        descriptor.set_width(target.width());
        descriptor.set_height(target.height());
        descriptor.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
        descriptor.set_storage_mode(metal::MTLStorageMode::Shared);
        let readable = self.device.new_texture(&descriptor);
        let command_buffer = self.shared.command_queue.new_command_buffer();
        let blit = command_buffer.new_blit_command_encoder();
        blit.copy_from_texture(
            target,
            0,
            0,
            metal::MTLOrigin { x: 0, y: 0, z: 0 },
            metal::MTLSize {
                width: target.width(),
                height: target.height(),
                depth: 1,
            },
            &readable,
            0,
            0,
            metal::MTLOrigin { x: 0, y: 0, z: 0 },
        );
        blit.end_encoding();
        command_buffer.commit();
        command_buffer.wait_until_completed();
        read_texture_to_image(&readable).map(Some)
    }

    /// Draws `scene` as [`MetalRenderer::draw_with_damage`] does (through the persistent target, in part
    /// when `damage` is given and the target holds the frame before; whole when the scene or the window
    /// is not for it) onto a texture of its own, and returns what that holds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_scene_partial_to_image(
        &mut self,
        scene: &Scene,
        damage: Option<FrameDamage>,
        size: Size<DevicePixels>,
    ) -> Result<RgbaImage> {
        let texture_descriptor = metal::TextureDescriptor::new();
        texture_descriptor.set_width(size.width.0 as u64);
        texture_descriptor.set_height(size.height.0 as u64);
        texture_descriptor.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
        texture_descriptor
            .set_usage(metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead);
        texture_descriptor.set_storage_mode(metal::MTLStorageMode::Managed);
        let destination = self.device.new_texture(&texture_descriptor);
        let damage = match self.draws_in_part(scene) {
            true => Some(damage),
            false => {
                self.partial.valid = false;
                None
            }
        };
        let command_buffer = self.render_frame_in(scene, OrderRange::ALL, &destination, size, damage)?;
        if !self.shared.is_unified_memory {
            let blit = command_buffer.new_blit_command_encoder();
            blit.synchronize_resource(&destination);
            blit.end_encoding();
        }
        command_buffer.commit();
        command_buffer.wait_until_completed();
        read_texture_to_image(&destination)
    }

    /// Renders a scene to an image without requiring a window or CAMetalLayer.
    ///
    /// This is the primary method for headless rendering. It creates an offscreen
    /// texture, renders the scene to it, and returns the pixel data as an RGBA image.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<RgbaImage> {
        self.render_scene_to_image_in(scene, OrderRange::ALL, size)
    }

    /// [`MetalRenderer::render_scene_to_image`] of the primitives and groups whose order is in
    /// `orders`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_scene_to_image_in(
        &mut self,
        scene: &Scene,
        orders: OrderRange,
        size: Size<DevicePixels>,
    ) -> Result<RgbaImage> {
        if size.width.0 <= 0 || size.height.0 <= 0 {
            anyhow::bail!("Invalid size for render_scene_to_image: {:?}", size);
        }

        // Update path intermediate textures for this size
        self.update_path_intermediate_textures(size);

        // Create an offscreen texture as render target
        let texture_descriptor = metal::TextureDescriptor::new();
        texture_descriptor.set_width(size.width.0 as u64);
        texture_descriptor.set_height(size.height.0 as u64);
        texture_descriptor.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
        texture_descriptor
            .set_usage(metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead);
        texture_descriptor.set_storage_mode(metal::MTLStorageMode::Managed);
        let target_texture = self.device.new_texture(&texture_descriptor);

        let command_buffer = self.render_frame_in(scene, orders, &target_texture, size, None)?;

        // On discrete GPUs (non-unified memory), Managed textures require an
        // explicit blit synchronize before the CPU can read back the rendered
        // data. Without this, get_bytes returns stale zeros.
        if !self.shared.is_unified_memory {
            let blit = command_buffer.new_blit_command_encoder();
            blit.synchronize_resource(&target_texture);
            blit.end_encoding();
        }

        // Commit and wait for completion
        command_buffer.commit();
        command_buffer.wait_until_completed();

        read_texture_to_image(&target_texture)
    }

    /// Renders a scene to a reused offscreen texture without reading pixels
    /// back or blocking on GPU completion.
    ///
    /// This mirrors the CPU cost of presenting a frame to a window (scene
    /// encoding, instance buffer writes, command submission) and is used by
    /// headless benchmark rendering, where the produced pixels are never
    /// inspected.
    #[cfg(any(test, feature = "test-support"))]
    pub fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()> {
        if size.width.0 <= 0 || size.height.0 <= 0 {
            anyhow::bail!("Invalid size for render_scene: {:?}", size);
        }

        self.update_path_intermediate_textures(size);

        let needs_new_target = self.headless_render_target.as_ref().is_none_or(|texture| {
            texture.width() != size.width.0 as u64 || texture.height() != size.height.0 as u64
        });
        if needs_new_target {
            let texture_descriptor = metal::TextureDescriptor::new();
            texture_descriptor.set_width(size.width.0 as u64);
            texture_descriptor.set_height(size.height.0 as u64);
            texture_descriptor.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
            texture_descriptor.set_usage(
                metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead,
            );
            texture_descriptor.set_storage_mode(metal::MTLStorageMode::Private);
            self.headless_render_target = Some(self.device.new_texture(&texture_descriptor));
        }
        let target_texture = self
            .headless_render_target
            .clone()
            .expect("just ensured the render target exists");

        let command_buffer = self.render_frame(scene, &target_texture, size)?;

        // Commit without waiting, mirroring presentation to a real window where
        // the CPU doesn't block on the GPU.
        command_buffer.commit();
        Ok(())
    }

    /// Runs `draw` once for each scissor of a damaged frame, with that scissor set on `encoder` and
    /// given to `draw`, or once with none as it is for a frame drawn whole and for what is drawn into
    /// an effect group.
    fn per_scissor(
        &self,
        encoder: &metal::RenderCommandEncoderRef,
        mut draw: impl FnMut(&metal::RenderCommandEncoderRef, Option<[u64; 4]>) -> Result<()>,
    ) -> Result<()> {
        let scissors = self.partial.scissors.borrow();
        if scissors.is_empty() || self.group_depth.get() != 0 {
            return draw(encoder, None);
        }
        for scissor in scissors.iter() {
            let [x, y, width, height] = *scissor;
            encoder.set_scissor_rect(metal::MTLScissorRect { x, y, width, height });
            draw(encoder, Some(*scissor))?;
        }
        Ok(())
    }

    /// Opens a pass that draws into the target of the frame being encoded. In a damaged frame the
    /// pass keeps what the target holds and draws only inside the scissors, and the first of them
    /// paints the scissors black first: what the scene paints there is all of what shows, as after a
    /// clear.
    fn open_target_encoder<'a>(
        &self,
        command_buffer: &'a metal::CommandBufferRef,
        texture: &'a metal::TextureRef,
        viewport_size: Size<DevicePixels>,
        clear_color: Option<metal::MTLClearColor>,
        writer: &mut InstanceBufferWriter,
    ) -> Result<&'a metal::RenderCommandEncoderRef> {
        let encoder =
            new_command_encoder_for_texture(command_buffer, texture, viewport_size, clear_color);
        if self.group_depth.get() != 0 {
            return Ok(encoder);
        }
        if self.partial.scissors.borrow().is_empty() {
            return Ok(encoder);
        }
        if self.partial.clear_pending.replace(false) {
            let blacks: Vec<Quad> = self
                .partial
                .scissors
                .borrow()
                .iter()
                .map(|[x, y, width, height]| {
                    let area = Bounds {
                        origin: point(ScaledPixels(*x as f32), ScaledPixels(*y as f32)),
                        size: size(ScaledPixels(*width as f32), ScaledPixels(*height as f32)),
                    };
                    Quad {
                        bounds: area,
                        content_mask: ContentMask {
                            bounds: area,
                            corner_radii: gpui::Corners::default(),
                            corner_radii_y: gpui::Corners::default(),
                        },
                        background: gpui::black().into(),
                        ..Quad::default()
                    }
                })
                .collect();
            let binding = writer.write(&blacks)?;
            let mut at = 0;
            self.per_scissor(encoder, |encoder, _| {
                self.draw_quad_instances(self.clear_quad_pipeline(), &binding, at..at + 1, viewport_size, encoder);
                at += 1;
                Ok(())
            })?;
        }
        Ok(encoder)
    }

    /// Moves the pixels of `target` that `shift` says are kept: through a scratch texture, since a
    /// copy within one texture is not defined where the source and the destination overlap. False,
    /// with nothing copied, if the pixels kept or the ones they come from are not all in the target:
    /// the damage's window is its viewport rounded up and a drawable's size is rounded, so the
    /// region can run a pixel past the target.
    fn blit_shift(
        &mut self,
        command_buffer: &metal::CommandBufferRef,
        target: &metal::TextureRef,
        shift: &gpui::Shift,
    ) -> bool {
        let kept = shift.kept();
        let inside = |x: i32, y: i32| {
            x >= 0
                && y >= 0
                && x + kept.size.width.0 <= target.width() as i32
                && y + kept.size.height.0 <= target.height() as i32
        };
        if kept.is_empty()
            || !inside(kept.origin.x.0, kept.origin.y.0)
            || !inside(kept.origin.x.0 - shift.by.x.0, kept.origin.y.0 - shift.by.y.0)
        {
            return false;
        }
        let (width, height) = (kept.size.width.0 as u64, kept.size.height.0 as u64);
        // The size of the region and not of `kept`: `kept` shrinks and grows with `by` and the pool
        // gives back only a texture of exactly the size asked for.
        let scratch = self.acquire_texture(shift.region.size.width.0 as u32, shift.region.size.height.0 as u32);
        let origin = |x: i32, y: i32| metal::MTLOrigin { x: x as u64, y: y as u64, z: 0 };
        let extent = metal::MTLSize { width, height, depth: 1 };
        let blit = command_buffer.new_blit_command_encoder();
        blit.copy_from_texture(
            target,
            0,
            0,
            origin(kept.origin.x.0 - shift.by.x.0, kept.origin.y.0 - shift.by.y.0),
            extent,
            &scratch,
            0,
            0,
            origin(0, 0),
        );
        blit.copy_from_texture(&scratch, 0, 0, origin(0, 0), extent, target, 0, 0, origin(kept.origin.x.0, kept.origin.y.0));
        blit.end_encoding();
        // The commands that read it are in this command buffer, and the pool's textures are used in
        // the same way: one that a later command buffer of the queue takes runs after them.
        self.release_texture(scratch);
        self.partial.last_shift = Some(shift.by);
        true
    }

    /// Draws `scene` into the persistent target and copies that to `texture`. With `damage` (the part
    /// of the scene that differs from the picture the target holds) only that part is drawn: the
    /// pixels it says moved are copied into place first, and its rectangles are drawn over them.
    fn draw_through_target(
        &mut self,
        scene: &Scene,
        damage: Option<FrameDamage>,
        writer: &mut InstanceBufferWriter,
        texture: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
    ) -> Result<metal::CommandBuffer> {
        let command_queue = self.shared.command_queue.clone();
        let command_buffer = command_queue.new_command_buffer();
        self.update_path_intermediate_textures(viewport_size);
        self.prepare_path_intermediate(scene, OrderRange::ALL, viewport_size);
        let path_intermediate = self.shared.path_intermediate();
        let (width, height) = (viewport_size.width.0 as u64, viewport_size.height.0 as u64);
        let target = match self.partial.target.take() {
            Some(target) if target.width() == width && target.height() == height => target,
            _ => {
                self.partial.valid = false;
                let descriptor = metal::TextureDescriptor::new();
                descriptor.set_width(width);
                descriptor.set_height(height);
                descriptor.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
                descriptor.set_storage_mode(metal::MTLStorageMode::Private);
                descriptor.set_usage(
                    metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead,
                );
                self.device.new_texture(&descriptor)
            }
        };
        let mut damage = damage.filter(|_| self.partial.valid);
        self.partial.last_shift = None;
        if let Some(shift) = damage.as_ref().and_then(|damage| damage.shift) {
            if !self.blit_shift(command_buffer, &target, &shift) {
                // Nothing was copied, so the region is wrong all over: drawn with the rectangles that
                // hold the rest, in one (the bands the shift exposes are already in `rects`).
                let damage = damage.as_mut().expect("the damage has a shift");
                damage.shift = None;
                let (mut left, mut top) = (shift.region.origin.x.0, shift.region.origin.y.0);
                let (mut right, mut bottom) = (left + shift.region.size.width.0, top + shift.region.size.height.0);
                for rect in &damage.rects {
                    left = left.min(rect.origin.x.0);
                    top = top.min(rect.origin.y.0);
                    right = right.max(rect.origin.x.0 + rect.size.width.0);
                    bottom = bottom.max(rect.origin.y.0 + rect.size.height.0);
                }
                *damage = FrameDamage::rect(Bounds {
                    origin: point(DevicePixels(left), DevicePixels(top)),
                    size: size(DevicePixels(right - left), DevicePixels(bottom - top)),
                });
            }
        }
        self.partial.last_rects = damage.as_ref().map_or(0, |damage| damage.rects.len());
        let scissors = damage.map(|damage| {
            damage
                .rects
                .iter()
                .filter_map(|area| {
                    let left = area.origin.x.0.clamp(0, viewport_size.width.0);
                    let top = area.origin.y.0.clamp(0, viewport_size.height.0);
                    let right = (area.origin.x.0 + area.size.width.0).clamp(left, viewport_size.width.0);
                    let bottom = (area.origin.y.0 + area.size.height.0).clamp(top, viewport_size.height.0);
                    (right > left && bottom > top)
                        .then_some([left as u64, top as u64, (right - left) as u64, (bottom - top) as u64])
                })
                .collect::<Vec<_>>()
        });
        // Until the frame is encoded the target holds neither the picture before nor the one after.
        self.partial.valid = false;
        match scissors {
            Some(scissors) if scissors.is_empty() => {}
            Some(scissors) => {
                *self.partial.scissors.borrow_mut() = scissors;
                self.partial.clear_pending.set(true);
                let encoded = self.encode_scene(
                    scene,
                    OrderRange::ALL,
                    command_buffer,
                    &target,
                    viewport_size,
                    None,
                    writer,
                    path_intermediate,
                    false,
                );
                self.partial.scissors.borrow_mut().clear();
                self.partial.clear_pending.set(false);
                encoded?;
            }
            None => {
                let clear_color = metal::MTLClearColor::new(0., 0., 0., 1.);
                self.encode_scene(
                    scene,
                    OrderRange::ALL,
                    command_buffer,
                    &target,
                    viewport_size,
                    Some(clear_color),
                    writer,
                    path_intermediate,
                    false,
                )?;
            }
        }
        self.copy_pass(command_buffer, &target, texture);
        self.partial.target = Some(target);
        self.partial.valid = true;
        self.shared.sprite_atlas.track_submission(command_buffer);
        Ok(command_buffer.to_owned())
    }

    fn draw_primitives_to_texture(
        &mut self,
        scene: &Scene,
        orders: OrderRange,
        writer: &mut InstanceBufferWriter,
        texture: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
    ) -> Result<metal::CommandBuffer> {
        let command_queue = self.shared.command_queue.clone();
        let command_buffer = command_queue.new_command_buffer();
        let alpha = if self.opaque { 1. } else { 0. };
        let clear_color = metal::MTLClearColor::new(0., 0., 0., alpha);
        self.update_path_intermediate_textures(viewport_size);
        self.prepare_path_intermediate(scene, orders, viewport_size);
        let path_intermediate = self.shared.path_intermediate();

        // A backdrop filter reads what is already drawn, which a drawable that is only a render
        // target can't be asked for. Draw into a texture first, then copy it over.
        let reads_target = scene.groups[group_indices(scene, orders)]
            .iter()
            .any(|group| !group.effect.backdrop_filters.is_empty());
        let readable = texture.usage().contains(metal::MTLTextureUsage::ShaderRead);
        if reads_target && !readable {
            let frame =
                self.acquire_texture(viewport_size.width.0 as u32, viewport_size.height.0 as u32);
            self.encode_scene(
                scene,
                orders,
                command_buffer,
                &frame,
                viewport_size,
                Some(clear_color),
                writer,
                path_intermediate,
                false,
            )?;
            self.copy_pass(command_buffer, &frame, texture);
            self.release_texture(frame);
        } else {
            self.encode_scene(
                scene,
                orders,
                command_buffer,
                texture,
                viewport_size,
                Some(clear_color),
                writer,
                path_intermediate,
                false,
            )?;
        }

        // Dynamic atlas updates use CPU replacement, so retain the newest
        // submission as a fence until the GPU has finished sampling it.
        self.shared.sprite_atlas.track_submission(command_buffer);
        Ok(command_buffer.to_owned())
    }

    /// Draws every batch of the scene into the texture, with the viewport the size of the texture.
    /// `in_group` is set for a scene that is the content of an effect group.
    #[allow(clippy::too_many_arguments)]
    fn encode_scene(
        &mut self,
        scene: &Scene,
        orders: OrderRange,
        command_buffer: &metal::CommandBufferRef,
        texture: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
        clear_color: Option<metal::MTLClearColor>,
        writer: &mut InstanceBufferWriter,
        path_intermediate: Option<PathIntermediate>,
        in_group: bool,
    ) -> Result<()> {
        let previous_depth = self.group_depth.get();
        self.group_depth.set(usize::from(in_group));
        let result = self.encode_batches(
            scene,
            orders,
            command_buffer,
            texture,
            viewport_size,
            clear_color,
            writer,
            path_intermediate,
        );
        self.group_depth.set(previous_depth);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_batches(
        &mut self,
        scene: &Scene,
        orders: OrderRange,
        command_buffer: &metal::CommandBufferRef,
        texture: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
        clear_color: Option<metal::MTLClearColor>,
        writer: &mut InstanceBufferWriter,
        path_intermediate: Option<PathIntermediate>,
    ) -> Result<()> {
        // Nothing to draw, which an overlay above a native surface often is: clear and be done.
        if scene.batches_in(orders).next().is_none() {
            self.open_target_encoder(command_buffer, texture, viewport_size, clear_color, writer)?
                .end_encoding();
            return Ok(());
        }
        let hidden_quads = if self.group_depth.get() == 0 { self.hidden_quads.clone() } else { Vec::new() };
        let instance_bindings = write_instances(scene, &hidden_quads, writer).with_context(|| {
            format!(
                "scene too large: {} paths, {} shadows, {} quads, {} underlines, {} mono, {} poly, {} surfaces",
                scene.paths.len(),
                scene.shadows.len(),
                scene.quads.len(),
                scene.underlines.len(),
                scene.monochrome_sprites.len(),
                scene.polychrome_sprites.len(),
                scene.surfaces.len(),
            )
        })?;

        // Group textures are drawn before the target's encoder opens, so that compositing a group
        // does not end the encoder: a new one would Load and Store the whole target again.
        let mut groups = GroupQueue::new(scene.groups.len(), group_indices(scene, orders));
        self.prepare_groups(scene, &mut groups, command_buffer, writer)?;

        let mut command_encoder = self.open_target_encoder(
            command_buffer,
            texture,
            viewport_size,
            clear_color,
            writer,
        )?;

        for batch in scene.batches_in(orders) {
            match batch {
                PrimitiveBatch::Shadows(range) => self.per_scissor(command_encoder, |encoder, scissor| {
                    let Some(shadows) = culled(&scene.shadows[range.clone()], scissor, Shadow::drawn_bounds, |shadow| shadow.content_mask.bounds) else {
                        self.draw_shadows(range.clone(), &instance_bindings, viewport_size, encoder);
                        return Ok(());
                    };
                    let mut bindings = instance_bindings.clone();
                    bindings.shadows = writer.write(&shadows)?;
                    self.draw_shadows(0..shadows.len(), &bindings, viewport_size, encoder);
                    Ok(())
                })?,
                PrimitiveBatch::Quads(range) => self.per_scissor(command_encoder, |encoder, scissor| {
                    let Some(quads) = culled_with(
                        &scene.quads[range.clone()],
                        scissor,
                        Quad::window_bounds,
                        |quad| quad.content_mask.bounds,
                        |at, quad| {
                            if hidden_quads.binary_search(&(range.start + at)).is_ok() {
                                hide_quad(quad);
                            }
                        },
                    ) else {
                        self.draw_quads(&scene.quads, range.clone(), &instance_bindings, viewport_size, encoder);
                        return Ok(());
                    };
                    let mut bindings = instance_bindings.clone();
                    bindings.quads = writer.write(&quads)?;
                    self.draw_quads(&quads, 0..quads.len(), &bindings, viewport_size, encoder);
                    Ok(())
                })?,
                PrimitiveBatch::Paths(range) => {
                    let paths = &scene.paths[range];
                    command_encoder.end_encoding();

                    let Some(intermediate) = path_intermediate.as_ref() else {
                        anyhow::bail!("missing path intermediate texture");
                    };
                    let did_draw = self.draw_paths_to_intermediate(
                        paths,
                        intermediate,
                        writer,
                        viewport_size,
                        command_buffer,
                    )?;

                    command_encoder = self.open_target_encoder(
                        command_buffer,
                        texture,
                        viewport_size,
                        None,
                        writer,
                    )?;

                    if did_draw {
                        if let Err(error) = self.per_scissor(command_encoder, |encoder, _| {
                            self.draw_paths_from_intermediate(
                                paths,
                                intermediate,
                                writer,
                                viewport_size,
                                encoder,
                            )
                        }) {
                            command_encoder.end_encoding();
                            return Err(error);
                        }
                    }
                }
                PrimitiveBatch::Underlines(range) => self.per_scissor(command_encoder, |encoder, scissor| {
                    let Some(underlines) = culled(&scene.underlines[range.clone()], scissor, Underline::window_bounds, |underline| underline.content_mask.bounds) else {
                        self.draw_underlines(range.clone(), &instance_bindings, viewport_size, encoder);
                        return Ok(());
                    };
                    let mut bindings = instance_bindings.clone();
                    bindings.underlines = writer.write(&underlines)?;
                    self.draw_underlines(0..underlines.len(), &bindings, viewport_size, encoder);
                    Ok(())
                })?,
                PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                    self.per_scissor(command_encoder, |encoder, scissor| {
                        let Some(sprites) = culled(&scene.monochrome_sprites[range.clone()], scissor, MonochromeSprite::window_bounds, |sprite| sprite.content_mask.bounds) else {
                            self.draw_monochrome_sprites(texture_id, range.clone(), &instance_bindings, viewport_size, encoder);
                            return Ok(());
                        };
                        let mut bindings = instance_bindings.clone();
                        bindings.monochrome_sprites = writer.write(&sprites)?;
                        self.draw_monochrome_sprites(texture_id, 0..sprites.len(), &bindings, viewport_size, encoder);
                        Ok(())
                    })?
                }
                PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                    self.per_scissor(command_encoder, |encoder, scissor| {
                        let Some(sprites) = culled(&scene.polychrome_sprites[range.clone()], scissor, PolychromeSprite::window_bounds, |sprite| sprite.content_mask.bounds) else {
                            self.draw_polychrome_sprites(texture_id, range.clone(), &instance_bindings, viewport_size, encoder);
                            return Ok(());
                        };
                        let mut bindings = instance_bindings.clone();
                        bindings.polychrome_sprites = writer.write(&sprites)?;
                        self.draw_polychrome_sprites(texture_id, 0..sprites.len(), &bindings, viewport_size, encoder);
                        Ok(())
                    })?
                }
                PrimitiveBatch::Surfaces(range) => self.draw_surfaces(
                    &scene.surfaces[range.clone()],
                    range.start,
                    &instance_bindings,
                    viewport_size,
                    command_encoder,
                ),
                PrimitiveBatch::EffectGroups(range) => {
                    for index in range {
                        if groups.is_waiting(index) {
                            command_encoder.end_encoding();
                            self.prepare_groups(scene, &mut groups, command_buffer, writer)?;
                            command_encoder = self.open_target_encoder(
                                command_buffer,
                                texture,
                                viewport_size,
                                None,
                                writer,
                            )?;
                        }
                        let group = &scene.groups[index];
                        let prepared = groups.take(index);
                        // A backdrop filter copies what the target holds so far, which needs the
                        // draws before it to have ended.
                        if !group.effect.backdrop_filters.is_empty() {
                            command_encoder.end_encoding();
                            let result = self.draw_backdrop(
                                group,
                                &prepared,
                                command_buffer,
                                writer,
                                texture,
                                viewport_size,
                            );
                            command_encoder = self.open_target_encoder(
                                command_buffer,
                                texture,
                                viewport_size,
                                None,
                                writer,
                            )?;
                            if let Err(error) = result {
                                command_encoder.end_encoding();
                                return Err(error);
                            }
                        }
                        let result = self.composite_group(
                            group,
                            &prepared,
                            writer,
                            viewport_size,
                            command_encoder,
                        );
                        self.release_prepared(prepared);
                        if let Err(error) = result {
                            command_encoder.end_encoding();
                            return Err(error);
                        }
                    }
                }
                PrimitiveBatch::SubpixelSprites { .. } => unreachable!(),
            }
        }

        command_encoder.end_encoding();
        Ok(())
    }

    fn draw_paths_to_intermediate(
        &self,
        paths: &[Path<ScaledPixels>],
        intermediate: &PathIntermediate,
        writer: &mut InstanceBufferWriter,
        viewport_size: Size<DevicePixels>,
        command_buffer: &metal::CommandBufferRef,
    ) -> Result<bool> {
        if paths.is_empty() {
            return Ok(false);
        }
        let intermediate_texture = &intermediate.texture;

        let mut vertices = Vec::new();
        for path in paths {
            vertices.extend(path.vertices.iter().map(|v| PathRasterizationVertex {
                xy_position: v.xy_position,
                st_position: v.st_position,
                color: path.color,
                bounds: path.bounds.intersect(&path.content_mask.bounds),
                content_mask: path.content_mask,
            }));
        }
        let vertex_instance_bindings = writer.write(&vertices)?;

        let render_pass_descriptor = metal::RenderPassDescriptor::new();
        let color_attachment = render_pass_descriptor
            .color_attachments()
            .object_at(0)
            .unwrap();
        color_attachment.set_load_action(metal::MTLLoadAction::Clear);
        color_attachment.set_clear_color(metal::MTLClearColor::new(0., 0., 0., 0.));

        if let Some(msaa_texture) = &intermediate.msaa {
            color_attachment.set_texture(Some(msaa_texture));
            color_attachment.set_resolve_texture(Some(intermediate_texture));
            color_attachment.set_store_action(metal::MTLStoreAction::MultisampleResolve);
        } else {
            color_attachment.set_texture(Some(intermediate_texture));
            color_attachment.set_store_action(metal::MTLStoreAction::Store);
        }

        let command_encoder = command_buffer.new_render_command_encoder(render_pass_descriptor);
        command_encoder
            .set_render_pipeline_state(self.shared.deferred_pipelines.paths_rasterization());
        command_encoder.set_vertex_buffer(
            PathRasterizationInputIndex::Vertices as u64,
            Some(&vertex_instance_bindings.buffer),
            vertex_instance_bindings.offset as u64,
        );
        command_encoder.set_vertex_bytes(
            PathRasterizationInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );
        command_encoder.set_fragment_buffer(
            PathRasterizationInputIndex::Vertices as u64,
            Some(&vertex_instance_bindings.buffer),
            vertex_instance_bindings.offset as u64,
        );
        command_encoder.draw_primitives(
            metal::MTLPrimitiveType::Triangle,
            0,
            vertices.len() as u64,
        );

        command_encoder.end_encoding();
        Ok(true)
    }

    fn draw_shadows(
        &self,
        shadows: Range<usize>,
        instance_bindings: &InstanceBindings,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        if shadows.is_empty() {
            return;
        }

        command_encoder.set_render_pipeline_state(self.shared.deferred_pipelines.shadows());
        command_encoder.set_vertex_buffer(
            ShadowInputIndex::Vertices as u64,
            Some(&self.shared.unit_vertices),
            0,
        );
        command_encoder.set_vertex_buffer(
            ShadowInputIndex::Shadows as u64,
            Some(&instance_bindings.shadows.buffer),
            instance_bindings.shadows.offset as u64,
        );
        command_encoder.set_fragment_buffer(
            ShadowInputIndex::Shadows as u64,
            Some(&instance_bindings.shadows.buffer),
            instance_bindings.shadows.offset as u64,
        );
        command_encoder.set_vertex_bytes(
            ShadowInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );

        command_encoder.draw_primitives_instanced_base_instance(
            metal::MTLPrimitiveType::Triangle,
            0,
            6,
            shadows.len() as u64,
            shadows.start as u64,
        );
    }

    fn draw_quads(
        &self,
        quads: &[Quad],
        range: Range<usize>,
        instance_bindings: &InstanceBindings,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        if range.is_empty() {
            return;
        }
        let pipelines = &self.shared.pipelines;
        self.bind_quads(&instance_bindings.quads, viewport_size, command_encoder);
        #[cfg(test)]
        if self.full_quads_only {
            return draw_bound_quads(&pipelines.quads, range, command_encoder);
        }
        for run in QuadRuns::new(quads, range, self.plain_run_fold_area()) {
            let pipeline = if run.plain {
                &pipelines.plain_quads
            } else {
                &pipelines.quads
            };
            draw_bound_quads(pipeline, run.range, command_encoder);
        }
    }

    fn plain_run_fold_area(&self) -> f32 {
        #[cfg(test)]
        return self.plain_run_fold_area;
        #[cfg(not(test))]
        return PLAIN_RUN_FOLD_AREA;
    }

    fn clear_quad_pipeline(&self) -> &metal::RenderPipelineState {
        #[cfg(test)]
        if self.full_quads_only {
            return &self.shared.pipelines.quads;
        }
        &self.shared.pipelines.plain_quads
    }

    fn draw_quad_instances(
        &self,
        pipeline: &metal::RenderPipelineState,
        binding: &InstanceBinding,
        quads: Range<usize>,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        if quads.is_empty() {
            return;
        }
        self.bind_quads(binding, viewport_size, command_encoder);
        draw_bound_quads(pipeline, quads, command_encoder);
    }

    fn bind_quads(
        &self,
        binding: &InstanceBinding,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        command_encoder.set_vertex_buffer(
            QuadInputIndex::Vertices as u64,
            Some(&self.shared.unit_vertices),
            0,
        );
        command_encoder.set_vertex_buffer(
            QuadInputIndex::Quads as u64,
            Some(&binding.buffer),
            binding.offset as u64,
        );
        command_encoder.set_fragment_buffer(
            QuadInputIndex::Quads as u64,
            Some(&binding.buffer),
            binding.offset as u64,
        );
        command_encoder.set_vertex_bytes(
            QuadInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );
    }

    fn draw_paths_from_intermediate(
        &self,
        paths: &[Path<ScaledPixels>],
        intermediate: &PathIntermediate,
        writer: &mut InstanceBufferWriter,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) -> Result<()> {
        let Some(first_path) = paths.first() else {
            return Ok(());
        };
        let intermediate_texture = &intermediate.texture;

        command_encoder.set_render_pipeline_state(self.shared.deferred_pipelines.path_sprites());
        command_encoder.set_vertex_buffer(
            SpriteInputIndex::Vertices as u64,
            Some(&self.shared.unit_vertices),
            0,
        );
        command_encoder.set_vertex_bytes(
            SpriteInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );

        command_encoder.set_fragment_texture(
            SpriteInputIndex::AtlasTexture as u64,
            Some(intermediate_texture),
        );

        // When copying paths from the intermediate texture to the drawable,
        // each pixel must only be copied once, in case of transparent paths.
        //
        // If all paths have the same draw order, then their bounds are all
        // disjoint, so we can copy each path's bounds individually. If this
        // batch combines different draw orders, we perform a single copy
        // for a minimal spanning rect.
        let sprites;
        if paths.last().unwrap().order == first_path.order {
            sprites = paths
                .iter()
                .map(|path| PathSprite {
                    bounds: path.clipped_bounds(),
                })
                .collect();
        } else {
            let mut bounds = first_path.clipped_bounds();
            for path in paths.iter().skip(1) {
                bounds = bounds.union(&path.clipped_bounds());
            }
            sprites = vec![PathSprite { bounds }];
        }

        let sprite_instance_bindings = writer.write(&sprites)?;
        command_encoder.set_vertex_buffer(
            SpriteInputIndex::Sprites as u64,
            Some(&sprite_instance_bindings.buffer),
            sprite_instance_bindings.offset as u64,
        );

        command_encoder.draw_primitives_instanced(
            metal::MTLPrimitiveType::Triangle,
            0,
            6,
            sprites.len() as u64,
        );
        Ok(())
    }

    fn draw_underlines(
        &self,
        underlines: Range<usize>,
        instance_bindings: &InstanceBindings,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        if underlines.is_empty() {
            return;
        }

        command_encoder.set_render_pipeline_state(self.shared.deferred_pipelines.underlines());
        command_encoder.set_vertex_buffer(
            UnderlineInputIndex::Vertices as u64,
            Some(&self.shared.unit_vertices),
            0,
        );
        command_encoder.set_vertex_buffer(
            UnderlineInputIndex::Underlines as u64,
            Some(&instance_bindings.underlines.buffer),
            instance_bindings.underlines.offset as u64,
        );
        command_encoder.set_fragment_buffer(
            UnderlineInputIndex::Underlines as u64,
            Some(&instance_bindings.underlines.buffer),
            instance_bindings.underlines.offset as u64,
        );
        command_encoder.set_vertex_bytes(
            UnderlineInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );

        command_encoder.draw_primitives_instanced_base_instance(
            metal::MTLPrimitiveType::Triangle,
            0,
            6,
            underlines.len() as u64,
            underlines.start as u64,
        );
    }

    fn draw_monochrome_sprites(
        &self,
        texture_id: AtlasTextureId,
        sprites: Range<usize>,
        instance_bindings: &InstanceBindings,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        if sprites.is_empty() {
            return;
        }

        let Some(texture) = self.shared.sprite_atlas.metal_texture(texture_id) else {
            return;
        };
        let texture_size = size(
            DevicePixels(texture.width() as i32),
            DevicePixels(texture.height() as i32),
        );
        command_encoder.set_render_pipeline_state(&self.shared.pipelines.monochrome_sprites);
        command_encoder.set_vertex_buffer(
            SpriteInputIndex::Vertices as u64,
            Some(&self.shared.unit_vertices),
            0,
        );
        command_encoder.set_vertex_buffer(
            SpriteInputIndex::Sprites as u64,
            Some(&instance_bindings.monochrome_sprites.buffer),
            instance_bindings.monochrome_sprites.offset as u64,
        );
        command_encoder.set_vertex_bytes(
            SpriteInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );
        command_encoder.set_vertex_bytes(
            SpriteInputIndex::AtlasTextureSize as u64,
            mem::size_of_val(&texture_size) as u64,
            &texture_size as *const Size<DevicePixels> as *const _,
        );
        command_encoder.set_fragment_buffer(
            SpriteInputIndex::Sprites as u64,
            Some(&instance_bindings.monochrome_sprites.buffer),
            instance_bindings.monochrome_sprites.offset as u64,
        );
        command_encoder.set_fragment_texture(SpriteInputIndex::AtlasTexture as u64, Some(&texture));

        command_encoder.draw_primitives_instanced_base_instance(
            metal::MTLPrimitiveType::Triangle,
            0,
            6,
            sprites.len() as u64,
            sprites.start as u64,
        );
    }

    fn draw_polychrome_sprites(
        &self,
        texture_id: AtlasTextureId,
        sprites: Range<usize>,
        instance_bindings: &InstanceBindings,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        self.draw_polychrome_instances(
            texture_id,
            sprites,
            &instance_bindings.polychrome_sprites,
            viewport_size,
            command_encoder,
        );
    }

    fn draw_polychrome_instances(
        &self,
        texture_id: AtlasTextureId,
        sprites: Range<usize>,
        binding: &InstanceBinding,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        if sprites.is_empty() {
            return;
        }

        let Some(texture) = self.shared.sprite_atlas.metal_texture(texture_id) else {
            return;
        };
        let texture_size = size(
            DevicePixels(texture.width() as i32),
            DevicePixels(texture.height() as i32),
        );
        command_encoder.set_render_pipeline_state(&self.shared.pipelines.polychrome_sprites);
        command_encoder.set_vertex_buffer(
            SpriteInputIndex::Vertices as u64,
            Some(&self.shared.unit_vertices),
            0,
        );
        command_encoder.set_vertex_buffer(
            SpriteInputIndex::Sprites as u64,
            Some(&binding.buffer),
            binding.offset as u64,
        );
        command_encoder.set_vertex_bytes(
            SpriteInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );
        command_encoder.set_vertex_bytes(
            SpriteInputIndex::AtlasTextureSize as u64,
            mem::size_of_val(&texture_size) as u64,
            &texture_size as *const Size<DevicePixels> as *const _,
        );
        command_encoder.set_fragment_buffer(
            SpriteInputIndex::Sprites as u64,
            Some(&binding.buffer),
            binding.offset as u64,
        );
        command_encoder.set_fragment_texture(SpriteInputIndex::AtlasTexture as u64, Some(&texture));

        command_encoder.draw_primitives_instanced_base_instance(
            metal::MTLPrimitiveType::Triangle,
            0,
            6,
            sprites.len() as u64,
            sprites.start as u64,
        );
    }

    fn draw_surfaces(
        &mut self,
        surfaces: &[PaintSurface],
        first_surface: usize,
        instance_bindings: &InstanceBindings,
        viewport_size: Size<DevicePixels>,
        command_encoder: &metal::RenderCommandEncoderRef,
    ) {
        if surfaces.is_empty() {
            return;
        }

        command_encoder.set_render_pipeline_state(self.shared.deferred_pipelines.surfaces());
        command_encoder.set_vertex_buffer(
            SurfaceInputIndex::Vertices as u64,
            Some(&self.shared.unit_vertices),
            0,
        );
        command_encoder.set_vertex_buffer(
            SurfaceInputIndex::Surfaces as u64,
            Some(&instance_bindings.surfaces.buffer),
            instance_bindings.surfaces.offset as u64,
        );
        command_encoder.set_fragment_buffer(
            SurfaceInputIndex::Surfaces as u64,
            Some(&instance_bindings.surfaces.buffer),
            instance_bindings.surfaces.offset as u64,
        );
        command_encoder.set_vertex_bytes(
            SurfaceInputIndex::ViewportSize as u64,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );

        for (index, surface) in surfaces.iter().enumerate() {
            let texture_size = size(
                DevicePixels::from(surface.image_buffer.get_width() as i32),
                DevicePixels::from(surface.image_buffer.get_height() as i32),
            );

            assert_eq!(
                surface.image_buffer.get_pixel_format(),
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            );

            let y_texture = self
                .shared
                .core_video_texture_cache
                .create_texture_from_image(
                    surface.image_buffer.as_concrete_TypeRef(),
                    None,
                    MTLPixelFormat::R8Unorm,
                    surface.image_buffer.get_width_of_plane(0),
                    surface.image_buffer.get_height_of_plane(0),
                    0,
                )
                .unwrap();
            let cb_cr_texture = self
                .shared
                .core_video_texture_cache
                .create_texture_from_image(
                    surface.image_buffer.as_concrete_TypeRef(),
                    None,
                    MTLPixelFormat::RG8Unorm,
                    surface.image_buffer.get_width_of_plane(1),
                    surface.image_buffer.get_height_of_plane(1),
                    1,
                )
                .unwrap();

            command_encoder.set_vertex_bytes(
                SurfaceInputIndex::TextureSize as u64,
                mem::size_of_val(&texture_size) as u64,
                &texture_size as *const Size<DevicePixels> as *const _,
            );
            // let y_texture = y_texture.get_texture().unwrap().
            command_encoder.set_fragment_texture(SurfaceInputIndex::YTexture as u64, unsafe {
                let texture = CVMetalTextureGetTexture(y_texture.as_concrete_TypeRef());
                Some(metal::TextureRef::from_ptr(texture as *mut _))
            });
            command_encoder.set_fragment_texture(SurfaceInputIndex::CbCrTexture as u64, unsafe {
                let texture = CVMetalTextureGetTexture(cb_cr_texture.as_concrete_TypeRef());
                Some(metal::TextureRef::from_ptr(texture as *mut _))
            });

            command_encoder.draw_primitives_instanced_base_instance(
                metal::MTLPrimitiveType::Triangle,
                0,
                6,
                1,
                (first_surface + index) as u64,
            );
        }
    }
}

/// Offscreen effect groups: each is drawn into a texture of its own, run through its filters,
/// and composited into the target with its opacity, masks and clip path.
impl MetalRenderer {
    fn acquire_texture(&mut self, width: u32, height: u32) -> metal::Texture {
        if let Some(texture) = self.texture_pool.take(width, height) {
            return texture;
        }
        let descriptor = metal::TextureDescriptor::new();
        descriptor.set_width(width as u64);
        descriptor.set_height(height as u64);
        descriptor.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
        descriptor.set_storage_mode(metal::MTLStorageMode::Private);
        descriptor
            .set_usage(metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead);
        self.device.new_texture(&descriptor)
    }

    fn release_texture(&mut self, texture: metal::Texture) {
        let (width, height) = (texture.width() as u32, texture.height() as u32);
        self.texture_pool.put(texture, width, height);
    }

    fn group_path_intermediate(&mut self, width: u32, height: u32) -> PathIntermediate {
        const MAX_CACHED_SIZES: usize = 6;
        if let Some(intermediate) = self.group_path_intermediates.get(&(width, height)) {
            return intermediate.clone();
        }
        if self.group_path_intermediates.len() >= MAX_CACHED_SIZES {
            self.group_path_intermediates.clear();
        }
        let intermediate = make_path_intermediate(
            &self.device,
            width,
            height,
            PATH_SAMPLE_COUNT,
            self.shared.is_apple_gpu,
        );
        self.group_path_intermediates
            .insert((width, height), intermediate.clone());
        intermediate
    }

    /// Draws a quad over the whole target with a pipeline that has no vertex input of its own.
    fn run_pass(
        &self,
        command_buffer: &metal::CommandBufferRef,
        target: &metal::TextureRef,
        pipeline: &metal::RenderPipelineState,
        bind: impl FnOnce(&metal::RenderCommandEncoderRef),
    ) {
        let viewport_size = size(
            DevicePixels(target.width() as i32),
            DevicePixels(target.height() as i32),
        );
        let encoder = new_command_encoder_for_texture(
            command_buffer,
            target,
            viewport_size,
            Some(metal::MTLClearColor::new(0., 0., 0., 0.)),
        );
        encoder.set_render_pipeline_state(pipeline);
        encoder.set_vertex_buffer(0, Some(&self.shared.unit_vertices), 0);
        bind(encoder);
        encoder.draw_primitives(metal::MTLPrimitiveType::Triangle, 0, 6);
        encoder.end_encoding();
    }

    /// Scales `source` to the size of `target`.
    fn resample_pass(
        &self,
        command_buffer: &metal::CommandBufferRef,
        source: &metal::TextureRef,
        target: &metal::TextureRef,
    ) {
        let target_size = [target.width() as f32, target.height() as f32];
        self.run_pass(
            command_buffer,
            target,
            &self.shared.effect_pipelines.resample,
            |encoder| {
                encoder.set_fragment_bytes(
                    0,
                    mem::size_of_val(&target_size) as u64,
                    target_size.as_ptr() as *const _,
                );
                encoder.set_fragment_texture(0, Some(source));
            },
        );
    }

    fn copy_pass(
        &self,
        command_buffer: &metal::CommandBufferRef,
        source: &metal::TextureRef,
        target: &metal::TextureRef,
    ) {
        self.resample_pass(command_buffer, source, target);
    }

    fn color_filter_pass(
        &mut self,
        input: metal::Texture,
        matrices: &[gpui::ColorMatrix],
        command_buffer: &metal::CommandBufferRef,
    ) -> metal::Texture {
        let mut values: Vec<[f32; 4]> = Vec::with_capacity(matrices.len() * 5);
        for matrix in matrices {
            for row in &matrix.rows {
                values.push([row[0], row[1], row[2], row[3]]);
            }
            values.push([
                matrix.rows[0][4],
                matrix.rows[1][4],
                matrix.rows[2][4],
                matrix.rows[3][4],
            ]);
        }
        let count = matrices.len() as u32;
        let output = self.acquire_texture(input.width() as u32, input.height() as u32);
        self.run_pass(
            command_buffer,
            &output,
            self.shared.deferred_pipelines.filter_color(),
            |encoder| {
                encoder.set_fragment_bytes(
                    0,
                    mem::size_of::<u32>() as u64,
                    &count as *const u32 as *const _,
                );
                encoder.set_fragment_bytes(
                    1,
                    (values.len() * mem::size_of::<[f32; 4]>()) as u64,
                    values.as_ptr() as *const _,
                );
                encoder.set_fragment_texture(0, Some(&input));
            },
        );
        self.release_texture(input);
        output
    }

    fn blur_pass(
        &self,
        command_buffer: &metal::CommandBufferRef,
        source: &metal::TextureRef,
        target: &metal::TextureRef,
        vertical: bool,
        sigma: f32,
        edge: Option<[f32; 2]>,
    ) {
        let step = if vertical {
            [0., 1. / source.height() as f32]
        } else {
            [1. / source.width() as f32, 0.]
        };
        let params = BlurParams {
            step,
            sigma,
            radius: (sigma * 3.).ceil().max(1.) as i32,
            clamp_to_edge: edge.is_some() as u32,
            pad: 0,
            valid: edge.unwrap_or([1., 1.]),
        };
        self.run_pass(
            command_buffer,
            target,
            self.shared.deferred_pipelines.blur(),
            |encoder| {
                encoder.set_fragment_bytes(
                    0,
                    mem::size_of::<BlurParams>() as u64,
                    &params as *const BlurParams as *const _,
                );
                encoder.set_fragment_texture(0, Some(source));
            },
        );
    }

    /// A Gaussian blur of the texture in a new texture of the same size, by `sigma` along x and
    /// along y. Large blurs run on a reduced copy, which is how they stay affordable. With `edge`,
    /// the pixels at the end of the image repeat instead of reading transparency past them; it is
    /// the part of the texture that holds the image, in uv units.
    fn blur_texture(
        &mut self,
        input: &metal::Texture,
        sigma: [f32; 2],
        edge: Option<[f32; 2]>,
        command_buffer: &metal::CommandBufferRef,
    ) -> metal::Texture {
        const MAX_SIGMA_IN_PASS: f32 = 6.;
        let mut sizes = vec![(input.width() as u32, input.height() as u32)];
        let mut scale = [1.; 2];
        while sizes.len() < 4
            && (sigma[0] / scale[0] > MAX_SIGMA_IN_PASS || sigma[1] / scale[1] > MAX_SIGMA_IN_PASS)
        {
            let (width, height) = *sizes.last().expect("sizes starts with one entry");
            let halve = [
                sigma[0] / scale[0] > MAX_SIGMA_IN_PASS,
                sigma[1] / scale[1] > MAX_SIGMA_IN_PASS,
            ];
            sizes.push((
                if halve[0] {
                    width.div_ceil(2).max(1)
                } else {
                    width
                },
                if halve[1] {
                    height.div_ceil(2).max(1)
                } else {
                    height
                },
            ));
            for axis in 0..2 {
                if halve[axis] {
                    scale[axis] *= 2.;
                }
            }
        }

        let mut working: Option<metal::Texture> = None;
        for &(width, height) in &sizes[1..] {
            let next = self.acquire_texture(width, height);
            self.resample_pass(command_buffer, working.as_ref().unwrap_or(input), &next);
            if let Some(previous) = working.replace(next) {
                self.release_texture(previous);
            }
        }

        let (width, height) = *sizes.last().expect("sizes starts with one entry");
        let sigma = [sigma[0] / scale[0], sigma[1] / scale[1]];
        // An axis with no blur is passed over: the weights of a zero deviation are not a number.
        let mut result = working.take();
        for (vertical, sigma) in [(false, sigma[0]), (true, sigma[1])] {
            if sigma <= 0. {
                continue;
            }
            let blurred = self.acquire_texture(width, height);
            self.blur_pass(
                command_buffer,
                result.as_ref().unwrap_or(input),
                &blurred,
                vertical,
                sigma,
                edge,
            );
            if let Some(previous) = result.replace(blurred) {
                self.release_texture(previous);
            }
        }
        let mut result = result.expect("a blur has a deviation along some axis");

        for &(width, height) in sizes[..sizes.len() - 1].iter().rev() {
            let next = self.acquire_texture(width, height);
            self.resample_pass(command_buffer, &result, &next);
            self.release_texture(mem::replace(&mut result, next));
        }
        result
    }

    /// Runs the filters in order, each reading the last one's output.
    fn apply_filters(
        &mut self,
        mut texture: metal::Texture,
        filters: &[ResolvedFilter],
        edge: Option<[f32; 2]>,
        command_buffer: &metal::CommandBufferRef,
    ) -> metal::Texture {
        let mut index = 0;
        while index < filters.len() {
            match filters[index] {
                ResolvedFilter::Color(_) => {
                    let mut matrices = Vec::new();
                    while let Some(ResolvedFilter::Color(matrix)) = filters.get(index) {
                        if matrices.len() == MAX_MATRICES_PER_PASS {
                            break;
                        }
                        matrices.push(*matrix);
                        index += 1;
                    }
                    texture = self.color_filter_pass(texture, &matrices, command_buffer);
                }
                ResolvedFilter::Blur { x, y } => {
                    index += 1;
                    if x > 0. || y > 0. {
                        let blurred = self.blur_texture(&texture, [x, y], edge, command_buffer);
                        self.release_texture(mem::replace(&mut texture, blurred));
                    }
                }
                ResolvedFilter::DropShadow {
                    dx,
                    dy,
                    sigma,
                    color,
                } => {
                    index += 1;
                    let blurred = (sigma > 0.)
                        .then(|| self.blur_texture(&texture, [sigma, sigma], edge, command_buffer));
                    let rgba = gpui::Rgba::from(color);
                    let params = DropShadowParams {
                        offset: [dx, dy],
                        pad: [0.; 2],
                        color: [rgba.r * rgba.a, rgba.g * rgba.a, rgba.b * rgba.a, rgba.a],
                    };
                    let output =
                        self.acquire_texture(texture.width() as u32, texture.height() as u32);
                    self.run_pass(
                        command_buffer,
                        &output,
                        self.shared.deferred_pipelines.drop_shadow(),
                        |encoder| {
                            encoder.set_fragment_bytes(
                                0,
                                mem::size_of::<DropShadowParams>() as u64,
                                &params as *const DropShadowParams as *const _,
                            );
                            encoder.set_fragment_texture(0, Some(&texture));
                            encoder.set_fragment_texture(
                                1,
                                Some(blurred.as_ref().unwrap_or(&texture)),
                            );
                        },
                    );
                    if let Some(blurred) = blurred {
                        self.release_texture(blurred);
                    }
                    self.release_texture(mem::replace(&mut texture, output));
                }
            }
        }
        texture
    }

    /// Draws the layers of a mask, bottom first, into one texture that holds the mask in its alpha.
    /// When every layer is plain (alpha, adding) they all go into the one texture; otherwise each
    /// goes into a texture of its own and a pass combines it with the mask so far.
    fn render_mask(
        &mut self,
        layers: &[MaskLayer],
        texture_size: Size<DevicePixels>,
        command_buffer: &metal::CommandBufferRef,
        writer: &mut InstanceBufferWriter,
    ) -> Result<metal::Texture> {
        if mask_is_plain(layers) {
            return self.render_mask_layers(layers, texture_size, command_buffer, writer);
        }

        let mut mask: Option<metal::Texture> = None;
        for layer in layers {
            let drawn = self.render_mask_layers(
                slice::from_ref(layer),
                texture_size,
                command_buffer,
                writer,
            )?;
            mask = Some(match mask {
                // An alpha layer on the bottom is the mask so far as it is.
                None if !layer.is_luminance() => drawn,
                below => self.combine_mask_layer(drawn, below, layer, command_buffer),
            });
        }
        Ok(mask.expect("a mask with a layer that is not plain has a layer"))
    }

    /// Draws `layers` over each other into a new texture.
    fn render_mask_layers(
        &mut self,
        layers: &[MaskLayer],
        texture_size: Size<DevicePixels>,
        command_buffer: &metal::CommandBufferRef,
        writer: &mut InstanceBufferWriter,
    ) -> Result<metal::Texture> {
        let texture =
            self.acquire_texture(texture_size.width.0 as u32, texture_size.height.0 as u32);
        let mut bindings = Vec::with_capacity(layers.len());
        for layer in layers {
            bindings.push((writer.write(&layer.quads)?, writer.write(&layer.sprites)?));
        }
        let encoder = new_command_encoder_for_texture(
            command_buffer,
            &texture,
            texture_size,
            Some(metal::MTLClearColor::new(0., 0., 0., 0.)),
        );
        let previous_depth = self.group_depth.replace(1);
        for (layer, (quads, sprites)) in layers.iter().zip(&bindings) {
            self.draw_quad_instances(
                &self.shared.pipelines.quads,
                quads,
                0..layer.quads.len(),
                texture_size,
                encoder,
            );
            let mut start = 0;
            while start < layer.sprites.len() {
                let texture_id = layer.sprites[start].tile.texture_id;
                let run = layer.sprites[start..]
                    .iter()
                    .take_while(|sprite| sprite.tile.texture_id == texture_id)
                    .count();
                self.draw_polychrome_instances(
                    texture_id,
                    start..start + run,
                    sprites,
                    texture_size,
                    encoder,
                );
                start += run;
            }
        }
        self.group_depth.set(previous_depth);
        encoder.end_encoding();
        Ok(texture)
    }

    /// Combines a drawn layer with the mask below it into a new texture, and gives both textures
    /// back. With nothing below, the layer is what is read in its own mode.
    fn combine_mask_layer(
        &mut self,
        layer_texture: metal::Texture,
        below: Option<metal::Texture>,
        layer: &MaskLayer,
        command_buffer: &metal::CommandBufferRef,
    ) -> metal::Texture {
        let output =
            self.acquire_texture(layer_texture.width() as u32, layer_texture.height() as u32);
        let params = MaskCombineParams {
            luminance: layer.is_luminance() as u32,
            operator: match (&below, layer.composite) {
                (None, _) | (_, MaskComposite::Add) => 0,
                (_, MaskComposite::Subtract) => 1,
                (_, MaskComposite::Intersect) => 2,
                (_, MaskComposite::Exclude) => 3,
            },
            has_below: below.is_some() as u32,
            pad: 0,
        };
        self.run_pass(
            command_buffer,
            &output,
            self.shared.deferred_pipelines.mask_combine(),
            |encoder| {
                encoder.set_fragment_bytes(
                    0,
                    mem::size_of::<MaskCombineParams>() as u64,
                    &params as *const MaskCombineParams as *const _,
                );
                encoder.set_fragment_texture(0, Some(&layer_texture));
                encoder.set_fragment_texture(1, Some(below.as_deref().unwrap_or(&layer_texture)));
            },
        );
        self.release_texture(layer_texture);
        if let Some(below) = below {
            self.release_texture(below);
        }
        output
    }

    /// The composite parameters for drawing `dest` of the target from a source texture whose first
    /// texel lands at `source_origin`.
    #[allow(clippy::too_many_arguments)]
    fn composite_params(
        group: &EffectGroup,
        dest: &Bounds<ScaledPixels>,
        source_origin: [f32; 2],
        source_size: [f32; 2],
        mask_a_size: Option<[f32; 2]>,
        mask_b_size: Option<[f32; 2]>,
        clip_to_reference: bool,
    ) -> (CompositeParams, Option<Vec<[f32; 2]>>) {
        let effect = &group.effect;
        let origin = group.bounds.origin;
        let mut params = CompositeParams {
            dest: rect_array(dest),
            source: [
                source_origin[0],
                source_origin[1],
                1. / source_size[0],
                1. / source_size[1],
            ],
            content_mask: rect_array(&group.content_mask.bounds),
            content_radii: radii_array(&group.content_mask.corner_radii),
            content_radii_y: radii_array(&group.content_mask.corner_radii_y),
            group: [origin.x.0, origin.y.0, 0., 0.],
            misc: [
                effect.opacity,
                0.,
                mask_a_size.is_some() as u32 as f32,
                mask_b_size.is_some() as u32 as f32,
            ],
            ..CompositeParams::default()
        };
        if let Some(size) = mask_a_size {
            params.mask_a = [origin.x.0, origin.y.0, 1. / size[0], 1. / size[1]];
        }
        if let Some(size) = mask_b_size {
            params.mask_b = [origin.x.0, origin.y.0, 1. / size[0], 1. / size[1]];
        }
        if clip_to_reference {
            let radii = &effect.reference_radii;
            params.reference_radii = radii_array(&radii.x);
            params.reference_radii_y = radii_array(&radii.y);
            if effect.reference_transformation == TransformationMatrix::unit() {
                params.reference = rect_array(&Bounds {
                    origin: effect.reference.origin + origin,
                    size: effect.reference.size,
                });
            } else {
                // The reference stays in the element's own space; the fragment maps its window
                // position back into it.
                let placed = effect
                    .reference_transformation
                    .moved_by([origin.x.0, origin.y.0]);
                let inverse = placed
                    .inverse()
                    .expect("draw_backdrop leaves a matrix that can't be inverted out");
                let [[a, b], [c, d]] = inverse.linear();
                let translation = inverse.translation();
                params.reference = rect_array(&effect.reference);
                params.reference_matrix = [a, b, c, d];
                if inverse.is_affine() {
                    params.reference_offset = [
                        translation[0],
                        translation[1],
                        (placed.rows[0][0] * placed.rows[1][1]
                            - placed.rows[0][1] * placed.rows[1][0])
                            .abs()
                            .sqrt(),
                        1.,
                    ];
                } else {
                    // A homography: the fragment divides by the third row's W, and the pixel
                    // scale follows from the determinant of the inverse there.
                    params.reference_offset = [translation[0], translation[1], 0., 2.];
                    params.reference_row = [
                        inverse.rows[2][0],
                        inverse.rows[2][1],
                        inverse.rows[2][2],
                        inverse.determinant().abs(),
                    ];
                }
            }
        }

        let mut polygon = None;
        match &effect.clip_path {
            None => {}
            Some(ResolvedClipPath::RoundedRect {
                bounds,
                corner_radii,
            }) => {
                params.group[2] = 1.;
                params.clip_a = rect_array(bounds);
                params.clip_radii = radii_array(&corner_radii.x);
                params.clip_radii_y = radii_array(&corner_radii.y);
            }
            Some(ResolvedClipPath::Ellipse { center, radii }) => {
                params.group[2] = 2.;
                params.clip_a = [
                    center.x,
                    center.y,
                    radii.width.max(1e-3),
                    radii.height.max(1e-3),
                ];
            }
            Some(ResolvedClipPath::Polygon { contours, even_odd }) => {
                let mut points: Vec<[f32; 2]> = Vec::new();
                for contour in contours {
                    if !points.is_empty() {
                        points.push(POLYGON_CONTOUR_BREAK);
                    }
                    points.extend(contour.iter().map(|point| [point.x, point.y]));
                }
                params.group[2] = 3.;
                params.group[3] = points.len() as f32;
                params.misc[1] = *even_odd as u32 as f32;
                polygon = Some(points);
            }
        }
        (params, polygon)
    }

    /// Draws `source` into the part of the target that `encoder` is drawing into, blended as
    /// `pipeline` says.
    #[allow(clippy::too_many_arguments)]
    fn encode_composite(
        &self,
        pipeline: &metal::RenderPipelineStateRef,
        encoder: &metal::RenderCommandEncoderRef,
        viewport_size: Size<DevicePixels>,
        params: &CompositeParams,
        polygon: Option<&InstanceBinding>,
        source: &metal::TextureRef,
        mask_a: Option<&metal::TextureRef>,
        mask_b: Option<&metal::TextureRef>,
    ) {
        encoder.set_render_pipeline_state(pipeline);
        encoder.set_vertex_buffer(0, Some(&self.shared.unit_vertices), 0);
        let params_size = mem::size_of::<CompositeParams>() as u64;
        let params_pointer = params as *const CompositeParams as *const _;
        encoder.set_vertex_bytes(1, params_size, params_pointer);
        encoder.set_vertex_bytes(
            2,
            mem::size_of_val(&viewport_size) as u64,
            &viewport_size as *const Size<DevicePixels> as *const _,
        );
        encoder.set_fragment_bytes(1, params_size, params_pointer);
        match polygon {
            Some(binding) => {
                encoder.set_fragment_buffer(3, Some(&binding.buffer), binding.offset as u64)
            }
            None => encoder.set_fragment_buffer(3, Some(&self.shared.unit_vertices), 0),
        }
        encoder.set_fragment_texture(0, Some(source));
        encoder.set_fragment_texture(1, Some(mask_a.unwrap_or(source)));
        encoder.set_fragment_texture(2, Some(mask_b.unwrap_or(source)));
        encoder.draw_primitives(metal::MTLPrimitiveType::Triangle, 0, 6);
    }

    /// Replaces the part of the target the filtered backdrop `source` covers with it.
    #[allow(clippy::too_many_arguments)]
    fn draw_backdrop_composite(
        &self,
        command_buffer: &metal::CommandBufferRef,
        target: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
        params: &CompositeParams,
        polygon: Option<&InstanceBinding>,
        source: &metal::TextureRef,
        mask_a: Option<&metal::TextureRef>,
        mask_b: Option<&metal::TextureRef>,
    ) {
        let encoder = new_command_encoder_for_texture(command_buffer, target, viewport_size, None);
        self.encode_composite(
            self.shared.deferred_pipelines.composite_backdrop(),
            encoder,
            viewport_size,
            params,
            polygon,
            source,
            mask_a,
            mask_b,
        );
        encoder.end_encoding();
    }

    /// Draws the textures of the groups from `groups.next` on that fit in
    /// `group_texture_budget` together (at least one): their content through their filters, and
    /// their masks. A group texture depends on nothing but its own scene, so it can be drawn ahead
    /// of the pass that composites it.
    fn prepare_groups(
        &mut self,
        scene: &Scene,
        groups: &mut GroupQueue,
        command_buffer: &metal::CommandBufferRef,
        writer: &mut InstanceBufferWriter,
    ) -> Result<()> {
        let first = groups.next;
        let mut bytes = 0;
        while groups.next < groups.end {
            let group = &scene.groups[groups.next];
            bytes += group_texture_bytes(group);
            if bytes > self.group_texture_budget && groups.next > first {
                break;
            }
            let prepared = self.prepare_group(group, command_buffer, writer)?;
            groups.prepared[groups.next] = Some(prepared);
            groups.next += 1;
        }
        Ok(())
    }

    fn prepare_group(
        &mut self,
        group: &EffectGroup,
        command_buffer: &metal::CommandBufferRef,
        writer: &mut InstanceBufferWriter,
    ) -> Result<PreparedGroup> {
        let effect = &group.effect;
        let (texture_width, texture_height) = group_texture_extent(group);
        let texture_size = size(
            DevicePixels(texture_width as i32),
            DevicePixels(texture_height as i32),
        );
        let transparent = metal::MTLClearColor::new(0., 0., 0., 0.);

        let content = self.acquire_texture(texture_width, texture_height);
        let path_intermediate = (!group.scene.paths.is_empty())
            .then(|| self.group_path_intermediate(texture_width, texture_height));
        self.encode_scene(
            &group.scene,
            OrderRange::ALL,
            command_buffer,
            &content,
            texture_size,
            Some(transparent),
            writer,
            path_intermediate,
            true,
        )?;
        let content = self.apply_filters(content, &effect.filters, None, command_buffer);

        let mask_a = match &effect.mask {
            Some(layers) => Some(self.render_mask(layers, texture_size, command_buffer, writer)?),
            None => None,
        };
        let mask_b = match &group.text_mask {
            Some(glyphs) => {
                let texture = self.acquire_texture(texture_width, texture_height);
                self.encode_scene(
                    glyphs,
                    OrderRange::ALL,
                    command_buffer,
                    &texture,
                    texture_size,
                    Some(transparent),
                    writer,
                    None,
                    true,
                )?;
                Some(texture)
            }
            None => None,
        };
        Ok(PreparedGroup {
            content,
            mask_a,
            mask_b,
            extent: [texture_width as f32, texture_height as f32],
        })
    }

    fn release_prepared(&mut self, prepared: PreparedGroup) {
        self.release_texture(prepared.content);
        if let Some(texture) = prepared.mask_a {
            self.release_texture(texture);
        }
        if let Some(texture) = prepared.mask_b {
            self.release_texture(texture);
        }
    }

    /// Draws a prepared group into the target that `encoder` is drawing into: its content with
    /// the group's opacity, masks and clip path.
    fn composite_group(
        &self,
        group: &EffectGroup,
        prepared: &PreparedGroup,
        writer: &mut InstanceBufferWriter,
        viewport_size: Size<DevicePixels>,
        encoder: &metal::RenderCommandEncoderRef,
    ) -> Result<()> {
        let dest = group.bounds.intersect(&group.content_mask.bounds);
        if dest.is_empty() {
            return Ok(());
        }
        let (params, polygon) = Self::composite_params(
            group,
            &dest,
            [group.bounds.origin.x.0, group.bounds.origin.y.0],
            prepared.extent,
            prepared.mask_a.as_ref().map(|_| prepared.extent),
            prepared.mask_b.as_ref().map(|_| prepared.extent),
            false,
        );
        let polygon = match polygon {
            Some(points) if !points.is_empty() => Some(writer.write(&points)?),
            _ => None,
        };
        self.encode_composite(
            self.shared.deferred_pipelines.composite(),
            encoder,
            viewport_size,
            &params,
            polygon.as_ref(),
            &prepared.content,
            prepared.mask_a.as_deref(),
            prepared.mask_b.as_deref(),
        );
        Ok(())
    }

    /// Filters the part of the target behind the group and puts it back in place of the target,
    /// clipped to the group's border box, before the group itself goes over it. The target is
    /// whatever has been painted into it so far, which makes the target the group's backdrop root.
    /// It replaces the target rather than going over it: a target that is not opaque (the layer
    /// above a native surface starts out transparent) would otherwise show its own unfiltered
    /// content through the translucent filtered copy.
    #[allow(clippy::too_many_arguments)]
    fn draw_backdrop(
        &mut self,
        group: &EffectGroup,
        prepared: &PreparedGroup,
        command_buffer: &metal::CommandBufferRef,
        writer: &mut InstanceBufferWriter,
        target: &metal::TextureRef,
        viewport_size: Size<DevicePixels>,
    ) -> Result<()> {
        if !target.usage().contains(metal::MTLTextureUsage::ShaderRead) {
            log::warn!("backdrop-filter skipped: the target can't be read back");
            return Ok(());
        }
        let effect = &group.effect;
        let origin = group.bounds.origin;
        let reference_window = effect.reference_window_bounds();
        let reference = Bounds {
            origin: reference_window.origin + origin,
            size: reference_window.size,
        };
        if effect.reference_transformation != TransformationMatrix::unit()
            && effect.reference_transformation.inverse().is_none()
        {
            // A matrix that flattens the plane leaves nothing of the box to show the backdrop in.
            return Ok(());
        }
        let viewport = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(
                ScaledPixels(viewport_size.width.0 as f32),
                ScaledPixels(viewport_size.height.0 as f32),
            ),
        );
        let region = reference
            .intersect(&group.content_mask.bounds)
            .intersect(&viewport);
        if region.is_empty() {
            return Ok(());
        }

        // The pixels to filter reach past the region by what the filters spread.
        let margin = filter_margin(&effect.backdrop_filters);
        let left = (region.origin.x.0 - margin.left).floor().max(0.);
        let top = (region.origin.y.0 - margin.top).floor().max(0.);
        let right = (region.bottom_right().x.0 + margin.right)
            .ceil()
            .min(viewport.size.width.0);
        let bottom = (region.bottom_right().y.0 + margin.bottom)
            .ceil()
            .min(viewport.size.height.0);
        let (copy_width, copy_height) = ((right - left) as u32, (bottom - top) as u32);
        if copy_width == 0 || copy_height == 0 {
            return Ok(());
        }

        // The copy lives in a texture of a size class so that a resizing backdrop reuses pooled
        // textures; what the copy doesn't cover is cleared, and the blur stops at the copy's edge.
        let texture_width = texture_size_class(copy_width);
        let texture_height = texture_size_class(copy_height);
        let backdrop = self.acquire_texture(texture_width, texture_height);
        if (texture_width, texture_height) != (copy_width, copy_height) {
            new_command_encoder_for_texture(
                command_buffer,
                &backdrop,
                size(
                    DevicePixels(texture_width as i32),
                    DevicePixels(texture_height as i32),
                ),
                Some(metal::MTLClearColor::new(0., 0., 0., 0.)),
            )
            .end_encoding();
        }
        count_encoder();
        let blit = command_buffer.new_blit_command_encoder();
        blit.copy_from_texture(
            target,
            0,
            0,
            metal::MTLOrigin {
                x: left as u64,
                y: top as u64,
                z: 0,
            },
            metal::MTLSize {
                width: copy_width as u64,
                height: copy_height as u64,
                depth: 1,
            },
            &backdrop,
            0,
            0,
            metal::MTLOrigin { x: 0, y: 0, z: 0 },
        );
        blit.end_encoding();
        let valid = [
            copy_width as f32 / texture_width as f32,
            copy_height as f32 / texture_height as f32,
        ];
        let filtered = self.apply_filters(
            backdrop,
            &effect.backdrop_filters,
            Some(valid),
            command_buffer,
        );

        let (params, polygon) = Self::composite_params(
            group,
            &region,
            [left, top],
            [texture_width as f32, texture_height as f32],
            prepared.mask_a.as_ref().map(|_| prepared.extent),
            prepared.mask_b.as_ref().map(|_| prepared.extent),
            true,
        );
        let polygon = match polygon {
            Some(points) if !points.is_empty() => Some(writer.write(&points)?),
            _ => None,
        };
        self.draw_backdrop_composite(
            command_buffer,
            target,
            viewport_size,
            &params,
            polygon.as_ref(),
            &filtered,
            prepared.mask_a.as_deref(),
            prepared.mask_b.as_deref(),
        );
        self.release_texture(filtered);
        Ok(())
    }
}

/// Idle textures that effect groups and their filters draw into again instead of making new ones.
/// A texture is dropped once it has not been used for `max_idle_frames` frames, and the pool never
/// holds more than `byte_budget`, oldest first, so a group that resizes through many sizes does
/// not pile up a texture per size.
struct TexturePool<T> {
    entries: Vec<PooledTexture<T>>,
    frame: u64,
    max_idle_frames: u64,
    byte_budget: u64,
}

struct PooledTexture<T> {
    texture: T,
    width: u32,
    height: u32,
    last_used: u64,
}

impl<T> PooledTexture<T> {
    fn bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * TEXTURE_BYTES_PER_PIXEL
    }
}

const TEXTURE_BYTES_PER_PIXEL: u64 = 4;

impl<T> Default for TexturePool<T> {
    fn default() -> Self {
        Self::new(POOL_MAX_IDLE_FRAMES, POOL_BYTE_BUDGET)
    }
}

impl<T> TexturePool<T> {
    fn new(max_idle_frames: u64, byte_budget: u64) -> Self {
        Self {
            entries: Vec::new(),
            frame: 0,
            max_idle_frames,
            byte_budget,
        }
    }

    fn bytes(&self) -> u64 {
        self.entries.iter().map(PooledTexture::bytes).sum()
    }

    /// A pooled texture of exactly this size, the one used most recently.
    fn take(&mut self, width: u32, height: u32) -> Option<T> {
        let index = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.width == width && entry.height == height)
            .max_by_key(|(_, entry)| entry.last_used)?
            .0;
        Some(self.entries.swap_remove(index).texture)
    }

    fn put(&mut self, texture: T, width: u32, height: u32) {
        self.entries.push(PooledTexture {
            texture,
            width,
            height,
            last_used: self.frame,
        });
    }

    /// Ends a frame: drops what has sat idle too long, then the least recently used until the
    /// pool fits its budget.
    fn end_frame(&mut self) {
        let frame = self.frame;
        let max_idle_frames = self.max_idle_frames;
        self.entries
            .retain(|entry| frame - entry.last_used <= max_idle_frames);
        let mut bytes = self.bytes();
        if bytes > self.byte_budget {
            self.entries
                .sort_by_key(|entry| std::cmp::Reverse(entry.last_used));
            while bytes > self.byte_budget {
                let evicted = self.entries.pop().expect("over budget means not empty");
                bytes -= evicted.bytes();
            }
        }
        self.frame += 1;
    }
}

/// A group whose textures are drawn and wait to be composited.
struct PreparedGroup {
    content: metal::Texture,
    mask_a: Option<metal::Texture>,
    mask_b: Option<metal::Texture>,
    /// The size of the textures, which a composite samples a part of.
    extent: [f32; 2],
}

/// The groups of a scene in paint order, from the ones prepared and not yet composited to the ones
/// not prepared yet.
struct GroupQueue {
    prepared: Vec<Option<PreparedGroup>>,
    /// The first group that is not prepared.
    next: usize,
    /// One past the last group of the queue: a scene drawn in a range of orders queues only the
    /// groups in it.
    end: usize,
}

impl GroupQueue {
    fn new(len: usize, queued: Range<usize>) -> Self {
        Self {
            prepared: (0..len).map(|_| None).collect(),
            next: queued.start,
            end: queued.end,
        }
    }

    fn is_waiting(&self, index: usize) -> bool {
        index >= self.next
    }

    fn take(&mut self, index: usize) -> PreparedGroup {
        self.prepared[index]
            .take()
            .expect("a group is prepared before it is composited, and composited once")
    }
}

/// The groups of `scene`, sorted by order, that `orders` holds.
fn group_indices(scene: &Scene, orders: OrderRange) -> Range<usize> {
    let start = scene
        .groups
        .partition_point(|group| group.order <= orders.after);
    let end = start + scene.groups[start..].partition_point(|group| group.order <= orders.through);
    start..end
}

/// Where paths are rasterized before being copied into a target of the same size.
#[derive(Clone)]
pub(crate) struct PathIntermediate {
    pub(crate) texture: metal::Texture,
    msaa: Option<metal::Texture>,
}

fn make_path_intermediate(
    device: &metal::DeviceRef,
    width: u32,
    height: u32,
    sample_count: u32,
    is_apple_gpu: bool,
) -> PathIntermediate {
    let texture_descriptor = metal::TextureDescriptor::new();
    texture_descriptor.set_width(width as u64);
    texture_descriptor.set_height(height as u64);
    texture_descriptor.set_pixel_format(metal::MTLPixelFormat::BGRA8Unorm);
    texture_descriptor.set_storage_mode(metal::MTLStorageMode::Private);
    texture_descriptor
        .set_usage(metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead);
    let texture = device.new_texture(&texture_descriptor);

    let msaa = (sample_count > 1).then(|| {
        // https://developer.apple.com/documentation/metal/choosing-a-resource-storage-mode-for-apple-gpus
        // Rendering MSAA textures are done in a single pass, so we can use memory-less storage on Apple Silicon
        let storage_mode = if is_apple_gpu {
            metal::MTLStorageMode::Memoryless
        } else {
            metal::MTLStorageMode::Private
        };

        let msaa_descriptor = texture_descriptor;
        msaa_descriptor.set_texture_type(metal::MTLTextureType::D2Multisample);
        msaa_descriptor.set_storage_mode(storage_mode);
        msaa_descriptor.set_sample_count(sample_count as _);
        device.new_texture(&msaa_descriptor)
    });
    PathIntermediate { texture, msaa }
}

/// The pipelines the first frame of a window needs: the quads, the glyphs and the images. One set
/// serves the window and the effect groups, whose blending is the same.
pub(crate) struct Pipelines {
    pub(crate) quads: metal::RenderPipelineState,
    plain_quads: metal::RenderPipelineState,
    monochrome_sprites: metal::RenderPipelineState,
    polychrome_sprites: metal::RenderPipelineState,
}

/// The pass that resamples an effect group's texture.
pub(crate) struct EffectPipelines {
    resample: metal::RenderPipelineState,
}

/// Builds the pipelines every window needs, each on a thread of its own: the driver compiles a
/// pipeline state on the thread that asks, so building them in series is the sum of their times
/// and building them together is the longest one. A build that fails panics with a message that
/// names its pipeline, on the calling thread.
pub(crate) fn build_eager_pipelines(
    device: &metal::DeviceRef,
    library: &metal::LibraryRef,
) -> (Pipelines, EffectPipelines) {
    let primitive = |label, vertex, fragment| {
        build_pipeline_state(
            device,
            library,
            label,
            vertex,
            fragment,
            MTLPixelFormat::BGRA8Unorm,
            metal::MTLBlendFactor::OneMinusSourceAlpha,
        )
    };
    let primitive = &primitive;
    std::thread::scope(|scope| {
        let quads = spawn_build(scope, "quads", move || {
            primitive("quads", "quad_vertex", "quad_fragment")
        });
        let plain_quads = spawn_build(scope, "plain_quads", move || {
            primitive("plain_quads", "quad_vertex", "plain_quad_fragment")
        });
        let monochrome_sprites = spawn_build(scope, "monochrome_sprites", move || {
            primitive(
                "monochrome_sprites",
                "monochrome_sprite_vertex",
                "monochrome_sprite_fragment",
            )
        });
        let polychrome_sprites = spawn_build(scope, "polychrome_sprites", move || {
            primitive(
                "polychrome_sprites",
                "polychrome_sprite_vertex",
                "polychrome_sprite_fragment",
            )
        });
        let resample = spawn_build(scope, "effect_resample", move || {
            build_effect_pipeline_state(
                device,
                library,
                "effect_resample",
                "fullscreen_vertex",
                "resample_fragment",
                MTLPixelFormat::BGRA8Unorm,
                Blend::Overwrite,
            )
        });
        (
            Pipelines {
                quads: quads.finish(),
                plain_quads: plain_quads.finish(),
                monochrome_sprites: monochrome_sprites.finish(),
                polychrome_sprites: polychrome_sprites.finish(),
            },
            EffectPipelines {
                resample: resample.finish(),
            },
        )
    })
}

/// A pipeline build started by [`spawn_build`].
enum Build<'scope, T> {
    Thread(std::thread::ScopedJoinHandle<'scope, T>),
    Done(T),
}

impl<T> Build<'_, T> {
    /// The built pipeline; a build that panicked on its thread panics here with its message.
    fn finish(self) -> T {
        match self {
            Build::Thread(handle) => handle
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
            Build::Done(built) => built,
        }
    }
}

/// Runs `build` on a thread named after the pipeline. A thread that cannot be made is not a
/// reason to lose the window: the pipeline is built here instead, which costs the time that the
/// thread would have saved. `build` is `Copy` so that it is still here to run if the thread
/// was not made.
fn spawn_build<'scope, 'env, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    pipeline: &str,
    build: impl FnOnce() -> T + Copy + Send + 'scope,
) -> Build<'scope, T> {
    match std::thread::Builder::new()
        .name(format!("gpui-pipeline-{pipeline}"))
        .spawn_scoped(scope, build)
    {
        Ok(handle) => Build::Thread(handle),
        Err(error) => {
            log::warn!(
                "could not start a thread to build the {pipeline} pipeline, building it here: {error}"
            );
            Build::Done(build())
        }
    }
}

/// The pipelines that a window draws with only when it has paths, shadows, underlines, surfaces
/// or effect groups, built when first asked for: a pipeline state costs the driver memory, and
/// the window's start the time to build it. [`DeferredPipelines::prewarm`] builds them on a
/// thread of its own as soon as the device state is made, so that the window and its first frame
/// are made meanwhile and the first use rarely waits. A frame that asks for one that is being
/// built waits for it, and nothing is built twice (each slot is a `OnceLock`).
pub(crate) struct DeferredPipelines {
    device: metal::Device,
    library: metal::Library,
    paths_rasterization: OnceLock<metal::RenderPipelineState>,
    path_sprites: OnceLock<metal::RenderPipelineState>,
    shadows: OnceLock<metal::RenderPipelineState>,
    underlines: OnceLock<metal::RenderPipelineState>,
    surfaces: OnceLock<metal::RenderPipelineState>,
    composite: OnceLock<metal::RenderPipelineState>,
    composite_backdrop: OnceLock<metal::RenderPipelineState>,
    filter_color: OnceLock<metal::RenderPipelineState>,
    blur: OnceLock<metal::RenderPipelineState>,
    drop_shadow: OnceLock<metal::RenderPipelineState>,
    mask_combine: OnceLock<metal::RenderPipelineState>,
}

impl DeferredPipelines {
    pub(crate) fn new(device: metal::Device, library: metal::Library) -> Self {
        Self {
            device,
            library,
            paths_rasterization: OnceLock::new(),
            path_sprites: OnceLock::new(),
            shadows: OnceLock::new(),
            underlines: OnceLock::new(),
            surfaces: OnceLock::new(),
            composite: OnceLock::new(),
            composite_backdrop: OnceLock::new(),
            filter_color: OnceLock::new(),
            blur: OnceLock::new(),
            drop_shadow: OnceLock::new(),
            mask_combine: OnceLock::new(),
        }
    }

    /// Starts [`Self::prewarm`] on a thread of its own, so that the window and its first frame are
    /// made while the pipelines they may need are built. A thread that cannot be made leaves
    /// each pipeline to be built by the frame that first needs it.
    pub(crate) fn start_prewarm(self: &Arc<Self>) {
        let pipelines = self.clone();
        let spawned = std::thread::Builder::new()
            .name("gpui-pipeline-prewarm".into())
            .spawn(move || pipelines.prewarm());
        if let Err(error) = spawned {
            log::warn!("could not start the pipeline prewarm thread: {error}");
        }
    }

    /// Builds every pipeline that is not built yet, all at once on scoped threads: a slot that is
    /// being built by a frame is waited for, not built again (each slot is a `OnceLock`).
    pub(crate) fn prewarm(&self) {
        std::thread::scope(|scope| {
            let this = self;
            let builds = [
                spawn_build(scope, "shadows", move || {
                    this.shadows();
                }),
                spawn_build(scope, "underlines", move || {
                    this.underlines();
                }),
                spawn_build(scope, "path_sprites", move || {
                    this.path_sprites();
                }),
                spawn_build(scope, "paths_rasterization", move || {
                    this.paths_rasterization();
                }),
                spawn_build(scope, "surfaces", move || {
                    this.surfaces();
                }),
                spawn_build(scope, "effect_composite", move || {
                    this.composite();
                }),
                spawn_build(scope, "effect_mask_combine", move || {
                    this.mask_combine();
                }),
                spawn_build(scope, "effect_filter_color", move || {
                    this.filter_color();
                }),
                spawn_build(scope, "effect_blur", move || {
                    this.blur();
                }),
                spawn_build(scope, "effect_drop_shadow", move || {
                    this.drop_shadow();
                }),
                spawn_build(scope, "effect_composite_backdrop", move || {
                    this.composite_backdrop();
                }),
            ];
            for build in builds {
                build.finish();
            }
        });
    }

    /// The names of the slots that are built, in the order of the fields.
    #[cfg(test)]
    fn built(&self) -> Vec<&'static str> {
        [
            (
                "paths_rasterization",
                self.paths_rasterization.get().is_some(),
            ),
            ("path_sprites", self.path_sprites.get().is_some()),
            ("shadows", self.shadows.get().is_some()),
            ("underlines", self.underlines.get().is_some()),
            ("surfaces", self.surfaces.get().is_some()),
            ("composite", self.composite.get().is_some()),
            (
                "composite_backdrop",
                self.composite_backdrop.get().is_some(),
            ),
            ("filter_color", self.filter_color.get().is_some()),
            ("blur", self.blur.get().is_some()),
            ("drop_shadow", self.drop_shadow.get().is_some()),
            ("mask_combine", self.mask_combine.get().is_some()),
        ]
        .into_iter()
        .filter_map(|(name, built)| built.then_some(name))
        .collect()
    }

    pub(crate) fn paths_rasterization(&self) -> &metal::RenderPipelineState {
        self.paths_rasterization.get_or_init(|| {
            build_path_rasterization_pipeline_state(
                &self.device,
                &self.library,
                "paths_rasterization",
                "path_rasterization_vertex",
                "path_rasterization_fragment",
                MTLPixelFormat::BGRA8Unorm,
                PATH_SAMPLE_COUNT,
            )
        })
    }

    pub(crate) fn path_sprites(&self) -> &metal::RenderPipelineState {
        self.path_sprites.get_or_init(|| {
            build_path_sprite_pipeline_state(
                &self.device,
                &self.library,
                "path_sprites",
                "path_sprite_vertex",
                "path_sprite_fragment",
                MTLPixelFormat::BGRA8Unorm,
                metal::MTLBlendFactor::OneMinusSourceAlpha,
            )
        })
    }

    fn primitive<'a>(
        &self,
        slot: &'a OnceLock<metal::RenderPipelineState>,
        label: &str,
        vertex: &str,
        fragment: &str,
    ) -> &'a metal::RenderPipelineState {
        slot.get_or_init(|| {
            build_pipeline_state(
                &self.device,
                &self.library,
                label,
                vertex,
                fragment,
                MTLPixelFormat::BGRA8Unorm,
                metal::MTLBlendFactor::OneMinusSourceAlpha,
            )
        })
    }

    pub(crate) fn shadows(&self) -> &metal::RenderPipelineState {
        self.primitive(&self.shadows, "shadows", "shadow_vertex", "shadow_fragment")
    }

    pub(crate) fn underlines(&self) -> &metal::RenderPipelineState {
        self.primitive(
            &self.underlines,
            "underlines",
            "underline_vertex",
            "underline_fragment",
        )
    }

    pub(crate) fn surfaces(&self) -> &metal::RenderPipelineState {
        self.primitive(
            &self.surfaces,
            "surfaces",
            "surface_vertex",
            "surface_fragment",
        )
    }

    fn effect<'a>(
        &self,
        slot: &'a OnceLock<metal::RenderPipelineState>,
        label: &str,
        vertex: &str,
        fragment: &str,
        blend: Blend,
    ) -> &'a metal::RenderPipelineState {
        slot.get_or_init(|| {
            build_effect_pipeline_state(
                &self.device,
                &self.library,
                label,
                vertex,
                fragment,
                MTLPixelFormat::BGRA8Unorm,
                blend,
            )
        })
    }

    /// A premultiplied source drawn over the target.
    pub(crate) fn composite(&self) -> &metal::RenderPipelineState {
        self.effect(
            &self.composite,
            "effect_composite",
            "composite_vertex",
            "composite_fragment",
            Blend::PremultipliedOver,
        )
    }

    /// A filtered backdrop takes the place of the target under it.
    pub(crate) fn composite_backdrop(&self) -> &metal::RenderPipelineState {
        self.effect(
            &self.composite_backdrop,
            "effect_composite_backdrop",
            "composite_vertex",
            "composite_backdrop_fragment",
            Blend::Replace,
        )
    }

    pub(crate) fn filter_color(&self) -> &metal::RenderPipelineState {
        self.effect(
            &self.filter_color,
            "effect_filter_color",
            "fullscreen_vertex",
            "filter_color_fragment",
            Blend::Overwrite,
        )
    }

    pub(crate) fn blur(&self) -> &metal::RenderPipelineState {
        self.effect(
            &self.blur,
            "effect_blur",
            "fullscreen_vertex",
            "blur_fragment",
            Blend::Overwrite,
        )
    }

    pub(crate) fn drop_shadow(&self) -> &metal::RenderPipelineState {
        self.effect(
            &self.drop_shadow,
            "effect_drop_shadow",
            "fullscreen_vertex",
            "drop_shadow_fragment",
            Blend::Overwrite,
        )
    }

    pub(crate) fn mask_combine(&self) -> &metal::RenderPipelineState {
        self.effect(
            &self.mask_combine,
            "effect_mask_combine",
            "fullscreen_vertex",
            "mask_combine_fragment",
            Blend::Overwrite,
        )
    }
}

/// How an effect pass writes into its target.
#[derive(Clone, Copy)]
enum Blend {
    Overwrite,
    /// `source + target * (1 - source.a)`, for a premultiplied source.
    PremultipliedOver,
    /// `source + target * (1 - share)`, `share` being the second output of the fragment function: a
    /// premultiplied source that has already been multiplied by the share of the target it replaces.
    Replace,
}

fn build_effect_pipeline_state(
    device: &metal::DeviceRef,
    library: &metal::LibraryRef,
    label: &str,
    vertex_fn_name: &str,
    fragment_fn_name: &str,
    pixel_format: metal::MTLPixelFormat,
    blend: Blend,
) -> metal::RenderPipelineState {
    let vertex_fn = library
        .get_function(vertex_fn_name, None)
        .unwrap_or_else(|error| {
            panic!("error locating vertex function {vertex_fn_name} for pipeline {label}: {error}")
        });
    let fragment_fn = library
        .get_function(fragment_fn_name, None)
        .unwrap_or_else(|error| {
            panic!(
                "error locating fragment function {fragment_fn_name} for pipeline {label}: {error}"
            )
        });

    let descriptor = metal::RenderPipelineDescriptor::new();
    descriptor.set_label(label);
    descriptor.set_vertex_function(Some(vertex_fn.as_ref()));
    descriptor.set_fragment_function(Some(fragment_fn.as_ref()));
    let color_attachment = descriptor.color_attachments().object_at(0).unwrap();
    color_attachment.set_pixel_format(pixel_format);
    let target_factor = match blend {
        Blend::Overwrite => None,
        Blend::PremultipliedOver => Some(metal::MTLBlendFactor::OneMinusSourceAlpha),
        Blend::Replace => Some(metal::MTLBlendFactor::OneMinusSource1Alpha),
    };
    if let Some(target_factor) = target_factor {
        color_attachment.set_blending_enabled(true);
        color_attachment.set_rgb_blend_operation(metal::MTLBlendOperation::Add);
        color_attachment.set_alpha_blend_operation(metal::MTLBlendOperation::Add);
        color_attachment.set_source_rgb_blend_factor(metal::MTLBlendFactor::One);
        color_attachment.set_source_alpha_blend_factor(metal::MTLBlendFactor::One);
        color_attachment.set_destination_rgb_blend_factor(target_factor);
        color_attachment.set_destination_alpha_blend_factor(target_factor);
    }

    device
        .new_render_pipeline_state(&descriptor)
        .unwrap_or_else(|error| panic!("could not create render pipeline state {label}: {error}"))
}

/// Mirrors `CompositeParams` in the shaders.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CompositeParams {
    dest: [f32; 4],
    source: [f32; 4],
    mask_a: [f32; 4],
    mask_b: [f32; 4],
    content_mask: [f32; 4],
    content_radii: [f32; 4],
    content_radii_y: [f32; 4],
    clip_a: [f32; 4],
    clip_radii: [f32; 4],
    clip_radii_y: [f32; 4],
    group: [f32; 4],
    misc: [f32; 4],
    reference: [f32; 4],
    reference_radii: [f32; 4],
    reference_radii_y: [f32; 4],
    reference_matrix: [f32; 4],
    reference_offset: [f32; 4],
    reference_row: [f32; 4],
}

/// Mirrors `BlurParams` in the shaders.
#[repr(C)]
struct BlurParams {
    step: [f32; 2],
    sigma: f32,
    radius: i32,
    clamp_to_edge: u32,
    pad: u32,
    valid: [f32; 2],
}

/// Mirrors `DropShadowParams` in the shaders.
#[repr(C)]
struct DropShadowParams {
    offset: [f32; 2],
    pad: [f32; 2],
    color: [f32; 4],
}

/// Mirrors `MaskCombineParams` in the shaders.
#[repr(C)]
struct MaskCombineParams {
    luminance: u32,
    operator: u32,
    has_below: u32,
    pad: u32,
}

/// How many colour matrices one filter pass applies; longer runs take several passes.
const MAX_MATRICES_PER_PASS: usize = 8;

/// The smallest step textures are sized in.
const TEXTURE_SIZE_STEP: u32 = 32;

/// A pooled texture goes after this many frames unused.
const POOL_MAX_IDLE_FRAMES: u64 = 30;

/// The most the pool holds between frames.
const POOL_BYTE_BUDGET: u64 = 128 << 20;

/// How many of a group's textures are drawn ahead of compositing them, in bytes. Past it the
/// target's encoder ends once more, to draw the next ones.
const GROUP_TEXTURE_BUDGET: u64 = 256 << 20;

/// Textures are sized in steps so that groups of nearly the same size share them, and a group that
/// resizes through many sizes does not leave a texture behind for each. The step is 1/16 of the
/// power of two above the extent, so a texture is at most 1/8 larger than what it holds, and never
/// below `TEXTURE_SIZE_STEP`.
fn texture_size_class(extent: u32) -> u32 {
    let extent = extent.max(1);
    let step = (extent.next_power_of_two() / 16).max(TEXTURE_SIZE_STEP);
    extent.next_multiple_of(step)
}

/// Whether every layer of a mask can be drawn into the one texture, with no pass to combine them.
fn mask_is_plain(layers: &[MaskLayer]) -> bool {
    layers
        .iter()
        .enumerate()
        .all(|(index, layer)| layer.is_plain(index == 0))
}

fn group_texture_extent(group: &EffectGroup) -> (u32, u32) {
    let width = group.bounds.size.width.0.ceil().clamp(1., MAX_GROUP_EXTENT) as u32;
    let height = group
        .bounds
        .size
        .height
        .0
        .ceil()
        .clamp(1., MAX_GROUP_EXTENT) as u32;
    (texture_size_class(width), texture_size_class(height))
}

/// What the textures a group holds while it is prepared take: its content, and a mask for each of
/// its masks. A mask that is not plain also has the layer it is drawing and the mask it combines
/// it with live at once.
fn group_texture_bytes(group: &EffectGroup) -> u64 {
    let (width, height) = group_texture_extent(group);
    let mask_textures = match &group.effect.mask {
        None => 0,
        Some(layers) if mask_is_plain(layers) => 1,
        Some(_) => 3,
    };
    let textures = 1 + mask_textures + u64::from(group.text_mask.is_some());
    u64::from(width) * u64::from(height) * 4 * textures
}

fn rect_array(bounds: &Bounds<ScaledPixels>) -> [f32; 4] {
    [
        bounds.origin.x.0,
        bounds.origin.y.0,
        bounds.size.width.0,
        bounds.size.height.0,
    ]
}

fn radii_array(radii: &gpui::Corners<ScaledPixels>) -> [f32; 4] {
    [
        radii.top_left.0,
        radii.top_right.0,
        radii.bottom_right.0,
        radii.bottom_left.0,
    ]
}

thread_local! {
    static ENCODERS_OPENED: Cell<u64> = const { Cell::new(0) };
}

fn count_encoder() {
    ENCODERS_OPENED.with(|count| count.set(count.get() + 1));
}

/// Render and blit encoders this thread has opened, for measuring how a scene is split into
/// passes. Read it before and after a frame.
pub fn encoders_opened() -> u64 {
    ENCODERS_OPENED.with(Cell::get)
}

fn new_command_encoder_for_texture<'a>(
    command_buffer: &'a metal::CommandBufferRef,
    texture: &'a metal::TextureRef,
    viewport_size: Size<DevicePixels>,
    clear_color: Option<metal::MTLClearColor>,
) -> &'a metal::RenderCommandEncoderRef {
    count_encoder();
    let render_pass_descriptor = metal::RenderPassDescriptor::new();
    let color_attachment = render_pass_descriptor
        .color_attachments()
        .object_at(0)
        .unwrap();
    color_attachment.set_texture(Some(texture));
    color_attachment.set_store_action(metal::MTLStoreAction::Store);
    if let Some(clear_color) = clear_color {
        color_attachment.set_load_action(metal::MTLLoadAction::Clear);
        color_attachment.set_clear_color(clear_color);
    } else {
        color_attachment.set_load_action(metal::MTLLoadAction::Load);
    }

    let command_encoder = command_buffer.new_render_command_encoder(render_pass_descriptor);
    command_encoder.set_viewport(metal::MTLViewport {
        originX: 0.0,
        originY: 0.0,
        width: i32::from(viewport_size.width) as f64,
        height: i32::from(viewport_size.height) as f64,
        znear: 0.0,
        zfar: 1.0,
    });
    command_encoder
}

#[cfg(any(test, feature = "test-support"))]
fn read_texture_to_image(texture: &metal::TextureRef) -> Result<RgbaImage> {
    let width = texture.width() as u32;
    let height = texture.height() as u32;
    let bytes_per_row = width as usize * 4;
    let mut pixels = vec![0u8; height as usize * bytes_per_row];

    let region = metal::MTLRegion {
        origin: metal::MTLOrigin { x: 0, y: 0, z: 0 },
        size: metal::MTLSize {
            width: width as u64,
            height: height as u64,
            depth: 1,
        },
    };
    texture.get_bytes(
        pixels.as_mut_ptr() as *mut std::ffi::c_void,
        bytes_per_row as u64,
        region,
        0,
    );

    // Convert BGRA to RGBA (swap B and R channels)
    for chunk in pixels.chunks_exact_mut(4) {
        chunk.swap(0, 2);
    }

    RgbaImage::from_raw(width, height, pixels).context("failed to create RgbaImage from pixel data")
}

/// A plain run between two full runs and clipped to less than this many device pixels squared is
/// drawn with the full pipeline, which merges the three into one draw: a grid of small cells that
/// alternate between plain and not would otherwise be a pipeline switch and a draw per cell, and
/// the light fragment saves too little on a small run to pay for that. The pixels are the same
/// either way.
const PLAIN_RUN_FOLD_AREA: f32 = 16_384.;

struct QuadRun {
    plain: bool,
    range: Range<usize>,
}

struct MaximalRuns<'a> {
    quads: &'a [Quad],
    next: usize,
    end: usize,
    /// Whether `quads[next]` is plain, when it was tested as the quad that ended the last run.
    next_is_plain: Option<bool>,
}

impl Iterator for MaximalRuns<'_> {
    type Item = QuadRun;

    fn next(&mut self) -> Option<QuadRun> {
        if self.next >= self.end {
            return None;
        }
        let start = self.next;
        let plain = self
            .next_is_plain
            .take()
            .unwrap_or_else(|| is_plain_quad(&self.quads[start]));
        let mut end = start + 1;
        while end < self.end {
            let is_plain = is_plain_quad(&self.quads[end]);
            if is_plain != plain {
                self.next_is_plain = Some(is_plain);
                break;
            }
            end += 1;
        }
        self.next = end;
        Some(QuadRun {
            plain,
            range: start..end,
        })
    }
}

/// Splits a range of quads into the runs that are drawn with one pipeline each, in paint order:
/// the maximal runs, except that a plain run between two full runs and under `fold_area` pixels
/// is folded into them. A plain run at either end of the range, or a large one, keeps the plain
/// pipeline.
struct QuadRuns<'a> {
    runs: MaximalRuns<'a>,
    /// A plain run that was looked at for folding and kept, to be returned next.
    kept: Option<QuadRun>,
    fold_area: f32,
}

impl<'a> QuadRuns<'a> {
    fn new(quads: &'a [Quad], range: Range<usize>, fold_area: f32) -> Self {
        Self {
            runs: MaximalRuns {
                quads,
                next: range.start,
                end: range.end,
                next_is_plain: None,
            },
            kept: None,
            fold_area,
        }
    }

    fn is_small(&self, range: &Range<usize>) -> bool {
        let mut area = 0.;
        for quad in &self.runs.quads[range.clone()] {
            area += clipped_area(quad);
            if area >= self.fold_area {
                return false;
            }
        }
        true
    }
}

impl Iterator for QuadRuns<'_> {
    type Item = QuadRun;

    fn next(&mut self) -> Option<QuadRun> {
        let mut run = self.kept.take().or_else(|| self.runs.next())?;
        if run.plain {
            return Some(run);
        }
        while let Some(plain) = self.runs.next() {
            if self.is_small(&plain.range) {
                if let Some(full) = self.runs.next() {
                    run.range.end = full.range.end;
                    continue;
                }
            }
            self.kept = Some(plain);
            break;
        }
        Some(run)
    }
}

fn clipped_area(quad: &Quad) -> f32 {
    let clipped = quad.bounds.intersect(&quad.content_mask.bounds);
    clipped.size.width.0 * clipped.size.height.0
}

// Only catches a change of size: whatever `quad_fragment` reads of a `Quad` has to be checked
// against `is_plain_quad` (and `plain_quad_fragment`) whenever it changes, a new field or a new
// meaning of an old one, and this number moved after.
const _: () = assert!(std::mem::size_of::<Quad>() == 536);

/// A quad `quad_fragment` draws as its solid background alone: no border, no rounded corner, no
/// background tile, a solid background, the unit transformation (which also leaves `local_clip`
/// unread) and a content mask without rounded corners (so its coverage is 1). Keep in step with
/// `plain_quad_fragment`.
fn is_plain_quad(quad: &Quad) -> bool {
    !quad.border_widths.any(|width| !width.is_zero())
        && quad.corner_radii.is_zero()
        && quad.corner_radii_y.is_zero()
        && quad.content_mask.corner_radii.is_zero()
        && quad.content_mask.corner_radii_y.is_zero()
        && quad.background_tile.width <= 0.0
        && quad.background.as_solid().is_some()
        && quad.transformation == TransformationMatrix::unit()
}

fn draw_bound_quads(
    pipeline: &metal::RenderPipelineState,
    quads: Range<usize>,
    command_encoder: &metal::RenderCommandEncoderRef,
) {
    command_encoder.set_render_pipeline_state(pipeline);
    command_encoder.draw_primitives_instanced_base_instance(
        metal::MTLPrimitiveType::Triangle,
        0,
        6,
        quads.len() as u64,
        quads.start as u64,
    );
}

fn build_pipeline_state(
    device: &metal::DeviceRef,
    library: &metal::LibraryRef,
    label: &str,
    vertex_fn_name: &str,
    fragment_fn_name: &str,
    pixel_format: metal::MTLPixelFormat,
    destination_alpha: metal::MTLBlendFactor,
) -> metal::RenderPipelineState {
    let vertex_fn = library
        .get_function(vertex_fn_name, None)
        .unwrap_or_else(|error| {
            panic!("error locating vertex function {vertex_fn_name} for pipeline {label}: {error}")
        });
    let fragment_fn = library
        .get_function(fragment_fn_name, None)
        .unwrap_or_else(|error| {
            panic!(
                "error locating fragment function {fragment_fn_name} for pipeline {label}: {error}"
            )
        });

    let descriptor = metal::RenderPipelineDescriptor::new();
    descriptor.set_label(label);
    descriptor.set_vertex_function(Some(vertex_fn.as_ref()));
    descriptor.set_fragment_function(Some(fragment_fn.as_ref()));
    let color_attachment = descriptor.color_attachments().object_at(0).unwrap();
    color_attachment.set_pixel_format(pixel_format);
    color_attachment.set_blending_enabled(true);
    color_attachment.set_rgb_blend_operation(metal::MTLBlendOperation::Add);
    color_attachment.set_alpha_blend_operation(metal::MTLBlendOperation::Add);
    color_attachment.set_source_rgb_blend_factor(metal::MTLBlendFactor::SourceAlpha);
    color_attachment.set_source_alpha_blend_factor(metal::MTLBlendFactor::One);
    color_attachment.set_destination_rgb_blend_factor(metal::MTLBlendFactor::OneMinusSourceAlpha);
    color_attachment.set_destination_alpha_blend_factor(destination_alpha);

    device
        .new_render_pipeline_state(&descriptor)
        .unwrap_or_else(|error| panic!("could not create render pipeline state {label}: {error}"))
}

fn build_path_sprite_pipeline_state(
    device: &metal::DeviceRef,
    library: &metal::LibraryRef,
    label: &str,
    vertex_fn_name: &str,
    fragment_fn_name: &str,
    pixel_format: metal::MTLPixelFormat,
    destination_alpha: metal::MTLBlendFactor,
) -> metal::RenderPipelineState {
    let vertex_fn = library
        .get_function(vertex_fn_name, None)
        .unwrap_or_else(|error| {
            panic!("error locating vertex function {vertex_fn_name} for pipeline {label}: {error}")
        });
    let fragment_fn = library
        .get_function(fragment_fn_name, None)
        .unwrap_or_else(|error| {
            panic!(
                "error locating fragment function {fragment_fn_name} for pipeline {label}: {error}"
            )
        });

    let descriptor = metal::RenderPipelineDescriptor::new();
    descriptor.set_label(label);
    descriptor.set_vertex_function(Some(vertex_fn.as_ref()));
    descriptor.set_fragment_function(Some(fragment_fn.as_ref()));
    let color_attachment = descriptor.color_attachments().object_at(0).unwrap();
    color_attachment.set_pixel_format(pixel_format);
    color_attachment.set_blending_enabled(true);
    color_attachment.set_rgb_blend_operation(metal::MTLBlendOperation::Add);
    color_attachment.set_alpha_blend_operation(metal::MTLBlendOperation::Add);
    color_attachment.set_source_rgb_blend_factor(metal::MTLBlendFactor::One);
    color_attachment.set_source_alpha_blend_factor(metal::MTLBlendFactor::One);
    color_attachment.set_destination_rgb_blend_factor(metal::MTLBlendFactor::OneMinusSourceAlpha);
    color_attachment.set_destination_alpha_blend_factor(destination_alpha);

    device
        .new_render_pipeline_state(&descriptor)
        .unwrap_or_else(|error| panic!("could not create render pipeline state {label}: {error}"))
}

fn build_path_rasterization_pipeline_state(
    device: &metal::DeviceRef,
    library: &metal::LibraryRef,
    label: &str,
    vertex_fn_name: &str,
    fragment_fn_name: &str,
    pixel_format: metal::MTLPixelFormat,
    path_sample_count: u32,
) -> metal::RenderPipelineState {
    let vertex_fn = library
        .get_function(vertex_fn_name, None)
        .unwrap_or_else(|error| {
            panic!("error locating vertex function {vertex_fn_name} for pipeline {label}: {error}")
        });
    let fragment_fn = library
        .get_function(fragment_fn_name, None)
        .unwrap_or_else(|error| {
            panic!(
                "error locating fragment function {fragment_fn_name} for pipeline {label}: {error}"
            )
        });

    let descriptor = metal::RenderPipelineDescriptor::new();
    descriptor.set_label(label);
    descriptor.set_vertex_function(Some(vertex_fn.as_ref()));
    descriptor.set_fragment_function(Some(fragment_fn.as_ref()));
    if path_sample_count > 1 {
        descriptor.set_raster_sample_count(path_sample_count as _);
        descriptor.set_alpha_to_coverage_enabled(false);
    }
    let color_attachment = descriptor.color_attachments().object_at(0).unwrap();
    color_attachment.set_pixel_format(pixel_format);
    color_attachment.set_blending_enabled(true);
    color_attachment.set_rgb_blend_operation(metal::MTLBlendOperation::Add);
    color_attachment.set_alpha_blend_operation(metal::MTLBlendOperation::Add);
    color_attachment.set_source_rgb_blend_factor(metal::MTLBlendFactor::One);
    color_attachment.set_source_alpha_blend_factor(metal::MTLBlendFactor::One);
    color_attachment.set_destination_rgb_blend_factor(metal::MTLBlendFactor::OneMinusSourceAlpha);
    color_attachment.set_destination_alpha_blend_factor(metal::MTLBlendFactor::OneMinusSourceAlpha);

    device
        .new_render_pipeline_state(&descriptor)
        .unwrap_or_else(|error| panic!("could not create render pipeline state {label}: {error}"))
}

/// The primitives of `items` that draw a pixel inside `scissor` (their drawn bounds under the content mask meet it), in
/// order, or `None` when there is no scissor and every one is drawn. A path batch is not culled.
fn culled<T: Clone>(
    items: &[T],
    scissor: Option<[u64; 4]>,
    drawn: impl Fn(&T) -> Bounds<ScaledPixels>,
    content_mask: impl Fn(&T) -> Bounds<ScaledPixels>,
) -> Option<Vec<T>> {
    culled_with(items, scissor, drawn, content_mask, |_, _| {})
}

/// [`culled`] with `edit` applied to each primitive kept, given its index in `items`.
fn culled_with<T: Clone>(
    items: &[T],
    scissor: Option<[u64; 4]>,
    drawn: impl Fn(&T) -> Bounds<ScaledPixels>,
    content_mask: impl Fn(&T) -> Bounds<ScaledPixels>,
    edit: impl Fn(usize, &mut T),
) -> Option<Vec<T>> {
    let [x, y, width, height] = scissor?;
    let (left, top) = (x as f32, y as f32);
    let (right, bottom) = (left + width as f32, top + height as f32);
    Some(
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                let (drawn, mask) = (drawn(item), content_mask(item));
                drawn.left().0.max(mask.left().0).max(left) < drawn.right().0.min(mask.right().0).min(right)
                    && drawn.top().0.max(mask.top().0).max(top) < drawn.bottom().0.min(mask.bottom().0).min(bottom)
            })
            .map(|(at, item)| {
                let mut item = item.clone();
                edit(at, &mut item);
                item
            })
            .collect(),
    )
}

#[derive(Clone)]
struct InstanceBinding {
    buffer: metal::Buffer,
    offset: usize,
}

#[derive(Clone)]
struct InstanceBindings {
    quads: InstanceBinding,
    shadows: InstanceBinding,
    underlines: InstanceBinding,
    monochrome_sprites: InstanceBinding,
    polychrome_sprites: InstanceBinding,
    surfaces: InstanceBinding,
}

/// A caret has no border: the background is all it draws.
fn hide_quad(quad: &mut Quad) {
    quad.background = Hsla::transparent_black().into();
}

fn write_instances(scene: &Scene, hidden_quads: &[usize], writer: &mut InstanceBufferWriter) -> Result<InstanceBindings> {
    Ok(InstanceBindings {
        quads: if hidden_quads.is_empty() {
            writer.write(&scene.quads)?
        } else {
            writer.write_iter(scene.quads.iter().enumerate().map(|(at, quad)| {
                let mut quad = *quad;
                if hidden_quads.binary_search(&at).is_ok() {
                    hide_quad(&mut quad);
                }
                quad
            }))?
        },
        shadows: writer.write(&scene.shadows)?,
        underlines: writer.write(&scene.underlines)?,
        monochrome_sprites: writer.write(&scene.monochrome_sprites)?,
        polychrome_sprites: writer.write(&scene.polychrome_sprites)?,
        surfaces: writer.write_iter(scene.surfaces.iter().map(|surface| SurfaceBounds {
            bounds: surface.bounds,
            content_mask: surface.content_mask,
            transformation: surface.transformation,
            local_clip: surface.local_clip,
        }))?,
    })
}

struct InstanceBufferWriter {
    device: metal::Device,
    pool: Arc<Mutex<InstanceBufferPool>>,
    unified_memory: bool,
    filled: Vec<(InstanceBuffer, usize)>,
    current: InstanceBuffer,
    offset: usize,
}

impl InstanceBufferWriter {
    fn new(
        device: &metal::Device,
        pool: &Arc<Mutex<InstanceBufferPool>>,
        unified_memory: bool,
    ) -> Self {
        let current = pool.lock().acquire(device, unified_memory);
        Self {
            device: device.clone(),
            pool: pool.clone(),
            unified_memory,
            filled: Vec::new(),
            current,
            offset: 0,
        }
    }

    fn allocate<T>(&mut self, count: usize) -> Result<(InstanceBinding, &mut [MaybeUninit<T>])> {
        let size = mem::size_of::<T>() * count;
        let mut offset = self.offset.next_multiple_of(INSTANCE_BUFFER_ALIGNMENT);
        if offset + size > self.current.size {
            self.grow(size)?;
            offset = 0;
        }
        self.offset = offset + size;

        let binding = InstanceBinding {
            buffer: self.current.metal_buffer.clone(),
            offset,
        };
        // Safety: the reservation lies within a buffer this frame owns
        // exclusively, and never overlaps one handed out earlier.
        let values = unsafe {
            let start = (self.current.metal_buffer.contents() as *mut u8).add(offset);
            slice::from_raw_parts_mut(start.cast::<MaybeUninit<T>>(), count)
        };
        Ok((binding, values))
    }

    fn write<T>(&mut self, values: &[T]) -> Result<InstanceBinding> {
        let (binding, destination) = self.allocate::<T>(values.len())?;
        unsafe {
            ptr::copy_nonoverlapping(
                values.as_ptr(),
                destination.as_mut_ptr().cast::<T>(),
                values.len(),
            );
        }
        Ok(binding)
    }

    fn write_iter<T>(
        &mut self,
        values: impl ExactSizeIterator<Item = T>,
    ) -> Result<InstanceBinding> {
        let (binding, destination) = self.allocate::<T>(values.len())?;
        for (slot, value) in destination.iter_mut().zip(values) {
            slot.write(value);
        }
        Ok(binding)
    }

    fn grow(&mut self, required: usize) -> Result<()> {
        let mut pool = self.pool.lock();
        let buffer_size = (pool.buffer_size * 2)
            .max(required.next_power_of_two())
            .min(MAX_INSTANCE_BUFFER_SIZE);
        anyhow::ensure!(
            buffer_size >= required,
            "instance buffer needs {required} bytes, above the maximum of {MAX_INSTANCE_BUFFER_SIZE}"
        );
        anyhow::ensure!(
            buffer_size > self.current.size,
            "frame instance data exceeds the {MAX_INSTANCE_BUFFER_SIZE}-byte maximum"
        );
        if buffer_size != pool.buffer_size {
            log::info!("increased instance buffer size to {buffer_size}");
            pool.reset(buffer_size);
        }
        let buffer = pool.acquire(&self.device, self.unified_memory);
        drop(pool);

        let filled = mem::replace(&mut self.current, buffer);
        self.filled.push((filled, self.offset));
        self.offset = 0;
        Ok(())
    }

    fn finish(self) -> InstanceBuffer {
        let Self {
            unified_memory,
            filled,
            current,
            offset,
            ..
        } = self;

        if !unified_memory {
            for (buffer, written) in &filled {
                if *written == 0 {
                    continue;
                }
                buffer.metal_buffer.did_modify_range(NSRange {
                    location: 0,
                    length: *written as NSUInteger,
                });
            }
            if offset > 0 {
                current.metal_buffer.did_modify_range(NSRange {
                    location: 0,
                    length: offset as NSUInteger,
                });
            }
        }

        // Metal retains encoded resources until the command buffer completes.
        // Only the final, largest buffer is worth keeping in the pool.
        drop(filled);
        current
    }
}

#[repr(C)]
enum ShadowInputIndex {
    Vertices = 0,
    Shadows = 1,
    ViewportSize = 2,
}

#[repr(C)]
enum QuadInputIndex {
    Vertices = 0,
    Quads = 1,
    ViewportSize = 2,
}

#[repr(C)]
enum UnderlineInputIndex {
    Vertices = 0,
    Underlines = 1,
    ViewportSize = 2,
}

#[repr(C)]
enum SpriteInputIndex {
    Vertices = 0,
    Sprites = 1,
    ViewportSize = 2,
    AtlasTextureSize = 3,
    AtlasTexture = 4,
}

#[repr(C)]
enum SurfaceInputIndex {
    Vertices = 0,
    Surfaces = 1,
    ViewportSize = 2,
    TextureSize = 3,
    YTexture = 4,
    CbCrTexture = 5,
}

#[repr(C)]
enum PathRasterizationInputIndex {
    Vertices = 0,
    ViewportSize = 1,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct PathSprite {
    pub bounds: Bounds<ScaledPixels>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct SurfaceBounds {
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: ContentMask<ScaledPixels>,
    pub transformation: gpui::TransformationMatrix,
    pub local_clip: ContentMask<ScaledPixels>,
}

#[cfg(any(test, feature = "test-support"))]
pub struct MetalHeadlessRenderer {
    renderer: MetalRenderer,
}

#[cfg(any(test, feature = "test-support"))]
impl MetalHeadlessRenderer {
    pub fn new() -> Self {
        let instance_buffer_pool = Arc::new(Mutex::new(InstanceBufferPool::default()));
        let renderer = MetalRenderer::new_headless(instance_buffer_pool);
        Self { renderer }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl gpui::PlatformHeadlessRenderer for MetalHeadlessRenderer {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<image::RgbaImage> {
        self.renderer.render_scene_to_image(scene, size)
    }

    fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> anyhow::Result<()> {
        self.renderer.render_scene(scene, size)
    }

    fn sprite_atlas(&self) -> Arc<dyn gpui::PlatformAtlas> {
        self.renderer.sprite_atlas().clone()
    }

    fn supports_effect_groups(&self) -> bool {
        true
    }
}

/// Debug only: with `GPUIX_RENDER_STATS` set, `draw` and `draw_orders` print the encoders they opened,
/// the time to get the drawable, to encode the frame and to commit and present it, and the bytes the
/// texture pool holds, one line per layer drawn.
pub fn render_stats_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("GPUIX_RENDER_STATS").is_some())
}

/// Debug only: when `GPUI_GPU_TIMES` names a file, appends one line per presented frame when the GPU
/// is done with it: the frame's kind (`gpui::frame_kind`), the drawable's size, the CPU time that
/// encoded and committed it, the GPU's busy time (`GPUEndTime - GPUStartTime`) and the GPU's start
/// time on the `mach_absolute_time` clock in seconds, which is what a phase timeline can be cut by.
fn log_gpu_time(
    command_buffer: &metal::CommandBufferRef,
    kind: &'static str,
    viewport_size: Size<DevicePixels>,
    encode_ms: f64,
    damage: &str,
) {
    use std::io::Write as _;
    use std::sync::OnceLock;

    static LOG: OnceLock<Option<std::sync::Mutex<std::fs::File>>> = OnceLock::new();
    let Some(log) = LOG
        .get_or_init(|| {
            let path = std::env::var_os("GPUI_GPU_TIMES")?;
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()?;
            Some(std::sync::Mutex::new(file))
        })
        .as_ref()
    else {
        return;
    };
    let damage = damage.to_owned();
    let handler = ConcreteBlock::new(move |finished: &metal::CommandBufferRef| {
        let gpu_start: f64 = unsafe { msg_send![finished, GPUStartTime] };
        let gpu_end: f64 = unsafe { msg_send![finished, GPUEndTime] };
        if let Ok(mut file) = log.lock() {
            writeln!(
                file,
                "{gpu_start:.6} {kind} {}x{} encode_ms={encode_ms:.3} gpu_ms={:.3} {damage}",
                viewport_size.width.0,
                viewport_size.height.0,
                (gpu_end - gpu_start) * 1e3,
            )
            .ok();
        }
    });
    let handler = handler.copy();
    command_buffer.add_completed_handler(&handler);
}

/// Debug only: when `GPUIX_PRESENT_LOG` names a file, appends the
/// `MTLDrawable.presentedTime` (seconds, CACurrentMediaTime clock) of every
/// frame that reaches the screen, one per line. Off unless the variable is set.
fn log_presented_time(drawable: &metal::MetalDrawableRef) {
    use std::io::Write as _;
    use std::sync::OnceLock;

    static LOG: OnceLock<Option<std::sync::Mutex<std::fs::File>>> = OnceLock::new();
    let Some(log) = LOG
        .get_or_init(|| {
            let path = std::env::var_os("GPUIX_PRESENT_LOG")?;
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()?;
            Some(std::sync::Mutex::new(file))
        })
        .as_ref()
    else {
        return;
    };
    let handler = ConcreteBlock::new(move |presented: *mut objc::runtime::Object| {
        let presented_time: f64 = unsafe { msg_send![presented, presentedTime] };
        if presented_time > 0.0 {
            if let Ok(mut file) = log.lock() {
                writeln!(file, "{presented_time:.6}").ok();
            }
        }
    });
    let handler = handler.copy();
    unsafe {
        let _: () = msg_send![drawable, addPresentedHandler: &*handler];
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InstanceBufferPool, MetalHeadlessRenderer, MetalRenderer, PLAIN_RUN_FOLD_AREA, QuadRuns,
    };
    use gpui::{
        Background, BackgroundBox, BackgroundBoxes, BackgroundImage, BackgroundLayer,
        BackgroundPosition, BackgroundRepeat, BackgroundSize, Bounds, ColorSpace, ContentMask,
        CornerRadii, Corners, DevicePixels, Edges, Gradient, GradientItem, GradientShape,
        GradientStop, GroupEffect, Hsla, LengthPercentage, LinearDirection,
        FrameDamage, PlatformHeadlessRenderer, Point, Quad, RadialShape, Size, RadialSize, RepeatStyle, ScaledPixels, Scene,
        StopPosition, point, px, size,
    };
    use gpui::{MaskComposite, MaskLayer, MaskMode};
    use image::RgbaImage;
    use parking_lot::Mutex;
    use std::sync::Arc;

    const SIZE: f32 = 40.;

    /// The picture of the last frame drawn, read from the drawable that was presented.
    fn presented_image(renderer: &MetalRenderer) -> RgbaImage {
        let (drawable, command_buffer) = renderer.last_presented.as_ref().expect("a frame was drawn");
        command_buffer.wait_until_completed();
        super::read_texture_to_image(drawable.texture()).expect("the texture reads back")
    }

    #[test]
    fn trimming_the_idle_drawables_leaves_the_presented_frame_as_it_was() {
        let mut renderer = MetalRenderer::new(Arc::new(Mutex::new(InstanceBufferPool::default())), false);
        renderer.update_drawable_size(size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)));
        let mut scene = Scene::default();
        scene.insert_primitive(quad(gpui::hsla(0., 1., 0.5, 1.), Edges::all(Hsla::default()), 0.));
        scene.finish();
        // Enough frames for the layer to have handed out its whole pool.
        for _ in 0..4 {
            renderer.draw(&scene);
        }
        let before = presented_image(&renderer);
        assert!(before.as_raw().iter().any(|byte| *byte != 0), "the frame has pixels");
        assert_eq!(before.get_pixel(20, 20).0, [255, 0, 0, 255], "the frame is the known color");

        renderer.trim_idle_drawables();
        assert_eq!(presented_image(&renderer).as_raw(), before.as_raw(), "the presented frame is untouched");
        let layer = renderer.layer().expect("a layer-backed renderer");
        assert_eq!(
            (layer.drawable_size().width, layer.drawable_size().height),
            (SIZE as f64, SIZE as f64),
            "the layer is put back to the window's size"
        );

        let drawn = renderer.drawn_frames();
        renderer.draw(&scene);
        assert_eq!(renderer.drawn_frames(), drawn + 1, "a frame after the trim gets a drawable");
        assert_eq!(presented_image(&renderer).as_raw(), before.as_raw());
    }

    fn render(scene: &mut Scene) -> image::RgbaImage {
        scene.finish();
        let mut renderer = MetalHeadlessRenderer::new();
        renderer
            .render_scene_to_image(
                scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render")
    }

    fn full_bounds() -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(SIZE), ScaledPixels(SIZE)),
        }
    }

    fn quad(
        background: impl Into<Background>,
        border_colors: Edges<Hsla>,
        border_width: f32,
    ) -> Quad {
        Quad {
            bounds: full_bounds(),
            content_mask: ContentMask {
                bounds: full_bounds(),
                corner_radii: Corners::default(),
                corner_radii_y: Corners::default(),
            },
            background: background.into(),
            border_colors,
            border_widths: Edges::all(ScaledPixels(border_width)),
            ..Quad::default()
        }
    }

    fn translucent(bounds: Bounds<ScaledPixels>, color: Hsla, radius: f32) -> Quad {
        Quad {
            bounds,
            content_mask: ContentMask {
                bounds: full_bounds(),
                corner_radii: Corners::default(),
                corner_radii_y: Corners::default(),
            },
            background: color.into(),
            corner_radii: Corners::all(ScaledPixels(radius)),
            ..Quad::default()
        }
    }

    fn area(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    fn damage(x: i32, y: i32, width: i32, height: i32) -> Option<FrameDamage> {
        Some(FrameDamage::rect(Bounds {
            origin: point(DevicePixels(x), DevicePixels(y)),
            size: size(DevicePixels(width), DevicePixels(height)),
        }))
    }

    fn scene_of(quads: &[Quad]) -> Scene {
        let mut scene = Scene::default();
        for quad in quads {
            scene.insert_primitive(*quad);
        }
        scene.finish();
        scene
    }

    /// A background and quads over it: the one that changes between the frames, translucent ones over and
    /// under it, and one that is only in some frames.
    fn frame(red_at: f32, green_alpha: f32, with_extra: bool) -> Scene {
        let mut quads = vec![
            translucent(full_bounds(), gpui::hsla(0.6, 0.5, 0.4, 1.), 0.),
            translucent(area(4., 4., 30., 30.), gpui::hsla(0.3, 1., 0.5, green_alpha), 6.),
            translucent(area(red_at, 10., 14., 14.), gpui::hsla(0., 1., 0.5, 0.7), 4.),
            translucent(area(20., 20., 18., 18.), gpui::hsla(0.8, 1., 0.5, 0.5), 0.),
        ];
        if with_extra {
            quads.push(translucent(area(8., 30., 12., 8.), gpui::hsla(0.1, 1., 0.5, 0.6), 2.));
        }
        scene_of(&quads)
    }

    #[test]
    fn frames_drawn_in_part_are_the_pictures_of_frames_drawn_whole() {
        let window = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        // What changes between a frame and the next, and the damage that says so.
        let frames: [(Scene, Option<FrameDamage>); 7] = [
            (frame(6., 0.5, false), None),
            // The red quad moves: where it was and where it is.
            (frame(12., 0.5, false), damage(5, 9, 24, 16)),
            // The green one fades, and what is under and over it is drawn again with it.
            (frame(12., 0.9, false), damage(3, 3, 32, 32)),
            // A quad comes in.
            (frame(12., 0.9, true), damage(7, 29, 14, 10)),
            // And goes out.
            (frame(12., 0.9, false), damage(7, 29, 14, 10)),
            // Nothing changed.
            (frame(12., 0.9, false), damage(0, 0, 0, 0)),
            // All of it.
            (frame(20., 0.2, true), None),
        ];
        for (index, (scene, damage)) in frames.iter().enumerate() {
            let drawn = partial.render_scene_partial_to_image(scene, damage.clone(), window).expect("the frame is drawn");
            let whole = MetalHeadlessRenderer::new()
                .render_scene_to_image(scene, window)
                .expect("the frame is drawn whole");
            assert!(drawn == whole, "frame {index} drawn in part ({damage:?}) is not the frame drawn whole");
        }
    }

    /// Sprites, a shadow and a rotated sprite around the damage, inside it, across its edge and far from it: what is
    /// drawn per scissor is the primitives that meet it, and the frame is the frame drawn whole.
    #[test]
    fn primitives_that_meet_a_damage_are_drawn_in_part_and_the_frame_is_the_frame_drawn_whole() {
        let window = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        let atlas = partial.sprite_atlas().clone();
        let tile = gpui::PlatformAtlas::get_or_insert_with(
            atlas.as_ref(),
            &gpui::AtlasKey::Svg(gpui::RenderSvgParams {
                path: "cull-ramp".into(),
                size: size(DevicePixels(8), DevicePixels(8)),
            }),
            &mut || {
                let bytes: Vec<u8> = (0..64u32).map(|texel| (texel * 4 + 3) as u8).collect();
                Ok(Some((size(DevicePixels(8), DevicePixels(8)), bytes.into())))
            },
        )
        .expect("the atlas takes the tile")
        .expect("the tile exists");
        let scene = |red_at: f32| {
            let mut scene = Scene::default();
            scene.insert_primitive(translucent(full_bounds(), gpui::hsla(0.6, 0.5, 0.4, 1.), 0.));
            let blurred = gpui::Shadow {
                bounds: area(6., 6., 8., 8.),
                ..shadow(3., CornerRadii::default())
            };
            scene.insert_primitive(blurred);
            scene.insert_primitive(translucent(area(red_at, 14., 10., 10.), gpui::hsla(0., 1., 0.5, 0.7), 3.));
            for at in [(2., 2.), (30., 3.), (30., 30.), (26., 26.), (14., 14.), (2., 30.)] {
                scene.insert_primitive(glyph_sprite(tile.clone(), at, gpui::TransformationMatrix::unit()));
            }
            scene.insert_primitive(glyph_sprite(tile.clone(), (16., 16.), rotation_around(45., (20., 20.))));
            scene.insert_primitive(translucent(area(20., 20., 14., 14.), gpui::hsla(0.8, 1., 0.5, 0.5), 0.));
            scene.finish();
            scene
        };
        partial.render_scene_partial_to_image(&scene(4.), None, window).expect("the first frame is drawn");
        let next = scene(14.);
        let drawn = partial
            .render_scene_partial_to_image(&next, damage(2, 12, 26, 14), window)
            .expect("the frame is drawn in part");
        let whole = partial.render_scene_partial_to_image(&next, None, window).expect("the frame is drawn whole");
        assert!(drawn == whole, "the frame drawn in part is not the frame drawn whole");
    }

    /// A quad the frame is told to hide is drawn transparent, in a frame drawn whole and in one drawn in part (whose
    /// quads are culled per scissor, by their index in the scene), and the scene is not changed.
    #[test]
    fn a_hidden_quad_is_the_frame_without_it() {
        let window = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        let backdrop = translucent(full_bounds(), gpui::hsla(0.6, 0.5, 0.4, 1.), 0.);
        let before = translucent(area(2., 2., 6., 6.), gpui::hsla(0.1, 1., 0.5, 1.), 0.);
        let caret = translucent(area(20., 10., 2., 16.), gpui::hsla(0., 0., 1., 1.), 0.);
        let with = scene_of(&[backdrop, before, caret]);
        let without = scene_of(&[backdrop, before]);
        let expected = MetalHeadlessRenderer::new().render_scene_to_image(&without, window).expect("the frame is drawn");
        let shown = MetalHeadlessRenderer::new().render_scene_to_image(&with, window).expect("the frame is drawn");
        assert!(shown != expected, "the caret shows when it is not hidden");

        let mut renderer = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        renderer.hidden_quads = vec![2];
        let whole = renderer.render_scene_partial_to_image(&with, None, window).expect("the frame is drawn whole");
        assert!(whole == expected, "the hidden quad is in the frame drawn whole");
        let in_part = renderer
            .render_scene_partial_to_image(&with, damage(18, 8, 8, 20), window)
            .expect("the frame is drawn in part");
        assert!(in_part == expected, "the hidden quad is in the frame drawn in part");
        renderer.hidden_quads.clear();
        let lit = renderer.render_scene_partial_to_image(&with, damage(18, 8, 8, 20), window).expect("the frame is drawn in part");
        assert!(lit == shown, "the quad is drawn again when it is not hidden");
    }

    #[test]
    fn a_damage_that_is_too_small_shows() {
        // The test of the test: a damage that leaves out what changed is not the frame drawn whole.
        let window = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        partial.render_scene_partial_to_image(&frame(6., 0.5, false), None, window).unwrap();
        let next = frame(12., 0.5, false);
        let drawn = partial.render_scene_partial_to_image(&next, damage(30, 30, 4, 4), window).unwrap();
        let whole = MetalHeadlessRenderer::new().render_scene_to_image(&next, window).unwrap();
        assert!(drawn != whole);
    }

    /// What is behind the rows of the list the shift tests scroll.
    #[derive(Clone, Copy)]
    enum Backdrop {
        /// A solid color: the same wherever the rows are, which is what a copy may keep.
        Solid,
        /// A gradient the rows scroll over: it does not move with them.
        Gradient,
    }

    /// The window of the shift tests, which a margin of the damage is small in.
    const LIST_WINDOW: f32 = 96.;

    fn masked(bounds: Bounds<ScaledPixels>, background: impl Into<Background>, mask: Bounds<ScaledPixels>) -> Quad {
        Quad {
            bounds,
            content_mask: ContentMask { bounds: mask, corner_radii: Corners::default(), corner_radii_y: Corners::default() },
            background: background.into(),
            ..Quad::default()
        }
    }

    /// A list of rows (8 apart, 6 tall, the color of a row is a function of its number) scrolled by `offset` inside `clip`,
    /// over the page and a backdrop, with a thumb in front when `thumb` has its top, and the row `recolor` of another color.
    fn list_frame(
        offset: i32,
        clip: Bounds<ScaledPixels>,
        backdrop: Backdrop,
        thumb: Option<f32>,
        recolor: Option<i32>,
    ) -> Scene {
        let page = area(0., 0., LIST_WINDOW, LIST_WINDOW);
        let mut quads = vec![masked(page, gpui::hsla(0.6, 0.2, 0.2, 1.), page)];
        quads.push(masked(
            clip,
            match backdrop {
                Backdrop::Solid => gpui::hsla(0.55, 0.3, 0.3, 1.).into(),
                Backdrop::Gradient => gpui::linear_gradient(
                    0.,
                    gpui::linear_color_stop(gpui::hsla(0.1, 0.9, 0.5, 1.), 0.),
                    gpui::linear_color_stop(gpui::hsla(0.7, 0.9, 0.5, 1.), 1.),
                ),
            },
            clip,
        ));
        for row in -6..14 {
            let hue = if recolor == Some(row) { 0.95 } else { row.rem_euclid(7) as f32 / 7. };
            let top = 16. + 8. * row as f32 + offset as f32;
            quads.push(masked(area(8., top, 68., 6.), gpui::hsla(hue, 0.8, 0.5, 1.), clip));
        }
        if let Some(top) = thumb {
            quads.push(masked(area(64., top, 2., 6.), gpui::hsla(0.15, 1., 0.5, 1.), page));
        }
        scene_of(&quads)
    }

    fn window() -> Size<DevicePixels> {
        size(DevicePixels(LIST_WINDOW as i32), DevicePixels(LIST_WINDOW as i32))
    }

    fn by(y: i32) -> Point<DevicePixels> {
        point(DevicePixels(0), DevicePixels(y))
    }

    /// x 12..72, y 16..80.
    fn list_clip() -> Bounds<ScaledPixels> {
        area(12., 16., 60., 64.)
    }

    /// Draws each frame through one renderer with its damage and asserts the picture is the frame drawn whole, and that
    /// a frame took the copy of the shift expected of it: or it proves nothing about the copy.
    fn assert_shifts_are_the_frames_drawn_whole(
        what: &str,
        frames: &[(Scene, Option<FrameDamage>, Option<Point<DevicePixels>>)],
    ) {
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        for (index, (scene, damage, expect)) in frames.iter().enumerate() {
            let drawn = partial.render_scene_partial_to_image(scene, damage.clone(), window()).expect("the frame is drawn");
            let whole = MetalHeadlessRenderer::new().render_scene_to_image(scene, window()).expect("the frame is drawn whole");
            assert!(drawn == whole, "{what}: frame {index} drawn with {damage:?} is not the frame drawn whole");
            assert_eq!(partial.partial.last_shift, *expect, "{what}: frame {index} {damage:?}");
        }
    }

    fn shift_damage(clip: Bounds<ScaledPixels>, by: Point<DevicePixels>, residual: &[Bounds<ScaledPixels>]) -> Option<FrameDamage> {
        let mut steps = gpui::DamageSteps::default();
        steps.shift(clip, by);
        for area in residual {
            steps.area(*area);
        }
        Some(steps.finish(window()))
    }

    #[test]
    fn rows_scrolled_over_a_solid_backdrop_are_copied_and_the_frame_is_drawn_whole() {
        let clip = list_clip();
        let step = |from: i32, to: i32| {
            let by = by(to - from);
            (list_frame(to, clip, Backdrop::Solid, None, None), shift_damage(clip, by, &[]), Some(by))
        };
        let frames = [
            (list_frame(0, clip, Backdrop::Solid, None, None), None, None),
            step(0, 6),
            step(6, 12),
            step(12, 4),
            step(4, -4),
            step(-4, -12),
            step(-12, 0),
        ];
        assert_shifts_are_the_frames_drawn_whole("solid backdrop", &frames);
    }

    #[test]
    fn a_thumb_in_front_of_the_rows_is_drawn_where_it_was_and_where_it_is() {
        let clip = list_clip();
        // The thumb is not a row: it does not move with them, and the copy puts its old pixels where the rows go.
        let thumb_of = |offset: i32| 30. + 0.5 * offset as f32;
        let step = |from: i32, to: i32| {
            let by = by(to - from);
            let (was, is) = (area(64., thumb_of(from), 2., 6.), area(64., thumb_of(to), 2., 6.));
            let moved = area(64., thumb_of(from) + (to - from) as f32, 2., 6.);
            (list_frame(to, clip, Backdrop::Solid, Some(thumb_of(to)), None), shift_damage(clip, by, &[was, is, moved]), Some(by))
        };
        let frames = [
            (list_frame(0, clip, Backdrop::Solid, Some(thumb_of(0)), None), None, None),
            step(0, 6),
            step(6, 12),
            step(12, 6),
            step(6, -2),
        ];
        assert_shifts_are_the_frames_drawn_whole("a thumb", &frames);
    }

    #[test]
    fn a_thumb_that_is_not_drawn_again_shows() {
        // The test of the test: the copy moves the thumb's old pixels with the rows.
        let clip = list_clip();
        let first = list_frame(0, clip, Backdrop::Solid, Some(30.), None);
        let next = list_frame(6, clip, Backdrop::Solid, Some(33.), None);
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        partial.render_scene_partial_to_image(&first, None, window()).unwrap();
        let drawn = partial.render_scene_partial_to_image(&next, shift_damage(clip, by(6), &[]), window()).unwrap();
        let whole = MetalHeadlessRenderer::new().render_scene_to_image(&next, window()).unwrap();
        assert!(drawn != whole);
    }

    #[test]
    fn a_backdrop_that_does_not_scroll_is_in_the_residual_or_it_shows() {
        let clip = list_clip();
        let first = list_frame(0, clip, Backdrop::Gradient, None, None);
        let next = list_frame(6, clip, Backdrop::Gradient, None, None);
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        partial.render_scene_partial_to_image(&first, None, window()).unwrap();
        let whole = MetalHeadlessRenderer::new().render_scene_to_image(&next, window()).unwrap();
        // The copy moves the gradient, which is not what is in the frame.
        let drawn = partial.render_scene_partial_to_image(&next, shift_damage(clip, by(6), &[]), window()).unwrap();
        assert!(drawn != whole, "the copy is not right under a backdrop that stays");
        // With the backdrop in the residual, all of the region is drawn and the ledger does not shift at all.
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        partial.render_scene_partial_to_image(&first, None, window()).unwrap();
        let damage = shift_damage(clip, by(6), &[clip]);
        assert_eq!(damage.as_ref().unwrap().shift, None);
        let drawn = partial.render_scene_partial_to_image(&next, damage, window()).unwrap();
        assert!(drawn == whole);
    }

    #[test]
    fn a_clip_with_fractional_edges_copies_only_the_pixels_it_covers_whole() {
        let clip = area(12.5, 16.5, 60., 64.);
        // The region is x 13..72, y 17..80; the pixels the clip covers in part are the ring around it, drawn with the
        // strip that scrolled in, in rectangles apart from each other.
        let region = Bounds { origin: point(DevicePixels(13), DevicePixels(17)), size: size(DevicePixels(59), DevicePixels(63)) };
        let rect = |x: i32, y: i32, right: i32, bottom: i32| Bounds {
            origin: point(DevicePixels(x), DevicePixels(y)),
            size: size(DevicePixels(right - x), DevicePixels(bottom - y)),
        };
        let step = |from: i32, to: i32| {
            let by = by(to - from);
            let moved = to - from;
            let (strip, ring, kept_top, kept_bottom) = if moved > 0 {
                (rect(12, 16, 73, 17 + moved), rect(12, 80, 73, 81), 17 + moved, 80)
            } else {
                (rect(12, 80 + moved, 73, 81), rect(12, 16, 73, 17), 17, 80 + moved)
            };
            let damage = FrameDamage::from_parts(
                Some(gpui::Shift { region, by }),
                &[strip, ring, rect(12, kept_top, 13, kept_bottom), rect(72, kept_top, 73, kept_bottom)],
            );
            (list_frame(to, clip, Backdrop::Solid, None, None), Some(damage), Some(by))
        };
        let frames = [(list_frame(0, clip, Backdrop::Solid, None, None), None, None), step(0, 6), step(6, 0), step(0, -6)];
        assert_shifts_are_the_frames_drawn_whole("a fractional clip", &frames);
    }

    #[test]
    fn a_ring_of_a_fractional_clip_that_is_not_drawn_shows() {
        // The test of the test: the copy leaves the pixels the clip covers in part as the picture before had them.
        let clip = area(12.5, 16.5, 60., 64.);
        let region = Bounds { origin: point(DevicePixels(13), DevicePixels(17)), size: size(DevicePixels(59), DevicePixels(63)) };
        let strip = Bounds { origin: point(DevicePixels(12), DevicePixels(16)), size: size(DevicePixels(61), DevicePixels(7)) };
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        partial.render_scene_partial_to_image(&list_frame(0, clip, Backdrop::Solid, None, None), None, window()).unwrap();
        let next = list_frame(6, clip, Backdrop::Solid, None, None);
        let damage = FrameDamage::from_parts(Some(gpui::Shift { region, by: by(6) }), &[strip]);
        let drawn = partial.render_scene_partial_to_image(&next, Some(damage), window()).unwrap();
        let whole = MetalHeadlessRenderer::new().render_scene_to_image(&next, window()).unwrap();
        assert!(drawn != whole);
    }

    #[test]
    fn two_shifts_before_one_presentation_are_one_copy() {
        let clip = list_clip();
        let mut steps = gpui::DamageSteps::default();
        steps.shift(clip, by(6)).shift(clip, by(2));
        let twice = Some(steps.finish(window()));
        let mut back = gpui::DamageSteps::default();
        back.shift(clip, by(6)).shift(clip, by(-4));
        let frames = [
            (list_frame(0, clip, Backdrop::Solid, None, None), None, None),
            // Two scrolls, one frame shown.
            (list_frame(8, clip, Backdrop::Solid, None, None), twice, Some(by(8))),
            (list_frame(10, clip, Backdrop::Solid, None, None), shift_damage(clip, by(2), &[]), Some(by(2))),
            // Down, then back up by less.
            (list_frame(12, clip, Backdrop::Solid, None, None), Some(back.finish(window())), Some(by(2))),
        ];
        assert_shifts_are_the_frames_drawn_whole("two shifts", &frames);
    }

    #[test]
    fn what_is_wrong_outside_the_region_between_two_shifts_is_drawn_where_it_is() {
        // The thumb is beside the rows' region: the copy does not move it, and its old pixels stay where they were.
        let clip = area(12., 16., 40., 64.);
        let (was, is) = (area(64., 30., 2., 6.), area(64., 40., 2., 6.));
        let mut steps = gpui::DamageSteps::default();
        steps.shift(clip, by(6)).area(was).area(is).shift(clip, by(6));
        let frames = [
            (list_frame(0, clip, Backdrop::Solid, Some(30.), None), None, None),
            (list_frame(12, clip, Backdrop::Solid, Some(40.), None), Some(steps.finish(window())), Some(by(12))),
        ];
        assert_shifts_are_the_frames_drawn_whole("an area outside the region between two shifts", &frames);
    }

    #[test]
    fn a_region_that_runs_past_the_target_is_not_copied_and_the_frame_is_the_one_drawn_whole() {
        // The region's last row is the target's 97th, which a window that rounds its size up has and a drawable does not.
        let clip = area(12., 16., 60., 81.);
        let region = Bounds { origin: point(DevicePixels(12), DevicePixels(16)), size: size(DevicePixels(60), DevicePixels(81)) };
        let strip = Bounds { origin: point(DevicePixels(12), DevicePixels(16)), size: size(DevicePixels(60), DevicePixels(6)) };
        let damage = FrameDamage::from_parts(Some(gpui::Shift { region, by: by(6) }), &[strip]);
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        partial.render_scene_partial_to_image(&list_frame(0, clip, Backdrop::Solid, None, None), None, window()).unwrap();
        let next = list_frame(6, clip, Backdrop::Solid, None, None);
        let drawn = partial.render_scene_partial_to_image(&next, Some(damage), window()).unwrap();
        let whole = MetalHeadlessRenderer::new().render_scene_to_image(&next, window()).unwrap();
        assert!(drawn == whole);
        assert_eq!(partial.partial.last_shift, None);
        assert_eq!(partial.partial.last_rects, 1);
    }

    #[test]
    fn a_shift_after_a_patch_moves_what_the_patch_wrote_wrong() {
        let clip = list_clip();
        // The patch recolors row 1 (y 24..30 at offset 0) and the list scrolls before the frame is shown, so
        // the row is at 30..36 when it is shown, and the copy of the old one there is wrong.
        let mut steps = gpui::DamageSteps::default();
        steps.area(area(12., 24., 60., 6.)).shift(clip, by(6));
        let frames = [
            (list_frame(0, clip, Backdrop::Solid, None, None), None, None),
            (list_frame(6, clip, Backdrop::Solid, None, Some(1)), Some(steps.finish(window())), Some(by(6))),
            // The patch back as a frame of its own, and then a shift.
            (list_frame(6, clip, Backdrop::Solid, None, None), damage(12, 30, 60, 8), None),
            (list_frame(0, clip, Backdrop::Solid, None, None), shift_damage(clip, by(-6), &[]), Some(by(-6))),
        ];
        assert_shifts_are_the_frames_drawn_whole("a patch then a shift", &frames);
    }

    #[test]
    fn a_shift_after_a_frame_that_was_not_drawn_through_the_target_draws_all_of_it() {
        // The target of a frame drawn whole is not the picture before: the copy has nothing to move.
        let clip = list_clip();
        let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
        partial.render_scene_partial_to_image(&list_frame(0, clip, Backdrop::Solid, None, None), None, window()).unwrap();
        let with_group = frame_with_group(Effect::Opacity, 6., true);
        assert!(!with_group.groups.is_empty());
        partial.render_scene_partial_to_image(&with_group, None, window()).unwrap();
        let next = list_frame(6, clip, Backdrop::Solid, None, None);
        let drawn = partial.render_scene_partial_to_image(&next, shift_damage(clip, by(6), &[]), window()).unwrap();
        let whole = MetalHeadlessRenderer::new().render_scene_to_image(&next, window()).unwrap();
        assert!(drawn == whole);
        assert_eq!(partial.partial.last_shift, None);
    }

    #[derive(Clone, Copy, Debug)]
    enum Effect {
        Opacity,
        Blur,
        BackdropBlur,
        DropShadow,
    }

    /// The frame of `frame` with an effect group of `effect` over the middle, when `with_group`.
    fn frame_with_group(effect: Effect, red_at: f32, with_group: bool) -> Scene {
        let mut scene = groups_scene();
        scene.insert_primitive(translucent(full_bounds(), gpui::hsla(0.6, 0.5, 0.4, 1.), 0.));
        scene.insert_primitive(translucent(area(red_at, 4., 12., 12.), gpui::hsla(0., 1., 0.5, 0.7), 3.));
        scene.insert_primitive(translucent(area(4., 26., 10., 10.), gpui::hsla(0.3, 1., 0.5, 0.8), 2.));
        if with_group {
            let region = area(12., 12., 20., 20.);
            let effect = match effect {
                Effect::Opacity => GroupEffect { opacity: 0.5, ..GroupEffect::default() },
                Effect::Blur => filtered(vec![gpui::FilterFunction::Blur(px(2.))]),
                Effect::BackdropBlur => GroupEffect {
                    backdrop_filters: vec![gpui::FilterFunction::Blur(px(3.)).resolve(1.)],
                    reference: region,
                    ..GroupEffect::default()
                },
                Effect::DropShadow => filtered(vec![gpui::FilterFunction::DropShadow {
                    offset: point(px(3.), px(3.)),
                    blur: px(2.),
                    color: gpui::black(),
                }]),
            };
            scene.start_group(effect, window_mask(), None);
            scene.insert_primitive(translucent(region, gpui::hsla(0.8, 1., 0.5, 0.9), 2.));
            scene.insert_primitive(translucent(area(20., 20., 10., 10.), gpui::hsla(0.1, 1., 0.5, 0.9), 0.));
            scene.end_group();
        }
        scene.finish();
        scene
    }

    /// Asserts that every frame drawn through `partial` with the damage a patch gives is the frame drawn whole.
    fn assert_parity(
        partial: &mut MetalRenderer,
        whole: &mut MetalRenderer,
        frames: &[(Scene, Option<FrameDamage>)],
        what: &str,
    ) {
        let window = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        for (index, (scene, damage)) in frames.iter().enumerate() {
            let drawn = partial.render_scene_partial_to_image(scene, damage.clone(), window).expect("the frame is drawn");
            let expected = whole.render_scene_to_image(scene, window).expect("the frame is drawn whole");
            assert!(drawn == expected, "{what}: frame {index} drawn with {damage:?} is not the frame drawn whole");
        }
    }

    #[test]
    fn a_patch_next_to_or_under_an_effect_group_is_the_frame_drawn_whole() {
        // The red quad (x 6..18 then 8..20, y 4..16) is under the group's top left, the green one (x 4..14, y 26..36)
        // beside it. A patch gives the damage of what it changed; the frame with a group is drawn whole anyway,
        // and the frames around it must not be drawn on a picture it left stale.
        for effect in [Effect::Opacity, Effect::Blur, Effect::BackdropBlur, Effect::DropShadow] {
            let mut partial = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
            let mut whole = MetalRenderer::new_headless(Arc::new(Mutex::new(InstanceBufferPool::default())));
            let frames = [
                (frame_with_group(effect, 6., false), None),
                // The group comes in over the quads, a rebuild the damage says nothing of that is tight.
                (frame_with_group(effect, 6., true), damage(10, 10, 24, 24)),
                // A patch under the group.
                (frame_with_group(effect, 8., true), damage(4, 2, 18, 16)),
                // And one beside it.
                (frame_with_group(effect, 8., true), damage(2, 24, 14, 14)),
                // The group goes, and the picture it left is not one a part can be drawn on.
                (frame_with_group(effect, 8., false), damage(10, 10, 24, 24)),
                // A patch of a frame without a group is drawn in part again.
                (frame_with_group(effect, 6., false), damage(4, 2, 18, 16)),
                (frame_with_group(effect, 6., false), damage(0, 0, 0, 0)),
            ];
            assert_parity(&mut partial, &mut whole, &frames, &format!("{effect:?}"));
        }
    }

    #[test]
    fn a_transparent_window_is_drawn_whole_and_not_on_a_target_that_is_black() {
        let transparent = || {
            MetalRenderer::new_internal(
                MetalRenderer::create_device(),
                None,
                false,
                Arc::new(Mutex::new(InstanceBufferPool::default())),
            )
        };
        let (mut partial, mut whole) = (transparent(), transparent());
        let frames = [
            (frame_with_group(Effect::Opacity, 6., false), None),
            (frame_with_group(Effect::Opacity, 8., false), damage(4, 2, 18, 16)),
            (frame_with_group(Effect::Opacity, 8., true), damage(10, 10, 24, 24)),
            (frame_with_group(Effect::Opacity, 6., false), damage(4, 2, 18, 16)),
        ];
        assert_parity(&mut partial, &mut whole, &frames, "a transparent window");
        // Nothing is painted in the corner, which shows what is behind the window.
        let corner = partial
            .render_scene_partial_to_image(&scene_of(&[]), damage(0, 0, 4, 4), size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)))
            .unwrap();
        assert_eq!(corner.get_pixel(0, 0).0[3], 0, "the window is transparent where nothing is drawn");
    }

    /// The headless target is opaque and cleared to black, so "nothing was drawn" is black.
    fn is_cleared(image: &image::RgbaImage, x: u32, y: u32) -> bool {
        let [red, green, blue, _] = image.get_pixel(x, y).0;
        red < 10 && green < 10 && blue < 10
    }

    fn dominant_channel(image: &image::RgbaImage, x: u32, y: u32) -> &'static str {
        let [red, green, blue, _] = image.get_pixel(x, y).0;
        if red > 200 && green > 200 && blue < 100 {
            "yellow"
        } else if red > 200 && green < 100 && blue < 100 {
            "red"
        } else if green > 100 && red < 100 && blue < 100 {
            "green"
        } else if blue > 200 && red < 100 && green < 100 {
            "blue"
        } else {
            panic!("pixel ({x}, {y}) has an unexpected color {red} {green} {blue}")
        }
    }

    #[test]
    fn each_border_side_has_its_own_color_and_the_join_runs_corner_to_corner() {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(
            gpui::transparent_black(),
            Edges {
                top: gpui::red(),
                right: gpui::green(),
                bottom: gpui::blue(),
                left: gpui::yellow(),
            },
            10.,
        ));
        let image = render(&mut scene);

        assert_eq!(dominant_channel(&image, 20, 3), "red");
        assert_eq!(dominant_channel(&image, 36, 20), "green");
        assert_eq!(dominant_channel(&image, 20, 36), "blue");
        assert_eq!(dominant_channel(&image, 3, 20), "yellow");
        // Equal widths: the join is the diagonal, so the side nearer an edge wins.
        assert_eq!(dominant_channel(&image, 6, 2), "red");
        assert_eq!(dominant_channel(&image, 2, 6), "yellow");
        assert_eq!(dominant_channel(&image, 37, 33), "green");
        assert_eq!(dominant_channel(&image, 33, 37), "blue");
        assert_eq!(dominant_channel(&image, 37, 6), "green");
        assert_eq!(dominant_channel(&image, 33, 2), "red");
        assert!(is_cleared(&image, 20, 20), "the interior stays empty");
    }

    #[test]
    fn rounded_content_mask_clips_a_quad_to_its_corners() {
        let mut scene = Scene::default();
        let mut filled = quad(gpui::red(), Edges::all(gpui::transparent_black()), 0.);
        filled.content_mask.corner_radii = Corners::all(ScaledPixels(16.));
        scene.insert_primitive(filled);
        let image = render(&mut scene);

        assert!(is_cleared(&image, 0, 0), "the corner is clipped away");
        assert!(is_cleared(&image, 2, 2));
        assert!(is_cleared(&image, 39, 39));
        assert!(is_cleared(&image, 37, 2));
        assert_eq!(dominant_channel(&image, 20, 20), "red");
        assert_eq!(
            dominant_channel(&image, 20, 1),
            "red",
            "straight edges are untouched"
        );
        assert_eq!(dominant_channel(&image, 8, 8), "red", "inside the arc");
    }

    fn elliptical_radii() -> CornerRadii<ScaledPixels> {
        CornerRadii {
            x: Corners {
                top_left: ScaledPixels(16.),
                top_right: ScaledPixels(10.),
                bottom_right: ScaledPixels(16.),
                bottom_left: ScaledPixels(0.),
            },
            y: Corners {
                top_left: ScaledPixels(8.),
                top_right: ScaledPixels(20.),
                bottom_right: ScaledPixels(6.),
                bottom_left: ScaledPixels(0.),
            },
        }
    }

    /// Whether the pixel and its eight neighbours are all on the same side of the shape the hit
    /// test uses, and if so which: the pixels the shader has to agree about, not the antialiased
    /// edge.
    fn clearly_inside(x: u32, y: u32, radii: CornerRadii<ScaledPixels>) -> Option<bool> {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(SIZE), px(SIZE)));
        let radii = CornerRadii {
            x: Corners {
                top_left: px(radii.x.top_left.0),
                top_right: px(radii.x.top_right.0),
                bottom_right: px(radii.x.bottom_right.0),
                bottom_left: px(radii.x.bottom_left.0),
            },
            y: Corners {
                top_left: px(radii.y.top_left.0),
                top_right: px(radii.y.top_right.0),
                bottom_right: px(radii.y.bottom_right.0),
                bottom_left: px(radii.y.bottom_left.0),
            },
        };
        let mut sides = (-1..=1)
            .flat_map(|dy| (-1..=1).map(move |dx| (dx, dy)))
            .map(|(dx, dy)| {
                let at = point(
                    px((x as f32 + 0.5 + dx as f32).clamp(0., SIZE - 0.01)),
                    px((y as f32 + 0.5 + dy as f32).clamp(0., SIZE - 0.01)),
                );
                gpui::point_in_rounded_rect(at, bounds, radii)
            });
        let first = sides.next().unwrap();
        sides.all(|side| side == first).then_some(first)
    }

    fn assert_the_shader_draws_the_hit_test_shape(
        image: &image::RgbaImage,
        radii: CornerRadii<ScaledPixels>,
    ) {
        let mut checked_inside = 0;
        let mut checked_outside = 0;
        for y in 0..SIZE as u32 {
            for x in 0..SIZE as u32 {
                match clearly_inside(x, y, radii) {
                    Some(true) => {
                        checked_inside += 1;
                        assert_eq!(
                            dominant_channel(image, x, y),
                            "red",
                            "pixel ({x}, {y}) is inside"
                        );
                    }
                    Some(false) => {
                        checked_outside += 1;
                        assert!(is_cleared(image, x, y), "pixel ({x}, {y}) is outside");
                    }
                    None => {}
                }
            }
        }
        assert!(checked_inside > 1000 && checked_outside > 20);
    }

    #[test]
    fn a_quad_with_elliptical_corners_is_drawn_where_the_hit_test_puts_them() {
        let mut scene = Scene::default();
        let radii = elliptical_radii();
        let mut filled = quad(gpui::red(), Edges::all(gpui::transparent_black()), 0.);
        filled.corner_radii = radii.x;
        filled.corner_radii_y = radii.y;
        scene.insert_primitive(filled);
        let image = render(&mut scene);

        assert_the_shader_draws_the_hit_test_shape(&image, radii);
        // (6, 2) is inside the 16 x 8 corner and outside the circle of radius 16 about (16, 16).
        assert_eq!(dominant_channel(&image, 6, 2), "red");
        assert!(is_cleared(&image, 0, 0));
    }

    #[test]
    fn a_content_mask_with_elliptical_corners_clips_where_the_hit_test_does() {
        let mut scene = Scene::default();
        let radii = elliptical_radii();
        let mut filled = quad(gpui::red(), Edges::all(gpui::transparent_black()), 0.);
        filled.content_mask.corner_radii = radii.x;
        filled.content_mask.corner_radii_y = radii.y;
        scene.insert_primitive(filled);
        let image = render(&mut scene);

        assert_the_shader_draws_the_hit_test_shape(&image, radii);
    }

    #[test]
    fn the_inner_edge_of_a_border_on_an_elliptical_corner_is_an_ellipse() {
        let mut scene = Scene::default();
        let mut ring = quad(gpui::transparent_black(), Edges::all(gpui::red()), 4.);
        ring.corner_radii = Corners::all(ScaledPixels(16.));
        ring.corner_radii_y = Corners::all(ScaledPixels(8.));
        scene.insert_primitive(ring);
        let image = render(&mut scene);

        // The outer ellipse is 16 x 8 about (16, 8) and the inner one 12 x 4.
        assert!(is_cleared(&image, 2, 2), "outside the outer ellipse");
        assert_eq!(dominant_channel(&image, 5, 3), "red", "in the border");
        assert_eq!(dominant_channel(&image, 6, 4), "red", "in the border");
        assert!(is_cleared(&image, 10, 7), "inside the inner ellipse");
        assert!(is_cleared(&image, 8, 6), "inside the inner ellipse");
        // On the straight sides the border is 4 wide.
        assert_eq!(dominant_channel(&image, 20, 2), "red");
        assert!(is_cleared(&image, 20, 5));
        assert_eq!(dominant_channel(&image, 2, 20), "red");
        assert!(is_cleared(&image, 5, 20));
    }

    fn hex(value: u32) -> Hsla {
        gpui::rgb(value).into()
    }

    fn stop(value: u32, position: Option<StopPosition>) -> GradientItem {
        GradientItem::Stop(GradientStop {
            color: hex(value),
            position,
        })
    }

    fn at(fraction: f32) -> Option<StopPosition> {
        Some(StopPosition::Fraction(fraction))
    }

    fn layer(shape: GradientShape, items: Vec<GradientItem>, repeating: bool) -> BackgroundLayer {
        BackgroundLayer::new(BackgroundImage::Gradient(Gradient {
            shape,
            items,
            repeating,
            color_space: ColorSpace::Srgb,
        }))
    }

    /// Paints the layer into the whole 40x40 target, one quad per chunk.
    fn render_layer(layer: &BackgroundLayer) -> image::RgbaImage {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(SIZE), px(SIZE)));
        let boxes = BackgroundBoxes::new(
            bounds,
            CornerRadii::default(),
            Edges::default(),
            Edges::default(),
        );
        let resolved = layer.resolve(&boxes).expect("layer has something to paint");
        let mut scene = Scene::default();
        for chunk in resolved.chunks {
            let mut quad = quad(chunk, Edges::all(gpui::transparent_black()), 0.);
            quad.background_tile = resolved.tile;
            scene.insert_primitive(quad);
        }
        render(&mut scene)
    }

    fn assert_color(image: &image::RgbaImage, x: u32, y: u32, expected: [u8; 3]) {
        let [red, green, blue, _] = image.get_pixel(x, y).0;
        let close = |actual: u8, expected: u8| actual.abs_diff(expected) <= 12;
        assert!(
            close(red, expected[0]) && close(green, expected[1]) && close(blue, expected[2]),
            "pixel ({x}, {y}) is {red} {green} {blue}, expected about {expected:?}"
        );
    }

    #[test]
    fn a_linear_gradient_with_more_than_four_stops_has_no_seam_between_chunks() {
        // Stops 0-3 form the first chunk and 3-4 the second; the boundary is at x = 30.
        let image = render_layer(&layer(
            GradientShape::Linear(LinearDirection::ToRight),
            vec![
                stop(0xff0000, at(0.)),
                stop(0x00ff00, at(0.25)),
                stop(0x0000ff, at(0.5)),
                stop(0xffffff, at(0.75)),
                stop(0x000000, at(1.)),
            ],
            false,
        ));
        assert_color(&image, 0, 20, [242, 13, 0]);
        assert_color(&image, 10, 20, [0, 242, 13]);
        assert_color(&image, 20, 20, [13, 13, 255]);
        // Neighbouring pixels differ by a few levels at most, including across the boundary.
        for x in 26..34 {
            let [red, green, _, _] = image.get_pixel(x, 20).0;
            let [next_red, next_green, _, _] = image.get_pixel(x + 1, 20).0;
            assert!(
                red.abs_diff(next_red) <= 30 && green.abs_diff(next_green) <= 30,
                "seam at x = {x}: {red} {green} then {next_red} {next_green}"
            );
        }
        assert_color(&image, 30, 20, [242, 242, 242]);
        assert_color(&image, 39, 20, [0, 0, 0]);
    }

    #[test]
    fn a_hard_stop_is_a_jump() {
        let image = render_layer(&layer(
            GradientShape::Linear(LinearDirection::ToRight),
            vec![
                stop(0xff0000, at(0.)),
                stop(0xff0000, at(0.5)),
                stop(0x0000ff, at(0.5)),
                stop(0x0000ff, at(1.)),
            ],
            false,
        ));
        assert_color(&image, 18, 20, [255, 0, 0]);
        assert_color(&image, 21, 20, [0, 0, 255]);
    }

    #[test]
    fn a_radial_gradient_grows_from_its_centre() {
        let image = render_layer(&layer(
            GradientShape::Radial {
                shape: RadialShape::Circle,
                size: RadialSize::ClosestSide,
                position: BackgroundPosition::CENTER,
            },
            vec![stop(0xffffff, at(0.)), stop(0x000000, at(1.))],
            false,
        ));
        assert_color(&image, 20, 20, [255, 255, 255]);
        assert_color(&image, 39, 20, [0, 0, 0]);
        assert_color(&image, 1, 1, [0, 0, 0]);
        let brightness = |x: u32, y: u32| image.get_pixel(x, y).0[0];
        assert!(brightness(20, 20) > brightness(26, 20));
        assert!(brightness(26, 20) > brightness(33, 20));
        assert!(brightness(33, 20) > brightness(38, 20) - 1);
        // About a quarter of the way out: 5 of 20 pixels.
        assert_color(&image, 25, 20, [191, 191, 191]);
    }

    #[test]
    fn a_conic_gradient_sweeps_clockwise_from_the_top() {
        let image = render_layer(&layer(
            GradientShape::Conic {
                from: 0.,
                position: BackgroundPosition::CENTER,
            },
            vec![
                stop(0xff0000, at(0.)),
                stop(0xff0000, at(0.5)),
                stop(0x0000ff, at(0.5)),
                stop(0x0000ff, at(1.)),
            ],
            false,
        ));
        assert_color(&image, 30, 20, [255, 0, 0]);
        assert_color(&image, 20, 35, [255, 0, 0]);
        assert_color(&image, 10, 20, [0, 0, 255]);
        assert_color(&image, 19, 5, [0, 0, 255]);
    }

    #[test]
    fn a_repeating_gradient_restarts_at_its_period() {
        let image = render_layer(&layer(
            GradientShape::Linear(LinearDirection::ToRight),
            vec![
                GradientItem::Stop(GradientStop {
                    color: hex(0xff0000),
                    position: Some(StopPosition::Length(px(0.))),
                }),
                GradientItem::Stop(GradientStop {
                    color: hex(0x0000ff),
                    position: Some(StopPosition::Length(px(10.))),
                }),
            ],
            true,
        ));
        for period in 0..4 {
            assert_color(&image, period * 10, 20, [242, 0, 13]);
            assert_color(&image, period * 10 + 9, 20, [13, 0, 242]);
        }
    }

    #[test]
    fn a_no_repeat_tile_paints_only_its_own_rectangle() {
        let mut tiled = layer(
            GradientShape::Linear(LinearDirection::ToBottom),
            vec![stop(0xff0000, at(0.)), stop(0xff0000, at(1.))],
            false,
        );
        tiled.origin = BackgroundBox::BorderBox;
        tiled.size = BackgroundSize::Explicit {
            width: Some(LengthPercentage::Length(px(10.))),
            height: Some(LengthPercentage::Length(px(10.))),
        };
        tiled.position = BackgroundPosition::new(
            LengthPercentage::Length(px(5.)),
            LengthPercentage::Length(px(8.)),
        );
        tiled.repeat = BackgroundRepeat {
            x: RepeatStyle::NoRepeat,
            y: RepeatStyle::NoRepeat,
        };
        let image = render_layer(&tiled);
        assert_color(&image, 5, 8, [255, 0, 0]);
        assert_color(&image, 14, 17, [255, 0, 0]);
        assert_color(&image, 4, 8, [0, 0, 0]);
        assert_color(&image, 15, 12, [0, 0, 0]);
        assert_color(&image, 8, 7, [0, 0, 0]);
        assert_color(&image, 8, 18, [0, 0, 0]);
        assert_color(&image, 30, 30, [0, 0, 0]);
    }

    #[test]
    fn a_repeated_tile_restarts_its_gradient_in_every_cell() {
        let mut tiled = layer(
            GradientShape::Linear(LinearDirection::ToRight),
            vec![stop(0xff0000, at(0.)), stop(0x0000ff, at(1.))],
            false,
        );
        tiled.size = BackgroundSize::Explicit {
            width: Some(LengthPercentage::Length(px(10.))),
            height: Some(LengthPercentage::Length(px(40.))),
        };
        let image = render_layer(&tiled);
        for cell in 0..4 {
            assert_color(&image, cell * 10, 5, [242, 0, 13]);
            assert_color(&image, cell * 10 + 9, 5, [13, 0, 242]);
        }
    }

    #[test]
    fn a_layer_clipped_to_rounded_corners_leaves_them_empty() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(SIZE), px(SIZE)));
        let boxes = BackgroundBoxes::new(
            bounds,
            CornerRadii::all(px(16.)),
            Edges::default(),
            Edges::default(),
        );
        let resolved = layer(
            GradientShape::Linear(LinearDirection::ToBottom),
            vec![stop(0xff0000, at(0.)), stop(0xff0000, at(1.))],
            false,
        )
        .resolve(&boxes)
        .unwrap();
        let mut scene = Scene::default();
        for chunk in resolved.chunks {
            let mut quad = quad(chunk, Edges::all(gpui::transparent_black()), 0.);
            quad.corner_radii = Corners::all(ScaledPixels(16.));
            quad.background_tile = resolved.tile;
            scene.insert_primitive(quad);
        }
        let image = render(&mut scene);
        assert!(is_cleared(&image, 0, 0));
        assert_color(&image, 20, 20, [255, 0, 0]);
    }

    #[test]
    fn an_oklab_gradient_decodes_with_the_exact_srgb_curve() {
        let mut oklab = layer(
            GradientShape::Linear(LinearDirection::ToRight),
            vec![stop(0x000000, at(0.)), stop(0x404080, at(1.))],
            false,
        );
        let BackgroundImage::Gradient(gradient) = &mut oklab.image else {
            unreachable!()
        };
        gradient.color_space = ColorSpace::Oklab;
        let image = render_layer(&oklab);
        // Two columns around a quarter of the way along, averaged to wash out the dither. The
        // exact curve gives (2.6, 2.6, 11.0); a 2.2 power curve gives (9.6, 9.6, 19.3).
        let mean = |channel: usize| {
            (0..SIZE as u32)
                .flat_map(|y| [9, 10].map(|x| (x, y)))
                .map(|(x, y)| image.get_pixel(x, y).0[channel] as f32)
                .sum::<f32>()
                / (SIZE * 2.)
        };
        for (channel, expected) in [(0, 2.6), (1, 2.6), (2, 11.0)] {
            let actual = mean(channel);
            assert!(
                (actual - expected).abs() < 2.5,
                "channel {channel} is {actual}, expected {expected}"
            );
        }
    }

    #[test]
    fn dithering_a_gradient_does_not_make_it_translucent() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(SIZE), px(SIZE)));
        let boxes = BackgroundBoxes::new(
            bounds,
            CornerRadii::default(),
            Edges::default(),
            Edges::default(),
        );
        let resolved = layer(
            GradientShape::Linear(LinearDirection::ToRight),
            vec![stop(0x000000, at(0.)), stop(0x000000, at(1.))],
            false,
        )
        .resolve(&boxes)
        .unwrap();
        let mut scene = Scene::default();
        scene.insert_primitive(quad(
            gpui::white(),
            Edges::all(gpui::transparent_black()),
            0.,
        ));
        for chunk in resolved.chunks {
            let mut quad = quad(chunk, Edges::all(gpui::transparent_black()), 0.);
            quad.background_tile = resolved.tile;
            scene.insert_primitive(quad);
        }
        let image = render(&mut scene);
        // Opaque black over white: anything the white shows through is alpha noise.
        let brightest = image.pixels().map(|pixel| pixel.0[0]).max().unwrap();
        assert!(
            brightest <= 2,
            "white shows through an opaque gradient: {brightest}/255"
        );
    }

    fn groups_scene() -> Scene {
        let mut scene = Scene::default();
        scene.set_effect_groups_enabled(true);
        scene
    }

    fn window_mask() -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: full_bounds(),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        }
    }

    fn solid(x: f32, y: f32, width: f32, height: f32, color: u32) -> Quad {
        let mut solid = quad(hex(color), Edges::all(gpui::transparent_black()), 0.);
        solid.bounds = Bounds::new(
            point(ScaledPixels(x), ScaledPixels(y)),
            size(ScaledPixels(width), ScaledPixels(height)),
        );
        solid
    }

    fn group(scene: &mut Scene, effect: GroupEffect, quads: &[Quad]) {
        scene.start_group(effect, window_mask(), None);
        for quad in quads {
            scene.insert_primitive(*quad);
        }
        scene.end_group();
    }

    fn filtered(filters: Vec<gpui::FilterFunction>) -> GroupEffect {
        GroupEffect {
            filters: filters.iter().map(|filter| filter.resolve(1.)).collect(),
            ..GroupEffect::default()
        }
    }

    #[test]
    fn group_opacity_applies_to_the_composite_not_to_each_child() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            &[
                solid(5., 5., 20., 20., 0xff0000),
                solid(15., 15., 20., 20., 0x0000ff),
            ],
        );
        let image = render(&mut scene);
        assert_color(&image, 8, 8, [128, 0, 0]);
        // Where they overlap the blue covers the red outright, so only blue shows through.
        // Per-child opacity would leave a quarter of the red in it.
        assert_color(&image, 20, 20, [0, 0, 128]);
        assert_color(&image, 30, 30, [0, 0, 128]);
        assert!(is_cleared(&image, 38, 2));
    }

    #[test]
    fn nested_groups_multiply_their_opacity() {
        let mut scene = groups_scene();
        scene.start_group(
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.insert_primitive(solid(25., 25., 12., 12., 0x0000ff));
        group(
            &mut scene,
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            &[
                solid(2., 2., 14., 14., 0xff0000),
                solid(6., 6., 14., 14., 0xff0000),
            ],
        );
        scene.end_group();
        let image = render(&mut scene);
        assert_color(&image, 4, 4, [64, 0, 0]);
        assert_color(&image, 10, 10, [64, 0, 0]);
        assert_color(&image, 30, 30, [0, 0, 128]);
    }

    #[test]
    fn a_blur_spreads_the_group_without_changing_its_total() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            filtered(vec![gpui::FilterFunction::Blur(px(3.))]),
            &[solid(15., 15., 10., 10., 0xffffff)],
        );
        let image = render(&mut scene);
        let brightness = |x: u32, y: u32| image.get_pixel(x, y).0[0];
        let centre = brightness(20, 20);
        assert!(centre > 140 && centre < 250, "centre is {centre}");
        // Outside the square, where nothing was drawn, the blur has reached.
        assert!(
            brightness(12, 20) > 10,
            "no bleed at 12: {}",
            brightness(12, 20)
        );
        assert!(brightness(12, 20) < brightness(14, 20));
        assert!(brightness(27, 20) > 10);
        assert!(brightness(0, 20) < 4);
        // Symmetric around the square.
        assert!(brightness(12, 20).abs_diff(brightness(27, 20)) <= 4);
    }

    #[test]
    fn a_large_blur_runs_on_a_reduced_copy_and_still_lines_up() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            filtered(vec![gpui::FilterFunction::Blur(px(14.))]),
            &[solid(10., 10., 20., 20., 0xffffff)],
        );
        let image = render(&mut scene);
        let brightness = |x: u32, y: u32| image.get_pixel(x, y).0[0] as i32;
        assert!(brightness(20, 20) > 40, "{}", brightness(20, 20));
        assert!((brightness(13, 20) - brightness(26, 20)).abs() <= 12);
        assert!((brightness(20, 13) - brightness(20, 26)).abs() <= 12);
        assert!(brightness(20, 20) > brightness(8, 20));
    }

    #[test]
    fn colour_filters_follow_the_matrices_in_order() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            filtered(vec![gpui::FilterFunction::Grayscale(1.)]),
            &[solid(0., 0., 20., 40., 0xff0000)],
        );
        group(
            &mut scene,
            filtered(vec![gpui::FilterFunction::Invert(1.)]),
            &[solid(20., 0., 20., 20., 0xff0000)],
        );
        group(
            &mut scene,
            filtered(vec![
                gpui::FilterFunction::Brightness(0.5),
                gpui::FilterFunction::Invert(1.),
            ]),
            &[solid(20., 20., 20., 20., 0xff0000)],
        );
        let image = render(&mut scene);
        assert_color(&image, 10, 20, [54, 54, 54]);
        assert_color(&image, 30, 10, [0, 255, 255]);
        // Halved to (128, 0, 0), then inverted: not the same as inverting first.
        assert_color(&image, 30, 30, [127, 255, 255]);
    }

    #[test]
    fn a_drop_shadow_goes_under_the_content() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            filtered(vec![gpui::FilterFunction::DropShadow {
                offset: point(px(8.), px(8.)),
                blur: px(0.),
                color: hex(0x0000ff),
            }]),
            &[solid(8., 8., 14., 14., 0xff0000)],
        );
        let image = render(&mut scene);
        assert_color(&image, 12, 12, [255, 0, 0]);
        // Inside the shadow but outside the square.
        assert_color(&image, 26, 26, [0, 0, 255]);
        // Under the square the shadow is hidden.
        assert_color(&image, 20, 20, [255, 0, 0]);
        assert!(is_cleared(&image, 35, 35));
    }

    #[test]
    fn a_blurred_drop_shadow_is_soft() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            filtered(vec![gpui::FilterFunction::DropShadow {
                offset: point(px(0.), px(0.)),
                blur: px(3.),
                color: hex(0xffffff),
            }]),
            &[solid(15., 15., 10., 10., 0x000000)],
        );
        let image = render(&mut scene);
        let brightness = |x: u32, y: u32| image.get_pixel(x, y).0[0];
        // The black square keeps its colour, with a halo of the shadow's white around it.
        assert!(brightness(20, 20) < 4);
        assert!(brightness(13, 20) > 20);
        assert!(brightness(13, 20) > brightness(10, 20));
        assert!(brightness(0, 20) < 4);
    }

    fn stripes(scene: &mut Scene) {
        for column in 0..20 {
            let color = if column % 2 == 0 { 0xffffff } else { 0x000000 };
            scene.insert_primitive(solid(column as f32 * 2., 0., 2., SIZE, color));
        }
    }

    #[test]
    fn a_backdrop_blur_filters_what_is_behind_the_group() {
        let mut scene = groups_scene();
        stripes(&mut scene);
        let region = Bounds::new(
            point(ScaledPixels(10.), ScaledPixels(10.)),
            size(ScaledPixels(20.), ScaledPixels(20.)),
        );
        scene.start_group(
            GroupEffect {
                backdrop_filters: vec![gpui::FilterFunction::Blur(px(4.)).resolve(1.)],
                reference: region,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.end_group();
        let image = render(&mut scene);
        let brightness = |x: u32, y: u32| image.get_pixel(x, y).0[0] as i32;
        // Outside the element the stripes are untouched.
        assert!(
            brightness(4, 20) > 250 && brightness(2, 20) < 5
                || brightness(4, 20) < 5 && brightness(2, 20) > 250
        );
        // Inside it they have run together.
        for x in 14..26 {
            let value = brightness(x, 20);
            assert!((100..155).contains(&value), "x = {x} is {value}");
        }
        // The blur doesn't leak out of the element's box.
        assert!(brightness(8, 20) > 250 || brightness(8, 20) < 5);
    }

    #[test]
    fn a_backdrop_blur_replaces_a_translucent_backdrop_instead_of_going_over_it() {
        // A layer above a native surface starts out transparent, so what is blurred is mostly empty.
        // Order 1 stands for what is below the surface; the black stripes and the blur are above it.
        let mut scene = groups_scene();
        scene.insert_primitive(solid(0., 0., SIZE, SIZE, 0x808080));
        for column in (1..20).step_by(2) {
            scene.insert_primitive(solid(column as f32 * 2., 0., 2., SIZE, 0x000000));
        }
        let region = Bounds::new(
            point(ScaledPixels(10.), ScaledPixels(10.)),
            size(ScaledPixels(20.), ScaledPixels(20.)),
        );
        scene.start_group(
            GroupEffect {
                backdrop_filters: vec![gpui::FilterFunction::Blur(px(4.)).resolve(1.)],
                reference: region,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.end_group();
        let image = render_orders_over_transparent(
            &mut scene,
            gpui::OrderRange {
                after: 1,
                through: gpui::DrawOrder::MAX,
            },
        );
        let alpha = |x: u32, y: u32| image.get_pixel(x, y).0[3] as i32;
        // Outside the element the stripes are as sharp as they were.
        assert_eq!((alpha(2, 20), alpha(4, 20)), (255, 0));
        // Inside it the blur is all there is: no stripe stays crisp under it.
        for x in 14..26 {
            let value = alpha(x, 20);
            assert!((100..155).contains(&value), "x = {x} has alpha {value}");
        }
    }

    #[test]
    fn a_backdrop_blur_keeps_the_rounded_corners_of_its_box() {
        let mut scene = groups_scene();
        stripes(&mut scene);
        let region = Bounds::new(
            point(ScaledPixels(5.), ScaledPixels(5.)),
            size(ScaledPixels(30.), ScaledPixels(30.)),
        );
        scene.start_group(
            GroupEffect {
                backdrop_filters: vec![gpui::FilterFunction::Blur(px(4.)).resolve(1.)],
                reference: region,
                reference_radii: CornerRadii::from(Corners::all(ScaledPixels(14.))),
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.end_group();
        let image = render(&mut scene);
        let brightness = |x: u32, y: u32| image.get_pixel(x, y).0[0] as i32;
        // The corner of the box is outside the rounding, so the stripe shows sharp there.
        assert!(brightness(6, 6) > 250 || brightness(6, 6) < 5);
        // Its middle is blurred.
        assert!((100..155).contains(&brightness(20, 20)));
    }

    #[test]
    fn a_backdrop_blur_sits_below_the_elements_own_content() {
        let mut scene = groups_scene();
        stripes(&mut scene);
        let region = Bounds::new(
            point(ScaledPixels(10.), ScaledPixels(10.)),
            size(ScaledPixels(20.), ScaledPixels(20.)),
        );
        scene.start_group(
            GroupEffect {
                backdrop_filters: vec![gpui::FilterFunction::Blur(px(4.)).resolve(1.)],
                reference: region,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.insert_primitive(solid(12., 12., 6., 6., 0xff0000));
        scene.end_group();
        let image = render(&mut scene);
        assert_color(&image, 14, 14, [255, 0, 0]);
        assert!((100..155).contains(&(image.get_pixel(24, 24).0[0] as i32)));
    }

    /// Filter Effects 2: "any opacity applied to element B will be applied to the filtered backdrop
    /// image as well", so a half-opaque backdrop-filtered element shows half of the blurred
    /// backdrop over half of the sharp one.
    #[test]
    fn the_opacity_of_a_backdrop_filtered_element_fades_its_filtered_backdrop() {
        let mut scene = groups_scene();
        stripes(&mut scene);
        let region = Bounds::new(
            point(ScaledPixels(10.), ScaledPixels(10.)),
            size(ScaledPixels(20.), ScaledPixels(20.)),
        );
        scene.start_group(
            GroupEffect {
                opacity: 0.5,
                backdrop_filters: vec![gpui::FilterFunction::Blur(px(4.)).resolve(1.)],
                reference: region,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.end_group();
        let image = render(&mut scene);
        let white = image.get_pixel(20, 20).0[0] as i32;
        let black = image.get_pixel(22, 20).0[0] as i32;
        assert!((170..215).contains(&white), "a white stripe is {white}");
        assert!((40..85).contains(&black), "a black stripe is {black}");
    }

    fn fade_mask(width: f32) -> Vec<Quad> {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(width), px(SIZE)));
        let boxes = BackgroundBoxes::new(
            bounds,
            CornerRadii::default(),
            Edges::default(),
            Edges::default(),
        );
        let fade = layer(
            GradientShape::Linear(LinearDirection::ToRight),
            vec![
                GradientItem::Stop(GradientStop {
                    color: hex(0xffffff),
                    position: None,
                }),
                GradientItem::Stop(GradientStop {
                    color: Hsla {
                        h: 0.,
                        s: 0.,
                        l: 1.,
                        a: 0.,
                    },
                    position: None,
                }),
            ],
            false,
        );
        let resolved = fade
            .resolve(&boxes)
            .expect("the mask has something to paint");
        resolved
            .chunks
            .into_iter()
            .map(|chunk| {
                let mut quad = quad(chunk, Edges::all(gpui::transparent_black()), 0.);
                quad.background_tile = resolved.tile;
                quad
            })
            .collect()
    }

    #[test]
    fn a_gradient_mask_fades_the_group_out() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                mask: Some(vec![MaskLayer {
                    quads: fade_mask(SIZE),
                    sprites: Vec::new(),
                    mode: MaskMode::Alpha,
                    composite: MaskComposite::Add,
                }]),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        let image = render(&mut scene);
        let red = |x: u32| image.get_pixel(x, 20).0[0] as i32;
        assert!(red(1) > 230, "{}", red(1));
        assert!((red(20) - 128).abs() < 20, "{}", red(20));
        assert!(red(38) < 30, "{}", red(38));
        assert!(red(5) > red(20) && red(20) > red(35));
    }

    #[test]
    fn an_empty_mask_hides_the_group() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                mask: Some(Vec::new()),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        let image = render(&mut scene);
        assert!(is_cleared(&image, 20, 20));
    }

    fn tinted(x: f32, y: f32, width: f32, height: f32, color: Hsla) -> Quad {
        let mut tinted = solid(x, y, width, height, 0xffffff);
        tinted.background = color.into();
        tinted
    }

    fn white(alpha: f32) -> Hsla {
        Hsla {
            a: alpha,
            ..hex(0xffffff)
        }
    }

    fn layer_of(quads: Vec<Quad>, mode: MaskMode, composite: MaskComposite) -> MaskLayer {
        MaskLayer {
            quads,
            sprites: Vec::new(),
            mode,
            composite,
        }
    }

    fn sprites_of(
        sprites: Vec<gpui::PolychromeSprite>,
        mode: MaskMode,
        composite: MaskComposite,
    ) -> MaskLayer {
        MaskLayer {
            quads: Vec::new(),
            sprites,
            mode,
            composite,
        }
    }

    /// A layer whose image has not loaded.
    fn nothing(composite: MaskComposite) -> MaskLayer {
        layer_of(Vec::new(), MaskMode::Alpha, composite)
    }

    /// The red channel of a red box through the mask, which is the mask times 255.
    fn through_mask(layers: Vec<MaskLayer>) -> image::RgbaImage {
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                mask: Some(layers),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        render(&mut scene)
    }

    fn assert_mask(image: &image::RgbaImage, x: u32, y: u32, expected: f32) {
        let actual = image.get_pixel(x, y).0[0] as f32;
        assert!(
            (actual - expected * 255.).abs() <= 3.,
            "the mask at ({x}, {y}) is {actual}/255, expected {expected}"
        );
    }

    fn atlas_image(
        renderer: &MetalHeadlessRenderer,
        id: usize,
        width: i32,
        height: i32,
        bgra: Vec<u8>,
    ) -> gpui::AtlasTile {
        gpui::PlatformHeadlessRenderer::sprite_atlas(renderer)
            .get_or_insert_with(
                &gpui::AtlasKey::Image(gpui::RenderImageParams {
                    image_id: gpui::ImageId(id),
                    frame_index: 0,
                }),
                &mut || {
                    Ok(Some((
                        size(DevicePixels(width), DevicePixels(height)),
                        bgra.clone().into(),
                    )))
                },
            )
            .expect("the atlas takes the image")
            .expect("the image exists")
    }

    fn image_sprite(
        tile: gpui::AtlasTile,
        bounds: (f32, f32, f32, f32),
        content_mask: ContentMask<ScaledPixels>,
    ) -> gpui::PolychromeSprite {
        gpui::PolychromeSprite {
            order: 0,
            nearest_neighbor: true.into(),
            grayscale: false.into(),
            opacity: 1.,
            bounds: Bounds::new(
                point(ScaledPixels(bounds.0), ScaledPixels(bounds.1)),
                size(ScaledPixels(bounds.2), ScaledPixels(bounds.3)),
            ),
            content_mask,
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
            tile,
            transformation: gpui::TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            clip_transformation: gpui::TransformationMatrix::unit(),
        }
    }

    fn through_image_mask(
        renderer: &mut MetalHeadlessRenderer,
        layers: Vec<MaskLayer>,
    ) -> image::RgbaImage {
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                mask: Some(layers),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        scene.finish();
        renderer
            .render_scene_to_image(
                &scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render")
    }

    const OPAQUE_WHITE: [u8; 4] = [255, 255, 255, 255];
    const OPAQUE_BLACK: [u8; 4] = [0, 0, 0, 255];
    const CLEAR: [u8; 4] = [0; 4];

    fn pixels(pixels: &[[u8; 4]]) -> Vec<u8> {
        pixels.concat()
    }

    #[test]
    fn an_image_mask_shows_the_group_where_the_image_is_opaque() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = atlas_image(&renderer, 1, 2, 1, pixels(&[OPAQUE_WHITE, CLEAR]));
        let one = image_sprite(tile, (0., 0., 20., 20.), window_mask());
        let image = through_image_mask(
            &mut renderer,
            vec![sprites_of(vec![one], MaskMode::Alpha, MaskComposite::Add)],
        );

        assert_mask(&image, 5, 5, 1.);
        assert_mask(&image, 15, 5, 0.);
        assert_mask(&image, 30, 30, 0.);
    }

    #[test]
    fn a_repeated_image_mask_covers_each_tile_alike() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = atlas_image(&renderer, 1, 2, 1, pixels(&[OPAQUE_WHITE, CLEAR]));
        let tiles = [(0., 0.), (20., 0.), (0., 20.), (20., 20.)]
            .map(|(x, y)| image_sprite(tile, (x, y, 20., 20.), window_mask()))
            .to_vec();
        let image = through_image_mask(
            &mut renderer,
            vec![sprites_of(tiles, MaskMode::Alpha, MaskComposite::Add)],
        );

        for (x, y) in [(5, 5), (25, 5), (5, 25), (25, 25)] {
            assert_mask(&image, x, y, 1.);
        }
        for (x, y) in [(15, 5), (35, 5), (15, 25), (35, 25)] {
            assert_mask(&image, x, y, 0.);
        }
    }

    #[test]
    fn an_image_masks_inside_the_rounded_clip_it_carries() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = atlas_image(&renderer, 1, 1, 1, pixels(&[OPAQUE_WHITE]));
        let mut rounded = window_mask();
        rounded.corner_radii = Corners::all(ScaledPixels(16.));
        let one = image_sprite(tile, (0., 0., SIZE, SIZE), rounded);
        let image = through_image_mask(
            &mut renderer,
            vec![sprites_of(vec![one], MaskMode::Alpha, MaskComposite::Add)],
        );

        assert_mask(&image, 1, 1, 0.);
        assert_mask(&image, 38, 38, 0.);
        assert_mask(&image, 20, 20, 1.);
        assert_mask(&image, 20, 1, 1.);
    }

    #[test]
    fn gradient_and_image_layers_draw_over_each_other_in_order() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = atlas_image(&renderer, 1, 1, 1, pixels(&[OPAQUE_WHITE]));
        let top = image_sprite(tile, (20., 0., 20., SIZE), window_mask());
        let image = through_image_mask(
            &mut renderer,
            vec![
                layer_of(
                    vec![tinted(0., 0., 30., SIZE, white(0.5))],
                    MaskMode::Alpha,
                    MaskComposite::Add,
                ),
                sprites_of(vec![top], MaskMode::Alpha, MaskComposite::Add),
            ],
        );

        assert_mask(&image, 10, 20, 0.5);
        assert_mask(&image, 25, 20, 1.);
        assert_mask(&image, 35, 20, 1.);
    }

    #[test]
    fn luminance_reads_light_as_shown_and_dark_as_hidden() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = atlas_image(&renderer, 1, 2, 1, pixels(&[OPAQUE_WHITE, OPAQUE_BLACK]));
        let layer = |mode| {
            let one = image_sprite(tile, (0., 0., SIZE, SIZE), window_mask());
            sprites_of(vec![one], mode, MaskComposite::Add)
        };

        let by_luminance = through_image_mask(&mut renderer, vec![layer(MaskMode::Luminance)]);
        assert_mask(&by_luminance, 10, 20, 1.);
        assert_mask(&by_luminance, 30, 20, 0.);

        let by_alpha = through_image_mask(&mut renderer, vec![layer(MaskMode::Alpha)]);
        assert_mask(&by_alpha, 10, 20, 1.);
        assert_mask(&by_alpha, 30, 20, 1.);
    }

    #[test]
    fn luminance_weighs_the_channels_as_rec_709_and_scales_by_alpha() {
        let mut renderer = MetalHeadlessRenderer::new();
        // Red, green and blue in BGRA.
        let tile = atlas_image(
            &renderer,
            1,
            3,
            1,
            pixels(&[[0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]]),
        );
        let one = image_sprite(tile, (0., 0., 39., SIZE), window_mask());
        let image = through_image_mask(
            &mut renderer,
            vec![
                sprites_of(vec![one], MaskMode::Luminance, MaskComposite::Add),
                layer_of(
                    vec![tinted(0., 0., SIZE, 2., white(0.5))],
                    MaskMode::Luminance,
                    MaskComposite::Add,
                ),
            ],
        );

        assert_mask(&image, 6, 20, 0.2125);
        assert_mask(&image, 19, 20, 0.7154);
        assert_mask(&image, 32, 20, 0.0721);
        // Half-transparent white has luminance 1, which its alpha halves.
        assert_mask(&image, 20, 0, 0.5 + (1. - 0.5) * 0.7154);
    }

    /// A box at the bottom, 25% opaque over the left 30px, and one on top, 80% opaque over the
    /// right 30px, so that the left 10px have only the bottom, the right 10px only the top, and
    /// the middle 20px both.
    fn two_layers(mode: MaskMode, operator: MaskComposite) -> Vec<MaskLayer> {
        vec![
            layer_of(
                vec![tinted(0., 0., 30., SIZE, white(0.25))],
                mode,
                MaskComposite::Add,
            ),
            layer_of(vec![tinted(10., 0., 30., SIZE, white(0.8))], mode, operator),
        ]
    }

    #[test]
    fn each_composite_operator_combines_two_overlapping_layers() {
        // (operator, only the bottom, both, only the top), with `s` = 0.8 and `d` = 0.25.
        let cases = [
            (MaskComposite::Add, 0.25, 0.8 + 0.25 * 0.2, 0.8),
            (MaskComposite::Subtract, 0., 0.8 * 0.75, 0.8),
            (MaskComposite::Intersect, 0., 0.8 * 0.25, 0.),
            (MaskComposite::Exclude, 0.25, 0.8 * 0.75 + 0.25 * 0.2, 0.8),
        ];
        for mode in [MaskMode::Alpha, MaskMode::Luminance] {
            for (operator, bottom, both, top) in cases {
                let image = through_mask(two_layers(mode, operator));
                let context = format!("{mode:?} {operator:?}");
                for (x, expected) in [(5, bottom), (20, both), (35, top)] {
                    let actual = image.get_pixel(x, 20).0[0] as f32;
                    assert!(
                        (actual - expected * 255.).abs() <= 3.,
                        "{context} at {x}: {actual}/255, expected {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_layer_combines_with_the_union_of_every_layer_below_it() {
        let layer = |x, composite| {
            layer_of(
                vec![tinted(x, 0., 20., SIZE, white(1.))],
                MaskMode::Alpha,
                composite,
            )
        };
        // The top layer, everywhere, minus the first two.
        let everywhere = layer_of(
            vec![tinted(0., 0., SIZE, SIZE, white(1.))],
            MaskMode::Alpha,
            MaskComposite::Subtract,
        );
        let image = through_mask(vec![
            layer(0., MaskComposite::Add),
            layer(10., MaskComposite::Add),
            everywhere,
        ]);

        assert_mask(&image, 5, 20, 0.);
        assert_mask(&image, 15, 20, 0.);
        assert_mask(&image, 25, 20, 0.);
        assert_mask(&image, 35, 20, 1.);
    }

    #[test]
    fn the_bottom_layers_operator_is_ignored() {
        for operator in [
            MaskComposite::Subtract,
            MaskComposite::Intersect,
            MaskComposite::Exclude,
        ] {
            for mode in [MaskMode::Alpha, MaskMode::Luminance] {
                let image = through_mask(vec![layer_of(
                    vec![tinted(0., 0., SIZE, SIZE, white(0.8))],
                    mode,
                    operator,
                )]);
                assert_mask(&image, 20, 20, 0.8);
            }
        }
    }

    #[test]
    fn a_layer_whose_image_has_not_loaded_masks_everything_it_adds_to() {
        let image = through_mask(vec![nothing(MaskComposite::Add)]);
        assert!(is_cleared(&image, 20, 20));
    }

    #[test]
    fn an_unloaded_layer_is_transparent_black_for_the_operators() {
        let shown = || {
            layer_of(
                vec![tinted(0., 0., SIZE, SIZE, white(1.))],
                MaskMode::Alpha,
                MaskComposite::Add,
            )
        };

        let intersected = through_mask(vec![shown(), nothing(MaskComposite::Intersect)]);
        assert!(is_cleared(&intersected, 20, 20));

        let subtracted = through_mask(vec![shown(), nothing(MaskComposite::Subtract)]);
        assert!(is_cleared(&subtracted, 20, 20));

        let excluded = through_mask(vec![shown(), nothing(MaskComposite::Exclude)]);
        assert_mask(&excluded, 20, 20, 1.);

        // Nothing below to take the layer from.
        let from_nothing = through_mask(vec![nothing(MaskComposite::Add), shown()]);
        assert_mask(&from_nothing, 20, 20, 1.);
        let intersect_nothing = through_mask(vec![
            nothing(MaskComposite::Add),
            layer_of(
                vec![tinted(0., 0., SIZE, SIZE, white(1.))],
                MaskMode::Alpha,
                MaskComposite::Intersect,
            ),
        ]);
        assert!(is_cleared(&intersect_nothing, 20, 20));
    }

    #[test]
    fn plain_masks_cost_the_passes_they_always_did() {
        let encoders = |layers: Vec<MaskLayer>| {
            let before = super::encoders_opened();
            through_mask(layers);
            super::encoders_opened() - before
        };
        let plain = |count: usize| {
            (0..count)
                .map(|_| {
                    layer_of(
                        vec![tinted(0., 0., SIZE, SIZE, white(0.5))],
                        MaskMode::Alpha,
                        MaskComposite::Add,
                    )
                })
                .collect::<Vec<_>>()
        };

        // The target, the group's content and one texture for the whole mask.
        assert_eq!(encoders(plain(1)), 3);
        assert_eq!(encoders(plain(4)), 3);
        // A subtracting layer takes a texture and a combine pass of its own.
        assert!(encoders(two_layers(MaskMode::Alpha, MaskComposite::Subtract)) > 3);
    }

    #[test]
    fn a_mask_that_is_not_plain_counts_its_extra_textures() {
        let bytes = |layers: Vec<MaskLayer>| {
            let mut scene = groups_scene();
            group(
                &mut scene,
                GroupEffect {
                    mask: Some(layers),
                    ..GroupEffect::default()
                },
                &[solid(0., 0., SIZE, SIZE, 0xff0000)],
            );
            super::group_texture_bytes(&scene.groups[0])
        };
        let plain = bytes(two_layers(MaskMode::Alpha, MaskComposite::Add));
        let combined = bytes(two_layers(MaskMode::Alpha, MaskComposite::Subtract));
        let luminance = bytes(two_layers(MaskMode::Luminance, MaskComposite::Add));
        let none = {
            let mut scene = groups_scene();
            group(
                &mut scene,
                filtered(vec![gpui::FilterFunction::Grayscale(1.)]),
                &[solid(0., 0., SIZE, SIZE, 0xff0000)],
            );
            super::group_texture_bytes(&scene.groups[0])
        };
        // The content, plus one mask texture or the three a combine holds at once.
        assert_eq!(plain, none * 2);
        assert_eq!(combined, none * 4);
        assert_eq!(luminance, none * 4);
    }

    #[test]
    fn a_circular_clip_path_cuts_the_group() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                clip_path: Some(gpui::ResolvedClipPath::Ellipse {
                    center: gpui::Point::new(20., 20.),
                    radii: gpui::Size {
                        width: 12.,
                        height: 12.,
                    },
                }),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        let image = render(&mut scene);
        assert_color(&image, 20, 20, [255, 0, 0]);
        assert_color(&image, 20, 30, [255, 0, 0]);
        assert!(is_cleared(&image, 2, 2));
        assert!(is_cleared(&image, 20, 34));
        assert!(is_cleared(&image, 31, 31));
    }

    #[test]
    fn a_polygon_clip_path_follows_its_edges() {
        let triangle = gpui::ResolvedClipPath::Polygon {
            contours: vec![vec![
                gpui::Point::new(20., 4.),
                gpui::Point::new(36., 36.),
                gpui::Point::new(4., 36.),
            ]],
            even_odd: false,
        };
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                clip_path: Some(triangle),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        let image = render(&mut scene);
        assert_color(&image, 20, 25, [255, 0, 0]);
        assert_color(&image, 12, 33, [255, 0, 0]);
        assert!(is_cleared(&image, 6, 10));
        assert!(is_cleared(&image, 34, 10));
        assert!(is_cleared(&image, 20, 2));
    }

    #[test]
    fn a_polygon_of_two_contours_has_a_hole_and_no_seam() {
        let square = |from: f32, to: f32| {
            vec![
                gpui::Point::new(from, from),
                gpui::Point::new(to, from),
                gpui::Point::new(to, to),
                gpui::Point::new(from, to),
            ]
        };
        let ring = gpui::ResolvedClipPath::Polygon {
            contours: vec![square(4., 36.), square(14., 26.)],
            even_odd: true,
        };
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                clip_path: Some(ring),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        let image = render(&mut scene);
        assert_color(&image, 8, 20, [255, 0, 0]);
        assert!(is_cleared(&image, 20, 20));
        // Between the corners of the two squares: an edge joining them would halve the coverage here.
        assert_color(&image, 9, 9, [255, 0, 0]);
        assert_color(&image, 30, 30, [255, 0, 0]);
    }

    #[test]
    fn a_rounded_clip_path_rounds_the_group() {
        let mut scene = groups_scene();
        group(
            &mut scene,
            GroupEffect {
                clip_path: Some(gpui::ResolvedClipPath::RoundedRect {
                    bounds: full_bounds(),
                    corner_radii: CornerRadii::from(Corners::all(ScaledPixels(16.))),
                }),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        let image = render(&mut scene);
        assert!(is_cleared(&image, 1, 1));
        assert_color(&image, 20, 1, [255, 0, 0]);
        assert_color(&image, 20, 20, [255, 0, 0]);
    }

    #[test]
    fn an_elliptical_clip_path_clips_the_group_where_the_hit_test_does() {
        let mut scene = groups_scene();
        let radii = elliptical_radii();
        group(
            &mut scene,
            GroupEffect {
                clip_path: Some(gpui::ResolvedClipPath::RoundedRect {
                    bounds: full_bounds(),
                    corner_radii: radii,
                }),
                ..GroupEffect::default()
            },
            &[solid(0., 0., SIZE, SIZE, 0xff0000)],
        );
        let image = render(&mut scene);
        assert_the_shader_draws_the_hit_test_shape(&image, radii);
    }

    fn shadow(blur_radius: f32, radii: CornerRadii<ScaledPixels>) -> gpui::Shadow {
        gpui::Shadow {
            order: 0,
            blur_radius: ScaledPixels(blur_radius),
            bounds: full_bounds(),
            corner_radii: radii.x,
            corner_radii_y: radii.y,
            content_mask: window_mask(),
            color: gpui::red(),
            element_bounds: Bounds::default(),
            element_corner_radii: Corners::default(),
            element_corner_radii_y: Corners::default(),
            inset: 0,
            pad: 0,
            transformation: gpui::TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
        }
    }

    #[test]
    fn a_faded_group_keeps_the_blur_of_its_shadow_beyond_the_rectangle() {
        let rectangle = Bounds::new(
            point(ScaledPixels(14.), ScaledPixels(14.)),
            size(ScaledPixels(12.), ScaledPixels(12.)),
        );
        let paint = |scene: &mut Scene, opacity: f32, faded: bool| {
            let mut halo = shadow(4., CornerRadii::default());
            halo.bounds = rectangle;
            halo.element_bounds = rectangle;
            halo.color = gpui::red().opacity(if faded { 1. } else { opacity });
            let mut fill = solid(14., 14., 12., 12., 0xff0000);
            if !faded {
                fill.background = gpui::red().opacity(opacity).into();
            }
            scene.insert_primitive(halo);
            scene.insert_primitive(fill);
        };
        let mut grouped = groups_scene();
        grouped.start_group(
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        paint(&mut grouped, 0.5, true);
        grouped.end_group();
        let mut flat = Scene::default();
        paint(&mut flat, 0.5, false);

        let grouped = render(&mut grouped);
        let flat = render(&mut flat);
        // The tail of the shadow reaches 12 pixels out; these are 2, 6 and 10 pixels from the
        // rectangle, beside it and off its corner.
        for (x, y) in [
            (12, 20),
            (8, 20),
            (4, 20),
            (20, 12),
            (20, 8),
            (20, 4),
            (28, 20),
            (20, 28),
            (10, 10),
            (30, 30),
        ] {
            let (grouped, flat) = (grouped.get_pixel(x, y).0, flat.get_pixel(x, y).0);
            assert!(
                grouped
                    .iter()
                    .zip(flat)
                    .all(|(grouped, flat)| grouped.abs_diff(flat) <= 8),
                "pixel ({x}, {y}) is {grouped:?} in the group, {flat:?} with no group"
            );
        }
        assert!(
            flat.get_pixel(8, 20).0[3] > 20,
            "the shadow is there to compare"
        );
    }

    #[test]
    fn a_hard_shadow_with_elliptical_corners_has_the_shape_of_the_hit_test() {
        let mut scene = Scene::default();
        scene.insert_primitive(shadow(0., elliptical_radii()));
        let image = render(&mut scene);
        assert_the_shader_draws_the_hit_test_shape(&image, elliptical_radii());
    }

    #[test]
    fn a_blurred_shadow_follows_an_elliptical_corner() {
        // In the corner, the 16 x 8 ellipse covers more than the circle of radius 16 and less than
        // the square.
        let red_at_corner = |radii| {
            let mut scene = Scene::default();
            scene.insert_primitive(shadow(2., radii));
            render(&mut scene).get_pixel(4, 4).0[0]
        };
        let square = red_at_corner(CornerRadii::default());
        let circle = red_at_corner(CornerRadii::from(Corners::all(ScaledPixels(16.))));
        let ellipse = red_at_corner(CornerRadii {
            x: Corners::all(ScaledPixels(16.)),
            y: Corners::all(ScaledPixels(8.)),
        });
        assert!(
            circle + 8 < ellipse && ellipse + 8 < square,
            "{circle} < {ellipse} < {square}"
        );
    }

    #[test]
    fn a_huge_element_with_a_huge_blur_renders_without_exceeding_the_texture_limit() {
        let mut scene = groups_scene();
        stripes(&mut scene);
        let huge = Bounds::new(
            point(ScaledPixels(-1.0e7), ScaledPixels(-1.0e7)),
            size(ScaledPixels(2.0e7), ScaledPixels(2.0e7)),
        );
        let blur = gpui::FilterFunction::Blur(px(1.0e9)).resolve(1.);
        let mut content = solid(0., 0., 1.0e7, 1.0e7, 0xff0000);
        content.bounds = huge;
        scene.start_group(
            GroupEffect {
                filters: vec![blur],
                backdrop_filters: vec![blur],
                reference: huge,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.insert_primitive(content);
        scene.end_group();
        let image = render(&mut scene);
        // The backdrop is the stripes averaged over the window, under a faint red.
        let pixel = image.get_pixel(20, 20).0;
        assert!(
            pixel[0] > 100 && pixel[1] > 80 && pixel[1] < 160,
            "{pixel:?}"
        );
    }

    #[test]
    fn a_backdrop_blur_repeats_the_edge_of_a_copy_that_does_not_fill_its_texture() {
        // 28 by 28 is padded to a 32 by 32 texture, which must not leak into the blur.
        let mut scene = groups_scene();
        scene.insert_primitive(solid(0., 0., SIZE, SIZE, 0xffffff));
        let region = Bounds::new(
            point(ScaledPixels(6.), ScaledPixels(6.)),
            size(ScaledPixels(28.), ScaledPixels(28.)),
        );
        scene.start_group(
            GroupEffect {
                backdrop_filters: vec![gpui::FilterFunction::Blur(px(6.)).resolve(1.)],
                reference: region,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.end_group();
        let image = render(&mut scene);
        for (x, y) in [(6, 6), (33, 33), (20, 6), (6, 33), (20, 20)] {
            assert_color(&image, x, y, [255, 255, 255]);
        }
    }

    #[test]
    fn a_group_is_clipped_by_the_content_mask_it_was_opened_under() {
        let mut scene = groups_scene();
        let mask = ContentMask {
            bounds: Bounds::new(
                point(ScaledPixels(0.), ScaledPixels(0.)),
                size(ScaledPixels(20.), ScaledPixels(40.)),
            ),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        };
        scene.start_group(
            filtered(vec![gpui::FilterFunction::Blur(px(1.))]),
            mask,
            None,
        );
        let mut inside = solid(0., 0., SIZE, SIZE, 0xff0000);
        inside.content_mask = mask;
        scene.insert_primitive(inside);
        scene.end_group();
        let image = render(&mut scene);
        assert_color(&image, 5, 20, [255, 0, 0]);
        assert!(is_cleared(&image, 30, 20));
    }

    fn clip_mask(
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        radius: (f32, f32),
    ) -> ContentMask<gpui::Pixels> {
        ContentMask::rounded(
            Bounds::new(point(px(x), px(y)), size(px(width), px(height))),
            gpui::CornerRadii {
                x: Corners::all(px(radius.0)),
                y: Corners::all(px(radius.1)),
            },
        )
    }

    /// The pixels of a red quad covering the target, clipped by `parent` and `child` the way
    /// `Window::with_exact_content_mask` paints them when `grouped`, and by the approximate
    /// `intersect` of the two otherwise.
    fn clipped_by_two(
        parent: &ContentMask<gpui::Pixels>,
        child: &ContentMask<gpui::Pixels>,
        grouped: bool,
    ) -> image::RgbaImage {
        let mut scene = groups_scene();
        let mut red = solid(0., 0., SIZE, SIZE, 0xff0000);
        if grouped {
            let effect = GroupEffect {
                exact_clip: true,
                ..GroupEffect::default()
            };
            red.content_mask = child.scale(1.);
            scene.start_group(effect, parent.scale(1.), None);
            scene.insert_primitive(red);
            scene.end_group();
        } else {
            red.content_mask = parent.intersect(child).scale(1.);
            scene.insert_primitive(red);
        }
        render(&mut scene)
    }

    /// The pixels whose centre is clearly inside or outside both masks (not within a pixel of
    /// an edge of either), with whether they are inside.
    fn unambiguous_pixels(
        parent: &ContentMask<gpui::Pixels>,
        child: &ContentMask<gpui::Pixels>,
    ) -> Vec<(u32, u32, bool)> {
        let inside = |x: f32, y: f32| {
            let at = point(px(x), px(y));
            parent.contains(&at) && child.contains(&at)
        };
        let mut pixels = Vec::new();
        for y in 0..SIZE as u32 {
            for x in 0..SIZE as u32 {
                let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
                let here = inside(cx, cy);
                let steady = [
                    (-1., 0.),
                    (1., 0.),
                    (0., -1.),
                    (0., 1.),
                    (-1., -1.),
                    (1., 1.),
                    (1., -1.),
                    (-1., 1.),
                ]
                .iter()
                .all(|(dx, dy)| inside(cx + dx, cy + dy) == here);
                if steady {
                    pixels.push((x, y, here));
                }
            }
        }
        pixels
    }

    /// How many unambiguous pixels the image gets wrong.
    fn wrong_pixels(
        image: &image::RgbaImage,
        parent: &ContentMask<gpui::Pixels>,
        child: &ContentMask<gpui::Pixels>,
    ) -> Vec<(u32, u32)> {
        unambiguous_pixels(parent, child)
            .into_iter()
            .filter(|(x, y, inside)| {
                let [red, green, blue, _] = image.get_pixel(*x, *y).0;
                let painted = red > 245 && green < 10 && blue < 10;
                let cleared = red < 10 && green < 10 && blue < 10;
                if *inside { !painted } else { !cleared }
            })
            .map(|(x, y, _)| (x, y))
            .collect()
    }

    #[test]
    fn a_child_clip_cutting_the_parents_rounded_corner_is_exact_in_a_group() {
        // The child's square corner at (3, 3) lies in the part of the corner the parent rounds
        // away, so one rounded rectangle cannot be the intersection.
        let parent = clip_mask(0., 0., 40., 40., (18., 18.));
        let child = clip_mask(3., 3., 34., 34., (0., 0.));
        assert!(!child.intersection_is_exact(&parent));

        let approximate = clipped_by_two(&parent, &child, false);
        assert!(
            !wrong_pixels(&approximate, &parent, &child).is_empty(),
            "the approximate intersection was expected to bleed at the corner"
        );
        assert!(!is_cleared(&approximate, 3, 3));

        let exact = clipped_by_two(&parent, &child, true);
        assert_eq!(wrong_pixels(&exact, &parent, &child), vec![]);
        assert!(is_cleared(&exact, 3, 3));
        assert!(is_cleared(&exact, 36, 36));
        assert_color(&exact, 8, 8, [255, 0, 0]);
        assert_color(&exact, 20, 20, [255, 0, 0]);
    }

    #[test]
    fn a_rounded_child_clip_crossing_the_parents_arc_is_exact_in_a_group() {
        let parent = clip_mask(0., 0., 40., 40., (16., 16.));
        let child = clip_mask(2., 2., 36., 36., (8., 8.));
        assert!(!child.intersection_is_exact(&parent));
        let exact = clipped_by_two(&parent, &child, true);
        assert_eq!(wrong_pixels(&exact, &parent, &child), vec![]);
    }

    #[test]
    fn mixed_elliptical_corners_at_a_shared_corner_are_exact_in_a_group() {
        let parent = clip_mask(0., 0., 40., 40., (18., 6.));
        let child = clip_mask(0., 0., 40., 40., (6., 18.));
        assert!(!child.intersection_is_exact(&parent));

        let approximate = clipped_by_two(&parent, &child, false);
        assert!(
            !wrong_pixels(&approximate, &parent, &child).is_empty(),
            "the larger radius per axis was expected to cut more than the intersection"
        );

        let exact = clipped_by_two(&parent, &child, true);
        assert_eq!(wrong_pixels(&exact, &parent, &child), vec![]);
    }

    #[test]
    fn an_exact_pair_paints_the_same_with_or_without_a_group() {
        for (parent, child) in [
            (
                clip_mask(0., 0., 40., 40., (16., 16.)),
                clip_mask(8., 8., 24., 24., (0., 0.)),
            ),
            (
                clip_mask(0., 0., 40., 40., (16., 16.)),
                clip_mask(0., 0., 40., 40., (6., 6.)),
            ),
            (
                clip_mask(0., 0., 40., 40., (0., 0.)),
                clip_mask(5., 5., 30., 30., (0., 0.)),
            ),
        ] {
            assert!(child.intersection_is_exact(&parent));
            let plain = clipped_by_two(&parent, &child, false);
            let grouped = clipped_by_two(&parent, &child, true);
            assert_eq!(wrong_pixels(&plain, &parent, &child), vec![]);
            assert_eq!(wrong_pixels(&grouped, &parent, &child), vec![]);
            // The edges are antialiased the same way in both, within a rounding step.
            let worst = plain
                .pixels()
                .zip(grouped.pixels())
                .flat_map(|(plain, grouped)| (0..3).map(|i| plain.0[i].abs_diff(grouped.0[i])))
                .max()
                .unwrap();
            assert!(
                worst <= 24,
                "the group changed an edge pixel by {worst}/255"
            );
        }
    }

    #[test]
    fn background_clip_text_shows_the_fill_only_through_the_glyphs() {
        let mut renderer = MetalHeadlessRenderer::new();
        let atlas = gpui::PlatformHeadlessRenderer::sprite_atlas(&renderer);
        let tile = atlas
            .get_or_insert_with(
                &gpui::AtlasKey::Svg(gpui::RenderSvgParams {
                    path: "solid".into(),
                    size: size(DevicePixels(16), DevicePixels(16)),
                }),
                &mut || {
                    Ok(Some((
                        size(DevicePixels(16), DevicePixels(16)),
                        vec![255u8; 256].into(),
                    )))
                },
            )
            .expect("the atlas takes the tile")
            .expect("the tile exists");

        let mut scene = groups_scene();
        let region = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(SIZE), ScaledPixels(SIZE)),
        );
        scene.start_text_clip();
        scene.start_group(
            GroupEffect {
                text_mask: true,
                reference: region,
                ..GroupEffect::default()
            },
            window_mask(),
            Some(region),
        );
        scene.insert_primitive(solid(0., 0., SIZE, SIZE, 0xff0000));
        scene.end_group();
        // The text itself is invisible, as with a transparent fill colour.
        scene.insert_primitive(gpui::MonochromeSprite {
            order: 0,
            pad: 0,
            bounds: Bounds::new(
                point(ScaledPixels(10.), ScaledPixels(12.)),
                size(ScaledPixels(16.), ScaledPixels(16.)),
            ),
            content_mask: window_mask(),
            color: gpui::transparent_black(),
            tile,
            transformation: gpui::TransformationMatrix::unit(),
            local_clip: ContentMask::unbounded(),
            clip_transformation: gpui::TransformationMatrix::unit(),
        });
        scene.end_text_clip();
        scene.finish();

        let image = renderer
            .render_scene_to_image(
                &scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render");
        assert_color(&image, 18, 20, [255, 0, 0]);
        assert!(is_cleared(&image, 4, 4));
        assert!(is_cleared(&image, 32, 20));
        assert!(is_cleared(&image, 18, 33));
    }

    #[test]
    fn paths_inside_a_group_are_rasterized_at_the_groups_size() {
        let mut path = gpui::Path::new(point(px(6.), px(30.)));
        path.line_to(point(px(30.), px(30.)));
        path.line_to(point(px(6.), px(6.)));
        path.line_to(point(px(6.), px(30.)));
        path.color = hex(0xff0000).into();
        path.content_mask =
            ContentMask::from_bounds(Bounds::new(point(px(0.), px(0.)), size(px(SIZE), px(SIZE))));
        let path = path.scale(1.);

        let mut scene = groups_scene();
        scene.start_group(
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.insert_primitive(solid(26., 14., 10., 10., 0x0000ff));
        scene.insert_primitive(path);
        scene.end_group();
        let image = render(&mut scene);
        assert_color(&image, 10, 26, [128, 0, 0]);
        assert_color(&image, 31, 19, [0, 0, 128]);
        assert!(is_cleared(&image, 28, 8));
    }

    fn red_triangle() -> gpui::Path<ScaledPixels> {
        let mut path = gpui::Path::new(point(px(6.), px(30.)));
        path.line_to(point(px(30.), px(30.)));
        path.line_to(point(px(6.), px(6.)));
        path.line_to(point(px(6.), px(30.)));
        path.color = hex(0xff0000).into();
        path.content_mask =
            ContentMask::from_bounds(Bounds::new(point(px(0.), px(0.)), size(px(SIZE), px(SIZE))));
        path.scale(1.)
    }

    #[test]
    fn the_path_intermediate_is_made_by_the_first_frame_that_draws_a_path() {
        use super::MetalRenderer;

        let target_size = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        let mut renderer = MetalRenderer::new_headless(Default::default());

        let mut plain = Scene::default();
        plain.insert_primitive(solid(4., 4., 10., 10., 0x0000ff));
        plain.finish();
        renderer
            .render_scene_to_image(&plain, target_size)
            .expect("a scene without a path renders");
        assert!(renderer.shared.path_intermediate().is_none());

        // A resize with none made leaves none.
        renderer.update_path_intermediate_textures(size(DevicePixels(64), DevicePixels(64)));
        assert!(renderer.shared.path_intermediate().is_none());

        let mut with_path = Scene::default();
        with_path.insert_primitive(red_triangle());
        with_path.finish();
        let image = renderer
            .render_scene_to_image(&with_path, target_size)
            .expect("a scene with a path renders");
        assert_color(&image, 10, 26, [255, 0, 0]);
        let intermediate = renderer
            .shared
            .path_intermediate()
            .expect("the frame that drew a path made the intermediate");
        assert_eq!(intermediate.texture.width(), SIZE as u64);

        // Once made it is kept and follows the size.
        renderer.update_path_intermediate_textures(size(DevicePixels(64), DevicePixels(64)));
        let resized = renderer
            .shared
            .path_intermediate()
            .expect("a resize keeps the intermediate");
        assert_eq!(resized.texture.width(), 64);
        renderer
            .render_scene_to_image(&plain, target_size)
            .expect("a scene without a path renders");
        assert!(renderer.shared.path_intermediate().is_some());
    }

    /// A shadow, an underline, a path and an effect group: what a window draws with pipelines that
    /// are built on first use or by the prewarm, not with the eager ones.
    fn deferred_pipelines_scene() -> Scene {
        let mut scene = groups_scene();
        let mut halo = shadow(0., CornerRadii::default());
        halo.bounds = Bounds::new(
            point(ScaledPixels(28.), ScaledPixels(28.)),
            size(ScaledPixels(10.), ScaledPixels(10.)),
        );
        scene.insert_primitive(halo);
        let mut line = underline(0, (2., 34., 20., 4.), gpui::TransformationMatrix::unit());
        line.color = hex(0x00ff00);
        scene.insert_primitive(line);
        scene.insert_primitive(red_triangle());
        scene.start_group(
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        // Two overlapping quads: a lone one would take the fade itself and need no group.
        scene.insert_primitive(solid(26., 14., 10., 10., 0x0000ff));
        scene.insert_primitive(solid(30., 18., 8., 8., 0x0000ff));
        scene.end_group();
        scene.finish();
        scene
    }

    fn assert_deferred_pipelines_scene_pixels(image: &image::RgbaImage) {
        assert_color(image, 33, 33, [255, 0, 0]);
        assert_color(image, 12, 35, [0, 255, 0]);
        assert_color(image, 10, 26, [255, 0, 0]);
        assert_color(image, 31, 19, [0, 0, 128]);
    }

    #[test]
    fn pipelines_are_built_by_the_first_frame_that_uses_them() {
        use super::MetalRenderer;

        let scene = deferred_pipelines_scene();
        let target_size = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        let mut renderer = MetalRenderer::new_headless_without_prewarm();
        assert!(renderer.shared.deferred_pipelines.built().is_empty());

        let first = renderer
            .render_scene_to_image(&scene, target_size)
            .expect("scene should render");
        // The scene has a shadow, an underline, a path and a fading group with no filters, masks
        // or backdrop; nothing else is built.
        assert_eq!(
            renderer.shared.deferred_pipelines.built(),
            [
                "paths_rasterization",
                "path_sprites",
                "shadows",
                "underlines",
                "composite"
            ]
        );
        assert_deferred_pipelines_scene_pixels(&first);

        // A second renderer, drawn with after its prewarm has built everything.
        let mut warmed = MetalRenderer::new_headless_without_prewarm();
        warmed.shared.deferred_pipelines.prewarm();
        assert_eq!(warmed.shared.deferred_pipelines.built().len(), 11);
        let second = warmed
            .render_scene_to_image(&scene, target_size)
            .expect("scene should render");
        assert_eq!(first.as_raw(), second.as_raw());
    }

    #[test]
    fn a_frame_drawn_while_a_prewarm_runs_on_another_thread_draws_the_same_pixels() {
        use super::MetalRenderer;
        use std::sync::Barrier;

        let scene = deferred_pipelines_scene();
        let target_size = size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32));
        let mut warmed = MetalRenderer::new_headless_without_prewarm();
        warmed.shared.deferred_pipelines.prewarm();
        let expected = warmed
            .render_scene_to_image(&scene, target_size)
            .expect("scene should render");

        let mut renderer = MetalRenderer::new_headless_without_prewarm();
        let pipelines = renderer.shared.deferred_pipelines.clone();
        let start = Barrier::new(2);
        let drawn = std::thread::scope(|scope| {
            let prewarm = scope.spawn(|| {
                start.wait();
                pipelines.prewarm();
            });
            start.wait();
            let drawn = renderer
                .render_scene_to_image(&scene, target_size)
                .expect("scene should render");
            prewarm.join().expect("the prewarm builds every pipeline");
            drawn
        });
        assert_eq!(renderer.shared.deferred_pipelines.built().len(), 11);
        assert_eq!(drawn.as_raw(), expected.as_raw());
        assert_deferred_pipelines_scene_pixels(&drawn);
    }

    /// Run with `cargo test -p gpui_apple --release --features test-support -- --ignored --nocapture
    /// frame_cost`. Prints encoders, CPU encode time and GPU time per frame for a window full of
    /// rows that are effect groups.
    #[test]
    #[ignore]
    fn frame_cost_of_many_effect_groups() {
        use super::{MetalRenderer, encoders_opened};
        use objc::{msg_send, sel, sel_impl};
        use std::time::Instant;

        const WIDTH: i32 = 2880;
        const HEIGHT: i32 = 1800;
        let rows_scene = |effect: &dyn Fn() -> GroupEffect| {
            let mut scene = groups_scene();
            let mask = ContentMask {
                bounds: Bounds::new(
                    point(ScaledPixels(0.), ScaledPixels(0.)),
                    size(ScaledPixels(WIDTH as f32), ScaledPixels(HEIGHT as f32)),
                ),
                corner_radii: Corners::default(),
                corner_radii_y: Corners::default(),
            };
            let solid = |x, y, width, height, color| Quad {
                content_mask: mask,
                ..solid(x, y, width, height, color)
            };
            for row in 0..50 {
                let y = row as f32 * 36.;
                scene.insert_primitive(solid(0., y, 2880., 2., 0x202020));
                scene.start_group(effect(), mask, None);
                scene.insert_primitive(solid(20., y + 4., 2800., 28., 0x3355aa));
                scene.insert_primitive(solid(40., y + 8., 400., 20., 0xffffff));
                scene.end_group();
            }
            scene.finish();
            scene
        };
        let cases: [(&str, Box<dyn Fn() -> GroupEffect>); 2] = [
            (
                "50 rows opacity .8",
                Box::new(|| GroupEffect {
                    opacity: 0.8,
                    ..GroupEffect::default()
                }),
            ),
            (
                "50 rows blur 4",
                Box::new(|| filtered(vec![gpui::FilterFunction::Blur(px(4.))])),
            ),
        ];
        for (name, effect) in &cases {
            let scene = rows_scene(effect.as_ref());
            let mut renderer = MetalRenderer::new_headless(Default::default());
            let target_size = size(DevicePixels(WIDTH), DevicePixels(HEIGHT));
            renderer.update_path_intermediate_textures(target_size);
            let descriptor = metal::TextureDescriptor::new();
            descriptor.set_width(WIDTH as u64);
            descriptor.set_height(HEIGHT as u64);
            descriptor.set_pixel_format(metal::MTLPixelFormat::BGRA8Unorm);
            descriptor.set_usage(
                metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead,
            );
            descriptor.set_storage_mode(metal::MTLStorageMode::Private);
            let target = renderer.device.new_texture(&descriptor);
            let (mut cpu, mut gpu, mut encoders) = (0., 0., 0);
            const FRAMES: usize = 30;
            for frame in 0..FRAMES + 3 {
                let before = encoders_opened();
                let started = Instant::now();
                let command_buffer = renderer
                    .render_frame(&scene, &target, target_size)
                    .expect("scene renders");
                command_buffer.commit();
                let encode = started.elapsed().as_secs_f64() * 1e3;
                command_buffer.wait_until_completed();
                if frame >= 3 {
                    let start: f64 = unsafe { msg_send![&*command_buffer, GPUStartTime] };
                    let end: f64 = unsafe { msg_send![&*command_buffer, GPUEndTime] };
                    cpu += encode;
                    gpu += (end - start) * 1e3;
                    encoders += encoders_opened() - before;
                }
            }
            println!(
                "{name}: encoders/frame {}, cpu {:.2} ms, gpu {:.2} ms, pool {:.1} MB",
                encoders / FRAMES as u64,
                cpu / FRAMES as f64,
                gpu / FRAMES as f64,
                renderer.texture_pool.bytes() as f64 / 1e6
            );
        }
    }

    /// Overlapping translucent groups with plain quads between them, over a plain quad.
    fn interleaved_scene() -> Scene {
        let mut scene = groups_scene();
        scene.insert_primitive(solid(0., 0., 30., 30., 0x0000ff));
        group(
            &mut scene,
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            &[
                solid(10., 10., 20., 20., 0xff0000),
                solid(12., 12., 4., 4., 0xff0000),
            ],
        );
        scene.insert_primitive(solid(15., 15., 10., 10., 0x00ff00));
        group(
            &mut scene,
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            &[
                solid(20., 20., 15., 15., 0xffffff),
                solid(21., 21., 3., 3., 0xffffff),
            ],
        );
        scene.insert_primitive(solid(28., 28., 8., 8., 0xffff00));
        scene
    }

    fn assert_interleaved_order(image: &image::RgbaImage) {
        // The first group over the plain quad under it.
        assert_color(image, 12, 26, [128, 0, 128]);
        // The plain quad after the first group covers it outright.
        assert_color(image, 17, 17, [0, 255, 0]);
        // The second group over that plain quad, and over the plain quad under it, and over
        // both groups' overlap.
        assert_color(image, 22, 22, [128, 255, 128]);
        assert_color(image, 26, 26, [192, 128, 192]);
        // The second group over nothing, and the plain quad after it over the group.
        assert_color(image, 33, 22, [128, 128, 128]);
        assert_color(image, 32, 32, [255, 255, 0]);
    }

    #[test]
    fn groups_and_plain_quads_land_in_paint_order() {
        let image = render(&mut interleaved_scene());
        assert_interleaved_order(&image);
    }

    #[test]
    fn paint_order_holds_when_group_textures_are_drawn_a_few_at_a_time() {
        // A budget below one group draws one group's textures per pass over the target, so
        // every group ends the target's encoder and the next pass loads what is drawn so far.
        let mut scene = interleaved_scene();
        scene.finish();
        let mut renderer = MetalHeadlessRenderer::new();
        renderer.renderer.group_texture_budget = 1;
        let image = renderer
            .render_scene_to_image(
                &scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render");
        assert_interleaved_order(&image);
    }

    #[test]
    fn a_batch_of_groups_composites_in_one_pass_over_the_target() {
        use super::encoders_opened;
        let mut scene = groups_scene();
        for column in 0..8 {
            group(
                &mut scene,
                GroupEffect {
                    opacity: 0.5,
                    ..GroupEffect::default()
                },
                &[
                    solid(column as f32 * 5., 0., 4., 30., 0xff0000),
                    solid(column as f32 * 5., 10., 4., 4., 0x0000ff),
                ],
            );
        }
        scene.finish();
        let mut renderer = MetalHeadlessRenderer::new();
        let before = encoders_opened();
        renderer
            .render_scene_to_image(
                &scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render");
        // One pass per group's texture and one over the target for all of them. Ending the
        // target's pass for each group would take two passes per group.
        assert_eq!(encoders_opened() - before, 8 + 1);
    }

    #[test]
    fn a_pool_drops_the_oldest_textures_over_its_byte_budget() {
        let mut pool = super::TexturePool::new(1000, 4 * 100 * 100 * 3);
        for texture in 0..5 {
            pool.put(texture, 100, 100);
            pool.end_frame();
        }
        assert_eq!(pool.bytes(), 4 * 100 * 100 * 3);
        // The newest are kept.
        let mut kept: Vec<_> = (0..3).filter_map(|_| pool.take(100, 100)).collect();
        kept.sort();
        assert_eq!(kept, [2, 3, 4]);
    }

    #[test]
    fn a_pool_drops_textures_that_sit_idle() {
        let mut pool = super::TexturePool::new(3, u64::MAX);
        pool.put("stale", 64, 64);
        for _ in 0..3 {
            pool.end_frame();
        }
        assert_eq!(pool.take(64, 64), Some("stale"));
        pool.put("stale", 64, 64);
        for _ in 0..5 {
            pool.end_frame();
        }
        assert_eq!(pool.bytes(), 0);
        assert_eq!(pool.take(64, 64), None);
    }

    #[test]
    fn a_pool_hands_out_only_the_size_asked_for_and_the_newest_of_it() {
        let mut pool = super::TexturePool::new(30, u64::MAX);
        pool.put("old", 64, 64);
        pool.end_frame();
        pool.put("other size", 96, 64);
        pool.put("new", 64, 64);
        assert_eq!(pool.take(64, 64), Some("new"));
        assert_eq!(pool.take(64, 64), Some("old"));
        assert_eq!(pool.take(64, 64), None);
    }

    #[test]
    fn a_resizing_element_goes_through_few_texture_sizes() {
        use super::texture_size_class;
        let classes: std::collections::BTreeSet<_> = (100..=1500).map(texture_size_class).collect();
        assert!(classes.len() <= 56, "{} classes", classes.len());
        for extent in 1..=16384u32 {
            let class = texture_size_class(extent);
            assert!(class >= extent && class <= 16384);
            // Never more than an eighth bigger than what it holds, past the smallest step.
            assert!(class - extent < (extent / 8).max(32), "{extent} -> {class}");
        }
    }

    /// Pool size after a filtered element resizes through 60 frames.
    #[test]
    #[ignore]
    fn pool_bytes_after_a_filtered_element_resizes() {
        use super::MetalRenderer;
        const WIDTH: i32 = 2880;
        const HEIGHT: i32 = 1800;
        let mut renderer = MetalRenderer::new_headless(Default::default());
        let target_size = size(DevicePixels(WIDTH), DevicePixels(HEIGHT));
        renderer.update_path_intermediate_textures(target_size);
        let descriptor = metal::TextureDescriptor::new();
        descriptor.set_width(WIDTH as u64);
        descriptor.set_height(HEIGHT as u64);
        descriptor.set_pixel_format(metal::MTLPixelFormat::BGRA8Unorm);
        descriptor
            .set_usage(metal::MTLTextureUsage::RenderTarget | metal::MTLTextureUsage::ShaderRead);
        descriptor.set_storage_mode(metal::MTLStorageMode::Private);
        let target = renderer.device.new_texture(&descriptor);
        let mask = ContentMask {
            bounds: Bounds::new(
                point(ScaledPixels(0.), ScaledPixels(0.)),
                size(ScaledPixels(WIDTH as f32), ScaledPixels(HEIGHT as f32)),
            ),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        };
        let mut peak = 0;
        for frame in 0..60 {
            // From a small box to nearly the whole window, a few pixels per frame in each axis.
            let width = 200. + frame as f32 * 44.;
            let height = 150. + frame as f32 * 27.;
            let mut scene = groups_scene();
            scene.start_group(
                filtered(vec![gpui::FilterFunction::Blur(px(6.))]),
                mask,
                None,
            );
            scene.insert_primitive(Quad {
                content_mask: mask,
                ..solid(0., 0., width, height, 0x3355aa)
            });
            scene.end_group();
            scene.finish();
            let command_buffer = renderer
                .render_frame(&scene, &target, target_size)
                .expect("scene renders");
            command_buffer.commit();
            command_buffer.wait_until_completed();
            peak = peak.max(renderer.texture_pool.bytes());
        }
        println!(
            "pool after 60 frames {:.1} MB, peak {:.1} MB",
            renderer.texture_pool.bytes() as f64 / 1e6,
            peak as f64 / 1e6
        );
    }
    fn matrix(values: [f32; 6]) -> gpui::TransformationMatrix {
        gpui::TransformationMatrix::from_css(values)
    }

    /// A rotation of `degrees` around `center`, as a quad's matrix in device pixels.
    fn rotation_around(degrees: f32, center: (f32, f32)) -> gpui::TransformationMatrix {
        let (sin, cos) = degrees.to_radians().sin_cos();
        matrix([
            cos,
            sin,
            -sin,
            cos,
            center.0 - (cos * center.0 - sin * center.1),
            center.1 - (sin * center.0 + cos * center.1),
        ])
    }

    fn rounded_box(x: f32, y: f32, side: f32, radius: f32, color: u32) -> Quad {
        Quad {
            corner_radii: Corners::all(ScaledPixels(radius)),
            ..solid(x, y, side, side, color)
        }
    }

    fn assert_images_match(actual: &image::RgbaImage, expected: &image::RgbaImage) {
        for (x, y, pixel) in actual.enumerate_pixels() {
            let other = expected.get_pixel(x, y);
            for channel in 0..4 {
                assert!(
                    pixel.0[channel].abs_diff(other.0[channel]) <= 2,
                    "pixel ({x}, {y}) is {:?} and not {:?}",
                    pixel.0,
                    other.0
                );
            }
        }
    }

    #[test]
    fn a_rotated_rounded_quad_fills_its_center_and_not_the_corners_of_its_bounds() {
        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: rotation_around(45., (20., 20.)),
            ..rounded_box(10., 10., 20., 6., 0xff0000)
        });
        let image = render(&mut scene);
        assert_eq!(dominant_channel(&image, 20, 20), "red");
        assert_eq!(dominant_channel(&image, 20, 11), "red");
        assert_eq!(dominant_channel(&image, 12, 20), "red");
        for (x, y) in [(11, 11), (28, 11), (11, 28), (28, 28), (20, 6), (7, 20)] {
            assert!(is_cleared(&image, x, y), "pixel ({x}, {y}) should be empty");
        }
    }

    #[test]
    fn a_translated_quad_matches_the_quad_drawn_at_the_offset() {
        let framed = |x: f32, y: f32, transformation| Quad {
            content_mask: window_mask(),
            border_widths: Edges::all(ScaledPixels(2.)),
            border_colors: Edges::all(hex(0x0000ff)),
            transformation,
            ..rounded_box(x, y, 14., 5., 0xff0000)
        };
        let mut moved = Scene::default();
        moved.insert_primitive(framed(5., 5., matrix([1., 0., 0., 1., 9., 6.])));
        let mut placed = Scene::default();
        placed.insert_primitive(framed(14., 11., gpui::TransformationMatrix::unit()));
        assert_images_match(&render(&mut moved), &render(&mut placed));
    }

    #[test]
    fn a_local_clip_cuts_a_rotated_quad_along_its_own_axes() {
        let mut scene = Scene::default();
        let mut clip = window_mask();
        clip.bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(20.), ScaledPixels(40.)),
        );
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: rotation_around(45., (20., 20.)),
            local_clip: clip,
            ..rounded_box(10., 10., 20., 0., 0xff0000)
        });
        let image = render(&mut scene);
        // The local left half of the quad is the half above the anti-diagonal.
        assert_eq!(dominant_channel(&image, 17, 17), "red");
        assert!(is_cleared(&image, 23, 23));
    }

    #[test]
    fn a_window_mask_cuts_a_rotated_quad_in_the_window() {
        let mut scene = Scene::default();
        let mut mask = window_mask();
        mask.bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(20.), ScaledPixels(40.)),
        );
        scene.insert_primitive(Quad {
            content_mask: mask,
            transformation: rotation_around(45., (20., 20.)),
            ..rounded_box(10., 10., 20., 0., 0xff0000)
        });
        let image = render(&mut scene);
        assert_eq!(dominant_channel(&image, 18, 20), "red");
        assert!(is_cleared(&image, 22, 20));
    }

    #[test]
    fn a_scaled_quad_has_antialiased_edges_at_its_own_resolution() {
        let mut scene = Scene::default();
        // 10 by 10 scaled by 1.5 covers 15 pixels, 1 to 16 from the corner at 1.
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: matrix([1.5, 0., 0., 1.5, 1., 1.]),
            ..rounded_box(0., 0., 10., 0., 0xffffff)
        });
        let image = render(&mut scene);
        assert_eq!(image.get_pixel(8, 8).0[0], 255);
        let edge = image.get_pixel(16, 8).0[0];
        assert!(edge == 0, "the box ends at 16: {edge}");
        let half = {
            let mut scene = Scene::default();
            scene.insert_primitive(Quad {
                content_mask: window_mask(),
                transformation: matrix([1.5, 0., 0., 1.5, 1.5, 1.]),
                ..rounded_box(0., 0., 10., 0., 0xffffff)
            });
            render(&mut scene).get_pixel(1, 8).0[0]
        };
        assert!((100..160).contains(&half), "half covered: {half}");
    }

    #[test]
    fn a_translated_shadow_matches_the_shadow_drawn_at_the_offset() {
        let element = |x: f32| {
            Bounds::new(
                point(ScaledPixels(x), ScaledPixels(x)),
                size(ScaledPixels(12.), ScaledPixels(12.)),
            )
        };
        let radii = CornerRadii {
            x: Corners::all(ScaledPixels(3.)),
            y: Corners::default(),
        };
        for blur in [0., 4.] {
            let drawn = |x: f32, transformation| gpui::Shadow {
                bounds: element(x),
                element_bounds: Bounds::new(
                    point(ScaledPixels(x + 3.), ScaledPixels(x + 3.)),
                    size(ScaledPixels(6.), ScaledPixels(6.)),
                ),
                element_corner_radii: radii.x,
                transformation,
                ..shadow(blur, radii)
            };
            let mut moved = Scene::default();
            moved.insert_primitive(drawn(6., matrix([1., 0., 0., 1., 8., 8.])));
            let mut placed = Scene::default();
            placed.insert_primitive(drawn(14., gpui::TransformationMatrix::unit()));
            assert_images_match(&render(&mut moved), &render(&mut placed));
        }
    }

    fn render_in(renderer: &mut MetalHeadlessRenderer, scene: &mut Scene) -> image::RgbaImage {
        scene.finish();
        renderer
            .render_scene_to_image(
                scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render")
    }

    fn white_image(renderer: &MetalHeadlessRenderer, id: usize) -> gpui::AtlasTile {
        atlas_image(renderer, id, 1, 1, pixels(&[OPAQUE_WHITE]))
    }

    /// A monochrome tile whose alpha differs from texel to texel.
    fn ramp_tile(renderer: &MetalHeadlessRenderer, name: &str) -> gpui::AtlasTile {
        let bytes: Vec<u8> = (0..64u32).map(|texel| (texel * 4 + 3) as u8).collect();
        gpui::PlatformHeadlessRenderer::sprite_atlas(renderer)
            .get_or_insert_with(
                &gpui::AtlasKey::Svg(gpui::RenderSvgParams {
                    path: name.to_string().into(),
                    size: size(DevicePixels(8), DevicePixels(8)),
                }),
                &mut || {
                    Ok(Some((
                        size(DevicePixels(8), DevicePixels(8)),
                        bytes.clone().into(),
                    )))
                },
            )
            .expect("the atlas takes the tile")
            .expect("the tile exists")
    }

    fn glyph_sprite(
        tile: gpui::AtlasTile,
        at: (f32, f32),
        transformation: gpui::TransformationMatrix,
    ) -> gpui::MonochromeSprite {
        gpui::MonochromeSprite {
            order: 0,
            pad: 0,
            bounds: Bounds::new(
                point(ScaledPixels(at.0), ScaledPixels(at.1)),
                size(ScaledPixels(8.), ScaledPixels(8.)),
            ),
            content_mask: window_mask(),
            color: hex(0xff0000),
            tile,
            transformation,
            local_clip: ContentMask::unbounded(),
            clip_transformation: gpui::TransformationMatrix::unit(),
        }
    }

    fn lit(image: &image::RgbaImage, x: u32, y: u32) -> bool {
        image.get_pixel(x, y).0[..3]
            .iter()
            .any(|&channel| channel > 200)
    }

    fn lit_pixels(image: &image::RgbaImage) -> usize {
        image
            .pixels()
            .filter(|pixel| pixel.0[..3].iter().any(|&channel| channel > 127))
            .count()
    }

    #[test]
    fn a_translated_glyph_sprite_matches_the_one_drawn_at_the_offset() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = ramp_tile(&renderer, "ramp");
        let mut moved = Scene::default();
        moved.insert_primitive(glyph_sprite(
            tile,
            (5., 4.),
            matrix([1., 0., 0., 1., 9., 7.]),
        ));
        let mut placed = Scene::default();
        placed.insert_primitive(glyph_sprite(
            tile,
            (14., 11.),
            gpui::TransformationMatrix::unit(),
        ));
        let moved = render_in(&mut renderer, &mut moved);
        assert_images_match(&moved, &render_in(&mut renderer, &mut placed));
        assert!(
            moved.pixels().any(|pixel| pixel.0[0] > 40),
            "the sprite is drawn"
        );
    }

    #[test]
    fn a_translated_image_matches_the_one_drawn_at_the_offset() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = atlas_image(
            &renderer,
            1,
            2,
            2,
            pixels(&[OPAQUE_WHITE, OPAQUE_BLACK, OPAQUE_BLACK, OPAQUE_WHITE]),
        );
        let rounded = |at: (f32, f32), transformation| gpui::PolychromeSprite {
            corner_radii: Corners::all(ScaledPixels(5.)),
            transformation,
            ..image_sprite(tile, (at.0, at.1, 12., 12.), window_mask())
        };
        let mut moved = Scene::default();
        moved.insert_primitive(rounded((4., 6.), matrix([1., 0., 0., 1., 8., 5.])));
        let mut placed = Scene::default();
        placed.insert_primitive(rounded((12., 11.), gpui::TransformationMatrix::unit()));
        assert_images_match(
            &render_in(&mut renderer, &mut moved),
            &render_in(&mut renderer, &mut placed),
        );
    }

    #[test]
    fn a_rotated_image_with_rounded_corners_fills_its_center_and_not_the_corner_of_its_bounds() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = white_image(&renderer, 1);
        let mut scene = Scene::default();
        scene.insert_primitive(gpui::PolychromeSprite {
            corner_radii: Corners::all(ScaledPixels(6.)),
            transformation: rotation_around(45., (20., 20.)),
            ..image_sprite(tile, (10., 10., 20., 20.), window_mask())
        });
        let image = render_in(&mut renderer, &mut scene);
        assert!(lit(&image, 20, 20));
        assert!(lit(&image, 20, 10), "inside the rounded tip");
        assert!(lit(&image, 12, 20));
        // The corners of the unrotated bounds and the tips the radius rounds off.
        for (x, y) in [(11, 11), (28, 11), (11, 28), (28, 28), (20, 6), (7, 20)] {
            assert!(is_cleared(&image, x, y), "pixel ({x}, {y}) should be empty");
        }
    }

    #[test]
    fn a_scaled_image_covers_twice_the_area_at_twice_the_size() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = white_image(&renderer, 1);
        let mut plain = Scene::default();
        plain.insert_primitive(image_sprite(tile, (4., 4., 8., 8.), window_mask()));
        let mut scaled = Scene::default();
        scaled.insert_primitive(gpui::PolychromeSprite {
            transformation: matrix([2., 0., 0., 2., 0., 0.]),
            ..image_sprite(tile, (4., 4., 8., 8.), window_mask())
        });
        let plain = render_in(&mut renderer, &mut plain);
        let scaled = render_in(&mut renderer, &mut scaled);
        assert_eq!(lit_pixels(&plain), 64);
        assert_eq!(lit_pixels(&scaled), 256);
        assert!(lit(&scaled, 8, 8) && lit(&scaled, 23, 23));
        assert!(is_cleared(&scaled, 7, 7) && is_cleared(&scaled, 24, 24));
    }

    #[test]
    fn a_local_clip_cuts_a_rotated_image_along_its_own_axes() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = white_image(&renderer, 1);
        let mut clip = window_mask();
        clip.bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(20.), ScaledPixels(40.)),
        );
        let mut scene = Scene::default();
        scene.insert_primitive(gpui::PolychromeSprite {
            transformation: rotation_around(45., (20., 20.)),
            local_clip: clip,
            ..image_sprite(tile, (10., 10., 20., 20.), window_mask())
        });
        let image = render_in(&mut renderer, &mut scene);
        assert!(lit(&image, 17, 17));
        assert!(is_cleared(&image, 23, 23));
    }

    #[test]
    fn a_rotated_glyph_sprite_is_drawn_through_the_matrix_and_antialiased() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = gpui::PlatformHeadlessRenderer::sprite_atlas(&renderer)
            .get_or_insert_with(
                &gpui::AtlasKey::Svg(gpui::RenderSvgParams {
                    path: "solid".into(),
                    size: size(DevicePixels(16), DevicePixels(16)),
                }),
                &mut || {
                    Ok(Some((
                        size(DevicePixels(16), DevicePixels(16)),
                        vec![255u8; 256].into(),
                    )))
                },
            )
            .expect("the atlas takes the tile")
            .expect("the tile exists");
        let mut scene = Scene::default();
        scene.insert_primitive(gpui::MonochromeSprite {
            bounds: Bounds::new(
                point(ScaledPixels(12.), ScaledPixels(12.)),
                size(ScaledPixels(16.), ScaledPixels(16.)),
            ),
            ..glyph_sprite(tile, (0., 0.), rotation_around(45., (20., 20.)))
        });
        let image = render_in(&mut renderer, &mut scene);
        assert!(lit(&image, 20, 20) && lit(&image, 20, 11) && lit(&image, 11, 20));
        for (x, y) in [(12, 12), (27, 12), (12, 27), (27, 27)] {
            assert!(is_cleared(&image, x, y), "pixel ({x}, {y}) should be empty");
        }
        // The slanted edge has partly covered pixels, which a hard-edged quad would not.
        let partial = image
            .pixels()
            .filter(|pixel| (40..215).contains(&pixel.0[0]))
            .count();
        assert!(partial > 10, "{partial} antialiased pixels");
    }

    fn underline(
        style: u32,
        bounds: (f32, f32, f32, f32),
        transformation: gpui::TransformationMatrix,
    ) -> gpui::Underline {
        gpui::Underline {
            order: 0,
            pad: 0,
            bounds: Bounds::new(
                point(ScaledPixels(bounds.0), ScaledPixels(bounds.1)),
                size(ScaledPixels(bounds.2), ScaledPixels(bounds.3)),
            ),
            content_mask: window_mask(),
            color: hex(0xff0000),
            thickness: ScaledPixels(2.),
            style,
            mark_length: ScaledPixels(3.),
            mark_period: ScaledPixels(6.),
            transformation,
            local_clip: ContentMask::unbounded(),
        }
    }

    #[test]
    fn a_translated_underline_matches_the_one_drawn_at_the_offset_in_every_shape() {
        // Solid, dotted, dashed and wavy.
        for style in 0..4 {
            let mut moved = Scene::default();
            moved.insert_primitive(underline(
                style,
                (3., 5., 24., 6.),
                matrix([1., 0., 0., 1., 7., 9.]),
            ));
            let mut placed = Scene::default();
            placed.insert_primitive(underline(
                style,
                (10., 14., 24., 6.),
                gpui::TransformationMatrix::unit(),
            ));
            assert_images_match(&render(&mut moved), &render(&mut placed));
        }
    }

    #[test]
    fn a_rotated_underline_runs_along_the_turned_axis() {
        let mut scene = Scene::default();
        scene.insert_primitive(underline(
            0,
            (8., 18., 24., 4.),
            rotation_around(90., (20., 20.)),
        ));
        let image = render(&mut scene);
        assert_eq!(dominant_channel(&image, 20, 10), "red");
        assert_eq!(dominant_channel(&image, 20, 29), "red");
        assert!(is_cleared(&image, 10, 20), "the horizontal run is gone");
        assert!(is_cleared(&image, 29, 20));
        assert!(is_cleared(&image, 24, 20), "the line is 4 wide");
    }

    #[test]
    fn a_rotated_dashed_underline_keeps_its_dashes_along_its_own_length() {
        let mut scene = Scene::default();
        let mut dashed = underline(2, (4., 18., 32., 4.), rotation_around(90., (20., 20.)));
        dashed.mark_length = ScaledPixels(4.);
        dashed.mark_period = ScaledPixels(8.);
        scene.insert_primitive(dashed);
        let image = render(&mut scene);
        // Along the line: marks at local x 0..4, 8..12, ... from its top end (y = 4).
        assert_eq!(dominant_channel(&image, 20, 6), "red");
        assert!(is_cleared(&image, 20, 10), "between two dashes");
        assert_eq!(dominant_channel(&image, 20, 14), "red");
    }

    #[test]
    fn a_rotated_element_with_opacity_composites_at_the_rotated_place() {
        let mut scene = groups_scene();
        scene.start_group(
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        // Two overlapping rotated boxes, so the group is needed to fade them as one.
        for color in [0xff0000, 0xff0000] {
            scene.insert_primitive(Quad {
                content_mask: window_mask(),
                transformation: rotation_around(45., (20., 20.)),
                ..rounded_box(10., 10., 20., 0., color)
            });
        }
        scene.end_group();
        let image = render(&mut scene);
        let center = image.get_pixel(20, 20).0[0] as i32;
        assert!(
            (center - 128).abs() <= 4,
            "half faded once, not twice: {center}"
        );
        for (x, y) in [(11, 11), (28, 11), (11, 28), (28, 28)] {
            assert!(is_cleared(&image, x, y), "pixel ({x}, {y}) should be empty");
        }
        assert!(
            image.get_pixel(20, 8).0[0] > 20,
            "the tip of the diamond is at the top"
        );
    }

    #[test]
    fn a_rotated_image_in_a_mask_masks_where_the_turned_image_is() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = white_image(&renderer, 1);
        let turned = gpui::PolychromeSprite {
            transformation: rotation_around(45., (20., 20.)),
            ..image_sprite(tile, (10., 10., 20., 20.), window_mask())
        };
        let image = through_image_mask(
            &mut renderer,
            vec![sprites_of(
                vec![turned],
                MaskMode::Alpha,
                MaskComposite::Add,
            )],
        );
        assert_mask(&image, 20, 20, 1.);
        assert_mask(&image, 20, 12, 1.);
        assert_mask(&image, 11, 11, 0.);
        assert_mask(&image, 28, 28, 0.);
    }

    #[test]
    fn a_clip_path_polygon_in_window_space_cuts_a_rotated_group() {
        let mut scene = groups_scene();
        let diamond = gpui::ResolvedClipPath::Polygon {
            contours: vec![vec![
                gpui::Point::new(20., 6.),
                gpui::Point::new(34., 20.),
                gpui::Point::new(20., 34.),
                gpui::Point::new(6., 20.),
            ]],
            even_odd: false,
        };
        scene.start_group(
            GroupEffect {
                clip_path: Some(diamond),
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: rotation_around(10., (20., 20.)),
            ..rounded_box(2., 2., 36., 0., 0xff0000)
        });
        scene.end_group();
        let image = render(&mut scene);
        assert_eq!(dominant_channel(&image, 20, 20), "red");
        assert!(is_cleared(&image, 8, 8));
        assert!(is_cleared(&image, 32, 32));
    }

    /// A 4:2:0 pixel buffer whose luma is `luma(x, y)` and whose chroma is neutral, so the
    /// picture is a gray one that an RGBA image can hold too.
    fn gray_surface(
        width: usize,
        height: usize,
        luma: impl Fn(usize, usize) -> u8,
    ) -> core_video::pixel_buffer::CVPixelBuffer {
        use core_foundation::{base::TCFType, dictionary::CFDictionary, string::CFString};
        use core_video::pixel_buffer::{
            CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
            CVPixelBufferKeys, CVPixelBufferLockBaseAddress, CVPixelBufferUnlockBaseAddress,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        };
        // The texture cache only takes buffers an IOSurface backs.
        let io_surface: CFDictionary<CFString, core_foundation::base::CFType> =
            CFDictionary::from_CFType_pairs(&[]);
        let options = CFDictionary::from_CFType_pairs(&[(
            CFString::from(CVPixelBufferKeys::IOSurfaceProperties),
            io_surface.as_CFType(),
        )]);
        let buffer = CVPixelBuffer::new(
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            width,
            height,
            Some(&options),
        )
        .expect("a pixel buffer");
        unsafe {
            let pointer = buffer.as_concrete_TypeRef();
            assert_eq!(CVPixelBufferLockBaseAddress(pointer, 0), 0);
            let luma_stride = CVPixelBufferGetBytesPerRowOfPlane(pointer, 0);
            let luma_plane = CVPixelBufferGetBaseAddressOfPlane(pointer, 0) as *mut u8;
            for y in 0..height {
                for x in 0..width {
                    *luma_plane.add(y * luma_stride + x) = luma(x, y);
                }
            }
            let chroma_stride = CVPixelBufferGetBytesPerRowOfPlane(pointer, 1);
            let chroma_plane = CVPixelBufferGetBaseAddressOfPlane(pointer, 1) as *mut u8;
            for y in 0..height / 2 {
                for x in 0..width {
                    *chroma_plane.add(y * chroma_stride + x) = 128;
                }
            }
            assert_eq!(CVPixelBufferUnlockBaseAddress(pointer, 0), 0);
        }
        buffer
    }

    /// Blocks of 4 px, each a luma of its own, so a wrong turn or flip shows.
    fn block_luma(x: usize, y: usize) -> u8 {
        (30 + 50 * (x / 4) + 14 * (y / 4)) as u8
    }

    fn surface(
        buffer: core_video::pixel_buffer::CVPixelBuffer,
        bounds: (f32, f32, f32, f32),
        transformation: gpui::TransformationMatrix,
        local_clip: ContentMask<ScaledPixels>,
    ) -> gpui::PaintSurface {
        gpui::PaintSurface {
            order: 0,
            bounds: Bounds::new(
                point(ScaledPixels(bounds.0), ScaledPixels(bounds.1)),
                size(ScaledPixels(bounds.2), ScaledPixels(bounds.3)),
            ),
            content_mask: window_mask(),
            transformation,
            local_clip,
            image_buffer: buffer,
        }
    }

    /// The image the surface's pixels are, drawn as a sprite through the same matrix.
    fn gray_image_sprite(
        renderer: &MetalHeadlessRenderer,
        id: usize,
        bounds: (f32, f32, f32, f32),
        transformation: gpui::TransformationMatrix,
        local_clip: ContentMask<ScaledPixels>,
    ) -> gpui::PolychromeSprite {
        let mut bgra = Vec::new();
        for y in 0..16 {
            for x in 0..16 {
                let luma = block_luma(x, y);
                bgra.extend([luma, luma, luma, 255]);
            }
        }
        let tile = atlas_image(renderer, id, 16, 16, bgra);
        gpui::PolychromeSprite {
            nearest_neighbor: false.into(),
            transformation,
            local_clip,
            ..image_sprite(tile, bounds, window_mask())
        }
    }

    fn render_with(renderer: &mut MetalHeadlessRenderer, mut scene: Scene) -> image::RgbaImage {
        scene.finish();
        renderer
            .render_scene_to_image(
                &scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render")
    }

    fn assert_pictures_agree(surface: &image::RgbaImage, image: &image::RgbaImage) {
        let worst = surface
            .enumerate_pixels()
            .map(|(x, y, pixel)| {
                let other = image.get_pixel(x, y);
                (0..3)
                    .map(|channel| pixel.0[channel].abs_diff(other.0[channel]))
                    .max()
                    .unwrap()
            })
            .max()
            .unwrap();
        assert!(worst <= 4, "the pictures differ by up to {worst}");
    }

    #[test]
    fn a_rotated_surface_is_the_rotated_image_of_its_pixels() {
        let mut renderer = MetalHeadlessRenderer::new();
        let bounds = (8., 8., 24., 24.);
        let turn = rotation_around(30., (20., 20.));

        let mut with_surface = groups_scene();
        with_surface.insert_primitive(surface(
            gray_surface(16, 16, block_luma),
            bounds,
            turn,
            ContentMask::unbounded(),
        ));
        let from_surface = render_with(&mut renderer, with_surface);

        let mut with_image = groups_scene();
        with_image.insert_primitive(gray_image_sprite(
            &renderer,
            1,
            bounds,
            turn,
            ContentMask::unbounded(),
        ));
        let from_image = render_with(&mut renderer, with_image);

        // The picture is turned, and not the box around it.
        assert!(
            is_cleared(&from_surface, 4, 4),
            "{:?}",
            from_surface.get_pixel(4, 4)
        );
        assert!(is_cleared(&from_surface, 35, 35));
        assert!(!is_cleared(&from_surface, 20, 20));
        assert_pictures_agree(&from_surface, &from_image);
    }

    #[test]
    fn the_local_clip_of_a_rotated_surface_cuts_it_in_its_own_space() {
        let mut renderer = MetalHeadlessRenderer::new();
        let bounds = (8., 8., 24., 24.);
        let turn = rotation_around(30., (20., 20.));
        // The left half of the picture.
        let clip = ContentMask {
            bounds: Bounds::new(
                point(ScaledPixels(0.), ScaledPixels(0.)),
                size(ScaledPixels(20.), ScaledPixels(SIZE)),
            ),
            corner_radii: Corners::default(),
            corner_radii_y: Corners::default(),
        };

        let mut with_surface = groups_scene();
        with_surface.insert_primitive(surface(
            gray_surface(16, 16, block_luma),
            bounds,
            turn,
            clip,
        ));
        let from_surface = render_with(&mut renderer, with_surface);

        let mut whole = groups_scene();
        whole.insert_primitive(surface(
            gray_surface(16, 16, block_luma),
            bounds,
            turn,
            ContentMask::unbounded(),
        ));
        let uncut = render_with(&mut renderer, whole);

        let mut with_image = groups_scene();
        with_image.insert_primitive(gray_image_sprite(&renderer, 1, bounds, turn, clip));
        let from_image = render_with(&mut renderer, with_image);

        // Turned 30 degrees, the cut runs along the line through the centre that the picture's
        // right half lies beyond: a point on each side of it.
        let (sin, cos) = 30f32.to_radians().sin_cos();
        let beyond = |distance: f32| ((20. + distance * cos) as u32, (20. + distance * sin) as u32);
        let (kept_x, kept_y) = beyond(-6.);
        let (cut_x, cut_y) = beyond(6.);
        assert!(!is_cleared(&from_surface, kept_x, kept_y));
        assert!(!is_cleared(&uncut, cut_x, cut_y));
        assert!(
            is_cleared(&from_surface, cut_x, cut_y),
            "{:?}",
            from_surface.get_pixel(cut_x, cut_y)
        );
        assert_pictures_agree(&from_surface, &from_image);
    }

    #[test]
    fn a_rotated_backdrop_blurs_only_inside_its_rotated_rounded_box() {
        let mut scene = groups_scene();
        stripes(&mut scene);
        scene.start_group(
            GroupEffect {
                backdrop_filters: vec![gpui::FilterFunction::Blur(px(4.)).resolve(1.)],
                reference: Bounds::new(
                    point(ScaledPixels(8.), ScaledPixels(12.)),
                    size(ScaledPixels(24.), ScaledPixels(16.)),
                ),
                reference_radii: CornerRadii::from(Corners::all(ScaledPixels(6.))),
                reference_transformation: rotation_around(40., (20., 20.)),
                ..GroupEffect::default()
            },
            window_mask(),
            None,
        );
        scene.end_group();
        let image = render(&mut scene);
        let brightness = |x: u32, y: u32| image.get_pixel(x, y).0[0] as i32;
        let sharp = |x: u32, y: u32| brightness(x, y) > 250 || brightness(x, y) < 5;
        // The centre is blurred.
        assert!(
            (100..155).contains(&brightness(20, 20)),
            "{}",
            brightness(20, 20)
        );
        // Along the long axis, turned 40 degrees: inside the end of the box and 4 px beyond it.
        let (sin, cos) = 40f32.to_radians().sin_cos();
        let along = |distance: f32| {
            (
                (20. + distance * cos).round() as u32,
                (20. + distance * sin).round() as u32,
            )
        };
        let (x, y) = along(9.);
        assert!(
            (100..155).contains(&brightness(x, y)),
            "{}",
            brightness(x, y)
        );
        let (x, y) = along(15.);
        assert!(sharp(x, y), "{}", brightness(x, y));
        // The corners of the box around the turned one, which a bounding box would have blurred.
        for (x, y) in [(10, 10), (30, 10), (10, 30), (30, 30)] {
            assert!(sharp(x, y), "({x}, {y}) is {}", brightness(x, y));
        }
        // Outside the box nothing is blurred.
        assert!(sharp(2, 20) && sharp(37, 20));
    }

    #[test]
    fn a_blur_along_one_axis_leaves_the_other_alone() {
        let blur = |x: f32, y: f32| {
            let mut scene = groups_scene();
            stripes(&mut scene);
            scene.start_group(
                GroupEffect {
                    backdrop_filters: vec![gpui::ResolvedFilter::Blur { x, y }],
                    reference: full_bounds(),
                    ..GroupEffect::default()
                },
                window_mask(),
                None,
            );
            scene.end_group();
            render(&mut scene)
        };
        // The stripes are vertical, so a blur along x runs them together and one along y changes nothing.
        let along_x = blur(4., 0.);
        assert!((100..155).contains(&(along_x.get_pixel(20, 20).0[0] as i32)));
        let along_y = blur(0., 4.);
        let value = along_y.get_pixel(20, 20).0[0] as i32;
        let neighbour = along_y.get_pixel(22, 20).0[0] as i32;
        assert!((value - neighbour).abs() > 200, "{value} {neighbour}");
    }

    /// A plane seen with perspective, in device pixels: `W = 1 + g (x - cx) + h (y - cy)`, the
    /// point `(cx, cy)` staying where it is.
    fn perspective_about(center: (f32, f32), g: f32, h: f32) -> gpui::TransformationMatrix {
        let shift = |sign: f32| matrix([1., 0., 0., 1., sign * center.0, sign * center.1]);
        shift(1.)
            .compose(gpui::TransformationMatrix {
                rows: [[1., 0., 0.], [0., 1., 0.], [g, h, 1.]],
            })
            .compose(shift(-1.))
    }

    /// What a CPU makes of a scene drawn through `matrix`: each pixel is the average of 8 by 8 samples,
    /// each taken by mapping the sample back through the matrix's inverse into the primitive's own space
    /// and asking `shade` for the color there (`None` outside the primitive, black on screen).
    fn reference_through(
        matrix: &gpui::TransformationMatrix,
        shade: impl Fn(f32, f32) -> Option<[f32; 3]>,
    ) -> image::RgbaImage {
        const SUBSAMPLES: u32 = 8;
        let inverse = matrix.inverse().expect("the matrix can be inverted");
        let mut image = image::RgbaImage::new(SIZE as u32, SIZE as u32);
        for y in 0..SIZE as u32 {
            for x in 0..SIZE as u32 {
                let mut total = [0f32; 3];
                for sub_y in 0..SUBSAMPLES {
                    for sub_x in 0..SUBSAMPLES {
                        let window_x = x as f32 + (sub_x as f32 + 0.5) / SUBSAMPLES as f32;
                        let window_y = y as f32 + (sub_y as f32 + 0.5) / SUBSAMPLES as f32;
                        let Some([local_x, local_y]) = inverse.project(window_x, window_y) else {
                            continue;
                        };
                        if let Some(color) = shade(local_x, local_y) {
                            for channel in 0..3 {
                                total[channel] += color[channel];
                            }
                        }
                    }
                }
                let samples = (SUBSAMPLES * SUBSAMPLES) as f32;
                image.put_pixel(
                    x,
                    y,
                    image::Rgba([
                        (total[0] / samples * 255.).round() as u8,
                        (total[1] / samples * 255.).round() as u8,
                        (total[2] / samples * 255.).round() as u8,
                        255,
                    ]),
                );
            }
        }
        image
    }

    /// The antialiasing of a transformed primitive is a distance from the edge with a step at the
    /// edge for the pixels centred inside, and the reference is an area: along an edge the two differ
    /// by up to half, more at a corner. Anywhere a pixel is wholly in or out, they agree, so a seam or a gap shows.
    fn assert_matches_reference(actual: &image::RgbaImage, reference: &image::RgbaImage) {
        let (mut difference, mut area_actual, mut area_reference) = (0u64, 0u64, 0u64);
        for (x, y, pixel) in actual.enumerate_pixels() {
            let expected = reference.get_pixel(x, y);
            for channel in 0..3 {
                let (value, wanted) = (pixel.0[channel], expected.0[channel]);
                let edge = (3..253).contains(&wanted);
                let allowed = if edge { 170 } else { 40 };
                assert!(
                    value.abs_diff(wanted) <= allowed,
                    "pixel ({x}, {y}) is {:?}, the reference has {:?}",
                    pixel.0,
                    expected.0
                );
                difference += u64::from(value.abs_diff(wanted));
                area_actual += u64::from(value);
                area_reference += u64::from(wanted);
            }
        }
        let pixels = u64::from(SIZE as u32 * SIZE as u32 * 3);
        assert!(
            difference / pixels <= 5,
            "the mean error is {} of 255",
            difference / pixels
        );
        assert!(
            area_actual.abs_diff(area_reference) * 100 <= area_reference * 8,
            "the lit area is {area_actual} and the reference's {area_reference}"
        );
    }

    fn inside_rounded_rect(x: f32, y: f32, rect: (f32, f32, f32, f32), radius: f32) -> bool {
        let (left, top, width, height) = rect;
        let from_center = (
            (x - (left + width / 2.)).abs(),
            (y - (top + height / 2.)).abs(),
        );
        let corner = (
            from_center.0 - (width / 2. - radius),
            from_center.1 - (height / 2. - radius),
        );
        if corner.0 > radius || corner.1 > radius {
            return false;
        }
        corner.0 <= 0. || corner.1 <= 0. || corner.0.hypot(corner.1) <= radius
    }

    #[test]
    fn a_quad_under_perspective_matches_the_cpu_reference() {
        let matrix = perspective_about((20., 20.), 0.04, 0.012);
        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: matrix,
            ..solid(10., 10., 20., 20., 0xff0000)
        });
        let reference = reference_through(&matrix, |x, y| {
            ((10. ..30.).contains(&x) && (10. ..30.).contains(&y)).then_some([1., 0., 0.])
        });
        let image = render(&mut scene);
        assert_matches_reference(&image, &reference);
        // The near side, where the plane is larger, covers more than the far one does.
        assert!(image.get_pixel(4, 20).0[0] > 200 && image.get_pixel(26, 20).0[0] > 200);
        assert!(is_cleared(&image, 2, 20) && is_cleared(&image, 33, 20));
    }

    #[test]
    fn a_rounded_bordered_quad_under_perspective_matches_the_cpu_reference() {
        let matrix = perspective_about((20., 20.), -0.03, 0.025);
        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: matrix,
            border_widths: Edges::all(ScaledPixels(3.)),
            border_colors: Edges::all(hex(0x0000ff)),
            ..rounded_box(8., 9., 24., 8., 0xff0000)
        });
        let reference = reference_through(&matrix, |x, y| {
            if !inside_rounded_rect(x, y, (8., 9., 24., 24.), 8.) {
                return None;
            }
            // The inner edge of the border: the box shrunk by its width, its radius by the same.
            Some(if inside_rounded_rect(x, y, (11., 12., 18., 18.), 5.) {
                [1., 0., 0.]
            } else {
                [0., 0., 1.]
            })
        });
        assert_matches_reference(&render(&mut scene), &reference);
    }

    #[test]
    fn an_image_under_perspective_is_mapped_as_the_plane_is_not_as_the_screen_is() {
        let mut renderer = MetalHeadlessRenderer::new();
        // Black left half, white right half: where the middle falls tells the two mappings apart.
        let tile = atlas_image(&renderer, 1, 2, 1, pixels(&[OPAQUE_BLACK, OPAQUE_WHITE]));
        let matrix = perspective_about((20., 20.), 0.04, 0.);
        let mut scene = Scene::default();
        scene.insert_primitive(gpui::PolychromeSprite {
            transformation: matrix,
            ..image_sprite(tile, (10., 10., 20., 20.), window_mask())
        });
        let reference = reference_through(&matrix, |x, y| {
            ((10. ..30.).contains(&x) && (10. ..30.).contains(&y)).then(|| {
                let level = if x < 20. { 0. } else { 1. };
                [level; 3]
            })
        });
        let image = render_in(&mut renderer, &mut scene);
        assert_matches_reference(&image, &reference);
        // The middle of the plane is at window x = 20, but the middle of the screen
        // footprint is at about 15 (the plane is larger on the left): that is where a
        // texture mapped in the screen would put it.
        assert!(
            image.get_pixel(18, 20).0[0] < 60,
            "{:?}",
            image.get_pixel(18, 20)
        );
        assert!(
            image.get_pixel(22, 20).0[0] > 200,
            "{:?}",
            image.get_pixel(22, 20)
        );
    }

    #[test]
    fn a_glyph_sprite_under_perspective_matches_the_cpu_reference() {
        let mut renderer = MetalHeadlessRenderer::new();
        let tile = ramp_tile(&renderer, "perspective-ramp");
        let matrix = perspective_about((20., 20.), 0.025, -0.02);
        let mut scene = Scene::default();
        scene.insert_primitive(gpui::MonochromeSprite {
            bounds: Bounds::new(
                point(ScaledPixels(12.), ScaledPixels(12.)),
                size(ScaledPixels(16.), ScaledPixels(16.)),
            ),
            transformation: matrix,
            ..glyph_sprite(tile, (12., 12.), gpui::TransformationMatrix::unit())
        });
        // The ramp's alpha steps by 4 per texel in row-major order of 8 by 8, which the linear sampler
        // blends: texel centres sit at (i + 0.5) / 8 of the sprite.
        let alpha = |u: f32, v: f32| {
            let at = |x: i32, y: i32| (x.clamp(0, 7) + 8 * y.clamp(0, 7)) as f32 * 4. + 3.;
            let (x, y) = (u * 8. - 0.5, v * 8. - 0.5);
            let (x0, y0) = (x.floor(), y.floor());
            let (fx, fy) = (x - x0, y - y0);
            let (x0, y0) = (x0 as i32, y0 as i32);
            (at(x0, y0) * (1. - fx) * (1. - fy)
                + at(x0 + 1, y0) * fx * (1. - fy)
                + at(x0, y0 + 1) * (1. - fx) * fy
                + at(x0 + 1, y0 + 1) * fx * fy)
                / 255.
        };
        let reference = reference_through(&matrix, |x, y| {
            ((12. ..28.).contains(&x) && (12. ..28.).contains(&y))
                .then(|| [alpha((x - 12.) / 16., (y - 12.) / 16.), 0., 0.])
        });
        assert_matches_reference(&render_in(&mut renderer, &mut scene), &reference);
    }

    #[test]
    fn a_quad_half_behind_the_eye_draws_only_the_part_in_front() {
        // W = 1 - (x - 10) / 30: the plane is at the horizon at x = 40 and behind the eye after it.
        let matrix = perspective_about((10., 20.), -1. / 30., 0.);
        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: matrix,
            ..solid(10., 10., 60., 20., 0xff0000)
        });
        let reference = reference_through(&matrix, |x, y| {
            ((10. ..70.).contains(&x) && (10. ..30.).contains(&y)).then_some([1., 0., 0.])
        });
        let image = render_in(&mut MetalHeadlessRenderer::new(), &mut scene);
        // The part behind the eye is not mirrored onto the screen, and the part in front is
        // stretched towards the horizon, to the right edge.
        assert_matches_reference(&image, &reference);
        assert!(image.get_pixel(38, 20).0[0] > 200);
    }
    /// What a CPU makes of a plane `rect` (left, top, width, height) drawn through a 4x4 matrix in device
    /// pixels: the corners go through the 4x4 as CSS defines it, `(X, Y, Z, W)` to `(X / W, Y / W)`, and each
    /// pixel is the share of its 8 by 8 samples inside the convex quad they make. Unlike
    /// [`reference_through`] it does not go through the matrix's inverse nor through its flattening.
    fn reference_of_4x4(matrix: &gpui::Matrix3d, rect: (f32, f32, f32, f32)) -> image::RgbaImage {
        const SUBSAMPLES: u32 = 8;
        let (left, top, width, height) = rect;
        let corners: Vec<[f32; 2]> = [
            (left, top),
            (left + width, top),
            (left + width, top + height),
            (left, top + height),
        ]
        .iter()
        .map(|(x, y)| {
            matrix
                .project(*x, *y, 0.)
                .expect("the corners are in front of the eye")
        })
        .collect();
        let inside = |x: f32, y: f32| {
            let signs: Vec<f32> = (0..4)
                .map(|index| {
                    let (from, to) = (corners[index], corners[(index + 1) % 4]);
                    (to[0] - from[0]) * (y - from[1]) - (to[1] - from[1]) * (x - from[0])
                })
                .collect();
            signs.iter().all(|sign| *sign >= 0.) || signs.iter().all(|sign| *sign <= 0.)
        };
        let mut image = image::RgbaImage::new(SIZE as u32, SIZE as u32);
        for y in 0..SIZE as u32 {
            for x in 0..SIZE as u32 {
                let mut lit = 0;
                for sub_y in 0..SUBSAMPLES {
                    for sub_x in 0..SUBSAMPLES {
                        let at_x = x as f32 + (sub_x as f32 + 0.5) / SUBSAMPLES as f32;
                        let at_y = y as f32 + (sub_y as f32 + 0.5) / SUBSAMPLES as f32;
                        lit += u32::from(inside(at_x, at_y));
                    }
                }
                let red = (lit as f32 / (SUBSAMPLES * SUBSAMPLES) as f32 * 255.).round() as u8;
                image.put_pixel(x, y, image::Rgba([red, 0, 0, 255]));
            }
        }
        image
    }

    fn drawn_through_4x4(matrix: &gpui::Matrix3d, rect: (f32, f32, f32, f32)) -> image::RgbaImage {
        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            content_mask: window_mask(),
            transformation: matrix.flatten(),
            ..solid(rect.0, rect.1, rect.2, rect.3, 0xff0000)
        });
        render(&mut scene)
    }

    fn about_in_3d(center: (f32, f32), matrix: gpui::Matrix3d) -> gpui::Matrix3d {
        gpui::Matrix3d::translate(center.0, center.1, 0.)
            .compose(matrix)
            .compose(gpui::Matrix3d::translate(-center.0, -center.1, 0.))
    }

    #[test]
    fn a_quad_turned_about_y_under_a_perspective_is_where_the_4x4_puts_it() {
        // rotateY(60deg) about the middle of a 20 square, seen from 50 pixels away along its center.
        let matrix = gpui::Matrix3d::perspective_about(50., 20., 20.).compose(about_in_3d(
            (20., 20.),
            gpui::Matrix3d::rotate(0., 1., 0., 60f32.to_radians()),
        ));
        let rect = (10., 10., 20., 20.);
        let image = drawn_through_4x4(&matrix, rect);
        assert_matches_reference(&image, &reference_of_4x4(&matrix, rect));
        // The left edge came toward the viewer and is the taller one.
        let column_height = |x: u32| {
            (0..SIZE as u32)
                .filter(|y| image.get_pixel(x, *y).0[0] > 128)
                .count()
        };
        assert!(
            column_height(15) > column_height(23),
            "{} {}",
            column_height(15),
            column_height(23)
        );
    }

    #[test]
    fn a_quad_moved_toward_the_viewer_is_larger_about_the_perspective_origin() {
        // 15 toward an eye 60 away: 4/3 as large, growing from the point the eye looks at.
        let rect = (14., 14., 12., 12.);
        for origin in [(20., 20.), (8., 30.)] {
            let matrix = gpui::Matrix3d::perspective_about(60., origin.0, origin.1)
                .compose(gpui::Matrix3d::translate(0., 0., 15.));
            let image = drawn_through_4x4(&matrix, rect);
            assert_matches_reference(&image, &reference_of_4x4(&matrix, rect));
            let left = matrix.project(14., 14., 0.).unwrap();
            assert!(
                (left[0] - (origin.0 + (14. - origin.0) * 4. / 3.)).abs() < 1e-3,
                "{left:?}"
            );
        }
    }

    #[test]
    fn two_planes_of_a_3d_context_flatten_once() {
        // A plane turned 35 about x inside one turned 40 about y: the 4x4s multiply, then the primitive is
        // flattened; flattening the parent first would put the child somewhere else.
        let parent = about_in_3d(
            (20., 20.),
            gpui::Matrix3d::rotate(0., 1., 0., 40f32.to_radians()),
        );
        let child = about_in_3d(
            (20., 20.),
            gpui::Matrix3d::rotate(1., 0., 0., 35f32.to_radians()),
        );
        let matrix = gpui::Matrix3d::perspective_about(70., 20., 20.)
            .compose(parent)
            .compose(child);
        let rect = (9., 9., 22., 22.);
        let image = drawn_through_4x4(&matrix, rect);
        assert_matches_reference(&image, &reference_of_4x4(&matrix, rect));
        let flattened_first = gpui::Matrix3d::perspective_about(70., 20., 20.)
            .compose(gpui::Matrix3d::from_2d(&parent.flatten()))
            .compose(child);
        let other = matrix.project(31., 31., 0.).unwrap();
        let apart = flattened_first.project(31., 31., 0.).unwrap();
        assert!((other[1] - apart[1]).abs() > 0.5, "{other:?} {apart:?}");
    }

    fn render_orders(scene: &mut Scene, orders: gpui::OrderRange) -> image::RgbaImage {
        scene.finish();
        let mut renderer = MetalHeadlessRenderer::new();
        renderer
            .renderer
            .render_scene_to_image_in(
                scene,
                orders,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render")
    }

    /// [`render_orders`] on a target that starts out transparent, as a layer above a native surface does.
    fn render_orders_over_transparent(
        scene: &mut Scene,
        orders: gpui::OrderRange,
    ) -> image::RgbaImage {
        scene.finish();
        let mut renderer = MetalRenderer::new_internal(
            MetalRenderer::create_device(),
            None,
            false,
            Arc::new(Mutex::new(InstanceBufferPool::default())),
        );
        renderer
            .render_scene_to_image_in(
                scene,
                orders,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render")
    }

    #[test]
    fn a_range_of_orders_draws_only_the_primitives_in_it() {
        // Orders: the red quad 1, the green one 2 (it overlaps the red), the blue one 1.
        let mut scene = Scene::default();
        scene.insert_primitive(solid(0., 0., 24., 24., 0xff0000));
        scene.insert_primitive(solid(12., 12., 24., 24., 0x00ff00));
        scene.insert_primitive(solid(30., 0., 8., 8., 0x0000ff));
        let below = gpui::OrderRange {
            after: 0,
            through: 1,
        };
        let above = gpui::OrderRange {
            after: 1,
            through: gpui::DrawOrder::MAX,
        };
        let past = gpui::OrderRange {
            after: 2,
            through: gpui::DrawOrder::MAX,
        };

        let image = render_orders(&mut scene, below);
        assert_color(&image, 4, 4, [255, 0, 0]);
        assert_color(&image, 34, 4, [0, 0, 255]);
        assert_color(&image, 18, 18, [255, 0, 0]);
        assert!(is_cleared(&image, 30, 30));

        let image = render_orders(&mut scene, above);
        assert_color(&image, 30, 30, [0, 255, 0]);
        assert_color(&image, 18, 18, [0, 255, 0]);
        assert!(is_cleared(&image, 4, 4));
        assert!(is_cleared(&image, 34, 4));

        let image = render_orders(&mut scene, past);
        assert!(is_cleared(&image, 30, 30));
        assert!(is_cleared(&image, 4, 4));
        let image = render_orders(&mut scene, gpui::OrderRange::ALL);
        assert_color(&image, 4, 4, [255, 0, 0]);
        assert_color(&image, 30, 30, [0, 255, 0]);
    }

    #[test]
    fn a_range_of_orders_draws_the_effect_groups_in_it_and_not_the_others() {
        // Orders: the red quad 1, the group over it 2, the blue quad over the group 3.
        let mut scene = groups_scene();
        scene.insert_primitive(solid(0., 0., 24., 24., 0xff0000));
        group(
            &mut scene,
            GroupEffect {
                opacity: 1.,
                ..GroupEffect::default()
            },
            &[solid(8., 8., 24., 24., 0x00ff00)],
        );
        scene.insert_primitive(solid(16., 16., 24., 24., 0x0000ff));
        let only_the_group = gpui::OrderRange {
            after: 1,
            through: 2,
        };

        let image = render_orders(&mut scene, only_the_group);
        assert_color(&image, 12, 12, [0, 255, 0]);
        assert!(is_cleared(&image, 2, 2));
        assert!(is_cleared(&image, 36, 36));
        let image = render_orders(
            &mut scene,
            gpui::OrderRange {
                after: 2,
                through: gpui::DrawOrder::MAX,
            },
        );
        assert_color(&image, 36, 36, [0, 0, 255]);
        assert!(is_cleared(&image, 12, 12));
    }

    /// A renderer whose target is cleared to transparent, as a window with a transparent or
    /// blurred background is.
    fn transparent_renderer() -> MetalRenderer {
        let device = MetalRenderer::create_device();
        MetalRenderer::new_sharing(
            std::rc::Rc::new(super::DeviceState::new(device)),
            None,
            false,
            Arc::new(Mutex::new(InstanceBufferPool::default())),
        )
    }

    #[test]
    fn translucent_quads_over_a_transparent_target_composite_with_source_over_alpha() {
        let half_white = Hsla {
            h: 0.,
            s: 0.,
            l: 1.,
            a: 0.5,
        };
        let mut scene = Scene::default();
        let mut left = quad(half_white, Edges::default(), 0.);
        left.order = 1;
        left.bounds.size.width = ScaledPixels(SIZE * 0.75);
        scene.insert_primitive(left);
        let mut right = quad(half_white, Edges::default(), 0.);
        right.order = 2;
        right.bounds.origin.x = ScaledPixels(SIZE * 0.25);
        right.bounds.size.width = ScaledPixels(SIZE * 0.75);
        scene.insert_primitive(right);
        scene.finish();

        let image = transparent_renderer()
            .render_scene_to_image(
                &scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render");

        let alone = image.get_pixel(2, 20).0[3] as i32;
        let overlap = image.get_pixel(20, 20).0[3] as i32;
        assert!((alone - 128).abs() <= 2, "one layer is half covered: {alone}");
        assert!(
            (overlap - 191).abs() <= 2,
            "two half layers cover three quarters (source-over), not all: {overlap}"
        );
    }

    fn plain_scene_quad(
        bounds: Bounds<ScaledPixels>,
        mask: Bounds<ScaledPixels>,
        color: Hsla,
    ) -> Quad {
        Quad {
            bounds,
            content_mask: ContentMask {
                bounds: mask,
                corner_radii: Corners::default(),
                corner_radii_y: Corners::default(),
            },
            background: color.into(),
            ..Quad::default()
        }
    }

    fn quad_runs(scene: &Scene, fold_area: f32) -> Vec<(bool, std::ops::Range<usize>)> {
        scene
            .batches()
            .filter_map(|batch| match batch {
                gpui::PrimitiveBatch::Quads(range) => Some(range),
                _ => None,
            })
            .flat_map(|range| QuadRuns::new(&scene.quads, range, fold_area))
            .map(|run| (run.plain, run.range))
            .collect()
    }

    fn render_quads(scene: &Scene, fold_area: f32, full_quads_only: bool) -> RgbaImage {
        let mut renderer = MetalHeadlessRenderer::new();
        renderer.renderer.full_quads_only = full_quads_only;
        renderer.renderer.plain_run_fold_area = fold_area;
        renderer
            .render_scene_to_image(
                scene,
                size(DevicePixels(SIZE as i32), DevicePixels(SIZE as i32)),
            )
            .expect("scene should render")
    }

    /// Plain quads of every kind of edge and colour, with rounded, bordered, gradient, moved and
    /// rounded-mask quads between them.
    fn plain_and_full_quads() -> Vec<Quad> {
        let red = gpui::hsla(0., 1., 0.5, 1.);
        let blue = gpui::hsla(0.62, 0.8, 0.45, 1.);
        let mut quads = vec![
            plain_scene_quad(full_bounds(), full_bounds(), gpui::hsla(0.6, 0.5, 0.4, 1.)),
            plain_scene_quad(
                area(3.3, 2.7, 20.4, 15.2),
                area(5.5, 4.25, 12.5, 14.75),
                gpui::hsla(0.3, 1., 0.5, 1.),
            ),
            plain_scene_quad(
                area(10.5, 10.5, 15., 12.5),
                full_bounds(),
                gpui::hsla(0.9, 0.7, 0.5, 0.4),
            ),
            plain_scene_quad(
                area(7.25, 20.75, 20.5, 9.5),
                area(9., 22., 30., 5.5),
                gpui::hsla(0.1, 1., 0.5, 0.65),
            ),
            plain_scene_quad(
                area(30., 4., 6., 30.),
                area(31.5, 0., 3., 40.),
                gpui::hsla(1., 0.5, 0.5, 1.),
            ),
            plain_scene_quad(
                area(2., 30., 8., 8.),
                full_bounds(),
                gpui::hsla(0.5, 0.5, 0.5, 0.),
            ),
        ];
        let rounded = translucent(area(6., 6., 14., 14.), gpui::hsla(0.8, 1., 0.5, 0.8), 5.);
        let mut bordered = quad(red, Edges::all(blue), 2.);
        bordered.bounds = area(12., 12., 18., 14.);
        let mut gradient = plain_scene_quad(
            area(14., 2., 22., 12.),
            full_bounds(),
            gpui::hsla(0., 0., 0., 1.),
        );
        gradient.background = gpui::linear_gradient(
            30.,
            gpui::linear_color_stop(red, 0.),
            gpui::linear_color_stop(blue, 1.),
        );
        let mut moved = plain_scene_quad(area(4., 24., 12., 12.), full_bounds(), blue);
        moved.transformation = gpui::TransformationMatrix::affine([[1., 0.], [0., 1.]], [0.4, 0.3]);
        let mut rounded_mask =
            plain_scene_quad(area(18., 18., 20., 20.), area(20., 20., 15., 15.), red);
        rounded_mask.content_mask.corner_radii = Corners::all(ScaledPixels(6.));
        quads.splice(2..2, [rounded, bordered]);
        quads.splice(6..6, [gradient, moved]);
        quads.push(rounded_mask);
        quads.push(plain_scene_quad(
            area(1.5, 1.5, 36.5, 3.5),
            full_bounds(),
            gpui::hsla(0.45, 0.9, 0.5, 1.),
        ));
        quads
    }

    fn plain_and_full_runs() -> Vec<(bool, std::ops::Range<usize>)> {
        vec![
            (true, 0..2),
            (false, 2..4),
            (true, 4..6),
            (false, 6..8),
            (true, 8..10),
            (false, 10..11),
            (true, 11..12),
        ]
    }

    #[test]
    fn the_plain_quad_pipeline_draws_the_pixels_of_the_full_one() {
        let scene = scene_of(&plain_and_full_quads());
        assert_eq!(quad_runs(&scene, 0.), plain_and_full_runs());

        assert!(
            render_quads(&scene, 0., false) == render_quads(&scene, 0., true),
            "the plain quad pipeline differs from the full one"
        );
    }

    #[test]
    fn plain_quads_in_an_effect_group_draw_the_pixels_of_the_full_pipeline() {
        let mut scene = groups_scene();
        let quads = plain_and_full_quads();
        scene.insert_primitive(quads[0]);
        group(
            &mut scene,
            GroupEffect {
                opacity: 0.5,
                ..GroupEffect::default()
            },
            &quads[1..],
        );
        scene.insert_primitive(plain_scene_quad(
            area(20., 2., 10., 6.),
            full_bounds(),
            gpui::hsla(0.2, 1., 0.5, 1.),
        ));
        scene.finish();
        assert_eq!(scene.groups.len(), 1);
        let group_runs = quad_runs(&scene.groups[0].scene, 0.);
        assert!(
            group_runs.iter().any(|run| run.0) && group_runs.iter().any(|run| !run.0),
            "the group's own scene draws both pipelines: {group_runs:?}"
        );

        assert!(
            render_quads(&scene, 0., false) == render_quads(&scene, 0., true),
            "plain quads in a group differ from the full pipeline's"
        );
    }

    fn cell(x: f32, rounded: bool) -> Quad {
        let bounds = area(x, 20., 10., 10.);
        let mut quad = plain_scene_quad(bounds, bounds, gpui::hsla(x / 100., 1., 0.5, 1.));
        if rounded {
            quad.corner_radii = Corners::all(ScaledPixels(2.));
        }
        quad
    }

    fn fill(color: Hsla) -> Quad {
        let bounds = area(0., 0., 300., 300.);
        plain_scene_quad(bounds, bounds, color)
    }

    #[test]
    fn a_small_plain_run_between_full_runs_is_folded_into_them() {
        // Small cells alternating plain and not: the first is at the edge of the batch and stays
        // plain, the rest are one draw.
        let cells: Vec<Quad> = (0..8).map(|n| cell(n as f32 * 12., n % 2 == 1)).collect();
        let scene = scene_of(&cells);
        assert_eq!(
            quad_runs(&scene, PLAIN_RUN_FOLD_AREA),
            [(true, 0..1), (false, 1..8)]
        );
        assert_eq!(
            quad_runs(&scene, 0.).len(),
            8,
            "without the fold every cell is a run"
        );
        assert!(
            render_quads(&scene, PLAIN_RUN_FOLD_AREA, false) == render_quads(&scene, 0., false),
            "the fold changes pixels"
        );

        // Large fills keep the plain pipeline (the first with the plain cell next to it, one run),
        // and the cells between them are one full run.
        let mut quads = vec![fill(gpui::hsla(0.6, 0.5, 0.4, 1.))];
        quads.extend(cells.iter().copied());
        quads.push(fill(gpui::hsla(0.3, 0.5, 0.4, 1.)));
        assert_eq!(
            quad_runs(&scene_of(&quads), PLAIN_RUN_FOLD_AREA),
            [(true, 0..2), (false, 2..9), (true, 9..10)]
        );
    }

    #[test]
    fn the_fold_rule_by_area_and_position() {
        let at = |runs: &[Quad]| quad_runs(&scene_of(runs), PLAIN_RUN_FOLD_AREA);
        let full = |x| cell(x, true);
        let small = |x| cell(x, false);
        assert_eq!(at(&[small(0.), full(12.)]), [(true, 0..1), (false, 1..2)]);
        assert_eq!(at(&[full(0.), small(12.)]), [(false, 0..1), (true, 1..2)]);
        assert_eq!(
            at(&[full(0.), fill(gpui::hsla(0.6, 0.5, 0.4, 1.)), full(12.)]),
            [(false, 0..1), (true, 1..2), (false, 2..3)],
            "a large run between full ones keeps the light pipeline"
        );

        // Its area is what is inside the content mask.
        let mut masked = fill(gpui::hsla(0.6, 0.5, 0.4, 1.));
        masked.content_mask.bounds = area(0., 0., 10., 10.);
        assert_eq!(
            at(&[full(0.), masked, full(12.)]),
            [(false, 0..3)],
            "a large quad clipped to a small area is folded"
        );

        // Two plain quads next to each other are one run, whose area is their sum.
        let half = |x| {
            let bounds = area(x, 0., 100., 100.);
            plain_scene_quad(bounds, bounds, gpui::hsla(0.5, 0.5, 0.5, 1.))
        };
        assert_eq!(
            at(&[full(0.), half(0.), half(100.), full(12.)]),
            [(false, 0..1), (true, 1..3), (false, 3..4)]
        );
        assert_eq!(
            at(&[full(0.), half(0.), full(12.)]),
            [(false, 0..3)],
            "one of the two is under the area"
        );
    }
}
