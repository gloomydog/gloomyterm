//! Sixel decoding and compact image storage.

use std::collections::HashMap;

const MAX_SIDE: usize = 8192;
const MAX_AREA: usize = 24 << 20;
const REGISTERS: usize = 1024;
pub const MAX_COLORS: usize = REGISTERS;

/// Pixels are 0 where transparent, otherwise opaque ARGB.
enum Pixels {
    /// Up to 255 colours: one byte per pixel, entry 0 is transparent.
    Indexed(Box<[u32]>, Box<[u8]>),
    Full(Box<[u32]>),
}

pub struct Image {
    pub w: usize,
    pub h: usize,
    /// Height including blank bands at the end; decides where the cursor goes.
    pub extent: usize,
    /// Cell size when the image was placed.
    pub cell: (usize, usize),
    px: Pixels,
}

impl Image {
    fn new(w: usize, h: usize, extent: usize, cell: (usize, usize), px: Vec<u32>) -> Image {
        let (mut pal, mut ids, mut last) = (vec![0u32], HashMap::from([(0u32, 0u8)]), (0u32, 0u8));
        let mut out = Vec::with_capacity(px.len());
        for &p in &px {
            if p != last.0 {
                let id = match ids.get(&p) {
                    Some(i) => *i,
                    None if pal.len() < 256 => {
                        pal.push(p);
                        ids.insert(p, (pal.len() - 1) as u8);
                        (pal.len() - 1) as u8
                    }
                    None => return Image { w, h, extent, cell, px: Pixels::Full(px.into()) },
                };
                last = (p, id);
            }
            out.push(last.1);
        }
        Image { w, h, extent, cell, px: Pixels::Indexed(pal.into(), out.into()) }
    }

    /// Memory used, with an allowance for bookkeeping that matters for tiny images.
    pub fn bytes(&self) -> usize {
        256 + match &self.px {
            Pixels::Indexed(p, d) => p.len() * 4 + d.len(),
            Pixels::Full(d) => d.len() * 4,
        }
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize) -> u32 {
        if x >= self.w || y >= self.h {
            return 0;
        }
        match &self.px {
            Pixels::Indexed(p, d) => p[d[y * self.w + x] as usize],
            Pixels::Full(d) => d[y * self.w + x],
        }
    }
}

pub struct Decoder {
    regs: Vec<u32>,
    color: u32,
    x: usize,
    y: usize,
    /// Used size; `stride` may be larger than `w`.
    w: usize,
    h: usize,
    stride: usize,
    px: Vec<u32>,
    /// Height of one sixel dot in pixels.
    aspect: usize,
    repeat: usize,
    cmd: u8,
    args: Vec<usize>,
}

impl Decoder {
    pub fn new(p1: u16) -> Decoder {
        // VT340 defaults.
        const BASE: [u32; 16] = [
            0x000000, 0x3333cc, 0xcc2121, 0x33cc33, 0xcc33cc, 0x33cccc, 0xcccc33, 0x878787, 0x424242, 0x545499,
            0x994242, 0x549954, 0x995499, 0x549999, 0x999954, 0xcccccc,
        ];
        let mut regs = vec![0xff000000; REGISTERS];
        regs.iter_mut().zip(BASE).for_each(|(r, c)| *r |= c);
        let aspect = match p1 {
            2 => 5,
            3 | 4 => 3,
            7..=9 => 1,
            _ => 2,
        };
        Decoder {
            color: regs[0],
            regs,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            stride: 0,
            px: Vec::new(),
            aspect,
            repeat: 1,
            cmd: 0,
            args: Vec::new(),
        }
    }

    pub fn put(&mut self, b: u8) {
        match b {
            b'0'..=b'9' if self.cmd != 0 => {
                let a = self.args.last_mut().unwrap();
                *a = (*a * 10 + (b - b'0') as usize).min(65535);
                return;
            }
            b';' if self.cmd != 0 => {
                if self.args.len() < 8 {
                    self.args.push(0);
                }
                return;
            }
            b'\r' | b'\n' => return,
            _ => self.finish_command(),
        }
        match b {
            b'"' | b'#' | b'!' => {
                self.cmd = b;
                self.args.clear();
                self.args.push(0);
            }
            b'$' => self.x = 0,
            b'-' => {
                self.x = 0;
                self.y = (self.y + 6 * self.aspect).min(MAX_SIDE);
            }
            b'?'..=b'~' => {
                let n = std::mem::replace(&mut self.repeat, 1);
                self.dots(b - b'?', n);
            }
            _ => {}
        }
    }

    fn finish_command(&mut self) {
        let arg = |i: usize| self.args.get(i).copied().unwrap_or(0);
        match std::mem::take(&mut self.cmd) {
            b'!' => self.repeat = arg(0).max(1),
            b'"' => {
                if arg(0) > 0 && arg(1) > 0 {
                    self.aspect = arg(0).div_ceil(arg(1)).min(10);
                }
                let (w, h) = (arg(2).min(MAX_SIDE), arg(3).min(MAX_SIDE));
                if self.px.is_empty() && w > 0 && h > 0 {
                    self.grow(w, h);
                }
            }
            b'#' => {
                let r = arg(0).min(REGISTERS - 1);
                let pct = |v: usize| (v.min(100) * 255 + 50) as u32 / 100;
                match arg(1) {
                    1 => self.regs[r] = hls(arg(2), arg(3), arg(4)),
                    2 => self.regs[r] = 0xff000000 | pct(arg(2)) << 16 | pct(arg(3)) << 8 | pct(arg(4)),
                    _ => {}
                }
                self.color = self.regs[r];
            }
            _ => {}
        }
    }

    /// Make sure the image is at least this large. False when it hit the size limit.
    fn grow(&mut self, w: usize, h: usize) -> bool {
        if w > self.stride {
            let stride = if self.stride == 0 { w } else { w.max(self.stride * 2).min(MAX_SIDE) };
            if stride * self.h.max(h) > MAX_AREA {
                return false;
            }
            let mut px = vec![0; stride * self.h];
            if self.stride > 0 {
                for (new, old) in px.chunks_exact_mut(stride).zip(self.px.chunks_exact(self.stride)) {
                    new[..self.stride].copy_from_slice(old);
                }
            }
            (self.px, self.stride) = (px, stride);
        }
        if h > self.h {
            if self.stride * h > MAX_AREA {
                return false;
            }
            self.px.resize(self.stride * h, 0);
            self.h = h;
        }
        self.w = self.w.max(w);
        true
    }

    fn dots(&mut self, bits: u8, n: usize) {
        let end = (self.x + n).min(MAX_SIDE);
        let start = std::mem::replace(&mut self.x, end);
        if bits == 0 || start >= end {
            // Blank dots only widen the image; they need no storage of their own.
            return;
        }
        let rows = 8 - bits.leading_zeros() as usize;
        if self.y >= MAX_SIDE || !self.grow(end, (self.y + rows * self.aspect).min(MAX_SIDE)) {
            return;
        }
        for bit in (0..rows).filter(|b| bits >> b & 1 != 0) {
            for y in (self.y + bit * self.aspect..self.y + (bit + 1) * self.aspect).take_while(|y| *y < self.h) {
                self.px[y * self.stride + start..y * self.stride + end].fill(self.color);
            }
        }
    }

    pub fn finish(mut self, cell: (usize, usize)) -> Option<Image> {
        if self.w == 0 || self.h == 0 {
            return None;
        }
        if self.stride > self.w {
            for y in 1..self.h {
                self.px.copy_within(y * self.stride..y * self.stride + self.w, y * self.w);
            }
            self.px.truncate(self.w * self.h);
        }
        Some(Image::new(self.w, self.h, self.h.max(self.y), cell, self.px))
    }
}

/// DEC hue has blue at 0 degrees, red at 120 and green at 240.
fn hls(h: usize, l: usize, s: usize) -> u32 {
    let (h, l, s) = (((h + 240) % 360) as f32 / 60.0, l.min(100) as f32 / 100.0, s.min(100) as f32 / 100.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let v = |f: f32| ((f + l - c / 2.0) * 255.0).round().clamp(0.0, 255.0) as u32;
    0xff000000 | v(r) << 16 | v(g) << 8 | v(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(s: &str) -> Option<Image> {
        let mut d = Decoder::new(0);
        s.bytes().for_each(|b| d.put(b));
        d.finish((8, 16))
    }

    #[test]
    fn decodes() {
        let i = decode("\"1;1;4;7#1;2;100;0;0#2;2;0;0;100#1!3~$#2??@-#2!4@").unwrap();
        assert_eq!((i.w, i.h), (4, 7));
        assert_eq!((i.get(0, 0), i.get(2, 0), i.get(2, 1), i.get(3, 0)), (0xffff0000, 0xff0000ff, 0xffff0000, 0));
        assert_eq!((i.get(3, 6), i.get(9, 9)), (0xff0000ff, 0));
        assert_eq!(i.bytes(), 256 + 28 + 12);
        assert_eq!((i.extent, decode("\"1;1#1~---").unwrap().extent), (7, 18));
        // Without raster attributes dots are two pixels high and the image grows as needed.
        let i = decode("#1;1;120;50;100@#0!9~").unwrap();
        assert_eq!((i.w, i.h, i.get(0, 1), i.get(9, 11)), (10, 12, 0xffff0000, 0xff000000));
        assert!(decode("").is_none() && decode("#1???-").is_none());
    }

    #[test]
    fn many_colors_and_limits() {
        let s: String = (0..400).map(|i| format!("#1;2;{};{};0~", i % 101, i / 101)).collect();
        assert_eq!(decode(&format!("\"1;1{s}")).unwrap().bytes(), 256 + 400 * 6 * 4);
        let i = decode(&format!("\"1;1;65535;65535{}", "!65535~-".repeat(3000))).unwrap();
        assert!(i.w <= MAX_SIDE && i.w * i.h <= MAX_AREA);
    }
}
