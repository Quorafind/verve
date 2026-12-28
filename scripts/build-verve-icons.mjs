// Run "node scripts/build-verve-icons.mjs" with ImageMagick 7 + librsvg.
// The outputs are checked in so that ordinary builds need no image tools.
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const icons = new URL('../assets/verve-icons/', import.meta.url);
const source = fileURLToPath(new URL('verve-shape-squircle.svg', icons));
const website = new URL('../website/', import.meta.url);
mkdirSync(new URL('icons/', website), { recursive: true });

// 网站和安装包共用原稿的绿底和红点。静态图与动画都直接复制，避免重新着色。
for (const name of ['shape-squircle', 'intro-short', 'loading', 'bw-mark-black', 'bw-mark-white', 'line-framed']) {
  const file = `verve-${name}.svg`;
  const output = name === 'shape-squircle' ? 'favicon.svg' : `icons/${file}`;
  copyFileSync(new URL(file, icons), new URL(output, website));
}
if (process.argv.includes('--web-svg-only')) process.exit(0);

function render (args, input) {
  return execFileSync('magick', [...args, '-strip', '-depth', '8', 'PNG32:-'], {
    input, stdio: ['pipe', 'pipe', 'pipe']
  });
}
const master = render(['-background', 'none', '-density', '288', source, '-resize', '1024x1024']);
if (master.readUInt32BE(16) !== 1024 || master.readUInt32BE(20) !== 1024) {
  throw new Error('Verve icon must be square');
}

// Windows uses DIBs at small sizes and a compressed 256 px image for Explorer.
const ico = fileURLToPath(new URL('../crates/verve-gpui/resources/windows/electron.ico', import.meta.url));
execFileSync('magick', ['PNG:-', '-strip', '-depth', '8', '-define',
  'icon:auto-resize=256,128,96,64,48,40,32,24,20,16', ico],
{ input: master, stdio: ['pipe', 'pipe', 'pipe'] });

function chunk (type, bytes) {
  const header = Buffer.alloc(8);
  header.write(type, 'ascii');
  header.writeUInt32BE(bytes.length + 8, 4);
  return Buffer.concat([header, bytes]);
}

const images = new Map([[1024, master]]);
function png (size) {
  if (!images.has(size)) images.set(size, render(['PNG:-', '-resize', `${size}x${size}`], master));
  return images.get(size);
}

// Include both standard and Retina entries. A single 256 px ICNS is blurry in Finder.
const sizes = { icp4: 16, icp5: 32, icp6: 64, ic07: 128, ic08: 256, ic09: 512,
  ic11: 32, ic12: 64, ic13: 256, ic14: 512, ic10: 1024 };
const entries = Object.entries(sizes).map(([type, size]) => chunk(type, png(size)));
writeFileSync(new URL('verve.icns', icons), chunk('icns', Buffer.concat(entries)));
writeFileSync(new URL('verve.png', icons), png(512));

// Home-screen icons on iOS get their own system mask. Use the full-bleed square artwork.
const square = fileURLToPath(new URL('verve-shape-square.svg', icons));
writeFileSync(new URL('icons/apple-touch-icon.png', website),
  render(['-background', 'none', '-density', '288', square, '-resize', '180x180']));
for (const size of [192, 512]) {
  writeFileSync(new URL(`icons/verve-${size}.png`, website), png(size));
}
