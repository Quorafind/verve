// 四种运行方式共用数据、点击序列、布局断言及计时边界。
async function exercise(kind, mount, packageMs, count, rounds, batch) {
  const now = () => performance.now();
  const root = document.getElementById('root');
  const banner = document.getElementById('status');
  const check = (ok, tag) => { if (!ok) throw new Error(tag); };
  const elapsed = { mount: 0, initialLayout: 0, dispatch: 0, model: 0, update: 0, layout: 0, verify: 0 };
  const begin = now();
  let rows = Array.from({ length: count }, (_, id) => makeRow(id, 0));
  let clicks = 0, selected = -1, checksum = 0, widthSum = 0;
  const onClick = id => { clicks++; selected = id; };
  let t = now();
  const update = mount(root, rows, onClick);
  elapsed.mount = now() - t;
  t = now();
  const list = root.firstElementChild;
  check(list.children.length === count && list.offsetHeight === count * 24, 'mount-size');
  check(list.firstElementChild.offsetWidth === 160, 'mount-width');
  elapsed.initialLayout = now() - t;
  const elements = Array.from(list.children);
  const eachUpdate = [];
  const eachLayout = [];
  for (let step = 0; step < rounds; step++) {
    await new Promise(resolve => requestAnimationFrame(resolve));
    const target = (step * 17 + 3) % count;
    const button = elements[target].firstElementChild;
    selected = -1;
    t = now();
    button.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0 }));
    elapsed.dispatch += now() - t;
    check(clicks === step + 1 && selected === target, 'click-' + step);

    t = now();
    const next = rows.slice(), changes = [];
    for (let j = 0; j < batch; j++) {
      const id = (selected + j * 13) % count;
      next[id] = makeRow(id, rows[id].value + 1);
      changes.push(id);
    }
    rows = next;
    elapsed.model += now() - t;
    t = now();
    await update(rows, changes);
    eachUpdate.push(now() - t);
    t = now();
    const rect = elements[target].getBoundingClientRect();
    const measured = elements[changes[batch - 1]].offsetWidth;
    const height = list.offsetHeight;
    eachLayout.push(now() - t);
    check(Math.abs(rect.width - rows[target].width) < 0.1 && rect.height === 24
          && measured === rows[changes[batch - 1]].width && height === count * 24, 'layout-' + step);
    check(elements[target].lastElementChild.textContent === rows[target].text, 'value-' + step);
    widthSum += rect.width + measured;
  }

  t = now();
  check(list.children.length === count && root.firstElementChild === list, 'stable-list');
  for (const row of rows) {
    const el = list.children[row.id];
    check(el === elements[row.id] && el.children.length === 2, 'identity-' + row.id);
    check(el.className === row.css && el.getAttribute('data-id') === String(row.id), 'attr-' + row.id);
    check(el.lastElementChild.textContent === row.text && el.offsetWidth === row.width, 'final-' + row.id);
    checksum += (row.id + 1) * row.value;
  }
  elapsed.verify = now() - t;
  const sum = arr => arr.reduce((a, b) => a + b, 0);
  elapsed.update = sum(eachUpdate);
  elapsed.layout = sum(eachLayout);
  const p95 = arr => arr.slice().sort((a, b) => a - b)[Math.ceil(arr.length * 0.95) - 1];
  const metrics = [packageMs, ...Object.values(elapsed), p95(eachUpdate), p95(eachLayout), now() - begin];
  const result = 'PASS ' + kind + ' ' + [count, rounds, batch, clicks, checksum, widthSum,
    ...metrics.map(x => x.toFixed(3))].join(',');
  banner.textContent = result;
  const bounds = banner.getBoundingClientRect();
  check(bounds.top >= 0 && bounds.bottom <= 800 && bounds.width > 0, 'banner');
  document.title = result;
  console.log(result);
}

function makeRow(id, value) {
  return {
    id, value, width: 160 + id % 11 + value * 3,
    text: 'Row ' + id + ' / ' + value, css: value % 2 ? 'row changed' : 'row'
  };
}
