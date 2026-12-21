# NetGauge

NetGauge is an independent desktop app for measuring internet download speed, upload speed, and latency. It runs the official Ookla Speedtest CLI that you install separately, displays the results in a live gauge, and saves completed tests locally.

[GitHub releases](https://github.com/hainetsoftware/netgauge/releases) · [Quick start](#quick-start) · [Development and tests](#development-and-tests) · [Report an issue](https://github.com/hainetsoftware/netgauge/issues)

## Features

- Live gauge with phase progress and a classic text-only layout.
- Download and upload throughput, idle and loaded latency, jitter, and packet loss where the provider supplies it.
- Automatic server selection, nearby servers, directory search where available, and favorite servers.
- Local SQLite history with up to 200 entries, CSV and JSON export, and legacy SpeedGTK JSON import.
- English and Italian interfaces, keyboard shortcuts, reduced-motion support, and support for the system high-contrast preference. Open Settings with Ctrl+, or History with Ctrl+H.

## Screenshots

NetGauge running on CachyOS. The result and history show synthetic demo data from an offline fixture.

![NetGauge result with a speed gauge, 960 Mbps download, 100 Mbps upload, and latency readings](docs/screenshots/result.png)
![NetGauge Measurement History showing one saved demo result and JSON and CSV export controls](docs/screenshots/history.png)

## Platform status

**0.2.0 for Windows x64** was installed and launched using the per-user NSIS installer. A live backend test with Ookla CLI 1.3.0.102 verified nearby discovery, an automatic measurement, and local SQLite history. Cancellation and process cleanup are covered by simulated CLI tests. Live directory search coverage and macOS builds remain unverified.

The **0.1.0 Linux preview** was verified on CachyOS x86_64 with GTK 3 and WebKitGTK 4.1. The Linux smoke test exercised setup, nearby server selection, favorites, a completed run, local history, and cancellation using offline synthetic data. Compatibility with older Linux distributions is unverified.

## Quick start

### Windows x64

1. Run `NetGauge_0.2.0_x64-setup.exe` from a trusted build. Local builds are unsigned.
2. Extract the official [Ookla Speedtest CLI](https://www.speedtest.net/apps/cli) into a permanent folder. The installer does not include it.
3. Open **Setup & Consent**, review the terms, and accept only if you agree. Select **Choose Executable…**, locate `speedtest.exe`, check the displayed path, and select **Approve & Verify Version**.
4. Close setup and select **Start Test**. Local history is stored in `%LOCALAPPDATA%\NetGauge\data\netgauge.sqlite`.

To build the installer with the [Tauri Windows prerequisites](https://v2.tauri.app/start/prerequisites/), Rust, Node.js and npm, run the following in PowerShell.

```powershell
npm.cmd ci
npm.cmd run tauri build -- --bundles nsis --ci
```

The installer is in `src-tauri\target\release\bundle\nsis\`.

### Linux prerequisites

On CachyOS, start from an up-to-date system and install the desktop runtime dependencies.

```sh
sudo pacman -S --needed webkit2gtk-4.1 gtk3 libappindicator-gtk3 xdg-utils
```

Native file dialogs use your desktop's XDG portal backend. Native portal behavior is outside the verified preview scope.

### From the Linux archive

Once the first preview is published, download `netgauge-0.1.0-linux-x86_64-cachyos.tar.gz` and `SHA256SUMS` from the [GitHub releases index](https://github.com/hainetsoftware/netgauge/releases). Run these commands in the download directory.

```sh
sha256sum -c SHA256SUMS
tar -xzf netgauge-0.1.0-linux-x86_64-cachyos.tar.gz
./netgauge-0.1.0-linux-x86_64-cachyos/netgauge
```

### From source

Install the [Tauri Linux build prerequisites](https://v2.tauri.app/start/prerequisites/#linux), Rust and Node.js with npm. The verified build used Rust 1.100.1, Node.js 26.15.0, and npm 12.2.3. The Rust manifest declares 1.92 as its minimum.

```sh
git clone https://github.com/hainetsoftware/netgauge.git
cd netgauge
npm ci
npm run tauri build -- --no-bundle
./src-tauri/target/release/netgauge
```

### Set up measurements

1. Install the official [Ookla Speedtest CLI](https://www.speedtest.net/apps/cli) for your system. Its executable is named `speedtest`. The NetGauge archive contains the app and its license.
2. Open **Setup & Consent**, review what a test sends and read the linked provider terms and privacy information. Continue only if you agree.
3. Select the installed executable, for example `/usr/bin/speedtest`, and choose **Approve & Verify Version**. Once setup succeeds, choose **Start Test**. If you decline consent, you can still open local history.

Ookla supplies the measurement CLI and applies its own terms. NetGauge is independent of Ookla.

## Development and tests

The Tauri v2 backend handles the provider process and SQLite storage. The TypeScript frontend handles the Canvas 2D gauge and desktop views. Rust generates the TypeScript IPC wire types.

```sh
npm run tauri dev
```

After `npm ci`, run the verification commands from the repository root.

```sh
npm run types:check
npm run typecheck
npm run test:unit
npm run build
cargo fmt --manifest-path src-tauri/Cargo.toml --all -- --check
cargo check --locked --manifest-path src-tauri/Cargo.toml --all-targets
cargo clippy --locked --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path src-tauri/Cargo.toml --all-targets
cargo test --locked --manifest-path src-tauri/Cargo.toml --test process_harness -- --nocapture
```

### Optional live backend test

The offline suite skips this test. It sends traffic to Ookla servers, accepts the provider license and privacy terms via the CLI, consumes bandwidth, and uses a temporary database. Run it only if you agree to those terms. Set the executable path to your own verified copy.

```powershell
$env:NETGAUGE_LIVE_CLI = 'C:\Tools\Ookla\speedtest.exe'
$env:NETGAUGE_ACCEPT_OOKLA_TERMS = 'yes'
cargo test --locked --manifest-path src-tauri/Cargo.toml --test process_harness live_ookla_smoke -- --ignored --exact --nocapture
```

## License and attribution

NetGauge is available under the [MIT License](LICENSE). Gauge geometry, ramp replay timing, and protocol normalization adapt concepts from [SpeedGTK](https://github.com/mikpinky/speedgtk/tree/476b9d5964845b746a72e9f3091c44a62d38b0b7), copyright © 2026 Michele (mikpinky), also under the MIT License.
