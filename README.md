# Termielle

[![CI](https://github.com/neoslusion/termielle/actions/workflows/ci.yml/badge.svg)](https://github.com/neoslusion/termielle/actions/workflows/ci.yml)
[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-blue.svg)](LICENSE)

A Hyprland-style tiling desktop for Windows 11, with a shell modelled on
[Caelestia](https://github.com/caelestia-dots/shell). Bring your existing Hyprland
and Caelestia config files and Termielle reads them.

It is one small Rust program. It injects nothing into Explorer or other apps, and
turning it off brings the normal Windows desktop back.

## What you get

- **Tiling:** dwindle, master and one-at-a-time layouts, ten workspaces, tabbed
  groups, scratchpads, window rules, and dragging windows between monitors.
- **Shell:** a side bar with workspaces and tray icons, a screen frame, dashboard,
  quick settings, notification sidebar, session menu, and an app launcher that
  also finds files, does sums and changes themes.
- **Notch:** the clock, playing track, notifications and volume at the top of the
  screen, beside an animated character that shows what your coding agent is doing.
- **Themes:** built-in colour schemes, or colours taken from your wallpaper.

## Install

You need Windows 11 (x64) and
[PowerShell 7](https://learn.microsoft.com/powershell/scripting/install/installing-powershell-on-windows).
In PowerShell 7 (`pwsh`), run:

```powershell
irm https://raw.githubusercontent.com/neoslusion/termielle/main/install.ps1 | iex
```

This downloads the latest [release](https://github.com/neoslusion/termielle/releases),
checks its SHA-256, installs it to `%LOCALAPPDATA%\Termielle\bin` and starts it. It
also adds that folder to your PATH, a task that starts Termielle when you sign in, and
hooks for the [coding agents](#the-character-and-coding-agents) it finds. Run it again
to update.

| To | Run |
| --- | --- |
| Preview safely alongside the Windows taskbar | `termielle-app.exe --try` |
| Turn it off, and keep it off | `termielle-app.exe --disable` |
| Turn it back on | `termielle-app.exe --enable` |
| Uninstall | `pwsh -File "$env:LOCALAPPDATA\Termielle\bin\uninstall.ps1"` |

Uninstalling keeps your settings in `~\.termielle`; add `-RemoveData` to delete them too.

### Build from source

You also need Git and [Rust](https://rustup.rs) with the MSVC build tools.

```powershell
git clone https://github.com/neoslusion/termielle
cd termielle
pwsh -NoProfile -File scripts/deploy-local.ps1
```

This builds, installs and starts Termielle. Run it again after a change.

## Keys

If your Hyprland config defines keybinds, those are used. Otherwise:

| Keys | Action |
| --- | --- |
| Tap Win, or Win+Space | Launcher |
| Win+Enter | Terminal |
| Win+arrows | Move focus |
| Win+Shift+arrows | Swap windows |
| Win+1 … 0 | Go to workspace 1–10 |
| Win+Shift+1 … 0 | Send the window to a workspace |
| Win+F | One window at a time |
| Win+Shift+Space | Float or tile the window |
| Win+Q | Close the window |
| Win+D, Win+N | Dashboard, sidebar |

## Configuration

Changes to these files apply within a few seconds:

| File | What it sets |
| --- | --- |
| `~\.config\hypr\hyprland.conf` or `.lua` | Keybinds, gaps, borders, layout, window rules, startup programs |
| `~\.config\caelestia\shell.json` | Bar, launcher, clock, visualiser, toasts |
| `~\.config\caelestia\shell-tokens.json` | Launcher size |
| `~\.local\state\caelestia\scheme.json` | Colours |
| `~\.local\state\caelestia\wallpaper\path.txt` | Wallpaper |
| `~\.termielle\config.json` | Termielle's own settings |

The blur behind see-through app windows always shows the wallpaper, also where
other windows lie in between. It needs the wallpaper to use Windows' "Fill" fit.

Settings that only make sense on Linux are skipped: plugins, layer rules, and
monitor and input settings.
`termielle-app.exe --ctl dotfiles-report` lists every setting that isn't used,
and why.

`termielle-app.exe --ctl <command>` controls the running shell from scripts, for
example `--ctl workspace 3` or `--ctl dispatch movefocus l`.

### Moving and time-of-day wallpaper

Put files in `Pictures\Wallpapers\Live`:

- **A video or GIF** (`.mp4`, `.webm`, `.mkv`, `.mov`, `.wmv`, `.avi`, `.gif`) plays on the desktop, muted, while plugged in. It pauses while windows cover every monitor. With `appearance.transparency` on, the bar and border blur it live. If there are several, the first by name plays.
- **Pictures named `morning`, `day`, `evening` and `night`** become the Windows wallpaper from 6:00, 10:00, 17:00 and 19:00. They are what you see on battery. One or two are enough.

Remove the files to stop.

## The character and coding agents

The character idles, thinks, works, waits for you or celebrates along with Claude
Code, Codex, opencode or Antigravity CLI. Each agent's hooks call
`termielle-emit.exe`, which sends a session ID and an event name to Termielle over
a local pipe. No prompts or output are sent.

`install.ps1` adds the hooks. To add them by hand, use the files in
[integrations/](integrations/). The format is in [docs/protocol.md](docs/protocol.md).
To use your own artwork, put GIFs with the same names as those in
[assets/](assets/) into `~\.termielle\assets`.

## Privacy

Termielle has no account and no telemetry. It goes online for two things:

- **Weather**, when you open the dashboard. Your city from `shell.json`, or else your
  Windows location, goes to [Open-Meteo](https://open-meteo.com).
- **Lyrics**, while the dashboard's media tab is open. The track's artist, title and
  length go to [LRCLIB](https://lrclib.net).

## Contributing

Bug reports and pull requests are welcome in
[issues](https://github.com/neoslusion/termielle/issues). For a bug, include your
Windows version, your monitor setup and the last lines of `~\.termielle\termielle.log`.
CI runs these checks, so run them before you open a pull request:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

| Crate | What it is |
| --- | --- |
| `termielle-app` | The shell and the Windows side of the tiling |
| `termielle-wm` | Layouts, workspaces, rules and the config importer |
| `termielle-core` | Settings, agent events and session state |
| `termielle-ipc`, `termielle-emit` | The event pipe and the program agent hooks call |
| `termielle-asset` | Tools for preparing the character's GIFs |

## Credits and license

The design follows Caelestia and Hyprland; no code is taken from either, and
Termielle is not affiliated with them. The character comes from
[Gemielle](https://github.com/Rainan1010/Gemielle) by Rainan1010, under the Apache
License 2.0; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Watchdog,
analytical spring, and `Windows.UI.Composition` glass/motion patterns are adapted
from [Smooth](https://github.com/fursonek/smooth); see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Termielle is licensed under the [GNU General Public License v3.0](LICENSE) (`GPL-3.0-only`).
