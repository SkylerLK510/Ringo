//! Native Rust PAV isotonic cache-TTL estimator and hardened startup loader (`RINGO_CACHE_TTL`).
//!
//! Estimates empirical prompt-cache survival across the discrete grid
//! `[300, 600, 900, 1200, 1800, 2700, 3600, 5400, 7200]` seconds using:
//! - 14-day exponential decay weights and Kish effective sample size (`n_eff`),
//! - separate buckets for standard vs. overage turns,
//! - Empirical-Bayes shrinkage (`m_0 = 10`) toward the prior survival curve,
//! - Pool-Adjacent-Violators (PAV) antitonic (non-increasing) regression,
//! - corrected Wilson confidence bounds (`n_eff >= 25` 1s95 / `>= 35` 2s95 to raise;
//!   `n_eff >= 8` and `WUB_1s95 < 0.50` for fast drop),
//! - atomic `0600` `O_NOFOLLOW` persistence (`ttl-estimates.json`) via `state_file::replace`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;

pub const TTL_ESTIMATES_FILE: &str = "ttl-estimates.json";
pub const TTL_GRID: [u64; 9] = [300, 600, 900, 1200, 1800, 2700, 3600, 5400, 7200];

/// 14-day exponential decay time constant (seconds).
pub const DECAY_TAU_S: f64 = 14.0 * 86_400.0;
/// Maximum file age accepted on startup (14 days).
pub const MAX_ESTIMATE_AGE_S: u64 = 14 * 86_400;
/// Bounded read cap for `ttl-estimates.json`.
pub const MAX_ESTIMATE_FILE_BYTES: u64 = 256 * 1024;
/// Turns (effective) below which an estimate is the assumption it started from and is not used.
pub const MIN_N_EFF: f64 = 8.0;
/// How old saved estimates may be before a session works them out again.
pub const REFRESH_AFTER_S: u64 = 86_400;
/// Empirical-Bayes prior pseudo-count `m_0`.
pub const EB_M0: f64 = 10.0;

const Z_1S95: f64 = 1.644_853_626_951_472_2;
const Z_2S95: f64 = 1.959_963_984_540_054;

/// Opt-in mode for `RINGO_CACHE_TTL=static|auto|<secs>` (default: `Static`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheTtlMode {
    #[default]
    Static,
    Auto,
    Fixed(u64),
}

impl CacheTtlMode {
    pub fn from_env() -> Self {
        Self::parse(std::env::var("RINGO_CACHE_TTL").ok().as_deref())
    }

    pub fn parse(raw: Option<&str>) -> Self {
        let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::Static;
        };
        let lower = s.to_ascii_lowercase();
        match lower.as_str() {
            "static" | "off" | "default" => Self::Static,
            "auto" => Self::Auto,
            _ => lower
                .parse::<u64>()
                .ok()
                .filter(|&v| v > 0)
                .map_or(Self::Static, Self::Fixed),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TtlObservation {
    pub idle_s: u64,
    pub hit: bool,
    pub age_s: f64,
    pub overage: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderTtlEstimate {
    pub ttl_s: u64,
    pub n_eff: f64,
    pub overage_ttl_s: Option<u64>,
    pub overage_n_eff: f64,
    pub grid_survival: Vec<(u64, f64)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TtlEstimates {
    pub version: u32,
    pub generated_at: u64,
    pub providers: BTreeMap<String, ProviderTtlEstimate>,
}

/// Clamps a provider's TTL to safe operational bounds (`[60, 1800]` for `local`, `[300, 7200]` otherwise).
pub fn clamp_ttl_s(provider: &str, ttl_s: u64) -> u64 {
    if provider == "local" {
        ttl_s.clamp(60, 1800)
    } else {
        ttl_s.clamp(300, 7200)
    }
}

/// Corrected Wilson score interval `(lower, upper)` for success rate `p` with effective sample size `n_eff`.
pub fn wilson_bounds(p: f64, n_eff: f64, z: f64) -> (f64, f64) {
    if !n_eff.is_finite() || n_eff <= 0.0 {
        return (0.0, 1.0);
    }
    let p = p.clamp(0.0, 1.0);
    let z2 = z * z;
    let denom = 1.0 + z2 / n_eff;
    let center = (p + z2 / (2.0 * n_eff)) / denom;
    let rad = (z / denom) * ((p * (1.0 - p) / n_eff) + z2 / (4.0 * n_eff * n_eff)).sqrt();
    ((center - rad).clamp(0.0, 1.0), (center + rad).clamp(0.0, 1.0))
}

/// Pool-Adjacent-Violators (PAV) weighted antitonic (non-increasing) regression.
pub fn pav_non_increasing(values: &[f64], weights: &[f64]) -> Vec<f64> {
    assert_eq!(values.len(), weights.len());
    // Each block stores (start, end_exclusive, weighted_sum, total_weight).
    let mut blocks: Vec<(usize, usize, f64, f64)> = Vec::with_capacity(values.len());
    for (i, (&v, &w)) in values.iter().zip(weights.iter()).enumerate() {
        let w = w.max(1e-9);
        blocks.push((i, i + 1, v * w, w));
        while blocks.len() >= 2 {
            let n = blocks.len();
            let prev_mean = blocks[n - 2].2 / blocks[n - 2].3;
            let curr_mean = blocks[n - 1].2 / blocks[n - 1].3;
            // Non-increasing invariant: prev_mean >= curr_mean. Pool if violated.
            if prev_mean < curr_mean {
                let (_, end, s2, w2) = blocks.pop().unwrap();
                let last = blocks.last_mut().unwrap();
                last.1 = end;
                last.2 += s2;
                last.3 += w2;
            } else {
                break;
            }
        }
    }
    let mut out = vec![0.0; values.len()];
    for (start, end, s, w) in blocks {
        let mean = (s / w).clamp(0.0, 1.0);
        for slot in &mut out[start..end] {
            *slot = mean;
        }
    }
    out
}

fn bucket_index(idle_s: u64) -> usize {
    TTL_GRID.iter().position(|&g| idle_s <= g).unwrap_or(TTL_GRID.len() - 1)
}

fn estimate_bucket(provider: &str, default_ttl_s: u64, obs: &[TtlObservation]) -> (u64, f64, Vec<(u64, f64)>) {
    let k = TTL_GRID.len();
    let mut w_sum = vec![0.0; k];
    let mut w_sq = vec![0.0; k];
    let mut w_hit = vec![0.0; k];
    let mut total_w = 0.0;
    let mut total_w_sq = 0.0;

    let max_grid = *TTL_GRID.last().unwrap_or(&7200);
    for o in obs {
        if !o.age_s.is_finite() || o.age_s < 0.0 || o.idle_s > max_grid {
            continue;
        }
        let w = (-o.age_s / DECAY_TAU_S).exp();
        if w <= 0.0 {
            continue;
        }
        let idx = bucket_index(o.idle_s);
        w_sum[idx] += w;
        w_sq[idx] += w * w;
        if o.hit {
            w_hit[idx] += w;
        }
        total_w += w;
        total_w_sq += w * w;
    }

    let total_n_eff = if total_w_sq > 0.0 {
        (total_w * total_w) / total_w_sq
    } else {
        0.0
    };

    // Empirical-Bayes shrinkage toward a step-like prior centered at default_ttl_s.
    let mut eb_p = vec![0.0; k];
    let mut eb_w = vec![0.0; k];
    let mut obs_p_bin = vec![0.0; k];
    let mut bin_n_eff = vec![0.0; k];
    for i in 0..k {
        let prior = if TTL_GRID[i] <= default_ttl_s { 0.85 } else { 0.15 };
        let n_i = if w_sq[i] > 0.0 {
            (w_sum[i] * w_sum[i]) / w_sq[i]
        } else {
            0.0
        };
        bin_n_eff[i] = n_i;
        let obs_p = if w_sum[i] > 0.0 { w_hit[i] / w_sum[i] } else { prior };
        obs_p_bin[i] = obs_p;
        eb_p[i] = (n_i * obs_p + EB_M0 * prior) / (n_i + EB_M0);
        eb_w[i] = n_i + EB_M0;
    }

    let fitted = pav_non_increasing(&eb_p, &eb_w);
    let grid_survival: Vec<(u64, f64)> = TTL_GRID.iter().copied().zip(fitted.iter().copied()).collect();

    let mut chosen = default_ttl_s;

    // Fast drop check: if a grid point <= default_ttl_s has n_eff >= 8 and raw WUB_1s95 < 0.50, drop below it.
    for (i, &g) in TTL_GRID.iter().enumerate() {
        if g <= default_ttl_s && bin_n_eff[i] >= 8.0 {
            let (_, wub_1s95) = wilson_bounds(obs_p_bin[i], bin_n_eff[i], Z_1S95);
            if wub_1s95 < 0.50 {
                let lower = if i > 0 { TTL_GRID[i - 1] } else { TTL_GRID[0] };
                chosen = chosen.min(lower);
                break;
            }
        }
    }

    // Raise check: step upward monotonically across grid points > default_ttl_s.
    // 1-step raise requires n_eff >= 25 & WLB_1s95 >= 0.50; multi-step raises require n_eff >= 35 & WLB_2s95 >= 0.50.
    // Stops at the first unproven intermediate bin so we never skip over a gap.
    if chosen == default_ttl_s {
        let mut steps_above = 0usize;
        for (i, &g) in TTL_GRID.iter().enumerate() {
            if g <= default_ttl_s {
                continue;
            }
            steps_above += 1;
            let n_i = bin_n_eff[i];
            let (wlb_1s95, _) = wilson_bounds(fitted[i], n_i, Z_1S95);
            let (wlb_2s95, _) = wilson_bounds(fitted[i], n_i, Z_2S95);
            let ok_raise = if steps_above == 1 {
                n_i >= 25.0 && wlb_1s95 >= 0.50
            } else {
                n_i >= 35.0 && wlb_2s95 >= 0.50
            };
            if ok_raise {
                chosen = chosen.max(g);
            } else {
                break;
            }
        }
    }

    (clamp_ttl_s(provider, chosen), total_n_eff, grid_survival)
}

/// Estimates a provider's cache TTL from raw observations, separating standard vs. overage turns.
pub fn estimate_provider_ttl(
    provider: &str,
    default_ttl_s: u64,
    observations: &[TtlObservation],
) -> ProviderTtlEstimate {
    let std_obs: Vec<TtlObservation> = observations.iter().copied().filter(|o| !o.overage).collect();
    let ovg_obs: Vec<TtlObservation> = observations.iter().copied().filter(|o| o.overage).collect();
    let (ttl_s, n_eff, grid_survival) = estimate_bucket(provider, default_ttl_s, &std_obs);
    let (overage_ttl_s, overage_n_eff) = if ovg_obs.is_empty() {
        (None, 0.0)
    } else {
        let (t, n, _) = estimate_bucket(provider, default_ttl_s, &ovg_obs);
        (Some(t), n)
    };
    ProviderTtlEstimate {
        ttl_s,
        n_eff,
        overage_ttl_s,
        overage_n_eff,
        grid_survival,
    }
}

/// Atomically persists `ttl-estimates.json` (`0600`, `O_NOFOLLOW`, `fsync`, rename) via `state_file::replace`.
pub fn save_ttl_estimates(root: &Path, estimates: &TtlEstimates) -> std::io::Result<()> {
    let path = root.join(TTL_ESTIMATES_FILE);
    let bytes =
        serde_json::to_vec_pretty(estimates).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    crate::state_file::replace(&path, &bytes)
}

/// Hardened startup loader for `<root>/ttl-estimates.json`:
/// opens with `O_NOFOLLOW`, verifies regular file, caps read at 256 KiB, rejects future or stale
/// (`> 14d`) timestamps, and clamps every provider TTL to its valid range.
pub fn load_ttl_estimates(root: &Path, now_unix: u64) -> Option<TtlEstimates> {
    let path = root.join(TTL_ESTIMATES_FILE);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK: opening a FIFO of this name would otherwise wait for a writer
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_ESTIMATE_FILE_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_ESTIMATE_FILE_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > MAX_ESTIMATE_FILE_BYTES {
        return None;
    }
    let mut est: TtlEstimates = serde_json::from_slice(&buf).ok()?;
    if est.generated_at == 0 || est.generated_at > now_unix {
        return None;
    }
    if now_unix.saturating_sub(est.generated_at) > MAX_ESTIMATE_AGE_S {
        return None;
    }
    for (provider, entry) in &mut est.providers {
        entry.ttl_s = clamp_ttl_s(provider, entry.ttl_s);
        if let Some(ovg) = entry.overage_ttl_s {
            entry.overage_ttl_s = Some(clamp_ttl_s(provider, ovg));
        }
    }
    Some(est)
}

/// Resolves an agent's effective TTL under `RINGO_CACHE_TTL=static|auto|<secs>`.
pub fn resolve_ttl_s(
    mode: CacheTtlMode,
    provider: &str,
    static_or_learned_s: u64,
    estimates: Option<&TtlEstimates>,
) -> (u64, &'static str) {
    match mode {
        CacheTtlMode::Static => (static_or_learned_s, "static"),
        CacheTtlMode::Fixed(secs) => (clamp_ttl_s(provider, secs), "env_fixed"),
        CacheTtlMode::Auto => {
            // too few turns to have moved it from the assumption say nothing against what was learned
            if let Some(est) = estimates
                .and_then(|e| e.providers.get(provider))
                .filter(|e| e.n_eff >= MIN_N_EFF)
            {
                (clamp_ttl_s(provider, est.ttl_s), "auto_pav")
            } else {
                (static_or_learned_s, "auto_fallback")
            }
        }
    }
}

/// Default static TTLs per provider used as the PAV prior when ingesting `usage.jsonl`.
fn default_prior_ttl_s(provider: &str) -> u64 {
    match provider {
        "claude" => crate::context_policy::CLAUDE_TTL_S,
        "codex" => crate::context_policy::CODEX_TTL_S,
        "local" => crate::context_policy::LOCAL_TTL_S,
        _ => 1200,
    }
}

/// Ingests `usage.jsonl` rows natively in Rust to estimate per-provider cache TTLs.
pub fn ingest_usage_rows(rows: &[serde_json::Value], now_unix: u64) -> TtlEstimates {
    let mut by_provider: BTreeMap<String, Vec<TtlObservation>> = BTreeMap::new();
    for row in rows {
        let Some(agent) = row.get("agent").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(idle_s) = row.get("first_call_idle_s").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let Some(first_in) = row.get("first_call_input").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        if first_in == 0 {
            continue;
        }
        // a count that was not reported is no miss
        let Some(first_cr) = row.get("first_call_cache_read").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let ts = row
            .get("at")
            .or_else(|| row.get("ts"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(now_unix);
        if ts > now_unix {
            continue;
        }
        let age_s = now_unix.saturating_sub(ts) as f64;
        if age_s > (MAX_ESTIMATE_AGE_S as f64) * 2.0 {
            continue;
        }
        let overage = row
            .get("is_using_overage")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let hit = (first_cr as u128) * 2 >= (first_in as u128);
        by_provider.entry(agent.to_string()).or_default().push(TtlObservation {
            idle_s,
            hit,
            age_s,
            overage,
        });
    }
    let mut providers = BTreeMap::new();
    for (provider, obs) in by_provider {
        let est = estimate_provider_ttl(&provider, default_prior_ttl_s(&provider), &obs);
        providers.insert(provider, est);
    }
    TtlEstimates {
        version: 1,
        generated_at: now_unix,
        providers,
    }
}

/// Refreshes `<root>/ttl-estimates.json` atomically (`0600`, `O_NOFOLLOW`) from `usage.jsonl` rows.
pub fn refresh_from_usage_ledger(
    root: &Path,
    rows: &[serde_json::Value],
    now_unix: u64,
) -> std::io::Result<TtlEstimates> {
    let est = ingest_usage_rows(rows, now_unix);
    save_ttl_estimates(root, &est)?;
    Ok(est)
}

/// The estimates a session starts with: none unless `RINGO_CACHE_TTL=auto`, else the saved ones, worked out again from
/// `usage.jsonl` once they are a day old.
pub(crate) fn at_startup(mode: CacheTtlMode, root: &Path, now_unix: u64) -> Option<TtlEstimates> {
    if mode != CacheTtlMode::Auto {
        return None;
    }
    load_ttl_estimates(root, now_unix)
        .filter(|e| now_unix.saturating_sub(e.generated_at) < REFRESH_AFTER_S)
        .or_else(|| {
            let rows = crate::usage_ledger::read_usage_rows(&root.join("usage.jsonl"));
            let estimates = ingest_usage_rows(&rows.0, now_unix);
            let _ = save_ttl_estimates(root, &estimates); // kept for the next session; this one has them either way
            Some(estimates)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn estimates_are_used_only_when_asked_for_and_backed_by_turns() {
        let dir = std::env::temp_dir().join(format!("ringo-ttl-startup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let now = 1_800_000_000u64;
        let row = |agent: &str, read: Option<u64>| {
            let mut row = serde_json::json!({
                "agent": agent, "at": now - 60, "first_call_idle_s": 1700, "first_call_input": 10_000,
            });
            if let Some(read) = read {
                row["first_call_cache_read"] = read.into();
            }
            format!("{row}\n")
        };
        let rows: String = (0..30)
            .map(|_| row("codex", Some(9_000)) + &row("claude", None))
            .collect();
        fs::write(dir.join("usage.jsonl"), rows).unwrap();

        assert!(at_startup(CacheTtlMode::Static, &dir, now).is_none());
        assert!(!dir.join(TTL_ESTIMATES_FILE).exists());

        let est = at_startup(CacheTtlMode::Auto, &dir, now).unwrap();
        assert_eq!(load_ttl_estimates(&dir, now).as_ref(), Some(&est));
        let resolve = |provider: &str| resolve_ttl_s(CacheTtlMode::Auto, provider, 300, Some(&est));
        assert_eq!(resolve("codex"), (1800, "auto_pav"));
        // rows without a cache count are no misses, and nothing measured leaves what was learned alone
        assert_eq!(resolve("claude"), (300, "auto_fallback"));
        let paid = ingest_usage_rows(
            &(0..30)
                .map(|_| {
                    serde_json::json!({
                        "agent": "claude", "at": now - 60, "first_call_idle_s": 200, "first_call_input": 10_000,
                        "first_call_cache_read": 0, "is_using_overage": true,
                    })
                })
                .collect::<Vec<_>>(),
            now,
        );
        assert_eq!(
            resolve_ttl_s(CacheTtlMode::Auto, "claude", 300, Some(&paid)),
            (300, "auto_fallback")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_place_of_the_estimates_is_not_waited_for() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("ringo-ttl-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = std::ffi::CString::new(dir.join(TTL_ESTIMATES_FILE).as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (done, wait) = std::sync::mpsc::channel();
        let folder = dir.clone();
        std::thread::spawn(move || done.send(load_ttl_estimates(&folder, 1_800_000_000).is_none()));
        assert_eq!(wait.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pav_enforces_non_increasing_order() {
        let fitted = pav_non_increasing(&[0.6, 0.9, 0.4, 0.5], &[1.0, 1.0, 1.0, 1.0]);
        assert!((fitted[0] - 0.75).abs() < 1e-6);
        assert!((fitted[1] - 0.75).abs() < 1e-6);
        assert!((fitted[2] - 0.45).abs() < 1e-6);
        assert!((fitted[3] - 0.45).abs() < 1e-6);
    }

    #[test]
    fn fast_drop_and_raise_and_overage_isolation() {
        // 15 recent misses at 1200s -> fast drop below 1200s for codex (default 1200s).
        let misses: Vec<TtlObservation> = (0..15)
            .map(|_| TtlObservation {
                idle_s: 1100,
                hit: false,
                age_s: 60.0,
                overage: false,
            })
            .collect();
        let est = estimate_provider_ttl("codex", 1200, &misses);
        assert!(est.ttl_s < 1200, "expected fast drop, got {}", est.ttl_s);

        // 30 recent hits at 1800s -> raise codex from 1200s to 1800s, while overage misses stay isolated.
        let mut mixed: Vec<TtlObservation> = (0..30)
            .map(|_| TtlObservation {
                idle_s: 1700,
                hit: true,
                age_s: 60.0,
                overage: false,
            })
            .collect();
        for _ in 0..15 {
            mixed.push(TtlObservation {
                idle_s: 1100,
                hit: false,
                age_s: 60.0,
                overage: true,
            });
        }
        let est2 = estimate_provider_ttl("codex", 1200, &mixed);
        assert_eq!(est2.ttl_s, 1800);
        assert!(est2.overage_ttl_s.unwrap() < 1200);
    }

    #[test]
    fn save_and_load_rejects_future_stale_and_clamps() {
        let dir = std::env::temp_dir().join(format!("ringo-ttl-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let now = 1_800_000_000u64;

        let mut providers = BTreeMap::new();
        providers.insert(
            "claude".into(),
            ProviderTtlEstimate {
                ttl_s: 99_999,
                n_eff: 40.0,
                overage_ttl_s: Some(10),
                overage_n_eff: 10.0,
                grid_survival: vec![],
            },
        );
        providers.insert(
            "local".into(),
            ProviderTtlEstimate {
                ttl_s: 9_999,
                n_eff: 20.0,
                overage_ttl_s: None,
                overage_n_eff: 0.0,
                grid_survival: vec![],
            },
        );
        let est = TtlEstimates {
            version: 1,
            generated_at: now - 100,
            providers,
        };
        save_ttl_estimates(&dir, &est).unwrap();

        let loaded = load_ttl_estimates(&dir, now).expect("valid estimate");
        assert_eq!(loaded.providers["claude"].ttl_s, 7200);
        assert_eq!(loaded.providers["claude"].overage_ttl_s, Some(300));
        assert_eq!(loaded.providers["local"].ttl_s, 1800);

        // Future timestamp rejected.
        assert!(load_ttl_estimates(&dir, now - 200).is_none());
        // Stale (>14d) rejected.
        assert!(load_ttl_estimates(&dir, now + MAX_ESTIMATE_AGE_S + 100).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ingest_usage_rows_and_refresh_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ringo-ttl-ingest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let now = 1_800_000_000u64;
        let rows: Vec<serde_json::Value> = (0..30)
            .map(|i| {
                serde_json::json!({
                    "agent": "codex",
                    "at": now - (i * 10),
                    "first_call_idle_s": 1700,
                    "first_call_input": 10000,
                    "first_call_cache_read": 9000,
                    "is_using_overage": false
                })
            })
            .collect();
        let est = refresh_from_usage_ledger(&dir, &rows, now).unwrap();
        assert_eq!(est.providers["codex"].ttl_s, 1800);
        let loaded = load_ttl_estimates(&dir, now).expect("reloaded estimate");
        assert_eq!(loaded.providers["codex"].ttl_s, 1800);
        let _ = fs::remove_dir_all(&dir);
    }
}
