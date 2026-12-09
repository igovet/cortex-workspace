//! Outstanding platform notifications and one-shot activation tokens.
use super::notification_target::NotificationTarget;
use std::collections::VecDeque;
pub const MAX_OUTSTANDING: usize = 64;
pub const MAX_TOKEN: usize = 512;
fn place(t: &NotificationTarget) -> (&str, &str, &str) {
    match t {
        NotificationTarget::Question { project, task, .. }
        | NotificationTarget::Result { project, task }
        | NotificationTarget::Task { project, task } => ("task", project, task),
        NotificationTarget::Planning {
            project, sprint, ..
        }
        | NotificationTarget::Sprint { project, sprint } => ("sprint", project, sprint),
    }
}
#[derive(Debug)]
struct Entry {
    id: u32,
    target: NotificationTarget,
    token: Option<String>,
}
#[derive(Default, Debug)]
pub struct Outstanding {
    entries: VecDeque<Entry>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Opened {
    pub target: NotificationTarget,
    pub token: Option<String>,
}
impl Outstanding {
    pub fn replaces(&self, t: &NotificationTarget) -> u32 {
        self.entries
            .iter()
            .rev()
            .find(|e| place(&e.target) == place(t))
            .map_or(0, |e| e.id)
    }
    pub fn sent(&mut self, id: u32, target: NotificationTarget) {
        if id == 0 {
            return;
        }
        self.entries
            .retain(|e| e.id != id && place(&e.target) != place(&target));
        self.entries.push_back(Entry {
            id,
            target,
            token: None,
        });
        while self.entries.len() > MAX_OUTSTANDING {
            self.entries.pop_front();
        }
    }
    pub fn token(&mut self, id: u32, token: &str) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            e.token = (!token.is_empty()
                && token.len() <= MAX_TOKEN
                && token.chars().all(|c| c.is_ascii_graphic()))
            .then(|| token.into());
        }
    }
    pub fn invoked(&mut self, id: u32, action: &str) -> Option<Opened> {
        if action != "default" {
            return None;
        }
        let at = self.entries.iter().position(|e| e.id == id)?;
        let e = self.entries.remove(at)?;
        Some(Opened {
            target: e.target,
            token: e.token,
        })
    }
    pub fn closed(&mut self, id: u32) {
        self.entries.retain(|e| e.id != id);
    }
    pub fn drain(&mut self) -> Vec<u32> {
        self.entries.drain(..).map(|e| e.id).collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_and_one_shot() {
        let a = NotificationTarget::Task {
            project: "p".into(),
            task: "t".into(),
        };
        let mut o = Outstanding::default();
        o.sent(1, a.clone());
        assert_eq!(o.replaces(&a), 1);
        o.sent(2, a);
        o.token(2, "token");
        assert!(o.invoked(1, "default").is_none());
        assert!(o.invoked(2, "other").is_none());
        assert_eq!(
            o.invoked(2, "default").unwrap().token.as_deref(),
            Some("token")
        );
        assert!(o.invoked(2, "default").is_none());
    }
}
