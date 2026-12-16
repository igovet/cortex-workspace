use super::*;
use crate::store::FileHistory;
use std::ops::Bound;

/// A page uses one bound execution and reads every row and cursor anchor
/// from the same committed snapshot.
pub(super) enum Backend<'a, 'store> {
    Sql {
        db: &'a Connection,
        session: String,
        runtime: String,
    },
    File {
        file: &'a FileHistory<'store>,
        session: &'a str,
        runtime: &'a str,
    },
}

pub(super) enum Renderer<'a> {
    Sql {
        question_narration: LegacyQuestionNarration<'a>,
        closed_replies: HashMap<String, bool>,
        legacy_enabled: bool,
    },
    File(super::file_display::FileDisplay<'a, 'a>),
}

impl<'a, 'store> Backend<'a, 'store> {
    pub(super) fn sql(db: &'a Connection, project: &str, p: &Page) -> CoreResult<(Self, String)> {
        let (session, runtime, binding) = bound(db, project, p)?;
        Ok((
            Self::Sql {
                db,
                session,
                runtime,
            },
            binding,
        ))
    }

    pub(super) fn file(
        file: &'a FileHistory<'store>,
        project: &str,
        p: &Page,
    ) -> CoreResult<(Self, String)> {
        let bound = file.binding(project, &p.target)?;
        let binding = cursor_binding(project, p, bound.session)?;
        Ok((
            Self::File {
                file,
                session: bound.session,
                runtime: bound.runtime,
            },
            binding,
        ))
    }

    pub(super) fn maximum(&self) -> CoreResult<i64> {
        match self {
            Self::Sql { db, session, .. } => {
                Ok(db.query_row(MAXIMUM_SQL, [session, session], |r| r.get(0))?)
            }
            Self::File { file, session, .. } => file.maximum(session),
        }
    }

    pub(super) fn anchor(&self, position: i64) -> CoreResult<String> {
        match self {
            Self::Sql { db, session, .. } => anchor(db, session, position),
            Self::File { file, session, .. } => {
                if position < 0 {
                    return Ok("0".into());
                }
                let at = file
                    .range(
                        session,
                        (Bound::Included(position), Bound::Included(position)),
                        None,
                        false,
                    )?
                    .map(|row| row.map(|row| row.4))
                    .collect::<CoreResult<Vec<_>>>()?;
                anchor_digest(position, &at)
            }
        }
    }

    pub(super) fn forward<T>(
        &self,
        after: i64,
        high: i64,
        limit: usize,
        read: impl FnOnce(&mut dyn Iterator<Item = CoreResult<Source>>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        match self {
            Self::Sql { db, session, .. } => {
                let mut statement = db.prepare(FORWARD_SQL)?;
                let rows = statement.query_map((session, after, high, limit as i64), source_row)?;
                let mut rows = rows.map(|row| row.map_err(Into::into));
                read(&mut rows)
            }
            Self::File { file, session, .. } => {
                let rows = file.range(
                    session,
                    (Bound::Excluded(after), Bound::Included(high)),
                    None,
                    false,
                )?;
                read(&mut rows.take(limit))
            }
        }
    }

    pub(super) fn backward<T>(
        &self,
        before: i64,
        limit: usize,
        read: impl FnOnce(&mut dyn Iterator<Item = CoreResult<Source>>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        match self {
            Self::Sql { db, session, .. } => {
                let mut statement = db.prepare(BACKWARD_SQL)?;
                let rows = statement.query_map((session, before, limit as i64), source_row)?;
                let mut rows = rows.map(|row| row.map_err(Into::into));
                read(&mut rows)
            }
            Self::File { file, session, .. } => {
                let rows = file.range(
                    session,
                    (Bound::Included(0), Bound::Excluded(before)),
                    None,
                    true,
                )?;
                read(&mut rows.take(limit))
            }
        }
    }

    pub(super) fn renderer(&self) -> CoreResult<Renderer<'_>> {
        match self {
            Self::Sql { db, runtime, .. } => Ok(Renderer::Sql {
                question_narration: LegacyQuestionNarration::new(db)?,
                closed_replies: HashMap::new(),
                legacy_enabled: legacy_history_available(db, runtime)?,
            }),
            Self::File {
                file,
                session,
                runtime,
            } => Ok(Renderer::File(super::file_display::FileDisplay::new(
                file, session, runtime,
            ))),
        }
    }

    pub(super) fn render<'r>(
        &'r self,
        renderer: &mut Renderer<'r>,
        source: &Source,
        compact: bool,
        questions: bool,
    ) -> CoreResult<Option<HistoryRow>> {
        match (self, renderer) {
            (
                Self::Sql {
                    db,
                    session,
                    runtime,
                },
                Renderer::Sql {
                    question_narration,
                    closed_replies,
                    legacy_enabled,
                },
            ) => {
                if questions && question_narration.hidden(db, session, runtime, source)? {
                    return Ok(None);
                }
                let mut row = display_row(
                    db,
                    session,
                    runtime,
                    source,
                    closed_replies,
                    *legacy_enabled,
                    compact,
                )?;
                if questions {
                    if let Some(item) = &mut row {
                        item.question_context_sequence =
                            question_narration.context(db, session, runtime, source)?;
                    }
                }
                Ok(row)
            }
            (Self::File { .. }, Renderer::File(renderer)) => {
                renderer.row(source, compact, questions)
            }
            _ => unreachable!("a history renderer belongs to its backend"),
        }
    }
}
