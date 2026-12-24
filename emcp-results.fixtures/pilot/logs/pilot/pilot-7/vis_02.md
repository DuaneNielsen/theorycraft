# pilot-7 / vis_02

Model: claude-sonnet-5. Baseline (CONTROL).

## Task given

    sum(rate(http_requests_total[5m])) by job

## Agent's final answer

    sum(rate(http_requests_total[5m])) by job)

## Grader

fail: parse error: the agent added a parenthesis but did not fix the fault (the grouping clause needs parentheses.).
