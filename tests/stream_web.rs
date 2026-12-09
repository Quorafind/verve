//! The bridges between Node's streams and the web's: `Readable.toWeb` and `fromWeb`,
//! `Writable.toWeb` and `fromWeb`, `Duplex.toWeb` and `fromWeb`. What each test expects is what
//! Node 22 does with the same script: chunks and their types, the backpressure that holds a
//! source back, the end of a stream, the way an error or a cancel travels from one side to
//! the other, and the options.

mod common;

use common::run_async;

/// The helpers every script here starts with: a short wait, an error told in a line, and a
/// list of the unhandled rejections the script caused (there are to be none).
const PRELUDE: &str = r#"
    const { Readable, Writable, Duplex, PassThrough, pipeline } = require('stream');
    const tick = () => new Promise((r) => setTimeout(r, 5));
    const say = (e) => e === undefined ? 'undefined' : e === null ? 'null'
        : `${e.name}|${e.code}|${e.message}${e.cause ? '|cause:' + say(e.cause) : ''}`;
    const unhandled = [];
    process.on('unhandledRejection', (e) => unhandled.push(say(e)));
    const kind = (c) => (Buffer.isBuffer(c) ? 'Buffer' : c.constructor.name) + ':' + Array.from(c).join(',');
"#;

fn script(body: &str) -> Vec<String> {
    run_async(&format!("{PRELUDE}\n{body}"))
}

#[test]
fn a_readable_is_a_web_stream_of_its_chunks_and_back() {
    let result = script(
        r#"
        const seen = [];
        const bytes = Readable.toWeb(Readable.from([Buffer.from('ab'), Buffer.from('cd')], { objectMode: false }));
        const reader = bytes.getReader();
        for (let x; !(x = await reader.read()).done;) seen.push(kind(x.value));
        await reader.closed;
        const objects = [];
        for await (const c of Readable.toWeb(Readable.from([1, 'two', { three: 3 }]))) objects.push(JSON.stringify(c));
        const source = Readable.from([Buffer.from('hel'), Buffer.from('lo')]);
        let text = '';
        for await (const c of Readable.fromWeb(Readable.toWeb(source))) text += c;
        await tick();
        result = [bytes.constructor.name, seen.join(' '), objects.join(' '), text, source.destroyed, unhandled.length];
    "#,
    );
    assert_eq!(
        result,
        [
            "ReadableStream",
            "Uint8Array:97,98 Uint8Array:99,100",
            "1 \"two\" {\"three\":3}",
            "hello",
            "true",
            "0"
        ]
    );
}

#[test]
fn a_readable_is_paused_while_the_web_stream_has_enough() {
    let result = script(
        r#"
        let reads = 0;
        const source = new Readable({ objectMode: true, highWaterMark: 1, read() { reads++; this.push(reads); } });
        const web = Readable.toWeb(source, { strategy: { highWaterMark: 3 } });
        await tick();
        const afterStart = [reads, source.readableFlowing];
        const reader = web.getReader();
        await tick();
        const first = await reader.read();
        await tick();
        const afterRead = [reads, source.readableFlowing];
        await reader.cancel('enough');
        await tick();
        const idle = new Readable({ highWaterMark: 4, read() { this.push(Buffer.alloc(4)); } });
        const bytes = Readable.toWeb(idle).getReader();
        await tick();
        await tick();
        const flowing = idle.readableFlowing;
        const buffered = idle.readableLength;
        await bytes.cancel();
        result = [afterStart.join(), first.value, afterRead.join(), source.destroyed, JSON.stringify(source.errored),
            flowing, buffered <= 8, unhandled.length];
    "#,
    );
    assert_eq!(
        result,
        [
            "4,false",
            "1",
            "5,false",
            "true",
            "\"enough\"",
            "false",
            "true",
            "0"
        ]
    );
}

#[test]
fn a_readable_that_fails_or_is_cancelled_tells_the_web_stream_and_the_reverse() {
    let result = script(
        r#"
        const out = [];
        // The stream is destroyed with an error: the reader's promises reject with it.
        let sent = false;
        const failing = new Readable({ read() { if (sent) return; sent = true; this.push('a'); setTimeout(() => this.destroy(new Error('boom')), 10); } });
        const reader = Readable.toWeb(failing).getReader();
        reader.closed.catch((e) => out.push('closed ' + say(e)));
        out.push('read ' + (await reader.read()).done);
        await reader.read().catch((e) => out.push('read ' + say(e)));
        await tick();
        // Destroyed with no error before its end: a premature close, as an AbortError.
        const dropped = new Readable({ read() {} });
        const pending = Readable.toWeb(dropped).getReader().read().catch((e) => out.push('dropped ' + say(e)));
        await tick();
        dropped.destroy();
        await pending;
        // Cancelling destroys the stream with the reason, or with an AbortError.
        const a = new Readable({ read() {} });
        a.on('error', (e) => out.push('a error ' + say(e)));
        await Readable.toWeb(a).cancel(new Error('why'));
        const b = new Readable({ read() {} });
        b.on('error', (e) => out.push('b error ' + say(e)));
        await Readable.toWeb(b).cancel();
        await tick();
        out.push('destroyed ' + [a.destroyed, b.destroyed]);
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "read false",
            "closed Error|undefined|boom",
            "read Error|undefined|boom",
            "dropped AbortError|ABORT_ERR|The operation was aborted|cause:Error|ERR_STREAM_PREMATURE_CLOSE|Premature close",
            "a error Error|undefined|why",
            "b error AbortError|ABORT_ERR|The operation was aborted",
            "destroyed true,true",
            "unhandled 0"
        ]
    );
}

#[test]
fn the_end_of_a_stream_closes_the_stream_made_over_it() {
    let result = script(
        r#"
        const out = [];
        const done = Readable.from([]);
        done.resume();
        await new Promise((r) => done.on('end', r));
        await tick();
        out.push(JSON.stringify(await Readable.toWeb(done).getReader().read()));
        const gone = new Readable({ read() {} });
        gone.destroy();
        out.push(JSON.stringify(await Readable.toWeb(gone).getReader().read()));
        const ended = new Writable({ write(c, e, cb) { cb(); } });
        ended.end();
        await tick();
        const writer = Writable.toWeb(ended).getWriter();
        await writer.closed;
        out.push('writable closed');
        const halves = Duplex.toWeb(new Duplex({ readable: false, write(c, e, cb) { cb(); } }));
        out.push(JSON.stringify(await halves.readable.getReader().read()));
        const readOnly = Duplex.toWeb(new Duplex({ writable: false, read() {} }));
        await readOnly.writable.getWriter().closed;
        out.push('duplex writable closed');
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "{\"done\":true}",
            "{\"done\":true}",
            "writable closed",
            "{\"done\":true}",
            "duplex writable closed",
            "unhandled 0"
        ]
    );
}

#[test]
fn a_writable_is_a_web_stream_that_waits_for_drain() {
    let result = script(
        r#"
        const order = [];
        const pending = [];
        const sink = new Writable({ highWaterMark: 2, write(c, e, cb) { order.push('w' + c.length); pending.push(cb); } });
        sink.on('drain', () => order.push('drain'));
        const web = Writable.toWeb(sink);
        const writer = web.getWriter();
        const sizes = [writer.desiredSize];
        const p1 = writer.write(new Uint8Array(5)).then(() => order.push('p1'));
        const p2 = writer.write(new Uint8Array(1)).then(() => order.push('p2'));
        await tick();
        order.push('held:' + pending.length);
        pending.shift()();
        await tick();
        pending.shift()();
        await Promise.all([p1, p2]);
        await tick();
        const objects = Writable.toWeb(new Writable({ objectMode: true, highWaterMark: 2, write(c, e, cb) { cb(); } })).getWriter();
        sizes.push(objects.desiredSize);
        const wrapped = [];
        const closing = new Writable({ write(c, e, cb) { wrapped.push(c.length); setTimeout(cb, 5); }, final(cb) { wrapped.push('final'); setTimeout(cb, 5); } });
        const cw = Writable.toWeb(closing).getWriter();
        cw.write(new Uint8Array(3));
        await cw.close();
        result = [web.constructor.name, sizes.join(), order.join(' '), wrapped.join(), closing.writableFinished, unhandled.length];
    "#,
    );
    assert_eq!(
        result,
        [
            "WritableStream",
            "2,2",
            "w5 held:1 drain w1 p1 p2",
            "3,final",
            "true",
            "0"
        ]
    );
}

#[test]
fn a_writable_made_a_web_stream_closes_aborts_and_fails_with_it() {
    let result = script(
        r#"
        const out = [];
        // abort(reason) destroys the stream with the reason, and with an AbortError without one.
        // (The three lines of `a` are told in the order they come, which depends on how a tick
        // and a promise job interleave: they are compared sorted.)
        const told = [];
        const a = new Writable({ write(c, e, cb) { cb(); } });
        for (const n of ['finish', 'close', 'error']) a.on(n, (e) => told.push('a ' + n + (e ? ' ' + say(e) : '')));
        const wa = Writable.toWeb(a).getWriter();
        wa.closed.catch((e) => told.push('a closed ' + say(e)));
        await wa.abort(new Error('nope'));
        await tick();
        out.push(told.sort().join(' ; '));
        const b = new Writable({ write(c, e, cb) { cb(); } });
        b.on('error', (e) => out.push('b error ' + say(e)));
        await Writable.toWeb(b).getWriter().abort();
        await tick();
        // A failing write rejects the writes and the writer's `closed`.
        const c = new Writable({ write(chunk, e, cb) { cb(new Error('bad write')); } });
        c.on('error', () => {});
        const wc = Writable.toWeb(c).getWriter();
        wc.closed.catch((e) => out.push('c closed ' + say(e)));
        await wc.write(new Uint8Array(1)).catch((e) => out.push('c write ' + say(e)));
        await tick();
        // A stream destroyed on its own is a premature close.
        const d = new Writable({ write(chunk, e, cb) { cb(); } });
        d.on('error', () => {});
        const wd = Writable.toWeb(d).getWriter();
        wd.closed.catch((e) => out.push('d closed ' + say(e)));
        d.destroy();
        await tick();
        // An error while a write waits for drain rejects that write.
        const stuck = new Writable({ highWaterMark: 1, write() {} });
        stuck.on('error', () => {});
        const ws = Writable.toWeb(stuck).getWriter();
        const held = ws.write(new Uint8Array(2)).catch((e) => out.push('held ' + say(e)));
        await tick();
        stuck.destroy(new Error('late'));
        await held;
        await tick();
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "a close ; a closed Error|undefined|nope ; a error Error|undefined|nope",
            "b error AbortError|ABORT_ERR|The operation was aborted",
            "c write Error|undefined|bad write",
            "c closed Error|undefined|bad write",
            "d closed AbortError|ABORT_ERR|The operation was aborted|cause:Error|ERR_STREAM_PREMATURE_CLOSE|Premature close",
            "held Error|undefined|late",
            "unhandled 0"
        ]
    );
}

#[test]
fn a_web_readable_is_a_readable_that_reads_as_it_is_asked() {
    let result = script(
        r#"
        const out = [];
        const bytes = Readable.fromWeb(new ReadableStream({ start(c) { c.enqueue(new Uint8Array([104, 105])); c.close(); } }));
        const chunks = [];
        for await (const c of bytes) chunks.push(kind(c));
        out.push(bytes.constructor.name + ' ' + bytes.readableObjectMode + ' ' + chunks.join(' '));
        const objects = Readable.fromWeb(new ReadableStream({ start(c) { c.enqueue('a'); c.enqueue({ b: 1 }); c.enqueue(3); c.close(); } }), { objectMode: true, highWaterMark: 2 });
        const seen = [];
        for await (const c of objects) seen.push(JSON.stringify(c));
        out.push(objects.readableHighWaterMark + ' ' + seen.join(' '));
        const text = Readable.fromWeb(new ReadableStream({ start(c) { c.enqueue(new Uint8Array([104, 105])); c.close(); } }), { encoding: 'utf8' });
        let all = '';
        for await (const c of text) all += typeof c + ':' + c;
        out.push(all + ' ' + text.readableEncoding);
        // The source is pulled only as the Readable reads.
        let pulls = 0;
        const lazy = new ReadableStream({ pull(c) { pulls++; c.enqueue(new Uint8Array(4)); } }, { highWaterMark: 0 });
        const r = Readable.fromWeb(lazy, { highWaterMark: 8 });
        await tick();
        out.push('pulls before reading ' + pulls);
        r.read(0);
        await tick();
        await tick();
        out.push('pulled ' + (pulls > 0 && pulls < 10));
        r.destroy();
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "Readable false Buffer:104,105",
            "2 \"a\" {\"b\":1} 3",
            "string:hi utf8",
            "pulls before reading 0",
            "pulled true",
            "unhandled 0"
        ]
    );
}

#[test]
fn a_web_readable_that_fails_or_is_destroyed_tells_the_other_side() {
    let result = script(
        r#"
        const out = [];
        const watch = (name, stream) => { for (const n of ['end', 'close', 'error']) stream.on(n, (e) => out.push(name + ' ' + n + (e ? ' ' + say(e) : ''))); };
        const failing = Readable.fromWeb(new ReadableStream({ pull(c) { c.error(new Error('source failed')); } }));
        watch('failing', failing);
        failing.resume();
        await tick();
        const throwing = Readable.fromWeb(new ReadableStream({ pull() { throw new Error('pull threw'); } }));
        watch('throwing', throwing);
        throwing.resume();
        await tick();
        const pulling = () => new ReadableStream({
            pull(c) { return new Promise((r) => setTimeout(() => { try { c.enqueue(new Uint8Array(1)); } catch {} r(); }, 2)); },
            cancel(reason) { out.push('cancel ' + say(reason)); },
        });
        const stopped = Readable.fromWeb(pulling());
        watch('stopped', stopped);
        stopped.on('data', () => {});
        await tick();
        stopped.destroy(new Error('stop'));
        await tick();
        const quiet = Readable.fromWeb(pulling());
        quiet.on('data', () => {});
        await tick();
        quiet.destroy();
        await tick();
        const ac = new AbortController();
        const signalled = Readable.fromWeb(pulling(), { signal: ac.signal });
        signalled.on('error', (e) => out.push('signal ' + e.name));
        signalled.on('data', () => {});
        await tick();
        ac.abort();
        await tick();
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "failing error Error|undefined|source failed",
            "failing close",
            "throwing error Error|undefined|pull threw",
            "throwing close",
            "cancel Error|undefined|stop",
            "stopped error Error|undefined|stop",
            "stopped close",
            "cancel null",
            "cancel AbortError|ABORT_ERR|The operation was aborted|cause:AbortError|20|This operation was aborted",
            "signal AbortError",
            "unhandled 0"
        ]
    );
}

#[test]
fn a_web_writable_is_a_writable_that_writes_when_the_writer_is_ready() {
    let result = script(
        r#"
        const out = [];
        const got = [];
        const web = new WritableStream({ write(c) { got.push(kind(c)); }, close() { out.push('sink closed'); } });
        const w = Writable.fromWeb(web);
        w.on('finish', () => out.push('finish'));
        w.on('close', () => out.push('close'));
        out.push(w.constructor.name + ' ' + w.writableObjectMode);
        w.write('hé');
        w.write(Buffer.from([1, 2]));
        w.write(new Uint8Array([3]));
        w.end('z');
        await new Promise((r) => w.on('close', r));
        out.push(got.join(' '));
        // Object mode, and strings kept as they are with decodeStrings: false.
        const objects = [];
        const o = Writable.fromWeb(new WritableStream({ write(c) { objects.push(JSON.stringify(c)); } }), { objectMode: true });
        o.write({ a: 1 }); o.write('s'); o.end(5);
        await new Promise((r) => o.on('close', r));
        out.push(objects.join(' '));
        const raw = [];
        const s = Writable.fromWeb(new WritableStream({ write(c) { raw.push(typeof c); } }), { decodeStrings: false });
        s.end('abc');
        await new Promise((r) => s.on('close', r));
        out.push(raw.join());
        // A write goes in order, whatever the sink's pace; writev sends a corked batch.
        const batch = [];
        const v = Writable.fromWeb(new WritableStream({ write(c) { batch.push(c.length); return new Promise((r) => setTimeout(r, 3)); } }));
        v.cork(); v.write('a'); v.write('bb'); v.write('ccc'); v.uncork(); v.end();
        await new Promise((r) => v.on('close', r));
        out.push(batch.join() + ' ' + v.writableFinished);
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "Writable false",
            "sink closed",
            "finish",
            "close",
            "Buffer:104,195,169 Buffer:1,2 Buffer:3 Buffer:122",
            "{\"a\":1} \"s\" 5",
            "string",
            "1,2,3 true",
            "unhandled 0"
        ]
    );
}

#[test]
fn a_web_writable_is_held_back_by_its_sink_and_fails_with_it() {
    let result = script(
        r#"
        const out = [];
        const watch = (name, stream) => { for (const n of ['finish', 'close', 'error']) stream.on(n, (e) => out.push(name + ' ' + n + (e ? ' ' + say(e) : ''))); };
        // A sink that is slow makes `write` say so, and `drain` comes when it catches up.
        let release;
        const slow = Writable.fromWeb(new WritableStream({ write(c) { out.push('sink ' + c.length); return new Promise((r) => { release = r; }); } }, { highWaterMark: 1 }), { highWaterMark: 3 });
        out.push('write ' + slow.write(Buffer.alloc(2)) + ' ' + slow.write(Buffer.alloc(2)));
        slow.on('drain', () => out.push('drain'));
        await tick();
        out.push('buffered ' + slow.writableLength);
        release();
        await tick();
        release();
        await tick();
        // A sink that throws fails the write and the stream.
        const bad = Writable.fromWeb(new WritableStream({ write() { throw new Error('sink bad'); } }));
        watch('bad', bad);
        bad.write('a', (e) => out.push('callback ' + say(e)));
        await tick();
        await tick();
        // destroy(error) aborts the sink with the error; without one, the sink is closed.
        const aborted = Writable.fromWeb(new WritableStream({ abort(r) { out.push('abort ' + say(r)); } }));
        watch('aborted', aborted);
        aborted.destroy(new Error('kill'));
        await tick();
        await tick();
        const closed = Writable.fromWeb(new WritableStream({ close() { out.push('sink close'); } }));
        watch('closed', closed);
        closed.destroy();
        await tick();
        await tick();
        const failing = Writable.fromWeb(new WritableStream({ close() { throw new Error('close failed'); } }));
        watch('failing', failing);
        failing.end();
        await tick();
        await tick();
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "write true false",
            "sink 2",
            "buffered 4",
            "sink 2",
            "drain",
            "callback Error|undefined|sink bad",
            "bad error Error|undefined|sink bad",
            "bad close",
            "abort Error|undefined|kill",
            "aborted error Error|undefined|kill",
            "aborted close",
            "sink close",
            "closed close",
            "failing error Error|undefined|close failed",
            "failing close",
            "unhandled 0"
        ]
    );
}

#[test]
fn a_duplex_is_a_pair_of_web_streams_and_back() {
    let result = script(
        r#"
        const out = [];
        const echo = new PassThrough();
        const { readable, writable } = Duplex.toWeb(echo);
        out.push(Object.keys({ readable, writable }).join() + ' ' + readable.constructor.name + ' ' + writable.constructor.name);
        const writer = writable.getWriter();
        const reader = readable.getReader();
        await writer.write(new Uint8Array([1, 2, 3]));
        out.push(kind((await reader.read()).value));
        await writer.close();
        out.push(JSON.stringify(await reader.read()));
        await reader.closed;
        await tick();
        out.push('destroyed ' + echo.destroyed);
        // A web TransformStream as a Duplex.
        const ts = new TransformStream({ transform(c, ctl) { ctl.enqueue(new Uint8Array(Array.from(c).map((x) => x + 1))); } });
        const dx = Duplex.fromWeb(ts);
        const events = [];
        for (const n of ['finish', 'end', 'close']) dx.on(n, () => events.push(n));
        const got = [];
        dx.on('data', (c) => got.push(kind(c)));
        dx.write(Buffer.from([1, 2]));
        dx.end(Buffer.from([9]));
        await new Promise((r) => dx.on('close', r));
        out.push(dx.constructor.name + ' ' + dx.allowHalfOpen + ' ' + got.join(' '));
        out.push(events.slice().sort().join());
        // Object mode, and a failing readable side destroying the Duplex.
        const objects = Duplex.fromWeb(new TransformStream({ transform(c, ctl) { ctl.enqueue({ n: c.n * 2 }); } }), { objectMode: true });
        const doubled = [];
        objects.on('data', (c) => doubled.push(c.n));
        objects.write({ n: 1 }); objects.end({ n: 2 });
        await new Promise((r) => objects.on('close', r));
        out.push(doubled.join());
        const broken = Duplex.fromWeb({ readable: new ReadableStream({ pull(c) { c.error(new Error('rd')); } }), writable: new WritableStream() });
        broken.on('error', (e) => out.push('broken ' + say(e)));
        broken.resume();
        await tick();
        await tick();
        out.push('unhandled ' + unhandled.length);
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "readable,writable ReadableStream WritableStream",
            "Uint8Array:1,2,3",
            "{\"done\":true}",
            "destroyed true",
            "Duplex false Buffer:2,3 Buffer:10",
            "close,end,finish",
            "2,4",
            "broken Error|undefined|rd",
            "unhandled 0"
        ]
    );
}

#[test]
fn the_adapters_pipe_a_lot_of_data_in_order() {
    let result = script(
        r#"
        let n = 0;
        const source = new Readable({ read() { if (n < 500) this.push(Buffer.from(String(n++).padStart(4, '0'))); else this.push(null); } });
        const received = [];
        const sink = new Writable({ highWaterMark: 8, write(c, e, cb) { received.push(c.toString()); Promise.resolve().then(() => cb()); } });
        await Readable.toWeb(source).pipeTo(Writable.toWeb(sink));
        const ordered = received.every((x, i) => x === String(i).padStart(4, '0'));
        let out = '';
        const web = new ReadableStream({ start(c) { c.enqueue(new TextEncoder().encode('ab')); c.enqueue(new TextEncoder().encode('cd')); c.close(); } });
        await new Promise((res, rej) => pipeline(Readable.fromWeb(web), new Writable({ write(c, e, cb) { out += c; cb(); } }), (e) => e ? rej(e) : res()));
        await new Promise((res, rej) => pipeline(Readable.from(['x']), Writable.fromWeb(new WritableStream({ write(c) { out += '!' + c; } })), (e) => e ? rej(e) : res()));
        result = [received.length, ordered, sink.writableFinished, source.readableEnded, out, unhandled.length];
    "#,
    );
    assert_eq!(result, ["500", "true", "true", "true", "abcd!x", "0"]);
}

#[test]
fn what_the_adapters_are_given_is_checked_as_node_checks_it() {
    let result = script(
        r#"
        const out = [];
        const t = (f) => { try { f(); out.push('no error'); } catch (e) { out.push(`${e.name}|${e.code}|${e.message}`); } };
        t(() => Readable.toWeb(undefined));
        t(() => Readable.toWeb({}));
        t(() => Writable.toWeb({ write() {} }));
        t(() => Duplex.toWeb(new Readable()));
        t(() => Readable.fromWeb(undefined));
        t(() => Readable.fromWeb(new ReadableStream(), null));
        t(() => Readable.fromWeb(new ReadableStream(), { encoding: 'bad' }));
        t(() => Readable.fromWeb(new ReadableStream(), { objectMode: 1 }));
        t(() => Writable.fromWeb(new WritableStream(), { decodeStrings: 'x' }));
        t(() => Writable.fromWeb({}));
        t(() => Duplex.fromWeb({ readable: new ReadableStream() }));
        t(() => Duplex.fromWeb());
        out.push([Readable.toWeb.length, Readable.fromWeb.length, Writable.toWeb.length, Writable.fromWeb.length, Duplex.toWeb.length, Duplex.fromWeb.length].join());
        out.push(typeof require('stream').PassThrough.toWeb + ' ' + (Object.getPrototypeOf(Duplex) === Readable));
        result = out;
    "#,
    );
    assert_eq!(
        result,
        [
            "TypeError|ERR_INVALID_ARG_TYPE|The \"streamReadable\" argument must be an stream.Readable. Received undefined",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"streamReadable\" argument must be an stream.Readable. Received an instance of Object",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"streamWritable\" argument must be an stream.Writable. Received an instance of Object",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"duplex\" argument must be an stream.Duplex. Received an instance of Readable",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"readableStream\" argument must be an instance of ReadableStream. Received undefined",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"options\" argument must be of type object. Received null",
            "TypeError|ERR_INVALID_ARG_VALUE|The argument 'bad' is invalid. Received 'options.encoding'",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"options.objectMode\" property must be of type boolean. Received type number (1)",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"options.decodeStrings\" property must be of type boolean. Received type string ('x')",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"writableStream\" argument must be an instance of WritableStream. Received an instance of Object",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"pair.writable\" property must be an instance of WritableStream. Received undefined",
            "TypeError|ERR_INVALID_ARG_TYPE|The \"pair.readable\" property must be an instance of ReadableStream. Received undefined",
            "2,2,1,2,1,2",
            "function true"
        ]
    );
}
