import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';

const browser = process.argv[2] || process.env.VERVE_BROWSER_EXE || 'verve-browser';
const examples = {
  '01-trail-guide'() {
    const route = document.querySelector('#route');
    const path = route.getAttribute('d');
    const marker = document.querySelector('#marker');
    const first = marker.getAttribute('cx');
    document.querySelector('#ridge').click();
    check(route.getAttribute('d') !== path, 'ridge path');
    check(document.querySelector('#distance').textContent === '7.8 km', 'ridge length');
    document.querySelector('#next').click();
    check(marker.getAttribute('cx') !== first, 'marker position');
    check(document.querySelector('#place').textContent === 'Wind gap', 'next stop');
    document.querySelector('#lake').click();
    check(route.getAttribute('d') === path && marker.getAttribute('cx') === first, 'reset route');
    document.querySelector('#previous').click();
    check(document.querySelector('#place').textContent === 'Boat house', 'wrap to last stop');
  },
  '02-pixel-loom'() {
    const ctx = document.querySelector('canvas').getContext('2d');
    const pixel = (x) => Array.from(ctx.getImageData(x, 16, 1, 1).data).join(',');
    const first = pixel(16);
    const last = pixel(240);
    document.querySelector('#sky').click();
    document.querySelector('#stitch').click();
    check(pixel(16) !== first && pixel(16) === pixel(240), 'paired stitches');
    document.querySelector('#undo').click();
    check(pixel(16) === first && pixel(240) === last, 'undo both pixels');
    document.querySelector('#mirror').click();
    document.querySelector('#stitch').click();
    check(pixel(16) !== first && pixel(240) === last, 'single stitch');
    document.querySelector('#reset').click();
    check(pixel(16) === first && pixel(240) === last, 'restore pattern');
  },
};

// 与浏览器集成测试相同，直接导航到自包含文档，不开放 file:// 或监听端口。
let passed = 0;
for (const [name, exercise] of Object.entries(examples)) {
  const source = readFileSync(new URL('./' + name + '/index.html', import.meta.url), 'utf8');
  const smoke = `<script>
    function check(ok, step) {
      if (!ok) { document.title = 'Failed: ' + step; throw new Error(step); }
    }
    const tests = { ${exercise} };
    tests['${name}']();
    document.title = 'Passed: ${name}';
  </script>`;
  const page = source.replace('</body>', () => smoke + '</body>');
  const { status, stdout, stderr, error } = spawnSync(browser,
    ['--check', 'data:text/html,' + encodeURIComponent(page), '--timeout', '10'],
    { encoding: 'utf8', timeout: 20000 });
  const title = stdout?.match(/title="([^"]*)"/)?.[1];
  if (status === 0 && title === 'Passed: ' + name) {
    console.log(title);
    passed++;
  } else {
    console.error(name, error?.message || stderr?.slice(-350) || title || 'No report');
  }
}
console.log(`${passed}/${Object.keys(examples).length} browser examples passed.`);
if (passed !== Object.keys(examples).length) process.exitCode = 1;
