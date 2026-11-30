# Intermittent test failures

**Priority:** low. **Found:** 2026-10-24, 2026-10-31 and 2026-11-29, under full-suite load.

## Observations

- **`tisvlay-session` `unarmed_screencast_publishes_but_fires_no_connect_action`** fails about one run in 20 when run alone (1/20 on zenoh 1.10.1, 0/20 on 1.10.2 in one sample each, 2026-10-31), with `capture-armed screencast never fired the connect action`. The test toggles a screencast report off and on every 500 ms for 10 s, waiting for the capture-armed profile's `screen_off` to reach the mock TV; in a failing run none of the 20 toggles produced it.
- **`tisvlay-gui-app` `registered_callbacks_round_trip_gui_workflows`** failed once under full-suite load (2026-10-24) and again in a full `prek run -a` (2026-11-29), passing six times alone straight after. The second time the wait that ran out was the one after `create_user_profile` on the test's session client: for ten seconds the new user profile never showed in the window's list, with the daemon available and its TV connected. The session service had been started a few lines earlier, so the window's session mirror was newly subscribed. Run alone it then failed 2 times in 30, at different waits each time, and the failing runs ended sooner than the passing ones: the wait was returning early, not running out. Its timer could ask the event loop to quit twice, when a second tick fired before the loop had stopped, and the second request ended the next wait's loop as it started. The wait now quits once, and the test passed 60 runs in 60 after; at 2 in 30 before, that is likely the cause and not yet certain.

## Risk

A red CI run that passes on retry hides a real regression in the same test. The nextest `ci` profile has no retries, so either flake fails CI; docs/testing.md's rule is to quarantine one with `#[ignore = "flaky: #N"]` and an issue.

## Mitigation options

- For the screencast test: log what the session decided on each toggle (the armed set and the edge) to see whether the edge never fired or its action never reached the TV.
- Run each under `cargo nextest run --stress-count` (or a loop) to measure its rate before and after a change.

## Re-evaluate when

Either fails in CI, or a change to the stream gate or the GUI's callback wiring lands.
