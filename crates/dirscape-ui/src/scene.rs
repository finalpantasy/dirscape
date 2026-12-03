//! Backend-neutral description of one frame. The controller builds a [`Scene`]; the renderer
//! in `gfx` turns it into wgpu draw calls. Nothing here touches the GPU.

use std::sync::Arc;

/// Straight (non-premultiplied) RGBA in 0..1, sRGB-encoded values (we blend in gamma space,
/// like most UI toolkits and browsers).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rgba(pub [f32; 4]);

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba([0.0; 4]);
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Rgba {
        Rgba([r, g, b, a])
    }
    pub fn hex(rgb: u32) -> Rgba {
        Rgba([
            ((rgb >> 16) & 0xff) as f32 / 255.0,
            ((rgb >> 8) & 0xff) as f32 / 255.0,
            (rgb & 0xff) as f32 / 255.0,
            1.0,
        ])
    }
    pub fn a(self, a: f32) -> Rgba {
        Rgba([self.0[0], self.0[1], self.0[2], a])
    }
    pub fn mul_a(self, k: f32) -> Rgba {
        Rgba([self.0[0], self.0[1], self.0[2], self.0[3] * k])
    }
    pub fn mix(self, o: Rgba, t: f32) -> Rgba {
        let t = t.clamp(0.0, 1.0);
        let mut r = [0.0; 4];
        for (i, v) in r.iter_mut().enumerate() {
            *v = self.0[i] + (o.0[i] - self.0[i]) * t;
        }
        Rgba(r)
    }
    pub fn premul(self) -> [f32; 4] {
        let a = self.0[3];
        [self.0[0] * a, self.0[1] * a, self.0[2] * a, a]
    }
    pub fn rgb(self) -> [f32; 3] {
        [self.0[0], self.0[1], self.0[2]]
    }
    pub fn to_u8(self) -> [u8; 4] {
        let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        [c(self.0[0]), c(self.0[1]), c(self.0[2]), c(self.0[3])]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    pub fn inset(&self, d: f32) -> Rect {
        Rect::new(self.x + d, self.y + d, (self.w - 2.0 * d).max(0.0), (self.h - 2.0 * d).max(0.0))
    }
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.right().min(o.right());
        let y1 = self.bottom().min(o.bottom());
        Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeKind {
    Solid,
    /// Frosted glass: samples the blurred scene behind it.
    Glass,
    /// Soft shadow that only draws outside the rect.
    Shadow,
    Image,
}

pub type ImageId = u64;

#[derive(Clone, Debug)]
pub struct Shape {
    pub rect: Rect,
    pub radius: f32,
    pub fill: Rgba,
    /// Gradient end colour (or glass top sheen). Same as `fill` for flat shapes.
    pub fill2: Rgba,
    /// Gradient direction (unit-ish); default top to bottom.
    pub grad: [f32; 2],
    pub border: Rgba,
    pub border_w: f32,
    pub kind: ShapeKind,
    /// Shadow blur radius, or glass backdrop strength (0..1).
    pub aux: f32,
    pub image: ImageId,
}

impl Shape {
    pub fn solid(rect: Rect, radius: f32, fill: Rgba) -> Shape {
        Shape {
            rect,
            radius,
            fill,
            fill2: fill,
            grad: [0.0, 1.0],
            border: Rgba::TRANSPARENT,
            border_w: 0.0,
            kind: ShapeKind::Solid,
            aux: 0.0,
            image: 0,
        }
    }
    pub fn gradient(rect: Rect, radius: f32, top: Rgba, bottom: Rgba) -> Shape {
        Shape { fill2: bottom, ..Shape::solid(rect, radius, top) }
    }
    pub fn glass(rect: Rect, radius: f32, tint: Rgba, sheen: Rgba, border: Rgba, bw: f32) -> Shape {
        Shape {
            fill2: sheen,
            border,
            border_w: bw,
            kind: ShapeKind::Glass,
            aux: 1.0,
            ..Shape::solid(rect, radius, tint)
        }
    }
    pub fn shadow(rect: Rect, radius: f32, color: Rgba, blur: f32) -> Shape {
        Shape { kind: ShapeKind::Shadow, aux: blur, ..Shape::solid(rect, radius, color) }
    }
    pub fn image(rect: Rect, radius: f32, id: ImageId, under: Rgba) -> Shape {
        Shape { kind: ShapeKind::Image, image: id, fill2: under, ..Shape::solid(rect, radius, Rgba::new(1.0, 1.0, 1.0, 1.0)) }
    }
    pub fn border(mut self, c: Rgba, w: f32) -> Shape {
        self.border = c;
        self.border_w = w;
        self
    }
}

/// One cushion-shaded treemap rectangle in pixels.
#[derive(Clone, Copy, Debug)]
pub struct CushionItem {
    /// x0, y0, x1, y1.
    pub rect: [f32; 4],
    /// s1x, s2x, s1y, s2y (see `layout::Cushion`).
    pub cush: [f32; 4],
    pub color: [f32; 3],
    pub alpha: f32,
    pub highlight: f32,
    pub dim: f32,
}

#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub struct ArcVertex {
    pub pos: [f32; 2],
    pub color: [f32; 4],
    pub uv: [f32; 2],
    /// highlight, dim
    pub params: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug)]
pub struct TextItem {
    pub text: String,
    pub x: f32,
    pub y: f32,
    /// Font size in pixels.
    pub size: f32,
    pub weight: u16,
    pub mono: bool,
    pub color: Rgba,
    /// Maximum width; longer text is cut with an ellipsis.
    pub max_w: f32,
    pub align: Align,
    pub clip: Option<Rect>,
}

impl TextItem {
    pub fn new(text: impl Into<String>, x: f32, y: f32, size: f32, color: Rgba) -> TextItem {
        TextItem {
            text: text.into(),
            x,
            y,
            size,
            weight: 400,
            mono: false,
            color,
            max_w: f32::INFINITY,
            align: Align::Left,
            clip: None,
        }
    }
    pub fn weight(mut self, w: u16) -> Self {
        self.weight = w;
        self
    }
    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }
    pub fn max_w(mut self, w: f32) -> Self {
        self.max_w = w;
        self
    }
    pub fn align(mut self, a: Align) -> Self {
        self.align = a;
        self
    }
    pub fn clip(mut self, r: Rect) -> Self {
        self.clip = Some(r);
        self
    }
}

#[derive(Default)]
pub struct Layer {
    pub shapes: Vec<Shape>,
    pub texts: Vec<TextItem>,
}

/// What is behind the window content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Backdrop {
    /// Fully transparent: the OS compositor provides the glass.
    Transparent,
    /// Simulated blurred desktop (headless screenshots).
    Simulated,
    /// Opaque or translucent flat fill used when the OS has no glass (Windows 10, plain Linux).
    Flat(Rgba),
}

pub struct ImageData {
    pub id: ImageId,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

pub struct Scene {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub time: f32,
    pub dark: bool,
    pub backdrop: Backdrop,
    /// Rounded clip applied to cushions and arcs (the treemap canvas): rect + radius.
    pub canvas_clip: Option<(Rect, f32)>,
    /// Shapes drawn into the scene texture before the treemap (canvas background).
    pub scene_shapes: Vec<Shape>,
    pub cushions: Vec<CushionItem>,
    pub arc_vertices: Vec<ArcVertex>,
    pub arc_indices: Vec<u32>,
    pub scene_texts: Vec<TextItem>,
    /// Layer 0: panels and their text. Layer 1: tooltips and menus above everything.
    pub layers: [Layer; 2],
    pub images: Vec<ImageData>,
}

impl Scene {
    pub fn new(width: u32, height: u32, scale: f32, dark: bool) -> Scene {
        Scene {
            width,
            height,
            scale,
            time: 0.0,
            dark,
            backdrop: Backdrop::Transparent,
            canvas_clip: None,
            scene_shapes: Vec::new(),
            cushions: Vec::new(),
            arc_vertices: Vec::new(),
            arc_indices: Vec::new(),
            scene_texts: Vec::new(),
            layers: [Layer::default(), Layer::default()],
            images: Vec::new(),
        }
    }
}
