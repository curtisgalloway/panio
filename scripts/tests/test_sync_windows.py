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

"""Tests for issue #440: scripts/sync-windows.sh keeps WINDOWS_DEST whole.

The remote shell splits the command line it is sent, so a checkout path with a
space must arrive quoted. Each case runs the real script with a stub `ssh` on
PATH that records its arguments; no host is contacted.
"""

import os
import pathlib
import shlex
import subprocess

import pytest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "sync-windows.sh"


def run(tmp_path, dest):
    """Run the script; return the process and ssh's arguments (None if unrun)."""
    log = tmp_path / "ssh-args"
    stub = tmp_path / "bin" / "ssh"
    stub.parent.mkdir()
    # Drain stdin so the local tar never sees a closed pipe.
    stub.write_text(
        "#!/usr/bin/env bash\nprintf '%s\\0' \"$@\" >\"$SSH_LOG\"\ncat >/dev/null\n"
    )
    stub.chmod(0o755)
    env = dict(
        os.environ,
        PATH=f"{stub.parent}{os.pathsep}{os.environ['PATH']}",
        SSH_LOG=str(log),
        WINDOWS_HOST="bench1",
        WINDOWS_DEST=dest,
    )
    env.pop("WINDOWS_SSH_AGENT", None)
    r = subprocess.run(
        ["bash", str(SCRIPT), "secret"],
        capture_output=True,
        text=True,
        check=False,
        env=env,
    )
    args = log.read_text().split("\0")[:-1] if log.exists() else None
    return r, args


@pytest.mark.parametrize("dest", ["C:/src/panio", "C:/Users/Test User/panio"])
def test_the_destination_is_one_double_quoted_argument(tmp_path, dest):
    r, args = run(tmp_path, dest)
    assert r.returncode == 0, r.stderr
    assert args[-2] == "bench1"
    # Double quotes specifically: cmd.exe does not group with single quotes.
    assert args[-1] == f'tar xzf - -C "{dest}"'
    assert shlex.split(args[-1]) == ["tar", "xzf", "-", "-C", dest]


@pytest.mark.parametrize("dest", ['C:/a" b/panio', "C:\\src\\panio\\"])
def test_a_path_that_would_break_the_quoting_is_refused(tmp_path, dest):
    r, args = run(tmp_path, dest)
    assert r.returncode == 2
    assert "WINDOWS_DEST" in r.stderr
    assert args is None, "nothing may be sent"
