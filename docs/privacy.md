<!--
SPDX-FileCopyrightText: 2026 The Panio Authors
SPDX-License-Identifier: Apache-2.0
-->

# Privacy policy

Panio is a command-line tool that runs on your own computers. It collects no
personal data, and it sends nothing to the Panio authors or to any third
party.

## No telemetry

Panio has no telemetry, analytics, usage statistics, crash reporting,
accounts, license checks, or automatic update checks. It never contacts the
Panio authors, GitHub, or any other online service on its own.

## What Panio connects to

Panio talks only to the devices and hosts that you name in your lab file or
on the command line: serial ports, USB devices, HDMI capture cards, smart
plugs and power strips, network switches, Intel AMT hosts, and the control
hosts you reach over SSH. That traffic stays between your computers and
those devices.

## Screen capture and OCR

The capture daemon keeps the latest frames from your capture card in memory.
A screenshot is written to disk only when you ask for one, at the path you
give. The live dashboard listens on `127.0.0.1` only.

OCR runs on your computer, using Apple Vision on macOS, `Windows.Media.Ocr`
on Windows, and Tesseract or RapidOCR on Linux. Images and recognized text
are never sent to an online service.

## Serial logs and other local data

Everything Panio writes is a file owned by the user who runs it. Panio has no
system service or shared account of its own.

- **Serial logs.** The serial daemon records what each target printed in
  `/tmp/panio-<uid>/serialcap/<target>/capture/<interface>/serial.jsonl`
  (on Windows, under your user's temp folder instead of `/tmp`). The
  `panio-<uid>` folder is created owner-only (mode 0700), so other users on
  the machine cannot read it. Each log keeps at most five 1 MiB
  segments, and the oldest is deleted as new output arrives. Most systems
  also clear `/tmp` when the machine restarts. Set
  `PANIO_RUNTIME_BASE` to keep these files somewhere else.
- **Daemon files.** The same `panio-<uid>` folder holds each daemon's
  discovery file, lock and error log.
- **State.** Small state files live under `~/.local/share/panio`.
- **Your files.** Your lab file, and any screenshots or captures you ask for,
  are written where you put them.

You can delete any of these at any time. Stopping the daemons first
(`panio daemons stop --all`) keeps them from being recreated right away.

## SSH

For [distributed control](distributed-control.md), Panio runs your system's
`ssh` client to reach the control hosts in your lab file. It uses your own
SSH keys and configuration, and the connection is encrypted end to end
between your computers. Panio does not store or copy your SSH keys.

## Passwords and tokens

Some helpers need a device password or API token, for example for Intel AMT
or Home Assistant. Panio reads it from an environment variable, a file, or a
command you choose (such as a password manager), and only when it is needed.
The secret never goes in the lab file or on the command line, and Panio sends
it only to the device it belongs to. Some local daemons also use a random
per-run access token, kept in an owner-only file.

## Third parties

The package managers you install Panio with (winget, Homebrew, apt) and
GitHub, which hosts the downloads, have their own privacy policies. If you
connect an AI agent to Panio's [MCP server](mcp.md), what that agent does
with the output is covered by the agent provider's policy. This
documentation site is static and has no analytics or tracking.

## Contact

Questions about this policy: open an issue at
<https://github.com/curtisgalloway/panio/issues>.
