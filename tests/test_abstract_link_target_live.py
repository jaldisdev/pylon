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

"""Live-Postgres tests for a link whose target is a plain `@pylon.abstract`
type: it migrates onto existing data, enforces its deletion policy on every
concrete descendant, refuses an id that is no descendant's, answers queries
with the concrete type, and follows the descendants as they change.

Run with: `.venv/bin/pytest tests/test_abstract_link_target_live.py -m live_db`
"""

from __future__ import annotations

import asyncio
import re
import shutil
from dataclasses import dataclass
from pathlib import Path

import pytest

pytestmark = [pytest.mark.live_db]


async def _later(fn, *args):
    """`fn(*args)` awaited inside the loop: the pool's calls need one running
    when they are made, not only when awaited."""
    return await fn(*args)


@dataclass
class Project:
    root: Path
    base: str
    art: str
    obj: dict

    @property
    def migrations(self) -> Path:
        return self.root / 'migrations'

    def write(self, issue: str, message_issueable: bool = False) -> None:
        """`Issueable` alone in `base`; everything else in `art`, with
        `issue` as the body of `Issue`."""
        shutil.rmtree(self.root / '__pycache__', ignore_errors=True)
        (self.root / f'{self.base}.py').write_text(
            f"""from __future__ import annotations
import pylon

__pylon_module__ = {self.base!r}

@pylon.abstract
class Issueable:
    \"\"\"Something an issue can be raised about\"\"\"
"""
        )
        message_bases = 'Issueable' if message_issueable else ''
        (self.root / f'{self.art}.py').write_text(
            f"""from __future__ import annotations
from typing import Annotated
import pylon
from {self.base} import Issueable

__pylon_module__ = {self.art!r}

@pylon.abstract
class Auditable:
    note: pylon.Str | None

@pylon.interface
class Artifact(Auditable, Issueable):
    name: pylon.Str

@pylon.type
class Document(Artifact):
    pages: pylon.Property[pylon.Int32, pylon.Default(1)]

@pylon.type
class Report(Artifact):
    pass

@pylon.interface
class Session(Auditable, Issueable):
    topic: pylon.Str

@pylon.type
class Thread(Session):
    pass

@pylon.type
class Interview(Session):
    pass

@pylon.type
class Message({message_bases}):
    body: pylon.Str

@pylon.type
class Issue(Auditable):
    title: pylon.Str
{issue}
"""
        )

    def invoke(self, command: str, *args: str):
        from click.testing import CliRunner

        from pylon.cli.commands.migrations import migration

        return CliRunner().invoke(migration.commands[command], list(args), obj=self.obj)

    def on_a_terminal(self, command: str, *args: str, input: str):
        """`invoke`, answering prompts from `input`: the CLI only prompts
        when stdout is a terminal, which the runner's never is."""
        from unittest import mock

        from click import testing

        from pylon.cli.commands.migrations import migration

        with mock.patch.object(testing._NamedTextIOWrapper, 'isatty', return_value=True, create=True):
            return testing.CliRunner().invoke(migration.commands[command], list(args), obj=self.obj, input=input)

    def migrate(self, *create_args: str) -> str:
        result = self.invoke('create', '--non-interactive', *create_args)
        assert result.exit_code == 0, result.output
        body = sorted(self.migrations.glob('*.sql'))[-1].read_text()
        result = self.invoke('apply')
        assert result.exit_code == 0, result.output
        return body

    def migration_ids(self) -> list[str]:
        text = '\n'.join(f.read_text() for f in sorted(self.migrations.glob('*.sql')))
        return re.findall(r'^-- migration: (\S+)$', text, re.MULTILINE)


DOCUMENT = (
    '    document: pylon.Link[Annotated["Document", pylon.lazy(".{art}")], '
    'pylon.OnDelete(pylon.Target, pylon.DeleteSource)] | None\n'
)
RAISED_IN = (
    '    raised_in: pylon.Link[Annotated["Session", pylon.lazy(".{art}")], pylon.Readonly, '
    'pylon.OnDelete(pylon.Target, pylon.Allow)] | None\n'
)
SUBJECT = (
    '    subject: pylon.Link[Annotated["Issueable", pylon.lazy(".{base}")], pylon.Readonly, '
    'pylon.OnDelete(pylon.Target, pylon.DeleteSource)]{optional}\n'
)


@pytest.fixture
def project(live_pool, tmp_path, unique_module):
    from conftest import live_db_dsn

    from pylon.config import Config, DatabaseConfig, ProjectConfig

    (tmp_path / 'migrations').mkdir()
    config = Config(database=DatabaseConfig(dsn=live_db_dsn()), project=ProjectConfig(schema_dir=tmp_path))
    p = Project(tmp_path, unique_module('live_abs_base'), unique_module('live_abs_art'), {'config': config})
    try:
        yield p
    finally:
        ids = p.migration_ids()

        async def cleanup() -> None:
            if ids:
                await live_pool.execute('DELETE FROM _pylon."Migrations" WHERE id = ANY($1)', [ids])
            for module in (p.base, p.art):
                await live_pool.batch_execute(f'DROP SCHEMA IF EXISTS "{module}" CASCADE;')

        asyncio.run(cleanup())


def live_steps(live_pool, project: Project) -> list[str]:
    """Every step a diff of the live database against the schema files
    proposes for this project's own modules."""
    from pylon._core import diff_schema_steps_with_renames_and_fills, introspect_db_state

    from pylon.cli.commands.migrations import _reload_schema

    schema = _reload_schema(project.obj['config'])
    state = asyncio.run(_later(introspect_db_state, live_pool, schema))
    steps = diff_schema_steps_with_renames_and_fills(schema, state, [], [], [])
    mine = (project.base, project.art)
    return [
        sql
        for step in steps
        for sql, _ in step.resolved_ddl({})
        if any(f"'{m}::" in step.object_desc or f'"{m}"' in sql for m in mine)
    ]


def sql(live_pool, statement: str, *args) -> list[dict]:
    return asyncio.run(_later(live_pool.query_named, statement, list(args)))


def migrated(live_pool, project: Project) -> None:
    """Brings `project` to the final schema the way an existing database
    gets there: issues about documents first, then `subject` beside the old
    link, filled from it, then `subject` required and the old link gone."""
    a = project.art
    project.write(DOCUMENT.format(art=a) + RAISED_IN.format(art=a))
    result = project.invoke('create', '--non-interactive', '--allow-unsafe')
    assert result.exit_code == 0, result.output
    assert project.invoke('apply').exit_code == 0

    asyncio.run(
        _later(
            live_pool.batch_execute,
            f"""
            INSERT INTO "{a}"."Document"(name) VALUES ('d1'), ('d2');
            INSERT INTO "{a}"."Thread"(topic) VALUES ('t1');
            INSERT INTO "{a}"."Issue"(title, document_id, raised_in_id)
              SELECT 'i-' || d.name, d.id, (SELECT id FROM "{a}"."Thread") FROM "{a}"."Document" d;
            """,
        )
    )

    project.write(
        DOCUMENT.format(art=a) + RAISED_IN.format(art=a) + SUBJECT.format(base=project.base, optional=' | None')
    )
    body = project.migrate()
    assert 'Issue_subject_fkey' not in body, body
    assert f'"{project.base}"."Issueable"' not in body, body

    asyncio.run(
        _later(
            live_pool.batch_execute,
            f"""UPDATE "{a}"."Issue" SET subject_id = document_id
                WHERE title = (SELECT min(title) FROM "{a}"."Issue");""",
        )
    )

    # The other row is left to the fill, which the generator asks for like
    # it does for any link made required.
    project.write(DOCUMENT.format(art=a) + RAISED_IN.format(art=a) + SUBJECT.format(base=project.base, optional=''))
    result = project.invoke('create', '--non-interactive')
    assert result.exit_code != 0 and 'Issue.subject_id' in result.output, result.output
    result = project.on_a_terminal('create', input='.document\n' + 'y\n' * 20)
    assert result.exit_code == 0, result.output
    assert project.invoke('apply').exit_code == 0

    project.write(RAISED_IN.format(art=a) + SUBJECT.format(base=project.base, optional=''))
    project.migrate('--allow-unsafe')


def test_an_abstract_link_target_migrates_and_enforces_its_policy(live_pool, project):
    migrated(live_pool, project)
    a = project.art
    assert live_steps(live_pool, project) == []

    rows = sql(live_pool, f'SELECT count(*) AS n FROM "{a}"."Issue" WHERE subject_id IS NOT NULL')
    assert rows == [{'n': 2}]

    # No descendant holds this id.
    with pytest.raises(Exception, match='violates link "subject"'):
        asyncio.run(
            _later(
                live_pool.batch_execute,
                f"""INSERT INTO "{a}"."Issue"(title, subject_id) VALUES ('x', gen_random_uuid());""",
            )
        )
    # Nor does `Message`, which is not issueable yet.
    asyncio.run(_later(live_pool.batch_execute, f"""INSERT INTO "{a}"."Message"(body) VALUES ('m1');"""))
    with pytest.raises(Exception, match='violates link "subject"'):
        asyncio.run(
            _later(
                live_pool.batch_execute,
                f"""INSERT INTO "{a}"."Issue"(title, subject_id) SELECT 'x', id FROM "{a}"."Message";""",
            )
        )

    # Interviews and threads are subjects too.
    asyncio.run(
        _later(
            live_pool.batch_execute,
            f"""
            INSERT INTO "{a}"."Interview"(topic) VALUES ('v1');
            INSERT INTO "{a}"."Issue"(title, subject_id) SELECT 'i-v1', id FROM "{a}"."Interview";
            INSERT INTO "{a}"."Issue"(title, subject_id) SELECT 'i-t1', id FROM "{a}"."Thread";
            """,
        )
    )

    def titles() -> set[str]:
        return {r['title'] for r in sql(live_pool, f'SELECT title FROM "{a}"."Issue"')}

    assert titles() == {'i-d1', 'i-d2', 'i-v1', 'i-t1'}
    asyncio.run(_later(live_pool.batch_execute, f"""DELETE FROM "{a}"."Document" WHERE name = 'd1';"""))
    assert titles() == {'i-d2', 'i-v1', 'i-t1'}
    asyncio.run(_later(live_pool.batch_execute, f'DELETE FROM "{a}"."Interview";'))
    assert titles() == {'i-d2', 'i-t1'}

    # Deleting the thread deletes the issue about it, and empties `raised_in`
    # on the one it was only raised in.
    asyncio.run(_later(live_pool.batch_execute, f'DELETE FROM "{a}"."Thread";'))
    rows = sql(live_pool, f'SELECT title, raised_in_id FROM "{a}"."Issue"')
    assert rows == [{'title': 'i-d2', 'raised_in_id': None}]

    # Making `Message` issueable later is an ordinary migration.
    project.write(RAISED_IN.format(art=a) + SUBJECT.format(base=project.base, optional=''), message_issueable=True)
    body = project.migrate()
    assert f'ON "{a}"."Message"' in body, body
    asyncio.run(
        _later(
            live_pool.batch_execute,
            f"""INSERT INTO "{a}"."Issue"(title, subject_id) SELECT 'i-m1', id FROM "{a}"."Message";""",
        )
    )
    asyncio.run(_later(live_pool.batch_execute, f'DELETE FROM "{a}"."Message";'))
    assert titles() == {'i-d2'}
    assert live_steps(live_pool, project) == []

    result = project.invoke('create', '--non-interactive')
    assert 'No schema changes detected' in result.output, result.output


def test_an_abstract_link_target_answers_queries_with_the_concrete_type(live_pool, project):
    from pylon.client import Client

    migrated(live_pool, project)
    a = project.art
    asyncio.run(
        _later(
            live_pool.batch_execute,
            f"""
            INSERT INTO "{a}"."Issue"(title, subject_id) SELECT 'i-t1', id FROM "{a}"."Thread";
            """,
        )
    )

    async def run() -> None:
        client = Client(project.obj['config'])
        await client.ensure_connected()
        try:
            rows = await client.query(f'select {a}::Issue {{ title, subject: {{ id, __type__ }} }} order by .title')
            assert [(r.title, r.subject.__dict__['__type__']) for r in rows] == [
                ('i-d1', f'{a}::Document'),
                ('i-d2', f'{a}::Document'),
                ('i-t1', f'{a}::Thread'),
            ]
            assert type(rows[0].subject).__name__ == 'Document', type(rows[0].subject)
            assert type(rows[2].subject).__name__ == 'Thread', type(rows[2].subject)

            names = await client.query(
                f'select {a}::Issue {{ n := .subject[is {a}::Document].name }} filter .subject is {a}::Document '
                'order by .title'
            )
            assert [r.n for r in names] == ['d1', 'd2']
            threads = await client.query(f'select {a}::Issue {{ title }} filter .subject is {a}::Thread')
            assert [r.title for r in threads] == ['i-t1']

            d1 = await client.query_single(f"select {a}::Document {{ id }} filter .name = 'd1'")
            same = await client.query(
                f'select {a}::Issue {{ title }} filter .subject = (select {a}::Document filter .id = <uuid>$id)',
                id=d1.id,
            )
            assert [r.title for r in same] == ['i-d1']

            docs = await client.query(
                f'select {a}::Document {{ name, issues := .<subject[is {a}::Issue] {{ title }} }} order by .name'
            )
            assert [(d.name, [i.title for i in d.issues]) for d in docs] == [('d1', ['i-d1']), ('d2', ['i-d2'])]

            await client.execute(
                f"""insert {a}::Issue {{ title := 'new',
                    subject := (select detached {a}::Document filter .id = <uuid>$id limit 1) }}""",
                id=d1.id,
            )
            report = await client.query_single(f"select (insert {a}::Report {{ name := 'r1' }}) {{ id }}")
            await client.execute(
                f"""insert {a}::Issue {{ title := 'about-report',
                    subject := (select detached {a}::Report filter .id = <uuid>$id limit 1) }}""",
                id=report.id,
            )
            moved = await client.query(
                f"select {a}::Issue {{ subject: {{ __type__ }} }} filter .title in {{'new', 'about-report'}} "
                'order by .title'
            )
            assert [r.subject.__dict__['__type__'] for r in moved] == [f'{a}::Report', f'{a}::Document']

            # A row of no descendant is refused through PyQL as well.
            message = await client.query_single(f"select (insert {a}::Message {{ body := 'm' }}) {{ id }}")
            with pytest.raises(Exception, match='violates link "subject"'):
                await client.execute(
                    f"""insert {a}::Issue {{ title := 'bad',
                        subject := (select detached {a}::Message filter .id = <uuid>$id limit 1) }}""",
                    id=message.id,
                )
        finally:
            await client.aclose()

    asyncio.run(run())
