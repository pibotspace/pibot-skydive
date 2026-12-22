//! AT-SPI check of where the keyboard focus is (Linux), for the probe's secure-input answer.
//!
//! X11 has no "secure input" state, so a password field inside an ordinary app (a browser
//! login form, a GTK dialog) is only visible through accessibility: the focused element of the
//! frontmost app, or one of its nearest parents, has the role `PASSWORD_TEXT`. The same walk
//! as Pi Bot's macOS check (Chromium focuses an inner editor of `<input type=password>`).
//!
//! Fail closed: no accessibility bus, an app that is not on it (it publishes nothing, e.g.
//! xterm), a tree too large to search or any D-Bus error all count as "unknown", which the
//! probe treats as secure. An app on the bus with no focused element (nowhere to type) is not
//! secure.

use std::collections::HashMap;
use std::time::Duration;

use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Structure, Value};

pub(crate) const ROLE_PASSWORD_TEXT: u32 = 40;
pub(crate) const STATE_FOCUSED: u32 = 12;
/// The focused element and this many parents are checked for the password role.
const PARENT_DEPTH: usize = 4;
/// Upper bound of elements visited when the app does not implement `Collection`.
const WALK_LIMIT: usize = 5000;
/// A hung app must not stall the check for long; a timeout counts as unknown.
const CALL_TIMEOUT: Duration = Duration::from_millis(800);

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COLLECTION: &str = "org.a11y.atspi.Collection";

/// What the keyboard would type into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    Secure,
    NotSecure,
    Unknown,
}

/// An element: its owner's bus name and object path.
pub(crate) type Element = (String, OwnedObjectPath);

/// `MatchRule`: states, statematch, attributes, attrmatch, roles, rolematch, interfaces,
/// interfacematch, invert.
type MatchRule = (
    Vec<i32>,
    i32,
    HashMap<String, String>,
    i32,
    Vec<i32>,
    i32,
    Vec<String>,
    i32,
    bool,
);
const MATCH_ALL: i32 = 1;
const SORT_CANONICAL: u32 = 1;

pub(crate) struct Atspi {
    conn: Connection,
}

/// Whether a state set (`GetState`: two 32-bit words) has `state`.
pub(crate) fn has_state(words: &[u32], state: u32) -> bool {
    words
        .get((state / 32) as usize)
        .is_some_and(|w| w & (1 << (state % 32)) != 0)
}

impl Atspi {
    /// Connects to the accessibility bus announced on the session bus.
    pub(crate) fn connect() -> zbus::Result<Self> {
        let session = zbus::blocking::connection::Builder::session()?
            .method_timeout(CALL_TIMEOUT)
            .build()?;
        let reply = session.call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )?;
        let address: String = reply.body().deserialize()?;
        let conn = zbus::blocking::connection::Builder::address(address.as_str())?
            .method_timeout(CALL_TIMEOUT)
            .build()?;
        Ok(Self { conn })
    }

    pub(crate) fn call<B, R>(
        &self,
        element: &Element,
        iface: &str,
        method: &str,
        body: &B,
    ) -> zbus::Result<R>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        let reply = self.conn.call_method(
            Some(element.0.as_str()),
            element.1.as_str(),
            Some(iface),
            method,
            body,
        )?;
        reply.body().deserialize()
    }

    pub(crate) fn children(&self, element: &Element) -> zbus::Result<Vec<Element>> {
        self.call(element, ACCESSIBLE, "GetChildren", &())
    }

    pub(crate) fn role(&self, element: &Element) -> zbus::Result<u32> {
        self.call(element, ACCESSIBLE, "GetRole", &())
    }

    pub(crate) fn state(&self, element: &Element) -> zbus::Result<Vec<u32>> {
        self.call(element, ACCESSIBLE, "GetState", &())
    }

    pub(crate) fn parent(&self, element: &Element) -> zbus::Result<Option<Element>> {
        let value: OwnedValue = self.call(
            element,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(ACCESSIBLE, "Parent"),
        )?;
        let structure = Structure::try_from(value)?;
        let fields = structure.into_fields();
        let (Some(Value::Str(name)), Some(Value::ObjectPath(path))) =
            (fields.first(), fields.get(1))
        else {
            return Ok(None);
        };
        // The root's parent is the null path ("/org/a11y/atspi/null").
        if path.as_str().ends_with("/null") || name.is_empty() {
            return Ok(None);
        }
        Ok(Some((
            name.to_string(),
            OwnedObjectPath::from(path.to_owned()),
        )))
    }

    fn pid_of(&self, bus_name: &str) -> zbus::Result<u32> {
        let reply = self.conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixProcessID",
            &(bus_name,),
        )?;
        reply.body().deserialize()
    }

    /// The accessible application root of process `pid`, if it publishes one.
    pub(crate) fn app_of(&self, pid: i32) -> zbus::Result<Option<Element>> {
        let desktop: Element = (REGISTRY.to_string(), OwnedObjectPath::try_from(ROOT)?);
        for app in self.children(&desktop)? {
            if self.pid_of(&app.0).ok() == u32::try_from(pid).ok() {
                return Ok(Some(app));
            }
        }
        Ok(None)
    }

    /// Focused elements under `app`: `None` when they could not be determined.
    fn focused(&self, app: &Element) -> Option<Vec<Element>> {
        let rule: MatchRule = (
            vec![1 << STATE_FOCUSED, 0],
            MATCH_ALL,
            HashMap::new(),
            MATCH_ALL,
            Vec::new(),
            MATCH_ALL,
            Vec::new(),
            MATCH_ALL,
            false,
        );
        let matched: zbus::Result<Vec<Element>> = self.call(
            app,
            COLLECTION,
            "GetMatches",
            &(rule, SORT_CANONICAL, 0i32, true),
        );
        if let Ok(found) = matched {
            return Some(found);
        }
        // Toolkits without Collection: walk the tree, bounded.
        let mut found = Vec::new();
        let mut queue = vec![app.clone()];
        let mut visited = 0;
        while let Some(element) = queue.pop() {
            visited += 1;
            if visited > WALK_LIMIT {
                return None;
            }
            if has_state(&self.state(&element).ok()?, STATE_FOCUSED) {
                found.push(element.clone());
            }
            queue.extend(self.children(&element).ok()?);
        }
        Some(found)
    }

    /// Whether the keyboard focus of process `pid` is in a password field.
    pub(crate) fn focus_of(&self, pid: i32) -> Focus {
        let Ok(Some(app)) = self.app_of(pid) else {
            return Focus::Unknown;
        };
        let Some(focused) = self.focused(&app) else {
            return Focus::Unknown;
        };
        for element in focused {
            let mut current = Some(element);
            for _ in 0..=PARENT_DEPTH {
                let Some(e) = current else { break };
                match self.role(&e) {
                    Ok(ROLE_PASSWORD_TEXT) => return Focus::Secure,
                    Ok(_) => {}
                    Err(_) => return Focus::Unknown,
                }
                current = match self.parent(&e) {
                    Ok(p) => p,
                    Err(_) => return Focus::Unknown,
                };
            }
        }
        Focus::NotSecure
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_words() {
        assert!(has_state(&[1 << 12, 0], STATE_FOCUSED));
        assert!(!has_state(&[1 << 11, 0], STATE_FOCUSED));
        assert!(has_state(&[0, 1 << 1], 33));
        assert!(!has_state(&[], STATE_FOCUSED));
    }
}
