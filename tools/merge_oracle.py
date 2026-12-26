"""The finite merge model from section 17 of the implementation plan, unchanged in substance.

It shares no code with the Rust implementation. `python tools/merge_oracle.py` prints the number
of states, pairs and triples checked.
"""

from itertools import product


def merge(left, right):
    la, lb, llive, lf1, lf2 = left
    ra, rb, rlive, rf1, rf2 = right
    i, j = max(la, ra), max(lb, rb)
    l_ok = llive and (la, lb) == (i, j)
    r_ok = rlive and (ra, rb) == (i, j)
    if not l_ok and not r_ok:
        return (i, j, False, -1, -1)
    f1 = max(lf1 if l_ok else -1, rf1 if r_ok else -1)
    f2 = max(lf2 if l_ok else -1, rf2 if r_ok else -1)
    return (i, j, True, f1, f2)


def states(empty_live):
    for a, b in product(range(2), repeat=2):
        yield (a, b, False, -1, -1)
        for f1, f2 in product((-1, 0, 1), repeat=2):
            if empty_live or (f1, f2) != (-1, -1):
                yield (a, b, True, f1, f2)


def check(world):
    for x in world:
        assert merge(x, x) == x
    for x, y in product(world, repeat=2):
        assert merge(x, y) == merge(y, x)
    for x, y, z in product(world, repeat=3):
        assert merge(merge(x, y), z) == merge(x, merge(y, z))
    return len(world), len(world) ** 2, len(world) ** 3


if __name__ == "__main__":
    # The plan's 36 states, then the same with live records that have no fields.
    for empty_live in (False, True):
        print(*check(list(states(empty_live))))
