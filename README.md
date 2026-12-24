# Taskbar Monitor (Darkgrouptw Fork)

Lightweight Windows 11 taskbar overlay for **CPU, RAM, GPU, VRAM**, and **Antigravity AI quota** — forked from [kieusonlam/taskbar-monitor](https://github.com/kieusonlam/taskbar-monitor).

![Metrics bar on the taskbar](docs/taskbar.png)

![Detail panel](docs/popup.png)

## What's New in This Fork

- **Multi-display support (`Display`)**: Pin the bar to any connected monitor's taskbar from the right-click menu (requires Windows' **Show my taskbar on all displays** enabled; falls back to the primary display if disconnected).
- **Compact 2-row layout (`Layout`)**: Displays `CPU / RAM` and `GPU / VRAM` in a 2×2 grid beside stacked `Gemini / Claude` quota rows — cuts bar width in half. Switch anytime between **2 rows** (default) and **1 row**.
- **Antigravity quota & detail panel (`AI → Antigravity`)**:
  - Shows remaining `%` and reset countdown for **Gemini** and **Claude/GPT** after a `|` divider (automatically displays whichever of the 5-hour or weekly limit has less left).
  - Configurable polling interval (**1 / 3 / 5 / 15 minutes**) plus **Refresh now** on demand; runs silently in the background with no flashing console windows.
  - Clicking the bar opens a 3rd column in the detail panel with **AI tabs** (`Antigravity`), **5-hour / weekly** progress bars, reset countdowns, **60-poll history graphs**, and **Token usage** with a clickable **Day (7d) / Week (4w, Mon–Sun)** bar chart (read from local `transcript.jsonl` logs).
  - Requires [Antigravity CLI](https://antigravity.google/docs/getting-started) `v1.5.22+` (signed in; shares sign-in with the Antigravity App).
- **Traditional Chinese (`繁體中文`)**: Added alongside English and Vietnamese, with automatic detection for Taiwan / Hong Kong / Macao Windows display languages and `Microsoft JhengHei UI` font rendering.
- **Fork self-updates**: Checks and updates directly from `Darkgrouptw/taskbar-monitor` Releases (`v0.2.4-r0001`, `r0002`, …).

## How to Use

### Quick Start

1. Download `taskbar-monitor.exe` from [Releases](https://github.com/Darkgrouptw/taskbar-monitor/releases/latest).
2. Place it in a permanent folder (e.g. `%LOCALAPPDATA%\Programs\TaskbarMonitor\`) and run it.
   - If SmartScreen warns on first run (unsigned exe), click **More info → Run anyway**.
3. Right-click the bar and turn on **Start with Windows**.
4. *(Optional)* To show Antigravity quota, install the [Antigravity CLI](https://antigravity.google/docs/getting-started) (`v1.5.22+`) and make sure **AI → Antigravity → Show on taskbar** is checked.

### Controls

| Action | Result |
|---|---|
| **Left-click** the bar | Open / close the detail panel (CPU, RAM, System, GPU, Antigravity) |
| **Esc** or click elsewhere | Close the detail panel |
| **Right-click** the bar | Open settings menu |

![Right-click menu](docs/menu.png)

### Right-Click Menu

| Item | Description |
|---|---|
| **Check for updates** | Check GitHub Releases (or download & restart when a newer version is available) |
| **Show on taskbar** | Toggle **CPU**, **GPU**, **VRAM**, and **RAM** |
| **Layout** | Switch between **2 rows** (default) and **1 row** |
| **AI** | AI quota providers — **Antigravity** (**Show on taskbar**, **Refresh now**, **Every 1 / 3 / 5 / 15 minutes**) |
| **Position** | **Right, next to the notification area** (default) or **Left edge of the taskbar** (centered taskbar only) |
| **Display** | Pick which monitor's taskbar the bar is pinned to (e.g. `Display 1`, `Display 2 (primary)`) |
| **Start with Windows** | Launch automatically at Windows sign-in |
| **Language** | **Automatic (Windows)**, **English**, **Tiếng Việt**, **繁體中文** |
| **Exit** | Close Taskbar Monitor |

> Values turn **yellow** at ≥ 60% load (or ≤ 40% quota remaining) and **red** at ≥ 85% load (or ≤ 15% quota remaining). The bar hides automatically when a fullscreen app or video is active on its monitor.

## Build from Source

Requires Rust with the MSVC toolchain:

```powershell
cargo build --release
```

Output binary: `target\release\taskbar-monitor.exe`.

## License

[MIT](LICENSE)
