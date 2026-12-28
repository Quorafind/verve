"""只检查内存中的固定资源和合成 DOM。无窗口、无网络。"""

import json
import re
import shutil
import subprocess
import unittest

import renderer_module_fixture as fixture


class ModuleFixtureTests(unittest.TestCase):
    def test_graph_and_two_visit_counts(self):
        assets = fixture.pages()
        self.assertEqual(assets, fixture.pages())
        self.assertEqual(set(assets), {"1", "classic.js", "entry.js", "dependency.js", "dynamic.js"})
        for name, (mime, body) in assets.items():
            self.assertTrue(mime.startswith("text/html" if name == "1" else "text/javascript"))
            self.assertNotIn(b"://", body)
        html = assets["1"][1]
        self.assertEqual(html.count(b"<script "), 2)
        self.assertLess(html.index(b'src="./classic.js"'), html.index(b'type="module" src="./entry.js"'))
        counts = dict.fromkeys(assets, 2)
        fixture.verify_requests(counts)
        for bad in ({}, dict(counts, unknown=1), {**counts, "dependency.js": 1},
                    {**counts, "dynamic.js": 3}):
            with self.assertRaises(ValueError):
                fixture.verify_requests(bad)

    def test_distinct_functions_and_call_counts(self):
        bodies = set()
        for stage, name in enumerate(("classic.js", "dependency.js", "entry.js", "dynamic.js")):
            source = fixture.pages()[name][1].decode()
            functions = re.findall(r"function transform(\d+)\(x, row\) \{(.*?)\n  \}", source, re.S)
            self.assertEqual(len(functions), 96)
            bodies.update(body for _, body in functions)
            groups = re.findall(r"for \(let n = 0; n < (\d+); \+\+n\) \{(.*?)\n  \}", source, re.S)
            self.assertEqual([int(count) for count, _ in groups], [48, 192, 384, 1536])
            for group, (_, body) in enumerate(groups):
                start = stage * 96 + group * 24
                self.assertEqual([int(i) for i in re.findall(r"x = transform(\d+)\(x, row\)", body)],
                                 list(range(start, start + 24)))
        self.assertEqual(len(bodies), 384)

    def test_integer_reference(self):
        value = 173
        for stage in range(4):
            bias = 11
            data = [i * 37 + stage + 1 for i in range(48)]
            for group, count in enumerate((48, 192, 384, 1536)):
                start = stage * 96 + group * 24
                for row in range(count):
                    for index in range(start, start + 24):
                        salt = 101 + index * 17
                        shift = 1 + index % 11
                        factor = 3 + 2 * (index % 13)
                        if index % 4 == 0:
                            value = (value ^ salt) * factor + bias
                        elif index % 4 == 1:
                            amount = (row + salt) % 256
                            if row & (1 << (index % 7)):
                                value += amount
                            else:
                                value ^= amount * (1 << shift)
                        elif index % 4 == 2:
                            bias = (bias * factor + salt + row) % 65536
                            high, low = divmod(value, 1 << (24 - shift))
                            value = (low * (1 << shift) + high) ^ bias
                        else:
                            value += salt + factor * sum(item ^ bias for item in data)
                        value %= 1 << 24
        self.assertEqual(fixture.EXPECTED_TITLE, f"Modules 4 / {value}")
        self.assertEqual(fixture.EXPECTED_TEXT, fixture.EXPECTED_TITLE)

    @unittest.skipUnless(shutil.which("node"), "本地无 Node，跳过合成 DOM 执行")
    def test_execution_missing_and_duplicate_stages(self):
        # vm 的模块链接器只允许上述内存字典中的依赖，动态脚本同样不进行真实请求。
        harness = """
const assert = require("node:assert/strict");
const vm = require("node:vm");
const {scripts, title, text} = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
async function run(repeat, omit) {
  const result = {textContent:"Pending"}, meter = {style:{}}, pending = [];
  const document = {
    title:"Pending",
    getElementById: id => ({result, meter})[id],
    createElement: tag => { assert.equal(tag, "script"); return {}; },
    body: {appendChild: script => pending.push(script)}
  };
  const context = vm.createContext({document});
  const classic = () => vm.runInContext(scripts["classic.js"], context);
  const dependency = new vm.SourceTextModule(
    omit === "dependency" ? "export const dependency = 0;" : scripts["dependency.js"], {context}
  );
  const evaluate = async name => {
    const mod = new vm.SourceTextModule(scripts[name], {context});
    await mod.link(path => {
      assert.equal(path, "./dependency.js");
      return dependency;
    });
    await mod.evaluate();
  };
  if (omit !== "classic") classic();
  if (omit === "classic") await assert.rejects(evaluate("entry.js"));
  else if (omit !== "entry") await evaluate("entry.js");
  if (omit) {
    assert.notEqual(document.title, title);
    assert.notEqual(result.textContent, text);
    assert.equal(pending.length, omit === "dynamic" ? 1 : 0);
    return;
  }
  assert.equal(pending.length, 1);
  assert.equal(pending[0].src, "./dynamic.js");
  assert.notEqual(document.title, title);
  const dynamic = () => vm.runInContext(scripts["dynamic.js"], context);
  dynamic();
  assert.equal(result.textContent, text);
  assert.equal(document.title, title);
  assert.equal(meter.style.width, "768px");
  if (repeat === "classic") classic();
  if (repeat === "dynamic") dynamic();
  if (repeat === "dependency") await evaluate("dependency.js");
  if (repeat === "entry") await evaluate("entry.js");
  assert.equal(document.title, "Failed");
  assert.equal(result.textContent, "Failed");
  assert.equal(meter.style.width, "0px");
  assert.equal(pending.length, 1);
}
(async () => {
  for (const name of ["classic","dependency","entry","dynamic"]) {
    await run(name, null);
    await run(null, name);
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
"""
        scripts = {name: body.decode() for name, (_, body) in fixture.pages().items() if name != "1"}
        data = dict(scripts=scripts, title=fixture.EXPECTED_TITLE, text=fixture.EXPECTED_TEXT)
        subprocess.run(["node", "--experimental-vm-modules", "-e", harness],
                       input=json.dumps(data), text=True, check=True, timeout=20)


if __name__ == "__main__":
    unittest.main()
