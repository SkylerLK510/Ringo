//! Changing text the way it was asked for. Every function here is pure: text in, text out, or a reason that holds
//! what is needed to ask again correctly. Files are written by the caller, once all of a script's edits are known.

use super::code::{self, Lang, Symbol};
use super::script::{Change, Hunk};
use super::tree::File;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The part of a file an address names. Lines are 1-based and inclusive.
#[derive(Clone, Debug)]
pub enum Region {
    File,
    Lines(usize, usize),
    Symbol(Symbol),
}

#[derive(Debug, Default)]
pub struct Edited {
    pub text: String,
    pub cuts: Vec<Cut>,
    pub notes: Vec<String>,
}

/// Why an edit was not made, and the lines its text numbers: whoever reads it may go by those numbers next.
#[derive(Debug, Default)]
pub struct Refused {
    pub why: String,
    pub lines: Vec<(usize, usize)>,
}

impl<T: Into<String>> From<T> for Refused {
    fn from(why: T) -> Self {
        Self {
            why: why.into(),
            lines: Vec::new(),
        }
    }
}

/// Equal lines of two texts as `(old, new)` index pairs, in order.
pub fn align(old: &[&str], new: &[&str]) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    // stretches still to align, the first on top; what is pushed around an anchor keeps the pairs in order
    let mut todo = vec![(0..old.len(), 0..new.len())];
    while let Some((mut a, mut b)) = todo.pop() {
        while !a.is_empty() && !b.is_empty() && old[a.start] == new[b.start] {
            pairs.push((a.start, b.start));
            (a.start, b.start) = (a.start + 1, b.start + 1);
        }
        let mut tail = 0;
        while tail < a.len().min(b.len()) && old[a.end - 1 - tail] == new[b.end - 1 - tail] {
            tail += 1;
        }
        if tail > 0 {
            todo.push((a.end - tail..a.end, b.end - tail..b.end));
            (a.end, b.end) = (a.end - tail, b.end - tail);
        }
        if a.is_empty() || b.is_empty() {
            continue;
        }
        if a.len() * b.len() <= 1_000_000 {
            common(old, new, a, b, &mut pairs);
            continue;
        }
        // too large for that: split at the lines that stand once on each side and align what is between them
        let mut from = (a.end, b.end);
        for (i, j) in anchors(&old[a.clone()], &new[b.clone()]).into_iter().rev() {
            let (i, j) = (a.start + i, b.start + j);
            todo.push((i..from.0, j..from.1));
            from = (i, j);
        }
        if from != (a.end, b.end) {
            todo.push((a.start..from.0, b.start..from.1));
        } else if a.len() == b.len() {
            // no line stands alone: a word changed all through a repetitive stretch, whose lines are still in place
            pairs.extend(a.clone().zip(b.clone()).filter(|&(i, j)| old[i] == new[j]));
        }
    }
    pairs
}

/// The longest common subsequence of two short stretches.
fn common(
    old: &[&str],
    new: &[&str],
    a: std::ops::Range<usize>,
    b: std::ops::Range<usize>,
    pairs: &mut Vec<(usize, usize)>,
) {
    let (x, y) = (&old[a.clone()], &new[b.clone()]);
    let width = y.len() + 1;
    let mut best = vec![0u32; (x.len() + 1) * width];
    for i in (0..x.len()).rev() {
        for j in (0..y.len()).rev() {
            best[i * width + j] = if x[i] == y[j] {
                best[(i + 1) * width + j + 1] + 1
            } else {
                best[(i + 1) * width + j].max(best[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        if x[i] == y[j] {
            pairs.push((a.start + i, b.start + j));
            (i, j) = (i + 1, j + 1);
        } else if best[(i + 1) * width + j] >= best[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
}

/// Lines that stand exactly once on each side, the longest run of them that is in the same order on both.
fn anchors(old: &[&str], new: &[&str]) -> Vec<(usize, usize)> {
    let mut once: HashMap<&str, (usize, usize, usize, usize)> = HashMap::new();
    for (i, l) in old.iter().enumerate() {
        let e = once.entry(l).or_default();
        (e.0, e.1) = (e.0 + 1, i);
    }
    for (j, l) in new.iter().enumerate() {
        let e = once.entry(l).or_default();
        (e.2, e.3) = (e.2 + 1, j);
    }
    let mut both: Vec<(usize, usize)> = once
        .values()
        .filter(|e| e.0 == 1 && e.2 == 1)
        .map(|e| (e.1, e.3))
        .collect();
    both.sort_unstable();
    // `ends[n]` is the pair a run of n + 1 can end with at the lowest line; `before` links each to its run
    let mut ends: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = vec![None; both.len()];
    for k in 0..both.len() {
        let n = ends.partition_point(|&e| both[e].1 < both[k].1);
        before[k] = n.checked_sub(1).map(|p| ends[p]);
        if n == ends.len() { ends.push(k) } else { ends[n] = k }
    }
    let mut run = Vec::new();
    let mut at = ends.last().copied();
    while let Some(k) = at {
        run.push(both[k]);
        at = before[k];
    }
    run.reverse();
    run
}

/// One replacement, in lines: from line `at` (counted from 0) on, `gone` lines became `came` lines. A change is a run
/// of these, each counted in the text the one before it left.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub at: usize,
    pub gone: usize,
    pub came: usize,
    /// Asked for by the reader of the line numbers, who knows what it did; else a difference found afterwards.
    pub asked: bool,
    /// As many lines came as went, but some of them are the old ones in another place: not line for line.
    #[serde(default)]
    pub mixed: bool,
}

/// What was done between two versions of a text, as far as their lines tell. Which of two equal blocks was moved they
/// do not tell, so an edit made here is followed by its own record instead.
pub fn cuts_between(old: &str, new: &str) -> Vec<Cut> {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let gaps = gaps(&old, &new).into_iter().rev(); // from the end, so that each is still where it was
    gaps.map(|(x, y)| Cut {
        at: x.start,
        gone: x.len(),
        came: y.len(),
        asked: false,
        mixed: false,
    })
    .collect()
}

/// Where lines `a..=b` are after `cuts`: `Ok` when they are still there, with nothing between them the reader does not
/// know of; else the lines that stand in their place.
pub fn moved(cuts: &[Cut], (a, b): (usize, usize)) -> Result<(usize, usize), (usize, usize)> {
    let (mut a, mut b, mut lost) = (a - 1, b, false);
    for c in cuts {
        let end = c.at + c.gone;
        let after = |n: usize| n - c.gone + c.came;
        if b <= c.at {
            continue;
        }
        if a >= end {
            (a, b) = (after(a), after(b));
        } else if c.asked && c.gone == c.came && !c.mixed {
            // line for line: line 12 is line 12, with what the reader made of it
        } else if c.asked && a < c.at && b > end {
            b = after(b); // from the same first line to the same last one
        } else {
            lost = true;
            a = a.min(c.at);
            b = if b > end { after(b) } else { c.at + c.came };
        }
    }
    let place = (a + 1, b.max(a + 1));
    if lost { Err(place) } else { Ok(place) }
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Gives a block written at column zero the indent of the place it goes to. A block that already has one is left be.
fn fit(block: &str, place: &str, lang: Lang) -> Option<String> {
    let want = &place[..indent(place)];
    let first = block.lines().find(|l| !l.trim().is_empty())?;
    if !lang.is_code() || want.is_empty() || indent(first) > 0 {
        return None;
    }
    let others: Vec<&str> = block.lines().filter(|l| !l.trim().is_empty()).skip(1).collect();
    let least = others.iter().map(|l| indent(l)).min();
    // only the first line lost its indent: the rest is where it should be
    let only_first = least.is_some_and(|least| {
        let closes = others
            .last()
            .is_some_and(|l| l.trim_start().starts_with(['}', ')', ']']));
        least > want.len() || (lang.braces() && closes && least >= want.len())
    });
    let mut shifted = String::with_capacity(block.len() + 64);
    let mut pending = true;
    for (i, line) in block.split('\n').enumerate() {
        if i > 0 {
            shifted.push('\n');
        }
        if !line.trim().is_empty() && (pending || !only_first) {
            shifted.push_str(want);
            pending = false;
        }
        shifted.push_str(line);
    }
    Some(shifted)
}

/// A text at work, with the record of what was done to it.
#[derive(Default)]
struct Sheet {
    text: String,
    cuts: Vec<Cut>,
    /// Where each text put in starts.
    starts: Vec<usize>,
}

impl Sheet {
    /// Puts the lines of `block` in place of the bytes `at`, which are whole lines. An empty block is a blank line;
    /// to take lines out there is `None`.
    fn put(&mut self, at: std::ops::Range<usize>, block: Option<&str>) {
        let (before, after) = (&self.text[..at.start], &self.text[at.end..]);
        let open = !before.is_empty() && !before.ends_with('\n') && block.is_some();
        // the last line of a file that ends without a newline keeps doing so
        let ends = !after.is_empty() || self.text.is_empty() || self.text.ends_with('\n') || at.end < self.text.len();
        let (old, new): (Vec<&str>, Vec<&str>) = (
            self.text[at.clone()].lines().collect(),
            block.map_or(Vec::new(), |b| b.split('\n').collect()),
        );
        // lines that stay as they were at either end are not part of the change
        let same = |(a, b): &(&&str, &&str)| a == b;
        let head = old.iter().zip(&new).take_while(same).count();
        let (old, new) = (&old[head..], &new[head..]);
        let tail = old.iter().rev().zip(new.iter().rev()).take_while(same).count();
        let (old, new) = (&old[..old.len() - tail], &new[..new.len() - tail]);
        if !old.is_empty() || !new.is_empty() {
            let kept = |&(i, j): &(usize, usize)| i != j && old[i].contains(char::is_alphanumeric);
            self.cuts.push(Cut {
                at: before.lines().count() + head,
                gone: old.len(),
                came: new.len(),
                asked: true,
                mixed: old.len() == new.len() && align(old, new).iter().any(kept),
            });
        }
        let block = block.map_or(String::new(), |b| {
            format!("{}{b}{}", if open { "\n" } else { "" }, if ends { "\n" } else { "" })
        });
        self.set(at, &block);
    }

    /// Puts `new` in place of a part of a line, or of some lines.
    fn swap(&mut self, at: std::ops::Range<usize>, new: &str) {
        self.cuts.push(Cut {
            at: self.text[..at.start].matches('\n').count(),
            gone: self.text[at.clone()].matches('\n').count() + 1,
            came: new.matches('\n').count() + 1,
            asked: true,
            mixed: false,
        });
        self.set(at, new);
    }

    fn set(&mut self, at: std::ops::Range<usize>, new: &str) {
        for start in self.starts.iter_mut().filter(|s| **s >= at.end) {
            *start = *start - at.len() + new.len();
        }
        self.starts.push(at.start);
        self.text.replace_range(at, new);
    }
}

pub fn apply(file: &File, region: &Region, change: &Change) -> Result<Edited, Refused> {
    let lines = file.len();
    let (from, to) = match region {
        Region::File => (1, lines),
        Region::Lines(a, b) => {
            if *a > lines.max(1) {
                return Err(format!("{} has {lines} lines", file.path).into());
            }
            (*a, (*b).min(lines))
        }
        Region::Symbol(s) => (s.doc, s.end),
    };
    let mut notes = Vec::new();
    let fresh = || Sheet {
        text: file.text.clone(),
        ..Sheet::default()
    };
    let mut sheet = fresh();
    match change {
        Change::Delete => {
            let mut to = to;
            // one blank line between what is left, not two
            if matches!(region, Region::Symbol(_))
                && file.line(to + 1).trim().is_empty()
                && (from == 1 || file.line(from - 1).trim().is_empty())
            {
                to += 1;
            }
            sheet.put(file.span(from, to), None);
        }
        Change::Replace(block) => {
            if matches!(region, Region::File) && !file.is_empty() {
                return Err(format!(
                    "which part of {0}? name it: {0}:10-20 or {0}#name. To replace the whole file use `write {0} <<END`",
                    file.path
                )
                .into());
            }
            replace(file, region, block, &mut sheet, &mut notes);
        }
        Change::After(block) => {
            flush(file, block, to, to + 1, &mut notes);
            let mut block = block.clone();
            if matches!(region, Region::Symbol(_)) && file.lang.is_code() && !block.starts_with('\n') {
                block.insert(0, '\n');
            }
            let end = file.span(1, to).end;
            sheet.put(end..end, Some(&block));
        }
        Change::Before(block) => {
            flush(file, block, from - 1, from, &mut notes);
            let mut block = block.clone();
            if matches!(region, Region::Symbol(_)) && file.lang.is_code() && !block.ends_with('\n') {
                block.push('\n');
            }
            let at = file.span(from, from).start;
            sheet.put(at..at, Some(&block));
        }
        Change::Swap { old, new, all } => {
            let old = if file.text.contains(old) {
                old.clone()
            } else {
                line_ends(old)
            };
            let nearby = matches!(region, Region::Lines(..));
            let mut said = Vec::new();
            swap(file, (from, to), (&old, new), *all, nearby, &mut sheet, &mut said)?;
            // on one line a model writes a line's end as `\n`, which means nothing in code, only inside its strings
            if let Some(broken) = broken(&sheet, new, file.lang) {
                sheet = fresh();
                said = vec!["`\\n` outside quotes was taken as the end of a line".into()];
                swap(file, (from, to), (&old, &broken), *all, nearby, &mut sheet, &mut said)?;
            }
            notes.append(&mut said);
        }
        Change::Patch(hunks) => patch(file, from, to, hunks, &mut sheet, &mut notes)?,
    }
    Ok(Edited {
        text: sheet.text,
        cuts: sheet.cuts,
        notes,
    })
}

/// `text` with each `\n` that stands outside quotes made a real line end.
fn line_ends(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if quote.is_none() && rest.starts_with("\\n") {
            out.push('\n');
            rest = &rest[2..];
            continue;
        }
        match quote {
            Some(q) if q == c => quote = None,
            None if matches!(c, '"' | '\'' | '`') => quote = Some(c),
            _ => {}
        }
        // an escaped quote closes nothing
        let taken = if c == '\\' {
            rest.chars().take(2).map(char::len_utf8).sum()
        } else {
            c.len_utf8()
        };
        out.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    out
}

/// `new`, once it stands in the text, with each `\n` that is in code there made a real line end. Those two characters
/// mean nothing in code, only inside its strings, and a fragment by itself does not say whether a string is open
/// around it. In a comment they are a line end when one before them was, or an indented line follows. `None` when
/// there is none, or the language is one where they may stand in code. Put in several places, one is made a line end
/// only when it is one at each.
fn broken(sheet: &Sheet, new: &str, lang: Lang) -> Option<String> {
    let strict = matches!(lang, Lang::Rust | Lang::Python | Lang::Go | Lang::C | Lang::Classy);
    if !strict || new.contains('\n') || !new.contains("\\n") {
        return None;
    }
    let places: Option<Vec<usize>> = sheet
        .starts
        .iter()
        .map(|&s| Some(s + sheet.text[s..].find(new)?))
        .collect();
    let places = places.filter(|p| !p.is_empty())?;
    // in order, because a line end closes a comment that what follows is not in then
    let (mut out, mut from) = (new.to_string(), 0);
    while let Some(i) = out[from..].find("\\n").map(|i| from + i) {
        let lines = out.len() < new.len();
        let indented = out[i + 2..].starts_with("  ") || out[i + 2..].starts_with('\t');
        let ends = places.iter().all(|&at| {
            let head = format!("{}{}", &sheet.text[..at], &out[..i]);
            let tail = format!("{}{}", &out[i + 2..], &sheet.text[at + new.len()..]);
            // whether what stands right behind `with`, put in here, is code
            let code = |with: &str| {
                let masked = code::mask(&format!("{head}{with}@{tail}"), lang);
                masked[head.len() + with.len()] == b'@'
            };
            // a comment ends with its line, and no quote ends it
            code("") || (lines || indented) && code("\n") && !code("\"") && !code("'")
        });
        if ends {
            out.replace_range(i..i + 2, "\n");
        }
        from = i + if ends { 1 } else { 2 };
    }
    (out != new).then_some(out)
}

/// Says so when a block at column zero went in between indented lines. It stays as written: a string, a heredoc or
/// a new function may well start there.
fn flush(file: &File, block: &str, above: usize, below: usize, notes: &mut Vec<String>) {
    let near = |mut lines: Box<dyn Iterator<Item = usize>>| {
        lines.find_map(|n| Some(file.line(n)).filter(|l| !l.trim().is_empty()).map(indent))
    };
    let least = block.lines().filter(|l| !l.trim().is_empty()).map(indent).min();
    if file.lang.is_code()
        && least == Some(0)
        && near(Box::new((1..=above).rev())) > Some(0)
        && near(Box::new(below..=file.len())) > Some(0)
    {
        notes.push("its text starts at column 0, between lines that do not; it was kept as written".into());
    }
}

fn replace(file: &File, region: &Region, block: &str, sheet: &mut Sheet, notes: &mut Vec<String>) {
    let mut block = block.to_string();
    let (from, to) = match region {
        Region::File => (1, file.len()),
        Region::Lines(a, b) => (*a, (*b).min(file.len())),
        Region::Symbol(s) => {
            // the same declaration at column zero is the same method, written without the indent it stands at
            let line = file.line(s.line);
            let head = line.find(&s.name).map(|i| line[..i + s.name.len()].trim_start());
            if head.is_some_and(|h| block.lines().any(|l| l.starts_with(h)))
                && let Some(moved) = fit(&block, line, file.lang)
            {
                notes.push(format!("indented to match, by {}", indent(line)));
                block = moved;
            }
            // a block that brings its own doc comment or attributes replaces the old ones; one that does not keeps them
            let first = block.trim_start();
            let doc = ["///", "/**", "//", "#", "\"\"\""].iter().any(|p| first.starts_with(p));
            let attr = first.starts_with("#[") || first.starts_with('@');
            let from = if attr {
                s.attrs
            } else if doc && file.lang != Lang::Markdown {
                s.doc
            } else {
                s.line
            };
            (from, s.end)
        }
    };
    flush(file, &block, from - 1, to + 1, notes);
    let put = |block: Option<&str>| {
        let mut sheet = Sheet {
            text: file.text.clone(),
            ..Sheet::default()
        };
        sheet.put(file.span(from, to), block);
        sheet
    };
    let whole = put(Some(&block));
    // A range that stops one line early or starts one late leaves a line standing twice. When that breaks the
    // brackets of a file whose brackets matched, and dropping the double mends them, it is what was meant.
    let same = |a: &str, b: &str| !a.trim().is_empty() && a.trim() == b.trim();
    let first_twice = from > 1 && same(block.lines().next().unwrap_or(""), file.line(from - 1));
    let last_twice = same(block.lines().next_back().unwrap_or(""), file.line(to + 1));
    let closed = |text: &str| code::unbalanced(&code::mask(text, file.lang)).is_none();
    if (first_twice || last_twice)
        && file.lang.braces()
        && block.contains('\n')
        && closed(&file.text)
        && !closed(&whole.text)
    {
        let no_last = block.rsplit_once('\n').map(|(b, _)| b);
        let no_first = block.split_once('\n').map(|(_, b)| b);
        for (wanted, shorter, line) in [(last_twice, no_last, to + 1), (first_twice, no_first, from - 1)] {
            let healed = put(shorter);
            if wanted && closed(&healed.text) {
                notes.push(format!(
                    "left out `{}`, which the line next to the range already has",
                    file.line(line).trim()
                ));
                *sheet = healed;
                return;
            }
        }
    }
    for (twice, line) in [(last_twice, to + 1), (first_twice, from.saturating_sub(1))] {
        if twice && file.line(line).trim().len() >= 8 {
            notes.push(format!(
                "`{}` now stands twice: the line next to the range already had it",
                crate::parse::short(file.line(line).trim(), 60)
            ));
        }
    }
    *sheet = whole;
}

/// Places (0-based line indexes within `lines`) where the lines of `old` stand, by the strictest rule that finds
/// any: as written, then but for spaces at the ends of lines, then but for indentation.
fn locate(lines: &[&str], old: &[&str]) -> Vec<usize> {
    if old.is_empty() || old.len() > lines.len() {
        return Vec::new();
    }
    let rules: [fn(&str, &str) -> bool; 3] = [
        |a, b| a == b,
        |a, b| a.trim_end() == b.trim_end(),
        |a, b| a.trim() == b.trim(),
    ];
    for same in rules {
        let hits: Vec<usize> = (0..=lines.len() - old.len())
            .filter(|&i| old.iter().zip(&lines[i..]).all(|(a, b)| same(a, b)))
            .collect();
        if !hits.is_empty() {
            return hits;
        }
    }
    Vec::new()
}

/// `new` moved by the difference between the indent `old` was written with and the one it has in the file.
fn reindent(new: &str, old: &str, found: &str, notes: &mut Vec<String>) -> String {
    let (had, has) = (indent(old), indent(found));
    if had == has || old.trim() != found.trim() {
        return new.to_string();
    }
    notes.push("matched but for indentation; the new text was moved to fit".into());
    let pad = &found[..has];
    new.split('\n')
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else if has > had {
                format!("{}{l}", &pad[..has - had])
            } else {
                l[(had - has).min(indent(l))..].to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn swap(
    file: &File,
    (from, to): (usize, usize),
    (old, new): (&str, &str),
    all: bool,
    nearby: bool,
    sheet: &mut Sheet,
    notes: &mut Vec<String>,
) -> Result<(), Refused> {
    let whole = file.span(1, file.len());
    let scoped = file.span(from, to);
    // A line number a little off is meant for the text next to it, but not for a neighbour's: the next function's
    // `return None` is another one.
    let beside = |first: usize, last: usize| {
        let holder = code::enclosing(file.symbols(), first.clamp(from, to));
        nearby
            && first + 3 >= from
            && first <= to + 3
            && [first, last]
                .iter()
                .all(|&n| code::enclosing(file.symbols(), n) == holder)
    };
    // text of several lines is whole lines first of all, so `x = 1` never matches inside `max = 10`
    if old.contains('\n') {
        let olds: Vec<&str> = old.split('\n').collect();
        let find = |a: usize, b: usize| -> Vec<usize> {
            let lines: Vec<&str> = (a..=b).map(|n| file.line(n)).collect();
            locate(&lines, &olds).into_iter().map(|i| a + i).collect()
        };
        let mut hits = find(from, to);
        if hits.len() > 1 && !all {
            return Err(ambiguous(file, &hits));
        }
        if !hits.is_empty() {
            // in `x x x` the two lines `x x` stand once, not twice
            let mut free = 0;
            hits.retain(|&at| {
                at >= free && {
                    free = at + olds.len();
                    true
                }
            });
            for &at in hits.iter().rev() {
                let k = olds.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
                let block = (!new.is_empty()).then(|| reindent(new, olds[k], file.line(at + k), notes));
                sheet.put(file.span(at, at + olds.len() - 1), block.as_deref());
            }
            return Ok(());
        }
        // cut off in the middle of its last line: the rest of that line stays
        if let Some((last, head)) = olds.split_last().filter(|(l, h)| !l.trim().is_empty() && !h.is_empty()) {
            let lines: Vec<&str> = (from..=to).map(|n| file.line(n)).collect();
            let hits: Vec<(usize, &str)> = locate(&lines, head)
                .into_iter()
                .filter_map(|i| {
                    Some((
                        from + i,
                        lines.get(i + head.len())?.trim_start().strip_prefix(last.trim())?,
                    ))
                })
                .collect();
            if let [(at, rest)] = hits.as_slice() {
                let k = olds.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
                let block = reindent(new, olds[k], file.line(at + k), notes) + rest;
                sheet.put(file.span(*at, at + olds.len() - 1), Some(&block));
                return Ok(());
            }
        }
        let there = if (from, to) == (1, file.len()) {
            Vec::new()
        } else {
            find(1, file.len())
        };
        if let [at] = there.as_slice()
            && beside(*at, *at + olds.len() - 1)
        {
            let k = olds.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
            let block = (!new.is_empty()).then(|| reindent(new, olds[k], file.line(at + k), notes));
            sheet.put(file.span(*at, at + olds.len() - 1), block.as_deref());
            notes.push(format!("applied at line {at} (outside {from}-{to})"));
            return Ok(());
        }
        return Err(match there.as_slice() {
            [at] => elsewhere(file, *at, olds.len()),
            _ => missing(file, from, to, old),
        });
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    // `id` is not the `id` in `width`
    let stands_apart = |(a, b): (usize, usize)| {
        !(word(old.chars().next()) && word(file.text[..a].chars().next_back())
            || word(old.chars().next_back()) && word(file.text[b..].chars().next()))
    };
    let matches = |range: std::ops::Range<usize>| -> Vec<(usize, usize)> {
        let hay = &file.text[range.clone()];
        let hits: Vec<(usize, usize)> = hay
            .match_indices(old)
            .map(|(i, m)| (range.start + i, range.start + i + m.len()))
            .collect();
        // a part of a word counts only where no whole one is
        let apart: Vec<(usize, usize)> = hits.iter().copied().filter(|&hit| stands_apart(hit)).collect();
        if !apart.is_empty() || !hits.is_empty() && all {
            return if apart.is_empty() { hits } else { apart };
        }
        if !hits.is_empty() {
            return hits;
        }
        // the same words, spaced otherwise
        let loose = old
            .split_whitespace()
            .map(regex::escape)
            .collect::<Vec<_>>()
            .join(r"[ \t]+");
        match regex::Regex::new(&loose) {
            Ok(re) if !loose.is_empty() => re
                .find_iter(hay)
                .map(|m| (range.start + m.start(), range.start + m.end()))
                .collect(),
            _ => Vec::new(),
        }
    };
    let hits = matches(scoped.clone());
    if hits.is_empty()
        && scoped != whole
        && let [(a, b)] = matches(whole).as_slice()
    {
        let line = file.line_at(*a);
        if beside(line, file.line_at(*b - 1)) && stands_apart((*a, *b)) {
            sheet.swap(*a..*b, new);
            notes.push(format!("applied at line {line} (outside {from}-{to})"));
            return Ok(());
        }
        return Err(elsewhere(file, line, 1));
    }
    match hits.len() {
        0 => Err(missing(file, from, to, old)),
        n if n > 1 && !all => Err(ambiguous(
            file,
            &hits.iter().map(|h| file.line_at(h.0)).collect::<Vec<_>>(),
        )),
        n => {
            for (a, b) in hits.into_iter().rev() {
                sheet.swap(a..b, new);
            }
            if n > 1 {
                notes.push(format!("{n} places"));
            }
            Ok(())
        }
    }
}

/// The text is not where the edit said, but it is in one other place. That may be another function's, so it is named
/// and not changed.
fn elsewhere(file: &File, at: usize, len: usize) -> Refused {
    let end = at + len - 1;
    let place = if end > at {
        format!("{at}-{end}")
    } else {
        at.to_string()
    };
    let within = code::enclosing(file.symbols(), at).map_or(String::new(), |i| format!(" in {}", file.label(i)));
    Refused {
        why: format!(
            "that text is not in the place named. It stands once, at {0}:{place}{within}; if that is the one, edit {0}:{place}:\n{at} {1}",
            file.path,
            super::clip(file.line(at).trim_end(), 160)
        ),
        lines: vec![(at, end)],
    }
}

/// Which of several places was meant? Each comes with its text and the symbol it is in, so the answer needs no look.
fn ambiguous(file: &File, lines: &[usize]) -> Refused {
    let n = lines.len();
    let mut lines = lines.to_vec();
    lines.dedup();
    if let [line] = lines.as_slice() {
        let text = super::clip(file.line(*line).trim(), 160);
        return Refused {
            why: format!(
                "that text stands {n} times on line {line}; give more of it, or use `edit {}:{line} all …`:\n{line} {text}",
                file.path
            ),
            lines: vec![(*line, *line)],
        };
    }
    let mut out = format!(
        "that text stands in {n} places; name one by its line, as in edit {0}:{1}, or change every one with `edit {0} all …`:",
        file.path, lines[0]
    );
    for &n in lines.iter().take(6) {
        let within = code::enclosing(file.symbols(), n).map_or(String::new(), |i| format!(" · {}", file.label(i)));
        out.push_str(&format!("\n{n} {}{within}", super::clip(file.line(n).trim(), 100)));
    }
    if lines.len() > 6 {
        let rest: Vec<String> = lines[6..].iter().take(20).map(usize::to_string).collect();
        out.push_str(&format!("\nand on {}", rest.join(", ")));
    }
    Refused {
        why: out,
        lines: lines.iter().take(26).map(|&n| (n, n)).collect(),
    }
}

fn patch(
    file: &File,
    from: usize,
    to: usize,
    hunks: &[Hunk],
    sheet: &mut Sheet,
    notes: &mut Vec<String>,
) -> Result<(), Refused> {
    let lines: Vec<&str> = (1..=file.len()).map(|n| file.line(n)).collect();
    // `(first line, lines taken out, text put in)`, top to bottom
    let mut changes: Vec<(usize, usize, Option<String>)> = Vec::new();
    let mut next = from;
    for hunk in hunks {
        // the line a hunk says it is under; one that is not there says nothing about where the hunk goes
        let anchor = hunk.anchor.as_deref().map(str::trim).filter(|a| !a.is_empty());
        let under = anchor.and_then(|anchor| {
            (next..=to)
                .find(|&n| lines[n - 1].trim() == anchor)
                .or_else(|| (next..=to).find(|&n| lines[n - 1].contains(anchor)))
        });
        let start = under.unwrap_or(next);
        if hunk.old.is_empty() {
            let after = match (hunk.near, under, anchor) {
                (Some(n), ..) => n.min(file.len()),
                (None, Some(under), _) => under,
                (None, None, Some(anchor)) => {
                    return Err(format!("the line `{anchor}` the text should go under is not in {}", file.path).into());
                }
                (None, None, None) => to,
            };
            changes.push((after + 1, 0, Some(hunk.new.join("\n"))));
            next = after + 1;
            continue;
        }
        let old: Vec<&str> = hunk.old.iter().map(String::as_str).collect();
        let hits: Vec<usize> = match lines.get(start - 1..to) {
            Some(part) => locate(part, &old).into_iter().map(|i| start + i).collect(),
            None => Vec::new(),
        };
        let at = match (hits.as_slice(), hunk.near) {
            ([], _) => return Err(missing(file, from, to, &hunk.old.join("\n"))),
            ([one], _) => *one,
            (many, Some(near)) => many.iter().copied().min_by_key(|h| h.abs_diff(near)).unwrap_or(many[0]),
            (many, None) if under.is_some() => many[0],
            (many, None) => return Err(ambiguous(file, many)),
        };
        let k = old.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
        // the lines around the change stay what and where they are
        let new = reindent(&hunk.new.join("\n"), old[k], lines[at + k - 1], notes);
        let new: Vec<&str> = if hunk.new.is_empty() {
            Vec::new()
        } else {
            new.split('\n').collect()
        };
        let said: Vec<&str> = hunk.new.iter().map(String::as_str).collect();
        for (gone, came) in gaps(&old, &said) {
            let block = (!came.is_empty()).then(|| new[came].join("\n"));
            changes.push((at + gone.start, gone.len(), block));
        }
        next = at + old.len();
    }
    for (at, taken, block) in changes.into_iter().rev() {
        let start = file.span(1, at - 1).end;
        let start = if at == 1 { 0 } else { start };
        sheet.put(start..file.span(1, at + taken - 1).end.max(start), block.as_deref());
    }
    Ok(())
}

/// Why `old` was not found, with the lines that come closest as they are now.
fn missing(file: &File, from: usize, to: usize, old: &str) -> Refused {
    let olds: Vec<&str> = old.lines().filter(|l| !l.trim().is_empty()).collect();
    let likeness = |a: &str, b: &str| -> f32 {
        let (a, b) = (a.trim(), b.trim());
        if a == b {
            return 1.0;
        }
        let head = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
        let tail = a.chars().rev().zip(b.chars().rev()).take_while(|(x, y)| x == y).count();
        let longest = a.chars().count().max(b.chars().count()).max(1);
        ((head + tail).min(longest) as f32 / longest as f32).min(0.95)
    };
    // a piece of a line is like the line that has most of its words
    let words = |l: &str| -> Vec<String> {
        l.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| !w.is_empty())
            .map(String::from)
            .collect()
    };
    let likeness = |a: &str, b: &str| -> f32 {
        let want = words(a);
        let held = words(b);
        let word_score = if want.is_empty() {
            0.0
        } else {
            let shared = want.iter().filter(|w| held.contains(w)).count();
            0.9 * shared as f32 / want.len() as f32
        };
        likeness(a, b).max(word_score)
    };
    let mut best = (0.0f32, 0usize);
    if !olds.is_empty() {
        for at in 1..=file.len() {
            let score = olds
                .iter()
                .take(12)
                .enumerate()
                .map(|(k, l)| likeness(l, file.line(at + k)))
                .sum::<f32>()
                / olds.len().min(12) as f32;
            let near = if (from..=to).contains(&at) { 0.05 } else { 0.0 };
            if score + near > best.0 {
                best = (score + near, at);
            }
        }
    }
    let scoped = (from, to) != (1, file.len());
    let place = if !scoped {
        file.path.clone()
    } else {
        format!("{}:{from}-{to}", file.path)
    };
    let threshold = if scoped { 0.35 } else { 0.5 };
    if best.0 < threshold {
        return format!("that text is not in {place}").into();
    }
    let until = (best.1 + olds.len().clamp(1, 8) - 1).min(file.len());
    let shown: Vec<String> = (best.1..=until).map(|n| format!("{n} {}", file.line(n))).collect();
    let tab_mismatch = olds.iter().enumerate().any(|(k, a)| {
        let b = file.line(best.1 + k);
        a.split_whitespace().eq(b.split_whitespace()) && (a.contains('\t') != b.contains('\t'))
    });
    let tab_note = if tab_mismatch {
        " (note: tabs vs spaces differ)"
    } else {
        ""
    };
    let why = format!(
        "that text is not in {place}. Closest, as it is now{tab_note} (edit {}:{}{} replaces it):\n{}",
        file.path,
        best.1,
        if until > best.1 {
            format!("-{until}")
        } else {
            String::new()
        },
        shown.join("\n")
    );
    Refused {
        why,
        lines: vec![(best.1, until)],
    }
}

/// Where two texts differ: the old and the new lines each change covers, counted from 0.
type Spans = (std::ops::Range<usize>, std::ops::Range<usize>);

fn gaps(old: &[&str], new: &[&str]) -> Vec<Spans> {
    let mut out: Vec<Spans> = Vec::new();
    let (mut i, mut j) = (0, 0);
    for (a, b) in align(old, new).into_iter().chain([(old.len(), new.len())]) {
        if a > i || b > j {
            out.push((i..a, j..b));
        }
        (i, j) = (a + 1, b + 1);
    }
    out
}

/// The gaps as a reader sees them: a bracket or two that a rewritten block has in common with the old one does not
/// make it two changes.
fn changes(old: &[&str], new: &[&str]) -> Vec<Spans> {
    let mut out: Vec<Spans> = Vec::new();
    let big = |(x, y): &Spans| x.len().max(y.len()) > 4;
    for gap in gaps(old, new) {
        match out.last_mut() {
            Some(last) if gap.0.start - last.0.end <= 2 && (big(last) || big(&gap)) => {
                (last.0.end, last.1.end) = (gap.0.end, gap.1.end);
            }
            _ => out.push(gap),
        }
    }
    out
}

/// What a change did, for the reply.
#[derive(Debug, Default)]
pub struct Report {
    pub added: usize,
    pub removed: usize,
    pub hunks: String,
    /// The new lines `hunks` numbers.
    pub shown: Vec<(usize, usize)>,
}

fn counted(old: &[&str], new: &[&str]) -> Report {
    let kept = align(old, new).len();
    Report {
        added: new.len() - kept,
        removed: old.len() - kept,
        ..Report::default()
    }
}

/// An edit's report, for the one who just wrote it: where it landed (`within` names the place a new line is in), the
/// ends of what went and of what came, and the line on each side. It has no line numbers, because those the reader
/// was shown go on meaning the lines they were on.
pub fn report(before: &str, after: &str, room: usize, within: impl Fn(usize) -> Option<String>) -> Report {
    let (old, new): (Vec<&str>, Vec<&str>) = (before.lines().collect(), after.lines().collect());
    let mut r = counted(&old, &new);
    let (mut place, mut context, mut left) = (None, 0, 0);
    for (x, y) in changes(&old, &new) {
        let mut hunk = String::new();
        let here = within(y.start + 1);
        if here.is_some() && here != place {
            hunk.push_str(&format!("@ {}\n", here.as_deref().unwrap_or("")));
        }
        let mut line = |mark: &str, text: &str| hunk.push_str(&format!("{mark}{}\n", super::clip(text, 160)));
        // a line changed in part says itself which one it is
        let in_part = x.len() == 1 && y.len() == 1 && alike(old[x.start], new[y.start]);
        if y.start > context && !in_part {
            line(" ", new[y.start - 1]);
        }
        for (side, mark) in [(&old[x.clone()], "-"), (&new[y.clone()], "+")] {
            if in_part && mark == "-" {
                continue;
            }
            for (k, text) in side.iter().enumerate() {
                if side.len() <= 3 || k == 0 || k + 1 == side.len() {
                    line(mark, text);
                } else if k == 1 {
                    line(mark, &format!("… {} lines", side.len() - 2));
                }
            }
        }
        if !in_part && let Some(text) = new.get(y.end) {
            line(" ", text);
        }
        if left > 0 || r.hunks.len() + hunk.len() > room {
            left += 1;
            continue;
        }
        r.hunks.push_str(&hunk);
        (place, context) = (here, y.end + usize::from(!in_part));
    }
    if left > 0 {
        r.hunks.push_str(&format!(
            "… and {left} more place{}\n",
            if left == 1 { "" } else { "s" }
        ));
    }
    r
}

/// Whether two lines are one line changed in part: half of the longer one is at their two ends.
fn alike(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim().as_bytes(), b.trim().as_bytes());
    let front = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let most = a.len().min(b.len()) - front;
    let back = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(most)
        .take_while(|(x, y)| x == y)
        .count();
    2 * (front + back) >= a.len().max(b.len())
}

/// The changed lines with the numbers they have now, a line of context on each side and long blocks cut to their
/// ends. `room` bounds them; changes past it are named by their lines.
pub fn compared(before: &str, after: &str, room: usize) -> Report {
    let (old, new): (Vec<&str>, Vec<&str>) = (before.lines().collect(), after.lines().collect());
    let mut r = counted(&old, &new);
    let mut context = 0;
    let mut rest: Vec<String> = Vec::new();
    for (x, y) in changes(&old, &new) {
        let mut hunk = String::new();
        let mut line =
            |mark: char, n: usize, text: &str| hunk.push_str(&format!("{mark}{n} {}\n", super::clip(text, 160)));
        if y.start > context {
            line(' ', y.start, new[y.start - 1]);
        }
        for (side, base, mark) in [(&old[x.clone()], x.start, '-'), (&new[y.clone()], y.start, '+')] {
            for (k, text) in side.iter().enumerate() {
                if side.len() <= 6 || k < 2 || k + 2 >= side.len() {
                    line(mark, base + k + 1, text);
                } else if k == 2 {
                    line(mark, base + 3, &format!("… {} lines", side.len() - 4));
                }
            }
        }
        if let Some(text) = new.get(y.end) {
            line(' ', y.end + 1, text);
        }
        if !rest.is_empty() || r.hunks.len() + hunk.len() > room {
            rest.push(format!("{}-{}", y.start + 1, y.end.max(y.start + 1)));
            continue;
        }
        r.hunks.push_str(&hunk);
        context = y.end + 1;
        r.shown.push((y.start.max(1), (y.end + 1).min(new.len()).max(1)));
    }
    if !rest.is_empty() {
        let more = rest.len().saturating_sub(12);
        rest.truncate(12);
        r.hunks.push_str(&format!("… also changed: lines {}", rest.join(", ")));
        r.hunks.push_str(&if more > 0 {
            format!(" and {more} more places\n")
        } else {
            "\n".into()
        });
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::script::{Step, parse};

    const RUST: &str = "/// Adds.\n#[inline]\nfn add(a: u8) -> u8 {\n    if a > 1 {\n        return a;\n    }\n    a + 1\n}\n\nfn max(width: u8) -> u8 {\n    let id = width;\n    id\n}\n";

    fn edit(path: &str, text: &str, script: &str) -> Result<Edited, String> {
        let file = File::new(path, text.into());
        let mut steps = parse(script);
        assert_eq!(steps.len(), 1, "{steps:?}");
        let Step::Edit { addr, change } = steps.remove(0) else {
            panic!("not an edit")
        };
        let region = match (&addr.symbol, addr.lines) {
            (Some(name), _) => Region::Symbol(file.symbols()[code::named(file.symbols(), name)[0]].clone()),
            (None, Some((a, b))) => Region::Lines(a, b),
            _ => Region::File,
        };
        apply(&file, &region, &change).map_err(|refused| refused.why)
    }

    fn done(path: &str, text: &str, script: &str) -> String {
        edit(path, text, script).unwrap().text
    }

    #[test]
    fn a_fragment_is_swapped_where_it_stands_as_a_word() {
        assert!(done("a.rs", RUST, "edit a.rs a > 1 ==> a >= 1").contains("if a >= 1 {"));
        assert!(
            done("a.rs", RUST, "edit a.rs:11 id ==> key").contains("let key = width;"),
            "not the id in width"
        );
        let why = edit("a.rs", RUST, "edit a.rs:3 a + 1 ==> a + 2").unwrap_err();
        assert!(
            why.contains("once, at a.rs:7 in add") && why.contains("\n7     a + 1"),
            "{why}"
        );
        let why = edit(
            "a.rs",
            RUST,
            "edit a.rs#max <<E\n    if a > 1 {\n        return a;\n==>\nx\nE",
        )
        .unwrap_err();
        assert!(
            why.contains("at a.rs:4-5 in add"),
            "another function is not changed: {why}"
        );
        assert_eq!(done("a.rs", RUST, "edit a.rs all u8 ==> u16").matches("u16").count(), 4);
        assert!(done("a.rs", RUST, r"edit a.rs a + 1 ==> a;\n    1").contains("    a;\n    1\n}"));
        assert!(done("a.rs", RUST, r#"edit a.rs a + 1 ==> say("x\n")"#).contains(r#"say("x\n")"#));
        let why = edit("a.rs", RUST, "edit a.rs u8 ==> u16").unwrap_err();
        assert!(
            why.contains("4 places") && why.contains("\n10 fn max(width: u8) -> u8 { · max"),
            "{why}"
        );
        assert!(
            done("a.rs", RUST, "edit a.rs if  a  >  1 ==> if a > 5").contains("if a > 5 {"),
            "spaced otherwise"
        );
    }

    #[test]
    fn whole_lines_match_whatever_their_indent() {
        let e = edit(
            "a.rs",
            RUST,
            "edit a.rs <<END\nif a > 1 {\n    return a;\n}\n==>\nif a > 2 {\n    return 0;\n}\nEND",
        )
        .unwrap();
        assert!(
            e.text.contains("    if a > 2 {\n        return 0;\n    }\n    a + 1"),
            "{}",
            e.text
        );
        assert!(e.notes[0].contains("indentation"));
        let cut = done(
            "a.rs",
            RUST,
            "edit a.rs <<END\nif a > 1 {\n    return\n==>\nif a > 3 {\n    return 1 +\nEND",
        );
        assert!(cut.contains("    if a > 3 {\n        return 1 + a;\n    }"), "{cut}");
        assert_eq!(done("a.txt", "a\nb\nc\n", "edit a.txt <<E\na\nb\n==>\nE"), "c\n");
        assert_eq!(done("a.txt", "x\nx\nx\n", "edit a.txt all <<E\nx\nx\n==>\nE"), "x\n");
        let why = edit(
            "a.rs",
            RUST,
            "edit a.rs <<END\n    if a > 9 {\n        return a;\n==>\nx\nEND",
        )
        .unwrap_err();
        assert!(why.contains("a.rs:4-5") && why.contains("4     if a > 1 {"), "{why}");
    }

    #[test]
    fn a_symbol_is_replaced_by_name_and_keeps_the_doc_comment_a_block_leaves_out() {
        let new = "edit a.rs#add <<END\nfn add(a: u8) -> u8 {\n    a\n}\nEND";
        assert!(done("a.rs", RUST, new).starts_with("/// Adds.\n#[inline]\nfn add(a: u8) -> u8 {\n    a\n}\n\nfn max"));
        let own = "edit a.rs#add <<END\n/// Mine.\nfn add() {}\nEND";
        assert!(done("a.rs", RUST, own).starts_with("/// Mine.\nfn add() {}\n\nfn max"));
        assert!(done("a.rs", RUST, "delete a.rs#add").starts_with("fn max"));
        let after = done("a.rs", RUST, "after a.rs#add <<END\nfn two() {}\nEND");
        assert!(after.contains("a + 1\n}\n\nfn two() {}\n\nfn max"), "{after}");
        let before = done("a.rs", RUST, "before a.rs#max <<END\nfn two() {}\nEND");
        assert!(before.contains("}\n\nfn two() {}\n\nfn max"), "{before}");
    }

    #[test]
    fn text_goes_in_as_it_is_written() {
        let py = "class A:\n    def b(self):\n        return 1\n";
        // the same declaration without its indent is the one change that is made to it
        let e = edit("a.py", py, "edit a.py#A.b <<END\ndef b(self):\n    return 2\nEND").unwrap();
        assert_eq!(e.text, "class A:\n    def b(self):\n        return 2\n");
        let first = "edit a.py#A.b <<END\ndef b(self):\n        return 3\nEND";
        assert_eq!(
            done("a.py", py, first),
            "class A:\n    def b(self):\n        return 3\n"
        );
        // a line at column zero may be meant: said, not moved
        let inside = edit("a.py", py, "after a.py:2 <<END\nx = 1\nEND").unwrap();
        assert_eq!(inside.text, "class A:\n    def b(self):\nx = 1\n        return 1\n");
        assert!(inside.notes[0].contains("column 0"), "{:?}", inside.notes);
        let end = edit("a.py", py, "after a.py:3 <<END\n\ndef c():\n    pass\nEND").unwrap();
        assert!(end.text.ends_with("return 1\n\ndef c():\n    pass\n") && end.notes.is_empty());
        // one blank line is a line, and none is none
        assert_eq!(done("a.txt", "a\nb\nc\n", "edit a.txt:2 <<E\n\nE"), "a\n\nc\n");
        assert_eq!(done("a.txt", "a\nb\nc\n", "after a.txt:2 <<E\n\nE"), "a\nb\n\nc\n");
        assert_eq!(done("a.txt", "a\nb\nc\n", "edit a.txt:2 <<E\nE"), "a\nc\n");
        assert_eq!(
            done("a.txt", "a\nb\nc\n", "--- a.txt\n+++ a.txt\n@@ -2 +2 @@\n-b\n+\n"),
            "a\n\nc\n"
        );
        // `\n` inside a string is two characters, though the fragment does not show the quotes
        let rs = "fn a() {\n    say(\"one two\");\n}\n";
        let e = edit("a.rs", rs, r"edit a.rs two ==> \n two").unwrap();
        assert!(e.text.contains(r#""one \n two""#) && e.notes.is_empty(), "{}", e.text);
        let e = edit("a.rs", rs, r#"edit a.rs one two"); ==> one");\n    say("two");"#).unwrap();
        assert_eq!(e.text, "fn a() {\n    say(\"one\");\n    say(\"two\");\n}\n");
        // the same text in a string further up says nothing about this place
        let rs = "fn a() {\n    say(\"b();\\n    c();\");\n    z();\n}\n";
        let e = edit("a.rs", rs, r"edit a.rs z(); ==> b();\n    c();").unwrap();
        assert!(e.text.ends_with("\");\n    b();\n    c();\n}\n"), "{}", e.text);
        // in a comment it is a line end when the text goes on indented, and else what the comment says
        let rs = "fn a() {\n    z();\n}\n";
        let e = edit("a.rs", rs, r"edit a.rs z(); ==> b(); // one\n    // two\n    c();").unwrap();
        assert_eq!(e.text, "fn a() {\n    b(); // one\n    // two\n    c();\n}\n");
        let e = edit("a.rs", rs, r"edit a.rs z(); ==> z(); // split at \n and \t").unwrap();
        assert!(
            e.text.contains(r"split at \n and \t") && e.notes.is_empty(),
            "{}",
            e.text
        );
        let e = edit("a.py", "x = 1\n", r"edit a.py 1 ==> '\n  ' + '\n'  # at \n").unwrap();
        assert_eq!(e.text, "x = '\\n  ' + '\\n'  # at \\n\n");
        assert_eq!(done("a.sh", "a b\n", r"edit a.sh b ==> b\nc"), "a b\\nc\n");
    }

    #[test]
    fn a_range_one_line_off_is_mended_only_when_brackets_prove_it() {
        // lines 4-5 leave the closing brace of the `if`, which the block also brings
        let e = edit(
            "a.rs",
            RUST,
            "edit a.rs:4-5 <<END\n    if a > 3 {\n        return 9;\n    }\nEND",
        )
        .unwrap();
        assert!(e.text.contains("return 9;\n    }\n    a + 1"), "{}", e.text);
        assert!(e.notes[0].contains("next to the range"), "{:?}", e.notes);
        let e = edit(
            "a.py",
            "a = 1\nbbbbbbbb = 2\n",
            "edit a.py:1 <<E\na = 3\nbbbbbbbb = 2\nE",
        )
        .unwrap();
        assert!(
            e.text.matches("bbbbbbbb").count() == 2 && e.notes[0].contains("twice"),
            "said, not guessed"
        );
    }

    #[test]
    fn patches_apply_in_order_and_refuse_a_guess() {
        let text = "a\nx\nb\nx\nc\n";
        let script = "*** Begin Patch\n*** Update File: t.txt\n@@ b\n-x\n+y\n@@\n c\n+d\n*** End Patch";
        assert_eq!(done("t.txt", text, script), "a\nx\nb\ny\nc\nd\n");
        let near = "--- a/t.txt\n+++ b/t.txt\n@@ -4,1 +4,1 @@\n-x\n+y\n@@ -5,0 +6,1 @@\n+z\n";
        assert_eq!(done("t.txt", text, near), "a\nx\nb\ny\nc\nz\n");
        let blind = "*** Begin Patch\n*** Update File: t.txt\n@@\n-x\n+y\n*** End Patch";
        assert!(edit("t.txt", text, blind).unwrap_err().contains("\n2 "));
        // a line to go under that is not there does not make one of two places the right one
        let lost = "*** Begin Patch\n*** Update File: t.txt\n@@ gone\n-x\n+y\n*** End Patch";
        assert!(edit("t.txt", text, lost).unwrap_err().contains("2 places"));
        let lost = "*** Begin Patch\n*** Update File: t.txt\n@@ gone\n+y\n*** End Patch";
        assert!(edit("t.txt", text, lost).unwrap_err().contains("`gone`"));
        let top = "--- a/t.txt\n+++ b/t.txt\n@@ -1,1 +1,2 @@\n+0\n a\n";
        assert_eq!(done("t.txt", text, top), "0\na\nx\nb\nx\nc\n");
        assert_eq!(
            done("t.txt", "a\nb", "edit t.txt:2 <<E\nc\nE"),
            "a\nc",
            "no newline is added at the end"
        );
    }

    #[test]
    fn line_numbers_follow_the_lines_they_named() {
        let carry = |old: &str, new: &str, a: usize, b: usize| moved(&cuts_between(old, new), (a, b));
        let old = "1\n2\n3\n4\n5\n6\n";
        assert_eq!(carry(old, "0\n1\n2\n3\n4\n5\n6\n", 4, 5), Ok((5, 6)));
        assert_eq!(carry(old, "1\n4\n5\n6\n", 4, 5), Ok((2, 3)));
        assert_eq!(carry(old, "1\n2\n3\nX\n5\n6\n", 4, 5), Err((4, 5)));
        let big: String = (0..9000).map(|i| format!("line {i}\n")).collect();
        let shuffled = big.replace("line 10\n", "new\nnew\n").replace("line 8999\n", "end\n");
        assert_eq!(
            carry(&big, &shuffled, 5000, 5002),
            Ok((5001, 5003)),
            "past the size of the exact comparison"
        );
        // what the reader did itself it knows: a line for a line keeps its number, and a block it changed inside is
        // still the block; lines that are gone are gone
        let cut = |at, gone, came| Cut {
            at,
            gone,
            came,
            asked: true,
            mixed: false,
        };
        assert_eq!(moved(&[cut(3, 1, 1)], (4, 5)), Ok((4, 5)));
        assert_eq!(moved(&[cut(3, 1, 3)], (2, 6)), Ok((2, 8)));
        assert_eq!(moved(&[cut(3, 0, 2)], (4, 4)), Ok((6, 6)));
        assert_eq!(moved(&[cut(3, 0, 2)], (3, 3)), Ok((3, 3)));
        assert_eq!(moved(&[cut(3, 2, 1), cut(0, 0, 5)], (4, 4)), Err((9, 9)));
        // the lines around a change are not part of it, and a line that only moved up is not the one now in its place
        let patch = "*** Begin Patch\n*** Update File: t.txt\n@@\n-A\n B\n C\n+D\n*** End Patch";
        let e = edit("t.txt", "A\nB\nC\n", patch).unwrap();
        assert_eq!((e.text.as_str(), moved(&e.cuts, (2, 2))), ("B\nC\nD\n", Ok((1, 1))));
        let e = edit("t.txt", "A\nB\nC\n", "edit t.txt:1-3 <<E\nB\nC\nD\nE").unwrap();
        assert!(moved(&e.cuts, (2, 2)).is_err());
        let e = edit("t.txt", "A\nB\nC\n", "edit t.txt:1-3 <<E\nA\nX\nC\nE").unwrap();
        assert_eq!(moved(&e.cuts, (1, 2)), Ok((1, 2)));
    }

    #[test]
    fn a_report_shows_where_a_change_landed() {
        let compared = |a: &str, b: &str| super::compared(a, b, 4000);
        let r = compared("a\nb\nc\n", "a\nB\nc\n");
        assert_eq!(
            (r.added, r.removed, r.hunks.as_str()),
            (1, 1, " 1 a\n-2 b\n+2 B\n 3 c\n")
        );
        let long: String = (0..20).map(|i| format!("{i}\n")).collect();
        let r = compared("", &long);
        assert_eq!(r.hunks, "+1 0\n+2 1\n+3 … 16 lines\n+19 18\n+20 19\n");
        // the writer is told the place, the ends and what stands around them, and no numbers
        let report = |a: &str, b: &str| super::report(a, b, 4000, |n| (n > 2).then(|| "f".into())).hunks;
        assert_eq!(report("a\nb\nc\nd\n", "a\nb\nC\nd\n"), "@ f\n b\n-c\n+C\n d\n");
        assert_eq!(
            report("a\nz\n", &format!("a\n{long}z\n")),
            " a\n+0\n+… 18 lines\n+19\n z\n"
        );
        // a line changed in part is enough by itself
        assert_eq!(
            report("a\nlet x = load(1);\nc\n", "a\nlet x = load(2);\nc\n"),
            "+let x = load(2);\n"
        );
    }

    #[test]
    fn two_small_changes_far_apart_in_a_repetitive_file_stay_two() {
        // too long between them for the exact way, and most lines stand more than once
        let old: String = (0..3000)
            .map(|i| {
                if i % 3 == 0 {
                    format!("fn f{i}() {{\n")
                } else {
                    "}\n".into()
                }
            })
            .collect();
        let mut lines: Vec<&str> = old.lines().collect();
        lines.insert(2600, "here");
        lines.insert(100, "there");
        let new = lines.join("\n") + "\n";
        let r = compared(&old, &new, 4000);
        assert_eq!((r.added, r.removed), (2, 0), "{}", r.hunks);
        let cuts = cuts_between(&old, &new);
        assert_eq!(moved(&cuts, (1500, 1503)), Ok((1501, 1504)));
        assert_eq!(moved(&cuts, (2900, 2900)), Ok((2902, 2902)));
        let every: String = old.replace("fn f", "fn g");
        let r = compared(&old, &every, 2000);
        assert!(
            r.hunks.len() < 2300 && r.hunks.contains("… also changed: lines "),
            "{}",
            r.hunks
        );
        assert_eq!((r.added, r.removed), (1000, 1000));
    }

    #[test]
    fn nearby_line_range_auto_applies_within_three_lines_and_refuses_farther() {
        // `a + 1` is on line 7 of RUST; line 4 is 3 lines away (allowed), line 3 is 4 lines away (refused)
        let ok = edit("a.rs", RUST, "edit a.rs:4 a + 1 ==> a + 2").unwrap();
        assert!(ok.text.contains("    a + 2\n}"), "{}", ok.text);
        assert!(
            ok.notes.iter().any(|n| n.contains("applied at line 7")),
            "{:?}",
            ok.notes
        );

        // Multi-line swap off by 2 lines (lines 4-5 asked as 6-7)
        let multi = edit(
            "a.rs",
            RUST,
            "edit a.rs:6-7 <<E\n    if a > 1 {\n        return a;\n==>\n    if a > 9 {\n        return a;\nE",
        )
        .unwrap();
        assert!(multi.text.contains("    if a > 9 {"), "{}", multi.text);
        assert!(
            multi.notes.iter().any(|n| n.contains("applied at line 4")),
            "{:?}",
            multi.notes
        );

        // Line 3 is 4 lines away from line 7 -> still refused
        let far = edit("a.rs", RUST, "edit a.rs:3 a + 1 ==> a + 2").unwrap_err();
        assert!(far.contains("once, at a.rs:7 in add"), "{far}");

        // `let id = width` is two lines from the end of `add`, and in another function
        let other = edit("a.rs", RUST, "edit a.rs:8 let id = width ==> let id = 0").unwrap_err();
        assert!(other.contains("once, at a.rs:11 in max"), "{other}");
        let other = edit(
            "a.rs",
            RUST,
            "edit a.rs:8 <<E\n    let id = width;\n    id\n==>\n    0\nE",
        )
        .unwrap_err();
        assert!(other.contains("in max"), "{other}");
        // `wid` is there only as a part of `width`
        let part = edit("b.txt", "one\ntwo\nwidth\n", "edit b.txt:1 wid ==> hei").unwrap_err();
        assert!(part.contains("once, at b.txt:3"), "{part}");
    }

    #[test]
    fn missing_shows_closest_multiline_scoped_and_tabs_vs_spaces_hint() {
        let src = "fn f() {\n\tlet total = count + 1;\n\treturn total;\n}\n";
        let err = edit(
            "t.rs",
            src,
            "edit t.rs:1-4 <<E\n    let total = count + 1;\n    return total + 2;\n==>\n    return 0;\nE",
        )
        .unwrap_err();
        assert!(err.contains("tabs vs spaces differ"), "{err}");
        assert!(err.contains("edit t.rs:2-3"), "{err}");

        // Multi-line scoped miss with partial word overlap still shows closest lines
        let err2 = edit(
            "t.rs",
            src,
            "edit t.rs:1-4 <<E\n\tlet total = items + 99;\n\treturn total + 99;\n==>\n\treturn 0;\nE",
        )
        .unwrap_err();
        assert!(err2.contains("Closest, as it is now"), "{err2}");
        assert!(err2.contains("let total = count + 1;"), "{err2}");
    }
}
