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
transport, connection and mode, and the ceremony mechanism, activity ID,
activity version and framing. Read each plan's guidance. A screen marked
`unknown` needs confirmation from the operator before screen prompts can appear.
Each step has a stable lower-hyphen `step_id`, phase, kind and expected shape.
The first step records whether the normal connection succeeded. Read steps
carry PTP operation and parameter codes as JSON integers. Keep commands
allowlisted independently of imported documents. A revised experiment with
different reads or expected observations gets a new ID.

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
keyed by step ID. Capture response codes and decoded shapes. Store only the
aperture value when required for the three-phase comparison. Do not include
device serials, raw payloads, network addresses, or image data. Status
`missing` covers a skipped measurement. Transport and decoding errors remain
visible as distinct statuses. A cancellation may leave partial measurements.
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

## Execution

The offline workflow and its acceptance are tracked in the
[read-only experiment issue](https://github.com/epsalmond/ptpsim/issues/696).
