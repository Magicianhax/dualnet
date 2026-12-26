import asyncio
import gc
import struct
import threading
from typing import Any

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import dualnet
import gui
import winui


@settings(max_examples=200)
@given(st.ip_addresses(v=4), st.integers(1, 65535))
def test_split_host_ipv4(ip, port):
    assert dualnet.split_host(f"{ip}:{port}", 443) == (str(ip), port)
    assert dualnet.split_host(str(ip), 443) == (str(ip), 443)


def test_split_host_names_and_ipv6():
    assert dualnet.split_host("example.com:8443", 443) == ("example.com", 8443)
    assert dualnet.split_host("example.com", 443) == ("example.com", 443)
    assert dualnet.split_host("[2606:4700::1]:443", 80) == ("2606:4700::1", 443)


@settings(max_examples=200)
@given(st.ip_addresses(network="100.64.0.0/10"))
def test_cgnat_and_tailscale_are_local(ip):
    assert dualnet.is_local(str(ip))


def test_is_local():
    for ip in ("127.0.0.1", "10.1.2.3", "192.168.1.1", "172.20.0.1", "169.254.1.1"):
        assert dualnet.is_local(ip)
    for ip in ("1.1.1.1", "8.8.8.8", "100.63.255.255", "100.128.0.0"):
        assert not dualnet.is_local(ip)


@settings(max_examples=200)
@given(st.integers(0, 100 << 30))
def test_rate_is_short_and_labelled(n):
    s = dualnet.rate(n)
    assert s.endswith("/s") and len(s) <= 11


def test_pick_prefers_least_busy_online_link():
    pool = dualnet.Pool()
    a, b, c = (dualnet.Link(n, i, f"192.0.2.{i}") for i, n in enumerate("abc", 1))
    a.online = b.online = True
    a.active, b.active = 5, 1
    pool.links = [a, b, c]
    assert pool.pick(set()) is b
    assert pool.pick({b}) is a
    assert pool.pick({a, b}) is None  # c is offline


# End to end through the proxy to a local echo server. Local destinations
# bypass link pinning, so this needs no network.


async def _echo_server():
    async def echo(r, w):
        while data := await r.read(1024):
            w.write(data)
            await w.drain()
        w.close()

    server = await asyncio.start_server(echo, "127.0.0.1", 0)
    return server, server.sockets[0].getsockname()[1]


async def _proxy():
    pool = dualnet.Pool()
    server = await asyncio.start_server(lambda r, w: dualnet.handle(r, w, pool), "127.0.0.1", 0)
    return server, server.sockets[0].getsockname()[1]


async def test_http_connect_tunnel():
    echo, echo_port = await _echo_server()
    proxy, proxy_port = await _proxy()
    async with echo, proxy:
        r, w = await asyncio.open_connection("127.0.0.1", proxy_port)
        w.write(f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\nHost: x\r\n\r\n".encode())
        assert (await r.readuntil(b"\r\n\r\n")).startswith(b"HTTP/1.1 200")
        w.write(b"ping")
        assert await r.readexactly(4) == b"ping"
        w.close()


async def test_socks5_domain_connect():
    echo, echo_port = await _echo_server()
    proxy, proxy_port = await _proxy()
    async with echo, proxy:
        r, w = await asyncio.open_connection("127.0.0.1", proxy_port)
        w.write(b"\x05\x01\x00")
        assert await r.readexactly(2) == b"\x05\x00"
        name = b"localhost"
        w.write(b"\x05\x01\x00\x03" + bytes([len(name)]) + name + struct.pack("!H", echo_port))
        assert (await r.readexactly(10))[1] == 0
        w.write(b"pong")
        assert await r.readexactly(4) == b"pong"
        w.close()


async def test_plain_http_is_rewritten_to_origin_form():
    seen = asyncio.get_running_loop().create_future()

    async def origin(r, w):
        seen.set_result(await r.readuntil(b"\r\n\r\n"))
        w.write(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
        await w.drain()
        w.close()

    server = await asyncio.start_server(origin, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    proxy, proxy_port = await _proxy()
    async with server, proxy:
        r, w = await asyncio.open_connection("127.0.0.1", proxy_port)
        w.write(
            f"GET http://127.0.0.1:{port}/a?b=1 HTTP/1.1\r\nHost: x\r\n"
            "Proxy-Connection: keep-alive\r\n\r\n".encode()
        )
        assert (await r.read()).endswith(b"ok")
        head = (await seen).decode()
        assert head.startswith("GET /a?b=1 HTTP/1.1\r\n")
        assert "Proxy-Connection" not in head and "Connection: close" in head
        w.close()


async def _half_closed_client(origin):
    """A client that sends a request, half-closes, and waits for the answer."""
    server = await asyncio.start_server(origin, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    proxy, proxy_port = await _proxy()
    r, w = await asyncio.open_connection("127.0.0.1", proxy_port)
    w.write(f"CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n".encode())
    await r.readuntil(b"\r\n\r\n")
    w.write(b"ask")
    w.write_eof()
    return server, proxy, r, w


async def test_half_closed_connection_survives_garbage_collection():
    asked, answer = asyncio.Event(), asyncio.Event()

    async def origin(r, w):
        assert await r.read() == b"ask"
        asked.set()
        await answer.wait()
        w.write(b"answer")
        await w.drain()
        w.close()

    server, proxy, r, w = await _half_closed_client(origin)
    await asked.wait()
    gc.collect()
    answer.set()
    assert await asyncio.wait_for(r.read(), 5) == b"answer"
    for thing in (w, server, proxy):
        thing.close()


async def test_silent_server_is_dropped_after_client_leaves(monkeypatch):
    monkeypatch.setattr(dualnet, "HALF_CLOSED_IDLE", 0.05)
    gone = asyncio.Event()

    async def origin(r, w):
        await r.read()  # client is done; never answer
        await gone.wait()
        w.close()

    server, proxy, r, w = await _half_closed_client(origin)
    assert await asyncio.wait_for(r.read(), 5) == b""
    gone.set()
    for thing in (w, server, proxy):
        thing.close()


def test_render_shows_rates_and_total():
    a, b = dualnet.Link("Ethernet", 1, "192.0.2.1"), dualnet.Link("Wi-Fi", 2, "192.0.2.2")
    for link in (a, b):
        link.online = link.checked = True
        link.active = 3
    a.recv, b.recv = 3 << 20, 1 << 20
    frame = dualnet.render("127.0.0.1:8080", [a, b], {a: (0, 0), b: (0, 0)})
    assert "3.0 MB/s" in frame and "1.0 MB/s" in frame
    total = frame.splitlines()[-1]
    assert total.split()[:2] == ["TOTAL", "6"] and "4.0 MB/s" in total


def test_render_without_links():
    assert "no internet connection found" in dualnet.render("127.0.0.1:8080", [], {})


# ── Desktop app pieces ───────────────────────────────────────────────────────


def test_ico_header_and_entries():
    data = winui.ico_bytes(winui.BARS_ON, sizes=(16, 32))
    _, kind, count = struct.unpack_from("<HHH", data)
    assert (kind, count) == (1, 2)
    for k, size in enumerate((16, 32)):
        w, h, _, _, planes, bpp, length, offset = struct.unpack_from("<BBBBHHII", data, 6 + 16 * k)
        assert (w, h, planes, bpp) == (size, size, 1, 32)
        assert offset + length <= len(data)
        assert struct.unpack_from("<Ii", data, offset) == (40, size)


def test_icon_corners_are_transparent_and_centre_is_opaque():
    rows = winui.icon_pixels(16, winui.BARS_ON)
    assert rows[0][0][3] == 0
    assert rows[8][8][3] == 255


@settings(max_examples=200)
@given(st.integers(0, 900 << 20))
def test_graph_ceiling_covers_peak_with_headroom(peak):
    top = gui.ceiling(peak)
    assert top in gui.CEILINGS and top >= peak


def test_idle_link_draws_nothing_on_the_graph():
    assert gui.runs([0, 0, 0]) == []
    assert gui.runs([0, 0, 5, 6, 0, 0, 0, 7]) == [(1, 4), (6, 7)]
    assert gui.runs([1, 2, 3]) == [(0, 2)]


def test_blend():
    assert gui.blend("#000000", "#ffffff", 0) == "#000000"
    assert gui.blend("#000000", "#ffffff", 1) == "#ffffff"
    assert gui.blend("#ff0000", "#0000ff", 0.5) == "#800080"


def test_autostart_runs_windowless_python_into_the_tray():
    cmd = winui.autostart_command(gui.LAUNCHER)
    assert "pythonw.exe" in cmd and cmd.endswith('dualnet-app.pyw" --tray')


def test_engine_switches_on_and_off():
    engine = dualnet.Engine(port=0, system_proxy=False)
    engine.start()
    assert engine.on and not engine.addr.endswith(":0")
    engine.stop()
    assert not engine.on


# ── Crash recovery ───────────────────────────────────────────────────────────


@pytest.fixture
def windows_proxy(monkeypatch):
    """Stands in for the real Windows setting: the address in use, or None."""
    state = {"addr": None}
    monkeypatch.setattr(dualnet, "enable_system_proxy", lambda addr: state.update(addr=addr))
    monkeypatch.setattr(dualnet, "restore_system_proxy", lambda: state.update(addr=None))
    monkeypatch.setattr(dualnet, "offer_wifi_setup", lambda: None)
    monkeypatch.setattr(dualnet, "LISTEN_CHECK", 0.05)
    return state


def _fail_times(monkeypatch, loop: Any, name, times, error):
    """Makes the loop's next socket calls raise. The event is set at the last."""
    target = loop._proactor
    real, left, done = getattr(target, name), iter(range(times)), threading.Event()

    def flaky(*args):
        turn = next(left, None)
        if turn is None:
            return real(*args)
        if turn == times - 1:
            done.set()
        raise error

    monkeypatch.setattr(target, name, flaky)
    return done


async def _tunnel(engine, echo_port):
    host, port = engine.addr.split(":")
    r, w = await asyncio.open_connection(host, int(port))
    w.write(f"CONNECT 127.0.0.1:{echo_port} HTTP/1.1\r\n\r\n".encode())
    assert (await r.readuntil(b"\r\n\r\n")).startswith(b"HTTP/1.1 200")
    return r, w


async def _echoes(r, w):
    w.write(b"ping")
    return await asyncio.wait_for(r.readexactly(4), 5) == b"ping"


async def _until(condition):
    async with asyncio.timeout(10):
        while not condition():
            await asyncio.sleep(0.02)


async def test_crash_keeps_the_address_and_open_connections(windows_proxy, monkeypatch):
    echo, echo_port = await _echo_server()
    engine = dualnet.Engine(port=0)
    engine.start()
    addr = engine.addr
    r, w = await _tunnel(engine, echo_port)
    crashed = _fail_times(
        monkeypatch, engine.loop, "select", 1, asyncio.InvalidStateError("invalid state")
    )
    engine.loop.call_soon_threadsafe(lambda: None)
    await _until(crashed.is_set)
    assert await _echoes(r, w)
    r2, w2 = await _tunnel(engine, echo_port)
    assert await _echoes(r2, w2)
    assert engine.on and engine.addr == windows_proxy["addr"] == addr
    engine.stop()
    for thing in (w, w2, echo):
        thing.close()


async def test_failed_accept_reopens_the_same_address(windows_proxy, monkeypatch):
    echo, echo_port = await _echo_server()
    engine = dualnet.Engine(port=0)
    engine.start()
    addr, first = engine.addr, engine.server
    failed = _fail_times(monkeypatch, engine.loop, "accept", 1, OSError(64, "network name is gone"))
    r, w = await _tunnel(engine, echo_port)
    await _until(failed.is_set)
    await _until(lambda: engine.server is not first)
    r2, w2 = await _tunnel(engine, echo_port)
    assert await _echoes(r2, w2)
    assert await _echoes(r, w)
    assert engine.addr == windows_proxy["addr"] == addr
    engine.stop()
    for thing in (w, w2, echo):
        thing.close()


async def test_repeated_crashes_give_the_windows_setting_back(windows_proxy, monkeypatch):
    echo, echo_port = await _echo_server()
    engine = dualnet.Engine(port=0)
    engine.start()
    assert windows_proxy["addr"] == engine.addr
    _fail_times(monkeypatch, engine.loop, "select", dualnet.CRASH_LIMIT, RuntimeError("broken"))
    engine.loop.call_soon_threadsafe(lambda: None)
    await _until(lambda: not engine.on)
    await _until(lambda: windows_proxy["addr"] is None)
    engine.start()  # and it can be switched on again
    r, w = await _tunnel(engine, echo_port)
    assert await _echoes(r, w)
    engine.stop()
    for thing in (w, echo):
        thing.close()
