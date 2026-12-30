"""生成与 browser-bench/frameworks/prepare.cjs 的 lib 相同的生产脚本。"""

import argparse
import hashlib
import http.client
import json
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
PACKAGES = ROOT / "crates/verve-dom/tests/fixtures/node_modules"
OUTPUT = ROOT / "target/js-front-v1/frameworks"
VERSIONS = {"react": "18.3.1", "scheduler": "0.23.2", "react-dom": "18.3.1"}
VUE_HASH = "c459ba7cc8db65c982589fa5d64c7ff478877e8e5b0fd75683207cec6a4e89e8"
VUE_HOST = "cdn.jsdelivr.net"
VUE_PATH = "/npm/vue@3.5.13/dist/vue.global.prod.js"


def sha(data):
    return hashlib.sha256(data).hexdigest()


def react_bundle():
    # 与页面基准统一 CJS 包的 CRLF，保留包装代码的 LF。
    parts = [b"const modules=Object.create(null);\n"]
    for name, version in VERSIONS.items():
        folder = PACKAGES / name
        package = json.loads((folder / "package.json").read_bytes())
        if package["version"] != version:
            raise ValueError(f"{name} 应为 {version}")
        raw = (folder / "cjs" / f"{name}.production.min.js").read_bytes()
        parts.extend([
            f'modules["{name}"]={{}};(function(exports,require){{\n'.encode(),
            raw.replace(b"\r\n", b"\n").replace(b"\n", b"\r\n"),
            f'\n}})(modules["{name}"],name=>modules[name]);\n'.encode(),
        ])
    parts.append(b'const React=modules.react, ReactDOM=modules["react-dom"];\n')
    return b"".join(parts)


def vue_bundle(path, fetch):
    if path.exists():
        data = path.read_bytes()
    elif fetch:
        # 只访问固定的公开文件，不使用 Cookie、代理凭据，也不跟随重定向。
        connection = http.client.HTTPSConnection(VUE_HOST, timeout=20)
        try:
            connection.request("GET", VUE_PATH)
            response = connection.getresponse()
            if response.status != 200:
                raise RuntimeError(f"Vue 下载失败，HTTP {response.status}")
            data = response.read(512 * 1024)
        finally:
            connection.close()
    else:
        raise FileNotFoundError("请用 --vue 指定本地 Vue 3.5.13，或 --fetch-vue 下载")
    if sha(data) != VUE_HASH:
        raise ValueError(f"Vue 3.5.13 的 SHA-256 不匹配，实际为 {sha(data)}")
    return data


def materialize(name, data, probe, expected):
    path = OUTPUT / f"{name}.js"
    if path.exists():
        if path.read_bytes() != data:
            raise ValueError(f"已有样本内容不同，保留原文件 {path}")
    else:
        path.write_bytes(data)
    return {
        "name": name, "kind": "script", "path": path.name, "bytes": len(data),
        "sha256": sha(data), "probe": probe, "expected": expected,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    choice = parser.add_mutually_exclusive_group()
    choice.add_argument("--vue", type=Path, help="已下载的 vue.global.prod.js")
    choice.add_argument("--fetch-vue", action="store_true", help="缺失时下载并校验 Vue")
    args = parser.parse_args()
    OUTPUT.mkdir(parents=True, exist_ok=True)
    react = react_bundle()
    vue = vue_bundle(args.vue or OUTPUT / "vue.js", args.fetch_vue)
    manifest = {
        "versions": {**VERSIONS, "vue": "3.5.13"},
        "scripts": [
            materialize("react", react, "React.version + '|' + ReactDOM.version",
                        "18.3.1|18.3.1-next-f1338f8080-20240426"),
            materialize("vue", vue, "Vue.version", "3.5.13"),
        ],
    }
    text = json.dumps(manifest, indent=2) + "\n"
    (OUTPUT / "manifest.json").write_text(text, encoding="utf-8", newline="\n")
    print(text, end="")


if __name__ == "__main__":
    main()
