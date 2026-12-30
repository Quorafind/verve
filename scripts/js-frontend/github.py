"""固定未登录 GitHub 首页的静态脚本图。Node 只解析模块，永不链接或执行网页代码。"""

import argparse
import hashlib
import http.client
import json
import re
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urljoin, urlsplit


HOME = "https://github.com/"
ASSET = re.compile(r"https://github\.githubassets\.com/assets/[A-Za-z0-9_-][A-Za-z0-9_.-]{0,200}\.js")
MAX_ASSETS = 128
MAX_BYTES = 8 * 1024 * 1024
JS = {"text/javascript", "application/javascript", "application/ecmascript", "text/ecmascript"}
NODE_SCAN = """
const {SourceTextModule} = require('node:vm');
const text = require('node:fs').readFileSync(0, 'utf8');
console.log(JSON.stringify(new SourceTextModule(text).dependencySpecifiers));
"""


def fingerprint(data):
    return {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}


def download(url):
    # 沿用 browser-bench 的直连白名单。禁用重定向，避免改变模块的相对导入基址。
    if url != HOME and not ASSET.fullmatch(url):
        raise ValueError("地址不在公开脚本白名单内")
    target = urlsplit(url)
    expected = {"text/html"} if url == HOME else JS
    deadline = time.monotonic() + 25
    conn = http.client.HTTPSConnection(target.hostname, timeout=10)
    try:
        conn.request("GET", target.path, headers={"User-Agent": "Verve-Benchmark/1"})
        response = conn.getresponse()
        mime = response.getheader("Content-Type", "").partition(";")[0].strip().lower()
        if response.status != 200 or mime not in expected:
            raise ValueError(f"HTTP {response.status}, MIME {mime}")
        data = bytearray()
        while chunk := response.read1(65536):
            if len(data) + len(chunk) > MAX_BYTES:
                raise ValueError("单个资源过大")
            if time.monotonic() > deadline:
                raise TimeoutError("资源读取超时")
            data.extend(chunk)
        if not data or response.length:
            raise ValueError("空或截断的资源")
        data.decode("utf-8-sig")
        return bytes(data)
    finally:
        conn.close()


class Scripts(HTMLParser):
    def __init__(self):
        super().__init__()
        self.tags = []
        self.preloads = []
        self.imports = {}
        self.inline = {}
        self.current = None
        self.count = 0

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "link" and "modulepreload" in (attrs.get("rel") or "").lower().split():
            self.preloads.append(urljoin(HOME, attrs["href"]))
        if tag == "script":
            self.current = attrs, []
            self.count += 1

    def handle_data(self, data):
        if self.current:
            self.current[1].append(data)

    def handle_endtag(self, tag):
        if tag != "script" or not self.current:
            return
        attrs, parts = self.current
        self.current = None
        text = "".join(parts)
        mime = (attrs.get("type") or "").strip().lower()
        if mime == "importmap":
            mapping = json.loads(text)
            if mapping.get("scopes") or any(key.endswith("/") for key in mapping["imports"]):
                raise ValueError("此采集器仅支持精确导入映射")
            self.imports.update(mapping["imports"])
        elif mime in JS | {"", "module"} and not ("nomodule" in attrs and mime != "module"):
            if "src" in attrs:
                url = urljoin(HOME, attrs["src"])
            elif text.strip():
                url = f"{HOME}#inline-{self.count - 1}"
                self.inline[url] = text.encode("utf-8")
            else:
                return
            kind = "module" if mime == "module" else "script"
            self.tags.append({"index": self.count - 1, "url": url, "kind": kind})


def read_or_fetch(path, url, inline):
    if path.is_symlink():
        raise ValueError("不读取符号链接")
    if path.exists():
        if not path.is_file() or not 0 < path.stat().st_size <= MAX_BYTES:
            raise ValueError("原始资源为空或过大")
        data = path.read_bytes()
        data.decode("utf-8-sig")
        return data
    for attempt in range(3):
        try:
            data = inline if inline is not None else download(url)
            break
        except (OSError, http.client.HTTPException, ValueError):
            if attempt == 2:
                raise
            time.sleep(attempt + 1)
    # 中途退出时不让下次续采把半个响应当成有效脚本。
    temporary = path.with_suffix(".part")
    with temporary.open("xb") as output:
        output.write(data)
    temporary.rename(path)
    return data


def collect(root, node):
    page = root / "index.html.txt"
    html = read_or_fetch(page, HOME, None)
    parser = Scripts()
    parser.feed(html.decode("utf-8-sig"))
    parser.close()
    if not parser.tags or parser.current:
        raise ValueError("缺少脚本入口或 HTML 截断")
    queue, seen = [], {}

    def enqueue(url, kind, role, index=None):
        if url in seen:
            if seen[url] != kind:
                raise ValueError("同一资源同时以普通脚本和模块加载，无法按 URL 去重")
            return
        if len(queue) >= MAX_ASSETS:
            raise ValueError("静态依赖过多")
        seen[url] = kind
        queue.append(dict(url=url, kind=kind, role=role, index=index))

    for tag in parser.tags:
        enqueue(**tag, role="entry")
    for url in parser.preloads:
        enqueue(url, "module", "preload")

    def fetch(item):
        url, kind = item["url"], item["kind"]
        if url not in parser.inline and not ASSET.fullmatch(url):
            return {"error": "拒绝白名单以外的资源"}
        # 用地址而非队列序号定位缓存，防止部分下载失败后重试时读错资源。
        filename = hashlib.sha256(url.encode()).hexdigest()[:24] + ".js"
        try:
            data = read_or_fetch(root / filename, url, parser.inline.get(url))
            deps = []
            if kind == "module":
                scan = subprocess.run(
                    [node, "--experimental-vm-modules", "-e", NODE_SCAN],
                    input=data, capture_output=True, timeout=20, check=True,
                )
                for name in json.loads(scan.stdout):
                    if name in parser.imports:
                        deps.append(urljoin(HOME, parser.imports[name]))
                    elif name.startswith(("./", "../", "/", "https://")):
                        deps.append(urljoin(url, name))
                    else:
                        raise ValueError(f"缺少静态导入映射 {name}")
            return {**item, "path": filename, **fingerprint(data), "dependencies": deps}
        except (OSError, http.client.HTTPException, ValueError, subprocess.SubprocessError) as error:
            return {"error": str(error)}

    scripts, failures = [], []
    with ThreadPoolExecutor(max_workers=4) as pool:
        start = 0
        while start < len(queue):
            batch = queue[start:]
            start = len(queue)
            for item, result in zip(batch, pool.map(fetch, batch)):
                if "error" in result:
                    failures.append({**item, **result})
                else:
                    scripts.append(result)
                    for dependency in result["dependencies"]:
                        enqueue(dependency, "module", "dependency")
            print(f"success={len(scripts)} failed={len(failures)} pending={len(queue)-start}", flush=True)

    # 单列由入口通过静态导入可达的模块。预载请求本身不等价于求值。
    edges = {item["url"]: item["dependencies"] for item in scripts}
    pending = [tag["url"] for tag in parser.tags]
    reachable = set()
    while pending:
        url = pending.pop()
        if url not in reachable:
            reachable.add(url)
            pending.extend(edges.get(url, []))
    for item in scripts:
        item["reachable"] = item["url"] in reachable
    manifest = {
        "url": HOME,
        "captured_utc": datetime.fromtimestamp(page.stat().st_mtime, timezone.utc).isoformat(),
        "html": fingerprint(html),
        "entries": parser.tags,
        "modulepreload": parser.preloads,
        "imports": parser.imports,
        "scripts": scripts,
        "failures": failures,
        "complete": not failures,
        "missing": sorted(reachable - edges.keys()),
        "bytes": sum(item["bytes"] for item in scripts),
        "node": subprocess.check_output([node, "--version"], text=True).strip(),
    }
    output = root / ("partial.json" if failures else "manifest.json")
    output.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    if failures:
        raise SystemExit(f"有 {len(failures)} 项失败，见 {output}")
    print(f"{output} bytes={manifest['bytes']} reachable={len(reachable)}")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("directory", type=Path)
    cli.add_argument("--node", default="node")
    cli.add_argument("--resume", action="store_true", help="沿用同一次采集的公开 HTML 和已成功的脚本")
    args = cli.parse_args()
    args.directory.mkdir(parents=True, exist_ok=args.resume)
    if (args.directory / "manifest.json").exists():
        cli.error("已完成的采集不可覆盖，请指定新目录")
    collect(args.directory, args.node)
