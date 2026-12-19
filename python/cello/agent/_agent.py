"""The agent loop: call the model, run the tools it asks for, repeat."""

from __future__ import annotations

import asyncio
import contextlib
import dataclasses
import json
import logging
import time
import typing
import uuid
import weakref
from typing import Any, AsyncIterator, Iterable, Optional, Sequence

from ._memory import InMemoryStore, MemoryStore, trim_history
from ._provider import resolve_provider
from ._tools import Tool, ToolContext, _schema, check_call, run_tool, tool as make_tool

__all__ = ["Agent", "AgentResult", "Budget", "BudgetExceeded"]

log = logging.getLogger("cello.agent")

FINAL_ANSWER = "final_answer"
_SESSION_KEY = "cello_agent_thread"

try:  # OpenTelemetry is optional: spans are emitted only when it is installed.
    from opentelemetry import trace as _otel_trace

    _tracer = _otel_trace.get_tracer("cello.agent")
except Exception:  # pragma: no cover - depends on the environment
    _tracer = None


class _NoSpan:
    def set_attribute(self, *a):
        pass

    def record_exception(self, *a, **k):
        pass

    def end(self, *a):
        pass


def _set(span: Any, key: str, value: Any) -> None:
    """Set a span attribute; telemetry must never break a run."""
    try:
        span.set_attribute(key, value)
    except Exception:
        log.debug("could not set span attribute %s", key, exc_info=True)


@contextlib.contextmanager
def _span(name: str, *, parent: Any = None, current: bool = False, **attrs: Any):
    """An OpenTelemetry span (a no-op without OpenTelemetry).

    Spans that stay open across a ``yield`` of the event generator are not
    made *current*: attaching them to the context and detaching later from
    another context (the consumer's, or a finalizer's) corrupts it. Their
    children name them as ``parent``. ``current=True`` is for spans with no
    ``yield`` inside (tool calls), so spans the tool itself starts nest.
    """
    span = cm = None
    if _tracer is not None:
        try:
            context = None
            if parent is not None and not isinstance(parent, _NoSpan):
                context = _otel_trace.set_span_in_context(parent)
            if current:
                cm = _tracer.start_as_current_span(name, context=context)
                span = cm.__enter__()
            else:
                span = _tracer.start_span(name, context=context)
        except Exception:
            log.debug("could not start span %s", name, exc_info=True)
            span = cm = None
    if span is None:
        yield _NoSpan()
        return
    for k, v in attrs.items():
        if v is not None:
            _set(span, k, v)
    exc: Optional[BaseException] = None
    try:
        yield span
    except BaseException as e:
        exc = e
        raise
    finally:
        try:
            if cm is not None:
                cm.__exit__(type(exc) if exc else None, exc, exc.__traceback__ if exc else None)
            else:
                if exc is not None and not isinstance(exc, GeneratorExit):
                    span.record_exception(exc)
                span.end()
        except Exception:
            log.debug("could not end span %s", name, exc_info=True)


class BudgetExceeded(RuntimeError):
    """Raised by ``Agent.run(..., raise_on_budget=True)`` when a limit is hit."""


@dataclasses.dataclass
class Budget:
    """Limits for one run. ``None`` means no limit."""

    max_turns: int = 8
    max_tokens: Optional[int] = None  # input + output, summed over the run
    max_seconds: Optional[float] = None
    max_tool_calls: Optional[int] = None


@dataclasses.dataclass
class AgentResult:
    """What a run produced.

    ``status`` is one of ``completed``, ``needs_confirmation`` (see
    ``pending``), ``max_turns``, ``budget_exceeded``, ``max_tokens`` (the model
    hit its output limit) or ``refusal``.
    """

    text: str
    status: str
    thread_id: str
    stop_reason: Optional[str] = None
    output: Any = None
    usage: dict = dataclasses.field(default_factory=lambda: {"input_tokens": 0, "output_tokens": 0})
    turns: int = 0
    tool_calls: list = dataclasses.field(default_factory=list)
    pending: list = dataclasses.field(default_factory=list)
    messages: list = dataclasses.field(default_factory=list)

    def to_dict(self) -> dict:
        d = dataclasses.asdict(self)
        d.pop("messages")
        out = self.output
        if hasattr(out, "model_dump"):
            out = out.model_dump(mode="json")
        elif dataclasses.is_dataclass(out):
            out = dataclasses.asdict(out)
        d["output"] = out
        return d


def _text_of(content: Any) -> str:
    if isinstance(content, str):
        return content
    return "".join(b.get("text", "") for b in content or [] if isinstance(b, dict) and b.get("type") == "text")


class Agent:
    """An LLM with tools, instructions and memory.

    ::

        support = Agent(
            provider="anthropic",           # or "openai", or a Provider / FakeProvider
            model="claude-sonnet-5-5",
            system="You are the support assistant for Acme.",
            tools=[get_order],
        )
        result = await support.run("Where is order 42?")
        return support.stream(message, request=request)   # live SSE from a handler

    Args:
        provider: ``"anthropic"``, ``"openai"`` or a provider object.
        model: Model id sent to the provider.
        system: System prompt.
        tools: Tools (``@tool`` functions, or plain functions, converted here).
        mcp_servers: :class:`MCPClient` objects whose tools are added on first use.
        memory: Where threads are kept (default: :class:`InMemoryStore`).
        output: A Pydantic model, dataclass or TypedDict: the run ends when the
            model returns a value matching it (``result.output``).
        budget: Per-run limits (:class:`Budget`); ``max_turns`` is a shortcut.
        max_tokens: Output tokens per model call.
        max_history_tokens: Approximate size of the history sent per call
            (oldest turns are dropped first).
        max_history_messages: Messages kept in memory per thread.
        tool_timeout: Seconds a tool may run (per call) before it fails.
        expose_tool_errors: When a tool raises an unexpected exception the
            model is told only its class name (``Tool failed (KeyError).``);
            details are logged. ``True`` also sends the message, which can
            leak internals (SQL, paths, row values) to the model and to
            ``stream()`` clients.
        max_tool_result_chars: Longer tool results are cut before the model sees them.
        extra: Provider-specific request fields, passed through unchanged.
    """

    def __init__(
        self,
        provider: Any = "anthropic",
        model: Optional[str] = None,
        *,
        system: Optional[str] = None,
        tools: Iterable[Any] = (),
        mcp_servers: Sequence[Any] = (),
        memory: Optional[MemoryStore] = None,
        output: Any = None,
        budget: Optional[Budget] = None,
        max_turns: Optional[int] = None,
        max_tokens: int = 4096,
        temperature: Optional[float] = None,
        max_history_tokens: Optional[int] = None,
        max_history_messages: int = 200,
        tool_timeout: Optional[float] = 60.0,
        max_tool_result_chars: int = 20_000,
        expose_tool_errors: bool = False,
        name: str = "agent",
        api_key: Optional[str] = None,
        base_url: Optional[str] = None,
        extra: Optional[dict] = None,
    ):
        self.provider = resolve_provider(provider, api_key=api_key, base_url=base_url)
        if model is None:
            if getattr(self.provider, "kind", None) in ("anthropic", "openai"):
                raise ValueError("model is required (e.g. model='claude-sonnet-5-5')")
            model = "fake"
        self.model = model
        self.system = system
        self.memory = memory if memory is not None else InMemoryStore()
        self.output = output
        self.budget = budget or Budget()
        if max_turns is not None:
            self.budget = dataclasses.replace(self.budget, max_turns=max_turns)
        self.max_tokens = max_tokens
        self.temperature = temperature
        self.max_history_tokens = max_history_tokens
        self.max_history_messages = max_history_messages
        self.tool_timeout = tool_timeout
        self.max_tool_result_chars = max_tool_result_chars
        self.expose_tool_errors = expose_tool_errors
        self.name = name
        self.extra = extra
        self.mcp_servers = list(mcp_servers)
        self._mcp_loaded = not self.mcp_servers
        self._mcp_lock: Optional[asyncio.Lock] = None
        # One run at a time per thread in this process (see events()).
        self._thread_locks: "weakref.WeakValueDictionary[str, asyncio.Lock]" = weakref.WeakValueDictionary()
        self.tools: dict = {}
        for t in tools:
            self.add_tool(t)
        self._output_tool = self._make_output_tool(output) if output is not None else None
        self.stats = {"runs": 0, "model_calls": 0, "tool_calls": 0, "tool_errors": 0,
                      "input_tokens": 0, "output_tokens": 0, "errors": 0}

    # ── configuration ────────────────────────────────────────────────────

    def add_tool(self, t: Any) -> Tool:
        """Add a tool (a ``Tool`` or a plain function)."""
        if not isinstance(t, Tool):
            t = make_tool(t)
        if t.name in self.tools or t.name == FINAL_ANSWER and self.output is not None:
            raise ValueError(f"duplicate tool name {t.name!r}")
        self.tools[t.name] = t
        return t

    def _make_output_tool(self, output: Any) -> Tool:
        defs: dict = {}
        sub = _schema(output, defs)
        if "$ref" in sub:
            root = dict(defs[sub["$ref"].rsplit("/", 1)[-1]])
            if defs:
                root["$defs"] = defs
        else:
            root = sub
        if root.get("type") != "object":
            root = {"type": "object", "properties": {"value": root}, "required": ["value"]}
            self._output_wrapped = True
        else:
            self._output_wrapped = False
        return Tool(None, name=FINAL_ANSWER, input_schema=root,
                    description="Return the final answer to the user in the required structure. Call this exactly once, when you are done.")

    def _convert_output(self, data: dict) -> Any:
        if self._output_wrapped:
            data = data.get("value")
        out = self.output
        if hasattr(out, "model_validate"):
            return out.model_validate(data)
        if dataclasses.is_dataclass(out):
            return out(**data)
        return data

    async def _ensure_mcp(self) -> None:
        if self._mcp_loaded:
            return
        if self._mcp_lock is None:
            self._mcp_lock = asyncio.Lock()
        async with self._mcp_lock:
            if self._mcp_loaded:
                return
            # Collect every server's tools before adding any: if one server
            # fails, nothing is half-added and the next run can retry
            # (adding the first server's tools again used to fail as
            # duplicates forever).
            collected = []
            for server in self.mcp_servers:
                collected.extend(await server.tools())
            names = set(self.tools)
            for t in collected:
                if t.name in names or t.name == FINAL_ANSWER and self.output is not None:
                    raise ValueError(f"duplicate tool name {t.name!r}")
                names.add(t.name)
            for t in collected:
                self.tools[t.name] = t
            self._mcp_loaded = True

    def _tool_specs(self) -> list:
        specs = [t.spec() for t in self.tools.values()]
        if self._output_tool is not None:
            specs.append(self._output_tool.spec())
        return specs

    # ── threads ──────────────────────────────────────────────────────────

    def _session_key(self) -> str:
        return f"{_SESSION_KEY}:{self.name}"

    def resolve_thread(self, thread_id: Optional[str] = None, session: Any = None, request: Any = None) -> tuple:
        """(thread_id, session). With a session, the thread id is kept in it so
        the same user continues the same conversation."""
        if session is None and request is not None:
            try:
                session = request.session
            except Exception:
                session = None
        if thread_id is None and session is not None:
            try:
                thread_id = session.get(self._session_key())
            except Exception:
                thread_id = None
        if thread_id is None:
            thread_id = uuid.uuid4().hex
        if session is not None:
            try:
                if session.get(self._session_key()) != thread_id:
                    session[self._session_key()] = thread_id
            except Exception:
                pass
        return thread_id, session

    async def reset(self, thread_id: str) -> None:
        """Forget a thread's history."""
        await self.memory.delete(thread_id)

    # ── running ──────────────────────────────────────────────────────────

    async def run(self, prompt: Any = None, **kwargs: Any) -> AgentResult:
        """Run to completion and return an :class:`AgentResult`.

        Keyword args: ``thread_id``, ``request``, ``session``, ``context``
        (dict given to tools as ``ctx.state``), ``approve`` / ``deny``
        (call ids from ``result.pending``), ``raise_on_budget``.
        """
        raise_on_budget = kwargs.pop("raise_on_budget", False)
        result = None
        async for event in self.events(prompt, **kwargs):
            if event["type"] == "done":
                result = event["result"]
        assert result is not None
        if raise_on_budget and result.status in ("budget_exceeded", "max_turns"):
            raise BudgetExceeded(f"agent stopped: {result.status}")
        return result

    async def events(
        self,
        prompt: Any = None,
        *,
        thread_id: Optional[str] = None,
        request: Any = None,
        session: Any = None,
        context: Optional[dict] = None,
        approve: Sequence[str] = (),
        deny: Sequence[str] = (),
    ) -> AsyncIterator[dict]:
        """Run and yield events as they happen:

        ``{"type": "text", "text"}`` (streamed tokens),
        ``{"type": "tool_call", "id", "name", "input"}``,
        ``{"type": "tool_result", "id", "name", "is_error", "content"}``,
        ``{"type": "confirmation_required", "calls"}``,
        ``{"type": "turn_end", "turn", "usage"}`` and finally
        ``{"type": "done", "result": AgentResult}``.

        Runs on the same thread id wait for each other (within this process;
        with a shared store, runs in other workers are not serialized).
        """
        thread_id, session = self.resolve_thread(thread_id, session, request)
        lock = self._thread_locks.get(thread_id)
        if lock is None:
            lock = asyncio.Lock()
            self._thread_locks[thread_id] = lock
        async with lock:
            inner = self._events(prompt, thread_id=thread_id, request=request, session=session,
                                 context=context, approve=approve, deny=deny)
            try:
                async for ev in inner:
                    yield ev
            finally:
                await inner.aclose()

    async def _events(self, prompt: Any, *, thread_id: str, request: Any, session: Any,
                      context: Optional[dict], approve: Sequence[str], deny: Sequence[str]) -> AsyncIterator[dict]:
        await self._ensure_mcp()
        self.stats["runs"] += 1
        started = time.monotonic()
        ctx = ToolContext(request=request, session=session, thread_id=thread_id, agent=self, state=dict(context or {}))
        state = await self.memory.load(thread_id) or {}
        messages: list = list(state.get("messages", []))
        pending: list = list(state.get("pending", []))
        done_results: list = list(state.get("pending_results", []))
        result = AgentResult(text="", status="completed", thread_id=thread_id)
        new_from = len(messages)

        with _span("cello.agent.run", **{"cello.agent.name": self.name, "gen_ai.request.model": self.model}) as run_span:
            # 1. Settle tool calls that were waiting for confirmation.
            if pending:
                approve, deny = set(approve), set(deny)
                both = approve & deny
                if both:
                    raise ValueError(f"tool calls {sorted(both)} are in both approve and deny")
                undecided = [p["id"] for p in pending if p["id"] not in approve and p["id"] not in deny]
                if undecided and prompt is None:
                    raise ValueError(f"tool calls {undecided} are waiting: pass approve=[...] or deny=[...]")
                to_run = [p for p in pending if p["id"] in approve]
                ran = await self._run_calls(to_run, ctx, result, started, run_span) if to_run else []
                by_id = {r["tool_call_id"]: r for r in done_results + ran}
                for p in pending:
                    if p["id"] not in by_id:
                        msg = "The user declined this tool call." if p["id"] in deny else "The user moved on without approving this tool call."
                        by_id[p["id"]] = {"type": "tool_result", "tool_call_id": p["id"], "content": msg, "is_error": True}
                        result.tool_calls.append({"id": p["id"], "name": p["name"], "input": p.get("input"), "is_error": True, "declined": True})
                order = [b["id"] for b in messages[-1]["content"] if isinstance(b, dict) and b.get("type") == "tool_call"] if messages else []
                blocks = [by_id[i] for i in order if i in by_id]
                for r in ran:
                    yield {"type": "tool_result", "id": r["tool_call_id"], "name": r.get("_name"), "is_error": r["is_error"], "content": r["content"]}
                if isinstance(prompt, str):
                    blocks.append({"type": "text", "text": prompt})
                elif isinstance(prompt, list):
                    blocks.extend(prompt)
                elif prompt is not None:
                    blocks.append(prompt)
                messages.append({"role": "user", "content": [{k: v for k, v in b.items() if not k.startswith("_")} for b in blocks]})
                # Persist the settled calls now: the approved tools have run, and
                # if the model call below fails a retry must not run them again.
                await self.memory.save(thread_id, {"messages": trim_history(messages, max_messages=self.max_history_messages), "pending": []})
            elif prompt is not None:
                messages.append({"role": "user", "content": prompt})
            elif not messages or messages[-1].get("role") != "user":
                raise ValueError("nothing to run: pass a prompt")

            nudged = False
            turn = 0
            while True:
                if turn >= self.budget.max_turns:
                    result.status = "max_turns"
                    break
                if self._time_left(started) is not None and self._time_left(started) <= 0:
                    result.status = "budget_exceeded"
                    break
                used = result.usage["input_tokens"] + result.usage["output_tokens"]
                if self.budget.max_tokens is not None and used >= self.budget.max_tokens:
                    result.status = "budget_exceeded"
                    break
                turn += 1
                result.turns = turn

                request_body = {
                    "model": self.model,
                    "max_tokens": self.max_tokens,
                    "system": self._system_prompt(),
                    "temperature": self.temperature,
                    "messages": trim_history(messages, max_tokens=self.max_history_tokens),
                    "tools": self._tool_specs(),
                }
                if self.extra:
                    request_body["extra"] = self.extra
                message = None
                timed_out = False
                self.stats["model_calls"] += 1
                with _span("cello.agent.model_call", parent=run_span, **{"gen_ai.system": getattr(self.provider, "kind", "custom"), "gen_ai.request.model": self.model}) as span:
                    upstream = self.provider.stream(request_body)
                    try:
                        it = upstream.__aiter__()
                        while True:
                            left = self._time_left(started)
                            try:
                                # max_seconds holds during the call too, not
                                # only between turns.
                                if left is None:
                                    ev = await it.__anext__()
                                else:
                                    ev = await asyncio.wait_for(it.__anext__(), max(left, 0.001))
                            except StopAsyncIteration:
                                break
                            except asyncio.TimeoutError:
                                timed_out = True
                                break
                            if ev["type"] == "text_delta":
                                yield {"type": "text", "text": ev["text"]}
                            elif ev["type"] == "message_end":
                                message = ev["message"]
                    except Exception:
                        self.stats["errors"] += 1
                        raise
                    finally:
                        # Close the provider stream even when our consumer
                        # stops early (the HTTP request is dropped now, not
                        # whenever the generator is collected).
                        aclose = getattr(upstream, "aclose", None)
                        if aclose is not None:
                            try:
                                await aclose()
                            except Exception:
                                log.debug("closing the provider stream failed", exc_info=True)
                    if timed_out:
                        result.status = "budget_exceeded"
                        break
                    if message is None:
                        self.stats["errors"] += 1
                        raise RuntimeError("provider stream ended without a message")
                    usage = message.get("usage") or {}
                    _set(span, "gen_ai.usage.input_tokens", int(usage.get("input_tokens", 0) or 0))
                    _set(span, "gen_ai.usage.output_tokens", int(usage.get("output_tokens", 0) or 0))
                    _set(span, "gen_ai.response.finish_reasons", [str(message.get("stop_reason"))])
                for k in ("input_tokens", "output_tokens"):
                    n = int(usage.get(k, 0) or 0)
                    result.usage[k] += n
                    self.stats[k] += n

                content = message.get("content") or []
                messages.append({"role": "assistant", "content": content})
                result.stop_reason = message.get("stop_reason")
                text = _text_of(content)
                if text:
                    result.text = text
                yield {"type": "turn_end", "turn": turn, "usage": dict(usage)}

                calls = [b for b in content if isinstance(b, dict) and b.get("type") == "tool_call"]

                # Structured output: the run ends with a valid final_answer call.
                final = next((c for c in calls if c.get("name") == FINAL_ANSWER), None) if self._output_tool else None
                if final is not None:
                    errors = self._output_tool.validate(final.get("input"))
                    if not errors:
                        try:
                            result.output = self._convert_output(final["input"])
                        except Exception as e:  # model-level validation (pydantic validators)
                            errors = [str(e)]
                    others = [{"type": "tool_result", "tool_call_id": c["id"], "content": "Not run: the final answer was given.", "is_error": True} for c in calls if c is not final]
                    if not errors:
                        messages.append({"role": "user", "content": [{"type": "tool_result", "tool_call_id": final["id"], "content": "Accepted."}] + others})
                        result.status = "completed"
                        break
                    messages.append({"role": "user", "content": [{"type": "tool_result", "tool_call_id": final["id"], "content": "Invalid final answer:\n" + "\n".join(errors), "is_error": True}] + others})
                    continue

                if not calls:
                    if self._output_tool is not None and not nudged and result.stop_reason == "end_turn":
                        nudged = True
                        messages.append({"role": "user", "content": f"Give your answer by calling the {FINAL_ANSWER} tool."})
                        continue
                    result.status = {"max_tokens": "max_tokens", "refusal": "refusal"}.get(result.stop_reason, "completed")
                    break

                for c in calls:
                    yield {"type": "tool_call", "id": c["id"], "name": c["name"], "input": c.get("input")}

                if self.budget.max_tool_calls is not None and self.stats_for(result) + len(calls) > self.budget.max_tool_calls:
                    skipped = [{"type": "tool_result", "tool_call_id": c["id"], "content": "Not run: tool call budget exhausted.", "is_error": True} for c in calls]
                    messages.append({"role": "user", "content": skipped})
                    # Every tool_call event gets its tool_result event.
                    for c, b in zip(calls, skipped):
                        yield {"type": "tool_result", "id": c["id"], "name": c["name"], "is_error": True, "content": b["content"]}
                    result.status = "budget_exceeded"
                    break

                # Calls that need confirmation are checked first (arguments,
                # guards): a call that would be refused anyway fails now
                # instead of asking the user to approve it.
                outcome: list = [None] * len(calls)
                needs_ok, run_idx = [], []
                for i, c in enumerate(calls):
                    t = self.tools.get(c["name"])
                    if t is not None and t.requires_confirmation:
                        problem = await check_call(t, c.get("input"), ctx, input_error=c.get("input_error"))
                        if problem:
                            outcome[i] = self._failed(c, result, problem)
                        else:
                            needs_ok.append(c)
                    else:
                        run_idx.append(i)
                ran_now = await self._run_calls([calls[i] for i in run_idx], ctx, result, started, run_span)
                for i, r in zip(run_idx, ran_now):
                    outcome[i] = r
                ran = [r for r in outcome if r is not None]
                for r in ran:
                    yield {"type": "tool_result", "id": r["tool_call_id"], "name": r.get("_name"), "is_error": r["is_error"], "content": r["content"]}

                if needs_ok:
                    result.status = "needs_confirmation"
                    result.pending = [
                        {"id": c["id"], "name": c["name"], "input": c.get("input"),
                         **({"input_error": c["input_error"]} if c.get("input_error") else {})}
                        for c in needs_ok
                    ]
                    yield {"type": "confirmation_required", "calls": result.pending}
                    await self.memory.save(thread_id, {
                        "messages": trim_history(messages, max_messages=self.max_history_messages),
                        "pending": result.pending,
                        "pending_results": [{k: v for k, v in r.items() if not k.startswith("_")} for r in ran],
                    })
                    result.messages = messages[new_from:]
                    yield {"type": "done", "result": result}
                    return

                messages.append({"role": "user", "content": [{k: v for k, v in r.items() if not k.startswith("_")} for r in ran]})

            await self.memory.save(thread_id, {"messages": trim_history(messages, max_messages=self.max_history_messages), "pending": []})
            result.messages = messages[new_from:]
            yield {"type": "done", "result": result}

    @staticmethod
    def stats_for(result: AgentResult) -> int:
        return len(result.tool_calls)

    def _system_prompt(self) -> Optional[str]:
        if self._output_tool is None:
            return self.system
        note = f"When you have the final answer, call the {FINAL_ANSWER} tool with it."
        return f"{self.system}\n\n{note}" if self.system else note

    def _time_left(self, started: float) -> Optional[float]:
        if self.budget.max_seconds is None:
            return None
        return self.budget.max_seconds - (time.monotonic() - started)

    def _failed(self, call: dict, result: AgentResult, msg: str) -> dict:
        """Record a tool call that failed before running."""
        name = call.get("name")
        result.tool_calls.append({"id": call.get("id"), "name": name, "input": call.get("input"),
                                  "is_error": True, "error": msg})
        self.stats["tool_calls"] += 1
        self.stats["tool_errors"] += 1
        return {"type": "tool_result", "tool_call_id": call.get("id"), "content": msg, "is_error": True, "_name": name}

    async def _run_calls(self, calls: list, ctx: ToolContext, result: AgentResult,
                         started: Optional[float] = None, parent: Any = None) -> list:
        """Run tool calls concurrently; return tool_result blocks in call order."""
        return list(await asyncio.gather(*(self._run_one(c, ctx, result, started, parent) for c in calls)))

    async def _run_one(self, call: dict, ctx: ToolContext, result: AgentResult,
                       started: Optional[float] = None, parent: Any = None) -> dict:
        name = call.get("name")
        record = {"id": call.get("id"), "name": name, "input": call.get("input"), "is_error": False}
        result.tool_calls.append(record)
        self.stats["tool_calls"] += 1

        def error(msg: str) -> dict:
            record["is_error"] = True
            record["error"] = msg
            self.stats["tool_errors"] += 1
            return {"type": "tool_result", "tool_call_id": call.get("id"), "content": msg, "is_error": True, "_name": name}

        t = self.tools.get(name)
        if t is None:
            return error(f"Unknown tool {name!r}. Available: {', '.join(sorted(self.tools)) or 'none'}.")
        with _span("cello.agent.tool_call", parent=parent, current=True, **{"gen_ai.tool.name": name}):
            text, is_error = await run_tool(t, call.get("input"), ctx, timeout=self.tool_timeout,
                                            max_chars=self.max_tool_result_chars,
                                            input_error=call.get("input_error"),
                                            error_detail="full" if self.expose_tool_errors else "type",
                                            max_time=self._time_left(started) if started is not None else None)
        if is_error:
            return error(text)
        record["result"] = text
        return {"type": "tool_result", "tool_call_id": call.get("id"), "content": text, "is_error": False, "_name": name}

    # ── HTTP helpers ─────────────────────────────────────────────────────

    def stream(self, prompt: Any = None, *, request: Any = None, session: Any = None,
               thread_id: Optional[str] = None, **kwargs: Any):
        """Run in the background and return a live Server-Sent Events response.

        Call it from an ``async def`` handler. Events: ``text`` (token
        deltas), ``tool_call``, ``tool_result``, ``confirmation_required``,
        ``done`` (the result as JSON) and ``error``. Provider error details
        are logged, not sent to the client.

        The response headers (and a new session's cookie) go out before the
        run. Changes a tool makes to ``ctx.session`` during the stream are
        written straight to the session store, so they persist for an
        existing session; a session that did not exist yet when the stream
        started has no cookie, so create it (write to it) before calling
        ``stream()``.
        """
        from cello import Response

        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            raise RuntimeError("Agent.stream() must be called from an async def handler") from None
        # Resolve the thread now: a session change must happen before the
        # response (and its Set-Cookie) is sent.
        thread_id, session = self.resolve_thread(thread_id, session, request)
        response, writer = Response.stream_channel("text/event-stream")
        response.set_header("X-Agent-Thread", thread_id)

        async def pump() -> None:
            events = self.events(prompt, request=request, session=session, thread_id=thread_id, **kwargs)
            try:
                async for ev in events:
                    kind = ev["type"]
                    if kind == "turn_end":
                        continue
                    data = ev["result"].to_dict() if kind == "done" else {k: v for k, v in ev.items() if k != "type"}
                    chunk = f"event: {kind}\ndata: {json.dumps(data, default=str, ensure_ascii=False)}\n\n"
                    if not await writer.send(chunk):
                        break  # client disconnected
            except Exception as e:
                log.error("agent %s stream failed: %s: %s", self.name, type(e).__name__, e)
                await writer.send('event: error\ndata: {"message": "The agent failed. Please try again."}\n\n')
            finally:
                try:
                    await events.aclose()
                except Exception:
                    log.warning("agent %s: closing the run failed", self.name, exc_info=True)
                finally:
                    writer.close()

        task = loop.create_task(pump())
        _background.add(task)
        task.add_done_callback(_background.discard)
        return response


# Keep streaming tasks referenced until they finish.
_background: set = set()
