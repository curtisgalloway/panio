<!--
SPDX-FileCopyrightText: 2026 Curtis Galloway
SPDX-License-Identifier: Apache-2.0
-->

# Design: reading a target's current power draw

Status: proposed, 2026-12-13. Small change.

## Terms

- **Hook**: a shell command stored in the lab file that panio runs through
  `sh -c` to drive hardware it knows nothing about (`cycle_cmd`, `state_cmd`).
- **Helper**: a small program shipped with panio that a hook usually calls
  (`kasaplug`, `shellyplug`).
- **Power channel**: the `[targets.<name>.power]` block of the lab file.

See [the glossary](../glossary.md) for the rest.

## Intent

Some power switches also measure what flows through them. panio should be able
to answer "how much power is this target drawing right now?" as a capability of
the power channel, for a person at the CLI and for an agent over MCP. The user
asked for current consumption only, as a first step.

## Goals

- `panio power-meter [target]` prints the present draw, with `--json`.
- The same reading as an MCP tool, `power_meter`.
- `kasaplug` and `shellyplug` can supply the reading.
- Any other meter works through a custom hook script.

## Non-goals

- History, sampling, logging, graphs or dashboards.
- Energy totals (Wh) and cost.
- Thresholds, alerts, or using the draw to decide whether a target is on.
- `zigplug` and `cambrionix` support. They can follow the same contract later.

## Anti-goals

- panio must not guess which helper to call from another hook's text. Hooks
  stay opaque.
- A reading must never switch anything.

## Approaches considered

1. **New `meter_cmd` hook that prints JSON (chosen by the user).** Fits the
   existing hook model, carries volts and amps beside watts, and can grow new
   fields without breaking old scripts.
2. **New `meter_cmd` hook that prints bare watts.** Simplest script to write,
   but adding voltage or current later would change the contract.
3. **No hook; panio calls the helper named in `state_cmd`.** Nothing to
   configure, but it breaks for any hook wrapped in a script, `ssh` or `sed`.

## Design

### Lab file

One new optional key on the power channel, set with
`panio power set -t <target> --meter-cmd <cmd>`:

```toml
[targets.pi5.power]
state_cmd = "kasaplug -d strip.example state 0"
meter_cmd = "kasaplug -d strip.example meter 0"
```

`meter_cmd` belongs to the whole channel. Named power levels do not get their
own; one outlet feeds the target whatever level switched it. (Agent's call.)

### Hook contract

- Runs through `sh -c` on the host the power channel is bound to, like the
  other hooks, and takes the same hook lock as `state_cmd`.
- Exit 0 and one JSON object on the first line of stdout:

  ```json
  {"power_w": 1.2, "voltage_v": 123.1, "current_a": 0.016}
  ```

- `power_w` is required and must be a finite number. `voltage_v` and
  `current_a` are optional. Unknown keys are ignored.
- A switched-off outlet is a valid reading of 0 W, not an error.
- Errors follow the existing bands: no `meter_cmd` exits 3 (`not_configured`)
  with the `--meter-cmd` hint; a failing hook or output that does not match
  the contract exits 101 (`helper_failed`); a missing program exits 3.

### Command

```
$ panio power-meter pi5
Power 1.2 W  (123.1 V, 0.016 A)
$ panio power-meter pi5 --json
{"target":"pi5","power_w":1.2,"voltage_v":123.1,"current_a":0.016}
```

A top-level command beside `power-state`, not a `power` subcommand, so the two
read commands match. (Agent's call.) Absent optional fields are left out of
both outputs.

### Helpers

`kasaplug meter [id]` and `shellyplug meter [id]` print the contract's JSON
and exit non-zero, with a plain message, when the device has no metering.
`status` keeps its human-readable output.

### Other surfaces

- MCP: a read-only `power_meter` tool taking `target`, returning the JSON.
- `panio doctor`: `meter_cmd` is probed like the other hooks (is its program
  there and executable). It does not run the reading.
- Docs: `docs/power.md` (generic hooks, both helper sections),
  `docs/dev/adding-power-helpers.md` (the contract), `docs/mcp.md`, and the
  bundled panio skill.

## Left to the builder

- Where the parsing function lives and how it shares code with
  `read_state_cmd`.
- Number formatting in the human-readable line.
- Shelly API details per device generation.

## Tests

- Unit: contract parsing (good, missing `power_w`, non-number, extra keys,
  junk after the first line).
- Helper: `kasaplug meter` against the existing protocol stub; the same for
  `shellyplug`.
- CLI and MCP: a target whose `meter_cmd` is an `echo`, and one without the
  hook (exit 3).
- Hardware: one real reading from a Kasa strip outlet with a known load.
