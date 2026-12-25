//! `skydive`: the engine for hosts in any language, as a child process that speaks JSON, one
//! message per line.
//!
//! ```text
//! request  {"id":1,"method":"runBatch","params":[[{"type":"wait","ms":10}]]}
//! answer   {"id":1,"result":{"executed":1,"total":1,"outcome":"completed"}}
//!          {"id":1,"error":"..."}
//! ```
//!
//! Methods and parameters are those of the Node module, except that actions and the element meant
//! are JSON and not text, and reports are objects. Captures have a number in place of an object
//! (see `capture.rs`): `startCapture(options, frames?)`, then `captureInfo`, `updateCapture`,
//! `snapshot`, `snapshotImage` and `stopCapture` with that number first. Pixels and pictures are
//! Base64.
//!
//! Requests are taken in order. Batches, `waitForTrip`, snapshots and other calls that wait then
//! run on their own threads, so `trip` reaches a batch that is still running, and answers can
//! arrive out of order: match them by `id`. When stdin closes, the engine and the captures stop, a
//! batch in flight ends (the foreground it borrowed is given back) and the program exits.
//!
//! Arguments are the pids of the host's own overlay windows.

mod capture;
mod output;

use std::io::BufRead;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitCode;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use capture::Captures;
use output::{Line, Output};
use skydive_core::engine::{self, Engine, WantedWindow};
use skydive_core::input_guard::Rect;
use skydive_core::levels::{percent, sound, LevelError};
use skydive_core::protocol::{parse_trip_reason, trip_reason_name};

const USAGE: &str = "usage: skydive [overlay pid...]
Reads one JSON request per line from stdin and answers on stdout.";

/// How long the work in hand may take to end, and its answers to be read, once stdin has closed.
const END_WITHIN: Duration = Duration::from_secs(3);

type Answer = Result<Value, String>;

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Vec<Value>,
}

/// What a request leads to: an answer now, or work that must not hold up the next request.
enum Reply {
    Now(Value),
    Later(Box<dyn FnOnce() -> Answer + Send>),
}

impl Reply {
    fn later(work: impl FnOnce() -> Answer + Send + 'static) -> Self {
        Self::Later(Box::new(work))
    }
}

/// What the requests act on.
struct Host {
    engine: Engine,
    captures: Captures,
    out: Output,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Ok(overlays) = args.iter().map(|arg| arg.parse()).collect() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let (out, writer) = Output::start();
    let mut host = Host {
        engine: Engine::new(overlays),
        captures: Captures::default(),
        out: out.clone(),
    };
    let mut running: Vec<JoinHandle<()>> = Vec::new();
    for line in std::io::stdin().lock().split(b'\n') {
        let Ok(line) = line else { break };
        if line.trim_ascii().is_empty() {
            continue;
        }
        running.retain(|thread| !thread.is_finished());
        let request: Request = match serde_json::from_slice(&line) {
            Ok(request) => request,
            Err(error) => {
                out.answer(Value::Null, Err(format!("invalid request: {error}")));
                continue;
            }
        };
        match handle(&mut host, &request.method, request.params) {
            Ok(Reply::Now(value)) => out.answer(request.id, Ok(value)),
            Ok(Reply::Later(work)) => {
                let out = out.clone();
                running.push(thread::spawn(move || {
                    // The host waits for this id: answer it even if the work panics.
                    let answer = catch_unwind(AssertUnwindSafe(work))
                        .unwrap_or_else(|_| Err("internal error".to_string()));
                    out.answer(request.id, answer);
                }));
            }
            Err(error) => out.answer(request.id, Err(error)),
        }
    }
    host.engine.stop();
    host.captures.stop_all();
    let deadline = Instant::now() + END_WITHIN;
    let wait = |threads: &[JoinHandle<()>]| {
        while threads.iter().any(|thread| !thread.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    };
    wait(&running);
    out.send(Line::End);
    wait(&[writer]);
    ExitCode::SUCCESS
}

fn handle(host: &mut Host, method: &str, params: Vec<Value>) -> Result<Reply, String> {
    let Host {
        engine,
        captures,
        out,
    } = host;
    let now = |value: Value| Ok(Reply::Now(value));
    match method {
        "version" => {
            let [] = take(params, 0)?;
            now(json!(skydive_core::version()))
        }
        "permissions" => {
            let [] = take(params, 0)?;
            let state = engine::permissions();
            now(json!({
                "inputMonitoring": state.input_monitoring,
                "postEvents": state.post_events,
            }))
        }
        "requestInputMonitoring" => {
            let [] = take(params, 0)?;
            now(json!(engine::request_input_monitoring()))
        }
        "requestPostEvents" => {
            let [] = take(params, 0)?;
            now(json!(engine::request_post_events()))
        }
        "backgroundWindows" => {
            let [pid] = take(params, 0)?;
            let windows = engine::background_windows(read(pid)?);
            now(windows.into_iter().map(window_json).collect())
        }
        "start" => {
            let [] = take(params, 0)?;
            engine.start().map_err(text)?;
            now(Value::Null)
        }
        "stop" => {
            let [] = take(params, 0)?;
            engine.stop();
            now(Value::Null)
        }
        "setGrantedPids" => {
            let [pids] = take(params, 0)?;
            engine.set_granted_pids(read::<Vec<i32>>(pids)?);
            now(Value::Null)
        }
        "runBatch" => {
            let [actions] = take(params, 0)?;
            batch(engine.batch(&actions.to_string()))
        }
        "runBackgroundBatch" => {
            let [pid, window, actions, meant] = take(params, 1)?;
            let meant = (!meant.is_null()).then(|| meant.to_string());
            batch(engine.background_batch(
                read(pid)?,
                read(window)?,
                &actions.to_string(),
                meant.as_deref(),
            ))
        }
        "runBatchInWindow" => {
            let [window, actions, pace] = take(params, 1)?;
            let pace = read::<Option<u32>>(pace)?.map(ms);
            batch(engine.batch_in_window(read(window)?, &actions.to_string(), pace))
        }
        "beginOwnInput" => {
            let [limit] = take(params, 0)?;
            engine.begin_own_input(ms(read(limit)?));
            now(Value::Null)
        }
        "endOwnInput" => {
            let [] = take(params, 0)?;
            engine.end_own_input();
            now(Value::Null)
        }
        "runBorrowedBatch" => {
            let [pid, window, actions] = take(params, 0)?;
            batch(engine.borrowed_batch(read(pid)?, read(window)?, &actions.to_string()))
        }
        "waitForTrip" => {
            let [timeout] = take(params, 0)?;
            let timeout = ms(read(timeout)?);
            let fuse = engine.fuse().clone();
            Ok(Reply::later(move || {
                Ok(json!(fuse.wait_for_trip(timeout).map(trip_reason_name)))
            }))
        }
        "trip" => {
            let [reason] = take(params, 0)?;
            let reason = parse_trip_reason(&read::<String>(reason)?).map_err(text)?;
            now(json!(engine.trip(reason)))
        }
        "reset" => {
            let [] = take(params, 0)?;
            now(json!(engine.reset()))
        }
        "state" => {
            let [] = take(params, 0)?;
            now(json!(engine.state()))
        }
        "stats" => {
            let [] = take(params, 0)?;
            let stats = engine.stats();
            let mut out = json!({
                "listening": stats.listening,
                "eventsSeen": stats.events_seen,
                "selfInjectedSeen": stats.self_injected_seen,
                "reenableCount": stats.reenable_count,
            });
            if let Some(idle) = stats.human_idle {
                out["humanIdleMs"] = json!(idle.as_secs_f64() * 1000.0);
            }
            now(out)
        }
        "secureFrames" => {
            let [pid, window, max_nodes, budget] = take(params, 0)?;
            let window = read::<Option<ScanWindow>>(window)?.map(|w| WantedWindow {
                title: w.title,
                bounds: w.bounds.map(|b| Rect {
                    x: b.x,
                    y: b.y,
                    width: b.width,
                    height: b.height,
                }),
                id: w.id,
            });
            let (pid, max_nodes, budget) = (read(pid)?, read(max_nodes)?, ms(read(budget)?));
            Ok(Reply::later(move || {
                let found =
                    engine::secure_frames(pid, window.as_ref(), max_nodes, budget).map_err(text)?;
                Ok(json!({
                    "frames": found.frames.into_iter().map(rect).collect::<Vec<_>>(),
                    "complete": found.complete,
                    "timing": {
                        "windowMs": found.window_ms,
                        "attributesMs": found.attributes_ms,
                        "queueMs": found.queue_ms,
                    },
                }))
            }))
        }
        "soundOutput" => {
            let [] = take(params, 0)?;
            Ok(Reply::later(|| {
                sound::output().map(output_json).map_err(level)
            }))
        }
        "setSoundOutput" => {
            let [options] = take(params, 0)?;
            let options: SoundOptions = read(options)?;
            Ok(Reply::later(move || {
                let volume = options.volume.map(percent).transpose().map_err(level)?;
                let change = sound::set_output(volume, options.muted).map_err(level)?;
                Ok(json!({
                    "before": output_json(change.before),
                    "after": output_json(change.after),
                }))
            }))
        }
        "screenCapturePermission" => {
            let [] = take(params, 0)?;
            #[cfg(target_os = "macos")]
            let granted = skydive_core::capture::screen_capture_permission();
            #[cfg(not(target_os = "macos"))]
            let granted = skydive_core::capture::capture_supported();
            now(json!(granted))
        }
        "requestScreenCapture" => {
            let [] = take(params, 0)?;
            #[cfg(target_os = "macos")]
            let granted = skydive_core::capture::request_screen_capture();
            #[cfg(not(target_os = "macos"))]
            let granted = skydive_core::capture::capture_supported();
            now(json!(granted))
        }
        #[cfg(target_os = "macos")]
        "displayAt" => {
            let [x, y] = take(params, 0)?;
            now(json!(skydive_core::capture::display_at(read(x)?, read(y)?)))
        }
        "startCapture" => {
            let [options, frames] = take(params, 1)?;
            let frames = read::<Option<bool>>(frames)?.unwrap_or(false);
            captures.start(options, frames, out).map(Reply::Now)
        }
        "captureInfo" => {
            let [session] = take(params, 0)?;
            captures.info(read(session)?).map(Reply::Now)
        }
        "updateCapture" => {
            let [session, pids, exclude] = take(params, 1)?;
            let exclude = read::<Option<Vec<u32>>>(exclude)?.unwrap_or_default();
            captures
                .update(read(session)?, &read::<Vec<i32>>(pids)?, &exclude)
                .map(Reply::Now)
        }
        "snapshot" => {
            let [session, timeout] = take(params, 1)?;
            captures.snapshot(read(session)?, read(timeout)?)
        }
        "snapshotImage" => {
            let [session, options] = take(params, 1)?;
            captures.snapshot_image(read(session)?, options)
        }
        "stopCapture" => {
            let [session] = take(params, 0)?;
            captures.stop(read(session)?).map(Reply::Now)
        }
        _ => Err(format!("unknown method: {method}")),
    }
}

fn batch(claimed: skydive_core::Result<engine::Batch>) -> Result<Reply, String> {
    let batch = claimed.map_err(text)?;
    Ok(Reply::later(move || {
        let report = batch.run().map_err(text);
        // Before the answer: the host may send the next batch as soon as it arrives.
        drop(batch);
        serde_json::from_str(&report?).map_err(text)
    }))
}

fn window_json(window: engine::Window) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(window.id));
    out.insert("title".into(), json!(window.title));
    for (name, frame) in [("frame", window.frame), ("content", window.content)] {
        if let Some(frame) = frame {
            out.insert(name.into(), rect(frame));
        }
    }
    Value::Object(out)
}

#[derive(Deserialize)]
struct Frame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// Which window `secureFrames` walks.
#[derive(Deserialize)]
struct ScanWindow {
    title: Option<String>,
    bounds: Option<Frame>,
    id: Option<u32>,
}

#[derive(Deserialize)]
struct SoundOptions {
    volume: Option<f64>,
    muted: Option<bool>,
}

/// Leaves out what the output does not have.
fn output_json(output: sound::Output) -> Value {
    let mut out = Map::new();
    for (name, value) in [
        ("name", output.name.map(Value::from)),
        ("volume", output.volume.map(Value::from)),
        ("muted", output.muted.map(Value::from)),
    ] {
        if let Some(value) = value {
            out.insert(name.into(), value);
        }
    }
    Value::Object(out)
}

fn level(error: LevelError) -> String {
    format!("{}: {error}", error.code())
}

fn rect(r: Rect) -> Value {
    json!({ "x": r.x, "y": r.y, "width": r.width, "height": r.height })
}

fn ms(value: u32) -> Duration {
    Duration::from_millis(u64::from(value))
}

/// The parameters, when there are as many as the method takes. The last `optional` ones may be
/// left out and are `null` then.
fn take<const N: usize>(mut params: Vec<Value>, optional: usize) -> Result<[Value; N], String> {
    let given = params.len();
    if given + optional >= N && given < N {
        params.resize(N, Value::Null);
    }
    params.try_into().map_err(|_| match optional {
        0 => format!("expected {N} parameter(s), got {given}"),
        _ => format!("expected {} to {N} parameters, got {given}", N - optional),
    })
}

fn read<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|error| format!("invalid parameter: {error}"))
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}
