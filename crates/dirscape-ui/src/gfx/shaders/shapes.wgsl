// Rounded rectangles: solid / gradient, frosted glass, soft shadow, textured image.
@group(0) @binding(1) var blur_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(1) @binding(0) var img_tex: texture_2d<f32>;

struct Inst {
    @location(0) rect: vec4<f32>,
    @location(1) fill: vec4<f32>,
    @location(2) fill2: vec4<f32>,
    @location(3) border: vec4<f32>,
    // radius, border width, kind (0 solid, 1 glass, 2 shadow, 3 image), aux
    @location(4) p: vec4<f32>,
    // gradient dir xy, unused, unused
    @location(5) q: vec4<f32>,
};

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) px: vec2<f32>,
    @location(1) @interpolate(flat) rect: vec4<f32>,
    @location(2) @interpolate(flat) fill: vec4<f32>,
    @location(3) @interpolate(flat) fill2: vec4<f32>,
    @location(4) @interpolate(flat) border: vec4<f32>,
    @location(5) @interpolate(flat) p: vec4<f32>,
    @location(6) @interpolate(flat) q: vec4<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32, inst: Inst) -> VOut {
    var margin = 1.5;
    if (inst.p.z > 1.5 && inst.p.z < 2.5) {
        margin = inst.p.w * 1.6 + 2.0;
    }
    let c = quad_corner(vi);
    let lo = inst.rect.xy - vec2<f32>(margin);
    let hi = inst.rect.xy + inst.rect.zw + vec2<f32>(margin);
    let px = mix(lo, hi, c);
    var o: VOut;
    o.pos = to_ndc(px);
    o.px = px;
    o.rect = inst.rect;
    o.fill = inst.fill;
    o.fill2 = inst.fill2;
    o.border = inst.border;
    o.p = inst.p;
    o.q = inst.q;
    return o;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    let half_size = in.rect.zw * 0.5;
    let center = in.rect.xy + half_size;
    let radius = in.p.x;
    let bw = in.p.y;
    let kind = in.p.z;
    let d = sd_round_box(in.px - center, half_size, radius);
    let cover = clamp(0.5 - d, 0.0, 1.0);

    if (kind > 1.5 && kind < 2.5) {
        // Soft shadow: only outside the shape.
        let blur = max(in.p.w, 1.0);
        let t = 1.0 - smoothstep(-blur * 0.35, blur, d);
        let outside = smoothstep(-1.0, 1.5, d);
        let a = t * t * outside;
        return in.fill * a;
    }

    let inner = clamp(0.5 - (d + bw), 0.0, 1.0);
    let uvl = (in.px - in.rect.xy) / in.rect.zw;
    let gt = clamp(dot(uvl - vec2<f32>(0.5), in.q.xy) + 0.5, 0.0, 1.0);
    var base = mix(in.fill, in.fill2, gt);

    if (kind > 0.5 && kind < 1.5) {
        // Frosted glass: blurred scene behind, tint over it, faint grain.
        let uv = in.px / g.size;
        var b = textureSampleLevel(blur_tex, samp, uv, 0.0);
        // Saturation / contrast lift so the blur reads as glass rather than fog.
        let luma = dot(b.rgb, vec3<f32>(0.299, 0.587, 0.114));
        b = vec4<f32>(clamp(mix(vec3<f32>(luma), b.rgb, 1.25), vec3<f32>(0.0), vec3<f32>(b.a)), b.a);
        let strength = in.p.w;
        let under = b * strength;
        let tint = in.fill;
        // Tint is premultiplied; compose over the blur.
        base = under * (1.0 - tint.a) + tint;
        // Top sheen from fill2 (premultiplied highlight, fades downward).
        let sheen = in.fill2 * (1.0 - smoothstep(0.0, 0.55, uvl.y));
        base = base + sheen;
        let n = (hash21(floor(in.px)) - 0.5) * 0.018;
        base = vec4<f32>(base.rgb + vec3<f32>(n) * base.a, base.a);
    } else if (kind > 2.5) {
        let uvi = clamp(uvl, vec2<f32>(0.0), vec2<f32>(1.0));
        let dims = vec2<f32>(textureDimensions(img_tex));
        let c = textureSampleLevel(img_tex, samp, uvi, 0.0);
        base = vec4<f32>(c.rgb * c.a, c.a) * in.fill.a;
        // Checker-free: images sit on a faint tile so transparent PNGs stay legible.
        base = base + in.fill2 * (1.0 - base.a);
        _ = dims;
    }

    // Border: brighter on the top-left edge, dimmer on the bottom-right (glass rim light).
    var bcol = in.border;
    if (kind > 0.5 && kind < 1.5) {
        let rim = clamp(1.0 - (uvl.x * 0.45 + uvl.y * 0.9) * 0.78, 0.25, 1.0);
        bcol = bcol * rim;
    }
    var col = mix(bcol, base, inner);
    if (bw < 0.01) {
        col = base;
    }
    return col * cover;
}
