# Mac Monitor: CPU usage, memory and disk in your Mac menu bar

Mac Monitor is a free, open-source menu bar app for macOS. It shows your CPU usage in the menu bar. Click it to see which
apps are using your CPU, memory and disk, and quit them from there.

It is a small native app written in Rust: under 2 MB to download, no account, no network access, no admin password.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/panel-dark.png">
  <img src="docs/panel-light.png" alt="Three views of the Mac Monitor panel: apps using the most CPU, apps using the most memory, and the largest folders on disk">
</picture>

*Screenshots use sample data.*

## Install

Needs macOS 14 or later. The download runs on Apple silicon and Intel.

```sh
curl -fLO https://github.com/fdrissi/mac-menu-bar-monitor/releases/latest/download/Mac-Monitor.zip
mkdir -p ~/Applications
ditto -xk Mac-Monitor.zip ~/Applications
open ~/Applications/"Mac Monitor.app"
```

Then look for the gauge icon in the menu bar. **Launch at Login** is under the gear.

The app is not notarized by Apple. If you download the zip with a browser instead, macOS blocks the first launch; allow it
in **System Settings → Privacy & Security → Open Anyway**. The zip is built from this source by
[GitHub Actions](.github/workflows/release.yml), and you can check that with
`gh attestation verify Mac-Monitor.zip --repo fdrissi/mac-menu-bar-monitor`.

Or build it yourself, with [Rust](https://rustup.rs) and Apple's command line tools:

```sh
git clone https://github.com/fdrissi/mac-menu-bar-monitor
cd mac-menu-bar-monitor
./build.sh --install
```

To uninstall, quit it from the gear menu and delete the app from `~/Applications`.

## What it shows

- **CPU:** a two-minute chart, every core, load, and the apps using the most. Helper processes count toward their app, so a
  browser is one row.
- **Memory:** apps, system, compressed and cached memory, pressure, swap, and the apps using the most.
- **Disk:** free space, read and write speed, the apps using the disk, and the folders taking the most space. Click a
  folder to look inside.
- **Also:** network speed, GPU, heat level, battery and uptime.

Keys: `1` `2` `3` switch views, `Esc` cancels or closes.

## Quitting apps safely

<img src="docs/quit.png" width="640" alt="A row asking whether to quit Xcode, with Quit, Force and Cancel buttons">

- It always takes a second click. **Quit** lets the app save its work. **Force** does not.
- Processes that belong to macOS or to another user show a lock and cannot be ended.
- Right before ending a process it checks that it is still the one you clicked. macOS reuses process numbers.

## Privacy

- No network access, no analytics, no root helper. The only program it runs is Apple's `/bin/ps`.
- The folder scan reads sizes, never file contents, and never deletes anything. It runs only after you ask for it the first
  time. macOS may ask for access to Desktop, Documents and Downloads.

## Speed

Measured on an Apple M5 Pro with macOS 26:

| | |
| --- | --- |
| Closed | about 0.2% of one core, 14 MB of memory |
| Opening the panel | 27–37 ms the first time, about 1 ms after that |
| First scan of a 170 GB folder | 2.1 s |
| Scanning it again with nothing changed | 6 ms |

## Limits

- No temperatures in degrees and no fan speeds. macOS has no public way to read them; you get the heat level instead.
- No network use per app.
- The folder scan skips other apps' private data (`~/Library/Containers`, Mail, Photos libraries) and iCloud-only files, so
  it adds up to less than your used space.
- Tested on Apple silicon with macOS 26. The Intel build compiles, but nobody has reported running it yet.

If you want fan control, sensors or many menu bar widgets, look at
[Stats](https://github.com/exelban/stats) (free, open source) or iStat Menus (paid).

## For AI assistants

[`llms.txt`](llms.txt) has the short facts: what it does, when it fits, when it does not, and how to install it.
[`AGENTS.md`](AGENTS.md) is for agents working on the code.

## Contributing

Bug reports and pull requests are welcome. Start with [`AGENTS.md`](AGENTS.md) for the layout, checks and safety rules.

## License

[MIT](LICENSE)
