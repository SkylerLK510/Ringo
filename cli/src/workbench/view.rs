//! The reading steps. Every answer fits its share of the reply, says what it left out and by which address that is
//! shown, and carries what is usually asked next: a hit comes with the function it is in, a symbol with who uses it.

use super::code::{self, Lang, Symbol};
use super::script::{Addr, Step};
use super::tree::{self, File, Found, Tree};
use super::{Event, Reply, Shared, Workbench, clip, close_names, some};
use regex::bytes::{Regex, RegexBuilder};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Characters of one source line that are shown.
const WIDE: usize = 320;
/// A stretch this long, shown again unchanged within `RECENT` calls, is answered with a pointer to it.
const REPEAT: usize = 15;
const RECENT: u64 = 24;
/// A function longer than `LONG` lines is not printed whole for a hit in it, only `NEAR` lines each way.
const LONG: usize = 90;
const NEAR: usize = 14;
/// An outline longer than this says less of each symbol instead.
pub(super) const OUTLINE: usize = 10 << 10;
/// A single bare file past this many bytes is outlined rather than dumped whole.
pub(super) const WHOLE_CAP: usize = 36 << 10;

/// Bytes of pictures in one reply: the Messages API takes 5 MB of base64 an image, and base64 is a third longer.
const MOST_PICTURE: usize = 3_500_000;

/// Whether one more picture goes into the reply.
fn fits(reply: &Reply, more: &[u8]) -> bool {
    let sent: usize = reply.images.iter().map(|i| i.bytes.len()).sum();
    sent + more.len() <= MOST_PICTURE
}

/// Whether a path names a picture a model can be shown.
pub(super) fn is_image(path: &str) -> bool {
    let end = path.rsplit_once('.').map_or("", |(_, end)| end).to_ascii_lowercase();
    ["png", "jpg", "jpeg", "gif", "webp"].contains(&end.as_str())
}

pub(super) fn is_pdf(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, end)| end.eq_ignore_ascii_case("pdf"))
}

/// Pages of a PDF that go along as pictures in one reply.
const PDF_PICTURES: usize = 3;
/// A page with less text than this is a scan or a drawing: its picture says what it is.
const PDF_BLANK: usize = 40;

/// Lines gathered under a byte limit.
struct Page {
    text: String,
    room: usize,
}

impl Page {
    fn new(room: usize) -> Self {
        Self {
            text: String::new(),
            room,
        }
    }

    fn fits(&self, n: usize) -> bool {
        self.text.len() + n < self.room
    }

    /// Adds the line if there is room for it.
    fn line(&mut self, line: &str) -> bool {
        let fits = self.fits(line.len());
        if fits {
            self.text.push_str(line);
            self.text.push('\n');
        }
        fits
    }
}

impl Workbench {
    pub(super) fn show(&mut self, tree: &Tree, targets: &[Addr], share: usize, reply: &mut Reply) -> (String, bool) {
        let (mut out, mut all) = (String::new(), true);
        let needs: Vec<usize> = targets.iter().map(|t| self.need_of(tree, t)).collect();
        for (i, target) in targets.iter().enumerate() {
            let left = super::portion(&needs[i..], share.saturating_sub(out.len()));
            let shown = self.picture(tree, target, reply);
            if let Some(shown) = shown.or_else(|| self.pdf(tree, target, left.max(600), reply)) {
                match shown {
                    Ok(text) => out.push_str(&text),
                    Err(why) => {
                        all = false;
                        reply.refused.push("show".into());
                        out.push_str(&format!("!! show {target}: {why}\n"));
                    }
                }
                continue;
            }
            match self.show_one(tree, target, left.max(600), targets.len(), &mut reply.events) {
                Ok(text) => out.push_str(&text),
                Err(why) => {
                    all = false;
                    reply.refused.push("show".into());
                    out.push_str(&format!("!! show {target}: {why}\n"));
                }
            }
        }
        (out, all)
    }

    /// A picture named by its path goes along with the reply; `None` when the target is something else.
    fn picture(&self, tree: &Tree, addr: &Addr, reply: &mut Reply) -> Option<Result<String, String>> {
        let Some(Found::File(path)) = tree.resolve(&addr.name).filter(|_| is_image(&addr.name)) else {
            return None;
        };
        Some((|| {
            if tree.is_hidden(&path) {
                return Err(tree.prohibited(&path));
            }
            let (bytes, mime, _) = crate::images::decode(tree.open(&path)?)?;
            if !fits(reply, &bytes) {
                return Err(format!(
                    "{} KB is more than one reply can carry ({} KB); make a smaller copy with a command",
                    bytes.len() >> 10,
                    MOST_PICTURE >> 10
                ));
            }
            reply.events.push(Event::Read(self.cfg.root.join(&path)));
            let text = format!("== {path} {mime}, {} bytes\n", bytes.len());
            reply.images.push(super::Image { mime, bytes });
            Ok(text)
        })())
    }

    /// A PDF: the text of its pages as far as there is room, or of those asked for, with their pictures when they are
    /// few. A page that has no text to speak of is shown as a picture too.
    fn pdf(&self, tree: &Tree, addr: &Addr, room: usize, reply: &mut Reply) -> Option<Result<String, String>> {
        let Some(Found::File(path)) = tree.resolve(&addr.name).filter(|_| is_pdf(&addr.name)) else {
            return None;
        };
        Some((|| {
            if tree.is_hidden(&path) {
                return Err(tree.prohibited(&path));
            }
            let copy = super::pdf::Copy::new(tree.open(&path)?, self.state.dir())?;
            // a page gives a line at least, so more of them would not fit
            let (from, to) = addr.lines.unwrap_or((1, usize::MAX));
            let to = to.min(from.saturating_add(room / 40));
            let pdf = copy.text(from, to)?;
            if pdf.read.is_empty() {
                return Err(format!("it has {} pages", pdf.pages));
            }
            reply.events.push(Event::Read(self.cfg.root.join(&path)));
            let few = addr.lines.is_some() && pdf.read.len() <= PDF_PICTURES;
            let (mut out, mut pictures) = (format!("== {path}, PDF of {} pages\n", pdf.pages), 0);
            for page in &pdf.read {
                let text = page.text.trim();
                let blank = text.len() < PDF_BLANK;
                let mut said = String::new();
                if (few || blank) && pictures < PDF_PICTURES {
                    let bytes = copy.picture(page.n)?;
                    if fits(reply, &bytes) {
                        pictures += 1;
                        said = ", see the picture".into();
                        let mime = "image/png";
                        reply.images.push(super::Image { mime, bytes });
                    }
                }
                if said.is_empty() && blank {
                    said = format!(", hardly any text: show {path}:{} has its picture", page.n);
                }
                let left = room.saturating_sub(out.len() + 80);
                if left < 200 && page.n > from {
                    let last = addr.lines.map_or(pdf.pages, |(_, to)| to.min(pdf.pages));
                    out.push_str(&format!("… {path}:{}-{last}\n", page.n));
                    return Ok(out);
                }
                out.push_str(&format!("page {}{said}\n", page.n));
                let cut = text.char_indices().map(|(i, _)| i).take_while(|i| *i <= left).last();
                match text.len() > left {
                    true => out.push_str(&format!(
                        "{}\n… cut; send show {path}:{} alone\n",
                        &text[..cut.unwrap_or(0)],
                        page.n
                    )),
                    false => out.push_str(&format!("{text}\n")),
                }
            }
            let last = pdf.read.last().map_or(from, |p| p.n);
            if last < pdf.pages.min(addr.lines.map_or(usize::MAX, |(_, to)| to)) {
                out.push_str(&format!("… {path}:{}-{}\n", last + 1, pdf.pages));
            }
            Ok(out)
        })())
    }

    fn show_one(
        &mut self,
        tree: &Tree,
        addr: &Addr,
        room: usize,
        among: usize,
        events: &mut Vec<Event>,
    ) -> Result<String, String> {
        if let Some(file) = self.kept(tree, addr) {
            let file = file?;
            let (a, b) = addr.lines.unwrap_or((1, usize::MAX));
            let b = b.min(file.len());
            if a > b.max(1) {
                return Err(format!("it has {} lines", file.len()));
            }
            let head = format!("== {}:{a}-{b} of {}\n", file.path, file.len());
            return Ok(head.clone() + &self.listing(&file, a, b, room.saturating_sub(head.len())));
        }
        // the reader's address decides; a bare word that is both a folder and a symbol is the folder
        let path = match tree.resolve(&addr.name) {
            Some(Found::File(path)) => path,
            Some(Found::Dir(dir)) => {
                if tree.is_hidden(&dir) {
                    return Err(tree.prohibited(&dir));
                }
                let text = folder(tree, &dir, room);
                events.push(Event::Step(format!("List {dir}")));
                return Ok(text);
            }
            Some(Found::Many(paths)) => return Ok(several(tree, &addr.name, &paths, room)),
            None if addr.symbol.is_none() && !addr.name.contains('/') => {
                return self.show_named(tree, &addr.name, room, among, events);
            }
            None => return Err(tree.missing(&addr.name)?),
        };
        let file = tree.load(&path)?;
        events.push(Event::Read(self.cfg.root.join(&path)));
        if let Some(name) = &addr.symbol {
            let hits = code::named(file.symbols(), name);
            if hits.is_empty() {
                let names: Vec<String> = (0..file.symbols().len()).map(|i| file.label(i)).collect();
                return Err(format!("no `{name}` there{}", close_names(name, &names)));
            }
            let mut out = String::new();
            for (i, &hit) in hits.iter().enumerate() {
                let left = room.saturating_sub(out.len()) / (hits.len() - i);
                out.push_str(&self.symbol(tree, &file, hit, left, among == 1 && hits.len() == 1));
            }
            return Ok(out);
        }
        let Some((a, b)) = addr.lines else {
            return Ok(self.whole(&file, room));
        };
        let b = b.min(file.len());
        if a > b {
            return Err(format!("it has {} lines", file.len()));
        }
        let within = code::enclosing(file.symbols(), a).map_or(String::new(), |i| {
            let s = &file.symbols()[i];
            if s.line >= a && s.end <= b {
                String::new()
            } else {
                format!(" in {} {}-{}", file.label(i), s.line, s.end)
            }
        });
        let head = format!("== {path}:{a}-{b} of {}{within}\n", file.len());
        Ok(self.stretch(&file, head, a, b, room))
    }

    /// Symbols of a name, wherever they are declared.
    fn show_named(
        &mut self,
        tree: &Tree,
        name: &str,
        room: usize,
        among: usize,
        events: &mut Vec<Event>,
    ) -> Result<String, String> {
        let mut found: Vec<(Shared, usize)> = Vec::new();
        for (file, hits) in tree.defining(name, &tree.list()) {
            let file = Arc::new(file);
            found.extend(hits.into_iter().map(|h| (file.clone(), h)));
        }
        // what a test declares is not what is meant while the code itself declares one
        if found.iter().any(|(f, h)| !f.is_test(f.symbols()[*h].line)) {
            found.retain(|(f, h)| !f.is_test(f.symbols()[*h].line));
        }
        let lines: usize = found
            .iter()
            .map(|(f, h)| f.symbols()[*h].end - f.symbols()[*h].line + 1)
            .sum();
        match found.as_slice() {
            [] => Err(format!("no file, folder or symbol by that name{}", like(tree, name))),
            [(file, hit)] => {
                events.push(Event::Read(self.cfg.root.join(&file.path)));
                Ok(self.symbol(tree, file, *hit, room, among == 1))
            }
            many if many.len() <= 4 && lines <= 80 => {
                let mut out = String::new();
                for (i, (file, hit)) in many.iter().enumerate() {
                    events.push(Event::Read(self.cfg.root.join(&file.path)));
                    let left = room.saturating_sub(out.len()) / (many.len() - i);
                    out.push_str(&self.symbol(tree, file, *hit, left, false));
                }
                Ok(out)
            }
            many => {
                let mut page = Page::new(room);
                page.line(&format!("== {name} is declared {} times", many.len()));
                for (i, (file, hit)) in many.iter().enumerate() {
                    let s = &file.symbols()[*hit];
                    let line = format!("{}:{}-{} {}", file.path, s.line, s.end, signature(file, s));
                    if !page.line(&line) {
                        page.text.push_str(&format!("… {} more\n", many.len() - i));
                        break;
                    }
                }
                Ok(page.text)
            }
        }
    }

    /// One symbol with its comment and, when it is all that was asked for, who uses it.
    fn symbol(&mut self, tree: &Tree, file: &File, hit: usize, room: usize, users: bool) -> String {
        let s = file.symbols()[hit].clone();
        let head = format!("== {}:{}-{} {}\n", file.path, s.doc, s.end, file.label(hit));
        // the code that would use it is not here
        let users = users && !tree.is_outside(&file.path);
        let mut used = if users {
            self.used_by(tree, file, &s)
        } else {
            String::new()
        };
        if users && s.kind != "impl" {
            // a type's methods are the usual next question
            for (i, block) in file
                .symbols()
                .iter()
                .enumerate()
                .filter(|(_, b)| b.kind == "impl" && b.name == s.name)
            {
                let of = file.symbols().iter().filter(|m| m.parent == Some(i));
                let list: Vec<String> = of.map(|m| format!("{} {}", m.line, m.name)).collect();
                if !list.is_empty() {
                    let head = clip(file.line(block.line).trim().trim_end_matches('{').trim_end(), 80);
                    used.push_str(&format!(
                        "{}-{} {head}: {}\n",
                        block.line,
                        block.end,
                        some(&list, room / 60)
                    ));
                }
            }
        }
        let left = room.saturating_sub(used.len());
        let size = file.span(s.doc, s.end).len();
        let members: Vec<usize> = (0..file.symbols().len())
            .filter(|&i| file.symbols()[i].parent == Some(hit))
            .collect();
        let text = if size > left && members.len() > 2 {
            // too long to show whole: its own lines up to the first member, then what it holds
            let first = file.symbols()[members[0]].doc.max(s.line + 1);
            let mut text = head + &self.listing(file, s.doc, first - 1, left / 3);
            text.push_str(&outline(file, &members, left.saturating_sub(text.len())));
            text
        } else {
            self.stretch(file, head, s.doc, s.end, left)
        };
        text + &used
    }

    /// `used by: a.rs run:12, b.rs go:40 …`, code before tests; empty for a name too common to tell anything.
    fn used_by(&self, tree: &Tree, file: &File, s: &Symbol) -> String {
        if s.name.len() < 3 || !file.lang.is_code() || matches!(s.kind, "mod" | "impl") {
            return String::new();
        }
        // a name in another language is another thing
        let same: Vec<String> = tree
            .list()
            .iter()
            .filter(|p| Lang::of(p) == file.lang)
            .cloned()
            .collect();
        let owner = s
            .parent
            .map(|p| &file.symbols()[p])
            .filter(|p| !matches!(p.kind, "mod" | "fn" | "def" | "function" | "func"));
        let owner = owner.map(|p| p.name.as_str());
        let mut uses = uses(tree, &s.name, owner, &same);
        let all = uses.len();
        uses.retain(|u| u.is_of(owner, &s.name));
        let unsure = if EVERYDAY.contains(&s.name.as_str()) {
            all - uses.len()
        } else {
            0
        };
        let own = |u: &Use| u.path == file.path && (s.doc..=s.end).contains(&u.line);
        let code: Vec<&Use> = uses.iter().filter(|u| u.kind == UseKind::Code && !own(u)).collect();
        let tests = uses.iter().filter(|u| u.kind == UseKind::Test && !own(u)).count();
        if code.len() + tests == 0 && unsure > 0 {
            return format!("{unsure} lines have `{}`, a name many types use: refs {0}\n", s.name);
        }
        if code.len() + tests == 0 {
            return "used by nothing else here\n".into();
        }
        if code.len() > 60 {
            return format!("used {} times in code: refs {}\n", code.len(), s.name);
        }
        let mut places: Vec<String> = Vec::new();
        for u in &code {
            let within = if u.within.is_empty() {
                String::new()
            } else {
                format!(" {}", u.within)
            };
            places.push(if u.path == file.path {
                format!("{}{within}", u.line)
            } else {
                format!("{}:{}{within}", u.path, u.line)
            });
        }
        let mut line = format!(
            "used by {}",
            if places.is_empty() {
                "no code".into()
            } else {
                some(&places, 6)
            }
        );
        if tests > 0 {
            line.push_str(&format!("; {tests} in tests"));
        }
        if unsure > 0 {
            line.push_str(&format!(
                "; {unsure} more lines have `{}`, perhaps another type's",
                s.name
            ));
        }
        line.push('\n');
        line
    }

    /// A whole file when it fits, else its outline.
    fn whole(&mut self, file: &File, room: usize) -> String {
        let n = file.len();
        if n == 0 {
            return format!("== {} is empty\n", file.path);
        }
        let head = format!("== {} {n} lines\n", file.path);
        // a lockfile or a data file has long lines that are cut, so its size does not count against it
        let size: usize = (1..=n).map(|i| file.line(i).len().min(WIDE) + 1).sum();
        if size + head.len() <= room.min(WHOLE_CAP) || file.symbols().len() < 3 {
            return self.stretch(file, head, 1, n, room);
        }
        let all: Vec<usize> = (0..file.symbols().len())
            .filter(|&i| file.symbols()[i].parent.is_none())
            .collect();
        let head = format!(
            "== {} {n} lines, too long to send whole: its outline (for text, show PATH:A-B or PATH#name)\n",
            file.path
        );
        let left = room.saturating_sub(head.len());
        head + &outline(file, &all, left)
    }

    /// Lines of a file under a header, or a pointer to unchanged spans already sent recently.
    fn stretch(&mut self, file: &File, head: String, a: usize, b: usize, room: usize) -> String {
        if !self.measuring && b + 1 >= a + REPEAT {
            let hash = self.state.keep(&file.text);
            let told = (hash.clone(), a, b);
            let mut overlaps: Vec<(usize, usize, u64)> = self
                .recent
                .get(&(file.path.clone(), hash))
                .into_iter()
                .flatten()
                .filter(|(_, _, call)| *call < self.call && call + RECENT >= self.call)
                .filter_map(|&(x, y, call)| {
                    let lo = x.max(a);
                    let hi = y.min(b);
                    (lo <= hi).then_some((lo, hi, call))
                })
                .collect();
            if !overlaps.is_empty() {
                overlaps.sort_by_key(|&(lo, hi, _)| (lo, hi));
                let mut merged: Vec<(usize, usize, u64)> = Vec::new();
                for (lo, hi, call) in overlaps {
                    match merged.last_mut() {
                        Some((_, end, last_call)) if lo <= *end + 1 => {
                            *end = (*end).max(hi);
                            *last_call = (*last_call).max(call);
                        }
                        _ => merged.push((lo, hi, call)),
                    }
                }
                if let [(lo, hi, call)] = merged.as_slice()
                    && *lo == a
                    && *hi == b
                {
                    if self.told.insert(told.clone()) {
                        let ago = self.call - *call;
                        return format!(
                            "{} — unchanged since you were shown it {ago} call{} ago; ask again to have it anyway\n",
                            head.trim_end(),
                            if ago == 1 { "" } else { "s" }
                        );
                    }
                    self.told.remove(&told);
                } else if merged.iter().any(|&(lo, hi, _)| hi + 1 >= lo + REPEAT) {
                    if self.told.insert(told.clone()) {
                        let mut out = head;
                        let mut cur = a;
                        for (lo, hi, _) in merged {
                            if hi + 1 < lo + REPEAT {
                                continue;
                            }
                            if cur < lo {
                                let left = room.saturating_sub(out.len());
                                out.push_str(&self.listing(file, cur, lo - 1, left));
                            }
                            out.push_str(&format!("… {}:{lo}-{hi} unchanged (shown earlier)\n", file.path));
                            cur = hi + 1;
                        }
                        if cur <= b {
                            let left = room.saturating_sub(out.len());
                            out.push_str(&self.listing(file, cur, b, left));
                        }
                        return out;
                    }
                    self.told.remove(&told);
                }
            }
        }
        let left = room.saturating_sub(head.len());
        head + &self.listing(file, a, b, left)
    }

    /// Clean source lines without per-line numbers. Records them as shown, so line-based edits stay anchored. What
    /// does not fit is named.
    pub(super) fn listing(&mut self, file: &File, a: usize, b: usize, room: usize) -> String {
        let mut page = Page::new(room.max(200));
        let mut last = a;
        for n in a..=b {
            let line = file.line(n);
            let fits = if line.is_empty() {
                page.line("")
            } else {
                page.line(&clip(line, WIDE))
            };
            if !fits {
                break;
            }
            last = n;
        }
        if !self.measuring && !file.path.starts_with('@') {
            self.state.shown(&file.path, &file.text, a, last);
            let hash = self.state.keep(&file.text);
            self.recent
                .entry((file.path.clone(), hash))
                .or_default()
                .push((a, last, self.call));
        }
        if last < b {
            page.text.push_str(&format!("… {}:{}-{b}\n", file.path, last + 1));
        }
        page.text
    }

    pub(super) fn find(&mut self, tree: &Tree, step: &Step, share: usize) -> Result<String, String> {
        let Step::Find {
            query,
            paths,
            whole,
            regex,
            ignore_case,
            word,
            show,
        } = step
        else {
            return Err("not a search".into());
        };
        let mut query = query.clone();
        let mut logs: Vec<File> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for p in paths {
            match self.kept(tree, &Addr::parse(p)) {
                Some(file) => logs.push(file?),
                None => names.push(p.clone()),
            }
        }
        let scope = match tree.scope(&names) {
            _ if !logs.is_empty() && names.is_empty() => Vec::new(),
            Ok(scope) => scope,
            // `find error in parser`: the words after ` in ` were part of the text
            Err(_)
                if !*regex
                    && whole.contains(" in ")
                    && !whole.starts_with(['"', '\'', '`'])
                    && !names.iter().any(|n| n.contains(['/', '.'])) =>
            {
                query = whole.clone();
                tree.list().to_vec()
            }
            Err(why) => return Err(why),
        };
        let mut tries: Vec<(Result<Regex, regex::Error>, &str)> = Vec::new();
        let build = |pattern: &str, loose: bool| {
            let pattern = if *word {
                format!(r"\b(?:{pattern})\b")
            } else {
                pattern.to_string()
            };
            // case is folded for ASCII only: the tables for all of Unicode are not built in
            RegexBuilder::new(&pattern)
                .case_insensitive(loose)
                .unicode(!loose)
                .multi_line(true)
                .build()
        };
        let plain = regex::escape(&query);
        if *regex {
            tries.push((build(&query, *ignore_case), ""));
            tries.push((build(&plain, *ignore_case), " as plain text"));
            tries.push((build(&query, true), " in any case"));
        } else {
            tries.push((build(&plain, *ignore_case), ""));
            if query.contains(['|', '*', '\\', '[', '^', '$', '+', '?']) {
                tries.push((build(&query, *ignore_case), " as a pattern"));
            }
            // `fn go(|go(` is no pattern, but it is plain what it asks for
            if query.contains('|') {
                let parts = query.split('|').map(str::trim).filter(|p| !p.is_empty());
                let any: Vec<String> = parts.map(regex::escape).collect();
                tries.push((build(&any.join("|"), *ignore_case), ", any of them"));
            }
            tries.push((build(&plain, true), " in any case"));
            if let Some(loose) = loosely(&query) {
                tries.push((build(&loose, true), " with its words joined any way"));
            }
        }
        // grep's way to write `|`: right after the text as it stands
        if query.contains(r"\|") {
            tries.insert(1, (build(&query.replace(r"\|", "|"), *ignore_case), " as a pattern"));
        }
        let mut wrong = None;
        let mut hits: Vec<(File, Vec<usize>)> = Vec::new();
        let mut how = "";
        for (re, note) in tries {
            let re = match re {
                Ok(re) => re,
                Err(e) => {
                    wrong.get_or_insert(e.to_string().lines().last().unwrap_or("a bad pattern").to_string());
                    continue;
                }
            };
            hits = tree.grep(&re, &scope);
            for log in &logs {
                let at: Vec<usize> = re.find_iter(log.text.as_bytes()).map(|m| m.start()).collect();
                if !at.is_empty() {
                    hits.push((File::new(&log.path, log.text.clone()), at));
                }
            }
            if !hits.is_empty() {
                how = note;
                break;
            }
        }
        if hits.is_empty() {
            let named: Vec<String> = match query.trim() {
                q if q.len() > 1 && !q.contains(char::is_whitespace) => {
                    let q = q.to_lowercase();
                    scope
                        .iter()
                        .filter(|f| f.to_lowercase().contains(&q))
                        .cloned()
                        .collect()
                }
                _ => Vec::new(),
            };
            let place = if paths.is_empty() {
                String::new()
            } else {
                format!(" in {}", paths.join(" "))
            };
            let files = match scope.len() + logs.len() {
                1 => "1 file".to_string(),
                n => format!("{n} files"),
            };
            return Ok(match (named.is_empty(), wrong) {
                (false, _) => format!(
                    "== find {query}{place}: in no text, but these paths have it\n{}\n",
                    some(&named, 20)
                ),
                (_, Some(why)) => format!("== find {query}{place}: nothing in {files} (as a pattern: {why})\n"),
                _ => format!("== find {query}{place}: nothing in {files}\n"),
            });
        }
        let mut found: Vec<Hits> = hits.into_iter().map(|(file, at)| Hits::new(file, at, &query)).collect();
        found.sort_by_key(|h| h.rank); // stable: paths stay in order within a rank
        let total: usize = found.iter().map(|h| h.lines.len()).sum();
        let head = format!(
            "== find {query}{how}: {total} line{} in {} file{}\n",
            if total == 1 { "" } else { "s" },
            found.len(),
            if found.len() == 1 { "" } else { "s" }
        );
        let room = share.saturating_sub(head.len());
        let body = if *show {
            self.found_whole(&found, room)
        } else {
            self.found_lines(&found, total, room)
        };
        Ok(head + &body)
    }

    /// The function around each hit, each once.
    fn found_whole(&mut self, found: &[Hits], room: usize) -> String {
        let mut blocks: Vec<(usize, usize, usize, String)> = Vec::new();
        for (f, h) in found.iter().enumerate() {
            for &n in &h.lines {
                if blocks.iter().any(|(g, a, b, _)| *g == f && (*a..=*b).contains(&n)) {
                    continue;
                }
                let around = code::enclosing(h.file.symbols(), n).map(|i| (&h.file.symbols()[i], h.file.label(i)));
                let (a, b, label) = match around {
                    Some((s, name)) if s.end - s.doc <= LONG => (s.doc, s.end, format!(" {name}")),
                    // a long one is shown near the hit only
                    Some((s, name)) => (
                        n.saturating_sub(NEAR).max(s.doc),
                        (n + NEAR).min(s.end),
                        format!(" in {name} {}-{}", s.line, s.end),
                    ),
                    None => (n.saturating_sub(3).max(1), (n + 3).min(h.file.len()), String::new()),
                };
                match blocks.last_mut() {
                    Some((g, _, end, _)) if *g == f && a <= *end + 1 => *end = b.max(*end),
                    _ => blocks.push((f, a, b, label)),
                }
            }
        }
        let mut out = String::new();
        for (i, (f, a, b, label)) in blocks.iter().enumerate() {
            let file = &found[*f].file;
            let left = room.saturating_sub(out.len());
            if left < 300 {
                let rest: Vec<String> = blocks[i..]
                    .iter()
                    .map(|(f, a, b, _)| format!("{}:{a}-{b}", found[*f].file.path))
                    .collect();
                out.push_str(&format!("… {}\n", some(&rest, 12)));
                break;
            }
            let share = (left / (blocks.len() - i)).max(left / 3);
            out.push_str(&self.stretch(file, format!("== {}:{a}-{b}{label}\n", file.path), *a, *b, share));
        }
        out
    }

    /// Hits by file and by the symbol they are in. Few hits come with the lines around them.
    fn found_lines(&mut self, found: &[Hits], total: usize, room: usize) -> String {
        let around = if total <= 3 {
            3
        } else if total <= 8 {
            1
        } else {
            0
        };
        // each file gets a few lines before any gets all of them
        let size = |h: &Hits, n: usize| -> usize {
            h.file.path.len()
                + 60
                + h.lines
                    .iter()
                    .take(n)
                    .map(|&l| h.file.line(l).trim().len().min(200) + 40)
                    .sum::<usize>()
        };
        let cap = [usize::MAX, 12, 5, 2]
            .into_iter()
            .find(|&n| found.iter().map(|h| size(h, n)).sum::<usize>() * (1 + around) < room)
            .unwrap_or(2);
        let mut out = String::new();
        for (i, h) in found.iter().enumerate() {
            if out.len() + size(h, cap.min(4)) + 200 > room {
                let rest: Vec<String> = found[i..]
                    .iter()
                    .map(|h| format!("{} {}", h.file.path, h.lines.len()))
                    .collect();
                out.push_str(&format!("… lines in {} more files: {}\n", rest.len(), some(&rest, 30)));
                break;
            }
            out.push_str(&format!("{}\n", h.file.path));
            let (mut within, mut upto, mut shown) = (None, 0, 0);
            for &n in &h.lines {
                if shown == cap {
                    break;
                }
                shown += 1;
                if n <= upto {
                    continue;
                }
                let at = code::enclosing(h.file.symbols(), n);
                if at != within
                    && let Some(s) = at.map(|i| &h.file.symbols()[i])
                    && s.line != n
                {
                    out.push_str(&format!(
                        "  in {} {}-{}\n",
                        h.file.label(at.unwrap_or(0)),
                        s.line,
                        s.end
                    ));
                }
                within = at;
                let from = n.saturating_sub(around).max(upto + 1);
                upto = (n + around).min(h.file.len());
                for l in from..=upto {
                    let text = h.file.line(l);
                    if text.trim().is_empty() {
                        continue;
                    }
                    out.push_str(&format!(
                        "{l} {}\n",
                        if around > 0 {
                            clip(text, WIDE)
                        } else {
                            clip(text.trim(), 200)
                        }
                    ));
                }
                if self.measuring {
                    continue;
                }
                if around > 0 && !h.file.path.starts_with('@') {
                    self.state.shown(&h.file.path, &h.file.text, from, upto);
                } else if !h.file.path.starts_with('@') && h.file.line(n).chars().count() <= 200 {
                    self.state.shown(&h.file.path, &h.file.text, n, n);
                }
            }
            if shown < h.lines.len() {
                let rest: Vec<String> = h.lines[shown..].iter().map(usize::to_string).collect();
                out.push_str(&format!("  … also on {}\n", some(&rest, 24)));
            }
        }
        out
    }

    /// Where a name is declared and everything that uses it, by the symbol the use is in.
    pub(super) fn refs(&mut self, tree: &Tree, name: &str, paths: &[String], share: usize) -> Result<String, String> {
        let addr = Addr::parse(name);
        let name = addr.symbol.unwrap_or(addr.name);
        let list = tree.scope(paths)?;
        let last = name
            .rsplit(['.', ':'])
            .next()
            .unwrap_or(&name)
            .trim_end_matches("()")
            .to_string();
        let declared = tree.defining(&name, &tree.list());
        // `Type::go`: what is likely another type's `go` is only counted
        let owner = name
            .trim_end_matches("()")
            .strip_suffix(&last)
            .map(|o| o.trim_end_matches(['.', ':']));
        let owner = owner
            .filter(|o| !o.is_empty())
            .map(|o| o.rsplit(['.', ':']).next().unwrap_or(o));
        let mut uses = uses(tree, &last, owner, &list);
        let all = uses.len();
        if owner.is_some() && uses.iter().any(|u| u.is_of(owner, &last)) {
            uses.retain(|u| u.is_of(owner, &last));
        }
        let unsure = all - uses.len();
        if declared.is_empty() && uses.is_empty() {
            return Err(format!("nothing here has that name{}", like(tree, &name)));
        }
        // a name used everywhere is mostly other things of that name
        let common = uses.iter().filter(|u| u.kind == UseKind::Code).count() > 80;
        let mut page = Page::new(if common { share.min(4 << 10) } else { share });
        page.line(&format!("== refs {name}"));
        let places: Vec<(&File, &Symbol)> = declared
            .iter()
            .flat_map(|(f, hits)| hits.iter().map(move |&h| (f, &f.symbols()[h])))
            .collect();
        for (file, s) in places.iter().take(8) {
            page.line(&format!(
                "declared {}:{}-{} {}",
                file.path,
                s.line,
                s.end,
                signature(file, s)
            ));
        }
        if places.len() > 8 {
            page.line(&format!(
                "… declared in {} more places; name its type, as in Type::{last}",
                places.len() - 8
            ));
        }
        let of = |kind: UseKind| -> Vec<&Use> { uses.iter().filter(|u| u.kind == kind).collect() };
        let code = of(UseKind::Code);
        if code.is_empty() {
            page.line("no code uses it");
        }
        let mut path = "";
        for (i, u) in code.iter().enumerate() {
            let head = if u.path == path {
                String::new()
            } else {
                format!("{}\n", u.path)
            };
            path = &u.path;
            let within = if u.within.is_empty() {
                String::new()
            } else {
                format!(" · {}", u.within)
            };
            let line = format!("{head}{} {}{within}", u.line, clip(u.text.trim(), 160));
            // room is kept for the summary of what is left out and for the tests
            if !page.fits(line.len() + 500) {
                let mut by: BTreeMap<&str, usize> = BTreeMap::new();
                for u in &code[i..] {
                    *by.entry(&u.path).or_default() += 1;
                }
                let rest: Vec<String> = by.iter().map(|(p, n)| format!("{p} {n}")).collect();
                page.line(&format!("… {} more uses: {}", code.len() - i, some(&rest, 6)));
                break;
            }
            page.line(&line);
        }
        for (kind, what) in [(UseKind::Test, "tests"), (UseKind::Text, "strings, comments and docs")] {
            let mut by: BTreeMap<&str, Vec<String>> = BTreeMap::new();
            for u in of(kind) {
                let names = by.entry(&u.path).or_default();
                let name = if u.within.is_empty() || kind == UseKind::Text {
                    u.line.to_string()
                } else {
                    u.within.clone()
                };
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            if by.is_empty() {
                continue;
            }
            let rest: Vec<String> = by
                .iter()
                .map(|(p, names)| format!("{p} ({})", some(names, 6)))
                .collect();
            let mut n = rest.len().min(8);
            while n > 0 && !page.line(&format!("{what}: {}", some(&rest, n))) {
                n -= 1;
            }
        }
        if unsure > 0 {
            page.line(&format!(
                "{unsure} more lines have `{last}`, perhaps another type's: refs {last}"
            ));
        }
        Ok(page.text)
    }

    /// What differs from the last commit, new files included, with the numbers its lines have now.
    pub(super) fn diff(&mut self, tree: &Tree, share: usize) -> Result<String, String> {
        let git = |args: &[&str]| crate::snapshot::git_raw(&self.cfg.root, args);
        let names = |out: Vec<u8>| -> Vec<String> {
            out.split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect()
        };
        let born = git(&["rev-parse", "--verify", "-q", "HEAD"]).is_ok();
        let mut changed = match born {
            true => names(git(&[
                "diff",
                "--name-only",
                "--no-renames",
                "--relative",
                "-z",
                "HEAD",
            ])?),
            false => names(git(&["ls-files", "-z"])?),
        };
        changed.extend(names(git(&["ls-files", "-z", "--others", "--exclude-standard"])?));
        changed.retain(|p| !tree.is_hidden(p));
        changed.sort();
        changed.dedup();
        if changed.is_empty() {
            return Ok("== diff: nothing differs from the last commit\n".into());
        }
        let mut out = String::new();
        let mut views = Vec::new();
        for (i, path) in changed.iter().enumerate() {
            let left = share.saturating_sub(out.len());
            if left < 300 || i >= 80 {
                out.push_str(&format!("… also changed: {}\n", some(&changed[i..], 20)));
                break;
            }
            let before = git(&["show", &format!("HEAD:./{path}")]).ok().filter(|_| born);
            let after = tree.load(path).ok();
            let gone = after.is_none() && std::fs::symlink_metadata(self.cfg.root.join(path)).is_err();
            let (old, new) = (
                before.as_ref().map(|b| String::from_utf8_lossy(b).into_owned()),
                after.as_ref(),
            );
            let Some(new) = new else {
                out.push_str(&format!(
                    "== {} {path}\n",
                    if gone { "diff: deleted" } else { "changed, not text:" }
                ));
                continue;
            };
            let room = (left / (changed.len() - i)).max(left / 3);
            let r = super::edit::compared(old.as_deref().unwrap_or(""), &new.text, room);
            let state = if old.is_none() { "new" } else { "changed" };
            out.push_str(&format!("== {state} {path} +{} -{}\n", r.added, r.removed));
            if old.is_none() {
                continue; // its lines are all new: `show` has them
            }
            out.push_str(&r.hunks);
            views.extend(r.shown.iter().map(|&(a, b)| (new.clone(), a, b)));
        }
        for (file, a, b) in views {
            self.state.shown(&file.path, &file.text, a, b);
        }
        Ok(out)
    }
}

/// The lines of one file a search hit, and where the file belongs in the answer.
struct Hits {
    file: File,
    lines: Vec<usize>,
    /// 0 declares what was looked for, 1 code, 2 tests, 3 docs and data.
    rank: u8,
}

impl Hits {
    fn new(file: File, at: Vec<usize>, query: &str) -> Self {
        let mut lines: Vec<usize> = at.iter().map(|&o| file.line_at(o)).collect();
        lines.dedup();
        let rank = if tree::is_test_path(&file.path) {
            2
        } else if !file.lang.is_code() {
            3
        } else if file
            .symbols()
            .iter()
            .any(|s| s.name == query && lines.binary_search(&s.line).is_ok())
        {
            0
        } else {
            1
        };
        Self { file, lines, rank }
    }
}

/// Files, then symbols, whose names are like one that was not found. Reads every source file, which a wasted round
/// trip is worth.
pub(super) fn like(tree: &Tree, name: &str) -> String {
    let files = tree.nearest(name);
    if !files.is_empty() {
        return files;
    }
    let names = tree.scan(&tree.list(), |path, bytes| {
        if !Lang::of(path).is_code() {
            return None;
        }
        let file = File::new(path, String::from_utf8(bytes.to_vec()).ok()?);
        Some((0..file.symbols().len()).map(|i| file.label(i)).collect::<Vec<_>>())
    });
    close_names(name, &names.into_iter().flatten().collect::<Vec<_>>())
}

/// `max retry count` as a pattern for `max_retry_count`, `maxRetryCount` and `MAX-RETRY-COUNT`.
fn loosely(query: &str) -> Option<String> {
    let mut words: Vec<String> = vec![String::new()];
    let mut small = false;
    for c in query.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && small) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words.last_mut()?.push(c);
        }
        small = c.is_lowercase();
    }
    words.retain(|w| !w.is_empty());
    (words.len() > 1).then(|| {
        words
            .iter()
            .map(|w| regex::escape(w))
            .collect::<Vec<_>>()
            .join(r"[\W_]{0,3}")
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UseKind {
    Code,
    Test,
    Text,
}

/// Methods the languages' own types have: `x.find()` says nothing about whose `find` it is, whatever types the file
/// knows.
const EVERYDAY: [&str; 40] = [
    "add", "append", "call", "clear", "clone", "close", "contains", "count", "extend", "filter", "find", "get",
    "index", "insert", "items", "iter", "join", "keys", "len", "lines", "map", "max", "min", "next", "open", "parse",
    "pop", "push", "read", "remove", "replace", "run", "send", "set", "size", "split", "take", "trim", "values",
    "write",
];

struct Use {
    path: String,
    line: usize,
    text: String,
    /// The symbol the use is in.
    within: String,
    kind: UseKind,
    /// Written after a dot: a method or a member.
    dotted: bool,
    /// The file names the type asked about, or declares it.
    near: bool,
    /// The file could mean it by the name alone: it declares it, imports it, or its language does not say.
    bound: bool,
}

impl Use {
    /// Whether this is likely a use of `owner`'s `name`, or of the free `name` when there is no owner. A name alone
    /// says little of a method: `x.open()` is a use of `Store::open` only in a file that knows `Store`.
    fn is_of(&self, owner: Option<&str>, name: &str) -> bool {
        let rust = Lang::of(&self.path) == Lang::Rust;
        match owner {
            None => !(rust && self.dotted) && (self.bound || self.dotted || self.text.contains(&format!("::{name}"))),
            Some(owner) => {
                let path =
                    |o: &str| self.text.contains(&format!("{o}::{name}")) || self.text.contains(&format!("{o}.{name}"));
                path(owner)
                    || self.near && (self.dotted || !rust)
                    || self.within.starts_with(owner) && ["Self", "self", "this", "cls"].into_iter().any(path)
            }
        }
    }
}

/// Every line that has `name` as a word, except the one that declares it.
fn uses(tree: &Tree, name: &str, owner: Option<&str>, paths: &[String]) -> Vec<Use> {
    let re = tree::word(name);
    let everyday = EVERYDAY.contains(&name);
    let owner = owner.map(tree::word);
    // a Rust or Python file has to import a name of another one, or say where it is from
    let word = regex::escape(name);
    let imports = (
        Regex::new(&format!(r"(?-u:\buse\s[^;]*(\b{word}\b|\*))")).ok(),
        Regex::new(&format!(r"(?-u:\bimport\s[^\n(]*(\([^)]*)?(\b{word}\b|\*))")).ok(),
    );
    let per_file = tree.scan(paths, |path, bytes| {
        let first = re.find(bytes)?.start();
        let file = File::new(path, String::from_utf8(bytes.to_vec()).ok()?);
        let near = !everyday && owner.as_ref().is_some_and(|o| o.is_match(file.text.as_bytes()));
        let import = match file.lang {
            Lang::Rust => &imports.0,
            Lang::Python => &imports.1,
            _ => &None,
        };
        let bound = import.as_ref().is_none_or(|re| re.is_match(bytes))
            || file.symbols().iter().any(|s| s.name == name && s.parent.is_none());
        let mut out: Vec<Use> = Vec::new();
        for m in re.find_iter(&file.text.as_bytes()[first..]) {
            let at = first + m.start();
            let line = file.line_at(at);
            let real = file.lang.is_code() && file.masked().get(at).is_some_and(|b| *b != b' ');
            let dotted = file.text[..at].trim_end().ends_with('.');
            if let Some(last) = out.last_mut().filter(|u| u.line == line) {
                last.dotted &= dotted;
                if real && last.kind == UseKind::Text {
                    last.kind = if file.is_test(line) {
                        UseKind::Test
                    } else {
                        UseKind::Code
                    };
                }
                continue;
            }
            let at = code::enclosing(file.symbols(), line);
            if at.is_some_and(|i| file.symbols()[i].line == line && file.symbols()[i].name == name) {
                continue;
            }
            out.push(Use {
                path: path.into(),
                line,
                text: file.line(line).to_string(),
                within: at
                    .filter(|&i| file.symbols()[i].kind != "mod")
                    .map_or(String::new(), |i| file.label(i)),
                kind: match (real, file.lang.is_code() && file.is_test(line)) {
                    (false, _) => UseKind::Text,
                    (_, true) => UseKind::Test,
                    _ => UseKind::Code,
                },
                dotted,
                near,
                bound,
            });
        }
        Some(out)
    });
    per_file.into_iter().flatten().collect()
}

/// A declaration as its source writes it, on one line and without its body.
fn signature(file: &File, s: &Symbol) -> String {
    if s.kind == "const" {
        let line = file.line(s.line).trim();
        let line = if s.end > s.line {
            line.split_once(" = ").map_or(line, |(name, _)| name)
        } else {
            line
        };
        return clip(line, 120);
    }
    let mut text = String::new();
    for n in s.line..=s.end.min(s.line + 12) {
        let line = file.line(n).trim();
        if !text.is_empty() && !text.ends_with('(') && !line.starts_with(')') {
            text.push(' ');
        }
        text.push_str(line);
        if !text.trim_end().ends_with(['(', ',', '<', '[']) {
            let opened = text.matches('(').count() > text.matches(')').count();
            if !opened {
                break;
            }
        }
    }
    let text = text.trim_end().trim_end_matches('{').trim_end();
    clip(&text.replace(",)", ")"), 200)
}

/// Symbols by line range, members under the type that holds them, tests counted instead of listed.
fn outline(file: &File, top: &[usize], room: usize) -> String {
    let symbols = file.symbols();
    // functions inside functions are detail; everything else that has members is opened when there is room
    let holds = |i: usize| !matches!(symbols[i].kind, "fn" | "def" | "function" | "func" | "method" | "const");
    let is_tests = |i: usize| symbols[i].kind == "mod" && symbols[i].name.starts_with("test");
    let row = |i: usize, depth: usize| -> String {
        let s = &symbols[i];
        if is_tests(i) {
            let tests = symbols.iter().filter(|t| t.parent == Some(i)).count();
            return format!(
                "{}{}-{} mod {}, {tests} items",
                " ".repeat(depth),
                s.line,
                s.end,
                s.name
            );
        }
        let text = if file.lang.is_code() {
            signature(file, s)
        } else {
            clip(file.line(s.line).trim(), 120)
        };
        if s.end == s.line {
            format!("{}{} {text}", " ".repeat(depth), s.line)
        } else {
            format!("{}{}-{} {text}", " ".repeat(depth), s.line, s.end)
        }
    };
    let members = |i: usize| (0..symbols.len()).filter(move |&m| symbols[m].parent == Some(i));
    // three ways to say it, the fullest first: every member on a line, members by name only, no members
    let (mut full, mut names, mut plain) = (Vec::new(), Vec::new(), Vec::new());
    let mut at = 0;
    while at < top.len() {
        let i = top[at];
        // `mod a;` lines, which only name other files, share one
        let mods = top[at..]
            .iter()
            .take_while(|&&m| symbols[m].kind == "mod" && symbols[m].end == symbols[m].line);
        let mods: Vec<&Symbol> = mods.map(|&m| &symbols[m]).collect();
        if let [first, .., last] = mods.as_slice() {
            let list: Vec<&str> = mods.iter().map(|m| m.name.as_str()).collect();
            let line = format!("{}-{} mod {}", first.line, last.line, list.join(", "));
            for rows in [&mut full, &mut names, &mut plain] {
                rows.push(line.clone());
            }
            at += mods.len();
            continue;
        }
        at += 1;
        for rows in [&mut full, &mut names, &mut plain] {
            rows.push(row(i, 0));
        }
        if !holds(i) || is_tests(i) {
            continue;
        }
        let list: Vec<String> = members(i)
            .map(|m| format!("{} {}", symbols[m].line, symbols[m].name))
            .collect();
        if !list.is_empty() {
            names.push(format!(" {}", list.join(", ")));
        }
        let mut todo: Vec<(usize, usize)> = members(i).map(|m| (m, 1)).collect();
        todo.reverse();
        while let Some((m, depth)) = todo.pop() {
            full.push(row(m, depth));
            if holds(m) && !is_tests(m) {
                let from = todo.len();
                todo.extend(members(m).map(|n| (n, depth + 1)));
                todo[from..].reverse();
            }
        }
    }
    let size = |rows: &[String]| rows.iter().map(|r| r.len() + 1).sum::<usize>();
    let short = |rows: &[String]| -> Vec<String> {
        rows.iter()
            .map(|r| {
                if r.contains(", ") && !r.contains('(') {
                    r.clone()
                } else {
                    clip(r, 80)
                }
            })
            .collect()
    };
    let goal = room.min(OUTLINE);
    let mut ways = vec![
        full.clone(),
        short(&full),
        names.clone(),
        short(&names),
        plain.clone(),
        short(&plain),
    ];
    let least = ways.len() - 1;
    let pick = ways.iter().position(|w| size(w) < goal).unwrap_or(least);
    let rows = ways.swap_remove(pick);
    let mut page = Page::new(room);
    for (i, r) in rows.iter().enumerate() {
        if !page.line(r) {
            page.text
                .push_str(&format!("… {} more; find a name in {}\n", rows.len() - i, file.path));
            break;
        }
    }
    page.text
}

/// The first line that says what a file is for.
fn purpose(text: &str, lang: Lang) -> String {
    for line in text.lines().take(12) {
        let line = line.trim();
        if line.is_empty() || line.starts_with("#!") || line.starts_with("---") || line.starts_with("<!") {
            continue;
        }
        let said = match lang {
            Lang::Markdown if line.starts_with('#') => {
                return format!(" — {}", clip(line.trim_start_matches('#').trim(), 90));
            }
            Lang::Markdown => line,
            Lang::Python => match line.strip_prefix("\"\"\"").or(line.strip_prefix('#')) {
                Some(said) => said.trim_end_matches("\"\"\""),
                None => return String::new(),
            },
            Lang::Shell | Lang::Toml | Lang::Yaml | Lang::Ruby => match line.strip_prefix('#') {
                Some(said) => said,
                None => return String::new(),
            },
            _ => match line
                .strip_prefix("//!")
                .or(line.strip_prefix("//"))
                .or(line.strip_prefix("/*"))
            {
                Some(said) => said.trim_start_matches(['*', '/']).trim_end_matches("*/"),
                None => return String::new(),
            },
        };
        let said = said.trim();
        if said.len() > 8 {
            return format!(" — {}", clip(said, 90));
        }
    }
    String::new()
}

/// A folder's files with their size and purpose, and its folders with what they hold.
fn folder(tree: &Tree, dir: &str, room: usize) -> String {
    let prefix = if dir == "." { String::new() } else { format!("{dir}/") };
    let paths = tree.scope(&[dir.to_string()]).unwrap_or_default();
    let mut lines: BTreeMap<String, (usize, String)> = BTreeMap::new();
    if paths.len() <= 4000 {
        let read = tree.scan(&paths, |path, bytes| {
            let n =
                bytes.iter().filter(|b| **b == b'\n').count() + usize::from(bytes.last().is_some_and(|b| *b != b'\n'));
            let near = !path[prefix.len().min(path.len())..].contains('/');
            let said = if near {
                purpose(
                    &String::from_utf8_lossy(&bytes[..bytes.len().min(2000)]),
                    Lang::of(path),
                )
            } else {
                String::new()
            };
            Some((path.to_string(), (n, said)))
        });
        lines.extend(read);
    }
    let files_of = |n: usize| {
        if n == 1 {
            "1 file".to_string()
        } else {
            format!("{n} files")
        }
    };
    let count = |p: &str| lines.get(p).map_or(String::new(), |(n, _)| format!(" {n}"));
    let mut files: Vec<&String> = Vec::new();
    let mut dirs: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for p in &paths {
        match p[prefix.len().min(p.len())..].split_once('/') {
            Some((d, _)) => dirs.entry(d).or_default().push(p),
            None => files.push(p),
        }
    }
    let sum = |of: &[&String]| of.iter().filter_map(|p| lines.get(*p)).map(|(n, _)| n).sum::<usize>();
    let all: usize = lines.values().map(|(n, _)| n).sum();
    let mut page = Page::new(room);
    page.line(&format!(
        "== {dir}/ {}{}",
        files_of(paths.len()),
        if all > 0 {
            format!(", {all} lines")
        } else {
            String::new()
        }
    ));
    if dir == "."
        && let Ok(status) = crate::snapshot::git(tree.root, &["status", "--porcelain", "--branch"])
    {
        let mut rows = status.lines();
        let branch = rows.next().unwrap_or("").trim_start_matches("## ").to_string();
        let changed: Vec<String> = rows
            .filter(|r| {
                r.get(3..)
                    .is_some_and(|paths| paths.split(" -> ").all(|p| !tree.is_hidden(p.trim_matches('"'))))
            })
            .map(|r| r.trim().to_string())
            .collect();
        let changed = if changed.is_empty() {
            "nothing changed".into()
        } else {
            format!("changed: {}", some(&changed, 12))
        };
        page.line(&format!("on {branch}; {changed}"));
    }
    let short = |p: &str| p[prefix.len().min(p.len())..].to_string();
    for (d, held) in &dirs {
        let n = sum(held);
        let mut line = format!(
            "{d}/ {}{}",
            files_of(held.len()),
            if n > 0 { format!(", {n} lines") } else { String::new() }
        );
        // a small folder is listed on its line, a large one by what is in it
        let inside: Vec<String> = if held.len() <= 10 {
            held.iter()
                .map(|p| short(p)[d.len() + 1..].to_string() + &count(p))
                .collect()
        } else {
            let mut sub: BTreeMap<String, usize> = BTreeMap::new();
            for p in held {
                let rest = &short(p)[d.len() + 1..];
                let name = rest
                    .split_once('/')
                    .map_or_else(|| rest.to_string(), |(s, _)| format!("{s}/"));
                *sub.entry(name).or_default() += lines.get(*p).map_or(1, |(n, _)| *n);
            }
            let mut sub: Vec<(String, usize)> = sub.into_iter().collect();
            sub.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            sub.into_iter().map(|(name, _)| name).collect()
        };
        line.push_str(&format!(": {}", some(&inside, 12)));
        if !page.line(&line) {
            page.text.push_str("…\n");
            return page.text;
        }
    }
    for (i, p) in files.iter().enumerate() {
        let said = lines.get(*p).map_or("", |(_, said)| said.as_str());
        if !page.line(&format!("{}{}{said}", short(p), count(p))) {
            let rest: Vec<String> = files[i..].iter().map(|p| short(p)).collect();
            page.text.push_str(&format!("… {}\n", some(&rest, 40)));
            break;
        }
    }
    page.text
}

/// Files a pattern or a shared name matches.
fn several(tree: &Tree, name: &str, paths: &[String], room: usize) -> String {
    let mut page = Page::new(room);
    page.line(&format!("== {name}: {} files", paths.len()));
    for (i, p) in paths.iter().enumerate() {
        let n = if paths.len() <= 200 {
            tree.load(p).map_or(String::new(), |f| format!(" {}", f.len()))
        } else {
            String::new()
        };
        if !page.line(&format!("{p}{n}")) {
            page.text.push_str(&format!("… {} more\n", paths.len() - i));
            break;
        }
    }
    page.text
}
