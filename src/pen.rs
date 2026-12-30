//! SVG pictures: to a PNG, and to the lines a mouse can draw in a paint program.

use crate::desk::Shot;
use anyhow::{bail, Context, Result};
use resvg::{tiny_skia, usvg};
use std::sync::OnceLock;

fn parse(svg: &str) -> Result<usvg::Tree> {
    static FONTS: OnceLock<usvg::FontdbResolver> = OnceLock::new();
    let resolvers = usvg::Resolvers {
        // Pictures come from a model: nothing is loaded from disk or elsewhere.
        image_href: usvg::ImageHrefResolver { resolve_data: Box::new(|_, _, _, _| None), resolve_string: Box::new(|_, _, _| None) },
        font: FONTS.get_or_init(usvg::FontdbResolver::system),
    };
    usvg::Tree::from_str(svg, &usvg::Options::default(), &resolvers).context("the SVG is not valid")
}

/// On white, `width` pixels wide.
pub fn render(svg: &str, width: u32) -> Result<Vec<u8>> {
    let t = parse(svg)?;
    if !t.root().has_children() {
        bail!("the picture is empty");
    }
    let k = width as f32 / t.size().width();
    let h = (t.size().height() * k).round() as u32;
    let mut p = tiny_skia::Pixmap::new(width, h.clamp(1, width * 3)).context("the picture has an impossible size")?;
    p.fill(tiny_skia::Color::WHITE);
    resvg::render(&t, tiny_skia::Transform::from_scale(k, k), &mut p.as_mut());
    Ok(p.encode_png()?)
}

pub fn empty(w: u32, h: u32) -> Result<Vec<u8>> {
    let mut p = tiny_skia::Pixmap::new(w, h).context("no memory for the sheet")?;
    p.fill(tiny_skia::Color::WHITE);
    Ok(p.encode_png()?)
}

pub type Line = Vec<(f64, f64)>;

/// Every line of the picture as points.
pub fn lines(svg: &str) -> Result<Vec<Line>> {
    fn walk(g: &usvg::Group, out: &mut Vec<Line>) {
        for n in g.children() {
            match n {
                usvg::Node::Group(g) => walk(g, out),
                usvg::Node::Path(p) => {
                    let Some(path) = p.data().clone().transform(p.abs_transform()) else { continue };
                    flatten(&path, out);
                }
                _ => {}
            }
        }
    }
    let mut out = vec![];
    walk(parse(svg)?.root(), &mut out);
    out.retain(|l| l.len() > 1);
    if out.is_empty() {
        bail!("the drawing has no lines");
    }
    Ok(out)
}

fn flatten(path: &tiny_skia::Path, out: &mut Vec<Line>) {
    use tiny_skia::PathSegment::*;
    let f = |p: tiny_skia::Point| (p.x as f64, p.y as f64);
    let mix = |a: (f64, f64), b: (f64, f64), t: f64| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
    let mut line: Line = vec![];
    for s in path.segments() {
        let at = line.last().copied().unwrap_or_default();
        match s {
            MoveTo(p) => {
                out.push(std::mem::take(&mut line));
                line.push(f(p));
            }
            LineTo(p) => line.push(f(p)),
            QuadTo(b, c) => line.extend((1..=20).map(|i| i as f64 / 20.0).map(|t| mix(mix(at, f(b), t), mix(f(b), f(c), t), t))),
            CubicTo(b, c, d) => line.extend((1..=28).map(|i| i as f64 / 28.0).map(|t| {
                let (x, y, z) = (mix(at, f(b), t), mix(f(b), f(c), t), mix(f(c), f(d), t));
                mix(mix(x, y, t), mix(y, z, t), t)
            })),
            Close => {
                if let Some(first) = line.first().copied() {
                    line.push(first);
                    out.push(std::mem::take(&mut line));
                    line.push(first);
                }
            }
        }
    }
    out.push(line);
}

/// Fits the lines into an area of the screen, with steps small enough to stay smooth.
pub fn place(lines: &[Line], area: [f64; 4]) -> Vec<Line> {
    let all = || lines.iter().flatten();
    let (x0, x1) = all().fold((f64::MAX, f64::MIN), |a, p| (a.0.min(p.0), a.1.max(p.0)));
    let (y0, y1) = all().fold((f64::MAX, f64::MIN), |a, p| (a.0.min(p.1), a.1.max(p.1)));
    let pad = 0.06 * area[2].min(area[3]);
    let k = ((area[2] - 2.0 * pad) / (x1 - x0).max(1e-6)).min((area[3] - 2.0 * pad) / (y1 - y0).max(1e-6));
    let (cx, cy) = (area[0] + area[2] / 2.0, area[1] + area[3] / 2.0);
    let to = |p: &(f64, f64)| (cx + (p.0 - (x0 + x1) / 2.0) * k, cy + (p.1 - (y0 + y1) / 2.0) * k);
    lines
        .iter()
        .map(|l| {
            let mut out: Line = vec![to(&l[0])];
            for p in &l[1..] {
                let (b, a) = (to(p), out[out.len() - 1]);
                let d = (b.0 - a.0).hypot(b.1 - a.1);
                if d < 1.5 {
                    continue;
                }
                let n = (d / 6.0).ceil();
                out.extend((1..=n as usize).map(|i| i as f64 / n).map(|t| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)));
            }
            out
        })
        .filter(|l| l.len() > 1)
        .collect()
}

/// The empty sheet around a point: as far as the colour stays the same. In screen coordinates.
pub fn sheet(s: &Shot, at: (f64, f64)) -> Option<[f64; 4]> {
    let (kx, ky) = (s.w as f64 / s.rect.w, s.h as f64 / s.rect.h);
    let (px, py) = (((at.0 - s.rect.x) * kx) as usize, ((at.1 - s.rect.y) * ky) as usize);
    if px >= s.w || py >= s.h {
        return None;
    }
    let get = |x: usize, y: usize| &s.px[(y * s.w + x) * 4..(y * s.w + x) * 4 + 3];
    let base = get(px, py).to_vec();
    // Paper is white. The empty area around it is not.
    if base.iter().any(|c| *c < 250) {
        return None;
    }
    let same = |x: usize, y: usize| get(x, y).iter().zip(&base).all(|(a, b)| a.abs_diff(*b) < 10);
    // Along the middle first, then narrower until the sides are clear too.
    let run = |mut x: isize, mut y: isize, dx: isize, dy: isize| {
        while x >= 0 && y >= 0 && (x as usize) < s.w && (y as usize) < s.h && same(x as usize, y as usize) {
            (x, y) = (x + dx, y + dy);
        }
        (x - dx, y - dy)
    };
    let (ix, iy) = (px as isize, py as isize);
    let (mut l, mut r) = (run(ix, iy, -1, 0).0, run(ix, iy, 1, 0).0);
    let (mut t, mut b) = (run(ix, iy, 0, -1).1, run(ix, iy, 0, 1).1);
    for _ in 0..400 {
        let row = |y: isize, l: isize, r: isize| (l..=r).step_by(3).all(|x| same(x as usize, y as usize));
        let col = |x: isize, t: isize, b: isize| (t..=b).step_by(3).all(|y| same(x as usize, y as usize));
        let (a, c, d, e) = (row(t, l, r), row(b, l, r), col(l, t, b), col(r, t, b));
        if a && c && d && e {
            break;
        }
        if !a { t += 4; }
        if !c { b -= 4; }
        if !d { l += 4; }
        if !e { r -= 4; }
        if r - l < 40 || b - t < 40 {
            return None;
        }
    }
    let (w, h) = ((r - l) as f64 / kx, (b - t) as f64 / ky);
    (w > 150.0 && h > 120.0).then_some([s.rect.x + l as f64 / kx, s.rect.y + t as f64 / ky, w, h])
}

/// How much of an area is no longer white, 0..1.
pub fn inked(s: &Shot, area: [f64; 4]) -> f64 {
    let (kx, ky) = (s.w as f64 / s.rect.w, s.h as f64 / s.rect.h);
    let at = |v: f64, k: f64, max: usize| ((v * k).max(0.0) as usize).min(max);
    let (x0, x1) = (at(area[0] - s.rect.x, kx, s.w), at(area[0] + area[2] - s.rect.x, kx, s.w));
    let (y0, y1) = (at(area[1] - s.rect.y, ky, s.h), at(area[1] + area[3] - s.rect.y, ky, s.h));
    let dark = (y0..y1).flat_map(|y| (x0..x1).map(move |x| (y * s.w + x) * 4)).filter(|i| s.px[*i..*i + 3].iter().any(|c| *c < 200)).count();
    dark as f64 / ((x1 - x0) * (y1 - y0)).max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::Rect;

    #[test]
    fn pictures_become_lines() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><circle cx="50" cy="50" r="40" fill="none" stroke="black"/><path d="M10 10 L90 90 M10 90 C 20 20 80 20 90 90" fill="none" stroke="black"/></svg>"#;
        let l = lines(svg).unwrap();
        assert_eq!(l.len(), 3);
        let p = place(&l, [100.0, 200.0, 400.0, 300.0]);
        assert!(p.iter().flatten().all(|p| (100.0..=500.0).contains(&p.0) && (200.0..=500.0).contains(&p.1)));
        assert!(p.iter().all(|l| l.windows(2).all(|w| (w[0].0 - w[1].0).hypot(w[0].1 - w[1].1) < 7.0)));
        assert!(render(svg, 200).unwrap().starts_with(b"\x89PNG"));
        assert!(render("<svg", 200).is_err() && render(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 9 9"/>"#, 200).is_err());
    }

    #[test]
    fn finds_the_sheet() {
        let (w, h) = (800, 600);
        let mut px = vec![60u8; w * h * 4];
        for y in 100..500 {
            for x in 200..700 {
                px[(y * w + x) * 4..(y * w + x) * 4 + 3].fill(255);
            }
        }
        let s = Shot { w, h, px, rect: Rect { x: 0.0, y: 0.0, w: 800.0, h: 600.0 } };
        let r = sheet(&s, (400.0, 300.0)).unwrap();
        assert_eq!((r[0], r[1]), (200.0, 100.0));
        assert!(r[2] > 490.0 && r[3] > 390.0);
        assert!(sheet(&s, (100.0, 300.0)).is_none());
    }
}
