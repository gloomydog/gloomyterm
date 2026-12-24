//! Software rendering into an ARGB8888 (premultiplied) pixel buffer.

use crate::font::{Fonts, Glyph};
use crate::layout::Rect;
use crate::sixel::Image;
use std::collections::HashMap;
use crate::term::*;

pub struct Canvas<'a> {
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
}

/// Per column highlight.
#[derive(Clone, Copy, PartialEq)]
pub enum Hl {
    None,
    Select,
    Match,
    Cursor,
}

pub struct RowCtx<'a> {
    pub pal: &'a Palette,
    pub ucolors: &'a [u32],
    pub graphemes: &'a dyn Fn(u32) -> &'a str,
    pub images: &'a HashMap<u32, Image>,
    pub alpha: u8,
    pub reverse: bool,
    pub accent: u32,
}

#[inline]
fn mul(c: u32, a: u32) -> u32 {
    let rb = (c & 0xff00ff) * a + 0x800080;
    let ag = (c >> 8 & 0xff00ff) * a + 0x800080;
    ((rb + (rb >> 8 & 0xff00ff)) >> 8 & 0xff00ff) | ((ag + (ag >> 8 & 0xff00ff)) & 0xff00ff00)
}

pub fn premul(rgb: u32, a: u8) -> u32 {
    mul(rgb & 0xffffff | 0xff000000, a as u32)
}

impl Canvas<'_> {
    pub fn fill(&mut self, r: Rect, c: u32) {
        let (x0, x1) = (r.x.clamp(0, self.w), (r.x + r.w).clamp(0, self.w));
        if x0 >= x1 {
            return;
        }
        for y in r.y.max(0)..(r.y + r.h).min(self.h) {
            let o = (y * self.w) as usize;
            self.px[o + x0 as usize..o + x1 as usize].fill(c);
        }
    }

    /// Move the contents of `r` vertically so that they end up at `y`.
    pub fn shift(&mut self, r: Rect, y: i32) {
        let (x0, x1) = (r.x.clamp(0, self.w), (r.x + r.w).clamp(0, self.w));
        let mut line = |i: i32| {
            let (from, to) = (((r.y + i) * self.w) as usize, ((y + i) * self.w) as usize);
            self.px.copy_within(from + x0 as usize..from + x1 as usize, to + x0 as usize);
        };
        if y < r.y {
            (0..r.h).for_each(&mut line);
        } else {
            (0..r.h).rev().for_each(&mut line);
        }
    }

    fn glyph(&mut self, g: &Glyph, x: i32, y: i32, clip: Rect, fg: u32) {
        let (gx, gy) = (x + g.left, y + g.top);
        let (x0, x1) = (gx.max(clip.x).max(0), (gx + g.w as i32).min(clip.x + clip.w).min(self.w));
        let (y0, y1) = (gy.max(clip.y).max(0), (gy + g.h as i32).min(clip.y + clip.h).min(self.h));
        if x0 >= x1 {
            return;
        }
        for py in y0..y1 {
            let o = (py * self.w) as usize;
            let dst = &mut self.px[o + x0 as usize..o + x1 as usize];
            let s = (py - gy) as usize * g.w + (x0 - gx) as usize;
            if g.color {
                for (d, p) in dst.iter_mut().zip(g.data[s * 4..].chunks_exact(4)) {
                    *d = u32::from_le_bytes([p[0], p[1], p[2], p[3]]) + mul(*d, 255 - p[3] as u32);
                }
            } else {
                for (d, &a) in dst.iter_mut().zip(&g.data[s..]) {
                    match a {
                        0 => {}
                        255 => *d = fg,
                        a => *d = mul(fg, a as u32) + mul(*d, 255 - a as u32),
                    }
                }
            }
        }
    }

    /// Draw one row of cells; `clip` is the row's area.
    pub fn row(&mut self, f: &mut Fonts, cx: &RowCtx, clip: Rect, cells: &[Cell], hl: &[Hl], scratch: &mut Vec<(u32, u32)>) {
        let (cw, ch) = (f.cell_w as i32, f.cell_h as i32);
        let (dfg, dbg) = if cx.reverse { (cx.pal.bg, cx.pal.fg) } else { (cx.pal.fg, cx.pal.bg) };
        let color = |c: u32, default: u32| match c & KIND {
            INDEXED => cx.pal.colors[(c & 255) as usize],
            RGB => c & 0xffffff,
            _ => default,
        };
        let opaque = |c: u32| c | 0xff000000;
        let default_bg = premul(dbg, if cx.reverse { 255 } else { cx.alpha });

        scratch.clear();
        scratch.extend(cells.iter().zip(hl).map(|(c, h)| {
            let c = if c.is_image() { &Cell::default() } else { c };
            let (mut fg, mut bg) = (color(c.fg, dfg), color(c.bg, dbg));
            let mut plain = c.bg & KIND == 0;
            if c.fg & DIM != 0 {
                fg = (fg >> 1 & 0x7f7f7f) + (fg >> 3 & 0x1f1f1f);
            }
            if c.fg & REVERSE != 0 {
                std::mem::swap(&mut fg, &mut bg);
                plain = false;
            }
            match h {
                Hl::None => {}
                Hl::Select => {
                    std::mem::swap(&mut fg, &mut bg);
                    plain = false;
                }
                Hl::Match => {
                    (fg, bg) = (dbg, cx.accent);
                    plain = false;
                }
                Hl::Cursor => {
                    (fg, bg) = (bg, cx.pal.cursor.unwrap_or(fg));
                    plain = false;
                }
            }
            (opaque(fg), if plain { default_bg } else { opaque(bg) })
        }));

        let mut i = 0;
        while i < cells.len() {
            let bg = scratch[i].1;
            let n = scratch[i..].iter().take_while(|s| s.1 == bg).count();
            self.fill(Rect { x: clip.x + i as i32 * cw, y: clip.y, w: n as i32 * cw, h: ch }, bg);
            i += n;
        }

        for (i, c) in cells.iter().enumerate() {
            if c.is_image() {
                if let Some(img) = cx.images.get(&c.fg) {
                    self.image(img, c.bg, clip.x + i as i32 * cw, clip, (cw, ch));
                }
                continue;
            }
            let blank = c.ch & (CP_MASK | GRAPHEME) <= 0x20;
            if blank && c.ch & (7 << UL_SHIFT) == 0 && c.fg & STRIKE == 0 || c.fg & HIDDEN != 0 {
                continue;
            }
            let (x, fg) = (clip.x + i as i32 * cw, scratch[i].0);
            if !blank {
                let (b, it, w) = (c.fg & BOLD != 0, c.fg & ITALIC != 0, c.ch & WIDE != 0);
                if c.ch & GRAPHEME != 0 {
                    for g in (cx.graphemes)(c.ch).chars() {
                        let mark = unicode_width::UnicodeWidthChar::width(g) == Some(0);
                        let g = f.glyph(g, b, it, w);
                        // Marks with no advance are designed to sit on the previous glyph.
                        let dx = if mark && g.left < 0 { cw * if w { 2 } else { 1 } } else { 0 };
                        self.glyph(g, x + dx, clip.y, clip, fg);
                    }
                } else if let Some(g) = char::from_u32(c.ch & CP_MASK) {
                    self.glyph(f.glyph(g, b, it, w), x, clip.y, clip, fg);
                }
            }
            let t = f.line as i32;
            let style = c.ch >> UL_SHIFT & 7;
            if style != 0 {
                let uc = match (c.ch >> UC_SHIFT) as usize {
                    0 => fg,
                    n => opaque(color(cx.ucolors[n], dfg)),
                };
                self.underline(style, x, clip.y + f.underline, cw, t, clip, uc);
            }
            if c.fg & STRIKE != 0 {
                self.fill(Rect { x, y: clip.y + f.strike, w: cw, h: t }, fg);
            }
        }
    }

    /// Draw the part of an image that belongs to one cell, scaled to the current cell size.
    fn image(&mut self, img: &Image, pos: u32, x: i32, clip: Rect, (cw, ch): (i32, i32)) {
        let (iw, ih) = img.cell;
        let (ox, oy) = ((pos & 0xffff) as usize * iw, (pos >> 16) as usize * ih);
        let (w, h) = (cw.min(clip.x + clip.w - x).min(self.w - x), ch.min(clip.h).min(self.h - clip.y));
        for py in 0..h.max(0) {
            let o = ((clip.y + py) * self.w + x) as usize;
            let sy = oy + py as usize * ih / ch as usize;
            for px in 0..w.max(0) as usize {
                let p = img.get(ox + px * iw / cw as usize, sy);
                if p != 0 {
                    self.px[o + px] = p;
                }
            }
        }
    }

    fn underline(&mut self, style: u32, x: i32, y: i32, cw: i32, t: i32, clip: Rect, c: u32) {
        let bottom = clip.y + clip.h;
        let line = |y: i32| Rect { x, y: y.min(bottom - t), w: cw, h: t };
        match style {
            2 => {
                let y = y.min(bottom - 3 * t);
                self.fill(line(y), c);
                self.fill(line(y + 2 * t), c);
            }
            3 => {
                let amp = (cw / 6).max(1) as f32;
                let mid = (y as f32).min(bottom as f32 - amp - t as f32);
                for i in 0..cw {
                    let a = (i as f32 + 0.5) / cw as f32 * std::f32::consts::TAU;
                    let yy = (mid + a.sin() * amp).round() as i32;
                    self.fill(Rect { x: x + i, y: yy, w: 1, h: t + 1 }, c);
                }
            }
            4 | 5 => {
                let n = if style == 4 { (cw / (2 * t)).max(1) } else { 2 };
                for i in 0..n {
                    let (a, b) = (cw * i / n, cw * (i + 1) / n);
                    self.fill(Rect { x: x + a, w: ((b - a) / 2).max(1), ..line(y) }, c);
                }
            }
            _ => self.fill(line(y), c),
        }
    }

    pub fn outline(&mut self, r: Rect, t: i32, c: u32) {
        self.fill(Rect { h: t, ..r }, c);
        self.fill(Rect { y: r.y + r.h - t, h: t, ..r }, c);
        self.fill(Rect { w: t, ..r }, c);
        self.fill(Rect { x: r.x + r.w - t, w: t, ..r }, c);
    }
}
