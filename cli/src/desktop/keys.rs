//! Key names, the same as on the web target: `Enter`, `Control+A`, `Meta+Shift+S`.
//! `Mod` is the key shortcuts use: Command on macOS, Control on Windows.

use anyhow::{anyhow, bail, Result};

#[derive(Debug, Default, PartialEq)]
pub struct Keys {
    pub control: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
    pub code: u16,
}

pub fn parse(combo: &str) -> Result<Keys> {
    // "Back" is what phones and browsers call it; on the desktop it is a shortcut.
    let combo = match combo {
        "Back" if cfg!(target_os = "macos") => "Meta+[",
        "Back" => "Alt+ArrowLeft",
        other => other,
    };
    let mut k = Keys::default();
    // The last part is the key, and may itself be a plus sign.
    let (mods, key) = match combo.strip_suffix('+') {
        Some("") => ("", "+"),
        Some(rest) => (rest.trim_end_matches('+'), "+"),
        None => combo.rsplit_once('+').unwrap_or(("", combo)),
    };
    for m in mods.split('+').filter(|m| !m.is_empty()) {
        match m.trim().to_ascii_lowercase().as_str() {
            "mod" | "controlormeta" if cfg!(target_os = "macos") => k.meta = true,
            "mod" | "controlormeta" | "control" | "ctrl" => k.control = true,
            "shift" => k.shift = true,
            "alt" | "option" => k.alt = true,
            "meta" | "cmd" | "command" | "win" => k.meta = true,
            _ => bail!("no modifier {m:?} in {combo:?}"),
        }
    }
    let key = key.trim();
    let (key, shifted) = if key == "+" { ("=", true) } else { (key, false) };
    k.shift |= shifted;
    k.code = TABLE
        .iter()
        .find(|(name, ..)| name.eq_ignore_ascii_case(key))
        .map(|&(_, mac, win)| if cfg!(target_os = "macos") { mac } else { win })
        .ok_or_else(|| anyhow!("no key {key:?}"))?;
    Ok(k)
}

/// Name, macOS virtual key code, Windows virtual key code.
#[rustfmt::skip]
const TABLE: &[(&str, u16, u16)] = &[
    ("a", 0, 0x41), ("b", 11, 0x42), ("c", 8, 0x43), ("d", 2, 0x44), ("e", 14, 0x45), ("f", 3, 0x46), ("g", 5, 0x47),
    ("h", 4, 0x48), ("i", 34, 0x49), ("j", 38, 0x4a), ("k", 40, 0x4b), ("l", 37, 0x4c), ("m", 46, 0x4d), ("n", 45, 0x4e),
    ("o", 31, 0x4f), ("p", 35, 0x50), ("q", 12, 0x51), ("r", 15, 0x52), ("s", 1, 0x53), ("t", 17, 0x54), ("u", 32, 0x55),
    ("v", 9, 0x56), ("w", 13, 0x57), ("x", 7, 0x58), ("y", 16, 0x59), ("z", 6, 0x5a),
    ("0", 29, 0x30), ("1", 18, 0x31), ("2", 19, 0x32), ("3", 20, 0x33), ("4", 21, 0x34),
    ("5", 23, 0x35), ("6", 22, 0x36), ("7", 26, 0x37), ("8", 28, 0x38), ("9", 25, 0x39),
    ("Enter", 36, 0x0d), ("Return", 36, 0x0d), ("Tab", 48, 0x09), ("Space", 49, 0x20), ("Escape", 53, 0x1b), ("Esc", 53, 0x1b),
    ("Backspace", 51, 0x08), ("Delete", 117, 0x2e), ("Home", 115, 0x24), ("End", 119, 0x23), ("PageUp", 116, 0x21), ("PageDown", 121, 0x22),
    ("ArrowLeft", 123, 0x25), ("ArrowRight", 124, 0x27), ("ArrowDown", 125, 0x28), ("ArrowUp", 126, 0x26),
    ("Left", 123, 0x25), ("Right", 124, 0x27), ("Down", 125, 0x28), ("Up", 126, 0x26),
    ("F1", 122, 0x70), ("F2", 120, 0x71), ("F3", 99, 0x72), ("F4", 118, 0x73), ("F5", 96, 0x74), ("F6", 97, 0x75),
    ("F7", 98, 0x76), ("F8", 100, 0x77), ("F9", 101, 0x78), ("F10", 109, 0x79), ("F11", 103, 0x7a), ("F12", 111, 0x7b),
    ("-", 27, 0xbd), ("=", 24, 0xbb), ("[", 33, 0xdb), ("]", 30, 0xdd), ("\\", 42, 0xdc), (";", 41, 0xba), ("'", 39, 0xde),
    (",", 43, 0xbc), (".", 47, 0xbe), ("/", 44, 0xbf), ("`", 50, 0xc0),
];

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn combinations() {
        let k = parse("Control+Shift+a").unwrap();
        assert!(k.control && k.shift && !k.alt && !k.meta);
        assert_eq!(parse("ENTER").unwrap(), parse("Return").unwrap());
        let m = parse("Mod+S").unwrap();
        assert_eq!((m.meta, m.control), if cfg!(target_os = "macos") { (true, false) } else { (false, true) });
        for plus in ["+", "Control++"] {
            let k = parse(plus).unwrap();
            assert!(k.shift && k.code == parse("=").unwrap().code);
        }
        assert!(parse("Hyper+A").is_err() && parse("Nope").is_err());
    }
}
