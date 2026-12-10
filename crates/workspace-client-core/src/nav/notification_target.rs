//! Strict notification targets and scoped resolution without UI selectors.
use super::router::{CodeSpot, Route, Scope};
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum NotificationTarget {
    Question {
        project: String,
        task: String,
        decision: String,
    },
    Planning {
        project: String,
        sprint: String,
        decision: String,
    },
    Result {
        project: String,
        task: String,
    },
    Task {
        project: String,
        task: String,
    },
    Sprint {
        project: String,
        sprint: String,
    },
}
fn id(s: &str) -> bool {
    !s.is_empty()
        && s.encode_utf16().count() <= 256
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}
pub fn parse_target(value: serde_json::Value) -> Option<NotificationTarget> {
    let v: NotificationTarget = serde_json::from_value(value).ok()?;
    let good = match &v {
        NotificationTarget::Question {
            project,
            task,
            decision,
        } => id(project) && id(task) && id(decision),
        NotificationTarget::Planning {
            project,
            sprint,
            decision,
        } => id(project) && id(sprint) && id(decision),
        NotificationTarget::Result { project, task }
        | NotificationTarget::Task { project, task } => id(project) && id(task),
        NotificationTarget::Sprint { project, sprint } => id(project) && id(sprint),
    };
    good.then_some(v)
}
/// Shell-side request checks use byte-bounded identifiers and a character-bounded label.
pub fn notification_target(
    label: &str,
    value: serde_json::Value,
) -> Result<NotificationTarget, &'static str> {
    if label.chars().count() > 1000 {
        return Err("notification_label_too_long");
    }
    let target = parse_target(value).ok_or("notification_target_refused")?;
    let ids: Vec<&str> = match &target {
        NotificationTarget::Question {
            project,
            task,
            decision,
        } => vec![project, task, decision],
        NotificationTarget::Planning {
            project,
            sprint,
            decision,
        } => vec![project, sprint, decision],
        NotificationTarget::Result { project, task }
        | NotificationTarget::Task { project, task } => vec![project, task],
        NotificationTarget::Sprint { project, sprint } => vec![project, sprint],
    };
    if ids.iter().any(|id| id.len() > 256) {
        return Err("notification_target_refused");
    }
    Ok(target)
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevealAnchor {
    Decision(String),
    Result,
}
#[derive(Clone, Debug)]
pub struct ProjectInfo {
    pub id: String,
    pub machine: String,
}
#[derive(Clone, Debug)]
pub struct TaskInfo {
    pub id: String,
    pub project: String,
}
#[derive(Clone, Debug)]
pub struct SprintInfo {
    pub id: String,
    pub project: String,
    pub planning_task: Option<String>,
    pub archived: bool,
    pub created: bool,
    pub deleting: bool,
}
#[derive(Default)]
pub struct NotificationFacts {
    pub projects: Vec<ProjectInfo>,
    pub tasks: Vec<TaskInfo>,
    /// Unanswered, non-withdrawn (task, decision) pairs from sessions.
    pub waiting: Vec<(String, String)>,
    pub sprints: Vec<SprintInfo>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationPlace {
    pub route: Route,
    pub reveal: Option<RevealAnchor>,
}
impl NotificationFacts {
    pub fn target_place(&self, target: &NotificationTarget, fallback: &str) -> NotificationPlace {
        let project_id = match target {
            NotificationTarget::Question { project, .. }
            | NotificationTarget::Planning { project, .. }
            | NotificationTarget::Result { project, .. }
            | NotificationTarget::Task { project, .. }
            | NotificationTarget::Sprint { project, .. } => project,
        };
        let project = self.projects.iter().find(|p| &p.id == project_id);
        let machine = |p: &str| {
            self.projects
                .iter()
                .find(|x| x.id == p)
                .or(project)
                .map(|p| p.machine.clone())
                .unwrap_or_else(|| fallback.into())
        };
        let waiting = |task: &str, decision: &str| {
            self.waiting.iter().any(|(t, d)| t == task && d == decision)
        };
        match target {
            NotificationTarget::Question { task, .. }
            | NotificationTarget::Result { task, .. }
            | NotificationTarget::Task { task, .. } => {
                let reveal = match target {
                    NotificationTarget::Question { decision, .. } if waiting(task, decision) => {
                        Some(RevealAnchor::Decision(decision.clone()))
                    }
                    NotificationTarget::Result { .. } => Some(RevealAnchor::Result),
                    _ => None,
                };
                if let Some(s) = self
                    .sprints
                    .iter()
                    .find(|s| s.planning_task.as_deref() == Some(task))
                {
                    return NotificationPlace {
                        route: Route::Sprint {
                            machine: machine(&s.project),
                            project: s.project.clone(),
                            sprint: s.id.clone(),
                            tab: "planning".into(),
                            worker: None,
                        },
                        reveal: if matches!(target, NotificationTarget::Question { .. }) {
                            reveal
                        } else {
                            None
                        },
                    };
                }
                if let Some(t) = self.tasks.iter().find(|t| &t.id == task) {
                    return NotificationPlace {
                        route: Route::Task {
                            machine: machine(&t.project),
                            task: t.id.clone(),
                            tab: None,
                            worker: None,
                            live: false,
                            sub: None,
                            spot: CodeSpot::default(),
                        },
                        reveal,
                    };
                }
            }
            NotificationTarget::Planning { sprint, .. }
            | NotificationTarget::Sprint { sprint, .. } => {
                if let Some(s) = self.sprints.iter().find(|s| &s.id == sprint && !s.archived) {
                    let reveal = match target {
                        NotificationTarget::Planning { decision, .. }
                            if s.planning_task
                                .as_deref()
                                .is_some_and(|t| waiting(t, decision)) =>
                        {
                            Some(RevealAnchor::Decision(decision.clone()))
                        }
                        _ => None,
                    };
                    let route = if reveal.is_none() && s.created && !s.deleting {
                        Route::Project {
                            machine: machine(&s.project),
                            project: s.project.clone(),
                            view: Some("board".into()),
                            scope: Scope::Sprint(s.id.clone()),
                            checkout: None,
                            spot: CodeSpot::default(),
                        }
                    } else {
                        Route::Sprint {
                            machine: machine(&s.project),
                            project: s.project.clone(),
                            sprint: s.id.clone(),
                            tab: if reveal.is_none() && s.deleting {
                                "summary"
                            } else {
                                "planning"
                            }
                            .into(),
                            worker: None,
                        }
                    };
                    return NotificationPlace { route, reveal };
                }
            }
        }
        let route = if let Some(p) = project {
            Route::Project {
                machine: p.machine.clone(),
                project: p.id.clone(),
                view: Some("board".into()),
                scope: Scope::All,
                checkout: None,
                spot: CodeSpot::default(),
            }
        } else {
            Route::Home {
                machine: fallback.into(),
            }
        };
        NotificationPlace {
            route,
            reveal: None,
        }
    }
}
/// Choose an existing tab, preferring the active tab then an exact address.
/// A caller still applies any unsaved-settings leave guard before navigation.
pub fn existing_tab(list: &super::tabs::TabList, wanted: &Route) -> Option<u64> {
    use super::router::{href_of, parse_route};
    let href = href_of(wanted);
    let mut order: Vec<_> = list.tabs.iter().collect();
    order.sort_by_key(|t| t.id != list.active);
    if let Some(t) = order.iter().find(|t| t.href() == href) {
        return Some(t.id);
    }
    order
        .into_iter()
        .find(|t| {
            let (path, query) = t.href().split_once('?').unwrap_or((t.href(), ""));
            let shown = parse_route(path, query);
            match (&shown, wanted) {
                (Route::Task { task: a, .. }, Route::Task { task: b, .. }) => a == b,
                (Route::Sprint { sprint: a, .. }, Route::Sprint { sprint: b, .. }) => a == b,
                (
                    Route::Project {
                        scope: Scope::Sprint(a),
                        ..
                    },
                    Route::Sprint { sprint: b, .. },
                )
                | (
                    Route::Sprint { sprint: a, .. },
                    Route::Project {
                        scope: Scope::Sprint(b),
                        ..
                    },
                )
                | (
                    Route::Project {
                        scope: Scope::Sprint(a),
                        ..
                    },
                    Route::Project {
                        scope: Scope::Sprint(b),
                        ..
                    },
                ) => a == b,
                _ => false,
            }
        })
        .map(|t| t.id)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn planning_question_and_created_sprint_landing() {
        let facts = NotificationFacts {
            projects: vec![ProjectInfo {
                id: "p".into(),
                machine: "m".into(),
            }],
            tasks: vec![],
            waiting: vec![("t".into(), "d".into())],
            sprints: vec![SprintInfo {
                id: "s".into(),
                project: "p".into(),
                planning_task: Some("t".into()),
                archived: false,
                created: true,
                deleting: false,
            }],
        };
        let question = NotificationTarget::Planning {
            project: "p".into(),
            sprint: "s".into(),
            decision: "d".into(),
        };
        let place = facts.target_place(&question, "fallback");
        assert!(matches!(place.route, Route::Sprint { ref tab, .. } if tab == "planning"));
        assert_eq!(place.reveal, Some(RevealAnchor::Decision("d".into())));
        let sprint = NotificationTarget::Sprint {
            project: "p".into(),
            sprint: "s".into(),
        };
        assert!(matches!(
            facts.target_place(&sprint, "fallback").route,
            Route::Project {
                scope: Scope::Sprint(_),
                ..
            }
        ));
    }
    #[test]
    fn strict_and_fallback() {
        assert!(parse_target(json!({"kind":"task","project":"p","task":"t","extra":1})).is_none());
        assert!(parse_target(json!({"kind":"task","project":"p","task":"bad id"})).is_none());
        let t = parse_target(json!({"kind":"result","project":"p","task":"t"})).unwrap();
        let f = NotificationFacts {
            projects: vec![ProjectInfo {
                id: "p".into(),
                machine: "m".into(),
            }],
            ..Default::default()
        };
        assert!(matches!(
            f.target_place(&t, "x").route,
            Route::Project { .. }
        ));
    }
}
