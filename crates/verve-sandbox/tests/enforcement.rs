#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use verve_sandbox::{OsSandbox, OsSandboxPolicy, PlatformOsSandbox, SandboxProfile};

#[test]
fn policy_templates_produce_expected_sbpl_and_scrub_env() {
    let mut ext_policy = OsSandboxPolicy::for_extension_worker("verve-ext-demo", false);
    ext_policy.read_only_paths.push(PathBuf::from("/opt/ext"));
    let sbpl = ext_policy.macos_seatbelt_profile();
    assert!(sbpl.contains("(deny default)"));
    assert!(sbpl.contains("(deny network*)"));
    assert!(sbpl.contains("(allow file-read* (subpath \"/opt/ext\"))"));
    assert!(!sbpl.contains("/Library/Fonts"));
    assert!(
        !sbpl.contains("(allow mach-lookup)\n"),
        "blanket mach-lookup must not be emitted: {sbpl}"
    );
    assert!(sbpl.contains("(global-name \"com.apple.system.logger\")"));
    assert!(!sbpl.contains("com.apple.fonts"));

    let page_policy = OsSandboxPolicy::for_page_renderer(Some(256 * 1024 * 1024), false);
    assert_eq!(page_policy.profile, SandboxProfile::PageRenderer);
    let page_sbpl = page_policy.macos_seatbelt_profile();
    assert!(page_sbpl.contains("/Library/Fonts"));
    assert!(page_sbpl.contains("(deny network*)"));
    assert!(!page_sbpl.contains("(allow mach-lookup)\n"));
    assert!(page_sbpl.contains("(global-name \"com.apple.fonts\")"));

    let sandbox = PlatformOsSandbox::new(ext_policy);
    let mut cmd = Command::new("true");
    cmd.env("DYLD_INSERT_LIBRARIES", "/tmp/evil.dylib")
        .env("LD_PRELOAD", "/tmp/evil.so")
        .env("NODE_OPTIONS", "--inspect");
    let report = sandbox.prepare_command(&mut cmd).unwrap();
    assert!(report.env_scrubbed);
    let envs: Vec<_> = cmd.get_envs().collect();
    for var in ["DYLD_INSERT_LIBRARIES", "LD_PRELOAD", "NODE_OPTIONS"] {
        assert!(
            envs.iter()
                .any(|(k, v)| k.to_str() == Some(var) && v.is_none()),
            "expected {var} to be scrubbed"
        );
    }
}

#[test]
fn child_process_enforces_kernel_sandbox_and_rlimits() {
    const CHILD_ENV: &str = "VERVE_SANDBOX_ENFORCEMENT_CHILD";
    const SECRET_ENV: &str = "VERVE_SANDBOX_SECRET_FILE";

    if std::env::var_os(CHILD_ENV).is_some() {
        let secret_path = PathBuf::from(std::env::var_os(SECRET_ENV).unwrap());
        let policy = OsSandboxPolicy::for_extension_worker("verve-ext-probe", false);
        let sandbox = PlatformOsSandbox::new(policy);
        let report = sandbox.harden_current_process().unwrap();

        #[cfg(unix)]
        {
            assert!(report.core_dumps_disabled);
            assert!(report.open_files_capped);
        }
        #[cfg(target_os = "macos")]
        {
            assert!(
                report.seatbelt_applied || report.seatbelt_already_confined,
                "expected Seatbelt to apply or detect outer confinement: {report:?}"
            );
            if report.seatbelt_applied {
                // Reading a host file outside allowed read-only paths must be denied by kernel.
                let read_err = fs::read_to_string(&secret_path).unwrap_err();
                assert_eq!(read_err.kind(), std::io::ErrorKind::PermissionDenied);
                // Direct outbound TCP socket must be denied by Seatbelt `(deny network*)`.
                let net_err = std::net::TcpListener::bind("127.0.0.1:0").unwrap_err();
                assert_eq!(net_err.kind(), std::io::ErrorKind::PermissionDenied);
            }
        }
        #[cfg(target_os = "linux")]
        {
            assert!(report.no_new_privs);
            if report.seccomp_applied {
                let net_err = std::net::TcpListener::bind("127.0.0.1:0").unwrap_err();
                assert_eq!(net_err.kind(), std::io::ErrorKind::PermissionDenied);
            }
        }
        let _ = secret_path;
        println!(
            "sandbox_ok seatbelt_applied={} already_confined={}",
            report.seatbelt_applied, report.seatbelt_already_confined
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let secret = tmp.path().join("host-secret.txt");
    fs::write(&secret, "top-secret").unwrap();

    let policy = OsSandboxPolicy::for_extension_worker("verve-ext-probe", false);
    let sandbox = PlatformOsSandbox::new(policy);
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "child_process_enforces_kernel_sandbox_and_rlimits",
        "--nocapture",
    ])
    .env(CHILD_ENV, "1")
    .env(SECRET_ENV, &secret);
    sandbox.prepare_command(&mut cmd).unwrap();
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "child failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("sandbox_ok"), "stdout: {stdout}");
}
