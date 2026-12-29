//! Compact UI snapshot diffing for post-action verification and stuck detection.

use crate::types::{UIDiff, UISnapshot};
use std::collections::{HashMap, HashSet};

pub fn compute_ui_diff(prev: &UISnapshot, curr: &UISnapshot) -> UIDiff {
    let window_changed = prev.window.window_id != curr.window.window_id
        || prev.window.title != curr.window.title
        || prev.window.app_class != curr.window.app_class;
    let changed = prev.ui_hash != curr.ui_hash || window_changed;

    let prev_keys: HashSet<(&str, &str)> = prev
        .elements
        .iter()
        .map(|e| (e.role.as_str(), e.label.as_str()))
        .collect();
    let curr_keys: HashSet<(&str, &str)> = curr
        .elements
        .iter()
        .map(|e| (e.role.as_str(), e.label.as_str()))
        .collect();

    let added_count = curr_keys.difference(&prev_keys).count();
    let removed_count = prev_keys.difference(&curr_keys).count();

    let prev_vals: HashMap<(&str, &str), (&Option<String>, &Vec<String>)> = prev
        .elements
        .iter()
        .map(|e| ((e.role.as_str(), e.label.as_str()), (&e.value, &e.flags)))
        .collect();
    let mut value_changed_count = 0usize;
    for e in &curr.elements {
        if let Some((pv, pf)) = prev_vals.get(&(e.role.as_str(), e.label.as_str())) {
            if *pv != &e.value || *pf != &e.flags {
                value_changed_count += 1;
            }
        }
    }

    UIDiff {
        changed,
        window_changed,
        added_count,
        removed_count,
        value_changed_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CompositorType, UIElement, WindowInfo};

    fn make_snap(hash: &str, labels: &[&str]) -> UISnapshot {
        UISnapshot {
            snapshot_id: "s1".to_string(),
            window: WindowInfo {
                compositor: CompositorType::Hyprland,
                window_id: "0x1".to_string(),
                pid: 1,
                app_class: "app".to_string(),
                title: "Title".to_string(),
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
            elements: labels
                .iter()
                .enumerate()
                .map(|(i, l)| UIElement {
                    id: (i + 1) as u32,
                    role: "btn".to_string(),
                    label: (*l).to_string(),
                    value: None,
                    x: 10,
                    y: 10,
                    width: 40,
                    height: 20,
                    cx: 30,
                    cy: 20,
                    flags: vec![],
                })
                .collect(),
            context: vec![],
            ui_dsl: String::new(),
            ui_hash: hash.to_string(),
            truncated: false,
            a11y_available: true,
            coord_space: "desktop_global".to_string(),
            extract_ms: 10,
        }
    }

    #[test]
    fn computes_added_and_removed_elements() {
        let a = make_snap("aaaa1111", &["Save", "Cancel"]);
        let b = make_snap("bbbb2222", &["Save", "Export", "Close"]);
        let diff = compute_ui_diff(&a, &b);
        assert!(diff.changed);
        assert_eq!(diff.added_count, 2);
        assert_eq!(diff.removed_count, 1);
        assert_eq!(diff.to_compact_string(), "ui=CHANGED(+2,-1)");
    }

    #[test]
    fn marks_changed_when_only_window_title_changes() {
        let a = make_snap("samehash", &[]);
        let mut b = make_snap("samehash", &[]);
        b.window.title = "Inbox — Gmail".to_string();
        let diff = compute_ui_diff(&a, &b);
        assert!(diff.window_changed);
        assert!(diff.changed);
    }
}
