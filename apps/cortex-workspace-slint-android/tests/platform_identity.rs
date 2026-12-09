use cortex_workspace_slint_android::platform::{NoticeChannel, Permission, ONGOING_CHANNEL};

const MANIFEST: &str = include_str!("../package/AndroidManifest.xml");
const WEBVIEW_CONFIG: &str =
    include_str!("../../cortex-workspace-android/src-tauri/tauri.conf.json");
const WEBVIEW_NOTICES: &str =
    include_str!("../../cortex-workspace-android/src-tauri/android/NotifyService.kt");
const NATIVE_NOTICES: &str =
    include_str!("../package/kotlin/dev/cortex/workspace/slint/NotifyService.kt");
const CHANNELS: &str = include_str!("../../../crates/workspace-protocol/channels.json");

fn attribute<'a>(xml: &'a str, name: &str) -> &'a str {
    xml.split_once(&format!("{name}=\""))
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
}

#[test]
fn native_package_and_label_do_not_replace_either_webview_channel() {
    let web: serde_json::Value = serde_json::from_str(WEBVIEW_CONFIG).unwrap();
    let channels: serde_json::Value = serde_json::from_str(CHANNELS).unwrap();
    let native_id = attribute(MANIFEST, "package");
    let native_label = attribute(MANIFEST, "android:label");
    assert_eq!(
        native_id,
        format!("{}.native", web["identifier"].as_str().unwrap())
    );
    assert_ne!(native_label, web["productName"].as_str().unwrap());
    for name in ["dev", "release"] {
        assert_ne!(native_id, channels[name]["identifier"].as_str().unwrap());
        assert_ne!(native_label, channels[name]["title"].as_str().unwrap());
    }
}

#[test]
fn native_channel_ids_match_kotlin_and_do_not_overlap_webview() {
    let native = [
        ONGOING_CHANNEL,
        NoticeChannel::Answer.id(),
        NoticeChannel::Done.id(),
        NoticeChannel::Failure.id(),
    ];
    let web: Vec<_> = WEBVIEW_NOTICES
        .lines()
        .filter_map(|line| line.split_once("channel(context, \""))
        .map(|(_, rest)| rest.split_once('"').unwrap().0)
        .collect();
    assert!(!web.is_empty(), "webview channel declaration not found");
    for id in native {
        assert!(!web.contains(&id), "shared notification channel: {id}");
        assert_eq!(native.iter().filter(|&&other| other == id).count(), 1);
        assert!(NATIVE_NOTICES.contains(&format!("= \"{id}\"")));
    }
}

#[test]
fn runtime_permissions_are_declared_without_required_camera_hardware() {
    for permission in [
        Permission::PostNotifications,
        Permission::RecordAudio,
        Permission::Camera,
    ] {
        assert!(MANIFEST.contains(&format!(
            "<uses-permission android:name=\"{}\"",
            permission.android_name()
        )));
    }
    assert!(
        MANIFEST.contains("android:name=\"android.hardware.camera\" android:required=\"false\"")
    );
}
