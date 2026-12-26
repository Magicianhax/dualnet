"""dualnet desktop app: an on/off switch, live speed per connection, tray icon."""

import json
import logging
import sys
import threading
import tkinter as tk
from collections import deque
from pathlib import Path

import dualnet
import winui

APP_DIR = Path(__file__).resolve().parent
LAUNCHER = APP_DIR / "dualnet-app.pyw"
DATA_DIR = dualnet.BACKUP.parent
SETTINGS = DATA_DIR / "settings.json"
HISTORY = 60  # seconds on the graph

# Reference palette from the dataviz method: categorical slots in fixed order,
# stepped per mode; status colours are separate and always come with a label.
THEMES = {
    "dark": {
        "surface": "#191919",
        "grid": "#2e2e2e",
        "text": "#efefef",
        "muted": "#9c9c9c",
        "track": "#3d3d3d",
        "series": [
            "#338ced",
            "#e76624",
            "#00a888",
            "#d28e05",
            "#e24d8b",
            "#0aac23",
            "#9887ef",
            "#eb6263",
        ],
    },
    "light": {
        "surface": "#ffffff",
        "grid": "#ebebeb",
        "text": "#191919",
        "muted": "#666666",
        "track": "#c8c8c8",
        "series": [
            "#257de0",
            "#f47230",
            "#00b894",
            "#f2a600",
            "#ee7fac",
            "#008a17",
            "#6a4ce2",
            "#ec4647",
        ],
    },
}
GOOD, CRITICAL = "#0aac23", "#dc3c3d"
FONT = "Segoe UI"

# Graph ceilings, chosen so the top label reads as a round number.
CEILINGS = [k << 10 for k in (128, 256, 512)] + [
    m << 20 for m in (1, 2, 5, 10, 20, 50, 100, 200, 500, 1000)
]

log = logging.getLogger("dualnet")


def ceiling(peak):
    return next((c for c in CEILINGS if c >= peak * 1.05), CEILINGS[-1])


def blend(hex_a, hex_b, t):
    """hex_a mixed toward hex_b by t (0..1)."""
    a = [int(hex_a[i : i + 2], 16) for i in (1, 3, 5)]
    b = [int(hex_b[i : i + 2], 16) for i in (1, 3, 5)]
    return "#" + "".join(f"{round(x + (y - x) * t):02x}" for x, y in zip(a, b, strict=True))


def runs(values):
    """Index ranges where a link carries traffic, plus the point either side."""
    out = []
    for i in range(len(values) - 1):
        if values[i] or values[i + 1]:
            if out and out[-1][1] == i:
                out[-1] = (out[-1][0], i + 1)
            else:
                out.append((i, i + 1))
    return out


def load_settings():
    try:
        return json.loads(SETTINGS.read_text())
    except (OSError, ValueError):
        return {}


def save_settings(settings):
    DATA_DIR.mkdir(parents=True, exist_ok=True)
    SETTINGS.write_text(json.dumps(settings))


class App:
    def __init__(self, start_hidden):
        self.settings = load_settings()
        self.engine = dualnet.Engine()
        self.icon_on, self.icon_off = winui.ensure_icons(DATA_DIR / "icons")
        self.dark = winui.dark_mode()
        self.t = THEMES["dark" if self.dark else "light"]

        self.root = tk.Tk()
        self.root.withdraw()
        self.root.title("dualnet")
        self.root.resizable(False, False)
        self.root.configure(bg=self.t["surface"])
        self.root.report_callback_exception = lambda *exc: log.error("ui", exc_info=exc)
        self.root.protocol("WM_DELETE_WINDOW", self.hide)
        self.scale = self.root.winfo_fpixels("1i") / 96

        self.slots = {}  # link name -> palette slot; colour follows the link
        self.frames = deque(maxlen=HISTORY)  # per second: {name: (down, up)}
        self.prev = {}
        self.row_names = None
        self.mouse_x = None
        self.error = ""

        self.build()
        self.tray = winui.Tray(self.show, self.tray_menu, self.end_session)
        if self.settings.get("enabled", True):
            self.set_enabled(True)
        else:
            dualnet.restore_system_proxy()  # undo a crashed session
            self.refresh_chrome()
        self.tick()
        if not start_hidden:
            self.show()

    def px(self, n):
        return round(n * self.scale)

    # ── Layout ───────────────────────────────────────────────────────────────

    def label(self, parent, size=10, color="text", weight="normal", **kw):
        return tk.Label(
            parent, bg=self.t["surface"], fg=self.t[color], font=(FONT, size, weight), **kw
        )

    def build(self):
        t, pad = self.t, self.px(20)
        body = tk.Frame(self.root, bg=t["surface"], padx=pad, pady=self.px(16))
        body.pack(fill="both")

        head = tk.Frame(body, bg=t["surface"])
        head.pack(fill="x")
        self.label(head, 13, weight="bold", text="dualnet").pack(side="left")
        self.switch = tk.Canvas(
            head,
            width=self.px(44),
            height=self.px(24),
            bg=t["surface"],
            highlightthickness=0,
            cursor="hand2",
            takefocus=1,
        )
        self.switch.pack(side="right")
        self.switch.bind("<Button-1>", lambda e: self.set_enabled(not self.engine.on))
        self.switch.bind("<space>", lambda e: self.set_enabled(not self.engine.on))
        self.error_label = self.label(body, 9, color="muted", anchor="w")

        hero = tk.Frame(body, bg=t["surface"])
        hero.pack(fill="x", pady=(self.px(10), self.px(6)))
        self.down_label = self.label(hero, 24, weight="bold")
        self.down_label.pack(side="left")
        self.up_label = self.label(hero, 11, color="muted")
        self.up_label.pack(side="left", padx=(self.px(12), 0), pady=(self.px(10), 0))

        self.gw, self.gh = self.px(440), self.px(130)
        self.graph = tk.Canvas(
            body, width=self.gw, height=self.gh, bg=t["surface"], highlightthickness=0
        )
        self.graph.pack()
        self.graph.bind("<Motion>", self.on_hover)
        self.graph.bind("<Leave>", self.on_hover)

        self.rows = tk.Frame(body, bg=t["surface"])
        self.rows.pack(fill="x", pady=(self.px(12), self.px(8)))

        self.autostart = tk.BooleanVar(value=winui.autostart_enabled())
        tk.Checkbutton(
            body,
            text="Start with Windows",
            variable=self.autostart,
            command=self.toggle_autostart,
            bg=t["surface"],
            fg=t["text"],
            activebackground=t["surface"],
            activeforeground=t["text"],
            selectcolor=t["surface"],
            font=(FONT, 9),
            bd=0,
            highlightthickness=0,
            anchor="w",
        ).pack(fill="x")

    def build_rows(self, links):
        for w in self.rows.winfo_children():
            w.destroy()
        self.cells = {}
        if not links:
            self.label(
                self.rows, color="muted", text="No internet connection found", anchor="w"
            ).grid(row=0, column=0, sticky="w")
        gap = self.px(10)
        for r, link in enumerate(links):
            sw = tk.Canvas(
                self.rows,
                width=self.px(10),
                height=self.px(10),
                bg=self.t["surface"],
                highlightthickness=0,
            )
            sw.create_rectangle(0, 0, self.px(10), self.px(10), width=0, fill=self.color(link.name))
            sw.grid(row=r, column=0, padx=(0, gap))
            cells = [
                self.label(self.rows, weight="bold", anchor="w"),
                self.label(self.rows, 9, anchor="w"),
                self.label(self.rows, 9, color="muted", anchor="w"),
                self.label(self.rows, anchor="e"),
                self.label(self.rows, 9, color="muted", anchor="e"),
            ]
            for c, cell in enumerate(cells, 1):
                cell.grid(row=r, column=c, sticky="we", padx=(0, gap), pady=self.px(2))
            self.cells[link.name] = cells
        for c, weight in enumerate((0, 1, 1, 1, 1, 0)):
            self.rows.grid_columnconfigure(c, weight=weight)
        self.row_names = [link.name for link in links]

    def color(self, name):
        return self.t["series"][self.slots.get(name, 0)]

    # ── State ────────────────────────────────────────────────────────────────

    def set_enabled(self, on):
        try:
            self.engine.start() if on else self.engine.stop()
            self.error = ""
        except OSError as e:
            log.warning("start failed", exc_info=e)
            in_use = getattr(e, "winerror", None) == 10048
            self.error = f"Port {self.engine.port} is in use" if in_use else str(e)
        self.settings["enabled"] = self.engine.on
        save_settings(self.settings)
        self.refresh_chrome()

    def refresh_chrome(self):
        on, t, s = self.engine.on, self.t, self.switch
        self.shown_on = on
        w, h = self.px(44), self.px(24)
        s.delete("all")
        fill = GOOD if on else t["track"]
        s.create_oval(0, 0, h, h, fill=fill, width=0)
        s.create_oval(w - h, 0, w, h, fill=fill, width=0)
        s.create_rectangle(h / 2, 0, w - h / 2, h, fill=fill, width=0)
        knob = self.px(3)
        x = w - h + knob if on else knob
        s.create_oval(x, knob, x + h - 2 * knob, h - knob, fill="#ffffff", width=0)
        if self.error:
            self.error_label.config(text=self.error, fg=CRITICAL)
            self.error_label.pack(fill="x", after=self.switch.master)
        else:
            self.error_label.pack_forget()
        self.down_label.config(fg=t["text"] if on else t["muted"])
        self.root.update_idletasks()
        winui.set_window_icon(self.hwnd(), self.icon_on if on else self.icon_off)

    def toggle_autostart(self):
        winui.set_autostart(self.autostart.get(), LAUNCHER)

    def tick(self):
        if self.shown_on and not self.engine.on:
            self.error = "Switched off after repeated errors"
            self.refresh_chrome()
        links = self.engine.pool.links
        for link in links:
            if link.name not in self.slots:
                self.slots[link.name] = min(len(self.slots), 7)
        frame = {}
        for link in links:
            r0, s0 = self.prev.get(link.name, (link.recv, link.sent))
            frame[link.name] = (max(link.recv - r0, 0), max(link.sent - s0, 0))
        self.prev = {link.name: (link.recv, link.sent) for link in links}
        self.frames.append(frame)

        down = sum(d for d, _ in frame.values())
        up = sum(u for _, u in frame.values())
        self.down_label.config(text=f"↓ {dualnet.rate(down)}")
        self.up_label.config(text=f"↑ {dualnet.rate(up)}")

        if [link.name for link in links] != self.row_names:
            self.build_rows(links)
        for link in links:
            name, state, ip, d, u = self.cells[link.name]
            name.config(text=link.name)
            if not link.checked:
                state.config(text="● checking", fg=self.t["muted"])
            elif link.online:
                state.config(text="● online", fg=GOOD)
            else:
                state.config(text="● offline", fg=CRITICAL)
            ip.config(text=link.ip)
            d.config(text=f"↓ {dualnet.rate(frame[link.name][0])}")
            u.config(text=f"↑ {dualnet.rate(frame[link.name][1])}")

        self.draw_graph()
        if self.mouse_x is not None:
            self.draw_hover()
        state = "on" if self.engine.on else "off"
        self.tray.update(
            self.icon_on if self.engine.on else self.icon_off,
            f"dualnet {state}  ↓ {dualnet.rate(down)}  ↑ {dualnet.rate(up)}",
        )
        self.root.after(1000, self.tick)

    # ── Graph: stacked download rate per link ────────────────────────────────

    def graph_names(self):
        names = {n for f in self.frames for n in f}
        return sorted(names, key=lambda n: self.slots.get(n, 99))

    def x_at(self, i):
        offset = HISTORY - len(self.frames)
        return (offset + i) * (self.gw - 1) / (HISTORY - 1)

    def draw_graph(self):
        c, t = self.graph, self.t
        c.delete("all")
        top, bottom = self.px(18), self.gh - self.px(1)
        peak = max((sum(d for d, _ in f.values()) for f in self.frames), default=0)
        ymax = ceiling(peak)
        self.y_at = lambda v: bottom - (bottom - top) * v / ymax
        for v in (ymax, ymax / 2):
            c.create_line(0, self.y_at(v), self.gw, self.y_at(v), fill=t["grid"])
        c.create_text(
            0,
            top - self.px(4),
            anchor="sw",
            text=dualnet.rate(ymax),
            fill=t["muted"],
            font=(FONT, 8),
        )
        n = len(self.frames)
        if n < 2:
            return
        xs = [self.x_at(i) for i in range(n)]
        base, edges = [0.0] * n, []
        for name in self.graph_names():
            values = [f.get(name, (0, 0))[0] for f in self.frames]
            tops = [b + v for b, v in zip(base, values, strict=True)]
            color = self.color(name)
            for a, z in runs(values):
                span = range(a, z + 1)
                upper = [(xs[i], self.y_at(tops[i])) for i in span]
                lower = [(xs[i], self.y_at(base[i])) for i in reversed(span)]
                c.create_polygon(*upper, *lower, fill=blend(color, t["surface"], 0.6), width=0)
                edges.append((upper, color))
            base = tops
        for points, color in edges:  # above every fill, so no line is half covered
            c.create_line(*points, fill=color, width=self.px(2))
        c.create_line(0, bottom, self.gw, bottom, fill=t["grid"])

    def on_hover(self, event):
        inside = event.type == tk.EventType.Motion
        self.mouse_x = event.x if inside else None
        self.graph.delete("hover")
        if inside:
            self.draw_hover()

    def draw_hover(self):
        c, t, n, mx = self.graph, self.t, len(self.frames), self.mouse_x
        if n == 0 or mx is None:
            return
        c.delete("hover")
        i = min(range(n), key=lambda k: abs(self.x_at(k) - mx))
        x = self.x_at(i)
        c.create_line(x, self.px(18), x, self.gh, fill=t["muted"], tags="hover")
        frame = self.frames[i]
        ago = n - 1 - i
        lines = [("now" if ago == 0 else f"{ago} s ago", None)]
        lines += [
            (f"{name}  {dualnet.rate(frame.get(name, (0, 0))[0])}", self.color(name))
            for name in self.graph_names()
        ]
        lines.append((f"Total  {dualnet.rate(sum(d for d, _ in frame.values()))}", None))
        lh, pad, sw = self.px(16), self.px(8), self.px(8)
        width = self.px(150)
        height = lh * len(lines) + pad * 2 - self.px(4)
        bx = x + self.px(10) if x + self.px(10) + width < self.gw else x - self.px(10) - width
        by = self.px(20)
        c.create_rectangle(
            bx, by, bx + width, by + height, fill=t["surface"], outline=t["track"], tags="hover"
        )
        for k, (text, color) in enumerate(lines):
            y = by + pad + k * lh + lh / 2 - self.px(2)
            tx = bx + pad
            if color:
                c.create_rectangle(
                    tx, y - sw / 2, tx + sw, y + sw / 2, fill=color, width=0, tags="hover"
                )
                tx += sw + self.px(6)
            c.create_text(
                tx,
                y,
                anchor="w",
                text=text,
                tags="hover",
                fill=t["muted"] if k == 0 else t["text"],
                font=(FONT, 9),
            )

    # ── Window and tray ──────────────────────────────────────────────────────

    def hwnd(self):
        return int(self.root.wm_frame(), 16)

    def show(self):
        self.root.deiconify()
        self.root.update_idletasks()
        winui.dark_title_bar(self.hwnd(), self.dark)
        self.root.lift()
        self.root.focus_force()

    def hide(self):
        self.root.withdraw()

    def tray_menu(self):
        return [
            ("Open", self.show),
            (
                "Turn off" if self.engine.on else "Turn on",
                lambda: self.set_enabled(not self.engine.on),
            ),
            (None, None),
            ("Quit", self.quit),
        ]

    def end_session(self):
        dualnet.restore_system_proxy()

    def quit(self):
        try:
            self.engine.stop()
        finally:
            self.tray.remove()
            self.root.destroy()


def main():
    DATA_DIR.mkdir(parents=True, exist_ok=True)
    logging.basicConfig(
        filename=DATA_DIR / "app.log",
        level=logging.INFO,
        format="%(asctime)s %(levelname)s %(message)s",
    )
    sys.excepthook = lambda *exc: log.error("crash", exc_info=exc)
    threading.excepthook = lambda a: log.error("thread %s", a.thread, exc_info=a.exc_value)
    if not winui.claim_single_instance():
        return
    winui.prepare_process("dualnet.app")
    app = App(start_hidden="--tray" in sys.argv)
    try:
        app.root.mainloop()
    finally:
        dualnet.restore_system_proxy()


if __name__ == "__main__":
    main()
