"""Regression tests for the fourth review pass — middleware findings.

Live-HTTP checks for fixes reachable from the Python API. Logic that is not
wired into `App` (static files, body limit, exception handlers, saga, CQRS,
event sourcing, mock Redis/DB, request IDs) is covered by `cargo test --lib`
in the corresponding `src/middleware/*.rs` files.
"""

import gzip
import threading
import time

import pytest

requests = pytest.importorskip("requests")

from cello import App, Response

_PORT = [24000]


def _next_port():
    _PORT[0] += 1
    return _PORT[0]


def _serve(app, ready_path="/__ping__"):
    port = _next_port()
    threading.Thread(target=lambda: app.run(host="127.0.0.1", port=port), daemon=True).start()
    base = f"http://127.0.0.1:{port}"
    deadline = time.time() + 10
    while time.time() < deadline:
        try:
            requests.get(base + ready_path, timeout=0.5)
            return base
        except Exception:
            time.sleep(0.05)
    raise RuntimeError("server never came up")


def _app():
    app = App()

    @app.get("/__ping__")
    def ping(request):
        return {"ok": True}

    return app


# ── H21: CORS ────────────────────────────────────────────────────────────────


def test_h21_disallowed_preflight_gets_no_cors_headers():
    app = _app()
    app.enable_cors(["https://good.example"])

    @app.post("/items")
    def create(request):
        return {"ok": True}

    base = _serve(app)
    bad = requests.options(
        base + "/items",
        headers={"Origin": "https://evil.example", "Access-Control-Request-Method": "POST"},
        timeout=3,
    )
    assert "Access-Control-Allow-Origin" not in bad.headers
    assert "Access-Control-Allow-Methods" not in bad.headers
    good = requests.options(
        base + "/items",
        headers={"Origin": "https://good.example", "Access-Control-Request-Method": "POST"},
        timeout=3,
    )
    assert good.headers.get("Access-Control-Allow-Origin") == "https://good.example"
    assert "Access-Control-Allow-Methods" in good.headers


def test_h21_star_in_origin_list_means_any():
    app = _app()
    app.enable_cors(["https://a.example", "*"])
    base = _serve(app)
    r = requests.get(base + "/__ping__", headers={"Origin": "https://z.example"}, timeout=3)
    assert r.headers.get("Access-Control-Allow-Origin") == "*"


# ── H20: CSRF allowed_origins also enforced with tokens ─────────────────────


def test_h20_csrf_allowed_origins_enforced_in_double_submit():
    app = _app()
    app.enable_csrf(cookie_name="csrf", allowed_origins=["https://app.example"])

    @app.post("/submit")
    def submit(request):
        return {"ok": True}

    base = _serve(app)
    token = "a" * 64

    def post(origin=None):
        headers = {"Cookie": f"csrf={token}", "X-CSRF-Token": token}
        if origin:
            headers["Origin"] = origin
        return requests.post(base + "/submit", headers=headers, timeout=3)

    assert post().status_code == 200  # non-browser client: token alone
    assert post("https://app.example").status_code == 200
    assert post("https://evil.example").status_code == 403
    assert post("null").status_code == 403


# ── M14: compression ─────────────────────────────────────────────────────────


def test_m14_compression_weakens_etag_and_skips_head():
    app = _app()
    app.enable_compression(min_size=0)

    @app.get("/big")
    def big(request):
        r = Response.text("x" * 4000)
        r.set_header("ETag", '"v1"')
        return r

    base = _serve(app)
    r = requests.get(base + "/big", headers={"Accept-Encoding": "gzip"}, timeout=3)
    assert r.headers.get("Content-Encoding") == "gzip"
    assert r.headers.get("ETag") == 'W/"v1"'
    h = requests.head(base + "/big", headers={"Accept-Encoding": "gzip"}, timeout=3)
    assert h.headers.get("Content-Encoding") is None


# ── M17: cache conditional HIT and stable ETag ──────────────────────────────


def test_m17_cache_hit_answers_conditional_request_with_304():
    app = _app()
    app.enable_caching(ttl=60)

    @app.get("/data")
    def data(request):
        return {"v": 1}

    base = _serve(app)
    first = requests.get(base + "/data", timeout=3)
    second = requests.get(base + "/data", timeout=3)
    assert second.headers.get("X-Cache") == "HIT"
    etag = second.headers["ETag"]
    assert first.headers.get("X-Cache") == "MISS"
    r = requests.get(base + "/data", headers={"If-None-Match": etag}, timeout=3)
    assert r.status_code == 304
    assert r.headers.get("ETag") == etag


def test_m17_cache_does_not_gzip_binary_hit():
    app = _app()
    app.enable_caching(ttl=60)

    @app.get("/bin")
    def binary(request):
        return Response.binary(bytes(range(256)) * 20, "image/png")

    base = _serve(app)
    requests.get(base + "/bin", timeout=3)
    hit = requests.get(base + "/bin", headers={"Accept-Encoding": "gzip"}, timeout=3)
    assert hit.headers.get("X-Cache") == "HIT"
    assert hit.headers.get("Content-Encoding") is None
    assert hit.content == bytes(range(256)) * 20


# ── M18: strict security headers use their nonce ────────────────────────────


def test_m18_strict_csp_never_sends_literal_placeholder():
    app = _app()
    app.enable_security_headers(True)

    @app.get("/page")
    def page(request):
        return {"ok": True}

    base = _serve(app)
    r = requests.get(base + "/page", timeout=3)
    csp = r.headers["Content-Security-Policy"]
    assert "{nonce}" not in csp
    assert "'nonce-" in csp
    # Early response (unrouted 404 skips `before`): placeholder dropped too.
    r = requests.get(base + "/nope", timeout=3)
    csp = r.headers.get("Content-Security-Policy", "")
    assert "{nonce}" not in csp


# ── M21: token bucket Retry-After follows the refill rate ───────────────────


def test_m21_token_bucket_retry_after_is_not_fixed_60():
    from cello import RateLimitConfig

    app = _app()
    app.enable_rate_limit(RateLimitConfig.token_bucket(capacity=1, refill_rate=1))

    @app.get("/limited")
    def limited(request):
        return {"ok": True}

    base = _serve(app)
    codes = [requests.get(base + "/limited", timeout=3) for _ in range(3)]
    over = [r for r in codes if r.status_code == 429]
    assert over, [r.status_code for r in codes]
    assert int(over[0].headers["Retry-After"]) <= 2


# ── H31: telemetry ignores malformed traceparent ────────────────────────────


def test_h31_telemetry_does_not_reflect_bad_traceparent():
    app = _app()
    app.enable_telemetry()

    @app.get("/t")
    def t(request):
        return {"ok": True}

    base = _serve(app)
    good = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
    r = requests.get(base + "/t", headers={"traceparent": good}, timeout=3)
    assert r.headers.get("X-Trace-ID") == "0af7651916cd43dd8448eb211c80319c"
    r = requests.get(base + "/t", headers={"traceparent": "00-<evil>-b7ad6b7169203331-01"}, timeout=3)
    tid = r.headers.get("X-Trace-ID", "")
    assert "<" not in tid and "evil" not in tid


# ── M15: Basic auth uses the digest comparison end-to-end ───────────────────


def test_m15_basic_auth_still_accepts_right_and_rejects_wrong():
    app = _app()

    @app.get("/secret")
    def secret(request):
        return {"ok": True}

    app.enable_basic_auth({"admin": "pw"})
    base = _serve(app, ready_path="/secret")
    assert requests.get(base + "/secret", auth=("admin", "pw"), timeout=3).status_code == 200
    r = requests.get(base + "/secret", auth=("admin", "pwx"), timeout=3)
    assert r.status_code == 401
    assert "Basic" in r.headers.get("WWW-Authenticate", "")
