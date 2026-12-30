//! Key names, chords, and the keymap uploaded to the wlr virtual keyboard.

use anyhow::{bail, Result};

pub const SHIFT: u32 = 1;
pub const CTRL: u32 = 4;
pub const ALT: u32 = 8;
pub const SUPER: u32 = 64;

/// (evdev code, XKB name, XKB name with Shift, plain char, shifted char)
type Row = (u32, &'static str, &'static str, char, char);
#[rustfmt::skip]
const US: &[Row] = &[
    (2,"1","exclam",'1','!'),(3,"2","at",'2','@'),(4,"3","numbersign",'3','#'),(5,"4","dollar",'4','$'),(6,"5","percent",'5','%'),
    (7,"6","asciicircum",'6','^'),(8,"7","ampersand",'7','&'),(9,"8","asterisk",'8','*'),(10,"9","parenleft",'9','('),(11,"0","parenright",'0',')'),
    (12,"minus","underscore",'-','_'),(13,"equal","plus",'=','+'),
    (16,"q","Q",'q','Q'),(17,"w","W",'w','W'),(18,"e","E",'e','E'),(19,"r","R",'r','R'),(20,"t","T",'t','T'),(21,"y","Y",'y','Y'),
    (22,"u","U",'u','U'),(23,"i","I",'i','I'),(24,"o","O",'o','O'),(25,"p","P",'p','P'),
    (26,"bracketleft","braceleft",'[','{'),(27,"bracketright","braceright",']','}'),
    (30,"a","A",'a','A'),(31,"s","S",'s','S'),(32,"d","D",'d','D'),(33,"f","F",'f','F'),(34,"g","G",'g','G'),(35,"h","H",'h','H'),
    (36,"j","J",'j','J'),(37,"k","K",'k','K'),(38,"l","L",'l','L'),
    (39,"semicolon","colon",';',':'),(40,"apostrophe","quotedbl",'\'','"'),(41,"grave","asciitilde",'`','~'),(43,"backslash","bar",'\\','|'),
    (44,"z","Z",'z','Z'),(45,"x","X",'x','X'),(46,"c","C",'c','C'),(47,"v","V",'v','V'),(48,"b","B",'b','B'),(49,"n","N",'n','N'),(50,"m","M",'m','M'),
    (51,"comma","less",',','<'),(52,"period","greater",'.','>'),(53,"slash","question",'/','?'),
];
#[rustfmt::skip]
const NAMED: &[(u32, &str, &[&str])] = &[
    (1,"Escape",&["escape","esc"]),(14,"BackSpace",&["backspace"]),(15,"Tab",&["tab"]),(28,"Return",&["enter","return"]),
    (57,"space",&["space","spacebar"]),(58,"Caps_Lock",&["capslock"]),
    (59,"F1",&["f1"]),(60,"F2",&["f2"]),(61,"F3",&["f3"]),(62,"F4",&["f4"]),(63,"F5",&["f5"]),(64,"F6",&["f6"]),(65,"F7",&["f7"]),
    (66,"F8",&["f8"]),(67,"F9",&["f9"]),(68,"F10",&["f10"]),(87,"F11",&["f11"]),(88,"F12",&["f12"]),
    (99,"Print",&["print","printscreen"]),(102,"Home",&["home"]),(103,"Up",&["up"]),(104,"Prior",&["pageup","page_up","prior"]),
    (105,"Left",&["left"]),(106,"Right",&["right"]),(107,"End",&["end"]),(108,"Down",&["down"]),(109,"Next",&["pagedown","page_down","next"]),
    (110,"Insert",&["insert"]),(111,"Delete",&["delete","del"]),(127,"Menu",&["menu"]),
];
pub const MODS: &[(u32, &str, u32, &[&str])] = &[
    (29, "Control_L", CTRL, &["ctrl", "control"]),
    (42, "Shift_L", SHIFT, &["shift"]),
    (56, "Alt_L", ALT, &["alt"]),
    (125, "Super_L", SUPER, &["super", "meta", "win", "windows", "cmd"]),
];
/// Spare codes that carry characters the US layout does not have.
const EXTRA: std::ops::Range<u32> = 195..247;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub mods: u32,
    /// evdev code on a US layout.
    pub code: u32,
    /// XKB name of the unshifted key.
    pub name: &'static str,
    /// Character for letter, digit and punctuation keys.
    pub ch: Option<char>,
}

impl Chord {
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        let mut parts: Vec<&str> = s.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
        if s.ends_with('+') {
            parts.push("+");
        }
        let Some((key, mods)) = parts.split_last() else { bail!("empty key") };
        let mut mask = 0;
        for m in mods {
            let l = m.to_lowercase();
            match MODS.iter().find(|x| x.3.contains(&l.as_str())) {
                Some(x) => mask |= x.2,
                None => bail!("unknown modifier {m:?} in {s:?}"),
            }
        }
        let l = key.to_lowercase();
        if let Some(k) = NAMED.iter().find(|k| k.2.contains(&l.as_str())) {
            return Ok(Self { mods: mask, code: k.0, name: k.1, ch: None });
        }
        let mut cs = l.chars();
        if let (Some(c), None) = (cs.next(), cs.next()) {
            if let Some(r) = US.iter().find(|r| r.3 == c) {
                return Ok(Self { mods: mask, code: r.0, name: r.1, ch: Some(c) });
            }
            if let Some(r) = US.iter().find(|r| r.4 == c) {
                return Ok(Self { mods: mask | SHIFT, code: r.0, name: r.1, ch: Some(r.3) });
            }
        }
        if let Some(r) = US.iter().find(|r| r.1 == l) {
            return Ok(Self { mods: mask, code: r.0, name: r.1, ch: Some(r.3) });
        }
        bail!("unknown key {key:?} in {s:?}")
    }

    pub fn is_enter(&self) -> bool {
        self.code == 28
    }

    /// Qt's integer form, as KGlobalAccel stores it.
    pub fn qt(&self) -> i32 {
        let key: u32 = match (self.ch, self.name) {
            (Some(c), _) => c.to_ascii_uppercase() as u32,
            (_, "space") => 0x20,
            (_, "Escape") => 0x0100_0000,
            (_, "Tab") => 0x0100_0001,
            (_, "BackSpace") => 0x0100_0003,
            (_, "Return") => 0x0100_0004,
            (_, "Insert") => 0x0100_0006,
            (_, "Delete") => 0x0100_0007,
            (_, "Print") => 0x0100_0009,
            (_, "Home") => 0x0100_0010,
            (_, "End") => 0x0100_0011,
            (_, "Left") => 0x0100_0012,
            (_, "Up") => 0x0100_0013,
            (_, "Right") => 0x0100_0014,
            (_, "Down") => 0x0100_0015,
            (_, "Prior") => 0x0100_0016,
            (_, "Next") => 0x0100_0017,
            (_, "Caps_Lock") => 0x0100_0024,
            (_, "Menu") => 0x0100_0055,
            (_, f) => 0x0100_002f + f.trim_start_matches('F').parse::<u32>().unwrap_or(1),
        };
        let mut v = key;
        for (m, q) in [(SHIFT, 0x0200_0000), (CTRL, 0x0400_0000), (ALT, 0x0800_0000), (SUPER, 0x1000_0000)] {
            if self.mods & m != 0 {
                v |= q;
            }
        }
        v as i32
    }
}

/// X11 keysym of a character.
pub fn keysym(c: char) -> u32 {
    match c {
        '\n' => 0xff0d,
        '\t' => 0xff09,
        c if (0x20..0x7f).contains(&(c as u32)) || (0xa0..0x100).contains(&(c as u32)) => c as u32,
        c => 0x0100_0000 | c as u32,
    }
}

/// Where a character sits: (evdev code, needs Shift). None means it needs an extra key.
pub fn locate(c: char) -> Option<(u32, bool)> {
    match c {
        '\n' => return Some((28, false)),
        '\t' => return Some((15, false)),
        ' ' => return Some((57, false)),
        _ => {}
    }
    US.iter().find_map(|r| if r.3 == c { Some((r.0, false)) } else if r.4 == c { Some((r.0, true)) } else { None })
}

/// Extra characters currently mapped onto spare key codes.
#[derive(Default)]
pub struct Extras {
    chars: Vec<char>,
}

impl Extras {
    /// Makes room for as much of `text` as fits; returns whether the keymap changed.
    pub fn add(&mut self, text: &str) -> bool {
        let mut new: Vec<char> = vec![];
        for c in text.chars().filter(|c| locate(*c).is_none() && !c.is_control()) {
            if !self.chars.contains(&c) && !new.contains(&c) {
                new.push(c);
            }
        }
        if new.is_empty() {
            return false;
        }
        if self.chars.len() + new.len() > EXTRA.len() {
            self.chars.clear();
        }
        new.truncate(EXTRA.len());
        self.chars.extend(new);
        true
    }

    pub fn code(&self, c: char) -> Option<u32> {
        self.chars.iter().position(|x| *x == c).map(|i| EXTRA.start + i as u32)
    }

    pub fn capacity() -> usize {
        EXTRA.len()
    }

    /// A complete keymap with no includes, so it compiles the same everywhere.
    pub fn keymap(&self) -> String {
        use std::fmt::Write;
        let (mut codes, mut syms) = (String::new(), String::new());
        let mut key = |code: u32, body: String| {
            let _ = writeln!(codes, "<K{code}> = {};", code + 8);
            let _ = writeln!(syms, "key <K{code}> {{ {body} }};");
        };
        for r in US {
            let ty = if r.3.is_ascii_alphabetic() { "ALPHABETIC" } else { "TWO_LEVEL" };
            key(r.0, format!("type=\"{ty}\", [ {}, {} ]", r.1, r.2));
        }
        for k in NAMED {
            key(k.0, format!("type=\"ONE_LEVEL\", [ {} ]", k.1));
        }
        for m in MODS {
            key(m.0, format!("type=\"ONE_LEVEL\", [ {} ]", m.1));
        }
        for (i, c) in self.chars.iter().enumerate() {
            key(EXTRA.start + i as u32, format!("type=\"ONE_LEVEL\", [ U{:04X} ]", *c as u32));
        }
        format!(
            r#"xkb_keymap {{
xkb_keycodes "sky" {{ minimum = 8; maximum = 255;
{codes}}};
xkb_types "sky" {{
type "ONE_LEVEL" {{ modifiers = none; level_name[Level1] = "Any"; }};
type "TWO_LEVEL" {{ modifiers = Shift; map[Shift] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Shift"; }};
type "ALPHABETIC" {{ modifiers = Shift+Lock; map[Shift] = Level2; map[Lock] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Caps"; }};
}};
xkb_compatibility "sky" {{ interpret Any+AnyOf(all) {{ action = SetMods(modifiers=modMapMods,clearLocks); }}; }};
xkb_symbols "sky" {{
{syms}modifier_map Shift {{ <K42> }};
modifier_map Control {{ <K29> }};
modifier_map Mod1 {{ <K56> }};
modifier_map Mod4 {{ <K125> }};
}};
}};
"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords() {
        let c = Chord::parse("SUPER + Space").unwrap();
        assert_eq!((c.mods, c.name), (SUPER, "space"));
        assert_eq!(c.qt(), 0x1000_0020);
        assert_eq!(Chord::parse("ctrl+shift+T").unwrap().mods, CTRL | SHIFT);
        assert_eq!(Chord::parse("ctrl++").unwrap(), Chord { mods: CTRL | SHIFT, code: 13, name: "equal", ch: Some('=') });
        assert_eq!(Chord::parse("F5").unwrap().qt(), 0x0100_0034);
        assert!(Chord::parse("hyper+x").is_err());
        assert!(Chord::parse("").is_err());
    }

    #[test]
    fn extra_characters_get_their_own_keys() {
        let mut e = Extras::default();
        assert!(!e.add("plain ASCII ~!\n"));
        assert!(e.add("naïve €5"));
        assert!(e.code('ï').is_some() && e.code('€').is_some());
        assert!(e.keymap().contains("U20AC"));
        assert!(!e.add("€"));
        let many: String = (0..80).map(|i| char::from_u32(0x4e00 + i).unwrap()).collect();
        assert!(e.add(&many));
        assert!(e.code('\u{4e00}').is_some() && e.code('\u{4e4f}').is_none());
    }
}
