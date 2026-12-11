fn main() {
    println!("cargo:rerun-if-changed=src/phone.slint");
    let debug = std::env::var("PROFILE").is_ok_and(|profile| profile != "release");
    slint_build::compile_with_config(
        "src/phone.slint",
        slint_build::CompilerConfiguration::new().with_debug_info(debug),
    )
    .expect("compile the Android phone window");
}
