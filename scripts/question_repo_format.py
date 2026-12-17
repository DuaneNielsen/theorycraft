#!/usr/bin/env python3
"""Deterministic generator and license-aware paper extractor for Theorycraft question repos.

Supports per-question Forgejo repositories (``theorycraft/Q<n>`` and contributor forks
``<user>/Q<n>``):

- ``render-readme``: deterministically regenerates ``README.md`` (with Table of Contents at top,
  question overview, linked benchmarks, and paper index) and ``papers/INDEX.md`` from
  ``papers/index.json``.
- ``fetch-open-papers``: checks each paper's license (optionally querying arXiv abstract
  metadata when missing), extracts clean Markdown into ``papers/articles/<slug>.md`` ONLY for
  explicitly redistributable licenses (``CC-BY*``, ``CC-BY-SA*``, ``CC0*``, ``MIT``,
  ``Apache-2.0``, ``public-domain``), and keeps non-redistributable/unknown papers strictly as
  ``reference_only`` cards under ``papers/notes/<slug>.md``.

Zero third-party dependencies are required (Python 3 stdlib only; ``pypdf`` or ``pdftotext``
are used opportunistically if installed when extracting open PDFs).
"""

from __future__ import annotations

import argparse
import html
from html.parser import HTMLParser
import io
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from typing import Any, Callable
import urllib.error
import urllib.request


DEFAULT_FORGEJO_BASE = "https://git.theorycraft.gigamind.io/theorycraft"
DEFAULT_INLINE_LIMIT = 50
USER_AGENT = "theorycraft-question-repo-format/1.0 (+https://github.com/DuaneNielsen/theorycraft)"

REDISTRIBUTABLE_PATTERNS = (
    re.compile(r"^CC-BY(?:-\d+(?:\.\d+)?)?$", re.IGNORECASE),
    re.compile(r"^CC-BY-SA(?:-\d+(?:\.\d+)?)?$", re.IGNORECASE),
    re.compile(r"^CC0(?:-\d+(?:\.\d+)?)?$", re.IGNORECASE),
    re.compile(r"^MIT$", re.IGNORECASE),
    re.compile(r"^Apache-2\.0$", re.IGNORECASE),
    re.compile(r"^public-domain$", re.IGNORECASE),
)

ARXIV_ID_RE = re.compile(
    r"(?:arxiv\.org/(?:abs|pdf|html)/|arXiv:)?(\d{4}\.\d{4,5}(?:v\d+)?|[a-z-]+(?:\.[A-Z]{2})?/\d{7}(?:v\d+)?)",
    re.IGNORECASE,
)

EMBEDDED_README_TEMPLATE = """# {{QUESTION_ID}}: {{TITLE}}

## Table of Contents

- [Question & Motivation](#question--motivation)
- [Linked Benchmarks](#linked-benchmarks)
- [Paper Index](#paper-index)
- [Local Paper Storage & Licensing](#local-paper-storage--licensing)
- [Contributing (Fork & Pull Request)](#contributing-fork--pull-request)

## Question & Motivation

- **Question ID:** `{{QUESTION_ID}}`
- **Status:** `{{STATUS}}`
- **Baseline Model:** `{{BASELINE_MODEL}}`
{{LEDGER_LINE}}
{{STATEMENT}}

## Linked Benchmarks

{{BENCHMARKS_SECTION}}

## Paper Index

{{PAPER_INDEX_SECTION}}

## Local Paper Storage & Licensing

All literature metadata for this question lives under [`papers/`](papers/):

- [`papers/index.json`](papers/index.json) — canonical machine-readable manifest of papers, licenses, storage modes, and local paths.
- [`papers/INDEX.md`](papers/INDEX.md) — complete human-readable paper index table (with Table of Contents).
- `papers/articles/<slug>.md` — **openly licensed / redistributable papers only** (`CC-BY`, `CC-BY-4.0`, `CC-BY-SA`, `CC0`, `MIT`, `Apache-2.0`, `public-domain`).
- `papers/notes/<slug>.md` — **reference cards for non-redistributable papers** (`arxiv-nonexclusive`, `all-rights-reserved`, or unknown license). Full copyrighted text and PDFs are never committed.

## Contributing (Fork & Pull Request)

Each Theorycraft research question has its own dedicated repository (`theorycraft/{{QUESTION_ID}}`):

1. Fork `theorycraft/{{QUESTION_ID}}` to `<your-username>/{{QUESTION_ID}}`.
2. Update `papers/index.json` and run `scripts/question_repo_format.py`.
3. Open a Pull Request back to `theorycraft/{{QUESTION_ID}}`.
"""


def normalize_license(raw: str | None) -> str:
    """Normalize a license string or Creative Commons / arXiv license URL."""
    if not raw:
        return ""
    s = raw.strip()
    if not s:
        return ""
    low = s.lower()

    if "arxiv.org/licenses/nonexclusive" in low or "arxiv.org/licenses/assumed" in low:
        return "arxiv-nonexclusive"
    if "nonexclusive" in low and "arxiv" in low:
        return "arxiv-nonexclusive"
    if "non-exclusive" in low and "arxiv" in low:
        return "arxiv-nonexclusive"

    cc_url = re.search(r"creativecommons\.org/licenses/([a-z-]+)/(\d+(?:\.\d+)?)", low)
    if cc_url:
        code = cc_url.group(1).upper()
        ver = cc_url.group(2)
        return f"CC-{code}-{ver}"

    cc0_url = re.search(r"creativecommons\.org/publicdomain/zero/(\d+(?:\.\d+)?)", low)
    if cc0_url:
        return f"CC0-{cc0_url.group(1)}"

    if "creativecommons.org/publicdomain/mark/" in low:
        return "public-domain"

    compact = re.sub(r"[\s_]+", "-", low).strip("-")
    if compact in ("public-domain", "publicdomain", "pdm-1.0", "cc-pd"):
        return "public-domain"
    if compact in ("mit", "mit-license"):
        return "MIT"
    if compact in ("apache-2.0", "apache-2", "apache2", "apache-license-2.0"):
        return "Apache-2.0"
    if compact in ("all-rights-reserved", "copyright", "proprietary"):
        return "all-rights-reserved"
    if compact in ("unknown", "unspecified", "none", "n/a"):
        return ""
    if compact.startswith("cc0"):
        ver_m = re.match(r"^cc0(?:-(\d+(?:\.\d+)?))?$", compact)
        if ver_m:
            return f"CC0-{ver_m.group(1)}" if ver_m.group(1) else "CC0"
    if compact.startswith("cc-"):
        return compact.upper()

    return s


def is_redistributable_license(raw: str | None) -> bool:
    """Return True iff the license explicitly permits local full-text redistribution."""
    norm = normalize_license(raw)
    if not norm:
        return False
    return any(pat.match(norm) for pat in REDISTRIBUTABLE_PATTERNS)


def escape_md_cell(value: Any) -> str:
    """Escape text for safe inclusion in a GitHub-flavored Markdown table cell."""
    if value is None:
        return ""
    text = str(value).replace("\r\n", "\n").replace("\r", "\n")
    text = re.sub(r"\s+", " ", text).strip()
    text = text.replace("\\", "\\\\").replace("|", "\\|")
    return text


def paper_slug(paper: dict[str, Any]) -> str:
    """Produce a deterministic filesystem-safe slug for a paper entry."""
    raw = str(paper.get("paper_id") or paper.get("arxiv_id") or paper.get("title") or "paper").strip()
    slug = raw.lower()
    slug = re.sub(r"[^a-z0-9._-]+", "-", slug)
    slug = re.sub(r"\.{2,}", ".", slug)
    slug = re.sub(r"-{2,}", "-", slug).strip("-.")
    return slug or "paper"


def extract_arxiv_id(paper: dict[str, Any]) -> str | None:
    """Extract an arXiv identifier from paper metadata if present."""
    for key in ("arxiv_id", "arxiv_url", "url", "paper_id"):
        val = paper.get(key)
        if not isinstance(val, str) or not val.strip():
            continue
        candidate = val.strip()
        if key == "paper_id":
            m = re.fullmatch(
                r"(?:arXiv:)?(\d{4}\.\d{4,5}(?:v\d+)?|[a-z-]+(?:\.[A-Z]{2})?/\d{7}(?:v\d+)?)",
                candidate,
                re.IGNORECASE,
            )
            if m:
                return m.group(1)
        elif key == "arxiv_id":
            m = ARXIV_ID_RE.search(candidate)
            if m:
                return m.group(1)
        else:
            if "arxiv.org/" in candidate.lower():
                m = ARXIV_ID_RE.search(candidate)
                if m:
                    return m.group(1)
    return None


def canonical_url(paper: dict[str, Any]) -> str:
    """Return the canonical source URL for a paper."""
    for key in ("url", "arxiv_url", "source_url"):
        val = paper.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
    arxiv_id = extract_arxiv_id(paper)
    if arxiv_id:
        return f"https://arxiv.org/abs/{arxiv_id}"
    return ""


def load_papers_manifest(manifest_path: Path) -> tuple[list[dict[str, Any]], dict[str, Any] | None]:
    """Load papers/index.json, supporting both {'papers': [...]} and bare [...].

    Returns ``(papers_list, wrapper_dict_or_none)``.
    """
    if not manifest_path.exists():
        return [], {"papers": []}
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    if isinstance(data, list):
        return [p for p in data if isinstance(p, dict)], None
    if isinstance(data, dict):
        papers = data.get("papers", [])
        if not isinstance(papers, list):
            raise ValueError(f"{manifest_path}: 'papers' must be a list")
        return [p for p in papers if isinstance(p, dict)], data
    raise ValueError(f"{manifest_path}: expected JSON object or array")


def save_papers_manifest(
    manifest_path: Path,
    papers: list[dict[str, Any]],
    wrapper: dict[str, Any] | None,
) -> None:
    """Write papers/index.json deterministically."""
    manifest_path.parent.mkdir(parents=True, exist_ok=True)
    if wrapper is None:
        payload: Any = papers
    else:
        payload = dict(wrapper)
        payload["papers"] = papers
    manifest_path.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def _sort_key(paper: dict[str, Any], core_first: bool = False) -> tuple[int, int, str]:
    core_rank = 0 if (core_first and bool(paper.get("core"))) else 1
    year_raw = paper.get("year")
    try:
        year_num = int(str(year_raw).strip()[:4])
    except (TypeError, ValueError):
        year_num = 0
    pid = str(paper.get("paper_id") or paper.get("title") or "").lower()
    return (core_rank, -year_num, pid)


def _format_local_file_cell(paper: dict[str, Any], rel_prefix: str = "") -> str:
    local_path = str(paper.get("local_path") or "").strip()
    storage_mode = str(paper.get("storage_mode") or "").strip()
    if local_path:
        display_path = local_path
        link_path = local_path
        if rel_prefix and link_path.startswith(rel_prefix):
            link_path = link_path[len(rel_prefix):]
        label = "Full text" if storage_mode == "extracted_fulltext" else "Notes"
        return f"[{label}]({link_path}) (`{escape_md_cell(display_path)}`)"
    if storage_mode == "extracted_fulltext":
        return "Full text"
    return "Reference only"


def _format_source_cell(paper: dict[str, Any]) -> str:
    url = canonical_url(paper)
    if not url:
        return "—"
    label = "arXiv" if "arxiv.org" in url.lower() else "Source"
    return f"[{label}]({url})"


def _render_paper_table(papers: list[dict[str, Any]], rel_prefix: str = "") -> str:
    if not papers:
        return "_No papers indexed yet. Add entries to `papers/index.json` and re-run `render-readme`._"
    lines = [
        "| Paper ID / Title | Year | License | Local File | Canonical Source |",
        "| --- | --- | --- | --- | --- |",
    ]
    for p in papers:
        pid = escape_md_cell(p.get("paper_id") or paper_slug(p))
        title = escape_md_cell(p.get("title") or "(untitled)")
        id_title = f"`{pid}` — {title}" if pid else title
        year = escape_md_cell(p.get("year") if p.get("year") not in (None, "") else "—")
        lic = normalize_license(p.get("license"))
        lic_cell = f"`{escape_md_cell(lic)}`" if lic else "_unknown_"
        local_cell = _format_local_file_cell(p, rel_prefix=rel_prefix)
        source_cell = _format_source_cell(p)
        lines.append(f"| {id_title} | {year} | {lic_cell} | {local_cell} | {source_cell} |")
    return "\n".join(lines)


def _render_benchmarks_section(question: dict[str, Any], forgejo_base: str) -> str:
    raw = question.get("linked_benchmarks")
    if raw is None:
        raw = question.get("benchmarks", [])
    if not raw:
        return "_No benchmarks linked yet._"

    base = forgejo_base.rstrip("/")
    lines = [
        "| Benchmark ID | Repository | Notes |",
        "| --- | --- | --- |",
    ]
    entries: list[tuple[str, str, str]] = []
    for item in raw:
        if isinstance(item, str):
            bid = item.strip()
            if not bid:
                continue
            entries.append((bid, f"{base}/{bid}", ""))
        elif isinstance(item, dict):
            bid = str(item.get("benchmark_id") or item.get("id") or "").strip()
            if not bid:
                continue
            repo_url = str(item.get("repo_url") or f"{base}/{bid}").strip()
            notes = str(item.get("notes") or item.get("title") or item.get("description") or "").strip()
            entries.append((bid, repo_url, notes))

    if not entries:
        return "_No benchmarks linked yet._"

    entries.sort(key=lambda e: e[0].lower())
    for bid, repo_url, notes in entries:
        notes_cell = escape_md_cell(notes) if notes else "—"
        lines.append(f"| `{escape_md_cell(bid)}` | [{escape_md_cell(bid)}]({repo_url}) | {notes_cell} |")
    return "\n".join(lines)


def render_papers_index_md(question_id: str, title: str, papers: list[dict[str, Any]]) -> str:
    """Render the complete ``papers/INDEX.md`` document with TOC at top."""
    ordered = sorted(papers, key=lambda p: _sort_key(p, core_first=False))
    total = len(ordered)
    extracted = sum(1 for p in ordered if p.get("storage_mode") == "extracted_fulltext")
    ref_only = total - extracted

    table = _render_paper_table(ordered, rel_prefix="papers/")
    return (
        f"# {question_id} Paper Index — {title}\n\n"
        "## Table of Contents\n\n"
        "- [Summary](#summary)\n"
        "- [Complete Paper Index](#complete-paper-index)\n"
        "- [Licensing Legend](#licensing-legend)\n\n"
        "## Summary\n\n"
        f"- **Total papers indexed:** {total}\n"
        f"- **Local extracted full text (`extracted_fulltext`):** {extracted}\n"
        f"- **Reference only (`reference_only`):** {ref_only}\n"
        "- **Canonical manifest:** [`index.json`](index.json)\n\n"
        "## Complete Paper Index\n\n"
        f"{table}\n\n"
        "## Licensing Legend\n\n"
        "- **`extracted_fulltext`** (`articles/<slug>.md`): Explicitly redistributable license "
        "(`CC-BY*`, `CC-BY-SA*`, `CC0*`, `MIT`, `Apache-2.0`, `public-domain`).\n"
        "- **`reference_only`** (`notes/<slug>.md`): Non-redistributable, restricted, arXiv "
        "non-exclusive, or unknown license. Only metadata, canonical links, and factual notes "
        "are stored locally.\n"
    )


def default_template_path() -> Path | None:
    """Locate templates/question-repo/README.md.tmpl relative to this script."""
    candidate = Path(__file__).resolve().parent.parent / "templates" / "question-repo" / "README.md.tmpl"
    return candidate if candidate.exists() else None


def render_readme(
    repo_dir: Path,
    question_json: Path,
    template_path: Path | None = None,
    inline_limit: int = DEFAULT_INLINE_LIMIT,
    forgejo_base: str = DEFAULT_FORGEJO_BASE,
) -> tuple[Path, Path]:
    """Deterministically regenerate README.md and papers/INDEX.md for a question repo."""
    question = json.loads(question_json.read_text(encoding="utf-8"))
    if not isinstance(question, dict):
        raise ValueError(f"{question_json}: expected a JSON object")

    question_id = str(question.get("question_id") or question.get("id") or repo_dir.name).strip()
    title = str(question.get("title") or question_id).strip()
    status = str(question.get("status") or "open").strip()
    baseline_model = str(question.get("baseline_model") or "TBD").strip()
    statement = str(
        question.get("statement")
        or question.get("motivation")
        or question.get("description")
        or "_Research question statement pending._"
    ).strip()
    ledger_url = str(question.get("ledger_url") or "").strip()
    ledger_line = f"- **Theorycraft Ledger:** {ledger_url}\n" if ledger_url else ""

    manifest_path = repo_dir / "papers" / "index.json"
    papers, _ = load_papers_manifest(manifest_path)

    benchmarks_section = _render_benchmarks_section(question, forgejo_base=forgejo_base)

    ordered_inline = sorted(papers, key=lambda p: _sort_key(p, core_first=True))
    total = len(ordered_inline)
    if total > inline_limit:
        shown = ordered_inline[:inline_limit]
        table = _render_paper_table(shown, rel_prefix="")
        paper_index_section = (
            f"Showing the top **{len(shown)}** of **{total}** indexed papers (core papers first). "
            f"See [`papers/INDEX.md`](papers/INDEX.md) for the complete {total}-paper catalog.\n\n"
            f"{table}\n"
        )
    else:
        table = _render_paper_table(ordered_inline, rel_prefix="")
        paper_index_section = (
            f"All **{total}** indexed papers are listed below (also mirrored in "
            "[`papers/INDEX.md`](papers/INDEX.md)).\n\n"
            f"{table}\n"
        )

    tpl_path = template_path or default_template_path()
    if tpl_path is not None and tpl_path.exists():
        template_text = tpl_path.read_text(encoding="utf-8")
    else:
        template_text = EMBEDDED_README_TEMPLATE

    replacements = {
        "{{QUESTION_ID}}": question_id,
        "{{TITLE}}": title,
        "{{STATUS}}": status,
        "{{BASELINE_MODEL}}": baseline_model,
        "{{LEDGER_LINE}}": ledger_line,
        "{{STATEMENT}}": statement,
        "{{BENCHMARKS_SECTION}}": benchmarks_section,
        "{{PAPER_INDEX_SECTION}}": paper_index_section.rstrip("\n"),
    }
    rendered_readme = template_text
    for placeholder, val in replacements.items():
        rendered_readme = rendered_readme.replace(placeholder, val)
    if not rendered_readme.endswith("\n"):
        rendered_readme += "\n"

    readme_path = repo_dir / "README.md"
    readme_path.write_text(rendered_readme, encoding="utf-8")

    index_md_path = repo_dir / "papers" / "INDEX.md"
    index_md_path.parent.mkdir(parents=True, exist_ok=True)
    index_md_path.write_text(render_papers_index_md(question_id, title, papers), encoding="utf-8")

    return readme_path, index_md_path


class _MarkdownHTMLParser(HTMLParser):
    """Lightweight stdlib HTML-to-Markdown extractor for openly licensed papers."""

    SKIP_TAGS = {"script", "style", "nav", "header", "footer", "noscript", "svg", "math"}

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self._skip_depth = 0
        self._chunks: list[str] = []
        self._in_pre = False
        self._in_code = False

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        t = tag.lower()
        if t in self.SKIP_TAGS:
            self._skip_depth += 1
            return
        if self._skip_depth > 0:
            return
        if t in ("h1", "h2", "h3", "h4", "h5", "h6"):
            level = int(t[1])
            self._chunks.append(f"\n\n{'#' * level} ")
        elif t in ("p", "section", "article", "div", "blockquote"):
            self._chunks.append("\n\n")
        elif t == "br":
            self._chunks.append("\n")
        elif t == "li":
            self._chunks.append("\n- ")
        elif t == "pre":
            self._in_pre = True
            self._chunks.append("\n\n```\n")
        elif t == "code" and not self._in_pre:
            self._in_code = True
            self._chunks.append("`")

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if t in self.SKIP_TAGS:
            if self._skip_depth > 0:
                self._skip_depth -= 1
            return
        if self._skip_depth > 0:
            return
        if t == "pre" and self._in_pre:
            self._in_pre = False
            self._chunks.append("\n```\n\n")
        elif t == "code" and self._in_code and not self._in_pre:
            self._in_code = False
            self._chunks.append("`")
        elif t in ("h1", "h2", "h3", "h4", "h5", "h6", "p"):
            self._chunks.append("\n\n")

    def handle_data(self, data: str) -> None:
        if self._skip_depth > 0:
            return
        if self._in_pre:
            self._chunks.append(data)
        else:
            collapsed = re.sub(r"\s+", " ", data)
            if collapsed:
                self._chunks.append(collapsed)

    def get_markdown(self) -> str:
        raw = "".join(self._chunks)
        lines = [line.rstrip() for line in raw.splitlines()]
        cleaned = "\n".join(lines)
        cleaned = re.sub(r"\n{3,}", "\n\n", cleaned).strip()
        return cleaned


def html_to_markdown(html_text: str) -> str:
    """Convert HTML content into clean, deterministic Markdown."""
    parser = _MarkdownHTMLParser()
    parser.feed(html_text)
    parser.close()
    return parser.get_markdown()


def extract_pdf_text(pdf_bytes: bytes) -> str | None:
    """Extract plain text from PDF bytes using optional pypdf or pdftotext."""
    try:
        import pypdf  # type: ignore[import-not-found]

        reader = pypdf.PdfReader(io.BytesIO(pdf_bytes))
        pages = [(page.extract_text() or "").strip() for page in reader.pages]
        text = "\n\n".join(p for p in pages if p)
        return text.strip() or None
    except Exception:
        pass

    pdftotext = shutil.which("pdftotext")
    if pdftotext:
        with tempfile.NamedTemporaryFile(suffix=".pdf") as tmp_pdf:
            tmp_pdf.write(pdf_bytes)
            tmp_pdf.flush()
            proc = subprocess.run(
                [pdftotext, tmp_pdf.name, "-"],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                return proc.stdout.strip()
    return None


def default_http_get(url: str, timeout: int = 20) -> tuple[bytes, str]:
    """Fetch a URL using stdlib urllib, returning ``(body_bytes, content_type)``."""
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        ctype = resp.headers.get("Content-Type", "")
        return resp.read(), ctype


def detect_arxiv_license(
    arxiv_id: str,
    http_get: Callable[[str, int], tuple[bytes, str]] = default_http_get,
    timeout: int = 20,
) -> str:
    """Query arXiv abstract page to determine the paper's declared license."""
    abs_url = f"https://arxiv.org/abs/{arxiv_id}"
    try:
        body, _ = http_get(abs_url, timeout)
    except Exception:
        return ""
    text = html.unescape(body.decode("utf-8", errors="replace"))
    for pattern in (
        r"https?://creativecommons\.org/licenses/[a-z-]+/\d+(?:\.\d+)?/?",
        r"https?://creativecommons\.org/publicdomain/zero/\d+(?:\.\d+)?/?",
        r"https?://creativecommons\.org/publicdomain/mark/\d+(?:\.\d+)?/?",
        r"https?://arxiv\.org/licenses/[a-z0-9-]+/\d+(?:\.\d+)?/?",
    ):
        m = re.search(pattern, text, re.IGNORECASE)
        if m:
            return normalize_license(m.group(0))
    return ""


def _render_reference_card(paper: dict[str, Any], norm_license: str) -> str:
    pid = str(paper.get("paper_id") or paper_slug(paper))
    title = str(paper.get("title") or pid)
    year = str(paper.get("year") or "unknown")
    authors = paper.get("authors")
    if isinstance(authors, list):
        authors_str = ", ".join(str(a) for a in authors if str(a).strip())
    elif isinstance(authors, str):
        authors_str = authors.strip()
    else:
        authors_str = ""
    url = canonical_url(paper)
    lic_display = norm_license or "unknown (non-redistributable)"
    summary = str(paper.get("summary") or "").strip()

    lines = [
        f"# {title}",
        "",
        "## Reference Card",
        "",
        f"- **Paper ID:** `{pid}`",
        f"- **Year:** {year}",
    ]
    if authors_str:
        lines.append(f"- **Authors:** {authors_str}")
    lines.append(f"- **License:** `{lic_display}`")
    lines.append("- **Storage Mode:** `reference_only` (full text is not committed locally)")
    if url:
        lines.append(f"- **Canonical Source:** {url}")
    lines.extend(["", "## Notes", ""])
    lines.append(summary if summary else "_Add factual research notes and key findings here._")
    lines.append("")
    return "\n".join(lines)


def _render_article_markdown(paper: dict[str, Any], norm_license: str, source_url: str, body_md: str) -> str:
    pid = str(paper.get("paper_id") or paper_slug(paper))
    title = str(paper.get("title") or pid)
    year = str(paper.get("year") or "unknown")
    url = canonical_url(paper) or source_url
    lines = [
        f"# {title}",
        "",
        f"- **Paper ID:** `{pid}`",
        f"- **Year:** {year}",
        f"- **License:** `{norm_license}`",
        "- **Storage Mode:** `extracted_fulltext`",
        f"- **Canonical Source:** {url}",
        f"- **Extracted From:** {source_url}",
        "",
        "---",
        "",
        body_md.strip(),
        "",
    ]
    return "\n".join(lines)


def _download_and_extract_paper(
    paper: dict[str, Any],
    http_get: Callable[[str, int], tuple[bytes, str]],
    timeout: int,
) -> tuple[str, str] | None:
    """Attempt to download and extract clean Markdown for an openly licensed paper.

    Returns ``(extracted_from_url, markdown_body)`` or ``None`` if extraction failed.
    """
    candidates: list[str] = []
    arxiv_id = extract_arxiv_id(paper)
    if arxiv_id:
        candidates.append(f"https://arxiv.org/html/{arxiv_id}")
        candidates.append(f"https://arxiv.org/pdf/{arxiv_id}.pdf")
    for key in ("source_url", "url", "arxiv_url"):
        val = paper.get(key)
        if isinstance(val, str) and val.strip() and val.strip() not in candidates:
            candidates.append(val.strip())

    for url in candidates:
        try:
            body, ctype = http_get(url, timeout)
        except Exception:
            continue
        if not body:
            continue
        low_ctype = ctype.lower()
        low_url = url.lower()
        if "pdf" in low_ctype or low_url.endswith(".pdf") or body.startswith(b"%PDF"):
            extracted = extract_pdf_text(body)
            if extracted:
                return url, extracted
            continue
        text = body.decode("utf-8", errors="replace")
        if "html" in low_ctype or "<html" in text[:1024].lower() or "<body" in text[:2048].lower():
            md = html_to_markdown(text)
            if md:
                return url, md
        else:
            cleaned = text.strip()
            if cleaned:
                return url, cleaned
    return None


def fetch_open_papers(
    repo_dir: Path,
    limit: int | None = None,
    timeout: int = 20,
    dry_run: bool = False,
    http_get: Callable[[str, int], tuple[bytes, str]] = default_http_get,
) -> dict[str, int]:
    """Fetch & extract openly licensed papers locally; keep restricted papers reference_only."""
    manifest_path = repo_dir / "papers" / "index.json"
    papers, wrapper = load_papers_manifest(manifest_path)

    articles_dir = repo_dir / "papers" / "articles"
    notes_dir = repo_dir / "papers" / "notes"

    stats = {
        "total": len(papers),
        "extracted": 0,
        "already_extracted": 0,
        "reference_only": 0,
        "failed": 0,
        "skipped_limit": 0,
    }

    fetch_attempts = 0
    for paper in papers:
        slug = paper_slug(paper)
        norm_license = normalize_license(paper.get("license"))

        if not norm_license:
            arxiv_id = extract_arxiv_id(paper)
            if arxiv_id:
                norm_license = detect_arxiv_license(arxiv_id, http_get=http_get, timeout=timeout)

        if norm_license:
            paper["license"] = norm_license

        if not is_redistributable_license(norm_license):
            paper["storage_mode"] = "reference_only"
            note_rel = f"papers/notes/{slug}.md"
            note_path = notes_dir / f"{slug}.md"
            if not dry_run:
                notes_dir.mkdir(parents=True, exist_ok=True)
                if not note_path.exists():
                    note_path.write_text(_render_reference_card(paper, norm_license), encoding="utf-8")
            paper["local_path"] = note_rel
            stats["reference_only"] += 1
            continue

        article_rel = f"papers/articles/{slug}.md"
        article_path = articles_dir / f"{slug}.md"
        if paper.get("storage_mode") == "extracted_fulltext" and article_path.exists():
            paper["local_path"] = article_rel
            stats["already_extracted"] += 1
            continue

        if limit is not None and fetch_attempts >= limit:
            stats["skipped_limit"] += 1
            continue

        fetch_attempts += 1
        extracted = _download_and_extract_paper(paper, http_get=http_get, timeout=timeout)
        if extracted is None:
            paper["storage_mode"] = "reference_only"
            note_rel = f"papers/notes/{slug}.md"
            note_path = notes_dir / f"{slug}.md"
            if not dry_run:
                notes_dir.mkdir(parents=True, exist_ok=True)
                if not note_path.exists():
                    note_path.write_text(_render_reference_card(paper, norm_license), encoding="utf-8")
            paper["local_path"] = note_rel
            stats["failed"] += 1
            stats["reference_only"] += 1
            continue

        source_url, body_md = extracted
        if not dry_run:
            articles_dir.mkdir(parents=True, exist_ok=True)
            article_path.write_text(
                _render_article_markdown(paper, norm_license, source_url, body_md),
                encoding="utf-8",
            )
        paper["storage_mode"] = "extracted_fulltext"
        paper["local_path"] = article_rel
        stats["extracted"] += 1

    if not dry_run:
        save_papers_manifest(manifest_path, papers, wrapper)
    return stats


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Format Theorycraft per-question repos and extract openly licensed papers."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_render = sub.add_parser(
        "render-readme",
        help="Regenerate README.md (with TOC at top) and papers/INDEX.md from papers/index.json.",
    )
    p_render.add_argument("--repo-dir", required=True, type=Path, help="Path to the question repo directory.")
    p_render.add_argument("--question-json", required=True, type=Path, help="Path to question metadata JSON file.")
    p_render.add_argument("--template", type=Path, default=None, help="Optional custom README.md.tmpl path.")
    p_render.add_argument(
        "--inline-limit",
        type=int,
        default=DEFAULT_INLINE_LIMIT,
        help=f"Max paper rows shown inline in README.md before linking to papers/INDEX.md (default: {DEFAULT_INLINE_LIMIT}).",
    )
    p_render.add_argument(
        "--forgejo-base",
        default=DEFAULT_FORGEJO_BASE,
        help=f"Base URL for standalone benchmark repos (default: {DEFAULT_FORGEJO_BASE}).",
    )

    p_fetch = sub.add_parser(
        "fetch-open-papers",
        help="Download and extract clean Markdown locally ONLY for openly licensed papers.",
    )
    p_fetch.add_argument("--repo-dir", required=True, type=Path, help="Path to the question repo directory.")
    p_fetch.add_argument("--limit", type=int, default=None, help="Max openly licensed papers to fetch in this run.")
    p_fetch.add_argument("--timeout", type=int, default=20, help="HTTP timeout in seconds (default: 20).")
    p_fetch.add_argument("--dry-run", action="store_true", help="Check licenses without writing files.")

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.command == "render-readme":
        readme_path, index_md_path = render_readme(
            repo_dir=args.repo_dir,
            question_json=args.question_json,
            template_path=args.template,
            inline_limit=args.inline_limit,
            forgejo_base=args.forgejo_base,
        )
        print(f"Rendered {readme_path} and {index_md_path}")
        return 0

    if args.command == "fetch-open-papers":
        stats = fetch_open_papers(
            repo_dir=args.repo_dir,
            limit=args.limit,
            timeout=args.timeout,
            dry_run=args.dry_run,
        )
        print(json.dumps(stats, sort_keys=True))
        return 0

    parser.error(f"Unknown command: {args.command}")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
