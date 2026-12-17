# App `0xD240` empty-payload descriptor observation: 2026-12-16

This public reduction records what a GFX100 II returned to direct
`GetDevicePropDesc` (`0x1014`) for `0xD240` (`shutterSpeedEx`) on the
smartphone-app PTP/IP persona (`app`). It backs the `app`
`descriptorUnsupported` disposition on `0xD240` in `../gfx100ii.yaml`. The
source is the field observation in ptpsim issue #654. This reduction contains
no capture location, device identity, or consumer identifier.

## Configuration

One GFX100 II body was observed in one live-view session on 2026-12-16:

- The connection was the smartphone-app PTP/IP persona (`app`), reached by a
  BLE launch of the camera's Wi-Fi access point.
- The camera entered live-view shooting mode.

## Observed behavior

- During live-view startup, direct `GetDevicePropDesc` (`0x1014`) for `0xD240`
  returned PTP response `0x2001` (OK) with a 0-byte data payload rather than a
  parseable `DevicePropDesc` dataset.
- Shutter readback continued to arrive via `0xD212`, and bulk descriptors
  arrive via `0x902B` (see `APP_PROPERTY_DESCRIPTOR_SNAPSHOTS.md`).

## Uncertainty

- This is one field session on one GFX100 II body running a RED-labeled
  firmware build. It is declared in the base GFX100 II manifest (firmware
  2.30), so firmware tiers inherit it.
- Behavior on the PC tether persona (`wireless-tether`) and over USB is
  unaffected by this observation; those connections retain `0xD240`
  descriptors.

## Simulator approximation

`descriptorUnsupported` causes `camera-sim` to return
`DevicePropNotSupported` (`0x200a`) for `GetDevicePropDesc(0xD240)` on `app`.
This is a deliberate approximation so FFI consumers skip direct
`GetDevicePropDesc(0xD240)` on `app`. Modeling the exact `0x2001` 0-byte
payload wire response in `camera-sim` is tracked in ptpsim issue #656.
