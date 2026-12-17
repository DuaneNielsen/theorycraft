"""Unit tests for scripts/benchmark_repo_format.py and templates/benchmark-repo/.

Run:
  python3 -m unittest -v tests/test_benchmark_repo_format.py
  pytest -v tests/test_benchmark_repo_format.py
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = REPO_ROOT / "scripts"
SCRIPT_PATH = SCRIPTS_DIR / "benchmark_repo_format.py"
TEMPLATE_README = REPO_ROOT / "templates" / "benchmark-repo" / "README.md.tmpl"
TEMPLATE_LAYOUT = REPO_ROOT / "templates" / "benchmark-repo" / "LAYOUT.md"

sys.path.insert(0, str(SCRIPTS_DIR))
import benchmark_repo_format as brf  # noqa: E402


def _sample_benchmark() -> dict:
    return {
        "benchmark_id": "sql-plan-opt",
        "title": "SQL Query Plan Optimization",
        "type": "continuous_optimization",
        "description": "Evaluates whether a candidate optimizer reduces analytical query latency without changing result sets.",
        "capability": "Relational query plan rewriting and join ordering.",
        "task_structure": "40 analytical SQL queries across 4 schema tiers (25 public, 15 hidden).",
        "questions": [
            {"id": "Q12", "title": "Can static rewrite rules beat cost-based planners?"},
            "Q14",
        ],
        "measurement_class": "continuous",
        "official_scorer": "speedup_eval",
        "official_scorer_direction": "higher",
        "metric_definition": "Geometric mean speedup over the reference planner across all hidden queries.",
        "control_type": "deterministic",
        "baseline_model": "reference-planner-v1",
        "control_operating_band": "1.00x (deterministic reference)",
        "inference_engine": "hodges_lehmann_1sample",
        "delta_min": "0.15x",
        "n_req": "5 (quick_screening)",
        "validity_gates": [
            "100% result-set equivalence against reference output.",
            "No query timeout (> 30s) on any evaluation item.",
        ],
        "how_to_run": {
            "prerequisites": ["Python 3.12+", "DuckDB 1.1+"],
            "setup_cmd": "python3 -m venv .venv && .venv/bin/pip install -r requirements.txt",
            "control_cmd": ".venv/bin/python runner.py --arm control",
            "theory_cmd": ".venv/bin/python runner.py --arm treatment --theory theories/<theory-slug>",
            "submit_cmd": ".venv/bin/python runner.py --arm treatment --theory theories/<theory-slug> --submit",
        },
    }


class TestBenchmarkRepoFormat(unittest.TestCase):
    def test_template_files_exist_and_readme_template_is_valid(self) -> None:
        self.assertTrue(TEMPLATE_README.is_file(), f"Missing {TEMPLATE_README}")
        self.assertTrue(TEMPLATE_LAYOUT.is_file(), f"Missing {TEMPLATE_LAYOUT}")
        errors = brf.validate_readme_file(TEMPLATE_README)
        self.assertEqual(errors, [], f"Template README failed validation: {errors}")

    def test_render_full_benchmark_with_theories_dir_is_valid_and_deterministic(self) -> None:
        bench = _sample_benchmark()
        with tempfile.TemporaryDirectory() as tmp:
            theories_dir = Path(tmp) / "theories"
            # Directory with theory.json
            t_b = theories_dir / "z-bushy-joins"
            t_b.mkdir(parents=True)
            (t_b / "theory.json").write_text(
                json.dumps(
                    {
                        "theory_id": "TH-009",
                        "summary": "Enable bushy join enumeration for star schemas.",
                        "status": "evaluated",
                    }
                ),
                encoding="utf-8",
            )
            # Directory with README.md only
            t_a = theories_dir / "a-predicate-pushdown"
            t_a.mkdir(parents=True)
            (t_a / "README.md").write_text(
                "# Aggressive Predicate Pushdown\n\nPushes filters below outer joins.\n",
                encoding="utf-8",
            )
            # Hidden directory should be ignored
            (theories_dir / ".hidden").mkdir()

            rendered_1 = brf.render_readme(bench, theories_dir=theories_dir)
            rendered_2 = brf.render_readme(bench, theories_dir=theories_dir)
            self.assertEqual(rendered_1, rendered_2)

            errors = brf.validate_readme_text(rendered_1)
            self.assertEqual(errors, [], f"Rendered README failed validation: {errors}")

            # TOC appears before first content section
            self.assertLess(
                rendered_1.index("## Table of Contents"),
                rendered_1.index("## What This Benchmark Tests"),
            )
            # Question links point to Forgejo
            self.assertIn("https://git.theorycraft.gigamind.io/theorycraft/Q12", rendered_1)
            self.assertIn("https://git.theorycraft.gigamind.io/theorycraft/Q14", rendered_1)
            # Certification note is present
            self.assertIn("certify_run", rendered_1)
            self.assertIn("not** certify", rendered_1)
            # Theories are sorted deterministically and hidden dirs are excluded
            self.assertIn("a-predicate-pushdown", rendered_1)
            self.assertIn("z-bushy-joins", rendered_1)
            self.assertNotIn(".hidden", rendered_1)
            self.assertLess(
                rendered_1.index("a-predicate-pushdown"),
                rendered_1.index("z-bushy-joins"),
            )

    def test_render_minimal_fixture_benchmark_passes_validation(self) -> None:
        fixture = REPO_ROOT / "tests" / "fixtures" / "toy_research" / "benchmark.json"
        bench = json.loads(fixture.read_text(encoding="utf-8"))
        rendered = brf.render_readme(bench)
        errors = brf.validate_readme_text(rendered)
        self.assertEqual(errors, [], f"Minimal fixture README failed validation: {errors}")
        self.assertIn("6 evaluation task(s)/case(s)", rendered)

    def test_validate_rejects_missing_toc(self) -> None:
        rendered = brf.render_readme(_sample_benchmark())
        no_toc = rendered.replace(
            "## Table of Contents\n\n"
            "- [What This Benchmark Tests](#what-this-benchmark-tests)\n"
            "- [Scoring & Calibration](#scoring--calibration)\n"
            "- [How to Run](#how-to-run)\n"
            "- [Theory Implementations](#theory-implementations)\n"
            "- [Contributing (Fork & Pull Request)](#contributing-fork--pull-request)\n\n",
            "",
        )
        errors = brf.validate_readme_text(no_toc)
        self.assertTrue(any("Table of Contents" in e for e in errors), errors)

    def test_validate_rejects_toc_not_at_top(self) -> None:
        bad_readme = """# Sample Benchmark

## What This Benchmark Tests

Tests something useful.

## Table of Contents

- [What This Benchmark Tests](#what-this-benchmark-tests)
- [Scoring & Calibration](#scoring--calibration)
- [How to Run](#how-to-run)
- [Theory Implementations](#theory-implementations)
- [Contributing](#contributing)

## Scoring & Calibration

Metric details.

## How to Run

Run instructions.

## Theory Implementations

Theories list.

## Contributing

Fork and open a PR.
"""
        errors = brf.validate_readme_text(bad_readme)
        self.assertTrue(
            any("first `##` section at the top" in e for e in errors),
            f"Expected TOC-at-top error, got: {errors}",
        )

    def test_validate_rejects_each_missing_required_section(self) -> None:
        base_sections = [
            ("What This Benchmark Tests", "Description of benchmark."),
            ("Scoring & Calibration", "Scorer and calibration band."),
            ("How to Run", "```bash\n# comment inside code block\npython3 run.py\n```"),
            ("Theory Implementations", "See `theories/`. "),
            ("Contributing (Fork & Pull Request)", "Fork and submit a PR."),
        ]

        for missing_idx, (missing_title, _) in enumerate(base_sections):
            kept = [s for i, s in enumerate(base_sections) if i != missing_idx]
            toc_lines = [
                f"- [{title}](#{brf._slugify_heading(title)})"
                for title, _ in kept
            ]
            parts = ["# Test Benchmark", "", "## Table of Contents", "", *toc_lines, ""]
            for title, body in kept:
                parts.extend([f"## {title}", "", body, ""])
            doc = "\n".join(parts)

            errors = brf.validate_readme_text(doc)
            expected_name = "Contributing" if missing_title.startswith("Contributing") else missing_title
            self.assertTrue(
                any(f"Missing required section: `## {expected_name}`" in e for e in errors),
                f"Expected missing section error for {expected_name}, got: {errors}",
            )

    def test_validate_rejects_empty_required_section(self) -> None:
        doc = """# Empty Section Test

## Table of Contents

- [What This Benchmark Tests](#what-this-benchmark-tests)
- [Scoring & Calibration](#scoring--calibration)
- [How to Run](#how-to-run)
- [Theory Implementations](#theory-implementations)
- [Contributing](#contributing)

## What This Benchmark Tests

## Scoring & Calibration

Details.

## How to Run

Details.

## Theory Implementations

Details.

## Contributing

Details.
"""
        errors = brf.validate_readme_text(doc)
        self.assertTrue(any("must not be empty" in e for e in errors), errors)

    def test_markdown_table_escaping(self) -> None:
        self.assertEqual(brf.escape_markdown_cell(None), "—")
        self.assertEqual(brf.escape_markdown_cell("   "), "—")
        self.assertEqual(brf.escape_markdown_cell("a | b | c"), r"a \| b \| c")
        self.assertEqual(brf.escape_markdown_cell("line1\nline2\r\nline3"), "line1<br>line2<br>line3")

        bench = _sample_benchmark()
        bench["control_operating_band"] = "0.40 | 0.60\n(90% CI)"
        bench["theories"] = [
            {
                "slug": "pipe-test",
                "theory_id": "TH-1|2",
                "summary": "Uses A | B\nwith fallback",
                "status": "tested | verified",
            }
        ]
        rendered = brf.render_readme(bench)
        self.assertIn(r"0.40 \| 0.60<br>(90% CI)", rendered)
        self.assertIn(r"Uses A \| B<br>with fallback", rendered)
        self.assertIn(r"TH-1\|2", rendered)
        self.assertIn(r"tested \| verified", rendered)

        # Verify no unescaped pipe breaks the 5-column theory table row
        for line in rendered.splitlines():
            if "pipe-test" in line:
                # Count unescaped pipes: should be 6 (start + 4 inner + end)
                unescaped = len([m for m in line.replace(r"\|", "").split("|")]) - 1
                self.assertEqual(unescaped, 6, f"Broken table row: {line}")

    def test_cli_render_and_validate_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            bench_file = tmp_path / "benchmark.json"
            bench_file.write_text(json.dumps(_sample_benchmark()), encoding="utf-8")
            out_readme = tmp_path / "README.md"

            res_render = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH),
                    "render-readme",
                    "--benchmark-json",
                    str(bench_file),
                    "--output",
                    str(out_readme),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_render.returncode, 0, res_render.stderr)
            self.assertTrue(out_readme.is_file())

            res_valid = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "validate-readme", str(out_readme)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_valid.returncode, 0, res_valid.stderr)

            bad_readme = tmp_path / "BAD.md"
            bad_readme.write_text("# Broken\n\nNo TOC or sections.\n", encoding="utf-8")
            res_invalid = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "validate-readme", str(bad_readme)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(res_invalid.returncode, 0)
            self.assertIn("INVALID", res_invalid.stderr)


if __name__ == "__main__":
    unittest.main()
