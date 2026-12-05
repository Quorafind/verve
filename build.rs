//! Exports Node-API symbols from the `verve` CLI executable when the `napi` feature is enabled
//! so `.node` native addons loaded via `require()` or `process.dlopen()` can resolve `napi_*` /
//! `node_api_*` directly from the host process image.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_NAPI").is_none() {
        return;
    }

    let manifest_dir =
        std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let def_path = manifest_dir
        .join("crates")
        .join("verve-napi")
        .join("exports")
        .join("napi.def");
    println!("cargo:rerun-if-changed={}", def_path.display());

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));

    if target_os == "windows" {
        println!("cargo:rustc-link-arg-bin=verve=/DEF:{}", def_path.display());
        return;
    }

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
            "cargo:rustc-link-arg-bin=verve=-Wl,--dynamic-list={}",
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
            "cargo:rustc-link-arg-bin=verve=-Wl,-exported_symbols_list,{}",
            sym_path.display()
        );
    }
}
