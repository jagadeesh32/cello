"""Cello Agent SDK (preview in 1.5.0).

LLM agents with tools, built into the framework: provider calls, stream
parsing, retries and tool-argument validation run natively in Rust without
the GIL; agents and tools are declared in Python.

::

    from cello import App
    from cello.agent import Agent, tool

    app = App()

    @tool
    async def get_order(order_id: int) -> dict:
        \"\"\"Look up an order by id.\"\"\"
        return {"id": order_id, "status": "shipped"}

    support = Agent(provider="anthropic", model="claude-sonnet-5-5",
                    system="You are Acme's support assistant.", tools=[get_order])

    @app.post("/chat")
    async def chat(request):
        return support.stream(request.json()["message"], request=request)

The API is a preview and may change in 1.6.0.
"""

from ._agent import Agent, AgentResult, Budget, BudgetExceeded
from ._mcp import MCPClient, MCPError, serve_mcp
from ._memory import InMemoryStore, MemoryStore, PostgresStore, RedisStore, trim_history
from ._provider import Provider, ProviderError, anthropic, openai
from ._tools import Tool, ToolContext, ToolDenied, run_tool, tool

__all__ = [
    "Agent",
    "AgentResult",
    "Budget",
    "BudgetExceeded",
    "tool",
    "Tool",
    "ToolContext",
    "ToolDenied",
    "run_tool",
    "Provider",
    "ProviderError",
    "anthropic",
    "openai",
    "MemoryStore",
    "InMemoryStore",
    "RedisStore",
    "PostgresStore",
    "trim_history",
    "MCPClient",
    "MCPError",
    "serve_mcp",
]
