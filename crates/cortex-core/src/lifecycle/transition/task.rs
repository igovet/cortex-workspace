//! Task phase policy. These commands are constructed by trusted lifecycle
//! adapters after owner, evidence and request checks. A permitted phase edge
//! alone never supplies any of those facts.
use crate::TaskState;

/// Graph only; stage-specific evidence gates are separate and must not be skipped.
pub fn allowed(source: TaskState, target: TaskState) -> bool {
    use TaskState::*;
    if source == Paused {
        return target == Cancelled;
    }
    if source.terminal() {
        return false;
    }
    if matches!(target, Blocked | Failed | Cancelled | Recovering) {
        return true;
    }
    match source {
        Created => target == Planning,
        // Reviewing: the runtime review of a submitted sprint plan (`sprint_planning`).
        Planning => matches!(
            target,
            PlanReady | AnswerReady | WaitingUser | Verifying | Reviewing
        ),
        AnswerReady => target == Completed,
        PlanReady => target == Executing,
        Executing => matches!(target, Reviewing | Verifying | WaitingUser),
        Reviewing => matches!(target, Executing | Verifying | WaitingUser),
        // A verification failure needs a coordinator plan before execution.
        Verifying => matches!(target, Reconciling | Planning | Reviewing),
        Reconciling => matches!(target, Completed | WaitingUser | Reviewing | Verifying),
        WaitingUser => matches!(target, Planning | Reconciling | Executing | Reviewing),
        Recovering => matches!(
            target,
            Planning | PlanReady | AnswerReady | Executing | Reviewing | Verifying | Reconciling
        ),
        Blocked | Paused | Failed | Cancelled | Completed => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Start,
    Advance(TaskState),
    Pause,
    Resume { saved: TaskState, unknown: bool },
    Reopen { closed: bool },
    Rework,
    Certify,
    Cancel,
    Interrupt,
    Barrier,
    Ask,
    RestoreQuestion(TaskState),
    TechnicalPlanning,
    StartAuthorizedVerification,
    UpgradePause,
}

fn active(state: TaskState) -> bool {
    use TaskState::*;
    matches!(
        state,
        Created
            | Planning
            | AnswerReady
            | PlanReady
            | Executing
            | Reviewing
            | Verifying
            | Reconciling
            | WaitingUser
            | Recovering
            | Blocked
    )
}

/// None refuses the command. An unchanged state can be a no-op (repeat
/// cancellation) or a recorded update (a recovery barrier while paused).
pub fn decide(source: TaskState, command: Command) -> Option<TaskState> {
    use TaskState::*;
    match command {
        Command::Start => (source == Created).then_some(Planning),
        Command::Advance(target) => {
            // Review compensation, failed answer certification, owner-close
            // verification and same-phase holds have dedicated domain guards.
            let extra = matches!(
                (source, target),
                (AnswerReady, Planning)
                    | (Reviewing, Planning | Reconciling)
                    | (Verifying, AnswerReady)
                    | (Executing, Executing)
                    | (Reviewing, Reviewing)
                    | (Verifying, Verifying)
                    | (WaitingUser, WaitingUser)
            );
            (target != Completed && (allowed(source, target) || extra)).then_some(target)
        }
        Command::Pause => active(source).then_some(Paused),
        Command::Resume { saved, unknown } => {
            (source == Paused && active(saved)).then_some(if unknown { Recovering } else { saved })
        }
        Command::Reopen { closed } => match source {
            Completed | Failed => (!closed).then_some(Recovering),
            _ => Some(source),
        },
        // Only an explicit owner rework of an already closed result can
        // override a resolution. The caller verifies the exact result first.
        Command::Rework => {
            matches!(source, Paused | Completed | Failed | Cancelled).then_some(Recovering)
        }
        Command::Certify => matches!(source, AnswerReady | Reconciling).then_some(Completed),
        Command::Cancel => Some(if source.terminal() { source } else { Cancelled }),
        Command::Interrupt => Some(if active(source) { Recovering } else { source }),
        Command::Barrier => Some(if active(source) && source != WaitingUser {
            Recovering
        } else {
            source
        }),
        Command::Ask => (active(source) && source != WaitingUser).then_some(WaitingUser),
        Command::RestoreQuestion(saved) => {
            (source == WaitingUser && active(saved) && saved != WaitingUser).then_some(saved)
        }
        Command::StartAuthorizedVerification => (source == PlanReady).then_some(Verifying),
        Command::TechnicalPlanning => (active(source) && source != WaitingUser).then_some(Planning),
        Command::UpgradePause => (source == Paused).then_some(Planning),
    }
}
