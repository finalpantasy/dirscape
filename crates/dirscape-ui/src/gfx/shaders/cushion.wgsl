// Cushion-shaded treemap rectangles (van Wijk & van de Wetering).
struct Inst {
    @location(0) rect: vec4<f32>,   // x0, y0, x1, y1
    @location(1) cush: vec4<f32>,   // s1x, s2x, s1y, s2y
    @location(2) color: vec4<f32>,  // rgb, alpha
    @location(3) params: vec4<f32>, // highlight, dim, group edge, unused
};

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) px: vec2<f32>,
    @location(1) @interpolate(flat) rect: vec4<f32>,
    @location(2) @interpolate(flat) cush: vec4<f32>,
    @location(3) @interpolate(flat) color: vec4<f32>,
    @location(4) @interpolate(flat) params: vec4<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32, inst: Inst) -> VOut {
    let c = quad_corner(vi);
    let px = mix(inst.rect.xy, inst.rect.zw, c);
    var o: VOut;
    o.pos = to_ndc(px);
    o.px = px;
    o.rect = inst.rect;
    o.cush = inst.cush;
    o.color = inst.color;
    o.params = inst.params;
    return o;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    let x = in.px.x;
    let y = in.px.y;
    let nx = -(2.0 * in.cush.y * x + in.cush.x);
    let ny = -(2.0 * in.cush.w * y + in.cush.z);
    let n = normalize(vec3<f32>(nx, ny, 1.0));
    let l = normalize(vec3<f32>(-0.55, -0.7, 1.0));
    let diff = max(dot(n, l), 0.0);
    let ambient = select(0.50, 0.58, g.extra.z < 0.5);
    var bright = ambient + (1.0 - ambient) * diff * 1.18;
    // Gloss: tight specular lobe, the "glass bead" look.
    let h = normalize(l + vec3<f32>(0.0, 0.0, 1.0));
    let spec = pow(max(dot(n, h), 0.0), 38.0) * 0.16;

    var rgb = in.color.rgb * bright + vec3<f32>(spec);

    // Thin seam where rectangles meet, so flat areas still read as separate tiles.
    let e = min(min(x - in.rect.x, in.rect.z - x), min(y - in.rect.y, in.rect.w - y));
    let seam = smoothstep(0.0, 1.35, e);
    rgb = rgb * mix(0.62, 1.0, seam);

    // Hover / selection.
    let hl = in.params.x;
    if (hl > 0.001) {
        rgb = mix(rgb, vec3<f32>(1.0), 0.20 * hl);
        let ring = 1.0 - smoothstep(0.0, 2.2, e);
        rgb = mix(rgb, vec3<f32>(1.0), ring * 0.85 * hl);
    }
    // Dim (non-matching items while searching / outside the "changed since" window).
    let luma = dot(rgb, vec3<f32>(0.299, 0.587, 0.114));
    rgb = mix(rgb, vec3<f32>(luma * 0.55), in.params.y);
    let a = in.color.a * (1.0 - in.params.y * 0.25) * clip_cover(in.px);
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)) * a, a);
}
