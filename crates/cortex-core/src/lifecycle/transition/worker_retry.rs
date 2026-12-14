//! Pure decisions for an observed, terminated attempt. The caller collects
//! question verdicts and applies the commands under one transaction.
use super::question::RestartDecision;
use serde_json::Value;
use std::collections::BTreeMap;

/// The caller has ruled out both a stored and a published worker result.
/// Only the dispatch binding expires. A provisioned worker must have a
/// confirmed exit, while an unprovisioned assignment had no process to lose.
pub(crate) fn retry_basis(assignment: &str, attempt: Option<&str>) -> Value {
    let condition = match attempt {
        Some(_) => "process_exited_without_result",
        None => "assignment_not_provisioned",
    };
    serde_json::json!({
        "changed_condition": condition,
        "invalidated_result": {
            "kind": "assignment_binding",
            "assignment_ref": assignment,
            "attempt_id": attempt,
        },
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkerCommand {
    WaitForOwner,
    RecoverAnswered,
    #[default]
    RetryLost,
}

#[derive(Default)]
pub struct RetrySnapshot {
    questions: BTreeMap<(String, String), WorkerCommand>,
}

impl RetrySnapshot {
    /// An unanswered member takes precedence even if another answer was
    /// recorded later. Different attempts cannot inherit each other's waits.
    pub fn observe(&mut self, assignment: &str, attempt: &str, decision: RestartDecision) -> bool {
        let next = match decision {
            RestartDecision::WaitForOwner => WorkerCommand::WaitForOwner,
            RestartDecision::Answered => WorkerCommand::RecoverAnswered,
            _ => return false,
        };
        let command = self
            .questions
            .entry((assignment.into(), attempt.into()))
            .or_default();
        if *command != WorkerCommand::WaitForOwner {
            *command = next;
        }
        true
    }

    pub fn reconcile_stopped_worker(&self, assignment: &str, attempt: &str) -> WorkerCommand {
        self.questions
            .get(&(assignment.into(), attempt.into()))
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionDecision {
    Known,
    Reverify,
    BlockUnknown,
}

/// A wrapped host response records delivery in the outer complete flag.
/// Only its settled structured content describes the command itself.
pub(crate) fn command_record(operation: &str, mut record: Value) -> Option<Value> {
    if operation != "outside_command" || !record["reply"].is_object() {
        return Some(record);
    }
    let nested = &record["reply"]["structuredContent"];
    if record["tool_call_ref"].is_null() && nested["tool_call_ref"].is_null() {
        // A refusal and a launch interrupted before a reference was bound
        // have no identity. Only the latter carries a successful transport
        // reply, which must corroborate the host's no-launch evidence.
        let refused = record["reply"]["isError"] == true && nested.is_null();
        let never_launched = record["reply"]["isError"] == false
            && record["failure"] == "command_not_started"
            // Startup reconciliation and the live monitor use different
            // witnesses for the same pre-launch failure. The monitor also
            // records the exact reason preparation failed.
            && (record["settlement_evidence"] == "not_launched"
                || (record["settlement_evidence"] == "outside_command_monitor"
                    && record["cause"].as_str().is_some_and(|s| !s.is_empty())))
            && record["outcome"] == "not_started"
            && record["complete"] == false
            && record["settled"] == true
            && record["launched"] == false
            && record["exit_code"].is_null()
            && record["signal"].is_null()
            && [
                "failure",
                "settlement_evidence",
                "outcome",
                "complete",
                "settled",
                "launched",
                "exit_code",
                "signal",
                "cause",
            ]
            .iter()
            .all(|&field| record.get(field) == nested.get(field));
        return (refused || never_launched).then_some(record);
    }
    if !nested["tool_call_ref"].is_string()
        || (!record["tool_call_ref"].is_null()
            && record["tool_call_ref"] != nested["tool_call_ref"])
        || record["reply"]["isError"] != false
        || nested["settled"] != true
    {
        return None;
    }
    let envelope = record["settled"].is_null() && record["complete"] == true;
    if !envelope
        && (record["settled"] != true
            || !record["tool_call_ref"].is_string()
            || [
                "complete",
                "exit_code",
                "large_output_id",
                "failure",
                "cause",
                "signal",
            ]
            .iter()
            .any(|&field| record.get(field).is_some() && record[field] != nested[field]))
    {
        return None;
    }
    let mut receipt = nested.clone();
    receipt["reply"] = record["reply"].take();
    Some(receipt)
}

// Decode only settlement facts. The JSON reader skips retained command
// output, file bodies and transport content instead of allocating them.
// Preserve absent versus explicit null fields for envelope comparison.
#[derive(Clone)]
pub(crate) struct ActionReceipt(Value);

impl<'de> serde::Deserialize<'de> for ActionReceipt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Facts;
        impl<'de> serde::de::Visitor<'de> for Facts {
            type Value = ActionReceipt;
            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a receipt object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<ActionReceipt, A::Error> {
                let mut facts = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value = match key.as_str() {
                        "reply" | "structuredContent" => map
                            .next_value::<Option<ActionReceipt>>()?
                            .map_or(Value::Null, |v| v.0),
                        "complete"
                        | "status"
                        | "settled"
                        | "settled_by"
                        | "settled_at"
                        | "outcome_unknown"
                        | "outcome"
                        | "failure"
                        | "launched"
                        | "exit_code"
                        | "signal"
                        | "settlement_evidence"
                        | "isError"
                        | "tool_call_ref"
                        | "large_output_id"
                        | "cause" => map.next_value::<Value>()?,
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                            continue;
                        }
                    };
                    if facts.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate receipt field"));
                    }
                }
                Ok(ActionReceipt(Value::Object(facts)))
            }
        }
        deserializer.deserialize_map(Facts)
    }
}

impl ActionReceipt {
    /// Close-as-is records an explicit release with integer SQLite flags.
    /// This is not a process observation, a retry permit or a known result.
    pub(crate) fn closed_as_is(&self) -> bool {
        self.0["settled_by"] == "owner_close_as_is"
            && self.0["settled"] == 1
            && self.0["outcome_unknown"] == 1
            && self.0["settled_at"].as_str().is_some_and(|s| !s.is_empty())
            && self.0["complete"] != true
            && self.0["reply"]["structuredContent"]["settled"] != false
    }

    /// Keep only the information needed to identify an uncertain effect.
    /// Output and attachment bodies must not grow the recovery event.
    pub(crate) fn effect(
        actor: String,
        request: String,
        operation: String,
        raw: &str,
    ) -> serde_json::Result<Value> {
        #[derive(Default, serde::Deserialize)]
        #[serde(default)]
        struct Details {
            path: Value,
            argv: Value,
            cwd: Value,
            tool_call_ref: Value,
        }
        let details = serde_json::from_str::<Option<Details>>(raw)?.unwrap_or_default();
        let mut item = serde_json::json!({"actor":actor,"request":request,"operation":operation});
        for (key, value) in [
            ("path", details.path),
            ("argv", details.argv),
            ("cwd", details.cwd),
            ("tool_call_ref", details.tool_call_ref),
        ] {
            if !value.is_null() {
                item[key] = value;
            }
        }
        Ok(item)
    }

    /// The host may have proved process termination without observing the
    /// command's effect. Never use this weaker fact to authorize a retry.
    pub(crate) fn process_settled(self, operation: &str) -> bool {
        if self.0["settled"] == false
            || self.0["reply"]["structuredContent"]["settled"] == false
            || self.0["settled_by"] == "runtime_reverify"
        {
            return false;
        }
        command_record(operation, self.0)
            .is_some_and(|receipt| receipt["settled"] == true || action_outcome_known(&receipt))
    }

    /// Withdrawing a previously recorded uncertainty requires affirmative
    /// evidence of an exit on the same command, beyond transport completion.
    pub(crate) fn confirmed_exit(self, operation: &str, call: &str) -> bool {
        self.0["tool_call_ref"] == call
            && self.0["launched"] != false
            && self.clone().decide("runtime_restart", operation) == ActionDecision::Known
            && command_record(operation, self.0).is_some_and(|record| {
                record["tool_call_ref"] == call
                    && record["settled"] == true
                    && record["launched"] != false
                    && record["exit_code"].is_i64()
                    && record["signal"].is_null()
            })
    }

    pub(crate) fn decide(self, class: &str, operation: &str) -> ActionDecision {
        decide_action(class, operation, self.0)
    }
}

fn uncertain(receipt: &Value) -> bool {
    receipt["outcome_unknown"] == true
        || receipt["outcome_unknown"] == 1
        || receipt["failure"] == "command_outcome_unknown"
        || receipt["settled"] == false
        || receipt["settled_by"] == "runtime_reverify"
}

/// A settled command needs a recorded end or proof that it never started.
/// Explicit uncertainty takes priority over an outer transport success.
pub fn action_outcome_known(receipt: &Value) -> bool {
    if uncertain(receipt) {
        return false;
    }
    let inner = &receipt["reply"]["structuredContent"];
    if (inner["complete"].is_boolean()
        || inner["settled"].is_boolean()
        || inner["outcome"] == "unknown"
        || inner["outcome"] == "not_started"
        || uncertain(inner))
        && !action_outcome_known(inner)
    {
        return false;
    }
    let settled = receipt["settled"] == true;
    let proven_exit = receipt["exit_code"].is_i64()
        || matches!(
            receipt["settlement_evidence"].as_str(),
            Some("supervisor_finished" | "supervisor_gone_pid_namespace")
        );
    // A legacy provisional outcome is resolved only by a positive end
    // witness. An explicit outcome_unknown flag above always wins.
    if receipt["outcome"] == "unknown" {
        return settled && proven_exit;
    }
    let observed_end = proven_exit || receipt["signal"].is_i64();
    if receipt["outcome"] == "not_started" || receipt["failure"] == "command_not_started" {
        return settled && receipt["launched"] == false && !observed_end;
    }
    receipt["complete"] == true
        || (receipt["complete"] == 1 && proven_exit)
        || (receipt["complete"].is_null() && receipt["status"] == "complete")
        || (settled
            && (observed_end
                || matches!(
                    receipt["failure"].as_str(),
                    Some(
                        "timeout" | "owner_stopped" | "runtime_stopped" | "deletion_not_confirmed"
                    )
                )))
}

fn decide_action(class: &str, operation: &str, receipt: Value) -> ActionDecision {
    if class == "runtime_restart"
        && !matches!(operation, "outside_command" | "command_run")
        && receipt["settled"] == true
        && receipt["settled_by"] == "runtime_reverify"
    {
        return ActionDecision::Reverify;
    }
    if !action_outcome_known(&receipt) {
        return ActionDecision::BlockUnknown;
    }
    if command_record(operation, receipt).is_some_and(|record| action_outcome_known(&record)) {
        ActionDecision::Known
    } else {
        ActionDecision::BlockUnknown
    }
}

pub fn reconcile_action(class: &str, operation: &str, receipt: &Value) -> ActionDecision {
    <ActionReceipt as serde::Deserialize>::deserialize(receipt)
        .map_or(ActionDecision::BlockUnknown, |r| r.decide(class, operation))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_invalidates_only_the_checked_binding() {
        assert_eq!(
            retry_basis("a", Some("x")),
            json!({
                "changed_condition": "process_exited_without_result",
                "invalidated_result": {
                    "kind": "assignment_binding", "assignment_ref": "a", "attempt_id": "x"
                }
            })
        );
        let unstarted = retry_basis("b", None);
        assert_eq!(unstarted["changed_condition"], "assignment_not_provisioned");
        assert_eq!(unstarted["invalidated_result"]["assignment_ref"], "b");
        assert!(unstarted["invalidated_result"]["attempt_id"].is_null());
    }

    #[test]
    fn exact_attempt_and_open_question_take_precedence_in_any_order() {
        use RestartDecision::{Answered, WaitForOwner};
        for decisions in [[Answered, WaitForOwner], [WaitForOwner, Answered]] {
            let mut snapshot = RetrySnapshot::default();
            for decision in decisions {
                assert!(snapshot.observe("a", "x", decision));
            }
            assert!(snapshot.observe("b", "y", Answered));
            for inactive in [
                RestartDecision::NotRestart,
                RestartDecision::Superseded,
                RestartDecision::Replaced,
                RestartDecision::Rebindable { answered: false },
                RestartDecision::Rebindable { answered: true },
            ] {
                assert!(!snapshot.observe("a", "x", inactive));
                assert!(!snapshot.observe("c", "z", inactive));
            }
            assert_eq!(
                snapshot.reconcile_stopped_worker("a", "x"),
                WorkerCommand::WaitForOwner
            );
            assert_eq!(
                snapshot.reconcile_stopped_worker("b", "y"),
                WorkerCommand::RecoverAnswered
            );
            for (assignment, attempt) in [("a", "y"), ("b", "x"), ("c", "z")] {
                assert_eq!(
                    snapshot.reconcile_stopped_worker(assignment, attempt),
                    WorkerCommand::RetryLost
                );
            }
        }
    }

    #[test]
    fn before_reference_creation_only_matching_no_launch_evidence_settles() {
        let mut receipt = json!({"failure":"command_not_started","outcome":"not_started",
            "settlement_evidence":"not_launched","cause":"not_launched","launched":false,
            "complete":false,"settled":true,"exit_code":null});
        receipt["reply"] = json!({"isError":false,"structuredContent":receipt.clone()});
        let check = |value: &Value| {
            let facts: ActionReceipt = serde_json::from_value(value.clone()).unwrap();
            (
                facts.process_settled("outside_command"),
                reconcile_action("worker_lost", "outside_command", value),
            )
        };
        assert_eq!(check(&receipt), (true, ActionDecision::Known));
        let mut monitor = receipt.clone();
        monitor["settlement_evidence"] = json!("outside_command_monitor");
        monitor["cause"] = json!("outside_command_preparation_failed");
        assert_eq!(check(&monitor), (false, ActionDecision::BlockUnknown));
        monitor["reply"]["structuredContent"]["settlement_evidence"] =
            monitor["settlement_evidence"].clone();
        monitor["reply"]["structuredContent"]["cause"] = monitor["cause"].clone();
        assert_eq!(check(&monitor), (true, ActionDecision::Known));
        for field in ["cause", "launched", "settled", "failure", "outcome"] {
            let mut conflict = monitor.clone();
            conflict["reply"]["structuredContent"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert_eq!(check(&conflict), (false, ActionDecision::BlockUnknown));
        }
        monitor["launched"] = json!(true);
        monitor["reply"]["structuredContent"]["launched"] = json!(true);
        assert_eq!(check(&monitor), (false, ActionDecision::BlockUnknown));
        for (field, invalid) in [
            ("launched", json!(true)),
            ("settled", json!(false)),
            ("exit_code", json!(0)),
            ("settlement_evidence", json!("process_group_gone")),
        ] {
            let mut conflict = receipt.clone();
            conflict["reply"]["structuredContent"][field] = invalid;
            assert_eq!(check(&conflict), (false, ActionDecision::BlockUnknown));
        }
    }

    #[test]
    fn owner_close_releases_only_the_checkout_and_preserves_uncertainty() {
        let receipt = json!({"complete":false,"settled":1,"outcome_unknown":1,
            "settled_by":"owner_close_as_is","settled_at":"now"});
        let facts: ActionReceipt = serde_json::from_value(receipt.clone()).unwrap();
        assert!(facts.closed_as_is());
        assert!(!facts.process_settled("outside_command"));
        for operation in ["outside_command", "command_run", "project_edit"] {
            assert_eq!(
                reconcile_action("runtime_restart", operation, &receipt),
                ActionDecision::BlockUnknown
            );
        }
        for missing in ["settled", "outcome_unknown", "settled_by", "settled_at"] {
            let mut partial = receipt.clone();
            partial.as_object_mut().unwrap().remove(missing);
            assert!(!serde_json::from_value::<ActionReceipt>(partial)
                .unwrap()
                .closed_as_is());
        }
    }

    #[test]
    fn outside_receipt_requires_consistent_identity_and_settlement() {
        let mut receipt = json!({"complete":true,"tool_call_ref":"call",
            "reply":{"isError":false,"structuredContent":{"tool_call_ref":"call","settled":true,
                "complete":true,"exit_code":0,"output":"omitted"}}});
        let decide = |r: &Value| reconcile_action("runtime_restart", "outside_command", r);
        assert_eq!(
            decide(&json!({"complete":true,"reply":{"isError":false}})),
            ActionDecision::BlockUnknown
        );
        assert_eq!(
            decide(&json!({"complete":true,"reply":{"isError":true}})),
            ActionDecision::Known
        );
        assert_eq!(decide(&receipt), ActionDecision::Known);
        receipt["tool_call_ref"] = json!("foreign");
        assert_eq!(decide(&receipt), ActionDecision::BlockUnknown);
        receipt["tool_call_ref"] = json!("call");
        receipt["reply"]["structuredContent"]["outcome_unknown"] = json!(true);
        assert_eq!(decide(&receipt), ActionDecision::BlockUnknown);
    }

    #[test]
    fn restart_reverification_never_replays_commands_with_unknown_effects() {
        use ActionDecision::*;
        let unknown = json!({"settled":true,"outcome":"unknown","settled_by":"runtime_reverify"});
        for operation in ["command_run", "outside_command"] {
            for class in ["runtime_restart", "worker_lost"] {
                assert_eq!(reconcile_action(class, operation, &unknown), BlockUnknown);
                assert_eq!(
                    reconcile_action(class, operation, &json!({"settled":false})),
                    BlockUnknown
                );
                assert_eq!(
                    reconcile_action(
                        class,
                        operation,
                        &json!({"settled":true,"outcome":"not_started","launched":false})
                    ),
                    Known
                );
                assert_eq!(
                    reconcile_action(class, operation, &json!({"complete":true,"exit_code":1})),
                    Known
                );
            }
        }
        assert_eq!(
            reconcile_action("runtime_restart", "project_edit", &unknown),
            Reverify
        );
        assert_eq!(
            reconcile_action("worker_lost", "project_edit", &unknown),
            BlockUnknown
        );
    }

    #[test]
    fn only_a_proven_exit_can_resolve_a_provisional_unknown() {
        assert!(action_outcome_known(
            &json!({"settled":true,"complete":false,"outcome":"unknown","exit_code":0})
        ));
        assert!(!action_outcome_known(&json!({
            "complete": true,
            "reply": {"structuredContent": {
                "settled": true, "complete": false, "outcome": "unknown"
            }}
        })));
        assert_eq!(
            reconcile_action(
                "worker_lost",
                "project_edit",
                &json!({"settled":true,"complete":false,"outcome_unknown":true,"exit_code":0})
            ),
            ActionDecision::BlockUnknown
        );
    }
}
