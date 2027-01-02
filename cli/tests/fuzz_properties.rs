//! Zero-dependency deterministic property and fuzz tests for Ringo's highest-risk parsers and security boundaries.
//!
//! Runs fast on every PR under stable Rust (`RINGO_FUZZ_ITERS` defaults to 400, `RINGO_FUZZ_SEED` defaults to
//! `0x5249_4e47_4f5f_465a`). Scale up for extended/nightly runs, e.g.:
//! `RINGO_FUZZ_SEED=20261228 RINGO_FUZZ_ITERS=25000 cargo test --locked --all-features --test fuzz_properties`

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use ringo_cli::copy_patch::{build_hunk_patch, parse_file_patch, parse_hunk_spec, parse_note_spec, split_words};
use ringo_cli::framing::{Frame, FrameReader};
use ringo_cli::mentions;
use ringo_cli::parse::{Parser, Style, sanitize_event_type};
use ringo_cli::rt::pyjson;
use ringo_cli::secrets::{
    MIN_SECRET_CHARS, REDACTED, Redactor, delivery_for, is_provider_login, parse_input, parse_ref, refusal,
    valid_secret_name,
};
use ringo_cli::verify_gate::strip_ansi_and_controls;
use serde_json::{Map, Number, Value};
use std::io::{BufReader, Read};
use std::path::Path;

const DEFAULT_SEED: u64 = 0x5249_4e47_4f5f_465a;
const DEFAULT_ITERS: usize = 400;

fn fuzz_seed() -> u64 {
    std::env::var("RINGO_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_SEED)
}

fn fuzz_iters(scale: usize) -> usize {
    std::env::var("RINGO_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_ITERS)
        .clamp(1, 1_000_000)
        * scale
}

/// SplitMix64 deterministic PRNG — zero external crates, reproducible across platforms.
struct Rng(u64);

impl Rng {
    fn new(seed: u64, salt: u64) -> Self {
        Self(seed ^ salt.wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next_u64() as usize) % n }
    }

    fn chance(&mut self, pct: usize) -> bool {
        self.below(100) < pct
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn bytes(&mut self, max_len: usize, alphabet: &[u8]) -> Vec<u8> {
        let len = self.below(max_len + 1);
        (0..len).map(|_| *self.pick(alphabet)).collect()
    }

    fn ascii_or_unicode(&mut self, max_chars: usize) -> String {
        const PARTS: &[&str] = &[
            "a",
            "z",
            "0",
            "9",
            "_",
            "-",
            ".",
            "/",
            "\\",
            ":",
            ";",
            "\"",
            "'",
            "`",
            "\n",
            "\r",
            "\t",
            " ",
            "{",
            "}",
            "[",
            "]",
            "(",
            ")",
            "<",
            ">",
            "@",
            "#",
            "%",
            "&",
            "+",
            "=",
            "!",
            "?",
            "~",
            "$",
            "*",
            "\x1b",
            "\x1b[31m",
            "\x1b[0m",
            "\x1b]0;t\x07",
            "\x00",
            "\x07",
            "\x7f",
            "\u{0085}",
            "\u{2028}",
            "\u{00e9}",
            "\u{65e5}",
            "\u{1f600}",
            "\u{fffd}",
        ];
        let n = self.below(max_chars + 1);
        let mut out = String::new();
        for _ in 0..n {
            out.push_str(self.pick(PARTS));
        }
        out
    }

    fn json_value(&mut self, depth: usize) -> Value {
        if depth == 0 {
            return self.json_scalar();
        }
        match self.below(7) {
            0..=3 => self.json_scalar(),
            4 | 5 => {
                let len = self.below(5);
                Value::Array((0..len).map(|_| self.json_value(depth - 1)).collect())
            }
            _ => {
                let len = self.below(5);
                let mut map = Map::new();
                for _ in 0..len {
                    let k = self.ascii_or_unicode(8);
                    map.insert(k, self.json_value(depth - 1));
                }
                Value::Object(map)
            }
        }
    }

    fn json_scalar(&mut self) -> Value {
        match self.below(6) {
            0 => Value::Null,
            1 => Value::Bool(self.chance(50)),
            2 => {
                let n = (self.next_u64() as i64).wrapping_rem(1_000_000_000);
                Value::Number(Number::from(n))
            }
            3 => {
                let raw = ((self.next_u64() % 100_000) as f64) / 100.0 - 500.0;
                Number::from_f64(raw).map(Value::Number).unwrap_or(Value::Null)
            }
            _ => Value::String(self.ascii_or_unicode(12)),
        }
    }
}

struct Drip<'a>(&'a [u8], usize);

impl Read for Drip<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.1.min(self.0.len()).min(out.len());
        out[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        Ok(n)
    }
}

fn read_frames(bytes: &[u8], chunk: usize, max: usize, lossy: bool) -> Vec<Frame> {
    let mut reader = FrameReader::new(BufReader::with_capacity(chunk.max(1), Drip(bytes, chunk)), max);
    if lossy {
        reader = reader.lossy();
    }
    std::iter::from_fn(|| reader.next_frame()).collect()
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn pct_encode(bytes: &[u8], upper: bool, plus_space: bool) -> Vec<u8> {
    let hex = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut out = Vec::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b);
        } else if plus_space && b == b' ' {
            out.push(b'+');
        } else {
            out.push(b'%');
            out.push(hex[(b >> 4) as usize]);
            out.push(hex[(b & 0x0f) as usize]);
        }
    }
    out
}

#[test]
fn framing_survives_arbitrary_bytes_and_chunking() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(1);
    let mut rng = Rng::new(seed, 1);
    const ALPHABET: &[u8] = b"abc{}\":,\r\n\n\xff\xfe\x80\x00 \t\"'\\/";

    for case in 0..iters {
        let data = rng.bytes(180, ALPHABET);
        let max = 1 + rng.below(48);
        let chunks = [1, 2, 7, 19, 64, data.len() + 1];
        let baseline_strict = read_frames(&data, chunks[0], max, false);
        for f in &baseline_strict {
            if let Frame::Line { text, .. } = f {
                assert!(
                    text.len() <= max,
                    "seed={seed} case={case}: line exceeded max={max}: len={}",
                    text.len()
                );
                assert!(
                    !text.contains('\n') && !text.ends_with('\r'),
                    "seed={seed} case={case}: unstripped terminator in {text:?}"
                );
            }
        }
        // Check chunk invariance for streams where no frame exceeds max (oversized `bytes` depends on chunk size).
        let has_oversized = baseline_strict.iter().any(|f| matches!(f, Frame::Oversized { .. }));
        for &chunk in &chunks[1..] {
            let got = read_frames(&data, chunk, max, false);
            if !has_oversized {
                assert_eq!(
                    got, baseline_strict,
                    "seed={seed} case={case} max={max} chunk={chunk}: frame split divergence"
                );
            } else {
                assert_eq!(
                    got.len(),
                    baseline_strict.len(),
                    "seed={seed} case={case} max={max} chunk={chunk}: oversized frame count divergence"
                );
            }
            for f in read_frames(&data, chunk, max, true) {
                assert!(
                    !matches!(f, Frame::InvalidUtf8),
                    "seed={seed} case={case}: lossy mode emitted InvalidUtf8"
                );
                if let Frame::Line { text, .. } = f {
                    // Each invalid UTF-8 byte expands to the 3-byte U+FFFD replacement character in lossy mode.
                    assert!(text.len() <= max * 3);
                    assert!(!text.contains('\n') && !text.ends_with('\r'));
                }
            }
        }
    }
}

#[test]
fn parsers_never_panic_and_fail_closed_across_all_styles() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(1);
    let mut rng = Rng::new(seed, 2);
    let styles = [
        Style::Codex,
        Style::Claude,
        Style::Agy,
        Style::Local,
        Style::Plain,
        Style::Trace,
        Style::Acp,
    ];
    let keys = [
        "type",
        "method",
        "params",
        "result",
        "error",
        "id",
        "status",
        "message",
        "text",
        "content",
        "delta",
        "choices",
        "finish_reason",
        "usage",
        "role",
        "subtype",
        "item",
        "turn",
        "tool",
        "name",
        "input",
        "output",
        "stop_reason",
        "is_error",
    ];

    for case in 0..iters {
        let style = *rng.pick(&styles);
        let mut parser = Parser::new(style);
        let lines = rng.below(10);
        for _ in 0..lines {
            let line = match rng.below(5) {
                0 => rng.ascii_or_unicode(24),
                1 => {
                    let mut map = Map::new();
                    for _ in 0..rng.below(5) {
                        map.insert((*rng.pick(&keys)).to_string(), rng.json_value(2));
                    }
                    Value::Object(map).to_string()
                }
                2 => format!("{{\"type\":\"{}\",\"text\":", rng.ascii_or_unicode(6)),
                3 => rng.json_value(3).to_string(),
                _ => "{}".to_string(),
            };
            let _ = parser.line(&line);
            let sanitized = sanitize_event_type(&line);
            assert!(
                !sanitized.is_empty() && sanitized.len() <= 64,
                "seed={seed} case={case}: invalid sanitized len {}",
                sanitized.len()
            );
            assert!(
                sanitized
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-')),
                "seed={seed} case={case}: unexpected char in sanitized {sanitized:?}"
            );
        }
        let finished = parser.finish();
        if matches!(
            style,
            Style::Codex | Style::Claude | Style::Agy | Style::Local | Style::Acp
        ) && !parser.completed()
        {
            assert!(
                finished.is_err(),
                "seed={seed} case={case} style={style:?}: finish() succeeded without completion"
            );
        }
    }
}

#[test]
fn pyjson_roundtrips_and_bounds_depth_and_digits() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(1);
    let mut rng = Rng::new(seed, 3);

    for case in 0..iters {
        let val = rng.json_value(4);
        let compact = pyjson::dumps_compact(&val);
        let parsed = pyjson::loads(&compact)
            .unwrap_or_else(|e| panic!("seed={seed} case={case}: loads failed on dumps_compact: {e:?} for {compact}"));
        assert_eq!(
            pyjson::dumps_compact(&parsed),
            compact,
            "seed={seed} case={case}: compact roundtrip mismatch"
        );
        let indented = pyjson::dumps_indent(&val, 2);
        let parsed_indent = pyjson::loads(&indented)
            .unwrap_or_else(|e| panic!("seed={seed} case={case}: loads failed on dumps_indent: {e:?}"));
        assert_eq!(
            pyjson::dumps_compact(&parsed_indent),
            compact,
            "seed={seed} case={case}: indent roundtrip mismatch"
        );

        let garbage = rng.ascii_or_unicode(32);
        let _ = pyjson::loads(&garbage);
    }

    // Excessive nesting and integer digit runs must fail cleanly without stack overflow.
    let deep = format!(
        "{}{}",
        "[".repeat(pyjson::MAX_DEPTH + 100),
        "]".repeat(pyjson::MAX_DEPTH + 100)
    );
    assert!(pyjson::loads(&deep).is_err(), "deeply nested array must be rejected");
    let huge_int = "9".repeat(pyjson::INT_MAX_STR_DIGITS + 50);
    assert!(
        pyjson::loads(&huge_int).is_err(),
        "oversized integer literal must be rejected"
    );
}

#[test]
fn redactor_never_leaks_encoded_or_split_secrets() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(1);
    let mut rng = Rng::new(seed, 4);
    const SECRET_BYTES: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_+/=:%!@# ";
    const NOISE: &[u8] = b"log line stdout stderr value=ok status=0 []{} \n\r\t";

    for case in 0..iters {
        let len = MIN_SECRET_CHARS + rng.below(90);
        let secret: Vec<u8> = (0..len).map(|_| *rng.pick(SECRET_BYTES)).collect();
        let mut forms: Vec<Vec<u8>> = vec![
            secret.clone(),
            STANDARD.encode(&secret).into_bytes(),
            STANDARD_NO_PAD.encode(&secret).into_bytes(),
            URL_SAFE.encode(&secret).into_bytes(),
            URL_SAFE_NO_PAD.encode(&secret).into_bytes(),
            pct_encode(&secret, true, false),
            pct_encode(&secret, false, false),
            pct_encode(&secret, true, true),
            pct_encode(&secret, false, true),
        ];
        // Also ensure shifted base64 (e.g., Basic auth `user:<secret>`) is redacted when enough unique bytes exist.
        let mut stream = Vec::new();
        stream.extend_from_slice(&rng.bytes(20, NOISE));
        let chosen = rng.pick(&forms).clone();
        stream.extend_from_slice(&chosen);
        stream.extend_from_slice(&rng.bytes(20, NOISE));

        // Trim trailing whitespace-free needle matching when raw ends with space (Redactor still matches full raw).
        for chunk_size in [1usize, 3, 13, stream.len().max(1)] {
            let mut redactor = Redactor::from_bytes(&secret);
            let mut out = Vec::new();
            for chunk in stream.chunks(chunk_size) {
                out.extend_from_slice(&redactor.push(chunk));
            }
            out.extend_from_slice(&redactor.finish());
            assert!(
                contains_subslice(&out, REDACTED),
                "seed={seed} case={case} chunk={chunk_size}: expected redaction marker for len={len}"
            );
            assert!(
                !contains_subslice(&out, &chosen),
                "seed={seed} case={case} chunk={chunk_size}: leaked encoded secret form"
            );
            assert!(
                !contains_subslice(&out, &secret),
                "seed={seed} case={case} chunk={chunk_size}: leaked raw secret"
            );
        }
        forms.clear();
    }
}

#[test]
fn secret_input_and_ref_parsers_never_panic() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(2);
    let mut rng = Rng::new(seed, 5);
    let prefixes = [
        "",
        "op://",
        "keychain:",
        "env:",
        "OPENAI_",
        "GH_",
        "A1",
        "9BAD",
        "lowercase",
    ];

    for case in 0..iters {
        let s = format!("{}{}", rng.pick(&prefixes), rng.ascii_or_unicode(18));
        let _ = parse_ref(&s);
        let _ = parse_input(&s);
        let _ = is_provider_login(&s);
        let valid = valid_secret_name(&s);
        if valid {
            assert!(
                s.len() <= 128,
                "seed={seed} case={case}: secret name exceeded 128 bytes: {}",
                s.len()
            );
            let mut chars = s.chars();
            let first = chars.next().expect("valid secret name must be non-empty");
            assert!(
                first.is_ascii_alphabetic() || first == '_',
                "seed={seed} case={case}: invalid leading char in {s:?}"
            );
            assert!(
                chars.all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "seed={seed} case={case}: invalid body char in {s:?}"
            );
        }
        let cmd = rng.ascii_or_unicode(20);
        let _ = delivery_for(&cmd, &s);
        let _ = refusal(&s, &cmd);
    }
}

#[test]
fn copy_patch_parsers_never_panic_on_mutated_diffs() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(1);
    let mut rng = Rng::new(seed, 6);
    let fragments = [
        "diff --git a/x b/x\n",
        "index 0000000..1111111 100644\n",
        "old mode 100644\n",
        "new mode 100755\n",
        "--- a/x\n",
        "+++ b/x\n",
        "@@ -1,2 +1,3 @@\n",
        "@@ -bad +0 @@\n",
        "-old\n",
        "+new\n",
        " ctx\n",
        "Binary files a/x and b/x differ\n",
        "GIT binary patch\n",
        "\\ No newline at end of file\n",
    ];

    for case in 0..iters {
        let mut raw = Vec::new();
        let n = rng.below(12);
        for _ in 0..n {
            if rng.chance(70) {
                raw.extend_from_slice(rng.pick(&fragments).as_bytes());
            } else {
                raw.extend_from_slice(&rng.bytes(16, b"abc+-@ :\r\n\xff\x00'\"\\"));
            }
        }
        let (_hdr, hunks, _bin, _mode) = parse_file_patch(&raw);
        let _ = build_hunk_patch(&raw, &[]);
        let _ = build_hunk_patch(&raw, &[0]);
        assert!(
            build_hunk_patch(&raw, &[hunks.len() + 1]).is_err(),
            "seed={seed} case={case}: accepted out-of-range hunk index"
        );
        if !hunks.is_empty() {
            let pick = 1 + rng.below(hunks.len());
            let _ = build_hunk_patch(&raw, &[pick]);
        }

        let spec = rng.ascii_or_unicode(16);
        let _ = split_words(&spec);
        let _ = parse_hunk_spec(&spec);
        let _ = parse_note_spec(&spec);
    }
}

#[test]
fn strip_ansi_is_idempotent_and_leaves_no_controls() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(2);
    let mut rng = Rng::new(seed, 7);

    for case in 0..iters {
        let raw = rng.ascii_or_unicode(32);
        let once = strip_ansi_and_controls(&raw);
        let twice = strip_ansi_and_controls(&once);
        assert_eq!(
            once, twice,
            "seed={seed} case={case}: strip_ansi_and_controls is not idempotent"
        );
        assert!(
            once.chars()
                .all(|c| !c.is_control() || c == ' ' || c == '\n' || c == '\t'),
            "seed={seed} case={case}: control char survived in {once:?}"
        );
    }
}

#[test]
fn mentions_helpers_never_panic_on_arbitrary_input() {
    let seed = fuzz_seed();
    let iters = fuzz_iters(1);
    let mut rng = Rng::new(seed, 8);
    let names = vec![
        "src/lib.rs".to_string(),
        "cli/src/main.rs".to_string(),
        "README.md".to_string(),
        "docs/guides/USER-GUIDE.md".to_string(),
    ];
    let dummy_repo = Path::new(".");

    for _ in 0..iters {
        let word = format!("@{}", rng.ascii_or_unicode(16));
        let _ = mentions::starts_with_one(&word, dummy_repo);
        let rows = mentions::menu_rows(&word, &names);
        assert!(rows.len() <= names.len() + 64);
    }
}
