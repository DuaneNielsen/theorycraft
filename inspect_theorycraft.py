#!/usr/bin/env python3
"""Inspect AI -> Theorycraft ledger bridge.

Maps UK AISI Inspect AI `.eval` logs (or in-memory `EvalLog` objects) into
Theorycraft runs via `emcp_ledger_client.LedgerClient`, preserving:
- `inspect-` run ID prefix
- `tags.instrument = inspect-<version>+tm:<hash8>` for clean cell separation
- `evidence_path` pointing to the immutable `.eval` archive
- per-sample `outcomes[]` (`item_id`, `status`, `numeric_value`, `duration_ms`, `error`)
- in-place `rescore_run` support for re-scored `.eval` logs

`inspect_ai` is imported lazily so callers and unit tests can import this module
without requiring `inspect-ai` to be installed in environments that only use
in-memory log objects.
"""
from __future__ import annotations

import argparse
import hashlib
import os
import re
from datetime import datetime
from pathlib import Path
from typing import Any

from emcp_ledger_client import LedgerClient, code_ref as build_code_ref

try:
    from inspect_ai.hooks import Hooks as _InspectHooks
except ImportError:  # pragma: no cover - optional runtime dependency
    class _InspectHooks:  # type: ignore[no-redef]
        pass


_SAFE_ID_RE = re.compile(r"[^A-Za-z0-9._-]+")


def _slug(text: str, max_len: int = 48) -> str:
    cleaned = _SAFE_ID_RE.sub("-", text.strip()).strip("-")
    return cleaned[:max_len] or "run"


def _inspect_version() -> str:
    try:
        import inspect_ai

        return str(getattr(inspect_ai, "__version__", "unknown"))
    except ImportError:
        return "unknown"


def compute_instrument_tag(
    *,
    inspect_version: str | None = None,
    task_module_path: str | Path | None = None,
    extra: str | None = None,
) -> str:
    """Build a deterministic `tags.instrument` value: `inspect-<ver>+tm:<hash8>`."""
    ver = inspect_version or _inspect_version()
    if task_module_path is not None:
        p = Path(task_module_path)
        digest = (
            hashlib.sha256(p.read_bytes()).hexdigest()[:8]
            if p.is_file()
            else hashlib.sha256(str(p).encode("utf-8")).hexdigest()[:8]
        )
        tag = f"inspect-{ver}+tm:{digest}"
    else:
        tag = f"inspect-{ver}"
    if extra:
        tag = f"{tag}+{extra}"
    return tag


def _pick_score(sample: Any, scorer_name: str | None = None) -> tuple[str | None, Any]:
    """Select the target Score object from an EvalSample."""
    scores = getattr(sample, "scores", None) or {}
    if not scores:
        return None, None
    if scorer_name is not None:
        if scorer_name not in scores:
            raise KeyError(
                f"Sample {getattr(sample, 'id', None)!r} has no scorer {scorer_name!r}; available: {sorted(scores)}"
            )
        return scorer_name, scores[scorer_name]
    first_key = next(iter(scores))
    return first_key, scores[first_key]


def _score_to_outcome(
    sample: Any, *, scorer_name: str | None = None, multi_epoch: bool = False
) -> dict[str, Any]:
    """Convert one Inspect EvalSample to a Theorycraft outcome dict."""
    base_id = str(sample.id)
    item_id = f"{base_id}#e{sample.epoch}" if multi_epoch else base_id

    working = getattr(sample, "working_time", None)
    total = getattr(sample, "total_time", None)
    duration_ms = int(round(float(working if working is not None else (total or 0.0)) * 1000.0))

    err_obj = getattr(sample, "error", None)
    if err_obj is not None:
        msg = getattr(err_obj, "message", None) or getattr(err_obj, "traceback", None) or str(err_obj)
        return {
            "item_id": item_id,
            "status": "error",
            "duration_ms": duration_ms,
            "error": str(msg)[:500],
        }

    _, score = _pick_score(sample, scorer_name=scorer_name)
    if score is None:
        return {
            "item_id": item_id,
            "status": "error",
            "duration_ms": duration_ms,
            "error": "no score recorded on sample",
        }

    val = score.value
    meta = score.metadata if isinstance(getattr(score, "metadata", None), dict) else {}

    numeric_value: float | None = None
    passed: bool

    if isinstance(val, bool):
        passed = val
        numeric_value = 1.0 if val else 0.0
    elif isinstance(val, (int, float)):
        numeric_value = float(val)
        if "passed" in meta and isinstance(meta["passed"], bool):
            passed = meta["passed"]
        else:
            passed = numeric_value > 0.0
    elif isinstance(val, str):
        upper = val.strip().upper()
        if upper in ("C", "CORRECT", "PASS", "PASSED", "TRUE", "1"):
            passed = True
            numeric_value = 1.0
        elif upper in ("I", "INCORRECT", "FAIL", "FAILED", "FALSE", "0"):
            passed = False
            numeric_value = 0.0
        else:
            try:
                numeric_value = float(val)
                passed = numeric_value > 0.0
            except ValueError:
                passed = False
    elif isinstance(val, dict):
        for key in ("task_score", "score", "accuracy", "f1", "iou"):
            if key in val and isinstance(val[key], (int, float)):
                numeric_value = float(val[key])
                break
        if numeric_value is None:
            for v in val.values():
                if isinstance(v, (int, float)):
                    numeric_value = float(v)
                    break
        if "passed" in meta and isinstance(meta["passed"], bool):
            passed = meta["passed"]
        else:
            passed = (numeric_value or 0.0) > 0.0
    else:
        passed = False

    outcome: dict[str, Any] = {
        "item_id": item_id,
        "status": "passed" if passed else "failed",
        "duration_ms": duration_ms,
    }
    if numeric_value is not None:
        outcome["numeric_value"] = numeric_value
    err_text = meta.get("error") or (None if passed else (getattr(score, "explanation", None) or None))
    if err_text and not passed:
        outcome["error"] = str(err_text)[:500]
    return outcome


def _sum_tokens(log: Any) -> int:
    """Sum total tokens across all models recorded in log.stats.model_usage."""
    stats = getattr(log, "stats", None)
    usage_map = getattr(stats, "model_usage", None) or {}
    total = 0
    for usage in usage_map.values():
        t = getattr(usage, "total_tokens", None)
        if isinstance(t, int):
            total += t
        else:
            inp = getattr(usage, "input_tokens", 0) or 0
            out = getattr(usage, "output_tokens", 0) or 0
            total += int(inp) + int(out)
    return total


def _elapsed_seconds(log: Any) -> float:
    """Compute run elapsed time in seconds from sample working_time or stats timestamps."""
    samples = getattr(log, "samples", None) or []
    sample_sum = sum(
        float(getattr(s, "working_time", None) or getattr(s, "total_time", None) or 0.0)
        for s in samples
    )
    if sample_sum > 0.0:
        return round(sample_sum, 3)
    stats = getattr(log, "stats", None)
    started = getattr(stats, "started_at", None)
    completed = getattr(stats, "completed_at", None)
    if started and completed:
        try:
            dt = datetime.fromisoformat(completed) - datetime.fromisoformat(started)
            return round(max(0.0, dt.total_seconds()), 3)
        except Exception:
            pass
    return 0.0


def eval_log_to_run_payload(
    log: Any,
    *,
    benchmark_id: str,
    arm: str,
    model: str | None = None,
    theory_id: str | None = None,
    wave: str = "",
    paired_control_run_id: str | None = None,
    question: str | None = None,
    benchmark_rev: str | None = None,
    run_id: str | None = None,
    scorer_name: str | None = None,
    instrument: str | None = None,
    task_module_path: str | Path | None = None,
    extra_tags: dict[str, Any] | None = None,
    evidence_path: str | None = None,
    code_ref: dict[str, Any] | None = None,
    overwrite: bool = False,
) -> dict[str, Any]:
    """Convert an Inspect EvalLog into kwargs for `LedgerClient.record_run(...)`."""
    samples = getattr(log, "samples", None) or []
    epochs = {getattr(s, "epoch", 1) for s in samples}
    multi_epoch = len(epochs) > 1

    outcomes = [_score_to_outcome(s, scorer_name=scorer_name, multi_epoch=multi_epoch) for s in samples]

    eval_spec = getattr(log, "eval", None)
    resolved_model = model or (getattr(eval_spec, "model", None) if eval_spec else None) or "unknown"
    eval_id = (getattr(eval_spec, "eval_id", None) if eval_spec else None) or "eval"
    resolved_run_id = run_id or f"inspect-{_slug(benchmark_id, 24)}-{_slug(arm, 16)}-{_slug(eval_id, 16)}"
    if not resolved_run_id.startswith("inspect-"):
        resolved_run_id = f"inspect-{resolved_run_id}"

    packages = getattr(eval_spec, "packages", None) if eval_spec else None
    inspect_ver = (packages.get("inspect_ai") if isinstance(packages, dict) else None) or _inspect_version()

    resolved_instrument = instrument or compute_instrument_tag(
        inspect_version=inspect_ver,
        task_module_path=task_module_path,
    )

    tags: dict[str, Any] = {
        "instrument": resolved_instrument,
        "inspect_version": inspect_ver,
        "inspect_eval_id": eval_id,
        "inspect_task": (getattr(eval_spec, "task", None) if eval_spec else None) or "",
    }
    if extra_tags:
        tags.update(extra_tags)

    status_map = {
        "success": "ok",
        "cancelled": "failed",
        "error": "failed",
        "started": "running",
    }
    ledger_status = status_map.get(str(getattr(log, "status", "")), "failed")
    resolved_evidence = evidence_path or getattr(log, "location", None) or None

    return {
        "run_id": resolved_run_id,
        "benchmark_id": benchmark_id,
        "arm": arm,
        "theory_id": theory_id,
        "model": resolved_model,
        "wave": wave,
        "paired_control_run_id": paired_control_run_id,
        "question": question,
        "benchmark_rev": benchmark_rev,
        "tags": tags,
        "evidence_path": resolved_evidence,
        "code_ref": code_ref,
        "overwrite": overwrite,
        "status": ledger_status,
        "outcomes": outcomes,
        "tokens": _sum_tokens(log),
        "agent_time_s": _elapsed_seconds(log),
    }


def _load_log(log_or_path: Any) -> tuple[Any, str | None]:
    if not isinstance(log_or_path, (str, Path)):
        return log_or_path, getattr(log_or_path, "location", None)
    from inspect_ai.log import read_eval_log

    path = str(Path(log_or_path).resolve())
    return read_eval_log(path), path


def export_eval_log(
    log_or_path: Any,
    client: LedgerClient,
    *,
    benchmark_id: str,
    arm: str,
    model: str | None = None,
    theory_id: str | None = None,
    wave: str = "",
    paired_control_run_id: str | None = None,
    question: str | None = None,
    benchmark_rev: str | None = None,
    run_id: str | None = None,
    scorer_name: str | None = None,
    instrument: str | None = None,
    task_module_path: str | Path | None = None,
    extra_tags: dict[str, Any] | None = None,
    evidence_path: str | None = None,
    code_ref: dict[str, Any] | None = None,
    overwrite: bool = False,
) -> dict[str, Any]:
    """Read an Inspect `.eval` log and submit it to Theorycraft via `LedgerClient.record_run`."""
    log, loc = _load_log(log_or_path)
    payload = eval_log_to_run_payload(
        log,
        benchmark_id=benchmark_id,
        arm=arm,
        model=model,
        theory_id=theory_id,
        wave=wave,
        paired_control_run_id=paired_control_run_id,
        question=question,
        benchmark_rev=benchmark_rev,
        run_id=run_id,
        scorer_name=scorer_name,
        instrument=instrument,
        task_module_path=task_module_path,
        extra_tags=extra_tags,
        evidence_path=evidence_path or loc,
        code_ref=code_ref,
        overwrite=overwrite,
    )
    resp = client.record_run(**payload)
    return {"payload": payload, "response": resp}


def rescore_eval_log(
    log_or_path: Any,
    client: LedgerClient,
    *,
    run_id: str,
    scorer_revision: str,
    reason: str,
    scorer_name: str | None = None,
    restore_valid: bool = False,
    align_benchmark_rev: bool = False,
) -> dict[str, Any]:
    """Read a re-scored Inspect `.eval` log and submit an in-place rescore to Theorycraft."""
    log, _ = _load_log(log_or_path)
    samples = getattr(log, "samples", None) or []
    multi_epoch = len({getattr(s, "epoch", 1) for s in samples}) > 1
    outcomes = [_score_to_outcome(s, scorer_name=scorer_name, multi_epoch=multi_epoch) for s in samples]
    resp = client.rescore_run(
        run_id,
        outcomes,
        scorer_revision=scorer_revision,
        reason=reason,
        restore_valid=restore_valid,
        align_benchmark_rev=align_benchmark_rev,
    )
    return {"run_id": run_id, "outcomes": outcomes, "response": resp}


class TheorycraftLedgerHook(_InspectHooks):
    """Optional Inspect AI hook that exports completed tasks to Theorycraft.

    Only active when `client` is passed (or `THEORYCRAFT_AUTO_EXPORT=1` + `EMCP_LEDGER_URL`
    are set) AND the task metadata contains a `theorycraft` dict with `benchmark_id` and `arm`.
    """

    def __init__(self, client: LedgerClient | None = None) -> None:
        self._client = client
        self.exported: list[dict[str, Any]] = []

    def enabled(self) -> bool:
        return self._client is not None or (
            os.environ.get("THEORYCRAFT_AUTO_EXPORT") == "1"
            and bool(os.environ.get("EMCP_LEDGER_URL"))
        )

    async def on_task_end(self, data: Any) -> None:
        if not self.enabled():
            return
        log = data.log
        eval_spec = getattr(log, "eval", None)
        tc_meta = (getattr(eval_spec, "metadata", None) or {}).get("theorycraft") if eval_spec else None
        if not isinstance(tc_meta, dict) or not tc_meta.get("benchmark_id") or not tc_meta.get("arm"):
            return
        client = self._client or LedgerClient(fail_open=False)
        result = export_eval_log(
            log,
            client,
            benchmark_id=tc_meta["benchmark_id"],
            arm=tc_meta["arm"],
            model=tc_meta.get("model"),
            theory_id=tc_meta.get("theory_id"),
            wave=tc_meta.get("wave", ""),
            paired_control_run_id=tc_meta.get("paired_control_run_id"),
            question=tc_meta.get("question"),
            benchmark_rev=tc_meta.get("benchmark_rev"),
            run_id=tc_meta.get("run_id"),
            scorer_name=tc_meta.get("scorer_name"),
            instrument=tc_meta.get("instrument"),
            task_module_path=tc_meta.get("task_module_path"),
            extra_tags=tc_meta.get("extra_tags"),
            evidence_path=tc_meta.get("evidence_path") or getattr(log, "location", None),
            code_ref=tc_meta.get("code_ref"),
        )
        self.exported.append(result)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="inspect_theorycraft",
        description="Export Inspect AI .eval logs to Theorycraft.",
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_exp = sub.add_parser("export", help="Export a .eval log as a new Theorycraft run.")
    p_exp.add_argument("eval_log", help="Path to Inspect .eval file")
    p_exp.add_argument("--ledger-url", default=os.environ.get("EMCP_LEDGER_URL", "http://127.0.0.1:4190"))
    p_exp.add_argument("--benchmark-id", required=True)
    p_exp.add_argument("--arm", required=True)
    p_exp.add_argument("--theory-id", default=None)
    p_exp.add_argument("--model", default=None)
    p_exp.add_argument("--wave", default="")
    p_exp.add_argument("--paired-control-run-id", default=None)
    p_exp.add_argument("--question", default=None)
    p_exp.add_argument("--benchmark-rev", default=None)
    p_exp.add_argument("--run-id", default=None)
    p_exp.add_argument("--scorer-name", default=None)
    p_exp.add_argument("--instrument", default=None)
    p_exp.add_argument("--task-module", default=None)
    p_exp.add_argument("--code-repo", default=None)
    p_exp.add_argument("--code-commit", default=None)
    p_exp.add_argument("--code-path", default=None)

    p_res = sub.add_parser("rescore", help="Submit an in-place rescore from a re-scored .eval log.")
    p_res.add_argument("eval_log", help="Path to re-scored Inspect .eval file")
    p_res.add_argument("--ledger-url", default=os.environ.get("EMCP_LEDGER_URL", "http://127.0.0.1:4190"))
    p_res.add_argument("--run-id", required=True)
    p_res.add_argument("--scorer-revision", required=True)
    p_res.add_argument("--reason", required=True)
    p_res.add_argument("--scorer-name", default=None)
    p_res.add_argument("--restore-valid", action="store_true")
    p_res.add_argument("--align-benchmark-rev", action="store_true")

    args = parser.parse_args(argv)
    client = LedgerClient(base_url=args.ledger_url, fail_open=False)

    if args.cmd == "export":
        cref = (
            build_code_ref(args.code_repo, args.code_commit, path=args.code_path)
            if args.code_repo and args.code_commit
            else None
        )
        out = export_eval_log(
            args.eval_log,
            client,
            benchmark_id=args.benchmark_id,
            arm=args.arm,
            theory_id=args.theory_id,
            model=args.model,
            wave=args.wave,
            paired_control_run_id=args.paired_control_run_id,
            question=args.question,
            benchmark_rev=args.benchmark_rev,
            run_id=args.run_id,
            scorer_name=args.scorer_name,
            instrument=args.instrument,
            task_module_path=args.task_module,
            code_ref=cref,
        )
        print(f"Exported {out['payload']['run_id']} ({len(out['payload']['outcomes'])} outcomes) -> {args.ledger_url}")
        return 0

    out = rescore_eval_log(
        args.eval_log,
        client,
        run_id=args.run_id,
        scorer_revision=args.scorer_revision,
        reason=args.reason,
        scorer_name=args.scorer_name,
        restore_valid=args.restore_valid,
        align_benchmark_rev=args.align_benchmark_rev,
    )
    print(f"Rescored {out['run_id']} ({len(out['outcomes'])} outcomes, rev={args.scorer_revision}) -> {args.ledger_url}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
