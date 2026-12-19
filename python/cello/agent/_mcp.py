"""Model Context Protocol (MCP) over streamable HTTP.

* Serve: ``app.enable_mcp("/mcp", tools=[...])`` exposes tools to any MCP
  client (Claude, IDEs, other agents). Requests run through the app's
  middleware, and ``guards=`` protect the endpoint like any route.
* Consume: ``MCPClient(url)`` lists a remote server's tools; pass it in
  ``Agent(mcp_servers=[...])`` and the agent can call them.

Only the tools part of MCP is implemented (no resources or prompts), and the
server answers each request with a single JSON response (no server-initiated
streams), which the streamable-HTTP transport allows.
"""

from __future__ import annotations

import asyncio
import json
import re
from typing import Any, Iterable, Optional, Sequence
from urllib.parse import urlparse

from ._tools import Tool, ToolContext, run_tool, tool as make_tool

__all__ = ["MCPClient", "MCPError", "serve_mcp"]

_MAX_LIST_PAGES = 100

DEFAULT_ALLOWED_HOSTS = ("localhost", "127.0.0.1", "[::1]")

PROTOCOL_VERSIONS = ("2025-06-18", "2025-03-26", "2024-11-05")


class MCPError(RuntimeError):
    """A JSON-RPC error returned by an MCP server."""

    def __init__(self, message: str, code: Optional[int] = None):
        super().__init__(message)
        self.code = code


class _MCPToolError(MCPError):
    """A remote tool reported an error (``isError``). Its text is written for
    the model, so the agent passes it on."""

    model_visible = True


# ── server ───────────────────────────────────────────────────────────────────


def _rpc_error(id_: Any, code: int, message: str) -> dict:
    return {"jsonrpc": "2.0", "id": id_, "error": {"code": code, "message": message}}


def _hostname(host: str) -> str:
    """``Host`` header value without its port (``[::1]:8080`` → ``[::1]``)."""
    host = host.strip().lower()
    if host.startswith("["):
        end = host.find("]")
        return host[: end + 1] if end != -1 else host
    return host.rsplit(":", 1)[0] if host.count(":") == 1 else host


def _host_allowed(host: str, allowed_hosts: Optional[Sequence[str]]) -> bool:
    if allowed_hosts is None:
        allowed_hosts = DEFAULT_ALLOWED_HOSTS
    if "*" in allowed_hosts:
        return True
    host = host.strip().lower()
    names = {h.strip().lower() for h in allowed_hosts}
    return host in names or _hostname(host) in names


def _origin_allowed(request: Any, allowed: Optional[Sequence[str]],
                    allowed_hosts: Optional[Sequence[str]] = None) -> bool:
    """DNS-rebinding protection (required by the MCP spec).

    A request with a browser ``Origin`` is accepted when the origin is listed
    in ``allowed``, or when it is same-origin (Origin matches ``Host``) *and*
    the ``Host`` is one this server answers to (``allowed_hosts``; default
    localhost only). Same-origin alone is not enough: after a DNS rebinding
    both headers carry the attacker's hostname. Requests without ``Origin``
    (non-browser clients) are not affected.
    """
    origin = request.get_header("Origin", None) or request.get_header("origin", None)
    if not origin:
        return True
    if allowed and ("*" in allowed or origin in allowed):
        return True
    host = request.get_header("Host", None) or request.get_header("host", None)
    try:
        parsed = urlparse(origin.strip())
    except ValueError:
        return False
    if parsed.scheme.lower() not in ("http", "https") or parsed.username or parsed.password:
        return False
    if not host or parsed.netloc.lower() != host.strip().lower():
        return False
    return _host_allowed(host, allowed_hosts)


def serve_mcp(
    app: Any,
    path: str = "/mcp",
    *,
    tools: Iterable[Any] = (),
    guards: Optional[list] = None,
    name: str = "cello",
    version: Optional[str] = None,
    instructions: Optional[str] = None,
    allowed_origins: Optional[Sequence[str]] = None,
    allowed_hosts: Optional[Sequence[str]] = None,
    tool_timeout: Optional[float] = 60.0,
    max_result_chars: int = 100_000,
    expose_tool_errors: bool = False,
) -> dict:
    """Register an MCP endpoint at ``path``. Returns the tool registry.

    Browser requests (with an ``Origin`` header) are checked against DNS
    rebinding: the origin must be in ``allowed_origins`` (``"*"``: any), or be
    the server's own origin with a ``Host`` listed in ``allowed_hosts``
    (default ``localhost``, ``127.0.0.1``, ``[::1]``, any port; entries may
    include a port; ``"*"`` disables the check). A server reached under a
    public name and used from its own web pages needs that name in
    ``allowed_hosts``. Clients that send no ``Origin`` (SDKs, IDEs, agents)
    are not affected.

    When a tool raises an unexpected exception the caller gets
    ``Tool failed.`` (details are logged); ``expose_tool_errors=True`` sends
    the exception class and message instead.
    """
    from cello import Response

    registry: dict = {}
    for t in tools:
        t = t if isinstance(t, Tool) else make_tool(t)
        if t.name in registry:
            raise ValueError(f"duplicate tool name {t.name!r}")
        registry[t.name] = t
    if version is None:
        import cello

        version = cello.__version__

    async def handle(request):
        if not _origin_allowed(request, allowed_origins, allowed_hosts):
            return Response.json({"error": "origin not allowed"}, status=403)
        try:
            msg = request.json()
        except Exception:
            return Response.json(_rpc_error(None, -32700, "parse error"), status=400)
        if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0" or not isinstance(msg.get("method"), str):
            return Response.json(_rpc_error(None, -32600, "invalid request"), status=400)
        method, id_ = msg["method"], msg.get("id")
        if "id" not in msg:  # a notification: acknowledge, no body
            return Response(None, status=202)
        params = msg.get("params")
        if params is None:
            params = {}
        if not isinstance(params, dict):
            return Response.json(_rpc_error(id_, -32602, "params must be an object"))

        if method == "initialize":
            asked = params.get("protocolVersion")
            if not isinstance(asked, str):
                asked = None
            result = {
                "protocolVersion": asked if asked in PROTOCOL_VERSIONS else PROTOCOL_VERSIONS[0],
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": name, "version": version},
            }
            if instructions:
                result["instructions"] = instructions
        elif method == "ping":
            result = {}
        elif method == "tools/list":
            result = {"tools": [{"name": t.name, "description": t.description, "inputSchema": t.input_schema}
                                for t in registry.values()]}
        elif method == "tools/call":
            tool_name = params.get("name")
            t = registry.get(tool_name) if isinstance(tool_name, str) else None
            if t is None:
                shown = tool_name if isinstance(tool_name, str) else type(tool_name).__name__
                return Response.json(_rpc_error(id_, -32602, f"unknown tool {shown[:100]!r}"))
            if t.requires_confirmation:
                text, is_error = "This tool needs a user's confirmation and cannot be called over MCP.", True
            else:
                try:
                    session = request.session
                except Exception:
                    session = None
                ctx = ToolContext(request=request, session=session, thread_id=None, agent=None)
                # Only a missing value means "no arguments": [] or 0 must
                # fail validation, not become {}.
                arguments = params.get("arguments")
                if arguments is None:
                    arguments = {}
                text, is_error = await run_tool(t, arguments, ctx,
                                                timeout=tool_timeout, max_chars=max_result_chars,
                                                error_detail="full" if expose_tool_errors else "none")
            result = {"content": [{"type": "text", "text": text}], "isError": is_error}
        else:
            return Response.json(_rpc_error(id_, -32601, f"method not found: {method}"))
        return Response.json({"jsonrpc": "2.0", "id": id_, "result": result})

    def method_not_allowed(request):
        return Response.json({"error": "use POST"}, status=405)

    app.post(path, guards=guards)(handle)
    app.get(path)(method_not_allowed)
    return registry


# ── client ───────────────────────────────────────────────────────────────────


class MCPClient:
    """A remote MCP server (streamable HTTP).

    ::

        docs = MCPClient("https://mcp.example.com/mcp", headers={"Authorization": "Bearer ..."})
        agent = Agent(..., mcp_servers=[docs])

    ``include`` limits which of its tools the agent gets; ``prefix`` is added
    to their names to avoid clashes.
    """

    def __init__(self, url: str, *, headers: Optional[dict] = None, timeout: float = 60.0,
                 include: Optional[Sequence[str]] = None, prefix: str = ""):
        from cello import AsyncClient

        self.url = url
        self.headers = dict(headers or {})
        self.include = set(include) if include is not None else None
        self.prefix = prefix
        self._http = AsyncClient(timeout=timeout)
        self._session: Optional[str] = None
        self._init_lock: Optional[asyncio.Lock] = None
        self._ready = False
        self._protocol: Optional[str] = None
        self._next_id = 0
        self.server_info: dict = {}

    def _reset_session(self) -> None:
        self._session = None
        self._protocol = None
        self._ready = False

    async def _rpc(self, method: str, params: Optional[dict] = None, notify: bool = False,
                   _retry: bool = True) -> Any:
        body: dict = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            body["params"] = params
        if not notify:
            self._next_id += 1
            body["id"] = self._next_id
        headers = {"Accept": "application/json, text/event-stream", **self.headers}
        if self._session:
            headers["Mcp-Session-Id"] = self._session
        if self._protocol:
            headers["MCP-Protocol-Version"] = self._protocol
        sent_session = self._session
        resp = await self._http.post(self.url, json=body, headers=headers)
        hdrs = {k.lower(): v for k, v in resp.headers.items()}
        if resp.status == 404 and sent_session and self._ready and method != "initialize" and _retry:
            # The server ended our session: the spec says start a new one.
            if self._session == sent_session:
                self._reset_session()
            await self.initialize()
            return await self._rpc(method, params, notify, _retry=False)
        if "mcp-session-id" in hdrs:
            self._session = hdrs["mcp-session-id"]
        if resp.status >= 400:
            raise MCPError(f"MCP server returned HTTP {resp.status}")
        if notify:
            return None
        msg = self._parse(resp.text, hdrs.get("content-type", ""), body["id"])
        if "error" in msg:
            err = msg["error"]
            if not isinstance(err, dict):
                err = {"message": str(err)}
            code = err.get("code")
            raise MCPError(str(err.get("message", "MCP error")), code if isinstance(code, int) else None)
        return msg.get("result")

    @staticmethod
    def _parse(text: str, content_type: str, id_: int) -> dict:
        if "text/event-stream" in content_type.lower():
            for block in text.replace("\r\n", "\n").split("\n\n"):
                data = "\n".join(l[5:].lstrip() for l in block.split("\n") if l.startswith("data:"))
                if not data:
                    continue
                try:
                    msg = json.loads(data)
                except ValueError:
                    continue
                if isinstance(msg, dict) and msg.get("id") == id_:
                    return msg
            raise MCPError("no response in the MCP event stream")
        try:
            msg = json.loads(text)
        except ValueError:
            raise MCPError("MCP server sent invalid JSON") from None
        if not isinstance(msg, dict):
            raise MCPError("MCP server sent an invalid JSON-RPC response")
        return msg

    async def initialize(self) -> dict:
        if self._ready:
            return self.server_info
        if self._init_lock is None:
            self._init_lock = asyncio.Lock()
        async with self._init_lock:
            if self._ready:
                return self.server_info
            result = await self._rpc("initialize", {
                "protocolVersion": PROTOCOL_VERSIONS[0],
                "capabilities": {},
                "clientInfo": {"name": "cello-agent", "version": "1.5.0"},
            })
            if not isinstance(result, dict):
                raise MCPError("MCP server sent an invalid initialize result")
            info = result.get("serverInfo")
            self.server_info = info if isinstance(info, dict) else {}
            protocol = result.get("protocolVersion")
            self._protocol = protocol if isinstance(protocol, str) and protocol else PROTOCOL_VERSIONS[0]
            await self._rpc("notifications/initialized", notify=True)
            self._ready = True
        return self.server_info

    async def list_tools(self) -> list:
        await self.initialize()
        out, cursor, seen = [], None, set()
        for _ in range(_MAX_LIST_PAGES):
            result = await self._rpc("tools/list", {"cursor": cursor} if cursor else {})
            if not isinstance(result, dict):
                raise MCPError("MCP server sent an invalid tools/list result")
            tools = result.get("tools")
            if not isinstance(tools, list):
                tools = []
            out.extend(t for t in tools if isinstance(t, dict) and isinstance(t.get("name"), str) and t["name"])
            cursor = result.get("nextCursor")
            if cursor is not None and not isinstance(cursor, str):
                raise MCPError("MCP server sent an invalid tools/list cursor")
            if not cursor:
                return out
            if cursor in seen:
                raise MCPError("MCP server repeated a tools/list cursor")
            seen.add(cursor)
        raise MCPError(f"MCP tools/list did not finish within {_MAX_LIST_PAGES} pages")

    async def tools(self) -> list:
        """The server's tools as :class:`Tool` objects an agent can call."""
        tools, used = [], set()
        for spec in await self.list_tools():
            if self.include is not None and spec["name"] not in self.include:
                continue
            client, remote_name = self, spec["name"]

            class _Remote:
                async def call_tool(self, _name, arguments, _rn=remote_name):
                    return await client.call_tool(_rn, arguments)

            schema = spec.get("inputSchema")
            if not isinstance(schema, dict):
                schema = {"type": "object"}
            description = spec.get("description")
            tools.append(Tool(None, name=_local_name(self.prefix + remote_name, used),
                              description=description if isinstance(description, str) else "",
                              input_schema=schema, remote=_Remote()))
        return tools

    async def call_tool(self, name: str, arguments: dict) -> str:
        """Call a tool; returns its text. A tool-level error raises ``MCPError``."""
        await self.initialize()
        result = await self._rpc("tools/call", {"name": name, "arguments": arguments})
        if not isinstance(result, dict):
            raise MCPError("MCP server sent an invalid tools/call result")
        content = result.get("content")
        parts = []
        for c in content if isinstance(content, list) else []:
            if isinstance(c, dict) and c.get("type") == "text":
                text = c.get("text", "")
                parts.append(text if isinstance(text, str) else json.dumps(text, default=str))
            else:
                parts.append(json.dumps(c, default=str))
        if result.get("structuredContent") is not None and not parts:
            parts.append(json.dumps(result["structuredContent"], default=str))
        text = "\n".join(parts)
        if result.get("isError"):
            raise _MCPToolError(text or "tool error")
        return text


_UNSAFE_NAME = re.compile(r"[^a-zA-Z0-9_-]")


def _local_name(name: str, used: set) -> str:
    """A tool name every provider accepts (``[a-zA-Z0-9_-]{1,64}``) for a
    remote tool. Remote names like ``files.read`` are rewritten
    (``files_read``); the remote name is still used for the call."""
    base = _UNSAFE_NAME.sub("_", name)[:64] or "tool"
    local, n = base, 1
    while local in used:
        n += 1
        suffix = f"_{n}"
        local = base[: 64 - len(suffix)] + suffix
    used.add(local)
    return local
