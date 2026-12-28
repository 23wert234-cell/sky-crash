//! Native `zbus` AT-SPI2 UI extractor, Wayland coordinate normalization, and UI-DSL v1 formatter.

use crate::config::PerceptionConfig;
use crate::types::{ContextItem, UIElement, UISnapshot, WindowInfo};
use sha2::{Digest, Sha256};
use std::time::Instant;
use zbus::Connection;

/// Resolve Wayland AT-SPI2 coordinate space (`desktop_global` vs `window_local` vs `rebased`) + HiDPI scale divisor.
pub fn resolve_coordinate_transform(
    win: &WindowInfo,
    root_x: i32,
    root_y: i32,
    root_w: i32,
    _root_h: i32,
) -> (i32, i32, f64, &'static str) {
    let (offset_x, offset_y, coord_space) =
        if (root_x - win.x).abs() <= 24 && (root_y - win.y).abs() <= 24 {
            (0, 0, "desktop_global")
        } else if root_x.abs() <= 24 && root_y.abs() <= 24 {
            (win.x, win.y, "window_local")
        } else {
            (win.x - root_x, win.y - root_y, "rebased")
        };

    let mut scale_div = 1.0;
    if win.scale > 1.01 && root_w > 0 && win.width > 0 {
        let ratio = root_w as f64 / win.width as f64;
        if (ratio - win.scale).abs() < 0.15 {
            scale_div = win.scale;
        }
    }

    (offset_x, offset_y, scale_div, coord_space)
}

pub fn escape_dsl_text(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "'")
        .replace('|', "/");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() > max_chars && max_chars > 1 {
        let mut s: String = chars[..max_chars - 1].iter().collect();
        s.push('…');
        s
    } else {
        collapsed
    }
}

/// Deduplicate overlapping identical `(role, label)` elements within <= 6px and sort in reading order.
pub fn deduplicate_and_sort_elements(elements: Vec<UIElement>) -> Vec<UIElement> {
    let mut kept: Vec<UIElement> = Vec::with_capacity(elements.len());
    for el in elements {
        let dup_idx = kept.iter().position(|k| {
            k.role == el.role
                && k.label == el.label
                && (k.cx - el.cx).abs() <= 6
                && (k.cy - el.cy).abs() <= 6
        });
        if let Some(idx) = dup_idx {
            // Prefer smaller (innermost) child
            if el.width * el.height <= kept[idx].width * kept[idx].height {
                kept[idx] = el;
            }
        } else {
            kept.push(el);
        }
    }
    kept.sort_by(|a, b| {
        (a.y / 12, a.x, &a.role, &a.label).cmp(&(b.y / 12, b.x, &b.role, &b.label))
    });
    for (idx, el) in kept.iter_mut().enumerate() {
        el.id = (idx + 1) as u32;
    }
    kept
}

/// Serialize snapshot into UI-DSL v1 and compute deterministic 8-hex sha256 state hash.
pub fn format_ui_dsl(
    window: &WindowInfo,
    elements: &[UIElement],
    context: &[ContextItem],
    snapshot_id: &str,
    truncated: bool,
) -> (String, String) {
    let mut elem_lines = Vec::with_capacity(elements.len());
    for el in elements {
        let label = escape_dsl_text(&el.label, 80);
        let is_password = el.role == "password" || el.flags.iter().any(|f| f == "password");
        let val_part = if is_password {
            "|val=\"***\"".to_string()
        } else if let Some(ref val) = el.value {
            format!("|val=\"{}\"", escape_dsl_text(val, 60))
        } else {
            String::new()
        };
        let flags_part = if el.flags.is_empty() {
            String::new()
        } else {
            format!("|{}", el.flags.join(","))
        };
        elem_lines.push(format!(
            "{}|{}|\"{}\"{}|@{},{}{}",
            el.id, el.role, label, val_part, el.cx, el.cy, flags_part
        ));
    }

    let mut hasher = Sha256::new();
    hasher.update(window.app_class.as_bytes());
    hasher.update(b"\n");
    hasher.update(window.title.as_bytes());
    hasher.update(b"\n");
    for line in &elem_lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let ui_hash = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );

    let mut out = String::new();
    out.push_str(&format!(
        "WIN app={} title=\"{}\" geom={},{},{}x{} scale={:.2} snap={} hash={} trunc={}\n",
        window.app_class,
        escape_dsl_text(&window.title, 80),
        window.x,
        window.y,
        window.width,
        window.height,
        window.scale,
        snapshot_id,
        ui_hash,
        if truncated { 1 } else { 0 }
    ));

    if !context.is_empty() {
        let ctx_parts: Vec<String> = context
            .iter()
            .map(|c| format!("{}:\"{}\"", c.role, escape_dsl_text(&c.text, 80)))
            .collect();
        out.push_str("CTX ");
        out.push_str(&ctx_parts.join(" | "));
        out.push('\n');
    }

    out.push_str("UI:\n");
    for line in &elem_lines {
        out.push_str(line);
        out.push('\n');
    }

    (out, ui_hash)
}

/// Map AT-SPI2 numeric role ID to compact UI-DSL interactive role tag.
pub fn interactive_role_tag(role_id: u32) -> Option<&'static str> {
    match role_id {
        43 => Some("btn"),       // PUSH_BUTTON
        62 => Some("toggle"),    // TOGGLE_BUTTON
        7 => Some("chk"),        // CHECK_BOX
        44 => Some("radio"),     // RADIO_BUTTON
        33 => Some("menuitem"),  // MENU_ITEM
        8 => Some("menuitem"),   // CHECK_MENU_ITEM
        45 => Some("menuitem"),  // RADIO_MENU_ITEM
        31 => Some("menu"),      // MENU
        11 => Some("select"),    // COMBO_BOX
        61 => Some("input"),     // TEXT
        78 => Some("input"),     // ENTRY
        40 => Some("password"),  // PASSWORD_TEXT
        54 => Some("spin"),      // SPIN_BUTTON
        51 => Some("slider"),    // SLIDER
        88 => Some("link"),      // LINK
        37 => Some("tab"),       // PAGE_TAB
        30 => Some("item"),      // LIST_ITEM
        90 => Some("treeitem"),  // TREE_ITEM
        56 => Some("cell"),      // TABLE_CELL
        26 => Some("icon"),      // ICON
        _ => None,
    }
}

pub fn context_role_tag(role_id: u32) -> Option<&'static str> {
    match role_id {
        83 => Some("h"),      // HEADING
        2 => Some("alert"),   // ALERT
        55 => Some("status"), // STATUS_BAR
        16 => Some("dialog"), // DIALOG
        99 => Some("notif"),  // NOTIFICATION
        _ => None,
    }
}

pub struct AtsPiExtractor {
    cfg: PerceptionConfig,
}

impl AtsPiExtractor {
    pub fn new(cfg: PerceptionConfig) -> Self {
        Self { cfg }
    }

    /// Extract a compact UI-DSL v1 snapshot of the active window via the AT-SPI2 D-Bus accessibility bus.
    pub async fn capture_snapshot(&self, window: &WindowInfo, snapshot_id: &str) -> UISnapshot {
        let started = Instant::now();
        match self.try_capture_a11y(window, snapshot_id, started).await {
            Ok(snap) => snap,
            Err(_) => {
                let (ui_dsl, ui_hash) = format_ui_dsl(window, &[], &[], snapshot_id, false);
                UISnapshot {
                    snapshot_id: snapshot_id.to_string(),
                    window: window.clone(),
                    elements: Vec::new(),
                    context: Vec::new(),
                    ui_dsl,
                    ui_hash,
                    truncated: false,
                    a11y_available: false,
                    coord_space: "unavailable".to_string(),
                    extract_ms: started.elapsed().as_millis() as u64,
                }
            }
        }
    }

    async fn try_capture_a11y(
        &self,
        window: &WindowInfo,
        snapshot_id: &str,
        started: Instant,
    ) -> anyhow::Result<UISnapshot> {
        let session = Connection::session().await?;
        let bus_proxy = zbus::Proxy::new(
            &session,
            "org.a11y.Bus",
            "/org/a11y/bus",
            "org.a11y.Bus",
        )
        .await?;
        let a11y_addr: String = bus_proxy.call("GetAddress", &()).await?;
        let a11y_conn = zbus::connection::Builder::address(a11y_addr.as_str())?
            .build()
            .await?;

        let root_proxy = zbus::Proxy::new(
            &a11y_conn,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root",
            "org.a11y.atspi.Accessible",
        )
        .await?;

        let apps: Vec<(String, zbus::zvariant::OwnedObjectPath)> =
            root_proxy.call("GetChildren", &()).await?;

        // Locate active window matching app_class / title / STATE_ACTIVE
        let mut target_window: Option<(String, String)> = None;
        for (bus_name, app_path) in apps {
            if started.elapsed().as_millis() as u64 >= self.cfg.extraction_deadline_ms {
                break;
            }
            let Ok(app_proxy) = zbus::Proxy::new(
                &a11y_conn,
                bus_name.as_str(),
                app_path.as_str(),
                "org.a11y.atspi.Accessible",
            )
            .await
            else {
                continue;
            };
            let app_name: String = app_proxy.get_property("Name").await.unwrap_or_default();
            let class_match = !window.app_class.is_empty()
                && app_name.to_lowercase().contains(&window.app_class);

            let Ok(children) = app_proxy
                .call::<_, _, Vec<(String, zbus::zvariant::OwnedObjectPath)>>("GetChildren", &())
                .await
            else {
                continue;
            };
            for (c_bus, c_path) in children {
                let Ok(win_proxy) = zbus::Proxy::new(
                    &a11y_conn,
                    c_bus.as_str(),
                    c_path.as_str(),
                    "org.a11y.atspi.Accessible",
                )
                .await
                else {
                    continue;
                };
                let states: Vec<u32> = win_proxy.call("GetState", &()).await.unwrap_or_default();
                let is_active = has_atspi_state(&states, 1); // STATE_ACTIVE = 1
                let w_name: String = win_proxy.get_property("Name").await.unwrap_or_default();
                if is_active && (class_match || target_window.is_none()) {
                    target_window = Some((c_bus.clone(), c_path.to_string()));
                    if class_match {
                        break;
                    }
                } else if class_match
                    && !window.title.is_empty()
                    && w_name.contains(&window.title)
                    && target_window.is_none()
                {
                    target_window = Some((c_bus.clone(), c_path.to_string()));
                }
            }
            if target_window.is_some() && class_match {
                break;
            }
        }

        let Some((win_bus, win_path)) = target_window else {
            let (ui_dsl, ui_hash) = format_ui_dsl(window, &[], &[], snapshot_id, false);
            return Ok(UISnapshot {
                snapshot_id: snapshot_id.to_string(),
                window: window.clone(),
                elements: Vec::new(),
                context: Vec::new(),
                ui_dsl,
                ui_hash,
                truncated: false,
                a11y_available: false,
                coord_space: "no_active_window".to_string(),
                extract_ms: started.elapsed().as_millis() as u64,
            });
        };

        // Query root window component extents for coordinate normalization
        let (rx, ry, rw, rh) = query_component_extents(&a11y_conn, &win_bus, &win_path)
            .await
            .unwrap_or((0, 0, window.width, window.height));
        let (off_x, off_y, scale_div, coord_space) =
            resolve_coordinate_transform(window, rx, ry, rw, rh);

        let mut raw_elements = Vec::new();
        let mut context = Vec::new();
        let mut stack: Vec<(String, String, usize)> = vec![(win_bus, win_path, 0)];
        let mut visited = 0usize;
        let mut truncated = false;

        while let Some((bus, path, depth)) = stack.pop() {
            if visited >= self.cfg.max_visited_nodes
                || raw_elements.len() >= self.cfg.max_interactive_elements
                || started.elapsed().as_millis() as u64 >= self.cfg.extraction_deadline_ms
            {
                truncated = true;
                break;
            }
            visited += 1;

            let Ok(acc) = zbus::Proxy::new(
                &a11y_conn,
                bus.as_str(),
                path.as_str(),
                "org.a11y.atspi.Accessible",
            )
            .await
            else {
                continue;
            };

            let states: Vec<u32> = acc.call("GetState", &()).await.unwrap_or_default();
            // Prune invisible/non-showing/defunct subtrees (VISIBLE=30, SHOWING=25, DEFUNCT=6)
            if depth > 0 && (!has_atspi_state(&states, 25) || has_atspi_state(&states, 6)) {
                continue;
            }

            let role_id: u32 = acc.call("GetRole", &()).await.unwrap_or(0);
            let name: String = acc.get_property("Name").await.unwrap_or_default();

            if let Some(tag) = interactive_role_tag(role_id) {
                if let Some((ex, ey, ew, eh)) = query_component_extents(&a11y_conn, &bus, &path).await
                {
                    let sw = (ew as f64 / scale_div).round() as i32;
                    let sh = (eh as f64 / scale_div).round() as i32;
                    if sw >= self.cfg.min_box_size_px && sh >= self.cfg.min_box_size_px {
                        let sx = (ex as f64 / scale_div).round() as i32 + off_x;
                        let sy = (ey as f64 / scale_div).round() as i32 + off_y;
                        let mut flags = Vec::new();
                        if has_atspi_state(&states, 11) {
                            flags.push("focused".to_string());
                        }
                        if !has_atspi_state(&states, 24) {
                            flags.push("disabled".to_string());
                        }
                        if has_atspi_state(&states, 4) {
                            flags.push("checked".to_string());
                        }
                        if has_atspi_state(&states, 23) {
                            flags.push("selected".to_string());
                        }
                        if has_atspi_state(&states, 9) {
                            flags.push("editable".to_string());
                        }
                        if tag == "password" {
                            flags.push("password".to_string());
                        }
                        raw_elements.push(UIElement {
                            id: 0,
                            role: tag.to_string(),
                            label: name.clone(),
                            value: None,
                            x: sx,
                            y: sy,
                            width: sw,
                            height: sh,
                            cx: sx + sw / 2,
                            cy: sy + sh / 2,
                            flags,
                        });
                    }
                }
            } else if let Some(ctag) = context_role_tag(role_id) {
                if !name.trim().is_empty() && context.len() < self.cfg.max_context_elements {
                    context.push(ContextItem {
                        role: ctag.to_string(),
                        text: name.clone(),
                    });
                }
            }

            if depth < self.cfg.max_depth {
                if let Ok(children) = acc
                    .call::<_, _, Vec<(String, zbus::zvariant::OwnedObjectPath)>>("GetChildren", &())
                    .await
                {
                    for (cb, cp) in children.into_iter().rev() {
                        stack.push((cb, cp.to_string(), depth + 1));
                    }
                }
            }
        }

        let elements = deduplicate_and_sort_elements(raw_elements);
        let (ui_dsl, ui_hash) = format_ui_dsl(window, &elements, &context, snapshot_id, truncated);
        Ok(UISnapshot {
            snapshot_id: snapshot_id.to_string(),
            window: window.clone(),
            elements,
            context,
            ui_dsl,
            ui_hash,
            truncated,
            a11y_available: true,
            coord_space: coord_space.to_string(),
            extract_ms: started.elapsed().as_millis() as u64,
        })
    }
}

fn has_atspi_state(bitmask: &[u32], state_bit: u32) -> bool {
    let idx = (state_bit / 32) as usize;
    let bit = state_bit % 32;
    bitmask.get(idx).is_some_and(|word| (word & (1u32 << bit)) != 0)
}

async fn query_component_extents(
    conn: &Connection,
    bus: &str,
    path: &str,
) -> Option<(i32, i32, i32, i32)> {
    let comp = zbus::Proxy::new(conn, bus, path, "org.a11y.atspi.Component")
        .await
        .ok()?;
    // coord_type 0 = ATSPI_COORD_TYPE_SCREEN (DESKTOP_COORDS)
    let rect: (i32, i32, i32, i32) = comp.call("GetExtents", &(0u32,)).await.ok()?;
    Some(rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CompositorType;

    fn sample_window() -> WindowInfo {
        WindowInfo {
            compositor: CompositorType::Hyprland,
            window_id: "0x1".to_string(),
            pid: 100,
            app_class: "firefox".to_string(),
            title: "GitHub - sky-crash".to_string(),
            x: 960,
            y: 0,
            width: 960,
            height: 1080,
            scale: 2.0,
            monitor_name: "DP-1".to_string(),
            monitor_x: 0,
            monitor_y: 0,
            monitor_width: 1920,
            monitor_height: 1080,
            is_fullscreen: false,
        }
    }

    #[test]
    fn coordinate_normalization_handles_window_local_and_hidpi() {
        let win = sample_window();
        // Native Wayland toolkit returning (0, 0) and physical 2x width 1920
        let (ox, oy, scale_div, space) = resolve_coordinate_transform(&win, 0, 0, 1920, 2160);
        assert_eq!(space, "window_local");
        assert_eq!((ox, oy), (960, 0));
        assert!((scale_div - 2.0).abs() < 1e-6);

        // XWayland returning true desktop coords
        let (ox2, oy2, scale_div2, space2) = resolve_coordinate_transform(&win, 960, 0, 960, 1080);
        assert_eq!(space2, "desktop_global");
        assert_eq!((ox2, oy2), (0, 0));
        assert!((scale_div2 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn ui_dsl_redacts_passwords_and_hashes_deterministically() {
        let win = sample_window();
        let elems = vec![
            UIElement {
                id: 1,
                role: "password".to_string(),
                label: "Secret | \"Field\"".to_string(),
                value: Some("hunter2".to_string()),
                x: 100,
                y: 200,
                width: 200,
                height: 30,
                cx: 200,
                cy: 215,
                flags: vec!["password".to_string()],
            },
            UIElement {
                id: 2,
                role: "btn".to_string(),
                label: "Sign In".to_string(),
                value: None,
                x: 100,
                y: 250,
                width: 80,
                height: 30,
                cx: 140,
                cy: 265,
                flags: vec![],
            },
        ];
        let (dsl1, h1) = format_ui_dsl(&win, &elems, &[], "s0001", false);
        let (dsl2, h2) = format_ui_dsl(&win, &elems, &[], "s0002", false);
        assert!(!dsl1.contains("hunter2"));
        assert!(dsl1.contains("val=\"***\""));
        assert!(dsl1.contains("Secret / 'Field'"));
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 8);
        assert!(dsl2.contains("snap=s0002"));
    }
}
