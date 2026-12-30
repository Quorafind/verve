//! Build script for the `electron` binary:
//! 1. Embeds Windows icon, version information, and manifest resources (`electron.rc`).
//! 2. Exports Node-API (`napi_*` / `node_api_*`) symbols from the `electron` executable so `.node`
//!    native addons loaded in the main process or unsandboxed renderers resolve against the host
//!    process image on Windows, Linux, and macOS.

#[cfg(feature = "renderer-process")]
#[path = "../verve-browser/build/window_imports.rs"]
mod window_imports;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    export_napi_symbols(&target_os);
    if target_os == "windows" {
        #[cfg(feature = "renderer-process")]
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rerun-if-changed=../verve-browser/build/window_imports.rs");
            window_imports::delay_window_imports("electron");
        }
        embed_windows_resources();
    }
}

#[cfg(windows)]
fn embed_windows_resources() {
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

#[cfg(not(windows))]
fn embed_windows_resources() {}

fn export_napi_symbols(target_os: &str) {
    let manifest_dir =
        std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let def_path = manifest_dir
        .join("..")
        .join("verve-napi")
        .join("exports")
        .join("napi.def");
    println!("cargo:rerun-if-changed={}", def_path.display());

    if target_os == "windows" {
        println!(
            "cargo:rustc-link-arg-bin=electron=/DEF:{}",
            def_path.display()
        );
        return;
    }

    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let def_text = std::fs::read_to_string(&def_path).expect("read napi.def");
    let symbols: Vec<&str> = def_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != "EXPORTS" && !l.starts_with(';'))
        .collect();

    if target_os == "linux" {
        let list_path = out_dir.join("napi.dynamic-list");
        let mut content = String::from("{\n");
        for sym in &symbols {
            content.push_str("  ");
            content.push_str(sym);
            content.push_str(";\n");
        }
        content.push_str("};\n");
        std::fs::write(&list_path, content).expect("write dynamic-list");
        println!(
            "cargo:rustc-link-arg-bin=electron=-Wl,--dynamic-list={}",
            list_path.display()
        );
    } else if target_os == "macos" {
        let sym_path = out_dir.join("napi.exported-symbols");
        let mut content = String::new();
        for sym in &symbols {
            content.push('_');
            content.push_str(sym);
            content.push('\n');
        }
        std::fs::write(&sym_path, content).expect("write exported-symbols");
        println!(
            "cargo:rustc-link-arg-bin=electron=-Wl,-exported_symbols_list,{}",
            sym_path.display()
        );
    }
}
