//! WebKitGTK's DMA-BUF renderer can flash the window black on the NVIDIA driver under Wayland while typing. Turning it
//! off (`WEBKIT_DISABLE_DMABUF_RENDERER=1`) removes the flash but moves all painting to the CPU, which made the pointer
//! and every animation lag. The owner chose GPU painting (2026-12-10): the workaround is no longer applied by default.
//! `CORTEX_WEBKIT_NO_DMABUF=1` still applies it on that pairing, and an explicit setting of the WebKit variable is
//! always left as it is.
//!
//! With GPU painting, WebKitGTK sometimes misses the damage of a node whose content changed, so the old tile stays on
//! screen (text blank until selected). The window therefore turns off WebKit's runtime feature
//! `PropagateDamagingInformation`, so WebKit repaints the whole surface instead of only the damaged regions
//! (`crate::webkit_damage` applies it). `CORTEX_WEBKIT_DAMAGE_TRACKING=1` keeps WebKit's default.

pub const DMABUF_VARIABLE: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
pub const OPT_IN_VARIABLE: &str = "CORTEX_WEBKIT_NO_DMABUF";
pub const DAMAGE_TRACKING_VARIABLE: &str = "CORTEX_WEBKIT_DAMAGE_TRACKING";
/// The WebKit runtime feature identifier, listed by `webkit_settings_get_all_features` (WebKitGTK 2.42 or later).
pub const DAMAGE_FEATURE: &str = "PropagateDamagingInformation";
const NVIDIA_DRIVER: &str = "/proc/driver/nvidia/version";

/// What decides the workaround, read from the environment and the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    pub variable_set: bool,
    pub opted_in: bool,
    pub wayland: bool,
    pub x11_backend: bool,
    pub nvidia: bool,
}

impl Host {
    pub fn observe() -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        Host {
            variable_set: std::env::var_os(DMABUF_VARIABLE).is_some(),
            opted_in: var(OPT_IN_VARIABLE).is_some_and(|value| value == "1"),
            wayland: var("WAYLAND_DISPLAY").is_some()
                || var("XDG_SESSION_TYPE").is_some_and(|value| value == "wayland"),
            x11_backend: var("GDK_BACKEND").is_some_and(|value| value == "x11"),
            nvidia: std::path::Path::new(NVIDIA_DRIVER).exists(),
        }
    }
}

/// Whether the window should use WebKit's older, CPU-painted display path instead of DMA-BUF: only when asked for.
pub fn disable_dmabuf(host: Host) -> bool {
    host.opted_in && !host.variable_set && host.wayland && !host.x11_backend && host.nvidia
}

/// What decides the full-surface repaint, read from the environment after [`apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repaint {
    /// `CORTEX_WEBKIT_DAMAGE_TRACKING=1`: keep WebKit's damage tracking.
    pub keep_damage_tracking: bool,
    /// WebKit paints on the CPU (`WEBKIT_DISABLE_DMABUF_RENDERER` set to anything but `0`). The missed damage was seen
    /// only with GPU painting, and a full repaint on the CPU would bring back the pointer lag the owner rejected.
    pub cpu_painting: bool,
}

impl Repaint {
    pub fn observe() -> Self {
        Repaint {
            keep_damage_tracking: std::env::var_os(DAMAGE_TRACKING_VARIABLE)
                .is_some_and(|value| value == "1"),
            cpu_painting: std::env::var_os(DMABUF_VARIABLE)
                .is_some_and(|value| !value.is_empty() && value != "0"),
        }
    }
}

/// Whether the window turns damage tracking off and repaints the whole surface.
pub fn full_repaint(repaint: Repaint) -> bool {
    !repaint.keep_damage_tracking && !repaint.cpu_painting
}

/// Finds the feature with `identifier` among `(identifier, feature)` pairs as WebKit lists them.
pub fn find_feature<'a, T>(
    features: impl IntoIterator<Item = (Option<&'a str>, T)>,
    identifier: &str,
) -> Option<T> {
    features
        .into_iter()
        .find_map(|(id, feature)| (id == Some(identifier)).then_some(feature))
}

/// What happened to the window's damage tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// The feature is off: WebKit repaints the whole surface.
    Disabled,
    /// `CORTEX_WEBKIT_DAMAGE_TRACKING=1` or the CPU path: WebKit's default is kept.
    Kept,
    /// The running WebKitGTK has no runtime feature API (older than 2.42).
    ApiMissing,
    /// The running WebKitGTK does not list `PropagateDamagingInformation`.
    FeatureMissing,
}

impl Damage {
    /// The one stderr line for an outcome that leaves damage tracking on although it was wanted off.
    pub fn log_line(self) -> Option<&'static str> {
        match self {
            Damage::Disabled | Damage::Kept => None,
            Damage::ApiMissing => Some("cortex-workspace-desktop: webkit_feature_api_missing"),
            Damage::FeatureMissing => {
                Some("cortex-workspace-desktop: webkit_damage_feature_missing")
            }
        }
    }
}

/// Applies the choice. Called first in `run`, before any thread or GTK exists.
pub fn apply() {
    if disable_dmabuf(Host::observe()) {
        std::env::set_var(DMABUF_VARIABLE, "1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NVIDIA_WAYLAND: Host = Host {
        variable_set: false,
        opted_in: false,
        wayland: true,
        x11_backend: false,
        nvidia: true,
    };

    #[test]
    fn gpu_painting_is_the_default_even_on_nvidia_under_wayland() {
        assert!(!disable_dmabuf(NVIDIA_WAYLAND));
    }

    #[test]
    fn the_cpu_path_applies_only_when_asked_for_on_that_pairing() {
        let asked = Host {
            opted_in: true,
            ..NVIDIA_WAYLAND
        };
        assert!(disable_dmabuf(asked));
        assert!(!disable_dmabuf(Host {
            nvidia: false,
            ..asked
        }));
        assert!(!disable_dmabuf(Host {
            wayland: false,
            ..asked
        }));
        assert!(!disable_dmabuf(Host {
            x11_backend: true,
            ..asked
        }));
        assert!(!disable_dmabuf(Host {
            variable_set: true,
            ..asked
        }));
    }

    #[test]
    fn full_repaint_is_the_default_and_both_escapes_keep_damage_tracking() {
        let default = Repaint {
            keep_damage_tracking: false,
            cpu_painting: false,
        };
        assert!(full_repaint(default));
        assert!(!full_repaint(Repaint {
            keep_damage_tracking: true,
            ..default
        }));
        assert!(!full_repaint(Repaint {
            cpu_painting: true,
            ..default
        }));
    }

    #[test]
    fn the_feature_is_found_only_by_its_exact_identifier() {
        let listed = [
            (Some("AcceleratedCompositing"), 1),
            (None, 2),
            (Some(DAMAGE_FEATURE), 3),
        ];
        assert_eq!(find_feature(listed, DAMAGE_FEATURE), Some(3));
        assert_eq!(find_feature(listed, "propagatedamaginginformation"), None);
        assert_eq!(
            find_feature([(Some("AcceleratedCompositing"), 1)], DAMAGE_FEATURE),
            None
        );
        assert_eq!(
            find_feature(Vec::<(Option<&str>, u8)>::new(), DAMAGE_FEATURE),
            None
        );
    }

    #[test]
    fn only_a_missing_api_or_feature_is_logged() {
        assert_eq!(Damage::Disabled.log_line(), None);
        assert_eq!(Damage::Kept.log_line(), None);
        assert!(Damage::ApiMissing.log_line().is_some());
        assert!(Damage::FeatureMissing.log_line().is_some());
    }
}
