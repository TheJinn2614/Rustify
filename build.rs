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
    if let Err(error) = icon {
        println!("cargo:warning=The program has no icon: {error}");
    }
    // Microsoft's linker takes resources as they are. Going through its resource compiler lost
    // the name on GitHub's machines.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let out = std::env::var("OUT_DIR").expect("Cargo sets this");
        let file = PathBuf::from(out).join("name.res");
        std::fs::write(&file, name()).expect("the build folder should be writable");
        println!("cargo:rustc-link-arg-bins={}", file.display());
    }
}

/// The program's name and version as a resource file.
fn name() -> Vec<u8> {
    let part = |part: &str| -> u32 {
        let value = std::env::var(format!("CARGO_PKG_VERSION_{part}"));
        value.ok().and_then(|v| v.parse().ok()).unwrap_or(0)
    };
    let (major, minor, patch) = (part("MAJOR"), part("MINOR"), part("PATCH"));
    let version = [major << 16 | minor, patch << 16];

    // VS_FIXEDFILEINFO: signature, its version, the file's and the product's version, flags,
    // the system (Windows), the kind (a program), and no date.
    let mut fixed = vec![0xfeef_04bd, 0x0001_0000];
    fixed.extend([version, version].concat());
    fixed.extend([0, 0, 0x0004_0004, 1, 0, 0, 0]);
    let fixed: Vec<u8> = fixed.into_iter().flat_map(u32::to_le_bytes).collect();

    let text = |key: &str, value: &str| {
        let value: Vec<u8> = wide(value);
        block(key, 1, value.len() / 2, &value, &[])
    };
    let full = format!("{major}.{minor}.{patch}");
    let strings = [
        text("FileDescription", "Rustify"),
        text("ProductName", "Rustify"),
        text("ProductVersion", &full),
        text("LegalCopyright", "TheJinn2614, MIT license"),
    ];
    // American English in Unicode.
    let table = block("040904b0", 1, 0, &[], &strings);
    let translation = block("Translation", 0, 4, &[0x09, 0x04, 0xb0, 0x04], &[]);
    let children = [
        block("StringFileInfo", 1, 0, &[], &[table]),
        block("VarFileInfo", 1, 0, &[], &[translation]),
    ];
    let info = block("VS_VERSION_INFO", 0, fixed.len(), &fixed, &children);

    // Every resource file begins with an empty one.
    let mut file = resource(0, 0, 0, 0, &[]);
    file.extend(resource(16, 1, 0x30, 0x0409, &info));
    file
}

fn resource(kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) -> Vec<u8> {
    let mut all = (data.len() as u32).to_le_bytes().to_vec();
    all.extend(32u32.to_le_bytes());
    for number in [0xffff, kind, 0xffff, id, 0, 0, flags, language, 0, 0, 0, 0] {
        all.extend(number.to_le_bytes());
    }
    all.extend(data);
    pad(&mut all);
    all
}

/// The building block version information is made of.
fn block(key: &str, kind: u16, length: usize, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut all = vec![0, 0];
    all.extend((length as u16).to_le_bytes());
    all.extend(kind.to_le_bytes());
    all.extend(wide(key));
    pad(&mut all);
    all.extend(value);
    for child in children {
        pad(&mut all);
        all.extend(child);
    }
    let size = (all.len() as u16).to_le_bytes();
    all[..2].copy_from_slice(&size);
    all
}

fn wide(text: &str) -> Vec<u8> {
    let units = text.encode_utf16().chain([0]);
    units.flat_map(u16::to_le_bytes).collect()
}

fn pad(bytes: &mut Vec<u8>) {
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
}
