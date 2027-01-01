fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_edition((1, 19));
    slint_build::compile_with_config("ui/app.slint", config).expect("the interface should compile");

    // The icon and name of the .exe itself. Without them everything still works, so don't fail the
    // build.
    println!("cargo:rerun-if-changed=ui/app.rc");
    println!("cargo:rerun-if-changed=ui/icon.ico");
    let version = ["MAJOR", "MINOR", "PATCH"].map(|part| {
        let value = std::env::var(format!("CARGO_PKG_VERSION_{part}"));
        format!("{part}={}", value.expect("Cargo sets this"))
    });
    let _ = embed_resource::compile("ui/app.rc", version).manifest_optional();
}
