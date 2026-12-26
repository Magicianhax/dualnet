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
- It is one small `.exe`: no installer, driver or account.

## Install

You need Windows 11. Windows 10 should work too, but it is untested.

1. Download `dualnet.exe` from the [newest release](https://github.com/Magicianhax/dualnet/releases)
   and put it where you want to keep it.
2. Open it. It is not signed yet, so Windows may warn you: choose **More info**,
   then **Run anyway**.
3. Accept the administrator prompt. It appears once, and stops Windows from
   dropping Wi-Fi while Ethernet is plugged in.

The first time, dualnet switches itself on, which changes the Windows proxy
setting. [Everything it changes](#what-it-changes-on-your-pc) can be undone.

Closing the window leaves dualnet running in the tray. To stop it, right-click
the tray icon and choose **Quit**.

### If Smart App Control blocks it

Smart App Control blocks unsigned programs and has no exceptions. Use the Python
version instead. It looks and works the same.

1. Install [Python 3.12 or newer](https://www.python.org/downloads/windows/).
2. [Download the ZIP](https://github.com/Magicianhax/dualnet/archive/refs/heads/main.zip) and unpack it.
3. Double-click `dualnet-app.pyw`.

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
- **Some apps remember dualnet's address.** Claude Code sessions in Claude Desktop,
  for example, lose their connection when you switch dualnet off. Restart those
  apps, or switch it back on.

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

`dualnet-cli.exe`, from the same release, runs the proxy in a terminal without
the window.

| Command | Effect |
| --- | --- |
| `dualnet-cli` | Run until you press Ctrl+C or close the terminal |
| `dualnet-cli --port 9000` | Use another port |
| `dualnet-cli --no-sysproxy` | Leave the Windows proxy setting alone, and set the proxy per app |
| `dualnet-cli off` | Restore your proxy setting after a crash |
| `dualnet-cli setup` | Keep Wi-Fi connected alongside Ethernet (asks for administrator) |

## What it changes on your PC

| Change | Undone by |
| --- | --- |
| Windows proxy setting | Switching off, quitting, signing out, or the next start after a crash |
| Startup entry, if you tick **Start with Windows** | Unticking it |
| Settings and log in `%LOCALAPPDATA%\dualnet` | Deleting the folder |
| Policy that keeps Wi-Fi connected | The command below, as administrator |

```
reg delete "HKLM\SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy" /v fMinimizeConnections /f
```

### Uninstall

1. Untick **Start with Windows**.
2. Right-click the tray icon and choose **Quit**. This restores your proxy setting.
3. Run the command above, and delete `dualnet.exe` and `%LOCALAPPDATA%\dualnet`.

## Privacy

dualnet collects nothing and has no server of its own. Your traffic goes straight
to the sites and apps you use.

To check that a link has internet access, it opens a connection to Cloudflare
(1.1.1.1) and closes it without sending anything. If that fails, it tries Google
(8.8.8.8), then Quad9 (9.9.9.9). They can see your IP address, as any site can.

## Code signing policy

Releases are not signed yet. This is the policy for signed releases:

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate
by [SignPath Foundation](https://signpath.org).

- Committer, reviewer and approver: [Magicianhax](https://github.com/Magicianhax)
- Only files that GitHub Actions built from this repository are signed, and each
  release is approved by hand.
- [Privacy policy](#privacy)

## Development

You need [Rust](https://rustup.rs) with the Visual C++ build tools.

| File | Contents |
| --- | --- |
| `src/links.rs` | Finding links and choosing one per connection |
| `src/proxy.rs` | The HTTP and SOCKS5 proxy |
| `src/system.rs` | The Windows proxy setting, Wi-Fi policy and startup entry |
| `src/engine.rs` | Switching the proxy on and off |
| `src/view.rs` | What the window shows, as plain data |
| `src/draw.rs` | Drawing it |
| `src/app.rs` | The window and tray icon |
| `src/bin/dualnet-cli.rs` | The command line |

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                               # add "-- --ignored" for the one that needs the internet
cargo run --example shots -- docs        # redraws the pictures above
```

`tests/try-it.ps1` clicks through the real program. It changes Windows settings,
so it only runs on GitHub, on every push. Pushing a tag such as `v0.2.0` builds
and publishes a release.

Each release file has a build attestation, which proves it came from this
repository: `gh attestation verify dualnet.exe -R Magicianhax/dualnet`

The Python version is `dualnet.py`, `gui.py` and `winui.py`. Smart App Control
allows it because the python.org build is signed. Check it with
[uv](https://docs.astral.sh/uv/): `uv run python -m pytest -q`

## License

[MIT](LICENSE)
