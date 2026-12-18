# Bugs

Bugs found in sai3-bench by a test, a review or a run. Before a bug is fixed, a test that reproduces it is added and
shown to fail (red); the fix makes it pass (green), and the row names the test and the fix commit.

Priority: P1 gives wrong results or loses data; P2 misleads the user or wastes a run; P3 is minor.

| ID | Priority | Found | Component | Summary | Red test | Fix commit | Status |
|---|---|---|---|---|---|---|---|
| B-001 | P2 | 2026-12-18, a test run of an engine replay on several hosts, one host's storage limited to 100 MB/s | engine replay (several hosts; one host too) | An engine replay reports nothing while it runs. In the run, the controller printed nothing for about 50 minutes while that host's engines had done 38 % and 20 % of their operations and were heading for the "cannot keep up" stop (three times the 15-minute stretch): to a user it looks like a hang. A replay on one host prints nothing either. Wanted: every `ENGINE_PROGRESS_INTERVAL` (a named constant, 60 s), a line on each host for each engine with the share of its operations done and how far it is behind the recording, sent on to the controller, which prints it; and a clear warning as soon as an engine is projected to miss its limit (the stretch times `--max-slowdown`), with when it is projected to end. | pending | | open |
| B-002 | P2 | 2026-12-18, a test run on several hosts | engine replay on several hosts (controller) | A controller accepted agents of an older build without complaint: both reported version 0.9.0, and part of a test ran that way before anyone noticed. The check before the start (`multi.rs`, `check_identical`) compares only the agents' version numbers, with each other and not with the controller's own build. Wanted: the controller refuses any agent whose build differs from its own, by an exact build id (the git commit, and whether the tree had changes), with a message that names both builds. | pending | | open |
| B-003 | P3 | 2026-12-18, one of four full test runs on a test system | tests | `tests/distributed_hang_tests.rs::agent_serves_on_the_socket_that_first_accepts_a_connection` failed once in four full-suite runs; its message was not kept. A timing race in the test is the likely cause; to be found and made deterministic. | pending (the failure has not been reproduced yet) | | open |
