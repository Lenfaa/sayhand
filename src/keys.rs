//! Key names <-> virtual-key codes, and combinations such as "ctrl+shift+s".
use anyhow::{Result, bail};

pub const SHIFT: u16 = 0x10;
pub const CTRL: u16 = 0x11;
pub const ALT: u16 = 0x12;
pub const WIN: u16 = 0x5B;
pub const ESC: u16 = 0x1B;
pub const ENTER: u16 = 0x0D;
pub const TAB: u16 = 0x09;

pub fn vk(name: &str) -> Option<u16> {
    Some(match name {
        "ctrl" | "control" => CTRL,
        "alt" | "option" => ALT,
        "shift" => SHIFT,
        "win" | "windows" | "super" | "meta" | "cmd" => WIN,
        "enter" | "return" => ENTER,
        "esc" | "escape" => ESC,
        "tab" => TAB,
        "space" | "spacebar" => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "page_up" | "pgup" => 0x21,
        "pagedown" | "page_down" | "pgdn" => 0x22,
        "left" | "arrowleft" => 0x25,
        "up" | "arrowup" => 0x26,
        "right" | "arrowright" => 0x27,
        "down" | "arrowdown" => 0x28,
        "printscreen" | "prtsc" => 0x2C,
        "apps" | "menu" | "contextmenu" => 0x5D,
        "pause" | "break" => 0x13,
        "scrolllock" | "scroll_lock" => 0x91,
        "plus" | "=" => 0xBB,
        "minus" | "-" => 0xBD,
        "," => 0xBC,
        "." => 0xBE,
        "/" => 0xBF,
        ";" => 0xBA,
        "`" => 0xC0,
        "[" => 0xDB,
        "\\" => 0xDC,
        "]" => 0xDD,
        "'" => 0xDE,
        _ => {
            let b = name.as_bytes();
            match b {
                [c] if c.is_ascii_alphanumeric() => c.to_ascii_uppercase() as u16,
                [b'f', rest @ ..] => match std::str::from_utf8(rest).ok()?.parse::<u16>().ok()? {
                    n @ 1..=24 => 0x70 + n - 1,
                    _ => return None,
                },
                _ => return None,
            }
        }
    })
}

/// Keys nobody needs for writing: one of them alone may be ours.
pub fn spare(vk: u16) -> bool {
    matches!(vk, 0x70..=0x87 | 0x21..=0x24 | 0x2C..=0x2D | 0x5D | 0x13 | 0x91)
}

/// Bit for a modifier key, counting left, right and neutral variants as the same key.
pub fn modifier(vk: u16) -> u8 {
    match vk {
        0x11 | 0xA2 | 0xA3 => 1,
        0x12 | 0xA4 | 0xA5 => 2,
        0x10 | 0xA0 | 0xA1 => 4,
        0x5B | 0x5C => 8,
        _ => 0,
    }
}

/// Names of the modifiers in a set of bits, as printed on the keys.
pub fn modifier_names(m: u8) -> String {
    let all = [(1, "Ctrl"), (2, "Alt"), (4, "Shift"), (8, "Win")];
    all.iter().filter(|(b, _)| m & b != 0).map(|(_, n)| *n).collect::<Vec<_>>().join("、")
}

/// "ctrl+f9" as printed on the keys: "Ctrl+F9".
pub fn pretty(combo: &str) -> String {
    let word = |w: &str| w.chars().take(1).flat_map(char::to_uppercase).chain(w.chars().skip(1)).collect::<String>();
    combo.split('+').map(|w| word(w.trim())).collect::<Vec<_>>().join("+")
}

pub fn extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2C..=0x2E | 0x5B..=0x5D)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Combo {
    pub mods: u8,
    /// Every key in the order it is pressed.
    pub keys: Vec<u16>,
}

impl Combo {
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim().to_lowercase();
        // "ctrl++" means ctrl and plus
        let s = if s == "+" { "plus".into() } else if let Some(p) = s.strip_suffix("++") { format!("{p}+plus") } else { s };
        let mut keys = vec![];
        for part in s.split('+').map(str::trim) {
            match vk(part) {
                Some(k) if !keys.contains(&k) => keys.push(k),
                Some(_) => {}
                None => bail!("未知按键 {part:?}"),
            }
        }
        let mods = keys.iter().fold(0, |m, &k| m | modifier(k));
        Ok(Self { mods, keys })
    }

    /// The key that is not a modifier, if there is exactly one.
    pub fn main(&self) -> Option<u16> {
        let mut it = self.keys.iter().filter(|&&k| modifier(k) == 0);
        it.next().copied().filter(|_| it.next().is_none())
    }

    pub fn same(&self, o: &Combo) -> bool {
        self.mods == o.mods && self.main() == o.main()
    }
}

pub fn normalize(s: &str) -> String {
    let s = s.trim().to_lowercase().replace(' ', "");
    match s.as_str() {
        "windows" | "super" | "meta" | "cmd" => "win".into(),
        "return" => "enter".into(),
        _ => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        let c = Combo::parse("Ctrl + Shift+s").unwrap();
        assert_eq!((c.keys.clone(), c.mods, c.main()), (vec![CTRL, SHIFT, b'S' as u16], 5, Some(b'S' as u16)));
        assert_eq!(Combo::parse("win").unwrap().keys, vec![WIN]);
        assert_eq!(Combo::parse("f12").unwrap().keys, vec![0x7B]);
        assert_eq!(Combo::parse("ctrl++").unwrap().keys, vec![CTRL, 0xBB]);
        assert_eq!((pretty("ctrl+alt+f9"), modifier_names(5)), ("Ctrl+Alt+F9".into(), "Ctrl、Shift".into()));
        assert_eq!(Combo::parse("win+r").unwrap().keys, vec![WIN, b'R' as u16]);
        assert!(Combo::parse("ctrl+banana").is_err());
        assert!(Combo::parse("f99").is_err());
        assert!(Combo::parse("ctrl+alt+shift+f9").unwrap().same(&Combo::parse("shift+alt+ctrl+f9").unwrap()));
    }
}
