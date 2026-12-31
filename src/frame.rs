//! Scaling and JPEG for the two models.

use crate::desk::{Rect, Shot};
use anyhow::Result;
use fast_image_resize::{images::Image, images::ImageRef, FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

/// The frame sizes Dexter-1 was trained on.
const DEXTER_SIZES: [(u32, u32); 4] = [(1366, 768), (1280, 800), (1512, 982), (1024, 768)];

/// A picture for a model, and where its content lies on the desktop.
#[derive(Clone)]
pub struct View {
    pub jpeg: Vec<u8>,
    pub w: u32,
    pub h: u32,
    /// Content inside the picture (the rest is black bars), in pixels.
    inner: [f64; 4],
    screen: Rect,
    /// 16x9 brightness grid, to tell a hover highlight from a new screen.
    pub thumb: Vec<u8>,
}

impl View {
    /// Picture coordinates (0..1) to the desktop.
    pub fn to_screen(&self, x: f64, y: f64) -> (f64, f64) {
        let u = ((x * self.w as f64 - self.inner[0]) / self.inner[2]).clamp(0.0, 1.0);
        let v = ((y * self.h as f64 - self.inner[1]) / self.inner[3]).clamp(0.0, 1.0);
        let s = &self.screen;
        // Stay inside the monitor: its far edge belongs to the next one.
        ((s.x + u * s.w).min(s.x + s.w - 1.0), (s.y + v * s.h).min(s.y + s.h - 1.0))
    }
    pub fn locate(&self, x: f64, y: f64) -> (f64, f64) {
        let s = &self.screen;
        let u = ((x - s.x) / s.w).clamp(0.0, 1.0);
        let v = ((y - s.y) / s.h).clamp(0.0, 1.0);
        ((self.inner[0] + u * self.inner[2]) / self.w as f64, (self.inner[1] + v * self.inner[3]) / self.h as f64)
    }
    /// How many cells of the brightness grid differ, 0..1.
    pub fn changed(&self, o: &View) -> f64 {
        diff(&self.thumb, &o.thumb)
    }
}

pub fn diff(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 1.0;
    }
    a.iter().zip(b).filter(|(a, b)| a.abs_diff(**b) > 2).count() as f64 / a.len() as f64
}

pub struct Scaler {
    r: Resizer,
}

impl Scaler {
    pub fn new() -> Self {
        Self { r: Resizer::new() }
    }

    fn scale(&mut self, s: &Shot, crop: Option<[f64; 4]>, w: u32, h: u32, f: FilterType) -> Result<Vec<u8>> {
        let src = ImageRef::new(s.w as u32, s.h as u32, &s.px, PixelType::U8x4)?;
        let mut dst = Image::new(w, h, PixelType::U8x4);
        let mut o = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(f)).use_alpha(false);
        if let Some([x, y, cw, ch]) = crop {
            o = o.crop(x, y, cw, ch);
        }
        self.r.resize(&src, &mut dst, &o)?;
        Ok(dst.into_vec())
    }

    pub fn planner(&mut self, s: &Shot, width: u32) -> Result<Vec<u8>> {
        let w = width.min(s.w as u32).max(64);
        let h = ((s.h as f64 * w as f64 / s.w as f64).round() as u32).max(1);
        let px = self.scale(s, None, w, h, FilterType::Lanczos3)?;
        jpeg(&px, w, h, 80, SamplingFactor::R_4_2_0)
    }

    /// On an ultrawide screen, only the focused window: fitting all of it would shrink the text away.
    fn region(s: &Shot, focus: Option<&Rect>) -> (Rect, Option<[f64; 4]>) {
        let all = s.rect;
        let win = focus.filter(|_| all.w / all.h > 2.0).and_then(|f| f.intersect(&all)).filter(|r| r.w > 200.0 && r.h > 200.0);
        match win {
            Some(r) => {
                let k = s.w as f64 / all.w;
                (r, Some([(r.x - all.x) * k, (r.y - all.y) * k, r.w * k, r.h * k]))
            }
            None => (all, None),
        }
    }

    /// A sharp picture for finding things to click: icons vanish in a smaller one.
    pub fn sharp(&mut self, s: &Shot, focus: Option<&Rect>, width: u32) -> Result<View> {
        let (screen, crop) = Self::region(s, focus);
        let real = crop.map_or(s.w as f64, |c| c[2]);
        // Portrait screens get the same number of pixels, not the same width.
        let w = (width as f64 * (screen.w / screen.h * 9.0 / 16.0).sqrt().min(1.0)).min(real).max(64.0);
        let (w, h) = (w.round() as u32, (w * screen.h / screen.w).round().max(1.0) as u32);
        let px = self.scale(s, crop, w, h, FilterType::Lanczos3)?;
        Ok(View { jpeg: jpeg(&px, w, h, 88, SamplingFactor::R_4_4_4)?, w, h, inner: [0.0, 0.0, w as f64, h as f64], screen, thumb: self.thumb(s)? })
    }

    /// Fits the screen, or `focus` on ultrawide screens, into the closest trained size.
    pub fn dexter(&mut self, s: &Shot, focus: Option<&Rect>) -> Result<View> {
        let (screen, crop) = Self::region(s, focus);
        let aspect = screen.w / screen.h;
        let gap = |c: &(u32, u32)| (c.0 as f64 / c.1 as f64 / aspect).ln().abs();
        let (w, h) = *DEXTER_SIZES.iter().min_by(|a, b| gap(a).total_cmp(&gap(b))).unwrap_or(&DEXTER_SIZES[0]);
        let k = (w as f64 / screen.w).min(h as f64 / screen.h);
        let (mut iw, mut ih) = ((screen.w * k).round() as u32, (screen.h * k).round() as u32);
        // A hair off (1366x768 is not exactly 16:9): stretch instead of adding one-pixel bars.
        if w - iw.min(w) <= 4 && h - ih.min(h) <= 4 {
            (iw, ih) = (w, h);
        }
        let (ox, oy) = ((w - iw) / 2, (h - ih) / 2);
        let img = self.scale(s, crop, iw, ih, FilterType::Lanczos3)?;
        let px = if (iw, ih) == (w, h) {
            img
        } else {
            let mut full = vec![0u8; (w * h * 4) as usize];
            for y in 0..ih as usize {
                let d = ((y + oy as usize) * w as usize + ox as usize) * 4;
                let n = iw as usize * 4;
                full[d..d + n].copy_from_slice(&img[y * n..(y + 1) * n]);
            }
            full
        };
        Ok(View {
            jpeg: jpeg(&px, w, h, 50, SamplingFactor::R_4_2_0)?,
            w,
            h,
            inner: [ox as f64, oy as f64, iw as f64, ih as f64],
            screen,
            thumb: self.thumb(s)?,
        })
    }

    /// A game's window as its player model saw games: 640x360, with the sides of wider windows cut off.
    pub fn game(&mut self, s: &Shot, window: Option<&Rect>) -> Result<Vec<u8>> {
        let r = window.and_then(|w| w.intersect(&s.rect)).filter(|r| r.w > 100.0 && r.h > 100.0).unwrap_or(s.rect);
        let k = s.w as f64 / s.rect.w;
        let w = r.w.min(r.h * 16.0 / 9.0);
        let left = r.x - s.rect.x + (r.w - w) / 2.0;
        let px = self.scale(s, Some([left * k, (r.y - s.rect.y) * k, w * k, r.h * k]), 640, 360, FilterType::Lanczos3)?;
        jpeg(&px, 640, 360, 88, SamplingFactor::R_4_2_0)
    }

    /// The surroundings of a point, enlarged, for aiming a second time: on a picture of the whole
    /// screen, a star and the checkbox beside it are only a few pixels apart.
    pub fn around(&mut self, s: &Shot, x: f64, y: f64) -> Result<View> {
        let k = s.w as f64 / s.rect.w;
        let (w, h) = (480f64.min(s.rect.w), 270f64.min(s.rect.h));
        let left = (x - s.rect.x - w / 2.0).clamp(0.0, s.rect.w - w);
        let top = (y - s.rect.y - h / 2.0).clamp(0.0, s.rect.h - h);
        let (pw, ph) = ((w * 2.0).round() as u32, (h * 2.0).round() as u32);
        let px = self.scale(s, Some([left * k, top * k, w * k, h * k]), pw, ph, FilterType::Lanczos3)?;
        let screen = Rect { x: s.rect.x + left, y: s.rect.y + top, w, h };
        Ok(View { jpeg: jpeg(&px, pw, ph, 88, SamplingFactor::R_4_4_4)?, w: pw, h: ph, inner: [0.0, 0.0, pw as f64, ph as f64], screen, thumb: vec![] })
    }

    /// A close-up of what is around a point on the desktop.
    pub fn closeup(&mut self, s: &Shot, x: f64, y: f64) -> Result<Vec<u8>> {
        let k = s.w as f64 / s.rect.w;
        let (w, h) = ((320.0 * k).min(s.w as f64), (80.0 * k).min(s.h as f64));
        let left = ((x - s.rect.x) * k - w / 2.0).clamp(0.0, s.w as f64 - w);
        let top = ((y - s.rect.y) * k - h / 2.0).clamp(0.0, s.h as f64 - h);
        let px = self.scale(s, Some([left, top, w, h]), 320, 80, FilterType::Lanczos3)?;
        jpeg(&px, 320, 80, 88, SamplingFactor::R_4_4_4)
    }

    /// A small green-channel picture, enough to notice change.
    pub fn thumb(&mut self, s: &Shot) -> Result<Vec<u8>> {
        let px = self.scale(s, None, 64, 36, FilterType::Box)?;
        Ok(px.chunks_exact(4).map(|p| p[1]).collect())
    }
}

fn jpeg(px: &[u8], w: u32, h: u32, q: u8, sub: SamplingFactor) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(200_000);
    let mut e = Encoder::new(&mut out, q);
    e.set_sampling_factor(sub);
    e.encode(px, w as u16, h as u16, ColorType::Bgra)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(w: usize, h: usize, rect: Rect) -> Shot {
        Shot { w, h, px: vec![128; w * h * 4], rect }
    }

    #[test]
    fn coordinates_round_trip_on_every_shape() {
        for (w, h) in [(1920, 1080), (2560, 1600), (1080, 1920), (3440, 1440), (1280, 1024)] {
            let rect = Rect { x: 1920.0, y: -200.0, w: w as f64 / 2.0, h: h as f64 / 2.0 };
            let v = Scaler::new().dexter(&shot(w, h, rect), None).unwrap();
            assert!(DEXTER_SIZES.contains(&(v.w, v.h)));
            for (x, y) in [(0.1, 0.1), (0.5, 0.5), (0.93, 0.8)] {
                let p = (rect.x + x * rect.w, rect.y + y * rect.h);
                let n = v.locate(p.0, p.1);
                let q = v.to_screen(n.0, n.1);
                assert!((p.0 - q.0).abs() < 0.01 && (p.1 - q.1).abs() < 0.01, "{p:?} {q:?}");
            }
        }
    }

    #[test]
    fn ultrawide_zooms_into_the_focused_window() {
        let s = shot(3440, 1440, Rect { x: 0.0, y: 0.0, w: 3440.0, h: 1440.0 });
        let win = Rect { x: 1720.0, y: 0.0, w: 1720.0, h: 1440.0 };
        let v = Scaler::new().dexter(&s, Some(&win)).unwrap();
        let sharp = Scaler::new().sharp(&s, Some(&win), 1600).unwrap();
        assert_eq!(sharp.to_screen(0.5, 0.5), (2580.0, 720.0));
        let (x, y) = v.to_screen(0.5, 0.5);
        assert!((x - 2580.0).abs() < 1.0 && (y - 720.0).abs() < 1.0);
    }
}
