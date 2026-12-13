"""Q4 Literature Discovery pilot package on UK AISI Inspect AI + Theorycraft."""
from .search_tools import (
    PaperRecord,
    ScholarlyIndex,
    LocalCorpusIndex,
    LiveScholarlyIndex,
    make_search_tools,
)
from .benchmark import (
    autoresearch_bench_task,
    autoresearch_official_scorer,
    build_offline_corpus_for_samples,
    control_solver,
    load_autoresearch_samples,
    parse_papers_json,
)

__all__ = [
    "PaperRecord",
    "ScholarlyIndex",
    "LocalCorpusIndex",
    "LiveScholarlyIndex",
    "make_search_tools",
    "autoresearch_bench_task",
    "autoresearch_official_scorer",
    "build_offline_corpus_for_samples",
    "control_solver",
    "load_autoresearch_samples",
    "parse_papers_json",
]
