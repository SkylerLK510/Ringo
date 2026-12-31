#![no_main]

use libfuzzer_sys::fuzz_target;
use ringo_cli::secrets::{MIN_SECRET_CHARS, REDACTED, Redactor};

fuzz_target!(|data: &[u8]| {
    if data.len() < MIN_SECRET_CHARS + 2 {
        return;
    }
    let secret_len = MIN_SECRET_CHARS + usize::from(data[0]) % (data.len() - MIN_SECRET_CHARS - 1).min(96);
    let chunk_size = 1 + usize::from(data[1] % 32);
    let secret = &data[2..2 + secret_len];
    let payload = &data[2 + secret_len..];

    let mut combined = Vec::with_capacity(payload.len() + secret.len() + 2);
    combined.extend_from_slice(payload);
    combined.push(b' ');
    combined.extend_from_slice(secret);

    let mut redactor = Redactor::from_bytes(secret);
    let mut out = Vec::new();
    for chunk in combined.chunks(chunk_size) {
        out.extend_from_slice(&redactor.push(chunk));
    }
    out.extend_from_slice(&redactor.finish());

    assert!(out.windows(REDACTED.len()).any(|w| w == REDACTED));
    assert!(!out.windows(secret.len()).any(|w| w == secret));
});
