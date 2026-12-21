//! Bounded line-context excerpts for read-only gateway search hits.

use super::b64url_encode;
use serde_json::{Value, json};
use std::ops::Range;

pub(super) const MAX_CONTEXT_LINES: u64 = 5;
/// Bound the work and material needed for one hit, even if the log contains very long lines.
const MAX_WINDOW_BYTES: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
    first_line: usize,
    last_line: usize,
    clipped: bool,
}

impl Span {
    fn around(bytes: &[u8], start: usize, end: usize, line: usize, lines: usize) -> Self {
        // Give the match room first, then look for the enclosing lines. The byte cap bounds both directions even
        // when the requested newline does not exist. Include the line terminator in a complete excerpt.
        let shown_end = end.min(start + MAX_WINDOW_BYTES);
        let available = MAX_WINDOW_BYTES - (shown_end - start);
        let floor = start.saturating_sub(available);
        let left = floor.saturating_sub(1);
        let before = bytes[left..start]
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(lines)
            .map(|(at, _)| start - (left + at + 1))
            .or((floor == 0).then_some(start))
            .unwrap_or(available + 1);
        let ceiling = (shown_end + available).min(bytes.len());
        let after = bytes[shown_end - 1..ceiling]
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(lines)
            .map(|(at, _)| at)
            .or((ceiling == bytes.len()).then_some(ceiling - shown_end))
            .unwrap_or(available + 1);
        // Split the allowance evenly when both sides are long. Let either side use room the other doesn't need.
        let taken_before = before.min(available - after.min(available.div_ceil(2)));
        let taken_after = after.min(available - taken_before);
        let clipped_left = taken_before < before;
        let clipped_right = taken_after < after || shown_end < end;
        let mut from = start - taken_before;
        let mut to = shown_end + taken_after;
        if clipped_left
            && let Some(sequence) = split_utf8(bytes, from)
            && sequence.end <= start
        {
            from = sequence.end;
        }
        if clipped_right
            && let Some(sequence) = split_utf8(bytes, to)
            && sequence.start > start
            && (shown_end < end || sequence.start >= end)
        {
            to = sequence.start;
        }
        let first_line = line - newline_count(&bytes[from..start]);
        Self {
            start: from,
            end: to,
            first_line,
            last_line: first_line + newline_count(&bytes[from..to - 1]),
            clipped: clipped_left || clipped_right,
        }
    }

    fn merge(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
            first_line: self.first_line.min(other.first_line),
            last_line: self.last_line.max(other.last_line),
            clipped: self.clipped || other.clipped,
        }
    }

    fn render(self, bytes: &[u8]) -> Value {
        let slice = &bytes[self.start..self.end];
        let (encoding, content) = match std::str::from_utf8(slice) {
            Ok(text) if serde_json::to_vec(text).is_ok_and(|encoded| encoded.len() <= 2 * slice.len() + 2) => {
                ("utf8", json!(text))
            }
            _ => ("base64", json!(b64url_encode(slice))),
        };
        json!({
            "start": self.start, "end": self.end, "lines": [self.first_line, self.last_line],
            "clipped": self.clipped, "encoding": encoding, "content": content,
        })
    }
}

struct Excerpt {
    span: Span,
    value: Value,
    wire_bytes: usize,
}

pub(super) struct SearchContext<'a> {
    bytes: &'a [u8],
    lines: usize,
    excerpts: Vec<Excerpt>,
}

impl<'a> SearchContext<'a> {
    pub(super) fn new(bytes: &'a [u8], lines: usize) -> Self {
        Self {
            bytes,
            lines,
            excerpts: Vec::new(),
        }
    }

    /// Add the hit's context under the remaining response budget. A failed addition leaves the page intact so the
    /// ordinary search cursor can resume at the rejected match. Windows in a page emit any source byte only once.
    pub(super) fn add(&mut self, start: usize, end: usize, line: usize, room: usize) -> Option<usize> {
        let mut span = Span::around(self.bytes, start, end, line, self.lines);
        let overlap = self.excerpts.last().filter(|last| span.start <= last.span.end);
        if let Some(last) = overlap {
            span = last.span.merge(span);
            if span == last.span {
                return Some(room);
            }
        }
        let value = span.render(self.bytes);
        // Account for the comma as well as the compact JSON entry. The search summary reserve covers array keys.
        let wire_bytes = serde_json::to_vec(&value).ok()?.len() + 1;
        let old_bytes = overlap.map_or(0, |last| last.wire_bytes);
        let remaining = (room + old_bytes).checked_sub(wire_bytes)?;
        if overlap.is_some() {
            self.excerpts.pop();
        }
        self.excerpts.push(Excerpt {
            span,
            value,
            wire_bytes,
        });
        Some(remaining)
    }

    pub(super) fn into_result(self) -> Value {
        json!(
            self.excerpts
                .into_iter()
                .map(|excerpt| excerpt.value)
                .collect::<Vec<_>>()
        )
    }
}

/// Return the code point intersected by a byte cut, if it is part of a valid UTF-8 sequence.
/// A standalone continuation byte in a binary log must remain in the excerpt.
fn split_utf8(bytes: &[u8], at: usize) -> Option<Range<usize>> {
    let continuation = |byte: u8| byte & 0xc0 == 0x80;
    if !continuation(*bytes.get(at)?) {
        return None;
    }
    let start = (at.saturating_sub(3)..at)
        .rev()
        .find(|&index| !continuation(bytes[index]))?;
    let width = match bytes[start] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    let end = start + width;
    if end <= at {
        return None;
    }
    std::str::from_utf8(bytes.get(start..end)?).ok()?;
    Some(start..end)
}

fn newline_count(bytes: &[u8]) -> usize {
    bytes.iter().filter(|byte| **byte == b'\n').count()
}
