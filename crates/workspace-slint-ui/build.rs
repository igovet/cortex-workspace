use slint_build::CompilerConfiguration;

fn main() {
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-env-changed=SLINT_EMIT_DEBUG_INFO");
    // The testing backend's ElementHandle queries need element ids and type names, which
    // the generated code carries only with debug info. Release builds omit it unless
    // SLINT_EMIT_DEBUG_INFO=1 asks for it.
    let debug_profile = std::env::var("PROFILE").is_ok_and(|profile| profile != "release");
    let mut config = CompilerConfiguration::new();
    if debug_profile {
        config = config.with_debug_info(true);
        // The same switch for `slint!` macros in this package's tests and examples: the macro
        // reads the variable from the rustc environment, which this line sets for every target.
        println!("cargo:rustc-env=SLINT_EMIT_DEBUG_INFO=1");
    }
    // Compile the window and the kit through one root so all share the same globals.
    slint_build::compile_with_config("ui/workspace.slint", config)
        .expect("compile the Concept E Slint UI");
}
