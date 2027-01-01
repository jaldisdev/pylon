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

from __future__ import annotations

import os
import tomllib
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Literal

# ---------------------------------------------------------------------------
# ProjectConfig
# ---------------------------------------------------------------------------


@dataclass(slots=True, frozen=True)
class ProjectConfig:
    """Project-level settings from the ``[project]`` TOML section.

    *schema_dir* is resolved to an absolute path relative to the directory
    that contains ``pylon.toml``.
    """

    schema_dir: Path
    name: str | None = None
    pyql: str | None = None


# ---------------------------------------------------------------------------
# DatabaseConfig
# ---------------------------------------------------------------------------


@dataclass(slots=True, frozen=True)
class DatabaseConfig:
    """Single active database connection.

    Either *dsn* or the discrete fields (*host*, *port*, *name*, *user*,
    *password*) must be supplied.  When both are present *dsn* takes
    precedence.

    DSN format: ``pylon://user:password@host:port/name``
    """

    dsn: str | None = None
    host: str | None = None
    port: int | None = None
    name: str | None = None
    user: str | None = None
    password: str | None = None
    pool_min_size: int = 2
    pool_max_size: int = 10
    # Put in front of every search-engine index name this database's objects
    # are indexed under, so databases sharing one Meilisearch/OpenSearch keep
    # apart. None for the base [database] unless set; a named connection
    # defaults to its database name.
    search_index_prefix: str | None = None

    def __post_init__(self) -> None:
        if self.search_index_prefix is not None and not _is_index_prefix(self.search_index_prefix):
            raise ValueError(
                "DatabaseConfig: search_index_prefix may only hold lowercase letters, digits, '_' and '-', "
                f'got {self.search_index_prefix!r}.'
            )
        if self.dsn is None:
            missing = [k for k in ('host', 'port', 'name', 'user') if getattr(self, k) is None]
            if missing:
                raise ValueError(
                    f'DatabaseConfig: missing required fields when dsn is not provided: {", ".join(missing)}'
                )
        if self.pool_min_size < 1:
            raise ValueError('DatabaseConfig: pool_min_size must be >= 1.')
        if self.pool_max_size < self.pool_min_size:
            raise ValueError('DatabaseConfig: pool_max_size must be >= pool_min_size.')

    @property
    def database_name(self) -> str | None:
        """The Postgres database this connects to: *name*, or the DSN's path."""
        if self.name is not None:
            return self.name
        if self.dsn is None:
            return None
        from urllib.parse import urlparse

        return urlparse(self.dsn).path.lstrip('/') or None


_INDEX_PREFIX_CHARS = frozenset('abcdefghijklmnopqrstuvwxyz0123456789_-')


def _is_index_prefix(prefix: str) -> bool:
    # Only what every search backend accepts in an index name — OpenSearch takes no uppercase.
    return bool(prefix) and set(prefix) <= _INDEX_PREFIX_CHARS


def _explicit_search_index_prefix(raw: dict[str, object]) -> tuple[bool, str | None]:
    """`search_index_prefix` as written in one config block: ``(False, None)``
    when absent, ``(True, None)`` when ``""`` (no prefix)."""
    if 'search_index_prefix' not in raw:
        return False, None
    value = raw['search_index_prefix']
    if not isinstance(value, str):
        raise ValueError('DatabaseConfig: search_index_prefix must be a string.')
    return True, value or None


def _default_search_index_prefix(db: DatabaseConfig, connection: str) -> str:
    """A named connection's prefix when it sets none: its database name, made
    into a valid index name. A clone is usually a copy of the base database,
    with the same object IDs, so it has to index somewhere else by default."""
    name = (db.database_name or connection).lower()
    return ''.join(c if c in _INDEX_PREFIX_CHARS else '_' for c in name)


# ---------------------------------------------------------------------------
# SearchConfig
# ---------------------------------------------------------------------------


@dataclass(slots=True, frozen=True)
class SearchConfig:
    """Search backend connection (OpenSearch or Meilisearch)."""

    host: str
    port: int
    backend: Literal['opensearch', 'meilisearch'] = 'opensearch'
    # OpenSearch: HTTP basic auth
    user: str | None = None
    password: str | None = None
    # Meilisearch: bearer API key
    api_key: str | None = None


# ---------------------------------------------------------------------------
# ModelConfig
# ---------------------------------------------------------------------------


@dataclass(slots=True, frozen=True)
class ModelConfig:
    """Model provider connection for embedding generation, vector index
    population, or chat completions (see *purpose*)."""

    api_style: Literal['openai', 'anthropic']
    api_url: str
    model: str
    client_id: str | None = None
    secret: str | None = None
    # "embedding" models are selected by name from a VectorIndex declaration
    # (pylon.VectorIndex(..., model="...")) and never user-facing at query
    # time. "chat" models are the ones the AI tab's Model select offers.
    purpose: Literal['embedding', 'chat'] = 'embedding'


# ---------------------------------------------------------------------------
# WebserverConfig / UiConfig
# ---------------------------------------------------------------------------


@dataclass(slots=True, frozen=True)
class WebserverConfig:
    """``[webserver]`` — where the `pylon-server` process binds.

    Applies regardless of what's mounted on it (``/api``, ``/metrics``, the SPA).
    """

    host: str = 'localhost'
    port: int = 5656


@dataclass(slots=True, frozen=True)
class UiConfig:
    """``[ui]`` — whether `pylon-server` mounts the built React SPA at ``/``.

    Kept separate from ``[webserver]`` so enabling/disabling the GUI never
    touches network config, and changing the port never touches whether the
    GUI exists.
    """

    enabled: bool = True


@dataclass(slots=True, frozen=True)
class MetricsConfig:
    """``[metrics]`` — whether `pylon-server` mounts the Prometheus
    text-exposition endpoint at ``/metrics``.

    Off by default — an unauthenticated endpoint exposing internal
    counters/gauges shouldn't be reachable unless an operator opts in. The
    counters/gauges themselves are still always registered and updated in
    Rust regardless of this flag (negligible cost, and other things in the
    same process may still want to `prometheus::gather()` them some other
    way) — this only gates whether the HTTP route is reachable.
    """

    enabled: bool = False


# ---------------------------------------------------------------------------
# CacheConfig
# ---------------------------------------------------------------------------


@dataclass(slots=True, frozen=True)
class CacheSetConfig:
    """``[cache.sets.<Name>]`` — per-set override, keyed by short Pylon type name.

    Exists so a set whose invalidation write-throughput turns out to be a
    bottleneck can be opted out of caching individually, without disabling
    the cache globally (see the cache layer spec's "fallback" note).
    """

    enabled: bool = True


type CacheSetRegistry = dict[str, CacheSetConfig]


@dataclass(slots=True, frozen=True)
class CacheConfig:
    """``[cache]`` — optional read-through LMDB cache in front of Postgres.

    Off by default. *path* is resolved to an absolute directory the same way
    *schema_dir* is (relative to ``pylon.toml`` if not already absolute; ``~``
    is expanded). *sets* maps a short Pylon type name (e.g. ``"Order"``) to a
    per-set override under ``[cache.sets.<Name>]``.
    """

    enabled: bool = False
    backend: Literal['lmdb'] = 'lmdb'
    max_size_mb: int = 1024
    path: Path = field(default_factory=lambda: Path('.pylon/cache'))
    sets: CacheSetRegistry = field(default_factory=dict)


# ---------------------------------------------------------------------------
# Config
# ---------------------------------------------------------------------------

# Convenience alias used internally and exposed for type annotations.
type SearchRegistry = dict[str, SearchConfig]
type ModelRegistry = dict[str, ModelConfig]


@dataclass(slots=True, frozen=True)
class Config:
    """Top-level Pylon configuration.

    *search* and *models* each accept either a single instance (implicitly
    bound as ``'default'``) or a named registry dict.  When a dict is
    supplied the key ``'default'`` is reserved for the primary connection.

    *connections* maps every named ``[database.<name>]`` sub-table (plus
    ``'default'`` for the base ``[database]`` block) to its resolved
    :class:`DatabaseConfig`.  Pass ``-d <name>`` on the CLI to select one.
    """

    database: DatabaseConfig
    project: ProjectConfig | None = None
    search: SearchConfig | SearchRegistry | None = None
    models: ModelConfig | ModelRegistry | None = None
    connections: dict[str, DatabaseConfig] = field(default_factory=dict)
    webserver: WebserverConfig = field(default_factory=WebserverConfig)
    ui: UiConfig = field(default_factory=UiConfig)
    metrics: MetricsConfig = field(default_factory=MetricsConfig)
    cache: CacheConfig = field(default_factory=CacheConfig)
    toml_path: Path | None = None

    # ------------------------------------------------------------------
    # Normalised accessors
    # ------------------------------------------------------------------

    @property
    def search_registry(self) -> SearchRegistry:
        """Always returns the search config as a named registry."""
        match self.search:
            case None:
                return {}
            case SearchConfig() as s:
                return {'default': s}
            case dict() as d:
                return d

    @property
    def models_registry(self) -> ModelRegistry:
        """Always returns the model config as a named registry."""
        match self.models:
            case None:
                return {}
            case ModelConfig() as m:
                return {'default': m}
            case dict() as d:
                return d


# ---------------------------------------------------------------------------
# TOML loader
# ---------------------------------------------------------------------------

_FILENAME = 'pylon.toml'

CONFIG_ENV_VAR = 'PYLON_CONFIG'


def _find_toml(start: Path) -> Path:
    """Walk up the directory tree from *start* until ``pylon.toml`` is found."""
    for directory in (start, *start.parents):
        candidate = directory / _FILENAME
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(f'Could not locate {_FILENAME!r} in {start} or any parent directory.')


def _locate_toml(path: str | Path | None) -> Path:
    """Resolve the config file to load.

    An explicit *path* wins, then ``$PYLON_CONFIG``, then the upward search
    from the current directory. A directory (from either source) is searched
    upward from; anything else is taken as the file itself, whatever its name.
    """
    if path is None:
        path = os.environ.get(CONFIG_ENV_VAR) or None
        if path is None:
            return _find_toml(Path.cwd())
    resolved = Path(path).resolve()
    if resolved.is_dir():
        return _find_toml(resolved)
    if resolved.is_file():
        return resolved
    raise FileNotFoundError(f'Config file {str(resolved)!r} does not exist.')


def _resolve_secret(raw: dict[str, object], secret_key: str, env_key: str) -> str | None:
    """Return the direct value or the env-var expansion, preferring direct."""
    if direct := raw.get(secret_key):
        return str(direct)
    if env_name := raw.get(env_key):
        return os.environ.get(str(env_name))
    return None


def _build_database(raw: dict[str, object]) -> DatabaseConfig:
    pool_min = int(raw.get('pool_min_size', 2))  # type: ignore[arg-type]
    pool_max = int(raw.get('pool_max_size', 10))  # type: ignore[arg-type]
    _, prefix = _explicit_search_index_prefix(raw)
    if dsn := raw.get('dsn'):
        return DatabaseConfig(dsn=str(dsn), pool_min_size=pool_min, pool_max_size=pool_max, search_index_prefix=prefix)
    password = _resolve_secret(raw, 'password', 'password_env')
    return DatabaseConfig(
        host=str(raw['host']),
        port=int(raw['port']),  # type: ignore[arg-type]
        name=str(raw['name']),
        user=str(raw['user']),
        password=password,
        pool_min_size=pool_min,
        pool_max_size=pool_max,
        search_index_prefix=prefix,
    )


def _build_search(raw: dict[str, object]) -> SearchConfig:
    password = _resolve_secret(raw, 'password', 'password_env')
    api_key = _resolve_secret(raw, 'api_key', 'api_key_env')
    user_val = raw.get('user')
    backend_val = raw.get('backend', 'opensearch')
    if backend_val not in ('opensearch', 'meilisearch'):
        raise ValueError(f"SearchConfig: backend must be 'opensearch' or 'meilisearch', got {backend_val!r}")
    return SearchConfig(
        host=str(raw['host']),
        port=int(raw['port']),  # type: ignore[arg-type]
        backend=backend_val,  # type: ignore[arg-type]
        user=str(user_val) if user_val is not None else None,
        password=password,
        api_key=api_key,
    )


def _build_cache_set(raw: dict[str, object]) -> CacheSetConfig:
    kwargs: dict[str, object] = {}
    if 'enabled' in raw:
        kwargs['enabled'] = bool(raw['enabled'])
    return CacheSetConfig(**kwargs)


def _resolve_cache_path(raw_path: str | None, toml_path: Path) -> Path:
    """Resolve ``[cache].path`` the same way *schema_dir* is resolved: ``~``
    expanded, then made absolute relative to the directory containing
    ``pylon.toml`` if not already absolute. Defaults to ``.pylon/cache``
    next to ``pylon.toml`` when unset.
    """
    expanded = Path(raw_path).expanduser() if raw_path else Path('.pylon/cache')
    if expanded.is_absolute():
        return expanded
    return (toml_path.parent / expanded).resolve()


def _build_model(raw: dict[str, object]) -> ModelConfig:
    api_style = raw['api_style']
    if api_style not in ('openai', 'anthropic'):
        raise ValueError(f"ModelConfig: api_style must be 'openai' or 'anthropic', got {api_style!r}")
    purpose = raw.get('purpose', 'embedding')
    if purpose not in ('embedding', 'chat'):
        raise ValueError(f"ModelConfig: purpose must be 'embedding' or 'chat', got {purpose!r}")
    secret = _resolve_secret(raw, 'secret', 'secret_env')
    client_id_val = raw.get('client_id')
    return ModelConfig(
        api_style=api_style,  # type: ignore[arg-type]
        api_url=str(raw['api_url']),
        model=str(raw['model']),
        client_id=str(client_id_val) if client_id_val is not None else None,
        secret=secret,
        purpose=purpose,  # type: ignore[arg-type]
    )


# Keys that are reserved TOML table names and must not be treated as branch/
# connection names when iterating a section for sub-tables.
_RESERVED_TOP_LEVEL = frozenset({'project', 'database', 'search', 'models'})

# Known scalar keys in each section — sub-tables within a section are named
# connections/branches.
_DATABASE_SCALAR_KEYS = frozenset(
    {
        'dsn',
        'host',
        'port',
        'name',
        'user',
        'password',
        'password_env',
        'pool_min_size',
        'pool_max_size',
        'search_index_prefix',
    }
)
# A key this set does not name is taken for a named connection, and dropped when it is not a
# sub-table either — which is how `backend = "meilisearch"` parsed as the default it overrides.
_SEARCH_SCALAR_KEYS = frozenset(
    {'host', 'port', 'backend', 'user', 'password', 'password_env', 'api_key', 'api_key_env'}
)
_MODELS_SCALAR_KEYS = frozenset({'api_style', 'api_url', 'model', 'client_id', 'secret', 'secret_env', 'purpose'})
_CACHE_SCALAR_KEYS = frozenset({'enabled', 'backend', 'max_size_mb', 'path'})


def load_config(path: str | Path | None = None) -> Config:
    """Parse a ``pylon.toml`` file and return a :class:`Config` instance.

    Args:
        path: Explicit path to the config file (any file name), or a
              directory to search upward from.  When omitted,
              ``$PYLON_CONFIG`` is used the same way if set; otherwise the
              directory tree is walked upward from the current working
              directory.

    Returns:
        A fully-constructed :class:`Config`.

    Raises:
        FileNotFoundError: When no ``pylon.toml`` can be located.
        KeyError / ValueError: When required keys are absent or invalid.

    Notes:
        ``[project]`` is required and must include ``schema-dir``.

        ``[search]`` and ``[models]`` are always normalised to the registry
        (dict) form internally, even when only a single connection is defined.

        For ``[database]``, named sub-tables (``[database.branch_name]``) are
        *sparse overrides* — only the differing keys need to be specified.
        The base ``[database]`` block is the fallback.  The active branch is
        selected via CLI flag or env var at the CLI layer, not here; this
        loader always uses the base ``[database]`` block.

        For ``[models]``, named sub-tables are independent peer configs, not
        overrides.
    """
    toml_path = _locate_toml(path)

    with toml_path.open('rb') as fh:
        raw: dict[str, object] = tomllib.load(fh)

    # ------------------------------------------------------------------
    # [database]
    # ------------------------------------------------------------------
    raw_db = raw.get('database')
    if not isinstance(raw_db, dict):
        raise KeyError('pylon.toml: required section [database] is missing or invalid.')

    # Extract only scalar keys for the base config; sub-tables are named connections.
    base_db_raw = {k: v for k, v in raw_db.items() if k in _DATABASE_SCALAR_KEYS}
    database = _build_database(base_db_raw)

    # Build the named-connections registry.  "default" is always the base block;
    # each sub-table is a sparse override (inherits unset keys from the base).
    connections: dict[str, DatabaseConfig] = {'default': database}
    for key, value in raw_db.items():
        if key in _DATABASE_SCALAR_KEYS or not isinstance(value, dict):
            continue
        db = _build_database({**base_db_raw, **value})
        # Never inherited from the base block: a prefix shared with it is the
        # collision the prefix exists to prevent.
        explicit, prefix = _explicit_search_index_prefix(value)
        connections[key] = replace(
            db, search_index_prefix=prefix if explicit else _default_search_index_prefix(db, key)
        )

    # ------------------------------------------------------------------
    # [search]
    # ------------------------------------------------------------------
    search: SearchConfig | SearchRegistry | None = None
    raw_search = raw.get('search')

    if isinstance(raw_search, dict):
        base_search_raw = {k: v for k, v in raw_search.items() if k in _SEARCH_SCALAR_KEYS}
        registry: SearchRegistry = {}

        if base_search_raw:
            registry['default'] = _build_search(base_search_raw)

        for key, value in raw_search.items():
            if key in _SEARCH_SCALAR_KEYS:
                continue
            if isinstance(value, dict):
                # Named search connections are sparse overrides of the base —
                # same pattern as [database.branch_name].
                merged = {**base_search_raw, **value}
                registry[key] = _build_search(merged)

        search = registry if registry else None

    # ------------------------------------------------------------------
    # [models]
    # ------------------------------------------------------------------
    models: ModelConfig | ModelRegistry | None = None
    raw_models = raw.get('models')

    if isinstance(raw_models, dict):
        base_models_raw = {k: v for k, v in raw_models.items() if k in _MODELS_SCALAR_KEYS}
        model_registry: ModelRegistry = {}

        if base_models_raw:
            model_registry['default'] = _build_model(base_models_raw)

        for key, value in raw_models.items():
            if key in _MODELS_SCALAR_KEYS:
                continue
            if isinstance(value, dict):
                model_registry[key] = _build_model(value)

        models = model_registry if model_registry else None

    # ------------------------------------------------------------------
    # [project]
    # ------------------------------------------------------------------
    raw_project = raw.get('project')
    if not isinstance(raw_project, dict):
        raise KeyError('pylon.toml: required section [project] is missing or invalid.')

    schema_dir_raw = raw_project.get('schema-dir')
    if not schema_dir_raw:
        raise KeyError("pylon.toml: [project] requires 'schema-dir'.")

    schema_dir = (toml_path.parent / str(schema_dir_raw)).resolve()
    name_raw = raw_project.get('name')
    pyql_raw = raw_project.get('pyql')
    project = ProjectConfig(
        schema_dir=schema_dir,
        name=str(name_raw) if name_raw is not None else None,
        pyql=str(pyql_raw) if pyql_raw is not None else None,
    )

    # ------------------------------------------------------------------
    # [webserver] / [ui]
    # ------------------------------------------------------------------
    # Both dataclasses use slots=True, so unset fields must be omitted from the
    # constructor call (not looked up as class attributes — slots replaces those
    # with plain descriptors, not the default values) for the dataclass default
    # to apply.
    webserver_kwargs: dict[str, object] = {}
    if isinstance(raw_webserver := raw.get('webserver'), dict):
        if 'host' in raw_webserver:
            webserver_kwargs['host'] = str(raw_webserver['host'])
        if 'port' in raw_webserver:
            webserver_kwargs['port'] = int(raw_webserver['port'])  # type: ignore[arg-type]
    webserver = WebserverConfig(**webserver_kwargs)

    ui_kwargs: dict[str, object] = {}
    if isinstance(raw_ui := raw.get('ui'), dict) and 'enabled' in raw_ui:
        ui_kwargs['enabled'] = bool(raw_ui['enabled'])
    ui = UiConfig(**ui_kwargs)

    metrics_kwargs: dict[str, object] = {}
    if isinstance(raw_metrics := raw.get('metrics'), dict) and 'enabled' in raw_metrics:
        metrics_kwargs['enabled'] = bool(raw_metrics['enabled'])
    metrics = MetricsConfig(**metrics_kwargs)

    # ------------------------------------------------------------------
    # [cache]
    # ------------------------------------------------------------------
    cache_kwargs: dict[str, object] = {}
    raw_cache = raw.get('cache')
    raw_cache_path = None
    if isinstance(raw_cache, dict):
        if 'enabled' in raw_cache:
            cache_kwargs['enabled'] = bool(raw_cache['enabled'])
        if 'backend' in raw_cache:
            backend_val = raw_cache['backend']
            if backend_val != 'lmdb':
                raise ValueError(f"CacheConfig: backend must be 'lmdb', got {backend_val!r}")
            cache_kwargs['backend'] = backend_val
        if 'max_size_mb' in raw_cache:
            cache_kwargs['max_size_mb'] = int(raw_cache['max_size_mb'])  # type: ignore[arg-type]
        if 'path' in raw_cache:
            raw_cache_path = str(raw_cache['path'])

        raw_sets = raw_cache.get('sets')
        if isinstance(raw_sets, dict):
            cache_kwargs['sets'] = {
                name: _build_cache_set(value) for name, value in raw_sets.items() if isinstance(value, dict)
            }
    cache_kwargs['path'] = _resolve_cache_path(raw_cache_path, toml_path)
    cache = CacheConfig(**cache_kwargs)

    return Config(
        database=database,
        project=project,
        search=search,
        models=models,
        connections=connections,
        webserver=webserver,
        ui=ui,
        metrics=metrics,
        cache=cache,
        toml_path=toml_path,
    )


__all__ = [
    'CacheConfig',
    'CacheSetConfig',
    'Config',
    'DatabaseConfig',
    'ModelConfig',
    'ProjectConfig',
    'SearchConfig',
    'UiConfig',
    'WebserverConfig',
    'load_config',
]
