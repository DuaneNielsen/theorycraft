# pilot-10 / hid_04

Model: claude-sonnet-5. Baseline (CONTROL).

## Task given

    sum(rate(http_requests_total{status=5..}[5m]) / sum(rate(http_requests_total[5m])

## Agent's final answer

    sum(rate(http_requests_total{status=5..}[5m])) / sum(rate(http_requests_total[5m]))

## Grader

fail: parse error: the agent fixed the parenthesis but left the status matcher unquoted.
