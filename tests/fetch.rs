//! `Headers`, `Request`, `Response` and `FormData`, made and read without any network: bodies
//! from text, bytes, blobs, forms, search params and streams, read once each way.

mod common;

use common::run_async;

#[test]
fn headers_fold_case_sort_and_join() {
    let result = run_async(
        r#"
        const h = new Headers({ 'Content-Type': 'text/plain', 'X-B': '1' });
        h.append('x-b', '2');
        h.append('Set-Cookie', 'a=1');
        h.append('set-cookie', 'b=2');
        const fromPairs = new Headers([['a', ' spaced ']]);
        const copy = new Headers(h);
        copy.set('X-B', 'only');
        const seen = [];
        h.forEach((value, name) => seen.push(name + '=' + value));
        let bad;
        try { h.append('bad name', 'x'); } catch (e) { bad = e.constructor.name; }
        result = [
            h.get('content-type'), h.get('X-B'), h.has('x-b'), h.get('missing'),
            JSON.stringify([...h.keys()]), h.getSetCookie().join(';'), fromPairs.get('A'),
            copy.get('x-b'), h.get('x-b'), seen.join('&'), bad,
            JSON.stringify(Object.fromEntries(new Headers({ b: '2', a: '1' }))),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "text/plain",
            "1, 2",
            "true",
            "null",
            r#"["content-type","set-cookie","set-cookie","x-b"]"#,
            "a=1;b=2",
            "spaced",
            "only",
            "1, 2",
            "content-type=text/plain&set-cookie=a=1&set-cookie=b=2&x-b=1, 2",
            "TypeError",
            r#"{"a":"1","b":"2"}"#,
        ]
    );
}

#[test]
fn responses_read_their_bodies_once_every_way() {
    let result = run_async(
        r#"
        const json = await new Response('{"a":1}').json();
        const text = new Response('hello');
        const t = await text.text();
        let again;
        try { await text.text(); } catch (e) { again = e.constructor.name; }
        const buffer = await new Response(new Uint8Array([1, 2, 3])).arrayBuffer();
        const bytes = await new Response('ab').bytes();
        const blob = await new Response('xyz', { headers: { 'Content-Type': 'Text/Plain' } }).blob();
        const fromBlob = await new Response(new Blob(['from blob'], { type: 'text/x' })).text();
        const stream = new ReadableStream({ start(c) { c.enqueue(new TextEncoder().encode('str')); c.enqueue(new TextEncoder().encode('eam')); c.close(); } });
        const fromStream = await new Response(stream).text();
        const r = new Response('body', { status: 201, statusText: 'Created', headers: { 'X-A': 'b' } });
        const viaBody = [];
        for await (const chunk of new Response('streamed').body) viaBody.push(new TextDecoder().decode(chunk));
        const cloned = new Response('twice');
        const copy = cloned.clone();
        const both = [await cloned.text(), await copy.text()];
        let badStatus;
        try { new Response('', { status: 99 }); } catch (e) { badStatus = e.constructor.name; }
        let nullBody;
        try { new Response('x', { status: 204 }); } catch (e) { nullBody = e.constructor.name; }
        const statics = [Response.error().type, Response.error().status, Response.redirect('https://e.com/x', 301).headers.get('location'), (await Response.json({ ok: true }).json()).ok, Response.json(1).headers.get('content-type')];
        result = [
            json.a, t, again, buffer.byteLength, bytes.constructor.name + bytes.length, blob.type, blob.size, fromBlob,
            fromStream, r.status, r.statusText, r.ok, r.headers.get('x-a'), r.type, r.bodyUsed, new Response(null).body,
            viaBody.join(''), both.join(','), badStatus, nullBody, statics.join(','),
            new Response('x').headers.get('content-type'),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "1",
            "hello",
            "TypeError",
            "3",
            "Uint8Array2",
            "text/plain",
            "3",
            "from blob",
            "stream",
            "201",
            "Created",
            "true",
            "b",
            "default",
            "false",
            "null",
            "streamed",
            "twice,twice",
            "RangeError",
            "TypeError",
            "error,0,https://e.com/x,true,application/json",
            "text/plain;charset=UTF-8",
        ]
    );
}

#[test]
fn requests_resolve_urls_normalize_methods_and_carry_bodies() {
    let result = run_async(
        r#"
        const r = new Request('https://example.com/a/../b?q=1', { method: 'post', body: JSON.stringify({ x: 1 }), headers: { 'Content-Type': 'application/json' } });
        const copy = new Request(r, { headers: { 'X-Extra': '1' } });
        let getBody, badUrl, forbidden;
        try { new Request('https://e.com', { method: 'GET', body: 'x' }); } catch (e) { getBody = e.constructor.name; }
        try { new Request('not a url'); } catch (e) { badUrl = e.constructor.name; }
        try { new Request('https://e.com', { method: 'TRACE' }); } catch (e) { forbidden = e.constructor.name; }
        const controller = new AbortController();
        const withSignal = new Request('https://e.com', { signal: controller.signal });
        result = [
            r.url, r.method, new Request('https://e.com', { method: 'patch' }).method, r.headers.get('content-type'),
            copy.method, copy.headers.get('x-extra'), (await copy.json()).x, r.bodyUsed, getBody, badUrl, forbidden,
            withSignal.signal !== controller.signal && (() => { controller.abort(); return withSignal.signal.aborted; })(), typeof new Request('https://e.com').signal.aborted,
            new Request('https://e.com').credentials, new Request('https://e.com').body,
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "https://example.com/b?q=1",
            "POST",
            "patch",
            "application/json",
            "POST",
            "1",
            "1",
            "true",
            "TypeError",
            "TypeError",
            "TypeError",
            "true",
            "boolean",
            "same-origin",
            "null",
        ]
    );
}

#[test]
fn form_data_holds_text_and_files_and_round_trips() {
    let result = run_async(
        r#"
        const form = new FormData();
        form.append('name', 'Ada');
        form.append('tag', 'a');
        form.append('tag', 'b');
        form.append('file', new Blob(['file body'], { type: 'text/plain' }), 'note.txt');
        form.set('name', 'Grace');
        const file = form.get('file');
        const request = new Request('https://e.com/upload', { method: 'POST', body: form });
        const kind = request.headers.get('content-type');
        const back = await request.formData();
        const backFile = back.get('file');
        const encoded = await new Response(new URLSearchParams({ a: '1', b: 'x y' })).formData();
        const names = [];
        for (const [name] of form) names.push(name);
        result = [
            form.get('name'), form.getAll('tag').join(), form.has('tag'), file.name, file instanceof File, file.size,
            kind.startsWith('multipart/form-data; boundary='), back.get('name'), back.getAll('tag').join(),
            backFile.name, await backFile.text(), backFile.type, encoded.get('b'), names.join(),
            new Response(new URLSearchParams('q=1')).headers.get('content-type'),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "Grace",
            "a,b",
            "true",
            "note.txt",
            "true",
            "9",
            "true",
            "Grace",
            "a,b",
            "note.txt",
            "file body",
            "text/plain",
            "x y",
            "name,tag,tag,file",
            "application/x-www-form-urlencoded;charset=UTF-8",
        ]
    );
}

#[test]
fn form_data_takes_its_overloads_and_iterates_its_entries_live() {
    let result = run_async(
        r#"
        const named = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const make = (pairs) => { const f = new FormData(); for (const [k, v] of pairs) f.append(k, v); return f; };
        const removed = make([['foo', '0'], ['baz', '1'], ['BAR', '2']]);
        const seen = [];
        for (const [name] of removed) { seen.push(name); removed.delete('baz'); }
        const added = make([['a', '0']]);
        const more = [];
        for (const [name] of added) { more.push(name); if (name === 'a') added.append('b', '1'); }
        const iterator = new FormData().entries();
        result = [
            named(() => new FormData(null)), named(() => new FormData({})), named(() => new FormData(undefined)),
            named(() => new FormData().append('a', 'b', 'c')), named(() => new FormData().set('a', new URLSearchParams(), 'c')),
            named(() => new FormData().append('a')), named(() => new FormData().append('a', new Blob(['x']), 'f.txt')),
            seen.join(), more.join(), Object.prototype.toString.call(iterator),
            Object.getPrototypeOf(Object.getPrototypeOf(iterator)) === Object.getPrototypeOf(Object.getPrototypeOf([].values())),
            JSON.stringify(iterator.next()),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "TypeError",
            "TypeError",
            "ok",
            "TypeError",
            "TypeError",
            "TypeError",
            "ok",
            "foo,BAR",
            "a,b",
            "[object FormData Iterator]",
            "true",
            r#"{"done":true}"#,
        ]
    );
}

#[test]
fn headers_webidl_record_custom_iterator_and_live_iteration() {
    let result = run_async(
        r#"
        const named = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const log = [];
        const handler = {};
        for (const p of Object.getOwnPropertyNames(Reflect)) {
            handler[p] = (...args) => { log.push(p + ':' + String(args[1] ?? '')); return Reflect[p](...args); };
        }
        const rec = {};
        Object.defineProperty(rec, 'skip', { value: '0', enumerable: false });
        Object.defineProperty(rec, 'a', { value: { toString() { log.push('toString:a'); return '1'; } }, enumerable: true });
        Object.defineProperty(rec, Symbol.toStringTag, { value: 'ignored', enumerable: false });
        const fromProxy = new Headers(new Proxy(rec, handler));

        const symErr = named(() => new Headers({ a: '1', [Symbol.toStringTag]: 'nope' }));
        const badNameLog = [];
        const badNameErr = named(() => new Headers(new Proxy({ a: 'b', '\uFFFF': 'd' }, {
            get(t, k, r) { badNameLog.push('get:' + String(k)); return Reflect.get(t, k, r); },
            getOwnPropertyDescriptor(t, k) { badNameLog.push('desc:' + String(k)); return Reflect.getOwnPropertyDescriptor(t, k); },
        })));
        const badValErr = named(() => new Headers({ a: '\uFFFF' }));
        const dupKeysErr = named(() => new Headers(new Proxy({ a: '1' }, { ownKeys() { return ['a', 'a']; } })));

        const custom = new Headers({ old: '1' });
        custom[Symbol.iterator] = function* () { yield ['test', 'val']; };
        const fromCustom = new Headers(custom);

        const iterProto = Object.getPrototypeOf(new Headers().keys());
        const nextDesc = Object.getOwnPropertyDescriptor(iterProto, 'next');

        const live = new Headers([['fizz', 'buzz'], ['X-Header', 'test']]);
        const it = live[Symbol.iterator]();
        const steps = [];
        steps.push(it.next().value.join('='));
        live.append('Set-Cookie', 'a=b');
        steps.push(it.next().value.join('='));
        live.append('Accept', 'text/html');
        steps.push(it.next().value.join('='));
        steps.push(it.next().value.join('='));
        live.append('set-cookie', 'c=d');
        steps.push(it.next().value.join('='));
        steps.push(String(it.next().done));

        result = [
            named(() => new Headers(null)),
            named(() => new Headers(1)),
            named(() => new Headers(undefined)),
            fromProxy.get('a'),
            fromProxy.has('skip'),
            log.join('|'),
            symErr,
            badNameErr,
            badNameLog.join('|'),
            badValErr,
            dupKeysErr,
            fromCustom.get('test') + ':' + fromCustom.has('old'),
            Headers.prototype[Symbol.iterator] === Headers.prototype.entries,
            Object.getPrototypeOf(iterProto) === Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]())),
            nextDesc.enumerable && nextDesc.writable && nextDesc.configurable,
            steps.join('|'),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "TypeError",
            "TypeError",
            "ok",
            "1",
            "false",
            "get:Symbol(Symbol.iterator)|ownKeys:|getOwnPropertyDescriptor:skip|getOwnPropertyDescriptor:a|get:a|toString:a|getOwnPropertyDescriptor:Symbol(Symbol.toStringTag)",
            "TypeError",
            "TypeError",
            "get:Symbol(Symbol.iterator)|desc:a|get:a|desc:\u{ffff}",
            "TypeError",
            "TypeError",
            "val:false",
            "true",
            "true",
            "true",
            "fizz=buzz|set-cookie=a=b|set-cookie=a=b|x-header=test|x-header=test|true",
        ]
    );
}

#[test]
fn request_validation_empty_body_consume_and_response_clone_structured_clone() {
    let result = run_async(
        r#"
        const named = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const reqErrors = [
            named(() => new Request('https://e.com', { window: 'x' })),
            named(() => new Request('https://e.com', { window: null })),
            named(() => new Request('https://user:pass@e.com')),
            named(() => new Request('https://e.com', { mode: 'navigate' })),
            named(() => new Request('https://e.com', { mode: 'BAD' })),
            named(() => new Request('https://e.com', { credentials: 'BAD' })),
            named(() => new Request('https://e.com', { cache: 'BAD' })),
            named(() => new Request('https://e.com', { redirect: 'BAD' })),
            named(() => new Request('https://e.com', { referrerPolicy: 'BAD' })),
            named(() => new Request('https://e.com', { referrer: 'http://:invalid' })),
            named(() => new Request('https://e.com', { cache: 'only-if-cached', mode: 'cors' })),
            named(() => new Request('https://e.com', { cache: 'only-if-cached', mode: 'same-origin' })),
            named(() => new Request('https://e.com', { method: 'POST', body: new ReadableStream() })),
            named(() => new Request('https://e.com', { method: 'POST', body: new ReadableStream(), duplex: 'half' })),
            named(() => new Request('https://e.com', { method: 'POST', body: 'hi', duplex: 'full' })),
        ];

        const lockedReq = new Request('https://e.com', { method: 'POST', body: 'abc' });
        lockedReq.body.getReader();
        const fromLockedErr = named(() => new Request(lockedReq));
        const fromLockedWithBody = named(() => new Request(lockedReq, { body: 'xyz' }));

        const emptyResp = new Response();
        const emptyText = await emptyResp.text();
        const emptyRespUsed = emptyResp.bodyUsed;
        const emptyStrResp = new Response('');
        await emptyStrResp.text();
        const emptyStrUsed = emptyStrResp.bodyUsed;
        const emptyReq = new Request('https://e.com');
        await emptyReq.arrayBuffer();
        const emptyReqUsed = emptyReq.bodyUsed;

        const ab = new ArrayBuffer(16);
        new Uint8Array(ab).set([0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15]);
        const dv = new DataView(ab, 2, 8);
        const sResp = new Response(new ReadableStream({ start(c) { c.enqueue(dv); c.close(); } }));
        const sClone = sResp.clone();
        const c1 = (await sResp.body.getReader().read()).value;
        const c2 = (await sClone.body.getReader().read()).value;

        result = [
            reqErrors.join(','),
            fromLockedErr + ':' + fromLockedWithBody,
            emptyText.length + ':' + emptyRespUsed + ':' + emptyStrUsed + ':' + emptyReqUsed,
            (c1 === dv) + ':' + (c2 !== dv) + ':' + (c2 instanceof DataView) + ':' + c2.byteOffset + ':' + c2.byteLength + ':' + c2.getUint8(0) + ':' + c2.getUint8(7),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "TypeError,ok,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,ok,TypeError,ok,TypeError",
            "TypeError:ok",
            "0:false:true:false",
            "true:true:true:2:8:2:9",
        ]
    );
}

#[test]
fn request_follows_abort_signal_and_aborted_body_rejects_synchronously() {
    let result = run_async(
        r#"
        const c1 = new AbortController();
        const reason = new Error('boom');
        c1.abort(reason);
        const r1 = new Request('https://e.com', { signal: c1.signal });
        const cleared = new Request(r1, { signal: null });

        const c2 = new AbortController();
        const r2 = new Request('https://e.com', { signal: c2.signal });
        const r2Clone = r2.clone();
        const order = [];
        r2.signal.addEventListener('abort', () => order.push('orig'));
        r2Clone.signal.addEventListener('abort', () => order.push('clone'));
        c2.abort('stop');

        const err = new DOMException('aborted', 'AbortError');
        const abortedResp = new Response(new ReadableStream({ start(c) { c.error(err); } }));
        const micro = [];
        const p1 = abortedResp.text();
        await Promise.all([
            p1.catch(e => micro.push('reject:' + e.name)),
            Promise.resolve().then(() => micro.push('next')),
        ]);
        let secondErr = 'none';
        try { await abortedResp.text(); } catch (e) { secondErr = e.name; }

        let cancelReason = null;
        const body = new ReadableStream({
            pull(c) { c.enqueue(new Uint8Array([1])); },
            cancel(r) { cancelReason = r; },
        });
        const fp = fetch('https://e.com', { method: 'POST', body, duplex: 'half', signal: c1.signal });
        const syncCanceled = cancelReason === reason;
        let fetchErr = null;
        try { await fp; } catch (e) { fetchErr = e; }

        result = [
            (r1.signal !== c1.signal) + ':' + r1.signal.aborted + ':' + (r1.signal.reason === reason),
            (cleared.signal !== r1.signal) + ':' + cleared.signal.aborted,
            (r2Clone.signal !== r2.signal) + ':' + order.join(',') + ':' + r2Clone.signal.reason,
            micro.join(','),
            secondErr,
            syncCanceled + ':' + (fetchErr === reason),
        ];
    "#,
    );
    assert_eq!(
        result,
        [
            "true:true:true",
            "true:false",
            "true:orig,clone:stop",
            "reject:AbortError,next",
            "AbortError",
            "true:true",
        ]
    );
}

#[test]
fn array_buffer_external_memory_pressure_triggers_full_gc() {
    let mut rt = verve::Runtime::new();
    let before = rt.heap_stats().full_collections;
    // Allocate 48 MiB of short-lived ArrayBuffers (> 32 MiB external GC threshold).
    rt.eval(
        "for (let i = 0; i < 48; i++) { const b = new ArrayBuffer(1024 * 1024); new Uint8Array(b)[0] = i; }",
    )
    .expect("eval");
    let after = rt.heap_stats().full_collections;
    assert!(
        after > before,
        "external ArrayBuffer churn must trigger full GC automatically (before={before}, after={after})"
    );
}
