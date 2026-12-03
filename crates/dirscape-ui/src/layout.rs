//! Squarified treemap with cushion coefficients, and the sunburst layout. Pure geometry: no GPU,
//! no text, unit tested.

use crate::model::{Arena, NO_NODE};
use crate::scene::Rect;

/// Layout parameters (all in physical pixels).
#[derive(Clone, Copy, Debug)]
pub struct TreemapParams {
    /// Cushion ridge height at the root and the per-level falloff (van Wijk and van de Wetering).
    pub h0: f32,
    pub falloff: f32,
    /// Padding inside a directory at depth 1, 2, 3+ (px).
    pub pad: [f32; 3],
    /// Height of the label strip drawn on depth-1 directories (0 = none).
    pub header: f32,
    /// Minimum area (px^2) for which children are laid out instead of drawing the node flat.
    pub min_area: f32,
}

impl TreemapParams {
    pub fn for_scale(scale: f32) -> TreemapParams {
        TreemapParams {
            h0: 0.34,
            falloff: 0.80,
            pad: [3.0 * scale, 2.0 * scale, 1.0 * scale],
            header: 19.0 * scale,
            min_area: 10.0 * scale * scale,
        }
    }
}

/// Where one node ended up.
#[derive(Clone, Copy, Debug, Default)]
pub struct LRect {
    /// x0, y0, x1, y1.
    pub rect: [f32; 4],
    /// Cushion surface z = s2x*x^2 + s1x*x + s2y*y^2 + s1y*y, stored as [s1x, s2x, s1y, s2y].
    pub cush: [f32; 4],
    /// Laid out at all.
    pub placed: bool,
    /// Drawn as a filled rectangle (no children laid out inside).
    pub leaf: bool,
    /// Label strip rectangle for depth-1 directories (x0, y0, x1, y1); zero when none.
    pub header: [f32; 4],
}

pub struct TreemapLayout {
    pub rects: Vec<LRect>,
    /// Indices of drawn leaves, in draw order.
    pub leaves: Vec<u32>,
    pub area: Rect,
}

pub fn add_ridge(s: &mut [f32; 4], x0: f32, x1: f32, y0: f32, y1: f32, h: f32) {
    let w = (x1 - x0).max(1e-3);
    let hh = (y1 - y0).max(1e-3);
    s[0] += 4.0 * h * (x1 + x0) / w;
    s[1] -= 4.0 * h / w;
    s[2] += 4.0 * h * (y1 + y0) / hh;
    s[3] -= 4.0 * h / hh;
}

/// Squarified layout of `sizes` (descending, all > 0) into `rect` (x, y, w, h).
/// Returns one `[x0, y0, x1, y1]` per input, same order.
pub fn squarify(sizes: &[f64], rect: [f64; 4]) -> Vec<[f64; 4]> {
    let n = sizes.len();
    let mut out = vec![[0.0f64; 4]; n];
    if n == 0 {
        return out;
    }
    let (mut x, mut y, mut w, mut h) = (rect[0], rect[1], rect[2], rect[3]);
    let total: f64 = sizes.iter().sum();
    if total <= 0.0 || w <= 0.0 || h <= 0.0 {
        return out;
    }
    let scale = w * h / total;
    let areas: Vec<f64> = sizes.iter().map(|s| s * scale).collect();

    let worst = |row_sum: f64, row_min: f64, row_max: f64, side: f64| -> f64 {
        if row_sum <= 0.0 || row_min <= 0.0 {
            return f64::INFINITY;
        }
        let s2 = side * side;
        let sum2 = row_sum * row_sum;
        (s2 * row_max / sum2).max(sum2 / (s2 * row_min))
    };

    let mut i = 0;
    while i < n {
        let side = w.min(h);
        let mut sum = 0.0;
        let mut min_a = f64::INFINITY;
        let mut max_a = 0.0f64;
        let mut j = i;
        let mut best = f64::INFINITY;
        while j < n {
            let a = areas[j];
            let ns = sum + a;
            let nmin = min_a.min(a);
            let nmax = max_a.max(a);
            let r = worst(ns, nmin, nmax, side);
            if j > i && r > best {
                break;
            }
            sum = ns;
            min_a = nmin;
            max_a = nmax;
            best = r;
            j += 1;
        }
        // Lay out row i..j along the shorter side.
        let thick = if side > 0.0 { sum / side } else { 0.0 };
        if w >= h {
            // Column at the left of width `thick`, items stacked top to bottom.
            let mut cy = y;
            for k in i..j {
                let ih = if thick > 0.0 { areas[k] / thick } else { 0.0 };
                out[k] = [x, cy, x + thick, cy + ih];
                cy += ih;
            }
            x += thick;
            w = (w - thick).max(0.0);
        } else {
            let mut cx = x;
            for k in i..j {
                let iw = if thick > 0.0 { areas[k] / thick } else { 0.0 };
                out[k] = [cx, y, cx + iw, y + thick];
                cx += iw;
            }
            y += thick;
            h = (h - thick).max(0.0);
        }
        i = j;
    }
    out
}

/// Lay out the whole arena into `area`.
pub fn layout_treemap(arena: &Arena, area: Rect, p: &TreemapParams) -> TreemapLayout {
    let mut rects = vec![LRect::default(); arena.nodes.len()];
    let mut leaves = Vec::new();
    if arena.nodes.is_empty() || area.w < 2.0 || area.h < 2.0 {
        return TreemapLayout { rects, leaves, area };
    }
    let r0 = [area.x, area.y, area.right(), area.bottom()];
    place(arena, 0, r0, [0.0; 4], p, &mut rects, &mut leaves);
    TreemapLayout { rects, leaves, area }
}

fn place(
    arena: &Arena,
    idx: u32,
    r: [f32; 4],
    incoming: [f32; 4],
    p: &TreemapParams,
    rects: &mut [LRect],
    leaves: &mut Vec<u32>,
) {
    let node = &arena.nodes[idx as usize];
    let depth = node.depth as i32;
    let (w, h) = (r[2] - r[0], r[3] - r[1]);
    let mut cush = incoming;
    let ridge_h = p.h0 * p.falloff.powi(depth);
    add_ridge(&mut cush, r[0], r[2], r[1], r[3], ridge_h);
    let mut lr = LRect { rect: r, cush, placed: true, leaf: true, header: [0.0; 4] };

    let laid_out_children = !node.children.is_empty() && w * h >= p.min_area && w >= 3.0 && h >= 3.0;
    if !laid_out_children {
        rects[idx as usize] = lr;
        leaves.push(idx);
        return;
    }
    lr.leaf = false;

    // Child rectangle: padded, with a label strip for depth-1 directories.
    let pad = match depth {
        0 => 0.0,
        1 => p.pad[0],
        2 => p.pad[1],
        _ => p.pad[2],
    };
    let mut cr = [r[0] + pad, r[1] + pad, r[2] - pad, r[3] - pad];
    if depth == 1 && p.header > 0.0 && (cr[2] - cr[0]) > 90.0 && (cr[3] - cr[1]) > p.header * 3.2 {
        lr.header = [cr[0], cr[1], cr[2], cr[1] + p.header];
        cr[1] += p.header;
    }
    rects[idx as usize] = lr;
    if cr[2] - cr[0] < 1.0 || cr[3] - cr[1] < 1.0 {
        rects[idx as usize].leaf = true;
        leaves.push(idx);
        return;
    }

    let kids = &node.children;
    let sizes: Vec<f64> = kids.iter().map(|&k| arena.nodes[k as usize].size.max(1) as f64).collect();
    let placed = squarify(&sizes, [cr[0] as f64, cr[1] as f64, (cr[2] - cr[0]) as f64, (cr[3] - cr[1]) as f64]);
    for (k, rc) in kids.iter().zip(placed.iter()) {
        let kr = [rc[0] as f32, rc[1] as f32, rc[2] as f32, rc[3] as f32];
        if kr[2] - kr[0] < 0.5 || kr[3] - kr[1] < 0.5 {
            continue;
        }
        place(arena, *k, kr, cush, p, rects, leaves);
    }
}

/// Deepest placed leaf containing the point (leaves never overlap).
pub fn hit_leaf(layout: &TreemapLayout, x: f32, y: f32) -> Option<u32> {
    // Leaves are few thousand; a linear scan from the back is fine for hover.
    layout.leaves.iter().rev().copied().find(|&i| {
        let r = layout.rects[i as usize].rect;
        x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
    })
}

// ---------------------------------------------------------------------------------------------
// Sunburst
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct LArc {
    pub node: u32,
    /// Angles in radians, 0 = 12 o'clock, clockwise.
    pub a0: f32,
    pub a1: f32,
    pub r0: f32,
    pub r1: f32,
    pub depth: u16,
}

pub struct SunburstLayout {
    pub arcs: Vec<LArc>,
    pub center: (f32, f32),
    pub hole: f32,
    pub outer: f32,
}

pub fn layout_sunburst(arena: &Arena, area: Rect, max_depth: u16) -> SunburstLayout {
    let c = area.center();
    let outer = area.w.min(area.h) * 0.5 - 6.0;
    let hole = (outer * 0.22).max(24.0);
    let mut out = SunburstLayout { arcs: Vec::new(), center: c, hole, outer };
    if arena.nodes.is_empty() || outer < 40.0 {
        return out;
    }
    let ring = (outer - hole) / max_depth.max(1) as f32;
    fn rec(arena: &Arena, idx: u32, a0: f32, a1: f32, depth: u16, hole: f32, ring: f32, max_depth: u16, out: &mut Vec<LArc>) {
        let node = &arena.nodes[idx as usize];
        if depth > 0 {
            let r0 = hole + (depth as f32 - 1.0) * ring;
            out.push(LArc { node: idx, a0, a1, r0, r1: r0 + ring, depth });
        }
        if depth >= max_depth || node.children.is_empty() {
            return;
        }
        let sum: f64 = node.children.iter().map(|&k| arena.nodes[k as usize].size as f64).sum();
        let denom = (node.size as f64).max(sum).max(1.0);
        let span = (a1 - a0) as f64;
        let mut a = a0 as f64;
        let r_mid = hole + (depth as f32) * ring + ring * 0.5;
        for &k in &node.children {
            let s = arena.nodes[k as usize].size as f64;
            let da = span * s / denom;
            // Skip arcs thinner than ~0.7 px at the middle of their ring.
            if da as f32 * r_mid >= 0.7 {
                rec(arena, k, a as f32, (a + da) as f32, depth + 1, hole, ring, max_depth, out);
            }
            a += da;
        }
    }
    rec(arena, 0, 0.0, std::f32::consts::TAU, 0, hole, ring, max_depth, &mut out.arcs);
    out
}

pub fn hit_arc(layout: &SunburstLayout, x: f32, y: f32) -> Option<u32> {
    let dx = x - layout.center.0;
    let dy = y - layout.center.1;
    let r = (dx * dx + dy * dy).sqrt();
    if r < layout.hole || r > layout.outer {
        return None;
    }
    // 0 at 12 o'clock, clockwise.
    let mut a = dx.atan2(-dy);
    if a < 0.0 {
        a += std::f32::consts::TAU;
    }
    // Deepest arc containing the point.
    layout
        .arcs
        .iter()
        .filter(|arc| r >= arc.r0 && r < arc.r1 && a >= arc.a0 && a < arc.a1)
        .map(|arc| arc.node)
        .next()
}

/// Is `idx` equal to `anc` or one of its descendants?
pub fn is_under(arena: &Arena, idx: u32, anc: u32) -> bool {
    let mut cur = idx;
    while cur != NO_NODE {
        if cur == anc {
            return true;
        }
        cur = arena.nodes[cur as usize].parent;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Arena, Kind};
    use dirscape_proto::{NodeDto, SizeBasis, TreeNode};

    fn leaf(name: &str, size: u64) -> TreeNode {
        TreeNode {
            node: NodeDto {
                path: format!("/r/{name}"),
                name: name.into(),
                logical: size,
                allocated: size,
                ..Default::default()
            },
            children: vec![],
            omitted_children: 0,
            omitted_bytes: 0,
        }
    }

    fn dir(name: &str, kids: Vec<TreeNode>) -> TreeNode {
        let total: u64 = kids.iter().map(|k| k.node.allocated).sum();
        TreeNode {
            node: NodeDto {
                path: format!("/r/{name}"),
                name: name.into(),
                is_dir: true,
                logical: total,
                allocated: total,
                ..Default::default()
            },
            children: kids,
            omitted_children: 0,
            omitted_bytes: 0,
        }
    }

    #[test]
    fn squarify_fills_rect_exactly() {
        let sizes = [60.0, 25.0, 10.0, 3.0, 2.0];
        let r = squarify(&sizes, [10.0, 20.0, 400.0, 300.0]);
        let area: f64 = r.iter().map(|b| (b[2] - b[0]) * (b[3] - b[1])).sum();
        assert!((area - 400.0 * 300.0).abs() < 1e-6, "area {area}");
        // Areas proportional to sizes.
        let total: f64 = sizes.iter().sum();
        for (b, s) in r.iter().zip(sizes) {
            let a = (b[2] - b[0]) * (b[3] - b[1]);
            assert!((a / (400.0 * 300.0) - s / total).abs() < 1e-9);
        }
        // All inside.
        for b in &r {
            assert!(b[0] >= 10.0 - 1e-9 && b[1] >= 20.0 - 1e-9 && b[2] <= 410.0 + 1e-9 && b[3] <= 320.0 + 1e-9);
        }
    }

    #[test]
    fn squarify_aspect_ratios_are_reasonable() {
        let sizes: Vec<f64> = (1..=40).rev().map(|v| v as f64).collect();
        let r = squarify(&sizes, [0.0, 0.0, 800.0, 500.0]);
        let worst = r
            .iter()
            .map(|b| {
                let (w, h) = (b[2] - b[0], b[3] - b[1]);
                (w / h).max(h / w)
            })
            .fold(0.0, f64::max);
        assert!(worst < 6.0, "worst aspect {worst}");
    }

    #[test]
    fn treemap_leaves_tile_the_area() {
        let tree = dir(
            "root",
            vec![
                dir("a", vec![leaf("a1", 500), leaf("a2", 300), leaf("a3", 200)]),
                dir("b", vec![leaf("b1", 800), leaf("b2", 100)]),
                leaf("c", 400),
            ],
        );
        let arena = Arena::from_tree(&tree, SizeBasis::Allocated);
        let area = Rect::new(0.0, 0.0, 1000.0, 600.0);
        let p = TreemapParams { header: 0.0, pad: [0.0; 3], ..TreemapParams::for_scale(1.0) };
        let l = layout_treemap(&arena, area, &p);
        let covered: f32 = l
            .leaves
            .iter()
            .map(|&i| {
                let r = l.rects[i as usize].rect;
                (r[2] - r[0]) * (r[3] - r[1])
            })
            .sum();
        assert!((covered - 600_000.0).abs() < 50.0, "covered {covered}");
        // Hit test finds a leaf and it is a real file.
        let hit = hit_leaf(&l, 10.0, 10.0).unwrap();
        assert!(!arena.nodes[hit as usize].is_dir);
        assert_eq!(arena.nodes[hit as usize].kind, Kind::Other);
        assert!(hit_leaf(&l, -5.0, 10.0).is_none());
    }

    #[test]
    fn cushion_ridge_peaks_in_the_middle() {
        let mut s = [0.0; 4];
        add_ridge(&mut s, 0.0, 100.0, 0.0, 50.0, 0.3);
        let z = |x: f32| s[1] * x * x + s[0] * x;
        assert!(z(50.0) > z(5.0) && z(50.0) > z(95.0));
        assert!(z(0.0).abs() < 1e-4 && z(100.0).abs() < 1e-3);
    }

    #[test]
    fn sunburst_angles_cover_children() {
        let tree = dir("root", vec![leaf("a", 750), leaf("b", 250)]);
        let arena = Arena::from_tree(&tree, SizeBasis::Allocated);
        let l = layout_sunburst(&arena, Rect::new(0.0, 0.0, 600.0, 600.0), 4);
        assert_eq!(l.arcs.len(), 2);
        let span: f32 = l.arcs.iter().map(|a| a.a1 - a.a0).sum();
        assert!((span - std::f32::consts::TAU).abs() < 1e-3);
        // 12 o'clock slightly to the right lies in the first (largest) arc.
        let (cx, cy) = l.center;
        let n = hit_arc(&l, cx + 5.0, cy - (l.hole + 10.0)).unwrap();
        assert_eq!(arena.nodes[n as usize].name, "a");
    }

    #[test]
    fn tiny_nodes_become_flat_leaves() {
        let tree = dir("root", vec![dir("a", vec![leaf("x", 1), leaf("y", 1)]), leaf("big", 100000)]);
        let arena = Arena::from_tree(&tree, SizeBasis::Allocated);
        let p = TreemapParams::for_scale(1.0);
        let l = layout_treemap(&arena, Rect::new(0.0, 0.0, 400.0, 300.0), &p);
        let a = arena.nodes.iter().position(|n| n.name == "a").unwrap();
        assert!(!l.rects[a].placed || l.rects[a].leaf);
    }
}
