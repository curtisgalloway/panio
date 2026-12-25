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

"""Tests for scripts/ci-privacy.py, the docs/privacy.md guard.

Each case builds a small git repository, runs the real script against it as a
subprocess, and checks the exit status, which is the whole contract CI reads:
0 clean, 1 a violation, 2 an unreadable allowlist. Every check has a case
that must fail, so a checker that stops checking turns this suite red, and a
case that must pass, so a checker that cries wolf does too.
"""

import pathlib
import subprocess
import sys
import textwrap

import pytest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "ci-privacy.py"

ALLOWLIST = """
[components.shellyplug]
network = ["cargo:ureq"]
documented_as = "`shellyplug`"
purpose = "Shelly local HTTP API."

[[urls]]
host = "schemas.xmlsoap.org"
paths = ["helpers/amt/src/*.rs"]
reason = "XML namespace."
"""

POLICY = "# Privacy\n\n| `shellyplug` | Shelly plugs |\n"

CARGO_TOML = """
[package]
name = "shellyplug"
version = "0.1.0"

[dependencies]
anyhow = "1"
ureq = "2"
"""

CARGO_LOCK = """
version = 3

[[package]]
name = "anyhow"
version = "1.0.0"

[[package]]
name = "ureq"
version = "2.0.0"
"""

MAIN_RS = """
fn base(host: &str) -> String {
    format!("http://{host}")
}
"""


def git(repo, *args):
    subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)


def write(repo, rel, text):
    path = repo / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(textwrap.dedent(text))
    git(repo, "add", rel)


@pytest.fixture
def repo(tmp_path):
    git(tmp_path, "init", "-q")
    git(tmp_path, "config", "user.email", "test@example.com")
    git(tmp_path, "config", "user.name", "test")
    write(tmp_path, "scripts/privacy-allowlist.toml", ALLOWLIST)
    write(tmp_path, "docs/privacy-details.md", POLICY)
    write(tmp_path, "helpers/shellyplug/Cargo.toml", CARGO_TOML)
    write(tmp_path, "helpers/shellyplug/Cargo.lock", CARGO_LOCK)
    write(tmp_path, "helpers/shellyplug/src/main.rs", MAIN_RS)
    write(tmp_path, "mkdocs.yml", "site_name: Panio\n")
    return tmp_path


def run(repo, *args):
    return subprocess.run(
        [sys.executable, str(SCRIPT), "--root", str(repo), *args],
        capture_output=True,
        text=True,
    )


def assert_fails(repo, check):
    proc = run(repo)
    assert proc.returncode == 1, proc.stdout + proc.stderr
    assert f"title=privacy/{check}" in proc.stdout, proc.stdout


def assert_passes(repo):
    proc = run(repo)
    assert proc.returncode == 0, proc.stdout + proc.stderr


def test_this_repository_passes():
    proc = run(ROOT)
    assert proc.returncode == 0, proc.stdout + proc.stderr


def test_baseline_passes(repo):
    assert_passes(repo)


# --- telemetry ---------------------------------------------------------------


def test_transitive_telemetry_crate_fails(repo):
    write(
        repo,
        "helpers/shellyplug/Cargo.lock",
        CARGO_LOCK + '\n[[package]]\nname = "sentry-core"\nversion = "0.1.0"\n',
    )
    assert_fails(repo, "telemetry")


def test_self_update_crate_fails(repo):
    write(
        repo,
        "helpers/shellyplug/Cargo.lock",
        CARGO_LOCK + '\n[[package]]\nname = "self_update"\nversion = "0.1.0"\n',
    )
    assert_fails(repo, "telemetry")


def test_python_telemetry_package_fails(repo):
    write(
        repo,
        "helpers/zigplug/uv.lock",
        'version = 1\n\n[[package]]\nname = "posthog"\nversion = "3.0.0"\n',
    )
    assert_fails(repo, "telemetry")


def test_go_telemetry_module_fails(repo):
    write(
        repo,
        "helpers/jetkvm/go.sum",
        "go.opentelemetry.io/otel v1.0.0 h1:abc=\n",
    )
    assert_fails(repo, "telemetry")


def test_similar_name_passes(repo):
    # "segment" alone is not a telemetry library; neither is a name that
    # merely contains "sentry" after the start.
    write(
        repo,
        "helpers/shellyplug/Cargo.lock",
        CARGO_LOCK + '\n[[package]]\nname = "presentry"\nversion = "0.1.0"\n',
    )
    assert_passes(repo)


# --- trackers ----------------------------------------------------------------


def test_tracker_host_in_docs_fails(repo):
    write(
        repo,
        "docs/overrides/main.html",
        '<script src="https://www.googletagmanager.com/gtag/js"></script>\n',
    )
    assert_fails(repo, "trackers")


def test_mkdocs_analytics_fails(repo):
    write(
        repo,
        "mkdocs.yml",
        "site_name: Panio\nextra:\n  analytics:\n    provider: google\n",
    )
    assert_fails(repo, "trackers")


# --- network -----------------------------------------------------------------


def test_unlisted_network_crate_fails(repo):
    write(repo, "helpers/shellyplug/Cargo.toml", CARGO_TOML + 'reqwest = "0.12"\n')
    assert_fails(repo, "network")


def test_renamed_network_crate_fails(repo):
    write(
        repo,
        "helpers/shellyplug/Cargo.toml",
        CARGO_TOML + 'http = { package = "reqwest", version = "0.12" }\n',
    )
    assert_fails(repo, "network")


def test_new_helper_with_network_fails(repo):
    write(
        repo,
        "helpers/newplug/Cargo.toml",
        '[package]\nname = "newplug"\n\n[dependencies]\nureq = "2"\n',
    )
    assert_fails(repo, "network")


def test_std_net_in_shipped_code_fails(repo):
    write(repo, "helpers/kasaplug/src/main.rs", "use std::net::TcpStream;\n")
    assert_fails(repo, "network")


def test_std_net_in_unit_tests_passes(repo):
    write(
        repo,
        "helpers/shellyplug/src/rpc.rs",
        "fn f() {}\n\n#[cfg(test)]\nmod tests {\n    use std::net::TcpListener;\n}\n",
    )
    assert_passes(repo)


def test_go_net_http_import_fails(repo):
    write(repo, "helpers/jetkvm/main.go", 'package main\n\nimport (\n\t"net/http"\n)\n')
    assert_fails(repo, "network")


def test_python_urllib_fails(repo):
    write(repo, "helpers/zigplug/src/zigplug/cli.py", "import urllib.request\n")
    assert_fails(repo, "network")


def test_listed_component_missing_from_policy_fails(repo):
    write(repo, "docs/privacy-details.md", "# Privacy\n")
    assert_fails(repo, "network")


def test_network_in_test_dir_passes(repo):
    write(repo, "helpers/shellyplug/tests/live.rs", "use std::net::TcpListener;\n")
    assert_passes(repo)


# --- urls --------------------------------------------------------------------


def test_public_url_in_shipped_code_fails(repo):
    write(
        repo,
        "helpers/shellyplug/src/update.rs",
        'const URL: &str = "https://api.github.com/repos/x/y/releases";\n',
    )
    assert_fails(repo, "urls")


@pytest.mark.parametrize(
    "url", ["stun:stun.l.google.com:19302", "turns:turn.example.net", "stun://stun.l.google.com"]
)
def test_public_ice_server_fails(repo, url):
    # pion takes ICE servers as "stun:host:port", with no "//".
    write(repo, "helpers/jetkvm/ice.go", f'package main\n\nvar s = "{url}"\n')
    if "example.net" in url:
        assert_passes(repo)
    else:
        assert_fails(repo, "urls")


@pytest.mark.parametrize(
    "host",
    [
        "127.0.0.1:8080",
        "localhost",
        "[::1]:9",
        "192.0.2.10",
        "10.0.0.5",
        "192.168.99.1:8123",
        "shelly.local",
        "amt-host.example:16993",
        "example.com",
        "target-machine",
    ],
)
def test_local_and_documentation_hosts_pass(repo, host):
    write(repo, "helpers/shellyplug/src/doc.rs", f'const U: &str = "http://{host}/x";\n')
    assert_passes(repo)


def test_url_in_comment_passes(repo):
    write(
        repo,
        "helpers/shellyplug/src/doc.rs",
        "//! Protocol: <https://shelly-api-docs.shelly.cloud/gen2/>\n"
        "// see https://github.com/foo/bar\n",
    )
    assert_passes(repo)


def test_url_in_tooling_passes(repo):
    write(repo, "scripts/ci-local.sh", "curl https://sh.rustup.rs\n")
    assert_passes(repo)


def test_allowlisted_url_passes_only_in_its_paths(repo):
    line = 'const NS: &str = "http://schemas.xmlsoap.org/ws/2004/08/addressing";\n'
    write(repo, "helpers/amt/src/rpc.rs", line)
    assert_passes(repo)
    write(repo, "helpers/shellyplug/src/rpc.rs", line)
    assert_fails(repo, "urls")


# --- listen ------------------------------------------------------------------


def test_wildcard_bind_fails(repo):
    write(
        repo,
        "helpers/shellyplug/src/serve.rs",
        'fn f() { let _ = std::net::TcpListener::bind("0.0.0.0:0"); }\n',
    )
    write(
        repo,
        "scripts/privacy-allowlist.toml",
        ALLOWLIST.replace('["cargo:ureq"]', '["cargo:ureq", "rust:std::net"]'),
    )
    assert_fails(repo, "listen")


def test_unspecified_bind_fails(repo):
    write(
        repo,
        "helpers/jetkvm/serve.go",
        'package main\n\nfunc f() { http.ListenAndServe(":8080", nil) }\n',
    )
    assert_fails(repo, "listen")


def test_listen_all_component_passes(repo):
    write(
        repo,
        "helpers/netbootd/src/http.rs",
        "fn f() { let a = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 80); }\n",
    )
    write(
        repo,
        "scripts/privacy-allowlist.toml",
        ALLOWLIST
        + '\n[components.netbootd]\nnetwork = []\ndocumented_as = "`shellyplug`"\n'
        'listen_all = true\npurpose = "netboot servers"\n',
    )
    assert_passes(repo)


# --- allowlist ---------------------------------------------------------------


def test_unreadable_allowlist_exits_2(repo):
    write(repo, "scripts/privacy-allowlist.toml", "[components.x\n")
    assert run(repo).returncode == 2


def test_url_entry_without_reason_exits_2(repo):
    write(
        repo,
        "scripts/privacy-allowlist.toml",
        ALLOWLIST + '\n[[urls]]\nhost = "a.com"\npaths = ["*"]\n',
    )
    assert run(repo).returncode == 2


def test_allowlist_change_warns(repo):
    git(repo, "commit", "-q", "-m", "base")
    base = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=repo, capture_output=True, text=True
    ).stdout.strip()
    write(
        repo,
        "scripts/privacy-allowlist.toml",
        ALLOWLIST + '\n[[urls]]\nhost = "a.com"\npaths = ["x"]\nreason = "r"\n',
    )
    git(repo, "commit", "-q", "-m", "widen")
    proc = run(repo, "--base", base)
    assert proc.returncode == 0, proc.stdout
    assert "::warning title=Privacy allowlist changed" in proc.stdout
