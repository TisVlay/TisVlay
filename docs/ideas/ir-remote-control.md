# IR remote control

A user asked for TisVlay to drive AV equipment over infrared: TVs, soundbars and receivers with no network or CEC control. The research from 2026-11-16 is in [docs/research/](../research/README.md#ir-remote-control): what hardware can send IR from a Linux desktop, how the kernel exposes it, the codes for the target TVs, and which Rust crates to use. A Flirc USB gen 2 is the first bench device, and its first session is [below](#on-the-bench-2026-11-29).

Nothing is decided yet. Trigger: the remaining bench tests are done and someone wants the feature.

## What the research settled

- **The Flirc gen 2 can send, weakly.** Its on-board LED sends at 38 kHz only. Flirc's staff put the range at about 2 m line of sight; the product page now says 35 ft. Linux sees it as a USB keyboard on `/dev/hidraw`, not as a kernel IR device.
- **Flirc's SDK can't ship.** It's proprietary and binary-only, licensed for use with Flirc hardware only. `flirc-rs` (MIT) documents the USB protocol from a clean-room capture; its four transmit commands are small enough to reimplement.
- **Encode with `irp`** (MIT, by the kernel's rc-core maintainer). It turns NEC, Samsung32, Sony, RC5/6 and Pronto into pulse timings. Write the `/dev/lircN` transmit path in-house on `libc` rather than depending on `cir`.
- **LG has discrete codes**: NEC address `0x04`, power on `0xC4`, power off `0xC5`, HDMI 1–4 `0xCE`/`0xCC`/`0xE9`/`0xDA`. Mute is a toggle and volume only steps. Some LG factory codes can damage the TV, so a backend sends from a fixed allowlist and never an arbitrary code.
- **Code data:** Flipper-IRDB is CC0 and Home Assistant's `infrared-protocols` is MIT, so either can be vendored. IRDB has no clear license.

## On the bench, 2026-11-29

A Flirc USB gen 2 (USB `20a0:0006`, firmware v4.10.7, SKU "Flirc 2.0 [dori]") on a Linux desktop, sending at an LG C3 that the LG network backend was connected to and managing. Codes were sent with Flirc's own `flirc_util sendir --raw` from NEC timings worked out by hand (a 9000/4500 µs header, 560 µs marks, 560 or 1690 µs spaces, address `0x04`), and the TV's state was read back through the daemon.

- **It reaches a C3 from under 1 m with line of sight,** and didn't from across the room on an indirect path. Nothing between the two was measured.
- **A volume step takes one frame.** `0x02` and `0x03` moved the volume by one each, and the daemon reported it within a second.
- **The discrete codes take a held frame.** Sent once or twice, power off and the four HDMI codes did nothing. Sent four times 40 ms apart, each worked: power off (`0xC5`), power on (`0xC4`) and HDMI 1 to 4. Three wasn't tried. A backend sends these repeated, and a single frame for a step.
- **Power on took about two seconds** after 39 s off. A deep standby wasn't tried.
- **The network link outlived the off.** For the 39 s the TV was off, the LG backend stayed connected and reported the power as off, then on. A TV with a second backend gives IR its read-back, at least this soon after an off.
- **The DRM connector said nothing.** It read connected and on throughout, on an Nvidia GPU, so it's no read-back for power this soon after an off.
- **Sending is raw HID alone.** `flirc_util` opened the dongle's first hidraw interface and no USB device node, so a unit's `DeviceAllow` needs hidraw only. The nodes are root's by default: a udev rule gives them to the daemon's group (`SUBSYSTEM=="hidraw", ATTRS{idVendor}=="20a0", ATTRS{idProduct}=="0006"`).
- **The dongle has no keys recorded,** so it types nothing at the desktop when it sees a remote.

### Without Flirc's tool

`crates/tisvlay-ir` is a bench probe, `tisvlay-ir-probe`, and nothing depends on it: it is no backend. It encodes a NEC frame itself, holds LG's codes as a closed list, and speaks the dongle's command protocol over its hidraw node as `flirc-rs` describes it, with no dependency beyond the standard library for the device. On the same bench it read the firmware's version, stepped the C3's volume and switched its input to HDMI 2 and back, each read back through the daemon.

- **The protocol is small:** a `getversion`, then an `irtranset` header (the count of timings, the gap, the frames) and the timings in `irtransraw` reports of 52 bytes. A NEC frame is three of those.
- **The gap's unit depends on the firmware:** milliseconds from 4.10, microseconds before, so a backend reads the version first.
- **The dongle answers before it has sent.** A send of four frames returned in 0.2 s, and the frames take about twice that to leave the LED. A backend waits out the burst itself before the next send, since the dongle doesn't say when it is done.
- **A read of a hidraw node blocks,** so the probe reads on a thread. A backend would read it through tokio.
- **`irp` isn't needed for NEC,** which is twenty lines. It earns its place with the protocols the kernel can't encode and with Pronto codes.

## Open questions

### The backend model

IR can't read anything back. A wake is done when the TV reports it's on (#233), and the screen verify loop needs a state to read, so an IR backend that only sends would fail both. The options:

1. **An actuator on a TV that has a state source**: IR sends, while CEC, the LG network backend or the DRM connector status reads. The trait set has no notion of a state source apart from the command path today.
2. **A standalone backend with assumed state**: power reads as assumed once the code is sent, and the confirmation treats that as done. That's a new marker on the wire, so a `feat`.
3. **A standalone backend with no read-back**: it declares power and input only and reports power as unknown. The simplest, but screen verification always fails.

Mute and volume are absolute in `TvConnection`, and IR offers only a toggle and steps. They need assumed state or a relative-step capability, which [CEC's relative volume](cec-followups.md#relative-volume-cross-cutting-capability) needs too.

### Who it's for

The LG TVs already have network and CEC control, so IR adds little for them except as a test bed with known codes. Equipment with no other control path (soundbars, receivers, older TVs) is where IR earns its place, and it changes which protocols matter: Samsung32 needs raw timings because the kernel can't encode it, Sony SIRC runs at 40 kHz, and RC5/6 at 36 kHz.

### The first transport

- **Flirc over hidraw**: the hardware on order. 38 kHz only and short range.
- **Kernel LIRC (`/dev/lircN`)**: one path for every in-kernel transceiver, and the `rc-loopback` driver is a free fake for CI. Hardware to buy is thin: mceusb clones, IguanaWorks closed in 2025, Irdroid's store is paused.
- **An ESPHome network emitter**: any carrier, placed at the TV, $11–26. ESPHome's IR proxy is still experimental.
- **The seam first**: an `IrEmitter` trait with a code table and a fake (the research sketches one after CEC's `CecLink`), transports after the bench tests.

### Bench tests that decide it

These run unattended and log to a file, since the test TV can be the bench's only display.

The first session settled that the C3 honors the discrete codes, that they take repeats, and that sending needs hidraw alone. Left:

- How far the Flirc reaches, and how far off the sensor's axis, between under 1 m and across a room.
- Whether the C3 honors power on from deep standby, after the network link has dropped, and how many repeats it takes then.
- Whether three repeats are enough for a discrete code, and how the spacing matters.
- Whether a C3 or G4 drops HDMI hotplug or changes its EDID in a longer standby on this GPU. It didn't in 39 s.
- The same on a G4.
- How long the dongle takes to send a transmission, measured, so a backend knows how long to wait before the next.
