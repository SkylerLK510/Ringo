#![no_main]

use libfuzzer_sys::fuzz_target;
use ringo_cli::copy_patch::{build_hunk_patch, parse_file_patch, parse_hunk_spec, parse_note_spec, split_words};

fuzz_target!(|data: &[u8]| {
    let (_header, hunks, _is_binary, _mode_change) = parse_file_patch(data);
    assert!(build_hunk_patch(data, &[0]).is_err());
    assert!(build_hunk_patch(data, &[hunks.len() + 1]).is_err());
    if !hunks.is_empty() {
        let _ = build_hunk_patch(data, &[1]);
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = split_words(text);
        let _ = parse_hunk_spec(text);
        let _ = parse_note_spec(text);
    }
});
