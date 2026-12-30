# GFX100 II fw0230 protocol evidence

Provenance documents backing `../fw0230.yaml`. These are **evidence, not a
load-time dependency** (per `DESIGN.md`: "a manifest must validate against
evidence ... so a public manifest is self-justifying"). The manifest generator
and golden tooling may reference them; the simulator does not load them at runtime.

These docs were relocated here from the client application app repo
(`client application/apps/apple/docs/`) during the 2026-05-26 app-vs-protocol docs split:
protocol/opcode reference material does not belong in the app, and ptpsim is the
home for the spec/manifest side. The ptpsim agent decides how much of this gets
distilled into `fw0230.yaml` (or a richer manifest schema).

## Contents

| File | What it is |
|---|---|
| `FIRMWARE_230_AUDIT.md` | Firmware 2.30 audit reconciliation: generated operation inventories, callable scope boundaries, live-view descriptors, and outstanding evidence questions. |
| `PTP_PROPERTIES_REFERENCE.md` | Consolidated PTP-IP reference for GFX100 II fw 2.30: property/DPC codes, F-number/shutter/ISO encodings, the `0xD212` live-view composite bundle, live-view stream-config DPCs (§3.9/§4.1.1), the still-capture sequence (§6), and the image-enumeration sequence (§8/§11). Reconciled 2026-05-26 with the app's latest readings (one-open-capture-session model; aperture direct-set ACK-but-ignored; corrected `0x902C/D/E` step opcodes; `0x9054/0x9055/0x9050/0x9053 → 0xD620/0xD621` enumeration). Mobile Wi-Fi PTP/IP. |
| `D212_HETEROGENEOUS_RECORDS_20260719.md` | Public byte-level reduction of the complete D22F-only and mixed numeric/PTP-string app-persona `0xD212` snapshots, including the typed member-absence boundary. |
| `IMAGE_IMPORT_EMPTY_SLOT_20260718.md` | Public reduction of one field session in which image-import operation `0x9050` answered `0x2019` on every attempt while memory card slot 1 was empty, with its uncertainty and unmodeled behavior. Backs the `memoryCardSlot1Empty` simulator state. |
| `APP_SHUTTER_DESCRIPTOR_EMPTY_20261216.md` | Public reduction of one field session in which direct `GetDevicePropDesc(0xD240)` on `app` returned `0x2001` with a 0-byte payload. Backs the `app` `descriptorEmptyPayload` disposition on `0xD240`. |
| `APP_VIDEO_SELECTOR_OPS_20260518.md` | Public reduction of one app live-view session that wrote `0xD246=1`, received bare `0x2001` replies to `0x9020(0, 0)` and to `0x9021` carrying the `0x9020` transaction ID, then wrote `0xD246=0`. States what the session does not establish. Backs `shooting/video` detection on the app connection. |
| `app-video-selector/2026-05-18-app-video-selector-ops.jsonl` | The reduced `camera-observation/v1` bundle for that session: the two selector writes, the two transactions, and the `0xC004` and `0x400D` events between them. |
| `PCSS_FW251_20261229.md` | Public reduction of live GFX100 II firmware 2.51 PCSS observations: 289-property census, `0xD395` coordinate convention and dynamic bounds (#675), `0xD212` negative evidence (#672), `0xD209` AF timing (#674) and `MF`/`AF-S` trigger split (#715), bare TCP probe falsification (#396), capture/HEIF `0x3812`/color/card-retention/live-view/idle-hold checks (#373, #541, #542, #717), `MF` focus motor (`0xD171`), and movie recording plus hardware ISP scopes (#718). |
| `APP_FW251_20261229.md` | Public reduction of live GFX100 II firmware 2.51 camera-AP (`app`) observations: `0x1001` empty data phase across the four tested states (cold pre-mode, `shooting/stills`, `image-transfer`, and `reserved-photo-receive`; `shooting/video` not separately probed, #175), `0xD209` value profile `0=idle`/`1=success`/`2=failure` and `0xD212` refresh coupling (#673, #723), `0x5010` mode gating and negative `0xD212` wire bytes (#670, #722), binary-only `0x902C`/`0x902D`/`0x902E` steps and silent absolute `0x1016` refusals (#671), `0xD240`/`0xD209` empty `0x1014` payloads and `0xD02A` UINT32 enum (#499), `shooting/video` behavior matrix (#605), and read-only write responses (#229). |
| `FW251_SITTING_20261229.md` | Public reduction of live multi-transport GFX100 II firmware 2.51 observations across App Mode, PCSS, and 10 Gbps USB-C: `AF-C` focus-mode split (#715), raw USB inventory parity and empty `0x1014` containers for `0xD1B8`/`0xD1BF` before `0x200A` (#566), Wi-Fi PCSS vs USB-C 10-bit HEIF latency, four-mode `M/P/A/S` `0x5010` gating (#670, #193, #118), pairing and software-OFF BLE adverts plus live `ble-wake` (#314, #268), open-loop BLE `shootingRequest` (#220), dual-slot `image-transfer` (#154), idle TCP RST recovery (#631), synchronized state timings, and three firmware deadlock boundaries. |

| `IMAGE_TRANSFER_FW230.md` | Image-import (download) wire protocol for GFX100 II fw 2.30: mode-20 setup, `GetObjectInfo`/`GetThumb` enumeration, `GetPartialObject` 12 MB-chunk download, the `0xD620`/`0xD621` handle-list path, per-format (RAF/JPEG/MOV) ObjectInfo decode (1441-sample tally), and the fresh-session reconnect/sentinel choreography. Mobile Wi-Fi PTP/IP. The app-side reconnect contract is mirrored in the client application repo at `docs/IMAGE_IMPORT_RECONNECT.md`; narrative twin on nas `mobile/docs/captures/`. |

## PCSS video snapshot limit

The `probe/2026-05-27-ptp-evidence-wireless-stills.jsonl` and
`probe/2026-05-27-ptp-evidence-wireless-video.jsonl` files are PCSS
capability snapshots only. They prove the advertised operation/property surface
for those camera states, not that desktop PCSS records movies or transfers MOV
objects. Do not model PCSS MOV transfer, including >4 GiB MOV transfer, from
these files alone; require a real PCSS MOV transfer capture. The simulator's
PCSS object queue excludes movie-formatted objects for this reason. The `0xD037`
stills/video label remains scaffold/hypothesis until an actual PCSS flip
transition is captured.

## Note for the ptpsim agent

`../fw0230.yaml`'s `evidence:` block currently points at two app-repo paths that
**no longer exist** there (relocated 2026-05-26):



Consider repointing those at this `evidence/` directory (for committed material)
or at the operator tree (for the discovery narrative). The discovery narrative


