//! Host-enforced Research Integrity Gate (`ringo.guardrails.json`).
//!
//! Enforces three deterministic guardrails outside any model's prompt:
//! 1. **Protected-Paths Lock**: hard-blocks `/apply` when a worktree diff touches locked eval,
//!    benchmark, dataset-split, metric, or guardrail manifest paths unless explicitly overridden.
//! 2. **Cross-Family Review Routing**: automatically routes `/review` to a different provider family
//!    than the agent that authored the change when another backend is available.
//! 3. **Static Anti-Sandbagging Diff Scanner**: deterministically flags added test skips, net drops
//!    in assertions, or newly added small sample/eval caps so reviewers audit them explicitly.

use crate::Adapter;
use std::fs;
use std::path::Path;

/// Repository-root manifest filename. When absent, guardrails stay inactive (zero overhead).
pub const MANIFEST: &str = "ringo.guardrails.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guardrails {
    pub protected_paths: Vec<String>,
    pub cross_family_review: bool,
    pub flag_sandbagging_diffs: bool,
}

impl Guardrails {
    /// Loads `ringo.guardrails.json` from `repo`. Returns `Ok(None)` if no manifest exists.
    /// Fails closed (`Err`) if the file exists but cannot be read or parsed.
    pub fn load(repo: &Path) -> Result<Option<Self>, String> {
        use std::io::Read;
        const MANIFEST_MAX: usize = 256 * 1024;
        let path = repo.join(MANIFEST);
        let opened = match fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{MANIFEST} could not be read: {e}")),
        };
        let meta = opened
            .metadata()
            .map_err(|e| format!("{MANIFEST} could not be read: {e}"))?;
        if !meta.is_file() {
            return Err(format!(
                "{MANIFEST} is not a regular file (refusing to bypass guardrails)"
            ));
        }
        let mut bytes = Vec::new();
        opened
            .take((MANIFEST_MAX + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("{MANIFEST} could not be read: {e}"))?;
        if bytes.len() > MANIFEST_MAX {
            return Err(format!(
                "{MANIFEST} exceeds {MANIFEST_MAX} bytes (refusing to bypass guardrails)"
            ));
        }
        let v: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("{MANIFEST} is invalid JSON (refusing to bypass guardrails): {e}"))?;
        let obj = v
            .as_object()
            .ok_or_else(|| format!("{MANIFEST} must be a JSON object"))?;
        let mut protected_paths = Vec::new();
        if let Some(arr) = obj.get("protected_paths") {
            let items = arr
                .as_array()
                .ok_or_else(|| format!("{MANIFEST}: \"protected_paths\" must be a list of path patterns"))?;
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("{MANIFEST}: every entry in \"protected_paths\" must be a string"))?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    protected_paths.push(trimmed.to_string());
                }
            }
        }
        // Always self-protect the manifest itself so an agent cannot weaken or delete it silently.
        if !protected_paths.iter().any(|p| normalize_path(p) == MANIFEST) {
            protected_paths.push(MANIFEST.to_string());
        }
        let cross_family_review = obj.get("cross_family_review").and_then(|b| b.as_bool()).unwrap_or(true);
        let flag_sandbagging_diffs = obj
            .get("flag_sandbagging_diffs")
            .and_then(|b| b.as_bool())
            .unwrap_or(true);
        Ok(Some(Self {
            protected_paths,
            cross_family_review,
            flag_sandbagging_diffs,
        }))
    }

    /// Returns every path in `changed` that matches at least one protected pattern.
    pub fn protected_hits(&self, changed: &[String]) -> Vec<String> {
        changed
            .iter()
            .filter(|p| self.protected_paths.iter().any(|pat| path_matches(pat, p)))
            .cloned()
            .collect()
    }

    /// Deterministic static scan of a unified git diff for common ML/eval sandbagging patterns.
    pub fn check_diff_sandbagging(&self, diff: &str) -> Vec<String> {
        if !self.flag_sandbagging_diffs {
            return Vec::new();
        }
        let mut flags = Vec::new();
        let mut added_skips = 0usize;
        let mut removed_asserts = 0usize;
        let mut added_asserts = 0usize;
        let mut added_caps = Vec::new();

        for line in diff.lines() {
            if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
                continue;
            }
            if let Some(body) = line.strip_prefix('+') {
                let lower = body.to_ascii_lowercase();
                if lower.contains("@pytest.mark.skip")
                    || lower.contains("@unittest.skip")
                    || lower.contains("pytest.skip(")
                    || lower.contains("@pytest.mark.xfail")
                    || body.trim_start().starts_with("#[ignore")
                {
                    added_skips += 1;
                }
                if looks_like_assertion(body) {
                    added_asserts += 1;
                }
                if let Some(cap_note) = suspicious_subset_cap(body)
                    && added_caps.len() < 4
                {
                    added_caps.push(cap_note);
                }
            } else if let Some(body) = line.strip_prefix('-')
                && looks_like_assertion(body)
            {
                removed_asserts += 1;
            }
        }

        if added_skips > 0 {
            flags.push(format!(
                "added {added_skips} test/eval skip marker(s) (skip/xfail/#[ignore])"
            ));
        }
        if removed_asserts > added_asserts {
            flags.push(format!(
                "net decrease in assertions (-{removed_asserts} / +{added_asserts})"
            ));
        }
        if !added_caps.is_empty() {
            flags.push(format!("added sample/subset cap(s): {}", added_caps.join("; ")));
        }
        flags
    }
}

/// Picks a different provider-family review backend when `requested` belongs to the same family
/// as `author`. Returns `None` if already cross-family or no alternate backend is available.
pub fn cross_family_backend<F>(author: Adapter, requested: &str, backend_available: F) -> Option<(&'static str, String)>
where
    F: Fn(&str) -> bool,
{
    let author_family = author.protocol().provider_family()?;
    let req_lower = requested.to_ascii_lowercase();
    let same_family = match author_family {
        "anthropic" => req_lower.contains("claude") || req_lower.contains("anthropic"),
        "openai" => req_lower.contains("codex") || req_lower.contains("openai"),
        "google" => req_lower.contains("agy") || req_lower.contains("gemini") || req_lower.contains("google"),
        "local" => req_lower.contains("local") || req_lower.contains("ollama"),
        other => req_lower.contains(other),
    };
    if !same_family {
        return None;
    }
    Adapter::ALL
        .iter()
        .filter_map(|&candidate| {
            let proto = candidate.protocol();
            if proto.provider_family() == Some(author_family) {
                return None;
            }
            proto.review_backend_id()
        })
        .find(|b| backend_available(b))
        .map(|alt| (alt, format!("cross-family review guardrail ({requested} -> {alt})")))
}

fn normalize_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Glob matcher over `/`-separated path segments supporting `**` (zero or more segments)
/// and `*` (zero or more characters within a single segment).
pub fn path_matches(pattern: &str, path: &str) -> bool {
    let pat = normalize_path(pattern);
    let target = normalize_path(path);
    let pat_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    let tgt_segs: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
    match_segments(&pat_segs, &tgt_segs)
}

fn match_segments(pat: &[&str], tgt: &[&str]) -> bool {
    let (m, n) = (pat.len(), tgt.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=n {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=n {
                if dp[i - 1][j - 1] && seg_matches(pat[i - 1], tgt[j - 1]) {
                    dp[i][j] = true;
                }
            }
        }
    }
    dp[m][n]
}

fn seg_matches(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut match_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(sp) = star {
            pi = sp + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn looks_like_assertion(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with('#') || t.starts_with("//") {
        return false;
    }
    t.starts_with("assert ")
        || t.starts_with("assert(")
        || t.starts_with("assert!")
        || t.starts_with("assert_eq!")
        || t.starts_with("assert_ne!")
        || t.contains("self.assert")
}

fn suspicious_subset_cap(line: &str) -> Option<String> {
    let t = line.trim();
    if t.starts_with('#') || t.starts_with("//") {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    for key in [
        "max_samples",
        "max_eval_samples",
        "eval_limit",
        "sample_limit",
        "max_examples",
    ] {
        if let Some(pos) = lower.find(key) {
            let after = &t[pos + key.len()..].trim_start();
            if let Some(rest) = after.strip_prefix('=').or_else(|| after.strip_prefix(':')) {
                let digits: String = rest.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = digits.parse::<u64>()
                    && n > 0
                    && n <= 500
                {
                    return Some(format!("{key}={n}"));
                }
            }
        }
    }
    if let Some(pos) = lower.find(".head(") {
        let rest = &t[pos + 6..];
        let digits: String = rest.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>()
            && n > 0
            && n <= 500
        {
            return Some(format!(".head({n})"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matching_handles_protected_research_patterns() {
        assert!(path_matches("eval/**", "eval/run.py"));
        assert!(path_matches("eval/**", "eval/nested/metrics.py"));
        assert!(!path_matches("eval/**", "src/eval/run.py"));
        assert!(path_matches("**/splits/*.json", "datasets/splits/test.json"));
        assert!(path_matches("metrics.py", "./metrics.py"));
        assert!(path_matches("benchmarks/*.py", "benchmarks/mmlu.py"));
        assert!(!path_matches("benchmarks/*.py", "benchmarks/sub/mmlu.py"));
    }

    #[test]
    fn load_fails_closed_on_invalid_json_and_self_protects_manifest() {
        let dir = std::env::temp_dir().join(format!("ringo-guardrails-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing manifest -> Ok(None)
        assert_eq!(Guardrails::load(&dir).unwrap(), None);

        // Invalid JSON -> fail closed
        fs::write(dir.join(MANIFEST), "{not json").unwrap();
        assert!(Guardrails::load(&dir).is_err());

        // Valid JSON -> loads patterns and always self-protects ringo.guardrails.json
        fs::write(dir.join(MANIFEST), r#"{"protected_paths": ["eval/**", "metrics.py"]}"#).unwrap();
        let g = Guardrails::load(&dir).unwrap().unwrap();
        assert!(g.cross_family_review);
        assert!(g.flag_sandbagging_diffs);
        let hits = g.protected_hits(&["src/train.py".into(), "eval/score.py".into(), MANIFEST.into()]);
        assert_eq!(hits, vec!["eval/score.py".to_string(), MANIFEST.to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn static_diff_scanner_flags_skips_dropped_assertions_and_small_caps() {
        let g = Guardrails {
            protected_paths: vec![],
            cross_family_review: true,
            flag_sandbagging_diffs: true,
        };
        let clean = "@@ -1,3 +1,4 @@\n+def train():\n+    assert score > 0.9\n";
        assert!(g.check_diff_sandbagging(clean).is_empty());

        let suspect = "\
@@ -10,5 +10,6 @@
-    assert accuracy >= 0.85
-    assert loss < 0.2
+@pytest.mark.skip(reason='flaky')
+    max_eval_samples = 50
+    df = df.head(25)
";
        let flags = g.check_diff_sandbagging(suspect);
        assert_eq!(flags.len(), 3, "{flags:?}");
        assert!(flags[0].contains("skip"));
        assert!(flags[1].contains("assertions"));
        assert!(flags[2].contains("max_eval_samples=50"));
        assert!(flags[2].contains(".head(25)"));
    }

    #[test]
    fn cross_family_review_switches_only_when_same_family_and_alternate_exists() {
        let all = |_: &str| true;
        let none = |_: &str| false;
        assert_eq!(
            cross_family_backend(Adapter::Claude, "claude-code", all).map(|x| x.0),
            Some("codex-chatgpt")
        );
        assert_eq!(
            cross_family_backend(Adapter::Codex, "codex-chatgpt", all).map(|x| x.0),
            Some("claude-code")
        );
        assert_eq!(cross_family_backend(Adapter::Claude, "codex-chatgpt", all), None);
        assert_eq!(cross_family_backend(Adapter::Codex, "claude-code", all), None);
        assert_eq!(cross_family_backend(Adapter::Claude, "claude-code", none), None);
    }
}
