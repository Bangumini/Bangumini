# Bangumini

A lightweight, keyboard-first anime tracking desktop app.

## Features

**Collections** — Browse your entire library by status. Currently-watching entries are intelligently sorted against today's broadcast calendar.

**Daily Schedule** — View this season's anime timetable by weekday. See at a glance what's airing today.

**Search** — Search the Bangumi database with support for Chinese, Japanese, and Pinyin initial fuzzy matching.

**Subject Details** — Read synopses, browse staff and cast, check ratings and rankings. Adjust watch progress with arrow keys and commit with Enter, right from the detail page.

**Next Season** — Preview upcoming anime, grouped by weekday with airing times. Entries matched to Bangumi link directly to their detail pages.

**Global Shortcut** — Press `Ctrl+Shift+B` to toggle the window. The shortcut is customizable in Settings.

## Keyboard Controls

The entire app is designed for keyboard-only operation:

| Key | Action |
|-----|--------|
| `Tab` | Expand or collapse the sidebar |
| `↑` `↓` | Move focus in list |
| `←` `→` | Turn pages / switch weekday / adjust progress |
| `Enter` | Open entry / confirm action |
| `Esc` / `Backspace` | Go back |
| `Ctrl+K` | Open collection status palette on detail page |
| `Ctrl+Enter` | Copy entry name to clipboard |
| `Ctrl+O` | Open entry in browser |
| `Ctrl+R` | Refresh airing times (watching list) |

## Screenshots

![screenshot](image.png)

## Installation and upgrades

Bangumini 2.0 is a native Rust / GPUI app for Windows x64 and does not require WebView2. Get the NSIS installer or portable ZIP from [GitHub Releases](https://github.com/Bangumini/Bangumini/releases).

Before upgrading from 1.x, exit the old app and back up `%APPDATA%/com.bangumini.app` and `%LOCALAPPDATA%/com.bangumini.app`. The native app opens the existing SQLite database in place and attempts to import legacy settings and credentials on first launch. Sign in again if no usable credentials are available.

- **Old MSI installation:** Uninstall the old app through Windows Installed apps without removing user data, then install the native version. The native installer does not remove or overwrite a registered MSI installation.
- **Old NSIS installation:** Exit the old app, run the new installer manually, and confirm that it targets the same directory. For the first upgrade to 2.0, do not rely on the old app’s built-in updater.
- **Portable version:** Exit the old app and replace `Bangumini.exe` and `Bangumini.portable` in place with the files from the new ZIP. The marker does not change where user data is stored.

## Development

Use Windows x64, [rustup](https://rustup.rs/) and [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/) with the Desktop development with C++ workload and Windows SDK. Run Cargo from the repository root to use the toolchain pinned in `rust-toolchain.toml`. Node.js, npm and the Tauri CLI are not required.

```sh
cargo run --locked -p bangumini-app
cargo test --locked --workspace -j 1
cargo build --locked --release -j 1 -p bangumini-app
```

The release executable is at `target/release/Bangumini.exe`. With PowerShell 7 and NSIS (`makensis`) on PATH, run the following from the repository root:

```powershell
pwsh -NoProfile -File ./packaging/package-release.ps1 -TargetDir ./target
```

Local packaging does not require a release key and does not create a GitHub Release. Official updates require verification with the existing update key, and release tags must match the Cargo workspace version.
