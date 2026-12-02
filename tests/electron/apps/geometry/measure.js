// Everything a script may read of each element with an id, as whole numbers, and the page after it
// was scrolled: the scrolled containers and the page are scrolled here, so that a box between an
// element and its offsetParent has moved. Run by `main.js` under Electron and by the `geometry` test.
function measure() {
  document.getElementById('o1-sc')?.scrollTo(12, 30);
  document.getElementById('o2')?.scrollTo(0, 25);
  document.getElementById('st')?.scrollTo(0, 40);
  document.getElementById('clip')?.scrollTo(9, 11);
  window.scrollTo(0, 40);
  const name = (e) => (e ? e.id || e.tagName : null);
  const read = (e) => ({
    clientTop: e.clientTop, clientLeft: e.clientLeft, clientWidth: e.clientWidth, clientHeight: e.clientHeight,
    offsetTop: e.offsetTop, offsetLeft: e.offsetLeft, offsetWidth: e.offsetWidth, offsetHeight: e.offsetHeight,
    offsetParent: name(e.offsetParent), scrollWidth: e.scrollWidth, scrollHeight: e.scrollHeight,
  });
  const all = [...document.querySelectorAll('[id]')];
  for (const host of [...all]) if (host.shadowRoot) all.push(...host.shadowRoot.querySelectorAll('[id]'));
  const out = Object.fromEntries(all.map((e) => [e.id, read(e)]));
  out.detached = read(document.createElement('div'));
  return out;
}
