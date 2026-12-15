//! Set-of-Mark `[1]..[N]` Anti-Overlap Renderer and Fast Pixel Action-Diff Gate.

use crate::types::{DiffReport, Point, Rect, SomTag, UiElement, WinglideError};
use image::{Rgba, RgbaImage};
use std::collections::BTreeMap;

// -- 5x7 Bitmap Font ----------------------------------------------------------

const GLYPH_W: u32 = 5;
const GLYPH_H: u32 = 7;

fn glyph_data(ch: char) -> Option<[u8; 7]> {
    Some(match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x0E, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0E, 0x11, 0x10, 0x0E, 0x01, 0x11, 0x0E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x0A, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '#' => [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        _ => return None,
    })
}

pub fn draw_bitmap_text(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    text: &str,
    scale: u32,
    fg: Rgba<u8>,
) {
    let scale = scale.max(1);
    let mut cursor_x = x;
    for ch in text.chars() {
        let upper = ch.to_ascii_uppercase();
        if let Some(rows) = glyph_data(upper) {
            for (gy, &row_bits) in rows.iter().enumerate() {
                for gx in 0..GLYPH_W {
                    if row_bits & (1 << (GLYPH_W - 1 - gx)) != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                let px = cursor_x + (gx * scale + sx) as i32;
                                let py = y + (gy as u32 * scale + sy) as i32;
                                if px >= 0
                                    && py >= 0
                                    && (px as u32) < img.width()
                                    && (py as u32) < img.height()
                                {
                                    img.put_pixel(px as u32, py as u32, fg);
                                }
                            }
                        }
                    }
                }
            }
            cursor_x += (GLYPH_W * scale + scale) as i32;
        } else if ch == ' ' {
            cursor_x += (GLYPH_W * scale + scale) as i32;
        }
    }
}

fn text_pixel_width(text: &str, scale: u32) -> u32 {
    let scale = scale.max(1);
    let n = text
        .chars()
        .filter(|c| glyph_data(c.to_ascii_uppercase()).is_some() || *c == ' ')
        .count() as u32;
    if n == 0 {
        return 0;
    }
    n * GLYPH_W * scale + (n - 1) * scale
}

fn text_pixel_height(scale: u32) -> u32 {
    GLYPH_H * scale.max(1)
}

// -- Drawing helpers ----------------------------------------------------------

const RED_BORDER: Rgba<u8> = Rgba([0xFF, 0x24, 0x42, 0xFF]);
const GREEN_BORDER: Rgba<u8> = Rgba([0x00, 0xC8, 0x53, 0xFF]);
const BLUE_BORDER: Rgba<u8> = Rgba([0x29, 0x79, 0xFF, 0xFF]);
const WHITE: Rgba<u8> = Rgba([0xFF, 0xFF, 0xFF, 0xFF]);
const BADGE_BG: Rgba<u8> = Rgba([0x20, 0x20, 0x20, 0xE0]);

fn border_color_for(control_type: &str) -> Rgba<u8> {
    let ct = control_type.to_lowercase();
    if ct.contains("button") || ct.contains("link") || ct.contains("hyperlink") {
        RED_BORDER
    } else if ct.contains("edit")
        || ct.contains("input")
        || ct.contains("text")
        || ct.contains("combo")
    {
        GREEN_BORDER
    } else {
        BLUE_BORDER
    }
}

fn draw_rect_border(img: &mut RgbaImage, r: &Rect, color: Rgba<u8>, thickness: u32) {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    for t in 0..thickness as i32 {
        for x in r.x.max(0)..r.right().min(iw) {
            let yt = r.y + t;
            let yb = r.bottom() - 1 - t;
            if yt >= 0 && yt < ih {
                img.put_pixel(x as u32, yt as u32, color);
            }
            if yb >= 0 && yb < ih && yb != yt {
                img.put_pixel(x as u32, yb as u32, color);
            }
        }
        for y in r.y.max(0)..r.bottom().min(ih) {
            let xl = r.x + t;
            let xr = r.right() - 1 - t;
            if xl >= 0 && xl < iw {
                img.put_pixel(xl as u32, y as u32, color);
            }
            if xr >= 0 && xr < iw && xr != xl {
                img.put_pixel(xr as u32, y as u32, color);
            }
        }
    }
}

fn fill_rect(img: &mut RgbaImage, r: &Rect, color: Rgba<u8>) {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    for y in r.y.max(0)..r.bottom().min(ih) {
        for x in r.x.max(0)..r.right().min(iw) {
            let p = img.get_pixel_mut(x as u32, y as u32);
            *p = blend_over(*p, color);
        }
    }
}

fn blend_over(base: Rgba<u8>, over: Rgba<u8>) -> Rgba<u8> {
    let a_over = over.0[3] as f32 / 255.0;
    let a_base = base.0[3] as f32 / 255.0;
    let out_a = a_over + a_base * (1.0 - a_over);
    if out_a <= f32::EPSILON {
        return Rgba([0, 0, 0, 0]);
    }
    let r = (over.0[0] as f32 * a_over + base.0[0] as f32 * a_base * (1.0 - a_over)) / out_a;
    let g = (over.0[1] as f32 * a_over + base.0[1] as f32 * a_base * (1.0 - a_over)) / out_a;
    let b = (over.0[2] as f32 * a_over + base.0[2] as f32 * a_base * (1.0 - a_over)) / out_a;
    Rgba([
        r.round().clamp(0.0, 255.0) as u8,
        g.round().clamp(0.0, 255.0) as u8,
        b.round().clamp(0.0, 255.0) as u8,
        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
    ])
}

// -- Minimum-occlusion badge layout helpers -----------------------------------

/// 1px white halo drawn around every badge.
const HALO: i32 = 1;
/// Upper bound on lattice probes in the fallback ring search for a single badge.
const MAX_FALLBACK_PROBES: usize = 40_000;
/// Number of local anchor candidates generated per node.
const N_CANDS: usize = 29;

/// Half-open integer box `[x0, x1) x [y0, y1)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct IBox {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl IBox {
    fn at(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x0: x, y0: y, x1: x + w, y1: y + h }
    }

    fn from_rect(r: &Rect) -> Self {
        Self { x0: r.x, y0: r.y, x1: r.right(), y1: r.bottom() }
    }

    fn inflate(self, d: i32) -> Self {
        Self { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }

    fn overlap_area(&self, o: &IBox) -> i64 {
        let w = (self.x1.min(o.x1) - self.x0.max(o.x0)).max(0) as i64;
        let h = (self.y1.min(o.y1) - self.y0.max(o.y0)).max(0) as i64;
        w * h
    }

    /// Squared Euclidean gap between two boxes (0 when touching or overlapping).
    fn gap_sq(&self, o: &IBox) -> i64 {
        let dx = (o.x0 - self.x1).max(self.x0 - o.x1).max(0) as i64;
        let dy = (o.y0 - self.y1).max(self.y0 - o.y1).max(0) as i64;
        dx * dx + dy * dy
    }

    fn to_rect(self) -> Rect {
        Rect::new(self.x0, self.y0, (self.x1 - self.x0).max(0) as u32, (self.y1 - self.y0).max(0) as u32)
    }
}

/// Uniform bucket grid over the canvas with an epoch-stamped dedup buffer, so queries
/// allocate nothing.
struct CellGrid {
    cell: i32,
    cols: i32,
    rows: i32,
    buckets: Vec<Vec<u32>>,
    stamp: Vec<u32>,
    epoch: u32,
}

impl CellGrid {
    fn new(canvas_w: i32, canvas_h: i32, cell: i32, n_ids: usize) -> Self {
        let cell = cell.max(8);
        let cols = ((canvas_w.max(1) + cell - 1) / cell).max(1);
        let rows = ((canvas_h.max(1) + cell - 1) / cell).max(1);
        Self {
            cell,
            cols,
            rows,
            buckets: vec![Vec::new(); (cols * rows) as usize],
            stamp: vec![0; n_ids],
            epoch: 0,
        }
    }

    fn cell_range(&self, b: &IBox) -> Option<(i32, i32, i32, i32)> {
        if b.x1 <= 0 || b.y1 <= 0 || b.x0 >= self.cols * self.cell || b.y0 >= self.rows * self.cell {
            return None;
        }
        let cx0 = (b.x0.max(0) / self.cell).min(self.cols - 1);
        let cy0 = (b.y0.max(0) / self.cell).min(self.rows - 1);
        let cx1 = ((b.x1 - 1).max(0) / self.cell).min(self.cols - 1);
        let cy1 = ((b.y1 - 1).max(0) / self.cell).min(self.rows - 1);
        Some((cx0, cy0, cx1, cy1))
    }

    fn insert(&mut self, id: u32, b: &IBox) {
        if let Some((cx0, cy0, cx1, cy1)) = self.cell_range(b) {
            for cy in cy0..=cy1 {
                for cx in cx0..=cx1 {
                    self.buckets[(cy * self.cols + cx) as usize].push(id);
                }
            }
        }
    }

    /// Visits every id whose box was inserted into a cell touched by `b`, exactly once.
    fn for_each_unique(&mut self, b: &IBox, mut f: impl FnMut(u32)) {
        let Some((cx0, cy0, cx1, cy1)) = self.cell_range(b) else {
            return;
        };
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.stamp.iter_mut().for_each(|s| *s = 0);
            self.epoch = 1;
        }
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                for &id in &self.buckets[(cy * self.cols + cx) as usize] {
                    let s = &mut self.stamp[id as usize];
                    if *s != self.epoch {
                        *s = self.epoch;
                        f(id);
                    }
                }
            }
        }
    }
}

/// Weighted element coverage: `O(c) = sum_j kappa_j * area(c intersect element_j)`, with the
/// owner's own weight halved so a badge may sit inside its element when nothing else fits.
struct OcclusionField {
    boxes: Vec<IBox>,
    kappa: Vec<i64>,
    grid: CellGrid,
}

impl OcclusionField {
    fn cost(&mut self, c: &IBox, owner: usize) -> i64 {
        let (boxes, kappa) = (&self.boxes, &self.kappa);
        let mut sum = 0i64;
        self.grid.for_each_unique(c, |j| {
            let j = j as usize;
            let a = c.overlap_area(&boxes[j]);
            if a > 0 {
                let k = if j == owner { (kappa[j] + 1) / 2 } else { kappa[j] };
                sum += k * a;
            }
        });
        sum
    }
}

/// Overlap between two badges including their 1px halos.
fn badge_overlap(a: &IBox, b: &IBox) -> i64 {
    a.inflate(HALO).overlap_area(&b.inflate(HALO))
}

/// The `i`-th lattice offset (in steps) on the Chebyshev ring of radius `r` (`8r` points).
fn ring_point(r: i32, i: i32) -> (i32, i32) {
    let side = i / (2 * r);
    let t = i % (2 * r);
    match side {
        0 => (-r + t, -r),
        1 => (r, -r + t),
        2 => (r - t, r),
        _ => (-r, r - t),
    }
}

#[derive(Debug, Clone, Copy)]
struct Cand {
    b: IBox,
    occ: i64,
    gap: i64,
    rank: u32,
}

/// 29 anchors around/inside `el` in preference order, clamped to the canvas.
fn gen_candidates(el: &IBox, bw: i32, bh: i32, cw: i32, ch: i32) -> [IBox; N_CANDS] {
    let g = HALO;
    let (x0, y0, x1, y1) = (el.x0, el.y0, el.x1, el.y1);
    let mx = (x0 + x1 - bw) / 2;
    let my = (y0 + y1 - bh) / 2;
    let pts: [(i32, i32); N_CANDS] = [
        // Outside, edge-aligned (8)
        (x0, y0 - bh - g),
        (x1 - bw, y0 - bh - g),
        (x0, y1 + g),
        (x1 - bw, y1 + g),
        (x0 - bw - g, y0),
        (x1 + g, y0),
        (x0 - bw - g, y1 - bh),
        (x1 + g, y1 - bh),
        // Outside, diagonal corners (4)
        (x0 - bw - g, y0 - bh - g),
        (x1 + g, y0 - bh - g),
        (x0 - bw - g, y1 + g),
        (x1 + g, y1 + g),
        // Outside, centered on each side (4)
        (mx, y0 - bh - g),
        (mx, y1 + g),
        (x0 - bw - g, my),
        (x1 + g, my),
        // Straddling the top/bottom edges (4)
        (x0, y0 - bh / 2),
        (x1 - bw, y0 - bh / 2),
        (x0, y1 - bh / 2),
        (x1 - bw, y1 - bh / 2),
        // Inside (9)
        (x0 + 2, y0 + 2),
        (x1 - bw - 2, y0 + 2),
        (x0 + 2, y1 - bh - 2),
        (x1 - bw - 2, y1 - bh - 2),
        (mx, y0 + 2),
        (mx, y1 - bh - 2),
        (x0 + 2, my),
        (x1 - bw - 2, my),
        (mx, my),
    ];
    let max_x = (cw - bw).max(0);
    let max_y = (ch - bh).max(0);
    let mut out = [IBox::default(); N_CANDS];
    for (o, &(x, y)) in out.iter_mut().zip(pts.iter()) {
        *o = IBox::at(x.clamp(0, max_x), y.clamp(0, max_y), bw, bh);
    }
    out
}

/// Closest pair of points `(on a, on b)` between two rects.
fn nearest_points(a: &Rect, b: &Rect) -> (Point, Point) {
    let axis = |a0: i32, a1: i32, b0: i32, b1: i32| -> (i32, i32) {
        if a1 <= b0 {
            (a1 - 1, b0)
        } else if b1 <= a0 {
            (a0, b1 - 1)
        } else {
            let m = (a0.max(b0) + a1.min(b1) - 1) / 2;
            (m, m)
        }
    };
    let (ax, bx) = axis(a.x, a.right(), b.x, b.right());
    let (ay, by) = axis(a.y, a.bottom(), b.y, b.bottom());
    (Point::new(ax, ay), Point::new(bx, by))
}

/// 1px Bresenham line, clipped to the image.
fn draw_line(img: &mut RgbaImage, p0: Point, p1: Point, color: Rgba<u8>) {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    let (mut x, mut y) = (p0.x, p0.y);
    let dx = (p1.x - x).abs();
    let dy = -(p1.y - y).abs();
    let sx = if x < p1.x { 1 } else { -1 };
    let sy = if y < p1.y { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        if x >= 0 && y >= 0 && x < iw && y < ih {
            img.put_pixel(x as u32, y as u32, color);
        }
        if x == p1.x && y == p1.y {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

// -- SomRenderer --------------------------------------------------------------

pub struct SomRenderer;

impl SomRenderer {
    const BADGE_SCALE: u32 = 2;
    const BADGE_PAD: i32 = 4;

    pub fn adaptive_scale(canvas_w: u32, canvas_h: u32) -> u32 {
        let longest = canvas_w.max(canvas_h);
        if longest <= 2000 {
            Self::BADGE_SCALE
        } else if longest <= 3000 {
            3
        } else if longest <= 4500 {
            4
        } else {
            5
        }
    }

    fn badge_size(tag_id: u32, scale: u32) -> (i32, i32) {
        let label = format!("[{tag_id}]");
        (
            text_pixel_width(&label, scale) as i32 + 2 * Self::BADGE_PAD,
            text_pixel_height(scale) as i32 + 2 * Self::BADGE_PAD,
        )
    }

    /// Two-phase minimum-occlusion Set-of-Mark layout. Phase A scores 29 local anchors per
    /// node against a uniform-grid occlusion field of all elements; Phase B places the most
    /// constrained nodes first, minimizing `(badge_halo_overlap, occlusion, gap_sq, rank)`,
    /// with a bounded lattice ring search when every local anchor collides. The result is
    /// aligned 1:1 with `nodes`.
    pub fn compute_badge_placements(
        &self,
        nodes: &[UiElement],
        canvas_w: u32,
        canvas_h: u32,
    ) -> Vec<(u32, Rect)> {
        let n = nodes.len();
        if n == 0 {
            return Vec::new();
        }
        let scale = Self::adaptive_scale(canvas_w, canvas_h);
        let (cw, ch) = (canvas_w as i32, canvas_h as i32);
        let th = text_pixel_height(scale) as i32 + 2 * Self::BADGE_PAD;
        let (tw_ref, _) = Self::badge_size(99, scale);
        let sizes: Vec<(i32, i32)> = nodes.iter().map(|nd| Self::badge_size(nd.tag_id, scale)).collect();
        let cell = (2 * tw_ref).max(32);

        // Phase A: occlusion field + candidate scoring.
        let boxes: Vec<IBox> = nodes.iter().map(|nd| IBox::from_rect(&nd.bounds)).collect();
        let kappa: Vec<i64> = nodes
            .iter()
            .map(|nd| {
                let (w, h) = (nd.bounds.width as i32, nd.bounds.height as i32);
                if w.min(h) <= 2 * th {
                    8
                } else if w >= 3 * tw_ref && h >= 3 * th {
                    1
                } else {
                    3
                }
            })
            .collect();
        let mut grid = CellGrid::new(cw, ch, cell, n);
        for (i, b) in boxes.iter().enumerate() {
            grid.insert(i as u32, b);
        }
        let mut field = OcclusionField { boxes, kappa, grid };

        let mut cands: Vec<Cand> = Vec::with_capacity(n * N_CANDS);
        let mut freedom: Vec<usize> = vec![0; n];
        for i in 0..n {
            let (bw, bh) = sizes[i];
            let el = field.boxes[i];
            for (rank, b) in gen_candidates(&el, bw, bh, cw, ch).into_iter().enumerate() {
                let occ = field.cost(&b.inflate(HALO), i);
                if occ == 0 {
                    freedom[i] += 1;
                }
                cands.push(Cand { b, occ, gap: b.gap_sq(&el), rank: rank as u32 });
            }
        }

        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| {
            let b = &field.boxes[i];
            let area = (b.x1 - b.x0).max(0) as i64 * (b.y1 - b.y0).max(0) as i64;
            (freedom[i], area, b.y0, b.x0, i)
        });

        // Phase B: greedy placement against already-placed badges.
        let mut placed_grid = CellGrid::new(cw, ch, cell, n);
        let mut placed: Vec<IBox> = vec![IBox::default(); n];
        let halo_cost = |pg: &mut CellGrid, placed: &[IBox], c: &IBox| -> i64 {
            let mut s = 0i64;
            pg.for_each_unique(&c.inflate(2 * HALO), |j| s += badge_overlap(c, &placed[j as usize]));
            s
        };

        for &i in &order {
            let (bw, bh) = sizes[i];
            let mut best: Option<((i64, i64, i64, u32), IBox)> = None;
            for c in &cands[i * N_CANDS..(i + 1) * N_CANDS] {
                let key = (halo_cost(&mut placed_grid, &placed, &c.b), c.occ, c.gap, c.rank);
                if best.as_ref().map_or(true, |(k, _)| key < *k) {
                    best = Some((key, c.b));
                }
            }
            let (best_key, mut chosen) = best.expect("N_CANDS > 0");

            if best_key.0 > 0 {
                // Every local anchor collides: search lattice rings around the best anchor.
                let (ax, ay) = (chosen.x0, chosen.y0);
                let (sx, sy) = (bw + 2 * HALO + 1, bh + 2 * HALO + 1);
                let (max_x, max_y) = ((cw - bw).max(0), (ch - bh).max(0));
                let el = field.boxes[i];
                let mut probes = 0usize;
                let mut r = 1i32;
                'rings: while probes < MAX_FALLBACK_PROBES {
                    if ax - r * sx < 0 && ax + r * sx > max_x && ay - r * sy < 0 && ay + r * sy > max_y {
                        break;
                    }
                    let mut ring_best: Option<((i64, i64), IBox)> = None;
                    for k in 0..8 * r {
                        probes += 1;
                        if probes > MAX_FALLBACK_PROBES {
                            break;
                        }
                        let (dx, dy) = ring_point(r, k);
                        let (x, y) = (ax + dx * sx, ay + dy * sy);
                        if x < 0 || y < 0 || x > max_x || y > max_y {
                            continue;
                        }
                        let b = IBox::at(x, y, bw, bh);
                        if halo_cost(&mut placed_grid, &placed, &b) > 0 {
                            continue;
                        }
                        let key = (field.cost(&b.inflate(HALO), i), b.gap_sq(&el));
                        if ring_best.as_ref().map_or(true, |(kk, _)| key < *kk) {
                            ring_best = Some((key, b));
                        }
                    }
                    if let Some((_, b)) = ring_best {
                        chosen = b;
                        break 'rings;
                    }
                    r += 1;
                }
            }

            placed[i] = chosen;
            placed_grid.insert(i as u32, &chosen);
        }

        nodes
            .iter()
            .zip(placed)
            .map(|(nd, b)| (nd.tag_id, b.to_rect()))
            .collect()
    }

    /// Draws borders (pass 1), leader lines for displaced badges (pass 2), and badges on top
    /// (pass 3) so no element border ever overdraws a badge.
    fn render_som_with_placements(
        &self,
        base: &RgbaImage,
        nodes: &[UiElement],
        placements: &[(u32, Rect)],
    ) -> (RgbaImage, String) {
        let mut img = base.clone();
        let (w, h) = (img.width(), img.height());
        let scale = Self::adaptive_scale(w, h);
        let border_thick = scale.clamp(2, 4);
        let pad = Self::BADGE_PAD;

        for node in nodes {
            draw_rect_border(&mut img, &node.bounds, border_color_for(&node.control_type), border_thick);
        }

        for (node, (_, badge)) in nodes.iter().zip(placements) {
            let (pa, pb) = nearest_points(badge, &node.bounds);
            let (dx, dy) = (pb.x - pa.x, pb.y - pa.y);
            if dx * dx + dy * dy > 8 {
                draw_line(&mut img, pa, pb, border_color_for(&node.control_type));
            }
        }

        let mut legend_lines: Vec<String> = Vec::with_capacity(nodes.len());
        for (node, (_, badge_rect)) in nodes.iter().zip(placements) {
            let outer = Rect::new(
                badge_rect.x - 1,
                badge_rect.y - 1,
                badge_rect.width + 2,
                badge_rect.height + 2,
            );
            draw_rect_border(&mut img, &outer, WHITE, 1);
            fill_rect(&mut img, badge_rect, BADGE_BG);
            let label = format!("[{}]", node.tag_id);
            draw_bitmap_text(&mut img, badge_rect.x + pad, badge_rect.y + pad, &label, scale, WHITE);

            let center = node.bounds.center();
            legend_lines.push(format!(
                "[{}] {} \"{}\" ({},{})",
                node.tag_id, node.control_type, node.name, center.x, center.y
            ));
        }

        (img, legend_lines.join("\n"))
    }

    /// Renders Set-of-Mark badges onto `img` (which represents `viewport` in physical desktop
    /// space, potentially with negative `viewport.x`/`viewport.y` on multi-monitor setups) while
    /// keeping `SomTag.target_rect` and `SomTag.target_center` in physical desktop coordinates.
    pub fn render_som_overlay_in_viewport(
        img: &RgbaImage,
        elements: &[UiElement],
        viewport: Rect,
    ) -> Result<(RgbaImage, BTreeMap<u32, SomTag>), WinglideError> {
        let local_elements: Vec<UiElement> = elements
            .iter()
            .map(|e| {
                let mut cloned = e.clone();
                cloned.bounds = Rect::new(
                    e.bounds.x - viewport.x,
                    e.bounds.y - viewport.y,
                    e.bounds.width,
                    e.bounds.height,
                );
                cloned
            })
            .collect();
        let renderer = SomRenderer;
        let placements =
            renderer.compute_badge_placements(&local_elements, img.width(), img.height());
        let (annotated, _) =
            renderer.render_som_with_placements(img, &local_elements, &placements);
        let mut map = BTreeMap::new();
        for (elem, (tag_id, badge_rect)) in elements.iter().zip(placements.iter()) {
            map.insert(
                *tag_id,
                SomTag {
                    tag_id: *tag_id,
                    label_rect: Rect::new(
                        badge_rect.x + viewport.x,
                        badge_rect.y + viewport.y,
                        badge_rect.width,
                        badge_rect.height,
                    ),
                    target_rect: elem.bounds,
                    target_center: elem.bounds.center(),
                    name: elem.name.clone(),
                    control_type: elem.control_type.clone(),
                },
            );
        }
        Ok((annotated, map))
    }

    /// Computes deterministic Set-of-Mark tag placements in `viewport` without allocating or
    /// drawing an `RgbaImage` canvas (`<1ms`, zero pixel I/O for `LegendOnly` fast mode).
    pub fn compute_tags_in_viewport(
        elements: &[UiElement],
        viewport: Rect,
    ) -> BTreeMap<u32, SomTag> {
        let local_elements: Vec<UiElement> = elements
            .iter()
            .map(|e| {
                let mut cloned = e.clone();
                cloned.bounds = Rect::new(
                    e.bounds.x - viewport.x,
                    e.bounds.y - viewport.y,
                    e.bounds.width,
                    e.bounds.height,
                );
                cloned
            })
            .collect();
        let renderer = SomRenderer;
        let placements = renderer.compute_badge_placements(
            &local_elements,
            viewport.width.max(1),
            viewport.height.max(1),
        );
        let mut map = BTreeMap::new();
        for (elem, (tag_id, badge_rect)) in elements.iter().zip(placements.iter()) {
            map.insert(
                *tag_id,
                SomTag {
                    tag_id: *tag_id,
                    label_rect: Rect::new(
                        badge_rect.x + viewport.x,
                        badge_rect.y + viewport.y,
                        badge_rect.width,
                        badge_rect.height,
                    ),
                    target_rect: elem.bounds,
                    target_center: elem.bounds.center(),
                    name: elem.name.clone(),
                    control_type: elem.control_type.clone(),
                },
            );
        }
        map
    }
}

// -- ActionDiffGate -----------------------------------------------------------

pub struct ActionDiffGate {
    pub per_pixel_threshold: u8,
    pub min_changed_ratio: f64,
}

impl Default for ActionDiffGate {
    fn default() -> Self {
        Self {
            per_pixel_threshold: 12,
            min_changed_ratio: 0.005,
        }
    }
}

impl ActionDiffGate {
    pub fn compare(
        &self,
        before: &RgbaImage,
        after: &RgbaImage,
    ) -> Result<DiffReport, WinglideError> {
        if before.dimensions() != after.dimensions() {
            return Err(WinglideError::InvalidArgument(
                "frame dimensions mismatch".into(),
            ));
        }
        let (w, h) = before.dimensions();
        let total = w as u64 * h as u64;
        let mut changed = 0u64;
        let mut min_x = w as i32;
        let mut min_y = h as i32;
        let mut max_x = -1i32;
        let mut max_y = -1i32;

        for y in 0..h {
            for x in 0..w {
                let bp = before.get_pixel(x, y);
                let ap = after.get_pixel(x, y);
                let dr = (bp.0[0] as i32 - ap.0[0] as i32).unsigned_abs();
                let dg = (bp.0[1] as i32 - ap.0[1] as i32).unsigned_abs();
                let db = (bp.0[2] as i32 - ap.0[2] as i32).unsigned_abs();
                let da = (bp.0[3] as i32 - ap.0[3] as i32).unsigned_abs();
                let rgb_avg = (dr + dg + db) / 3;
                let diff_metric = rgb_avg.max(da);
                let any_channel_changed = dr > 0 || dg > 0 || db > 0 || da > 0;
                if any_channel_changed && diff_metric >= self.per_pixel_threshold as u32 {
                    changed += 1;
                    let xi = x as i32;
                    let yi = y as i32;
                    if xi < min_x { min_x = xi; }
                    if xi > max_x { max_x = xi; }
                    if yi < min_y { min_y = yi; }
                    if yi > max_y { max_y = yi; }
                }
            }
        }

        let ratio = if total > 0 {
            changed as f64 / total as f64
        } else {
            0.0
        };
        let bbox = if changed > 0 {
            Some(Rect::new(
                min_x,
                min_y,
                (max_x - min_x + 1) as u32,
                (max_y - min_y + 1) as u32,
            ))
        } else {
            None
        };
        let min_ratio = if self.min_changed_ratio.is_finite() {
            self.min_changed_ratio.max(0.0)
        } else {
            0.005
        };

        let global_passed = changed > 0 && ratio >= min_ratio;
        Ok(DiffReport {
            changed_pixels: changed,
            total_pixels: total,
            changed_ratio: ratio,
            bounding_box: bbox,
            ui_changed: global_passed,
            local_roi_changed: None,
            global_changed: Some(global_passed),
            diagnostic: format!(
                "changed={changed}/{total} ({:.4}%), thr={}, min_ratio={}",
                ratio * 100.0,
                self.per_pixel_threshold,
                min_ratio,
            ),
        })
    }

    pub fn compare_frames(
        before: &RgbaImage,
        after: &RgbaImage,
    ) -> Result<DiffReport, WinglideError> {
        ActionDiffGate::default().compare(before, after)
    }

    /// Evaluates both global full-frame L1 pixel change AND local target-ROI L1 pixel change
    /// around `target_point` (radius `roi_radius_px`, default 80px) so localized UI state transitions
    /// (checkboxes, toggles, button active states) are detected alongside full-frame changes.
    pub fn compare_with_target_roi(
        &self,
        before: &RgbaImage,
        after: &RgbaImage,
        target_point: Option<Point>,
        roi_radius_px: u32,
    ) -> Result<DiffReport, WinglideError> {
        let mut report = self.compare(before, after)?;
        let Some(pt) = target_point else {
            return Ok(report);
        };
        let (w, h) = before.dimensions();
        if w == 0 || h == 0 {
            return Ok(report);
        }
        let r = roi_radius_px.clamp(16, 400) as i32;
        let x0 = (pt.x - r).clamp(0, w as i32 - 1) as u32;
        let y0 = (pt.y - r).clamp(0, h as i32 - 1) as u32;
        let x1 = (pt.x + r).clamp(0, w as i32 - 1) as u32;
        let y1 = (pt.y + r).clamp(0, h as i32 - 1) as u32;
        if x1 < x0 || y1 < y0 {
            return Ok(report);
        }
        let roi_total = (x1 - x0 + 1) as u64 * (y1 - y0 + 1) as u64;
        let mut roi_changed = 0u64;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let bp = before.get_pixel(x, y);
                let ap = after.get_pixel(x, y);
                let dr = (bp.0[0] as i32 - ap.0[0] as i32).unsigned_abs();
                let dg = (bp.0[1] as i32 - ap.0[1] as i32).unsigned_abs();
                let db = (bp.0[2] as i32 - ap.0[2] as i32).unsigned_abs();
                let da = (bp.0[3] as i32 - ap.0[3] as i32).unsigned_abs();
                let rgb_avg = (dr + dg + db) / 3;
                let diff_metric = rgb_avg.max(da);
                if (dr > 0 || dg > 0 || db > 0 || da > 0)
                    && diff_metric >= self.per_pixel_threshold as u32
                {
                    roi_changed += 1;
                }
            }
        }
        let roi_ratio = if roi_total > 0 {
            roi_changed as f64 / roi_total as f64
        } else {
            0.0
        };
        let min_ratio = if self.min_changed_ratio.is_finite() {
            self.min_changed_ratio.max(0.0)
        } else {
            0.005
        };
        let min_roi_pixels = (roi_total / 500).clamp(4, 20);
        let local_passed = roi_changed >= min_roi_pixels && roi_ratio >= (min_ratio * 0.5).max(0.002);
        let global_passed = report.ui_changed;
        report.local_roi_changed = Some(local_passed);
        report.global_changed = Some(global_passed);
        report.ui_changed = global_passed || local_passed;
        report.diagnostic = format!(
            "{} | roi=({},{}+-{}) roi_changed={roi_changed}/{roi_total} ({:.4}%), local_passed={local_passed}",
            report.diagnostic,
            pt.x,
            pt.y,
            r,
            roi_ratio * 100.0,
        );
        Ok(report)
    }

    pub fn compare_frames_at_target(
        before: &RgbaImage,
        after: &RgbaImage,
        target_point: Option<Point>,
        roi_radius_px: u32,
    ) -> Result<DiffReport, WinglideError> {
        ActionDiffGate::default().compare_with_target_roi(before, after, target_point, roi_radius_px)
    }

    /// Pre-action ambient-noise-adjusted ROI diff gate: subtracts per-pixel ambient dynamics
    /// observed between `pre_action` and `before` (e.g. blinking carets, spinners, animated ads)
    /// so steady-state background repaints do not masquerade as action-induced UI transitions.
    pub fn compare_with_ambient_baseline(
        &self,
        pre_action: Option<&RgbaImage>,
        before: &RgbaImage,
        after: &RgbaImage,
        target_point: Option<Point>,
        roi_radius_px: u32,
    ) -> Result<DiffReport, WinglideError> {
        let Some(pre) = pre_action.filter(|p| p.dimensions() == before.dimensions()) else {
            return self.compare_with_target_roi(before, after, target_point, roi_radius_px);
        };
        if before.dimensions() != after.dimensions() {
            return Err(WinglideError::InvalidArgument(format!(
                "frame dimension mismatch: before {:?} vs after {:?}",
                before.dimensions(),
                after.dimensions()
            )));
        }
        let (w, h) = before.dimensions();
        let total: u64 = (w as u64).saturating_mul(h as u64);
        if total == 0 {
            return Ok(DiffReport {
                changed_pixels: 0,
                total_pixels: 0,
                changed_ratio: 0.0,
                bounding_box: None,
                ui_changed: false,
                local_roi_changed: target_point.map(|_| false),
                global_changed: Some(false),
                diagnostic: "empty frame".into(),
            });
        }
        let thr = self.per_pixel_threshold as u32;
        let margin = (thr / 2).max(2);
        let pre_buf = pre.as_raw();
        let bef_buf = before.as_raw();
        let aft_buf = after.as_raw();

        let mut changed_pixels: u64 = 0;
        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = 0u32;
        let mut max_y = 0u32;

        let roi_bounds = target_point.map(|pt| {
            let r = roi_radius_px.clamp(16, 400) as i32;
            let x0 = pt.x.saturating_sub(r).clamp(0, w as i32 - 1) as u32;
            let y0 = pt.y.saturating_sub(r).clamp(0, h as i32 - 1) as u32;
            let x1 = pt.x.saturating_add(r).clamp(0, w as i32 - 1) as u32;
            let y1 = pt.y.saturating_add(r).clamp(0, h as i32 - 1) as u32;
            (x0, y0, x1, y1, r)
        });
        let mut roi_changed: u64 = 0;

        for y in 0..h {
            let row_off = (y as usize) * (w as usize) * 4;
            for x in 0..w {
                let i = row_off + (x as usize) * 4;
                let dr = (bef_buf[i] as i32 - aft_buf[i] as i32).unsigned_abs();
                let dg = (bef_buf[i + 1] as i32 - aft_buf[i + 1] as i32).unsigned_abs();
                let db = (bef_buf[i + 2] as i32 - aft_buf[i + 2] as i32).unsigned_abs();
                let da = (bef_buf[i + 3] as i32 - aft_buf[i + 3] as i32).unsigned_abs();
                let post_metric = ((dr + dg + db) / 3).max(da);
                if post_metric < thr {
                    continue;
                }
                let adr = (pre_buf[i] as i32 - bef_buf[i] as i32).unsigned_abs();
                let adg = (pre_buf[i + 1] as i32 - bef_buf[i + 1] as i32).unsigned_abs();
                let adb = (pre_buf[i + 2] as i32 - bef_buf[i + 2] as i32).unsigned_abs();
                let ada = (pre_buf[i + 3] as i32 - bef_buf[i + 3] as i32).unsigned_abs();
                let amb_metric = ((adr + adg + adb) / 3).max(ada);
                if post_metric <= amb_metric.saturating_add(margin) {
                    continue;
                }
                changed_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                if let Some((rx0, ry0, rx1, ry1, _)) = roi_bounds {
                    if x >= rx0 && x <= rx1 && y >= ry0 && y <= ry1 {
                        roi_changed += 1;
                    }
                }
            }
        }

        let changed_ratio = (changed_pixels as f64) / (total as f64);
        let min_ratio = if self.min_changed_ratio.is_finite() {
            self.min_changed_ratio.max(0.0)
        } else {
            0.005
        };
        let global_passed = changed_pixels > 0 && changed_ratio >= min_ratio;
        let mut ui_changed = global_passed;
        let mut local_roi_changed = None;
        let changed_bbox = if changed_pixels > 0 {
            Some(Rect::new(
                min_x as i32,
                min_y as i32,
                max_x - min_x + 1,
                max_y - min_y + 1,
            ))
        } else {
            None
        };
        let mut diagnostic = format!(
            "ambient_adjusted changed={changed_pixels}/{total} ({:.4}%), global_passed={global_passed}",
            changed_ratio * 100.0
        );
        if let Some((rx0, ry0, rx1, ry1, r)) = roi_bounds {
            let roi_total = (rx1 - rx0 + 1) as u64 * (ry1 - ry0 + 1) as u64;
            let roi_ratio = if roi_total > 0 {
                roi_changed as f64 / roi_total as f64
            } else {
                0.0
            };
            let min_roi_pixels = (roi_total / 500).clamp(4, 20);
            let local_passed = roi_changed >= min_roi_pixels && roi_ratio >= (min_ratio * 0.5).max(0.002);
            local_roi_changed = Some(local_passed);
            ui_changed = ui_changed || local_passed;
            let pt = target_point.unwrap();
            diagnostic = format!(
                "{diagnostic} | roi=({},{}+-{r}) roi_changed={roi_changed}/{roi_total} ({:.4}%), local_passed={local_passed}",
                pt.x,
                pt.y,
                roi_ratio * 100.0,
            );
        }
        Ok(DiffReport {
            changed_pixels,
            total_pixels: total,
            changed_ratio,
            bounding_box: changed_bbox,
            ui_changed,
            local_roi_changed,
            global_changed: Some(global_passed),
            diagnostic,
        })
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn test_target_roi_detects_small_checkbox_change_on_1080p() {
        let before = RgbaImage::from_pixel(1920, 1080, Rgba([240, 240, 240, 255]));
        let mut after = before.clone();
        // Change a tiny 10x10 checkbox state at (500, 400): 100 pixels = 0.0048% of 1080p (<< 0.5% global threshold)
        for y in 395..405 {
            for x in 495..505 {
                after.put_pixel(x, y, Rgba([20, 120, 255, 255]));
            }
        }
        let global_only = ActionDiffGate::compare_frames(&before, &after).unwrap();
        assert!(!global_only.ui_changed, "global 0.5% gate alone misses tiny 10x10 control");

        let roi_aware = ActionDiffGate::compare_frames_at_target(
            &before,
            &after,
            Some(Point::new(500, 400)),
            60,
        )
        .unwrap();
        assert!(roi_aware.ui_changed, "target-ROI gate must detect localized 10x10 control change");
    }

    #[test]
    fn test_ambient_baseline_rejects_blinking_spinner_and_keeps_true_click() {
        let mut pre = RgbaImage::from_pixel(800, 600, Rgba([245, 245, 245, 255]));
        let before = RgbaImage::from_pixel(800, 600, Rgba([245, 245, 245, 255]));
        let mut after_anim_only = before.clone();
        // Blinking 10x10 caret/spinner at (300, 300) toggles 245 <-> 40 both before and after click:
        for y in 295..305 {
            for x in 295..305 {
                pre.put_pixel(x, y, Rgba([40, 40, 40, 255]));
                after_anim_only.put_pixel(x, y, Rgba([40, 40, 40, 255]));
            }
        }
        let gate = ActionDiffGate::default();
        let false_pos = gate
            .compare_with_ambient_baseline(
                Some(&pre),
                &before,
                &after_anim_only,
                Some(Point::new(300, 300)),
                60,
            )
            .unwrap();
        assert!(
            !false_pos.ui_changed,
            "ambient blinking spinner present before action must not trigger false ui_changed"
        );

        let mut after_true_click = after_anim_only.clone();
        for y in 310..320 {
            for x in 310..320 {
                after_true_click.put_pixel(x, y, Rgba([10, 110, 250, 255]));
            }
        }
        let true_pos = gate
            .compare_with_ambient_baseline(
                Some(&pre),
                &before,
                &after_true_click,
                Some(Point::new(300, 300)),
                60,
            )
            .unwrap();
        assert!(
            true_pos.ui_changed,
            "genuine new control state change next to spinner must still pass"
        );
    }
}
