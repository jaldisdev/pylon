#
# This source file is part of the Pylon open source project.
#
# Copyright (c) 2026-present Jaldis B.V.
#
# Licensed under the MIT OR Apache-2.0 license (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     https://opensource.org/licenses/MIT
#     https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#

"""Fail if a tracked source file lacks the project's license header.

Run from the repository root: ``python scripts/check_license_headers.py``.
"""

import subprocess
import sys

COPYRIGHT = 'Copyright (c) 2026-present Jaldis B.V.'

HEADER_LINES = [
    '',
    'This source file is part of the Pylon open source project.',
    '',
    COPYRIGHT,
    '',
    'Licensed under the MIT OR Apache-2.0 license (the "License");',
    'you may not use this file except in compliance with the License.',
    'You may obtain a copy of the License at',
    '',
    '    https://opensource.org/licenses/MIT',
    '    https://www.apache.org/licenses/LICENSE-2.0',
    '',
    'Unless required by applicable law or agreed to in writing, software',
    'distributed under the License is distributed on an "AS IS" BASIS,',
    'WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.',
    'See the License for the specific language governing permissions and',
    'limitations under the License.',
    '',
]

COMMENT_PREFIX = {'.rs': '//', '.py': '#', '.pyi': '#'}


def header_for(prefix: str) -> list[str]:
    return [f'{prefix} {line}'.rstrip() for line in HEADER_LINES]


def tracked(*patterns: str) -> list[str]:
    out = subprocess.run(
        ['git', 'ls-files', '-z', *patterns],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return [path for path in out.split('\0') if path]


def main() -> int:
    failures = []

    for path in tracked('*.rs', '*.py', '*.pyi'):
        prefix = COMMENT_PREFIX[path[path.rindex('.') :]]
        expected = header_for(prefix)
        with open(path, encoding='utf-8') as f:
            actual = [line.rstrip('\n') for _, line in zip(expected, f, strict=False)]
        if actual != expected:
            failures.append(path)

    for path in tracked('LICENSE-MIT', '**/LICENSE-MIT'):
        with open(path, encoding='utf-8') as f:
            if COPYRIGHT not in f.read():
                failures.append(path)

    if failures:
        print('Missing or outdated license header:', file=sys.stderr)
        for path in failures:
            print(f'  {path}', file=sys.stderr)
        print(
            "\nSee the 'License header' section of CONTRIBUTING.md.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
