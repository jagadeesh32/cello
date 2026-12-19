"""
Cello GraphQL Integration.

Provides Python-friendly decorators and classes for building GraphQL APIs
with query resolution, mutations, subscriptions, and DataLoader support
for N+1 query prevention.

Example:
    from cello import App
    from cello.graphql import GraphQL, Schema, Query, Mutation, Subscription, DataLoader

    app = App()

    @Query
    def users(info) -> list:
        return [{"id": 1, "name": "Alice"}, {"id": 2, "name": "Bob"}]

    @Mutation
    def create_user(info, name: str) -> dict:
        return {"id": 3, "name": name}

    @Subscription
    def on_message(info) -> dict:
        return {"message": "New message received"}

    # Build schema
    schema = Schema()
    schema.query(users)
    schema.mutation(create_user)
    schema.subscription(on_message)

    gql = schema.build()

    # Execute a query
    result = await gql.execute('{ users { id name } }')

    # DataLoader for N+1 prevention
    async def batch_load_users(keys):
        return [{"id": k, "name": f"User {k}"} for k in keys]

    user_loader = DataLoader(batch_load_users)
    user = await user_loader.load(1)
    users = await user_loader.load_many([1, 2, 3])
"""

import asyncio
import inspect
import logging
from functools import wraps
from typing import Any, Callable, Optional, Dict, List


class Query:
    """
    Decorator class for marking a function as a GraphQL query resolver.

    Stores the decorated function along with its name and metadata
    extracted from type hints and docstring.

    Example:
        @Query
        def users(info) -> list:
            \"\"\"Fetch all users.\"\"\"
            return [{"id": 1, "name": "Alice"}]

        @Query
        def user(info, id: int) -> dict:
            \"\"\"Fetch a single user by ID.\"\"\"
            return {"id": id, "name": "Alice"}
    """

    def __init__(self, func: Callable):
        """
        Initialize the Query decorator.

        Args:
            func: The resolver function to wrap.
        """
        self._func = func
        self._name = func.__name__
        self._doc = func.__doc__ or ""
        self._return_type = _extract_return_type(func)
        self._parameters = _extract_parameters(func)
        wraps(func)(self)

    def __call__(self, *args, **kwargs) -> Any:
        """Execute the underlying resolver function."""
        return self._func(*args, **kwargs)

    @property
    def name(self) -> str:
        """Get the resolver name."""
        return self._name

    @property
    def func(self) -> Callable:
        """Get the underlying function."""
        return self._func

    @property
    def return_type(self) -> Optional[str]:
        """Get the return type annotation as a string."""
        return self._return_type

    @property
    def parameters(self) -> Dict[str, str]:
        """Get parameter names mapped to their type annotations."""
        return self._parameters

    def __repr__(self) -> str:
        return f"<Query '{self._name}'>"


class Mutation:
    """
    Decorator class for marking a function as a GraphQL mutation resolver.

    Stores the decorated function along with its name and metadata
    extracted from type hints and docstring.

    Example:
        @Mutation
        def create_user(info, name: str) -> dict:
            \"\"\"Create a new user.\"\"\"
            return {"id": 3, "name": name}

        @Mutation
        def delete_user(info, id: int) -> dict:
            \"\"\"Delete a user by ID.\"\"\"
            return {"deleted": True}
    """

    def __init__(self, func: Callable):
        """
        Initialize the Mutation decorator.

        Args:
            func: The resolver function to wrap.
        """
        self._func = func
        self._name = func.__name__
        self._doc = func.__doc__ or ""
        self._return_type = _extract_return_type(func)
        self._parameters = _extract_parameters(func)
        wraps(func)(self)

    def __call__(self, *args, **kwargs) -> Any:
        """Execute the underlying resolver function."""
        return self._func(*args, **kwargs)

    @property
    def name(self) -> str:
        """Get the resolver name."""
        return self._name

    @property
    def func(self) -> Callable:
        """Get the underlying function."""
        return self._func

    @property
    def return_type(self) -> Optional[str]:
        """Get the return type annotation as a string."""
        return self._return_type

    @property
    def parameters(self) -> Dict[str, str]:
        """Get parameter names mapped to their type annotations."""
        return self._parameters

    def __repr__(self) -> str:
        return f"<Mutation '{self._name}'>"


class Subscription:
    """
    Decorator class for marking a function as a GraphQL subscription resolver.

    Subscriptions are used for real-time data updates over WebSocket
    connections. The decorated function is expected to yield or return
    data as new events occur.

    Example:
        @Subscription
        def on_message(info) -> dict:
            \"\"\"Subscribe to new messages.\"\"\"
            return {"message": "New message received"}

        @Subscription
        async def on_user_created(info) -> dict:
            \"\"\"Subscribe to user creation events.\"\"\"
            return {"user": {"id": 1, "name": "Alice"}}
    """

    def __init__(self, func: Callable):
        """
        Initialize the Subscription decorator.

        Args:
            func: The resolver function to wrap.
        """
        self._func = func
        self._name = func.__name__
        self._doc = func.__doc__ or ""
        self._return_type = _extract_return_type(func)
        self._parameters = _extract_parameters(func)
        self._is_async = inspect.iscoroutinefunction(func) or inspect.isasyncgenfunction(func)
        wraps(func)(self)

    def __call__(self, *args, **kwargs) -> Any:
        """Execute the underlying resolver function."""
        return self._func(*args, **kwargs)

    @property
    def name(self) -> str:
        """Get the resolver name."""
        return self._name

    @property
    def func(self) -> Callable:
        """Get the underlying function."""
        return self._func

    @property
    def return_type(self) -> Optional[str]:
        """Get the return type annotation as a string."""
        return self._return_type

    @property
    def parameters(self) -> Dict[str, str]:
        """Get parameter names mapped to their type annotations."""
        return self._parameters

    def __repr__(self) -> str:
        return f"<Subscription '{self._name}'>"


class Field:
    """
    Defines a GraphQL field with type information and an optional resolver.

    Fields describe the shape of GraphQL types and can carry custom
    resolver functions for computed or derived values.

    Example:
        name_field = Field("name", "String", description="The user's name")

        full_name_field = Field(
            "full_name",
            "String",
            description="Computed full name",
            resolver=lambda obj, info: f"{obj['first']} {obj['last']}"
        )
    """

    def __init__(
        self,
        name: str,
        type_name: str,
        description: Optional[str] = None,
        resolver: Optional[Callable] = None,
    ):
        """
        Initialize a GraphQL field.

        Args:
            name: The field name as it appears in the schema.
            type_name: The GraphQL type name (e.g., "String", "Int", "[User]").
            description: Optional human-readable description of the field.
            resolver: Optional resolver function for computing the field value.
        """
        self.name = name
        self.type_name = type_name
        self.description = description
        self.resolver = resolver

    def resolve(self, obj: Any, info: Any, **kwargs) -> Any:
        """
        Resolve the field value.

        If a custom resolver is set, it is called with the parent object
        and info context. Otherwise, the field value is looked up by name
        on the parent object (dict key or attribute).

        Args:
            obj: The parent object.
            info: The GraphQL resolve info context.
            **kwargs: Additional arguments passed to the resolver.

        Returns:
            The resolved field value.
        """
        if self.resolver is not None:
            return self.resolver(obj, info, **kwargs)

        # Default resolution: dict key or attribute lookup
        if isinstance(obj, dict):
            return obj.get(self.name)
        return getattr(obj, self.name, None)

    def __repr__(self) -> str:
        return f"<Field '{self.name}: {self.type_name}'>"


class DataLoader:
    """
    DataLoader for batching and caching data fetches to prevent N+1 queries.

    Collects individual load requests and dispatches them in a single batch
    call, then caches results for subsequent requests within the same
    execution context.

    Example:
        async def batch_load_users(keys):
            # Single query for all requested user IDs
            rows = await db.fetch_all(
                "SELECT * FROM users WHERE id = ANY($1)", keys
            )
            # Return results in the same order as keys
            user_map = {r["id"]: r for r in rows}
            return [user_map.get(k) for k in keys]

        user_loader = DataLoader(batch_load_users)

        # These will be batched into a single DB query
        user_a = await user_loader.load(1)
        user_b = await user_loader.load(2)
        users = await user_loader.load_many([3, 4, 5])

        # Clear cache for a specific key or all keys
        user_loader.clear(1)
        user_loader.clear()
    """

    def __init__(self, batch_fn: Callable):
        """
        Initialize the DataLoader.

        Args:
            batch_fn: An async function that accepts a list of keys and returns
                      a list of results in the same order. Must return one result
                      per key (an ``Exception`` instance fails only that key).
        """
        self._batch_fn = batch_fn
        # key -> Future of its value. A key is cached from the moment it is
        # first requested, so concurrent loads of one key share one fetch.
        self._cache: Dict[Any, "asyncio.Future"] = {}
        self._batch: List[Any] = []
        self._scheduled = False

    def _future_for(self, key: Any) -> "asyncio.Future":
        fut = self._cache.get(key)
        if fut is None:
            loop = asyncio.get_running_loop()
            fut = loop.create_future()
            self._cache[key] = fut
            self._batch.append(key)
            if not self._scheduled:
                # Dispatch after every resolver that is ready to run this
                # turn has queued its keys: one batch call for all of them.
                self._scheduled = True
                loop.call_soon(lambda: loop.create_task(self._dispatch()))
        return fut

    async def load(self, key: Any) -> Any:
        """
        Load a single value by key.

        Loads requested in the same event-loop turn (e.g. sibling resolvers
        run with ``asyncio.gather``) are collected and fetched with **one**
        ``batch_fn`` call; a key already requested reuses its pending or
        cached result.

        Args:
            key: The key to load.

        Returns:
            The value associated with the key.
        """
        return await asyncio.shield(self._future_for(key))

    async def load_many(self, keys: List[Any]) -> List[Any]:
        """
        Load multiple values by their keys (one batch for all missing keys).

        Args:
            keys: A list of keys to load.

        Returns:
            A list of values in the same order as the input keys.
        """
        futures = [self._future_for(k) for k in keys]
        return list(await asyncio.gather(*(asyncio.shield(f) for f in futures)))

    def clear(self, key: Any = None) -> None:
        """
        Clear cached values.

        If a key is provided, only that key is removed from the cache.
        If no key is provided, the entire cache is cleared. A load already in
        flight still completes for its waiters.

        Args:
            key: Optional specific key to remove from the cache.
        """
        if key is not None:
            self._cache.pop(key, None)
        else:
            self._cache.clear()

    async def _dispatch(self) -> List[Any]:
        """
        Execute the batch function with all accumulated keys and resolve
        their futures. The batch function must return exactly one result per
        key, in the same order; otherwise every key of the batch fails with
        ``ValueError``. A failed key is dropped from the cache (a later load
        retries it).
        """
        self._scheduled = False
        keys = list(self._batch)
        self._batch.clear()
        if not keys:
            return []
        futures = {}
        for k in keys:
            fut = self._cache.get(k)
            if fut is not None and not fut.done():
                futures[k] = fut
        if not futures:
            return []
        unique_keys = list(futures)
        try:
            results = self._batch_fn(unique_keys)
            if inspect.isawaitable(results):
                results = await results
            results = list(results)
            if len(results) != len(unique_keys):
                raise ValueError(
                    f"DataLoader batch function returned {len(results)} results "
                    f"for {len(unique_keys)} keys. Must return exactly one result per key."
                )
        except BaseException as exc:
            for k, fut in futures.items():
                if self._cache.get(k) is fut:
                    del self._cache[k]
                if not fut.done():
                    fut.set_exception(exc)
            if isinstance(exc, Exception):
                return []
            raise
        for k, value in zip(unique_keys, results):
            fut = futures[k]
            if isinstance(value, Exception):
                if self._cache.get(k) is fut:
                    del self._cache[k]
                if not fut.done():
                    fut.set_exception(value)
            elif not fut.done():
                fut.set_result(value)
        return results


class GraphQL:
    """
    Main GraphQL execution engine for mounting on a Cello application.

    Manages query, mutation, and subscription resolvers and executes
    incoming GraphQL operations against them.

    Example:
        gql = GraphQL()

        @Query
        def hello(info) -> str:
            return "Hello, world!"

        gql.add_query(hello)

        result = await gql.execute('{ hello }')
        # {"data": {"hello": "Hello, world!"}}
    """

    def __init__(
        self,
        schema: Optional[Dict[str, Any]] = None,
        *,
        max_depth: Optional[int] = 10,
        max_complexity: Optional[int] = 1000,
        introspection: bool = False,
        debug: bool = False,
    ):
        """
        Initialize the GraphQL engine.

        Args:
            schema: Optional pre-built schema dictionary. If not provided,
                    resolvers can be registered individually via add_query,
                    add_mutation, and add_subscription.
            max_depth: Deepest field nesting accepted (``None`` = unlimited).
            max_complexity: Most fields per operation, fragments expanded
                (``None`` = unlimited).
            introspection: Allow ``__schema`` / ``__type`` queries.
            debug: Put the message of an unexpected resolver exception in the
                response. Off by default: the client gets ``"Internal server
                error"`` and the exception is logged. Raise
                :class:`GraphQLError` for a message meant for the client.
        """
        self._schema = schema or {}
        self.debug = debug
        self._queries: Dict[str, Callable] = {}
        self._mutations: Dict[str, Callable] = {}
        self._subscriptions: Dict[str, Callable] = {}
        self.max_depth = max_depth
        self.max_complexity = max_complexity
        self.introspection = introspection

    def add_query(self, func: Callable) -> None:
        """
        Register a query resolver.

        Accepts either a plain function or a Query-decorated function.
        The function name is used as the query field name.

        Args:
            func: The resolver function or Query instance.

        Example:
            @Query
            def users(info) -> list:
                return [{"id": 1}]

            gql.add_query(users)
        """
        if isinstance(func, Query):
            self._queries[func.name] = func.func
        else:
            self._queries[func.__name__] = func

    def add_mutation(self, func: Callable) -> None:
        """
        Register a mutation resolver.

        Accepts either a plain function or a Mutation-decorated function.
        The function name is used as the mutation field name.

        Args:
            func: The resolver function or Mutation instance.

        Example:
            @Mutation
            def create_user(info, name: str) -> dict:
                return {"id": 1, "name": name}

            gql.add_mutation(create_user)
        """
        if isinstance(func, Mutation):
            self._mutations[func.name] = func.func
        else:
            self._mutations[func.__name__] = func

    def add_subscription(self, func: Callable) -> None:
        """
        Register a subscription resolver.

        Accepts either a plain function or a Subscription-decorated function.
        The function name is used as the subscription field name.

        Args:
            func: The resolver function or Subscription instance.

        Example:
            @Subscription
            def on_message(info) -> dict:
                return {"message": "hello"}

            gql.add_subscription(on_message)
        """
        if isinstance(func, Subscription):
            self._subscriptions[func.name] = func.func
        else:
            self._subscriptions[func.__name__] = func

    async def execute(
        self,
        query: str,
        variables: Optional[Dict[str, Any]] = None,
        operation_name: Optional[str] = None,
        context: Any = None,
    ) -> Dict[str, Any]:
        """
        Execute a GraphQL query string against the registered resolvers.

        The document is parsed by Cello's GraphQL parser: the operation type
        (query or mutation), the operation name, variables, aliases, fragments
        and ``@skip``/``@include`` come from the document, and ``max_depth``,
        ``max_complexity`` and ``introspection`` are enforced before any
        resolver runs. Only the root fields the operation selects are
        resolved; each resolver receives ``info`` plus the field's arguments as
        keyword arguments, and its result is trimmed to the sub-selection.
        A root field ``createItem`` resolves to a resolver named
        ``createItem`` or ``create_item``.

        Args:
            query: The GraphQL query string.
            variables: Optional dictionary of variable values.
            operation_name: Optional operation name when the query contains
                           multiple operations.
            context: Optional value passed to resolvers as ``info["context"]``
                (the HTTP endpoint passes the request).

        Returns:
            A dictionary with "data" and optionally "errors" keys following
            the GraphQL response specification.

        Example:
            result = await gql.execute(
                'query GetUser($id: Int!) { user(id: $id) { name } }',
                variables={"id": 1},
                operation_name="GetUser"
            )
        """
        from cello._cello import graphql_plan

        try:
            plan = graphql_plan(
                query,
                operation_name,
                variables or {},
                self.max_depth,
                self.max_complexity,
                self.introspection,
            )
        except (ValueError, TypeError) as exc:
            return {"data": None, "errors": [{"message": str(exc)}]}

        operation = plan["operation"]
        if operation == "subscription":
            return {
                "data": None,
                "errors": [{"message": "Subscriptions are not supported by execute()"}],
            }
        resolvers = self._mutations if operation == "mutation" else self._queries
        type_name = "Mutation" if operation == "mutation" else "Query"

        data: Dict[str, Any] = {}
        errors: List[Dict[str, Any]] = []
        for field in plan["fields"]:
            name, key = field["name"], field["alias"]
            if name == "__typename":
                data[key] = type_name
                continue
            if name == "__schema":
                data[key] = _project(self._introspect_schema(), field["selection"])
                continue
            if name == "__type":
                wanted = (field.get("arguments") or {}).get("name")
                found = next(
                    (t for t in self._introspect_schema()["types"] if t["name"] == wanted),
                    None,
                )
                data[key] = _project(found, field["selection"])
                continue
            resolver = resolvers.get(name) or resolvers.get(_snake_case(name))
            if resolver is None:
                data[key] = None
                errors.append({
                    "message": f'Cannot query field "{name}" on type "{type_name}"',
                    "path": [key],
                })
                continue
            info = {
                "field_name": name,
                "operation": operation,
                "operation_name": operation_name,
                "variables": variables or {},
                "selection": field["selection"],
                "context": context,
                "query": query,
            }
            try:
                value = resolver(info, **field["arguments"])
                if inspect.isawaitable(value):
                    value = await value
                data[key] = _project(value, field["selection"])
            except GraphQLError as exc:
                data[key] = None
                errors.append({"message": str(exc), "path": [key]})
            except Exception as exc:
                # An unexpected exception can carry database messages, row
                # values or file paths: log it, send a generic message.
                data[key] = None
                _log.exception("GraphQL resolver %r failed", name)
                message = str(exc) if self.debug else "Internal server error"
                errors.append({"message": message, "path": [key]})

        result: Dict[str, Any] = {"data": data}
        if errors:
            result["errors"] = errors
        return result

    def _introspect_schema(self) -> Dict[str, Any]:
        """A spec-shaped ``__Schema`` value (``queryType``, ``mutationType``,
        ``subscriptionType``, ``types`` with fields and arguments,
        ``directives``) derived from the registered resolvers. Python
        annotations map to ``Int``/``Float``/``String``/``Boolean``/lists;
        anything else is the ``JSON`` scalar."""
        roots = [
            ("Query", self._queries),
            ("Mutation", self._mutations),
            ("Subscription", self._subscriptions),
        ]
        types: List[Dict[str, Any]] = []
        for type_name, resolvers in roots:
            if not resolvers and type_name != "Query":
                continue
            types.append({
                "kind": "OBJECT",
                "name": type_name,
                "description": None,
                "fields": [_introspect_field(n, f) for n, f in resolvers.items()],
                "inputFields": None,
                "interfaces": [],
                "enumValues": None,
                "possibleTypes": None,
                "ofType": None,
            })
        for scalar in ("String", "Int", "Float", "Boolean", "ID", "JSON"):
            types.append({
                "kind": "SCALAR", "name": scalar, "description": None,
                "fields": None, "inputFields": None, "interfaces": None,
                "enumValues": None, "possibleTypes": None, "ofType": None,
            })
        return {
            "description": None,
            "queryType": {"kind": "OBJECT", "name": "Query"},
            "mutationType": {"kind": "OBJECT", "name": "Mutation"} if self._mutations else None,
            "subscriptionType": (
                {"kind": "OBJECT", "name": "Subscription"} if self._subscriptions else None
            ),
            "types": types,
            "directives": [
                {
                    "name": d,
                    "description": None,
                    "locations": ["FIELD", "FRAGMENT_SPREAD", "INLINE_FRAGMENT"],
                    "args": [{
                        "name": "if", "description": None, "defaultValue": None,
                        "type": {"kind": "NON_NULL", "name": None,
                                 "ofType": {"kind": "SCALAR", "name": "Boolean", "ofType": None}},
                    }],
                }
                for d in ("skip", "include")
            ],
        }

    def get_schema(self) -> Dict[str, Any]:
        """
        Return schema information describing all registered resolvers.

        Returns:
            A dictionary with "queries", "mutations", and "subscriptions"
            keys, each containing a list of resolver descriptors.

        Example:
            schema_info = gql.get_schema()
            # {
            #     "queries": [{"name": "users", "return_type": "list"}],
            #     "mutations": [{"name": "create_user", ...}],
            #     "subscriptions": [...]
            # }
        """
        return {
            "queries": [
                {
                    "name": name,
                    "return_type": _extract_return_type(func),
                    "parameters": _extract_parameters(func),
                }
                for name, func in self._queries.items()
            ],
            "mutations": [
                {
                    "name": name,
                    "return_type": _extract_return_type(func),
                    "parameters": _extract_parameters(func),
                }
                for name, func in self._mutations.items()
            ],
            "subscriptions": [
                {
                    "name": name,
                    "return_type": _extract_return_type(func),
                    "parameters": _extract_parameters(func),
                }
                for name, func in self._subscriptions.items()
            ],
        }

    def __repr__(self) -> str:
        return (
            f"<GraphQL queries={len(self._queries)} "
            f"mutations={len(self._mutations)} "
            f"subscriptions={len(self._subscriptions)}>"
        )


class Schema:
    """
    Builder class for constructing a GraphQL schema and producing a
    GraphQL execution engine instance.

    Provides a fluent API for registering query, mutation, and subscription
    resolver types before building the final GraphQL instance.

    Example:
        schema = Schema()

        @Query
        def users(info) -> list:
            return []

        @Mutation
        def create_user(info, name: str) -> dict:
            return {"name": name}

        @Subscription
        def on_message(info) -> dict:
            return {}

        schema.query(users)
        schema.mutation(create_user)
        schema.subscription(on_message)

        gql = schema.build()
        result = await gql.execute('{ users { id } }')
    """

    def __init__(self):
        """Initialize an empty schema builder."""
        self._queries: List[Any] = []
        self._mutations: List[Any] = []
        self._subscriptions: List[Any] = []

    def query(self, type_class: Any) -> "Schema":
        """
        Register a query type or resolver.

        Args:
            type_class: A Query-decorated function, a plain function,
                        or a class whose methods are query resolvers.

        Returns:
            Self for method chaining.

        Example:
            schema.query(users_query)
        """
        self._queries.append(type_class)
        return self

    def mutation(self, type_class: Any) -> "Schema":
        """
        Register a mutation type or resolver.

        Args:
            type_class: A Mutation-decorated function, a plain function,
                        or a class whose methods are mutation resolvers.

        Returns:
            Self for method chaining.

        Example:
            schema.mutation(create_user_mutation)
        """
        self._mutations.append(type_class)
        return self

    def subscription(self, type_class: Any) -> "Schema":
        """
        Register a subscription type or resolver.

        Args:
            type_class: A Subscription-decorated function, a plain function,
                        or a class whose methods are subscription resolvers.

        Returns:
            Self for method chaining.

        Example:
            schema.subscription(on_message_sub)
        """
        self._subscriptions.append(type_class)
        return self

    def build(self, **limits: Any) -> GraphQL:
        """
        Build and return a configured GraphQL execution engine.

        Keyword arguments (``max_depth``, ``max_complexity``,
        ``introspection``) are passed to :class:`GraphQL`.

        Processes all registered query, mutation, and subscription types,
        extracts their resolvers, and registers them on a new GraphQL
        instance.

        Returns:
            A fully configured GraphQL instance ready for execution.

        Example:
            gql = schema.build()
        """
        gql = GraphQL(**limits)
        for items, add in (
            (self._queries, gql.add_query),
            (self._mutations, gql.add_mutation),
            (self._subscriptions, gql.add_subscription),
        ):
            for item in items:
                for resolver in _class_resolvers(item) if isinstance(item, type) else [item]:
                    add(resolver)
        return gql

    def __repr__(self) -> str:
        return (
            f"<Schema queries={len(self._queries)} "
            f"mutations={len(self._mutations)} "
            f"subscriptions={len(self._subscriptions)}>"
        )


# ---------------------------------------------------------------------------
# Internal helpers
# ---------------------------------------------------------------------------


_log = logging.getLogger("cello.graphql")


class GraphQLError(Exception):
    """Raise from a resolver to send its message to the client. Any other
    exception is reported as ``"Internal server error"`` unless the engine
    runs with ``debug=True``."""


def _class_resolvers(cls: type) -> List[Callable]:
    """The public methods of a resolver class, bound so they are called as
    ``resolver(info, **args)``.

    The class is instantiated (it must take no arguments); its methods are
    taken from the instance, so a plain ``def users(self, info)`` works.
    Static and class methods work either way. (Registering
    ``getattr(cls, name)`` passed ``info`` as ``self`` and crashed.)
    """
    try:
        owner = cls()
    except TypeError as exc:
        raise TypeError(
            f"GraphQL resolver class {cls.__name__} must be constructible "
            f"without arguments: {exc}"
        ) from None
    out = []
    for attr_name in dir(cls):
        if attr_name.startswith("_"):
            continue
        attr = getattr(owner, attr_name)
        if isinstance(attr, (Query, Mutation, Subscription)):
            out.append(attr)
        elif callable(attr) and not isinstance(attr, type):
            out.append(attr)
    return out


_SCALARS = {int: "Int", float: "Float", str: "String", bool: "Boolean"}


def _type_ref(annotation: Any, non_null: bool = False) -> Dict[str, Any]:
    """An introspection ``__Type`` reference for a Python annotation."""
    import types
    import typing

    ref: Dict[str, Any]
    origin = typing.get_origin(annotation)
    args = typing.get_args(annotation)
    if origin is typing.Union or origin is types.UnionType:
        inner = [a for a in args if a is not type(None)]
        if len(inner) == 1:
            return _type_ref(inner[0], False)
        ref = {"kind": "SCALAR", "name": "JSON", "ofType": None}
    elif annotation in (list, tuple) or origin in (list, tuple):
        item = args[0] if args else Any
        ref = {"kind": "LIST", "name": None, "ofType": _type_ref(item)}
    elif annotation in _SCALARS:
        ref = {"kind": "SCALAR", "name": _SCALARS[annotation], "ofType": None}
    else:
        ref = {"kind": "SCALAR", "name": "JSON", "ofType": None}
    if non_null:
        return {"kind": "NON_NULL", "name": None, "ofType": ref}
    return ref


def _introspect_field(name: str, func: Callable) -> Dict[str, Any]:
    """An introspection ``__Field`` for one resolver."""
    import typing

    try:
        sig = inspect.signature(func)
    except (TypeError, ValueError):
        sig = None
    try:
        hints = typing.get_type_hints(func)
    except Exception:
        hints = {}
    args = []
    if sig is not None:
        params = [p for n, p in sig.parameters.items() if n not in ("self", "cls")]
        for p in params[1:]:  # the first is ``info``
            if p.kind in (p.VAR_POSITIONAL, p.VAR_KEYWORD):
                continue
            ann = hints.get(p.name, Any)
            required = p.default is inspect.Parameter.empty
            args.append({
                "name": p.name,
                "description": None,
                "type": _type_ref(ann, non_null=required and ann is not Any),
                "defaultValue": None if required else repr(p.default),
            })
    return {
        "name": name,
        "description": inspect.getdoc(func),
        "args": args,
        "type": _type_ref(hints.get("return", Any)),
        "isDeprecated": False,
        "deprecationReason": None,
    }


def _snake_case(name: str) -> str:
    """``createItem`` -> ``create_item``."""
    out = []
    for i, ch in enumerate(name):
        if ch.isupper() and i and not name[i - 1].isupper():
            out.append("_")
        out.append(ch.lower())
    return "".join(out)


def _project(value: Any, selection: List[Dict[str, Any]]) -> Any:
    """Trim a resolver's result to the fields the query selected.

    Dicts are read by key, other objects by attribute; lists are projected
    element by element. A leaf field (no sub-selection) is returned as is.
    """
    if not selection or value is None:
        return value
    if isinstance(value, (list, tuple)):
        return [_project(item, selection) for item in value]
    typename = None if isinstance(value, dict) else type(value).__name__
    if not isinstance(value, dict):
        # ORM models go through ``to_dict()`` so ``write_only`` fields stay hidden.
        try:
            from .orm import Model as _OrmModel
        except Exception:  # pragma: no cover - orm always importable
            _OrmModel = None
        if _OrmModel is not None and isinstance(value, _OrmModel):
            value = value.to_dict()
    out: Dict[str, Any] = {}
    for field in selection:
        name = field["name"]
        if name == "__typename":
            out[field["alias"]] = typename
            continue
        if name.startswith("_"):
            # Never expose private or dunder attributes (``__class__``,
            # ``__dict__``, ...) to a client-written query.
            child = None
        elif isinstance(value, dict):
            child = value.get(name)
        else:
            child = getattr(value, name, None)
            # Methods are not fields: calling arbitrary zero-argument methods
            # (``delete()``, ``close()``) on behalf of a query is unsafe.
            if callable(child):
                child = None
        out[field["alias"]] = _project(child, field["selection"])
    return out

def _extract_return_type(func: Callable) -> Optional[str]:
    """
    Extract the return type annotation from a function as a string.

    Args:
        func: The function to inspect.

    Returns:
        String representation of the return type, or None if not annotated.
    """
    try:
        hints = inspect.signature(func).return_annotation
        if hints is inspect.Parameter.empty:
            return None
        if isinstance(hints, type):
            return hints.__name__
        return str(hints)
    except (ValueError, TypeError):
        return None


def _extract_parameters(func: Callable) -> Dict[str, str]:
    """
    Extract parameter names and their type annotations from a function.

    Skips the first parameter (conventionally ``info`` in GraphQL resolvers)
    and any parameters named ``self`` or ``cls``.

    Args:
        func: The function to inspect.

    Returns:
        Dictionary mapping parameter names to their type annotation strings.
    """
    params: Dict[str, str] = {}
    try:
        sig = inspect.signature(func)
        skip_first = True
        for name, param in sig.parameters.items():
            if name in ("self", "cls"):
                continue
            # Skip the first non-self parameter (info)
            if skip_first:
                skip_first = False
                continue
            if param.annotation is not inspect.Parameter.empty:
                if isinstance(param.annotation, type):
                    params[name] = param.annotation.__name__
                else:
                    params[name] = str(param.annotation)
            else:
                params[name] = "Any"
    except (ValueError, TypeError):
        pass
    return params
