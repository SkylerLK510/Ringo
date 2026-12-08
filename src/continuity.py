"""Offline contract check for Ringo's context-continuity work: runs the real focused tests, reports per contract.

No model, provider, network or Ringo call is made, and nothing is installed. Cargo runs with --offline and
--locked: populate its dependency cache beforehand; a missing dependency is a failed check. Each contract names existing Python
unittest ids and Rust test names, and passes only when every one of its commands exits 0 and every named Rust test
is reported as run and passed. A filter that matches nothing is a failure, not a pass. Exit status: 0 when every
contract passes, 1 when any fails, 2 for a usage error such as a report destination inside the repository.

The JSON report goes to stdout and, with --report PATH, to that file too. PATH must be outside this checkout, so
no results land in the repository. Run it with the shell's child-guard variables unset, as the tests need:

    env -u RINGO_CHILD -u RINGO_PIPELINE_CHILD python3 continuity.py [--only NAME ...] [--report /outside/x.json]
"""
import argparse
import json
import os
import re
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# Each check: ("python", [unittest ids]) or ("rust", cargo target selector, [test names]).
CONTRACTS = {
    "compaction-resume-restart-failure": [
        ("rust", ["--test", "engine"], [
            "a_native_compaction_makes_the_next_turn_resend_the_full_assignment_on_the_same_thread",
            "a_pending_refresh_survives_a_restart_even_when_a_stale_cursor_is_back_at_the_same_revision",
            "a_refresh_stays_owed_to_every_task_on_the_thread_until_all_its_cursors_are_gone",
            "a_compaction_before_delivery_is_never_acknowledged_and_a_subagents_compaction_changes_nothing",
            "a_restarted_shell_cannot_acknowledge_from_a_provider_total_it_never_observed",
            "a_compacted_conversation_goes_on_instead_of_starting_fresh",
            "a_manual_claude_compaction_without_init_or_assignment_still_refreshes_its_thread",
        ]),
        ("rust", ["--lib"], [
            "a_native_compaction_makes_the_next_assignment_on_the_same_thread_a_full_refresh",
            "codex_compactions_reset_context_without_resetting_consumption",
            "a_carried_record_has_no_anchor_and_a_resume_drops_the_ones_an_earlier_version_carried",
            "restarts_in_a_row_never_stack_anchors_even_with_a_failed_turn_each_time",
            "a_failed_turn_in_the_middle_is_not_named_by_the_anchor",
            "a_restart_with_no_new_turns_hands_on_the_carried_text_unchanged_and_writes_no_file",
            "a_failed_turn_tells_the_reply_it_saved_and_a_turn_with_none_reads_as_before",
            "an_older_failed_or_stopped_turn_keeps_its_last_three_steps",
            "a_restart_excerpt_pins_the_whole_opening_message_and_resumes_at_a_turn",
            "a_cut_record_resumes_at_a_turn_header_a_separator_or_a_pointer",
            "a_cut_restart_excerpt_keeps_recent_reply_text_before_the_archive_pointer",
            "adaptive_handoff_shortens_a_large_record_and_keeps_recovery_evidence",
        ]),
        ("rust", ["--bin", "ringo"], ["a_queued_compaction_checks_its_conversation_again"]),
        ("rust", ["--test", "gate_scenarios"], [
            "claude_compact_is_an_exact_control_command_even_with_an_instruction_policy",
        ]),
    ],
    "owner-correction-and-clear": [
        ("rust", ["--lib"], [
            "an_owner_constraint_is_replaced_in_place_in_one_revision_or_not_at_all",
            "an_owner_rejection_and_retraction_are_recorded_as_rejected_never_as_accepted",
            "simultaneous_stale_updates_cannot_lose_either_constraint_or_decision",
            "an_owner_correction_by_constraint_replace_is_a_delta_and_a_fresh_thread_gets_only_the_new_one",
            "rejected_and_retracted_decisions_are_negative_evidence_with_occurrence_aware_deltas",
        ]),
    ],
    "required-overflow-unicode-assembly-bounds": [
        ("rust", ["--lib"], [
            "required_overflow_fails_before_an_assignment_is_persisted_and_never_cuts_unicode",
            "staged_assignments_publish_nothing_until_admitted_and_use_a_versioned_renderer",
            "invalidation_propagates_a_non_directory_cursor_component_instead_of_skipping_it",
            "large_optional_job_history_stays_bounded_with_evidence_omissions_and_whole_required_state",
            "the_anchor_and_the_record_share_one_bound_and_the_anchor_points_at_the_assignment_instead_of_copying_it",
            "unicode_diffs_and_repeated_restarts_share_the_record_budget",
            "an_asked_turn_is_told_as_the_agents_question_not_the_owners_words",
            "what_is_still_at_work_tells_the_first_request_and_the_latest_steered_line",
            "an_agents_private_files_and_ringos_state_are_not_files_read",
            "home_folder_hides_private_reads_and_write_worktree_keeps_project_reads",
        ]),
        ("rust", ["--test", "engine"], [
            "every_turn_reports_its_assembly_and_an_opt_in_ceiling_refuses_before_any_model_call",
            "a_task_update_that_cannot_start_stays_pending_and_required_overflow_makes_no_provider_request",
        ]),
        ("python", ["tests.test_prompt_bounding.ContextOverflowTest", "tests.test_prompt_bounding.MaterialBoundTest"]),
    ],
    "scoped-recovery": [
        ("rust", ["--lib"], [
            "an_evidence_read_named_to_an_assignment_is_limited_to_its_chain",
            "a_present_but_malformed_scope_parameter_is_refused_not_widened_or_ignored",
            "a_cursor_bound_to_other_content_or_scoped_elsewhere_is_stale",
            "regex_pages_equal_the_whole_search_with_context_before_the_offset_and_no_zero_length_hits",
            "a_search_of_huge_repeated_matches_pages_by_cursor_within_the_response_bound",
        ]),
        ("rust", ["--test", "engine"], [
            "a_read_only_batch_serves_the_same_evidence_across_agents_and_a_restart_without_a_model_call",
        ]),
    ],
    "structure-and-batch-parity": [
        ("python", ["tests.test_context.StructuredTest", "tests.test_prompt_bounding.ReviewBatchTest"]),
        ("rust", ["--test", "gate_context"], [
            "structured_helpers_match_python",
            "structured_material_is_identical_and_defaults_are_untouched",
        ]),
        ("rust", ["--test", "gate_workflow"], [
            "name_relations_match_python",
            "review_batches_match_python",
        ]),
    ],
}

MAX_TAIL = 4000  # characters of a failing command's output kept in the report


def command(check):
    """The argv for one check and the Rust test names it must see pass (none for Python)."""
    if check[0] == "python":
        return [sys.executable, "-m", "unittest", "-v", *check[1]], []
    _, target, names = check
    return (["cargo", "test", "--manifest-path", os.path.join("cli", "Cargo.toml"), "--locked", "--offline", "--all-features",
             *target, "--", *names], list(names))


def run_subprocess(argv, cwd, timeout):
    """Runs argv; returns (exit code, combined output). A timeout or a missing program is a failing exit."""
    try:
        done = subprocess.run(argv, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout,
                              text=True, errors="replace", check=False)
        return done.returncode, done.stdout
    except subprocess.TimeoutExpired as e:
        out = e.stdout if isinstance(e.stdout, str) else (e.stdout or b"").decode("utf-8", "replace")
        return 124, out + f"\n[continuity] timed out after {timeout}s"
    except OSError as e:
        return 127, f"[continuity] could not start {argv[0]}: {e}"


def passed_rust(output, names):
    """The names among `names` that libtest reported as run and passed (`test path::name ... ok`)."""
    seen = set()
    for line in output.splitlines():
        m = re.match(r"^test (?:\S+::)?([A-Za-z0-9_]+) \.\.\. ok$", line.strip())
        if m and m.group(1) in names:
            seen.add(m.group(1))
    return seen


def ran_python(output):
    """How many tests unittest says it ran, or None when it never said."""
    m = re.findall(r"^Ran (\d+) tests? in ", output, re.M)
    return int(m[-1]) if m else None


def check_contract(name, checks, runner, timeout):
    results = []
    for check in checks:
        argv, names = command(check)
        started = time.monotonic()
        code, output = runner(argv, ROOT, timeout)
        result = {"kind": check[0], "argv": argv, "exit": code, "seconds": round(time.monotonic() - started, 1)}
        ok = code == 0
        if check[0] == "rust":
            missing = sorted(set(names) - passed_rust(output, set(names)))
            result["missing"] = missing
            ok = ok and not missing
        else:
            ran = ran_python(output)
            result["ran"] = ran
            ok = ok and bool(ran)
        result["status"] = "pass" if ok else "fail"
        if not ok:
            result["output_tail"] = output[-MAX_TAIL:]
        results.append(result)
    status = "pass" if results and all(r["status"] == "pass" for r in results) else "fail"
    return {"contract": name, "status": status, "checks": results}


def inside(path, root):
    """True when `path` (existing or not) resolves inside `root`, through symlinks of its existing parts."""
    real = os.path.realpath(os.path.abspath(path))
    base = os.path.realpath(root)
    return real == base or real.startswith(base.rstrip(os.sep) + os.sep)


def main(argv=None, runner=run_subprocess):
    p = argparse.ArgumentParser(description="Run Ringo's offline context-continuity contract checks.")
    p.add_argument("--only", action="append", choices=sorted(CONTRACTS), help="run only this contract (repeatable)")
    p.add_argument("--report", help="also write the JSON report here; must be outside the repository")
    p.add_argument("--timeout", type=int, default=1800, help="seconds allowed per command (default 1800)")
    p.add_argument("--list", action="store_true", help="print the contracts and their checks, run nothing")
    args = p.parse_args(argv)
    if args.report and inside(args.report, ROOT):
        print(f"continuity: refusing to write the report inside the repository ({ROOT}); choose a path outside it",
              file=sys.stderr)
        return 2
    if args.timeout <= 0:
        print("continuity: --timeout must be a positive number of seconds", file=sys.stderr)
        return 2
    names = args.only or list(CONTRACTS)
    if args.list:
        print(json.dumps({n: [command(c)[0] for c in CONTRACTS[n]] for n in names}, indent=2))
        return 0
    contracts = [check_contract(n, CONTRACTS[n], runner, args.timeout) for n in names]
    report = {"status": "pass" if all(c["status"] == "pass" for c in contracts) else "fail",
              "contracts": contracts}
    text = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    if args.report:
        try:
            parent = os.path.dirname(os.path.abspath(args.report))
            os.makedirs(parent, exist_ok=True)
            with open(args.report, "w", encoding="utf-8") as f:
                f.write(text)
        except OSError as e:
            sys.stdout.write(text)
            print(f"continuity: could not write the report: {e}", file=sys.stderr)
            return 1
    sys.stdout.write(text)
    return 0 if report["status"] == "pass" else 1


if __name__ == "__main__":
    sys.exit(main())
