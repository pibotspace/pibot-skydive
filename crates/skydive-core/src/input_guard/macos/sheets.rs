//! Sheets (macOS): dialogs attached to a window, such as the save panel of a document.
//!
//! A sheet has a window id of its own, but the app's window list does not hold it, so neither
//! "is it on this Space" nor "is it in front" can be answered for the sheet itself. Both are
//! answered for the window it is attached to. A sheet can carry another one (the "Go to the
//! folder" field of a save panel).
//!
//! A sheet is only ever found from a listed window of the app downwards: the window names its
//! sheets, each sheet names its own. An id no window names is a stranger's and stays refused,
//! whatever its title or process says.

use objc2_core_foundation::{CFRetained, CFType};

use super::background::{application, list, list_told, role, window_id};
use super::probe::ax_pid;
use super::secure_scan::{attribute, string_of};

type Ax = CFRetained<CFType>;

/// Sheets on sheets followed at most; a tree that names itself must not loop.
const DEPTH: usize = 6;

/// What the search needs to know of an element.
#[derive(Debug, Clone, Copy, PartialEq)]
struct About {
    pid: i32,
    /// `None` when the window server gives the element no window.
    id: Option<u32>,
    sheet: bool,
}

/// The sheets attached to `window` and to each other, a sheet before those on it. A sheet of
/// another process than `pid` is left out with everything on it.
fn attached<T>(
    window: &T,
    pid: i32,
    children: &impl Fn(&T) -> Vec<T>,
    about: &impl Fn(&T) -> About,
) -> Vec<u32> {
    fn walk<T>(
        on: &T,
        pid: i32,
        depth: usize,
        children: &impl Fn(&T) -> Vec<T>,
        about: &impl Fn(&T) -> About,
        out: &mut Vec<u32>,
    ) {
        if depth == 0 {
            return;
        }
        for child in children(on) {
            let it = about(&child);
            let Some(id) = it.id.filter(|_| it.sheet && it.pid == pid) else {
                continue;
            };
            if !out.contains(&id) {
                out.push(id);
                walk(&child, pid, depth - 1, children, about, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(window, pid, DEPTH, children, about, &mut out);
    out
}

/// The one of the app's `listed` windows that `id` is, or whose sheet it is.
fn owner<T>(
    listed: Vec<T>,
    pid: i32,
    id: u32,
    children: &impl Fn(&T) -> Vec<T>,
    about: &impl Fn(&T) -> About,
) -> Option<T> {
    // By id first: asking every window for its sheets costs a call to the app per element.
    if let Some(at) = listed.iter().position(|w| about(w).id == Some(id)) {
        return listed.into_iter().nth(at);
    }
    listed
        .into_iter()
        .filter(|w| about(w).pid == pid)
        .find(|w| attached(w, pid, children, about).contains(&id))
}

fn children(element: &Ax) -> Vec<Ax> {
    list(element, "AXChildren")
}

fn about(element: &Ax) -> About {
    let sheet = is_sheet(element);
    About {
        pid: ax_pid(element).unwrap_or_default(),
        id: window_id(element),
        sheet,
    }
}

pub(super) fn is_sheet(element: &CFType) -> bool {
    role(element) == "AXSheet"
}

/// The ids of the sheets on `window` of app `pid`; the last one takes the keyboard.
pub(super) fn sheets_on(pid: i32, window: &Ax) -> Vec<u32> {
    attached(window, pid, &children, &about)
}

/// The window in the app's list that `id` is, or that the sheet `id` is attached to.
pub(super) fn listed_window(pid: i32, id: u32) -> Option<Ax> {
    owner(
        list(&*application(pid)?, "AXWindows"),
        pid,
        id,
        &children,
        &about,
    )
}

/// What takes a click at a point of `window`: the window itself, or the last of the sheets on it.
/// While a sheet lies on a window nothing under it does, though its elements stay in the tree.
/// `None` when the sheet does not lie at the point (`holds`), or something is not told.
fn takes_clicks<T>(
    window: T,
    children: &impl Fn(&T) -> Option<Vec<T>>,
    sheet: &impl Fn(&T) -> Option<bool>,
    holds: &impl Fn(&T) -> bool,
) -> Option<T> {
    let mut top = window;
    for _ in 0..=DEPTH {
        let mut on_it = Vec::new();
        for child in children(&top)? {
            if sheet(&child)? {
                on_it.push(child);
            }
        }
        match (on_it.pop(), on_it.is_empty()) {
            (None, _) => return Some(top),
            (Some(it), true) if holds(&it) => top = it,
            _ => return None,
        }
    }
    None
}

/// The element of `window` of app `pid` to look in for what a click acts on; see [`takes_clicks`].
pub(super) fn clicked_in(pid: i32, window: Ax, holds: impl Fn(&Ax) -> bool) -> Option<Ax> {
    takes_clicks(
        window,
        &|e: &Ax| list_told(e, "AXChildren"),
        &|e: &Ax| Some(string_of(&*attribute(e, "AXRole")?)? == "AXSheet"),
        &|e: &Ax| ax_pid(e) == Some(pid) && holds(e),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: i32 = 1;

    #[derive(Debug, Clone, PartialEq)]
    struct Fake {
        about: About,
        on_it: Vec<Fake>,
    }

    fn element(pid: i32, id: u32, sheet: bool, on_it: Vec<Fake>) -> Fake {
        Fake {
            about: About {
                pid,
                id: Some(id),
                sheet,
            },
            on_it,
        }
    }

    fn found(listed: Vec<Fake>, id: u32) -> Option<u32> {
        owner(listed, APP, id, &|e: &Fake| e.on_it.clone(), &|e: &Fake| {
            e.about
        })
        .and_then(|w| w.about.id)
    }

    fn sheets(window: &Fake) -> Vec<u32> {
        attached(window, APP, &|e: &Fake| e.on_it.clone(), &|e: &Fake| {
            e.about
        })
    }

    #[test]
    fn a_sheet_leads_to_the_window_it_is_attached_to() {
        let plain = element(APP, 10, false, vec![]);
        let document = element(APP, 20, false, vec![element(APP, 21, true, vec![])]);
        let listed = vec![plain, document];
        assert_eq!(found(listed.clone(), 21), Some(20));
        assert_eq!(found(listed.clone(), 20), Some(20));
        assert_eq!(found(listed, 10), Some(10));
    }

    #[test]
    fn a_nested_sheet_leads_to_the_same_window_and_comes_last() {
        let go_to = element(APP, 22, true, vec![]);
        let panel = element(APP, 21, true, vec![go_to]);
        let document = element(APP, 20, false, vec![panel]);
        assert_eq!(sheets(&document), [21, 22]);
        assert_eq!(found(vec![document], 22), Some(20));
    }

    #[test]
    fn strangers_are_refused() {
        // Nobody names 99. 30 is attached, but no sheet. 40 is another process's sheet, and
        // what hangs on it does not count either.
        let foreign = element(7, 40, true, vec![element(APP, 41, true, vec![])]);
        let no_sheet = element(APP, 30, false, vec![element(APP, 31, true, vec![])]);
        let document = element(APP, 20, false, vec![no_sheet, foreign]);
        assert_eq!(sheets(&document), [] as [u32; 0]);
        for id in [99, 30, 31, 40, 41] {
            assert_eq!(found(vec![document.clone()], id), None, "{id}");
        }
        // A listed window of another process does not vouch for its sheet.
        let other = element(7, 50, false, vec![element(APP, 51, true, vec![])]);
        assert_eq!(found(vec![other], 51), None);
    }

    /// The id of what takes a click at a point that only the sheets `there` hold.
    fn clicked(window: Fake, there: &[u32]) -> Option<u32> {
        takes_clicks(
            window,
            &|e: &Fake| Some(e.on_it.clone()),
            // An element without an id stands for one that does not tell its role.
            &|e: &Fake| e.about.id.map(|_| e.about.sheet),
            &|e: &Fake| e.about.id.is_some_and(|id| there.contains(&id)),
        )
        .and_then(|e| e.about.id)
    }

    #[test]
    fn a_click_under_a_sheet_acts_on_nothing_there() {
        let page = element(APP, 11, false, vec![]);
        let plain = element(APP, 10, false, vec![page.clone()]);
        assert_eq!(clicked(plain, &[]), Some(10));
        let panel = element(APP, 21, true, vec![]);
        let document = element(APP, 20, false, vec![page.clone(), panel.clone()]);
        assert_eq!(clicked(document.clone(), &[21]), Some(21));
        assert_eq!(clicked(document, &[]), None);
        // The last of two on each other, and only where it lies.
        let go_to = element(APP, 22, true, vec![]);
        let under = element(APP, 21, true, vec![go_to]);
        let nested = element(APP, 20, false, vec![page.clone(), under]);
        assert_eq!(clicked(nested.clone(), &[21, 22]), Some(22));
        assert_eq!(clicked(nested, &[21]), None);
        // Two side by side: nobody knows which of them is on top.
        let twins = element(APP, 20, false, vec![panel.clone(), panel]);
        assert_eq!(clicked(twins, &[21]), None);
        let mut silent = page;
        silent.about.id = None;
        assert_eq!(clicked(element(APP, 20, false, vec![silent]), &[]), None);
    }

    #[test]
    fn a_tree_that_names_itself_ends() {
        let mut it = element(APP, 21, true, vec![]);
        for _ in 0..DEPTH * 2 {
            it = element(APP, 21, true, vec![it]);
        }
        let window = element(APP, 20, false, vec![it]);
        assert_eq!(sheets(&window), [21]);
        assert_eq!(clicked(window, &[21]), None);
    }
}
