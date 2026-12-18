"""Tools: Python functions an agent can call.

``@tool`` reads the function's signature and docstring and builds the JSON
Schema the model sees. Arguments the model sends are validated natively
(``_cello.ToolSchema``) before the function runs.
"""

from __future__ import annotations

import asyncio
import dataclasses
import enum
import inspect
import json
import re
import types
import typing
from typing import Any, Callable, Optional, Sequence

from cello._cello import ToolSchema

__all__ = ["tool", "Tool", "ToolContext", "ToolDenied"]

_NAME_RE = re.compile(r"^[a-zA-Z0-9_-]{1,64}$")


class ToolDenied(Exception):
    """Raise inside a tool to refuse the call; the message goes to the model."""


@dataclasses.dataclass
class ToolContext:
    """What a tool can see about the run that called it.

    Declare a parameter annotated ``ToolContext`` (any name) to receive it; it
    is never part of the schema the model sees.
    """

    request: Any = None
    session: Any = None
    thread_id: Optional[str] = None
    agent: Any = None
    state: dict = dataclasses.field(default_factory=dict)


class Tool:
    """A callable the model may invoke. Build one with :func:`tool`."""

    def __init__(
        self,
        func: Optional[Callable],
        *,
        name: str,
        description: str,
        input_schema: dict,
        guards: Sequence[Any] = (),
        requires_confirmation: bool = False,
        timeout: Optional[float] = None,
        context_param: Optional[str] = None,
        remote: Any = None,
    ):
        if not _NAME_RE.match(name):
            raise ValueError(f"tool name {name!r} must match {_NAME_RE.pattern}")
        self.func = func
        self.name = name
        self.description = description
        self.input_schema = input_schema
        self.guards = list(guards or ())
        self.requires_confirmation = requires_confirmation
        self.timeout = timeout
        self.context_param = context_param
        self.remote = remote  # MCP client for tools that live on another server
        self._schema = ToolSchema(input_schema)

    def spec(self) -> dict:
        """The tool as sent to the provider."""
        return {"name": self.name, "description": self.description, "input_schema": self.input_schema}

    def validate(self, arguments: Any) -> list:
        """Errors in ``arguments`` (empty list when valid)."""
        if not isinstance(arguments, dict):
            return ["$: arguments must be a JSON object"]
        return self._schema.validate(arguments)

    async def invoke(self, arguments: dict, context: ToolContext) -> Any:
        """Run the tool with already-validated arguments."""
        if self.remote is not None:
            return await self.remote.call_tool(self.name, arguments)
        kwargs = dict(arguments)
        if self.context_param:
            kwargs[self.context_param] = context
        if inspect.iscoroutinefunction(self.func):
            return await self.func(**kwargs)
        # Sync tools run on a worker thread so they never block the event loop.
        result = await asyncio.to_thread(self.func, **kwargs)
        if inspect.isawaitable(result):
            result = await result
        return result

    def __call__(self, *args, **kwargs):
        if self.func is None:
            raise TypeError(f"remote tool {self.name!r} can only be called by an agent")
        return self.func(*args, **kwargs)

    def __repr__(self) -> str:
        return f"Tool({self.name!r})"


def tool(
    func: Optional[Callable] = None,
    *,
    name: Optional[str] = None,
    description: Optional[str] = None,
    guards: Sequence[Any] = (),
    requires_confirmation: bool = False,
    timeout: Optional[float] = None,
):
    """Turn a function into a :class:`Tool`.

    Usable bare (``@tool``) or with options::

        @tool(guards=[Role(["support"])], requires_confirmation=True)
        async def refund(order_id: int, amount: float) -> dict:
            \"\"\"Refund part or all of an order.

            Args:
                order_id: The order to refund.
                amount: Amount in the order's currency.
            \"\"\"

    * The schema comes from the type hints; parameters with defaults are
      optional. ``Annotated[int, "text"]`` or an ``Args:`` docstring section
      describes a parameter.
    * ``guards`` take the same guard objects as routes and are checked against
      the request that started the run (no request: the call is refused).
    * ``requires_confirmation`` pauses the run before the call; resume it with
      ``agent.run(..., approve=[call_id])`` or ``deny=[...]``.
    """

    def wrap(f: Callable) -> Tool:
        if isinstance(f, Tool):
            return f
        schema, context_param = schema_for(f)
        summary, _ = _parse_docstring(f)
        return Tool(
            f,
            name=name or f.__name__,
            description=description or summary or f.__name__.replace("_", " "),
            input_schema=schema,
            guards=guards,
            requires_confirmation=requires_confirmation,
            timeout=timeout,
            context_param=context_param,
        )

    return wrap(func) if func is not None else wrap


# ── Schema generation ────────────────────────────────────────────────────────


def _parse_docstring(f: Callable) -> tuple:
    """(summary, {param: description}) from a Google/NumPy-ish docstring."""
    doc = inspect.getdoc(f) or ""
    if not doc:
        return "", {}
    paras = doc.split("\n\n")
    summary_parts = []
    for p in paras:
        if re.match(r"^\s*(Args|Arguments|Parameters|Returns|Raises)\s*:?\s*$", p.splitlines()[0]):
            break
        summary_parts.append(" ".join(line.strip() for line in p.splitlines()))
    params = {}
    m = re.search(r"^(?:Args|Arguments|Parameters)\s*:?\s*\n(.*?)(?:\n\s*\n|\Z)", doc, re.S | re.M)
    if m:
        current = None
        for line in m.group(1).splitlines():
            pm = re.match(r"^\s*(\w+)\s*(?:\([^)]*\))?\s*:\s*(.*)$", line)
            if pm:
                current = pm.group(1)
                params[current] = pm.group(2).strip()
            elif current and line.strip():
                params[current] += " " + line.strip()
    return "\n\n".join(summary_parts).strip(), params


def schema_for(f: Callable) -> tuple:
    """(JSON Schema for ``f``'s parameters, name of its ToolContext parameter)."""
    sig = inspect.signature(f)
    try:
        hints = typing.get_type_hints(f, include_extras=True)
    except Exception:
        hints = {}
    _, docs = _parse_docstring(f)
    props, required, defs = {}, [], {}
    context_param = None
    for pname, param in sig.parameters.items():
        if param.kind in (param.VAR_POSITIONAL, param.VAR_KEYWORD):
            continue
        ann = hints.get(pname, param.annotation)
        if ann is ToolContext:
            context_param = pname
            continue
        if ann is inspect.Parameter.empty:
            ann = Any
        prop = _schema(ann, defs)
        if pname in docs and "description" not in prop:
            prop["description"] = docs[pname]
        if param.default is not inspect.Parameter.empty:
            if _json_safe(param.default):
                prop["default"] = param.default
        else:
            required.append(pname)
        props[pname] = prop
    schema = {"type": "object", "properties": props, "required": required, "additionalProperties": False}
    if defs:
        schema["$defs"] = defs
    return schema, context_param


def _json_safe(v: Any) -> bool:
    try:
        json.dumps(v)
        return True
    except (TypeError, ValueError):
        return False


_PRIMITIVES = {str: "string", int: "integer", float: "number", bool: "boolean"}


def _schema(tp: Any, defs: dict) -> dict:
    """JSON Schema for one Python type."""
    origin = typing.get_origin(tp)
    args = typing.get_args(tp)

    if origin is typing.Annotated:
        base = _schema(args[0], defs)
        for meta in args[1:]:
            if isinstance(meta, str):
                base["description"] = meta
            elif isinstance(meta, dict):
                base.update(meta)
        return base
    if tp is Any or tp is object:
        return {}
    if tp is type(None):
        return {"type": "null"}
    if tp in _PRIMITIVES:
        return {"type": _PRIMITIVES[tp]}
    if origin in (typing.Union, types.UnionType):
        non_null = [a for a in args if a is not type(None)]
        nullable = len(non_null) != len(args)
        if len(non_null) == 1:
            inner = _schema(non_null[0], defs)
            if nullable and isinstance(inner.get("type"), str):
                inner = dict(inner, type=[inner["type"], "null"])
            elif nullable:
                inner = {"anyOf": [inner, {"type": "null"}]}
            return inner
        options = [_schema(a, defs) for a in non_null]
        if nullable:
            options.append({"type": "null"})
        return {"anyOf": options}
    if origin is typing.Literal:
        return {"enum": list(args)}
    if isinstance(tp, type) and issubclass(tp, enum.Enum):
        return {"enum": [m.value for m in tp]}
    if origin in (list, set, frozenset, tuple, Sequence) or tp in (list, set, tuple):
        if origin is tuple and args and args[-1] is not Ellipsis:
            return {"type": "array", "items": {}, "minItems": len(args), "maxItems": len(args)}
        item = args[0] if args else Any
        return {"type": "array", "items": _schema(item, defs)}
    if origin is dict or tp is dict:
        out = {"type": "object"}
        if len(args) == 2 and args[1] is not Any:
            out["additionalProperties"] = _schema(args[1], defs)
        return out
    # Pydantic models
    if hasattr(tp, "model_json_schema"):
        sub = tp.model_json_schema(ref_template="#/$defs/{model}")
        for k, v in sub.pop("$defs", {}).items():
            defs[k] = v
        defs[tp.__name__] = sub
        return {"$ref": f"#/$defs/{tp.__name__}"}
    # Dataclasses and TypedDicts
    if dataclasses.is_dataclass(tp) or typing.is_typeddict(tp):
        if tp.__name__ not in defs:
            defs[tp.__name__] = {}  # placeholder breaks recursion
            hints = typing.get_type_hints(tp, include_extras=True)
            props, required = {}, []
            if dataclasses.is_dataclass(tp):
                for fld in dataclasses.fields(tp):
                    props[fld.name] = _schema(hints.get(fld.name, Any), defs)
                    if fld.default is dataclasses.MISSING and fld.default_factory is dataclasses.MISSING:
                        required.append(fld.name)
            else:
                for k, v in hints.items():
                    props[k] = _schema(v, defs)
                required = sorted(getattr(tp, "__required_keys__", hints.keys()))
            defs[tp.__name__] = {"type": "object", "properties": props, "required": required}
        return {"$ref": f"#/$defs/{tp.__name__}"}
    return {}


def stringify_result(value: Any) -> str:
    """A tool's return value as the text the model sees."""
    if isinstance(value, str):
        return value
    if hasattr(value, "model_dump"):
        value = value.model_dump(mode="json")
    elif dataclasses.is_dataclass(value) and not isinstance(value, type):
        value = dataclasses.asdict(value)
    elif hasattr(value, "to_dict") and callable(value.to_dict):
        value = value.to_dict()
    return json.dumps(value, default=str, ensure_ascii=False)


async def run_tool(t: Tool, arguments: Any, ctx: ToolContext, *, timeout: Optional[float] = 60.0,
                   max_chars: int = 20_000, input_error: Optional[str] = None) -> tuple:
    """Validate, check guards, run with a timeout. Returns ``(text, is_error)``.

    Every failure becomes an error text for the model; nothing raises.
    """
    if input_error:
        return input_error, True
    problems = t.validate(arguments)
    if problems:
        return "Invalid arguments:\n" + "\n".join(problems), True
    if t.guards:
        if ctx.request is None:
            return "Not allowed: this tool requires an authenticated request.", True
        from cello.guards import GuardError, verify_guards

        try:
            verify_guards(t.guards, ctx.request)
        except GuardError as e:
            return f"Not allowed: {e.message}", True
    limit = t.timeout if t.timeout is not None else timeout
    try:
        value = await asyncio.wait_for(t.invoke(arguments, ctx), limit)
    except asyncio.TimeoutError:
        return f"Tool timed out after {limit} s.", True
    except ToolDenied as e:
        return f"Refused: {e}", True
    except Exception as e:
        import logging

        logging.getLogger("cello.agent").warning("tool %s failed: %s: %s", t.name, type(e).__name__, e)
        return f"Tool failed: {type(e).__name__}: {e}", True
    text = stringify_result(value)
    if len(text) > max_chars:
        text = text[:max_chars] + f"\n[truncated: {len(text)} characters in total]"
    return text, False
