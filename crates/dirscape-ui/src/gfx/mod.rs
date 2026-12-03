//! wgpu renderer: scene pass (backdrop, treemap/sunburst, MSAA) -> blur chain -> UI pass
//! (blit, frosted-glass panels, images, text). Shared device and pipelines; per-window targets.

pub mod text;

use crate::scene::*;
use bytemuck::{Pod, Zeroable};
use glyphon::{
    Cache, ColorMode, Resolution, SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport,
};
use std::collections::HashMap;
use std::sync::Arc;
use text::{TextKey, TextShaper};
use wgpu::util::DeviceExt;

pub const MSAA: u32 = 4;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Globals {
    size: [f32; 2],
    scale: f32,
    time: f32,
    clip: [f32; 4],
    extra: [f32; 4],
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct ShapeInst {
    rect: [f32; 4],
    fill: [f32; 4],
    fill2: [f32; 4],
    border: [f32; 4],
    p: [f32; 4],
    q: [f32; 4],
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct CushionInst {
    rect: [f32; 4],
    cush: [f32; 4],
    color: [f32; 4],
    params: [f32; 4],
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct BlurParams {
    dir: [f32; 2],
    spread: f32,
    pad: f32,
}

fn shape_inst(s: &Shape) -> ShapeInst {
    let kind = match s.kind {
        ShapeKind::Solid => 0.0,
        ShapeKind::Glass => 1.0,
        ShapeKind::Shadow => 2.0,
        ShapeKind::Image => 3.0,
    };
    ShapeInst {
        rect: [s.rect.x, s.rect.y, s.rect.w.max(0.0), s.rect.h.max(0.0)],
        fill: s.fill.premul(),
        fill2: s.fill2.premul(),
        border: s.border.premul(),
        p: [s.radius, s.border_w, kind, s.aux],
        q: [s.grad[0], s.grad[1], 0.0, 0.0],
    }
}

struct DynBuf {
    buf: wgpu::Buffer,
    cap: u64,
    usage: wgpu::BufferUsages,
    label: &'static str,
}

impl DynBuf {
    fn new(device: &wgpu::Device, label: &'static str, usage: wgpu::BufferUsages) -> DynBuf {
        let cap = 4096;
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: cap,
            usage: usage | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        DynBuf { buf, cap, usage, label }
    }
    fn write(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let need = (data.len() as u64).next_multiple_of(4);
        if need > self.cap {
            let cap = need.next_power_of_two();
            self.buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: cap,
                usage: self.usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.cap = cap;
        }
        queue.write_buffer(&self.buf, 0, data);
    }
}

struct Pipelines {
    shapes_ms: wgpu::RenderPipeline,
    shapes_1x: wgpu::RenderPipeline,
    cushion: wgpu::RenderPipeline,
    arc: wgpu::RenderPipeline,
    backdrop: wgpu::RenderPipeline,
    blit: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    bgl_globals: wgpu::BindGroupLayout,
    bgl_image: wgpu::BindGroupLayout,
    bgl_blur: wgpu::BindGroupLayout,
}

struct GpuImage {
    _tex: wgpu::Texture,
    bind: wgpu::BindGroup,
    used: u64,
}

/// Device-wide state shared by every window.
pub struct Gfx {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub format: wgpu::TextureFormat,
    pipelines: Pipelines,
    sampler: wgpu::Sampler,
    nearest: wgpu::Sampler,
    images: HashMap<ImageId, GpuImage>,
    white: wgpu::BindGroup,
    _white_tex: wgpu::Texture,
    glyph_cache: Cache,
    atlas: TextAtlas,
    swash: SwashCache,
    frame: u64,
    pub adapter_name: String,
}

struct Targets {
    width: u32,
    height: u32,
    msaa: wgpu::TextureView,
    scene: wgpu::TextureView,
    h1: wgpu::TextureView,
    h2: wgpu::TextureView,
    q1: wgpu::TextureView,
    q2: wgpu::TextureView,
    /// globals + blurred scene (for glass shaders in both passes).
    bind_glass: wgpu::BindGroup,
    bind_blit: wgpu::BindGroup,
    bind_h1: wgpu::BindGroup,
    bind_h2: wgpu::BindGroup,
    bind_q1: wgpu::BindGroup,
    blur_params: [wgpu::BindGroup; 4],
    _blur_bufs: Vec<wgpu::Buffer>,
}

/// Per-window GPU state (targets and per-frame buffers).
pub struct WindowGfx {
    targets: Targets,
    globals: wgpu::Buffer,
    scene_shapes: DynBuf,
    cushions: DynBuf,
    arc_vb: DynBuf,
    arc_ib: DynBuf,
    ui_shapes: DynBuf,
    viewport: Viewport,
    text_scene: TextRenderer,
    text_ui0: TextRenderer,
    text_ui1: TextRenderer,
}

fn globals_bgl_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
    ]
}

/// The renderer does its own colour math in gamma space, so it wants a non-sRGB swapchain format.
pub fn pick_surface_format(caps: &wgpu::SurfaceCapabilities) -> wgpu::TextureFormat {
    use wgpu::TextureFormat as F;
    [F::Bgra8Unorm, F::Rgba8Unorm]
        .into_iter()
        .find(|f| caps.formats.contains(f))
        .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
        .or_else(|| caps.formats.first().copied())
        .unwrap_or(F::Bgra8Unorm)
}

impl Gfx {
    /// Create the device. `surface` (if any) constrains adapter choice.
    pub async fn new(
        instance: wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
        format_hint: Option<wgpu::TextureFormat>,
    ) -> Result<Gfx, String> {
        let mut adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: surface,
                force_fallback_adapter: false,
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string());
        if adapter.is_err() {
            adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: surface,
                    force_fallback_adapter: true,
                    ..Default::default()
                })
                .await
                .map_err(|e| e.to_string());
        }
        let adapter = adapter.map_err(|e| format!("no usable GPU adapter: {e}"))?;
        let adapter_name = adapter.get_info().name.clone();
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("dirscape"),
                ..Default::default()
            })
            .await
            .map_err(|e| format!("device: {e}"))?;
        let format = match (format_hint, surface) {
            (Some(f), _) => f,
            (None, Some(sf)) => pick_surface_format(&sf.get_capabilities(&adapter)),
            (None, None) => wgpu::TextureFormat::Rgba8Unorm,
        };
        let pipelines = Pipelines::new(&device, format);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let nearest = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let white_tex = device.create_texture_with_data(
            &queue,
            &wgpu::TextureDescriptor {
                label: Some("white"),
                size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            &[255, 255, 255, 255],
        );
        let white = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("white-bg"),
            layout: &pipelines.bgl_image,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &white_tex.create_view(&wgpu::TextureViewDescriptor::default()),
                ),
            }],
        });
        let glyph_cache = Cache::new(&device);
        let atlas = TextAtlas::with_color_mode(&device, &queue, &glyph_cache, format, ColorMode::Web);
        Ok(Gfx {
            instance,
            adapter,
            device,
            queue,
            format,
            pipelines,
            sampler,
            nearest,
            images: HashMap::new(),
            white,
            _white_tex: white_tex,
            glyph_cache,
            atlas,
            swash: SwashCache::new(),
            frame: 0,
            adapter_name,
        })
    }

    fn upload_images(&mut self, images: &[ImageData]) {
        for im in images {
            if let Some(g) = self.images.get_mut(&im.id) {
                g.used = self.frame;
                continue;
            }
            let tex = self.device.create_texture_with_data(
                &self.queue,
                &wgpu::TextureDescriptor {
                    label: Some("preview-image"),
                    size: wgpu::Extent3d { width: im.width, height: im.height, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                },
                wgpu::util::TextureDataOrder::LayerMajor,
                &im.rgba,
            );
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("preview-image-bg"),
                layout: &self.pipelines.bgl_image,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &tex.create_view(&wgpu::TextureViewDescriptor::default()),
                    ),
                }],
            });
            self.images.insert(im.id, GpuImage { _tex: tex, bind, used: self.frame });
        }
        let frame = self.frame;
        self.images.retain(|_, g| frame.saturating_sub(g.used) < 120);
    }

    /// Render `scene` into `target` (a view of the swapchain texture or an offscreen texture of
    /// `self.format`). Submits its own command buffer.
    pub fn render(
        &mut self,
        wg: &mut WindowGfx,
        shaper: &mut TextShaper,
        scene: &Scene,
        target: &wgpu::TextureView,
    ) {
        self.frame += 1;
        shaper.begin_frame();
        self.upload_images(&scene.images);
        if wg.targets.width != scene.width || wg.targets.height != scene.height {
            wg.resize(self, scene.width, scene.height);
        }
        let (w, h) = (scene.width, scene.height);
        let clip = scene.canvas_clip;
        let globals = Globals {
            size: [w as f32, h as f32],
            scale: scene.scale,
            time: scene.time,
            clip: clip.map(|(r, _)| [r.x, r.y, r.w, r.h]).unwrap_or([0.0; 4]),
            extra: [
                clip.map(|(_, r)| r).unwrap_or(0.0),
                if clip.is_some() { 1.0 } else { 0.0 },
                if scene.dark { 1.0 } else { 0.0 },
                0.0,
            ],
        };
        self.queue.write_buffer(&wg.globals, 0, bytemuck::bytes_of(&globals));
        wg.viewport.update(&self.queue, Resolution { width: w, height: h });

        // ---- Upload instance data. ----
        let scene_shapes: Vec<ShapeInst> = scene.scene_shapes.iter().map(shape_inst).collect();
        wg.scene_shapes.write(&self.device, &self.queue, bytemuck::cast_slice(&scene_shapes));
        let cushions: Vec<CushionInst> = scene
            .cushions
            .iter()
            .map(|c| CushionInst {
                rect: c.rect,
                cush: c.cush,
                color: [c.color[0], c.color[1], c.color[2], c.alpha],
                params: [c.highlight, c.dim, 0.0, 0.0],
            })
            .collect();
        wg.cushions.write(&self.device, &self.queue, bytemuck::cast_slice(&cushions));
        wg.arc_vb.write(&self.device, &self.queue, bytemuck::cast_slice(&scene.arc_vertices));
        wg.arc_ib.write(&self.device, &self.queue, bytemuck::cast_slice(&scene.arc_indices));

        let mut ui_shapes: Vec<ShapeInst> = Vec::new();
        let mut ui_ranges = [(0u32, 0u32); 2];
        for (i, layer) in scene.layers.iter().enumerate() {
            let a = ui_shapes.len() as u32;
            ui_shapes.extend(layer.shapes.iter().map(shape_inst));
            ui_ranges[i] = (a, ui_shapes.len() as u32);
        }
        wg.ui_shapes.write(&self.device, &self.queue, bytemuck::cast_slice(&ui_shapes));

        // ---- Text. ----
        let scene_text_keys = shape_all(shaper, &scene.scene_texts);
        let t0_keys = shape_all(shaper, &scene.layers[0].texts);
        let t1_keys = shape_all(shaper, &scene.layers[1].texts);
        prepare_text(
            &mut wg.text_scene,
            &mut self.atlas,
            &mut self.swash,
            &self.device,
            &self.queue,
            shaper,
            &scene.scene_texts,
            &scene_text_keys,
            &wg.viewport,
        );
        prepare_text(
            &mut wg.text_ui0,
            &mut self.atlas,
            &mut self.swash,
            &self.device,
            &self.queue,
            shaper,
            &scene.layers[0].texts,
            &t0_keys,
            &wg.viewport,
        );
        prepare_text(
            &mut wg.text_ui1,
            &mut self.atlas,
            &mut self.swash,
            &self.device,
            &self.queue,
            shaper,
            &scene.layers[1].texts,
            &t1_keys,
            &wg.viewport,
        );

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        let t = &wg.targets;
        let p = &self.pipelines;

        // ---- Pass 1: scene (MSAA, resolved to t.scene). ----
        {
            let clear = match scene.backdrop {
                Backdrop::Simulated => wgpu::Color::BLACK,
                Backdrop::Flat(c) => {
                    let pm = c.premul();
                    wgpu::Color { r: pm[0] as f64, g: pm[1] as f64, b: pm[2] as f64, a: pm[3] as f64 }
                }
                Backdrop::Transparent => wgpu::Color::TRANSPARENT,
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("scene"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &t.msaa,
                    depth_slice: None,
                    resolve_target: Some(&t.scene),
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(clear), store: wgpu::StoreOp::Discard },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if scene.backdrop == Backdrop::Simulated {
                pass.set_pipeline(&p.backdrop);
                pass.set_bind_group(0, &t.bind_glass, &[]);
                pass.set_bind_group(1, &t.blur_params[0], &[]);
                pass.draw(0..3, 0..1);
            }
            if !scene_shapes.is_empty() {
                pass.set_pipeline(&p.shapes_ms);
                pass.set_bind_group(0, &t.bind_glass, &[]);
                pass.set_bind_group(1, &self.white, &[]);
                pass.set_vertex_buffer(0, wg.scene_shapes.buf.slice(..));
                pass.draw(0..6, 0..scene_shapes.len() as u32);
            }
            if !cushions.is_empty() {
                pass.set_pipeline(&p.cushion);
                pass.set_bind_group(0, &t.bind_glass, &[]);
                pass.set_vertex_buffer(0, wg.cushions.buf.slice(..));
                pass.draw(0..6, 0..cushions.len() as u32);
            }
            if !scene.arc_indices.is_empty() {
                pass.set_pipeline(&p.arc);
                pass.set_bind_group(0, &t.bind_glass, &[]);
                pass.set_vertex_buffer(0, wg.arc_vb.buf.slice(..));
                pass.set_index_buffer(wg.arc_ib.buf.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..scene.arc_indices.len() as u32, 0, 0..1);
            }
            let _ = wg.text_scene.render(&self.atlas, &wg.viewport, &mut pass);
        }

        // ---- Blur chain: scene -> h1 -> h2 -> q1 -> q2. ----
        let blur_steps: [(&wgpu::TextureView, &wgpu::BindGroup, &wgpu::BindGroup); 4] = [
            (&t.h1, &t.bind_blit, &t.blur_params[0]),
            (&t.h2, &t.bind_h1, &t.blur_params[1]),
            (&t.q1, &t.bind_h2, &t.blur_params[2]),
            (&t.q2, &t.bind_q1, &t.blur_params[3]),
        ];
        for (dst, src_bind, params) in blur_steps {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("blur"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: dst,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&p.blur);
            pass.set_bind_group(0, src_bind, &[]);
            pass.set_bind_group(1, params, &[]);
            pass.draw(0..3, 0..1);
        }

        // ---- Pass 2: UI over the blitted scene. ----
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ui"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&p.blit);
            pass.set_bind_group(0, &t.bind_blit, &[]);
            pass.set_bind_group(1, &t.blur_params[0], &[]);
            pass.draw(0..3, 0..1);

            pass.set_pipeline(&p.shapes_1x);
            pass.set_bind_group(0, &t.bind_glass, &[]);
            pass.set_vertex_buffer(0, wg.ui_shapes.buf.slice(..));
            for layer_idx in 0..2 {
                let (a, b) = ui_ranges[layer_idx];
                let layer = &scene.layers[layer_idx];
                // Draw runs of ordinary shapes with the white texture bound; image shapes switch it.
                pass.set_pipeline(&p.shapes_1x);
                pass.set_bind_group(0, &t.bind_glass, &[]);
                pass.set_bind_group(1, &self.white, &[]);
                // The text renderer of the previous layer left its own vertex buffer bound.
                pass.set_vertex_buffer(0, wg.ui_shapes.buf.slice(..));
                let mut run_start = a;
                let mut bound_image = false;
                for (i, s) in layer.shapes.iter().enumerate() {
                    let idx = a + i as u32;
                    if s.kind == ShapeKind::Image {
                        if idx > run_start {
                            pass.draw(0..6, run_start..idx);
                        }
                        if let Some(g) = self.images.get(&s.image) {
                            pass.set_bind_group(1, &g.bind, &[]);
                            pass.draw(0..6, idx..idx + 1);
                            bound_image = true;
                        }
                        run_start = idx + 1;
                    }
                }
                if bound_image {
                    pass.set_bind_group(1, &self.white, &[]);
                }
                if b > run_start {
                    pass.draw(0..6, run_start..b);
                }
                let r = if layer_idx == 0 { &wg.text_ui0 } else { &wg.text_ui1 };
                let _ = r.render(&self.atlas, &wg.viewport, &mut pass);
            }
        }
        self.queue.submit(Some(encoder.finish()));
        self.atlas.trim();
        shaper.end_frame();
    }

    pub fn nearest_sampler(&self) -> &wgpu::Sampler {
        &self.nearest
    }
}

fn shape_all(shaper: &mut TextShaper, items: &[TextItem]) -> Vec<TextKey> {
    items.iter().map(|i| shaper.shape(i)).collect()
}

#[allow(clippy::too_many_arguments)]
fn prepare_text(
    renderer: &mut TextRenderer,
    atlas: &mut TextAtlas,
    swash: &mut SwashCache,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    shaper: &mut TextShaper,
    items: &[TextItem],
    keys: &[TextKey],
    viewport: &Viewport,
) {
    let (fs, cache) = shaper.parts();
    let mut areas: Vec<TextArea> = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let Some(shaped) = cache.get(&keys[i]) else { continue };
        let x = TextShaper::aligned_x(item, shaped.width);
        let bounds = match item.clip {
            Some(c) => TextBounds {
                left: c.x.floor() as i32,
                top: c.y.floor() as i32,
                right: c.right().ceil() as i32,
                bottom: c.bottom().ceil() as i32,
            },
            None => TextBounds::default(),
        };
        let c = item.color.to_u8();
        areas.push(TextArea {
            buffer: &shaped.buffer,
            left: x,
            top: item.y,
            scale: 1.0,
            bounds,
            default_color: glyphon::Color::rgba(c[0], c[1], c[2], c[3]),
            custom_glyphs: &[],
        });
    }
    let _ = renderer.prepare(device, queue, fs, atlas, viewport, areas, swash);
}

impl WindowGfx {
    pub fn new(gfx: &mut Gfx, width: u32, height: u32) -> WindowGfx {
        let device = &gfx.device;
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let targets = Targets::new(gfx, &globals, width.max(1), height.max(1));
        let ms = wgpu::MultisampleState { count: MSAA, mask: !0, alpha_to_coverage_enabled: false };
        let text_scene = TextRenderer::new(&mut gfx.atlas, &gfx.device, ms, None);
        let text_ui0 = TextRenderer::new(&mut gfx.atlas, &gfx.device, wgpu::MultisampleState::default(), None);
        let text_ui1 = TextRenderer::new(&mut gfx.atlas, &gfx.device, wgpu::MultisampleState::default(), None);
        let viewport = Viewport::new(&gfx.device, &gfx.glyph_cache);
        WindowGfx {
            targets,
            globals,
            scene_shapes: DynBuf::new(&gfx.device, "scene-shapes", wgpu::BufferUsages::VERTEX),
            cushions: DynBuf::new(&gfx.device, "cushions", wgpu::BufferUsages::VERTEX),
            arc_vb: DynBuf::new(&gfx.device, "arc-vb", wgpu::BufferUsages::VERTEX),
            arc_ib: DynBuf::new(&gfx.device, "arc-ib", wgpu::BufferUsages::INDEX),
            ui_shapes: DynBuf::new(&gfx.device, "ui-shapes", wgpu::BufferUsages::VERTEX),
            viewport,
            text_scene,
            text_ui0,
            text_ui1,
        }
    }

    pub fn resize(&mut self, gfx: &Gfx, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if self.targets.width == width && self.targets.height == height {
            return;
        }
        self.targets = Targets::new(gfx, &self.globals, width, height);
    }
}

impl Targets {
    fn new(gfx: &Gfx, globals: &wgpu::Buffer, w: u32, h: u32) -> Targets {
        let device = &gfx.device;
        let format = gfx.format;
        let mk = |label: &str, w: u32, h: u32, samples: u32, sampled: bool| {
            let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
            if sampled {
                usage |= wgpu::TextureUsages::TEXTURE_BINDING;
            }
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: samples,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        let (w2, h2) = ((w / 2).max(1), (h / 2).max(1));
        let (w4, h4) = ((w / 4).max(1), (h / 4).max(1));
        let msaa = mk("scene-msaa", w, h, MSAA, false);
        let scene = mk("scene", w, h, 1, true);
        let h1 = mk("blur-h1", w2, h2, 1, true);
        let h2v = mk("blur-h2", w2, h2, 1, true);
        let q1 = mk("blur-q1", w4, h4, 1, true);
        let q2 = mk("blur-q2", w4, h4, 1, true);

        let bind = |tex: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("tex-bg"),
                layout: &gfx.pipelines.bgl_globals,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: globals.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(tex) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&gfx.sampler) },
                ],
            })
        };
        let bind_glass = bind(&q2);
        let bind_blit = bind(&scene);
        let bind_h1 = bind(&h1);
        let bind_h2 = bind(&h2v);
        let bind_q1 = bind(&q1);

        // (dir in source texels, spread)
        let steps = [
            ([1.0 / w as f32, 0.0], 2.0),
            ([0.0, 1.0 / h2 as f32], 1.6),
            ([1.0 / w2 as f32, 0.0], 2.0),
            ([0.0, 1.0 / h4 as f32], 1.6),
        ];
        let mut bufs = Vec::new();
        let mut groups = Vec::new();
        for (dir, spread) in steps {
            let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("blur-params"),
                contents: bytemuck::bytes_of(&BlurParams { dir, spread, pad: 0.0 }),
                usage: wgpu::BufferUsages::UNIFORM,
            });
            groups.push(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blur-params-bg"),
                layout: &gfx.pipelines.bgl_blur,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: buf.as_entire_binding() }],
            }));
            bufs.push(buf);
        }
        let blur_params: [wgpu::BindGroup; 4] = groups.try_into().ok().expect("four blur steps");
        Targets {
            width: w,
            height: h,
            msaa,
            scene,
            h1,
            h2: h2v,
            q1,
            q2,
            bind_glass,
            bind_blit,
            bind_h1,
            bind_h2,
            bind_q1,
            blur_params,
            _blur_bufs: bufs,
        }
    }
}

impl Pipelines {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Pipelines {
        let common = include_str!("shaders/common.wgsl");
        let module = |name: &str, body: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(name),
                source: wgpu::ShaderSource::Wgsl(format!("{common}\n{body}").into()),
            })
        };
        let shapes_m = module("shapes", include_str!("shaders/shapes.wgsl"));
        let cushion_m = module("cushion", include_str!("shaders/cushion.wgsl"));
        let arc_m = module("arc", include_str!("shaders/arc.wgsl"));
        let full_m = module("fullscreen", include_str!("shaders/fullscreen.wgsl"));

        let bgl_globals = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("globals-bgl"),
            entries: &globals_bgl_entries(),
        });
        let bgl_image = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("image-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let bgl_blur = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blur-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let layout_shapes = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shapes-layout"),
            bind_group_layouts: &[Some(&bgl_globals), Some(&bgl_image)],
            immediate_size: 0,
        });
        let layout_globals = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("globals-layout"),
            bind_group_layouts: &[Some(&bgl_globals)],
            immediate_size: 0,
        });
        let layout_full = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("full-layout"),
            bind_group_layouts: &[Some(&bgl_globals), Some(&bgl_blur)],
            immediate_size: 0,
        });

        let f4 = |off: u64, loc: u32| wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: off,
            shader_location: loc,
        };
        let shape_attrs = [f4(0, 0), f4(16, 1), f4(32, 2), f4(48, 3), f4(64, 4), f4(80, 5)];
        let cushion_attrs = [f4(0, 0), f4(16, 1), f4(32, 2), f4(48, 3)];
        let arc_attrs = [
            wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 0, shader_location: 0 },
            wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 8, shader_location: 1 },
            wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 24, shader_location: 2 },
            wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 32, shader_location: 3 },
        ];
        let blend = Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING);
        let ms = |count: u32| wgpu::MultisampleState { count, mask: !0, alpha_to_coverage_enabled: false };
        let prim = wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() };

        let make = |label: &str,
                    layout: &wgpu::PipelineLayout,
                    module: &wgpu::ShaderModule,
                    vs: &str,
                    fs: &str,
                    buffers: &[Option<wgpu::VertexBufferLayout>],
                    samples: u32,
                    blend: Option<wgpu::BlendState>| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some(vs),
                    compilation_options: Default::default(),
                    buffers,
                },
                primitive: prim,
                depth_stencil: None,
                multisample: ms(samples),
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let shape_vb = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<ShapeInst>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &shape_attrs,
        };
        let cushion_vb = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<CushionInst>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &cushion_attrs,
        };
        let arc_vb = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<ArcVertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &arc_attrs,
        };
        Pipelines {
            shapes_ms: make("shapes-ms", &layout_shapes, &shapes_m, "vs", "fs", &[Some(shape_vb.clone())], MSAA, blend),
            shapes_1x: make("shapes-1x", &layout_shapes, &shapes_m, "vs", "fs", &[Some(shape_vb)], 1, blend),
            cushion: make("cushion", &layout_globals, &cushion_m, "vs", "fs", &[Some(cushion_vb)], MSAA, blend),
            arc: make("arc", &layout_globals, &arc_m, "vs", "fs", &[Some(arc_vb)], MSAA, blend),
            backdrop: make("backdrop", &layout_full, &full_m, "vs", "fs_backdrop", &[], MSAA, None),
            blit: make("blit", &layout_full, &full_m, "vs", "fs_blit", &[], 1, None),
            blur: make("blur", &layout_full, &full_m, "vs", "fs_blur", &[], 1, None),
            bgl_globals,
            bgl_image,
            bgl_blur,
        }
    }
}

/// Convenience for sharing an `Arc<Vec<u8>>` of RGBA pixels.
pub fn image_data(id: ImageId, width: u32, height: u32, rgba: Arc<Vec<u8>>) -> ImageData {
    ImageData { id, width, height, rgba }
}
