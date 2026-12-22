//! macOS 物理输入监听：权限判定、停止后的失效保护、真机端到端判定。
#![cfg(target_os = "macos")]

use objc2_core_graphics::{CGEvent, CGEventField, CGEventTapLocation};
use skydive_core::input_guard::macos::{listen_permission_granted, InputListener};
use skydive_core::input_guard::{Arbiter, Fuse, FuseState, TripReason, INJECT_MAGIC};
use skydive_core::Error;
use std::thread;
use std::time::{Duration, Instant};

/// 无论本机是否授权都必须成立：有权限则能启动、停止后熔断（无监听不注入）；
/// 无权限则返回 PermissionDenied 且不动熔断器。
#[test]
fn start_respects_input_monitoring_permission() {
    let fuse = Fuse::new();
    match InputListener::start(Arbiter::new(fuse.clone())) {
        Ok(listener) => {
            assert!(listen_permission_granted());
            listener.stop();
            // 停止后必须处于熔断状态（无监听不注入）。若期间有真人输入，
            // 原因可能是 UserInput，因此只断言“已熔断”。
            assert!(!fuse.is_armed());
            assert!(matches!(
                fuse.state(),
                FuseState::Tripped(TripReason::HostStop | TripReason::UserInput)
            ));
        }
        Err(Error::PermissionDenied(what)) => {
            assert!(!listen_permission_granted());
            assert_eq!(what, "input monitoring");
            assert!(fuse.is_armed());
        }
        Err(other) => panic!("unexpected error: {other}"),
    }
}

/// 发送一次 Shift 按下+抬起（无副作用），`tag` 为 None 时不打标。
fn post_shift(tag: Option<i64>) {
    const SHIFT: u16 = 56;
    for down in [true, false] {
        let ev = CGEvent::new_keyboard_event(None, SHIFT, down).expect("create keyboard event");
        if let Some(tag) = tag {
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::EventSourceUserData, tag);
        }
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&ev));
    }
}

/// 真机端到端：需要给运行测试的终端授予「输入监控」和「辅助功能」权限。
/// 手动运行：cargo test -p skydive-core --test macos_listener -- --ignored --nocapture
#[test]
#[ignore = "needs Input Monitoring + Accessibility for the terminal; run manually"]
fn tagged_input_is_ignored_and_untagged_input_trips() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone()))
        .expect("grant Input Monitoring to the terminal first");

    post_shift(Some(INJECT_MAGIC));
    thread::sleep(Duration::from_millis(200));
    assert!(
        listener.events_seen() >= 2,
        "tap saw {} events; grant Accessibility so the test can post events",
        listener.events_seen()
    );
    assert!(fuse.is_armed(), "tagged events must not trip the fuse");

    let start = Instant::now();
    post_shift(None);
    let reason = fuse.wait_for_trip(Duration::from_millis(500));
    let latency = start.elapsed();
    println!("post -> trip latency: {latency:?}");
    assert_eq!(reason, Some(TripReason::UserInput));
    assert!(latency < Duration::from_millis(50), "latency {latency:?}");

    listener.stop();
}

/// 真机端到端（只需「输入监控」）：运行后 15 秒内由真人按任意键或点一下鼠标。
/// 手动运行：cargo test -p skydive-core --test macos_listener human -- --ignored --nocapture
#[test]
#[ignore = "needs Input Monitoring and a human pressing a key; run manually"]
fn human_key_press_trips_the_fuse() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone()))
        .expect("grant Input Monitoring to the terminal first");
    println!(">>> 请在 15 秒内按一下任意键（或点一下鼠标）");
    let reason = fuse.wait_for_trip(Duration::from_secs(15));
    println!(
        "events seen: {}, tap re-enabled: {} times",
        listener.events_seen(),
        listener.reenable_count()
    );
    assert_eq!(
        reason,
        Some(TripReason::UserInput),
        "no human input detected"
    );
    let idle = listener
        .human_idle()
        .expect("the press is recorded as human input");
    assert!(idle < Duration::from_secs(2), "human idle {idle:?}");
    listener.stop();
}
