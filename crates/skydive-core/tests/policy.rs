//! 注入前安全检查：目标窗口授权、键盘焦点授权、安全输入保护。

use skydive_core::input_guard::{
    check_action, run_batch, Action, BatchOutcome, Fuse, GuardedInjector, Injector, KeyboardBlock,
    Modifiers, MouseButton, Point, Policy, PolicyHandle, SafetyProbe,
};
use skydive_core::Error;

/// 假探针：x < 0 处没有窗口；0 <= x < 100 属于 pid 1；x >= 100 属于 pid 2。
struct FakeProbe {
    frontmost: Option<i32>,
    secure: bool,
}

impl SafetyProbe for FakeProbe {
    fn window_owner_at(&self, at: Point) -> Option<i32> {
        if at.x < 0.0 {
            None
        } else if at.x < 100.0 {
            Some(1)
        } else {
            Some(2)
        }
    }
    fn frontmost_pid(&self) -> Option<i32> {
        self.frontmost
    }
    fn secure_input_active(&self) -> bool {
        self.secure
    }
}

/// 看不到焦点的探针（例如 Linux 上无障碍接口没开）：拒绝键盘输入，但原因不是密码框。
struct UnreadableFocus;

impl SafetyProbe for UnreadableFocus {
    fn window_owner_at(&self, _at: Point) -> Option<i32> {
        Some(1)
    }
    fn frontmost_pid(&self) -> Option<i32> {
        Some(1)
    }
    fn secure_input_active(&self) -> bool {
        true
    }
    fn keyboard_block(&self) -> Option<KeyboardBlock> {
        Some(KeyboardBlock::FocusUnreadable)
    }
}

#[derive(Default)]
struct Recorder {
    log: Vec<Action>,
}

impl Injector for Recorder {
    fn inject(&mut self, action: &Action) -> skydive_core::Result<()> {
        self.log.push(action.clone());
        Ok(())
    }
}

fn p(x: f64) -> Point {
    Point { x, y: 10.0 }
}

fn click(x: f64) -> Action {
    Action::Click {
        at: p(x),
        button: MouseButton::Left,
        count: 1,
    }
}

fn key() -> Action {
    Action::Key {
        key: "Enter".to_string(),
        modifiers: Modifiers::default(),
    }
}

fn probe() -> FakeProbe {
    FakeProbe {
        frontmost: Some(1),
        secure: false,
    }
}

fn denied(result: skydive_core::Result<()>) -> String {
    match result {
        Err(Error::PolicyDenied(reason)) => reason,
        other => panic!("expected PolicyDenied, got {other:?}"),
    }
}

#[test]
fn policy_display_and_default_deny() {
    assert_eq!(
        Error::PolicyDenied("x".to_string()).to_string(),
        "policy denied: x"
    );
    let empty = Policy::default();
    assert!(!empty.allows(1));
    let policy = Policy::new([1, 3]);
    assert!(policy.allows(1) && policy.allows(3) && !policy.allows(2));
}

#[test]
fn pointer_actions_need_granted_window() {
    let policy = Policy::new([1]);
    assert!(check_action(&policy, &probe(), &click(50.0)).is_ok());
    assert!(check_action(&policy, &probe(), &Action::MoveTo(p(50.0))).is_ok());
    assert_eq!(
        denied(check_action(&policy, &probe(), &click(150.0))),
        "pid 2 not granted"
    );
    assert_eq!(
        denied(check_action(&policy, &probe(), &click(-5.0))),
        "no window at (-5, 10)"
    );
    let scroll = Action::Scroll {
        at: p(150.0),
        dx: 0,
        dy: 1,
    };
    assert_eq!(
        denied(check_action(&policy, &probe(), &scroll)),
        "pid 2 not granted"
    );
}

#[test]
fn drag_checks_both_ends() {
    let policy = Policy::new([1]);
    let ok = Action::Drag {
        from: p(10.0),
        to: p(90.0),
        button: MouseButton::Left,
    };
    assert!(check_action(&policy, &probe(), &ok).is_ok());
    let into_other = Action::Drag {
        from: p(10.0),
        to: p(150.0),
        button: MouseButton::Left,
    };
    assert_eq!(
        denied(check_action(&policy, &probe(), &into_other)),
        "pid 2 not granted"
    );
}

#[test]
fn keyboard_actions_need_granted_frontmost_app() {
    let policy = Policy::new([1]);
    assert!(check_action(&policy, &probe(), &key()).is_ok());
    assert!(check_action(&policy, &probe(), &Action::TypeText("hi".to_string())).is_ok());

    let other_front = FakeProbe {
        frontmost: Some(2),
        secure: false,
    };
    assert_eq!(
        denied(check_action(&policy, &other_front, &key())),
        "pid 2 not granted"
    );

    let no_front = FakeProbe {
        frontmost: None,
        secure: false,
    };
    assert_eq!(
        denied(check_action(&policy, &no_front, &key())),
        "no frontmost app"
    );
}

#[test]
fn secure_input_blocks_keyboard_but_not_pointer() {
    let policy = Policy::new([1]);
    let secure = FakeProbe {
        frontmost: Some(1),
        secure: true,
    };
    assert_eq!(
        denied(check_action(
            &policy,
            &secure,
            &Action::TypeText("hunter2".to_string())
        )),
        "secure input active"
    );
    assert_eq!(
        denied(check_action(&policy, &secure, &key())),
        "secure input active"
    );
    assert!(check_action(&policy, &secure, &click(50.0)).is_ok());
}

#[test]
fn wait_is_always_allowed() {
    let policy = Policy::default();
    let action = Action::Wait(std::time::Duration::from_millis(1));
    assert!(check_action(&policy, &probe(), &action).is_ok());
}

#[test]
fn guarded_injector_blocks_before_inner_injector() {
    let handle = PolicyHandle::new(Policy::new([1]));
    let mut guarded = GuardedInjector::new(Recorder::default(), probe(), handle.clone());
    assert!(guarded.inject(&click(50.0)).is_ok());
    assert_eq!(denied(guarded.inject(&click(150.0))), "pid 2 not granted");
    assert_eq!(guarded.inner().log, vec![click(50.0)]);
}

#[test]
fn policy_updates_take_effect_immediately() {
    let handle = PolicyHandle::new(Policy::new([1]));
    let mut guarded = GuardedInjector::new(Recorder::default(), probe(), handle.clone());
    assert!(guarded.inject(&click(150.0)).is_err());
    handle.set(Policy::new([1, 2]));
    assert!(guarded.inject(&click(150.0)).is_ok());
    handle.set(Policy::default());
    assert!(guarded.inject(&click(50.0)).is_err());
}

#[test]
fn denied_action_fails_batch_without_tripping() {
    let fuse = Fuse::new();
    let handle = PolicyHandle::new(Policy::new([1]));
    let mut guarded = GuardedInjector::new(Recorder::default(), probe(), handle);
    let batch = vec![click(50.0), click(150.0), click(60.0)];
    let report = run_batch(&fuse, &mut guarded, &batch);
    match report.outcome {
        BatchOutcome::Failed { index, error } => {
            assert_eq!(index, 1);
            assert_eq!(error.to_string(), "policy denied: pid 2 not granted");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(report.executed, 1);
    assert!(fuse.is_armed());
    assert_eq!(guarded.inner().log, vec![click(50.0)]);
}

#[test]
fn policy_handle_is_shareable_across_threads() {
    fn assert_bounds<T: Send + Sync + Clone + 'static>() {}
    assert_bounds::<PolicyHandle>();
}

#[test]
fn unreadable_focus_blocks_keyboard_under_its_own_name() {
    let policy = Policy::new([1]);
    let want = "keyboard focus unreadable: accessibility unavailable";
    assert_eq!(
        denied(check_action(
            &policy,
            &UnreadableFocus,
            &Action::TypeText("hunter2".to_string())
        )),
        want
    );
    assert_eq!(
        denied(check_action(&policy, &UnreadableFocus, &key())),
        want
    );
    assert!(check_action(&policy, &UnreadableFocus, &click(50.0)).is_ok());
}

/// x >= 100 处 pid 2 的窗口在最上面；x < 200 时点击会穿过它落到 pid 1。
struct SeeThrough;

impl SafetyProbe for SeeThrough {
    fn window_owner_at(&self, at: Point) -> Option<i32> {
        probe().window_owner_at(at)
    }
    fn passes_through(&self, at: Point, granted: &dyn Fn(i32) -> bool) -> bool {
        assert!(at.x >= 100.0, "asked only where the owner was refused");
        at.x < 200.0 && granted(1)
    }
    fn frontmost_pid(&self) -> Option<i32> {
        Some(1)
    }
    fn secure_input_active(&self) -> bool {
        false
    }
}

#[test]
fn a_window_that_lets_the_click_through_does_not_refuse_it() {
    let policy = Policy::new([1]);
    let drag = |from: f64, to: f64| Action::Drag {
        from: p(from),
        to: p(to),
        button: MouseButton::Left,
    };
    for ok in [
        click(50.0),
        click(150.0),
        drag(50.0, 150.0),
        drag(150.0, 50.0),
    ] {
        assert!(check_action(&policy, &SeeThrough, &ok).is_ok());
    }
    for refused in [click(250.0), drag(50.0, 250.0), drag(250.0, 50.0)] {
        assert_eq!(
            denied(check_action(&policy, &SeeThrough, &refused)),
            "pid 2 not granted"
        );
    }
    // 穿过去的应用没有授权：仍然拒绝。
    let other = Policy::new([3]);
    assert_eq!(
        denied(check_action(&other, &SeeThrough, &click(150.0))),
        "pid 2 not granted"
    );
}

/// Every window is of pid 1; from x = 100 on it is a dialog of the window meant.
struct UnderADialog;

impl SafetyProbe for UnderADialog {
    fn window_owner_at(&self, _at: Point) -> Option<i32> {
        Some(1)
    }
    fn other_window_at(&self, at: Point) -> Option<String> {
        (at.x >= 100.0).then(|| "a dialog".to_string())
    }
    fn frontmost_pid(&self) -> Option<i32> {
        Some(1)
    }
    fn secure_input_active(&self) -> bool {
        false
    }
}

#[test]
fn another_window_of_a_granted_app_takes_no_pointer_input() {
    let policy = Policy::new([1]);
    let drag = |from: f64, to: f64| Action::Drag {
        from: p(from),
        to: p(to),
        button: MouseButton::Left,
    };
    let scroll = |x: f64| Action::Scroll {
        at: p(x),
        dx: 0,
        dy: 1,
    };
    for ok in [click(50.0), scroll(50.0), drag(50.0, 60.0), key()] {
        assert!(check_action(&policy, &UnderADialog, &ok).is_ok());
    }
    for refused in [
        Action::MoveTo(p(150.0)),
        click(150.0),
        scroll(150.0),
        drag(50.0, 150.0),
        drag(150.0, 50.0),
    ] {
        assert_eq!(
            denied(check_action(&policy, &UnderADialog, &refused)),
            "a dialog"
        );
    }
    assert_eq!(
        denied(check_action(
            &Policy::new([3]),
            &UnderADialog,
            &click(150.0)
        )),
        "pid 1 not granted"
    );
}
