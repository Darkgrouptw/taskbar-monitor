# Taskbar Monitor

Shows CPU, GPU, VRAM and RAM usage right on the Windows taskbar. Click it for details.

![Metrics bar on the taskbar](docs/taskbar.png)

![Detail panel](docs/popup.png)

## Features

- **Lightweight**: a single ~350 KB exe using about 6 MB of RAM. No installer, no admin rights, no driver.
- **Same numbers as Task Manager**: CPU and GPU come from Performance Counters (PDH). Works with NVIDIA, AMD and Intel graphics, including multi-GPU laptops.
- **Detail panel**: per-thread CPU load, clock speed, RAM and commit charge, 3D / Copy / Video load per GPU, VRAM, and 60-second history graphs.
- Choose which metrics appear on the bar (CPU, GPU, VRAM, RAM) from the right-click menu. CPU, GPU and RAM are shown by default.
- **Antigravity quota**: after a `|` divider, the remaining percentage of the Gemini and the Claude/GPT quota, each with the time until it resets, e.g. `Gemini 82% (3h12m)`. Each group shows whichever of its five-hour and weekly limits has less left. Needs the [Antigravity CLI](https://antigravity.google/docs/getting-started) 1.5.22 or later, signed in. Choose 1 / 3 / 5 / 15-minute polling or refresh on demand under **Antigravity** in the right-click menu; click the bar to see both 5-hour and weekly breakdowns plus history graphs in the detail panel.
- Switch between **1 row** and **2 rows** (2×2 system metrics beside stacked Gemini / Claude rows) under **Layout** in the right-click menu.
- Place the bar next to the notification area (default) or at the left edge of the taskbar, which is empty when the taskbar icons are centered.
- With several displays, choose which display's taskbar the bar sits on (needs **Show my taskbar on all displays** turned on).
- Values ≥ 60% turn yellow, ≥ 85% turn red.
- Hides automatically while a game or video is fullscreen.
- Stays up to date: through the Microsoft Store, or from GitHub Releases for the manual download.

The interface is available in English, Vietnamese and Traditional Chinese. It follows the Windows display language by default and can be changed from the right-click menu.

## Install

From the [Microsoft Store](https://apps.microsoft.com/detail/9MVC9WD60H1S), or with winget:

```
winget install 9MVC9WD60H1S --source msstore
```

Or manually:

1. Download `taskbar-monitor.exe` from [Releases](https://github.com/Darkgrouptw/taskbar-monitor/releases/latest).
2. Put it in a permanent folder, e.g. `%LOCALAPPDATA%\Programs\TaskbarMonitor\`, and run it.
3. Right-click the bar and choose **Start with Windows**.

The exe is not code-signed yet, so SmartScreen may warn on first run: click **More info**, then **Run anyway**.

## Usage

| Action | Result |
|---|---|
| Left-click the bar | Open / close the detail panel |
| Esc or click elsewhere | Close the detail panel |
| Right-click the bar | Menu: check for updates, metrics shown on the taskbar, layout, Antigravity refresh, position, display, start with Windows, language, exit |

![Right-click menu](docs/menu.png)

## Updates

The Microsoft Store version is updated by the Store. The rest of this section applies to the manual download.

The app checks for a new release 15 seconds after starting and then once a day. When one is available, a blue dot appears in the corner of the bar; right-click and choose **Update to vX.Y.Z**, and the app downloads the new exe, swaps it in and restarts.

Headless update, for scripts or deploying to many machines:

```
taskbar-monitor.exe --update
```

Exit code: `0` already up to date, `10` updated, `1` error.

## Build from source

Requires Rust with the MSVC toolchain:

```
cargo build --release
```

The binary is written to `target\release\taskbar-monitor.exe`.

## Releasing

1. Bump `version` in `Cargo.toml` and commit.
2. Push a matching tag: `git tag v0.2.0 && git push origin v0.2.0`.
3. GitHub Actions builds the exe and publishes the release. Installed copies pick it up within a day.

## Limitations

- Windows 11 no longer allows embedding into the taskbar, so the bar is a separate window placed over the taskbar. It appears on one taskbar at a time (the primary display's by default).
- The left position is only available with centered taskbar icons (with left-aligned icons the Start button is there). If the Widgets button is shown, the bar leaves room for it at a fixed width.
- No temperatures yet: reading CPU temperature requires a kernel driver.

## License

[MIT](LICENSE)
