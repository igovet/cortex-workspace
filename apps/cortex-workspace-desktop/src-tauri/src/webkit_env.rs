//! WebKitGTK's DMA-BUF renderer can flash the window black on the NVIDIA driver under Wayland while typing. Turning it
//! off (`WEBKIT_DISABLE_DMABUF_RENDERER=1`) removes the flash but moves all painting to the CPU, which made the pointer
//! and every animation lag. The owner chose GPU painting (2026-12-10): the workaround is no longer applied by default.
//! `CORTEX_WEBKIT_NO_DMABUF=1` still applies it on that pairing, and an explicit setting of the WebKit variable is
//! always left as it is.

pub const DMABUF_VARIABLE: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
pub const OPT_IN_VARIABLE: &str = "CORTEX_WEBKIT_NO_DMABUF";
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

/// Applies the choice. Called first in `run`, before any thread or GTK exists.
pub fn apply() {
    if disable_dmabuf(Host::observe()) {
        std::env::set_var(DMABUF_VARIABLE, "1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NVIDIA_WAYLAND: Host =
        Host { variable_set: false, opted_in: false, wayland: true, x11_backend: false, nvidia: true };

    #[test]
    fn gpu_painting_is_the_default_even_on_nvidia_under_wayland() {
        assert!(!disable_dmabuf(NVIDIA_WAYLAND));
    }

    #[test]
    fn the_cpu_path_applies_only_when_asked_for_on_that_pairing() {
        let asked = Host { opted_in: true, ..NVIDIA_WAYLAND };
        assert!(disable_dmabuf(asked));
        assert!(!disable_dmabuf(Host { nvidia: false, ..asked }));
        assert!(!disable_dmabuf(Host { wayland: false, ..asked }));
        assert!(!disable_dmabuf(Host { x11_backend: true, ..asked }));
        assert!(!disable_dmabuf(Host { variable_set: true, ..asked }));
    }
}
