# Code hosts: where a code_ref may point

Signed in (multi-user), `create_benchmark`, `register_scorer`, `record_run` and `submit_run` name their code as
`code_ref {repo, commit, path?, host?}` (`create_benchmark` also takes the older `github_repo`), and the ledger checks
that the repo and commit exist with one API call to the code's host, and that the path (a folder or file in the repo,
when given) exists at that commit with one more. Nothing is cloned or run. A missing repo or commit is the `code_not_found` refusal and nothing is
recorded. The standard for what to cite, and every refusal, is [submitting-runs.md](submitting-runs.md).

## Which host a reference names

| `repo` (and `host`) | host | checked |
|---|---|---|
| `kim/lab`, `github.com/kim/lab`, a github.com URL | GitHub | always |
| `git@forge:jdoe/research` | the GitLab configured for `forge` | when configured |
| `http://forge:8929/jdoe/research(.git)` | the same GitLab | when configured |
| `forge:8929/jdoe/research`, `forge/jdoe/research` | the same GitLab | when configured |
| `jdoe/research` with `host: "forge"` | the same GitLab | when configured |
| a URL or `host` naming any other host | that host | refused (`code_host_unsupported`) |

- A bare `owner/name` with no `host` is a GitHub repo, as before. That is the usual cause of a `code_not_found` for
  code on a self-hosted GitLab: name the host. The refusal says so.
- `code_ref.host` is optional and backward compatible: `"github.com"` (or none) means GitHub. Another host is folded
  into the recorded repo: `{repo: "jdoe/research", host: "forge"}` is recorded as `forge/jdoe/research`. A repo
  given as a URL is recorded as given.
- Host names match with the port ignored, case-insensitively: `git@forge:` (SSH) and `http://forge:8929/` (web) are
  the same GitLab.
- A repo on a host that is neither GitHub nor configured is refused with `code_host_unsupported` (`details.host`,
  `details.supported`). It used to be recorded unchecked.
- `app.run_code_hosts` narrows the hosts a run may cite (default: GitHub plus every configured host; `[github]` is
  GitHub only, `code_host_not_allowed`): [submitting-runs.md](submitting-runs.md#configuration-apprun_code_hosts).
- Every code refusal carries `details.how_to` (what to send, an example body, the hosts, the skill and the doc).
- A refusal from a configured host names it: `details.host` is e.g. `"GitLab forge:8929"`; a GitHub refusal keeps
  `details {repo, commit}` as before, plus `details.how_to`.
- Certification does not re-check the code: the benchmark owner certifies a submitted run whatever its host.

## Configuring a GitLab

`app.code_hosts` in the server's configuration (`config/emcp-ledger-v2.yaml`):

```yaml
app:
  code_hosts:
    - kind: gitlab                         # the only kind; GitHub is built in (app.github_api, app.github_token)
      url: http://forge:8929                # instance root; the API is <url>/api/v4
      hosts: [forge]                        # further names a code_ref may use; the url's host is always one
      token_env: THEORYCRAFT_GITLAB_TOKEN  # env var holding a read_api token
```

- The check is `GET <url>/api/v4/projects/<url-encoded path>/repository/commits/<sha>` (`/projects/<path>` for a
  benchmark's repo with no commit), with the token as `PRIVATE-TOKEN`. 200 is found, 404 is not found; any other answer
  (401 for a bad token, an outage) is an error, never a pass.
- A `path` is then `GET .../repository/tree?path=<path>&ref=<sha>` (a folder) and, when that is 404 (GitLab answers a
  file there with 404, "path not treeish"), `GET .../repository/files/<url-encoded path>?ref=<sha>` (a file), with the
  same token. On GitHub it is `GET /repos/<owner>/<name>/contents/<path>?ref=<sha>`, which answers a file and a folder
  alike. An unchecked host (below) does not check paths either.
- GitLab answers 404 for a private project without a token that can read it, so private repos (`jdoe/research` is
  private) need the token. When `token_env` names a variable that is unset or empty, the host is **left unchecked**
  (a warning at start, naming the variable, never the token): it is still a supported host, its repos are recorded
  unchecked, and a missing token never turns into refusals. Omit
  `token_env` for a GitLab whose repos are public; it is then asked anonymously.
- The token is read from the environment only, never from the file, and is never logged or put in an error.
- Set `THEORYCRAFT_GITLAB_TOKEN` in the server's environment from your secret store (a token with read_api on the
  repos runners use).

## Submitting from a runner on a self-hosted GitLab

```json
{"run_id": "auto", "benchmark_id": "frontier-spec-ab", "theory_id": "TH-400",
 "code_ref": {"repo": "git@forge:jdoe/research", "commit": "<full or short sha>", "path": "theories/TH-400"},
 "outcomes": []}
```

or `"code_ref": {"repo": "jdoe/research", "host": "forge", "commit": "<sha>"}`. The commit must be pushed to the
GitLab first. The run starts uncertified and ranks at once; the benchmark's owner certifies it as any other run.

Tests: `tests/code_hosts.rs` (routing with stub hosts, the GitLab client against a loopback mock of its API, the
configuration) and the `repo_references` unit tests in `src/github.rs`.
