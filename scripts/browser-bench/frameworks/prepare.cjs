// 只读取已存在的本地包，不调用包管理器。输出为能够直接由本机 HTTP 服务器发送的静态页面。
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const vm = require('node:vm');
const local = file => path.join(__dirname, file);
// 原始测量中驱动与工作负载使用 LF，仓库中的 React 生产包使用 CRLF。
const read = file => fs.readFileSync(local(file), 'utf8').replace(/\r\n/g, '\n');
const pkg = local('../../../crates/verve-dom/tests/fixtures/node_modules');
const sha = x => crypto.createHash('sha256').update(x).digest('hex');

if (process.argv.length !== 4 && process.argv.length !== 5) {
  throw new Error('用法: node scripts/browser-bench/frameworks/prepare.cjs <vue.global.prod.js> <typescript.js> [pages-dir]');
}

function verified(file, expected, name) {
  const bytes = fs.readFileSync(file);
  const digest = sha(bytes);
  if (digest !== expected) throw new Error(name + ' SHA-256 校验失败，实际为 ' + digest);
  return bytes.toString('utf8');
}

const vue = verified(process.argv[2],
  'c459ba7cc8db65c982589fa5d64c7ff478877e8e5b0fd75683207cec6a4e89e8', 'Vue 3.5.13');
function compiler(file) {
  const source = verified(file,
    '3ae902c92cc44dace175c0e69e13a4b0899f6983c6121d76b9ab8dd5795e7675', 'TypeScript 5.9.3');
  // 直接加载校验过的字节，避免 require 再次读盘或受外层 package.json 的模块类型影响。
  const mod = { exports: {} };
  const run = vm.compileFunction(source, ['exports', 'require', 'module', '__filename', '__dirname'],
    { filename: file });
  run.call(mod.exports, mod.exports, require, mod, file, path.dirname(file));
  return mod.exports;
}

const ts = compiler(path.resolve(process.argv[3]));
const compile = (source, fileName) => {
  const result = ts.transpileModule(source, {
    fileName, reportDiagnostics: true,
    compilerOptions: { target: ts.ScriptTarget.ES2020, newLine: ts.NewLineKind.LineFeed, module: ts.ModuleKind.None, allowJs: true }
  });
  if (result.diagnostics.length) throw new Error(JSON.stringify(result.diagnostics.map(d => d.messageText)));
  return result.outputText;
};
const tsCode = compile(read('native.ts'), 'native.ts');
if (tsCode.trim() !== compile(read('native.js'), 'native.js').trim()) {
  throw new Error('手写 JS 与 TypeScript 生成的 DOM 逻辑不一致');
}
const versions = { typescript: ts.version };
let react = 'const modules=Object.create(null);\n';
for (const name of ['react', 'scheduler', 'react-dom']) {
  const folder = path.join(pkg, name);
  versions[name] = JSON.parse(fs.readFileSync(path.join(folder, 'package.json'), 'utf8')).version;
  const source = fs.readFileSync(path.join(folder, 'cjs', name + '.production.min.js'), 'utf8')
    .replace(/\r?\n/g, '\r\n');
  react += 'modules["' + name + '"]={};(function(exports,require){\n' + source +
           '\n})(modules["' + name + '"],name=>modules[name]);\n';
}
react += 'const React=modules.react, ReactDOM=modules["react-dom"];\n';
versions.vue = '3.5.13';
const configs = {
  react: [react, read('react.js')],
  vue: [vue, read('vue.js')],
  js: ['', read('native.js')],
  ts: ['', tsCode],
  hydrate: [react, read('hydrate.js')]
};
const out = process.argv[4] ? path.resolve(process.argv[4]) : local('../../../target/browser-bench/frameworks/pages');
fs.mkdirSync(out, {recursive: true});
fs.writeFileSync(path.join(out, 'native.compiled.js'), tsCode);
const workload = read('workload.js');
const manifest = {
  versions, cases: Object.keys(configs), count: 192, rounds: 24, batch: 12,
  workload_sha256: sha(workload), typescript_source_sha256: sha(read('native.ts')),
  compiler_target: 'ES2020', files: {}
};

// 从同一数据模型生成静态标记，标签之间不能插入额外空白文本节点。
function serverMarkup(count) {
  const makeRow = vm.runInNewContext(workload + '\nmakeRow');
  const escape = value => String(value).replace(/&/g, '&amp;').replace(/"/g, '&quot;')
    .replace(/</g, '&lt;').replace(/>/g, '&gt;');
  const rows = Array.from({ length: count }, (_, id) => {
    const row = makeRow(id, 0);
    return '<div class="' + escape(row.css) + '" data-id="' + id + '" style="width:' + row.width +
      'px"><button type="button">+</button><span>' + escape(row.text) + '</span></div>';
  });
  return '<section>' + rows.join('') + '</section>';
}

// 只在接管用例插入等待和校验。旧页面保持同步挂载及原始源码字节。
function hydrationWorkload(source) {
  const sync = '  let t = now();\n  const update = mount(root, rows, onClick);\n  elapsed.mount = now() - t;';
  const verify = '  elapsed.verify = now() - t;';
  if (!source.includes(sync) || !source.includes(verify)) {
    throw new Error('workload.js 计时边界已变更，请同步检查接管计时');
  }
  return source.replace(sync, [
    '  const checkSSR = captureSSR(root, count, check);',
    '  let t = now();',
    '  const update = await mount(root, rows, onClick);',
    '  elapsed.mount = now() - t;',
    "  check(recoveries === 0, 'hydrate-recovery');",
    '  checkSSR();'
  ].join('\n')).replace(verify, "  check(recoveries === 0, 'late-recovery');\n" + verify);
}

for (const [kind, [lib, driver]] of Object.entries(configs)) {
  const hydrate = kind === 'hydrate';
  const markup = hydrate ? serverMarkup(manifest.count) : '';
  const init = 'window.benchStarted=performance.now();';
  const code = [
    '(function(){',
    lib,
    'const packageMs=performance.now()-window.benchStarted;',
    driver,
    hydrate ? hydrationWorkload(workload) : workload,
    'exercise("' + kind + '", mount, packageMs, ' + [manifest.count, manifest.rounds, manifest.batch].join(',') +
      ').catch(e=>{document.title="FAIL ' + kind + ' "+e.message;document.getElementById("status").textContent=document.title;console.error(e.stack||e.message)});',
    '})();'
  ].join('\n').replace(/<\/script/gi, '<\\/script');
  new vm.Script(code, {filename: kind + '.js'});
  const html = [
    '<!doctype html><meta charset="utf-8"><title>pending</title>',
    '<style>body{margin:0;font:14px sans-serif}header{height:32px;line-height:32px;color:white;background:#183451}',
    '.row{display:block;height:24px;line-height:24px;background:#ebf1fb}.row.changed{background:#c3f1de}',
    '.row button{width:24px;height:20px;padding:0;margin:0 6px 0 0}</style>',
    '<body><header id="status">pending</header><main id="root">' + markup + '</main>',
    '<script>' + init + '</script><script>' + code + '</script>'
  ].join('\n');
  fs.writeFileSync(path.join(out, kind + '.html'), html);
  manifest.files[kind] = {
    bytes: Buffer.byteLength(html), sha256: sha(html), library_sha256: sha(lib), driver_sha256: sha(driver)
  };
}
fs.writeFileSync(path.join(out, 'manifest.json'), JSON.stringify(manifest, null, 2));
console.log(JSON.stringify(manifest, null, 2));
