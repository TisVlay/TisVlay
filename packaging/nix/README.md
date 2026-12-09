# tisvlay — Nix packaging

Nix packaging for tisvlay: the Rust package derivation, the NixOS module, and an integration test that boots everything in a VM. The definitions are the flake's outputs. Plain Nix reaches the same outputs through [`default.nix`](../../default.nix) at the repository root, a [flake-compat](https://github.com/NixOS/flake-compat) shim pinned in `flake.lock`: `nix-build -A default` builds the package, and `import` of the repository gives `nixosModules.default`, `packages.<system>` and the rest, so both kinds of user build the same derivations, the cached release builds included.

## Contents

| File | Purpose |
|---|---|
| [`package.nix`](package.nix) | `rustPlatform.buildRustPackage` derivation for the workspace. |
| [`module.nix`](module.nix) | NixOS module wiring the system daemon, the wakeup unit, the user services (session, tray, optional greeter) and the CEC adapter units. |
| [`cargo-about.nix`](cargo-about.nix) | The pinned cargo-about the build's license report needs. |
| [`slint-runtime.nix`](slint-runtime.nix) | The libraries the GUI and the idle watchers load at run time, shared by the package's rpath and the dev shell. |
| [`slint-viewer.nix`](slint-viewer.nix) | The dev shell's Slint viewer, built at the workspace's Slint version. |
| [`pulse8-cec.nix`](pulse8-cec.nix), [`pulse8-cec-disarm-on-disconnect.patch`](pulse8-cec-disarm-on-disconnect.patch) | The in-tree Pulse-Eight CEC driver built as an out-of-tree module, with its disconnect fix (`cec.pulse8.enable`). |
| [`test.nix`](test.nix) | `pkgs.testers.runNixOSTest` — boots a VM with the module enabled and asserts daemon startup, the socket and its access model, the CLI probes, the sleep integration, and `systemd-analyze` posture. |

Companion files outside this directory:

| File | Purpose |
|---|---|
| [`../../default.nix`](../../default.nix) | flake-compat shim: the flake's outputs for plain Nix (`nix-build`, `import`). |
| [`../systemd/tisvlay-daemon.service`](../systemd/tisvlay-daemon.service) | Distro (.deb/.rpm/.archlinux) unit file. Hardening kept in sync with `module.nix`. |
| [`../systemd/`](../systemd/) | The other distro units: the session, tray and greeter (plasma-login and GDM) user services, unhardened (see "User services" below), the wakeup unit, and the GUI's D-Bus activation file. |
| [`../scripts/{post,pre}install.sh`](../scripts/) | Distro package lifecycle hooks — create the `tisvlay` system user, reload systemd and enable the units. |

## Using the module

```nix
{
  inputs.tisvlay.url = "github:TisVlay/TisVlay";
  outputs = { nixpkgs, tisvlay, ... }: {
    nixosConfigurations.mybox = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        tisvlay.nixosModules.default
        { services.tisvlay.enable = true; }
      ];
    };
  };
}
```

The user-facing recipes, the plain-Nix `import` and the cached release builds included, are the book's [Installation](../../docs/book/src/getting-started/installation.md#nixos-module) page. Without flakes, the module is also importable by path, `"${src}/packaging/nix/module.nix"`, which skips the flake-compat evaluation.

Authoritative option reference: read [`module.nix`](module.nix) directly — every option has a docstring; the book's option table has the user-facing subset.

## Binary cache

Release builds of the flake's package are in the public [tisvlay.cachix.org](https://app.cachix.org/organization/tisvlay/cache/tisvlay) cache (public key `tisvlay.cachix.org-1:pa9AnLlywwXfm4cwUzRD1afQh2VbGTbYF6a9iQgzb/g=`), for x86_64-linux and aarch64-linux.

- **What's pushed:** `packages.${system}.default`, built from the flake's own `flake.lock`, and only its runtime closure. Build-only paths such as the vendored crate sources stay out, and so does anything cache.nixos.org already serves. Each build is pinned as `<tag>-<system>` (e.g. `v0.3.1-x86_64-linux`), keeping one revision, so eviction can't drop a release, and a re-pushed tag moves the pin to its new build. The module's default `package` builds against the host's nixpkgs, so it never matches the cache; using the cache is opt-in (the book's install guide, "Prebuilt binaries"). Users who keep the default build locally, as before.
- **When:** the `nix-cache` job in [`release.yml`](../../.github/workflows/release.yml) runs on every `v*` tag push, beside the distro package build. Nothing on `main` or in pull requests is pushed.
- **Access:** the push token (`CACHIX_AUTH_TOKEN`) lives in the `cachix` environment, which only admits `v*` tags. The job builds from cache.nixos.org alone and never substitutes from this cache, so it only writes to it.
- **Budget:** Cachix's free open-source plan holds 5 GB and evicts the least recently used paths past that. Paths already on cache.nixos.org aren't stored again.
- **Why Cachix:** its open-source plan allows anonymous reads. FlakeHub Cache is paid-only and needs an authenticated client (`determinate-nixd login`), so only logged-in Determinate Nix users would get hits.
- **Opt-in, by design:** a cache only hits when the user's derivation hashes to what CI built, which means the flake's package from *our* `flake.lock`. The module's default package builds against the host's nixpkgs and never matches, and it stays the default: it shares the system's libraries, the host's security updates reach it, and the GUI's OpenGL renderer stays paired with the system's Mesa. Users who want prebuilt binaries set `services.tisvlay.package` to the flake's package and accept a second set of runtime libraries (the book's Installation page has the steps).

## How the package builds

- `cargoLock.lockFile = ../../Cargo.lock` rather than `cargoHash`. Local workspace → no re-hashing needed on every dependency bump.
- `useNextest = true`. `cargoNextestHook` pulls in `cargo-nextest` automatically; `nativeCheckInputs` just needs `dbus` (the integration tests spawn a private `dbus-daemon`).
- Production build ships **default features only**, matching the `justfile`'s `package-build` recipe (cross-distro pipeline: see [`../README.md`](../README.md)). Tests still run with `--all-features` via `cargoTestFlags`.
- All internal `[workspace.dependencies]` entries carry the workspace version alongside `path = "..."` so `cargo package` can resolve the published manifest layout. See [`../../Cargo.toml`](../../Cargo.toml).

## Security posture

`tisvlay-daemon.service` is hardened to an `systemd-analyze security` score of **≤ 2.0** ("OK" band, currently 1.3).

Directive families applied in `module.nix`:

- **Filesystem/privilege**: `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `PrivateDevices`, `NoNewPrivileges`.
- **Network**: `RestrictAddressFamilies = AF_UNIX / AF_INET / AF_INET6 / AF_NETLINK`. Netlink is required for the carrier/route watcher (see [`../../docs/watchers/network.md`](../../docs/watchers/network.md)).
- **Kernel surface**: `ProtectKernelTunables/Modules/Logs`, `ProtectControlGroups`, `ProtectHostname`, `ProtectClock`, `ProtectProc=invisible`, `ProcSubset=pid`.
- **Syscalls**: `SystemCallArchitectures=native`, `SystemCallFilter=@system-service ~@privileged ~@resources`.
- **Capabilities**: `CapabilityBoundingSet=`, `AmbientCapabilities=` (empty → drop all). Daemon runs as unprivileged system user.
- **Hygiene**: `LockPersonality`, `MemoryDenyWriteExecute`, `RestrictRealtime`, `RestrictSUIDSGID`, `RestrictNamespaces`, `UMask=0077`, `RemoveIPC`.

Remaining deductions in the ~1.3 residual are intrinsic to a network-facing daemon: `PrivateNetwork` can't be `true` (needs to reach TVs), `AF_INET*` must stay allowed (WebSocket + WoL), `IPAddressDeny` isn't practical across heterogeneous home networks.

### Checking locally

```bash
# Score the generated system unit:
systemd-analyze security --offline=true \
  "$(nix eval --impure --raw --expr '
    (import <nixpkgs> {}).nixos {
      imports = [ ./packaging/nix/module.nix ];
      services.tisvlay.enable = true;
      # ... stubs required by nixos builder: stateVersion, boot, fs
    }' ).config.systemd.units."tisvlay-daemon.service".unit"/tisvlay-daemon.service

# Or score the distro unit directly:
systemd-analyze security --offline=true packaging/systemd/tisvlay-daemon.service
```

## VM test

```bash
nix flake check                              # full check suite, includes VM
nix build .#checks.x86_64-linux.vm --no-link # VM test in isolation
```

The test boots a minimal NixOS VM with `services.tisvlay.enable = true` and asserts:

1. `tisvlay-daemon.service` reaches `active (running)`.
2. The zenoh socket is `0660 tisvlay:tisvlay` in a `0750` runtime directory.
3. `tisvlay status` reaches the daemon, `tisvlay vendor` lists the LG backend, and `tisvlay list` runs.
4. A user in `services.tisvlay.users` can reach the socket; any other user can't traverse the runtime directory.
5. `tisvlay-session.service` and `tisvlay-tray.service` user unit files are loaded.
6. The polkit rule letting the daemon put the machine to sleep is installed, and the TV remote's power keys are dropped from the compiled hwdb.
7. `tisvlay-wakeup.service` is wanted by `sleep.target` and runs both halves.
8. `/var/lib/tisvlay/` exists with owner `tisvlay:tisvlay`.
9. `tisvlay` user exists with a system-range UID (< 1000). Exact value is NixOS-allocated unless pinned via `services.tisvlay.uid`.
10. `systemd-analyze security tisvlay-daemon.service` score ≤ 2.0. The full breakdown is logged via `machine.log()` so the VM build log preserves which settings pass / fail without a manual re-run.

**Deliberately not covered**: `tisvlay-session` / `tisvlay-tray` auto-start via `graphical-session.target`. Exercising that path needs a real display manager in the VM. The units are verified to load (they are reachable via `systemctl --global`) but not executed.

## Consistency with distro packaging

These hardening directives are mirrored in [`../systemd/tisvlay-daemon.service`](../systemd/tisvlay-daemon.service), so .deb/.rpm/.archlinux installs hit the same `systemd-analyze` score as NixOS.

The journal matches too: the module sets `RUST_LOG` only when `services.tisvlay.logLevel` is given, so by default the services keep the filter the distro units run with (errors from any crate, `info` from TisVlay's). A level replaces that filter for every crate, third-party ones included.

NixOS-only (not backported):

- **UID/GID pinning** via the module option. Distros use `groupadd --system` and `useradd --system` in [`postinstall.sh`](../scripts/postinstall.sh); the assigned UID varies by distro convention.
- **Declarative `settings` rendering**. Distros expect a mutable `/var/lib/tisvlay/daemon.toml`, written by the daemon as TVs are paired.

**If you change hardening in one place, change both.** The files carry a comment pointing at their sibling for this reason.

## User services

`systemd.user.services.tisvlay-session` and `.tisvlay-tray` are intentionally left with the default systemd sandbox posture. They need access to the Wayland socket, `ksni` tray backend, and user D-Bus session — broader confinement risks breaking tray rendering or session-event monitoring on the wide variety of desktop environments we target.

Same holds for the distro user-service files.

## Limitations and future work

- **Not published to nixpkgs.** The module's `package` option takes `pkgs.tisvlay` where the flake's overlay is applied and builds the sibling `package.nix` otherwise; its `defaultText` is `literalExpression "pkgs.tisvlay"`. Upstream integration would require a maintainer entry in `nixos/maintainers/maintainer-list.nix`, a UID reservation in `nixos/modules/misc/ids.nix`, and a NixOS release note.
- **Modular Services migration** (the `_class = "service"` pattern new in NixOS 25.11) is deferred. The API is still evolving; revisit when it graduates from "in development" and we have a concrete nix-darwin or Home Manager consumer.

## Related documentation

- [`../README.md`](../README.md) — packaging pipeline overview (Nix vs distro vs container channels, build-pipeline rationale, rejected alternatives).
- [`../../.claude/CLAUDE.md`](../../.claude/CLAUDE.md) — project structure, known quirks and quick reference.
- [`../../docs/architecture.md`](../../docs/architecture.md) — architecture, key space, deployment.
- [`../../docs/testing.md`](../../docs/testing.md) — test harness, mock backend, coverage, observability.
- [`../../docs/firewall.md`](../../docs/firewall.md) — why SSDP discovery needs a firewall rule; the rules are in the user guide.
