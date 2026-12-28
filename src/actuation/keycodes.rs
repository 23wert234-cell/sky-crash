//! Complete Linux evdev keycode table (`input-event-codes.h`), mouse click hex bitmasks, and terminal classes.

use crate::types::MouseButton;
use anyhow::{bail, Result};

pub fn lookup_keycode(key: &str) -> Option<u16> {
    match key.trim().to_lowercase().as_str() {
        "esc" | "escape" => Some(1),
        "1" => Some(2),
        "2" => Some(3),
        "3" => Some(4),
        "4" => Some(5),
        "5" => Some(6),
        "6" => Some(7),
        "7" => Some(8),
        "8" => Some(9),
        "9" => Some(10),
        "0" => Some(11),
        "-" | "minus" => Some(12),
        "=" | "equal" => Some(13),
        "backspace" | "bksp" => Some(14),
        "tab" => Some(15),
        "q" => Some(16),
        "w" => Some(17),
        "e" => Some(18),
        "r" => Some(19),
        "t" => Some(20),
        "y" => Some(21),
        "u" => Some(22),
        "i" => Some(23),
        "o" => Some(24),
        "p" => Some(25),
        "[" | "lbracket" => Some(26),
        "]" | "rbracket" => Some(27),
        "enter" | "return" => Some(28),
        "ctrl" | "lctrl" | "control" => Some(29),
        "a" => Some(30),
        "s" => Some(31),
        "d" => Some(32),
        "f" => Some(33),
        "g" => Some(34),
        "h" => Some(35),
        "j" => Some(36),
        "k" => Some(37),
        "l" => Some(38),
        ";" | "semicolon" => Some(39),
        "'" | "apostrophe" => Some(40),
        "`" | "grave" => Some(41),
        "shift" | "lshift" => Some(42),
        "\\" | "backslash" => Some(43),
        "z" => Some(44),
        "x" => Some(45),
        "c" => Some(46),
        "v" => Some(47),
        "b" => Some(48),
        "n" => Some(49),
        "m" => Some(50),
        "," | "comma" => Some(51),
        "." | "dot" | "period" => Some(52),
        "/" | "slash" => Some(53),
        "rshift" => Some(54),
        "alt" | "lalt" => Some(56),
        "space" => Some(57),
        "capslock" => Some(58),
        "f1" => Some(59),
        "f2" => Some(60),
        "f3" => Some(61),
        "f4" => Some(62),
        "f5" => Some(63),
        "f6" => Some(64),
        "f7" => Some(65),
        "f8" => Some(66),
        "f9" => Some(67),
        "f10" => Some(68),
        "f11" => Some(87),
        "f12" => Some(88),
        "rctrl" => Some(97),
        "ralt" => Some(100),
        "home" => Some(102),
        "up" => Some(103),
        "pgup" | "pageup" => Some(104),
        "left" => Some(105),
        "right" => Some(106),
        "end" => Some(107),
        "down" => Some(108),
        "pgdn" | "pagedown" => Some(109),
        "insert" | "ins" => Some(110),
        "delete" | "del" => Some(111),
        "super" | "meta" | "win" | "lsuper" => Some(125),
        "menu" => Some(139),
        _ => None,
    }
}

/// Convert canonical hotkey names (e.g. `["ctrl", "shift", "p"]`) into ydotool `CODE:1 ... CODE:0` tokens.
pub fn resolve_hotkey_sequence(keys: &[String]) -> Result<Vec<String>> {
    if keys.is_empty() || keys.len() > 4 {
        bail!("hotkey expects 1..=4 keys, got {}", keys.len());
    }
    let mut codes = Vec::with_capacity(keys.len());
    for k in keys {
        let Some(code) = lookup_keycode(k) else {
            bail!("Unknown evdev key name: {k:?}");
        };
        codes.push(code);
    }
    let mut seq = Vec::with_capacity(codes.len() * 2);
    for &c in &codes {
        seq.push(format!("{c}:1"));
    }
    for &c in codes.iter().rev() {
        seq.push(format!("{c}:0"));
    }
    Ok(seq)
}

pub fn mouse_button_hex(button: MouseButton, state: &str) -> &'static str {
    match (button, state) {
        (MouseButton::Left, "click") => "0xC0",
        (MouseButton::Left, "down") => "0x40",
        (MouseButton::Left, "up") => "0x80",
        (MouseButton::Right, "click") => "0xC1",
        (MouseButton::Right, "down") => "0x41",
        (MouseButton::Right, "up") => "0x81",
        (MouseButton::Middle, "click") => "0xC2",
        (MouseButton::Middle, "down") => "0x42",
        (MouseButton::Middle, "up") => "0x82",
        _ => "0xC0",
    }
}

pub fn is_terminal_class(app_class: &str) -> bool {
    matches!(
        app_class.trim().to_lowercase().as_str(),
        "kitty"
            | "alacritty"
            | "foot"
            | "wezterm"
            | "org.wezfurlong.wezterm"
            | "konsole"
            | "gnome-terminal"
            | "ghostty"
            | "com.mitchellh.ghostty"
            | "xfce4-terminal"
            | "tilix"
            | "urxvt"
            | "xterm"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_sequence_presses_and_releases_in_reverse() {
        let keys = vec!["ctrl".to_string(), "shift".to_string(), "v".to_string()];
        let seq = resolve_hotkey_sequence(&keys).unwrap();
        assert_eq!(seq, vec!["29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]);
    }

    #[test]
    fn mouse_hex_and_terminal_detection() {
        assert_eq!(mouse_button_hex(MouseButton::Left, "click"), "0xC0");
        assert_eq!(mouse_button_hex(MouseButton::Right, "click"), "0xC1");
        assert!(is_terminal_class("kitty"));
        assert!(!is_terminal_class("firefox"));
    }
}
