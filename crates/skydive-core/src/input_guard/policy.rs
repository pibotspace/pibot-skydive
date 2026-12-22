//! Pre-injection safety checks.

use std::collections::HashSet;
use std::sync::{Arc, PoisonError, RwLock};

use super::{Action, Injector, Point};
use crate::{Error, Result};

/// Set of process IDs the agent may act on. Default: nothing is allowed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    allowed_pids: HashSet<i32>,
}

/// Platform queries needed by the safety checks.
pub trait SafetyProbe {
    /// PID owning the topmost window under `at`, skipping our own overlays.
    fn window_owner_at(&self, at: Point) -> Option<i32>;
    /// PID of the app that currently receives keyboard input.
    fn frontmost_pid(&self) -> Option<i32>;
    /// Whether secure keyboard entry (e.g. a focused password field) is active.
    fn secure_input_active(&self) -> bool;
}

/// Shared, updatable policy; clones see the same policy.
#[derive(Debug, Clone, Default)]
pub struct PolicyHandle {
    inner: Arc<RwLock<Policy>>,
}

/// Wraps an injector and refuses actions that fail [`check_action`].
#[derive(Debug)]
pub struct GuardedInjector<I, P> {
    inner: I,
    probe: P,
    policy: PolicyHandle,
}

impl Policy {
    /// Builds a policy granting input rights to the given process IDs.
    ///
    /// An empty iterator (the [`Default`](#method.default) policy) denies
    /// every process.
    pub fn new(pids: impl IntoIterator<Item = i32>) -> Self {
        Self {
            allowed_pids: pids.into_iter().collect(),
        }
    }

    /// Whether synthetic input may be sent to process `pid`.
    pub fn allows(&self, pid: i32) -> bool {
        self.allowed_pids.contains(&pid)
    }
}

impl PolicyHandle {
    /// Creates a shared handle starting from `policy`.
    pub fn new(policy: Policy) -> Self {
        Self {
            inner: Arc::new(RwLock::new(policy)),
        }
    }

    /// Replaces the policy under the write lock; other handles see it at once.
    pub fn set(&self, policy: Policy) {
        *self.inner.write().unwrap_or_else(PoisonError::into_inner) = policy;
    }

    /// Returns a snapshot of the current policy under the read lock.
    pub fn snapshot(&self) -> Policy {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Returns `Err(PolicyDenied)` unless the topmost window under `at` belongs to
/// a granted process.
fn check_point(policy: &Policy, probe: &impl SafetyProbe, at: Point) -> Result<()> {
    let pid = probe
        .window_owner_at(at)
        .ok_or_else(|| Error::PolicyDenied(format!("no window at ({}, {})", at.x, at.y)))?;
    if !policy.allows(pid) {
        return Err(Error::PolicyDenied(format!("pid {pid} not granted")));
    }
    Ok(())
}

/// Returns `Err(PolicyDenied)` unless secure input is inactive and the
/// frontmost app is granted.
fn check_keyboard(policy: &Policy, probe: &impl SafetyProbe) -> Result<()> {
    if probe.secure_input_active() {
        return Err(Error::PolicyDenied("secure input active".to_string()));
    }
    let pid = probe
        .frontmost_pid()
        .ok_or_else(|| Error::PolicyDenied("no frontmost app".to_string()))?;
    if !policy.allows(pid) {
        return Err(Error::PolicyDenied(format!("pid {pid} not granted")));
    }
    Ok(())
}

/// Checks a single action against `policy` using `probe`.
///
/// Pointer actions require the window owner at the target to be granted;
/// keyboard actions require secure input to be inactive and the frontmost app
/// to be granted; `Wait` is always allowed.
pub fn check_action(policy: &Policy, probe: &impl SafetyProbe, action: &Action) -> Result<()> {
    match action {
        Action::MoveTo(at) => check_point(policy, probe, *at),
        Action::Click { at, .. } => check_point(policy, probe, *at),
        Action::Scroll { at, .. } => check_point(policy, probe, *at),
        Action::Drag { from, to, .. } => {
            check_point(policy, probe, *from)?;
            check_point(policy, probe, *to)
        }
        Action::Key { .. } => check_keyboard(policy, probe),
        Action::TypeText(_) => check_keyboard(policy, probe),
        Action::Wait(_) => Ok(()),
    }
}

impl<I, P> GuardedInjector<I, P> {
    /// Wraps `inner` so every action is checked with `probe` and `policy`
    /// before being injected.
    pub fn new(inner: I, probe: P, policy: PolicyHandle) -> Self {
        Self {
            inner,
            probe,
            policy,
        }
    }

    /// Returns a reference to the wrapped injector.
    pub fn inner(&self) -> &I {
        &self.inner
    }

    /// Returns a handle to the shared policy.
    pub fn policy(&self) -> &PolicyHandle {
        &self.policy
    }
}

impl<I: Injector, P: SafetyProbe> Injector for GuardedInjector<I, P> {
    fn inject(&mut self, action: &Action) -> Result<()> {
        let snapshot = self.policy.snapshot();
        check_action(&snapshot, &self.probe, action)?;
        self.inner.inject(action)
    }

    fn end_batch(&mut self) {
        self.inner.end_batch();
    }
}
