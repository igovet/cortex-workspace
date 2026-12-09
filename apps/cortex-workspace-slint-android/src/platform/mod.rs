//! Android services for the native shell. Transport, notification subscriptions and UI
//! navigation stay with the caller; this module does not start anything at launch.

/// Stable ids owned by the native APK, not the webview APK.
pub const ONGOING_CHANNEL: &str = "cortex_native_ongoing";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeChannel {
    Answer,
    Done,
    Failure,
}

impl NoticeChannel {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Answer => "cortex_native_answer",
            Self::Done => "cortex_native_done",
            Self::Failure => "cortex_native_failure",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    PostNotifications,
    RecordAudio,
    Camera,
}

impl Permission {
    pub const fn android_name(self) -> &'static str {
        match self {
            Self::PostNotifications => "android.permission.POST_NOTIFICATIONS",
            Self::RecordAudio => "android.permission.RECORD_AUDIO",
            Self::Camera => "android.permission.CAMERA",
        }
    }

    pub const fn needs_runtime_grant(self, sdk: i32) -> bool {
        !matches!(self, Self::PostNotifications) || sdk >= 33
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechError {
    Busy,
    Unavailable,
}

#[cfg(any(test, target_os = "android"))]
mod speech {
    use super::SpeechError;
    use std::sync::mpsc::{self, Receiver, Sender};

    pub type SpeechResult = Result<String, SpeechError>;
    type PendingSpeech = (i64, Sender<SpeechResult>);

    #[derive(Default)]
    pub(crate) struct SpeechState {
        last_id: i64,
        pending: Option<PendingSpeech>,
    }

    impl SpeechState {
        #[cfg(target_os = "android")]
        pub const fn new() -> Self {
            Self {
                last_id: 0,
                pending: None,
            }
        }

        pub fn begin(&mut self) -> Result<(i64, Receiver<SpeechResult>), SpeechError> {
            if self.pending.is_some() {
                return Err(SpeechError::Busy);
            }
            self.last_id = self
                .last_id
                .checked_add(1)
                .ok_or(SpeechError::Unavailable)?;
            let (send, receive) = mpsc::channel();
            self.pending = Some((self.last_id, send));
            Ok((self.last_id, receive))
        }

        pub fn active(&self) -> Option<i64> {
            self.pending.as_ref().map(|(id, _)| *id)
        }

        pub fn finish(&mut self, id: i64, text: Option<String>) {
            if self.active() == Some(id) {
                if let Some((_, send)) = self.pending.take() {
                    let result = text
                        .map(|s| s.chars().take(16_000).collect())
                        .ok_or(SpeechError::Unavailable);
                    let _ = send.send(result);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn cancellations_errors_and_stale_callbacks_do_not_leak_into_the_next_request() {
            let mut state = SpeechState::default();
            let (first, result) = state.begin().unwrap();
            assert!(matches!(state.begin(), Err(SpeechError::Busy)));
            state.finish(first, Some(String::new()));
            assert_eq!(result.try_recv(), Ok(Ok(String::new())));
            let (next, result) = state.begin().unwrap();
            state.finish(first, Some("late words".into()));
            assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)));
            state.finish(next, None);
            assert_eq!(result.try_recv(), Ok(Err(SpeechError::Unavailable)));
            assert_eq!(state.active(), None);
        }

        #[test]
        fn returns_bounded_unicode_and_recovers_after_a_dropped_receiver() {
            let mut state = SpeechState::default();
            let (first, result) = state.begin().unwrap();
            drop(result);
            state.finish(first, Some("discarded".into()));
            let (next, result) = state.begin().unwrap();
            state.finish(next, Some("🦀".repeat(16_001)));
            assert_eq!(result.try_recv().unwrap().unwrap(), "🦀".repeat(16_000));
        }
    }
}

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::*;
#[cfg(target_os = "android")]
pub use speech::SpeechResult;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_requests_are_version_gated() {
        assert!(!Permission::PostNotifications.needs_runtime_grant(32));
        assert!(Permission::PostNotifications.needs_runtime_grant(33));
        assert!(Permission::Camera.needs_runtime_grant(26));
        assert!(Permission::RecordAudio.needs_runtime_grant(26));
    }
}
