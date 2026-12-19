"""Provider configuration: which LLM API an agent talks to."""

from __future__ import annotations

import os
from typing import Any, AsyncIterator, Optional

from cello._cello import AgentProvider, AgentProviderError

__all__ = ["Provider", "ProviderError", "anthropic", "openai", "resolve_provider"]


class ProviderError(RuntimeError):
    """An LLM provider call failed.

    Attributes:
        status: HTTP status, or ``None`` for network errors.
        retryable: whether the failure was transient (already retried).
    """

    def __init__(self, message: str, status: Optional[int] = None, retryable: bool = False):
        super().__init__(message)
        self.status = status
        self.retryable = retryable


def _wrap(err: AgentProviderError) -> ProviderError:
    args = err.args + (None, False)
    return ProviderError(str(args[0]), args[1], bool(args[2]))


_KIND_ALIASES = {
    "claude": "anthropic",
    "openai-compatible": "openai",
    "openai_compatible": "openai",
}


class Provider:
    """An LLM API endpoint.

    Prefer the helpers: ``anthropic()`` and ``openai(base_url=...)``. The API
    key is read from the environment when not given and is never logged.
    """

    def __init__(
        self,
        kind: str,
        *,
        api_key: Optional[str] = None,
        base_url: Optional[str] = None,
        timeout: float = 600.0,
        max_retries: int = 2,
        headers: Optional[dict] = None,
    ):
        # Aliases resolve to the wire protocol, so "openai-compatible" gets
        # the same checks (e.g. the required model) as "openai".
        kind = _KIND_ALIASES.get(kind.lower().strip(), kind.lower().strip())
        if api_key is None:
            env = "ANTHROPIC_API_KEY" if kind == "anthropic" else "OPENAI_API_KEY"
            api_key = os.environ.get(env, "")
            if not api_key and kind == "anthropic":
                raise ValueError("no API key: pass api_key=... or set ANTHROPIC_API_KEY")
        self.kind = kind
        self._native = AgentProvider(kind, api_key, base_url, timeout, max_retries, headers)

    @property
    def base_url(self) -> str:
        return self._native.base_url

    async def complete(self, request: dict) -> dict:
        """Send a neutral request; return the final message."""
        try:
            return await self._native.complete(request)
        except AgentProviderError as e:
            raise _wrap(e) from None

    async def stream(self, request: dict) -> AsyncIterator[dict]:
        """Send a neutral request; yield its events (last: ``message_end``)."""
        native = self._native.stream(request)
        try:
            async for event in native:
                yield event
        except AgentProviderError as e:
            raise _wrap(e) from None
        finally:
            native.close()

    def __repr__(self) -> str:
        return f"Provider({self.kind!r}, base_url={self.base_url!r})"


def anthropic(**kwargs: Any) -> Provider:
    """The Anthropic API (key from ``ANTHROPIC_API_KEY`` by default)."""
    return Provider("anthropic", **kwargs)


def openai(**kwargs: Any) -> Provider:
    """OpenAI, or any OpenAI-compatible server via ``base_url`` (vLLM, Ollama,
    LM Studio, ...). Key from ``OPENAI_API_KEY``; local servers may need none."""
    return Provider("openai", **kwargs)


def resolve_provider(provider: Any, api_key: Optional[str] = None, base_url: Optional[str] = None) -> Any:
    """A provider object from a name (``"anthropic"``/``"openai"``) or an
    object with ``stream``/``complete`` (``Provider``, ``FakeProvider``)."""
    if isinstance(provider, str):
        return Provider(provider, api_key=api_key, base_url=base_url)
    if hasattr(provider, "stream") and hasattr(provider, "complete"):
        return provider
    raise TypeError("provider must be 'anthropic', 'openai' or a Provider instance")
