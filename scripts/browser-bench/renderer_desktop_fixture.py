"""GPUI 的卡片和图集页，共用 Rune 的布局、进度条和图集就绪条件。"""

import renderer_gallery
from renderer_workload import CARDS, TEMPLATE


BUTTON = """<button aria-label="Loading"
style="position:absolute;left:168px;top:10px;width:128px;height:42px">Loading</button>"""

CONTROLS = """else {
    fetch('done-' + frame + '-' + bar.style.width).then(response => {
      if (response.ok) show(3);
    });
  }
}
const button = document.querySelector('button');
function show(count) {
  const label = 'PageTAB-' + count;
  button.setAttribute('aria-label', label);
  button.textContent = label;
}
function ready() {
  show(0);
  button.addEventListener('click', () => {
    if (clicks >= 2) return;
    show(++clicks);
    if (clicks === 2 && TAB === LAST_PAGE) {
      fetch('go').then(response => {
        if (response.ok) requestAnimationFrame(advance);
      });
    }
  });
}
"""


def fixture(scenario: str, tabs: int) -> tuple[str, dict[str, bytes]]:
    if scenario not in ("cards", "gallery") or type(tabs) is not int or tabs < 1:
        raise ValueError("需要 cards 或 gallery 场景和正整数页数")
    # 保留 Rune 的 advance() 帧计数和宽度公式，只替换完成动作和输入协议。
    prefix, marker, _ = TEMPLATE.partition("else document.title = 'Finished ' + frame;")
    if not marker:
        raise ValueError("Rune 动画模板缺少完成动作")
    html = prefix.replace("</h1>", "</h1>" + BUTTON) + CONTROLS.replace("LAST_PAGE", str(tabs))
    if scenario == "cards":
        return html.replace("CARDS", CARDS) + "ready();\n</script>", {}

    html, images = renderer_gallery.fixture(html + "</script>")
    # 控制台只等待按钮，加载失败时保持不可用，无额外 HTTP 请求。
    success = "if (valid) document.title = 'Page TAB';"
    failure = "fetch('gallery-error-TAB');"
    if success not in html or failure not in html:
        raise ValueError("Rune 图集模板缺少就绪检查")
    html = html.replace(success, "if (valid) { document.title = 'Page TAB'; ready(); }")
    return html.replace(failure, "document.title = 'Gallery failed';"), images
