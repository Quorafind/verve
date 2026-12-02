//! The Windows resources of the `electron` executable: an icon and the version information,
//! linked into that binary only. Electron's own `electron.exe` has both, and packagers rewrite
//! them in place (`rcedit` needs a version resource to set strings on), so a Verve one without
//! them would not be a drop-in. The manifest is GPUI's (see `electron.rc`).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = std::path::Path::new("resources/windows");
    for file in ["electron.rc", "electron.ico"] {
        println!("cargo:rerun-if-changed={}", dir.join(file).display());
    }
    embed_resource::compile_for(
        dir.join("electron.rc"),
        ["electron"],
        embed_resource::ParamsIncludeDirs([dir]),
    )
    .manifest_required()
    .expect("compiling electron.rc");
}
