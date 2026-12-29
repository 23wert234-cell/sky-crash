//! OCR text-element extractor using `tesseract stdin stdout --psm 11 tsv`.
//!
//! Converts visible on-screen text (even inside Helium / Electron / Discord / canvas apps
//! where AT-SPI2 returns an empty tree) into clickable `UIElement` items with exact pixel
//! centers so `d1-omni` (System 1) can choose and click them directly.

use crate::types::UIElement;
use anyhow::{bail, Context, Result};
use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::process::Stdio;
use std::sync::Mutex;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

static LAST_OCR_CACHE: Mutex<Option<(u64, Vec<UIElement>)>> = Mutex::new(None);

fn hash_ocr_request(
    img_bytes: &[u8],
    scale_x: f64,
    scale_y: f64,
    offset_x: i32,
    offset_y: i32,
    max_elements: usize,
) -> u64 {
    let mut h = DefaultHasher::new();
    img_bytes.hash(&mut h);
    scale_x.to_bits().hash(&mut h);
    scale_y.to_bits().hash(&mut h);
    offset_x.hash(&mut h);
    offset_y.hash(&mut h);
    max_elements.hash(&mut h);
    h.finish()
}

#[derive(Debug, Clone)]
struct OcrWord {
    text: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    conf: f64,
}

/// Parse Tesseract TSV output into grouped, clickable `UIElement` text spans.
///
/// Words on the same `(page, block, paragraph, line)` are grouped together when they are
/// horizontally close so buttons like `"Sign In"` or `"Send Message"` become one element.
pub fn parse_tesseract_tsv(
    tsv: &str,
    scale_x: f64,
    scale_y: f64,
    offset_x: i32,
    offset_y: i32,
    start_id: u32,
    max_elements: usize,
) -> Vec<UIElement> {
    let mut lines: BTreeMap<(i32, i32, i32, i32), Vec<OcrWord>> = BTreeMap::new();

    for (idx, line) in tsv.lines().enumerate() {
        if idx == 0 {
            continue; // header row
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let level: i32 = match cols[0].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if level != 5 {
            continue; // word level only
        }
        let conf: f64 = cols[10].trim().parse().unwrap_or(-1.0);
        if conf < 45.0 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let page: i32 = cols[1].parse().unwrap_or(0);
        let block: i32 = cols[2].parse().unwrap_or(0);
        let par: i32 = cols[3].parse().unwrap_or(0);
        let line_num: i32 = cols[4].parse().unwrap_or(0);
        let x: i32 = cols[6].parse().unwrap_or(0);
        let y: i32 = cols[7].parse().unwrap_or(0);
        let w: i32 = cols[8].parse().unwrap_or(0);
        let h: i32 = cols[9].parse().unwrap_or(0);
        if w <= 2 || h <= 2 {
            continue;
        }
        lines
            .entry((page, block, par, line_num))
            .or_default()
            .push(OcrWord {
                text: text.to_string(),
                x,
                y,
                w,
                h,
                conf,
            });
    }

    let mut elements = Vec::new();
    let mut next_id = start_id;

    for (_key, mut words) in lines {
        if elements.len() >= max_elements {
            break;
        }
        words.sort_by_key(|w| w.x);

        let mut groups: Vec<Vec<OcrWord>> = Vec::new();
        for word in words {
            if let Some(last_group) = groups.last_mut() {
                let prev = last_group.last().unwrap();
                let gap = word.x - (prev.x + prev.w);
                let max_gap = (prev.h.max(word.h) as f64 * 1.8).round() as i32;
                if gap <= max_gap {
                    last_group.push(word);
                    continue;
                }
            }
            groups.push(vec![word]);
        }

        for group in groups {
            if elements.len() >= max_elements {
                break;
            }
            let min_x = group.iter().map(|w| w.x).min().unwrap_or(0);
            let min_y = group.iter().map(|w| w.y).min().unwrap_or(0);
            let max_x = group.iter().map(|w| w.x + w.w).max().unwrap_or(0);
            let max_y = group.iter().map(|w| w.y + w.h).max().unwrap_or(0);
            let label = group
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let avg_conf =
                group.iter().map(|w| w.conf).sum::<f64>() / (group.len().max(1) as f64);
            if label.len() < 2 && avg_conf < 75.0 {
                continue;
            }

            let sx = offset_x + ((min_x as f64) * scale_x).round() as i32;
            let sy = offset_y + ((min_y as f64) * scale_y).round() as i32;
            let sw = (((max_x - min_x) as f64) * scale_x).round() as i32;
            let sh = (((max_y - min_y) as f64) * scale_y).round() as i32;

            elements.push(UIElement {
                id: next_id,
                role: "ocr_text".to_string(),
                label,
                value: None,
                x: sx,
                y: sy,
                width: sw.max(1),
                height: sh.max(1),
                cx: sx + sw / 2,
                cy: sy + sh / 2,
                flags: vec!["ocr".to_string()],
            });
            next_id += 1;
        }
    }

    elements
}

/// Run `tesseract` on image bytes in sparse-text mode (`--psm 11`) and return clickable `UIElement`s.
///
/// Uses an in-memory last-frame cache so unchanged screenshots return in ~0 ms without
/// re-spawning `tesseract`, and sets `OMP_THREAD_LIMIT=1` to avoid OpenMP thread contention.
pub async fn extract_ocr_elements_from_png(
    png_bytes: &[u8],
    scale_x: f64,
    scale_y: f64,
    offset_x: i32,
    offset_y: i32,
    start_id: u32,
    max_elements: usize,
) -> Result<Vec<UIElement>> {
    let cache_key = hash_ocr_request(png_bytes, scale_x, scale_y, offset_x, offset_y, max_elements);
    if let Ok(guard) = LAST_OCR_CACHE.lock() {
        if let Some((k, cached)) = guard.as_ref() {
            if *k == cache_key {
                let mut reindexed = cached.clone();
                for (i, el) in reindexed.iter_mut().enumerate() {
                    el.id = start_id + (i as u32);
                }
                return Ok(reindexed);
            }
        }
    }

    let mut child = Command::new("tesseract")
        .env("OMP_THREAD_LIMIT", "1")
        .args(["stdin", "stdout", "--oem", "1", "--psm", "11", "-l", "eng", "tsv"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn tesseract (install with: sudo pacman -S tesseract tesseract-data-eng)")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(png_bytes)
            .await
            .context("Failed writing PNG bytes to tesseract stdin")?;
    }

    let output = child
        .wait_with_output()
        .await
        .context("Failed waiting for tesseract")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("tesseract failed: {stderr}");
    }

    let tsv = String::from_utf8_lossy(&output.stdout);
    let elements = parse_tesseract_tsv(
        &tsv,
        scale_x,
        scale_y,
        offset_x,
        offset_y,
        start_id,
        max_elements,
    );
    if let Ok(mut guard) = LAST_OCR_CACHE.lock() {
        *guard = Some((cache_key, elements.clone()));
    }
    Ok(elements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_groups_tesseract_tsv_with_scaling() {
        let sample = "\
level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext
1\t1\t0\t0\t0\t0\t0\t0\t1000\t500\t-1\t
5\t1\t1\t1\t1\t1\t100\t50\t40\t20\t92.5\tSign
5\t1\t1\t1\t1\t2\t148\t50\t22\t20\t95.0\tIn
5\t1\t1\t1\t1\t3\t400\t50\t60\t20\t90.0\tCancel
5\t1\t1\t1\t2\t1\t100\t120\t30\t18\t20.0\tNoise
";
        let elems = parse_tesseract_tsv(sample, 2.0, 2.0, 10, 20, 100, 20);
        assert_eq!(elems.len(), 2);

        assert_eq!(elems[0].id, 100);
        assert_eq!(elems[0].role, "ocr_text");
        assert_eq!(elems[0].label, "Sign In");
        // x: 10 + 100*2 = 210, width: 70*2 = 140 -> cx = 280
        assert_eq!(elems[0].x, 210);
        assert_eq!(elems[0].width, 140);
        assert_eq!(elems[0].cx, 280);
        // y: 20 + 50*2 = 120, height: 20*2 = 40 -> cy = 140
        assert_eq!(elems[0].y, 120);
        assert_eq!(elems[0].height, 40);
        assert_eq!(elems[0].cy, 140);

        assert_eq!(elems[1].id, 101);
        assert_eq!(elems[1].label, "Cancel");
    }
}
