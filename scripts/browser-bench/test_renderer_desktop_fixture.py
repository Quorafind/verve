"""仅用合成 DOM 和请求队列验证测试页，不打开窗口或连接网络。"""

import shutil
import subprocess
import unittest

import renderer_gallery
from renderer_desktop_fixture import fixture
from renderer_workload import CARDS


class FixtureTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.cards, cls.empty = fixture("cards", 4)
        cls.gallery, cls.images = fixture("gallery", 4)

    def test_layout_and_local_assets(self):
        self.assertIn(CARDS, self.cards)
        self.assertFalse(self.empty)
        self.assertEqual(self.gallery.count("<img "), 9)
        self.assertEqual(set(self.images), {tile[0] for tile in renderer_gallery.TILES})
        for name, data in self.images.items():
            self.assertIn(f'src="{name}"', self.gallery)
            self.assertTrue(data.startswith(b"\x89PNG\r\n\x1a\n"))
        for html in (self.cards, self.gallery):
            self.assertEqual(html.count("<button "), 1)
            self.assertEqual(html.count("fetch("), 2)
            self.assertIn("TAB === 4", html)
            self.assertNotIn("://", html)
        self.assertIn("TAB === 1", fixture("cards", 1)[0])

    def test_invalid_inputs(self):
        for args in (("other", 2), ("gallery", 0), ("cards", True)):
            with self.assertRaises(ValueError):
                fixture(*args)

    @unittest.skipUnless(shutil.which("node"), "需要本地 Node 执行页面脚本")
    def test_click_sequence_and_gallery_gate(self):
        harness = """
const assert = require('node:assert/strict');
const images = Array.from({length: 9}, () => ({
  complete: true, naturalWidth: 292, naturalHeight: 200
}));
images[8].complete = false;
const frames = [], timers = [], requests = [];
const requestAnimationFrame = fn => frames.push(fn);
const setTimeout = fn => timers.push(fn);
const fetch = path => ({then: fn => requests.push([path, fn])});
const progress = {style: {}};
const target = {
  addEventListener(type, fn) { assert.equal(type, 'click'); this.click = fn; },
  setAttribute(k, v) { this[k] = v; }
};
const document = {
  getElementById: () => progress, querySelector: () => target, querySelectorAll: () => images
};
"""
        verify = """
if (isGallery) {
  assert.equal(target.click, undefined);
  images[8].complete = true;
  images[8].naturalWidth = 291;
  timers.shift()();
  assert.equal(target.click, undefined);
  images[8].naturalWidth = 292;
  images[8].naturalHeight = 199;
  timers.shift()();
  assert.equal(target.click, undefined);
  images[8].naturalHeight = 200;
  timers.shift()();
}
const check = n => assert.equal(target['aria-label'], 'Page' + index + '-' + n);
check(0);
target.click();
check(1);
assert.equal(requests.length, 0);
target.click();
check(2);
assert.equal(frames.length, 0);
if (index === 4) {
  const reply = name => {
    const [path, fn] = requests.shift();
    assert.equal(path, name);
    fn({ok: true});
  };
  reply('go');
  for (let n = 1; n <= 120; ++n) {
    frames.shift()();
    assert.equal(progress.style.width, (64 + n * 4) + 'px');
  }
  check(2);
  reply('done-120-544px');
  check(3);
}
assert.equal(frames.length, 0);
assert.equal(requests.length, 0);
"""
        for html in (self.cards, self.gallery):
            for index in (3, 4):
                source = html.split("<script>")[1].split("</script>")[0].replace("TAB", str(index))
                config = f"const index={index}, isGallery={int(html == self.gallery)};\n"
                subprocess.run(["node", "-"], input=harness + config + source + verify,
                               text=True, check=True, timeout=5)


if __name__ == "__main__":
    unittest.main()
