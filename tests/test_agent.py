"""Agent SDK (``cello.agent``, 1.5.0 preview).

* Loop, tools, memory, budgets, confirmation, guards and structured output are
  driven with ``FakeProvider`` (no network).
* The native provider clients are driven end to end against a local Cello
  server that speaks the Anthropic and OpenAI streaming wire formats, so the
  HTTP, stream parsing and retry code run for real without an API key.
* ``Response.stream_channel``, ``Agent.stream`` (SSE) and MCP are tested over
  live HTTP.

Run with ``pytest --asyncio-mode=auto``.
"""

import asyncio
import dataclasses
import json
import threading
import time
from typing import Annotated, List, Literal, Optional

import pytest

requests = pytest.importorskip("requests")

from cello import App, Response
from cello._cello import ToolSchema
from cello.agent import (
    Agent,
    Budget,
    InMemoryStore,
    MCPClient,
    Provider,
    ProviderError,
    Tool,
    ToolContext,
    ToolDenied,
    tool,
    trim_history,
)
from cello.agent.testing import FakeProvider, reply, tool_call

_PORT = [18600]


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


# ── tools and schemas ───────────────────────────────────────────────────────


@dataclasses.dataclass
class Address:
    street: str
    zip: str
    unit: Optional[str] = None


@tool
async def get_order(order_id: int, ctx: ToolContext, verbose: bool = False) -> dict:
    """Look up an order.

    Args:
        order_id: The order id.
        verbose: Include line items.
    """
    return {"id": order_id, "status": "shipped", "has_thread": ctx.thread_id is not None}


def test_schema_from_type_hints():
    def f(
        name: str,
        count: Annotated[int, "How many"],
        mode: Literal["fast", "slow"],
        tags: List[str],
        address: Address,
        note: Optional[str] = None,
    ):
        """Do things."""

    t = tool(f)
    s = t.input_schema
    assert t.description == "Do things."
    assert s["required"] == ["name", "count", "mode", "tags", "address"]
    assert s["properties"]["count"] == {"type": "integer", "description": "How many"}
    assert s["properties"]["mode"] == {"enum": ["fast", "slow"]}
    assert s["properties"]["tags"] == {"type": "array", "items": {"type": "string"}}
    assert s["properties"]["note"]["type"] == ["string", "null"]
    assert s["properties"]["address"] == {"$ref": "#/$defs/Address"}
    assert s["$defs"]["Address"]["required"] == ["street", "zip"]
    assert s["additionalProperties"] is False


def test_tool_context_is_not_in_schema_and_docstring_args_are():
    s = get_order.input_schema
    assert set(s["properties"]) == {"order_id", "verbose"}
    assert s["properties"]["order_id"]["description"] == "The order id."
    assert s["properties"]["verbose"]["default"] is False


def test_native_tool_schema_validation():
    errors = get_order.validate({"order_id": "x", "extra": 1})
    assert any("$.order_id: expected integer" in e for e in errors)
    assert any("unexpected field 'extra'" in e for e in errors)
    assert get_order.validate({"order_id": 3}) == []
    assert get_order.validate([1]) == ["$: arguments must be a JSON object"]
    with pytest.raises(TypeError):
        ToolSchema([1, 2])


def test_tool_name_is_checked():
    with pytest.raises(ValueError):
        tool(lambda: 1, name="bad name!")


# ── the loop ────────────────────────────────────────────────────────────────


async def test_run_calls_tool_and_returns_answer():
    fake = FakeProvider([tool_call("get_order", {"order_id": 42}), "Order 42 shipped."])
    agent = Agent(provider=fake, tools=[get_order], system="be brief")
    r = await agent.run("Where is 42?")
    assert r.status == "completed" and r.text == "Order 42 shipped." and r.turns == 2
    assert r.usage == {"input_tokens": 20, "output_tokens": 10}
    sent = fake.requests[1]["messages"][-1]["content"][0]
    assert sent["type"] == "tool_result" and json.loads(sent["content"])["has_thread"] is True
    assert fake.requests[0]["system"] == "be brief"
    assert fake.requests[0]["tools"][0]["name"] == "get_order"


async def test_events_stream_text_and_tool_events():
    fake = FakeProvider([tool_call("get_order", {"order_id": 1}), "All good here."], chunk_size=3)
    agent = Agent(provider=fake, tools=[get_order])
    kinds, text = [], ""
    async for ev in agent.events("hi"):
        kinds.append(ev["type"])
        if ev["type"] == "text":
            text += ev["text"]
    assert text == "All good here."
    assert kinds.index("tool_call") < kinds.index("tool_result") < kinds.index("done")


async def test_invalid_arguments_go_back_to_the_model():
    fake = FakeProvider([tool_call("get_order", {"order_id": "x"}), tool_call("get_order", {"order_id": 5}), "done"])
    r = await Agent(provider=fake, tools=[get_order]).run("go")
    first = fake.requests[1]["messages"][-1]["content"][0]
    assert first["is_error"] and "expected integer" in first["content"]
    assert [c["is_error"] for c in r.tool_calls] == [True, False]


async def test_unknown_tool_failing_tool_and_timeout():
    @tool
    def boom() -> str:
        """Fails."""
        raise ValueError("kaput")

    @tool(timeout=0.05)
    async def slow() -> str:
        """Slow."""
        await asyncio.sleep(1)

    fake = FakeProvider([reply(tool_call("nope"), tool_call("boom"), tool_call("slow")), "ok"])
    r = await Agent(provider=fake, tools=[boom, slow]).run("go")
    results = [b["content"] for b in fake.requests[1]["messages"][-1]["content"]]
    assert "Unknown tool 'nope'" in results[0]
    # 1.5.0 review fix (H3): unexpected exceptions show only their class.
    assert results[1] == "Tool failed (ValueError)." and "kaput" not in results[1]
    assert "timed out" in results[2]
    assert r.status == "completed"


async def test_tool_denied_and_sync_tool_runs_off_loop():
    loop_thread = threading.get_ident()

    @tool
    def where() -> int:
        """Thread id."""
        return threading.get_ident()

    @tool
    def refuse() -> str:
        """Refuses."""
        raise ToolDenied("not today")

    fake = FakeProvider([reply(tool_call("where"), tool_call("refuse")), "ok"])
    await Agent(provider=fake, tools=[where, refuse]).run("go")
    res = fake.requests[1]["messages"][-1]["content"]
    assert int(res[0]["content"]) != loop_thread
    assert res[1]["content"] == "Refused: not today"


async def test_parallel_tool_calls_run_concurrently():
    @tool
    async def wait(n: int) -> int:
        """Wait."""
        await asyncio.sleep(0.2)
        return n

    fake = FakeProvider([reply(*(tool_call("wait", {"n": i}) for i in range(5))), "done"])
    start = time.monotonic()
    await Agent(provider=fake, tools=[wait]).run("go")
    assert time.monotonic() - start < 0.8


async def test_max_turns_and_token_budget():
    loop = [tool_call("get_order", {"order_id": 1})] * 5
    r = await Agent(provider=FakeProvider(loop), tools=[get_order], max_turns=2).run("go")
    assert r.status == "max_turns" and r.turns == 2
    r = await Agent(provider=FakeProvider(loop), tools=[get_order], budget=Budget(max_tokens=30)).run("go")
    assert r.status == "budget_exceeded" and r.turns == 2


async def test_tool_call_budget():
    fake = FakeProvider([reply(tool_call("get_order", {"order_id": 1}), tool_call("get_order", {"order_id": 2}))])
    r = await Agent(provider=fake, tools=[get_order], budget=Budget(max_tool_calls=1)).run("go")
    assert r.status == "budget_exceeded" and r.tool_calls == []


async def test_memory_keeps_the_thread():
    fake = FakeProvider(["Hi Ana.", "Your name is Ana."])
    agent = Agent(provider=fake)
    r1 = await agent.run("I am Ana")
    r2 = await agent.run("Who am I?", thread_id=r1.thread_id)
    msgs = fake.requests[1]["messages"]
    assert [m["role"] for m in msgs] == ["user", "assistant", "user"]
    assert msgs[0]["content"] == "I am Ana"
    assert r2.thread_id == r1.thread_id
    await agent.reset(r1.thread_id)
    assert await agent.memory.load(r1.thread_id) is None


async def test_in_memory_store_evicts_oldest():
    store = InMemoryStore(max_threads=2)
    for t in "abc":
        await store.save(t, {"messages": [t]})
    assert len(store) == 2 and await store.load("a") is None


def test_trim_history_keeps_tool_pairs():
    msgs = [
        {"role": "user", "content": "one " * 200},
        {"role": "assistant", "content": [{"type": "tool_call", "id": "1", "name": "t", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_call_id": "1", "content": "x"}]},
        {"role": "assistant", "content": [{"type": "text", "text": "ok"}]},
        {"role": "user", "content": "two"},
    ]
    assert trim_history(msgs, max_tokens=50) == msgs[4:]
    assert trim_history(msgs, max_messages=10) == msgs
    # Never starts at a tool_result.
    for n in range(1, 6):
        out = trim_history(msgs, max_messages=n)
        assert out[0]["role"] == "user" and isinstance(out[0]["content"], str)


async def test_confirmation_pauses_then_approve_runs():
    calls = []

    @tool(requires_confirmation=True)
    async def refund(order_id: int) -> str:
        """Refund."""
        calls.append(order_id)
        return "refunded"

    fake = FakeProvider([reply(tool_call("get_order", {"order_id": 9}), tool_call("refund", {"order_id": 9}, id="r1")), "Refund done."])
    agent = Agent(provider=fake, tools=[get_order, refund])
    r = await agent.run("refund 9")
    assert r.status == "needs_confirmation" and r.pending[0]["id"] == "r1" and calls == []
    with pytest.raises(ValueError):
        await agent.run(thread_id=r.thread_id)
    r2 = await agent.run(thread_id=r.thread_id, approve=["r1"])
    assert calls == [9] and r2.text == "Refund done."
    results = fake.requests[1]["messages"][-1]["content"]
    assert [b["tool_call_id"] for b in results][-1] == "r1" and len(results) == 2


async def test_confirmation_deny():
    @tool(requires_confirmation=True)
    async def delete_all() -> str:
        """Delete."""
        raise AssertionError("must not run")

    fake = FakeProvider([tool_call("delete_all", id="d1"), "Okay, not deleting."])
    agent = Agent(provider=fake, tools=[delete_all])
    r = await agent.run("delete everything")
    r2 = await agent.run(thread_id=r.thread_id, deny=["d1"])
    assert "declined" in fake.requests[1]["messages"][-1]["content"][0]["content"]
    assert r2.status == "completed"


async def test_guards_need_a_request_and_are_checked():
    def admin_only(request):
        return getattr(request, "context", {}).get("role") == "admin"

    @tool(guards=[admin_only])
    async def secret() -> str:
        """Secret."""
        return "s3cret"

    class Req:
        def __init__(self, role):
            self.context = {"role": role}

    fake = FakeProvider([tool_call("secret"), "x", tool_call("secret"), "y", tool_call("secret"), "z"])
    agent = Agent(provider=fake, tools=[secret])
    await agent.run("go")
    assert "requires an authenticated request" in fake.requests[1]["messages"][-1]["content"][0]["content"]
    await agent.run("go", request=Req("user"))
    assert "Not allowed" in fake.requests[3]["messages"][-1]["content"][0]["content"]
    await agent.run("go", request=Req("admin"))
    assert fake.requests[5]["messages"][-1]["content"][0]["content"] == "s3cret"


async def test_structured_output():
    @dataclasses.dataclass
    class Verdict:
        approved: bool
        reason: str

    fake = FakeProvider([
        "I think yes.",  # no final_answer: nudged once
        tool_call("final_answer", {"approved": "yes"}),  # invalid: retried
        tool_call("final_answer", {"approved": True, "reason": "fine"}),
    ])
    agent = Agent(provider=fake, output=Verdict)
    r = await agent.run("approve?")
    assert r.output == Verdict(True, "fine") and r.status == "completed"
    assert "final_answer" in fake.requests[0]["system"]
    assert fake.requests[1]["messages"][-1]["content"].startswith("Give your answer")
    assert "Invalid final answer" in fake.requests[2]["messages"][-1]["content"][0]["content"]
    assert r.to_dict()["output"] == {"approved": True, "reason": "fine"}


def test_provider_config_errors(monkeypatch):
    monkeypatch.delenv("ANTHROPIC_API_KEY", raising=False)
    with pytest.raises(ValueError):
        Provider("anthropic")
    with pytest.raises(ValueError):
        Provider("nope", api_key="k")
    p = Provider("anthropic", api_key="sk-secret-value")
    assert "sk-secret" not in repr(p) and "sk-secret" not in repr(p._native)
    with pytest.raises(ValueError):
        Agent(provider=p)  # model required for real providers


async def test_provider_unreachable_is_a_provider_error():
    p = Provider("openai", api_key="k", base_url="http://127.0.0.1:9", max_retries=0, timeout=5)
    with pytest.raises(ProviderError) as e:
        await p.complete({"model": "m", "messages": [{"role": "user", "content": "hi"}]})
    assert e.value.status is None and "could not connect" in str(e.value)


# ── native providers against local fake APIs ────────────────────────────────


def _sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events)


def _anthropic_stream(text, tool=None):
    ev = [{"type": "message_start", "message": {"id": "msg_x", "model": "claude-test", "usage": {"input_tokens": 11, "output_tokens": 1}}},
          {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}]
    for i in range(0, len(text), 4):
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text[i:i + 4]}})
    ev.append({"type": "content_block_stop", "index": 0})
    if tool:
        ev.append({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "tu_1", "name": tool[0], "input": {}}})
        raw = json.dumps(tool[1])
        ev.append({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": raw[:5]}})
        ev.append({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": raw[5:]}})
    ev.append({"type": "message_delta", "delta": {"stop_reason": "tool_use" if tool else "end_turn"}, "usage": {"output_tokens": 7}})
    ev.append({"type": "message_stop"})
    return _sse(ev)


@pytest.fixture(scope="module")
def fake_apis():
    """A Cello app impersonating the Anthropic and OpenAI streaming APIs."""
    app = App()
    seen = {"anthropic": [], "openai": [], "flaky": 0}

    @app.post("/v1/messages")
    def messages(request):
        if request.get_header("x-api-key", None) != "test-key":
            return Response(json.dumps({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
                            status=401, content_type="application/json")
        body = request.json()
        seen["anthropic"].append(body)
        last = body["messages"][-1]["content"]
        if isinstance(last, list) and last and last[0].get("type") == "tool_result":
            return Response(_anthropic_stream("Order 42 has shipped."), content_type="text/event-stream")
        return Response(_anthropic_stream("Let me look.", tool=("get_order", {"order_id": 42})), content_type="text/event-stream")

    @app.post("/flaky/v1/messages")
    def flaky(request):
        seen["flaky"] += 1
        if seen["flaky"] == 1:
            return Response('{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}',
                            status=529, headers={"retry-after": "0"}, content_type="application/json")
        return Response(_anthropic_stream("recovered"), content_type="text/event-stream")

    @app.post("/oa/chat/completions")
    def chat(request):
        body = request.json()
        seen["openai"].append(body)
        assert request.get_header("authorization", None) == "Bearer oa-key"
        has_result = any(m["role"] == "tool" for m in body["messages"])
        chunks = []
        if has_result:
            chunks.append({"id": "c", "model": "gpt-test", "choices": [{"index": 0, "delta": {"content": "Shipped!"}}]})
            chunks.append({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
        else:
            chunks.append({"id": "c", "model": "gpt-test", "choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "id": "call_9", "type": "function", "function": {"name": "get_order", "arguments": "{\"order_id\""}}]}}]})
            chunks.append({"id": "c", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": ": 42}"}}]}}]})
            chunks.append({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
        chunks.append({"id": "c", "choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 6}})
        out = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
        return Response(out, content_type="text/event-stream")

    base = _serve(app)
    return base, seen


async def test_native_anthropic_agent_end_to_end(fake_apis):
    base, seen = fake_apis
    agent = Agent(provider=Provider("anthropic", api_key="test-key", base_url=base), model="claude-test",
                  system="sys", tools=[get_order])
    text = []
    async for ev in agent.events("Where is order 42?"):
        if ev["type"] == "text":
            text.append(ev["text"])
        if ev["type"] == "done":
            r = ev["result"]
    assert r.text == "Order 42 has shipped." and r.status == "completed"
    assert r.tool_calls[0]["input"] == {"order_id": 42}
    assert r.usage == {"input_tokens": 22, "output_tokens": 14}
    assert len(text) > 3  # streamed in pieces
    second = seen["anthropic"][-1]
    assert second["system"] == "sys" and second["stream"] is True
    assert second["messages"][1]["content"][1]["type"] == "tool_use"
    assert second["messages"][2]["content"][0] == {"type": "tool_result", "tool_use_id": "tu_1", "content": json.dumps(
        {"id": 42, "status": "shipped", "has_thread": True}), "is_error": False}


async def test_native_anthropic_auth_error(fake_apis):
    base, _ = fake_apis
    with pytest.raises(ProviderError) as e:
        await Provider("anthropic", api_key="wrong", base_url=base).complete({"model": "m", "messages": [{"role": "user", "content": "x"}]})
    assert e.value.status == 401 and "authentication_error: invalid x-api-key" in str(e.value)
    assert "wrong" not in str(e.value)


async def test_native_retry_on_overloaded(fake_apis):
    base, seen = fake_apis
    p = Provider("anthropic", api_key="k", base_url=base + "/flaky", max_retries=2)
    msg = await p.complete({"model": "m", "messages": [{"role": "user", "content": "x"}]})
    assert msg["content"][0]["text"] == "recovered" and seen["flaky"] == 2


async def test_native_openai_compatible_agent(fake_apis):
    base, seen = fake_apis
    agent = Agent(provider=Provider("openai", api_key="oa-key", base_url=base + "/oa"), model="gpt-test", tools=[get_order])
    r = await agent.run("Where is 42?")
    assert r.text == "Shipped!" and r.tool_calls[0]["input"] == {"order_id": 42}
    msgs = seen["openai"][-1]["messages"]
    assert msgs[1]["tool_calls"][0]["id"] == "call_9" and msgs[2]["role"] == "tool"
    assert seen["openai"][-1]["tools"][0]["function"]["name"] == "get_order"


# ── live HTTP: streaming responses, Agent.stream, MCP ────────────────────────


def _read_sse(resp):
    events = []
    for block in resp.text.split("\n\n"):
        lines = dict(l.split(": ", 1) for l in block.splitlines() if ": " in l)
        if "event" in lines:
            events.append((lines["event"], json.loads(lines["data"])))
    return events


@pytest.fixture(scope="module")
def stream_app():
    app = App()
    app.enable_compression()

    @app.get("/ticks")
    async def ticks(request):
        response, writer = Response.stream_channel()

        async def produce():
            try:
                for i in range(3):
                    await writer.send(f"data: {i} {time.time()}\n\n")
                    await asyncio.sleep(0.3)
            finally:
                writer.close()

        asyncio.get_running_loop().create_task(produce())
        return response

    fake = FakeProvider()
    agent = Agent(provider=fake, tools=[get_order])

    @app.post("/chat")
    async def chat(request):
        return agent.stream(request.json()["message"], request=request)

    @app.post("/chat-broken")
    async def chat_broken(request):
        return Agent(provider=FakeProvider([RuntimeError("upstream secret detail")])).stream("hi")

    base = _serve(app)
    return base, fake


def test_stream_channel_sends_chunks_as_they_are_written(stream_app):
    base, _ = stream_app
    arrivals = []
    with requests.get(base + "/ticks", stream=True, timeout=10, headers={"Accept-Encoding": "gzip"}) as r:
        assert r.headers["Content-Type"] == "text/event-stream"
        assert r.headers.get("Content-Encoding") is None  # never compressed
        for line in r.iter_lines():
            if line.startswith(b"data:"):
                arrivals.append(time.time())
    assert len(arrivals) == 3
    assert arrivals[-1] - arrivals[0] > 0.4  # arrived over time, not in one buffer


def test_agent_stream_endpoint(stream_app):
    base, fake = stream_app
    fake.add(tool_call("get_order", {"order_id": 42}), "Order 42 shipped yesterday.")
    r = requests.post(base + "/chat", json={"message": "where is 42"}, timeout=10)
    assert r.status_code == 200 and r.headers["X-Agent-Thread"]
    events = _read_sse(r)
    kinds = [k for k, _ in events]
    assert kinds[0] == "tool_call" and "tool_result" in kinds and kinds[-1] == "done"
    text = "".join(d["text"] for k, d in events if k == "text")
    assert text == "Order 42 shipped yesterday."
    done = events[-1][1]
    assert done["status"] == "completed" and done["thread_id"] == r.headers["X-Agent-Thread"]


def test_agent_stream_hides_error_details(stream_app):
    base, _ = stream_app
    r = requests.post(base + "/chat-broken", timeout=10)
    events = _read_sse(r)
    assert events[-1][0] == "error" and "secret" not in r.text


@pytest.fixture(scope="module")
def mcp_app():
    app = App()

    @tool
    def add(a: int, b: int) -> int:
        """Add two numbers."""
        return a + b

    @tool(requires_confirmation=True)
    def wipe() -> str:
        """Dangerous."""
        return "wiped"

    app.enable_mcp("/mcp", tools=[add, wipe], name="test-mcp", instructions="math")
    return _serve(app)


def _rpc(base, method, params=None, id_=1, headers=None):
    body = {"jsonrpc": "2.0", "method": method, "params": params or {}}
    if id_ is not None:
        body["id"] = id_
    return requests.post(base + "/mcp", json=body, headers=headers or {}, timeout=5)


def test_mcp_server_protocol(mcp_app):
    base = mcp_app
    init = _rpc(base, "initialize", {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t"}}).json()
    assert init["result"]["protocolVersion"] == "2025-03-26"
    assert init["result"]["serverInfo"]["name"] == "test-mcp" and init["result"]["instructions"] == "math"
    assert _rpc(base, "notifications/initialized", id_=None).status_code == 202
    tools = _rpc(base, "tools/list").json()["result"]["tools"]
    assert {t["name"] for t in tools} == {"add", "wipe"} and tools[0]["inputSchema"]["type"] == "object"
    res = _rpc(base, "tools/call", {"name": "add", "arguments": {"a": 2, "b": 3}}).json()["result"]
    assert res == {"content": [{"type": "text", "text": "5"}], "isError": False}
    bad = _rpc(base, "tools/call", {"name": "add", "arguments": {"a": "two"}}).json()["result"]
    assert bad["isError"] and "expected integer" in bad["content"][0]["text"]
    assert _rpc(base, "tools/call", {"name": "wipe"}).json()["result"]["isError"]
    assert _rpc(base, "nope").json()["error"]["code"] == -32601
    assert _rpc(base, "tools/call", {"name": "missing"}).json()["error"]["code"] == -32602
    assert requests.get(base + "/mcp", timeout=5).status_code == 405
    assert _rpc(base, "ping", headers={"Origin": "https://evil.example"}).status_code == 403


async def test_mcp_client_and_agent_with_remote_tools(mcp_app):
    client = MCPClient(mcp_app + "/mcp", include=["add"], prefix="calc_")
    tools = await client.tools()
    assert [t.name for t in tools] == ["calc_add"]
    assert await client.call_tool("add", {"a": 1, "b": 1}) == "2"
    fake = FakeProvider([tool_call("calc_add", {"a": 20, "b": 22}), "It is 42."])
    agent = Agent(provider=fake, mcp_servers=[client])
    r = await agent.run("20+22?")
    assert r.text == "It is 42."
    assert fake.requests[1]["messages"][-1]["content"][0]["content"] == "42"


async def test_structured_output_with_pydantic():
    pydantic = pytest.importorskip("pydantic")

    class Item(pydantic.BaseModel):
        sku: str
        qty: int

    class Order(pydantic.BaseModel):
        items: List[Item]
        rush: bool = False

    fake = FakeProvider([
        tool_call("final_answer", {"items": [{"sku": "A1", "qty": "two"}]}),
        tool_call("final_answer", {"items": [{"sku": "A1", "qty": 2}], "rush": True}),
    ])
    agent = Agent(provider=fake, output=Order)
    schema = agent._output_tool.input_schema
    assert schema["$defs"]["Item"]["required"] == ["sku", "qty"]
    r = await agent.run("order two A1, rush")
    assert r.output == Order(items=[Item(sku="A1", qty=2)], rush=True)
    assert "expected integer" in fake.requests[1]["messages"][-1]["content"][0]["content"]
