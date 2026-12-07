//! Workspace deep links, independent of browser history.
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use url::form_urlencoded;
const ENC: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');
fn e(s: &str) -> String {
    utf8_percent_encode(s, ENC).to_string()
}
const PROJECT: &[&str] = &[
    "board",
    "list",
    "code",
    "git",
    "worktrees",
    "knowledge",
    "settings",
];
const TASK: &[&str] = &["workers", "changes", "code", "terminal", "chat"];
const SPRINT: &[&str] = &["planning", "workers", "plan", "summary"];
const APP: &[&str] = &["appearance", "voice", "updates", "shortcuts", "machines"];
const MACHINE: &[&str] = &[
    "overview",
    "orchestration",
    "connections",
    "worktrees",
    "storage",
    "diagnostics",
    "remote",
];
const PAGES: &[&str] = &[
    "defaults",
    "coordinator",
    "models",
    "engines",
    "ceiling",
    "routing",
    "auxiliary",
    "availability",
    "profiles",
    "tools",
    "effective",
    "files",
    "policy",
];
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    Standalone,
    Sprint(String),
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeSpot {
    pub file: Option<String>,
    pub line: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Root,
    Home {
        machine: String,
    },
    Board {
        machine: String,
        project: Option<String>,
        list: bool,
    },
    Inbox {
        machine: String,
    },
    Archive {
        machine: String,
    },
    New {
        machine: String,
        kind: String,
        project: Option<String>,
        sprint: Option<String>,
    },
    Project {
        machine: String,
        project: String,
        view: Option<String>,
        scope: Scope,
        checkout: Option<String>,
        spot: CodeSpot,
    },
    Sprint {
        machine: String,
        project: String,
        sprint: String,
        tab: String,
        worker: Option<String>,
    },
    Task {
        machine: String,
        task: String,
        tab: Option<String>,
        worker: Option<String>,
        live: bool,
        sub: Option<String>,
        spot: CodeSpot,
    },
    Settings {
        machine: Option<String>,
        section: String,
        page: Option<String>,
        server: Option<String>,
        tab: Option<String>,
    },
    NotFound {
        path: String,
    },
}
pub fn orchestration_section(route: &Route, project_scoped: bool) -> Option<&str> {
    let Route::Settings { section, page, .. } = route else {
        return None;
    };
    if section == "connections" {
        return Some("connections");
    }
    if section != "orchestration" {
        return None;
    }
    match page.as_deref() {
        None | Some("defaults") => Some("defaults"),
        Some("policy") => Some(if project_scoped {
            "ceiling"
        } else {
            "defaults"
        }),
        Some("effective" | "files") => Some("routing"),
        Some(other) => Some(other),
    }
}
fn nonempty(v: Option<&str>) -> Option<String> {
    v.filter(|s| !s.is_empty()).map(str::to_owned)
}
fn valid_escape(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}
pub fn parse_route(path: &str, search: &str) -> Route {
    let bad = || Route::NotFound { path: path.into() };
    if !valid_escape(path) {
        return bad();
    }
    let Ok(parts) = path
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode_str(s).decode_utf8().map(|x| x.into_owned()))
        .collect::<Result<Vec<_>, _>>()
    else {
        return bad();
    };
    let p: Vec<&str> = parts.iter().map(String::as_str).collect();
    let q: Vec<(String, String)> =
        form_urlencoded::parse(search.trim_start_matches('?').as_bytes())
            .map(|(a, b)| (a.into_owned(), b.into_owned()))
            .collect();
    let get = |key: &str| q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let spot = || CodeSpot {
        file: nonempty(get("file")),
        line: get("line")
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse().ok()),
    };
    if p.is_empty() {
        return Route::Root;
    }
    if p[0] == "settings" {
        if p.len() == 3 && p[1] == "app" && APP.contains(&p[2]) {
            return Route::Settings {
                machine: None,
                section: p[2].into(),
                page: None,
                server: None,
                tab: None,
            };
        }
        if p.len() >= 4 && p[1] == "machine" && !p[2].is_empty() {
            if p.len() == 4 && MACHINE.contains(&p[3]) {
                return Route::Settings {
                    machine: Some(p[2].into()),
                    section: p[3].into(),
                    page: None,
                    server: None,
                    tab: None,
                };
            }
            if p[3] == "orchestration"
                && ((p.len() == 5 && PAGES.contains(&p[4])) || (p.len() == 6 && p[4] == "tools"))
            {
                return Route::Settings {
                    machine: Some(p[2].into()),
                    section: "orchestration".into(),
                    page: Some(p[4].into()),
                    server: p.get(5).map(|s| s.to_string()),
                    tab: nonempty(get("tab")),
                };
            }
        }
        return bad();
    }
    if p.len() < 2 || p[0] != "m" || p[1].is_empty() {
        return bad();
    }
    let m = p[1].to_owned();
    let r = &p[2..];
    match r {
        [] => Route::Home { machine: m },
        ["board"] => Route::Board {
            machine: m,
            project: nonempty(get("project")),
            list: get("view") == Some("list"),
        },
        ["inbox"] => Route::Inbox { machine: m },
        ["archive"] => Route::Archive { machine: m },
        ["new"] => {
            let kind = if get("kind") == Some("sprint") {
                "sprint"
            } else {
                "task"
            };
            Route::New {
                machine: m,
                kind: kind.into(),
                project: get("project").map(str::to_owned),
                sprint: if kind == "task" {
                    nonempty(get("sprint"))
                } else {
                    None
                },
            }
        }
        ["t", id, tail @ ..] if !id.is_empty() => {
            let mut tab = None;
            let mut worker = None;
            let mut live = false;
            let mut sub = None;
            let mut code = CodeSpot::default();
            match tail {
                [] => {}
                [t] if TASK.contains(t) => {
                    tab = Some((*t).into());
                    if *t == "code" {
                        code = spot();
                    }
                }
                ["changes", s] if *s == "diff" || *s == "conflict" => {
                    tab = Some("changes".into());
                    sub = Some((*s).into());
                }
                ["workers", w] if !w.is_empty() => {
                    tab = Some("workers".into());
                    worker = Some((*w).into());
                }
                ["workers", w, "live"] if !w.is_empty() => {
                    tab = Some("workers".into());
                    worker = Some((*w).into());
                    live = true;
                }
                _ => return bad(),
            }
            Route::Task {
                machine: m,
                task: (*id).into(),
                tab,
                worker,
                live,
                sub,
                spot: code,
            }
        }
        ["p", id, tail @ ..] if !id.is_empty() => {
            let project = (*id).to_owned();
            if let ["s", s, "workers", w] = tail {
                if !s.is_empty() && !w.is_empty() {
                    return Route::Sprint {
                        machine: m,
                        project,
                        sprint: (*s).into(),
                        tab: "workers".into(),
                        worker: Some((*w).into()),
                    };
                }
            }
            let checkout = nonempty(get("checkout"));
            if tail.len() >= 2 && tail.len() <= 3 && tail[0] == "s" && !tail[1].is_empty() {
                let view = tail.get(2).copied().unwrap_or("board");
                if SPRINT.contains(&view) {
                    return Route::Sprint {
                        machine: m,
                        project,
                        sprint: tail[1].into(),
                        tab: view.into(),
                        worker: None,
                    };
                }
                if PROJECT.contains(&view) {
                    return Route::Project {
                        machine: m,
                        project,
                        view: Some(view.into()),
                        scope: Scope::Sprint(tail[1].into()),
                        checkout,
                        spot: if view == "code" {
                            spot()
                        } else {
                            CodeSpot::default()
                        },
                    };
                }
                return bad();
            }
            let scope = if get("scope") == Some("standalone") {
                Scope::Standalone
            } else {
                Scope::All
            };
            match tail {
                [] => Route::Project {
                    machine: m,
                    project,
                    view: None,
                    scope,
                    checkout: None,
                    spot: CodeSpot::default(),
                },
                [v] if PROJECT.contains(v) => Route::Project {
                    machine: m,
                    project,
                    view: Some((*v).into()),
                    scope,
                    checkout,
                    spot: if *v == "code" {
                        spot()
                    } else {
                        CodeSpot::default()
                    },
                },
                _ => bad(),
            }
        }
        _ => bad(),
    }
}
fn query(pairs: Vec<(&str, String)>) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let mut ser = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, &v);
    }
    format!("?{}", ser.finish())
}
fn add_spot<'a>(q: &mut Vec<(&'a str, String)>, s: &CodeSpot) {
    if let Some(f) = &s.file {
        if !f.is_empty() {
            q.push(("file", f.clone()))
        }
    }
    if let Some(l) = s.line {
        q.push(("line", l.to_string()))
    }
}
pub fn href_of(r: &Route) -> String {
    match r {
        Route::Root => "/".into(),
        Route::Home { machine } => format!("/m/{}", e(machine)),
        Route::Inbox { machine } => format!("/m/{}/inbox", e(machine)),
        Route::Archive { machine } => format!("/m/{}/archive", e(machine)),
        Route::Board {
            machine,
            project,
            list,
        } => {
            let mut q = vec![];
            if let Some(p) = project.as_ref().filter(|s| !s.is_empty()) {
                q.push(("project", p.clone()))
            }
            if *list {
                q.push(("view", "list".into()))
            }
            format!("/m/{}/board{}", e(machine), query(q))
        }
        Route::New {
            machine,
            kind,
            project,
            sprint,
        } => {
            let mut q = vec![];
            if kind == "sprint" {
                q.push(("kind", kind.clone()))
            }
            if let Some(p) = project.as_ref().filter(|s| !s.is_empty()) {
                q.push(("project", p.clone()))
            }
            if kind == "task" {
                if let Some(s) = sprint.as_ref().filter(|s| !s.is_empty()) {
                    q.push(("sprint", s.clone()))
                }
            }
            format!("/m/{}/new{}", e(machine), query(q))
        }
        Route::Task {
            machine,
            task,
            tab,
            worker,
            live,
            sub,
            spot,
        } => {
            let base = format!("/m/{}/t/{}", e(machine), e(task));
            if let Some(w) = worker.as_ref().filter(|s| !s.is_empty()) {
                format!(
                    "{base}/workers/{}{}",
                    e(w),
                    if *live { "/live" } else { "" }
                )
            } else if tab.as_deref() == Some("changes") && sub.is_some() {
                format!("{base}/changes/{}", sub.as_ref().unwrap())
            } else if let Some(t) = tab {
                let mut q = vec![];
                add_spot(&mut q, spot);
                format!("{base}/{t}{}", query(q))
            } else {
                base
            }
        }
        Route::Project {
            machine,
            project,
            view,
            scope,
            checkout,
            spot,
        } => {
            let base = format!("/m/{}/p/{}", e(machine), e(project));
            let mut q = vec![];
            if *scope == Scope::Standalone {
                q.push(("scope", "standalone".into()))
            }
            if let Some(c) = checkout.as_ref().filter(|s| !s.is_empty()) {
                q.push(("checkout", c.clone()))
            }
            add_spot(&mut q, spot);
            let path = match scope {
                Scope::Sprint(s) => {
                    format!("{base}/s/{}/{}", e(s), view.as_deref().unwrap_or("board"))
                }
                _ => format!(
                    "{base}{}",
                    view.as_ref().map(|v| format!("/{v}")).unwrap_or_default()
                ),
            };
            format!("{path}{}", query(q))
        }
        Route::Sprint {
            machine,
            project,
            sprint,
            tab,
            worker,
        } => format!(
            "/m/{}/p/{}/s/{}/{}{}",
            e(machine),
            e(project),
            e(sprint),
            tab,
            if tab == "workers" {
                worker
                    .as_ref()
                    .filter(|w| !w.is_empty())
                    .map(|w| format!("/{}", e(w)))
                    .unwrap_or_default()
            } else {
                String::new()
            }
        ),
        Route::Settings {
            machine,
            section,
            page,
            server,
            tab,
        } => {
            if let Some(m) = machine {
                format!(
                    "/settings/machine/{}/{section}{}{}{}",
                    e(m),
                    page.as_ref().map(|s| format!("/{s}")).unwrap_or_default(),
                    server
                        .as_ref()
                        .map(|s| format!("/{}", e(s)))
                        .unwrap_or_default(),
                    tab.as_ref()
                        .map(|s| format!("?tab={}", e(s)))
                        .unwrap_or_default()
                )
            } else {
                format!("/settings/app/{section}")
            }
        }
        Route::NotFound { path } => path.clone(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_and_invalid() {
        for href in [
            "/",
            "/m/a%2Fb/t/%C3%A9/workers/w/live",
            "/m/a/p/p/s/s/code?checkout=x&file=a%2Fb&line=12",
            "/settings/machine/m/orchestration/tools/server?tab=x",
            "/m/m/board?project=p&view=list",
            "/m/m/new?kind=sprint&project=p",
            "/m/m/p/p/code?scope=standalone&file=some+file&line=0",
            "/m/m/t/t/changes/conflict",
            "/m/m/p/p/s/s/workers/w",
            "/settings/app/appearance",
        ] {
            let (p, q) = href.split_once('?').unwrap_or((href, ""));
            let route = parse_route(p, q);
            assert!(!matches!(route, Route::NotFound { .. }));
            assert_eq!(href_of(&route), href);
        }
        assert!(matches!(parse_route("/m/%ZZ", ""), Route::NotFound { .. }));
        assert!(matches!(
            parse_route("/m/a/t/b/invalid", ""),
            Route::NotFound { .. }
        ));
    }
}
