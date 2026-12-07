//! Native Slint Android client for Cortex Workspace (spike).
//!
//! On Android the `cdylib` exports `android_main` for the native activity. On every other
//! target the crate builds as a plain library so `cargo build` and `cargo test` work on
//! the Linux host.

#[cfg(unix)]
pub mod app_state;

/// The shared window under the Android shell, created without a backend selection.
pub fn build_window() -> workspace_slint_ui::ConceptEWindow {
    workspace_slint_ui::new_window()
}

/// Whether the system animation setting asks for reduced motion.
///
/// Android has no dedicated reduced-motion flag. The accessibility setting "Remove
/// animations" (and the developer option "Animator duration scale: off") writes
/// `Settings.Global.ANIMATOR_DURATION_SCALE = 0`. Any scale of zero or below, or a
/// non-finite value, means the user wants no animation.
pub fn reduced_motion_from_animator_scale(scale: f32) -> bool {
    !scale.is_finite() || scale <= 0.0
}

/// 64-bit MurmurHash64A over `bytes`, the family libc++ uses for `std::hash` of byte ranges.
///
/// Skia's prebuilt libraries (skia-bindings 0.157, pulled in by the Slint Android backend) were
/// built against a libc++ that declares `std::__ndk1::__hash_memory`, while the newest NDK that is
/// installed here (r28c) ships a libc++ without that symbol. The cdylib then fails to load on the
/// device (`cannot locate symbol "_ZNSt6__ndk113__hash_memoryEPKvm"`). On Android this crate
/// exports the symbol itself, built on this function. The hash only has to be stable within one
/// process, so any good 64-bit byte hash is correct.
pub fn hash_memory_bytes(bytes: &[u8]) -> u64 {
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    const R: u32 = 47;
    let mut hash = 0x9747_b28c_u64 ^ (bytes.len() as u64).wrapping_mul(M);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let mut k = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        hash ^= k;
        hash = hash.wrapping_mul(M);
    }
    let tail = chunks.remainder();
    if !tail.is_empty() {
        for (index, byte) in tail.iter().enumerate() {
            hash ^= u64::from(*byte) << (8 * index);
        }
        hash = hash.wrapping_mul(M);
    }
    hash ^= hash >> R;
    hash = hash.wrapping_mul(M);
    hash ^= hash >> R;
    hash
}

/// Provides `std::__ndk1::__hash_memory(const void*, size_t)` to the prebuilt Skia objects.
///
/// # Safety
/// `ptr` must be valid for reads of `len` bytes (or `len` must be zero), as for the libc++ original.
#[cfg(target_os = "android")]
#[no_mangle]
#[allow(non_snake_case)]
pub unsafe extern "C" fn _ZNSt6__ndk113__hash_memoryEPKvm(ptr: *const u8, len: usize) -> usize {
    let bytes = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(ptr, len) } };
    hash_memory_bytes(bytes) as usize
}

#[cfg(target_os = "android")]
mod android_probe {
    //! JNI helpers that run on the activity thread of `android_main`.

    use android_activity::AndroidApp;
    use jni::objects::{JString, LoaderContext};
    use jni::{JavaVM, bind_java_type};

    bind_java_type! {
        ProbeContentResolver => "android.content.ContentResolver",
    }

    bind_java_type! {
        ProbeContext => "android.content.Context",
        type_map = {
            ProbeContentResolver => "android.content.ContentResolver",
        },
        methods {
            fn get_content_resolver() -> ProbeContentResolver,
            fn get_class_loader() -> JClassLoader,
        },
    }

    bind_java_type! {
        SettingsGlobal => "android.provider.Settings$Global",
        type_map = {
            ProbeContentResolver => "android.content.ContentResolver",
        },
        methods {
            static fn get_float(resolver: ProbeContentResolver, name: JString, default: jfloat) -> jfloat,
        },
    }

    bind_java_type! {
        SpikeProbe => "dev.cortex.workspace.slintspike.SpikeProbe",
        methods {
            static fn describe() -> JString,
        },
    }

    /// `Settings.Global.ANIMATOR_DURATION_SCALE`; the literal avoids a second JNI field read.
    const ANIMATOR_DURATION_SCALE: &str = "animator_duration_scale";

    fn with_context<R>(
        app: &AndroidApp,
        f: impl FnOnce(&mut jni::Env, &ProbeContext) -> Result<R, jni::errors::Error>,
    ) -> Result<R, jni::errors::Error> {
        let jvm = JavaVM::singleton().unwrap_or_else(|_| unsafe {
            // Safety: as documented in android-activity to obtain a jni::JavaVM.
            JavaVM::from_raw(app.vm_as_ptr() as *mut _)
        });
        jvm.attach_current_thread(|env| {
            let activity_ptr = app.activity_as_ptr().cast();
            let activity =
                unsafe { env.as_cast_raw::<jni::refs::Global<ProbeContext>>(&activity_ptr)? };
            f(env, activity.as_ref())
        })
    }

    /// Reads `Settings.Global.ANIMATOR_DURATION_SCALE` (1.0 when the setting is unset).
    pub fn animator_duration_scale(app: &AndroidApp) -> Result<f32, jni::errors::Error> {
        with_context(app, |env, context| {
            let resolver = context.get_content_resolver(env)?;
            let name = JString::new(env, ANIMATOR_DURATION_SCALE)?;
            SettingsGlobal::get_float(env, &resolver, &name, 1.0)
        })
    }

    /// Calls a static method of a Java class shipped in the APK's own `classes.dex`.
    ///
    /// The native thread's `FindClass` only sees the system class loader, so the class is
    /// looked up through the activity's class loader, as the Slint backend does for its helper.
    pub fn java_wrapper_probe(app: &AndroidApp) -> Result<String, jni::errors::Error> {
        with_context(app, |env, context| {
            let loader = context.get_class_loader(env)?;
            let _ = SpikeProbeAPI::get(env, &LoaderContext::Loader(&loader))?;
            let text = SpikeProbe::describe(env)?;
            Ok(text.to_string())
        })
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: android_activity::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("CortexSlintSpike"),
    );
    std::panic::set_hook(Box::new(|info| log::error!("panic: {info}")));
    log::info!("android_main start; crate version {}", env!("CARGO_PKG_VERSION"));

    let reduced = match android_probe::animator_duration_scale(&app) {
        Ok(scale) => {
            let reduced = reduced_motion_from_animator_scale(scale);
            log::info!("animator_duration_scale={scale} reduced_motion={reduced}");
            reduced
        }
        Err(error) => {
            log::warn!("animator_duration_scale unavailable: {error:?}");
            false
        }
    };
    match android_probe::java_wrapper_probe(&app) {
        Ok(text) => log::info!("java wrapper probe: {text}"),
        Err(error) => log::info!("java wrapper probe not available in this APK: {error:?}"),
    }

    use std::sync::Arc;
    use workspace_client_core::{
        bootstrap::{Event, StartupState},
        transport::RemoteConfig,
    };

    let state_dir = app.internal_data_path();
    slint::android::init(app).expect("initialise the Slint Android backend");
    let window = build_window();
    workspace_slint_ui::set_reduced_motion(&window, reduced);
    let activity = Arc::new(());
    let alive = Arc::downgrade(&activity);
    let client = state_dir.and_then(|root| {
        app_state::start(RemoteConfig::new(root.join("workspace")), move |event| {
            let alive = alive.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if alive.upgrade().is_some() {
                    // There are no bound machine, project, or pairing widgets yet.
                    if let Event::State(state) = event {
                        match state {
                            StartupState::Unpaired => log::info!("Workspace is unpaired"),
                            StartupState::PairingSelectionRequired => {
                                log::info!("Workspace needs a paired machine selection")
                            }
                            StartupState::Unavailable => {
                                log::warn!("Workspace client state unavailable")
                            }
                            StartupState::Connection(info) => {
                                log::info!("Workspace connection: {:?}", info.state)
                            }
                        }
                    }
                }
            });
        })
        .ok()
    });
    if client.is_none() {
        log::warn!("Workspace client state unavailable");
    }
    log::info!("window built; entering the Slint event loop");
    let result = slint::ComponentHandle::run(&window);
    drop(activity);
    if client.is_some_and(|client| client.shutdown().is_err()) {
        log::warn!("Workspace client worker stopped unexpectedly");
    }
    result.expect("run the Concept E window");
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_builds_with_the_testing_backend() {
        i_slint_backend_testing::init_no_event_loop();
        let window = super::build_window();
        assert_eq!(workspace_slint_ui::message_count(&window), 0);
    }

    #[test]
    fn hash_memory_is_stable_and_separates_inputs() {
        let data: Vec<u8> = (0..40u8).collect();
        let mut seen = std::collections::HashSet::new();
        for len in 0..=data.len() {
            let first = super::hash_memory_bytes(&data[..len]);
            assert_eq!(first, super::hash_memory_bytes(&data[..len]));
            assert!(seen.insert(first), "hash collision at length {len}");
        }
        assert_ne!(super::hash_memory_bytes(b"abcdefgh"), super::hash_memory_bytes(b"abcdefgi"));
    }

    #[test]
    fn animator_scale_maps_to_reduced_motion() {
        assert!(!super::reduced_motion_from_animator_scale(1.0));
        assert!(!super::reduced_motion_from_animator_scale(0.5));
        assert!(super::reduced_motion_from_animator_scale(0.0));
        assert!(super::reduced_motion_from_animator_scale(-1.0));
        assert!(super::reduced_motion_from_animator_scale(f32::NAN));
    }
}
