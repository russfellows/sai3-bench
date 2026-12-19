# Copyright (c) 2026 Signal65 Inc.
# SPDX-License-Identifier: LicenseRef-Signal65-Source-Available-1.0
# See LICENSE in this directory. Not covered by the GPL of sai3-bench.
"""Finds the client (worker) that sent each request.

The server log has no client and the client rounds have no request id. Three facts join them:

1. A client has one request at a time, so its requests reach the server in the order of its rounds.
2. Server log and client rounds both give the prompt length of a request.
3. Each client replays its own sessions, so a request shares chunks with its client's earlier requests, and with nobody
   else's except for a common beginning.

Requests are handled in the order in which the server first saw them. A request may be the next round of a client (same
prompt length) or, when the client has no round left, the one request it had open when the run was stopped. If
several workers fit, the one that uses its chunks in other requests comes first. A choice is taken back when a later request or an unused
round contradicts it.

Where neither length nor chunks decided, the search is repeated without that choice. Of two complete solutions the
better one has fewer chunks shared between workers. If both have the same number, the request is reported as undecided.
"""

from collections import defaultdict
from dataclasses import dataclass, field

import config as c
from capture import CaptureError

BY_LENGTH = "prompt length and order"
BY_CHUNKS = "shared chunks"
BY_ELIMINATION = "later requests and their chunks"


@dataclass(slots=True)
class Match:
    """The result: a worker for every request, and how each was found."""

    worker: dict[str, int] = field(default_factory=dict)
    how: dict[str, str] = field(default_factory=dict)
    # Requests that were open when the run was stopped.
    unfinished: set[str] = field(default_factory=set)
    # Requests for which another solution is as good.
    undecided: set[str] = field(default_factory=set)


@dataclass(slots=True)
class _Choice:
    """One step of the search."""

    options: list[int]
    taken: int
    how: str
    new_chunks: list[str]


def _hints(requests: list[tuple[str, int]], rounds: list[list[int]], chunks: dict[str, set[str]]) -> dict[str, int]:
    """Chunks that point to one worker: every request that used them and whose length is in one worker's log only names it."""
    by_length: dict[int, set[int]] = defaultdict(set)
    for w, log in enumerate(rounds):
        for tokens in log:
            by_length[tokens].add(w)
    users: dict[str, set[int]] = defaultdict(set)
    for request, tokens in requests:
        if len(by_length.get(tokens, ())) == 1:
            for k in chunks.get(request, ()):
                users[k] |= by_length[tokens]
    return {k: next(iter(w)) for k, w in users.items() if len(w) == 1}


def _search(requests: list[tuple[str, int]], rounds: list[list[int]], chunks: dict[str, set[str]], hints: dict[str, int],
            forced: tuple[int, int] | None = None) -> list[_Choice] | None:
    """The first complete solution, or None. `forced` = (request number, a worker it must not get)."""
    position = [0] * len(rounds)  # rounds used; one more than the log has once the open request is placed
    seen: list[set[str]] = [set() for _ in rounds]
    owners: dict[str, int] = defaultdict(int)  # chunk -> number of workers that used it
    steps: list[_Choice] = []
    backtracks = 0

    def take(choice: _Choice, request: str) -> None:
        w = choice.options[choice.taken]
        position[w] += 1
        choice.new_chunks = [k for k in chunks.get(request, ()) if k not in seen[w]]
        for k in choice.new_chunks:
            seen[w].add(k)
            owners[k] += 1

    def undo(choice: _Choice) -> None:
        w = choice.options[choice.taken]
        position[w] -= 1
        for k in choice.new_chunks:
            seen[w].discard(k)
            owners[k] -= 1

    while True:
        number = len(steps)
        choice = None
        if number < len(requests):
            request, tokens = requests[number]
            fits = [w for w, log in enumerate(rounds)
                    if (log[position[w]] == tokens if position[w] < len(log) else position[w] == len(log))]
            if forced and forced[0] == number:
                fits = [w for w in fits if w != forced[1]]
            if len(fits) == 1:
                choice = _Choice(fits, 0, BY_LENGTH, [])
            elif fits:
                own = {w: sum(1 for k in chunks.get(request, ())
                              if hints.get(k) == w or (k in seen[w] and owners[k] == 1)) for w in fits}
                best = [w for w in fits if own[w] and own[w] == max(own.values())]
                # Chunks order the options; they do not rule one out, because a later contradiction is stronger.
                options = sorted(fits, key=lambda w: (-own[w], position[w] >= len(rounds[w]), w))
                choice = _Choice(options, 0, BY_CHUNKS if len(best) == 1 else BY_ELIMINATION, [])
        elif all(position[w] >= len(log) for w, log in enumerate(rounds)):
            return steps
        if choice is not None:
            take(choice, requests[number][0])
            steps.append(choice)
            continue
        # A dead end: take back the latest step that has another option.
        while steps:
            last = steps.pop()
            undo(last)
            if last.taken + 1 < len(last.options):
                backtracks += 1
                if backtracks > c.MAX_BACKTRACKS:
                    raise CaptureError("requests and client rounds do not fit together")
                last.taken += 1
                last.how = BY_ELIMINATION
                take(last, requests[len(steps)][0])
                steps.append(last)
                break
        else:
            return None


def _shared(steps: list[_Choice]) -> int:
    """How often a chunk is used by a further worker: the sum over all chunks of (number of workers - 1)."""
    uses = [k for s in steps for k in s.new_chunks]
    return len(uses) - len(set(uses))


def match_requests(prompts: dict[str, int], rounds: list[list[int]], chunks: dict[str, set[str]]) -> Match:
    """Finds the worker of every request. `chunks` holds the chunks each request read or wrote."""
    requests = list(prompts.items())
    hints = _hints(requests, rounds, chunks)
    steps = _search(requests, rounds, chunks, hints)
    if steps is None:
        raise CaptureError("no assignment of the requests fits the client rounds")
    undecided: set[int] = set()
    number = 0
    while number < len(steps):
        if steps[number].how == BY_ELIMINATION:
            w = steps[number].options[steps[number].taken]
            other = _search(requests, rounds, chunks, hints, forced=(number, w))
            if other is not None and _shared(other) < _shared(steps):
                steps, undecided, number = other, set(), 0
                continue
            if other is not None and _shared(other) == _shared(steps):
                undecided.add(number)
        number += 1

    match = Match(undecided={requests[n][0] for n in undecided})
    used = [0] * len(rounds)
    for (request, _), step in zip(requests, steps):
        w = step.options[step.taken]
        match.worker[request] = w
        match.how[request] = step.how
        if used[w] == len(rounds[w]):
            match.unfinished.add(request)
        used[w] += 1
    return match
