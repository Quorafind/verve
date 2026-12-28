// Heavy frontend application microbenchmarks (B1):
//   - markdown:   Obsidian/editor-style Markdown block + inline parsing over ~250 KB document
//   - stateDiff:  normalized store selectors + immutable tree reconcile over 5,000 entities
//   - eventBus:   DOM-style capture/bubble event dispatch over deep component tree
//   - schemaVal:  JSON payload validation & coercion (form / API state hydration)
//   - componentProps: list rendering with nested data and sparse optional properties
//
//   node frontend.js            all tests, one JSON object
//   node frontend.js <test>     one test, one JSON object
//   node frontend.js --list     the test names, as a JSON array
'use strict';

const TARGET = process.argv[2];
const now = () => performance.now();
let sink;

// 1. Markdown block & inline parser (~250 KB)
let mdDoc;
function getMarkdownDoc() {
    if (mdDoc !== undefined) return mdDoc;
    const chunks = [];
    for (let i = 0; i < 600; i++) {
        chunks.push(
            `## Section ${i}: [[Note-${i % 40}|Alias ${i}]]\n` +
            `Paragraph with **bold ${i}**, *italic*, \`code_${i}()\`, and [link](https://example.com/${i}).\n` +
            `- item A #tag${i % 12} value=${i * 3}\n` +
            `- item B with ~~strike~~ and **nested *emph* ${i}**\n` +
            "```js\nconst v" + i + " = " + (i * 7) + ";\n```\n\n"
        );
    }
    mdDoc = chunks.join('');
    return mdDoc;
}

function parseMarkdown(text) {
    const lines = text.split('\n');
    const blocks = [];
    let inCode = false;
    let codeBuf = [];
    const inlineRe = /\*\*([^*]+)\*\*|\*([^*]+)\*|`([^`]+)`|\[\[([^\]|]+)(?:\|([^\]]+))?\]\]|\[([^\]]+)\]\(([^)]+)\)/g;
    for (let i = 0; i < lines.length; i++) {
        const line = lines[i];
        if (line.startsWith('```')) {
            if (inCode) {
                blocks.push({ type: 'code', text: codeBuf.join('\n') });
                codeBuf = [];
                inCode = false;
            } else {
                inCode = true;
            }
            continue;
        }
        if (inCode) {
            codeBuf.push(line);
            continue;
        }
        if (line.length === 0) continue;
        let type = 'p';
        let body = line;
        if (line.startsWith('## ')) {
            type = 'h2';
            body = line.slice(3);
        } else if (line.startsWith('- ')) {
            type = 'li';
            body = line.slice(2);
        }
        const tokens = [];
        inlineRe.lastIndex = 0;
        let last = 0;
        let m;
        while ((m = inlineRe.exec(body)) !== null) {
            if (m.index > last) tokens.push({ k: 't', v: body.slice(last, m.index) });
            if (m[1] !== undefined) tokens.push({ k: 'b', v: m[1] });
            else if (m[2] !== undefined) tokens.push({ k: 'i', v: m[2] });
            else if (m[3] !== undefined) tokens.push({ k: 'c', v: m[3] });
            else if (m[4] !== undefined) tokens.push({ k: 'w', target: m[4], label: m[5] || m[4] });
            else tokens.push({ k: 'a', label: m[6], href: m[7] });
            last = inlineRe.lastIndex;
        }
        if (last < body.length) tokens.push({ k: 't', v: body.slice(last) });
        blocks.push({ type, tokens });
    }
    return blocks.length;
}

// 2. Normalized store + immutable reconciliation (React/Redux-style)
function runStateDiff() {
    const N = 5000;
    const prev = new Map();
    for (let i = 0; i < N; i++) {
        prev.set('id_' + i, {
            id: i,
            title: 'Item ' + i,
            group: i % 25,
            active: (i & 1) === 0,
            score: (i * 17) % 1000,
        });
    }
    let changed = 0;
    let totalScore = 0;
    for (let round = 0; round < 60; round++) {
        const next = new Map();
        const byGroup = new Array(25);
        for (let g = 0; g < 25; g++) byGroup[g] = 0;
        for (const [k, item] of prev) {
            let cur = item;
            if ((item.id + round) % 7 === 0) {
                cur = {
                    id: item.id,
                    title: item.title,
                    group: item.group,
                    active: !item.active,
                    score: (item.score + round * 3) % 1000,
                };
                changed++;
            }
            next.set(k, cur);
            if (cur.active) byGroup[cur.group] += cur.score;
        }
        for (let g = 0; g < 25; g++) totalScore += byGroup[g];
    }
    return changed + totalScore;
}

// 3. DOM-style capture/bubble event dispatch over deep component tree
function runEventBus() {
    const nodes = [];
    const root = { id: 0, parent: null, cap: null, bub: (e) => { e.hits++; } };
    nodes.push(root);
    for (let i = 1; i < 512; i++) {
        const parent = nodes[(i - 1) >> 1];
        nodes.push({
            id: i,
            parent,
            cap: (i & 3) === 0 ? (e) => { e.hits += 2; } : null,
            bub: (i & 1) === 0 ? (e) => { e.hits += 1; if (e.stopAt === i) e.stopped = true; } : null,
        });
    }
    let total = 0;
    const path = [];
    for (let r = 0; r < 300000; r++) {
        let cur = nodes[256 + (r & 255)];
        path.length = 0;
        while (cur !== null) {
            path.push(cur);
            cur = cur.parent;
        }
        const ev = { hits: 0, stopped: false, stopAt: (r & 15) === 0 ? 3 : -1 };
        for (let i = path.length - 1; i >= 0 && !ev.stopped; i--) {
            const fn = path[i].cap;
            if (fn !== null) fn(ev);
        }
        for (let i = 0; i < path.length && !ev.stopped; i++) {
            const fn = path[i].bub;
            if (fn !== null) fn(ev);
        }
        total += ev.hits;
    }
    return total;
}

// 4. Schema validation + coercion over nested API payloads
function validateRecord(r) {
    if (typeof r !== 'object' || r === null) return false;
    if (typeof r.id !== 'number' || r.id < 0) return false;
    if (typeof r.name !== 'string' || r.name.length === 0) return false;
    const tags = r.tags;
    if (!Array.isArray(tags) || tags.length > 8) return false;
    for (let i = 0; i < tags.length; i++) {
        if (typeof tags[i] !== 'string') return false;
    }
    const meta = r.meta;
    return typeof meta === 'object' && meta !== null && typeof meta.ver === 'number' && typeof meta.flag === 'boolean';
}

function runSchemaVal() {
    const records = new Array(20000);
    for (let i = 0; i < records.length; i++) {
        records[i] = {
            id: i,
            name: 'rec_' + i,
            tags: ['a', 'b', 't' + (i & 15)],
            meta: { ver: (i % 5) + 1, flag: (i & 1) === 0 },
        };
    }
    let ok = 0;
    for (let pass = 0; pass < 35; pass++) {
        for (let i = 0; i < records.length; i++) {
            if (validateRecord(records[i])) ok++;
        }
    }
    return ok;
}

// 反复创建列表项。八分之一的项显式提供可选属性，其他项只包含键和行数据。
function createItem(props) {
    return {
        key: props.key, id: props.row.id, ref: props.ref,
        className: props.className, style: props.style,
    };
}

function runComponentProps() {
    const rows = Array.from({ length: 256 }, (_, id) => ({ id }));
    const style = { width: 4 };
    let checksum = 0;
    for (let pass = 0; pass < 48; pass++) {
        const items = rows.map(row => ((row.id + pass) & 7) === 0
            ? createItem({ key: row.id, row, ref: row, className: 'on', style })
            : createItem({ key: row.id, row }));
        for (const item of items) {
            checksum += item.key + item.id;
            if (item.ref) checksum++;
            if (item.className) checksum += item.className.length;
            if (item.style) checksum += item.style.width;
        }
    }
    // 每轮两个 0..255 之和，另有 32 个项各贡献 1 + 2 + 4。
    if (checksum !== 48 * (255 * 256 + 32 * 7)) throw new Error('componentProps checksum');
    return checksum;
}

const tests = {
    markdown: () => {
        const doc = getMarkdownDoc();
        let n = 0;
        for (let r = 0; r < 10; r++) n += parseMarkdown(doc);
        sink = n;
    },
    stateDiff: () => { sink = runStateDiff(); },
    eventBus: () => { sink = runEventBus(); },
    schemaVal: () => { sink = runSchemaVal(); },
    componentProps: () => { sink = runComponentProps(); },
};

if (TARGET === '--list') {
    console.log(JSON.stringify(Object.keys(tests)));
} else {
    const names = TARGET ? [TARGET] : Object.keys(tests);
    const out = {};
    for (const name of names) {
        const test = tests[name];
        if (test === undefined) {
            console.error('unknown test: ' + name);
            process.exit(2);
        }
        test();
        const t0 = now();
        test();
        const t1 = now();
        out[name] = +(t1 - t0).toFixed(1);
    }
    console.log(JSON.stringify(out));
}
