#!/usr/bin/env python3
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

"""Fail the build when a change drifts from docs/privacy.md.

The privacy policy promises no telemetry, no update checks, and network
traffic only to places the user chose. This script checks the parts of that
promise a machine can check without false alarms:

1. telemetry   No lockfile or manifest names a telemetry, analytics,
               crash-reporting or self-update package (TELEMETRY below).
2. trackers    No tracked file names a known analytics or tracking host, and
               mkdocs.yml configures no analytics.
3. network     Each component's network libraries and standard-library network
               APIs are the ones scripts/privacy-allowlist.toml lists for it,
               and the component is named on the privacy page.
4. urls        A URL in shipped code points at a host that cannot reach the
               internet (loopback, private, documentation, reserved names), or
               the allowlist names it with a reason.
5. listen      Only components marked `listen_all` bind every interface.

It does not prove the code is private; review still does that. It makes the
changes a reviewer must look at impossible to miss: a new network library, a
new public URL, a new wildcard listener.

Exit status: 0 clean, 1 violations found, 2 the allowlist could not be read.
Stdlib only (Python >= 3.11 for tomllib).

Usage: ci-privacy.py [--root DIR] [--base SHA]
  --base SHA  also warn (never fail) when the PR changes the allowlist.
"""

import argparse
import fnmatch
import ipaddress
import os
import pathlib
import re
import subprocess
import sys
import tomllib

ALLOWLIST = "scripts/privacy-allowlist.toml"
POLICY = "docs/privacy-details.md"  # default privacy_guide

# Files that name the patterns below on purpose.
SELF = {
    "scripts/ci-privacy.py",
    ALLOWLIST,
    "scripts/tests/test_ci_privacy.py",
}

# Paths that never ship: tooling, packaging, CI, design notes, tests.
NOT_SHIPPED_PREFIXES = (
    ".github/",
    "docs/",
    "evals/",
    "logs/",
    "notes/",
    "packaging/",
    "scripts/",
)
TEST_PATH = re.compile(
    r"(^|/)(tests?|testdata|fixtures)/|_test\.go$|_tests?\.rs$|(^|/)test_[^/]*\.py$"
)

SOURCE_EXT = {".rs", ".go", ".py", ".sh", ".swift", ".m", ".js", ".html", ".htm"}

# --- 1. telemetry packages ---------------------------------------------------
# Exact names, or a prefix ending in "*". Matched case-insensitively against
# every package in every lockfile, so a transitive dependency counts too.
TELEMETRY = {
    "cargo": [
        "sentry*", "opentelemetry*", "tracing-opentelemetry", "datadog*",
        "dd-trace*", "newrelic*", "posthog*", "mixpanel*", "amplitude*",
        "rudderanalytics", "segment-analytics", "analytics-rs", "bugsnag*",
        "rollbar*", "appinsights", "google-analytics*", "axiom-rs",
        "update-informer", "self_update", "self-update", "check-latest",
        "check_latest", "update-notifier*", "crates_io_api",
    ],
    "pypi": [
        "sentry-sdk", "raven", "opentelemetry-*", "posthog", "mixpanel",
        "analytics-python", "segment-analytics-python", "rudder-sdk-python",
        "amplitude-analytics", "bugsnag", "rollbar", "datadog", "ddtrace",
        "newrelic", "scarf-sdk", "update-checker", "outdated",
    ],
    "go": [
        "github.com/getsentry/*", "go.opentelemetry.io/*", "github.com/datadog/*",
        "gopkg.in/datadog/*", "github.com/newrelic/*", "github.com/posthog/*",
        "github.com/segmentio/analytics-go*", "github.com/rollbar/*",
        "github.com/bugsnag/*", "github.com/rhysd/go-github-selfupdate",
        "github.com/creativeprojects/go-selfupdate", "github.com/minio/selfupdate",
    ],
}

# --- 2. tracking hosts -------------------------------------------------------
TRACKER_HOSTS = [
    "google-analytics.com", "googletagmanager.com", "analytics.google.com",
    "doubleclick.net", "plausible.io", "cdn.segment.com", "api.segment.io",
    "mixpanel.com", "amplitude.com", "posthog.com", "hotjar.com",
    "static.cloudflareinsights.com", "stats.wp.com", "sentry.io",
    "browser-intake-datadoghq.com", "cdn.usefathom.com", "simpleanalytics.com",
    "cloud.umami.is", "matomo.cloud", "clarity.ms", "scarf.sh",
]
TRACKER_RE = re.compile(
    r"(?<![A-Za-z0-9.-])(?:[A-Za-z0-9-]+\.)*("
    + "|".join(re.escape(h) for h in TRACKER_HOSTS)
    + r")(?![A-Za-z0-9-])",
    re.IGNORECASE,
)
TEXT_EXT = SOURCE_EXT | {
    ".md", ".toml", ".yml", ".yaml", ".json", ".css", ".txt", ".cfg", ".ini",
    ".xml", ".ps1", ".mod",
}

# --- 3. network libraries ----------------------------------------------------
NETWORK_LIBS = {
    "cargo": {
        "reqwest", "ureq", "hyper", "hyper-util", "isahc", "surf", "attohttpc",
        "curl", "awc", "actix-web", "axum", "warp", "rocket", "poem", "tide",
        "tiny_http", "tungstenite", "tokio-tungstenite", "async-tungstenite",
        "rumqttc", "paho-mqtt", "lettre", "ssh2", "russh", "snmp2", "socket2",
        "pnet", "pnet_datalink", "trust-dns-resolver", "hickory-resolver",
        "quinn", "libp2p", "zeroconf", "mdns-sd",
    },
    "pypi": {
        "requests", "httpx", "urllib3", "aiohttp", "websockets",
        "websocket-client", "pycurl", "paho-mqtt", "fastapi", "flask",
        "uvicorn", "tornado", "twisted", "zeroconf", "grpcio",
    },
    "go": {
        "github.com/coder/websocket", "nhooyr.io/websocket",
        "github.com/gorilla/websocket", "github.com/pion/webrtc/v4",
        "github.com/pion/webrtc/v3", "github.com/pion/ice/v4",
        "github.com/pion/ice/v2", "golang.org/x/net",
        "google.golang.org/grpc", "github.com/gin-gonic/gin",
        "github.com/labstack/echo/v4",
    },
}
RUST_STD_NET = re.compile(r"\b(?:std|tokio|async_std)::net\b|\b(?:TcpStream|TcpListener|UdpSocket)\b")
GO_NET_IMPORT = re.compile(r'^\s*(?:import\s+)?(?:\w+\s+)?"(net|net/http)"', re.M)
PY_NET_IMPORT = re.compile(
    r"^\s*(?:import|from)\s+(socket|urllib\.request|http\.client|http\.server|"
    r"ftplib|smtplib|xmlrpc\.client)\b",
    re.M,
)

# --- 4. URLs -----------------------------------------------------------------
URL_RE = re.compile(
    r"\b(?:https?|wss?|ftp|tftp|stuns?|turns?|mqtts?|grpcs?)://"
    r"(?:[^\s/\"'@<>]*@)?(\[[0-9A-Fa-f:.]+\]|[A-Za-z0-9._-]+)"
)
# ICE servers are written "stun:host:port" (RFC 7064/7065), with no "//".
ICE_RE = re.compile(r"[\"'`](?:stuns?|turns?):(?!//)(\[[0-9A-Fa-f:.]+\]|[A-Za-z0-9._-]+)")
LOCAL_SUFFIXES = (
    ".example", ".test", ".invalid", ".localhost", ".local", ".lan",
    ".internal", ".home.arpa",
)
EXAMPLE_DOMAINS = ("example.com", "example.net", "example.org")
DOC_NETS = [
    ipaddress.ip_network(n)
    for n in (
        "192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24", "2001:db8::/32",
        "192.168.99.0/24",
    )
]
COMMENT_PREFIXES = ("//", "#", "/*", "*", "<!--", "--")

# --- 5. wildcard listeners ---------------------------------------------------
# A wildcard address literal anywhere, or the UNSPECIFIED constant on a line
# that builds a socket address or binds (elsewhere it is a placeholder value).
LISTEN_ALL_RE = re.compile(
    r"[\"']0\.0\.0\.0(?::[0-9{]|[\"'])|[\"']\[::\](?::|[\"'])|[\"']::[\"']|"
    r"Ipv[46]Addr::UNSPECIFIED.*\b(?:SocketAddr|bind|listen)|"
    r"\b(?:SocketAddr|bind|listen)[\w:]*\(.*Ipv[46]Addr::UNSPECIFIED|"
    # Go: net.Listen("tcp", ":8080") and http.ListenAndServe(":8080", h).
    r"\bListen\w*\((?:\"\w+\",\s*)?\":[0-9]"
)


class Report:
    def __init__(self):
        self.errors = 0

    def error(self, check, msg, path=None, line=None):
        self.errors += 1
        params = []
        if path:
            params.append(f"file={path}")
            if line:
                params.append(f"line={line}")
        params.append(f"title=privacy/{check}")
        print(f"::error {','.join(params)}::{msg}")

    @staticmethod
    def warning(title, msg):
        print(f"::warning title={title}::{msg}")


def tracked_files(root):
    try:
        out = subprocess.run(
            ["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True
        ).stdout
        return sorted(p for p in out.decode().split("\0") if p)
    except (OSError, subprocess.CalledProcessError):
        files = []
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [d for d in dirnames if d not in {".git", "target", ".venv"}]
            for f in filenames:
                files.append(
                    str(pathlib.Path(dirpath, f).relative_to(root)).replace(os.sep, "/")
                )
        return sorted(files)


def read_text(root, rel):
    try:
        return (root / rel).read_text(encoding="utf-8")
    except (UnicodeDecodeError, OSError):
        return None


def component(rel):
    """The component a file belongs to: `helpers/<name>/...` is <name>, any
    other directory is its top-level name."""
    parts = rel.split("/")
    if len(parts) > 2 and parts[0] == "helpers":
        return parts[1]
    return parts[0] if len(parts) > 1 else None


def shipped(rel):
    return not rel.startswith(NOT_SHIPPED_PREFIXES) and not TEST_PATH.search(rel)


def matches(name, patterns):
    name = name.lower()
    for p in patterns:
        p = p.lower()
        if p.endswith("*") and name.startswith(p[:-1]) or name == p:
            return True
    return False


def strip_rust_tests(text):
    """Drop a trailing `#[cfg(test)] mod ...` block: unit tests use test hosts."""
    lines = text.split("\n")
    for i, line in enumerate(lines):
        if line.strip() == "#[cfg(test)]":
            nxt = next((l for l in lines[i + 1 :] if l.strip()), "")
            if re.match(r"\s*(pub(\(crate\))?\s+)?mod\s+\w+", nxt):
                return "\n".join(lines[:i])
    return text


def lock_packages(root, files):
    """Yield (ecosystem, name, path) for every package any lockfile names."""
    for rel in files:
        base = rel.rsplit("/", 1)[-1]
        if base == "Cargo.lock":
            data = tomllib.loads(read_text(root, rel) or "")
            for pkg in data.get("package", []):
                yield "cargo", pkg["name"], rel
        elif base == "uv.lock":
            data = tomllib.loads(read_text(root, rel) or "")
            for pkg in data.get("package", []):
                yield "pypi", pkg["name"], rel
        elif base in ("go.mod", "go.sum"):
            for line in (read_text(root, rel) or "").splitlines():
                m = re.match(r"\s*(?:require\s+)?([a-z0-9.-]+\.[a-z]+/[^\s]+)\s+v", line)
                if m:
                    yield "go", m.group(1), rel


def direct_deps(root, files):
    """Yield (component, "eco:name") for each direct dependency."""
    for rel in files:
        comp = component(rel)
        base = rel.rsplit("/", 1)[-1]
        if not comp or not shipped(rel):
            continue
        if base == "Cargo.toml":
            data = tomllib.loads(read_text(root, rel) or "")
            tables = [data.get("dependencies", {})]
            tables += [t.get("dependencies", {}) for t in data.get("target", {}).values()]
            for t in tables:
                for name, spec in t.items():
                    pkg = spec.get("package", name) if isinstance(spec, dict) else name
                    yield comp, f"cargo:{pkg}"
        elif base == "pyproject.toml":
            data = tomllib.loads(read_text(root, rel) or "")
            for req in data.get("project", {}).get("dependencies", []):
                name = re.split(r"[\s<>=!~;\[]", req, maxsplit=1)[0]
                yield comp, f"pypi:{name.lower()}"
        elif base == "go.mod":
            for line in (read_text(root, rel) or "").splitlines():
                if "// indirect" in line:
                    continue
                m = re.match(r"\s*(?:require\s+)?([a-z0-9.-]+\.[a-z]+/[^\s]+)\s+v", line)
                if m:
                    yield comp, f"go:{m.group(1)}"


def network_uses(root, files):
    """Yield (component, capability, path) for every network library or API."""
    for comp, dep in direct_deps(root, files):
        eco, name = dep.split(":", 1)
        if name in NETWORK_LIBS[eco]:
            yield comp, dep, None
    for rel in files:
        comp = component(rel)
        if not comp or not shipped(rel):
            continue
        if rel.endswith(".rs"):
            text = strip_rust_tests(read_text(root, rel) or "")
            if RUST_STD_NET.search(text):
                yield comp, "rust:std::net", rel
        elif rel.endswith(".go"):
            for m in GO_NET_IMPORT.finditer(read_text(root, rel) or ""):
                yield comp, f"go:{m.group(1)}", rel
        elif rel.endswith(".py"):
            if PY_NET_IMPORT.search(read_text(root, rel) or ""):
                yield comp, "python:stdlib-net", rel


def host_is_local(host):
    host = host.strip("[]").rstrip(".").lower()
    if not host:
        return True
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        if "." not in host or host == "localhost":
            return True
        if host.endswith(LOCAL_SUFFIXES):
            return True
        return any(host == d or host.endswith("." + d) for d in EXAMPLE_DOMAINS)
    if ip.is_loopback or ip.is_private or ip.is_link_local or ip.is_unspecified:
        return True
    return any(ip in n for n in DOC_NETS)


def is_comment(line):
    return line.lstrip().startswith(COMMENT_PREFIXES)


def check_telemetry(root, files, rep):
    for eco, name, rel in lock_packages(root, files):
        if matches(name, TELEMETRY[eco]):
            rep.error(
                "telemetry",
                f"{rel} pulls in {eco} package '{name}', a telemetry, analytics, "
                "crash-reporting or self-update library. docs/privacy.md promises "
                "none; find what depends on it and drop or replace that dependency.",
                rel,
            )


def check_trackers(root, files, rep):
    for rel in files:
        if rel in SELF or pathlib.PurePosixPath(rel).suffix.lower() not in TEXT_EXT:
            continue
        text = read_text(root, rel)
        if text is None:
            continue
        for n, line in enumerate(text.splitlines(), 1):
            m = TRACKER_RE.search(line)
            if m:
                rep.error(
                    "trackers",
                    f"'{m.group(0)}' is an analytics or tracking service. "
                    "docs/privacy.md promises Panio and its docs site use none.",
                    rel,
                    n,
                )
    mk = read_text(root, "mkdocs.yml")
    if mk:
        for n, line in enumerate(mk.splitlines(), 1):
            if re.match(r"\s*analytics\s*:", line):
                rep.error(
                    "trackers",
                    "mkdocs.yml configures analytics; the docs site must have none "
                    "(docs/privacy.md, Third parties).",
                    "mkdocs.yml",
                    n,
                )


def check_network(root, files, allow, rep):
    comps = allow.get("components", {})
    guide = allow.get("privacy_guide", POLICY)
    policy = read_text(root, guide) or ""
    seen = {}
    for comp, cap, rel in network_uses(root, files):
        seen.setdefault(comp, {}).setdefault(cap, rel)
    for comp, caps in sorted(seen.items()):
        listed = set(comps.get(comp, {}).get("network", []))
        for cap, rel in sorted(caps.items()):
            if cap not in listed:
                where = f" (first seen in {rel})" if rel else ""
                rep.error(
                    "network",
                    f"{comp} uses {cap}{where}, which {ALLOWLIST} does not list for "
                    f"it. If the connection goes only where the user chose, as "
                    f"docs/privacy.md describes, add it to [components.{comp}] "
                    "with its purpose and say so in the PR description.",
                    rel or ALLOWLIST,
                )
        doc = comps.get(comp, {}).get("documented_as")
        if doc and doc not in policy:
            rep.error(
                "network",
                f"{comp} opens network connections but {guide} does not mention "
                f"{doc}. Add it where that page lists what each helper connects to.",
                guide,
            )
        elif comp in comps and not doc:
            rep.error("network", f"[components.{comp}] needs documented_as.", ALLOWLIST)


def check_urls_and_listen(root, files, allow, rep):
    url_rules = allow.get("urls", [])
    comps = allow.get("components", {})
    for rel in files:
        suffix = pathlib.PurePosixPath(rel).suffix
        if suffix not in SOURCE_EXT or not shipped(rel) or rel in SELF:
            continue
        text = read_text(root, rel)
        if text is None:
            continue
        if suffix == ".rs":
            text = strip_rust_tests(text)
        comp = component(rel)
        listen_ok = comps.get(comp, {}).get("listen_all", False)
        for n, line in enumerate(text.splitlines(), 1):
            if is_comment(line):
                continue
            for m in [*URL_RE.finditer(line), *ICE_RE.finditer(line)]:
                host = m.group(1).lower()
                if host_is_local(host):
                    continue
                if any(
                    r.get("host", "").lower() == host
                    and any(fnmatch.fnmatch(rel, p) for p in r.get("paths", []))
                    for r in url_rules
                ):
                    continue
                rep.error(
                    "urls",
                    f"'{m.group(0)}' points at a public host. Panio contacts only "
                    "places the user chose. Take the address from the lab file or a "
                    f"flag, or, if this is a namespace or a link that is only printed, "
                    f"add a [[urls]] entry to {ALLOWLIST} with the reason.",
                    rel,
                    n,
                )
            if not listen_ok and LISTEN_ALL_RE.search(line):
                rep.error(
                    "listen",
                    f"{comp} binds every network interface. Panio's daemons listen "
                    "on 127.0.0.1 only (docs/privacy.md). Bind loopback, or mark the "
                    f"component listen_all in {ALLOWLIST} with the reason.",
                    rel,
                    n,
                )


def warn_allowlist_change(root, base):
    try:
        out = subprocess.run(
            ["git", "diff", "--name-only", f"{base}...HEAD", "--", ALLOWLIST, POLICY],
            cwd=root,
            capture_output=True,
            text=True,
            check=True,
        ).stdout.split()
    except (OSError, subprocess.CalledProcessError):
        return
    if ALLOWLIST in out:
        Report.warning(
            "Privacy allowlist changed",
            f"This PR changes {ALLOWLIST}. A reviewer must confirm each new entry "
            "matches docs/privacy.md before merging.",
        )


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    ap.add_argument("--root", default=".")
    ap.add_argument("--base", default=os.environ.get("BASE_SHA", ""))
    args = ap.parse_args(argv)
    root = pathlib.Path(args.root).resolve()

    try:
        allow = tomllib.loads((root / ALLOWLIST).read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as e:
        print(f"::error title=privacy::cannot read {ALLOWLIST}: {e}")
        return 2
    for comp, entry in allow.get("components", {}).items():
        if not isinstance(entry.get("network", []), list) or not entry.get("purpose"):
            print(f"::error title=privacy::[components.{comp}] needs network and purpose")
            return 2
    for r in allow.get("urls", []):
        if not (r.get("host") and r.get("paths") and r.get("reason")):
            print(f"::error title=privacy::every [[urls]] entry needs host, paths, reason: {r}")
            return 2

    files = tracked_files(root)
    rep = Report()
    check_telemetry(root, files, rep)
    check_trackers(root, files, rep)
    check_network(root, files, allow, rep)
    check_urls_and_listen(root, files, allow, rep)
    if args.base:
        warn_allowlist_change(root, args.base)

    if rep.errors:
        print(
            f"\n{rep.errors} privacy check failure(s). The rules: AGENTS.md, "
            "'Follow the privacy policy'; the promise: docs/privacy.md."
        )
        return 1
    print("privacy: clean (telemetry, trackers, network, urls, listen)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
