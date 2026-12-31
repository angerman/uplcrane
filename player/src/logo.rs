//! Exact UPLC badge geometry (`03 · COBALT SWISS`).
//!
//! The five filled paths in
//! `uplc-dev/site/public/3a-cek88.svg` are pure straight-line
//! polygons (no curves). This module keeps the exact vertex
//! coordinates verbatim (viewBox `0 0 512 512`) so stripes can
//! rev +12 px on drag-over and the C/E/K load & eject wipes
//! animate independently. The white U and the three stripes
//! stay separate; only uniform scale + translate is applied.
//!
//! Never hand-redraw these paths: scale/opacity/translate only.

/// One SVG polygon in viewBox coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Polygon {
    /// Fill colour as `(r, g, b)`.
    pub rgb: (u8, u8, u8),
    /// Exact vertices from the SVG `d` attribute, in order.
    pub points: &'static [(f32, f32)],
}

/// Cobalt field (`M512 0L512 512L0 512L0 0Z`).
pub const FIELD: Polygon = Polygon {
    rgb: (0x0b, 0x2f, 0xd8),
    points: &[(512.0, 0.0), (512.0, 512.0), (0.0, 512.0), (0.0, 0.0)],
};

/// White U (`M155 340L200 400L304 400L379 340L436 112...`).
pub const U_POLY: Polygon = Polygon {
    rgb: (0xff, 0xff, 0xff),
    points: &[
        (155.0, 340.0),
        (200.0, 400.0),
        (304.0, 400.0),
        (379.0, 340.0),
        (436.0, 112.0),
        (356.0, 112.0),
        (304.5, 318.0),
        (292.0, 328.0),
        (248.0, 328.0),
        (240.5, 318.0),
        (292.0, 112.0),
        (212.0, 112.0),
    ],
};

/// C stripe, red (`M212 112L200 160L64 160L76 112Z`).
pub const C_POLY: Polygon = Polygon {
    rgb: (0xff, 0x3b, 0x2b),
    points: &[(212.0, 112.0), (200.0, 160.0), (64.0, 160.0), (76.0, 112.0)],
};

/// E stripe, orange (`M196 176L184 224L80 224L92 176Z`).
pub const E_POLY: Polygon = Polygon {
    rgb: (0xff, 0x8c, 0x1c),
    points: &[(196.0, 176.0), (184.0, 224.0), (80.0, 224.0), (92.0, 176.0)],
};

/// K stripe, yellow (`M180 240L168 288L96 288L108 240Z`).
pub const K_POLY: Polygon = Polygon {
    rgb: (0xff, 0xc7, 0x1f),
    points: &[(180.0, 240.0), (168.0, 288.0), (96.0, 288.0), (108.0, 240.0)],
};

/// All five exact paths, field first.
pub const ALL: [Polygon; 5] = [FIELD, U_POLY, C_POLY, E_POLY, K_POLY];

/// The three stripes in wipe order (C, E, K).
pub const STRIPES: [Polygon; 3] = [C_POLY, E_POLY, K_POLY];

/// Scale a viewBox point into a target rect: uniform `contain`
/// fit, centred.
pub fn place(
    target: (f32, f32, f32, f32),
    view: (f32, f32, f32, f32),
    p: (f32, f32),
) -> (f32, f32) {
    let (tx, ty, tw, th) = target;
    let (vx, vy, vw, vh) = view;
    let s = (tw / vw).min(th / vh);
    let ox = tx + (tw - vw * s) / 2.0 - vx * s;
    let oy = ty + (th - vh * s) / 2.0 - vy * s;
    (ox + p.0 * s, oy + p.1 * s)
}

/// Signed doubled area of a vertex loop (shoelace): positive
/// for counter-clockwise winding.
fn signed_area2(pts: &[(f32, f32)]) -> f32 {
    let mut a = 0.0f32;
    for i in 0..pts.len() {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % pts.len()];
        a += x0 * y1 - x1 * y0;
    }
    a
}

/// Unsigned area of a polygon.
pub fn area(poly: &Polygon) -> f32 {
    signed_area2(poly.points).abs() / 2.0
}

/// Point-in-triangle test (barycentric sign method).
fn point_in_triangle(p: (f32, f32), tri: [(f32, f32); 3]) -> bool {
    let sign = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| {
        (a.0 - c.0) * (b.1 - c.1) - (b.0 - c.0) * (a.1 - c.1)
    };
    let (d1, d2, d3) = (
        sign(p, tri[0], tri[1]),
        sign(p, tri[1], tri[2]),
        sign(p, tri[2], tri[0]),
    );
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

/// Triangulate a simple polygon with ear clipping. Returns
/// `n - 2` triangles referencing the exact input vertices, so
/// rendering is pixel-exact with zero heavy dependencies. All
/// five badge paths are simple straight-line polygons.
pub fn triangulate(poly: &Polygon) -> Vec<[(f32, f32); 3]> {
    let mut pts: Vec<(f32, f32)> = poly.points.to_vec();
    // Work counter-clockwise so convex ears have positive area.
    if signed_area2(&pts) < 0.0 {
        pts.reverse();
    }
    let mut tris = Vec::new();
    // Guard: a simple polygon always has an ear; the cap stops
    // pathological input from looping forever.
    let mut guard = pts.len() * pts.len() + 8;
    while pts.len() > 3 && guard > 0 {
        guard -= 1;
        let n = pts.len();
        let mut ear = None;
        for i in 0..n {
            let prev = pts[(i + n - 1) % n];
            let cur = pts[i];
            let next = pts[(i + 1) % n];
            // Convex corner?
            let cross = (cur.0 - prev.0) * (next.1 - cur.1) - (cur.1 - prev.1) * (next.0 - cur.0);
            if cross <= 0.0 {
                continue;
            }
            // No other vertex inside the candidate ear?
            let tri = [prev, cur, next];
            if (0..n).any(|j| j != (i + n - 1) % n && j != i && j != (i + 1) % n && point_in_triangle(pts[j], tri)) {
                continue;
            }
            ear = Some(i);
            break;
        }
        match ear {
            Some(i) => {
                let n = pts.len();
                tris.push([pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]]);
                pts.remove(i);
            }
            None => break,
        }
    }
    if pts.len() == 3 {
        tris.push([pts[0], pts[1], pts[2]]);
    }
    tris
}

/// Bounding box of a polygon `(min_x, min_y, max_x, max_y)`.
pub fn bbox(poly: &Polygon) -> (f32, f32, f32, f32) {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x, y) in poly.points {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    (min_x, min_y, max_x, max_y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_five_paths_are_present_with_exact_vertex_counts() {
        assert_eq!(FIELD.points.len(), 4);
        assert_eq!(U_POLY.points.len(), 12);
        assert_eq!(C_POLY.points.len(), 4);
        assert_eq!(E_POLY.points.len(), 4);
        assert_eq!(K_POLY.points.len(), 4);
        assert_eq!(ALL.len(), 5);
        assert_eq!(STRIPES.len(), 3);
    }

    #[test]
    fn vertices_match_the_svg_path_data_verbatim() {
        assert_eq!(
            U_POLY.points[0],
            (155.0, 340.0),
            "U must start at M155 340"
        );
        assert_eq!(U_POLY.points[5], (356.0, 112.0));
        assert_eq!(U_POLY.points[11], (212.0, 112.0));
        assert_eq!(C_POLY.points, &[(212.0, 112.0), (200.0, 160.0), (64.0, 160.0), (76.0, 112.0)]);
        assert_eq!(E_POLY.points, &[(196.0, 176.0), (184.0, 224.0), (80.0, 224.0), (92.0, 176.0)]);
        assert_eq!(K_POLY.points, &[(180.0, 240.0), (168.0, 288.0), (96.0, 288.0), (108.0, 240.0)]);
    }

    #[test]
    fn brand_colours_are_exact() {
        assert_eq!(FIELD.rgb, (0x0b, 0x2f, 0xd8));
        assert_eq!(U_POLY.rgb, (0xff, 0xff, 0xff));
        assert_eq!(C_POLY.rgb, (0xff, 0x3b, 0x2b));
        assert_eq!(E_POLY.rgb, (0xff, 0x8c, 0x1c));
        assert_eq!(K_POLY.rgb, (0xff, 0xc7, 0x1f));
    }

    #[test]
    fn stripes_stack_vertically_without_overlap() {
        let (_, c_top, _, c_bottom) = (bbox(&C_POLY).1, bbox(&C_POLY).1, bbox(&C_POLY).2, bbox(&C_POLY).3);
        let e_top = bbox(&E_POLY).1;
        let e_bottom = bbox(&E_POLY).3;
        let k_top = bbox(&K_POLY).1;
        assert!(c_bottom <= e_top, "C above E: {c_bottom} <= {e_top}");
        assert!(e_bottom <= k_top, "E above K: {e_bottom} <= {k_top}");
        let _ = c_top;
    }

    #[test]
    fn place_maps_viewbox_corners_into_target() {
        let tl = place((0.0, 0.0, 100.0, 100.0), (0.0, 0.0, 512.0, 512.0), (0.0, 0.0));
        let br = place((0.0, 0.0, 100.0, 100.0), (0.0, 0.0, 512.0, 512.0), (512.0, 512.0));
        assert!((tl.0 - 0.0).abs() < 1e-4 && (tl.1 - 0.0).abs() < 1e-4);
        assert!((br.0 - 100.0).abs() < 1e-4 && (br.1 - 100.0).abs() < 1e-4);
        // Non-square target centres the badge.
        let mid = place((0.0, 0.0, 200.0, 100.0), (0.0, 0.0, 512.0, 512.0), (256.0, 256.0));
        assert!((mid.0 - 100.0).abs() < 1e-4 && (mid.1 - 50.0).abs() < 1e-4);
    }

    #[test]
    fn triangulation_is_exact_vertex_subset_with_full_area() {
        for poly in [FIELD, U_POLY, C_POLY, E_POLY, K_POLY] {
            let tris = triangulate(&poly);
            assert_eq!(
                tris.len(),
                poly.points.len() - 2,
                "n-2 triangles for {}-gon",
                poly.points.len()
            );
            // Every triangle vertex is an exact input vertex.
            for tri in &tris {
                for v in tri {
                    assert!(
                        poly.points.contains(v),
                        "triangle vertex {v:?} not in polygon"
                    );
                }
            }
            // Area is conserved: no gaps, no overlaps.
            let tri_area: f32 = tris
                .iter()
                .map(|t| {
                    ((t[1].0 - t[0].0) * (t[2].1 - t[0].1)
                        - (t[2].0 - t[0].0) * (t[1].1 - t[0].1))
                        .abs()
                        / 2.0
                })
                .sum();
            let rel = (tri_area - area(&poly)).abs() / area(&poly).max(1.0);
            assert!(rel < 1e-4, "area conserved: {tri_area} vs {}", area(&poly));
        }
    }

    #[test]
    fn badge_bounding_box_sane() {
        let (x0, y0, x1, y1) = bbox(&U_POLY);
        assert!(x0 >= 150.0 && x1 <= 440.0, "U x-range {x0}..{x1}");
        assert!(y0 >= 110.0 && y1 <= 402.0, "U y-range {y0}..{y1}");
    }
}
