use super::{speech::SpeechState, NoticeChannel, Permission, SpeechError, SpeechResult};
use android_activity::AndroidApp;
use jni::errors::Result;
use jni::objects::{JClass, JString, LoaderContext};
use jni::{bind_java_type, jni_str, Env, EnvUnowned, JavaVM, NativeMethod};
use std::sync::{mpsc::Receiver, Mutex};

bind_java_type! {
    Activity => "android.app.Activity",
    methods {
        fn get_class_loader() -> JClassLoader,
        fn check_self_permission(name: JString) -> jint,
    },
}

bind_java_type! {
    NotifyService => "dev.cortex.workspace.slint.NotifyService",
    type_map = { Activity => "android.app.Activity" },
    methods {
        static fn start(activity: Activity),
        static fn stop(activity: Activity),
        static fn allowed(activity: Activity) -> jboolean,
        static fn show(activity: Activity, channel: JString, tag: JString, title: JString, body: JString) -> jboolean,
        static fn withdraw(activity: Activity, tag: JString),
    },
}

bind_java_type! {
    SpeechBridge => "dev.cortex.workspace.slint.SpeechBridge",
    type_map = { Activity => "android.app.Activity" },
    methods {
        static fn sdk_int() -> jint,
        static fn start(activity: Activity, id: jlong),
        static fn stop(activity: Activity, id: jlong),
        static fn request_permission(activity: Activity, name: JString),
    },
}

static SPEECH: Mutex<SpeechState> = Mutex::new(SpeechState::new());

fn with_activity<R>(
    app: &AndroidApp,
    f: impl FnOnce(&mut Env, &Activity) -> Result<R>,
) -> Result<R> {
    let jvm = JavaVM::singleton().unwrap_or_else(|_| unsafe {
        // android-activity owns the process VM and keeps it alive.
        JavaVM::from_raw(app.vm_as_ptr() as *mut _)
    });
    jvm.attach_current_thread(|env| {
        let ptr = app.activity_as_ptr().cast();
        // android-activity exposes a borrowed global reference owned by this AndroidApp.
        let activity = unsafe { env.as_cast_raw::<jni::refs::Global<Activity>>(&ptr)? };
        let result = f(env, activity.as_ref());
        // Consume an exception before returning a failed platform operation to Rust.
        if env.exception_check() {
            env.exception_clear();
        }
        result
    })
}

fn load_notify(env: &mut Env, activity: &Activity) -> Result<()> {
    let loader = activity.get_class_loader(env)?;
    NotifyServiceAPI::get(env, &LoaderContext::Loader(&loader))?;
    Ok(())
}

fn load_speech(env: &mut Env, activity: &Activity) -> Result<()> {
    let loader = activity.get_class_loader(env)?;
    SpeechBridgeAPI::get(env, &LoaderContext::Loader(&loader))?;
    Ok(())
}

fn sdk_int(env: &mut Env, activity: &Activity) -> Result<i32> {
    load_speech(env, activity)?;
    SpeechBridge::sdk_int(env)
}

/// Read the current grant. For notifications, use [notifications_allowed] as well to
/// detect a user-disabled app notification setting.
pub fn permission_granted(app: &AndroidApp, permission: Permission) -> Result<bool> {
    with_activity(app, |env, activity| {
        if !permission.needs_runtime_grant(sdk_int(env, activity)?) {
            return Ok(true);
        }
        let name = JString::new(env, permission.android_name())?;
        Ok(activity.check_self_permission(env, &name)? == 0)
    })
}

/// Queue one system permission request from a visible activity. Re-read the grant
/// after the prompt closes; success here means queued, not granted.
pub fn request_permission(app: &AndroidApp, permission: Permission) -> Result<()> {
    with_activity(app, |env, activity| {
        if permission.needs_runtime_grant(sdk_int(env, activity)?) {
            let name = JString::new(env, permission.android_name())?;
            SpeechBridge::request_permission(env, activity, &name)?;
        }
        Ok(())
    })
}

/// Start the quiet foreground service from a visible activity. Request the notification
/// permission separately so the owner can decide before enabling notifications.
pub fn start_notifications(app: &AndroidApp) -> Result<()> {
    with_activity(app, |env, activity| {
        load_notify(env, activity)?;
        NotifyService::start(env, activity)
    })
}

pub fn stop_notifications(app: &AndroidApp) -> Result<()> {
    with_activity(app, |env, activity| {
        load_notify(env, activity)?;
        NotifyService::stop(env, activity)
    })
}

pub fn notifications_allowed(app: &AndroidApp) -> Result<bool> {
    with_activity(app, |env, activity| {
        load_notify(env, activity)?;
        NotifyService::allowed(env, activity)
    })
}

/// Post or replace a local owner-moment notification. An empty tag or disabled
/// notifications returns false. The activity restores the app, not an arbitrary URL.
pub fn post_notification(
    app: &AndroidApp,
    channel: NoticeChannel,
    tag: &str,
    title: &str,
    body: &str,
) -> Result<bool> {
    if tag.is_empty() {
        return Ok(false);
    }
    with_activity(app, |env, activity| {
        load_notify(env, activity)?;
        let channel = JString::new(env, channel.id())?;
        let tag = JString::new(env, tag)?;
        let title = JString::new(env, title.chars().take(120).collect::<String>())?;
        let body = JString::new(env, body.chars().take(400).collect::<String>())?;
        NotifyService::show(env, activity, &channel, &tag, &title, &body)
    })
}

pub fn withdraw_notification(app: &AndroidApp, tag: &str) -> Result<()> {
    with_activity(app, |env, activity| {
        load_notify(env, activity)?;
        let tag = JString::new(env, tag)?;
        NotifyService::withdraw(env, activity, &tag)
    })
}

fn finish_speech(id: i64, text: Option<String>) {
    if let Ok(mut state) = SPEECH.lock() {
        state.finish(id, text);
    }
}

extern "system" fn deliver<'local>(
    mut unowned: EnvUnowned<'local>,
    _class: JClass<'local>,
    id: i64,
    text: JString<'local>,
) {
    unowned
        .with_env(|env| {
            let text = text.try_to_string(env).ok();
            finish_speech(id, text);
            Ok::<_, jni::errors::Error>(())
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
}

/// Open the system's recognizer, which records on its own behalf; the app does not
/// need RECORD_AUDIO for this route. Read the one-shot result off the UI thread;
/// backing out or no recognition yields empty text.
pub fn start_speech(app: &AndroidApp) -> std::result::Result<Receiver<SpeechResult>, SpeechError> {
    let (id, result) = SPEECH
        .lock()
        .map_err(|_| SpeechError::Unavailable)?
        .begin()?;
    let start = with_activity(app, |env, activity| {
        load_speech(env, activity)?;
        let loader = activity.get_class_loader(env)?;
        let name = JString::new(env, "dev.cortex.workspace.slint.SpeechBridge")?;
        let class = loader.load_class(env, &name)?;
        // NativeActivity dlopens the library; register this JVM callback explicitly.
        // Kotlin's companion exposes a static native method with this exact descriptor.
        unsafe {
            env.register_native_methods(
                &class,
                &[NativeMethod::from_raw_parts(
                    jni_str!("deliver"),
                    jni_str!("(JLjava/lang/String;)V"),
                    deliver as *mut _,
                )],
            )?;
        }
        SpeechBridge::start(env, activity, id)
    });
    if start.is_err() {
        finish_speech(id, None);
        return Err(SpeechError::Unavailable);
    }
    Ok(result)
}

/// Close the active recognizer and deliver empty text. Safe to call when idle.
pub fn stop_speech(app: &AndroidApp) -> Result<()> {
    let id = SPEECH.lock().ok().and_then(|state| state.active());
    if let Some(id) = id {
        let stop = with_activity(app, |env, activity| {
            load_speech(env, activity)?;
            SpeechBridge::stop(env, activity, id)
        });
        if stop.is_err() {
            finish_speech(id, None);
        }
        stop?;
    }
    Ok(())
}
