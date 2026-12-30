"""三扇真实 GPUI 窗口轮流显示，核对每次重显的画面和未保存编辑。"""

import argparse
import base64
from functools import partial
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
from threading import Lock, Thread

from github_fixture import read_inline
from github_home import DATA, label
from renderer_process import TARGET
from renderer_real_windows import MIB, cpu_sample, page_checks
from renderer_windows import comparison_note, graphical_baseline_option, run, sampled_pids
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STEPS = {site + "_" + lap: index for lap in ("first", "second", "third")
         for site, index in (("python", 1), ("wiki", 2), ("github", 0))}
STAGES = dict.fromkeys(["ready", "single", *STEPS, "cold", "awake"], 3)
FIXED_PATHS = ("/case-1", "/case-2", "/case-3")
FIXED_HASH = "7ba3da5af8365d99d2ef94213c86061af9eacf384fe3f66f56910b15466ba529"
STATIC_HASH = "f5c456136654a797e57176f95857dc441c31dd975907b3d923032198df06112a"


def fixed_sample(disable_css_animations):
    source = read_inline(DATA / "fixtures" / "github-home-v1.html.txt")
    image = re.search(r"const png = '([A-Za-z0-9+/=]+)'",
                      APP.with_name("renderer_heap.js").read_text(encoding="utf8"))
    if not image:
        raise ValueError("未找到 renderer_heap.js 的双色 PNG")
    marker = ('<img style="position:fixed;left:1px;top:1px;width:360px;height:270px;z-index:99999" '
              f'src="data:image/png;base64,{image[1]}">')
    head = '<title>GitHub fixed</title><script type="application/json">{}</script></head>'
    text = source.decode("utf8").replace("</head>", head, 1)
    sample = re.sub(r"<body[^>]*>", lambda m: m[0] + marker, text, count=1).encode("utf8")
    if sha256(sample).hexdigest() != FIXED_HASH:
        raise ValueError("固定 GitHub 样本与原始三窗基线不一致")
    if disable_css_animations:
        style = b"<style>*,*::before,*::after{animation:none!important;transition:none!important}</style>"
        sample = sample.replace(b"</head>", style + b"</head>", 1)
        if sha256(sample).hexdigest() != STATIC_HASH:
            raise ValueError("关闭 CSS 动画后的样本与诊断基线不一致")
    return sample, dict(source=sha256(source).hexdigest(), sample=sha256(sample).hexdigest(),
                        png=sha256(base64.b64decode(image[1], validate=True)).hexdigest(),
                        bytes=len(sample), disable_css_animations=disable_css_animations)


def fixed_app(urls):
    script = APP.read_text(encoding="utf8")
    result, n = re.subn(r"(?m)^const sites = .*;$", "const sites = " + json.dumps(urls) + ";", script)
    if n != 1 or "https://" in result:
        raise ValueError("无法为三窗切换脚本设置固定入口")
    return result


def without_capture(source):
    # 只替换 fresh 的读图部分。保留原色块写入和所有窗口切换、采样点。
    script, n = re.subn(
        r"(?ms)^  const rgb = colors\[.*?^  console\.log\('VERVE_SWAP',[^\n]+$",
        "  console.log('VERVE_SCRIPT', phase, i, script, result);", source)
    if n != 1 or "capturePage" in script or "VERVE_SWAP" in script:
        raise ValueError("无法为三窗切换生成无截图脚本")
    return script


def live_without_capture(source, settle_ms):
    # 固定加载后的等待，不能等到出现特定脚本数才开始。不同设置保留不同应用摘要。
    script = without_capture(source)
    anchor = "  await sleep(3000);\n  for (const [i, win] of wins.entries()) await install(win, i);"
    if script.count(anchor) != 1 or not 3000 <= settle_ms <= 8000:
        raise ValueError("无法设置三站加载后的等候时间")
    return script.replace(anchor, anchor.replace("3000", str(settle_ms)))


def particle_sample(mode):
    # 两组都禁用原样本的动画和过渡，只切换这六个方块的动画声明。
    base, meta = fixed_sample(True)
    fragment = APP.with_name("renderer_switch_particles.html").read_text(encoding="utf8")
    if mode == "static":
        fragment, n = re.subn(r"animation: verveParticleDrift [^;]+;", "animation: none !important;", fragment)
        if n != 1:
            raise ValueError("无法构造静态粒子对照")
    sample, n = re.subn(rb"<body[^>]*>", lambda m: m[0] + fragment.encode("utf8"), base, count=1)
    if n != 1 or fragment.count("<span ") != 6:
        raise ValueError("固定粒子组缺少主体或方块")
    meta.update(particles=mode, base_sample=meta["sample"], sample=sha256(sample).hexdigest(),
                bytes=len(sample))
    return sample, meta


def particle_app(source):
    script = without_capture(source)
    anchor = "await fresh(wins[i], i, start, name);"
    if script.count(anchor) != 1:
        raise ValueError("无法定位粒子显隐核验点")
    probe = APP.with_name("renderer_switch_particles.js").read_text(encoding="utf8")
    return script.replace(anchor, anchor + "\n      await inspectParticles(wins[i], name, i, start);") + "\n" + probe


def check_particles(output, phase, mode):
    records = re.findall(rb"(?m)^VERVE_PARTICLES " + phase.encode() + rb" (\d+) (.+)$", output)
    if len(records) != 1 or int(records[0][0]) != STEPS[phase]:
        raise ValueError(f"{phase} 粒子取样次数或窗口错误")
    sample = json.loads(records[0][1])
    animated = mode == "animated"
    if sample["lastMs"] <= sample["firstMs"]:
        raise ValueError(f"{phase} 粒子取样时间错误")
    for frame in (sample["before"], sample["after"]):
        if (frame["hidden"] is not False or frame["others"] != 0
                or frame["running"] != (6 if animated else 0) or len(frame["dots"]) != 6):
            raise ValueError(f"{phase} 动画数量或前台状态错误")
        for dot in frame["dots"]:
            if (dot["visible"] is not True or not 0 < dot["opacity"] <= 1
                    or (dot["clock"] is not None) != animated):
                raise ValueError(f"{phase} 粒子不可见或动画时钟不符")
    changed = 0
    for a, b in zip(sample["before"]["dots"], sample["after"]["dots"], strict=True):
        if animated and b["clock"] <= a["clock"]:
            raise ValueError(f"{phase} 粒子时钟未前进")
        changed += a["opacity"] != b["opacity"] or a["transform"] != b["transform"]
    # 往返动画可在折返点两侧取得相同值，错开六个起点后仍须多数实际变化。
    if (animated and changed < 4) or (not animated and changed):
        raise ValueError(f"{phase} 粒子样式变化数异常 {changed}")
    sample["changed"] = changed
    return sample


def check_fixed_page(page, url):
    if (page["url"] != url or page["title"] != "GitHub fixed" or page["state"] != "complete"
            or page["elements"] < 200 or page["links"] < 50 or page["scripts"] != 1
            or page["images"] < 1 or page["loaded"] != 1 or page["pixels"] != 1024 * 768
            or page["draft"] is not True):
        raise ValueError("固定窗口的正文、脚本、图片或草稿异常")


def fixed_pages(output, urls):
    records = re.findall(rb"(?m)^VERVE_PAGE visible (\d+) (.+)$", output)
    if [int(i) for i, _ in records] != [0, 1, 2]:
        raise ValueError("三窗固定页面核验不完整")
    pages = {}
    for i, ((_, raw), url) in enumerate(zip(records, urls, strict=True), 1):
        page = json.loads(raw)
        check_fixed_page(page, url)
        if page["changes"] != [] or page["seq"] != 0:
            raise ValueError("固定窗口初始可见性异常")
        pages[str(i)] = page
    return pages


def check_output(output, phase, pages, *, no_capture=False):
    if no_capture:
        found = re.findall(rb"(?m)^VERVE_SCRIPT " + phase.encode() + rb" (\d+) (\d+) (.+)$", output)
        records = [(index, script, None, None, page) for index, script, page in found]
    else:
        records = re.findall(rb"(?m)^VERVE_SWAP " + phase.encode() +
                             rb" (\d+) (\d+) (\d+) (\d+) (.+)$", output)
    expected = [STEPS[phase]] if phase in STEPS else [0, 1, 2]
    if [int(r[0]) for r in records] != expected:
        raise ValueError(f"{phase} 切换核验不完整或窗口顺序错误")
    generation = 1 + list(STEPS).index(phase) // 3 if phase in STEPS else int(phase == "awake") * 4
    checks = []
    for index, script, frame, attempts, raw in records:
        page = json.loads(raw)
        before = pages[str(int(index) + 1)]
        if (page["draft"] is not True or page["seq"] != generation
                or page["changes"] != [True, False] * generation
                or page["state"] != "complete" or page["url"] != before["url"]
                or page["title"] != before["title"] or page["loaded"] < before["loaded"]
                or page["pixels"] < before["pixels"]):
            raise ValueError(f"{phase} 窗口 {int(index)} 的草稿、图片或可见性异常")
        check = dict(page=page, script_ms=int(script), index=int(index))
        if not no_capture:
            if int(script) > int(frame) or int(attempts) < 1:
                raise ValueError(f"{phase} 脚本与截图时间不符")
            check.update(pixel_ms=int(frame), captures=int(attempts))
        checks.append(check)
    return checks


def summarize(rows, *, no_capture=False):
    results = {}
    for name, steps in (("first", list(STEPS)[:3]), ("repeat", list(STEPS)[3:]), ("switch", list(STEPS))):
        samples = [rows[s] for s in steps]
        results[name] = dict(
            cpu_ms=sum(r["cpu_ms"] for r in samples),
            script_ms=median(r["checks"][0]["script_ms"] for r in samples),
            max_script_ms=max(r["checks"][0]["script_ms"] for r in samples),
            max_working=max(r["working"] for r in samples),
            median_working=median(r["working"] for r in samples),
        )
        if not no_capture:
            pixels = [r["checks"][0]["pixel_ms"] for r in samples]
            results[name].update(pixel_ms=median(pixels), max_pixel_ms=max(pixels))
        for key in ("host_cpu_ms", "renderer_cpu_ms"):
            if all(key in row for row in samples):
                results[name][key] = sum(row[key] for row in samples)
    return results


def observe(phase, rows, output, *, fixed_urls=None, no_capture=False):
    row = rows[phase]
    pids = sampled_pids(phase, row)
    pos = list(STAGES).index(phase)
    previous = rows[list(STAGES)[pos - 1]] if pos else {}
    row["cpu_ms"] = row["job"]["cpu_ms"] - previous.get("job", {}).get("cpu_ms", 0)
    # 单独记录各进程的区间 CPU，整树仍直接用 Job。单进程无法分摊到各窗口。
    row["cpu"] = cpu_sample(pids, previous.get("cpu", {}))
    if len(pids) > 1:
        row["host_cpu_ms"] = row["cpu"]["0"]["cpu_ms"]
        row["renderer_cpu_ms"] = sum(row["cpu"][str(i)]["cpu_ms"] for i in range(1, len(pids)))
    if phase == "ready":
        row["pages"] = (fixed_pages(output, fixed_urls) if fixed_urls
                        else page_checks(output, "visible"))
    if phase in STEPS or phase in ("ready", "awake"):
        row["checks"] = check_output(output, phase, rows["ready"]["pages"], no_capture=no_capture)
        if fixed_urls:
            for check in row["checks"]:
                check_fixed_page(check["page"], fixed_urls[check["index"]])
    if phase == "awake":
        rows.update(summarize(rows, no_capture=no_capture))
        if not no_capture:
            row["all_pixels_ms"] = max(s["pixel_ms"] for s in row["checks"])


def report(pairs, graphical=True, *, fixture=None, no_capture=False, settle_ms=3000):
    single = len(set(pairs[0]["baseline"]["ready"]["pids"])) == 1
    title = "# 真实网页连续切换测试"
    introduction = ("三个 900 × 600 的 GPUI 窗口分别同时加载 GitHub、Python.org 和英文 Wikipedia 首页。"
                    "从只显示 GitHub 开始，按 Python.org、Wikipedia、GitHub 循环三次。")
    if fixture:
        title = "# 同一离线 GitHub 样本三窗连续切换"
        mode = ("已关闭 CSS 动画和过渡，仅作归因，勿作正式计时对照。"
                if fixture["disable_css_animations"] else "保留样本中的 CSS 动画和过渡。")
        if fixture.get("particles"):
            title = "# 受控三窗粒子切换"
            mode = ("六个方块开启位移、旋转和透明度动画。" if fixture["particles"] == "animated"
                    else "六个方块静止，供动画归因对照。")
            mode += ("原网页 CSS 动画和过渡均关闭。每次切换完成脚本应答后，间隔约 200 ms 读取两次"
                     "动画时钟、计算样式和视口几何。额外两次脚本采样计入 CPU。"
                     "样式变化不能证明已呈现到屏幕。CPU 百分比按单核为 100% 计算。")
        introduction = (f"{mode}响应体 SHA-256 为 `{fixture['sample']}`。"
                        f"各入口请求次数为 {fixture['requests']}。"
                        "三个 900 × 600 GPUI 窗口分别请求相同的 GitHub 清理片段、内联 CSS、"
                        "双色 PNG 和非执行 JSON 标签。从第一窗开始，按第二、第三、第一窗循环三次。")
    elif no_capture:
        introduction += f"三站 loadURL 全部完成后等候 {settle_ms} ms 再安装检查点。"
    timing = ("不调用 capturePage，只核验文档和脚本结果，不测量新画面何时可读。"
              if no_capture else
              "截图时间从请求切换算起，包含同一次脚本核验、IPC、capturePage 和约 16 ms 轮询间隔，"
              "以识别本次重显的新颜色为准。不能等同于屏幕呈现或全部图片解码完成。")
    lines = [
        title, "",
        *comparison_note(single),
        introduction +
        "目标每步约 650 ms，超过时等本步核验完成再继续。最后全隐藏 5 秒，重新显示三窗。"
        "阶段读数包含上一标记后的等候。九次切换 CPU 从单窗可见的标记算至最后一次切换取样。"
        "脚本时间包含草稿和图片信息读取。" + timing, "",
        "每次启动先汇总各段，再按启动计算中位数与配对差。驻留为私有工作集，"
        "最高值来自各次切换标记取样。CPU 为整树累计处理器时间。", "",
        "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|",
    ]

    def add(phase, name, key, scale=1, *, host_only=False):
        _, _, new, old, diff = metric_cells(pairs, key, scale)
        if single and host_only:
            old = diff = "–"
        lines.append(f"| {phase} | {name} | {old} | {new} | {diff} |")

    for phase, title in (("first", "首圈三次"), ("repeat", "后六次"), ("switch", "九次切换")):
        add(title, "脚本应答中位 ms", phase + ".script_ms")
        add(title, "脚本应答最慢 ms", phase + ".max_script_ms")
        if fixture and fixture.get("particles"):
            add(title, "实际区间 ms", phase + ".elapsed_ms")
            add(title, "整树 CPU %", phase + ".cpu_percent")
            add(title, "每次样式变化方块数中位", phase + ".changed")
        if not no_capture:
            add(title, "新色块中位 ms", phase + ".pixel_ms")
            add(title, "新色块最慢 ms", phase + ".max_pixel_ms")
        for key, name in (("cpu_ms", "整树 CPU ms"),
                          ("median_working", "整树驻留中位 MiB"), ("max_working", "整树驻留最高 MiB")):
            add(title, name, phase + "." + key, MIB if key.endswith("working") else 1)
        add(title, "宿主 CPU ms", phase + ".host_cpu_ms", host_only=True)
        add(title, "渲染器合计 CPU ms", phase + ".renderer_cpu_ms")
    for phase, title in (("ready", "三窗显示"), ("single", "仅 GitHub 可见"),
                         ("cold", "全隐藏五秒"), ("awake", "长隐藏恢复")):
        for key, name in (("working", "整树驻留"), ("host_working", "宿主驻留"),
                          ("renderer_working", "渲染器合计驻留"), ("private", "整树专用提交")):
            add(title, name + " MiB", phase + "." + key, MIB, host_only=key == "host_working")
        add(title, "整树 CPU ms", phase + ".cpu_ms")
        add(title, "宿主 CPU ms", phase + ".host_cpu_ms", host_only=True)
        add(title, "渲染器合计 CPU ms", phase + ".renderer_cpu_ms")
    if not no_capture:
        add("长隐藏恢复", "三窗新色块应答 ms", "awake.all_pixels_ms")
    add("全程", "Job CPU ms", "job.cpu_ms")
    add("全程", "同时提交峰值 MiB", "job.peak_commit_bytes", MIB)
    return "\n".join(lines) + "\n"


def verify_requests(counts, started):
    if counts != dict.fromkeys(FIXED_PATHS, started):
        raise ValueError(f"每窗应只请求一次固定样本，启动 {started} 次，实际 {counts}")


def run_fixed(args):
    from renderer_table import respond

    particles = getattr(args, "particles", None)
    sample, meta = particle_sample(particles) if particles else fixed_sample(args.disable_css_animations)
    folder = TARGET / (args.label + "-inputs")
    folder.mkdir(parents=True)
    app = folder / "fixed.js"
    counts = dict.fromkeys(FIXED_PATHS, 0)
    lock = Lock()

    class Local(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path not in counts:
                return self.send_error(404)
            with lock:
                counts[self.path] += 1
            respond(self, "text/html; charset=utf-8", sample)

    started = 0

    def metadata():
        with lock:
            verify_requests(counts, started)
            return dict(meta, requests=counts.copy())

    def capture(phase, rows, output):
        nonlocal started
        if phase == "ready":
            started += 1
        current = metadata()
        observe(phase, rows, output, fixed_urls=urls, no_capture=args.no_capture)
        if phase == "ready":
            rows[phase]["fixture"] = current
        if particles and phase in STEPS:
            rows[phase]["particles"] = check_particles(output, phase, particles)
        if particles and phase == "awake":
            steps = list(STEPS)
            for name, group, start in (("first", steps[:3], "single"), ("repeat", steps[3:], steps[2]),
                                       ("switch", steps, "single")):
                elapsed = rows[group[-1]]["job"]["elapsed_ms"] - rows[start]["job"]["elapsed_ms"]
                if elapsed <= 0:
                    raise ValueError("切换区间时钟异常")
                rows[name].update(elapsed_ms=elapsed, cpu_percent=100 * rows[name]["cpu_ms"] / elapsed,
                                  changed=median(rows[s]["particles"]["changed"] for s in group))

    def summary(pairs, graphical):
        if started != args.rounds * 2:
            raise ValueError("固定三窗样本启动次数不足")
        return report(pairs, graphical, fixture=metadata(), no_capture=args.no_capture)

    with ThreadingHTTPServer(("127.0.0.1", 0), Local) as server:
        urls = [f"http://127.0.0.1:{server.server_port}{path}" for path in FIXED_PATHS]
        source = fixed_app(urls)
        if particles:
            source = particle_app(source)
        elif args.no_capture:
            source = without_capture(source)
        app.write_text(source, encoding="utf8")
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            run(args, app=app, stages=STAGES, observe=capture, summarize=summary)
        finally:
            server.shutdown()
            worker.join(3)
            meta["requests"] = counts
            (folder / "fixture.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=4)
    parser.add_argument("--label", required=True, type=label)
    parser.add_argument("--fixed-github", action="store_true", help="三窗使用同一份固定 GitHub 清理样本")
    parser.add_argument("--no-capture", action="store_true", help="不调用截图接口，保留文档和脚本核验")
    parser.add_argument("--settle-ms", type=int, default=3000,
                        help="真实三站无截图模式下，全部 loadURL 完成后等候 3000 到 8000 ms")
    parser.add_argument("--particles", choices=("animated", "static"),
                        help="固定网页无截图专项，背景静止，六个方块播放动画或静止")
    parser.add_argument("--disable-css-animations", action="store_true",
                        help="仅在固定样本上禁用 CSS 动画和过渡，用于归因")
    graphical_baseline_option(parser)
    args = parser.parse_args()
    if args.settle_ms != 3000 and (args.fixed_github or not args.no_capture or not 3000 <= args.settle_ms <= 8000):
        parser.error("--settle-ms 只支持真实三站 --no-capture，范围为 3000 到 8000")
    if args.particles and (not args.fixed_github or not args.no_capture or args.disable_css_animations):
        parser.error("--particles 要求 --fixed-github --no-capture，背景动画自动关闭，请勿另加 --disable-css-animations")
    if args.disable_css_animations and not args.fixed_github:
        parser.error("--disable-css-animations 仅用于 --fixed-github")
    if os.name != "nt":
        parser.error("需要 Windows Job 和 GPUI 图形窗口")
    if args.fixed_github:
        return run_fixed(args)
    app = APP
    if args.no_capture:
        app = TARGET / (args.label + "-inputs") / "no-capture.js"
        app.parent.mkdir(parents=True)
        script = live_without_capture(APP.read_text(encoding="utf8"), args.settle_ms)
        app.write_text(script, encoding="utf8")
    run(args, app=app, stages=STAGES, observe=partial(observe, no_capture=args.no_capture),
        summarize=partial(report, no_capture=args.no_capture, settle_ms=args.settle_ms))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"三窗连续切换测试失败，{error}") from None
