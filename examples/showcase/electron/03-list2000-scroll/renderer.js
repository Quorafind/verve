const $ = (id) => document.getElementById(id);
const ROW_COUNT = 2000;
const STATUSES = ['ready', 'cached', 'painted', 'verified'];

function buildRows() {
  const t0 = performance.now();
  const frag = document.createDocumentFragment();
  for (let i = 0; i < ROW_COUNT; i += 1) {
    const row = document.createElement('div');
    row.className = 'row';

    const id = document.createElement('span');
    id.className = 'row-id';
    id.textContent = `#${String(i + 1).padStart(4, '0')}`;

    const name = document.createElement('span');
    name.className = 'row-name';
    name.textContent = `Document entry ${i + 1} — incremental layout and GPUI display list`;

    const badge = document.createElement('span');
    badge.className = 'row-status';
    badge.textContent = STATUSES[i % STATUSES.length];

    row.append(id, name, badge);
    frag.append(row);
  }
  $('rows').append(frag);
  const scrollHeight = $('viewport').scrollHeight;
  const elapsed = performance.now() - t0;
  $('build-ms').textContent = `${elapsed.toFixed(1)} ms`;
  $('scroll-h').textContent = `${scrollHeight} px`;
  return { rows: ROW_COUNT, scrollHeight, buildMs: Number(elapsed.toFixed(1)) };
}

let frameCount = 0;
let lastFpsTick = performance.now();
function trackFps(now) {
  frameCount += 1;
  if (now - lastFpsTick >= 500) {
    const fps = (frameCount * 1000) / (now - lastFpsTick);
    $('fps').textContent = `${Math.round(fps)} fps`;
    frameCount = 0;
    lastFpsTick = now;
  }
  requestAnimationFrame(trackFps);
}

$('viewport').addEventListener('scroll', () => {
  $('scroll-y').textContent = `${Math.round($('viewport').scrollTop)} px`;
});

let scrolling = false;
function startAutoScroll(steps, onDone) {
  if (scrolling) return;
  scrolling = true;
  const vp = $('viewport');
  let step = 0;
  function tick() {
    step += 1;
    vp.scrollTop = Math.min(vp.scrollHeight - vp.clientHeight, step * 180);
    $('scroll-y').textContent = `${Math.round(vp.scrollTop)} px`;
    if (step < steps) {
      requestAnimationFrame(tick);
    } else {
      scrolling = false;
      if (onDone) onDone(Math.round(vp.scrollTop));
    }
  }
  requestAnimationFrame(tick);
}

$('auto-scroll').addEventListener('click', () => startAutoScroll(60));

window.listApp.boot().then((info) => {
  const built = buildRows();
  requestAnimationFrame(trackFps);
  if (info.autoExit) {
    startAutoScroll(12, (finalScrollTop) => {
      window.listApp.report({
        scenario: '03-list2000-scroll',
        runtime: info.runtime,
        ...built,
        finalScrollTop,
        ok: built.scrollHeight === ROW_COUNT * 29 && finalScrollTop > 0,
      });
    });
  }
});
