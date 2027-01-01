fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_edition((1, 19));
    slint_build::compile_with_config("ui/app.slint", config).expect("the interface should compile");

    // The icon of the .exe itself. Without it everything still works, so don't fail the build.
    println!("cargo:rerun-if-changed=ui/app.rc");
    println!("cargo:rerun-if-changed=ui/icon.ico");
    let _ = embed_resource::compile("ui/app.rc", embed_resource::NONE).manifest_optional();
}
