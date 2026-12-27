---
description: Run, compare, and share reduced camera experiment results offline.
status: reference
read-when: Running the reviewed read-only camera mapping experiments.
---

# Camera experiments

The [experiment catalog](../packages/camera-config-data/camera-experiment-plans-v1.json)
contains reviewed read-only steps and their reference expectations. A plan
describes one connection ceremony and operating mode. Open the normal session
before running its reads. Use a confirmed model and an already supported
connection to select a plan. Source paths resolve against the same ptpsim
revision as the catalog. The reference scope describes the evidence. A
comparison against another camera does not extend that scope.

The catalog uses schema `camera-experiment-plans/v1`. Each plan has an immutable
`id`, a reference manufacturer, model and firmware (null when unspecified), a
stable manifest `model_id`, transport, connection, mode, and ceremony. The
ceremony gives the mechanism, activity ID, activity version, and framing. Read
each plan's guidance. A screen marked `unknown` needs confirmation from the
operator before screen prompts can appear.
The daemon-attached plan has no manifest activity and uses the typed
`transaction` seam.
Each step has a stable lower-hyphen `step_id`, phase, kind and expected shape.
The first step records whether the normal connection succeeded. An optional
step covers a descriptor read and can be skipped if the selected manifest
does not declare it. Read steps carry PTP operation and parameter codes as JSON
integers. Keep commands allowlisted independently of imported documents. A
revised experiment with different reads or expected observations gets a new ID.

The aperture experiment samples the setting before a physical adjustment,
after the adjustment, and after the operator restores the original value.
Note the original setting before making the change. If the camera's control
is unavailable, skip the change. If the session fails after an adjustment,
restore the setting at the camera before closing the run. No experiment step
writes a property, takes a picture, changes mode, or reads media. The App
and X-A7 status replies can be differential. Zero records can be a complete
successful reply.

A `camera-experiment-run/v1` result records a plan ID, a run ID, target kind
(`camera` or `simulator`), target identity and scope, and reduced measurements
keyed by step ID. Capture response codes, decoded shapes, and the aperture
values needed for the three-phase comparison. The optional
`ptp_device_version` on a DeviceInfo step is the protocol dataset's version
string. Camera firmware has its own source. A supplied camera firmware comes
from the operator, and the native simulator uses its loaded manifest. Without
a verified camera firmware declaration, that scope stays unknown. See the
[USB inventory guide](USB_INVENTORY.md) for the DeviceInfo distinction. Do not
include device serials, raw payloads, network addresses, or image data. Status
`missing` covers a skipped measurement. Transport and decoding errors remain
visible as distinct statuses. A cancellation can leave partial measurements.
Separate fields record the reason the run ended and the cleanup result. A
`restoration_pending` checkpoint means the original aperture may still need
to be restored.
Keep optional operator answers in separate records linked to the run and
step, with the observer and any uncertainty identified. A screen photo can
inform the operator's local answer. Keep the photo outside the run artifact.

A `camera-experiment-profile/v1` result reports per-check `same`, `different`
and `missing` findings. Award one point per matching check, zero for a measured
difference, and no point or denominator contribution for missing evidence.
Aperture values are local to that camera and lens. Compare the change and
restoration relationships instead of comparing one camera's numerical setting
to another's. A result with missing evidence is incomplete even if every
measured check matched. Scores are descriptive. They do not predict supported
commands or grant control to an initiator.

The CLI keeps a simulator run distinct from a camera run. Retain raw protocol
traces separately through the
[canonical observation loop](plans/canonical-observation-loop.md) when needed
for replay. Review the reduced public evidence before using a result to
propose a manifest change. A simulator run exercises the fixture.

## Offline use

Inspect the same catalog that the initiator and other clients read.

```sh
cargo run -q -p camera-initiator -- experiment catalog
cargo run -q -p camera-sim-tui -- --experiment-plans
```

For a reference run, start the GFX100 II simulator on the local PCSS connection.
Choose a new directory for the media fixture.

```sh
manifest=packages/camera-config-data/fuji/gfx100ii/gfx100ii.yaml
mkdir -p experiment-media
cargo run -q -p camera-sim-service -- \
  --manifest "$manifest" --connection wireless-tether \
  --command-bind 127.0.0.1:15740 \
  --knock-bind 127.0.0.1:51562 --control-bind 127.0.0.1:8080 \
  --media-root experiment-media
```

In a second terminal, start the guided reference run with a fresh run ID and
output directory. This uses the same range of read-only PTP requests as the
camera run on an explicitly selected target.

```sh
cargo run -q -p camera-initiator -- \
  --manifest packages/camera-config-data/fuji/gfx100ii/gfx100ii.yaml \
  --manufacturer packages/camera-config-data/fuji/fuji.yaml \
  --camera 127.0.0.1 --connection wireless-tether \
  --param terminalName=ptpsim --run-id simulation-a \
  experiment run fujifilm-wireless-tether-aperture-v1 \
  --target simulator --confirm-mode shooting/stills \
  --guide-aperture --output-dir simulation-a
```

When prompted, confirm you can change the simulator setting. Apply the change
through the simulator's loopback HTTP control, then confirm the adjustment.
Use the value printed for the initial sample to restore it. The default
fixture starts at 400 in hundredths of an f-number.

```sh
curl -fsS -X PATCH http://127.0.0.1:8080/state \
  -H 'Content-Type: application/json' -d '{"props":{"0x5007":450}}'
# At the restoration prompt.
curl -fsS -X PATCH http://127.0.0.1:8080/state \
  -H 'Content-Type: application/json' -d '{"props":{"0x5007":400}}'
```

For a physical target, select its explicit address and manifest, use
`--target camera`, and confirm stills mode. Supply `--firmware` if verified.
Set `terminalName` to your PCSS host name. The wire field allows up to 12 UTF-16
code units.
The prompt checks that the setting is visible and controllable before asking for
a physical change. Drop `--guide-aperture` to capture a baseline-only run.
The initiator keeps a local canonical observation bundle for camera runs. Its
`runId` and transaction IDs match the reduced run. The checkpointed
`run.json` remains available if the session drops or the process is interrupted.
Ctrl-C attempts bounded session cleanup. It sends CloseSession only while
the command stream is synchronized. If the report shows pending restoration,
restore the original setting at the camera before starting another run.

Use the native [USB inventory](USB_INVENTORY.md) for automatic USB tether
DeviceInfo. Reduce its successful local report with an explicit target kind,
mode, and run ID. This copies only protocol success and camera scope to the
experiment output. For USB simulator reports, supply the fixture's confirmed
version with `--firmware`.

```sh
cargo run -q -p camera-initiator -- --run-id usb-a experiment from-usb \
  inventory/report.json --target camera --confirm-mode tether-auto > usb-a.json
```

On Apple platforms, the daemon-attached USB plan uses an ImageCapture session
already attached through the `usb-passthrough` manifest connection. Confirm
`image-transfer` mode and record attachment readiness as the connection step.
The `session-open` observation and success code represent the host's
attachment result for this step. The daemon supplies the actual DeviceInfo
response code.
Run the manifest's `readDeviceInfo` action through
[`run_initiator_action_txn`](INTEGRATION.md#94-walking-ptp-entry-and-action-plans)
with its declared action mode (the empty string). Record the response and use
the existing DeviceInfo codec to confirm the device identity. The Apple host
owns attachment and detachment. The result can be imported into the offline
comparison CLI using the daemon-attached plan ID.

The App and X-A7 legacy plans use sessions already in their declared feature
modes. A client that owns that command lane can use the catalog and existing
PTP codecs. A Rust host can call `camera_initiator::experiment::capture_read`
on its retained transport. Use the normal feature-mode transition before
taking measurements.

Compare a saved run against the reviewed expectations or against a reference
run from the same plan. A plan with unspecified firmware accepts a reference
with its own recorded firmware. The profile lists each difference and
missing step.

```sh
cargo run -q -p camera-initiator -- experiment compare simulation-a/run.json
cargo run -q -p camera-initiator -- experiment compare camera-a/run.json \
  --reference simulation-a/run.json > camera-a.profile.json
```

Record an answer separately from the wire observation. Keep the original
file and provide a stable observer pseudonym. Source options include
`camera-screen`, `physical-control`, and `local-photo-review`. An operator
can enter `yes`, `no`, `unsure`, or `skipped`.

```sh
cargo run -q -p camera-initiator -- experiment annotate camera-a/run.json \
  --step read-aperture-restored --prompt aperture-visible \
  --observer local-reviewer --source local-photo-review --answer unsure \
  > camera-a.annotated.json
```

## Execution

The offline workflow and its acceptance are tracked in the
[read-only experiment issue](https://github.com/epsalmond/ptpsim/issues/696).
