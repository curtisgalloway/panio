// Copyright 2026 The Panio Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! panio — agent-controlled target machine wrangler.
//!
//! Rust rewrite of the control plane (see docs/config-redesign.md). The lab
//! file is the single, CLI-managed source of truth for hosts, targets, and the
//! channels that connect them. This module is the CLI surface; the model and
//! editor live in [`model`] and [`labfile`].

mod action_guard;
mod action_guard_store;
mod actions;
mod adb;
mod daemons;
mod discover;
mod dispatch;
mod doctor;
mod error;
mod labfile;
mod labsync;
mod lease;
mod lease_cmd;
mod mcp;
mod meter;
mod model;
mod netboot;
mod netif;
mod platform;
mod power;
mod serial;
mod setup;
mod skills;
mod ssh;
mod state;
#[cfg(test)]
mod stubhttp;
mod video;

use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};
use clap::{Parser, Subcommand};

use labfile::LabFile;
use model::{Lab, ResolvedChannel, ResolvedTarget};

/// What `--version` prints. The tag is the only version source in this repo
/// (every `Cargo.toml` stays at its placeholder), so the release workflow
/// exports `PANIO_VERSION` from the tag when it builds each package and the
/// binary bakes it in here. A build without it — `cargo install --path`, a
/// dev checkout, `brew install --HEAD` — says so, rather than print the
/// placeholder as if it were an installed version. `cli/build.rs` makes cargo
/// rebuild when the variable changes.
const VERSION: &str = match option_env!("PANIO_VERSION") {
    Some(v) => v,
    None => concat!(env!("CARGO_PKG_VERSION"), " (unversioned dev build)"),
};

#[derive(Parser)]
#[command(
    name = "panio",
    version = VERSION,
    about = "Agent-controlled target machine wrangler.",
    after_help = error::EXIT_STATUS_HELP
)]
struct Cli {
    /// Path to the lab config file (default: $PANIO_LAB or ~/.config/panio/lab.toml).
    #[arg(long, global = true)]
    lab: Option<String>,
    /// On failure, also print a one-line JSON error object as the last line
    /// of stderr (same as PANIO_JSON_ERRORS=1).
    // Overrides itself so a repeat is accepted: dispatch always adds one for
    // the remote panio, whether or not the user's argv already had it.
    #[arg(long, global = true, overrides_with = "json_errors")]
    json_errors: bool,
    /// Plugin roots for out-of-tree helpers and skills, in PATH syntax
    /// (`:`-separated; `;` on Windows). Replaces PANIO_PLUGIN_PATH for this
    /// command and everything it starts. Dispatch passes a host's lab
    /// `plugin_path` this way. Goes before the subcommand.
    // Not `global`: `host add/set --plugin-path` is the lab field of the same
    // name, and a global flag would collide with it.
    #[arg(long, value_name = "LIST")]
    plugin_path: Option<String>,
    /// Read the lease token from this file, delete the file, and use the
    /// token as PANIO_LEASE. Dispatch passes it for interactive commands,
    /// which cannot forward environment variables. A remote panio older than
    /// this flag rejects it with a usage error (the same version skew as
    /// `--json-errors`).
    #[arg(long, value_name = "PATH", hide = true)]
    lease_file: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create an empty lab file.
    Init {
        /// Where to create it (default: --lab path or ~/.config/panio/lab.toml).
        #[arg(long)]
        path: Option<String>,
    },
    /// Inspect and edit the lab configuration file.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Manage control hosts declared in the lab.
    Host {
        #[command(subcommand)]
        cmd: HostCmd,
    },
    /// Manage targets.
    Target {
        #[command(subcommand)]
        cmd: TargetCmd,
    },
    /// Manage a target's serial channels.
    Serial {
        #[command(subcommand)]
        cmd: SerialCmd,
    },
    /// Configure a target's netboot channel and run DHCP+TFTP netboot.
    Netboot {
        #[command(subcommand)]
        cmd: NetbootCmd,
    },
    /// Manage the USB-Ethernet link: switch mode (netboot | link | ffx | off).
    Netif {
        #[command(subcommand)]
        cmd: NetifCmd,
    },
    /// Configure and drive a target's power channel (default hooks and named levels).
    Power {
        #[command(subcommand)]
        cmd: PowerCmd,
    },
    /// Configure and drive a target's HDMI-capture (video) channel.
    Video {
        #[command(subcommand)]
        cmd: VideoCmd,
    },
    /// Inject USB HID keyboard/mouse input via the target's configured helper.
    Hid {
        #[command(subcommand)]
        cmd: HidCmd,
    },
    /// Reserve a whole target for one holder (acquire, renew, release, status,
    /// cleanup, override-cleanup).
    ///
    /// `acquire` prints a secret token; pass it to later commands in
    /// PANIO_LEASE. A lease ends on its own after its duration or when idle,
    /// and anyone can take it with `acquire --preempt`. When the cleanup after
    /// a lease fails, the target stays blocked (exit 24) until `lease cleanup`
    /// verifies it or `lease override-cleanup` clears it.
    Lease {
        #[command(subcommand)]
        cmd: LeaseCmd,
    },
    /// Switch a shared USB device between the control host and the target —
    /// an Openterface KVM-Go's onboard microSD card, or a Mini-KVM's
    /// switchable USB-A port, or a toggle-only USB sharing switch pressed by
    /// a relay (`usbtoggle`). Only one side sees it at a time.
    Usb {
        #[command(subcommand)]
        cmd: UsbCmd,
    },
    /// Run a target's named actions: reset, recovery, boot straps and other
    /// controls that are not power, each an opaque hook command in the lab.
    Action {
        #[command(subcommand)]
        cmd: ActionCmd,
    },
    /// Drive an Android target over adb (console, screencap, input).
    Adb {
        #[command(subcommand)]
        cmd: AdbCmd,
    },
    /// Open the combined video+serial dashboard, starting daemons if needed.
    ///
    /// Prints the dashboard link: it carries a single-use ticket that expires
    /// in 2 minutes, never a daemon token, so rerun `console` for a fresh one.
    /// Inside an SSH session (SSH_CONNECTION, SSH_CLIENT or SSH_TTY set) no
    /// browser is launched on this machine: instead it prints the `ssh -N -L`
    /// command that forwards the dashboard port to your own machine.
    Console {
        #[command(flatten)]
        target: TargetArg,
        /// Serial interface name to preselect in the dashboard terminal.
        #[arg(long, short)]
        interface: Option<String>,
        /// Launch a browser on this machine even inside an SSH session.
        #[arg(long)]
        open: bool,
        /// No longer needed: the link is always printed. Accepted so older
        /// scripts keep working.
        #[arg(long, hide = true)]
        print_url: bool,
    },
    /// Run the target's configured power-cycle command.
    ///
    /// With a state_cmd at the chosen level, waits until it reports power back on.
    PowerCycle {
        #[command(flatten)]
        target: TargetArg,
        /// Use this named power level's cycle_cmd (and state_cmd) instead of
        /// the default hooks, e.g. `hard` for a mains cut. `default` names the
        /// default hooks.
        #[arg(long, value_name = "NAME")]
        level: Option<String>,
    },
    /// Show whether the target is powered on (via state_cmd or the serial sense line).
    ///
    /// Without --level, a target with named power levels gets one line per
    /// level, the default level first.
    PowerState {
        #[command(flatten)]
        target: TargetArg,
        /// Report only this named power level (its state_cmd); `default`
        /// reports only the default level.
        #[arg(long, value_name = "NAME")]
        level: Option<String>,
    },
    /// Show the target's present power draw (via meter_cmd).
    ///
    /// Runs the power channel's meter_cmd, which prints one JSON line
    /// `{"power_w": 1.2, "voltage_v": 123.1, "current_a": 0.016}`; only
    /// power_w is required. A switched-off outlet reads 0 W. Reading never
    /// switches anything. Exits 3 when the channel has no meter_cmd and 101
    /// when the hook fails or prints something else.
    PowerMeter {
        #[command(flatten)]
        target: TargetArg,
        /// Print one JSON line {"target", "power_w"} plus "voltage_v" and
        /// "current_a" when the meter reports them.
        #[arg(long)]
        json: bool,
    },
    /// Check required configuration and probe channels against reality over SSH.
    ///
    /// One line per channel: target, channel, @host, status, detail. A power,
    /// hid, usb, or actions channel set with `--doctor` also runs its helper's
    /// own read-only check (`<program> <transport options> doctor --json`,
    /// 10 s limit) and lists each result under the channel as `ok`, `warn`, or
    /// `FAIL`; a helper without that check shows `no-check`. Exits 1 when any
    /// line is a problem (MISSING, unreachable, CONFLICT, MISMATCH, FAIL);
    /// `warn` and `no-check` are not problems.
    Doctor {
        /// Target to check (default: all).
        target: Option<String>,
        /// Only check channels on this host.
        #[arg(long)]
        host: Option<String>,
    },
    /// List this host's hardware for lab authoring (USB-Ethernet, serial, capture).
    Discover {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Propose a `[targets.<name>]` lab block from hardware discovered on a host.
    Configure {
        /// Target name to propose a block for.
        target: String,
        /// Lab host the target is wired to ('local' or a declared host).
        #[arg(long, short = 'H')]
        host: String,
    },
    /// Build and install panio's binaries (daemons + CLI) from a source clone.
    Setup {
        /// Provision this lab host over SSH instead of locally (requires the
        /// panio CLI + source already on the host).
        #[arg(long)]
        host: Option<String>,
        /// Do only the steps that need nothing beyond cargo: build and
        /// install the Rust crates, copy the bundled agent skills, and drop
        /// stale helper copies. Skips whatever needs sudo or a second
        /// toolchain — the OCR helper and zigplug everywhere, the setuid
        /// bpf-helper on macOS, the device-group check on Linux. The fast
        /// path for iterating on the Rust code.
        #[arg(long)]
        rust_only: bool,
    },
    /// Serve runtime commands as MCP tools over stdio, for agent harnesses
    /// (experimental).
    ///
    /// Speaks newline-delimited JSON-RPC on stdin/stdout until stdin closes;
    /// configure it in the harness as a stdio server whose command is
    /// `panio mcp`. Tools: target_list, video_shot, video_read, serial_status, serial_evidence, serial_wait, serial_log,
    /// serial_send, hid_send, action_list, action_run, power_state, power_meter,
    /// power_on, power_off, power_cycle.
    /// Each tool runs the
    /// matching panio command, so remote targets dispatch over SSH as usual.
    Mcp,
    /// Run a helper binary from panio's private libexec dir (omit NAME to
    /// list the installed helpers).
    ///
    /// Everything after the helper name goes to the helper, so
    /// panio helper serialcap --help shows the helper's own help.
    ///
    /// Runs locally unless --host or -t names where the hardware is:
    /// panio helper -t pi5 --channel power -- cambrionix -d /dev/ttyUSB0 state
    /// runs on the host the lab binds pi5's power channel to. Put these
    /// flags before the helper name.
    ///
    /// Helpers from a PANIO_PLUGIN_PATH root are listed as
    /// "<name><TAB>plugin: <root>" and never replace a bundled helper.
    Helper {
        /// Run on this lab host instead of locally.
        #[arg(long, conflicts_with = "target")]
        host: Option<String>,
        /// Run on this target's host: the host of --channel, or the one host
        /// all of its channels share.
        #[arg(short, long)]
        target: Option<String>,
        /// Channel whose host to run on (netboot, serial, power, video, hid,
        /// usb, adb). Requires -t.
        #[arg(long, requires = "target")]
        channel: Option<String>,
        /// Serial interface whose host to run on, when the target's serial
        /// interfaces are on more than one host. Requires --channel serial.
        #[arg(short, long, requires = "channel")]
        interface: Option<String>,
        /// Helper name (e.g. hdmicap, hidrig, zigplug), then the arguments
        /// passed through to it.
        #[arg(
            value_names = ["NAME", "ARGS"],
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        command: Vec<String>,
    },
    /// List the agent skills bundled with panio, or print one's SKILL.md
    /// (the guides that teach an agent how to drive a target). Omit NAME to
    /// list them. Skills from a PANIO_PLUGIN_PATH root are listed too,
    /// marked "plugin: <root>".
    Skill {
        /// Skill to print (e.g. panio, kvm-puppeting).
        name: Option<String>,
        /// Print the SKILL.md file path instead of its contents.
        #[arg(long)]
        path: bool,
    },
    /// List, stop, or restart panio's background daemons on this host.
    Daemons {
        #[command(subcommand)]
        cmd: Option<DaemonsCmd>,
    },
}

/// A runtime verb's target: named either positionally (`netboot stop pi5`) or
/// as `-t/--target` (`netboot stop -t pi5`), never both, and optional wherever
/// the lab has exactly one target.
///
/// Flattened into every runtime verb rather than spelled out per variant, so
/// the two spellings cannot drift apart again (GitHub #203) and so the
/// "specify one with -t" that [`resolve_single_target`] prints is true of
/// every command that can print it. The config verbs (`set`, `rm`, `add`)
/// deliberately do not use this: they require `-t`, because a command that
/// creates or destroys configuration should not act on an implicit target.
#[derive(clap::Args, Debug, Clone, Default)]
struct TargetArg {
    /// Target to act on (optional when the lab has exactly one).
    #[arg(value_name = "TARGET", conflicts_with = "target")]
    target_pos: Option<String>,
    /// The same target, named the way the config verbs name it. Give it this
    /// way or positionally, not both.
    #[arg(long, short)]
    target: Option<String>,
}

impl TargetArg {
    /// The target the user named, whichever spelling they used; `None` when
    /// they named none and the sole configured target should be resolved.
    ///
    /// The single place the two spellings are merged. Every runtime verb goes
    /// through it, so there is no per-verb merge to get wrong or forget.
    fn name(&self) -> Option<&str> {
        self.target_pos.as_deref().or(self.target.as_deref())
    }
}

/// `--doctor` / `--no-doctor` on the `set` verbs of the channels whose hooks
/// name a helper (power, hid, usb, action): opt the channel in to, or out
/// of, the helper's own read-only `doctor --json` check (#304).
#[derive(clap::Args, Debug, Clone, Default)]
struct DoctorFlag {
    /// Have `panio doctor` also run the helper's own read-only health
    /// check, `<program> <transport options> doctor --json`. Only for a
    /// helper that implements it (docs/dev/adding-power-helpers.md).
    #[arg(long, conflicts_with = "no_doctor")]
    doctor: bool,
    /// Stop running the helper's doctor check (the default).
    #[arg(long)]
    no_doctor: bool,
}

impl DoctorFlag {
    /// `Some(true)`/`Some(false)` when either flag was given, else `None`
    /// (leave the lab file's setting alone).
    fn value(&self) -> Option<bool> {
        match (self.doctor, self.no_doctor) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        }
    }
}

#[derive(Subcommand)]
enum DaemonsCmd {
    /// List running daemons and stray helper processes (the default).
    List,
    /// Stop daemons — named ones, or every one with --all.
    Stop {
        /// Daemons as `panio daemons` lists them: a bare name (serialcap,
        /// zigplug, netbootd) stops every instance of that daemon; the
        /// `NAME[TARGET]` form (`'serialcap[pi5]'` — quote it, `[]` is a
        /// shell glob) stops one target's instance.
        names: Vec<String>,
        /// Stop every daemon, and TERM stray helper processes too.
        #[arg(long)]
        all: bool,
        /// SIGKILL anything still alive after the 3 s grace period.
        #[arg(long)]
        force: bool,
    },
    /// Restart capture daemons (serialcap, hdmicap) from their current
    /// binary — the clean fix after an upgrade leaves stale ones running.
    Restart {
        /// Daemons to restart, as `panio daemons` lists them: a bare name
        /// (serialcap, hdmicap) restarts every instance of that daemon; the
        /// `NAME[TARGET]` form (`'hdmicap[pi5]'` — quote it, `[]` is a shell
        /// glob) restarts one target's instance. Empty with --all restarts
        /// every restartable daemon.
        names: Vec<String>,
        /// Restart every running serialcap/hdmicap daemon.
        #[arg(long)]
        all: bool,
        /// Restart only daemons with proven binary content changes; unknown identity is skipped.
        #[arg(long)]
        stale: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Show the whole lab: hosts and targets, each channel with its host.
    Show,
    /// Print the active lab file path.
    Path,
    /// Open the raw lab file in $EDITOR.
    Edit,
    /// Pull the lab file from git or an HTTPS URL; the local copy becomes read-only.
    ///
    /// The first run names the source (`--git` + `--path`, or `--url`); later
    /// runs re-pull from it. Commands
    /// never fetch on their own: run this (by hand or from a timer) to pick up
    /// changes. A copy more than 7 days old prints a warning on every command.
    /// The fetched file is validated first, so a bad push leaves the local lab
    /// in place.
    Sync {
        /// Git remote holding the lab (anything `git fetch` accepts: an SSH or
        /// HTTPS URL, or a local path). Recorded for later runs.
        #[arg(long, requires = "path")]
        git: Option<String>,
        /// Path of the lab file inside that repository.
        #[arg(long, requires = "git")]
        path: Option<String>,
        /// Branch, tag or commit to read (default: the remote's default branch).
        #[arg(long = "ref", value_name = "REF", requires = "git")]
        git_ref: Option<String>,
        /// HTTPS URL of the lab file (plain http:// only to a loopback
        /// address). Sent with `Authorization: Bearer <token>` when a token is
        /// set; recorded for later runs.
        #[arg(long, conflicts_with_all = ["git", "path", "git_ref"])]
        url: Option<String>,
        /// File holding the bearer token for --url. The path is recorded, not
        /// the token. $PANIO_LAB_TOKEN, when set, takes precedence.
        #[arg(long, requires = "url")]
        token_file: Option<PathBuf>,
        /// Command that prints the bearer token for --url (run with `sh -c`,
        /// 30 s limit), such as `op read …`. The command is recorded, not the token.
        #[arg(long, requires = "url")]
        token_command: Option<String>,
        /// Replace a lab that was edited locally since the last sync, or one
        /// that was never synced.
        #[arg(long)]
        force: bool,
        /// Stop syncing: keep the lab as it is and make it locally editable again.
        #[arg(long, conflicts_with_all = ["git", "path", "git_ref", "url", "force"])]
        detach: bool,
    },
}

#[derive(Subcommand)]
enum HostCmd {
    /// List control hosts.
    List,
    /// Show a host and the channels that live on it.
    Show { name: String },
    /// Declare a control host.
    Add {
        name: String,
        /// ssh destination: user@host, an ssh_config alias, or 'local'.
        #[arg(long)]
        ssh: String,
        /// Free-text description of this control host (its role, location, …).
        #[arg(long)]
        description: Option<String>,
        /// This host's FQDN, so a machine can recognize itself when the lab
        /// file is shared across hosts (matched against `hostname -f`).
        #[arg(long)]
        hostname: Option<String>,
        #[arg(long)]
        identity: Option<String>,
        #[arg(long)]
        control_path: Option<String>,
        #[arg(long)]
        panio_cmd: Option<String>,
        /// Plugin roots on this host for out-of-tree helpers and skills (its
        /// PANIO_PLUGIN_PATH syntax), passed to the remote panio on every
        /// dispatch here.
        #[arg(long, value_name = "LIST")]
        plugin_path: Option<String>,
    },
    /// Update an existing host (only the options you pass change).
    Set {
        name: String,
        #[arg(long)]
        ssh: Option<String>,
        /// Free-text description of this control host (its role, location, …).
        #[arg(long)]
        description: Option<String>,
        /// This host's FQDN for self-recognition (matched against `hostname -f`).
        #[arg(long)]
        hostname: Option<String>,
        #[arg(long)]
        identity: Option<String>,
        #[arg(long)]
        control_path: Option<String>,
        #[arg(long)]
        panio_cmd: Option<String>,
        /// Plugin roots on this host (its PANIO_PLUGIN_PATH syntax), passed
        /// to the remote panio on every dispatch here. Empty clears it.
        #[arg(long, value_name = "LIST")]
        plugin_path: Option<String>,
    },
    /// Remove a host (refused if any target still binds to it).
    Rm { name: String },
}

#[derive(Subcommand)]
enum TargetCmd {
    /// List targets with their host(s) and channels.
    List,
    /// Show target configuration(s), each channel with its resolved host.
    Show { name: Option<String> },
    /// Create a target.
    Add {
        name: String,
        #[arg(long)]
        host: Option<String>,
        /// Free-text description of the target (accepts `--note` as an alias).
        #[arg(long, alias = "note")]
        description: Option<String>,
    },
    /// Update a target's default host, description, or lease requirement.
    Set {
        name: String,
        #[arg(long)]
        host: Option<String>,
        /// Free-text description of the target (accepts `--note` as an alias).
        #[arg(long, alias = "note")]
        description: Option<String>,
        /// Require a lease for every command on this target (`true`), or stop
        /// requiring one (`false` removes the key). Every channel must be on the
        /// target's default host (`--host`); otherwise this is refused.
        #[arg(long, value_name = "BOOL")]
        lease_required: Option<bool>,
    },
    /// Rename a target, carrying all its channels.
    Rename { old: String, new: String },
    /// Remove a target and all its channels.
    Rm { name: String },
}

#[derive(Subcommand)]
enum FaultCmd {
    /// Add or replace a fault rule on a serial interface.
    ///
    /// PATTERN is a literal byte string (no regex, 1..=1024 bytes). `serial
    /// wait` and the MCP `serial_wait` tool end with status `fault` naming the
    /// rule when it appears in fresh bytes before `--pattern` does; a fault
    /// is an observation, so the command still exits 0. `serial transact`
    /// does not apply fault rules. At most 32 rules per interface.
    Set {
        /// Rule name (letters, digits, `.`, `_`, `-`); setting an existing
        /// name replaces its pattern.
        name: String,
        /// Literal text to look for in received serial bytes.
        pattern: String,
        /// Target the interface belongs to.
        #[arg(long, short)]
        target: String,
        /// Interface name (optional when the target has only one).
        #[arg(long, short)]
        interface: Option<String>,
    },
    /// Remove a fault rule from a serial interface (an error if absent).
    Rm {
        /// Name of the rule to remove.
        name: String,
        /// Target the interface belongs to.
        #[arg(long, short)]
        target: String,
        /// Interface name (optional when the target has only one).
        #[arg(long, short)]
        interface: Option<String>,
    },
}

#[derive(Subcommand)]
enum SerialCmd {
    /// Add a named serial console to a target.
    Add {
        name: String,
        #[arg(long, short)]
        target: String,
        #[arg(long, short)]
        device: String,
        #[arg(long, default_value_t = 115200)]
        baud: i64,
        #[arg(long)]
        sense: Option<String>,
        /// This interface's FTDI DTR line is wired to the J2 power-button
        /// header — enables `serial dtr` / `serial reset` on it.
        #[arg(long)]
        power_button: bool,
        #[arg(long)]
        host: Option<String>,
        /// Fixed port for the target's serialcap daemon (it serves every
        /// interface, so set it on one). 0 or unset = OS-assigned.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Update an existing serial interface (only the options you pass change).
    Set {
        name: String,
        #[arg(long, short)]
        target: String,
        #[arg(long, short)]
        device: Option<String>,
        #[arg(long)]
        baud: Option<i64>,
        #[arg(long)]
        sense: Option<String>,
        /// Opt this interface in/out of DTR power-button control (`--power-button`
        /// to enable, `--power-button false` to revoke).
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        power_button: Option<bool>,
        #[arg(long)]
        host: Option<String>,
        /// Fixed port for the target's serialcap daemon; 0 clears it
        /// (OS-assigned). Takes effect when the daemon next starts.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Remove a named serial interface from a target.
    Rm {
        name: String,
        #[arg(long, short)]
        target: String,
    },
    /// Manage serial fault rules (set, rm).
    ///
    /// A fault rule is a named literal pattern on a serial interface. When it
    /// appears in the bytes `serial wait` acquires, the wait ends with status
    /// `fault` naming the rule.
    Fault {
        #[command(subcommand)]
        cmd: FaultCmd,
    },
    /// Open an interactive serial console (via tio) on the channel's host.
    Connect {
        #[command(flatten)]
        target: TargetArg,
        /// Interface name (default: the only one).
        #[arg(long, short)]
        interface: Option<String>,
    },
    /// Start the serialcap daemon (owning every configured interface).
    Watch {
        #[command(flatten)]
        target: TargetArg,
        #[arg(long, default_value_t = serial::DEFAULT_PORT)]
        port: u16,
    },
    /// Stop the running serialcap daemon.
    Stop {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Send a line of input to the console through the running daemon.
    Send {
        /// With two positionals the first is the target (`serial send pi5
        /// "text"`); with one, it is the text itself (`serial send "text"`).
        #[arg(value_name = "TARGET|TEXT")]
        first: String,
        /// Text to send (when the first positional is the target).
        #[arg(value_name = "TEXT")]
        second: Option<String>,
        #[arg(long, short, conflicts_with = "second")]
        target: Option<String>,
        #[arg(long, short)]
        interface: Option<String>,
        /// Per-byte pacing in ms for slow polled consoles (0 = full rate).
        #[arg(long, default_value_t = 0)]
        pace_ms: u32,
        /// Don't append a carriage return after the text.
        #[arg(long)]
        no_newline: bool,
    },
    /// Print captured serial output (reads serialcap's on-disk log).
    Log {
        #[command(flatten)]
        target: TargetArg,
        #[arg(long, short)]
        interface: Option<String>,
        /// Show only the most recent N lines.
        #[arg(long, short = 'n')]
        tail: Option<u64>,
        /// Lowest line sequence number (inclusive).
        #[arg(long)]
        from: Option<u64>,
        /// Highest line sequence number (inclusive).
        #[arg(long)]
        to: Option<u64>,
        /// Only lines newer than this sequence number.
        #[arg(long)]
        since: Option<u64>,
        /// Keep raw bytes (ANSI/control) instead of cleaning.
        #[arg(long)]
        raw: bool,
        /// Emit JSON Lines instead of formatted text.
        #[arg(long)]
        json: bool,
        /// Exclude the current unterminated line.
        #[arg(long)]
        no_pending: bool,
        /// Fail (exit 100, daemon_down) instead of reading the on-disk log
        /// when the serialcap daemon is not running. Without it, a stopped
        /// daemon only prints a warning on stderr: the log may be stale.
        #[arg(long)]
        require_live: bool,
    },
    /// Read immutable received chunks as JSON without opening a device.
    /// Includes exact bytes, original RX times, capture epoch, generation,
    /// observation time and explicit retention/corruption diagnostics.
    Evidence {
        #[command(flatten)]
        target: TargetArg,
        /// Interface name (optional when only one is configured).
        #[arg(long, short)]
        interface: Option<String>,
        /// Capture epoch (defaults to latest retained); required with --since.
        #[arg(long)]
        epoch: Option<String>,
        /// Return RX sequences strictly after this cursor within --epoch.
        #[arg(long, requires = "epoch")]
        since: Option<u64>,
        /// Maximum raw bytes (1..=1048576, default 65536); JSON overhead is extra.
        /// Stops before oversized chunks and reports a continuation cursor.
        #[arg(long, default_value_t = serial::DEFAULT_EVIDENCE_BYTES, value_parser = clap::value_parser!(u64).range(1..=serial::MAX_EVIDENCE_BYTES))]
        max_bytes: u64,
    },
    /// Acquire fresh serial evidence until a pattern, a lab fault rule,
    /// deadline or byte cap. Returns JSON with timing, raw records and
    /// explicit stop status; never sends input, resets hardware or restarts a
    /// daemon. Fault rules (`serial fault set`) apply automatically: status
    /// `fault` names the rule, and still exits 0.
    Wait {
        #[command(flatten)]
        target: TargetArg,
        /// Interface name (optional when only one is configured).
        #[arg(long, short)]
        interface: Option<String>,

        /// Capture epoch from serial status/evidence; prevents stale data matching.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        epoch: String,
        /// Exclusive RX chunk sequence boundary within that epoch.
        #[arg(long)]
        since: u64,
        /// Finite acquisition deadline in ms, including journal catch-up
        /// (0 = one immediate observation; max 1 hour).
        #[arg(long, default_value_t = 30000, value_parser = clap::value_parser!(u64).range(0..=3600000))]
        timeout_ms: u64,
        /// Raw evidence byte cap, including fault bytes (1..=1048576).
        #[arg(long, default_value_t = 65536, value_parser = clap::value_parser!(u64).range(1..=1048576))]
        max_bytes: u64,
        /// Total JSON stdout byte cap, including follow events (4096..=8388608).
        #[arg(long, default_value_t = 8388608, value_parser = clap::value_parser!(u64).range(4096..=8388608))]
        max_output_bytes: u64,
        /// Stop when this literal UTF-8 string appears in fresh raw bytes.
        /// A match is observation, not proof of target command execution.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        pattern: Option<String>,
        /// Include the trailing unterminated bytes acquired after the boundary.
        #[arg(long)]
        include_pending: bool,
        /// Deliver newline-terminated rows as NDJSON before the final result.
        /// The first row may start mid-line and is marked prefix_unknown.
        #[arg(long)]
        follow: bool,
    },
    /// Send input and wait for its reply as one locked exchange.
    ///
    /// Prints the `serial wait` result JSON (status, records, pending, …) plus
    /// sent_bytes. Only bytes received after the send count. Other
    /// transactions on the interface queue behind this one; `serial send`
    /// and dashboard keystrokes are refused while it runs. A match is
    /// observation, not proof the target executed the command; nothing is
    /// retried. Needs a running daemon (`panio serial watch`).
    Transact {
        /// Target to act on (optional when the lab has exactly one).
        #[arg(long, short)]
        target: Option<String>,
        /// Interface name (optional when only one is configured).
        #[arg(long, short)]
        interface: Option<String>,
        /// Stop when this literal UTF-8 string appears in the reply.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        until: String,
        /// Deadline in ms for the whole call: queueing behind other
        /// transactions, sending and waiting (1..=3600000).
        #[arg(long, default_value_t = 30000, value_parser = clap::value_parser!(u64).range(1..=3600000))]
        timeout_ms: u64,
        /// Raw reply byte cap (1..=1048576).
        #[arg(long, default_value_t = 65536, value_parser = clap::value_parser!(u64).range(1..=1048576))]
        max_bytes: u64,
        /// Per-byte pacing in ms for slow polled consoles (0 = full rate).
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..=10000))]
        pace_ms: u32,
        /// Don't append a carriage return after the text.
        #[arg(long)]
        no_newline: bool,
        /// Text to send (put it after `--` if it starts with `-`).
        #[arg(value_name = "TEXT")]
        text: String,
    },
    /// List available serial devices on this machine.
    Devices,
    /// Read serial health as JSON without starting or changing the daemon.
    /// Process liveness, port connection and RX traffic are separate evidence;
    /// none proves that a target executed a command.
    Status {
        #[command(flatten)]
        target: TargetArg,
        #[arg(long, short)]
        interface: Option<String>,
    },
    /// Show a target's serial interfaces and the daemon status.
    Show {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Pulse the DTR line (J2 power-button header) on a serial interface.
    Dtr {
        #[command(flatten)]
        target: TargetArg,
        /// Pulse duration in ms (≤500 = soft power-button event, ≥3000 = hard off).
        #[arg(long, default_value_t = 200)]
        ms: u64,
        /// Interface name (default: the power channel's serial_interface, or the
        /// only one).
        #[arg(long, short)]
        interface: Option<String>,
    },
    /// Send a soft-reset signal via a brief J2 power-button press.
    Reset {
        #[command(flatten)]
        target: TargetArg,
        #[arg(long, default_value_t = 200)]
        ms: u64,
        #[arg(long, short)]
        interface: Option<String>,
    },
}

#[derive(Subcommand)]
enum NetbootCmd {
    /// Configure the target's netboot channel (one per target).
    Set {
        #[arg(long, short)]
        target: String,
        #[arg(long, short)]
        interface: Option<String>,
        #[arg(long)]
        host_ip: Option<String>,
        #[arg(long, short = 'r')]
        tftp_root: Option<String>,
        /// Boot program served to UEFI clients (filename under tftp_root, e.g.
        /// grubaa64.efi). Bare TFTP filename for PXE; wrapped in an http:// URL
        /// for HTTP Boot.
        #[arg(long)]
        boot_file: Option<String>,
        /// HTTP server port, also embedded in the HTTP Boot URL (default 80).
        #[arg(long)]
        http_port: Option<String>,
        /// Content-Type for HTTP responses (default application/octet-stream).
        #[arg(long)]
        content_type: Option<String>,
        /// Shell command `netif down-hard` runs before its host-side steps to
        /// guarantee a carrier drop, e.g. a managed-switch port disable:
        /// `switchport -d sw1 --mgmt-port 8 port 3 off`. Runs on the netboot
        /// channel's host like a power hook (`sh -c`, helper dir on PATH). An
        /// empty value clears it.
        #[arg(long)]
        link_down_cmd: Option<String>,
        /// Shell command run before `netif mode link|netboot|ffx` bring the
        /// link up, undoing --link-down-cmd, e.g. `switchport -d sw1
        /// --mgmt-port 8 port 3 on`. Runs on every such mode change, so it
        /// must be idempotent. An empty value clears it.
        #[arg(long)]
        link_up_cmd: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    /// Remove the target's netboot channel.
    Rm {
        #[arg(long, short)]
        target: String,
    },
    /// Start DHCP+TFTP netboot (the netbootd daemon) for a target.
    Start {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Stop netboot and restore the interface.
    Stop {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Show netboot daemon status.
    Status {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Show the netboot log (combined DHCP+TFTP).
    Logs {
        #[command(flatten)]
        target: TargetArg,
        /// Show only the most recent N lines.
        #[arg(long, short = 'n', default_value_t = 50)]
        tail: usize,
        /// Keep printing new lines as they arrive.
        #[arg(long, short)]
        follow: bool,
    },
    /// Print the target's TFTP root path (exit 3 if no root is configured).
    TftpRoot {
        #[command(flatten)]
        target: TargetArg,
    },
    /// List candidate USB-Ethernet interfaces on this machine.
    Devices,
}

#[derive(Subcommand)]
enum NetifCmd {
    /// Switch the link mode: netboot | link | ffx | off (idempotent).
    ///
    /// `link` brings just the host IP up (no DHCP/TFTP daemon, no ffx
    /// link-local) and `off` releases it — together they test the bare link
    /// up/down. `off` releases the IP only; it does not force the carrier down. It
    /// exits nonzero when it cannot confirm the host IPv4 and ffx link-local
    /// are gone.
    ///
    /// `link`, `netboot` and `ffx` first run the channel's `link_up_cmd` (set
    /// with `netboot set --link-up-cmd`) when one is configured, so a link
    /// dropped by `down-hard` comes back; `off` runs no hook.
    Mode {
        /// netboot | link | ffx | off.
        mode: String,
        #[command(flatten)]
        target: TargetArg,
    },
    /// Take the link down harder: release addresses, disable Wake-on-LAN, and
    /// admin-down the interface.
    ///
    /// `mode off` only releases the host IP and can leave the carrier up (a NIC
    /// with Wake-on-LAN keeps the PHY energized). Admin-down still leaves the
    /// PHY up on many USB adapters (all tested on macOS; RTL8153 on Linux), and
    /// the host's own carrier reads down either way, so confirm the drop from
    /// the target side. For a guaranteed drop, configure `netboot set
    /// --link-down-cmd` (e.g. a managed-switch port disable via `switchport`):
    /// down-hard then runs that hook first (so it can still reach a switch
    /// managed through this adapter), and a failing hook exits as
    /// `hook_failed` after the host-side steps were still attempted; those steps
    /// also run when `mode off` cannot confirm the addresses released, and the
    /// command then exits nonzero. Bring the link back with `mode link`/`netboot`/`ffx`, which admin-up the interface and run
    /// `--link-up-cmd` first.
    DownHard {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Show which mode the link is in, its carrier state, and its addresses.
    Status {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Create, remove, or list 802.1Q VLAN interfaces on a control host, so
    /// several targets can netboot through one adapter and a managed switch
    /// (one VLAN per target).
    ///
    /// Each VLAN interface is its own netboot link: point a target at it with
    /// `netboot set --interface <device> --host-ip <a /24 no other link uses>`.
    /// The switch port to each target must carry that VLAN untagged, and the
    /// adapter's port must trunk them all.
    Vlan {
        #[command(subcommand)]
        cmd: NetifVlanCmd,
    },
}

#[derive(Subcommand)]
enum NetifVlanCmd {
    /// Create a VLAN interface on a parent adapter (needs passwordless sudo).
    ///
    /// Idempotent: an existing VLAN with the same parent and tag is reused.
    /// Prints only the new device name on stdout, so a script can capture it.
    Add {
        /// Physical interface the VLAN rides on (for example `en7` or `eth0`).
        #[arg(long)]
        parent: String,
        /// 802.1Q VLAN tag, 1-4094.
        #[arg(long)]
        tag: u16,
        /// Run on this lab host instead of locally.
        #[arg(long, short = 'H')]
        host: Option<String>,
    },
    /// Remove a VLAN interface (needs passwordless sudo).
    ///
    /// Refuses a device that is not a VLAN, and one that still holds an IPv4
    /// address unless --force (run `netif mode off` on its target first).
    Rm {
        /// VLAN device name, as printed by `netif vlan list`.
        device: String,
        /// Remove the VLAN even if it still holds an IPv4 address.
        #[arg(long)]
        force: bool,
        /// Run on this lab host instead of locally.
        #[arg(long, short = 'H')]
        host: Option<String>,
    },
    /// List VLAN interfaces: device, parent, tag, and network service (macOS).
    List {
        /// Run on this lab host instead of locally.
        #[arg(long, short = 'H')]
        host: Option<String>,
    },
}

#[derive(Subcommand)]
enum PowerCmd {
    /// Configure the target's power channel (one per target), or one named power level.
    ///
    /// With --level NAME the hook flags set that level's hooks instead of the
    /// default ones; the level is created on first use and needs at least one
    /// hook. --serial-interface and --host belong to the whole channel, and
    /// so does --doctor, which covers the default hooks and every level's.
    Set {
        #[arg(long, short)]
        target: String,
        /// Set the hooks of this named power level (e.g. `hard`) rather than
        /// the default ones.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["serial_interface", "host", "meter_cmd"])]
        level: Option<String>,
        /// Shell command to power-cycle the target.
        #[arg(long)]
        cycle_cmd: Option<String>,
        /// Shell command to power the target on.
        #[arg(long)]
        on_cmd: Option<String>,
        /// Shell command to power the target off.
        #[arg(long)]
        off_cmd: Option<String>,
        /// Shell command to query power state (stdout must begin with 'on' or 'off').
        #[arg(long)]
        state_cmd: Option<String>,
        /// Shell command that prints the target's present power draw as one
        /// JSON line ({"power_w": 1.2}). Whole channel; not with --level.
        #[arg(long)]
        meter_cmd: Option<String>,
        /// Serial interface whose sense line reports power state when the
        /// default level has no state_cmd. Whole channel; not with --level.
        #[arg(long)]
        serial_interface: Option<String>,
        /// Control host the power channel (every level) runs on. Not with --level.
        #[arg(long)]
        host: Option<String>,
        #[command(flatten)]
        doctor: DoctorFlag,
    },
    /// Remove the target's power channel, or with --level only that power level.
    Rm {
        #[arg(long, short)]
        target: String,
        /// Remove only this named power level, keeping the rest of the channel.
        #[arg(long, value_name = "NAME")]
        level: Option<String>,
    },
    /// Power on the target via the configured on_cmd.
    On {
        #[command(flatten)]
        target: TargetArg,
        /// Use this named power level's on_cmd instead of the default one.
        #[arg(long, value_name = "NAME")]
        level: Option<String>,
    },
    /// Power off the target via the configured off_cmd.
    Off {
        #[command(flatten)]
        target: TargetArg,
        /// Use this named power level's off_cmd instead of the default one.
        #[arg(long, value_name = "NAME")]
        level: Option<String>,
    },
}

#[derive(Subcommand)]
enum ActionCmd {
    /// Show the durable record for an interrupted or active power-guarded action.
    GuardStatus {
        #[command(flatten)]
        target: TargetArg,
        /// Inspect an interrupted power command on this power or serial host.
        #[arg(long, value_name = "HOST")]
        power_host: Option<String>,
    },
    /// Fence an interrupted power-guarded action and release its power reservations.
    Recover {
        #[command(flatten)]
        target: TargetArg,
        /// Recover a power command on this power or serial host after verifying it has stopped.
        #[arg(long, value_name = "HOST")]
        power_host: Option<String>,
        /// Operation ID printed by action guard-status.
        #[arg(long)]
        id: String,
        /// Confirm that the hook, its children, and any pending hardware operation have stopped.
        #[arg(long)]
        confirm_stopped: bool,
    },
    #[command(hide = true)]
    GuardStep {
        #[arg(short, long)]
        target: String,
        request: action_guard::Step,
    },
    /// List the named actions of one target, or of every target.
    List {
        /// Target to list (default: every target).
        #[arg(long, short)]
        target: Option<String>,
        /// Print JSON: an array of {target, name, description, requires_power, host}.
        #[arg(long)]
        json: bool,
    },
    /// Run one named action, checking its required power state when configured.
    Run {
        /// Target (optional when the lab has exactly one).
        #[arg(long, short)]
        target: Option<String>,
        /// Action to run, as `action list` names it.
        name: String,
        /// Compatibility with older senders. Guarded actions reject this flag.
        #[arg(long, hide = true)]
        power_checked: bool,
        /// Require a local check under the lock and record the sending lab's host label.
        #[arg(long, hide = true, value_name = "HOST")]
        require_power_lock: Option<String>,
    },
    /// Create or update a named action. `--host` and `--doctor`/`--no-doctor`
    /// apply to all of the target's actions.
    Set {
        #[arg(long, short)]
        target: String,
        /// Action name (letters, digits, `.`, `_`, `-`).
        name: String,
        /// Shell command to run (required for a new action). Runs like a
        /// power hook: `sh -c`, with panio's helper dir first on PATH.
        #[arg(long)]
        cmd: Option<String>,
        /// One line saying what the action does, shown by `action list`.
        #[arg(long)]
        description: Option<String>,
        /// Refuse to run unless the target's power is on/off; `none` clears it.
        #[arg(long, value_parser = ["on", "off", "none"])]
        requires_power: Option<String>,
        /// Control host for all of this target's actions.
        #[arg(long)]
        host: Option<String>,
        // `--doctor`/`--no-doctor` apply to all of this target's actions,
        // like `--host`: each action program's doctor check runs once.
        #[command(flatten)]
        doctor: DoctorFlag,
    },
    /// Remove a named action (the channel goes with the last one).
    Rm {
        #[arg(long, short)]
        target: String,
        name: String,
    },
}

#[derive(Subcommand)]
enum HidCmd {
    /// Configure the target's hid channel (one per target).
    Set {
        #[arg(long, short)]
        target: String,
        /// Injection helper command; `hid send` arguments are appended to it
        /// (e.g. "hidrig -d /dev/cu.usbserial-XXXX").
        #[arg(long)]
        cmd: String,
        #[arg(long)]
        host: Option<String>,
        /// Fixed port for the hid daemon (`<cmd> serve --port N`); 0 clears
        /// it (OS-assigned). Takes effect when the daemon next starts.
        #[arg(long)]
        port: Option<u16>,
        #[command(flatten)]
        doctor: DoctorFlag,
    },
    /// Remove the target's hid channel.
    Rm {
        #[arg(long, short)]
        target: String,
    },
    /// Run the configured helper with the given arguments appended,
    /// e.g. `panio hid send -t pi5 type hello`.
    Send {
        #[arg(long, short)]
        target: Option<String>,
        /// Arguments appended to the configured cmd (the helper's CLI).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Start the injection daemon (the KVM path): the helper owns the UART and
    /// re-exposes it over a WebSocket. `panio console` starts it on demand;
    /// run this to warm it ahead of time. Idempotent.
    Serve {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Stop the running injection daemon and wait for it to exit.
    Stop {
        #[command(flatten)]
        target: TargetArg,
    },
}

#[derive(Subcommand)]
enum LeaseCmd {
    /// Reserve the target and print its token (alone on stdout).
    ///
    /// Fails with exit 23 when someone else holds it; --wait polls until it
    /// is free, --preempt takes it. Already holding it (PANIO_LEASE matches)
    /// renews it and prints the same token. Durations are 90s, 30m, 2h, at
    /// most 24h.
    Acquire {
        #[command(flatten)]
        target: TargetArg,
        /// Display name for the holder (default: USER@short-hostname of the
        /// machine you run this on).
        #[arg(long, value_name = "LABEL")]
        owner: Option<String>,
        /// Total lease length (default 2h).
        #[arg(long, value_name = "DUR")]
        duration: Option<String>,
        /// End the lease after this long with no command and no live
        /// registered process (default 30m).
        #[arg(long, value_name = "DUR")]
        idle: Option<String>,
        /// If the target is held, keep trying (every 2 s) for this long.
        #[arg(long, value_name = "DUR")]
        wait: Option<String>,
        /// Take the target from its current holder, who is told on its next
        /// command. The holder's leftovers are cleaned up first; if that
        /// fails the target is blocked (exit 24) and nothing is acquired.
        #[arg(long)]
        preempt: bool,
        /// Print {token, owner, expires_at, expires_in_secs} as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Extend your lease (needs PANIO_LEASE).
    ///
    /// A lease that has already expired is retired (cleaned up) and the
    /// command exits 23 saying so; exits 24 if that cleanup failed.
    Renew {
        #[command(flatten)]
        target: TargetArg,
        /// New length from now (default: the lease's original duration).
        #[arg(long, value_name = "DUR")]
        duration: Option<String>,
    },
    /// End your lease and clean the target up (needs PANIO_LEASE, or --preempt).
    ///
    /// If cleanup fails the lease still ends but the target is blocked (exit
    /// 24) until `lease cleanup` or `lease override-cleanup` clears it.
    ///
    /// Releasing a lease that is already over is not an error: with a token
    /// that names an ended lease it exits 0 and says how it ended (a new
    /// holder is left alone); on a target nobody holds, with no token, it
    /// exits 0 ("not leased").
    /// If the history cannot verify an ended token, release exits 23.
    Release {
        #[command(flatten)]
        target: TargetArg,
        /// End someone else's lease without its token.
        #[arg(long)]
        preempt: bool,
    },
    /// Show who holds a target and for how long; never prints the token.
    ///
    /// With no target in a lab that has several, lists them all; a host that
    /// cannot be reached is reported in its row. Not read-only: it cleans up
    /// a lease that has expired (once; a failure shows as state "blocked"
    /// with the cleanup id and exits 0). While a registered process is alive the
    /// lease cannot idle out, so the idle countdown is replaced by
    /// "kept alive by N process(es)" (`idle_left_secs` is null in JSON).
    /// On an unleased target with unreadable history, shows the history error
    /// and leaves `last_change` null in JSON.
    Status {
        #[command(flatten)]
        target: TargetArg,
        /// Print JSON ({target, state, held, owner, expires_in_secs,
        /// idle_left_secs, procs, idle_secs, last_change, error, cleanup}; an array
        /// when listing every target).
        #[arg(long)]
        json: bool,
    },
    /// Retry the cleanup that blocked a target, and clear the block if it works.
    ///
    /// After a lease ends, panio stops the holder's processes, daemons and
    /// netboot link. If any step fails the target is blocked (exit 24) for
    /// everyone until this succeeds or `override-cleanup` clears it. `--id` is
    /// the cleanup id `lease status` prints; a block with a different id
    /// (a newer one) is refused. Re-runs every step; if the target's serial,
    /// video, hid or netboot config changed since the lease ended, the block
    /// stays and an override is required. Leaves the target unleased; it never
    /// acquires. Exits 24 if cleanup still fails.
    Cleanup {
        #[command(flatten)]
        target: TargetArg,
        /// The cleanup id from `lease status`.
        #[arg(long, value_name = "ID")]
        id: String,
        /// Print JSON on success.
        #[arg(long)]
        json: bool,
    },
    /// Clear a cleanup block WITHOUT verifying cleanup (audited).
    ///
    /// For a target whose cleanup cannot succeed (the hardware is gone, the
    /// config changed). The reason and the outstanding failures go into the
    /// lease history before the block is cleared. Leaves the target unleased;
    /// `--preempt` never does this. With `--corrupt` (instead of `--id`) moves
    /// an unreadable lease record aside as lease.json.corrupt-<time>.
    OverrideCleanup {
        #[command(flatten)]
        target: TargetArg,
        /// The cleanup id from `lease status`.
        #[arg(
            long,
            value_name = "ID",
            conflicts_with = "corrupt",
            required_unless_present = "corrupt"
        )]
        id: Option<String>,
        /// The lease record is unreadable: move it aside.
        #[arg(long)]
        corrupt: bool,
        /// Why the block is being cleared (recorded in the history).
        #[arg(long, value_name = "TEXT")]
        reason: String,
        /// Print JSON on success.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum UsbCmd {
    /// Configure the target's usb channel (one per target).
    Set {
        #[arg(long, short)]
        target: String,
        /// Mux helper command. panio appends a fixed verb — `usb host`,
        /// `usb target`, or `usb state` (e.g. "ch9329 -d /dev/cu.usbmodemXXXX",
        /// or a `usbtoggle` command for a USB sharing switch; the command is
        /// run by a shell, so quote nested commands: see docs/usb.md).
        #[arg(long)]
        cmd: String,
        #[arg(long)]
        host: Option<String>,
        #[command(flatten)]
        doctor: DoctorFlag,
    },
    /// Remove the target's usb channel.
    Rm {
        #[arg(long, short)]
        target: String,
    },
    /// Route the shared device to the control host — where you can write an
    /// image to it, then hand it to the target with `attach-target`.
    AttachHost {
        #[arg(long, short)]
        target: Option<String>,
    },
    /// Route the shared device to the target, where it appears as ordinary
    /// physical media (visible to firmware, unlike streamed virtual media).
    AttachTarget {
        #[arg(long, short)]
        target: Option<String>,
    },
    /// Report which side the shared device is on. Always ask rather than
    /// assuming: the position does not survive the KVM losing power.
    State {
        #[arg(long, short)]
        target: Option<String>,
    },
}

#[derive(Subcommand)]
enum AdbCmd {
    /// Configure the target's adb channel (one per target).
    Set {
        #[arg(long, short)]
        target: String,
        /// `adb -s <serial>` device id (omit for the sole attached device).
        #[arg(long)]
        serial: Option<String>,
        /// Override the adb binary (default: adb on PATH).
        #[arg(long)]
        adb: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    /// Remove the target's adb channel.
    Rm {
        #[arg(long, short)]
        target: String,
    },
    /// Show the target's adb channel config and device state.
    Show {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Open an interactive `adb shell` on the channel's host.
    Shell {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Run a one-shot command on the device, e.g.
    /// `panio adb run -t pixel getprop ro.build.version.release`.
    Run {
        #[arg(long, short)]
        target: Option<String>,
        /// Command (and args) run via `adb shell`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Capture one PNG screenshot (`adb exec-out screencap`).
    Screencap {
        #[command(flatten)]
        target: TargetArg,
        /// Output path; "-" for stdout.
        #[arg(long, short, default_value = "-")]
        out: String,
    },
    /// Inject input events, e.g.
    /// `panio adb input -t pixel keyevent KEYCODE_HOME`.
    Input {
        #[arg(long, short)]
        target: Option<String>,
        /// Arguments to `adb shell input` (keyevent/text/tap/swipe …).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// List adb devices visible on a host (default: local).
    Devices {
        #[arg(long, short = 'H')]
        host: Option<String>,
    },
}

#[derive(Subcommand)]
enum VideoCmd {
    /// Configure the target's video channel (one per target).
    Set {
        #[arg(long, short)]
        target: String,
        /// Capture device: an hdmicap device name substring, index, or /dev path;
        /// or a network RFB source: `rfb+hid:` (the RFB feed of this target's
        /// own hid daemon, e.g. a network KVM; needs a hid channel on the same
        /// host, set first) or `rfb://HOST:PORT` (plain RFB over TCP, no
        /// authentication).
        #[arg(long, short)]
        device: String,
        /// OCR engine selection: "gui" picks the GUI-tuned engine (only
        /// meaningful on Linux; see docs/video.md "OCR"), "text" is the
        /// platform default. Leave unset for the default on every platform.
        #[arg(long, value_parser = model::VALID_OCR_MODES)]
        ocr_mode: Option<String>,
        /// Frame-change sensitivity, 0-255: how far any single pixel's luma
        /// must move from the last accepted frame before the frame hash
        /// changes (`video shot --changed-since`). Smaller moves
        /// are capture noise. Default 16 when unset; 0 = exact (any differing
        /// pixel counts). A lossy H.264 source (network KVM) was measured at
        /// noise of at most 8 levels on an unchanged screen. Takes effect when
        /// the daemon next starts (`video watch --restart`).
        #[arg(long, value_parser = clap::value_parser!(u8))]
        change_threshold: Option<u8>,
        #[arg(long)]
        host: Option<String>,
        /// Fixed port for the hdmicap daemon, so a standing `ssh -L` reaches
        /// the dashboard across restarts; 0 clears it (OS-assigned). Takes
        /// effect when the daemon next starts (`video watch --restart`).
        #[arg(long)]
        port: Option<u16>,
    },
    /// Remove the target's video channel.
    Rm {
        #[arg(long, short)]
        target: String,
    },
    /// Start the hdmicap warm-stream daemon for the target's capture device.
    Watch {
        #[command(flatten)]
        target: TargetArg,
        #[arg(long, default_value_t = video::DEFAULT_PORT)]
        port: u16,
        /// Force-restart a running (possibly stalled) daemon.
        #[arg(long)]
        restart: bool,
    },
    /// Stop the running hdmicap daemon.
    Stop {
        #[command(flatten)]
        target: TargetArg,
    },
    /// Fetch one PNG screenshot from the running daemon.
    Shot {
        #[command(flatten)]
        target: TargetArg,
        /// Wait until the signal is stable before capturing.
        #[arg(long)]
        stable: bool,
        /// Wait for the frame to differ from this hex hash. On timeout, still
        /// return the current PNG with exit 0 and `(timeout)` on stderr.
        #[arg(long)]
        changed_since: Option<String>,
        /// Wait timeout in ms (0–60000; larger values are rejected).
        #[arg(long, default_value_t = 2000, value_parser = clap::value_parser!(u64).range(0..=video::MAX_WAIT_MS))]
        timeout: u64,
        /// Output path; "-" for stdout.
        #[arg(long, short, default_value = "-")]
        out: String,
    },
    /// OCR the current frame via the running daemon, printing the text.
    Read {
        #[command(flatten)]
        target: TargetArg,
        /// Wait until the signal is stable before reading.
        #[arg(long)]
        stable: bool,
        /// Timeout in ms for the stable wait (0–60000; larger values are rejected).
        #[arg(long, default_value_t = 2000, value_parser = clap::value_parser!(u64).range(0..=video::MAX_WAIT_MS))]
        timeout: u64,
        /// Emit the full OCR envelope (per-line text, confidence, bbox, and
        /// which engine produced it) instead of just the text. See docs/dev/ocr.md.
        #[arg(long)]
        json: bool,
    },
    /// Print the live-preview URL of the target's running daemon.
    ///
    /// The URL carries the daemon's token (a browser can present it no other
    /// way), so the output is a credential: paste it into a browser, not into
    /// a log. `--open` instead opens the browser on a single-use ticket
    /// link and prints that, which grants nothing once used.
    Preview {
        #[command(flatten)]
        target: TargetArg,
        /// Open the URL in the default browser instead of printing it.
        #[arg(long)]
        open: bool,
    },
    /// List available capture devices.
    Devices,
    /// Show the target's video channel and daemon status.
    Show {
        #[command(flatten)]
        target: TargetArg,
    },
}

fn main() {
    error::exit_quietly_on_closed_stdout();
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => std::process::exit(error::report_parse_error(&e, &args)),
    };
    // Single-threaded here, before any child is spawned: record the request
    // and drop the variable, so no hook or helper inherits it (one JSON
    // object per failure). Dispatch passes `--json-errors` to a remote.
    error::take_json_request(cli.json_errors);
    // Also single-threaded: `--plugin-path` becomes PANIO_PLUGIN_PATH, so
    // the helper and skill search here, and every hook, helper and daemon
    // this process starts, see the same roots (#303). An argument rather than
    // a forwarded variable for the same reason as `--json-errors`: it crosses
    // interactive dispatch and a non-POSIX control host too.
    if let Some(p) = &cli.plugin_path {
        // Safe: no other thread exists yet.
        unsafe { std::env::set_var(daemons::PLUGIN_PATH_ENV, p) };
    }
    if let Some(f) = &cli.lease_file {
        if let Err(e) = lease::take_lease_file(f) {
            std::process::exit(error::report(&e));
        }
    }
    if let Err(e) = run(cli) {
        // `report` prints the full `.context()` chain (`{e:#}`), not just the
        // outermost message — a bare `{e}` drops every cause a command added
        // on the way up (Review low #7) — then exits with the kind's code.
        std::process::exit(error::report(&e));
    }
}

/// Which target a command acts on, for the lease check.
enum LeaseScope<'a> {
    /// No target: nothing to check.
    None,
    /// The target the user named.
    Named(&'a str),
    /// The target the user did not name: the lab's only one.
    Sole,
}

impl<'a> LeaseScope<'a> {
    fn from_arg(t: &'a TargetArg) -> Self {
        t.name().map_or(LeaseScope::Sole, LeaseScope::Named)
    }

    fn from_opt(t: &'a Option<String>) -> Self {
        t.as_deref().map_or(LeaseScope::Sole, LeaseScope::Named)
    }
}

/// How a command touches its target, and which target, for the lease check
/// (`notes/target-leases.md`, "Which commands are mutating"). Exhaustive
/// with no `_` arm: a new subcommand does not compile until it is classified.
fn lease_scope(cmd: &Command) -> (lease::Access, LeaseScope<'_>) {
    use lease::Access::{Mutating, Read, Unchecked};
    let a = LeaseScope::from_arg;
    let o = LeaseScope::from_opt;
    let none = || (Unchecked, LeaseScope::None);
    match cmd {
        Command::Init { .. }
        | Command::Config { .. }
        | Command::Host { .. }
        | Command::Target { .. }
        | Command::Lease { .. }
        | Command::Discover { .. }
        | Command::Configure { .. }
        | Command::Setup { .. }
        | Command::Mcp
        | Command::Helper { .. }
        | Command::Skill { .. }
        | Command::Daemons { .. } => none(),
        Command::Serial { cmd } => match cmd {
            SerialCmd::Add { .. }
            | SerialCmd::Set { .. }
            | SerialCmd::Rm { .. }
            | SerialCmd::Fault { .. }
            | SerialCmd::Devices => none(),
            SerialCmd::Connect { target, .. }
            | SerialCmd::Watch { target, .. }
            | SerialCmd::Stop { target }
            | SerialCmd::Dtr { target, .. }
            | SerialCmd::Reset { target, .. } => (Mutating, a(target)),
            SerialCmd::Send {
                first,
                second,
                target,
                ..
            } => {
                let named = if second.is_some() {
                    Some(first.as_str())
                } else {
                    target.as_deref()
                };
                (Mutating, named.map_or(LeaseScope::Sole, LeaseScope::Named))
            }
            SerialCmd::Transact { target, .. } => (Mutating, o(target)),
            SerialCmd::Log { target, .. }
            | SerialCmd::Evidence { target, .. }
            | SerialCmd::Wait { target, .. }
            | SerialCmd::Status { target, .. }
            | SerialCmd::Show { target } => (Read, a(target)),
        },
        Command::Netboot { cmd } => match cmd {
            NetbootCmd::Set { .. } | NetbootCmd::Rm { .. } | NetbootCmd::Devices => none(),
            NetbootCmd::Start { target } | NetbootCmd::Stop { target } => (Mutating, a(target)),
            NetbootCmd::Status { target }
            | NetbootCmd::Logs { target, .. }
            | NetbootCmd::TftpRoot { target } => (Read, a(target)),
        },
        Command::Netif { cmd } => match cmd {
            NetifCmd::Vlan { .. } => none(),
            NetifCmd::Mode { target, .. } | NetifCmd::DownHard { target } => (Mutating, a(target)),
            NetifCmd::Status { target } => (Read, a(target)),
        },
        Command::Power { cmd } => match cmd {
            PowerCmd::Set { .. } | PowerCmd::Rm { .. } => none(),
            PowerCmd::On { target, .. } | PowerCmd::Off { target, .. } => (Mutating, a(target)),
        },
        Command::Video { cmd } => match cmd {
            VideoCmd::Set { .. } | VideoCmd::Rm { .. } | VideoCmd::Devices => none(),
            VideoCmd::Watch { target, .. }
            | VideoCmd::Stop { target }
            | VideoCmd::Preview { target, .. } => (Mutating, a(target)),
            VideoCmd::Shot { target, .. }
            | VideoCmd::Read { target, .. }
            | VideoCmd::Show { target } => (Read, a(target)),
        },
        Command::Hid { cmd } => match cmd {
            HidCmd::Set { .. } | HidCmd::Rm { .. } => none(),
            HidCmd::Send { target, .. } => (Mutating, o(target)),
            HidCmd::Serve { target } | HidCmd::Stop { target } => (Mutating, a(target)),
        },
        Command::Usb { cmd } => match cmd {
            UsbCmd::Set { .. } | UsbCmd::Rm { .. } => none(),
            UsbCmd::AttachHost { target } | UsbCmd::AttachTarget { target } => {
                (Mutating, o(target))
            }
            UsbCmd::State { target } => (Read, o(target)),
        },
        Command::Action { cmd } => match cmd {
            ActionCmd::GuardStatus { target, .. } => (Read, a(target)),
            ActionCmd::Recover { target, .. } => (Mutating, a(target)),
            ActionCmd::GuardStep { target, request } => (
                if matches!(
                    request,
                    action_guard::Step::Inspect | action_guard::Step::InspectMutation
                ) {
                    Read
                } else {
                    Mutating
                },
                LeaseScope::Named(target),
            ),
            ActionCmd::Set { .. } | ActionCmd::Rm { .. } => none(),
            ActionCmd::Run { target, .. } => (Mutating, o(target)),
            ActionCmd::List { target, .. } => (Read, o(target)),
        },
        Command::Adb { cmd } => match cmd {
            AdbCmd::Set { .. } | AdbCmd::Rm { .. } | AdbCmd::Devices { .. } => none(),
            AdbCmd::Shell { target } => (Mutating, a(target)),
            AdbCmd::Run { target, .. } | AdbCmd::Input { target, .. } => (Mutating, o(target)),
            AdbCmd::Show { target } | AdbCmd::Screencap { target, .. } => (Read, a(target)),
        },
        Command::Console { target, .. } | Command::PowerCycle { target, .. } => {
            (Mutating, a(target))
        }
        Command::PowerState { target, .. } | Command::PowerMeter { target, .. } => {
            (Read, a(target))
        }
        Command::Doctor { target, .. } => (
            Read,
            target
                .as_deref()
                .map_or(LeaseScope::None, LeaseScope::Named),
        ),
    }
}

/// Run the lease check for the command about to execute, when this host is
/// the one that executes it: the target's default host is local. On a
/// control host the shipped lab slice has every `host` stripped, so the
/// re-exec'd panio lands here and checks; on the dev machine a target whose
/// default host is remote is checked over there instead. One call covers
/// every handler, including the ones that bypass `maybe_dispatch`
/// (`console`, `action run`, the `serial`/`adb` runtimes).
///
/// A lab that will not load or a target that does not resolve is left for
/// the handler to report with its own error.
fn lease_check(
    lab_flag: Option<&str>,
    access: lease::Access,
    scope: LeaseScope<'_>,
    register: bool,
) -> Result<()> {
    if access == lease::Access::Unchecked {
        return Ok(());
    }
    let Ok(lab) = load_for_read(lab_flag) else {
        return Ok(());
    };
    let name = match scope {
        LeaseScope::None => return Ok(()),
        LeaseScope::Named(n) => n.to_string(),
        LeaseScope::Sole => match resolve_single_target(&lab, None) {
            Ok(n) => n,
            Err(_) => return Ok(()),
        },
    };
    let Some(rt) = lab.resolved_target(&name) else {
        return Ok(());
    };
    if !lab.host(&rt.default_host).is_local(&rt.default_host) {
        return Ok(());
    }
    lease::enforce_with(&lab, &name, access, register)
}

fn run(cli: Cli) -> Result<()> {
    let lab_flag = cli.lab.as_deref();
    let (access, scope) = lease_scope(&cli.command);
    // The console keeps its lease alive itself and leaves on its own when the
    // lease ends, so it is not registered as a process for cleanup to kill.
    let register = !matches!(cli.command, Command::Console { .. });
    lease_check(lab_flag, access, scope, register)?;
    match cli.command {
        Command::Init { path } => cmd_init(lab_flag, path.as_deref()),
        Command::Config { cmd } => match cmd {
            ConfigCmd::Show => config_show(lab_flag),
            ConfigCmd::Path => config_path(lab_flag),
            ConfigCmd::Edit => config_edit(lab_flag),
            ConfigCmd::Sync {
                git,
                path,
                git_ref,
                url,
                token_file,
                token_command,
                force,
                detach,
            } => {
                let source = match (git.zip(path), url) {
                    (Some((git, path)), _) => Some(labsync::Source::Git { git, path, git_ref }),
                    (None, Some(url)) => Some(labsync::Source::Https {
                        url,
                        token_file,
                        token_command,
                    }),
                    (None, None) => None,
                };
                config_sync(lab_flag, source, force, detach)
            }
        },
        Command::Host { cmd } => host_cmd(lab_flag, cmd),
        Command::Target { cmd } => target_cmd(lab_flag, cmd),
        Command::Serial { cmd } => serial_cmd(lab_flag, cmd),
        Command::Netboot { cmd } => netboot_cmd(lab_flag, cmd),
        Command::Netif { cmd } => netif_cmd(lab_flag, cmd),
        Command::Power { cmd } => power_cmd(lab_flag, cmd),
        Command::Video { cmd } => video_cmd(lab_flag, cmd),
        Command::Hid { cmd } => hid_cmd(lab_flag, cmd),
        Command::Usb { cmd } => usb_cmd(lab_flag, cmd),
        Command::Lease { cmd } => lease_command(lab_flag, cmd),
        Command::Action { cmd } => action_cmd(lab_flag, cmd),
        Command::Adb { cmd } => adb_cmd(lab_flag, cmd),
        Command::Console {
            target,
            interface,
            open,
            print_url: _,
        } => cmd_console(
            lab_flag,
            target.name(),
            interface.as_deref(),
            ConsoleView { open },
        ),
        Command::PowerCycle { target, level } => {
            cmd_power_cycle(lab_flag, target.name(), level.as_deref())
        }
        Command::PowerState { target, level } => {
            cmd_power_state(lab_flag, target.name(), level.as_deref())
        }
        Command::PowerMeter { target, json } => cmd_power_meter(lab_flag, target.name(), json),
        Command::Doctor { target, host } => {
            cmd_doctor(lab_flag, target.as_deref(), host.as_deref())
        }
        Command::Discover { json } => cmd_discover(json),
        Command::Configure { target, host } => cmd_configure(lab_flag, &target, &host),
        Command::Setup { host, rust_only } => cmd_setup(lab_flag, host.as_deref(), rust_only),
        Command::Mcp => mcp::serve(lab_flag),
        Command::Helper {
            host,
            target,
            channel,
            interface,
            command,
        } => cmd_helper_at(
            lab_flag,
            HelperPlace {
                host: host.as_deref(),
                target: target.as_deref(),
                channel: channel.as_deref(),
                interface: interface.as_deref(),
            },
            command.first().map(String::as_str),
            command.get(1..).unwrap_or_default(),
        ),
        Command::Skill { name, path } => skills::run(name.as_deref(), path),
        Command::Daemons { cmd } => match cmd.unwrap_or(DaemonsCmd::List) {
            DaemonsCmd::List => cmd_daemons_list(),
            DaemonsCmd::Stop { names, all, force } => {
                cmd_daemons_stop(lab_flag, &names, all, force)
            }
            DaemonsCmd::Restart { names, all, stale } => {
                cmd_daemons_restart(lab_flag, &names, all, stale)
            }
        },
    }
}

// ── daemon inventory ────────────────────────────────────────────────────────

/// Running netboot engines, found via their per-target state files.
use state::running_netboots;

/// A daemon named on the `daemons stop` / `daemons restart` command line, in
/// either form `panio daemons` prints: bare `serialcap` (every instance of
/// that daemon) or `serialcap[pi5]` (one target's instance). netbootd's
/// instances are its targets, so `netbootd[pi5]` reads the same way.
struct DaemonSpec {
    name: String,
    instance: Option<String>,
}

impl DaemonSpec {
    fn parse(arg: &str) -> Self {
        match arg.strip_suffix(']').and_then(|s| s.split_once('[')) {
            Some((name, instance)) => DaemonSpec {
                name: name.to_string(),
                instance: Some(instance.to_string()),
            },
            None => DaemonSpec {
                name: arg.to_string(),
                instance: None,
            },
        }
    }

    /// Does this spec select the daemon `name` running as `instance`?
    fn matches(&self, name: &str, instance: Option<&str>) -> bool {
        self.name == name
            && match self.instance.as_deref() {
                Some(want) => Some(want) == instance,
                None => true,
            }
    }
}

impl std::fmt::Display for DaemonSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.instance {
            Some(inst) => write!(f, "{}[{inst}]", self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// `serialcap[pi5]` / `zigplug` — the name `panio daemons` prints for a
/// discovered daemon, and the form [`DaemonSpec`] accepts back.
fn daemon_label(d: &daemons::DaemonInfo) -> String {
    match &d.instance {
        Some(inst) => format!("{}[{inst}]", d.name),
        None => d.name.clone(),
    }
}

/// Escape ASCII/C1 control characters (`\x00`–`\x1F`, `\x7F`–`\x9F`) as
/// `\xHH`; everything else — including non-ASCII UTF-8 — passes through
/// unchanged. For text that is *not* panio's own: another process's raw
/// argv (`panio daemons`' stray-helper listing), which may contain
/// terminal escape sequences (cursor moves, screen clears, OSC payloads) a
/// hostile or merely weird process chose to put there. Printing it verbatim
/// would let that process draw into this terminal (Review low #12).
fn escape_control_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.push_str(&format!("\\x{:02x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Command-line needles that identify a discovery daemon's process: the
/// daemon's own binary name, except the `hid` channel, which any conforming
/// injector may serve (the mapping `cmd_helper` applies, in reverse).
fn daemon_process_needles(name: &str) -> Vec<String> {
    match name {
        HID_DAEMON => vec![
            "hidrig".to_string(),
            "ch9329".to_string(),
            "jetkvm".to_string(),
        ],
        n => vec![n.to_string()],
    }
}

/// True if `pid` is alive and its command line names one of `needles` —
/// `state::is_named_child_alive` over several candidate names. A discovery
/// file's pid is checked this way right before it is signalled, so a pid the
/// kernel has since recycled for something else is skipped, not killed.
fn pid_runs_one_of(pid: i32, needles: &[String]) -> bool {
    if !state::is_pid_alive(pid) {
        return false;
    }
    let cmdline = state::pid_cmdline(pid);
    needles.iter().any(|n| cmdline.contains(n.as_str()))
}

/// Send `signal` to `pid`, printing the `TERM`/`KILL` line only once it has
/// actually been delivered; a refusal (EPERM for a process that is not ours)
/// is reported instead. Returns whether it landed.
fn signal_or_report(label: &str, pid: i32, signal: platform::Signal) -> bool {
    match platform::try_signal_pid(pid, signal) {
        Ok(()) => {
            let verb = match signal {
                platform::Signal::Term => "TERM",
                platform::Signal::Kill => "KILL",
            };
            println!("{verb} {label} (pid {pid})");
            true
        }
        Err(e) => {
            let why = if e.kind() == std::io::ErrorKind::PermissionDenied {
                "permission denied".to_string()
            } else {
                e.to_string()
            };
            eprintln!("could not signal {label} (pid {pid}): {why}");
            false
        }
    }
}

/// One unified view of every panio background process on this host: the
/// discovery-file daemons, netbootd (state files), and stray helper
/// processes running out of the libexec dir.
fn cmd_daemons_list() -> Result<()> {
    let discovered = daemons::list_discovered();
    let netboots = running_netboots();
    let mut known: Vec<i32> = discovered.iter().map(|d| d.pid).collect();
    known.extend(netboots.iter().map(|(_, st)| st.dhcp_pid));
    // A stray running a `daemon` subcommand is not a wedged one-shot: it is a
    // daemon whose discovery file went missing under it (#187). It still holds
    // its device, so it is reported as what it is, with the verb that reclaims
    // it — not buried in the stray list with a shrug.
    let mut untracked: Vec<daemons::Untracked> = Vec::new();
    let mut strays: Vec<(i32, String)> = Vec::new();
    for (pid, args) in daemons::list_stray_helpers(&known) {
        match daemons::untracked_of(pid, &args) {
            Some(u) => untracked.push(u),
            None => strays.push((pid, args)),
        }
    }

    if discovered.is_empty() && netboots.is_empty() && strays.is_empty() && untracked.is_empty() {
        println!("No panio daemons running.");
        return Ok(());
    }
    let mut any_stale = false;
    for d in &discovered {
        let port = d.port.map_or("-".to_string(), |p| p.to_string());
        let name = daemon_label(d);
        any_stale |= d.binary_status.is_stale() == Some(true);
        let stale = d.binary_status.note();
        println!("{name}\tpid {}\tport {}\t{}{stale}", d.pid, port, d.detail);
    }
    if any_stale {
        println!("\nStale daemons run an older binary than what's installed now.");
        println!("Restart them from the current binary with `panio daemons restart --stale`.");
    }
    for (target, st) in &netboots {
        println!(
            "netbootd\tpid {}\tport -\ttarget {target} ({})",
            st.dhcp_pid, st.interface
        );
    }
    if !untracked.is_empty() {
        println!("\nUntracked daemons (running, but no discovery file names them):");
        for u in &untracked {
            println!(
                "  {}\tpid {}\tport ?\t{}",
                u.name,
                u.pid,
                u.devices_display()
            );
        }
        println!(
            "These still hold their devices. `panio video watch` / `panio serial watch` \n\
             reclaim a capture one; `panio daemons stop --all` reaps the rest."
        );
    }
    if !strays.is_empty() {
        println!("\nStray helper processes (not daemons — wedged one-shots?):");
        for (pid, args) in &strays {
            // `args` is another process's raw command line — not panio's
            // own text — so it may carry ANSI/terminal escape sequences a
            // hostile or merely weird process chose to put in argv. Escaping
            // control characters keeps `panio daemons` from replaying them
            // into this terminal (Review low #12).
            println!("  pid {pid}\t{}", escape_control_chars(args));
        }
        println!("Stop everything with `panio daemons stop --all [--force]`.");
    }
    Ok(())
}

/// The per-target daemons a target lease covers: the capture daemons, hid, and
/// a target's netboot session (netbootd's instance is its target). Host
/// singletons (zigplug, cambrionix) serve every target and are never checked.
const LEASED_DAEMONS: [&str; 4] = ["serialcap", "hdmicap", "hid", "netbootd"];

/// A daemon left alone because its target is leased to someone else.
struct LeaseSkip {
    daemon: String,
    target: String,
    block: lease::Block,
}

impl LeaseSkip {
    fn label(&self) -> String {
        format!("{}/{}", self.daemon, self.target)
    }

    /// The stderr line `--all` prints for a daemon it skipped.
    fn line(&self) -> String {
        if self.block.cleanup_blocked {
            return format!(
                "skipped {}: target is cleanup-blocked ({})",
                self.label(),
                self.block.message
            );
        }
        format!(
            "skipped {}: leased to {} until {}",
            self.label(),
            self.block.owner,
            self.block.until
        )
    }
}

/// The refusal for a daemon the caller named explicitly: exit 23, or 24 when
/// the target is blocked on a failed cleanup.
fn leased_refusal(skip: &LeaseSkip) -> anyhow::Error {
    if skip.block.cleanup_blocked {
        return error::cleanup_blocked(&skip.target, skip.block.message.clone()).into();
    }
    error::target_leased(&skip.target, skip.block.message.clone()).into()
}

/// Split `items` into those the caller may stop and those whose target is
/// leased to someone else. `id_of` gives an item's daemon name and instance
/// (its target); `blocked` answers for one target.
fn partition_leased<T>(
    items: Vec<T>,
    id_of: impl Fn(&T) -> (String, Option<String>),
    blocked: impl Fn(&str) -> Option<lease::Block>,
) -> (Vec<T>, Vec<LeaseSkip>) {
    let mut allowed = Vec::new();
    let mut skipped = Vec::new();
    for item in items {
        let (daemon, instance) = id_of(&item);
        let block = match instance {
            Some(target) if LEASED_DAEMONS.contains(&daemon.as_str()) => {
                blocked(&target).map(|block| (target, block))
            }
            _ => None,
        };
        match block {
            Some((target, block)) => skipped.push(LeaseSkip {
                daemon,
                target,
                block,
            }),
            None => allowed.push(item),
        }
    }
    (allowed, skipped)
}

/// Apply the lease check to a daemon selection: with `skip_leased` (`--all`,
/// `--stale`) leased daemons are dropped with one stderr line each; otherwise
/// the first one is a refusal and nothing is stopped.
fn apply_lease_check<T>(
    items: Vec<T>,
    id_of: impl Fn(&T) -> (String, Option<String>),
    skip_leased: bool,
) -> Result<Vec<T>> {
    let (allowed, skipped) = partition_leased(items, id_of, lease::foreign_holder);
    if skip_leased {
        for s in &skipped {
            eprintln!("{}", s.line());
        }
    } else if let Some(first) = skipped.first() {
        return Err(leased_refusal(first));
    }
    Ok(allowed)
}

/// The netbootd pids of sessions the lease check left running (their target is
/// not in `kept`), so the stray sweep does not TERM them right after saying
/// they were skipped.
fn skipped_netboot_pids(netboots: &[(String, state::NetbootState)], kept: &[String]) -> Vec<i32> {
    netboots
        .iter()
        .filter(|(target, _)| !kept.contains(target))
        .flat_map(|(_, st)| [st.dhcp_pid, st.tftp_pid])
        .filter(|pid| *pid > 0)
        .collect()
}

/// The target whose channel devices the untracked daemon `u` holds, if the
/// lab names one. A serialcap orphan is matched on a serial channel's device,
/// an hdmicap orphan on the video channel's.
fn orphan_target(lab: &Lab, u: &daemons::Untracked) -> Option<String> {
    lab.targets.iter().find_map(|(name, t)| {
        let devices: Vec<&str> = if u.name == serial::DAEMON {
            t.serial.iter().map(|ch| ch.device.as_str()).collect()
        } else if u.name == video::DAEMON {
            t.video
                .as_ref()
                .and_then(|v| v.device.as_deref())
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        let holds = u
            .devices
            .iter()
            .any(|held| devices.iter().any(|want| daemons::same_device(held, want)));
        holds.then(|| name.clone())
    })
}

/// Drop the untracked capture daemons (orphans) of a target leased to someone
/// else from a `daemons stop --all` stray sweep, one stderr line each, like the
/// tracked daemons. Without a readable lab an orphan cannot be tied to a
/// target, so the sweep warns and treats it as before.
fn skip_leased_orphans(lab_flag: Option<&str>, strays: Vec<(i32, String)>) -> Vec<(i32, String)> {
    let lab = load_for_read(lab_flag).ok();
    let (kept, skipped) = partition_orphans(strays, lab.as_ref(), lease::foreign_holder);
    for s in &skipped {
        eprintln!("{}", s.line());
    }
    kept
}

/// [`skip_leased_orphans`] with the lease lookup passed in.
fn partition_orphans(
    strays: Vec<(i32, String)>,
    lab: Option<&Lab>,
    blocked: impl Fn(&str) -> Option<lease::Block>,
) -> (Vec<(i32, String)>, Vec<LeaseSkip>) {
    let Some(lab) = lab else {
        for (pid, args) in &strays {
            if let Some(u) = daemons::untracked_of(*pid, args) {
                if LEASED_DAEMONS.contains(&u.name.as_str()) {
                    eprintln!(
                        "warning: no readable lab, so {} (pid {pid}) cannot be tied to a \
                         target; stopping it without a lease check",
                        u.name
                    );
                }
            }
        }
        return (strays, Vec::new());
    };
    partition_leased(
        strays,
        |(pid, args)| match daemons::untracked_of(*pid, args) {
            Some(u) => {
                let target = orphan_target(lab, &u);
                (u.name, target)
            }
            None => (String::new(), None),
        },
        blocked,
    )
}

/// Stop daemons by name or wholesale: netbootd via its proper teardown
/// (interface cleanup), everything else via SIGTERM, with an optional
/// SIGKILL escalation after a grace period. A pid from a discovery file is
/// signalled only while its command line still names the daemon (a recycled
/// pid is skipped with a message), and a signal the OS refuses is reported
/// and fails the command instead of being printed as if it had landed.
fn cmd_daemons_stop(
    lab_flag: Option<&str>,
    names: &[String],
    all: bool,
    force: bool,
) -> Result<()> {
    if !all && names.is_empty() {
        bail!("name one or more daemons (see `panio daemons`), or pass --all");
    }
    let specs: Vec<DaemonSpec> = names.iter().map(|n| DaemonSpec::parse(n)).collect();
    let wanted =
        |name: &str, instance: Option<&str>| all || specs.iter().any(|s| s.matches(name, instance));

    // Every lease check runs before anything is stopped, so a refusal leaves
    // the host exactly as it was. The netboot sessions are checked per target
    // like the capture daemons.
    let netboots = running_netboots();
    let netboot_targets: Vec<String> = netboots
        .iter()
        .filter(|(target, _)| wanted("netbootd", Some(target)))
        .map(|(target, _)| target.clone())
        .collect();
    let netboot_targets = apply_lease_check(
        netboot_targets,
        |t| ("netbootd".to_string(), Some(t.clone())),
        all,
    )?;

    let discovered = daemons::list_discovered();
    let (selected, rest): (Vec<_>, Vec<_>) = discovered
        .into_iter()
        .partition(|d| wanted(&d.name, d.instance.as_deref()));
    let leased_pids: Vec<i32> = selected.iter().map(|d| d.pid).collect();
    let selected = apply_lease_check(selected, |d| (d.name.clone(), d.instance.clone()), all)?;
    let allowed_pids: Vec<i32> = selected.iter().map(|d| d.pid).collect();
    let skipped_pids: Vec<i32> = leased_pids
        .into_iter()
        .filter(|p| !allowed_pids.contains(p))
        .collect();
    let discovered: Vec<_> = selected.into_iter().chain(rest).collect();
    for spec in &specs {
        let running = if spec.name == "netbootd" {
            netboots
                .iter()
                .any(|(t, _)| spec.matches("netbootd", Some(t)))
        } else {
            discovered
                .iter()
                .any(|d| spec.matches(&d.name, d.instance.as_deref()))
        };
        if !running {
            eprintln!("warning: no running daemon named '{spec}'");
        }
    }

    // netbootd first: its stop also restores the interface. Every lease check
    // above has passed by now.
    for target in &netboot_targets {
        netboot::stop(target)?;
        println!("netbootd stopped (target {target}).");
    }

    // (label, pid, command-line needles that prove the pid is still it)
    let mut victims: Vec<(String, i32, Vec<String>)> = discovered
        .iter()
        .filter(|d| wanted(&d.name, d.instance.as_deref()))
        .map(|d| (daemon_label(d), d.pid, daemon_process_needles(&d.name)))
        .collect();
    let mut known: Vec<i32> = victims.iter().map(|(_, pid, _)| *pid).collect();
    known.extend(skipped_pids);
    known.extend(skipped_netboot_pids(&netboots, &netboot_targets));
    if all {
        let strays = daemons::list_stray_helpers(&known);
        let strays = skip_leased_orphans(lab_flag, strays);
        for (pid, args) in strays {
            let short = args
                .split_whitespace()
                .take(4)
                .collect::<Vec<_>>()
                .join(" ");
            // A stray was just seen running out of a helper dir; that program
            // is what must still be on the pid when it is signalled.
            let program = args
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            victims.push((format!("stray: {short}"), pid, vec![program]));
        }
    }
    if victims.is_empty() {
        println!("Nothing to stop.");
        return Ok(());
    }

    let mut failed = false;
    let mut pending: Vec<(String, i32, Vec<String>)> = Vec::new();
    for (label, pid, needles) in victims {
        if !pid_runs_one_of(pid, &needles) {
            eprintln!(
                "skipping {label} (pid {pid}): no longer running {}",
                needles.join("/")
            );
            continue;
        }
        if signal_or_report(&label, pid, platform::Signal::Term) {
            pending.push((label, pid, needles));
        } else {
            failed = true;
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        pending.retain(|(_, pid, _)| state::is_pid_alive(*pid));
        if pending.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    // Name-verified again: the grace period is long enough for a pid to be
    // recycled, and a KILL must never reach the newcomer.
    pending.retain(|(_, pid, needles)| pid_runs_one_of(*pid, needles));
    for (label, pid, _) in &pending {
        if force {
            if !signal_or_report(label, *pid, platform::Signal::Kill) {
                failed = true;
            }
        } else {
            eprintln!("still alive: {label} (pid {pid}) — re-run with --force to SIGKILL");
        }
    }
    if failed || (!force && !pending.is_empty()) {
        // Not a "negative answer" (exit 1 under the error contract): some
        // daemon the caller asked to stop is still running.
        return Err(error::PanioError::new(
            error::Kind::Internal,
            "not every daemon was stopped (see above)",
        )
        .into());
    }
    Ok(())
}

/// Restart the per-target capture daemons (serialcap, hdmicap) from their
/// current on-disk binary. This is the safe heal after an upgrade or rebuild
/// leaves stale daemons running: the package can't reap per-user daemons, so
/// the operator restarts them, reusing the lab's channel config so the new
/// daemon owns the same devices. netbootd is intentionally excluded — restart
/// it via `panio netboot start/stop`, since that touches an in-flight boot.
fn cmd_daemons_restart(
    lab_flag: Option<&str>,
    names: &[String],
    all: bool,
    stale_only: bool,
) -> Result<()> {
    if !all && !stale_only && names.is_empty() {
        bail!("name one or more daemons (serialcap, hdmicap), or pass --all / --stale");
    }
    let lab = load_for_read(lab_flag)?;
    let restartable = [serial::DAEMON, video::DAEMON];
    let specs: Vec<DaemonSpec> = names.iter().map(|n| DaemonSpec::parse(n)).collect();
    for spec in &specs {
        if !restartable.contains(&spec.name.as_str()) {
            eprintln!(
                "warning: '{spec}' is not a restartable capture daemon \
                 (serialcap, hdmicap); skipping"
            );
        }
    }

    let selected: Vec<(String, String)> = daemons::list_discovered()
        .into_iter()
        .filter(|d| restartable.contains(&d.name.as_str()))
        .filter(|d| {
            all || stale_only
                || specs
                    .iter()
                    .any(|s| s.matches(&d.name, d.instance.as_deref()))
        })
        .filter(|d| !stale_only || d.binary_status.is_stale() == Some(true))
        .filter_map(|d| d.instance.map(|inst| (d.name, inst)))
        .collect();
    let selected = apply_lease_check(
        selected,
        |(name, inst)| (name.clone(), Some(inst.clone())),
        all || stale_only,
    )?;
    if selected.is_empty() {
        println!("No matching capture daemons to restart.");
        return Ok(());
    }

    let mut failures = 0;
    for (name, target) in selected {
        if !lab.targets.contains_key(&target) {
            eprintln!("warning: {name}[{target}] has no matching lab target; skipping");
            failures += 1;
            continue;
        }
        match restart_capture_daemon(&lab, &name, &target) {
            Ok(url) => println!("{name}[{target}] restarted — {url}"),
            Err(e) => {
                eprintln!("{name}[{target}] restart failed: {e:#}");
                failures += 1;
            }
        }
    }
    if failures > 0 {
        return Err(error::PanioError::new(
            error::Kind::Internal,
            format!("{failures} daemon restart(s) failed (see above)"),
        )
        .into());
    }
    Ok(())
}

/// Stop the `name` capture daemon for `target` and wait for its *process* to
/// exit — not just for its discovery file to clear, which a daemon releases
/// while still shutting down. Until the process is gone it owns the device (a
/// V4L2 node or a serial port can't be opened twice), and while it is alive
/// its discovery file can still satisfy a startup wait on behalf of a
/// replacement that actually failed to start. A process that overstays the
/// 5 s grace is SIGKILLed — after re-checking, by name, that the pid is still
/// the daemon — and one that survives even that is an error rather than a
/// silent race. Every path that replaces a running capture daemon comes
/// through here: `daemons restart`, and the stale-binary restart in
/// `serial watch` / `video watch`.
///
/// Returns the pid it stopped, if there was one, so the caller can refuse that
/// pid's leftover discovery file while waiting for the replacement — see
/// [`daemons::wait_for_replacement`].
///
/// Two things here exist because of GitHub #193, where a restart reported
/// success while the replacement had died on the old daemon's advisory lock:
/// the wait is for [`state::is_named_process_pending`] rather than a bare name
/// match (a SIGKILLed process reads as alive-but-nameless while the kernel is
/// still finishing with it, which released the device early), and the killed
/// daemon's discovery file is removed here, since it is not around to do it.
fn stop_capture_daemon_and_wait(name: &str, target: &str) -> Result<Option<i32>> {
    let old_pid = daemons::daemon_pid(name, Some(target));
    // The daemon's own `stop` owns the clean shutdown; it failing (already
    // gone, no discovery file) is not fatal — the pid wait is the real gate.
    let _ = if name == serial::DAEMON {
        serial::stop_daemon(target)
    } else {
        video::stop_daemon(target)
    };
    let Some(pid) = old_pid else {
        return Ok(None);
    };
    wait_for_daemon_exit(name, target, pid, true)?;
    Ok(Some(pid))
}

/// What a local capture-daemon stop did.
pub(crate) enum Stopped {
    /// An untracked orphan (no discovery file) was reaped.
    Orphan(daemons::Untracked),
    /// The tracked daemon's own `stop` ran; its exit status.
    Daemon(std::process::ExitStatus),
}

/// Stop the target's serialcap on this host: reap an untracked orphan if
/// nothing is tracked (#187), else run the daemon's own `stop` and wait for the
/// process to exit. The part of `serial stop` below the dispatch decision;
/// `lease::cleanup` calls it with the lease lock held, so it must never run
/// the lease check.
pub(crate) fn serial_stop_local(target: &str, serials: &[model::SerialChannel]) -> Result<Stopped> {
    // An orphan has no discovery file, so `serialcap stop` cannot see it and
    // the operator has nothing left but `ps` and `kill` (#187). Only
    // consulted when nothing is tracked: a healthy daemon is never in this
    // set, and its own stop is the clean shutdown.
    if serial::daemon(target).is_none() {
        if let Some(orphan) = serial::untracked(serials) {
            reap_untracked(&orphan, false)?;
            return Ok(Stopped::Orphan(orphan));
        }
    }
    let old_pid = daemons::daemon_pid(serial::DAEMON, Some(target));
    let status = serial::stop_daemon(target)?;
    if status.success() {
        if let Some(pid) = old_pid {
            wait_for_daemon_exit(serial::DAEMON, target, pid, false)?;
        }
    }
    Ok(Stopped::Daemon(status))
}

/// [`serial_stop_local`] for the target's hdmicap; `device` is the video
/// channel's capture device, if it names one.
pub(crate) fn video_stop_local(target: &str, device: Option<&str>) -> Result<Stopped> {
    if video::daemon(target).is_none() {
        if let Some(orphan) = device.and_then(video::untracked) {
            reap_untracked(&orphan, false)?;
            return Ok(Stopped::Orphan(orphan));
        }
    }
    let old_pid = daemons::daemon_pid(video::DAEMON, Some(target));
    let status = video::stop_daemon(target)?;
    if status.success() {
        if let Some(pid) = old_pid {
            wait_for_daemon_exit(video::DAEMON, target, pid, false)?;
        }
    }
    Ok(Stopped::Daemon(status))
}

/// Wait until a stopped daemon releases its device, then clean up its discovery
/// file. HID uses a shared runtime name but several possible helper binaries.
/// `replacing` says a new daemon is about to take the device, which only
/// changes the wording of the failure.
fn wait_for_daemon_exit(name: &str, target: &str, pid: i32, replacing: bool) -> Result<()> {
    let needles = daemon_process_needles(name);
    let pending = || {
        needles
            .iter()
            .any(|needle| state::is_named_process_pending(pid, needle))
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while pending() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if pending() {
        // Only signal a pid that is still identifiably the daemon; a pid in
        // teardown is already dying and one that was recycled is not ours.
        if pid_runs_one_of(pid, &needles) {
            eprintln!("old {name} daemon (pid {pid}) ignored stop; killing it");
            platform::try_signal_pid(pid, platform::Signal::Kill)
                .map_err(|e| anyhow!("could not SIGKILL the old {name} daemon (pid {pid}): {e}"))?;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while pending() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if pending() {
            bail!(
                "old {name} daemon (pid {pid}) is still running after SIGKILL{}",
                if replacing {
                    "; not starting a replacement that would race it for the device"
                } else {
                    ""
                }
            );
        }
    }
    // A daemon that did not exit gracefully leaves its discovery file behind.
    daemons::remove_discovery_for_pid(name, Some(target), pid);
    Ok(())
}

/// TERM (then KILL) an untracked daemon and wait for the process to go.
///
/// The same gate as [`stop_capture_daemon_and_wait`] — until the process is
/// gone it still owns the device — but there is no discovery file to reach
/// this one through, so its own `stop` (an authenticated HTTP call to a port
/// only that file recorded) is not available and a signal is the only handle
/// left. See the "untracked daemons" note in daemons.rs for how a daemon ends
/// up in this state.
fn reap_untracked(u: &daemons::Untracked, replacing: bool) -> Result<()> {
    let (pid, name) = (u.pid, u.name.clone());
    let still_it = || state::is_named_child_alive(pid, &name);
    if !still_it() {
        return Ok(());
    }
    eprintln!("Reaping untracked {name} daemon (pid {pid}) that still holds the device…");
    if !signal_or_report(&format!("untracked {name}"), pid, platform::Signal::Term) {
        bail!("could not stop the untracked {name} daemon (pid {pid})");
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while still_it() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !still_it() {
        return Ok(());
    }
    eprintln!("untracked {name} daemon (pid {pid}) ignored TERM; killing it");
    platform::try_signal_pid(pid, platform::Signal::Kill)
        .map_err(|e| anyhow!("could not SIGKILL the untracked {name} daemon (pid {pid}): {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while still_it() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if still_it() {
        bail!(
            "untracked {name} daemon (pid {pid}) is still running after SIGKILL{}",
            if replacing {
                "; not starting a replacement that would race it for the device"
            } else {
                ""
            }
        );
    }
    Ok(())
}

/// Stop one capture daemon and start it again from the lab's channel config,
/// returning the new daemon's URL. The stop goes through
/// [`stop_capture_daemon_and_wait`], so the replacement never races the old
/// process for an exclusive device.
fn restart_capture_daemon(lab: &Lab, name: &str, target: &str) -> Result<String> {
    // Resolve start parameters up front so a stop failure can't strand us.
    enum Start {
        Serial(Vec<model::SerialChannel>),
        // Device plus the channel's OCR mode: the daemon is handed its OCR
        // helper at spawn, so the mode has to travel with the device.
        Video(String, Option<String>, Option<u8>),
    }
    let start = if name == serial::DAEMON {
        let serials = local_serials(lab, target)?;
        if serials.is_empty() {
            return Err(error::channel_missing(
                target,
                "serial",
                format!("no serial interfaces for '{target}' in the lab"),
            )
            .into());
        }
        Start::Serial(serials)
    } else if name == video::DAEMON {
        let v = local_video(lab, target)?;
        let device = v.device.clone().ok_or_else(|| {
            error::channel_missing(
                target,
                "video",
                format!("video channel for '{target}' has no device set"),
            )
        })?;
        Start::Video(device, v.ocr_mode.clone(), v.change_threshold)
    } else {
        bail!("'{name}' is not a restartable capture daemon");
    };

    // A fixed port from the lab survives the restart; unset stays OS-assigned.
    let t = lab.targets.get(target);
    let serial_port = t.map_or(0, model::Target::serial_port);
    let video_port = t
        .and_then(|t| t.video.as_ref())
        .map_or(0, |v| model::fixed_port(v.port));

    let replaced = stop_capture_daemon_and_wait(name, target)?;

    let hid_input = match &start {
        Start::Video(device, _, _) => ensure_video_source(lab, target, device)?,
        Start::Serial(_) => None,
    };
    let mut child = match start {
        Start::Serial(serials) => serial::start_daemon(&serials, serial_port, target)?,
        Start::Video(device, mode, threshold) => video::start_daemon(
            &device,
            video_port,
            target,
            mode.as_deref(),
            threshold,
            hid_input.as_deref(),
        )?,
    };
    wait_for_started_daemon(name, Some(target), replaced, Some(&mut child))
}

/// Wait for a just-spawned daemon to publish discovery, refusing the discovery
/// file of `replaced` (the pid this one is taking over from, if any) — a
/// SIGKILLed daemon's file outlives it, and accepting it reports a restart
/// that never happened (GitHub #193). Failure carries the daemon's own stderr.
fn wait_for_started_daemon(
    name: &str,
    instance: Option<&str>,
    replaced: Option<i32>,
    spawned: Option<&mut std::process::Child>,
) -> Result<String> {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let url = match replaced {
        Some(old) => daemons::wait_for_replacement(name, instance, TIMEOUT, old),
        None => daemons::wait_for_daemon(name, instance, TIMEOUT),
    };
    url.ok_or_else(|| daemons::start_failure(name, instance, TIMEOUT, spawned))
}

// ── helper passthrough ──────────────────────────────────────────────────────

/// Where `panio helper` was asked to run (#300); all `None` means locally.
struct HelperPlace<'a> {
    host: Option<&'a str>,
    target: Option<&'a str>,
    channel: Option<&'a str>,
    interface: Option<&'a str>,
}

/// `panio helper`, run on the lab host `place` resolves to. Locally that is
/// [`cmd_helper`]; remotely it re-execs `panio helper -- NAME ARGS…` there
/// over SSH. The remote side needs no lab — `helper` never reads one — so no
/// slice is shipped, and the helper gets that host's own state/runtime dirs.
fn cmd_helper_at(
    lab_flag: Option<&str>,
    place: HelperPlace,
    name: Option<&str>,
    args: &[String],
) -> Result<()> {
    if place.host.is_none() && place.target.is_none() {
        return cmd_helper(name, args);
    }
    let lab = load_for_read(lab_flag)?;
    let host_name = dispatch::helper_host(
        &lab,
        place.host,
        place.target,
        place.channel,
        place.interface,
    )?;
    if lab.host(&host_name).is_local(&host_name) {
        return cmd_helper(name, args);
    }
    let code = dispatch::run_on_host(&lab, &host_name, &helper_remote_argv(name, args))?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// The remote argv for a dispatched `helper`: the `--` keeps the helper's own
/// flags (`--help` included) away from the remote panio's parser.
fn helper_remote_argv(name: Option<&str>, args: &[String]) -> Vec<String> {
    let mut argv = vec!["helper".to_string()];
    if let Some(name) = name {
        argv.push("--".to_string());
        argv.push(name.to_string());
        argv.extend(args.iter().cloned());
    }
    argv
}

/// Run a libexec helper with stdio passed through, propagating its exit code;
/// with no name, list the installed helpers.
fn cmd_helper(name: Option<&str>, args: &[String]) -> Result<()> {
    let Some(name) = name else {
        // Search every dir `find_binary` resolves helpers from — per-user
        // libexec, CLI-relative (Homebrew/prefix), and the system package's
        // /usr/libexec/panio/bin — not just the per-user dir, so a packaged
        // (.deb/tarball) install with no per-user build still lists helpers —
        // and then the plugin roots (PANIO_PLUGIN_PATH, #303), whose
        // entries carry a `plugin: <root>` column.
        let (entries, _shadowed) = daemons::helper_entries();
        if entries.is_empty() {
            let searched = daemons::all_helper_dirs()
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "No helpers found (searched {searched}) — install the panio \
                 package or run `panio setup` from a source checkout."
            );
            return Ok(());
        }
        for e in &entries {
            println!("{}", daemons::helper_list_line(e));
        }
        return Ok(());
    };
    let binary = daemons::find_binary(name).ok_or_else(|| {
        crate::error::PanioError::not_configured(format!(
            "helper '{name}' not found — run `panio setup`"
        ))
    })?;
    // State/runtime dirs are keyed by helper name, except channel daemons
    // whose discovery name is the channel (any conforming helper may serve
    // it): hidrig publishes under "hid".
    let env_name = match name {
        "hidrig" | "ch9329" | "jetkvm" => HID_DAEMON.to_string(),
        // Sanitized like every other name that becomes a path component
        // (Review low #10): `name` is a typed CLI argument, and with no
        // `instance` this host-singleton branch is the one place nothing
        // downstream sanitizes it for us.
        n => daemons::sanitize_component(n),
    };
    // Manual escape hatch: no target context, so use the non-instanced dir.
    // (Per-target capture daemons are normally launched via their own
    // subcommands, which supply the target.)
    let status = std::process::Command::new(binary)
        .args(args)
        .envs(daemons::helper_env(&env_name, None))
        .status()?;
    if !status.success() {
        // A passthrough (design D3): the caller asked for this helper's own
        // status, so it is kept; only a signal death is rewritten (128+N).
        std::process::exit(error::shell_code(status));
    }
    Ok(())
}

// ── discover / configure / setup ────────────────────────────────────────────

fn cmd_discover(json: bool) -> Result<()> {
    let inv = discover::local_inventory();
    if json {
        println!("{}", serde_json::to_string(&inv)?);
        return Ok(());
    }
    let eths: Vec<String> = inv["ethernet"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| {
                    let dev = e["device"].as_str().unwrap_or("");
                    let star = if e["active"].as_bool().unwrap_or(false) {
                        "*"
                    } else {
                        ""
                    };
                    format!("{dev}{star}")
                })
                .collect()
        })
        .unwrap_or_default();
    println!(
        "usb-ethernet\t{}",
        if eths.is_empty() {
            "(none)".to_string()
        } else {
            eths.join(" ")
        }
    );
    let serials: Vec<&str> = inv["serial"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str()).collect())
        .unwrap_or_default();
    println!(
        "serial\t{}",
        if serials.is_empty() {
            "(none)".to_string()
        } else {
            serials.join("\n\t")
        }
    );
    let captures: Vec<String> = inv["video"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|d| {
                    let id = d["id"].as_str().unwrap_or("");
                    let id_note = if id.is_empty() {
                        String::new()
                    } else {
                        format!("  id={id}")
                    };
                    format!(
                        "{}: {}{id_note}",
                        d["index"],
                        d["name"].as_str().unwrap_or("")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    println!(
        "capture\t{}",
        if captures.is_empty() {
            "(none)".to_string()
        } else {
            captures.join("\n\t")
        }
    );
    let adbs: Vec<String> = inv["adb"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|d| {
                    let serial = d["serial"].as_str().unwrap_or("");
                    match d["model"].as_str() {
                        Some(m) => format!("{serial}  ({m})"),
                        None => serial.to_string(),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    println!(
        "adb\t{}",
        if adbs.is_empty() {
            "(none)".to_string()
        } else {
            adbs.join("\n\t")
        }
    );
    println!("(* = carrier up)");
    Ok(())
}

/// Look up a control host for host-scoped commands ('local' = the dev machine).
fn resolve_host(lab_flag: Option<&str>, name: &str) -> Result<model::Host> {
    if name == model::LOCAL {
        return Ok(model::Host {
            ssh: model::LOCAL.to_string(),
            ..Default::default()
        });
    }
    let lab = load_for_read(lab_flag)?;
    lab.hosts.get(name).cloned().ok_or_else(|| {
        let have: Vec<&str> = lab.hosts.keys().map(String::as_str).collect();
        anyhow!(
            "host '{name}' not in lab (hosts: {})",
            if have.is_empty() {
                "(none)".to_string()
            } else {
                have.join(", ")
            }
        )
    })
}

fn cmd_configure(lab_flag: Option<&str>, target: &str, host: &str) -> Result<()> {
    let resolved = resolve_host(lab_flag, host)?;
    let inv = if resolved.is_local(host) {
        discover::local_inventory()
    } else {
        eprintln!("Discovering hardware on {host} ({})…", resolved.ssh);
        let mut argv = resolved.panio_argv();
        argv.extend(["discover".to_string(), "--json".to_string()]);
        let out = ssh::run(&resolved, &argv, None, &[])?;
        if out.status != 0 {
            bail!(
                "discover failed on {host}: {}",
                if out.stderr.trim().is_empty() {
                    out.stdout.trim()
                } else {
                    out.stderr.trim()
                }
            );
        }
        serde_json::from_str(out.stdout.trim())
            .map_err(|e| anyhow!("unparseable discover output from {host}: {e}"))?
    };

    let block = discover::propose_target_block(target, host, &inv);
    println!("# Proposed lab block — review, add to your lab file, and commit.");
    if let Ok(lab) = load_for_read(lab_flag) {
        if lab.targets.contains_key(target) {
            println!("# NOTE: target '{target}' already exists in the lab — reconcile by hand.");
        }
    }
    println!("{block}");
    Ok(())
}

fn cmd_setup(lab_flag: Option<&str>, host: Option<&str>, rust_only: bool) -> Result<()> {
    if let Some(name) = host {
        let resolved = resolve_host(lab_flag, name)?;
        if !resolved.is_local(name) {
            eprintln!("Running panio setup on {name} ({})…", resolved.ssh);
            let mut argv = resolved.panio_argv();
            argv.push("setup".to_string());
            if rust_only {
                argv.push("--rust-only".to_string());
            }
            let code = ssh::run_interactive(&resolved, &argv)?;
            if code == error::SSH_TRANSPORT_FAILURE {
                return Err(error::unreachable_host(name, error::ssh_255_message(name)).into());
            }
            std::process::exit(code);
        }
        eprintln!("'{name}' is the local machine; setting up here.");
    }
    match setup::find_repo_root() {
        Some(repo) => setup::run(&repo, rust_only, lab_flag),
        None if rust_only => Err(anyhow!(
            "panio source checkout not found. `panio setup --rust-only` rebuilds \
             the Rust crates from source, so it must run from inside a clone \
             (e.g. `make rust`). cd into the panio repo and try again."
        )),
        // Packaged install (Homebrew, .deb, tarball): no sources to build —
        // just finish the platform steps against the installed binaries.
        None => setup::run_packaged(),
    }
}

/// `panio lease acquire|renew|release|status`.
fn lease_command(lab_flag: Option<&str>, cmd: LeaseCmd) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    match cmd {
        LeaseCmd::Acquire {
            target,
            owner,
            duration,
            idle,
            wait,
            preempt,
            json,
        } => {
            let t = resolve_single_target(&lab, target.name())?;
            let opts = lease_cmd::AcquireOpts {
                owner,
                duration,
                idle,
                wait,
                preempt,
                json,
            };
            lease_cmd::acquire(&lab, &t, &opts)
        }
        LeaseCmd::Renew { target, duration } => {
            let t = resolve_single_target(&lab, target.name())?;
            lease_cmd::renew(&lab, &t, &duration)
        }
        LeaseCmd::Release { target, preempt } => {
            let t = resolve_single_target(&lab, target.name())?;
            lease_cmd::release(&lab, &t, preempt)
        }
        LeaseCmd::Status { target, json } => {
            if target.name().is_none() && lab.target_names().len() > 1 {
                return lease_cmd::status_all(&lab, json);
            }
            let t = resolve_single_target(&lab, target.name())?;
            lease_cmd::status(&lab, &t, json)
        }
        LeaseCmd::Cleanup { target, id, json } => {
            let t = resolve_single_target(&lab, target.name())?;
            lease_cmd::cleanup_cmd(&lab, &t, &id, json)
        }
        LeaseCmd::OverrideCleanup {
            target,
            id,
            corrupt,
            reason,
            json,
        } => {
            let t = resolve_single_target(&lab, target.name())?;
            lease_cmd::override_cleanup(&lab, &t, id.as_deref(), corrupt, &reason, json)
        }
    }
}

/// Resolve a runtime command's target: the given name, or the sole target.
fn resolve_single_target(lab: &Lab, name: Option<&str>) -> Result<String> {
    if let Some(n) = name {
        return Ok(n.to_string());
    }
    let names = lab.target_names();
    match names.len() {
        1 => Ok(names[0].to_string()),
        0 => Err(error::PanioError::not_configured("No targets configured.").into()),
        // Answerable by the caller alone (name a target), so a usage error.
        _ => Err(error::PanioError::new(
            error::Kind::Usage,
            format!(
                "Multiple targets ({}) — specify one with -t.",
                names.join(", ")
            ),
        )
        .into()),
    }
}

fn cmd_doctor(lab_flag: Option<&str>, target: Option<&str>, host: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let mut problems = 0;
    if let Some(path) = model::resolve_lab_path(lab_flag) {
        if let Some(line) = labsync::describe(&path)? {
            println!("Lab {}: {line}", path.display());
            if labsync::edited_locally(&path) {
                problems += 1;
            }
        }
    }
    problems += doctor::run(&lab, target, host);
    if problems > 0 {
        eprintln!("{problems} problem(s) found.");
        std::process::exit(1);
    }
    Ok(())
}

// ── lab open helpers ────────────────────────────────────────────────────────

fn load_for_read(lab_flag: Option<&str>) -> Result<Lab> {
    let path = model::resolve_lab_path(lab_flag).ok_or_else(|| {
        error::PanioError::not_configured(
            "No lab configured. Create one with `panio init`, or point at one \
             with --lab / PANIO_LAB.",
        )
    })?;
    labsync::warn_if_stale(&path);
    Ok(model::load(&path)?)
}

/// Open the lab for editing (creating it if absent), apply `mutate`, save.
/// Config writes are always local and pure — they never touch a target or SSH.
/// Apply a `set` verb's `--doctor`/`--no-doctor` to channel `kind`, if
/// either was given.
fn set_doctor_flag(
    lf: &mut LabFile,
    target: &str,
    kind: &str,
    flag: &DoctorFlag,
) -> Result<(), model::LabError> {
    match flag.value() {
        Some(on) => lf.set_doctor(target, kind, on),
        None => Ok(()),
    }
}

fn edit_lab<F>(lab_flag: Option<&str>, mutate: F) -> Result<()>
where
    F: FnOnce(&mut LabFile) -> Result<(), model::LabError>,
{
    let path = model::resolve_lab_path(lab_flag).unwrap_or_else(model::default_lab_path);
    labsync::ensure_writable(&path)?;
    let created = !path.exists();
    let mut lf = if created {
        LabFile::create(&path)
    } else {
        LabFile::load(&path)?
    };
    mutate(&mut lf)?;
    lf.save()?;
    if created {
        eprintln!("Created new lab: {}", path.display());
    }
    Ok(())
}

// ── init / config ───────────────────────────────────────────────────────────

fn cmd_init(lab_flag: Option<&str>, path_opt: Option<&str>) -> Result<()> {
    let path: PathBuf = path_opt
        .map(model::expand_tilde)
        .or_else(|| model::resolve_lab_path(lab_flag))
        .unwrap_or_else(model::default_lab_path);
    if path.exists() {
        bail!("Lab file already exists: {}", path.display());
    }
    labsync::ensure_writable(&path)?;
    LabFile::create(&path).save()?;
    println!("Created lab: {}", path.display());
    println!("  Add a host:   panio host add <name> --ssh user@host");
    println!("  Add a target: panio target add <name>");
    Ok(())
}

fn config_path(lab_flag: Option<&str>) -> Result<()> {
    match model::resolve_lab_path(lab_flag) {
        Some(p) => println!("{}", p.display()),
        None => {
            println!("{}", model::default_lab_path().display());
            eprintln!("(does not exist yet — create it with `panio init`)");
        }
    }
    Ok(())
}

fn config_edit(lab_flag: Option<&str>) -> Result<()> {
    let path = model::resolve_lab_path(lab_flag)
        .ok_or_else(|| anyhow!("No lab to edit. Create one with `panio init`."))?;
    labsync::ensure_writable(&path)?;
    let editor = std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .unwrap_or_else(|_| "vi".to_string());
    let mut parts = editor.split_whitespace();
    let prog = parts.next().unwrap_or("vi");
    let status = std::process::Command::new(prog)
        .args(parts)
        .arg(&path)
        .status()
        .map_err(|e| -> anyhow::Error {
            if e.kind() == std::io::ErrorKind::NotFound {
                error::PanioError::not_configured(format!("editor '{prog}' not found")).into()
            } else {
                e.into()
            }
        })?;
    // A passthrough (design D3): the editor's own status.
    std::process::exit(error::shell_code(status));
}

fn config_sync(
    lab_flag: Option<&str>,
    source: Option<labsync::Source>,
    force: bool,
    detach: bool,
) -> Result<()> {
    let lab = model::resolve_lab_path(lab_flag).unwrap_or_else(model::default_lab_path);
    if detach {
        if labsync::detach(&lab)? {
            println!(
                "Stopped syncing {}; it is locally editable now.",
                lab.display()
            );
        } else {
            println!("{} was not synced; nothing to do.", lab.display());
        }
        return Ok(());
    }
    match labsync::sync(&lab, source, force)? {
        labsync::Outcome::Updated { label } => {
            println!("Synced {} ({label}).", lab.display())
        }
        labsync::Outcome::Unchanged { label } => {
            println!("{} is up to date ({label}).", lab.display())
        }
    }
    Ok(())
}

fn config_show(lab_flag: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let path = model::resolve_lab_path(lab_flag).unwrap_or_default();
    println!("Lab {}", path.display());
    if let Some(line) = labsync::describe(&path)? {
        println!("  {line}");
    }

    println!("  Hosts");
    if lab.hosts.is_empty() {
        println!("    (none — everything runs on the local dev machine)");
    } else {
        for (name, h) in &lab.hosts {
            let id = h
                .identity
                .as_deref()
                .map(|i| format!("  identity={i}"))
                .unwrap_or_default();
            println!("    {name}  {}{id}", h.ssh);
            if let Some(description) = &h.description {
                println!("      description: {description}");
            }
        }
    }

    println!("  Targets");
    if lab.targets.is_empty() {
        println!("    (none)");
    } else {
        for name in lab.targets.keys() {
            let rt = lab.resolved_target(name).unwrap();
            println!("    {}", target_headline(&rt));
            if let Some(description) = &rt.description {
                println!("      description: {description}");
            }
            for ch in &rt.channels {
                println!("      {}", channel_label(ch));
            }
            if rt.channels.is_empty() {
                println!("      (no channels)");
            }
        }
    }
    Ok(())
}

// ── host ────────────────────────────────────────────────────────────────────

fn host_cmd(lab_flag: Option<&str>, cmd: HostCmd) -> Result<()> {
    match cmd {
        HostCmd::List => host_list(lab_flag),
        HostCmd::Show { name } => host_show(lab_flag, &name),
        HostCmd::Add {
            name,
            ssh,
            description,
            hostname,
            identity,
            control_path,
            panio_cmd,
            plugin_path,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.add_host(
                    &name,
                    &ssh,
                    description.as_deref(),
                    hostname.as_deref(),
                    identity.as_deref(),
                    control_path.as_deref(),
                    panio_cmd.as_deref(),
                    plugin_path.as_deref(),
                )
            })?;
            println!("Host '{name}' added. ({ssh})");
            Ok(())
        }
        HostCmd::Set {
            name,
            ssh,
            description,
            hostname,
            identity,
            control_path,
            panio_cmd,
            plugin_path,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.update_host(
                    &name,
                    ssh.as_deref(),
                    description.as_deref(),
                    hostname.as_deref(),
                    identity.as_deref(),
                    control_path.as_deref(),
                    panio_cmd.as_deref(),
                    plugin_path.as_deref(),
                )
            })?;
            println!("Host '{name}' updated.");
            Ok(())
        }
        HostCmd::Rm { name } => {
            edit_lab(lab_flag, |lf| lf.remove_host(&name))?;
            println!("Host '{name}' removed.");
            Ok(())
        }
    }
}

fn host_list(lab_flag: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    if lab.hosts.is_empty() {
        println!("No hosts declared. (everything runs locally)");
        return Ok(());
    }
    for (name, h) in &lab.hosts {
        let local = if h.is_local(name) {
            "  (this machine)"
        } else {
            ""
        };
        println!(
            "{name}\t{}\t{}{local}",
            h.ssh,
            h.hostname.as_deref().unwrap_or("")
        );
    }
    if let Some(fqdn) = model::local_fqdn() {
        println!("\nthis machine: {fqdn}");
    }
    Ok(())
}

fn host_show(lab_flag: Option<&str>, name: &str) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    if name != model::LOCAL && !lab.hosts.contains_key(name) {
        let have: Vec<&str> = lab.hosts.keys().map(String::as_str).collect();
        bail!(
            "Host '{name}' not in lab. Hosts: {}",
            if have.is_empty() {
                "(none)".into()
            } else {
                have.join(", ")
            }
        );
    }
    match lab.hosts.get(name) {
        Some(h) => {
            println!("Host: {name}");
            println!("  ssh           {}", h.ssh);
            if let Some(v) = &h.description {
                println!("  description   {v}");
            }
            if let Some(v) = &h.hostname {
                println!("  hostname      {v}");
            }
            if let Some(v) = &h.identity {
                println!("  identity      {v}");
            }
            if let Some(v) = &h.control_path {
                println!("  control_path  {v}");
            }
            if let Some(v) = &h.panio_cmd {
                println!("  panio_cmd   {v}");
            }
            if let Some(v) = &h.plugin_path {
                println!("  plugin_path   {v}");
            }
            if h.is_local(name) {
                println!("  -> resolves as LOCAL on this machine");
            }
        }
        None => println!("Host: local  (the dev machine)"),
    }
    let pairs = lab.channels_on_host(name);
    if pairs.is_empty() {
        println!("  (no channels bound to this host)");
        return Ok(());
    }
    for (tname, ch) in pairs {
        println!(
            "  {tname}\t{}\t{}",
            channel_name(&ch),
            fields_str(&ch.fields)
        );
    }
    Ok(())
}

// ── target ────────────────────────────────────────────────────────────────────

fn target_cmd(lab_flag: Option<&str>, cmd: TargetCmd) -> Result<()> {
    match cmd {
        TargetCmd::List => target_list(lab_flag),
        TargetCmd::Show { name } => target_show(lab_flag, name.as_deref()),
        TargetCmd::Add {
            name,
            host,
            description,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.add_target(&name, host.as_deref(), description.as_deref())
            })?;
            println!("Target '{name}' added.");
            Ok(())
        }
        TargetCmd::Set {
            name,
            host,
            description,
            lease_required,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.update_target(&name, host.as_deref(), description.as_deref())?;
                lf.set_target_lease_required(&name, lease_required)
            })?;
            println!("Target '{name}' updated.");
            Ok(())
        }
        TargetCmd::Rename { old, new } => {
            edit_lab(lab_flag, |lf| lf.rename_target(&old, &new))?;
            println!("Target '{old}' renamed to '{new}'.");
            println!(
                "Running daemons keep the old name — if `serial watch`, `video watch`, \
                 or `hid serve` were up for '{old}', stop and restart them as '{new}'."
            );
            Ok(())
        }
        TargetCmd::Rm { name } => {
            edit_lab(lab_flag, |lf| lf.remove_target(&name))?;
            println!("Target '{name}' removed.");
            Ok(())
        }
    }
}

fn target_list(lab_flag: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    if lab.targets.is_empty() {
        println!("No targets configured. (panio target add <name>)");
        return Ok(());
    }
    for name in lab.targets.keys() {
        let rt = lab.resolved_target(name).unwrap();
        let chans: Vec<String> = rt
            .channels
            .iter()
            .map(|c| {
                if c.name == c.kind.as_str() {
                    c.kind.as_str().to_string()
                } else {
                    format!("{}:{}", c.kind.as_str(), c.name)
                }
            })
            .collect();
        println!("{name}\t{}\t{}", rt.hosts().join(", "), chans.join(", "));
    }
    Ok(())
}

fn target_show(lab_flag: Option<&str>, name: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let names: Vec<String> = match name {
        Some(n) => vec![n.to_string()],
        None => lab.targets.keys().cloned().collect(),
    };
    if names.is_empty() {
        println!("No targets configured.");
        return Ok(());
    }
    for tname in names {
        match lab.resolved_target(&tname) {
            Some(rt) => {
                print_resolved_target(&rt);
                if lab.targets[&tname].lease_required() {
                    println!("  lease         required");
                }
            }
            None => eprintln!("Target '{tname}' not found in lab."),
        }
    }
    Ok(())
}

// ── serial / netboot / power (config) ───────────────────────────────────────

fn serial_cmd(lab_flag: Option<&str>, cmd: SerialCmd) -> Result<()> {
    match cmd {
        SerialCmd::Add {
            name,
            target,
            device,
            baud,
            sense,
            power_button,
            host,
            port,
        } => {
            let sense = normalize_sense(sense.as_deref())?;
            edit_lab(lab_flag, |lf| {
                lf.add_serial(
                    &target,
                    &name,
                    &device,
                    baud,
                    sense.as_deref(),
                    power_button,
                    host.as_deref(),
                    port,
                )
            })?;
            println!("Serial '{name}' added to '{target}': {device} @ {baud}");
            Ok(())
        }
        SerialCmd::Set {
            name,
            target,
            device,
            baud,
            sense,
            power_button,
            host,
            port,
        } => {
            let sense = match sense.as_deref() {
                None => None,
                Some(s) => match normalize_sense(Some(s))? {
                    Some(v) => Some(v),
                    None => bail!(
                        "`set` can't clear a sense signal. Remove and re-add the \
                         interface to clear it."
                    ),
                },
            };
            edit_lab(lab_flag, |lf| {
                lf.update_serial(
                    &target,
                    &name,
                    device.as_deref(),
                    baud,
                    sense.as_deref(),
                    power_button,
                    host.as_deref(),
                    port,
                )
            })?;
            println!("Serial '{name}' updated on '{target}'.");
            Ok(())
        }
        SerialCmd::Rm { name, target } => {
            edit_lab(lab_flag, |lf| lf.remove_serial(&target, &name))?;
            println!("Serial '{name}' removed from '{target}'.");
            Ok(())
        }
        SerialCmd::Fault { cmd } => {
            let (target, interface, rule, pattern) = match cmd {
                FaultCmd::Set {
                    name,
                    pattern,
                    target,
                    interface,
                } => (target, interface, name, Some(pattern)),
                FaultCmd::Rm {
                    name,
                    target,
                    interface,
                } => (target, interface, name, None),
            };
            let lab = load_for_read(lab_flag)?;
            let serials = lab
                .targets
                .get(&target)
                .map(|t| t.serial.as_slice())
                .ok_or_else(|| error::target_not_found(&target))?;
            let interface = pick_serial(&target, serials, interface.as_deref())?
                .name
                .clone();
            match pattern {
                Some(pattern) => {
                    edit_lab(lab_flag, |lf| {
                        lf.set_serial_fault(&target, &interface, &rule, &pattern)
                    })?;
                    println!("Fault rule '{rule}' set on '{target}' serial '{interface}'.");
                }
                None => {
                    edit_lab(lab_flag, |lf| {
                        lf.remove_serial_fault(&target, &interface, &rule)
                    })?;
                    println!("Fault rule '{rule}' removed from '{target}' serial '{interface}'.");
                }
            }
            Ok(())
        }
        SerialCmd::Connect { target, interface } => {
            cmd_serial_connect(lab_flag, target.name(), interface.as_deref())
        }
        SerialCmd::Watch { target, port } => cmd_serial_watch(lab_flag, target.name(), port),
        SerialCmd::Stop { target } => {
            // Resolve the target (routing to its serial channel's host if
            // remote) so we stop the right per-target daemon instance.
            let (target, serials) =
                serial_runtime(lab_flag, target.name(), None, dispatch::Mode::Reexec)?;
            let status = match serial_stop_local(&target, &serials)? {
                Stopped::Orphan(orphan) => {
                    println!(
                        "Untracked serial daemon for '{target}' (pid {}) stopped.",
                        orphan.pid
                    );
                    return Ok(());
                }
                Stopped::Daemon(status) => status,
            };
            if status.success() {
                println!("Serial daemon for '{target}' stopped.");
                Ok(())
            } else {
                Err(error::hook_failed(
                    status,
                    format!(
                        "serialcap stop exited with code {}",
                        error::shell_code(status)
                    ),
                )
                .target(&target)
                .channel("serial")
                .into())
            }
        }
        SerialCmd::Send {
            first,
            second,
            target,
            interface,
            pace_ms,
            no_newline,
        } => {
            // Two positionals = target + text; one = text (clap rejects -t
            // alongside a second positional).
            let (target, text) = match second {
                Some(text) => (Some(first), text),
                None => (target, first),
            };
            cmd_serial_send(
                lab_flag,
                target.as_deref(),
                interface.as_deref(),
                &text,
                pace_ms,
                !no_newline,
            )
        }
        SerialCmd::Log {
            target,
            interface,
            tail,
            from,
            to,
            since,
            raw,
            json,
            no_pending,
            require_live,
        } => cmd_serial_log(
            lab_flag,
            target.name(),
            interface.as_deref(),
            tail,
            from,
            to,
            since,
            raw,
            json,
            no_pending,
            require_live,
        ),
        SerialCmd::Evidence {
            target,
            interface,
            epoch,
            since,
            max_bytes,
        } => {
            let (target, serials) = serial_runtime(
                lab_flag,
                target.name(),
                interface.as_deref(),
                dispatch::Mode::Reexec,
            )?;
            let channel = pick_serial(&target, &serials, interface.as_deref())?;
            println!(
                "{}",
                serial::read_evidence(&target, &channel.name, epoch.as_deref(), since, max_bytes)?
            );
            Ok(())
        }
        SerialCmd::Wait {
            target,
            interface,
            epoch,
            since,
            timeout_ms,
            max_bytes,
            max_output_bytes,
            pattern,
            include_pending,
            follow,
        } => {
            let (target, serials) = serial_runtime(
                lab_flag,
                target.name(),
                interface.as_deref(),
                dispatch::Mode::Reexec,
            )?;
            let channel = pick_serial(&target, &serials, interface.as_deref())?;
            serial::wait_for_evidence(
                &target,
                &channel.name,
                serial::WaitOptions {
                    epoch: &epoch,
                    since,
                    timeout_ms,
                    max_bytes,
                    max_output_bytes,
                    pattern: pattern.as_deref(),
                    faults: &channel.faults,
                    include_pending,
                    follow,
                },
            )
        }
        SerialCmd::Transact {
            target,
            interface,
            until,
            timeout_ms,
            max_bytes,
            pace_ms,
            no_newline,
            text,
        } => cmd_serial_transact(
            lab_flag,
            target.as_deref(),
            interface.as_deref(),
            &text,
            !no_newline,
            &serial::TransactOptions {
                until: &until,
                timeout_ms,
                max_bytes,
                pace_ms,
            },
        ),
        SerialCmd::Devices => {
            let devices = serial::list_devices();
            if devices.is_empty() {
                println!("No serial devices found.");
            }
            for d in devices {
                println!("  {d}");
            }
            Ok(())
        }
        SerialCmd::Status { target, interface } => {
            let (target, serials) = serial_runtime(
                lab_flag,
                target.name(),
                interface.as_deref(),
                dispatch::Mode::Reexec,
            )?;
            if let Some(name) = interface.as_deref() {
                pick_serial(&target, &serials, Some(name))?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serial::health_snapshot(
                    &target,
                    &serials,
                    interface.as_deref()
                )?)?
            );
            Ok(())
        }
        SerialCmd::Show { target } => cmd_serial_show(lab_flag, target.name()),
        SerialCmd::Dtr {
            target,
            ms,
            interface,
        } => cmd_serial_dtr(
            lab_flag,
            target.name(),
            ms,
            interface.as_deref(),
            "DTR pulse",
        ),
        SerialCmd::Reset {
            target,
            ms,
            interface,
        } => cmd_serial_dtr(
            lab_flag,
            target.name(),
            ms,
            interface.as_deref(),
            "Soft reset",
        ),
    }
}

/// Pulse DTR on a target's serial interface — via the serialcap daemon when it
/// is running (it owns the port), else directly.
///
/// DTR power control is opt-in per interface (`power_button = true`): wiring the
/// FTDI DTR line to the board's J2 header is the rare exception, and toggling an
/// unwired line silently no-ops. We resolve the interface, then require the
/// opt-in — never fall back to a lone console — so a "reboot over serial" that
/// really meant the console `reboot` command fails loudly with a redirect
/// instead of pretending to power-cycle.
fn cmd_serial_dtr(
    lab_flag: Option<&str>,
    target: Option<&str>,
    ms: u64,
    interface: Option<&str>,
    label: &str,
) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    let iface = resolve_dtr_interface(&lab, &target, interface)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Serial,
        Some(&iface),
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let serials = local_serials(&lab, &target)?;
    let ch = pick_serial(&target, &serials, Some(&iface))?;
    let mutation = power::Mutation::begin(&target, label)?;
    let result = if let Some(daemon) = serial::daemon(&target) {
        eprintln!("{label} on '{target}' ({ms} ms via serialcap daemon)");
        power::dtr_press_daemon(&daemon, &ch.name, ms).map_err(|e| error::with_target(e, &target))
    } else {
        eprintln!("{label} on '{target}' ({ms} ms via {} directly)", ch.device);
        power::dtr_press_direct(&ch.device, ms)
    };
    result.map_err(|e| mutation.uncertain(e))?;
    mutation.finish()?;
    println!("Done.");
    Ok(())
}

/// Resolve which serial interface a DTR power-button command (`serial dtr` /
/// `serial reset`) acts on, enforcing the `power_button` opt-in.
///
/// Selection order: explicit `-i`, then the power channel's `serial_interface`,
/// then the sole interface that has `power_button = true`. The chosen interface
/// MUST have `power_button = true`; otherwise this returns a hint that redirects
/// to the target's real power method and the console `reboot` path rather than
/// toggling a possibly-unwired DTR line. The full (all-host) interface list is
/// used so a DTR-wired interface on a remote host is still found pre-dispatch.
fn resolve_dtr_interface(lab: &Lab, target: &str, interface: Option<&str>) -> Result<String> {
    let t = lab
        .targets
        .get(target)
        .ok_or_else(|| error::target_not_found(target))?;
    let have = || {
        t.serial
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let chosen = if let Some(name) = interface {
        t.serial.iter().find(|s| s.name == name).ok_or_else(|| {
            error::channel_missing(
                target,
                "serial",
                format!(
                    "no serial interface '{name}' on '{target}' (have: {})",
                    have()
                ),
            )
        })?
    } else if let Some(name) = t.power.as_ref().and_then(|p| p.serial_interface.as_deref()) {
        t.serial.iter().find(|s| s.name == name).ok_or_else(|| {
            error::channel_missing(
                target,
                "power",
                format!(
                    "power serial_interface '{name}' not found among '{target}' interfaces ({})",
                    have()
                ),
            )
        })?
    } else {
        let buttons: Vec<&model::SerialChannel> =
            t.serial.iter().filter(|s| s.power_button).collect();
        match buttons.as_slice() {
            [one] => *one,
            [] => {
                return Err(error::channel_missing(
                    target,
                    "serial",
                    dtr_opt_in_hint(target, t, None),
                )
                .into())
            }
            _ => {
                return Err(error::PanioError::new(
                    error::Kind::Usage,
                    format!(
                        "multiple DTR power-button interfaces on '{target}' ({}); pick one with -i",
                        buttons
                            .iter()
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
                .target(target)
                .channel("serial")
                .into())
            }
        }
    };
    if !chosen.power_button {
        bail!("{}", dtr_opt_in_hint(target, t, Some(&chosen.name)));
    }
    Ok(chosen.name.clone())
}

/// The error shown when a DTR power-button command targets an interface that
/// hasn't opted in. It actively redirects to the three correct paths: the
/// configured power hook, the console `reboot`, and how to declare DTR wiring.
fn dtr_opt_in_hint(target: &str, t: &model::Target, iface: Option<&str>) -> String {
    let mut out = match iface {
        Some(name) => format!(
            "serial interface '{name}' on '{target}' is not wired for DTR power \
             control (no `power_button = true`)."
        ),
        None => format!("no DTR power-button interface configured for '{target}'."),
    };
    if t.power
        .as_ref()
        .and_then(|p| p.cycle_cmd.as_deref())
        .is_some()
    {
        out.push_str(&format!(
            "\n  • To power-cycle it: panio power-cycle {target}"
        ));
    }
    out.push_str(&format!(
        "\n  • To reboot from a logged-in serial console: panio serial send {target} \"reboot\""
    ));
    let example = iface
        .or_else(|| t.serial.first().map(|s| s.name.as_str()))
        .unwrap_or("console");
    out.push_str(&format!(
        "\n  • If the FTDI DTR line really is wired to J2: \
         panio serial set {example} -t {target} --power-button"
    ));
    out
}

// ── console (composite: video + serial dashboard) ───────────────────────────

/// What the dashboard page is told about its other panes, as URL query
/// parameters. The serial and hid legs go through the video daemon's proxy
/// (`/proxy/serial/*`, `/proxy/hid`; #293), so nothing here names another
/// daemon's port or carries a token.
#[derive(Default)]
struct DashboardLinks<'a> {
    /// The terminal pane goes through the proxy. False for a target with no
    /// serial channel at all (a KVM-only console, #223): the page then drops
    /// its terminal pane instead of trying the hand-opened default port and
    /// reporting a failed connection.
    serial: bool,
    interface: Option<&'a str>,
    /// KVM input goes through the proxy.
    hid: bool,
}

/// The video daemon's answer to `POST /ticket`: a single-use dashboard ticket,
/// and which of the other daemons it was started knowing how to reach.
#[derive(Debug, serde::Deserialize)]
struct Ticket {
    ticket: String,
    #[serde(default)]
    expires_in: u64,
    #[serde(default)]
    serial: bool,
    #[serde(default)]
    hid: bool,
}

/// Ask the video daemon for a dashboard ticket. `where_` names the daemon in
/// errors (" on bench1" for a remote one, else empty).
fn mint_ticket(target: &str, where_: &str, video: &daemons::Endpoint) -> Result<Ticket> {
    match video
        .post("/ticket")
        .timeout(std::time::Duration::from_secs(5))
        .call()
    {
        Ok(resp) => resp
            .into_json()
            .map_err(|e| anyhow!("reading the video daemon's dashboard ticket: {e}")),
        // A daemon from before #293 has no such route.
        Err(ureq::Error::Status(404, _)) => Err(error::PanioError::new(
            error::Kind::HelperFailed,
            format!(
                "the video daemon for '{target}'{where_} predates single-use dashboard \
                 links; restart it with `panio video stop {target}` (after upgrading \
                 panio{where_}, if it is older) and run `panio console {target}` again"
            ),
        )
        .channel("video")
        .target(target)
        .into()),
        Err(e) => Err(
            error::daemon_request_failed(video::DAEMON, "hdmicap /ticket", e)
                .target(target)
                .into(),
        ),
    }
}

/// The links the page gets: what the target has, narrowed to what the video
/// daemon can actually proxy. A daemon started before a channel existed (or
/// before the CLI told it where that daemon lives) cannot reach it; say so
/// rather than hand the page a pane that only ever reports failure.
fn console_links<'a>(
    target: &str,
    ticket: &Ticket,
    has_serial: bool,
    interface: Option<&'a str>,
    has_hid: bool,
) -> (DashboardLinks<'a>, Vec<String>) {
    let mut warnings = Vec::new();
    let restart = format!("restart it with `panio video stop {target}` and run console again");
    if has_serial && !ticket.serial {
        warnings.push(format!(
            "serial terminal disabled: the video daemon was started without the \
             serial link; {restart}"
        ));
    }
    if has_hid && !ticket.hid {
        warnings.push(format!(
            "hid (KVM) disabled: the video daemon was started without the hid \
             link; {restart}"
        ));
    }
    let links = DashboardLinks {
        serial: has_serial && ticket.serial,
        interface,
        hid: has_hid && ticket.hid,
    };
    (links, warnings)
}

/// The dashboard URL: the video daemon's `GET /` with the single-use ticket,
/// which the daemon trades for a session cookie, plus the page's links. Once
/// the ticket is used or expired the URL grants nothing, so it can be printed.
fn dashboard_url(video: &daemons::Endpoint, ticket: &str, links: &DashboardLinks) -> String {
    let mut params = vec![format!("ticket={}", daemons::query_escape(ticket))];
    params.push(
        if links.serial {
            "serial=proxy"
        } else {
            "serial=none"
        }
        .to_string(),
    );
    if let Some(i) = links.interface {
        params.push(format!("interface={}", daemons::query_escape(i)));
    }
    if links.hid {
        params.push("hid=proxy".to_string());
    }
    format!("{}/?{}", video.base_url(), params.join("&"))
}

/// `video show`'s daemon line: the token-free address, plus whatever
/// `stale_note` had to say.
///
/// Its own function so a test can execute it. The token belongs nowhere in
/// here — an agent driving a target runs `video show` constantly and every
/// line of it lands in the transcript (#196) — and a rendering this small is
/// exactly the kind that gets reverted by a one-word edit with the suite still
/// green.
fn video_show_daemon_line(url: &str, stale: &str) -> String {
    format!("daemon\trunning at {url}{stale}")
}

/// `console`'s output switch (`--open`).
#[derive(Debug, Clone, Copy, Default)]
struct ConsoleView {
    open: bool,
}

/// Whether this process runs inside an SSH session, judged from the variables
/// sshd sets. `get` is the environment lookup, so a test can supply one.
///
/// A browser launched here would open on the control host's display (or fail
/// there), not in front of the person who typed the command — they are on the
/// far end of the SSH connection.
fn in_ssh_session(get: impl Fn(&str) -> Option<String>) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|k| get(k).is_some_and(|v| !v.is_empty()))
}

/// This machine's name as `hostname` reports it, for the `ssh -L` hint.
fn local_hostname() -> Option<String> {
    let out = std::process::Command::new("hostname").output().ok()?;
    let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !name.is_empty()).then_some(name)
}

/// The command that makes the dashboard reachable from the SSH client's own
/// machine: one `-L` per port the dashboard URL names (one, now that the video
/// daemon proxies the others), forwarded to the same port number so the URL
/// works unchanged. The daemon accepts only a loopback `Host` and `Origin`,
/// which `127.0.0.1:<port>` on the far end of a tunnel satisfies.
fn ssh_forward_hint(host: &str, ports: &[u16]) -> String {
    let forwards: Vec<String> = ports
        .iter()
        .map(|p| format!("-L {p}:127.0.0.1:{p}"))
        .collect();
    format!(
        "Running over SSH, so no browser was opened here. To view the dashboard \
         from your own machine, run this there and keep it running:\n  \
         ssh -N {} {host}",
        forwards.join(" ")
    )
}

/// How long the printed link stays good, for the reader.
fn ticket_lifetime(expires_in: u64) -> String {
    match expires_in {
        0 => "a short time".to_string(),
        s if s % 60 == 0 => format!("{} minute{}", s / 60, if s == 60 { "" } else { "s" }),
        s => format!("{s} seconds"),
    }
}

/// What `console` prints. The URL carries only a single-use ticket, so it is
/// printed in every case (#293): once the browser has used it, or once it has
/// expired, it opens nothing.
fn console_message(opened: bool, over_ssh: Option<&str>, url: &str, expires_in: u64) -> String {
    let life = ticket_lifetime(expires_in);
    match (opened, over_ssh) {
        (true, _) => format!("Opened the dashboard in the browser: {url}"),
        (false, Some(hint)) => {
            format!("{hint}\nThen open this link (single use; it expires in {life}):\n{url}")
        }
        (false, None) => format!(
            "Could not launch a browser. Open this link yourself (single use; it \
             expires in {life}):\n{url}"
        ),
    }
}

/// Hand the dashboard to the reader: a browser here, unless this is an SSH
/// session (or the launch fails), in which case the `ssh -L` hint and the
/// link. Rerunning `console` mints a fresh link.
fn show_console(url: &str, expires_in: u64, ports: &[u16], view: ConsoleView) {
    let over_ssh = !view.open && in_ssh_session(|k| std::env::var(k).ok());
    if !over_ssh {
        let opened = open_in_browser(url);
        println!("{}", console_message(opened, None, url, expires_in));
        return;
    }
    let host = local_hostname().unwrap_or_else(|| "<control-host>".to_string());
    let hint = ssh_forward_hint(&host, ports);
    println!("{}", console_message(false, Some(&hint), url, expires_in));
}

/// Hand `url` to the OS opener. Returns whether the opener could be launched
/// at all — false on a headless host, in a container, or anywhere `xdg-open`
/// is not installed.
///
/// The caller has to know, to say whether the printed link was already
/// handed to a browser or is waiting for the reader. A successful spawn is not proof a window
/// appeared (the opener may still fail asynchronously), but it distinguishes
/// "no opener here" from "handed off", which is the case that strands people.
fn open_in_browser(url: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

/// Where `console` runs, and whether it has a serial leg. A target with no
/// serial channel is still a console (#223): the dashboard shows the screen
/// and, with a hid channel, takes input; only the terminal pane is absent.
/// With serial, both channels must share a host, because the page is served
/// by the video daemon and reaches serialcap over loopback.
fn console_host(rt: &model::ResolvedTarget, interface: Option<&str>) -> Result<(String, bool)> {
    let has_serial = rt
        .channels
        .iter()
        .any(|c| c.kind == model::ChannelKind::Serial);
    let video_host = model::channel_host(rt, model::ChannelKind::Video, None)?;
    if !has_serial {
        if interface.is_some() {
            // Names an interface the target cannot have; channel_host words it.
            model::channel_host(rt, model::ChannelKind::Serial, interface)?;
        }
        return Ok((video_host, false));
    }
    let serial_host = model::channel_host(rt, model::ChannelKind::Serial, interface)?;
    if serial_host != video_host {
        bail!(
            "console needs the serial and video channels on one host; \
             serial is on '{serial_host}', video on '{video_host}'"
        );
    }
    Ok((serial_host, true))
}

/// The combined dashboard is a composite command: it needs the video channel
/// and, when the target has one, the serial channel co-located on one host.
/// Locally it ensures the daemons; remotely it starts them over SSH and holds
/// tunnels to them.
fn cmd_console(
    lab_flag: Option<&str>,
    target: Option<&str>,
    interface: Option<&str>,
    view: ConsoleView,
) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    let rt = lab
        .resolved_target(&target)
        .ok_or_else(|| error::target_not_found(&target))?;
    let (host_name, has_serial) = console_host(&rt, interface)?;
    let host = lab.host(&host_name);
    if !host.is_local(&host_name) {
        return remote_console(&lab, &target, &host_name, interface, has_serial, view);
    }

    // Local: ensure both daemons (OS-assigned ports; discovery finds them).
    if video::daemon(&target).is_none() {
        let v = local_video(&lab, &target)?;
        let device = v.device.clone().ok_or_else(|| {
            error::channel_missing(
                &target,
                "video",
                format!("video channel for '{target}' has no device set"),
            )
        })?;
        let hid_input = ensure_video_source(&lab, &target, &device)?;
        eprintln!("Starting video daemon…");
        let mut child = video::start_daemon(
            &device,
            model::fixed_port(v.port),
            &target,
            v.ocr_mode.as_deref(),
            v.change_threshold,
            hid_input.as_deref(),
        )?;
        daemons::wait_for_daemon(
            video::DAEMON,
            Some(&target),
            std::time::Duration::from_secs(5),
        )
        .ok_or_else(|| {
            daemons::start_failure(
                video::DAEMON,
                Some(&target),
                std::time::Duration::from_secs(5),
                Some(&mut child),
            )
        })?;
    }
    if has_serial && serial::daemon(&target).is_none() {
        let serials = local_serials(&lab, &target)?;
        if serials.is_empty() {
            return Err(error::channel_missing(
                &target,
                "serial",
                format!("no serial interfaces configured for '{target}' (panio serial add ...)"),
            )
            .into());
        }
        eprintln!("Starting serial daemon…");
        let port = lab
            .targets
            .get(&target)
            .map_or(0, model::Target::serial_port);
        let mut child = serial::start_daemon(&serials, port, &target)?;
        daemons::wait_for_daemon(
            serial::DAEMON,
            Some(&target),
            std::time::Duration::from_secs(5),
        )
        .ok_or_else(|| {
            daemons::start_failure(
                serial::DAEMON,
                Some(&target),
                std::time::Duration::from_secs(5),
                Some(&mut child),
            )
        })?;
    }
    // Optional KVM leg: if the target has a local hid channel, ensure its
    // daemon; the page reaches it through the video daemon (?hid=proxy).
    // Absent/remote hid channels just leave the console without input
    // injection.
    let hid = ensure_hid_daemon_local(&lab, &target).unwrap_or_else(|e| {
        eprintln!("hid (KVM) disabled: {e}");
        None
    });

    // The page reaches serialcap and the hid daemon through the video
    // daemon's proxy, so it needs only a ticket for the video daemon.
    let video = video::daemon(&target).ok_or_else(|| {
        error::daemon_down(
            video::DAEMON,
            format!("video daemon for '{target}' is not running"),
        )
        .target(&target)
    })?;
    let ticket = mint_ticket(&target, "", &video)?;
    let (links, warnings) = console_links(&target, &ticket, has_serial, interface, hid.is_some());
    for w in warnings {
        eprintln!("{w}");
    }
    let url = dashboard_url(&video, &ticket.ticket, &links);
    show_console(&url, ticket.expires_in, &[video.port], view);
    // The page's use never runs a panio command, so a lease holder stays in
    // the foreground and keeps the lease alive in-process, like the remote
    // console. Without a token nothing changes: the command returns now.
    if lease::caller_token().is_some() {
        match lease::held_idle_secs(&target) {
            Some(idle) => {
                let (lab, t) = (lab.clone(), target.clone());
                // Poll the lease state often (a cheap local read) so the
                // console leaves promptly when the lease ends; touch it only
                // at the keepalive interval.
                let every = keepalive_interval(idle);
                let mut last_touch = std::time::Instant::now();
                let keepalive = Keepalive::spawn(
                    LOCAL_LEASE_POLL,
                    move || {
                        let touch = last_touch.elapsed() >= every;
                        if touch {
                            last_touch = std::time::Instant::now();
                        }
                        match lease::keepalive_tick(&lab, &t, touch) {
                            lease::Poll::Holds => Tick::Ok,
                            lease::Poll::Lost(m) => Tick::Lost(m),
                            lease::Poll::Unreadable(m) => Tick::Fail(m),
                        }
                    },
                    OnRepeat::Exit,
                );
                println!("Keeping the lease on '{target}' alive. Press Ctrl-C to close.");
                return Err(keepalive.wait(&target));
            }
            None => eprintln!(
                "note: the lease on '{target}' will not be kept alive by this console \
                 (PANIO_LEASE is not the holder's); {DASHBOARD_IDLE_NOTE}"
            ),
        }
    }
    Ok(())
}

/// A remote leg's non-zero exit as a typed error, so a refusal such as
/// `target_leased` (23) keeps its exit code on the dev machine.
fn remote_failure(status: i32, target: &str, message: String) -> anyhow::Error {
    let kind = error::Kind::from_exit_code(status).unwrap_or(error::Kind::Internal);
    error::PanioError::new(kind, message).target(target).into()
}

/// Said when a command hands the user a dashboard that panio then stops
/// watching: its use does not count as lease activity.
const DASHBOARD_IDLE_NOTE: &str = "the lease's idle timer is not refreshed by dashboard use; \
     run `panio lease renew` or keep a panio command going";

/// How often a local console looks at its lease.
const LOCAL_LEASE_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// How often a remote console refreshes the lease: half the idle timeout, at
/// most every 5 minutes, and never faster than every 10 seconds.
fn keepalive_interval(idle_secs: u64) -> std::time::Duration {
    std::time::Duration::from_secs((idle_secs / 2).clamp(10, 300))
}

/// What one keepalive tick found.
enum Tick {
    /// The lease is still the caller's (and was refreshed if due).
    Ok,
    /// Clearly not the caller's any more: the reason.
    Lost(String),
    /// Could not tell (a network blip, an unreadable record): the cause.
    Fail(String),
}

/// What to do about repeated [`Tick::Fail`]s.
#[derive(Clone, Copy)]
enum OnRepeat {
    /// Keep going and warn that the lease may idle out (a remote console: the
    /// lease itself is fine, the link is not).
    Warn,
    /// Give up with an honest error (a local console that cannot read its own
    /// lease record).
    Exit,
}

/// Consecutive failed ticks before [`OnRepeat`] applies.
const KEEPALIVE_MAX_FAILS: u32 = 3;

/// Why a console's keepalive ended it.
#[derive(Debug, PartialEq, Eq)]
enum ConsoleExit {
    Lost(String),
    Unreadable(String),
}

/// The error a console returns when its keepalive ended it. Returned rather
/// than exiting the process, so the console's tunnels are dropped (killed).
fn console_exit_error(target: &str, why: ConsoleExit) -> anyhow::Error {
    match why {
        ConsoleExit::Lost(m) => error::target_leased(
            target,
            format!("the console no longer holds the lease on '{target}': {m}"),
        )
        .into(),
        ConsoleExit::Unreadable(m) => error::PanioError::new(
            error::Kind::Internal,
            format!("the console could not read its lease on '{target}' ({m}); exiting"),
        )
        .target(target)
        .into(),
    }
}

/// A background thread that ticks every `interval` until dropped and reports
/// the one thing that ends a console: the lease is lost, or cannot be read.
struct Keepalive {
    stop: Option<std::sync::mpsc::Sender<()>>,
    ended: std::sync::mpsc::Receiver<ConsoleExit>,
}

impl Keepalive {
    fn spawn(
        interval: std::time::Duration,
        mut touch: impl FnMut() -> Tick + Send + 'static,
        repeat: OnRepeat,
    ) -> Keepalive {
        let (stop, rx) = std::sync::mpsc::channel::<()>();
        let (tx, ended) = std::sync::mpsc::channel::<ConsoleExit>();
        std::thread::spawn(move || {
            let mut fails = 0u32;
            // A timeout is the tick; a message or a dropped sender is the stop.
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(interval) {
                match touch() {
                    Tick::Ok => fails = 0,
                    Tick::Lost(m) => {
                        let _ = tx.send(ConsoleExit::Lost(m));
                        break;
                    }
                    Tick::Fail(m) => {
                        fails += 1;
                        if matches!(repeat, OnRepeat::Exit) && fails >= KEEPALIVE_MAX_FAILS {
                            let _ = tx.send(ConsoleExit::Unreadable(m));
                            break;
                        }
                        eprintln!("warning: could not refresh the lease ({m}); will retry");
                        if fails == KEEPALIVE_MAX_FAILS {
                            eprintln!(
                                "warning: {fails} lease refreshes in a row failed; the lease \
                                 may idle out (it has not been reported lost)"
                            );
                        }
                    }
                }
            }
        });
        Keepalive {
            stop: Some(stop),
            ended,
        }
    }

    /// Block until the keepalive ends the console; the error to return.
    fn wait(&self, target: &str) -> anyhow::Error {
        let why = self.ended.recv().unwrap_or_else(|_| {
            ConsoleExit::Unreadable("the keepalive thread stopped".to_string())
        });
        console_exit_error(target, why)
    }
}

impl Drop for Keepalive {
    fn drop(&mut self) {
        // Dropping the sender wakes the thread out of its wait.
        self.stop.take();
    }
}

/// One keepalive read on the control host: `video show` as a holder read.
fn remote_touch(lab: &Lab, target: &str, host_name: &str) -> Tick {
    match dispatch::run_subcommand(lab, target, host_name, &["video", "show", target]) {
        Ok(out) => classify_remote_read(out.status, &out.stderr),
        Err(e) => Tick::Fail(format!("{e:#}")),
    }
}

/// [`remote_touch`]'s verdict on a finished read. Only the lease check's own
/// answer is a loss: exit 23, or a `warning:` that is one of its messages (a
/// read by a non-holder exits 0 with one). Any other failure (ssh exit 255, a
/// timeout) says nothing about the lease and is retried.
fn classify_remote_read(status: i32, stderr: &str) -> Tick {
    let loss = stderr
        .lines()
        .filter_map(|l| l.trim().strip_prefix("warning:"))
        .map(str::trim)
        .find(|w| lease::is_lease_loss_message(w));
    if let Some(w) = loss {
        return Tick::Lost(w.to_string());
    }
    let text = stderr.trim();
    match status {
        0 => Tick::Ok,
        s if s == error::Kind::TargetLeased.exit_code() => Tick::Lost(if text.is_empty() {
            "refused by the lease check".to_string()
        } else {
            text.to_string()
        }),
        s => Tick::Fail(if text.is_empty() {
            format!("exit {s}")
        } else {
            text.to_string()
        }),
    }
}

/// Keep the caller's lease alive while a remote console runs: one holder read
/// every [`keepalive_interval`]. Nothing starts without a token or when the
/// target is not leased; if the lease cannot be confirmed as the caller's, one
/// line on stderr says it will not be kept alive.
fn lease_keepalive(lab: &Lab, target: &str, host_name: &str) -> Option<Keepalive> {
    lease::caller_token()?;
    let not_kept = |why: &str| {
        eprintln!("note: the lease on '{target}' will not be kept alive by this console ({why})");
    };
    let row = dispatch::run_subcommand(
        lab,
        target,
        host_name,
        &["lease", "status", "--json", "-t", target],
    )
    .map_err(|e| format!("{e:#}"))
    .and_then(|out| {
        if out.status != 0 {
            return Err(format!("lease status exited {}", out.status));
        }
        serde_json::from_str::<lease_cmd::StatusRow>(out.stdout.trim())
            .map_err(|e| format!("unreadable lease status: {e}"))
    });
    let row = match row {
        Ok(r) => r,
        Err(why) => {
            not_kept(&why);
            return None;
        }
    };
    if row.held != Some(true) {
        return None;
    }
    match remote_touch(lab, target, host_name) {
        Tick::Ok => {}
        Tick::Lost(why) | Tick::Fail(why) => {
            not_kept(&why);
            return None;
        }
    }
    let interval = keepalive_interval(row.idle_secs.unwrap_or(lease::DEFAULT_IDLE));
    let (lab, target, host_name) = (lab.clone(), target.to_string(), host_name.to_string());
    Some(Keepalive::spawn(
        interval,
        move || remote_touch(&lab, &target, &host_name),
        OnRepeat::Warn,
    ))
}

fn remote_console(
    lab: &Lab,
    target: &str,
    host_name: &str,
    interface: Option<&str>,
    has_serial: bool,
    view: ConsoleView,
) -> Result<()> {
    let host = lab.host(host_name);
    eprintln!("Starting daemons on {host_name}…");
    let mut subs = vec![["video", "watch"]];
    if has_serial {
        subs.push(["serial", "watch"]);
    }
    for sub in subs {
        let out = dispatch::run_subcommand(lab, target, host_name, &[sub[0], sub[1], target])?;
        if out.status != 0 {
            let msg = if out.stderr.trim().is_empty() {
                out.stdout.trim().to_string()
            } else {
                out.stderr.trim().to_string()
            };
            return Err(remote_failure(
                out.status,
                target,
                format!(
                    "failed to start '{} {}' on {host_name}: {msg}",
                    sub[0], sub[1]
                ),
            ));
        }
    }
    let video =
        dispatch::remote_daemon_endpoint(&host, &daemons::runtime_rel("hdmicap", Some(target)))
            .ok_or_else(|| anyhow!("could not read the hdmicap daemon port on {host_name}"))?;
    // One tunnel, to the video daemon: the page reaches serialcap and the
    // hid daemon through its proxy (#293), over loopback on the host.
    let fwd_video = ssh::forward(&host, video.port)?;
    let video = daemons::Endpoint {
        port: fwd_video.local_port,
        ..video
    };

    // Optional KVM leg: start the hid daemon on the host if its channel lives
    // there too. A KVM-less console still works.
    let hid_on_host = lab
        .resolved_target(target)
        .map(|rt| model::channel_host(&rt, model::ChannelKind::Hid, None).ok())
        .unwrap_or(None)
        .as_deref()
        == Some(host_name)
        && lab
            .targets
            .get(target)
            .and_then(|t| t.hid.as_ref())
            .is_some();
    let has_hid = if hid_on_host {
        match dispatch::run_subcommand(lab, target, host_name, &["hid", "serve", target]) {
            Ok(out) if out.status == error::Kind::TargetLeased.exit_code() => {
                return Err(remote_failure(
                    out.status,
                    target,
                    out.stderr.trim().to_string(),
                ));
            }
            Ok(out) if out.status == 0 => true,
            _ => {
                eprintln!("hid (KVM) disabled: could not start the hid daemon on {host_name}");
                false
            }
        }
    } else {
        false
    };

    let ticket = mint_ticket(target, &format!(" on {host_name}"), &video)?;
    let (links, warnings) = console_links(target, &ticket, has_serial, interface, has_hid);
    for w in warnings {
        eprintln!("{w}");
    }
    let url = dashboard_url(&video, &ticket.ticket, &links);
    show_console(&url, ticket.expires_in, &[fwd_video.local_port], view);
    // Dashboard input goes straight to the daemons and never touches panio on
    // the host, so without this the lease would idle out under an active user.
    let keepalive = lease_keepalive(lab, target, host_name);
    println!("Tunnels to {host_name} open. Press Ctrl-C to close.");
    match keepalive {
        // Returning (rather than exiting) drops the tunnels, which kills them.
        Some(k) => Err(k.wait(target)),
        None => loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        },
    }
}

// ── power runtime bodies ────────────────────────────────────────────────────

/// True when a channel whose optional `host` field defaults to `default_host`
/// resolves to *this* machine. Uses the same self-identification the dispatch
/// layer does ([`model::Host::is_local`] — the `local` sentinel or a matching
/// FQDN), so a host that is local by FQDN is recognized here too. Comparing the
/// host name against the bare `local` sentinel instead would reject it.
fn channel_is_local(lab: &Lab, channel_host: Option<&str>, default_host: &str) -> bool {
    let name = channel_host.unwrap_or(default_host);
    lab.host(name).is_local(name)
}

/// The target's power channel as visible on *this* host.
fn local_power(lab: &Lab, target: &str) -> Result<model::PowerChannel> {
    let t = lab
        .targets
        .get(target)
        .ok_or_else(|| error::target_not_found(target))?;
    let dh = t.default_host().to_string();
    let p = t.power.clone().ok_or_else(|| {
        error::channel_missing(
            target,
            "power",
            format!("target '{target}' has no power channel (panio power set -t {target} ...)"),
        )
    })?;
    if !channel_is_local(lab, p.host.as_deref(), &dh) {
        return Err(error::channel_missing(
            target,
            "power",
            format!("power channel for '{target}' is not on this host"),
        )
        .into());
    }
    Ok(p)
}

/// `--level`, normalized: `None` for the default level, whether spelled by
/// omitting the flag or as `--level default`.
fn named_level(level: Option<&str>) -> Option<&str> {
    level.filter(|l| *l != model::DEFAULT_POWER_LEVEL)
}

/// `" at level 'NAME'"` for a named level, empty for the default one, so the
/// default level's messages read exactly as before levels existed.
fn level_suffix(level: Option<&str>) -> String {
    match level {
        Some(l) => format!(" at level '{l}'"),
        None => String::new(),
    }
}

/// The hooks of `level` (see [`named_level`]) on the target's power channel
/// as visible on *this* host. An unknown level is `not_configured`, listing
/// the levels the target does have.
fn local_power_level(lab: &Lab, target: &str, level: Option<&str>) -> Result<model::PowerLevel> {
    let p = local_power(lab, target)?;
    p.level(level).ok_or_else(|| {
        let name = level.unwrap_or_default();
        let have: Vec<&str> = p.levels.keys().map(String::as_str).collect();
        error::channel_missing(
            target,
            "power",
            format!(
                "target '{target}' has no power level '{name}' (have: {}; \
                 panio power set -t {target} --level {name} --cycle-cmd ...)",
                if have.is_empty() {
                    "none".to_string()
                } else {
                    have.join(", ")
                }
            ),
        )
        .into()
    })
}

/// `not_configured` for a power verb whose hook `key` (set with `--flag`) the
/// chosen level lacks. A named level never borrows the default level's hook,
/// so the message names the level and how to give it one.
fn missing_power_hook(target: &str, level: Option<&str>, key: &str, flag: &str) -> anyhow::Error {
    let msg = match level {
        None => format!(
            "no {key} configured for '{target}' \
             (panio power set -t {target} --{flag} /path/to/script)"
        ),
        Some(l) => format!(
            "no {key} configured for '{target}' power level '{l}' \
             (panio power set -t {target} --level {l} --{flag} /path/to/script)"
        ),
    };
    error::channel_missing(target, "power", msg).into()
}

/// State/runtime-dir env pairs for an opaque hook command (named after the
/// hook's program basename); empty when underivable.
fn hook_envs(cmd: &str) -> Vec<(&'static str, std::path::PathBuf)> {
    daemons::hook_helper_name(cmd)
        .map(|n| daemons::helper_env(&n, None))
        .unwrap_or_default()
}

/// Run an opaque shell hook via `sh -c`, propagating its exit code. The
/// libexec dir is prepended to PATH so lab files can name helpers bare, and
/// the helper state/runtime dirs ride along as env vars.
/// `label` is a human-readable description shown in the progress message.
///
/// Holds the target's hook lock, shared with the action hooks: both often
/// drive the same exclusive device ([`actions`]).
fn run_power_hook(
    mutation: &power::Mutation,
    cmd: &str,
    label: &str,
    target: &str,
    level: Option<&str>,
) -> Result<()> {
    eprintln!("{label} '{target}'{} via {cmd}", level_suffix(level));
    let (lock_key, lock_value) = mutation.lock().env();
    let (mutation_key, mutation_value) = mutation.env();
    let mut child = platform::shell_command(cmd)
        .env("PATH", daemons::hook_path())
        .envs(hook_envs(cmd))
        .env(lock_key, lock_value)
        .env(mutation_key, mutation_value)
        .spawn()
        .map_err(|e| mutation.known_failure(e.into()))?;
    let status = child.wait().map_err(|e| mutation.uncertain(e.into()))?;
    if status.success() {
        return Ok(());
    }
    let failure = error::hook_failed(
        status,
        format!(
            "{label} script{} exited with code {}",
            level_suffix(level),
            error::shell_code(status)
        ),
    )
    .target(target)
    .channel("power")
    .into();
    if actions::conclusive_hook_exit(status.code()) {
        Err(mutation.known_failure(failure))
    } else {
        Err(mutation.uncertain(failure))
    }
}

/// Forward a successful state hook's stderr as diagnostics. Best-effort:
/// a failed write (closed pipe, full device) must not turn a successful
/// hook into a failure or hide its stdout verdict.
fn forward_state_hook_stderr<W: std::io::Write>(out: &mut W, bytes: &[u8]) {
    let _ = out.write_all(bytes);
}

/// Run a power channel's `state_cmd` and read its verdict: `true` for on,
/// `false` for off, from the first whitespace-delimited token of its stdout
/// (case-insensitive). A failing command is `hook_failed`; any other first
/// token is an error naming what came back.
fn read_state_cmd(cmd: &str, target: &str) -> Result<bool> {
    let lock = actions::hook_lock(target, actions::LOCK_WAIT)?;
    read_state_cmd_locked(&lock, cmd, target)
}

fn read_state_cmd_locked(lock: &actions::HookLock, cmd: &str, target: &str) -> Result<bool> {
    let (k, v) = lock.env();
    let out = platform::shell_command(cmd)
        .env("PATH", daemons::hook_path())
        .envs(hook_envs(cmd))
        .env(k, v)
        .env_remove(power::MUTATION_ENV)
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(error::hook_failed(
            out.status,
            format!(
                "state_cmd '{cmd}' exited with code {} — stdout: {stdout} stderr: {stderr}",
                error::shell_code(out.status)
            ),
        )
        .target(target)
        .channel("power")
        .into());
    }
    // Successful hooks can still warn (for example, about insecure AMT HTTP).
    // Keep those diagnostics separate from the state verdict on stdout.
    forward_state_hook_stderr(&mut std::io::stderr().lock(), &out.stderr);
    let text = String::from_utf8_lossy(&out.stdout);
    let token = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match token.as_str() {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => bail!("state_cmd '{cmd}' output did not begin with 'on' or 'off' — got: {text}"),
    }
}

/// Run a power channel's `meter_cmd` and read its JSON line (see `meter.rs`).
/// A failing command is `hook_failed`; stdout outside the contract is
/// `helper_failed` (exit 101), quoting what came back. The reading never
/// switches anything, so no mutation marker rides along.
fn read_meter_cmd(cmd: &str, target: &str) -> Result<meter::MeterReading> {
    let lock = actions::hook_lock(target, actions::LOCK_WAIT)?;
    let (k, v) = lock.env();
    let out = platform::shell_command(cmd)
        .env("PATH", daemons::hook_path())
        .envs(hook_envs(cmd))
        .env(k, v)
        .env_remove(power::MUTATION_ENV)
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(error::hook_failed(
            out.status,
            format!(
                "meter_cmd '{cmd}' exited with code {} — stdout: {stdout} stderr: {stderr}",
                error::shell_code(out.status)
            ),
        )
        .target(target)
        .channel("power")
        .into());
    }
    forward_state_hook_stderr(&mut std::io::stderr().lock(), &out.stderr);
    meter::parse_meter_output(&String::from_utf8_lossy(&out.stdout)).map_err(|msg| {
        error::PanioError::new(error::Kind::HelperFailed, msg)
            .target(target)
            .channel("power")
            .into()
    })
}

fn cmd_power_meter(lab_flag: Option<&str>, target: Option<&str>, json: bool) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Power,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let cmd = local_power(&lab, &target)?
        .meter_cmd
        .ok_or_else(|| missing_power_hook(&target, None, "meter_cmd", "meter-cmd"))?;
    let reading = read_meter_cmd(&cmd, &target)?;
    if json {
        println!("{}", meter::json_line(&target, &reading));
    } else {
        println!("{}", meter::human_line(&reading));
    }
    Ok(())
}

/// How often `power-cycle` re-reads `state_cmd` while waiting for power to
/// come back, and how long it waits in all.
const POWER_CYCLE_POLL: std::time::Duration = std::time::Duration::from_millis(500);
const POWER_CYCLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Call `is_on` every `poll` until it returns true, for at most `deadline`
/// (always at least once). Ok(true) when power came back, Ok(false) at the
/// deadline; an error from `is_on` ends the wait at once.
fn wait_for_power_on(
    mut is_on: impl FnMut() -> Result<bool>,
    poll: std::time::Duration,
    deadline: std::time::Duration,
) -> Result<bool> {
    let start = std::time::Instant::now();
    loop {
        if is_on()? {
            return Ok(true);
        }
        if start.elapsed() + poll > deadline {
            return Ok(false);
        }
        std::thread::sleep(poll);
    }
}

fn cmd_power_cycle(
    lab_flag: Option<&str>,
    target: Option<&str>,
    level: Option<&str>,
) -> Result<()> {
    let level = named_level(level);
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Power,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let p = local_power_level(&lab, &target, level)?;
    let cmd = p
        .cycle_cmd
        .ok_or_else(|| missing_power_hook(&target, level, "cycle_cmd", "cycle-cmd"))?;
    let sfx = level_suffix(level);
    let mutation = power::Mutation::begin(&target, &format!("power-cycle{sfx}"))?;
    run_power_hook(&mutation, &cmd, "Power cycling", &target, level)?;
    // A cycle_cmd may return before the cycle ends: a relay board that
    // accepts "cycle" and times the off period itself (#259). With a
    // state_cmd, "complete" means power is back on; without one, panio
    // cannot tell, so it says only that the hook finished. A named level
    // confirms with its own state_cmd only, never the default level's.
    let Some(state_cmd) = p.state_cmd else {
        // The hook owns the entire transition when it supplies no state check.
        mutation.finish()?;
        println!("Power cycle requested{sfx} (cycle_cmd exited 0; no state_cmd to confirm power).");
        return Ok(());
    };
    confirm_power_on(
        mutation.lock(),
        &state_cmd,
        &target,
        level,
        POWER_CYCLE_POLL,
        POWER_CYCLE_DEADLINE,
    )
    .map_err(|e| mutation.uncertain(e))?;
    mutation.finish()?;
    println!("Power cycle complete{sfx} (power is back on).");
    Ok(())
}

/// Wait for `state_cmd` to report `target` on; `timeout` (exit 22, outcome
/// unknown) when it still reports off at `deadline`.
fn confirm_power_on(
    lock: &actions::HookLock,
    state_cmd: &str,
    target: &str,
    level: Option<&str>,
    poll: std::time::Duration,
    deadline: std::time::Duration,
) -> Result<()> {
    if wait_for_power_on(
        || read_state_cmd_locked(lock, state_cmd, target),
        poll,
        deadline,
    )? {
        return Ok(());
    }
    Err(error::PanioError::new(
        error::Kind::Timeout,
        format!(
            "cycle_cmd exited 0, but state_cmd still reports '{target}' off{} after {} ms",
            level_suffix(level),
            deadline.as_millis()
        ),
    )
    .target(target)
    .channel("power")
    .into())
}

fn cmd_power_on(lab_flag: Option<&str>, target: Option<&str>, level: Option<&str>) -> Result<()> {
    let level = named_level(level);
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Power,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let p = local_power_level(&lab, &target, level)?;
    let cmd = p
        .on_cmd
        .ok_or_else(|| missing_power_hook(&target, level, "on_cmd", "on-cmd"))?;
    let mutation = power::Mutation::begin(&target, &format!("power on{}", level_suffix(level)))?;
    run_power_hook(&mutation, &cmd, "Powering on", &target, level)?;
    mutation.finish()?;
    println!("Power on complete{}.", level_suffix(level));
    Ok(())
}

fn cmd_power_off(lab_flag: Option<&str>, target: Option<&str>, level: Option<&str>) -> Result<()> {
    let level = named_level(level);
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Power,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let p = local_power_level(&lab, &target, level)?;
    let cmd = p
        .off_cmd
        .ok_or_else(|| missing_power_hook(&target, level, "off_cmd", "off-cmd"))?;
    let mutation = power::Mutation::begin(&target, &format!("power off{}", level_suffix(level)))?;
    run_power_hook(&mutation, &cmd, "Powering off", &target, level)?;
    mutation.finish()?;
    println!("Power off complete{}.", level_suffix(level));
    Ok(())
}

fn cmd_power_state(
    lab_flag: Option<&str>,
    target: Option<&str>,
    level: Option<&str>,
) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Power,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    match level {
        // `--level default`: the default level alone, exactly as before levels.
        Some(model::DEFAULT_POWER_LEVEL) => {}
        Some(l) => {
            let p = local_power_level(&lab, &target, Some(l))?;
            let cmd = p
                .state_cmd
                .ok_or_else(|| missing_power_hook(&target, Some(l), "state_cmd", "state-cmd"))?;
            let on = read_state_cmd(&cmd, &target)?;
            println!("{}", power_state_line(&target, Some(l), Ok(on)));
            return Ok(());
        }
        None if !local_power(&lab, &target)?.levels.is_empty() => {
            return power_state_all_levels(&lab, &target);
        }
        None => {}
    }
    let state = if local_power_is_on(&lab, &target)? {
        "ON"
    } else {
        "OFF"
    };
    println!("Power {state}  ({target})");
    Ok(())
}

/// What one level's state read came to, for [`power_state_line`].
#[derive(Debug)]
enum LevelState {
    /// The level has no way to read state (no `state_cmd`, and for the
    /// default level no sense signal either).
    Unconfigured,
    /// Reading it failed; the error is reported after every line.
    Failed,
}

/// One line of `power-state`: `Power ON  (pi5)` for the default level,
/// `Power OFF  (pi5, level hard)` for a named one, and `Power UNKNOWN …`
/// with the reason when the level cannot be read. Every line starts with
/// `Power <VERDICT>`, so readers that take the first line still work.
fn power_state_line(target: &str, level: Option<&str>, state: Result<bool, LevelState>) -> String {
    let at = match level {
        Some(l) => format!("{target}, level {l}"),
        None => target.to_string(),
    };
    match state {
        Ok(true) => format!("Power ON  ({at})"),
        Ok(false) => format!("Power OFF  ({at})"),
        Err(LevelState::Unconfigured) => format!("Power UNKNOWN  ({at}: no state_cmd)"),
        Err(LevelState::Failed) => format!("Power UNKNOWN  ({at}: state read failed)"),
    }
}

/// `power-state` without `--level` on a target with named levels: one line
/// per level, the default level first (the line the dashboard and the
/// `requires_power` check read). A level without a state source is reported
/// as such, not as an error; a failed read is reported in its line and its
/// error returned after every line is printed. When no level can be read at
/// all, the default level's error is returned, as without levels.
fn power_state_all_levels(lab: &Lab, target: &str) -> Result<()> {
    let p = local_power(lab, target)?;
    let default_readable = p.state_cmd.is_some() || p.serial_interface.is_some();
    if !default_readable && p.levels.values().all(|l| l.state_cmd.is_none()) {
        local_power_is_on(lab, target)?;
    }
    let mut first_err: Option<anyhow::Error> = None;
    let mut report = |level: Option<&str>, read: Option<Result<bool>>| {
        let state = match read {
            None => Err(LevelState::Unconfigured),
            Some(Ok(on)) => Ok(on),
            Some(Err(e)) => {
                first_err.get_or_insert(e);
                Err(LevelState::Failed)
            }
        };
        println!("{}", power_state_line(target, level, state));
    };
    report(
        None,
        default_readable.then(|| local_power_is_on(lab, target)),
    );
    for (name, l) in &p.levels {
        report(
            Some(name),
            l.state_cmd.as_deref().map(|c| read_state_cmd(c, target)),
        );
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Read the target's power state on *this* host: `state_cmd` when configured,
/// else the serial sense signal. The body of `power-state`, shared with the
/// `requires_power` check of `action run`.
fn local_power_is_on(lab: &Lab, target: &str) -> Result<bool> {
    let lock = actions::hook_lock(target, actions::LOCK_WAIT)?;
    local_power_is_on_locked(lab, target, &lock)
}

fn local_power_is_on_locked(lab: &Lab, target: &str, lock: &actions::HookLock) -> Result<bool> {
    let p = local_power(lab, target)?;
    if let Some(cmd) = &p.state_cmd {
        return read_state_cmd_locked(lock, cmd, target);
    }
    let si = p.serial_interface.as_deref().ok_or_else(|| {
        error::channel_missing(
            target,
            "power",
            format!(
                "no power serial_interface configured for '{target}' \
             (panio power set -t {target} --serial-interface <name>)"
            ),
        )
    })?;
    let daemon = serial::daemon(target).ok_or_else(|| {
        error::daemon_down(
            serial::DAEMON,
            "serialcap daemon not running — start it with `panio serial watch`",
        )
        .target(target)
    })?;
    match power::read_power_state(&daemon, si) {
        Some(on) => Ok(on),
        None => bail!(
            "power state unknown — the sense signal may not be configured on '{si}' \
             (panio serial set {si} -t {target} --sense <cts|dsr|dcd|ri>)"
        ),
    }
}

// ── serial runtime bodies ───────────────────────────────────────────────────

/// The target's serial channels visible on *this* host (all of them when
/// running against a shipped slice, the local ones otherwise).
fn local_serials(lab: &Lab, target: &str) -> Result<Vec<model::SerialChannel>> {
    let t = lab
        .targets
        .get(target)
        .ok_or_else(|| error::target_not_found(target))?;
    let dh = t.default_host().to_string();
    Ok(t.serial
        .iter()
        .filter(|s| channel_is_local(lab, s.host.as_deref(), &dh))
        .cloned()
        .collect())
}

fn pick_serial<'a>(
    target: &str,
    serials: &'a [model::SerialChannel],
    name: Option<&str>,
) -> Result<&'a model::SerialChannel> {
    let have = || {
        serials
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match name {
        Some(n) => serials.iter().find(|s| s.name == n).ok_or_else(|| {
            error::channel_missing(
                target,
                "serial",
                format!("no serial interface '{n}' (have: {})", have()),
            )
            .into()
        }),
        None => match serials.len() {
            1 => Ok(&serials[0]),
            0 => Err(error::channel_missing(
                target,
                "serial",
                "no serial interfaces configured (panio serial add ...)".to_string(),
            )
            .into()),
            _ => Err(error::PanioError::new(
                error::Kind::Usage,
                format!(
                    "multiple serial interfaces ({}); specify one with -i",
                    have()
                ),
            )
            .target(target)
            .channel("serial")
            .into()),
        },
    }
}

/// Common preamble for serial runtime commands: resolve the target, dispatch
/// to the channel's host if remote, and return the local serial channels.
fn serial_runtime(
    lab_flag: Option<&str>,
    target: Option<&str>,
    interface: Option<&str>,
    mode: dispatch::Mode,
) -> Result<(String, Vec<model::SerialChannel>)> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) =
        dispatch::maybe_dispatch(&lab, &target, model::ChannelKind::Serial, interface, mode)?
    {
        std::process::exit(code);
    }
    let serials = local_serials(&lab, &target)?;
    Ok((target, serials))
}

fn cmd_serial_connect(
    lab_flag: Option<&str>,
    target: Option<&str>,
    interface: Option<&str>,
) -> Result<()> {
    let (target, serials) =
        serial_runtime(lab_flag, target, interface, dispatch::Mode::Interactive)?;
    let ch = pick_serial(&target, &serials, interface)?;
    serial::exec_tio(&ch.device, ch.baud)
}

fn cmd_serial_watch(lab_flag: Option<&str>, target: Option<&str>, port: u16) -> Result<()> {
    let (target, serials) = serial_runtime(lab_flag, target, None, dispatch::Mode::Reexec)?;
    if serials.is_empty() {
        return Err(error::channel_missing(
            &target,
            "serial",
            "no serial interfaces configured (panio serial add ...)".to_string(),
        )
        .into());
    }
    let mut replaced = None;
    if let Some(url) = serial::daemon_url(&target) {
        if daemons::binary_is_stale(serial::DAEMON, Some(&target)) == Some(true) {
            eprintln!("Serial daemon for '{target}' was built from an older binary; restarting…");
            replaced = stop_capture_daemon_and_wait(serial::DAEMON, &target)?;
        } else {
            println!("Serial daemon for '{target}' already running at {url}");
            return Ok(());
        }
    }
    // Nothing tracked is running. An orphan that outlived its discovery file
    // still holds the serial ports and the advisory lock, so a replacement
    // started over the top of it dies on the lock while every other command
    // keeps calling the channel stopped (#187).
    if replaced.is_none() {
        if let Some(orphan) = serial::untracked(&serials) {
            reap_untracked(&orphan, true)?;
        }
    }
    // `--port` wins; without it, the lab's fixed port (or OS-assigned).
    let port = if port != 0 {
        port
    } else {
        serials
            .iter()
            .filter_map(|s| s.port)
            .find(|p| *p != 0)
            .unwrap_or(0)
    };
    let mut child = serial::start_daemon(&serials, port, &target)?;
    let names: Vec<&str> = serials.iter().map(|s| s.name.as_str()).collect();
    eprintln!(
        "Starting serial daemon for '{target}' ({} interface(s): {})…",
        serials.len(),
        names.join(", ")
    );
    let url = wait_for_started_daemon(serial::DAEMON, Some(&target), replaced, Some(&mut child))?;
    println!("Serial daemon started. {url}");
    Ok(())
}

fn cmd_serial_send(
    lab_flag: Option<&str>,
    target: Option<&str>,
    interface: Option<&str>,
    text: &str,
    pace_ms: u32,
    newline: bool,
) -> Result<()> {
    let (target, serials) = serial_runtime(lab_flag, target, interface, dispatch::Mode::Reexec)?;
    let ch = pick_serial(&target, &serials, interface)?;
    let daemon = serial::daemon(&target).ok_or_else(|| {
        error::daemon_down(
            serial::DAEMON,
            "serialcap daemon not running — start it with `panio serial watch`",
        )
        .target(&target)
    })?;
    let mut payload = text.as_bytes().to_vec();
    if newline {
        payload.push(b'\r');
    }
    let pace_note = if pace_ms > 0 {
        format!(" paced {pace_ms} ms/byte")
    } else {
        String::new()
    };
    eprintln!(
        "Sending {} bytes to '{}'{pace_note}",
        payload.len(),
        ch.name
    );
    serial::send_input(&daemon, &ch.name, &payload, pace_ms)
        .map_err(|e| error::with_target(e, &target))?;
    println!("Sent.");
    Ok(())
}

fn cmd_serial_transact(
    lab_flag: Option<&str>,
    target: Option<&str>,
    interface: Option<&str>,
    text: &str,
    newline: bool,
    options: &serial::TransactOptions<'_>,
) -> Result<()> {
    let (target, serials) = serial_runtime(lab_flag, target, interface, dispatch::Mode::Reexec)?;
    let ch = pick_serial(&target, &serials, interface)?;
    let daemon = serial::daemon(&target).ok_or_else(|| {
        error::daemon_down(
            serial::DAEMON,
            "serialcap daemon not running — start it with `panio serial watch`",
        )
        .target(&target)
    })?;
    let mut payload = text.as_bytes().to_vec();
    if newline {
        payload.push(b'\r');
    }
    let result = serial::transact(&daemon, &ch.name, &payload, options)
        .map_err(|e| error::with_target(e, &target))?;
    println!("{result}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_serial_log(
    lab_flag: Option<&str>,
    target: Option<&str>,
    interface: Option<&str>,
    tail: Option<u64>,
    from: Option<u64>,
    to: Option<u64>,
    since: Option<u64>,
    raw: bool,
    json: bool,
    no_pending: bool,
    require_live: bool,
) -> Result<()> {
    // Dispatch to the channel's host; the capture log lives where the daemon ran.
    let (target, serials) = serial_runtime(lab_flag, target, interface, dispatch::Mode::Reexec)?;
    // The log is read from disk either way, so a stopped daemon still serves
    // it, with nothing new since it stopped (design D4). Say so; with
    // --require-live, refuse instead. "Stopped" has to mean no serialcap holds
    // the ports: one whose discovery file was swept away is still capturing
    // (#187, #195), so it counts as live, as in `serial show`.
    if serial::daemon(&target).is_none() && serial::untracked(&serials).is_none() {
        let msg = format!(
            "serialcap daemon for '{target}' is not running — the log shows \
             nothing captured since it stopped (start it with `panio serial watch`)"
        );
        if require_live {
            return Err(error::daemon_down(serial::DAEMON, msg)
                .target(&target)
                .into());
        }
        eprintln!("warning: {msg}");
    }
    // serialcap reads its own on-disk log, so this works daemon-up or -down.
    // The per-target env points it at this target's capture dir.
    let binary = daemons::find_binary(serial::DAEMON).ok_or_else(|| {
        crate::error::PanioError::not_configured(
            "serialcap not found — run `panio setup`".to_string(),
        )
    })?;
    let mut cmd = std::process::Command::new(binary);
    cmd.arg("log");
    cmd.envs(daemons::helper_env(serial::DAEMON, Some(&target)));
    // Name the interface explicitly when we can (sole or selected).
    if let Some(name) = interface.or_else(|| {
        if serials.len() == 1 {
            Some(serials[0].name.as_str())
        } else {
            None
        }
    }) {
        cmd.arg("--interface").arg(name);
    }
    if let Some(n) = tail {
        cmd.arg("--tail").arg(n.to_string());
    }
    if let Some(n) = from {
        cmd.arg("--from").arg(n.to_string());
    }
    if let Some(n) = to {
        cmd.arg("--to").arg(n.to_string());
    }
    if let Some(n) = since {
        cmd.arg("--since").arg(n.to_string());
    }
    if raw {
        cmd.arg("--raw");
    }
    if json {
        cmd.arg("--json");
    }
    if no_pending {
        cmd.arg("--no-pending");
    }
    let status = cmd.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(error::hook_failed(
            status,
            format!(
                "serialcap log exited with code {}",
                error::shell_code(status)
            ),
        )
        .target(&target)
        .channel("serial")
        .into())
    }
}

fn cmd_serial_show(lab_flag: Option<&str>, target: Option<&str>) -> Result<()> {
    let (target, serials) = serial_runtime(lab_flag, target, None, dispatch::Mode::Reexec)?;
    if serials.is_empty() {
        println!("No serial interfaces configured. (panio serial add ...)");
        return Ok(());
    }
    for ch in &serials {
        let sense = ch
            .power_sense_signal
            .as_deref()
            .map(|s| format!("  (sense: {s})"))
            .unwrap_or_default();
        println!("{}\t{} @ {}{sense}", ch.name, ch.device, ch.baud);
    }
    match serial::daemon_url(&target) {
        Some(url) => println!(
            "daemon\trunning at {url}{}",
            stale_note(serial::DAEMON, &target)
        ),
        // "stopped" has to mean the ports are free. A daemon whose discovery
        // file was deleted under it is still running and still holding them
        // (#187).
        None => match serial::untracked(&serials) {
            Some(u) => println!(
                "daemon\trunning, untracked (pid {}) — no discovery file; \
                 `panio serial watch` reclaims it",
                u.pid
            ),
            None => println!("daemon\tstopped"),
        },
    }
    Ok(())
}

/// Content change or unknown identity, appended to channel status lines.
fn stale_note(daemon: &str, target: &str) -> String {
    daemons::binary_status(daemon, Some(target)).note()
}

// ── video runtime bodies ────────────────────────────────────────────────────

/// The target's video channel as visible on *this* host.
fn local_video(lab: &Lab, target: &str) -> Result<model::VideoChannel> {
    let t = lab
        .targets
        .get(target)
        .ok_or_else(|| error::target_not_found(target))?;
    let dh = t.default_host().to_string();
    let v = t.video.clone().ok_or_else(|| {
        error::channel_missing(
            target,
            "video",
            format!(
                "target '{target}' has no video channel (panio video set -t {target} --device ...)"
            ),
        )
    })?;
    if !channel_is_local(lab, v.host.as_deref(), &dh) {
        return Err(error::channel_missing(
            target,
            "video",
            format!("video channel for '{target}' is not on this host"),
        )
        .into());
    }
    Ok(v)
}

/// Refuse `--open` when the target's video channel lives on another host.
///
/// A remote channel re-execs the whole argv on the control host
/// (`dispatch::subcommand_args`), `--open` included, so the browser would open
/// *there* — on a headless bench machine, silently, while the caller is told it
/// opened. Checked before `video_runtime`, which is where that re-exec happens
/// and never returns.
fn refuse_remote_open(lab_flag: Option<&str>, target: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    let rt = lab
        .resolved_target(&target)
        .ok_or_else(|| error::target_not_found(&target))?;
    let host_name = model::channel_host(&rt, model::ChannelKind::Video, None)?;
    if lab.host(&host_name).is_local(&host_name) {
        return Ok(());
    }
    bail!(
        "`video preview --open` opens a browser on the machine that runs it, and \
         '{target}'s video channel is on '{host_name}' — it would open there. \
         Use `panio console {target}`, which forwards the ports and opens a browser \
         here, or `panio video preview {target}` to print the URL and open it yourself."
    )
}

fn video_runtime(
    lab_flag: Option<&str>,
    target: Option<&str>,
) -> Result<(String, model::VideoChannel)> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Video,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let v = local_video(&lab, &target)?;
    Ok((target, v))
}

fn video_cmd(lab_flag: Option<&str>, cmd: VideoCmd) -> Result<()> {
    match cmd {
        VideoCmd::Set {
            target,
            device,
            ocr_mode,
            change_threshold,
            host,
            port,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_video(
                    &target,
                    Some(&device),
                    ocr_mode.as_deref(),
                    change_threshold,
                    host.as_deref(),
                    port,
                )
            })?;
            println!("video channel set for '{target}'.");
            Ok(())
        }
        VideoCmd::Rm { target } => {
            edit_lab(lab_flag, |lf| lf.remove_video(&target))?;
            println!("video channel removed from '{target}'.");
            Ok(())
        }
        VideoCmd::Watch {
            target,
            port,
            restart,
        } => {
            let (target, v) = video_runtime(lab_flag, target.name())?;
            let device = v.device.ok_or_else(|| {
                error::channel_missing(
                    &target,
                    "video",
                    format!("video channel for '{target}' has no device set"),
                )
            })?;
            let mut replaced = None;
            // `daemon_url`, not `preview_url`: this scope only needs to know
            // whether a daemon is there and what to print, and no token-bearing
            // string should exist here to be printed by accident (#196).
            if let Some(url) = video::daemon_url(&target) {
                let stale = daemons::binary_is_stale(video::DAEMON, Some(&target)) == Some(true);
                if !restart && !stale {
                    // A status line, not an invitation: this branch starts
                    // nothing, and it is the idempotent "make sure the daemon
                    // is up" call an agent makes before every screenshot, so
                    // the token would land in the transcript on every one
                    // (#196). `video preview` is where the openable URL lives.
                    println!(
                        "Video daemon for '{target}' already running at {url} — \
                         `panio video preview {target}` opens the dashboard."
                    );
                    return Ok(());
                }
                if stale && !restart {
                    eprintln!(
                        "Video daemon for '{target}' was built from an older binary; restarting…"
                    );
                }
                replaced = stop_capture_daemon_and_wait(video::DAEMON, &target)?;
            }
            // Nothing tracked is running. An orphan that outlived its
            // discovery file still holds the capture device and the advisory
            // lock, so a replacement started over the top of it dies on the
            // lock ("another hdmicap daemon is already running") while every
            // other command keeps calling the channel stopped (#187).
            else if let Some(orphan) = video::untracked(&device) {
                reap_untracked(&orphan, true)?;
            }
            let hid_input = ensure_video_source(&load_for_read(lab_flag)?, &target, &device)?;
            eprintln!("Starting video daemon for '{target}' ('{device}')…");
            // `--port` wins; without it, the lab's fixed port (or OS-assigned).
            let port = if port != 0 {
                port
            } else {
                model::fixed_port(v.port)
            };
            let mut child = video::start_daemon(
                &device,
                port,
                &target,
                v.ocr_mode.as_deref(),
                v.change_threshold,
                hid_input.as_deref(),
            )?;
            let url =
                wait_for_started_daemon(video::DAEMON, Some(&target), replaced, Some(&mut child))?;
            // Token-free, like every other line panio prints: the openable
            // URL lives behind `video preview`, which is the one command whose
            // job is to produce it (#196). Printing it here would put a live
            // credential in the transcript of every daemon start.
            let url = video::daemon_url(&target).unwrap_or(url);
            println!(
                "Video daemon started at {url} — `panio video preview {target}` \
                 opens the dashboard."
            );
            Ok(())
        }
        VideoCmd::Stop { target } => {
            // Resolve the target (routing to its video channel's host if
            // remote) so we stop the right per-target daemon instance.
            let (target, v) = video_runtime(lab_flag, target.name())?;
            let status = match video_stop_local(&target, v.device.as_deref())? {
                Stopped::Orphan(orphan) => {
                    println!(
                        "Untracked video daemon for '{target}' (pid {}) stopped.",
                        orphan.pid
                    );
                    return Ok(());
                }
                Stopped::Daemon(status) => status,
            };
            if status.success() {
                println!("Video daemon for '{target}' stopped.");
                Ok(())
            } else {
                Err(error::hook_failed(
                    status,
                    format!(
                        "hdmicap stop exited with code {}",
                        error::shell_code(status)
                    ),
                )
                .target(&target)
                .channel("video")
                .into())
            }
        }
        VideoCmd::Shot {
            target,
            stable,
            changed_since,
            timeout,
            out,
        } => {
            // Remote channel + a real --out path: `--out` must mean the
            // invoking machine's filesystem, so run the remote shot with
            // `--out -` and stream the PNG into the local file instead of
            // re-execing verbatim (which would write on the control host).
            if out != "-" {
                let lab = load_for_read(lab_flag)?;
                let target_name = resolve_single_target(&lab, target.name())?;
                let rt = lab
                    .resolved_target(&target_name)
                    .ok_or_else(|| error::target_not_found(&target_name))?;
                let host_name = model::channel_host(&rt, model::ChannelKind::Video, None)?;
                if !lab.host(&host_name).is_local(&host_name) {
                    let mut sub = vec![
                        "video".to_string(),
                        "shot".to_string(),
                        target_name.clone(),
                        "--timeout".to_string(),
                        timeout.to_string(),
                        "--out".to_string(),
                        "-".to_string(),
                    ];
                    if stable {
                        sub.push("--stable".to_string());
                    }
                    if let Some(h) = &changed_since {
                        sub.push("--changed-since".to_string());
                        sub.push(h.clone());
                    }
                    let code = dispatch::dispatch_stdout_to_file(
                        &lab,
                        &target_name,
                        &host_name,
                        &sub,
                        &out,
                    )?;
                    if code == 0 {
                        eprintln!("saved to {out}");
                    }
                    std::process::exit(code);
                }
            }
            let (target, _v) = video_runtime(lab_flag, target.name())?;
            let mut args = vec![
                "shot".to_string(),
                "--timeout".to_string(),
                timeout.to_string(),
                "--out".to_string(),
                out,
            ];
            if stable {
                args.push("--stable".to_string());
            }
            if let Some(h) = changed_since {
                args.push("--changed-since".to_string());
                args.push(h);
            }
            std::process::exit(video::passthrough(&args, Some(&target))?);
        }
        VideoCmd::Read {
            target,
            stable,
            timeout,
            json,
        } => {
            let (target, _v) = video_runtime(lab_flag, target.name())?;
            let body = video::ocr(&target, stable, timeout)?;
            let out = if json { body } else { video::text_of(&body) };
            print!("{out}");
            if !out.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        VideoCmd::Preview { target, open } => {
            if open {
                refuse_remote_open(lab_flag, target.name())?;
            }
            let (target, _v) = video_runtime(lab_flag, target.name())?;
            if lease::caller_token().is_some() {
                eprintln!("note: {DASHBOARD_IDLE_NOTE}");
            }
            let Some(daemon) = video::daemon(&target) else {
                return Err(error::daemon_down(
                    video::DAEMON,
                    "no video daemon running — start one with `panio video watch`",
                )
                .target(&target)
                .into());
            };
            if open {
                // A single-use ticket, not the token, so the link can be
                // printed whether or not a browser opened (#196, #293).
                let ticket = mint_ticket(&target, "", &daemon)?;
                let url = format!(
                    "{}/?ticket={}",
                    daemon.base_url(),
                    daemons::query_escape(&ticket.ticket)
                );
                let opened = open_in_browser(&url);
                println!("{}", console_message(opened, None, &url, ticket.expires_in));
            } else {
                let url = daemon.http_url("/");
                // A browser can only present the token as ?token=, and the
                // caller asked for the URL to open, so this one carries it.
                println!("{url}");
            }
            Ok(())
        }
        VideoCmd::Devices => {
            std::process::exit(video::passthrough(&["devices".to_string()], None)?);
        }
        VideoCmd::Show { target } => {
            let (target, v) = video_runtime(lab_flag, target.name())?;
            println!("device\t{}", v.device.as_deref().unwrap_or("(not set)"));
            match v.change_threshold {
                Some(n) => println!("change_threshold\t{n}"),
                None => println!("change_threshold\t(default)"),
            }
            match video::daemon_url(&target) {
                Some(url) => {
                    println!(
                        "{}",
                        video_show_daemon_line(&url, &stale_note(video::DAEMON, &target))
                    );
                    // A one-time pointer, not a field: `show`'s stdout is
                    // `key<TAB>value` that scripts split on, and this is prose.
                    eprintln!(
                        "note: `panio video preview` prints the openable URL; it \
                         carries the daemon's token, which is not shown here (#196)."
                    );
                }
                // "stopped" has to mean the device is free. A daemon whose
                // discovery file was deleted under it is still running and
                // still holding the device, and saying otherwise is what makes
                // the next `video watch` fail inexplicably (#187).
                None => match v.device.as_deref().and_then(video::untracked) {
                    Some(u) => println!(
                        "daemon\trunning, untracked (pid {}) — no discovery file; \
                         `panio video watch` reclaims it",
                        u.pid
                    ),
                    None => println!("daemon\tstopped"),
                },
            }
            Ok(())
        }
    }
}

fn netboot_cmd(lab_flag: Option<&str>, cmd: NetbootCmd) -> Result<()> {
    match cmd {
        NetbootCmd::Set {
            target,
            interface,
            host_ip,
            tftp_root,
            boot_file,
            http_port,
            content_type,
            link_down_cmd,
            link_up_cmd,
            host,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_netboot(
                    &target,
                    interface.as_deref(),
                    host_ip.as_deref(),
                    tftp_root.as_deref(),
                    boot_file.as_deref(),
                    http_port.as_deref(),
                    content_type.as_deref(),
                    link_down_cmd.as_deref(),
                    link_up_cmd.as_deref(),
                    host.as_deref(),
                )
            })?;
            println!("netboot channel set for '{target}'.");
            Ok(())
        }
        NetbootCmd::Rm { target } => {
            edit_lab(lab_flag, |lf| lf.remove_netboot(&target))?;
            println!("netboot channel removed from '{target}'.");
            Ok(())
        }
        NetbootCmd::Start { target } => {
            let runtime = netboot_runtime(lab_flag, target.name())?;
            let root = runtime.require_tftp_root()?.to_string();
            let NetbootRuntime {
                target,
                interface: iface,
                host_ip,
                boot,
                ..
            } = runtime;
            netboot::start(&target, &iface, &host_ip, &root, &boot)?;
            println!("netboot started for '{target}' on {iface} ({host_ip}, tftp {root}).");
            Ok(())
        }
        NetbootCmd::Stop { target } => {
            let NetbootRuntime { target, .. } = netboot_runtime(lab_flag, target.name())?;
            netboot::stop(&target)?;
            println!("netboot stopped for '{target}'.");
            Ok(())
        }
        NetbootCmd::Status { target } => {
            let NetbootRuntime {
                target, host_ip, ..
            } = netboot_runtime(lab_flag, target.name())?;
            let st = netboot::status(&target);
            match st.state {
                None => println!("netboot\tnot running (no state)"),
                Some(s) => {
                    println!(
                        "netboot\t{}",
                        if st.running {
                            "running"
                        } else {
                            "NOT running (stale state)"
                        }
                    );
                    println!("pid\t{}", s.dhcp_pid);
                    println!("interface\t{}", s.interface);
                    println!("host_ip\t{host_ip}");
                    println!("tftp_root\t{}", s.tftp_root);
                    if let Some(up) = st.uptime_seconds {
                        println!("uptime\t{:.0}s", up);
                    }
                }
            }
            Ok(())
        }
        NetbootCmd::Logs {
            target,
            tail,
            follow,
        } => {
            let NetbootRuntime { target, .. } = netboot_runtime(lab_flag, target.name())?;
            cmd_netboot_logs(&target, tail, follow)
        }
        NetbootCmd::TftpRoot { target } => {
            let runtime = netboot_runtime(lab_flag, target.name())?;
            println!("{}", runtime.require_tftp_root()?);
            Ok(())
        }
        NetbootCmd::Devices => {
            let ifaces = netif::list_usb_ethernet_interfaces();
            if ifaces.is_empty() {
                println!("No candidate Ethernet interfaces found.");
            }
            for i in ifaces {
                println!(
                    "{}\t{}\t{}",
                    i.device,
                    i.port,
                    if i.active { "active" } else { "inactive" }
                );
            }
            Ok(())
        }
    }
}

/// The resolved local netboot channel for a runtime command.
struct NetbootRuntime {
    target: String,
    host: String,
    interface: String,
    host_ip: String,
    tftp_root: Option<String>,
    boot: netboot::BootOptions,
    hooks: netif::LinkHooks,
}

impl NetbootRuntime {
    /// Read required configuration before any interface or daemon operation.
    fn require_tftp_root(&self) -> Result<&str> {
        self.tftp_root
            .as_deref()
            .filter(|root| !root.is_empty())
            .ok_or_else(|| {
                error::channel_missing(
                    &self.target,
                    "netboot",
                    format!(
                        "no tftp_root configured \
                         (panio netboot set -t {} --tftp-root <path>)",
                        self.target
                    ),
                )
                .host(&self.host)
                .into()
            })
    }
}

/// Common preamble for netboot/netif runtime commands: resolve, dispatch to the
/// netboot channel's host if remote, and return the local channel's runtime.
fn netboot_runtime(lab_flag: Option<&str>, target: Option<&str>) -> Result<NetbootRuntime> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Netboot,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let t = lab
        .targets
        .get(&target)
        .ok_or_else(|| error::target_not_found(&target))?;
    let dh = t.default_host().to_string();
    let nb = t.netboot.clone().ok_or_else(|| {
        error::channel_missing(
            &target,
            "netboot",
            format!("target '{target}' has no netboot channel (panio netboot set -t {target} ...)"),
        )
    })?;
    if !channel_is_local(&lab, nb.host.as_deref(), &dh) {
        return Err(error::channel_missing(
            &target,
            "netboot",
            format!("netboot channel for '{target}' is not on this host"),
        )
        .into());
    }
    let host_ip = nb.effective_host_ip().to_string();
    let interface = nb.interface.ok_or_else(|| {
        error::channel_missing(
            &target,
            "netboot",
            format!("netboot channel for '{target}' has no interface set"),
        )
    })?;
    Ok(NetbootRuntime {
        target,
        host: nb.host.unwrap_or(dh),
        interface,
        host_ip,
        tftp_root: nb.tftp_root,
        boot: netboot::BootOptions {
            boot_file: nb.boot_file,
            http_port: nb.http_port,
            content_type: nb.content_type,
        },
        hooks: netif::LinkHooks {
            down_cmd: nb.link_down_cmd,
            up_cmd: nb.link_up_cmd,
        },
    })
}

fn cmd_netboot_logs(target: &str, tail: usize, follow: bool) -> Result<()> {
    let path = state::netboot_log_path(target);
    if !path.exists() {
        bail!("no netboot log for '{target}' yet ({})", path.display());
    }
    let text = std::fs::read_to_string(&path)?;
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(tail);
    for line in &lines[start..] {
        println!("{line}");
    }
    if !follow {
        return Ok(());
    }
    // Follow: poll for appended bytes (Ctrl-C to stop).
    use std::io::{Read, Seek};
    let mut f = std::fs::File::open(&path)?;
    f.seek(std::io::SeekFrom::End(0))?;
    let mut id = file_identity(&path);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // Bytes, not `read_to_string`: netbootd's stderr can carry a stray
        // non-UTF-8 byte (a client's MAC or hostname echoed back, say), and
        // `read_to_string` would abort the whole `--follow` loop with an
        // error on the first one instead of just showing it oddly.
        f.read_to_end(&mut buf)?;
        if !buf.is_empty() {
            print!("{}", String::from_utf8_lossy(&buf));
            use std::io::Write;
            std::io::stdout().flush()?;
        }
        // `daemons::create_log` recreates this file on every daemon start
        // (truncate-on-open); the already-open handle above keeps reading
        // the old, now-unlinked inode, which never gets new bytes again — a
        // restart mid-`--follow` would otherwise go silent forever. Reopen
        // and read the new file's content immediately rather than waiting
        // out a sleep first.
        let current = file_identity(&path);
        let pos = f.stream_position()?;
        let len = std::fs::metadata(&path).ok().map(|m| m.len());
        if log_was_replaced(id, current, pos, len) {
            if let Ok(reopened) = std::fs::File::open(&path) {
                f = reopened;
                id = current;
                continue;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Whether the log a `--follow` loop is reading has been replaced under it.
/// Two signals, either sufficient: the path now names a different file
/// (`create_log` on some platforms, or an editor's rename-into-place), or the
/// file at the path is shorter than the position we have read to (truncate-
/// in-place reuses the inode, so identity alone would never notice). A
/// momentarily missing file (mid-recreate) is neither: keep the handle.
fn log_was_replaced(
    opened_id: Option<u64>,
    current_id: Option<u64>,
    read_pos: u64,
    current_len: Option<u64>,
) -> bool {
    let different_file = current_id.is_some() && current_id != opened_id;
    let truncated = current_len.is_some_and(|len| len < read_pos);
    different_file || truncated
}

/// A value identifying which underlying file `path` currently names — the
/// inode on Unix — so a poll loop can tell "this path now names a new file"
/// from "this path's file just grew". `None` when the file is momentarily
/// missing (mid-recreate), and always on Windows, where std's file index is
/// still unstable; there [`log_was_replaced`] falls back to the shrunk-file
/// signal alone, which is the one that fires for an in-place truncation on
/// every platform anyway.
fn file_identity(path: &std::path::Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn netif_cmd(lab_flag: Option<&str>, cmd: NetifCmd) -> Result<()> {
    match cmd {
        NetifCmd::Mode { mode, target } => {
            if !netif::MODES.contains(&mode.as_str()) {
                bail!(
                    "unknown mode '{mode}' (use one of: {})",
                    netif::MODES.join(", ")
                );
            }
            let runtime = netboot_runtime(lab_flag, target.name())?;
            let NetbootRuntime {
                target,
                interface: iface,
                host_ip,
                boot,
                hooks,
                ..
            } = &runtime;
            match mode.as_str() {
                "netboot" => {
                    netif::mode_netboot(
                        target,
                        iface,
                        host_ip,
                        runtime.require_tftp_root()?,
                        boot,
                        hooks,
                    )?;
                }
                "link" => netif::mode_link(target, iface, host_ip, hooks)?,
                "ffx" => netif::mode_ffx(target, iface, hooks)?,
                _ => netif::mode_off(target, iface, host_ip)?,
            }
            print_netif_status(target, iface, host_ip, hooks);
            Ok(())
        }
        NetifCmd::DownHard { target } => {
            let NetbootRuntime {
                target,
                interface: iface,
                host_ip,
                hooks,
                ..
            } = netboot_runtime(lab_flag, target.name())?;
            netif::down_hard(&target, &iface, &host_ip, &hooks)?;
            print_netif_status(&target, &iface, &host_ip, &hooks);
            Ok(())
        }
        NetifCmd::Status { target } => {
            let NetbootRuntime {
                target,
                interface: iface,
                host_ip,
                hooks,
                ..
            } = netboot_runtime(lab_flag, target.name())?;
            print_netif_status(&target, &iface, &host_ip, &hooks);
            Ok(())
        }
        NetifCmd::Vlan { cmd } => netif_vlan_cmd(lab_flag, cmd),
    }
}

/// The lab host a `netif vlan` verb was asked to run on, if any.
fn vlan_host(cmd: &NetifVlanCmd) -> Option<&str> {
    match cmd {
        NetifVlanCmd::Add { host, .. }
        | NetifVlanCmd::Rm { host, .. }
        | NetifVlanCmd::List { host } => host.as_deref(),
    }
}

/// The remote argv for a dispatched `netif vlan` verb: the same verb with
/// `--host` removed, so the control host runs it locally.
fn vlan_remote_argv(cmd: &NetifVlanCmd) -> Vec<String> {
    let mut argv: Vec<String> = ["netif", "vlan"].map(String::from).to_vec();
    match cmd {
        NetifVlanCmd::Add { parent, tag, .. } => {
            argv.extend(["add", "--parent", parent, "--tag", &tag.to_string()].map(String::from));
        }
        NetifVlanCmd::Rm { device, force, .. } => {
            argv.push("rm".to_string());
            if *force {
                argv.push("--force".to_string());
            }
            argv.push("--".to_string());
            argv.push(device.clone());
        }
        NetifVlanCmd::List { .. } => argv.push("list".to_string()),
    }
    argv
}

/// `netif vlan`, locally or on the lab host named by `--host`. Not tied to a
/// target, so it never goes through target-based dispatch.
fn netif_vlan_cmd(lab_flag: Option<&str>, cmd: NetifVlanCmd) -> Result<()> {
    if let Some(host) = vlan_host(&cmd) {
        let resolved = resolve_host(lab_flag, host)?;
        if !resolved.is_local(host) {
            let lab = load_for_read(lab_flag)?;
            let code = dispatch::run_on_host(&lab, host, &vlan_remote_argv(&cmd))?;
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
    }
    match cmd {
        NetifVlanCmd::Add { parent, tag, .. } => {
            let device = netif::vlan_add(&parent, tag)?;
            println!("{device}");
            eprintln!(
                "next: panio netboot set -t <target> --interface {device} --host-ip <a /24 not used by another link>"
            );
        }
        NetifVlanCmd::Rm { device, force, .. } => {
            netif::vlan_rm(&device, force)?;
            eprintln!("removed {device}");
        }
        NetifVlanCmd::List { .. } => {
            let vlans = netif::list_vlans();
            if vlans.is_empty() {
                println!("No VLAN interfaces.");
            }
            for v in vlans {
                println!(
                    "{}\t{}\t{}\t{}",
                    v.device,
                    v.parent,
                    v.tag,
                    v.service.as_deref().unwrap_or("-")
                );
            }
        }
    }
    Ok(())
}

fn print_netif_status(target: &str, iface: &str, host_ip: &str, hooks: &netif::LinkHooks) {
    let s = netif::get_status(target, iface, host_ip);
    println!("target\t{target}");
    println!("interface\t{iface}");
    println!("link hooks\t{}", hooks.summary());
    println!("mode\t{}", s.mode);
    println!("carrier\t{}", if s.carrier { "up" } else { "down" });
    println!(
        "inet\t{}",
        if s.inet.is_empty() {
            "(none)".to_string()
        } else {
            s.inet.join(" ")
        }
    );
    println!(
        "inet6\t{}",
        if s.inet6.is_empty() {
            "(none)".to_string()
        } else {
            s.inet6.join(" ")
        }
    );
    if s.mode == "netboot" {
        println!("dhcp+tftp\tserving on {host_ip}/24");
    }
    if s.mode == "link" {
        println!("link\thost IP {host_ip} up, no daemon (bare link)");
    }
    if s.mode == "ffx" {
        if s.peers.is_empty() {
            println!("peer\t(none discovered yet — power-cycle the target and wait for SLAAC)");
        }
        for peer in &s.peers {
            println!("peer\t{peer}%{iface}  (try: ffx target add {peer}%{iface})");
        }
    }
}

fn power_cmd(lab_flag: Option<&str>, cmd: PowerCmd) -> Result<()> {
    match cmd {
        PowerCmd::Set {
            target,
            level: Some(level),
            cycle_cmd,
            on_cmd,
            off_cmd,
            state_cmd,
            doctor,
            ..
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_power_level(
                    &target,
                    &level,
                    cycle_cmd.as_deref(),
                    on_cmd.as_deref(),
                    off_cmd.as_deref(),
                    state_cmd.as_deref(),
                )?;
                // Whole channel, like --host, but harmless beside --level:
                // the flag already covers every level's hooks.
                set_doctor_flag(lf, &target, "power", &doctor)
            })?;
            println!("power level '{level}' set for '{target}'.");
            Ok(())
        }
        PowerCmd::Set {
            target,
            level: None,
            cycle_cmd,
            on_cmd,
            off_cmd,
            state_cmd,
            meter_cmd,
            serial_interface,
            host,
            doctor,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_power(
                    &target,
                    cycle_cmd.as_deref(),
                    on_cmd.as_deref(),
                    off_cmd.as_deref(),
                    state_cmd.as_deref(),
                    meter_cmd.as_deref(),
                    serial_interface.as_deref(),
                    host.as_deref(),
                )?;
                set_doctor_flag(lf, &target, "power", &doctor)
            })?;
            println!("power channel set for '{target}'.");
            Ok(())
        }
        PowerCmd::Rm {
            target,
            level: Some(level),
        } => {
            edit_lab(lab_flag, |lf| lf.remove_power_level(&target, &level))?;
            println!("power level '{level}' removed from '{target}'.");
            Ok(())
        }
        PowerCmd::Rm {
            target,
            level: None,
        } => {
            edit_lab(lab_flag, |lf| lf.remove_power(&target))?;
            println!("power channel removed from '{target}'.");
            Ok(())
        }
        PowerCmd::On { target, level } => cmd_power_on(lab_flag, target.name(), level.as_deref()),
        PowerCmd::Off { target, level } => cmd_power_off(lab_flag, target.name(), level.as_deref()),
    }
}

fn hid_cmd(lab_flag: Option<&str>, cmd: HidCmd) -> Result<()> {
    match cmd {
        HidCmd::Set {
            target,
            cmd,
            host,
            port,
            doctor,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_hid(&target, Some(&cmd), host.as_deref(), port)?;
                set_doctor_flag(lf, &target, "hid", &doctor)
            })?;
            println!("hid channel set for '{target}'.");
            Ok(())
        }
        HidCmd::Rm { target } => {
            edit_lab(lab_flag, |lf| lf.remove_hid(&target))?;
            println!("hid channel removed from '{target}'.");
            Ok(())
        }
        HidCmd::Send { target, args } => cmd_hid_send(lab_flag, target.as_deref(), &args),
        HidCmd::Serve { target } => cmd_hid_serve(lab_flag, target.name()),
        HidCmd::Stop { target } => cmd_hid_stop(lab_flag, target.name()),
    }
}

/// The `hid` daemon discovery name (must match hidrig's DISCOVERY_NAME).
const HID_DAEMON: &str = "hid";

fn action_cmd(lab_flag: Option<&str>, cmd: ActionCmd) -> Result<()> {
    match cmd {
        ActionCmd::GuardStatus { target, power_host } => {
            let lab = load_for_read(lab_flag)?;
            action_guard::status(
                &lab,
                &resolve_single_target(&lab, target.name())?,
                power_host.as_deref(),
            )
        }
        ActionCmd::Recover {
            target,
            power_host,
            id,
            confirm_stopped,
        } => {
            let lab = load_for_read(lab_flag)?;
            action_guard::recover(
                &lab,
                &resolve_single_target(&lab, target.name())?,
                &id,
                confirm_stopped,
                power_host.as_deref(),
            )
        }
        ActionCmd::GuardStep { target, request } => {
            action_guard::serve(&load_for_read(lab_flag)?, &target, &request)
        }
        ActionCmd::List { target, json } => cmd_action_list(lab_flag, target.as_deref(), json),
        ActionCmd::Run {
            target,
            name,
            power_checked,
            require_power_lock,
        } => cmd_action_run(
            lab_flag,
            target.as_deref(),
            &name,
            power_checked,
            require_power_lock.as_deref(),
        ),
        ActionCmd::Set {
            target,
            name,
            cmd,
            description,
            requires_power,
            host,
            doctor,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_action(
                    &target,
                    &name,
                    cmd.as_deref(),
                    description.as_deref(),
                    requires_power.as_deref(),
                    host.as_deref(),
                )?;
                set_doctor_flag(lf, &target, "actions", &doctor)
            })?;
            println!("action '{name}' set for '{target}'.");
            Ok(())
        }
        ActionCmd::Rm { target, name } => {
            edit_lab(lab_flag, |lf| lf.remove_action(&target, &name))?;
            println!("action '{name}' removed from '{target}'.");
            Ok(())
        }
    }
}

/// One row of `action list`: what the action does and where it runs.
fn action_rows(lab: &Lab, target: Option<&str>) -> Result<Vec<serde_json::Value>> {
    let names: Vec<String> = match target {
        Some(t) => {
            if !lab.targets.contains_key(t) {
                return Err(error::target_not_found(t).into());
            }
            vec![t.to_string()]
        }
        None => lab.targets.keys().cloned().collect(),
    };
    let mut rows = Vec::new();
    for tn in names {
        let t = &lab.targets[&tn];
        let Some(acts) = &t.actions else { continue };
        let host = acts.host.as_deref().unwrap_or(t.default_host());
        for (name, a) in &acts.actions {
            rows.push(serde_json::json!({
                "target": tn,
                "name": name,
                "description": a.description,
                "requires_power": a.requires_power,
                "host": host,
            }));
        }
    }
    Ok(rows)
}

/// `action list`: config only, so it reads the lab here and never dispatches.
fn cmd_action_list(lab_flag: Option<&str>, target: Option<&str>, json: bool) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let rows = action_rows(&lab, target)?;
    if json {
        println!("{}", serde_json::to_string(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No actions configured (panio action set -t <target> <name> --cmd ...).");
        return Ok(());
    }
    for r in rows {
        let mut line = format!(
            "{}\t{}\t{}",
            r["target"].as_str().unwrap_or(""),
            r["name"].as_str().unwrap_or(""),
            r["description"].as_str().unwrap_or("")
        );
        if let Some(rp) = r["requires_power"].as_str() {
            line.push_str(&format!("  (requires power {rp})"));
        }
        println!("{line}");
    }
    Ok(())
}

/// A guarded action runs its power check and hook under one lock on the
/// control host. Split-host actions reserve their power hosts first.
fn cmd_action_run(
    lab_flag: Option<&str>,
    target: Option<&str>,
    name: &str,
    power_checked: bool,
    require_power_lock: Option<&str>,
) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    let action = actions::find(&lab, &target, name)?;
    let rt = lab
        .resolved_target(&target)
        .ok_or_else(|| error::target_not_found(&target))?;
    let host_name = model::channel_host(&rt, model::ChannelKind::Actions, None)?;
    let actions_local = lab.host(&host_name).is_local(&host_name);
    if require_power_lock.is_some() && (action.requires_power.is_none() || !actions_local) {
        return Err(action_power_usage(
            &target,
            "guarded action dispatch requires a local action with requires_power configured",
        ));
    }
    if let Some(requires) = action.requires_power.as_deref() {
        if power_checked {
            return Err(action_power_usage(
                &target,
                "guarded actions require a current panio on the calling host",
            ));
        }
        let power_host = action_power_host(&lab, &rt, &target)?;
        let config = &lab.targets[&target];
        let split_button = config.serial.iter().filter(|s| s.power_button).any(|s| {
            let serial_host = s.host.as_deref().unwrap_or(config.default_host());
            !same_hook_host(&lab, &power_host, serial_host)
        });
        if !same_hook_host(&lab, &host_name, &power_host) || split_button {
            if require_power_lock.is_some() {
                return Err(action_power_usage(
                    &target,
                    "guarded action dispatch requires co-located power controls",
                ));
            }
            return crate::action_guard::run_split(
                &lab,
                &target,
                name,
                requires,
                &power_host,
                &host_name,
            );
        }
    }
    if !actions_local {
        let mut argv = dispatch::subcommand_args();
        if action.requires_power.is_some() {
            // An older receiver must refuse, since it would otherwise release
            // the power lock before acquiring the action lock. Insert ahead of
            // the end-of-options marker used by callers such as MCP.
            let i = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
            argv.insert(i, format!("--require-power-lock={host_name}"));
        }
        let code = dispatch::dispatch(&lab, &target, &host_name, dispatch::Mode::Reexec, &argv)?;
        std::process::exit(code);
    }

    if let Some(requires) = action.requires_power.as_deref() {
        let guard_host = require_power_lock.unwrap_or(&host_name);
        actions::run_guarded(&lab, &target, name, action, requires, guard_host)?;
    } else {
        let lock = actions::hook_lock(&target, actions::LOCK_WAIT)?;
        actions::run_hook(&lock, &target, name, &action.cmd)?;
    }
    println!("Action '{name}' complete.");
    Ok(())
}

fn action_power_usage(target: &str, message: impl Into<String>) -> anyhow::Error {
    error::PanioError::new(error::Kind::Usage, message)
        .target(target)
        .channel("actions")
        .into()
}

fn same_hook_host(lab: &Lab, first: &str, second: &str) -> bool {
    first == second || (lab.host(first).is_local(first) && lab.host(second).is_local(second))
}

fn action_power_host(lab: &Lab, rt: &ResolvedTarget, target: &str) -> Result<String> {
    let config = &lab.targets[target];
    let power = config.power.as_ref().ok_or_else(|| {
        error::channel_missing(
            target,
            "power",
            format!(
                "an action of '{target}' sets requires_power, but the target has no power \
                 channel to read (panio power set -t {target} --state-cmd ...)"
            ),
        )
    })?;
    let host = model::channel_host(rt, model::ChannelKind::Power, None)?;
    if let Some(sense) = power
        .serial_interface
        .as_deref()
        .filter(|_| power.state_cmd.is_none())
    {
        let serial_host = model::channel_host(rt, model::ChannelKind::Serial, Some(sense))?;
        if !same_hook_host(lab, &host, &serial_host) {
            return Err(action_power_usage(
                target,
                format!("serial power sense for '{target}' needs interface '{sense}' on the power host '{host}'"),
            ));
        }
    }
    Ok(host)
}

fn usb_cmd(lab_flag: Option<&str>, cmd: UsbCmd) -> Result<()> {
    match cmd {
        UsbCmd::Set {
            target,
            cmd,
            host,
            doctor,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_usb(&target, Some(&cmd), host.as_deref())?;
                set_doctor_flag(lf, &target, "usb", &doctor)
            })?;
            println!("usb channel set for '{target}'.");
            Ok(())
        }
        UsbCmd::Rm { target } => {
            edit_lab(lab_flag, |lf| lf.remove_usb(&target))?;
            println!("usb channel removed from '{target}'.");
            Ok(())
        }
        UsbCmd::AttachHost { target } => cmd_usb_run(lab_flag, target.as_deref(), "host"),
        UsbCmd::AttachTarget { target } => cmd_usb_run(lab_flag, target.as_deref(), "target"),
        UsbCmd::State { target } => cmd_usb_run(lab_flag, target.as_deref(), "state"),
    }
}

/// Run the target's usb helper as `<cmd> usb <verb>`; a failure is
/// `helper_failed` with the helper's code in `child_exit`. panio stays agnostic to the helper, like the power hooks — but the
/// vocabulary is fixed rather than passed through, so a constrained remote
/// host only ever sees the three verbs.
///
/// A successful `host`/`target` means the *mux* moved, which the helper
/// confirms by reading the resulting position back. It does **not** mean the
/// media has finished enumerating on the receiving side: switching physically
/// detaches and reattaches a USB device, and the block device can take a few
/// seconds to appear. Wait for the device, not for this command.
fn cmd_usb_run(lab_flag: Option<&str>, target: Option<&str>, verb: &str) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Usb,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let t = lab
        .targets
        .get(&target)
        .ok_or_else(|| error::target_not_found(&target))?;
    let dh = t.default_host().to_string();
    let u = t.usb.clone().ok_or_else(|| {
        error::channel_missing(
            &target,
            "usb",
            format!("target '{target}' has no usb channel (panio usb set -t {target} --cmd ...)"),
        )
    })?;
    if !channel_is_local(&lab, u.host.as_deref(), &dh) {
        return Err(error::channel_missing(
            &target,
            "usb",
            format!("usb channel for '{target}' is not on this host"),
        )
        .into());
    }
    let cmd = u.cmd.ok_or_else(|| {
        error::channel_missing(
            &target,
            "usb",
            format!(
                "no usb cmd configured for '{target}' \
             (panio usb set -t {target} --cmd 'ch9329 -d /dev/...')"
            ),
        )
    })?;
    // Deliberately the *hid* daemon's runtime dir, not a usb one. On the
    // devices this drives, the mux and the HID injector are the same MCU behind
    // the same serial port, so when `panio console` has a hid daemon running
    // it owns that port. The helper discovers the daemon through this directory
    // and routes the switch through it; without it, every switch attempted
    // while the console is up would fail on a busy port.
    let status = platform::shell_command(&format!("{cmd} usb {verb}"))
        .env("PATH", daemons::hook_path())
        .envs(daemons::helper_env(HID_DAEMON, Some(&target)))
        .status()?;
    if !status.success() {
        return Err(error::hook_failed(
            status,
            format!("usb helper exited with code {}", error::shell_code(status)),
        )
        .target(&target)
        .channel("usb")
        .into());
    }
    Ok(())
}

/// Prefix a daemon command with `exec` where the shell supports it.
///
/// On Unix `exec` makes the daemon replace the shell, so the pid panio
/// records is the daemon's own. `cmd.exe` has no `exec`, so on Windows the
/// shell stays as a parent and the recorded pid is the shell's — which still
/// answers `platform::pid_alive` correctly, because that shell lives exactly
/// as long as the daemon it is waiting on.
fn exec_prefixed(cmd: &str) -> String {
    if cfg!(unix) {
        format!("exec {cmd}")
    } else {
        cmd.to_string()
    }
}

/// Ensure the hid injection daemon is running locally for `target`, returning
/// its port, or None when the target has no local hid channel. The helper's
/// `cmd` is run as `<cmd> serve --port 0` via `sh -c`; the contract is that it
/// publishes `<runtime-base>/hid/<target>/daemon.json` (its
/// per-target `PANIO_RUNTIME_DIR`).
/// It may run in the foreground (the bundled helpers do) or fork and exit 0;
/// either way readiness is the discovery file, not its exit.
fn ensure_hid_daemon_local(lab: &Lab, target: &str) -> Result<Option<daemons::Endpoint>> {
    let t = lab
        .targets
        .get(target)
        .ok_or_else(|| error::target_not_found(target))?;
    let dh = t.default_host().to_string();
    let h = match &t.hid {
        Some(h) => h,
        None => return Ok(None),
    };
    if !channel_is_local(lab, h.host.as_deref(), &dh) {
        return Ok(None);
    }
    if let Some(ep) = daemons::daemon_endpoint(HID_DAEMON, Some(target)) {
        return Ok(Some(ep));
    }
    let cmd = h.cmd.clone().ok_or_else(|| {
        error::channel_missing(
            target,
            "hid",
            format!("hid channel for '{target}' has no cmd (panio hid set -t {target} --cmd ...)"),
        )
    })?;
    eprintln!("Starting hid daemon for '{target}'…");
    let log = daemons::create_log(HID_DAEMON, Some(target))?;
    let port = model::fixed_port(h.port);
    let mut command =
        platform::shell_command(&exec_prefixed(&format!("{cmd} serve --port {port}")));
    command
        .env("PATH", daemons::hook_path())
        // The hid daemon's discovery dir is the channel name ("hid"), not
        // the helper binary's name — pass it explicitly, namespaced by target.
        .envs(daemons::helper_env(HID_DAEMON, Some(target)))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    platform::detach(&mut command);
    let mut child = command.spawn()?;
    Ok(Some(
        daemons::wait_for_daemon(HID_DAEMON, Some(target), std::time::Duration::from_secs(5))
            .and_then(|_| daemons::daemon_endpoint(HID_DAEMON, Some(target)))
            .ok_or_else(|| {
                daemons::start_failure(
                    HID_DAEMON,
                    Some(target),
                    std::time::Duration::from_secs(5),
                    Some(&mut child),
                )
            })?,
    ))
}

/// Before starting hdmicap for `device`, bring up whatever feeds it and
/// whatever it types through.
///
/// Returns the target's hid daemon discovery file when the target has a hid
/// channel on this host (its daemon is started if it is not running), which
/// hdmicap's noVNC view uses for keyboard and mouse; `None` leaves that view
/// watch-only. For `rfb+hid:` the same daemon is also the video source, so a
/// missing one is an error; for every other device a hid daemon that will not
/// start only costs the view its input, and says so on stderr.
fn ensure_video_source(
    lab: &Lab,
    target: &str,
    device: &str,
) -> Result<Option<std::path::PathBuf>> {
    let hid = match ensure_hid_daemon_local(lab, target) {
        Ok(hid) => hid,
        Err(e) if device != model::RFB_HID_DEVICE => {
            eprintln!("note: no keyboard/mouse in the browser view of '{target}': {e:#}");
            None
        }
        Err(e) => return Err(e),
    };
    match hid {
        Some(_) => Ok(Some(video::hid_discovery_file(target)?)),
        None if device == model::RFB_HID_DEVICE => Err(error::channel_missing(
            target,
            "hid",
            format!(
                "video device '{device}' reads the hid daemon's RFB feed, but '{target}' has \
                 no hid channel on this host"
            ),
        )
        .into()),
        None => Ok(None),
    }
}

fn cmd_hid_serve(lab_flag: Option<&str>, target: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Hid,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    match ensure_hid_daemon_local(&lab, &target)? {
        Some(ep) => {
            println!("hid daemon running for '{target}' (port {}).", ep.port);
            Ok(())
        }
        None => Err(error::channel_missing(
            &target,
            "hid",
            format!("target '{target}' has no hid channel on this host"),
        )
        .into()),
    }
}

fn cmd_hid_stop(lab_flag: Option<&str>, target: Option<&str>) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Hid,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    hid_stop_local(&lab, &target)
}

/// Stop the target's hid helper on this host and wait for its daemon to exit.
/// The part of `hid stop` below the dispatch decision; `lease::cleanup` calls
/// it directly while holding the lease lock, so it must never run the lease
/// check.
pub(crate) fn hid_stop_local(lab: &Lab, target: &str) -> Result<()> {
    let t = lab
        .targets
        .get(target)
        .ok_or_else(|| error::target_not_found(target))?;
    let cmd = t.hid.as_ref().and_then(|h| h.cmd.clone()).ok_or_else(|| {
        error::channel_missing(
            target,
            "hid",
            format!("target '{target}' has no hid channel"),
        )
    })?;
    let old_pid = daemons::daemon_pid(HID_DAEMON, Some(target));
    // The helper owns its own stop (e.g. `hidrig stop`); strip any trailing
    // device args isn't needed — `<cmd> stop` ignores extra args it doesn't use.
    let status = platform::shell_command(&format!("{cmd} stop"))
        .env("PATH", daemons::hook_path())
        .envs(daemons::helper_env(HID_DAEMON, Some(target)))
        .status()?;
    if !status.success() {
        return Err(error::hook_failed(
            status,
            format!(
                "hid helper stop exited with code {}",
                error::shell_code(status)
            ),
        )
        .target(target)
        .channel("hid")
        .into());
    }
    if let Some(pid) = old_pid {
        wait_for_daemon_exit(HID_DAEMON, target, pid, false)?;
    }
    Ok(())
}

/// Run the target's hid helper with `args` appended; a failure is
/// `helper_failed` with the helper's code in `child_exit`.
/// Panio is agnostic to the helper's CLI — the configured cmd owns it (see
/// docs/hid.md), exactly like the power hooks.
fn cmd_hid_send(lab_flag: Option<&str>, target: Option<&str>, args: &[String]) -> Result<()> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) = dispatch::maybe_dispatch(
        &lab,
        &target,
        model::ChannelKind::Hid,
        None,
        dispatch::Mode::Reexec,
    )? {
        std::process::exit(code);
    }
    let t = lab
        .targets
        .get(&target)
        .ok_or_else(|| error::target_not_found(&target))?;
    let dh = t.default_host().to_string();
    let h = t.hid.clone().ok_or_else(|| {
        error::channel_missing(
            &target,
            "hid",
            format!("target '{target}' has no hid channel (panio hid set -t {target} --cmd ...)"),
        )
    })?;
    if !channel_is_local(&lab, h.host.as_deref(), &dh) {
        return Err(error::channel_missing(
            &target,
            "hid",
            format!("hid channel for '{target}' is not on this host"),
        )
        .into());
    }
    let cmd = h.cmd.ok_or_else(|| {
        error::channel_missing(
            &target,
            "hid",
            format!(
                "no hid cmd configured for '{target}' \
             (panio hid set -t {target} --cmd 'hidrig -d /dev/...')"
            ),
        )
    })?;
    let quoted: Vec<String> = args.iter().map(|a| ssh::shell_quote(a)).collect();
    let full = format!("{cmd} {}", quoted.join(" "));
    let status = platform::shell_command(&full)
        .env("PATH", daemons::hook_path())
        .envs(daemons::helper_env(HID_DAEMON, Some(&target)))
        .status()?;
    if !status.success() {
        return Err(error::hook_failed(
            status,
            format!("hid helper exited with code {}", error::shell_code(status)),
        )
        .target(&target)
        .channel("hid")
        .into());
    }
    Ok(())
}

// ── adb runtime bodies ──────────────────────────────────────────────────────

/// The target's adb channel as visible on *this* host.
fn local_adb(lab: &Lab, target: &str) -> Result<model::AdbChannel> {
    let t = lab
        .targets
        .get(target)
        .ok_or_else(|| error::target_not_found(target))?;
    let dh = t.default_host().to_string();
    let a = t.adb.clone().ok_or_else(|| {
        error::channel_missing(
            target,
            "adb",
            format!(
                "target '{target}' has no adb channel (panio adb set -t {target} --serial <id>)"
            ),
        )
    })?;
    if !channel_is_local(lab, a.host.as_deref(), &dh) {
        return Err(error::channel_missing(
            target,
            "adb",
            format!("adb channel for '{target}' is not on this host"),
        )
        .into());
    }
    Ok(a)
}

/// Common preamble for adb runtime commands: resolve the target, dispatch to
/// the adb channel's host if remote, and return the local channel. `mode`
/// selects the SSH transport when remote (`Interactive` for `adb shell`).
fn adb_runtime(
    lab_flag: Option<&str>,
    target: Option<&str>,
    mode: dispatch::Mode,
) -> Result<model::AdbChannel> {
    let lab = load_for_read(lab_flag)?;
    let target = resolve_single_target(&lab, target)?;
    if let Some(code) =
        dispatch::maybe_dispatch(&lab, &target, model::ChannelKind::Adb, None, mode)?
    {
        std::process::exit(code);
    }
    local_adb(&lab, &target)
}

fn adb_cmd(lab_flag: Option<&str>, cmd: AdbCmd) -> Result<()> {
    match cmd {
        AdbCmd::Set {
            target,
            serial,
            adb,
            host,
        } => {
            edit_lab(lab_flag, |lf| {
                lf.set_adb(&target, serial.as_deref(), adb.as_deref(), host.as_deref())
            })?;
            println!("adb channel set for '{target}'.");
            Ok(())
        }
        AdbCmd::Rm { target } => {
            edit_lab(lab_flag, |lf| lf.remove_adb(&target))?;
            println!("adb channel removed from '{target}'.");
            Ok(())
        }
        AdbCmd::Show { target } => cmd_adb_show(lab_flag, target.name()),
        AdbCmd::Shell { target } => {
            let a = adb_runtime(lab_flag, target.name(), dispatch::Mode::Interactive)?;
            adb::exec_shell(a.adb.as_deref(), a.serial.as_deref())
        }
        AdbCmd::Run { target, args } => {
            let a = adb_runtime(lab_flag, target.as_deref(), dispatch::Mode::Reexec)?;
            let mut rest = vec!["shell".to_string()];
            rest.extend(args);
            std::process::exit(adb::run_passthrough(
                a.adb.as_deref(),
                a.serial.as_deref(),
                &rest,
            )?);
        }
        AdbCmd::Screencap { target, out } => {
            // Remote channel + a real --out path: `--out` must mean the
            // invoking machine's filesystem, so run the remote screencap with
            // `--out -` and stream the PNG into the local file instead of
            // re-execing verbatim (which would write it on the control
            // host) — mirrors `video shot` above.
            if out != "-" {
                let lab = load_for_read(lab_flag)?;
                let target_name = resolve_single_target(&lab, target.name())?;
                let rt = lab
                    .resolved_target(&target_name)
                    .ok_or_else(|| error::target_not_found(&target_name))?;
                let host_name = model::channel_host(&rt, model::ChannelKind::Adb, None)?;
                if !lab.host(&host_name).is_local(&host_name) {
                    let sub = vec![
                        "adb".to_string(),
                        "screencap".to_string(),
                        target_name.clone(),
                        "--out".to_string(),
                        "-".to_string(),
                    ];
                    let code = dispatch::dispatch_stdout_to_file(
                        &lab,
                        &target_name,
                        &host_name,
                        &sub,
                        &out,
                    )?;
                    if code == 0 {
                        eprintln!("saved to {out}");
                    }
                    std::process::exit(code);
                }
            }
            let a = adb_runtime(lab_flag, target.name(), dispatch::Mode::Reexec)?;
            adb::screencap(a.adb.as_deref(), a.serial.as_deref(), &out)
        }
        AdbCmd::Input { target, args } => {
            let a = adb_runtime(lab_flag, target.as_deref(), dispatch::Mode::Reexec)?;
            let mut rest = vec!["shell".to_string(), "input".to_string()];
            rest.extend(args);
            std::process::exit(adb::run_passthrough(
                a.adb.as_deref(),
                a.serial.as_deref(),
                &rest,
            )?);
        }
        AdbCmd::Devices { host } => cmd_adb_devices(lab_flag, host.as_deref()),
    }
}

fn cmd_adb_show(lab_flag: Option<&str>, target: Option<&str>) -> Result<()> {
    let a = adb_runtime(lab_flag, target, dispatch::Mode::Reexec)?;
    println!("serial\t{}", a.serial.as_deref().unwrap_or("(sole device)"));
    println!("adb\t{}", a.adb.as_deref().unwrap_or(adb::DEFAULT_ADB));
    // Best-effort device state — don't fail `show` when the device is offline.
    let av = adb::argv(
        a.adb.as_deref(),
        a.serial.as_deref(),
        &["get-state".to_string()],
    );
    match std::process::Command::new(&av[0]).args(&av[1..]).output() {
        Ok(o) if o.status.success() => {
            println!("state\t{}", String::from_utf8_lossy(&o.stdout).trim());
        }
        Ok(o) => {
            let msg = String::from_utf8_lossy(&o.stderr);
            let msg = msg.trim();
            println!(
                "state\t{}",
                if msg.is_empty() { "unreachable" } else { msg }
            );
        }
        Err(_) => println!("state\t(adb not installed)"),
    }
    Ok(())
}

/// `adb devices -l` on a host (local by default) — discovery for lab authoring,
/// so it doesn't require a configured adb channel.
fn cmd_adb_devices(lab_flag: Option<&str>, host: Option<&str>) -> Result<()> {
    let rest = vec!["devices".to_string(), "-l".to_string()];
    let host = host.unwrap_or(model::LOCAL);
    let resolved = resolve_host(lab_flag, host)?;
    if resolved.is_local(host) {
        std::process::exit(adb::run_passthrough(None, None, &rest)?);
    }
    let mut argv = vec![adb::DEFAULT_ADB.to_string()];
    argv.extend(rest);
    let code = ssh::run_passthrough(&resolved, &argv, &[])?;
    if code == error::SSH_TRANSPORT_FAILURE {
        return Err(error::unreachable_host(host, error::ssh_255_message(host)).into());
    }
    std::process::exit(code);
}

// ── rendering helpers ───────────────────────────────────────────────────────

fn normalize_sense(sense: Option<&str>) -> Result<Option<String>> {
    match sense {
        None => Ok(None),
        Some(s) if s.eq_ignore_ascii_case("none") => Ok(None),
        Some(s) => {
            let v = s.to_ascii_lowercase();
            if !model::VALID_SENSE_SIGNALS.contains(&v.as_str()) {
                bail!(
                    "Unknown sense signal '{s}'. Valid: {}, none",
                    model::VALID_SENSE_SIGNALS.join(", ")
                );
            }
            Ok(Some(v))
        }
    }
}

fn fields_str(fields: &[(&'static str, String)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("  ")
}

fn channel_name(ch: &ResolvedChannel) -> String {
    if ch.name == ch.kind.as_str() {
        ch.kind.as_str().to_string()
    } else {
        format!("{} {}", ch.kind.as_str(), ch.name)
    }
}

fn channel_label(ch: &ResolvedChannel) -> String {
    let fields = fields_str(&ch.fields);
    let tail = if fields.is_empty() {
        String::new()
    } else {
        format!("  {fields}")
    };
    format!("{} @{}{tail}", channel_name(ch), ch.host)
}

fn target_headline(rt: &ResolvedTarget) -> String {
    let hosts = rt.hosts();
    if hosts.len() > 1 {
        format!("{}  (spans {})", rt.name, hosts.join(", "))
    } else if let Some(h) = hosts.first() {
        format!("{}  @{h}", rt.name)
    } else {
        rt.name.clone()
    }
}

fn print_resolved_target(rt: &ResolvedTarget) {
    println!("Target: {}", target_headline(rt));
    println!("  default host  {}", rt.default_host);
    if let Some(description) = &rt.description {
        println!("  description   {description}");
    }
    if rt.channels.is_empty() {
        println!("  channels      (none)");
    } else {
        for ch in &rt.channels {
            println!("  channel       {}", channel_label(ch));
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn video_wait_timeout_range_is_validated_before_dispatch() {
        for command in ["shot", "read"] {
            for value in ["0", "60000"] {
                assert!(
                    Cli::try_parse_from(["panio", "video", command, "--timeout", value]).is_ok()
                );
            }
            for value in ["60001", "120000", "18446744073709551615"] {
                let error = Cli::try_parse_from(["panio", "video", command, "--timeout", value])
                    .err()
                    .expect("timeout must be rejected");
                assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
            }
        }
    }

    fn held_by(owner: &str) -> lease::Block {
        lease::Block {
            owner: owner.into(),
            until: "10:30 local".into(),
            message: format!("target is leased to {owner}"),
            cleanup_blocked: false,
        }
    }

    /// Daemon `(name, instance)` pairs; `blocked` leases only target `pi5`
    /// to someone else.
    fn lease_split(
        items: &[(&str, Option<&str>)],
        caller_holds: bool,
    ) -> (Vec<(String, Option<String>)>, Vec<LeaseSkip>) {
        let items = items
            .iter()
            .map(|(n, i)| (n.to_string(), i.map(str::to_string)))
            .collect();
        partition_leased(
            items,
            |d: &(String, Option<String>)| (d.0.clone(), d.1.clone()),
            |t| (t == "pi5" && !caller_holds).then(|| held_by("alice")),
        )
    }

    #[test]
    fn named_leased_daemon_refused() {
        let (allowed, skipped) = lease_split(&[("serialcap", Some("pi5"))], false);
        assert!(allowed.is_empty());
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].label(), "serialcap/pi5");
        let err = leased_refusal(&skipped[0]);
        let pe = err.downcast_ref::<error::PanioError>().unwrap();
        assert_eq!(pe.kind, error::Kind::TargetLeased);
    }

    #[test]
    fn all_skips_leased() {
        let (allowed, skipped) = lease_split(
            &[
                ("serialcap", Some("pi5")),
                ("hdmicap", Some("nuc")),
                ("hid", Some("pi5")),
            ],
            false,
        );
        assert_eq!(
            allowed,
            vec![("hdmicap".to_string(), Some("nuc".to_string()))]
        );
        assert_eq!(skipped.len(), 2);
        assert_eq!(
            skipped[0].line(),
            "skipped serialcap/pi5: leased to alice until 10:30 local"
        );
    }

    #[test]
    fn holder_can_stop() {
        let (allowed, skipped) = lease_split(&[("serialcap", Some("pi5"))], true);
        assert_eq!(allowed.len(), 1);
        assert!(skipped.is_empty());
    }

    #[test]
    fn unleased_unchanged() {
        let (allowed, skipped) = lease_split(
            &[
                ("serialcap", Some("nuc")),
                ("zigplug", None),
                ("cambrionix", None),
            ],
            false,
        );
        assert_eq!(allowed.len(), 3);
        assert!(skipped.is_empty());
    }

    #[test]
    fn host_singletons_never_checked() {
        let (allowed, skipped) = lease_split(&[("zigplug", Some("pi5"))], false);
        assert_eq!(allowed.len(), 1);
        assert!(skipped.is_empty());
    }

    #[test]
    fn a_leased_netboot_session_is_refused_by_name_and_skipped_by_all() {
        let named = lease_split(&[("netbootd", Some("pi5"))], false);
        assert!(named.0.is_empty());
        assert_eq!(named.1[0].label(), "netbootd/pi5");
        assert_eq!(
            named.1[0].line(),
            "skipped netbootd/pi5: leased to alice until 10:30 local"
        );
        let err = leased_refusal(&named.1[0]);
        let pe = err.downcast_ref::<error::PanioError>().unwrap();
        assert_eq!(pe.kind, error::Kind::TargetLeased);

        let (allowed, skipped) = lease_split(
            &[("netbootd", Some("nuc")), ("netbootd", Some("pi5"))],
            false,
        );
        assert_eq!(
            allowed,
            vec![("netbootd".to_string(), Some("nuc".to_string()))]
        );
        assert_eq!(skipped.len(), 1);
    }

    #[test]
    fn skipped_netboot_sessions_are_excluded_from_the_stray_sweep() {
        let st = |target: &str, dhcp, tftp| {
            (
                target.to_string(),
                state::NetbootState {
                    target: target.into(),
                    dhcp_pid: dhcp,
                    tftp_pid: tftp,
                    started_at: 0.0,
                    interface: "eth0".into(),
                    tftp_root: "/t".into(),
                    engine: "rust".into(),
                },
            )
        };
        let netboots = vec![st("pi5", 100, 101), st("nuc", 200, 0)];
        let kept = vec!["nuc".to_string()];
        assert_eq!(skipped_netboot_pids(&netboots, &kept), vec![100, 101]);
        assert!(skipped_netboot_pids(&netboots, &["pi5".into(), "nuc".into()]).is_empty());
    }

    fn orphan_lab() -> Lab {
        toml::from_str(
            r#"
[targets.pi5]
[[targets.pi5.serial]]
name = "console"
device = "/dev/ttyUSB-pi5"
baud = 115200

[targets.nuc]
[targets.nuc.video]
device = "/dev/video-nuc"
"#,
        )
        .expect("lab parses")
    }

    const SERIAL_ORPHAN: &str = "/home/u/.local/libexec/panio/bin/serialcap daemon \
        --interface console=/dev/ttyUSB-pi5@115200";
    const VIDEO_ORPHAN: &str =
        "/home/u/.local/libexec/panio/bin/hdmicap daemon --device /dev/video-nuc";

    #[test]
    fn orphans_are_matched_to_their_target_by_device() {
        let lab = orphan_lab();
        let s = daemons::untracked_of(10, SERIAL_ORPHAN).unwrap();
        let v = daemons::untracked_of(11, VIDEO_ORPHAN).unwrap();
        assert_eq!(orphan_target(&lab, &s).as_deref(), Some("pi5"));
        assert_eq!(orphan_target(&lab, &v).as_deref(), Some("nuc"));
        let other =
            daemons::untracked_of(12, "/x/serialcap daemon --interface c=/dev/else@9600").unwrap();
        assert_eq!(orphan_target(&lab, &other), None);
    }

    #[test]
    fn stop_all_leaves_an_orphan_of_a_leased_target() {
        let lab = orphan_lab();
        let strays = vec![
            (10, SERIAL_ORPHAN.to_string()),
            (11, VIDEO_ORPHAN.to_string()),
            (12, "/x/zigplug on 1".to_string()),
        ];
        let (kept, skipped) = partition_orphans(strays, Some(&lab), |t| {
            (t == "pi5").then(|| held_by("alice"))
        });
        let pids: Vec<i32> = kept.iter().map(|(p, _)| *p).collect();
        assert_eq!(pids, vec![11, 12]);
        assert_eq!(skipped.len(), 1);
        assert_eq!(
            skipped[0].line(),
            "skipped serialcap/pi5: leased to alice until 10:30 local"
        );
    }

    #[test]
    fn stop_all_without_a_lab_keeps_every_stray() {
        let strays = vec![(10, SERIAL_ORPHAN.to_string())];
        let (kept, skipped) = partition_orphans(strays, None, |_| Some(held_by("alice")));
        assert_eq!(kept.len(), 1);
        assert!(skipped.is_empty());
    }

    #[test]
    fn keepalive_interval_is_half_the_idle_timeout_capped_at_five_minutes() {
        let secs = |idle| keepalive_interval(idle).as_secs();
        assert_eq!(secs(1800), 300);
        assert_eq!(secs(400), 200);
        assert_eq!(secs(60), 30);
        assert_eq!(secs(2), 10);
        assert_eq!(secs(86_400), 300);
    }

    #[test]
    fn only_the_lease_checks_own_answer_is_a_loss() {
        assert!(matches!(classify_remote_read(0, ""), Tick::Ok));
        assert!(matches!(
            classify_remote_read(0, "note: something\n"),
            Tick::Ok
        ));
        // An unrelated warning is not a lease loss.
        assert!(matches!(
            classify_remote_read(0, "warning: video daemon is stale\n"),
            Tick::Ok
        ));
        let w = "warning: your lease on 'pi5' ended at 10:30 local (preempted by bob)\n";
        match classify_remote_read(0, w) {
            Tick::Lost(m) => {
                assert!(m.contains("preempted by bob"), "{m}");
                assert!(!m.starts_with("warning"), "{m}");
            }
            _ => panic!("a lease warning is a loss"),
        }
        let w = "warning: PANIO_LEASE does not match the current holder (bob) of 'pi5'\n";
        assert!(matches!(classify_remote_read(0, w), Tick::Lost(_)));
        let w = "warning: PANIO_LEASE is set but 'pi5' is not leased; running without a lease\n";
        assert!(matches!(classify_remote_read(0, w), Tick::Lost(_)));
        assert!(matches!(classify_remote_read(23, "refused\n"), Tick::Lost(m) if m == "refused"));
        // A network blip is not a loss.
        match classify_remote_read(255, "ssh: connect to host: timed out\n") {
            Tick::Fail(m) => assert!(m.contains("timed out"), "{m}"),
            _ => panic!("ssh failure must be a retryable failure"),
        }
        assert!(matches!(classify_remote_read(1, ""), Tick::Fail(m) if m == "exit 1"));
    }

    fn run_keepalive(
        ticks: Vec<Tick>,
        repeat: OnRepeat,
    ) -> (Keepalive, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let n = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = n.clone();
        let mut ticks = ticks.into_iter();
        let k = Keepalive::spawn(
            std::time::Duration::from_millis(10),
            move || {
                seen.fetch_add(1, Ordering::SeqCst);
                ticks.next().unwrap_or(Tick::Ok)
            },
            repeat,
        );
        (k, n)
    }

    #[test]
    fn a_lost_lease_makes_the_console_return_target_leased_not_exit() {
        let (k, n) = run_keepalive(
            vec![Tick::Ok, Tick::Lost("preempted".into())],
            OnRepeat::Warn,
        );
        let err = k.wait("pi5");
        let pe = err.downcast_ref::<error::PanioError>().expect("typed");
        assert_eq!(pe.kind, error::Kind::TargetLeased);
        assert!(err.to_string().contains("preempted"), "{err}");
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            n.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "stops after the loss"
        );
    }

    #[test]
    fn failed_ticks_are_retried_and_never_reported_as_a_loss() {
        use std::sync::atomic::Ordering;
        let fails = (0..5).map(|_| Tick::Fail("ssh down".into())).collect();
        let (k, n) = run_keepalive(fails, OnRepeat::Warn);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while n.load(Ordering::SeqCst) < 6 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            n.load(Ordering::SeqCst) >= 6,
            "it kept retrying past 3 failures"
        );
        assert!(k.ended.try_recv().is_err(), "no exit was requested");
    }

    #[test]
    fn a_local_console_that_cannot_read_its_lease_exits_internal_not_23() {
        let fails = (0..3)
            .map(|_| Tick::Fail("cannot read the lease: eio".into()))
            .collect();
        let (k, _) = run_keepalive(fails, OnRepeat::Exit);
        let err = k.wait("pi5");
        let pe = err.downcast_ref::<error::PanioError>().expect("typed");
        assert_eq!(pe.kind, error::Kind::Internal);
        assert!(err.to_string().contains("cannot read the lease"), "{err}");
        // Two failures then success resets the count.
        let ticks = vec![
            Tick::Fail("x".into()),
            Tick::Fail("x".into()),
            Tick::Ok,
            Tick::Fail("x".into()),
            Tick::Fail("x".into()),
        ];
        let (k, n) = run_keepalive(ticks, OnRepeat::Exit);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(n.load(std::sync::atomic::Ordering::SeqCst) > 5);
        assert!(k.ended.try_recv().is_err(), "a reset count must not exit");
    }

    #[test]
    fn keepalive_ticks_until_dropped() {
        use std::sync::atomic::Ordering;
        let (k, n) = run_keepalive(vec![], OnRepeat::Warn);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while n.load(Ordering::SeqCst) < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(n.load(Ordering::SeqCst) >= 3, "the keepalive never ticked");
        drop(k);
        std::thread::sleep(std::time::Duration::from_millis(100));
        let after = n.load(Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            n.load(Ordering::SeqCst),
            after,
            "it kept ticking after drop"
        );
    }

    /// The read/mutating split of the spec table, row by row.
    #[test]
    fn access_table_matches_spec() {
        use lease::Access::{Mutating, Read, Unchecked};
        let rows: &[(&str, lease::Access)] = &[
            ("serial log t", Read),
            ("serial evidence t", Read),
            ("serial wait t --epoch e --since 0", Read),
            ("serial status t", Read),
            ("serial show t", Read),
            ("serial connect t", Mutating),
            ("serial watch t", Mutating),
            ("serial stop t", Mutating),
            ("serial send t hello", Mutating),
            ("serial send -t t hello", Mutating),
            ("serial transact -t t --until x hello", Mutating),
            ("serial dtr t", Mutating),
            ("serial reset t", Mutating),
            ("serial devices", Unchecked),
            ("serial add c -t t --device /dev/x", Unchecked),
            ("video shot t", Read),
            ("video read t", Read),
            ("video show t", Read),
            ("video watch t", Mutating),
            ("video stop t", Mutating),
            ("video preview t", Mutating),
            ("video devices", Unchecked),
            ("netboot status t", Read),
            ("netboot logs t", Read),
            ("netboot tftp-root t", Read),
            ("netboot start t", Mutating),
            ("netboot stop t", Mutating),
            ("netboot devices", Unchecked),
            ("netif status t", Read),
            ("netif mode off t", Mutating),
            ("netif down-hard t", Mutating),
            ("power-state t", Read),
            ("power-meter t", Read),
            ("power on t", Mutating),
            ("power off t", Mutating),
            ("power-cycle t", Mutating),
            ("usb state -t t", Read),
            ("usb attach-host -t t", Mutating),
            ("usb attach-target -t t", Mutating),
            ("action list -t t", Read),
            ("action run -t t x", Mutating),
            ("adb show t", Read),
            ("adb screencap t", Read),
            ("adb shell t", Mutating),
            ("adb run -t t devices", Mutating),
            ("adb input -t t tap 1 1", Mutating),
            ("adb devices", Unchecked),
            ("doctor t", Read),
            ("hid send -t t x", Mutating),
            ("hid serve t", Mutating),
            ("hid stop t", Mutating),
            ("console t", Mutating),
            ("daemons list", Unchecked),
            ("daemons stop --all", Unchecked),
            ("lease status t", Unchecked),
            ("lease acquire t", Unchecked),
            ("config show", Unchecked),
            ("host list", Unchecked),
            ("target list", Unchecked),
            ("discover", Unchecked),
            ("setup", Unchecked),
            ("helper", Unchecked),
            ("skill", Unchecked),
            ("mcp", Unchecked),
            ("power set -t t --on-cmd true", Unchecked),
        ];
        for (line, want) in rows {
            let argv = std::iter::once("panio").chain(line.split_whitespace());
            let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(lease_scope(&cli.command).0, *want, "{line}");
        }
    }

    #[test]
    fn remote_failure_keeps_the_lease_refusal_code() {
        let e = remote_failure(23, "pi5", "leased".into());
        assert_eq!(error::classify(&e).kind.exit_code(), 23);
        let e = remote_failure(77, "pi5", "x".into());
        assert_eq!(error::classify(&e).kind.exit_code(), 109);
    }

    /// Where the target comes from: named either way, or the sole one.
    #[test]
    fn lease_scope_names_the_target() {
        let scope = |line: &str| {
            let argv = std::iter::once("panio").chain(line.split_whitespace());
            let cli = Cli::try_parse_from(argv).unwrap();
            match lease_scope(&cli.command).1 {
                LeaseScope::Named(n) => Some(n.to_string()),
                _ => None,
            }
        };
        assert_eq!(scope("power on pi5").as_deref(), Some("pi5"));
        assert_eq!(scope("power on -t pi5").as_deref(), Some("pi5"));
        assert_eq!(scope("serial send pi5 hello").as_deref(), Some("pi5"));
        assert_eq!(scope("serial send -t pi5 hello").as_deref(), Some("pi5"));
        assert_eq!(scope("serial send hello"), None);
        assert_eq!(scope("hid send -t pi5 x").as_deref(), Some("pi5"));
    }
    use super::*;

    /// `power-cycle` waits for power to come back (#259): the reader is
    /// called until it says on, and not again after.
    #[test]
    fn wait_for_power_on_polls_until_on() {
        let mut calls = 0;
        let on = wait_for_power_on(
            || {
                calls += 1;
                Ok(calls >= 3)
            },
            std::time::Duration::from_millis(1),
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        assert!(on);
        assert_eq!(calls, 3);
    }

    /// Forwarding a successful hook's stderr is best-effort: a failing
    /// sink must not fail the state read (F1).
    #[test]
    fn forward_state_hook_stderr_ignores_write_errors() {
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // Must not panic or propagate; reaching here is the assertion.
        forward_state_hook_stderr(&mut FailingWriter, b"warning\n");
        let mut ok: Vec<u8> = Vec::new();
        forward_state_hook_stderr(&mut ok, b"warning\n");
        assert_eq!(ok, b"warning\n");
    }

    #[test]
    fn wait_for_power_on_gives_up_at_the_deadline() {
        let start = std::time::Instant::now();
        let on = wait_for_power_on(
            || Ok(false),
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(50),
        )
        .unwrap();
        assert!(!on);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    /// A state_cmd that never reports on is `timeout` (exit 22): the cycle
    /// may still finish, so the outcome is unknown.
    #[cfg(unix)]
    #[test]
    fn confirm_power_on_times_out_as_timeout() {
        let lock = actions::hook_lock("nuc", actions::LOCK_WAIT).unwrap();
        let err = confirm_power_on(
            &lock,
            "echo off",
            "nuc",
            None,
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(50),
        )
        .unwrap_err();
        let pe = error::classify(&err);
        assert_eq!(pe.kind, error::Kind::Timeout, "{err:#}");
        assert_eq!(pe.kind.exit_code(), 22);
    }

    /// A lab file for the power-level tests (#302): `t` has default hooks and
    /// a `hard` level with only some of its own.
    fn power_levels_lab(dir: &std::path::Path, extra: &str) -> String {
        let path = dir.join("lab.toml");
        std::fs::write(
            &path,
            format!(
                "[targets.t.power]\ncycle_cmd = \"true\"\non_cmd = \"true\"\n\
                 off_cmd = \"true\"\nstate_cmd = \"echo on\"\n\
                 [targets.t.power.levels.hard]\n{extra}"
            ),
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    /// Each verb resolves `--level`: an unknown level and a level without the
    /// verb's hook are `not_configured` naming the level, never a fallback to
    /// the default level's hook. Fails before any hook runs.
    #[test]
    fn power_verbs_refuse_a_level_without_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let lab = power_levels_lab(dir.path(), "cycle_cmd = \"true\"\n");
        let lab = Some(lab.as_str());
        let not_configured = |r: Result<()>, want: &[&str]| {
            let e = r.unwrap_err();
            let pe = error::classify(&e);
            assert_eq!(pe.kind, error::Kind::NotConfigured, "{e:#}");
            for w in want {
                assert!(format!("{e:#}").contains(w), "{e:#} lacks {w}");
            }
        };
        not_configured(
            cmd_power_on(lab, Some("t"), Some("hard")),
            &[
                "no on_cmd configured for 't' power level 'hard'",
                "--level hard --on-cmd",
            ],
        );
        not_configured(
            cmd_power_off(lab, Some("t"), Some("hard")),
            &["no off_cmd configured for 't' power level 'hard'"],
        );
        not_configured(
            cmd_power_state(lab, Some("t"), Some("hard")),
            &["no state_cmd configured for 't' power level 'hard'"],
        );
        not_configured(
            cmd_power_cycle(lab, Some("t"), Some("soft")),
            &["has no power level 'soft' (have: hard"],
        );
        // The default level's message is unchanged.
        let dir2 = tempfile::tempdir().unwrap();
        let path = dir2.path().join("lab.toml");
        std::fs::write(&path, "[targets.t.power]\nstate_cmd = \"echo on\"\n").unwrap();
        not_configured(
            cmd_power_on(path.to_str(), Some("t"), None),
            &["no on_cmd configured for 't' (panio power set -t t --on-cmd /path/to/script)"],
        );
    }

    /// `power-state` with levels: one line per level, default first, the
    /// verdict always the second word; an unreadable level is reported, not
    /// an error; a failed read fails the command after every line; nothing
    /// readable at all is the default level's own error.
    #[cfg(unix)]
    #[test]
    fn power_state_reports_every_level() {
        assert_eq!(power_state_line("pi5", None, Ok(true)), "Power ON  (pi5)");
        assert_eq!(
            power_state_line("pi5", Some("hard"), Ok(false)),
            "Power OFF  (pi5, level hard)"
        );
        assert_eq!(
            power_state_line("pi5", Some("pmic"), Err(LevelState::Unconfigured)),
            "Power UNKNOWN  (pi5, level pmic: no state_cmd)"
        );
        let _guard = daemons::RUNTIME_BASE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let base = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("PANIO_RUNTIME_BASE");
        // Safe: serialized by RUNTIME_BASE_LOCK; restored below.
        unsafe { std::env::set_var("PANIO_RUNTIME_BASE", base.path()) };
        let parse = |s: &str| model::parse(s).unwrap();
        let ok = power_state_all_levels(
            &parse(
                "[targets.t.power]\nstate_cmd = \"echo on\"\n\
                 [targets.t.power.levels.hard]\nstate_cmd = \"echo off\"\n\
                 [targets.t.power.levels.pmic]\non_cmd = \"true\"\n",
            ),
            "t",
        );
        let failed = power_state_all_levels(
            &parse(
                "[targets.t.power]\nstate_cmd = \"echo on\"\n\
                 [targets.t.power.levels.hard]\nstate_cmd = \"exit 3\"\n",
            ),
            "t",
        );
        let nothing = power_state_all_levels(
            &parse("[targets.t.power]\n[targets.t.power.levels.hard]\non_cmd = \"true\"\n"),
            "t",
        );
        match prev {
            Some(p) => unsafe { std::env::set_var("PANIO_RUNTIME_BASE", p) },
            None => unsafe { std::env::remove_var("PANIO_RUNTIME_BASE") },
        }
        ok.unwrap();
        let e = failed.unwrap_err();
        assert_eq!(error::classify(&e).kind, error::Kind::HelperFailed, "{e:#}");
        let e = nothing.unwrap_err();
        assert_eq!(
            error::classify(&e).kind,
            error::Kind::NotConfigured,
            "{e:#}"
        );
        assert!(
            format!("{e:#}").contains("no power serial_interface"),
            "{e:#}"
        );
    }

    /// `--version` is the stamped release version when the build had one,
    /// and never the bare manifest placeholder when it did not.
    #[test]
    fn version_is_the_stamp_or_says_it_is_a_dev_build() {
        use clap::CommandFactory;
        let rendered = Cli::command().render_version();
        assert!(rendered.starts_with("panio "), "{rendered}");
        match option_env!("PANIO_VERSION") {
            Some(v) => assert_eq!(rendered.trim(), format!("panio {v}")),
            None => assert_eq!(
                rendered.trim(),
                format!(
                    "panio {} (unversioned dev build)",
                    env!("CARGO_PKG_VERSION")
                )
            ),
        }
    }

    /// `main()`'s top-level `eprintln!("{e:#}")` (anyhow's *alternate* Display)
    /// prints the whole `.context()` chain; the old plain `{e}` printed only
    /// the outermost message and silently dropped every cause a command added
    /// on the way up (Review low #7). `main()` itself can't be unit-tested
    /// (it calls `std::process::exit`), so this pins the exact formatting
    /// distinction it now relies on.
    #[test]
    fn error_alternate_display_includes_the_full_context_chain() {
        use anyhow::Context;
        let err = Err::<(), _>(anyhow!("root cause"))
            .context("middle step")
            .context("outer command")
            .unwrap_err();
        let short = format!("{err}");
        let full = format!("{err:#}");
        assert_eq!(short, "outer command", "plain Display is outermost only");
        for part in ["outer command", "middle step", "root cause"] {
            assert!(full.contains(part), "{part:?} missing from {full:?}");
        }
        assert_ne!(full, short, "{{e:#}} must show more than {{e}}");
    }

    fn endpoint(port: u16, token: Option<&str>) -> daemons::Endpoint {
        daemons::Endpoint {
            pid: 1,
            port,
            token: token.map(str::to_string),
        }
    }

    fn ticket(serial: bool, hid: bool) -> Ticket {
        Ticket {
            ticket: "T1".into(),
            expires_in: 120,
            serial,
            hid,
        }
    }

    /// The URL carries the ticket and the page's switches, and no daemon
    /// token, even though the endpoint has one (#293).
    #[test]
    fn dashboard_url_carries_a_ticket_never_a_token() {
        let video = endpoint(1000, Some("s3cr3t"));
        let (links, warnings) =
            console_links("dut", &ticket(true, true), true, Some("con sole"), true);
        assert!(warnings.is_empty(), "{warnings:?}");
        let url = dashboard_url(&video, "T1", &links);
        assert_eq!(
            url,
            "http://127.0.0.1:1000/?ticket=T1&serial=proxy&interface=con%20sole&hid=proxy"
        );
        assert!(!url.contains("s3cr3t") && !url.contains("token="), "{url}");
        // Printed, since a used or expired ticket grants nothing.
        let msg = console_message(true, None, &url, 120);
        assert!(msg.contains(&url), "{msg}");
    }

    /// A video daemon that cannot reach a leg the target has drops that leg
    /// from the page and says why, instead of a pane that only ever fails.
    #[test]
    fn console_links_warn_about_legs_the_daemon_cannot_proxy() {
        let (links, warnings) = console_links("dut", &ticket(false, false), true, None, true);
        assert!(!links.serial && !links.hid);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("serial terminal disabled"),
            "{warnings:?}"
        );
        assert!(warnings[1].contains("panio video stop dut"), "{warnings:?}");
        // Nothing the target lacks is warned about, or turned on.
        let (links, warnings) = console_links("dut", &ticket(true, true), false, None, false);
        assert!(!links.serial && !links.hid && warnings.is_empty());
        assert_eq!(
            dashboard_url(&endpoint(1, None), "T", &links),
            "http://127.0.0.1:1/?ticket=T&serial=none"
        );
    }

    /// Over SSH, and when no browser could be launched, the link itself is
    /// printed with how long it lasts.
    #[test]
    fn console_message_prints_the_link_with_its_lifetime() {
        let url = "http://127.0.0.1:1000/?ticket=T1&serial=none";
        let hint = ssh_forward_hint("bench1", &[1000]);
        let msg = console_message(false, Some(&hint), url, 120);
        assert!(
            msg.contains("ssh -N -L 1000:127.0.0.1:1000 bench1"),
            "{msg}"
        );
        assert!(msg.ends_with(url), "{msg}");
        assert!(msg.contains("expires in 2 minutes"), "{msg}");
        let msg = console_message(false, None, url, 90);
        assert!(msg.contains("Could not launch a browser"), "{msg}");
        assert!(msg.contains("expires in 90 seconds"), "{msg}");
    }

    /// Against a daemon from before #293, minting fails with what to do,
    /// rather than an opaque 404.
    #[test]
    fn mint_ticket_explains_an_old_daemon() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = crate::stubhttp::serve_one(
            listener,
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        );
        let e = mint_ticket("dut", " on bench1", &endpoint(port, Some("t"))).unwrap_err();
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /ticket "), "{request}");
        assert!(request.contains("Bearer t"), "{request}");
        let msg = e.to_string();
        assert!(msg.contains("predates single-use dashboard links"), "{msg}");
        assert!(msg.contains("panio video stop dut"), "{msg}");
    }

    /// Any one of the variables sshd sets marks an SSH session; an empty value
    /// (a shell that cleared it with `SSH_TTY=`) does not.
    #[test]
    fn ssh_session_is_detected_from_sshd_variables() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(!in_ssh_session(env(&[])));
        assert!(in_ssh_session(env(&[("SSH_CONNECTION", "a 1 b 22")])));
        assert!(in_ssh_session(env(&[("SSH_CLIENT", "a 1 22")])));
        assert!(in_ssh_session(env(&[("SSH_TTY", "/dev/pts/3")])));
        assert!(!in_ssh_session(env(&[("SSH_TTY", "")])));
        assert!(!in_ssh_session(env(&[("DISPLAY", ":0")])));
    }

    /// Every port the dashboard URL names is forwarded to the same number, so
    /// the URL works unchanged on the far end; no token appears in the hint.
    #[test]
    fn ssh_forward_hint_forwards_every_port_to_the_same_number() {
        let hint = ssh_forward_hint("bench1", &[1000, 2000, 3000]);
        assert!(
            hint.contains(
                "ssh -N -L 1000:127.0.0.1:1000 -L 2000:127.0.0.1:2000 \
                 -L 3000:127.0.0.1:3000 bench1"
            ),
            "{hint}"
        );
        assert!(!hint.contains("token"), "{hint}");
    }

    /// The `video show` daemon line — the command the issue names, and the one
    /// an agent runs constantly. Rendered by its own function so this executes
    /// the real thing; before, a one-word revert put the token back with the
    /// whole suite still green.
    #[test]
    fn video_show_daemon_line_never_carries_the_token() {
        let ep = endpoint(1000, Some("s3cr3t"));
        let line = video_show_daemon_line(&ep.base_url(), "");
        assert_eq!(line, "daemon\trunning at http://127.0.0.1:1000");
        assert!(!line.contains("s3cr3t"), "{line}");
        assert!(!line.contains("token="), "{line}");
        // The stale marker still rides along, and still carries no token.
        let stale = video_show_daemon_line(&ep.base_url(), " (stale)");
        assert!(stale.ends_with(" (stale)"), "{stale}");
        assert!(!stale.contains("s3cr3t"), "{stale}");
        // The openable form, for contrast: same endpoint, token attached.
        assert_eq!(ep.http_url("/"), "http://127.0.0.1:1000/?token=s3cr3t");
    }

    /// `panio helper` (#300): placement flags are panio's only before the
    /// helper name. Everything after it is the helper's, so a helper's own
    /// `-t`, `-i` or `--help` is never taken by panio, with or without `--`.
    #[test]
    fn helper_flags_after_the_name_belong_to_the_helper() {
        let helper = |argv: &[&str]| {
            let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            match cli.command {
                Command::Helper {
                    host,
                    target,
                    channel,
                    interface,
                    command,
                } => (host, target, channel, interface, command),
                _ => panic!("{argv:?}: parsed as a different command"),
            }
        };
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();

        let (host, target, channel, _, command) = helper(&[
            "panio",
            "helper",
            "-t",
            "pi5",
            "--channel",
            "power",
            "--",
            "cambrionix",
            "-d",
            "/dev/ttyUSB0",
            "state",
        ]);
        assert_eq!(
            (host, target.as_deref(), channel.as_deref()),
            (None, Some("pi5"), Some("power"))
        );
        assert_eq!(command, s(&["cambrionix", "-d", "/dev/ttyUSB0", "state"]));

        let (host, target, _, interface, command) = helper(&[
            "panio",
            "helper",
            "serialcap",
            "log",
            "-i",
            "console",
            "-t",
            "x",
        ]);
        assert_eq!((host, target, interface), (None, None, None));
        assert_eq!(
            command,
            s(&["serialcap", "log", "-i", "console", "-t", "x"])
        );

        let (.., command) = helper(&["panio", "helper", "cambrionix", "--help"]);
        assert_eq!(command, s(&["cambrionix", "--help"]));

        let (host, .., command) =
            helper(&["panio", "helper", "--host", "bench1", "zigplug", "list"]);
        assert_eq!(host.as_deref(), Some("bench1"));
        assert_eq!(command, s(&["zigplug", "list"]));

        assert!(helper(&["panio", "helper"]).4.is_empty());
        // --channel needs -t; --host and -t are two answers to one question.
        assert!(Cli::try_parse_from(["panio", "helper", "--channel", "power"]).is_err());
        assert!(Cli::try_parse_from(["panio", "helper", "--host", "a", "-t", "b"]).is_err());
    }

    /// The re-exec'd `helper` puts `--` before the name, so the remote parser
    /// cannot take the helper's flags, even if it is an older panio whose
    /// `helper` still parsed flags after the name.
    #[test]
    fn helper_remote_argv_separates_the_helper() {
        let args = vec!["--help".to_string()];
        assert_eq!(
            helper_remote_argv(Some("serialcap"), &args),
            vec!["helper", "--", "serialcap", "--help"]
        );
        assert_eq!(helper_remote_argv(None, &[]), vec!["helper"]);
    }

    /// `video preview --open` is the form that keeps the token off the
    /// terminal; without it the flag is false and the URL is printed. The
    /// target still takes either spelling (#203).
    #[test]
    fn video_preview_parses_the_open_flag() {
        let preview = |argv: &[&str]| {
            let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            match cli.command {
                Command::Video {
                    cmd: VideoCmd::Preview { target, open },
                } => (target.name().map(str::to_string), open),
                _ => panic!("{argv:?}: parsed as a different command"),
            }
        };
        assert_eq!(
            preview(&["panio", "video", "preview", "--open"]),
            (None, true)
        );
        assert_eq!(
            preview(&["panio", "video", "preview", "dut"]),
            (Some("dut".to_string()), false)
        );
        assert_eq!(
            preview(&["panio", "video", "preview", "-t", "dut", "--open"]),
            (Some("dut".to_string()), true)
        );
    }

    /// `video preview --open` must be refused when the target's video channel
    /// is on another host, and allowed when it is here (#196).
    ///
    /// A remote channel re-execs the whole argv on the control host, `--open`
    /// included, so without this gate the browser opens on the bench machine —
    /// silently, while the caller is told it opened. That is the shape of
    /// failure nobody reports: nothing errors, a window just never appears.
    ///
    /// Parsing the flag was pinned; acting on it was not, and the refusal is
    /// one `if` away from being deleted with the suite still green. This drives
    /// `refuse_remote_open` itself, through a real lab file on disk, so the
    /// host resolution it does is executed rather than described.
    #[test]
    fn video_preview_open_is_refused_when_the_channel_is_on_another_host() {
        let dir = tempfile::tempdir().unwrap();

        let remote = dir.path().join("remote.toml");
        std::fs::write(
            &remote,
            "[hosts.bench]\n\
             ssh = \"u@bench\"\n\
             [targets.dut]\n\
             host = \"bench\"\n\
             [targets.dut.video]\n\
             device = \"/dev/video0\"\n",
        )
        .unwrap();
        let err = refuse_remote_open(remote.to_str(), Some("dut"))
            .expect_err("a video channel on 'bench' must refuse --open")
            .to_string();
        assert!(err.contains("bench"), "{err}");
        // The refusal has to name a way through, or it is just a wall: both
        // `console` (which forwards the ports) and plain `preview`.
        assert!(err.contains("panio console dut"), "{err}");
        assert!(err.contains("panio video preview dut"), "{err}");

        // The same target with its video channel here is not refused — the
        // gate must not cost a local operator the flag.
        let local = dir.path().join("local.toml");
        std::fs::write(
            &local,
            "[hosts.here]\n\
             ssh = \"local\"\n\
             [targets.dut]\n\
             host = \"here\"\n\
             [targets.dut.video]\n\
             device = \"/dev/video0\"\n",
        )
        .unwrap();
        refuse_remote_open(local.to_str(), Some("dut"))
            .expect("a local video channel must still accept --open");
    }

    /// The dashboard URL carries the video daemon's token for the page itself
    /// and each other daemon's complete WebSocket URL — that daemon's token
    /// inside, encoded as one value — so the page can authenticate to all
    /// A target with only a KVM (video + hid) is a console: it runs on the
    /// video channel's host, and the page is told there is no serial (#223).
    #[test]
    fn console_host_accepts_a_target_without_serial() {
        let lab = model::parse(
            "[hosts.bench]\nssh = \"u@bench\"\n\
             [targets.t]\n\
             [targets.t.video]\nhost = \"bench\"\ndevice = \"/dev/video0\"\n",
        )
        .unwrap();
        let rt = lab.resolved_target("t").unwrap();
        assert_eq!(
            console_host(&rt, None).unwrap(),
            ("bench".to_string(), false)
        );
        // Asking for an interface it cannot have is still an error, in
        // channel_host's words.
        let e = console_host(&rt, Some("console")).unwrap_err().to_string();
        assert!(
            e.contains("no serial interface 'console' (have: none)"),
            "{e}"
        );
    }

    /// With a serial channel the rule is unchanged: serial and video must
    /// share a host, and the console runs there with its serial leg.
    #[test]
    fn console_host_still_requires_serial_and_video_on_one_host() {
        let split = model::parse(
            "[hosts.bench]\nssh = \"u@bench\"\n\
             [targets.t]\n\
             [[targets.t.serial]]\nname = \"console\"\ndevice = \"/dev/ttyUSB0\"\n\
             [targets.t.video]\nhost = \"bench\"\ndevice = \"/dev/video0\"\n",
        )
        .unwrap();
        let rt = split.resolved_target("t").unwrap();
        let e = console_host(&rt, None).unwrap_err().to_string();
        assert!(e.contains("on one host"), "{e}");

        let together = model::parse(
            "[hosts.bench]\nssh = \"u@bench\"\n\
             [targets.t]\nhost = \"bench\"\n\
             [[targets.t.serial]]\nname = \"console\"\ndevice = \"/dev/ttyUSB0\"\n\
             [targets.t.video]\ndevice = \"/dev/video0\"\n",
        )
        .unwrap();
        let rt = together.resolved_target("t").unwrap();
        assert_eq!(
            console_host(&rt, None).unwrap(),
            ("bench".to_string(), true)
        );
    }

    // Regression: the per-channel runtime helpers must use the same
    // self-identification as the dispatch layer ([`model::Host::is_local`]).
    // A host that is local only by FQDN (not the bare `local` sentinel) was
    // rejected by an earlier raw `host != "local"` compare, which broke every
    // runtime command (power/serial/video/netboot/hid/adb) on an
    // FQDN-identified control host even though `doctor` reported it healthy.
    #[test]
    fn channel_is_local_recognizes_fqdn_host() {
        let Some(fqdn) = model::local_fqdn() else {
            return; // hostname -f unavailable; covered by model's own tests
        };
        let lab = model::parse(&format!(
            "[hosts.dev]\n\
             ssh = \"dev.ssh.alias\"\n\
             hostname = \"{fqdn}\"\n\
             [targets.t]\n\
             host = \"dev\"\n\
             [targets.t.video]\n\
             device = \"/dev/video0\"\n"
        ))
        .unwrap();
        // The video channel inherits the target's default host "dev", which is
        // local by FQDN even though its ssh field is an alias, not "local".
        assert!(channel_is_local(&lab, None, "dev"));
    }

    #[test]
    fn channel_is_local_rejects_remote_host() {
        let lab = model::parse("[hosts.bench]\nssh = \"u@bench\"\n[targets.t]\nhost = \"bench\"\n")
            .unwrap();
        assert!(!channel_is_local(&lab, None, "bench"));
        // An explicit per-channel host overrides the target default.
        assert!(!channel_is_local(&lab, Some("bench"), "local"));
    }

    #[test]
    fn channel_is_local_honors_local_sentinel() {
        let lab = model::Lab::default();
        assert!(channel_is_local(&lab, Some(model::LOCAL), "somehost"));
        assert!(channel_is_local(&lab, None, model::LOCAL));
    }

    // A target with a console but no DTR opt-in (the pi5 shape: power is a
    // cycle_cmd hook, J2 DTR unwired) must REFUSE `serial dtr`/`reset` instead
    // of silently toggling the lone console — and the error must redirect to the
    // real power method and the console-reboot path.
    #[test]
    fn dtr_refuses_target_without_power_button_optin() {
        let lab = model::parse(
            "[targets.pi5]\n\
             [[targets.pi5.serial]]\n\
             name = \"console\"\n\
             device = \"/dev/ttyUSB0\"\n\
             [targets.pi5.power]\n\
             cycle_cmd = \"zigplug cycle\"\n",
        )
        .unwrap();
        let err = resolve_dtr_interface(&lab, "pi5", None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no DTR power-button interface configured"),
            "{err}"
        );
        assert!(err.contains("power-cycle pi5"), "{err}");
        assert!(err.contains("serial send pi5"), "{err}");
        assert!(err.contains("--power-button"), "{err}");
    }

    // An explicit `-i` does NOT bypass the opt-in: choosing an un-opted-in
    // interface by name still refuses (with the interface-specific hint).
    #[test]
    fn dtr_explicit_interface_still_requires_optin() {
        let lab = model::parse(
            "[targets.t]\n\
             [[targets.t.serial]]\n\
             name = \"console\"\n\
             device = \"/dev/ttyUSB0\"\n",
        )
        .unwrap();
        let err = resolve_dtr_interface(&lab, "t", Some("console"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("'console'"), "{err}");
        assert!(err.contains("power_button"), "{err}");
    }

    // With the opt-in declared, the interface resolves — both as the sole
    // power_button interface and when selected explicitly.
    #[test]
    fn dtr_resolves_opted_in_interface() {
        let lab = model::parse(
            "[targets.dut]\n\
             [[targets.dut.serial]]\n\
             name = \"console\"\n\
             device = \"/dev/ttyUSB0\"\n\
             power_button = true\n",
        )
        .unwrap();
        assert_eq!(resolve_dtr_interface(&lab, "dut", None).unwrap(), "console");
        assert_eq!(
            resolve_dtr_interface(&lab, "dut", Some("console")).unwrap(),
            "console"
        );
    }

    /// `daemons stop` / `restart` accept a daemon as `panio daemons` prints
    /// it: bare (every instance of that daemon) or `name[target]` (one).
    #[test]
    fn daemon_spec_parses_both_forms_and_matches_instances() {
        let bare = DaemonSpec::parse("serialcap");
        assert!(bare.matches("serialcap", Some("pi5")));
        assert!(bare.matches("serialcap", Some("nuc")));
        assert!(bare.matches("serialcap", None));
        assert!(!bare.matches("hdmicap", Some("pi5")));
        assert_eq!(bare.to_string(), "serialcap");

        let one = DaemonSpec::parse("serialcap[pi5]");
        assert_eq!(one.name, "serialcap");
        assert_eq!(one.instance.as_deref(), Some("pi5"));
        assert!(one.matches("serialcap", Some("pi5")));
        assert!(!one.matches("serialcap", Some("nuc")));
        assert!(!one.matches("serialcap", None));
        assert!(!one.matches("hdmicap", Some("pi5")));
        assert_eq!(one.to_string(), "serialcap[pi5]");

        // An unterminated bracket is just a (strange) bare name.
        let odd = DaemonSpec::parse("serialcap[pi5");
        assert_eq!(odd.name, "serialcap[pi5");
        assert!(odd.instance.is_none());
    }

    /// The `hid` discovery dir is served by whichever injector the lab names,
    /// so its process is recognised by either helper's name; every other
    /// daemon by its own.
    #[test]
    fn daemon_process_needles_cover_the_hid_injectors() {
        assert_eq!(daemon_process_needles("serialcap"), vec!["serialcap"]);
        assert_eq!(
            daemon_process_needles(HID_DAEMON),
            vec!["hidrig", "ch9329", "jetkvm"]
        );
    }

    /// `netboot logs --follow` must notice a daemon restart and reopen
    /// instead of reading a stalled handle forever (Review low #9). The
    /// decision is a pure function of what the loop can observe; Linux
    /// happily reuses an inode for a file recreated at the same path, so the
    /// shrunk-file signal is the one that matters in practice.
    #[test]
    fn log_follow_reopens_on_truncation_or_a_new_file_only() {
        // Same file, grown: keep reading.
        assert!(!log_was_replaced(Some(7), Some(7), 100, Some(150)));
        // Same file, same length: nothing happened.
        assert!(!log_was_replaced(Some(7), Some(7), 100, Some(100)));
        // Truncated in place (inode reused): reopen.
        assert!(log_was_replaced(Some(7), Some(7), 100, Some(0)));
        // Recreated as a different file: reopen even if it already grew past us.
        assert!(log_was_replaced(Some(7), Some(8), 100, Some(500)));
        // Momentarily missing (mid-recreate): keep the handle for now.
        assert!(!log_was_replaced(Some(7), None, 100, None));
        // No identity available on this platform at all: length still decides.
        assert!(log_was_replaced(None, None, 100, Some(10)));
    }

    /// The same decision driven by a real file: read to the end, truncate the
    /// file in place the way `daemons::create_log` does, and the loop's
    /// observations say "reopen".
    #[test]
    fn log_follow_notices_an_in_place_truncation() {
        use std::io::{Read, Seek, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.txt");
        std::fs::write(&path, "first daemon's output\n").unwrap();
        let mut f = std::fs::File::open(&path).unwrap();
        let mut sink = Vec::new();
        f.read_to_end(&mut sink).unwrap();
        let id = file_identity(&path);
        let pos = f.stream_position().unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(!log_was_replaced(id, file_identity(&path), pos, Some(len)));

        // create_log's truncate-on-open, then a shorter new log.
        let mut fresh = std::fs::File::create(&path).unwrap();
        fresh.write_all(b"new\n").unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(
            log_was_replaced(id, file_identity(&path), pos, Some(len)),
            "a truncated log must be reopened even when the inode is reused"
        );
    }

    /// `panio daemons` prints other processes' raw argv (the stray-helper
    /// listing); a control character in it — an ESC-led terminal escape
    /// sequence, in particular — must not reach the terminal unescaped
    /// (Review low #12).
    #[test]
    fn escape_control_chars_neutralizes_terminal_escapes_and_leaves_text_alone() {
        assert_eq!(
            escape_control_chars("\x1b[2J\x07bell\r\n"),
            "\\x1b[2J\\x07bell\\x0d\\x0a"
        );
        assert_eq!(
            escape_control_chars("zigplug -d /dev/x on 1"),
            "zigplug -d /dev/x on 1"
        );
        // Non-ASCII text is untouched — only control characters are escaped.
        assert_eq!(escape_control_chars("café"), "café");
    }

    /// The gate in front of every `daemons stop` signal, run against a real
    /// process: this one is alive and its command line names the test
    /// binary — and does not name `netbootd`.
    #[test]
    fn pid_runs_one_of_checks_the_live_command_line() {
        let me = std::process::id() as i32;
        let exe = std::env::current_exe().unwrap();
        let exe_name = exe.file_name().unwrap().to_string_lossy().into_owned();
        assert!(pid_runs_one_of(
            me,
            &["definitely-not-this".to_string(), exe_name]
        ));
        assert!(!pid_runs_one_of(me, &["netbootd".to_string()]));
    }

    /// `daemons stop 'hid[t]'` refused a live jetkvm daemon ("no longer
    /// running hidrig/ch9329") because the hid needles named only the two
    /// older helpers. Run a real process whose command line names `jetkvm`
    /// and check the gate lets the signal through. A shell script, run as
    /// `sh <dir>/jetkvm`, rather than a renamed copy of `sleep`: on hosts
    /// where `sleep` is a multi-call coreutils binary it dispatches on its
    /// own name, so a copy called `jetkvm` exits at once (CI, Linux).
    #[cfg(unix)]
    #[test]
    fn hid_needles_match_a_running_jetkvm() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("jetkvm");
        std::fs::write(&fake, "while :; do sleep 1; done\n").unwrap();
        let mut child = std::process::Command::new("sh").arg(&fake).spawn().unwrap();
        let pid = child.id() as i32;
        let needles = daemon_process_needles(HID_DAEMON);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut ok = false;
        while !ok && std::time::Instant::now() < deadline {
            ok = pid_runs_one_of(pid, &needles);
            if !ok {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        child.kill().unwrap();
        let _ = child.wait();
        assert!(ok, "a running jetkvm must pass the hid identity check");
    }

    // Regression (#203): the config verbs took `-t/--target` and the runtime
    // verbs took the target positionally, so `netboot stop -t pi5` failed with
    // "unexpected argument '-t'" — while `resolve_single_target` told the user
    // to "specify one with -t". Every runtime verb now flattens `TargetArg`,
    // which accepts either spelling and refuses both at once.

    /// Every runtime verb that takes an optional target, as the argv prefix
    /// that reaches it. The list is the test's own; a verb added without a
    /// line here is simply uncovered, which is why the parse assertions below
    /// are cheap enough to keep the list complete.
    const RUNTIME_VERBS: &[&[&str]] = &[
        &["console"],
        &["power-cycle"],
        &["power-state"],
        &["serial", "connect"],
        &["serial", "watch"],
        &["serial", "stop"],
        &["serial", "show"],
        &["serial", "status"],
        &["serial", "evidence"],
        &["serial", "wait", "--epoch", "capture-a", "--since", "0"],
        &["serial", "log"],
        &["serial", "dtr"],
        &["serial", "reset"],
        &["video", "watch"],
        &["video", "stop"],
        &["video", "shot"],
        &["video", "read"],
        &["video", "preview"],
        &["video", "show"],
        &["netboot", "start"],
        &["netboot", "stop"],
        &["netboot", "status"],
        &["netboot", "logs"],
        &["netboot", "tftp-root"],
        &["netif", "mode", "link"],
        &["netif", "down-hard"],
        &["netif", "status"],
        &["power", "on"],
        &["power", "off"],
        &["hid", "serve"],
        &["hid", "stop"],
        &["adb", "shell"],
        &["adb", "screencap"],
    ];

    fn parse(argv: &[&str]) -> Result<Cli, clap::Error> {
        let mut full = vec!["panio"];
        full.extend_from_slice(argv);
        Cli::try_parse_from(full)
    }

    /// The merge every runtime verb goes through. Four combinations, one
    /// place: there is no per-verb merge left to get wrong.
    #[test]
    fn target_arg_takes_either_spelling_and_prefers_neither() {
        let pos = TargetArg {
            target_pos: Some("pi5".into()),
            target: None,
        };
        let flag = TargetArg {
            target_pos: None,
            target: Some("pi5".into()),
        };
        assert_eq!(pos.name(), Some("pi5"));
        assert_eq!(flag.name(), Some("pi5"));
        assert_eq!(TargetArg::default().name(), None);
        // Both at once is refused by clap before this is reached (see
        // `every_runtime_verb_refuses_both_spellings_at_once`), so the merge
        // never has to arbitrate between two different names.
    }

    /// The bug, on every verb that had it: `-t` and `--target` must parse
    /// wherever the positional does.
    #[test]
    fn every_runtime_verb_accepts_both_target_spellings() {
        for verb in RUNTIME_VERBS {
            for spelling in [vec!["pi5"], vec!["-t", "pi5"], vec!["--target", "pi5"]] {
                let mut argv = verb.to_vec();
                argv.extend(spelling.iter().copied());
                parse(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            }
            // Naming no target stays legal: a lab with one target needs none.
            parse(verb).unwrap_or_else(|e| panic!("{verb:?} (no target): {e}"));
        }
    }

    /// Both spellings at once is a clean clap error, not a silent precedence
    /// rule the reader has to know about.
    #[test]
    fn every_runtime_verb_refuses_both_spellings_at_once() {
        for verb in RUNTIME_VERBS {
            let mut argv = verb.to_vec();
            argv.extend(["pi5", "-t", "pi5"]);
            let err = parse(&argv)
                .err()
                .unwrap_or_else(|| panic!("{argv:?} must be refused"));
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{argv:?}: {err}"
            );
        }
    }

    /// `resolve_single_target` tells the user to "specify one with -t" for
    /// every runtime verb. That advice was false for most of them; these are
    /// the verbs that print it, so `-t` has to work on each.
    #[test]
    fn the_multiple_targets_message_names_a_spelling_that_works() {
        let lab = model::parse(
            "[targets.a]\n[targets.a.power]\ncycle_cmd = \"true\"\n\
             [targets.b]\n[targets.b.power]\ncycle_cmd = \"true\"\n",
        )
        .expect("two-target lab");
        let err = resolve_single_target(&lab, None).unwrap_err().to_string();
        assert!(
            err.contains("-t"),
            "the message should name a spelling: {err}"
        );
        // ...and that spelling parses on the verbs that can print it.
        for verb in RUNTIME_VERBS {
            let mut argv = verb.to_vec();
            argv.extend(["-t", "a"]);
            parse(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        }
    }

    /// `netboot set` takes both link hooks as flags.
    #[test]
    fn netboot_set_parses_the_link_hook_flags() {
        let cli = parse(&[
            "netboot",
            "set",
            "-t",
            "pi5",
            "--link-down-cmd",
            "switchport -d sw1 --mgmt-port 8 port 3 off",
            "--link-up-cmd",
            "",
        ])
        .unwrap();
        match cli.command {
            Command::Netboot {
                cmd:
                    NetbootCmd::Set {
                        link_down_cmd,
                        link_up_cmd,
                        ..
                    },
            } => {
                assert_eq!(
                    link_down_cmd.as_deref(),
                    Some("switchport -d sw1 --mgmt-port 8 port 3 off")
                );
                assert_eq!(link_up_cmd.as_deref(), Some(""));
            }
            _ => panic!("not netboot set"),
        }
    }

    /// The three `netif vlan` verbs parse, `add` needs both flags, and the
    /// remote argv drops `--host`.
    #[test]
    fn netif_vlan_verbs_parse_and_build_remote_argv() {
        let vlan = |argv: &[&str]| -> NetifVlanCmd {
            match parse(argv)
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"))
                .command
            {
                Command::Netif {
                    cmd: NetifCmd::Vlan { cmd },
                } => cmd,
                _ => panic!("{argv:?}: not netif vlan"),
            }
        };
        let add = vlan(&[
            "netif", "vlan", "add", "--parent", "en7", "--tag", "11", "-H", "bench1",
        ]);
        assert_eq!(vlan_host(&add), Some("bench1"));
        assert_eq!(
            vlan_remote_argv(&add),
            ["netif", "vlan", "add", "--parent", "en7", "--tag", "11"]
        );
        assert!(parse(&["netif", "vlan", "add", "--parent", "en7"]).is_err());
        assert!(parse(&["netif", "vlan", "add", "--tag", "11"]).is_err());
        let rm = vlan(&["netif", "vlan", "rm", "--force", "vlan0"]);
        assert_eq!(vlan_host(&rm), None);
        assert_eq!(
            vlan_remote_argv(&rm),
            ["netif", "vlan", "rm", "--force", "--", "vlan0"]
        );
        let list = vlan(&["netif", "vlan", "list", "--host", "bench1"]);
        assert_eq!(vlan_remote_argv(&list), ["netif", "vlan", "list"]);
        // The full u16 range parses; the range check is netif::validate_vlan_tag.
        for tag in ["0", "4095", "65535"] {
            let cmd = vlan(&["netif", "vlan", "add", "--parent", "en7", "--tag", tag]);
            let NetifVlanCmd::Add { tag, .. } = cmd else {
                unreachable!()
            };
            assert!(netif::validate_vlan_tag(tag).is_err());
        }
        assert!(parse(&["netif", "vlan", "add", "--parent", "en7", "--tag", "65536"]).is_err());
    }

    /// The merged value is what the handler acts on, for both spellings.
    #[test]
    fn netboot_and_netif_handlers_see_the_merged_target() {
        let target_of = |argv: &[&str]| -> Option<String> {
            let cli = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            match cli.command {
                Command::Netboot { cmd } => match cmd {
                    NetbootCmd::Start { target }
                    | NetbootCmd::Stop { target }
                    | NetbootCmd::Status { target }
                    | NetbootCmd::TftpRoot { target }
                    | NetbootCmd::Logs { target, .. } => target.name().map(str::to_string),
                    _ => panic!("{argv:?}: not a netboot runtime verb"),
                },
                Command::Netif { cmd } => match cmd {
                    NetifCmd::Mode { target, .. }
                    | NetifCmd::DownHard { target }
                    | NetifCmd::Status { target } => target.name().map(str::to_string),
                    NetifCmd::Vlan { .. } => panic!("{argv:?}: netif vlan takes no target"),
                },
                _ => panic!("{argv:?}: not netboot or netif"),
            }
        };
        for verb in [
            vec!["netboot", "start"],
            vec!["netboot", "stop"],
            vec!["netboot", "status"],
            vec!["netboot", "logs"],
            vec!["netboot", "tftp-root"],
            vec!["netif", "mode", "link"],
            vec!["netif", "down-hard"],
            vec!["netif", "status"],
        ] {
            let mut pos = verb.clone();
            pos.push("pi5");
            let mut flag = verb.clone();
            flag.extend(["-t", "pi5"]);
            assert_eq!(
                target_of(&pos).as_deref(),
                Some("pi5"),
                "{verb:?} positional"
            );
            assert_eq!(target_of(&flag).as_deref(), Some("pi5"), "{verb:?} -t");
            assert_eq!(target_of(&verb), None, "{verb:?} with no target");
        }
    }

    /// `netboot logs` keeps its own short flags next to the shared `-t`.
    #[test]
    fn netboot_logs_keeps_tail_and_follow_alongside_target_flag() {
        let cli = parse(&["netboot", "logs", "-t", "pi5", "-n", "7", "-f"]).unwrap();
        let Command::Netboot {
            cmd:
                NetbootCmd::Logs {
                    target,
                    tail,
                    follow,
                },
        } = cli.command
        else {
            panic!("expected netboot logs");
        };
        assert_eq!(target.target_pos, None);
        assert_eq!(target.name(), Some("pi5"));
        assert_eq!(tail, 7);
        assert!(follow);
    }

    /// The config verbs are deliberately NOT part of this: they still require
    /// `-t` and still refuse a positional, because a command that creates or
    /// destroys configuration should not act on an implicit target.
    #[test]
    fn config_verbs_still_require_the_target_flag() {
        // Verbs whose only required argument is the target, so the positional
        // and missing-target assertions below are unambiguous.
        for verb in [
            vec!["netboot", "rm"],
            vec!["power", "rm"],
            vec!["hid", "rm"],
        ] {
            let mut flag = verb.clone();
            flag.extend(["-t", "pi5"]);
            parse(&flag).unwrap_or_else(|e| panic!("{flag:?}: {e}"));

            let mut pos = verb.clone();
            pos.push("pi5");
            assert!(
                parse(&pos).is_err(),
                "{pos:?} must not take the target positionally"
            );
            assert!(parse(&verb).is_err(), "{verb:?} must require --target");
        }
    }

    /// `video set --change-threshold` takes a byte: 0 and 255 parse, 256 and
    /// a negative number are refused by clap before any lab edit happens.
    #[test]
    fn video_set_change_threshold_must_fit_a_byte() {
        fn argv(n: &str) -> Vec<&str> {
            vec![
                "video",
                "set",
                "-t",
                "t",
                "-d",
                "x",
                "--change-threshold",
                n,
            ]
        }
        for ok in ["0", "16", "255"] {
            assert!(parse(&argv(ok)).is_ok(), "{ok} should parse");
        }
        for bad in ["256", "-1", "abc"] {
            assert!(parse(&argv(bad)).is_err(), "{bad} should be refused");
        }
    }
}
