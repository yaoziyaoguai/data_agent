"""合成 SQLite 数据平台：持久提交查证、只读编译、结果分页及取消。"""
import argparse
from collections import OrderedDict
import contextlib
import copy
from datetime import datetime
import hashlib
import hmac
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
import re
from pathlib import Path
import sqlite3
import tempfile
import threading
import time
from urllib.request import ProxyHandler, Request, build_opener
import weakref

ROOT = Path(__file__).resolve().parents[2]
ALLOWED_FUNCTIONS = {
    'sum','count','min','max','avg','total','group_concat','string_agg',
    'coalesce','nullif','ifnull','iif','typeof','cast',
    'like','glob','substr','substring','trim','ltrim','rtrim','instr',
    'lower','upper','replace','char','length','octet_length','char_length','character_length',
    'concat','concat_ws','printf','format','unicode','hex','quote',
    'round','abs','sign','ceil','ceiling','floor','trunc','mod','pow','power','sqrt','ln','log','log10','log2','exp',
    'strftime','date','datetime','time','julianday','unixepoch','timediff',
    'row_number','rank','dense_rank','ntile','percent_rank','cume_dist','lag','lead','first_value','last_value','nth_value',
    'json','json_extract','json_type','json_valid','json_array_length','json_quote',
}
LOCK = threading.Lock()
BUSINESS_SOURCE_FILES = ('schema.sql', 'seed.sql', 'etl.sql')
SOURCE_FILES = BUSINESS_SOURCE_FILES + ('knowledge-manifest.json',)
# 血缘与来源绑定修订；内容指纹独立保存，不能塞入要求单调整数的接口版本。
PLATFORM_SOURCE_VERSION = '2'
# 旧三文件协议只有这一固定快照；迁移不能借新元信息改写其历史含义。
LEGACY_SNAPSHOT_EXCLUSIVE = '2026-02-04T00:00:00Z'
SOURCE_JSON_BYTES_LIMIT = 8 * 1024 * 1024
CATALOG_PAGE_BYTES_LIMIT = 16 * 1024 * 1024


def json_bytes(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode('utf-8')


class CatalogPayloadLimit(ValueError):
    def __init__(self, scope, actual, limit):
        super().__init__(f'目录{scope}为{actual}字节，超过{limit}字节上限。')


class SourceVersionConflict(RuntimeError):
    """旧业务库不能与未经核验的新来源混用。"""


def source_documents(directory, names=SOURCE_FILES):
    return {name: (directory / name).read_text(encoding='utf-8') for name in names}


def source_hashes(documents):
    return {name: hashlib.sha256(body.encode()).hexdigest() for name, body in documents.items()}


def source_fingerprint(hashes):
    return hashlib.sha256(json.dumps(hashes, sort_keys=True).encode()).hexdigest()


_ROW_JSON_ENCODER = json.JSONEncoder(ensure_ascii=False, default=lambda blob: {'bytes': blob.hex()}).encode


def file_stat(path):
    try:
        st = os.stat(path)
    except FileNotFoundError:
        return None
    return (st.st_mtime_ns, st.st_size, st.st_ino)


def read_json_with_stat(path):
    """原子获取文件句柄的 stat 与 JSON 内容，避免读后 stat 竞态。"""
    try:
        fd = os.open(path, os.O_RDONLY)
    except FileNotFoundError:
        return None, None
    try:
        st = os.fstat(fd)
        stat_key = (st.st_mtime_ns, st.st_size, st.st_ino)
        with os.fdopen(fd, 'r', encoding='utf-8') as handle:
            fd = -1
            return stat_key, json.load(handle)
    finally:
        if fd >= 0:
            os.close(fd)


def database_fingerprint(db):
    # 未标记的旧库只有在结构和全部业务行均与重建结果相同时，才可认领当前来源。
    objects = db.execute("SELECT type,name,tbl_name,sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name").fetchall()
    contents = {}
    encode_row = _ROW_JSON_ENCODER
    for kind, name, _, _ in objects:
        if kind == 'table':
            rows = db.execute('SELECT * FROM "' + name.replace('"', '""') + '"').fetchall()
            contents[name] = sorted(encode_row(row) for row in rows)
    return hashlib.sha256(json.dumps({'objects': objects, 'rows': contents}, ensure_ascii=False, sort_keys=True).encode()).hexdigest()


def build_business(db, documents):
    for name in ('schema.sql', 'seed.sql'):
        db.executescript(documents[name])
    reads, writes = set(), set()
    def record_read(action, first, _second, _database, _trigger):
        if action == sqlite3.SQLITE_READ:
            reads.add(first)
        if action == sqlite3.SQLITE_INSERT:
            writes.add(first)
        return sqlite3.SQLITE_OK
    db.set_authorizer(record_read)
    try:
        db.executescript(documents['etl.sql'])
    finally:
        db.set_authorizer(None)
    return sorted(reads - writes)

def sql_diagnostic(error):
    code = getattr(error, 'sqlite_errorname', 'sql_error')
    message = str(error)
    if code == 'SQLITE_INTERRUPT':
        code, message = 'query_timeout', '查询执行超过允许时间，已中止。'
    if isinstance(error, OverflowError):
        code, message = 'parameter_out_of_range', '整数参数超出 SQLite 有符号 64 位范围。'
    return {'code': code, 'message': message[:1000]}

class ReadGuard:
    """语句级只读授权。物理表按封闭授权集逐次判定；SQLite内部对象拒绝。
    其余名字只放行当前语句声明的虚拟关系（CTE/子查询别名）：SQLite对这类引用会以
    关系名触发SQLITE_READ，且早于其主体SELECT事件，无法按事件顺序识别——改为用裸探针
    证明该名字离开本语句不可解析；json_each、pragma_*、dbstat等引擎eponymous对象能
    独立解析，因而不是语句内虚拟关系，照旧拒绝。探针经独立只读连接执行，不复用被
    授权语句的连接。"""

    def __init__(self, tables, probe, denied_tables=()):
        self.tables, self.probe = tables, probe
        self.virtual = set()
        self.denied_tables = denied_tables
        self.denied = False

    def statement_local(self, name):
        quoted = '"' + name.replace('"', '""') + '"'
        try:
            self.probe.execute('SELECT 1 FROM ' + quoted + ' LIMIT 0').fetchall()
            return False
        except sqlite3.Error as error:
            return str(error).startswith('no such table')

    def __call__(self, action, first, second, _database, _trigger):
        if action == sqlite3.SQLITE_READ:
            if first in self.denied_tables:
                self.denied = True
                return sqlite3.SQLITE_DENY
            if first in self.tables or first in self.virtual:
                return sqlite3.SQLITE_OK
            if not first or first.startswith('sqlite_'):
                return sqlite3.SQLITE_DENY
            if self.statement_local(first):
                self.virtual.add(first)
                return sqlite3.SQLITE_OK
            return sqlite3.SQLITE_DENY
        if action == sqlite3.SQLITE_FUNCTION:
            return sqlite3.SQLITE_OK if (second or '').lower() in ALLOWED_FUNCTIONS else sqlite3.SQLITE_DENY
        return sqlite3.SQLITE_OK if action in (sqlite3.SQLITE_SELECT, sqlite3.SQLITE_RECURSIVE) else sqlite3.SQLITE_DENY

BUSINESS_POOL_LIMIT = 16


def _close_pair(pair):
    for conn in pair:
        with contextlib.suppress(sqlite3.Error):
            conn.close()


def _close_resources(ledger_db, pool, pool_lock, pool_state):
    with pool_lock:
        pool_state['closed'] = True
        pairs = list(pool)
        pool.clear()
    for pair in pairs:
        _close_pair(pair)
    if ledger_db is not None:
        with contextlib.suppress(sqlite3.Error):
            ledger_db.close()


class Platform:
    def __init__(self, directory, source_directory=None):
        directory.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.business = directory / 'business.sqlite'
        self.ledger = directory / 'submissions.sqlite'
        self.source_directory = Path(source_directory or os.environ.get('DATA_AGENT_SYNTHETIC_SOURCE_DIRECTORY', ROOT / 'docs/sources'))
        self.manifest_file = directory / 'source-manifest.json'
        self.source_snapshot = directory / 'source-snapshot'
        stats_before = self._stat_sources()
        self.documents = source_documents(self.source_directory)
        stats_after = self._stat_sources()
        self._source_stats = stats_before if stats_before is not None and stats_before == stats_after else None
        metadata = json.loads(self.documents['knowledge-manifest.json'])
        snapshot_exclusive = metadata.get('snapshot_exclusive')
        if not isinstance(snapshot_exclusive, str):
            raise ValueError('invalid synthetic snapshot')
        snapshot = datetime.strptime(snapshot_exclusive, '%Y-%m-%dT%H:%M:%SZ')
        if snapshot.strftime('%Y-%m-%dT%H:%M:%SZ') != snapshot_exclusive:
            raise ValueError('invalid synthetic snapshot')
        self.snapshot_exclusive = snapshot_exclusive
        self.data_freshness = 'synthetic_snapshot_' + snapshot.strftime('%Y-%m-%d')
        self.hashes = source_hashes(self.documents)
        self.source_fingerprint = source_fingerprint(self.hashes)
        self.platform_version = os.environ.get('DATA_AGENT_SYNTHETIC_PLATFORM_VERSION', PLATFORM_SOURCE_VERSION)
        if (not self.platform_version.isascii() or not self.platform_version.isdigit()
                or self.platform_version.startswith('0') or len(self.platform_version) > 16):
            raise ValueError('invalid synthetic platform version')
        self.prepare_sources()
        with contextlib.closing(sqlite3.connect(f'file:{self.business}?mode=ro', uri=True)) as db:
            self.allowed_tables = {row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")}
        self.etl_nodes = {}
        for node in metadata.get('etl_nodes', []):
            target, upstream, sql = node['target_table'], node['upstream_tables'], node['sql']
            if (target not in self.allowed_tables or target in self.etl_nodes
                    or not set(upstream) <= self.allowed_tables
                    or not sql.strip() or sql.strip() not in self.documents['etl.sql']
                    or not re.search(r'\bINSERT\s+INTO\s+' + re.escape(target) + r'\b', sql, re.I)):
                raise ValueError('invalid ETL source node')
            self.etl_nodes[target] = {'id':'build-' + target.replace('_','-'), 'sql':sql, 'upstream_ids':upstream}
        if not self.etl_nodes:
            # 旧回归夹具只有一个加工目标；日常多目标包显式提供每表的真实加工节点。
            targets = set(re.findall(r'\bINSERT\s+INTO\s+(\w+)', self.documents['etl.sql'], re.I))
            if len(targets) == 1:
                target = next(iter(targets))
                self.etl_nodes[target] = {'id':'build-' + target.replace('_','-'), 'sql':self.documents['etl.sql'], 'upstream_ids':self.upstream_ids}
        self._lock = threading.Lock()
        self._cache_lock = threading.Lock()
        self._business_pool = []
        self._pool_state = {'closed': False}
        self._permissions_cache = None
        self._catalog_cache = None
        self._result_cache = OrderedDict()
        self._ledger_db = sqlite3.connect(self.ledger, check_same_thread=False, timeout=5.0)
        self._ledger_db.row_factory = sqlite3.Row
        self._finalizer = weakref.finalize(self, _close_resources, self._ledger_db, self._business_pool, self._cache_lock, self._pool_state)
        with self._ledger_db:
            self._ledger_db.execute('CREATE TABLE IF NOT EXISTS submissions(id TEXT PRIMARY KEY,owner TEXT,fp TEXT,payload TEXT,state TEXT,result TEXT,ready_at REAL,expires_at REAL,cancel TEXT DEFAULT "none")')
            if 'diagnostic' not in {column[1] for column in self._ledger_db.execute('PRAGMA table_info(submissions)')}:
                self._ledger_db.execute('ALTER TABLE submissions ADD COLUMN diagnostic TEXT')
        self.delay = float(os.environ.get('DATA_AGENT_QUERY_DELAY_SECONDS', '0.5'))
        self.ttl = float(os.environ.get('DATA_AGENT_RESULT_TTL_SECONDS', '86400'))
        self.unknown = os.environ.get('DATA_AGENT_MOCK_SUBMIT_UNKNOWN') == '1'
        self.catalog_file = directory / 'catalog.json'
        self.permissions_file = directory / 'permissions.json'
        self.identities = set(json.loads(os.environ.get('DATA_AGENT_DEV_IDENTITIES', '{}')).values())

    def close(self):
        self._finalizer()

    def _stat_sources(self):
        stats = []
        for name in SOURCE_FILES:
            key = file_stat(self.source_directory / name)
            if key is None:
                return None
            stats.append(key)
        return tuple(stats)

    @contextlib.contextmanager
    def _business_connections(self):
        pair = None
        with self._cache_lock:
            if self._business_pool:
                pair = self._business_pool.pop()
        if pair is None:
            # 禁用语句缓存以保证每次 EXPLAIN 与执行均触发 prepare 与 ReadGuard；
            # 探针连接与被守卫查询连接严格分离，不共用同一连接；使用有界借还池避免短连接线程退出泄漏 FD。
            db = sqlite3.connect(f'file:{self.business}?mode=ro', uri=True, cached_statements=0, check_same_thread=False)
            probe = sqlite3.connect(f'file:{self.business}?mode=ro', uri=True, cached_statements=0, check_same_thread=False)
            pair = (db, probe)
        db, probe = pair
        try:
            yield db, probe
        finally:
            with contextlib.suppress(sqlite3.Error): db.set_progress_handler(None, 0)
            with contextlib.suppress(sqlite3.Error): db.set_authorizer(None)
            returned = False
            with self._cache_lock:
                if not self._pool_state['closed'] and len(self._business_pool) < BUSINESS_POOL_LIMIT:
                    self._business_pool.append(pair)
                    returned = True
            if not returned:
                _close_pair(pair)

    def _parse_result(self, qid, raw):
        if raw is None:
            return None
        cached = self._result_cache.get(qid)
        if cached is not None and cached[0] == raw:
            self._result_cache.move_to_end(qid)
            return cached[1]
        parsed = json.loads(raw)
        self._result_cache[qid] = (raw, parsed)
        if len(self._result_cache) > 64:
            self._result_cache.popitem(last=False)
        return parsed

    def prepare_sources(self):
        if self.manifest_file.exists():
            try:
                manifest = json.loads(self.manifest_file.read_text())
                if set(manifest.get('files', {})) == set(BUSINESS_SOURCE_FILES):
                    # 同源升级只补冻结元信息；独立重建核对，业务库与原结果账本保持原字节。
                    core_hashes = {name: self.hashes[name] for name in BUSINESS_SOURCE_FILES}
                    with contextlib.closing(sqlite3.connect(f'file:{self.business}?mode=ro', uri=True)) as db:
                        actual = database_fingerprint(db)
                    with contextlib.closing(sqlite3.connect(':memory:')) as expected:
                        upstream = build_business(expected, self.documents)
                        expected_fingerprint = database_fingerprint(expected)
                    if (manifest.get('schema_version') != 1
                            or self.snapshot_exclusive != LEGACY_SNAPSHOT_EXCLUSIVE
                            or manifest.get('files') != core_hashes
                            or manifest.get('source_fingerprint') != source_fingerprint(core_hashes)
                            or manifest.get('platform_version') != self.platform_version
                            or source_hashes(source_documents(self.source_snapshot, BUSINESS_SOURCE_FILES)) != core_hashes
                            or manifest.get('business_fingerprint') != actual
                            or actual != expected_fingerprint
                            or manifest.get('etl_upstream_ids') != upstream):
                        raise SourceVersionConflict('旧来源与当前资料不一致；保留旧库及查询账本，使用新的运行目录。')
                    self.upstream_ids = upstream
                    self.persist_source_manifest(actual)
                    return
                snapshot_hashes = source_hashes(source_documents(self.source_snapshot))
                with contextlib.closing(sqlite3.connect(f'file:{self.business}?mode=ro', uri=True)) as db:
                    actual = database_fingerprint(db)
                if (manifest['schema_version'] != 1
                        or manifest['source_fingerprint'] != self.source_fingerprint
                        or manifest['platform_version'] != self.platform_version
                        or manifest['files'] != self.hashes
                        or snapshot_hashes != self.hashes
                        or manifest['business_fingerprint'] != actual
                        or not isinstance(manifest['etl_upstream_ids'], list)
                        or any(not isinstance(value, str) for value in manifest['etl_upstream_ids'])):
                    raise SourceVersionConflict('来源版本或实际业务库已变化；请使用新的运行目录，保留旧目录查询账本和结果。')
                self.upstream_ids = manifest['etl_upstream_ids']
                return
            except (KeyError, ValueError, OSError, sqlite3.Error) as error:
                raise SourceVersionConflict('来源标记或快照无法核验；请使用新的运行目录，保留旧业务库。') from error

        if self.business.exists():
            with contextlib.closing(sqlite3.connect(':memory:')) as expected:
                self.upstream_ids = build_business(expected, self.documents)
                expected_fingerprint = database_fingerprint(expected)
            with contextlib.closing(sqlite3.connect(f'file:{self.business}?mode=ro', uri=True)) as actual:
                if database_fingerprint(actual) != expected_fingerprint:
                    raise SourceVersionConflict('未标记的旧业务库与当前来源不一致；请使用新的运行目录，旧库与查询账本保持原状。')
        else:
            # 失败或中断的建库不发布成可查询的 business.sqlite；未发布临时库单次构建并直接计算指纹。
            handle, temporary = tempfile.mkstemp(prefix='business-', suffix='.sqlite', dir=self.business.parent)
            os.close(handle)
            try:
                with contextlib.closing(sqlite3.connect(temporary)) as db:
                    db.execute('PRAGMA synchronous = OFF')
                    db.execute('PRAGMA temp_store = MEMORY')
                    self.upstream_ids = build_business(db, self.documents)
                    expected_fingerprint = database_fingerprint(db)
                    db.commit()
                    db.execute('PRAGMA synchronous = FULL')
                os.replace(temporary, self.business)
            finally:
                Path(temporary).unlink(missing_ok=True)
        self.persist_source_manifest(expected_fingerprint)

    def persist_source_manifest(self, expected_fingerprint):
        self.source_snapshot.mkdir(mode=0o700, exist_ok=True)
        for name, body in self.documents.items():
            (self.source_snapshot / name).write_text(body, encoding='utf-8')
        manifest = {'schema_version': 1, 'files': self.hashes,
                    'source_fingerprint': self.source_fingerprint,
                    'platform_version': self.platform_version,
                    'business_fingerprint': expected_fingerprint,
                    'etl_upstream_ids': self.upstream_ids}
        temporary = self.manifest_file.with_suffix('.json.tmp')
        temporary.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + '\n')
        os.replace(temporary, self.manifest_file)

    def require_sources(self):
        current_stats = self._stat_sources()
        if current_stats is not None and current_stats == self._source_stats:
            return
        try:
            unchanged = source_hashes(source_documents(self.source_directory)) == self.hashes
        except (OSError, UnicodeError):
            unchanged = False
        if not unchanged:
            raise SourceVersionConflict('来源文件已变化；当前实例暂停目录读取和新查询，请使用新的运行目录。旧查询仍可查证和读取。')
        self._source_stats = current_stats

    def _catalog_state(self):
        stat_key = file_stat(self.catalog_file)
        cached = self._catalog_cache
        if cached is not None and cached[0] == stat_key:
            return cached[1]
        with self._cache_lock:
            cached = self._catalog_cache
            if cached is not None and cached[0] == stat_key:
                return cached[1]
            actual_key, catalog = read_json_with_stat(self.catalog_file)
            if actual_key is None:
                tables = []
                with contextlib.closing(sqlite3.connect(f'file:{self.business}?mode=ro', uri=True)) as db:
                    for name, ddl in db.execute("SELECT name,sql FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"):
                        columns = [{'id': column[1], 'name': column[1], 'data_type': column[2] or 'TEXT',
                                    'nullable': not bool(column[3] or column[5]), 'comment': ''}
                                   for column in db.execute('PRAGMA table_info("' + name.replace('"', '""') + '")')]
                        node = self.etl_nodes.get(name)
                        tables.append({'id': name, 'name': name, 'platform_version': self.platform_version,
                                       'maintainer_id': 'alice', 'comment': '', 'ddl': ddl, 'columns': columns, 'node': node})
                catalog = {'source_namespace': 'synthetic-sqlite', 'tables': tables}
                by_id = dict.fromkeys(self.allowed_tables)
                has_file = False
            else:
                by_id = {table['id']: table['name'] for table in catalog['tables']}
                has_file = True
            by_id_keys = frozenset(by_id)
            entry = {
                'has_file': has_file,
                'catalog': catalog,
                'namespace': catalog['source_namespace'],
                'by_id': by_id,
                'by_id_keys': by_id_keys,
                'valid_tables': by_id_keys | self.allowed_tables,
                'snapshot': None,
                'table_sizes': None,
            }
            self._catalog_cache = (actual_key, entry)
            return entry

    def catalog(self, payload):
        self.require_sources()
        limit = payload.get('limit', 50)
        if type(limit) is not int or not 1 <= limit <= 50:
            raise ValueError('invalid_input')
        state = self._catalog_state()
        catalog = state['catalog']
        snapshot = state['snapshot']
        if snapshot is None:
            computed = hashlib.sha256(json.dumps({'catalog': catalog, 'source_fingerprint': self.source_fingerprint}, sort_keys=True, ensure_ascii=False).encode()).hexdigest()
            with self._cache_lock:
                if state['snapshot'] is None:
                    state['snapshot'] = computed
                snapshot = state['snapshot']
        if payload.get('snapshot_id') not in (None, snapshot):
            raise ValueError('version_conflict')
        cursor = payload.get('cursor')
        if cursor is None:
            offset = 0
        elif isinstance(cursor, str) and cursor.startswith(snapshot + ':') and cursor[len(snapshot) + 1:].isdigit():
            offset = int(cursor[len(snapshot) + 1:])
        else:
            raise ValueError('invalid_input')
        tables = catalog['tables']
        total = len(tables)
        if offset > total:
            raise ValueError('invalid_input')
        table_sizes = state['table_sizes']
        if table_sizes is None:
            with self._cache_lock:
                if state['table_sizes'] is None:
                    state['table_sizes'] = [None] * total
                table_sizes = state['table_sizes']
        source_namespace = catalog['source_namespace']
        authoritative = catalog.get('authoritative', True)
        def reply(entries, end):
            return {
                'schema_version': 1,
                'source_namespace': source_namespace,
                'snapshot_id': snapshot,
                'tables': entries,
                'next_cursor': snapshot + ':' + str(end) if end < total else None,
                'complete': end == total,
                'authoritative': authoritative,
            }
        page = []
        tables_bytes = 0
        for index in range(offset, min(total, offset + limit)):
            size = table_sizes[index]
            if size is None:
                size = len(json_bytes(tables[index]))
                table_sizes[index] = size
            if size > SOURCE_JSON_BYTES_LIMIT:
                raise CatalogPayloadLimit('来源', size, SOURCE_JSON_BYTES_LIMIT)
            next_tables_bytes = tables_bytes + size + (1 if page else 0)
            next_end = offset + len(page) + 1
            page_size = len(json_bytes(reply([], next_end))) + next_tables_bytes
            if page_size > CATALOG_PAGE_BYTES_LIMIT:
                if not page:
                    raise CatalogPayloadLimit('页', page_size, CATALOG_PAGE_BYTES_LIMIT)
                break
            page.append(tables[index])
            tables_bytes = next_tables_bytes
        return reply(copy.deepcopy(page), offset + len(page))

    def compile(self, payload, denied_tables=()):
        self.require_sources()
        sql = payload.get('sql', '')
        params = payload.get('parameters', {})
        if not isinstance(sql, str) or not sql.strip() or len(sql) > 24000 or not isinstance(params, dict):
            return {'state': 'rejected', 'reason': 'invalid_input'}
        guard = None
        try:
            with self._business_connections() as (db, probe):
                guard = ReadGuard(self.allowed_tables, probe, denied_tables)
                db.set_authorizer(guard)
                cursor = db.execute('EXPLAIN ' + sql, params)
                try:
                    cursor.fetchall()
                finally:
                    cursor.close()
            return {'state': 'passed', 'reason': None, 'target_id': 'synthetic-sqlite', 'target_version': self.platform_version, 'dialect': 'SQLite', 'read_only': True}
        except (sqlite3.Error, ValueError, TypeError, OverflowError) as error:
            if guard and guard.denied:
                raise ValueError('forbidden') from error
            return {'state': 'rejected', 'reason': 'sql_not_supported', 'diagnostic': sql_diagnostic(error), 'target_id': 'synthetic-sqlite', 'target_version': self.platform_version, 'dialect': 'SQLite', 'read_only': True}

    def permissions(self):
        stat_key = file_stat(self.permissions_file)
        cached = self._permissions_cache
        if cached is not None and cached[0] == stat_key:
            return cached[1]
        with self._cache_lock:
            cached = self._permissions_cache
            if cached is not None and cached[0] == stat_key:
                return cached[1]
            actual_key, parsed = read_json_with_stat(self.permissions_file)
            if actual_key is None:
                parsed = {}
            self._permissions_cache = (actual_key, parsed)
            return parsed

    def table_access(self, permissions, space, user):
        # 兼容共享的合成目录。已配置的用户清单（含空集）保留用户的明确授权。
        readers = permissions.get('table_readers', {}).get(space, {})
        if user not in readers:
            return None
        allowed = readers[user]
        if not isinstance(allowed, list) or any(not isinstance(table, str) for table in allowed):
            raise ValueError('invalid_input')
        return set(allowed)

    def catalog_access(self, payload):
        user = payload.get('user_id')
        space = payload.get('space_id')
        if space != 'demo' or not isinstance(user, str) or user not in self.identities:
            raise ValueError('forbidden')
        allowed = self.table_access(self.permissions(), space, user)
        if allowed is None:
            return {'space_id': space, 'user_id': user, 'namespace': 'synthetic-sqlite',
                    'table_ids': [], 'legacy_table_names': [], 'complete_access': True}
        state = self._catalog_state()
        # 自定义目录和旧样例可以并存；同名目录键不得替其他旧表取得许可。
        if not allowed <= state['valid_tables']:
            raise ValueError('invalid_input')
        return {'space_id': space, 'user_id': user, 'namespace': state['namespace'],
                'table_ids': sorted(allowed & state['by_id_keys']), 'legacy_table_names': sorted(allowed & self.allowed_tables),
                'complete_access': False}

    def query_denied_tables(self, permissions, space, owner):
        if owner in permissions.get('denied_query_users', []):
            raise ValueError('forbidden')
        allowed = self.table_access(permissions, space, owner)
        if allowed is None:
            return set()
        state = self._catalog_state()
        if state['has_file']:
            by_id = state['by_id']
            allowed.update(by_id[table_id] for table_id in tuple(allowed) if table_id in by_id)
        return self.allowed_tables - allowed

    def operate(self, path, payload):
        if path == '/catalog': return self.catalog(payload)
        if path == '/catalog-access': return self.catalog_access(payload)
        if path == '/validate':
            if 'owner_id' not in payload: return self.compile(payload)
            owner, space = payload['owner_id'], payload.get('space_id')
            if not isinstance(owner, str) or space != 'demo': raise ValueError('invalid_input')
            return self.compile(payload, self.query_denied_tables(self.permissions(), space, owner))
        if path == '/permissions':
            space = payload.get('space_id')
            denied = payload.get('denied_query_users')
            readers = payload.get('table_readers')
            if (not isinstance(space, str) or not space or not isinstance(denied, list)
                    or any(not isinstance(user, str) for user in denied)
                    or ('table_readers' in payload and (not isinstance(readers, dict)
                        or any(user not in self.identities or not isinstance(ids, list)
                               or any(not isinstance(table, str) or not table for table in ids)
                               for user, ids in readers.items())))):
                raise ValueError('invalid_input')
            current = self.permissions_file
            with self._lock:
                permissions = copy.deepcopy(self.permissions())
                permissions['denied_query_users'] = denied
                if readers is not None:
                    permissions.setdefault('table_readers', {})[space] = readers
                pending = current.with_suffix('.new')
                pending.write_text(json.dumps(permissions))
                pending.replace(current)
                with self._cache_lock:
                    self._permissions_cache = None
            req = Request(
                os.environ['DATA_AGENT_API_URL'] + '/internal/live-changes',
                data=json.dumps([{'kind': 'authority', 'space_id': space}]).encode(),
                headers={'Authorization': 'Bearer ' + os.environ['DATA_AGENT_INTERNAL_TOKEN'],
                         'Content-Type': 'application/json'},
            )
            with build_opener(ProxyHandler({})).open(req, timeout=3) as response:
                if response.status != 204:
                    raise OSError('权限已保存，变更通知未确认')
            return {'state': 'updated'}
        qid, owner = payload.get('query_id'), payload.get('owner_id')
        if not isinstance(qid, str) or not isinstance(owner, str): raise ValueError('invalid_input')
        permissions = self.permissions()
        denied_tables = self.query_denied_tables(permissions, 'demo', owner) if path in ('/submit', '/status', '/results', '/result-authority') else set()
        if path == '/submit':
            if payload.get('target_id') != 'synthetic-sqlite' or payload.get('target_version') != self.platform_version:
                raise ValueError('version_conflict')
            if self.compile(payload, denied_tables)['state'] != 'passed': raise ValueError('sql_not_supported')
            fp = hashlib.sha256(json.dumps(payload, sort_keys=True).encode()).hexdigest()
            with self._lock:
                db = self._ledger_db
                row = db.execute('SELECT fp FROM submissions WHERE id=? AND owner=?', (qid, owner)).fetchone()
                if row and row['fp'] != fp: raise ValueError('idempotency_conflict')
                if not row:
                    now = time.time()
                    with db:
                        db.execute('INSERT INTO submissions(id,owner,fp,payload,state,ready_at,expires_at) VALUES(?,?,?,?,?,?,?)',
                                   (qid, owner, fp, json.dumps(payload), 'running', now + self.delay, now + self.ttl))
            if self.unknown: raise ValueError('outcome_unknown')
            return {'query_id': qid, 'state': 'running', 'result_ref': None, 'source': 'mock'}
        with self._lock:
            db = self._ledger_db
            row = db.execute('SELECT * FROM submissions WHERE id=? AND owner=?', (qid, owner)).fetchone()
            if not row: raise ValueError('not_available')
            if path in ('/results', '/result-authority') and denied_tables:
                # 保存的 SQL 不重新取数。用同一 SQLite 授权回调核验当前表权限。
                if self.compile(json.loads(row['payload']), denied_tables)['state'] != 'passed':
                    raise ValueError('result_unavailable')
            if path == '/result-authority':
                if time.time() > row['expires_at']: raise ValueError('result_expired')
                if row['state'] != 'succeeded' or not row['result']: raise ValueError('result_unavailable')
                saved = self._parse_result(qid, row['result'])
                if payload.get('result_ref') != saved['result_ref']: raise ValueError('result_unavailable')
                return {'query_id': qid, 'owner_id': owner, 'result_ref': saved['result_ref'], 'state': 'available', 'source': 'mock',
                        'saved_row_count': len(saved['rows']), 'saved_result_complete': not saved['truncated']}
            if path == '/cancel':
                if row['state'] == 'running':
                    with db: db.execute('UPDATE submissions SET state="cancelled",cancel="completed" WHERE id=?', (qid,))
                diagnostic = json.loads(row['diagnostic']) if row['diagnostic'] else None
                return {'query_id': qid, 'state': 'cancelled' if row['state'] == 'running' else row['state'],
                        'cancel_state': 'completed' if row['state'] == 'running' else row['cancel'],
                        'result_ref': qid if row['state'] == 'succeeded' else None,
                        **({'error': 'sql_execution_failed', 'diagnostic': diagnostic} if diagnostic else {})}
            state = row['state']
            result = self._parse_result(qid, row['result'])
            diagnostic = json.loads(row['diagnostic']) if row['diagnostic'] else None
            if state == 'running' and time.time() >= row['ready_at']:
                args = json.loads(row['payload'])
                deadline = time.monotonic() + 3
                try:
                    with self._business_connections() as (source, probe):
                        source.set_authorizer(ReadGuard(self.allowed_tables, probe, denied_tables))
                        source.set_progress_handler(lambda: int(time.monotonic() > deadline), 1000)
                        cursor = source.execute(args['sql'], args.get('parameters', {}))
                        try:
                            rows = cursor.fetchmany(1001)
                            description = cursor.description or []
                        finally:
                            cursor.close()
                    truncated = len(rows) > 1000
                    rows = rows[:1000]
                    columns = [{'name': col[0],
                                'type': ('integer' if any(isinstance(r[i], int) for r in rows) and all(r[i] is None or isinstance(r[i], int) for r in rows)
                                         else 'number' if any(isinstance(r[i], (int, float)) for r in rows) and all(r[i] is None or isinstance(r[i], (int, float)) for r in rows)
                                         else 'text'),
                                'encoding': 'decimal_string'} for i, col in enumerate(description)]
                    result = {'query_id': qid, 'source': 'mock', 'columns': columns,
                              'rows': [[None if cell is None else str(cell) for cell in r] for r in rows],
                              'result_complete': not truncated, 'truncated': truncated,
                              'data_freshness': self.data_freshness, 'result_ref': qid, 'next_cursor': None,
                              'saved_row_count': len(rows), 'saved_result_complete': not truncated}
                    state = 'succeeded'
                except (sqlite3.Error, ValueError, TypeError, OverflowError) as error:
                    state = 'failed'
                    diagnostic = sql_diagnostic(error)
                raw_result = json.dumps(result) if result is not None else None
                with db:
                    db.execute('UPDATE submissions SET state=?,result=?,diagnostic=? WHERE id=?',
                               (state, raw_result, json.dumps(diagnostic) if diagnostic else None, qid))
                if raw_result is not None:
                    self._result_cache[qid] = (raw_result, result)
                    if len(self._result_cache) > 64:
                        self._result_cache.popitem(last=False)
            if path == '/results':
                if time.time() > row['expires_at']: raise ValueError('result_expired')
                if state != 'succeeded': raise ValueError('result_unavailable')
                cursor = payload.get('cursor')
                if cursor is not None and (not isinstance(cursor, str) or not cursor.isascii() or not cursor.isdigit() or (cursor != '0' and cursor.startswith('0'))):
                    raise ValueError('invalid_input')
                offset = int(cursor or 0)
                if offset > len(result['rows']): raise ValueError('invalid_input')
                page = result['rows'][offset:offset + 100]
                end = offset + len(page)
                return {**result, 'rows': page, 'next_cursor': str(end) if end < len(result['rows']) else None,
                        'result_complete': result['result_complete'] and offset == 0 and end == len(result['rows']),
                        'fetched_offset': str(offset), 'saved_row_count': len(result['rows']),
                        'saved_result_complete': not result['truncated']}
            if path not in ('/lookup', '/status'): raise ValueError('not_available')
            return {'query_id': qid, 'state': state, 'result_ref': qid if state == 'succeeded' else None, 'source': 'mock',
                    **({'error': 'sql_execution_failed', 'diagnostic': diagnostic} if diagnostic else {})}


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    disable_nagle_algorithm = True
    timeout = 60

    def log_message(self, *_args):
        pass

    def send(self, status, value, close=False):
        body = json_bytes(value)
        if close:
            self.close_connection = True
        try:
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            if self.close_connection:
                self.send_header('Connection', 'close')
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def do_GET(self):
        # 若 GET 意外携带未消费请求体，响应后主动断连以维持 HTTP/1.1 帧边界。
        raw_length = self.headers.get('Content-Length')
        close = bool(self.headers.get('Transfer-Encoding')) or (raw_length is not None and raw_length != '0')
        if self.path == '/health':
            self.send(200, {'state': 'healthy', 'source': 'mock'}, close=close)
        else:
            self.send(404, {'code': 'not_available'}, close=close)

    def do_POST(self):
        # 鉴权失败、分块传输或长度非法时未消费请求体，必须关闭连接防止污染 keep-alive 帧边界。
        if self.headers.get('Transfer-Encoding'):
            return self.send(409, {'code': 'invalid_input'}, close=True)
        if not hmac.compare_digest(self.headers.get('Authorization', ''), 'Bearer ' + self.server.token):
            return self.send(401, {'code': 'unauthenticated'}, close=True)
        raw_length = self.headers.get('Content-Length')
        try:
            size = int(raw_length) if raw_length is not None else 0
        except ValueError:
            return self.send(409, {'code': 'invalid_input'}, close=True)
        if size < 2 or size > 131072:
            return self.send(409, {'code': 'invalid_input'}, close=True)
        try:
            raw = self.rfile.read(size)
        except OSError:
            self.close_connection = True
            return
        if len(raw) != size:
            self.close_connection = True
            return
        try:
            data = json.loads(raw)
            result = self.server.platform.operate(self.path, data)
            self.send(200, result)
        except SourceVersionConflict as error:
            self.send(409, {'code': 'version_conflict', 'message': str(error)})
        except CatalogPayloadLimit as error:
            self.send(413, {'code': 'payload_limit', 'message': str(error)})
        except ValueError as e:
            self.send(409, {'code': str(e) if str(e) in {'forbidden', 'invalid_input', 'sql_not_supported', 'idempotency_conflict', 'outcome_unknown', 'not_available', 'result_expired', 'result_unavailable', 'version_conflict'} else 'invalid_input'})
        except (sqlite3.Error, OSError):
            self.send(503, {'code': 'upstream_failed'})
        except Exception:
            self.close_connection = True
            raise

if __name__=='__main__':
    parser=argparse.ArgumentParser();parser.add_argument('--directory',type=Path,required=True);parser.add_argument('--port',type=int,required=True);args=parser.parse_args()
    token=os.environ['DATA_AGENT_INTERNAL_TOKEN']
    if len(token)<32: raise RuntimeError('internal token required')
    server=ThreadingHTTPServer(('127.0.0.1',args.port),Handler);server.token=token;server.platform=Platform(args.directory);server.serve_forever()
