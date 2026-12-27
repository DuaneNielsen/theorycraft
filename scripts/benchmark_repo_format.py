#!/usr/bin/env python3
"""Deterministic generator and validator for per-benchmark Forgejo repo READMEs.

Subcommands:
  render-readme   Render a canonical benchmark README.md from benchmark.json (+ optional theories dir).
  validate-readme Validate that a benchmark README.md has a TOC at the top and all required sections.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

DEFAULT_FORGEJO_BASE_URL = "https://git.theorycraft.gigamind.io"
DEFAULT_REPO_OWNER = "theorycraft"
DEFAULT_THEORIES_PATH = "theories"

REQUIRED_SECTIONS: tuple[tuple[str, str], ...] = (
    ("What This Benchmark Tests", "what-this-benchmark-tests"),
    ("Scoring & Calibration", "scoring--calibration"),
    ("How to Run", "how-to-run"),
    ("Theory Implementations", "theory-implementations"),
    ("Contributing", "contributing"),
)


def escape_markdown_cell(value: Any) -> str:
    """Escape a value for safe inclusion inside a GitHub-Flavored Markdown table cell."""
    if value is None:
        return "—"
    text = str(value).strip()
    if not text:
        return "—"
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    text = text.replace("\t", " ")
    text = text.replace("|", r"\|")
    text = text.replace("\n", "<br>")
    return text


def _slugify_heading(title: str) -> str:
    """Compute a GitHub/Forgejo-compatible heading anchor slug."""
    slug = title.strip().lower()
    slug = re.sub(r"[^\w\s-]", "", slug)
    slug = slug.replace(" ", "-")
    return slug


def _normalize_heading(title: str) -> str:
    return re.sub(r"\s+", " ", title.strip()).lower()


def _get_field(data: dict[str, Any], *keys: str, nested: str | None = None, default: Any = None) -> Any:
    for key in keys:
        val = data.get(key)
        if val is not None and val != "":
            return val
    if nested and isinstance(data.get(nested), dict):
        sub = data[nested]
        for key in keys:
            val = sub.get(key)
            if val is not None and val != "":
                return val
    return default


def _summarize_readme_file(readme_path: Path) -> str:
    """Extract a short one-line summary from a theory directory's README.md."""
    try:
        lines = readme_path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return ""
    in_fence = False
    for raw in lines:
        stripped = raw.strip()
        if stripped.startswith(("```", "~~~")):
            in_fence = not in_fence
            continue
        if in_fence or not stripped:
            continue
        if stripped.startswith("#"):
            heading = stripped.lstrip("#").strip()
            if heading:
                return heading
            continue
        return stripped
    return ""


def _discover_theories(
    benchmark: dict[str, Any],
    theories_dir: Path | None,
    theories_path: str,
) -> list[dict[str, str]]:
    """Collect and deterministically sort theory implementations from disk and benchmark.json."""
    by_slug: dict[str, dict[str, str]] = {}

    if theories_dir is not None and theories_dir.is_dir():
        for entry in sorted(theories_dir.iterdir(), key=lambda p: p.name):
            if not entry.is_dir():
                continue
            if entry.name.startswith(".") or entry.name == "__pycache__":
                continue
            slug = entry.name
            meta: dict[str, Any] = {}
            for meta_name in ("theory.json", "metadata.json"):
                meta_path = entry / meta_name
                if meta_path.is_file():
                    try:
                        loaded = json.loads(meta_path.read_text(encoding="utf-8"))
                        if isinstance(loaded, dict):
                            meta = loaded
                            break
                    except (OSError, json.JSONDecodeError):
                        pass

            summary = str(meta.get("summary") or meta.get("title") or meta.get("description") or "").strip()
            if not summary:
                readme_path = entry / "README.md"
                if readme_path.is_file():
                    summary = _summarize_readme_file(readme_path)
            if not summary:
                summary = f"Theory implementation `{slug}`"

            by_slug[slug] = {
                "slug": slug,
                "theory_id": str(meta.get("theory_id") or meta.get("id") or "—").strip() or "—",
                "summary": summary,
                "path": f"{theories_path.rstrip('/')}/{slug}/",
                "status": str(meta.get("status") or "implemented").strip() or "implemented",
            }

    inline_theories = benchmark.get("theories")
    if isinstance(inline_theories, list):
        for item in inline_theories:
            if not isinstance(item, dict):
                continue
            slug = str(item.get("slug") or item.get("name") or item.get("id") or "").strip()
            if not slug:
                continue
            existing = by_slug.get(slug, {})
            path_val = str(
                item.get("path")
                or existing.get("path")
                or f"{theories_path.rstrip('/')}/{slug}/"
            ).strip()
            summary = str(
                item.get("summary")
                or item.get("title")
                or item.get("description")
                or existing.get("summary")
                or f"Theory implementation `{slug}`"
            ).strip()
            theory_id = str(
                item.get("theory_id")
                or existing.get("theory_id")
                or "—"
            ).strip() or "—"
            status = str(
                item.get("status")
                or existing.get("status")
                or "implemented"
            ).strip() or "implemented"
            by_slug[slug] = {
                "slug": slug,
                "theory_id": theory_id,
                "summary": summary,
                "path": path_val,
                "status": status,
            }

    return [by_slug[k] for k in sorted(by_slug)]


def _format_questions(
    benchmark: dict[str, Any],
    forgejo_base_url: str,
    repo_owner: str,
) -> list[str]:
    raw_questions = benchmark.get("questions")
    if raw_questions is None and benchmark.get("question"):
        raw_questions = [benchmark["question"]]
    if not isinstance(raw_questions, list) or not raw_questions:
        return [
            "  - _None linked yet (link via Theorycraft `update_research_question` and add question IDs to `benchmark.json`)._"
        ]

    lines: list[str] = []
    for item in raw_questions:
        if isinstance(item, str):
            qid = item.strip()
            if not qid:
                continue
            url = f"{forgejo_base_url}/{repo_owner}/{qid}"
            lines.append(f"  - [{qid}]({url})")
        elif isinstance(item, dict):
            qid = str(item.get("id") or item.get("question_id") or "").strip()
            if not qid:
                continue
            url = str(item.get("url") or f"{forgejo_base_url}/{repo_owner}/{qid}").strip()
            title = str(item.get("title") or "").strip()
            if title:
                lines.append(f"  - [{qid}]({url}) — {title}")
            else:
                lines.append(f"  - [{qid}]({url})")
    if not lines:
        return [
            "  - _None linked yet (link via Theorycraft `update_research_question` and add question IDs to `benchmark.json`)._"
        ]
    return lines


def _format_task_structure(benchmark: dict[str, Any]) -> str:
    explicit = _get_field(benchmark, "task_structure", "dataset", "cases_summary")
    if explicit:
        return str(explicit).strip()
    tasks = benchmark.get("tasks")
    if isinstance(tasks, list) and tasks:
        return f"{len(tasks)} evaluation task(s)/case(s) defined in `benchmark.json`."
    return "See `benchmark.json` and `dataset/` for task items and evaluation cases."


def render_readme(
    benchmark: dict[str, Any],
    theories_dir: Path | None = None,
) -> str:
    """Render a deterministic, canonical per-benchmark README.md string."""
    benchmark_id = str(_get_field(benchmark, "benchmark_id", "id", default="benchmark")).strip()
    title = str(_get_field(benchmark, "title", "name", default=benchmark_id)).strip()
    description = str(
        _get_field(
            benchmark,
            "description",
            default=f"Benchmark evaluation suite for `{benchmark_id}`.",
        )
    ).strip()
    benchmark_type = str(_get_field(benchmark, "type", "domain", default="unspecified")).strip()
    capability = str(
        _get_field(benchmark, "capability", "problem", default=description)
    ).strip()
    task_structure = _format_task_structure(benchmark)

    forgejo_base_url = str(
        _get_field(benchmark, "forgejo_base_url", default=DEFAULT_FORGEJO_BASE_URL)
    ).strip().rstrip("/")
    repo_owner = str(
        _get_field(benchmark, "repo_owner", default=DEFAULT_REPO_OWNER)
    ).strip().strip("/")
    theories_path = str(
        _get_field(benchmark, "theories_path", default=DEFAULT_THEORIES_PATH)
    ).strip().strip("/") or DEFAULT_THEORIES_PATH

    measurement_class = str(
        _get_field(benchmark, "measurement_class", nested="calibration", default="unspecified")
    ).strip()
    official_scorer = str(
        _get_field(benchmark, "official_scorer", "scorer", nested="calibration", default="unspecified")
    ).strip()
    scorer_direction = str(
        _get_field(benchmark, "official_scorer_direction", "direction", nested="calibration", default="higher")
    ).strip()
    metric_definition = str(
        _get_field(
            benchmark,
            "metric_definition",
            "scorer_details",
            nested="calibration",
            default=(
                f"Scored with `{official_scorer}` ({scorer_direction} is better) under "
                f"measurement class `{measurement_class}`."
            ),
        )
    ).strip()
    control_type = str(
        _get_field(benchmark, "control_type", nested="calibration", default="stochastic")
    ).strip()
    baseline_model = str(
        _get_field(benchmark, "baseline_model", nested="calibration", default="TBD")
    ).strip()
    control_band = str(
        _get_field(
            benchmark,
            "control_operating_band",
            "control_band",
            "control_score_range",
            nested="calibration",
            default="TBD (run baseline controls to calibrate)",
        )
    ).strip()
    inference_engine = str(
        _get_field(benchmark, "inference_engine", nested="calibration", default="welch_t")
    ).strip()
    delta_min = _get_field(benchmark, "delta_min", nested="calibration", default="TBD")
    n_req = _get_field(benchmark, "n_req", "N_req", nested="calibration", default="TBD")

    raw_gates = _get_field(benchmark, "validity_gates", nested="calibration", default=None)
    if isinstance(raw_gates, list) and raw_gates:
        validity_gates = [str(g).strip() for g in raw_gates if str(g).strip()]
    elif isinstance(raw_gates, str) and raw_gates.strip():
        validity_gates = [raw_gates.strip()]
    else:
        validity_gates = [
            "Every run must cite a pushed `code_ref` (`repo` + `commit`) reachable by the Theorycraft ledger.",
            "Hidden split items (if present) must not be modified or inspected during theory development.",
        ]

    how_to_run = benchmark.get("how_to_run") if isinstance(benchmark.get("how_to_run"), dict) else {}
    raw_prereqs = how_to_run.get("prerequisites")
    if isinstance(raw_prereqs, list) and raw_prereqs:
        prereq_lines = [f"- {str(p).strip()}" for p in raw_prereqs if str(p).strip()]
    elif isinstance(raw_prereqs, str) and raw_prereqs.strip():
        prereq_lines = [f"- {raw_prereqs.strip()}"]
    else:
        prereq_lines = [
            "- Python 3.10+ (or the runtime specified by this benchmark's runner)",
            "- Theorycraft CLI/API credentials for recording runs",
        ]

    upstream_url = f"{forgejo_base_url}/{repo_owner}/{benchmark_id}"
    setup_cmd = str(
        how_to_run.get("setup_cmd")
        or f"git clone {upstream_url}.git\ncd {benchmark_id}"
    ).strip()
    control_cmd = str(
        how_to_run.get("control_cmd")
        or f"python3 runner.py --benchmark {benchmark_id} --arm control"
    ).strip()
    theory_cmd = str(
        how_to_run.get("theory_cmd")
        or f"python3 runner.py --benchmark {benchmark_id} --arm treatment --theory {theories_path}/<theory-slug>"
    ).strip()
    submit_cmd = str(
        how_to_run.get("submit_cmd")
        or (
            f"python3 runner.py --benchmark {benchmark_id} --arm treatment "
            f"--theory {theories_path}/<theory-slug> --submit"
        )
    ).strip()

    theories = _discover_theories(benchmark, theories_dir, theories_path)
    question_lines = _format_questions(benchmark, forgejo_base_url, repo_owner)

    header_title = f"# {title} (`{benchmark_id}`)" if title != benchmark_id else f"# {benchmark_id}"

    scoring_rows = [
        ("Measurement Class", f"`{measurement_class}`"),
        ("Official Scorer", f"`{official_scorer}` ({scorer_direction} is better)"),
        ("Control Type", f"`{control_type}`"),
        ("Baseline Model", baseline_model),
        ("Control Operating Band", control_band),
        ("Inference Engine", f"`{inference_engine}`"),
        ("Minimum Effect (`delta_min`)", delta_min),
        ("Required Runs (`N_req`)", n_req),
    ]

    lines: list[str] = [
        header_title,
        "",
        "## Table of Contents",
        "",
        "- [What This Benchmark Tests](#what-this-benchmark-tests)",
        "- [Scoring & Calibration](#scoring--calibration)",
        "- [How to Run](#how-to-run)",
        "- [Theory Implementations](#theory-implementations)",
        "- [Contributing (Fork & Pull Request)](#contributing-fork--pull-request)",
        "",
        "## What This Benchmark Tests",
        "",
        description,
        "",
        f"- **Benchmark ID:** `{benchmark_id}`",
        f"- **Domain / Type:** `{benchmark_type}`",
        f"- **Capability / Problem:** {capability}",
        f"- **Task & Dataset Structure:** {task_structure}",
        "- **Research Question(s):**",
        *question_lines,
        "",
        "## Scoring & Calibration",
        "",
        metric_definition,
        "",
        "| Field | Value |",
        "| --- | --- |",
    ]
    for field_name, field_value in scoring_rows:
        lines.append(
            f"| {escape_markdown_cell(field_name)} | {escape_markdown_cell(field_value)} |"
        )

    lines.extend([
        "",
        "### Validity Gates",
        "",
        *[f"- {gate}" for gate in validity_gates],
        "",
        "## How to Run",
        "",
        "### Prerequisites & Environment Setup",
        "",
        *prereq_lines,
        "",
        "```bash",
        setup_cmd,
        "```",
        "",
        "### Running the Control Baseline",
        "",
        "```bash",
        control_cmd,
        "```",
        "",
        "### Running a Theory Implementation",
        "",
        "```bash",
        theory_cmd,
        "```",
        "",
        "### Recording & Submitting Runs to Theorycraft",
        "",
        "```bash",
        submit_cmd,
        "```",
        "",
        (
            f"> **Certification Note:** Merging a Git Pull Request into `{repo_owner}/{benchmark_id}` "
            "shares your implementation in the benchmark repository, but it does **not** certify your "
            "Theorycraft ledger runs. Benchmark certification is a separate benchmark-owner ledger flag "
            "(`certify_run`) granted after independent reproduction."
        ),
        "",
        "## Theory Implementations",
        "",
        (
            f"Theory implementations live under `{theories_path}/<theory-slug>/`. "
            "Each directory should include a short `README.md` (and optional `theory.json`) describing the method."
        ),
        "",
        "| Theory Slug | Theory ID | Summary | Path | Status |",
        "| --- | --- | --- | --- | --- |",
    ])

    if theories:
        for t in theories:
            lines.append(
                "| "
                + " | ".join(
                    [
                        escape_markdown_cell(t["slug"]),
                        escape_markdown_cell(t["theory_id"]),
                        escape_markdown_cell(t["summary"]),
                        escape_markdown_cell(t["path"]),
                        escape_markdown_cell(t["status"]),
                    ]
                )
                + " |"
            )
    else:
        lines.append("| — | — | _No theory implementations recorded yet._ | — | — |")

    lines.extend([
        "",
        "## Contributing (Fork & Pull Request)",
        "",
        f"1. **Fork** [{repo_owner}/{benchmark_id}]({upstream_url}) to `<your-username>/{benchmark_id}`.",
        (
            f"2. **Add your theory implementation** under `{theories_path}/<theory-slug>/` and update the "
            "Theory Implementations table (or regenerate `README.md` with "
            "`scripts/benchmark_repo_format.py render-readme`)."
        ),
        (
            "3. **Run both the control baseline and your theory** using the commands in "
            "[How to Run](#how-to-run), and submit your runs to Theorycraft citing your pushed commit SHA."
        ),
        (
            f"4. **Open a Pull Request** from `<your-username>/{benchmark_id}` back to "
            f"`{repo_owner}/{benchmark_id}` with a summary of the method and links to your Theorycraft runs."
        ),
        "",
    ])

    return "\n".join(lines)


def _parse_markdown_sections(text: str) -> tuple[list[tuple[int, str, int]], dict[int, str]]:
    """Return headings as (level, title, line_index) and body text per heading index, ignoring code fences."""
    lines = text.splitlines()
    headings: list[tuple[int, str, int]] = []
    in_fence = False
    fence_char = ""

    for idx, line in enumerate(lines):
        stripped = line.lstrip()
        fence_match = re.match(r"^(```+|~~~+)", stripped)
        if fence_match:
            marker = fence_match.group(1)[0]
            if not in_fence:
                in_fence = True
                fence_char = marker
            elif marker == fence_char:
                in_fence = False
                fence_char = ""
            continue
        if in_fence:
            continue
        heading_match = re.match(r"^(#{1,6})\s+(.+?)\s*#*\s*$", line)
        if heading_match:
            level = len(heading_match.group(1))
            title = heading_match.group(2).strip()
            headings.append((level, title, idx))

    bodies: dict[int, str] = {}
    for pos, (level, _title, start_idx) in enumerate(headings):
        end_idx = len(lines)
        for next_level, _next_title, next_line_idx in headings[pos + 1 :]:
            if next_level <= level:
                end_idx = next_line_idx
                break
        bodies[pos] = "\n".join(lines[start_idx + 1 : end_idx]).strip()

    return headings, bodies


def _section_matches(heading_title: str, required_title: str) -> bool:
    norm_heading = _normalize_heading(heading_title)
    norm_req = _normalize_heading(required_title)
    if norm_heading == norm_req:
        return True
    if norm_req == "contributing" and (
        norm_heading.startswith("contributing ") or norm_heading.startswith("contributing:")
    ):
        return True
    return False


def validate_readme_text(text: str) -> list[str]:
    """Validate a benchmark README.md string. Returns a list of human-readable error strings."""
    errors: list[str] = []
    if not text or not text.strip():
        return ["README.md is empty."]

    headings, bodies = _parse_markdown_sections(text)
    h1s = [h for h in headings if h[0] == 1]
    if not h1s:
        errors.append("Missing top-level H1 title (`# <Benchmark Title>`).")

    h2_entries: list[tuple[int, str]] = [
        (pos, title) for pos, (level, title, _line_idx) in enumerate(headings) if level == 2
    ]

    if not h2_entries:
        errors.append("Missing required H2 sections (including `## Table of Contents` at the top).")
        return errors

    toc_positions = [
        (h2_idx, pos, title)
        for h2_idx, (pos, title) in enumerate(h2_entries)
        if _normalize_heading(title) in ("table of contents", "contents")
    ]
    toc_body = ""
    if not toc_positions:
        errors.append("Missing `## Table of Contents` section at the top of README.md.")
    else:
        first_toc_h2_idx, first_toc_pos, _ = toc_positions[0]
        toc_body = bodies.get(first_toc_pos, "")
        if first_toc_h2_idx != 0:
            errors.append(
                "`## Table of Contents` must be the first `##` section at the top of README.md "
                f"(found `## {h2_entries[0][1]}` before it)."
            )
        if not re.search(r"\[[^\]]+\]\(#[^)]+\)", toc_body):
            errors.append("`## Table of Contents` must contain markdown anchor links (`[...](#...)`).")

    toc_anchors = {
        m.group(1).strip().lower()
        for m in re.finditer(r"\[[^\]]+\]\(#([^)]+)\)", toc_body)
    }

    for req_title, _default_anchor in REQUIRED_SECTIONS:
        matched = [
            (pos, title)
            for pos, title in h2_entries
            if _section_matches(title, req_title)
        ]
        if not matched:
            errors.append(f"Missing required section: `## {req_title}`.")
            continue
        pos, actual_title = matched[0]
        body = bodies.get(pos, "")
        if not body:
            errors.append(f"Required section `## {actual_title}` must not be empty.")
        if toc_positions:
            expected_slug = _slugify_heading(actual_title)
            if expected_slug not in toc_anchors:
                errors.append(
                    f"`## Table of Contents` is missing a link to `#{expected_slug}` "
                    f"(for section `## {actual_title}`)."
                )

    return errors


def validate_readme_file(path: Path) -> list[str]:
    if not path.is_file():
        return [f"README file not found: {path}"]
    return validate_readme_text(path.read_text(encoding="utf-8"))


def _cmd_render_readme(args: argparse.Namespace) -> int:
    bench_path = Path(args.benchmark_json)
    if not bench_path.is_file():
        print(f"error: benchmark JSON file not found: {bench_path}", file=sys.stderr)
        return 1
    try:
        benchmark = json.loads(bench_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        print(f"error: failed to parse {bench_path}: {exc}", file=sys.stderr)
        return 1
    if not isinstance(benchmark, dict):
        print(f"error: {bench_path} must contain a JSON object", file=sys.stderr)
        return 1

    theories_dir = Path(args.theories_dir) if args.theories_dir else None
    rendered = render_readme(benchmark, theories_dir=theories_dir)

    if args.output:
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)
    return 0


def _cmd_validate_readme(args: argparse.Namespace) -> int:
    readme_path = Path(args.path)
    errors = validate_readme_file(readme_path)
    if errors:
        print(f"INVALID benchmark README: {readme_path}", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1
    print(f"OK: {readme_path} matches canonical benchmark README format.")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="benchmark_repo_format.py",
        description="Render and validate canonical per-benchmark Forgejo repo README.md files.",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    p_render = subparsers.add_parser(
        "render-readme",
        help="Render a canonical benchmark README.md from benchmark.json.",
    )
    p_render.add_argument(
        "--benchmark-json",
        required=True,
        help="Path to benchmark.json metadata file.",
    )
    p_render.add_argument(
        "--theories-dir",
        default=None,
        help="Optional path to theories/ directory to scan for implementations.",
    )
    p_render.add_argument(
        "--output",
        default=None,
        help="Optional output file path (defaults to stdout).",
    )
    p_render.set_defaults(func=_cmd_render_readme)

    p_validate = subparsers.add_parser(
        "validate-readme",
        help="Validate that a benchmark README.md has a TOC at the top and all required sections.",
    )
    p_validate.add_argument(
        "path",
        help="Path to the README.md file to validate.",
    )
    p_validate.set_defaults(func=_cmd_validate_readme)

    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
