//! Test support: in-memory fakes of every port and the shared repository contract suite.
//! The same `contract::run_all` runs against this fake and against the file adapters in cortex-store.
pub mod contract;

use crate::kernel::*;
use crate::ports::*;
use crate::project::Project;
use crate::settings::{Connections, Defaults, Routing, RoutingProfiles};
use crate::task::{Channel, DomainEvent, Node, Question, ReportMeta, Task};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;


/// Everything a contract run needs.
pub trait AllPorts:
    ProjectRepo + TaskRepo + NodeRepo + EventLog + ReportStore + QuestionRepo + ChannelRepo + RequestReceipts + TranscriptLog + SettingsRepo
{
}
impl<T> AllPorts for T where
    T: ProjectRepo + TaskRepo + NodeRepo + EventLog + ReportStore + QuestionRepo + ChannelRepo + RequestReceipts + TranscriptLog + SettingsRepo
{
}

#[derive(Default)]
struct State {
    projects: Vec<Project>,
    tasks: HashMap<TaskRef, Task>,
    nodes: HashMap<TaskRef, BTreeMap<String, Node>>,
    events: HashMap<TaskRef, Vec<DomainEvent>>,
    inbox: HashMap<TaskRef, Vec<InboxMessage>>,
    reports: HashMap<TaskRef, Vec<(ReportMeta, String)>>,
    drafts: HashMap<(TaskRef, String), String>,
    questions: HashMap<TaskRef, Vec<Question>>,
    channels: HashMap<(TaskRef, String), (Channel, String)>,
    receipts: HashMap<(TaskRef, String, String), Value>,
    transcripts: HashMap<(TaskRef, String), Vec<Value>>,
    routing: Routing,
    defaults: Defaults,
    connections: Connections,
    profiles: Option<RoutingProfiles>,
}

#[derive(Default)]
pub struct InMemoryStore {
    s: Mutex<State>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.s.lock().unwrap()
    }
}

fn nf<T>(what: &str, id: impl std::fmt::Display) -> PortResult<T> {
    Err(PortError::NotFound(format!("{what} {id}")))
}

impl ProjectRepo for InMemoryStore {
    fn create(&self, p: &Project) -> PortResult<()> {
        let mut s = self.st();
        if s.projects.iter().any(|x| x.id() == p.id()) {
            return Err(PortError::AlreadyExists(p.id().to_string()));
        }
        s.projects.push(p.clone());
        Ok(())
    }
    fn list(&self) -> PortResult<Vec<Project>> {
        let mut v = self.st().projects.clone();
        v.sort_by_key(|p| p.created_at());
        Ok(v)
    }
    fn get(&self, id: &ProjectId) -> PortResult<Option<Project>> {
        Ok(self.st().projects.iter().find(|p| p.id() == id).cloned())
    }
}

impl TaskRepo for InMemoryStore {
    fn create(&self, t: &Task) -> PortResult<()> {
        let mut s = self.st();
        let at = TaskRef::new(t.project_id().clone(), t.id().clone());
        if !s.projects.iter().any(|p| p.id() == t.project_id()) {
            return nf("project", t.project_id());
        }
        if s.tasks.contains_key(&at) {
            return Err(PortError::AlreadyExists(t.id().to_string()));
        }
        s.tasks.insert(at, t.clone());
        Ok(())
    }
    fn get(&self, at: &TaskRef) -> PortResult<Option<Task>> {
        Ok(self.st().tasks.get(at).cloned())
    }
    fn list(&self, project: &ProjectId) -> PortResult<Vec<Task>> {
        let mut v: Vec<Task> = self.st().tasks.values().filter(|t| t.project_id() == project).cloned().collect();
        v.sort_by_key(|t| t.created_at());
        Ok(v)
    }
    fn update(&self, at: &TaskRef, f: Mutation<Task>) -> PortResult<Task> {
        let mut s = self.st();
        let Some(cur) = s.tasks.get(at) else { return nf("task", &at.task) };
        let mut next = cur.clone();
        f(&mut next)?;
        s.tasks.insert(at.clone(), next.clone());
        Ok(next)
    }
}

impl NodeRepo for InMemoryStore {
    fn put(&self, at: &TaskRef, n: &Node) -> PortResult<()> {
        self.st().nodes.entry(at.clone()).or_default().insert(n.id().to_string(), n.clone());
        Ok(())
    }
    fn get(&self, at: &TaskRef, id: &NodeId) -> PortResult<Option<Node>> {
        Ok(self.st().nodes.get(at).and_then(|m| m.get(id.as_str())).cloned())
    }
    fn list(&self, at: &TaskRef) -> PortResult<Vec<Node>> {
        let mut v: Vec<Node> = self.st().nodes.get(at).map(|m| m.values().cloned().collect()).unwrap_or_default();
        v.sort_by_key(|n| n.order());
        Ok(v)
    }
    fn update(&self, at: &TaskRef, id: &NodeId, f: Mutation<Node>) -> PortResult<Node> {
        let mut s = self.st();
        let Some(cur) = s.nodes.get(at).and_then(|m| m.get(id.as_str())) else { return nf("node", id) };
        let mut next = cur.clone();
        f(&mut next)?;
        s.nodes.get_mut(at).unwrap().insert(id.to_string(), next.clone());
        Ok(next)
    }
}

impl EventLog for InMemoryStore {
    fn append(&self, at: &TaskRef, e: &DomainEvent) -> PortResult<()> {
        self.st().events.entry(at.clone()).or_default().push(e.clone());
        Ok(())
    }
    fn read(&self, at: &TaskRef) -> PortResult<Vec<DomainEvent>> {
        Ok(self.st().events.get(at).cloned().unwrap_or_default())
    }
    fn push_inbox(&self, at: &TaskRef, m: &InboxMessage) -> PortResult<()> {
        self.st().inbox.entry(at.clone()).or_default().push(m.clone());
        Ok(())
    }
    fn take_inbox(&self, at: &TaskRef) -> PortResult<Vec<InboxMessage>> {
        Ok(self.st().inbox.remove(at).unwrap_or_default())
    }
}

impl ReportStore for InMemoryStore {
    fn publish(&self, at: &TaskRef, m: &ReportMeta, md: &str) -> PortResult<()> {
        self.st().reports.entry(at.clone()).or_default().push((m.clone(), md.to_string()));
        Ok(())
    }
    fn list(&self, at: &TaskRef) -> PortResult<Vec<ReportMeta>> {
        Ok(self.st().reports.get(at).map(|v| v.iter().map(|(m, _)| m.clone()).collect()).unwrap_or_default())
    }
    fn get(&self, at: &TaskRef, id: &ReportId) -> PortResult<Option<(ReportMeta, String)>> {
        Ok(self.st().reports.get(at).and_then(|v| v.iter().find(|(m, _)| m.id() == id).cloned()))
    }
    fn save_draft(&self, at: &TaskRef, id: &str, md: &str) -> PortResult<()> {
        self.st().drafts.insert((at.clone(), id.to_string()), md.to_string());
        Ok(())
    }
    fn get_draft(&self, at: &TaskRef, id: &str) -> PortResult<Option<String>> {
        Ok(self.st().drafts.get(&(at.clone(), id.to_string())).cloned())
    }
}

impl QuestionRepo for InMemoryStore {
    fn create(&self, at: &TaskRef, q: &Question) -> PortResult<()> {
        self.st().questions.entry(at.clone()).or_default().push(q.clone());
        Ok(())
    }
    fn get(&self, at: &TaskRef, id: &QuestionId) -> PortResult<Option<Question>> {
        Ok(self.st().questions.get(at).and_then(|v| v.iter().find(|q| q.id() == id)).cloned())
    }
    fn list(&self, at: &TaskRef) -> PortResult<Vec<Question>> {
        Ok(self.st().questions.get(at).cloned().unwrap_or_default())
    }
    fn update(&self, at: &TaskRef, id: &QuestionId, f: Mutation<Question>) -> PortResult<Question> {
        let mut s = self.st();
        let Some(q) = s.questions.get_mut(at).and_then(|v| v.iter_mut().find(|q| q.id() == id)) else { return nf("question", id) };
        let mut next = q.clone();
        f(&mut next)?;
        *q = next.clone();
        Ok(next)
    }
}

impl ChannelRepo for InMemoryStore {
    fn create(&self, at: &TaskRef, c: &Channel, secret: &str) -> PortResult<()> {
        self.st().channels.insert((at.clone(), c.id().to_string()), (c.clone(), secret.to_string()));
        Ok(())
    }
    fn authenticate(&self, at: &TaskRef, id: &ChannelId, secret: &str) -> PortResult<Option<Channel>> {
        Ok(self
            .st()
            .channels
            .get(&(at.clone(), id.to_string()))
            .filter(|(c, s)| !c.is_revoked() && s == secret)
            .map(|(c, _)| c.clone()))
    }
    fn revoke(&self, at: &TaskRef, id: &ChannelId) -> PortResult<()> {
        match self.st().channels.get_mut(&(at.clone(), id.to_string())) {
            Some((c, _)) => {
                c.revoke();
                Ok(())
            }
            None => nf("channel", id),
        }
    }
}

impl RequestReceipts for InMemoryStore {
    fn get(&self, at: &TaskRef, actor: &str, key: &str) -> PortResult<Option<Value>> {
        Ok(self.st().receipts.get(&(at.clone(), actor.into(), key.into())).cloned())
    }
    fn put(&self, at: &TaskRef, actor: &str, key: &str, v: &Value) -> PortResult<bool> {
        let k = (at.clone(), actor.to_string(), key.to_string());
        let mut s = self.st();
        if s.receipts.contains_key(&k) {
            return Ok(false);
        }
        s.receipts.insert(k, v.clone());
        Ok(true)
    }
}

impl TranscriptLog for InMemoryStore {
    fn append(&self, at: &TaskRef, sid: &str, e: &Value) -> PortResult<()> {
        self.st().transcripts.entry((at.clone(), sid.to_string())).or_default().push(e.clone());
        Ok(())
    }
    fn read(&self, at: &TaskRef, sid: &str) -> PortResult<Vec<Value>> {
        Ok(self.st().transcripts.get(&(at.clone(), sid.to_string())).cloned().unwrap_or_default())
    }
}

impl SettingsRepo for InMemoryStore {
    fn routing(&self) -> PortResult<Routing> {
        Ok(self.st().routing.clone())
    }
    fn save_routing(&self, r: &Routing) -> PortResult<()> {
        self.st().routing = r.clone();
        Ok(())
    }
    fn defaults(&self) -> PortResult<Defaults> {
        Ok(self.st().defaults.clone())
    }
    fn save_defaults(&self, d: &Defaults) -> PortResult<()> {
        self.st().defaults = d.clone();
        Ok(())
    }
    fn connections(&self) -> PortResult<Connections> {
        Ok(self.st().connections.clone())
    }
    fn save_connections(&self, c: &Connections) -> PortResult<()> {
        self.st().connections = c.clone();
        Ok(())
    }
    fn profiles(&self) -> PortResult<RoutingProfiles> {
        Ok(self.st().profiles.clone().unwrap_or_else(|| serde_json::from_value(serde_json::json!({})).unwrap()))
    }
    fn save_profiles(&self, p: &RoutingProfiles) -> PortResult<()> {
        self.st().profiles = Some(p.clone());
        Ok(())
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn in_memory_store_satisfies_the_contract() {
        contract::run_all(InMemoryStore::new);
    }
}
