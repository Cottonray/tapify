//! Which nodes lie behind something else.
//!
//! `isVisibleToUser` only knows about clipping and visibility, so with a full-screen popup up,
//! every node of the screen behind it is still "visible". A tap aimed at one lands on the popup.

use crate::ui::Bounds;

/// Where a node sits: enough to tell what is drawn over it.
pub struct Place {
    pub parent: Option<usize>,
    /// `getDrawingOrder`: position among the siblings, elevation included. Zero where the app
    /// does not say (inside a web page, in Compose); nothing is concluded from those.
    pub order: i32,
    pub touchable: bool,
    pub bounds: Bounds,
}

/// The node that takes the touches meant for `at`: drawn later, touchable, and over all of it.
pub fn over(places: &[Place], at: usize) -> Option<usize> {
    let line = lineage(places, at);
    (0..places.len()).find(|&other| {
        let p = &places[other];
        p.touchable && p.bounds.contains(&places[at].bounds) && drawn_after(places, &lineage(places, other), &line)
    })
}

/// From the root down to the node itself.
fn lineage(places: &[Place], at: usize) -> Vec<usize> {
    let mut line: Vec<usize> = std::iter::successors(Some(at), |&i| places[i].parent).collect();
    line.reverse();
    line
}

/// Compares the two branches where they part. An ancestor and its descendant never part.
fn drawn_after(places: &[Place], a: &[usize], b: &[usize]) -> bool {
    a.iter().zip(b).find(|(x, y)| x != y).is_some_and(|(&x, &y)| {
        let (x, y) = (places[x].order, places[y].order);
        y > 0 && x > y
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(parent: Option<usize>, order: i32, touchable: bool, (left, top, right, bottom): (i32, i32, i32, i32)) -> Place {
        Place { parent, order, touchable, bounds: Bounds { left, top, right, bottom } }
    }

    /// 0 root > 1 page > 2 button, and 3 a sibling of the page, with 4 inside it.
    fn screen(order: i32, touchable: bool, cover: (i32, i32, i32, i32)) -> Vec<Place> {
        vec![
            place(None, 0, false, (0, 0, 100, 200)),
            place(Some(0), 1, true, (0, 0, 100, 200)),
            place(Some(1), 1, true, (10, 150, 90, 170)),
            place(Some(0), order, touchable, cover),
            place(Some(3), 1, true, (5, 5, 15, 15)),
        ]
    }

    #[test]
    fn a_popup_covers_the_page_behind_it_but_not_itself() {
        let s = screen(2, true, (0, 0, 100, 200));
        assert_eq!(over(&s, 2), Some(3));
        assert_eq!(over(&s, 1), Some(3));
        assert_eq!([over(&s, 0), over(&s, 3), over(&s, 4)], [None; 3]);
    }

    #[test]
    fn only_something_drawn_later_that_takes_touches_and_hides_all_of_it_counts() {
        assert_eq!(over(&screen(2, false, (0, 0, 100, 200)), 2), None, "touches fall through");
        assert_eq!(over(&screen(2, true, (0, 0, 100, 160)), 2), None, "partly in sight");
        assert_eq!(over(&screen(0, true, (0, 0, 100, 200)), 2), None, "order not reported");
    }

    #[test]
    fn a_page_drawn_above_is_not_covered_by_what_comes_later_in_the_tree() {
        let mut s = screen(2, true, (0, 0, 100, 200));
        s[1].order = 3; // raised by elevation
        assert_eq!(over(&s, 2), None);
        s[1].order = 0;
        assert_eq!(over(&s, 2), None);
    }
}
