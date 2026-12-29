---
description: Hybrid script and agent workflow for characterizing PCSS wireless-tether cameras with scripts/pcss-probe-kit.py and promoting public-safe evidence.
status: reference
read-when: Characterizing a PCSS wireless-tether camera body or firmware revision, running census diffs or capture matrices, or promoting probe findings into evidence docs and manifests.
---

# PCSS camera probe workflow

`scripts/pcss-probe-kit.py` wraps `camera-initiator` for repeatable PTP/IP
wireless-tether characterization. It handles temporary manifest generation,
retained-session execution, compressed wire reassembly, binary decoding, media
inspection, contact-sheet assembly, and guaranteed camera restoration.

Camera characterization works best as a hybrid loop. The script owns mechanical
capture, decoding, diffing, and teardown so every run is repeatable and leaves
the camera clean. An operator or agent drives the interactive steps: switching
physical camera modes, interpreting mode-dependent error codes, recognizing
hardware-locked dials, inspecting visual contact sheets, and deciding which
follow-up probe to run next.

## Prerequisites

1. Build `camera-initiator` once from the repository root:

```sh
cargo build -p camera-initiator
```

2. Ensure Python 3.10 or newer is available with PyYAML (`yaml`). Install
   Pillow (`PIL`) if you want `visual-sheet` to stitch labeled contact sheets;
   without Pillow the script still saves every individual JPEG frame.
3. Have the camera on the same routed network as the host. Pass `--camera
   CAMERA_IP` for explicit unicast targeting, or omit `--camera` when the
   selected manifest declares IPv4 subnet-directed broadcast discovery (use
   `--interface NAME` to choose the outbound interface).
4. Choose a disposable output directory outside the tracked source tree (for
   example `/tmp/pcss-probe`) so raw traces, serials, and captured images never
   enter Git.
5. For physical rear-LCD verification during `visual-sheet`, optionally pass
   `--webcam-cmd "<command>"`, where the command prints JPEG bytes to standard
   output. The argument is split with `shlex.split` without a shell, so
   pipelines or redirections require wrapping in `sh -c '...'`. Use
   `--webcam-timeout` (default `20` seconds) to bound external capture time.

See [REAL_CAMERA_PTPIP.md](REAL_CAMERA_PTPIP.md) for `camera-initiator` flags,
session plan rules, and PCSS handshake behavior.

## Stage 1: Baseline census and mode diffs

Start every camera body or firmware check with a read-only `census` run. The
subcommand runs `GetDeviceInfo` (`0x1001`) to discover all advertised property
codes, then queries `GetDevicePropDesc` (`0x1014`) across the full list in one
retained session and writes `census.json`, `trace.jsonl`, and
`observation.jsonl`.

```sh
python3 scripts/pcss-probe-kit.py census \
  --camera CAMERA_IP \
  --manifest packages/camera-config-data/fuji/gfx100ii/gfx100ii.consolidated.yaml \
  --manufacturer packages/camera-config-data/fuji/fuji.yaml \
  --terminal-name probe-host \
  --diff-against packages/camera-config-data/fuji/gfx100ii/evidence/probe/2026-05-27-ptp-evidence-wireless-stills.jsonl \
  --catalog packages/camera-config-data/fuji/catalog/tether-app-ff0018.candidates.json \
  --output-dir /tmp/pcss-probe/stills-afs
```

`--diff-against` accepts a prior `census.json`, a `camera-initiator` JSONL
trace, or a committed `camera-observation/v1` probe bundle. Volatile clock
property `0x5011` is ignored by default (pass `--include-clock` to include it).
Optional `--catalog` enriches property codes with candidate and native names
from a `camera-static-candidates/v1` file.

Repeat `census` after each physical camera mode change (for example Stills
AF-S, Stills MF, and Movie mode), passing the previous mode's `census.json` to
`--diff-against`. Review the `unlocked`, `locked`, and `changed` buckets before
running any write probes.

## Stage 2: Interactive anomaly triage

Use the census diff and short targeted checks to separate protocol rules from
body state before running broad sweeps:

- **Pre-start ordering constraints:** Some properties only take effect when set
  before `startLiveView` (`0x101C`), such as `0xD174` (`liveViewImageSize`).
  Put these under `pre_start_props` in `visual-sheet` specs rather than setting
  them after live view has started.
- **Focus-mode-dependent triggers:** Properties like `0xD208` behave
  differently across `AF-S`, `AF-C`, and `MF` (for example `0x0200` `S1ON`
  versus `0xA000` `INSTANTAF` in `AF-S`). Record the active `0x500A` value with
  every focus probe.
- **Hardware-locked dials and selectors:** Physical switches such as focus mode
  (`0x500A`) or stills/movie selector (`0xD037`) may reject remote writes with
  `0x2002` or read-only descriptors while overridden by hardware controls.
  Confirm the dial position visually instead of treating the error as missing
  firmware support.
- **Card-slot and storage gating:** Storage and slot selectors (such as
  `0xD24E` or `0xD20C`) depend on which card slots are populated and formatted.
  Check `0xD20D` (remaining capacity) before and after capture trials to confirm
  whether images remain on card after `DeleteObject` (`0x100B`).

## Stage 3: Write sweeps, capture matrices, and visual sheets

### Reversible write sweep (`write-sweep`)

Write a YAML spec listing each property to test with its `test_value`,
`restore_value`, and optional `kind` (`u8`, `u16`, `u32`, `i16`, `i32`, `str`):

```yaml
entries:
  - prop: "0x5007"
    name: aperture
    test_value: 400
    restore_value: 280
    kind: u16
  - prop: "0xd395"
    name: focusArea
    test_value: "0,0,4"
    restore_value: "3,2,4"
    kind: str
```

Run the sweep:

```sh
python3 scripts/pcss-probe-kit.py write-sweep \
  --camera CAMERA_IP \
  --spec /tmp/pcss-probe/sweep.yaml \
  --output-dir /tmp/pcss-probe/sweep-run
```

For each entry, the kit queries the descriptor (`0x1014`), reads the baseline
value (`0x1015`), writes `test_value` (`0x1016`), reads back, writes
`restore_value`, and reads back again. A final restore pass and `0x1007`
empty-queue check run in session, with a `finally` fallback session if the main
session aborts early.

### Capture matrix (`capture-matrix`)

Write a YAML spec of shoot trials and top-level `restore` properties:

```yaml
restore:
  "0xd018": { value: 2, kind: u16 }
  "0xd1b2": { value: 7, kind: u16 }
trials:
  - name: jpeg-s-normal
    set_props:
      "0xd018": { value: 3, kind: u16 }
      "0xd1b2": { value: 7, kind: u16 }
    image_size: "4000x3000"
    fetch_thumb: true
    fetch_object: true
    check_card_capacity: true
  - name: heic-s-normal
    set_props:
      "0xd018": { value: 3, kind: u16 }
      "0xd1b2": { value: 18, kind: u16 }
    image_size: "4000x3000"
    fetch_thumb: true
    fetch_object: true
    check_card_capacity: true
```

Run the matrix:

```sh
python3 scripts/pcss-probe-kit.py capture-matrix \
  --camera CAMERA_IP \
  --spec /tmp/pcss-probe/capture.yaml \
  --output-dir /tmp/pcss-probe/capture-run
```

Each trial executes `configure -> shutter -> hold -> enumerate (0x1007) ->
ObjectInfo (0x1008) -> optional GetThumb (0x100A) / GetObject (0x1009) ->
DeleteObject (0x100B) -> restore` in one retained session. For large RAW objects
pass `--max-frame-bytes 268435456` or set `fetch_object: false` to test queue
draining without transferring full files.

The summary reports decoded `ObjectInfo` fields, wire durations and throughput
(`Mbps`), JPEG `SOF` precision, subsampling, ICC and EXIF color space markers,
HEIC ISO BMFF `hvcC` profile/chroma/bit-depth and `colr`/`nclx` CICP tags, and
`0xD20D` pre-shutter, post-shutter, and post-delete capacity samples.

### Visual contact sheet (`visual-sheet`)

Write a YAML spec for live-view (`0x9018`), hardware scope (`0xD2A1`, `0xD2A2`,
`0xD2A3`, `0xD2A8`), and optional webcam captures:

```yaml
pre_start_props:
  "0xd174": { value: 1, kind: u16 }
restore:
  "0xd01b": { value: 1, kind: u16 }
  "0xd174": { value: 2, kind: u16 }
steps:
  - name: zoom-1x
    set_props:
      "0xd01b": { value: 1, kind: u16 }
    settle_ms: 400
    poll_live_view: true
    scopes: ["0xd2a1"]
  - name: zoom-2x
    set_props:
      "0xd01b": { value: 2, kind: u16 }
    settle_ms: 400
    poll_live_view: true
```

Run the capture:

```sh
python3 scripts/pcss-probe-kit.py visual-sheet \
  --camera CAMERA_IP \
  --spec /tmp/pcss-probe/visual.yaml \
  --output-dir /tmp/pcss-probe/visual-run
```

Individual JPEGs are saved under `frames/`. When Pillow is installed, a labeled
`contact-sheet.jpg` is written for fast visual inspection of zoom crops, pan
offsets, focus-motor movement (`0xD171`), and hardware scopes.

## Stage 4: Mandatory restore check and offline trace analysis

Before ending a probing session, verify two invariants:

1. Every mutated property returned to its baseline value in the final readback.
2. The final `GetObjectHandles` (`0x1007`) queue count is `0`.

Every mutating subcommand runs a `finally` fallback restore session on failure,
and `capture-matrix` drains leftover handles in that fallback. If a network
drop interrupts the camera mid-session, re-run `parse-trace` on the saved trace
to inspect the last committed state and confirm camera settings on the body.

Use `parse-trace` offline (no camera required) to inspect any saved
`camera-initiator` JSONL trace:

```sh
python3 scripts/pcss-probe-kit.py parse-trace /tmp/pcss-probe/run/trace.jsonl --mode summary
python3 scripts/pcss-probe-kit.py parse-trace /tmp/pcss-probe/run/trace.jsonl --mode census --json
python3 scripts/pcss-probe-kit.py parse-trace /tmp/pcss-probe/run/trace.jsonl --mode diff \
  --diff-against /tmp/pcss-probe/baseline/census.json
python3 scripts/pcss-probe-kit.py parse-trace /tmp/pcss-probe/run/trace.jsonl --mode objects
python3 scripts/pcss-probe-kit.py parse-trace /tmp/pcss-probe/run/trace.jsonl --mode inspect-media \
  --extract-dir /tmp/pcss-probe/extracted
```

## Stage 5: Promoting findings into public evidence and manifests

Raw traces, images, and contact sheets stay outside Git. Promote verified
conclusions into tracked repository files in this order:

1. Write a dated public-safe evidence note under
   `packages/camera-config-data/<brand>/<model>/evidence/` summarizing exact
   firmware version, camera mode, response codes, decoded descriptors, timing
   bounds, and scope limits. Omit hostnames, IP addresses, user paths, serial
   numbers, and raw media bytes.
2. Cite the new evidence entry in the body manifest (`<model>.yaml`) and apply
   manifest updates (using `camera-config-generate` for bulk intake per
   [../CONTRIBUTING.md](../CONTRIBUTING.md)).
3. Regenerate any consolidated manifest artifact when a body maintains one:

```sh
scripts/regenerate-gfx100ii-consolidated.sh
scripts/regenerate-gfx100ii-consolidated.sh --check
```

4. Run the repository hygiene and doc linters before opening a PR:

```sh
scripts/lint-docs.sh
scripts/lint-public.sh
scripts/lint-commit-messages.sh origin/main..HEAD
```
