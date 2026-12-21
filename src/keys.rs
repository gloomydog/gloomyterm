//! Translation of key and mouse events to terminal input sequences.

use crate::term::{Term, mode};

pub const SHIFT: u8 = 1;
pub const ALT: u8 = 2;
pub const CTRL: u8 = 4;
pub const SUPER: u8 = 8;

pub mod sym {
    pub const BACKSPACE: u32 = 0xff08;
    pub const TAB: u32 = 0xff09;
    pub const RETURN: u32 = 0xff0d;
    pub const ESCAPE: u32 = 0xff1b;
    pub const HOME: u32 = 0xff50;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const PAGE_UP: u32 = 0xff55;
    pub const PAGE_DOWN: u32 = 0xff56;
    pub const END: u32 = 0xff57;
    pub const DELETE: u32 = 0xffff;
}

/// Fold keypad and shifted-tab symbols into their plain counterparts.
pub fn normalize(s: u32) -> u32 {
    match s {
        0xfe20 => sym::TAB,
        0xff8d => sym::RETURN,
        0xff95 => sym::HOME,
        0xff96..=0xff99 => s - 0xff96 + sym::LEFT,
        0xff9a => sym::PAGE_UP,
        0xff9b => sym::PAGE_DOWN,
        0xff9c => sym::END,
        0xff9e => 0xff63,
        0xff9f => sym::DELETE,
        _ => s,
    }
}

pub fn is_modifier(s: u32) -> bool {
    matches!(s, 0xffe1..=0xffee | 0xfe01..=0xfe13 | 0xff7e | 0xff7f)
}

/// `utf8` is the text after layout and Control processing, `base` the unshifted codepoint.
pub fn encode(t: &Term, s: u32, utf8: &str, base: u32, mods: u8) -> Vec<u8> {
    let s = normalize(s);
    let kitty = t.kitty_flags() & 1 != 0;
    let m = mods + 1;
    let csi_u = |c: u32| if m > 1 { format!("\x1b[{c};{m}u") } else { format!("\x1b[{c}u") }.into_bytes();
    let letter = |c: char| {
        if m > 1 {
            format!("\x1b[1;{m}{c}")
        } else if t.is(mode::APP_CURSOR) {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[{c}")
        }
        .into_bytes()
    };
    let tilde = |n: u32| if m > 1 { format!("\x1b[{n};{m}~") } else { format!("\x1b[{n}~") }.into_bytes();
    match s {
        sym::UP => return letter('A'),
        sym::DOWN => return letter('B'),
        sym::RIGHT => return letter('C'),
        sym::LEFT => return letter('D'),
        sym::HOME => return letter('H'),
        sym::END => return letter('F'),
        0xff63 => return tilde(2),
        sym::DELETE => return tilde(3),
        sym::PAGE_UP => return tilde(5),
        sym::PAGE_DOWN => return tilde(6),
        0xffc0 if kitty => return tilde(13),
        0xffbe..=0xffc1 => {
            let c = b"PQRS"[(s - 0xffbe) as usize] as char;
            return if m > 1 { format!("\x1b[1;{m}{c}") } else { format!("\x1bO{c}") }.into_bytes();
        }
        0xffc2..=0xffc9 => return tilde([15, 17, 18, 19, 20, 21, 23, 24][(s - 0xffc2) as usize]),
        _ => {}
    }
    let special = match s {
        sym::BACKSPACE => Some((127, "\x7f")),
        sym::TAB => Some((9, "\t")),
        sym::RETURN => Some((13, "\r")),
        sym::ESCAPE => Some((27, "\x1b")),
        _ => None,
    };
    if let Some((code, plain)) = special {
        if kitty && (mods != 0 || s == sym::ESCAPE) {
            return csi_u(code);
        }
        if t.modify_other == 2 && mods & !SHIFT != 0 || t.modify_other > 0 && mods != 0 && s == sym::RETURN {
            return format!("\x1b[27;{m};{code}~").into_bytes();
        }
        let mut out = Vec::new();
        if mods & ALT != 0 {
            out.push(0x1b);
        }
        match s {
            sym::TAB if mods & SHIFT != 0 => out.extend_from_slice(b"\x1b[Z"),
            sym::BACKSPACE if mods & CTRL != 0 => out.push(8),
            _ => out.extend_from_slice(plain.as_bytes()),
        }
        return out;
    }
    if mods & !SHIFT != 0 && base >= 0x20 {
        if kitty {
            return csi_u(base);
        }
        if t.modify_other == 2 && (0x20..0x7f).contains(&s) {
            return format!("\x1b[27;{m};{s}~").into_bytes();
        }
    }
    let mut out = Vec::with_capacity(utf8.len() + 1);
    if mods & ALT != 0 && !utf8.is_empty() {
        out.push(0x1b);
    }
    out.extend_from_slice(utf8.as_bytes());
    out
}

/// `button` is the xterm button code (0-2, 64/65 wheel, +32 motion).
pub fn mouse(t: &Term, button: u8, mods: u8, col: usize, row: usize, press: bool) -> Vec<u8> {
    let b = button + if mods & SHIFT != 0 { 4 } else { 0 } + if mods & ALT != 0 { 8 } else { 0 } + if mods & CTRL != 0 { 16 } else { 0 };
    if t.is(mode::M_SGR) {
        return format!("\x1b[<{b};{};{}{}", col + 1, row + 1, if press { 'M' } else { 'm' }).into_bytes();
    }
    if col > 222 || row > 222 {
        return Vec::new();
    }
    let b = if press { b } else { b & !3 | 3 };
    vec![0x1b, b'[', b'M', b + 32, col as u8 + 33, row as u8 + 33]
}

/// Prepare pasted text: no escape sequences, no way to end the bracket early.
pub fn paste(t: &Term, data: &[u8]) -> Vec<u8> {
    let bracket = t.is(mode::BRACKET);
    let text = String::from_utf8_lossy(data).replace("\r\n", "\n");
    let mut out = Vec::with_capacity(text.len() + 12);
    if bracket {
        out.extend_from_slice(b"\x1b[200~");
    }
    for c in text.chars() {
        match c {
            '\n' if !bracket => out.push(b'\r'),
            '\n' | '\t' | '\r' => out.push(c as u8),
            c if c.is_control() => {}
            c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    if bracket {
        out.extend_from_slice(b"\x1b[201~");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Palette;

    #[test]
    fn encodings() {
        let mut t = Term::new(80, 24, 0, std::rc::Rc::new(Palette { colors: [0; 256], fg: 0, bg: 0, cursor: None }));
        let e = |t: &Term, s, u: &str, b, m| String::from_utf8(encode(t, s, u, b, m)).unwrap();
        assert_eq!(e(&t, sym::UP, "", 0, 0), "\x1b[A");
        assert_eq!(e(&t, sym::UP, "", 0, CTRL), "\x1b[1;5A");
        assert_eq!(e(&t, 'c' as u32, "\x03", 'c' as u32, CTRL), "\x03");
        assert_eq!(e(&t, 'f' as u32, "f", 'f' as u32, ALT), "\x1bf");
        assert_eq!(e(&t, 0xfe20, "", 0, SHIFT), "\x1b[Z");
        assert_eq!(paste(&t, b"a\nb\x1b[201~"), b"a\rb[201~");
        vte::Parser::new().advance(&mut t, b"\x1b[>1u\x1b[?1h\x1b[?2004h\x1b[?1006h");
        assert_eq!(e(&t, sym::UP, "", 0, 0), "\x1bOA");
        assert_eq!(e(&t, sym::RETURN, "\r", 13, SHIFT), "\x1b[13;2u");
        assert_eq!(e(&t, sym::RETURN, "\r", 13, 0), "\r");
        assert_eq!(e(&t, 'c' as u32, "\x03", 'c' as u32, CTRL), "\x1b[99;5u");
        assert_eq!(e(&t, 'A' as u32, "A", 'a' as u32, SHIFT), "A");
        assert_eq!(paste(&t, b"a\nb"), b"\x1b[200~a\nb\x1b[201~");
        assert_eq!(mouse(&t, 0, 0, 4, 2, false), b"\x1b[<0;5;3m");
    }
}
