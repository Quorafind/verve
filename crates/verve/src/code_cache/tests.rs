use super::*;

#[test]
fn the_default_directory_ignores_relative_variables() {
    let base = std::env::temp_dir();
    let some = |name: &str| Some(base.join(name));
    let relative = || Some(PathBuf::from("relative"));
    let expected = |name: &str| Some(base.join(name).join("code-cache"));

    assert_eq!(
        default_dir_in(some("local"), None, None, true),
        expected("local/Verve")
    );
    assert_eq!(default_dir_in(relative(), None, None, true), None);
    assert_eq!(default_dir_in(Some(PathBuf::new()), None, None, true), None);

    assert_eq!(
        default_dir_in(None, some("xdg"), some("home"), false),
        expected("xdg/verve")
    );
    assert_eq!(
        default_dir_in(None, relative(), some("home"), false),
        expected("home/.cache/verve")
    );
    assert_eq!(
        default_dir_in(None, Some(PathBuf::new()), some("home"), false),
        expected("home/.cache/verve")
    );
    assert_eq!(
        default_dir_in(None, None, Some(PathBuf::new()), false),
        None
    );
    assert_eq!(default_dir_in(None, None, relative(), false), None);
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "verve-code-cache-boundary-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        create_private_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(feature = "node")]
fn ancestor_probe(name: &str, secret: bool, operation: &str, renamed: bool) -> String {
    let fixture = Fixture::new(name);
    let ancestor = fixture.0.join("ancestor");
    let moved = fixture.0.join("moved");
    let (dir, file, protected) = if secret {
        let base = ancestor.join("nested");
        create_private_dir(&base).unwrap();
        let file = base.join("code-cache-secret");
        private_secret(&file).unwrap();
        (fixture.0.join("cache"), file.clone(), vec![file])
    } else {
        let dir = ancestor.join("nested/cache");
        (dir.clone(), dir.join("entry"), Vec::new())
    };
    let mut runtime = crate::Runtime::new();
    runtime.set_code_cache(&dir, [0x5e; 32], protected).unwrap();
    if !secret {
        fs::write(&file, [0x5e; 32]).unwrap();
    }
    let moved_file = moved.join(file.strip_prefix(&ancestor).unwrap());
    let path = |path: &Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    let source = format!(
        r#"
        const fs = require('fs');
        const ancestor = {ancestor};
        const moved = {moved};
        globalThis.result = 'pending';
        (async () => {{
            try {{
                {operation};
                globalThis.result = {allowed};
            }} catch (e) {{
                globalThis.result = e.code + ':' + (e.permission || '');
            }}
        }})().catch(e => {{ globalThis.result = 'probe-error:' + e; }});
        "#,
        ancestor = path(&ancestor),
        moved = path(&moved),
        allowed = if renamed {
            format!(
                "'allowed:read-' + fs.readFileSync({}).length",
                path(&moved_file)
            )
        } else {
            "'allowed'".to_owned()
        },
    );
    runtime
        .load_module(&fixture.0.join("probe.cjs"), &source)
        .unwrap();
    for _ in 0..100 {
        runtime.run_microtasks();
        runtime.run_due();
        if probe_result(&mut runtime) != "pending" {
            break;
        }
    }
    let result = probe_result(&mut runtime);
    if result == "ERR_ACCESS_DENIED:FileSystemWrite" {
        assert!(
            file.exists(),
            "a refusal must leave the protected file intact"
        );
        assert!(!moved.exists(), "a refusal must not rename the ancestor");
    }
    result
}

#[cfg(feature = "node")]
fn probe_result(runtime: &mut crate::Runtime) -> String {
    crate::print(&runtime.eval("globalThis.result").unwrap())
}

#[cfg(feature = "node")]
fn assert_ancestor_renames_denied(secret: bool) {
    let mut results = Vec::new();
    for (family, operation) in [
        ("sync", "fs.renameSync(ancestor, moved)"),
        ("promise", "await fs.promises.rename(ancestor, moved)"),
        (
            "callback",
            "await new Promise((resolve, reject) => fs.rename(ancestor, moved, e => e ? reject(e) : resolve()))",
        ),
    ] {
        let result = ancestor_probe(
            &format!("rename-{secret}-{family}"),
            secret,
            operation,
            true,
        );
        results.push((family, result));
    }
    assert!(
        results
            .iter()
            .all(|(_, result)| result == "ERR_ACCESS_DENIED:FileSystemWrite"),
        "{results:?}"
    );
}

#[cfg(feature = "node")]
#[test]
fn javascript_cannot_rename_cache_ancestors() {
    assert_ancestor_renames_denied(false);
}

#[cfg(feature = "node")]
#[test]
fn javascript_cannot_rename_secret_ancestors() {
    assert_ancestor_renames_denied(true);
}

#[cfg(feature = "node")]
fn assert_ancestor_removals_denied(secret: bool) {
    let mut results = Vec::new();
    for (family, operation) in [
        (
            "rm-sync",
            "fs.rmSync(ancestor, { recursive: true, force: true })",
        ),
        ("rmdir-sync", "fs.rmdirSync(ancestor, { recursive: true })"),
        (
            "rm-promise",
            "await fs.promises.rm(ancestor, { recursive: true, force: true })",
        ),
        (
            "rmdir-promise",
            "await fs.promises.rmdir(ancestor, { recursive: true })",
        ),
        (
            "rm-callback",
            "await new Promise((resolve, reject) => fs.rm(ancestor, { recursive: true, force: true }, e => e ? reject(e) : resolve()))",
        ),
        (
            "rmdir-callback",
            "await new Promise((resolve, reject) => fs.rmdir(ancestor, { recursive: true }, e => e ? reject(e) : resolve()))",
        ),
    ] {
        let result = ancestor_probe(
            &format!("remove-{secret}-{family}"),
            secret,
            operation,
            false,
        );
        results.push((family, result));
    }
    assert!(
        results
            .iter()
            .all(|(_, result)| result == "ERR_ACCESS_DENIED:FileSystemWrite"),
        "{results:?}"
    );
}

#[cfg(feature = "node")]
#[test]
fn javascript_cannot_recursively_remove_cache_ancestors() {
    assert_ancestor_removals_denied(false);
}

#[cfg(feature = "node")]
#[test]
fn javascript_cannot_recursively_remove_secret_ancestors() {
    assert_ancestor_removals_denied(true);
}

#[cfg(all(feature = "node", feature = "web-worker"))]
#[test]
fn workers_and_descendants_inherit_cache_denials() {
    let fixture = Fixture::new("worker-protection");
    let dir = fixture.0.join("cache");
    let secret_file = fixture.0.join("code-cache-secret");
    let secret = private_secret(&secret_file).unwrap();
    let cache_file = dir.join("entry");
    let ordinary_file = fixture.0.join("ordinary");
    let mut runtime = crate::Runtime::new();
    runtime
        .set_code_cache(&dir, secret, vec![secret_file.clone()])
        .unwrap();
    fs::write(&cache_file, b"cache-entry").unwrap();
    fs::write(&ordinary_file, b"ordinary-ok").unwrap();
    // 此处刻意使用 FsAccess::All：访问拒绝规则必须独立于普通文件系统授权继承，
    // 且不能因此在任一 Worker 中启用代码缓存。
    assert_eq!(runtime.permissions().fs_read, crate::FsAccess::All);
    let paths = serde_json::json!({
        "cache": cache_file.to_string_lossy(),
        "secret": secret_file.to_string_lossy(),
        "ordinary": ordinary_file.to_string_lossy(),
    });
    let probe = format!(
        r#"
        function readProbe() {{
            const fs = process.getBuiltinModule('fs');
            const report = {{}};
            for (const [name, path] of Object.entries({paths})) {{
                try {{ report[name] = 'allowed:read-' + fs.readFileSync(path, 'hex'); }}
                catch (e) {{ report[name] = e.code + ':' + (e.permission || ''); }}
                try {{
                    fs.appendFileSync(path, name === 'ordinary' ? '!' : 'forbidden');
                    report[name + 'Write'] = 'allowed';
                }} catch (e) {{ report[name + 'Write'] = e.code + ':' + (e.permission || ''); }}
            }}
            return report;
        }}
        "#,
    );
    let expected = serde_json::json!({
        "cache": "ERR_ACCESS_DENIED:FileSystemRead",
        "secret": "ERR_ACCESS_DENIED:FileSystemRead",
        "ordinary": format!("allowed:read-{}", hex(b"ordinary-ok")),
        "cacheWrite": "ERR_ACCESS_DENIED:FileSystemWrite",
        "secretWrite": "ERR_ACCESS_DENIED:FileSystemWrite",
        "ordinaryWrite": "allowed",
    });
    // 先确认这个父运行时本身已拒绝读取受保护路径。
    let parent = runtime
        .eval(&format!("{probe}\nJSON.stringify(readProbe())"))
        .unwrap();
    let parent: serde_json::Value = serde_json::from_str(&crate::print(&parent)).unwrap();
    assert_eq!(parent, expected);
    fs::write(&ordinary_file, b"ordinary-ok").unwrap();

    let child =
        format!("{probe}\npostMessage({{ realm: 'child', report: readProbe() }}); close();");
    let worker = format!(
        r#"
        {probe}
        const report = readProbe();
        postMessage({{ realm: 'worker', report }});
        process.getBuiltinModule('fs').writeFileSync({ordinary}, 'ordinary-ok');
        const child = new Worker('data:text/javascript,' + encodeURIComponent({child}));
        child.onmessage = e => {{ postMessage(e.data); child.terminate(); close(); }};
        "#,
        child = serde_json::to_string(&child).unwrap(),
        ordinary = serde_json::to_string(&ordinary_file.to_string_lossy()).unwrap(),
    );
    runtime
        .eval(&format!(
            r#"
            globalThis.result = {{}};
            globalThis.worker = new Worker('data:text/javascript,' + encodeURIComponent({worker}));
            worker.onmessage = e => {{
                result[e.data.realm] = e.data.report;
                if (Object.keys(result).length === 2) worker.terminate();
            }};
            "#,
            worker = serde_json::to_string(&worker).unwrap(),
        ))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        runtime.wait_for_workers(Duration::from_millis(20));
        runtime.run_workers();
        if runtime
            .eval("Object.keys(result).length === 2")
            .unwrap()
            .to_boolean()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    runtime.eval("worker.terminate()").unwrap();
    let reports = runtime.eval("JSON.stringify(result)").unwrap();
    let reports: serde_json::Value = serde_json::from_str(&crate::print(&reports)).unwrap();
    let console: Vec<_> = runtime
        .take_console()
        .into_iter()
        .map(|line| line.text)
        .collect();
    assert_eq!(
        reports,
        serde_json::json!({ "worker": expected.clone(), "child": expected }),
        "both workers must answer through postMessage; console: {console:?}"
    );
    assert_eq!(fs::read(&secret_file).unwrap(), secret);
    assert_eq!(fs::read(&cache_file).unwrap(), b"cache-entry");
    assert_eq!(fs::read(&ordinary_file).unwrap(), b"ordinary-ok!");
}

#[cfg(feature = "node")]
#[test]
fn ordinary_siblings_can_be_written_renamed_and_removed() {
    let fixture = Fixture::new("ordinary-siblings");
    let secret_file = fixture.0.join("secret");
    let secret = private_secret(&secret_file).unwrap();
    let mut runtime = crate::Runtime::new();
    runtime
        .set_code_cache(&fixture.0.join("cache"), secret, vec![secret_file.clone()])
        .unwrap();
    let source = format!(
        r#"
        const fs = require('fs');
        const root = {root};
        globalThis.result = 'pending';
        (async () => {{
            for (const family of ['sync', 'promise', 'callback']) {{
                const invoke = (name, ...args) => {{
                    if (family === 'sync') return fs[name + 'Sync'](...args);
                    if (family === 'promise') return fs.promises[name](...args);
                    return new Promise((resolve, reject) =>
                        fs[name](...args, e => e ? reject(e) : resolve()));
                }};
                const from = root + '/ordinary-' + family;
                const to = from + '-moved';
                await invoke('mkdir', from);
                await invoke('writeFile', from + '/entry', 'ordinary-ok');
                if (fs.readFileSync(from + '/entry', 'utf8') !== 'ordinary-ok')
                    throw new Error('ordinary read failed');
                await invoke('rename', from, to);
                await invoke('rm', to, {{ recursive: true, force: true }});
                await invoke('mkdir', from);
                await invoke('writeFile', from + '/entry', 'ordinary-ok');
                await invoke('rmdir', from, {{ recursive: true }});
            }}
            globalThis.result = 'allowed';
        }})().catch(e => {{ globalThis.result = e.code + ':' + e; }});
        "#,
        root = serde_json::to_string(&fixture.0.to_string_lossy()).unwrap(),
    );
    runtime
        .load_module(&fixture.0.join("ordinary.cjs"), &source)
        .unwrap();
    for _ in 0..100 {
        runtime.run_microtasks();
        runtime.run_due();
        if probe_result(&mut runtime) != "pending" {
            break;
        }
    }
    assert_eq!(probe_result(&mut runtime), "allowed");
    assert_eq!(fs::read(&secret_file).unwrap(), secret);
    assert!(fixture.0.join("cache").is_dir());
    for family in ["sync", "promise", "callback"] {
        assert!(!fixture.0.join(format!("ordinary-{family}")).exists());
        assert!(!fixture.0.join(format!("ordinary-{family}-moved")).exists());
    }
}

#[test]
fn concurrent_first_secret_creation_agrees() {
    let fixture = Fixture::new("secret-concurrent");
    let path = fixture.0.join("secret");
    let start = std::sync::Barrier::new(2);
    let secrets = std::thread::scope(|scope| {
        let create = || {
            start.wait();
            private_secret(&path).unwrap()
        };
        let a = scope.spawn(create);
        let b = scope.spawn(create);
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(secrets[0], secrets[1]);
    assert_eq!(private_secret(&path).unwrap(), secrets[0]);
    assert_eq!(fs::read(&path).unwrap(), secrets[0]);
}

#[test]
fn secret_length_probe_reads_at_most_33_bytes() {
    let mut reader = io::Cursor::new(vec![0x5e; 4096]);
    assert_eq!(
        read_secret_bytes(&mut reader).unwrap_err().kind(),
        io::ErrorKind::InvalidData,
    );
    assert_eq!(reader.position(), 33);
}

#[test]
fn a_private_secret_is_reused_and_must_have_exactly_32_bytes() {
    let fixture = Fixture::new("secret-length");
    let path = fixture.0.join("secret");
    let secret = private_secret(&path).unwrap();
    assert_eq!(private_secret(&path).unwrap(), secret);
    for len in [0, 1, 31, 33, 4096] {
        fs::write(&path, vec![0x5e; len]).unwrap();
        assert_eq!(
            private_secret(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "length {len}"
        );
    }
    fs::write(&path, [0x5e; 32]).unwrap();
    assert_eq!(private_secret(&path).unwrap(), [0x5e; 32]);
}

#[cfg(unix)]
#[test]
fn a_secret_readable_by_group_or_others_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("secret-mode");
    let path = fixture.0.join("secret");
    private_secret(&path).unwrap();
    let mut results = Vec::new();
    for mode in [0o640, 0o604, 0o644] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        results.push((mode, private_secret(&path).err().map(|error| error.kind())));
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(private_secret(&path).is_ok());
    assert!(
        results
            .iter()
            .all(|(_, error)| *error == Some(io::ErrorKind::PermissionDenied)),
        "{results:?}"
    );
}

#[cfg(windows)]
fn replace_dacl(path: &Path, sddl: &str) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
        },
    };
    let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: 两个字符串均以 NUL 结尾，系统分配的描述符在调用后释放。
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &raw mut descriptor,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(converted, 0, "{}", io::Error::last_os_error());
    // SAFETY: 路径和描述符在本次调用期间有效。
    let changed = unsafe {
        SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        )
    };
    let error = io::Error::last_os_error();
    // SAFETY: 描述符由系统转换函数分配，且仅释放一次。
    unsafe { LocalFree(descriptor) };
    assert_ne!(changed, 0, "{error}");
}

#[cfg(windows)]
#[test]
fn a_new_private_file_has_the_user_owner_and_no_inherited_access() {
    let fixture = Fixture::new("new-file-owner");
    // 刻意给父目录宽权限，确保文件在创建时自带用户 owner 和受保护 DACL，
    // 而不是依赖父目录恰好私密或创建后再收紧权限。
    replace_dacl(&fixture.0, "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;WD)");
    let path = fixture.0.join("secret");
    let mut file = private_file(&path).unwrap();
    file.write_all(b"private").unwrap();
    check_private_file(&file, &path, true).unwrap();
    drop(file);
    check_private(&path, true).unwrap();
    assert_eq!(
        private_file(&path).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists,
    );
    assert_eq!(fs::read(&path).unwrap(), b"private");
}

#[cfg(windows)]
#[test]
fn a_new_private_directory_has_the_user_owner_and_no_inherited_access() {
    let fixture = Fixture::new("new-dir-owner");
    replace_dacl(&fixture.0, "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;WD)");
    let path = fixture.0.join("cache");
    make_private_dir(&path).unwrap();
    check_private(&path, false).unwrap();
    assert_eq!(
        make_private_dir(&path).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists,
    );
}

#[cfg(windows)]
fn inherited_dacl_is_user_only(path: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER,
            Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, GetAce, INHERITED_ACE, IsValidAcl,
        },
        Storage::FileSystem::FILE_ALL_ACCESS,
        System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut dacl = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: 路径以 NUL 结尾；DACL 指向下方才释放的系统描述符内部。
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut dacl,
            std::ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let result = (|| {
        // SAFETY: DACL 来自系统安全 API，描述符在整个检查期间有效。
        if dacl.is_null() || unsafe { IsValidAcl(dacl) == 0 || (*dacl).AceCount != 1 } {
            return Ok(false);
        }
        let mut ace = std::ptr::null_mut();
        // SAFETY: 已确认 DACL 有且只有一个 ACE，系统返回的指针不逃逸此调用。
        if unsafe { GetAce(dacl, 0, &raw mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetAce 返回已校验 ACL 内的 ACE，先确认类型再读取普通允许项。
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || u32::from(header.AceFlags) & INHERITED_ACE == 0
        {
            return Ok(false);
        }
        // SAFETY: ACE 类型已确认，其 SID 与描述符的生命周期一致。
        let allow = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = (&raw const allow.SidStart).cast_mut().cast();
        Ok(allow.Mask == FILE_ALL_ACCESS && current_user_owns(sid)?)
    })();
    // SAFETY: 描述符由 GetNamedSecurityInfoW 分配，结果不保留内部指针。
    unsafe { LocalFree(descriptor) };
    result
}

#[cfg(windows)]
#[test]
fn ordinary_children_inherit_access_only_for_the_current_user() {
    let fixture = Fixture::new("inherited-user-access");
    let dir = fixture.0.join("ordinary-dir");
    let file = fixture.0.join("ordinary-file");
    let nested = dir.join("nested-file");
    fs::create_dir(&dir).unwrap();
    fs::write(&file, b"ordinary").unwrap();
    fs::write(&nested, b"nested").unwrap();
    // 普通创建仍可能使用默认 TokenOwner；此处检查继承的授权 SID 必须是用户，
    // 而不是动态 owner、Administrators 或 Everyone，且不能丢失对子目录的继承。
    for path in [&dir, &file, &nested] {
        assert!(inherited_dacl_is_user_only(path).unwrap(), "{path:?}");
    }
}

#[cfg(windows)]
#[test]
fn an_existing_cache_directory_writable_by_everyone_is_refused() {
    let fixture = Fixture::new("cache-dacl");
    let dir = fixture.0.join("cache");
    create_private_dir(&dir).unwrap();
    assert!(CodeCache::open(&dir, [0x5e; 32], Vec::new()).is_ok());
    replace_dacl(&dir, "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;WD)");
    assert_eq!(
        CodeCache::open(&dir, [0x5e; 32], Vec::new())
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied,
    );
}

#[cfg(windows)]
#[test]
fn a_secret_readable_by_everyone_is_refused() {
    let fixture = Fixture::new("secret-dacl");
    let path = fixture.0.join("secret");
    let secret = private_secret(&path).unwrap();
    assert_eq!(private_secret(&path).unwrap(), secret);
    replace_dacl(&path, "D:P(A;;FA;;;OW)(A;;FR;;;WD)");
    assert_eq!(
        private_secret(&path).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied,
    );
}

#[cfg(windows)]
#[test]
fn a_secret_with_a_null_dacl_is_refused() {
    let fixture = Fixture::new("secret-null-dacl");
    let path = fixture.0.join("secret");
    private_secret(&path).unwrap();
    replace_dacl(&path, "D:NO_ACCESS_CONTROL");
    assert_eq!(
        private_secret(&path).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied,
    );
}
