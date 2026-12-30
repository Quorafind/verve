"""只在新的忽略目录中冻结 Verve 并添加懒解析对照开关与两个计数点。"""

import hashlib
import json
import shutil
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "crates"
LAB = ROOT / "target/js-front-v1/snapshot"


def edit(path, original, replacement):
    file = LAB / "boa/core" / path
    text = file.read_text(encoding="utf-8")
    if text.count(original) != 1:
        raise ValueError(f"{path} 插桩位置已变化")
    file.write_text(text.replace(original, replacement), encoding="utf-8", newline="\n")


def instrument_graph():
    # 只计实际 load_link_evaluate 中两个同步边界，不把微任务的其他工作归入顶层 JS。
    module = "core/src/module/mod.rs"
    marker = "impl Module {\n    /// Abstract operation [`ParseModule"
    edit(module, marker, '''std::thread_local! {
    /// [link ns, evaluate ns, link calls, evaluate calls, lazy compiles during evaluate]
    pub static FRONT_GRAPH: std::cell::Cell<[u64; 5]> = const { std::cell::Cell::new([0;5]) };
}
''' + marker)
    edit(module, "                module.link(context)?;", '''                let start = std::time::Instant::now();
                let result = module.link(context);
                let mut totals = FRONT_GRAPH.get();
                totals[0] += start.elapsed().as_nanos() as u64;
                totals[2] += 1;
                FRONT_GRAPH.set(totals);
                result?;''')
    edit(module, "|_, _, module, context| Ok(module.evaluate(context)?.into()),",
         '''|_, _, module, context| {
                let before = boa_parser::FRONT_COMPILES.get();
                let start = std::time::Instant::now();
                let result = module.evaluate(context);
                let mut totals = FRONT_GRAPH.get();
                totals[1] += start.elapsed().as_nanos() as u64;
                totals[3] += 1;
                totals[4] += (boa_parser::FRONT_COMPILES.get() - before) as u64;
                FRONT_GRAPH.set(totals);
                Ok(result?.into())
            },''')


def main():
    if LAB.exists():
        raise SystemExit(f"已有冻结副本，保留不覆盖 {LAB}")
    LAB.mkdir(parents=True)
    for name in ("verve", "verve-dom", "verve-http1", "verve-gpu", "verve-napi"):
        folder = LAB / name
        shutil.copytree(SOURCE / name / "src", folder / "src")
        for file in ("Cargo.toml", "build.rs", "README.md"):
            if (SOURCE / name / file).is_file():
                shutil.copyfile(SOURCE / name / file, folder / file)
    for file in ("examples/jit_probe.rs", "tests/run_as_node.rs"):
        dest = LAB / "verve" / file
        dest.parent.mkdir(exist_ok=True)
        shutil.copyfile(SOURCE / "verve" / file, dest)
    (LAB / "Cargo.toml").write_text('''[workspace]
resolver = "3"
members = ["verve", "verve-dom", "verve-http1", "verve-gpu", "verve-napi"]
exclude = ["boa"]
[workspace.dependencies]
image = { version = "0.25", default-features = false }
boa_heap = { path = "boa/core/heap" }
[workspace.lints.rust]
unsafe_op_in_unsafe_fn = "deny"
''', encoding="utf-8")
    boa = SOURCE / "boa"
    for name in ("core", "utils", "tests/tester", "tests/macros"):
        shutil.copytree(boa / name, LAB / "boa" / name, ignore=shutil.ignore_patterns("target", ".git"))
    for name in ("Cargo.toml", "ABOUT.md", "README.md", "LICENSE-MIT", "LICENSE-UNLICENSE"):
        shutil.copyfile(boa / name, LAB / "boa" / name)
    # 记录插桩前的精确工作区内容，包含尚未提交的本地改动。
    files = {p.relative_to(LAB).as_posix(): hashlib.sha256(p.read_bytes()).hexdigest()
             for p in sorted(LAB.rglob("*")) if p.is_file()}
    (LAB.parent / "sources.json").write_text(json.dumps(files, indent=2), encoding="utf-8")
    edit("parser/src/lib.rs", "pub use source::Source;", '''pub use source::Source;
std::thread_local! {
    /// Benchmark-only preparse control.
    pub static FRONT_PREPARSE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// Deferred bodies and UTF-8 bytes.
    pub static FRONT_LAZY: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    /// Materialized lazy functions.
    pub static FRONT_COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}''')
    edit("parser/src/parser/cursor/mod.rs", "self.lazy_preparse = lazy;",
         "self.lazy_preparse = lazy && crate::FRONT_PREPARSE.get();")
    marker = "cursor.fast_forward_utf8(end_byte, end_pos, end_linear_pos);"
    edit("parser/src/parser/function/mod.rs", marker, '''let (count, bytes) = crate::FRONT_LAZY.get();
                    crate::FRONT_LAZY.set((count + 1, bytes + lazy.byte_end - lazy.byte_start));
                    ''' + marker)
    marker = "*self.compiled.borrow_mut() = Some(code.clone());"
    edit("core/src/vm/code_block.rs", marker,
         "boa_parser::FRONT_COMPILES.set(boa_parser::FRONT_COMPILES.get() + 1);\n        " + marker)
    instrument_graph()
    print(f"{len(files)} files in {LAB}")


if __name__ == "__main__":
    main()
