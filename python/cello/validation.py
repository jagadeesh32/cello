import inspect
from functools import wraps
from typing import get_type_hints, Any
from cello._cello import Response

try:
    from pydantic import BaseModel, ValidationError
    HAS_PYDANTIC = True
except ImportError:
    HAS_PYDANTIC = False

def _validate_pydantic_params(pydantic_params, request, kwargs):
    """Shared validation logic for sync and async handlers.

    Returns:
        (kwargs, errors) tuple. If errors is non-empty, return 422 response.
    """
    json_body = None
    errors = []
    for name, model in pydantic_params.items():
        if name in kwargs:
            continue

        # Parse JSON once
        if json_body is None:
            try:
                json_body = request.json()
            except (ValueError, TypeError, UnicodeDecodeError, RuntimeError):
                errors.append({"loc": ["body"], "msg": "Invalid JSON body", "type": "value_error.json"})
                break

        try:
            instance = model.model_validate(json_body)
            kwargs[name] = instance
        except ValidationError as e:
            errors.extend(_pydantic_errors(e))
        except Exception as e:
            errors.append({"loc": [name], "msg": str(e), "type": "unknown"})

    return kwargs, errors


def _pydantic_errors(e) -> list:
    """A Pydantic ``ValidationError``'s errors as plain JSON data.

    ``e.errors()`` can hold the raw exception a custom validator raised (in
    ``ctx["error"]``), which made the 400/422 response fail to serialize and
    turn into a 500. ``e.json()`` stringifies those.
    """
    import json as _json
    try:
        return _json.loads(e.json(include_url=False))
    except TypeError:  # older Pydantic without include_url
        return _json.loads(e.json())


def _coerce_body(model, data):
    """Validate ``data`` against ``model``. Returns (instance, errors)."""
    try:
        if HAS_PYDANTIC and isinstance(model, type) and issubclass(model, BaseModel):
            return model.model_validate(data), None
        # Plain class / dataclass / framework DTO: construct from the mapping.
        # A JSON array / string / number is not a valid body for it: calling
        # ``model(data)`` would let it land in the first constructor argument.
        if not isinstance(data, dict):
            return None, [{
                "loc": ["body"],
                "msg": f"Expected a JSON object, got {_json_type(data)}",
                "type": "type_error.dict",
            }]
        return model(**data), None
    except Exception as e:  # noqa: BLE001 - surface any validation failure as 400
        if HAS_PYDANTIC and isinstance(e, ValidationError):
            return None, _pydantic_errors(e)
        return None, [{"loc": ["body"], "msg": str(e), "type": "value_error"}]


def _json_type(value) -> str:
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, (int, float)):
        return "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    return type(value).__name__


def _param_hints(handler) -> dict:
    """Resolved type hints of ``handler``'s parameters.

    ``get_type_hints`` resolves every annotation at once, so one unresolvable
    forward reference (``"Later"``) made it raise and silently disabled
    validation for the whole route. Fall back to resolving each parameter on
    its own and skipping only the ones that cannot be resolved.
    """
    try:
        return get_type_hints(handler)
    except Exception:
        pass
    import types

    target = inspect.unwrap(handler)
    globalns = getattr(target, "__globals__", {})
    try:
        raw = dict(getattr(target, "__annotations__", None) or {})
    except Exception:
        return {}
    hints = {}
    for name, ann in raw.items():
        try:
            hints.update(get_type_hints(
                types.SimpleNamespace(__annotations__={name: ann}), globalns=globalns
            ))
        except Exception:
            continue
    return hints


def _native_validator(model):
    """A Rust ``BodyValidator`` when ``model`` is a cello ORM model, else None.

    ORM models are validated natively against their compiled schema (v1.4.0):
    straight off the raw body bytes, in one pass, with no intermediate dict.
    """
    if not isinstance(model, type) or getattr(model, "_meta", None) is None:
        return None
    try:
        from cello.orm import Model
        from cello._cello import BodyValidator
    except ImportError:
        return None
    if not issubclass(model, Model) or model is Model:
        return None
    defaults = _init_defaults(model) if model.__init__ is Model.__init__ else None
    return BodyValidator(model._meta.schema, model, defaults)


def _init_defaults(model):
    """``{field: (mode, value)}``: how ``Model.__init__`` fills an absent field,
    so the native validator can build the instance without calling it. ``None``
    (call the class instead) if the ORM's init plan is not available."""
    from cello import orm

    plan = getattr(model._meta, "init_plan", None)
    modes = {
        getattr(orm, "_D_NONE", object()): "none",
        getattr(orm, "_D_VALUE", object()): "value",
        getattr(orm, "_D_CALL", object()): "call",
        getattr(orm, "_D_COPY", object()): "copy",
    }
    if plan is None:
        return None
    out = {}
    for name, _fk_col, mode, default in plan:
        if mode not in modes:
            return None
        out[name] = (modes[mode], default)
    return out


def wrap_handler_with_body(handler, model):
    """Wrap a handler so the JSON request body is parsed and validated against
    ``model`` before the handler runs.

    On success the validated instance is injected into the handler (into the
    parameter annotated with ``model`` if present, otherwise the first
    non-``request`` parameter). On failure a ``400`` response is returned with a
    ``{"detail": [...]}`` body. Works with cello ORM models (validated natively
    in Rust against the model's compiled schema), Pydantic models, dataclasses,
    and plain classes constructible from the decoded JSON.
    """
    # Decide which parameter receives the validated body.
    target = None
    try:
        sig = inspect.signature(handler)
        hints = _param_hints(handler)
        params = [n for n in sig.parameters if n != "request"]
        for name in params:
            if hints.get(name) is model:
                target = name
                break
        if target is None and params:
            target = params[0]
    except (TypeError, ValueError, NameError):
        pass

    native = _native_validator(model)

    def _validate(request):
        if native is not None:
            result = native(request)
            if result.__class__ is Response:
                return None, result
            return result, None
        try:
            data = request.json()
        except (ValueError, TypeError, UnicodeDecodeError, RuntimeError):
            return None, Response.json(
                {"detail": [{"loc": ["body"], "msg": "Invalid JSON body", "type": "value_error.json"}]},
                status=400,
            )
        instance, errors = _coerce_body(model, data)
        if errors:
            return None, Response.json({"detail": errors}, status=400)
        return instance, None

    if inspect.iscoroutinefunction(handler):
        @wraps(handler)
        async def async_wrapper(request, *args, **kwargs):
            instance, err = _validate(request)
            if err is not None:
                return err
            if target is not None:
                kwargs.setdefault(target, instance)
            else:
                args = (instance, *args)
            return await handler(request, *args, **kwargs)
        return async_wrapper

    @wraps(handler)
    def wrapper(request, *args, **kwargs):
        instance, err = _validate(request)
        if err is not None:
            return err
        if target is not None:
            kwargs.setdefault(target, instance)
        else:
            args = (instance, *args)
        return handler(request, *args, **kwargs)
    return wrapper


def wrap_handler_with_validation(handler):
    """
    Wrap a handler with Pydantic validation if type hints are present.
    Supports both sync and async handlers.
    """
    if not HAS_PYDANTIC:
        return handler

    try:
        # Resolved per parameter: one unresolvable annotation no longer
        # disables validation of the others.
        type_hints = _param_hints(handler)
        sig = inspect.signature(handler)
    except (TypeError, ValueError):
        # Not inspectable (e.g. a built-in): nothing to validate.
        return handler

    # Identify Pydantic params
    pydantic_params = {}

    for name, param in sig.parameters.items():
        if name in type_hints:
            annotation = type_hints[name]
            if isinstance(annotation, type) and issubclass(annotation, BaseModel):
                pydantic_params[name] = annotation

    if not pydantic_params:
        return handler

    # Create async wrapper for async handlers
    if inspect.iscoroutinefunction(handler):
        @wraps(handler)
        async def async_wrapper(request, *args, **kwargs):
            kwargs, errors = _validate_pydantic_params(pydantic_params, request, kwargs)
            if errors:
                return Response.json({"detail": errors}, status=422)
            return await handler(request, *args, **kwargs)
        return async_wrapper

    # Sync wrapper for sync handlers
    @wraps(handler)
    def wrapper(request, *args, **kwargs):
        kwargs, errors = _validate_pydantic_params(pydantic_params, request, kwargs)
        if errors:
            return Response.json({"detail": errors}, status=422)
        return handler(request, *args, **kwargs)

    return wrapper
