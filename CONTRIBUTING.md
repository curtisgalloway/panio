<!--
Copyright 2026 The Panio Authors

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
-->

# Contributing to Panio

Thanks for helping. The full rules for contributors, human or AI agent, are
in [AGENTS.md](AGENTS.md): the PR checklist, source constraints, releases,
and how to add a helper. Each component directory has its own `AGENTS.md`
with its internals. Security problems go through [SECURITY.md](SECURITY.md),
not public issues.

Two rules matter before you write any code.

## Keep the lab private

This repository is public and the labs that use it are not. Never commit real
hostnames, private addresses, account names, or serial numbers and MAC
addresses read off real hardware. See "Never commit private infrastructure" in
[AGENTS.md](AGENTS.md#never-commit-private-infrastructure).

## Follow the privacy policy

Panio promises its users, in the [privacy policy](docs/privacy.md), that it
collects nothing, has no telemetry or update checks, and uses the network
only to reach what the user configured or named. The
[privacy details](docs/privacy-details.md) page says, for the current
release, what each helper connects to and where files are stored. Your change
must keep the policy true:

- No telemetry, analytics, crash reporting or update checks, and no library
  that adds them.
- Every host, URL or device comes from the lab file, a flag or an environment
  variable. No hardcoded public hosts, cloud endpoints or STUN/TURN servers.
- Talk to a device's local API, never a vendor cloud.
- Daemons listen on `127.0.0.1` only.
- If your change adds a helper, a connection, or a file Panio stores, update
  the privacy details page in the same PR.

CI checks this with `scripts/ci-privacy.py`; run
`python3 scripts/ci-privacy.py` before you push. If it flags something you
believe is fine, read "Follow the privacy policy" in
[AGENTS.md](AGENTS.md#follow-the-privacy-policy) before touching
`scripts/privacy-allowlist.toml`, and explain the entry in your PR.
