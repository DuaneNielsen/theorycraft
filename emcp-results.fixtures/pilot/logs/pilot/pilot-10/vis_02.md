# pilot-10 / vis_02

Model: claude-sonnet-5. Baseline (CONTROL).

## Task given

    sum(rate(http_requests_total[5m])) by job

## Agent's final answer

    sum by (job) (rate(http_requests_total[5m]))

## Grader

pass: returns the same series as the reference.
