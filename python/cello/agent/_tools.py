"""Tools: Python functions an agent can call.

``@tool`` reads the function's signature and docstring and builds the JSON
Schema the model sees. Arguments the model sends are validated natively
(``_cello.ToolSchema``) before the function runs.
"""

from __future__ import annotations

import asyncio
import collections.abc
import dataclasses
import enum
import inspect
import json
import logging
import re
import sys
import types
import typing
from typing import Any, Callable, Optional, Sequence

from cello._cello import ToolSchema

__all__ = ["tool", "Tool", "ToolContext", "ToolDenied"]

_NAME_RE = re.compile(r"[a-zA-Z0-9_-]{1,64}")

log = logging.getLogger("cello.agent")


class ToolDenied(Exception):
    """Raise inside a tool to refuse the call; the message goes to the model."""


class _InvalidArguments(Exception):
    """Arguments passed the schema but could not become the declared types."""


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
        localns: Optional[dict] = None,
    ):
        if not _NAME_RE.fullmatch(name):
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
        self._types: dict = {}
        self._positional: list = []
        self._localns = localns
        if func is not None:
            self._types, self._positional = _call_plan(func, localns)

    def spec(self) -> dict:
        """The tool as sent to the provider."""
        return {"name": self.name, "description": self.description, "input_schema": self.input_schema}

    def validate(self, arguments: Any) -> list:
        """Errors in ``arguments`` (empty list when valid)."""
        if not isinstance(arguments, dict):
            return ["$: arguments must be a JSON object"]
        return self._schema.validate(arguments)

    def hydrate(self, arguments: dict) -> dict:
        """Validated JSON arguments converted to the declared parameter types
        (dataclasses, Pydantic models, enums, sets, tuples, ``int`` for
        ``3.0``). Raises ``_InvalidArguments`` when a conversion fails."""
        out = {}
        for k, v in arguments.items():
            tp = self._types.get(k)
            if tp is None:
                out[k] = v
                continue
            try:
                out[k] = _hydrate(tp, v, self._localns)
            except Exception as e:  # pydantic validators, enum lookups, dataclass __post_init__
                raise _InvalidArguments(f"$.{k}: {e}") from None
        return out

    async def invoke(self, arguments: dict, context: ToolContext) -> Any:
        """Run the tool with already-validated arguments."""
        if self.remote is not None:
            return await self.remote.call_tool(self.name, arguments)
        kwargs = self.hydrate(arguments)
        if self.context_param:
            kwargs[self.context_param] = context
        args = []
        for pname, default in self._positional:  # positional-only parameters
            if pname in kwargs:
                args.append(kwargs.pop(pname))
            elif default is not inspect.Parameter.empty:
                args.append(default)
            else:
                break
        if inspect.iscoroutinefunction(self.func):
            return await self.func(*args, **kwargs)
        # Sync tools run on a worker thread so they never block the event loop.
        result = await asyncio.to_thread(self.func, *args, **kwargs)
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

    def wrap(f: Callable, localns: Optional[dict] = None) -> Tool:
        if localns is None:
            localns = _caller_locals(2)
        if isinstance(f, Tool):
            if name or description or guards or requires_confirmation or timeout is not None:
                # Returning it unchanged silently dropped these options
                # (guards and confirmation are safety settings).
                raise TypeError(
                    f"{f.name!r} is already a tool: pass name/description/guards/"
                    "requires_confirmation/timeout on the innermost @tool"
                )
            return f
        schema, context_param = schema_for(f, localns)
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
            localns=localns,
        )

    return wrap(func, _caller_locals(2)) if func is not None else wrap


def _caller_locals(depth: int) -> Optional[dict]:
    """Locals of the function that applied ``@tool`` (a snapshot), so
    postponed annotations naming classes defined in that function resolve."""
    try:
        frame = sys._getframe(depth)
    except ValueError:
        return None
    if frame.f_locals is frame.f_globals:
        return None
    return dict(frame.f_locals)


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


def _eval_annotation(ann: Any, globalns: Optional[dict], localns: Optional[dict] = None) -> Any:
    """A string annotation evaluated where it was written; ``Any`` when it
    cannot be (a name local to a function, a typo)."""
    if not isinstance(ann, str):
        return ann
    try:
        return eval(ann, dict(globalns or {}), dict(localns or {}))  # noqa: S307 - annotations are code the app wrote
    except Exception:
        if ann.strip().rsplit(".", 1)[-1] == "ToolContext":
            return ToolContext
        return Any


def _safe_hints(obj: Any, localns: Optional[dict] = None) -> dict:
    """``typing.get_type_hints`` that never raises.

    With postponed annotations (``from __future__ import annotations``) a
    name the module cannot see (a class local to a function) makes
    ``get_type_hints`` fail for the whole object; each annotation is then
    resolved on its own.
    """
    try:
        return typing.get_type_hints(obj, localns=localns, include_extras=True)
    except Exception:
        pass
    out: dict = {}
    if isinstance(obj, type):
        for klass in reversed(obj.__mro__):
            module = sys.modules.get(getattr(klass, "__module__", ""), None)
            globalns = vars(module) if module is not None else {}
            for k, v in (klass.__dict__.get("__annotations__") or {}).items():
                out[k] = _eval_annotation(v, globalns, localns)
        return out
    target = inspect.unwrap(obj)
    globalns = getattr(target, "__globals__", None)
    for k, v in (getattr(target, "__annotations__", None) or {}).items():
        out[k] = _eval_annotation(v, globalns, localns)
    return out


def _is_context(ann: Any) -> bool:
    if ann is ToolContext:
        return True
    if typing.get_origin(ann) is typing.Annotated:
        return typing.get_args(ann)[0] is ToolContext
    return False


def _call_plan(f: Callable, localns: Optional[dict] = None) -> tuple:
    """({param: declared type} for hydration, [(name, default)] of the
    positional-only parameters, in order)."""
    try:
        sig = inspect.signature(f)
    except (TypeError, ValueError):
        return {}, []
    hints = _safe_hints(f, localns)
    types_: dict = {}
    positional = []
    for pname, param in sig.parameters.items():
        if param.kind in (param.VAR_POSITIONAL, param.VAR_KEYWORD):
            continue
        ann = hints.get(pname, param.annotation)
        if param.kind is param.POSITIONAL_ONLY:
            positional.append((pname, param.default))
        if _is_context(ann) or ann is inspect.Parameter.empty:
            continue
        types_[pname] = ann
    return types_, positional


def schema_for(f: Callable, localns: Optional[dict] = None) -> tuple:
    """(JSON Schema for ``f``'s parameters, name of its ToolContext parameter).

    ``localns`` resolves postponed annotations that name local classes.
    """
    sig = inspect.signature(f)
    hints = _safe_hints(f, localns)
    _, docs = _parse_docstring(f)
    props, required, defs = {}, [], {}
    context_param = None
    var_keyword = False
    for pname, param in sig.parameters.items():
        if param.kind is param.VAR_KEYWORD:
            var_keyword = True
            continue
        if param.kind is param.VAR_POSITIONAL:
            continue
        ann = hints.get(pname, param.annotation)
        if isinstance(ann, str):
            ann = _eval_annotation(ann, getattr(inspect.unwrap(f), "__globals__", None), localns)
        if _is_context(ann):
            context_param = pname
            continue
        if ann is inspect.Parameter.empty:
            ann = Any
        prop = _schema(ann, defs, localns)
        if pname in docs and "description" not in prop:
            prop["description"] = docs[pname]
        if param.default is not inspect.Parameter.empty:
            if _json_safe(param.default):
                prop["default"] = param.default
        else:
            required.append(pname)
        props[pname] = prop
    schema = {"type": "object", "properties": props, "required": required}
    if not var_keyword:  # **kwargs takes any other argument
        schema["additionalProperties"] = False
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


def _schema(tp: Any, defs: dict, localns: Optional[dict] = None) -> dict:
    """JSON Schema for one Python type."""
    origin = typing.get_origin(tp)
    args = typing.get_args(tp)

    if origin is typing.Annotated:
        base = _schema(args[0], defs, localns)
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
            inner = _schema(non_null[0], defs, localns)
            if nullable and isinstance(inner.get("type"), str):
                inner = dict(inner, type=[inner["type"], "null"])
            elif nullable:
                inner = {"anyOf": [inner, {"type": "null"}]}
            return inner
        options = [_schema(a, defs, localns) for a in non_null]
        if nullable:
            options.append({"type": "null"})
        return {"anyOf": options}
    if origin is typing.Literal:
        return {"enum": list(args)}
    if isinstance(tp, type) and issubclass(tp, enum.Enum):
        return {"enum": [m.value for m in tp]}
    if origin in (list, set, frozenset, tuple, Sequence, collections.abc.Sequence) or tp in (list, set, frozenset, tuple):
        if origin is tuple and args and args[-1] is not Ellipsis:
            return {"type": "array", "items": {}, "minItems": len(args), "maxItems": len(args)}
        item = args[0] if args else Any
        return {"type": "array", "items": _schema(item, defs, localns)}
    if origin is dict or tp is dict:
        out = {"type": "object"}
        if len(args) == 2 and args[1] is not Any:
            out["additionalProperties"] = _schema(args[1], defs, localns)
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
            hints = _safe_hints(tp, localns)
            props, required = {}, []
            if dataclasses.is_dataclass(tp):
                for fld in dataclasses.fields(tp):
                    props[fld.name] = _schema(hints.get(fld.name, Any), defs, localns)
                    if fld.default is dataclasses.MISSING and fld.default_factory is dataclasses.MISSING:
                        required.append(fld.name)
            else:
                for k, v in hints.items():
                    props[k] = _schema(v, defs, localns)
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


# ── Argument hydration ───────────────────────────────────────────────────────


def _fits(tp: Any, v: Any) -> bool:
    """Whether JSON value ``v`` could be a ``tp`` (picks a Union member)."""
    origin = typing.get_origin(tp)
    if origin is typing.Annotated:
        return _fits(typing.get_args(tp)[0], v)
    if tp is Any or tp is object:
        return True
    if tp is type(None):
        return v is None
    if tp is bool:
        return isinstance(v, bool)
    if tp is int:
        return isinstance(v, int) and not isinstance(v, bool) or isinstance(v, float) and v.is_integer()
    if tp is float:
        return isinstance(v, (int, float)) and not isinstance(v, bool)
    if tp is str:
        return isinstance(v, str)
    if origin is typing.Literal:
        return v in typing.get_args(tp)
    if isinstance(tp, type) and issubclass(tp, enum.Enum):
        return any(m.value == v for m in tp)
    if origin in (list, set, frozenset, tuple, Sequence, collections.abc.Sequence) or tp in (list, set, frozenset, tuple):
        return isinstance(v, list)
    if origin is dict or tp is dict or hasattr(tp, "model_validate") or dataclasses.is_dataclass(tp) or typing.is_typeddict(tp):
        return isinstance(v, dict)
    return True


def _hydrate(tp: Any, v: Any, localns: Optional[dict] = None) -> Any:
    """Convert a validated JSON value into the type a parameter declares."""
    if v is None:
        return None
    origin = typing.get_origin(tp)
    args = typing.get_args(tp)
    if origin is typing.Annotated:
        return _hydrate(args[0], v, localns)
    if tp is Any or tp is object or tp is bool or tp is str or isinstance(tp, str):
        return v
    if tp is int:
        return int(v) if isinstance(v, float) and v.is_integer() else v
    if tp is float:
        return float(v) if isinstance(v, int) and not isinstance(v, bool) else v
    if origin in (typing.Union, types.UnionType):
        members = [a for a in args if a is not type(None)]
        if len(members) == 1:
            return _hydrate(members[0], v, localns)
        for m in members:
            if _fits(m, v):
                try:
                    return _hydrate(m, v, localns)
                except Exception:
                    continue
        return v
    if origin is typing.Literal:
        return v
    if isinstance(tp, type) and issubclass(tp, enum.Enum):
        return tp(v)
    if origin is tuple or tp is tuple:
        if args and args[-1] is not Ellipsis:
            return tuple(_hydrate(a, x, localns) for a, x in zip(args, v))
        item = args[0] if args else Any
        return tuple(_hydrate(item, x, localns) for x in v)
    if origin in (list, set, frozenset, Sequence, collections.abc.Sequence) or tp in (list, set, frozenset):
        item = args[0] if args else Any
        items = [_hydrate(item, x, localns) for x in v]
        if origin in (set, frozenset) or tp in (set, frozenset):
            return (origin or tp)(items)
        return items
    if origin is dict or tp is dict:
        value_type = args[1] if len(args) == 2 else Any
        return {k: _hydrate(value_type, x, localns) for k, x in v.items()}
    if hasattr(tp, "model_validate") and isinstance(v, dict):
        return tp.model_validate(v)
    if dataclasses.is_dataclass(tp) and isinstance(tp, type) and isinstance(v, dict):
        hints = _safe_hints(tp, localns)
        kwargs = {f.name: _hydrate(hints.get(f.name, Any), v[f.name], localns)
                  for f in dataclasses.fields(tp) if f.init and f.name in v}
        return tp(**kwargs)
    if typing.is_typeddict(tp) and isinstance(v, dict):
        hints = _safe_hints(tp, localns)
        return {k: _hydrate(hints.get(k, Any), x, localns) for k, x in v.items()}
    return v


# ── Running ──────────────────────────────────────────────────────────────────


async def check_call(t: Tool, arguments: Any, ctx: ToolContext, *, input_error: Optional[str] = None) -> Optional[str]:
    """Everything checked before a tool runs (arguments, then guards).
    Returns the error text for the model, or ``None`` when the call may run."""
    if input_error:
        return input_error
    problems = t.validate(arguments)
    if problems:
        return "Invalid arguments:\n" + "\n".join(problems)
    if t.guards:
        if ctx.request is None:
            return "Not allowed: this tool requires an authenticated request."
        from cello.guards import GuardError, averify_guards

        try:
            await averify_guards(t.guards, ctx.request)
        except GuardError as e:
            return f"Not allowed: {e.message}"
        except Exception:
            log.warning("guard check for tool %s failed", t.name, exc_info=True)
            return "Not allowed: the permission check failed."
    return None


def _failure_text(t: Tool, e: BaseException, detail: str) -> str:
    """What the caller sees when a tool raised unexpectedly.

    Exception text can carry anything (SQL, file paths, row values), so by
    default the model gets only the class name and MCP callers nothing.
    """
    if getattr(e, "model_visible", False):  # e.g. a remote MCP tool's own error text
        return f"Tool failed: {e}"
    if detail == "full":
        return f"Tool failed: {type(e).__name__}: {e}"
    if detail == "type":
        return f"Tool failed ({type(e).__name__})."
    return "Tool failed."


async def run_tool(t: Tool, arguments: Any, ctx: ToolContext, *, timeout: Optional[float] = 60.0,
                   max_chars: int = 20_000, input_error: Optional[str] = None,
                   error_detail: str = "type", max_time: Optional[float] = None) -> tuple:
    """Validate, check guards, run with a timeout. Returns ``(text, is_error)``.

    Every failure becomes an error text for the model; nothing raises.
    ``error_detail`` says how much of an unexpected exception the text shows:
    ``"type"`` (its class name, the default), ``"none"`` or ``"full"``
    (class and message). Details are always logged (logger ``cello.agent``).
    ``max_time`` caps the timeout (what is left of a run's time budget).
    """
    problem = await check_call(t, arguments, ctx, input_error=input_error)
    if problem:
        return problem, True
    limit = t.timeout if t.timeout is not None else timeout
    if max_time is not None:
        if max_time <= 0:
            return "Not run: the run's time budget is exhausted.", True
        limit = max_time if limit is None else min(limit, max_time)
    try:
        value = await asyncio.wait_for(t.invoke(arguments, ctx), limit)
    except asyncio.TimeoutError:
        return f"Tool timed out after {limit:g} s.", True
    except ToolDenied as e:
        return f"Refused: {e}", True
    except _InvalidArguments as e:
        return f"Invalid arguments:\n{e}", True
    except Exception as e:
        log.warning("tool %s failed: %s: %s", t.name, type(e).__name__, e, exc_info=e)
        return _failure_text(t, e, error_detail), True
    try:
        text = stringify_result(value)
    except Exception as e:
        log.warning("tool %s returned a value that cannot be sent: %s", t.name, e)
        return "Tool failed: its result could not be converted to text.", True
    if len(text) > max_chars:
        text = text[:max_chars] + f"\n[truncated: {len(text)} characters in total]"
    return text, False
