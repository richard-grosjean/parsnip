//! Cropping, cross-screen composition and PNG encoding.

use std::io::Write;

use crate::{kwin::Shot, util::Res};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl RectF {
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn intersect(&self, o: &RectF) -> Option<RectF> {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        (r > x && b > y).then(|| RectF { x, y, w: r - x, h: b - y })
    }
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }
}

/// Device-pixel rect inside one screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RectI {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Map a logical rect (relative to the screen origin) to device pixels, clamped.
pub fn to_device(local: RectF, scale: f64, max_w: u32, max_h: u32) -> RectI {
    let x0 = ((local.x * scale).round().max(0.0) as u32).min(max_w);
    let y0 = ((local.y * scale).round().max(0.0) as u32).min(max_h);
    let x1 = ((local.right() * scale).round().max(0.0) as u32).min(max_w);
    let y1 = ((local.bottom() * scale).round().max(0.0) as u32).min(max_h);
    RectI { x: x0, y: y0, w: x1.saturating_sub(x0).max(1), h: y1.saturating_sub(y0).max(1) }
}

/// Encode rows of BGRA pixels as an RGB PNG, streaming row by row.
pub fn encode_png<'a>(w: u32, h: u32, row: impl Fn(u32) -> &'a [u8]) -> Res<Vec<u8>> {
    let mut out = Vec::with_capacity((w * h) as usize); // rough guess for screenshots
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast); // fdeflate ~1 GB/s, 35% smaller than Fastest
        let mut writer = enc.write_header()?;
        let mut sw = writer.stream_writer()?;
        let mut rgb = vec![0u8; w as usize * 3];
        for y in 0..h {
            for (s, d) in row(y).chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
            }
            sw.write_all(&rgb)?;
        }
        sw.finish()?;
    }
    Ok(out)
}

pub fn png_crop(shot: &Shot, r: RectI) -> Res<Vec<u8>> {
    let x = (r.x * 4) as usize;
    let len = (r.w * 4) as usize;
    encode_png(r.w, r.h, |y| {
        let s = ((r.y + y) * shot.stride) as usize + x;
        &shot.map[s..s + len]
    })
}

pub fn png_full(shot: &Shot) -> Res<Vec<u8>> {
    png_crop(shot, RectI { x: 0, y: 0, w: shot.width, h: shot.height })
}

pub struct Src<'a> {
    /// screen rect in global logical coordinates
    pub geom: RectF,
    /// device pixels per logical pixel
    pub scale: f64,
    pub shot: &'a Shot,
}

/// An owned BGRA image (used when the result needs drawing on, or is composed).
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

impl Img {
    pub fn png(&self) -> Res<Vec<u8>> {
        let stride = self.w as usize * 4;
        encode_png(self.w, self.h, |y| &self.px[y as usize * stride..][..stride])
    }
}

pub fn crop_img(shot: &Shot, r: RectI) -> Img {
    let (x, len) = ((r.x * 4) as usize, (r.w * 4) as usize);
    let mut px = Vec::with_capacity(len * r.h as usize);
    for y in 0..r.h {
        let s = ((r.y + y) * shot.stride) as usize + x;
        px.extend_from_slice(&shot.map[s..s + len]);
    }
    Img { w: r.w, h: r.h, px }
}

/// Compose a selection that spans screens with different scales, at `scale`
/// (the largest involved), bilinear-resampling only the screens that need it.
pub fn compose_img(sel: RectF, srcs: &[Src], scale: f64) -> Img {
    let w = (sel.w * scale).round().max(1.0) as u32;
    let h = (sel.h * scale).round().max(1.0) as u32;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for (dy, line) in buf.chunks_exact_mut(w as usize * 4).enumerate() {
        let gy = sel.y + (dy as f64 + 0.5) / scale;
        let mut last = 0usize;
        for (dx, px) in line.chunks_exact_mut(4).enumerate() {
            let gx = sel.x + (dx as f64 + 0.5) / scale;
            if !srcs[last].geom.contains(gx, gy) {
                match srcs.iter().position(|s| s.geom.contains(gx, gy)) {
                    Some(i) => last = i,
                    None => continue,
                }
            }
            let s = &srcs[last];
            let fx = (gx - s.geom.x) * s.scale - 0.5;
            let fy = (gy - s.geom.y) * s.scale - 0.5;
            px.copy_from_slice(&sample(s.shot, fx, fy));
        }
    }
    Img { w, h, px: buf }
}

fn sample(shot: &Shot, fx: f64, fy: f64) -> [u8; 4] {
    let maxx = shot.width as i64 - 1;
    let maxy = shot.height as i64 - 1;
    let x0 = fx.floor();
    let y0 = fy.floor();
    let (tx, ty) = (fx - x0, fy - y0);
    let cx = |x: i64| x.clamp(0, maxx) as usize;
    let cy = |y: i64| y.clamp(0, maxy) as u32;
    let (x0, y0) = (x0 as i64, y0 as i64);
    let (r0, r1) = (shot.row(cy(y0)), shot.row(cy(y0 + 1)));
    let (a, b) = (cx(x0) * 4, cx(x0 + 1) * 4);
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = r0[a + c] as f64 * (1.0 - tx) + r0[b + c] as f64 * tx;
        let bot = r1[a + c] as f64 * (1.0 - tx) + r1[b + c] as f64 * tx;
        out[c] = (top * (1.0 - ty) + bot * ty).round() as u8;
    }
    out
}
