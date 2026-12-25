# Related work: panio, labgrid and Jumpstarter

> Where panio sits relative to the two closest existing tools, **labgrid** (Pengutronix) and
> **Jumpstarter** (jumpstarter-dev), and why panio exists alongside them. Both occupy the
> **same layer** panio does: a device-control abstraction that sits *under* a test framework
> and does **not** produce verdicts itself.
>
> labgrid facts below are from the project's canonical sources (README/`doc/*.rst` on the
> `master` branch, the v25.0 release notes, and CHANGES) verified May 2026; `readthedocs.io`
> blocked automated fetch, so a few specifics reflect `master` rather than the exact v25.0.1
> tag. Where a claim was not confirmable it is flagged.
>
> Jumpstarter facts are from its repository's `main` branch (docs, driver READMEs and source),
> read December 2026, when the latest release was v0.9.0. Nothing was installed or run. "Not
> found" means a search of that repository turned up nothing, not that it is proven absent.
>
> See [`design.md`](design.md) and
> [`gap-analysis.md`](gap-analysis.md) for panio's CI device-control design that this
> comparison informs.

## TL;DR

**labgrid is the mature, broad, distributed board-farm standard. panio is a focused,
agent-first tool, with no central server, and with capabilities labgrid deliberately does not
have (on-device OCR, HID injection, macOS support).** They agree on the fundamentals — and
labgrid's design choices independently *validate* the direction of panio's CI-integration work (raw-socket
serial, discrete power verbs, a driver/protocol abstraction). Panio's reason to exist is not
to out-feature labgrid on hardware drivers; it is to serve the **single-target,
agent-in-the-loop bring-up** niche that labgrid under-serves.

**Jumpstarter overlaps panio more than labgrid does.** It has an MCP server for agents, HDMI
capture with keyboard and mouse, macOS hosts, and a local mode with no server. What panio has
that was not found there is built-in screen OCR, one-command netboot, and a timestamped serial
evidence log. See [Jumpstarter](#jumpstarter).

## At a glance

| | **panio** | **labgrid** | **Jumpstarter** |
|---|---|---|---|
| Origin / maintainer | Personal project (C. Galloway), 2026 | Pengutronix, since 2016; widely used in industry | Red Hat and Hyundai engineers, among others; presented at FOSDEM 2024 |
| License / language | Apache-2.0; Python + Rust + Swift | LGPL-2.1; Python | Apache-2.0; mostly Python and Go |
| Layer | Device-control "wrangling" layer | Device-control / hardware-abstraction layer (explicitly *not* a test framework) | Device-control / hardware-abstraction layer, for real and virtual devices |
| Produces verdicts? | No (by design) | No — pytest produces them | No — pytest or shell scripts produce them |
| Topology | **One or more control hosts, SSH-driven** from one [lab file](../../distributed-control.md); no central server | **Distributed**: coordinator + exporter(s) + client(s) | **Local** (one machine), **direct** (client to one exporter), or **distributed** (a controller and router in Kubernetes) |
| Transport | Plain SSH + per-daemon HTTP/WebSocket | **gRPC** (since v25.0, May 2025; previously crossbar/WAMP) + direct client→exporter SSH for the data plane | **gRPC** throughout; in distributed mode exporters dial out, so lab hosts need no inbound access or SSH accounts |
| Multi-user | Optional per-target [**leases**](../../leases.md): one holder at a time, time-limited; no queue or bookings | Coordinator-enforced **places**: acquire/lock + reservations | Controller-enforced **leases** with sign-on, access policies, sharing and scheduled starts; distributed mode only |
| Host OS | **macOS, Linux and Windows** (netboot untested on Windows) | **Linux only** (Debian; exporter requires `ser2net`) | **Linux + macOS**; some drivers need a specific OS |
| Driver breadth | ~5 subsystems, hand-built | **Dozens** of drivers (power/serial/boot/flash/JTAG/mux/instrumentation) | **60+** drivers, including CAN, flashers, debug probes, phones and emulators |
| Primary use | AI agent over SSH; interactive bring-up | pytest plugin; board farms / CI | Shared labs, pytest and CI; also AI agents over MCP |

## Architecture & philosophy

**labgrid is distributed-first.** A board is a `Target` composed of **Resources** (passive
access info) and **Drivers** (active, implementing abstract **Protocols** such as
`ConsoleProtocol`, `LinuxBootProtocol`, `ResetProtocol`, `BootstrapProtocol`). Remote boards are
modeled as **Places** that clients/CI **acquire, lock, and reserve**; a central **coordinator**
(now a gRPC server) is a registry + mutual-exclusion authority, while the actual control/data
plane runs **directly client→exporter over SSH**. The exporter runs on the host physically wired
to the boards. This is built for many boards, many hosts, many users.

**panio has no coordinator.** It is the `panio` binary plus per-subsystem daemons on each
control host, driven by an agent over SSH, with state in flat files on that host (see
[`../architecture.md`](../architecture.md)). One lab file can describe several control hosts
(see [distributed control](../../distributed-control.md)). It trades labgrid's scale for
**zero infrastructure** and a tight agent-in-the-loop loop.

Notably, panio's planned **"verbs backed by per-target backends"** (see [`design.md`](design.md))
is effectively a rediscovery of labgrid's **Protocol/Driver** split — labgrid is evidence that
the abstraction is the right call.

## Sharing boards between users

All three tools can keep two people, or two agents, from driving one board at the same time. They
differ in who enforces it and in how much scheduling they do.

- **panio: leases.** `panio lease acquire` reserves a whole target and prints a token. Whoever
  carries the token is the holder, so two agents under one Unix user can be different holders.
  Everyone else can still read (serial log, screenshots, power state), but commands that change
  the target are refused with exit 23.
    - A lease ends after its duration (default 2 h) or when idle (default 30 min). Ending it
      stops the target's daemons and netboot session, and leaves power alone.
    - The record is a file on the target's control host, and panio checks it on each command.
      There is no lease server.
    - Leases are opt-in. A target can be set to need one (`lease_required`).
- **labgrid: places.** The coordinator records who has acquired each place, and clients can
  queue for one with a reservation.
- **Jumpstarter: leases.** The controller grants a client exclusive use of an exporter that
  matches a label selector. A lease can start at a set time and be shared with other clients.
  Access policies decide who may lease what, and for how long. This needs the Kubernetes-based
  distributed mode; direct mode has no leases.

What panio's leases do not do:

- **No queue or future bookings.** `acquire --wait` polls until the board is free.
- **No lease on a target whose channels span more than one control host.**
- **No access control.** A lease prevents accidents between cooperating users. Anyone can take
  one over with `--preempt`.

See [target leases](../../leases.md) for the full behavior.

## Device-control primitives, head-to-head

- **Power** — labgrid is broader: discrete on/off/cycle via many `*PowerDriver`s (network PDUs,
  YKUSH/USB-port power, GPIO, Tasmota/MQTT, `ManualPowerDriver`, and `ExternalPowerDriver` for
  custom scripts). panio has `power-cycle` plus the discrete `power on/off` verbs (generic
  `[power]` hook commands, with the `cambrionix`/`zigplug`/`shellyplug`/`amt` helpers), DTR power-button, and
  `power-state`. labgrid's `ExternalPowerDriver` ≈ panio's power hooks.
- **Serial (the key alignment)** — labgrid exposes serial as a **`NetworkSerialPort`**: the
  exporter runs **ser2net** to publish the UART as a **raw TCP / RFC2217 bidirectional stream**,
  which CI binds a `SerialDriver` to over SSH forwarding. **This is the same shape panio is
  adding** (a raw TCP listener, with ser2net-on-PTY as the fallback — see [`design.md`](design.md)).
  labgrid independently validates "raw serial over a socket" as the correct primitive. labgrid has
  **no** timestamped JSONL capture log or agent-OCR pairing — panio's serial differentiators.
- **Deploy/boot** — labgrid is far richer: `UBootDriver`/`BareboxDriver`, USB bootstrap loaders
  (i.MX/MXS/Rockchip), fastboot, `TFTP/NFS/HTTPProviderDriver`, flashing (`flashrom`, Dediprog),
  SD-mux storage write. panio has one path (pure-Python DHCP+TFTP netboot) and its CI design
  **cedes deploy to the orchestrator** anyway.
- **Debug/JTAG** — labgrid ships an `OpenOCDDriver` today; panio has only a *design stub*
  (`[jtag]` extension point). Both are OpenOCD-centric; neither has a deep first-class gdb
  workflow (labgrid's gdb story is not clearly documented).
- **Video/OCR** — **panio's clear edge.** labgrid streams USB video (`USBVideoDriver`,
  GStreamer) but does **no frame analysis**. panio's warm-stream HDMI capture + **on-device
  OCR** (Apple Vision / Tesseract) for reading boot/console screens has no labgrid equivalent.
- **HID injection** — **panio only.** labgrid's `HIDRelay` is relay control, not keyboard/mouse
  emulation. panio's KB2040 two-board HID-injection rig is a capability labgrid does not offer.

## Jumpstarter

[Jumpstarter](https://github.com/jumpstarter-dev/jumpstarter) is a framework for testing on real
and virtual hardware. An **exporter** on the machine wired to the board loads **drivers** and
serves them over gRPC; a **client** (the `jmp` command, Python, or an agent) uses them. One of its
authors says it was [inspired by labgrid](https://ajo.es/?p=109), with a different focus on
security: clients never need SSH access to an exporter.

**Where it overlaps panio**

- **Agents.** `jmp mcp serve` gives an agent tools to lease a device, connect, and run the same
  commands a person would.
- **Screen, keyboard and mouse.** Its NanoKVM-USB driver captures HDMI and sends keyboard and
  mouse input over USB, with an optional VNC server. panio drives the same device.
- **Serial and power.** Shared consoles with read-only observers, and drivers for network PDUs,
  smart plugs, relays and USB hubs.
- **No server for one bench.** Local mode runs the exporter inside the `jmp` process.

**What it has that panio doesn't**

- Many more drivers, including CAN, SD-card muxes, flashers, debug probes, and virtual devices
  such as QEMU.
- Sharing across teams with real access control: sign-on, access policies, and leases with
  scheduled starts.
- A Python client API for tests.

**What panio has that was not found there**

- **Built-in OCR** of the target's screen. Jumpstarter returns images.
- **One-command netboot** (DHCP + TFTP + HTTP). Jumpstarter has separate TFTP, HTTP and DHCP
  drivers, and its flashers boot boards from U-Boot over TFTP, but no equivalent of
  `panio netboot start` was found.
- **A timestamped serial evidence log.** Jumpstarter can log a console to a file and replays
  recent output to a new observer.
- **Leases without a cluster.** panio's work over plain SSH; Jumpstarter's need its controller.

**Which to use.** For a lab shared by several teams, or tests that must run the same on real and
virtual devices, Jumpstarter is the better fit. For one bench where an agent brings a board up from
netboot and reads its screen, panio does more with less setup.

## CI / orchestration

labgrid and panio are both device-control layers beneath a verdict producer. labgrid is **complementary to LAVA**
(not a replacement) — strong on complex hardware LAVA struggles with, and uniquely lets the
*same* boards serve interactive development and CI; results come from its mature **pytest
plugin** (JUnit/HTML output). A third-party "FC" framework coordinator even lets LAVA and labgrid
share a board farm. By contrast, panio's orchestrator integration (LAVA device-dictionary,
botanist device-config) is still **in design** (see [`design.md`](design.md)). No authoritative
labgrid↔Fuchsia/botanist relationship surfaced in the sources — that integration is open water
panio is heading into.

## Why panio (alongside labgrid and Jumpstarter)

Panio is not trying to replace either tool or beat them on driver breadth. Being usable by an agent
is no longer enough to set it apart, since Jumpstarter ships an MCP server. Its reasons to exist:

1. **Agent-first ergonomics.** Designed to be driven by an AI agent over SSH for iterative
   bring-up, with machine-readable serial capture (timestamped, sequence-numbered JSONL) and
   OCR feedback loops — not primarily a pytest fixture library. The combination matters more than
   any one part: netboot, serial, power, screen text and input in one tool.
2. **Capabilities labgrid lacks:** on-device **OCR** of the screen, a **USB-HID injection** rig
   (real keyboard/mouse emulation), and a combined **video+serial dashboard** for the human/agent
   in the loop. Jumpstarter has the HID injection but not, as far as was found, the OCR.
3. **Zero infrastructure.** No coordinator/exporter/client to stand up; one wired
   control host and you're going, and more hosts are entries in the lab file. Lower friction for
   one board than labgrid's distributed model. Jumpstarter's local and direct modes are similarly
   light, but without leases.
4. **macOS and Windows support.** labgrid's exporter is Linux/Debian-only; panio runs on macOS and
   Windows as well as Linux, which matters for developers doing bring-up from their own
   workstation. Jumpstarter also runs on macOS.

The counterpoint: for a **large board farm with many users**, where people queue for boards and a
central service tracks them, labgrid or Jumpstarter is the right tool today and panio is not
trying to be. Leases cover a smaller case: a few people or agents sharing a few boards. Panio
should lean into the single-target, agent-in-the-loop niche.

## Open strategic question

Because the two share a layer, labgrid can be treated as a **competitor**, a **model**, or an
**interop target** — and panio's serial work makes interop concrete: panio's raw-TCP serial
listener is **wire-compatible with the ser2net stream labgrid already consumes**, so panio
could plausibly present a labgrid-compatible serial (and power) surface, positioning itself as
the agent-friendly, OCR/HID-equipped front end over hardware that a labgrid farm also uses. This
is recorded as a question, not a decision.

---

## Redfish interop (provider direction)

A second, **higher-value** interop target is **Redfish** (DMTF's vendor-neutral hardware-
management standard) — and unlike labgrid it is an *orchestrator-facing* surface, not a peer at
panio's own layer. The decided direction is **provider**: panio exposes a Redfish API *in
front of* BMC-less boards (so it effectively *becomes the BMC*), rather than acting as a Redfish
client driving existing BMCs. Full design sketch: [`redfish-provider.md`](redfish-provider.md);
tracked as **RF-\*** in [`../requirements.md`](../requirements.md) §9.6.

**Why it's compelling, in brief:**

- **Clean mapping for 3 of 4 primitives** onto work panio already has or is building:
  `#ComputerSystem.Reset` + `PowerState` ← the discrete power verbs (PWR-1..6, already on the
  LAVA roadmap); `Boot.BootSourceOverrideTarget=Pxe`/`Once` ← netboot; `VirtualMedia
  Insert/Eject` ← image deploy.
- **It subsumes adapters.** Redfish is the de-facto bare-metal control plane (Ironic's and
  Metal3's *primary* one; LAVA can `curl` it). One Redfish face lets *anything that speaks
  Redfish* drive a BMC-less panio board — potentially higher leverage than the per-ecosystem
  LAVA/botanist adapters.
- **Direct precedent:** **sushy-tools / sushy-emulator** already exposes Redfish in front of
  BMC-less VMs via a pluggable systems-driver design; panio would be the same pattern over real
  hardware. The recommendation is to **back a sushy-tools-style emulator with a panio backend
  driver**, not hand-roll the OData service.
- **Same serial caveat, same answer:** Redfish carries no serial bytes — `SerialConsole` only
  advertises a separate SSH/IPMI-SOL endpoint. That's the identical control-plane/console split
  as LAVA, botanist, and OpenBMC, so panio's raw-serial socket (SER-1) is the one serial answer
  the Redfish face just points at.

**labgrid vs. Redfish, as interop targets:** labgrid is **passive wire-compat** (free; a labgrid
farm could point its existing ser2net / `ExternalPowerDriver` at panio with no panio-side
work) and a **validation reference**. Redfish-provider is an **active build** worth doing —
sequenced after the M1 device-control core, since it consumes the same power verbs and serial
socket.
