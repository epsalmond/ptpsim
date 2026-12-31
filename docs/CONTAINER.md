---
description: The camera-sim-service container image: supported platforms, runtime port contract, and publication guidance.
status: reference
read-when: Building, publishing, or running the simulator container, or wiring it into integration tests.
---

# Container image

`camera-sim-service` is the deployable PTP/IP responder. The project image
supports `linux/amd64` and `linux/arm64`; the arm64 binary is cross-compiled,
not compiled under CPU emulation.

The repository does not designate a registry or publish images. GitHub Actions
validates the `Dockerfile` with a two-platform dry run in
[`.github/workflows/oci-image.yml`](../.github/workflows/oci-image.yml) (see
[CI.md](CI.md)). Downstream automation owns building and publishing images.
Publishers should build an exact source revision, preserve its full commit in
the `org.opencontainers.image.revision` label, and give consumers an immutable
reference such as a digest.

## Runtime contract

The default command starts the baked GFX100 II app-connection profile. The
image exposes the following ports; a listener is active only when the selected
manifest connection and command-line options require it.

| Port | Transport | Role |
| --- | --- | --- |
| `55740` | TCP | App PTP/IP command |
| `55741` | TCP | App PTP/IP events |
| `55742` | TCP | App live view |
| `15740` | TCP | PCSS PTP/IP command |
| `51562` | UDP | Optional PCSS discovery knock |
| `8080` | TCP | Control HTTP |

The process runs as numeric uid/gid `65532`. `GET /healthz` returns HTTP 200
after the service is ready. The image healthcheck calls that endpoint on its
default loopback control bind. The default media root contains the three JPEGs
from `packages/fixtures/gfx100ii/`, also used by the local launcher.

The default control bind is container-local. Publish the port and override the
bind when the host or another container must reach it:

```sh
docker run --rm \
  -p 127.0.0.1:55740:55740 \
  -p 127.0.0.1:8080:8080 \
  ptpsim:local \
    --manifest /etc/ptpsim/gfx100ii.consolidated.yaml \
    --media-root /var/lib/ptpsim/media-root \
    --profile fuji/gfx100ii \
    --connection app \
    --command-bind '[::]:55740' \
    --control-bind '0.0.0.0:8080' \
    --liveview-dir /etc/ptpsim/liveview/640x480
```

Set `PTPSIM_LIVEVIEW_FPS=60` or add `--liveview-fps 60` to run the App push
stream at 60 FPS continuously.
With this option, the service bypasses the manifest's synthetic pauses and
skips missed intervals when a client falls behind.
To switch between named local JPEG frame sets from `--startup-state` or
`PATCH /state` (`liveview_fixture`), repeat `--liveview-fixture ID=DIR` (each
`ID` must be unique and use ASCII alphanumerics, `-`, or `_`, and `DIR` must
contain at least one `.jpg` file).

For an opt-in in-memory BLE GATT responder over newline-delimited JSON (see
[TRANSPORTS.md](TRANSPORTS.md#4-ble-socket-implemented-opt-in)), pass
`--ble-bind <addr>` and `--ble-scenario <file>` together (for example
`packages/fixtures/ble/gfx100ii-pair-handoff.yaml`). The local `./run` wrapper
accepts `PTPSIM_BLE_BIND` and `PTPSIM_BLE_SCENARIO` and forwards both flags.
Binding `--ble-bind` to a non-loopback address (such as `0.0.0.0:55750` when
publishing the port from a container) also requires `--ble-allow-non-loopback`,
because the BLE socket protocol is unauthenticated and can arm the PTP/IP init
gate.

For a reusable transfer demonstration on the `wireless-tether` connection,
pass `--pcss-shutter-enqueue-count 1 --pcss-reusable-queue`. You can also set
`PTPSIM_PCSS_REUSABLE_QUEUE=true` in the container environment and pass the
positive enqueue count on the command line. Use transferable card media under
the media root. Each successful PTP session starts with an empty queue, and
later shutters can enqueue media handles that were drained. The default
startup-seeded and finite shutter-fed queue policies keep their existing
behavior.

The service writes its canonical observation log to
`<media-root>/.ptpsim/observations-<file-id>.jsonl`, where `<file-id>` comes
from `--instance-id` (`local` by default, replacing any character outside ASCII
alphanumerics, `-`, and `_` with `_`). `ObservationRecorder::open` opens the
bundle append-only across restarts: it validates the existing header and
records, appends new entries with continuing ordinals, and fails closed if an
existing file is partial, corrupt, or has a different bundle header. Reusing a
`--media-root` and `--instance-id` therefore preserves `GET /observations?after=<cursor>`
continuity, and readers inspecting the file or querying `GET /observations`
without `after` see earlier sessions too. Pass a distinct `--instance-id`, use
a separate `--media-root`, or remove the prior file to start a fresh log. The
media scanner skips the reserved `.ptpsim/` directory (case-insensitively) and
rejects file links into it, so observation logs never enter the camera gallery
or shutter queue.

The local `./run` launcher intentionally defaults `PTPSIM_MEDIA_ROOT` to
`packages/fixtures/gfx100ii` and `PTPSIM_INSTANCE_ID` to `local`, which writes
to `packages/fixtures/gfx100ii/.ptpsim/observations-local.jsonl` (ignored by
`.gitignore`). Override `PTPSIM_MEDIA_ROOT` with a scratch directory or set a
per-run `PTPSIM_INSTANCE_ID` when isolating runs.

For deterministic still-capture and burst reconciliation on the `app`
connection, pass `--dated-card-fixture` (or set `PTPSIM_DATED_CARD_FIXTURE=true`)
or mount a YAML/JSON scenario with `--dated-card-config <file>` (example at
`packages/fixtures/dated-card/burst-and-delayed.yaml`). Reset the scenario
between runs with `POST /control/dated-card/reset` or restore the static
`--media-root` scan with `DELETE /control/dated-card`. Ordinary file-backed
cards and PCSS queue behavior stay unchanged when the fixture is not enabled.

## Sentry error reporting

Set `SENTRY_DSN` to report panics and error-level tracing events to Sentry.
`SENTRY_ENVIRONMENT` and `SENTRY_RELEASE` label the events. An unset, empty,
or invalid DSN disables reporting. Reports include stack frames and omit
messages, payloads, tracing fields, and request data. Reports are rate-limited
per process. Shutdown allows up to two seconds for pending reports.
The image keeps function names and source line tables for stack traces.

## Startup state

`--startup-state` accepts a read-only bind-mounted YAML or JSON state overlay.
The file is applied before any listener begins serving traffic. The public
schema is `ptpsim-startup-state/v1`; the repository fixture at
`packages/fixtures/startup-state/gfx100ii-iso-2000.yaml` is a runnable example.

```sh
docker run --rm \
  -v "$PWD/packages/fixtures/startup-state/gfx100ii-iso-2000.yaml:/fixtures/startup.yaml:ro" \
  ptpsim:local \
    --manifest /etc/ptpsim/gfx100ii.consolidated.yaml \
    --media-root /var/lib/ptpsim/media-root \
    --profile fuji/gfx100ii \
    --connection app \
    --startup-state /fixtures/startup.yaml \
    --liveview-dir /etc/ptpsim/liveview/640x480
```

## Local build

The Dockerfile remains self-contained for public contributors:

```sh
docker build -t ptpsim:local .
```

Publishers may supply a compatible prebuilt toolchain image through the
`BUILDER_IMAGE` build argument, but that optimization is not required for a
local build.
