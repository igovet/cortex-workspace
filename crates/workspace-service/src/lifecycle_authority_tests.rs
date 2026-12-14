//! Static adapter inventory. The differential tests exercise the transition
//! policy itself. Here we guard where decisions are made and persisted.
use regex::Regex;
use std::{collections::BTreeSet, fs, path::Path, sync::LazyLock};
use syn::visit::{self, Visit};

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().segments.last().is_some_and(|s| s.ident == "test")
            || (a.path().is_ident("cfg")
                && a.parse_args::<syn::Ident>().is_ok_and(|id| id == "test"))
    })
}

// Inspect literal SQL (including batches and format strings). Metadata updates
// with a state predicate and writes to the retention projections are unrelated.
fn phase_write(sql: &str) -> Option<&'static str> {
    static COMMENTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/|--[^\n]*").unwrap());
    static INSERT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\binto\s+(?:\w+\s*\.\s*)?runtime_tasks\b").unwrap());
    static UPDATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?s)\bupdate\s+(?:or\s+\w+\s+)?(?:\w+\s*\.\s*)?runtime_tasks\b[^;]*?\bset\b([^;]*)",
        )
        .unwrap()
    });
    static END: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:where|returning|from)\b").unwrap());
    static STATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|,)\s*(?:state\s*=|\([^)]*\bstate\b[^)]*\)\s*=)").unwrap()
    });
    let sql = sql.to_ascii_lowercase();
    if !sql.contains("runtime_tasks") {
        return None;
    }
    let sql = COMMENTS
        .replace_all(&sql, " ")
        .replace(['"', '`', '[', ']', '\''], "");
    if INSERT.is_match(&sql) {
        return Some("insert");
    }
    UPDATE
        .captures_iter(&sql)
        .any(|c| STATE.is_match(END.split(&c[1]).next().unwrap()))
        .then_some("update")
}

#[derive(Default)]
struct Inventory {
    file: String,
    function: String,
    edges: BTreeSet<(String, String)>,
}

impl Inventory {
    fn record(&mut self, operation: &str) {
        self.edges.insert((
            operation.into(),
            format!("{}::{}", self.file, self.function),
        ));
    }

    fn sql(&mut self, text: &str) {
        if let Some(op) = phase_write(text) {
            self.record(op);
        }
    }

    fn callers(&self, op: &str, expected: &[&str]) {
        let actual: BTreeSet<_> = self
            .edges
            .iter()
            .filter(|(action, _)| action == op)
            .map(|(_, site)| site.as_str())
            .collect();
        assert_eq!(actual, expected.iter().copied().collect(), "{op} callers");
    }

    fn inspect(&mut self, root: &Path, dir: &Path) {
        static INTERESTING: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)runtime_tasks|\b(?:apply_tx|insert_started_task_tx|dependency_ready(?:_with_durations)?|phase_graph|ready_graph|Certify)\b").unwrap()
        });
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                self.inspect(root, &path);
                continue;
            }
            let name = path.file_name().unwrap().to_str().unwrap();
            if name.ends_with("tests.rs") || name == "opencode_fixture.rs" {
                continue;
            }
            if !name.ends_with(".rs") && !name.ends_with(".sql") {
                continue;
            }
            let source = fs::read_to_string(&path).unwrap();
            if !INTERESTING.is_match(&source) {
                continue;
            }
            self.file = path.strip_prefix(root).unwrap().display().to_string();
            if name.ends_with(".sql") {
                self.sql(&source);
            } else {
                let ast = syn::parse_file(&source).unwrap_or_else(|e| panic!("{}: {e}", self.file));
                self.visit_file(&ast);
            }
        }
    }
}

impl<'ast> Visit<'ast> for Inventory {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            let old = std::mem::replace(&mut self.function, item.sig.ident.to_string());
            visit::visit_item_fn(self, item);
            self.function = old;
        }
    }
    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            let old = std::mem::replace(&mut self.function, item.sig.ident.to_string());
            visit::visit_impl_item_fn(self, item);
            self.function = old;
        }
    }
    fn visit_lit_str(&mut self, value: &'ast syn::LitStr) {
        self.sql(&value.value());
    }
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.sql(&mac.tokens.to_string());
    }
    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        let name = path.path.segments.last().unwrap().ident.to_string();
        match name.as_str() {
            "apply_tx"
            | "insert_started_task_tx"
            | "phase_graph"
            | "ready_graph"
            | "dependency_ready"
            | "dependency_ready_with_durations"
            | "Certify" => self.record(&name),
            "decide" | "task_tx"
                if self.file == "cortex-core/src/lifecycle/domain.rs"
                    && matches!(
                        self.function.as_str(),
                        "apply_tx" | "insert_started_task_tx"
                    ) =>
            {
                self.record(&name)
            }
            _ => {}
        }
        visit::visit_expr_path(self, path);
    }
}

#[test]
fn task_phase_writes_and_parallel_decisions_use_core_authorities() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut inv = Inventory::default();
    for dir in ["cortex-core/src", "workspace-service/src"] {
        inv.inspect(root, &root.join(dir));
    }
    let writer = "cortex-core/src/lifecycle/domain.rs::apply_tx";
    let start = "cortex-core/src/lifecycle/domain.rs::insert_started_task_tx";
    inv.callers("insert", &["cortex-core/src/lifecycle.rs::create", start]);
    inv.callers("update", &[writer]);
    inv.callers("task_tx", &[writer]);
    inv.callers("decide", &[writer, start]);
    inv.callers(
        "insert_started_task_tx",
        &[
            "cortex-core/src/workspace.rs::admit_native_start",
            "workspace-service/src/native_sessions.rs::create",
        ],
    );
    inv.callers(
        "Certify",
        &[
            "cortex-core/src/lifecycle/completion.rs::complete_tx",
            // syn also visits the kernel's match arm as an expression path.
            "cortex-core/src/lifecycle/transition/task.rs::decide",
        ],
    );
    inv.callers("apply_tx", &[
        "cortex-core/src/lifecycle/domain.rs::state_tx",
        "cortex-core/src/lifecycle/domain.rs::native_recovery_required_tx",
        "cortex-core/src/lifecycle/domain.rs::native_barrier_settled_tx",
        "cortex-core/src/lifecycle/domain.rs::cancel_task_tx",
        "cortex-core/src/lifecycle/domain.rs::interrupt_tx",
        "cortex-core/src/lifecycle/domain.rs::reopen_tx",
        "cortex-core/src/lifecycle/domain.rs::owner_rework_tx",
        "cortex-core/src/lifecycle/domain.rs::owner_pause_as_tx",
        "cortex-core/src/lifecycle/automatic/technical/upgrade.rs::recover_targeted_decision_tx",
        "cortex-core/src/lifecycle/automatic/technical.rs::exhausted_tx",
        "cortex-core/src/lifecycle/automatic/delivery.rs::stage_tx",
        "cortex-core/src/lifecycle/automatic/delivery.rs::route_prior_exhaustion_tx",
        "cortex-core/src/lifecycle/question_routing.rs::stage",
        "cortex-core/src/lifecycle/question_routing.rs::apply_outcome",
        "cortex-core/src/lifecycle/runtime_pause.rs::pause_tx",
        "cortex-core/src/lifecycle/completion.rs::complete_tx",
    ]);

    // Static plan validation may inspect a proposed graph. Scheduling and
    // idle decisions must use the current graph with effective wait edges.
    inv.callers(
        "dependency_ready",
        &[
            "cortex-core/src/lifecycle/plan.rs::validate_inner",
            "cortex-core/src/lifecycle/plan.rs::validate_amended_graph",
            "cortex-core/src/lifecycle/waits/dependency.rs::resolve",
        ],
    );
    inv.callers(
        "dependency_ready_with_durations",
        &[
            "cortex-core/src/scheduler.rs::dependency_ready",
            "cortex-core/src/scheduler.rs::phase_graph",
        ],
    );
    inv.callers(
        "phase_graph",
        &[
            "cortex-core/src/scheduler.rs::ready_graph",
            "cortex-core/src/scheduler.rs::claim_ready_batch_tx",
        ],
    );
    inv.callers(
        "ready_graph",
        &[
            "cortex-core/src/scheduler/policy.rs::ready_retry_deadline_tx",
            "cortex-core/src/scheduler/policy.rs::write_conflict",
            "cortex-core/src/scheduler/policy.rs::claim_obstacles_tx",
            "cortex-core/src/lifecycle/domain.rs::owner_stopped_work_is_idle_tx",
            "cortex-core/src/lifecycle/waits/dependency.rs::independent_work",
            "cortex-core/src/lifecycle/stall.rs::handoff_ready",
            "cortex-core/src/lifecycle/obstacles.rs::settle_parked_tx",
        ],
    );
}

#[test]
fn inventory_distinguishes_phase_mutations_from_metadata_and_fixtures() {
    let mut inv = Inventory {
        file: "fixture".into(),
        ..Inventory::default()
    };
    inv.visit_file(&syn::parse_file(r#"
        #[cfg(test)] mod fixtures { fn seed() { run("UPDATE runtime_tasks SET state=?"); } }
        fn metadata() { run("UPDATE runtime_tasks SET blocker=? WHERE state=?"); }
        fn bypass() { run("BEGIN; UPDATE main.\"runtime_tasks\" SET blocker=?, /*phase*/ [state] = ?;"); }
        fn replace() { run(format!("REPLACE INTO runtime_tasks VALUES ({})", row)); }
        fn parallel() { scheduler::dependency_ready(nodes, stage); }
    "#).unwrap());
    inv.callers("update", &["fixture::bypass"]);
    inv.callers("insert", &["fixture::replace"]);
    inv.callers("dependency_ready", &["fixture::parallel"]);
}
