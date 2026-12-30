//! Tiled layout: a binary split tree of panes, with one-cell separators.

pub type PaneId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> u16 {
        self.x + self.w
    }
    pub fn bottom(&self) -> u16 {
        self.y + self.h
    }
    pub fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// `X`: children side by side (a | b). `Y`: stacked (a over b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    X,
    Y,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

impl Dir {
    pub fn parse(s: &str) -> Option<Dir> {
        match s {
            "left" | "h" | "west" => Some(Dir::Left),
            "right" | "l" | "east" => Some(Dir::Right),
            "up" | "k" | "north" => Some(Dir::Up),
            "down" | "j" | "south" => Some(Dir::Down),
            _ => None,
        }
    }
    pub fn axis(self) -> Axis {
        match self {
            Dir::Left | Dir::Right => Axis::X,
            Dir::Up | Dir::Down => Axis::Y,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Leaf(PaneId),
    Split {
        axis: Axis,
        ratio: f32,
        a: Box<Node>,
        b: Box<Node>,
    },
}

/// A separator line: vertical when `w == 1` (between X children),
/// horizontal when `h == 1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sep {
    pub rect: Rect,
    pub axis: Axis,
}

impl Node {
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<PaneId>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { a, b, .. } => {
                a.collect(out);
                b.collect(out);
            }
        }
    }

    pub fn contains(&self, id: PaneId) -> bool {
        match self {
            Node::Leaf(p) => *p == id,
            Node::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }

    /// Compute pane rectangles and separators for `area`.
    pub fn layout(&self, area: Rect, panes: &mut Vec<(PaneId, Rect)>, seps: &mut Vec<Sep>) {
        match self {
            Node::Leaf(id) => panes.push((*id, area)),
            Node::Split { axis, ratio, a, b } => {
                let (ra, sep, rb) = split_rect(area, *axis, *ratio);
                a.layout(ra, panes, seps);
                if let Some(s) = sep {
                    seps.push(Sep {
                        rect: s,
                        axis: *axis,
                    });
                }
                b.layout(rb, panes, seps);
            }
        }
    }

    /// Split the leaf `target` along `axis`, putting `new` after it.
    pub fn split(&mut self, target: PaneId, new: PaneId, axis: Axis) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split {
                    axis,
                    ratio: 0.5,
                    a: Box::new(Node::Leaf(target)),
                    b: Box::new(Node::Leaf(new)),
                };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split(target, new, axis) || b.split(target, new, axis),
        }
    }

    /// Remove a leaf; its sibling takes the parent's place. Returns false if
    /// the leaf is the root (the caller removes the whole tree).
    pub fn remove(&mut self, target: PaneId) -> bool {
        let Node::Split { a, b, .. } = self else {
            return false;
        };
        if matches!(**a, Node::Leaf(id) if id == target) {
            *self = (**b).clone();
            return true;
        }
        if matches!(**b, Node::Leaf(id) if id == target) {
            *self = (**a).clone();
            return true;
        }
        a.remove(target) || b.remove(target)
    }

    /// Move the nearest separator along `dir`'s axis by `cells`, as seen from
    /// pane `target`, inside `area`.
    pub fn resize(&mut self, target: PaneId, dir: Dir, cells: u16, area: Rect) -> bool {
        self.resize_inner(target, dir, cells, area)
            .is_some_and(|done| done)
    }

    /// `None`: target not in this subtree. `Some(false)`: found, but no split
    /// with the right axis yet (keep looking upwards). `Some(true)`: done.
    fn resize_inner(&mut self, target: PaneId, dir: Dir, cells: u16, area: Rect) -> Option<bool> {
        match self {
            Node::Leaf(id) => (*id == target).then_some(false),
            Node::Split { axis, ratio, a, b } => {
                let (ra, _, rb) = split_rect(area, *axis, *ratio);
                let found = match a.resize_inner(target, dir, cells, ra) {
                    Some(r) => Some(r),
                    None => b.resize_inner(target, dir, cells, rb),
                };
                match found {
                    Some(true) => Some(true),
                    Some(false) if *axis == dir.axis() => {
                        let total = match axis {
                            Axis::X => area.w,
                            Axis::Y => area.h,
                        }
                        .saturating_sub(1)
                        .max(2) as f32;
                        let step = cells as f32 / total;
                        let delta = match dir {
                            Dir::Right | Dir::Down => step,
                            Dir::Left | Dir::Up => -step,
                        };
                        *ratio = (*ratio + delta).clamp(0.05, 0.95);
                        Some(true)
                    }
                    other => other,
                }
            }
        }
    }

    /// Exchange the places of two leaves.
    pub fn swap(&mut self, x: PaneId, y: PaneId) {
        match self {
            Node::Leaf(id) if *id == x => *id = y,
            Node::Leaf(id) if *id == y => *id = x,
            Node::Leaf(_) => {}
            Node::Split { a, b, .. } => {
                a.swap(x, y);
                b.swap(x, y);
            }
        }
    }

    /// Turn every split the other way: side by side becomes stacked and
    /// back, keeping the ratios.
    pub fn rotate(&mut self) {
        if let Node::Split { axis, a, b, .. } = self {
            *axis = match axis {
                Axis::X => Axis::Y,
                Axis::Y => Axis::X,
            };
            a.rotate();
            b.rotate();
        }
    }

    /// Reset every split to an even ratio.
    pub fn equalize(&mut self) {
        if let Node::Split { ratio, a, b, .. } = self {
            *ratio = 0.5;
            a.equalize();
            b.equalize();
        }
    }
}

/// The way to split a pane so the halves stay closest to square (cells are
/// about twice as tall as wide).
pub fn auto_axis(r: Rect) -> Axis {
    if r.w as u32 >= r.h as u32 * 2 {
        Axis::X
    } else {
        Axis::Y
    }
}

/// Whether a pane has room for two along `axis`.
pub fn can_split(r: Rect, axis: Axis) -> bool {
    match axis {
        Axis::X => r.w >= 5,
        Axis::Y => r.h >= 3,
    }
}

fn split_rect(area: Rect, axis: Axis, ratio: f32) -> (Rect, Option<Rect>, Rect) {
    match axis {
        Axis::X => {
            if area.w < 3 {
                let wa = area.w / 2;
                return (
                    Rect::new(area.x, area.y, wa, area.h),
                    None,
                    Rect::new(area.x + wa, area.y, area.w - wa, area.h),
                );
            }
            let avail = area.w - 1;
            let wa = ((avail as f32 * ratio).round() as u16).clamp(1, avail - 1);
            let wb = avail - wa;
            (
                Rect::new(area.x, area.y, wa, area.h),
                Some(Rect::new(area.x + wa, area.y, 1, area.h)),
                Rect::new(area.x + wa + 1, area.y, wb, area.h),
            )
        }
        Axis::Y => {
            if area.h < 3 {
                let ha = area.h / 2;
                return (
                    Rect::new(area.x, area.y, area.w, ha),
                    None,
                    Rect::new(area.x, area.y + ha, area.w, area.h - ha),
                );
            }
            let avail = area.h - 1;
            let ha = ((avail as f32 * ratio).round() as u16).clamp(1, avail - 1);
            let hb = avail - ha;
            (
                Rect::new(area.x, area.y, area.w, ha),
                Some(Rect::new(area.x, area.y + ha, area.w, 1)),
                Rect::new(area.x, area.y + ha + 1, area.w, hb),
            )
        }
    }
}

/// The neighbour of `from` in direction `dir`, preferring `last` (the pane
/// focused before) when several touch the same edge.
pub fn neighbour(
    rects: &[(PaneId, Rect)],
    from: PaneId,
    dir: Dir,
    last: Option<PaneId>,
) -> Option<PaneId> {
    let cur = rects.iter().find(|(id, _)| *id == from)?.1;
    let mut best: Option<(PaneId, i32)> = None;
    for (id, r) in rects {
        if *id == from {
            continue;
        }
        let (adjacent, overlap) = match dir {
            Dir::Left => (
                r.right() + 1 == cur.x,
                overlap(r.y, r.bottom(), cur.y, cur.bottom()),
            ),
            Dir::Right => (
                cur.right() + 1 == r.x,
                overlap(r.y, r.bottom(), cur.y, cur.bottom()),
            ),
            Dir::Up => (
                r.bottom() + 1 == cur.y,
                overlap(r.x, r.right(), cur.x, cur.right()),
            ),
            Dir::Down => (
                cur.bottom() + 1 == r.y,
                overlap(r.x, r.right(), cur.x, cur.right()),
            ),
        };
        if !adjacent || overlap <= 0 {
            continue;
        }
        let mut score = overlap;
        if Some(*id) == last {
            score += 10_000;
        }
        if best.is_none_or(|(_, s)| score > s) {
            best = Some((*id, score));
        }
    }
    best.map(|(id, _)| id)
}

fn overlap(a0: u16, a1: u16, b0: u16, b1: u16) -> i32 {
    a1.min(b1) as i32 - a0.max(b0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects(n: &Node, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut p = Vec::new();
        let mut s = Vec::new();
        n.layout(area, &mut p, &mut s);
        p
    }

    #[test]
    fn split_and_layout_leave_room_for_a_separator() {
        let mut n = Node::Leaf(1);
        assert!(n.split(1, 2, Axis::X));
        let mut p = Vec::new();
        let mut s = Vec::new();
        n.layout(Rect::new(0, 0, 81, 24), &mut p, &mut s);
        assert_eq!(p[0].1, Rect::new(0, 0, 40, 24));
        assert_eq!(s[0].rect, Rect::new(40, 0, 1, 24));
        assert_eq!(p[1].1, Rect::new(41, 0, 40, 24));
    }

    #[test]
    fn swapping_exchanges_places_and_rotating_turns_every_split() {
        let mut n = Node::Leaf(1);
        n.split(1, 2, Axis::X);
        n.split(2, 3, Axis::Y);
        n.swap(1, 3);
        assert_eq!(n.panes(), [3, 2, 1]);
        let before = n.clone();
        n.rotate();
        let r = rects(&n, Rect::new(0, 0, 21, 11));
        assert_eq!(r[0], (3, Rect::new(0, 0, 21, 5)), "3 is above the rest");
        assert_eq!(r[1].1.y, r[2].1.y, "2 and 1 are side by side");
        n.rotate();
        assert_eq!(n, before);
    }

    #[test]
    fn removing_a_pane_promotes_its_sibling() {
        let mut n = Node::Leaf(1);
        n.split(1, 2, Axis::X);
        n.split(2, 3, Axis::Y);
        assert_eq!(n.panes(), vec![1, 2, 3]);
        assert!(n.remove(2));
        assert_eq!(n.panes(), vec![1, 3]);
        assert!(n.remove(3));
        assert_eq!(n, Node::Leaf(1));
        assert!(!n.remove(1));
    }

    #[test]
    fn geometric_focus_finds_neighbours() {
        // 1 | 2
        //   | -
        //   | 3
        let mut n = Node::Leaf(1);
        n.split(1, 2, Axis::X);
        n.split(2, 3, Axis::Y);
        let r = rects(&n, Rect::new(0, 0, 81, 25));
        assert_eq!(neighbour(&r, 1, Dir::Right, None), Some(2));
        assert_eq!(neighbour(&r, 1, Dir::Right, Some(3)), Some(3));
        assert_eq!(neighbour(&r, 2, Dir::Down, None), Some(3));
        assert_eq!(neighbour(&r, 3, Dir::Left, None), Some(1));
        assert_eq!(neighbour(&r, 1, Dir::Left, None), None);
    }

    #[test]
    fn resize_moves_the_nearest_matching_separator() {
        let mut n = Node::Leaf(1);
        n.split(1, 2, Axis::X);
        n.split(2, 3, Axis::Y);
        let area = Rect::new(0, 0, 81, 25);
        // Pane 3 resizing right moves the X separator (its only X ancestor).
        assert!(n.resize(3, Dir::Left, 10, area));
        let r = rects(&n, area);
        assert_eq!(r[0].1.w, 30);
        // Pane 3 resizing up moves the Y separator above it.
        assert!(n.resize(3, Dir::Up, 4, area));
        let r = rects(&n, area);
        assert!(r[1].1.h < 12);
        // No X split above a lone pane.
        let mut lone = Node::Leaf(9);
        assert!(!lone.resize(9, Dir::Right, 5, area));
    }
}
