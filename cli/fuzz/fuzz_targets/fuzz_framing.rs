#![no_main]

use libfuzzer_sys::fuzz_target;
use ringo_cli::framing::{Frame, FrameReader};
use std::io::{BufReader, Cursor};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let max = 1 + usize::from(data[0]);
    let cap = 1 + usize::from(data.get(1).copied().unwrap_or(0) % 64);
    let body = data.get(2..).unwrap_or(&[]);

    let mut strict = FrameReader::new(BufReader::with_capacity(cap, Cursor::new(body)), max);
    while let Some(frame) = strict.next_frame() {
        if let Frame::Line { text, .. } = frame {
            assert!(text.len() <= max);
            assert!(!text.contains('\n') && !text.ends_with('\r'));
        }
    }

    let mut lossy = FrameReader::new(BufReader::with_capacity(cap, Cursor::new(body)), max).lossy();
    while let Some(frame) = lossy.next_frame() {
        assert!(!matches!(frame, Frame::InvalidUtf8));
        if let Frame::Line { text, .. } = frame {
            // Each invalid UTF-8 byte expands to the 3-byte U+FFFD replacement character in lossy mode.
            assert!(text.len() <= max * 3);
            assert!(!text.contains('\n') && !text.ends_with('\r'));
        }
    }
});
