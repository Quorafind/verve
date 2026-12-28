// GPUI 和 Rune 窗口都从当前可执行文件读取编号 1 的图标。
// 仅共享图标，不引入 Electron 的版本信息，也不改变命令行工具的资源。
#[cfg(windows)]
fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let dir = std::path::Path::new("../verve-gpui/resources/windows");
    println!("cargo:rerun-if-changed=resources/windows/browser.rc");
    println!(
        "cargo:rerun-if-changed={}",
        dir.join("electron.ico").display()
    );
    embed_resource::compile_for(
        "resources/windows/browser.rc",
        ["verve-browser", "verve-browser-rune"],
        embed_resource::ParamsIncludeDirs([dir]),
    )
    .manifest_required()
    .expect("compiling Verve window icons");
}

#[cfg(not(windows))]
fn main() {}
