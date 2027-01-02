//! Just enough understanding of source code to address it by name: a mask that blanks strings and comments, the
//! declarations in a file with their line ranges, and a bracket check. No parser and no extra crates; a language
//! it does not know simply has no symbols.

use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Python,
    Js,
    Go,
    /// Java, C#, Kotlin, Swift, Scala, Dart and PHP: classes with members in braces.
    Classy,
    C,
    Ruby,
    /// OCaml, and OxCaml, which is OCaml with modes and layouts written into its types.
    Ocaml,
    Shell,
    Markdown,
    Toml,
    Yaml,
    Other,
}

impl Lang {
    pub fn of(path: &str) -> Self {
        let name = path.rsplit('/').next().unwrap_or(path);
        match name.rsplit_once('.').map_or("", |(_, ext)| ext) {
            // Rattle's files are written in Rust's syntax
            "rs" | "rt" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" => Self::Js,
            "go" => Self::Go,
            "java" | "cs" | "kt" | "kts" | "swift" | "scala" | "dart" | "php" => Self::Classy,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "m" | "mm" => Self::C,
            "rb" => Self::Ruby,
            "ml" | "mli" => Self::Ocaml,
            "sh" | "bash" | "zsh" => Self::Shell,
            "md" | "mdx" | "markdown" => Self::Markdown,
            "toml" | "ini" | "cfg" => Self::Toml,
            "yaml" | "yml" => Self::Yaml,
            _ => Self::Other,
        }
    }

    /// Languages whose blocks are braces, so an edit can be checked for a bracket left open.
    pub fn braces(self) -> bool {
        matches!(self, Self::Rust | Self::Js | Self::Go | Self::Classy | Self::C)
    }

    /// Languages whose paired delimiters (`()`, `[]`, `{}`) can be balance-checked after an edit.
    pub fn delimiters(self) -> bool {
        self.braces() || matches!(self, Self::Python | Self::Ruby)
    }

    pub fn is_code(self) -> bool {
        self.braces() || matches!(self, Self::Python | Self::Ruby | Self::Ocaml | Self::Shell)
    }

    /// A statement can end at the end of its line, with no semicolon.
    fn newline_ends(self) -> bool {
        matches!(self, Self::Js | Self::Go | Self::Classy)
    }
}

/// A declaration. All lines are 1-based and inclusive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: &'static str,
    /// Where its doc comment and attributes start; `line` when it has none.
    pub doc: usize,
    /// Where the attributes directly above it start; `line` when it has none.
    pub attrs: usize,
    pub line: usize,
    pub end: usize,
    /// Index of the enclosing symbol in the file's list.
    pub parent: Option<usize>,
}

/// `text` with the inside of every string and comment turned to spaces, byte for byte, newlines kept.
pub fn mask(text: &str, lang: Lang) -> Vec<u8> {
    let src = text.as_bytes();
    let mut out = src.to_vec();
    if !lang.is_code() {
        return out;
    }
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for b in &mut out[from..to] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    let slash = lang.braces();
    let hash = matches!(lang, Lang::Python | Lang::Ruby | Lang::Shell);
    let mut templates: Vec<usize> = Vec::new(); // brace depth inside each open `${` of a JS template string
    let mut last = b'\n'; // the last byte of code that was not a space
    let mut i = 0;
    while i < src.len() {
        let b = src[i];
        let rest = &src[i..];
        let end = if slash && rest.starts_with(b"//") {
            line_end(src, i)
        } else if slash && rest.starts_with(b"/*") {
            block_comment(src, i, [b"/*", b"*/"], matches!(lang, Lang::Rust | Lang::Classy))
        } else if lang == Lang::Ocaml && rest.starts_with(b"(*") && !rest.starts_with(b"(*)") {
            block_comment(src, i, [b"(*", b"*)"], true)
        } else if lang == Lang::Ocaml && b == b'{' {
            quoted_string(src, i)
        } else if hash && b == b'#' && (lang != Lang::Shell || i == 0 || src[i - 1].is_ascii_whitespace()) {
            line_end(src, i)
        } else if b == b'"' || (b == b'\'' && matches!(lang, Lang::Python | Lang::Js | Lang::Ruby | Lang::Shell)) {
            let triple = [b, b, b];
            if matches!(lang, Lang::Python | Lang::Classy) && rest.starts_with(&triple) {
                find(src, i + 3, &triple).map_or(src.len(), |at| at + 3)
            } else {
                let many_lines = matches!(lang, Lang::Rust | Lang::Shell | Lang::Ruby | Lang::Ocaml);
                quoted(src, i, b, many_lines, !(lang == Lang::Shell && b == b'\''))
            }
        } else if b == b'\'' && !(lang == Lang::Ocaml && word_before(src, i)) {
            char_literal(src, i)
        } else if lang == Lang::Rust && matches!(b, b'r' | b'b') && !word_before(src, i) {
            raw_string(src, i)
        } else if b == b'`' && lang == Lang::Go {
            find(src, i + 1, b"`").map_or(src.len(), |at| at + 1)
        } else if lang == Lang::Js && (b == b'`' || (b == b'}' && templates.last() == Some(&0))) {
            if b == b'}' {
                templates.pop();
            }
            let (end, opened) = template(src, i + 1);
            if opened {
                templates.push(0);
            }
            end
        } else if lang == Lang::Js && b == b'/' && b"(,=:[!&|?{};\n>".contains(&last) {
            regex_literal(src, i)
        } else {
            i
        };
        if end > i {
            blank(&mut out, i, end);
            last = b'"';
            i = end;
            continue;
        }
        if let Some(depth) = templates.last_mut() {
            match b {
                b'{' => *depth += 1,
                b'}' => *depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if !b.is_ascii_whitespace() || (b == b'\n' && last != b'"') {
            last = b;
        }
        i += 1;
    }
    out
}

fn line_end(src: &[u8], from: usize) -> usize {
    src.get(from..)
        .and_then(|rest| rest.iter().position(|&b| b == b'\n'))
        .map_or(src.len(), |at| from + at)
}

fn find(src: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let rest = src.get(from..)?;
    match needle {
        [] => Some(from),
        [b] => rest.iter().position(|x| x == b).map(|at| from + at),
        _ => rest.windows(needle.len()).position(|w| w == needle).map(|at| from + at),
    }
}

fn word_before(src: &[u8], i: usize) -> bool {
    i > 0 && (src[i - 1].is_ascii_alphanumeric() || src[i - 1] == b'_')
}

fn block_comment(src: &[u8], from: usize, [open, close]: [&[u8; 2]; 2], nests: bool) -> usize {
    let (mut depth, mut i) = (0usize, from);
    while i + 1 < src.len() {
        let two = &src[i..i + 2];
        if two == open && (nests || depth == 0) {
            depth += 1;
            i += 2;
        } else if two == close {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    src.len()
}

/// OCaml's `{|…|}`, `{sql|…|sql}` and `{%sql|…|}`; `from` itself when this brace opens a record.
fn quoted_string(src: &[u8], from: usize) -> usize {
    let skip = |at: usize, more: fn(&u8) -> bool| at + src[at..].iter().take_while(|b| more(b)).count();
    let mut id = from + 1;
    if src.get(id) == Some(&b'%') {
        id = skip(id, |b| b.is_ascii_alphanumeric() || b"%_.".contains(b));
        id = skip(id, |b| *b == b' ');
    }
    let bar = skip(id, |b| b.is_ascii_lowercase() || *b == b'_');
    if src.get(bar) != Some(&b'|') {
        return from;
    }
    let close = [b"|", &src[id..bar], b"}"].concat();
    find(src, bar + 1, &close).map_or(src.len(), |at| at + close.len())
}

fn quoted(src: &[u8], from: usize, quote: u8, many_lines: bool, escapes: bool) -> usize {
    let mut i = from + 1;
    while i < src.len() {
        match src[i] {
            b'\\' if escapes => i += 1,
            b'\n' if !many_lines => return i,
            b if b == quote => return i + 1,
            _ => {}
        }
        i += 1;
    }
    src.len()
}

/// `'x'`, `'\n'` or `'\u{1f600}'`; a Rust lifetime (`'a`) is not one.
fn char_literal(src: &[u8], from: usize) -> usize {
    let rest = &src[from + 1..];
    if rest.first() == Some(&b'\\') {
        return rest
            .iter()
            .skip(2)
            .take(10)
            .position(|b| *b == b'\'')
            .map_or(from, |at| from + at + 4);
    }
    let width = match rest.first() {
        Some(b) if *b >= 0xf0 => 4,
        Some(b) if *b >= 0xe0 => 3,
        Some(b) if *b >= 0xc0 => 2,
        Some(b'\'') | None => return from,
        Some(_) => 1,
    };
    if rest.get(width) == Some(&b'\'') {
        from + width + 2
    } else {
        from
    }
}

/// `r"…"`, `r#"…"#`, `br"…"` and `b"…"`; `from` itself when this `r` or `b` starts none of them.
fn raw_string(src: &[u8], from: usize) -> usize {
    let mut i = from + usize::from(src[from] == b'b');
    if src.get(i) == Some(&b'"') {
        return quoted(src, i, b'"', true, true);
    }
    if src.get(i) != Some(&b'r') {
        return from;
    }
    i += 1;
    let hashes = src[i..].iter().take_while(|b| **b == b'#').count();
    i += hashes;
    if src.get(i) != Some(&b'"') {
        return from;
    }
    let mut close = vec![b'"'];
    close.resize(hashes + 1, b'#');
    find(src, i + 1, &close).map_or(src.len(), |at| at + close.len())
}

/// The rest of a JS template string from inside it: where it ends, and whether that is at a `${`.
fn template(src: &[u8], from: usize) -> (usize, bool) {
    let mut i = from;
    while i < src.len() {
        match src[i] {
            b'\\' => i += 1,
            b'`' => return (i + 1, false),
            b'$' if src.get(i + 1) == Some(&b'{') => return (i + 2, true),
            _ => {}
        }
        i += 1;
    }
    (src.len(), false)
}

fn regex_literal(src: &[u8], from: usize) -> usize {
    let (mut i, mut class) = (from + 1, false);
    while i < src.len() {
        match src[i] {
            b'\\' => i += 1,
            b'\n' => return from,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return i + 1,
            _ => {}
        }
        i += 1;
    }
    from
}

/// The first bracket that is never closed, or closed without being opened: `(line, bracket, never closed)`.
pub fn unbalanced(masked: &[u8]) -> Option<(usize, char, bool)> {
    let mut open: Vec<(u8, usize)> = Vec::new();
    let mut line = 1;
    for &b in masked {
        match b {
            b'\n' => line += 1,
            b'(' | b'[' | b'{' => open.push((b, line)),
            b')' | b']' | b'}' => {
                let want = match b {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                match open.pop() {
                    Some((o, _)) if o == want => {}
                    Some((o, at)) => return Some((at, o as char, true)),
                    None => return Some((line, b as char, false)),
                }
            }
            _ => {}
        }
    }
    open.pop().map(|(o, at)| (at, o as char, true))
}

struct Rule {
    re: Regex,
    kind: &'static str,
}

fn rules(list: &[(&'static str, &str)]) -> Vec<Rule> {
    list.iter()
        .map(|(kind, re)| Rule {
            re: Regex::new(re).expect("a declaration pattern"),
            kind,
        })
        .collect()
}

static RUST: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    const VIS: &str = r"^\s*(?:pub(?:\s*\([^)]*\))?\s+)?";
    rules(&[
        (
            "fn",
            &format!(r"{VIS}(?:(?:default|const|async|unsafe|extern)\s+)*fn\s+(\w+)"),
        ),
        ("struct", &format!(r"{VIS}struct\s+(\w+)")),
        ("enum", &format!(r"{VIS}enum\s+(\w+)")),
        ("trait", &format!(r"{VIS}(?:unsafe\s+)?trait\s+(\w+)")),
        ("mod", &format!(r"{VIS}mod\s+(\w+)")),
        ("type", &format!(r"{VIS}type\s+(\w+)")),
        ("const", &format!(r"{VIS}(?:const|static(?:\s+mut)?)\s+(\w+)\s*:")),
        ("macro", r"^\s*macro_rules!\s*(\w+)"),
        (
            "impl",
            r"^\s*(?:unsafe\s+)?impl\b(?:\s*<[^{]*?>)?\s+(?:[^{]*?\bfor\s+)?(?:&\s*)?(?:\w+::)*(\w+)",
        ),
    ])
});
static PYTHON: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    rules(&[
        ("def", r"^\s*(?:async\s+)?def\s+(\w+)"),
        ("class", r"^\s*class\s+(\w+)"),
        ("const", r"^([A-Za-z_]\w*)\s*(?::[^=]+)?=[^=]"),
    ])
});
static JS: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    const EXPORT: &str = r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?";
    rules(&[
        ("function", &format!(r"{EXPORT}(?:async\s+)?function\s*\*?\s*([\w$]+)")),
        ("class", &format!(r"{EXPORT}(?:abstract\s+)?class\s+([\w$]+)")),
        ("interface", &format!(r"{EXPORT}interface\s+([\w$]+)")),
        ("type", &format!(r"{EXPORT}type\s+([\w$]+)[^=]*=")),
        ("enum", &format!(r"{EXPORT}(?:const\s+)?enum\s+([\w$]+)")),
        (
            "const",
            &format!(r"{EXPORT}(?:const|let|var)\s+([\w$]+)\s*(?::[^=]*)?="),
        ),
        (
            "method",
            r"^\s+(?:(?:public|private|protected|static|async|readonly|override|get|set)\s+)*[*#]?([\w$]+)\s*(?:<[^>(]*>)?\([^;]*$",
        ),
    ])
});
static GO: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    rules(&[
        ("func", r"^func\s+(?:\([^)]*\)\s*)?(\w+)"),
        ("type", r"^type\s+(\w+)"),
        ("const", r"^(?:var|const)\s+(\w+)"),
    ])
});
static CLASSY: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    const MODS: &str = r"^\s*(?:(?:public|private|protected|internal|open|final|abstract|sealed|static|data|inline|override|async|virtual|partial|suspend|mutating|fileprivate|readonly|case|implicit|operator|required|convenience)\s+)*";
    rules(&[
        (
            "class",
            &format!(
                r"{MODS}(?:class|interface|struct|record|object|trait|protocol|extension|actor|enum(?:\s+class)?)\s+(\w+)"
            ),
        ),
        (
            "func",
            &format!(r"{MODS}(?:fun|func|def|function)\s+(?:<[^>]*>\s*)?(?:\w+\.)?(\w+)"),
        ),
        ("method", &format!(r"{MODS}(?:[\w.<>\[\]?,]+\s+)?(\w+)\s*\([^;]*$")),
    ])
});
static C: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    rules(&[
        ("macro", r"^\s*#\s*define\s+(\w+)"),
        (
            "struct",
            r"^\s*(?:typedef\s+)?(?:struct|class|union|namespace|enum(?:\s+class)?)\s+(\w+)[^;()]*$",
        ),
        (
            "function",
            r"^\s*(?:[\w:<>,*&~\[\]]+\s+)+[*&]*((?:\w+::)*~?\w+)\s*\([^;]*$",
        ),
    ])
});
static RUBY: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    rules(&[
        ("def", r"^\s*def\s+(?:self\.)?(\w+[?!=]?)"),
        ("class", r"^\s*(?:class|module)\s+(\w+)"),
    ])
});
static OCAML: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    // what may stand between a keyword and the name: `let%map`, `let[@inline] rec`, OxCaml's `let mutable`
    const WORD: &str = r"(?:%[\w.]+|\s*\[@+[^\]]*\])*\s+(?:(?:rec|nonrec|mutable|local_|inline|virtual|private)\s+)*";
    // a type's parameters: `'a`, `+'a`, `('k, 'v)`, and OxCaml's `('a : any)`
    const OF: &str = r"(?:(?:\([^)]*\)|\[[^\]]*\]|[+!-]*'\w+|_)\s+)?";
    rules(&[
        ("module", &format!(r"^\s*module{WORD}(?:type\s+)?([A-Z][\w']*)")),
        ("class", &format!(r"^\s*class{WORD}(?:type\s+)?{OF}([a-z_][\w']*)")),
        ("type", &format!(r"^\s*type{WORD}{OF}([a-z_][\w']*)")),
        ("const", r"^\s*exception\s+(\w+)"),
        ("const", r"^\s*(?:val|external)\s+(?:mutable\s+)?([a-z_][\w']*)"),
        ("method", r"^\s*method!?\s+(?:(?:private|virtual)\s+)*([a-z_][\w']*)"),
        ("function", &format!(r"^\s*let{WORD}\(?(?:local_\s+)?([a-z_][\w']*)")),
        // of the kind of the one before it
        ("and", &format!(r"^\s*and{WORD}{OF}\(?([A-Za-z_][\w']*)")),
    ])
});
static SHELL: LazyLock<Vec<Rule>> =
    LazyLock::new(|| rules(&[("function", r"^\s*(?:function\s+([\w-]+)|([\w-]+)\s*\(\))")]));
static TOML: LazyLock<Vec<Rule>> = LazyLock::new(|| rules(&[("section", r"^\[+([^\]]+)\]")]));
static YAML: LazyLock<Vec<Rule>> = LazyLock::new(|| rules(&[("key", r"^([\w.-]+)\s*:")]));

const NOT_A_METHOD: &[&str] = &[
    "if", "for", "while", "switch", "catch", "return", "function", "else", "do", "try", "new", "await", "throw",
    "using", "lock", "foreach", "when", "super", "this", "assert", "typeof", "sizeof", "defined", "match", "yield",
];

/// Every declaration in the file, in order of its line.
pub fn symbols(text: &str, masked: &[u8], lang: Lang) -> Vec<Symbol> {
    let rules: &[Rule] = match lang {
        Lang::Rust => &RUST,
        Lang::Python => &PYTHON,
        Lang::Js => &JS,
        Lang::Go => &GO,
        Lang::Classy => &CLASSY,
        Lang::C => &C,
        Lang::Ruby => &RUBY,
        Lang::Ocaml => &OCAML,
        Lang::Shell => &SHELL,
        Lang::Toml => &TOML,
        Lang::Yaml => &YAML,
        Lang::Markdown => return headings(text),
        Lang::Other => return Vec::new(),
    };
    let masked_text = String::from_utf8_lossy(masked);
    // `mask` blanks whole characters only, so the two texts have the same lines at the same offsets.
    let lines: Vec<&str> = text.split('\n').collect();
    let code: Vec<&str> = masked_text.split('\n').collect();
    let mut offsets = Vec::with_capacity(code.len());
    let mut at = 0;
    for line in &code {
        offsets.push(at);
        at += line.len() + 1;
    }
    let mut found: Vec<Symbol> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for (i, line) in code.iter().enumerate() {
        let Some(first) = line.trim_start().bytes().next() else {
            continue;
        };
        if !(first.is_ascii_alphabetic() || b"_[#$*~".contains(&first)) {
            continue;
        }
        while stack.last().is_some_and(|&p| found[p].end < i + 1) {
            stack.pop();
        }
        let parent = stack.last().copied();
        let in_function =
            parent.is_some_and(|p| matches!(found[p].kind, "fn" | "def" | "function" | "func" | "method"));
        let hit = rules.iter().find_map(|rule| {
            let caps = rule.re.captures(line)?;
            let name = caps.iter().skip(1).flatten().next()?;
            let ok = match rule.kind {
                "method" => {
                    parent.is_some_and(|p| matches!(found[p].kind, "class" | "interface"))
                        && !NOT_A_METHOD.contains(&name.as_str())
                }
                "const" | "type" => !in_function,
                "function" if lang == Lang::C => !in_function && !NOT_A_METHOD.contains(&name.as_str()),
                "function" | "and" if lang == Lang::Ocaml => {
                    !matches!(name.as_str(), "_" | "let" | "and") && is_member(&code, i)
                }
                _ => true,
            };
            // a pattern that runs to the end of the line has passed the bracket the body opens with
            let end = caps
                .get(0)
                .map(|m| m.end())
                .filter(|&e| e < line.len())
                .unwrap_or(name.end());
            ok.then(|| (rule.kind, name.as_str().to_string(), end))
        });
        let Some((mut kind, name, match_end)) = hit else {
            continue;
        };
        if kind == "and" {
            let own = indent(line);
            let before = found.iter().rev().find(|s| indent(code[s.line - 1]) == own);
            kind = before.map_or("function", |s| s.kind);
        }
        let end = match lang {
            Lang::Python | Lang::Ruby | Lang::Ocaml | Lang::Yaml => indented_end(&lines, &code, i, lang),
            Lang::Toml => (i + 1..code.len())
                .find(|&j| code[j].starts_with('['))
                .unwrap_or(code.len()),
            _ if kind == "macro" && lang == Lang::C => {
                (i..code.len()).find(|&j| !code[j].ends_with('\\')).unwrap_or(i) + 1
            }
            _ => block_end(masked, offsets[i] + match_end, &offsets, i, lang),
        };
        // a C "function" with no body, or a call the pattern took for a method
        if end == 0 {
            continue;
        }
        let end = last_nonblank(&lines, i, end);
        let (doc, attrs) = above(&lines, &code, i, lang);
        found.push(Symbol {
            name,
            kind,
            doc,
            attrs,
            line: i + 1,
            end,
            parent,
        });
        if end > i + 1 {
            stack.push(found.len() - 1);
        }
    }
    found
}

fn last_nonblank(lines: &[&str], from: usize, end: usize) -> usize {
    let mut end = end.min(lines.len());
    while end > from + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    end
}

/// The last line (1-based) of the declaration on line `at`, from the end of its match; 0 when it is not one.
fn block_end(masked: &[u8], from: usize, offsets: &[usize], at: usize, lang: Lang) -> usize {
    let line_of = |pos: usize| offsets.partition_point(|&o| o <= pos);
    // brackets opened inside the match itself (a parameter list) count too
    let mut depth = 0i32;
    for &b in &masked[offsets[at]..from.min(masked.len())] {
        depth += i32::from(b == b'(' || b == b'[') - i32::from(b == b')' || b == b']');
    }
    let mut i = from;
    while i < masked.len() {
        match masked[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'{' if depth <= 0 => {
                let mut braces = 0i32;
                for (j, &b) in masked[i..].iter().enumerate() {
                    braces += i32::from(b == b'{') - i32::from(b == b'}');
                    if braces == 0 {
                        return line_of(i + j);
                    }
                }
                return offsets.len();
            }
            b';' if depth <= 0 => return if lang == Lang::C { 0 } else { line_of(i) },
            b'}' if depth <= 0 => return line_of(i),
            b'\n' if depth <= 0 && lang.newline_ends() => {
                let before = masked[offsets[line_of(i) - 1]..i].trim_ascii_end();
                let after = masked[i..].trim_ascii_start();
                let goes_on = before.last().is_some_and(|b| b"=,&|+-*/?:(<>".contains(b))
                    || after.first().is_some_and(|b| b"{.|&=?:".contains(b));
                if !goes_on {
                    return line_of(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    offsets.len()
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn indented_end(lines: &[&str], code: &[&str], at: usize, lang: Lang) -> usize {
    let own = indent(lines[at]);
    let brackets = |l: &str| l.matches(['(', '[', '{']).count() as i32 - l.matches([')', ']', '}']).count() as i32;
    let mut depth = brackets(code[at]);
    let mut end = at + 1;
    for j in at + 1..lines.len() {
        let blank = code[j].trim().is_empty();
        if lang == Lang::Ocaml && !blank && indent(lines[j]) == own && goes_on(code[j].trim_start()) {
            end = j + 1;
            depth += brackets(code[j]);
            continue;
        }
        if depth <= 0 && !blank && indent(lines[j]) <= own {
            // Ruby closes with an `end` at the opening's own indent
            return if lang == Lang::Ruby && code[j].trim_start().starts_with("end") {
                j + 1
            } else {
                end
            };
        }
        // a comment or the inside of a string belongs here unless it sits at the outer level before outer code
        let inside = !lines[j].trim().is_empty() && (!blank || depth > 0 || indent(lines[j]) > own);
        if inside || (blank && lines[j].trim_end().ends_with(['"', '\''])) {
            end = j + 1;
        }
        depth += brackets(code[j]);
    }
    end
}

/// Whether a line of OCaml belongs to the declaration above it though it is indented no further: the next case, the
/// `end` of a module, an attribute.
fn goes_on(line: &str) -> bool {
    const SIGNS: [&str; 11] = ["|", ")", "]", "}", "=", ":", ";", "->", ">", "@@", "[@@"];
    const WORDS: [&str; 10] = [
        "end",
        "in",
        "with",
        "then",
        "else",
        "done",
        "struct",
        "sig",
        "object",
        "constraint",
    ];
    let word = line.split(|c: char| !(c.is_alphanumeric() || c == '_')).next();
    (SIGNS.iter().any(|s| line.starts_with(s)) && !line.starts_with("[@@@")) || word.is_some_and(|w| WORDS.contains(&w))
}

/// Whether a `let` on line `at` is a declaration of its file or module, and not local to an expression.
fn is_member(code: &[&str], at: usize) -> bool {
    let own = indent(code[at]);
    let around = code[..at]
        .iter()
        .rev()
        .find(|l| !l.trim().is_empty() && indent(l) < own);
    around.is_none_or(|l| {
        l.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|w| matches!(w, "struct" | "sig"))
    })
}

/// Where the doc comment and the attributes above line `at` (0-based) start, 1-based.
fn above(lines: &[&str], code: &[&str], at: usize, lang: Lang) -> (usize, usize) {
    let is_attr = |l: &str| match lang {
        Lang::Rust => l.starts_with("#[") || (l.ends_with(")]") && !l.starts_with("//")),
        Lang::Python | Lang::Js | Lang::Classy => l.starts_with('@'),
        _ => false,
    };
    let is_doc = |l: &str| match lang {
        Lang::Rust => l.starts_with("///"),
        Lang::Js | Lang::Go | Lang::C | Lang::Classy => {
            l.starts_with("//") || l.starts_with("/*") || l.starts_with("*/") || l.starts_with("* ") || l == "*"
        }
        Lang::Python | Lang::Ruby | Lang::Shell => l.starts_with('#') && !l.starts_with("#!"),
        _ => false,
    };
    let mut attrs = at;
    while attrs > 0 && is_attr(lines[attrs - 1].trim()) {
        attrs -= 1;
    }
    let mut doc = attrs;
    // an OCaml comment has no mark on each of its lines; they are the ones with text and no code
    let is_note = |i: usize| lang == Lang::Ocaml && code[i].trim().is_empty() && !lines[i].trim().is_empty();
    while doc > 0 && (is_note(doc - 1) || is_doc(lines[doc - 1].trim()) || is_attr(lines[doc - 1].trim())) {
        doc -= 1;
    }
    (doc + 1, attrs + 1)
}

fn headings(text: &str) -> Vec<Symbol> {
    let mut found: Vec<(usize, Symbol)> = Vec::new();
    let mut fence = false;
    let mut total = 0;
    for (i, line) in text.lines().enumerate() {
        total = i + 1;
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        let level = line.bytes().take_while(|b| *b == b'#').count();
        if fence || !(1..=6).contains(&level) || !line[level..].starts_with(' ') {
            continue;
        }
        for (other, symbol) in &mut found {
            if *other >= level && symbol.end == 0 {
                symbol.end = i;
            }
        }
        let parent = found.iter().rposition(|(other, s)| *other < level && s.end == 0);
        found.push((
            level,
            Symbol {
                name: line[level..].trim().trim_end_matches('#').trim().to_string(),
                kind: "heading",
                doc: i + 1,
                attrs: i + 1,
                line: i + 1,
                end: 0,
                parent,
            },
        ));
    }
    found
        .into_iter()
        .map(|(_, mut s)| {
            if s.end == 0 {
                s.end = total;
            }
            s
        })
        .collect()
}

/// `Type::method`, `Class.method` or `heading`: the symbol's name with the names it sits in, test modules left out.
pub fn qualified(symbols: &[Symbol], at: usize, lang: Lang) -> String {
    let symbol = &symbols[at];
    if matches!(lang, Lang::Markdown | Lang::Toml | Lang::Yaml) {
        return symbol.name.clone();
    }
    let join = if matches!(lang, Lang::Rust | Lang::C) {
        "::"
    } else {
        "."
    };
    match symbol.parent.map(|p| &symbols[p]) {
        Some(p) if !matches!(p.kind, "mod" | "fn" | "def" | "function" | "func" | "method") => {
            format!("{}{join}{}", p.name, symbol.name)
        }
        _ => symbol.name.clone(),
    }
}

/// The innermost symbol holding a line; an attribute or doc comment above a declaration counts as its own.
pub fn enclosing(symbols: &[Symbol], line: usize) -> Option<usize> {
    let until = symbols.partition_point(|s| s.doc <= line);
    symbols[..until].iter().rposition(|s| s.end >= line)
}

/// Symbols called `name`: exact, qualified (`Type::name`, `Class.name`) or, for a heading, by its slug.
pub fn named(symbols: &[Symbol], name: &str) -> Vec<usize> {
    let mut parts = name.rsplit(['.', ':']).filter(|p| !p.is_empty());
    let last = parts.next().unwrap_or(name).trim_end_matches("()");
    let owner = parts.next();
    let owned = |i: &usize| {
        owner.is_none_or(|o| {
            let mut up = symbols[*i].parent;
            while let Some(p) = up {
                if symbols[p].name == o {
                    return true;
                }
                up = symbols[p].parent;
            }
            false
        })
    };
    let mut hits: Vec<usize> = (0..symbols.len())
        .filter(|&i| symbols[i].name == last)
        .filter(owned)
        .collect();
    if hits.is_empty() {
        let slug = |s: &str| {
            s.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
                .join("-")
        };
        let want = slug(name);
        hits = (0..symbols.len())
            .filter(|&i| matches!(symbols[i].kind, "heading" | "section") && slug(&symbols[i].name) == want)
            .collect();
        // the one heading that starts so
        if hits.is_empty() && want.len() > 3 {
            hits = (0..symbols.len())
                .filter(|&i| matches!(symbols[i].kind, "heading" | "section"))
                .filter(|&i| slug(&symbols[i].name).starts_with(&want))
                .collect();
            if hits.len() > 1 {
                hits.clear();
            }
        }
    }
    // the type itself, not each `impl` of it
    if hits.len() > 1 && hits.iter().any(|&i| symbols[i].kind != "impl") {
        hits.retain(|&i| symbols[i].kind != "impl");
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(path: &str, text: &str) -> Vec<(String, usize, usize)> {
        let lang = Lang::of(path);
        let masked = mask(text, lang);
        assert_eq!(masked.len(), text.len(), "a mask keeps every offset");
        let symbols = symbols(text, &masked, lang);
        (0..symbols.len())
            .map(|i| (qualified(&symbols, i, lang), symbols[i].line, symbols[i].end))
            .collect()
    }

    fn row(name: &str, line: usize, end: usize) -> (String, usize, usize) {
        (name.into(), line, end)
    }

    #[test]
    fn rust_symbols_survive_braces_in_strings_lifetimes_and_raw_strings() {
        let text = r##"/// Docs.
#[derive(Debug)]
pub struct Foo<'a> {
    x: &'a str,
}

impl<'a> Foo<'a> {
    pub async fn go(&self) -> [u8; 4] {
        let c = '{'; let s = "}}}"; let r = r#"{"# ; // }
        const LOCAL: u8 = 1;
        [0; 4]
    }
}

impl std::fmt::Display for Foo<'_> {
    fn fmt(&self) {}
}

static RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("x").unwrap()
});
"##;
        assert_eq!(
            outline("a.rs", text),
            [
                row("Foo", 3, 5),
                row("Foo", 7, 13),
                row("Foo::go", 8, 12),
                row("Foo", 15, 17),
                row("Foo::fmt", 16, 16),
                row("RE", 19, 21),
            ]
        );
        let masked = mask(text, Lang::Rust);
        let all = symbols(text, &masked, Lang::Rust);
        assert_eq!((all[0].doc, all[0].attrs), (1, 2));
        assert_eq!(unbalanced(&masked), None);
        assert_eq!(named(&all, "Foo"), [0], "the type, not its impls");
        assert_eq!(named(&all, "Foo::go"), [2]);
        assert_eq!(enclosing(&all, 10), Some(2));
        assert_eq!(
            enclosing(&all, 1),
            Some(0),
            "a doc comment belongs to what it documents"
        );
    }

    #[test]
    fn python_blocks_end_at_the_dedent_not_inside_a_docstring() {
        let text = "import os\nLIMIT = 3\n\nclass A(Base):\n    \"\"\"Doc\nat column zero\n    \"\"\"\n\n    @property\n    def b(self,\n          c=1):\n        # note\n        return {\n    'k': 1}\n\n    def d(self): pass\n\n# outer comment\ndef e():\n    return '''\nx'''\n";
        assert_eq!(
            outline("a.py", text),
            [
                row("LIMIT", 2, 2),
                row("A", 4, 16),
                row("A.b", 10, 14),
                row("A.d", 16, 16),
                row("e", 19, 21),
            ]
        );
    }

    #[test]
    fn typescript_go_java_c_and_docs() {
        let ts = "export const add = (a: number) => {\n  return `x${a ? `}` : '{'}y`;\n};\nconst re = /[{/]+/;\nconst n = 5\nexport class Box<T> extends Base {\n  private async load(id: string): Promise<T> {\n    if (id) { return 1 }\n  }\n}\nexport interface P { a: string }\n";
        assert_eq!(
            outline("a.ts", ts),
            [
                row("add", 1, 3),
                row("re", 4, 4),
                row("n", 5, 5),
                row("Box", 6, 10),
                row("Box.load", 7, 9),
                row("P", 11, 11),
            ]
        );
        let go = "type S struct {\n\ta int\n}\n\nfunc (s *S) Get() int {\n\treturn s.a\n}\nvar x = 1\n";
        assert_eq!(outline("a.go", go), [row("S", 1, 3), row("Get", 5, 7), row("x", 8, 8)]);
        let java = "public class A {\n  private int n;\n  public int get(String k) {\n    if (k == null) { return 0; }\n    return n;\n  }\n}\n";
        assert_eq!(outline("A.java", java), [row("A", 1, 7), row("A.get", 3, 6)]);
        let c = "#define MAX 3\nint decl(int a);\nstatic int\nadd(int a) { return a; }\nstruct p {\n  int x;\n};\nint main(void)\n{\n  return add(1);\n}\n";
        assert_eq!(
            outline("a.c", c),
            [row("MAX", 1, 1), row("p", 5, 7), row("main", 8, 11)]
        );
        let md = "# Top\ntext\n## Quick start\n```\n# not a heading\n```\n## Next\nend\n";
        assert_eq!(
            outline("a.md", md),
            [row("Top", 1, 8), row("Quick start", 3, 6), row("Next", 7, 8)]
        );
        let all = symbols(md, md.as_bytes(), Lang::Markdown);
        assert_eq!(named(&all, "quick-start"), [1]);
    }

    #[test]
    fn ocaml_oxcaml_and_rattle_are_read() {
        let ml = r##"open Base

(** A tree,
    balanced. *)
type 'a tree =
| Leaf
| Node of 'a tree * 'a * 'a tree
[@@deriving sexp]

and !+'a forest = 'a tree list

let quote = '"' and f' = 'x'

let[@tail_mod_cons] rec map f = function
    [] -> []
  | a :: l ->
      let r = f a in
      r :: map f l

let init l (f @ local) =
  if l = 0 then [||] (* (* let nested = *) let hidden = 1 *)
  else
    let res = {|let not_code = |} in
    res

module Make (Ord : S) : sig
  val add : Ord.t -> unit
end = struct
  type ('k : any, 'v) t = { key : 'k; value : 'v }

  let add x =
    let y = x in
    ignore y
  and drop _ = ()
end

external get : ('a : any mod separable). ('a iarray[@local_opt]) -> int -> 'a
  @@ portable = "%array_get"
[@@layout_poly]

let () =
  let main = 1 in
  exit main

let last = 1
"##;
        let found = outline("a/list.ml", ml);
        let want = [
            row("tree", 5, 8),
            row("forest", 10, 10),
            row("quote", 12, 12),
            row("map", 14, 18),
            row("init", 20, 24),
            row("Make", 26, 35),
            row("Make.add", 27, 27),
            row("Make.t", 29, 29),
            row("Make.add", 31, 33),
            row("Make.drop", 34, 34),
            row("get", 37, 39),
            row("last", 45, 45),
        ];
        assert_eq!(found, want);
        let masked = mask(ml, Lang::Ocaml);
        let symbols = symbols(ml, &masked, Lang::Ocaml);
        assert_eq!((symbols[0].doc, symbols[0].kind, symbols[1].kind), (3, "type", "type"));
        // Rattle is written in Rust's syntax
        assert_eq!(
            outline(
                "src/error.rt",
                "/// Why.\n#[derive(Debug, Drop)]\npub enum Error {\n    Other,\n}\nfn go() {}\n"
            ),
            [row("Error", 3, 5), row("go", 6, 6)]
        );
    }

    #[test]
    fn a_bracket_left_open_is_found_where_it_opened() {
        let at = |s: &str| unbalanced(&mask(s, Lang::Rust));
        assert_eq!(at("fn a() {\n  b(\"}\");\n}\n"), None);
        assert_eq!(at("fn a() {\n  if x {\n}\n"), Some((1, '{', true)));
        assert_eq!(at("fn a() {}\n}\n"), Some((2, '}', false)));

        assert!(Lang::Python.delimiters());
        assert!(Lang::Ruby.delimiters());
        assert!(!Lang::Markdown.delimiters());
        assert_eq!(
            unbalanced(&mask("def f(x:\n    return 1\n", Lang::Python)),
            Some((1, '(', true))
        );
    }
}
