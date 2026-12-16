//! Shared repository contract: every adapter of the ports must pass `run_all`.
use super::AllPorts;
use crate::kernel::*;
use crate::planning::{Plan, WorkerResult};
use crate::ports::*;
use crate::project::Project;
use crate::routing::{Effort, Route};
use crate::settings::RoutingProfiles;
use crate::task::*;
use serde_json::json;

pub fn run_all<S: AllPorts>(make: impl Fn() -> S) {
    projects(&make());
    tasks(&make());
    nodes(&make());
    events_and_inbox(&make());
    reports(&make());
    questions(&make());
    channels(&make());
    receipts(&make());
    transcripts(&make());
    settings(&make());
}

pub fn seed<S: AllPorts>(s: &S) -> (Project, TaskRef) {
    let p = Project::create("Demo App", "/tmp/demo").unwrap();
    ProjectRepo::create(s, &p).unwrap();
    let (t, _) = Task::create(p.id().clone(), "title", "goal", TaskOptions::default()).unwrap();
    TaskRepo::create(s, &t).unwrap();
    let at = TaskRef::new(p.id().clone(), t.id().clone());
    (p, at)
}

pub fn plan() -> Plan {
    Plan::from_value(&json!({"outcomes":[{"id":"o"}],"tasks":[
        {"id":"a","role":"general","objective":"x","scope":["src/"]},
        {"id":"b","role":"explorer","objective":"y","scope":["docs/"],"dependencies":["a"]}]})).unwrap()
}

pub fn projects<S: AllPorts>(s: &S) {
    assert!(ProjectRepo::list(s).unwrap().is_empty());
    let p1 = Project::create("One", "/a").unwrap();
    let p2 = Project::create("Two", "/b").unwrap();
    ProjectRepo::create(s, &p1).unwrap();
    ProjectRepo::create(s, &p2).unwrap();
    assert!(matches!(ProjectRepo::create(s, &p1), Err(PortError::AlreadyExists(_))));
    assert_eq!(ProjectRepo::get(s, p1.id()).unwrap(), Some(p1.clone()));
    assert_eq!(ProjectRepo::get(s, &ProjectId::generate()).unwrap(), None);
    let ids: Vec<_> = ProjectRepo::list(s).unwrap().iter().map(|p| p.id().clone()).collect();
    assert_eq!(ids, vec![p1.id().clone(), p2.id().clone()]);
}

pub fn tasks<S: AllPorts>(s: &S) {
    let (p, at) = seed(s);
    let t = TaskRepo::get(s, &at).unwrap().unwrap();
    assert_eq!(t.state(), TaskState::Draft);
    assert_eq!(TaskRepo::list(s, p.id()).unwrap().len(), 1);
    assert_eq!(TaskRepo::get(s, &TaskRef::new(p.id().clone(), TaskId::generate())).unwrap(), None);
    assert!(matches!(TaskRepo::create(s, &t), Err(PortError::AlreadyExists(_))));
    // task for a missing project is refused
    let (orphan, _) = Task::create(ProjectId::generate(), "t", "g", TaskOptions::default()).unwrap();
    assert!(TaskRepo::create(s, &orphan).is_err());

    let mut events = vec![];
    let updated = TaskRepo::update(s, &at, &mut |t| {
        events.push(t.start_planning()?);
        Ok(())
    })
    .unwrap();
    assert_eq!(updated.state(), TaskState::Planning);
    assert_eq!(events.len(), 1);
    assert_eq!(TaskRepo::get(s, &at).unwrap().unwrap().state(), TaskState::Planning);
    // a failing mutation persists nothing
    let err = TaskRepo::update(s, &at, &mut |t| {
        t.accept_plan(plan())?;
        t.start_planning()?;
        Ok(())
    });
    assert!(matches!(err, Err(PortError::Domain(_))));
    assert_eq!(TaskRepo::get(s, &at).unwrap().unwrap().state(), TaskState::Planning);
    assert!(TaskRepo::get(s, &at).unwrap().unwrap().plan().is_none());
    // missing task
    let missing = TaskRef::new(p.id().clone(), TaskId::generate());
    assert!(matches!(TaskRepo::update(s, &missing, &mut |_| Ok(())), Err(PortError::NotFound(_))));
}

pub fn nodes<S: AllPorts>(s: &S) {
    let (_, at) = seed(s);
    assert!(NodeRepo::list(s, &at).unwrap().is_empty());
    let built = nodes_from_plan(&plan()).unwrap();
    // insertion order must not matter; listing is by plan order
    for n in built.iter().rev() {
        NodeRepo::put(s, &at, n).unwrap();
    }
    let listed = NodeRepo::list(s, &at).unwrap();
    assert_eq!(listed.iter().map(|n| n.id().as_str()).collect::<Vec<_>>(), ["n_a", "n_b"]);
    let a = NodeId::parse("n_a").unwrap();
    assert_eq!(NodeRepo::get(s, &at, &a).unwrap().unwrap(), built[0]);
    assert_eq!(NodeRepo::get(s, &at, &NodeId::parse("n_zz").unwrap()).unwrap(), None);

    let route = Route::new("e", "m", Effort::Low).unwrap();
    let n = NodeRepo::update(s, &at, &a, &mut |n| n.start(route.clone()).map(|_| ())).unwrap();
    assert_eq!(n.status(), NodeStatus::Running);
    let res = WorkerResult::from_value(&json!({"report":"r","summary":"s"})).unwrap();
    NodeRepo::update(s, &at, &a, &mut |n| n.complete(res.clone()).map(|_| ())).unwrap();
    let stored = NodeRepo::get(s, &at, &a).unwrap().unwrap();
    assert_eq!((stored.status(), stored.result().unwrap().summary()), (NodeStatus::Completed, "s"));
    // illegal transition leaves the stored node untouched
    assert!(NodeRepo::update(s, &at, &a, &mut |n| n.start(route.clone()).map(|_| ())).is_err());
    assert_eq!(NodeRepo::get(s, &at, &a).unwrap().unwrap().attempts(), 1);
    assert!(matches!(NodeRepo::update(s, &at, &NodeId::parse("n_zz").unwrap(), &mut |_| Ok(())), Err(PortError::NotFound(_))));
}

pub fn events_and_inbox<S: AllPorts>(s: &S) {
    let (_, at) = seed(s);
    assert!(EventLog::read(s, &at).unwrap().is_empty());
    let e1 = DomainEvent::note("one");
    let e2 = DomainEvent::note("two");
    EventLog::append(s, &at, &e1).unwrap();
    EventLog::append(s, &at, &e2).unwrap();
    assert_eq!(EventLog::read(s, &at).unwrap(), vec![e1, e2]);

    assert!(EventLog::take_inbox(s, &at).unwrap().is_empty());
    let m = |t: &str| InboxMessage { at: chrono::Utc::now(), from: "owner".into(), text: t.into() };
    EventLog::push_inbox(s, &at, &m("a")).unwrap();
    EventLog::push_inbox(s, &at, &m("b")).unwrap();
    let got: Vec<_> = EventLog::take_inbox(s, &at).unwrap().into_iter().map(|m| m.text).collect();
    assert_eq!(got, ["a", "b"]);
    assert!(EventLog::take_inbox(s, &at).unwrap().is_empty(), "taking clears the inbox");
}

pub fn reports<S: AllPorts>(s: &S) {
    let (_, at) = seed(s);
    assert!(ReportStore::list(s, &at).unwrap().is_empty());
    let (m1, _) = ReportMeta::publish(None, "First", "sum").unwrap();
    let (m2, _) = ReportMeta::publish(Some(NodeId::parse("n_a").unwrap()), "Second", "").unwrap();
    ReportStore::publish(s, &at, &m1, "# one\n").unwrap();
    ReportStore::publish(s, &at, &m2, "# two\n").unwrap();
    let listed = ReportStore::list(s, &at).unwrap();
    assert_eq!(listed, vec![m1.clone(), m2.clone()]);
    let (meta, body) = ReportStore::get(s, &at, m2.id()).unwrap().unwrap();
    assert_eq!((meta, body.as_str()), (m2, "# two\n"));
    assert!(ReportStore::get(s, &at, &ReportId::generate()).unwrap().is_none());
    assert!(ReportStore::get_draft(s, &at, "d1").unwrap().is_none());
    ReportStore::save_draft(s, &at, "d1", "v1").unwrap();
    ReportStore::save_draft(s, &at, "d1", "v2").unwrap();
    assert_eq!(ReportStore::get_draft(s, &at, "d1").unwrap().as_deref(), Some("v2"));
}

pub fn questions<S: AllPorts>(s: &S) {
    let (_, at) = seed(s);
    let (q, _) = Question::ask(QuestionSource::Coordinator, "Which?", vec!["a".into(), "b".into()], Some("a".into())).unwrap();
    QuestionRepo::create(s, &at, &q).unwrap();
    assert_eq!(QuestionRepo::get(s, &at, q.id()).unwrap(), Some(q.clone()));
    assert_eq!(QuestionRepo::list(s, &at).unwrap(), vec![q.clone()]);
    let answered = QuestionRepo::update(s, &at, q.id(), &mut |q| q.answer("b").map(|_| ())).unwrap();
    assert_eq!(answered.answer_text(), Some("b"));
    assert!(QuestionRepo::update(s, &at, q.id(), &mut |q| q.answer("c").map(|_| ())).is_err());
    assert_eq!(QuestionRepo::get(s, &at, q.id()).unwrap().unwrap().answer_text(), Some("b"));
    assert!(matches!(QuestionRepo::update(s, &at, &QuestionId::generate(), &mut |_| Ok(())), Err(PortError::NotFound(_))));
}

pub fn channels<S: AllPorts>(s: &S) {
    let (_, at) = seed(s);
    let c = Channel::coordinator();
    ChannelRepo::create(s, &at, &c, "s3cret").unwrap();
    let ok = ChannelRepo::authenticate(s, &at, c.id(), "s3cret").unwrap().unwrap();
    assert_eq!(ok.id(), c.id());
    assert!(ChannelRepo::authenticate(s, &at, c.id(), "wrong").unwrap().is_none());
    assert!(ChannelRepo::authenticate(s, &at, &ChannelId::generate(), "s3cret").unwrap().is_none());
    ChannelRepo::revoke(s, &at, c.id()).unwrap();
    assert!(ChannelRepo::authenticate(s, &at, c.id(), "s3cret").unwrap().is_none(), "revoked channels fail");
    assert!(matches!(ChannelRepo::revoke(s, &at, &ChannelId::generate()), Err(PortError::NotFound(_))));
}

pub fn receipts<S: AllPorts>(s: &S) {
    let (_, at) = seed(s);
    assert!(RequestReceipts::get(s, &at, "worker:n_a", "k1").unwrap().is_none());
    assert!(RequestReceipts::put(s, &at, "worker:n_a", "k1", &json!({"ok":1})).unwrap());
    assert!(!RequestReceipts::put(s, &at, "worker:n_a", "k1", &json!({"ok":2})).unwrap(), "first write wins");
    assert_eq!(RequestReceipts::get(s, &at, "worker:n_a", "k1").unwrap(), Some(json!({"ok":1})));
    // other actor / odd characters are independent and safe
    assert!(RequestReceipts::get(s, &at, "coordinator", "k1").unwrap().is_none());
    assert!(RequestReceipts::put(s, &at, "coordinator", "../weird key/..", &json!(true)).unwrap());
    assert_eq!(RequestReceipts::get(s, &at, "coordinator", "../weird key/..").unwrap(), Some(json!(true)));
}

pub fn transcripts<S: AllPorts>(s: &S) {
    let (_, at) = seed(s);
    assert!(TranscriptLog::read(s, &at, "sess1").unwrap().is_empty());
    TranscriptLog::append(s, &at, "sess1", &json!({"n":1})).unwrap();
    TranscriptLog::append(s, &at, "sess1", &json!({"n":2})).unwrap();
    TranscriptLog::append(s, &at, "sess2", &json!({"n":9})).unwrap();
    assert_eq!(TranscriptLog::read(s, &at, "sess1").unwrap(), vec![json!({"n":1}), json!({"n":2})]);
    assert_eq!(TranscriptLog::read(s, &at, "sess2").unwrap().len(), 1);
}

pub fn settings<S: AllPorts>(s: &S) {
    let routing: crate::settings::Routing = serde_json::from_value(json!({"deny":["x/*"],"future":{"a":1}})).unwrap();
    SettingsRepo::save_routing(s, &routing).unwrap();
    assert_eq!(SettingsRepo::routing(s).unwrap(), routing);
    let defaults: crate::settings::Defaults = serde_json::from_value(json!({"defaults":{"language":"ru"},"ceiling":{}})).unwrap();
    SettingsRepo::save_defaults(s, &defaults).unwrap();
    assert_eq!(SettingsRepo::defaults(s).unwrap(), defaults);
    let conns: crate::settings::Connections = serde_json::from_value(json!({"connections":{"c":{"engine":"e","launch_command":["x"]}},"schema_version":1})).unwrap();
    SettingsRepo::save_connections(s, &conns).unwrap();
    assert_eq!(SettingsRepo::connections(s).unwrap(), conns);

    let profiles: RoutingProfiles = serde_json::from_value(json!({"format":2,"active":"a","pending":null,"profiles":{
        "a":{"settings":{"routing":{"deny":["a/*"]}}},
        "b":{"settings":{"routing":{"deny":["b/*"]},"user_defaults":{"defaults":{"language":"en"}}}}}})).unwrap();
    SettingsRepo::save_profiles(s, &profiles).unwrap();
    SettingsRepo::activate_profile(s, "b").unwrap();
    assert_eq!(SettingsRepo::routing(s).unwrap().deny, vec!["b/*"]);
    assert_eq!(SettingsRepo::defaults(s).unwrap().language(), Some("en"));
    assert_eq!(SettingsRepo::profiles(s).unwrap().active.as_deref(), Some("b"));
    assert!(SettingsRepo::activate_profile(s, "nope").is_err());
    assert_eq!(SettingsRepo::routing(s).unwrap().deny, vec!["b/*"], "failed activation changes nothing");
}
