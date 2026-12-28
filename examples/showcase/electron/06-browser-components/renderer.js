const studies = [
  ['清晨的雾刚刚散开，灯塔的红漆和第一轮日光用了同一种颜色。',
    ['#DDEACF', '#FF875E', '#99CABA', '#439589', '#13594F', '#102F32']],
  ['白沙反射着午后的阳光。靠近岸边的水，比远处的山更浅。',
    ['#FBEDC7', '#FDB740', '#B4E5DC', '#459FB0', '#175B77', '#163349']],
  ['沿北岬走到尽头，松树、峭壁和潮水在逆光里叠成了三层。',
    ['#B6DDDB', '#FFE0A0', '#88B4BA', '#408094', '#244763', '#182539']],
  ['月亮升过山脊，回港的小船正从银白色的倒影旁经过。',
    ['#596390', '#FFF2BD', '#44527D', '#333C64', '#232944', '#121932']],
  ['太阳落下时，灯塔的影子越来越长，海面只剩一片琥珀色。',
    ['#FFE1B8', '#FA6645', '#F9AE74', '#C87458', '#76414B', '#3D2436']],
  ['雨停了，远处的山和天空之间，重新露出一条细细的轮廓。',
    ['#E1D9ED', '#FFC996', '#B2B2DC', '#747EB8', '#434574', '#242C48']],
];
const byId = (id) => document.getElementById(id);
const print = document.querySelector('svg');
const second = print.cloneNode(true);

function paint(element, colors) {
  for (const part of element.querySelectorAll('[data-color]')) {
    part.setAttribute('fill', colors[part.getAttribute('data-color')]);
  }
  element.querySelector('[data-ink]').setAttribute('stroke', colors[5]);
}

function render({ enabled, number, title, message, hidden, alternate, compare }) {
  const [caption, original] = studies[number];
  const variation = studies[(number + 3) % studies.length][1];
  const colors = alternate ? variation : original;
  document.title = title + ' · Verve 色彩志';
  document.querySelector('h1').textContent = title;
  byId('edition').textContent = 'COASTAL STUDIES    /    0' + (number + 1) + ' — 06';
  byId('caption').textContent = caption;
  byId('controls').hidden = !enabled;
  byId('unavailable').hidden = enabled;
  byId('toggle').textContent = hidden ? '显示横向标签' : '隐藏横向标签';
  byId('message').textContent = message || (enabled
    ? '右键点击窗口组件，或在自定义布局中拖动面板。'
    : '可继续翻阅六幅本地作品。');
  paint(print, colors);
  if (compare) {
    paint(second, alternate ? original : variation);
    if (!second.parentNode) byId('prints').appendChild(second);
  } else {
    second.remove();
  }
  byId('palette').replaceChildren(...colors.map((color) => {
    const item = document.createElement('li');
    const block = document.createElement('div');
    block.style.backgroundColor = color;
    item.append(block, color);
    return item;
  }));
  document.body.dataset.ready = 'yes';
}

byId('customize').onclick = () => window.coast.customize();
byId('toggle').onclick = () => window.coast.toggle();
byId('reset').onclick = () => window.coast.reset();
byId('next').onclick = () => window.coast.next();
window.coast.onUpdate(render);
