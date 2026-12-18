#!/usr/bin/env python3
"""
Agent SDK demo for Cello v1.5.0 (preview).

A support assistant with tools, live token streaming over SSE, conversation
memory, a tool that needs the user's confirmation, and the same tools served
over MCP.

Run:
    export ANTHROPIC_API_KEY=sk-ant-...     # optional: without it a scripted
    python examples/agent_demo.py           # FakeProvider answers instead

Try:
    curl -N -X POST localhost:8000/chat -H 'content-type: application/json' \
         -d '{"message": "Where is order 42?"}'
    curl -X POST localhost:8000/ask -H 'content-type: application/json' \
         -d '{"message": "Refund order 42", "thread_id": "demo"}'
    curl -X POST localhost:8000/ask -H 'content-type: application/json' \
         -d '{"thread_id": "demo", "approve": ["<id from pending>"]}'
    curl -X POST localhost:8000/mcp -H 'content-type: application/json' \
         -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
"""

import os

from cello import App, Response
from cello.agent import Agent, tool
from cello.agent.testing import FakeProvider, tool_call

app = App()

ORDERS = {
    42: {"id": 42, "status": "shipped", "eta": "2026-12-21", "total": 59.90},
    7: {"id": 7, "status": "processing", "eta": "2026-12-28", "total": 12.00},
}


@tool
async def get_order(order_id: int) -> dict:
    """Look up an order by id: status, delivery estimate and total.

    Args:
        order_id: The order number the customer gave.
    """
    order = ORDERS.get(order_id)
    if order is None:
        return {"error": f"no order {order_id}"}
    return order


@tool(requires_confirmation=True)
async def refund_order(order_id: int, reason: str) -> str:
    """Refund an order in full. Only after the customer asked for a refund.

    Args:
        order_id: The order to refund.
        reason: Short reason given by the customer.
    """
    ORDERS.get(order_id, {})["status"] = "refunded"
    return f"Order {order_id} refunded ({reason})."


if os.environ.get("ANTHROPIC_API_KEY"):
    provider, model = "anthropic", os.environ.get("CELLO_AGENT_MODEL", "claude-sonnet-5-5")
else:
    print("ANTHROPIC_API_KEY not set: using a scripted FakeProvider.")
    provider, model = FakeProvider(), None

    def scripted(request):
        """Answer like a real model would, based on the last user message."""
        last = request["messages"][-1]["content"]
        if isinstance(last, list):  # tool results came back
            text = " ".join(b.get("content", "") for b in last if b.get("type") == "tool_result")
            return f"Here is what I found: {text}"
        if "refund" in last.lower():
            return tool_call("refund_order", {"order_id": 42, "reason": "customer request"})
        return tool_call("get_order", {"order_id": 42}, text="Let me check that order. ")

    provider.script = [scripted] * 1000

support = Agent(
    provider=provider,
    model=model,
    system="You are Acme's support assistant. Be brief and friendly. Use the tools to answer.",
    tools=[get_order, refund_order],
    max_turns=6,
    max_tokens=1024,
)


@app.post("/chat")
async def chat(request):
    """Live answer as Server-Sent Events (text, tool_call, tool_result, done)."""
    body = request.json()
    return support.stream(body["message"], thread_id=body.get("thread_id"))


@app.post("/ask")
async def ask(request):
    """Whole answer as JSON. Pass approve/deny to settle pending tool calls."""
    body = request.json()
    result = await support.run(
        body.get("message"),
        thread_id=body.get("thread_id"),
        approve=body.get("approve", []),
        deny=body.get("deny", []),
    )
    return result.to_dict()


@app.get("/")
def index(request):
    return Response.html(
        "<h1>Cello agent demo</h1><p>POST /chat (SSE), POST /ask (JSON), POST /mcp (MCP).</p>"
    )


# The same tools for any MCP client. Protect this with guards in production.
app.enable_mcp("/mcp", tools=[get_order], name="acme-support")


if __name__ == "__main__":
    app.run(host="127.0.0.1", port=8000)
