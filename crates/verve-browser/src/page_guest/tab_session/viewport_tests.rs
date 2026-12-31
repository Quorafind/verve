use super::*;
use std::sync::mpsc;
use verve::isolate::Guest;

const WAIT: Duration = Duration::from_secs(5);

fn page() -> TabSession {
    let tab = TabSession::new(TabInit {
        id: 9701,
        url: "about:blank".into(),
        viewport: (640., 480., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(verve_layout::HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });
    read(
        &tab,
        "window.sizes = []; addEventListener('resize', () => sizes.push(innerWidth + 'x' + innerHeight)); 'ok'",
    );
    tab
}

fn read(tab: &TabSession, script: &str) -> String {
    tab.eval_blocking(script.into(), WAIT).expect("read page")
}

fn local(tab: &TabSession) -> std::sync::MutexGuard<'_, Isolate<WebPageGuest>> {
    tab.renderer
        .as_ref()
        .and_then(Renderer::local)
        .expect("local page")
}

// 等页面线程实际进入栅栏后再投递尺寸，避免测试依赖两条线程的执行速度。
fn hold(tab: &TabSession) -> (u64, mpsc::Sender<()>) {
    let (entered, ready) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let id = local(tab).send(move |_, _| {
        let _ = entered.send(());
        let _ = resume.recv_timeout(WAIT);
    });
    ready.recv_timeout(WAIT).expect("page at barrier");
    (id, release)
}

fn finish(tab: &TabSession, gate: (u64, mpsc::Sender<()>)) -> u64 {
    let isolate = local(tab);
    let end = isolate.send(|_, _| {});
    gate.1.send(()).expect("release page");
    isolate.wait_for(end, WAIT).expect("published resized page");
    end - gate.0 - 1
}

#[test]
fn viewport_burst_queues_one_job_and_rearms_after_consumption() {
    let mut tab = page();
    let gate = hold(&tab);
    for i in 1..=500 {
        tab.set_viewport(640. + i as f32, 480. + i as f32, 1.);
    }
    let jobs = finish(&tab, gate);
    assert_eq!(read(&tab, "sizes.join(',')"), "1140x980");
    assert_eq!(jobs, 1, "queued viewport jobs");
    tab.set_viewport(720., 540., 1.);
    assert_eq!(read(&tab, "sizes.join(',')"), "1140x980,720x540");
}

#[test]
fn viewport_bursts_preserve_frame_order() {
    let mut tab = page();
    let gate = hold(&tab);
    tab.set_viewport(700., 500., 1.);
    tab.set_viewport(720., 520., 1.);
    let frame = tab.send_input(PageInput::Frame { now: 0. });
    let start = gate.0;
    tab.set_viewport(800., 600., 1.);
    tab.set_viewport(810., 610., 1.);
    let jobs = finish(&tab, gate);
    assert_eq!(read(&tab, "sizes.join(',')"), "720x520,810x610");
    assert_eq!(frame - start, 2);
    assert_eq!(jobs, 3);
}

#[test]
fn viewport_scale_only_updates_do_not_fire_resize() {
    let mut tab = page();
    let gate = hold(&tab);
    tab.set_viewport(640., 480., 1.25);
    tab.set_viewport(640., 480., 2.);
    tab.set_viewport(640., 480., 2.);
    let isolate = local(&tab);
    let scale_job = isolate.last_sent();
    assert_eq!(scale_job, gate.0 + 1);
    let tail = tab.viewport_tail.as_ref().unwrap();
    assert_eq!(*tail.slot.lock().unwrap(), Some((640., 480., 2.)));
    gate.1.send(()).unwrap();
    isolate.wait_for(scale_job, WAIT).expect("scale applied");
    drop(isolate);
    // 没有插入任何其他作业时，已被取走的队尾也必须重新投递。
    tab.set_viewport(640., 480., 1.5);
    assert_eq!(local(&tab).last_sent(), scale_job + 1);
    assert_eq!(read(&tab, "sizes.length"), "0");
    assert_eq!(read(&tab, "devicePixelRatio"), "1.5");
    assert_eq!(tab.viewport, (640., 480., 1.5));
}

#[test]
fn viewport_bursts_preserve_click_and_eval_order() {
    use verve_page::PointerKind;

    let mut tab = page();
    read(
        &tab,
        "addEventListener('click', () => sizes.push('click:' + innerWidth)); 'ok'",
    );
    let body = tab
        .with_guest_blocking(|guest| guest.document.body(), WAIT)
        .unwrap();
    let gate = hold(&tab);
    tab.set_viewport(700., 500., 1.);
    tab.set_viewport(720., 520., 1.);
    for kind in [PointerKind::Down, PointerKind::Up] {
        tab.send_input(PageInput::Pointer {
            kind,
            pointer: verve_dom::Pointer::default(),
            target: Some(body),
        });
    }
    tab.set_viewport(730., 530., 1.);
    // 和 eval_blocking 使用同一条通道，在释放栅栏前继续排入后续尺寸。
    let (send, result) = mpsc::channel();
    local(&tab).send(move |guest, _| {
        let _ = send.send(guest.eval_string("innerWidth"));
    });
    tab.set_viewport(740., 540., 1.);
    tab.set_viewport(750., 550., 1.);
    assert_eq!(finish(&tab, gate), 6);
    assert_eq!(result.recv_timeout(WAIT).unwrap().unwrap(), "730");
    assert_eq!(
        read(&tab, "sizes.join(',')"),
        "720x520,click:720,730x530,750x550"
    );
}

#[test]
fn viewport_bursts_resume_at_last_frozen_size() {
    let mut tab = page();
    let frozen = tab
        .with_guest_blocking(
            |guest| {
                guest.set_tab_visibility(false, 7);
                guest.set_manual_freeze(true);
                guest.tick();
                guest.lifecycle.frozen
            },
            WAIT,
        )
        .unwrap();
    assert!(frozen);
    let gate = hold(&tab);
    tab.set_viewport(700., 500., 1.);
    tab.set_viewport(720., 520., 1.);
    local(&tab).send(|guest, _| guest.set_tab_visibility(true, 8));
    tab.set_viewport(810., 610., 1.);
    let jobs = finish(&tab, gate);
    assert_eq!(read(&tab, "sizes.join(',')"), "720x520,810x610");
    assert_eq!(jobs, 3);
}

#[test]
fn viewport_pending_on_retired_page_cannot_swallow_next_resize() {
    let mut tab = page();
    let (_, release) = hold(&tab);
    tab.set_viewport(700., 500., 1.);
    tab.reload();
    tab.set_viewport(820., 620., 1.);
    release.send(()).expect("release retired page");
    assert_eq!(read(&tab, "innerWidth + 'x' + innerHeight"), "820x620");
}

/// 宿主在收到新视口之前会挡住网页输入，静态页面也必须及时发布。
#[test]
fn a_height_only_resize_of_a_static_page_publishes_the_new_viewport() {
    let mut tab = page();
    let end = Instant::now() + WAIT;
    let wait = |tab: &mut TabSession, size: (f32, f32)| {
        loop {
            let (view, _) = tab.poll();
            if view
                .and_then(|view| view.update)
                .is_some_and(|update| update.snapshot.viewport == size)
            {
                return;
            }
            assert!(
                Instant::now() < end,
                "viewport {size:?} was never published"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    wait(&mut tab, (640., 480.));
    for height in [440., 520., 480.] {
        tab.set_viewport(640., height, 1.);
        wait(&mut tab, (640., height));
    }
}
