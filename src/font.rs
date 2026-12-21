//! Font matching (fontconfig), rasterisation (FreeType) and the glyph cache.

use crate::boxdraw;
use freetype_sys::*;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::ptr::null_mut;

#[link(name = "fontconfig")]
unsafe extern "C" {
    fn FcNameParse(name: *const c_char) -> *mut c_void;
    fn FcConfigSubstitute(cfg: *mut c_void, p: *mut c_void, kind: c_int) -> c_int;
    fn FcDefaultSubstitute(p: *mut c_void);
    fn FcFontMatch(cfg: *mut c_void, p: *mut c_void, result: *mut c_int) -> *mut c_void;
    fn FcPatternDestroy(p: *mut c_void);
    fn FcPatternDuplicate(p: *mut c_void) -> *mut c_void;
    fn FcPatternDel(p: *mut c_void, obj: *const c_char) -> c_int;
    fn FcPatternAddInteger(p: *mut c_void, obj: *const c_char, v: c_int) -> c_int;
    fn FcPatternAddDouble(p: *mut c_void, obj: *const c_char, v: c_double) -> c_int;
    fn FcPatternAddString(p: *mut c_void, obj: *const c_char, v: *const c_char) -> c_int;
    fn FcPatternAddCharSet(p: *mut c_void, obj: *const c_char, v: *mut c_void) -> c_int;
    fn FcPatternGetInteger(p: *mut c_void, obj: *const c_char, n: c_int, v: *mut c_int) -> c_int;
    fn FcPatternGetDouble(p: *mut c_void, obj: *const c_char, n: c_int, v: *mut c_double) -> c_int;
    fn FcPatternGetString(p: *mut c_void, obj: *const c_char, n: c_int, v: *mut *mut c_char) -> c_int;
    fn FcCharSetCreate() -> *mut c_void;
    fn FcCharSetAddChar(cs: *mut c_void, c: u32) -> c_int;
    fn FcCharSetDestroy(cs: *mut c_void);
}

/// A rasterised glyph: 8 bit coverage, or premultiplied BGRA when `color` is set.
#[derive(Default)]
pub struct Glyph {
    pub left: i32,
    /// Distance from the top of the cell.
    pub top: i32,
    pub w: usize,
    pub h: usize,
    pub color: bool,
    pub data: Box<[u8]>,
}

struct Face {
    ft: FT_Face,
    key: (CString, c_int),
    color: bool,
    /// Styles that must be synthesised for this face.
    embolden: bool,
    slant: bool,
    /// Scale factor for bitmap fonts without a matching strike.
    scale: f32,
}

pub struct Fonts {
    lib: FT_Library,
    pattern: CString,
    prefer: CString,
    pt: f64,
    px: f64,
    /// Regular, bold, italic, bold italic.
    primary: [Option<usize>; 4],
    fallback: [Vec<usize>; 4],
    faces: Vec<Face>,
    cache: HashMap<u64, Glyph>,
    pub cell_w: usize,
    pub cell_h: usize,
    pub ascent: i32,
    pub line: usize,
    pub underline: i32,
    pub strike: i32,
}

const BOLD: usize = 1;
const ITALIC: usize = 2;

impl Fonts {
    pub fn new(pattern: &str, prefer: &str, scale: f64, adjust: f64) -> Result<Fonts, String> {
        let mut lib = null_mut();
        if unsafe { FT_Init_FreeType(&mut lib) } != 0 {
            return Err("cannot initialise FreeType".into());
        }
        let mut f = Fonts {
            lib,
            pattern: CString::new(pattern).map_err(|e| e.to_string())?,
            prefer: CString::new(prefer).map_err(|e| e.to_string())?,
            pt: 12.0,
            px: 16.0,
            primary: [None; 4],
            fallback: Default::default(),
            faces: Vec::new(),
            cache: HashMap::new(),
            cell_w: 8,
            cell_h: 16,
            ascent: 12,
            line: 1,
            underline: 14,
            strike: 8,
        };
        unsafe {
            let p = FcNameParse(f.pattern.as_ptr());
            if p.is_null() {
                return Err(format!("invalid font pattern: {pattern}"));
            }
            let mut v = 0.0;
            if FcPatternGetDouble(p, c"size".as_ptr(), 0, &mut v) == 0 && v > 0.0 {
                f.pt = v;
            } else if FcPatternGetDouble(p, c"pixelsize".as_ptr(), 0, &mut v) == 0 && v > 0.0 {
                f.pt = v * 0.75;
            }
            FcPatternDestroy(p);
        }
        f.set_size(scale, adjust)?;
        Ok(f)
    }

    /// `adjust` is the zoom in points on top of the configured size.
    pub fn set_size(&mut self, scale: f64, adjust: f64) -> Result<(), String> {
        self.px = (self.pt + adjust).max(4.0) * 96.0 / 72.0 * scale;
        self.drop_faces();
        let i = self.style_face(0).ok_or("no usable font found")?;
        unsafe {
            let ft = self.faces[i].ft;
            let m = (*(*ft).size).metrics;
            let mut adv = m.max_advance;
            if FT_Load_Char(ft, 'M' as FT_ULong, FT_LOAD_TARGET_LIGHT) == 0 {
                adv = (*(*ft).glyph).advance.x;
            }
            self.cell_w = ((adv as f64 / 64.0).round() as usize).max(2);
            self.ascent = (m.ascender as f64 / 64.0).ceil() as i32;
            let descent = (-m.descender as f64 / 64.0).ceil() as i32;
            self.cell_h = ((self.ascent + descent) as usize).max((m.height as f64 / 64.0).round() as usize).max(4);
            let em = self.px / (*ft).units_per_EM.max(1) as f64;
            self.line = (((*ft).underline_thickness as f64 * em).round() as usize).max(1);
            let pos = self.ascent - ((*ft).underline_position as f64 * em).round() as i32 - self.line as i32 / 2;
            self.underline = pos.clamp(self.ascent + 1, (self.cell_h - self.line) as i32);
            self.strike = self.ascent - (self.ascent as f64 * 0.32) as i32;
        }
        Ok(())
    }

    fn drop_faces(&mut self) {
        for f in self.faces.drain(..) {
            unsafe { FT_Done_Face(f.ft) };
        }
        self.primary = [None; 4];
        self.fallback = Default::default();
        self.cache = HashMap::new();
    }

    /// Ask fontconfig for the best font, optionally one that covers `c`.
    fn lookup(&mut self, style: usize, c: Option<char>) -> Option<usize> {
        unsafe {
            let base = FcNameParse(self.pattern.as_ptr());
            let p = FcPatternDuplicate(base);
            FcPatternDestroy(base);
            FcPatternDel(p, c"size".as_ptr());
            FcPatternDel(p, c"pixelsize".as_ptr());
            FcPatternAddDouble(p, c"pixelsize".as_ptr(), self.px);
            if style & BOLD != 0 {
                FcPatternDel(p, c"weight".as_ptr());
                FcPatternAddInteger(p, c"weight".as_ptr(), 200);
            }
            if style & ITALIC != 0 {
                FcPatternDel(p, c"slant".as_ptr());
                FcPatternAddInteger(p, c"slant".as_ptr(), 100);
            }
            if let Some(c) = c {
                let cs = FcCharSetCreate();
                FcCharSetAddChar(cs, c as u32);
                FcPatternAddCharSet(p, c"charset".as_ptr(), cs);
                FcCharSetDestroy(cs);
                if !self.prefer.is_empty() {
                    FcPatternAddString(p, c"family".as_ptr(), self.prefer.as_ptr());
                }
            }
            FcConfigSubstitute(null_mut(), p, 0);
            FcDefaultSubstitute(p);
            let mut res = 0;
            let m = FcFontMatch(null_mut(), p, &mut res);
            FcPatternDestroy(p);
            if m.is_null() {
                return None;
            }
            let (mut file, mut index) = (null_mut(), 0);
            let ok = FcPatternGetString(m, c"file".as_ptr(), 0, &mut file) == 0;
            FcPatternGetInteger(m, c"index".as_ptr(), 0, &mut index);
            let file = ok.then(|| CStr::from_ptr(file).to_owned());
            FcPatternDestroy(m);
            let key = (file?, index);
            let mut ft = null_mut();
            if FT_New_Face(self.lib, key.0.as_ptr(), index as FT_Long, &mut ft) != 0 {
                return None;
            }
            // User font configurations often rewrite weight and slant in the match, so
            // trust the font file about what still has to be synthesised.
            let flags = (*ft).style_flags;
            let embolden = style & BOLD != 0 && flags & FT_STYLE_FLAG_BOLD as FT_Long == 0;
            let slant = style & ITALIC != 0 && flags & FT_STYLE_FLAG_ITALIC as FT_Long == 0;
            if let Some(i) = self.faces.iter().position(|f| f.key == key && f.embolden == embolden && f.slant == slant) {
                FT_Done_Face(ft);
                return Some(i);
            }
            let mut scale = 1.0;
            if FT_IS_SCALABLE(ft) {
                let size = (self.px * 64.0).round() as FT_F26Dot6;
                FT_Set_Char_Size(ft, 0, size, 72, 72);
            } else {
                // Smallest strike that is large enough, otherwise the largest one.
                let n = (*ft).num_fixed_sizes as usize;
                let sizes = std::slice::from_raw_parts((*ft).available_sizes, n);
                let ppem = |i: &usize| sizes[*i].y_ppem as f64 / 64.0;
                let best = (0..n)
                    .filter(|i| ppem(i) >= self.px)
                    .min_by(|a, b| ppem(a).total_cmp(&ppem(b)))
                    .or_else(|| (0..n).max_by(|a, b| ppem(a).total_cmp(&ppem(b))));
                let Some(best) = best else {
                    FT_Done_Face(ft);
                    return None;
                };
                FT_Select_Size(ft, best as FT_Int);
                scale = (self.px / ppem(&best)) as f32;
            }
            let color = FT_HAS_COLOR(ft);
            self.faces.push(Face { ft, key, color, embolden, slant, scale });
            Some(self.faces.len() - 1)
        }
    }

    fn style_face(&mut self, style: usize) -> Option<usize> {
        if self.primary[style].is_none() {
            self.primary[style] = self.lookup(style, None);
        }
        self.primary[style]
    }

    fn face_for(&mut self, c: char, style: usize) -> Option<(usize, FT_UInt)> {
        let gid = |f: &Face| unsafe { FT_Get_Char_Index(f.ft, c as FT_ULong) };
        let p = self.style_face(style)?;
        let g = gid(&self.faces[p]);
        if g != 0 {
            return Some((p, g));
        }
        // Emoji should come from a colour font and other text should not.
        let emoji = c as u32 >= 0x1f000;
        for &i in &self.fallback[style] {
            let g = gid(&self.faces[i]);
            if g != 0 && self.faces[i].color == emoji {
                return Some((i, g));
            }
        }
        let i = self.lookup(style, Some(c))?;
        let g = gid(&self.faces[i]);
        if g == 0 {
            return None;
        }
        if !self.fallback[style].contains(&i) {
            self.fallback[style].push(i);
        }
        Some((i, g))
    }

    pub fn glyph(&mut self, c: char, bold: bool, italic: bool, wide: bool) -> &Glyph {
        let style = bold as usize * BOLD | italic as usize * ITALIC;
        let key = c as u64 | (style as u64) << 24 | (wide as u64) << 28;
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= 3000 {
                self.cache.clear();
            }
            let g = match boxdraw::draw(c, self.cell_w, self.cell_h) {
                Some(data) => Glyph { w: self.cell_w, h: self.cell_h, data: data.into(), ..Default::default() },
                None => self.raster(c, style, wide).unwrap_or_default(),
            };
            self.cache.insert(key, g);
        }
        &self.cache[&key]
    }

    fn raster(&mut self, c: char, style: usize, wide: bool) -> Option<Glyph> {
        let Some((i, gid)) = self.face_for(c, style) else {
            // Missing glyph: an empty box.
            let (w, h) = (self.cell_w * if wide { 2 } else { 1 }, self.cell_h);
            let mut d = vec![0u8; w * h];
            let (m, t) = (w / 8 + 1, h / 6);
            for y in t..h - t {
                for x in m..w - m {
                    if y == t || y == h - t - 1 || x == m || x == w - m - 1 {
                        d[y * w + x] = 160;
                    }
                }
            }
            return Some(Glyph { w, h, data: d.into(), ..Default::default() });
        };
        let f = &self.faces[i];
        unsafe {
            let flags = FT_LOAD_TARGET_LIGHT | if f.color { FT_LOAD_COLOR } else { 0 };
            if FT_Load_Glyph(f.ft, gid, flags) != 0 {
                return None;
            }
            let slot = (*f.ft).glyph;
            if (*slot).format == FT_GLYPH_FORMAT_OUTLINE {
                if f.slant {
                    let m = FT_Matrix { xx: 0x10000, xy: 0x3600, yx: 0, yy: 0x10000 };
                    FT_Outline_Transform(&(*slot).outline, &m);
                }
                if f.embolden {
                    FT_Outline_Embolden(&mut (*slot).outline, (self.px * 64.0 / 28.0) as FT_Pos);
                }
            }
            if (*slot).format != FT_GLYPH_FORMAT_BITMAP && FT_Render_Glyph(slot, FT_RENDER_MODE_LIGHT) != 0 {
                return None;
            }
            let b = &(*slot).bitmap;
            let (w, h) = (b.width as usize, b.rows as usize);
            let row = |y: usize| b.buffer.offset(y as isize * b.pitch as isize);
            let mut g = Glyph {
                left: (*slot).bitmap_left,
                top: self.ascent - (*slot).bitmap_top,
                w,
                h,
                color: b.pixel_mode as u32 == FT_PIXEL_MODE_BGRA as u32,
                data: Box::default(),
            };
            let bpp = if g.color { 4 } else { 1 };
            let mut data = vec![0u8; w * h * bpp];
            for y in 0..h {
                let (src, dst) = (row(y), &mut data[y * w * bpp..(y + 1) * w * bpp]);
                if b.pixel_mode as u32 == FT_PIXEL_MODE_MONO as u32 {
                    for (x, d) in dst.iter_mut().enumerate() {
                        *d = if *src.add(x / 8) >> (7 - x % 8) & 1 != 0 { 255 } else { 0 };
                    }
                } else {
                    dst.copy_from_slice(std::slice::from_raw_parts(src, w * bpp));
                }
            }
            if f.scale < 0.99 && w > 0 && h > 0 {
                let box_w = self.cell_w * if wide { 2 } else { 1 };
                let s = (f.scale * 1.1).min(box_w as f32 / w as f32).min(self.cell_h as f32 / h as f32);
                let (nw, nh) = (((w as f32 * s) as usize).max(1), ((h as f32 * s) as usize).max(1));
                data = shrink(&data, w, h, nw, nh, bpp);
                (g.w, g.h) = (nw, nh);
                g.left = (box_w - nw) as i32 / 2;
                g.top = (self.cell_h - nh) as i32 / 2;
            }
            g.data = data.into();
            Some(g)
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        self.drop_faces();
        unsafe { FT_Done_FreeType(self.lib) };
    }
}

/// Area averaging downscale.
fn shrink(src: &[u8], w: usize, h: usize, nw: usize, nh: usize, bpp: usize) -> Vec<u8> {
    let mut out = vec![0; nw * nh * bpp];
    for y in 0..nh {
        let (y0, y1) = (y * h / nh, ((y + 1) * h / nh).max(y * h / nh + 1));
        for x in 0..nw {
            let (x0, x1) = (x * w / nw, ((x + 1) * w / nw).max(x * w / nw + 1));
            for k in 0..bpp {
                let mut sum = 0u32;
                for yy in y0..y1 {
                    for xx in x0..x1 {
                        sum += src[(yy * w + xx) * bpp + k] as u32;
                    }
                }
                out[(y * nw + x) * bpp + k] = (sum / ((y1 - y0) * (x1 - x0)) as u32) as u8;
            }
        }
    }
    out
}
