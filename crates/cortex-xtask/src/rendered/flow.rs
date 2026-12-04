//! The screens and the owner journey proper, in order: no project in dark and light, then one project through the native service
//! and the no-paid peer.

use super::a11y;
use super::journey::*;
use super::session::*;
use super::ENGINE;
use crate::installed::util::*;
use crate::json::Res;
use crate::json::Value;
use std::path::{Path, PathBuf};

pub(super) const DRAFT_TITLE: &str = "Explain this disposable project";
const CONSTRAINT: &str = " Never lose constraint α";

impl J {
    /// The independently runnable baseline does not qualify the unrelated screens
    /// and follow-up actions of the full lifecycle. Use the same Start/question path.
    fn baseline_lifecycle(&mut self) -> Res<()> {
        self.draft_to_question()?;
        self.close_window()
    }

    fn draft_to_question(&mut self) -> Res<PathBuf> {
        let project = self.home.join("journey");
        self.launch("dark")?;
        self.loaded()?;
        self.wait_js(
            "baseline_service_connected",
            15,
            "return [...document.querySelectorAll('button')].some(b => b.textContent.trim() === 'Add project' && !b.disabled && b.getAttribute('aria-disabled') !== 'true') ? 'yes' : '';",
        )?;
        self.add_project(&project)?;
        self.wait_found("baseline_registered_project", 15, "Activate")?;
        self.click("Activate")?;
        self.wait_gone("baseline_activation_finished", 60, "Activate")?;
        self.nav("New task")?;
        self.fill("Describe the task", DRAFT_TITLE)?;
        self.paste(CONSTRAINT)?;
        self.wait_js("baseline_draft_input", 10, "return [...document.querySelectorAll('textarea')].some(t => t.value.includes('Never lose constraint')) ? 'yes' : '';")?;
        self.release_clipboards();
        self.click("Save draft")?;
        self.wait_text("baseline_draft_visible", 15, DRAFT_TITLE)?;
        let db = super::baseline::fixture_store(self, &project)?;
        require(
            crate::installed::native::count(&db, "SELECT count(*) FROM runtime_tasks")? == 0,
            "the baseline draft started without input",
        )?;
        self.open_task("baseline_draft_link", DRAFT_TITLE)?;
        self.start_and_question(Some(&db))?;
        Ok(db)
    }

    fn review_history(&mut self) -> Res<()> {
        self.draft_to_question()?;
        let project = self.home.join("journey");
        self.fill("Your answer", "Explain the result, please.")?;
        self.click_pointer("Send answer")?;
        self.wait("first settled result for review history", 90, |j| {
            Ok(j.task_state(&project)?.as_deref() == Some("COMPLETED")
                && j.text_seen("Owner decision explained."))
        })?;
        self.review_feedback_history(&project)?;
        self.close_window()
    }

    fn review_feedback_history(&mut self, project: &std::path::Path) -> Res<()> {
        let version = "return document.querySelector('.rcard-title')?.textContent.trim() ?? '';";
        let before_head = self.js(version)?;
        let before_body =
            self.js("return document.querySelector('.rcard .rcard-b')?.textContent.trim() ?? '';")?;
        require(
            before_head == "Result v1",
            "initial result heading is not Result v1",
        )?;
        require(!before_body.is_empty(), "first result has no visible text")?;
        self.click_named_document_control(".rcard .rv-card-f button", "Request changes…")?;
        self.wait_js(
            "review_composer_focused",
            15,
            r#"return document.activeElement?.matches('.dock .composer textarea[aria-label="What should change"]') && !document.querySelector('dialog[open], [inert]') ? 'yes' : '';"#,
        )?;
        self.step("review_composer_focused_by_pointer", vec![]);
        self.fill("What should change", "Owner review feedback")?;
        let submitted = std::time::Instant::now();
        self.click_document_control(r#".dock .composer button[aria-label="Send and reopen"]"#)?;
        self.wait_js(
            "review_composer_submitted",
            30,
            r#"return !document.querySelector('dialog[open], [inert], .dock .composer textarea[aria-label="What should change"]') ? 'yes' : '';"#,
        )?;
        self.step(
            "review_feedback_submitted_from_composer",
            vec![("elapsed_ms", n(submitted.elapsed().as_millis() as i64))],
        );
        let before = before_head;
        self.wait("review_returns_to_cortex", 90, |j| {
            let head = j.js(version)?;
            Ok(j.task_state(project)?.as_deref() == Some("COMPLETED") && head == "Result v2")
        })?;
        let now = self.js(version)?;
        self.step(
            "review_feedback_and_second_result",
            vec![("previous", s(before)), ("now", s(now))],
        );
        self.scroll_conversation_up()?;
        let prior_toggle = r#".ws-prev-result[data-result-version="1"] .fold"#;
        self.wait_js(
            "previous_result_v1_starts_collapsed",
            15,
            r#"return document.querySelector('.ws-prev-result[data-result-version="1"] .fold[aria-expanded="false"]') && !document.querySelector('.ws-prev-result[data-result-version="1"] .ws-past-result-body') ? 'yes' : '';"#,
        )?;
        self.click_document_control(prior_toggle)?;
        let original = crate::json::quote(&before_body, true);
        self.wait_js(
            "previous_result_v1_text_differs_from_v2",
            15,
            &format!(
                r#"const past = document.querySelector('.ws-prev-result[data-result-version="1"] .ws-past-result-body')?.textContent.trim(); const current = document.querySelector('.rcard .rcard-b')?.textContent.trim(); return past === {original} && current && past !== current && document.querySelector('.ws-prev-result[data-result-version="1"] .fold[aria-expanded="true"]') ? 'yes' : '';"#
            ),
        )?;
        self.click_document_control(prior_toggle)?;
        self.wait_js(
            "previous_result_v1_can_collapse",
            15,
            r#"return document.querySelector('.ws-prev-result[data-result-version="1"] .fold[aria-expanded="false"]') && !document.querySelector('.ws-prev-result[data-result-version="1"] .ws-past-result-body') ? 'yes' : '';"#,
        )?;
        self.step("review_history_preserves_prior_result", vec![]);
        Ok(())
    }

    fn conversation_workers(&mut self) -> Res<()> {
        let db = self.draft_to_question()?;
        self.wait_js("coordinator_question_author", 20, "return [...document.querySelectorAll('.ws-dc-from')].some(e => e.textContent.trim().toLowerCase() === 'question from the coordinator') ? 'yes' : ''")?;
        self.fill("Your answer", "Explain the result, please.")?;
        self.click_pointer("Send answer")?;
        let saved_answer = "SELECT count(*) FROM runtime_events WHERE type='USER_ANSWER_RECEIVED'";
        self.wait("one owner answer in fixture history", 60, |_| {
            Ok(crate::installed::native::count(&db, saved_answer)? == 1)
        })?;
        let project = self.home.join("journey");
        self.wait("settled real task with worker history", 90, |j| {
            Ok(j.task_state(&project)?.as_deref() == Some("COMPLETED")
                && j.text_seen("Owner decision explained."))
        })?;
        require(
            crate::installed::native::count(
                &db,
                "SELECT count(*) FROM runtime_requests
                 WHERE operation='project_write' AND request_key='conversation-edited-fixture'
                   AND json_extract(result_json,'$.complete')=1
                   AND json_extract(result_json,'$.reply.structuredContent.path')='work.txt'
                   AND instr(json_extract(result_json,'$.reply.structuredContent.diff'),'after inline diff fixture')>0",
            )? == 1,
            "fixture has no exact completed edit and recorded diff",
        )?;
        let sql = "SELECT json_group_array(json_object(
            'worker',worker,'attempt',attempt,'sequence',id,'at',delivered))
            FROM (SELECT e.id,
               json_extract(e.payload_json,'$.assignment_ref') AS worker,
               json_extract(e.payload_json,'$.attempt') AS attempt,
               json_extract(e.payload_json,'$.delivered_at') AS delivered
            FROM runtime_events e
            WHERE e.type='NATIVE_ATTEMPT_DELIVERY'
              AND json_extract(e.payload_json,'$.first')=1
              AND json_extract(e.payload_json,'$.role')='worker'
              AND e.task_id = (SELECT e.runtime_task_id FROM workspace_tasks t
                  JOIN workspace_executions e ON e.execution_id=t.execution_id
                  ORDER BY t.rowid DESC LIMIT 1)
            ORDER BY e.id)";
        let history = crate::json::parse(&crate::installed::native::query(&db, sql)?)?;
        let attempts = history
            .as_arr()
            .ok_or("worker delivery history unavailable")?;
        require(
            attempts.len() == 2,
            "expected two distinct worker deliveries",
        )?;
        let first = text(&attempts[0], "worker");
        let second = text(&attempts[1], "worker");
        require(
            !first.is_empty()
                && !second.is_empty()
                && first != second
                && num(&attempts[0], "sequence") < num(&attempts[1], "sequence")
                && text(&attempts[0], "at") <= text(&attempts[1], "at"),
            "worker delivery order unavailable",
        )?;
        let task_path = self.path()?;
        let id_list = crate::json::quote(&format!("{first},{second}"), true);
        self.wait_js(
            "conversation worker order matches retained delivery sequence",
            30,
            &format!("const rows = [...document.querySelectorAll('.task-conversation .conversation-attempt[data-worker-id]')]; return rows.map(el => el.dataset.workerId).join(',') === {id_list} ? 'yes' : '';"),
        )?;
        self.scroll_conversation_up()?;
        self.conversation_edited_path(first, &task_path)?;
        for id in [first, second] {
            let key = crate::json::quote(id, true);
            let prefix = crate::json::quote(&format!("{task_path}/workers/"), true);
            let selector = format!(".task-conversation .conversation-attempt[data-worker-id={key}] a.attempt-worker-link");
            let link = crate::json::quote(&selector, true);
            self.click_document_control(&selector)?;
            self.wait_js(
                "selected worker route and panel both bind the clicked assignment",
                20,
                &format!("const pane = document.querySelector('.work-dock:not([hidden]) .dock-worker-detail'), link = document.querySelector({link}), path = location.pathname; return link?.pathname === path && path.startsWith({prefix}) && decodeURIComponent(path.slice({prefix}.length)) === {key} && pane?.dataset.workerId === {key} && document.querySelector('.task-conversation:not([hidden])') ? 'yes' : '';"),
            )?;
            self.close_work_panel(&task_path)?;
        }
        self.step(
            "conversation_worker_identity_and_delivery_order",
            vec![("deliveries", history)],
        );
        self.streaming_preference()?;
        self.close_window()
    }

    fn scroll_conversation_up(&mut self) -> Res<()> {
        self.document_control_point(".task-conversation .timeline")?;
        let scroll = capture(
            std::process::Command::new("xdotool")
                .args(["click", "--repeat", "7", "--delay", "45", "4"]),
            std::time::Duration::from_secs(8),
        )?;
        require(
            scroll.code == 0,
            "could not scroll the native conversation up",
        )?;
        sleep_ms(500);
        Ok(())
    }

    fn streaming_preference(&mut self) -> Res<()> {
        const CHECKBOX: &str = "Stream replies Show coordinator replies as they arrive. Turn off to read the recorded text when the reply ends. Stream replies";
        let open_appearance = |j: &mut J| -> Res<()> {
            j.click_pointer("Settings")?;
            j.click_pointer("Appearance")?;
            j.wait_found("native streaming checkbox", 20, CHECKBOX)?;
            Ok(())
        };
        let state = |enabled| {
            format!(
            "const boxes = [...document.querySelectorAll('input[type=checkbox][aria-labelledby]')]; const matching = boxes.filter(box=>document.getElementById(box.getAttribute('aria-labelledby'))?.textContent.trim()==='Stream replies'); return matching.length === 1 && matching[0].checked === {enabled} ? 'yes' : '';",
        )
        };
        open_appearance(self)?;
        self.wait_js("streaming default enabled", 10, &state(true))?;
        self.click_pointer(CHECKBOX)?;
        self.wait_js("streaming disabled after physical click", 10, &state(false))?;
        self.close_window()?;
        self.relaunch("dark", "new window for persisted streaming setting")?;
        open_appearance(self)?;
        self.wait_js(
            "streaming stays disabled across native relaunch",
            10,
            &state(false),
        )?;
        self.step("streaming_preference_survives_native_relaunch", vec![]);
        Ok(())
    }

    fn conversation_edited_path(&mut self, worker: &str, task_path: &str) -> Res<()> {
        let worker = crate::json::quote(worker, true);
        let scope = format!(".task-conversation .conversation-attempt[data-worker-id={worker}]");
        let disclosure = crate::json::quote(&format!("{scope} .attempt-toggle"), true);
        let label = self.js(&format!("const target = document.querySelector({disclosure}); target?.scrollIntoView({{block: 'center'}}); return target?.getAttribute('aria-label') ?? '';"))?;
        require(
            label.starts_with("Show activity for "),
            "expected closed exact worker disclosure",
        )?;
        self.click_document_control(&format!("{scope} .attempt-toggle"))?;
        self.wait_js("clicked worker disclosure expands", 10, &format!("return document.querySelector({disclosure})?.getAttribute('aria-expanded') === 'true' ? 'yes' : '';"))?;
        let edit = format!("{scope} .ws-file-context > button.ev-toggle");
        let edit_selector = crate::json::quote(&edit, true);
        self.wait_js(
            "exact recorded Edited work.txt row in worker attempt",
            20,
            &format!("const rows = [...document.querySelectorAll({edit_selector})]; return rows.length === 1 && rows[0].querySelector('.step-l')?.textContent.trim() === 'Edited' && rows[0].querySelector('.step-t')?.textContent.trim().split('/').at(-1) === 'work.txt' && rows[0].getAttribute('aria-expanded') === 'false' ? 'yes' : '';"),
        )?;
        self.click_document_control(&edit)?;
        let task = crate::json::quote(task_path, true);
        self.wait_js(
            "physical left click opens committed diff inline and stays in conversation",
            20,
            &format!("const row = document.querySelector({edit_selector}), detail = document.getElementById(row?.getAttribute('aria-controls') ?? ''); return location.pathname === {task} && row?.getAttribute('aria-expanded') === 'true' && detail?.querySelector('.diff')?.textContent.includes('after inline diff fixture') ? 'yes' : '';"),
        )?;
        self.right_click_document_control(&edit)?;
        self.wait_js(
            "physical right click opens the same file's context actions",
            20,
            "const m = document.querySelector('.ws-path-pop:popover-open'); return m?.querySelector('.ws-path-value')?.textContent.trim().endsWith('/work.txt') && [...m.querySelectorAll('button')].some(b=>b.textContent.trim()==='Open in Code') ? 'yes' : '';",
        )?;
        let position = self.js("return String([...document.querySelector('.ws-path-pop:popover-open .ws-path-actions').children].findIndex(b => b.textContent.trim() === 'Open in Code') + 1);")?;
        let index = position
            .parse::<usize>()
            .map_err(|_| "invalid file menu index")?;
        require(index > 0, "missing Open in Code context action")?;
        self.click_document_control(&format!(
            ".ws-path-pop:popover-open .ws-path-actions > button:nth-child({index})"
        ))?;
        self.wait_js(
            "Code opens the actual edited file only through context action",
            20,
            &format!("return location.pathname === {task} + '/code' && new URLSearchParams(location.search).get('file') === 'work.txt' ? 'yes' : '';"),
        )?;
        self.step(
            "conversation_recorded_edit_inline_and_context_code",
            vec![("file", s("work.txt"))],
        );
        self.close_work_panel(task_path)
    }

    fn start_and_question(&mut self, baseline_db: Option<&Path>) -> Res<()> {
        super::baseline::begin(self)?;
        self.click_task("Start")?;
        self.wait_text("runtime_question", 90, "How should we finish?")?;
        super::baseline::finish(self, baseline_db)?;
        self.step("start_and_question", vec![]);
        Ok(())
    }

    pub fn settings_screens(&mut self, label: &str, theme: &str) -> Res<()> {
        self.js("document.querySelector('a[aria-label=\"Settings\"]').click(); return 'yes';")?;
        sleep_ms(300);
        let links = self.q("return JSON.stringify([...document.querySelectorAll('.sidebar a.snav')].filter(a => a.getAttribute('href')).map(a => a.getAttribute('href')));")?;
        for href in links
            .as_arr()
            .unwrap_or(&[])
            .iter()
            .filter_map(Value::as_str)
        {
            self.js(&format!(
                "document.querySelector('.sidebar a.snav[href={}]').click(); return 'yes';",
                crate::json::quote(href, true)
            ))?;
            self.audit(&format!("settings {href} {label}"), theme)?;
        }
        self.popovers(&format!("settings {label}"))?;
        self.js("[...document.querySelectorAll('.sidebar .nav')].find(e => e.textContent.includes('Back to workspace')).click(); return 'yes';")?;
        sleep_ms(200);
        Ok(())
    }

    pub fn common_screens(&mut self, label: &str, theme: &str) -> Res<()> {
        let mut baseline: Option<String> = None;
        let entry = self.q("const a = [...document.querySelectorAll('.sidebar .nav')].find(e => e.textContent.trim().startsWith('Archive')); return JSON.stringify({ disabled: a.getAttribute('aria-disabled'), href: a.getAttribute('href') });")?;
        if text(&entry, "disabled") == "true" || !flag(&entry, "href") {
            self.fail("archive_entry_is_off", vec![("archive", entry)]);
        }
        for screen in ["Home", "Inbox", "Archive", "New task"] {
            self.nav(screen)?;
            let report = self.audit(&format!("{} {label}", screen.to_lowercase()), theme)?;
            // Each row without its name: the navigation must not move between screens.
            let rows: String = at(&report, "ui.navs")
                .and_then(Value::as_arr)
                .map(|a| {
                    a.iter()
                        .map(|r| {
                            canon(&Value::Arr(
                                r.as_arr().unwrap_or(&[]).iter().skip(1).cloned().collect(),
                            ))
                        })
                        .collect::<Vec<_>>()
                        .join(";")
                })
                .unwrap_or_default();
            match &baseline {
                None => baseline = Some(rows),
                Some(first) if *first != rows => {
                    let before = first.clone();
                    self.fail(
                        "navigation_moved",
                        vec![
                            ("screen", s(screen)),
                            ("before", s(before)),
                            ("after", s(rows)),
                        ],
                    );
                }
                _ => {}
            }
        }
        self.nav("Home")?;
        self.js("[...document.querySelectorAll('.sidebar .nav')].find(e => e.textContent.includes('Search')).click(); return 'yes';")?;
        self.wait_js(
            "search_palette",
            15,
            "return document.querySelector('dialog[open]') ? 'yes' : ''",
        )?;
        self.audit(&format!("search {label}"), theme)?;
        self.key("Escape")?;
        self.wait_js(
            "search_palette_closed",
            15,
            "return document.querySelector('dialog[open]') ? '' : 'yes'",
        )?;
        self.js("[...document.querySelectorAll('.sb-foot button')].find(b => b.textContent.includes('Add project')).click(); return 'yes';")?;
        sleep_ms(200);
        self.audit(&format!("add-project dialog {label}"), theme)?;
        self.key("Escape")?;
        sleep_ms(200);
        self.settings_screens(label, theme)
    }

    /// WebKitGTK against the Chromium the mockups were reviewed in.
    pub fn engine_features(&mut self) -> Res<()> {
        let engine = self.st.query(ENGINE, 15)?;
        let needed = [
            "popover",
            "dialog",
            "colorMix",
            "has",
            "focusVisible",
            "container",
            "scrollbarGutter",
            "mask",
        ];
        let ok = needed.iter().all(|k| flag(&engine, k))
            && num(&engine, "scrollbar") == 11.0
            && flag(&engine, "fonts.bundledValid")
            && ["sansCyrillic", "serifCyrillic", "monoCyrillic"]
                .iter()
                .all(|key| flag(&engine, &format!("fonts.{key}.valid")))
            && flag(&engine, "pageMenu")
            && text(&engine, "linkDrag") == "none";
        if ok {
            self.step("webkitgtk_features", outcome_pairs(&engine));
        } else {
            self.fail("webkitgtk_feature_gap", vec![("engine", engine)]);
        }
        Ok(())
    }

    /// The window as the first screen of every launch: found by its own controls, then its binary identity.
    pub fn bundled_window(&mut self) -> Res<()> {
        let node = self.retry_stale(|j| j.wait_node("Add project"))?;
        let (_, _, w, h) =
            self.retry_stale(|_| node.acc.extents(crate::installed::ffi::COORD_SCREEN))?;
        if w <= 0 || h <= 0 {
            return Err("rendered_control_has_no_geometry".into());
        }
        let binary = sha_file(&self.st.artifacts.join(self.st.ns("desktop_binary")))?;
        self.step(
            "bundled_native_window",
            vec![
                ("binary_sha256", s(binary)),
                (
                    "evidence",
                    s("WebKitGTK accessible rendered control has nonzero screen geometry"),
                ),
            ],
        );
        Ok(())
    }

    /// No project, dark then light: every common screen, the popovers and the window closes.
    pub fn no_project_screens(&mut self) -> Res<()> {
        self.launch("dark")?;
        self.bundled_window()?;
        self.loaded()?;
        self.audit("home at launch", "dark")?;
        native_surface(&mut self.run, &mut self.st)?;
        self.engine_features()?;
        if self.st.wayland {
            let native = self.q("@native")?;
            let ok = text(&native, "backend") == "GdkWaylandDisplay"
                && !flag(&native, "decorated")
                && line(at(&native, "top").unwrap_or(&Value::Null))
                    == line(at(&native, "web").unwrap_or(&Value::Null));
            self.check("full_journey_wayland_backend", ok, vec![("native", native)]);
            if !ok {
                return Err("wayland_backend_is_not_frameless".into());
            }
        } else {
            window_behaviour(&mut self.run, &mut self.st)?;
        }
        self.common_screens("no project", "dark")?;
        self.popovers("home no project")?;
        self.close_button()?;
        self.relaunch("light", "light_window")?;
        native_surface(&mut self.run, &mut self.st)?;
        self.common_screens("no project", "light")?;
        self.popovers("home no project light")?;
        self.close_window()
    }

    /// What the page says about the project-folder choices of the task form, and whether a separate worktree is offered.
    pub fn worktree_choice(&mut self, project: &PathBuf) -> Res<()> {
        let radios = self.q("return JSON.stringify([...document.querySelectorAll('label.rc')].map(l => { const i = l.querySelector('input'); return {label: l.textContent.trim().replace(/\\s+/g, ' ').slice(0, 160), disabled: !!i?.disabled, title: l.title || i?.title || ''}; }));")?;
        let branches = self.q("return JSON.stringify([...document.querySelectorAll('select')].find(select => ['Working branch','Рабочая ветка'].includes(select.getAttribute('aria-label')))?.querySelectorAll('option').length > 1 || false);")?;
        if branches == Value::Bool(true) {
            self.step(
                "task_worktree_choice_and_helper_exclusion",
                vec![("workingBranch", branches)],
            );
        } else {
            let separate = radios
                .as_arr()
                .unwrap_or(&[])
                .iter()
                .find(|r| text(r, "label").contains("Separate worktree"))
                .cloned();
            match separate {
                Some(radio) if !flag(&radio, "disabled") => self.step(
                    "task_worktree_choice_and_helper_exclusion",
                    vec![("choices", radios)],
                ),
                Some(radio) => {
                    let words = text(&radio, "label").to_string();
                    let title = text(&radio, "title").to_string();
                    self.not_applicable(
                        "task_worktree_choice",
                        "the native host reports task worktrees unavailable",
                        obj(vec![("label", s(words)), ("title", s(title))]),
                    );
                }
                None => self.not_applicable(
                    "task_worktree_choice",
                    "the task form offers no separate-worktree choice on this host",
                    obj(vec![("choices", radios)]),
                ),
            }
        }
        let status = capture(
            std::process::Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(project),
            std::time::Duration::from_secs(20),
        )?;
        let excluded = status.code == 0 && !status.stdout.contains(".cortex-dev-owner.json");
        self.check("helper_file_excluded_from_git", excluded, vec![]);
        Ok(())
    }
}

pub(super) fn drive(j: &mut J) -> Res<()> {
    if j.st.wayland {
        j.st.start_wayland()?;
    } else {
        j.st.start_display()?;
        j.st.input = Some(crate::installed::input::Input::new("x11")?);
    }
    j.st.start_service()?;
    let socket = j.st.socket();
    wait_secs("service socket", 20, || Ok(socket.exists()))?;
    if j.st.baseline {
        j.st.observer = Some(super::baseline::Observer::start(&j.st)?);
    }
    let only = j.only.clone();
    let wanted = |name: &str| only.as_deref().is_none_or(|o| o == name);
    if wanted("common") {
        j.no_project_screens()?;
    }
    if only.as_deref() == Some("typography") {
        j.launch("dark")?;
        j.bundled_window()?;
        j.loaded()?;
        let engine = j.st.query(ENGINE, 15)?;
        let fonts = engine.req("fonts")?.clone();
        let observed = [
            "sansLatin",
            "sansCyrillic",
            "serifLatin",
            "serifCyrillic",
            "monoLatin",
            "monoCyrillic",
        ];
        let ok = flag(&fonts, "bundledValid")
            && observed
                .iter()
                .all(|key| flag(&fonts, &format!("{key}.valid")));
        j.check(
            "workspace_font_order_and_fallbacks",
            ok,
            vec![("fonts", fonts)],
        );
        return j.close_window();
    }
    // The owner controls on their own, to iterate on them without the whole journey.
    if only.as_deref() == Some("controls") {
        let project = j.home.join("journey");
        j.launch("dark")?;
        j.wait_found("controls_window", 15, "Add project")?;
        j.loaded()?;
        j.add_project(&project)?;
        j.wait_found("registered_project_visible", 15, "Activate")?;
        j.click("Activate")?;
        j.wait_gone("activation_finished", 60, "Activate")?;
        j.worker_controls(&project)?;
        return j.close_window();
    }
    if only.as_deref() == Some("baseline") {
        return j.baseline_lifecycle();
    }
    if only.as_deref() == Some("conversation-workers") {
        return j.conversation_workers();
    }
    if only.as_deref() == Some("review-history") {
        return j.review_history();
    }
    if wanted("lifecycle") {
        j.lifecycle()?;
    }
    // The frame and controls stage is the owner's Wayland session next to the X11 journey; the Wayland journey is that session.
    if wanted("wayland") && !j.st.wayland {
        j.wayland_stage()?;
    }
    if wanted("terminal") {
        j.terminal_stage()?;
    }
    if wanted("voice") {
        j.voice_stage()?;
    }
    if wanted("attachments") {
        j.attachments_stage()?;
    }
    Ok(())
}

pub(super) fn finish(j: &mut J) -> Res<()> {
    // The common journey has closed the app before final evidence; the service stays up, the compositor too.
    stop(&mut j.st.app);
    let evidence = super::entry::native_evidence(j, "");
    let unexpected = evidence
        .get("web_process_terminations")
        .and_then(Value::as_arr)
        .is_some_and(|a| !a.is_empty());
    let cores = evidence
        .get("cores")
        .and_then(Value::as_arr)
        .is_some_and(|a| !a.is_empty());
    let reasons = evidence
        .get("web_process_terminations")
        .cloned()
        .unwrap_or(Value::Null);
    let mut pairs = outcome_pairs(&evidence);
    pairs.retain(|(k, _)| *k != "app");
    pairs.push(("app", Value::Null));
    // No screenshot is retained, including in opt-in baseline mode.
    pairs.push(("screenshots", n(0)));
    outcome(&mut j.run, "run_evidence", "diagnostic", pairs);
    if unexpected {
        j.fail(
            "web_process_terminated",
            vec![
                ("reasons", reasons),
                ("requested_closes", n(j.st.closes as i64)),
            ],
        );
    }
    if cores {
        j.fail(
            "process_left_a_core",
            vec![(
                "cores",
                evidence.get("cores").cloned().unwrap_or(Value::Null),
            )],
        );
    }
    if j.run.failures.is_empty() {
        outcome(
            &mut j.run,
            "visual_audit_summary",
            "passed",
            vec![("failures", n(0))],
        );
    } else {
        let mut names = j.run.failures.clone();
        names.sort();
        names.dedup();
        let count = j.run.failures.len() as i64;
        outcome(
            &mut j.run,
            "visual_audit_summary",
            "failed",
            vec![
                ("failures", n(count)),
                ("names", arr(names.iter().map(|x| s(x.as_str())).collect())),
            ],
        );
    }
    Ok(())
}

/// Only names and roles from the exact owned app are retained, never raw logs.
pub(super) fn failure_diagnostics(j: &mut J) {
    if j.st.app.is_none() || j.st.app_status().is_some() {
        return;
    }
    let status = j
        .jsn(
            "return document.querySelector('.terminal-status')?.textContent ?? '';",
            3,
        )
        .unwrap_or_default();
    j.note("terminal_at_failure", vec![("terminal_status", s(status))]);
    if let Ok(state) = j.st.query("return JSON.stringify({alerts:[...document.querySelectorAll('[role=alert],[role=status],.ws-err,.ws-conn,.toast')].map(e=>e.textContent.trim().slice(0,160)),buttons:[...document.querySelectorAll('dialog[open] button')].map(b=>[b.textContent.trim().slice(0,24),b.disabled,b.getAttribute('aria-disabled'),b.dataset.why??'']),open:[...document.querySelectorAll('dialog[open]')].map(d=>d.getAttribute('aria-label')),receipt:document.querySelector('.ws-receipt')?.textContent??null,focus:document.activeElement?.tagName});", 3) {
        j.note("dialog_at_failure", vec![("state", state)]);
    }
    let route = j.jsn("return location.pathname;", 3).unwrap_or_default();
    let service_log = std::fs::metadata(j.st.scratch.join("service.log"))
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    let visible = j.jsn("return (document.querySelector('.main')?.textContent ?? '').replace(/\\s+/g, ' ').trim().slice(0, 1500);", 3).unwrap_or_default();
    j.note(
        "page_at_failure",
        vec![
            ("route", s(route)),
            ("service_log_bytes", n(service_log)),
            ("main_text", s(visible)),
        ],
    );
    let nodes = a11y::names(j.group(), 90);
    j.note(
        "owned_accessibility_diagnostic",
        vec![(
            "nodes",
            arr(nodes
                .into_iter()
                .map(|(role, name)| obj(vec![("role", s(role)), ("name", s(name))]))
                .collect()),
        )],
    );
    stop(&mut j.st.app);
}

impl J {
    /// Registering and activating the project, then the task form, the draft and the second project.
    pub fn lifecycle(&mut self) -> Res<()> {
        let project = self.home.join("journey");
        let second = self.home.join("second");
        self.launch("dark")?;
        self.wait_found("journey_window", 15, "Add project")?;
        self.loaded()?;
        self.add_project(&project)?;
        self.wait_found("registered_project_visible", 15, "Activate")?;
        let inert = self.registration_inert(&project);
        self.check("registration_is_inert", inert, vec![("channel", s("dev"))]);
        self.audit("project before activation", "dark")?;
        self.click("Activate")?;
        self.wait_gone("activation_finished", 60, "Activate")?;
        self.step("activation", vec![]);
        self.audit("project board empty", "dark")?;
        self.popovers("project board")?;
        self.click("New task")?;
        self.audit("new task in project", "dark")?;
        self.worktree_choice(&project)?;
        self.click("Sprint")?;
        let route = self.yes("return document.querySelector('.c-route') && ![...document.querySelectorAll('.c-route button')].some(b => b.title.includes('sprint route changes are unavailable')) ? 'yes' : 'no';")?;
        self.check("sprint_route_control_not_placeholder", route, vec![]);
        self.audit("new sprint configured route", "dark")?;
        self.click("Task")?;
        self.fill("Describe the task", DRAFT_TITLE)?;
        self.paste(CONSTRAINT)?;
        self.wait_js("constraint_pasted", 10, "return [...document.querySelectorAll('textarea')].some(t => t.value.includes('Never lose constraint')) ? 'yes' : ''")?;
        self.release_clipboards();
        self.click("Save draft")?;
        self.wait_text("draft_visible", 15, DRAFT_TITLE)?;
        let started = self
            .store_count(&project, "SELECT count(*) FROM runtime_tasks")
            .unwrap_or(0);
        self.check(
            "description_only_draft_does_not_start",
            started == 0,
            vec![("runtime_tasks", n(started))],
        );
        self.audit("project board with draft", "dark")?;
        self.inspector_open("project board with draft")?;
        self.add_project(&second)?;
        self.wait_js(
            "second_project_visible",
            15,
            "return document.querySelectorAll('.proj').length === 2 ? 'yes' : ''",
        )?;
        self.step("two_projects", vec![]);
        self.common_screens("two projects", "dark")?;
        self.open_project("journey")?;
        self.open_task("task_link", DRAFT_TITLE)?;
        sleep_ms(300);
        self.audit("task session draft", "dark")?;
        self.work_panel_closed("task session draft")?;
        self.start_and_question(None)?;
        self.audit("task session question", "dark")?;
        self.popovers("task session question")?;
        self.resize(960, 540)?;
        sleep_ms(500);
        self.audit("task session at minimum size", "dark")?;
        self.resize(1440, 900)?;
        sleep_ms(400);
        self.close_window()?;
        self.relaunch("light", "reopen_window")?;
        self.open_project("journey")?;
        self.audit("project board light", "light")?;
        self.open_task("reopen_question_link", DRAFT_TITLE)?;
        self.wait_text("reopened_question", 30, "How should we finish?")?;
        let alive = self
            .st
            .service
            .as_mut()
            .is_some_and(|c| c.try_wait().ok().flatten().is_none());
        self.check("question_survives_window_close", alive, vec![]);
        self.audit("task session question light", "light")?;
        self.fill("Your answer", "first line\nsecond line")?;
        self.click("Send answer")?;
        self.wait("answer_delivered", 60, |j| {
            Ok(j.store_count(
                &project,
                "SELECT count(*) FROM runtime_events WHERE type='USER_ANSWER_RECEIVED'",
            )? >= 1)
        })?;
        self.step("multiline_answer", vec![]);
        self.wait("runtime_result", 90, |j| {
            Ok(j.task_state(&project)?.as_deref() == Some("COMPLETED")
                && j.text_seen("Owner decision explained."))
        })?;
        self.step("runtime_owned_result", vec![]);
        self.audit("task session result", "light")?;
        self.work_panel_closed("task session result")?;
        let task_at = self.path()?;
        self.click("Work panel")?;
        self.work_panel_open()?;
        for href in self.follow(".work-dock:not([hidden]) .work-dock-tab:not([aria-current])")? {
            self.open_link(&href)?;
            sleep_ms(200);
            self.work_panel_open()?;
            self.audit(
                &format!("result tab {}", href.rsplit('/').next().unwrap_or("")),
                "light",
            )?;
        }
        self.close_work_panel(&task_at)?;
        // A finished worker's stream is its whole history, read-only, with its result at the end.
        self.worker_roster(&task_at)?;
        let finished = self.follow(".work-dock-overview .wg:last-of-type ~ a.wcard")?;
        self.open_link(&finished[0])?;
        sleep_ms(300);
        let history = self.yes("return document.querySelector('.livepane .stream .stream-in') && !document.querySelector('.livepane .dock-w textarea:not([disabled])') ? 'yes' : '';")?;
        self.check("finished_worker_history_is_read_only", history, vec![]);
        self.audit("actual finished worker", "light")?;
        self.go(&task_at)?;
        sleep_ms(300);
        self.review_feedback_history(&project)?;
        // A held worker keeps the task executing: the streaming, queue and steer screens need a turn that stays open.
        let hold = "Hold the turn open for streaming";
        write(&project.join("scenario.txt"), "hold")?;
        self.nav("New task")?;
        self.fill("Describe the task", hold)?;
        self.click("Save draft")?;
        self.wait_text("hold_draft_visible", 15, hold)?;
        self.open_task("hold_task_link", hold)?;
        self.click_task("Start")?;
        self.wait("worker_live", 60, |j| {
            Ok(j.task_state(&project)?.as_deref() == Some("EXECUTING")
                && j.worker_running(&project)?)
        })?;
        self.step("start_held_task", vec![]);
        let hold_at = self.path()?;
        self.close_window()?;
        self.relaunch("dark", "reopen_streaming_window")?;
        self.open_project("journey")?;
        self.open_task("streaming_task_link", hold)?;
        self.wait("observed_streaming", 30, |j| {
            Ok(j.text_seen("Executing") || j.text_seen("Working") || j.text_seen("Planning"))
        })?;
        let executing = self.task_state(&project)?.as_deref() == Some("EXECUTING");
        self.check("streaming_survives_window_close", executing, vec![]);
        self.audit("task session streaming", "dark")?;
        self.work_panel_closed("task session streaming")?;
        // Saved on the machine but not delivered; Edit restores the composer without starting a turn.
        self.fill("Message", "Queued from the audit")?;
        self.click("Queue")?;
        self.click("Queue message")?;
        self.wait_js(
            "queued_message_visible",
            15,
            "return document.querySelector('.queue') ? 'yes' : ''",
        )?;
        self.audit("task session with a queued message", "dark")?;
        self.close_window()?;
        self.relaunch("dark", "reopen_durable_queue")?;
        self.open_project("journey")?;
        self.open_task("durable_queue_task_link", hold)?;
        self.wait_text("durable_queue_restored", 30, "Queued from the audit")?;
        let lost = self.text_seen("may be lost if the app closes");
        self.check("queue_survives_window_close", !lost, vec![]);
        self.click("Actions for queued message 1")?;
        self.click("Edit")?;
        self.wait_js("edit_returns_to_the_field", 15, "return !document.querySelector('.queue') && document.querySelector('[aria-label=\"Message\"]').value === 'Queued from the audit' ? 'yes' : ''")?;
        self.step("queue_and_edit", vec![]);
        self.fill("Message", "Focus on durable conversation")?;
        // The queued row survives a restart, but the new composer's delivery selector starts in Send now.
        self.wait_js(
            "delivery_defaults_to_send_now_after_reopen",
            15,
            "return document.querySelector('.mc-delivery button[aria-label=\"Queue\"][aria-pressed=\"false\"]') ? 'yes' : '';",
        )?;
        self.click("Send message now")?;
        self.wait_js("steer_recorded_during_turn", 30, "return document.body.innerText.includes('Focus on durable conversation') && document.querySelector('[aria-label=\"Message\"]').value === '' ? 'yes' : ''")?;
        self.step("steer_durable_capture_during_turn", vec![]);
        let worker_label = crate::fixture_worker_label();
        self.wait_found_role(
            "workers_in_the_conversation",
            15,
            &format!("{worker_label},"),
            "push button",
        )?;
        self.step(
            "workers_from_the_real_store",
            vec![("through", s("service, native peer, port and screen"))],
        );
        self.audit("task session with workers", "dark")?;
        self.work_panel_closed("task session with workers")?;
        self.click("Work panel")?;
        self.work_panel_open()?;
        for href in self.follow(".work-dock:not([hidden]) .work-dock-tab:not([aria-current])")? {
            self.open_link(&href)?;
            sleep_ms(200);
            self.work_panel_open()?;
            self.audit(
                &format!("task tab {}", href.rsplit('/').next().unwrap_or("")),
                "dark",
            )?;
        }
        self.close_work_panel(&hold_at)?;
        self.worker_roster(&hold_at)?;
        for href in self.follow(".work-dock-overview a.wcard")? {
            self.open_link(&href)?;
            sleep_ms(200);
            self.audit(
                &format!("worker {}", href.rsplit('/').next().unwrap_or("")),
                "dark",
            )?;
            self.popovers(&format!("worker {}", href.rsplit('/').next().unwrap_or("")))?;
            self.worker_roster(&hold_at)?;
        }
        let live = self.q("return JSON.stringify([...document.querySelectorAll('.work-dock-overview a.wcard')].filter(a => a.textContent.includes('Working')).map(a => a.getAttribute('href')));")?;
        let live_href = live
            .as_arr()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .ok_or("no_running_worker_card")?
            .to_string();
        self.open_link(&live_href)?;
        sleep_ms(300);
        // The dock holds the worker's activity and composer beside the task conversation.
        let live_view = self.yes("return location.pathname.includes('/workers/') && document.querySelector('.livepane .d-h .d-title') && document.querySelector('.livepane .stream .stream-in') && document.querySelector('.livepane .dock-w textarea') ? 'yes' : '';")?;
        self.check("worker_live_view", live_view, vec![]);
        self.audit("worker live view", "dark")?;
        // The owner takes the held turn back: Stop pauses the task, and Resume with the hold lifted lets the worker finish.
        self.go(&hold_at)?;
        self.wait_found_task("task_stop_button", 15, "Stop")?;
        write(&project.join("scenario.txt"), "")?;
        self.click_task("Stop")?;
        self.wait("task_paused", 60, |j| {
            Ok(j.has_task("Resume")
                && !j.has("Stop")
                && j.task_state(&project)?.as_deref() == Some("PAUSED"))
        })?;
        self.click_task("Resume")?;
        self.wait("runtime_result_after_hold", 90, |j| {
            Ok(j.task_state(&project)?.as_deref() == Some("COMPLETED")
                && j.text_seen("Fixture result."))
        })?;
        let accepted = self.text_seen("accepted by you");
        let first_line =
            self.js("return document.querySelector('.rcard-h')?.textContent ?? '';")?;
        self.check(
            "runtime_owned_result",
            !accepted && first_line.starts_with("Result v"),
            vec![("heading", s(first_line))],
        );
        self.audit("task session result after hold", "dark")?;
        self.work_panel_closed("task session result after hold")?;
        let guidance_url = self.worker_controls(&project)?;
        self.project_views(&guidance_url)?;
        self.offline_screens(&guidance_url)
    }
}

impl J {
    /// The project board with a result, a real local Git refusal that stays readable inside its still-modal form, and every project view.
    fn project_views(&mut self, task_at: &str) -> Res<()> {
        self.open_project("journey")?;
        sleep_ms(300);
        self.audit("project board with a result", "dark")?;
        self.popovers("project board with a result")?;
        let git = self
            .follow(".ptab")?
            .into_iter()
            .find(|h| h.ends_with("/git"))
            .ok_or("no_git_view")?;
        self.open_link(&git)?;
        self.wait_js("branch_dialog_trigger", 15, "return [...document.querySelectorAll('button')].some(b => b.textContent.trim() === 'Create branch here') ? 'yes' : '';")?;
        self.js("window.__cwBranchTrigger = [...document.querySelectorAll('button')].find(b => b.textContent.trim() === 'Create branch here'); window.__cwBranchTrigger.focus(); return 'yes';")?;
        self.press("Create branch here")?;
        self.fill("Branch name", "main")?;
        self.click("Create branch")?;
        self.wait_js("branch_refusal_inside_modal", 15, "return document.querySelector('dialog[open] [role=alert]')?.textContent.trim() ? 'yes' : '';")?;
        let kept = self.js("return document.querySelector('dialog[open] input').value;")? == "main";
        self.check("branch_form_retained", kept, vec![]);
        self.audit("branch refusal stays in dialog", "dark")?;
        self.click("Cancel")?;
        self.wait_js(
            "branch_cancel_closed",
            15,
            "return document.querySelector('dialog[open]') ? '' : 'yes';",
        )?;
        let focused = self
            .js("return document.activeElement === window.__cwBranchTrigger ? 'yes' : '';")?
            == "yes";
        self.check(
            "dialog_refusal_and_cancel_focus",
            focused && kept,
            vec![("form_retained", b(kept)), ("focus_returned", b(focused))],
        );
        self.open_project("journey")?;
        // A view may carry its own query on these links, so each is found again by its place.
        let views = self.follow(".ptab")?;
        for (index, href) in views.iter().enumerate() {
            self.js(&format!(
                "document.querySelectorAll('.ptab')[{index}].click(); return 'yes';"
            ))?;
            sleep_ms(400);
            let name = href
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("")
                .to_string();
            self.audit(&format!("project view {name}"), "dark")?;
        }
        self.open_project("journey")?;
        sleep_ms(200);
        self.go(task_at)?;
        let want = task_at.to_string();
        self.wait("back_to_the_task", 15, |j| Ok(j.path()? == want))
    }

    /// The service goes away under an open window and again before a launch: the page says so and keeps what it last confirmed.
    fn offline_screens(&mut self, task_at: &str) -> Res<()> {
        let _ = task_at;
        stop(&mut self.st.service);
        self.wait_text("disconnect_visible", 30, "Offline")?;
        self.wait("last_confirmed_age_visible", 30, |j| {
            Ok(j.text_seen("Last confirmed") && j.text_seen("old"))
        })?;
        self.step("disconnected_state", vec![]);
        self.audit("task session offline", "dark")?;
        self.nav("Home")?;
        self.audit("home offline with project", "dark")?;
        self.close_window()?;
        self.relaunch("light", "offline_start")?;
        self.wait_js(
            "offline_banner",
            15,
            "return document.querySelector('.ws-conn') ? 'yes' : ''",
        )?;
        self.audit("home offline at launch", "light")?;
        self.popovers("offline light")?;
        self.close_window()?;
        let socket = self.st.socket();
        let _ = std::fs::remove_file(&socket);
        self.st.start_service()?;
        wait_secs("service_restart", 20, || Ok(socket.exists()))?;
        Ok(())
    }
}
