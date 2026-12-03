//! Minimal software drawing for the small UI panels (label + toolbar).
//! Buffers are premultiplied BGRA (wl_shm ARGB8888).

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};

pub struct Canvas<'a> {
    pub buf: &'a mut [u8],
    pub w: i32,
    pub h: i32,
}

/// Premultiplied BGRA color from straight RGBA.
pub fn rgba(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    let m = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
    [m(b), m(g), m(r), a]
}

#[inline]
fn blend(dst: &mut [u8], src: [u8; 4], cov: f32) {
    if cov <= 0.0 {
        return;
    }
    let cov = cov.min(1.0);
    let sa = src[3] as f32 * cov;
    let inv = 1.0 - sa / 255.0;
    for i in 0..4 {
        dst[i] = (src[i] as f32 * cov + dst[i] as f32 * inv).round().min(255.0) as u8;
    }
}

impl Canvas<'_> {
    pub fn clear(&mut self) {
        self.buf.fill(0);
    }

    /// Anti-aliased rounded rectangle.
    pub fn round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: [u8; 4]) {
        let x0 = x.floor().max(0.0) as i32;
        let y0 = y.floor().max(0.0) as i32;
        let x1 = ((x + w).ceil() as i32).min(self.w);
        let y1 = ((y + h).ceil() as i32).min(self.h);
        let r = r.min(w / 2.0).min(h / 2.0);
        for py in y0..y1 {
            for px in x0..x1 {
                let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
                // signed distance to rounded rect
                let qx = (cx - (x + w / 2.0)).abs() - (w / 2.0 - r);
                let qy = (cy - (y + h / 2.0)).abs() - (h / 2.0 - r);
                let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
                let cov = (0.5 - outside).clamp(0.0, 1.0);
                let i = ((py * self.w + px) * 4) as usize;
                blend(&mut self.buf[i..i + 4], c, cov);
            }
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: [u8; 4]) {
        self.round_rect(cx - r, cy - r, r * 2.0, r * 2.0, r, c);
    }

    /// Anti-aliased round-capped line segment of radius `r` in one opaque color.
    /// Pixels keep the max coverage instead of blending, so joints and overlapping
    /// strokes stay uniform. Returns the touched pixel rect [x, y, w, h].
    pub fn ink_segment(&mut self, a: (f32, f32), b: (f32, f32), r: f32, rgb: (u8, u8, u8)) -> Option<[i32; 4]> {
        let x0 = ((a.0.min(b.0) - r - 1.0).floor() as i32).max(0);
        let y0 = ((a.1.min(b.1) - r - 1.0).floor() as i32).max(0);
        let x1 = ((a.0.max(b.0) + r + 1.0).ceil() as i32).min(self.w);
        let y1 = ((a.1.max(b.1) + r + 1.0).ceil() as i32).min(self.h);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let l2 = dx * dx + dy * dy;
        for py in y0..y1 {
            for px in x0..x1 {
                let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
                let t = if l2 > 0.0 { (((cx - a.0) * dx + (cy - a.1) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
                let (qx, qy) = (a.0 + t * dx - cx, a.1 + t * dy - cy);
                let cov = (r + 0.5 - (qx * qx + qy * qy).sqrt()).clamp(0.0, 1.0);
                let al = (cov * 255.0).round() as u8;
                let i = ((py * self.w + px) * 4) as usize;
                if al > self.buf[i + 3] {
                    self.buf[i..i + 4].copy_from_slice(&rgba(rgb.0, rgb.1, rgb.2, al));
                }
            }
        }
        Some([x0, y0, x1 - x0, y1 - y0])
    }
}

/// Annotation color and line width (logical px).
pub const INK: (u8, u8, u8) = (237, 21, 21);
pub const INK_WIDTH: f64 = 4.0;

/// A freehand stroke in global logical coordinates.
pub struct Stroke {
    pub pts: Vec<(f64, f64)>,
}

/// Draw strokes into a transparent premultiplied canvas; pixel = (global - origin) * k.
pub fn paint_strokes(cv: &mut Canvas, strokes: &[Stroke], origin: (f64, f64), k: f64) {
    let r = (INK_WIDTH / 2.0 * k) as f32;
    let map = |p: (f64, f64)| (((p.0 - origin.0) * k) as f32, ((p.1 - origin.1) * k) as f32);
    for s in strokes {
        let mut prev = map(s.pts[0]);
        cv.ink_segment(prev, prev, r, INK);
        for &p in &s.pts[1..] {
            let q = map(p);
            cv.ink_segment(prev, q, r, INK);
            prev = q;
        }
    }
}

/// Premultiplied `src` over `dst`, same size.
pub fn composite_over(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let a = s[3] as u32;
        if a == 0 {
            continue;
        }
        let inv = 255 - a;
        for i in 0..3 {
            d[i] = (s[i] as u32 + (d[i] as u32 * inv + 127) / 255).min(255) as u8;
        }
    }
}

pub struct Text {
    font: FontVec,
}

impl Text {
    pub fn load() -> Option<Text> {
        // known paths first (no process spawn); fc-match only as a fallback
        const PATHS: [&str; 4] = [
            "/usr/share/fonts/noto/NotoSans-Medium.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        ];
        let font = PATHS.iter().filter_map(|p| std::fs::read(p).ok()).find_map(|b| FontVec::try_from_vec(b).ok()).or_else(|| {
            let out = std::process::Command::new("fc-match").args(["-f", "%{file}", "sans-serif:weight=medium"]).output().ok()?;
            FontVec::try_from_vec(std::fs::read(String::from_utf8_lossy(&out.stdout).as_ref()).ok()?).ok()
        })?;
        Some(Text { font })
    }

    pub fn width(&self, s: &str, px: f32) -> f32 {
        let f = self.font.as_scaled(PxScale::from(px));
        let mut w = 0.0;
        let mut prev = None;
        for ch in s.chars() {
            let id = f.glyph_id(ch);
            if let Some(p) = prev {
                w += f.kern(p, id);
            }
            w += f.h_advance(id);
            prev = Some(id);
        }
        w
    }

    /// Draw text with its vertical center at `cy`.
    pub fn draw(&self, cv: &mut Canvas, s: &str, x: f32, cy: f32, px: f32, c: [u8; 4]) {
        let scale = PxScale::from(px);
        let f = self.font.as_scaled(scale);
        let baseline = cy + (f.ascent() + f.descent()) / 2.0;
        let mut pen = x;
        let mut prev = None;
        for ch in s.chars() {
            let id = f.glyph_id(ch);
            if let Some(p) = prev {
                pen += f.kern(p, id);
            }
            let g = id.with_scale_and_position(scale, point(pen, baseline));
            pen += f.h_advance(id);
            prev = Some(id);
            if let Some(og) = self.font.outline_glyph(g) {
                let b = og.px_bounds();
                og.draw(|gx, gy, cov| {
                    let px = b.min.x as i32 + gx as i32;
                    let py = b.min.y as i32 + gy as i32;
                    if px >= 0 && py >= 0 && px < cv.w && py < cv.h {
                        let i = ((py * cv.w + px) * 4) as usize;
                        blend(&mut cv.buf[i..i + 4], c, cov);
                    }
                });
            }
        }
    }
}
