"""固定脚本图。两次导航均从同一回环目录取原始字节，不依赖网络或宿主状态。"""

EXPECTED_TEXT = "Modules 4 / 1515574"
EXPECTED_TITLE = EXPECTED_TEXT

_HTML = """<!doctype html><meta charset="utf-8"><title>Pending</title>
<style>
body{margin:0;padding:64px;background:#f3f6fc;color:#152849;font:24px Arial}
h1{margin:24px 0;font-size:44px}
#meter{height:36px;width:0;background:#15795e}
</style>
<body>
<p>Classic / dependency / entry / dynamic</p>
<h1 id="result">Pending</h1><div id="meter"></div>
<script src="./classic.js"></script>
<script type="module" src="./entry.js"></script>
</body>"""

# 每个阶段按相同分组生成不同的函数体和直接调用点。避免用同一函数的多个闭包
# 共享编译结果，也避免把短函数全部放入一个高度多态的调用点。
CALLS = (48, 192, 384, 1536)
GROUP_SIZE = 24
ARRAY_LENGTH = 48


def _transform(index: int) -> str:
    salt = 101 + index * 17
    shift = 1 + index % 11
    factor = 3 + 2 * (index % 13)
    kind = index % 4
    if kind == 0:
        body = f"return ((x ^ {salt}) * {factor} + row.bias) & 0xffffff;"
    elif kind == 1:
        body = f"""const amount = (row.id + {salt}) & 255;
    if (row.id & {1 << (index % 7)}) return (x + amount) & 0xffffff;
    return (x ^ (amount << {shift})) & 0xffffff;"""
    elif kind == 2:
        body = f"""row.bias = (row.bias * {factor} + {salt} + row.id) & 65535;
    return (((x << {shift}) | (x >>> {24 - shift})) ^ row.bias) & 0xffffff;"""
    else:
        body = f"""const data = row.data;
    let sum = {salt};
    for (let k = 0; k < data.length; ++k) {{
      sum += (data[k] ^ row.bias) * {factor};
    }}
    return (x + sum) & 0xffffff;"""
    return f"""  function transform{index}(x, row) {{
    {body}
  }}"""


def _work(stage: int) -> str:
    code = ["""function work(x) {
  const row = {id: 0, bias: 11, data: []};""",
            f"  for (let i = 0; i < {ARRAY_LENGTH}; ++i) row.data.push(i * 37 + {stage});"]
    for group, calls in enumerate(CALLS):
        start = ((stage - 1) * len(CALLS) + group) * GROUP_SIZE
        indices = range(start, start + GROUP_SIZE)
        code.extend(_transform(index) for index in indices)
        code.append(f"  for (let n = 0; n < {calls}; ++n) {{")
        code.append("    row.id = n;")
        code.extend(f"    x = transform{index}(x, row);" for index in indices)
        code.append("  }")
    code.append("  return x;\n}")
    return "\n".join(code)


# 每段从前一段的结果继续。执行顺序错误或重复执行时永久撤销成功状态。
_CLASSIC = """(function () {
WORK
  if (globalThis.moduleProbe) {
    globalThis.moduleProbe.fail();
    return;
  }
  const result = document.getElementById("result");
  const meter = document.getElementById("meter");
  let count = 0;
  let value = 173;
  function fail() {
    count = -1;
    meter.style.width = "0px";
    result.textContent = "Failed";
    document.title = "Failed";
  }
  function step(stage, previous, compute) {
    if (stage !== count + 1 || previous !== value) return fail();
    value = compute(value);
    count = stage;
    meter.style.width = (count * 192) + "px";
    const label = "Modules " + count + " / " + value;
    result.textContent = label;
    if (count === 4) document.title = result.textContent;
    return value;
  }
  const probe = globalThis.moduleProbe = { step, fail };
  probe.classic = step(1, value, work);
})();"""

_DEPENDENCY = """WORK
const probe = globalThis.moduleProbe;
export const dependency = probe.step(2, probe.classic, work);"""

_ENTRY = """import { dependency } from "./dependency.js";
WORK
const probe = globalThis.moduleProbe;
probe.entry = probe.step(3, dependency, work);
if (probe.entry !== undefined) {
  const script = document.createElement("script");
  script.src = "./dynamic.js";
  script.onerror = probe.fail;
  document.body.appendChild(script);
}"""

_DYNAMIC = """(function () {
WORK
  const probe = globalThis.moduleProbe;
  probe.step(4, probe.entry, work);
})();"""


def pages() -> dict[str, tuple[str, bytes]]:
    """键相对于随机回环前缀，入口为 1。服务端应为每项发送 Cache-Control: no-store。"""
    scripts = {"classic.js": _CLASSIC, "dependency.js": _DEPENDENCY,
               "entry.js": _ENTRY, "dynamic.js": _DYNAMIC}
    return {"1": ("text/html; charset=utf-8", _HTML.encode()),
            **{name: ("text/javascript; charset=utf-8", source.replace("WORK", _work(stage)).encode())
               for stage, (name, source) in enumerate(scripts.items(), 1)}}


def verify_requests(counts: dict[str, int]) -> None:
    """请求数与每次访问的最终标题分别校验，防止只下载未执行。"""
    if dict(counts) != dict.fromkeys(pages(), 2):
        raise ValueError("两次访问应各请求一次文档、经典脚本、模块入口、依赖和动态脚本")
