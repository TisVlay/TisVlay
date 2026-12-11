**Command Overview:**

* [`tisvlay`↴](#tisvlay)
* [`tisvlay enable-access`↴](#tisvlay-enable-access)
* [`tisvlay status`↴](#tisvlay-status)
* [`tisvlay reload`↴](#tisvlay-reload)
* [`tisvlay list`↴](#tisvlay-list)
* [`tisvlay watch`↴](#tisvlay-watch)
* [`tisvlay discover`↴](#tisvlay-discover)
* [`tisvlay pair`↴](#tisvlay-pair)
* [`tisvlay repair`↴](#tisvlay-repair)
* [`tisvlay reconnect`↴](#tisvlay-reconnect)
* [`tisvlay remove`↴](#tisvlay-remove)
* [`tisvlay displays`↴](#tisvlay-displays)
* [`tisvlay vendor`↴](#tisvlay-vendor)
* [`tisvlay power`↴](#tisvlay-power)
* [`tisvlay screen`↴](#tisvlay-screen)
* [`tisvlay mute`↴](#tisvlay-mute)
* [`tisvlay managed`↴](#tisvlay-managed)
* [`tisvlay automation`↴](#tisvlay-automation)
* [`tisvlay volume`↴](#tisvlay-volume)
* [`tisvlay backlight`↴](#tisvlay-backlight)
* [`tisvlay input`↴](#tisvlay-input)
* [`tisvlay primary-input`↴](#tisvlay-primary-input)
* [`tisvlay display-connector`↴](#tisvlay-display-connector)
* [`tisvlay name`↴](#tisvlay-name)
* [`tisvlay config`↴](#tisvlay-config)
* [`tisvlay system-profile`↴](#tisvlay-system-profile)
* [`tisvlay user-profile`↴](#tisvlay-user-profile)
* [`tisvlay profile`↴](#tisvlay-profile)
* [`tisvlay profile system`↴](#tisvlay-profile-system)
* [`tisvlay profile system list`↴](#tisvlay-profile-system-list)
* [`tisvlay profile system create`↴](#tisvlay-profile-system-create)
* [`tisvlay profile system update`↴](#tisvlay-profile-system-update)
* [`tisvlay profile system duplicate`↴](#tisvlay-profile-system-duplicate)
* [`tisvlay profile system delete`↴](#tisvlay-profile-system-delete)
* [`tisvlay profile system defaults`↴](#tisvlay-profile-system-defaults)
* [`tisvlay profile user`↴](#tisvlay-profile-user)
* [`tisvlay profile user list`↴](#tisvlay-profile-user-list)
* [`tisvlay profile user create`↴](#tisvlay-profile-user-create)
* [`tisvlay profile user update`↴](#tisvlay-profile-user-update)
* [`tisvlay profile user duplicate`↴](#tisvlay-profile-user-duplicate)
* [`tisvlay profile user delete`↴](#tisvlay-profile-user-delete)
* [`tisvlay profile user defaults`↴](#tisvlay-profile-user-defaults)
* [`tisvlay stream`↴](#tisvlay-stream)
* [`tisvlay stream start`↴](#tisvlay-stream-start)
* [`tisvlay stream stop`↴](#tisvlay-stream-stop)
* [`tisvlay stream status`↴](#tisvlay-stream-status)
* [`tisvlay service`↴](#tisvlay-service)
* [`tisvlay service daemon`↴](#tisvlay-service-daemon)
* [`tisvlay service session`↴](#tisvlay-service-session)
* [`tisvlay service tray`↴](#tisvlay-service-tray)
* [`tisvlay service greeter`↴](#tisvlay-service-greeter)

## `tisvlay`

TisVlay TV control

**Usage:** `tisvlay [OPTIONS] <COMMAND>`

A TV setting or state reads when its value is left out and sets when it's given: `tisvlay volume <TV>` prints the volume, `tisvlay volume <TV> 30` sets it. On/off settings take `--toggle`, and settings that can be unset take `--clear`. Setting a value prints nothing on success; `--toggle` prints the value it sent, and commands that create something print its UUID.

###### **Subcommands:**

* `enable-access` — Grant the current user TV control by adding it to the daemon's socket group (one-click, authenticated via polkit). Log out and back in afterward for it to take effect
* `status` — Probe the daemon's liveliness token and report its release; fails when the daemon is absent, doesn't say its release, or runs a release this CLI can't talk to
* `reload` — Apply hand edits of the state files: the daemon's, the session's and the tray's (what the GUI's Reload button does)
* `list` — List TVs with their current state (hydrates from publisher caches)
* `watch` — Stream every data key: history first, then live samples
* `discover` — Scan for TVs: a bounded window, or with `--watch` until ctrl-c
* `pair` — Pair a new TV, streaming the pairing progress (ctrl-c cancels)
* `repair` — Re-run the pairing handshake for an existing TV
* `reconnect` — Ask a downed TV to reconnect
* `remove` — Remove a TV (deletes all its keys)
* `displays` — List the PC's display connectors as the daemon sees them: the value `display-connector` takes for each, and what is connected to it
* `vendor` — List the vendor backends, or show one's capabilities and pairing fields
* `power` — Power a TV on or off, or print whether it's on (connected and awake)
* `screen` — Blank or wake a TV's screen, or print whether it shows a picture
* `mute` — Mute or unmute a TV, or print whether it's muted
* `managed` — Set whether a TV's profiles act (on the TV, and on this PC for its events), or print it
* `automation` — Print how a TV's automation stands: unresponsive, unreachable, paused, automated or unmanaged
* `volume` — Set a TV's volume, or print it
* `backlight` — Set a TV's backlight level, or print it
* `input` — Switch a TV's input, or print the current one
* `primary-input` — Set a TV's primary input (the one automation restores and compares against), or print it
* `display-connector` — Set the PC display connector a TV is cabled to, or print it
* `name` — Rename a TV, or print its name
* `config` — Patch a TV's config, or print it (vendor secrets redacted)
* `system-profile` — Assign a TV's system profile, or print the assigned one
* `user-profile` — Assign a TV's user profile (via --user-socket), or print the assigned one
* `profile` — The profile catalogs: system profiles hold what TVs do on power events, user profiles what they do on lock, idle and streams
* `stream` — Arm or query a stream source (session-service side, via --user-socket). `start`/`stop` are the Sunshine `global_prep_cmd` integration (do = start, undo = stop)
* `service` — Run one of TisVlay's services in the foreground. Their systemd units start them; run one by hand to debug it or try its flags

###### **Options:**

* `--socket <SOCKET>` — Daemon socket (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock, falling back to the packaged /run/tisvlay/zenoh.sock, the only default when XDG_RUNTIME_DIR is unset)
* `--user-socket <USER_SOCKET>` — Session-service user socket for the `profile user`, `user-profile`, `stream` and `reload` verbs (default: $XDG_RUNTIME_DIR/tisvlay/session.sock; none when XDG_RUNTIME_DIR is unset)
* `--site <SITE>` — Site chunk used in all key expressions; leave it unless you run more than one daemon

  Default value: `main`
* `--json` — Machine-readable JSON output on read verbs



## `tisvlay enable-access`

Grant the current user TV control by adding it to the daemon's socket group (one-click, authenticated via polkit). Log out and back in afterward for it to take effect

**Usage:** `tisvlay enable-access`



## `tisvlay status`

Probe the daemon's liveliness token and report its release; fails when the daemon is absent, doesn't say its release, or runs a release this CLI can't talk to

**Usage:** `tisvlay status`



## `tisvlay reload`

Apply hand edits of the state files: the daemon's, the session's and the tray's (what the GUI's Reload button does)

**Usage:** `tisvlay reload`



## `tisvlay list`

List TVs with their current state (hydrates from publisher caches)

**Usage:** `tisvlay list`



## `tisvlay watch`

Stream every data key: history first, then live samples

**Usage:** `tisvlay watch`



## `tisvlay discover`

Scan for TVs: a bounded window, or with `--watch` until ctrl-c.

A bounded scan prints the TVs the daemon found, or `nothing found` when it finished with none. A daemon that sends nothing for the whole window fails the command as timed out.

**Usage:** `tisvlay discover [OPTIONS]`

###### **Options:**

* `--vendor <VENDOR>`
* `--timeout <TIMEOUT>` — How long to scan, e.g. `3s` or `500ms` (default: the daemon's window; it scans for at most its own cap)
* `--watch` — Keep scanning, streaming findings until ctrl-c



## `tisvlay pair`

Pair a new TV, streaming the pairing progress (ctrl-c cancels)

**Usage:** `tisvlay pair [OPTIONS] --vendor <VENDOR> --params <PARAMS> <NAME>`

###### **Arguments:**

* `<NAME>` — The TV's display name

###### **Options:**

* `--vendor <VENDOR>` — The backend to pair with (`tisvlay vendor` lists them)
* `--params <PARAMS>` — Vendor pairing params as JSON, e.g. '{"ip":"192.168.1.50"}'
* `--unmanaged` — Enroll the TV unmanaged: the daemon won't automate it



## `tisvlay repair`

Re-run the pairing handshake for an existing TV

**Usage:** `tisvlay repair <TV>`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)



## `tisvlay reconnect`

Ask a downed TV to reconnect

**Usage:** `tisvlay reconnect <TV>`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)



## `tisvlay remove`

Remove a TV (deletes all its keys)

**Usage:** `tisvlay remove <TV>`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)



## `tisvlay displays`

List the PC's display connectors as the daemon sees them: the value `display-connector` takes for each, and what is connected to it.

A connector is spelled by the device its graphics card hangs off and the connector's own name, which stays the same when the kernel numbers the cards differently on another boot.

**Usage:** `tisvlay displays`



## `tisvlay vendor`

List the vendor backends, or show one's capabilities and pairing fields

**Usage:** `tisvlay vendor [VENDOR]`

###### **Arguments:**

* `<VENDOR>`



## `tisvlay power`

Power a TV on or off, or print whether it's on (connected and awake)

**Usage:** `tisvlay power [OPTIONS] <TV> [VALUE]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<VALUE>` — Turn it on or off; leave it out to print the current value

  Possible values: `on`, `off`


###### **Options:**

* `--toggle` — Flip the current value, printing the one sent



## `tisvlay screen`

Blank or wake a TV's screen, or print whether it shows a picture

**Usage:** `tisvlay screen [OPTIONS] <TV> [VALUE]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<VALUE>` — Turn it on or off; leave it out to print the current value

  Possible values: `on`, `off`


###### **Options:**

* `--toggle` — Flip the current value, printing the one sent



## `tisvlay mute`

Mute or unmute a TV, or print whether it's muted

**Usage:** `tisvlay mute [OPTIONS] <TV> [VALUE]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<VALUE>` — Turn it on or off; leave it out to print the current value

  Possible values: `on`, `off`


###### **Options:**

* `--toggle` — Flip the current value, printing the one sent



## `tisvlay managed`

Set whether a TV's profiles act (on the TV, and on this PC for its events), or print it

**Usage:** `tisvlay managed [OPTIONS] <TV> [VALUE]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<VALUE>` — Turn it on or off; leave it out to print the current value

  Possible values: `on`, `off`


###### **Options:**

* `--toggle` — Flip the current value, printing the one sent



## `tisvlay automation`

Print how a TV's automation stands: unresponsive, unreachable, paused, automated or unmanaged

**Usage:** `tisvlay automation <TV>`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)



## `tisvlay volume`

Set a TV's volume, or print it

**Usage:** `tisvlay volume <TV> [LEVEL]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<LEVEL>` — 0–100; leave it out to print the current level



## `tisvlay backlight`

Set a TV's backlight level, or print it

**Usage:** `tisvlay backlight <TV> [LEVEL]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<LEVEL>` — 0–100; leave it out to print the current level



## `tisvlay input`

Switch a TV's input, or print the current one

**Usage:** `tisvlay input <TV> [INPUT]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<INPUT>` — The input ID; leave it out to print the current one



## `tisvlay primary-input`

Set a TV's primary input (the one automation restores and compares against), or print it

**Usage:** `tisvlay primary-input [OPTIONS] <TV> [INPUT]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<INPUT>` — The input ID; leave it out to print the primary one

###### **Options:**

* `--clear` — Unset the primary input



## `tisvlay display-connector`

Set the PC display connector a TV is cabled to, or print it.

The TV mirrors that connector's display blanking and waking (DPMS). Unset, the daemon matches the TV to a connector by the display's reported identity (EDID), once, and remembers the match; the EDID can't tell two TVs of the same make apart. `--clear` also forgets that match, so the TV is matched afresh.

**Usage:** `tisvlay display-connector [OPTIONS] <TV> [CONNECTOR]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<CONNECTOR>` — The connector, as `tisvlay displays` spells it (`pci-0000:01:00.0/HDMI-A-1`); leave it out to print the one set

###### **Options:**

* `--clear` — Unset it and forget the match the daemon remembers, so the daemon matches the TV afresh



## `tisvlay name`

Rename a TV, or print its name

**Usage:** `tisvlay name <TV> [NAME]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<NAME>` — The new name; leave it out to print the current one



## `tisvlay config`

Patch a TV's config, or print it (vendor secrets redacted)

**Usage:** `tisvlay config <TV> [PATCH]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<PATCH>` — A JSON object merged into the config (null unsets a vendor key); leave it out to print the config



## `tisvlay system-profile`

Assign a TV's system profile, or print the assigned one

**Usage:** `tisvlay system-profile [OPTIONS] <TV> [PROFILE]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<PROFILE>` — The profile to assign; leave it out to print the assigned one (the default profile's UUID when none is)

###### **Options:**

* `--clear` — Unassign, so the TV follows the default profile
* `--effective` — Print the TV's resolved profile: the assigned one over the stock defaults



## `tisvlay user-profile`

Assign a TV's user profile (via --user-socket), or print the assigned one

**Usage:** `tisvlay user-profile [OPTIONS] <TV> [PROFILE]`

###### **Arguments:**

* `<TV>` — The TV's UUID (`tisvlay list` shows it; tab-completes from the daemon)
* `<PROFILE>` — The profile to assign; leave it out to print the assigned one (the default profile's UUID when none is)

###### **Options:**

* `--clear` — Unassign, so the TV follows the default profile
* `--effective` — Print the TV's resolved profile: the assigned one over the stock defaults



## `tisvlay profile`

The profile catalogs: system profiles hold what TVs do on power events, user profiles what they do on lock, idle and streams

**Usage:** `tisvlay profile <COMMAND>`

###### **Subcommands:**

* `system` — System profiles (daemon-side)
* `user` — User profiles (session-service side, via --user-socket)



## `tisvlay profile system`

System profiles (daemon-side)

**Usage:** `tisvlay profile system <COMMAND>`

###### **Subcommands:**

* `list` — List profile bodies from the catalog caches
* `create` — Create a profile, printing its UUID: `--body` is a SystemProfileConfig body
* `update` — Replace a profile's body (full JSON body; name required inside)
* `duplicate` — Copy a profile under a new name, printing the copy's UUID
* `delete` — Delete a profile; refused while a TV is assigned to it (`system-profile <TV> --clear` unassigns)
* `defaults` — The stock mapping unset fields inherit



## `tisvlay profile system list`

List profile bodies from the catalog caches

**Usage:** `tisvlay profile system list`



## `tisvlay profile system create`

Create a profile, printing its UUID: `--body` is a SystemProfileConfig body

**Usage:** `tisvlay profile system create [OPTIONS] <NAME>`

###### **Arguments:**

* `<NAME>` — The new profile's name

###### **Options:**

* `--body <BODY>` — The profile body as JSON; unset fields inherit



## `tisvlay profile system update`

Replace a profile's body (full JSON body; name required inside)

**Usage:** `tisvlay profile system update <ID> <BODY>`

###### **Arguments:**

* `<ID>` — The profile's UUID (`tisvlay profile … list` shows it)
* `<BODY>` — The full profile body as JSON, name included



## `tisvlay profile system duplicate`

Copy a profile under a new name, printing the copy's UUID

**Usage:** `tisvlay profile system duplicate <ID> <NAME>`

###### **Arguments:**

* `<ID>` — The profile's UUID (`tisvlay profile … list` shows it)
* `<NAME>` — The copy's name



## `tisvlay profile system delete`

Delete a profile; refused while a TV is assigned to it (`system-profile <TV> --clear` unassigns)

**Usage:** `tisvlay profile system delete <ID>`

###### **Arguments:**

* `<ID>` — The profile's UUID (`tisvlay profile … list` shows it)



## `tisvlay profile system defaults`

The stock mapping unset fields inherit

**Usage:** `tisvlay profile system defaults`



## `tisvlay profile user`

User profiles (session-service side, via --user-socket)

**Usage:** `tisvlay profile user <COMMAND>`

###### **Subcommands:**

* `list` — List profile bodies from the catalog caches
* `create` — Create a profile, printing its UUID: `--body` is a UserProfileConfig body
* `update` — Replace a profile's body (full JSON body; name required inside)
* `duplicate` — Copy a profile under a new name, printing the copy's UUID
* `delete` — Delete a profile; refused while a TV is assigned to it (`user-profile <TV> --clear` unassigns)
* `defaults` — The stock mapping unset fields inherit



## `tisvlay profile user list`

List profile bodies from the catalog caches

**Usage:** `tisvlay profile user list`



## `tisvlay profile user create`

Create a profile, printing its UUID: `--body` is a UserProfileConfig body

**Usage:** `tisvlay profile user create [OPTIONS] <NAME>`

###### **Arguments:**

* `<NAME>` — The new profile's name

###### **Options:**

* `--body <BODY>` — The profile body as JSON; unset fields inherit



## `tisvlay profile user update`

Replace a profile's body (full JSON body; name required inside)

**Usage:** `tisvlay profile user update <ID> <BODY>`

###### **Arguments:**

* `<ID>` — The profile's UUID (`tisvlay profile … list` shows it)
* `<BODY>` — The full profile body as JSON, name included



## `tisvlay profile user duplicate`

Copy a profile under a new name, printing the copy's UUID

**Usage:** `tisvlay profile user duplicate <ID> <NAME>`

###### **Arguments:**

* `<ID>` — The profile's UUID (`tisvlay profile … list` shows it)
* `<NAME>` — The copy's name



## `tisvlay profile user delete`

Delete a profile; refused while a TV is assigned to it (`user-profile <TV> --clear` unassigns)

**Usage:** `tisvlay profile user delete <ID>`

###### **Arguments:**

* `<ID>` — The profile's UUID (`tisvlay profile … list` shows it)



## `tisvlay profile user defaults`

The stock mapping unset fields inherit

**Usage:** `tisvlay profile user defaults`



## `tisvlay stream`

Arm or query a stream source (session-service side, via --user-socket). `start`/`stop` are the Sunshine `global_prep_cmd` integration (do = start, undo = stop)

**Usage:** `tisvlay stream <COMMAND>`

###### **Subcommands:**

* `start` — Arm the named source
* `stop` — Disarm the named source
* `status` — Show the current stream fact (live sources + armed TVs)



## `tisvlay stream start`

Arm the named source

**Usage:** `tisvlay stream start [OPTIONS]`

###### **Options:**

* `--source <SOURCE>` — The source to arm or disarm: its name in the stream fact

  Default value: `manual`



## `tisvlay stream stop`

Disarm the named source

**Usage:** `tisvlay stream stop [OPTIONS]`

###### **Options:**

* `--source <SOURCE>` — The source to arm or disarm: its name in the stream fact

  Default value: `manual`



## `tisvlay stream status`

Show the current stream fact (live sources + armed TVs)

**Usage:** `tisvlay stream status`



## `tisvlay service`

Run one of TisVlay's services in the foreground. Their systemd units start them; run one by hand to debug it or try its flags

**Usage:** `tisvlay service <COMMAND>`

###### **Subcommands:**

* `daemon` — The system daemon: owns the TVs and the system socket
* `session` — The per-user session service: user profiles, lock, idle and stream handling, on the user socket
* `tray` — The system tray
* `greeter` — The login-screen idle client, run inside the greeter session



## `tisvlay service daemon`

The system daemon: owns the TVs and the system socket

**Usage:** `tisvlay service daemon [OPTIONS]`

###### **Options:**

* `--socket <SOCKET>` — Unix socket to listen on (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock; required when XDG_RUNTIME_DIR is unset)
* `--site <SITE>` — Site chunk used in all key expressions

  Default value: `main`
* `--config <CONFIG>` — The daemon's own file — persisted TV table with credentials (default: $XDG_CONFIG_HOME/tisvlay/daemon.toml); --ephemeral disables
* `--ephemeral` — Run without persistence (state lives only in the world)
* `--seed <SEED>` — Seed config (TOML): declaratively provisioned TVs, re-applied each start; ids already in the daemon's own file win
* `--dpms-connector <DPMS_CONNECTOR>` — Watch this display connector's DPMS state in addition to the ones the daemon matches to TVs, spelled as `tisvlay displays` lists it (e.g. pci-0000:01:00.0/HDMI-A-1); its transitions dispatch to every eligible TV, matched or not. Prefer a TV's display connector setting (`tisvlay display-connector`), which scopes a connector to its TV and which this flag overrides
* `--ssdp-port <SSDP_PORT>` — SSDP source port for LG discovery — replies return to this port, so it must match your firewall rule (see the user guide's Firewall & Discovery page); 0 = ephemeral

  Default value: `1901`
* `--greeter-access` — Grant the login-screen greeter socket access by applying a POSIX ACL for each known display-manager greeter group present (`gdm`, `Debian-gdm`, `plasmalogin`). The modern GDM greeter is a dynamic-userdb account that `/etc/group` membership can't reach
* `--greeter-group <GREETER_GROUP>` — Explicit greeter group for the socket ACL, overriding --greeter-access — for a DM whose greeter group isn't in the known set
* `--seat-access <SEAT_ACCESS>` — Grant each seat's active graphical user socket access via a POSIX ACL while their session is the seat foreground (uaccess-style presence grant; the tisvlay group remains the durable grant). `--seat-access=false` restricts the socket to the group + greeter

  Default value: `true`

  Possible values: `true`, `false`




## `tisvlay service session`

The per-user session service: user profiles, lock, idle and stream handling, on the user socket

**Usage:** `tisvlay service session [OPTIONS]`

###### **Options:**

* `--system-socket <SYSTEM_SOCKET>` — System daemon socket (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock, falling back to the packaged /run/tisvlay/zenoh.sock, the only default when XDG_RUNTIME_DIR is unset)
* `--user-socket <USER_SOCKET>` — Per-user socket to listen on (default: $XDG_RUNTIME_DIR/tisvlay/ session.sock; required when XDG_RUNTIME_DIR is unset)
* `--site <SITE>` — Site chunk used in all key expressions

  Default value: `main`
* `--config <CONFIG>` — The session service's own file — persisted user profiles + assignments (default: $XDG_CONFIG_HOME/tisvlay/session.toml); --ephemeral disables
* `--ephemeral` — Run without persistence
* `--sunshine-port <SUNSHINE_PORT>` — Sunshine's base port on loopback, where its unauthenticated `/serverinfo` answers. Set it when Sunshine runs on a non-default base port (e.g. moved aside so Moonshine keeps the defaults)

  Default value: `47989`



## `tisvlay service tray`

The system tray

**Usage:** `tisvlay service tray [OPTIONS]`

###### **Options:**

* `--socket <SOCKET>` — System daemon socket (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock, falling back to the packaged /run/tisvlay/zenoh.sock, the only default when XDG_RUNTIME_DIR is unset)
* `--user-socket <USER_SOCKET>` — Session-service user socket (default: $XDG_RUNTIME_DIR/tisvlay/ session.sock; required when XDG_RUNTIME_DIR is unset). While nothing answers there the menu has no user profiles
* `--site <SITE>` — Site chunk used in all key expressions

  Default value: `main`
* `--config <CONFIG>` — The tray's own file — notification settings (default: $XDG_CONFIG_HOME/tisvlay/tray.toml)



## `tisvlay service greeter`

The login-screen idle client, run inside the greeter session

**Usage:** `tisvlay service greeter [OPTIONS]`

###### **Options:**

* `--socket <SOCKET>` — System daemon socket (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock, falling back to the packaged /run/tisvlay/zenoh.sock, the only default when XDG_RUNTIME_DIR is unset)
* `--site <SITE>` — Site chunk used in all key expressions

  Default value: `main`
