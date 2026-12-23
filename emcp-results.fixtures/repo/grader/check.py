"""Grade one answer: run it against the fixed dataset and compare the series returned with the reference's.

Pass means the same set of series (label sets and values, within 1e-9). Label order and query text are not compared,
so any equivalent query passes. An answer that does not parse, or returns other series, fails.
"""
import sys

from promdata import evaluate, load_fixture


def grade(item_id: str, answer: str) -> bool:
    data = load_fixture("data/fixture.json")
    want = evaluate(open(f"solutions/{item_id}.promql").read(), data)
    try:
        got = evaluate(answer, data)
    except Exception:
        return False
    return {frozenset(s.labels.items()): round(s.value, 9) for s in got} == {
        frozenset(s.labels.items()): round(s.value, 9) for s in want}


if __name__ == "__main__":
    print("pass" if grade(sys.argv[1], sys.stdin.read()) else "fail")
