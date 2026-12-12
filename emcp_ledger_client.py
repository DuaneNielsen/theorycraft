#!/usr/bin/env python3
"""Zero-dependency Python client for streaming benchmark runs into Theorycraft (the emcp-ledger service).

Usage in any EMCP benchmark runner:
    from emcp_ledger_client import LedgerClient

    ledger = LedgerClient()  # reads EMCP_LEDGER_URL or defaults to http://127.0.0.1:4190
    ledger.start_run(
        run_id="fs-th104-s1",
        benchmark_id="frontier-spec-ab",
        arm="TH-104",
        theory_id="TH-104",
        model="gemini-4-hydrogen-medium",
        wave="wave11",
    )
    ledger.append_outcomes("fs-th104-s1", outcomes)
    ledger.complete_run("fs-th104-s1", status="ok", tokens=95400, agent_time_s=142.3)

Multi-user ledgers (auth on) need a bearer token on every write; reads work without one. The client sends
`Authorization: Bearer <token>` when it has one:

- `EMCP_LEDGER_TOKEN` (or `token=`): a ready access token, sent as is;
- otherwise `EMCP_LEDGER_CLIENT_ID`, `EMCP_LEDGER_CLIENT_SECRET` and `EMCP_LEDGER_TOKEN_URL` (or `token_provider=`): a
  runner's machine credentials. The client fetches a token with the OAuth client-credentials grant
  (`ClientCredentials`), caches it until shortly before it expires, and fetches a new one once on a 401.
  `EMCP_LEDGER_SCOPE` and `EMCP_LEDGER_RESOURCE` (the ledger's MCP URL, the token's audience) are optional.

With neither, no Authorization header is sent: a single-user ledger (auth off) behaves exactly as before.

A signed-in ledger requires every run to cite the code it ran: pass `code_ref={"repo": ..., "commit": "<full sha>",
"path": ...}` (pushed first) to `start_run` / `record_run`, built with `code_ref(repo, commit, path=None, host=None)`.
The code can be anywhere: one monorepo with a path per theory (`code_ref("DuaneNielsen/theorycraft-experiments", sha,
path="theories/TH-201")`) or a repo of its own (`code_ref("kim/th-201", sha)`, no path: the root). With a token and no
code_ref the client raises `CodeRefRequired` before sending anything. The standard: docs/submitting-runs.md (the
`submitting-runs` skill).
"""
from __future__ import annotations

import base64
import json
import os
import threading
import time
import urllib.error
import urllib.parse
import sys
import urllib.request
from typing import Any, Callable


class LedgerRefusal(RuntimeError):
    """The ledger understood the request and did not apply it: HTTP 200 with {"ok": false, "applied": false, "code", "reason", "details"}.

    A semantic refusal (status rule, validation, unknown id) is a normal 200 result, not an HTTP error.
    """

    def __init__(self, method: str, path: str, body: dict[str, Any]) -> None:
        self.code = body.get("code")
        self.reason = body.get("reason")
        self.details = body.get("details")
        self.body = body
        super().__init__(f"{method} {path} refused: [{self.code}] {self.reason}")


def fetch_client_credentials_token(
    token_url: str,
    client_id: str,
    client_secret: str,
    *,
    scope: str | None = None,
    resource: str | None = None,
    timeout: float = 15.0,
) -> dict[str, Any]:
    """One OAuth 2.0 client-credentials grant (RFC 6749 4.4) for a runner: returns the token response
    ({"access_token", "token_type", "expires_in", ...}). The client authenticates with HTTP Basic and repeats
    client_id in the form, which AuthKit and the other OIDC providers accept. `resource` (RFC 8707) asks for a
    token whose audience is the ledger's MCP URL."""
    form: dict[str, str] = {"grant_type": "client_credentials", "client_id": client_id}
    if scope:
        form["scope"] = scope
    if resource:
        form["resource"] = resource
    basic = base64.b64encode(f"{client_id}:{client_secret}".encode("utf-8")).decode("ascii")
    req = urllib.request.Request(
        token_url,
        data=urllib.parse.urlencode(form).encode("utf-8"),
        method="POST",
        headers={
            "Content-Type": "application/x-www-form-urlencoded",
            "Accept": "application/json",
            "Authorization": f"Basic {basic}",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            out = json.loads(resp.read().decode("utf-8") or "{}")
    except urllib.error.HTTPError as exc:
        msg = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"token request to {token_url} -> HTTP {exc.code}: {msg}") from None
    if not isinstance(out, dict) or not out.get("access_token"):
        raise RuntimeError(f"token request to {token_url} returned no access_token: {out!r}")
    return out


class ClientCredentials:
    """A runner's machine credentials: a callable that returns a current access token, fetched with
    `fetch_client_credentials_token` and cached until 60 s before it expires. `invalidate()` drops the cache
    (the client calls it on a 401)."""

    def __init__(
        self,
        token_url: str,
        client_id: str,
        client_secret: str,
        *,
        scope: str | None = None,
        resource: str | None = None,
        timeout: float = 15.0,
    ) -> None:
        self.token_url = token_url
        self.client_id = client_id
        self.client_secret = client_secret
        self.scope = scope
        self.resource = resource
        self.timeout = timeout
        self._token: str | None = None
        self._expires_at = 0.0
        self._lock = threading.Lock()

    @classmethod
    def from_env(cls) -> "ClientCredentials | None":
        """EMCP_LEDGER_CLIENT_ID, EMCP_LEDGER_CLIENT_SECRET and EMCP_LEDGER_TOKEN_URL (all three, or None);
        EMCP_LEDGER_SCOPE and EMCP_LEDGER_RESOURCE optional."""
        env = os.environ
        cid, secret, url = env.get("EMCP_LEDGER_CLIENT_ID"), env.get("EMCP_LEDGER_CLIENT_SECRET"), env.get("EMCP_LEDGER_TOKEN_URL")
        if not (cid and secret and url):
            return None
        return cls(url, cid, secret, scope=env.get("EMCP_LEDGER_SCOPE") or None, resource=env.get("EMCP_LEDGER_RESOURCE") or None)

    def invalidate(self) -> None:
        with self._lock:
            self._token = None
            self._expires_at = 0.0

    def __call__(self) -> str:
        with self._lock:
            if self._token and time.monotonic() < self._expires_at:
                return self._token
            out = fetch_client_credentials_token(
                self.token_url, self.client_id, self.client_secret,
                scope=self.scope, resource=self.resource, timeout=self.timeout,
            )
            self._token = str(out["access_token"])
            expires_in = float(out.get("expires_in") or 300)
            self._expires_at = time.monotonic() + max(expires_in - 60.0, expires_in / 2)
            return self._token


SUBMITTING_RUNS_HOW_TO = (
    'Push your experiment code and cite the commit: code_ref {"repo": "<owner>/<repo>", "commit": "<sha>", '
    '"path": "theories/<theory id>"} (GitHub). The code can be anywhere: one monorepo with a path per theory, or a repo '
    'of its own; give repo and commit, plus path when it is not the repo root. '
    'See get_skill("submitting-runs") or docs/submitting-runs.md.'
)


def code_ref(repo: str, commit: str, path: str | None = None, host: str | None = None) -> dict[str, str]:
    """A code reference {repo, commit[, path][, host]} for start_run / record_run (docs/submitting-runs.md).

    repo is any repo ("owner/name" on GitHub, or a configured GitLab by URL or with host=); commit is the pushed sha
    (send the full 40 characters); path is the folder or file in the repo when the code is not the whole repo
    ("theories/TH-201" in a monorepo), None or "" for the root.
    """
    out = {"repo": repo, "commit": commit}
    if path is not None and str(path).strip():
        out["path"] = str(path).strip()
    if host is not None and str(host).strip():
        out["host"] = str(host).strip()
    return out


class CodeRefRequired(ValueError):
    """A run for a signed-in ledger (the client has a token) was given no code_ref {repo, commit}: the ledger would refuse it."""


def _checked_code_ref(code_ref: dict[str, Any] | None, signed_in: bool, what: str) -> dict[str, Any] | None:
    """The code_ref to send: {repo, commit[, path][, host]} with repo and commit set (a None or empty path or host is
    dropped), or None. Signed in, a missing or incomplete one raises CodeRefRequired with the how-to."""
    if code_ref is not None:
        if not isinstance(code_ref, dict):
            raise TypeError(f"{what}: code_ref must be a dict {{repo, commit[, path]}}, not {type(code_ref).__name__}")
        repo = str(code_ref.get("repo") or "").strip()
        commit = str(code_ref.get("commit") or "").strip()
        if repo and commit:
            return {k: v for k, v in code_ref.items() if v is not None and not (k in ("path", "host") and not str(v).strip())}
        if signed_in:
            raise CodeRefRequired(f"{what}: code_ref needs both repo and commit. {SUBMITTING_RUNS_HOW_TO}")
        return code_ref
    if signed_in:
        raise CodeRefRequired(f"{what}: a signed-in ledger requires code_ref {{repo, commit}}. {SUBMITTING_RUNS_HOW_TO}")
    return None


class LedgerClient:
    def __init__(
        self,
        base_url: str | None = None,
        *,
        timeout: float = 15.0,
        fail_open: bool = False,
        token: str | None = None,
        token_provider: Callable[[], str] | None = None,
    ) -> None:
        """`token` (default EMCP_LEDGER_TOKEN) or `token_provider` (default ClientCredentials.from_env()) supplies
        the bearer token a multi-user ledger needs on writes; with neither, requests carry no Authorization."""
        self.base_url = (
            base_url
            or os.environ.get("EMCP_LEDGER_URL")
            or "http://127.0.0.1:4190"
        ).rstrip("/")
        self.timeout = timeout
        self.fail_open = fail_open
        self.token = token or os.environ.get("EMCP_LEDGER_TOKEN") or None
        self.token_provider = token_provider if token_provider is not None else (None if self.token else ClientCredentials.from_env())

    @property
    def signed_in(self) -> bool:
        """True when requests carry a bearer token (EMCP_LEDGER_TOKEN, token= or machine credentials): the ledger is
        multi-user and every run must cite code_ref."""
        return bool(self.token) or self.token_provider is not None

    def _bearer(self) -> str | None:
        if self.token:
            return self.token
        if self.token_provider is not None:
            return self.token_provider()
        return None

    def _send(self, method: str, url: str, data: bytes | None) -> dict[str, Any]:
        headers = {"Content-Type": "application/json", "Accept": "application/json"}
        bearer = self._bearer()
        if bearer:
            headers["Authorization"] = f"Bearer {bearer}"
        req = urllib.request.Request(url, data=data, method=method, headers=headers)
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            raw = resp.read().decode("utf-8")
            return json.loads(raw) if raw else {}

    def _req(self, method: str, path: str, body: dict[str, Any] | None = None) -> dict[str, Any] | None:
        url = f"{self.base_url}{path}"
        data = json.dumps(body).encode("utf-8") if body is not None else None
        try:
            try:
                out = self._send(method, url, data)
            except urllib.error.HTTPError as exc:
                # A cached machine token the ledger no longer accepts: fetch a fresh one and retry once.
                invalidate = getattr(self.token_provider, "invalidate", None)
                if exc.code != 401 or self.token or invalidate is None:
                    raise
                invalidate()
                out = self._send(method, url, data)
            if isinstance(out, dict) and out.get("ok") is False:
                if self.fail_open:
                    print(f"theorycraft: {method} {path} refused: [{out.get('code')}] {out.get('reason')}", file=sys.stderr)
                    return out
                raise LedgerRefusal(method, path, out)
            return out
        except (urllib.error.URLError, urllib.error.HTTPError, TimeoutError) as exc:
            if self.fail_open:
                return None
            if isinstance(exc, urllib.error.HTTPError):
                msg = exc.read().decode("utf-8", errors="replace")
                raise RuntimeError(f"{method} {path} -> HTTP {exc.code}: {msg}") from None
            raise RuntimeError(f"{method} {path} failed: {exc}") from None

    def status_guard(self) -> dict[str, Any] | None:
        """Report accepted or rejected theories without a backing evidence cell (v2)."""
        return self._req("GET", "/api/v1/health/status-guard")

    def health(self) -> dict[str, Any] | None:
        return self._req("GET", "/api/v1/health")

    def whoami(self) -> dict[str, Any] | None:
        """The identity this client acts as and what it owns: {identity, issuer, authenticated, multi_user, owns}."""
        return self._req("GET", "/api/v1/whoami")

    def register_benchmark(
        self,
        benchmark_id: str,
        *,
        bench_type: str,
        official_scorer: str,
        status: str = "active",
        status_reason: str = "",
        description: str = "",
        version: str = "v1",
    ) -> dict[str, Any] | None:
        return self._req(
            "POST",
            "/api/v1/benchmarks",
            {
                "benchmark_id": benchmark_id,
                "type": bench_type,
                "version": version,
                "official_scorer": official_scorer,
                "status": status,
                "status_reason": status_reason,
                "description": description,
            },
        )

    def register_theory(
        self,
        theory_id: str = "",
        *,
        name: str,
        owner_question_id: str | None = None,
        hypothesis: str = "",
        status: str | None = None,
        reference_url: str = "",
        reference_citation: str = "",
        relevant_benchmarks: list[str] | None = None,
        overwrite: bool = False,
        tool_mediated: bool | None = None,
        scope: dict[str, Any] | None = None,
    ) -> dict[str, Any] | None:
        """Supply owner_question_id on creation. Omit it on updates to keep the stored owner.

        relevant_benchmarks is retired: the server ignores it with a warning. A theory's benchmarks are
        its questions' benchmark_ids; link them with set_question_links.
        """
        payload: dict[str, Any] = {
            "theory_id": theory_id,
            "name": name,
            "hypothesis": hypothesis,
            "reference_url": reference_url,
            "reference_citation": reference_citation,
            "overwrite": overwrite,
        }
        if status is not None:
            payload["status"] = status
        # For explicit IDs the server determines whether this is an insert or an update.
        if theory_id.strip().lower() in ("", "auto") and not (owner_question_id or "").strip():
            raise ValueError("owner_question_id is required for a new theory")
        if owner_question_id is not None:
            payload["owner_question_id"] = owner_question_id
        if scope is not None:
            payload["scope"] = scope
        if tool_mediated is not None:
            payload["tool_mediated"] = tool_mediated
        if relevant_benchmarks is not None:
            payload["relevant_benchmarks"] = relevant_benchmarks
        return self._req("POST", "/api/v1/theories", payload)

    def rule_advice(self, theory_id: str) -> dict[str, Any] | None:
        """Read per-cell verdicts, v2 saturation measurements, and pooled status advice.

        V2 rejection requires two powered REJECT cells, two powered contributors to
        a rejecting pool, or explained harm in two powered cells.
        V2 cells retain all eligible controls for pre-cutoff treatments and report
        interleaved="legacy-reused" when a retained comparison reuses a control.
        """
        return self._req("GET", f"/api/v1/theories/{urllib.parse.quote(theory_id, safe='')}/rule-advice")

    def record_gate(
        self, *, gate_id: str, benchmark_id: str, kind: str, passed: bool,
        run_ids: list[str], evidence_path: str, reason: str, wave: str | None = None,
        theory_id: str | None = None, instrument: str | None = None,
        task_subset: str | None = None, model_family: str | None = None, benchmark_rev: str | None = None,
    ) -> dict[str, Any] | None:
        return self._req("POST", "/api/v1/gates", {
            "gate_id": gate_id, "benchmark_id": benchmark_id, "kind": kind, "passed": passed,
            "run_ids": run_ids, "evidence_path": evidence_path, "reason": reason,
            "wave": wave, "theory_id": theory_id, "instrument": instrument,
            "task_subset": task_subset, "model_family": model_family, "benchmark_rev": benchmark_rev,
        })

    def list_gates(self) -> dict[str, Any] | None:
        return self._req("GET", "/api/v1/gates")

    def set_question_links(
        self, question_id: str, *, benchmark_ids: list[str] | None = None, theory_ids: list[str] | None = None,
    ) -> dict[str, Any] | None:
        """Replace a question's linked benchmarks and/or theories. The benchmark_ids are every linked theory's benchmarks."""
        payload: dict[str, Any] = {}
        if benchmark_ids is not None:
            payload["benchmark_ids"] = benchmark_ids
        if theory_ids is not None:
            payload["theory_ids"] = theory_ids
        return self._req("PUT", f"/api/v1/questions/{urllib.parse.quote(question_id, safe='')}/links", payload)

    def map_theory_benchmarks(self, theory_id: str, benchmark_ids: list[str]) -> dict[str, Any] | None:
        """Deprecated no-op: returns the theory's derived relevance (applied=False). Use set_question_links."""
        return self._req(
            "PUT",
            f"/api/v1/theories/{theory_id}/benchmarks",
            {"benchmark_ids": benchmark_ids},
        )

    def attach_log(
        self,
        theory_id: str,
        *,
        body: str,
        kind: str = "note",
        author: str = "runner",
        run_ids: list[str] | None = None,
    ) -> dict[str, Any] | None:
        return self._req(
            "POST",
            f"/api/v1/theories/{theory_id}/logs",
            {
                "kind": kind,
                "author": author,
                "run_ids": run_ids or [],
                "body": body,
            },
        )

    def start_run(
        self,
        *,
        run_id: str = "",
        benchmark_id: str,
        arm: str,
        model: str,
        theory_id: str | None = None,
        wave: str = "",
        paired_control_run_id: str | None = None,
        question: str | None = None,
        tags: dict[str, Any] | None = None,
        benchmark_rev: str | None = None,
        evidence_path: str | None = None,
        overwrite: bool = False,
        code_ref: dict[str, Any] | None = None,
    ) -> dict[str, Any] | None:
        """Start a run. V2 requires tags.question when app.require_run_question is on.

        Pass question= with a registered question ID. It overrides tags["question"].

        V2 accepts screener, pilot, smoke and scored (the default when absent).
        Smoke counts unless the theory preregisters scope.smoke_counts=False.

        code_ref={"repo": ..., "commit": ...} (optionally "path", the folder or file in the repo when the code is not the
        whole repo, and "host"; build it with code_ref(repo, commit, path=...)) is the pushed commit of the code the run
        runs. A signed-in ledger requires it: without one this raises CodeRefRequired and sends nothing
        (docs/submitting-runs.md).
        """
        return self.record_run(
            run_id=run_id, benchmark_id=benchmark_id, arm=arm, model=model, theory_id=theory_id, wave=wave,
            paired_control_run_id=paired_control_run_id, question=question, tags=tags, benchmark_rev=benchmark_rev,
            evidence_path=evidence_path, overwrite=overwrite, code_ref=code_ref, status="running", outcomes=[],
            _what="start_run",
        )

    def record_run(
        self,
        *,
        run_id: str = "",
        benchmark_id: str,
        arm: str,
        model: str,
        theory_id: str | None = None,
        wave: str = "",
        paired_control_run_id: str | None = None,
        question: str | None = None,
        tags: dict[str, Any] | None = None,
        benchmark_rev: str | None = None,
        evidence_path: str | None = None,
        overwrite: bool = False,
        code_ref: dict[str, Any] | None = None,
        status: str = "ok",
        outcomes: list[dict[str, Any]] | None = None,
        tokens: int | None = None,
        agent_time_s: float | None = None,
        _what: str = "record_run",
    ) -> dict[str, Any] | None:
        """record_run (POST /api/v1/runs) in one call: a finished run with its outcomes (status ok by default), or a
        running one (start_run). code_ref as start_run's: required when signed in (CodeRefRequired)."""
        code = _checked_code_ref(code_ref, self.signed_in, _what)
        payload: dict[str, Any] = {
            "run_id": run_id,
            "benchmark_id": benchmark_id,
            "arm": arm,
            "theory_id": theory_id,
            "model": model,
            "overwrite": overwrite,
            "wave": wave,
            "status": status,
            "outcomes": outcomes or [],
        }
        if code is not None:
            payload["code_ref"] = code
        if tokens is not None:
            payload["tokens"] = int(tokens)
        if agent_time_s is not None:
            payload["agent_time_s"] = float(agent_time_s)
        if question is not None:
            payload["tags"] = {**(tags or {}), "question": question}
        elif tags is not None:
            payload["tags"] = tags
        if paired_control_run_id is not None:
            payload["paired_control_run_id"] = paired_control_run_id
        if benchmark_rev:
            payload["benchmark_rev"] = benchmark_rev
        if evidence_path:
            payload["evidence_path"] = evidence_path
        return self._req("POST", "/api/v1/runs", payload)

    def append_outcomes(
        self,
        run_id: str,
        outcomes: list[dict[str, Any]],
        *,
        chunk_size: int = 200,
    ) -> None:
        enc_id = urllib.parse.quote(run_id, safe="")
        for i in range(0, len(outcomes), chunk_size):
            self._req(
                "POST",
                f"/api/v1/runs/{enc_id}/outcomes",
                {"outcomes": outcomes[i : i + chunk_size]},
            )

    def complete_run(
        self,
        run_id: str,
        *,
        status: str = "ok",
        tokens: int = 0,
        agent_time_s: float = 0.0,
        failure_reason: str | None = None,
        timed_out: bool | None = None,
        cause: str | None = None,
        analysis_ref: str | None = None,
        evidence_path: str | None = None,
    ) -> dict[str, Any] | None:
        enc_id = urllib.parse.quote(run_id, safe="")
        body: dict[str, Any] = {
            "status": status,
            "tokens": int(tokens),
            "agent_time_s": float(agent_time_s),
            "failure_reason": failure_reason,
        }
        if timed_out is not None:
            body["timed_out"] = timed_out
        if cause is not None:
            body["cause"] = cause
        if analysis_ref is not None:
            body["analysis_ref"] = analysis_ref
        if evidence_path:
            body["evidence_path"] = evidence_path
        return self._req("PATCH", f"/api/v1/runs/{enc_id}/complete", body)

    def invalidate_runs(
        self,
        reason: str,
        *,
        cause: str,
        analysis_ref: str | None = None,
        run_ids: list[str] | None = None,
        wave: str | None = None,
        benchmark_id: str | None = None,
        arm: str | None = None,
        theory_id: str | None = None,
        status: str | None = None,
    ) -> dict[str, Any] | None:
        """Mark bad experiments invalid: explicit run_ids, or every run of a wave (narrowed by the filters)."""
        body: dict[str, Any] = {"reason": reason, "cause": cause}
        if analysis_ref is not None:
            body["analysis_ref"] = analysis_ref
        for key, val in (("run_ids", run_ids), ("wave", wave), ("benchmark_id", benchmark_id),
                         ("arm", arm), ("theory_id", theory_id), ("status", status)):
            if val:
                body[key] = val
        return self._req("POST", "/api/v1/runs/invalidate", body)

    def rescore_run(
        self,
        run_id: str,
        outcomes: list[dict[str, Any]],
        *,
        scorer_revision: str,
        reason: str,
        restore_valid: bool = False,
        align_benchmark_rev: bool = False,
    ) -> dict[str, Any] | None:
        """Record a rescore in place on an existing run row, preserving prior score/status/rev in rescore_history."""
        enc_id = urllib.parse.quote(run_id, safe="")
        body: dict[str, Any] = {
            "outcomes": outcomes,
            "scorer_revision": scorer_revision,
            "reason": reason,
            "restore_valid": restore_valid,
            "align_benchmark_rev": align_benchmark_rev,
        }
        return self._req("POST", f"/api/v1/runs/{enc_id}/rescore", body)

    def set_evidence_path(self, run_id: str, evidence_path: str) -> dict[str, Any] | None:
        """Record where the run's raw evidence was archived (see archive_run.py)."""
        enc_id = urllib.parse.quote(run_id, safe="")
        return self._req(
            "PATCH",
            f"/api/v1/runs/{enc_id}/evidence",
            {"evidence_path": str(evidence_path)},
        )

    RUN_FILTERS = ("benchmark_id", "benchmark_rev", "model", "arm", "theory_id", "status", "wave")

    def list_runs(
        self,
        *,
        limit: int | None = None,
        offset: int | None = None,
        fields: str | None = None,
        order: str | None = None,
        **filters: str,
    ) -> dict[str, Any] | None:
        """One page of runs (GET /api/v1/runs): {runs, total, limit, offset, next, fields}.

        Filters: benchmark_id, benchmark_rev, model, arm, theory_id, status, wave. The ledger answers 50 runs by
        default (limit, at most 500) in a compact field set; fields="all" or "a,b,c" asks for more. Pass the page's
        next back as offset for the following page; next is None on the last one. iter_runs walks every page.
        """
        unknown = set(filters) - set(self.RUN_FILTERS)
        if unknown:
            raise TypeError(f"list_runs: unknown filter(s) {sorted(unknown)}; filters are {', '.join(self.RUN_FILTERS)}")
        query = {k: v for k, v in filters.items() if v is not None}
        for k, v in (("limit", limit), ("offset", offset), ("fields", fields), ("order", order)):
            if v is not None:
                query[k] = v
        qs = urllib.parse.urlencode(query)
        return self._req("GET", "/api/v1/runs" + (f"?{qs}" if qs else ""))

    def iter_runs(self, *, fields: str = "all", page_size: int = 500, order: str | None = None, **filters: str):
        """Every run matching the filters, page by page (see list_runs). fields defaults to "all"."""
        offset = 0
        while True:
            page = self.list_runs(limit=page_size, offset=offset, fields=fields, order=order, **filters)
            if not page:
                return
            yield from page.get("runs", [])
            nxt = page.get("next")
            if not isinstance(nxt, int) or nxt <= offset:
                return
            offset = nxt
