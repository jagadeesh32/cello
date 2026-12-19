"""Regression tests for the fourth review round of the Agent SDK (1.5.0).

IDs (H3, H4, ...) refer to the review findings; see
docs/releases/v1.5.0-review-fixes.md. Servers here use ports 26000-26999.
"""

from __future__ import annotations

import asyncio
import dataclasses
import enum
import http.server
import json
import logging
import threading
import time
import types
from typing import Optional

import pytest

requests = pytest.importorskip("requests")

from cello import App, Response
from cello.agent import Agent, Budget, MCPClient, MCPError, Provider, ToolContext, tool, trim_history
from cello.agent import _agent as agent_mod
from cello.agent._mcp import _origin_allowed
from cello.agent._tools import schema_for
from cello.agent.testing import FakeProvider, reply, tool_call

_PORT = [26000]


def _next_port():
    _PORT[0] += 1
    return _PORT[0]


def _serve(app, ready_path="/__ping__"):
    @app.get(ready_path)
    def ping(request):
        return {"ok": True}

    port = _next_port()
    threading.Thread(target=lambda: app.run(host="127.0.0.1", port=port), daemon=True).start()
    base = f"http://127.0.0.1:{port}"
    deadline = time.time() + 10
    while time.time() < deadline:
        try:
            requests.get(base + ready_path, timeout=0.5)
            return base
        except Exception:
            time.sleep(0.1)
    raise RuntimeError("server never came up")


def _results(fake, i=1):
    return [b["content"] for b in fake.requests[i]["messages"][-1]["content"]]


# ── H3: unexpected tool exceptions are not sent verbatim ─────────────────────


async def test_h3_tool_exception_hidden_from_model_and_logged(caplog):
    @tool
    def leaky() -> str:
        """Fails with a secret."""
        raise RuntimeError("password=hunter2 at /srv/db")

    fake = FakeProvider([tool_call("leaky"), "ok"])
    with caplog.at_level(logging.WARNING, logger="cello.agent"):
        r = await Agent(provider=fake, tools=[leaky]).run("go")
    assert _results(fake) == ["Tool failed (RuntimeError)."]
    assert "hunter2" not in json.dumps(r.to_dict())
    assert any("hunter2" in rec.getMessage() for rec in caplog.records)

    fake = FakeProvider([tool_call("leaky"), "ok"])
    await Agent(provider=fake, tools=[leaky], expose_tool_errors=True).run("go")
    assert "RuntimeError: password=hunter2" in _results(fake)[0]


# ── H4 / M12: MCP server ─────────────────────────────────────────────────────


class _Req:
    def __init__(self, **headers):
        self.h = {k.lower(): v for k, v in headers.items()}

    def get_header(self, name, default=None):
        return self.h.get(name.lower(), default)


def test_h4_dns_rebinding_needs_an_allowed_host():
    # Same-origin with an attacker's hostname (what DNS rebinding produces).
    assert not _origin_allowed(_Req(Origin="http://evil.example:8000", Host="evil.example:8000"), None)
    assert _origin_allowed(_Req(Origin="http://localhost:8000", Host="localhost:8000"), None)
    assert _origin_allowed(_Req(Origin="http://[::1]:9", Host="[::1]:9"), None)
    assert _origin_allowed(_Req(Origin="http://mcp.example.com", Host="mcp.example.com"), None, ["mcp.example.com"])
    assert _origin_allowed(_Req(Origin="https://app.example", Host="evil.example"), ["https://app.example"])
    # Non-browser clients send no Origin.
    assert _origin_allowed(_Req(Host="evil.example"), None)


@pytest.fixture(scope="module")
def mcp_base():
    app = App()

    @tool
    def add(a: int, b: int) -> int:
        """Add."""
        return a + b

    @tool
    def broken() -> str:
        """Fails."""
        raise KeyError("internal-secret")

    app.enable_mcp("/mcp", tools=[add, broken])
    return _serve(app)


def _rpc(base, method, params, headers=None):
    body = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    return requests.post(base + "/mcp", json=body, headers=headers or {}, timeout=5)


def test_h3_h4_mcp_server(mcp_base):
    r = _rpc(mcp_base, "tools/call", {"name": "broken", "arguments": {}}).json()["result"]
    assert r == {"content": [{"type": "text", "text": "Tool failed."}], "isError": True}
    port = mcp_base.rsplit(":", 1)[1]
    ok = _rpc(mcp_base, "ping", {}, {"Origin": f"http://127.0.0.1:{port}"})
    assert ok.status_code == 200
    # Origin matching Host is not enough when the host is not ours.
    bad = _rpc(mcp_base, "ping", {}, {"Origin": f"http://evil.example:{port}", "Host": f"evil.example:{port}"})
    assert bad.status_code == 403


def test_m12_mcp_server_params(mcp_base):
    r = _rpc(mcp_base, "tools/call", ["add"])
    assert r.status_code == 200 and r.json()["error"]["code"] == -32602
    r = _rpc(mcp_base, "tools/call", {"name": ["add"]}).json()
    assert r["error"]["code"] == -32602
    # Falsy non-object arguments are invalid, not "no arguments".
    r = _rpc(mcp_base, "tools/call", {"name": "add", "arguments": []}).json()["result"]
    assert r["isError"] and "must be a JSON object" in r["content"][0]["text"]


# ── H5 / M12: MCP client against a scripted server ───────────────────────────


class _Scripted(http.server.BaseHTTPRequestHandler):
    """Answers each JSON-RPC method from ``self.server.script``."""

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        srv = self.server
        srv.seen.append((body.get("method"), self.headers.get("Mcp-Session-Id")))
        method = body.get("method")
        if method == "initialize":
            srv.sessions += 1
            self._send(200, {"jsonrpc": "2.0", "id": body["id"], "result": {"protocolVersion": "2025-06-18"}},
                       session=f"s{srv.sessions}")
            return
        if method.startswith("notifications/"):
            self._send(srv.notify_status, None)
            return
        handler = srv.script[method]
        status, payload, ctype = handler(body, self.headers)
        self._send(status, payload, ctype=ctype)

    def _send(self, status, payload, ctype="application/json", session=None):
        raw = b"" if payload is None else (payload if isinstance(payload, bytes) else json.dumps(payload).encode())
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(raw)))
        if session:
            self.send_header("Mcp-Session-Id", session)
        self.end_headers()
        self.wfile.write(raw)


@pytest.fixture
def scripted():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", _next_port()), _Scripted)
    srv.script, srv.seen, srv.sessions, srv.notify_status = {}, [], 0, 202
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    yield srv
    srv.shutdown()


def _url(srv):
    return f"http://127.0.0.1:{srv.server_address[1]}/mcp"


def _ok(result):
    return lambda body, h: (200, {"jsonrpc": "2.0", "id": body["id"], "result": result}, "application/json")


async def test_h5_client_rejects_malformed_results(scripted):
    scripted.script["tools/call"] = _ok(None)
    with pytest.raises(MCPError):
        await MCPClient(_url(scripted)).call_tool("x", {})
    scripted.script["tools/call"] = lambda b, h: (200, [1, 2], "application/json")
    with pytest.raises(MCPError):
        await MCPClient(_url(scripted)).call_tool("x", {})
    scripted.script["tools/call"] = _ok({"content": ["oops", {"type": "text", "text": "hi"}], "isError": False})
    assert await MCPClient(_url(scripted)).call_tool("x", {}) == '"oops"\nhi'
    scripted.script["tools/call"] = lambda b, h: (200, {"jsonrpc": "2.0", "id": b["id"], "error": None}, "application/json")
    with pytest.raises(MCPError):
        await MCPClient(_url(scripted)).call_tool("x", {})


async def test_m12_client_sse_case_dotted_names_and_session_reset(scripted):
    def sse(body, h):
        data = json.dumps({"jsonrpc": "2.0", "id": body["id"], "result": {"tools": [
            {"name": "files.read", "inputSchema": {"type": "object"}},
            {"name": "files/read", "inputSchema": {"type": "object"}},
        ]}})
        return 200, f"event: message\ndata: {data}\n\n".encode(), "Text/Event-Stream; charset=utf-8"

    scripted.script["tools/list"] = sse
    calls = []

    def call(body, h):
        # The first call finds its session expired (404); the client must
        # start a new session and retry.
        calls.append(h.get("Mcp-Session-Id"))
        if len(calls) == 1:
            return 404, {"error": "unknown session"}, "application/json"
        return 200, {"jsonrpc": "2.0", "id": body["id"], "result": {"content": [{"type": "text", "text": body["params"]["name"]}]}}, "application/json"

    scripted.script["tools/call"] = call
    client = MCPClient(_url(scripted))
    tools = await client.tools()
    assert [t.name for t in tools] == ["files_read", "files_read_2"]
    assert await tools[1].invoke({}, ToolContext()) == "files/read"
    assert calls == ["s1", "s2"]


async def test_m12_client_notification_errors_raise(scripted):
    scripted.notify_status = 500
    with pytest.raises(MCPError):
        await MCPClient(_url(scripted)).initialize()


async def test_m12_remote_tool_error_text_reaches_the_model(scripted):
    scripted.script["tools/list"] = _ok({"tools": [{"name": "rt", "inputSchema": {"type": "object"}}]})
    scripted.script["tools/call"] = _ok({"content": [{"type": "text", "text": "no such file"}], "isError": True})
    fake = FakeProvider([tool_call("rt"), "ok"])
    await Agent(provider=fake, mcp_servers=[MCPClient(_url(scripted))]).run("go")
    assert _results(fake) == ["Tool failed: no such file"]


async def test_m12_mcp_tools_retry_after_a_partial_failure():
    @tool
    def a() -> str:
        """A."""
        return "a"

    @tool
    def b() -> str:
        """B."""
        return "b"

    class Server:
        def __init__(self, t, fail_first):
            self.t, self.fail = t, fail_first

        async def tools(self):
            if self.fail:
                self.fail = False
                raise MCPError("temporarily down")
            return [self.t]

    agent = Agent(provider=FakeProvider(["one", "two"]), mcp_servers=[Server(a, False), Server(b, True)])
    with pytest.raises(MCPError):
        await agent.run("x")
    await agent.run("y")
    assert sorted(agent.tools) == ["a", "b"]


# ── H7: closing the writer ends a blocked send ───────────────────────────────


async def test_h7_close_releases_a_blocked_send():
    response, writer = Response.stream_channel("text/plain", buffer=1)
    assert await writer.send("a")
    blocked = asyncio.ensure_future(writer.send("b"))  # channel full: waits
    await asyncio.sleep(0.05)
    assert not blocked.done()
    writer.close()
    assert await asyncio.wait_for(blocked, 2) is False
    assert writer.closed


# ── H9: arguments arrive as the declared types ───────────────────────────────


class Color(enum.Enum):
    RED = "red"
    BLUE = "blue"


@dataclasses.dataclass
class Point:
    x: int
    y: int


async def test_h9_arguments_are_hydrated():
    seen = {}

    @tool
    def draw(p: Point, color: Color, tags: set[str], pair: tuple[int, str], n: int, pts: list[Point],
             maybe: Optional[Point] = None) -> str:
        """Draw."""
        seen.update(p=p, color=color, tags=tags, pair=pair, n=n, pts=pts, maybe=maybe)
        return "ok"

    args = {"p": {"x": 1, "y": 2}, "color": "red", "tags": ["a", "a"], "pair": [1, "z"], "n": 3.0,
            "pts": [{"x": 0, "y": 0}], "maybe": {"x": 5, "y": 6}}
    fake = FakeProvider([tool_call("draw", args), "done"])
    await Agent(provider=fake, tools=[draw]).run("go")
    assert _results(fake) == ["ok"]
    assert seen["p"] == Point(1, 2) and seen["color"] is Color.RED and seen["tags"] == {"a"}
    assert seen["pair"] == (1, "z") and type(seen["n"]) is int and seen["pts"] == [Point(0, 0)]
    assert seen["maybe"] == Point(5, 6)


async def test_h9_pydantic_argument_and_validator_error():
    pydantic = pytest.importorskip("pydantic")

    class Item(pydantic.BaseModel):
        name: str

        @pydantic.field_validator("name")
        @classmethod
        def not_bad(cls, v):
            if v == "bad":
                raise ValueError("name may not be bad")
            return v

    got = []

    @tool
    def add_item(item: Item) -> str:
        """Add."""
        got.append(item)
        return "ok"

    fake = FakeProvider([tool_call("add_item", {"item": {"name": "x"}}), tool_call("add_item", {"item": {"name": "bad"}}), "done"])
    await Agent(provider=fake, tools=[add_item]).run("go")
    assert isinstance(got[0], Item)
    assert _results(fake, 2)[0].startswith("Invalid arguments:") and "may not be bad" in _results(fake, 2)[0]


def test_h9_integer_range_and_numeric_enum():
    from cello._cello import ToolSchema

    s = ToolSchema({"type": "object", "properties": {"n": {"type": "integer"}, "e": {"enum": [1, 2]}}})
    assert s.validate({"n": 3.0, "e": 1.0}) == []
    assert s.validate({"n": 1e25})


# ── H10: confirmation calls are checked before pausing ───────────────────────


async def test_h10_invalid_or_denied_confirmation_call_does_not_pause():
    from cello.guards import Role

    @tool(requires_confirmation=True)
    def refund(order_id: int) -> str:
        """Refund."""
        return "refunded"

    @tool(requires_confirmation=True, guards=[Role(["admin"])])
    def wipe() -> str:
        """Wipe."""
        return "wiped"

    fake = FakeProvider([reply(tool_call("refund", {"order_id": "x"}), tool_call("wipe")), "ok"])
    r = await Agent(provider=fake, tools=[refund, wipe]).run("go")
    assert r.status == "completed" and r.pending == []
    res = _results(fake)
    assert "Invalid arguments" in res[0] and res[1].startswith("Not allowed")

    # input_error (unparseable arguments) is refused without asking either.
    bad = tool_call("refund", None)
    bad["content"][0]["input_error"] = "arguments were not valid JSON"
    fake = FakeProvider([bad, "ok"])
    r = await Agent(provider=fake, tools=[refund]).run("go")
    assert r.status == "completed" and _results(fake) == ["arguments were not valid JSON"]


# ── M12: provider kind, OTel spans, stream cleanup, budgets, schemas ─────────


def test_m12_openai_compatible_kind_requires_model():
    p = Provider("openai-compatible", api_key="k", base_url="http://127.0.0.1:9/v1")
    assert p.kind == "openai"
    with pytest.raises(ValueError, match="model is required"):
        Agent(provider=p)


async def test_m12_otel_spans_are_ended_and_not_made_current_across_yields(monkeypatch):
    log_ = []

    class Span:
        def __init__(self, name):
            self.name, self.ended = name, False

        def set_attribute(self, k, v):
            if k == "gen_ai.usage.input_tokens":
                raise ValueError("exporter rejected it")

        def record_exception(self, e):
            pass

        def end(self):
            self.ended = True

    class Tracer:
        def start_span(self, name, context=None):
            s = Span(name)
            log_.append(("span", s))
            return s

        def start_as_current_span(self, name, context=None):
            tracer = self

            class CM:
                def __enter__(self):
                    self.s = Span(name)
                    log_.append(("current", self.s))
                    return self.s

                def __exit__(self, *exc):
                    self.s.ended = True
                    return False

            return CM()

    monkeypatch.setattr(agent_mod, "_tracer", Tracer())
    monkeypatch.setattr(agent_mod, "_otel_trace", types.SimpleNamespace(set_span_in_context=lambda s: {"parent": s}), raising=False)

    @tool
    def t() -> str:
        """T."""
        return "x"

    r = await Agent(provider=FakeProvider([tool_call("t"), "done"]), tools=[t]).run("go")
    assert r.status == "completed"
    kinds = {(k, s.name) for k, s in log_}
    assert ("span", "cello.agent.run") in kinds and ("span", "cello.agent.model_call") in kinds
    assert ("current", "cello.agent.tool_call") in kinds
    assert all(s.ended for _, s in log_)


async def test_m12_provider_stream_closed_when_consumer_stops_early():
    closed = []

    class Slow:
        kind = "fake"

        async def complete(self, request):
            raise NotImplementedError

        async def stream(self, request):
            try:
                for i in range(100):
                    yield {"type": "text_delta", "text": str(i)}
                    await asyncio.sleep(0)
            finally:
                closed.append(True)

    events = Agent(provider=Slow()).events("hi")
    async for ev in events:
        if ev["type"] == "text":
            break
    await events.aclose()
    assert closed == [True]


async def test_m12_max_seconds_holds_during_a_model_call():
    class Hangs:
        kind = "fake"

        async def complete(self, request):
            raise NotImplementedError

        async def stream(self, request):
            yield {"type": "text_delta", "text": "thinking"}
            await asyncio.sleep(30)
            yield {"type": "message_end", "message": {}}

    started = time.monotonic()
    r = await Agent(provider=Hangs(), budget=Budget(max_seconds=0.2)).run("go")
    assert r.status == "budget_exceeded" and time.monotonic() - started < 5


async def test_m12_max_seconds_caps_tool_timeout():
    @tool
    async def slow() -> str:
        """Slow."""
        await asyncio.sleep(30)

    started = time.monotonic()
    r = await Agent(provider=FakeProvider([tool_call("slow"), "never"]), tools=[slow],
                    budget=Budget(max_seconds=0.3)).run("go")
    assert r.status == "budget_exceeded" and time.monotonic() - started < 5


async def test_m12_tool_call_budget_pairs_every_event():
    @tool
    def t() -> str:
        """T."""
        return "x"

    fake = FakeProvider([reply(tool_call("t"), tool_call("t"))])
    events = [e async for e in Agent(provider=fake, tools=[t], budget=Budget(max_tool_calls=1)).events("go")]
    calls = [e["id"] for e in events if e["type"] == "tool_call"]
    results = [e["id"] for e in events if e["type"] == "tool_result"]
    assert calls and calls == results


async def test_m12_runs_on_one_thread_are_serialized():
    gate = asyncio.Event()

    @tool
    async def wait() -> str:
        """Wait."""
        await gate.wait()
        return "done"

    def answer(request):
        return f"answer to {request['messages'][-1]['content'] if isinstance(request['messages'][-1]['content'], str) else 'tool'}"

    fake = FakeProvider([tool_call("wait"), answer, answer])
    agent = Agent(provider=fake, tools=[wait])
    first = asyncio.ensure_future(agent.run("one", thread_id="t1"))
    await asyncio.sleep(0.05)
    second = asyncio.ensure_future(agent.run("two", thread_id="t1"))
    await asyncio.sleep(0.05)
    assert len(fake.requests) == 1  # the second run waits for the first
    gate.set()
    await first
    await second
    state = await agent.memory.load("t1")
    users = [m["content"] for m in state["messages"] if m["role"] == "user" and isinstance(m["content"], str)]
    assert users == ["one", "two"]


class _Local:  # resolvable at module level, so postponed annotations work
    pass


def test_m12_schema_for_postponed_annotations_kwargs_and_positional_only():
    @dataclasses.dataclass
    class Inner:
        v: int

    @dataclasses.dataclass
    class Outer:
        inner: Inner  # a local name: get_type_hints() fails on it
        n: int

    def f(o: Outer, ctx: ToolContext, q: str = "x") -> str:
        """F."""

    # Without the defining scope the local class is unknown (no crash), and
    # the ToolContext parameter is still recognised.
    schema, ctx_param = schema_for(f)
    assert ctx_param == "ctx" and "ctx" not in schema["properties"]
    # @tool captures the decorating function's locals.
    t = tool(f)
    assert t.context_param == "ctx" and "ctx" not in t.input_schema["properties"]
    defs = t.input_schema["$defs"]
    assert defs["Outer"]["properties"]["n"] == {"type": "integer"}
    assert defs["Outer"]["properties"]["inner"] == {"$ref": "#/$defs/Inner"}

    def g(a: int, **rest) -> str:
        """G."""

    assert "additionalProperties" not in schema_for(g)[0]


async def test_m12_positional_only_parameters():
    @tool
    def sub(a: int, b: int, /, scale: int = 1) -> int:
        """Subtract."""
        return (a - b) * scale

    fake = FakeProvider([tool_call("sub", {"a": 5, "b": 2, "scale": 2}), "ok"])
    await Agent(provider=fake, tools=[sub]).run("go")
    assert _results(fake) == ["6"]


# ── L9 ───────────────────────────────────────────────────────────────────────


def test_l9_trim_history_linear_and_unchanged():
    msgs = []
    for i in range(3000):
        msgs.append({"role": "user", "content": f"q{i}"})
        msgs.append({"role": "assistant", "content": [{"type": "text", "text": "a" * 40}]})
    started = time.monotonic()
    out = trim_history(msgs, max_tokens=500)
    assert time.monotonic() - started < 1.0
    assert out[0]["role"] == "user" and len(out) < len(msgs)
    assert trim_history(msgs, max_messages=4) == msgs[-4:]


def test_l9_tool_call_keeps_falsy_inputs():
    assert tool_call("t", [])["content"][0]["input"] == []
    assert tool_call("t")["content"][0]["input"] == {}
