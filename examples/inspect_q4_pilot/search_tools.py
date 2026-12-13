"""Shared scholarly search backend and Inspect AI @tool wrappers.

Supports two interchangeable backends:
- `LocalCorpusIndex`: deterministic in-memory corpus with BM25-like token overlap,
  forward/backward citation graph, and abstracts (for zero-cost offline tests).
- `LiveScholarlyIndex`: real OpenAlex + arXiv HTTP queries with optional JSON disk cache.
"""
from __future__ import annotations

import hashlib
import json
import math
import re
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Protocol

from inspect_ai.tool import Tool, tool


_TOKEN_RE = re.compile(r"[a-z0-9]{2,}")


def _tokenize(text: str) -> list[str]:
    return _TOKEN_RE.findall((text or "").lower())


@dataclass
class PaperRecord:
    paper_id: str
    title: str
    arxiv_id: str = ""
    abstract: str = ""
    year: int = 2024
    authors: list[str] = field(default_factory=list)
    references: list[str] = field(default_factory=list)
    citations: list[str] = field(default_factory=list)
    tags: list[str] = field(default_factory=list)

    def to_summary(self) -> dict[str, Any]:
        return {
            "paper_id": self.paper_id,
            "title": self.title,
            "arxiv_id": self.arxiv_id,
            "year": self.year,
            "abstract_snippet": self.abstract[:320],
        }


class ScholarlyIndex(Protocol):
    def search(self, query: str, *, limit: int = 10) -> list[PaperRecord]: ...
    def get_paper(self, paper_id: str) -> PaperRecord | None: ...
    def get_references(self, paper_id: str, *, limit: int = 10) -> list[PaperRecord]: ...
    def get_citations(self, paper_id: str, *, limit: int = 10) -> list[PaperRecord]: ...
    def fetch_abstract(self, paper_id: str) -> str: ...


class LocalCorpusIndex:
    """Deterministic in-memory scholarly index with TF-IDF/BM25 scoring and citation edges."""

    def __init__(self, papers: list[PaperRecord]) -> None:
        self._by_id: dict[str, PaperRecord] = {}
        self._by_arxiv: dict[str, PaperRecord] = {}
        self._docs: list[tuple[PaperRecord, list[str]]] = []
        self._df: dict[str, int] = {}
        for p in papers:
            self._by_id[p.paper_id] = p
            if p.arxiv_id:
                self._by_arxiv[p.arxiv_id.lower()] = p
            toks = _tokenize(f"{p.title} {p.abstract} {' '.join(p.tags)}")
            self._docs.append((p, toks))
            for tok in set(toks):
                self._df[tok] = self._df.get(tok, 0) + 1
        self._n_docs = max(1, len(self._docs))
        self._avg_len = sum(len(t) for _, t in self._docs) / self._n_docs

    def all_papers(self) -> list[PaperRecord]:
        return [p for p, _ in self._docs]

    def search(self, query: str, *, limit: int = 10) -> list[PaperRecord]:
        q_toks = _tokenize(query)
        if not q_toks:
            return [p for p, _ in self._docs[:limit]]
        k1, b = 1.5, 0.75
        scored: list[tuple[float, str, PaperRecord]] = []
        for paper, toks in self._docs:
            if not toks:
                continue
            tf: dict[str, int] = {}
            for t in toks:
                tf[t] = tf.get(t, 0) + 1
            dl = len(toks)
            score = 0.0
            for qt in q_toks:
                f = tf.get(qt, 0)
                if f == 0:
                    continue
                df = self._df.get(qt, 0)
                idf = math.log(1.0 + (self._n_docs - df + 0.5) / (df + 0.5))
                score += idf * (f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * dl / max(1.0, self._avg_len)))
            if score > 0.0:
                scored.append((score, paper.paper_id, paper))
        scored.sort(key=lambda x: (-x[0], x[1]))
        return [p for _, _, p in scored[:limit]]

    def get_paper(self, paper_id: str) -> PaperRecord | None:
        return self._by_id.get(paper_id) or self._by_arxiv.get(paper_id.lower())

    def get_references(self, paper_id: str, *, limit: int = 10) -> list[PaperRecord]:
        p = self.get_paper(paper_id)
        if not p:
            return []
        out = [self._by_id[rid] for rid in p.references if rid in self._by_id]
        return out[:limit]

    def get_citations(self, paper_id: str, *, limit: int = 10) -> list[PaperRecord]:
        p = self.get_paper(paper_id)
        if not p:
            return []
        out = [self._by_id[cid] for cid in p.citations if cid in self._by_id]
        return out[:limit]

    def fetch_abstract(self, paper_id: str) -> str:
        p = self.get_paper(paper_id)
        return p.abstract if p else ""


class LiveScholarlyIndex:
    """OpenAlex-backed scholarly search with optional local JSON disk cache."""

    def __init__(self, *, cache_dir: Path | None = None, mailto: str = "research@example.org", timeout: float = 15.0) -> None:
        self.cache_dir = Path(cache_dir) if cache_dir else None
        if self.cache_dir:
            self.cache_dir.mkdir(parents=True, exist_ok=True)
        self.mailto = mailto
        self.timeout = timeout
        self._seen: dict[str, PaperRecord] = {}

    def _fetch_json(self, url: str) -> dict[str, Any]:
        cache_path: Path | None = None
        if self.cache_dir:
            key = hashlib.sha256(url.encode("utf-8")).hexdigest()[:24]
            cache_path = self.cache_dir / f"{key}.json"
            if cache_path.is_file():
                return json.loads(cache_path.read_text(encoding="utf-8"))
        req = urllib.request.Request(url, headers={"User-Agent": f"inspect-q4-pilot (mailto:{self.mailto})"})
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        if cache_path:
            cache_path.write_text(json.dumps(data), encoding="utf-8")
        return data

    @staticmethod
    def _reconstruct_abstract(inv: dict[str, list[int]] | None) -> str:
        if not isinstance(inv, dict):
            return ""
        positions: list[tuple[int, str]] = []
        for word, idxs in inv.items():
            for i in idxs:
                positions.append((i, word))
        positions.sort()
        return " ".join(w for _, w in positions)

    def _work_to_record(self, w: dict[str, Any]) -> PaperRecord:
        wid = str(w.get("id") or "").rsplit("/", 1)[-1]
        arxiv_id = ""
        for loc in w.get("locations") or []:
            landing = str((loc or {}).get("landing_page_url") or "")
            m = re.search(r"arxiv\.org/(?:abs|pdf)/([0-9]{4}\.[0-9]{4,5})", landing)
            if m:
                arxiv_id = m.group(1)
                break
        rec = PaperRecord(
            paper_id=wid or arxiv_id or "unknown",
            title=str(w.get("display_name") or w.get("title") or ""),
            arxiv_id=arxiv_id,
            abstract=self._reconstruct_abstract(w.get("abstract_inverted_index")),
            year=int(w.get("publication_year") or 0),
            authors=[
                str(((a or {}).get("author") or {}).get("display_name") or "")
                for a in (w.get("authorships") or [])[:5]
            ],
            references=[str(r).rsplit("/", 1)[-1] for r in (w.get("referenced_works") or [])[:25]],
        )
        self._seen[rec.paper_id] = rec
        if rec.arxiv_id:
            self._seen[rec.arxiv_id] = rec
        return rec

    def search(self, query: str, *, limit: int = 10) -> list[PaperRecord]:
        qs = urllib.parse.urlencode({"search": query, "per-page": min(limit, 25), "mailto": self.mailto})
        data = self._fetch_json(f"https://api.openalex.org/works?{qs}")
        return [self._work_to_record(w) for w in (data.get("results") or [])[:limit]]

    def get_paper(self, paper_id: str) -> PaperRecord | None:
        if paper_id in self._seen:
            return self._seen[paper_id]
        data = self._fetch_json(f"https://api.openalex.org/works/{urllib.parse.quote(paper_id, safe='')}?mailto={self.mailto}")
        return self._work_to_record(data)

    def get_references(self, paper_id: str, *, limit: int = 10) -> list[PaperRecord]:
        p = self.get_paper(paper_id)
        if not p or not p.references:
            return []
        filt = "|".join(p.references[: min(limit, 25)])
        qs = urllib.parse.urlencode({"filter": f"openalex:{filt}", "per-page": min(limit, 25), "mailto": self.mailto})
        data = self._fetch_json(f"https://api.openalex.org/works?{qs}")
        return [self._work_to_record(w) for w in (data.get("results") or [])[:limit]]

    def get_citations(self, paper_id: str, *, limit: int = 10) -> list[PaperRecord]:
        qs = urllib.parse.urlencode({"filter": f"cites:{paper_id}", "per-page": min(limit, 25), "mailto": self.mailto})
        data = self._fetch_json(f"https://api.openalex.org/works?{qs}")
        return [self._work_to_record(w) for w in (data.get("results") or [])[:limit]]

    def fetch_abstract(self, paper_id: str) -> str:
        p = self.get_paper(paper_id)
        return p.abstract if p else ""


def make_search_tools(index: ScholarlyIndex) -> list[Tool]:
    """Create Inspect AI @tool callables bound to `index`."""

    @tool
    def search_papers() -> Tool:
        async def execute(query: str, limit: int = 8) -> str:
            """Search scholarly papers by keywords.

            Args:
                query: Search query string.
                limit: Maximum number of papers to return (default 8).
            """
            hits = index.search(query, limit=limit)
            return json.dumps([h.to_summary() for h in hits])

        return execute

    @tool
    def get_references() -> Tool:
        async def execute(paper_id: str, limit: int = 8) -> str:
            """Fetch backward references cited by a given paper_id.

            Args:
                paper_id: Paper ID or arXiv ID.
                limit: Maximum number of references to return.
            """
            refs = index.get_references(paper_id, limit=limit)
            return json.dumps([r.to_summary() for r in refs])

        return execute

    @tool
    def get_citations() -> Tool:
        async def execute(paper_id: str, limit: int = 8) -> str:
            """Fetch forward citations that cite a given paper_id.

            Args:
                paper_id: Paper ID or arXiv ID.
                limit: Maximum number of citing papers to return.
            """
            cits = index.get_citations(paper_id, limit=limit)
            return json.dumps([c.to_summary() for c in cits])

        return execute

    @tool
    def fetch_abstract() -> Tool:
        async def execute(paper_id: str) -> str:
            """Fetch the full abstract for a paper_id to verify claims and provenance.

            Args:
                paper_id: Paper ID or arXiv ID.
            """
            p = index.get_paper(paper_id)
            if not p:
                return json.dumps({"error": f"paper {paper_id!r} not found"})
            return json.dumps({
                "paper_id": p.paper_id,
                "title": p.title,
                "arxiv_id": p.arxiv_id,
                "year": p.year,
                "abstract": p.abstract,
            })

        return execute

    return [search_papers(), get_references(), get_citations(), fetch_abstract()]
