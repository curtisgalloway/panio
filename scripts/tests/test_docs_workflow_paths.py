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

"""Test for issue #414: docs.yml runs when any script it invokes changes.

The apt download loop moved out of docs.yml into fetch-apt-debs.sh without
being added to the push path filter, so a fix to it alone would not have
rebuilt the pool. This compares the filter with the scripts the steps run.
"""

import pathlib
import re

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "docs.yml"


def test_every_invoked_packaging_script_triggers_the_workflow():
    doc = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    # YAML 1.1 reads the bare key `on` as the boolean True.
    paths = doc[True]["push"]["paths"]
    invoked = set()
    for job in doc["jobs"].values():
        for step in job["steps"]:
            invoked.update(
                re.findall(r"packaging/scripts/[\w.-]+\.sh", step.get("run", ""))
            )
    # Guards the pattern itself: matching nothing must not read as a pass.
    assert {
        "packaging/scripts/build-apt-repo.sh",
        "packaging/scripts/fetch-apt-debs.sh",
    } <= invoked
    assert invoked <= set(paths), f"missing from on.push.paths: {invoked - set(paths)}"
