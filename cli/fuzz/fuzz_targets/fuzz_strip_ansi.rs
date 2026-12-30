#![no_main]

use libfuzzer_sys::fuzz_target;
use ringo_cli::verify_gate::strip_ansi_and_controls;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let once = strip_ansi_and_controls(&text);
    let twice = strip_ansi_and_controls(&once);
    assert_eq!(once, twice);
    assert!(
        once.chars()
            .all(|c| !c.is_control() || c == ' ' || c == '\n' || c == '\t')
    );
});
