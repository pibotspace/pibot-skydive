//! The program as a host uses it. Nothing here starts the listener or sends input.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

/// Sends `lines`, closes stdin and returns the answers.
fn ask(lines: &[&str]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_skydive"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for line in lines {
        writeln!(stdin, "{line}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn answers_carry_the_id_and_the_result() {
    let answers = ask(&[
        r#"{"id":1,"method":"version"}"#,
        "",
        r#"{"id":"b","method":"setGrantedPids","params":[[1,2]]}"#,
        r#"{"id":3,"method":"trip","params":["voice"]}"#,
        r#"{"id":4,"method":"state"}"#,
    ]);
    assert_eq!(
        answers,
        [
            json!({ "id": 1, "result": skydive_core::version() }),
            json!({ "id": "b", "result": null }),
            json!({ "id": 3, "result": true }),
            json!({ "id": 4, "result": "voice" }),
        ]
    );
}

#[test]
fn a_bad_request_is_answered_and_does_not_end_the_program() {
    let answers = ask(&[
        "nonsense",
        r#"{"id":1,"method":"launch"}"#,
        r#"{"id":2,"method":"setGrantedPids"}"#,
        r#"{"id":3,"method":"setGrantedPids","params":["all"]}"#,
        r#"{"id":4,"method":"runBatch","params":[[{"type":"wait","ms":1}]]}"#,
        r#"{"id":5,"method":"runBatch","params":[[{"type":"launch"}]]}"#,
        r#"{"id":6,"method":"state"}"#,
    ]);
    let errors: Vec<&str> = answers.iter().filter_map(|a| a["error"].as_str()).collect();
    assert!(errors[0].starts_with("invalid request: "));
    assert_eq!(errors[1], "unknown method: launch");
    assert_eq!(errors[2], "expected 1 parameter(s), got 0");
    assert!(errors[3].starts_with("invalid parameter: "));
    assert_eq!(errors[4], "listener not running: call start() first");
    assert!(errors[5].starts_with("protocol error: "));
    assert_eq!(answers[6], json!({ "id": 6, "result": "armed" }));
}

#[test]
fn closing_stdin_ends_a_wait_and_the_program() {
    let started = std::time::Instant::now();
    let answers = ask(&[r#"{"id":1,"method":"waitForTrip","params":[60000]}"#]);
    assert_eq!(answers, [json!({ "id": 1, "result": "host_stop" })]);
    assert!(started.elapsed().as_secs() < 10);
}

#[test]
fn calls_of_the_node_module_are_all_there() {
    let answers = ask(&[
        r#"{"id":1,"method":"beginOwnInput","params":[100]}"#,
        r#"{"id":2,"method":"endOwnInput"}"#,
        r#"{"id":3,"method":"runBackgroundBatch","params":[1,1,[]]}"#,
        r#"{"id":4,"method":"runBackgroundBatch","params":[1,1,[],{"frame":{}}]}"#,
        r#"{"id":5,"method":"runBackgroundBatch","params":[1,1]}"#,
        r#"{"id":6,"method":"runBatchInWindow","params":[1,[{"type":"wait","ms":1}],5]}"#,
        r#"{"id":7,"method":"runBorrowedBatch","params":[1,1,[]]}"#,
        r#"{"id":8,"method":"stats"}"#,
    ]);
    assert_eq!(answers[0], json!({ "id": 1, "result": null }));
    assert_eq!(answers[1], json!({ "id": 2, "result": null }));
    let error = |i: usize| answers[i]["error"].as_str().unwrap();
    let not_started = "listener not running: call start() first";
    assert_eq!(error(2), not_started);
    assert_eq!(error(3), "protocol error: the meant element is malformed");
    assert_eq!(error(4), "expected 3 to 4 parameters, got 2");
    let typing = if cfg!(windows) {
        "protocol error: only text goes on in a window"
    } else {
        "unsupported on this platform: typing in a window"
    };
    assert_eq!(error(5), typing);
    assert_eq!(error(6), not_started);
    let off = json!({
        "listening": false, "eventsSeen": 0, "selfInjectedSeen": 0, "reenableCount": 0,
    });
    assert_eq!(answers[7]["result"], off);
}

/// Refused before the sound output is touched.
#[test]
fn a_wrong_volume_changes_nothing() {
    for (options, why) in [
        (r#"{"volume":0.5}"#, "expected a whole number from 0 to 100"),
        ("{}", "nothing to change"),
    ] {
        let line = format!(r#"{{"id":1,"method":"setSoundOutput","params":[{options}]}}"#);
        let error = format!("levels_invalid: invalid: {why}");
        assert_eq!(ask(&[&line]), [json!({ "id": 1, "error": error })]);
    }
}

#[test]
fn wrong_capture_requests_start_nothing() {
    let target = if cfg!(target_os = "macos") {
        r#""pids":[]"#
    } else {
        r#""window":1"#
    };
    let fast = format!(r#"{{"id":1,"method":"startCapture","params":[{{{target},"fps":61}}]}}"#);
    let answers = ask(&[
        &fast,
        r#"{"id":2,"method":"snapshot","params":[1]}"#,
        r#"{"id":3,"method":"stopCapture","params":[0]}"#,
    ]);
    let errors: Vec<&str> = answers.iter().filter_map(|a| a["error"].as_str()).collect();
    assert_eq!(
        errors,
        [
            "fps must be between 1 and 60",
            "unknown capture session: 1",
            "unknown capture session: 0",
        ]
    );
}
