# pilot-1 / hid_02

Model: claude-sonnet-5. Baseline (CONTROL).

## Task given

    topk(3 rate(errors_total[5m]))

## Agent's final answer

    topk(3, rate(errors_total[5m]))

## Grader

fail: series differ from the reference.

    want: {job="api",code="500"} {job="web",code="502"} {job="api",code="503"}
    got:  {code="500",job="api"} {code="502",job="web"} {code="503",job="api"}

The three series and their values are the same; only the order the labels are printed in differs.
