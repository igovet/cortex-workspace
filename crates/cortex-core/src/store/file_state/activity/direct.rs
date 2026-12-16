//! Validate a committed activity record before cleanup without opening a replica.
use super::*;

pub(in crate::store::file_state) fn decode(bytes: &[u8]) -> CoreResult<Activity> {
    let activity: Activity = serde_json::from_slice(bytes)?;
    if activity.rows.is_empty() == activity.transcript.is_empty()
        || activity.rows.len().max(activity.transcript.len()) > MAX_ROWS
        || activity.task_activity.is_empty()
        || activity.at.is_empty()
        || activity.seed.len() != 32
        || !activity.seed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(INVALID);
    }
    let mut last = std::collections::HashMap::<&str, i64>::new();
    let check = |session: &str, seq: i64, created: &str| -> CoreResult<()> {
        if session.is_empty() || seq < 0 || created.is_empty() {
            return Err(INVALID);
        }
        Ok(())
    };
    for row in &activity.rows {
        check(&row.session, row.seq, &row.created)?;
        if last
            .insert(&row.session, row.seq)
            .is_some_and(|p| p.checked_add(1) != Some(row.seq))
        {
            return Err(INVALID);
        }
        serde_json::from_str::<serde::de::IgnoredAny>(&row.body)?;
    }
    for row in &activity.transcript {
        check(&row.session, row.seq, &row.created)?;
        if row.kind != "agent_message"
            || row.attachments.is_some()
            || row.message_id.is_none()
            || row.text.is_empty()
            || last
                .insert(&row.session, row.seq)
                .is_some_and(|p| p.checked_add(1) != Some(row.seq))
        {
            return Err(INVALID);
        }
    }
    Ok(activity)
}
