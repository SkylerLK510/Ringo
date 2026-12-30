//! Which parts of a conversation a fresh agent is given when not all of it fits.
//!
//! The record used to be filled newest turn first, every older turn cut to the same short form. This picks instead:
//! each turn is taken apart into units (a sentence, a line, a command), each unit is worth the details in it that the
//! agent is likely to need again and that nothing already picked holds, and units are picked by worth per byte until
//! the budget is spent. The owner's words and the newest turn go in first and do not compete.
//!
//! - **No model call, and the same answer everywhere.** The weights are fixed numbers, fitted offline to what agents
//!   in recorded sessions went back to (`scripts/record_replay.py fit`). All arithmetic is on integers and every tie
//!   is broken by position, so one conversation always gives one record, on every platform.
//! - **Nothing is rephrased.** A unit is a slice of what was said or run. Where something between two units is left
//!   out, the record says so (`[…]`), and each turn names its lines in the whole record.
//! - **It does not ask what the next message is about.** Weighing up what that names was tried and moved nothing
//!   (docs/research/SELECTED-RECORD.md), so the record is a function of the conversation alone.

use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::sync::LazyLock;

/// What stands where something was left out.
pub const GAP: &str = "[…]";
/// A unit longer than this is taken apart further, at a sentence or a space.
const UNIT_BYTES: usize = 320;
/// The owner's first message keeps this much, and each later one this much, ahead of everything that competes.
const FIRST_BYTES: usize = 2_000;
const OWNER_BYTES: usize = 1_000;
/// Rules of the owner's (a prohibition, a requirement, a correction) keep this much of each message.
const RULE_BYTES: usize = 2_000;
/// What the whole selection may spend, in percent of its budget, before anything competes: the newest turn, the
/// owner's words, and the replies the agents asked each other for or discussed.
const NEWEST_PERCENT: usize = 45;
const OWNER_PERCENT: usize = 50;
const TALK_PERCENT: usize = 15;
/// Room kept for the closing lines (files, turns left out).
const CLOSING_BYTES: usize = 160;

/// One turn as the selection reads it. Every text is as it was said or run.
#[derive(Debug, Clone, Default)]
pub struct Turn {
    /// `#3 · the owner to codex: `, as every record opens a turn.
    pub head: String,
    /// `codex: `, or how a turn that ended badly opens its reply; that is told even when nothing of the reply is.
    pub reply_head: String,
    pub ended_badly: bool,
    /// Whether `said` is the owner's own message; a question one agent put to another is not.
    pub owner: bool,
    /// Whether the reply is told whole where it fits: agents talking to each other hear each other out.
    pub talk: bool,
    pub said: String,
    pub reply: String,
    /// The steps that failed, each told once.
    pub failed: Vec<String>,
    /// The commands it ran, as it ran them.
    pub commands: Vec<String>,
    /// What else it did, a line each: an edit, a search, a tool it called.
    pub steps: Vec<String>,
    /// The files it changed and read.
    pub changed: Vec<String>,
    pub read: Vec<String>,
    /// That /undo took its changes back, and which of them it left. Empty when it took none.
    pub undone: String,
    /// The files it left.
    pub left: Vec<String>,
    /// Its first and last line in the whole record, when the agent can open that.
    pub lines: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Said,
    Reply,
    Failed,
    Command,
    Step,
}

const PARTS: usize = Part::Step as usize + 1;

#[derive(Debug)]
struct Unit {
    turn: usize,
    part: Part,
    /// Which text of the part (the nth command), counted over the whole conversation too, and the slice of it.
    nth: usize,
    text: usize,
    start: usize,
    end: usize,
    /// The line this one is read under (a heading, a lead-in ending in a colon, a table's head).
    under: Option<usize>,
    prose: bool,
    rule: bool,
    /// Terms in it, as ids, sorted.
    terms: Vec<u32>,
}

// ---------------------------------------------------------------- terms

/// A term that names one thing: a path, an identifier, a version, a longer number. Not an ordinary word.
/// `specific` in scripts/record_replay.py is the same rule.
fn specific(token: &str) -> bool {
    if token.len() < 3 || token.len() > 120 {
        return false;
    }
    let bytes = token.as_bytes();
    let digits = bytes.iter().filter(|b| b.is_ascii_digit()).count();
    if digits == bytes.len() || digits > 0 {
        return digits < bytes.len() || digits >= 3;
    }
    token.contains(['_', '/'])
        || token.contains("::")
        || bytes
            .windows(2)
            .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
        || bytes
            .windows(3)
            .any(|w| w[1] == b'.' && w[0].is_ascii_alphanumeric() && w[2].is_ascii_alphanumeric())
        || bytes.iter().filter(|b| **b == b'-').count() >= 2
}

/// The specific terms of a text, lower case, each once: a path also counts as its last part.
pub fn terms(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let first = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let inside = |b: u8| first(b) || matches!(b, b'.' | b'/' | b':' | b'@' | b'#' | b'%' | b'+' | b'-');
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if !first(bytes[at]) {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && inside(bytes[at]) {
            at += 1;
        }
        let token = text[start..at].trim_end_matches(['.', ':', '/', '@', '#', '%', '+', '-']);
        if specific(token) {
            out.insert(token.to_ascii_lowercase());
            if let Some((_, tail)) = token.rsplit_once('/')
                && specific(tail)
            {
                out.insert(tail.to_ascii_lowercase());
            }
        }
    }
    out
}

/// Ordinary words that say nothing of what a sentence is about, in English and in talk of code.
static STOP: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    "about above access account across action actions active actual actually added adding after again against ahead \
     allowed alone along already also always another answer anything appear applied apply approach around asked \
     asking available based basic because been before being below best better between block both break broken build \
     building built call called calling calls came cannot case cases change changed changes changing check checked \
     checking checks choose clean clear close closed code come comes command commands common compare compared \
     complete completed confirm correct correctly could count course create created current currently data default \
     delete deleted depends detail details difference different direct directly docs does doesn doing done down each \
     earlier easy edit edited effect either else empty enough entire error errors even every exact exactly example \
     except exist existing exists expect expected extra fail failed failing fails failure fast faster feature \
     features file files fill final find finding fine finish finished first five fixed fixes folder follow following \
     form format found four from full further future gave gets getting give given gives goes going gone good great \
     half handle happen happens hard have having help helps here hold holds idea important include included includes \
     including inside instead into issue issues item items itself just keep keeps kept kind know known large last \
     later latest left less lets level like likely line lines list listed little live local long longer look looked \
     looking looks lots made main make makes making many match matches mean means might missing more most move moved \
     much must name named names near need needed needs never next nice none normal note noted notes nothing notice \
     number numbers often okay once only open opened option options order original other others otherwise output \
     outside over overall part parts pass passed passes past path paths people place plain plan please point points \
     possible present previous probably problem problems process project proper provide purpose push question \
     questions quick quite rather read reading reads ready real really reason related remain remaining remove removed \
     repeat replace report reported request required rest result results return returned returns review right rule \
     rules running runs safe said same saying says seconds seen send sent separate several shared short should show \
     showing shown shows side simple simply since single size small smaller some something sort source specific split \
     stand start started starting starts state status stay step steps still stop stopped stops strong such support \
     sure system take taken takes taking task tasks tell test tested testing tests text than that their them then \
     there these they thing things think this those though three through time times today together told took tool \
     tools total touch tried true trying turn turned turns type under understand unless until update updated updates \
     upon usage used useful user uses using usually value version very wait waiting want wanted wants ways well were \
     what whatever when where whether which while whole whose wide will with within without words work worked worker \
     working works worse worth would write writes written wrong wrote years your yours"
        .split(' ')
        .collect()
});

/// The words a text is about, lower case, each once.
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphabetic())
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_lowercase)
        .filter(|w| !STOP.contains(w.as_str()))
        .collect()
}

// ---------------------------------------------------------------- what a term is worth

/// What is known of a term when the record is built, in the order the weights are listed.
pub const FEATURES: [&str; 10] = [
    "path",
    "number",
    "turns_2",
    "turns_4",
    "in_newest",
    "in_last_3",
    "owner_said",
    "agent_said",
    "in_command",
    "in_file_list",
];
/// The chance that an agent goes back to a term, as log-odds in hundredths: a base, and what each feature adds. Fitted
/// on the dev half of the recorded sessions (docs/research/SELECTED-RECORD.md).
#[derive(Debug, Clone, Copy)]
struct Odds {
    base: i32,
    features: [i32; FEATURES.len()],
}
const TERMS: Odds = Odds {
    base: -316,
    features: [6, 11, 93, 100, 143, -7, -58, 50, 9, -4],
};
const WORDS: Odds = Odds {
    base: -497,
    features: [0, 0, 96, 85, 26, -4, 29, 226, -17, 0],
};

/// Chances in 100,000 at log-odds -8.0, -7.5, ... 4.0. A table, not `exp`: libm differs between platforms.
const CHANCE: [i32; 25] = [
    34, 55, 91, 150, 247, 407, 669, 1099, 1799, 2931, 4743, 7586, 11920, 18243, 26894, 37754, 50000, 62246, 73106,
    81757, 88080, 92414, 95257, 97069, 98201,
];

fn chance(log_odds: i32) -> i64 {
    let at = (log_odds.clamp(-800, 400) + 800) as usize;
    let (i, rest) = (at / 50, (at % 50) as i32);
    let next = CHANCE[(i + 1).min(CHANCE.len() - 1)];
    i64::from(CHANCE[i] + (next - CHANCE[i]) * rest / 50)
}

/// How the parts are weighed; the replay changes one at a time to see what each is worth.
#[derive(Debug, Clone, Copy)]
pub struct Weights {
    terms: Odds,
    words: Odds,
    /// What going back to an ordinary word is worth, in percent of going back to a specific term.
    word_percent: i64,
    /// Whether the owner's words and the newest turn go in before anything competes.
    floor: bool,
    /// The same parts taken newest turn first, nothing weighed: what the replay compares the picking with.
    by_age: bool,
}

impl Default for Weights {
    fn default() -> Self {
        Weights {
            terms: TERMS,
            words: WORDS,
            word_percent: 150,
            floor: true,
            by_age: false,
        }
    }
}

impl Weights {
    /// The weights without one signal, for measuring what it adds.
    #[cfg(any(test, feature = "turnrun"))]
    pub fn without(name: &str) -> Option<Self> {
        let mut w = Weights::default();
        let mut drop = |names: &[&str]| {
            for (i, feature) in FEATURES.iter().enumerate() {
                if names.contains(feature) {
                    w.terms.features[i] = 0;
                    w.words.features[i] = 0;
                }
            }
        };
        match name {
            "reuse" => drop(&["turns_2", "turns_4"]),
            "recency" => drop(&["in_newest", "in_last_3"]),
            "source" => drop(&["owner_said", "agent_said", "in_command", "in_file_list"]),
            "floor" => w.floor = false,
            "words" => w.word_percent = 0,
            "weighing" => w.by_age = true,
            _ => w.word_percent = name.strip_prefix("tune-")?.parse().ok()?,
        }
        Some(w)
    }
}

// ---------------------------------------------------------------- units

/// Whether a line reads as someone's sentence, not as output they pasted.
fn is_prose(line: &str) -> bool {
    let text = line.trim();
    if line.starts_with("    ") || line.starts_with('\t') || text.is_empty() {
        return false;
    }
    let letters = text.chars().filter(|c| c.is_alphabetic() || *c == ' ').count();
    let total = text.chars().count();
    let plain = text
        .split_whitespace()
        .filter(|w| {
            let w = w.trim_matches(|c: char| c.is_ascii_punctuation());
            w.chars().count() >= 2 && w.chars().all(|c| c.is_alphabetic() || c == '\'' || c == '’')
        })
        .count();
    let stamped = text.as_bytes().iter().take(19).filter(|b| b.is_ascii_digit()).count() >= 8;
    // most of it letters; half is enough for a short line of several words ("the port is 8443, not 8080")
    let wordy = letters * 100 >= total * 72 && (plain >= 3 || (plain >= 1 && total <= 60));
    !stamped && (wordy || (total <= 80 && plain >= 3 && letters * 2 >= total))
}

/// A line that says something against or for a way of working, or takes something back.
fn is_rule(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    crate::state_ledger::classify_constraint(&lower).is_some()
        || crate::state_ledger::is_retraction(&lower)
        || [
            "correction",
            "from now on",
            "not anymore",
            "changed my mind",
            "is wrong",
            "should be ",
            "we agreed",
        ]
        .iter()
        .any(|w| lower.contains(w))
}

/// What stands for a line of a command that may hold a credential.
pub(crate) const HIDDEN: &str = "[a line that may hold a credential was left out]";

/// Whether a line of a command may hold a credential: it names one, or has a word that looks like a key.
pub(crate) fn may_hold_secret(line: &str) -> bool {
    let lower = line.to_lowercase();
    let after = |name: &str, bad: fn(char) -> bool| {
        let next = |(at, _): (usize, &str)| lower[at + name.len()..].chars().next();
        lower.match_indices(name).any(|m| !next(m).is_some_and(bad))
    };
    let names = [
        "secret",
        "passw",
        "api_key",
        "apikey",
        "api-key",
        "authorization",
        "bearer",
        "private_key",
        "private key",
        "credential",
        "ghp_",
        "gho_",
        "github_pat_",
        "xox",
        "akia",
    ];
    names.iter().any(|name| lower.contains(name))
        || lower.split_whitespace().any(|w| matches!(w, "-u" | "--user" | "--proxy-user" | "--pass"))
            && lower.contains("curl ")
        || lower.contains("--user=")
        || after("token", |c| c == 's') // "max_tokens" counts tokens
        || lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').any(|word| word.starts_with("sk-"))
        || lower.split("://").skip(1).any(|url| url.split(['/', ' ', '"', '\'']).next().is_some_and(|h| h.contains('@')))
        || line.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '+' | '=')).any(|word| {
            let has = |of: fn(&u8) -> bool| word.as_bytes().iter().any(of);
            word.len() >= 32 && has(u8::is_ascii_uppercase) && has(u8::is_ascii_lowercase) && has(u8::is_ascii_digit)
        })
}

/// A command without the lines that may hold a credential; empty when that leaves nothing. A turn's steps already told
/// the start of some commands; this is the whole of every one, so it does not start with those.
pub(crate) fn without_secrets(command: &str) -> String {
    // The body of a key or a continued assignment need not look sensitive on its own.
    if command.contains("PRIVATE KEY-----") {
        return String::new();
    }
    if !command.lines().any(may_hold_secret) {
        return command.to_string();
    }
    let mut continued = false;
    let lines: Vec<&str> = command
        .lines()
        .map(|l| {
            let hide = continued || may_hold_secret(l);
            continued = hide && l.ends_with('\\');
            if hide { HIDDEN } else { l }
        })
        .collect();
    match lines.iter().all(|l| *l == HIDDEN || l.trim().is_empty()) {
        true => String::new(),
        false => lines.join("\n"),
    }
}

/// A step's line, without the command in it where that may hold a credential: how it ended is still told.
pub(crate) fn step_without_secrets(step: &str) -> String {
    let marks = [crate::parse::FAILED, crate::parse::UNFINISHED, crate::parse::STARTED];
    let mark = marks.iter().find(|m| step.starts_with(**m)).copied().unwrap_or("");
    let body = &step[mark.len()..];
    if !(body.starts_with("$ ") || body.starts_with("run ")) || !may_hold_secret(step) {
        return step.to_string();
    }
    match step.rsplit_once(" · ").filter(|(_, how)| !may_hold_secret(how)) {
        Some((_, how)) => format!("{mark}{HIDDEN} · {how}"),
        None => format!("{mark}{HIDDEN}"),
    }
}

/// Cuts a line into slices of at most UNIT_BYTES: after a sentence where there is one, else at a space.
fn slices(text: &str, start: usize, end: usize, out: &mut Vec<(usize, usize)>) {
    let mut from = start;
    while end - from > UNIT_BYTES {
        let mut stop = from + UNIT_BYTES;
        while !text.is_char_boundary(stop) {
            stop -= 1;
        }
        let window = &text[from..stop];
        let cut = [". ", "; ", "? ", "! "]
            .iter()
            .filter_map(|mark| window.rfind(mark).map(|i| i + mark.len()))
            .filter(|i| *i >= UNIT_BYTES / 8)
            .max()
            .or_else(|| window.rfind(' ').map(|i| i + 1).filter(|i| *i > UNIT_BYTES / 2))
            .unwrap_or(window.len());
        out.push((from, from + cut));
        from += cut;
    }
    out.push((from, end));
}

/// The slices of a text that can stand alone, in order: its lines, and a prose line's sentences.
fn slice_text(text: &str) -> Vec<(usize, usize, bool)> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut fenced = false;
    for line in text.split_inclusive('\n') {
        let (start, end) = (at, at + line.trim_end().len());
        at += line.len();
        let bare = line.trim();
        let delimiter = bare.starts_with("```") || bare.starts_with("~~~");
        if delimiter {
            // Keep the delimiters as selectable text, including the language on the opening line.
            // Dropping them can turn an owner's quoted example into an apparent instruction.
            fenced = !fenced;
        }
        if bare.is_empty() {
            continue;
        }
        let prose = !fenced && !delimiter && is_prose(line);
        let mut cuts = Vec::new();
        if prose {
            let mut from = start;
            let body = &text[start..end];
            for (i, _) in body.match_indices(". ") {
                let next = body[i + 2..].chars().next();
                if next.is_some_and(|c| c.is_uppercase() || c == '`') && start + i + 2 - from >= 40 {
                    slices(text, from, start + i + 2, &mut cuts);
                    from = start + i + 2;
                }
            }
            if from < end {
                slices(text, from, end, &mut cuts);
            }
        } else {
            slices(text, start, end, &mut cuts);
        }
        out.extend(cuts.into_iter().map(|(s, e)| (s, e, prose)));
    }
    out
}

/// Terms and words told apart by number. Words are only counted, never shown.
#[derive(Default)]
struct Names {
    ids: HashMap<String, u32>,
    word: Vec<bool>,
}

impl Names {
    fn id(&mut self, name: String, word: bool) -> u32 {
        // a word is kept apart from a term spelt the same
        let key = if word { format!(" {name}") } else { name };
        let next = self.word.len() as u32;
        let id = *self.ids.entry(key).or_insert(next);
        if id == next {
            self.word.push(word);
        }
        id
    }

    fn of(&mut self, text: &str) -> Vec<u32> {
        let mut out: Vec<u32> = terms(text).into_iter().map(|t| self.id(t, false)).collect();
        out.extend(words(text).into_iter().map(|w| self.id(w, true)));
        out.sort_unstable();
        out
    }
}

/// A conversation taken apart: its units and what is known of each term.
struct Book<'a> {
    turns: &'a [Turn],
    /// How many texts the units are slices of.
    texts: usize,
    units: Vec<Unit>,
    names: Names,
    /// Per term: its features.
    known: Vec<[bool; FEATURES.len()]>,
}

fn part_text(turn: &Turn, part: Part, nth: usize) -> &str {
    match part {
        Part::Said => &turn.said,
        Part::Reply => &turn.reply,
        Part::Failed => &turn.failed[nth],
        Part::Command => &turn.commands[nth],
        Part::Step => &turn.steps[nth],
    }
}

impl<'a> Book<'a> {
    fn open(turns: &'a [Turn]) -> Self {
        let mut names = Names::default();
        let mut units = Vec::new();
        let mut texts = 0;
        for (t, turn) in turns.iter().enumerate() {
            let mut add = |part: Part, nth: usize, names: &mut Names| {
                let text = part_text(turn, part, nth);
                texts += 1;
                let mut under = None;
                let mut last_end = 0;
                for (start, end, prose) in slice_text(text) {
                    let slice = &text[start..end];
                    // a blank line ends what a lead-in covers, unless a list or a table follows it
                    let bare = slice.trim_start();
                    let listed =
                        bare.starts_with(['-', '*', '|', '+']) || bare.starts_with(|c: char| c.is_ascii_digit());
                    if text[last_end..start].matches('\n').count() > 1 && !listed && part == Part::Reply {
                        under = None;
                    }
                    last_end = end;
                    let id = units.len();
                    let leads = match part {
                        Part::Reply => {
                            bare.starts_with('#')
                                || slice.trim_end().ends_with(':')
                                || slice.trim_end().ends_with(":**")
                                || (bare.starts_with('|') && under.is_none())
                        }
                        Part::Command => start == 0 && slice != HIDDEN,
                        _ => false,
                    };
                    units.push(Unit {
                        turn: t,
                        part,
                        nth,
                        text: texts - 1,
                        start,
                        end,
                        under: if leads { None } else { under },
                        prose,
                        rule: part == Part::Said && turn.owner && prose && is_rule(slice),
                        terms: if slice == HIDDEN { Vec::new() } else { names.of(slice) },
                    });
                    if leads {
                        under = Some(id);
                    }
                }
            };
            add(Part::Said, 0, &mut names);
            add(Part::Reply, 0, &mut names);
            (0..turn.failed.len()).for_each(|n| add(Part::Failed, n, &mut names));
            (0..turn.commands.len()).for_each(|n| add(Part::Command, n, &mut names));
            (0..turn.steps.len()).for_each(|n| add(Part::Step, n, &mut names));
        }
        let mut book = Book {
            turns,
            texts,
            units,
            names,
            known: Vec::new(),
        };
        book.learn();
        book
    }

    /// What is known of each term, from every place it stands in.
    fn learn(&mut self) {
        let newest = self.turns.len().saturating_sub(1);
        // the files' names are terms too, though no unit says them
        let listed: Vec<Vec<u32>> = self
            .turns
            .iter()
            .map(|turn| {
                let mut ids: Vec<u32> = turn
                    .changed
                    .iter()
                    .chain(&turn.read)
                    .flat_map(|f| terms(f))
                    .map(|t| self.names.id(t, false))
                    .collect();
                ids.sort_unstable();
                ids.dedup();
                ids
            })
            .collect();
        let mut known = vec![[false; FEATURES.len()]; self.names.word.len()];
        let mut turns_of = vec![(0u32, usize::MAX); self.names.word.len()]; // how many turns, the last one counted
        {
            let mut see = |t: u32, turn: usize, feature: usize| {
                let (known, turns) = (&mut known[t as usize], &mut turns_of[t as usize]);
                known[feature] = true;
                if turns.1 != turn {
                    *turns = (turns.0 + 1, turn);
                }
                known[4] |= turn == newest;
                known[5] |= turn + 3 > newest;
            };
            let mut units = self.units.iter().peekable();
            for (n, files) in listed.iter().enumerate() {
                while let Some(unit) = units.next_if(|u| u.turn == n) {
                    let feature = match unit.part {
                        Part::Said if self.turns[n].owner => 6,
                        Part::Said | Part::Reply => 7,
                        Part::Failed | Part::Command | Part::Step => 8,
                    };
                    unit.terms.iter().for_each(|t| see(*t, n, feature));
                }
                files.iter().for_each(|t| see(*t, n, 9));
            }
        }
        for (name, id) in &self.names.ids {
            let k = &mut known[*id as usize];
            k[0] = name.contains('/');
            k[1] = name
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'%' | b'-' | b':'));
            k[2] = turns_of[*id as usize].0 >= 2;
            k[3] = turns_of[*id as usize].0 >= 4;
        }
        self.known = known;
    }

    /// What each term is worth once.
    fn worth(&self, w: &Weights) -> Vec<i64> {
        self.known
            .iter()
            .zip(&self.names.word)
            .map(|(known, word)| {
                let (odds, percent) = if *word {
                    (&w.words, w.word_percent)
                } else {
                    (&w.terms, 100)
                };
                let on = known.iter().zip(&odds.features).filter(|(k, _)| **k);
                chance(odds.base + on.map(|(_, adds)| adds).sum::<i32>()) * percent / 100
            })
            .collect()
    }
}

/// The terms a conversation holds and what is known of each (an ordinary word is led by a space), for fitting the
/// weights.
#[cfg(feature = "turnrun")]
pub fn features(turns: &[Turn]) -> std::collections::BTreeMap<String, Vec<u8>> {
    let book = Book::open(turns);
    book.names
        .ids
        .iter()
        .map(|(name, id)| {
            (
                name.clone(),
                book.known[*id as usize].iter().map(|k| u8::from(*k)).collect(),
            )
        })
        .collect()
}

// ---------------------------------------------------------------- picking

struct Picker<'a> {
    book: &'a Book<'a>,
    worth: Vec<i64>,
    picked: Vec<bool>,
    held: Vec<bool>,
    /// Whether a turn, and each part of it, already has its opening words in the record; and each text a slice of it.
    opened: Vec<[bool; PARTS + 1]>,
    begun: Vec<bool>,
    used: usize,
}

impl<'a> Picker<'a> {
    fn new(book: &'a Book<'a>, weights: &Weights) -> Self {
        Picker {
            book,
            worth: book.worth(weights),
            picked: vec![false; book.units.len()],
            held: vec![false; book.names.word.len()],
            opened: vec![[false; PARTS + 1]; book.turns.len()],
            begun: vec![false; book.texts],
            used: 0,
        }
    }

    /// The unit and the line it is read under, less what is already picked.
    fn with_lead(&self, unit: usize) -> impl Iterator<Item = usize> + use<'_> {
        [self.book.units[unit].under, Some(unit)]
            .into_iter()
            .flatten()
            .filter(|u| !self.picked[*u])
    }

    /// The most the record can grow by when this unit is picked: its text, the marks around it and, where it is the
    /// first of its turn or part, the words that open that.
    fn cost(&self, unit: usize) -> usize {
        let u = &self.book.units[unit];
        let turn = &self.book.turns[u.turn];
        let mut cost = 0;
        for id in self.with_lead(unit) {
            let u = &self.book.units[id];
            cost += u.end - u.start + MARK;
        }
        if !self.begun[u.text] {
            cost += MARK + 3; // the mark it may open with, and what stands around a command or a step
        }
        let opened = &self.opened[u.turn];
        if !opened[PARTS] {
            cost += turn.head.len() + MARK + turn.lines.map_or(0, |(a, b)| lines_label(a, b).len());
            if !turn.undone.is_empty() {
                cost += UNDONE.len() + turn.undone.len();
            }
            if turn.ended_badly {
                cost += turn.reply_head.len() + MARK;
            }
        }
        if !opened[u.part as usize] {
            cost += 1 + match u.part {
                Part::Said => 0,
                Part::Reply => turn.reply_head.len(),
                Part::Failed => FAILED_HEAD.len(),
                Part::Command => COMMAND_HEAD.len(),
                Part::Step => STEP_HEAD.len(),
            };
        }
        cost
    }

    fn gain(&self, unit: usize) -> i64 {
        let ids: Vec<usize> = self.with_lead(unit).collect();
        let mut sum = 0;
        for (n, id) in ids.iter().enumerate() {
            for t in &self.book.units[*id].terms {
                let counted = n > 0 && self.book.units[ids[0]].terms.binary_search(t).is_ok();
                if !self.held[*t as usize] && !counted {
                    sum += self.worth[*t as usize];
                }
            }
        }
        sum
    }

    fn take(&mut self, unit: usize, limit: usize) -> bool {
        if self.picked[unit] {
            return true;
        }
        let cost = self.cost(unit);
        if self.used + cost > limit {
            return false;
        }
        self.used += cost;
        let ids: Vec<usize> = self.with_lead(unit).collect();
        for id in ids {
            let u = &self.book.units[id];
            self.picked[id] = true;
            u.terms.iter().for_each(|t| self.held[*t as usize] = true);
            self.opened[u.turn][PARTS] = true;
            self.opened[u.turn][u.part as usize] = true;
            self.begun[u.text] = true;
        }
        true
    }

    /// Takes units in the order given, up to `limit` bytes in all and `each` bytes of any one turn.
    fn take_in_order(&mut self, units: impl Iterator<Item = usize>, limit: usize, each: usize) {
        let mut spent = vec![0; self.book.turns.len()];
        for unit in units {
            let u = &self.book.units[unit];
            let (turn, size) = (u.turn, u.end - u.start);
            if !self.picked[unit] && spent[turn] + size <= each && self.take(unit, limit) {
                spent[turn] += size;
            }
        }
    }

    /// Picks from `units` by worth per byte until none fits or none adds anything (Minoux's lazy evaluation). What a
    /// unit is worth only falls as terms are held, so a bid is at worst too high, and is made again when its turn comes.
    /// Its cost falls when its turn, part, text or heading is opened by another; those bids are made again at once.
    fn take_best(&mut self, units: impl Iterator<Item = usize>, limit: usize) {
        #[derive(PartialEq, Eq)]
        struct Bid {
            gain: i64,
            cost: i64,
            unit: usize,
        }
        impl Ord for Bid {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                (self.gain * other.cost)
                    .cmp(&(other.gain * self.cost))
                    .then(self.unit.cmp(&other.unit)) // the newer first
            }
        }
        impl PartialOrd for Bid {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        let bid = |p: &Self, unit: usize| Bid {
            gain: p.gain(unit),
            cost: p.cost(unit) as i64,
            unit,
        };
        let mut open = vec![false; self.book.units.len()];
        units.for_each(|u| open[u] = !self.picked[u]);
        let mut heap: BinaryHeap<Bid> = (0..open.len()).filter(|u| open[*u]).map(|u| bid(self, u)).collect();
        while let Some(top) = heap.pop() {
            if self.picked[top.unit] || top.gain <= 0 {
                continue;
            }
            let now = bid(self, top.unit);
            if now != top {
                heap.push(now);
                continue;
            }
            let all = &self.book.units;
            let u = &all[top.unit];
            let (opened, begun) = (self.opened[u.turn], self.begun[u.text]);
            let lead = u.under.filter(|id| !self.picked[*id]).unwrap_or(top.unit);
            if !self.take(top.unit, limit) {
                continue;
            }
            let cheaper = if opened != self.opened[u.turn] {
                all.partition_point(|v| v.turn < u.turn)..all.partition_point(|v| v.turn <= u.turn)
            } else if !begun {
                all.partition_point(|v| v.text < u.text)..all.partition_point(|v| v.text <= u.text)
            } else {
                // Only the contiguous children of a newly bought heading got cheaper.
                // Re-bidding the entire text for each independent line grows the heap quadratically.
                let start = lead + 1;
                let count = all[start..].iter().take_while(|v| v.under == Some(lead)).count();
                start..start + count
            };
            heap.extend(cheaper.filter(|v| open[*v] && !self.picked[*v]).map(|v| bid(self, v)));
        }
    }
}

/// A gap's mark with what divides it from the text on both sides.
const MARK: usize = GAP.len() + 2;
const UNDONE: &str = "(changes )\n"; // with what the turn says of it
const FAILED_HEAD: &str = "failed steps: ";
const STEP_HEAD: &str = "steps: ";
const COMMAND_HEAD: &str = "commands it ran:\n";

fn lines_label(first: usize, last: usize) -> String {
    format!("[lines {first}-{last}] ")
}

/// The picked slices of one text in order: what stood between two of them, when nothing was left out there, else a
/// mark that says something was.
fn join_slices(text: &str, slices: &[(usize, usize)], all: &[(usize, usize)]) -> String {
    let mut out = String::new();
    let gone = |from: usize, to: usize| {
        let next = all.partition_point(|(start, _)| *start < from);
        all.get(next).is_some_and(|(_, end)| *end <= to)
    };
    let mut at = 0;
    for (start, end) in slices {
        let between = &text[at..*start];
        if gone(at, *start) {
            if !out.is_empty() {
                out.push(if between.contains('\n') { '\n' } else { ' ' });
            }
            out.push_str(GAP);
            out.push(if between.contains('\n') { '\n' } else { ' ' });
        } else if at > 0 {
            // only spaces and line ends: one of either says as much, and is what a unit is charged for
            out.push_str(match (between.contains('\n'), between.is_empty()) {
                (true, _) => "\n",
                (false, true) => "",
                (false, false) => " ",
            });
        }
        out.push_str(text[*start..*end].trim_end());
        // a slice cut after a sentence ends in the space that follows it
        at = *start + text[*start..*end].trim_end().len();
    }
    if gone(at, text.len()) {
        out.push(if text[at..].contains('\n') { '\n' } else { ' ' });
        out.push_str(GAP);
    }
    out
}

type Slices = Vec<(usize, usize)>;

fn show(book: &Book, picked: &[bool]) -> String {
    let mut out = String::new();
    let mut units = book.units.iter().enumerate().peekable();
    for (n, turn) in book.turns.iter().enumerate() {
        let mut parts: Vec<(Part, usize, Slices, Slices)> = Vec::new(); // a text's picked slices, and all of them
        while let Some((id, unit)) = units.next_if(|(_, u)| u.turn == n) {
            if parts
                .last()
                .is_none_or(|(part, nth, ..)| (*part, *nth) != (unit.part, unit.nth))
            {
                parts.push((unit.part, unit.nth, Vec::new(), Vec::new()));
            }
            let last = parts.last_mut().unwrap();
            last.3.push((unit.start, unit.end));
            if picked[id] {
                last.2.push((unit.start, unit.end));
            }
        }
        if parts.iter().all(|(_, _, picked, _)| picked.is_empty()) {
            continue;
        }
        let text = |part: Part, nth: usize| part_text(turn, part, nth);
        let shown = |part: Part| parts.iter().filter(move |p| p.0 == part);
        out.push_str(&turn.head);
        if let Some((a, b)) = turn.lines {
            out.push_str(&lines_label(a, b));
        }
        match shown(Part::Said).find(|p| !p.2.is_empty()) {
            Some((part, nth, picked, all)) => out.push_str(&join_slices(text(*part, *nth), picked, all)),
            None => out.push_str(GAP),
        }
        out.push('\n');
        if let Some((part, nth, picked, all)) = shown(Part::Reply).find(|p| !p.2.is_empty()) {
            out.push_str(&turn.reply_head);
            out.push_str(&join_slices(text(*part, *nth), picked, all));
            out.push('\n');
        } else if turn.ended_badly {
            out.push_str(&turn.reply_head);
            out.push_str(if turn.reply.is_empty() { "" } else { GAP });
            out.push('\n');
        }
        if !turn.undone.is_empty() {
            out.push_str(&format!("(changes {})\n", turn.undone));
        }
        for (part, head) in [(Part::Failed, FAILED_HEAD), (Part::Step, STEP_HEAD)] {
            let steps: Vec<String> = shown(part)
                .filter(|p| !p.2.is_empty())
                .map(|(part, nth, picked, all)| join_slices(text(*part, *nth), picked, all))
                .collect();
            if !steps.is_empty() {
                out.push_str(&format!("{head}{}\n", steps.join(" | ")));
            }
        }
        let commands: Vec<String> = shown(Part::Command)
            .filter(|p| !p.2.is_empty())
            .map(|(part, nth, picked, all)| format!("$ {}\n", join_slices(text(*part, *nth), picked, all)))
            .collect();
        if !commands.is_empty() {
            out.push_str(COMMAND_HEAD);
            commands.iter().for_each(|c| out.push_str(c));
        }
    }
    out
}

/// One line of files, the last touched first, each with the last turn that touched it, within `room` bytes.
fn file_line(label: &str, files: &[(&str, usize)], turns: &[Turn], ids: &[usize], room: usize) -> String {
    let mut line = String::new();
    let mut left = files.len();
    for (name, turn) in files {
        let of = &turns[*turn];
        let undone = if !of.undone.is_empty() && !of.left.iter().any(|left| left == name) {
            ", taken back with /undo"
        } else {
            ""
        };
        let next = format!(
            "{}{name} (#{}{undone})",
            if line.is_empty() { "" } else { ", " },
            ids[*turn]
        );
        if label.len() + line.len() + next.len() + 24 > room {
            break;
        }
        line.push_str(&next);
        left -= 1;
    }
    match (line.is_empty(), left) {
        (true, _) => String::new(),
        (_, 0) => format!("{label}{line}\n"),
        (_, n) => format!("{label}{line} and {n} more\n"),
    }
}

/// Files the turns name, the last turn that did first, each once and not one of `but`.
fn last_first<'a>(
    turns: &'a [Turn],
    of: impl Fn(&'a Turn) -> &'a [String],
    but: &[(&str, usize)],
) -> Vec<(&'a str, usize)> {
    let mut seen: BTreeSet<&str> = but.iter().map(|(f, _)| *f).collect();
    let mut out = Vec::new();
    for (n, turn) in turns.iter().enumerate().rev() {
        out.extend(
            of(turn)
                .iter()
                .rev()
                .filter(|f| seen.insert(f))
                .map(|f| (f.as_str(), n)),
        );
    }
    out
}

/// `#4, #6 to #9`: the turns nothing was picked from.
fn left_out(ids: &[usize], shown: &[bool]) -> String {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (n, id) in ids.iter().enumerate().filter(|(n, _)| !shown[*n]) {
        match runs.last_mut() {
            Some((_, last)) if n > 0 && !shown[n - 1] && *last == ids[n - 1] => *last = *id,
            _ => runs.push((*id, *id)),
        }
    }
    let runs: Vec<String> = runs
        .into_iter()
        .map(|(a, b)| {
            if a == b {
                format!("#{a}")
            } else {
                format!("#{a} to #{b}")
            }
        })
        .collect();
    runs.join(", ")
}

/// Per turn: whether all of the message counts as the owner's own words, prose or not. A short one was typed, whatever it
/// looks like (a path, a line of markup around a question); a long one with no prose in it has nothing better to show.
fn typed_messages(book: &Book) -> Vec<bool> {
    let short = |t: &Turn| t.said.len() <= OWNER_BYTES;
    let mut prose = vec![false; book.turns.len()];
    let mut names = vec![false; book.turns.len()];
    for u in book.units.iter().filter(|u| u.part == Part::Said) {
        prose[u.turn] |= u.prose;
        names[u.turn] |= !u.terms.is_empty();
    }
    (0..prose.len())
        .map(|t| short(&book.turns[t]) || (!prose[t] && names[t]))
        .collect()
}

/// The record of `turns`, oldest first, in at most `budget` bytes. `ids` are the turns' numbers. None when the budget
/// is too small to hold anything worth sending.
pub fn select(turns: &[Turn], ids: &[usize], budget: usize, weights: &Weights) -> Option<String> {
    let book = Book::open(turns);
    let newest = turns.len().checked_sub(1)?;
    let mut pick = Picker::new(&book, weights);
    let changed = last_first(turns, |t| &t.changed, &[]);
    let read = last_first(turns, |t| &t.read, &changed);
    // the files are the one thing told of every turn, in at most a tenth of the budget for each line
    let changed_line = file_line("files changed: ", &changed, turns, ids, budget / 10);
    let read_line = file_line("files read: ", &read, turns, ids, budget / 12);
    for t in terms(&changed_line).into_iter().chain(terms(&read_line)) {
        if let Some(id) = book.names.ids.get(&t) {
            pick.held[*id as usize] = true;
        }
    }
    let room = budget.checked_sub(changed_line.len() + read_line.len() + CLOSING_BYTES)?;
    let units = &book.units;
    let everything = || 0..units.len();
    let of = |keep: &dyn Fn(&Unit) -> bool| -> Vec<usize> { (0..units.len()).filter(|u| keep(&units[*u])).collect() };
    if weights.floor {
        // the newest turn, whole where it fits its share
        let last = of(&|u| u.turn == newest && matches!(u.part, Part::Said | Part::Reply));
        let share = room * NEWEST_PERCENT / 100;
        if last.iter().map(|u| units[*u].end - units[*u].start + 1).sum::<usize>() + 80 <= share {
            pick.take_in_order(last.into_iter(), room, usize::MAX);
        } else {
            pick.take_in_order(of(&|u| u.turn == newest && u.rule).into_iter(), share / 2, usize::MAX);
            pick.take_best(last.into_iter(), share);
        }
        pick.used = show(&book, &pick.picked).len();
        // the owner's words: the first request, then rules and the rest, the newest message first
        let typed = typed_messages(&book);
        let limit = pick.used + room * OWNER_PERCENT / 100;
        let first = of(&|u| u.turn == 0 && u.part == Part::Said && (u.prose || typed[0]));
        pick.take_in_order(first.into_iter(), limit, FIRST_BYTES);
        let newest_first = |mut units_of: Vec<usize>| {
            units_of.sort_by_key(|u| (std::cmp::Reverse(units[*u].turn), *u));
            units_of
        };
        pick.take_in_order(newest_first(of(&|u| u.rule)).into_iter(), limit, RULE_BYTES);
        let said = of(&|u| u.part == Part::Said && turns[u.turn].owner && (u.prose || typed[u.turn]));
        pick.take_in_order(newest_first(said).into_iter(), limit, OWNER_BYTES);
        // A failed check can contain no new terms at all once the command is known.
        // Keep the latest failure before spending spare room on successful steps.
        if let Some(failed) = units.iter().rposition(|u| u.part == Part::Failed) {
            pick.take(failed, room);
        }
        let limit = pick.used + room * TALK_PERCENT / 100;
        let talk = of(&|u| u.part == Part::Reply && turns[u.turn].talk);
        pick.take_in_order(newest_first(talk).into_iter(), limit.min(room), usize::MAX);
    }
    // A unit is charged the most it can add. What the record really came to leaves room for a little more.
    let mut out = String::new();
    loop {
        if weights.by_age {
            let mut all: Vec<usize> = everything().collect();
            all.sort_by_key(|u| (std::cmp::Reverse(units[*u].turn), *u));
            pick.take_in_order(all.into_iter(), room, usize::MAX);
        } else {
            pick.take_best(everything(), room);
        }
        let before = std::mem::replace(&mut out, show(&book, &pick.picked)).len();
        pick.used = out.len();
        if out.len() <= before + budget / 100 {
            break;
        }
    }
    if !pick.picked.contains(&true) {
        return None;
    }
    let shown: Vec<bool> = pick.opened.iter().map(|o| o[PARTS]).collect();
    out.push_str(&changed_line);
    out.push_str(&read_line);
    let gone = left_out(ids, &shown);
    if !gone.is_empty() {
        let line = format!("turns left out: {gone}\n");
        if out.len() + line.len() <= budget {
            out.push_str(&line);
        }
    }
    (out.len() <= budget).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(id: usize, said: &str, reply: &str) -> Turn {
        Turn {
            head: format!("#{id} · the owner to codex: "),
            reply_head: "codex: ".into(),
            owner: true,
            said: said.into(),
            reply: reply.into(),
            lines: Some((id * 10, id * 10 + 9)),
            ..Turn::default()
        }
    }

    fn pick(turns: &[Turn], budget: usize) -> Option<String> {
        let ids: Vec<usize> = (1..=turns.len()).collect();
        select(turns, &ids, budget, &Weights::default())
    }

    /// Numbers from a fixed seed (xorshift): the same conversations on every run.
    struct Dice(u64);
    impl Dice {
        fn roll(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn text(&mut self, lines: usize) -> String {
            const BITS: [&str; 18] = [
                "Never touch `cli/src/lib.rs` again. ",
                "we fixed the parser",
                "RATE_LIMIT_MS=2500",
                "🦀 naïve “quotes” ",
                "12:04:55.120 ERROR worker-3 timeout after 5000ms",
                "\n\n",
                "# Findings\n",
                "- a point:\n",
                "| a | b |\n",
                "```\ncargo test --locked\n```\n",
                "é",
                "https://example.com/a/b?c=d ",
                "日本語のテキスト。",
                "ok. Then we ship. ",
                "x_y::Z",
                "    indented code()",
                "Please keep the retry budget at 3 tries. ",
                "\n",
            ];
            (0..lines).map(|_| BITS[self.roll(BITS.len())]).collect()
        }

        fn conversation(&mut self) -> Vec<Turn> {
            (1..=2 + self.roll(9))
                .map(|id| {
                    let (said, reply) = (self.roll(12), self.roll(60));
                    let mut t = turn(id, &self.text(said), &self.text(reply));
                    t.commands = (0..self.roll(5)).map(|_| self.text(4)).collect();
                    t.steps = (0..self.roll(3)).map(|_| self.text(2)).collect();
                    t.failed = (0..self.roll(3)).map(|_| self.text(2)).collect();
                    t.changed = (0..self.roll(4)).map(|n| format!("src/part_{n}.rs")).collect();
                    t.talk = self.roll(4) == 0;
                    t.owner = self.roll(5) > 0;
                    t
                })
                .collect()
        }
    }

    #[test]
    fn a_record_never_outgrows_its_budget_and_is_the_same_every_time() {
        let mut dice = Dice(0x9E37_79B9);
        let mut told = 0;
        for _ in 0..400 {
            let turns = dice.conversation();
            let budget = 200 + dice.roll(6_000);
            let record = pick(&turns, budget);
            assert_eq!(record, pick(&turns, budget));
            if let Some(record) = record {
                assert!(record.len() <= budget, "{} of {budget} bytes:\n{record}", record.len());
                told += 1;
            }
        }
        assert!(told > 300, "only {told} of 400 conversations gave a record");
    }

    #[test]
    fn nothing_is_told_that_was_not_said() {
        let mut dice = Dice(0xDEAD_BEEF);
        for _ in 0..200 {
            let turns = dice.conversation();
            let Some(record) = pick(&turns, 300 + dice.roll(4_000)) else {
                continue;
            };
            let source: String = turns
                .iter()
                .flat_map(|t| {
                    let parts = [&t.head, &t.reply_head, &t.said, &t.reply];
                    parts
                        .into_iter()
                        .chain(&t.commands)
                        .chain(&t.steps)
                        .chain(&t.failed)
                        .cloned()
                })
                .collect::<Vec<_>>()
                .join("\n");
            let source: String = source.split_whitespace().collect();
            let own = [
                "files changed: ",
                "files read: ",
                "turns left out: ",
                FAILED_HEAD,
                STEP_HEAD,
                COMMAND_HEAD.trim_end(),
            ];
            for line in record.lines().filter(|l| !own.iter().any(|head| l.starts_with(head))) {
                let line = line.split_once("[lines ").map_or(line.to_string(), |(head, rest)| {
                    format!("{head}{}", rest.split_once("] ").map_or("", |(_, said)| said))
                });
                let line = ["$ ", "codex: "]
                    .iter()
                    .find_map(|head| line.strip_prefix(head))
                    .unwrap_or(&line);
                for piece in line.split(GAP).flat_map(|piece| piece.split(" | ")) {
                    // what the owner said and a turn's own opening stand on one line
                    let piece = piece
                        .split_once(": ")
                        .filter(|(head, _)| head.starts_with('#'))
                        .map_or(piece, |(_, p)| p);
                    let bare: String = piece.split_whitespace().collect();
                    assert!(source.contains(&bare), "{piece:?} was never said:\n{record}");
                }
            }
        }
    }

    #[test]
    fn the_owners_rules_survive_forty_turns_of_pasted_logs() {
        let log: String = (0..60)
            .map(|n| format!("2026-12-01 12:00:{n:02}.{n:03} INFO pool-{n} request done in {n}ms\n"))
            .collect();
        let mut turns: Vec<Turn> = (1..=40)
            .map(|id| {
                turn(
                    id,
                    &format!("here is run {id}\n{log}"),
                    &format!("Run {id} is fine. {}", "It went well. ".repeat(40)),
                )
            })
            .collect();
        turns[2].said = format!("{log}\nNever deploy on a Friday.\n{log}");
        turns[19].said = format!("Correction: the port is 8443, not 8080.\n{log}");
        turns[30].said = "From now on answer in French.".into();
        let record = pick(&turns, 12_000).unwrap();
        for rule in [
            "Never deploy on a Friday.",
            "the port is 8443, not 8080.",
            "From now on answer in French.",
        ] {
            assert!(record.contains(rule), "lost {rule:?}:\n{record}");
        }
        // the newest turn is told whole, log and all; the 39 before it are not
        assert_eq!(
            record.matches("pool-59").count(),
            1,
            "a pasted log took room:\n{record}"
        );
    }

    #[test]
    fn a_short_message_is_kept_whatever_it_looks_like() {
        let chatter = "That went as planned and nothing about it needs another look from anyone here. ".repeat(12);
        let mut turns: Vec<Turn> = (1..=12).map(|id| turn(id, "go on", &chatter)).collect();
        turns[3].said = "<thread>\n    <message from=\"owner\">so what changed</message>\n</thread>".into();
        turns[5].said = "x=1;y=2".into();
        turns[6].said = "Example only:\n```sh\nrun example\n```\n~~~text\nend\n~~~".into();
        let record = pick(&turns, 3_000).unwrap();
        assert!(
            record.contains(&turns[6].said)
                && record.contains("so what changed</message>")
                && record.contains("x=1;y=2"),
            "{record}"
        );
    }

    #[test]
    fn a_detail_the_turns_keep_using_beats_newer_chatter() {
        let chatter = "That went as planned and nothing about it needs another look from anyone here. ".repeat(12);
        let mut turns: Vec<Turn> = (1..=12).map(|id| turn(id, "go on", &chatter)).collect();
        for n in [1, 2, 4] {
            turns[n].reply =
                format!("{chatter}\nThe limiter lives in `gateway/limits.rs` and reads BURST_WINDOW_MS.\n{chatter}");
        }
        let record = pick(&turns, 4_000).unwrap();
        assert!(record.contains("reads BURST_WINDOW_MS"), "{record}");
        assert_eq!(
            record.matches("reads BURST_WINDOW_MS").count(),
            1,
            "told once is enough:\n{record}"
        );
    }

    #[test]
    fn a_cut_is_marked_and_says_where_the_rest_is() {
        let filler = "Some words that carry little of what matters to anyone reading. ".repeat(30);
        let mut turns = vec![
            turn(1, "start", &format!("{filler}\nset MAX_OPEN_FILES to 4096\n{filler}")),
            turn(2, "and?", &filler),
            turn(3, "ok", "done"),
        ];
        turns[1].reply.clear();
        turns[1].said = "=".repeat(5_000); // nothing in it can be taken: the turn is named as left out
        let record = pick(&turns, 1_100).unwrap();
        assert!(
            record.contains(&format!("{GAP}\nset MAX_OPEN_FILES to 4096\n{GAP}")),
            "{record}"
        );
        assert!(
            record.contains("#1 · the owner to codex: [lines 10-19] start"),
            "{record}"
        );
        assert!(record.contains("turns left out: #2\n"), "{record}");
    }

    #[test]
    fn files_name_the_last_turn_that_touched_them_and_say_when_undo_took_it_back() {
        let mut turns = vec![turn(1, "start", "done"), turn(2, "more", "done"), turn(3, "ok", "done")];
        turns[0].changed = vec!["src/a.rs".into(), "src/b.rs".into()];
        turns[1].changed = vec!["src/b.rs".into()];
        turns[1].undone = "taken back with /undo".into();
        turns[2].read = vec!["src/b.rs".into(), "README.md".into()];
        let record = pick(&turns, 3_000).unwrap();
        assert!(
            record.contains("files changed: src/b.rs (#2, taken back with /undo), src/a.rs (#1)\n"),
            "{record}"
        );
        assert!(record.contains("files read: README.md (#3)\n"), "{record}");
        turns[2].changed.push("src/b.rs".into());
        let record = pick(&turns, 3_000).unwrap();
        assert!(record.contains("src/b.rs (#3)"), "{record}");
        let second = record.split_once("#2 ·").unwrap().1.split_once("#3 ·").unwrap().0;
        assert!(second.contains("(changes taken back with /undo)\n"), "{record}");
    }

    #[test]
    fn a_picked_line_brings_the_line_it_is_read_under() {
        let filler = "Some words that carry little of what matters to anyone reading. ".repeat(30);
        let reply = format!("{filler}\n## Not done yet\n- wire `queue/drain.rs` to SHUTDOWN_GRACE_S\n\n{filler}");
        let turns = [
            turn(1, "start", &reply),
            turn(2, "go on", "`queue/drain.rs` uses SHUTDOWN_GRACE_S?"),
        ];
        let mut turns = turns.to_vec();
        turns.push(turn(3, "ok", "done"));
        let record = pick(&turns, 1_000).unwrap();
        if record.contains("- wire `queue/drain.rs`") {
            assert!(record.contains("## Not done yet\n- wire"), "{record}");
        }
        let book = Book::open(&turns);
        let wire = book
            .units
            .iter()
            .find(|u| reply[u.start.min(reply.len())..].starts_with("- wire"))
            .unwrap();
        let lead = &book.units[wire.under.expect("a point is read under its heading")];
        assert_eq!(&reply[lead.start..lead.end], "## Not done yet");
    }

    #[test]
    fn lines_that_may_hold_a_credential_are_left_out_of_commands() {
        for line in [
            "export API_KEY=abc123",
            "curl -H 'Authorization: Bearer abc' https://x.test",
            "psql postgres://me:pw@host/db",
            "gh auth login --with-token",
            "OPENAI=sk-abc123 run",
            "echo ghp_abcdef",
            "mysql --password=x",
            "curl -u sample:example https://example.org",
            "export API_KEY=\\\nexample",
            "-----BEGIN PRIVATE KEY-----\nexample\n-----END PRIVATE KEY-----",
            "login aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3",
        ] {
            assert_eq!(without_secrets(line), "", "{line}");
        }
        for line in [
            "cargo test --locked",
            "grep max_tokens src/a.rs",
            "git show 8739d64c1f0b6b5a4d3c2b1a0f9e8d7c6b5a4d3c",
            "run task-sk-1",
            "curl https://example.com/a@b",
        ] {
            assert_eq!(without_secrets(line), line);
        }
        assert_eq!(
            step_without_secrets("✗ $ mysql --password=x · exit 1"),
            format!("✗ {HIDDEN} · exit 1")
        );
        assert_eq!(
            step_without_secrets("◌ $ curl -H 'X-Token: abc'"),
            format!("◌ {HIDDEN}")
        );
        assert_eq!(
            step_without_secrets("✗ Count the tokens · exit 1"),
            "✗ Count the tokens · exit 1"
        );
        let kept = without_secrets("cd app\nexport DB_PASSWORD=x\nmake BUILD_ID=77 run");
        assert_eq!(kept, format!("cd app\n{HIDDEN}\nmake BUILD_ID=77 run"));
        let mut turns = vec![turn(1, "start", "done"), turn(2, "ok", "done")];
        turns[0].commands = vec![kept];
        let record = pick(&turns, 800).unwrap();
        assert!(record.contains("make BUILD_ID=77 run"), "{record}");
        assert!(!record.contains("credential") && record.contains(GAP), "{record}");
    }

    #[test]
    fn terms_are_what_the_replay_script_calls_terms() {
        // tests/test_record_replay.py holds scripts/record_replay.py to the same list
        let cases: Vec<(String, Vec<String>)> =
            serde_json::from_str(include_str!("../../tests/record_terms.json")).unwrap();
        for (text, want) in cases {
            assert_eq!(terms(&text).into_iter().collect::<Vec<_>>(), want, "{text:?}");
        }
    }

    #[test]
    fn ordinary_words_are_not_what_a_sentence_is_about() {
        assert_eq!(
            words("Where should the Limiter wait?"),
            BTreeSet::from(["limiter".to_string()])
        );
        assert!(
            STOP.iter()
                .all(|w| w.len() >= 4 && w.bytes().all(|b| b.is_ascii_lowercase()))
        );
    }

    #[test]
    fn the_best_unit_left_is_always_the_one_picked() {
        let mut dice = Dice(0x51_7C_C1_B7);
        for _ in 0..150 {
            let turns = dice.conversation();
            let book = Book::open(&turns);
            let limit = 200 + dice.roll(3_000);
            let mut lazy = Picker::new(&book, &Weights::default());
            lazy.take_best(0..book.units.len(), limit);
            // the same by weighing every unit again before each pick
            let mut plain = Picker::new(&book, &Weights::default());
            while let Some(best) = (0..book.units.len())
                .filter(|u| !plain.picked[*u] && plain.gain(*u) > 0 && plain.used + plain.cost(*u) <= limit)
                .max_by(|a, b| {
                    let worth = |x: usize, y: usize| plain.gain(x) * plain.cost(y) as i64;
                    worth(*a, *b).cmp(&worth(*b, *a)).then(a.cmp(b))
                })
            {
                assert!(plain.take(best, limit));
            }
            assert_eq!(lazy.picked, plain.picked);
        }
    }

    #[test]
    fn spaces_between_two_picked_lines_take_no_room() {
        let mut turns = vec![turn(1, "start", "done"), turn(2, "ok", "done")];
        turns[0].said = format!("Keep this{}\nNever deploy.", " ".repeat(800));
        let record = pick(&turns, 500).unwrap();
        assert!(record.contains("Keep this\nNever deploy."), "{record}");
    }

    #[test]
    fn repeating_a_command_in_the_request_does_not_hide_its_failed_exit() {
        let mut turns = vec![turn(1, "make test · exit 1", "done"), turn(2, "continue", "ok")];
        turns[0].failed.push("✗ $ make test · exit 1".into());
        let record = pick(&turns, 900).unwrap();
        assert!(record.contains("failed steps: ✗ $ make test · exit 1"), "{record}");
    }

    #[test]
    fn a_turn_that_ended_badly_says_so_even_when_its_reply_is_left_out() {
        let mut turns = vec![
            turn(1, "start", ""),
            turn(2, "again", "well then"),
            turn(3, "ok", "done"),
        ];
        turns[0].reply_head = "codex: (failed: exit 143)".into();
        turns[1].reply_head = "codex (stopped before it finished; what it said by then): ".into();
        (turns[0].ended_badly, turns[1].ended_badly) = (true, true);
        let record = pick(&turns, 900).unwrap();
        assert!(record.contains("start\ncodex: (failed: exit 143)\n"), "{record}");
        assert!(
            record.contains(&format!("again\n{}{GAP}\n", turns[1].reply_head)),
            "{record}"
        );
    }

    #[test]
    fn what_a_person_types_is_told_from_what_they_paste() {
        for typed in [
            "the port is 8443, not 8080",
            "Never edit `cli/src/lib.rs`.",
            "ok go on",
            "fix it",
        ] {
            assert!(is_prose(typed), "{typed}");
        }
        for pasted in [
            "2026-12-01 12:00:01.250 INFO pool-3 request done in 12ms",
            "    return x if x else y",
            "{\"a\": [1, 2, 3], \"b\": {\"c\": 4}}",
            "+-----+-----+",
            "",
        ] {
            assert!(!is_prose(pasted), "{pasted}");
        }
    }

    #[test]
    fn a_chance_rises_with_its_log_odds() {
        assert!((-900..500).all(|x| chance(x) <= chance(x + 1)));
        assert_eq!((chance(-800), chance(0), chance(400)), (34, 50_000, 98_201));
    }
}
