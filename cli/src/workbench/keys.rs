//! What is typed into a program: lines, or keys by their names (`press down enter`) and the bytes an `xterm` sends for
//! them.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Typed {
    /// Lines, with Enter after each.
    Text(String),
    /// Keys by their names.
    Keys(Vec<String>),
}

impl Typed {
    /// Ctrl-c and ctrl-d end what runs, as `stop` does, and say nothing to it.
    pub fn only_ends(&self) -> bool {
        matches!(self, Self::Keys(all) if !all.is_empty() && all.iter().all(|k| k == "ctrl-c" || k == "ctrl-d"))
    }

    /// The text that gets there, as far as it is any.
    pub fn text(&self) -> String {
        let of_key = |key: &String| match key.as_str() {
            "enter" => "\n".to_string(),
            "space" => " ".into(),
            key if key.chars().count() == 1 => key.into(),
            _ => String::new(),
        };
        match self {
            Self::Text(text) => text.clone(),
            Self::Keys(all) => all.iter().map(of_key).collect(),
        }
    }
}

const NAMED: [(&str, &[&str]); 14] = [
    ("enter", &["return", "cr", "ret"]),
    ("tab", &[]),
    ("esc", &["escape"]),
    ("space", &["spacebar"]),
    ("backspace", &["bs"]),
    ("up", &["arrowup"]),
    ("down", &["arrowdown"]),
    ("right", &["arrowright"]),
    ("left", &["arrowleft"]),
    ("home", &[]),
    ("end", &[]),
    ("insert", &["ins"]),
    ("delete", &["del"]),
    ("pageup", &["pgup"]),
];
const PAGE_DOWN: &[&str] = &["pagedown", "pgdn", "pgdown"];
const HELD: [(&str, &str); 9] = [
    ("ctrl-", "ctrl-"),
    ("ctrl+", "ctrl-"),
    ("control-", "ctrl-"),
    ("c-", "ctrl-"),
    ("^", "ctrl-"),
    ("alt-", "alt-"),
    ("alt+", "alt-"),
    ("shift-", "shift-"),
    ("shift+", "shift-"),
];
/// A key held down for longer than this is a mistake.
const MOST: usize = 100;

fn one(word: &str) -> Option<String> {
    let mut chars = word.chars();
    if let (Some(_), None) = (chars.next(), chars.next()) {
        return Some(word.into());
    }
    let low = word.to_ascii_lowercase();
    let low = low.strip_prefix('<').and_then(|w| w.strip_suffix('>')).unwrap_or(&low);
    if let Some((name, _)) = NAMED.iter().find(|(name, also)| *name == low || also.contains(&low)) {
        return Some(name.to_string());
    }
    if PAGE_DOWN.contains(&low) {
        return Some("pagedown".into());
    }
    if low
        .strip_prefix('f')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=12).contains(&n))
    {
        return Some(low.into());
    }
    let (typed, name) = HELD
        .iter()
        .find(|(typed, _)| low.len() > typed.len() && low.starts_with(typed))?;
    let key = one(&low[typed.len()..])?;
    let known = match *name {
        "ctrl-" => key.len() == 1 && control(key.as_bytes()[0]).is_some() || key == "space" || arrow(&key).is_some(),
        "shift-" => key == "tab" || arrow(&key).is_some(),
        _ => true,
    };
    known.then(|| format!("{name}{key}"))
}

/// The keys a step names: `down*3 enter`, `ctrl-c`, `y`. An error is the word that names none.
pub fn parse(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for word in text.split_whitespace() {
        let times = word.split_once(['*', '×']).filter(|(key, _)| !key.is_empty());
        let (key, times) = match times.and_then(|(key, n)| Some((key, n.parse::<usize>().ok()?))) {
            Some((key, n)) => (key, n),
            None => (word, 1),
        };
        let key = one(key).filter(|_| (1..=MOST).contains(&times)).ok_or(word)?;
        out.extend(std::iter::repeat_n(key, times));
    }
    Ok(out)
}

fn control(key: u8) -> Option<u8> {
    match key {
        b'@'..=b'_' | b'a'..=b'z' => Some(key & 0x1f),
        b'?' => Some(0x7f),
        _ => None,
    }
}

/// The last letter of the code an arrow and its like send.
fn arrow(key: &str) -> Option<char> {
    let all = [
        ("up", 'A'),
        ("down", 'B'),
        ("right", 'C'),
        ("left", 'D'),
        ("home", 'H'),
        ("end", 'F'),
    ];
    all.iter().find(|(name, _)| *name == key).map(|(_, code)| *code)
}

/// What a key sends. `app` is the form some full-screen programs ask for.
pub fn bytes(key: &str, app: bool) -> Vec<u8> {
    let numbered = |n: u8| format!("\x1b[{n}~").into_bytes();
    if let Some(code) = arrow(key) {
        return format!("\x1b{}{code}", if app { 'O' } else { '[' }).into_bytes();
    }
    if let Some((held, key)) = key.split_once('-').filter(|(_, key)| !key.is_empty()) {
        if let Some(code) = arrow(key) {
            let held = match held {
                "shift" => 2,
                "alt" => 3,
                _ => 5,
            };
            return format!("\x1b[1;{held}{code}").into_bytes();
        }
        return match (held, key) {
            ("shift", _) => b"\x1b[Z".to_vec(),
            ("ctrl", "space") => vec![0],
            ("ctrl", _) => control(key.as_bytes()[0]).into_iter().collect(),
            _ => [b"\x1b".to_vec(), bytes(key, false)].concat(),
        };
    }
    match key {
        "enter" => b"\r".to_vec(),
        "tab" => b"\t".to_vec(),
        "esc" => b"\x1b".to_vec(),
        "space" => b" ".to_vec(),
        "backspace" => b"\x7f".to_vec(),
        "insert" => numbered(2),
        "delete" => numbered(3),
        "pageup" => numbered(5),
        "pagedown" => numbered(6),
        "f1" => b"\x1bOP".to_vec(),
        "f2" => b"\x1bOQ".to_vec(),
        "f3" => b"\x1bOR".to_vec(),
        "f4" => b"\x1bOS".to_vec(),
        "f5" => numbered(15),
        "f6" => numbered(17),
        "f7" => numbered(18),
        "f8" => numbered(19),
        "f9" => numbered(20),
        "f10" => numbered(21),
        "f11" => numbered(23),
        "f12" => numbered(24),
        other => other.as_bytes().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_go_by_the_names_people_use() {
        let named = |text: &str| parse(text).unwrap();
        assert_eq!(named("Enter down*3 y"), ["enter", "down", "down", "down", "y"]);
        assert_eq!(
            named("ctrl-c Ctrl+C ^c C-c <Esc>"),
            ["ctrl-c", "ctrl-c", "ctrl-c", "ctrl-c", "esc"]
        );
        assert_eq!(
            named("^ * - shift-tab alt-b PgDn F5"),
            ["^", "*", "-", "shift-tab", "alt-b", "pagedown", "f5"]
        );
        assert_eq!(parse("down hello"), Err("hello".into()));
        for bad in ["f13", "ctrl-1", "down*0", "down*9999", "ctrl-", "shift-x"] {
            assert_eq!(parse(bad), Err(bad.into()));
        }
    }

    #[test]
    fn a_key_sends_what_a_terminal_would() {
        let sent = |key: &str| String::from_utf8(bytes(key, false)).unwrap();
        assert_eq!((sent("enter").as_str(), sent("ctrl-c").as_str()), ("\r", "\x03"));
        assert_eq!((sent("up").as_str(), bytes("up", true)), ("\x1b[A", b"\x1bOA".to_vec()));
        assert_eq!(
            (sent("alt-b").as_str(), sent("ctrl-left").as_str()),
            ("\x1bb", "\x1b[1;5D")
        );
        assert_eq!(
            (sent("é").as_str(), sent("-").as_str(), sent("ctrl-[").as_str()),
            ("é", "-", "\x1b")
        );
        assert_eq!(
            (sent("shift-tab").as_str(), sent("f12").as_str()),
            ("\x1b[Z", "\x1b[24~")
        );
    }
}
