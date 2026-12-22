//! Unit and Node v22.21.1 frozen differential tests for `boa_regex`.

use std::fmt::Write as _;

use crate::{CompiledRegex, Flags, Inst, Prefilter, RegexError};

fn to_utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn slice_str(s: &str, range: (usize, usize)) -> String {
    let units = to_utf16(s);
    String::from_utf16_lossy(&units[range.0..range.1])
}

#[test]
fn flags_parsing_and_error_display() {
    let all = Flags::parse("gimsuyd").unwrap();
    assert!(all.contains(Flags::GLOBAL | Flags::IGNORE_CASE | Flags::MULTILINE));
    assert!(all.contains(Flags::DOT_ALL | Flags::UNICODE | Flags::STICKY | Flags::INDICES));

    let dup = Flags::parse("gg").unwrap_err();
    assert!(matches!(dup, RegexError::Syntax { pos: 1, .. }));
    assert!(dup.to_string().contains("duplicate"));

    let bad = Flags::parse("gz").unwrap_err();
    assert!(matches!(bad, RegexError::Syntax { pos: 1, .. }));
    assert!(RegexError::TooComplex.to_string().contains("complex"));
    assert!(
        RegexError::StepLimitExceeded
            .to_string()
            .contains("step limit")
    );
}

#[test]
fn leftmost_alternation_and_nested_capture_reset_match_node_v22() {
    // Expected outputs frozen against Node v22.21.1.
    let re = CompiledRegex::compile("a|ab", Flags::empty()).unwrap();
    let m = re.find_str("ab", 0).unwrap();
    assert_eq!(m.range, (0, 1));

    let re = CompiledRegex::compile("((a)|(ab))((c)|(bc))", Flags::empty()).unwrap();
    let m = re.find_str("abc", 0).unwrap();
    assert_eq!(m.range, (0, 3));
    assert_eq!(m.group(1), Some((0, 1)));
    assert_eq!(m.group(2), Some((0, 1)));
    assert_eq!(m.group(3), None);
    assert_eq!(m.group(4), Some((1, 3)));
    assert_eq!(m.group(5), None);
    assert_eq!(m.group(6), Some((1, 3)));

    let re = CompiledRegex::compile("(z)((a+)?(b+)?(c))*", Flags::empty()).unwrap();
    let m = re.find_str("zaacbbbcac", 0).unwrap();
    assert_eq!(m.range, (0, 10));
    assert_eq!(
        m.group(1).map(|r| slice_str("zaacbbbcac", r)),
        Some("z".into())
    );
    assert_eq!(
        m.group(2).map(|r| slice_str("zaacbbbcac", r)),
        Some("ac".into())
    );
    assert_eq!(
        m.group(3).map(|r| slice_str("zaacbbbcac", r)),
        Some("a".into())
    );
    assert_eq!(m.group(4), None);
    assert_eq!(
        m.group(5).map(|r| slice_str("zaacbbbcac", r)),
        Some("c".into())
    );
}

#[test]
fn greedy_lazy_and_zero_width_repetition_match_node_v22() {
    // Expected outputs frozen against Node v22.21.1.
    let greedy = CompiledRegex::compile("a+", Flags::empty()).unwrap();
    assert_eq!(greedy.find_str("aaaa", 0).unwrap().range, (0, 4));

    let lazy = CompiledRegex::compile("a+?", Flags::empty()).unwrap();
    assert_eq!(lazy.find_str("aaaa", 0).unwrap().range, (0, 1));

    let lazy_ctx = CompiledRegex::compile("<.*?>", Flags::empty()).unwrap();
    assert_eq!(lazy_ctx.find_str("<a><b>", 0).unwrap().range, (0, 3));

    let bounded = CompiledRegex::compile("a{2,4}?", Flags::empty()).unwrap();
    assert_eq!(bounded.find_str("aaaaa", 0).unwrap().range, (0, 2));

    let zero_rep = CompiledRegex::compile("a{0}b", Flags::empty()).unwrap();
    assert_eq!(zero_rep.find_str("b", 0).unwrap().range, (0, 1));

    let re1 = CompiledRegex::compile("(?:a*)*", Flags::empty()).unwrap();
    assert_eq!(re1.find_str("aa", 0).unwrap().range, (0, 2));

    let re2 = CompiledRegex::compile("(?:)+", Flags::empty()).unwrap();
    assert_eq!(re2.find_str("abc", 0).unwrap().range, (0, 0));

    let re3 = CompiledRegex::compile("(a*)*a", Flags::empty()).unwrap();
    assert_eq!(re3.find_str("aa", 0).unwrap().range, (0, 2));
}

#[test]
fn backreferences_and_named_captures_match_node_v22() {
    // Expected outputs frozen against Node v22.21.1.
    let re = CompiledRegex::compile(r"(a*)b\1+", Flags::empty()).unwrap();
    let m = re.find_str("baaaac", 0).unwrap();
    assert_eq!(m.range, (0, 1));
    assert_eq!(m.group(1), Some((0, 0)));

    let uncap = CompiledRegex::compile(r"(a)?\1", Flags::empty()).unwrap();
    let m = uncap.find_str("b", 0).unwrap();
    assert_eq!(m.range, (0, 0));
    assert_eq!(m.group(1), None);

    let reset = CompiledRegex::compile(r"(\1a)*", Flags::empty()).unwrap();
    let m = reset.find_str("aaa", 0).unwrap();
    assert_eq!(m.range, (0, 3));
    assert_eq!(m.group(1), Some((2, 3)));

    let named = CompiledRegex::compile(r"(?<first>\w+)-\1", Flags::empty()).unwrap();
    let m = named.find_str("foo-foo", 0).unwrap();
    assert_eq!(m.range, (0, 7));
    assert_eq!(m.named_group(&named, "first"), Some((0, 3)));

    let named_k = CompiledRegex::compile(r"(?<word>\w+)=\k<word>", Flags::IGNORE_CASE).unwrap();
    let m = named_k.find_str("Abc=aBC", 0).unwrap();
    assert_eq!(m.range, (0, 7));
    assert_eq!(m.named_group(&named_k, "word"), Some((0, 3)));
}

#[test]
fn lookahead_and_lookbehind_match_node_v22() {
    // Expected outputs frozen against Node v22.21.1.
    let ahead_pos = CompiledRegex::compile(r"foo(?=bar)", Flags::empty()).unwrap();
    assert_eq!(
        ahead_pos.find_str("foobaz foobar", 0).unwrap().range,
        (7, 10)
    );

    let ahead_neg = CompiledRegex::compile(r"foo(?!bar)", Flags::empty()).unwrap();
    assert_eq!(
        ahead_neg.find_str("foobar foobaz", 0).unwrap().range,
        (7, 10)
    );

    let ahead_neg_cap = CompiledRegex::compile(r"(?!(a))b", Flags::empty()).unwrap();
    let m = ahead_neg_cap.find_str("b", 0).unwrap();
    assert_eq!(m.range, (0, 1));
    assert_eq!(m.group(1), None);

    let behind_pos = CompiledRegex::compile(r"(?<=ab)c", Flags::empty()).unwrap();
    assert_eq!(behind_pos.find_str("abc", 0).unwrap().range, (2, 3));

    let behind_neg = CompiledRegex::compile(r"(?<!ab)c", Flags::empty()).unwrap();
    assert_eq!(behind_neg.find_str("abcxbc", 0).unwrap().range, (5, 6));

    let lb_backref = CompiledRegex::compile(r"(?<=(\w+))\1", Flags::empty()).unwrap();
    let m = lb_backref.find_str("foofoo", 0).unwrap();
    assert_eq!(m.range, (3, 6));
    assert_eq!(m.group(1), Some((0, 3)));

    let lb_alt = CompiledRegex::compile(r"(?<=(a|ab))c", Flags::empty()).unwrap();
    let m = lb_alt.find_str("abc", 0).unwrap();
    assert_eq!(m.range, (2, 3));
    assert_eq!(m.group(1), Some((0, 2)));

    let lb_rep = CompiledRegex::compile(r"(?<=a+)b", Flags::empty()).unwrap();
    assert_eq!(lb_rep.find_str("aaab", 0).unwrap().range, (3, 4));
}

#[test]
fn flags_anchors_escapes_and_classes() {
    let ml = CompiledRegex::compile(r"^foo$", Flags::MULTILINE).unwrap();
    assert_eq!(ml.find_str("bar\nfoo\nbaz", 0).unwrap().range, (4, 7));

    let no_dotall = CompiledRegex::compile("a.b", Flags::empty()).unwrap();
    assert!(no_dotall.find_str("a\nb", 0).is_none());
    let dotall = CompiledRegex::compile("a.b", Flags::DOT_ALL).unwrap();
    assert_eq!(dotall.find_str("a\nb", 0).unwrap().range, (0, 3));

    let wb = CompiledRegex::compile(r"\bcat\b", Flags::empty()).unwrap();
    assert_eq!(wb.find_str("scatter cat!", 0).unwrap().range, (8, 11));
    let nwb = CompiledRegex::compile(r"\Bcat\B", Flags::empty()).unwrap();
    assert_eq!(nwb.find_str("cat scatter", 0).unwrap().range, (5, 8));

    let sticky = CompiledRegex::compile("abc", Flags::STICKY).unwrap();
    assert!(sticky.find_str("xxabc", 0).is_none());
    assert_eq!(sticky.find_str("xxabc", 2).unwrap().range, (2, 5));

    let esc = CompiledRegex::compile(r"\x41\u0042\cA\n\r\t\f\v\0", Flags::empty()).unwrap();
    assert!(esc.is_match_latin1(b"AB\x01\n\r\t\x0C\x0B\0", 0));

    let cls = CompiledRegex::compile(r"[\b\-a-c\d]+", Flags::empty()).unwrap();
    assert_eq!(cls.find_latin1(b"\x08-a9z", 0).unwrap().range, (0, 4));

    let empty_cls = CompiledRegex::compile("[]", Flags::empty()).unwrap();
    assert!(empty_cls.find_str("abc", 0).is_none());
    let any_cls = CompiledRegex::compile("[^]", Flags::empty()).unwrap();
    assert_eq!(any_cls.find_str("\n", 0).unwrap().range, (0, 1));

    let ic = CompiledRegex::compile("héllo", Flags::IGNORE_CASE).unwrap();
    assert!(ic.find_str("HÉLLO", 0).is_some());

    let find_all_empty = CompiledRegex::compile("a*", Flags::GLOBAL).unwrap();
    let all = find_all_empty.find_all_latin1(b"aba");
    assert_eq!(
        all.iter().map(|m| m.range).collect::<Vec<_>>(),
        vec![(0, 1), (1, 1), (2, 3), (3, 3)]
    );
}

#[test]
fn optimizer_emits_prefilters_literal_runs_and_greedy_loops() {
    let anchored = CompiledRegex::compile("^hello", Flags::empty()).unwrap();
    assert_eq!(anchored.prefilter(), &Prefilter::StartAnchor);
    assert!(
        anchored
            .instructions()
            .iter()
            .any(|i| matches!(i, Inst::MatchLiteral { len: 5, .. }))
    );

    let ml = CompiledRegex::compile("^hello", Flags::MULTILINE).unwrap();
    assert_ne!(ml.prefilter(), &Prefilter::StartAnchor);

    let lit = CompiledRegex::compile(r"hello\d+", Flags::empty()).unwrap();
    assert_eq!(
        lit.prefilter(),
        &Prefilter::LiteralPrefix(to_utf16("hello"))
    );
    assert!(lit.instructions().iter().any(|i| matches!(
        i,
        Inst::RepeatClassGreedy {
            min: 1,
            max: None,
            ..
        }
    )));

    let inner_email = CompiledRegex::compile(r"(\w+)@(\w+)\.com", Flags::empty()).unwrap();
    assert!(matches!(
        inner_email.prefilter(),
        Prefilter::InnerByteAfterClass {
            byte: b'@',
            min_len: 1,
            max_len: None,
            ..
        }
    ));

    let inner_date = CompiledRegex::compile(r"\d{4}-\d\d-\d+", Flags::empty()).unwrap();
    assert!(matches!(
        inner_date.prefilter(),
        Prefilter::InnerByteAfterClass {
            byte: b'-',
            min_len: 4,
            max_len: Some(4),
            ..
        }
    ));

    let bmp = CompiledRegex::compile(r"[a-z]+", Flags::empty()).unwrap();
    assert!(matches!(bmp.prefilter(), Prefilter::AsciiStartBitmap(_)));

    let alt_bmp = CompiledRegex::compile("foo|bar", Flags::empty()).unwrap();
    assert!(matches!(
        alt_bmp.prefilter(),
        Prefilter::AsciiStartBitmap(_)
    ));
    assert_eq!(alt_bmp.find_str("zzzbar", 0).unwrap().range, (3, 6));

    let r_char = CompiledRegex::compile("a+", Flags::empty()).unwrap();
    assert!(r_char.instructions().iter().any(|i| matches!(
        i,
        Inst::RepeatCharGreedy {
            min: 1,
            max: None,
            ..
        }
    )));

    let r_any = CompiledRegex::compile(".*x", Flags::empty()).unwrap();
    assert!(r_any.instructions().iter().any(|i| matches!(
        i,
        Inst::RepeatAnyGreedy {
            min: 0,
            max: None,
            ..
        }
    )));
    assert_eq!(r_any.find_str("abcxdefx", 0).unwrap().range, (0, 8));
}

#[test]
fn latin1_utf16_parity_and_unicode_surrogates() {
    let cases = [
        (r"(\w+)@(\w+)\.com", "prefix foo_1@bar2.com suffix"),
        (r"\d{4}-\d\d-\d+", "date: 2024-01-19 ok"),
        (r"(?:ab|cd)+", "zzabcdabqq"),
        (r"(?<=foo)\d+", "foo123"),
        (
            r"\*\*([^*]+)\*\*|\*([^*]+)\*|`([^`]+)`|\[\[([^\]|]+)(?:\|([^\]]+))?\]\]|\[([^\]]+)\]\(([^)]+)\)",
            "Plain prose longer than thirty-two bytes before **bold**, *em*, `code()`, and [lnk](https://x.io) tail",
        ),
        (
            r"alpha|beta",
            "0123456789012345678901234567890123456789beta_tail",
        ),
        (r"foo", "0123456789012345678901234567890123456789FOO_tail"),
    ];
    for (pat, text) in cases {
        let re = CompiledRegex::compile(pat, Flags::empty()).unwrap();
        let m_l1 = re.find_latin1(text.as_bytes(), 0);
        let m_u16 = re.find_utf16(&to_utf16(text), 0);
        let m_str = re.find_str(text, 0);
        assert_eq!(m_l1, m_u16, "pattern {pat}");
        assert_eq!(m_l1, m_str, "pattern {pat}");
    }
    // Exercise 1-, 2-, and 3-byte SSE2 `AsciiStartBitmap` prefilter paths across all alignments
    // (0..40 bytes before hit), including false-positive start bytes that backtrack and resume.
    let md_re = CompiledRegex::compile(
        r"\*\*([^*]+)\*\*|\*([^*]+)\*|`([^`]+)`|\[\[([^\]|]+)(?:\|([^\]]+))?\]\]|\[([^\]]+)\]\(([^)]+)\)",
        Flags::empty(),
    )
    .unwrap();
    for pad in 0..40 {
        let mut s = "x".repeat(pad);
        s.push_str(" *orphan [bad `ok` end");
        let m_l1 = md_re.find_latin1(s.as_bytes(), 0);
        let m_u16 = md_re.find_utf16(&to_utf16(&s), 0);
        assert_eq!(m_l1, m_u16, "md pad={pad}");
        assert_eq!(m_l1.unwrap().range, (pad + 14, pad + 18));
    }
    let ic_re = CompiledRegex::compile("hello", Flags::IGNORE_CASE).unwrap();
    for pad in 0..40 {
        let mut s = "z".repeat(pad);
        s.push_str("hX HeLLo!");
        assert_eq!(
            ic_re.find_latin1(s.as_bytes(), 0),
            ic_re.find_utf16(&to_utf16(&s), 0),
            "ic pad={pad}"
        );
    }

    let cjk = CompiledRegex::compile(r"[\u4e00-\u9fff]+", Flags::empty()).unwrap();
    let sample = "abc你好世界123";
    let m = cjk.find_str(sample, 0).unwrap();
    assert_eq!(m.range, (3, 7));
    assert_eq!(slice_str(sample, m.range), "你好世界");

    let emoji_u = CompiledRegex::compile(r"^\u{1F600}.$", Flags::UNICODE).unwrap();
    assert_eq!(emoji_u.find_str("😀🎉", 0).unwrap().range, (0, 4));

    let dot_non_u = CompiledRegex::compile("^.$", Flags::empty()).unwrap();
    assert!(dot_non_u.find_str("😀", 0).is_none());
    let dot_u = CompiledRegex::compile("^.$", Flags::UNICODE).unwrap();
    assert_eq!(dot_u.find_str("😀", 0).unwrap().range, (0, 2));
}

#[test]
fn unicode_mode_failure_and_empty_advance_skip_surrogate_pairs() {
    // Low surrogate pattern must not match inside a valid surrogate pair under `u`,
    // whether prefiltered (`LiteralPrefix`) or unprefiltered (`CharClass`).
    let pair = [0xD834u16, 0xDF06];
    let lit_low = CompiledRegex::compile(r"\uDF06", Flags::UNICODE).unwrap();
    assert_eq!(lit_low.find_utf16(&pair, 0), None);
    assert_eq!(lit_low.find_utf16(&[0xDF06], 0).unwrap().range, (0, 1));

    let cls_low = CompiledRegex::compile(r"[\uDC00-\uDFFF]", Flags::UNICODE).unwrap();
    assert_eq!(cls_low.find_utf16(&pair, 0), None);
    assert_eq!(
        cls_low
            .find_utf16(&[0xD834, 0xDF06, 0xDF06], 0)
            .unwrap()
            .range,
        (2, 3)
    );

    // Non-Unicode mode matches individual UTF-16 code units including trailing surrogates.
    let non_u_low = CompiledRegex::compile(r"[\uDC00-\uDFFF]", Flags::empty()).unwrap();
    assert_eq!(non_u_low.find_utf16(&pair, 0).unwrap().range, (1, 2));

    // Empty matches in Unicode mode step over the full surrogate pair.
    let empty_u = CompiledRegex::compile("(?:)", Flags::GLOBAL | Flags::UNICODE).unwrap();
    let ranges: Vec<_> = empty_u
        .find_all_utf16(&to_utf16("a😀b"))
        .into_iter()
        .map(|m| m.range)
        .collect();
    assert_eq!(ranges, vec![(0, 0), (1, 1), (3, 3), (4, 4)]);
}

#[test]
fn bench_js_token_pattern_matches_node_v22_golden() {
    // Frozen output from Node v22.21.1 running scripts/js-bench/bench.js TOKEN_PATTERN.
    const TOKEN_PATTERN: &str = r#"//[^\n]*|\s+|[A-Za-z_$][\w$]*|\d+|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|===|!==|=>|&&|\|\||[+\-*/%<>=!?:;,.(){}\[\]]"#;
    let re = CompiledRegex::compile(TOKEN_PATTERN, Flags::STICKY).unwrap();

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
    let mut tokens_l1 = Vec::new();
    let mut tokens_u16 = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let m1 = re.find_latin1(bytes, pos);
        let m2 = re.find_utf16(&utf16, pos);
        assert_eq!(m1, m2);
        if let Some(m) = m1 {
            tokens_l1.push(m.range);
            tokens_u16.push(m.range);
            pos = m.range.1;
        } else {
            pos += 1;
        }
    }
    assert_eq!(tokens_l1.len(), 294);
    assert_eq!(
        &tokens_l1[..12],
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
        &tokens_u16[tokens_u16.len() - 8..],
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
}

#[test]
fn bench_js_regex_patterns_match_node_v22_golden() {
    // Frozen output from Node v22.21.1 running scripts/js-bench/bench.js regex benchmark patterns.
    let mut text = String::new();
    for i in 0..20usize {
        let _ = writeln!(text, "foo{i} bar@example.com baz 2024-01-{}", (i % 28) + 1);
    }
    assert_eq!(text.len(), 721);

    let email_re = CompiledRegex::compile(r"(\w+)@(\w+)\.com", Flags::GLOBAL).unwrap();
    let emails = email_re.find_all_latin1(text.as_bytes());
    assert_eq!(emails.len(), 20);
    assert_eq!(emails[0].range, (5, 20));
    assert_eq!(emails[0].group(1).map(|r| &text[r.0..r.1]), Some("bar"));
    assert_eq!(emails[0].group(2).map(|r| &text[r.0..r.1]), Some("example"));
    assert_eq!(emails[19].range, (690, 705));

    let date_re = CompiledRegex::compile(r"\d{4}-\d\d-\d+", Flags::GLOBAL).unwrap();
    let dates = date_re.find_all_latin1(text.as_bytes());
    assert_eq!(dates.len(), 20);
    assert_eq!(dates[0].range, (25, 34));
    assert_eq!(&text[dates[0].range.0..dates[0].range.1], "2024-01-1");
    assert_eq!(dates[19].range, (710, 720));
    assert_eq!(&text[dates[19].range.0..dates[19].range.1], "2024-01-20");

    let replaced_len =
        text.len() - dates.iter().map(|m| m.range.1 - m.range.0).sum::<usize>() + dates.len();
    assert_eq!(replaced_len, 550);
}

#[test]
fn syntax_errors_unsupported_and_step_limit_protection() {
    let invalid = [
        "[a",
        "(abc",
        "abc)",
        "*a",
        "+a",
        "?a",
        "a{3,2}",
        "[z-a]",
        "(?<>a)",
        "(?<a>x)(?<a>y)",
        r"a\",
        "(?x)a",
        "^+",
        r"(?<=a)+",
    ];
    for pat in invalid {
        assert!(
            matches!(
                CompiledRegex::compile(pat, Flags::empty()),
                Err(RegexError::Syntax { .. })
            ),
            "expected syntax error for {pat:?}"
        );
    }

    assert_eq!(
        CompiledRegex::compile(r"\p{Letter}", Flags::UNICODE).unwrap_err(),
        RegexError::Unsupported("unicode property escapes")
    );
    assert_eq!(
        CompiledRegex::compile(r"[\P{ASCII}]", Flags::UNICODE).unwrap_err(),
        RegexError::Unsupported("unicode property escapes")
    );

    let deep = format!("{}a{}", "(".repeat(200), ")".repeat(200));
    assert_eq!(
        CompiledRegex::compile(&deep, Flags::empty()).unwrap_err(),
        RegexError::TooComplex
    );

    let evil = CompiledRegex::compile("(a+)+b", Flags::empty()).unwrap();
    let input = format!("{}c", "a".repeat(30));
    assert_eq!(
        evil.find_latin1_with_limit(input.as_bytes(), 0, 10_000)
            .unwrap_err(),
        RegexError::StepLimitExceeded
    );
}
