//! macOS 打标注入器：权限判定；真机上“自己的注入永不触发自己的熔断”。
#![cfg(target_os = "macos")]

use objc2_core_graphics::CGEvent;
use skydive_core::input_guard::macos::{
    listen_permission_granted, post_permission_granted, InputListener, MacInjector,
};
use skydive_core::input_guard::{
    run_batch, Action, Arbiter, BatchOutcome, Fuse, Injector, Modifiers, Point,
};
use skydive_core::Error;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

/// 系统事件流是全局的：真机端到端测试必须串行，否则会看到彼此注入的事件。
static SYSTEM_EVENTS: Mutex<()> = Mutex::new(());

fn cursor() -> Point {
    let here = CGEvent::location(CGEvent::new(None).as_deref());
    Point {
        x: here.x,
        y: here.y,
    }
}

fn shift() -> Action {
    Action::Key {
        key: "Shift".to_string(),
        modifiers: Modifiers::default(),
    }
}

/// 无论是否授权都必须成立：无发送权限时返回 PermissionDenied。
#[test]
fn inject_respects_post_permission() {
    let mut injector = MacInjector::new(Fuse::new());
    let result = injector.inject(&Action::MoveTo(cursor()));
    if post_permission_granted() {
        assert!(result.is_ok(), "{result:?}");
    } else {
        match result {
            Err(Error::PermissionDenied(what)) => assert_eq!(what, "post events"),
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }
}

#[test]
fn unknown_key_is_rejected_without_posting() {
    let mut injector = MacInjector::new(Fuse::new());
    let result = injector.inject(&Action::Key {
        key: "NoSuchKey".to_string(),
        modifiers: Modifiers::default(),
    });
    match result {
        Err(Error::InjectionFailed(msg)) => assert_eq!(msg, "unknown key: NoSuchKey"),
        Err(Error::PermissionDenied(_)) if !post_permission_granted() => {}
        other => panic!("expected InjectionFailed, got {other:?}"),
    }
}

/// 真机端到端：需要终端具备「输入监控」与「System & App Protection Override」。
/// 只做无副作用的动作：原地移动鼠标、按 Shift、零距离滚动。
/// 手动运行：cargo test -p skydive-core --test macos_injector -- --ignored --nocapture
#[test]
#[ignore = "needs Input Monitoring + post-event permission; run manually"]
fn own_injection_never_trips_own_guard() {
    let _serial = SYSTEM_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    assert!(listen_permission_granted() && post_permission_granted());
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("listener");
    let mut injector = MacInjector::new(fuse.clone());
    let here = cursor();
    let batch = vec![
        Action::MoveTo(here),
        shift(),
        Action::Scroll {
            at: here,
            dx: 0,
            dy: 0,
        },
        Action::Wait(Duration::from_millis(10)),
        shift(),
    ];
    let report = run_batch(&fuse, &mut injector, &batch);
    thread::sleep(Duration::from_millis(200));
    println!(
        "outcome: {:?}, executed {}/{}, events seen: {}",
        report.outcome,
        report.executed,
        report.total,
        listener.events_seen()
    );
    assert!(matches!(report.outcome, BatchOutcome::Completed));
    assert!(fuse.is_armed(), "our own injection tripped the fuse");
    // MoveTo 1 + Shift 2 + Scroll(含移动) 2 + Shift 2
    assert_eq!(listener.self_injected_seen(), 7);
    assert_eq!(
        listener.human_idle(),
        None,
        "our own events counted as human input"
    );
    listener.stop();
}

/// 熔断后，注入器在动作内部也会停下：已熔断时 TypeText 不发送任何事件。
#[test]
#[ignore = "needs Input Monitoring + post-event permission; run manually"]
fn tripped_fuse_stops_inside_an_action() {
    let _serial = SYSTEM_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    assert!(listen_permission_granted() && post_permission_granted());
    let observer_fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(observer_fuse.clone())).expect("listener");
    let fuse = Fuse::new();
    fuse.trip(skydive_core::input_guard::TripReason::HostStop);
    let mut injector = MacInjector::new(fuse);
    injector
        .inject(&Action::TypeText("should never be typed".to_string()))
        .expect("inject returns Ok when it stops early");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(listener.self_injected_seen(), 0);
    listener.stop();
}

/// 光标移到远处再移回：系统派生的事件（如光标跳变产生的移动）不能被当成真人输入。
#[test]
#[ignore = "needs Input Monitoring + post-event permission; run manually, hands off"]
fn moving_the_cursor_far_is_not_human_input() {
    let _serial = SYSTEM_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    assert!(listen_permission_granted() && post_permission_granted());
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("listener");
    let mut injector = MacInjector::new(fuse.clone());
    let here = cursor();
    let far = skydive_core::input_guard::Point {
        x: here.x + 200.0,
        y: here.y + 120.0,
    };
    let batch = vec![
        Action::MoveTo(far),
        Action::Wait(Duration::from_millis(100)),
        Action::MoveTo(here),
    ];
    let report = run_batch(&fuse, &mut injector, &batch);
    thread::sleep(Duration::from_millis(300));
    println!(
        "outcome: {:?}, events seen: {}, self-injected: {}, human idle: {:?}",
        report.outcome,
        listener.events_seen(),
        listener.self_injected_seen(),
        listener.human_idle()
    );
    assert!(fuse.is_armed(), "a far cursor move tripped our own guard");
    assert_eq!(listener.human_idle(), None);
    listener.stop();
}
