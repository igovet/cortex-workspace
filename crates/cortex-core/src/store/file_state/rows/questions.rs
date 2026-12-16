//! Task-scoped lookup of one committed question, without a SQL projection.

use super::{binding::Binding, column, scan_changes, Cell, Change};
use crate::{store::file_state::log, CoreError, CoreResult};
use std::path::{Path, PathBuf};

mod answer;
mod consultation;
mod expire;
mod withdraw;

use consultation::ConsultationReader;
pub use consultation::ConsultationWait;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingQuestion {
    pub dedup_key: String,
    pub status: String,
    pub answer: Option<String>,
}

impl crate::Store {
    /// Outer None is a format-12 store. Inner None is an absent question in
    /// the verified format-13 generation.
    pub fn file_pending_question(
        &self,
        task: &str,
        question: &str,
    ) -> CoreResult<Option<Option<PendingQuestion>>> {
        self.with_question_reader(|reader, root, generation, checkout| {
            reader.read(root, generation, checkout, task, question)
        })
    }

    /// Consultation authority, observed delivery, and memory waits at one
    /// verified position. None uses the existing SQLite query.
    pub fn file_question_consultation_wait(
        &self,
        task: &str,
        proposal: &str,
    ) -> CoreResult<Option<ConsultationWait>> {
        Ok(self
            .with_question_reader(|reader, root, generation, checkout| {
                reader
                    .consultation
                    .read(root, generation, checkout, task, proposal)
            })?
            .flatten())
    }

    fn with_question_reader<T>(
        &self,
        read: impl FnOnce(&mut QuestionReader, &Path, &str, &str) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        let _access = self.access()?;
        let (shared, generation) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (
                replica.shared.clone(),
                super::super::generation(&replica.selector)?,
            )
        };
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|position| position.id == generation)
            .and_then(|position| position.questions.take())
            .unwrap_or_default();
        let checkout = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let result = read(&mut reader, &self.key.directory(), &generation, checkout)?;
        if let Some(position) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|position| position.id == generation && position.questions.is_none())
        {
            position.questions = Some(reader);
        }
        Ok(Some(result))
    }
}

/// Retain one selected question across polls of the same committed generation.
#[derive(Default)]
pub(in crate::store::file_state) struct QuestionReader {
    key: Option<(PathBuf, String, String, String, String)>,
    cursor: log::Cursor,
    binding: Binding,
    selected: Option<(i64, PendingQuestion)>,
    consultation: ConsultationReader,
}

impl QuestionReader {
    pub(in crate::store::file_state) fn read(
        &mut self,
        root: &Path,
        generation: &str,
        checkout: &str,
        task: &str,
        id: &str,
    ) -> CoreResult<Option<PendingQuestion>> {
        if !self.key.as_ref().is_some_and(|(r, g, c, t, i)| {
            r == root && g == generation && c == checkout && t == task && i == id
        }) {
            *self = Self {
                consultation: std::mem::take(&mut self.consultation),
                ..Self::default()
            };
            self.key = Some((
                root.to_owned(),
                generation.into(),
                checkout.into(),
                task.into(),
                id.into(),
            ));
        }
        let scanned = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| observe(&mut self.selected, change, task, id),
        )
        .and_then(|next| {
            if next.is_some() {
                self.binding.validate(checkout)?;
            }
            Ok(next)
        });
        match scanned {
            Ok(Some(next)) => self.cursor.advance(next),
            Ok(None) if self.cursor.position().0 != 0 => {}
            Ok(None) => return Err(CoreError::Refused("file_state_log_corrupt")),
            Err(error) => {
                *self = Self {
                    consultation: std::mem::take(&mut self.consultation),
                    ..Self::default()
                };
                return Err(error);
            }
        }
        Ok(self.selected.as_ref().map(|(_, question)| question.clone()))
    }
}

fn observe(
    selected: &mut Option<(i64, PendingQuestion)>,
    change: Change<'_>,
    task: &str,
    id: &str,
) -> CoreResult<()> {
    let insert =
        |selected: &mut Option<(i64, PendingQuestion)>, columns: &[String], row: &[Cell]| {
            let field = |name| {
                column(columns, name)
                    .and_then(|index| row.get(index))
                    .ok_or(INVALID)
            };
            let text = |name| match field(name)? {
                Cell::Text(value) => Ok(value),
                _ => Err(INVALID),
            };
            if text("id")? != id || text("task_id")? != task {
                return Ok(());
            }
            let Cell::Integer(rowid) = field("rowid")? else {
                return Err(INVALID);
            };
            let answer = match field("answer_text")? {
                Cell::Null => None,
                Cell::Text(value) => Some(value.clone()),
                _ => return Err(INVALID),
            };
            if selected.is_some() {
                return Err(INVALID);
            }
            *selected = Some((
                *rowid,
                PendingQuestion {
                    dedup_key: text("dedup_key")?.clone(),
                    status: text("status")?.clone(),
                    answer,
                },
            ));
            Ok(())
        };
    match change {
        Change::Reset => *selected = None,
        Change::Row {
            table: "pending_questions",
            columns,
            row,
        } => insert(selected, columns, row)?,
        Change::Delta {
            table: "pending_questions",
            columns,
            touched,
            rows,
        } => {
            for key in touched {
                let [Cell::Integer(rowid)] = key.as_slice() else {
                    return Err(INVALID);
                };
                if selected.as_ref().is_some_and(|(key, _)| key == rowid) {
                    *selected = None;
                }
            }
            for row in rows {
                insert(selected, columns, row)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::journal::tests::Scratch;

    #[test]
    fn question_lookup_tracks_committed_replacements_and_removals() -> CoreResult<()> {
        let root = Scratch::new();
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let snapshot = br#"{"snapshot":true,"tables":[{"name":"pending_questions","columns":["rowid","task_id","id","dedup_key","status","answer_text"],"touched":[],"rows":[[{"integer":3},{"text":"task"},{"text":"q"},{"text":"key"},{"text":"open"},"null"]]}],"sequences":null}"#;
        let answer = br#"{"snapshot":false,"tables":[{"name":"pending_questions","columns":["rowid","task_id","id","dedup_key","status","answer_text"],"touched":[[{"integer":3}]],"rows":[[{"integer":3},{"text":"task"},{"text":"q"},{"text":"key"},{"text":"answered"},{"text":"yes"}]]}],"sequences":null}"#;
        let delete = br#"{"snapshot":false,"tables":[{"name":"pending_questions","columns":["rowid","task_id","id","dedup_key","status","answer_text"],"touched":[[{"integer":3}]],"rows":[]}],"sequences":null}"#;
        let mut cursor = log::create(&root.0, &generation, snapshot)?;
        let mut reader = QuestionReader::default();
        assert_eq!(
            reader.read(&root.0, &generation, "/test", "wrong", "q")?,
            None
        );
        let mut read = || reader.read(&root.0, &generation, "/test", "task", "q");
        let open = PendingQuestion {
            dedup_key: "key".into(),
            status: "open".into(),
            answer: None,
        };
        assert_eq!(read()?, Some(open.clone()));
        assert_eq!(read()?, Some(open));

        log::append(&root.0, &generation, &mut cursor, answer)?;
        assert_eq!(
            read()?,
            Some(PendingQuestion {
                dedup_key: "key".into(),
                status: "answered".into(),
                answer: Some("yes".into()),
            })
        );
        log::append(&root.0, &generation, &mut cursor, delete)?;
        assert_eq!(read()?, None);
        Ok(())
    }
}
