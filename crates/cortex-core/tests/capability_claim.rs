mod support;
use cortex_core::lifecycle::{self, capability_claim, TaskMachine};
use serde_json::{json, Value};
use support::*;

const ATTEMPT: &str = "xa_claim";

fn claim() -> Value {
    json!({"assignment_outcome":"failed","objective_status":"partial","remaining":["Implement"],
        "blocker":{"kind":"tool_unavailable","capability":"Execution capacity",
            "detail":"This execution ended before implementation and verification could be completed; no technical access refusal was observed."}})
}

fn fixture() -> (Project, cortex_core::Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
             VALUES ('ch_w','h','t','p','worker','a',?,1,'now')",
            [ATTEMPT],
        )?;
        db.execute(
            "INSERT INTO acp_host_sessions VALUES ('native_s',?,'t','{}','{}','[]','now',NULL)",
            [p.0.to_str()],
        )?;
        lifecycle::event_tx(db, "t", "ASSIGNMENT_CREATED", json!({"assignment_ref":"a","node":"work","revision":1}))?;
        Ok(())
    })
    .unwrap();
    (p, s)
}

fn update(s: &cortex_core::Store, seq: i64, value: Value) {
    s.write(|db| {
        db.execute(
            "INSERT INTO host_updates VALUES ('native_s',?,?,'now')",
            (seq, value.to_string()),
        )?;
        Ok(())
    })
    .unwrap();
}

fn refuse(s: &cortex_core::Store, result: &Value) -> bool {
    s.read(|db| capability_claim::refuse_tx(db, "t", ATTEMPT, "a", result, false))
        .unwrap()
}

/// Owner store 2026-12-11: a Codex worker read files for a minute and failed its
/// assignment with `tool_unavailable` "Execution capacity" although nothing had failed.
/// Such a claim is refused (bounded) until a failure of the attempt is observed.
#[test]
fn an_evidence_free_capability_blocker_is_refused_twice_then_accepted() {
    let (_p, s) = fixture();
    let result = claim();
    // Completed reads and a refused result_submit of its own are no evidence.
    update(
        &s,
        1,
        json!({"sessionUpdate":"tool_call_update","toolCallId":format!("{ATTEMPT}:r1"),"status":"completed",
        "rawInput":{"server":"cortex","tool":"project_read"}}),
    );
    update(
        &s,
        2,
        json!({"sessionUpdate":"tool_call","toolCallId":format!("{ATTEMPT}:sub"),"title":"worker-general: mcp__cortex__result_submit"}),
    );
    update(
        &s,
        3,
        json!({"sessionUpdate":"tool_call_update","toolCallId":format!("{ATTEMPT}:sub"),"status":"failed"}),
    );
    update(
        &s,
        4,
        json!({"sessionUpdate":"tool_call_update","toolCallId":format!("{ATTEMPT}:sub2"),"status":"failed",
        "rawInput":{"server":"cortex","tool":"result_submit"}}),
    );
    // Another attempt's failure is not this attempt's.
    update(
        &s,
        5,
        json!({"sessionUpdate":"tool_call_update","toolCallId":"xa_other:x","status":"failed"}),
    );
    assert!(refuse(&s, &result));
    // A blocker the runtime derived, another blocker kind, a cited failed check, a
    // refusal the service saw on the channel: never refused.
    let mut derived = claim();
    derived["blocker"]["derived"] = json!("turn_not_finished");
    assert!(!refuse(&s, &derived));
    let mut owner = claim();
    owner["blocker"]["kind"] = json!("owner_decision");
    assert!(!refuse(&s, &owner));
    let mut checked = claim();
    checked["checks"] = json!([{"name":"tests","outcome":"failed","tool_call_ref":"f"}]);
    assert!(!refuse(&s, &checked));
    assert!(!s
        .read(|db| capability_claim::refuse_tx(db, "t", ATTEMPT, "a", &result, true))
        .unwrap());
    // Bounded: after two refusals in this attempt the claim is accepted as before.
    for n in 0..capability_claim::REFUSAL_LIMIT {
        assert!(refuse(&s, &result), "refusal {n}");
        s.write(|db| {
            lifecycle::event_tx(db, "t", "WORKER_RESULT_REFUSED",
                json!({"channel_id":"ch_w","attempt":ATTEMPT,"assignment_ref":"a","code":capability_claim::UNOBSERVED_CODE}))?;
            Ok(())
        })
        .unwrap();
    }
    assert!(!refuse(&s, &result));
}

#[test]
fn an_observed_failure_of_the_attempt_keeps_the_claim() {
    let observed: Vec<Box<dyn Fn(&cortex_core::Store)>> = vec![
        Box::new(|s| {
            update(
                s,
                9,
                json!({"sessionUpdate":"tool_call_update","toolCallId":format!("{ATTEMPT}:exec"),
            "status":"failed","_meta":{"cortexToolFailure":{"code":"broker_command_failed"}}}),
            )
        }),
        Box::new(|s| {
            s.write(|db| { lifecycle::event_tx(db, "t", "NATIVE_PERMISSION_DECIDED",
            json!({"channel_id":"ch_w","decider":"runtime","outcome":{"optionId":"reject","outcome":"selected"}}))?; Ok(()) }).unwrap()
        }),
        Box::new(|s| {
            s.write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_PERMISSION_CANCELLED",
                    json!({"channel_id":"ch_w","outcome":{"outcome":"cancelled"}}),
                )?;
                Ok(())
            })
            .unwrap()
        }),
        Box::new(|s| {
            s.write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_COMMAND_DIAGNOSTIC",
                    json!({"channel_id":"ch_w","class":"invalid_cwd"}),
                )?;
                Ok(())
            })
            .unwrap()
        }),
        Box::new(|s| {
            s.write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_COMMAND_STARTED",
                    json!({"channel_id":"ch_w","ref":"native-command:1"}),
                )?;
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_COMMAND_FINISHED",
                    json!({"receipt":{"tool_call_ref":"native-command:1",
                "observation":{"exit_code":127,"failure":null}}}),
                )?;
                Ok(())
            })
            .unwrap()
        }),
        Box::new(|s| {
            s.write(|db| { db.execute("INSERT INTO runtime_requests VALUES ('t','k','ch_w','command_run','d',?)",
            [json!({"complete":true,"receipt":{"exit_code":0,"failure":"sandbox_unavailable:bwrap"}}).to_string()])?; Ok(()) }).unwrap()
        }),
        Box::new(|s| {
            s.write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_RESOURCE_WAITING",
                    json!({"assignment_ref":"a","reason":"memory_critical","wait_id":"w"}),
                )?;
                Ok(())
            })
            .unwrap()
        }),
    ];
    for (n, observe) in observed.iter().enumerate() {
        let (_p, s) = fixture();
        assert!(refuse(&s, &claim()), "case {n} before");
        observe(&s);
        assert!(!refuse(&s, &claim()), "case {n} after");
    }
    // A command that succeeded and an allowed permission are no failures.
    let (_p, s) = fixture();
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_PERMISSION_DECIDED",
            json!({"channel_id":"ch_w","outcome":{"optionId":"allow-once","outcome":"selected"}}),
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COMMAND_STARTED",
            json!({"channel_id":"ch_w","ref":"native-command:2"}),
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COMMAND_FINISHED",
            json!({"receipt":{"tool_call_ref":"native-command:2",
            "observation":{"exit_code":0,"failure":null}}}),
        )?;
        Ok(())
    })
    .unwrap();
    assert!(refuse(&s, &claim()));
}

/// A failed attempt whose capability blocker had no observed failure names its engine
/// and model, so the retry prefers another eligible route.
#[test]
fn an_evidence_free_failure_names_its_route_for_the_retry() {
    let (_p, s) = fixture();
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_ROUTE_SELECTED",
            json!({"assignment_ref":"a","node":"work","route_engine":"codex-acp","model":"gpt-x"}),
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "WORKER_FAILED",
            json!({"assignment_ref":"a","attempt_id":ATTEMPT,"result":claim()}),
        )?;
        Ok(())
    })
    .unwrap();
    let routes = s
        .read(|db| capability_claim::unobserved_routes_tx(db, "t"))
        .unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0]["engine"], "codex-acp");
    assert_eq!(routes[0]["model"], "gpt-x");
    // Once a failure of that attempt is observed the failure is genuine.
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COMMAND_DIAGNOSTIC",
            json!({"channel_id":"ch_w"}),
        )?;
        Ok(())
    })
    .unwrap();
    assert!(s
        .read(|db| capability_claim::unobserved_routes_tx(db, "t"))
        .unwrap()
        .is_empty());
}
