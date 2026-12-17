"""Unit tests for scripts/question_repo_format.py and templates/question-repo/."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import question_repo_format as qrf  # noqa: E402


class LicenseGateTests(unittest.TestCase):
    def test_redistributable_licenses_allowed(self) -> None:
        allowed = [
            "CC-BY",
            "CC-BY-4.0",
            "cc-by-3.0",
            "CC-BY-SA",
            "CC-BY-SA-4.0",
            "CC0",
            "CC0-1.0",
            "MIT",
            "Apache-2.0",
            "public-domain",
            "Public Domain",
            "http://creativecommons.org/licenses/by/4.0/",
            "https://creativecommons.org/licenses/by-sa/4.0/",
            "http://creativecommons.org/publicdomain/zero/1.0/",
        ]
        for lic in allowed:
            with self.subTest(license=lic):
                self.assertTrue(qrf.is_redistributable_license(lic), f"expected allowed: {lic}")

    def test_restricted_and_empty_licenses_rejected(self) -> None:
        rejected = [
            "",
            None,
            "unknown",
            "arxiv-nonexclusive",
            "http://arxiv.org/licenses/nonexclusive-distrib/1.0/",
            "arXiv.org perpetual, non-exclusive license",
            "all-rights-reserved",
            "All Rights Reserved",
            "proprietary",
            "CC-BY-NC-4.0",
            "CC-BY-NC-SA-4.0",
            "CC-BY-ND-4.0",
            "https://creativecommons.org/licenses/by-nc-nd/4.0/",
        ]
        for lic in rejected:
            with self.subTest(license=lic):
                self.assertFalse(qrf.is_redistributable_license(lic), f"expected rejected: {lic}")


class RenderReadmeTests(unittest.TestCase):
    def _sample_question(self) -> dict:
        return {
            "question_id": "Q4",
            "title": "Prompt & Tool-Mediated Lift | Multi-Step Reasoning",
            "status": "open",
            "baseline_model": "claude-sonnet-5",
            "statement": "Measure whether structured retrieval improves multi-step reasoning.",
            "linked_benchmarks": [
                {"benchmark_id": "bench-alpha", "notes": "Primary | multi-hop\nreasoning suite"},
                "bench-beta",
            ],
        }

    def test_toc_at_top_benchmarks_escaping_and_determinism(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo_dir = Path(td)
            q_json = repo_dir / "question.json"
            q_json.write_text(json.dumps(self._sample_question()), encoding="utf-8")

            papers_dir = repo_dir / "papers"
            papers_dir.mkdir()
            (papers_dir / "index.json").write_text(
                json.dumps(
                    {
                        "question_id": "Q4",
                        "papers": [
                            {
                                "paper_id": "2401.00001",
                                "title": "Open Paper | With Pipe\nAnd Newline",
                                "year": 2024,
                                "license": "CC-BY-4.0",
                                "storage_mode": "extracted_fulltext",
                                "local_path": "papers/articles/2401.00001.md",
                                "url": "https://arxiv.org/abs/2401.00001",
                            },
                            {
                                "paper_id": "2312.99999",
                                "title": "Restricted Paper",
                                "year": 2023,
                                "license": "arxiv-nonexclusive",
                                "storage_mode": "reference_only",
                                "local_path": "papers/notes/2312.99999.md",
                                "url": "https://arxiv.org/abs/2312.99999",
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )

            readme_path, index_md_path = qrf.render_readme(repo_dir, q_json)
            readme_first = readme_path.read_text(encoding="utf-8")
            index_first = index_md_path.read_text(encoding="utf-8")

            # TOC must appear right at the top before Question & Motivation.
            toc_pos = readme_first.index("## Table of Contents")
            q_pos = readme_first.index("## Question & Motivation")
            self.assertLess(toc_pos, q_pos)
            self.assertLess(toc_pos, 120)

            for heading in (
                "[Question & Motivation](#question--motivation)",
                "[Linked Benchmarks](#linked-benchmarks)",
                "[Paper Index](#paper-index)",
                "[Local Paper Storage & Licensing](#local-paper-storage--licensing)",
                "[Contributing (Fork & Pull Request)](#contributing-fork--pull-request)",
            ):
                self.assertIn(heading, readme_first)

            # Standalone benchmark repo links.
            self.assertIn("https://git.theorycraft.gigamind.io/theorycraft/bench-alpha", readme_first)
            self.assertIn("https://git.theorycraft.gigamind.io/theorycraft/bench-beta", readme_first)

            # Clean markdown table escaping (pipes escaped, newlines collapsed).
            self.assertIn("Open Paper \\| With Pipe And Newline", readme_first)
            self.assertIn("Primary \\| multi-hop reasoning suite", readme_first)

            # papers/INDEX.md also starts with TOC and uses relative links from papers/.
            self.assertLess(index_first.index("## Table of Contents"), index_first.index("## Summary"))
            self.assertIn("[Full text](articles/2401.00001.md)", index_first)
            self.assertIn("[Notes](notes/2312.99999.md)", index_first)

            # Deterministic on repeated runs.
            qrf.render_readme(repo_dir, q_json)
            self.assertEqual(readme_first, readme_path.read_text(encoding="utf-8"))
            self.assertEqual(index_first, index_md_path.read_text(encoding="utf-8"))

    def test_large_pool_truncates_inline_and_links_full_index(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo_dir = Path(td)
            q_json = repo_dir / "question.json"
            q_json.write_text(json.dumps(self._sample_question()), encoding="utf-8")

            papers = [
                {
                    "paper_id": f"2401.{i:05d}",
                    "title": f"Paper Number {i}",
                    "year": 2024,
                    "license": "CC-BY-4.0",
                    "core": i == 7,
                }
                for i in range(1, 12)
            ]
            (repo_dir / "papers").mkdir()
            (repo_dir / "papers" / "index.json").write_text(json.dumps({"papers": papers}), encoding="utf-8")

            readme_path, index_md_path = qrf.render_readme(repo_dir, q_json, inline_limit=3)
            readme = readme_path.read_text(encoding="utf-8")
            index_md = index_md_path.read_text(encoding="utf-8")

            self.assertIn("Showing the top **3** of **11** indexed papers", readme)
            self.assertIn("[`papers/INDEX.md`](papers/INDEX.md)", readme)
            # Core paper #7 must be prioritized inline.
            self.assertIn("`2401.00007`", readme)
            # Full index must contain all 11 papers.
            for i in range(1, 12):
                self.assertIn(f"`2401.{i:05d}`", index_md)


class FetchOpenPapersTests(unittest.TestCase):
    def test_license_gate_extracts_cc_by_and_keeps_restricted_reference_only(self) -> None:
        requested_urls: list[str] = []

        def fake_http_get(url: str, timeout: int) -> tuple[bytes, str]:
            requested_urls.append(url)
            if url == "https://arxiv.org/html/2401.11111":
                html_doc = (
                    "<html><body><h1>Open Paper Title</h1>"
                    "<p>Clean extracted paragraph for testing.</p></body></html>"
                )
                return html_doc.encode("utf-8"), "text/html; charset=utf-8"
            if url == "https://arxiv.org/abs/2401.22222":
                abs_html = (
                    '<a href="http://arxiv.org/licenses/nonexclusive-distrib/1.0/">'
                    "arXiv.org perpetual, non-exclusive license</a>"
                )
                return abs_html.encode("utf-8"), "text/html; charset=utf-8"
            raise AssertionError(f"Unexpected download URL: {url}")

        with tempfile.TemporaryDirectory() as td:
            repo_dir = Path(td)
            manifest_path = repo_dir / "papers" / "index.json"
            manifest_path.parent.mkdir(parents=True)
            manifest_path.write_text(
                json.dumps(
                    {
                        "question_id": "Q9",
                        "papers": [
                            {
                                "paper_id": "2401.11111",
                                "title": "Open CC-BY Paper",
                                "year": 2024,
                                "license": "CC-BY-4.0",
                                "url": "https://arxiv.org/abs/2401.11111",
                            },
                            {
                                "paper_id": "2401.22222",
                                "title": "Detected Non-Exclusive Paper",
                                "year": 2024,
                                "license": "",
                                "url": "https://arxiv.org/abs/2401.22222",
                            },
                            {
                                "paper_id": "closed-001",
                                "title": "All Rights Reserved Paper",
                                "year": 2023,
                                "license": "all-rights-reserved",
                                "url": "https://example.org/closed-001",
                            },
                            {
                                "paper_id": "unknown-002",
                                "title": "Empty License Paper",
                                "year": 2022,
                                "license": "",
                                "url": "https://example.org/unknown-002",
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )

            stats = qrf.fetch_open_papers(repo_dir, http_get=fake_http_get)
            self.assertEqual(stats["extracted"], 1)
            self.assertEqual(stats["reference_only"], 3)

            # Restricted papers must NEVER have their full text fetched.
            self.assertNotIn("https://arxiv.org/html/2401.22222", requested_urls)
            self.assertNotIn("https://example.org/closed-001", requested_urls)
            self.assertNotIn("https://example.org/unknown-002", requested_urls)

            # Open paper extracted under papers/articles/.
            open_article = repo_dir / "papers" / "articles" / "2401.11111.md"
            self.assertTrue(open_article.exists())
            article_text = open_article.read_text(encoding="utf-8")
            self.assertIn("Clean extracted paragraph for testing.", article_text)
            self.assertIn("`CC-BY-4.0`", article_text)

            # Restricted papers must NOT exist in papers/articles/ and must have notes cards.
            for slug in ("2401.22222", "closed-001", "unknown-002"):
                self.assertFalse((repo_dir / "papers" / "articles" / f"{slug}.md").exists())
                self.assertTrue((repo_dir / "papers" / "notes" / f"{slug}.md").exists())

            updated = json.loads(manifest_path.read_text(encoding="utf-8"))
            by_id = {p["paper_id"]: p for p in updated["papers"]}
            self.assertEqual(by_id["2401.11111"]["storage_mode"], "extracted_fulltext")
            self.assertEqual(by_id["2401.11111"]["local_path"], "papers/articles/2401.11111.md")

            self.assertEqual(by_id["2401.22222"]["license"], "arxiv-nonexclusive")
            self.assertEqual(by_id["2401.22222"]["storage_mode"], "reference_only")
            self.assertEqual(by_id["2401.22222"]["local_path"], "papers/notes/2401.22222.md")

            self.assertEqual(by_id["closed-001"]["storage_mode"], "reference_only")
            self.assertEqual(by_id["unknown-002"]["storage_mode"], "reference_only")


if __name__ == "__main__":
    unittest.main()
