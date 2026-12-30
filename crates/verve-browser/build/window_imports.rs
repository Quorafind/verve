// 宿主和渲染进程复用同一 exe。只在首次使用图形、外设或网络 API 时加载对应 DLL。
pub fn delay_window_imports(bin: &str) {
    let common = [
        "opengl32", "setupapi", "propsys", "shell32", "dwmapi", "uxtheme", "shlwapi", "imm32",
        "oleaut32", "winhttp", "crypt32", "bcrypt", "psapi", "ws2_32",
    ];
    let extra: &[&str] = match bin {
        "verve-browser-rune" => &["iphlpapi"],
        "verve-browser" | "electron" => &[
            "dxgi",
            "d3d11",
            "dcomp",
            "uiautomationcore",
            "windowscodecs",
            "winmm",
        ],
        _ => unreachable!("unknown window binary"),
    };
    println!("cargo:rustc-link-arg-bin={bin}=delayimp.lib");
    for library in common.iter().chain(extra) {
        println!("cargo:rustc-link-arg-bin={bin}=/DELAYLOAD:{library}.dll");
    }
}
