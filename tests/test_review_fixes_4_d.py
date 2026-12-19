"""Regression tests for the fourth review pass (core server / Rust runtime).

Most fixes in this pass are pinned by Rust unit tests (`cargo test --lib`):
multipart parsing, header sanitising, content negotiation, XML, MiniJinja
escaping, DI overrides, Postgres value decoding, proxies, timeouts. These
tests cover what needs a live server.
"""

import base64
import os
import socket
import threading
import time

import pytest

requests = pytest.importorskip("requests")

from cello import App, Response

_PORT = [27000]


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


# ── H12: app guards protect /metrics, health checks stay open ──────────────


def test_h12_app_guards_cover_metrics_but_not_health():
    app = _app()
    app.enable_prometheus()
    app.enable_health_checks()
    app.add_guard(
        lambda request: request.path == "/__ping__"
        or request.get_header("x-role") == "admin"
    )
    base = _serve(app)
    assert requests.get(base + "/metrics", timeout=3).status_code == 403
    r = requests.get(base + "/metrics", headers={"X-Role": "admin"}, timeout=3)
    assert r.status_code == 200
    # Liveness probes carry no credentials and must keep working.
    assert requests.get(base + "/health/live", timeout=3).status_code == 200
    # A genuine miss is still a 404, not a guard rejection.
    assert requests.get(base + "/nope", timeout=3).status_code == 404


# ── M2: a handler timeout cancels the coroutine ─────────────────────────────


def test_m2_timed_out_coroutine_is_cancelled():
    from cello import TimeoutConfig

    state = {"cancelled": False, "finished": False}
    app = _app()
    app.set_timeouts(TimeoutConfig(handler=1))

    @app.get("/slow")
    async def slow(request):
        import asyncio

        try:
            await asyncio.sleep(3)
            state["finished"] = True
        except asyncio.CancelledError:
            state["cancelled"] = True
            raise
        return {"ok": True}

    base = _serve(app)
    assert requests.get(base + "/slow", timeout=5).status_code == 504
    deadline = time.time() + 3
    while time.time() < deadline and not state["cancelled"]:
        time.sleep(0.05)
    assert state["cancelled"] and not state["finished"]


# ── M8: async detection is per call, not cached per handler ─────────────────


def test_m8_sync_wrapper_returning_a_coroutine_sometimes():
    app = _app()

    async def inner():
        return {"from": "coroutine"}

    @app.get("/mixed")
    def mixed(request):
        if request.query.get("coro"):
            return inner()
        return {"from": "dict"}

    base = _serve(app)
    assert requests.get(base + "/mixed", timeout=3).json() == {"from": "dict"}
    assert requests.get(base + "/mixed?coro=1", timeout=3).json() == {"from": "coroutine"}
    assert requests.get(base + "/mixed", timeout=3).json() == {"from": "dict"}


# ── H6: streamed bodies keep working with the request guard attached ────────


def test_h6_streamed_channel_and_file_bodies(tmp_path):
    big = tmp_path / "big.bin"
    big.write_bytes(os.urandom(2 * 1024 * 1024 + 7))
    app = _app()

    @app.get("/file")
    def file(request):
        return Response.sendfile(str(big))

    @app.get("/chan")
    async def chan(request):
        import asyncio

        response, writer = Response.stream_channel("text/plain")

        async def produce():
            try:
                for i in range(3):
                    await writer.send(f"{i}\n")
                    await asyncio.sleep(0.05)
            finally:
                writer.close()

        asyncio.get_running_loop().create_task(produce())
        return response

    base = _serve(app)
    r = requests.get(base + "/file", timeout=10)
    assert r.status_code == 200 and r.content == big.read_bytes()
    r = requests.get(base + "/chan", timeout=10)
    assert r.text == "0\n1\n2\n"
    # The connection is still usable afterwards (guard released, no stall).
    assert requests.get(base + "/__ping__", timeout=3).status_code == 200


# ── H18 / M7: header sanitising and case-insensitive set_header ─────────────


def test_h18_redirect_and_download_name_are_sanitised(tmp_path):
    f = tmp_path / "a.txt"
    f.write_text("x")
    app = _app()

    @app.get("/redir")
    def redir(request):
        return Response.redirect("/next\r\nSet-Cookie: evil=1")

    @app.get("/dl")
    def dl(request):
        return Response.file(str(f), filename='a"; x=".txt')

    @app.get("/ct")
    def ct(request):
        r = Response.text("hi")
        r.set_header("content-type", "application/json")
        return r

    base = _serve(app)
    r = requests.get(base + "/redir", allow_redirects=False, timeout=3)
    assert r.status_code == 302
    assert "evil" not in r.cookies
    assert r.headers["Location"] == "/nextSet-Cookie: evil=1"
    r = requests.get(base + "/dl", timeout=3)
    assert r.headers["Content-Disposition"] == 'attachment; filename="a\\"; x=\\".txt"'
    r = requests.get(base + "/ct", timeout=3)
    assert r.headers["Content-Type"] == "application/json"
    assert "," not in r.headers["Content-Type"]  # one header, not two joined


# ── M5: WebSocket {param} routes and timeout validation ─────────────────────


def _ws_open(base, path):
    port = int(base.rsplit(":", 1)[1])
    s = socket.create_connection(("127.0.0.1", port))
    s.settimeout(5)
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall(
        (
            f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
            f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        ).encode()
    )
    resp = b""
    while b"\r\n\r\n" not in resp:
        chunk = s.recv(1)
        if not chunk:
            break
        resp += chunk
    return s, resp


def _ws_read_text(sock):
    hdr = sock.recv(2)
    n = hdr[1] & 0x7F
    data = b""
    while len(data) < n:
        data += sock.recv(n - len(data))
    return data.decode()


def test_m5_websocket_path_params_and_negative_timeout():
    app = _app()

    @app.websocket("/ws/{room}")
    def room(ws):
        try:
            ws.recv(timeout=-1)
            err = "none"
        except ValueError:
            err = "ValueError"
        ws.send_text(f"{ws.request.params.get('room')}:{err}")
        ws.close()

    base = _serve(app)
    s, resp = _ws_open(base, "/ws/lobby")
    try:
        assert b" 101 " in resp.split(b"\r\n", 1)[0], resp
        assert _ws_read_text(s) == "lobby:ValueError"
    finally:
        s.close()


# ── M7: Request(headers=...) with mixed-case names ──────────────────────────


def test_m7_request_constructor_content_type():
    from cello import Request

    r = Request("POST", "/", headers={"Content-Type": "application/json"}, body=b"{}")
    assert r.content_type() == "application/json"
    assert r.get_header("content-type") == "application/json"
