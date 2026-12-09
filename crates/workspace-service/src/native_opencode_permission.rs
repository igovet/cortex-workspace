//! Grant one OpenCode permission only after checking every operation in the program.
//! Other JavaScript follows the normal native permission policy.
use cortex_core::channels::Identity;
use serde_json::Value;

mod program;
use program::direct_gateway_calls;

pub(super) fn gateway_once(
    request: &Value,
    identity: &Identity,
    external_servers: &[String],
) -> Option<String> {
    let call = &request["toolCall"];
    if call["name"] != "execute" || call["kind"] != "other" {
        return None;
    }
    let calls = direct_gateway_calls(call["rawInput"]["code"].as_str()?)?;
    let catalogue = cortex_engine::schema::catalogue(
        &identity.role,
        identity.profile.as_deref(),
        identity.stage.as_deref(),
    )
    .ok()?;
    for (server, name) in calls {
        if server.is_empty() {
            continue;
        }
        if server != "cortex" {
            // OpenCode's `execute` wrapper does not retain the MCP server name in
            // the permission request.  Admit only an exact server attached to this
            // session; the external relay still authenticates the tool/grant.
            if identity.profile.as_deref().is_some_and(|profile| {
                matches!(profile, "senior-consultant" | "worker-senior-consultant")
            }) || !external_servers
                .iter()
                .any(|configured| configured == &server)
            {
                return None;
            }
        } else if !super::native_instructions::supports(identity.stage.as_deref(), &name)
            || !catalogue.iter().any(|tool| tool["name"] == name)
        {
            return None;
        }
    }
    request["options"]
        .as_array()?
        .iter()
        .find(|o| o["kind"] == "allow_once")?["optionId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn identity(role: &str, profile: Option<&str>, stage: Option<&str>) -> Identity {
        Identity {
            task: "task".into(),
            attempt: "attempt".into(),
            principal: role.into(),
            epoch: 1,
            role: role.into(),
            profile: profile.map(str::to_owned),
            stage: stage.map(str::to_owned),
            read_only: false,
            assignment: None,
            session: Some("session".into()),
        }
    }

    fn request(tool: &str, options: Value) -> Value {
        json!({
            "toolCall": {
                "name": "execute",
                "kind": "other",
                "rawInput": {"code": format!("return await tools.cortex.{tool}({{}});")}
            },
            "options": options
        })
    }

    #[test]
    fn every_served_role_stage_tool_gets_only_the_one_shot_option() {
        let snapshot: Value =
            serde_json::from_str(include_str!("../../cortex-engine/schema/tools.json")).unwrap();
        let mut cases = Vec::new();
        for key in snapshot["catalogues"].as_object().unwrap().keys() {
            let mut fields = key.split('|');
            let role = fields.next().unwrap();
            let profile = fields.next().filter(|value| !value.is_empty());
            let stage = fields.next().filter(|value| !value.is_empty());
            cases.push((role, profile, stage));
        }
        for stage in [
            "planning",
            "reconciling",
            "technical_recovery",
            "owner_decision",
            "active_steering",
            "shared_conflict",
            "handoff",
            "dependency_handoff",
            "peer_coordination",
        ] {
            cases.push(("coordinator", None, Some(stage)));
        }
        let options = json!([
            {"optionId":"allow-once", "kind":"allow_once"},
            {"optionId":"always", "kind":"allow_always"},
            {"optionId":"deny", "kind":"reject_once"}
        ]);
        let mut checked = 0;
        let total_cases = cases.len();
        let mut tool_names = std::collections::BTreeSet::new();
        for (role, profile, stage) in cases {
            let identity = identity(role, profile, stage);
            let tools = cortex_engine::schema::catalogue(role, profile, stage).unwrap();
            for tool in tools {
                let name = tool["name"].as_str().unwrap();
                if !super::super::native_instructions::supports(stage, name) {
                    continue;
                }
                let result = gateway_once(&request(name, options.clone()), &identity, &[]);
                assert_eq!(
                    result.as_deref(),
                    Some("allow-once"),
                    "{role}/{stage:?}/{name}"
                );
                checked += 1;
                tool_names.insert(name.to_owned());
            }
        }
        eprintln!("OpenCode Cortex gateway: {total_cases} role/stage combinations, {checked} one-shot authorizations, {} unique tools", tool_names.len());
        assert!(checked > total_cases);
    }

    #[test]
    fn gateway_rejects_wrong_role_stage_and_persistent_or_missing_consent() {
        let worker = identity("worker", Some("worker-explorer"), Some("execution"));
        let once = json!([{"optionId":"once", "kind":"allow_once"}]);
        let persistent = json!([{"optionId":"always", "kind":"allow_always"}]);
        assert_eq!(
            gateway_once(&request("project_read", once.clone()), &worker, &[]),
            Some("once".into())
        );
        assert_eq!(
            gateway_once(&request("project_read", persistent), &worker, &[]),
            None
        );
        let review = identity("worker", Some("worker-code-reviewer"), Some("review"));
        assert_eq!(
            gateway_once(&request("project_write", once.clone()), &review, &[]),
            None
        );
        assert_eq!(
            gateway_once(&request("project_read", json!([])), &worker, &[]),
            None
        );

        let unknown = identity("worker", Some("worker-does-not-exist"), Some("execution"));
        assert_eq!(
            gateway_once(&request("project_read", once.clone()), &unknown, &[]),
            None
        );
        let coordinator = identity("coordinator", None, Some("technical_recovery"));
        assert_eq!(
            gateway_once(&request("result_submit", once.clone()), &coordinator, &[]),
            None
        );
        let malformed = json!({
            "toolCall": {"name":"execute", "kind":"other", "rawInput":
                {"code":"return await tools.cortex.project_read({}); extra"}},
            "options": once
        });
        assert_eq!(gateway_once(&malformed, &worker, &[]), None);
    }

    #[test]
    fn opencode_direct_gateway_call_consumes_entire_input() {
        assert_eq!(
            direct_gateway_calls(
                r#"return await tools.cortex.project_read({"path":"notes.txt"});"#
            ),
            Some(vec![("cortex".into(), "project_read".into())])
        );
        assert_eq!(
            direct_gateway_calls(r#"return await tools.cortex.result_submit({"note":"x); y("})"#),
            Some(vec![("cortex".into(), "result_submit".into())])
        );
        for other in [
            "return await tools.cortex.project_read({}); another({})",
            "return await tools.cortex.project_read(other({}))",
            "return await tools.cortex.project_read({}).then(other)",
            "return await tools.cortex.constructor({})()",
            "return await tools.fixture.lookup({}); tools.fixture.lookup({})",
            "return await tools.foo-bar.lookup({})",
        ] {
            assert_eq!(direct_gateway_calls(other), None, "{other}");
        }
        assert_eq!(
            direct_gateway_calls("return await tools.browser.project_read({})"),
            Some(vec![("browser".into(), "project_read".into())])
        );
        assert!(direct_gateway_calls(
            r#"const r = await search({ query: "read_report", namespace: "cortex" });
return r;"#
        )
        .is_some());
        assert_eq!(
            direct_gateway_calls(
                r#"const [r1, r2] = await Promise.all([
  tools.cortex.read_report({ report_id: "r_a", limit: 4000 }),
  tools.cortex.read_report({ report_id: "r_b", limit: 4000 }),
]);
return { r1, r2 };"#
            )
            .unwrap()
            .len(),
            2
        );
        assert!(direct_gateway_calls(
            r#"const r1 = await tools.cortex.read_report({ report_id: "r_a", limit: 4000 });
return r1;"#
        )
        .is_some());
    }

    #[test]
    fn discovery_and_batches_check_every_operation_before_run() {
        let worker = identity("worker", Some("worker-explorer"), Some("execution"));
        let mut req = request(
            "project_read",
            json!([{"optionId":"once","kind":"allow_once"}]),
        );
        for (code, expected) in [
            ("const d = await search({query:'read_report',namespace:'cortex'}); return d;", true),
            ("const [a,b] = await Promise.all([tools.cortex.project_read({path:'a'}), tools.cortex.project_read({path:'b'}),]); return {a,b};", true),
            ("const [a,b] = await Promise.all([tools.cortex.project_read({path:'a'}), tools.other.lookup({})]); return {a,b};", false),
            ("return await tools.cortex.project_read({path: another()});", false),
            ("const a = await tools.cortex.project_read({path:'a'}); return missing;", false),
            ("const a = await search({query:'read_report'}); another(); return a;", false),
        ] {
            req["toolCall"]["rawInput"]["code"] = json!(code);
            assert_eq!(gateway_once(&req, &worker, &[]).is_some(), expected, "{code}");
        }
    }

    #[test]
    fn external_gateway_requires_an_attached_server() {
        let worker = identity("worker", Some("worker-backend-dev"), Some("execution"));
        let once = json!([{"optionId":"once", "kind":"allow_once"}]);
        let mut req = request("lookup", once.clone());
        req["toolCall"]["rawInput"]["code"] = json!("return await tools.fixture.lookup({});");
        assert_eq!(gateway_once(&req, &worker, &[]), None);
        assert_eq!(gateway_once(&req, &worker, &["other".into()]), None);
        assert_eq!(
            gateway_once(&req, &worker, &["fixture".into()]),
            Some("once".into())
        );
        let coordinator = identity("coordinator", None, Some("execution"));
        assert_eq!(
            gateway_once(&req, &coordinator, &["fixture".into()]),
            Some("once".into())
        );
        let consultant = identity(
            "worker",
            Some("worker-senior-consultant"),
            Some("execution"),
        );
        assert_eq!(gateway_once(&req, &consultant, &["fixture".into()]), None);
        req["toolCall"]["rawInput"]["code"] = json!("return await tools.1fixture.lookup({});");
        assert_eq!(gateway_once(&req, &worker, &["1fixture".into()]), None);
        req["toolCall"]["rawInput"]["code"] = json!("return await tools.fixture.lookup({}); extra");
        assert_eq!(gateway_once(&req, &worker, &["fixture".into()]), None);
    }
}
