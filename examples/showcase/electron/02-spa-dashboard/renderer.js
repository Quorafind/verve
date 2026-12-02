const $ = (id) => document.getElementById(id);

const TAGS = ['runtime', 'layout', 'gpui', 'ipc', 'node-api'];
let nextId = 1;
const state = {
  filter: 'all',
  query: '',
  theme: 'dark',
  tasks: [
    { id: nextId++, title: 'Verify drop-in Electron 39 BrowserWindow & preload', tag: 'ipc', done: true },
    { id: nextId++, title: 'Benchmark CSS custom properties theme switch', tag: 'layout', done: false },
    { id: nextId++, title: 'Scroll 2,000 rows smoothly on GPUI backend', tag: 'gpui', done: false },
    { id: nextId++, title: 'Run TypeScript scripts directly with verve CLI', tag: 'runtime', done: true },
    { id: nextId++, title: 'Test Node 22 HTTP / Fetch / Streams compatibility', tag: 'node-api', done: false },
  ],
};

function render() {
  const t0 = performance.now();
  const q = state.query.trim().toLowerCase();
  const visible = state.tasks.filter((t) => {
    if (state.filter === 'open' && t.done) return false;
    if (state.filter === 'done' && !t.done) return false;
    if (q && !t.title.toLowerCase().includes(q) && !t.tag.includes(q)) return false;
    return true;
  });

  const list = $('task-list');
  const frag = document.createDocumentFragment();
  for (const task of visible) {
    const li = document.createElement('li');
    li.className = task.done ? 'task-item done' : 'task-item';

    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.checked = task.done;
    cb.addEventListener('change', () => {
      task.done = cb.checked;
      render();
    });

    const title = document.createElement('span');
    title.className = 'title';
    title.textContent = task.title;

    const tag = document.createElement('span');
    tag.className = 'tag';
    tag.textContent = task.tag;

    const del = document.createElement('button');
    del.className = 'del-btn';
    del.type = 'button';
    del.textContent = '×';
    del.addEventListener('click', () => {
      state.tasks = state.tasks.filter((item) => item.id !== task.id);
      render();
    });

    li.append(cb, title, tag, del);
    frag.append(li);
  }
  list.replaceChildren(frag);

  const doneCount = state.tasks.filter((t) => t.done).length;
  $('cnt-all').textContent = String(state.tasks.length);
  $('cnt-open').textContent = String(state.tasks.length - doneCount);
  $('cnt-done').textContent = String(doneCount);
  $('visible-count').textContent = String(visible.length);

  // Force style + layout measurement to reflect real frame cost.
  const height = list.getBoundingClientRect().height;
  const elapsed = performance.now() - t0;
  $('render-ms').textContent = `${elapsed.toFixed(2)} ms`;
  return { visible: visible.length, height: Math.round(height), renderMs: Number(elapsed.toFixed(2)) };
}

function toggleTheme() {
  const t0 = performance.now();
  state.theme = state.theme === 'dark' ? 'light' : 'dark';
  document.documentElement.setAttribute('data-theme', state.theme);
  const bg = getComputedStyle(document.body).backgroundColor;
  const elapsed = performance.now() - t0;
  $('theme-ms').textContent = `${elapsed.toFixed(2)} ms`;
  return { theme: state.theme, bg, themeMs: Number(elapsed.toFixed(2)) };
}

$('filters').addEventListener('click', (event) => {
  const btn = event.target.closest('button[data-filter]');
  if (!btn) return;
  state.filter = btn.dataset.filter;
  for (const el of document.querySelectorAll('.nav-btn')) {
    el.classList.toggle('active', el === btn);
  }
  render();
});

$('search').addEventListener('input', (event) => {
  state.query = event.target.value;
  render();
});

$('add-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const title = $('new-title').value.trim();
  if (!title) return;
  state.tasks.unshift({ id: nextId++, title, tag: TAGS[nextId % TAGS.length], done: false });
  $('new-title').value = '';
  render();
});

$('theme-toggle').addEventListener('click', () => toggleTheme());

$('stress-add').addEventListener('click', () => {
  for (let i = 0; i < 100; i += 1) {
    state.tasks.push({
      id: nextId++,
      title: `Task #${nextId} — incremental DOM & CSS variable restyle`,
      tag: TAGS[i % TAGS.length],
      done: i % 3 === 0,
    });
  }
  render();
});

window.dashboard.boot().then(async (info) => {
  const initial = render();
  if (info.autoExit) {
    for (let i = 0; i < 100; i += 1) {
      state.tasks.push({ id: nextId++, title: `Auto task ${i}`, tag: TAGS[i % TAGS.length], done: i % 2 === 0 });
    }
    const afterAdd = render();
    const themeSwitch = toggleTheme();
    state.query = 'task 5';
    const filtered = render();
    await window.dashboard.report({
      scenario: '02-spa-dashboard',
      runtime: info.runtime,
      initial,
      afterAdd,
      themeSwitch,
      filtered,
      ok: afterAdd.visible === 105 && filtered.visible > 0,
    });
  }
});
