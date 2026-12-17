# Question Repository Layout (`theorycraft/Q<n>`)

## Table of Contents

- [Repository Model](#repository-model)
- [Directory Layout](#directory-layout)
- [Manifest Schema (`papers/index.json`)](#manifest-schema-papersindexjson)
- [Licensing & Local Storage Policy](#licensing--local-storage-policy)
- [Regenerating Views & Fetching Open Papers](#regenerating-views--fetching-open-papers)

## Repository Model

Every Theorycraft research question has **one dedicated Forgejo repository** at:

- Canonical repository: `https://git.theorycraft.gigamind.io/theorycraft/Q<n>`
- Contributor fork: `https://git.theorycraft.gigamind.io/<username>/Q<n>`

Do **not** combine multiple questions into a single per-user monorepo. Contributors fork the question repo they are working on, commit literature updates or research notes on their fork, and open a Pull Request back to `theorycraft/Q<n>`.

Linked benchmarks live in their own standalone repositories at:

- `https://git.theorycraft.gigamind.io/theorycraft/<benchmark-id>`

## Directory Layout

```text
Q<n>/
├── README.md                  # Generated from README.md.tmpl + papers/index.json (TOC at top)
├── question.json              # Optional local snapshot of question metadata for deterministic renders
└── papers/
    ├── index.json             # Canonical metadata manifest
    ├── INDEX.md               # Complete markdown paper index table (TOC at top)
    ├── articles/              # Extracted markdown full text (openly licensed papers ONLY)
    │   └── <slug>.md
    └── notes/                 # Reference cards & factual notes (non-redistributable papers)
        └── <slug>.md
```

## Manifest Schema (`papers/index.json`)

`papers/index.json` may be either a top-level JSON object with a `"papers"` array (preferred) or a bare JSON array of paper records:

```json
{
  "question_id": "Q4",
  "papers": [
    {
      "paper_id": "2401.12345",
      "title": "Example Openly Licensed Paper",
      "year": 2024,
      "authors": ["A. Researcher", "B. Collaborator"],
      "url": "https://arxiv.org/abs/2401.12345",
      "arxiv_id": "2401.12345",
      "license": "CC-BY-4.0",
      "storage_mode": "extracted_fulltext",
      "local_path": "papers/articles/2401.12345.md",
      "core": true,
      "summary": "Short factual summary of the method and findings."
    }
  ]
}
```

Key fields:

| Field | Type | Description |
| --- | --- | --- |
| `paper_id` | string | Stable unique identifier (e.g. arXiv ID, DOI, or short slug). |
| `title` | string | Paper title. |
| `year` | integer/string | Publication or preprint year. |
| `url` / `arxiv_url` | string | Canonical source URL. |
| `license` | string | Normalized license identifier (e.g. `CC-BY-4.0`, `CC0-1.0`, `MIT`, `Apache-2.0`, `arxiv-nonexclusive`, `all-rights-reserved`, or empty if unknown). |
| `storage_mode` | string | Either `extracted_fulltext` (openly licensed local markdown) or `reference_only` (metadata + notes only). |
| `local_path` | string | Repo-relative path (`papers/articles/<slug>.md` or `papers/notes/<slug>.md`). |
| `core` | boolean | Optional flag prioritizing the paper in the inline `README.md` preview table for large pools. |
| `summary` | string | Optional concise factual summary stored on reference cards. |

## Licensing & Local Storage Policy

1. **Redistributable / Openly Licensed (`extracted_fulltext`):**
   - Allowed licenses: `CC-BY`, `CC-BY-4.0`, `CC-BY-3.0`, `CC-BY-2.0`, `CC-BY-SA`, `CC-BY-SA-4.0`, `CC-BY-SA-3.0`, `CC0`, `CC0-1.0`, `MIT`, `Apache-2.0`, `public-domain`.
   - Download the source (e.g., arXiv HTML or open PDF/text), extract clean Markdown + bibliographic header, and commit to `papers/articles/<slug>.md`.
2. **Non-Redistributable / Restricted / Unknown (`reference_only`):**
   - Includes `arxiv-nonexclusive`, `all-rights-reserved`, `CC-BY-NC*`, `CC-BY-ND*`, and missing/unknown licenses.
   - **Never** commit full copyrighted text or PDFs. Store only a local reference card at `papers/notes/<slug>.md` with bibliographic metadata, canonical link, and factual notes.

## Regenerating Views & Fetching Open Papers

Use `scripts/question_repo_format.py` (pure Python 3, zero required third-party dependencies):

```bash
# 1. Fetch and extract locally for openly licensed papers only (non-redistributable stay reference_only)
python3 scripts/question_repo_format.py fetch-open-papers --repo-dir /path/to/Q4 --limit 25

# 2. Deterministically regenerate README.md (with TOC at top) and papers/INDEX.md
python3 scripts/question_repo_format.py render-readme --repo-dir /path/to/Q4 --question-json /path/to/Q4/question.json
```

For large paper pools (more than 50 entries by default, configurable via `--inline-limit`), `README.md` renders the top/core entries inline and links directly to `papers/INDEX.md` for the full catalog so Forgejo renders the landing page quickly.
