//! Desktop reduced-motion detection.
//!
//! The Linux desktop feeds the settings portal preference to the shared
//! `Theme.reduced-motion` property. The Concept E kit uses it to choose fades,
//! pulses or no transition. Motion is reduced when either of the two portal
//! settings asks for it.

use crate::{set_reduced_motion, ConceptEWindow};
use slint::ComponentHandle;
use std::sync::mpsc::sync_channel;
use std::time::Duration;

/// Give a responsive local portal a chance to set the first frame's preference
/// without leaving the first window stalled on a slow portal.
pub const STARTUP_BUDGET: Duration = Duration::from_millis(200);

/// `enable-animations` is the GNOME switch for animations: `false` means the user wants less
/// motion.
pub fn reduced_from_enable_animations(enabled: bool) -> bool {
    !enabled
}

/// Wait at most `budget` for the first observation from a background source.
/// The source publishes `None` if no initial preference is available. If that
/// first observation misses the deadline, it can still reach the live window,
/// just like any subsequent observation. The source should stop if publishing
/// returns `false` because the event loop no longer accepts updates.
pub fn apply_and_watch_from(
    window: &ConceptEWindow,
    budget: Duration,
    source: impl FnOnce(&mut dyn FnMut(Option<bool>) -> bool) + Send + 'static,
) {
    let (initial, receiver) = sync_channel(0);
    let weak = window.as_weak();
    // A rendezvous makes startup delivery and event-loop delivery exclusive:
    // if the startup receiver times out, send returns the undelivered value.
    let _ = std::thread::Builder::new()
        .name("reduced-motion".into())
        .spawn(move || {
            let mut initial = Some(initial);
            source(&mut |preference| {
                let preference = match initial.take() {
                    Some(initial) => match initial.send(preference) {
                        Ok(()) => return true,
                        Err(undelivered) => undelivered.0,
                    },
                    None => preference,
                };
                preference.is_none_or(|reduced| {
                    weak.clone()
                        .upgrade_in_event_loop(move |window| set_reduced_motion(&window, reduced))
                        .is_ok()
                })
            });
        });
    let initial = receiver.recv_timeout(budget).ok().flatten();
    drop(receiver);
    set_reduced_motion(window, initial.unwrap_or(false));
}

#[cfg(feature = "portal")]
pub use portal::{apply_and_watch, read_portal, FALLBACK_KEY, FALLBACK_NAMESPACE, KEY, NAMESPACE};

#[cfg(feature = "portal")]
mod portal {
    use super::{apply_and_watch_from, reduced_from_enable_animations, STARTUP_BUDGET};
    use crate::ConceptEWindow;
    use futures_lite::{future, Stream, StreamExt};
    use std::{
        future::{poll_fn, Future},
        pin::pin,
        task::Poll,
        time::Duration,
    };
    use zbus::zvariant::{OwnedValue, Value};
    use zbus::{connection::Builder, Connection, Error, Message, Proxy};

    /// The freedesktop appearance namespace.
    pub const NAMESPACE: &str = "org.freedesktop.appearance";
    pub const KEY: &str = "reduced-motion";
    /// GNOME's own switch, for portals without the appearance key.
    pub const FALLBACK_NAMESPACE: &str = "org.gnome.desktop.interface";
    pub const FALLBACK_KEY: &str = "enable-animations";
    const SERVICE: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const INTERFACE: &str = "org.freedesktop.portal.Settings";
    const SETTINGS: [(&str, &str); 2] = [(NAMESPACE, KEY), (FALLBACK_NAMESPACE, FALLBACK_KEY)];

    /// The portal wraps values in a variant (version 1 of the interface wrapped them twice).
    fn reduced_from_value(namespace: &str, value: &Value<'_>) -> Option<bool> {
        match value {
            Value::Value(inner) => reduced_from_value(namespace, inner),
            Value::U32(preference) if namespace == NAMESPACE => Some(*preference == 1),
            Value::Bool(enabled) if namespace == FALLBACK_NAMESPACE => {
                Some(reduced_from_enable_animations(*enabled))
            }
            _ => None,
        }
    }

    async fn proxy(connection: &Connection) -> zbus::Result<Proxy<'_>> {
        Proxy::new(connection, SERVICE, PATH, INTERFACE).await
    }

    async fn read_key(
        proxy: &Proxy<'_>,
        (namespace, key): (&str, &str),
    ) -> zbus::Result<Option<bool>> {
        match proxy
            .call::<_, _, OwnedValue>("Read", &(namespace, key))
            .await
        {
            Ok(value) => Ok(reduced_from_value(namespace, &value)),
            Err(Error::MethodError(..)) => Ok(None),
            Err(other) => Err(other),
        }
    }

    fn combined([appearance, fallback]: [Option<bool>; 2]) -> Option<bool> {
        appearance
            .map(|value| value || fallback.unwrap_or(false))
            .or(fallback)
    }

    /// Reads both portal keys once from the session bus for the diagnostic example.
    /// Unlike the desktop watcher, this reports a transport error or method timeout.
    pub fn read_portal() -> zbus::Result<Option<bool>> {
        future::block_on(async {
            let connection = Builder::session()?
                .method_timeout(Duration::from_secs(1))
                .build()
                .await?;
            let proxy = proxy(&connection).await?;
            let (appearance, fallback) =
                future::try_zip(read_key(&proxy, SETTINGS[0]), read_key(&proxy, SETTINGS[1]))
                    .await?;
            Ok(combined([appearance, fallback]))
        })
    }

    /// Apply the portal preference and keep watching it for the desktop window.
    pub fn apply_and_watch(window: &ConceptEWindow) {
        apply_and_watch_from(window, STARTUP_BUDGET, |publish| {
            let _ = future::block_on(async {
                let connection = Connection::session().await?;
                follow(&connection, publish).await
            });
        });
    }

    async fn follow(
        connection: &Connection,
        publish: &mut dyn FnMut(Option<bool>) -> bool,
    ) -> zbus::Result<()> {
        let proxy = proxy(connection).await?;
        // Subscribe first so a change during the read can't be missed. Poll the
        // signal stream independently so a Read with no reply can't stall it.
        let signals = proxy.receive_signal("SettingChanged").await?;
        follow_settings(
            SETTINGS.map(|key| read_key(&proxy, key)),
            signals.filter_map(setting_changed),
            publish,
        )
        .await;
        Ok(())
    }

    fn setting_changed(message: Message) -> Option<(usize, bool)> {
        let body = message.body();
        let (namespace, key, value) = body.deserialize::<(&str, &str, OwnedValue)>().ok()?;
        let index = SETTINGS.iter().position(|pair| *pair == (namespace, key))?;
        let reduced = reduced_from_value(namespace, &value)?;
        Some((index, reduced))
    }

    async fn follow_settings(
        [appearance, fallback]: [impl Future<Output = zbus::Result<Option<bool>>>; 2],
        changes: impl Stream<Item = (usize, bool)>,
        publish: &mut dyn FnMut(Option<bool>) -> bool,
    ) {
        let mut changes = pin!(changes.fuse());
        let mut reads = [pin!(appearance), pin!(fallback)];
        let mut pending = [true; SETTINGS.len()];
        let mut settings = [None; SETTINGS.len()];
        let mut published = None;

        enum Observation {
            Read(usize, Option<bool>),
            Change(usize, bool),
        }

        while let Some(observation) = poll_fn(|cx| {
            let changes_closed = match changes.as_mut().poll_next(cx) {
                Poll::Ready(Some((index, reduced))) => {
                    return Poll::Ready(Some(Observation::Change(index, reduced)));
                }
                Poll::Ready(None) => true,
                Poll::Pending => false,
            };
            for (index, read) in reads.iter_mut().enumerate() {
                if !pending[index] {
                    continue;
                }
                if let Poll::Ready(result) = read.as_mut().poll(cx) {
                    return Poll::Ready(Some(Observation::Read(index, result.ok().flatten())));
                }
            }
            if changes_closed {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        })
        .await
        {
            match observation {
                Observation::Read(index, reduced) => {
                    pending[index] = false;
                    // A change already seen for this key supersedes its initial reply.
                    settings[index] = settings[index].or(reduced);
                }
                Observation::Change(index, reduced) => settings[index] = Some(reduced),
            }
            let preference = combined(settings);
            // A request to reduce motion is conclusive on its own. Don't end
            // the startup wait early for full motion if the other key may
            // still request reduced motion within the budget.
            if published.is_none()
                && preference != Some(true)
                && (0..SETTINGS.len()).any(|index| pending[index] && settings[index].is_none())
            {
                continue;
            }
            if published != Some(preference) {
                if !publish(preference) {
                    break;
                }
                published = Some(preference);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn either_setting_can_request_reduced_motion() {
            assert_eq!(combined([None, None]), None);
            assert_eq!(combined([None, Some(false)]), Some(false));
            assert_eq!(combined([Some(false), None]), Some(false));
            assert_eq!(combined([Some(false), Some(true)]), Some(true));
            assert_eq!(combined([Some(true), Some(false)]), Some(true));
        }

        #[test]
        fn either_initial_read_can_reduce_motion_while_the_other_never_replies() {
            use futures_lite::stream;

            for responsive in 0..SETTINGS.len() {
                let mut published = Vec::new();
                let reads = std::array::from_fn(|index| async move {
                    if index == responsive {
                        Ok(Some(true))
                    } else {
                        future::pending().await
                    }
                });
                let mut publish = |value| {
                    published.push(value);
                    true
                };
                let watched = follow_settings(reads, stream::pending(), &mut publish);
                assert_eq!(future::block_on(future::poll_once(watched)), None);
                assert_eq!(published, [Some(true)], "responsive key {responsive}");
            }
        }

        #[test]
        fn responsive_reads_publish_the_complete_startup_preference() {
            use futures_lite::stream;

            for (settings, expected) in [
                ([Some(false), Some(true)], Some(true)),
                ([Some(false), None], Some(false)),
                ([None, None], None),
            ] {
                let mut published = Vec::new();
                let mut publish = |value| {
                    published.push(value);
                    true
                };
                let reads = settings.map(|setting| future::ready(Ok(setting)));
                let watched = follow_settings(reads, stream::pending(), &mut publish);
                assert_eq!(future::block_on(future::poll_once(watched)), None);
                assert_eq!(published, [expected]);
            }
        }

        #[test]
        fn late_read_does_not_override_a_newer_signal_for_its_key() {
            use futures_lite::stream;
            use std::cell::{Cell, RefCell};

            let late_read = Cell::new(None);
            let change = Cell::new(Some((0, false)));
            let reads = std::array::from_fn(|index| {
                let late_read = &late_read;
                poll_fn(move |_| {
                    if index == 0 {
                        late_read
                            .get()
                            .map_or(Poll::Pending, |value| Poll::Ready(Ok(Some(value))))
                    } else {
                        Poll::Ready(Ok(Some(false)))
                    }
                })
            });
            let changes = stream::poll_fn(|_| {
                change
                    .take()
                    .map_or(Poll::Pending, |v| Poll::Ready(Some(v)))
            });
            let published = RefCell::new(Vec::new());
            let mut publish = |value| {
                published.borrow_mut().push(value);
                true
            };
            let mut watched = pin!(follow_settings(reads, changes, &mut publish));

            assert_eq!(future::block_on(future::poll_once(watched.as_mut())), None);
            assert_eq!(*published.borrow(), [Some(false)]);
            late_read.set(Some(true));
            assert_eq!(future::block_on(future::poll_once(watched.as_mut())), None);
            assert_eq!(*published.borrow(), [Some(false)]);

            change.set(Some((1, true)));
            assert_eq!(future::block_on(future::poll_once(watched.as_mut())), None);
            assert_eq!(*published.borrow(), [Some(false), Some(true)]);
        }

        #[test]
        fn portal_values_map_to_reduced_motion() {
            // org.freedesktop.appearance reduced-motion: 0 none, 1 reduce.
            assert_eq!(reduced_from_value(NAMESPACE, &Value::U32(0)), Some(false));
            assert_eq!(reduced_from_value(NAMESPACE, &Value::U32(1)), Some(true));
            // GNOME fallback: enable-animations=false means reduced motion.
            assert_eq!(
                reduced_from_value(FALLBACK_NAMESPACE, &Value::Bool(true)),
                Some(false)
            );
            assert_eq!(
                reduced_from_value(FALLBACK_NAMESPACE, &Value::Bool(false)),
                Some(true)
            );
            // The running portal wraps the value in a second variant.
            let nested = Value::Value(Box::new(Value::U32(1)));
            assert_eq!(reduced_from_value(NAMESPACE, &nested), Some(true));
            // A value of the wrong type for its namespace is not guessed at.
            assert_eq!(reduced_from_value(NAMESPACE, &Value::Bool(true)), None);
            assert_eq!(reduced_from_value(FALLBACK_NAMESPACE, &Value::U32(1)), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_animations_mean_reduced_motion() {
        assert!(reduced_from_enable_animations(false));
        assert!(!reduced_from_enable_animations(true));
    }
}
