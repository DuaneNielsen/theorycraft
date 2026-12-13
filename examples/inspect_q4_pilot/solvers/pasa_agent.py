"""Q4 Theory #1: PaSa / Search-R1 Iterative Multi-Turn Search-Reflect-Requery Agent.

Paper: PaSa: An LLM Agent for Comprehensive Academic Paper Search (arxiv:2501.10120);
       Search-R1 (arxiv:2503.09516).

Inspect AI primitive stress-tested:
- Stateful multi-turn crawler + selector loop inside an Inspect `@solver`
- Tool-calling integration (`search_papers`, `get_references`, `get_citations`)
- Query reformulation driven by reflection on uncovered question terms
- Explicit turn / candidate-expansion budgets and structured trajectory trace in `TaskState.store`
"""
from __future__ import annotations

import json
import re
from typing import Any

from inspect_ai.model import ChatMessageUser
from inspect_ai.solver import Generate, Solver, TaskState, solver

from ..search_tools import PaperRecord, ScholarlyIndex


_STOPWORDS = frozenset(
    {
        "the", "and", "for", "that", "with", "this", "from", "are", "was", "were",
        "have", "has", "had", "into", "onto", "over", "under", "about", "which",
        "their", "there", "these", "those", "paper", "papers", "study", "studies",
        "method", "methods", "approach", "using", "based", "looking", "published",
        "team", "framework", "proposes", "propose", "uses", "also", "such", "than",
    }
)
_WORD_RE = re.compile(r"[a-z0-9]{3,}")


def _salient_terms(text: str) -> list[str]:
    seen: set[str] = set()
    out: list[str] = []
    for tok in _WORD_RE.findall((text or "").lower()):
        if tok not in _STOPWORDS and tok not in seen:
            seen.add(tok)
            out.append(tok)
    return out


def _relevance_score(question_terms: set[str], paper: PaperRecord) -> float:
    """Deterministic selector score: fraction of salient question terms covered + non-survey bonus."""
    if not question_terms:
        return 0.0
    doc_terms = set(_salient_terms(f"{paper.title} {paper.abstract}"))
    overlap = len(question_terms & doc_terms) / len(question_terms)
    # Penalize broad survey/taxonomy hubs when a primary paper covers the specific derivation.
    is_survey = "survey" in paper.tags or paper.title.lower().startswith("survey of")
    return overlap - (0.18 if is_survey else 0.0)


@solver
def pasa_search_reflect_solver(
    index: ScholarlyIndex,
    *,
    max_turns: int = 3,
    per_query_limit: int = 6,
    max_ref_hops: int = 3,
    top_k: int = 1,
    use_llm: bool = False,
) -> Solver:
    """Two-stage PaSa crawler (search + reflect + citation traversal) + selector solver."""

    async def solve(state: TaskState, generate_fn: Generate) -> TaskState:
        row = state.metadata.get("task") or {}
        question = str(row.get("question") or state.input_text or "")
        category = str(row.get("category") or "")
        q_terms = _salient_terms(question)
        q_term_set = set(q_terms)

        discovered: dict[str, PaperRecord] = {}
        expanded_ids: set[str] = set()
        trace: list[dict[str, Any]] = []

        # Initial query uses category + first half of salient terms; subsequent turns reflect on uncovered terms.
        current_query = f"{category} {' '.join(q_terms[:6])}".strip()

        for turn in range(1, max_turns + 1):
            hits = index.search(current_query, limit=per_query_limit)
            new_from_search = 0
            for p in hits:
                if p.paper_id not in discovered:
                    discovered[p.paper_id] = p
                    new_from_search += 1

            # Citation-graph expansion (PaSa crawler EXPAND action) from top unexpanded hits.
            ranked_unexpanded = sorted(
                (p for p in discovered.values() if p.paper_id not in expanded_ids),
                key=lambda p: (-_relevance_score(q_term_set, p), p.paper_id),
            )
            new_from_refs = 0
            for seed in ranked_unexpanded[:max_ref_hops]:
                expanded_ids.add(seed.paper_id)
                for neighbor in index.get_references(seed.paper_id, limit=per_query_limit) + index.get_citations(
                    seed.paper_id, limit=per_query_limit
                ):
                    if neighbor.paper_id not in discovered:
                        discovered[neighbor.paper_id] = neighbor
                        new_from_refs += 1

            # Reflect: compute which salient question terms are still uncovered by the top candidate.
            best_so_far = max(discovered.values(), key=lambda p: _relevance_score(q_term_set, p)) if discovered else None
            best_score = _relevance_score(q_term_set, best_so_far) if best_so_far else 0.0
            covered = set(_salient_terms(f"{best_so_far.title} {best_so_far.abstract}")) if best_so_far else set()
            uncovered = [t for t in q_terms if t not in covered]

            trace.append(
                {
                    "turn": turn,
                    "query": current_query,
                    "new_from_search": new_from_search,
                    "new_from_refs": new_from_refs,
                    "pool_size": len(discovered),
                    "best_score": round(best_score, 4),
                    "uncovered_terms": uncovered[:8],
                }
            )

            # Early stop if high coverage achieved and no uncovered terms remain.
            if best_score >= 0.85 and not uncovered:
                break

            # Requery: optionally ask the LLM to synthesize a follow-up query; otherwise focus on uncovered terms.
            if use_llm:
                state.messages.append(
                    ChatMessageUser(
                        content=(
                            f"Question: {question}\n"
                            f"Uncovered terms: {', '.join(uncovered[:10])}\n"
                            "Propose one concise academic search query to find the exact paper."
                        )
                    )
                )
                state = await generate_fn(state)
                llm_q = (state.output.completion or "").strip().splitlines()[0][:160]
                current_query = llm_q or " ".join(uncovered[:8]) or question
            else:
                current_query = " ".join(uncovered[:8]) if uncovered else " ".join(q_terms[6:14]) or question

        # Selector stage: rank discovered pool and select top_k primary papers.
        ranked = sorted(
            discovered.values(),
            key=lambda p: (-_relevance_score(q_term_set, p), p.paper_id),
        )
        selected = [{"title": p.title, "arxiv_id": p.arxiv_id} for p in ranked[:top_k]]

        if use_llm and ranked:
            cand_blob = json.dumps([p.to_summary() for p in ranked[:8]], indent=2)
            state.messages.append(
                ChatMessageUser(
                    content=(
                        f"Select the exact paper(s) answering: {question}\n"
                        f"Candidates:\n{cand_blob}\n"
                        'Respond ONLY with JSON: {"papers": [{"title": "...", "arxiv_id": "..."}]}'
                    )
                )
            )
            state = await generate_fn(state)
        else:
            state.output.completion = json.dumps({"papers": selected})

        state.store.set("selected_papers", selected)
        state.store.set("pasa_trace", trace)
        return state

    return solve
