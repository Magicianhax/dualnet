# dualnet

Use Ethernet and Wi-Fi at the same time on Windows. dualnet spreads your
connections across every internet link you have, so downloads and browsing can
use their combined speed.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/dark.png">
  <img src="docs/light.png" width="480" alt="dualnet window: total speed, a graph stacked by connection, and one row each for Ethernet and Wi-Fi">
</picture>

- One switch turns it on and off.
- The graph shows what each connection carried over the last minute.
- If one connection drops, new traffic uses the other.
- It runs from the tray and can start with Windows.
- It needs Python and nothing else: no packages, drivers or account.

## Install

You need Windows 11 and [Python 3.12 or newer](https://www.python.org/downloads/windows/).
Windows 10 should work too, but it is untested.

1. [Download the ZIP](https://github.com/Magicianhax/dualnet/archive/refs/heads/main.zip) and unpack it, or clone the repository.
2. Double-click `dualnet-app.pyw`.
3. Accept the administrator prompt. It appears once, and stops Windows from
   dropping Wi-Fi while Ethernet is plugged in.

Closing the window leaves dualnet running in the tray. To stop it, right-click
the tray icon and choose **Quit**.

## What gets faster

Each connection goes out over one link, so the gain depends on how many an app
opens.

| Combined speed | One link's speed | Not affected |
| --- | --- | --- |
| Browsers | A single download over one connection | Apps that ignore the Windows proxy setting, including many games |
| Download managers | | UDP traffic, such as voice calls |
| Several downloads at once | | |

The links also need to be separate internet connections, such as home broadband
and a phone hotspot. Ethernet and Wi-Fi from the same router share one line.

## Before you use it

- **VPNs are bypassed.** Traffic through dualnet leaves directly over Ethernet or
  Wi-Fi, even while a VPN is connected.
- **Sites can see two IP addresses.** Some, such as banks, may ask you to sign in
  again. Switch dualnet off for those.
- **Hotspots use mobile data.** dualnet sends part of your traffic over every
  link that is online.

## How it works

```mermaid
flowchart LR
  A[Browser and apps] --> P[dualnet<br>127.0.0.1:8080]
  P --> E[Ethernet] --> I((Internet))
  P --> W[Wi-Fi] --> I
```

dualnet runs an HTTP and SOCKS5 proxy that only your PC can reach, and points the
Windows proxy setting at it. Each new connection is bound to the online link with
the fewest active connections. Links are rescanned every 3 seconds and checked
for internet access every 15. Local network and Tailscale addresses use normal
Windows routing.

Hover over the graph to see any second in detail:

<img src="docs/hover.png" width="480" alt="Graph tooltip showing the speed of each connection 22 seconds ago">

Screenshots show demo traffic.

## Command line

`dualnet.cmd` runs the same proxy in a terminal, without the window.

| Command | Effect |
| --- | --- |
| `dualnet` | Run until you press Ctrl+C or close the terminal |
| `dualnet --port 9000` | Use another port |
| `dualnet --no-sysproxy` | Leave the Windows proxy setting alone, and set the proxy per app |
| `dualnet off` | Restore your proxy setting after a crash |
| `dualnet setup` | Keep Wi-Fi connected alongside Ethernet (needs administrator) |

## What it changes on your PC

| Change | Undone by |
| --- | --- |
| Windows proxy setting | Switching off, quitting, signing out, or the next start after a crash |
| Startup entry, if you tick **Start with Windows** | Unticking it |
| Settings, icons and log in `%LOCALAPPDATA%\dualnet` | Deleting the folder |
| Policy that keeps Wi-Fi connected | The command below, as administrator |

```
reg delete "HKLM\SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy" /v fMinimizeConnections /f
```

## Development

You need [uv](https://docs.astral.sh/uv/), [ruff](https://docs.astral.sh/ruff/) and [pyright](https://github.com/microsoft/pyright).

| File | Contents |
| --- | --- |
| `dualnet.py` | Link discovery, the proxy, the Windows proxy setting, the command line |
| `gui.py` | The window and graph |
| `winui.py` | Tray icon, icon files, theme, startup entry |

```
uv sync
ruff check . && ruff format --check . && pyright
uv run python -m pytest -q
```

dualnet is a script rather than an `.exe` because Smart App Control blocks
unsigned programs, while the python.org build is signed. For the same reason, run
the tests with `python -m pytest`: the `pytest.exe` that uv creates is unsigned.

## License

[MIT](LICENSE)
