"""Windows 动态数据表与离线 GitHub 首页对照。可比较两份独立渲染版或用单进程版作对照。

python -B scripts/browser-bench/renderer_table.py --browser isolated/verve-browser.exe \
    --baseline local/verve-browser.exe --rows 384 --rounds 2 --label table

--scenario github-inline 仅复用 github_home.py 已生成的本地清理片段。
--scenario modules 校验固定的经典脚本、模块、依赖及动态脚本。
--scenario textures 校验四张活 WebGL2 纹理及各自的缩小层。
保留输入摘要，样本缺失或未清理即停止。此场景忽略 --rows。
"""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import threading

import github_fixture
import github_metrics
import renderer_module_fixture as modules
from github_home import DATA, digest, execute, label
from renderer_process import Handler
from renderer_samples import MAX_MEMORY_INTERVAL_MS, MIN_MEMORY_SAMPLES
from renderer_workload import TARGET, ThreadingHTTPServer, Workload, baseline_option, comparison_note, metric_cells

SETTLE_MS = 3600


def fixture(width):
    if not 48 <= width <= 4096:
        raise ValueError("数据表行数需要在 48 到 4096 之间")
    rows = "".join(
        f'<article id="r{i}" class="c{i % 47}"><i></i><p><b>Record {i}</b><span> v{i % 27}</span></p>'
        f'<em style="width:{33 + i % 128}px"></em></article>' for i in range(width)
    )
    rules = "".join(
        f'#records.active .c{i % 47} p b {{color: rgb({i % 192},49,133); padding-left:{i % 9}px}}'
        for i in range(360)
    )
    return """<!doctype html><meta charset=utf-8><title>Working</title>
<style>* {box-sizing:border-box} body{margin:0;background:#fffcf8;font:14px Arial;color:#222}
section{display:block; width:1200px} article{display:inline-block;position:relative;width:295px;height:88px;margin:2px;background:white}
article p {margin:4px; padding:8px; color:#132453} i{display:block; height:5px; background:#007750} em{display:block;height:9px; background:#88aaff}
#records.active article{height:93px} #records.active p{font-size:16px} """ + rules + """</style>
<section id="records">""" + rows + """</section><script>
var records = document.getElementById("records");
var bars = document.querySelectorAll('em');
var last = document.getElementById("r"+(bars.length-1));
let checksum=0;
let n = 0;
let states=[];
for(let i=0;i<bars.length;i++){states.push({index:i,content:"data-"+i,status:(i*71)%131,history:[i%7,1,2,4]});}
function tick(){
  ++n;
  const view=states.map(function(item){return {group:item.index%9, id:item.index,v:(item.status*n)%257,copy:item.history.slice(0)};});
  view.sort(function(a,b){return a.v-b.v;});
  for(let i=0;i<48;i++){bars[view[i].id].style.width=(48+view[i].v%117)+'px';}
  records.className=n%2==0?"":"active";
  checksum+=Math.round(last.getBoundingClientRect().bottom);
  if(n<18)requestAnimationFrame(tick);
  else {document.title="done "+n+" "+bars.length+" "+checksum;fetch('completed-'+n+'-'+bars.length+'-'+checksum);}
}
requestAnimationFrame(tick);
</script>"""


class Site(Workload):
    def do_GET(self):
        site = self.server
        if self.path == site.prefix + "1":
            return super().do_GET()
        if self.path.startswith(site.prefix + "completed-"):
            site.signals.append(self.path.removeprefix(site.prefix))
            self.send_response(204)
            self.end_headers()
        else:
            self.send_error(404)


class GithubSite(Handler):
    def do_GET(self):
        site = self.server
        with site.lock:
            site.requests += 1
            allowed = self.path == site.prefix + "1" and site.requests <= 2
            if allowed:
                site.served += 1
        if not allowed:
            return self.send_error(404)
        respond(self, "text/html; charset=utf-8", site.fixture)


def respond(self, mime, data):
    self.send_response(200)
    self.send_header("Content-Type", mime)
    self.send_header("Cache-Control", "no-store")
    self.send_header("Content-Length", str(len(data)))
    self.end_headers()
    self.wfile.write(data)


class ModuleSite(Handler):
    def do_GET(self):
        site = self.server
        name = self.path[len(site.prefix):] if self.path.startswith(site.prefix) else ""
        with site.lock:
            if name not in site.fixture:
                name = "<unexpected>"
            site.counts[name] = site.counts.get(name, 0) + 1
            allowed = name in site.fixture and site.counts[name] <= 2
        if not allowed:
            return self.send_error(404)
        respond(self, *site.fixture[name])


def verify(rows, signals, stdout, stderr, url, stats, mode):
    # 每份结果还须有对应导航的标题，避免把同一次访问的重复请求当作两轮。
    if len(signals) != 2 or signals[0] != signals[1]:
        raise ValueError("两次访问的完成信号缺失或不一致")
    match = re.fullmatch(rf"completed-18-{rows}-([1-9]\d*)", signals[0])
    if not match:
        raise ValueError("动画帧数、记录数或布局校验值无效")
    checksum = int(match[1])
    verify_visits(f"done 18 {rows} {checksum}", stdout, stderr, url, stats, mode)
    return checksum


def verify_visits(title, stdout, stderr, url, stats, mode, *, settle_ms=SETTLE_MS):
    report = re.compile(
        rf'url={re.escape(url)} final_url={re.escape(url)} title="{re.escape(title)}" '
        r'elapsed_ms=([0-9]+) paint_items=([1-9][0-9]*) sandbox_clean=true'
    )
    reports = [report.fullmatch(line) for line in stdout.splitlines()]
    if len(reports) != 2 or not all(reports):
        raise ValueError("两次页面检查未完成相同的数据更新和绘制")
    checks = [line.strip() for line in stderr.splitlines() if line.strip().startswith("[check] pass=")]
    if len(checks) != 2:
        raise ValueError("首访、复访应各有一条检查计时记录")
    # 总超时可能在页面完成动画后截短观察窗口。逐次核对，不用两次访问的总时长代替。
    timings = stats["timings"] = []
    for number, (line, match) in enumerate(zip(checks, reports), 1):
        try:
            row = github_metrics.load_window(line)
        except ValueError as error:
            raise ValueError(f"第 {number} 次访问的计时记录无效，{error}") from error
        row["elapsed_ms"] = int(match[1])
        timings.append(row)
        if row["pass"] != number:
            raise ValueError(f"第 {number} 次访问的计时序号不符")
    for row in timings:
        if not github_metrics.complete_window(row, settle_ms):
            raise ValueError(f"第 {row['pass']} 次访问未覆盖完整的 {settle_ms} ms 观察窗口，"
                             f"load_ms={row['load_ms']} settle_ms={row['settle_ms']} "
                             f"elapsed_ms={row['elapsed_ms']}")
    expected = 3 if mode == "isolated" else 1
    if stats["process_count"] != expected:
        raise ValueError(f"{mode} 应有 {expected} 个进程，实测 {stats['process_count']} 个")
    trace = stats["samples"]
    visits = trace["visits"]
    # 内存读取可能因进程退出而失败。分界和 CPU 仍可靠时保留 Job 结果，
    # 由报告逐段排除覆盖不足的内存对照。
    if [row["pass"] for row in visits] != [1, 2] or not all(
        row["available"] and row["cpu_samples"] for row in visits
    ) or not trace["tail"]["available"]:
        raise ValueError("首访、复访或收尾 CPU 采样不完整")
    return [int(match[2]) for match in reports]


def verify_static(stdout, stderr, url, stats, mode, title):
    if stats["requests"] != 2 or stats["served"] != 2:
        raise ValueError("固定页面应恰好请求并提供两次")
    first, repeat = verify_visits(title, stdout, stderr, url, stats, mode)
    if first != repeat:
        raise ValueError("固定页面首访与复访的绘制项数不一致")
    return first


def verify_github(stdout, stderr, url, stats, mode):
    return verify_static(stdout, stderr, url, stats, mode, "127.0.0.1")


def verify_modules(stdout, stderr, url, stats, mode):
    modules.verify_requests(stats["resources"])
    first, repeat = verify_visits(modules.EXPECTED_TITLE, stdout, stderr, url, stats, mode)
    if first != repeat:
        raise ValueError("脚本页首访与复访的绘制项数不一致")
    return first


def measure(folder, exe, mode, rows, html, record, scenario="table"):
    static = scenario in ("github-inline", "textures")
    scripted = scenario == "modules"
    handler = {"github-inline": GithubSite, "textures": GithubSite, "modules": ModuleSite, "table": Site}[scenario]
    folder.mkdir()
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as site:
        site.prefix = "/" + secrets.token_hex(8) + "/"
        site.fixture, site.pages, site.signals = html, ["1"], []
        if static or scripted:
            site.lock = threading.Lock()
            site.requests = site.served = 0
            site.counts = {}
        url = f"http://127.0.0.1:{site.server_port}{site.prefix}1"
        # --check --timings 初始化内存 Profile。每轮只在同进程的两次访问间复用。
        cmd = [str(exe), "--check", url, "--timings", "--web-fonts", "--repeat-once",
               "--viewport", "1280x800", "--timeout", "12", "--settle-ms", str(SETTLE_MS),
               "--screenshot", "final.png"]
        threading.Thread(target=site.serve_forever, args=(0.05,), daemon=True).start()
        try:
            stdout, stderr = execute(folder, scenario, cmd, process_stats=record, samples=True)
        finally:
            site.shutdown()
            if static or scripted:
                with site.lock:
                    if static:
                        record.update(requests=site.requests, served=site.served)
                    else:
                        record["resources"] = site.counts.copy()
        if static:
            title = "textures verified" if scenario == "textures" else "127.0.0.1"
            record["paint_items"] = verify_static(stdout, stderr, url, record, mode, title)
        elif scripted:
            record["paint_items"] = verify_modules(stdout, stderr, url, record, mode)
        else:
            record["checksum"] = verify(rows, site.signals, stdout, stderr, url, record, mode)
    png = folder / "final.png"
    with png.open("rb") as image:
        if image.read(24) != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x05\0\0\0\x03\x20":
            raise ValueError("截图不是预期的 1280 × 800 PNG")
        image.seek(-12, os.SEEK_END)
        if image.read() != b"\0\0\0\0IEND\xaeB\x60\x82":
            raise ValueError("截图不完整")
    record["screenshot_sha256"] = digest(png)


def memory_coverage(pairs):
    lines = ["", "## 分段内存采样覆盖", "",
             f"至少 {MIN_MEMORY_SAMPLES} 次有效读数，含首尾盲区的最长间隔不超过 "
             f"{MAX_MEMORY_INTERVAL_MS} ms 才可比较。末尾盲区计入发现完成标记前的轮询间隔。"
             "退出终点只取 CPU，不计入内存丢样。收尾很短时可无内存样本。", "",
             "| 轮次 | 模式 | 阶段 | 有效样本 | 丢样 | 最长间隔 ms | 首端盲区 ms | 末端盲区 ms | 内存覆盖 |",
             "|---:|---|---|---:|---:|---:|---:|---:|---|"]
    for number, pair in enumerate(pairs, 1):
        for mode, name in (("isolated", "隔离"), ("baseline", "对照")):
            trace = pair[mode]["samples"]
            for label, row in zip(("首访", "复访", "收尾"), [*trace["visits"], trace["tail"]], strict=True):
                status = "可比" if row["memory_comparable"] else "不可比"
                lines.append(f"| {number} | {name} | {label} | {row['samples']} | {row['skipped_samples']} | "
                             f"{row['max_memory_interval_ms']} | {row['first_blind_ms']} | "
                             f"{row['last_blind_ms']} | {status} |")
    return lines


def report(result):
    if result.get("scenario") == "github-inline":
        heading = "离线 GitHub 首页资源对照"
        description = (f"已清理样本 SHA-256 为 {result['fixture_sha256']}。每轮交替启动两个新进程，"
                       f"每个宿主从回环服务请求两次相同原始样本，均已核对加载后 {SETTLE_MS} ms 观察窗口。")
        checked = f"每次访问均有 {result['paint_items']} 个绘制项。"
    elif result.get("scenario") == "textures":
        heading = "WebGL2 纹理与缩小层"
        description = ("每页保留四张 2048 × 2048 RGBA8 纹理，逐张生成缩小层，"
                       "核对各自第 0 和 11 层的像素。进程私有驻留和提交不含独立显存。")
        checked = f"两次访问均验证标题，每次有 {result['paint_items']} 个绘制项。"
    elif result.get("scenario") == "modules":
        heading = "固定脚本资源对照"
        description = (f"每轮交替启动两个新进程，每个宿主访问两次，分别观察加载后 {SETTLE_MS} ms。"
                       "每次访问执行经典脚本、模块依赖、模块入口和动态脚本，核验资源计数和顺序校验值。")
        checked = f"完成标题为 {modules.EXPECTED_TITLE}，每次访问均有 {result['paint_items']} 个绘制项。"
    else:
        heading = "动态数据表资源对照"
        description = (f"每页 {result['rows']} 行，各访问执行 18 帧更新。每轮交替启动两个新进程，"
                       f"每个宿主访问两次。两次均已核对标题、回环完成信号和加载后 {SETTLE_MS} ms 观察窗口。")
        checked = f"布局校验值为 {result['checksum']}。"
    lines = [f"# {heading}", "", description, "",
             f"{checked}所有轮次及两版的复访截图 SHA-256 均为 "
             f"{result['screenshot_sha256']}。", "",
             comparison_note(result),
             "首轮及后续列按隔离 / 对照排列，后续和全样本取中位数，差值取每对隔离减对照的中位数。"
             "全程 Job 包括已退出进程、截图和退出。分段取完成标记前最近一次采样，"
             "私有提交和私有工作集为同轮成员合计的采样峰，可能漏掉短峰。"
             "任一轮覆盖不足或缺失某项分段内存值时，该访的对应指标不可比，不影响 CPU 和全程 Job 峰值。", "",
             "| 指标 | 首轮 | 后续 | 全样本隔离 | 全样本对照 | 配对差值 |",
             "|---|---:|---:|---:|---:|---:|"]
    pairs = result["runs"]
    metrics = [
        ("宿主创建耗时 ms", "spawn_ms", 1),
        ("截图及退出 CPU ms", "samples.tail.cpu_ms", 1),
        ("截图及退出用户态 CPU ms", "samples.tail.user_ms", 1),
        ("截图及退出内核态 CPU ms", "samples.tail.kernel_ms", 1),
        ("全程 Job 用户态 CPU ms", "user_ms", 1),
        ("全程 Job 内核态 CPU ms", "kernel_ms", 1),
        ("全程 Job CPU ms", "cpu_ms", 1),
        ("全程 Job 峰值提交 MiB", "peak_commit_bytes", 2**20),
    ]
    for index, name in enumerate(("首访", "复访")):
        visits = [{mode: row["samples"]["visits"][index] for mode, row in pair.items()} for pair in pairs]
        for title, key, scale in (
            (" CPU ms", "cpu_ms", 1),
            ("用户态 CPU ms", "user_ms", 1),
            ("内核态 CPU ms", "kernel_ms", 1),
            ("私有提交采样峰 MiB", "peak_private_bytes", 2**20),
            ("私有工作集采样峰 MiB", "peak_private_working_set_bytes", 2**20),
            (" CPU 最长轮询间隔 ms", "max_interval_ms", 1),
            ("内存最长间隔 ms", "max_memory_interval_ms", 1),
        ):
            if key.startswith("peak_private_") and not all(
                row["memory_comparable"] and row[key] is not None for pair in visits for row in pair.values()
            ):
                cells = ["不可比"] * 5
            else:
                cells = metric_cells(visits, key, scale)
            lines.append(f"| {name}{title} | " + " | ".join(cells) + " |")
    for title, key, scale in metrics:
        lines.append(f"| {title} | " + " | ".join(metric_cells(pairs, key, scale)) + " |")
    lines.extend(memory_coverage(pairs))
    return "\n".join(lines) + "\n"


def compare(folder, variants, rows, rounds, scenario="table", *, baseline_renderer_process=False):
    # 同一批次只读取一次，确保两版收到相同原始字节且不会转换换行符。
    if scenario == "textures":
        html = Path(__file__).with_name("renderer_textures.html").read_bytes()
    elif scenario == "github-inline":
        html = github_fixture.read_inline(DATA / "fixtures" / "github-home-v1.html.txt")
    else:
        html = modules.pages() if scenario == "modules" else fixture(rows)
    folder.mkdir(parents=True, exist_ok=False)

    def fingerprints():
        return {mode: digest(exe) for mode, exe in variants.items()}

    result = dict(status="incomplete", sha256=fingerprints(), runs=[],
                  baseline_renderer_process=baseline_renderer_process)
    if scenario in ("github-inline", "textures"):
        result.update(scenario=scenario, fixture_sha256=hashlib.sha256(html).hexdigest())
    elif scenario == "modules":
        result.update(scenario=scenario, fixture_sha256={
            name: hashlib.sha256(data).hexdigest() for name, (_, data) in html.items()
        })
    else:
        path = folder / "fixture.html"
        path.write_bytes(html.encode())
        result.update(rows=rows, fixture_sha256=digest(path))
    try:
        for index in range(rounds):
            pair = {}
            result["runs"].append(pair)
            for mode in reversed(variants) if index % 2 else variants:
                name = f"{scenario}-{index + 1:02}-{mode}"
                print(name, flush=True)
                record = pair[mode] = {}
                # 目录与配对键标识版本，进程数按实际构建模式校验。
                process_mode = "isolated" if baseline_renderer_process else mode
                measure(folder / name, variants[mode], process_mode, rows, html, record, scenario)
                for key in ("paint_items" if scenario != "table" else "checksum", "screenshot_sha256"):
                    if result.setdefault(key, record[key]) != record[key]:
                        raise ValueError(f"{name} 与首份结果的 {key} 不一致")
        if fingerprints() != result["sha256"]:
            raise ValueError("复测期间浏览器二进制发生变化")
        (folder / "report.md").write_text(report(result), encoding="utf-8")
        result["status"] = "complete"
    finally:
        (folder / "summary.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--baseline", required=True, type=Path)
    baseline_option(parser)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=2)
    parser.add_argument("--rows", type=int, default=384)
    parser.add_argument("--scenario", choices=("table", "github-inline", "modules", "textures"), default="table")
    parser.add_argument("--label", type=label)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows 10+ Job")
    variants = {"baseline": args.baseline.resolve(strict=True), "isolated": args.browser.resolve(strict=True)}
    folder = TARGET / (args.label or datetime.now(timezone.utc).strftime(args.scenario + "-%Y%m%dT%H%M%S-%fZ"))
    print(folder, flush=True)
    compare(folder, variants, args.rows, args.rounds, args.scenario,
            baseline_renderer_process=args.baseline_renderer_process)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"资源对照复测失败，{error}") from None
