from typing import Any, List, Union, Callable, Dict
import hmac
import inspect
from functools import wraps


def constant_time_compare(a: str, b: str) -> bool:
    """Compare two strings in constant time to prevent timing attacks.

    SECURITY: Always use this function (or hmac.compare_digest) instead of
    ``==`` when comparing auth tokens, passwords, API keys, or any other
    secret values. Direct ``==`` comparison leaks information about how
    many leading characters match, enabling timing-based attacks.

    Args:
        a: First string to compare.
        b: Second string to compare.

    Returns:
        True if the strings are equal, False otherwise.
    """
    return hmac.compare_digest(a.encode("utf-8"), b.encode("utf-8"))

class GuardError(Exception):
    """Base class for guard errors."""
    def __init__(self, message: str, status_code: int = 403):
        self.message = message
        self.status_code = status_code
        super().__init__(message)

class ForbiddenError(GuardError):
    """Raised when access is forbidden."""
    pass

class UnauthorizedError(GuardError):
    """Raised when authentication is required."""
    def __init__(self, message: str = "Authentication required"):
        super().__init__(message, 401)

def _as_name_set(values) -> set:
    """A set of names from a single string or any iterable of strings
    (``set("admin")`` would be ``{"a", "d", "m", "i", "n"}``)."""
    if values is None:
        return set()
    if isinstance(values, (str, bytes)):
        return {values}
    return set(values)


def _request_user(request: Any, user_key: str):
    """``request.context[user_key]``, or ``None`` when there is no context
    (``request.context`` may be absent or ``None``)."""
    ctx = getattr(request, "context", None)
    if ctx is None:
        return None
    getter = getattr(ctx, "get", None)
    if callable(getter):
        return getter(user_key)
    return getattr(ctx, user_key, None)


def _user_values(user: Any, key: str) -> set:
    """The user's roles / permissions as a set: a list, tuple, set or
    frozenset is used as-is, a single string becomes one name."""
    getter = getattr(user, "get", None)
    values = getter(key, None) if callable(getter) else getattr(user, key, None)
    if isinstance(values, (str, bytes)):
        return {values}
    if isinstance(values, (list, tuple, set, frozenset)):
        return set(values)
    return set()


class Guard:
    """Base class for guards."""
    def __call__(self, request: Any) -> Union[bool, None, str]:
        raise NotImplementedError

class Role(Guard):
    """
    Check if user has required roles.
    Assumes `request.context["user"]["roles"]` exists and is a list of strings.
    """
    def __init__(self, roles: List[str], require_all: bool = False, user_key: str = "user", role_key: str = "roles"):
        self.roles = _as_name_set(roles)
        self.require_all = require_all
        self.user_key = user_key
        self.role_key = role_key

    def __call__(self, request: Any) -> Union[bool, None, str]:
        user = _request_user(request, self.user_key)
        if not user:
             raise UnauthorizedError()

        user_roles_set = _user_values(user, self.role_key)

        if self.require_all:
            if not self.roles.issubset(user_roles_set):
                 missing = self.roles - user_roles_set
                 raise ForbiddenError(f"Missing required roles: {', '.join(sorted(map(str, missing)))}")
        else:
            if not self.roles.intersection(user_roles_set):
                 raise ForbiddenError(f"Requires one of roles: {', '.join(sorted(map(str, self.roles)))}")
        
        return True

class Permission(Guard):
    """
    Check if user has required permissions.
    Assumes `request.context["user"]["permissions"]` exists and is a list of strings.
    """
    def __init__(self, permissions: List[str], require_all: bool = True, user_key: str = "user", perm_key: str = "permissions"):
        self.permissions = _as_name_set(permissions)
        self.require_all = require_all
        self.user_key = user_key
        self.perm_key = perm_key

    def __call__(self, request: Any) -> Union[bool, None, str]:
        user = _request_user(request, self.user_key)
        if not user:
             raise UnauthorizedError()

        user_perms_set = _user_values(user, self.perm_key)

        if self.require_all:
            if not self.permissions.issubset(user_perms_set):
                 missing = self.permissions - user_perms_set
                 raise ForbiddenError(f"Missing required permissions: {', '.join(sorted(map(str, missing)))}")
        else:
            if not self.permissions.intersection(user_perms_set):
                 raise ForbiddenError(f"Requires one of permissions: {', '.join(sorted(map(str, self.permissions)))}")
        
        return True

class Authenticated(Guard):
    """Ensure user is authenticated (present in context)."""
    def __init__(self, user_key: str = "user"):
        self.user_key = user_key

    def __call__(self, request: Any) -> Union[bool, None, str]:
        if not _request_user(request, self.user_key):
             raise UnauthorizedError()
        return True

class And(Guard):
    """Pass only if ALL guards pass. Accepts a list or *args: And([g1, g2]) or And(g1, g2)."""
    def __init__(self, *args):
        if len(args) == 1 and isinstance(args[0], (list, tuple)):
            self.guards = list(args[0])
        else:
            self.guards = list(args)

    def __call__(self, request: Any):
        for guard in self.guards:
            _check_guard_result(guard(request))
        return True

class Or(Guard):
    """Pass if ANY guard passes. Accepts a list or *args: Or([g1, g2]) or Or(g1, g2)."""
    def __init__(self, *args):
        if len(args) == 1 and isinstance(args[0], (list, tuple)):
            self.guards = list(args[0])
        else:
            self.guards = list(args)

    def __call__(self, request: Any):
        last_error = None
        for guard in self.guards:
            try:
                _check_guard_result(guard(request))
                return True
            except GuardError as e:
                last_error = e

        # If we get here, all guards failed
        if last_error:
            raise last_error
        raise ForbiddenError("All guards failed")

class Not(Guard):
    """Invert the result of a guard."""
    def __init__(self, guard: Callable):
        self.guard = guard

    def __call__(self, request: Any):
        try:
            result = self.guard(request)
            if result is False or isinstance(result, str):
                 return True # Guard failed, so NOT Guard passes
        except GuardError:
             return True # Guard raised GuardError, so NOT Guard passes

        raise ForbiddenError("Guard succeeded but was expected to fail")

def _check_guard_result(result: Any) -> None:
    """Raise unless ``result`` (a guard's return value) means "allow".

    ``None`` and truthy values allow; ``False`` and other falsy values deny; a
    string is a denial message. An awaitable is refused loudly: a coroutine
    object is truthy and would otherwise allow every request unchecked.
    """
    if result is None or result is True:
        return
    if isinstance(result, str):
        raise ForbiddenError(result)
    if inspect.isawaitable(result):
        # A coroutine object is truthy: treating it as "allow" would let every
        # request through without running the guard body.
        close = getattr(result, "close", None)
        if callable(close):
            close()
        raise TypeError(
            "async guards are only supported on async handlers; "
            "make the guard a plain function or the handler `async def`"
        )
    if not result:
        raise ForbiddenError("Access denied")


def verify_guards(guards: List[Callable], request: Any):
    """Helper to verify a list of guards (AND logic by default).

    A guard passes by returning ``None`` or a truthy value; ``False`` (or
    another falsy value) or a string (the denial message) denies. Raise ``GuardError`` to
    choose the status. A guard that crashes denies with a generic message
    (details are not sent to the client).
    """
    for guard in guards:
        try:
            result = guard(request)
        except GuardError:
            raise
        except Exception as e:
            import logging
            logging.getLogger("cello.guards").exception("guard %r raised", guard)
            raise ForbiddenError("Access denied") from e
        _check_guard_result(result)


async def averify_guards(guards: List[Callable], request: Any):
    """Async ``verify_guards``: also awaits guards that are ``async def``."""
    for guard in guards:
        try:
            result = guard(request)
            if inspect.isawaitable(result):
                result = await result
        except GuardError:
            raise
        except Exception as e:
            import logging
            logging.getLogger("cello.guards").exception("guard %r raised", guard)
            raise ForbiddenError("Access denied") from e
        _check_guard_result(result)


def guard_error_response(exc: "GuardError"):
    """The HTTP response for a guard rejection (401/403 with a JSON body)."""
    from cello._cello import Response
    return Response.json({"error": exc.message}, status=exc.status_code)
