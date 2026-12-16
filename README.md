# chuniio-wine-bridge

Experimental Linux bridge for the RPunithm Chunithm controller. One native process reads the controller through HIDAPI's `hidraw` backend and can expose input through either (or both of):

1. a file-backed shared-memory interface consumed by the Wine `chuniio.dll`; and
2. an optional loopback WebSocket adapter for WebSekai `chuni-keyboard` clients.

The native process owns all HID access. The Windows DLL does not access USB/HID. The WebSocket adapter is experimental and has not been verified against a real browser and controller.

## Current scope

| Area | Scope |
| --- | --- |
| Host | x86 / x86_64 Linux |
| Controller | RPunithm `VID:PID 1973:2001`, interface 2 |
| HID input | Strictly accepts 45-byte reports; publishes 32 pressure channels, air sensor and buttons |
| Wine DLL | x86 and x64 PE, `chuniio` API `0x0102` |
| Slider LEDs | 32 logical zones, 31 physical LEDs; zone 31 is padding |
| Air LEDs / card reader | Air LED data is retained for compatibility but not output on the verified ToF controller; card reader is not implemented |
| WebSocket | Optional `ws://127.0.0.1:24864/chuni`; WebSekai frame compatibility is experimental |

## Choose an integration

### Wine game integration (shared file)

Linux `bridge` publishes input snapshots to `/dev/shm/chuni_bridge_probe` by default. The Wine DLL maps that **same backing file** through `Z:\dev\shm\chuni_bridge_probe`, converts raw sensor order to game order, and publishes game LED data back through the LED region.

### Browser integration (WebSocket)

Start `bridge --web` to expose the WebSocket endpoint on loopback. The adapter sends input snapshots to the client and accepts LED frames, which are published into the shared LED region and forwarded to the controller when LED forwarding is enabled.

Browser WebSocket connections include an `Origin`. The server rejects a request with an Origin unless it exactly matches `--web-origin`; set the option to the page's serialized origin (scheme, host and optional port), for example:

```sh
./target/release/chuni-bridge-probe bridge --web \
  --web-origin https://your-websekai-host.example
```

Replace the example with the actual page origin. The page currently expects port `24864`; changing `--web-port` requires a client that connects to that alternate port. The listener binds only to `127.0.0.1`, not LAN interfaces. Origin validation is a browser cross-site defense, not authentication against other local processes.

## Build and run

### Requirements

- Rust **1.89+**, Cargo, a C toolchain and `pkg-config`.
- HIDAPI development files exposing `hidapi-hidraw.pc`.
- Read/write permission for the controller's interface-2 `/dev/hidraw*` node.
- Optional DLL build: Clang/LLVM tools (`lld-link`, `llvm-nm`, `llvm-dlltool`), Python 3.9+, and a Wine development tree with Windows headers.

Check the native dependency and build:

```sh
pkg-config --modversion hidapi-hidraw
cargo build --locked --release
./target/release/chuni-bridge-probe --help
```

Do not run the bridge or game as root. The repository provides a udev rule scoped to the target controller interface:

```sh
sudo install -Dm644 packaging/udev/70-rpunithm-slider.rules \
  /etc/udev/rules.d/70-rpunithm-slider.rules
sudo udevadm control --reload-rules
```

Replug the controller to apply the rule. For a one-time diagnostic, grant access to the currently enumerated node instead of making it world-writable:

```sh
sudo setfacl -m "u:$(id -un):rw" /dev/hidrawN
```

### Inspect and start the controller bridge

```sh
./target/release/chuni-bridge-probe hid-list
./target/release/chuni-bridge-probe hid-read --reports 20 --duration-secs 10
./target/release/chuni-bridge-probe bridge
```

The bridge retries when hardware is unavailable, requires valid 45-byte reports, and clears input after a report timeout. It forwards LED updates by default; use `bridge --no-leds` for input-only tests. `--device-path` pins a specific enumerated path and can prevent recovery after a `hidraw` renumber. Pressing Ctrl+C publishes an offline, zero-input snapshot.

Optionally observe the shared-memory input from another terminal:

```sh
./target/release/chuni-bridge-probe read --require-live --duration-secs 10
```

### Build and configure the Wine DLL

```sh
WINE_ROOT=/absolute/path/to/wine-development-tree
sh tools/build_chuniio.sh "$WINE_ROOT"
```

Outputs are `target/chuniio/{x86,x64}/chuniio.dll` and matching `chuniio-probe.exe`. Select DLL bitness based on the game process. Configure the loader's DLL path separately; these settings are read by this project's DLL:

```ini
[chuniio]
shmPath=Z:\dev\shm\chuni_bridge_probe

[io3]
test=0x31
service=0x32
coin=0x33
```

The default INI is `segatools.ini` in the process working directory. `CHUNI_BRIDGE_INI` selects another INI and `CHUNI_BRIDGE_PATH` overrides `shmPath`. The Wine process needs read/write access to the shared file because the DLL reads inputs and publishes LEDs. Ensure the Linux `--path` and Wine path refer to the same file.

## CLI overview

Run `chuni-bridge-probe <command> --help` for exact options.

| Command | Purpose | HID access |
| --- | --- | --- |
| `hid-list` | Enumerate target devices; `--all` shows all HID devices | Enumeration only |
| `hid-read` | Inspect reports and raw/game channel order | Read only |
| `bridge` | Publish live input, retry discovery and optionally forward LEDs / serve WebSocket | Reads input; may write LEDs |
| `produce` | Publish synthetic input for IPC tests | None |
| `read` | Observe shared-memory input and optionally LEDs | None |
| `hid-led` | Send a calibration pattern directly to the controller | Writes LEDs |
| `led-emit` | Publish synthetic LEDs to shared memory | None; bridge may forward them |

Useful bridge options: `--path`, `--retry-ms`, `--report-timeout-ms`, `--duration-secs`, `--device-path`, `--no-leds`, `--trace`, `--web`, `--web-port`, and `--web-origin`.

## LED calibration and safety

`hid-led` writes directly to hardware; stop other LED writers first, or run the bridge with `--no-leds`:

```sh
./target/release/chuni-bridge-probe hid-led --zone 7 --color ff0000 --hold-ms 3000
./target/release/chuni-bridge-probe hid-led --rainbow --hold-ms 10000
./target/release/chuni-bridge-probe hid-led --off
```

`led-emit` publishes synthetic LED state to the shared file; a running bridge with LED forwarding enabled can send it to hardware. Keep the LED region single-writer: do not publish from multiple game/DLL processes and `led-emit` simultaneously. The game DLL's color conversion differs from the calibration commands' `RRGGBB` input convention; see the source comments and verify color order on hardware.

The shared protocol is experimental v2 in a fixed 4096-byte file. Input and LED payloads use atomic words and bounded seqlock reads. The input writer holds a file lock to prevent multiple producers. Stop every reader and writer before deleting/replacing the file; existing mappings otherwise continue to reference the old inode. `hid-read --raw` may print card-related report bytes—review and redact logs before sharing.

## Validation

```sh
cargo fmt --all -- --check
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
```

The synthetic IPC self-test does not require a controller:

```sh
TEST_DIR="$(mktemp -d)"
./target/release/chuni-bridge-probe produce --path "$TEST_DIR/input" --duration-secs 8 &
PRODUCER_PID=$!
./target/release/chuni-bridge-probe read --path "$TEST_DIR/input" \
  --verify-synthetic --duration-secs 5
wait "$PRODUCER_PID"
rm -rf "$TEST_DIR"
```

Optional Wine checks are `tools/validate_wine.py` (shared mapping) and `tools/validate_chuniio.py` (DLL ABI/input/LED path); build their probes first with the scripts under `tools/`. `tools/validate_hid_wine.py` uses real hardware. Synthetic tests and unit tests do not constitute real browser, game, or hardware acceptance.

## Project layout

- `src/lib.rs`: shared-memory protocol, input parsing and LED packet layout.
- `src/main.rs`, `src/native.rs`, `src/native/`: CLI, HID access, bridge and LED utilities.
- `src/web.rs`: experimental loopback WebSocket adapter.
- `windows/`: Wine `chuniio.dll` implementation and exports.
- `tools/`: build, capture, validation and latency utilities.
- `packaging/udev/`: target-device permissions rule.

When reporting issues, include Linux/Rust/Wine versions, controller enumeration, DLL bitness, reproduction steps and redacted logs. Distinguish unit, synthetic, and operator-confirmed hardware/browser results.
