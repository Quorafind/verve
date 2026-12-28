function mount(root, rows, click) {
  const { createApp, h, shallowRef, nextTick } = Vue;
  const items = shallowRef(rows);
  const Row = {
    props: ['row'],
    setup(props) {
      return () => {
        const row = props.row;
        return h('div', { class: row.css, 'data-id': String(row.id), style: { width: row.width + 'px' } }, [
          h('button', { type: 'button', onClick: () => click(row.id) }, '+'),
          h('span', null, row.text)
        ]);
      };
    }
  };
  createApp({
    setup() {
      return () => h('section', null, items.value.map(row => h(Row, { key: row.id, row })));
    }
  }).mount(root);
  return next => { items.value = next; return nextTick(); };
}
