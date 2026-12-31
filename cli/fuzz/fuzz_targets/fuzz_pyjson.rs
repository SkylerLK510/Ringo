#![no_main]

use libfuzzer_sys::fuzz_target;
use ringo_cli::rt::pyjson;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(value) = pyjson::loads(text) {
        let compact = pyjson::dumps_compact(&value);
        if let Ok(reparsed) = pyjson::loads(&compact) {
            assert_eq!(pyjson::dumps_compact(&reparsed), compact);
        }
    }
});
