"""给离线 Web realm 提供同次采集的真实首页 DOM 和内嵌 JSON。"""

import hashlib
from html import escape
from html.parser import HTMLParser
import json
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2] / "target/js-front-v1/github"


class Offline(HTMLParser):
    # 模块由内存加载器按清单启动一次，页面不能再次自动启动。
    def __init__(self):
        super().__init__(convert_charrefs=False)
        self.parts = []
        self.skip = False
        self.json_count = 0

    def handle_starttag(self, tag, attrs):
        if tag == "script":
            self.skip = dict(attrs).get("type") != "application/json"
            self.json_count += not self.skip
        if self.skip or tag in ("link", "base"):
            return
        if tag == "meta" and (dict(attrs).get("http-equiv") or "").lower() == "refresh":
            return
        kept = []
        for key, value in attrs:
            if key.startswith("on") or key in ("src", "srcset", "srcdoc", "poster", "xlink:href"):
                continue
            if key == "data" and tag == "object" or key == "href" and tag != "a":
                continue
            kept.append(f' {key}="{escape(value or "", quote=True)}"')
        self.parts.append(f"<{tag}{''.join(kept)}>")

    def handle_endtag(self, tag):
        if not self.skip and tag not in ("link", "base"):
            self.parts.append(f"</{tag}>")
        if tag == "script":
            self.skip = False

    def handle_data(self, data):
        if not self.skip:
            self.parts.append(data)

    def handle_entityref(self, name):
        self.handle_data(f"&{name};")

    def handle_charref(self, name):
        self.handle_data(f"&#{name};")

    def handle_decl(self, decl):
        self.handle_data(f"<!{decl}>")


def main():
    captured = (ROOT / "index.html.txt").read_bytes()
    manifest = json.loads((ROOT / "manifest.json").read_bytes())
    if hashlib.sha256(captured).hexdigest() != manifest["html"]["sha256"]:
        raise ValueError("采集的首页内容已变化")
    parser = Offline()
    parser.feed(captured.decode("utf-8-sig"))
    parser.close()
    data = "".join(parser.parts).encode()
    if b'id="client-env"' not in data or b'<script type="module"' in data:
        raise ValueError("首页 DOM 样本不完整")
    (ROOT / "document.html.txt").write_bytes(data)
    print("JSON", parser.json_count, "bytes", len(data), "sha256", hashlib.sha256(data).hexdigest())


if __name__ == "__main__":
    main()
