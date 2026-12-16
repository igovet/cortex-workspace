use cortex_core::{observability, CoreResult, OpenMode, Store, StoreChannel};

fn project_key(root: &str, channel: StoreChannel) -> CoreResult<cortex_core::store::ProjectKey> {
    let environment = workspace_service::native_routes::RouteEnvironment::for_user()?;
    let state = if channel == StoreChannel::Dev {
        workspace_protocol::channel::dev()
            .state_dir(&environment.state)
            .join("state")
    } else {
        environment.state
    };
    cortex_core::store::StoreRoot::new(&state, channel)?.project_key(root)
}

pub fn run(argv: &[String]) -> (String, i32) {
    let (root, task, channel) = match argv {
        [root, task] => (root, task, StoreChannel::Release),
        [root, task, flag] if flag == "--dev" => (root, task, StoreChannel::Dev),
        _ => {
            return (
                "usage: cortex-owner-tools task-timings PROJECT_ROOT EXECUTION_ID [--dev]\n".into(),
                2,
            );
        }
    };
    let result = (|| -> CoreResult<String> {
        let key = project_key(root, channel)?;
        let timings = match Store::materialized_task_timings(key.clone(), task)? {
            Some(timings) => timings,
            None => {
                let store = Store::open_waiting(key, OpenMode::LiveReadOnly)?;
                observability::task_timings(&store, task)?
            }
        };
        Ok(serde_json::to_string_pretty(&timings)? + "\n")
    })();
    match result {
        Ok(output) => (output, 0),
        Err(error) => (format!("{{\"error\":\"{}\"}}\n", error.code()), 1),
    }
}
