//! vi style copy mode and scrollback search.

use crate::term::{Cell, Sel, SelKind, Term};

pub struct CopyMode {
    pub line: u64,
    pub col: usize,
    anchor: Option<(u64, usize)>,
    kind: SelKind,
    pending_g: bool,
}

/// What the caller has to do after a key.
#[derive(PartialEq, Debug)]
pub enum Outcome {
    Stay,
    Exit,
    /// Copy the selection, then leave.
    Yank,
    Prompt { forward: bool },
    /// Repeat the last search, in the opposite direction when `reverse`.
    Again { reverse: bool },
}

fn class(c: &Cell) -> u8 {
    match char::from_u32(c.ch & crate::term::CP_MASK).unwrap_or(' ') {
        _ if c.ch & (crate::term::GRAPHEME | crate::term::SPACER) != 0 => 1,
        '\0' | ' ' => 0,
        ch if ch.is_alphanumeric() || ch == '_' => 1,
        _ => 2,
    }
}

impl CopyMode {
    pub fn new(t: &mut Term) -> CopyMode {
        let (r, c) = t.cursor();
        let line = t.view_line(r);
        t.pinned = true;
        CopyMode { line, col: c, anchor: None, kind: SelKind::Char, pending_g: false }
    }

    pub fn leave(t: &mut Term) {
        t.pinned = false;
        t.set_sel(None);
        t.set_view(0);
        t.touch_all();
    }

    /// Clamp the position, scroll it into view and update the selection.
    pub fn sync(&mut self, t: &mut Term) {
        self.line = self.line.clamp(t.first_line(), t.last_line());
        self.col = self.col.min(t.cols - 1);
        let (top, bot) = (t.view_line(0), t.view_line(t.rows - 1));
        if self.line < top {
            t.scroll_view((top - self.line) as isize);
        } else if self.line > bot {
            t.scroll_view(-((self.line - bot) as isize));
        }
        if let Some(a) = self.anchor {
            t.set_sel(Some(Sel { a, b: (self.line, self.col), kind: self.kind }));
        }
    }

    /// Step one cell; false at the end of the buffer.
    fn step(&mut self, t: &Term, fwd: bool) -> bool {
        if fwd {
            if self.col + 1 < t.cols {
                self.col += 1;
            } else if self.line < t.last_line() {
                (self.line, self.col) = (self.line + 1, 0);
            } else {
                return false;
            }
        } else if self.col > 0 {
            self.col -= 1;
        } else if self.line > t.first_line() {
            (self.line, self.col) = (self.line - 1, t.cols - 1);
        } else {
            return false;
        }
        true
    }

    fn word(&mut self, t: &Term, motion: char) {
        let (mut cells, mut loaded) = (Vec::new(), u64::MAX);
        let mut at = |s: &CopyMode| {
            if loaded != s.line {
                t.line_cells(s.line, &mut cells);
                loaded = s.line;
            }
            class(&cells[s.col])
        };
        match motion {
            'w' => {
                let k = at(self);
                while k != 0 && at(self) == k {
                    if !self.step(t, true) || self.col == 0 {
                        break;
                    }
                }
                while at(self) == 0 && self.step(t, true) {}
            }
            _ => {
                // 'e' looks ahead, 'b' looks back; both stop on the last cell of a run.
                let fwd = motion == 'e';
                if !self.step(t, fwd) {
                    return;
                }
                while at(self) == 0 && self.step(t, fwd) {}
                let k = at(self);
                loop {
                    let old = (self.line, self.col);
                    if !self.step(t, fwd) {
                        break;
                    }
                    if self.line != old.0 || at(self) != k {
                        (self.line, self.col) = old;
                        break;
                    }
                }
            }
        }
    }

    pub fn key(&mut self, t: &mut Term, sym: u32, ctrl: bool) -> Outcome {
        use crate::keys::sym as s;
        let page = t.rows as u64;
        let c = char::from_u32(sym).filter(|c| c.is_ascii()).unwrap_or('\0');
        let was_g = std::mem::take(&mut self.pending_g);
        let up = |l: u64, n: u64| l.saturating_sub(n);
        match (sym, c, ctrl) {
            (s::ESCAPE, ..) if self.anchor.is_some() => {
                self.anchor = None;
                t.set_sel(None);
            }
            (s::ESCAPE, ..) | (_, 'q', false) | (_, 'c', true) => return Outcome::Exit,
            (s::RETURN, ..) | (_, 'y', false) => return if self.anchor.is_some() { Outcome::Yank } else { Outcome::Exit },
            (s::PAGE_UP, ..) | (_, 'b', true) => {
                t.scroll_view(page as isize);
                self.line = up(self.line, page);
            }
            (s::PAGE_DOWN, ..) | (_, 'f', true) => {
                t.scroll_view(-(page as isize));
                self.line += page;
            }
            (_, 'u', true) => {
                t.scroll_view(page as isize / 2);
                self.line = up(self.line, page / 2);
            }
            (_, 'd', true) => {
                t.scroll_view(-(page as isize / 2));
                self.line += page / 2;
            }
            (_, 'y', true) => t.scroll_view(1),
            (_, 'e', true) => t.scroll_view(-1),
            (_, 'v', true) => {
                self.kind = if self.kind == SelKind::Block { SelKind::Char } else { SelKind::Block };
                self.anchor.get_or_insert((self.line, self.col));
            }
            (_, _, true) => {}
            (s::LEFT | s::BACKSPACE, ..) | (_, 'h', _) => self.col = self.col.saturating_sub(1),
            (s::RIGHT, ..) | (_, 'l' | ' ', _) => self.col += 1,
            (s::UP, ..) | (_, 'k', _) => self.line = up(self.line, 1),
            (s::DOWN, ..) | (_, 'j', _) => self.line += 1,
            (s::HOME, ..) | (_, '0', _) => self.col = 0,
            (s::END, ..) | (_, '$' | '^', _) => {
                let mut cells = Vec::new();
                t.line_cells(self.line, &mut cells);
                let mut it = cells.iter();
                let hit = if c == '^' { it.position(|c| class(c) != 0) } else { it.rposition(|c| class(c) != 0) };
                self.col = hit.unwrap_or(0);
            }
            (_, 'w' | 'b' | 'e', _) => self.word(t, c),
            (_, 'g', _) if was_g => (self.line, self.col) = (t.first_line(), 0),
            (_, 'g', _) => self.pending_g = true,
            (_, 'G', _) => (self.line, self.col) = (t.last_line(), 0),
            (_, 'H', _) => self.line = t.view_line(0),
            (_, 'M', _) => self.line = t.view_line(t.rows / 2),
            (_, 'L', _) => self.line = t.view_line(t.rows - 1),
            (_, 'v' | 'V', _) => {
                let kind = if c == 'V' { SelKind::Line } else { SelKind::Char };
                if self.anchor.is_some() && self.kind == kind {
                    self.anchor = None;
                    t.set_sel(None);
                } else {
                    self.anchor.get_or_insert((self.line, self.col));
                    self.kind = kind;
                }
            }
            (_, 'o', _) => {
                if let Some(a) = &mut self.anchor {
                    std::mem::swap(&mut a.0, &mut self.line);
                    std::mem::swap(&mut a.1, &mut self.col);
                }
            }
            (_, '/' | '?', _) => return Outcome::Prompt { forward: c == '/' },
            (_, 'n' | 'N', _) => return Outcome::Again { reverse: c == 'N' },
            _ => {}
        }
        self.sync(t);
        Outcome::Stay
    }

    pub fn search(&mut self, t: &mut Term, query: &str, forward: bool) -> bool {
        let (first, last) = (t.first_line(), t.last_line());
        let n = last - first + 1;
        let (mut cells, mut hits) = (Vec::new(), Vec::new());
        for i in 0..=n {
            // Wrap around the ends of the buffer, visiting the start line twice.
            let off = self.line - first;
            let line = first + if forward { (off + i) % n } else { (off + n - i % n) % n };
            t.line_cells(line, &mut cells);
            find(t, &cells, query, &mut hits);
            let hit = if forward {
                hits.iter().find(|h| i > 0 || h.0 > self.col)
            } else {
                hits.iter().rev().find(|h| i > 0 || h.0 < self.col)
            };
            if let Some(h) = hit {
                (self.line, self.col) = (line, h.0);
                self.sync(t);
                return true;
            }
        }
        false
    }
}

/// Column ranges (end exclusive) matching `query`; case sensitive only if it has capitals.
pub fn find(t: &Term, cells: &[Cell], query: &str, hits: &mut Vec<(usize, usize)>) {
    hits.clear();
    if query.is_empty() {
        return;
    }
    let exact = query.chars().any(char::is_uppercase);
    let (mut text, mut starts) = (String::new(), Vec::new());
    for c in cells {
        starts.push(text.len());
        let at = text.len();
        t.push_text(c, &mut text);
        if !exact {
            text[at..].make_ascii_lowercase();
        }
    }
    starts.push(text.len());
    for (i, m) in text.match_indices(query) {
        let s = starts.partition_point(|p| *p <= i) - 1;
        let mut e = starts.partition_point(|p| *p < i + m.len());
        // Include the second half of a trailing double width character.
        e += cells.get(e).is_some_and(|c| c.ch & crate::term::SPACER != 0) as usize;
        hits.push((s, e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Palette;

    fn setup() -> Term {
        let pal = Palette { colors: [0; 256], fg: 0, bg: 0, cursor: None };
        let mut t = Term::new(20, 3, 100, std::rc::Rc::new(pal));
        vte::Parser::new().advance(&mut t, "foo bar-baz\r\n日本語 Foo\r\nthird\r\nfourth\r\nfifth".as_bytes());
        t
    }

    #[test]
    fn motions_and_yank() {
        let mut t = setup();
        let mut c = CopyMode::new(&mut t);
        assert_eq!((c.line, c.col), (4, 5));
        let k = |c: &mut CopyMode, t: &mut Term, s: &str| s.chars().map(|ch| c.key(t, ch as u32, false)).last().unwrap();
        k(&mut c, &mut t, "gg");
        assert_eq!((c.line, c.col, t.view), (0, 0, 2));
        k(&mut c, &mut t, "wvee");
        assert_eq!(t.sel_text().unwrap(), "bar-");
        assert_eq!(k(&mut c, &mut t, "y"), Outcome::Yank);
        k(&mut c, &mut t, "vjV");
        assert_eq!(t.sel_text().unwrap(), "日本語 Foo");
        k(&mut c, &mut t, "V0wb");
        assert_eq!((c.line, c.col), (1, 0));
        k(&mut c, &mut t, "G");
        assert_eq!(t.view, 0);
    }

    #[test]
    fn searching() {
        let mut t = setup();
        let mut c = CopyMode::new(&mut t);
        assert!(c.search(&mut t, "foo", false));
        assert_eq!((c.line, c.col), (1, 7));
        assert!(c.search(&mut t, "foo", false));
        assert_eq!((c.line, c.col), (0, 0));
        assert!(c.search(&mut t, "本", true));
        assert_eq!((c.line, c.col), (1, 2));
        assert!(!c.search(&mut t, "nope", true));
        let (mut cells, mut hits) = (Vec::new(), Vec::new());
        t.line_cells(1, &mut cells);
        find(&t, &cells, "本語", &mut hits);
        assert_eq!(hits, [(2, 6)]);
    }
}
