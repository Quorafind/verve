//! Differential, benchmark, protection, and memory-lifecycle unit tests for the x86-64 regex JIT.

use std::fmt::Write as _;
use std::rc::Rc;

use boa_masm::exec::{CodeLimits, LiveCode};

use crate::{CompiledRegex, DEFAULT_MAX_STEPS, Flags, RegexError};

fn to_utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn assert_diff_case(
    live: &Rc<LiveCode>,
    pattern: &str,
    flags: Flags,
    text: &str,
    starts: &[usize],
) {
    let vm = CompiledRegex::compile(pattern, flags).unwrap();
    assert!(vm.can_jit(), "expected can_jit() == true for /{pattern}/");
    let Some(jit) = vm.compile_jit(live) else {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        panic!("expected compile_jit().is_some() on JIT target for /{pattern}/");
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return;
    };
    assert!(jit.code_len_latin1() > 0);
    assert!(jit.code_len_utf16() > 0);

    let utf16 = to_utf16(text);
    let is_latin1 = text.chars().all(|c| u32::from(c) <= 0xFF);
    let latin1: Vec<u8> = if is_latin1 {
        text.chars().map(|c| c as u8).collect()
    } else {
        Vec::new()
    };

    for &start in starts {
        assert_eq!(
            jit.find_utf16(&utf16, start),
            vm.find_utf16(&utf16, start),
            "utf16 mismatch for /{pattern}/ at start={start} on {text:?}"
        );
        assert_eq!(
            jit.find_str(text, start),
            vm.find_str(text, start),
            "find_str mismatch for /{pattern}/ at start={start} on {text:?}"
        );
        if is_latin1 {
            assert_eq!(
                jit.find_latin1(&latin1, start),
                vm.find_latin1(&latin1, start),
                "latin1 mismatch for /{pattern}/ at start={start} on {text:?}"
            );
        }
    }

    assert_eq!(
        jit.is_match_utf16(&utf16),
        vm.is_match_utf16(&utf16, 0),
        "is_match_utf16 mismatch for /{pattern}/"
    );
    assert_eq!(
        jit.find_all_utf16(&utf16),
        vm.find_all_utf16(&utf16),
        "find_all_utf16 mismatch for /{pattern}/"
    );
    if is_latin1 {
        assert_eq!(
            jit.is_match_latin1(&latin1),
            vm.is_match_latin1(&latin1, 0),
            "is_match_latin1 mismatch for /{pattern}/"
        );
        assert_eq!(
            jit.find_all_latin1(&latin1),
            vm.find_all_latin1(&latin1),
            "find_all_latin1 mismatch for /{pattern}/"
        );
    }
}

#[test]
fn jit_vs_vm_differential_core_matrix() {
    let live = Rc::new(LiveCode::unlimited());
    let cases: &[(&str, Flags, &str, &[usize])] = &[
        (
            "hello",
            Flags::empty(),
            "xxhelloyyhello",
            &[0, 2, 3, 14, 20],
        ),
        ("", Flags::empty(), "ab", &[0, 1, 2]),
        ("abc", Flags::IGNORE_CASE, "zzAbC123", &[0, 2, 3]),
        ("a+", Flags::IGNORE_CASE, "xxAaAaB", &[0, 2]),
        (r"\s+foo", Flags::IGNORE_CASE, "  \t\nFOO", &[0, 1]),
        (r"\D+\d+", Flags::IGNORE_CASE, "abc123", &[0]),
        ("^hello$", Flags::empty(), "hello", &[0, 1]),
        ("^foo$", Flags::MULTILINE, "bar\nfoo\rbaz", &[0, 4]),
        ("^foo$", Flags::MULTILINE, "a\u{2028}foo\u{2029}b", &[0, 2]),
        (
            "a.b",
            Flags::empty(),
            "a\nb a\rb a\u{2028}b axb",
            &[0, 4, 8],
        ),
        ("a.b", Flags::DOT_ALL, "a\nb a\u{2029}b", &[0, 4]),
        (".*x", Flags::empty(), "abc\ndefxghix", &[0, 4]),
        (".*x", Flags::DOT_ALL, "abc\ndefxghix", &[0]),
        (r"\bcat\b", Flags::empty(), "scatter cat! cat", &[0, 8, 12]),
        (r"\Bcat\B", Flags::empty(), "cat scatter", &[0, 5]),
        (r"\b", Flags::empty(), "", &[0]),
        (r"\B", Flags::empty(), "", &[0]),
        (r"[\b\-a-c\d]+", Flags::empty(), "\x08-a9z", &[0]),
        ("[]", Flags::empty(), "abc", &[0]),
        ("[^]", Flags::empty(), "\n", &[0]),
        ("[^a-z]+", Flags::empty(), "ab123\u{00E9}cd", &[0, 2]),
        (
            r"[\u4e00-\u9fff]+",
            Flags::empty(),
            "abc你好世界123",
            &[0, 3],
        ),
        (
            "[\u{00C0}-\u{00FF}]+",
            Flags::empty(),
            "ab\u{00E9}\u{00F1}cd",
            &[0],
        ),
    ];
    for &(pat, flags, text, starts) in cases {
        assert_diff_case(&live, pat, flags, text, starts);
    }
    assert_eq!(live.live_bytes(), 0);
}

#[test]
fn jit_vs_vm_differential_alternation_quantifiers_captures_and_sticky() {
    let live = Rc::new(LiveCode::unlimited());
    let cases: &[(&str, Flags, &str, &[usize])] = &[
        ("a|ab", Flags::empty(), "ab", &[0]),
        ("((a)|(ab))((c)|(bc))", Flags::empty(), "abc", &[0]),
        ("(z)((a+)?(b+)?(c))*", Flags::empty(), "zaacbbbcac", &[0]),
        ("(?:(a)|(b))+", Flags::empty(), "abba", &[0]),
        ("a+?", Flags::empty(), "aaaa", &[0]),
        ("<.*?>", Flags::empty(), "<a><b>", &[0]),
        ("a{2,4}?", Flags::empty(), "aaaaa", &[0]),
        ("a{2,4}", Flags::empty(), "aaaaa", &[0]),
        ("a{0}b", Flags::empty(), "b", &[0]),
        ("(?:a*)*", Flags::empty(), "aa", &[0]),
        ("(?:)+", Flags::empty(), "abc", &[0]),
        ("(a*)*a", Flags::empty(), "aa", &[0]),
        ("a*", Flags::GLOBAL, "aba", &[0, 1, 2, 3]),
        ("abc", Flags::STICKY, "xxabc", &[0, 1, 2, 3]),
        (
            "k0|k1|k2|k3|k4|k5|k6|k7|k8|k9",
            Flags::empty(),
            "zzk7yy",
            &[0, 2],
        ),
        (
            "([a-z]+)-([0-9]+)|([a-z]+)",
            Flags::empty(),
            "foo-42 bar",
            &[0, 7],
        ),
    ];
    for &(pat, flags, text, starts) in cases {
        assert_diff_case(&live, pat, flags, text, starts);
    }
    assert_eq!(live.live_bytes(), 0);
}

#[test]
fn bench_js_token_pattern_jit_matches_vm_and_node_v22_golden() {
    // Frozen output from Node v22.21.1 running scripts/js-bench/bench.js TOKEN_PATTERN.
    const TOKEN_PATTERN: &str = r#"//[^\n]*|\s+|[A-Za-z_$][\w$]*|\d+|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|===|!==|=>|&&|\|\||[+\-*/%<>=!?:;,.(){}\[\]]"#;
    let live = Rc::new(LiveCode::unlimited());
    let vm = CompiledRegex::compile(TOKEN_PATTERN, Flags::STICKY).unwrap();
    assert!(vm.can_jit());
    let Some(jit) = vm.compile_jit(&live) else {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        panic!("TOKEN_PATTERN must compile to native JIT");
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return;
    };

    let mut sample = String::new();
    let mut i = 0usize;
    while sample.len() < 500 {
        let _ = write!(
            sample,
            "function name{i}(a, b) {{ const x = a + {i}; // note {i}\n  return x * b + '{i}'; }}\n"
        );
        i += 1;
    }
    assert_eq!(sample.len(), 518);

    let bytes = sample.as_bytes();
    let utf16 = to_utf16(&sample);
    let mut ranges = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let vm_m = vm.find_latin1(bytes, pos);
        let jit_l1 = jit.find_latin1(bytes, pos);
        let jit_u16 = jit.find_utf16(&utf16, pos);
        assert_eq!(jit_l1, vm_m, "latin1 mismatch at pos={pos}");
        assert_eq!(jit_u16, vm_m, "utf16 mismatch at pos={pos}");
        if let Some(m) = jit_l1 {
            ranges.push(m.range);
            pos = m.range.1;
        } else {
            pos += 1;
        }
    }

    assert_eq!(ranges.len(), 294);
    assert_eq!(
        &ranges[..12],
        &[
            (0, 8),
            (8, 9),
            (9, 14),
            (14, 15),
            (15, 16),
            (16, 17),
            (17, 18),
            (18, 19),
            (19, 20),
            (20, 21),
            (21, 22),
            (22, 23)
        ]
    );
    assert_eq!(
        &ranges[ranges.len() - 8..],
        &[
            (508, 509),
            (509, 510),
            (510, 511),
            (511, 514),
            (514, 515),
            (515, 516),
            (516, 517),
            (517, 518)
        ]
    );
    drop(jit);
    assert_eq!(live.live_bytes(), 0);
}

#[test]
fn bench_js_regex_email_and_date_jit_match_vm_and_node_v22_golden() {
    // Frozen output from Node v22.21.1 running scripts/js-bench/bench.js regex benchmark patterns.
    let live = Rc::new(LiveCode::unlimited());
    let mut text = String::new();
    for i in 0..20usize {
        let _ = writeln!(text, "foo{i} bar@example.com baz 2024-01-{}", (i % 28) + 1);
    }
    assert_eq!(text.len(), 721);
    let utf16 = to_utf16(&text);

    let email_vm = CompiledRegex::compile(r"(\w+)@(\w+)\.com", Flags::GLOBAL).unwrap();
    let date_vm = CompiledRegex::compile(r"\d{4}-\d\d-\d+", Flags::GLOBAL).unwrap();
    assert!(email_vm.can_jit() && date_vm.can_jit());
    let Some(email_jit) = email_vm.compile_jit(&live) else {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        panic!("email regex must compile to native JIT");
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return;
    };
    let date_jit = date_vm.compile_jit(&live).unwrap();

    let emails_l1 = email_jit.find_all_latin1(text.as_bytes());
    let emails_u16 = email_jit.find_all_utf16(&utf16);
    assert_eq!(emails_l1, email_vm.find_all_latin1(text.as_bytes()));
    assert_eq!(emails_u16, emails_l1);
    assert_eq!(emails_l1.len(), 20);
    assert_eq!(emails_l1[0].range, (5, 20));
    assert_eq!(emails_l1[0].group(1).map(|r| &text[r.0..r.1]), Some("bar"));
    assert_eq!(
        emails_l1[0].group(2).map(|r| &text[r.0..r.1]),
        Some("example")
    );
    assert_eq!(emails_l1[19].range, (690, 705));

    let dates_l1 = date_jit.find_all_latin1(text.as_bytes());
    let dates_u16 = date_jit.find_all_utf16(&utf16);
    assert_eq!(dates_l1, date_vm.find_all_latin1(text.as_bytes()));
    assert_eq!(dates_u16, dates_l1);
    assert_eq!(dates_l1.len(), 20);
    assert_eq!(dates_l1[0].range, (25, 34));
    assert_eq!(dates_l1[19].range, (710, 720));

    let replaced_len = text.len()
        - dates_l1
            .iter()
            .map(|m| m.range.1 - m.range.0)
            .sum::<usize>()
        + dates_l1.len();
    assert_eq!(replaced_len, 550);
}

#[test]
fn step_limit_catastrophic_backtracking_and_stack_overflow_fallback() {
    let live = Rc::new(LiveCode::unlimited());
    let evil_vm = CompiledRegex::compile("(a+)+b", Flags::empty()).unwrap();
    let Some(evil_jit) = evil_vm.compile_jit(&live) else {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        panic!("(a+)+b must compile to native JIT");
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return;
    };
    let input = format!("{}c", "a".repeat(30));
    let input_u16 = to_utf16(&input);
    assert_eq!(
        evil_jit
            .find_latin1_with_limit(input.as_bytes(), 0, 10_000)
            .unwrap_err(),
        RegexError::StepLimitExceeded
    );
    assert_eq!(
        evil_jit
            .find_utf16_with_limit(&input_u16, 0, 10_000)
            .unwrap_err(),
        RegexError::StepLimitExceeded
    );
    assert_eq!(
        evil_jit.find_latin1_with_limit(b"aab", 0, 0).unwrap_err(),
        RegexError::StepLimitExceeded
    );

    // Tiny backtrack buffer forces StackOverflow and transparent R1 VM fallback.
    let nested_vm = CompiledRegex::compile("(z)((a+)?(b+)?(c))*", Flags::empty()).unwrap();
    let nested_jit = nested_vm.compile_jit(&live).unwrap();
    let sample = "zaacbbbcac";
    let expected = nested_vm.find_latin1(sample.as_bytes(), 0);
    for tiny_cap in [0usize, 3, 6] {
        let (res_l1, fell_back_l1) =
            nested_jit.find_latin1_with_bt_cap(sample.as_bytes(), 0, DEFAULT_MAX_STEPS, tiny_cap);
        assert!(
            fell_back_l1,
            "expected StackOverflow fallback for bt_cap={tiny_cap}"
        );
        assert_eq!(res_l1.unwrap(), expected);

        let (res_u16, fell_back_u16) =
            nested_jit.find_utf16_with_bt_cap(&to_utf16(sample), 0, DEFAULT_MAX_STEPS, tiny_cap);
        assert!(
            fell_back_u16,
            "expected UTF-16 StackOverflow fallback for bt_cap={tiny_cap}"
        );
        assert_eq!(res_u16.unwrap(), expected);
    }
}

#[test]
fn unsupported_patterns_budget_limits_and_unwind_lifecycle() {
    let live = Rc::new(LiveCode::unlimited());
    let ineligible = [
        (r"(\w+)-\1", Flags::empty()),
        (r"foo(?=bar)", Flags::empty()),
        (r"(?<=ab)c", Flags::empty()),
        (r"^\u{1F600}.$", Flags::UNICODE),
        ("abc", Flags::UNICODE),
        ("héllo", Flags::IGNORE_CASE),
        ("[é]", Flags::IGNORE_CASE),
    ];
    for (pat, flags) in ineligible {
        let re = CompiledRegex::compile(pat, flags).unwrap();
        assert!(!re.can_jit(), "expected can_jit() == false for /{pat}/");
        assert!(re.compile_jit(&live).is_none());
    }
    assert_eq!(live.live_bytes(), 0);

    // Exhausted CodeLimits gracefully returns None without leaking any mapped pages.
    let zero_live = Rc::new(LiveCode::new(CodeLimits {
        max_live_bytes: 0,
        max_total_bytes: 0,
    }));
    let simple = CompiledRegex::compile(r"\w+@\w+\.com", Flags::empty()).unwrap();
    assert!(simple.compile_jit(&zero_live).is_none());
    assert_eq!(zero_live.live_bytes(), 0);

    // 小程序的两种字符宽度可共用内存页。用需要两次映射的程序实测第一次
    // 分配的字节数，确保第二次遇到预算限制时确实释放了第一次的映射。
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let large = CompiledRegex::compile(&"[a-z][0-9]".repeat(512), Flags::empty()).unwrap();
        let probe = Rc::new(LiveCode::unlimited());
        let latin1 = super::compile_program(large.program(), super::ElemWidth::Latin1, &probe)
            .expect("Latin-1 must compile");
        let first_bytes = probe.live_bytes();
        let utf16 = super::compile_program(large.program(), super::ElemWidth::Utf16, &probe)
            .expect("UTF-16 must compile");
        assert!(probe.live_bytes() > first_bytes);
        drop((latin1, utf16));

        let limited = Rc::new(LiveCode::new(CodeLimits {
            max_live_bytes: first_bytes,
            max_total_bytes: first_bytes,
        }));
        assert!(large.compile_jit(&limited).is_none());
        assert_eq!(limited.total_bytes(), first_bytes);
        assert_eq!(limited.live_bytes(), 0);
        assert_eq!(limited.regions(), 0);
    }

    // Unwind registration on Windows x64 and complete reclamation on drop.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let jit = simple.compile_jit(&live).unwrap();
        assert!(live.live_bytes() > 0);
        #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
        assert!(
            jit.has_unwind(),
            "Windows x64 ExecRegion must register UnwindSpec"
        );
        assert!(jit.is_match_latin1(b"hi@boa.com"));
        drop(jit);
        assert_eq!(live.live_bytes(), 0);
        assert_eq!(live.regions(), 0);
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn o11_top_dispatch_jump_table_inner_prefilter_and_inline_scan() {
    let live = Rc::new(LiveCode::unlimited());

    // 1. 13-branch JS tokenizer sticky regex (overlapping first chars `/`, `=`, `!` and 1-branch ops).
    let tok_pat = r#"//[^\n]*|\s+|[A-Za-z_$][\w$]*|\d+|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|===|!==|=>|&&|\|\||[+\-*/%<>=!?:;,.(){}\[\]]"#;
    let tok_re = CompiledRegex::compile(tok_pat, Flags::STICKY).unwrap();
    let tok_jit = tok_re.compile_jit(&live).unwrap();
    let sample = "function f(a, b) { const x = a === b && a !== 0 ? a => a / 2 : 'ok'; // cmt\n return x + 1; }\n";
    let sample_u16: Vec<u16> = sample.encode_utf16().collect();
    let mut pos = 0;
    while pos < sample.len() {
        let vm_m = tok_re.find_latin1(sample.as_bytes(), pos);
        let jit_m = tok_jit.find_latin1(sample.as_bytes(), pos);
        let jit_u16 = tok_jit.find_utf16(&sample_u16, pos);
        assert_eq!(jit_m, vm_m, "sticky mismatch at pos={pos}");
        assert_eq!(jit_u16, vm_m, "sticky utf16 mismatch at pos={pos}");
        pos = vm_m.map_or(pos + 1, |m| m.range.1);
    }

    // 2. Leftmost-first priority with overlapping multi-branch dispatch (including non-ASCII & EOF).
    let prio_pat = r"===|==|=|//|/|abc|a|";
    let prio_re = CompiledRegex::compile(prio_pat, Flags::empty()).unwrap();
    let prio_jit = prio_re.compile_jit(&live).unwrap();
    for text in [
        "===",
        "==",
        "=",
        "//",
        "/",
        "abc",
        "ab",
        "zzz",
        "",
        "中文===",
    ] {
        let u16s: Vec<u16> = text.encode_utf16().collect();
        for start in 0..=u16s.len() {
            assert_eq!(
                prio_jit.find_utf16(&u16s, start),
                prio_re.find_utf16(&u16s, start),
                "leftmost-first mismatch on {text:?} start={start}"
            );
        }
    }

    // 3. InnerByteAfterClass prefilter (`(\w+)@(\w+)\.com` & `\d{4}-\d\d-\d+`) with false positives.
    for pat in [r"(\w+)@(\w+)\.com", r"\d{4}-\d\d-\d+", r"\d{2,4}0"] {
        let re = CompiledRegex::compile(pat, Flags::empty()).unwrap();
        let jit = re.compile_jit(&live).unwrap();
        let hay = " @bad bar@no.org foo123 ok_user@example.com 99-01-2 2024-01-15 12030 end";
        let hay_u16: Vec<u16> = hay.encode_utf16().collect();
        assert_eq!(
            jit.find_all_latin1(hay.as_bytes()),
            re.find_all_latin1(hay.as_bytes()),
            "inner prefilter latin1 mismatch for /{pat}/"
        );
        assert_eq!(
            jit.find_all_utf16(&hay_u16),
            re.find_all_utf16(&hay_u16),
            "inner prefilter utf16 mismatch for /{pat}/"
        );
    }

    // 4. Inline scan loop with capture undo across failed offsets & empty match at EOF.
    for pat in [r"([a-z]+)9", r"(a)?$", r"[0-9]+z|foo|bar"] {
        let re = CompiledRegex::compile(pat, Flags::empty()).unwrap();
        let jit = re.compile_jit(&live).unwrap();
        let hay = "abc def ghi9 12345 foo bar";
        let hay_u16: Vec<u16> = hay.encode_utf16().collect();
        assert_eq!(
            jit.find_all_latin1(hay.as_bytes()),
            re.find_all_latin1(hay.as_bytes()),
            "inline scan latin1 mismatch for /{pat}/"
        );
        assert_eq!(
            jit.find_all_utf16(&hay_u16),
            re.find_all_utf16(&hay_u16),
            "inline scan utf16 mismatch for /{pat}/"
        );
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn sse2_prefilter_and_batched_latin1_range_scan_match_vm_across_boundaries() {
    let live = Rc::new(LiveCode::unlimited());
    let mut text = String::new();
    for i in 0..160 {
        let _ = writeln!(
            text,
            "pad{:0>3} foo{i} user{i}@example.com tail 2024-01-{:02}",
            i % 19,
            (i % 28) + 1
        );
    }
    let hay = text.as_bytes();
    let mut bt_buf = Vec::new();

    for pat in [r"(\w+)@(\w+)\.com", r"\d{4}-\d\d-\d+", r"foo\d+", r"(a)?$"] {
        let vm = CompiledRegex::compile(pat, Flags::empty()).unwrap();
        let jit = vm
            .compile_jit(&live)
            .unwrap_or_else(|| panic!("/{pat}/ must compile to native JIT"));
        let expected: Vec<(usize, usize)> = vm
            .find_all_latin1(hay)
            .into_iter()
            .map(|m| m.range)
            .collect();

        let mut got = Vec::new();
        let mut batch = [(0usize, 0usize); 64];
        let mut pos = 0usize;
        while pos <= hay.len() {
            let (n, done) = jit
                .find_ranges_latin1_batch(hay, pos, DEFAULT_MAX_STEPS, &mut bt_buf, &mut batch)
                .unwrap();
            got.extend_from_slice(&batch[..n]);
            if done || n == 0 {
                break;
            }
            let (ms, me) = batch[n - 1];
            pos = if ms == me { me + 1 } else { me };
        }
        assert_eq!(got, expected, "batched scan mismatch for /{pat}/");
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn prefilter_unaligned_tail_and_empty_match_batch_boundaries() {
    let live = Rc::new(LiveCode::unlimited());
    let mut bt_buf = Vec::new();

    // 1. Unaligned offsets across 16/32/48-byte SIMD boundaries and short (< 16B) tails.
    for pat in [r"(\w+)@(\w+)\.com", r"\d{4}-\d\d-\d+", r"z\d+"] {
        let vm = CompiledRegex::compile(pat, Flags::empty()).unwrap();
        let jit = vm.compile_jit(&live).unwrap();
        for pad_before in [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 47, 48, 49] {
            for pad_after in [0usize, 1, 5, 15, 16, 19] {
                let hay = format!(
                    "{}a@b.com {}2024-05-09 {}z42{}",
                    "x".repeat(pad_before),
                    "y".repeat(pad_before % 13),
                    "w".repeat(pad_after % 11),
                    ".".repeat(pad_after),
                );
                let bytes = hay.as_bytes();
                for start in [0usize, 1, pad_before.min(bytes.len()), bytes.len()] {
                    assert_eq!(
                        jit.find_latin1(bytes, start),
                        vm.find_latin1(bytes, start),
                        "prefilter boundary mismatch for /{pat}/ pad=({pad_before},{pad_after}) start={start}"
                    );
                }
            }
        }
    }

    // 2. > 64 matches including zero-length matches at every boundary.
    for pat in [r"a?", r"b*", r"\d*"] {
        let vm = CompiledRegex::compile(pat, Flags::empty()).unwrap();
        let jit = vm.compile_jit(&live).unwrap();
        let hay = "a1b2a3b4".repeat(16);
        let bytes = hay.as_bytes();
        let expected: Vec<(usize, usize)> = vm
            .find_all_latin1(bytes)
            .into_iter()
            .map(|m| m.range)
            .collect();
        assert!(expected.len() > 64);

        let mut got = Vec::new();
        let mut batch = [(0usize, 0usize); 64];
        let mut pos = 0usize;
        while pos <= bytes.len() {
            let (n, done) = jit
                .find_ranges_latin1_batch(bytes, pos, DEFAULT_MAX_STEPS, &mut bt_buf, &mut batch)
                .unwrap();
            got.extend_from_slice(&batch[..n]);
            if done || n == 0 {
                break;
            }
            let (ms, me) = batch[n - 1];
            pos = if ms == me { me + 1 } else { me };
        }
        assert_eq!(got, expected, "zero-length batch mismatch for /{pat}/");
    }
}

mod a64_offline_tests {
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    use boa_masm::exec::UnwindSpec;

    use crate::jit::compile::{ElemWidth, has_top_dispatch};
    use crate::jit::compile_a64::{A64_REGEX_FRAME_BYTES, emit_bytes};
    use crate::{CompiledRegex, Flags};

    fn push_shdr(
        out: &mut Vec<u8>,
        name: u32,
        kind: u32,
        flags: u64,
        off: u64,
        size: u64,
        align: u64,
    ) {
        out.extend_from_slice(&name.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&0_u64.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&align.to_le_bytes());
        out.extend_from_slice(&0_u64.to_le_bytes());
    }

    fn wrap_elf64_aarch64(code: &[u8]) -> Vec<u8> {
        let shstrtab = b"\0.text\0.shstrtab\0";
        let code_off: u64 = 64;
        let code_len = u64::try_from(code.len()).unwrap();
        let shstr_off = code_off + code_len;
        let shstr_len = u64::try_from(shstrtab.len()).unwrap();
        let sh_off = (shstr_off + shstr_len + 7) & !7;
        let pad = usize::try_from(sh_off - (shstr_off + shstr_len)).unwrap();

        let mut out = Vec::with_capacity(usize::try_from(sh_off).unwrap() + 192);
        out.extend_from_slice(&[0x7F, b'E', b'L', b'F', 2, 1, 1, 0]);
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&183_u16.to_le_bytes()); // EM_AARCH64
        out.extend_from_slice(&1_u32.to_le_bytes());
        out.extend_from_slice(&0_u64.to_le_bytes());
        out.extend_from_slice(&0_u64.to_le_bytes());
        out.extend_from_slice(&sh_off.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&64_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&64_u16.to_le_bytes());
        out.extend_from_slice(&3_u16.to_le_bytes());
        out.extend_from_slice(&2_u16.to_le_bytes());
        out.extend_from_slice(code);
        out.extend_from_slice(shstrtab);
        out.resize(out.len() + pad, 0);
        out.resize(out.len() + 64, 0);
        push_shdr(&mut out, 1, 1, 0x6, code_off, code_len, 4);
        push_shdr(&mut out, 7, 3, 0, shstr_off, shstr_len, 1);
        out
    }

    struct TempFileGuard(PathBuf);

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            drop(std::fs::remove_file(&self.0));
        }
    }

    fn disassemble_a64(code: &[u8]) -> Option<Vec<String>> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        assert!(!code.is_empty() && code.len().is_multiple_of(4));
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("boa_regex_a64_{}_{id}.o", std::process::id()));
        let _guard = TempFileGuard(path.clone());
        std::fs::write(&path, wrap_elf64_aarch64(code)).unwrap();

        let output = match Command::new("llvm-objdump")
            .args(["-d", "--no-show-raw-insn"])
            .arg(&path)
            .output()
        {
            Ok(out) => out,
            Err(err) if err.kind() == ErrorKind::NotFound => return None,
            Err(err) => panic!("failed to invoke llvm-objdump: {err}"),
        };
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut in_text = false;
        let mut insns = Vec::new();
        for line in stdout.lines() {
            if line.contains("<.text>:") {
                in_text = true;
                continue;
            }
            if !in_text {
                continue;
            }
            let Some((addr, rest)) = line.split_once(':') else {
                continue;
            };
            if addr.trim().is_empty() || !addr.trim().bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            assert!(
                !rest.contains("<unknown>") && !rest.contains(".word") && !rest.contains("udf"),
                "invalid AArch64 regex instruction: {line}"
            );
            let text = rest.split("//").next().unwrap_or(rest);
            let text = text.split('<').next().unwrap_or(text);
            let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !normalized.is_empty() {
                insns.push(normalized);
            }
        }
        assert_eq!(insns.len(), code.len() / 4);
        Some(insns)
    }

    #[test]
    fn a64_regex_jit_offline_disassembly_and_frame_verification() {
        const TOKEN_PATTERN: &str = r#"//[^\n]*|\s+|[A-Za-z_$][\w$]*|\d+|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|===|!==|=>|&&|\|\||[+\-*/%<>=!?:;,.(){}\[\]]"#;
        let cases: &[(&str, Flags)] = &[
            (TOKEN_PATTERN, Flags::STICKY),
            (r"(\w+)@(\w+)\.com", Flags::GLOBAL),
            (r"\d{4}-\d\d-\d+", Flags::GLOBAL),
            (r"(?:(a)?)*b", Flags::empty()),
            (r"\bfoo\B|\bbar\b", Flags::IGNORE_CASE),
            (r"^line.*end$", Flags::MULTILINE),
            (r"[\u0100-\u0200\u2028]+", Flags::empty()),
            (r"===|==|=|//|/|abc|a|", Flags::empty()),
        ];

        UnwindSpec::for_aarch64_fixed_prologue(A64_REGEX_FRAME_BYTES)
            .validate()
            .expect("AArch64 regex prologue UnwindSpec is valid");

        for &(pat, flags) in cases {
            let re = CompiledRegex::compile(pat, flags).unwrap();
            assert!(re.can_jit(), "/{pat}/ must be JIT-eligible");
            let prog = re.program();
            let has_tbl = has_top_dispatch(prog);

            for width in [ElemWidth::Latin1, ElemWidth::Utf16] {
                let bytes = emit_bytes(prog, width).unwrap_or_else(|e| {
                    panic!("AArch64 emit failed for /{pat}/ ({width:?}): {e:?}")
                });
                assert!(bytes.len().is_multiple_of(4));

                let code_slice = if has_tbl {
                    let tbl_start = bytes.len() - 128 * 4;
                    let tbl_bytes = &bytes[tbl_start..];
                    for chunk in tbl_bytes.chunks_exact(4) {
                        let rel = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                        let target = i64::try_from(tbl_start).unwrap() + i64::from(rel);
                        let target_usize = usize::try_from(target).unwrap_or(usize::MAX);
                        assert!(
                            target_usize < tbl_start && target_usize.is_multiple_of(4),
                            "invalid AArch64 dispatch table offset {rel} for /{pat}/"
                        );
                    }
                    &bytes[..tbl_start]
                } else {
                    bytes.as_slice()
                };

                if let Some(insns) = disassemble_a64(code_slice) {
                    assert_eq!(insns[0], "stp x29, x30, [sp, #-0x10]!");
                    assert_eq!(insns[1], "mov x29, sp");
                    assert_eq!(insns[2], "sub sp, sp, #0x40");
                    assert!(
                        insns.iter().any(|i| i == "add sp, sp, #0x40"),
                        "missing frame teardown for /{pat}/"
                    );
                    assert!(
                        insns.iter().any(|i| i == "ldp x29, x30, [sp], #0x10"),
                        "missing fp/lr restore for /{pat}/"
                    );
                    assert_eq!(insns.last().map(String::as_str), Some("ret"));
                    if has_tbl {
                        assert!(
                            insns.iter().any(|i| i == "ldrsw x10, [x9, x0, lsl #2]"),
                            "missing top-dispatch table load for /{pat}/"
                        );
                        assert!(
                            insns.iter().any(|i| i == "br x9"),
                            "missing top-dispatch indirect branch for /{pat}/"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn sse2_small_ascii_start_bitmap_parity() {
    let live = Rc::new(LiveCode::unlimited());
    let patterns = [
        // 3-byte start set: `{ '*', '`', '[' }` (Markdown inline parser)
        (
            r"\*\*([^*]+)\*\*|\*([^*]+)\*|`([^`]+)`|\[\[([^\]|]+)(?:\|([^\]]+))?\]\]|\[([^\]]+)\]\(([^)]+)\)",
            Flags::empty(),
            " *orphan [bad [[Note-1|Alias]] **bold** `code()` [link](https://x.io) tail",
        ),
        // 2-byte start set: `{ 'a', 'b' }`
        (r"alpha|beta", Flags::empty(), "a0 b1 alpha and beta end"),
        // 2-byte ignore-case start set: `{ 'H', 'h' }`
        (r"hello", Flags::IGNORE_CASE, "hx H0 HeLLo world"),
        // 1-byte start set via single-char class `[#]`
        (r"[#]\w+", Flags::empty(), "plain # #tag42 tail"),
    ];
    for (pat, flags, body) in patterns {
        let re = CompiledRegex::compile(pat, flags).unwrap();
        let jit = re
            .compile_jit(&live)
            .unwrap_or_else(|| panic!("expected JIT for /{pat}/"));
        for pad in 0..48 {
            let mut text = "p".repeat(pad);
            text.push_str(body);
            let u16_buf: Vec<u16> = text.encode_utf16().collect();
            let mut pos = 0usize;
            loop {
                let vm_m = re.find_latin1(text.as_bytes(), pos);
                let jit_l1 = jit.find_latin1(text.as_bytes(), pos);
                let jit_u16 = jit.find_utf16(&u16_buf, pos);
                assert_eq!(jit_l1, vm_m, "l1 mismatch pat={pat} pad={pad} pos={pos}");
                assert_eq!(jit_u16, vm_m, "u16 mismatch pat={pat} pad={pad} pos={pos}");
                match vm_m {
                    Some(m) if m.range.1 > pos => pos = m.range.1,
                    _ => break,
                }
            }
        }
        // Also verify no-match over long plain prose across alignments.
        for len in 0..48 {
            let plain = "plain text ".repeat(1 + len / 10);
            let bytes = &plain.as_bytes()[..len.min(plain.len())];
            assert_eq!(
                jit.find_latin1(bytes, 0),
                None,
                "no-match pat={pat} len={len}"
            );
        }
    }
}
