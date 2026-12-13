# Testing

This is the single source of truth for how testing works in tisvlay. For the commands, run `just` to list the recipes. For the architecture (two-socket topology, key space, persistence), see [architecture.md](architecture.md).

## Overview

The testing framework is designed around six principles:

1. **Low friction** — adding a test should be cheap so more tests get written
2. **Regression safety** — catch bugs before they hit production
3. **Coverage as a ratchet** — new code must not lower the baseline
4. **LLM-friendly conventions** — predictable layout, fast feedback, structured output
5. **CI visibility** — results inline on every PR
6. **No real hardware required** — the mock backend enables testing pairing, discovery, profiles, and UX without a TV on the network

## Test runner: cargo-nextest

All compiled tests run through [cargo-nextest](https://nexte.st/). Doc tests use `cargo test --doc` (nextest doesn't support them yet).

```bash
just test         # nextest + doc tests
just test-ci      # nextest with 'ci' profile + coverage + ratchet
```

Configuration: `.config/nextest.toml` with two profiles:

| Profile | Retries | Slow warning | Output |
|---------|---------|--------------|--------|
| `default` | 0 | 60s | terminal |
| `ci` | 0 | 60s | JUnit XML at `target/nextest/ci/junit.xml` |

**Process-per-test isolation** is nextest's default and the canonical runner, since wire tests each boot a full daemon (or daemon + session service) stack — a zenoh runtime on a per-test temp Unix socket, netlink sockets, and for the consumed-D-Bus adapters a private `dbus-daemon`. The suite doesn't *depend* on it, though: plain `cargo test --workspace --all-features` passes too, with each binary's tests concurrent in one process. That holds because every rig binds its own sockets, and tests that own well-known D-Bus names take a [`PrivateBus::isolated`](#privatebus) bus of their own. Keep it that way: a test that only passes alone in its process is relying on an accident.

### One integration-test binary per crate

Each crate compiles its integration tests into a single binary. Where a crate has several suites, they are modules of `tests/it/main.rs` (`tests/it/wire.rs`, `tests/it/profiles.rs`, …). A crate with one suite keeps a single `tests/<name>.rs`.

- **Why:** every `tests/*.rs` file is a separate crate, and each one compiles and links the whole stack again. Folding the daemon's seven suites into one binary took its test binaries from 791 MB to about 125 MB, and the rebuild after a daemon edit from 2.4 s to 1.8 s. Across the workspace, 46 test binaries became 33.
- **Shared helpers are plain modules** (`tests/it/support/mod.rs`, declared once in `main.rs` and imported with `use crate::support;`). Dead code in them is evaluated once, so they need no `dead_code` allow.
- **Filtering:** a multi-suite crate's binary is named `it`; a single-suite crate's takes its file's name (`tisvlay-session::session`). Select one suite with a nextest filter such as `cargo nextest run --workspace --all-features -E 'binary_id(tisvlay-daemon::it) & test(/^wire::/)'`. Use `--workspace`, not `-p`: tokio's `test-util` only unifies across the workspace build.
- **Add a new suite** as a module beside the others, not as a new `tests/*.rs` file.

### Flaky tests are quarantined, never retried

Both nextest profiles run with `retries = 0`; a retry hides a flaky test and lets it rot. When a test turns out to be flaky:

1. File an issue with the failure output.
2. Mark the test `#[ignore = "flaky: #N"]`, so the reason and the tracking issue sit on the test.
3. Fix it or delete it. A quarantined test has no permanent home.

### Test execution pipeline

```mermaid
flowchart LR
    JT["just test"] --> NX["cargo nextest run<br/>--workspace --all-features"]
    JT --> DT["cargo test --doc"]
    NX --> R{{"tests<br/>(process-per-test)"}}
    DT --> D{{"doc tests"}}

    JTC["just test-ci"] --> COV["llvm-cov show-env,<br/>then cargo nextest run"]
    COV --> R
    COV --> LCOV["lcov.info"]
    LCOV --> RATCHET{"coverage >= baseline?"}
    RATCHET -->|yes| JUNIT["junit.xml<br/>(dorny/test-reporter)"]
    RATCHET -->|no| FAIL["CI fails"]
```

## Test types

| Type | Location | Tool | When |
|------|----------|------|------|
| Unit | `#[cfg(test)] mod tests` in source | built-in | every change |
| Integration | `crates/*/tests/` (one binary per crate; `tests/it/` when there are several suites) | built-in | every change |
| Doc | `///` examples in `pub` items | `cargo test --doc` | every change |
| Parameterized | unit/integration | `rstest` | every change |
| Property | unit/integration | `proptest` | every change |
| Mock backend | `tisvlay-world/tests/`, `tisvlay-daemon/tests/`, other binary crates' `tests/` | mock crate | every change |

### Parameterized tests (rstest)

One test function, many inputs. Each case reported individually by nextest.

```rust
use rstest::rstest;

#[rstest]
#[case::colons("AA:BB:CC:DD:EE:FF")]
#[case::dashes("AA-BB-CC-DD-EE-FF")]
#[case::plain("AABBCCDDEEFF")]
fn mac_parse_accepts_separator_styles(#[case] input: &str) {
    assert!(MacAddress::parse(input).is_ok());
}
```

### Property tests (proptest)

Discovers unknown failures via random inputs, shrinks to minimal repro.

```rust
use proptest::prelude::*;

proptest! {
    #[test]
    fn mac_parse_display_roundtrip(bytes in any::<[u8; 6]>()) {
        let original = MacAddress(bytes);
        let parsed = MacAddress::parse(&original.to_string()).unwrap();
        prop_assert_eq!(parsed, original);
    }
}
```

When a proptest fails, it writes a `.proptest-regressions` file. **Commit these files** — they replay the failing seed on future runs. Don't commit one produced by a deliberate mutation check: it records a bug that was never real.

**Every parser of outside input has a "never panics" property.** Each feeds arbitrary input, shaped toward what the parser reads where that helps, and asserts only that it returns: the SSDP decoder, the EDID probe, the LG power-state payload, CEC input ids and OSD-name clamping, and MAC parsing. A sharper invariant goes in where one exists: the clamped OSD name always fits CEC's 14-byte operand. See `docs/build.md` § Lint policy, "Parsers of outside input".

## LG backend testing

The `tisvlay-lg` crate has its own fake SSAP server for testing without a real TV. See [docs/lg/testing.md](lg/testing.md) for details.

### On-hardware triage tooling

[`scripts/probe_power_state_timing.py`](../scripts/probe_power_state_timing.py) complements the in-process LG tests by talking to a real TV. It opens its own SSAP WebSocket using the daemon's stored client key — stop the daemon (or stop the tray/GUI/session, leaving the daemon alone is OK too if it isn't holding the only registration) before running, so two clients don't fight over the same key.

It's a wide-net probe of the SSAP power/screen subscription endpoints. It discovers what the firmware exposes (`getServiceList`), subscribes to a candidate set, fires SSAP `turnOff`, and prints every subscription push with elapsed time from the trigger. It characterized the `processing` / `onOff` discriminator behavior in the `getPowerState` payload — see [docs/lg/firmware-quirks.md](lg/firmware-quirks.md) for the captured payloads that motivated the parser changes.

## Coverage

Measured with `cargo-llvm-cov`, ratcheted in CI.

```bash
just cov          # text summary
just cov-html     # HTML report in browser
just cov-lcov     # lcov.info for VS Code Coverage Gutters
just cov-ratchet  # fails if below baseline (test-ci applies the same baseline)
```

The baseline lives in `justfile` as `cov_baseline_lines`. Bump it on PRs that improve coverage; never lower it. Run `just cov` to see the current number.

CI also uploads its `lcov.info` to [Codecov](https://app.codecov.io/gh/TisVlay/TisVlay) for trends and PR diff annotations. The upload authenticates with GitHub's OIDC token, so no Codecov secret is stored. A PR from a fork gets no OIDC token and uploads without one, which Codecov accepts for forks of public repos. The ratchet stays the gate; Codecov's own checks are informational.

A failing test doesn't hide the report: the local `cov*` recipes run every test (`--no-fail-fast`), render the coverage of what ran, then exit with the test status ("tests failed … coverage reflects a failing run"). `cov-ratchet` checks that status first and fails before comparing, so partial coverage never passes or moves the baseline; `test-ci` stays fail-fast.

CI runs the full check pipeline (`clippy` + `nextest` + doc tests + coverage report) under a single coverage-instrumented build via `cargo llvm-cov show-env --sh`, so all four stages share `target/llvm-cov-target/` instead of recompiling the workspace twice. Every stage runs `--all-features`, same as local `just test`. The `cov_exclude` regex in the justfile excludes the test-only crates, the test server and the screenshot tool from the denominator. Inline `#[cfg(test)]` modules share production source files and are still counted by llvm-cov, so aggregate percentage changes must distinguish added test-source lines from newly covered production lines. See [docs/build.md](build.md) "Build pipeline" for design rationale and upstream tracking.

## Mock backend (tisvlay-mock)

Implements the full `TvBackend` / `TvConnector` / `TvConnection` / `TvDiscovery` trait surface with an in-memory state machine. The mock is always compiled into the daemon — no feature gate. Two constructors split test and production use:

- `new_test_parts()` → `(MockConnector, MockDiscovery, MockHandle)` sharing a fresh state — tests drive discovery and pairing via the handle.
- `new_production_parts()` → `(MockConnector, MockDiscovery)` with no handle — the daemon's production vendor list registers this pair, so production code cannot reach the test hooks. Discovery returns an empty list; pairing falls back to the config shorthand.

Key properties:
- Reports `Transport::Network` and `survives_source_ip_change() -> false` (same paths as LG)
- `subscribe_state()` returns a real `mpsc::UnboundedReceiver<TvState>` pushing cumulative snapshots on every mutation (mirrors LG's SSAP model)
- Pairing state machine matches LG's two-phase flow

### Shared state architecture

The mock's three consumers share a single `Arc<Mutex<MockState>>`. The handle is the test's control surface; the connector and discovery are the trait implementations the world reactor calls.

```mermaid
flowchart TD
    STATE["Arc&lt;Mutex&lt;MockState&gt;&gt;<br/><br/>discovered: Vec&lt;DiscoveredTv&gt;<br/>pairing_outcomes: HashMap&lt;String, PairingOutcome&gt;<br/>live_states: HashMap&lt;String, Arc&lt;Mutex&lt;TvState&gt;&gt;&gt;<br/>subscription_txs: HashMap&lt;String, Vec&lt;Sender&gt;&gt;<br/>+ noop sets, call counters, overrides"]

    HANDLE["MockHandle<br/>(test code)"]
    CONN["MockConnector<br/>(TvConnector trait)"]
    DISC["MockDiscovery<br/>(TvDiscovery trait)"]
    MC["MockConnection<br/>(TvConnection trait)"]

    HANDLE -- "publish_tv()<br/>clear_discovered()<br/>simulate_user_*()<br/>inject_power_state()" --> STATE
    CONN -- "start_pairing()<br/>reads + removes outcome" --> STATE
    CONN -- "connect()<br/>creates connection,<br/>registers state Arc" --> MC
    MC -- "subscribe_state()<br/>registers subscription tx" --> STATE
    DISC -- "discover()<br/>reads discovered list" --> STATE

    REG["VendorReg (daemon serve)<br/>/ Reactor vendor list"] --> CONN
    REG --> DISC

    subgraph "new_test_parts()"
        STATE
        HANDLE
        CONN
        DISC
    end
```

### Pairing state machine

The mock mirrors LG's two-phase pairing flow. `PairingOutcome` is seeded by the test (via handle or config shorthand) before `start_pairing()` consumes it.

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> AwaitingPrompt: start_pairing()
    AwaitingPrompt --> Accepted : PairingOutcome Accept
    AwaitingPrompt --> Rejected : PairingOutcome Reject
    AwaitingPrompt --> TimedOut : PairingOutcome Timeout
    AwaitingPrompt --> Cancelled : cancel / channel closed
    Accepted --> [*] : Credentials returned
    Rejected --> [*] : PairingError Rejected
    TimedOut --> [*] : PairingError Timeout
    Cancelled --> [*] : PairingError Cancelled
```

### MockHandle — test-driven control surface

Tests drive discovery and pairing via `MockHandle`:

```rust
let (connector, discovery, mock) = tisvlay_mock::new_test_parts();

mock.publish_tv(DiscoveredTv::new("lr", "Living Room", "mock://lr", "mock"));
mock.simulate_user_accept("mock://lr");

// Register the parts with the daemon (VendorReg) or the world reactor,
// then start a discovery session / pairing — it auto-accepts.
```

**Methods:**
- `publish_tv(DiscoveredTv)` / `clear_discovered()` / `discovered_count()` — populate/inspect the "network"
- `simulate_user_accept(tv_id)` / `simulate_user_reject(tv_id)` / `simulate_pairing_timeout(tv_id)` — drive pairing
- `set_hardware_id(tv_id, HardwareId)` / `clear_hardware_id(tv_id)` — seed the identity reported by a future connection (applied on every connect, not consumed)
- `set_connect_delay(Duration)` / `clear_connect_delay()` — simulate a slow/unreachable TV
- `inject_power_state(address, PowerState)` — push a power-state change onto a live mock connection. Mutates the in-flight `TvState` and pushes the snapshot through every active subscription for that address, so the world publishes the new state on the wire the same way it would for a real backend-initiated change.
- `inject_power_state_silent(address, PowerState)` — same mutation, no subscription push — simulates a TV whose state drifted without telling us
- `set_screen_on_noop(address, bool)` / `set_screen_off_noop(address, bool)` — make screen commands accept-but-do-nothing, for the retry/escalation dispatch tests
- `cut_link(address)` — end a live connection's stream without a power change, as a network outage does to a TV that stays on
- `set_unreachable(address, bool)` — fail dials with `NetworkUnreachable`, as during that outage
- `set_key_rejected(address, bool)` — make the TV answer dials and turn them down with `NotRegistered`, which is a refusal and not an outage
- `set_screen_off_closes(address, bool)` — make a `screen_off` find the link dead, the way a send is often the first to notice an outage
- `set_power_off_closes(address, bool)` — make a `power_off` find the link dead the same way, with the TV left on
- `set_subscribe_state_fails(address, bool)` — make `subscribe_state` fail with `ConnectionClosed`, as a link that closes between a dial's state read and its subscription does (a poll-only backend's `NotSupported` is the `disable_subscription` config key)
- `set_switch_input_noop(address, bool)` — make `switch_input` accept the switch without acting on it, so an input restore stays pending
- `set_power_off_unreported(address, bool)` — make `power_off` close the link without a standby report first
- `set_initial_power_state_override(address, PowerState)` — power state the next connect reports (e.g., connect straight into standby, CEC-style)
- `screen_on_call_count(address)` / `screen_off_call_count(address)` / `connect_call_count(address)` — assert how many times the backend was actually driven

**Config shorthand:** tests (and dev configs) that don't need fine-grained control can set `pairing = "accept" | "reject" | "timeout"` in the mock vendor config. If both shorthand and handle are set, **the handle wins**.

Each test gets its own `(connector, discovery, handle)` triple from `new_test_parts()` — parallel by construction.

### Running the mock in development

The production daemon registers the mock vendor alongside LG and CEC, so a mock TV can be seeded declaratively via the seed config (see [docs/configs/seed.toml](configs/seed.toml)):

```toml
[[tv]]
name = "Den"
vendor = "mock"
config = { address = "mock://den" }
```

```bash
cargo run --bin tisvlay -- service daemon --seed docs/configs/seed.toml
# or, with the dev defaults (socket, site, state dir):
just daemon-start
```

Boot-config entries are additive seeds; TVs already in the daemon's writable state file win, and anything paired at runtime (e.g., `tisvlay pair` with vendor `mock` and `pairing = "accept"`) persists to the state file regardless.

## Hermetic tests: no host state

A test's outcome must not depend on the machine it runs on: what's running (a dev box with Sunshine or Moonshine), the network (a Nix build sandbox or container with no multicast route, IPv6 off), the session bus, or `TMPDIR`. Production code that reads the host takes its source through a seam, and tests hand in a fake:

| Host dependency | Seam | Test fake |
|---|---|---|
| Sunshine process + `/serverinfo` on loopback | `SessionOptions.sunshine: Arc<dyn SunshineProbe>` | `StaticProbe` (scripted observation) |
| SSDP multicast send | `SearchOptions.destination`, `SharedSearcher::with_destination` | a loopback UDP stand-in |
| Desktop notifications (session bus) | `Notifier::capturing` | the returned toast receiver |
| LG reconnect's fixed SSAP ports | `LgConnection` test-only `reconnect_url` | `FakeSsapServer` |
| TV network-state replies | `FakeSsapServer::set_command_payload` | scripted payloads |
| Consumed D-Bus services | `PrivateBus` + `tisvlay-test` fakes | `FakeLogind`, … |

Supporting rules:

- **Unix sockets** go in `tisvlay_test::socket_tempdir()`, not `tempfile::tempdir()`: a long `TMPDIR` would push socket paths past `sun_path`'s 108 bytes. Other temp files get a private `tempfile::tempdir()`, never a fixed name in the shared temp dir.
- **Tests whose point is the real kernel** (the netlink route lookup, the ACL xattr round trip) don't get a seam, which would test nothing. They derive their expectation from the host's capability (is `::1` bindable?) or skip an environment that refuses the operation outright (`ENOTSUP` / `EPERM` from a sandbox), and stay exact otherwise.
- To check a change really is hermetic, run the test binary in a namespace with no network: `unshare -rn sh -c 'ip link set lo up; target/debug/deps/<test-binary>'`.

## Test infrastructure: two crates

Test-only crates are `publish = false` and split by what they fake:

| Crate | Fakes | Example |
|---|---|---|
| `tisvlay-test` | OS environment (the system tisvlay runs on) | `PrivateBus`, `FakeLogind`, `Relay` |
| `tisvlay-mock` | TV protocol peer (fake vendor backend) | `MockConnector`, `MockHandle` |

There is no separate orchestration crate: integration tests live in each binary crate's own `tests/` directory and boot the real `serve()` entry points — the same functions the production binaries call — on per-test temp sockets. See [Wire-level integration tests](#wire-level-integration-tests).

### How the pieces relate

Each fake sits in a different *direction* relative to the code under test. The test file sits above (drives the daemon through the wire, exactly like a real client), the mock sits across (the TV on the other side of the protocol), and the test crate sits below (the OS environment the daemon runs inside).

```mermaid
flowchart TD
    W["<b>crates/*/tests/</b><br/>wire tests: real zenoh clients<br/>over a per-test Unix socket"]
    D["<b>tisvlay-daemon / tisvlay-session</b><br/>the real serve() stack under test"]
    M["<b>tisvlay-mock</b><br/>fake TV (peer side)<br/><i>MockConnector · MockHandle</i>"]
    T["<b>tisvlay-test</b><br/>fake OS (env side)<br/><i>PrivateBus · FakeLogind · Relay</i>"]

    W -->|"rpcs + subscribers<br/>(zenoh)"| D
    D -->|"TvBackend / TvConnection traits"| M
    D -->|"consumed D-Bus: logind"| T
    W -.->|"drives via MockHandle"| M
    W -.->|"drives via fake emit_*"| T
```

### Rules for deciding where new test code lives

1. **Does it implement a `tisvlay-core` trait?** → `tisvlay-mock`. It's a backend, just a fake one — same tier as `tisvlay-lg` (every daemon registers it), not test scaffolding.
2. **Does it fake part of the OS we don't own (dbus-daemon, logind, a socket link, etc.)?** → `tisvlay-test`.
3. **Does it exercise a binary end to end?** → that binary crate's own `tests/` directory, booting the crate's public `serve()` and asserting over the wire.

### Why these boundaries

**`tisvlay-test` is separate from `tisvlay-mock`** because they answer different questions. A backend-trait-contract test needs `tisvlay-mock` but no `dbus-daemon`; a consumed-D-Bus adapter test needs `PrivateBus` + `FakeLogind` but no TV protocol stack. Split crates let each test pull in only what it needs.

## Test utilities: tisvlay-test

Dev-only crate providing shared infrastructure for the consumed-D-Bus adapters and for breaking zenoh links. Never shipped in release.

### PrivateBus

`PrivateBus::shared()` is one private `dbus-daemon` per test process (via `LazyLock`): one per test under nextest, one shared by a binary's tests under plain `cargo test`. Tests that own a well-known name (a `FakeLogind`) use `PrivateBus::isolated()` instead — a bus of their own, ended when dropped — because name ownership is bus-wide.

```rust
let bus = PrivateBus::shared();
let conn = bus.connect().await?;
```

Key design:
- `PR_SET_PDEATHSIG = SIGKILL` — kernel kills daemon on test crash. The kernel ties it to the *thread* that forked the child, so the fork runs on a dedicated thread that lives as long as the process; forking from the first test's thread would kill the daemon when that test ends under `cargo test`
- Env scrubbing (`DBUS_SESSION_BUS_ADDRESS`, `DBUS_SYSTEM_BUS_ADDRESS`, `DBUS_STARTER_*`) — isolates from user session
- `Builder::address(...)` — bypasses zbus's `OnceCell` connection cache
- Needs `dbus-daemon` on `PATH` (the Nix dev shell provides it) and says so plainly when it's missing

### Fake D-Bus services

Hand-rolled stubs for the system services tisvlay consumes over D-Bus:

| Fake | Real service | Consumed by | Key capability |
|------|-------------|-------------|----------------|
| `FakeLogind` | `org.freedesktop.login1` (Manager and one graphical Session) | daemon's logind watcher (`watch_logind`), session service's lock watcher | `Inhibit` + `PrepareForSleep`, `PrepareForShutdown` with a `ScheduledShutdown` it can set, a `LockedHint` it can toggle, and a session that can start logged out and log in (`SessionNew`) while others end (`SessionRemoved`) |

Register on any bus connection:

```rust
let logind = FakeLogind::register(&conn).await?;
logind.emit_prepare_for_sleep(true).await?;
logind.set_locked(true).await?;  // simulate lock
```

### Relay

`Relay` sits between a zenoh client and the service socket it dials, so a test can break the link the way the OS does while the service keeps its zenoh session:

- `cut()` closes every forwarded connection, as when a link's lease expires after the PC wakes: the service's tokens go and come back under the same session.
- `stall()` stops forwarding without closing anything, as when systemd freezes the client's slice before a sleep.
- `drop_batch_containing(marker)` drops the next zenoh batch carrying `marker`, losing one sample while the link stays up.

It forwards whole batches using the stream link's length prefix. While stalled or cut, it closes new connections at once rather than leaving them unanswered, since a connect that never hears back holds a zenoh session's close until its open timeout.

```rust
let relay = Relay::start(&dir.path().join("relay.sock"), &service_socket);
let client = DaemonClient::connect(relay.front(), "t").await?;
relay.cut();
relay.restore();
```

## Wire-level integration tests

Each binary crate's `tests/` directory boots the real stack and drives it exactly like a production client: `tisvlay_daemon::serve()` (and `tisvlay_session::serve()` where the user subtree is involved) on a Unix socket inside a per-test `tisvlay_test::socket_tempdir()`, the mock backend registered via `VendorReg`, and one or more real zenoh client sessions opened against the socket. **The wire is the observable contract** — tests assert on published samples and rpc replies, never on world internals.

### Wiring

```mermaid
flowchart TD
    subgraph PROCESS["Test binary process"]
        subgraph STACK["tisvlay_daemon::serve(&socket, site, vendors, …)"]
            WORLD["world reactor<br/>(bevy_ecs)"]
            BRIDGE["wire bridge<br/>(queryables + cached pubs)"]
        end
        SOCK[/"tempdir Unix socket"/]
        CLIENT["zenoh client Session<br/>(test assertions: get / subscribe)"]
        MH["MockHandle"]
        BUS["PrivateBus + FakeLogind<br/>(logind adapter tests only)"]
    end

    BRIDGE <--> SOCK
    CLIENT <--> SOCK
    MH -.->|"shares Arc&lt;Mutex&lt;MockState&gt;&gt;"| WORLD
    BUS --> WORLD
```

The shared setup helper in `tisvlay-daemon/tests/it/wire.rs` is the template (`wire()` is `wire_with_store(false)`):

```rust
async fn wire_with_store(store: bool) -> Wire {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("w.sock");
    let store = store.then(|| dir.path().join("daemon.toml"));
    let (connector, discovery, handle) = new_test_parts();
    let stack = tisvlay_daemon::serve(
        &socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                .with_discovery(Arc::new(discovery)),
        ],
        store.as_deref(),
    )
    .await
    .unwrap();
    let client = zenoh::open(bootstrap::client_config(&socket).unwrap())
        .await
        .unwrap();
    Wire { _dir: dir, socket, stack, handle, client, site: "t".into() }
}
```

### Test inventory

- `tisvlay-world/tests/it/` (`world.rs`, `automation.rs`, `dispatch.rs`, `carrier.rs`, `connector_match.rs`, `device.rs`, `held_wake.rs`, `link_recovery.rs`, `pairing_profiles.rs`, `power_edge.rs`, `reload.rs`, `remote_keys.rs`, `store.rs`, `wake_list.rs`) — **headless world tests**, one level below the wire: drive the `Reactor` with commands and the mock handle, assert on the `WireEffect` tap (`spawn_reactor()` in `tests/it/support/mod.rs`). No zenoh at all — connect/backoff, dispatch escalation, carrier scoping, and pairing/profile logic without socket ceremony.
- `tisvlay-daemon/tests/it/wire.rs` — the core wire contract: add-tv + late-client hydration via history, typed rpc errors, volume/input/backlight/screen round-trips, store-backed restart, the display connector setting scoping DPMS over a fake sysfs tree, a connector match remembered across a restart, the displays listing (those three through `serve_with_displays`, which runs the desktop probe over a sysfs root the test builds; `serve` runs none and lists no displays), settings rpcs, re-pair, streamed discovery replies, DPMS-driven profile actions, remove + delete samples, pairing progress liveliness + cancel.
- `tisvlay-daemon/tests/it/profiles.rs` — system-profile CRUD with reference guarding, per-TV profile resolution, discovery sessions, vendor catalog queryables.
- `tisvlay-daemon/tests/it/cec.rs` — CEC parity over the wire, driven by the real `CecConnector` against `FakeCecLink` (the `test-link` seam): Connected ≠ power, wake-in-place, no link flap through a power cycle. See [docs/cec/testing.md](cec/testing.md).
- `tisvlay-daemon/tests/it/greeter.rs` — the greeter contract (timeout key + idle puts driving system-profile actions, and a restarted daemon acting on an idle greeter's cached sample), the `automate_when` gate, and the session's stream mirror.
- `tisvlay-daemon/tests/it/logind.rs` — consumed-D-Bus adapter: `FakeLogind` on a `PrivateBus` drives sleep/resume end to end (signal → system event → stock profile → mock backend → state publish on the wire), and a reboot after them to the profile's `on_reboot`.
- `tisvlay-daemon/tests/it/liveliness.rs` — a client session over the daemon's socket sees the daemon's liveliness token.
- `tisvlay-daemon/tests/it/access.rs` — socket-permission flips against a live daemon: granting or revoking access mid-run, the kernel-level path a seat ACL change takes.
- `tisvlay-daemon/tests/it/supervisor.rs` — the stack supervisor: a dead core task ends the stack with an error, and an ordered shutdown flushes the store's pending write.
- `tisvlay-daemon/tests/it/wakeup.rs` — the wake list the daemon writes beside its socket for the wakeup unit.
- `tisvlay-daemon/src/seat/tests.rs` — private logind manager/seat/session objects drive the real seat-access watch against a temporary Unix socket. Assertions inspect socket/directory ACLs, qualification gates, user switches, empty seats, seat add/remove, read-failure holding, and periodic repair. Only the private watch's resync interval is shortened; production retains its five-minute cadence.
- `tisvlay-greeter/src/lib.rs` (`tests`) — real Zenoh router/cache tests cover startup presence, timeout hydration, idle/resume deduplication, history replay, the clean exit, and the failed one of a watch that ends while idle. The other failed exit, a closed session, has no test: the greeter opens its own session, and neither a stopped router nor a restarted daemon closes it. An idle-watch factory supplies transitions without a compositor; separate virtual-time tests cover Wayland retry and Mutter fallback decisions. Filesystem discovery takes explicit directories, with no test-runner environment mutation.
- `tisvlay-gui-app/src/dbus.rs` (`tests`) — isolated buses verify GUI properties, all Application activation methods, cold tokens, name ownership, and duplicate-instance handoff. Zbus reports a taken name as `Error::NameTaken`, which must follow the proxy-activation path. Warm/dropped-window activation assertions share the existing Slint event-loop initializer.
- `tisvlay-session/tests/session.rs` — the two-socket gateway: a `Rig` boots daemon + session service and holds both client sessions a real user client holds. Covers gateway isolation (`user/**` never transits the system peer), lock/unlock/idle dispatch through user profiles, the lock watcher (via `FakeLogind`'s `LockedHint`), user-store persistence, and the idle-timeout watch.
- `tisvlay-tray/tests/settings.rs` — the tray settings service end to end: SDK `TrayClient` ↔ headless `serve_settings` through the session service's user-socket peer, including the supervised client-mode serve link.
- `tisvlay-tray/src/lib.rs` (`orchestration_tests`) — real daemon/session stacks drive the tray's view through the SDK clients (`follow_services`), the command dispatcher, the per-TV click queues, scroll coalescers, and captured notifications (pairing, liveliness, a TV becoming unreachable). What the tray leaves untold is in `news.rs`'s unit tests, since a quiet window in real time proves little. A private handle adapter substitutes an in-memory tray for ksni updates without changing RPC or subscription behavior. Daemon-lifetime changes must discard old TVs and system profiles; the session-owned user catalog is independent.
- `tisvlay/tests/it/client.rs` — the GUI-facing SDK against a live daemon + session service: mirror hydration into `TvInfo`, watcher events, rpcs, profile bodies, connect-before-daemon resilience, the release check, and discarding cached TVs/profiles across daemon lifetimes.
- `tisvlay/tests/it/conformance.rs` — the cases every mirror must pass, through a `Relay`: each SDK client against a fake service (`tests/it/fake.rs`) across a cut link, a stalled then cut link, a restart, a delete while down, a record re-created under its key, a sample lost within a lifetime, a TV key arriving before its identity, and an assignment for a TV the daemon doesn't have; and the services' mirrors of each other against the real daemon and session, with the session's system link through the relay. A case the code fails today is `#[ignore]`d with the reason, until the change that fixes it turns it on.
- `tisvlay-cli/tests/it/workflows.rs` — the actual CLI binary against socket-scoped daemon/session stacks and the mock backend: command dispatch, pairing, TV controls, system/user profile operations, stream sources, JSON/human output, reload reporting, and unsuccessful exits for malformed input and RPC refusals. Each subprocess has a deadline and is killed if its test future is dropped.
- `tisvlay-cli/tests/it/services.rs` — `tisvlay service daemon` and `tisvlay service session` as real processes, the way their units start them: the service entry points, the CLI's dispatch to them and the logging init.
- `tisvlay-cli/tests/it/completions.rs` — each shell's completion registration script, so a `clap_complete` bump that changes the template fails here.

### Zenoh testing gotchas

- **Multi-threaded runtime required.** zenoh's runtime layer rejects Tokio's current-thread scheduler, so every test that opens a zenoh session must be `#[tokio::test(flavor = "multi_thread")]`.
- **No cross-key sample ordering.** Per-key publishers give no ordering guarantees across keys — e.g., the enrollment dial's `link{connected:false}` can land after the first power reading. Tests drain **one subscriber** with a combined predicate (`recv_until(&sub, |sample| ...)` tracking all the conditions in closure state) instead of waiting on multiple subscribers sequentially.
- **A get matching zero queryables completes instantly with no reply.** The bridge may still be declaring its queryables right after `serve()` returns, so the shared `call()` helpers retry the no-reply case under a deadline. Only the first rpc after boot needs this; a reply (even an error reply) proves the queryable is up.
- **Hydration is subscriber-history-only.** The daemon's cached publications replay to late joiners only through an `AdvancedSubscriber` with history enabled (`.history(HistoryConfig::default().detect_late_publishers())`). A plain subscriber sees only live samples; a `get` does not serve the cache.
- **Deadline-bounded drains, not sleeps.** `recv_until` / `assert_no_sample` helpers time out against a deadline and panic with everything they saw, so a hang produces a diagnosable failure instead of a silent stall.

## The tray's translations

Two tests in [`crates/tisvlay-tray/src/i18n.rs`](../crates/tisvlay-tray/src/i18n.rs), and one rule for every other test:

- **Every string shown is a message in the template.** In the crate's unit tests a thread-local switch makes the tray's `gettext` return its message between `⟦` and `⟧` and remember it. The test renders the title, tooltip, menu and notifications across the states. It fails on a letter outside the brackets that isn't a fixture's name or the brand (a string that bypassed `gettext`), on a message asked for that the committed template lacks (one the extraction can't read, or a stale template), and on a template message nothing showed. A new state or message is added to its fixtures.
- **A bound catalog translates.** The real lookup, through glibc: the test compiles a catalog with `msgfmt` and reads it in a child process, a second run of itself under `en_US.UTF-8`, so its own process's locale is never set. It needs gettext's `msgfmt` on `PATH` and that locale installed, and fails without them: the dev shell has both, the `ci` job installs them, and the Nix check phase is given a locale archive.
- **No test sets the locale in its own process.** That is why a test that finds a menu item by its English label passes on any machine ([i18n.md § The tray's domain](i18n.md#the-trays-domain)).

## Wayland transport testing

`tisvlay-runtime/src/wayland/tests.rs` runs a minimal `wayland-server` display over a Unix socket pair, not the user's compositor. It advertises seat/idle-notifier globals, records requested timeouts and bound versions, and emits real idle/resume events. Tests verify tag forwarding, version caps, missing globals, closed sockets, compositor disconnect, and stopping the watch when its handle drops. The server has its own stop pipe and joins its thread at teardown. Environment-based connection errors run in a deadline-bounded child process with isolated Wayland variables; no test mutates the test runner's environment. Server bindings are dev dependencies only.

```bash
cargo nextest run --workspace --all-features -E 'package(tisvlay-runtime) & test(/^wayland::tests::/)'
```

## GUI testing (i-slint-backend-testing)

`tisvlay-gui-app/tests/` instantiates an `AppWindow` against synthetic models and queries the element tree via `i_slint_backend_testing::ElementHandle`. These tests use `init_no_event_loop()` — multiple `#[test]` functions per binary; no daemon, no wire, no event loop. Best for "does the UI render the right thing for this state?" assertions.

Worker-to-UI updates can use `init_integration_test_with_system_time()`: it enables Slint's simple event loop so a test can queue a real `invoke_from_event_loop` update, enqueue quit, then drain the loop with `slint::run_event_loop()`. The initializer is once per process, so keep event-loop-dependent assertions together or share one process-scoped setup. The registered-callback workflow test owns this initializer and shares it with the edit-pane update assertions. It drives the production callback registrar against socket-scoped mock daemon, session, and headless tray-settings services. Scenarios cover wizard pairing/retry/re-pair, manual entry, MAC adoption, edit-form saves, TV controls, system/user profile editing, notification settings, reload, and surfaced errors; test notifications are captured rather than sent to the desktop. Bounded UI predicates and SDK state watchers wait for actual completion. Sequential profile edits use the production profile-change handlers to refresh the editor cache after each observed write, matching the state watcher's role in the application. `cargo test -p tisvlay-gui-app --lib` verifies this coexists with the no-event-loop unit tests.

The same initializer also hosts a separate-window watcher scenario running the real `state_watch::watch` loop. Clients start before their services; assertions cover late service appearance, live TV/profile/settings updates, selected-editor refresh, service loss, and daemon/tray restart recovery. This scenario never calls profile-change handlers or pushes snapshots itself: the production watcher must synchronize the UI. Its watcher task is aborted and awaited during teardown, and service stacks are shut down explicitly.

```rust
use slint::{ModelRc, SharedString, VecModel};
use tisvlay_gui::{AboutComponentRow, AppWindow, Pane};

#[test]
fn diagnostics_button_announces_its_label() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().unwrap();
    app.set_about_components(ModelRc::new(VecModel::from(vec![/* synthetic rows */])));
    app.set_active_pane(Pane::About);

    let elem = ElementHandle::find_by_accessible_label(&app, "Diagnostics").next().unwrap();
    assert!(elem.is_valid());
}
```

### Required build env

Slint's compiler embeds element-id metadata only when asked to **at build time** (when `slint_build` runs in `build.rs`). Without it, `find_by_element_id` / `accessible_id()` silently return nothing and tests look like they "found no elements."

`crates/tisvlay-gui/build.rs` turns it on for every profile except release-derived ones (`CompilerConfiguration::with_debug_info`), so `just build`, bare `cargo test`, rust-analyzer, IDE check-on-save and CI all get it with no environment variable, while shipped builds leave the extra code out. The build script's setting overrides `SLINT_EMIT_DEBUG_INFO`.

### Naming conventions

- `accessible-label` (translated via `@tr(...)`) — the screen-reader announcement; defaults to the visible text on button primitives. Tests query via `ElementHandle::find_by_accessible_label`.
- `accessible-id` (literal, untranslated, `<pane>-<element>`) — the stable test selector. Tests query via `ElementQuery::match_predicate(|e| e.accessible_id() == ...)` until upstream adds a direct finder ([slint-ui/slint#9940](https://github.com/slint-ui/slint/pull/9940) shipped the property; finder remains TBD).

Slint propagates accessibility properties to descendants, so an `accessible-id` query returns one hit per descendant of the target widget — see `tisvlay-gui-app/tests/it/support.rs` for `find_by_accessible_id` (returns the first match) and `count_by_id` (renders-or-not check).

### Driving keys

The testing backend has no event loop and no public key helper, but `slint::Window::dispatch_event` needs neither: a `KeyPressed`/`KeyReleased` pair runs Slint's capture and bubble handlers and its own Tab traversal synchronously. `tisvlay-gui-app/tests/it/support.rs` wraps it: `press(&app, Key::Tab)`, `press_text` for typed characters, `press_shift_tab`, which holds Shift around a Tab the way a keyboard or a gamepad's shoulder button does (`Key::Backtab` never arrives from a real window), and `press_alt`, which holds Alt around a key for the history's shortcuts. The mouse's back and forward buttons arrive through a winit hook the testing backend doesn't have, so `navigation.rs`'s `mouse_step` does what the hook and Slint do with one: it calls the `back` or `forward` handle `wire_history` returns, as the hook does on the press, then dispatches the press and, a turn later, the release, so the change handlers the step set off run in the press's dispatch, before the step's landing, as they do in the window ([docs/gui/remote-navigation.md](gui/remote-navigation.md#landings-and-anchors)); the handles' `position` reads the history's cursor. Each ends with `settle()`, which advances the mock clock a frame and fires due timers, so deferred focus, synthesized keys and the shell's 1 ms request fallbacks set off by the dispatch have run before the assertion. A fallback set off by work a timer did, as a history step's landing is placed a tick after the step, comes due in the next `settle()`: a test reads a step's landing after a second one, which `mouse_step` takes itself. Focus is read through its ring: `navigation.rs`'s `ring_on(&app, id)` finds the control's `FocusRing` (the element id ends in `::ring`) and reads `computed_opacity()`, and `tab_to` Tabs until a given ring shows. A control without a ring is observed through what it does: Return on a switch fires its callback and flips `accessible_checked()`, typed text lands in a field's `accessible_value()`. Prefer effects on state the test set up itself. The arrows need the key router: `bind_key_router(&app)` binds `Nav.step`, `row-step` and `stop-step` to the synthesized-Tab walks production uses, and `key_seen`/`recover_if_unhandled` around a dispatch reproduce the winit hook's focus-loss watch ([docs/gui/remote-navigation.md](gui/remote-navigation.md)). `record_navigation` wires the sidebar's `navigate` to `active-pane` so a pane switch works without the app's history. In couch mode Tab cycles the panes, so a couch-mode test gets to a control with the arrows. `ElementQuery` skips elements scrolled out of a scroll view's viewport, and the testing window starts small, so a test that reaches for a control deep in a pane sizes the window tall first (`make_tall`, `app.window().set_size(...)`).

### Narrow windows

`tests/it/one_column.rs` holds the narrow window, couch mode's and a desktop's tiled narrower than it declares ([gui/remote-navigation.md](gui/remote-navigation.md#one-column)): nothing of the TVs and Profiles panes drawn outside the window on either side of the switch to one column, the switch at the same width in both modes, the keys, a pointer and a resize across it in each, the pairing wizard, a dialog and a click-through met from one column, About and Settings at the same narrow windows, and the rows of a line wrapped under another (About's release chip, the wizard's manual entry). `support::overruns` finds what is drawn past the window's edge, and a label squeezed past its button. The suite fills the window from the generated Slint types (`TvViewModel`, `ProfileRow`, `ProfileFieldEntry`), the crate's state conversion being private. A test that reads where many elements are walks the tree once and keeps what it needs (`ElementHandle::visit_descendants`): every `find_by_accessible_id` is a walk of its own. The walk, as every query, passes over what isn't shown, so what it finds is what is drawn, and a window checked with it is made tall enough that nothing scrolls.

### The screenshots' tool

`tests/it/screenshots.rs` runs the screenshots' tool (`tisvlay-screenshots`, [book/README.md § Screenshots](book/README.md#screenshots)) twice into temporary directories and compares the pictures byte for byte: the tool keeps the window's clock, so what the window animates stands at the same place in each run. It compares two runs on one machine, never the pictures in the repository, whose fonts and icon theme are those of the machine that made them. The module is built only with the `screenshots` feature, which every test run turns on with `--all-features`.

### What we deliberately don't do

- **No pixel-snapshot tests.** Slint upstream ships none in `i-slint-backend-testing`, ecosystem research consistently flags pixel diffs as the most flake-prone test type, and the alternative (software renderer + bundled fonts + tolerance threshold) is heavy maintenance for low signal. Tabled in `docs/ideas/` if a real need surfaces.
- **No MCP-driven CI tests.** Slint's MCP server is a dev-time introspection surface; `.claude/slint.md` documents the reliability quirks. Tests use the in-process testing backend exclusively.

### Pin

`i-slint-backend-testing` is pinned exactly to the Slint version in `tisvlay-gui-app`'s Cargo.toml because the crate's README warns "preliminary API, no semver" — it moves test helpers between modules across minors (e.g. [slint-ui/slint#11516](https://github.com/slint-ui/slint/pull/11516)), so upstream bumps are treated as breaking and re-pinned deliberately.

## Test observability

The world suite captures the reactor's own log lines with `spawn_reactor_capturing_logs()` (`tests/it/support/mod.rs`): a subscriber scoped to the reactor's task, returned as a `Logs` handle to assert on with `logs.contain("…")`. Scoped, so it works under plain `cargo test` too, where a process-wide subscriber is first come, first served.

### #[traced_test] — per-test log capture

Installs a subscriber that captures all `tracing` events. On failure, dumps them to stderr. On success, discards.

```rust
use tisvlay_test::traced_test;

#[traced_test]
#[tokio::test]
async fn my_test() {
    // ... test code ...
    assert!(logs_contain("expected log message"));
}
```

The `no-env-filter` feature is pinned so events from dependency crates (tisvlay-mock, tisvlay-test, the daemon) are captured — the upstream default only captures the test binary's own crate.

### tracing-mock — observability regression tests

Assert that production code emits specific spans/events with the right fields. Catches refactors that silently remove instrumentation. They live next to the code they pin (the mock's in `tisvlay-mock/tests/it/tracing_regressions.rs`), with `tracing-mock` as that crate's dev-dependency.

```rust
use tracing_mock::{expect, subscriber};
use tracing::subscriber::set_default;

#[test]
fn publish_tv_emits_instrumented_debug_event() {
    let (sub, handle) = subscriber::mock()
        .new_span(expect::span().named("publish_tv").with_fields(
            expect::field("tv_id").with_value(&tracing::field::display("lr")),
        ))
        .enter(expect::span().named("publish_tv"))
        .event(expect::event().at_level(tracing::Level::DEBUG))
        .exit(expect::span().named("publish_tv"))
        .drop_span(expect::span().named("publish_tv"))
        .run_with_handle();

    let _guard = set_default(sub);
    // ... drive code that emits the span ...
    handle.assert_finished();
}
```

## Deterministic time

`tokio::time::pause()` + `advance()` enables tests to control the clock without real sleeps.

Use `#[tokio::test(start_paused = true)]` — no explicit `pause()` needed.

**Caveat:** zenoh and zbus both run internal timers that don't cooperate with Tokio's paused clock, so wire tests and consumed-D-Bus tests run in real time. The mitigation is deadline-bounded drains (`recv_until` and friends) rather than fixed sleeps, so waits end as soon as the expected sample arrives.

## Known constraints

### D-Bus name ownership is bus-global

A fake D-Bus service (`FakeLogind`) claims a well-known name, and only one owner can exist per bus. Plain `cargo test` runs a binary's tests concurrently in one process, so two tests registering the same fake on `PrivateBus::shared()` would claim each other's name. Any test that owns a name therefore takes `PrivateBus::isolated()`; `shared()` is for tests that only connect or use unique object paths.

### Real-time waits in wire tests

Deterministic time doesn't apply to zenoh or zbus round-trips, so wire tests wait on real time. Every wait is a bounded drain with a deadline and a diagnostic panic — no bare `sleep`-then-assert.

## Architecture decisions

These document **why** the framework is shaped this way:

1. **Private dbus-daemon per test process** (`PrivateBus::shared()`, via `LazyLock`): one per test under nextest, one per binary under plain `cargo test`, never shared across binaries. Avoids zbus's `OnceCell` connection cache.

2. **`parking_lot::Mutex` for MockState** (not `tokio::sync::Mutex`, not `std::sync::Mutex`). Brief critical sections never held across `.await` — async mutex overhead unnecessary. `parking_lot` over `std` because it has no poison state, which eliminates `.expect("…poisoned")` boilerplate at every call site. Migration applies workspace-wide for short non-async critical sections.

3. **Rust-native fakes** (not Python dbusmock). Keeps toolchain Rust-only; zbus `ObjectServer` is expressive enough for the few services we mock.

4. **The wire is the contract.** Integration tests boot the real `serve()` and assert on zenoh samples and rpc replies — never on world internals. This keeps tests honest about what clients can actually observe, and lets the world's internals refactor freely. The headless world tests get one privileged tap (`WireEffect`), which is itself the world's output boundary.

5. **Handle wins over shorthand.** When both `MockHandle::simulate_user_*` and the config `pairing = "..."` shorthand are set, the handle takes precedence — it's the authoritative state machine input.

6. **`no-env-filter` on tracing-test.** Without it, events from dependency crates are invisible in test output. This is a non-obvious default that caused a test failure before being pinned.

## Future work

Deferred until the framework matures or a specific need arises:

- **Mutation testing** and **fuzzing** are filed as ideas: [mutation-testing.md](ideas/mutation-testing.md) and [parser-fuzzing.md](ideas/parser-fuzzing.md).
- **Benchmark infrastructure** (`criterion`, `bencher`) — ad-hoc measurement is script-driven today (`scripts/bench_wake.py`, the triage scripts); a maintained benchmark suite waits for a recurring performance question.
