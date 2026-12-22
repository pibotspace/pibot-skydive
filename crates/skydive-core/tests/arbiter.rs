//! 仲裁器 `Arbiter` 对“自身注入 / 真人输入 / 鼠标抖动”的判定，以及与熔断器的联动。

use skydive_core::input_guard::{
    Arbiter, Fuse, FuseState, RawEvent, RawKind, TripReason, Verdict, DEFAULT_JITTER_PT,
    INJECT_MAGIC, JITTER_WINDOW,
};
use std::time::Duration;

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn human(kind: RawKind, at_ms: u64) -> RawEvent {
    RawEvent {
        kind,
        tag: 0,
        at: ms(at_ms),
    }
}

fn agent(kind: RawKind, at_ms: u64) -> RawEvent {
    RawEvent {
        kind,
        tag: INJECT_MAGIC,
        at: ms(at_ms),
    }
}

fn mv(dx: f64, dy: f64) -> RawKind {
    RawKind::MouseMove { dx, dy }
}

#[test]
fn constants_match_architecture() {
    assert_eq!(INJECT_MAGIC, 0x534B_5944);
    assert_eq!(DEFAULT_JITTER_PT, 4.0);
    assert_eq!(JITTER_WINDOW, ms(300));
}

#[test]
fn arbiter_is_send() {
    fn assert_send<T: Send + 'static>() {}
    assert_send::<Arbiter>();
}

#[test]
fn self_injected_events_never_trip() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    for kind in [
        mv(500.0, 500.0),
        RawKind::Button,
        RawKind::Scroll,
        RawKind::Key,
    ] {
        assert_eq!(arb.on_event(&agent(kind, 0)), Verdict::SelfInjected);
    }
    assert!(fuse.is_armed());
}

#[test]
fn human_button_scroll_key_trip_immediately() {
    for kind in [RawKind::Button, RawKind::Scroll, RawKind::Key] {
        let fuse = Fuse::new();
        let mut arb = Arbiter::new(fuse.clone());
        assert_eq!(arb.on_event(&human(kind, 0)), Verdict::Takeover);
        assert_eq!(fuse.state(), FuseState::Tripped(TripReason::UserInput));
    }
}

#[test]
fn foreign_tag_counts_as_human() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    let ev = RawEvent {
        kind: RawKind::Key,
        tag: 12345,
        at: ms(0),
    };
    assert_eq!(arb.on_event(&ev), Verdict::Takeover);
    assert!(!fuse.is_armed());
}

#[test]
fn small_moves_below_jitter_do_not_trip() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    for t in [0, 10, 20] {
        assert_eq!(arb.on_event(&human(mv(1.0, 0.0), t)), Verdict::BelowJitter);
    }
    assert!(fuse.is_armed());
}

#[test]
fn accumulated_moves_within_window_trip() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(2.0, 0.0), 0)), Verdict::BelowJitter);
    assert_eq!(arb.on_event(&human(mv(2.0, 0.0), 50)), Verdict::BelowJitter);
    assert_eq!(arb.on_event(&human(mv(2.0, 0.0), 100)), Verdict::Takeover);
    assert_eq!(fuse.state(), FuseState::Tripped(TripReason::UserInput));
}

#[test]
fn threshold_is_strictly_greater_than() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(4.0, 0.0), 0)), Verdict::BelowJitter);
    assert!(fuse.is_armed());
}

#[test]
fn diagonal_uses_euclidean_distance() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    // hypot(3, 3) ≈ 4.24 > 4
    assert_eq!(arb.on_event(&human(mv(3.0, 3.0), 0)), Verdict::Takeover);
}

#[test]
fn tremor_back_and_forth_cancels_out() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(3.0, 0.0), 0)), Verdict::BelowJitter);
    assert_eq!(
        arb.on_event(&human(mv(-3.0, 0.0), 10)),
        Verdict::BelowJitter
    );
    assert_eq!(arb.on_event(&human(mv(3.0, 0.0), 20)), Verdict::BelowJitter);
    assert!(fuse.is_armed());
}

#[test]
fn window_expiry_resets_accumulation() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(3.0, 0.0), 0)), Verdict::BelowJitter);
    // 400ms 后超出 300ms 窗口，重新累计
    assert_eq!(
        arb.on_event(&human(mv(3.0, 0.0), 400)),
        Verdict::BelowJitter
    );
    assert!(fuse.is_armed());
}

#[test]
fn window_is_measured_from_first_move_not_last() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(1.0, 0.0), 0)), Verdict::BelowJitter);
    assert_eq!(
        arb.on_event(&human(mv(1.0, 0.0), 250)),
        Verdict::BelowJitter
    );
    // 距窗口起点 350ms > 300ms：窗口重置，只累计这一次 3pt
    assert_eq!(
        arb.on_event(&human(mv(3.0, 0.0), 350)),
        Verdict::BelowJitter
    );
    assert!(fuse.is_armed());
}

#[test]
fn injected_moves_do_not_accumulate() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(3.0, 0.0), 0)), Verdict::BelowJitter);
    assert_eq!(
        arb.on_event(&agent(mv(100.0, 0.0), 10)),
        Verdict::SelfInjected
    );
    assert_eq!(arb.on_event(&human(mv(0.5, 0.0), 20)), Verdict::BelowJitter);
    assert!(fuse.is_armed());
}

#[test]
fn custom_jitter_threshold() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::with_jitter(fuse.clone(), 10.0);
    assert_eq!(arb.on_event(&human(mv(6.0, 0.0), 0)), Verdict::BelowJitter);
    assert_eq!(arb.on_event(&human(mv(6.0, 0.0), 10)), Verdict::Takeover);
}

#[test]
fn accumulation_resets_after_takeover() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(5.0, 0.0), 0)), Verdict::Takeover);
    fuse.reset();
    assert_eq!(arb.on_event(&human(mv(3.0, 0.0), 10)), Verdict::BelowJitter);
    assert!(fuse.is_armed());
}

#[test]
fn button_resets_move_accumulation() {
    let fuse = Fuse::new();
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(mv(3.0, 0.0), 0)), Verdict::BelowJitter);
    assert_eq!(arb.on_event(&human(RawKind::Button, 10)), Verdict::Takeover);
    fuse.reset();
    assert_eq!(arb.on_event(&human(mv(3.0, 0.0), 20)), Verdict::BelowJitter);
}

#[test]
fn takeover_keeps_earlier_trip_reason() {
    let fuse = Fuse::new();
    fuse.trip(TripReason::Voice);
    let mut arb = Arbiter::new(fuse.clone());
    assert_eq!(arb.on_event(&human(RawKind::Key, 0)), Verdict::Takeover);
    assert_eq!(fuse.state(), FuseState::Tripped(TripReason::Voice));
}

#[test]
fn arbiter_exposes_its_fuse() {
    let fuse = Fuse::new();
    let arb = Arbiter::new(fuse.clone());
    arb.fuse().trip(TripReason::HostStop);
    assert_eq!(fuse.state(), FuseState::Tripped(TripReason::HostStop));
}

#[test]
fn legacy_pibot_tag_is_treated_as_self_injected() {
    use skydive_core::input_guard::LEGACY_PIBOT_TAG;
    let fuse = Fuse::new();
    let mut arbiter = Arbiter::new(fuse.clone());
    let ev = RawEvent {
        kind: RawKind::Button,
        tag: LEGACY_PIBOT_TAG,
        at: Duration::ZERO,
    };
    assert_eq!(arbiter.on_event(&ev), Verdict::SelfInjected);
    assert!(fuse.is_armed());
}
