//! 宿主（Pi Bot / JS）与 Rust 核心之间的 JSON 协议：动作批解析与执行报告序列化。

use serde_json::{json, Value};
use skydive_core::input_guard::{
    Action, BatchOutcome, BatchReport, Modifiers, MouseButton, Point, TripReason,
};
use skydive_core::protocol::{parse_actions, parse_trip_reason, report_json, trip_reason_name};
use skydive_core::Error;
use std::time::Duration;

fn pt(x: f64, y: f64) -> Point {
    Point { x, y }
}

fn protocol_err(json: &str) -> String {
    match parse_actions(json) {
        Err(Error::Protocol(msg)) => msg,
        other => panic!("expected Protocol error, got {other:?}"),
    }
}

#[test]
fn parses_every_action_kind() {
    let input = json!([
        {"type": "move", "x": 1.0, "y": 2.0},
        {"type": "click", "x": 3.0, "y": 4.0},
        {"type": "click", "x": 3.0, "y": 4.0, "button": "right", "count": 2},
        {"type": "drag", "from": {"x": 0.0, "y": 0.0}, "to": {"x": 10.0, "y": 5.0}},
        {"type": "drag", "from": {"x": 0.0, "y": 0.0}, "to": {"x": 1.0, "y": 1.0}, "button": "middle"},
        {"type": "scroll", "x": 5.0, "y": 6.0, "dy": 3},
        {"type": "key", "key": "Enter"},
        {"type": "key", "key": "c", "modifiers": {"meta": true}},
        {"type": "type", "text": "你好"},
        {"type": "wait", "ms": 150}
    ])
    .to_string();
    let actions = parse_actions(&input).expect("valid batch");
    assert_eq!(
        actions,
        vec![
            Action::MoveTo(pt(1.0, 2.0)),
            Action::Click {
                at: pt(3.0, 4.0),
                button: MouseButton::Left,
                count: 1
            },
            Action::Click {
                at: pt(3.0, 4.0),
                button: MouseButton::Right,
                count: 2
            },
            Action::Drag {
                from: pt(0.0, 0.0),
                to: pt(10.0, 5.0),
                button: MouseButton::Left
            },
            Action::Drag {
                from: pt(0.0, 0.0),
                to: pt(1.0, 1.0),
                button: MouseButton::Middle
            },
            Action::Scroll {
                at: pt(5.0, 6.0),
                dx: 0,
                dy: 3
            },
            Action::Key {
                key: "Enter".to_string(),
                modifiers: Modifiers::default()
            },
            Action::Key {
                key: "c".to_string(),
                modifiers: Modifiers {
                    meta: true,
                    ..Modifiers::default()
                }
            },
            Action::TypeText("你好".to_string()),
            Action::Wait(Duration::from_millis(150)),
        ]
    );
}

#[test]
fn empty_batch_is_valid() {
    assert_eq!(parse_actions("[]").unwrap(), Vec::<Action>::new());
}

#[test]
fn rejects_malformed_input() {
    assert!(protocol_err("not json").starts_with("invalid action batch: "));
    assert!(protocol_err(r#"{"type":"move","x":1,"y":2}"#).starts_with("invalid action batch: "));
    assert!(
        protocol_err(r#"[{"type":"teleport","x":1,"y":2}]"#).starts_with("invalid action batch: ")
    );
    assert!(protocol_err(r#"[{"type":"move","x":1}]"#).starts_with("invalid action batch: "));
    assert!(
        protocol_err(r#"[{"type":"click","x":1,"y":2,"button":"side"}]"#)
            .starts_with("invalid action batch: ")
    );
    assert!(
        protocol_err(r#"[{"type":"move","x":1,"y":2,"extra":true}]"#)
            .starts_with("invalid action batch: "),
        "unknown fields must be rejected"
    );
}

#[test]
fn validates_ranges() {
    assert_eq!(
        protocol_err(r#"[{"type":"move","x":1,"y":2},{"type":"click","x":1,"y":2,"count":0}]"#),
        "action 1: click count must be 1..=3"
    );
    assert_eq!(
        protocol_err(r#"[{"type":"click","x":1,"y":2,"count":4}]"#),
        "action 0: click count must be 1..=3"
    );
    assert_eq!(
        protocol_err(r#"[{"type":"wait","ms":60001}]"#),
        "action 0: wait must be at most 60000 ms"
    );
    assert_eq!(
        protocol_err(r#"[{"type":"key","key":""}]"#),
        "action 0: key must not be empty"
    );
}

fn report(executed: usize, total: usize, outcome: BatchOutcome) -> Value {
    let text = report_json(&BatchReport {
        executed,
        total,
        outcome,
        note: None,
    });
    serde_json::from_str(&text).expect("report_json must produce valid JSON")
}

#[test]
fn serializes_reports() {
    assert_eq!(
        report(3, 3, BatchOutcome::Completed),
        json!({"executed": 3, "total": 3, "outcome": "completed"})
    );
    assert_eq!(
        report(1, 3, BatchOutcome::Tripped(TripReason::UserInput)),
        json!({"executed": 1, "total": 3, "outcome": "tripped", "reason": "user_input"})
    );
    assert_eq!(
        report(
            2,
            3,
            BatchOutcome::Failed {
                index: 2,
                error: Error::PolicyDenied("pid 7 not granted".to_string())
            }
        ),
        json!({
            "executed": 2, "total": 3, "outcome": "failed",
            "index": 2, "error": "policy denied: pid 7 not granted"
        })
    );
}

#[test]
fn trip_reason_names_round_trip() {
    for (reason, name) in [
        (TripReason::UserInput, "user_input"),
        (TripReason::Voice, "voice"),
        (TripReason::HostStop, "host_stop"),
    ] {
        assert_eq!(trip_reason_name(reason), name);
        assert_eq!(parse_trip_reason(name).unwrap(), reason);
    }
    match parse_trip_reason("bored") {
        Err(Error::Protocol(msg)) => assert_eq!(msg, "unknown trip reason: bored"),
        other => panic!("expected Protocol error, got {other:?}"),
    }
}
