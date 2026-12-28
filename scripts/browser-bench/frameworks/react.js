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
  const app = ReactDOM.createRoot(root);
  const render = items => ReactDOM.flushSync(() => app.render(h(List, { items })));
  render(rows);
  return render;
}
