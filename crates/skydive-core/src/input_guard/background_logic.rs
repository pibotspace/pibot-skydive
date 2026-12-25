//! Platform-independent parts of the background path on Windows and Linux: where a typed edit
//! goes in a field's value, and which item to scroll into view for a number of wheel lines.
//! They are the same rules as the macOS background injector (`macos/background.rs`), which
//! keeps its own copy for now; merging the two is left for when that file is next touched.
#![cfg_attr(target_os = "macos", allow(dead_code))]

/// A rectangle in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// One wheel line, in pixels (browsers scroll about 40 px per line at 100 %).
pub const LINE: f64 = 40.0;
/// How much of an item must lie inside its container to count as shown.
const MIN_SHOWN: f64 = 2.0;

/// `value` with UTF-16 `range` (start, length) replaced by `insert`, and the caret after it.
/// (Linux edits through EditableText, which splices itself.)
#[cfg_attr(not(windows), allow(dead_code))]
pub fn splice(value: &str, range: (usize, usize), insert: &str) -> (String, usize) {
    let units: Vec<u16> = value.encode_utf16().collect();
    let start = range.0.min(units.len());
    let end = range.0.saturating_add(range.1).min(units.len()).max(start);
    let added: Vec<u16> = insert.encode_utf16().collect();
    let mut out = units[..start].to_vec();
    out.extend_from_slice(&added);
    out.extend_from_slice(&units[end..]);
    (String::from_utf16_lossy(&out), start + added.len())
}

/// The range an edit replaces: the selection, or with none, `back` units before the caret and
/// `forward` units after it.
pub fn edit_range(
    selected: (usize, usize),
    length: usize,
    back: usize,
    forward: usize,
) -> (usize, usize) {
    if selected.1 > 0 {
        return selected;
    }
    let caret = selected.0.min(length);
    let start = caret.saturating_sub(back);
    (start, caret - start + forward.min(length - caret))
}

/// Which of `items` (frame, is a leaf; in tree order) to make visible so that about `lines`
/// wheel lines of `line` pixels each of the content of `container` scroll into view along one axis; positive moves
/// toward the end. `None`: nothing lies past that edge.
///
/// Positions, not geometry: browsers report items scrolled out of view as empty or clipped
/// frames, so how far away a hidden item is shows only in its place in the tree. The pitch
/// between items comes from the visible ones.
pub fn scroll_mark(
    container: Rect,
    items: &[(Rect, bool)],
    vertical: bool,
    lines: i32,
    line: f64,
) -> Option<usize> {
    let (start, end) = if vertical {
        (container.y, container.y + container.height)
    } else {
        (container.x, container.x + container.width)
    };
    let span = |f: &Rect| {
        if vertical {
            (f.y, f.y + f.height)
        } else {
            (f.x, f.x + f.width)
        }
    };
    let leaves: Vec<(usize, Rect)> = items
        .iter()
        .enumerate()
        .filter(|(_, (_, leaf))| *leaf)
        .map(|(i, (f, _))| (i, *f))
        .collect();
    let shown: Vec<usize> = (0..leaves.len())
        .filter(|&k| {
            let f = leaves[k].1;
            let (a, b) = span(&f);
            f.width > 0.0 && f.height > 0.0 && b.min(end) - a.max(start) >= MIN_SHOWN
        })
        .collect();
    let (&first, &last) = (shown.first()?, shown.last()?);
    let mut gaps: Vec<f64> = shown
        .windows(2)
        .map(|w| span(&leaves[w[1]].1).0 - span(&leaves[w[0]].1).0)
        .filter(|g| *g > 0.5)
        .collect();
    gaps.sort_by(f64::total_cmp);
    let pitch = gaps
        .get(gaps.len() / 2)
        .copied()
        .unwrap_or_else(|| {
            let (a, b) = span(&leaves[first].1);
            b - a
        })
        .max(1.0);
    let steps = ((f64::from(lines.unsigned_abs()) * line / pitch).ceil() as usize).max(1);
    let k = if lines > 0 {
        if last + 1 >= leaves.len() {
            return None;
        }
        (last + steps).min(leaves.len() - 1)
    } else {
        if first == 0 {
            return None;
        }
        first.saturating_sub(steps)
    };
    Some(leaves[k].0)
}

/// Where along the slider `frame` the point (`x`, `y`) lies, as a value between `min` and `max`
/// (horizontal sliders left to right, vertical ones bottom to top).
pub fn slider_value(frame: Rect, x: f64, y: f64, min: f64, max: f64) -> f64 {
    let fraction = if frame.width >= frame.height {
        (x - frame.x) / frame.width
    } else {
        1.0 - (y - frame.y) / frame.height
    };
    min + (max - min) * fraction.clamp(0.0, 1.0)
}

/// `WS_CAPTION`, which is two style bits: a border alone or a dialog frame alone is no title bar.
const CAPTION: u32 = 0x00C0_0000;

/// Whether a top-level window is one of its own to the person, though it belongs to the window
/// `meant` (`owners`: its owner, that one's owner, and so on): a dialog or a tool window has a
/// title bar. The list of a combo box, a menu and a tooltip are windows as well, but parts of what
/// they belong to, and have none. A title says nothing: some popups carry one nobody sees.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn stands_alone(owners: &[u32], meant: u32, style: u32) -> bool {
    owners.contains(&meant) && style & CAPTION == CAPTION
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect {
            x,
            y,
            width: w,
            height: h,
        }
    }

    /// 20 rows of 40 px in tree order in a 100 px tall list scrolled `scrolled` px: rows below
    /// the view are empty at the list's far corner, rows above it 1 px slivers on its top edge.
    fn clipped_rows(list: Rect, scrolled: f64) -> Vec<(Rect, bool)> {
        (0..20)
            .map(|i| {
                let top = list.y + f64::from(i) * 40.0 - scrolled;
                let (a, b) = (top.max(list.y), (top + 40.0).min(list.y + list.height));
                let r = if b > a {
                    f(list.x, a, list.width, b - a)
                } else if top < list.y {
                    f(list.x, list.y, list.width, 1.0)
                } else {
                    f(list.x + list.width, list.y + list.height, 0.0, 0.0)
                };
                (r, true)
            })
            .collect()
    }

    #[test]
    fn splice_inserts_replaces_and_deletes() {
        assert_eq!(
            splice("hello", (5, 0), " you"),
            ("hello you".to_string(), 9)
        );
        assert_eq!(splice("hello", (0, 5), "new"), ("new".to_string(), 3));
        assert_eq!(splice("abc", (2, 1), ""), ("ab".to_string(), 2));
        assert_eq!(splice("a😀b", (1, 2), ""), ("ab".to_string(), 1));
        assert_eq!(splice("中文", (9, 0), "!"), ("中文!".to_string(), 3));
    }

    #[test]
    fn edit_range_uses_the_selection_or_the_caret() {
        assert_eq!(edit_range((2, 3), 10, 1, 0), (2, 3));
        assert_eq!(edit_range((5, 0), 10, 1, 0), (4, 1));
        assert_eq!(edit_range((0, 0), 10, 1, 0), (0, 0));
        assert_eq!(edit_range((10, 0), 10, 0, 1), (10, 0));
        assert_eq!(edit_range((3, 0), 10, 0, 1), (3, 1));
        assert_eq!(edit_range((50, 0), 10, 0, 0), (10, 0));
    }

    #[test]
    fn scroll_mark_counts_items_past_the_last_visible_one() {
        let list = f(0.0, 0.0, 300.0, 100.0);
        let rows = clipped_rows(list, 0.0);
        assert_eq!(scroll_mark(list, &rows, true, 2, LINE), Some(4));
        assert_eq!(scroll_mark(list, &rows, true, 100, LINE), Some(19));
        assert_eq!(scroll_mark(list, &rows, true, -1, LINE), None);
        let rows = clipped_rows(list, 400.0);
        assert_eq!(scroll_mark(list, &rows, true, -3, LINE), Some(7));
        let rows = clipped_rows(list, 700.0);
        assert_eq!(scroll_mark(list, &rows, true, 1, LINE), None);
    }

    #[test]
    fn slider_value_follows_the_point() {
        let s = f(100.0, 0.0, 400.0, 20.0);
        assert_eq!(slider_value(s, 340.0, 10.0, 0.0, 100.0), 60.0);
        assert_eq!(slider_value(s, 0.0, 10.0, 0.0, 100.0), 0.0);
        assert_eq!(slider_value(s, 900.0, 10.0, 0.0, 100.0), 100.0);
        let v = f(0.0, 0.0, 20.0, 200.0);
        assert_eq!(slider_value(v, 10.0, 50.0, 0.0, 100.0), 75.0);
    }

    #[test]
    fn rect_containment() {
        let r = f(10.0, 10.0, 5.0, 5.0);
        assert!(r.contains(10.0, 14.9));
        assert!(!r.contains(15.0, 12.0));
    }

    #[test]
    fn only_an_owned_window_with_a_title_bar_stands_alone() {
        // Styles as read from the windows of a program.
        const DIALOG: u32 = 0x16CB_0000;
        const COMBO_LIST: u32 = 0x5480_8041;
        const MENU: u32 = 0x9600_0000;
        const DIALOG_FRAME: u32 = 0x9040_0000;
        let (main, dialog) = (1, 2);
        assert!(stands_alone(&[main], main, DIALOG));
        // A dialog that a dialog opened.
        assert!(stands_alone(&[dialog, main], main, DIALOG));
        // The list of a combo box has no owner there; elsewhere it may have one.
        assert!(!stands_alone(&[], main, COMBO_LIST));
        for style in [COMBO_LIST, MENU, DIALOG_FRAME] {
            assert!(!stands_alone(&[main], main, style));
        }
        // The window meant itself, or another main window of the app; the dialog, when it is meant.
        assert!(!stands_alone(&[], main, DIALOG));
        assert!(!stands_alone(&[main], dialog, DIALOG));
    }
}
