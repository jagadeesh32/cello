"""Test agents without network calls or API keys.

::

    from cello.agent.testing import FakeProvider, tool_call

    fake = FakeProvider([
        tool_call("get_order", {"order_id": 42}),
        "Order 42 shipped yesterday.",
    ])
    agent = Agent(provider=fake, tools=[get_order])
    result = await agent.run("Where is order 42?")
    assert result.text == "Order 42 shipped yesterday."
    assert fake.requests[1]["messages"][-1]["content"][0]["type"] == "tool_result"
"""

from __future__ import annotations

import copy
import itertools
from typing import Any, AsyncIterator, Callable, Iterable, Optional, Union

__all__ = ["FakeProvider", "tool_call", "reply"]

_ids = itertools.count(1)


def tool_call(name: str, input: Optional[dict] = None, *, id: Optional[str] = None, text: str = "") -> dict:
    """A scripted assistant message that calls one tool."""
    content = [{"type": "text", "text": text}] if text else []
    content.append({"type": "tool_call", "id": id or f"call_{next(_ids)}", "name": name, "input": {} if input is None else input})
    return {"content": content, "stop_reason": "tool_use"}


def reply(*blocks: Union[str, dict], stop_reason: Optional[str] = None) -> dict:
    """A scripted assistant message from text and/or tool_call blocks."""
    content = []
    for b in blocks:
        if isinstance(b, str):
            content.append({"type": "text", "text": b})
        elif "content" in b:  # a tool_call(...) message: take its blocks
            content.extend(b["content"])
        else:
            content.append(b)
    has_tool = any(c.get("type") == "tool_call" for c in content)
    return {"content": content, "stop_reason": stop_reason or ("tool_use" if has_tool else "end_turn")}


class FakeProvider:
    """A provider that replays scripted responses.

    Each script item is a string (a text reply), a message dict
    (``tool_call(...)``, ``reply(...)``), an exception to raise, or a callable
    ``(request) -> item`` for responses that depend on the request. Every
    request the agent sends is recorded in ``requests``.
    """

    kind = "fake"

    def __init__(self, script: Iterable[Any] = (), *, chunk_size: int = 8):
        self.script = list(script)
        self.requests: list = []
        self.chunk_size = chunk_size

    def add(self, *items: Any) -> "FakeProvider":
        self.script.extend(items)
        return self

    def _next(self, request: dict) -> dict:
        self.requests.append(copy.deepcopy(request))
        if not self.script:
            raise AssertionError("FakeProvider script exhausted: the agent made more model calls than scripted")
        item = self.script.pop(0)
        if callable(item) and not isinstance(item, type):
            item = item(request)
        if isinstance(item, BaseException) or (isinstance(item, type) and issubclass(item, BaseException)):
            raise item
        if isinstance(item, str):
            item = reply(item)
        msg = {"id": f"fake_{len(self.requests)}", "model": request.get("model", "fake"),
               "stop_reason": item.get("stop_reason", "end_turn"),
               "content": copy.deepcopy(item["content"]),
               "usage": item.get("usage", {"input_tokens": 10, "output_tokens": 5})}
        return msg

    async def complete(self, request: dict) -> dict:
        return self._next(request)

    async def stream(self, request: dict) -> AsyncIterator[dict]:
        msg = self._next(request)
        for block in msg["content"]:
            if block.get("type") == "text":
                text = block["text"]
                for i in range(0, len(text), self.chunk_size):
                    yield {"type": "text_delta", "text": text[i:i + self.chunk_size]}
            elif block.get("type") == "tool_call":
                yield {"type": "tool_call_start", "id": block["id"], "name": block["name"]}
        yield {"type": "message_end", "message": msg}
