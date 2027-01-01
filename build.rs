use std::path::PathBuf;

fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_edition((1, 19));
    slint_build::compile_with_config("ui/app.slint", config).expect("the interface should compile");

    // The icon of the .exe itself, and its name for Task Manager. Without them everything still
    // works, so don't fail the build.
    println!("cargo:rerun-if-changed=ui/app.rc");
    println!("cargo:rerun-if-changed=ui/icon.ico");
    let icon = embed_resource::compile("ui/app.rc", embed_resource::NONE).manifest_optional();
    let name = name_file();
    let name = embed_resource::compile(&name, embed_resource::NONE).manifest_optional();
    for (what, result) in [("icon", icon), ("name", name)] {
        if let Err(error) = result {
            println!("cargo:warning=The program has no {what}: {error}");
        }
    }
}

/// Writes down the program's name and version the way Windows wants them.
fn name_file() -> PathBuf {
    let part = |part: &str| std::env::var(format!("CARGO_PKG_VERSION_{part}")).unwrap();
    let version = [part("MAJOR"), part("MINOR"), part("PATCH")].join(",");
    let text = format!(
        r#"1 VERSIONINFO
FILEVERSION {version},0
PRODUCTVERSION {version},0
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "Rustify"
            VALUE "ProductName", "Rustify"
            VALUE "LegalCopyright", "TheJinn2614, MIT license"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );
    let file = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("name.rc");
    std::fs::write(&file, text).expect("the build folder should be writable");
    file
}
