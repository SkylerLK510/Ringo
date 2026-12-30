//! Terminal output without its escape codes, which can also split a name in two (`pass\x1b[1mword`).
use std::borrow::Cow;
use std::ops::RangeInclusive;

/// The text without its escape codes. Other control characters stay.
///
/// A code never reaches past its line, and one left unfinished loses only its first characters: what was printed after
/// it is still there to be read, and to be known as a secret.
pub fn strip(text: &str) -> Cow<'_, str> {
    if !text.contains('\x1b') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\x1b') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        rest = &rest[code_len(rest)..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The text without its escape codes and without control characters, but for the ends of lines and tabs.
pub fn plain(text: &str) -> String {
    strip(text)
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// How much of `rest`, which follows an escape character, belongs to its code.
fn code_len(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let run = |from: usize, of: RangeInclusive<u8>| from + bytes[from..].iter().take_while(|b| of.contains(b)).count();
    let last = |at: usize, of: RangeInclusive<u8>| at + usize::from(bytes.get(at).is_some_and(|b| of.contains(b)));
    match bytes.first() {
        // CSI: parameters, then a final byte
        Some(b'[') => last(run(1, 0x20..=0x3f), 0x40..=0x7e),
        // OSC, DCS, SOS, PM and APC: a string up to BEL or ST
        Some(b']' | b'P' | b'X' | b'^' | b'_') => match rest.find(['\x07', '\u{9c}', '\x1b', '\n']) {
            Some(end) if rest[end..].starts_with('\x07') => end + 1,
            Some(end) if rest[end..].starts_with("\x1b\\") || rest[end..].starts_with('\u{9c}') => end + 2,
            _ => 1,
        },
        // a charset: `ESC ( B`
        Some(b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/') => last(run(0, 0x20..=0x2f), 0x30..=0x7e),
        // the like: `ESC # 8`, `ESC % G`. Another letter may be the first of a name that tells of a secret, so it stays
        Some(0x20..=0x2f) => {
            let at = run(0, 0x20..=0x2f);
            at + usize::from(bytes.get(at).is_some_and(|b| matches!(b, b'0'..=b'9' | b'@' | b'G')))
        }
        Some(0x30..=0x7e) => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_code_is_taken_out_whole() {
        for (text, want) in [
            ("plain", "plain"),
            ("\x1b[1;31mred\x1b[0m", "red"),
            ("\x1b[38;2;1;2;3mred\x1b[m", "red"),
            ("pass\x1b(Bword", "password"),
            ("a\x1b#8b", "ab"),
            ("a\x1b#password=x", "apassword=x"),
            ("a\x1b7b\x1b8c\x1b=d", "abcd"),
            ("\x1b]0;title\x07ok", "ok"),
            ("\x1b]8;;https://x.test\x1b\\link\x1b]8;;\x1b\\", "link"),
            ("a\x1bPq#0;1#1\x1b\\b", "ab"),
            ("a\x1b_x\x1b\\b\x1b^y\x1b\\c\x1bXz\x1b\\d", "abcd"),
            ("a\x1b", "a"),
            ("a\x1b[12", "a"),
            ("a\x1b(", "a"),
            ("\x1bé", "é"),
            ("é\x1b[1mé", "éé"),
            ("a\x1b[12\nb", "a\nb"),
            ("a\x1b[1\x1b[2mb", "ab"),
        ] {
            assert_eq!(strip(text), want, "{text:?}");
        }
    }

    #[test]
    fn stripping_escape_sequences_never_hides_what_was_printed_after_them() {
        for (raw, left) in [
            ("\x1b[1;31mred\x1b[0m\tx\r\ny", "red\tx\ny"),
            ("\x1b(Ba\x1b7b\x1b=c\x1b#8d\x1b%Ge", "abcde"),
            (
                "\x1b]0;title\x07a\x1b]8;;https://x\x1b\\b\x1bPq\x1b\\c\x1b]0;t\u{9c}d",
                "abcd",
            ),
            // unfinished: a check that ends one early must not take its failure with it
            ("\x1b]0;ok\nFAILED one", "0;ok\nFAILED one"),
            ("\x1bPq\x1b[31mFAILED\x1b[0m two", "qFAILED two"),
            ("\x1b[31\nFAILED three", "\nFAILED three"),
            ("\x1b\nFAILED four\x1b", "\nFAILED four"),
            ("\x1b\u{e9}\x1b(\u{e9}\x1b\x1b[mz", "\u{e9}\u{e9}z"),
        ] {
            assert_eq!(plain(raw), left, "{raw:?}");
        }
    }

    #[test]
    fn many_codes_do_not_each_search_the_whole_text() {
        let began = std::time::Instant::now();
        for code in ["\x1b]0;title\x07x", "\x1b]0;title\n", "\x1bPdata\n", "\x1bPdata\x1b\\"] {
            strip(&code.repeat(200_000));
        }
        // searched each time this takes minutes
        assert!(began.elapsed().as_secs() < 20, "{:?}", began.elapsed());
    }

    #[test]
    fn plain_text_has_line_ends_and_tabs_and_no_other_control_character() {
        assert_eq!(plain("a\tb\r\nc\x07\x08\x1b[2Kd\u{9b}"), "a\tb\ncd");
        assert_eq!(strip("a\rb"), "a\rb");
    }
}
