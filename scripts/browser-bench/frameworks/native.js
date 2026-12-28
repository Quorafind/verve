function mount(root, rows, click) {
  const list = document.createElement('section');
  const elements = [];
  function patch(el, row) {
    el.className = row.css;
    el.style.width = row.width + 'px';
    el.lastElementChild.textContent = row.text;
  }
  for (const row of rows) {
    const el = document.createElement('div');
    el.setAttribute('data-id', String(row.id));
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = '+';
    button.addEventListener('click', () => click(row.id));
    el.appendChild(button);
    el.appendChild(document.createElement('span'));
    patch(el, row);
    elements.push(el);
    list.appendChild(el);
  }
  root.appendChild(list);
  return (next, changes) => {
    for (const id of changes) patch(elements[id], next[id]);
  };
}
