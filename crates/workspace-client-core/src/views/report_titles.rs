//! Scoped report title lookup without a UI or a network dependency.
use crate::{
    client::ClientRequest,
    model::{ReportId, ReportTitle, TaskKey},
};
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReportTitleKey {
    pub task: TaskKey,
    pub report: ReportId,
}
impl ReportTitleKey {
    pub fn valid(&self) -> bool {
        !self.task.project.machine_id.as_str().is_empty()
            && !self.task.project.project_id.as_str().is_empty()
            && !self.task.task_id.as_str().is_empty()
            && exact_id(self.report.as_str())
    }
}
fn exact_id(id: &str) -> bool {
    id.len() == 14
        && id.starts_with("r_")
        && id[2..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn id_at(s: &str, i: usize) -> bool {
    s.as_bytes().get(i..i + 14).is_some_and(|b| {
        b[0].eq_ignore_ascii_case(&b'r') && b[1] == b'_' && b[2..].iter().all(u8::is_ascii_hexdigit)
    })
}
/// Removes displayed report identifiers; a bare or empty title is not a title.
pub fn report_display_title(title: &str, report_id: &str) -> Option<String> {
    if title == report_id {
        return None;
    }
    let mut out = String::new();
    let mut i = 0;
    while i < title.len() {
        let c = title[i..].chars().next().unwrap();
        let mut id = i;
        let mut close = None;
        if c == '(' || c == '[' {
            let end = if c == '(' { ')' } else { ']' };
            let rest = &title[i + 1..];
            let skip = rest.len() - rest.trim_start().len();
            id = i + 1 + skip;
            if title.as_bytes().get(id) == Some(&b'`') {
                id += 1;
            }
            if id_at(title, id) {
                let mut after = id + 14;
                if title.as_bytes().get(after) == Some(&b'`') {
                    after += 1;
                }
                after += title[after..].len() - title[after..].trim_start().len();
                if title[after..].starts_with(end) {
                    close = Some(after + 1);
                }
            }
        } else if c == '`' {
            id += 1;
        }
        if let Some(end) = close {
            i = end;
            continue;
        }
        // If a bracketed pattern did not match, scan its contents normally.
        if c == '(' || c == '[' {
            id = i;
        }
        if id_at(title, id) {
            let mut start = id + 14;
            if title.as_bytes().get(start) == Some(&b'`') {
                start += 1;
            }
            i = start;
            continue;
        }
        out.push(c);
        i += c.len_utf8();
    }
    let cleaned = out.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, ':' | ';' | '|' | '/' | '–' | '—' | '-')
    });
    let result = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!result.is_empty()).then_some(result)
}

/// Exact cache dispatch; an evicted request cannot finish a newer load of the same key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleRequest {
    key: ReportTitleKey,
    generation: u64,
}

impl TitleRequest {
    pub fn key(&self) -> &ReportTitleKey {
        &self.key
    }

    pub fn client_request(&self) -> ClientRequest {
        ClientRequest::ReportTitle {
            task: self.key.task.clone(),
            report_id: self.key.report.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportTitleState {
    Loading,
    Ready(String),
}

#[derive(Debug, Default)]
pub struct ReportTitleCache {
    entries: HashMap<ReportTitleKey, (u64, ReportTitleState)>,
    order: VecDeque<ReportTitleKey>,
    generation: u64,
}

impl ReportTitleCache {
    /// Returns an intent only when the caller must issue a read.
    pub fn request(&mut self, key: ReportTitleKey) -> Option<TitleRequest> {
        if !key.valid() {
            return None;
        }
        if self.entries.contains_key(&key) {
            self.order.retain(|k| k != &key);
            self.order.push_back(key);
            return None;
        }
        self.generation = self.generation.checked_add(1)?;
        self.entries
            .insert(key.clone(), (self.generation, ReportTitleState::Loading));
        self.order.push_back(key.clone());
        if self.order.len() > 512 {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
        Some(TitleRequest {
            key,
            generation: self.generation,
        })
    }

    pub fn get(&self, key: &ReportTitleKey) -> Option<&ReportTitleState> {
        self.entries.get(key).map(|(_, state)| state)
    }

    /// A refusal or mismatched first page can be retried.
    pub fn finish(&mut self, request: TitleRequest, page: Option<&ReportTitle>) {
        let key = request.key;
        let Some((generation, state)) = self.entries.get_mut(&key) else {
            return;
        };
        if *generation != request.generation || *state != ReportTitleState::Loading {
            return;
        }
        let title = page
            .filter(|p| p.report_id == key.report.as_str())
            .and_then(|p| report_display_title(&p.title, key.report.as_str()));
        if let Some(title) = title {
            *state = ReportTitleState::Ready(title);
        } else {
            self.entries.remove(&key);
            self.order.retain(|k| k != &key);
        }
    }
}
