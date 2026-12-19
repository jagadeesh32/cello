"""Regression tests for the third (v1.5.0) review pass.

Each test names the finding it pins (C = critical, H = high in the review).
Rust-only fixes (arena scope, GraphQL nesting guard, Retry-After NaN, SSE bare
CR, byte ranges, template escaping, Prometheus labels, numeric DDL tokens) are
covered by `cargo test --lib`.
"""

import threading
import time

import pytest

requests = pytest.importorskip("requests")

from cello import App, Response

_PORT = [23400]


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


# ── C5: CORS preflight for a route registered only for GET/POST ─────────────


def test_c5_cors_preflight_reaches_cors_middleware():
    app = _app()
    app.enable_cors(["https://app.example.com"])

    @app.post("/items")
    def create(request):
        return {"created": True}

    base = _serve(app)
    r = requests.options(
        base + "/items",
        headers={"Origin": "https://app.example.com", "Access-Control-Request-Method": "POST"},
        timeout=3,
    )
    assert r.status_code in (200, 204), r.status_code
    assert r.headers.get("Access-Control-Allow-Origin") == "https://app.example.com"
    # A genuinely unknown path still 404s.
    r = requests.options(
        base + "/nope",
        headers={"Origin": "https://app.example.com", "Access-Control-Request-Method": "POST"},
        timeout=3,
    )
    assert r.status_code == 404


def test_c5_preflight_without_cors_middleware_still_404s():
    app = _app()

    @app.post("/items")
    def create(request):
        return {"created": True}

    base = _serve(app)
    r = requests.options(
        base + "/items",
        headers={"Origin": "https://x.example", "Access-Control-Request-Method": "POST"},
        timeout=3,
    )
    assert r.status_code == 404


# ── C8 / C9: guards ─────────────────────────────────────────────────────────


def test_c9_route_guard_rejection_is_401_or_403_not_500():
    from cello.guards import ForbiddenError, UnauthorizedError

    def deny(request):
        raise ForbiddenError("nope")

    def need_login(request):
        raise UnauthorizedError()

    app = _app()

    @app.get("/sync", guards=[deny])
    def sync_h(request):
        return {"ran": True}

    @app.get("/async", guards=[need_login])
    async def async_h(request):
        return {"ran": True}

    @app.get("/false", guards=[lambda r: False])
    def false_h(request):
        return {"ran": True}

    base = _serve(app)
    r = requests.get(base + "/sync", timeout=3)
    assert r.status_code == 403 and r.json() == {"error": "nope"}
    assert requests.get(base + "/async", timeout=3).status_code == 401
    assert requests.get(base + "/false", timeout=3).status_code == 403


def test_c8_async_guard_is_awaited_on_async_handlers_and_refused_on_sync():
    ran = []

    async def async_deny(request):
        return False

    async def async_allow(request):
        return True

    app = _app()

    @app.get("/a-deny", guards=[async_deny])
    async def a1(request):
        ran.append("a-deny")
        return {"ran": True}

    @app.get("/a-allow", guards=[async_allow])
    async def a2(request):
        return {"ran": True}

    @app.get("/s-deny", guards=[async_deny])
    def s1(request):
        ran.append("s-deny")
        return {"ran": True}

    base = _serve(app)
    assert requests.get(base + "/a-deny", timeout=3).status_code == 403
    assert requests.get(base + "/a-allow", timeout=3).status_code == 200
    # Sync handler + async guard: fails closed (it used to allow everything).
    assert requests.get(base + "/s-deny", timeout=3).status_code >= 400
    assert ran == []


def test_c8_falsy_guard_results_deny():
    from cello.guards import ForbiddenError, verify_guards

    for value in (False, 0, [], {}, "denied"):
        with pytest.raises(ForbiddenError):
            verify_guards([lambda r, v=value: v], object())
    verify_guards([lambda r: None, lambda r: True, lambda r: 1], object())


def test_c8_app_guard_falsy_and_async_fail_closed():
    app = _app()
    app.add_guard(lambda request: 0 if request.path == "/zero" else None)

    async def async_guard(request):
        return True

    @app.get("/zero")
    def zero(request):
        return {"ran": True}

    base = _serve(app)
    assert requests.get(base + "/zero", timeout=3).status_code == 403
    assert requests.get(base + "/__ping__", timeout=3).status_code == 200

    app2 = _app()
    app2.add_guard(async_guard)
    base2 = _serve(app2)
    assert requests.get(base2 + "/__ping__", timeout=3).status_code == 500


# ── H18: an invalid response header must not become "200 OK" ────────────────


def test_h18_invalid_header_answers_500():
    app = _app()

    @app.get("/bad")
    def bad(request):
        r = Response.text("hi")
        r.set_header("X-Bad", "a\x01b")
        return r

    base = _serve(app)
    assert requests.get(base + "/bad", timeout=3).status_code == 500


# ── H24: X-API-Key requests are not shared through the cache ─────────────────


def test_h24_cache_does_not_share_api_key_responses():
    app = _app()
    app.enable_caching(ttl=60)

    @app.get("/me")
    def me(request):
        return {"key": request.get_header("X-API-Key")}

    base = _serve(app)
    assert requests.get(base + "/me", headers={"X-API-Key": "alice"}, timeout=3).json() == {"key": "alice"}
    assert requests.get(base + "/me", headers={"X-API-Key": "bob"}, timeout=3).json() == {"key": "bob"}


# ── H39: app.use(SecurityHeadersConfig(...)) keeps the config ────────────────


def test_h39_use_security_headers_config_is_applied():
    from cello import SecurityHeadersConfig

    app = _app()
    app.use(SecurityHeadersConfig(x_frame_options="SAMEORIGIN"))
    base = _serve(app)
    r = requests.get(base + "/__ping__", timeout=3)
    assert r.headers.get("X-Frame-Options") == "SAMEORIGIN"


# ── H41: a Pydantic custom-validator error is a 400, not a 500 ───────────────


def test_h41_pydantic_validator_error_is_400():
    pydantic = pytest.importorskip("pydantic")

    class Item(pydantic.BaseModel):
        n: int

        @pydantic.field_validator("n")
        @classmethod
        def positive(cls, v):
            if v < 0:
                raise ValueError("must be positive")
            return v

    app = _app()

    @app.post("/items", body=Item)
    def create(request, item: Item):
        return {"n": item.n}

    base = _serve(app)
    r = requests.post(base + "/items", json={"n": -1}, timeout=3)
    assert r.status_code == 400, (r.status_code, r.text)
    assert "must be positive" in r.text


# ── H40: blueprint handlers see the app (request.database / request.redis) ──


def test_h40_blueprint_handlers_are_attached_to_the_app():
    from cello import Blueprint

    seen = []
    bp = Blueprint("/api")
    inner = Blueprint("/v1")

    @inner.get("/x")
    def x(request):
        seen.append(True)
        return {"ok": True}

    bp.register(inner)
    app = _app()
    app.register_blueprint(bp)
    assert bp._owner is app and inner._owner is app
    base = _serve(app)
    assert requests.get(base + "/api/v1/x", timeout=3).json() == {"ok": True}
    assert seen == [True]


# ── H43: the module-level config classes work with app.enable_* ─────────────


def test_h43_python_config_classes_are_accepted():
    from cello.cqrs import CqrsConfig
    from cello.saga import SagaConfig

    app = App()
    app.enable_cqrs(CqrsConfig())
    app.enable_saga(SagaConfig())


def test_h43_command_fields_cannot_shadow_attributes():
    from cello.cqrs import Command

    assert Command(name="x").name == "x"
    for bad in ({"validate": 1}, {"id": "forged"}, {"_x": 1}):
        with pytest.raises(ValueError):
            Command(**bad)


# ── C2: GraphQL projection never exposes private attrs or calls methods ─────


def test_c2_graphql_projection_is_attribute_safe():
    from cello.graphql import _project

    calls = []

    class User:
        def __init__(self):
            self.name = "a"
            self._secret = "s"

        def delete(self):
            calls.append("delete")
            return "deleted"

    sel = lambda *names: [{"name": n, "alias": n, "selection": []} for n in names]  # noqa: E731
    out = _project(User(), sel("name", "_secret", "__class__", "__dict__", "delete", "__typename"))
    assert out == {
        "name": "a", "_secret": None, "__class__": None, "__dict__": None,
        "delete": None, "__typename": "User",
    }
    assert calls == []


# ── C7: legacy TemplateEngine ───────────────────────────────────────────────


def test_c7_template_engine_traversal_and_escaping(tmp_path):
    from cello import TemplateEngine

    (tmp_path / "ok.html").write_text("<p>{{ v }}</p>")
    engine = TemplateEngine(str(tmp_path))
    assert engine.render("ok", {"v": "<b>"}) == "<p>&lt;b&gt;</p>"
    for bad in ("../../etc/passwd", "/etc/passwd"):
        with pytest.raises(ValueError):
            engine.render(bad, {})
    assert engine.render_string("{{ flag }}", {"flag": True}) == "true"


# ── C11 / C12 / H10: agent SDK ──────────────────────────────────────────────


def test_c12_mcp_client_empty_include_allows_nothing():
    from cello.agent import MCPClient

    assert MCPClient("http://127.0.0.1:1/mcp", include=[]).include == set()
    assert MCPClient("http://127.0.0.1:1/mcp").include is None


async def test_c11_approved_tool_not_rerun_after_provider_failure():
    from cello.agent import Agent, tool
    from cello.agent.testing import FakeProvider, tool_call

    calls = []

    @tool(requires_confirmation=True)
    async def refund(order_id: int) -> str:
        """Refund."""
        calls.append(order_id)
        return "refunded"

    fake = FakeProvider([tool_call("refund", {"order_id": 7}, id="r1"), RuntimeError("provider down"), "Refunded."])
    agent = Agent(provider=fake, tools=[refund])
    r = await agent.run("refund 7")
    assert r.status == "needs_confirmation"
    with pytest.raises(RuntimeError):
        await agent.run(thread_id=r.thread_id, approve=["r1"])
    assert calls == [7]
    # Retrying continues from the saved tool result; the refund does not run again.
    r3 = await agent.run(thread_id=r.thread_id)
    assert r3.text == "Refunded." and calls == [7]


async def test_h10_approve_and_deny_overlap_is_rejected():
    from cello.agent import Agent, tool
    from cello.agent.testing import FakeProvider, tool_call

    @tool(requires_confirmation=True)
    async def wipe() -> str:
        """Wipe."""
        raise AssertionError("must not run")

    agent = Agent(provider=FakeProvider([tool_call("wipe", id="w1")]), tools=[wipe])
    r = await agent.run("wipe")
    with pytest.raises(ValueError):
        await agent.run(thread_id=r.thread_id, approve=["w1"], deny=["w1"])


def test_h10_redecorating_a_tool_with_options_is_an_error():
    from cello.agent import tool

    @tool
    def ping() -> str:
        """Ping."""
        return "pong"

    assert tool(ping) is ping
    with pytest.raises(TypeError):
        tool(requires_confirmation=True)(ping)


# ── C6: app.enable_static_files end to end (with the H23 safety checks) ─────


def test_c6_static_files_served_safely(tmp_path):
    import gzip
    import os

    from cello import StaticFilesConfig

    root = tmp_path / "public"
    (root / "css").mkdir(parents=True)
    (root / "css" / "site.css").write_text("body{}")
    (root / "index.html").write_text("<h1>home</h1>")
    (root / "app.js").write_text("console.log(1)" * 50)
    (root / "app.js.gz").write_bytes(gzip.compress(b"console.log(1)" * 50))
    (root / ".env").write_text("SECRET=1")
    os.symlink(root / ".env", root / "env-link.txt")
    (tmp_path / "outside.txt").write_text("outside")

    app = _app()
    app.enable_static_files(StaticFilesConfig(str(root), prefix="/static", cache_control="1h"))

    @app.get("/static/route")
    def route(request):
        return {"route": True}

    base = _serve(app)
    r = requests.get(base + "/static/css/site.css", timeout=3)
    assert r.status_code == 200 and r.text == "body{}"
    assert "text/css" in r.headers["Content-Type"] and "3600" in r.headers.get("Cache-Control", "")
    assert requests.get(base + "/static/", timeout=3).text == "<h1>home</h1>"
    assert requests.get(base + "/static/route", timeout=3).json() == {"route": True}
    etag = r.headers["ETag"]
    assert requests.get(base + "/static/css/site.css", headers={"If-None-Match": etag}, timeout=3).status_code == 304
    gz = requests.get(base + "/static/app.js", headers={"Accept-Encoding": "gzip"}, timeout=3)
    assert gz.headers.get("Content-Encoding") == "gzip" and gz.text == "console.log(1)" * 50
    for bad in ("/static/.env", "/static/env-link.txt", "/static/../outside.txt",
                "/static/%2e%2e/outside.txt", "/static/css%00.css", "/static/missing.css"):
        assert requests.get(base + bad, timeout=3).status_code in (400, 403, 404), bad
    assert requests.post(base + "/static/css/site.css", timeout=3).status_code in (404, 405)


def test_csrf_safe_methods_reach_the_native_middleware():
    app = _app()
    app.enable_csrf(safe_methods=["GET", "HEAD", "OPTIONS", "PUT"])

    @app.put("/doc")
    def put(request):
        return {"ok": True}

    @app.post("/doc")
    def post(request):
        return {"ok": True}

    base = _serve(app)
    assert requests.put(base + "/doc", timeout=3).status_code == 200
    assert requests.post(base + "/doc", timeout=3).status_code == 403


def test_session_writes_during_agent_stream_persist():
    from cello import SessionConfig
    from cello.agent import Agent, ToolContext, tool
    from cello.agent.testing import FakeProvider, tool_call

    @tool
    async def remember(ctx: ToolContext, color: str) -> str:
        """Remember a color."""
        ctx.session["color"] = color
        return "ok"

    app = _app()
    app.enable_session(SessionConfig(cookie_secure=False))
    fake = FakeProvider()

    @app.get("/login")
    def login(request):
        request.session["user"] = "u1"
        return {"ok": True}

    @app.get("/chat")
    async def chat(request):
        fake.add(tool_call("remember", {"color": "teal"}), "Noted.")
        return Agent(provider=fake, tools=[remember]).stream("remember teal", request=request)

    @app.get("/color")
    def color(request):
        return {"color": request.session.get("color")}

    base = _serve(app)
    s = requests.Session()
    s.get(base + "/login", timeout=3)
    body = s.get(base + "/chat", timeout=10).text
    assert "Noted." in body
    assert s.get(base + "/color", timeout=3).json() == {"color": "teal"}
