//! WebKitGTK's DMA-BUF renderer flashes the whole window black on the NVIDIA driver under Wayland (observed while typing:
//! every keystroke repaints). Its older display path keeps GPU compositing and does not flash. The choice is made before
//! GTK or WebKit start, only for that pairing, and an explicit setting of the variable is always left as it is.

pub const DMABUF_VARIABLE: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
const NVIDIA_DRIVER: &str = "/proc/driver/nvidia/version";

/// What decides the workaround, read from the environment and the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    pub variable_set: bool,
    pub wayland: bool,
    pub x11_backend: bool,
    pub nvidia: bool,
}

impl Host {
    pub fn observe() -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        Host {
            variable_set: std::env::var_os(DMABUF_VARIABLE).is_some(),
            wayland: var("WAYLAND_DISPLAY").is_some()
                || var("XDG_SESSION_TYPE").is_some_and(|value| value == "wayland"),
            x11_backend: var("GDK_BACKEND").is_some_and(|value| value == "x11"),
            nvidia: std::path::Path::new(NVIDIA_DRIVER).exists(),
        }
    }
}

/// Whether the window should use WebKit's older display path instead of DMA-BUF.
pub fn disable_dmabuf(host: Host) -> bool {
    !host.variable_set && host.wayland && !host.x11_backend && host.nvidia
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

    const NVIDIA_WAYLAND: Host = Host { variable_set: false, wayland: true, x11_backend: false, nvidia: true };

    #[test]
    fn nvidia_under_wayland_uses_the_older_display_path() {
        assert!(disable_dmabuf(NVIDIA_WAYLAND));
    }

    #[test]
    fn other_hosts_and_explicit_settings_are_left_alone() {
        assert!(!disable_dmabuf(Host { nvidia: false, ..NVIDIA_WAYLAND }));
        assert!(!disable_dmabuf(Host { wayland: false, ..NVIDIA_WAYLAND }));
        assert!(!disable_dmabuf(Host { x11_backend: true, ..NVIDIA_WAYLAND }));
        assert!(!disable_dmabuf(Host { variable_set: true, ..NVIDIA_WAYLAND }));
    }
}
