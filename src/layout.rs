//! Tiling tree: every tab owns one tree of splits, laid out in pixels.

pub type PaneId = u32;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Dir {
    Left,
    Down,
    Up,
    Right,
}

#[derive(Debug)]
pub enum Node {
    Leaf(PaneId),
    /// `row` places the children side by side, otherwise they are stacked.
    Split { row: bool, kids: Vec<(f32, Node)> },
}

/// A draggable border between `kids[idx]` and `kids[idx + 1]` of the split at `path`.
#[derive(Clone, Debug)]
pub struct Border {
    pub path: Vec<usize>,
    pub idx: usize,
    pub row: bool,
    pub rect: Rect,
    /// Start of kid `idx` and end of kid `idx + 1` along the split axis.
    span: (i32, i32),
}

/// Space between panes; the visible line is one pixel in its middle.
pub const BORDER: i32 = 7;

impl Node {
    pub fn leaves(&self, out: &mut Vec<PaneId>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { kids, .. } => kids.iter().for_each(|k| k.1.leaves(out)),
        }
    }

    pub fn layout(&self, r: Rect, panes: &mut Vec<(PaneId, Rect)>, borders: &mut Vec<Border>) {
        self.layout_at(r, &mut Vec::new(), panes, borders)
    }

    fn layout_at(&self, r: Rect, path: &mut Vec<usize>, panes: &mut Vec<(PaneId, Rect)>, borders: &mut Vec<Border>) {
        let (row, kids) = match self {
            Node::Leaf(id) => return panes.push((*id, r)),
            Node::Split { row, kids } => (*row, kids),
        };
        let total: f32 = kids.iter().map(|k| k.0).sum();
        let len = (if row { r.w } else { r.h } - BORDER * (kids.len() as i32 - 1)).max(0);
        let (mut acc, mut pos) = (0.0, 0);
        let mut prev: Option<(i32, i32)> = None;
        for (i, (weight, kid)) in kids.iter().enumerate() {
            acc += weight;
            let end = (len as f32 * acc / total).round() as i32;
            let start = pos + BORDER * i as i32;
            let size = end - pos;
            pos = end;
            let kr = if row {
                Rect { x: r.x + start, w: size, ..r }
            } else {
                Rect { y: r.y + start, h: size, ..r }
            };
            if let Some((ps, pe)) = prev {
                let rect = if row {
                    Rect { x: r.x + pe, w: BORDER, ..r }
                } else {
                    Rect { y: r.y + pe, h: BORDER, ..r }
                };
                let o = if row { r.x } else { r.y };
                borders.push(Border { path: path.clone(), idx: i - 1, row, rect, span: (o + ps, o + start + size) });
            }
            prev = Some((start, start + size));
            path.push(i);
            kid.layout_at(kr, path, panes, borders);
            path.pop();
        }
    }

    /// Split `target` in half, putting `new` to the right of it or below it.
    pub fn split(&mut self, target: PaneId, row: bool, new: PaneId) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split { row, kids: vec![(1.0, Node::Leaf(target)), (1.0, Node::Leaf(new))] };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { row: r, kids } => {
                if *r == row {
                    if let Some(i) = kids.iter().position(|k| matches!(k.1, Node::Leaf(id) if id == target)) {
                        kids[i].0 /= 2.0;
                        let w = kids[i].0;
                        kids.insert(i + 1, (w, Node::Leaf(new)));
                        return true;
                    }
                }
                kids.iter_mut().any(|k| k.1.split(target, row, new))
            }
        }
    }

    /// Remove a leaf from a split; its space goes to a neighbour.
    pub fn remove(&mut self, target: PaneId) -> bool {
        let Node::Split { row, kids } = self else { return false };
        let row = *row;
        if let Some(i) = kids.iter().position(|k| matches!(k.1, Node::Leaf(id) if id == target)) {
            let (w, _) = kids.remove(i);
            kids[i.saturating_sub(1)].0 += w;
        } else if !kids.iter_mut().any(|k| k.1.remove(target)) {
            return false;
        }
        if kids.len() == 1 {
            *self = kids.pop().unwrap().1;
        } else {
            // Merge children that now split in the same direction.
            let mut i = 0;
            while i < kids.len() {
                if matches!(&kids[i].1, Node::Split { row: r, .. } if *r == row) {
                    let (w, Node::Split { kids: sub, .. }) = kids.remove(i) else { unreachable!() };
                    let total: f32 = sub.iter().map(|k| k.0).sum();
                    for (j, (sw, n)) in sub.into_iter().enumerate() {
                        kids.insert(i + j, (w * sw / total, n));
                    }
                }
                i += 1;
            }
        }
        true
    }

    pub fn swap(&mut self, a: PaneId, b: PaneId) {
        match self {
            Node::Leaf(id) if *id == a => *id = b,
            Node::Leaf(id) if *id == b => *id = a,
            Node::Leaf(_) => {}
            Node::Split { kids, .. } => kids.iter_mut().for_each(|k| k.1.swap(a, b)),
        }
    }

    fn path_to(&self, id: PaneId, path: &mut Vec<usize>) -> bool {
        match self {
            Node::Leaf(l) => *l == id,
            Node::Split { kids, .. } => kids.iter().enumerate().any(|(i, k)| {
                path.push(i);
                k.1.path_to(id, path) || {
                    path.pop();
                    false
                }
            }),
        }
    }

    /// The border tmux would move when resizing `id` towards `dir`.
    pub fn resize_border(&self, id: PaneId, dir: Dir, borders: &[Border]) -> Option<Border> {
        let mut path = Vec::new();
        self.path_to(id, &mut path);
        let row = matches!(dir, Dir::Left | Dir::Right);
        for depth in (0..path.len()).rev() {
            let find = |idx: usize| borders.iter().find(|b| b.row == row && b.path == path[..depth] && b.idx == idx);
            let i = path[depth];
            if let Some(b) = find(i).or_else(|| i.checked_sub(1).and_then(find)) {
                return Some(b.clone());
            }
        }
        None
    }

    /// Move a border so that it sits at pixel `pos`, keeping `min` pixels on both sides.
    pub fn move_border(&mut self, b: &Border, pos: i32, min: i32) {
        let mut node = self;
        for &i in &b.path {
            let Node::Split { kids, .. } = node else { return };
            let Some(k) = kids.get_mut(i) else { return };
            node = &mut k.1;
        }
        let Node::Split { kids, .. } = node else { return };
        if b.idx + 1 >= kids.len() {
            return;
        }
        let len = b.span.1 - b.span.0 - BORDER;
        if len < 2 * min {
            return;
        }
        let first = (pos - b.span.0).clamp(min, len - min) as f32;
        let w = kids[b.idx].0 + kids[b.idx + 1].0;
        kids[b.idx].0 = w * first / len as f32;
        kids[b.idx + 1].0 = w - kids[b.idx].0;
    }
}

/// The pane next to `from` in a direction, wrapping around like tmux.
/// Among several candidates the most recently used one wins.
pub fn neighbour(panes: &[(PaneId, Rect)], from: PaneId, dir: Dir, recency: impl Fn(PaneId) -> u64) -> Option<PaneId> {
    let me = panes.iter().find(|p| p.0 == from)?.1;
    let far = 1 << 20;
    let mut best: Option<(i32, std::cmp::Reverse<u64>, PaneId)> = None;
    for (id, r) in panes.iter().filter(|p| p.0 != from) {
        let (dist, overlap) = match dir {
            Dir::Left => (me.x - (r.x + r.w), r.y < me.y + me.h && me.y < r.y + r.h),
            Dir::Right => (r.x - (me.x + me.w), r.y < me.y + me.h && me.y < r.y + r.h),
            Dir::Up => (me.y - (r.y + r.h), r.x < me.x + me.w && me.x < r.x + r.w),
            Dir::Down => (r.y - (me.y + me.h), r.x < me.x + me.w && me.x < r.x + r.w),
        };
        if !overlap {
            continue;
        }
        let dist = if dist < 0 { dist + far } else { dist };
        let key = (dist, std::cmp::Reverse(recency(*id)), *id);
        if best.is_none_or(|b| key < b) {
            best = Some(key);
        }
    }
    best.map(|b| b.2)
}

/// tmux style preset layouts.
pub fn preset(ids: &[PaneId], kind: usize) -> Node {
    let even = |ids: &[PaneId], row| match ids {
        [one] => Node::Leaf(*one),
        _ => Node::Split { row, kids: ids.iter().map(|i| (1.0, Node::Leaf(*i))).collect() },
    };
    if ids.len() < 2 {
        return even(ids, true);
    }
    match kind % 5 {
        0 => even(ids, true),
        1 => even(ids, false),
        k @ (2 | 3) => {
            let row = k == 3;
            Node::Split { row, kids: vec![(1.0, Node::Leaf(ids[0])), (1.0, even(&ids[1..], !row))] }
        }
        _ => {
            let cols = (ids.len() as f32).sqrt().ceil() as usize;
            let mut rows: Vec<_> = ids.chunks(cols).map(|c| (1.0, even(c, true))).collect();
            if rows.len() == 1 { rows.pop().unwrap().1 } else { Node::Split { row: false, kids: rows } }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: Rect = Rect { x: 0, y: 0, w: 200 + BORDER, h: 100 + BORDER };
    fn lay(n: &Node) -> (Vec<(PaneId, Rect)>, Vec<Border>) {
        let (mut p, mut b) = (vec![], vec![]);
        n.layout(R, &mut p, &mut b);
        (p, b)
    }

    #[test]
    fn split_focus_resize_remove() {
        let mut n = Node::Leaf(1);
        n.split(1, true, 2);
        n.split(2, false, 3);
        let (p, b) = lay(&n);
        assert_eq!(p[0].1, Rect { x: 0, y: 0, w: 100, h: 100 + BORDER });
        assert_eq!(p[2].1, Rect { x: 100 + BORDER, y: 50 + BORDER, w: 100, h: 50 });
        assert_eq!(b.len(), 2);
        assert_eq!(neighbour(&p, 1, Dir::Right, |i| i as u64), Some(3));
        assert_eq!(neighbour(&p, 3, Dir::Left, |_| 0), Some(1));
        assert_eq!(neighbour(&p, 1, Dir::Left, |i| 9 - i as u64), Some(2)); // wraps
        let bd = n.resize_border(3, Dir::Left, &b).unwrap();
        assert!(bd.row);
        n.move_border(&bd, 60, 10);
        assert_eq!(lay(&n).0[0].1.w, 60);
        n.move_border(&bd, -50, 10);
        assert_eq!(lay(&n).0[0].1.w, 10);
        assert!(n.remove(1));
        let (p, b) = lay(&n);
        assert_eq!((p.len(), b.len(), p[0].1.w), (2, 1, 200 + BORDER));
        assert!(n.remove(2));
        assert!(matches!(n, Node::Leaf(3)));
    }

    #[test]
    fn presets_cover_area() {
        for k in 0..5 {
            for n in 1..8u32 {
                let ids: Vec<_> = (0..n).collect();
                let (p, _) = lay(&preset(&ids, k));
                assert_eq!(p.len(), n as usize);
                assert!(p.iter().all(|p| p.1.w > 0 && p.1.h > 0));
            }
        }
    }
}
