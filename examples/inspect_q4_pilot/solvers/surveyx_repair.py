"""Q4 Theory #9: SurveyX / CiteFix Post-Draft Re-Polishing & Provenance-Linked Citation Repair.

Papers: SurveyX: Academic Survey Automation via Large Language Models (arxiv:2502.14776);
        CiteFix: Enhancing RAG Accuracy Through Post-Processing Citation Correction (arxiv:2504.15629).

Inspect AI primitive stress-tested:
- Multi-stage Inspect solver pipeline (`retrieve -> draft -> provenance_audit -> citation_repair`)
- Grounded abstract fetching (`index.fetch_abstract`) for every cited paper
- Detection & pruning of hallucinated / misattributed citations
- Targeted replacement from verified retrieved pool with full provenance audit trail in `TaskState.store`
"""
from __future__ import annotations

import json
import re
from typing import Any

from inspect_ai.model import ChatMessageUser
from inspect_ai.solver import Generate, Solver, TaskState, chain, solver

from ..search_tools import PaperRecord, ScholarlyIndex


_WORD_RE = re.compile(r"[a-z0-9]{3,}")
_STOP = frozenset(
    {
        "the", "and", "for", "that", "with", "this", "from", "are", "was", "were",
        "have", "has", "into", "paper", "papers", "study", "method", "using", "based",
    }
)


def _terms(text: str) -> set[str]:
    return {t for t in _WORD_RE.findall((text or "").lower()) if t not in _STOP}


def _provenance_support(claim: str, paper: PaperRecord, fetched_abstract: str) -> float:
    """Measure how strongly `fetched_abstract` + title supports `claim` (penalizing surveys)."""
    c_terms = _terms(claim)
    if not c_terms:
        return 0.0
    src_terms = _terms(f"{paper.title} {fetched_abstract}")
    score = len(c_terms & src_terms) / len(c_terms)
    if "survey" in paper.tags or paper.title.lower().startswith("survey of"):
        score -= 0.20
    return max(0.0, score)


@solver
def _stage_retrieve(index: ScholarlyIndex, *, pool_limit: int = 12) -> Solver:
    async def solve(state: TaskState, generate_fn: Generate) -> TaskState:
        row = state.metadata.get("task") or {}
        question = str(row.get("question") or state.input_text or "")
        category = str(row.get("category") or "")

        hits = index.search(f"{category} {question}", limit=pool_limit)
        pool: dict[str, PaperRecord] = {p.paper_id: p for p in hits}
        for p in list(hits[:4]):
            for ref in index.get_references(p.paper_id, limit=6):
                pool.setdefault(ref.paper_id, ref)

        state.store.set(
            "surveyx_pool",
            [
                {
                    "paper_id": p.paper_id,
                    "title": p.title,
                    "arxiv_id": p.arxiv_id,
                    "abstract": index.fetch_abstract(p.paper_id),
                    "tags": list(p.tags),
                }
                for p in pool.values()
            ],
        )
        return state

    return solve


@solver
def _stage_draft(index: ScholarlyIndex, *, use_llm: bool = False, inject_noisy_draft: bool = True) -> Solver:
    """Produce an initial draft with provenance links (may contain misattributed or hallucinated citations)."""

    async def solve(state: TaskState, generate_fn: Generate) -> TaskState:
        row = state.metadata.get("task") or {}
        question = str(row.get("question") or state.input_text or "")
        pool = state.store.get("surveyx_pool") or []

        if use_llm:
            state.messages.append(
                ChatMessageUser(
                    content=(
                        f"Draft a 1-claim answer to: {question}\n"
                        f"Retrieved papers: {json.dumps(pool[:6])}\n"
                        'Return JSON: {"draft_claims": [{"claim": "...", "paper_id": "...", "title": "...", "arxiv_id": "..."}]}'
                    )
                )
            )
            state = await generate_fn(state)
            try:
                parsed = json.loads((state.output.completion or "").strip())
                draft_claims = parsed.get("draft_claims") or []
            except Exception:
                draft_claims = []
        else:
            # Simulate a realistic noisy first draft: cites a distractor/survey + one hallucinated ID.
            noisy_first = next((p for p in pool if "distractor" in (p.get("tags") or [])), pool[0] if pool else None)
            draft_claims = []
            if noisy_first:
                draft_claims.append(
                    {
                        "claim": question,
                        "paper_id": noisy_first["paper_id"],
                        "title": noisy_first["title"],
                        "arxiv_id": noisy_first["arxiv_id"],
                    }
                )
            if inject_noisy_draft:
                draft_claims.append(
                    {
                        "claim": question,
                        "paper_id": "hallucinated-9999",
                        "title": "Nonexistent Fabricated Citation",
                        "arxiv_id": "9999.99999",
                    }
                )

        state.store.set("surveyx_draft_claims", draft_claims)
        return state

    return solve


@solver
def _stage_audit_and_repair(
    index: ScholarlyIndex,
    *,
    support_threshold: float = 0.55,
    top_k: int = 1,
) -> Solver:
    """Fetch actual source snippets, audit every cited claim, prune hallucinations, and repair misattributions."""

    async def solve(state: TaskState, generate_fn: Generate) -> TaskState:
        draft_claims = state.store.get("surveyx_draft_claims") or []
        pool_raw = state.store.get("surveyx_pool") or []

        # Reconstruct verified pool records with freshly fetched abstracts.
        verified_pool: list[tuple[PaperRecord, str]] = []
        for item in pool_raw:
            rec = index.get_paper(item["paper_id"])
            if rec is not None:
                verified_pool.append((rec, index.fetch_abstract(rec.paper_id)))

        audit_log: list[dict[str, Any]] = []
        repaired_papers: list[dict[str, str]] = []
        seen_ids: set[str] = set()

        for entry in draft_claims:
            claim = str(entry.get("claim") or "")
            cited_id = str(entry.get("paper_id") or "")
            rec = index.get_paper(cited_id)

            if rec is None:
                # Hallucinated / nonexistent paper_id -> prune.
                audit_log.append(
                    {
                        "cited_paper_id": cited_id,
                        "action": "pruned_nonexistent",
                        "support": 0.0,
                        "replacement_id": None,
                    }
                )
                continue

            abstract = index.fetch_abstract(rec.paper_id)
            support = _provenance_support(claim, rec, abstract)

            if support >= support_threshold:
                audit_log.append(
                    {
                        "cited_paper_id": rec.paper_id,
                        "action": "kept",
                        "support": round(support, 4),
                        "replacement_id": rec.paper_id,
                    }
                )
                if rec.paper_id not in seen_ids:
                    seen_ids.add(rec.paper_id)
                    repaired_papers.append({"title": rec.title, "arxiv_id": rec.arxiv_id})
            else:
                # CiteFix repair: find the highest provenance-supported verified paper in the pool.
                best_rec: PaperRecord | None = None
                best_sup = -1.0
                for cand_rec, cand_abs in verified_pool:
                    sup = _provenance_support(claim, cand_rec, cand_abs)
                    if sup > best_sup:
                        best_sup = sup
                        best_rec = cand_rec

                if best_rec is not None and best_sup >= support_threshold:
                    audit_log.append(
                        {
                            "cited_paper_id": rec.paper_id,
                            "action": "repaired",
                            "support": round(support, 4),
                            "replacement_id": best_rec.paper_id,
                            "replacement_support": round(best_sup, 4),
                        }
                    )
                    if best_rec.paper_id not in seen_ids:
                        seen_ids.add(best_rec.paper_id)
                        repaired_papers.append({"title": best_rec.title, "arxiv_id": best_rec.arxiv_id})
                else:
                    audit_log.append(
                        {
                            "cited_paper_id": rec.paper_id,
                            "action": "pruned_unsupported",
                            "support": round(support, 4),
                            "replacement_id": None,
                        }
                    )

        selected = repaired_papers[:top_k]
        state.store.set("surveyx_audit", audit_log)
        state.store.set("selected_papers", selected)
        state.output.completion = json.dumps({"papers": selected})
        return state

    return solve


def surveyx_provenance_repair_solver(
    index: ScholarlyIndex,
    *,
    pool_limit: int = 12,
    support_threshold: float = 0.55,
    top_k: int = 1,
    use_llm: bool = False,
    inject_noisy_draft: bool = True,
) -> Solver:
    """Compose the 3-stage SurveyX / CiteFix pipeline using Inspect AI's `chain(...)`."""
    return chain(
        _stage_retrieve(index, pool_limit=pool_limit),
        _stage_draft(index, use_llm=use_llm, inject_noisy_draft=inject_noisy_draft),
        _stage_audit_and_repair(index, support_threshold=support_threshold, top_k=top_k),
    )
