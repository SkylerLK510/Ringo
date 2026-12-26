"""Read a private bench_live_tools run. No model calls, task names or file contents."""
import argparse
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from harness import WEIGHT_KEYS, WEIGHT_UNITS, weigh  # noqa: E402

# Claude's own file, search and shell tools, as cli/src/parse/claude.rs names them.
CLAUDE_TOOLS = ("Read", "Edit", "Write", "MultiEdit", "NotebookEdit", "NotebookRead", "Grep", "Glob", "Bash")


def number(value):
    """Whether a row reports a usable count: not missing, a flag, NaN, infinite or past what a float holds."""
    return isinstance(value, (float, int)) and not isinstance(value, bool) and abs(value) <= sys.float_info.max


def offer(arm):
    """The tools an arm offers. A two-build run compares its builds in choice mode."""
    return "choice" if arm in ("reference", "candidate") else arm


def observed_tools(state):
    """Positive evidence only. Count attempted tool families once per main turn."""
    seen = set()
    for path in state.glob("shell/*/jobs/1/events.jsonl"):
        with path.open(encoding="utf-8", errors="replace") as lines:
            for line in lines:
                try:
                    event = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(event, dict):
                    continue
                params = event.get("params")
                item = params.get("item") if isinstance(params, dict) else None
                if event.get("method") == "item/started" and isinstance(item, dict):
                    if item.get("type") in ("commandExecution", "fileChange"):
                        seen.add("native")
                    if (item.get("type"), item.get("server"), item.get("tool")) == ("mcpToolCall", "ringo_work", "do"):
                        seen.add("do")
                message = event.get("message")
                # Claude marks what a subagent does with the call that started it. Only the main turn counts here.
                if (event.get("type") == "assistant" and event.get("parent_tool_use_id") is None
                        and isinstance(message, dict)):
                    content = message.get("content")
                    for block in content if isinstance(content, list) else ():
                        if isinstance(block, dict) and block.get("type") == "tool_use":
                            if block.get("name") == "mcp__ringo_work__do":
                                seen.add("do")
                            elif block.get("name") in CLAUDE_TOOLS:
                                seen.add("native")
    return seen


def cost(row):
    """(unit, amount) of a turn and its helpers at plan prices, or None when a model has no known price, a count is
    missing, the turns were paid for in two units, or Claude's tokens came from a model the turns do not name."""
    total, unit = 0, None
    parts = row.get("usage") or [row]
    named = {part.get("model") for part in parts if part.get("provider") == "claude"}
    if "usage_models" in row and set(row["usage_models"]) != named:
        return None
    for part in parts:
        this, units, _ = weigh(f"cli:{part.get('provider')}", part.get("model"), part)
        if units is None or unit not in (None, this) or not any(part[k] for k in WEIGHT_KEYS):
            return None
        total, unit = total + units, this
    return unit, total / WEIGHT_UNITS[unit]


def load_run(folder):
    plan = json.loads((folder / "plan.json").read_text(encoding="utf-8"))
    rows = {}
    for index, expected in enumerate(plan["rows"]):
        key = tuple(expected[k] for k in ("provider", "model_id", "task", "repeat", "arm"))
        if key in rows:
            raise ValueError(f"duplicate scheduled turn at {index}")
        path = folder / f"{index}.json"
        try:
            row = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else None
        except (json.JSONDecodeError, UnicodeError):
            row = None
        if not isinstance(row, dict) or not expected.keys() <= row.keys():
            # A kill during save can leave a partial record. Never score it.
            row = dict(expected)
        if any(row[k] != v for k, v in expected.items()):
            raise ValueError(f"turn {index} differs from the plan")
        # Errors name the turn's number. The name of a task is private.
        task = plan["inputs"].get(expected["task"])
        if not isinstance(task, dict) or task.get("access") not in ("read", "write"):
            raise ValueError(f"the plan has no access for turn {index}")
        row["access"] = task["access"]
        row["observed"] = observed_tools(folder / str(index) / "state")
        # Claude's subagents share the conversation's server, so its usage count does not say who called.
        if row["provider"] != "claude" and number(row.get("do_calls")) and row["do_calls"] > 0:
            row["observed"].add("do")
        priced = cost(row)
        if priced:
            row["cost_unit"], row["cost"] = priced
        rows[key] = row
    return rows


def metrics(rows):
    passed = sum(r["verified"] for r in rows)
    out = dict(passed=passed, observed_do_turns=sum("do" in r["observed"] for r in rows),
               observed_native_turns=sum("native" in r["observed"] for r in rows),
               mixed_turns=sum(len(r["observed"]) == 2 for r in rows))
    denied = [r.get("denied") for r in rows]
    if denied and all(number(v) for v in denied):
        out["denied_turns"] = sum(v > 0 for v in denied)
    for name in ("cost", "tokens", "seconds", "calls"):
        values = [r.get(name) for r in rows]
        if values and all(number(v) and v > 0 for v in values):
            total = sum(values)
            if not number(total):
                continue
            out[name] = round(total, 3)
            if passed:
                out[name + "_per_pass"] = round(total / passed, 3)
    return out


def compare(rows, reference, candidate):
    if reference == candidate:
        raise ValueError("choose different arms")
    groups = {}
    for key, row in rows.items():
        if key[-1] not in (reference, candidate):
            continue
        group = (row["provider"], row["model_id"], row["access"])
        groups.setdefault(group, set()).add(key[:-1])
    if not groups or not {reference, candidate} <= {k[-1] for k in rows}:
        raise ValueError("requested arms not in plan")
    report = []
    for (provider, model, access), keys in sorted(groups.items()):
        pairs = [(rows.get((*k, reference)), rows.get((*k, candidate))) for k in sorted(keys)]
        valid = [(a, b) for a, b in pairs if all(
            r and r.get("model") == model and r.get("offered", offer(r["arm"])) == offer(r["arm"])
            and isinstance(r.get("verified"), bool) and r.get("done") and not r.get("timeout") and not r.get("error") for r in (a, b))]
        units = {r.get("cost_unit") for pair in valid for r in pair}
        report.append(dict(provider=provider, model=model, access=access, planned=len(keys),
                           cost_unit=units.pop() if len(units) == 1 else None,
                           paired=len(valid), incomplete=len(keys) - len(valid),
                           timeouts={arm: sum(bool(pair[i] and pair[i].get("timeout")) for pair in pairs)
                                     for i, arm in enumerate((reference, candidate))},
                           offer_unconfirmed=sum(any("offered" not in r for r in pair) for pair in valid),
                           wins=sum(b["verified"] and not a["verified"] for a, b in valid),
                           losses=sum(a["verified"] and not b["verified"] for a, b in valid),
                           arms={arm: metrics([pair[i] for pair in valid])
                                 for i, arm in enumerate((reference, candidate))}))
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("reference")
    parser.add_argument("candidate")
    args = parser.parse_args()
    report = compare(load_run(args.folder), args.reference, args.candidate)
    print(json.dumps(report, indent=2))
    return int(any(group["incomplete"] for group in report))


if __name__ == "__main__":
    raise SystemExit(main())
