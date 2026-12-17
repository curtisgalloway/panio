<!--
SPDX-FileCopyrightText: 2026 The Panio Authors
SPDX-License-Identifier: Apache-2.0
-->

# Privacy details

This page describes, for the current release, what Panio connects to and
what it stores on your computer. It fills in the specifics behind the
[privacy policy](privacy.md), and it changes as Panio changes. Where the two
ever disagree, the policy is what Panio commits to.

## No telemetry

Panio has no telemetry, analytics, usage statistics, crash reporting,
accounts, license checks, or automatic update checks. Neither Panio nor any of
its helpers contacts the Panio authors, GitHub, or any other online service
on its own. This holds for every helper that ships with Panio.

## What Panio connects to

Panio and its helpers make network connections only when you run a command
that needs one, and only to places you chose.

**Your lab devices.** Each helper talks directly to the device you name,
over your own network or a USB or serial cable. None of them uses a vendor
cloud or account.

| Helper | What it talks to |
|---|---|
| `shellyplug` | Shelly plugs, over their local HTTP API |
| `kasaplug` | TP-Link Kasa plugs and strips, over their local protocol |
| `switchport` | Network switches, over SNMP or the switch's own web page |
| `amt` | Intel AMT hosts, over HTTP or TLS |
| `jetkvm` | JetKVM devices, directly on your network |
| `netbootd` | Answers DHCP, TFTP and HTTP requests from your targets |
| `zigplug` | Zigbee plugs, through a USB Zigbee radio |
| `hdmicap`, `serialcap`, `ch9329`, `hidrig`, `cambrionix`, `dsdrelay`, `dsdble`, `phidget`, `usbtoggle` | Local USB, serial and Bluetooth devices only |

**Control hosts.** For [distributed control](distributed-control.md), Panio
connects over SSH to the hosts in your lab file (see [SSH](#ssh)).

**Lab file sync.** `panio config sync` downloads your lab file from the git
repository or HTTPS URL you give it, with an optional access token.

**Setup.** `panio setup` installs the RapidOCR engine from the Python Package
Index (PyPI) when your lab file asks for GUI OCR on Linux. The OCR model
files come inside that download, so OCR itself never goes online. Run from a
source checkout, `panio setup` also builds the helpers: uv downloads the
`zigplug` helper's dependencies from PyPI, Cargo downloads Rust dependencies
from crates.io and Go downloads the `jetkvm` helper's modules through your Go
module proxy (by default proxy.golang.org). A packaged install (winget,
Homebrew, apt) skips those builds.

**Your own commands.** Power hooks, named actions and `--*-command` secret
sources are shell commands that you write, and Panio runs them as written.
For example, the Home Assistant power hook in the
[power guide](power.md) calls your Home Assistant server. Where those
commands send data is up to you, and Panio adds nothing to them.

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

- **Serial logs.** The serial daemon records what each target printed in a
  per-user folder in the system temporary directory by default (`/tmp` on
  Linux and macOS, your temp folder on Windows). Panio creates that folder
  owner-only, so other users on the machine cannot read it. Set
  `PANIO_RUNTIME_BASE` to put it somewhere else. Each log keeps at most five
  1 MiB segments, and the oldest is deleted as new output arrives. Most
  systems also clear `/tmp` when the machine restarts.
- **Daemon files.** The same folder holds each daemon's discovery file, lock
  and error log.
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

Some helpers need a device password or API token, for example an Intel AMT password or the
token for `panio config sync`. Panio reads it from an environment variable, a file, or a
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
