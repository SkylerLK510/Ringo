//! Incremental Markdown layout and terminal-column text wrapping for the Ringo TUI.

use crate::theme::Theme;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// Columns a string takes (per character, as `fit` counts them).
pub(super) fn cols(text: &str) -> usize {
    if text.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return text.len();
    }
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// A line as rows of at most `width` columns, broken at spaces (a word longer than a row is cut), every row after the
/// first starting `indent` columns in, so a wrapped item stays under its own text. Emoji presentation selectors go:
/// terminals disagree on how wide they make a character, and a disagreement shifts the rest of the row.
pub(super) fn fit(line: &Line<'static>, width: usize, indent: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    // Single-pass fast path: lines within width without U+FE0F need no wrapping.
    let mut total_w = 0usize;
    let mut has_fe0f = false;
    for s in &line.spans {
        if s.content.contains('\u{FE0F}') {
            has_fe0f = true;
            break;
        }
        total_w += cols(&s.content);
        if total_w > width {
            break;
        }
    }
    if !has_fe0f && total_w <= width {
        return vec![line.clone()];
    }
    let indent = indent.min(width / 2);
    let mut cells: Vec<(char, Style)> =
        Vec::with_capacity(line.spans.iter().map(|s| s.content.len()).sum::<usize>().min(512));
    for s in &line.spans {
        let style = line.style.patch(s.style);
        for c in s.content.chars().filter(|c| *c != '\u{FE0F}') {
            cells.push((c, style));
        }
    }
    let w = |c: char| {
        if (' '..='~').contains(&c) {
            1
        } else {
            c.width().unwrap_or(0)
        }
    };
    let capacity = width.min(cells.len()).min(256);
    let (mut rows, mut col): (Vec<Vec<(char, Style)>>, usize) = (vec![Vec::with_capacity(capacity)], 0);
    let fresh_row = |rows: &mut Vec<Vec<(char, Style)>>, col: &mut usize| {
        let row = rows.last_mut().expect("a row");
        while row.last().is_some_and(|(c, _)| *c == ' ') {
            row.pop(); // the spaces at a break
        }
        let mut next = Vec::with_capacity(capacity);
        next.resize(indent, (' ', Style::default()));
        rows.push(next);
        *col = indent;
    };
    let mut i = 0;
    while i < cells.len() {
        let space = cells[i].0 == ' ';
        let end = cells[i..]
            .iter()
            .position(|(c, _)| (*c == ' ') != space)
            .map_or(cells.len(), |n| i + n);
        let token = &cells[i..end];
        let tw: usize = token.iter().map(|(c, _)| w(*c)).sum();
        let start = if rows.len() == 1 { 0 } else { indent };
        if col + tw <= width {
            if !(space && col == start && rows.len() > 1) {
                rows.last_mut().expect("a row").extend_from_slice(token);
                col += tw;
            }
        } else if space {
            fresh_row(&mut rows, &mut col);
        } else {
            if col > start && tw <= width - indent {
                fresh_row(&mut rows, &mut col);
            }
            for &(c, style) in token {
                if col + w(c) > width {
                    fresh_row(&mut rows, &mut col);
                }
                rows.last_mut().expect("a row").push((c, style));
                col += w(c);
            }
        }
        i = end;
    }
    rows.into_iter()
        .map(|row| {
            let mut spans = Vec::new();
            for run in row.chunk_by(|a, b| a.1 == b.1) {
                let mut text = String::with_capacity(run.len());
                text.extend(run.iter().map(|(c, _)| *c));
                spans.push(Span::styled(text, run[0].1));
            }
            Line::from(spans)
        })
        .collect()
}

const CACHE_WINDOW: usize = 1024;

/// The start of the last top-level block, as the Markdown parser itself sees the text, that follows a blank line
/// at least half a cache window in: everything before it is whole blocks the rest cannot change, so `markdown(prefix)` + a
/// blank row + `markdown(tail)` is `markdown(text)`. None for short text, or text with a link reference definition
/// (one defined anywhere changes links everywhere). Parsing is cheap next to laying the rows out, which the cache
/// saves; a line scan instead missed `~~~` fences and HTML blocks that run across blank lines.
pub(super) fn safe_markdown_split(text: &str) -> Option<usize> {
    use pulldown_cmark::{Event, Options, Parser};
    if text.len() < CACHE_WINDOW || text.contains("]:") {
        return None;
    }
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let (mut depth, mut last) = (0usize, None);
    for (event, range) in Parser::new_ext(text, opts).into_offset_iter() {
        match event {
            Event::Start(_) => {
                if depth == 0 && range.start >= CACHE_WINDOW / 2 && text[..range.start].ends_with("\n\n") {
                    last = Some(range.start);
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    last
}

use std::sync::Arc;

/// Rendered rows for one transcript entry, sharing an immutable cached prefix across streaming deltas.
#[derive(Clone, Debug)]
pub(super) struct FittedLines {
    prefix: Option<Arc<[Line<'static>]>>,
    tail: Vec<Line<'static>>,
}

impl FittedLines {
    pub(super) fn from_vec(tail: Vec<Line<'static>>) -> Self {
        Self { prefix: None, tail }
    }

    pub(super) fn len(&self) -> usize {
        self.prefix.as_ref().map_or(0, |p| p.len()) + self.tail.len()
    }

    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &Line<'static>> {
        self.prefix.as_deref().unwrap_or(&[]).iter().chain(self.tail.iter())
    }

    pub(super) fn into_vec(self) -> Vec<Line<'static>> {
        match self.prefix {
            Some(p) => {
                let mut out = Vec::with_capacity(p.len() + self.tail.len());
                out.extend(p.iter().cloned());
                out.extend(self.tail);
                out
            }
            None => self.tail,
        }
    }

    #[cfg(test)]
    pub(super) fn to_vec(&self) -> Vec<Line<'static>> {
        self.iter().cloned().collect()
    }
}

fn indent_reply_lines(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|mut line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::raw("  "));
            spans.append(&mut line.spans);
            line.spans = spans;
            line
        })
        .collect()
}

/// Incremental Markdown renderer that shares completed top-level prefix blocks via `Arc<[Line<'static>]>` so
/// streaming deltas only parse and allocate the active trailing paragraph (no prefix re-parse, clone, or shift).
pub(super) fn markdown_cached_parts(text: &str, width: usize, theme: &Theme, indent: bool) -> FittedLines {
    use std::cell::RefCell;
    type CachedPrefix = (usize, &'static str, bool, String, Arc<[Line<'static>]>);
    thread_local! {
        static PREFIX_CACHE: RefCell<Vec<CachedPrefix>> = const { RefCell::new(Vec::new()) };
    }
    let render = |src: &str| {
        let rows = markdown(src, width, theme);
        if indent { indent_reply_lines(rows) } else { rows }
    };
    let blank_line = || {
        if indent {
            Line::from(Span::raw("  "))
        } else {
            Line::default()
        }
    };
    let is_blank = |l: &Line<'static>| {
        if indent {
            l.spans.len() == 1 && l.spans[0].content.as_ref() == "  "
        } else {
            l.spans.is_empty()
        }
    };
    if text.len() < CACHE_WINDOW {
        return FittedLines::from_vec(render(text));
    }
    // Fast path: extend an existing cached prefix without scanning `0..p.len()` for `]:` or cloning prefix rows.
    let hit = PREFIX_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        let idx = cache.iter().rposition(|(w, name, ind, p, _)| {
            *w == width && *name == theme.name && *ind == indent && text.starts_with(p.as_str())
        })?;
        let prefix_len = cache[idx].3.len();
        let rest = &text[prefix_len..];
        if rest.contains("]:") || (cache[idx].3.ends_with(']') && rest.starts_with(':')) {
            return None;
        }
        let rest_trimmed = rest.trim_start_matches('\n');
        if rest_trimmed.is_empty() {
            return None;
        }
        if rest.len() >= CACHE_WINDOW
            && rest.contains("\n\n")
            && let Some(sub_split) = safe_markdown_split(rest)
        {
            let middle = &rest[..sub_split];
            let tail_src = rest[sub_split..].trim_start_matches('\n');
            if !tail_src.is_empty() {
                let middle_rows = render(middle);
                let entry = &mut cache[idx];
                entry.3.push_str(middle);
                let need_sep = !entry.4.is_empty() && !middle_rows.is_empty() && !entry.4.last().is_some_and(is_blank);
                let mut combined = Vec::with_capacity(entry.4.len() + usize::from(need_sep) + middle_rows.len());
                combined.extend(entry.4.iter().cloned());
                if need_sep {
                    combined.push(blank_line());
                }
                combined.extend(middle_rows);
                let shared: Arc<[Line<'static>]> = Arc::from(combined);
                entry.4 = Arc::clone(&shared);
                let mut tail = render(tail_src);
                if !shared.is_empty() && !tail.is_empty() && !shared.last().is_some_and(is_blank) {
                    tail.insert(0, blank_line());
                }
                return Some(FittedLines {
                    prefix: Some(shared),
                    tail,
                });
            }
        }
        let shared = Arc::clone(&cache[idx].4);
        let mut tail = render(rest_trimmed);
        if !shared.is_empty() && !tail.is_empty() && !shared.last().is_some_and(is_blank) {
            tail.insert(0, blank_line());
        }
        Some(FittedLines {
            prefix: Some(shared),
            tail,
        })
    });
    if let Some(out) = hit {
        return out;
    }
    if text.contains("]:") {
        return FittedLines::from_vec(render(text));
    }
    let Some(split) = safe_markdown_split(text) else {
        return FittedLines::from_vec(render(text));
    };
    let prefix = &text[..split];
    let tail_src = text[split..].trim_start_matches('\n');
    if tail_src.is_empty() {
        return FittedLines::from_vec(render(text));
    }
    let shared: Arc<[Line<'static>]> = Arc::from(render(prefix));
    PREFIX_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= 16 {
            cache.remove(0);
        }
        cache.push((width, theme.name, indent, prefix.to_string(), Arc::clone(&shared)));
    });
    let mut tail = render(tail_src);
    if !shared.is_empty() && !tail.is_empty() && !shared.last().is_some_and(is_blank) {
        tail.insert(0, blank_line());
    }
    FittedLines {
        prefix: Some(shared),
        tail,
    }
}

/// Cached wrapper around `markdown()` returning an owned `Vec<Line<'static>>`.
pub(super) fn markdown_cached(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    markdown_cached_parts(text, width, theme, false).into_vec()
}

/// An agent's markdown reply as rows of at most `width` columns: headings, emphasis and code styled, list items and
/// quotes indented with their wrapped rows under their text, code blocks as they are, and a table as aligned columns
/// when it fits, or when all but its last column fit in half the row, the last one wrapping under itself (else one
/// block per row: its first cell, then each other cell under its column's name).
pub(super) fn markdown(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    use pulldown_cmark::{Options, Parser};
    let mut md = Md {
        t: *theme,
        width: width.max(8),
        out: Vec::new(),
        spans: Vec::new(),
        style: Vec::new(),
        lists: Vec::new(),
        marker: None,
        quote: 0,
        code: None,
        code_lang: None,
        table: None,
        links: Vec::new(),
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let clean: std::borrow::Cow<'_, str> = if text.contains('\u{FE0F}') {
        std::borrow::Cow::Owned(text.replace('\u{FE0F}', ""))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    for event in Parser::new_ext(&clean, opts) {
        md.event(event);
    }
    md.flush();
    while md.out.last().is_some_and(|l| l.width() == 0) {
        md.out.pop();
    }
    md.out
}

#[derive(Default)]
struct Table {
    head: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    row: Vec<Vec<Span<'static>>>,
}

struct Md {
    t: Theme,
    width: usize,
    out: Vec<Line<'static>>,
    /// The inline text of the block being read, and the styles open in it.
    spans: Vec<Span<'static>>,
    style: Vec<Style>,
    /// Open lists: the next number of an ordered one (None: bullets), and its item marker's width.
    lists: Vec<(Option<u64>, usize)>,
    /// The marker of the list item whose first row is not out yet.
    marker: Option<String>,
    quote: usize,
    code: Option<String>,
    code_lang: Option<String>,
    table: Option<Table>,
    /// Open links: where each goes, and where its text starts in `spans`.
    links: Vec<(String, usize)>,
}

impl Md {
    fn cur(&self) -> Style {
        self.style.last().copied().unwrap_or_default()
    }

    fn open(&mut self, style: Style) {
        self.style.push(self.cur().patch(style));
    }

    fn event(&mut self, event: pulldown_cmark::Event) {
        use pulldown_cmark::Event as E;
        match event {
            E::Start(tag) => self.start(tag),
            E::End(tag) => self.end(tag),
            E::Text(text) => match &mut self.code {
                Some(code) => code.push_str(&text),
                None => self.spans.push(Span::styled(text.into_string(), self.cur())),
            },
            E::Code(text) => self
                .spans
                .push(Span::styled(text.into_string(), self.cur().patch(self.t.ringo))),
            E::SoftBreak => self.spans.push(Span::styled(" ", self.cur())),
            E::HardBreak => self.flush(),
            E::Rule => {
                self.blank();
                self.out.push(Line::styled("─".repeat(self.width.min(40)), self.t.dim));
                self.blank();
            }
            E::TaskListMarker(done) => {
                let (glyph, style) = if done {
                    ("☑ ", self.t.ok)
                } else {
                    ("☐ ", self.t.dim)
                };
                self.spans.push(Span::styled(glyph, style));
            }
            E::Html(text) | E::InlineHtml(text) => self.spans.push(Span::styled(text.into_string(), self.cur())),
            _ => {}
        }
    }

    fn start(&mut self, tag: pulldown_cmark::Tag) {
        use pulldown_cmark::{CodeBlockKind, HeadingLevel, Tag as T};
        use ratatui::style::Modifier;
        match tag {
            T::Heading { level, .. } => {
                self.flush();
                self.blank();
                let style = match level {
                    HeadingLevel::H1 => self.t.title.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    HeadingLevel::H2 => self.t.focus.add_modifier(Modifier::BOLD),
                    _ => self.t.ringo.add_modifier(Modifier::BOLD),
                };
                self.open(style);
            }
            T::BlockQuote(_) => {
                self.flush();
                self.quote += 1;
                self.open(Style::new().add_modifier(Modifier::ITALIC));
            }
            T::CodeBlock(kind) => {
                self.flush();
                self.code = Some(String::new());
                self.code_lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    CodeBlockKind::Indented => None,
                };
            }
            T::List(start) => {
                self.flush();
                self.lists.push((start, 0));
            }
            T::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some((Some(n), w)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        *w = cols(&m);
                        m
                    }
                    Some((None, w)) => {
                        *w = 2;
                        "• ".to_string()
                    }
                    None => String::new(),
                };
                self.marker = Some(marker);
            }
            T::Emphasis => self.open(Style::new().add_modifier(Modifier::ITALIC)),
            T::Strong => self.open(Style::new().add_modifier(Modifier::BOLD)),
            T::Strikethrough => self.open(Style::new().add_modifier(Modifier::CROSSED_OUT)),
            T::Link { dest_url, .. } => {
                self.open(Style::new().add_modifier(Modifier::UNDERLINED));
                self.links.push((dest_url.into_string(), self.spans.len()));
            }
            T::Table(_) => {
                self.flush();
                self.table = Some(Table::default());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: pulldown_cmark::TagEnd) {
        use pulldown_cmark::TagEnd as T;
        match tag {
            T::Paragraph => {
                self.flush();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            T::Heading(_) => {
                self.flush();
                self.style.pop();
                self.blank();
            }
            T::BlockQuote(_) => {
                self.flush();
                self.style.pop();
                self.quote = self.quote.saturating_sub(1);
                self.blank();
            }
            T::CodeBlock => {
                let code = self.code.take().unwrap_or_default();
                let lang = self.code_lang.take();
                if let Some(ref l) = lang {
                    self.emit_under(vec![Span::styled(format!("╭─ {l}"), self.t.dim)], 2);
                }
                // text written on Windows ends its lines with CRLF; the carriage returns are not content
                let code = code.replace("\r\n", "\n").replace('\r', "\n");
                for line in code.strip_suffix('\n').unwrap_or(&code).split('\n') {
                    let mut spans = vec![Span::styled("│ ", self.t.dim)];
                    spans.extend(crate::highlight::highlight_line(lang.as_deref(), line, &self.t));
                    self.emit_under(spans, 2);
                }
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            T::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            T::Item => {
                self.flush();
                self.marker = None;
            }
            T::Emphasis | T::Strong | T::Strikethrough => {
                self.style.pop();
            }
            T::Link => {
                self.style.pop();
                if let Some((url, at)) = self.links.pop() {
                    let shown: String = self.spans[at.min(self.spans.len())..]
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect();
                    if url.starts_with("http") && !shown.contains(&url) {
                        self.spans.push(Span::styled(format!(" ({url})"), self.t.dim));
                    }
                }
            }
            T::TableCell => {
                let cell = std::mem::take(&mut self.spans);
                if let Some(table) = &mut self.table {
                    table.row.push(cell);
                }
            }
            T::TableHead => {
                if let Some(table) = &mut self.table {
                    table.head = std::mem::take(&mut table.row);
                }
            }
            T::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            T::Table => {
                if let Some(table) = self.table.take() {
                    self.put_table(table);
                }
                self.blank();
            }
            _ => {}
        }
    }

    /// The inline text read so far, as one block's rows.
    fn flush(&mut self) {
        if !self.spans.is_empty() && self.table.is_none() {
            let spans = std::mem::take(&mut self.spans);
            self.emit(spans);
        }
    }

    /// Rows for one line of a block, under the open quotes and list items (the item's marker on its first row).
    fn emit(&mut self, spans: Vec<Span<'static>>) {
        self.emit_under(spans, 0);
    }

    /// `emit`, with wrapped rows `extra` columns further in (a table's last column wraps under itself).
    fn emit_under(&mut self, spans: Vec<Span<'static>>, extra: usize) {
        let depth: usize = self.lists.iter().map(|(_, w)| *w).sum();
        let mark_w = self.lists.last().map_or(0, |(_, w)| *w);
        let marker = self.marker.take().unwrap_or_else(|| " ".repeat(mark_w));
        let quote = "│ ".repeat(self.quote);
        let hang = cols(&quote) + depth + extra;
        let mut line = vec![
            Span::styled(quote.clone(), self.t.dim),
            Span::raw(" ".repeat(depth - mark_w)),
            Span::styled(marker, self.t.dim),
        ];
        line.extend(spans);
        let mut rows = fit(&Line::from(line), self.width, hang);
        for row in rows.iter_mut().skip(1).filter(|_| !quote.is_empty()) {
            // a quote's wrapped rows keep its bar
            let pad = row.spans.first().map_or("", |s| s.content.as_ref()).to_string();
            if let Some(rest) = pad.strip_prefix(&" ".repeat(cols(&quote))) {
                row.spans[0] = Span::raw(rest.to_string());
                row.spans.insert(0, Span::styled(quote.clone(), self.t.dim));
            }
        }
        self.out.extend(rows);
    }

    fn blank(&mut self) {
        if self.out.last().is_some_and(|l| l.width() > 0) {
            self.out.push(Line::default());
        }
    }

    fn put_table(&mut self, table: Table) {
        use ratatui::style::Modifier;
        let width = |cell: &[Span]| cell.iter().map(|s| cols(&s.content)).sum::<usize>();
        let all = || std::iter::once(&table.head).chain(&table.rows);
        let n = all().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; n];
        for row in all() {
            for (c, cell) in row.iter().enumerate() {
                widths[c] = widths[c].max(width(cell));
            }
        }
        let total = widths.iter().sum::<usize>() + 2 * n.saturating_sub(1);
        let depth: usize = self.lists.iter().map(|(_, w)| *w).sum::<usize>() + cols(&"│ ".repeat(self.quote));
        let bold = Style::new().add_modifier(Modifier::BOLD);
        // The columns before the last, with their gaps: when they take at most half the row, the last column wraps
        // under itself (`fit` hangs a wrapped row at most half the width in).
        let before = total - widths.last().copied().unwrap_or(0);
        if total + depth <= self.width || (n > 1 && depth + before <= self.width / 2) {
            let line = |row: &[Vec<Span<'static>>], head: bool| -> Vec<Span<'static>> {
                let mut spans = Vec::new();
                for (c, w) in widths.iter().enumerate() {
                    let cell = row.get(c).cloned().unwrap_or_default();
                    let pad = if c + 1 < n { w - width(&cell) + 2 } else { 0 };
                    spans.extend(cell.into_iter().map(|s| if head { s.patch_style(bold) } else { s }));
                    spans.push(Span::raw(" ".repeat(pad)));
                }
                spans
            };
            let rule = total.min(self.width - depth);
            let (head, rule) = (
                line(&table.head, true),
                vec![Span::styled("─".repeat(rule), self.t.dim)],
            );
            self.emit_under(head, before);
            self.emit(rule);
            for row in &table.rows {
                let spans = line(row, false);
                self.emit_under(spans, before);
            }
            return;
        }
        let names: Vec<String> = table
            .head
            .iter()
            .map(|c| c.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        for row in &table.rows {
            self.lists.push((None, 2));
            self.marker = Some("• ".into());
            let first: Vec<Span<'static>> = row
                .first()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|s| s.patch_style(bold))
                .collect();
            self.emit(first);
            for (c, cell) in row.iter().enumerate().skip(1) {
                let name = names
                    .get(c)
                    .filter(|n| !n.trim().is_empty())
                    .map_or(String::new(), |n| format!("{n}: "));
                let mut spans = vec![Span::styled(name, self.t.dim)];
                spans.extend(cell.iter().cloned());
                self.emit(spans);
            }
            self.lists.pop();
        }
    }
}
