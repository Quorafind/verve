//! 媒体矩阵只注入真实宿主回执，不靠计时器模拟解码或播放。

#![allow(
    clippy::unwrap_used,
    reason = "the helpers outside a `#[test]` build fixtures; a failure there is the test failing"
)]

use std::sync::Arc;

use crate::common::{Page, on_page};
use verve_dom::{
    AutoplayPolicy, CanPlay, MediaCommand, MediaCommandKind as Command, MediaUpdate as Update,
    Options,
};

fn video() -> Page {
    let mut page = Page::new(Options {
        url: "https://pet.test/app/index.html".into(),
        autoplay_policy: AutoplayPolicy::AllowAll,
        ..Options::default()
    });
    page.eval(
        r#"
        globalThis.v = document.createElement('video');
        v.id = 'pet'; document.body.append(v);
        globalThis.events = []; globalThis.result = 'pending';
        for (const name of ['loadedmetadata', 'loadeddata', 'canplay', 'play', 'playing',
                            'pause', 'timeupdate', 'ended', 'error', 'seeking', 'seeked'])
            v.addEventListener(name, () => events.push(name));
        "#,
    );
    page
}

fn load(page: &mut Page) -> MediaCommand {
    page.eval("v.src = 'blob:pet'; v.load()");
    let commands = page.document.take_media_commands();
    assert_eq!(commands.len(), 1, "superseded loads must not escape");
    assert!(matches!(&commands[0].kind, Command::Load { src, .. } if src == "blob:pet"));
    commands.into_iter().next().unwrap()
}

fn update(page: &mut Page, command: &MediaCommand, feedback: Update) -> bool {
    page.document
        .media_update(
            &mut page.runtime,
            command.node,
            command.generation,
            feedback,
        )
        .expect("valid host feedback")
}

fn ready(page: &mut Page, command: &MediaCommand) {
    assert!(update(
        page,
        command,
        Update::Metadata {
            duration: 4.,
            width: 320,
            height: 240,
            seekable: true,
        }
    ));
    assert!(update(page, command, Update::FrameReady));
}

#[test]
fn initial_and_unacknowledged_media_never_become_ready() {
    on_page(|| {
        let mut page = video();
        assert_eq!(page.eval("[v.paused, v.ended, v.currentTime, Number.isNaN(v.duration), v.readyState, v.videoWidth, v.videoHeight, v.muted, v.loop, v.playbackRate].join('|')"), "true|false|0|true|0|0|0|false|false|1");
        let command = load(&mut page);
        page.eval("v.play().then(() => result = 'ok', e => result = e.name)");
        page.settle();
        assert_eq!(
            page.eval("[result, v.readyState, events.join(',')].join('|')"),
            "pending|0|"
        );
        assert_eq!(
            page.document.snapshot().media[&command.node].generation,
            command.generation
        );
    });
}

#[test]
fn only_metadata_then_actual_frame_dispatch_readiness_once() {
    on_page(|| {
        let mut page = video();
        let command = load(&mut page);
        assert!(
            page.document
                .media_update(
                    &mut page.runtime,
                    command.node,
                    command.generation,
                    Update::FrameReady
                )
                .is_err()
        );
        assert_eq!(page.eval("events.length"), "0");
        assert!(update(
            &mut page,
            &command,
            Update::Metadata {
                duration: 4.,
                width: 320,
                height: 240,
                seekable: true
            }
        ));
        assert_eq!(page.eval("[v.readyState, v.duration, v.videoWidth, v.videoHeight, events.join(',')].join('|')"), "1|4|320|240|loadedmetadata");
        assert!(update(&mut page, &command, Update::FrameReady));
        assert!(!update(&mut page, &command, Update::FrameReady));
        assert_eq!(
            page.eval("[v.readyState, events.join(',')].join('|')"),
            "3|loadedmetadata,loadeddata,canplay"
        );
        let snapshot = page.document.snapshot();
        assert_eq!(snapshot.media[&command.node].width, 320);
        assert_eq!(snapshot.media[&command.node].height, 240);
    });
}

#[test]
fn play_pause_end_and_promises_follow_matching_host_results() {
    on_page(|| {
        let mut page = video();
        let source = load(&mut page);
        ready(&mut page, &source);
        page.eval("events.length = 0; v.play().then(() => result = 'ok', e => result = e.name)");
        let play = page.document.take_media_commands().pop().unwrap();
        assert!(matches!(play.kind, Command::Play));
        assert_eq!(page.eval("result"), "pending");
        assert!(update(
            &mut page,
            &play,
            Update::Playing {
                request_id: play.request_id
            }
        ));
        assert_eq!(
            page.eval("[result, v.paused, events.join(',')].join('|')"),
            "ok|false|play,playing"
        );
        assert!(update(&mut page, &play, Update::Time { current_time: 1.5 }));
        page.eval("v.pause()");
        let pause = page.document.take_media_commands().pop().unwrap();
        assert!(matches!(pause.kind, Command::Pause));
        assert!(!update(
            &mut page,
            &play,
            Update::Playing {
                request_id: play.request_id
            }
        ));
        assert!(update(
            &mut page,
            &pause,
            Update::Paused {
                request_id: pause.request_id
            }
        ));
        page.eval("v.play().then(() => result = 'again')");
        let play = page.document.take_media_commands().pop().unwrap();
        update(
            &mut page,
            &play,
            Update::Playing {
                request_id: play.request_id,
            },
        );
        update(&mut page, &play, Update::Ended);
        assert_eq!(page.eval("[result, v.paused, v.ended, v.currentTime, events.filter(x => x === 'ended').length].join('|')"), "again|true|true|4|1");
        assert!(!update(&mut page, &play, Update::Ended));
    });
}

#[test]
fn source_replacement_load_and_reentrant_listeners_invalidate_old_results() {
    on_page(|| {
        let mut page = video();
        let old = load(&mut page);
        page.eval("v.play().catch(e => result = e.name); v.setAttribute('src', 'next.webm')");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("result"), "AbortError");
        let new = page.document.take_media_commands().pop().unwrap();
        assert!(new.generation > old.generation);
        assert!(!update(
            &mut page,
            &old,
            Update::Metadata {
                duration: 9.,
                width: 9,
                height: 9,
                seekable: true
            }
        ));
        page.eval("v.onloadeddata = () => { v.src = 'last.webm'; }");
        ready(&mut page, &new);
        assert_eq!(
            page.eval("[v.readyState, events.includes('canplay')].join('|')"),
            "0|false"
        );
        let last = page.document.take_media_commands().pop().unwrap();
        assert!(last.generation > new.generation);
        assert!(!update(&mut page, &new, Update::Ended));
        page.eval("v.load()");
        let reloaded = page.document.take_media_commands().pop().unwrap();
        assert!(reloaded.generation > last.generation);
    });
}

#[test]
fn host_failures_and_pause_reject_instead_of_faking_play_success() {
    on_page(|| {
        let mut page = video();
        let source = load(&mut page);
        ready(&mut page, &source);
        page.eval("events.length = 0; v.play().catch(e => result = e.name)");
        let play = page.document.take_media_commands().pop().unwrap();
        update(
            &mut page,
            &play,
            Update::CommandFailed {
                request_id: play.request_id,
                message: "decoder refused playback".into(),
            },
        );
        assert_eq!(
            page.eval("[result, v.paused, v.error.message, events.join(',')].join('|')"),
            "NotSupportedError|true|decoder refused playback|error"
        );
        page.eval("v.play().catch(e => result = e.name); v.pause()");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("result"), "AbortError");
        update(
            &mut page,
            &source,
            Update::Error {
                code: 3,
                message: "invalid VP9".into(),
            },
        );
        assert_eq!(
            page.eval("[v.error.code, v.error.message, v.readyState].join('|')"),
            "3|invalid VP9|0"
        );
        assert!(!update(&mut page, &source, Update::FrameReady));
    });
}

#[test]
fn seek_settings_and_loop_have_explicit_commands_and_no_optimistic_seek() {
    on_page(|| {
        let mut page = video();
        let source = load(&mut page);
        assert!(page.try_eval("v.currentTime = 2").is_err());
        ready(&mut page, &source);
        page.eval("v.muted = true; v.loop = true; v.playbackRate = 2; v.currentTime = 2");
        let commands = page.document.take_media_commands();
        assert!(
            commands
                .iter()
                .any(|c| matches!(c.kind, Command::SetMuted { muted: true }))
        );
        assert!(
            commands
                .iter()
                .any(|c| matches!(c.kind, Command::SetLoop { looping: true }))
        );
        assert!(
            commands
                .iter()
                .any(|c| matches!(c.kind, Command::SetPlaybackRate { rate: 2. }))
        );
        let seek = commands
            .into_iter()
            .find(|c| matches!(c.kind, Command::Seek { .. }))
            .unwrap();
        assert_eq!(page.eval("[v.currentTime, v.seeking].join('|')"), "0|true");
        update(
            &mut page,
            &seek,
            Update::CommandFailed {
                request_id: seek.request_id,
                message: "seek unsupported".into(),
            },
        );
        assert_eq!(page.eval("[v.currentTime, v.seeking].join('|')"), "0|false");
        page.eval("v.currentTime = 1");
        let seek = page.document.take_media_commands().pop().unwrap();
        update(
            &mut page,
            &seek,
            Update::Seeked {
                request_id: seek.request_id,
                current_time: 1.,
            },
        );
        assert_eq!(page.eval("[v.currentTime, v.seeking].join('|')"), "1|false");
        assert!(page.try_eval("v.playbackRate = -1").is_err());
        page.eval("v.play().catch(() => {})");
        let play = page.document.take_media_commands().pop().unwrap();
        update(
            &mut page,
            &play,
            Update::Playing {
                request_id: play.request_id,
            },
        );
        update(&mut page, &source, Update::Ended);
        assert_eq!(
            page.eval("[v.ended, events.includes('ended')].join('|')"),
            "false|false"
        );
        assert!(
            page.document
                .take_media_commands()
                .iter()
                .any(|c| matches!(c.kind, Command::Seek { current_time: 0. }))
        );
    });
}

#[test]
fn removal_and_collection_dispose_media_without_rooting_detached_nodes() {
    on_page(|| {
        let mut page = video();
        let baseline = page.document.dom().len() - 1;
        let source = load(&mut page);
        page.eval("globalThis.promise = v.play().catch(e => result = e.name); v.remove()");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("result"), "AbortError");
        let commands = page.document.take_media_commands();
        assert_eq!(commands.len(), 1);
        assert!(matches!(commands[0].kind, Command::Dispose));
        assert!(!update(&mut page, &source, Update::FrameReady));
        page.eval("v = null; promise = null");
        page.document.sweep(&mut page.runtime);
        assert_eq!(page.document.dom().len(), baseline);
        assert!(!page.document.snapshot().media.contains_key(&source.node));
        assert!(!update(&mut page, &source, Update::Ended));
        page.eval("(() => { const n = document.createElement('video'); n.src = 'blob:discard'; n.play().then(() => n.id); })()");
        page.document.sweep(&mut page.runtime);
        assert_eq!(page.document.dom().len(), baseline);
    });
}

#[test]
fn reused_slots_and_retained_promises_do_not_resurrect_media_nodes() {
    on_page(|| {
        let mut page = video();
        let old = load(&mut page);
        page.eval("v.remove(); v = null");
        page.document.sweep(&mut page.runtime);
        // Dispose 在 sweep 后仍要交给宿主释放旧代，不能随状态一起丢弃。
        let disposal = page.document.take_media_commands();
        assert_eq!(disposal.len(), 1);
        assert!(matches!(disposal[0].kind, Command::Dispose));
        page.eval("globalThis.next = document.createElement('video'); next.id = 'new'; document.body.append(next); next.src = 'new.webm'");
        let new = page.document.take_media_commands().pop().unwrap();
        assert_ne!(new.node, old.node);
        assert!(new.generation > old.generation);
        assert!(!update(
            &mut page,
            &old,
            Update::Metadata {
                duration: 99.,
                width: 99,
                height: 99,
                seekable: true
            }
        ));
        assert_eq!(page.eval("next.readyState"), "0");
        page.eval(
            r#"
            globalThis.retained = (() => {
                const detached = document.createElement('video');
                detached.src = 'detached.webm';
                const promise = detached.play();
                promise.catch(e => result = e.name);
                return promise;
            })();
        "#,
        );
        let count = page.document.dom().len();
        page.document.sweep(&mut page.runtime);
        page.runtime.run_microtasks();
        assert_eq!(page.document.dom().len(), count - 1);
        assert_eq!(page.eval("result"), "AbortError");
    });
}

#[test]
fn clearing_source_keeps_disposal_and_rejects_late_results() {
    on_page(|| {
        let mut page = video();
        let old = load(&mut page);
        page.eval("v.play().catch(e => result = e.name); v.src = ''; v.load(); v.load()");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("result"), "AbortError");
        let commands = page.document.take_media_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].generation, old.generation);
        assert!(matches!(commands[0].kind, Command::Dispose));
        assert!(!update(&mut page, &old, Update::FrameReady));
        assert_eq!(
            page.eval("[v.currentSrc, v.readyState, Number.isNaN(v.duration)].join('|')"),
            "|0|true"
        );
        page.eval("v.play().catch(e => result = e.name)");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("result"), "NotSupportedError");
    });
}

#[test]
fn host_capabilities_and_preserved_settings_are_explicit() {
    on_page(|| {
        let mut page = video();
        page.eval("v.muted = true; v.defaultMuted = false; v.loop = true; v.playbackRate = 2");
        let source = load(&mut page);
        assert!(
            matches!(source.kind, Command::Load { settings, .. } if settings.muted && settings.looping && settings.playback_rate == 2.)
        );
        assert_eq!(
            page.eval("[v.muted, v.defaultMuted].join('|')"),
            "true|false"
        );
        update(
            &mut page,
            &source,
            Update::Metadata {
                duration: 4.,
                width: 1,
                height: 1,
                seekable: false,
            },
        );
        assert!(page.try_eval("v.currentTime = 1").is_err());
        assert!(page.try_eval("v.fastSeek(1)").is_err());
        assert!(page.document.take_media_commands().is_empty());
        update(&mut page, &source, Update::FrameReady);
        page.eval("v.play().catch(e => result = e.name)");
        page.document.take_media_commands();
        update(
            &mut page,
            &source,
            Update::Error {
                code: 3,
                message: "decoder failed".into(),
            },
        );
        assert_eq!(
            page.eval("[result, v.error.message].join('|')"),
            "NotSupportedError|decoder failed"
        );
        let mut foreign = verve::Runtime::new();
        assert!(
            page.document
                .media_update(
                    &mut foreign,
                    source.node,
                    source.generation,
                    Update::FrameReady
                )
                .is_err()
        );
    });
}

#[test]
fn repeated_play_seek_and_end_handlers_keep_request_identity() {
    on_page(|| {
        let mut page = video();
        let source = load(&mut page);
        ready(&mut page, &source);
        page.eval("globalThis.results = []; v.play().then(() => results.push(1)); v.play().then(() => results.push(2))");
        let commands = page.document.take_media_commands();
        assert_eq!(commands.len(), 1);
        let play = &commands[0];
        update(
            &mut page,
            play,
            Update::Playing {
                request_id: play.request_id,
            },
        );
        assert_eq!(page.eval("results.join(',')"), "1,2");
        page.eval("v.currentTime = 1");
        let first = page.document.take_media_commands().pop().unwrap();
        page.eval("v.currentTime = 2");
        let second = page.document.take_media_commands().pop().unwrap();
        assert!(!update(
            &mut page,
            &first,
            Update::Seeked {
                request_id: first.request_id,
                current_time: 1.
            }
        ));
        assert!(!update(
            &mut page,
            &source,
            Update::Time { current_time: 0.5 }
        ));
        update(
            &mut page,
            &second,
            Update::Seeked {
                request_id: second.request_id,
                current_time: 2.,
            },
        );
        assert_eq!(page.eval("v.currentTime"), "2");
        page.eval(
            "v.onended = () => v.play().then(() => results.push(3), e => results.push(e.name))",
        );
        update(&mut page, &source, Update::Ended);
        let commands = page.document.take_media_commands();
        let seek = commands
            .iter()
            .find(|c| matches!(c.kind, Command::Seek { .. }))
            .unwrap();
        let play = commands
            .iter()
            .find(|c| matches!(c.kind, Command::Play))
            .unwrap();
        update(
            &mut page,
            seek,
            Update::Seeked {
                request_id: seek.request_id,
                current_time: 0.,
            },
        );
        update(
            &mut page,
            play,
            Update::Playing {
                request_id: play.request_id,
            },
        );
        assert_eq!(
            page.eval("[results.join(','), v.ended, v.paused].join('|')"),
            "1,2,3|false|false"
        );
    });
}

#[test]
fn can_play_type_delegates_to_host_capability_checker() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowAll,
            media_can_play: Some(Arc::new(|mime| {
                let lower = mime.to_ascii_lowercase();
                if lower.starts_with("video/mp4") {
                    if lower.contains("codecs=") {
                        CanPlay::Probably
                    } else {
                        CanPlay::Maybe
                    }
                } else {
                    CanPlay::No
                }
            })),
            ..Options::default()
        });
        assert_eq!(
            page.eval(
                r#"(() => {
                    const v = document.createElement('video');
                    return [
                        v.canPlayType('video/mp4; codecs="avc1.42E01E"'),
                        v.canPlayType('video/mp4'),
                        v.canPlayType('video/ogg'),
                        v.canPlayType(''),
                    ].join('|');
                })()"#
            ),
            "probably|maybe||"
        );
    });
}

#[test]
#[allow(clippy::too_many_lines)]
fn source_elements_filter_by_type_and_fall_back_on_error() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowAll,
            media_can_play: Some(Arc::new(|mime| {
                if mime.to_ascii_lowercase().starts_with("video/mp4") {
                    CanPlay::Maybe
                } else {
                    CanPlay::No
                }
            })),
            ..Options::default()
        });
        page.eval(
            r#"
            globalThis.v = document.createElement('video');
            globalThis.errs = []; globalThis.playResult = 'pending';
            const mk = (src, type, tag) => {
                const s = document.createElement('source');
                s.src = src; s.type = type;
                s.addEventListener('error', () => errs.push(tag));
                return s;
            };
            v.append(
                mk('skip.ogv', 'video/ogg', 's0'),
                mk('bad.mp4', 'video/mp4', 's1'),
                mk('good.mp4', 'video/mp4', 's2'),
            );
            v.addEventListener('error', () => errs.push('video'));
            document.body.append(v);
            v.play().then(() => playResult = 'ok', e => playResult = e.name);
            "#,
        );
        let first_load = page
            .document
            .take_media_commands()
            .into_iter()
            .find(|c| matches!(c.kind, Command::Load { .. }))
            .expect("first valid <source> emits Load");
        assert!(
            matches!(&first_load.kind, Command::Load { src, .. } if src == "https://pet.test/app/bad.mp4")
        );
        assert_eq!(page.eval("errs.join(',')"), "s0");
        assert!(update(
            &mut page,
            &first_load,
            Update::Error {
                code: 3,
                message: "corrupt mp4".into()
            }
        ));
        assert_eq!(
            page.eval("[errs.join(','), playResult].join('|')"),
            "s0,s1|pending"
        );
        let fallback = page.document.take_media_commands();
        let second_load = fallback
            .iter()
            .find(|c| matches!(c.kind, Command::Load { .. }))
            .unwrap()
            .clone();
        let second_play = fallback
            .iter()
            .find(|c| matches!(c.kind, Command::Play))
            .unwrap()
            .clone();
        assert!(
            matches!(&second_load.kind, Command::Load { src, .. } if src == "https://pet.test/app/good.mp4")
        );
        ready(&mut page, &second_load);
        assert!(update(
            &mut page,
            &second_play,
            Update::Playing {
                request_id: second_play.request_id
            }
        ));
        assert_eq!(
            page.eval("[playResult, v.paused, v.currentSrc, errs.join(',')].join('|')"),
            "ok|false|https://pet.test/app/good.mp4|s0,s1"
        );
    });
}

#[test]
fn autoplay_respects_policy_and_muted_or_user_activation() {
    on_page(|| {
        // Default browser policy (AllowMuted): unmuted autoplay stays paused; muted autoplay fires Play.
        let mut page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowMuted,
            ..Options::default()
        });
        page.eval(
            r#"
            globalThis.loud = document.createElement('video');
            loud.autoplay = true; loud.src = 'loud.mp4';
            globalThis.quiet = document.createElement('video');
            quiet.autoplay = true; quiet.muted = true; quiet.src = 'quiet.mp4';
            document.body.append(loud, quiet);
            "#,
        );
        let cmds = page.document.take_media_commands();
        assert_eq!(cmds.len(), 2);
        let loud_load = cmds[0].clone();
        let quiet_load = cmds[1].clone();
        ready(&mut page, &loud_load);
        assert!(
            page.document.take_media_commands().is_empty(),
            "unmuted autoplay blocked without user activation"
        );
        ready(&mut page, &quiet_load);
        let quiet_cmds = page.document.take_media_commands();
        assert!(
            quiet_cmds.iter().any(|c| matches!(c.kind, Command::Play)),
            "muted autoplay must emit Play on FrameReady"
        );

        // AllowAll policy (Electron default): unmuted autoplay fires Play immediately on FrameReady.
        let mut electron_page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowAll,
            ..Options::default()
        });
        electron_page.eval(
            r#"
            const v = document.createElement('video');
            v.autoplay = true; v.src = 'intro.mp4';
            document.body.append(v);
            "#,
        );
        let load_cmd = electron_page.document.take_media_commands().pop().unwrap();
        ready(&mut electron_page, &load_cmd);
        assert!(
            electron_page
                .document
                .take_media_commands()
                .iter()
                .any(|c| matches!(c.kind, Command::Play))
        );
    });
}

#[test]
fn buffered_played_and_seekable_expose_normalized_time_ranges() {
    on_page(|| {
        let mut page = video();
        let source = load(&mut page);
        ready(&mut page, &source);
        assert!(update(
            &mut page,
            &source,
            Update::Buffered {
                ranges: vec![(2.0, 4.0), (0.0, 2.5)],
            }
        ));
        assert_eq!(
            page.eval("[v.buffered.length, v.buffered.start(0), v.buffered.end(0), v.seekable.length, v.seekable.start(0), v.seekable.end(0)].join('|')"),
            "1|0|4|1|0|4"
        );
        assert!(page.try_eval("v.buffered.start(1)").is_err());

        page.eval("v.play().catch(() => {})");
        let play = page.document.take_media_commands().pop().unwrap();
        update(
            &mut page,
            &play,
            Update::Playing {
                request_id: play.request_id,
            },
        );
        update(&mut page, &play, Update::Time { current_time: 1.5 });
        update(&mut page, &play, Update::Time { current_time: 2.5 });
        assert_eq!(
            page.eval("[v.played.length, v.played.start(0), v.played.end(0)].join('|')"),
            "1|0|2.5"
        );
    });
}

#[test]
fn pause_cancels_autoplay_even_after_dom_mutation() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowMuted,
            ..Options::default()
        });
        page.eval(
            r#"
            globalThis.v = document.createElement('video');
            v.autoplay = true; v.muted = true; v.src = 'clip.mp4';
            document.body.append(v);
            "#,
        );
        let load_cmd = page.document.take_media_commands().pop().unwrap();
        ready(&mut page, &load_cmd);
        let play_cmd = page.document.take_media_commands().pop().unwrap();
        assert!(matches!(play_cmd.kind, Command::Play));
        assert!(update(
            &mut page,
            &play_cmd,
            Update::Playing {
                request_id: play_cmd.request_id
            }
        ));
        // 脚本调用 pause() 后，即使再次修改 DOM 属性触发 sync()，也不得重新自动播放。
        page.eval("v.pause(); v.title = 'paused-by-script';");
        let cmds = page.document.take_media_commands();
        assert!(cmds.iter().any(|c| matches!(c.kind, Command::Pause)));
        assert!(!cmds.iter().any(|c| matches!(c.kind, Command::Play)));
        let pause_cmd = cmds
            .into_iter()
            .find(|c| matches!(c.kind, Command::Pause))
            .unwrap();
        assert!(update(
            &mut page,
            &pause_cmd,
            Update::Paused {
                request_id: pause_cmd.request_id
            }
        ));
        page.eval("v.setAttribute('data-ping', '1');");
        assert!(
            page.document.take_media_commands().is_empty(),
            "paused autoplay video must stay paused after subsequent DOM sync"
        );
        assert_eq!(page.eval("String(v.paused)"), "true");
    });
}

#[test]
fn blocked_unmuted_autoplay_does_not_resurrect_after_click() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowMuted,
            ..Options::default()
        });
        page.eval(
            r#"
            globalThis.v = document.createElement('video');
            v.autoplay = true; v.src = 'loud.mp4';
            document.body.append(v);
            "#,
        );
        let load_cmd = page.document.take_media_commands().pop().unwrap();
        ready(&mut page, &load_cmd);
        assert!(page.document.take_media_commands().is_empty());

        // 用户随后在页面点击激活手势并触发 DOM 变更，先前被拦截的 autoplay 不应复活。
        let body = page.document.dom().body;
        page.document.press(&mut page.runtime, body);
        page.eval("v.setAttribute('data-after-click', '1');");
        assert!(
            page.document.take_media_commands().is_empty(),
            "blocked autoplay must be consumed on first readiness check"
        );
    });
}

#[test]
fn script_play_enforces_autoplay_policy() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowMuted,
            ..Options::default()
        });
        page.eval(
            r#"
            globalThis.v = document.createElement('video');
            v.src = 'sound.mp4';
            document.body.append(v);
            globalThis.r1 = 'pending'; globalThis.r2 = 'pending';
            "#,
        );
        let load_cmd = page.document.take_media_commands().pop().unwrap();
        ready(&mut page, &load_cmd);
        page.eval("v.play().then(() => r1 = 'ok', e => r1 = e.name);");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("r1"), "NotAllowedError");
        assert!(page.document.take_media_commands().is_empty());

        // 静音播放或用户交互激活后允许 play()。
        let body = page.document.dom().body;
        page.document.press(&mut page.runtime, body);
        page.eval("v.play().then(() => r2 = 'ok', e => r2 = e.name);");
        let cmds = page.document.take_media_commands();
        assert!(cmds.iter().any(|c| matches!(c.kind, Command::Play)));

        // UserGestureRequired 下即便静音、无手势也必须返回 NotAllowedError。
        let mut strict = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::UserGestureRequired,
            ..Options::default()
        });
        strict.eval(
            r#"
            globalThis.v = document.createElement('video');
            v.muted = true; v.src = 'quiet.mp4';
            document.body.append(v);
            globalThis.r = 'pending';
            "#,
        );
        let strict_load = strict.document.take_media_commands().pop().unwrap();
        ready(&mut strict, &strict_load);
        strict.eval("v.play().then(() => r = 'ok', e => r = e.name);");
        strict.runtime.run_microtasks();
        assert_eq!(strict.eval("r"), "NotAllowedError");
    });
}

#[test]
fn exhausted_source_children_fire_error_on_last_source_with_null_video_error() {
    on_page(|| {
        let mut page = video();
        page.eval(
            r#"
            globalThis.log = [];
            const s1 = document.createElement('source'); s1.src = 'a.mp4';
            s1.addEventListener('error', () => log.push('s1'));
            const s2 = document.createElement('source'); s2.src = 'b.mp4';
            s2.addEventListener('error', () => log.push('s2'));
            v.addEventListener('error', () => log.push('video'));
            v.append(s1, s2);
            "#,
        );
        let load1 = page.document.take_media_commands().pop().unwrap();
        assert!(update(
            &mut page,
            &load1,
            Update::Error {
                code: 4,
                message: "a failed".into()
            }
        ));
        let load2 = page.document.take_media_commands().pop().unwrap();
        assert!(update(
            &mut page,
            &load2,
            Update::Error {
                code: 4,
                message: "b failed".into()
            }
        ));
        assert_eq!(
            page.eval("[log.join(','), v.networkState, v.error === null].join('|')"),
            "s1,s2|3|true"
        );
    });
}

#[test]
fn type_rejected_source_fires_error_async_and_play_in_handler_does_not_recurse() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://pet.test/app/index.html".into(),
            autoplay_policy: AutoplayPolicy::AllowAll,
            media_can_play: Some(Arc::new(|_| CanPlay::No)),
            ..Options::default()
        });
        page.eval(
            r#"
            globalThis.v = document.createElement('video');
            globalThis.syncCount = -1;
            globalThis.errCount = 0;
            globalThis.playErr = 'pending';
            const s = document.createElement('source');
            s.src = 'nope.ogv'; s.type = 'video/ogg';
            s.addEventListener('error', () => {
                errCount++;
                v.play().catch(e => playErr = e.name);
            });
            document.body.append(v);
            v.append(s);
            syncCount = errCount;
            "#,
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("[syncCount, errCount, playErr, v.networkState, v.error === null].join('|')"),
            "0|1|NotSupportedError|3|true"
        );
    });
}

#[test]
fn post_metadata_error_does_not_fall_back_and_live_source_append_does_not_reload() {
    on_page(|| {
        let mut page = video();
        page.eval(
            r#"
            globalThis.log = [];
            const s1 = document.createElement('source'); s1.src = 'first.mp4';
            s1.addEventListener('error', () => log.push('s1'));
            const s2 = document.createElement('source'); s2.src = 'second.mp4';
            s2.addEventListener('error', () => log.push('s2'));
            v.addEventListener('error', () => log.push('video'));
            v.append(s1, s2);
            "#,
        );
        let load1 = page.document.take_media_commands().pop().unwrap();
        assert!(update(
            &mut page,
            &load1,
            Update::Metadata {
                duration: 5.,
                width: 160,
                height: 90,
                seekable: true
            }
        ));
        // 元数据就绪期间新增第三个 <source> 不应触发重载。
        page.eval(
            "const s3 = document.createElement('source'); s3.src = 'third.mp4'; v.append(s3);",
        );
        assert!(
            page.document.take_media_commands().is_empty(),
            "appending <source> while already loaded must not restart load()"
        );
        // 进入 HAVE_METADATA 后的解码错误属于当前媒体资源，不能回退到 s2。
        assert!(update(
            &mut page,
            &load1,
            Update::Error {
                code: 3,
                message: "mid-stream decode error".into()
            }
        ));
        assert!(page.document.take_media_commands().is_empty());
        assert_eq!(
            page.eval("[log.join(','), v.error ? v.error.code : 0].join('|')"),
            "video|3"
        );
    });
}

fn setup_controls_video() -> (Page, verve_dom::NodeId, verve_dom::MediaBarLayout) {
    let mut page = Page::new(Options {
        url: "https://pet.test/app/index.html".into(),
        autoplay_policy: AutoplayPolicy::AllowMuted,
        ..Options::default()
    });
    page.eval(
        r#"
        globalThis.v = document.createElement('video');
        v.controls = true; v.src = 'clip.mp4';
        document.body.append(v);
        "#,
    );
    let load_cmd = page.document.take_media_commands().pop().unwrap();
    ready(&mut page, &load_cmd);
    let rect = verve_dom::Rect::new(0., 0., 300., 150.);
    page.document
        .set_layout(&mut page.runtime, [(load_cmd.node, rect)]);
    let bar = verve_dom::MediaBarLayout::compute(rect, true);
    (page, load_cmd.node, bar)
}

#[test]
fn media_controls_activate_on_uncanceled_click_and_ignore_modified_keys() {
    on_page(|| {
        let (mut page, node, bar) = setup_controls_video();
        let at = |x: f32, y: f32, buttons: u16| verve_dom::Pointer {
            x,
            y,
            buttons,
            count: 1,
            ..verve_dom::Pointer::default()
        };

        // 1. mousedown 不得提前发出 Play 命令；松开触发未取消 click 才发出。
        let play_pt = (bar.play_btn.x + 4., bar.play_btn.y + 4.);
        let mute_pt = (bar.mute_btn.x + 4., bar.mute_btn.y + 4.);
        page.document
            .pointer_down_on(&mut page.runtime, node, &at(play_pt.0, play_pt.1, 1));
        assert!(page.document.take_media_commands().is_empty());
        page.document
            .pointer_up_on(&mut page.runtime, node, &at(play_pt.0, play_pt.1, 0));
        assert!(
            page.document
                .take_media_commands()
                .iter()
                .any(|c| matches!(c.kind, Command::Play))
        );

        // 2. 移出按钮松开不切换；click preventDefault 也不切换。
        page.document
            .pointer_down_on(&mut page.runtime, node, &at(mute_pt.0, mute_pt.1, 1));
        page.document
            .pointer_up_on(&mut page.runtime, node, &at(play_pt.0, play_pt.1, 0));
        assert_eq!(page.eval("String(v.muted)"), "false");

        page.eval("v.addEventListener('click', e => e.preventDefault(), { once: true });");
        page.document
            .pointer_down_on(&mut page.runtime, node, &at(mute_pt.0, mute_pt.1, 1));
        page.document
            .pointer_up_on(&mut page.runtime, node, &at(mute_pt.0, mute_pt.1, 0));
        assert_eq!(page.eval("String(v.muted)"), "false");

        // 3. Alt/Ctrl/Shift 修饰方向键不触发 seek，纯 ArrowRight 才触发。
        page.document.focus(&mut page.runtime, Some(node));
        for modifiers in [
            verve_dom::Modifiers {
                alt: true,
                ..verve_dom::Modifiers::default()
            },
            verve_dom::Modifiers {
                ctrl: true,
                ..verve_dom::Modifiers::default()
            },
            verve_dom::Modifiers {
                shift: true,
                ..verve_dom::Modifiers::default()
            },
        ] {
            page.document.key_down(
                &mut page.runtime,
                &verve_dom::Key {
                    key: "ArrowRight".into(),
                    code: "ArrowRight".into(),
                    modifiers,
                    repeat: false,
                },
            );
            assert!(page.document.take_media_commands().is_empty());
        }
        page.document.key_down(
            &mut page.runtime,
            &verve_dom::Key {
                key: "ArrowRight".into(),
                code: "ArrowRight".into(),
                modifiers: verve_dom::Modifiers::default(),
                repeat: false,
            },
        );
        assert!(
            page.document
                .take_media_commands()
                .iter()
                .any(|c| matches!(c.kind, Command::Seek { .. }))
        );
    });
}

#[test]
fn setting_muted_volume_and_rate_queues_spec_events_only_on_change() {
    on_page(|| {
        let mut page = video();
        let source = load(&mut page);
        ready(&mut page, &source);
        page.eval(
            r#"
            globalThis.events = [];
            v.addEventListener('volumechange', () => events.push('vol:' + v.muted + ':' + v.volume));
            v.addEventListener('ratechange', () => events.push('rate:' + v.playbackRate));
            // 同值赋值不触发事件
            v.muted = false;
            v.volume = 1;
            v.playbackRate = 1;
            // 变化后应在微任务中触发（赋值瞬间尚未同步重入）
            v.muted = true;
            globalThis.syncLen = events.length;
            "#,
        );
        assert_eq!(page.eval("String(syncLen)"), "0");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("events.join('|')"), "vol:true:1");

        page.eval(
            r#"
            v.volume = 0.5;
            v.muted = false;
            v.playbackRate = 1.5;
            v.playbackRate = 1.5;
            "#,
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("events.join('|')"),
            "vol:true:1|vol:false:0.5|vol:false:0.5|rate:1.5"
        );
    });
}

#[test]
fn navigation_media_activation_allows_unmuted_play_without_granting_transient_activation() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://pet.test/video".into(),
            autoplay_policy: AutoplayPolicy::AllowMuted,
            ..Options::default()
        });
        assert!(!page.document.has_user_activation());
        page.document.grant_media_activation();
        // 仅授予粘性媒体激活，不授予瞬时激活（剪贴板/弹窗等仍受保护）。
        assert!(!page.document.has_user_activation());

        page.eval(
            r#"
            globalThis.v = document.createElement('video');
            v.src = 'clip.mp4';
            document.body.append(v);
            globalThis.playResult = 'pending';
            "#,
        );
        let load_cmd = page.document.take_media_commands().pop().unwrap();
        ready(&mut page, &load_cmd);
        page.eval("v.play().then(() => playResult = 'ok', e => playResult = e.name);");
        let cmds = page.document.take_media_commands();
        assert!(
            cmds.iter().any(|c| matches!(c.kind, Command::Play)),
            "粘性媒体激活应允许有声 play()，命令队列: {cmds:?}"
        );
        let play_cmd = cmds
            .into_iter()
            .find(|c| matches!(c.kind, Command::Play))
            .unwrap();
        update(
            &mut page,
            &play_cmd,
            Update::Playing {
                request_id: play_cmd.request_id,
            },
        );
        assert_eq!(page.eval("playResult"), "ok");
    });
}
