"""Reusable Inspect AI literature-discovery benchmark task for the Q4 pilot.

Set `AUTORESEARCH_TASKS_PATH` (and optionally `AUTORESEARCH_SCORER_DIR` containing
`eval_submission.py`) to run against the full `autoresearch-bench-s42` slice;
otherwise falls back to a small built-in sample set and deterministic title/arXiv-ID
matching so the example runs self-contained anywhere.
"""
from __future__ import annotations

import json
import os
import re
import sys
from pathlib import Path
from typing import Any

from inspect_ai import Task, task
from inspect_ai.dataset import MemoryDataset, Sample
from inspect_ai.scorer import Score, Target, mean, scorer
from inspect_ai.solver import Generate, Solver, TaskState, solver

from .search_tools import LocalCorpusIndex, PaperRecord, ScholarlyIndex


_BUILTIN_SAMPLES: list[dict[str, Any]] = [
    {
        "task_id": "lit-sample-001",
        "category": "AI Safety & Trustworthy AI",
        "question": "Which framework builds bidirectional associations between hidden neurons for out-of-distribution detection?",
        "answer": ["LINe: Out-of-Distribution Detection by Leveraging Important Neurons"],
        "arxiv_id": ["2303.13995"],
    },
    {
        "task_id": "lit-sample-002",
        "category": "AI Safety & Trustworthy AI",
        "question": "Which paper derives a Lipschitz-type bound for certifiably robust federated learning against backdoor attacks?",
        "answer": ["CRFL: Certifiably Robust Federated Learning against Backdoor Attacks"],
        "arxiv_id": ["2106.08283"],
    },
    {
        "task_id": "lit-sample-003",
        "category": "Literature Search",
        "question": "Which LLM agent combines a crawler and selector for comprehensive academic paper search?",
        "answer": ["PaSa: An LLM Agent for Comprehensive Academic Paper Search"],
        "arxiv_id": ["2501.10120"],
    },
]


def _norm_title(s: str) -> str:
    return re.sub(r"[^a-z0-9]+", " ", (s or "").lower()).strip()


def _fallback_score_task(task_row: dict[str, Any], submission: dict[str, Any]) -> dict[str, Any]:
    gt_titles = {_norm_title(t) for t in (task_row.get("answer") or []) if t}
    gt_arxiv = {str(a).strip().lower() for a in (task_row.get("arxiv_id") or []) if a}
    preds = submission.get("papers") or []
    hits = 0
    for p in preds:
        pt = _norm_title(str(p.get("title") or ""))
        pa = str(p.get("arxiv_id") or "").strip().lower()
        if (pt and pt in gt_titles) or (pa and pa in gt_arxiv):
            hits += 1
    gt_count = max(1, len(gt_titles) or len(gt_arxiv))
    iou = hits / max(1, gt_count + len(preds) - hits)
    passed = hits >= 1 and iou >= 0.5
    return {
        "hit_count": hits,
        "gt_count": gt_count,
        "iou": iou,
        "task_score": 1.0 if passed else 0.0,
        "passed": passed,
        "error": None if passed else f"hits={hits}/{gt_count}_pred={len(preds)}_iou={iou:.3f}",
    }


def _score_row(task_row: dict[str, Any], submission: dict[str, Any]) -> dict[str, Any]:
    scorer_dir = os.environ.get("AUTORESEARCH_SCORER_DIR")
    if scorer_dir and scorer_dir not in sys.path:
        sys.path.insert(0, scorer_dir)
    try:
        import eval_submission  # type: ignore[import-not-found]

        return eval_submission.score_task(task_row, submission, verify_online=False)
    except ImportError:
        return _fallback_score_task(task_row, submission)


def load_autoresearch_samples(
    tasks_path: Path | str | None = None,
    *,
    limit: int | None = None,
) -> list[Sample]:
    resolved = Path(tasks_path) if tasks_path else (
        Path(os.environ["AUTORESEARCH_TASKS_PATH"]) if os.environ.get("AUTORESEARCH_TASKS_PATH") else None
    )
    rows: list[dict[str, Any]] = []
    if resolved and resolved.is_file():
        with resolved.open("r", encoding="utf-8") as f:
            for line in f:
                if line.strip():
                    rows.append(json.loads(line))
    else:
        rows = list(_BUILTIN_SAMPLES)

    if limit is not None:
        rows = rows[:limit]
    return [
        Sample(
            id=row["task_id"],
            input=row["question"],
            target=json.dumps({"answer": row.get("answer", []), "arxiv_id": row.get("arxiv_id", [])}),
            metadata={"task": row},
        )
        for row in rows
    ]


def parse_papers_json(text: str) -> list[dict[str, str]]:
    """Extract a `papers` list from model completion text (tolerant of markdown fences)."""
    raw = (text or "").strip()
    if raw.startswith("```"):
        lines = raw.splitlines()
        raw = "\n".join(line for line in lines if not line.strip().startswith("```")).strip()
    candidates = [raw]
    start = raw.rfind("{")
    end = raw.rfind("}")
    if 0 <= start < end:
        candidates.append(raw[start : end + 1])
    for cand in candidates:
        try:
            parsed = json.loads(cand)
        except json.JSONDecodeError:
            continue
        if isinstance(parsed, dict) and isinstance(parsed.get("papers"), list):
            return [p for p in parsed["papers"] if isinstance(p, dict)]
        if isinstance(parsed, list):
            return [p for p in parsed if isinstance(p, dict)]
    return []


def build_offline_corpus_for_samples(samples: list[Sample]) -> LocalCorpusIndex:
    """Build a deterministic offline scholarly corpus with ground-truth papers, survey hubs, and distractors."""
    records: list[PaperRecord] = []
    for idx, s in enumerate(samples):
        row = s.metadata["task"]
        titles = row.get("answer") or []
        arxivs = row.get("arxiv_id") or []
        q_text = row.get("question") or ""
        cat = row.get("category") or "AI"
        gt_ids: list[str] = []

        for j, title in enumerate(titles):
            aid = arxivs[j] if j < len(arxivs) else f"2401.{10000 + idx * 10 + j}"
            pid = f"gt-{s.id}-{j}"
            gt_ids.append(pid)
            records.append(
                PaperRecord(
                    paper_id=pid,
                    title=title,
                    arxiv_id=aid,
                    abstract=f"{title}. Specifically addresses: {q_text}",
                    year=2023,
                    tags=[cat, "primary-result"],
                )
            )

        seed_id = f"seed-{s.id}"
        records.append(
            PaperRecord(
                paper_id=seed_id,
                title=f"Survey of {cat}: Overview and Taxonomy ({s.id})",
                arxiv_id=f"2405.{20000 + idx}",
                abstract=f"A broad survey on {cat} covering methods related to {q_text[:180]}.",
                year=2024,
                references=gt_ids,
                tags=[cat, "survey"],
            )
        )
        for rec in records:
            if rec.paper_id in gt_ids:
                rec.citations.append(seed_id)

        for d in range(4):
            records.append(
                PaperRecord(
                    paper_id=f"dist-{s.id}-{d}",
                    title=f"Unrelated {cat} Baseline Study #{d + 1} for {s.id}",
                    arxiv_id=f"2201.{30000 + idx * 10 + d}",
                    abstract=(
                        f"Empirical benchmark in {cat} evaluating standard hyperparameter schedules "
                        f"and data augmentation variant {d + 1} without theoretical derivations."
                    ),
                    year=2022,
                    tags=[cat, "distractor"],
                )
            )

    return LocalCorpusIndex(records)


@scorer(metrics=[mean()])
def autoresearch_official_scorer():
    """Inspect scorer delegating to `eval_submission.score_task` when available."""

    async def score(state: TaskState, target: Target) -> Score:
        task_row: dict[str, Any] = state.metadata["task"]
        completion = state.output.completion if state.output else ""
        papers = parse_papers_json(completion)
        if not papers and isinstance(state.store.get("selected_papers"), list):
            papers = state.store.get("selected_papers")
        submission = {"task_id": task_row["task_id"], "papers": papers}
        res = _score_row(task_row, submission)
        return Score(
            value=float(res["task_score"]),
            answer=completion[:500],
            explanation=res.get("error") or f"hits={res['hit_count']}/{res['gt_count']} iou={res['iou']:.3f}",
            metadata={
                "passed": bool(res["passed"]),
                "iou": float(res["iou"]),
                "hit_count": int(res["hit_count"]),
                "gt_count": int(res["gt_count"]),
                "error": res.get("error"),
            },
        )

    return score


@solver
def control_solver(index: ScholarlyIndex, *, top_k: int = 1) -> Solver:
    """Baseline single-shot keyword search CONTROL arm."""

    async def solve(state: TaskState, generate_fn: Generate) -> TaskState:
        row = state.metadata["task"]
        words = (row.get("question") or "").split()[:6]
        query = f"{row.get('category', '')} {' '.join(words)}"
        hits = index.search(query, limit=top_k)
        papers = [{"title": h.title, "arxiv_id": h.arxiv_id} for h in hits]
        state.store.set("selected_papers", papers)
        state.output.completion = json.dumps({"papers": papers})
        return state

    return solve


@task
def autoresearch_bench_task(
    *,
    limit: int = 3,
    solver_impl: Solver | None = None,
    index: ScholarlyIndex | None = None,
    theorycraft_meta: dict[str, Any] | None = None,
) -> Task:
    """Inspect AI task for literature discovery evaluation."""
    samples = load_autoresearch_samples(limit=limit)
    active_index = index if index is not None else build_offline_corpus_for_samples(samples)
    active_solver = solver_impl if solver_impl is not None else control_solver(active_index)
    metadata: dict[str, Any] = {"benchmark_id": "autoresearch-bench-s42"}
    if theorycraft_meta:
        metadata["theorycraft"] = theorycraft_meta
    return Task(
        dataset=MemoryDataset(samples=samples, name="autoresearch-bench-s42"),
        solver=active_solver,
        scorer=autoresearch_official_scorer(),
        metadata=metadata,
    )
