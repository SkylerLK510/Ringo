#![no_main]

use libfuzzer_sys::fuzz_target;
use ringo_cli::parse::{Parser, Style, sanitize_event_type};

fuzz_target!(|data: &[u8]| {
    let Some((&tag, rest)) = data.split_first() else {
        return;
    };
    let style = match tag % 7 {
        0 => Style::Codex,
        1 => Style::Claude,
        2 => Style::Agy,
        3 => Style::Local,
        4 => Style::Plain,
        5 => Style::Trace,
        _ => Style::Acp,
    };
    let text = String::from_utf8_lossy(rest);
    let mut parser = Parser::new(style);
    for line in text.split('\n').take(64) {
        let _ = parser.line(line);
        let s = sanitize_event_type(line);
        assert!(!s.is_empty() && s.len() <= 64);
    }
    let finished = parser.finish();
    if matches!(style, Style::Codex | Style::Claude | Style::Agy | Style::Local | Style::Acp)
        && !parser.completed()
    {
        assert!(finished.is_err());
    }
});
