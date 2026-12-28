"""公开首页的离线 innerHTML 性能样本。仅供禁网基准使用，并非通用 HTML 安全过滤器。"""

import http.client
import re
import time
from collections.abc import Callable
from html import escape
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlsplit


HOME = "https://github.com/"
ASSET = re.compile(r"https://github\.githubassets\.com/assets/[A-Za-z0-9_-][A-Za-z0-9_.-]{0,200}\.css")
MAX_BYTES = 2 * 1024 * 1024
MAX_STYLES = 64
MAX_FRAGMENT = 16 * 1024 * 1024


def _download(url: str, deadline: float) -> str:
    page = url == HOME
    for hop in range(4):
        # 在解析和连接前校验完整地址，拒绝用户信息、端口、查询串及编码路径。
        if not (url == HOME if page else ASSET.fullmatch(url)):
            raise ValueError("unexpected fixture origin or path")
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("fixture capture timed out")
        target = urlsplit(url)
        # 直连 HTTPS，不读取环境代理、netrc 或 Cookie，也不自动跟随跳转。
        conn = http.client.HTTPSConnection(target.hostname, timeout=min(10, remaining))
        try:
            conn.request("GET", target.path, headers={"User-Agent": "Verve-Benchmark/1"})
            response = conn.getresponse()
            if response.status in (301, 302, 303, 307, 308):
                location = response.getheader("Location", "")
                if location.startswith("/") and not location.startswith("//"):
                    location = f"https://{target.hostname}{location}"
                url = location
                continue
            expected = "text/html" if page else "text/css"
            mime = response.getheader("Content-Type", "").partition(";")[0].strip().lower()
            if response.status != 200 or mime != expected:
                raise ValueError("unexpected fixture response")
            body = bytearray()
            while chunk := response.read1(65536):
                if time.monotonic() >= deadline:
                    raise TimeoutError("fixture capture timed out")
                if len(body) + len(chunk) > MAX_BYTES:
                    raise ValueError("fixture resource too large")
                body.extend(chunk)
            if not body or response.length:
                raise ValueError("empty or truncated fixture resource")
            return body.decode("utf-8-sig")
        finally:
            conn.close()
    raise ValueError("too many fixture redirects")


_SKIP = set("script noscript iframe object template title textarea xmp noembed".split())
_DROP = set("base meta embed frame source track param".split())
_KEEP = set("""
    class id lang dir role width height hidden open disabled checked selected type tabindex
    viewbox d fill stroke stroke-width fill-rule clip-rule transform x y x1 x2 y1 y2 cx cy r rx ry
    aria-hidden aria-expanded aria-selected aria-checked aria-disabled aria-current
    data-component data-view-component data-color-mode data-color-theme data-light-theme
    data-dark-theme data-cell data-last-row data-last-column data-media-position data-enter-from
    data-can-animate-in data-animate-in data-marketing-layer data-direction data-ssr
""".split())
_RESOURCE = re.compile(r"""(?:url|(?:-webkit-)?image-set)\s*\((?:"[^"]*"|'[^']*'|[^'")])*\)""", re.I)


def _css(text: str) -> str:
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    text = re.sub(r"@(?:font-face|import)\b[^{;]*(?:\{[^{}]*\}|;|$)", "", text, flags=re.I)
    text = _RESOURCE.sub("none", text)
    if re.search(r"(?i)</style|@import\b|(?:url|image-set)\s*\(|://|javascript:", text):
        raise ValueError("unsupported CSS resource or markup")
    return text


class _Fragment(HTMLParser):
    def __init__(self, fetch: Callable[[str], str]):
        super().__init__()
        self.fetch = fetch
        self.cache = {}
        self.parts = []
        self.skipped = []
        self.in_style = False
        self.size = self.count = 0

    def add(self, text):
        self.size += len(text)
        if self.size > MAX_FRAGMENT:
            raise ValueError("fixture fragment too large")
        self.parts.append(text)

    def handle_starttag(self, tag, attrs):
        if tag in _SKIP:
            self.skipped.append(tag)
        if self.skipped or tag in _DROP or not re.fullmatch(r"[a-z][a-z0-9-]*", tag):
            return
        if tag == "link":
            link = dict(attrs)
            url = link.get("href") or ""
            if "stylesheet" not in (link.get("rel") or "").lower().split() or not ASSET.fullmatch(url):
                return
            self.count += 1
            if self.count > MAX_STYLES:
                raise ValueError("too many stylesheets")
            if url not in self.cache:
                self.cache[url] = _css(self.fetch(url))
            # 只复用下载结果，不能合并层叠次序中的重复节点。
            self.add("<style>" + self.cache[url] + "</style>")
            return
        self.in_style = tag == "style"
        kept = []
        for key, value in attrs:
            value = value or ""
            if key == "style":
                value = _css(value)
            elif key == "href" and tag == "a":
                value = "#"
            elif key not in _KEEP or re.search(r"(?i)://|//|javascript:|url\s*\(", value):
                continue
            kept.append(f' {key}="{escape(value, quote=True)}"')
        self.add(f"<{tag}{''.join(kept)}>")

    def handle_endtag(self, tag):
        if self.skipped:
            if tag == self.skipped[-1]:
                self.skipped.pop()
            return
        if tag not in _DROP | _SKIP | {"link"} and re.fullmatch(r"[a-z][a-z0-9-]*", tag):
            self.add(f"</{tag}>")
        self.in_style = False

    def handle_data(self, text):
        if not self.skipped:
            self.add(_css(text) if self.in_style else escape(text, quote=False))


def prepare(html: str, fetch_css: Callable[[str], str]) -> tuple[str, dict]:
    parser = _Fragment(fetch_css)
    parser.feed(html)
    parser.close()
    if parser.skipped or parser.in_style or not parser.count:
        raise ValueError("incomplete or unstyled fixture")
    return "".join(parser.parts), {"stylesheets": parser.count, "unique_stylesheets": len(parser.cache)}


def read_inline(path: Path) -> bytes:
    """仅复用本机生成的固定片段。校验清理规则仍适用，提供给浏览器的字节保持不变。"""
    with path.open("rb") as source:
        data = source.read(MAX_FRAGMENT + 1)
    if not data or len(data) > MAX_FRAGMENT:
        raise ValueError("离线样本为空或过大")

    def reject_external(_url):
        raise ValueError("离线样本包含外部样式表")

    parser = _Fragment(reject_external)
    text = data.decode("utf-8")
    parser.feed(text)
    parser.close()
    # 清理后的片段再处理一次应完全不变，防止把原站脚本或外部资源交给窗口。
    if parser.skipped or parser.in_style or "".join(parser.parts) != text or "<style>" not in text:
        raise ValueError("离线样本未按当前规则清理")
    return data


def capture(destination: Path) -> dict:
    if destination.exists() or destination.is_symlink():
        raise FileExistsError(destination)
    deadline = time.monotonic() + 90
    fragment, counts = prepare(_download(HOME, deadline), lambda url: _download(url, deadline))
    data = fragment.encode("utf-8")
    if len(data) > MAX_FRAGMENT:
        raise ValueError("fixture fragment too large")
    with destination.open("xb") as output:
        output.write(data)
    return counts


class _Inventory(HTMLParser):
    """片段中的源标签和样式文本。重复样式表按实际层叠顺序计入。"""

    def __init__(self):
        super().__init__()
        self.tags = self.blocks = 0
        self.in_style = False
        self.styles = []

    def handle_starttag(self, tag, attrs):
        self.tags += 1
        if tag == "style":
            self.blocks += 1
            self.in_style = True

    def handle_endtag(self, tag):
        if tag == "style":
            self.in_style = False

    def handle_data(self, text):
        if self.in_style:
            self.styles.append(text)


def inventory(path: Path) -> dict[str, int]:
    parser = _Inventory()
    parser.feed(path.read_text(encoding="utf-8"))
    parser.close()
    text = "\n".join(parser.styles).lower()
    return {
        "tags": parser.tags, "style_blocks": parser.blocks,
        "media": text.count("@media"), "container": text.count("@container"),
        "supports": text.count("@supports"), "property": text.count("@property"),
        "has": text.count(":has("),
    }
