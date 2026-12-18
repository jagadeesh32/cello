---
title: Cello - Ultra-Fast Python Web Framework
description: Enterprise-grade, Rust-powered Python async web framework with C-level performance
tags:
  - Python
  - Web Framework
  - Rust
  - Async
  - Performance
  - REST API
  - HTTP
hide:
  - navigation
  - toc
---

<style>.md-typeset h1 { display: none; }</style>

<!-- ===== HERO SECTION ===== -->

# Cello Framework

<div class="hero-section" markdown>

<div class="hero-logo">
  <img src="logo.svg" alt="Cello Framework" style="height: 80px; width: auto; max-width: 100%;">
</div>

<div class="hero-title">🔥 Cello Framework 🚀</div>

<div class="hero-tagline">Ultra-Fast Python Web Framework</div>

<div class="hero-subtitle">Rust-powered performance meets Python simplicity</div>

[:material-rocket-launch: Get Started](getting-started/index.md){ .md-button .md-button--primary .md-button--lg }
[:material-github: GitHub](https://github.com/jagadeesh32/cello){ .md-button }
[:material-package-variant: PyPI](https://pypi.org/project/cello-framework/){ .md-button }

<div class="hero-badges">
  <code class="badge-version">v1.5.0</code>
  <code class="badge-tests">464 tests passing</code>
  <code class="badge-license">MIT License</code>
  <code class="badge-python">Python 3.12+</code>
</div>

</div>

---

<!-- ===== PERFORMANCE BANNER ===== -->

<div class="perf-banner" id="performance-banner">
  <div class="perf-number">135,000+ req/sec</div>
  <div class="perf-label">Release build &middot; 4 workers (5 processes) &middot; wrk (12 threads, 400 connections, 10s) &middot; 8-core WSL2 (client + server sharing cores)</div>

  <div class="perf-grid">
    <div class="perf-item">
      <div class="fw-name">🔥 Cello — GET /</div>
      <div class="fw-rps cello-rps">~138,000</div>
      <div class="fw-detail">avg 3.3–4.7ms</div>
    </div>
    <div class="perf-item">
      <div class="fw-name">🔥 Cello — GET /json</div>
      <div class="fw-rps cello-rps">~134,000</div>
      <div class="fw-detail">avg 3.3–3.8ms</div>
    </div>
  </div>
</div>

---

<!-- ===== WHY CELLO ===== -->

## :material-lightning-bolt: Why Cello?

<div class="grid cards" markdown>

-   :material-lightning-bolt:{ .lg .middle } **Blazing Fast**

    ---

    The entire hot path runs in **native Rust** -- SIMD JSON parsing, radix-tree routing, and middleware execution. Python only touches your business logic.

    [:octicons-arrow-right-24: Performance benchmarks](#performance-banner)

-   :material-shield-lock:{ .lg .middle } **Enterprise Security**

    ---

    Production-grade JWT authentication, RBAC guards, CSRF protection, rate limiting with sliding windows, and security headers with **constant-time comparison**.

    [:octicons-arrow-right-24: Security features](features/security/overview.md)

-   :material-access-point-network:{ .lg .middle } **Modern Protocols**

    ---

    First-class support for **HTTP/2**, **HTTP/3** (QUIC), **WebSocket**, and **Server-Sent Events** -- all powered by Rust's async runtime.

    [:octicons-arrow-right-24: Real-time features](features/realtime/websocket.md)

-   :material-puzzle:{ .lg .middle } **Developer Experience**

    ---

    Decorator-based **dependency injection**, modular **blueprints**, auto-generated **OpenAPI/Swagger** docs, and full **type hint** support.

    [:octicons-arrow-right-24: Quick start](getting-started/quickstart.md)

-   :material-graphql:{ .lg .middle } **API Protocols**

    ---

    Native **GraphQL** with subscriptions, **gRPC** with streaming, and message queue adapters for **Kafka**, **RabbitMQ**, and **SQS**.

    [:octicons-arrow-right-24: API protocols](enterprise/integration/graphql.md)

-   :material-source-branch:{ .lg .middle } **Advanced Patterns** :material-new-box:{ .lg }

    ---

    **Event Sourcing**, **CQRS**, and **Saga** orchestration built right into the framework. Enterprise architecture, zero boilerplate. _Stable in v1.0.1_.

    [:octicons-arrow-right-24: Event Sourcing](examples/enterprise/event-sourcing.md)

</div>

---

<!-- ===== QUICK START ===== -->

## :material-rocket-launch: Quick Start

=== ":material-download: Installation"

    ```bash
    # Install from PyPI
    pip install cello-framework

    # Or with optional dependencies
    pip install cello-framework[graphql,grpc,kafka]

    # Verify installation
    python -c "import cello; print(cello.__version__)"
    ```

=== ":material-hand-wave: Hello World"

    ```python
    from cello import App

    app = App()

    @app.get("/")
    def home(request):
        return {"message": "Hello, Cello!"}

    @app.get("/users/{id}")
    def get_user(request):
        user_id = request.params["id"]
        return {"id": user_id, "name": "Alice"}

    if __name__ == "__main__":
        app.run()
    # => Cello running at http://127.0.0.1:8000
    ```

=== ":material-api: REST API"

    ```python
    from cello import App, Response, Blueprint, RoleGuard

    app = App()
    api = Blueprint("api", url_prefix="/api/v1")

    admin_only = RoleGuard(["admin"])

    @api.get("/users")
    def list_users(request):
        return {"users": [{"id": 1, "name": "Alice"}]}

    @api.post("/users", guards=[admin_only])
    def create_user(request):
        data = request.json()
        return Response.json({"created": True, **data}, status=201)

    @api.get("/users/{id}")
    def get_user(request):
        return {"id": request.params["id"]}

    app.register_blueprint(api)

    if __name__ == "__main__":
        app.run(port=8000, workers=4)
    ```

=== ":material-source-branch: Event Sourcing"

    ```python
    from cello import App
    from cello.eventsourcing import EventStore, Event, AggregateRoot

    app = App()
    store = EventStore()

    class OrderCreated(Event):
        order_id: str
        customer: str
        total: float

    class Order(AggregateRoot):
        def create(self, customer: str, total: float):
            self.apply(OrderCreated(
                order_id=self.id,
                customer=customer,
                total=total
            ))

        def on_order_created(self, event: OrderCreated):
            self.customer = event.customer
            self.total = event.total

    @app.post("/orders")
    async def create_order(request):
        data = request.json()
        order = Order()
        order.create(data["customer"], data["total"])
        await store.save(order)
        return {"order_id": order.id, "status": "created"}
    ```

---

<!-- ===== ARCHITECTURE ===== -->

## :material-hammer-wrench: Architecture

```mermaid
graph LR
    A["<b>Request</b><br/>HTTP/1.1, HTTP/2, HTTP/3"] --> B["<b>Rust HTTP Engine</b><br/>Tokio + Hyper"]
    B --> C{"<b>Radix Router</b><br/>matchit O(log n)"}
    C --> D["<b>Middleware Chain</b><br/>Auth, CORS, Rate Limit"]
    D --> E["<b>Python Handler</b><br/>Your Business Logic"]
    E --> F["<b>Rust Response Builder</b><br/>SIMD JSON Serialization"]
    F --> G["<b>Response</b><br/>Zero-Copy Output"]

    style A fill:#FFF3E0,stroke:#E65100,color:#BF360C
    style B fill:#FFF3E0,stroke:#E65100,color:#BF360C
    style C fill:#FFF3E0,stroke:#E65100,color:#BF360C
    style D fill:#FFF3E0,stroke:#E65100,color:#BF360C
    style E fill:#E3F2FD,stroke:#1976D2,color:#0D47A1
    style F fill:#FFF3E0,stroke:#E65100,color:#BF360C
    style G fill:#FFF3E0,stroke:#E65100,color:#BF360C
```

<div class="arch-explain" markdown>

**Rust owns the hot path.** Every TCP connection, HTTP parse, route lookup, middleware check, and JSON serialization happens in native Rust. Python is invoked _only_ for your handler function -- then Rust takes over again to build and send the response. The result: **C-level throughput** with **Python-level simplicity**.

</div>

| Component | Technology | Why It Matters |
|-----------|------------|----------------|
| **HTTP Server** | Tokio + Hyper | Async I/O with zero Python overhead |
| **JSON Parsing** | simd-json | 10x faster than Python's `json` module |
| **Routing** | matchit (radix tree) | O(log n) lookup with compile-time optimization |
| **Middleware** | Pure Rust pipeline | No GIL contention, zero-copy data flow |
| **TLS** | rustls | Memory-safe TLS without OpenSSL |
| **WebSocket** | tokio-tungstenite | Native async WebSocket in Rust |

---

<!-- ===== FEATURE MATRIX ===== -->

## :material-chart-bar: Feature Highlights

Everything below is built in and runs on the Rust hot path:

| Capability | Status |
|------------|:------:|
| **135K+ requests/sec** (release build, 4 workers, wrk 12t/400c/10s, WSL2) | :material-check-circle: |
| **Async Native** | :material-check-circle: |
| **Rust Core** | :material-check-circle: |
| **SIMD JSON** | :material-check-circle: |
| **WebSocket** | :material-check-circle: |
| **HTTP/2** | :material-check-circle: |
| **HTTP/3 (QUIC)** | :material-check-circle: |
| **Server-Sent Events** | :material-check-circle: |
| **GraphQL** | :material-check-circle: |
| **gRPC** | :material-check-circle: |
| **Message Queues** | :material-check-circle: |
| **Dependency Injection** | :material-check-circle: |
| **RBAC Guards** | :material-check-circle: |
| **OpenAPI Auto-Gen** | :material-check-circle: |
| **Event Sourcing** | :material-check-circle: |
| **CQRS** | :material-check-circle: |
| **Saga Pattern** | :material-check-circle: |

---

<!-- ===== TECH STACK ===== -->

## :material-package-variant: Tech Stack

<div class="grid cards" markdown>

-   :material-language-rust:{ .lg .middle } **Rust Core**

    ---

    - **Tokio** -- async runtime
    - **Hyper** -- HTTP/1.1 & HTTP/2
    - **simd-json** -- hardware-accelerated JSON
    - **matchit** -- radix tree routing
    - **bumpalo** -- arena allocators

-   :material-language-python:{ .lg .middle } **Python API**

    ---

    - **PyO3** -- zero-overhead FFI
    - **abi3-py312** -- single binary for all versions
    - **Type hints** -- full IDE support
    - **Async/await** -- native coroutines
    - **Pydantic** -- optional validation

-   :material-shield-lock:{ .lg .middle } **Security**

    ---

    - **jsonwebtoken** -- JWT auth
    - **subtle** -- constant-time comparison
    - **rustls** -- memory-safe TLS
    - **hmac + sha2** -- hashing
    - **DashMap** -- lock-free concurrency

-   :material-server-network:{ .lg .middle } **Protocols**

    ---

    - **h2** -- HTTP/2 support
    - **quinn** -- HTTP/3 / QUIC
    - **tokio-tungstenite** -- WebSocket
    - **SSE** -- Server-Sent Events
    - **rustls** -- native HTTPS

-   :material-api:{ .lg .middle } **API & Messaging**

    ---

    - **async-graphql** -- GraphQL engine
    - **tonic** -- gRPC framework
    - **rdkafka** -- Apache Kafka
    - **lapin** -- RabbitMQ (AMQP)
    - **SQS** -- AWS message queue

</div>

---

<!-- ===== WHAT'S NEW ===== -->

## :material-creation: What's New in v1.5.0

<div class="whats-new-box" markdown>

!!! tip "v1.5.0 — Native Agents (preview)"

    Build LLM agents inside your Cello app: `Agent` + `@tool` turn your Python functions into tools a model can call. Provider calls, token streaming, retries and tool-argument validation run natively in Rust. Stream answers live over SSE with `agent.stream()`, keep conversations in memory, Redis or Postgres, protect tools with route guards and confirmation, and serve them to any MCP client with `app.enable_mcp()`.

    [:material-robot: Agents guide](features/ai/agents.md){ .md-button } [:material-tag: v1.5.0 Release Notes](releases/v1.5.0.md){ .md-button }

!!! tip "v1.4.1 — Security hardening"

    Every finding of the 1.4.0 architecture and security review is fixed: authentication and rate limits now cover `/health`, `/metrics`, `/graphql` and WebSocket upgrades; client IPs come from the socket unless you trust a proxy; sessions persist and rotate on login; the response cache never shares per-user data; production-safe error messages by default; WebSocket routes are served. Some defaults changed on purpose — read the list before upgrading.

    [:material-tag: v1.4.1 Release Notes](releases/v1.4.1.md){ .md-button }

!!! tip "v1.4.0 — The Native Core"

    One model declaration, compiled once in Rust, now drives the ORM, request validation, response serialization and OpenAPI — built around **Speed, Simplicity, Security**.

    - :material-speedometer: **Speed** — return a queryset (`return {"users": qs}`) and Cello builds the response JSON in Rust straight from Postgres rows: **19.7× faster** on a 200-row list, and single-row `get`/`create` are 4–5× faster (paired benchmark in the release notes). A rebuilt async bridge removes extra thread hops from every database and Redis call.

    - :material-shield-lock: **Security** — ORM identifier injection closed, `write_only`/`read_only` model fields, and Postgres TLS with libpq-style `sslmode` (`verify-full` recommended).

    - :material-check-decagram: **Simplicity** — `body=Model` is validated natively and documented in OpenAPI from the same model; Q objects, aggregates, `select_related`/`prefetch_related`, `bulk_create`/`bulk_update`; experimental `python -m cello migrate`.

    - :material-database: **Real Postgres types** — exact NUMERIC, arrays, intervals, datetime/UUID binding and a `DatabaseError` hierarchy (still `RuntimeError`).

    - :material-alert: **Deliberate breaks** — undeclared column names now raise `FieldError`, out-of-range integers raise instead of wrapping, and a few more; each is listed with its migration in the release notes.

    [:material-tag: Full Release Notes](releases/v1.4.0.md){ .md-button .md-button--primary }
    [:material-book-open-variant: ORM & Data Layer](data-layer.md){ .md-button }

</div>

---

<!-- ===== DOCUMENTATION SECTIONS ===== -->

## :material-book-open-variant: Documentation

<div class="grid cards" markdown>

-   :material-rocket-launch:{ .lg .middle } **Getting Started**

    ---

    Installation, quick start guide, your first application, project structure, and configuration.

    [:octicons-arrow-right-24: Get started](getting-started/index.md)

-   :material-feature-search:{ .lg .middle } **Features**

    ---

    Routing, middleware, security, real-time, dependency injection, templates, and file uploads.

    [:octicons-arrow-right-24: Explore features](features/index.md)

-   :material-school:{ .lg .middle } **Learn**

    ---

    Step-by-step tutorials for REST APIs, chat apps, auth systems, and microservices.

    [:octicons-arrow-right-24: Tutorials & guides](learn/index.md)

-   :material-book-open-page-variant:{ .lg .middle } **API Reference**

    ---

    Complete API documentation for App, Request, Response, Blueprint, Middleware, Guards, and Context.

    [:octicons-arrow-right-24: Reference docs](reference/index.md)

-   :material-code-tags:{ .lg .middle } **Examples**

    ---

    Ready-to-run examples from hello world to full-stack apps, microservices, and event sourcing.

    [:octicons-arrow-right-24: Browse examples](examples/index.md)

-   :material-office-building:{ .lg .middle } **Enterprise**

    ---

    OpenTelemetry, GraphQL, gRPC, message queues, Docker, Kubernetes, and service mesh deployment.

    [:octicons-arrow-right-24: Enterprise docs](enterprise/index.md)

</div>

---

<!-- ===== COMMUNITY ===== -->

## :material-handshake: Community & Contributing

We welcome contributions of all kinds. Whether it is a bug report, feature request, documentation improvement, or code contribution -- every bit helps.

<div class="grid cards" markdown>

-   :material-bug:{ .lg .middle } **Report Issues**

    ---

    Found a bug or have a feature request? Open an issue on GitHub and help us improve Cello.

    [:octicons-issue-opened-24: Open an Issue](https://github.com/jagadeesh32/cello/issues){ .md-button }

-   :material-source-pull:{ .lg .middle } **Submit Pull Requests**

    ---

    Want to contribute code? Check out the contributing guide, pick an issue, and submit a PR.

    [:octicons-git-pull-request-24: Contributing Guide](community/contributing.md){ .md-button }

-   :material-chat:{ .lg .middle } **Join the Community**

    ---

    Questions, ideas, or just want to chat? Join our Discord server and connect with other developers.

    [:material-discord: Join Discord](https://discord.gg/cello){ .md-button }

</div>

---

<!-- ===== FOOTER TAGLINE ===== -->

<div class="footer-tagline" markdown>

**Made with 🐍 Python and 🦀 Rust**

Designed for developers who refuse to compromise between performance and productivity.

<div class="star-btn" markdown>

[:material-star: Star on GitHub](https://github.com/jagadeesh32/cello){ .md-button .md-button--primary }
[:material-tag: Release Notes](releases/index.md){ .md-button }

</div>

</div>
