"""Read a private bench_live_tools run. No model calls, task names or file contents."""
import argparse
import json
from pathlib import Path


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
                if event.get("type") == "assistant" and isinstance(message, dict):
                    content = message.get("content")
                    for block in content if isinstance(content, list) else ():
                        if isinstance(block, dict) and block.get("type") == "tool_use":
                            if block.get("name") == "mcp__ringo_work__do":
                                seen.add("do")
                            elif block.get("name") in ("Read", "Edit", "Write", "Grep", "Glob", "Bash"):
                                seen.add("native")
    return seen


def load_run(folder):
    plan = json.loads((folder / "plan.json").read_text())
    rows = {}
    for index, expected in enumerate(plan["rows"]):
        key = tuple(expected[k] for k in ("provider", "model_id", "task", "repeat", "arm"))
        if key in rows:
            raise ValueError(f"duplicate scheduled turn at {index}")
        path = folder / f"{index}.json"
        try:
            row = json.loads(path.read_text()) if path.is_file() else dict(expected)
        except (json.JSONDecodeError, UnicodeError):
            # A kill during save can leave a partial record. Never score it.
            row = dict(expected)
        if any(row.get(k) != v for k, v in expected.items()):
            raise ValueError(f"turn {index} differs from the plan")
        row["access"] = plan["inputs"][expected["task"]]["access"]
        row["observed"] = observed_tools(folder / str(index) / "state")
        if row.get("do_calls", 0) > 0:
            row["observed"].add("do")
        rows[key] = row
    return rows


def metrics(rows):
    passed = sum(r["verified"] for r in rows)
    out = dict(passed=passed, denied_turns=sum(r["denied"] > 0 for r in rows),
               observed_do_turns=sum("do" in r["observed"] for r in rows),
               observed_native_turns=sum("native" in r["observed"] for r in rows),
               mixed_turns=sum(len(r["observed"]) == 2 for r in rows))
    for name in ("tokens", "seconds", "calls"):
        values = [r.get(name) for r in rows]
        if values and all(isinstance(v, (float, int)) and v > 0 for v in values):
            total = sum(values)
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
            r and r.get("model") == model and r.get("offered", r["arm"]) == r["arm"] and isinstance(r.get("verified"), bool)
            and r.get("done") and not r.get("timeout") and not r.get("error") for r in (a, b))]
        report.append(dict(provider=provider, model=model, access=access, planned=len(keys),
                           paired=len(valid), incomplete=len(keys) - len(valid),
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
