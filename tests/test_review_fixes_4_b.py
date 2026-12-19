"""Regression tests for the fourth review pass (worktree b: Python modules,
schema registry/migrations planner, OpenAPI).

Each test names the finding it pins. Rust-only fixes are covered by
``cargo test --lib`` (``schema::migrate::tests::retyped_key_recreates_foreign_keys_and_alters_before_create``,
``openapi::tests::test_docs_html_escapes_title_and_url``).
"""

import asyncio
import os
import signal
import subprocess
import sys
import threading
import time
import types

import pytest

requests = pytest.importorskip("requests")

from cello import App, Blueprint, Response, orm

_PORT = [25000]


def _next_port():
    _PORT[0] += 1
    return _PORT[0]


def _serve(app, ready_path="/__ping__"):
    port = _next_port()
    threading.Thread(target=lambda: app.run(host="127.0.0.1", port=port), daemon=True).start()
    base = f"http://127.0.0.1:{port}"
    deadline = time.time() + 10
    while time.time() < deadline:
        try:
            requests.get(base + ready_path, timeout=0.5)
            return base
        except Exception:
            time.sleep(0.05)
    raise RuntimeError("server never came up")


def _app():
    app = App()

    @app.get("/__ping__")
    def ping(request):
        return {"ok": True}

    return app


_LOOP = asyncio.new_event_loop()


def _run(coro):
    return _LOOP.run_until_complete(coro)


# ── H37: ORM placeholders and ForeignKey attribute sync ─────────────────────


class _QAuthor(orm.Model):
    id = orm.AutoField()
    name = orm.CharField(max_length=50)

    class Meta:
        table_name = "rf4b_author"


class _QBook(orm.Model):
    id = orm.AutoField()
    active = orm.BooleanField(db_column="active?", null=True)
    title = orm.CharField(max_length=50, db_column='ti"?tle', null=True)
    author = orm.ForeignKey(_QAuthor, null=True)

    class Meta:
        table_name = "rf4b_book"


def test_h37_question_mark_in_quoted_identifier_is_not_a_placeholder():
    qs = _QBook.objects.filter(active=True, title__contains="a?b").filter(id__in=[1, 2])
    sql, params = qs._select_sql()
    assert '"active?" = $1' in sql
    assert '"ti""?tle" LIKE $2' in sql
    assert '"id" IN ($3, $4)' in sql
    assert params == [True, "%a?b%", 1, 2]


def test_h37_fk_id_kwarg_and_assignment_keep_name_in_sync():
    b = _QBook(author_id=42)
    assert b.author == 42 and b.author_id == 42
    a = _QAuthor(id=7, name="x")
    b = _QBook(author=a)
    assert b.author is a and b.author_id == 7
    # Re-pointing the id drops the now-stale instance ...
    b.author_id = 20
    assert b.author == 20 and b.author_id == 20
    # ... but assigning the same id keeps an instance of that row.
    b.author = a
    b.author_id = 7
    assert b.author is a
    # A loaded-style instance (id in both) follows the id.
    loaded = _QBook._from_row({"id": 1, "active?": None, 'ti"?tle': None, "author_id": 10})
    loaded.author_id = 11
    assert loaded.author == 11


def _pg_db():
    from cello import DatabaseConfig

    dsn = os.environ.get(
        "CELLO_TEST_DATABASE_URL",
        "postgresql://postgres:postgres@127.0.0.1:5432/cello_test",
    )
    app = App()
    try:
        app.enable_database(DatabaseConfig(url=dsn, pool_size=2))

        async def ping():
            await app.database.ping()

        _run(ping())
    except Exception:
        return None
    return app.database


def test_h37_question_mark_column_round_trip_on_postgres():
    db = _pg_db()
    if db is None:
        pytest.skip("PostgreSQL not reachable")

    async def main():
        orm.setup(db)
        await _QBook.drop_table()
        await _QAuthor.drop_table()
        await _QAuthor.create_table()
        await _QBook.create_table()
        try:
            a = await _QAuthor.objects.create(name="A")
            await _QBook.objects.create(active=True, title="x?y", author=a)
            await _QBook.objects.create(active=False, title="z", author=a)
            got = await _QBook.objects.filter(active=True, title__contains="?")
            related = await _QBook.objects.select_related("author").filter(active=True)
            pre = await _QAuthor.objects.prefetch_related("_qbook_set").all()
            return got, related, pre
        finally:
            await _QBook.drop_table()
            await _QAuthor.drop_table()

    got, related, pre = _run(main())
    assert [b.title for b in got] == ["x?y"]
    assert related[0].author.name == "A"
    assert len(pre) == 1


# ── M25: ORM field declarations / mass assignment ────────────────────────────


@pytest.mark.parametrize("bad", [0, -5, True, "10", None, 10_485_761])
def test_m25_charfield_rejects_bad_max_length(bad):
    with pytest.raises(ValueError):
        orm.CharField(max_length=bad)


class _BigAutoField(orm.AutoField):
    sql_type = "BIGSERIAL"


class _SerialPk(orm.Field):
    sql_type = "BIGSERIAL"


class _BigItem(orm.Model):
    id = _SerialPk(primary_key=True)
    name = orm.CharField(max_length=20)

    class Meta:
        table_name = "rf4b_bigitem"


def test_m25_bigserial_pk_is_not_mass_assignable():
    app = _app()

    @app.post("/items", body=_BigItem)
    def create(request, item: _BigItem):
        return {"id": item.id, "name": item.name}

    base = _serve(app)
    r = requests.post(base + "/items", json={"id": 999, "name": "n"}, timeout=3)
    assert r.status_code == 200, r.text
    assert r.json() == {"id": None, "name": "n"}


def test_m25_transaction_methods_accept_keyword_arguments():
    db = _pg_db()
    if db is None:
        pytest.skip("PostgreSQL not reachable")

    async def main():
        async with db.transaction() as tx:
            # The tracking wrapper used to accept *args only: sql= raised
            # TypeError although the native method takes it.
            return await tx.fetchval(sql="SELECT 41 + 1")

    assert _run(main()) == 42


# ── H38: migrations file gates ───────────────────────────────────────────────


def _mig_file(body: str):
    from cello.migrate import MigrationFile

    text = "-- cello migration 0001_x\n\nBEGIN;\n" + body + "\nCOMMIT;\n"
    try:
        return MigrationFile(number=1, name="0001_x", path="0001_x.sql", text=text)
    except TypeError:
        f = types.SimpleNamespace(path="0001_x.sql", text=text)
        return f


def test_h38_comment_between_marker_and_drop_keeps_gate():
    from cello.migrate import parse_body

    f = _mig_file(
        "-- cello:destructive drop_column t.c: drops the column\n"
        "-- reviewed by someone\n"
        'ALTER TABLE "t" DROP COLUMN "c";\n'
    )
    _, destructive = parse_body(f)
    assert destructive == ['ALTER TABLE "t" DROP COLUMN "c";']
    # A disabled (commented) statement is still not live.
    f = _mig_file(
        "-- cello:destructive drop_column t.c\n"
        '-- ALTER TABLE "t" DROP COLUMN "c";\n'
        "\n"
        "-- add_column t.d\n"
        'ALTER TABLE "t" ADD COLUMN "d" TEXT;\n'
    )
    assert parse_body(f)[1] == []


@pytest.mark.parametrize("stmt", [
    "SELECT 1; COMMIT;",
    "/* sneaky */ COMMIT;",
    "select 1; -- x\nrollback;",
    "SELECT 1;\n   begin;",
])
def test_h38_transaction_control_detected_at_statement_boundaries(stmt):
    from cello.migrate import MigrationError, parse_body

    with pytest.raises(MigrationError):
        parse_body(_mig_file(stmt))


def test_h38_transaction_words_inside_strings_and_bodies_are_fine():
    from cello.migrate import parse_body

    body, _ = parse_body(_mig_file(
        "SELECT 'x; COMMIT;';\n"
        "CREATE FUNCTION f() RETURNS void AS $$ BEGIN PERFORM 1; END $$ LANGUAGE plpgsql;\n"
    ))
    assert "CREATE FUNCTION" in body


def test_m25_migrate_app_keeps_database_tls_settings(tmp_path, monkeypatch):
    from cello import migrate

    cfg = types.SimpleNamespace(
        url="postgresql://u:p@db.example.com/app?sslmode=disable&application_name=x",
        sslmode="verify-full", sslrootcert="/etc/ca.pem", sslcert=None, sslkey=None,
    )
    dsn = migrate.dsn_with_tls(cfg.url, cfg)
    assert "sslmode=verify-full" in dsn and "sslmode=disable" not in dsn
    assert "sslrootcert=%2Fetc%2Fca.pem" in dsn and "application_name=x" in dsn
    kv = migrate.dsn_with_tls("host=db user=u", cfg)
    assert kv == "host=db user=u sslmode='verify-full' sslrootcert='/etc/ca.pem'"

    app = types.SimpleNamespace(_database_config=cfg, database=object())
    monkeypatch.setattr(migrate, "_resolve_app", lambda spec: app)
    monkeypatch.delenv("CELLO_DATABASE_URL", raising=False)
    monkeypatch.delenv("DATABASE_URL", raising=False)
    args = types.SimpleNamespace(dsn=None, app="main:app")
    assert migrate._resolve_dsn(args) == dsn


# ── H40 / M26: OpenAPI route recording ───────────────────────────────────────


def test_h40_blueprint_and_route_routes_are_documented():
    app = _app()
    bp = Blueprint("/api")
    inner = Blueprint("/v1")

    @bp.get("/things")
    def list_things(request):
        """List things."""
        return []

    @inner.post("/widgets")
    def make_widget(request):
        return {}

    bp.register(inner)
    app.register_blueprint(bp)

    @app.route("/multi", methods=["GET", "PUT"])
    def multi(request):
        return {}

    @app.get("/plain", summary="Explicit summary", description="Explicit description")
    def plain(request):
        return {}

    app.enable_openapi()
    base = _serve(app)
    spec = requests.get(base + "/openapi.json", timeout=3).json()
    paths = spec["paths"]
    assert paths["/api/things"]["get"]["summary"] == "List things."
    assert "post" in paths["/api/v1/widgets"]
    assert set(paths["/multi"]) >= {"get", "put"}
    # M26: explicit summary/description survive a docstring-less handler.
    assert paths["/plain"]["get"]["summary"] == "Explicit summary"
    assert paths["/plain"]["get"].get("description") == "Explicit description"


# ── M26: @cache headers on every return type ─────────────────────────────────


def test_m26_cache_decorator_keeps_headers_for_non_dict_returns():
    from cello import cache

    class M(orm.Model):
        id = orm.AutoField()
        n = orm.CharField(max_length=5)

        class Meta:
            table_name = "rf4b_cache_m"

    for value in ([1, 2], 5, None, True, M(id=1, n="a"), [M(id=2, n="b")]):
        @cache(ttl=30, tags=["t"])
        def h(request, value=value):
            return value

        r = h(None)
        assert isinstance(r, Response), type(value)
        assert r.headers.get("X-Cache-TTL") == "30"
        assert r.headers.get("X-Cache-Tags") == "t"

    # A sync handler returning an unawaited QuerySet passes through.
    @cache(ttl=5)
    def qs_handler(request):
        return M.objects.all()

    assert isinstance(qs_handler(None), orm.QuerySet)


def test_m26_validate_rate_limit_config_checks_capacity():
    from cello import RateLimitConfig, validate_rate_limit_config

    validate_rate_limit_config(RateLimitConfig.token_bucket(10, 1))
    with pytest.raises(ValueError, match="capacity"):
        validate_rate_limit_config(RateLimitConfig.token_bucket(0, 1))
    with pytest.raises(ValueError, match="refill_rate"):
        validate_rate_limit_config(RateLimitConfig.token_bucket(10, 0))
    with pytest.raises(ValueError, match="capacity"):
        validate_rate_limit_config(RateLimitConfig.sliding_window(0, 60))


def test_m26_middleware_configs_keep_explicit_values():
    from cello.middleware import AdaptiveRateLimitConfig, CsrfConfig

    cfg = AdaptiveRateLimitConfig(capacity=100, refill_rate=10, min_capacity=0)
    assert cfg.to_rate_limit_config().min_capacity == 0
    assert AdaptiveRateLimitConfig(capacity=100).to_rate_limit_config().min_capacity == 50
    assert CsrfConfig(safe_methods=[]).safe_methods == []
    assert CsrfConfig(safe_methods=["get"]).safe_methods == ["GET"]
    assert CsrfConfig().safe_methods == ["GET", "HEAD", "OPTIONS"]


def test_m26_csrf_safe_methods_are_not_silently_ignored():
    from cello.middleware import CsrfConfig

    app = _app()
    app.use(CsrfConfig())  # default set: works with any native build
    app2 = _app()
    app2.use(CsrfConfig(safe_methods=["GET"]))  # reaches the native middleware


# ── M26: process management helpers ──────────────────────────────────────────


def test_m26_cli_flags_override_and_unset_flags_do_not():
    from cello import _parse_run_cli

    a = _parse_run_cli(["--port", "9000", "--workers", "3", "--debug", "-x"])
    assert (a.port, a.workers, a.debug, a.host, a.env, a.reload) == (9000, 3, True, None, None, False)
    a = _parse_run_cli([])
    assert a.port is None and a.workers is None and not a.no_logs


def test_m26_reload_snapshot_sees_added_removed_and_modified(tmp_path):
    from cello import _reload_snapshot

    f = tmp_path / "a.py"
    f.write_text("x = 1\n")
    base = _reload_snapshot(str(tmp_path))
    (tmp_path / "b.py").write_text("y = 1\n")
    added = _reload_snapshot(str(tmp_path))
    assert added != base
    (tmp_path / "b.py").unlink()
    assert _reload_snapshot(str(tmp_path)) == base
    f.unlink()
    assert _reload_snapshot(str(tmp_path)) != base


def test_m26_watch_files_reports_exit_without_restart_loop():
    app = App()
    p = subprocess.Popen([sys.executable, "-c", "raise SystemExit(3)"])
    assert app._watch_files(p, interval=0.05) == "exited"
    assert p.returncode == 3


@pytest.mark.skipif(not hasattr(os, "fork"), reason="POSIX only")
def test_m26_supervisor_waits_only_for_its_workers_and_escalates():
    from cello import _supervise_workers

    unrelated = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(5)"])
    stubborn = subprocess.Popen([
        sys.executable, "-c",
        "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(30)",
    ])
    time.sleep(0.3)
    stubborn.send_signal(signal.SIGTERM)  # ignored
    started = time.monotonic()
    _supervise_workers([stubborn.pid], lambda: started, grace=0.3, poll=0.05)
    assert time.monotonic() - started < 5
    # The unrelated child was neither reaped nor killed.
    assert unrelated.poll() is None
    unrelated.kill()
    unrelated.wait()


# ── M26: guards ──────────────────────────────────────────────────────────────


def test_m26_guards_accept_sets_tuples_and_missing_context():
    from cello.guards import Authenticated, Permission, Role, UnauthorizedError

    req = types.SimpleNamespace(context={"user": {"roles": ("admin",), "permissions": {"read", "write"}}})
    assert Role(["admin"])(req) is True
    assert Role("admin")(req) is True  # a single string is one role
    assert Permission(("read", "write"))(req) is True
    assert Permission({"read"})(req) is True
    nobody = types.SimpleNamespace(context=None)
    for guard in (Role(["admin"]), Permission(["read"]), Authenticated()):
        with pytest.raises(UnauthorizedError):
            guard(nobody)
    with pytest.raises(UnauthorizedError):
        Authenticated()(object())


# ── M26: gRPC / messaging decorators keep the function kind ──────────────────


def test_m26_grpc_and_messaging_decorators_preserve_kind():
    import inspect

    from cello.grpc import grpc_method
    from cello.messaging import kafka_consumer, kafka_producer

    @grpc_method(stream=True)
    async def stream(self, request):
        yield 1

    @grpc_method
    async def unary(self, request):
        return 1

    assert inspect.isasyncgenfunction(stream) and stream._grpc_stream is True
    assert inspect.iscoroutinefunction(unary) and unary._grpc_method is True

    @kafka_producer(topic="t")
    async def gen():
        yield {"a": 1}
        yield {"a": 2}

    async def collect():
        return [x async for x in gen()]

    assert _run(collect()) == [{"a": 1}, {"a": 2}]
    assert gen._cello_last_publish == {"topic": "t", "value": {"a": 2}}

    @kafka_consumer(topic="t")
    def sync_consumer(msg):
        return msg * 2

    assert sync_consumer(2) == 4 and sync_consumer._cello_consumer is True


# ── H41: body validation ─────────────────────────────────────────────────────


def test_h41_non_object_body_rejected_for_plain_models():
    from dataclasses import dataclass

    @dataclass
    class Item:
        name: str = "x"

    app = _app()

    @app.post("/items", body=Item)
    def create(request, item: Item):
        return {"name": item.name}

    base = _serve(app)
    for payload in (["evil"], "evil", 5):
        r = requests.post(base + "/items", json=payload, timeout=3)
        assert r.status_code == 400, (payload, r.text)
        assert "Expected a JSON object" in r.text
    assert requests.post(base + "/items", json={"name": "ok"}, timeout=3).json() == {"name": "ok"}


def test_h41_unresolvable_forward_ref_does_not_disable_validation():
    pydantic = pytest.importorskip("pydantic")

    class User(pydantic.BaseModel):
        age: int

    app = _app()

    def handler(request, user: User, extra: "DoesNotExist" = None):  # noqa: F821
        return {"age": user.age}

    app.post("/users")(handler)
    base = _serve(app)
    r = requests.post(base + "/users", json={"age": "not-a-number"}, timeout=3)
    assert r.status_code == 422, r.text
    assert requests.post(base + "/users", json={"age": 3}, timeout=3).json() == {"age": 3}


# ── H42: GraphQL ─────────────────────────────────────────────────────────────


def test_h42_dataloader_batches_concurrent_loads_and_dedupes():
    from cello.graphql import DataLoader

    calls = []

    async def batch(keys):
        calls.append(list(keys))
        return [k * 10 for k in keys]

    async def main():
        dl = DataLoader(batch)
        out = await asyncio.gather(dl.load(1), dl.load(2), dl.load(1), dl.load_many([3, 2]))
        again = await dl.load(3)
        return out, again

    out, again = _run(main())
    assert out == [10, 20, 10, [30, 20]] and again == 30
    assert calls == [[1, 2, 3]]


def test_h42_dataloader_failed_batch_is_not_cached():
    from cello.graphql import DataLoader

    n = [0]

    async def batch(keys):
        n[0] += 1
        if n[0] == 1:
            raise RuntimeError("down")
        return [ValueError("missing") if k == 2 else k for k in keys]

    async def main():
        dl = DataLoader(batch)
        with pytest.raises(RuntimeError):
            await dl.load(1)
        assert await dl.load(1) == 1
        with pytest.raises(ValueError):
            await dl.load(2)

    _run(main())


def test_h42_class_resolvers_are_bound_and_errors_generic():
    from cello.graphql import GraphQLError, Schema

    class Queries:
        def hello(self, info, name: str = "world") -> str:
            return f"hi {name}"

        def boom(self, info) -> str:
            raise RuntimeError("password=hunter2")

        def denied(self, info) -> str:
            raise GraphQLError("not allowed")

    gql = Schema().query(Queries).build()
    res = _run(gql.execute('{ hello(name: "ada") boom denied }'))
    assert res["data"]["hello"] == "hi ada"
    messages = [e["message"] for e in res["errors"]]
    assert messages == ["Internal server error", "not allowed"]
    assert "hunter2" not in str(res)


def test_h42_introspection_is_spec_shaped_and_off_by_default():
    from cello.graphql import Mutation, Query, Schema

    @Query
    def user(info, id: int) -> dict:
        return {"id": id}

    @Mutation
    def rename(info, name: str) -> bool:
        return True

    off = Schema().query(user).build()
    assert _run(off.execute("{ __schema { queryType { name } } }"))["data"] is None

    gql = Schema().query(user).mutation(rename).build(introspection=True)
    res = _run(gql.execute(
        "{ __schema { queryType { name } mutationType { name } "
        "types { name kind fields { name args { name type { kind ofType { name } } } } } } }"
    ))
    schema = res["data"]["__schema"]
    assert schema["queryType"] == {"name": "Query"}
    assert schema["mutationType"] == {"name": "Mutation"}
    query_type = next(t for t in schema["types"] if t["name"] == "Query")
    assert query_type["kind"] == "OBJECT"
    assert query_type["fields"][0]["args"][0] == {
        "name": "id", "type": {"kind": "NON_NULL", "ofType": {"name": "Int"}},
    }
    res = _run(gql.execute('{ __type(name: "Mutation") { name fields { name } } }'))
    assert res["data"]["__type"] == {"name": "Mutation", "fields": [{"name": "rename"}]}


def test_l7_enable_graphql_keeps_stricter_engine_limits():
    from cello import GraphQLConfig
    from cello.graphql import GraphQL

    engine = GraphQL(max_depth=3, max_complexity=None, introspection=True)
    app = _app()
    app.enable_graphql(GraphQLConfig(max_depth=10, max_complexity=50), schema=engine)
    assert engine.max_depth == 3
    assert engine.max_complexity == 50
    assert engine.introspection is False  # the config did not enable it


# ── H43: sagas and event sourcing ────────────────────────────────────────────


def test_h43_concurrent_saga_executions_do_not_share_step_state():
    from cello.saga import Saga, SagaOrchestrator, SagaStep

    async def slow(ctx):
        await asyncio.sleep(ctx["delay"])
        return ctx["tag"]

    class S(Saga):
        steps = [SagaStep("only", slow)]

    orch = SagaOrchestrator()
    orch.register(S())

    async def main():
        return await asyncio.gather(
            orch.execute("S", {"delay": 0.05, "tag": "a"}),
            orch.execute("S", {"delay": 0.01, "tag": "b"}),
        )

    e1, e2 = _run(main())
    assert e1.step_instances[0].result == "a"
    assert e2.step_instances[0].result == "b"
    # The registered definition is untouched.
    assert S.steps[0].result is None


def test_h43_saga_step_timeout_is_enforced_and_compensates():
    from cello.saga import Saga, SagaError, SagaExecution, SagaStep, SagaStepTimeout

    undone = []

    async def ok(ctx):
        return 1

    async def hang(ctx):
        await asyncio.sleep(10)

    saga = Saga(name="T")
    saga.add_step(SagaStep("first", ok, compensate=lambda ctx: undone.append("first")))
    saga.add_step(SagaStep("hang", hang, timeout=0.05))
    ex = SagaExecution(saga)
    started = time.monotonic()
    with pytest.raises(SagaError) as info:
        _run(ex.run({}))
    assert time.monotonic() - started < 2
    assert isinstance(ex.step_instances[1].error, SagaStepTimeout)
    assert undone == ["first"]
    assert info.value is not None


def test_h43_snapshot_plus_incremental_replay():
    from cello.eventsourcing import Aggregate, Event, EventStore, Snapshot, event_handler

    class Counter(Aggregate):
        @event_handler("Inc")
        def on_inc(self, event):
            self.state["n"] = self.state.get("n", 0) + 1

    async def main():
        store = await EventStore.connect()
        c = Counter(aggregate_id="c1")
        for _ in range(3):
            c.apply(Event("Inc", {}))
        await store.append("c1", c.uncommitted_events)
        c.clear_uncommitted()
        await store.save_snapshot(Snapshot("c1", c.version, c.state))
        c.state["n"] = 999  # must not leak into the stored snapshot
        c.apply(Event("Inc", {}))
        c.apply(Event("Inc", {}))
        await store.append("c1", c.uncommitted_events)

        snap = await store.get_snapshot("c1")
        fresh = Counter(aggregate_id="c1")
        fresh.load_from_snapshot(snap)
        fresh.load_from_events(await store.get_events("c1", since_version=snap.version))
        full = Counter(aggregate_id="c1")
        full.load_from_events(await store.get_events("c1"))
        full.load_from_events(await store.get_events("c1"))  # full replay resets
        return snap, fresh, full

    snap, fresh, full = _run(main())
    assert snap.state == {"n": 3} and snap.version == 3
    assert fresh.state == {"n": 5} and fresh.version == 5
    assert full.state == {"n": 5} and full.version == 5


def test_h43_postgres_event_store_is_refused_not_faked():
    from cello.eventsourcing import EventSourcingConfig, EventStore

    with pytest.raises(NotImplementedError):
        _run(EventStore.connect(EventSourcingConfig.postgresql("postgresql://x/y")))


# ── C6: static files wrapper ─────────────────────────────────────────────────


def test_c6_enable_static_files_wrapper_exists_and_checks_type():
    app = App()
    assert callable(app.enable_static_files)
    with pytest.raises(TypeError):
        app.enable_static_files("/static")
