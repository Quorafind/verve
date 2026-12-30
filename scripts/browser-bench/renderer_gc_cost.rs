//! 不启动图形宿主，直接测量同一份发布库对存活对象图的完整回收。
//! Windows x64，构建命令和方法见 browser-bench/README.md。
extern crate boa_builtins as _;
extern crate boa_jit as _;

use boa_core::{
    Context, Source, js_string,
    object::cell::cell_function_feedback_cell,
    vm::feedback::{FeedbackCell, FeedbackVector},
};
use std::{ffi::c_void, ptr, time::Instant};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> *mut c_void;
    fn QueryThreadCycleTime(handle: *mut c_void, cycles: *mut u64) -> i32;
}

fn cycles() -> u64 {
    let mut n = 0;
    // SAFETY: 当前线程的伪句柄以及独占的输出计数器。
    assert_ne!(
        unsafe { QueryThreadCycleTime(GetCurrentThread(), ptr::from_mut(&mut n)) },
        0
    );
    n
}

// 每次从全局根重新取函数，不能让探针持有的堆地址跨越迁移。
fn feedback_counts(ctx: &mut Context) -> (usize, usize) {
    let mut vectors = 0;
    let mut sites = 0;
    for name in ["readPeer", "dispatchPeer", "exercisePeer"] {
        let value = ctx
            .global_object()
            .get(js_string!(name), ctx)
            .expect("read hot function");
        let function = value.as_object().expect("hot function");
        if let Some(vector) = cell_function_feedback_cell(function.cell_ptr())
            .and_then(|cell| FeedbackCell::from_cell(cell).vector())
        {
            vectors += 1;
            sites += (0..FeedbackVector::slot_count(vector))
                .filter(|&index| FeedbackVector::call_feedback(vector, index).2 > 0)
                .count();
        }
    }
    (vectors, sites)
}

fn measure(ctx: &mut Context, phase: &str, feedback: bool) {
    let hot = matches!(phase, "warm" | "rewarm");
    let entries = feedback.then(|| ctx.jit_stats().entries);
    let before = ctx.heap().stats();
    let now = Instant::now();
    let start = cycles();
    if hot {
        let result = ctx
            .eval(Source::from_bytes("exercisePeer()"))
            .expect("exercise hot functions");
        assert_eq!(result.as_boolean(), Some(true));
    } else {
        ctx.release_idle_caches();
    }
    let delta = cycles() - start;
    let micros = now.elapsed().as_micros();
    let after = ctx.heap().stats();
    let full = after.full_collections - before.full_collections;
    assert!(hot || full >= 1);
    let extra = if let Some(previous) = entries {
        let jit = ctx.jit_stats();
        let entered = jit.entries - previous;
        let (vectors, sites) = feedback_counts(ctx);
        if hot {
            assert!(entered > 0 && jit.live_code_bytes > 0, "no JIT execution");
            assert!(vectors >= 2 && sites > 0, "missing call feedback");
        } else {
            assert_eq!(vectors, 0, "feedback still attached after release");
        }
        format!(",{entered},{},{vectors},{sites}", jit.live_code_bytes)
    } else {
        String::new()
    };
    println!(
        "{phase},{full},{delta},{micros},{},{}{extra}",
        (after.total_pause - before.total_pause).as_micros(),
        after.live_bytes
    );
}

fn main() {
    let feedback = std::env::args().any(|arg| arg == "--feedback");
    let mut ctx = Context::default();
    ctx.jit_options_mut().t2_sync = true;
    ctx.jit_options_mut().background = false;
    ctx.eval(Source::from_bytes(
        r#"
        globalThis.graph = new Array(120000);
        for (let i=0; i<graph.length; i++) graph[i]={id:i, next:null, peer:null, text:'node-'+i};
        for (let i=0; i<graph.length; i++) {
            graph[i].next=graph[(i+1)%graph.length];
            graph[i].peer=graph[(i*7919+41)%graph.length];
        }
        globalThis.draft='unsaved';
    "#,
    ))
    .expect("create graph");
    let header = "phase,full,cycles,elapsed_us,gc_us,live_bytes";
    if feedback {
        // 只捕获标量，不捕获 graph 或节点。恢复时必须复用同一闭包及调用者。
        ctx.eval(Source::from_bytes(
            r#"
            globalThis.readPeer = (bias => node => node.peer.id + bias)(7);
            globalThis.dispatchPeer = function(fn, node) { return fn(node); };
            globalThis.exercisePeer = function() {
                for (let i = 0; i < 8192; i++) {
                    if (dispatchPeer(readPeer, graph[i]) !== (i * 7919 + 41) % 120000 + 7)
                        return false;
                }
                return draft === 'unsaved';
            };
        "#,
        ))
        .expect("install hot functions");
        println!("{header},jit_entries,live_code_bytes,feedback_vectors,call_sites");
        measure(&mut ctx, "warm", true);
    } else {
        println!("{header}");
    }
    measure(&mut ctx, "first", feedback);
    // 无中间 JS、分配或待处理用户任务，单独观察仍存活的大图。
    for i in 1..=3 {
        measure(&mut ctx, &format!("quiet{i}"), feedback);
    }
    if feedback {
        assert!(ctx.verify_heap().is_ok());
        measure(&mut ctx, "rewarm", true);
    }
    let valid = ctx
        .eval(Source::from_bytes(
            r#"
        (() => {
            for(let i=0; i<graph.length; ++i) {
                const item=graph[i];
                if(item.id!==i || item.text!=='node-'+i ||
                   item.next!==graph[(i+1)%graph.length] ||
                   item.peer!==graph[(i*7919+41)%graph.length]) return false;
            }
            return draft==='unsaved';
        })()
    "#,
        ))
        .expect("recover graph");
    assert_eq!(valid.as_boolean(), Some(true));
    measure(&mut ctx, "used", feedback);
    ctx.eval(Source::from_bytes("globalThis.graph=null"))
        .expect("drop graph");
    measure(&mut ctx, "dead", feedback);
    assert!(ctx.verify_heap().is_ok());
}
