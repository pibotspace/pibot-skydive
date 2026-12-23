//! 熔断器 `Fuse` 的状态语义与并发等待、动作批执行器 `run_batch` 的熔断/失败/等待语义。

use skydive_core::input_guard::{
    run_batch, Action, BatchOutcome, Fuse, FuseState, Injector, Modifiers, MouseButton, Point,
    TripReason,
};
use skydive_core::Error;
use std::thread;
use std::time::{Duration, Instant};

/// 记录注入动作的假执行器；可在指定序号失败，或在指定序号注入后触发熔断。
#[derive(Default)]
struct Recorder {
    log: Vec<Action>,
    fail_at: Option<usize>,
    trip_after: Option<(usize, Fuse, TripReason)>,
}

impl Injector for Recorder {
    fn inject(&mut self, action: &Action) -> skydive_core::Result<()> {
        let index = self.log.len();
        if self.fail_at == Some(index) {
            return Err(Error::InjectionFailed("boom".to_string()));
        }
        self.log.push(action.clone());
        if let Some((n, fuse, reason)) = &self.trip_after {
            if *n == index {
                fuse.trip(*reason);
            }
        }
        Ok(())
    }
}

fn click(x: f64, y: f64) -> Action {
    Action::Click {
        at: Point { x, y },
        button: MouseButton::Left,
        count: 1,
    }
}

fn sample_batch() -> Vec<Action> {
    vec![
        click(10.0, 20.0),
        Action::TypeText("hello".to_string()),
        Action::Key {
            key: "Enter".to_string(),
            modifiers: Modifiers::default(),
        },
    ]
}

// ---------- Fuse ----------

#[test]
fn fuse_starts_armed() {
    let fuse = Fuse::new();
    assert!(fuse.is_armed());
    assert_eq!(fuse.state(), FuseState::Armed);
}

#[test]
fn first_trip_wins_and_keeps_reason() {
    let fuse = Fuse::new();
    assert!(fuse.trip(TripReason::UserInput));
    assert!(!fuse.trip(TripReason::Voice));
    assert!(!fuse.is_armed());
    assert_eq!(fuse.state(), FuseState::Tripped(TripReason::UserInput));
}

#[test]
fn reset_rearms_only_when_tripped() {
    let fuse = Fuse::new();
    assert!(!fuse.reset());
    fuse.trip(TripReason::HostStop);
    assert!(fuse.reset());
    assert!(fuse.is_armed());
    assert!(fuse.trip(TripReason::Voice));
    assert_eq!(fuse.state(), FuseState::Tripped(TripReason::Voice));
}

#[test]
fn clones_share_state() {
    let a = Fuse::new();
    let b = a.clone();
    b.trip(TripReason::Voice);
    assert_eq!(a.state(), FuseState::Tripped(TripReason::Voice));
    a.reset();
    assert!(b.is_armed());
}

#[test]
fn fuse_is_send_sync_clone() {
    fn assert_bounds<T: Send + Sync + Clone + 'static>() {}
    assert_bounds::<Fuse>();
}

#[test]
fn wait_for_trip_times_out_when_armed() {
    let fuse = Fuse::new();
    let start = Instant::now();
    assert_eq!(fuse.wait_for_trip(Duration::from_millis(30)), None);
    assert!(start.elapsed() >= Duration::from_millis(30));
}

#[test]
fn wait_for_trip_returns_immediately_when_already_tripped() {
    let fuse = Fuse::new();
    fuse.trip(TripReason::HostStop);
    let start = Instant::now();
    assert_eq!(
        fuse.wait_for_trip(Duration::from_secs(10)),
        Some(TripReason::HostStop)
    );
    assert!(start.elapsed() < Duration::from_millis(100));
}

#[test]
fn wait_for_trip_wakes_on_trip_from_other_thread() {
    let fuse = Fuse::new();
    let remote = fuse.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        remote.trip(TripReason::UserInput);
    });
    let start = Instant::now();
    assert_eq!(
        fuse.wait_for_trip(Duration::from_secs(10)),
        Some(TripReason::UserInput)
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    handle.join().unwrap();
}

// ---------- run_batch ----------

#[test]
fn batch_completes_in_order() {
    let fuse = Fuse::new();
    let mut injector = Recorder::default();
    let batch = sample_batch();
    let report = run_batch(&fuse, &mut injector, &batch);
    assert!(matches!(report.outcome, BatchOutcome::Completed));
    assert_eq!(report.executed, 3);
    assert_eq!(report.total, 3);
    assert_eq!(injector.log, batch);
}

#[test]
fn batch_does_nothing_when_fuse_already_tripped() {
    let fuse = Fuse::new();
    fuse.trip(TripReason::HostStop);
    let mut injector = Recorder::default();
    let report = run_batch(&fuse, &mut injector, &sample_batch());
    assert!(matches!(
        report.outcome,
        BatchOutcome::Tripped(TripReason::HostStop)
    ));
    assert_eq!(report.executed, 0);
    assert_eq!(report.total, 3);
    assert!(injector.log.is_empty());
}

#[test]
fn trip_during_batch_stops_remaining_actions() {
    let fuse = Fuse::new();
    let mut injector = Recorder {
        trip_after: Some((1, fuse.clone(), TripReason::UserInput)),
        ..Default::default()
    };
    let report = run_batch(&fuse, &mut injector, &sample_batch());
    assert!(matches!(
        report.outcome,
        BatchOutcome::Tripped(TripReason::UserInput)
    ));
    assert_eq!(report.executed, 2);
    assert_eq!(injector.log.len(), 2);
}

#[test]
fn trip_during_the_last_action_is_not_reported_as_completed() {
    let fuse = Fuse::new();
    let batch = sample_batch();
    let mut injector = Recorder {
        trip_after: Some((batch.len() - 1, fuse.clone(), TripReason::UserInput)),
        ..Default::default()
    };
    let report = run_batch(&fuse, &mut injector, &batch);
    assert!(matches!(
        report.outcome,
        BatchOutcome::Tripped(TripReason::UserInput)
    ));
    assert_eq!(
        report.executed,
        batch.len(),
        "the cut action still counts as run"
    );
}

#[test]
fn unconfirmed_text_counts_as_sent_and_ends_the_batch() {
    struct Unsure(usize);
    impl Injector for Unsure {
        fn inject(&mut self, _: &Action) -> skydive_core::Result<()> {
            self.0 += 1;
            Err(skydive_core::Error::Unconfirmed("test"))
        }
    }
    let mut injector = Unsure(0);
    let type_a = Action::TypeText("a".into());
    let report = run_batch(&Fuse::new(), &mut injector, &[type_a.clone(), type_a]);
    assert_eq!((injector.0, report.executed), (1, 1));
    match report.outcome {
        BatchOutcome::Failed { index, error } => {
            assert_eq!(index, 0);
            assert_eq!(error.to_string(), "not confirmed: test");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[test]
fn injector_failure_stops_batch_with_index() {
    let fuse = Fuse::new();
    let mut injector = Recorder {
        fail_at: Some(1),
        ..Default::default()
    };
    let report = run_batch(&fuse, &mut injector, &sample_batch());
    match report.outcome {
        BatchOutcome::Failed { index, error } => {
            assert_eq!(index, 1);
            assert_eq!(error.to_string(), "injection failed: boom");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(report.executed, 1);
    assert!(fuse.is_armed(), "注入失败不应触发熔断");
}

#[test]
fn wait_is_handled_by_runner_not_injector() {
    let fuse = Fuse::new();
    let mut injector = Recorder::default();
    let batch = vec![Action::Wait(Duration::from_millis(20)), click(1.0, 2.0)];
    let start = Instant::now();
    let report = run_batch(&fuse, &mut injector, &batch);
    assert!(start.elapsed() >= Duration::from_millis(20));
    assert!(matches!(report.outcome, BatchOutcome::Completed));
    assert_eq!(report.executed, 2);
    assert_eq!(injector.log, vec![click(1.0, 2.0)]);
}

#[test]
fn wait_is_interrupted_by_trip() {
    let fuse = Fuse::new();
    let remote = fuse.clone();
    let mut injector = Recorder::default();
    let batch = vec![Action::Wait(Duration::from_secs(10)), click(1.0, 2.0)];
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        remote.trip(TripReason::Voice);
    });
    let start = Instant::now();
    let report = run_batch(&fuse, &mut injector, &batch);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(matches!(
        report.outcome,
        BatchOutcome::Tripped(TripReason::Voice)
    ));
    assert_eq!(report.executed, 0, "被打断的 Wait 不计入已执行");
    assert!(injector.log.is_empty());
    handle.join().unwrap();
}

#[test]
fn empty_batch_completes() {
    let fuse = Fuse::new();
    let mut injector = Recorder::default();
    let report = run_batch(&fuse, &mut injector, &[]);
    assert!(matches!(report.outcome, BatchOutcome::Completed));
    assert_eq!((report.executed, report.total), (0, 0));
}
