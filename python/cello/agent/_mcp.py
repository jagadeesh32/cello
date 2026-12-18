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

import json
from typing import Any, Iterable, Optional, Sequence
from urllib.parse import urlparse

from ._tools import Tool, ToolContext, run_tool, tool as make_tool

__all__ = ["MCPClient", "MCPError", "serve_mcp"]

PROTOCOL_VERSIONS = ("2025-06-18", "2025-03-26", "2024-11-05")


class MCPError(RuntimeError):
    """A JSON-RPC error returned by an MCP server."""

    def __init__(self, message: str, code: Optional[int] = None):
        super().__init__(message)
        self.code = code


# ── server ───────────────────────────────────────────────────────────────────


def _rpc_error(id_: Any, code: int, message: str) -> dict:
    return {"jsonrpc": "2.0", "id": id_, "error": {"code": code, "message": message}}


def _origin_allowed(request: Any, allowed: Optional[Sequence[str]]) -> bool:
    """DNS-rebinding protection (required by the MCP spec): a browser Origin
    must be the server's own host or explicitly allowed."""
    origin = request.get_header("Origin", None) or request.get_header("origin", None)
    if not origin:
        return True
    if allowed and ("*" in allowed or origin in allowed):
        return True
    host = request.get_header("Host", None) or request.get_header("host", None)
    return bool(host) and urlparse(origin).netloc == host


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
    tool_timeout: Optional[float] = 60.0,
    max_result_chars: int = 100_000,
) -> dict:
    """Register an MCP endpoint at ``path``. Returns the tool registry."""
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
        if not _origin_allowed(request, allowed_origins):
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
        params = msg.get("params") or {}

        if method == "initialize":
            asked = params.get("protocolVersion")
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
            t = registry.get(params.get("name"))
            if t is None:
                return Response.json(_rpc_error(id_, -32602, f"unknown tool {params.get('name')!r}"))
            if t.requires_confirmation:
                text, is_error = "This tool needs a user's confirmation and cannot be called over MCP.", True
            else:
                ctx = ToolContext(request=request, session=None, thread_id=None, agent=None)
                text, is_error = await run_tool(t, params.get("arguments") or {}, ctx,
                                                timeout=tool_timeout, max_chars=max_result_chars)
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
        self.include = set(include) if include else None
        self.prefix = prefix
        self._http = AsyncClient(timeout=timeout)
        self._session: Optional[str] = None
        self._protocol: Optional[str] = None
        self._next_id = 0
        self.server_info: dict = {}

    async def _rpc(self, method: str, params: Optional[dict] = None, notify: bool = False) -> Any:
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
        resp = await self._http.post(self.url, json=body, headers=headers)
        hdrs = {k.lower(): v for k, v in resp.headers.items()}
        if "mcp-session-id" in hdrs:
            self._session = hdrs["mcp-session-id"]
        if notify:
            return None
        if resp.status >= 400:
            raise MCPError(f"MCP server returned HTTP {resp.status}")
        msg = self._parse(resp.text, hdrs.get("content-type", ""), body["id"])
        if "error" in msg:
            err = msg["error"] or {}
            raise MCPError(str(err.get("message", "MCP error")), err.get("code"))
        return msg.get("result")

    @staticmethod
    def _parse(text: str, content_type: str, id_: int) -> dict:
        if "text/event-stream" in content_type:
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
            return json.loads(text)
        except ValueError:
            raise MCPError("MCP server sent invalid JSON") from None

    async def initialize(self) -> dict:
        if self._protocol is None:
            result = await self._rpc("initialize", {
                "protocolVersion": PROTOCOL_VERSIONS[0],
                "capabilities": {},
                "clientInfo": {"name": "cello-agent", "version": "1.5.0"},
            })
            self._protocol = result.get("protocolVersion", PROTOCOL_VERSIONS[0])
            self.server_info = result.get("serverInfo", {})
            await self._rpc("notifications/initialized", notify=True)
        return self.server_info

    async def list_tools(self) -> list:
        await self.initialize()
        out, cursor = [], None
        while True:
            result = await self._rpc("tools/list", {"cursor": cursor} if cursor else {})
            out.extend(result.get("tools", []))
            cursor = result.get("nextCursor")
            if not cursor:
                return out

    async def tools(self) -> list:
        """The server's tools as :class:`Tool` objects an agent can call."""
        tools = []
        for spec in await self.list_tools():
            if self.include is not None and spec["name"] not in self.include:
                continue
            client, remote_name = self, spec["name"]

            class _Remote:
                async def call_tool(self, _name, arguments, _rn=remote_name):
                    return await client.call_tool(_rn, arguments)

            schema = spec.get("inputSchema") or {"type": "object"}
            tools.append(Tool(None, name=self.prefix + remote_name, description=spec.get("description", ""),
                              input_schema=schema, remote=_Remote()))
        return tools

    async def call_tool(self, name: str, arguments: dict) -> str:
        """Call a tool; returns its text. A tool-level error raises ``MCPError``."""
        await self.initialize()
        result = await self._rpc("tools/call", {"name": name, "arguments": arguments})
        parts = []
        for c in result.get("content", []):
            if c.get("type") == "text":
                parts.append(c.get("text", ""))
            else:
                parts.append(json.dumps(c))
        if result.get("structuredContent") is not None and not parts:
            parts.append(json.dumps(result["structuredContent"]))
        text = "\n".join(parts)
        if result.get("isError"):
            raise MCPError(text or "tool error")
        return text
