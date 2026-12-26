"""dualnet: use Ethernet and Wi-Fi (or any internet connections) at the same time.

Runs a local HTTP + SOCKS5 proxy that spreads connections across every online
link and points Windows at it while it runs. Pure standard library.

    python dualnet.py [--port N] [--no-sysproxy] [off | setup]

    off    restore the Windows proxy setting (only needed after a crash)
    setup  keep Wi-Fi connected while Ethernet is plugged in (needs admin)
"""

import argparse
import asyncio
import ctypes
import ctypes.wintypes as wt
import ipaddress
import json
import logging
import os
import socket
import struct
import sys
import threading
import time
import winreg
from collections import deque
from pathlib import Path
from urllib.parse import urlsplit

log = logging.getLogger("dualnet")

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
iphlpapi = ctypes.WinDLL("iphlpapi")
wininet = ctypes.WinDLL("wininet", use_last_error=True)
shell32 = ctypes.WinDLL("shell32")

# ── Links ────────────────────────────────────────────────────────────────────

# Interface types that carry real internet traffic. VPN and tunnel adapters
# (Tailscale, OpenVPN, WireGuard) are virtual and ride on top of these.
PHYSICAL_TYPES = {
    6,  # Ethernet, also USB and Bluetooth tethering
    71,  # Wi-Fi
    23,  # PPP
    243,
    244,  # mobile broadband
}
IP_UNICAST_IF = 31
PROBE_TARGETS = ("1.1.1.1", "8.8.8.8", "9.9.9.9")


class SOCKET_ADDRESS(ctypes.Structure):
    _fields_ = [("lpSockaddr", ctypes.c_void_p), ("iSockaddrLength", ctypes.c_int)]


class ADDR_NODE(ctypes.Structure):  # shared head of unicast and gateway entries
    pass


ADDR_NODE._fields_ = [
    ("Length", wt.ULONG),
    ("Flags", wt.DWORD),
    ("Next", ctypes.POINTER(ADDR_NODE)),
    ("Address", SOCKET_ADDRESS),
]


class ADAPTER(ctypes.Structure):  # IP_ADAPTER_ADDRESSES_LH, up to FirstGatewayAddress
    pass


ADAPTER._fields_ = [
    ("Length", wt.ULONG),
    ("IfIndex", wt.DWORD),
    ("Next", ctypes.POINTER(ADAPTER)),
    ("AdapterName", ctypes.c_char_p),
    ("FirstUnicastAddress", ctypes.POINTER(ADDR_NODE)),
    ("FirstAnycastAddress", ctypes.c_void_p),
    ("FirstMulticastAddress", ctypes.c_void_p),
    ("FirstDnsServerAddress", ctypes.c_void_p),
    ("DnsSuffix", ctypes.c_wchar_p),
    ("Description", ctypes.c_wchar_p),
    ("FriendlyName", ctypes.c_wchar_p),
    ("PhysicalAddress", ctypes.c_ubyte * 8),
    ("PhysicalAddressLength", wt.ULONG),
    ("Flags", wt.ULONG),
    ("Mtu", wt.ULONG),
    ("IfType", wt.ULONG),
    ("OperStatus", ctypes.c_int),
    ("Ipv6IfIndex", wt.DWORD),
    ("ZoneIndices", wt.ULONG * 16),
    ("FirstPrefix", ctypes.c_void_p),
    ("TransmitLinkSpeed", ctypes.c_uint64),
    ("ReceiveLinkSpeed", ctypes.c_uint64),
    ("FirstWinsServerAddress", ctypes.c_void_p),
    ("FirstGatewayAddress", ctypes.POINTER(ADDR_NODE)),
]

iphlpapi.GetAdaptersAddresses.argtypes = [
    wt.ULONG,
    wt.ULONG,
    ctypes.c_void_p,
    ctypes.c_void_p,
    ctypes.POINTER(wt.ULONG),
]
iphlpapi.GetAdaptersAddresses.restype = wt.ULONG


def discover():
    """(name, ifindex, ipv4) of each adapter that is up, physical and has a default gateway."""
    flags = 0x80 | 0x02 | 0x04 | 0x08  # include gateways; skip anycast, multicast, DNS
    size = wt.ULONG(16 << 10)
    while True:
        buf = ctypes.create_string_buffer(size.value)
        r = iphlpapi.GetAdaptersAddresses(socket.AF_INET, flags, None, buf, ctypes.byref(size))
        if r == 0:
            break
        if r != 111:  # ERROR_BUFFER_OVERFLOW
            return []
    found = []
    a = ctypes.cast(buf, ctypes.POINTER(ADAPTER))
    while a:
        ad = a.contents
        if ad.OperStatus == 1 and ad.IfType in PHYSICAL_TYPES and ad.FirstGatewayAddress:
            u = ad.FirstUnicastAddress
            while u:
                sa = u.contents.Address
                raw = ctypes.string_at(sa.lpSockaddr, sa.iSockaddrLength)
                if struct.unpack_from("<H", raw)[0] == socket.AF_INET:
                    ip = socket.inet_ntoa(raw[4:8])
                    if not ip.startswith("169.254."):
                        found.append((ad.FriendlyName, ad.IfIndex, ip))
                        break
                u = u.contents.Next
        a = ad.Next
    return found


class Link:
    def __init__(self, name, index, ip):
        self.key = (name, index, ip)
        self.name, self.index, self.ip = name, index, ip
        self.online = self.checked = False
        self.active = self.sent = self.recv = 0

    async def connect(self, host, port, timeout):
        """TCP socket pinned to this link, so Windows routes it through its
        gateway whatever the interface metrics say."""
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.setsockopt(socket.IPPROTO_IP, IP_UNICAST_IF, struct.pack("!I", self.index))
            sock.bind((self.ip, 0))
            sock.setblocking(False)
            await asyncio.wait_for(
                asyncio.get_running_loop().sock_connect(sock, (host, port)), timeout
            )
            return sock
        except BaseException:
            sock.close()
            raise

    async def probe(self):
        for target in PROBE_TARGETS:
            try:
                (await self.connect(target, 443, 3)).close()
                return True
            except (TimeoutError, OSError):
                pass
        return False


CGNAT = ipaddress.ip_network("100.64.0.0/10")  # also Tailscale


def is_local(ip):
    a = ipaddress.ip_address(ip)
    return a.is_private or a.is_loopback or a.is_link_local or a in CGNAT


class Pool:
    """Spreads outgoing connections across every online link."""

    def __init__(self):
        self.links = []
        self.turn = 0
        self.tasks = set()

    def spawn(self, coro):
        t = asyncio.create_task(coro)
        self.tasks.add(t)
        t.add_done_callback(self.tasks.discard)

    async def check(self, link):
        link.online = await link.probe()
        link.checked = True

    def refresh(self):
        old = {link.key: link for link in self.links}
        links = []
        for f in discover():
            link = old.get(f)
            if link is None:
                link = Link(*f)
                self.spawn(self.check(link))
            links.append(link)
        self.links = sorted(links, key=lambda link: link.name)

    async def run(self):
        tick = 0
        while True:
            self.refresh()
            if tick % 5 == 4:
                for link in self.links:
                    self.spawn(self.check(link))
            tick += 1
            await asyncio.sleep(3)

    def pick(self, skip):
        """The online link with the fewest active connections, rotating ties."""
        cand = [link for link in self.links if link.online and link not in skip]
        if not cand:
            return None
        self.turn += 1
        k = self.turn % len(cand)
        return min(cand[k:] + cand[:k], key=lambda link: link.active)

    async def dial(self, host, port):
        """(link, reader, writer). Local, LAN, Tailscale and IPv6-only
        destinations use normal Windows routing (link is None)."""
        try:
            ips = [str(ipaddress.ip_address(host))]
        except ValueError:
            infos = await asyncio.get_running_loop().getaddrinfo(
                host, port, type=socket.SOCK_STREAM
            )
            ips = list(dict.fromkeys(str(i[4][0]) for i in infos))
        v4 = [ip for ip in ips if ":" not in ip]
        if v4 and not any(is_local(ip) for ip in v4):
            skip, err = set(), None
            while link := self.pick(skip):
                skip.add(link)
                for ip in v4[:2]:
                    try:
                        sock = await link.connect(ip, port, 8)
                        return (link, *await asyncio.open_connection(sock=sock, limit=1 << 18))
                    except (TimeoutError, OSError) as e:
                        err = e
                self.spawn(self.check(link))
            if err:
                raise err
        return (
            None,
            *await asyncio.wait_for(asyncio.open_connection(host, port, limit=1 << 18), 15),
        )


# ── Proxy ────────────────────────────────────────────────────────────────────


async def relay(reader, writer, link, attr, moved):
    while data := await reader.read(1 << 16):
        writer.write(data)
        moved[0] += len(data)
        if link:
            setattr(link, attr, getattr(link, attr) + len(data))
        await writer.drain()
    if writer.can_write_eof():
        writer.write_eof()


HALF_CLOSED_IDLE = 120  # seconds a connection may sit silent once one side is done


async def pipe(cr, cw, link, ur, uw):
    """Relay both ways until both sides finish or either one fails."""
    moved = [0]
    ways = {
        asyncio.create_task(relay(cr, uw, link, "sent", moved)),
        asyncio.create_task(relay(ur, cw, link, "recv", moved)),
    }
    if link:
        link.active += 1
    try:
        done, waiting = await asyncio.wait(ways, return_when=asyncio.FIRST_COMPLETED)
        while waiting and not any(t.exception() for t in done):
            before = moved[0]
            done, waiting = await asyncio.wait(waiting, timeout=HALF_CLOSED_IDLE)
            if waiting and moved[0] == before:
                break
    finally:
        if link:
            link.active -= 1
        for t in ways:
            t.cancel()
        await asyncio.gather(*ways, return_exceptions=True)
        for w in (cw, uw):
            w.close()


async def handle(cr, cw, pool):
    # asyncio only keeps weak references to tasks, so without this a quiet
    # connection can be garbage-collected while it waits for an answer.
    task = asyncio.current_task()
    pool.tasks.add(task)
    try:
        first = await cr.readexactly(1)
        if first == b"\x05":
            await handle_socks(cr, cw, pool)
        else:
            await handle_http(first, cr, cw, pool)
    except Exception:
        pass
    finally:
        pool.tasks.discard(task)
        cw.close()


async def handle_socks(cr, cw, pool):
    n = (await cr.readexactly(1))[0]
    await cr.readexactly(n)
    cw.write(b"\x05\x00")  # no authentication
    _, cmd, _, atyp = await cr.readexactly(4)

    def reply(code):
        cw.write(bytes([5, code, 0, 1, 0, 0, 0, 0, 0, 0]))

    if cmd != 1:  # CONNECT only
        return reply(7)
    if atyp == 1:
        host = socket.inet_ntoa(await cr.readexactly(4))
    elif atyp == 4:
        host = socket.inet_ntop(socket.AF_INET6, await cr.readexactly(16))
    elif atyp == 3:
        host = (await cr.readexactly((await cr.readexactly(1))[0])).decode()
    else:
        return reply(8)
    port = struct.unpack("!H", await cr.readexactly(2))[0]
    try:
        link, ur, uw = await pool.dial(host, port)
    except Exception:
        return reply(5)
    reply(0)
    await pipe(cr, cw, link, ur, uw)


def split_host(hostport, default_port):
    u = urlsplit("//" + hostport)
    return u.hostname, u.port or default_port


async def handle_http(first, cr, cw, pool):
    head = first + await cr.readuntil(b"\r\n\r\n")
    request_line, *headers = head[:-4].decode("latin-1").split("\r\n")
    method, target, version = request_line.split(" ", 2)

    if method == "CONNECT":
        host, port = split_host(target, 443)
        try:
            link, ur, uw = await pool.dial(host, port)
        except Exception:
            cw.write(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
            return
        cw.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        return await pipe(cr, cw, link, ur, uw)

    url = urlsplit(target)
    if not url.hostname:
        cw.write(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
        return
    try:
        link, ur, uw = await pool.dial(url.hostname, url.port or 80)
    except Exception:
        cw.write(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
        return
    # One request per upstream connection: the client's next request may be
    # for another host, so ask both ends to close after this one.
    upgrade = any(h.lower().startswith("upgrade:") for h in headers)
    drop = ("proxy-connection:", "proxy-authorization:", "keep-alive:") + (
        () if upgrade else ("connection:",)
    )
    kept = [h for h in headers if not h.lower().startswith(drop)]
    if not upgrade:
        kept.append("Connection: close")
    path = url.path or "/"
    if url.query:
        path += "?" + url.query
    uw.write(("\r\n".join([f"{method} {path} {version}", *kept]) + "\r\n\r\n").encode("latin-1"))
    await pipe(cr, cw, link, ur, uw)


# ── Windows proxy setting ────────────────────────────────────────────────────
# Through the WinINet per-connection API, so browsers and the Settings app
# pick up changes immediately.


class PC_OPTION(ctypes.Structure):
    _fields_ = [("dwOption", wt.DWORD), ("Value", ctypes.c_void_p)]  # DWORD or LPWSTR


class PC_LIST(ctypes.Structure):
    _fields_ = [
        ("dwSize", wt.DWORD),
        ("pszConnection", ctypes.c_wchar_p),
        ("dwOptionCount", wt.DWORD),
        ("dwOptionError", wt.DWORD),
        ("pOptions", ctypes.POINTER(PC_OPTION)),
    ]


wininet.InternetSetOptionW.argtypes = [ctypes.c_void_p, wt.DWORD, ctypes.c_void_p, wt.DWORD]
wininet.InternetQueryOptionW.argtypes = [
    ctypes.c_void_p,
    wt.DWORD,
    ctypes.c_void_p,
    ctypes.POINTER(wt.DWORD),
]
kernel32.GlobalFree.argtypes = [ctypes.c_void_p]

PER_CONNECTION, SETTINGS_CHANGED, REFRESH = 75, 39, 37
FIELDS = ("flags", "server", "bypass", "autoconfig")  # per-connection options 1..4
DIRECT, PROXY = 1, 2
BACKUP = Path(os.environ["LOCALAPPDATA"]) / "dualnet" / "proxy-backup.json"


def _options():
    opts = (PC_OPTION * 4)()
    for i in range(4):
        opts[i].dwOption = i + 1
    lst = PC_LIST(ctypes.sizeof(PC_LIST), None, 4, 0, opts)
    return opts, lst


def query_proxy():
    opts, lst = _options()
    size = wt.DWORD(lst.dwSize)
    if not wininet.InternetQueryOptionW(
        None, PER_CONNECTION, ctypes.byref(lst), ctypes.byref(size)
    ):
        raise ctypes.WinError(ctypes.get_last_error())
    state = {"flags": opts[0].Value or 0}
    for i, key in enumerate(FIELDS[1:], 1):
        p = opts[i].Value
        state[key] = ctypes.wstring_at(p) if p else ""
        if p:
            kernel32.GlobalFree(p)
    return state


def apply_proxy(state):
    opts, lst = _options()
    bufs = [ctypes.create_unicode_buffer(state.get(k) or "") for k in FIELDS[1:]]
    opts[0].Value = state["flags"]
    for i, b in enumerate(bufs, 1):
        opts[i].Value = ctypes.cast(b, ctypes.c_void_p).value
    if not wininet.InternetSetOptionW(None, PER_CONNECTION, ctypes.byref(lst), lst.dwSize):
        raise ctypes.WinError(ctypes.get_last_error())
    wininet.InternetSetOptionW(None, SETTINGS_CHANGED, None, 0)
    wininet.InternetSetOptionW(None, REFRESH, None, 0)


def enable_system_proxy(addr):
    # The user's own settings go to disk first, so they come back even after
    # a crash: the next run or `dualnet off` restores them.
    if not BACKUP.exists():
        current = query_proxy()
        if current["server"] == addr:  # left over without a backup
            current = {"flags": DIRECT}
        BACKUP.parent.mkdir(parents=True, exist_ok=True)
        BACKUP.write_text(json.dumps(current))
    apply_proxy(
        {
            "flags": DIRECT | PROXY,
            "server": addr,
            "bypass": "localhost;127.*;10.*;192.168.*;*.local;*.ts.net;<local>",
        }
    )


def restore_system_proxy():
    if BACKUP.exists():
        apply_proxy(json.loads(BACKUP.read_text()))
        BACKUP.unlink()


# ── Keep Wi-Fi connected ─────────────────────────────────────────────────────
# Windows drops Wi-Fi while Ethernet is connected unless this policy is 0.

WCM_KEY = r"SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy"
DECLINED = BACKUP.parent / "setup-declined"


def keep_wifi_connected():
    with winreg.CreateKeyEx(winreg.HKEY_LOCAL_MACHINE, WCM_KEY, 0, winreg.KEY_SET_VALUE) as k:
        winreg.SetValueEx(k, "fMinimizeConnections", 0, winreg.REG_DWORD, 0)


def wifi_policy_set():
    try:
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, WCM_KEY) as k:
            return winreg.QueryValueEx(k, "fMinimizeConnections")[0] == 0
    except OSError:
        return False


shell32.ShellExecuteW.argtypes = [
    wt.HWND,
    wt.LPCWSTR,
    wt.LPCWSTR,
    wt.LPCWSTR,
    wt.LPCWSTR,
    ctypes.c_int,
]
shell32.ShellExecuteW.restype = ctypes.c_void_p


def offer_wifi_setup():
    """Ask for admin once to apply the policy; a declined prompt is remembered."""
    if wifi_policy_set() or DECLINED.exists():
        return
    r = shell32.ShellExecuteW(
        None, "runas", sys.executable, f'"{Path(__file__).resolve()}" setup', None, 0
    )
    if (r or 0) <= 32:
        DECLINED.parent.mkdir(parents=True, exist_ok=True)
        DECLINED.touch()


# ── Status ───────────────────────────────────────────────────────────────────


def rate(n):
    if n >= 1 << 30:
        return f"{n / (1 << 30):.1f} GB/s"
    if n >= 1 << 20:
        return f"{n / (1 << 20):.1f} MB/s"
    if n >= 1 << 10:
        return f"{n / (1 << 10):.0f} KB/s"
    return f"{n} B/s"


async def status(pool, addr):
    out = kernel32.GetStdHandle(-11)
    mode = wt.DWORD()
    if kernel32.GetConsoleMode(out, ctypes.byref(mode)):
        kernel32.SetConsoleMode(out, mode.value | 0x4)  # ANSI escapes
    prev = {}
    while True:
        await asyncio.sleep(1)
        links = pool.links
        sys.stdout.write("\x1b[H\x1b[2J" + render(addr, links, prev))
        sys.stdout.flush()
        prev = {link: (link.recv, link.sent) for link in links}


def render(addr, links, prev):
    """One status frame. prev maps link -> (recv, sent) one second ago."""
    w = max([4, *(len(link.name) for link in links)])
    cols = f"  {{:<{w}}}  {{:<15}}  {{:<8}}  {{:>5}}  {{:>11}}  {{:>11}}"
    lines = [f"dualnet  {addr}", "", cols.format("LINK", "IP", "STATUS", "CONNS", "DOWN", "UP")]
    conns = down_all = up_all = 0
    for link in links:
        r0, s0 = prev.get(link, (link.recv, link.sent))
        down, up = link.recv - r0, link.sent - s0
        state = ("online" if link.online else "offline") if link.checked else "checking"
        lines.append(cols.format(link.name, link.ip, state, link.active, rate(down), rate(up)))
        conns, down_all, up_all = conns + link.active, down_all + down, up_all + up
    if not links:
        lines.append("  no internet connection found")
    elif len(links) > 1:
        lines += ["", cols.format("TOTAL", "", "", conns, rate(down_all), rate(up_all))]
    return "\n".join(lines) + "\n"


# ── Main ─────────────────────────────────────────────────────────────────────

CTRL_HANDLER = ctypes.WINFUNCTYPE(wt.BOOL, wt.DWORD)


CRASH_LIMIT, CRASH_WINDOW = 5, 10  # crashes within this many seconds
LISTEN_CHECK = 1  # seconds


class Engine:
    """The proxy on a background event loop, switchable on and off from any
    thread. Link discovery runs from creation, so links show while off.

    Windows sends everything to the proxy while it is on, so it must never be
    dead and still count as on: it recovers from crashes on the same address,
    and gives the Windows setting back when it can't."""

    def __init__(self, port=8080, system_proxy=True):
        self.port, self.system_proxy = port, system_proxy
        self.pool = Pool()
        self.server = None
        self.bound = port  # the real port once on, when port is 0
        self.loop = asyncio.new_event_loop()
        threading.Thread(target=self._run, daemon=True, name="dualnet").start()
        self._call(self._discover())

    def _run(self):
        crashes = deque(maxlen=CRASH_LIMIT)
        while True:
            try:
                return self.loop.run_forever()
            except Exception:
                # asyncio can raise out of the loop itself, for example when a
                # connection is cancelled while its result arrives. The loop is
                # still intact, so running it again keeps open connections.
                log.exception("proxy crashed, resuming")
            crashes.append(time.monotonic())
            if len(crashes) == CRASH_LIMIT and crashes[-1] - crashes[0] < CRASH_WINDOW:
                self._give_up()
                crashes.clear()
                time.sleep(LISTEN_CHECK)

    def _give_up(self):
        log.error("proxy keeps failing, switching off")
        if self.server:
            self.server.close()
            self.server = None
        if self.system_proxy:
            restore_system_proxy()

    async def _keep_listening(self):
        """asyncio closes the listening socket for good when one accept fails."""
        while True:
            await asyncio.sleep(LISTEN_CHECK)
            if self.server and self.server.sockets[0].fileno() == -1:
                log.error("proxy stopped listening, reopening")
                try:
                    server = await self._listen(self.bound)
                except OSError:
                    log.exception("reopening failed")
                    self._give_up()
                    continue
                if self.server:
                    self.server = server
                else:  # switched off meanwhile
                    server.close()

    async def _listen(self, port):
        return await asyncio.start_server(
            lambda r, w: handle(r, w, self.pool), "127.0.0.1", port, limit=1 << 18
        )

    def _call(self, coro):
        return asyncio.run_coroutine_threadsafe(coro, self.loop).result(15)

    async def _discover(self):
        self.pool.spawn(self.pool.run())
        self.pool.spawn(self._keep_listening())

    @property
    def on(self):
        return self.server is not None

    @property
    def addr(self):
        return f"127.0.0.1:{self.bound if self.server else self.port}"

    def start(self):
        """Raises OSError when the port is taken."""
        self._call(self._start())

    def stop(self):
        self._call(self._stop())

    async def _start(self):
        if self.server:
            return
        self.server = await self._listen(self.port)
        self.bound = self.server.sockets[0].getsockname()[1]
        if self.system_proxy:
            enable_system_proxy(self.addr)
            asyncio.get_running_loop().run_in_executor(None, offer_wifi_setup)

    async def _stop(self):
        if self.server:
            self.server.close()
            self.server = None
        if self.system_proxy:
            restore_system_proxy()


def main():
    ap = argparse.ArgumentParser(prog="dualnet")
    ap.add_argument("command", nargs="?", choices=["off", "setup"])
    ap.add_argument("--port", type=int, default=8080)
    ap.add_argument(
        "--no-sysproxy", action="store_true", help="leave the Windows proxy setting alone"
    )
    args = ap.parse_args()

    if args.command == "off":
        return restore_system_proxy()
    if args.command == "setup":
        return keep_wifi_connected()

    system_proxy = not args.no_sysproxy
    if system_proxy:
        # Ctrl+C, Ctrl+Break, closing the window, logoff, shutdown.
        def on_exit(_event):
            restore_system_proxy()
            os._exit(0)

        global _handler
        _handler = CTRL_HANDLER(on_exit)
        kernel32.SetConsoleCtrlHandler(_handler, True)
    engine = Engine(args.port, system_proxy)
    try:
        engine.start()
    except OSError as e:
        sys.exit(f"dualnet: {e}")
    asyncio.run_coroutine_threadsafe(status(engine.pool, engine.addr), engine.loop)
    try:
        while True:
            time.sleep(3600)
    except KeyboardInterrupt:
        pass
    finally:
        engine.stop()


if __name__ == "__main__":
    main()
