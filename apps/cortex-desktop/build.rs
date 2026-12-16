fn main() {
    println!("cargo:rerun-if-changed=ui");
    // The testing backend's ElementHandle queries need element ids in debug builds.
    let mut config = slint_build::CompilerConfiguration::new();
    if std::env::var("PROFILE").is_ok_and(|p| p != "release") {
        config = config.with_debug_info(true);
    }
    slint_build::compile_with_config("ui/app.slint", config).expect("compile ui/app.slint");
}
