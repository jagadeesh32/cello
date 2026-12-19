---
title: Agents
description: Build LLM agents with tools, streaming, memory and MCP in Cello (preview in 1.5.0)
tags:
  - Agents
  - AI
  - MCP
---

# Agents

!!! warning "Preview in 1.5.0"
    `cello.agent` is new in 1.5.0 and may change in 1.6.0 based on use.

`cello.agent` runs LLM agents inside your Cello app. An agent is a model with
instructions and **tools**: ordinary Python functions it may call. Cello runs
the loop: it calls the model, runs the tools the model asks for, sends the
results back, and repeats until the model answers.

The provider HTTP calls, stream parsing, retries and tool-argument validation
run natively in Rust, without the GIL. You write the tools and the handler.

```python
from cello import App
from cello.agent import Agent, tool

app = App()

@tool
async def get_order(order_id: int) -> dict:
    """Look up an order by id.

    Args:
        order_id: The order number the customer gave.
    """
    return await Order.objects.get(id=order_id)

support = Agent(
    provider="anthropic",                 # or "openai" (and compatible servers)
    model="claude-sonnet-5-5",
    system="You are Acme's support assistant. Be brief.",
    tools=[get_order],
)

@app.post("/chat")
async def chat(request):
    return support.stream(request.json()["message"], request=request)
```

The API key is read from `ANTHROPIC_API_KEY` (or `OPENAI_API_KEY`). Keep it in
the environment, never in code.

---

## Providers

| Provider | How | Key |
|---|---|---|
| Anthropic | `provider="anthropic"` or `anthropic()` | `ANTHROPIC_API_KEY` |
| OpenAI | `provider="openai"` or `openai()` | `OPENAI_API_KEY` |
| OpenAI-compatible (vLLM, Ollama, LM Studio, ...) | `openai(base_url="http://localhost:11434/v1", api_key="")` | often none |

```python
from cello.agent import Agent, anthropic, openai

local = Agent(provider=openai(base_url="http://localhost:8001/v1", api_key=""), model="llama-3.3-70b")
claude = Agent(provider=anthropic(timeout=120, max_retries=3), model="claude-sonnet-5-5")
```

Transient failures (`429`, `5xx`, `529` overloaded, connection errors) are
retried with backoff before any output has been received, honouring
`retry-after`. Failures raise `ProviderError` with `status` and `retryable`;
the message never contains the API key.

Provider-specific request fields go in `extra=` and are passed through
unchanged (for example Anthropic's `thinking` or `metadata`).

---

## Tools

`@tool` builds the JSON Schema the model sees from the type hints and the
docstring. Parameters with defaults are optional.

```python
from typing import Annotated, Literal, Optional
from cello.agent import tool, ToolContext

@tool
async def search_orders(
    customer_email: str,
    status: Literal["open", "shipped", "refunded"] = "open",
    limit: Annotated[int, "At most this many results"] = 10,
    ctx: ToolContext = None,
) -> list:
    """Find a customer's orders."""
    user = ctx.request.context.get("user") if ctx.request else None
    ...
```

Supported types: `str`, `int`, `float`, `bool`, `list[T]`, `dict[str, T]`,
`Optional[T]`, `Literal[...]`, `Enum`, dataclasses, `TypedDict` and Pydantic
models.

* **Validation.** The model's arguments are validated natively against the
  schema before the function runs. Invalid arguments, unknown tools, exceptions
  and timeouts go back to the model as tool errors, so it can correct itself.
* **Sync tools** run on a worker thread, so they never block the event loop.
* **Parallel calls.** When the model asks for several tools at once, they run
  concurrently.
* **`ToolContext`.** Declare a parameter annotated `ToolContext` to get the
  `request`, `session`, `thread_id` and `state` (the `context=` dict passed to
  `run`). It is never shown to the model.
* **`ToolDenied`.** Raise it to refuse a call with a message for the model.
* **Limits.** `tool_timeout=` (default 60 s, or `@tool(timeout=...)`) and
  `max_tool_result_chars=` (default 20,000).

### Guards

Tools take the same guards as routes. They are checked against the request
that started the run; with no request the call is refused.

```python
from cello import RoleGuard

@tool(guards=[RoleGuard(["support"])])
async def issue_credit(order_id: int, amount: float) -> str:
    ...

result = await support.run(message, request=request)
```

### Confirmation before acting

A tool marked `requires_confirmation=True` never runs on the model's say-so.
The run pauses with `status == "needs_confirmation"` and the calls in
`result.pending`; resume it with the user's decision:

```python
@tool(requires_confirmation=True)
async def refund_order(order_id: int, reason: str) -> str:
    ...

r = await support.run("Refund order 7", thread_id=tid)
if r.status == "needs_confirmation":
    # show r.pending to the user, then:
    r = await support.run(thread_id=tid, approve=[r.pending[0]["id"]])   # or deny=[...]
```

---

## Running

| Method | Returns |
|---|---|
| `await agent.run(prompt, ...)` | `AgentResult`: `text`, `status`, `output`, `usage`, `tool_calls`, `pending`, `thread_id`, `turns` |
| `agent.events(prompt, ...)` | async iterator of events (`text`, `tool_call`, `tool_result`, `confirmation_required`, `turn_end`, `done`) |
| `agent.stream(prompt, request=...)` | a live `text/event-stream` response (call from an `async def` handler) |

`agent.stream()` sends each token as it arrives. Its events are `text`,
`tool_call`, `tool_result`, `confirmation_required`, `done` (the result as
JSON) and `error`. Error details are logged, never sent to the client. The
thread id is in the `X-Agent-Thread` header.

```javascript
const res = await fetch("/chat", {method: "POST", body: JSON.stringify({message})});
// read res.body as an event stream; append each `text` event's data.text
```

### Structured output

Pass `output=` a Pydantic model, dataclass or TypedDict. The run ends when the
model returns a value that matches it; invalid values go back to the model.

```python
from pydantic import BaseModel

class Triage(BaseModel):
    category: Literal["billing", "shipping", "other"]
    urgent: bool

triage = Agent(provider="anthropic", model="claude-haiku-5-5", output=Triage)
r = await triage.run(ticket_text)
r.output.category  # "billing"
```

### Budgets

```python
from cello.agent import Budget

agent = Agent(..., budget=Budget(max_turns=8, max_tokens=50_000, max_seconds=60, max_tool_calls=20))
```

When a limit is reached the run stops with `status` `max_turns` or
`budget_exceeded` (or raises `BudgetExceeded` with `run(..., raise_on_budget=True)`).

---

## Memory

Each conversation is a **thread**. Pass `thread_id=`, or pass `request=` with
sessions enabled and the thread id is kept in the user's session.

| Store | Use |
|---|---|
| `InMemoryStore()` (default) | One process; lost on restart. Not shared between workers. |
| `RedisStore(app.redis, ttl=...)` | Shared by all workers, survives restarts. |
| `PostgresStore(app.database)` | Durable; the table is created on first use. |

```python
from cello.agent import Agent, RedisStore

agent = Agent(..., memory=RedisStore(app.redis, ttl=7 * 24 * 3600))
```

`max_history_tokens=` limits how much history is sent per call (oldest turns
first, never splitting a tool call from its result); `max_history_messages=`
(default 200) limits what is stored. `await agent.reset(thread_id)` forgets a
thread.

!!! note "Multiple workers"
    With `workers > 1`, use `RedisStore` or `PostgresStore`: an in-memory
    thread lives in one worker only.

---

## MCP

### Serve your tools

```python
app.enable_mcp("/mcp", tools=[get_order, search_orders], guards=[Authenticated()])
```

Any [Model Context Protocol](https://modelcontextprotocol.io) client can list
and call these tools over streamable HTTP (`POST /mcp`, JSON-RPC). Requests go
through the app's middleware, the endpoint's `guards`, and each tool's own
guards. Browser requests from another origin are rejected unless listed in
`allowed_origins=`. Tools that need confirmation are not callable over MCP.

### Use remote tools

```python
from cello.agent import MCPClient

docs = MCPClient("https://mcp.example.com/mcp", headers={"Authorization": f"Bearer {token}"},
                 include=["search_docs"], prefix="docs_")
agent = Agent(..., mcp_servers=[docs])
```

The server's tools are fetched on the first run and called like local ones.

---

## Observability

* **OpenTelemetry.** When `opentelemetry-api` is installed, each run, model
  call and tool call is a span (`cello.agent.run`, `cello.agent.model_call`,
  `cello.agent.tool_call`) with model and token-usage attributes. Prompt and
  response text are never put in spans.
* **Counters.** `agent.stats` holds runs, model calls, tool calls, tool errors
  and tokens for the process.

---

## Testing

`FakeProvider` replays scripted responses, so agent code runs in tests with no
network and no key:

```python
from cello.agent.testing import FakeProvider, tool_call

async def test_support_looks_up_the_order():
    fake = FakeProvider([tool_call("get_order", {"order_id": 42}), "Order 42 shipped."])
    agent = Agent(provider=fake, tools=[get_order])
    result = await agent.run("Where is 42?")
    assert result.text == "Order 42 shipped."
    assert fake.requests[1]["messages"][-1]["content"][0]["type"] == "tool_result"
```

A script item can be a string, `tool_call(...)`, `reply(...)` (several
blocks), an exception to raise, or a function of the request.

---

## Security checklist

- Keep API keys in the environment (`ANTHROPIC_API_KEY`); never log or commit them.
- Treat model output and tool results as untrusted input. Tools run with the
  caller's guards, not elevated rights.
- Use `requires_confirmation=True` for anything that moves money, deletes data
  or contacts people.
- Set a `Budget` on public endpoints, and rate-limit them.
- Protect `enable_mcp` with guards; it exposes your tools to anyone who can reach it.

See the runnable example: `examples/agent_demo.py`.
