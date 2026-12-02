//! Two isolates of one app flush their code cache at the same moment (P42): the main process and a
//! page share one directory, and neither's entries may corrupt the pack or stop the other's from
//! being read back.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use verve::Runtime;

const SECRET: [u8; 32] = [0x42; 32];
const ROUNDS: usize = 4;

fn runtime(dir: &Path) -> Runtime {
    let mut runtime = Runtime::new();
    runtime
        .set_code_cache_dir_with_secret(dir, SECRET)
        .expect("the cache directory opens");
    runtime
}

#[test]
fn two_isolates_flushing_at_once_keep_both_entries_and_a_whole_pack() {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("isolates-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("Code Cache");
    let modules: Vec<(PathBuf, String)> = (0..2)
        .map(|n| {
            let path = root.join(format!("mod{n}.cjs"));
            let source = format!("module.exports = {{ v: 'm{n}' }};\n");
            std::fs::create_dir_all(&root).expect("a folder");
            std::fs::write(&path, &source).expect("a module");
            (path, source)
        })
        .collect();

    for round in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(modules.len()));
        let threads: Vec<_> = modules
            .iter()
            .cloned()
            .map(|(path, source)| {
                let (barrier, dir) = (Arc::clone(&barrier), dir.clone());
                std::thread::spawn(move || {
                    let mut runtime = runtime(&dir);
                    runtime
                        .load_module(&path, &source)
                        .expect("the module runs");
                    barrier.wait();
                    runtime.flush_code_cache();
                    runtime.code_cache_stats().expect("a cache is set")
                })
            })
            .collect();
        for thread in threads {
            let stats = thread.join().expect("the isolate's thread ends");
            assert_eq!(stats.cjs_refused, 0, "round {round}: nothing is refused");
        }
    }

    // Each module's entry survived the rounds: a new isolate reads both back.
    for (n, (path, source)) in modules.iter().enumerate() {
        let mut fresh = runtime(&dir);
        fresh.load_module(path, source).expect("the module runs");
        let stats = fresh.code_cache_stats().expect("a cache is set");
        assert_eq!(stats.cjs_refused, 0, "module {n} is not refused");
        assert!(stats.cjs_hits >= 1, "module {n} is read back: {stats:?}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The main process and a page, each with the pack of its own role (`Code Cache/.../main` and
/// `.../renderer`), flush at the same moment as the end of a run does: both keep their entry, every
/// time, which one shared pack could not promise.
#[test]
fn a_main_process_and_a_page_flushing_at_once_each_keep_their_entry() {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("roles-{}", std::process::id()));
    for round in 0..8 {
        let base = root.join(format!("round{round}"));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("a folder");
        let roles: Vec<(PathBuf, PathBuf, String)> = ["main", "renderer"]
            .iter()
            .map(|role| {
                let path = base.join(format!("{role}.cjs"));
                let source = format!(
                    "module.exports = {{ v: '{role}' }};
"
                );
                std::fs::write(&path, &source).expect("a module");
                (base.join("cache").join(role), path, source)
            })
            .collect();
        let barrier = Arc::new(Barrier::new(roles.len()));
        let threads: Vec<_> = roles
            .iter()
            .cloned()
            .map(|(dir, path, source)| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let mut runtime = runtime(&dir);
                    runtime
                        .load_module(&path, &source)
                        .expect("the module runs");
                    barrier.wait();
                    runtime.flush_code_cache();
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("the isolate's thread ends");
        }
        for (dir, path, source) in &roles {
            let mut fresh = runtime(dir);
            fresh.load_module(path, source).expect("the module runs");
            let stats = fresh.code_cache_stats().expect("a cache is set");
            assert!(
                stats.cjs_hits >= 1,
                "round {round}: {} is read back: {stats:?}",
                path.display()
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
