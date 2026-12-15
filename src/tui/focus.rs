//! Panes and spatial focus movement (Ctrl+h/j/k/l): the neighbour in a direction is picked
//! from the pane rectangles of the last frame, so it follows whatever the layout is.

use ratatui::layout::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pane {
    /// Sidebar tabs.
    Nav,
    /// Sidebar playlist list.
    Library,
    /// Page content.
    Main,
    /// Now playing bar.
    Player,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Left,
    Down,
    Up,
    Right,
}

/// The pane next to `from` in `dir`: candidates lie fully on that side; among them the one
/// sharing the most edge (overlap on the other axis), then the closest.
pub fn neighbor(panes: &[(Pane, Rect)], from: Pane, dir: Dir) -> Option<Pane> {
    let (_, a) = *panes.iter().find(|(p, _)| *p == from)?;
    panes
        .iter()
        .filter(|(p, _)| *p != from)
        .filter_map(|&(p, b)| {
            let (gap, overlap) = match dir {
                Dir::Left => (a.x as i32 - b.right() as i32, overlap(a.y, a.bottom(), b.y, b.bottom())),
                Dir::Right => (b.x as i32 - a.right() as i32, overlap(a.y, a.bottom(), b.y, b.bottom())),
                Dir::Up => (a.y as i32 - b.bottom() as i32, overlap(a.x, a.right(), b.x, b.right())),
                Dir::Down => (b.y as i32 - a.bottom() as i32, overlap(a.x, a.right(), b.x, b.right())),
            };
            (gap >= 0).then_some((p, overlap, gap))
        })
        // Panes that share an edge first; otherwise the nearest one in that direction.
        .max_by_key(|&(_, overlap, gap)| (overlap > 0, -gap, overlap))
        .map(|(p, _, _)| p)
}

fn overlap(a0: u16, a1: u16, b0: u16, b1: u16) -> i32 {
    (a1.min(b1) as i32 - a0.max(b0) as i32).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default layout at 160x45: sidebar (nav over library), main, bar across the bottom.
    fn layout() -> Vec<(Pane, Rect)> {
        vec![
            (Pane::Nav, Rect::new(0, 0, 28, 10)),
            (Pane::Library, Rect::new(0, 10, 28, 29)),
            (Pane::Main, Rect::new(28, 0, 132, 39)),
            (Pane::Player, Rect::new(0, 39, 160, 6)),
        ]
    }

    #[test]
    fn moves_spatially() {
        let l = layout();
        assert_eq!(neighbor(&l, Pane::Main, Dir::Left), Some(Pane::Library));
        assert_eq!(neighbor(&l, Pane::Main, Dir::Down), Some(Pane::Player));
        assert_eq!(neighbor(&l, Pane::Main, Dir::Right), None);
        assert_eq!(neighbor(&l, Pane::Main, Dir::Up), None);
        assert_eq!(neighbor(&l, Pane::Nav, Dir::Right), Some(Pane::Main));
        assert_eq!(neighbor(&l, Pane::Nav, Dir::Down), Some(Pane::Library));
        assert_eq!(neighbor(&l, Pane::Library, Dir::Up), Some(Pane::Nav));
        assert_eq!(neighbor(&l, Pane::Library, Dir::Down), Some(Pane::Player));
        assert_eq!(neighbor(&l, Pane::Library, Dir::Right), Some(Pane::Main));
        assert_eq!(neighbor(&l, Pane::Player, Dir::Up), Some(Pane::Main));
        assert_eq!(neighbor(&l, Pane::Nav, Dir::Left), None);
    }

    #[test]
    fn unknown_pane_is_none() {
        let l = vec![(Pane::Main, Rect::new(0, 0, 10, 10))];
        assert_eq!(neighbor(&l, Pane::Nav, Dir::Left), None);
    }
}
