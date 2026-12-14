//! One decision for a worker question whose session may have been lost.
//! The caller reads one store snapshot. This module never claims delivery.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Binding {
    /// The exact stopped worker still owns the unfinished node.
    Terminated,
    /// No terminated worker to park, e.g. a replacement is already starting.
    Recovering,
    /// A terminated provision exists, but its identity differs from the wait.
    Mismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Member {
    Open,
    Answered,
    Invalid,
}

pub(crate) enum QuestionFacts<'a> {
    NotRestart,
    Lost {
        current: bool,
        replacement_reported: bool,
        binding: Binding,
        members: &'a [Member],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartDecision {
    NotRestart,
    Replaced,
    Superseded,
    WaitForOwner,
    Answered,
    Rebindable { answered: bool },
}

impl RestartDecision {
    /// Whether an exact repeat can bind the card and the resulting wait state.
    pub(crate) fn rebound_status(self) -> Option<&'static str> {
        match self {
            Self::WaitForOwner | Self::Rebindable { answered: false } => Some("open"),
            Self::Answered | Self::Rebindable { answered: true } => Some("ready"),
            Self::NotRestart | Self::Replaced | Self::Superseded => None,
        }
    }

    pub(crate) fn current(self) -> bool {
        self.rebound_status().is_some()
    }
}

pub(crate) fn decide(facts: QuestionFacts<'_>) -> RestartDecision {
    use RestartDecision::*;
    let QuestionFacts::Lost {
        current,
        replacement_reported,
        binding,
        members,
    } = facts
    else {
        return NotRestart;
    };
    if replacement_reported {
        return Replaced;
    }
    if !current || members.is_empty() || members.contains(&Member::Invalid) {
        return Superseded;
    }
    let answered = members.iter().all(|member| *member == Member::Answered);
    match binding {
        Binding::Mismatch => Superseded,
        Binding::Recovering => Rebindable { answered },
        Binding::Terminated if answered => Answered,
        Binding::Terminated => WaitForOwner,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_question_authority_and_batch_are_one_decision() {
        use Binding::*;
        use Member::{Answered as Done, Invalid, Open};
        use RestartDecision::*;
        assert_eq!(decide(QuestionFacts::NotRestart), NotRestart);
        // All ordered batches through length two, including both partial answers.
        let batches: [(&[Member], Option<&str>); 13] = [
            (&[], None),
            (&[Open], Some("open")),
            (&[Done], Some("ready")),
            (&[Invalid], None),
            (&[Open, Open], Some("open")),
            (&[Open, Done], Some("open")),
            (&[Open, Invalid], None),
            (&[Done, Open], Some("open")),
            (&[Done, Done], Some("ready")),
            (&[Done, Invalid], None),
            (&[Invalid, Open], None),
            (&[Invalid, Done], None),
            (&[Invalid, Invalid], None),
        ];
        for (members, batch_status) in batches {
            for binding in [Terminated, Recovering, Mismatch] {
                for current in [false, true] {
                    for replacement_reported in [false, true] {
                        let actual = decide(QuestionFacts::Lost {
                            current,
                            replacement_reported,
                            binding,
                            members,
                        });
                        let status = batch_status
                            .filter(|_| current && !replacement_reported && binding != Mismatch);
                        let expected = match (binding, status) {
                            (_, None) if replacement_reported => Replaced,
                            (_, None) => Superseded,
                            (Terminated, Some("open")) => WaitForOwner,
                            (Terminated, Some("ready")) => Answered,
                            (Recovering, Some(state)) => Rebindable {
                                answered: state == "ready",
                            },
                            _ => unreachable!(),
                        };
                        assert_eq!(
                            actual, expected,
                            "{members:?} {binding:?} current={current} reported={replacement_reported}"
                        );
                        assert_eq!(actual.rebound_status(), status);
                        assert_eq!(actual.current(), status.is_some());
                    }
                }
            }
        }
    }
}
