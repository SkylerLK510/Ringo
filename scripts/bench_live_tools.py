"""Paired development benchmark. Private suite: see docs/reference/LIVE-TOOLS-BENCH.md."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import statistics
import subprocess
import sys
import time

MODES = {"baseline": "0", "additive": "additive", "strict": "strict", "choice": "choice", "cli": "cli"}
WARM = b"Reply with the one word ok. Use no tools."

# What a program started by an agent inherits from it, and what the owner set for Ringo: either would change the arms.
INHERITED = ("CLAUDE", "T3CODE", "RINGO_")
LOGIN = ("CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN")


def clean_env(env):
    return {k: v for k, v in env.items() if k in LOGIN or not k.startswith(INHERITED)}


def unique_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"duplicate key: {key}")
        obj[key] = value
    return obj


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def snapshot(root):
    files = {}
    for p in sorted(root.rglob("*")):
        if p.is_symlink() or ".git" in p.relative_to(root).parts:
            raise ValueError(f"export a clean source snapshot without links or .git: {p}")
        if p.is_file():
            files[str(p.relative_to(root))] = [digest(p), p.stat().st_mode]
    if not files:
        raise ValueError(f"empty snapshot: {root}")
    return files


def save(path, obj):
    path.write_text(json.dumps(obj, indent=2, sort_keys=True) + "\n")


def schedule(suite, arms, repeats, seed):
    rng = random.Random(seed)
    tasks = list(suite["tasks"])
    rng.shuffle(tasks)
    for i in range(repeats):
        for index, task in enumerate(tasks):
            for provider, model in sorted(suite["models"].items()):
                offset = (index + i) % len(arms)
                for arm in arms[offset:] + arms[:offset]:
                    yield dict(task=task, repeat=i, provider=provider, model_id=model, arm=arm)


def choice_trials(suite, repeats, seed):
    """Mirror randomized build order within each block of two fresh sessions per build."""
    rng = random.Random(seed)
    tasks = list(suite["tasks"])
    rng.shuffle(tasks)
    start = rng.randrange(2)
    for i in range(repeats):
        for index, task in enumerate(tasks):
            for provider, model in sorted(suite["models"].items()):
                order = ["reference", "candidate"]
                if (index + i + start) % 2:
                    order.reverse()
                for phase, sequence in enumerate((order, order[::-1])):
                    for arm in sequence:
                        yield dict(task=task, repeat=2*i + phase, provider=provider, model_id=model,
                                   arm=arm, phase=("first", "repeat")[phase])


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], timeout=30, stderr=subprocess.PIPE)


def prepare(folder, source, expected):
    folder.mkdir()
    for name in ("home", "state"):
        (folder / name).mkdir()
    # Claude reads its owner's settings wherever Ringo's home is, so Ringo has to see the same ones.
    settings = Path.home() / ".claude/settings.json"
    if settings.is_file():
        (folder / "home/.claude").mkdir()
        (folder / "home/.claude/settings.json").symlink_to(settings)
    repo = folder / "repo"
    shutil.copytree(source, repo)
    if snapshot(repo) != expected:
        raise ValueError("source changed")
    git(repo, "init", "-q")
    git(repo, "add", "-f", ".")
    git(repo, "-c", "user.email=bench@localhost", "-c", "user.name=Bench",
        "-c", "commit.gpgsign=false", "commit", "-qm", "Start")
    return git(repo, "rev-parse", "HEAD").decode().strip()


def binaries_for(build):
    suffix = ".exe" if os.name == "nt" else ""
    return [build / "examples" / ("bench_turn" + suffix), build / ("ringo" + suffix)]


def turn(folder, row, case, build, limit, identity, mode="ask", warm=False):
    """One turn, run and graded. One that warms only fills the provider's cache with what an arm sends first."""
    base = prepare(folder, case / "source", identity["files"])
    offered = "choice" if row["arm"] in ("reference", "candidate") else row["arm"]
    env = dict(clean_env(os.environ), RINGO_NATIVE_TOOLS=MODES[offered],
               RINGO_RELEASE_HOME=str(folder / "state"))
    start = time.monotonic()
    with (folder / "driver.log").open("wb") as log:
        try:
            result = subprocess.run([*binaries_for(build),
                                     row["provider"], row["model_id"], str(limit), identity["access"], mode],
                                    input=WARM if warm else (case / "prompt.txt").read_bytes(), cwd=folder,
                                    stdout=subprocess.PIPE, stderr=log, env=env, timeout=limit + 30)
        except subprocess.TimeoutExpired:
            row.update(timeout=True, driver_timeout=True)
            raise
    row["seconds"] = round(time.monotonic() - start, 3)
    result.check_returncode()
    data = json.loads(result.stdout)
    if data.get("offered") != offered:
        raise ValueError("driver did not confirm requested tools (check settings and rebuild both binaries)")
    tree = Path(data.pop("tree")).resolve()
    if not tree.is_relative_to(folder):
        raise ValueError("unexpected worktree")
    reply = folder / "reply.txt"
    reply.write_text(data.pop("reply"))
    row.update(data)
    if warm:
        return
    if row["provider"] == "claude":
        row["usage_models"] = usage_models(folder / "state")
    usage = folder / "state/native-uses.jsonl"
    if usage.exists():
        events = [json.loads(line) for line in usage.read_text().splitlines()]
        row["do_calls"] = len(events)
        row["failed_steps"] = sum(sum(e["failed"].values()) for e in events)
        row["unknown_steps"] = sum(len(e["unknown"]) for e in events)
    if not row["done"]:
        return
    git(tree, "add", "-A")
    (folder / "change.patch").write_bytes(git(tree, "diff", "--cached", "--binary", base))
    changed = git(tree, "diff", "--cached", "--no-renames", "--name-only", "-z", base)
    row["changed"] = [os.fsdecode(p) for p in changed.split(b"\0") if p]
    if identity["access"] == "read":
        ignored = git(tree, "ls-files", "--others", "--ignored", "--exclude-standard", "-z")
        row["ignored_created"] = [os.fsdecode(p) for p in ignored.split(b"\0") if p]
    with (folder / "grade.log").open("wb") as log:
        grade = subprocess.run([sys.executable, "-I", case / "grade.py", reply],
                               cwd=tree, stdout=log, stderr=log, timeout=60)
    if grade.returncode not in (0, 1):
        raise ValueError("grader error")
    row["verified"] = grade.returncode == 0 and not (
        identity["access"] == "read" and (row["changed"] or row["ignored_created"]))


def opening_cache(pairs, reference, arm):
    """Describe the same graded pairs on both sides. Never treat missing counts as misses."""
    def measured(row):
        usage = row.get("opening_cache")
        return isinstance(usage, dict) and all(
            type(usage.get(k)) is int and usage[k] >= 0 for k in ("read", "write"))

    observed = [(a["opening_cache"], b["opening_cache"]) for a, b in pairs if measured(a) and measured(b)]
    result = dict(measured_pairs=len(observed), unknown_pairs=len(pairs) - len(observed))
    if observed:
        result["one_sided_reuse"] = sum((a["read"] > 0) != (b["read"] > 0) for a, b in observed)
        deltas = [b["write"] - a["write"] for a, b in observed if a["read"] and b["read"]]
        result["both_reused_pairs"] = len(deltas)
        result["median_write_delta_when_both_reused"] = statistics.median(deltas) if deltas else None
        for i, label in enumerate((reference, arm)):
            result[label] = dict(read=sum(p[i]["read"] for p in observed),
                                 write=sum(p[i]["write"] for p in observed),
                                 zero_read=sum(p[i]["read"] == 0 for p in observed))
    return result


def summarize(rows):
    report = {}
    for provider in sorted({r["provider"] for r in rows}):
        group = [r for r in rows if r["provider"] == provider]
        modes = {r["arm"] for r in group}
        comparisons = [("baseline", arm) for arm in sorted(modes - {"baseline"})] if "baseline" in modes else []
        if {"reference", "candidate"} <= modes:
            comparisons.append(("reference", "candidate"))
        if {"choice", "additive"} <= modes:
            comparisons.append(("additive", "choice"))
        for reference, arm in comparisons:
            sides = [{(r["task"], r["repeat"]): r for r in group if r["arm"] == name} for name in (reference, arm)]
            # A turn missing on either side is an incomplete pair, not an error or a silent omission.
            pairs = [tuple(side.get(key) for side in sides) for key in sorted(sides[0].keys() | sides[1].keys())]
            valid = [(a, b) for a, b in pairs if a and b and all(
                "verified" in r and (not r.get("model") or r["model"] == r["model_id"])
                for r in (a, b))
                     and a.get("model") == b.get("model")]
            out = dict(planned=len(pairs), graded=len(valid),
                       incomplete=len(pairs) - len(valid),
                       timeouts={k: sum(bool(p[i] and p[i].get("timeout")) for p in pairs)
                                 for i, k in enumerate((reference, arm))},
                       model_unreported=sum(not a.get("model") for a, b in valid),
                       wins=sum(b["verified"] and not a["verified"] for a, b in valid),
                       losses=sum(a["verified"] and not b["verified"] for a, b in valid))
            if provider == "claude":
                out["opening_cache"] = opening_cache(valid, reference, arm)
            for n, label in enumerate((reference, arm)):
                side = [p[n] for p in valid]
                out[label] = {"passed": sum(r["verified"] for r in side)}
                if len(valid) == len(pairs):
                    out[label]["cost"] = cost_per_pass(side)
                for k in ("tokens", "calls", "seconds", "denied"):
                    if side and (k == "denied" or all(r.get(k) for r in side)):
                        out[label][k] = round(sum(r[k] for r in side), 3)
                if reference == "reference" and side:
                    for k in ("input", "cache_read", "cache_write", "output"):
                        if all(type(r.get(k)) is int and r[k] >= 0 for r in side):
                            out[label][k] = sum(r[k] for r in side)
            label = arm if reference == "baseline" else f"{arm}-vs-{reference}"
            report[f"{provider}/{label}"] = out
    return report


def usage_models(state):
    """The models behind a Claude turn's tokens, which include its subagents, helper calls and Ringo's helpers."""
    models = set()
    for path in state.glob("shell/*/jobs/*/events.jsonl"):
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            if '"modelUsage"' in line or '"model_usage_since_last_result"' in line:
                try:
                    event = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if isinstance(event, dict) and event.get("type") == "result":
                    used = event.get("model_usage_since_last_result") or event.get("modelUsage")
                    models.update(used if isinstance(used, dict) else ())
    return sorted(models)


def cost_per_pass(rows):
    """Charge failed attempts too. Suppress estimates if any usage is missing."""
    passed = sum(r.get("verified") is True for r in rows)
    result = dict(attempts=len(rows), passed=passed, tokens_per_pass=None, weighted_per_pass=None)
    keys = ("input", "cache_read", "cache_write", "output")
    if not rows or any(type(r.get("tokens")) is not int or r["tokens"] <= 0 for r in rows):
        return result
    if passed:
        result["tokens_per_pass"] = round(sum(r["tokens"] for r in rows) / passed, 3)
    if any(any(type(r.get(k)) is not int or r[k] < 0 for k in keys)
           or sum(r[k] for k in keys) != r["tokens"] for r in rows):
        return result
    result["usage"] = {k: sum(r[k] for r in rows) for k in keys}
    # Fixed pilot assumptions, independent of the runtime billing tables.
    rates = {("claude", "claude-sonnet-5-6"): ("input_equivalents", (20, 1, 40, 100), 20),
             ("codex", "gpt-6-astra"): ("estimated_credits", (250, 25, 250, 1250), 1_000_000)}
    models = {(r["provider"], r.get("model")) for r in rows}
    # One model's weights say nothing about tokens another model used, or may have used.
    mixed = any(r["provider"] == "claude" and r.get("usage_models") != [r.get("model")]
                or any((u.get("provider"), u.get("model")) != (r["provider"], r.get("model")) for u in r.get("usage", ()))
                for r in rows)
    if passed and not mixed and len(models) == 1 and (rate := rates.get(next(iter(models)))):
        unit, weights, divisor = rate
        total = sum(result["usage"][k] * w for k, w in zip(keys, weights))
        result.update(unit=unit, weighted_per_pass=round(total / (divisor * passed), 6))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--build", type=Path, default=Path("cli/target/release"))
    parser.add_argument("--candidate", choices=["strict", "additive", "choice", "cli", "both", "all"], default="additive")
    parser.add_argument("--choice-build", type=Path, help="compare two choice builds in mirrored blocks")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--seconds", type=int, default=180)
    parser.add_argument("--mode", choices=["ask", "auto"], default="ask",
                        help="ask refuses every request; auto lets each provider's reviewer and sandbox decide")
    parser.add_argument("--live", action="store_true")
    args = parser.parse_args()
    root, output, build = (p.resolve() for p in (args.suite, args.output, args.build))
    for path in (root, output):
        if subprocess.run(["git", "-C", next(p for p in [path, *path.parents] if p.exists()),
                           "rev-parse", "--git-dir"], capture_output=True).returncode == 0:
            parser.error("keep private suites and outputs outside Git repositories")
    if output.is_relative_to(root):
        parser.error("keep outputs outside the suite")
    suite = json.loads((root / "suite.json").read_text(), object_pairs_hook=unique_object)
    if (not isinstance(suite["models"], dict) or not isinstance(suite["tasks"], dict)
            or any(not isinstance(m, str) or not m.strip() for m in suite["models"].values())
            or not suite["models"] or set(suite["models"]) - {"claude", "codex"}
            or not suite["tasks"]
            or min(args.repeat, args.seconds) < 1):
        parser.error("invalid models, tasks, repeats or timeout")
    identities = {}
    for name, access in suite["tasks"].items():
        if name != Path(name).name or name in ("", ".", "..") or access not in ("read", "write"):
            parser.error("invalid task")
        case = root / name
        identities[name] = dict(access=access, files=snapshot(case / "source"),
                                prompt=digest(case / "prompt.txt"), grader=digest(case / "grade.py"))
    arms = ["baseline"] + (["strict", "additive"] if args.candidate == "both" else [args.candidate])
    if args.candidate == "all":
        arms = list(MODES)
    rows = list(schedule(suite, arms, args.repeat, args.seed))
    builds = {arm: build for arm in arms}
    if args.choice_build:
        if args.candidate != "choice":
            parser.error("--choice-build requires --candidate choice")
        builds = {"reference": build, "candidate": args.choice_build.resolve()}
        rows = list(choice_trials(suite, args.repeat, args.seed))
    # The first request of an arm writes its tools to the cache, which costs Claude 40 times what reading them does: more
    # than any difference between two arms of a small suite. So each arm has an unscored turn first.
    warmers = []
    for row in rows:
        if not any((w["provider"], w["arm"]) == (row["provider"], row["arm"]) for w in warmers):
            warmers.append(dict(row, warm=True))
    print(f"{len(rows)} scheduled turns and {len(warmers)} to warm the cache, {args.seconds}s each", flush=True)
    if not args.live:
        return
    binaries = {p for directory in builds.values() for p in binaries_for(directory)}
    hashes = {str(p): digest(p) for p in binaries}
    output.mkdir(mode=0o700, parents=True)
    save(output / "plan.json", dict(rows=rows, inputs=identities, binaries=hashes,
                                    builds={k: str(v) for k, v in builds.items()},
                                    seconds=args.seconds, seed=args.seed, mode=args.mode))
    for index, row in [*((f"warm-{i}", w) for i, w in enumerate(warmers)), *enumerate(rows)]:
        case = root / row["task"]
        identity = identities[row["task"]]
        folder = output / str(index)
        if (any(digest(p) != hashes[str(p)] for p in binaries)
                or digest(case / "prompt.txt") != identity["prompt"]
                or digest(case / "grade.py") != identity["grader"]):
            raise ValueError("benchmark inputs changed")
        try:
            turn(folder, row, case, builds[row["arm"]], args.seconds, identity, args.mode, row.get("warm", False))
        except (OSError, ValueError, subprocess.SubprocessError, KeyError) as exc:
            row["error"] = str(exc)
        save(output / f"{index}.json", row)
        said = "warmed" if row.get("warm") and row.get("done") else row.get("verified", "incomplete")
        print(index, row["provider"], row["arm"], said, flush=True)
        if row.get("driver_timeout"):
            print("Driver hung. Stopping schedule. Check for surviving provider processes.", file=sys.stderr)
            break
    report = summarize(rows)
    if args.choice_build:
        for phase in ("first", "repeat"):
            subset = [r for r in rows if r["phase"] == phase]
            save(output / f"{phase}.json", summarize(subset))
    save(output / "summary.json", report)
    print(json.dumps(report, indent=2))
    return int(any(r["planned"] != r["graded"] for r in report.values()))


if __name__ == "__main__":
    os.umask(0o077)
    sys.exit(main())
