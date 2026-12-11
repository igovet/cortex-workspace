//! Turns off WebKit's runtime feature `PropagateDamagingInformation` for the window, so WebKit repaints the whole
//! surface instead of only the regions it believes changed (see `crate::webkit_env` for why and how to keep the default).
//!
//! The runtime feature API exists since WebKitGTK 2.42, but the `webkit2gtk` crate binds only up to 2.40. The functions
//! are therefore looked up in the running process with `dlsym`; a WebKitGTK without them, or without the feature, keeps
//! damage tracking and logs one line.
//!
//! WebKit hands the page's preferences to the web process when the first load starts, and wry starts that load inside
//! `build()`. The setting is therefore applied from an emission hook on `GtkWidget::parent-set`, which wry triggers by
//! adding the view to the window before it loads the page; `with_webview` applies it again and reads it back.

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CStr};
use std::sync::OnceLock;

use gtk::glib::{self, gobject_ffi, prelude::*, translate::*};
use webkit2gtk::WebViewExt;

use crate::webkit_env::{self, Damage, DAMAGE_FEATURE};

extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}
/// glibc's `RTLD_DEFAULT`: search the global symbols of the process, which already links libwebkit2gtk-4.1.
const RTLD_DEFAULT: *mut c_void = std::ptr::null_mut();

type GetAllFeatures = unsafe extern "C" fn() -> *mut c_void;
type ListLength = unsafe extern "C" fn(*mut c_void) -> usize;
type ListGet = unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void;
type GetIdentifier = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type SetEnabled = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int);
type GetEnabled = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

struct Feature {
    set: SetEnabled,
    enabled: GetEnabled,
    /// A `WebKitFeature*` owned by a feature list that is kept for the life of the process.
    feature: usize,
}

static FEATURE: OnceLock<Feature> = OnceLock::new();

fn symbol(name: &CStr) -> Option<*mut c_void> {
    // SAFETY: dlsym with RTLD_DEFAULT and a NUL-terminated name only reads the loaded symbol tables.
    let found = unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) };
    (!found.is_null()).then_some(found)
}

fn lookup() -> Result<Feature, Damage> {
    let (Some(all), Some(length), Some(get), Some(identifier), Some(set), Some(enabled)) = (
        symbol(c"webkit_settings_get_all_features"),
        symbol(c"webkit_feature_list_get_length"),
        symbol(c"webkit_feature_list_get"),
        symbol(c"webkit_feature_get_identifier"),
        symbol(c"webkit_settings_set_feature_enabled"),
        symbol(c"webkit_settings_get_feature_enabled"),
    ) else {
        return Err(Damage::ApiMissing);
    };
    // SAFETY: the symbols come from WebKitGTK 2.42+, whose C signatures the aliases above restate. The list returned by
    // webkit_settings_get_all_features (transfer full) is never released, so its features stay valid.
    unsafe {
        let all: GetAllFeatures = std::mem::transmute(all);
        let length: ListLength = std::mem::transmute(length);
        let get: ListGet = std::mem::transmute(get);
        let identifier: GetIdentifier = std::mem::transmute(identifier);
        let list = all();
        if list.is_null() {
            return Err(Damage::FeatureMissing);
        }
        let listed = (0..length(list)).map(|index| {
            let feature = get(list, index);
            let id = if feature.is_null() {
                std::ptr::null()
            } else {
                identifier(feature)
            };
            let id = (!id.is_null())
                .then(|| CStr::from_ptr(id).to_str().ok())
                .flatten();
            (id, feature)
        });
        webkit_env::find_feature(listed, DAMAGE_FEATURE)
            .filter(|feature| !feature.is_null())
            .map(|feature| Feature {
                set: std::mem::transmute::<*mut c_void, SetEnabled>(set),
                enabled: std::mem::transmute::<*mut c_void, GetEnabled>(enabled),
                feature: feature as usize,
            })
            .ok_or(Damage::FeatureMissing)
    }
}

/// Decides, before the window is built, whether its damage tracking goes off. Logs once when it was wanted off but the
/// running WebKitGTK cannot do it. `Damage::Disabled` means [`hook`] and [`disable`] will apply it.
pub fn plan() -> Damage {
    if !webkit_env::full_repaint(webkit_env::Repaint::observe()) {
        return Damage::Kept;
    }
    match lookup() {
        Ok(feature) => {
            let _ = FEATURE.set(feature);
            Damage::Disabled
        }
        Err(outcome) => {
            if let Some(line) = outcome.log_line() {
                eprintln!("{line}");
            }
            outcome
        }
    }
}

/// Turns the feature off on `settings` and reads it back. False when [`plan`] did not find it or it stayed on.
pub fn disable(settings: &webkit2gtk::Settings) -> bool {
    let Some(feature) = FEATURE.get() else {
        return false;
    };
    // SAFETY: `settings` is a live WebKitSettings borrowed for this call and the handle a feature of the kept list.
    unsafe {
        (feature.set)(
            settings.as_ptr() as *mut c_void,
            feature.feature as *mut c_void,
            0,
        )
    };
    is_off(settings)
}

/// Whether the feature is off on `settings`, without changing it. False when [`plan`] did not find it.
pub fn is_off(settings: &webkit2gtk::Settings) -> bool {
    let Some(feature) = FEATURE.get() else {
        return false;
    };
    // SAFETY: as in `disable`.
    unsafe {
        (feature.enabled)(
            settings.as_ptr() as *mut c_void,
            feature.feature as *mut c_void,
        ) == 0
    }
}

unsafe extern "C" fn on_parent_set(
    _hint: *mut gobject_ffi::GSignalInvocationHint,
    count: c_uint,
    values: *const gobject_ffi::GValue,
    _data: glib::ffi::gpointer,
) -> glib::ffi::gboolean {
    if count > 0 && !values.is_null() {
        // SAFETY: the first parameter of a GtkWidget signal is the emitting widget.
        let instance = unsafe { gobject_ffi::g_value_get_object(values) };
        if !instance.is_null() {
            let object: glib::Object = unsafe { from_glib_none(instance) };
            if let Some(settings) = object
                .downcast_ref::<webkit2gtk::WebView>()
                .and_then(WebViewExt::settings)
            {
                disable(&settings);
            }
        }
    }
    glib::ffi::GTRUE
}

/// Applies the setting to every WebKit view that is put into a container while the guard lives; dropping it removes the
/// hook. None when nothing is to be applied.
pub struct Hook {
    signal: c_uint,
    id: c_ulong,
}

pub fn hook() -> Option<Hook> {
    FEATURE.get()?;
    // SAFETY: GTK is initialized (called from Tauri's setup on the main thread); the hook has no data to free.
    unsafe {
        let signal = gobject_ffi::g_signal_lookup(
            c"parent-set".as_ptr(),
            gtk::Widget::static_type().into_glib(),
        );
        if signal == 0 {
            return None;
        }
        let id = gobject_ffi::g_signal_add_emission_hook(
            signal,
            0,
            Some(on_parent_set),
            std::ptr::null_mut(),
            None,
        );
        (id != 0).then_some(Hook { signal, id })
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: removes the hook this guard added, on the thread that added it.
        unsafe { gobject_ffi::g_signal_remove_emission_hook(self.signal, self.id) };
    }
}
