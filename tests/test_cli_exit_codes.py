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

"""Exit codes of the real `pylon` entrypoint.

`CliRunner` runs click in standalone mode, where `ctx.exit(1)` becomes
`sys.exit(1)` on its own; `main()` doesn't, so these go through `main()`.
"""

import sys

import pytest

from pylon.cli.root import main


def _exit_code(monkeypatch, *args: str) -> int:
    monkeypatch.setattr(sys, 'argv', ['pylon', *args])
    try:
        main()
    except SystemExit as e:
        return e.code if isinstance(e.code, int) else 1
    return 0


@pytest.fixture
def no_project(monkeypatch, tmp_path):
    monkeypatch.chdir(tmp_path)


def test_a_command_needing_a_config_fails_without_one(monkeypatch, no_project, capsys):
    assert _exit_code(monkeypatch, 'query', 'select 1') == 1
    assert 'no pylon.toml found' in capsys.readouterr().err


def test_a_missing_config_file_fails(monkeypatch, no_project, capsys):
    assert _exit_code(monkeypatch, '--config', 'missing.toml', 'info') == 1
    assert 'config file not found' in capsys.readouterr().err


def test_an_unknown_named_connection_fails(monkeypatch, tmp_path, capsys):
    (tmp_path / 'pylon.toml').write_text(
        '[project]\nschema-dir = "dbschema"\n\n[database]\ndsn = "postgresql://u@h/db"\n'
    )
    monkeypatch.chdir(tmp_path)

    assert _exit_code(monkeypatch, '-d', 'bogus', 'info') == 1
    assert "connection 'bogus' not found" in capsys.readouterr().err


def test_a_usage_error_fails_with_click_s_code(monkeypatch, no_project):
    assert _exit_code(monkeypatch, 'no-such-command') == 2


def test_help_succeeds(monkeypatch, no_project):
    assert _exit_code(monkeypatch, '--help') == 0


def test_a_successful_command_succeeds(monkeypatch, no_project):
    assert _exit_code(monkeypatch, 'version') == 0
