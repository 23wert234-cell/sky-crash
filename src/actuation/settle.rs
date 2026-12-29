//! Semantic early-exit post-action UI settle polling (`Hyprland` & `KDE Plasma 6`).
//!
//! Reacts immediately to either AT-SPI2 `ui_hash` changes OR active window (`window_id`, `title`,
//! `app_class`) changes, skips redundant empty-tree polls, and supports cancellable window waits.

use crate::actuation::ydotool::ActuationError;
use crate::compositor::CompositorAdapter;
use crate::config::PerceptionConfig;
use crate::perception::diff::compute_ui_diff;
use crate::safety::killswitch::KillSwitch;
use crate::types::{UIDiff, UISnapshot, WindowInfo};
use std::future::Future;
use std::time::{Duration, Instant};

fn window_signature(w: &WindowInfo) -> (&str, &str, &str) {
    (w.window_id.as_str(), w.app_class.as_str(), w.title.as_str())
}

fn snapshot_semantically_changed(before: &UISnapshot, curr: &UISnapshot) -> bool {
    curr.ui_hash != before.ui_hash || window_signature(&curr.window) != window_signature(&before.window)
}

pub async fn wait_for_ui_settle<F, Fut>(
    before: &UISnapshot,
    mut perceive_fn: F,
    cfg: &PerceptionConfig,
    killswitch: &KillSwitch,
) -> Result<(UISnapshot, UIDiff, u64), ActuationError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = UISnapshot>,
{
    let started = Instant::now();
    let polls = if cfg.settle_polls_ms.is_empty() {
        vec![35, 90, 180]
    } else {
        cfg.settle_polls_ms.clone()
    };

    let mut latest: Option<UISnapshot> = None;
    let mut prev_changed_key: Option<(String, String)> = None;

    for target_ms in polls {
        killswitch.check()?;
        let elapsed = started.elapsed().as_millis() as u64;
        if target_ms > elapsed {
            tokio::time::sleep(Duration::from_millis(target_ms - elapsed)).await;
        }
        killswitch.check()?;

        let snap = perceive_fn().await;
        if snapshot_semantically_changed(before, &snap) {
            let key = (snap.ui_hash.clone(), snap.window.title.clone());
            if prev_changed_key.as_ref() == Some(&key) {
                let diff = compute_ui_diff(before, &snap);
                return Ok((snap, diff, started.elapsed().as_millis() as u64));
            }
            // Fast 30ms stability confirmation for early exit
            tokio::time::sleep(Duration::from_millis(30)).await;
            killswitch.check()?;
            let confirm = perceive_fn().await;
            let confirm_key = (confirm.ui_hash.clone(), confirm.window.title.clone());
            if confirm_key == key {
                let diff = compute_ui_diff(before, &confirm);
                return Ok((confirm, diff, started.elapsed().as_millis() as u64));
            }
            prev_changed_key = Some(confirm_key);
            latest = Some(confirm);
        } else {
            latest = Some(snap);
            // If both before & after have no AT-SPI2 tree and window didn't change,
            // don't waste 300+ ms re-polling an empty tree repeatedly.
            if !before.a11y_available
                && latest.as_ref().map(|s| !s.a11y_available).unwrap_or(false)
                && started.elapsed().as_millis() as u64 >= 95
            {
                break;
            }
        }

        if started.elapsed().as_millis() as u64 >= cfg.settle_deadline_ms {
            break;
        }
    }

    let final_snap = match latest {
        Some(s) => s,
        None => perceive_fn().await,
    };
    let diff = compute_ui_diff(before, &final_snap);
    Ok((final_snap, diff, started.elapsed().as_millis() as u64))
}

/// Semantic wait for app launch or tab navigation on Hyprland / KDE Plasma 6.
/// Polls active window signature every `poll_ms` and exits the moment a change appears
/// (or when `killswitch` triggers / `max_wait_ms` expires).
pub async fn wait_for_window_change(
    comp: &dyn CompositorAdapter,
    before: Option<&WindowInfo>,
    poll_ms: u64,
    max_wait_ms: u64,
    killswitch: &KillSwitch,
) -> bool {
    let started = Instant::now();
    let step = Duration::from_millis(poll_ms.max(25));
    while (started.elapsed().as_millis() as u64) < max_wait_ms {
        tokio::select! {
            biased;
            _ = killswitch.notified() => return false,
            _ = tokio::time::sleep(step) => {}
        }
        if let Ok(curr) = comp.get_active_window().await {
            if let Some(prev) = before {
                if window_signature(&curr) != window_signature(prev) {
                    // Brief paint settle so the new window/tab renders before screenshot
                    tokio::select! {
                        biased;
                        _ = killswitch.notified() => return false,
                        _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                    }
                    return true;
                }
            } else {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CompositorType, WindowInfo};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn snap(hash: &str) -> UISnapshot {
        UISnapshot {
            snapshot_id: "s".to_string(),
            window: WindowInfo {
                compositor: CompositorType::Hyprland,
                window_id: "0x1".to_string(),
                pid: 1,
                app_class: "app".to_string(),
                title: "t".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale: 1.0,
                monitor_name: "DP-1".to_string(),
                monitor_x: 0,
                monitor_y: 0,
                monitor_width: 1920,
                monitor_height: 1080,
                is_fullscreen: false,
            },
            elements: vec![],
            context: vec![],
            ui_dsl: String::new(),
            ui_hash: hash.to_string(),
            truncated: false,
            a11y_available: true,
            coord_space: "desktop_global".to_string(),
            extract_ms: 1,
        }
    }

    #[tokio::test]
    async fn exits_early_when_ui_hash_stabilizes() {
        let before = snap("aaaa0000");
        let calls = AtomicUsize::new(0);
        let cfg = PerceptionConfig {
            settle_polls_ms: vec![10, 80, 160],
            settle_deadline_ms: 300,
            ..Default::default()
        };
        let ks = KillSwitch::with_sentinel_path(std::path::PathBuf::from(
            "/tmp/nonexistent_sky_ks_test",
        ));
        let (after, diff, _ms) = wait_for_ui_settle(
            &before,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { snap("bbbb1111") }
            },
            &cfg,
            &ks,
        )
        .await
        .unwrap();
        assert!(diff.changed);
        assert_eq!(after.ui_hash, "bbbb1111");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn exits_early_on_window_title_change_even_with_same_hash() {
        let before = snap("empty000");
        let cfg = PerceptionConfig {
            settle_polls_ms: vec![10, 80, 160],
            settle_deadline_ms: 300,
            ..Default::default()
        };
        let ks = KillSwitch::with_sentinel_path(std::path::PathBuf::from(
            "/tmp/nonexistent_sky_ks_title_test",
        ));
        let (after, diff, ms) = wait_for_ui_settle(
            &before,
            || async {
                let mut s = snap("empty000");
                s.window.title = "New Tab".to_string();
                s
            },
            &cfg,
            &ks,
        )
        .await
        .unwrap();
        assert!(diff.window_changed);
        assert!(diff.changed);
        assert_eq!(after.window.title, "New Tab");
        assert!(ms < 120);
    }
}
