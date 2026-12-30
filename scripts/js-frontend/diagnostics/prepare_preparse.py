"""在独立的冻结源码副本中组装 Oxc 函数体预解析，保留前两轮程序和 Cargo 缓存。"""
import json
from pathlib import Path
import shutil
import subprocess

import prepare_direct as direct
from prepare_bridge import change
from patch_oxc import patch


HERE = direct.HERE
WORK = direct.LAB / "preparse"
CORE = WORK / "snapshot/boa/core"


def parser_source():
    # 从最初的冻结工程定位锁定的 Oxc，本次不要求已编译过旧直编方案。
    meta = subprocess.check_output([
        "cargo", "metadata", "--offline", "--locked", "--format-version", "1",
        "--filter-platform", "x86_64-pc-windows-msvc",
        "--manifest-path", str(HERE / "Cargo.toml"),
    ])
    package, = [p for p in json.loads(meta)["packages"]
                if p["name"] == "oxc_parser" and p["version"] == "0.146.0"]
    return Path(package["manifest_path"]).parent


def expose_scanner():
    parser = CORE / "parser/src"
    change(parser / "parser/mod.rs", "mod preparser;", "pub(crate) mod preparser;")
    file = parser / "parser/preparser.rs"
    for item in ("enum PreParseOutcome", "fn try_preparse_function_body"):
        change(file, f"pub(in crate::parser) {item}", f"pub {item}")
    change(parser / "lib.rs", "pub use parser::Parser;", """pub use parser::Parser;
pub use parser::preparser::{PreParseOutcome, try_preparse_function_body};
std::thread_local! {
    /// 仅供实验入口选择预解析模式。
    pub static PREPARSE_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 预解析次数和字节，重解析次数、字节和纳秒，当前尚未释放的语法树数。
    pub static PREPARSE_METRICS: std::cell::Cell<[u64;6]> = const { std::cell::Cell::new([0;6]) };
}""")


def instruments():
    main = WORK / "src/main.rs"
    change(main, "    boa_engine::parser::DIRECT_ON.set(direct);", """    boa_engine::parser::DIRECT_ON.set(direct);
    boa_engine::parser::PREPARSE_METRICS.set([0; 6]);
    boa_engine::parser::PREPARSE_ON.set(std::env::args().nth(1).as_deref() == Some("direct-preparse"));""")
    change(main, '    let mode = mode.replacen("direct-", "full-", 1);',
           '    let mode = mode.replace("direct-preparse", "direct-lazy").replacen("direct-", "full-", 1);')
    # 必须在仍持有运行时、脚本和模块时读计数，不能等 sample 返回后测析构后的值。
    for file, marker in ((main, "    boa_engine::parser::DIRECT_ON.set(false);"),
                         (WORK / "src/github.rs", "    let usage = baseline.finish();")):
        change(file, marker, marker + """
    let preparse = boa_engine::parser::PREPARSE_METRICS.get();
    let direct_counters = boa_engine::parser::DIRECT_METRICS.get();""")
        change(file, '"eval_deferred":', '''"preparse": preparse, "direct_counters": direct_counters,
        "eval_deferred":''')
    change(main, "        boa_engine::parser::DIRECT_METRICS.get();", """        serde_json::from_value::<[u64; 8]>(
            output["direct_counters"].take()).unwrap_or_default();
    let [bodies, bytes, count, reparsed, ns, live] =
        serde_json::from_value::<[u64; 6]>(output["preparse"].take()).unwrap_or_default();
    output.as_object_mut().unwrap().remove("preparse");
    output.as_object_mut().unwrap().remove("direct_counters");
    output["preparse_bodies"] = bodies.into();
    output["preparse_bytes"] = bytes.into();
    output["reparse_count"] = count.into();
    output["reparse_bytes"] = reparsed.into();
    output["reparse_us"] = (ns / 1000).into();
    output["live_units"] = live.into();""")


def main():
    source = parser_source()
    # 复用直编器的组装步骤，仅重定向本进程的输出目录。
    direct.WORK, direct.CORE, direct.ENGINE = WORK, CORE, CORE / "core/src"
    direct.main()
    expose_scanner()
    instruments()
    install(source)


def install(source):
    oxc = WORK / "oxc_parser"
    shutil.copytree(source, oxc)
    patch(oxc, HERE)
    change(WORK / "Cargo.toml", "[patch.crates-io]", """[patch.crates-io]
oxc_parser = { path = "oxc_parser" }""")
    change(WORK / "Cargo.toml", 'exclude = ["snapshot"]', 'exclude = ["snapshot", "oxc_parser"]')
    change(WORK / "Cargo.toml", "[dependencies]", """[dependencies]
boa_core = { path = "snapshot/boa/core/core", default-features = false, features = ["oxc-preparse"] }""")
    # 在新模式上另跑一遍原有直编测试。原测试和原模式保持独立。
    tests = (HERE / "diagnostics/direct_tests.rs").read_text(encoding="utf-8")
    tests = tests.replace("DIRECT_ON.set(direct);",
                          "boa_engine::parser::PREPARSE_ON.set(direct && lazy); DIRECT_ON.set(direct);")
    tests = tests.replace("DIRECT_ON.set(true);",
                          "boa_engine::parser::PREPARSE_ON.set(true); DIRECT_ON.set(true);")
    tests = tests.replace("DIRECT_ON.set(false);",
                          "boa_engine::parser::PREPARSE_ON.set(false); DIRECT_ON.set(false);")
    (WORK / "src/preparse_direct_tests.rs").write_text(tests, encoding="utf-8")
    with (WORK / "Cargo.toml").open("a", encoding="utf-8") as manifest:
        for name, path in [("preparse_direct_tests", "src/preparse_direct_tests.rs"),
                           ("preparse_tests", (HERE / "diagnostics/preparse_tests.rs").as_posix())]:
            manifest.write(f'\n[[test]]\nname = "{name}"\npath = "{path}"\n')


if __name__ == "__main__":
    main()
