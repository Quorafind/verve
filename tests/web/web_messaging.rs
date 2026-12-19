//! Web Messaging standard compliance: `MessagePort` transfer (detach, re-entangle, queued and
//! in-flight messages, doomed target port, transfer from closed port), `MessageEvent` (`isTrusted`,
//! frozen `ports`, `undefined` data), and `BroadcastChannel` validation & worker routing.

use std::time::Duration;

use verve::Runtime;

fn js(rt: &mut Runtime, source: &str) -> String {
    let value = rt.eval(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    verve::print(&value)
}

fn settle(rt: &mut Runtime) {
    for _ in 0..50 {
        if rt.run_due() == 0 && !rt.run_workers() {
            break;
        }
        rt.run_microtasks();
    }
}

#[test]
fn message_port_transfer_validation_detach_and_doomed_target() {
    let mut rt = Runtime::new();
    assert_eq!(
        js(
            &mut rt,
            r#"
            const throwsName = (fn, name) => {
                try { fn(); return false; } catch (e) { return e.name === name; }
            };
            const ch = new MessageChannel();
            const noArg = throwsName(() => ch.port1.postMessage(), "TypeError");
            const nonIter = throwsName(() => ch.port1.postMessage("x", { transfer: null }), "TypeError");
            const unTransferredPort = throwsName(() => ch.port1.postMessage(ch.port2), "DataCloneError");
            const selfTransfer = throwsName(() => ch.port1.postMessage("x", [ch.port1]), "DataCloneError");
            const dupTransfer = throwsName(() => {
                const c = new MessageChannel();
                ch.port1.postMessage("x", [c.port1, c.port1]);
            }, "DataCloneError");

            // Transferring entangled target port does not throw, but detaches it.
            const doomed = new MessageChannel();
            doomed.port1.postMessage("doomed", [doomed.port2]);
            const doomedDetached = throwsName(
                () => structuredClone(null, { transfer: [doomed.port2] }),
                "DataCloneError",
            );

            // Transferring from a closed port still detaches ports and ArrayBuffers.
            const closed = new MessageChannel().port1;
            closed.close();
            const { port1: pA, port2: pB } = new MessageChannel();
            const buf = new ArrayBuffer(8);
            closed.postMessage(0, [buf, pA, pB]);
            const closedDetachedBuf = buf.byteLength === 0;
            const closedDetachedA = throwsName(() => structuredClone(0, { transfer: [pA] }), "DataCloneError");
            const closedDetachedB = throwsName(() => structuredClone(0, { transfer: [pB] }), "DataCloneError");

            JSON.stringify({
                noArg,
                nonIter,
                unTransferredPort,
                selfTransfer,
                dupTransfer,
                doomedDetached,
                closedDetachedBuf,
                closedDetachedA,
                closedDetachedB,
            })
            "#,
        ),
        r#"{"noArg":true,"nonIter":true,"unTransferredPort":true,"selfTransfer":true,"dupTransfer":true,"doomedDetached":true,"closedDetachedBuf":true,"closedDetachedA":true,"closedDetachedB":true}"#,
    );
}

#[test]
fn message_port_transfer_preserves_entanglement_incoming_and_outgoing_order() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        "use strict";
        globalThis.out = { incoming: [], outgoing: [], meta: null };

        // 1. Transferring a port with queued incoming messages moves them to the replacement port.
        const cIn = new MessageChannel();
        const pipe = new MessageChannel();
        cIn.port1.postMessage("queued-1");
        cIn.port1.postMessage(undefined);
        pipe.port1.postMessage(cIn.port2, [cIn.port2]);
        pipe.port2.onmessage = (e) => {
            let frozenThrows = false;
            try { e.ports[0] = null; } catch (err) { frozenThrows = err instanceof TypeError; }
            out.meta = {
                trusted: e.isTrusted,
                sameRef: e.data === e.ports[0],
                frozen: Object.isFrozen(e.ports),
                frozenThrows,
            };
            const moved = e.ports[0];
            moved.onmessage = (ev) => {
                out.incoming.push(ev.data === undefined ? "<undef>" : ev.data);
            };
        };

        // 2. Multi-hop transfer preserves outgoing message order.
        const ch1 = new MessageChannel();
        const ch2 = new MessageChannel();
        const ch3 = new MessageChannel();
        ch2.port2.onmessage = (ev) => {
            ev.ports[0].postMessage("Second");
            ev.ports[0].postMessage("Third");
            ch3.port1.onmessage = (ev2) => {
                ev2.ports[0].postMessage("Fourth");
            };
            ch3.port2.postMessage("hop2", ev.ports);
        };
        ch1.port1.postMessage("First");
        ch2.port1.postMessage("hop1", [ch1.port1]);
        ch1.port2.onmessage = (ev) => out.outgoing.push(ev.data);

        // 3. Transferring both entangled ports keeps queued + post-transfer messages in strict FIFO order.
        out.entangled = [];
        const e1 = new MessageChannel();
        const e2 = new MessageChannel();
        e1.port1.postMessage(1);
        e2.port1.postMessage("t1", [e1.port1]);
        e2.port1.postMessage("t2", [e1.port2]);
        let eCount = 0;
        let eSender;
        e2.port2.onmessage = (ev) => {
            if (eCount === 0) {
                eSender = ev.ports[0];
                eCount = 1;
            } else {
                eSender.postMessage(2);
                ev.ports[0].onmessage = (ev2) => out.entangled.push(ev2.data);
                eSender.postMessage(3);
            }
        };
        "#,
    );
    settle(&mut rt);
    assert_eq!(
        js(&mut rt, "JSON.stringify(out)"),
        r#"{"incoming":["queued-1","<undef>"],"outgoing":["First","Second","Third","Fourth"],"meta":{"trusted":true,"sameRef":true,"frozen":true,"frozenThrows":true},"entangled":[1,2,3]}"#,
    );
}

#[test]
fn broadcast_channel_validates_args_and_routes_to_worker() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        globalThis.heard = [];
        const c = new BroadcastChannel("demo");
        globalThis.zeroArgThrows = (() => {
            try { c.postMessage(); return false; } catch (e) { return e instanceof TypeError; }
        })();
        globalThis.unclonableThrows = (() => {
            try { c.postMessage(() => {}); return false; } catch (e) { return e.name === "DataCloneError"; }
        })();
        c.onmessage = (e) => {
            heard.push({ data: e.data, trusted: e.isTrusted, frozen: Object.isFrozen(e.ports) });
            if (e.data === "from-worker") {
                c.postMessage("from-main");
            }
        };
        const workerSrc = `
            const bc = new BroadcastChannel("demo");
            bc.onmessage = (e) => {
                if (e.data === "from-main") {
                    self.postMessage({ got: e.data, trusted: e.isTrusted });
                    bc.close();
                    self.close();
                }
            };
            bc.postMessage("from-worker");
        `;
        const w = new Worker(URL.createObjectURL(new Blob([workerSrc], { type: "application/javascript" })));
        globalThis.workerReply = null;
        w.onmessage = (e) => {
            workerReply = { data: e.data, trusted: e.isTrusted, isMsgEvent: e instanceof MessageEvent };
        };
        "#,
    );
    for _ in 0..100 {
        if !rt.wait_for_workers(Duration::from_millis(50)) {
            std::thread::sleep(Duration::from_millis(5));
        }
        rt.run_workers();
        rt.run_due();
        rt.run_microtasks();
        if js(&mut rt, "workerReply !== null") == "true" {
            break;
        }
    }
    assert_eq!(
        js(
            &mut rt,
            "JSON.stringify({ zeroArgThrows, unclonableThrows, heard, workerReply })"
        ),
        r#"{"zeroArgThrows":true,"unclonableThrows":true,"heard":[{"data":"from-worker","trusted":true,"frozen":true}],"workerReply":{"data":{"got":"from-main","trusted":true},"trusted":true,"isMsgEvent":true}}"#,
    );
}
