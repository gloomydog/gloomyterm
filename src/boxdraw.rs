//! Box drawing, block, braille and sextant characters drawn to fit the cell exactly.

struct Mask {
    w: usize,
    h: usize,
    d: Vec<u8>,
}

impl Mask {
    fn fill(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, v: u8) {
        for y in y0.max(0)..y1.min(self.h as i32) {
            for x in x0.max(0)..x1.min(self.w as i32) {
                self.d[y as usize * self.w + x as usize] = v;
            }
        }
    }
    /// Set every pixel from a coverage function of its centre.
    fn shade(&mut self, f: impl Fn(f32, f32) -> f32) {
        for y in 0..self.h {
            for x in 0..self.w {
                let v = (f(x as f32 + 0.5, y as f32 + 0.5).clamp(0.0, 1.0) * 255.0) as u8;
                let p = &mut self.d[y * self.w + x];
                *p = (*p).max(v);
            }
        }
    }
}

// Arm weights as "left right up down" digits: 0 none, 1 light, 2 heavy, 3 double.
const LINES: [&str; 0x4c] = [
    "1100", "2200", "0011", "0022", "", "", "", "", "", "", "", "", // 2500
    "0101", "0201", "0102", "0202", "1001", "2001", "1002", "2002", // 250c
    "0110", "0210", "0120", "0220", "1010", "2010", "1020", "2020", // 2514
    "0111", "0211", "0121", "0112", "0122", "0221", "0212", "0222", // 251c
    "1011", "2011", "1021", "1012", "1022", "2021", "2012", "2022", // 2524
    "1101", "2101", "1201", "2201", "1102", "2102", "1202", "2202", // 252c
    "1110", "2110", "1210", "2210", "1120", "2120", "1220", "2220", // 2534
    "1111", "2111", "1211", "2211", "1121", "1112", "1122", "2121", // 253c
    "1221", "2112", "1212", "2221", "2212", "2122", "1222", "2222", // 2544
];
const DOUBLE: [&str; 29] = [
    "3300", "0033", "0301", "0103", "0303", "3001", "1003", "3003", "0310", "0130", "0330", "3010", "1030", "3030",
    "0311", "0133", "0333", "3011", "1033", "3033", "3301", "1103", "3303", "3310", "1130", "3330", "3311", "1133",
    "3333",
];
const HALVES: [&str; 12] =
    ["1000", "0010", "0100", "0001", "2000", "0020", "0200", "0002", "1200", "0012", "2100", "0021"];

pub fn draw(c: char, w: usize, h: usize) -> Option<Vec<u8>> {
    let cp = c as u32;
    if !matches!(cp, 0x2500..=0x259f | 0x2800..=0x28ff | 0x1fb00..=0x1fb3b | 0xe0b0..=0xe0b3) {
        return None;
    }
    let mut m = Mask { w, h, d: vec![0; w * h] };
    let (iw, ih) = (w as i32, h as i32);
    let (fw, fh) = (w as f32, h as f32);
    let t = (iw / 8).max(1);
    // Left/top edge of a centred light stroke.
    let (cx, cy) = ((iw - t) / 2, (ih - t) / 2);
    let (fx, fy, ft) = (cx as f32 + t as f32 / 2.0, cy as f32 + t as f32 / 2.0, t as f32);
    match cp {
        0x2504..=0x250b | 0x254c..=0x254f => {
            let (n, heavy, vert) = match cp {
                0x254c..=0x254f => (2, cp & 1 != 0, cp >= 0x254e),
                _ => (if cp < 0x2508 { 3 } else { 4 }, cp & 1 != 0, cp & 2 != 0),
            };
            let e = if heavy { (t + 1) / 2 } else { 0 };
            let len = if vert { ih } else { iw };
            for i in 0..n {
                let (a, b) = (len * i / n, len * (i + 1) / n);
                let gap = ((b - a) / 3).max(1);
                let (a, b) = (a + gap / 2, b - (gap - gap / 2));
                if vert {
                    m.fill(cx - e, a, cx + t + e, b, 255);
                } else {
                    m.fill(a, cy - e, b, cy + t + e, 255);
                }
            }
        }
        0x256d..=0x2570 => {
            // Quarter circle joined to straight arms; computed for the bottom right case.
            let (left, up) = (matches!(cp, 0x256e | 0x256f), matches!(cp, 0x256f | 0x2570));
            let r = (fw / 2.0).min(fh / 2.0);
            m.shade(|x, y| {
                let dx = if left { fx - x } else { x - fx };
                let dy = if up { fy - y } else { y - fy };
                let d = if dx > r && dy < r {
                    dy.abs()
                } else if dy > r && dx < r {
                    dx.abs()
                } else if dx <= r && dy <= r {
                    ((dx - r).hypot(dy - r) - r).abs()
                } else {
                    99.0
                };
                ft / 2.0 + 0.5 - d
            });
        }
        0x2571..=0x2573 => {
            let n = fw.hypot(fh);
            let k = ft / 2.0 + 0.5;
            m.shade(|x, y| {
                let a = k - (x * fh + y * fw - fw * fh).abs() / n;
                let b = k - (x * fh - y * fw).abs() / n;
                match cp {
                    0x2571 => a,
                    0x2572 => b,
                    _ => a.max(b),
                }
            });
        }
        0x2500..=0x257f => {
            let s = match cp {
                0x2500..=0x254b => LINES[cp as usize - 0x2500],
                0x2550..=0x256c => DOUBLE[cp as usize - 0x2550],
                _ => HALVES[cp as usize - 0x2574],
            };
            let a: Vec<i32> = s.bytes().map(|b| (b - b'0') as i32).collect();
            lines(&mut m, [a[0], a[1], a[2], a[3]], t, cx, cy);
        }
        0x2580 => m.fill(0, 0, iw, ih / 2, 255),
        0x2581..=0x2588 => {
            let n = (cp - 0x2580) as i32;
            m.fill(0, ih - (ih * n + 4) / 8, iw, ih, 255);
        }
        0x2589..=0x258f => {
            let n = (0x2590 - cp) as i32;
            m.fill(0, 0, ((iw * n + 4) / 8).max(1), ih, 255);
        }
        0x2590 => m.fill(iw / 2, 0, iw, ih, 255),
        0x2591..=0x2593 => m.fill(0, 0, iw, ih, [64, 128, 192][cp as usize - 0x2591]),
        0x2594 => m.fill(0, 0, iw, ((ih + 4) / 8).max(1), 255),
        0x2595 => m.fill(iw - ((iw + 4) / 8).max(1), 0, iw, ih, 255),
        0x2596..=0x259f => {
            // Bits: upper left, upper right, lower left, lower right.
            let q = [0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111][cp as usize - 0x2596];
            let (x, y) = (iw / 2, ih / 2);
            for (bit, r) in [(8, (0, 0, x, y)), (4, (x, 0, iw, y)), (2, (0, y, x, ih)), (1, (x, y, iw, ih))] {
                if q & bit != 0 {
                    m.fill(r.0, r.1, r.2, r.3, 255);
                }
            }
        }
        0x2800..=0x28ff => {
            let bits = cp - 0x2800;
            let size = (iw / 5).max(1);
            for (i, (col, row)) in [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (0, 3), (1, 3)].into_iter().enumerate() {
                if bits >> i & 1 != 0 {
                    let x = iw * (2 * col + 1) / 4 - size / 2;
                    let y = ih * (2 * row + 1) / 8 - size / 2;
                    m.fill(x, y, x + size, y + size, 255);
                }
            }
        }
        0x1fb00..=0x1fb3b => {
            let mut v = cp - 0x1fb00 + 1;
            v += (v >= 21) as u32;
            v += (v >= 42) as u32;
            for i in 0..6 {
                if v >> i & 1 != 0 {
                    let (col, row) = (i % 2, i / 2);
                    m.fill(iw * col / 2, ih * row / 3, iw * (col + 1) / 2, ih * (row + 1) / 3, 255);
                }
            }
        }
        _ => {
            // Powerline triangles (b0, b2) and chevrons (b1, b3).
            m.shade(|x, y| {
                let x = if cp >= 0xe0b2 { fw - x } else { x };
                let edge = fw * (1.0 - (2.0 * y / fh - 1.0).abs());
                let k = fh / 2.0 / fw.hypot(fh / 2.0);
                let d = (edge - x) * k;
                if cp & 1 == 0 { d + 0.5 } else { ft / 2.0 + 0.5 - (d - ft / 2.0).abs() }
            });
        }
    }
    Some(m.d)
}

fn lines(m: &mut Mask, a: [i32; 4], t: i32, cx: i32, cy: i32) {
    let (w, h) = (m.w as i32, m.h as i32);
    // Two passes: solid strokes, then the inside of double strokes. Light strokes
    // crossing a double one are drawn last so that they are not cut.
    for pass in 0..3 {
        for (i, &k) in a.iter().enumerate() {
            let other = a[i ^ 1];
            let perp = if i < 2 { [a[2], a[3]] } else { [a[0], a[1]] };
            let doubles = perp.iter().filter(|p| **p == 3).count();
            let crossing = k > 0 && k < 3 && other > 0 && doubles > 0;
            let (e, v) = match (k, pass) {
                (0, _) => continue,
                (3, 0) => (t, 255),
                (3, 1) => (0, 0),
                (2, 0) => ((t + 1) / 2, 255),
                (1, 0) => (0, 255),
                (1 | 2, 2) if crossing => (if k == 2 { (t + 1) / 2 } else { 0 }, 255),
                _ => continue,
            };
            // How far the stroke reaches past the centre line, in pixels.
            let reach = match pass {
                1 if doubles > 0 => 0,
                1 if perp != [0, 0] => -t,
                1 => 0,
                _ if crossing => 0,
                _ if k < 3 && doubles == 2 => -2 * t,
                _ if doubles > 0 => t,
                _ if perp.contains(&2) => (t + 1) / 2,
                _ => 0,
            };
            let c = if i < 2 { cx } else { cy };
            let (from, to) = if i % 2 == 0 { (0, c + t + reach) } else { (c - reach, if i < 2 { w } else { h }) };
            if i < 2 {
                m.fill(from, cy - e, to, cy + t + e, v);
            } else {
                m.fill(cx - e, from, cx + t + e, to, v);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_sizes_draw() {
        for (w, h) in [(2, 4), (7, 15), (14, 33), (30, 60)] {
            for cp in (0x2500..=0x259f).chain(0x2801..=0x28ff).chain(0x1fb00..=0x1fb3b).chain(0xe0b0..=0xe0b3) {
                let d = draw(char::from_u32(cp).unwrap(), w, h).unwrap();
                assert_eq!(d.len(), w * h);
                assert!(w < 7 || d.iter().any(|p| *p > 0), "{cp:x} is empty");
            }
        }
    }

    #[test]
    fn neighbours_connect() {
        let (w, h) = (14, 33);
        let light = draw('─', w, h).unwrap();
        for c in "┌├┬┼╭╒╪".chars().filter(|c| !"╒╪".contains(*c)) {
            let d = draw(c, w, h).unwrap();
            for y in 0..h {
                assert_eq!(d[y * w + w - 1] > 128, light[y * w] > 128, "{c} row {y}");
            }
        }
    }
}
