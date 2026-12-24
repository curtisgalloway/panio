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
import sys

import pytest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "sync-windows.sh"
ON_WINDOWS = os.name == "nt"
# The stub-ssh cases run the script with a bare `bash`, which on a Windows
# runner can be WSL's launcher rather than Git Bash. They run in the Linux
# scripts job; the Windows job runs the cmd.exe case at the end instead.
POSIX_ONLY = pytest.mark.skipif(ON_WINDOWS, reason="runs in the Linux scripts job")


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


@POSIX_ONLY
@pytest.mark.parametrize("dest", ["C:/src/panio", "C:/Users/Test User/panio"])
def test_the_destination_is_one_double_quoted_argument(tmp_path, dest):
    r, args = run(tmp_path, dest)
    assert r.returncode == 0, r.stderr
    assert args[-2] == "bench1"
    # Double quotes specifically: cmd.exe does not group with single quotes.
    assert args[-1] == f'tar xzf - -C "{dest}"'
    assert shlex.split(args[-1]) == ["tar", "xzf", "-", "-C", dest]


@POSIX_ONLY
@pytest.mark.parametrize("dest", ['C:/a" b/panio', "C:\\src\\panio\\"])
def test_a_path_that_would_break_the_quoting_is_refused(tmp_path, dest):
    r, args = run(tmp_path, dest)
    assert r.returncode == 2
    assert "WINDOWS_DEST" in r.stderr
    assert args is None, "nothing may be sent"


# The cases above prove what the script sends. This one proves what Windows
# does with it, on a real Windows runner (the `windows` CI job). The script
# runs under Git Bash with its real local tar; the stub `ssh` hands the remote
# command to cmd.exe as `cmd.exe /c <command>`, the way Windows OpenSSH runs a
# command under its default shell, and cmd.exe finds the system tar
# (bsdtar, System32) as it would on the bench host. No sshd is involved, so
# this covers the remote shell's parsing, not SSH itself.


# Runs on the Windows side: rebuild the raw command line sshd would pass to
# cmd.exe. A string argument reaches CreateProcess verbatim, which is what
# matters: cmd.exe must do its own splitting of the quoted path.
REMOTE_SHELL = """\
import os, subprocess, sys
sysdir = os.path.join(os.environ["SYSTEMROOT"], "System32")
env = dict(os.environ, PATH=sysdir + os.pathsep + os.environ["PATH"])
r = subprocess.run("cmd.exe /d /c " + sys.argv[1], stdin=sys.stdin.buffer, env=env)
sys.exit(r.returncode)
"""


def git_bash():
    """Git for Windows' bash; plain `bash` may resolve to WSL's launcher."""
    import shutil

    git = shutil.which("git")
    assert git, "git is required on the Windows runner"
    root = pathlib.Path(git).resolve().parents[1]
    bash = root / "bin" / "bash.exe"
    assert bash.exists(), f"no Git Bash at {bash}"
    return str(bash)


@pytest.mark.skipif(not ON_WINDOWS, reason="needs cmd.exe and the Windows tar")
@pytest.mark.parametrize("leaf", ["panio", "Test User/panio"])
def test_windows_cmd_extracts_into_the_destination(tmp_path, leaf):
    dest = tmp_path / "dest" / leaf
    dest.mkdir(parents=True)
    helper = tmp_path / "remote_shell.py"
    helper.write_text(REMOTE_SHELL)
    stub = tmp_path / "bin" / "ssh"
    stub.parent.mkdir()
    stub.write_text('#!/usr/bin/env bash\nexec "$PY" "$HELPER" "${!#}"\n', newline="\n")
    env = dict(
        os.environ,
        PY=sys.executable,
        HELPER=str(helper),
        WINDOWS_HOST="bench1",
        WINDOWS_DEST=dest.as_posix(),
    )
    env.pop("WINDOWS_SSH_AGENT", None)
    bindir = stub.parent.as_posix()
    r = subprocess.run(
        [
            git_bash(),
            "-c",
            f'PATH="$(cygpath -u "{bindir}"):$PATH" exec bash "$0" secret',
            SCRIPT.as_posix(),
        ],
        capture_output=True,
        text=True,
        check=False,
        env=env,
        cwd=ROOT,
    )
    assert r.returncode == 0, r.stdout + r.stderr
    assert (dest / "secret" / "Cargo.toml").is_file(), sorted(
        str(p.relative_to(tmp_path)) for p in tmp_path.rglob("*")
    )[:40]
    if " " in leaf:
        # The split halves of a broken command would land beside dest.
        assert not (tmp_path / "dest" / "Test").exists()
