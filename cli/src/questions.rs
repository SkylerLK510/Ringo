//! Structured multiple-choice questions asked by Claude (`AskUserQuestion`) and Codex
//! (`item/tool/requestUserInput`).
//!
//! Keeps parsing, version gating, card interaction state, and response payload encoding out of
//! `tui.rs` so both the terminal and any future front end share the same rules.

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Codex CLI versions whose `ToolRequestUserInputParams` / `ToolRequestUserInputResponse` schema
/// has been checked against `codex app-server generate-json-schema`.
pub const SUPPORTED_CODEX_QUESTION_VERSIONS: &[&str] = &["0.179.0", "0.180.0"];

/// Maximum questions accepted in one card.
pub const MAX_QUESTIONS: usize = 4;

/// Maximum choices accepted in one question: each has a number key, and "Something else" the last.
pub const MAX_OPTIONS: usize = 8;

/// How long `codex --version` may take before the binary counts as one Ringo does not know.
const VERSION_WAIT: Duration = Duration::from_secs(5);

/// A single selectable choice in a question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

/// One question from Claude or Codex, normalized for display and answer encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// Codex: `question.id`; Claude: `question.question`.
    pub id: String,
    pub header: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    /// True when more than one option may be chosen (Claude `multiSelect`).
    pub multi: bool,
    /// True when free-text "Something else" is allowed (Claude always; Codex `isOther`).
    pub allow_other: bool,
}

/// Whether `version` (e.g. `"0.179.0"`) has a verified `requestUserInput` schema.
pub fn codex_question_schema_supported(version: &str) -> bool {
    let clean = version.trim().trim_start_matches('v');
    SUPPORTED_CODEX_QUESTION_VERSIONS.contains(&clean)
}

/// Extracts a dotted version token from `codex --version` output (e.g. `"codex-cli 0.179.0"`).
pub fn parse_codex_cli_version(output: &str) -> Option<String> {
    output.split_whitespace().find_map(|tok| {
        let trimmed = tok.trim_start_matches('v');
        let mut parts = trimmed.split('.');
        let ok = parts
            .next()
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            && parts
                .next()
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        ok.then(|| trimmed.to_string())
    })
}

type VersionCacheKey = (std::path::PathBuf, Option<std::time::SystemTime>);
type VersionCache = Mutex<HashMap<VersionCacheKey, Option<String>>>;

/// Probes `program --version` (cached per program path and mtime) to decide whether Codex's
/// experimental `requestUserInput` schema is known for this binary.
pub fn codex_supports_questions(program: &Path) -> bool {
    static CACHE: OnceLock<VersionCache> = OnceLock::new();
    let mtime = std::fs::metadata(program).and_then(|m| m.modified()).ok();
    let key = (program.to_path_buf(), mtime);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cached = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
    let version = match cached {
        Some(v) => v,
        None => {
            let detected = probe_version(program);
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, detected.clone());
            detected
        }
    };
    version.as_deref().is_some_and(codex_question_schema_supported)
}

/// `program --version`, without the owner's keys and never waited on for longer than `VERSION_WAIT`.
fn probe_version(program: &Path) -> Option<String> {
    let mut ask = Command::new(program);
    ask.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::agent_env(&mut ask);
    let mut child = ask.spawn().ok()?;
    let deadline = Instant::now() + VERSION_WAIT;
    let mut pause = Duration::from_millis(2);
    let done = loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(25));
            }
            Ok(Some(status)) => break status.success(),
            _ => break false,
        }
    };
    if !done {
        let _ = (child.kill(), child.wait());
        return None;
    }
    let mut said = [0; 256];
    let n = std::io::Read::read(&mut child.stdout.take()?, &mut said).ok()?;
    parse_codex_cli_version(&String::from_utf8_lossy(&said[..n]))
}

/// Refuses a card whose answers could not be told apart: they go back by this name.
fn refuse_twins(questions: &[Question]) -> Result<(), String> {
    for (i, q) in questions.iter().enumerate() {
        if questions[..i].iter().any(|other| other.id == q.id) {
            return Err(format!(
                "two questions share one name: {}",
                crate::parse::short(&q.id, 80)
            ));
        }
    }
    Ok(())
}

/// Parses Claude's `AskUserQuestion` tool input into normalized [`Question`] entries.
pub fn parse_claude_questions(input: &Value) -> Result<Vec<Question>, String> {
    let raw = input
        .get("questions")
        .and_then(Value::as_array)
        .ok_or("AskUserQuestion has no questions array")?;
    if raw.is_empty() || raw.len() > MAX_QUESTIONS {
        return Err(format!(
            "AskUserQuestion must have 1 to {MAX_QUESTIONS} questions (got {})",
            raw.len()
        ));
    }
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let prompt = item
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("AskUserQuestion entry has no question text")?
            .to_string();
        let header = item
            .get("header")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let multi = item.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
        let options = parse_options(item.get("options"))?;
        out.push(Question {
            id: prompt.clone(),
            header,
            prompt,
            options,
            multi,
            allow_other: true,
        });
    }
    refuse_twins(&out)?;
    Ok(out)
}

/// Parses Codex's `item/tool/requestUserInput` params into normalized [`Question`] entries.
/// Fails closed if any question sets `isSecret: true` or if the count is outside `1..=4`.
pub fn parse_codex_questions(params: &Value) -> Result<Vec<Question>, String> {
    let raw = params
        .get("questions")
        .and_then(Value::as_array)
        .ok_or("requestUserInput has no questions array")?;
    if raw.is_empty() || raw.len() > MAX_QUESTIONS {
        return Err(format!(
            "requestUserInput must have 1 to {MAX_QUESTIONS} questions (got {})",
            raw.len()
        ));
    }
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        if item.get("isSecret").and_then(Value::as_bool) == Some(true) {
            return Err("Ringo refuses secret questions until secret handling is built".into());
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("requestUserInput entry has no id")?
            .to_string();
        let prompt = item
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("requestUserInput entry has no question text")?
            .to_string();
        let header = item
            .get("header")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let allow_other = item.get("isOther").and_then(Value::as_bool).unwrap_or(false);
        let options = match item.get("options") {
            Some(Value::Null) | None => Vec::new(),
            Some(v) => parse_options(Some(v))?,
        };
        if options.is_empty() && !allow_other {
            return Err(format!("question `{id}` has neither options nor isOther"));
        }
        out.push(Question {
            id,
            header,
            prompt,
            options,
            multi: false,
            allow_other,
        });
    }
    refuse_twins(&out)?;
    Ok(out)
}

fn parse_options(raw: Option<&Value>) -> Result<Vec<QuestionOption>, String> {
    let arr = raw
        .and_then(Value::as_array)
        .ok_or("question options must be an array")?;
    if arr.len() > MAX_OPTIONS {
        return Err(format!(
            "a question may have {MAX_OPTIONS} choices at most (got {})",
            arr.len()
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for opt in arr {
        let label = opt
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("question option has no label")?
            .to_string();
        let description = opt.get("description").and_then(Value::as_str).unwrap_or("").to_string();
        out.push(QuestionOption { label, description });
    }
    Ok(out)
}

/// Formats a one-line summary of the questions for logs.
pub fn summarize(questions: &[Question]) -> String {
    questions
        .iter()
        .map(|q| {
            if q.header.is_empty() {
                q.prompt.as_str()
            } else {
                q.header.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Encodes Claude's `AskUserQuestion` `updatedInput`, preserving the original input fields and
/// attaching `answers: { question_text: label_or_comma_joined }`.
pub fn encode_claude_updated_input(
    original: &Value,
    questions: &[Question],
    answers: &[Vec<String>],
) -> Result<Value, String> {
    if questions.len() != answers.len() {
        return Err(format!("expected {} answer(s), got {}", questions.len(), answers.len()));
    }
    let mut updated = original.as_object().cloned().unwrap_or_default();
    let mut map = Map::new();
    for (q, chosen) in questions.iter().zip(answers) {
        let joined = chosen
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if joined.is_empty() {
            return Err(format!("question `{}` has no answer", q.prompt));
        }
        map.insert(q.prompt.clone(), Value::String(joined));
    }
    updated.insert("answers".into(), Value::Object(map));
    Ok(Value::Object(updated))
}

/// Encodes Codex's `ToolRequestUserInputResponse` payload:
/// `{"answers": { "<question_id>": { "answers": ["..."] } }}`.
pub fn encode_codex_response(questions: &[Question], answers: &[Vec<String>]) -> Result<Value, String> {
    if questions.len() != answers.len() {
        return Err(format!("expected {} answer(s), got {}", questions.len(), answers.len()));
    }
    let mut map = Map::new();
    for (q, chosen) in questions.iter().zip(answers) {
        let values: Vec<Value> = chosen
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .collect();
        if values.is_empty() {
            return Err(format!("question `{}` has no answer", q.id));
        }
        map.insert(q.id.clone(), serde_json::json!({ "answers": values }));
    }
    Ok(serde_json::json!({ "answers": map }))
}

/// Outcome of advancing a [`QuestionCard`] in response to user input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardOutcome {
    Pending,
    Submit(Vec<Vec<String>>),
    Decline,
}

/// Front-end-agnostic interactive state for a 1..=4 question card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionCard {
    pub questions: Vec<Question>,
    pub current: usize,
    pub cursor: usize,
    pub selected: Vec<Vec<usize>>,
    pub other_text: Vec<String>,
    pub typing_other: bool,
}

impl QuestionCard {
    pub fn new(questions: Vec<Question>) -> Self {
        let n = questions.len();
        let typing_other = questions.first().is_some_and(|q| q.options.is_empty() && q.allow_other);
        Self {
            questions,
            current: 0,
            cursor: 0,
            selected: vec![Vec::new(); n],
            other_text: vec![String::new(); n],
            typing_other,
        }
    }

    pub fn question(&self) -> &Question {
        &self.questions[self.current]
    }

    /// Total selectable rows on the current question (options + optional "Something else").
    pub fn row_count(&self) -> usize {
        let q = self.question();
        q.options.len() + usize::from(q.allow_other)
    }

    pub fn is_other_row(&self, row: usize) -> bool {
        let q = self.question();
        q.allow_other && row == q.options.len()
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            return;
        }
        let next = (self.cursor as isize + delta).rem_euclid(count as isize) as usize;
        self.cursor = next;
    }

    pub fn select_row(&mut self, row: usize) -> CardOutcome {
        if row >= self.row_count() {
            return CardOutcome::Pending;
        }
        self.cursor = row;
        if self.is_other_row(row) {
            self.typing_other = true;
            return CardOutcome::Pending;
        }
        if self.question().multi {
            self.toggle_current();
            return CardOutcome::Pending;
        }
        self.selected[self.current] = vec![row];
        self.other_text[self.current].clear();
        self.advance_or_submit()
    }

    pub fn toggle_current(&mut self) {
        if !self.question().multi || self.is_other_row(self.cursor) {
            return;
        }
        let sel = &mut self.selected[self.current];
        if let Some(pos) = sel.iter().position(|&i| i == self.cursor) {
            sel.remove(pos);
        } else {
            sel.push(self.cursor);
            sel.sort_unstable();
        }
    }

    pub fn push_other_char(&mut self, ch: char) {
        if self.typing_other {
            self.other_text[self.current].push(ch);
        }
    }

    pub fn pop_other_char(&mut self) {
        if self.typing_other {
            self.other_text[self.current].pop();
        }
    }

    /// Cancels free-text editing if active; otherwise declines the whole card.
    pub fn cancel_or_decline(&mut self) -> CardOutcome {
        if self.typing_other && !self.question().options.is_empty() {
            self.typing_other = false;
            self.other_text[self.current].clear(); // else it would go along as an answer
            return CardOutcome::Pending;
        }
        CardOutcome::Decline
    }

    /// Confirms the highlighted choice or typed free text, advancing or submitting the card.
    pub fn confirm(&mut self) -> CardOutcome {
        if self.typing_other {
            if self.other_text[self.current].trim().is_empty() {
                return CardOutcome::Pending;
            }
            if !self.question().multi {
                self.selected[self.current].clear();
            }
            self.typing_other = false;
            return self.advance_or_submit();
        }
        if self.is_other_row(self.cursor) {
            self.typing_other = true;
            return CardOutcome::Pending;
        }
        if self.question().multi {
            if self.selected[self.current].is_empty() && self.other_text[self.current].trim().is_empty() {
                self.toggle_current();
            }
            return self.advance_or_submit();
        }
        self.selected[self.current] = vec![self.cursor];
        self.other_text[self.current].clear();
        self.advance_or_submit()
    }

    pub fn next_question(&mut self) {
        if self.current + 1 < self.questions.len() {
            self.go_to(self.current + 1);
        }
    }

    pub fn prev_question(&mut self) {
        if self.current > 0 {
            self.go_to(self.current - 1);
        }
    }

    fn go_to(&mut self, question: usize) {
        self.current = question;
        self.cursor = 0;
        self.typing_other = self.question().options.is_empty() && self.question().allow_other;
    }

    fn advance_or_submit(&mut self) -> CardOutcome {
        if self.current + 1 < self.questions.len() {
            self.go_to(self.current + 1);
            return CardOutcome::Pending;
        }
        if let Some(answers) = self.collect_answers() {
            return CardOutcome::Submit(answers);
        }
        // one was passed over (Tab): back to it, or the card could never be sent
        if let Some(open) = (0..self.questions.len()).find(|&i| self.answers_to(i).is_empty()) {
            self.go_to(open);
        }
        CardOutcome::Pending
    }

    pub fn collect_answers(&self) -> Option<Vec<Vec<String>>> {
        let all: Vec<Vec<String>> = (0..self.questions.len()).map(|i| self.answers_to(i)).collect();
        all.iter().all(|vals| !vals.is_empty()).then_some(all)
    }

    /// What is chosen and typed for one question; nothing while it is open.
    fn answers_to(&self, question: usize) -> Vec<String> {
        let options = &self.questions[question].options;
        let chosen = self.selected[question].iter().filter_map(|&at| options.get(at));
        let mut vals: Vec<String> = chosen.map(|o| o.label.clone()).collect();
        let other = self.other_text[question].trim();
        if !other.is_empty() {
            vals.push(other.to_string());
        }
        vals
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_version_gate_allows_only_known_schemas() {
        assert!(codex_question_schema_supported("0.179.0"));
        assert!(codex_question_schema_supported("v0.179.0"));
        assert!(!codex_question_schema_supported("0.178.0"));
        assert!(codex_question_schema_supported("0.180.0"));
        assert!(!codex_question_schema_supported("0.181.0"));
        assert!(!codex_question_schema_supported(""));
        assert_eq!(
            parse_codex_cli_version("codex-cli 0.179.0\n").as_deref(),
            Some("0.179.0")
        );
        assert_eq!(parse_codex_cli_version("unknown"), None);
    }

    #[test]
    fn codex_refuses_secret_questions_and_encodes_exact_shape() {
        let secret = serde_json::json!({
            "questions": [{
                "id": "tok",
                "header": "Token",
                "question": "Paste your API token",
                "isOther": true,
                "isSecret": true,
                "options": null
            }]
        });
        assert!(parse_codex_questions(&secret).is_err());

        let ok = serde_json::json!({
            "questions": [{
                "id": "db",
                "header": "Database",
                "question": "Which database?",
                "isOther": true,
                "isSecret": false,
                "options": [
                    {"label": "SQLite", "description": "Local file"},
                    {"label": "Postgres", "description": "Server"}
                ]
            }]
        });
        let qs = parse_codex_questions(&ok).unwrap();
        let resp = encode_codex_response(&qs, &[vec!["SQLite".into()]]).unwrap();
        assert_eq!(resp, serde_json::json!({"answers": {"db": {"answers": ["SQLite"]}}}));
    }

    #[test]
    fn claude_encodes_updated_input_with_multi_select() {
        let input = serde_json::json!({
            "questions": [
                {
                    "header": "Features",
                    "question": "Which features?",
                    "multiSelect": true,
                    "options": [
                        {"label": "Auth", "description": "Login"},
                        {"label": "Search", "description": "FTS"}
                    ]
                }
            ]
        });
        let qs = parse_claude_questions(&input).unwrap();
        let updated = encode_claude_updated_input(&input, &qs, &[vec!["Auth".into(), "Search".into()]]).unwrap();
        assert_eq!(updated["questions"], input["questions"]);
        assert_eq!(updated["answers"]["Which features?"], "Auth, Search");
    }

    #[test]
    fn questions_that_cannot_be_told_apart_or_shown_are_refused() {
        let options =
            |n: usize| -> Vec<Value> { (0..n).map(|i| serde_json::json!({"label": i.to_string()})).collect() };
        let claude = |texts: &[&str], n: usize| {
            let ask = |text: &&str| serde_json::json!({"question": text, "options": options(n)});
            parse_claude_questions(&serde_json::json!({"questions": texts.iter().map(ask).collect::<Vec<_>>()}))
        };
        assert_eq!(claude(&["a", "b"], MAX_OPTIONS).unwrap().len(), 2);
        assert!(claude(&["a", "a"], 2).unwrap_err().contains("share one name"));
        assert!(claude(&["a"], MAX_OPTIONS + 1).unwrap_err().contains("at most"));
        let twins = serde_json::json!({"questions": [
            {"id": "q", "question": "one?", "options": options(2)},
            {"id": "q", "question": "two?", "options": options(2)}]});
        assert!(parse_codex_questions(&twins).unwrap_err().contains("share one name"));
    }

    #[test]
    fn a_question_passed_over_is_come_back_to() {
        let raw = serde_json::json!({"questions": [
            {"question": "one?", "options": [{"label": "A"}, {"label": "B"}]},
            {"question": "two?", "options": [{"label": "C"}, {"label": "D"}]}]});
        let mut card = QuestionCard::new(parse_claude_questions(&raw).unwrap());
        card.next_question();
        assert_eq!(card.select_row(1), CardOutcome::Pending);
        assert_eq!(card.current, 0, "the first is open, so the card goes back to it");
        assert_eq!(card.select_row(0), CardOutcome::Pending);
        assert_eq!(
            card.confirm(),
            CardOutcome::Submit(vec![vec!["A".into()], vec!["C".into()]]),
        );
    }

    #[test]
    fn card_supports_multi_other_and_decline() {
        let qs = vec![
            Question {
                id: "q1".into(),
                header: "Mode".into(),
                prompt: "Pick mode".into(),
                options: vec![
                    QuestionOption {
                        label: "A".into(),
                        description: "".into(),
                    },
                    QuestionOption {
                        label: "B".into(),
                        description: "".into(),
                    },
                ],
                multi: true,
                allow_other: true,
            },
            Question {
                id: "q2".into(),
                header: "Note".into(),
                prompt: "Anything else?".into(),
                options: vec![],
                multi: false,
                allow_other: true,
            },
        ];
        let mut card = QuestionCard::new(qs);
        card.toggle_current(); // A
        card.move_cursor(1);
        card.toggle_current(); // B
        assert_eq!(card.confirm(), CardOutcome::Pending);
        assert_eq!(card.current, 1);
        assert!(card.typing_other);
        for ch in "keep it small".chars() {
            card.push_other_char(ch);
        }
        assert_eq!(
            card.confirm(),
            CardOutcome::Submit(vec![vec!["A".into(), "B".into()], vec!["keep it small".into()]])
        );

        let mut card2 = QuestionCard::new(vec![Question {
            id: "q".into(),
            header: "H".into(),
            prompt: "P?".into(),
            options: vec![QuestionOption {
                label: "Yes".into(),
                description: "".into(),
            }],
            multi: false,
            allow_other: true,
        }]);
        // text put away with Esc is no answer, also beside a choice
        card2.questions[0].multi = true;
        card2.toggle_current();
        card2.move_cursor(1);
        assert_eq!(card2.confirm(), CardOutcome::Pending);
        card2.push_other_char('x');
        assert_eq!(card2.cancel_or_decline(), CardOutcome::Pending);
        card2.move_cursor(-1);
        assert_eq!(card2.confirm(), CardOutcome::Submit(vec![vec!["Yes".into()]]));
        assert_eq!(card2.cancel_or_decline(), CardOutcome::Decline);
    }
}
