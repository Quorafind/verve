//! W3C MSE（MediaSource / SourceBuffer / SourceBufferList）DOM 协议与规范行为测试。

mod common;

use std::sync::Arc;

use common::Page;
use verve_dom::{
    AppendMode, CanPlay, EndOfStreamError, MediaCommand, MediaCommandKind as Command,
    MediaUpdate as Update, MseErrorKind, Options,
};

fn mse_page() -> Page {
    let mut page = Page::new(Options {
        url: "https://stream.test/watch".into(),
        media_can_play: Some(Arc::new(|mime: &str| {
            if mime.to_ascii_lowercase().starts_with("video/mp4")
                || mime.to_ascii_lowercase().starts_with("audio/mp4")
            {
                CanPlay::Probably
            } else {
                CanPlay::No
            }
        })),
        ..Options::default()
    });
    page.eval(
        r#"
        globalThis.v = document.createElement('video');
        document.body.append(v);
        globalThis.log = [];
        "#,
    );
    page
}

fn find_load_mse(commands: &[MediaCommand]) -> (MediaCommand, u32) {
    for cmd in commands {
        if let Command::LoadMse { source_id, .. } = cmd.kind {
            return (cmd.clone(), source_id);
        }
    }
    panic!("expected LoadMse command in {commands:?}");
}

#[test]
fn is_type_supported_checks_parser_and_backend() {
    let mut page = mse_page();
    assert_eq!(
        page.eval(
            r#"
            [
                MediaSource.isTypeSupported('video/mp4; codecs="avc1.42E01E"'),
                MediaSource.isTypeSupported('video/mp4; codecs="avc1.42E01E, mp4a.40.2"'),
                MediaSource.isTypeSupported('audio/mp4; codecs="mp4a.40.2"'),
                MediaSource.isTypeSupported('audio/mp4; codecs="opus"'),
                MediaSource.isTypeSupported('video/webm; codecs="vp9, opus"'),
                MediaSource.isTypeSupported('audio/mp4; codecs="avc1.42E01E"'),
                MediaSource.isTypeSupported(''),
                MediaSource.canConstructInDedicatedWorker
            ].join(',')
            "#
        ),
        "true,true,true,true,false,false,false,false"
    );

    // 宿主无解码能力时全部返回 false。
    let mut unsupported = Page::new(Options {
        url: "https://stream.test/none".into(),
        ..Options::default()
    });
    assert_eq!(
        unsupported
            .eval(r#"String(MediaSource.isTypeSupported('video/mp4; codecs="avc1.42E01E"'))"#),
        "false"
    );
}

#[test]
fn object_url_attaches_async_sourceopen_and_preserves_blob_url() {
    let mut page = mse_page();
    page.eval(
        r#"
        globalThis.ms = new MediaSource();
        globalThis.url = URL.createObjectURL(ms);
        const beforeAttach = ms.readyState;
        v.src = url;
        // 同步赋值后立刻注册 sourceopen 必须能收到，且紧跟 revokeObjectURL 不影响已附着对象。
        const syncState = ms.readyState;
        ms.addEventListener('sourceopen', () => log.push('open:' + ms.readyState));
        ms.addEventListener('sourceclose', () => log.push('close:' + ms.readyState));
        URL.revokeObjectURL(url);
        const blobUrl = URL.createObjectURL(new Blob(['hi']));
        globalThis.check = [
            beforeAttach,
            syncState,
            url.startsWith('blob:https://stream.test/'),
            blobUrl.startsWith('blob:https://stream.test/'),
            v.currentSrc === url,
        ].join(',');
        "#,
    );
    assert_eq!(page.eval("check"), "closed,closed,true,true,true");
    assert_eq!(page.eval("log.join(',')"), "open:open");

    let commands = page.document.take_media_commands();
    let (_, source_id) = find_load_mse(&commands);
    assert!(source_id > 0);

    // 移除出 DOM 应触发 sourceclose。
    page.eval("v.remove()");
    assert_eq!(page.eval("log.join(',')"), "open:open,close:closed");
}

#[test]
fn src_object_attach_detach_and_exclusive_ownership() {
    let mut page = mse_page();
    page.eval(
        r#"
        globalThis.ms = new MediaSource();
        ms.addEventListener('sourceopen', () => log.push('open'));
        ms.addEventListener('sourceclose', () => log.push('close'));
        v.srcObject = ms;
        globalThis.sameRef = (v.srcObject === ms);
        globalThis.v2 = document.createElement('video');
        document.body.append(v2);
        v2.addEventListener('error', () => log.push('v2err:' + v2.error.code));
        "#,
    );
    assert_eq!(page.eval("sameRef"), "true");
    assert_eq!(page.eval("log.join(',')"), "open");

    // 同一已占用的 MediaSource 挂载到第二个元素会报错。
    page.eval("v2.srcObject = ms");
    assert_eq!(page.eval("log.join(',')"), "open,v2err:4");

    // 解除原元素 srcObject 触发 sourceclose。
    page.eval("v.srcObject = null");
    assert_eq!(
        page.eval("String(v.srcObject) + '|' + log.join(',')"),
        "null|open,v2err:4,close"
    );
}

fn push_buffer_updated(
    page: &mut Page,
    load_cmd: &MediaCommand,
    source_id: u32,
    buffer_id: u32,
    request_id: u64,
    buffered: Vec<(f64, f64)>,
    duration: Option<f64>,
) {
    assert!(
        page.document
            .media_update(
                &mut page.runtime,
                load_cmd.node,
                load_cmd.generation,
                Update::MseBufferUpdated {
                    source_id,
                    buffer_id,
                    request_id,
                    buffered,
                    timestamp_offset: None,
                    active: true,
                    duration,
                },
            )
            .expect("update buffer")
    );
}

fn find_append_req(commands: &[MediaCommand], source_id: u32, payload: &[u8]) -> (u32, u64) {
    commands
        .iter()
        .find_map(|cmd| match &cmd.kind {
            Command::MseAppendBuffer {
                source_id: sid,
                buffer_id,
                data,
                mode,
                ..
            } if *sid == source_id && *mode == AppendMode::Segments && data.as_ref() == payload => {
                Some((*buffer_id, cmd.request_id))
            }
            _ => None,
        })
        .expect("matching append command")
}

#[test]
fn source_buffer_append_events_order_and_dual_track_intersection() {
    let mut page = mse_page();
    page.eval(
        r#"
        globalThis.ms = new MediaSource();
        ms.sourceBuffers.addEventListener('addsourcebuffer', () => log.push('sbl:add'));
        ms.activeSourceBuffers.addEventListener('addsourcebuffer', () => log.push('active:add'));
        ms.addEventListener('sourceended', () => log.push('sourceended'));
        v.src = URL.createObjectURL(ms);
        "#,
    );
    let (load_cmd, source_id) = find_load_mse(&page.document.take_media_commands());
    page.eval(
        r#"
        globalThis.vsb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
        globalThis.asb = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"');
        for (const ev of ['updatestart', 'update', 'updateend', 'error', 'abort']) {
            vsb.addEventListener(ev, () => log.push('v:' + ev + ':' + vsb.updating));
        }
        globalThis.listInfo = [
            ms.sourceBuffers.length,
            ms.sourceBuffers[0] === vsb,
            ms.sourceBuffers[1] === asb,
            Array.from(ms.sourceBuffers).length,
        ].join(',');
        vsb.appendBuffer(new Uint8Array([1, 2, 3, 4]));
        asb.appendBuffer(new Uint8Array([9, 8]));
        globalThis.syncUpdating = vsb.updating && asb.updating;
        "#,
    );
    assert_eq!(page.eval("listInfo"), "2,true,true,2");
    assert_eq!(page.eval("syncUpdating"), "true");

    let cmds = page.document.take_media_commands();
    let (v_buf, v_req) = find_append_req(&cmds, source_id, &[1, 2, 3, 4]);
    let (a_buf, a_req) = find_append_req(&cmds, source_id, &[9, 8]);
    push_buffer_updated(
        &mut page,
        &load_cmd,
        source_id,
        v_buf,
        v_req,
        vec![(0.0, 5.0)],
        Some(10.0),
    );
    push_buffer_updated(
        &mut page,
        &load_cmd,
        source_id,
        a_buf,
        a_req,
        vec![(0.0, 4.8)],
        None,
    );

    assert_eq!(
        page.eval(
            "[ms.activeSourceBuffers.length,ms.duration,v.duration,v.buffered.length,v.buffered.start(0),v.buffered.end(0),v.seekable.end(0)].join(',')"
        ),
        "2,10,10,1,0,4.8,10"
    );
    let log = page.eval("log.join(',')");
    let pos_start = log.find("v:updatestart:true").expect("updatestart");
    let pos_upd = log.find("v:update:false").expect("update");
    let pos_end = log.find("v:updateend:false").expect("updateend");
    assert!(pos_start < pos_upd && pos_upd < pos_end, "log={log}");

    page.eval("ms.endOfStream()");
    assert_eq!(
        page.eval("[ms.readyState, v.buffered.end(0)].join(',')"),
        "ended,5"
    );
    assert!(page.document.take_media_commands().iter().any(|c| matches!(
        c.kind,
        Command::MseEndOfStream { source_id: sid, error: None } if sid == source_id
    )));
}

#[test]
fn abort_cancels_in_flight_update_and_ignores_stale_reply() {
    let mut page = mse_page();
    page.eval("globalThis.ms = new MediaSource(); v.srcObject = ms;");
    let (load_cmd, source_id) = find_load_mse(&page.document.take_media_commands());
    page.eval(
        r#"
        globalThis.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
        for (const ev of ['updatestart', 'update', 'updateend', 'error', 'abort']) {
            sb.addEventListener(ev, () => log.push(ev));
        }
        sb.appendBuffer(new Uint8Array([7, 7]));
        let busyErr = '';
        try { sb.appendBuffer(new Uint8Array([1])); } catch (e) { busyErr = e.name; }
        let durErr = '';
        try { ms.duration = 20; } catch (e) { durErr = e.name; }
        globalThis.errs = busyErr + ',' + durErr;
        sb.abort();
        "#,
    );
    assert_eq!(page.eval("errs"), "InvalidStateError,InvalidStateError");
    assert_eq!(page.eval("sb.updating"), "false");
    assert_eq!(page.eval("log.join(',')"), "updatestart,abort,updateend");

    let (buffer_id, stale_req) = page
        .document
        .take_media_commands()
        .into_iter()
        .find_map(|c| match c.kind {
            Command::MseAppendBuffer { buffer_id, .. } => Some((buffer_id, c.request_id)),
            _ => None,
        })
        .expect("append cmd");
    assert!(
        !page
            .document
            .media_update(
                &mut page.runtime,
                load_cmd.node,
                load_cmd.generation,
                Update::MseBufferUpdated {
                    source_id,
                    buffer_id,
                    request_id: stale_req,
                    buffered: vec![(0.0, 1.0)],
                    timestamp_offset: None,
                    active: true,
                    duration: None,
                },
            )
            .expect("stale update")
    );
}

#[test]
fn reopen_on_ended_and_decode_error_ends_stream() {
    let mut page = mse_page();
    page.eval("globalThis.ms = new MediaSource(); v.srcObject = ms;");
    let (load_cmd, source_id) = find_load_mse(&page.document.take_media_commands());
    page.eval(
        r#"
        globalThis.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
        ms.addEventListener('sourceopen', () => log.push('reopen'));
        ms.endOfStream();
        sb.appendBuffer(new Uint8Array([5]));
        "#,
    );
    let (buffer_id, req2) = page
        .document
        .take_media_commands()
        .into_iter()
        .find_map(|c| match c.kind {
            Command::MseAppendBuffer { buffer_id, .. } => Some((buffer_id, c.request_id)),
            _ => None,
        })
        .expect("append");
    assert_eq!(page.eval("ms.readyState"), "open");
    assert!(
        page.document
            .media_update(
                &mut page.runtime,
                load_cmd.node,
                load_cmd.generation,
                Update::MseBufferError {
                    source_id,
                    buffer_id,
                    request_id: req2,
                    kind: MseErrorKind::Decode,
                    message: "corrupt moof".into(),
                },
            )
            .expect("decode error update")
    );
    assert_eq!(
        page.eval("[ms.readyState, v.error && v.error.code].join(',')"),
        "ended,4"
    );
    let _ = EndOfStreamError::Decode;
}

#[test]
fn live_seekable_range_and_remove_change_type() {
    let mut page = mse_page();
    page.eval(
        r#"
        globalThis.ms = new MediaSource();
        v.srcObject = ms;
        "#,
    );
    let _ = page.document.take_media_commands();
    page.eval(
        r#"
        ms.duration = Infinity;
        ms.setLiveSeekableRange(12.5, 42.5);
        globalThis.r1 = [v.seekable.length, v.seekable.start(0), v.seekable.end(0)].join(',');
        ms.clearLiveSeekableRange();
        globalThis.r2 = String(v.seekable.length);
        const sb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
        sb.mode = 'sequence';
        sb.timestampOffset = 1.5;
        sb.appendWindowStart = 0.5;
        sb.appendWindowEnd = 9.5;
        sb.changeType('video/mp4; codecs="hvc1.1.6.L93.B0"');
        sb.remove(0, 2);
        globalThis.sbState = [sb.mode, sb.timestampOffset, sb.appendWindowStart, sb.appendWindowEnd, sb.updating].join(',');
        "#,
    );
    assert_eq!(page.eval("r1"), "1,12.5,42.5");
    assert_eq!(page.eval("r2"), "0");
    assert_eq!(page.eval("sbState"), "sequence,1.5,0.5,9.5,true");
    let cmds = page.document.take_media_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c.kind, Command::MseChangeType { .. }))
    );
    assert!(cmds.iter().any(
        |c| matches!(c.kind, Command::MseRemoveRange { start, end, .. } if start == 0. && end == 2.)
    ));
}

fn setup_playing_mse(page: &mut Page) -> (MediaCommand, u32, u32) {
    page.eval(
        r#"
        v.muted = true;
        for (const ev of ['waiting', 'canplay', 'playing']) {
            v.addEventListener(ev, () => log.push(ev + ':' + v.readyState));
        }
        globalThis.ms = new MediaSource();
        v.srcObject = ms;
        "#,
    );
    let (load_cmd, source_id) = find_load_mse(&page.document.take_media_commands());
    page.eval(
        r#"
        globalThis.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
        sb.appendBuffer(new Uint8Array([1, 2, 3]));
        "#,
    );
    let cmds = page.document.take_media_commands();
    let (buffer_id, req1) = cmds
        .iter()
        .find_map(|c| match c.kind {
            Command::MseAppendBuffer { buffer_id, .. } => Some((buffer_id, c.request_id)),
            _ => None,
        })
        .expect("append1");
    for upd in [
        Update::MseBufferUpdated {
            source_id,
            buffer_id,
            request_id: req1,
            buffered: vec![(0.0, 5.0)],
            timestamp_offset: None,
            active: true,
            duration: Some(30.0),
        },
        Update::Metadata {
            duration: 30.0,
            width: 640,
            height: 360,
            seekable: true,
        },
        Update::FrameReady,
    ] {
        page.document
            .media_update(&mut page.runtime, load_cmd.node, load_cmd.generation, upd)
            .expect("init update");
    }
    page.eval("v.play().catch(() => {});");
    let play_req = page
        .document
        .take_media_commands()
        .into_iter()
        .find(|c| matches!(c.kind, Command::Play))
        .expect("play")
        .request_id;
    page.document
        .media_update(
            &mut page.runtime,
            load_cmd.node,
            load_cmd.generation,
            Update::Playing {
                request_id: play_req,
            },
        )
        .expect("playing");
    page.eval("log.length = 0;");
    (load_cmd, source_id, buffer_id)
}

#[test]
fn mse_ready_state_drops_to_waiting_on_underrun_and_recovers_on_append() {
    let mut page = mse_page();
    let (load_cmd, source_id, buffer_id) = setup_playing_mse(&mut page);

    // 播放到已缓冲终点 5.0s：应降级为 HAVE_CURRENT_DATA(2) 并派发 waiting。
    page.document
        .media_update(
            &mut page.runtime,
            load_cmd.node,
            load_cmd.generation,
            Update::Time { current_time: 5.0 },
        )
        .expect("time underrun");
    assert_eq!(page.eval("String(v.readyState)"), "2");
    assert_eq!(page.eval("log.join(',')"), "waiting:2");

    // 追加后续缓冲至 10.0s：应升回 HAVE_FUTURE_DATA(3) 并依次派发 canplay、playing。
    page.eval("log.length = 0; sb.appendBuffer(new Uint8Array([4, 5, 6]));");
    let req2 = page
        .document
        .take_media_commands()
        .into_iter()
        .find(|c| matches!(c.kind, Command::MseAppendBuffer { .. }))
        .expect("append2")
        .request_id;
    page.document
        .media_update(
            &mut page.runtime,
            load_cmd.node,
            load_cmd.generation,
            Update::MseBufferUpdated {
                source_id,
                buffer_id,
                request_id: req2,
                buffered: vec![(0.0, 10.0)],
                timestamp_offset: None,
                active: true,
                duration: Some(30.0),
            },
        )
        .expect("buf2");
    assert_eq!(page.eval("String(v.readyState)"), "3");
    assert_eq!(page.eval("log.join(',')"), "canplay:3,playing:3");
}

#[test]
fn mse_detached_source_and_buffers_reclaim_after_gc_and_sweep() {
    let mut page = mse_page();
    page.eval(
        "var ms = new MediaSource();\
         var url = URL.createObjectURL(ms);\
         v.src = url;",
    );
    page.runtime.run_microtasks();
    page.eval(
        "var sb = ms.addSourceBuffer('video/mp4; codecs=\"avc1.42E01E\"');\
         var wrMs = new WeakRef(ms);\
         var wrSb = new WeakRef(sb);\
         v.removeAttribute('src');\
         v.load();\
         URL.revokeObjectURL(url);\
         ms = null;\
         sb = null;",
    );
    page.runtime.run_microtasks();
    page.document.sweep(&mut page.runtime);
    assert_eq!(
        page.eval("String(wrMs.deref() === undefined && wrSb.deref() === undefined)"),
        "true",
        "detached MediaSource and SourceBuffer must not be retained by host strong refs"
    );
}
