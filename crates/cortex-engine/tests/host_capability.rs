//! The observed nested-sandbox capability is described dynamically in the worker
//! command tools. One test owns the process-global setting.
use cortex_engine::schema;

fn description(tool: &str) -> String {
    schema::catalogue("worker", Some("worker-general"), Some("execution"))
        .unwrap()
        .into_iter()
        .find(|t| t["name"] == tool)
        .map(|t| t["description"].as_str().unwrap().to_owned())
        .unwrap_or_default()
}

#[test]
fn nested_sandbox_capability_is_described_only_once_observed() {
    assert_eq!(schema::nested_sandbox(), "unobserved");
    let base = description("command_run");
    assert!(!base.contains("Host fact"));
    schema::set_nested_sandbox("denied");
    assert_eq!(schema::nested_sandbox(), "denied");
    assert!(description("command_run").contains("runtime verification owns those checks"));
    let outside = description("outside_command");
    assert!(outside.is_empty() || outside.contains("runtime verification"));
    schema::set_nested_sandbox("available");
    assert!(description("command_run").contains("nested unprivileged sandbox startup works"));
    // Unknown statuses (a timeout, a missing tool) leave it unobserved: no claim is made.
    schema::set_nested_sandbox("unknown_timeout");
    assert_eq!(schema::nested_sandbox(), "unobserved");
    assert_eq!(description("command_run"), base);
}
