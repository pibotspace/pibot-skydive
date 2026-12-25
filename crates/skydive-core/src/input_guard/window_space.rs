//! From the coordinates an app tells relative to its window to the screen (X11).
//!
//! Most toolkits count in pixels from the X window's corner. GTK 4 counts from inside the shadow
//! edge, in its own units (at 200 % one of them is two pixels), and adds an element's place up
//! without the padding of what is around it. The window's own padding is known, since the window
//! tells its place as minus that; a title bar's or a popover's is not, and some margins are
//! counted twice. So its places lie up to some units beside the real ones, and its hit test,
//! which adds up the same way, can answer with the neighbour of what is at a point.

use super::{Point, Rect};

/// The farthest a GTK 4 element was seen beside the place told for it, in units, either way
/// (title bars and popovers 6 to 9 before it, a calculator's keys 12 behind it).
pub(crate) const PLACE_ERROR: f64 = 12.0;
/// The widest padding of its own a window is believed to have.
const MAX_PADDING: f64 = 16.0;
const MAX_SCALE: u32 = 4;

/// Where a window's own coordinates are on the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowSpace {
    /// The screen place of the window coordinates' (0, 0), in pixels.
    origin: (f64, f64),
    /// Pixels per unit.
    scale: f64,
    /// Whether elements can lie up to [`PLACE_ERROR`] beside the place they tell.
    pub vague: bool,
}

impl WindowSpace {
    /// Pixels counted from `corner`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn from_corner(corner: (f64, f64), vague: bool) -> Self {
        Self {
            origin: corner,
            scale: 1.0,
            vague,
        }
    }

    /// The space of a GTK 4 window that shows `content` on the screen (the X window without its
    /// shadow) and tells `told` as its own rectangle. `None` when the two do not fit at exactly one
    /// whole scale, as for another window or one that is just being resized.
    pub fn of_gtk4(content: &Rect, told: &Rect) -> Option<Self> {
        let padding = -MAX_PADDING..=0.0;
        if !padding.contains(&told.x) || !padding.contains(&told.y) {
            return None;
        }
        let mut scales = (1..=MAX_SCALE).map(f64::from).filter(|s| {
            (told.width * s - content.width).abs() <= *s
                && (told.height * s - content.height).abs() <= *s
        });
        let scale = scales.next()?;
        if scales.next().is_some() {
            return None;
        }
        // The padding is missing twice: in the window's own place and in those of its children.
        Some(Self {
            origin: (
                content.x - 2.0 * told.x * scale,
                content.y - 2.0 * told.y * scale,
            ),
            scale,
            vague: true,
        })
    }

    pub fn on_screen(&self, r: &Rect) -> Rect {
        Rect {
            x: r.x * self.scale + self.origin.0,
            y: r.y * self.scale + self.origin.1,
            width: r.width * self.scale,
            height: r.height * self.scale,
        }
    }

    pub fn inside(&self, at: Point) -> (f64, f64) {
        (
            (at.x - self.origin.0) / self.scale,
            (at.y - self.origin.1) / self.scale,
        )
    }
}

/// The places around `at` that the element drawn there may be told at.
pub(crate) fn places_around(at: (f64, f64)) -> impl Iterator<Item = (f64, f64)> {
    let steps = [-PLACE_ERROR, 0.0, PLACE_ERROR];
    steps
        .into_iter()
        .flat_map(move |dx| steps.into_iter().map(move |dy| (at.0 + dx, at.1 + dy)))
        .filter(move |p| *p != at)
}

#[cfg(test)]
mod tests {
    use super::{places_around, WindowSpace, PLACE_ERROR};
    use crate::input_guard::{Point, Rect};

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_gtk4_window_puts_its_padding_back_at_its_scale() {
        // Measured: a title bar's button drawn at (510, 360), told at (-6, 0).
        let content = rect(500.0, 350.0, 600.0, 300.0);
        let told = rect(-5.0, -5.0, 600.0, 300.0);
        let space = WindowSpace::of_gtk4(&content, &told).unwrap();
        let button = rect(-6.0, 0.0, 69.0, 34.0);
        assert_eq!(space.on_screen(&button), rect(504.0, 360.0, 69.0, 34.0));
        // The same at 200 %, drawn at (220, 220).
        let double = rect(200.0, 200.0, 1200.0, 600.0);
        let space = WindowSpace::of_gtk4(&double, &told).unwrap();
        assert_eq!(space.on_screen(&button), rect(208.0, 220.0, 138.0, 68.0));
        assert_eq!(space.inside(Point { x: 208.0, y: 220.0 }), (-6.0, 0.0));
        assert!(space.vague);
    }

    #[test]
    fn a_window_that_does_not_fit_has_no_space() {
        let content = rect(500.0, 350.0, 600.0, 300.0);
        let of = |told: Rect| WindowSpace::of_gtk4(&content, &told);
        assert!(of(rect(0.0, 0.0, 600.0, 300.0)).is_some());
        // Being resized, another scale per side, and a place no padding explains.
        assert_eq!(of(rect(0.0, 0.0, 580.0, 300.0)), None);
        assert_eq!(of(rect(0.0, 0.0, 300.0, 300.0)), None);
        assert_eq!(of(rect(0.0, -40.0, 600.0, 300.0)), None);
        assert_eq!(of(rect(3.0, 0.0, 600.0, 300.0)), None);
        // So small that two scales fit.
        let tiny = rect(0.0, 0.0, 2.0, 2.0);
        assert_eq!(WindowSpace::of_gtk4(&tiny, &rect(0.0, 0.0, 1.0, 1.0)), None);
    }

    #[test]
    fn a_point_near_an_edge_has_the_neighbour_around_it() {
        // Two title bar buttons as told; the first is drawn 6 to the right of that.
        let (one, two) = (rect(-6.0, 0.0, 69.0, 34.0), rect(69.0, 0.0, 68.0, 34.0));
        let only = |r: &Rect, at| places_around(at).all(|p| r.contains(p.0, p.1));
        // 3 inside the drawn right edge of the first: told as the second's or the gap's.
        assert!(!only(&one, (66.0, 17.0)) && !only(&two, (66.0, 17.0)));
        assert!(only(&one, (28.0, 17.0)));
        assert_eq!(places_around((0.0, 0.0)).count(), 8);
        assert!(places_around((0.0, 0.0)).all(|p| p.0.abs().max(p.1.abs()) == PLACE_ERROR));
    }
}
