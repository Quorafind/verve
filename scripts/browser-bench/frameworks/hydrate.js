// 仅抽查首、中、末行，避免在计时前给整棵树创建 JS 包装对象。
function captureSSR(root, count, check) {
  const list = root.firstElementChild;
  check(list && list.children.length === count, 'ssr-size');
  const sample = [0, Math.floor(count / 2), count - 1].map(i => {
    const row = list.children[i];
    const button = row.firstElementChild, label = row.lastElementChild;
    check(button && label && button !== label && label.firstChild, 'ssr-row-' + i);
    return { i, row, button, label, text: label.firstChild };
  });
  return () => {
    check(root.firstElementChild === list, 'hydrated-list');
    for (const { i, row, button, label, text } of sample) {
      check(list.children[i] === row && row.firstElementChild === button &&
            row.lastElementChild === label && label.firstChild === text, 'hydrated-row-' + i);
    }
  };
}

let recoveries = 0;
function mount(root, rows, click) {
  const h = React.createElement;
  const Row = React.memo(function Row({ row }) {
    return h('div', { className: row.css, 'data-id': String(row.id), style: { width: row.width + 'px' } },
      h('button', { type: 'button', onClick: () => click(row.id) }, '+'),
      h('span', null, row.text));
  });
  function List({ items }) {
    return h('section', null, items.map(row => h(Row, { key: row.id, row })));
  }
  let committed;
  const ready = new Promise(resolve => { committed = resolve; });
  function App({ items }) {
    React.useLayoutEffect(() => { committed(); }, []);
    return h(List, { items });
  }
  const app = ReactDOM.hydrateRoot(root, h(App, { items: rows }), {
    onRecoverableError(error) {
      recoveries++;
      console.error(error);
    }
  });
  return ready.then(() => items => ReactDOM.flushSync(() => app.render(h(App, { items }))));
}
