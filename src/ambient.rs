//! Ambient mode: the empty bars around the video glow with its edge colours.
//! A tiny picture of the whole screen area goes under the video layer
//! (z = -2); the terminal scales it up smoothly, which is the blur.

use base64::Engine;
use image::RgbaImage;
use std::io::Write;

const ID: u32 = 3;
/// Width of the ambient picture; its height follows the screen area.
const WIDTH: u32 = 64;

/// Where the video sits in the area, in pixels of the area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The video (aspect `video`) centred in an `area` of pixels, as underlay draws it.
pub fn video_rect(video: (u32, u32), area: (f32, f32)) -> Rect {
    let scale = (area.0 / video.0.max(1) as f32).min(area.1 / video.1.max(1) as f32);
    let (w, h) = (video.0 as f32 * scale, video.1 as f32 * scale);
    Rect {
        x: (area.0 - w) / 2.0,
        y: (area.1 - h) / 2.0,
        w,
        h,
    }
}

/// Worth drawing: the bars are at least one cell wide or tall.
pub fn has_bars(rect: Rect, area: (f32, f32), cell: (u16, u16)) -> bool {
    rect.x >= f32::from(cell.0) || rect.y >= f32::from(cell.1) || area.0 - rect.w >= 2.0 * f32::from(cell.0)
}

/// Average colour of a frame region given in 0..1 coordinates.
fn mean(frame: &RgbaImage, x0: f32, y0: f32, x1: f32, y1: f32) -> [f32; 3] {
    let (w, h) = frame.dimensions();
    let px = |v: f32, n: u32| ((v * n as f32) as u32).min(n.saturating_sub(1));
    let (ax, bx) = (px(x0, w), px(x1, w).max(px(x0, w)));
    let (ay, by) = (px(y0, h), px(y1, h).max(px(y0, h)));
    let step_x = ((bx - ax) / 6).max(1);
    let step_y = ((by - ay) / 6).max(1);
    let (mut sum, mut n) = ([0f32; 3], 0f32);
    let mut y = ay;
    while y <= by {
        let mut x = ax;
        while x <= bx {
            let p = frame.get_pixel(x, y);
            sum[0] += f32::from(p[0]);
            sum[1] += f32::from(p[1]);
            sum[2] += f32::from(p[2]);
            n += 1.0;
            x += step_x;
        }
        y += step_y;
    }
    sum.map(|s| s / n.max(1.0))
}

/// The glow picture for an `area` (pixels) with the video at `rect`: the
/// video's edge colours at full strength where they meet the video, fading
/// smoothly across the bar. `previous` (same size) is blended in so the glow
/// drifts instead of flickering.
pub fn glow(frame: &RgbaImage, area: (f32, f32), rect: Rect, previous: Option<&RgbaImage>) -> RgbaImage {
    let h = ((WIDTH as f32 * area.1 / area.0.max(1.0)).round() as u32).clamp(4, 64);
    let (sx, sy) = (area.0 / WIDTH as f32, area.1 / h as f32);
    // fade across the bar the pixel sits in (whole bar, at least a little reach)
    let bar_x = rect.x.max(area.0 * 0.04);
    let bar_y = rect.y.max(area.1 * 0.04);
    let mut img = RgbaImage::from_fn(WIDTH, h, |x, y| {
        let (px, py) = ((x as f32 + 0.5) * sx, (y as f32 + 0.5) * sy);
        let inside = px >= rect.x && px <= rect.x + rect.w && py >= rect.y && py <= rect.y + rect.h;
        if inside {
            return image::Rgba([0, 0, 0, 0]);
        }
        let nx = px.clamp(rect.x, rect.x + rect.w);
        let ny = py.clamp(rect.y, rect.y + rect.h);
        let (dx, dy) = ((px - nx).abs() / bar_x, (py - ny).abs() / bar_y);
        let t = (dx * dx + dy * dy).sqrt().min(1.0);
        // smooth fade: 1 at the video edge, 0 at the screen edge
        let fade = 1.0 - t * t * (3.0 - 2.0 * t);
        let (u, v) = ((nx - rect.x) / rect.w.max(1.0), (ny - rect.y) / rect.h.max(1.0));
        let r = 0.14;
        let c = mean(frame, (u - r).max(0.0), (v - r).max(0.0), (u + r).min(1.0), (v + r).min(1.0));
        // a little livelier, like YouTube's
        let l = (c[0] + c[1] + c[2]) / 3.0;
        let c = c.map(|v| (l + (v - l) * 1.35) * 1.1);
        image::Rgba([c[0].clamp(0.0, 255.0) as u8, c[1].clamp(0.0, 255.0) as u8, c[2].clamp(0.0, 255.0) as u8, (fade * 255.0) as u8])
    });
    if let Some(prev) = previous
        && prev.dimensions() == img.dimensions()
    {
        for (p, q) in img.pixels_mut().zip(prev.pixels()) {
            for i in 0..4 {
                p[i] = ((f32::from(p[i]) * 0.35) + (f32::from(q[i]) * 0.65)) as u8;
            }
        }
    }
    img
}

/// Escapes that put `img` under everything over `cols` x `rows` cells at the top left.
pub fn place(out: &mut Vec<u8>, img: &RgbaImage, cols: u16, rows: u16) {
    let (w, h) = img.dimensions();
    let data = base64::engine::general_purpose::STANDARD.encode(img.as_raw());
    let _ = write!(out, "\x1b7\x1b[1;1H");
    let bytes = data.as_bytes();
    let count = bytes.len().div_ceil(4096).max(1);
    for (i, chunk) in bytes.chunks(4096).enumerate() {
        let more = u8::from(i + 1 < count);
        if i == 0 {
            let _ = write!(out, "\x1b_Ga=T,f=32,s={w},v={h},i={ID},p={ID},c={cols},r={rows},q=2,C=1,z=-2,m={more};");
        } else {
            let _ = write!(out, "\x1b_Gm={more};");
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    out.extend_from_slice(b"\x1b8");
}

pub fn delete(out: &mut Vec<u8>) {
    let _ = write!(out, "\x1b_Ga=d,d=I,i={ID},q=2\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glow_is_clear_over_the_video_and_coloured_beside_it() {
        let frame = RgbaImage::from_pixel(16, 9, image::Rgba([200, 40, 40, 255]));
        let area = (1600.0, 600.0);
        let rect = video_rect((16, 9), area);
        assert!(rect.x > 200.0 && rect.y.abs() < 0.01);
        assert!(has_bars(rect, area, (10, 20)));
        let g = glow(&frame, area, rect, None);
        let mid = g.get_pixel(g.width() / 2, g.height() / 2);
        assert_eq!(mid[3], 0);
        let near = g.get_pixel((rect.x / (1600.0 / 64.0)) as u32 - 1, g.height() / 2);
        assert!(near[3] > 200 && near[0] > near[1]);
        let far = g.get_pixel(0, g.height() / 2);
        assert!(far[3] < near[3]);
    }
}
