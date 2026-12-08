//! System text scale, separate from the backend's physical display scale.
//!
//! On Android the window observes Slint's live Android default font (14 logical px at
//! 100%, set from Configuration.fontScale). On Linux GNOME's GSettings exposes an
//! independent text multiplier; neither Linux display DPI nor the desktop font name
//! is a substitute. Missing or invalid settings leave the 100% kit default alone.

use crate::{ConceptEWindow, Typography};
use slint::ComponentHandle;

/// Apply a verified OS or explicit preview scale. Invalid values leave the current scale intact.
pub fn apply(window: &ConceptEWindow, factor: f32) {
    if factor.is_finite() && factor > 0.0 {
        window.global::<Typography>().set_text_scale(factor);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{apply, ConceptEWindow};
    use libloading::Library;
    use slint::ComponentHandle;
    use std::cell::Cell;
    use std::ffi::{c_char, c_int, c_ulong, c_void};
    use std::ptr::{null, null_mut, NonNull};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};

    const KEY: &std::ffi::CStr = c"text-scaling-factor";

    type Object = *mut c_void;
    type Changed = unsafe extern "C" fn(Object, *const c_char, Object);

    // GIO is already present on GNOME. Load its stable C ABI on demand so the
    // shared crate still builds without GLib development headers or linker files.
    macro_rules! gio {
        ($(fn $name:ident($($arg:ty),*) $(-> $ret:ty)?;)+) => {
            struct Gio {
                _library: Library,
                $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+
            }

            impl Gio {
                fn load() -> Option<Self> {
                    // SAFETY: Load the system GIO SONAME and resolve only the
                    // declared GLib/GObject/GIO functions from it and its dependencies.
                    unsafe {
                        let library = Library::new("libgio-2.0.so.0").ok()?;
                        Some(Self {
                            $($name: *library.get(concat!(stringify!($name), "\0").as_bytes()).ok()?,)+
                            _library: library,
                        })
                    }
                }
            }
        };
    }

    gio! {
        fn g_main_context_new() -> Object;
        fn g_main_context_unref(Object);
        fn g_main_context_push_thread_default(Object);
        fn g_main_context_pop_thread_default(Object);
        fn g_main_context_iteration(Object, c_int) -> c_int;
        fn g_main_context_wakeup(Object);
        fn g_settings_schema_source_get_default() -> Object;
        fn g_settings_schema_source_lookup(Object, *const c_char, c_int) -> Object;
        fn g_settings_schema_unref(Object);
        fn g_settings_schema_get_path(Object) -> *const c_char;
        fn g_settings_schema_has_key(Object, *const c_char) -> c_int;
        fn g_settings_new_full(Object, Object, *const c_char) -> Object;
        fn g_settings_get_double(Object, *const c_char) -> f64;
        fn g_object_unref(Object);
        fn g_signal_connect_data(Object, *const c_char, Changed, Object, Option<unsafe extern "C" fn(Object, Object)>, c_int) -> c_ulong;
        fn g_signal_handler_disconnect(Object, c_ulong);
    }

    static GIO: OnceLock<Option<Gio>> = OnceLock::new();

    struct Context {
        gio: &'static Gio,
        raw: NonNull<c_void>,
        stopped: AtomicBool,
    }

    // SAFETY: GLib main contexts are thread-safe. Only the worker pushes and
    // iterates this private context. The window can wake it from another thread.
    unsafe impl Send for Context {}
    unsafe impl Sync for Context {}

    impl Drop for Context {
        fn drop(&mut self) {
            // SAFETY: This is the last owner of the context's reference.
            unsafe { (self.gio.g_main_context_unref)(self.raw.as_ptr()) };
        }
    }

    pub(crate) struct Watch(Arc<Context>);

    impl Drop for Watch {
        fn drop(&mut self) {
            self.0.stopped.store(true, Ordering::Release);
            // SAFETY: The Arc keeps the context alive during the wakeup.
            unsafe { (self.0.gio.g_main_context_wakeup)(self.0.raw.as_ptr()) };
        }
    }

    unsafe extern "C" fn mark_changed(_settings: Object, _key: *const c_char, data: Object) {
        // SAFETY: The handler is disconnected before the Cell leaves scope,
        // and GSettings dispatches on the context that created it.
        unsafe { &*data.cast::<Cell<bool>>() }.set(true);
    }

    // A snapshot can become stale as it is read. Dispatch notifications already
    // queued for this context before publishing it; if invalidated, read again.
    fn latest_after_dispatch(
        changed: &Cell<bool>,
        read: impl Fn() -> f32,
        dispatch: impl Fn(),
    ) -> Option<f32> {
        loop {
            changed.set(false);
            let factor = read();
            dispatch();
            if !changed.get() {
                return (factor.is_finite() && factor > 0.0).then_some(factor);
            }
        }
    }

    impl Context {
        fn follow(&self, publish: impl FnMut(f32) -> bool) {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            let gio = self.gio;
            let context = self.raw.as_ptr();
            // SAFETY: This worker exclusively drives the private context. Push
            // and pop are paired on this thread, even when the schema is missing.
            unsafe {
                (gio.g_main_context_push_thread_default)(context);
                self.follow_in_context(publish);
                (gio.g_main_context_pop_thread_default)(context);
            }
        }

        fn follow_in_context(&self, mut publish: impl FnMut(f32) -> bool) {
            let gio = self.gio;
            let context = self.raw.as_ptr();
            // SAFETY: Hold the schema until GSettings takes its own reference.
            // Look it up before constructing GSettings: absent/relocatable
            // schemas are not valid for this fixed-path constructor.
            unsafe {
                let source = (gio.g_settings_schema_source_get_default)();
                if source.is_null() {
                    return;
                }
                let schema = (gio.g_settings_schema_source_lookup)(
                    source,
                    c"org.gnome.desktop.interface".as_ptr(),
                    1,
                );
                if schema.is_null() {
                    return;
                }
                let settings = if !(gio.g_settings_schema_get_path)(schema).is_null()
                    && (gio.g_settings_schema_has_key)(schema, KEY.as_ptr()) != 0
                {
                    (gio.g_settings_new_full)(schema, null_mut(), null())
                } else {
                    null_mut()
                };
                (gio.g_settings_schema_unref)(schema);
                if settings.is_null() {
                    return;
                }

                // Keep one GSettings object for the subscription and all reads.
                // GSettings requires a connected handler before the first read.
                let changed = Cell::new(true);
                let handler = (gio.g_signal_connect_data)(
                    settings,
                    c"changed::text-scaling-factor".as_ptr(),
                    mark_changed,
                    std::ptr::from_ref(&changed).cast_mut().cast(),
                    None,
                    0,
                );
                while !self.stopped.load(Ordering::Acquire) {
                    if changed.get() {
                        let factor = latest_after_dispatch(
                            &changed,
                            || (gio.g_settings_get_double)(settings, KEY.as_ptr()) as f32,
                            || {
                                while !self.stopped.load(Ordering::Acquire)
                                    && (gio.g_main_context_iteration)(context, 0) != 0
                                {
                                }
                            },
                        );
                        if self.stopped.load(Ordering::Acquire)
                            || factor.is_some_and(|factor| !publish(factor))
                        {
                            break;
                        }
                    } else {
                        (gio.g_main_context_iteration)(context, 1);
                    }
                }
                (gio.g_signal_handler_disconnect)(settings, handler);
                (gio.g_object_unref)(settings);
            }
        }
    }

    pub(crate) fn apply_and_watch(window: &ConceptEWindow) -> Option<Watch> {
        if !std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
            desktop
                .split(':')
                .any(|name| name.eq_ignore_ascii_case("gnome"))
        }) {
            return None;
        }
        let gio = GIO.get_or_init(Gio::load).as_ref()?;
        // SAFETY: The returned context reference is owned by Context.
        let raw = NonNull::new(unsafe { (gio.g_main_context_new)() })?;
        let context = Arc::new(Context {
            gio,
            raw,
            stopped: AtomicBool::new(false),
        });
        let worker_context = Arc::clone(&context);
        let weak = window.as_weak();
        std::thread::Builder::new()
            .name("workspace-text-scale".into())
            .spawn(move || {
                worker_context.follow(|factor| {
                    weak.upgrade_in_event_loop(move |window| apply(&window, factor))
                        .is_ok()
                });
            })
            .ok()?;
        Some(Watch(context))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn startup_change_invalidates_the_initial_snapshot() {
            let changed = Cell::new(true);
            let setting = Cell::new(1.0);
            let snapshot = latest_after_dispatch(
                &changed,
                || setting.get(),
                || {
                    // A change arrives after the read, before publication.
                    if setting.replace(1.5) == 1.0 {
                        changed.set(true);
                    }
                },
            );
            assert_eq!(snapshot, Some(1.5));
        }

        #[test]
        fn reads_initial_and_later_values_but_ignores_invalid_factors() {
            let changed = Cell::new(true);
            let setting = Cell::new(1.25);
            let snapshot = || latest_after_dispatch(&changed, || setting.get(), || {});
            assert_eq!(snapshot(), Some(1.25));
            changed.set(true);
            setting.set(1.5);
            assert_eq!(snapshot(), Some(1.5));
            for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
                changed.set(true);
                setting.set(invalid);
                assert_eq!(snapshot(), None);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::apply_and_watch;
