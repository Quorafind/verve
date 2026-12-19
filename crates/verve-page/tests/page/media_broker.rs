use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use verve::{NetworkRule, Permissions, Runtime};
use verve_dom::Options;
use verve_page::media::CHUNK_SIZE;
use verve_page::{MediaByteSource, MediaFetchBroker};

#[test]
fn memory_failed_and_data_url_sources_handle_eof_and_cancel() {
    // Pure memory source: normal read, partial tail read, EOF read, and cancel.
    let src =
        MediaByteSource::from_memory(Arc::from(&b"hello world"[..]), Some("audio/mpeg".into()));
    let meta = src.probe().expect("probe");
    assert_eq!(meta.total_len, Some(11));
    assert!(meta.seekable);
    assert_eq!(meta.content_type.as_deref(), Some("audio/mpeg"));

    let mut buf = [0u8; 5];
    assert_eq!(src.read_at(0, &mut buf).expect("read head"), 5);
    assert_eq!(&buf, b"hello");

    let mut tail = [0u8; 16];
    assert_eq!(src.read_at(6, &mut tail).expect("read tail"), 5);
    assert_eq!(&tail[..5], b"world");

    assert_eq!(src.read_at(11, &mut buf).expect("eof"), 0);
    assert_eq!(src.read_at(999, &mut buf).expect("past eof"), 0);

    src.cancel();
    assert!(src.is_cancelled());
    let err = src.read_at(0, &mut buf).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);

    // Percent-encoded data URL and malformed data URL.
    let plain = MediaByteSource::from_data_url("data:text/plain,A%20B%21").expect("plain data url");
    assert_eq!(plain.meta().content_type.as_deref(), Some("text/plain"));
    let mut out = [0u8; 8];
    assert_eq!(plain.read_at(0, &mut out).expect("read"), 4);
    assert_eq!(&out[..4], b"A B!");
    assert!(MediaByteSource::from_data_url("http://not-data").is_none());
    assert!(MediaByteSource::from_data_url("data:missing-comma").is_none());

    // Failed source returns Other error immediately.
    let broken = MediaByteSource::failed("blob missing");
    assert_eq!(
        broken.read_at(0, &mut out).unwrap_err().kind(),
        io::ErrorKind::Other
    );
}

fn spawn_counting_server(
    payload: Arc<Vec<u8>>,
    full_200_only: bool,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let requests = Arc::new(AtomicUsize::new(0));
    let req_srv = Arc::clone(&requests);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            req_srv.fetch_add(1, Ordering::Relaxed);
            let _ = stream.set_nonblocking(false);
            let mut req_buf = [0u8; 4096];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let range_line = req
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_owned());
            let total = payload.len();
            if !full_200_only
                && let Some(range) = range_line
                && let Some(spec) = range.strip_prefix("bytes=")
                && let Some((s, e)) = spec.split_once('-')
                && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
            {
                let end = end.min(total - 1);
                let slice = &payload[start..=end];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(slice);
            } else {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload);
            }
        }
    });
    (addr, requests, stop, handle)
}

fn open_broker_for_server(
    addr: std::net::SocketAddr,
) -> (Runtime, verve_dom::Document, MediaFetchBroker) {
    let mut runtime = Runtime::new();
    runtime.set_permissions(Permissions {
        outbound: vec![NetworkRule {
            host: Some("127.0.0.1".into()),
            port: Some(addr.port()),
        }],
        ..Permissions::none()
    });
    let doc = verve_dom::install(
        &mut runtime,
        Options {
            url: format!("http://{addr}/index.html"),
            ..Options::default()
        },
    )
    .expect("dom");
    (runtime, doc, MediaFetchBroker::new())
}

fn drive_until_done(
    reader: std::thread::JoinHandle<()>,
    broker: &MediaFetchBroker,
    doc: &verve_dom::Document,
    runtime: &mut Runtime,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !reader.is_finished() && Instant::now() < deadline {
        broker.pump(doc, runtime);
        runtime.run_due();
        runtime.run_microtasks();
        doc.pump_loads(runtime);
        std::thread::sleep(Duration::from_millis(5));
    }
    reader.join().expect("reader finished");
}

#[test]
fn broker_caches_206_chunks_and_reads_across_chunk_boundary() {
    let payload: Vec<u8> = (0..(CHUNK_SIZE as usize + 128))
        .map(|i| ((i * 13 + 7) % 251) as u8)
        .collect();
    let (addr, reqs, stop, srv) = spawn_counting_server(Arc::new(payload.clone()), false);
    let (mut runtime, doc, broker) = open_broker_for_server(addr);
    let source = broker.open(&runtime, &format!("http://{addr}/clip.mp4"));
    let reader_src = source.clone();
    let boundary_expected = payload[CHUNK_SIZE as usize - 16..CHUNK_SIZE as usize + 16].to_vec();
    let head_expected = payload[0..32].to_vec();

    let reader = std::thread::spawn(move || {
        let mut head = [0u8; 32];
        assert_eq!(reader_src.read_at(0, &mut head).expect("head1"), 32);
        assert_eq!(head.as_slice(), head_expected.as_slice());

        // Second read inside chunk 0 must be served purely from cache (no extra HTTP request).
        let mut head2 = [0u8; 32];
        assert_eq!(reader_src.read_at(0, &mut head2).expect("head2"), 32);
        assert_eq!(head2.as_slice(), head_expected.as_slice());

        // Cross-chunk read straddling CHUNK_SIZE returns chunk 0's tail (16B) from cache, then
        // fetches chunk 1 on the next read at CHUNK_SIZE for the remaining 16B.
        let mut cross = [0u8; 32];
        let first_part = reader_src
            .read_at(CHUNK_SIZE - 16, &mut cross)
            .expect("cross tail of chunk 0");
        assert_eq!(first_part, 16);
        let second_part = reader_src
            .read_at(CHUNK_SIZE, &mut cross[first_part..])
            .expect("cross head of chunk 1");
        assert_eq!(second_part, 16);
        assert_eq!(cross.as_slice(), boundary_expected.as_slice());

        // Reading at exact EOF returns 0.
        assert_eq!(
            reader_src
                .read_at(CHUNK_SIZE + 128, &mut head)
                .expect("eof"),
            0
        );
    });

    drive_until_done(reader, &broker, &doc, &mut runtime);
    assert_eq!(
        reqs.load(Ordering::Relaxed),
        2,
        "chunk 0 cached + chunk 1 fetched once"
    );
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}

#[test]
fn broker_handles_200_ok_full_body_without_range_support() {
    let small: Vec<u8> = (0..2048).map(|i| (i % 256) as u8).collect();
    let (addr, reqs, stop, srv) = spawn_counting_server(Arc::new(small.clone()), true);
    let (mut runtime, doc, broker) = open_broker_for_server(addr);
    let source = broker.open(&runtime, &format!("http://{addr}/full.mp4"));
    let reader_src = source.clone();
    let tail_expected = small[2000..2048].to_vec();

    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 48];
        assert_eq!(reader_src.read_at(2000, &mut buf).expect("tail"), 48);
        assert_eq!(buf.as_slice(), tail_expected.as_slice());
    });
    drive_until_done(reader, &broker, &doc, &mut runtime);
    assert_eq!(reqs.load(Ordering::Relaxed), 1);
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}
