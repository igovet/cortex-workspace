//! cortex-store: file-based adapters for the domain ports (infrastructure only, no business rules).
//! Layout, atomic writes and flock locking follow docs/ARCHITECTURE.md ("Data home").
pub mod fsutil;
pub mod home;
pub mod resources;
pub mod store;

pub use fsutil::with_lock;
pub use home::{default_root, Home};
pub use resources::Resources;
pub use store::FileStore;

// The adapters are one struct implementing every port (they share the layout and locking);
// these aliases give each port its conventional name.
pub type FileProjectRepo = FileStore;
pub type FileTaskRepo = FileStore;
pub type FileNodeRepo = FileStore;
pub type FileEventLog = FileStore;
pub type FileReportStore = FileStore;
pub type FileQuestionRepo = FileStore;
pub type FileChannelRepo = FileStore;
pub type FileRequestReceipts = FileStore;
pub type FileTranscriptLog = FileStore;
pub type FileSettingsRepo = FileStore;
