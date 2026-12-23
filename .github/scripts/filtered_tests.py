#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Run a filtered `cargo test` command and fail when the filter ran no test.

libtest reports success when a name filter matches nothing, so a gate whose
test was renamed or removed stays green for ever.

    python3 .github/scripts/filtered_tests.py cargo test --lib -- my_module::
"""

from __future__ import annotations

import re
import subprocess
import sys

RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed;")
EXIT_NO_TEST = 3


def main(command: list[str]) -> int:
    if not command:
        print(__doc__, file=sys.stderr)
        return 2
    ran = 0
    # stderr (compiler output) goes straight through; libtest reports on stdout.
    with subprocess.Popen(command, stdout=subprocess.PIPE, encoding="utf-8", errors="replace") as run:
        assert run.stdout is not None
        for line in run.stdout:
            sys.stdout.write(line)
            sys.stdout.flush()
            result = RESULT.match(line)
            if result:
                ran += int(result.group(1)) + int(result.group(2))
    if run.returncode != 0:
        return run.returncode if run.returncode > 0 else 1
    if ran == 0:
        print(f"filtered_tests: the filter matched no test: {' '.join(command)}", file=sys.stderr)
        return EXIT_NO_TEST
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
