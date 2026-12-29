# ptpsim

`ptpsim` is a scriptable, open-source **camera-protocol simulator** and behavior
description engine. It loads camera behavior from manifest data. The engine
has no per-manufacturer code.

Any camera-control app can target any camera ptpsim supports. Manifest (camera
config) updates load at runtime. Full end-to-end scripting is possible for
testing and development.

ptpsim is the camera-behavior driver for https://fujikage.io. Anyone can add
new camera support or fix camera behavior bugs.

Browse [`docs/README.md`](docs/README.md) for the full documentation index.
Key guides: [`DESIGN.md`](DESIGN.md) (architecture),
[`docs/INTEGRATION.md`](docs/INTEGRATION.md) (FFI and verb grammar),
[`docs/MANIFEST_SCHEMA.md`](docs/MANIFEST_SCHEMA.md) (manifest schema),
[`docs/TRANSPORTS.md`](docs/TRANSPORTS.md) (transports and BLE socket),
[`docs/CONTAINER.md`](docs/CONTAINER.md) (service and container runtime),
[`docs/REAL_CAMERA_PTPIP.md`](docs/REAL_CAMERA_PTPIP.md) (driving a real
camera), and [`docs/CI.md`](docs/CI.md) (CI workflows and release assets).

<p>
<img src="docs/assets/ptpsim-tui.svg" width="800" alt="ptpsim operator TUI running in a terminal: a simulated GFX100 II in live view, with camera state, exposure properties, telemetry, and hotkey controls">
</p>

The operator TUI on a simulated GFX100 II.

## Using ptpsim

### Develop an app against a simulated camera

`./run` builds and serves a GFX100 II PTP/IP camera on loopback with the
committed manifest and fixtures. It is idempotent: if a healthy instance is
already listening, it prints its address instead of starting a second one.
`PTPSIM_*` environment variables override the profile, ports, and fixtures.

```sh
./run
```

`scripts/run-tui` attaches to the running service (starting `./run` first if
needed) and shows the operator TUI with live camera state.

```sh
scripts/run-tui
```

For tight integration with app development, register a state callback. Start
the service with `--state-callback http://host:port/path` (or
`PTPSIM_STATE_CALLBACK` via `./run`), or register at runtime on the control
endpoint:

```sh
curl -X POST http://127.0.0.1:8080/callbacks \
  -d '{"url":"http://127.0.0.1:8770/state"}'
```

The service then POSTs a JSON snapshot of the full camera state on every
change, debounced (150 ms) and fire-and-forget; it never blocks the PTP
responder path. A dev panel or test harness can host the receiving endpoint.

More: [tools/camera-sim-tui/README.md](tools/camera-sim-tui/README.md) and
[docs/CONTAINER.md](docs/CONTAINER.md).

### Run continuous App live view

```sh
PTPSIM_LIVEVIEW_FPS=60 ./run
```

The launcher cycles through 30 JPEGs from its default 640×480 frame set. The
service accepts either `PTPSIM_LIVEVIEW_FPS=60` or `--liveview-fps 60`.
The override applies to push connections and disables their simulated periodic
pauses. With no override, the service follows the manifest's timing. Omit the
override for poll connections, where the client requests each frame individually.
If the control port already has a healthy instance, `./run` reuses it at its
current cadence. The requested rate applies when starting a new instance.

Read `metrics.liveview_frames` from `GET /healthz` twice and divide the frame
count difference by the elapsed seconds to measure outgoing FPS. The TUI shows
this measurement. Each completed push frame or successful poll with image data
increments the counter. Command traffic contributes to the byte totals once.

### Exercise a wireless-tether download

```sh
PTPSIM_CONNECTION=wireless-tether PTPSIM_CONTROL_BIND=127.0.0.1:8081 \
  PTPSIM_PCSS_SHUTTER_ENQUEUE_COUNT=1 scripts/run-tui
```

Connect a PCSS client to `127.0.0.1:15740`. The discovery knock listener is
at `127.0.0.1:51562`. Set `PTPSIM_KNOCK_BIND=''` for a TCP-only launch.
Set `PTPSIM_LIVEVIEW_DIR=''` to let the selected connection supply its built-in
frames. The wireless-tether manifest provides 1024×768 JPEGs.

The command session begins with an empty queue. Use the
TUI's Shutter action (`1`) to enqueue each sample JPEG, or run the PCSS shutter
sequence from the client. The client enumerates handles with `GetObjectHandles`,
reads the JPEG, and acknowledges it with `DeleteObject`. The TUI reports the
transfer queue and completed count. The three bundled sample photos are copies
of frames 01, 13, and 24 from the 640×480 live-view sequence. Set
`PTPSIM_MEDIA_ROOT` to a media card directory containing your own JPEGs under
`DCIM/`.

For gallery previews, `GetObjectInfo` advertises the byte count returned by
`GetThumb`. The simulator looks for an embedded EXIF thumbnail near the start
of a JPEG or RAF preview. It can also use a small JPEG (up to 256 KiB) as its
own preview. A large JPEG without an embedded thumbnail stays available for
download without triggering an automatic full-size gallery fetch.

For a long-running demonstration, also set `PTPSIM_PCSS_REUSABLE_QUEUE=true`.
A successful PTP `OpenSession` starts with an empty queue. After the client
drains a capture with `DeleteObject`, a subsequent shutter can enqueue that
card handle again. Each handle can appear only once in the queue at a time.
Open the command session before using the TUI's Shutter action.

When invoking the service binary directly, pass
`--pcss-shutter-enqueue-count 1 --pcss-reusable-queue` to enable this behavior.
Without the reusable option, each card handle is available for enqueue once
per service run.

### Automate the simulator

`camera-simctl` is a CLI over the control HTTP endpoint (default
127.0.0.1:8080). It covers health checks, a sequence-numbered lifecycle trace
with a cursor, shutdown, and occurrence-scoped command-channel fault injection
(list, add, delete, clear) for testing failure handling. It also reads and
patches the simulated camera state, lists and runs manifest-backed actions,
advances a property to its next enumerated value, reads canonical observation
records with a cursor, reads connection lifecycles, and registers state-change
callbacks. The service also exposes `GET /state-overlays` (with optional
`?after=<cursor>`) to export recorded state-overlay history for replay. State
overlays and action requests are given inline (`--overlay`,
`--request`) or from a file (`--overlay-file`, `--request-file`). It prints the
response body and exits 3 when the control server returns a non-2xx status
(`--help` lists every exit status).

```sh
cargo run -p camera-simctl -- health
cargo run -p camera-simctl -- trace --after 0
cargo run -p camera-simctl -- fault list
cargo run -p camera-simctl -- state get
cargo run -p camera-simctl -- state patch --overlay '{"props":{"0x500d":125000}}'
cargo run -p camera-simctl -- advance-property 0x500D
cargo run -p camera-simctl -- actions list
cargo run -p camera-simctl -- observations --after 0
cargo run -p camera-simctl -- dated-card get
cargo run -p camera-simctl -- dated-card reset
```

For deterministic live-view still capture and image-transfer reconciliation,
enable the opt-in dated card fixture with `--dated-card-fixture` or
`--dated-card-config packages/fixtures/dated-card/burst-and-delayed.yaml` (or
at runtime with `PUT /control/dated-card`). It seeds a pre-shoot catalog with
decodable `capture_date` values, appends a numbered JPEG and RAW sibling after
each successful still release, and supports same-second bursts, missing files,
and delayed visibility. Reset it between runs with `POST /control/dated-card/reset`
or `camera-simctl dated-card reset`. See [docs/INTEGRATION.md](docs/INTEGRATION.md#opt-in-dated-card-fixture).

Run the bounded transfer teardown acceptance to verify a completed transfer,
graceful close, typed close failure, response timeout, abrupt transport loss,
and simulator-requested command abort:

```sh
scripts/acceptance-transfer-teardown.sh
```

The default fixture transfers about 40 MiB per case. Set
`PTPSIM_TRANSFER_SIZE` to a sparse logical size up to 64 GiB, or use
`PTPSIM_TRANSFER_SIZES` for several sparse objects whose combined size is
bounded at 64 GiB, and
`PTPSIM_TRANSFER_CASES` to a comma-separated subset when reproducing a
large-file run. For example, a single large case is
`PTPSIM_TRANSFER_SIZE=$((40*1024*1024*1024))
PTPSIM_TRANSFER_CASES=orderly scripts/acceptance-transfer-teardown.sh`.
Set `PTPSIM_TRANSFER_ARTIFACT_ROOT` to retain service logs, sparse media, and
a `results.json` summary after the run.

`--startup-state <file>` on the service applies a YAML/JSON state overlay
(schema `ptpsim-startup-state/v1`) before listeners serve. For `./run` or
`scripts/run-tui`, set `PTPSIM_STARTUP_STATE` to the overlay path. The fixture at
`packages/fixtures/startup-state/gfx100ii-iso-2000.yaml` is a runnable
example. `packages/fixtures/startup-state/gfx100ii-memory-card-slot1-empty.yaml`
starts the GFX100 II in its manifest-declared `memoryCardSlot1Empty` state, in
which App image import answers `0x2019`.

To emulate BLE discovery, pairing, and Wi-Fi AP handoff without a Bluetooth
radio, pass both `--ble-bind` and `--ble-scenario` (or `PTPSIM_BLE_BIND` and
`PTPSIM_BLE_SCENARIO` via `./run`). See
[`docs/TRANSPORTS.md`](docs/TRANSPORTS.md#4-ble-socket-implemented-opt-in) for
the loopback protocol and scenario fixtures.

To select live-view JPEGs from a state file, configure fixture directories at
launch with repeatable `--liveview-fixture ID=DIR` options. The selector is an
identifier made of ASCII letters, digits, hyphens, or underscores. Each named
directory must contain at least one `.jpg` frame. The service loads them in
filename order before accepting requests.

```sh
card=$(mktemp -d)
cargo run -p camera-sim-service -- \
  --manifest packages/camera-config-data/fuji/gfx100ii/gfx100ii.consolidated.yaml \
  --connection wireless-tether --media-root "$card" \
  --liveview-fixture 4x3=packages/fixtures/liveview/640x480 \
  --liveview-fixture 3x2=packages/fixtures/liveview/720x480 \
  --liveview-fixture 16x9=packages/fixtures/liveview/768x432 \
  --startup-state packages/fixtures/startup-state/gfx100ii-liveview-4x3.yaml
```

The example state file sets `liveview_fixture: 4x3`. While the service is
running, `camera-simctl state patch --overlay '{"liveview_fixture":"16x9"}'`
changes the source for the next frame selected by the service. Reapplying a
fixture starts its sequence from the first JPEG. An overlay that omits the
selector keeps the current source. An unknown identifier rejects the entire
overlay. File paths are supplied at launch only. When startup omits a selector,
`--liveview-dir` and the connection's built-in fixtures retain their existing
precedence. Use the JPEGs on the wire to verify the selected frame set.
`GET /state` reports camera state. The patch reply reports whether it applied
a fixture selection.

The 3:2 and 16:9 fixture JPEGs are solid-color images for layout and decoding.
They were generated with ImageMagick 7.1.2-35 from the repository root.

```sh
magick -size 720x480 'xc:#286348' -strip -sampling-factor 4:2:0 -quality 85 \
  packages/fixtures/liveview/720x480/frame_01.jpg
magick -size 768x432 'xc:#4a3976' -strip -sampling-factor 4:2:0 -quality 85 \
  packages/fixtures/liveview/768x432/frame_01.jpg
```

The wire regression is `cargo test -p camera-sim-service --test smoke
pcss_liveview_selects_configured_fixtures`. It decodes the JPEGs from the
camera connection after applying the fixture selectors.

For CI, build the container image:

```sh
docker build -t ptpsim:local .
```

The ports contract is in [docs/CONTAINER.md](docs/CONTAINER.md).

### Drive a real camera for protocol work

`camera-initiator` is a headless probe that loads the same manifests and uses
the same shipping codecs and executors an app gets through the FFI. Editing
YAML and rerunning exercises the real protocol program.

```sh
cargo run -p camera-initiator -- \
  --camera CAMERA_IP \
  --manifest packages/camera-config-data/fuji/gfx100ii/gfx100ii.yaml \
  --manufacturer packages/camera-config-data/fuji/fuji.yaml \
  entry --to shooting/stills
```

It supports `entry`, `action`, `switch`, `probe`, `session`,
[`verify-capabilities`](docs/CAPABILITY_VERIFICATION.md), and
[`experiment`](docs/CAMERA_EXPERIMENTS.md) commands, PCSS wireless-tether
discovery, `--then` action chaining, and bounded probe plans. It writes
traces plus `camera-observation/v1` JSONL bundles.
The restricted [`usb-inventory` command](docs/USB_INVENTORY.md) retains the
advertised DeviceInfo inventory from an explicitly selected raw USB device.

Safety: it sends commands to a real camera. Use a body and media card whose
state may safely change.

More: [docs/REAL_CAMERA_PTPIP.md](docs/REAL_CAMERA_PTPIP.md).

## Layout

```
crates/
  ptp-core                PTP/IP packet codecs, containers, object/property encoders
  camera-config           manifest schema, validation, queries, bundle->proposal generator
  camera-media-store      camera SDcard model, object handles, thumbnails
  camera-sim              generic responder engine + scripting runtime
  protocol-primitives     concern-organized framing/quirk/establishment primitives
  camera-protocol-ffi     UniFFI bindings (Swift, Kotlin, Python)
services/
  camera-sim-service      tokio service: PTP listeners + control HTTP
tools/
  camera-initiator        headless real-camera PTP/IP probe over the shipping engine
  camera-simctl           CLI over the control API
  camera-sim-tui          TUI for local app testing
  golden                  golden-packet capture fixtures for codec tests
  uniffi-bindgen          host-only UniFFI binding generator CLI
packages/
  camera-config-data      manifest schema, golden packets, captured camera manifests
  camera-protocol-python  Python bindings for camera-protocol-ffi
  fixtures                small redistributable media fixtures
```

## Build and test

```sh
cargo test            # Rust workspace
```

## License

Dual-licensed under MIT OR Apache-2.0.

## Contributing

Inspect the scoped [public camera capability inventory](packages/camera-config-data/camera-compatibility-v1.json)
or read the plan for [camera protocol knowledge](docs/plans/camera-knowledge.md).

To change existing manifest config, I need to see data, namely wire evidence. A
TSV of a pcap is fine. Part of the reason this project exists is because even
manufacturer SDKs don't get this exactly right.

Any code submissions need to have test coverage. All contributions must be under
the same license.
