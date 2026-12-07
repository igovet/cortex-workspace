//! Desktop reduced-motion detection.
//!
//! Slint 1.19 already honours a reduced-motion request for every `animate` block, but its winit
//! backend only learns the preference on Windows and its Android backend reads the animator
//! scale itself. On Linux nothing sets it, so the Workspace reads the preference from the
//! settings portal and feeds it to the shared `Theme.reduced-motion` property that every
//! Concept E animation uses for its duration. Two portal keys are read and combined (reduced
//! when either asks for it): `org.freedesktop.appearance` / `reduced-motion` (`u32`, 1 =
//! reduced) and, for portals that predate it, GNOME's `org.gnome.desktop.interface` /
//! `enable-animations` (`false` = reduced).

/// `enable-animations` is the GNOME switch for animations: `false` means the user wants less
/// motion.
pub fn reduced_from_enable_animations(enabled: bool) -> bool {
    !enabled
}

#[cfg(feature = "portal")]
pub use portal::{apply_and_watch, read_portal, FALLBACK_KEY, FALLBACK_NAMESPACE, KEY, NAMESPACE};

#[cfg(feature = "portal")]
mod portal {
    use super::reduced_from_enable_animations;
    use crate::{set_reduced_motion, ConceptEWindow};
    use slint::ComponentHandle;
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedValue, Value};
    use zbus::Error;

    /// The freedesktop appearance namespace.
    pub const NAMESPACE: &str = "org.freedesktop.appearance";
    pub const KEY: &str = "reduced-motion";
    /// GNOME's own switch, for portals without the appearance key.
    pub const FALLBACK_NAMESPACE: &str = "org.gnome.desktop.interface";
    pub const FALLBACK_KEY: &str = "enable-animations";
    const SERVICE: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const INTERFACE: &str = "org.freedesktop.portal.Settings";

    /// The portal wraps values in a variant (version 1 of the interface wrapped them twice).
    pub(super) fn reduced_from_value(namespace: &str, value: &Value<'_>) -> Option<bool> {
        match value {
            Value::Value(inner) => reduced_from_value(namespace, inner),
            // org.freedesktop.appearance reduced-motion: 0 no preference, 1 reduce motion.
            Value::U32(preference) if namespace == NAMESPACE => Some(*preference == 1),
            Value::Bool(enabled) if namespace == FALLBACK_NAMESPACE => {
                Some(reduced_from_enable_animations(*enabled))
            }
            _ => None,
        }
    }

    fn proxy(connection: &Connection) -> zbus::Result<Proxy<'_>> {
        Proxy::new(connection, SERVICE, PATH, INTERFACE)
    }

    /// Reads both keys; motion is reduced when either one asks for it. A key the portal does not
    /// know (`NotFound`) is skipped; `Ok(None)` means no key gave a usable answer.
    fn read_with(proxy: &Proxy<'_>) -> zbus::Result<Option<bool>> {
        let mut answer: Option<bool> = None;
        for (namespace, key) in [(NAMESPACE, KEY), (FALLBACK_NAMESPACE, FALLBACK_KEY)] {
            match proxy.call::<_, _, OwnedValue>("Read", &(namespace, key)) {
                Ok(value) => {
                    if let Some(reduced) = reduced_from_value(namespace, &value) {
                        answer = Some(answer.unwrap_or(false) || reduced);
                    }
                }
                Err(Error::MethodError(..)) => {}
                Err(other) => return Err(other),
            }
        }
        Ok(answer)
    }

    /// Reads the preference once from the session bus.
    pub fn read_portal() -> zbus::Result<Option<bool>> {
        let connection = Connection::session()?;
        let proxy = proxy(&connection)?;
        let answer = read_with(&proxy);
        answer
    }

    /// Applies the current preference to the window's `Theme` and keeps following the portal's
    /// `SettingChanged` signal from a background thread. When the portal is absent the theme
    /// keeps animating as designed.
    pub fn apply_and_watch(window: &ConceptEWindow) {
        if let Ok(Some(reduced)) = read_portal() {
            set_reduced_motion(window, reduced);
        }
        let weak = window.as_weak();
        std::thread::spawn(move || {
            let Ok(connection) = Connection::session() else { return };
            let Ok(proxy) = proxy(&connection) else { return };
            let Ok(signals) = proxy.receive_signal("SettingChanged") else { return };
            for message in signals {
                let Ok((namespace, key, _value)) =
                    message.body().deserialize::<(String, String, OwnedValue)>()
                else {
                    continue;
                };
                if (namespace.as_str(), key.as_str()) != (NAMESPACE, KEY)
                    && (namespace.as_str(), key.as_str()) != (FALLBACK_NAMESPACE, FALLBACK_KEY)
                {
                    continue;
                }
                // Re-read both keys so the two sources stay combined.
                let Ok(Some(reduced)) = read_with(&proxy) else { continue };
                let weak = weak.clone();
                // Slint properties belong to the UI thread.
                if slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak.upgrade() {
                        set_reduced_motion(&window, reduced);
                    }
                })
                .is_err()
                {
                    return;
                }
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn portal_values_map_to_reduced_motion() {
            // org.freedesktop.appearance reduced-motion: 0 none, 1 reduce.
            assert_eq!(reduced_from_value(NAMESPACE, &Value::U32(0)), Some(false));
            assert_eq!(reduced_from_value(NAMESPACE, &Value::U32(1)), Some(true));
            // GNOME fallback: enable-animations=false means reduced motion.
            assert_eq!(reduced_from_value(FALLBACK_NAMESPACE, &Value::Bool(true)), Some(false));
            assert_eq!(reduced_from_value(FALLBACK_NAMESPACE, &Value::Bool(false)), Some(true));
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
