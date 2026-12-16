use chrono::{FixedOffset, TimeZone};
use std::sync::Arc;
use workspace_client_core::{
    diff::{KeyedRows, RowOp},
    model::{ConnectionPath, DirectoryEntry, DirectorySearch, ProjectKey, ReportTitle, TaskKey},
    views::{phone_words::*, project_picker::*, report_titles::*, status_text::*},
};

#[test]
fn status_reasons_keep_prose_and_never_expose_known_internal_codes() {
    for &(code, words) in STATUS_TEXT {
        assert_eq!(plain_reason(Some(code), ""), words, "{code}");
        assert_eq!(plain_stop(Some(code)), words, "{code}");
        assert_eq!(plain_phase(code), words, "{code}");
        for prose in [
            format!("Automatic continuation: {code}"),
            format!("Stopped: {code}."),
        ] {
            assert!(!scrub_codes(&prose).contains('_'), "{prose}");
        }
    }
    assert_eq!(
        settings_page("no_model_listed_for_review"),
        Some(StatusSettingsPage::Engines)
    );
    assert_eq!(
        settings_page("no_model_listed_for_work_kind"),
        Some(StatusSettingsPage::Engines)
    );
    assert_eq!(plain_stop(Some("no_model_listed_for_review")),
        "No model may review this work. Add Review to a model's Preferred work in Settings › Engines and models");
    assert_eq!(plain_reason(Some("brand_new_code_9"), ""), GENERIC_STATUS);
    assert_eq!(
        plain_reason(Some("brand_new_code_9"), "Run waiting"),
        "Run waiting"
    );
    assert_eq!(plain_phase("brand_new_phase"), "Working");
    assert_eq!(
        plain_reason(Some("Задача остановлена: что дальше?"), ""),
        "Задача остановлена: что дальше?"
    );
    assert_eq!(
        plain_reason(Some("Queue paused: review_cycle_limit."), ""),
        "Queue paused: the review reached its retry limit."
    );
    assert_eq!(
        plain_reason(Some("A new_service_state appeared"), ""),
        "A new service state appeared"
    );
    assert_eq!(plain_reason(Some("refused:code"), ""), GENERIC_STATUS);
    assert_eq!(
        in_task(GENERIC_STATUS),
        "This step stopped for a reason the app cannot describe"
    );
    assert_eq!(plain_reason(Some("  "), ""), "");
    assert_eq!(plain_stop(None), "The turn was interrupted");
    assert_eq!(
        plain_stop(Some("coordinator_prompt_failed:RuntimeError")),
        "The coordinator's engine failed while it was working"
    );
    assert_eq!(
        plain_stop(Some("cancelled_worker_stopping:qa-engineer")),
        "Waiting for qa-engineer to stop. The coordinator cancelled it to change the plan"
    );
    assert_eq!(plain_stop(Some("cancelled_worker_stopping:qa-engineer,backend-dev")), "Waiting for qa-engineer and backend-dev to stop. The coordinator cancelled them to change the plan");
}

#[test]
fn only_measured_and_known_resource_waits_are_shown() {
    for text in [
        "Memory at host: 104.1 MiB available, 128.0 MiB reserve",
        "Memory at host: 81.2% used including startup reservations (80% launch threshold)",
        "Waiting for memory pressure to clear; last measurement: Memory PSI at host: full 5.12% ≥ 5%",
        "Memory at configured command scope: 96.2% of hard limit (95% launch threshold)",
        "Waiting for stable memory readings (2 s); last measurement: Memory PSI at cgroup ancestor 100: some 7.30% ≥ 5%",
        "Waiting for a fresh memory sample after another launch (128 MiB startup reserve)",
    ] { assert_eq!(resource_wait_label(Some(text)), Some(text)); }
    for text in [
        "Memory at host: 104.88 MiB available, 128.0 MiB reserve",
        "Memory PSI at configured command scope: full 5.00% ≥ 5%",
        "Memory PSI at cgroup ancestor 12345: full 5.00% ≥ 5%",
        "Memory at host: 96.2% of hard limit (95% launch threshold) / raw",
        "Memory at a scope: 104.1 MiB available, 128.0 MiB reserve",
        "untrusted_detail",
    ] {
        assert_eq!(resource_wait_label(Some(text)), None);
    }
    assert_eq!(
        resource_wait_label(Some("command_launch_cycle")),
        Some("Waiting for a fresh memory sample")
    );
    assert_eq!(
        resource_wait_label(Some("waiting_for_service_upgrade")),
        Some("Waiting for the Cortex update to finish")
    );
}

fn title_key(project: &str, task: &str, report: &str) -> ReportTitleKey {
    ReportTitleKey {
        task: TaskKey {
            project: ProjectKey {
                machine_id: "machine".into(),
                project_id: project.into(),
            },
            task_id: task.into(),
        },
        report: report.into(),
    }
}

#[test]
fn report_titles_are_scoped_deduplicated_scrubbed_and_retryable() {
    let implementation = "r_0123456789ab";
    let review = "r_ba9876543210";
    let location = title_key("repo", "task", implementation);
    let mut cache = ReportTitleCache::default();
    let first = cache.request(location.clone()).unwrap();
    assert!(cache.request(location.clone()).is_none());
    cache.finish(first, None);
    let retry = cache.request(location.clone()).unwrap();
    cache.finish(
        retry,
        Some(&ReportTitle {
            report_id: review.into(),
            title: "Wrong report".into(),
        }),
    );
    let retry = cache.request(location.clone()).unwrap();
    cache.finish(
        retry,
        Some(&ReportTitle {
            report_id: implementation.into(),
            title: format!("[{review}] Voice checks ({implementation})"),
        }),
    );
    assert_eq!(
        cache.get(&location),
        Some(&ReportTitleState::Ready("Voice checks".into()))
    );
    assert!(cache.request(location).is_none());
    for k in [
        title_key("repo", "task", review),
        title_key("other repo", "task", implementation),
        title_key("repo", "other task", implementation),
    ] {
        assert_eq!(cache.request(k.clone()).unwrap().key(), &k);
    }
    assert_eq!(report_display_title(implementation, implementation), None);
    assert_eq!(
        report_display_title(
            &format!("Label (before {implementation} after)"),
            implementation
        )
        .as_deref(),
        Some("Label (before after)")
    );
    assert_eq!(
        report_display_title(
            &format!("Label ({implementation} and text)"),
            implementation
        )
        .as_deref(),
        Some("Label ( and text)")
    );
    assert_eq!(
        report_display_title("Label — [ R_ABCDEF012345 ]", implementation).as_deref(),
        Some("Label")
    );
}

#[test]
fn evicted_title_completion_cannot_replace_the_next_load() {
    let mut cache = ReportTitleCache::default();
    let key = title_key("repo", "task", "r_0123456789ab");
    let old = cache.request(key.clone()).unwrap();
    for i in 0..512 {
        assert!(cache
            .request(title_key(
                "repo",
                &format!("other-{i}"),
                key.report.as_str()
            ))
            .is_some());
    }
    let current = cache.request(key.clone()).unwrap();
    cache.finish(
        old,
        Some(&ReportTitle {
            report_id: key.report.to_string(),
            title: "Old title".into(),
        }),
    );
    assert_eq!(cache.get(&key), Some(&ReportTitleState::Loading));
    cache.finish(
        current,
        Some(&ReportTitle {
            report_id: key.report.to_string(),
            title: "New title".into(),
        }),
    );
    assert_eq!(
        cache.get(&key),
        Some(&ReportTitleState::Ready("New title".into()))
    );
}

#[test]
fn phone_connection_words_keep_unknown_path_and_distinguish_refusals() {
    use {PhoneState::*, TextTone::*};
    for (state, path, last, text, tone) in [
        (
            Connected,
            Some(ConnectionPath::Direct),
            None,
            "Connected · direct",
            Ok,
        ),
        (
            Connected,
            Some(ConnectionPath::Relay),
            None,
            "Connected · through relay",
            Muted,
        ),
        (
            Connected,
            Some(ConnectionPath::Unknown),
            None,
            "Connected",
            Ok,
        ),
        (Connected, None, None, "Connected", Ok),
        (Connecting, None, None, "Connecting…", Muted),
        (Rejected, None, None, "Not paired", Muted),
        (UpdateNeeded, None, None, "Update needed", Muted),
        (Offline, None, None, "Offline", Faint),
        (
            Offline,
            None,
            Some("yesterday 22:14"),
            "Offline · last connected yesterday 22:14",
            Faint,
        ),
    ] {
        assert_eq!(
            machine_line(state, path, last),
            MachineLine {
                text: text.into(),
                tone
            }
        );
    }
    assert_eq!(
        machine_refusal(Rejected),
        Some("This phone is no longer paired with this machine. Pair it again on the machine.")
    );
    assert_eq!(machine_refusal(UpdateNeeded), Some(UPDATE_NEEDED));
    assert_eq!(machine_refusal(Connecting), None);
}

#[test]
fn phone_local_dates_survive_dst_and_midnight() {
    let winter = FixedOffset::east_opt(3600).unwrap();
    let summer = FixedOffset::east_opt(7200).unwrap();
    let previous = winter.with_ymd_and_hms(2026, 3, 28, 22, 14, 0).unwrap();
    let now = summer.with_ymd_and_hms(2026, 3, 29, 23, 0, 0).unwrap();
    let today = summer.with_ymd_and_hms(2026, 3, 29, 9, 12, 0).unwrap();
    assert_eq!(when(&previous, &now), "yesterday 22:14");
    assert_eq!(when(&today, &now), "today 09:12");
    let older = winter.with_ymd_and_hms(2025, 11, 2, 9, 12, 0).unwrap();
    assert_eq!(when(&older, &now), "2 Nov 09:12");
    assert_eq!(day(&older), "2 Nov");
}

#[test]
fn picker_contract_and_stability() {
    assert_eq!(shorten_path("/home/lee/code", Some("/home/lee")), "~/code");
    assert_eq!(
        shorten_path("/home/leeway/code", Some("/home/lee")),
        "/home/leeway/code"
    );
    assert_eq!(folder_name("~/code/notes///", Some("/home/lee")), "notes");
    assert!(!matches_path("~/a", "/other/a", None));
    assert!(matches_path("OD", "/home/lee/code", Some("/home/lee")));
    assert!(!matches_path("hc", "/home/lee/code", Some("/home/lee")));
    assert_eq!(folder_name_problem(".."), Some("Enter a folder name."));
    assert_eq!(
        folder_name_problem("a/b"),
        Some("A folder name cannot contain a slash.")
    );
    assert_eq!(folder_name_problem(" notes "), None);
    assert_eq!(move_active(0, &[true, false, true], 1), 2);
    assert_eq!(move_active(0, &[true, false, true], -1), 2);
    assert_eq!(move_active(0, &[false, false], 1), 0);

    let recent = ["/home/lee/code/child".to_owned()];
    let mut search = DirectorySearch {
        query: "~/code".into(),
        home: "/home/lee".into(),
        entries: vec![DirectoryEntry {
            path: "/home/lee/code".into(),
            git: true,
        }],
        complete: true,
        cancelled: None,
    };
    let mut state = PickerState {
        rows: KeyedRows::default(),
    };
    let update = |s: &DirectorySearch, st: &mut PickerState| {
        PickerQuery {
            text: "~/code",
            recent: &recent,
            home: None,
            search: Some(s),
        }
        .reconcile(st)
    };
    assert_eq!(update(&search, &mut state).operations().len(), 2);
    assert!(state.rows.rows()[0].1.git);
    let shared = state.rows.rows()[1].1.clone();
    assert!(update(&search, &mut state).is_empty());
    search.entries[0].git = false;
    assert!(matches!(
        update(&search, &mut state).operations(),
        [RowOp::Update { .. }]
    ));
    assert!(Arc::ptr_eq(&shared, &state.rows.rows()[1].1));

    PickerQuery {
        text: "~/code/another",
        recent: &recent,
        home: None,
        search: Some(&search),
    }
    .reconcile(&mut state);
    assert_eq!(state.rows.rows().len(), 1);
    assert!(state.rows.rows()[0].1.literal);
    assert_eq!(state.rows.rows()[0].1.path, "~/code/another");
}

#[cfg(all(unix, feature = "remote"))]
#[test]
fn phone_adapter_reads_the_paired_transport_state_and_timestamp() {
    use workspace_client_core::{
        model::{ConnectionInfo, ConnectionState},
        transport::RemoteMachineState,
    };
    let zone = FixedOffset::east_opt(7200).unwrap();
    let now = zone.with_ymd_and_hms(2026, 1, 2, 12, 0, 0).unwrap();
    let last = zone.with_ymd_and_hms(2026, 1, 1, 22, 14, 0).unwrap();
    let mut machine = RemoteMachineState {
        id: "m".into(),
        name: "Computer".into(),
        paired_at_ms: 0,
        last_connected_ms: Some(last.timestamp_millis() as u64),
        connection: ConnectionInfo {
            state: ConnectionState::Disconnected,
            reason: None,
            path: None,
        },
    };
    assert_eq!(
        remote_line(&machine, &now).text,
        "Offline · last connected yesterday 22:14"
    );
    machine.connection.state = ConnectionState::Unavailable;
    machine.connection.reason = Some(UPDATE_NEEDED.into());
    assert_eq!(remote_line(&machine, &now).text, "Update needed");
}
