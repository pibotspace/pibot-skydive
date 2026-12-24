//! What the host says about the element a background batch is for. The engine finds elements by
//! a point or by the app's own keyboard focus, and either can be a neighbour: the host and a
//! toolkit may count positions from different corners, and a click on a field does not always
//! move the focus there.

use super::Rect;
use crate::{Error, Result};

/// The element the host means with a background batch, as it read it.
#[derive(Clone)]
pub struct Meant {
    /// Its rectangle on the screen.
    pub frame: Rect,
    /// The text it held (compared on Linux only); left out when it is not known.
    pub text: Option<String>,
    /// Whether it is a password field; left out when it is not known.
    pub password: Option<bool>,
    /// Whether text goes over what is selected in it: the host selected that itself. If not, the
    /// text goes behind the selection. Left out, a click that gives the field the focus ends it.
    pub replace: Option<bool>,
}

impl Meant {
    /// Reads `{"frame":{"x","y","width","height"},"text"?,"password"?,"replace"?}`.
    pub fn from_json(json: &str) -> Result<Self> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Frame {
            x: f64,
            y: f64,
            width: f64,
            height: f64,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            frame: Frame,
            text: Option<String>,
            password: Option<bool>,
            replace: Option<bool>,
        }
        // The parser's own message can quote the text.
        let wire: Wire = serde_json::from_str(json)
            .map_err(|_| Error::Protocol("the meant element is malformed".to_string()))?;
        Ok(Self {
            frame: Rect {
                x: wire.frame.x,
                y: wire.frame.y,
                width: wire.frame.width,
                height: wire.frame.height,
            },
            text: wire.text,
            password: wire.password,
            replace: wire.replace,
        })
    }

    /// Refuses a field that is not this one, before it is touched. `around` holds its rectangle
    /// and those of its ancestors: a combo box or a spin button is named for the field inside it.
    pub(crate) fn check(&self, around: &[Rect], password: bool) -> Result<()> {
        if self.password.is_some_and(|p| p != password)
            || !around.iter().any(|r| same_place(r, &self.frame))
        {
            return Err(Error::NeedsForeground(NOT_THE_MEANT.to_string()));
        }
        Ok(())
    }
}

/// Without the text, which is the person's.
impl std::fmt::Debug for Meant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Meant")
            .field("frame", &self.frame)
            .field("password", &self.password)
            .field("replace", &self.replace)
            .finish_non_exhaustive()
    }
}

/// How far two readings of one rectangle may lie apart; less than the gap between two fields.
pub(crate) const FRAME_SLACK: f64 = 3.0;
/// Nothing was touched: the element at the point is another one than the host means.
pub(crate) const NOT_THE_MEANT: &str = "the element at that point is not the one that was meant";
/// Nothing was touched: the host has to read the field again.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const TEXT_CHANGED: &str = "the field holds another text than when it was read";

/// The selection (start, length) an edit starts from: one the host did not make (`replace` is
/// false) counts as a caret at its end, so that the text goes behind it and takes nothing away.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn typed_over(selected: (usize, usize), replace: Option<bool>) -> (usize, usize) {
    if replace == Some(false) {
        (selected.0.saturating_add(selected.1), 0)
    } else {
        selected
    }
}

/// Whether two rectangles are one element's, read twice.
pub(crate) fn same_place(a: &Rect, b: &Rect) -> bool {
    [a.x - b.x, a.y - b.y, a.width - b.width, a.height - b.height]
        .iter()
        .all(|d| d.abs() <= FRAME_SLACK)
}

/// Whether `now` can be the field that was at `was`, with more or fewer lines of text since: it
/// grows down, or up where it stands at the bottom of its window.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn same_or_grown(was: &Rect, now: &Rect) -> bool {
    let near = |a: f64, b: f64| (a - b).abs() <= FRAME_SLACK;
    near(was.x, now.x)
        && near(was.width, now.width)
        && (near(was.y, now.y) || near(was.y + was.height, now.y + now.height))
}

#[cfg(test)]
mod tests {
    use super::{same_or_grown, same_place, typed_over, Meant};
    use crate::input_guard::Rect;

    #[test]
    fn a_neighbour_is_not_the_same_place() {
        let at = |x, y| Rect {
            x,
            y,
            width: 300.0,
            height: 34.0,
        };
        assert!(same_place(&at(80.0, 120.0), &at(80.0, 120.0)));
        assert!(same_place(&at(80.0, 120.0), &at(81.0, 118.0)));
        // The next field below, and the same row one shadow edge away.
        assert!(!same_place(&at(80.0, 120.0), &at(80.0, 162.0)));
        assert!(!same_place(&at(80.0, 120.0), &at(104.0, 120.0)));
    }

    #[test]
    fn a_selection_the_host_did_not_make_is_not_typed_over() {
        let all = (2, 6);
        assert_eq!(typed_over(all, Some(true)), all);
        assert_eq!(typed_over(all, None), all);
        assert_eq!(typed_over(all, Some(false)), (8, 0));
        assert_eq!(typed_over((5, 0), Some(false)), (5, 0));
    }

    #[test]
    fn what_is_meant_shows_no_text_in_a_log() {
        let meant = Meant {
            frame: Rect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            text: Some("private words".to_string()),
            password: None,
            replace: None,
        };
        assert!(!format!("{meant:?}").contains("private"));
    }

    #[test]
    fn a_malformed_element_is_refused_without_its_text() {
        let frame = r#""frame":{"x":1,"y":2,"width":3,"height":4}"#;
        let meant = Meant::from_json(&format!(r#"{{{frame},"text":"a"}}"#)).unwrap();
        assert_eq!((meant.frame.y, meant.text.as_deref()), (2.0, Some("a")));
        assert_eq!((meant.password, meant.replace), (None, None));
        let over = Meant::from_json(&format!(r#"{{{frame},"replace":false}}"#)).unwrap();
        assert_eq!(over.replace, Some(false));
        let error = Meant::from_json(&format!(r#"{{{frame},"password":"private words"}}"#));
        assert!(!error.unwrap_err().to_string().contains("private"));
    }

    #[test]
    fn a_field_inside_the_meant_element_is_the_meant_one() {
        let at = |x, width| Rect {
            x,
            y: 10.0,
            width,
            height: 30.0,
        };
        let meant = Meant {
            frame: at(10.0, 200.0),
            text: None,
            password: None,
            replace: None,
        };
        // The entry of a combo box, and one that lies in nothing of that place.
        assert!(meant
            .check(&[at(12.0, 170.0), at(10.0, 200.0)], false)
            .is_ok());
        assert!(meant
            .check(&[at(12.0, 170.0), at(0.0, 900.0)], false)
            .is_err());
        let open = Meant {
            password: Some(false),
            ..meant
        };
        assert!(open.check(&[at(10.0, 200.0)], true).is_err());
    }

    #[test]
    fn a_field_may_have_grown_but_not_moved() {
        let at = |y, height| Rect {
            x: 10.0,
            y,
            width: 200.0,
            height,
        };
        assert!(same_or_grown(&at(100.0, 30.0), &at(100.0, 90.0)));
        assert!(same_or_grown(&at(100.0, 30.0), &at(40.0, 90.0)));
        assert!(!same_or_grown(&at(100.0, 30.0), &at(92.0, 30.0)));
    }
}
