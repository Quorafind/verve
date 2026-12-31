//! End-to-end tests for `verve-setup`:
//! - Online loopback GitHub Releases mock (JSON discovery -> WinHTTP download -> SHA-256 check -> ZIP extract -> silent uninstall)
//! - Offline trailer packing and self-contained extraction (stripping trailer for installed uninstaller copy)
//! - Headless PNG visual snapshot rendering across Ready / Options / Installing / Done states

use std::fs;
use std::io::Write;
use std::process::Command;

use flate2::{Compression, write::DeflateEncoder};

#[cfg(windows)]
use sha2::{Digest, Sha256};
#[cfg(windows)]
use std::io::{BufRead, BufReader};
#[cfg(windows)]
use std::net::TcpListener;
#[cfg(windows)]
use std::sync::{Arc, mpsc};
#[cfg(windows)]
use std::thread;
#[cfg(windows)]
use std::time::Duration;

fn build_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).expect("deflate write");
        let compressed = enc.finish().expect("deflate finish");
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&compressed);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(nb);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(windows)]
fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn legacy_preview_upgrades_only_with_a_standard_executable() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("upgrade-root");
    let install = |name: &str, entry: &str| {
        let archive = dir.path().join(name);
        fs::write(&archive, build_zip(&[(entry, b"MZ-test")])).unwrap();
        Command::new(env!("CARGO_BIN_EXE_verve-setup"))
            .args([
                "--silent",
                "--no-launch",
                "--no-system-integration",
                "--offline",
            ])
            .arg(archive)
            .arg("--dir")
            .arg(&target)
            .output()
            .unwrap()
            .status
            .success()
    };
    let preview = "verve-browser-rune.exe";
    let standard = "verve-browser-v0.2.4-win32-x64.zip";
    assert!(install("verve-browser-rune-v0.2.3-win32-x64.zip", preview));
    assert!(target.join(preview).is_file());
    assert!(!install(standard, preview));
    assert!(install(standard, "verve-browser.exe"));
    assert!(target.join("verve-browser.exe").is_file());
}

#[test]
fn offline_zip_install_and_uninstall_roundtrip() {
    let exe = env!("CARGO_BIN_EXE_verve-setup");
    let dir = tempfile::tempdir().expect("tempdir");
    let zip_path = dir.path().join("verve-browser-v0.2.1-win32-x64.zip");
    let zip = build_zip(&[
        ("verve-browser.exe", b"MZ-mock-verve-browser-v0.2.1"),
        ("README.md", b"Verve Browser"),
    ]);
    fs::write(&zip_path, &zip).expect("write zip");

    let target = dir.path().join("install-root");
    let out = Command::new(exe)
        .args([
            "--silent",
            "--offline",
            &zip_path.to_string_lossy(),
            "--dir",
            &target.to_string_lossy(),
            "--no-launch",
            "--no-system-integration",
        ])
        .output()
        .expect("run verve-setup");
    assert!(
        out.status.success(),
        "offline install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(target.join("verve-browser.exe")).expect("installed browser"),
        b"MZ-mock-verve-browser-v0.2.1"
    );
    assert!(target.join("VerveSetup.exe").is_file());

    let uninst = Command::new(exe)
        .args([
            "--silent",
            "--uninstall",
            "--dir",
            &target.to_string_lossy(),
            "--no-system-integration",
        ])
        .output()
        .expect("run uninstall");
    assert!(
        uninst.status.success(),
        "uninstall failed: stderr={}",
        String::from_utf8_lossy(&uninst.stderr)
    );
    assert!(!target.exists(), "install directory should be removed");
}

#[cfg(windows)]
fn serve_mock_request(
    mut stream: std::net::TcpStream,
    rel_json: &str,
    archive_path: &str,
    zip_bytes: &[u8],
    shasums: &str,
) {
    let _ = stream.set_nonblocking(false);
    let mut reader = BufReader::new(&stream);
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() {
        return;
    }
    let path = first.split_whitespace().nth(1).unwrap_or("");
    let (ctype, body): (&str, &[u8]) = if path.starts_with("/releases") {
        ("application/json", rel_json.as_bytes())
    } else if path == archive_path {
        ("application/zip", zip_bytes)
    } else if path == "/dl/SHASUMS256.txt" {
        ("text/plain", shasums.as_bytes())
    } else {
        let _ = write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(body);
}

#[cfg(windows)]
#[test]
fn online_loopback_release_download_and_sha256_verification() {
    let exe = env!("CARGO_BIN_EXE_verve-setup");
    let dir = tempfile::tempdir().expect("tempdir");
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let archive_name = format!("verve-browser-v0.2.4-win32-{arch}.zip");
    let zip_bytes = Arc::new(build_zip(&[(
        "verve-browser.exe",
        b"MZ-online-verve-0.2.4",
    )]));
    let shasums = format!("{} *{archive_name}\n", hex_sha256(&zip_bytes));

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).expect("nonblocking");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let releases_json = format!(
        r#"[{{"tag_name":"browser-v0.2.4","draft":false,"prerelease":false,"assets":[
            {{"name":"{archive_name}","browser_download_url":"{base}/dl/{archive_name}","size":{}}},
            {{"name":"SHASUMS256.txt","browser_download_url":"{base}/dl/SHASUMS256.txt","size":{}}}
        ]}}]"#,
        zip_bytes.len(),
        shasums.len()
    );

    thread::scope(|scope| {
        let (_stop, rx) = mpsc::channel::<()>();
        let zip_srv = Arc::clone(&zip_bytes);
        let rel_srv = releases_json.clone();
        let sha_srv = shasums.clone();
        let archive_path = format!("/dl/{archive_name}");
        scope.spawn(move || {
            while matches!(
                rx.recv_timeout(Duration::from_millis(2)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                if let Ok((stream, _)) = listener.accept() {
                    serve_mock_request(stream, &rel_srv, &archive_path, &zip_srv, &sha_srv);
                }
            }
        });

        let target = dir.path().join("online-root");
        let out = Command::new(exe)
            .args([
                "--silent",
                "--api-base",
                &base,
                "--dir",
                &target.to_string_lossy(),
                "--no-launch",
                "--no-system-integration",
            ])
            .output()
            .expect("run online setup");
        assert!(
            out.status.success(),
            "online loopback install failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(target.join("verve-browser.exe")).expect("installed browser"),
            b"MZ-online-verve-0.2.4"
        );
    });
}

#[cfg(windows)]
#[test]
fn renders_valid_png_snapshots_for_light_and_dark_states() {
    let exe = env!("CARGO_BIN_EXE_verve-setup");
    let dir = tempfile::tempdir().expect("tempdir");
    for (state, theme) in [
        ("ready", "--light"),
        ("options", "--dark"),
        ("done", "--light"),
    ] {
        let out_png = dir.path().join(format!("{state}.png"));
        let status = Command::new(exe)
            .args([
                "--snap",
                &out_png.to_string_lossy(),
                "--snap-state",
                state,
                theme,
                "--lang",
                "zh",
            ])
            .status()
            .expect("run snap");
        assert!(status.success(), "snap failed for {state}");
        let bytes = fs::read(&out_png).expect("read png");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert!(bytes.len() > 8_000, "snapshot {state} unexpectedly small");
    }
}
