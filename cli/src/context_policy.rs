//! The boundary context policy: at the start of an owner's read turn, whether an agent's resumable thread goes on
//! (`Resume`) or starts fresh from Ringo's record (`Fresh`). Pure: no I/O and no model call; `Session::handoff` gathers
//! the signals and acts on the verdict. The reasoning and the worked examples are in the adaptive-compaction proposal.

use super::fmt_k;

/// How the owner asked for context to be managed (`RINGO_CONTEXT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Static size threshold (`fills > threshold`).
    Static,
    /// The default: Ringo's adaptive cost-model + idle-cache compaction.
    Adaptive,
    /// An existing thread is never started fresh automatically.
    Off,
}

impl Mode {
    /// The mode named by the variable's text, and the text itself when it names none (the default mode is used).
    pub fn parse(text: Option<&str>) -> (Mode, Option<String>) {
        match text.map(str::trim) {
            None | Some("") | Some("adaptive") => (Mode::Adaptive, None),
            Some("static") => (Mode::Static, None),
            Some("off") => (Mode::Off, None),
            Some(other) => (Mode::Adaptive, Some(other.to_string())),
        }
    }
}

/// What `/compaction` chose: Ringo's cost model, a fixed window as Claude Code's `autoCompactWindow` offers one, or each
/// agent's own compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compaction {
    Adaptive,
    /// A window of this many tokens: the next turn starts fresh from Ringo's record past `handoff_at` of it, and the
    /// agent itself is told the window, so a turn that outgrows it mid-way is compacted by the agent within it.
    Window(u64),
    Off,
}

impl Compaction {
    /// The windows `/compaction` lists, from Claude's standard 200k to its 1M long context; any size between is taken.
    pub const WINDOWS: [u64; 5] = [200_000, 400_000, 600_000, 800_000, 1_000_000];
    pub const MIN: u64 = 200_000;
    pub const MAX: u64 = 1_000_000;
    pub const LOCAL_MIN: u64 = 16_000;
    pub const EXTENDED_MAX: u64 = 2_000_000;

    /// `adaptive`, `off`, or a window as Claude Code writes one: `400k`, `1m`, `400000`, or `400` meaning thousands.
    pub fn parse(text: &str) -> Result<Compaction, String> {
        Self::parse_with_bounds(text, Self::MIN, Self::MAX)
    }

    /// Parses a compaction setting with explicit `[min, max]` token bounds (for local or extended-context models).
    pub fn parse_with_bounds(text: &str, min: u64, max: u64) -> Result<Compaction, String> {
        let text = text.trim().to_ascii_lowercase();
        match text.as_str() {
            "adaptive" | "auto" | "default" => return Ok(Compaction::Adaptive),
            "off" | "native" => return Ok(Compaction::Off),
            _ => {}
        }
        let (digits, unit) = match text.strip_suffix('m') {
            Some(d) => (d, 1_000_000),
            None => match text.strip_suffix('k') {
                Some(d) => (d, 1_000),
                None => (text.as_str(), 1),
            },
        };
        let usage = || {
            format!(
                "/compaction adaptive, off, or a window from {} to {}: {}",
                fmt_window(min),
                fmt_window(max),
                Self::WINDOWS.map(fmt_window).join(", ")
            )
        };
        let n: u64 = digits.trim().parse().map_err(|_| usage())?;
        // a bare small number is thousands, as Claude Code reads one (`400` is 400k)
        let unit = if unit == 1 && n < 10_000 { 1_000 } else { unit };
        let tokens = n.checked_mul(unit).ok_or_else(usage)?;
        if (min..=max).contains(&tokens) {
            Ok(Compaction::Window(tokens))
        } else {
            Err(usage())
        }
    }

    pub fn name(self) -> String {
        match self {
            Compaction::Adaptive => "adaptive".into(),
            Compaction::Off => "off".into(),
            Compaction::Window(w) => fmt_window(w),
        }
    }

    /// Where a window's conversation starts fresh between turns: four fifths of it, so that a turn has the last fifth
    /// to grow in before the agent's own compaction near the end. 200k gives 160k, Ringo's static default.
    pub fn handoff_at(window: u64) -> u64 {
        window - window.div_ceil(5)
    }
}

/// A token count in a form the command can read back without rounding.
pub fn fmt_window(tokens: u64) -> String {
    if tokens.is_multiple_of(1_000_000) {
        format!("{}m", tokens / 1_000_000)
    } else if tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Resume,
    Fresh,
}

impl Action {
    pub fn word(self) -> &'static str {
        match self {
            Action::Resume => "resume",
            Action::Fresh => "fresh",
        }
    }
}

/// Names this formula, its guards and its assumed parameters in what is recorded of a decision. Raise it with any change
/// to one of them, so rows of two policies are never pooled. A label only, not evidence for either.
pub const REVISION: u64 = 5;

/// Estimated share of the carried context (fills minus the fixed base) a fresh agent avoids reading back.
const RHO_PERCENT_KEPT: u64 = 75; // 1 - RHO, with RHO = 0.25
/// Assumed: while the cache is warm, a fresh start must save at least this many tokens on every later call (a cold
/// cache, or fills above the handoff threshold, use 0). A fixed bar, not a forecast: the saving lasts on each later
/// call of the conversation, not only the next turn's, and how many calls the next turn makes cannot be known before
/// it runs (in the 2026-12-08 pilot, the median of recent turns said 8 for a turn of 1 call and 3 for one of 9).
/// 6,400 is PROPOSAL.md's 32,000-token margin over its measured median of 5 calls a turn, so the rule decides as
/// revision 3 did whenever that one assumed the median.
pub const MIN_SAVING_PER_CALL: u64 = 6_400;

/// The most tokens a fresh start's record may take once the cost model has said fresh on the lean record, so that the
/// text actually sent would still be fresh by the same rule: at most half of the gross saving `0.75 (fills - base)`
/// (the saving then covers twice the record) and at most the gross saving less the per-call bar (the saving still
/// meets it), and while warm also at most what `warm_record_room` leaves. The bar and the price test are off for cold
/// caches or fills above the handoff threshold.
pub fn record_room(fills: u64, base: u64, without_margin: bool, price: Price) -> u64 {
    let gross = fills.saturating_sub(base) * RHO_PERCENT_KEPT / 100;
    let bar = if without_margin { 0 } else { MIN_SAVING_PER_CALL };
    let room = (gross / 2).min(gross.saturating_sub(bar));
    if without_margin {
        room
    } else {
        room.min(warm_record_room(fills, base, price))
    }
}

/// Minimum carried tokens above the fixed base before idle compaction triggers on a cold cache.
pub const IDLE_COMPACT_MIN_CARRY: u64 = 12_000;

/// What a token costs an agent's owner, relative to an uncached input token, in thousandths: the cache-read price a
/// carried conversation pays on every call, the price of the tokens a fresh start sends that are not in any cache
/// (uncached input for Codex, a cache write for Claude), and the share of the fixed base a new conversation still reads
/// from cache.
///
/// Revision 4 counted tokens, not price, and started warm conversations fresh where the price did not pay: in the
/// 2026-12-09 runs (ringo-bench, three Codex pairs and a Claude pair), adaptive used 32% fewer Codex tokens than each
/// CLI's own compaction but cost 14% more (list prices), because a carried token was a cache read at a tenth or a
/// twentieth of the price and a fresh start sent its base and record at full price. A fresh Codex thread also read
/// none of its 14k base from cache (each thread is cached apart), where a fresh Claude session read about 6.8k of its
/// 9.7k.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Price {
    pub read_permille: u64,
    pub write_permille: u64,
    pub base_kept_percent: u64,
}

impl Price {
    /// GPT-6.1 Sol plan credits (docs/TOKEN-USAGE.md): cached input 2.5 of 50; nothing of a new thread is cached.
    pub const CODEX: Price = Price {
        read_permille: 50,
        write_permille: 1_000,
        base_kept_percent: 0,
    };
    /// Revision 4's assumption: a cached token costs as much as an uncached one. The price test then passes exactly
    /// when the token rule does.
    pub const TOKENS: Price = Price {
        read_permille: 1_000,
        write_permille: 1_000,
        base_kept_percent: 0,
    };
    /// Opus 5.5 weights: cache read 0.05, one-hour cache write 2.0; 70% of the base (system prompt and tools) is shared
    /// by every session and read from cache.
    pub const CLAUDE: Price = Price {
        read_permille: 50,
        write_permille: 2_000,
        base_kept_percent: 70,
    };

    /// `CLAUDE` with what a write costs at this cache lifetime: twice the input price for an hour, 1.25 times it for
    /// five minutes.
    pub fn claude(ttl_s: u64) -> Price {
        let write_permille = if ttl_s <= CLAUDE_TTL_5M_S { 1_250 } else { 2_000 };
        Price {
            write_permille,
            ..Price::CLAUDE
        }
    }
}

/// Optional JSON-backed model pricing catalog (`catalog/models.json` or `RINGO_MODEL_CATALOG`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PriceCatalog {
    prices: std::collections::BTreeMap<String, Price>,
}

impl PriceCatalog {
    pub fn parse_json(text: &str) -> Result<Self, String> {
        let raw: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("invalid model catalog JSON: {e}"))?;
        let obj = raw
            .get("models")
            .and_then(serde_json::Value::as_object)
            .or_else(|| raw.as_object())
            .ok_or_else(|| "model catalog must be a JSON object".to_string())?;
        let mut prices = std::collections::BTreeMap::new();
        for (k, v) in obj {
            let price: Price =
                serde_json::from_value(v.clone()).map_err(|e| format!("invalid price entry for {k}: {e}"))?;
            if price.base_kept_percent > 100 {
                return Err(format!("base_kept_percent for {k} exceeds 100"));
            }
            prices.insert(k.to_ascii_lowercase(), price);
        }
        Ok(Self { prices })
    }

    pub fn load_default() -> Option<Self> {
        let path = std::env::var_os("RINGO_MODEL_CATALOG")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)?;
        let text = std::fs::read_to_string(path).ok()?;
        Self::parse_json(&text).ok()
    }

    pub fn lookup(&self, key: &str) -> Option<Price> {
        self.prices.get(&key.to_ascii_lowercase()).copied()
    }
}

/// The calls over which a warm fresh start must pay for itself: the measured median of 5 calls a turn that revision 4's
/// 6,400-token bar was drawn from. An assumption, not a forecast; a longer horizon starts fresh more often, and on the
/// 2026-12-09 traces cost more at 20 calls than at 5 (an offline replay, ringo-bench cost-2026-12-14).
pub const HORIZON_CALLS: u64 = 5;

/// What a warm conversation pays over `HORIZON_CALLS` by resuming, less what it pays by starting fresh with a record of
/// `record` tokens, in thousandths of an uncached token: positive when the fresh start is cheaper. A fresh start's first
/// call sends the base (less its cached share) and the record outside any cache, and the agent reads back the
/// `1 - RHO` share of the carried context it still needs, also uncached; later calls read the smaller context from cache.
pub fn warm_margin(fills: u64, base: u64, record: u64, price: Price) -> i128 {
    let (f, b, rec) = (fills as i128, base.min(fills) as i128, record as i128);
    let (r, w) = (price.read_permille as i128, price.write_permille as i128);
    let kept = b * price.base_kept_percent as i128 / 100;
    let reread = (f - b) * (100 - RHO_PERCENT_KEPT as i128) / 100;
    let calls = HORIZON_CALLS as i128;
    let resume = calls * r * f;
    let fresh_ctx = b + reread + rec;
    let fresh = kept * r + (b - kept + reread + rec) * w + (calls - 1) * r * fresh_ctx;
    resume - fresh
}

/// The largest record with which a warm fresh start still pays by `warm_margin` (0 when none does).
pub fn warm_record_room(fills: u64, base: u64, price: Price) -> u64 {
    let at_zero = warm_margin(fills, base, 0, price);
    // the margin falls by `w + (calls - 1) r` per record token
    let per_token = price.write_permille as i128 + (HORIZON_CALLS as i128 - 1) * price.read_permille as i128;
    if at_zero <= 0 || per_token <= 0 {
        return 0;
    }
    ((at_zero - 1) / per_token) as u64
}

/// Whether the cost model (or idle compaction) could say fresh at all, with an empty record (its best case):
/// when not, the record need not be built to know the answer is resume.
pub fn could_start_fresh(fills: u64, base: Option<u64>, cold: bool, price: Price) -> bool {
    if cold && base.is_none() && fills > IDLE_COMPACT_MIN_CARRY * 2 {
        return true;
    }
    let Some(base) = base else { return false };
    if cold && fills.saturating_sub(base) >= IDLE_COMPACT_MIN_CARRY {
        return true;
    }
    let best = fills.saturating_sub(base) * RHO_PERCENT_KEPT / 100;
    best > 0 && (cold || (best >= MIN_SAVING_PER_CALL && warm_margin(fills, base, 0, price) > 0))
}
/// Assumed prompt-cache lifetime of a Claude subscription turn (1-hour default), in seconds.
pub const CLAUDE_TTL_S: u64 = 3600;
/// Short 5-minute prompt-cache lifetime for Claude when 5m caching is forced or configured via env.
pub const CLAUDE_TTL_5M_S: u64 = 300;
/// The auto-compact window Claude Code is given when Ringo manages compaction between turns (adaptive or static, with
/// no `/compaction` window). Claude Code caps it at the model's own window, so only a single turn that nears the limit
/// compacts mid-way, where with auto-compaction off it would stop with a context-limit error. Checked with Claude Code
/// 2.1.357: a 1M model compacted a turn at 790k and not at 740k, a 200k model at 190k.
pub const CLAUDE_ADAPTIVE_BACKSTOP_WINDOW: u64 = 800_000;
/// Assumed prompt-cache lifetime of a Codex turn, in seconds (not documented by the provider; some turns resumed after
/// 20 to 30 idle minutes missed it). What an agent's own resumed turns show replaces it (`learn_cache_ttl`).
pub const CODEX_TTL_S: u64 = 1200;
/// Assumed KV-cache lifetime of a local Ollama/llama.cpp slot, in seconds (default 5 min keep-alive).
pub const LOCAL_TTL_S: u64 = 300;

/// The prompt-cache lifetime Claude Code asks for in a subscription turn, in seconds, read from the environment as it
/// reads it: `FORCE_PROMPT_CACHING_5M` first, then `CLAUDE_CODE_PROMPT_CACHE_TTL`, where only `5m` and `1h` count and
/// anything else (`300`, `5M`) is ignored (checked with Claude Code 2.1.357). A `promptCacheTtl` in Claude's own
/// settings, and its drop to five minutes once a plan's limit is used up, are not seen here.
pub fn claude_ttl_s(ttl_env: Option<&str>, force_5m: Option<&str>) -> u64 {
    let forced =
        force_5m.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    if forced || ttl_env == Some("5m") {
        CLAUDE_TTL_5M_S
    } else {
        CLAUDE_TTL_S
    }
}
/// The least carried context (tokens above the fixed base) whose cache reads say anything about the cache's life.
pub const LEARN_TTL_MIN_CARRY: u64 = 8_000;
/// The shortest cache life learned, in seconds: Anthropic's shortest offered, and nothing shorter is documented.
pub const LEARN_TTL_MIN_S: u64 = 300;
/// How long a learned cache life is used, in seconds. A shorter life makes Ringo start fresh where it would have
/// resumed, so nothing would ever show that it had grown again; and Claude Code drops to five minutes only until a
/// plan's five-hour limit starts over.
pub const LEARN_TTL_LIFE_S: u64 = 5 * 3600;

/// What a resumed turn's opening call showed, in tokens above the agent's fixed base (which other conversations may
/// keep in the cache).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheSample {
    pub idle_s: u64,
    /// What the conversation carried from the turn before.
    pub carried: u64,
    /// What of it the call read from the cache.
    pub read: u64,
    /// The call's input that came from no cache.
    pub uncached: u64,
}

/// A cache life learned from resumed turns, and what it was learned against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LearnedTtl {
    pub ttl_s: u64,
    /// The assumed life it stands in for: when that changes (a cache variable set), this no longer holds.
    pub default_s: u64,
    /// When it last changed, in Unix seconds.
    pub at: u64,
    /// The idle time of one early miss that no second one has confirmed.
    pub missed_s: Option<u64>,
}

impl LearnedTtl {
    pub fn holds(&self, default_s: u64, now: u64) -> bool {
        self.default_s == default_s && now.saturating_sub(self.at) < LEARN_TTL_LIFE_S
    }
}

/// What is known of a cache's life after one more resumed turn. Two early misses with no hit at as long an idle
/// between them shorten it: one alone may come from a changed model, effort or tool list. One hit past the life in use lengthens it,
/// to at most twice the assumed life.
pub fn learn_cache_ttl(prior: Option<LearnedTtl>, default_s: u64, now: u64, sample: CacheSample) -> Option<LearnedTtl> {
    let prior = prior.filter(|l| l.holds(default_s, now));
    let CacheSample {
        idle_s,
        carried,
        read,
        uncached,
    } = sample;
    if carried < LEARN_TTL_MIN_CARRY {
        return prior;
    }
    let ttl_s = prior.map_or(default_s, |l| l.ttl_s);
    let learned = |ttl_s: u64, missed_s: Option<u64>| {
        Some(LearnedTtl {
            ttl_s,
            default_s,
            at: now,
            missed_s,
        })
    };
    if read.saturating_mul(2) >= carried {
        let longer = idle_s.min(default_s.saturating_mul(2));
        if longer > ttl_s {
            return learned(longer, None);
        }
        return prior.map(|l| LearnedTtl {
            missed_s: l.missed_s.filter(|missed| idle_s < *missed),
            ..l
        });
    }
    let missed = read.saturating_mul(4) < carried && uncached.saturating_mul(2) >= carried;
    if !missed || idle_s <= LEARN_TTL_MIN_S || idle_s >= ttl_s {
        return prior;
    }
    match prior.and_then(|l| l.missed_s) {
        None => learned(ttl_s, Some(idle_s)),
        // the longer of the two, less half a minute
        Some(first) => learned(
            first.max(idle_s).saturating_sub(30).max(LEARN_TTL_MIN_S).min(ttl_s),
            None,
        ),
    }
}

/// Safety ceiling (85% of context window) above which even an open edit-without-test transaction
/// yields to compaction to avoid hard context overflow.
pub const EDIT_TX_SAFETY_PERCENT: u64 = 85;

/// Edit-transaction-aware wrapper around `decide()`: when `open_edit_tx` is true (the agent edited
/// files without yet running a verifying test/build command), defers an adaptive `Fresh` verdict
/// unless `fills` exceeds `EDIT_TX_SAFETY_PERCENT` (85%) of `window`. Only while the cache is warm: a cold
/// cache re-sends the whole conversation uncached on resume, the dearer start by the price model, so a cold
/// `Fresh` verdict stands.
pub fn decide_with_edit_tx(s: &Signals, fallback_threshold: u64, window: u64, open_edit_tx: bool) -> Verdict {
    let verdict = decide(s, fallback_threshold);
    if open_edit_tx && verdict.action == Action::Fresh && !s.cold() {
        let ceiling = if window > 0 {
            window.saturating_mul(EDIT_TX_SAFETY_PERCENT) / 100
        } else {
            fallback_threshold
        };
        if s.fills < ceiling {
            return Verdict {
                action: Action::Resume,
                reason: format!(
                    "guard: open edit transaction (deferring fresh below {} safety ceiling)",
                    fmt_k(ceiling)
                ),
                saving: verdict.saving,
            };
        }
    }
    verdict
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signals {
    /// The last `Note::Context` of the agent's previous read turn.
    pub fills: u64,
    /// The agent's fixed base (median of the last 3 measurements); None = unmeasured.
    pub base: Option<u64>,
    /// About = record text bytes / 4: the exact text the fresh start would send.
    /// None when the record estimate was unnecessary for the decision.
    pub record: Option<u64>,
    /// Seconds since the agent's previous read turn ended.
    pub idle_s: Option<u64>,
    pub ttl_s: u64,
    /// The agent's prices, for the warm test.
    pub price: Price,
    /// The previous read turn Failed or was Cancelled.
    pub previous_ended_badly: bool,
    /// The owner's message is a bare continuation (`is_continuation`).
    pub continuation: bool,
    /// The previous read turn of this agent was itself a fresh start.
    pub fresh_last_turn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub action: Action,
    /// Text for the log line after the action: a guard, or the inputs.
    pub reason: String,
    /// The projected saving per call, in tokens, when the cost model ran.
    pub saving: Option<i64>,
}

impl Signals {
    pub fn continuity_guard(&self, threshold: u64) -> Option<&'static str> {
        if self.fills > threshold {
            return None;
        }
        if self.previous_ended_badly {
            return Some("previous turn stopped or failed");
        }
        if self.continuation {
            return Some("owner continues");
        }
        self.fresh_last_turn.then_some("fresh start last turn")
    }

    pub fn cold(&self) -> bool {
        self.idle_s.is_some_and(|idle| idle > self.ttl_s)
    }

    pub fn without_margin(&self, threshold: u64) -> bool {
        self.cold() || self.fills > threshold
    }
}

fn fmt_signed_k(n: i64) -> String {
    if n < 0 {
        format!("-{}", fmt_k(n.unsigned_abs()))
    } else {
        fmt_k(n as u64)
    }
}

pub fn decide(s: &Signals, fallback_threshold: u64) -> Verdict {
    let guard = |why: &str| Verdict {
        action: Action::Resume,
        reason: format!("guard: {why}"),
        saving: None,
    };
    if let Some(why) = s.continuity_guard(fallback_threshold) {
        return guard(why);
    }
    let cold = s.cold();
    let idle_note = |cold: bool| match s.idle_s {
        Some(i) => format!(" idle {}m ({})", i / 60, if cold { "cold" } else { "warm" }),
        None => String::new(),
    };
    // Idle compaction: once the provider's prompt cache has expired, resuming pays full uncached re-read anyway.
    // Compact cleanly via Ringo's zero-token ground-truth handoff whenever there is meaningful carried history.
    let Some(base) = s.base else {
        if cold && s.fills > IDLE_COMPACT_MIN_CARRY * 2 {
            return Verdict {
                action: Action::Fresh,
                reason: format!(
                    "idle compaction: fills {} cache cold ({}m idle)",
                    fmt_k(s.fills),
                    s.idle_s.unwrap_or(0) / 60
                ),
                saving: None,
            };
        }
        let fresh = s.fills > fallback_threshold;
        return Verdict {
            action: if fresh { Action::Fresh } else { Action::Resume },
            reason: format!("no base yet: static {}k", fallback_threshold / 1000),
            saving: None,
        };
    };
    let Some(record) = s.record else {
        // not built: a fresh start could not pay even with an empty record, so no record size or saving is claimed
        return Verdict {
            action: Action::Resume,
            saving: None,
            reason: format!(
                "fills {} base {}: cannot pay even with an empty record{}",
                fmt_k(s.fills),
                fmt_k(base),
                idle_note(cold)
            ),
        };
    };
    // s = (1 - RHO) * (fills - base) - record, in whole tokens
    let saving = (s.fills.saturating_sub(base) * RHO_PERCENT_KEPT / 100) as i64 - record as i64;
    let bar = if s.without_margin(fallback_threshold) {
        0
    } else {
        MIN_SAVING_PER_CALL as i64
    };
    let pays = saving > 0 && saving >= bar;
    // The record must cost at most half of the gross saving (`saving` is net of it): a start that barely pays,
    // with a record as large as what it saves, throws a conversation away for nothing.
    let covers = saving >= record as i64;
    // While warm, the saving above counts cached tokens as if they cost as much as the uncached ones a fresh start
    // sends; it must also pay in price.
    let priced = s.without_margin(fallback_threshold) || warm_margin(s.fills, base, record, s.price) > 0;
    let fresh = pays && covers && priced;
    let idle = idle_note(cold);
    let why = if pays && !covers {
        ": the saving does not cover twice the record"
    } else if pays && !priced {
        ": cached tokens cost less than the rebuild"
    } else {
        ""
    };
    Verdict {
        action: if fresh { Action::Fresh } else { Action::Resume },
        reason: format!(
            "fills {} base {} record {} save~{}/call{idle}{why}",
            fmt_k(s.fills),
            fmt_k(base),
            fmt_k(record),
            fmt_signed_k(saving)
        ),
        saving: Some(saving),
    }
}

const CONTINUATIONS: [&str; 11] = [
    "continue",
    "go on",
    "keep going",
    "yes",
    "ok",
    "okay",
    "go ahead",
    "proceed",
    "carry on",
    "please continue",
    "continue please",
];

/// Whether the owner's message explicitly asks to go on, after removing image markers.
pub fn is_continuation(prompt: &str) -> bool {
    let mut text = String::new();
    let mut rest = prompt;
    while let Some(at) = rest.find("[image:") {
        text.push_str(&rest[..at]);
        text.push(' ');
        match rest[at..].find(']') {
            Some(end) => rest = &rest[at + end + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    text.push_str(rest);
    let lower = text.trim().to_lowercase();
    let lower = lower.trim_end_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
    CONTINUATIONS.contains(&lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The older tests check the token rule alone.
    const TOKENS: Price = Price::TOKENS;

    fn warm(fills: u64) -> Signals {
        Signals {
            fills,
            base: Some(13_000),
            record: Some(10_000),
            idle_s: Some(60),
            ttl_s: CODEX_TTL_S,
            price: TOKENS,
            previous_ended_badly: false,
            continuation: false,
            fresh_last_turn: false,
        }
    }

    #[test]
    fn the_worked_examples_decide_as_the_proposal_says() {
        let v = decide(&warm(56_000), 48_000);
        assert_eq!((v.action, v.saving), (Action::Fresh, Some(22_250)));
        assert!(
            v.reason.contains("save~22.2k/call") && v.reason.contains("(warm)") && !v.reason.contains("calls~"),
            "{}",
            v.reason
        );
        // f=30k, cold-or-warm: saves 12.75k - 10k = 2.75k a call, which does not cover the 10k record
        assert_eq!(decide(&warm(30_000), 48_000).action, Action::Resume);
        // f=23k, record 2k: 7.5k - 2k = 5.5k a call covers the record but is under the 6.4k bar while warm
        let small = Signals {
            record: Some(2_000),
            ..warm(23_000)
        };
        let v = decide(&small, 160_000);
        assert_eq!((v.action, v.saving), (Action::Resume, Some(5_500)));
        assert!(!v.reason.contains("does not cover"), "{}", v.reason);
        let small_cold = Signals {
            idle_s: Some(2 * 3600),
            ..small
        };
        assert_eq!(decide(&small_cold, 160_000).action, Action::Fresh, "cold: no bar");
        let cold = Signals {
            idle_s: Some(41 * 60),
            ..warm(30_000)
        };
        let v = decide(&cold, 48_000);
        assert_eq!(
            (v.action, v.saving),
            (Action::Resume, Some(2_750)),
            "2.75k < the 10k record"
        );
        assert!(v.reason.contains("idle 41m (cold)"), "{}", v.reason);
        let cold = Signals {
            idle_s: Some(41 * 60),
            ..warm(56_000)
        };
        let v = decide(&cold, 48_000);
        assert_eq!(v.action, Action::Fresh);
        assert!(v.reason.contains("idle 41m (cold)"), "{}", v.reason);
    }

    #[test]
    fn a_record_within_the_room_stays_fresh_by_the_same_rule() {
        // f 50k, B 13k: half the gross saving (13,875) still leaves 13,875 a call, over the 6.4k bar
        assert_eq!(record_room(50_000, 13_000, false, TOKENS), 13_875);
        assert_eq!(record_room(50_000, 13_000, true, TOKENS), 13_875, "cold: no bar");
        // f 28k: gross 11,250; half of it would leave 5,625 a call, under the bar, so the room is 11,250 - 6,400
        assert_eq!(
            record_room(28_000, 13_000, false, TOKENS),
            4_850,
            "the bar binds on a small saving"
        );
        assert_eq!(record_room(28_000, 13_000, true, TOKENS), 5_625);
        assert_eq!(
            record_room(21_000, 13_000, false, TOKENS),
            0,
            "a start that only pays with no record gets none"
        );
        for (f, cold) in [
            (50_000, false),
            (48_000, false),
            (90_000, false),
            (40_000, true),
            (64_000, false),
            (28_000, false),
            (22_000, false),
        ] {
            let room = record_room(f, 13_000, cold, TOKENS);
            let lean = Signals {
                record: Some(0),
                idle_s: Some(if cold { 7_200 } else { 60 }),
                ..warm(f)
            };
            if decide(&lean, 48_000).action == Action::Fresh && room > 0 {
                let rich = Signals {
                    record: Some(room),
                    ..lean
                };
                assert_eq!(
                    decide(&rich, 48_000).action,
                    Action::Fresh,
                    "f {f} cold {cold} room {room}"
                );
            }
        }
    }

    #[test]
    fn the_saving_must_cover_twice_the_record() {
        // f=40k cold: 20.25k gross - 10k = 10.25k >= 10k (no bar, cold) -> fresh
        let cold = |fills| Signals {
            idle_s: Some(41 * 60),
            ..warm(fills)
        };
        let v = decide(&cold(40_000), 48_000);
        assert_eq!((v.action, v.saving), (Action::Fresh, Some(10_250)));
        assert!(!v.reason.contains("does not cover"), "{}", v.reason);
        // the same warm: 10.25k a call also clears the 6.4k bar
        assert_eq!(decide(&warm(40_000), 48_000).action, Action::Fresh);
        // f=30k cold: the saving is positive and pays cold, but is 2.75k against a 10k record
        let v = decide(&cold(30_000), 48_000);
        assert_eq!(v.action, Action::Resume);
        assert!(
            v.reason.contains("fills 30.0k base 13.0k record 10.0k save~2.8k/call"),
            "{}",
            v.reason
        );
        assert!(
            v.reason.ends_with(": the saving does not cover twice the record"),
            "{}",
            v.reason
        );
        // exactly twice is enough; a byte less is not
        let at = |record| Signals {
            record: Some(record),
            ..cold(40_000)
        };
        assert_eq!(decide(&at(10_125), 48_000).action, Action::Fresh); // 20_250 - 10_125 = 10_125
        assert_eq!(decide(&at(10_126), 48_000).action, Action::Resume);
        // an empty record always covers itself
        assert_eq!(
            decide(
                &Signals {
                    record: Some(0),
                    ..cold(40_000)
                },
                48_000
            )
            .action,
            Action::Fresh
        );
    }

    #[test]
    fn a_saving_that_is_not_positive_never_starts_fresh() {
        let cold = Signals {
            idle_s: Some(99_999),
            ..warm(20_000)
        };
        let v = decide(&cold, 48_000); // (7k * 3 / 4) - 10k < 0
        assert_eq!(v.action, Action::Resume);
        assert!(v.saving.unwrap() < 0);
        assert!(v.reason.contains("save~-"), "{}", v.reason);
        assert_eq!(
            decide(
                &Signals {
                    fills: 5_000,
                    ..warm(0)
                },
                48_000
            )
            .action,
            Action::Resume
        ); // below the base
    }

    #[test]
    fn idle_unknown_is_warm() {
        let s = Signals {
            idle_s: None,
            ..warm(56_000)
        };
        let v = decide(&s, 48_000);
        assert_eq!(v.action, Action::Fresh);
        assert!(!v.reason.contains("idle"), "{}", v.reason);
        let s = Signals {
            idle_s: None,
            record: Some(2_000),
            ..warm(23_000)
        };
        assert_eq!(
            decide(&s, 160_000).action,
            Action::Resume,
            "under the bar, as when warm"
        );
    }

    #[test]
    fn the_pilot_decisions_hold_without_a_call_forecast() {
        // ringo-bench 2026-12-08, adaptive run 2 (claude-opus-5-5), from its decisions.jsonl: revision 3 forecast 8
        // calls before turns 2 and 5 (they took 1 and 6) and 3 before turn 4 (it took 9). The measured inputs alone
        // decide the same, with the same savings.
        let turn = |fills, base, record| Signals {
            fills,
            base: Some(base),
            record,
            idle_s: Some(0),
            ttl_s: CLAUDE_TTL_S,
            price: TOKENS,
            previous_ended_badly: false,
            continuation: false,
            fresh_last_turn: false,
        };
        let v = decide(&turn(29_336, 9_095, Some(947)), 160_000);
        assert_eq!((v.action, v.saving), (Action::Fresh, Some(14_233)), "turn 2");
        assert!(
            !could_start_fresh(12_136, Some(9_703), false, TOKENS),
            "turn 4: 1.8k a call at best"
        );
        let v = decide(&turn(12_136, 9_703, None), 160_000);
        assert_eq!((v.action, v.saving), (Action::Resume, None), "turn 4");
        let v = decide(&turn(34_197, 9_703, Some(5_266)), 160_000);
        assert_eq!((v.action, v.saving), (Action::Fresh, Some(13_104)), "turn 5");
    }

    #[test]
    fn each_guard_resumes_with_its_reason() {
        let big = warm(120_000);
        for (s, why) in [
            (
                Signals {
                    previous_ended_badly: true,
                    ..big.clone()
                },
                "guard: previous turn stopped or failed",
            ),
            (
                Signals {
                    continuation: true,
                    ..big.clone()
                },
                "guard: owner continues",
            ),
            (
                Signals {
                    fresh_last_turn: true,
                    ..big.clone()
                },
                "guard: fresh start last turn",
            ),
        ] {
            let v = decide(&s, 160_000);
            assert_eq!((v.action, v.reason.as_str(), v.saving), (Action::Resume, why, None));
        }
        assert_eq!(decide(&big, 160_000).action, Action::Fresh);
    }

    #[test]
    fn an_oversized_thread_runs_the_policy_even_for_an_explicit_continuation() {
        let s = Signals {
            continuation: true,
            base: None,
            record: Some(3_673),
            idle_s: None,
            ..warm(285_324)
        };
        assert_eq!(decide(&s, 160_000).action, Action::Fresh);
        assert_eq!(decide(&s, s.fills).action, Action::Resume);
    }

    #[test]
    fn oversized_threads_recover_after_a_large_failed_or_fresh_turn() {
        let s = Signals {
            previous_ended_badly: true,
            fresh_last_turn: true,
            continuation: true,
            ..warm(53_000)
        };
        // At the threshold continuity wins; above it the saving covers the record (and the bar is off).
        assert_eq!(decide(&s, 53_000).action, Action::Resume);
        assert_eq!(decide(&s, 52_999).action, Action::Fresh);
        let oversized_record = Signals {
            record: Some(16_000),
            ..s
        };
        assert_eq!(decide(&oversized_record, 52_999).action, Action::Resume);
    }

    #[test]
    fn an_unmeasured_base_falls_back_to_the_static_threshold() {
        let s = Signals {
            base: None,
            ..warm(50_000)
        };
        let v = decide(&s, 48_000);
        assert_eq!(
            (v.action, v.reason.as_str()),
            (Action::Fresh, "no base yet: static 48k")
        );
        assert_eq!(
            decide(
                &Signals {
                    fills: 48_000,
                    ..s.clone()
                },
                48_000
            )
            .action,
            Action::Resume
        );
        assert_eq!(decide(&s, 64_000).reason, "no base yet: static 64k");
    }

    #[test]
    fn only_explicit_continuation_phrases_are_guarded() {
        for yes in [
            "continue",
            "Continue.",
            "  go on! ",
            "keep going",
            "yes",
            "OK",
            "okay",
            "go ahead",
            "proceed",
            "carry on",
            "please continue",
            "continue please",
            "[image:/tmp/a.png] [image:/tmp/b.png] yes",
        ] {
            assert!(is_continuation(yes), "{yes}");
        }
        for no in [
            "hello",
            "review this",
            "run the tests",
            "[image:/tmp/a.png] look",
            "fix the failing tests",
            "please continue with the parser rewrite",
            "what does this do?",
            "[image:/tmp/a.png] what is this picture",
        ] {
            assert!(!is_continuation(no), "{no}");
        }
    }

    #[test]
    fn compaction_reads_the_windows_claude_offers_and_refuses_others() {
        for (text, want) in [
            ("adaptive", Compaction::Adaptive),
            (" Auto ", Compaction::Adaptive),
            ("off", Compaction::Off),
            ("200k", Compaction::Window(200_000)),
            ("400K", Compaction::Window(400_000)),
            ("1m", Compaction::Window(1_000_000)),
            ("1M", Compaction::Window(1_000_000)),
            ("1000k", Compaction::Window(1_000_000)),
            ("350k", Compaction::Window(350_000)),
            ("350007", Compaction::Window(350_007)),
            ("600000", Compaction::Window(600_000)),
            ("500", Compaction::Window(500_000)),
        ] {
            assert_eq!(Compaction::parse(text), Ok(want), "{text}");
        }
        for bad in [
            "150k",
            "2m",
            "1.5m",
            "0",
            "",
            "big",
            "1100k",
            "199999",
            "18446744073709551615k",
            "18446744073709551615m",
        ] {
            let err = Compaction::parse(bad).unwrap_err();
            assert!(err.contains("200k, 400k, 600k, 800k, 1m"), "{bad}: {err}");
        }
        assert_eq!(
            Compaction::WINDOWS.map(|w| Compaction::Window(w).name()),
            ["200k", "400k", "600k", "800k", "1m"]
        );
        assert_eq!(Compaction::Window(350_000).name(), "350k");
        let exact = Compaction::Window(350_007);
        assert_eq!(Compaction::parse(&exact.name()), Ok(exact));
        // the standard window gives the static default exactly
        assert_eq!(Compaction::handoff_at(200_000), crate::HANDOFF_AT);
        assert_eq!(Compaction::handoff_at(350_007), 280_005);
        assert_eq!(Compaction::handoff_at(1_000_000), 800_000);
        // The pilot's 100k override was below the shell's supported range. The smallest supported window leaves
        // 40k between Ringo's handoff threshold and the window limit.
        assert_eq!(Compaction::MIN - Compaction::handoff_at(Compaction::MIN), 40_000);
        assert!(Compaction::parse("100k").is_err());
    }

    #[test]
    fn the_variable_names_a_mode_and_a_bad_value_is_reported() {
        assert_eq!(Mode::parse(None), (Mode::Adaptive, None));
        assert_eq!(Mode::parse(Some("static")), (Mode::Static, None));
        assert_eq!(Mode::parse(Some(" adaptive ")), (Mode::Adaptive, None));
        assert_eq!(Mode::parse(Some("off")), (Mode::Off, None));
        assert_eq!(
            Mode::parse(Some("sometimes")),
            (Mode::Adaptive, Some("sometimes".into()))
        );
    }

    #[test]
    fn idle_compaction_triggers_when_cache_is_cold_even_before_base_is_measured() {
        let cold_unmeasured = Signals {
            base: None,
            idle_s: Some(45 * 60),
            ..warm(36_000)
        };
        let v = decide(&cold_unmeasured, 160_000);
        assert_eq!(v.action, Action::Fresh);
        assert!(v.reason.contains("idle compaction"), "{}", v.reason);
        let warm_unmeasured = Signals {
            base: None,
            idle_s: Some(60),
            ..warm(36_000)
        };
        assert_eq!(decide(&warm_unmeasured, 160_000).action, Action::Resume);
    }

    #[test]
    fn the_record_is_needed_only_when_the_cost_model_could_say_fresh() {
        assert!(
            !could_start_fresh(60_000, None, false, TOKENS),
            "no base: the size test, no record needed"
        );
        assert!(
            !could_start_fresh(13_000, Some(13_000), true, TOKENS),
            "nothing to save"
        );
        assert!(
            !could_start_fresh(20_000, Some(13_000), false, TOKENS),
            "5.25k a call is under the 6.4k bar even with no record"
        );
        assert!(
            could_start_fresh(20_000, Some(13_000), true, TOKENS),
            "cold: any positive saving"
        );
        assert!(
            could_start_fresh(56_000, Some(13_000), false, TOKENS),
            "32.25k a call clears the bar"
        );
    }

    #[test]
    fn an_unbuilt_record_claims_no_size_or_saving() {
        let s = Signals {
            fills: 20_000,
            base: Some(13_000),
            record: None,
            idle_s: Some(60),
            ttl_s: CODEX_TTL_S,
            price: TOKENS,
            previous_ended_badly: false,
            continuation: false,
            fresh_last_turn: false,
        };
        let v = decide(&s, 48_000);
        assert_eq!((v.action, v.saving), (Action::Resume, None));
        assert!(
            v.reason.contains("cannot pay even with an empty record") && !v.reason.contains("record 0"),
            "{}",
            v.reason
        );
    }

    #[test]
    fn edit_transaction_lock_defers_fresh_below_safety_ceiling_and_yields_above() {
        let s = Signals {
            fills: 140_000,
            base: Some(20_000),
            record: Some(5_000),
            idle_s: Some(60),
            ttl_s: CLAUDE_TTL_S,
            price: TOKENS,
            previous_ended_badly: false,
            continuation: false,
            fresh_last_turn: false,
        };
        // Without edit lock, adaptive decides Fresh.
        assert_eq!(decide(&s, 160_000).action, Action::Fresh);
        // With open edit transaction below 85% of 200k (170k), defers to Resume.
        let deferred = decide_with_edit_tx(&s, 160_000, 200_000, true);
        assert_eq!(deferred.action, Action::Resume);
        assert!(deferred.reason.contains("open edit transaction"));
        // Expired cache: retaining the full edit history would pay uncached rates.
        let cold = Signals {
            idle_s: Some(s.ttl_s + 1),
            ..s
        };
        let fresh = decide_with_edit_tx(&cold, 160_000, 200_000, true);
        assert_eq!(fresh.action, Action::Fresh);
        assert_eq!(fresh.saving, decide(&cold, 160_000).saving);
        assert_eq!(
            decide_with_edit_tx(
                &Signals {
                    previous_ended_badly: true,
                    ..cold
                },
                160_000,
                200_000,
                true
            )
            .action,
            Action::Resume
        );
        // Above 85% safety ceiling (175k >= 170k), yields to Fresh.
        let over = Signals { fills: 175_000, ..s };
        assert_eq!(decide_with_edit_tx(&over, 160_000, 200_000, true).action, Action::Fresh);
    }

    #[test]
    fn an_open_edit_transaction_keeps_a_warm_conversation_but_never_a_cold_one() {
        // PR 156's cold Codex turn: an hour away, resuming re-sends the whole 27.4k uncached, so it starts fresh
        let cold = priced(27_446, 14_233, 3_509, 3_600, CODEX_TTL_S, Price::CODEX);
        assert!(cold.cold());
        assert_eq!(decide(&cold, 160_000).action, Action::Fresh);
        for window in [0, 272_000] {
            let v = decide_with_edit_tx(&cold, 160_000, window, true);
            assert_eq!(v.action, Action::Fresh, "{}", v.reason);
            assert!(!v.reason.contains("open edit transaction"), "{}", v.reason);
        }
        // Claude with a 1M window, 400k carried, two hours away: the cold verdict stands below the 850k ceiling
        let cold = priced(400_000, 9_700, 5_400, 7_200, CLAUDE_TTL_S, Price::CLAUDE);
        assert_eq!(decide(&cold, 800_000).action, Action::Fresh);
        assert_eq!(
            decide_with_edit_tx(&cold, 800_000, 1_000_000, true).action,
            Action::Fresh
        );
        // warm, below the ceiling: the open edit keeps its conversation, as before
        let warm = priced(140_000, 20_000, 5_000, 60, CLAUDE_TTL_S, TOKENS);
        assert!(!warm.cold());
        assert_eq!(decide(&warm, 160_000).action, Action::Fresh);
        let kept = decide_with_edit_tx(&warm, 160_000, 200_000, true);
        assert_eq!(kept.action, Action::Resume);
        assert!(kept.reason.contains("open edit transaction"), "{}", kept.reason);
        assert_eq!(
            decide_with_edit_tx(&warm, 160_000, 200_000, false).action,
            Action::Fresh
        );
    }

    /// A revision 4 fresh start from ringo-bench 2026-12-09, priced for `price`.
    fn priced(fills: u64, base: u64, record: u64, idle_s: u64, ttl_s: u64, price: Price) -> Signals {
        Signals {
            fills,
            base: Some(base),
            record: Some(record),
            idle_s: Some(idle_s),
            ttl_s,
            price,
            previous_ended_badly: false,
            continuation: false,
            fresh_last_turn: false,
        }
    }

    #[test]
    fn warm_fresh_starts_that_cost_more_than_they_saved_now_resume() {
        // Every warm fresh start revision 4 took in the Codex runs of 2026-12-09 (decisions.jsonl of x-adaptive-1..3):
        // the fresh thread's first call paid its whole base and record uncached (15-19k, none of it cached), against a
        // carried context of 26-44k read from cache at a twentieth of the price.
        for (fills, base, record) in [
            (32_977, 13_883, 862),
            (29_409, 14_233, 3_480),
            (27_446, 14_233, 3_509),
            (25_909, 14_191, 2_388),
            (42_066, 14_021, 3_203),
            (44_450, 14_004, 3_169),
        ] {
            let tokens = decide(&priced(fills, base, record, 0, CODEX_TTL_S, TOKENS), 160_000);
            assert_eq!(tokens.action, Action::Fresh, "revision 4 said fresh at {fills}");
            let v = decide(&priced(fills, base, record, 0, CODEX_TTL_S, Price::CODEX), 160_000);
            assert_eq!(v.action, Action::Resume, "{}", v.reason);
            assert!(
                v.reason.ends_with(": cached tokens cost less than the rebuild"),
                "{}",
                v.reason
            );
            assert!(!could_start_fresh(fills, Some(base), false, Price::CODEX));
            assert_eq!(record_room(fills, base, false, Price::CODEX), 0);
        }
        // Claude's largest, turn 7 of c-adaptive-1: 111.5k carried, base 9.7k, record 5.4k. A third of the base and
        // the record are written to cache at twice the input price, and the fresh agent reads back what it needs.
        let v = decide(&priced(111_534, 9_721, 5_427, 0, CLAUDE_TTL_S, Price::CLAUDE), 160_000);
        assert_eq!(v.action, Action::Resume, "{}", v.reason);
    }

    #[test]
    fn a_cold_cache_or_an_oversized_thread_still_starts_fresh() {
        // the same Codex turn after an hour away: resuming sends the whole 27.4k again uncached
        let cold = priced(27_446, 14_233, 3_509, 3_600, CODEX_TTL_S, Price::CODEX);
        assert_eq!(decide(&cold, 160_000).action, Action::Fresh);
        assert!(could_start_fresh(27_446, Some(14_233), true, Price::CODEX));
        // past the handoff threshold the size decides, whatever the price
        let big = priced(170_000, 14_000, 5_000, 0, CODEX_TTL_S, Price::CODEX);
        assert_eq!(decide(&big, 160_000).action, Action::Fresh);
        assert_eq!(record_room(170_000, 14_000, true, Price::CODEX), 58_500);
    }

    #[test]
    fn a_warm_fresh_start_pays_once_cached_tokens_cost_enough() {
        // At list prices (cached 0.1) a 200k Codex thread pays for its rebuild within five calls; at plan prices
        // (cached 0.05) it does not, and the handoff threshold decides instead.
        let list = Price {
            read_permille: 100,
            ..Price::CODEX
        };
        assert!(warm_margin(200_000, 14_000, 5_000, list) > 0);
        assert!(warm_margin(200_000, 14_000, 5_000, Price::CODEX) <= 0);
        let v = decide(&priced(200_000, 14_000, 5_000, 0, CODEX_TTL_S, list), 400_000);
        assert_eq!(v.action, Action::Fresh, "{}", v.reason);
    }

    #[test]
    fn the_warm_record_room_is_the_largest_record_that_still_pays() {
        let list = Price {
            read_permille: 100,
            ..Price::CODEX
        };
        for (f, b, price) in [
            (200_000, 14_000, list),
            (
                300_000,
                9_700,
                Price {
                    read_permille: 100,
                    write_permille: 1_250,
                    ..Price::CLAUDE
                },
            ),
            (120_000, 13_000, TOKENS),
        ] {
            let room = warm_record_room(f, b, price);
            assert!(room > 0, "{f}");
            assert!(warm_margin(f, b, room, price) > 0, "{f} {room}");
            assert!(warm_margin(f, b, room + 1, price) <= 0, "{f} {room}");
        }
        assert_eq!(warm_record_room(30_000, 14_000, Price::CODEX), 0);
        // With Opus 5.5's one-hour cache write at twice the input price, reading back a quarter of the carried
        // context costs more than five cached reads of all of it: warm, only the handoff threshold starts Claude fresh.
        assert_eq!(warm_record_room(900_000, 9_700, Price::CLAUDE), 0);
    }

    #[test]
    fn a_cache_life_shortens_on_two_misses_and_lengthens_on_one_hit() {
        const NOW: u64 = 1_800_000_000;
        let miss = |idle_s: u64| CacheSample {
            idle_s,
            carried: 50_000,
            read: 1_000,
            uncached: 50_000,
        };
        let hit = |idle_s: u64| CacheSample {
            read: 48_000,
            uncached: 3_000,
            ..miss(idle_s)
        };
        let after = |samples: &[CacheSample]| {
            samples
                .iter()
                .fold(None, |known, s| learn_cache_ttl(known, CODEX_TTL_S, NOW, *s))
                .map_or(CODEX_TTL_S, |l| l.ttl_s)
        };
        assert_eq!(after(&[miss(900)]), CODEX_TTL_S);
        assert_eq!(after(&[miss(900), miss(600)]), 870, "the longer of the two");
        assert_eq!(
            after(&[miss(900), hit(1_000), miss(600)]),
            CODEX_TTL_S,
            "a hit clears the first"
        );
        assert_eq!(
            after(&[miss(900), hit(60), miss(600)]),
            870,
            "a hit after a shorter idle says nothing of it"
        );
        assert_eq!(after(&[miss(310), miss(320)]), LEARN_TTL_MIN_S);
        assert_eq!(after(&[miss(200), miss(300)]), CODEX_TTL_S, "no cache lives that short");
        assert_eq!(
            after(&[miss(2_000), miss(2_000)]),
            CODEX_TTL_S,
            "a late miss is expected"
        );
        assert_eq!(after(&[miss(900), miss(900), hit(1_500)]), 1_500);
        assert_eq!(after(&[hit(9_000)]), CODEX_TTL_S * 2);
        let small = CacheSample {
            carried: LEARN_TTL_MIN_CARRY - 1,
            read: 0,
            ..miss(900)
        };
        assert_eq!(after(&[small, small]), CODEX_TTL_S);
        // neither read nor resent in full (the provider compacted it, say): no evidence either way
        let odd = CacheSample {
            uncached: 9_000,
            ..miss(900)
        };
        assert_eq!(after(&[odd, odd]), CODEX_TTL_S);

        let known = learn_cache_ttl(None, CODEX_TTL_S, NOW, miss(900)).unwrap();
        assert!(known.holds(CODEX_TTL_S, NOW + LEARN_TTL_LIFE_S - 1));
        assert!(!known.holds(CODEX_TTL_S, NOW + LEARN_TTL_LIFE_S), "too old");
        assert!(!known.holds(CLAUDE_TTL_S, NOW), "learned against another assumption");
    }

    #[test]
    fn claude_ttl_honors_env_overrides() {
        assert_eq!(claude_ttl_s(None, None), CLAUDE_TTL_S);
        assert_eq!(claude_ttl_s(Some("1h"), None), CLAUDE_TTL_S);
        assert_eq!(claude_ttl_s(Some("5m"), None), CLAUDE_TTL_5M_S);
        // Claude Code ignores these and keeps its one-hour default, so Ringo must not call its cache cold after five minutes
        for ignored in ["300", "300s", "5M", "", "unknown"] {
            assert_eq!(claude_ttl_s(Some(ignored), None), CLAUDE_TTL_S, "{ignored:?}");
        }
        assert_eq!(claude_ttl_s(Some("1h"), Some("1")), CLAUDE_TTL_5M_S);
        assert_eq!(claude_ttl_s(None, Some("true")), CLAUDE_TTL_5M_S);
        assert_eq!(claude_ttl_s(None, Some("on")), CLAUDE_TTL_5M_S);
        assert_eq!(claude_ttl_s(None, Some("0")), CLAUDE_TTL_S);
        assert_eq!(Price::claude(CLAUDE_TTL_S), Price::CLAUDE);
        assert_eq!(Price::claude(CLAUDE_TTL_5M_S).write_permille, 1_250);
    }
}

#[cfg(test)]
mod price_catalog_tests {
    use super::*;

    #[test]
    fn price_catalog_loads_overrides_and_validates_percent() {
        let cat = PriceCatalog::parse_json(
            r#"{"models": {"claude": {"read_permille": 100, "write_permille": 1500, "base_kept_percent": 60}}}"#,
        )
        .unwrap();
        assert_eq!(
            cat.lookup("CLAUDE"),
            Some(Price {
                read_permille: 100,
                write_permille: 1_500,
                base_kept_percent: 60,
            })
        );
        assert_eq!(cat.lookup("missing"), None);
        assert!(
            PriceCatalog::parse_json(
                r#"{"models": {"bad": {"read_permille": 50, "write_permille": 1000, "base_kept_percent": 101}}}"#,
            )
            .is_err()
        );
        assert!(PriceCatalog::parse_json("not json").is_err());
    }

    #[test]
    fn compaction_parse_with_bounds_supports_local_and_extended_windows() {
        assert_eq!(
            Compaction::parse_with_bounds("32k", Compaction::LOCAL_MIN, Compaction::EXTENDED_MAX),
            Ok(Compaction::Window(32_000))
        );
        assert_eq!(
            Compaction::parse_with_bounds("2m", Compaction::LOCAL_MIN, Compaction::EXTENDED_MAX),
            Ok(Compaction::Window(2_000_000))
        );
        assert!(Compaction::parse_with_bounds("8k", Compaction::LOCAL_MIN, Compaction::EXTENDED_MAX).is_err());
        assert!(Compaction::parse("32k").is_err());
    }
}
