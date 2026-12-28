//! Unit tests for native `node:sqlite`, organized by feature (`crud`, `iterate`, `functions`,
//! `permissions_and_backup`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{FsAccess, Permissions, Runtime};

fn temp_db_path(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("verve-sqlite-{tag}-{}-{n}.db", std::process::id()))
}

fn new_runtime() -> Runtime {
    let mut rt = Runtime::new();
    let req = rt.global_require();
    let _ = crate::native::define_global(rt.context(), "require", req);
    rt
}

fn eval_str(rt: &mut Runtime, code: &str) -> String {
    let val = rt.eval(code).unwrap_or_else(|e| panic!("eval failed: {e}"));
    crate::print(&val)
}

#[test]
fn crud_params_types_and_modes() {
    let mut rt = new_runtime();
    let out = eval_str(
        &mut rt,
        r#"
        const { DatabaseSync } = require('node:sqlite');
        const db = new DatabaseSync(':memory:');
        db.exec(`
            CREATE TABLE items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                score REAL,
                payload BLOB,
                note TEXT
            ) STRICT;
        `);
        const ins = db.prepare(
            'INSERT INTO items (name, score, payload, note) VALUES (:name, $score, @payload, ?)'
        );
        const r1 = ins.run({ name: 'alpha', score: 9.5, payload: new Uint8Array([1, 2, 3]) }, 'first');
        const r2 = ins.run({ ':name': 'beta', '$score': 4.25, '@payload': new Uint8Array([]) }, null);

        const sel = db.prepare('SELECT id, name, score, payload, note FROM items ORDER BY id');
        const rows = sel.all();
        const nullProto = Object.getPrototypeOf(rows[0]) === null;
        const blobOk = rows[0].payload instanceof Uint8Array
            && rows[0].payload.length === 3
            && rows[0].payload[2] === 3
            && rows[1].payload instanceof Uint8Array
            && rows[1].payload.length === 0;

        sel.setReturnArrays(true);
        const arrRow = sel.get();
        sel.setReturnArrays(false);

        // BigInt handling & overflow guard
        db.exec('CREATE TABLE bigs (v INTEGER)');
        const bigVal = (1n << 60n) + 7n;
        db.prepare('INSERT INTO bigs (v) VALUES (?)').run(bigVal);
        const readBig = db.prepare('SELECT v FROM bigs');
        let overflowName = '';
        try { readBig.get(); } catch (e) { overflowName = e.name; }
        readBig.setReadBigInts(true);
        const gotBig = readBig.get().v;

        // Unknown named parameter rejection
        let unknownCode = '';
        try {
            db.prepare('SELECT :a AS a').get({ a: 1, extra: 2 });
        } catch (e) {
            unknownCode = e.code;
        }
        const allowUnknown = db.prepare('SELECT :a AS a');
        allowUnknown.setAllowUnknownNamedParameters(true);
        const allowedVal = allowUnknown.get({ a: 7, extra: 9 }).a;

        db.close();
        [
            r1.changes, r1.lastInsertRowid, r2.lastInsertRowid,
            rows.length, rows[0].name, rows[1].note === null,
            nullProto, blobOk,
            Array.isArray(arrRow), arrRow[1],
            overflowName, gotBig === bigVal,
            unknownCode, allowedVal,
            db.isOpen,
        ].join('|');
        "#,
    );
    assert_eq!(
        out,
        "1|1|2|2|alpha|true|true|true|true|alpha|RangeError|true|ERR_INVALID_STATE|7|false"
    );
}

#[test]
fn iterate_columns_sql_and_lifecycle() {
    let mut rt = new_runtime();
    let out = eval_str(
        &mut rt,
        r#"
        const { DatabaseSync } = require('node:sqlite');
        const db = new DatabaseSync(':memory:');
        db.exec("CREATE TABLE t (id INTEGER PRIMARY KEY, label TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c');");

        db.exec('BEGIN');
        const inTx = db.isTransaction;
        db.exec('COMMIT');
        const afterTx = db.isTransaction;

        const stmt = db.prepare('SELECT id, label FROM t WHERE id >= ? ORDER BY id');
        const cols = stmt.columns();
        const colNames = cols.map(c => `${c.name}:${c.table}:${c.type}`).join(',');

        const seen = [];
        for (const row of stmt.iterate(1)) {
            seen.push(row.label);
            if (seen.length === 2) break; // triggers iterator return() and statement reset
        }
        // Statement must be reusable right after early break
        const allAfter = stmt.all(2).map(r => r.label).join(',');
        const src = stmt.sourceSQL;

        // Closing DB finalizes active statements safely
        db[Symbol.dispose]();
        let afterClose = '';
        try { stmt.get(1); } catch (e) { afterClose = e.code; }

        [inTx, afterTx, colNames, seen.join(','), allAfter, src.startsWith('SELECT id'), db.isOpen, afterClose].join('|');
        "#,
    );
    assert_eq!(
        out,
        "true|false|id:t:INTEGER,label:t:TEXT|a,b|b,c|true|false|ERR_INVALID_STATE"
    );
}

#[test]
fn custom_functions_aggregates_and_tag_store() {
    let mut rt = new_runtime();
    let out = eval_str(
        &mut rt,
        r#"
        const { DatabaseSync } = require('node:sqlite');
        const db = new DatabaseSync(':memory:');
        db.exec("CREATE TABLE nums (grp TEXT, n INTEGER); INSERT INTO nums VALUES ('a', 2), ('a', 5), ('b', 10);");

        db.function('triple', { deterministic: true }, (x) => x * 3);
        const tri = db.prepare('SELECT triple(7) AS v').get().v;

        db.function('boom', () => { throw new TypeError('from-js'); });
        let errName = '', errMsg = '';
        try {
            db.prepare('SELECT boom()').get();
        } catch (e) {
            errName = e.name;
            errMsg = e.message;
        }

        db.aggregate('sum_plus', {
            start: 100,
            step: (acc, v) => acc + v,
            result: (acc) => acc * 2,
        });
        const aggs = db.prepare('SELECT grp, sum_plus(n) AS s FROM nums GROUP BY grp ORDER BY grp').all();

        const store = db.createTagStore(2);
        const r1 = store.get`SELECT n FROM nums WHERE grp = ${'b'}`;
        const r2 = store.all`SELECT n FROM nums WHERE grp = ${'a'} ORDER BY n`;
        const sizeAt2 = store.size;
        const r3 = store.get`SELECT COUNT(*) AS c FROM nums`;
        const sizeClamped = store.size;
        store.clear();
        const sizeCleared = store.size;

        db.close();
        [
            tri, errName, errMsg,
            aggs.map(r => `${r.grp}=${r.s}`).join(','),
            r1.n, r2.map(r => r.n).join(','),
            sizeAt2, r3.c, sizeClamped, sizeCleared, store.capacity, store.db === db,
        ].join('|');
        "#,
    );
    assert_eq!(
        out,
        "21|TypeError|from-js|a=214,b=220|10|2,5|2|3|2|0|2|true"
    );
}

#[test]
fn permissions_readonly_and_backup() {
    let src_path = temp_db_path("src");
    let dst_path = temp_db_path("dst");
    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&dst_path);
    let src_lit = serde_json::to_string(&src_path.to_string_lossy().into_owned()).unwrap();
    let dst_lit = serde_json::to_string(&dst_path.to_string_lossy().into_owned()).unwrap();

    // 1. Zero-trust permission denial on disk DB, while :memory: still works.
    let mut confined = new_runtime();
    confined.set_permissions(Permissions::none());
    let perm_out = eval_str(
        &mut confined,
        &format!(
            r#"
            const {{ DatabaseSync }} = require('node:sqlite');
            const mem = new DatabaseSync(':memory:');
            const memOk = mem.prepare('SELECT 1 + 1 AS v').get().v === 2;
            mem.close();

            let readDenied = '';
            try {{ new DatabaseSync({src_lit}, {{ readOnly: true }}); }} catch (e) {{ readDenied = e.code; }}

            let extDenied = '';
            try {{ new DatabaseSync(':memory:', {{ allowExtension: true }}); }} catch (e) {{ extDenied = e.code; }}

            [memOk, readDenied, extDenied].join('|');
            "#
        ),
    );
    assert_eq!(perm_out, "true|ERR_ACCESS_DENIED|ERR_ACCESS_DENIED");

    // 2. Read-only permission allows readOnly open, refuses read-write open.
    let mut writer = new_runtime();
    let mut allow_rw = Permissions::none();
    allow_rw.fs_read = FsAccess::Only(vec![src_path.clone(), dst_path.clone()]);
    allow_rw.fs_write = FsAccess::Only(vec![src_path.clone(), dst_path.clone()]);
    writer.set_permissions(allow_rw);

    let backup_script = format!(
        r#"
        const {{ DatabaseSync, backup }} = require('node:sqlite');
        const db = new DatabaseSync({src_lit});
        db.exec("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT); INSERT INTO kv VALUES ('hello', 'verve');");
        let progressCalls = 0;
        globalThis.__done = '';
        backup(db, {dst_lit}, {{
            rate: 1,
            progress(info) {{
                if (typeof info.totalPages === 'number') progressCalls += 1;
            }},
        }}).then((pages) => {{
            db.close();
            const ro = new DatabaseSync({dst_lit}, {{ readOnly: true }});
            const row = ro.prepare('SELECT v FROM kv WHERE k = ?').get('hello');
            let roWriteErr = '';
            try {{ ro.exec("INSERT INTO kv VALUES ('x', 'y')"); }} catch (e) {{ roWriteErr = e.code; }}
            ro.close();
            globalThis.__done = [pages >= 1, progressCalls >= 1, row.v, roWriteErr].join('|');
        }});
        "#
    );
    writer.eval(&backup_script).expect("backup script runs");
    writer.run_microtasks();
    assert_eq!(
        eval_str(&mut writer, "globalThis.__done"),
        "true|true|verve|ERR_SQLITE_ERROR"
    );

    let mut ro_only = new_runtime();
    let mut allow_ro = Permissions::none();
    allow_ro.fs_read = FsAccess::Only(vec![dst_path.clone()]);
    ro_only.set_permissions(allow_ro);
    let ro_perm = eval_str(
        &mut ro_only,
        &format!(
            r#"
            const {{ DatabaseSync }} = require('node:sqlite');
            let rwDenied = '';
            try {{ new DatabaseSync({dst_lit}); }} catch (e) {{ rwDenied = e.code; }}
            const ro = new DatabaseSync({dst_lit}, {{ readOnly: true }});
            const v = ro.prepare('SELECT v FROM kv WHERE k = ?').get('hello').v;
            ro.close();
            rwDenied + '|' + v;
            "#
        ),
    );
    assert_eq!(ro_perm, "ERR_ACCESS_DENIED|verve");

    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&dst_path);
}
