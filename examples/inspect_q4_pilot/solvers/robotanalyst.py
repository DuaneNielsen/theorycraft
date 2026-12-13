"""Q4 Theory #5: RobotAnalyst Active-Learning Candidate Prioritization / Screening.

Paper: Prioritising references for systematic reviews with RobotAnalyst:
       A user study (doi:10.1002/jrsm.1311).

Inspect AI primitive stress-tested:
- Stateful in-solver Python ML loop (`scikit-learn` TF-IDF + LogisticRegression)
- Iterative batch screening + online classifier retraining inside `TaskState`
- Dynamic re-ranking of unscreened candidates by `P(relevant)`
- Recall / patience stopping criterion with full screening audit in `TaskState.store`
"""
from __future__ import annotations

import json
import re
from typing import Any

import numpy as np
from inspect_ai.model import ChatMessageUser
from inspect_ai.solver import Generate, Solver, TaskState, solver
from sklearn.feature_extraction.text import TfidfVectorizer
from sklearn.linear_model import LogisticRegression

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


def _heuristic_screen(question: str, paper: PaperRecord) -> bool:
    """Offline screening oracle: returns True if paper directly covers specific question concepts (not a generic survey/distractor)."""
    q = _terms(question)
    if not q:
        return False
    doc = _terms(f"{paper.title} {paper.abstract}")
    overlap = len(q & doc) / len(q)
    is_survey = "survey" in paper.tags or paper.title.lower().startswith("survey of")
    return (overlap >= 0.45) and not is_survey


@solver
def robotanalyst_screening_solver(
    index: ScholarlyIndex,
    *,
    pool_size: int = 30,
    batch_size: int = 3,
    max_batches: int = 8,
    patience_empty_batches: int = 2,
    top_k: int = 1,
    use_llm: bool = False,
) -> Solver:
    """Iterative TF-IDF + LogisticRegression active-learning candidate screening solver."""

    async def solve(state: TaskState, generate_fn: Generate) -> TaskState:
        row = state.metadata.get("task") or {}
        question = str(row.get("question") or state.input_text or "")
        category = str(row.get("category") or "")

        # 1. Gather broad candidate pool from search + 1-hop references.
        initial_hits = index.search(f"{category} {question}", limit=pool_size)
        pool_map: dict[str, PaperRecord] = {p.paper_id: p for p in initial_hits}
        for p in list(initial_hits[:6]):
            for ref in index.get_references(p.paper_id, limit=6):
                pool_map.setdefault(ref.paper_id, ref)
        pool = list(pool_map.values())

        if not pool:
            state.store.set("selected_papers", [])
            state.output.completion = json.dumps({"papers": []})
            return state

        # 2. Vectorize candidate corpus + question with TF-IDF.
        texts = [f"{p.title} {p.abstract}" for p in pool]
        vectorizer = TfidfVectorizer(max_features=2048, ngram_range=(1, 2), stop_words="english")
        X = vectorizer.fit_transform(texts)
        q_vec = vectorizer.transform([question])
        init_scores = np.asarray((X @ q_vec.T).toarray()).ravel()

        unscreened = list(range(len(pool)))
        # Order initial unscreened candidates by TF-IDF cosine similarity to the question.
        unscreened.sort(key=lambda i: (-float(init_scores[i]), pool[i].paper_id))

        labeled_idx: list[int] = []
        labeled_y: list[int] = []
        screened_in: list[tuple[float, PaperRecord]] = []
        consecutive_empty = 0
        retrain_count = 0
        stopping_reason = "max_batches"
        trace: list[dict[str, Any]] = []

        for batch_num in range(1, max_batches + 1):
            if not unscreened:
                stopping_reason = "pool_exhausted"
                break

            batch = unscreened[:batch_size]
            unscreened = unscreened[batch_size:]

            hits_in_batch = 0
            for idx in batch:
                paper = pool[idx]
                if use_llm:
                    state.messages.append(
                        ChatMessageUser(
                            content=(
                                f"Question: {question}\n"
                                f"Candidate: {paper.title}\nAbstract: {paper.abstract[:400]}\n"
                                "Answer YES if this is the exact target paper, else NO."
                            )
                        )
                    )
                    state = await generate_fn(state)
                    rel = (state.output.completion or "").strip().upper().startswith("YES")
                else:
                    rel = _heuristic_screen(question, paper)

                labeled_idx.append(idx)
                labeled_y.append(1 if rel else 0)
                if rel:
                    hits_in_batch += 1
                    screened_in.append((float(init_scores[idx]), paper))

            if hits_in_batch == 0:
                consecutive_empty += 1
            else:
                consecutive_empty = 0

            # Active-learning re-ranking: fit LogisticRegression once both classes (0 and 1) exist.
            retrained = False
            if unscreened and len(set(labeled_y)) >= 2:
                clf = LogisticRegression(class_weight="balanced", max_iter=300)
                clf.fit(X[labeled_idx], np.array(labeled_y))
                probs = clf.predict_proba(X[unscreened])[:, 1]
                order = np.argsort(-probs)
                unscreened = [unscreened[int(i)] for i in order]
                retrain_count += 1
                retrained = True

            trace.append(
                {
                    "batch": batch_num,
                    "screened": len(batch),
                    "hits_in_batch": hits_in_batch,
                    "total_screened": len(labeled_idx),
                    "total_relevant": len(screened_in),
                    "retrained": retrained,
                }
            )

            if len(screened_in) >= top_k and consecutive_empty >= patience_empty_batches:
                stopping_reason = "recall_saturation_patience"
                break

        # Final selection: highest-scoring screened-in papers (fallback to top TF-IDF if none screened in).
        if screened_in:
            screened_in.sort(key=lambda x: (-x[0], x[1].paper_id))
            chosen = [p for _, p in screened_in[:top_k]]
        else:
            top_idx = int(np.argmax(init_scores))
            chosen = [pool[top_idx]]

        selected = [{"title": p.title, "arxiv_id": p.arxiv_id} for p in chosen]
        state.store.set("selected_papers", selected)
        state.store.set(
            "robotanalyst_trace",
            {
                "pool_size": len(pool),
                "total_screened": len(labeled_idx),
                "retrain_count": retrain_count,
                "stopping_reason": stopping_reason,
                "batches": trace,
            },
        )
        state.output.completion = json.dumps({"papers": selected})
        return state

    return solve
