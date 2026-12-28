//! Early-exit post-action UI settle polling (`60 / 140 / 260 ms`).

use crate::actuation::ydotool::ActuationError;
use crate::config::PerceptionConfig;
use crate::perception::diff::compute_ui_diff;
use crate::safety::killswitch::KillSwitch;
use crate::types::{UIDiff, UISnapshot};
use std::future::Future;
use std::time::{Duration, Instant};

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
        vec![60, 140, 260]
    } else {
        cfg.settle_polls_ms.clone()
    };

    let mut latest: Option<UISnapshot> = None;
    let mut prev_changed_hash: Option<String> = None;

    for target_ms in polls {
        killswitch.check()?;
        let elapsed = started.elapsed().as_millis() as u64;
        if target_ms > elapsed {
            tokio::time::sleep(Duration::from_millis(target_ms - elapsed)).await;
        }
        killswitch.check()?;

        let snap = perceive_fn().await;
        if snap.ui_hash != before.ui_hash {
            if prev_changed_hash.as_deref() == Some(snap.ui_hash.as_str()) {
                let diff = compute_ui_diff(before, &snap);
                return Ok((snap, diff, started.elapsed().as_millis() as u64));
            }
            // Short stability re-check (50ms) for early exit
            tokio::time::sleep(Duration::from_millis(50)).await;
            let confirm = perceive_fn().await;
            if confirm.ui_hash == snap.ui_hash {
                let diff = compute_ui_diff(before, &confirm);
                return Ok((confirm, diff, started.elapsed().as_millis() as u64));
            }
            prev_changed_hash = Some(confirm.ui_hash.clone());
            latest = Some(confirm);
        } else {
            latest = Some(snap);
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
}
