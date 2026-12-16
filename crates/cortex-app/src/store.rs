//! The set of repository ports the application layer needs, as one object-safe bundle.
use cortex_domain::*;

pub trait Store:
    ProjectRepo + TaskRepo + NodeRepo + EventLog + ReportStore + QuestionRepo + ChannelRepo + RequestReceipts + TranscriptLog + SettingsRepo + Send + Sync
{
}
impl<T> Store for T where
    T: ProjectRepo + TaskRepo + NodeRepo + EventLog + ReportStore + QuestionRepo + ChannelRepo + RequestReceipts + TranscriptLog + SettingsRepo + Send + Sync
{
}
