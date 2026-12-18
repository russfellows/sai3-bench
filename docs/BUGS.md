# Bugs

Bugs found in sai3-bench by a test, a review or a run. Before a bug is fixed, a test that reproduces it is added and
shown to fail (red); the fix makes it pass (green), and the row names the test and the fix commit.

Priority: P1 gives wrong results or loses data; P2 misleads the user or wastes a run; P3 is minor.

| ID | Priority | Found | Component | Summary | Red test | Fix commit | Status |
|---|---|---|---|---|---|---|---|
| B-001 | P2 | 2026-12-18, a test run of an engine replay on several hosts, one host's storage limited to 100 MB/s | engine replay (several hosts; one host too) | An engine replay reports nothing while it runs. In the run, the controller printed nothing for about 50 minutes while that host's engines had done 38 % and 20 % of their operations and were heading for the "cannot keep up" stop (three times the 15-minute stretch): to a user it looks like a hang. A replay on one host prints nothing either. Wanted: every `ENGINE_PROGRESS_INTERVAL` (a named constant, 60 s), a line on each host for each engine with the share of its operations done and how far it is behind the recording, sent on to the controller, which prints it; and a clear warning as soon as an engine is projected to miss its limit (the stretch times `--max-slowdown`), with when it is projected to end. | pending | | open |
