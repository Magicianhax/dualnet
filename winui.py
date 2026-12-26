"""Windows pieces for the desktop app: icon files, tray icon, theme, autostart,
single instance. Plain ctypes, so it runs on the signed python.org build."""

import contextlib
import ctypes
import ctypes.wintypes as wt
import struct
import sys
import winreg
from collections.abc import Callable
from pathlib import Path

user32 = ctypes.WinDLL("user32", use_last_error=True)
shell32 = ctypes.WinDLL("shell32", use_last_error=True)
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
dwmapi = ctypes.WinDLL("dwmapi")

LRESULT = ctypes.c_ssize_t
WNDPROC = ctypes.WINFUNCTYPE(LRESULT, wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM)

# ── Icon files ───────────────────────────────────────────────────────────────

ICON_SIZES = (16, 20, 24, 32, 40, 48, 64)
TILE = (0x23, 0x23, 0x23)
BARS_ON = ((0x33, 0x8C, 0xED), (0xE7, 0x66, 0x24))  # the app's series 1 and 2
BARS_OFF = ((0x8A, 0x8A, 0x8A), (0x8A, 0x8A, 0x8A))


def _in_round_rect(x, y, x0, y0, x1, y1, r):
    dx = max(x0 + r - x, 0.0, x - (x1 - r))
    dy = max(y0 + r - y, 0.0, y - (y1 - r))
    return dx * dx + dy * dy <= r * r


def icon_pixels(size, bars):
    """RGBA rows: a dark rounded tile with two bars, supersampled 4x4."""
    shapes = [
        ((0.0, 0.0, 1.0, 1.0, 0.22), TILE),
        ((0.22, 0.34, 0.46, 0.8, 0.12), bars[0]),
        ((0.54, 0.2, 0.78, 0.8, 0.12), bars[1]),
    ]
    n = 4
    rows = []
    for py in range(size):
        row = []
        for px in range(size):
            r = g = b = a = 0.0
            for sy in range(n):
                for sx in range(n):
                    x, y = (px + (sx + 0.5) / n) / size, (py + (sy + 0.5) / n) / size
                    color = None
                    for box, c in shapes:
                        if _in_round_rect(x, y, *box):
                            color = c
                    if color:
                        r, g, b, a = r + color[0], g + color[1], b + color[2], a + 1
            k = n * n
            row.append(
                (
                    round(r / a) if a else 0,
                    round(g / a) if a else 0,
                    round(b / a) if a else 0,
                    round(255 * a / k),
                )
            )
        rows.append(row)
    return rows


def ico_bytes(bars, sizes=ICON_SIZES):
    """An .ico with 32-bit BMP entries (Tk and LoadImage both read these)."""
    images = []
    for s in sizes:
        rows = icon_pixels(s, bars)
        header = struct.pack("<IiiHHIIiiII", 40, s, s * 2, 1, 32, 0, 0, 0, 0, 0, 0)
        pixels = b"".join(bytes((b, g, r, a)) for row in reversed(rows) for r, g, b, a in row)
        mask = bytes(((s + 31) // 32) * 4 * s)
        images.append(header + pixels + mask)
    out = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    for s, img in zip(sizes, images, strict=True):
        out += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(img), offset)
        offset += len(img)
    return out + b"".join(images)


def ensure_icons(folder: Path):
    """(on.ico, off.ico), drawn once."""
    folder.mkdir(parents=True, exist_ok=True)
    paths = folder / "on.ico", folder / "off.ico"
    for path, bars in zip(paths, (BARS_ON, BARS_OFF), strict=True):
        if not path.exists():
            path.write_bytes(ico_bytes(bars))
    return paths


# ── Theme and window chrome ──────────────────────────────────────────────────


def dark_mode():
    try:
        key = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key) as k:
            return winreg.QueryValueEx(k, "AppsUseLightTheme")[0] == 0
    except OSError:
        return False


def prepare_process(app_id):
    """Sharp text on high-DPI screens and our own taskbar icon, not Python's."""
    with contextlib.suppress(OSError):
        ctypes.WinDLL("shcore").SetProcessDpiAwareness(1)
    shell32.SetCurrentProcessExplicitAppUserModelID(ctypes.c_wchar_p(app_id))


_loaded_icons: dict[tuple[str, int], int] = {}


def load_icon(path: Path, size: int):
    key = (str(path), size)
    if key not in _loaded_icons:
        _loaded_icons[key] = user32.LoadImageW(None, str(path), 1, size, size, 0x10)
    return _loaded_icons[key]


def set_window_icon(hwnd, path: Path):
    """Title bar and taskbar icon. Tk's own .ico reader drops the alpha channel."""
    for which, metric in ((0, 49), (1, 11)):  # ICON_SMALL/SM_CXSMICON, ICON_BIG/SM_CXICON
        icon = load_icon(path, user32.GetSystemMetrics(metric))
        user32.SendMessageW(wt.HWND(hwnd), 0x80, which, icon)  # WM_SETICON


def dark_title_bar(hwnd, dark):
    value = ctypes.c_int(1 if dark else 0)
    dwmapi.DwmSetWindowAttribute(wt.HWND(hwnd), 20, ctypes.byref(value), 4)


# ── Autostart ────────────────────────────────────────────────────────────────

RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
RUN_NAME = "dualnet"


def autostart_command(script: Path):
    pythonw = Path(sys.executable).with_name("pythonw.exe")
    return f'"{pythonw}" "{script}" --tray'


def autostart_enabled():
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY) as k:
            winreg.QueryValueEx(k, RUN_NAME)
            return True
    except OSError:
        return False


def set_autostart(on, script: Path):
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY, 0, winreg.KEY_SET_VALUE) as k:
        if on:
            winreg.SetValueEx(k, RUN_NAME, 0, winreg.REG_SZ, autostart_command(script))
        else:
            with contextlib.suppress(FileNotFoundError):
                winreg.DeleteValue(k, RUN_NAME)


# ── Single instance ──────────────────────────────────────────────────────────

TRAY_CLASS = "dualnet.tray"
WM_APP = 0x8000
WM_TRAY = WM_APP + 1
WM_SHOW = WM_APP + 2

kernel32.CreateMutexW.restype = wt.HANDLE
user32.FindWindowW.restype = wt.HWND
user32.PostMessageW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
user32.SendMessageW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
_mutex = None


def claim_single_instance():
    """False when another copy runs; that copy is asked to show its window."""
    global _mutex
    _mutex = kernel32.CreateMutexW(None, False, "Local\\dualnet.app")
    if ctypes.get_last_error() != 183:  # ERROR_ALREADY_EXISTS
        return True
    hwnd = user32.FindWindowW(TRAY_CLASS, None)
    if hwnd:
        user32.PostMessageW(hwnd, WM_SHOW, 0, 0)
    return False


# ── Tray icon ────────────────────────────────────────────────────────────────


class GUID(ctypes.Structure):
    _fields_ = [("a", wt.DWORD), ("b", wt.WORD), ("c", wt.WORD), ("d", ctypes.c_ubyte * 8)]


class NOTIFYICONDATAW(ctypes.Structure):
    _fields_ = [
        ("cbSize", wt.DWORD),
        ("hWnd", wt.HWND),
        ("uID", wt.UINT),
        ("uFlags", wt.UINT),
        ("uCallbackMessage", wt.UINT),
        ("hIcon", wt.HICON),
        ("szTip", wt.WCHAR * 128),
        ("dwState", wt.DWORD),
        ("dwStateMask", wt.DWORD),
        ("szInfo", wt.WCHAR * 256),
        ("uVersion", wt.UINT),
        ("szInfoTitle", wt.WCHAR * 64),
        ("dwInfoFlags", wt.DWORD),
        ("guidItem", GUID),
        ("hBalloonIcon", wt.HICON),
    ]


class WNDCLASSW(ctypes.Structure):
    _fields_ = [
        ("style", wt.UINT),
        ("lpfnWndProc", WNDPROC),
        ("cbClsExtra", ctypes.c_int),
        ("cbWndExtra", ctypes.c_int),
        ("hInstance", wt.HINSTANCE),
        ("hIcon", wt.HICON),
        ("hCursor", wt.HANDLE),
        ("hbrBackground", wt.HBRUSH),
        ("lpszMenuName", wt.LPCWSTR),
        ("lpszClassName", wt.LPCWSTR),
    ]


user32.DefWindowProcW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
user32.DefWindowProcW.restype = LRESULT
user32.CreateWindowExW.restype = wt.HWND
user32.CreateWindowExW.argtypes = [
    wt.DWORD,
    wt.LPCWSTR,
    wt.LPCWSTR,
    wt.DWORD,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    wt.HWND,
    wt.HMENU,
    wt.HINSTANCE,
    wt.LPVOID,
]
user32.LoadImageW.restype = wt.HANDLE
user32.LoadImageW.argtypes = [
    wt.HINSTANCE,
    wt.LPCWSTR,
    wt.UINT,
    ctypes.c_int,
    ctypes.c_int,
    wt.UINT,
]
user32.CreatePopupMenu.restype = wt.HMENU
user32.AppendMenuW.argtypes = [wt.HMENU, wt.UINT, ctypes.c_size_t, wt.LPCWSTR]
user32.TrackPopupMenu.argtypes = [
    wt.HMENU,
    wt.UINT,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    wt.HWND,
    wt.LPVOID,
]
user32.DestroyMenu.argtypes = [wt.HMENU]
user32.SetForegroundWindow.argtypes = [wt.HWND]
user32.DestroyIcon.argtypes = [wt.HICON]
shell32.Shell_NotifyIconW.argtypes = [wt.DWORD, ctypes.POINTER(NOTIFYICONDATAW)]

WM_QUERYENDSESSION, WM_ENDSESSION = 0x11, 0x16
WM_LBUTTONUP, WM_RBUTTONUP = 0x202, 0x205
NIM_ADD, NIM_MODIFY, NIM_DELETE = 0, 1, 2
NIF_MESSAGE, NIF_ICON, NIF_TIP = 1, 2, 4


class Tray:
    """Notification-area icon on a hidden window. Its messages arrive through
    Tk's own event loop, so callbacks run on the GUI thread.

    menu() returns [(label, callback)]; a None label is a separator."""

    def __init__(
        self,
        on_click: Callable[[], None],
        menu: Callable[[], list[tuple[str | None, Callable[[], None] | None]]],
        on_end_session: Callable[[], None],
    ):
        self.on_click, self.menu, self.on_end_session = on_click, menu, on_end_session
        self.icon = None
        self.tip = "dualnet"
        self._proc = WNDPROC(self._wndproc)  # keep the callback alive
        self._taskbar_created = user32.RegisterWindowMessageW("TaskbarCreated")
        wc = WNDCLASSW(
            lpfnWndProc=self._proc,
            lpszClassName=TRAY_CLASS,
            hInstance=kernel32.GetModuleHandleW(None),
        )
        user32.RegisterClassW(ctypes.byref(wc))
        # A real (never shown) top-level window: message-only windows miss the
        # broadcasts for logoff, shutdown and Explorer restarts.
        self.hwnd = user32.CreateWindowExW(
            0, TRAY_CLASS, "dualnet", 0, 0, 0, 0, 0, None, None, wc.hInstance, None
        )
        self._notify(NIM_ADD)

    def _data(self):
        d = NOTIFYICONDATAW(
            cbSize=ctypes.sizeof(NOTIFYICONDATAW),
            hWnd=self.hwnd,
            uID=1,
            uFlags=NIF_MESSAGE | NIF_TIP | (NIF_ICON if self.icon else 0),
            uCallbackMessage=WM_TRAY,
            hIcon=self.icon,
        )
        d.szTip = self.tip[:127]
        return d

    def _notify(self, op):
        shell32.Shell_NotifyIconW(op, ctypes.byref(self._data()))

    def update(self, icon_path: Path, tip: str):
        icon = load_icon(icon_path, user32.GetSystemMetrics(49))  # SM_CXSMICON
        if (icon, tip) != (self.icon, self.tip):
            self.icon, self.tip = icon, tip
            self._notify(NIM_MODIFY)

    def remove(self):
        self._notify(NIM_DELETE)

    def _popup(self):
        items = self.menu()
        h = user32.CreatePopupMenu()
        for i, (label, _) in enumerate(items, 1):
            if label is None:
                user32.AppendMenuW(h, 0x800, 0, None)  # MF_SEPARATOR
            else:
                user32.AppendMenuW(h, 0, i, label)
        pt = wt.POINT()
        user32.GetCursorPos(ctypes.byref(pt))
        user32.SetForegroundWindow(self.hwnd)  # so the menu closes on outside clicks
        choice = user32.TrackPopupMenu(h, 0x100 | 0x2 | 0x80, pt.x, pt.y, 0, self.hwnd, None)
        user32.PostMessageW(self.hwnd, 0, 0, 0)
        user32.DestroyMenu(h)
        if choice and (action := items[choice - 1][1]):
            action()

    def _wndproc(self, hwnd, msg, wparam, lparam):
        if msg == WM_TRAY:
            if lparam & 0xFFFF == WM_LBUTTONUP:
                self.on_click()
            elif lparam & 0xFFFF == WM_RBUTTONUP:
                self._popup()
            return 0
        if msg == WM_SHOW:
            self.on_click()
            return 0
        if msg == WM_QUERYENDSESSION:
            return 1
        if msg == WM_ENDSESSION:
            if wparam:
                self.on_end_session()
            return 0
        if msg == self._taskbar_created:  # Explorer restarted
            self._notify(NIM_ADD)
            return 0
        return user32.DefWindowProcW(hwnd, msg, wparam, lparam)
