//! Deterministic lifecycle decisions. Callers bind facts to the current
//! execution and apply the returned commands in the same store transaction.
//! No decision here can dispatch a worker, change ownership or grant evidence.
use std::collections::BTreeSet;

pub mod question;
pub mod task;
pub mod worker_retry;

/// All packets for one accepted execution, in queue event order.
/// The caller binds task, revision, producer, assignment and completion event.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReviewSnapshot {
    pub reviews: Vec<ReviewAssignment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewAssignment {
    pub node: String,
    pub status: ReviewStatus,
    pub assigned: bool,
    pub has_result: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Unknown,
}

impl ReviewAssignment {
    fn replaceable(&self) -> bool {
        self.status == ReviewStatus::Pending && !self.assigned && !self.has_result
    }
}

/// An exact observation. Incomplete evidence must not be interpreted as
/// an empty set of paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewEvent {
    ScopeObserved {
        node: String,
        parallel: bool,
        has_paths: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supersession {
    ReviewAlreadyBound,
    ScopeChanged,
    FinalReview,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReviewCommand {
    Supersede {
        node: String,
        replacement: Option<String>,
        reason: Supersession,
    },
    Queue {
        node: String,
    },
}

/// A different path fingerprint can replace a pending packet, but cannot
/// start another review of an execution already claimed or settled.
pub fn reconcile_node_review(snapshot: &ReviewSnapshot, event: ReviewEvent) -> Vec<ReviewCommand> {
    let ReviewEvent::ScopeObserved {
        node,
        parallel,
        has_paths,
    } = event;
    let bound = snapshot.reviews.iter().find(|row| !row.replaceable());
    let existing = snapshot.reviews.iter().any(|row| row.node == node);
    let queue = bound.is_none() && !existing && parallel && has_paths;
    let (keep, reason) = if let Some(review) = bound {
        (Some(&review.node), Supersession::ReviewAlreadyBound)
    } else if existing || queue {
        (Some(&node), Supersession::ScopeChanged)
    } else {
        (None, Supersession::FinalReview)
    };

    // Replayed queue events can point at one current row. A conflicting
    // observation of that row always protects the binding.
    let mut protected: BTreeSet<_> = snapshot
        .reviews
        .iter()
        .filter(|row| !row.replaceable())
        .map(|row| &row.node)
        .collect();
    protected.extend(keep);
    let mut commands = Vec::new();
    for row in &snapshot.reviews {
        if protected.insert(&row.node) {
            commands.push(ReviewCommand::Supersede {
                node: row.node.clone(),
                replacement: keep.cloned(),
                reason,
            });
        }
    }
    if queue {
        commands.push(ReviewCommand::Queue { node });
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(node: &str) -> ReviewAssignment {
        ReviewAssignment {
            node: node.into(),
            status: ReviewStatus::Pending,
            assigned: false,
            has_result: false,
        }
    }

    fn observe(parallel: bool, has_paths: bool) -> ReviewEvent {
        ReviewEvent::ScopeObserved {
            node: "current".into(),
            parallel,
            has_paths,
        }
    }

    #[test]
    fn obsolete_packet_is_retired_before_claim_or_deferred_to_final_review() {
        let old = pending("old");
        let snapshot = ReviewSnapshot {
            reviews: vec![old.clone(), old],
        };
        assert_eq!(
            reconcile_node_review(&snapshot, observe(true, true)),
            vec![
                ReviewCommand::Supersede {
                    node: "old".into(),
                    replacement: Some("current".into()),
                    reason: Supersession::ScopeChanged
                },
                ReviewCommand::Queue {
                    node: "current".into()
                }
            ]
        );
        for (parallel, has_paths) in [(true, false), (false, true), (false, false)] {
            assert_eq!(
                reconcile_node_review(&snapshot, observe(parallel, has_paths)),
                vec![ReviewCommand::Supersede {
                    node: "old".into(),
                    replacement: None,
                    reason: Supersession::FinalReview
                }]
            );
        }
    }

    #[test]
    fn review_queue_is_idempotent_and_protects_every_binding() {
        // Empty through two rows, including duplicate or conflicting observations.
        let mut choices = vec![None];
        for node in ["old", "current"] {
            for status in [
                ReviewStatus::Pending,
                ReviewStatus::Running,
                ReviewStatus::Completed,
                ReviewStatus::Failed,
                ReviewStatus::Cancelled,
                ReviewStatus::Unknown,
            ] {
                for assigned in [false, true] {
                    for has_result in [false, true] {
                        choices.push(Some(ReviewAssignment {
                            node: node.into(),
                            status,
                            assigned,
                            has_result,
                        }));
                    }
                }
            }
        }
        let mut cases = 0;
        for left in &choices {
            for right in &choices {
                let snapshot = ReviewSnapshot {
                    reviews: left.iter().chain(right.iter()).cloned().collect(),
                };
                let protected: Vec<_> = snapshot
                    .reviews
                    .iter()
                    .filter(|row| {
                        row.status != ReviewStatus::Pending || row.assigned || row.has_result
                    })
                    .cloned()
                    .collect();
                for parallel in [false, true] {
                    for has_paths in [false, true] {
                        cases += 1;
                        let event = observe(parallel, has_paths);
                        let commands = reconcile_node_review(&snapshot, event.clone());
                        assert_eq!(commands, reconcile_node_review(&snapshot, event.clone()));
                        let mut next = ReviewSnapshot {
                            reviews: snapshot.reviews.clone(),
                        };
                        let mut queued = false;
                        for command in commands {
                            match command {
                                ReviewCommand::Supersede { node, .. } => {
                                    assert!(!queued && next.reviews.iter().any(|r| r.node == node));
                                    assert!(protected.iter().all(|r| r.node != node));
                                    next.reviews.retain(|row| row.node != node);
                                }
                                ReviewCommand::Queue { node } => {
                                    assert!(
                                        parallel && has_paths && !queued && next.reviews.is_empty()
                                    );
                                    assert_eq!(node, "current");
                                    queued = true;
                                    next.reviews.push(pending(&node));
                                }
                            }
                        }
                        if protected.is_empty() {
                            let had_current = snapshot.reviews.iter().any(|r| r.node == "current");
                            assert_eq!(
                                !next.reviews.is_empty(),
                                had_current || (parallel && has_paths)
                            );
                            assert!(next.reviews.iter().all(|r| r.node == "current"));
                            assert!(!had_current || !queued);
                        } else {
                            assert!(protected.iter().all(|r| next.reviews.contains(r)));
                            assert!(next
                                .reviews
                                .iter()
                                .all(|r| protected.iter().any(|p| p.node == r.node)));
                        }
                        assert!(reconcile_node_review(&next, event).is_empty());
                    }
                }
            }
        }
        assert_eq!(cases, 9604);
    }
}
