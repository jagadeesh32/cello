"""Conversation memory: where an agent keeps a thread's history between runs.

A store keeps one JSON-serializable state dict per thread id:
``{"messages": [...], "pending": [...]}``. ``pending`` holds tool calls
waiting for confirmation.
"""

from __future__ import annotations

import asyncio
import json
import re
from collections import OrderedDict
from typing import Any, Optional

__all__ = ["MemoryStore", "InMemoryStore", "RedisStore", "PostgresStore", "trim_history"]


class MemoryStore:
    """Interface for thread storage. Subclass and implement both methods."""

    async def load(self, thread_id: str) -> Optional[dict]:
        raise NotImplementedError

    async def save(self, thread_id: str, state: dict) -> None:
        raise NotImplementedError

    async def delete(self, thread_id: str) -> None:
        """Forget a thread (optional)."""


class InMemoryStore(MemoryStore):
    """Per-process store (the default). Lost on restart and not shared between
    workers: use :class:`RedisStore` or :class:`PostgresStore` for those.
    The least recently used threads are evicted past ``max_threads``."""

    def __init__(self, max_threads: int = 10_000):
        self.max_threads = max_threads
        self._data: "OrderedDict[str, str]" = OrderedDict()

    async def load(self, thread_id: str) -> Optional[dict]:
        raw = self._data.get(thread_id)
        if raw is None:
            return None
        self._data.move_to_end(thread_id)
        return json.loads(raw)

    async def save(self, thread_id: str, state: dict) -> None:
        # Stored serialized, so a caller mutating its copy never changes ours.
        self._data[thread_id] = json.dumps(state)
        self._data.move_to_end(thread_id)
        while len(self._data) > self.max_threads:
            self._data.popitem(last=False)

    async def delete(self, thread_id: str) -> None:
        self._data.pop(thread_id, None)

    def __len__(self) -> int:
        return len(self._data)


class RedisStore(MemoryStore):
    """Threads in Redis (``app.redis`` / ``request.redis``), shared by every
    worker and kept across restarts. ``ttl`` seconds after the last write the
    thread expires (``None``: never)."""

    def __init__(self, redis: Any, prefix: str = "cello:agent:", ttl: Optional[int] = 7 * 24 * 3600):
        self.redis = redis
        self.prefix = prefix
        self.ttl = ttl

    async def load(self, thread_id: str) -> Optional[dict]:
        raw = await self.redis.get(self.prefix + thread_id)
        if raw is None:
            return None
        if isinstance(raw, bytes):
            raw = raw.decode()
        return json.loads(raw)

    async def save(self, thread_id: str, state: dict) -> None:
        if self.ttl:
            await self.redis.set(self.prefix + thread_id, json.dumps(state), ex=int(self.ttl))
        else:
            await self.redis.set(self.prefix + thread_id, json.dumps(state))

    async def delete(self, thread_id: str) -> None:
        await self.redis.delete(self.prefix + thread_id)


class PostgresStore(MemoryStore):
    """Threads in a Postgres table (``app.database``). The table is created on
    first use."""

    def __init__(self, database: Any, table: str = "cello_agent_threads"):
        if not re.fullmatch(r"[a-zA-Z_][a-zA-Z0-9_]{0,62}", table):
            raise ValueError(f"invalid table name {table!r}")
        self.database = database
        self.table = table
        self._ready = False
        self._lock: Optional[asyncio.Lock] = None

    async def _ensure(self) -> None:
        if self._ready:
            return
        if self._lock is None:
            self._lock = asyncio.Lock()
        async with self._lock:
            if self._ready:
                return
            try:
                await self.database.execute(
                    f'CREATE TABLE IF NOT EXISTS "{self.table}" ('
                    "thread_id TEXT PRIMARY KEY, data TEXT NOT NULL, "
                    "updated_at TIMESTAMPTZ NOT NULL DEFAULT now())"
                )
            except Exception:
                # Two processes racing on CREATE TABLE IF NOT EXISTS can fail
                # with a unique violation on the type name; fine if the table
                # exists now.
                exists = await self.database.fetchval("SELECT to_regclass($1) IS NOT NULL", f'"{self.table}"')
                if not exists:
                    raise
            self._ready = True

    async def load(self, thread_id: str) -> Optional[dict]:
        await self._ensure()
        raw = await self.database.fetchval(f'SELECT data FROM "{self.table}" WHERE thread_id = $1', thread_id)
        return None if raw is None else json.loads(raw)

    async def save(self, thread_id: str, state: dict) -> None:
        await self._ensure()
        await self.database.execute(
            f'INSERT INTO "{self.table}" (thread_id, data) VALUES ($1, $2) '
            "ON CONFLICT (thread_id) DO UPDATE SET data = EXCLUDED.data, updated_at = now()",
            thread_id,
            json.dumps(state),
        )

    async def delete(self, thread_id: str) -> None:
        await self._ensure()
        await self.database.execute(f'DELETE FROM "{self.table}" WHERE thread_id = $1', thread_id)


def _approx_tokens(message: dict) -> int:
    return len(json.dumps(message.get("content", ""))) // 4 + 4


def _starts_turn(message: dict) -> bool:
    """A user message with no tool results: history may start here."""
    if message.get("role") != "user":
        return False
    content = message.get("content")
    if isinstance(content, str):
        return True
    return not any(isinstance(b, dict) and b.get("type") == "tool_result" for b in content or [])


def trim_history(messages: list, max_tokens: Optional[int] = None, max_messages: Optional[int] = None) -> list:
    """Drop the oldest turns until the history fits.

    Cuts only where a user turn starts, so a tool call is never separated
    from its result. The newest turn is always kept.
    """
    if not messages:
        return messages
    starts = [i for i, m in enumerate(messages) if _starts_turn(m)]
    if not starts:
        return messages
    n = len(messages)
    # Size of messages[i:] for every i, computed once (was O(n^2) per call).
    suffix = None
    if max_tokens is not None:
        suffix = [0] * (n + 1)
        for i in range(n - 1, -1, -1):
            suffix[i] = suffix[i + 1] + _approx_tokens(messages[i])

    for i in starts:
        if max_messages is not None and n - i > max_messages:
            continue
        if suffix is not None and suffix[i] > max_tokens:
            continue
        return messages[i:]
    return messages[starts[-1]:]
