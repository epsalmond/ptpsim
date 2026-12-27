---
description: Public camera capability inventory, evidence collection, experiments, and review.
status: plan
read-when: Publishing camera capability claims or building camera research tools.
---

# Camera protocol knowledge

ptpsim makes knowledge of camera protocols available to anyone building camera
software. It owns the public manifest format, observations, research tools,
capability inventory, and reviewed manifests. Existing GFX100 II material
shows how wire captures, experiments, and static client analysis contribute
distinct kinds of evidence to the same manifest. The public workflow must
work locally with ptpsim alone.

Client applications own their software, user interfaces, collection services,
consent, and application reliability data. They can publish the protocol
inventory alongside details about their own releases. A protocol capability
and an application's implementation of that capability are distinct claims.

## Scope and evidence

Record manufacturer, model, exact firmware where known, connection, and
camera mode. Keep a body pseudonym local to the appropriate evidence scope.
A connection's capabilities can vary by firmware, settings, and attached
hardware. A model baseline and firmware overlays describe how the simulator
behaves. Evidence of a behavior on hardware applies only to its recorded
scope. An unknown firmware or mode carries no implied coverage.

- A descriptor establishes what the device advertises. A successful
  transaction establishes its response, timing, and data in that run.
- A reversible write can also establish state change if the observed
  readback differs as expected from the baseline. A readback qualifies the
  state it measures. A user can independently observe the physical effect.
- Published protocol analyses and vendor SDK findings can supply candidate
  request shapes and clues to semantics. Verify behavior on hardware before
  assigning an observed result.
- A simulator observation exercises the fixture or a regression test.
  Qualification for a real body requires observations from a real body.

Keep original observations and conflicting results attributable. A new
firmware, mode, or connection can remove a capability as well as add one.
Record refusals, timeouts, and acknowledged writes with no observed effect as
distinct outcomes. Reserve claims of incompatibility for evidence with clear
preconditions and corroboration. Treat missing measurements as unknown.

## Collection and review

1. Capture a session locally through `camera-initiator` or a client using
   the same protocol engine. Tie protocol events and optional human notes to
   stable run and transaction IDs. Retain timestamps, loss markers, and
   before-and-after readbacks with the existing `camera-observation/v1`
   contract. Human notes, including uncertainty and contradictions, need a
   separately attributed record linked to the observation.
2. Offer separate choices for error reporting, routine telemetry, and
   research contributions. Ordinary telemetry can describe observed app
   outcomes. Error-only samples help diagnose failures. Reliability estimates
   require eligible successes and failures for the same scope and app build.
   Research exports require a preview and explicit sharing. Public exports
   contain reviewed, reduced facts. Raw payloads, identifiers, photos,
   location, and account details belong outside public snapshots.
3. Author scoped questions and repeatable plans. Start with passive
   observations and a physical A/B/A change by the operator. Record the
   baseline, change, reversal, and correlated events. A reviewed write plan
   also declares request shapes, hazards, deadlines, readback, and recovery.
   Use an explicitly selected test target for expert control. Stop on
   unexpected state or transport errors.
4. Run the experiment on hardware and ptpsim using the same request plan
   and report the results separately. Compare outcomes, events, state, and
   ordering. Turn a meaningful difference into an evidence-backed manifest
   change or a reusable simulator regression.
5. Validate observations, generate deterministic proposals, review the
   disposition of each candidate, then apply accepted changes. The
   canonical observation loop defines the current tooling.
   [Observation intake](canonical-observation-loop.md)

A confirmed claim may still have open questions. A hypothesis lives beside
the reviewed manifests with its scope, provenance, supporting and conflicting
evidence, and suggested experiment. Model similarity and firmware lineage
can rank hypotheses when an unfamiliar body connects. Start with qualitative
confidence. Publish numerical confidence only after calibration against
independent observations. The executable manifest stays reproducible.
Only reviewed experiment rules authorize control.

## Public inventory

`packages/camera-config-data/camera-compatibility-v1.json` is a versioned,
deterministic projection of selected, reviewed camera facts. A caller pins
the ptpsim source revision for both the inventory and its evidence links.
The snapshot has schema `camera-compatibility/v1` with `models` and `entries`
arrays. Each model row gives `manufacturer`, `model`, `firmware`, and a
repository-relative `manifest` path. Manufacturer indexes supply every
non-fallback body, even when it has no reviewed capability rows. The reviewed
selections add firmware tiers using the overlay path when one is selected.
An older v1 snapshot may omit `models`.

Each row includes `manufacturer`, `model`, `firmware`, `connection`,
`mode`, `capability`, `status`, and `sources`. `firmware` and `mode`
can be null when unknown or unscoped. A row is unique for the combination
of those six scope and capability fields. An absent row is unknown.

`declared` means the manifest encodes the specific capability.
`observed` means the row also cites reduced public hardware evidence
reviewed for that precise scope. Each source gives its `kind` and
repository-relative `path`. Links should open against the pinned revision.
Never widen an observed scope to fill empty cells. Consumers can combine
this catalog with a separate, fresh application-outcome view while retaining
the provenance and time of each source.

From the repository root, regenerate the snapshot after editing a
manufacturer index, the reviewed selections, or their manifest sources.
The workspace tests check the committed snapshot against generation.

```sh
cargo run --quiet -p camera-config --bin camera-compatibility -- --write
cargo run --quiet -p camera-config --bin camera-compatibility -- --check
```

The input file groups reviewed rows by their base manifest and optional firmware
overlay. It pins the reviewed manufacturer, model, and firmware so a manifest
update cannot silently widen existing claims. Each declared row must match
the corresponding manifest fields after the overlay is applied. For observed
rows, list the reduced public hardware evidence and record the firmware that
each source establishes. The generator checks that the source is a repository
file and that its recorded firmware matches the scope. Human review checks
the claim against the source, including mode and connection.

The X-A7 BLE pairing declaration covers the registration sequence. Camera-side
confirmation is still under investigation. The Wi-Fi AP launch rows describe
bringing up the camera network from BLE for the named target connection and
mode. Hardware runs confirmed AP launch for photo viewing and remote shooting
with no independently verified firmware revision. The inventory carries only
the manifest declarations for these scopes.
[X-A7 legacy app evidence](../../packages/camera-config-data/fuji/xa7/evidence/LEGACY_APP_4_10_2.md)

The GFX100 II PCSS capture records shutter and live-view traffic without
identifying the active camera mode. The inventory therefore uses manifest
declarations for those two stills-mode rows. The operations remain documented
in the capture summary.
[PCSS shoot and download observations](../../packages/camera-config-data/fuji/gfx100ii/evidence/PCSS_SHOOT_DOWNLOAD_OBSERVATIONS.md)

## Offline experiments

The first reviewed plans cover wireless tether aperture, App settings, USB
DeviceInfo, and X-A7 legacy photo viewing. The standalone workflow captures
reduced results and preserves matches, differences, and missing observations
in an offline profile. [Camera experiments](../CAMERA_EXPERIMENTS.md)

## Delivery sequence

| Step | Result |
| --- | --- |
| Publish a baseline | A deterministic offline inventory from reviewed ptpsim sources. Use firmware and connection as public axes. |
| Capture evidence | A local contributor can attach observations to a controlled experiment and export a redacted bundle. |
| Compare runs | A hardware run and an independently labeled simulator run produce a reviewable difference and a replayable test. |
| Broaden access | CLI and TUI contributors share the same runner and artifacts. A vendor-neutral GUI can use the same contracts. Client applications can offer guided runs. |
| Recommend experiments | Choose reviewed read-only or guided physical experiments that address gaps for a particular body and firmware. Compare evidence across versions and prioritize corroboration. |

## Execution

The public issue tracks the implementation sequence and evidence needed for
follow-up work.
[Camera capability mapping](https://github.com/epsalmond/ptpsim/issues/683)
