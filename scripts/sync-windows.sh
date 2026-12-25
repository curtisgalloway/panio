#!/usr/bin/env bash
# Copyright 2026 The Panio Authors
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Sync crate sources to the Windows bench host for a build there.
#
# Usage: WINDOWS_HOST=<ssh host> WINDOWS_DEST=<path on host> \
#          scripts/sync-windows.sh <crate-dir> [crate-dir...]
#
# A crate-dir is a path from the repo root: cli, secret, helpers/hdmicap.
#
# WINDOWS_HOST is the ssh destination (a hostname or an ~/.ssh/config alias) and
# WINDOWS_DEST the checkout on it, in the forward-slash form the host's tar takes
# (e.g. C:/src/panio, or "C:/Users/Test User/panio"; spaces are fine). Both come from the environment and have no default:
# the real values name private infrastructure, which does not belong in the
# repo (AGENTS.md, "Never commit private infrastructure").
#
# Excludes target/ deliberately: the build dirs are gigabytes and the transfer
# stalls the SSH session long before it finishes. Only sources, manifests and
# lockfiles cross the wire; the host keeps its own target/.
#
# WINDOWS_SSH_AGENT points ssh at a session-scoped agent (see the homelab-ssh
# skill) so a locked 1Password desktop app cannot interrupt a long build.
set -euo pipefail

if [ -z "${WINDOWS_HOST:-}" ] || [ -z "${WINDOWS_DEST:-}" ] || [ "$#" -eq 0 ]; then
  echo "usage: WINDOWS_HOST=<ssh host> WINDOWS_DEST=<path on host> $0 <crate-dir> [crate-dir...]" >&2
  echo "  WINDOWS_HOST  ssh destination of the Windows bench host (no default)" >&2
  echo "  WINDOWS_DEST  checkout path on it, forward slashes, e.g. C:/src/panio (no default)" >&2
  exit 2
fi
HOST="$WINDOWS_HOST"
DEST="$WINDOWS_DEST"
# The path is sent inside double quotes (below). A `"` in it, or a backslash
# just before the closing quote, would end or escape that quoting.
case "$DEST" in
  *'"'* | *\\)
    echo "error: WINDOWS_DEST must not contain a double quote or end in a backslash: $DEST" >&2
    exit 2
    ;;
esac
SSH_OPTS=(-o BatchMode=yes -o ServerAliveInterval=20)
[ -n "${WINDOWS_SSH_AGENT:-}" ] && SSH_OPTS+=(-o "IdentityAgent=${WINDOWS_SSH_AGENT}")
cd "$(dirname "$0")/.."
# $DEST is meant to expand here, on the client, into the remote command line.
# The escaped quotes are for the remote shell: without them it splits a path
# with spaces into several arguments (#440). Double quotes, because PowerShell
# and cmd.exe both group with them; cmd.exe takes single quotes literally.
# COPYFILE_DISABLE stops macOS tar adding an AppleDouble "._<name>" file
# beside every file that has extended attributes; the Windows side would
# otherwise end up with hundreds of stray ._ files. Other tars ignore it.
# shellcheck disable=SC2029
COPYFILE_DISABLE=1 tar czf - --exclude=target --exclude=.git "$@" \
  | ssh "${SSH_OPTS[@]}" "$HOST" "tar xzf - -C \"$DEST\""
