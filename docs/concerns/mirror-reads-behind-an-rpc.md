# Reads of a client's mirror that an rpc's answer can outrun

An rpc's answer and the state it changes travel apart: the daemon answers a rename or a managed change before it publishes, and on the client the mirror is filled by a task of its own, so even a sample sent before the answer can lose to the code after the awaited call. An audit of the tests for reads that don't wait (2026-11) fixed five. It left these.

- **The window's eager fetch after creating a profile.** `dispatch_select_after_create` (`crates/tisvlay-gui-app/src/profiles.rs`) is called straight after the create or duplicate rpc and reads the new profile from the mirror (`get_system_profile`, `get_user_profile`). It can miss, leaving the editor's cache empty until the profile-added event's handler runs. The tests don't show it, because their `wait_for_system_profile` and `wait_for_user_profile` call the change handlers themselves. This one is shipped code.
- **Two session tests settle by sleeping.** `lock_watcher_drives_lock_unlock` and `an_unmanaged_tvs_remote_power_key_locks_nothing` (`crates/tisvlay-session/tests/session.rs`) wait on their own subscriber, then sleep 500 ms for the session service's mirror, a different client's, to catch up. The other session tests prove the session holds the TV first with `drive_until` or `lock_requested_after_remote_power`.
- **Not read line by line:** the daemon's integration tests and the second half of the session's, which use raw zenoh sessions with drain-until helpers and no SDK mirror.

**Risk.** Low for the tests: a rare false failure. Low to medium for the eager fetch: a profile made in the window may open with an empty editor until the next event, which wasn't tried by hand.

**Mitigation.** The profile-added handler fills the editor's cache when the event arrives.

**Closes when.** The eager fetch waits for the mirror or is dropped in favor of the event, and the two sleeps are replaced by a proof that the session holds the TV.
