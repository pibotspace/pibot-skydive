//! Sequential batch runner: checks the fuse before every action and reports
//! how the batch ended.

use super::{Action, Fuse, FuseState, TripReason};

/// Platform-specific synthetic input backend (implemented per OS in later tasks).
pub trait Injector {
    /// Inject one action. Never called with `Action::Wait`.
    fn inject(&mut self, action: &Action) -> crate::Result<()>;

    /// Called once when a batch ends, however it ended, to undo state an injector keeps for
    /// the batch (the Windows injector closes the target's IME for it and opens it here).
    fn end_batch(&mut self) {}

    /// Something about the batch that is no error but worth knowing.
    fn note(&self) -> Option<&'static str> {
        None
    }
}

/// How a batch ended.
#[derive(Debug)]
pub enum BatchOutcome {
    /// Every action ran.
    Completed,
    /// The fuse tripped; the remaining actions were dropped.
    Tripped(TripReason),
    /// The injector failed on the action at `index`.
    Failed { index: usize, error: crate::Error },
}

/// Result of [`run_batch`].
#[derive(Debug)]
pub struct BatchReport {
    /// Number of actions that ran. After a trip the last of them may have been cut short
    /// (typing stops between chunks), so a tripped report never claims it ran in full.
    pub executed: usize,
    /// Number of actions in the batch.
    pub total: usize,
    pub outcome: BatchOutcome,
    /// See [`Injector::note`].
    pub note: Option<&'static str>,
}

/// Runs a batch of actions sequentially, checking the fuse before each one.
///
/// The fuse is checked before every action; if it has tripped, the remaining
/// actions are dropped. `Action::Wait` is handled by the runner itself (it is
/// never passed to the injector) and can be interrupted immediately by a trip.
/// An injection failure does not trip the fuse; it only ends the batch and
/// reports the failure position.
pub fn run_batch<I: Injector + ?Sized>(
    fuse: &Fuse,
    injector: &mut I,
    actions: &[Action],
) -> BatchReport {
    let mut report = run_actions(fuse, injector, actions);
    injector.end_batch();
    report.note = injector.note();
    report
}

fn run_actions<I: Injector + ?Sized>(
    fuse: &Fuse,
    injector: &mut I,
    actions: &[Action],
) -> BatchReport {
    for (index, action) in actions.iter().enumerate() {
        if let FuseState::Tripped(reason) = fuse.state() {
            return BatchReport {
                executed: index,
                total: actions.len(),
                outcome: BatchOutcome::Tripped(reason),
                note: None,
            };
        }
        if let Action::Wait(duration) = action {
            if let Some(reason) = fuse.wait_for_trip(*duration) {
                return BatchReport {
                    executed: index,
                    total: actions.len(),
                    outcome: BatchOutcome::Tripped(reason),
                    note: None,
                };
            }
        } else if let Err(error) = injector.inject(action) {
            // Text that was sent but not seen to arrive did run: a host that takes 0 for "nothing
            // reached the app" would send it again.
            let sent = matches!(error, crate::Error::Unconfirmed(_));
            return BatchReport {
                executed: index + usize::from(sent),
                total: actions.len(),
                outcome: BatchOutcome::Failed { index, error },
                note: None,
            };
        }
        // An injector stops early on a trip and still returns Ok. Without this check a trip
        // during the last action would be reported as a completed batch.
        if let FuseState::Tripped(reason) = fuse.state() {
            return BatchReport {
                executed: index + 1,
                total: actions.len(),
                outcome: BatchOutcome::Tripped(reason),
                note: None,
            };
        }
    }
    BatchReport {
        executed: actions.len(),
        total: actions.len(),
        outcome: BatchOutcome::Completed,
        note: None,
    }
}
