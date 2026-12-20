//! Deterministic T0 vs T1 vs T2 differential tests (`jit diff`) and `--features jit,fuzz`
//! verification.

use boa_core::{
    Context, Source,
    vm::{DeoptStress, TierMode},
};

fn fresh_context() -> Context {
    #[cfg(feature = "fuzz")]
    {
        boa_core::context::ContextBuilder::new()
            .instructions_remaining(usize::MAX)
            .build()
            .expect("unlimited fuzz context")
    }
    #[cfg(not(feature = "fuzz"))]
    {
        Context::default()
    }
}

/// Minimal deterministic xorshift64 PRNG so every seed reproduces the exact same JS program.
struct Rng(u64);

impl Rng {
    const fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    const fn range(&mut self, lo: i32, hi: i32) -> i32 {
        let span = (hi - lo + 1) as u64;
        lo + (self.next_u64() % span) as i32
    }
}

/// Generates a deterministic JS workload exercising arithmetic, closures, objects/ICs,
/// packed & holey arrays, Map/Set, strings/RegExp, and exceptions across all tiers.
fn build_diff_script(seed: u64) -> String {
    let mut rng = Rng(seed);
    let a = rng.range(2, 17);
    let b = rng.range(3, 19);
    let c = rng.range(1, 11);
    let mod_n = rng.range(5, 29);
    let str_idx = rng.range(0, 7);
    let throw_at = rng.range(4, 15);
    let key_pick = rng.range(0, 2);

    format!(
        r#"
        function arithKernel(n, x, y) {{
            let acc = 0;
            let f = 0.25;
            for (let i = 1; i <= n; i++) {{
                const q = ((i * {a} + x) | 0) % {mod_n};
                acc = (acc + q - ((i & 1) ? y : -y)) | 0;
                f += (i % {b}) / {c};
            }}
            const nz = Object.is(-0 * 1, -0) ? 1 : 0;
            const nanFlag = Number.isNaN(0 / 0) ? 1 : 0;
            return acc + ":" + Math.round(f * 100) + ":" + nz + ":" + nanFlag;
        }}

        function closureKernel(start) {{
            let captured = start | 0;
            function step(k) {{
                if (k <= 0) return captured;
                captured = (captured + k * {c}) | 0;
                return step(k - 1);
            }}
            const makeAdder = (delta) => (v) => (v + delta + captured) | 0;
            const add = makeAdder({a});
            let total = step(12);
            for (let i = 0; i < 30; i++) total = (total + add(i)) | 0;
            return total;
        }}

        function objectAndCollectionKernel() {{
            const shapes = [
                {{ x: {a}, y: {b}, z: 1 }},
                {{ y: {b}, x: {a}, w: 2 }},
                {{ x: {c}, y: {a}, extra: 3 }},
            ];
            const proto = {{ inherited: {mod_n} }};
            const derived = Object.create(proto);
            derived.x = {b};
            let sum = 0;
            for (let i = 0; i < 45; i++) {{
                const o = shapes[i % shapes.length];
                sum += o.x + o.y + (o.z ?? 0);
            }}
            sum += derived.x + derived.inherited;

            const arr = [];
            for (let i = 0; i < 24; i++) arr.push((i * {a} + {c}) % 97);
            arr[30] = {b}; // promote to holey
            let arrSum = 0;
            for (const v of arr) arrSum += v === undefined ? 1 : v;
            const popped = arr.pop();

            const m = new Map();
            const s = new Set();
            for (let i = 0; i < 20; i++) {{
                const k = "k" + (i % 9);
                m.set(k, (m.get(k) ?? 0) + i + {key_pick});
                s.add(k);
            }}
            m.delete("k" + {key_pick});
            let colSum = 0;
            for (const [k, v] of m) {{
                if (s.has(k)) colSum += v;
            }}
            return sum + ":" + arrSum + ":" + popped + ":" + colSum + ":" + m.size;
        }}

        function stringRegexAndTryKernel() {{
            const base = "ab{a}cd{b}ef{c}gh1234";
            let cc = 0;
            for (let i = 0; i < 35; i++) {{
                const ch = base[(i + {str_idx}) % base.length];
                cc += ch.charCodeAt(0);
            }}
            const re = /\d+/g;
            let matches = 0;
            let text = "x{a}y{b}z{c}w99";
            for (let r = 0; r < 25; r++) {{
                re.lastIndex = 0;
                let hit;
                while ((hit = re.exec(text)) !== null) {{
                    matches += hit[0].length;
                }}
            }}

            function maybeThrow(i) {{
                if (i === {throw_at}) throw new RangeError("e" + i);
                return (i * {b}) | 0;
            }}
            let caught = 0;
            let fin = 0;
            let okSum = 0;
            for (let i = 0; i < 35; i++) {{
                try {{
                    okSum = (okSum + maybeThrow(i)) | 0;
                }} catch (e) {{
                    caught += e.message.length;
                }} finally {{
                    fin++;
                }}
            }}
            return cc + ":" + matches + ":" + okSum + ":" + caught + ":" + fin;
        }}

        let out = "";
        for (let r = 0; r < 35; r++) {{
            out = arithKernel(60, {a}, {b})
                + "|" + closureKernel({c} + r)
                + "|" + objectAndCollectionKernel()
                + "|" + stringRegexAndTryKernel();
        }}
        out
        "#
    )
}

fn eval_with_tier(script: &str, tier: TierMode, sync_t2: bool) -> (String, u64, u64) {
    let mut ctx = fresh_context();
    {
        let opts = ctx.jit_options_mut();
        opts.apply_tier(tier);
        if sync_t2 {
            opts.t2_sync = true;
            opts.background = false;
        }
    }
    let val = ctx
        .eval(Source::from_bytes(script))
        .expect("diff script eval");
    let text = val
        .to_string(&mut ctx)
        .expect("result to_string")
        .to_std_string_escaped();
    let stats = ctx.jit_stats();
    (text, stats.compiled, stats.entries)
}

#[test]
fn jit_diff_determinism_t0_t1_t2() {
    const SEEDS: [u64; 8] = [
        0x1337, 0xCAFE, 0xBEEF, 0x2026, 0xDEAD, 0xFACE, 0xABCD, 0x7777,
    ];
    let mut total_t1_entries = 0u64;
    let mut total_t2_entries = 0u64;

    for seed in SEEDS {
        let script = build_diff_script(seed);
        let (expected, t0_compiled, t0_entries) = eval_with_tier(&script, TierMode::T0, false);
        assert_eq!((t0_compiled, t0_entries), (0, 0), "T0 must not compile");

        let (t1_out, t1_compiled, t1_entries) = eval_with_tier(&script, TierMode::T1Eager, false);
        assert_eq!(
            t1_out, expected,
            "T1Eager diverged from T0 on seed {seed:#x}"
        );
        assert!(t1_compiled > 0 && t1_entries > 0, "T1Eager did not execute");
        total_t1_entries += t1_entries;

        let (t2_out, t2_compiled, t2_entries) = eval_with_tier(&script, TierMode::T2Eager, true);
        assert_eq!(
            t2_out, expected,
            "T2Eager diverged from T0 on seed {seed:#x}"
        );
        assert!(t2_compiled > 0 && t2_entries > 0, "T2Eager did not execute");
        total_t2_entries += t2_entries;

        let (def_out, _, _) = eval_with_tier(&script, TierMode::Default, true);
        assert_eq!(
            def_out, expected,
            "Default diverged from T0 on seed {seed:#x}"
        );
    }

    assert!(total_t1_entries >= SEEDS.len() as u64);
    assert!(total_t2_entries >= SEEDS.len() as u64);
}

#[test]
fn jit_diff_stress_deopt_and_moving_gc_match_t0() {
    let script = build_diff_script(0x5A5A_1234);
    let (expected, _, _) = eval_with_tier(&script, TierMode::T0, false);

    let mut ctx = fresh_context();
    {
        let opts = ctx.jit_options_mut();
        opts.apply_tier(TierMode::T2Eager);
        opts.t2_sync = true;
        opts.background = false;
        opts.deopt_stress = DeoptStress::Random {
            seed: 42,
            probability: 0.35,
        };
    }
    {
        let mut heap = ctx.heap_options_mut();
        heap.move_all = true;
        heap.verify = true;
    }

    let val = ctx
        .eval(Source::from_bytes(&script))
        .expect("stressed T2 eval");
    let got = val
        .to_string(&mut ctx)
        .expect("result to_string")
        .to_std_string_escaped();
    assert_eq!(got, expected);
}

#[cfg(feature = "fuzz")]
#[test]
fn jit_with_fuzz_feature_unlimited_budget_compiles_and_limited_budget_stops() {
    use boa_core::context::ContextBuilder;
    use boa_core::error::EngineError;

    let script = build_diff_script(0xF022);

    // Unlimited instruction budget under `--features jit,fuzz` must execute T2 JIT normally.
    let mut t0 = ContextBuilder::new()
        .instructions_remaining(usize::MAX)
        .build()
        .expect("t0 fuzz ctx");
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0
        .eval(Source::from_bytes(&script))
        .expect("t0 eval")
        .to_string(&mut t0)
        .expect("str")
        .to_std_string_escaped();

    let mut t2 = ContextBuilder::new()
        .instructions_remaining(usize::MAX)
        .build()
        .expect("t2 fuzz ctx");
    t2.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got = t2
        .eval(Source::from_bytes(&script))
        .expect("t2 eval under jit,fuzz")
        .to_string(&mut t2)
        .expect("str")
        .to_std_string_escaped();
    assert_eq!(got, expected);
    assert!(
        t2.jit_stats().compiled > 0 && t2.jit_stats().entries > 0,
        "T2 JIT must stay active under --features jit,fuzz when instructions_remaining == usize::MAX"
    );

    // Bounded instruction budget must terminate cleanly with NoInstructionsRemain.
    let mut bounded = ContextBuilder::new()
        .instructions_remaining(32)
        .build()
        .expect("bounded fuzz ctx");
    bounded.jit_options_mut().apply_tier(TierMode::T2Eager);
    let err = bounded
        .eval(Source::from_bytes(
            "let s = 0; for (let i = 0; i < 1000; i++) s += i; s",
        ))
        .expect_err("bounded fuzz context must stop on instruction limit");
    assert_eq!(err.as_engine(), Some(&EngineError::NoInstructionsRemain));
}
