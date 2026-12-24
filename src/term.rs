//! VT emulation, screen grid and compressed scrollback.

use crate::sixel::{Decoder, Image, MAX_COLORS};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Instant;
use unicode_width::UnicodeWidthChar;

// Cell::ch layout: codepoint (or grapheme index) plus layout flags.
pub const CP_MASK: u32 = 0x1f_ffff;
pub const GRAPHEME: u32 = 1 << 21;
pub const WIDE: u32 = 1 << 22;
pub const SPACER: u32 = 1 << 23;
pub const UL_SHIFT: u32 = 24; // 3 bits: 0 none 1 single 2 double 3 curly 4 dotted 5 dashed
pub const UC_SHIFT: u32 = 27; // 5 bits: index into Term::ucolors, 0 = use fg
const PEN_CH: u32 = 0xff00_0000;
/// Codepoint of a cell showing part of an image: `fg` is the image id and `bg` the
/// position inside the image in cells (row << 16 | column).
const IMAGE: u32 = CP_MASK;
/// Unreferenced images are collected at the latest when they reach this size.
const IMAGE_SLACK: usize = 16 << 20;
const IMAGE_MAX: usize = 128 << 20;
/// Bytes of hyperlinks that trigger the first collection, and the most to keep.
const LINK_LIMIT: usize = 512 << 10;
const LINK_MAX: usize = 16 << 20;
/// Longest control string, such as clipboard contents; anything longer is skipped.
const STRING_MAX: usize = 16 << 20;

// Cell::fg / Cell::bg layout: 24 bit value, 2 bit kind, flags (fg only).
pub const KIND: u32 = 3 << 24;
pub const INDEXED: u32 = 1 << 24;
pub const RGB: u32 = 2 << 24;
pub const COLOR: u32 = 0x03ff_ffff;
pub const BOLD: u32 = 1 << 26;
pub const DIM: u32 = 1 << 27;
pub const ITALIC: u32 = 1 << 28;
pub const REVERSE: u32 = 1 << 29;
pub const HIDDEN: u32 = 1 << 30;
pub const STRIKE: u32 = 1 << 31;

#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub struct Cell {
    pub ch: u32,
    pub fg: u32,
    pub bg: u32,
    /// Key into Term::links, 0 for none.
    pub link: u32,
}

impl Cell {
    pub fn is_image(&self) -> bool {
        self.ch & (CP_MASK | GRAPHEME) == IMAGE
    }
}

pub struct Row {
    pub cells: Vec<Cell>,
    pub wrapped: bool,
    /// A shell prompt starts here (OSC 133).
    prompt: bool,
    pub stamp: u64,
    /// Cells from here on are known to be default cells.
    occ: usize,
}

impl Row {
    fn clear(&mut self, blank: Cell) {
        if blank == Cell::default() {
            self.cells[..self.occ].fill(blank);
            self.occ = 0;
        } else {
            self.cells.fill(blank);
            self.occ = self.cells.len();
        }
        self.wrapped = false;
        self.prompt = false;
    }

    fn flags(&self) -> u8 {
        self.wrapped as u8 * WRAPPED | self.prompt as u8 * PROMPT
    }
}

#[derive(Clone, Copy, Default)]
pub struct Cursor {
    pub row: usize,
    pub col: usize,
    wrap: bool,
    pen: Cell,
    origin: bool,
    charsets: [bool; 2],
    gl: usize,
}

#[derive(Default)]
struct Grid {
    rows: Vec<Row>,
    cur: Cursor,
    saved: Cursor,
    kbd: Vec<u8>,
}

#[derive(Clone)]
pub struct Palette {
    pub colors: [u32; 256],
    pub fg: u32,
    pub bg: u32,
    pub cursor: Option<u32>,
}

pub mod mode {
    pub const APP_CURSOR: u32 = 1;
    pub const WRAP: u32 = 1 << 1;
    pub const INSERT: u32 = 1 << 2;
    pub const CURSOR: u32 = 1 << 3;
    pub const M_CLICK: u32 = 1 << 4;
    pub const M_DRAG: u32 = 1 << 5;
    pub const M_MOTION: u32 = 1 << 6;
    pub const M_SGR: u32 = 1 << 7;
    pub const FOCUS: u32 = 1 << 8;
    pub const BRACKET: u32 = 1 << 9;
    pub const ALT_SCROLL: u32 = 1 << 10;
    pub const LNM: u32 = 1 << 11;
    pub const REVERSE: u32 = 1 << 12;
    pub const MOUSE: u32 = M_CLICK | M_DRAG | M_MOTION;
}

pub enum Event {
    Title,
    Bell,
    ClipboardSet(Vec<u8>),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SelKind {
    Char,
    Line,
    Block,
}

/// Selection between two absolute positions, both ends inclusive.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Sel {
    pub a: (u64, usize),
    pub b: (u64, usize),
    pub kind: SelKind,
}

impl Sel {
    pub fn contains(&self, line: u64, col: usize) -> bool {
        let (s, e) = if self.a <= self.b { (self.a, self.b) } else { (self.b, self.a) };
        if line < s.0 || line > e.0 {
            return false;
        }
        match self.kind {
            SelKind::Line => true,
            SelKind::Char => (line, col) >= s && (line, col) <= e,
            SelKind::Block => {
                let (l, r) = (self.a.1.min(self.b.1), self.a.1.max(self.b.1));
                col >= l && col <= r
            }
        }
    }
}

// ---- scrollback line packing ----
// [flags: WRAPPED | HAS_IMAGE | ...][len lo][len hi] then UTF-8 text with escapes:
//   0x00 fg(4) bg(4) pen(1)  attribute change
//   0x01                      empty cell
//   0x02 idx(4)               grapheme cell
//   0x03                      next cell is double width
//   0x05 link(4)              hyperlink change
//   0x04 id(4) pos(4) n(2)    n image cells in consecutive columns

pub type Packed = Box<[u8]>;

/// Length of the prefix whose items all satisfy `ok`. Checks blocks without branching
/// so that the compiler can use SIMD instructions.
#[inline(always)]
fn run_len<T>(items: &[T], ok: impl Fn(&T) -> bool) -> usize {
    const N: usize = 16;
    let blocks = items.chunks_exact(N).take_while(|b| b.iter().fold(true, |a, i| a & ok(i))).count() * N;
    blocks + items[blocks..].iter().take_while(|i| ok(i)).count()
}

const WRAPPED: u8 = 1;
const HAS_IMAGE: u8 = 2;
const HAS_LINK: u8 = 4;
const PROMPT: u8 = 8;

fn pack(cells: &[Cell], flags: u8, buf: &mut Vec<u8>) -> Packed {
    let blank = Cell::default();
    let len = cells.iter().rposition(|c| *c != blank).map_or(0, |i| i + 1);
    buf.clear();
    buf.push(flags);
    buf.extend_from_slice(&(len as u16).to_le_bytes());
    let (mut fg, mut bg, mut pen, mut link) = (0, 0, 0, 0);
    let mut i = 0;
    while i < len {
        let c = &cells[i];
        i += 1;
        if c.ch & SPACER != 0 {
            continue;
        }
        if c.is_image() {
            let run = cells[i..len].iter().zip(1..).take_while(|(n, k)| n.is_image() && n.fg == c.fg && n.bg == c.bg + k);
            let n = run.count();
            i += n;
            buf[0] |= HAS_IMAGE;
            buf.push(4);
            buf.extend_from_slice(&c.fg.to_le_bytes());
            buf.extend_from_slice(&c.bg.to_le_bytes());
            buf.extend_from_slice(&(n as u16 + 1).to_le_bytes());
            continue;
        }
        if c.fg != fg || c.bg != bg || c.ch & PEN_CH != pen {
            (fg, bg, pen) = (c.fg, c.bg, c.ch & PEN_CH);
            buf.push(0);
            buf.extend_from_slice(&fg.to_le_bytes());
            buf.extend_from_slice(&bg.to_le_bytes());
            buf.push((pen >> 24) as u8);
        }
        if c.link != link {
            link = c.link;
            buf[0] |= HAS_LINK;
            buf.push(5);
            buf.extend_from_slice(&link.to_le_bytes());
        }
        // Most text is ASCII with constant attributes: copy such runs in one go.
        let plain = |c: &Cell| {
            ((c.ch ^ pen).wrapping_sub(0x20) < 0x60) & ((c.fg ^ fg) | (c.bg ^ bg) | (c.link ^ link) == 0)
        };
        if plain(c) {
            let rest = &cells[i..len];
            let n = run_len(rest, plain);
            buf.extend(cells[i - 1..i + n].iter().map(|c| c.ch as u8));
            i += n;
            continue;
        }
        if c.ch & WIDE != 0 {
            buf.push(3);
        }
        let cp = c.ch & CP_MASK;
        if c.ch & GRAPHEME != 0 {
            buf.push(2);
            buf.extend_from_slice(&cp.to_le_bytes());
        } else if cp < 0x20 {
            buf.push(1);
        } else {
            let mut b = [0; 4];
            let s = char::from_u32(cp).unwrap_or(' ').encode_utf8(&mut b);
            buf.extend_from_slice(s.as_bytes());
        }
    }
    buf.as_slice().into()
}

fn packed_len(p: &[u8]) -> usize {
    u16::from_le_bytes([p[1], p[2]]) as usize
}

fn unpack(p: &[u8], out: &mut Vec<Cell>) -> bool {
    let (mut fg, mut bg, mut pen, mut wide, mut link) = (0, 0, 0, 0, 0);
    let mut i = 3;
    let u32at = |i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
    while i < p.len() {
        let b = p[i];
        let cp = match b {
            0 => {
                fg = u32at(i + 1);
                bg = u32at(i + 5);
                pen = (p[i + 9] as u32) << 24;
                i += 10;
                continue;
            }
            3 => {
                wide = WIDE;
                i += 1;
                continue;
            }
            4 => {
                let (id, pos) = (u32at(i + 1), u32at(i + 5));
                let n = u16::from_le_bytes([p[i + 9], p[i + 10]]) as u32;
                out.extend((0..n).map(|k| Cell { ch: IMAGE, fg: id, bg: pos + k, link: 0 }));
                i += 11;
                continue;
            }
            5 => {
                link = u32at(i + 1);
                i += 5;
                continue;
            }
            1 => {
                i += 1;
                0
            }
            2 => {
                i += 5;
                GRAPHEME | u32at(i - 4)
            }
            _ => {
                let n = match b {
                    0..0x80 => 1,
                    0x80..0xe0 => 2,
                    0xe0..0xf0 => 3,
                    _ => 4,
                };
                let mut v = if n == 1 { b as u32 } else { b as u32 & (0x7f >> n) };
                for k in 1..n {
                    v = v << 6 | (p[i + k] as u32 & 0x3f);
                }
                i += n;
                v
            }
        };
        out.push(Cell { ch: cp | pen | wide, fg, bg, link });
        if wide != 0 {
            out.push(Cell { ch: SPACER | pen, fg, bg, link });
            wide = 0;
        }
    }
    p[0] & WRAPPED != 0
}

/// Visible rows `top..=bot` moved up by `n` (down if negative).
struct Scroll {
    clock: u64,
    top: usize,
    bot: usize,
    n: isize,
}

/// Scrolls to remember; a buffer older than the oldest one is redrawn completely.
const SCROLLS_MAX: usize = 64;

pub struct Term {
    pub cols: usize,
    pub rows: usize,
    grid: Grid,
    /// The main screen while the alternate one is active.
    main: Option<Grid>,
    top: usize,
    bot: usize,
    tabs: Vec<bool>,
    sb: VecDeque<Packed>,
    sb_limit: usize,
    evicted: u64,
    pub view: usize,
    /// Keep the visible lines in place while output arrives (copy mode).
    pub pinned: bool,
    pub mode: u32,
    pub modify_other: u8,
    pub cursor_shape: u8, // 0/1/2 block, 3/4 underline, 5/6 beam
    pub sync: Option<Instant>,
    pub clock: u64,
    pub dirty_all: u64,
    scrolls: Vec<Scroll>,
    /// Clock of the newest scroll that was forgotten.
    scrolls_lost: u64,
    /// The visible rows have moved since the last frame.
    pub scrolled: bool,
    /// Screen row the cursor was last drawn on, until that row moves.
    pub drawn_row: Option<usize>,
    pub out: Vec<u8>,
    pub events: Vec<Event>,
    pub title: String,
    pub cwd: Option<String>,
    pub pal: Rc<Palette>,
    base_pal: Rc<Palette>,
    pub sel: Option<Sel>,
    graphemes: Vec<Box<str>>,
    grapheme_ids: HashMap<Box<str>, u32>,
    pub ucolors: Vec<u32>,
    last_char: char,
    scratch: Vec<u8>,
    /// The parser is known to be between sequences.
    ground: bool,
    /// Bytes of the unfinished sequence, and whether the rest of it is being skipped.
    pending: usize,
    skip: bool,
    sixel: Option<Box<Decoder>>,
    sixel_scroll: bool,
    sixel_right: bool,
    links: HashMap<u32, Box<str>>,
    link_ids: HashMap<Box<str>, u32>,
    next_link: u32,
    /// Memory used by links, and when to look for unused ones.
    link_bytes: usize,
    link_limit: usize,
    pub images: HashMap<u32, Image>,
    next_image: u32,
    /// Bytes added since the last collection, and bytes alive after it.
    image_new: usize,
    image_live: usize,
    pub cell_px: (usize, usize),
}

fn blank_rows(rows: usize, cols: usize, stamp: u64) -> Vec<Row> {
    (0..rows).map(|_| Row { cells: vec![Cell::default(); cols], wrapped: false, prompt: false, stamp, occ: 0 }).collect()
}

/// If the boundary at `at` cuts a double width character in half, blank it.
fn split_wide(cells: &mut [Cell], at: usize) {
    if at > 0 && at < cells.len() && cells[at].ch & SPACER != 0 {
        cells[at - 1].ch &= PEN_CH;
        cells[at].ch &= PEN_CH;
    }
}

impl Term {
    pub fn new(cols: usize, rows: usize, sb_limit: usize, pal: Rc<Palette>) -> Term {
        let (cols, rows) = (cols.max(2), rows.max(1));
        Term {
            cols,
            rows,
            grid: Grid { rows: blank_rows(rows, cols, 1), ..Default::default() },
            main: None,
            top: 0,
            bot: rows - 1,
            tabs: (0..cols).map(|i| i % 8 == 0).collect(),
            sb: VecDeque::new(),
            sb_limit,
            evicted: 0,
            view: 0,
            pinned: false,
            mode: mode::WRAP | mode::CURSOR | mode::ALT_SCROLL,
            modify_other: 0,
            cursor_shape: 0,
            sync: None,
            clock: 1,
            dirty_all: 1,
            scrolls: Vec::new(),
            scrolls_lost: 0,
            scrolled: false,
            drawn_row: None,
            out: Vec::new(),
            events: Vec::new(),
            title: String::new(),
            cwd: None,
            base_pal: pal.clone(),
            pal,
            sel: None,
            graphemes: Vec::new(),
            grapheme_ids: HashMap::new(),
            ucolors: vec![0],
            last_char: ' ',
            scratch: Vec::new(),
            ground: true,
            pending: 0,
            skip: false,
            sixel: None,
            sixel_scroll: true,
            sixel_right: false,
            links: HashMap::new(),
            link_ids: HashMap::new(),
            next_link: 0,
            link_bytes: 0,
            link_limit: LINK_LIMIT,
            images: HashMap::new(),
            next_image: 0,
            image_new: 0,
            image_live: 0,
            cell_px: (8, 16),
        }
    }

    // ---- queries used by the UI ----

    pub fn is(&self, m: u32) -> bool {
        self.mode & m != 0
    }
    pub fn alt_screen(&self) -> bool {
        self.main.is_some()
    }
    pub fn cursor(&self) -> (usize, usize) {
        (self.grid.cur.row, self.grid.cur.col.min(self.cols - 1))
    }
    pub fn kitty_flags(&self) -> u8 {
        self.grid.kbd.last().copied().unwrap_or(0)
    }
    /// Clock of the last change to visible row `r`, not counting scrolls.
    pub fn row_stamp(&self, r: usize) -> u64 {
        // Lines in the scrollback never change.
        r.checked_sub(self.view).map_or(0, |r| self.grid.rows[r].stamp).max(self.dirty_all)
    }
    /// Where each visible row was at `age`; `None` for rows that were not visible then.
    pub fn row_sources(&self, age: u64) -> Vec<Option<usize>> {
        if self.dirty_all.max(self.scrolls_lost) > age {
            return vec![None; self.rows];
        }
        let mut src: Vec<_> = (0..self.rows).map(Some).collect();
        for s in self.scrolls.iter().filter(|s| s.clock > age) {
            let (part, n) = (&mut src[s.top..=s.bot], s.n.unsigned_abs());
            if s.n > 0 {
                part.rotate_left(n);
                let keep = part.len() - n;
                part[keep..].fill(None);
            } else {
                part.rotate_right(n);
                part[..n].fill(None);
            }
        }
        src
    }
    /// Remember that visible rows are about to move.
    fn note_scroll(&mut self, top: usize, bot: usize, n: isize) {
        // The old cursor image moves along with its row and has to be painted over.
        if let Some(r) = self.drawn_row.take() {
            self.stamp_row(r);
        }
        self.scrolled = true;
        let max = (bot + 1 - top) as isize;
        let clock = self.clock;
        match self.scrolls.last_mut() {
            Some(s) if (s.clock, s.top, s.bot, s.n > 0) == (clock, top, bot, n > 0) => s.n = (s.n + n).clamp(-max, max),
            _ => {
                if self.scrolls.len() == SCROLLS_MAX {
                    self.scrolls_lost = self.scrolls.remove(0).clock;
                }
                self.scrolls.push(Scroll { clock, top, bot, n: n.clamp(-max, max) });
            }
        }
    }
    /// Like `note_scroll`, for rows of the screen instead of the view.
    fn note_screen_scroll(&mut self, top: usize, bot: usize, n: isize) {
        if self.view > 0 || self.pinned || self.sel.is_some() {
            // Highlights belong to line numbers, which may not move with the rows.
            self.scrolled = true;
            self.touch_all();
        } else {
            self.note_scroll(top, bot, n);
        }
    }
    pub fn stamp_row(&mut self, r: usize) {
        if let Some(row) = self.grid.rows.get_mut(r) {
            row.stamp = self.clock;
        }
    }
    /// Like `stamp_row`, for a row of the view.
    pub fn stamp_view_row(&mut self, r: usize) {
        match r.checked_sub(self.view) {
            Some(r) => self.stamp_row(r),
            None => self.touch_all(),
        }
    }
    pub fn touch_all(&mut self) {
        self.dirty_all = self.clock;
        self.scrolls.clear();
    }
    /// Absolute number of the first line that still exists.
    pub fn first_line(&self) -> u64 {
        self.evicted + if self.alt_screen() { self.sb.len() as u64 } else { 0 }
    }
    /// Absolute line number of screen row 0 (ignoring the scrolled view).
    pub fn screen_line(&self) -> u64 {
        self.evicted + self.sb.len() as u64
    }
    pub fn last_line(&self) -> u64 {
        self.screen_line() + self.rows as u64 - 1
    }
    pub fn view_line(&self, r: usize) -> u64 {
        self.screen_line() - self.view as u64 + r as u64
    }
    pub fn line_cells(&self, line: u64, out: &mut Vec<Cell>) -> bool {
        out.clear();
        let i = line.saturating_sub(self.evicted) as usize;
        let wrapped = if i < self.sb.len() {
            unpack(&self.sb[i], out)
        } else if let Some(r) = self.grid.rows.get(i - self.sb.len()) {
            out.extend_from_slice(&r.cells);
            r.wrapped
        } else {
            false
        };
        split_wide(out, self.cols);
        out.resize(self.cols, Cell::default());
        wrapped
    }
    pub fn set_view(&mut self, v: usize) {
        let v = if self.alt_screen() { 0 } else { v.min(self.sb.len()) };
        if v != self.view {
            self.note_scroll(0, self.rows - 1, self.view as isize - v as isize);
            self.view = v;
        }
    }
    pub fn scroll_view(&mut self, up: isize) {
        self.set_view((self.view as isize + up).max(0) as usize);
    }
    pub fn set_sel(&mut self, s: Option<Sel>) {
        if s != self.sel {
            self.sel = s;
            self.touch_all();
        }
    }
    pub fn grapheme(&self, ch: u32) -> &str {
        self.graphemes.get((ch & CP_MASK) as usize).map_or(" ", |s| s)
    }
    pub fn push_text(&self, c: &Cell, s: &mut String) {
        if c.ch & SPACER != 0 {
        } else if c.ch & GRAPHEME != 0 {
            s.push_str(self.grapheme(c.ch));
        } else {
            s.push(char::from_u32((c.ch & CP_MASK).max(0x20)).unwrap_or(' '));
        }
    }
    pub fn sel_text(&self) -> Option<String> {
        let sel = self.sel?;
        let (s, e) = (sel.a.0.min(sel.b.0).max(self.first_line()), sel.a.0.max(sel.b.0));
        let (mut out, mut cells) = (String::new(), Vec::new());
        for line in s..=e.min(self.last_line()) {
            let wrapped = self.line_cells(line, &mut cells);
            let start = out.len();
            for (col, c) in cells.iter().enumerate() {
                if sel.contains(line, col) {
                    self.push_text(c, &mut out);
                }
            }
            if !wrapped || sel.kind == SelKind::Block {
                let keep = out[start..].trim_end_matches(' ').len();
                out.truncate(start + keep);
                if line != e {
                    out.push('\n');
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }
    /// The word around a position (double click).
    pub fn word_at(&self, line: u64, col: usize) -> Sel {
        let mut cells = Vec::new();
        self.line_cells(line, &mut cells);
        let class = |c: &Cell| {
            if c.ch & (GRAPHEME | SPACER | WIDE) != 0 {
                return 1;
            }
            match char::from_u32(c.ch & CP_MASK).unwrap_or(' ') {
                '\0' | ' ' => 0,
                ',' | '│' | '`' | '|' | ':' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' => 2,
                _ => 1,
            }
        };
        let col = col.min(cells.len() - 1);
        let k = class(&cells[col]);
        let (mut l, mut r) = (col, col);
        while l > 0 && class(&cells[l - 1]) == k {
            l -= 1;
        }
        while r + 1 < cells.len() && class(&cells[r + 1]) == k {
            r += 1;
        }
        Sel { a: (line, l), b: (line, r), kind: SelKind::Char }
    }
    /// Text of the logical line that contains `line`, one char per cell, and its first line.
    fn logical_line(&self, line: u64) -> (u64, Vec<char>) {
        let (mut cells, mut first) = (Vec::new(), line);
        while first > self.first_line() && line - first < 20 && self.line_cells(first - 1, &mut cells) {
            first -= 1;
        }
        let (mut text, mut l) = (Vec::new(), first);
        loop {
            let wrapped = self.line_cells(l, &mut cells);
            text.extend(cells.iter().map(|c| {
                if c.ch & (GRAPHEME | SPACER) != 0 { ' ' } else { char::from_u32(c.ch & CP_MASK).unwrap_or(' ') }
            }));
            l += 1;
            if !wrapped || l > self.last_line() || l - first > 40 {
                return (first, text);
            }
        }
    }
    pub fn has_links(&self) -> bool {
        !self.links.is_empty()
    }
    /// Target of the OSC 8 hyperlink at a position.
    pub fn hyperlink_at(&self, line: u64, col: usize) -> Option<&str> {
        let mut cells = Vec::new();
        self.line_cells(line, &mut cells);
        self.links.get(&cells.get(col)?.link).map(|s| &**s)
    }
    /// The hyperlink or plain http(s) URL at a position.
    pub fn url_at(&self, line: u64, col: usize) -> Option<String> {
        if let Some(u) = self.hyperlink_at(line, col) {
            return Some(u.into());
        }
        let (first, text) = self.logical_line(line);
        let at = (line - first) as usize * self.cols + col;
        let (s, e) = find_urls(&text).into_iter().find(|u| u.0 <= at && at < u.1)?;
        Some(text[s..e].iter().collect())
    }
    /// Start and target of every link in the visible part, top to bottom.
    pub fn visible_urls(&self) -> Vec<(u64, usize, String)> {
        let (top, bot) = (self.view_line(0), self.view_line(self.rows - 1));
        let (mut out, mut cells) = (Vec::new(), Vec::new());
        let (mut last_link, mut continued) = (0, false);
        for line in top..=bot {
            let start = out.len();
            let wrapped = self.line_cells(line, &mut cells);
            for (col, c) in cells.iter().enumerate() {
                if c.link != last_link {
                    last_link = c.link;
                    if let Some(u) = self.links.get(&c.link) {
                        out.push((line, col, u.to_string()));
                    }
                }
            }
            if !std::mem::replace(&mut continued, wrapped) {
                let (first, text) = self.logical_line(line);
                for (s, e) in find_urls(&text) {
                    if first + ((e - 1) / self.cols) as u64 >= top {
                        let l = first + (s / self.cols) as u64;
                        let (l, col) = if l < top { (top, 0) } else { (l, s % self.cols) };
                        if l <= bot && self.hyperlink_at(l, col).is_none() {
                            out.push((l, col, text[s..e].iter().collect()));
                        }
                    }
                }
            }
            out[start..].sort_by_key(|u| (u.0, u.1));
        }
        out
    }
    /// The closest prompt line before or after `from`.
    pub fn prompt_near(&self, from: u64, forward: bool) -> Option<u64> {
        let is_prompt = |l: &u64| {
            let i = (l - self.evicted) as usize;
            match self.sb.get(i) {
                Some(p) => p[0] & PROMPT != 0,
                None => self.grid.rows[i - self.sb.len()].prompt,
            }
        };
        if forward { (from + 1..=self.last_line()).find(is_prompt) } else { (self.first_line()..from).rev().find(is_prompt) }
    }

    pub fn set_palette(&mut self, p: Rc<Palette>) {
        self.pal = p.clone();
        self.base_pal = p;
        self.touch_all();
    }
    pub fn set_scrollback(&mut self, n: usize) {
        self.sb_limit = n;
        self.trim_sb();
    }
    fn trim_sb(&mut self) {
        while self.sb.len() > self.sb_limit {
            self.sb.pop_front();
            self.evicted += 1;
        }
        self.view = self.view.min(self.sb.len());
    }

    // ---- resize and reflow ----

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let (cols, rows) = (cols.max(2), rows.max(1));
        if cols == self.cols && rows == self.rows {
            return;
        }
        let stamp = self.clock;
        if let Some(mut main) = self.main.take() {
            self.reflow(&mut main, cols, rows);
            self.main = Some(main);
            let g = &mut self.grid;
            // Keep the cursor visible when the alternate screen shrinks.
            let cut = (g.cur.row + 1).saturating_sub(rows);
            g.rows.drain(..cut);
            g.cur.row -= cut;
            g.rows.truncate(rows);
            for r in &mut g.rows {
                split_wide(&mut r.cells, cols);
                r.cells.resize(cols, Cell::default());
                r.cells.shrink_to_fit();
                r.occ = cols;
            }
            let missing = rows - g.rows.len();
            g.rows.extend(blank_rows(missing, cols, stamp));
        } else {
            let mut g = std::mem::take(&mut self.grid);
            self.reflow(&mut g, cols, rows);
            self.grid = g;
        }
        for c in [&mut self.grid.cur, &mut self.grid.saved] {
            c.row = c.row.min(rows - 1);
            c.col = c.col.min(cols - 1);
            c.wrap = false;
        }
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bot = rows - 1;
        let old = self.tabs.len();
        self.tabs.resize(cols, false);
        for i in old..cols {
            self.tabs[i] = i % 8 == 0;
        }
        self.sel = None;
        self.trim_sb();
        self.touch_all();
    }

    fn reflow(&mut self, g: &mut Grid, cols: usize, rows: usize) {
        let (oc, or) = (self.cols, g.rows.len());
        let blank = Cell::default();
        let used = g.rows.iter().rposition(|r| r.cells.iter().any(|c| *c != blank)).unwrap_or(0).max(g.cur.row);
        let sb_len = self.sb.len();
        let mut lines = std::mem::take(&mut self.sb);
        for r in &g.rows[..=used] {
            lines.push_back(pack(&r.cells, r.flags(), &mut self.scratch));
        }
        // Positions to carry over: top of the screen and the cursor.
        let mut marks = [(sb_len, 0), (sb_len + g.cur.row, g.cur.col)];
        if cols != oc {
            let old = marks;
            let mut out: VecDeque<Packed> = VecDeque::with_capacity(lines.len());
            let mut buf: Vec<Cell> = Vec::new();
            let mut i = 0;
            let mut it = lines.into_iter();
            while let Some(first) = it.next() {
                // Images are cut off rather than wrapped; the hidden part stays in the scrollback.
                if first[0] & 1 == 0 && (packed_len(&first) <= cols || first[0] & 2 != 0) {
                    for (m, o) in marks.iter_mut().zip(old) {
                        if o.0 == i {
                            *m = (out.len(), o.1.min(cols - 1));
                        }
                    }
                    out.push_back(first);
                    i += 1;
                    continue;
                }
                buf.clear();
                let mut prompt = first[0] & PROMPT;
                let mut pos = [None; 2];
                let mut line = first;
                loop {
                    let off = buf.len();
                    for (p, o) in pos.iter_mut().zip(old) {
                        if o.0 == i {
                            *p = Some(off + o.1);
                        }
                    }
                    let wrapped = unpack(&line, &mut buf);
                    i += 1;
                    if !wrapped {
                        break;
                    }
                    buf.resize(off + oc, blank);
                    let Some(next) = it.next() else { break };
                    // Drop the filler left when a wide character wrapped early.
                    if buf.last() == Some(&blank) && next.get(3) == Some(&3) {
                        buf.pop();
                    }
                    line = next;
                }
                let mut p = 0;
                loop {
                    let mut e = (p + cols).min(buf.len());
                    if e < buf.len() && buf[e].ch & SPACER != 0 {
                        e -= 1;
                    }
                    let last = e >= buf.len();
                    for (m, q) in marks.iter_mut().zip(pos) {
                        if let Some(q) = q {
                            if q >= p && (q < e || last) {
                                *m = (out.len(), (q - p).min(cols - 1));
                            }
                        }
                    }
                    out.push_back(pack(&buf[p..e], !last as u8 * WRAPPED | std::mem::take(&mut prompt), &mut self.scratch));
                    if last {
                        break;
                    }
                    p = e;
                }
            }
            lines = out;
        }
        let (mark_top, cur) = (marks[0].0, marks[1]);
        let end = lines.len();
        let mut top = if used + 1 == or { end.saturating_sub(rows) } else { mark_top.max(end.saturating_sub(rows)) };
        top = top.min(cur.0);
        let mut screen = lines.split_off(top);
        self.sb = lines;
        g.rows = (0..rows)
            .map(|_| {
                let mut cells = Vec::with_capacity(cols);
                let line = screen.pop_front();
                let prompt = line.as_ref().is_some_and(|p| p[0] & PROMPT != 0);
                let wrapped = line.is_some_and(|p| unpack(&p, &mut cells));
                split_wide(&mut cells, cols);
                cells.resize(cols, blank);
                Row { occ: cells.len(), cells, wrapped, prompt, stamp: self.clock }
            })
            .collect();
        g.cur.row = (cur.0 - top).min(rows - 1);
        g.cur.col = cur.1;
        g.cur.wrap = false;
        g.saved.row = g.saved.row.min(rows - 1);
        g.saved.col = g.saved.col.min(cols - 1);
    }

    // ---- editing primitives ----

    fn eraser(&self) -> Cell {
        Cell { bg: self.grid.cur.pen.bg, ..Default::default() }
    }

    fn scroll_up(&mut self, top: usize, bot: usize, n: usize) {
        let n = n.min(bot + 1 - top);
        // A view that is entirely in the scrollback stays as it is while it can follow.
        let (view, before) = (self.view, self.screen_line());
        if view < self.rows {
            self.note_screen_scroll(top, bot, n as isize);
        }
        if top == 0 && self.main.is_none() && self.sb_limit > 0 {
            for i in 0..n {
                let r = &self.grid.rows[i];
                let p = pack(&r.cells[..r.occ], r.flags(), &mut self.scratch);
                if self.sb.len() >= self.sb_limit {
                    self.sb.pop_front();
                    self.evicted += 1;
                }
                self.sb.push_back(p);
                if self.view > 0 || self.pinned {
                    self.view = (self.view + 1).min(self.sb.len());
                }
            }
        }
        if view >= self.rows && (self.view - view) as u64 != self.screen_line() - before {
            self.touch_all();
        }
        let (blank, clock) = (self.eraser(), self.clock);
        let rows = &mut self.grid.rows[top..=bot];
        rows.rotate_left(n);
        let keep = rows.len() - n;
        for r in &mut rows[keep..] {
            r.clear(blank);
            r.stamp = clock;
        }
    }

    fn scroll_down(&mut self, top: usize, bot: usize, n: usize) {
        let n = n.min(bot + 1 - top);
        if self.view < self.rows {
            self.note_screen_scroll(top, bot, -(n as isize));
        }
        let (blank, clock) = (self.eraser(), self.clock);
        let rows = &mut self.grid.rows[top..=bot];
        rows.rotate_right(n);
        for r in &mut rows[..n] {
            r.clear(blank);
            r.stamp = clock;
        }
    }

    fn linefeed(&mut self) {
        self.grid.cur.wrap = false;
        if self.grid.cur.row == self.bot {
            self.scroll_up(self.top, self.bot, 1);
        } else if self.grid.cur.row + 1 < self.rows {
            self.grid.cur.row += 1;
        }
    }

    fn erase(&mut self, row: usize, from: usize, to: usize) {
        let (blank, clock) = (self.eraser(), self.clock);
        let r = &mut self.grid.rows[row];
        let to = to.min(r.cells.len());
        if from >= to {
            return;
        }
        split_wide(&mut r.cells, from);
        split_wide(&mut r.cells, to);
        r.cells[from..to].fill(blank);
        if blank != Cell::default() {
            r.occ = r.occ.max(to);
        } else if to >= r.occ {
            r.occ = r.occ.min(from);
        }
        if to == r.cells.len() {
            r.wrapped = false;
            r.prompt &= from > 0;
        }
        r.stamp = clock;
    }

    fn goto(&mut self, row: usize, col: usize) {
        let c = &mut self.grid.cur;
        let (off, max) = if c.origin { (self.top, self.bot) } else { (0, self.rows - 1) };
        c.row = (row + off).min(max);
        c.col = col.min(self.cols - 1);
        c.wrap = false;
    }

    fn combine(&mut self, c: char) {
        let cur = &self.grid.cur;
        let (row, mut col) = (cur.row, if cur.wrap { cur.col } else { cur.col.saturating_sub(1) });
        if self.grid.rows[row].cells[col].ch & SPACER != 0 {
            col = col.saturating_sub(1);
        }
        let ch = self.grid.rows[row].cells[col].ch;
        if self.grid.rows[row].cells[col].is_image() {
            return;
        }
        // Variation selectors and joiners carry no ink of their own.
        if c.is_control() || ch & CP_MASK == 0 && ch & GRAPHEME == 0 || matches!(c as u32, 0x200b..=0x200f | 0xfe00..=0xfe0f) {
            return;
        }
        let new = if ch & GRAPHEME == 0 {
            let base = char::from_u32(ch & CP_MASK).unwrap_or(' ');
            match unicode_normalization::char::compose(base, c) {
                Some(p) => Some(p as u32),
                None => self.intern(format!("{base}{c}")),
            }
        } else {
            let s = self.grapheme(ch);
            if s.len() > 32 { None } else { self.intern(format!("{s}{c}")) }
        };
        if let Some(n) = new {
            let r = &mut self.grid.rows[row];
            r.cells[col].ch = ch & !(CP_MASK | GRAPHEME) | n;
            r.stamp = self.clock;
        }
    }

    fn intern(&mut self, s: String) -> Option<u32> {
        if let Some(i) = self.grapheme_ids.get(s.as_str()) {
            return Some(GRAPHEME | i);
        }
        let i = self.graphemes.len() as u32;
        if i >= 8192 {
            return None;
        }
        self.graphemes.push(s.as_str().into());
        self.grapheme_ids.insert(s.into(), i);
        Some(GRAPHEME | i)
    }

    fn put(&mut self, c: char) {
        let w = if (c as u32) < 0x7f { 1 } else { c.width().unwrap_or(0) };
        if w == 0 {
            return self.combine(c);
        }
        self.last_char = c;
        let wrap_on = self.mode & mode::WRAP != 0;
        if self.grid.cur.wrap && wrap_on || w == 2 && self.grid.cur.col + 1 >= self.cols {
            if wrap_on {
                let row = self.grid.cur.row;
                self.grid.rows[row].wrapped = true;
                self.linefeed();
                self.grid.cur.col = 0;
            } else {
                self.grid.cur.col = self.cols - w;
            }
        }
        let (cols, insert) = (self.cols, self.mode & mode::INSERT != 0);
        let cur = &mut self.grid.cur;
        let (col, pen) = (cur.col, cur.pen);
        let row = &mut self.grid.rows[cur.row];
        row.stamp = self.clock;
        let cells = &mut row.cells[..];
        split_wide(cells, col);
        if insert {
            split_wide(cells, cols - w);
            cells[col..].rotate_right(w);
        } else {
            split_wide(cells, col + w);
        }
        cells[col] = Cell { ch: c as u32 | pen.ch, ..pen };
        if w == 2 {
            cells[col].ch |= WIDE;
            cells[col + 1] = Cell { ch: SPACER | pen.ch, ..pen };
        }
        row.occ = if insert { cols } else { row.occ.max(col + w) };
        cur.wrap = col + w >= cols;
        cur.col = (col + w).min(cols - 1);
    }

    /// Parse program output. Plain text between sequences bypasses the parser.
    pub fn feed(&mut self, parser: &mut vte::Parser, mut data: &[u8]) {
        while !data.is_empty() {
            if self.skip {
                let Some(n) = data.iter().position(|b| matches!(b, 0x07 | 0x18 | 0x1a | 0x1b)) else { return };
                self.skip = false;
                data = &data[n + (data[n] != 0x1b) as usize..];
                continue;
            }
            if self.ground {
                let n = run_len(data, |b| b.wrapping_sub(0x20) < 0x5f);
                if n > 0 {
                    self.put_ascii(&data[..n]);
                    data = &data[n..];
                    continue;
                }
                if data[0] >= 0x80 {
                    let n = run_len(data, |b| *b >= 0x80);
                    let valid = match std::str::from_utf8(&data[..n]) {
                        Ok(t) => t,
                        Err(e) => std::str::from_utf8(&data[..e.valid_up_to()]).unwrap_or(""),
                    };
                    // Broken or incomplete characters are left to the parser.
                    if !valid.is_empty() {
                        valid.chars().for_each(|c| vte::Perform::print(self, c));
                        data = &data[valid.len()..];
                        continue;
                    }
                }
                if matches!(data[0], b'\r' | b'\n') {
                    vte::Perform::execute(self, data[0]);
                    data = &data[1..];
                    continue;
                }
            }
            if self.ground {
                if let Some(n) = self.feed_sgr(data) {
                    data = &data[n..];
                    continue;
                }
            }
            self.ground = false;
            let n = parser.advance_until_terminated(self, data);
            data = &data[n..];
            self.pending += n;
            // The parser stores control strings without a limit and keeps the memory.
            let skip = !self.ground && self.sixel.is_none() && self.pending > STRING_MAX;
            if skip || self.ground && self.pending > 64 << 10 {
                *parser = vte::Parser::new();
                self.skip = skip;
                self.ground = true;
            }
            if self.ground {
                self.pending = 0;
            }
        }
    }

    /// Shortcut for complete colour sequences (`ESC [ 1;31 m`), the most common ones by far.
    fn feed_sgr(&mut self, data: &[u8]) -> Option<usize> {
        let body = data.strip_prefix(b"\x1b[")?;
        let (mut p, mut n) = ([0u16; 16], 0);
        for (i, b) in body.iter().enumerate().take(64) {
            match b {
                b'0'..=b'9' => p[n] = p[n].saturating_mul(10).saturating_add((b - b'0') as u16),
                b';' if n + 1 < p.len() => n += 1,
                b'm' => {
                    self.sgr(p[..=n].chunks(1));
                    return Some(i + 3);
                }
                _ => return None,
            }
        }
        None
    }

    fn put_ascii(&mut self, mut s: &[u8]) {
        let cur = &self.grid.cur;
        if cur.charsets[cur.gl] || self.mode & mode::INSERT != 0 || self.mode & mode::WRAP == 0 {
            return s.iter().for_each(|b| vte::Perform::print(self, *b as char));
        }
        self.last_char = s[s.len() - 1] as char;
        while !s.is_empty() {
            if self.grid.cur.wrap {
                let row = self.grid.cur.row;
                self.grid.rows[row].wrapped = true;
                self.linefeed();
                self.grid.cur.col = 0;
            }
            let cur = &mut self.grid.cur;
            let (row, col, pen) = (&mut self.grid.rows[cur.row], cur.col, cur.pen);
            let end = (col + s.len()).min(self.cols);
            let (now, rest) = s.split_at(end - col);
            split_wide(&mut row.cells, col);
            split_wide(&mut row.cells, end);
            for (c, b) in row.cells[col..end].iter_mut().zip(now) {
                *c = Cell { ch: *b as u32 | pen.ch, ..pen };
            }
            row.occ = row.occ.max(end);
            row.stamp = self.clock;
            cur.wrap = end == self.cols;
            cur.col = end.min(self.cols - 1);
            s = rest;
        }
    }

    /// Put an image at the cursor, scrolling as needed. The cursor ends on its last row.
    fn place(&mut self, img: Image) {
        let (rows, cols) = (img.extent.div_ceil(img.cell.1), img.w.div_ceil(img.cell.0));
        self.next_image = self.next_image.wrapping_add(1);
        let id = self.next_image;
        self.image_new += img.bytes();
        self.images.insert(id, img);
        let before = self.grid.cur;
        if !self.sixel_scroll {
            (self.grid.cur.row, self.grid.cur.col) = (0, 0);
        }
        self.grid.cur.wrap = false;
        let (col, end) = (self.grid.cur.col, (self.grid.cur.col + cols).min(self.cols));
        for r in 0..rows {
            let row = &mut self.grid.rows[self.grid.cur.row];
            split_wide(&mut row.cells, col);
            split_wide(&mut row.cells, end);
            for (i, c) in row.cells[col..end].iter_mut().enumerate() {
                *c = Cell { ch: IMAGE, fg: id, bg: (r as u32) << 16 | i as u32, link: 0 };
            }
            row.occ = row.occ.max(end);
            row.wrapped &= end < self.cols;
            row.stamp = self.clock;
            if r + 1 < rows {
                if self.sixel_scroll {
                    self.linefeed();
                } else if self.grid.cur.row + 1 < self.rows {
                    self.grid.cur.row += 1;
                } else {
                    break;
                }
            }
        }
        if !self.sixel_scroll {
            self.grid.cur = before;
        } else if self.sixel_right {
            self.grid.cur.col = end.min(self.cols - 1);
        }
        if self.image_new > self.image_live + IMAGE_SLACK {
            self.collect_images();
        }
    }

    /// All non-zero values of `f` over every cell; `flag` marks the scrollback lines to look at.
    fn collect(&self, flag: u8, f: impl Fn(&Cell) -> u32) -> HashSet<u32> {
        let (mut used, mut cells) = (HashSet::new(), Vec::new());
        let grids = [Some(&self.grid), self.main.as_ref()];
        for r in grids.into_iter().flatten().flat_map(|g| &g.rows) {
            used.extend(r.cells[..r.occ].iter().map(&f).filter(|v| *v != 0));
        }
        for p in self.sb.iter().filter(|p| p[0] & flag != 0) {
            cells.clear();
            unpack(p, &mut cells);
            used.extend(cells.iter().map(&f).filter(|v| *v != 0));
        }
        used
    }

    /// OSC 8: `key` identifies the link, links with the same key belong together.
    fn set_link(&mut self, key: String, uri: &str) {
        if let Some(id) = self.link_ids.get(key.as_str()) {
            self.grid.cur.pen.link = *id;
            return;
        }
        // Both strings plus the table entries.
        let cost = |key: &str| 2 * key.len() + 64;
        if self.link_bytes >= self.link_limit {
            let used = self.collect(HAS_LINK, |c| c.link);
            self.links.retain(|id, _| used.contains(id));
            self.link_ids.retain(|_, id| used.contains(id));
            self.link_bytes = self.link_ids.keys().map(|k| cost(k)).sum();
            if self.link_bytes > LINK_MAX {
                // Text keeps its ids, which no longer lead anywhere.
                (self.links, self.link_ids, self.link_bytes) = Default::default();
            }
            self.link_limit = LINK_LIMIT.max(self.link_bytes * 2);
        }
        self.link_bytes += cost(&key);
        self.next_link = self.next_link.wrapping_add(1).max(1);
        self.links.insert(self.next_link, uri.into());
        self.link_ids.insert(key.into(), self.next_link);
        self.grid.cur.pen.link = self.next_link;
    }

    /// Free images that no cell refers to any more.
    pub fn collect_images(&mut self) {
        if self.images.is_empty() {
            return;
        }
        let used = self.collect(HAS_IMAGE, |c| if c.is_image() { c.fg } else { 0 });
        self.images.retain(|id, _| used.contains(id));
        self.image_live = self.images.values().map(Image::bytes).sum();
        self.image_new = 0;
        // Too much is still visible in the scrollback: give up the oldest images.
        while self.image_live > IMAGE_MAX && self.images.len() > 1 {
            let old = *self.images.keys().min().unwrap();
            self.image_live -= self.images.remove(&old).map_or(0, |i| i.bytes());
            self.touch_all();
        }
        if self.images.is_empty() {
            self.images = HashMap::new();
        }
    }

    fn set_alt(&mut self, on: bool) {
        if on == self.main.is_some() {
            return;
        }
        if on {
            let new = Grid {
                rows: blank_rows(self.rows, self.cols, self.clock),
                cur: self.grid.cur,
                ..Default::default()
            };
            self.main = Some(std::mem::replace(&mut self.grid, new));
        } else if let Some(m) = self.main.take() {
            let cur = self.grid.cur;
            self.grid = m;
            self.grid.cur = Cursor { pen: cur.pen, row: cur.row, col: cur.col, ..self.grid.cur };
        }
        self.view = 0;
        self.sel = None;
        self.touch_all();
    }

    fn set_mode(&mut self, private: bool, n: u16, on: bool) {
        let bit = match (private, n) {
            (false, 4) => mode::INSERT,
            (false, 20) => mode::LNM,
            (true, 1) => mode::APP_CURSOR,
            (true, 5) => {
                self.touch_all();
                mode::REVERSE
            }
            (true, 6) => {
                self.grid.cur.origin = on;
                self.goto(0, 0);
                return;
            }
            (true, 7) => mode::WRAP,
            (true, 25) => mode::CURSOR,
            (true, 80) => {
                self.sixel_scroll = !on;
                return;
            }
            (true, 8452) => {
                self.sixel_right = on;
                return;
            }
            (true, 1000) => mode::M_CLICK,
            (true, 1002) => mode::M_DRAG,
            (true, 1003) => mode::M_MOTION,
            (true, 1004) => mode::FOCUS,
            (true, 1006) => mode::M_SGR,
            (true, 1007) => mode::ALT_SCROLL,
            (true, 2004) => mode::BRACKET,
            (true, 47 | 1047) => return self.set_alt(on),
            (true, 1048) => {
                if on {
                    self.grid.saved = self.grid.cur;
                } else {
                    self.grid.cur = self.grid.saved;
                }
                return;
            }
            (true, 1049) => {
                if on && self.main.is_none() {
                    self.grid.saved = self.grid.cur;
                    self.set_alt(true);
                } else if !on && self.main.is_some() {
                    self.set_alt(false);
                    self.grid.cur = self.grid.saved;
                }
                return;
            }
            (true, 2026) => {
                self.sync = on.then(Instant::now);
                return;
            }
            _ => return,
        };
        if on {
            self.mode |= bit;
        } else {
            self.mode &= !bit;
        }
    }

    fn query_mode(&self, private: bool, n: u16) -> u8 {
        let bit = match (private, n) {
            (false, 4) => mode::INSERT,
            (false, 20) => mode::LNM,
            (true, 1) => mode::APP_CURSOR,
            (true, 5) => mode::REVERSE,
            (true, 6) => return if self.grid.cur.origin { 1 } else { 2 },
            (true, 7) => mode::WRAP,
            (true, 25) => mode::CURSOR,
            (true, 1000) => mode::M_CLICK,
            (true, 1002) => mode::M_DRAG,
            (true, 1003) => mode::M_MOTION,
            (true, 1004) => mode::FOCUS,
            (true, 1006) => mode::M_SGR,
            (true, 1007) => mode::ALT_SCROLL,
            (true, 2004) => mode::BRACKET,
            (true, 47 | 1047 | 1049) => return if self.alt_screen() { 1 } else { 2 },
            (true, 80) => return if self.sixel_scroll { 2 } else { 1 },
            (true, 8452) => return if self.sixel_right { 1 } else { 2 },
            (true, 2026) => return if self.sync.is_some() { 1 } else { 2 },
            _ => return 0,
        };
        if self.mode & bit != 0 { 1 } else { 2 }
    }

    fn sgr<'a>(&mut self, mut it: impl Iterator<Item = &'a [u16]>) {
        let mut pen = self.grid.cur.pen;
        while let Some(p) = it.next() {
            match p[0] {
                0 => pen = Cell { link: pen.link, ..Default::default() },
                1 => pen.fg |= BOLD,
                2 => pen.fg |= DIM,
                3 => pen.fg |= ITALIC,
                4 => {
                    let style = p.get(1).copied().unwrap_or(1).min(5) as u32;
                    pen.ch = pen.ch & !(7 << UL_SHIFT) | style << UL_SHIFT;
                }
                21 => pen.ch = pen.ch & !(7 << UL_SHIFT) | 2 << UL_SHIFT,
                7 => pen.fg |= REVERSE,
                8 => pen.fg |= HIDDEN,
                9 => pen.fg |= STRIKE,
                22 => pen.fg &= !(BOLD | DIM),
                23 => pen.fg &= !ITALIC,
                24 => pen.ch &= !(7 << UL_SHIFT),
                27 => pen.fg &= !REVERSE,
                28 => pen.fg &= !HIDDEN,
                29 => pen.fg &= !STRIKE,
                n @ 30..=37 => pen.fg = pen.fg & !COLOR | INDEXED | (n as u32 - 30),
                n @ 90..=97 => pen.fg = pen.fg & !COLOR | INDEXED | (n as u32 - 82),
                n @ 40..=47 => pen.bg = INDEXED | (n as u32 - 40),
                n @ 100..=107 => pen.bg = INDEXED | (n as u32 - 92),
                39 => pen.fg &= !COLOR,
                49 => pen.bg = 0,
                59 => pen.ch &= !(31 << UC_SHIFT),
                n @ (38 | 48 | 58) => {
                    let c = if p.len() > 1 {
                        match (p[1], p.len()) {
                            (5, 3..) => Some(INDEXED | (p[2] as u32 & 255)),
                            (2, 5..) => {
                                let v = &p[p.len().min(6) - 3..];
                                Some(rgb(v[0], v[1], v[2]))
                            }
                            _ => None,
                        }
                    } else {
                        let mut next = || it.next().map_or(0, |p| p[0]);
                        match next() {
                            5 => Some(INDEXED | (next() as u32 & 255)),
                            2 => Some(rgb(next(), next(), next())),
                            _ => None,
                        }
                    };
                    match (c, n) {
                        (Some(c), 38) => pen.fg = pen.fg & !COLOR | c,
                        (Some(c), 48) => pen.bg = c,
                        (Some(c), _) => {
                            let i = self.ucolors.iter().position(|u| *u == c).unwrap_or_else(|| {
                                if self.ucolors.len() < 32 {
                                    self.ucolors.push(c);
                                    self.ucolors.len() - 1
                                } else {
                                    0
                                }
                            });
                            pen.ch = pen.ch & !(31 << UC_SHIFT) | (i as u32) << UC_SHIFT;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        self.grid.cur.pen = pen;
    }

    fn reset(&mut self) {
        self.set_alt(false);
        self.grid = Grid { rows: blank_rows(self.rows, self.cols, self.clock), ..Default::default() };
        self.top = 0;
        self.bot = self.rows - 1;
        self.tabs = (0..self.cols).map(|i| i % 8 == 0).collect();
        self.mode = mode::WRAP | mode::CURSOR | mode::ALT_SCROLL;
        self.modify_other = 0;
        (self.sixel_scroll, self.sixel_right) = (true, false);
        self.cursor_shape = 0;
        self.pal = self.base_pal.clone();
        self.touch_all();
    }

    fn reply(&mut self, s: String) {
        self.out.extend_from_slice(s.as_bytes());
    }

    fn osc_color(&mut self, code: &str, slot: Slot, spec: &str, st: &str) {
        let get = |p: &Palette| match slot {
            Slot::Index(i) => p.colors[i],
            Slot::Fg => p.fg,
            Slot::Bg => p.bg,
            Slot::Cursor => p.cursor.unwrap_or(p.fg),
        };
        if spec == "?" {
            let c = get(&self.pal);
            let (r, g, b) = (c >> 16 & 255, c >> 8 & 255, c & 255);
            self.reply(format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}{st}"));
        } else if let Some(c) = parse_color(spec) {
            let p = Rc::make_mut(&mut self.pal);
            match slot {
                Slot::Index(i) => p.colors[i] = c,
                Slot::Fg => p.fg = c,
                Slot::Bg => p.bg = c,
                Slot::Cursor => p.cursor = Some(c),
            }
            self.touch_all();
        }
    }
}

/// Index ranges of http(s) URLs, without trailing punctuation and unbalanced brackets.
fn find_urls(text: &[char]) -> Vec<(usize, usize)> {
    let ok = |c: &char| c.is_ascii_graphic() && !"\"<>`{}|\\^".contains(*c);
    let starts = |i: usize, s: &str| text[i..].iter().copied().take(s.len()).eq(s.chars());
    let (mut out, mut i) = (Vec::new(), 0);
    while i < text.len() {
        let n = if text[i] != 'h' {
            0
        } else if starts(i, "https://") {
            8
        } else if starts(i, "http://") {
            7
        } else {
            0
        };
        if n == 0 {
            i += 1;
            continue;
        }
        let mut e = text[i..].iter().position(|c| !ok(c)).map_or(text.len(), |k| i + k);
        let next = e;
        let count = |e: usize, c: char| text[i..e].iter().filter(|x| **x == c).count();
        while e > i + n {
            match text[e - 1] {
                '.' | ',' | ';' | ':' | '!' | '?' | '\'' => e -= 1,
                ')' if count(e, ')') > count(e, '(') => e -= 1,
                ']' if count(e, ']') > count(e, '[') => e -= 1,
                _ => break,
            }
        }
        if e > i + n {
            out.push((i, e));
        }
        i = next;
    }
    out
}

#[derive(Clone, Copy)]
enum Slot {
    Index(usize),
    Fg,
    Bg,
    Cursor,
}

fn rgb(r: u16, g: u16, b: u16) -> u32 {
    RGB | (r as u32 & 255) << 16 | (g as u32 & 255) << 8 | (b as u32 & 255)
}

pub fn parse_color(s: &str) -> Option<u32> {
    if let Some(s) = s.strip_prefix("rgb:") {
        let mut v = 0;
        let mut n = 0;
        for p in s.split('/') {
            let x = u32::from_str_radix(p, 16).ok()?;
            let max = (1u32 << (4 * p.len().clamp(1, 4))) - 1;
            v = v << 8 | (x.min(max) * 255 / max);
            n += 1;
        }
        return (n == 3).then_some(v);
    }
    let s = s.strip_prefix('#').unwrap_or(s);
    (s.len() == 6).then(|| u32::from_str_radix(s, 16).ok()).flatten()
}

pub fn b64_decode(s: &[u8]) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (Vec::with_capacity(s.len() * 3 / 4), 0u32, 0);
    for &b in s {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&String::from_utf8_lossy(&b[i + 1..i + 3]), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl vte::Perform for Term {
    fn terminated(&self) -> bool {
        self.ground
    }

    fn print(&mut self, c: char) {
        let cur = &self.grid.cur;
        if cur.charsets[cur.gl] && ('`'..='~').contains(&c) {
            const DEC: [char; 31] = [
                '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻', '─', '⎼', '⎽',
                '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
            ];
            return self.put(DEC[c as usize - '`' as usize]);
        }
        self.put(c);
    }

    fn execute(&mut self, b: u8) {
        match b {
            7 => self.events.push(Event::Bell),
            8 => {
                let c = &mut self.grid.cur;
                c.col = c.col.saturating_sub(1);
                c.wrap = false;
            }
            9 => {
                let c = &mut self.grid.cur;
                if !c.wrap {
                    c.col = (c.col + 1..self.cols).find(|i| self.tabs[*i]).unwrap_or(self.cols - 1);
                }
            }
            10..=12 => {
                self.linefeed();
                if self.is(mode::LNM) {
                    self.grid.cur.col = 0;
                }
            }
            13 => {
                self.grid.cur.col = 0;
                self.grid.cur.wrap = false;
            }
            14 => self.grid.cur.gl = 1,
            15 => self.grid.cur.gl = 0,
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &vte::Params, inter: &[u8], _ignore: bool, action: char) {
        self.ground = true;
        let raw = |i: usize| params.iter().nth(i).map_or(0, |p| p[0]);
        // Count style parameter: missing or zero means one.
        let n = raw(0).max(1) as usize;
        let (row, col) = (self.grid.cur.row, self.grid.cur.col);
        match (inter, action) {
            ([], 'A') => {
                let min = if row >= self.top { self.top } else { 0 };
                self.grid.cur.row = row.saturating_sub(n).max(min);
                self.grid.cur.wrap = false;
            }
            ([], 'B' | 'e') => {
                let max = if row <= self.bot { self.bot } else { self.rows - 1 };
                self.grid.cur.row = (row + n).min(max);
                self.grid.cur.wrap = false;
            }
            ([], 'C' | 'a') => {
                self.grid.cur.col = (col + n).min(self.cols - 1);
                self.grid.cur.wrap = false;
            }
            ([], 'D') => {
                self.grid.cur.col = col.saturating_sub(n);
                self.grid.cur.wrap = false;
            }
            ([], 'E' | 'F') => {
                self.grid.cur.row = if action == 'E' { (row + n).min(self.rows - 1) } else { row.saturating_sub(n) };
                self.grid.cur.col = 0;
                self.grid.cur.wrap = false;
            }
            ([], 'G' | '`') => {
                self.grid.cur.col = (n - 1).min(self.cols - 1);
                self.grid.cur.wrap = false;
            }
            ([], 'd') => self.goto(n - 1, col),
            ([], 'H' | 'f') => self.goto(n - 1, raw(1).max(1) as usize - 1),
            ([], 'I') => (0..n.min(self.cols)).for_each(|_| self.execute(9)),
            ([], 'Z') => {
                for _ in 0..n.min(self.cols) {
                    let c = self.grid.cur.col;
                    self.grid.cur.col = (0..c).rev().find(|i| self.tabs[*i]).unwrap_or(0);
                }
                self.grid.cur.wrap = false;
            }
            ([], 'J') => match raw(0) {
                0 => {
                    self.erase(row, col, self.cols);
                    (row + 1..self.rows).for_each(|r| self.erase(r, 0, self.cols));
                }
                1 => {
                    (0..row).for_each(|r| self.erase(r, 0, self.cols));
                    self.erase(row, 0, col + 1);
                }
                2 => (0..self.rows).for_each(|r| self.erase(r, 0, self.cols)),
                3 => {
                    self.evicted += self.sb.len() as u64;
                    self.sb = VecDeque::new();
                    self.view = 0;
                    self.sel = None;
                    self.touch_all();
                }
                _ => {}
            },
            ([], 'K') => match raw(0) {
                0 => self.erase(row, col, self.cols),
                1 => self.erase(row, 0, col + 1),
                2 => self.erase(row, 0, self.cols),
                _ => {}
            },
            ([], 'X') => self.erase(row, col, col + n),
            ([], '@' | 'P') => {
                let (blank, cols) = (self.eraser(), self.cols);
                let n = n.min(cols - col);
                let r = &mut self.grid.rows[row];
                split_wide(&mut r.cells, col);
                if action == '@' {
                    split_wide(&mut r.cells, cols - n);
                    r.cells[col..].rotate_right(n);
                    r.cells[col..col + n].fill(blank);
                } else {
                    split_wide(&mut r.cells, col + n);
                    r.cells[col..].rotate_left(n);
                    r.cells[cols - n..].fill(blank);
                }
                r.wrapped = false;
                r.occ = cols;
                r.stamp = self.clock;
                self.grid.cur.wrap = false;
            }
            ([], 'L' | 'M') if row >= self.top && row <= self.bot => {
                if action == 'L' {
                    self.scroll_down(row, self.bot, n);
                } else if row == 0 {
                    // Deleting lines must not feed the scrollback.
                    let lim = std::mem::take(&mut self.sb_limit);
                    self.scroll_up(row, self.bot, n);
                    self.sb_limit = lim;
                } else {
                    self.scroll_up(row, self.bot, n);
                }
                self.grid.cur.col = 0;
                self.grid.cur.wrap = false;
            }
            ([], 'S') => self.scroll_up(self.top, self.bot, n),
            ([], 'T') => self.scroll_down(self.top, self.bot, n),
            ([], 'b') => {
                let c = self.last_char;
                (0..n.min(self.cols * self.rows)).for_each(|_| self.put(c));
            }
            ([], 'g') => match raw(0) {
                0 => self.tabs[col] = false,
                3 => self.tabs.fill(false),
                _ => {}
            },
            ([], 'h' | 'l') | ([b'?'], 'h' | 'l') => {
                for p in params.iter() {
                    self.set_mode(!inter.is_empty(), p[0], action == 'h');
                }
            }
            ([b'$'], 'p') | ([b'?', b'$'], 'p') => {
                let private = inter.len() == 2;
                let s = self.query_mode(private, raw(0));
                self.reply(format!("\x1b[{}{};{s}$y", if private { "?" } else { "" }, raw(0)));
            }
            ([], 'm') => self.sgr(params.iter()),
            ([b'>'], 'm') => {
                if raw(0) == 4 {
                    self.modify_other = raw(1) as u8;
                }
            }
            ([], 'n') => match raw(0) {
                5 => self.reply("\x1b[0n".into()),
                6 => {
                    let off = if self.grid.cur.origin { self.top } else { 0 };
                    self.reply(format!("\x1b[{};{}R", row.saturating_sub(off) + 1, col + 1));
                }
                _ => {}
            },
            ([], 'c') if raw(0) == 0 => self.reply("\x1b[?62;4;22;52c".into()),
            ([b'>'], 'c') if raw(0) == 0 => self.reply("\x1b[>1;100;0c".into()),
            ([b'>'], 'q') => self.reply(format!("\x1bP>|gloomyterm({})\x1b\\", env!("CARGO_PKG_VERSION"))),
            ([b' '], 'q') => self.cursor_shape = raw(0) as u8,
            ([b'!'], 'p') => {
                self.mode = self.mode & !(mode::INSERT | mode::APP_CURSOR) | mode::WRAP | mode::CURSOR;
                self.grid.cur.pen = Cell::default();
                self.grid.cur.origin = false;
                (self.top, self.bot) = (0, self.rows - 1);
            }
            ([], 'r') => {
                let bot = if raw(1) == 0 { self.rows } else { (raw(1) as usize).min(self.rows) };
                if n < bot {
                    (self.top, self.bot) = (n - 1, bot - 1);
                    self.goto(0, 0);
                }
            }
            ([], 's') => self.grid.saved = self.grid.cur,
            ([], 'u') => self.grid.cur = self.grid.saved,
            ([], 't') => {
                let (w, h) = self.cell_px;
                match raw(0) {
                    14 => self.reply(format!("\x1b[4;{};{}t", h * self.rows, w * self.cols)),
                    16 => self.reply(format!("\x1b[6;{h};{w}t")),
                    18 => self.reply(format!("\x1b[8;{};{}t", self.rows, self.cols)),
                    _ => {}
                }
            }
            // XTSMGRAPHICS: colour registers and maximum image size.
            ([b'?'], 'S') => match raw(0) {
                1 => self.reply(format!("\x1b[?1;0;{MAX_COLORS}S")),
                2 => {
                    let (w, h) = self.cell_px;
                    self.reply(format!("\x1b[?2;0;{};{}S", w * self.cols, h * self.rows));
                }
                n => self.reply(format!("\x1b[?{n};1S")),
            },
            // Kitty keyboard protocol; only "disambiguate" (1) is supported.
            ([b'?'], 'u') => self.reply(format!("\x1b[?{}u", self.kitty_flags())),
            ([b'>'], 'u') => {
                if self.grid.kbd.len() < 16 {
                    self.grid.kbd.push(raw(0) as u8 & 1);
                }
            }
            ([b'<'], 'u') => {
                let keep = self.grid.kbd.len().saturating_sub(n);
                self.grid.kbd.truncate(keep);
            }
            ([b'='], 'u') => {
                let old = self.grid.kbd.pop().unwrap_or(0);
                let f = raw(0) as u8 & 1;
                self.grid.kbd.push(match raw(1) {
                    2 => old | f,
                    3 => old & !f,
                    _ => f,
                });
            }
            _ => {}
        }
    }

    fn hook(&mut self, params: &vte::Params, inter: &[u8], _ignore: bool, action: char) {
        if inter.is_empty() && action == 'q' {
            let p1 = params.iter().next().map_or(0, |p| p[0]);
            self.sixel = Some(Box::new(Decoder::new(p1)));
        }
    }

    fn put(&mut self, b: u8) {
        if let Some(s) = &mut self.sixel {
            s.put(b);
        }
    }

    fn unhook(&mut self) {
        if let Some(img) = self.sixel.take().and_then(|s| s.finish(self.cell_px)) {
            self.place(img);
        }
    }

    fn esc_dispatch(&mut self, inter: &[u8], _ignore: bool, b: u8) {
        self.ground = true;
        match (inter, b) {
            ([], b'7') => self.grid.saved = self.grid.cur,
            ([], b'8') => self.grid.cur = self.grid.saved,
            ([], b'D') => self.linefeed(),
            ([], b'E') => {
                self.linefeed();
                self.grid.cur.col = 0;
            }
            ([], b'H') => {
                let c = self.grid.cur.col;
                self.tabs[c] = true;
            }
            ([], b'M') => {
                if self.grid.cur.row == self.top {
                    self.scroll_down(self.top, self.bot, 1);
                } else {
                    self.grid.cur.row = self.grid.cur.row.saturating_sub(1);
                }
                self.grid.cur.wrap = false;
            }
            ([], b'c') => self.reset(),
            ([b'('], c) => self.grid.cur.charsets[0] = c == b'0',
            ([b')'], c) => self.grid.cur.charsets[1] = c == b'0',
            ([b'#'], b'8') => {
                for r in &mut self.grid.rows {
                    r.cells.fill(Cell { ch: 'E' as u32, ..Default::default() });
                    r.occ = r.cells.len();
                    r.stamp = self.clock;
                }
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell: bool) {
        let st = if bell { "\x07" } else { "\x1b\\" };
        let arg = |i: usize| params.get(i).map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
        match params[0] {
            b"0" | b"2" => {
                let t: Vec<_> = params[1..].iter().map(|p| String::from_utf8_lossy(p)).collect();
                self.title = t.join(";").chars().filter(|c| !c.is_control()).take(256).collect();
                self.events.push(Event::Title);
            }
            b"4" => {
                for i in (1..params.len().saturating_sub(1)).step_by(2) {
                    if let Ok(n @ 0..256) = arg(i).parse::<usize>() {
                        self.osc_color(&format!("4;{n}"), Slot::Index(n), &arg(i + 1), st);
                    }
                }
            }
            b"7" => {
                let s = arg(1);
                if let Some(p) = s.strip_prefix("file://").and_then(|p| p.find('/').map(|i| &p[i..])) {
                    self.cwd = Some(percent_decode(p));
                }
            }
            b"8" => {
                let uri: Vec<_> = params.iter().skip(2).map(|p| String::from_utf8_lossy(p)).collect();
                let uri: String = uri.join(";").chars().filter(|c| !c.is_control()).collect();
                if uri.is_empty() || uri.len() + arg(1).len() > 4096 {
                    self.grid.cur.pen.link = 0;
                } else {
                    let attrs = arg(1);
                    let id = attrs.split(':').find_map(|a| a.strip_prefix("id=")).unwrap_or("");
                    self.set_link(format!("{id}\0{uri}"), &uri);
                }
            }
            b"133" if arg(1) == "A" => {
                let row = self.grid.cur.row;
                self.grid.rows[row].prompt = true;
            }
            b"10" => self.osc_color("10", Slot::Fg, &arg(1), st),
            b"11" => self.osc_color("11", Slot::Bg, &arg(1), st),
            b"12" => self.osc_color("12", Slot::Cursor, &arg(1), st),
            // Applications may set the clipboard but never read it.
            b"52" if params.len() > 2 && params[2] != b"?" => {
                if let Some(d) = b64_decode(params[2]) {
                    self.events.push(Event::ClipboardSet(d));
                }
            }
            b"104" | b"110" | b"111" | b"112" => {
                let base = self.base_pal.clone();
                let p = Rc::make_mut(&mut self.pal);
                match params[0] {
                    b"104" => p.colors = base.colors,
                    b"110" => p.fg = base.fg,
                    b"111" => p.bg = base.bg,
                    _ => p.cursor = base.cursor,
                }
                self.touch_all();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(c: usize, r: usize) -> Term {
        Term::new(c, r, 1000, Rc::new(Palette { colors: [0; 256], fg: 0xffffff, bg: 0x242424, cursor: None }))
    }
    fn feed(t: &mut Term, s: &str) {
        t.feed(&mut vte::Parser::new(), s.as_bytes());
    }
    fn line(t: &Term, l: u64) -> String {
        let (mut v, mut s) = (Vec::new(), String::new());
        t.line_cells(l, &mut v);
        v.iter().for_each(|c| t.push_text(c, &mut s));
        s.trim_end().to_string()
    }
    fn screen(t: &Term) -> Vec<String> {
        (0..t.rows).map(|r| line(t, t.screen_line() + r as u64)).collect()
    }

    #[test]
    fn wrap_and_wide() {
        let mut t = term(5, 3);
        feed(&mut t, "ab日本語");
        assert_eq!(screen(&t), ["ab日", "本語", ""]);
        feed(&mut t, "\x1b[1;4HX");
        assert_eq!(screen(&t)[0], "ab X");
    }

    #[test]
    fn combining_is_composed() {
        let mut t = term(10, 1);
        feed(&mut t, "か\u{3099}x\u{0301}\u{0302}");
        assert_eq!(screen(&t)[0], "がx\u{0301}\u{0302}");
        assert_eq!(t.cursor().1, 3);
    }

    #[test]
    fn scrollback_roundtrip() {
        let mut t = term(12, 2);
        feed(&mut t, "\x1b[1;31mred\x1b[0m 日\x1b[48;2;1;2;3m z\x1b[m\r\n2\r\n3\r\n4");
        let mut v = Vec::new();
        t.line_cells(0, &mut v);
        assert_eq!(line(&t, 0), "red 日 z");
        assert_eq!(v[0].fg, BOLD | INDEXED | 1);
        assert_eq!(v[4].ch & CP_MASK, '日' as u32);
        assert!(v[4].ch & WIDE != 0 && v[5].ch & SPACER != 0);
        assert_eq!(v[7].bg, RGB | 0x010203);
        assert_eq!(v[8], Cell::default());
        assert_eq!(screen(&t), ["3", "4"]);
    }

    #[test]
    fn reflow_roundtrip() {
        let mut t = term(10, 4);
        feed(&mut t, "one\r\n0123456789abcdefghij日本\r\n$ ");
        t.resize(7, 4);
        let mut all: Vec<_> = (t.first_line()..=t.last_line()).map(|l| line(&t, l)).collect();
        all.retain(|s| !s.is_empty());
        assert_eq!(all, ["one", "0123456", "789abcd", "efghij", "日本", "$"]);
        assert_eq!(line(&t, t.screen_line() + t.cursor().0 as u64), "$");
        t.resize(10, 4);
        let mut all: Vec<_> = (t.first_line()..=t.last_line()).map(|l| line(&t, l)).collect();
        all.retain(|s| !s.is_empty());
        assert_eq!(all, ["one", "0123456789", "abcdefghij", "日本", "$"]);
        assert_eq!(t.cursor().1, 2);
    }

    #[test]
    fn resize_keeps_cleared_screen() {
        let mut t = term(10, 4);
        feed(&mut t, "1\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[H\x1b[2J$ ");
        t.resize(8, 4);
        assert_eq!(screen(&t), ["$", "", "", ""]);
        t.resize(8, 2);
        assert_eq!(screen(&t)[0], "$");
    }

    #[test]
    fn alt_screen_restores() {
        let mut t = term(10, 3);
        feed(&mut t, "hi\x1b[?1049h\x1b[2J\x1b[Hvim\r\n\r\n\r\n\r\n");
        t.resize(12, 5);
        feed(&mut t, "\x1b[?1049l!");
        assert_eq!(screen(&t)[0], "hi!");
        assert_eq!(t.sb.len(), 0);
    }

    #[test]
    fn scroll_region_and_edit() {
        let mut t = term(6, 4);
        feed(&mut t, "a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[3;1H\n\x1b[r\x1b[1;1H\x1b[2@Z");
        assert_eq!(screen(&t), ["Z a", "c", "", "d"]);
        feed(&mut t, "\x1b[H\x1b[M");
        assert_eq!(screen(&t), ["c", "", "d", ""]);
        assert_eq!(t.sb.len(), 0);
    }

    #[test]
    fn selection_joins_wrapped() {
        let mut t = term(4, 4);
        feed(&mut t, "abcdef\r\nxy");
        t.sel = Some(Sel { a: (0, 1), b: (2, 0), kind: SelKind::Char });
        assert_eq!(t.sel_text().unwrap(), "bcdef\nx");
        t.sel = Some(Sel { a: (0, 0), b: (2, 1), kind: SelKind::Block });
        assert_eq!(t.sel_text().unwrap(), "ab\nef\nxy");
    }

    #[test]
    fn replies() {
        let mut t = term(10, 3);
        feed(&mut t, "\x1b[2;3H\x1b[6n\x1b]11;?\x07\x1b[?2026$p\x1b[>1u\x1b[?u");
        assert_eq!(
            String::from_utf8(std::mem::take(&mut t.out)).unwrap(),
            "\x1b[2;3R\x1b]11;rgb:2424/2424/2424\x07\x1b[?2026;2$y\x1b[?1u"
        );
        feed(&mut t, "\x1b]52;c;44GC\x07");
        assert!(matches!(&t.events[..], [Event::ClipboardSet(d)] if d == "あ".as_bytes()));
    }

    #[test]
    fn urls() {
        let mut t = term(16, 4);
        feed(&mut t, "see (https://ex.org/a_(b)?q=1).");
        assert_eq!(t.url_at(1, 2).as_deref(), Some("https://ex.org/a_(b)?q=1"));
        assert_eq!(t.url_at(0, 1), None);
    }

    #[test]
    fn run_lengths() {
        assert_eq!([0, 15, 16, 17, 40].map(|n| run_len(&vec![1; n], |i| *i == 1)), [0, 15, 16, 17, 40]);
        assert_eq!(run_len(&[1, 1, 0, 1], |i| *i == 1), 2);
    }

    #[test]
    fn hyperlinks() {
        let mut t = term(12, 4);
        t.link_limit = 300;
        feed(&mut t, "\x1b]8;;https://a.b/;x\x1b\\on\x1b[1me\x1b[0m!\x1b]8;;\x1b\\ two\r\nhttps://c.d/efgh.\r\n");
        assert_eq!(t.url_at(0, 3).as_deref(), Some("https://a.b/;x"));
        assert_eq!(t.url_at(0, 5), None);
        let u = t.visible_urls();
        assert_eq!(u, [(0, 0, "https://a.b/;x".into()), (1, 0, "https://c.d/efgh".into())]);
        feed(&mut t, "\n\n\n\n");
        assert_eq!(t.hyperlink_at(0, 0), Some("https://a.b/;x"));
        // Links that are gone from the buffer are dropped, others survive.
        for i in 0..50 {
            feed(&mut t, &format!("\r\x1b]8;;x:{i}\x07z"));
        }
        assert_eq!(t.links.len(), t.link_ids.len());
        assert_eq!(t.hyperlink_at(0, 0), Some("https://a.b/;x"));
        assert_eq!(t.hyperlink_at(t.last_line(), 0), Some("x:49"));
    }

    /// Output must not be able to use up the memory.
    #[test]
    fn hostile_output_is_bounded() {
        let mut t = term(80, 24);
        let mut p = vte::Parser::new();
        t.feed(&mut p, b"\x1b]52;c;");
        let junk = vec![b'A'; 1 << 20];
        (0..20).for_each(|_| t.feed(&mut p, &junk));
        assert!(t.skip && t.events.is_empty());
        t.feed(&mut p, b"AAA\x1b\\ok");
        assert!(!t.skip && t.cursor() == (0, 2));
        t.feed(&mut p, b"\x1b]2;title\x07");
        assert_eq!(t.title, "title");
        // More links in the scrollback than there is room for.
        let long = "x".repeat(4000);
        for i in 0..12_000 {
            t.feed(&mut p, format!("\x1b]8;;http://{i}/{long}\x07z").as_bytes());
        }
        assert!(t.link_ids.keys().map(|k| 2 * k.len()).sum::<usize>() <= 2 * LINK_MAX + 10_000);
    }

    #[test]
    fn prompts() {
        let mut t = term(10, 3);
        feed(&mut t, "\x1b]133;A\x07$ one two three\r\n1\r\n2\r\n\x1b]133;A\x07$ \r\n3\r\n4\r\n\x1b]133;A\x07$ ");
        let all = |t: &Term| {
            let (mut v, mut l) = (Vec::new(), t.last_line() + 1);
            while let Some(p) = t.prompt_near(l, false) {
                v.push(line(t, p));
                l = p;
            }
            v
        };
        assert_eq!(all(&t), ["$", "$", "$ one two"]);
        t.resize(5, 3);
        assert_eq!(all(&t), ["$", "$", "$ one"]);
        t.resize(20, 3);
        assert_eq!(all(&t), ["$", "$", "$ one two three"]);
        assert_eq!(t.prompt_near(0, true), Some(3));
    }

    #[test]
    fn images() {
        // 3 columns by 2 rows with 8x16 cells.
        let img = "\x1bP7;1q\"1;1;20;20#1;2;100;0;0!20~-!20~-!20~-!20B\x1b\\";
        let mut t = term(10, 4);
        feed(&mut t, &format!("ab{img}X\r\n\n\n\n"));
        let mut v = Vec::new();
        t.line_cells(0, &mut v);
        assert_eq!(v[2..5].iter().map(|c| c.bg).collect::<Vec<_>>(), [0, 1, 2]);
        assert!(v[2].is_image() && !v[5].is_image());
        assert_eq!(line(&t, 0), "ab");
        assert_eq!(line(&t, 1), "  X");
        // Narrowing keeps the part in the scrollback that does not fit.
        t.resize(4, 4);
        t.resize(10, 4);
        t.line_cells(0, &mut v);
        assert!(v[4].is_image());
        t.collect_images();
        assert_eq!(t.images.len(), 1);
        feed(&mut t, "\x1b[3J\x1b[2J\x1b[H");
        t.collect_images();
        assert!(t.images.is_empty());
        // Replacing an image over and over must not pile up memory.
        let big = "\x1bPq\"1;1;1000;1000#1!1000~\x1b\\";
        feed(&mut t, "\x1b[?1049h");
        for _ in 0..60 {
            feed(&mut t, &format!("\x1b[H{big}"));
        }
        assert!(t.images.len() < 20);
    }

    /// cargo test --profile quick bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_feed() {
        let line = |i: usize| format!("\x1b[3{}m{i:06}\x1b[0m src/file.rs: {}\r\n", i % 8, "lorem ipsum dolor sit amet ".repeat(i % 4));
        for (name, text) in [
            ("mixed", (0..100_000).map(line).collect::<String>()),
            ("ascii", "x".repeat(6_000_000)),
            ("newlines", "\r\n".repeat(500_000)),
            ("cjk", "日本語の文章".repeat(100_000)),
        ] {
            let mut t = term(91, 20);
            t.sb_limit = 50_000;
            let mut p = vte::Parser::new();
            let start = Instant::now();
            text.as_bytes().chunks(4096).for_each(|c| t.feed(&mut p, c));
            let ns = start.elapsed().as_nanos() as f64;
            println!("{name}: {:.1} ns/byte, {:.0} MB/s", ns / text.len() as f64, text.len() as f64 * 1000.0 / ns);
        }
    }

    /// Random bytes and resizes must never panic or break grid invariants.
    #[test]
    fn fuzz() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        const FINALS: &[u8] = b"ABCDEFGHIJKLMPSTXZ@`abcdefghlmnqrstu";
        let mut t = term(20, 8);
        t.sb_limit = 50;
        // The reference takes every byte through the parser, one at a time.
        let mut slow = term(20, 8);
        slow.sb_limit = 50;
        let (mut p, mut sp) = (vte::Parser::new(), vte::Parser::new());
        for _ in 0..60_000 {
            let s = match rnd() % 16 {
                15 => String::from_utf8_lossy(&(0..rnd() % 12).map(|_| (rnd() >> 8) as u8 & [0x7f, 0x1f, 0xff][rnd() % 3]).collect::<Vec<_>>()).into_owned(),
                14 => format!("\x1b[{};{}8;{};{};{};3m", ["", "0", "1;7", "4:3"][rnd() % 4], 3 + rnd() % 3, 2 + 3 * (rnd() % 2), rnd() % 300, rnd() % 70000),
                13 => ["\x1b]8;;http://a\x1b\\", "\x1b]8;id=x;b:c;d\x07", "\x1b]8;;\x07", "\x1b]133;A\x07"][rnd() % 4].to_string(),
                12 => format!("\x1bP{};1q\"1;1#1!{}~-!9~\x1b\\", rnd() % 9, rnd() % 200),
                0..=3 => ["日本", "a", "xyz abcdefghijklmnop", "\u{3099}", "👍", "é", "\u{301}", "\u{7f}\u{85}"][rnd() % 8].to_string(),
                4 => ["\r\n", "\n", "\t", "\x08", "\r"][rnd() % 5].to_string(),
                5 => ["\x1b[?1049h", "\x1b[?1049l", "\x1b[4h", "\x1b[4l", "\x1b[?6h", "\x1b[?6l", "\x1b[?7l", "\x1b[?7h", "\x1bM", "\x1bc", "\x1b7", "\x1b8"][rnd() % 12].to_string(),
                _ => {
                    let f = FINALS[rnd() % FINALS.len()] as char;
                    format!("\x1b[{};{}{f}", rnd() % 24, rnd() % 24)
                }
            };
            let cut = rnd() % (s.len() + 1);
            t.feed(&mut p, &s.as_bytes()[..cut]);
            t.feed(&mut p, &s.as_bytes()[cut..]);
            for b in s.as_bytes() {
                slow.ground = false;
                sp.advance(&mut slow, &[*b]);
            }
            if rnd() % 40 == 0 {
                let (c, r) = (2 + rnd() % 30, 1 + rnd() % 12);
                t.resize(c, r);
                slow.resize(c, r);
            }
            assert_eq!((t.cursor(), &t.sb, t.evicted), (slow.cursor(), &slow.sb, slow.evicted), "{s:?}");
            for (a, b) in t.grid.rows.iter().zip(&slow.grid.rows) {
                assert!(a.cells == b.cells && a.flags() == b.flags(), "{s:?}");
                assert!(a.cells[a.occ..].iter().all(|c| *c == Cell::default()));
            }
            let c = t.cursor();
            assert!(c.0 < t.rows && t.grid.rows.len() == t.rows && t.top <= t.bot && t.bot < t.rows);
            for r in &t.grid.rows {
                assert_eq!(r.cells.len(), t.cols);
                for (i, c) in r.cells.iter().enumerate() {
                    if c.ch & WIDE != 0 {
                        assert!(r.cells[i + 1].ch & SPACER != 0);
                    }
                    if c.ch & SPACER != 0 {
                        assert!(r.cells[i - 1].ch & WIDE != 0);
                    }
                }
            }
        }
    }
}
