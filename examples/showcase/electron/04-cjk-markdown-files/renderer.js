const $ = (id) => document.getElementById(id);

const INITIAL_DOC = `# Verve 多语言排版与异步文件读写测试 🚀

## 1. 中 / 日 / 韩 / Emoji 混排
- 中文：单文件 38 MiB，无需 Chromium，启动快、内存省。
- 日本語：Boa エンジンと GPUI による軽量な Electron 互換ランタイム。
- 한국어：네이티브 Rust 레이아웃과 빠른 텍스트 셰이핑 테스트。
- Emoji：⚡ 🧪 📦 🦀 ✨

## 2. 样式与内联语法
> 支持 **加粗**、*斜体*、\`inline code\`、引用块、列表与实时 DOM 渲染。

- 文本编辑实时同步预览
- 原生 \`dialog.showOpenDialog\` / \`dialog.showSaveDialog\`
- 后台线程异步 \`fs.promises.writeFile\` 不阻塞界面帧率
`;

function escapeHtml(str) {
  return str
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;');
}

function renderInline(line) {
  return escapeHtml(line)
    .replace(/`([^`]+)`/g, '<code>$1</code>')
    .replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>')
    .replace(/\*([^*]+)\*/g, '<em>$1</em>');
}

function renderMarkdown(src) {
  const lines = src.split(/\r?\n/);
  const out = [];
  let inList = false;
  for (const raw of lines) {
    const line = raw.trim();
    if (line.startsWith('- ')) {
      if (!inList) {
        out.push('<ul>');
        inList = true;
      }
      out.push(`<li>${renderInline(line.slice(2))}</li>`);
      continue;
    }
    if (inList) {
      out.push('</ul>');
      inList = false;
    }
    if (line.startsWith('# ')) out.push(`<h1>${renderInline(line.slice(2))}</h1>`);
    else if (line.startsWith('## ')) out.push(`<h2>${renderInline(line.slice(3))}</h2>`);
    else if (line.startsWith('> ')) out.push(`<blockquote>${renderInline(line.slice(2))}</blockquote>`);
    else if (line.length > 0) out.push(`<p>${renderInline(line)}</p>`);
  }
  if (inList) out.push('</ul>');
  $('preview').innerHTML = out.join('\n');
}

async function verifyAsyncIo() {
  const t0 = performance.now();
  const res = await window.notesApi.saveTemp($('editor').value);
  const dt = performance.now() - t0;
  $('io-status').textContent = res.matches
    ? `Async I/O OK (${res.bytes} B in ${dt.toFixed(1)} ms)`
    : 'Mismatch';
  return { ...res, ioMs: Number(dt.toFixed(2)) };
}

$('editor').addEventListener('input', () => renderMarkdown($('editor').value));
$('btn-verify').addEventListener('click', () => verifyAsyncIo());
$('btn-save').addEventListener('click', async () => {
  const res = await window.notesApi.saveDialog($('editor').value);
  if (res.saved) $('io-status').textContent = `Saved: ${res.filePath}`;
});
$('btn-open').addEventListener('click', async () => {
  const res = await window.notesApi.openDialog();
  if (res.opened) {
    $('editor').value = res.content;
    renderMarkdown(res.content);
    $('io-status').textContent = `Opened: ${res.filePath}`;
  }
});

window.notesApi.boot().then(async (info) => {
  $('editor').value = INITIAL_DOC;
  renderMarkdown(INITIAL_DOC);
  const previewRect = $('preview').getBoundingClientRect();
  const io = await verifyAsyncIo();
  if (info.autoExit) {
    await window.notesApi.report({
      scenario: '04-cjk-markdown-files',
      runtime: info.runtime,
      previewHeight: Math.round(previewRect.height),
      io,
      ok: io.matches && io.bytes > 200 && previewRect.height > 100,
    });
  }
});
