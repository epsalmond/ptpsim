# X-A7 legacy vendor mobile app 4.10.2 reduction

## Scope

This document records the legacy vendor mobile app 4.10.2 Build 48 behavior
and separately identified X-A7 hardware observations. The hardware
observations come from other clients.

## Discovery

- The app accepts adverts carrying the camera-information service
  `117C4142-EDD4-4C77-8696-DD18EEBB770A` and a device name longer than four
  characters. The first four characters are the short serial.
- Manufacturer byte 0 is a bit field. Bit 0 means a four-byte section
  follows, which the app skips. Bit 1 means the next four bytes after that are
  the pairing key, which the app copies as advertised.
- A pairing scan uses only keyed adverts. A reconnect scan uses only keyless
  adverts.

## Connection setup

The app connects, waits 600 ms, requests MTU 515, then discovers services. It
does not call the platform bonding API; registration is application GATT
traffic.

## Registration queue

Fresh pairing and saved-key reconnect run the same queue:

1. Write the four-byte pairing key to `ABA356EB-9633-4E60-B73F-F52516DBD671`.
2. Write the phone name followed by one NUL byte to
   `85B9163E-62D1-49FF-A6F5-054B4630D4A1`.
3. If present, write protocol version `02 00` to
   `EB4166B0-9CCA-445E-A4E4-75B3817FD57A`.
4. Read, in order: GAP device name `2A00`, serial `2A25`, SSID, reservation
   setting, paired-device count, firmware `2A26`, lens product, lens firmware,
   wake mode, startup value, and disconnect reason. Then read card state, movie
   state, and camera BLE protocol version only when discovered.
5. When the `2A00` read completes with status 0, the app issues a second,
   byte-identical name write outside the queue. It races the next queued read
   (`2A25`), so either can reach the wire first.
6. Enable CCCDs in order. Legacy app 4.10.2's static queue lists SSID
   (`BF6DC9CF-3606-4EC9-A4C8-D77576E93EA4`) first with indication (`02 00`),
   followed by AP state (`02 00`), transfer state (`02 00`), date sync
   (`01 00` notification), location sync (`01 00`), and firmware state
   (`02 00`, only when discovered). X-A7 GATT discovery and firmware 1.33
   analysis established that SSID is read-only with no `0x2902` CCCD descriptor.
   The app's missing-descriptor rule skips it. Exactly five characteristics in
   that service expose a `0x2902` descriptor directly after their value: AP state, transfer
   state, date sync, location sync, and firmware state. A hardware run on an
   X-A7 that skipped SSID, enabled four of those CCCDs, and answered the date
   sync request reached "Pairing complete" (#606, #622).
7. When the last descriptor callback finds the CCCD queue empty, the app marks
   the link ready. In parallel it reads AP state, then transfer state. Ready
   does not wait for those two reads.

Reservation setting feeds only the app's analytics. Wake mode and startup value
have no consumer in the app.

## Failure handling

- A failed pairing-key write disconnects. That covers a missing key
  characteristic, a key write that cannot be issued, and an error status in the
  key write callback.
- A nonzero service-discovery status disconnects.
- Any name or protocol-version write callback advances the queue, whatever its
  status. A write that cannot be issued, or has no callback, stalls the queue.
- A read error callback advances the queue. A read that cannot be issued
  abandons the remaining reads and moves on to CCCD registration. A read with no
  callback stalls the queue. No read failure disconnects.
- A missing CCCD characteristic or descriptor, or a CCCD write that cannot be
  issued, is skipped. Any descriptor callback advances to the next entry,
  whatever its status. If every remaining entry is skipped without a callback,
  the app never marks the link ready. A non-final CCCD write with no callback
  stalls the queue. A final one with no callback can still mark the link ready
  but does not issue the AP-state and transfer-state reads.
- The app makes up to 3 attempts to issue each GATT operation, waiting up to
  5 s for each callback. There is no overall registration deadline.

## Access-point launch

Function launch is a `u16-le` write to `600655E6-3637-42F1-8FB2-44EFC5C63B13`:
`01 00` photo receiver, `02 00` GPS assist, `03 00` photo viewer, `04 00`
remote shooting, `05 00` firmware update.

- On the app side, the launch write is not gated on AP state, on a read, or on
  registration completion. On the camera side, GATT access to 128-bit
  characteristics is gated per connection on writing the 4-byte pairing key to
  `ABA356EB-9633-4E60-B73F-F52516DBD671` (#620).
- The app writes on the open registration link, which already wrote the pairing
  key. Launch adds no subscribe and no read; it relies on the AP-state CCCD
  enabled during registration.
- After a successful write, the app waits for an AP-state indication on
  `A68E3F66-0FCC-4395-8D4C-AA980B5877FA` with no timeout.

Hardware runs on an X-A7 (2026-11-30, firmware revision unread) and firmware
1.33 (model C8131) analysis established the camera's pairing-key gate:

- Writing the wrong 4-byte key (`ff ff ff ff`) as the first write terminates
  the BLE link (about 28 ms, HCI `0x13`) with no ATT Error Response.
- Writing the advertised 4-byte key returns a Write Response; subsequent SSID
  reads, phone-name writes, and protocol-version writes succeed.
- Writing a wrong key after a valid key on the same connection terminates the
  link.
- Reading SSID (`BF6DC9CF-3606-4EC9-A4C8-D77576E93EA4`) before writing the key
  terminates the link (about 27 ms) with no ATT PDU.
- Reading serial (`0x2A25`) and manufacturer (`0x2A29`) before writing the key
  succeeds.
- Reading model number (`0x2A24`) before writing the key returns ATT Error
  Response `0x80` and keeps the link open.
- Not established on hardware: the response to a gated write other than the
  pairing key, whether a wrong key cancels an existing registration, whether
  `0x2A26`, `0x2A27`, or `0x2A28` are readable without the key, and the
  behavior of an already-paired camera when the key write is skipped (firmware
  1.33 analysis indicates the gate resets on each connection).

Hardware runs on an X-A7 (2026-11-30 raw ATT and HCI runs, firmware revision
unread) and firmware 1.33 (model C8131, `FWUP0022.DAT`) analysis established
AP-state and function-launch behavior (#621):

- AP state (`A68E3F66-0FCC-4395-8D4C-AA980B5877FA`) is a 2-byte characteristic
  with READ and INDICATE properties and a `0x2902` CCCD directly after its
  value.
- On a paired X-A7 in shooting mode, writing the key, phone name, and protocol
  version, enabling AP-state and transfer-state indications, then writing
  function launch `04 00` yields AP-state indication `01 00` in about 0.44 s
  (0.47 s and 1.2 s with date and location sync). The camera's open Wi-Fi
  network (no passphrase; BSSID differs from the Bluetooth address) is visible
  within about 16 s.
- Without descriptor writes, polling AP state by read returns `00 00` then
  `01 00` from about 1.1 s after `04 00` (transfer state reads `00 00`
  throughout), and the open Wi-Fi network becomes visible.
- With no Wi-Fi client joining, the camera indicates `00 00` about 125.8 s
  after `01 00` (the screen shows "Not found" before that). A second launch
  needs no power cycle once that timeout ends the earlier AP session.
- A launch written while an earlier AP session is still up produces no new
  indication.
- Enabling AP-state indications sometimes immediately indicates the current
  value (`00 00`).
- Launching before pairing finishes on the camera (while showing the
  post-pairing date prompt) returns a Write Response, keeps AP state at
  `00 00`, and starts no Wi-Fi network.
- Writing function launch `03 00` on an X-A7 (`DeviceInfo` version `1.32`)
  yields AP-state `01 00` in 0.47 s, and the open Wi-Fi network becomes visible
  within 4 to 5 s (#645).
- Not established on hardware: launch values `01 00`, `02 00`, and `05 00`;
  and AP-state values other than `00 00` and `01 00`.

The app reads AP state as a `u16-le`:

| Value | Meaning in the app | What the app does after a launch write |
| ---: | --- | --- |
| 0 | not launched or failed | ends the launch as failed |
| 1 | launched and connectable | joins the SSID, then disconnects BLE |
| 2 | launching | ignores it |
| 3 | reserved or automatic transfer | ends the launch as not connectable |

The app treats a camera as ready for reserved (automatic) transfer from AP
state 3. A transfer-state update qualifies only with AP state 3 and transfer
state 1. An AP-state indication that changes to 3 qualifies on its own. The
app never writes the launch characteristic to start that transfer, and it
reads no passphrase or BSSID.

## Pairing-screen cue

The event that ends the camera's pairing screen remains unisolated. The app
sends no ready message on the wire. The November 30 run reached "Pairing
complete" after four CCCD enables and a date response. The same run did not
withhold the response after the fourth enable.

A field run on an X-A7 sent the second name write, the CCCD sequence, and the
AP-state and transfer-state reads. The camera stayed on its pairing screen.
Reading the serial once after 5 s was followed by a BLE disconnect, and the
camera went back to keyed pairing adverts. Reading the serial three times at
5 s intervals kept the link up, but the camera stayed on its pairing screen.
That run sent no time write and made no GATT `2A00` read. See #355.

## Date sync

In the legacy app 4.10.2 Build 48, `BTCamera`'s `onCharacteristicChanged`
reads `F9150137-5D40-4801-A8DC-F7FC5B01DA50` as an unsigned 16-bit integer at
offset zero. Value 1 queues a response. `BTCamera.setChDateTime` looks up
`B9BFD37F-CCAD-4D36-A1EE-018E792B3EDF` in the current-time service
`E872B11F-D526-4AE1-9BB4-89A99D48FA59` and samples the phone's local clock.
`BTCamera.DateTime.setCurrentTime` adds 1 to `Calendar.MONTH` and selects
`Calendar.HOUR_OF_DAY`. `getByteArrayDateTime` writes the low and high bytes
of the year followed by single bytes for month (January = 1), day, hour,
minute, and second. The analyzed APK has SHA-256
`09286ea48ebe6fbf5edfc812cc5d3ebab1960baec8f702fae2a77152663821aa`.

On November 30, 2026, raw ATT and HCI runs on an X-A7 of unread firmware
revision confirmed date state as NOTIFY with a `0x2902` descriptor and the
current-time characteristic as write-only. The camera sent `01 00` about
22 ms after the fourth CCCD enable (AP state, transfer state, date sync,
location sync). It returned an ATT Write Response for the 7-byte date. The
camera then showed "Pairing complete", advertised keyless, and asked whether
to set the date from the phone. The pairing write used a time eight hours
ahead of the camera. The camera clock did not change.

Accepting the date prompt generated a second `01 00`. With the response
withheld at that prompt, the body showed "Cannot set datetime". Enabling
smartphone sync on a later connection generated date and location `01 00`
together and the date write received an ATT Write Response. On subsequent
paired connections both signals arrived just after the fourth enable. Paired
device count was zero in the runs until the body had finished its pairing
screens and been power-cycled. It then read one. See [the November 30 hardware
record](https://github.com/epsalmond/ptpsim/issues/606#issuecomment-7289517815).

The pairing and saved-key reconnect plans declare a response to every exact
`01 00` notification on that connection. The host supplies fresh local time
for each request. The response has no registration confirmation semantics.

## Remaining hardware capture

Use an authorized X-A7 and record its exact firmware, its starting pairing
and clock settings, and the client version. Retain a Bluetooth HCI trace,
video of the camera display, and an independent advertisement log on a shared
timebase. Record the keyed advert, discovered GATT properties and descriptors,
CCCD acknowledgements, every date request/write/response, camera prompts,
paired-device count reads, and link closure. Reduce identifiers and pairing
keys before sharing the trace.

1. Follow the fresh-pair sequence with the unmodified legacy Android app
   4.10.2 Build 48. Timestamp the body leaving pairing UI and any confirmation prompted by
   the body. Disconnect, identify a keyless advert for the same camera, and
   capture the app replaying the saved key and reconnecting without returning
   to pairing mode. Compare the packets immediately before and after the UI
   and advertisement changes. These observations diagnose which wire cue can
   confirm registration (#355).
2. Use matching fresh-pair raw ATT runs on that firmware. Write the key, phone
   name, and protocol version, then enable AP and transfer indications and
   date and location notifications, in order. Use identical starting state,
   traffic, and observation window in both runs. Observe until the pairing UI
   times out or reaches a recorded observation cap. Respond to the first `01 00`
   in one run and withhold the first date write in the other. Until that
   outcome is recorded, do not answer a later prompt in either run. Compare
   UI exit and keyless adverts between arms. This controls for the fourth
   CCCD enable. Keep any later response and paired-count checks separately
   timestamped. A Write Response establishes ATT acceptance of the payload.
3. After pairing, record the running clock in the camera's date setting.
   Trigger a fresh date request with the camera's smartphone-sync prompt or
   setting. In the responding arm, send a date distinguishable from that
   baseline in both month and time, using a day valid in each candidate month.
   Use a value for which the 0-based and 1-based interpretations are both
   possible, and record the phone's local date/time and zone. Read the actual
   date and time displayed on the body after the response and again after
   reconnect or power cycle. Run a separate withheld-response control with the
   same starting state and prompt. Restore the starting settings and correct
   local clock when the authorized test permits. The observed clock change
   distinguishes the accepted month interpretation from a write that leaves
   the clock untouched (#606).

## Not modelled

The manifest does not perform these app behaviors.

- **Location sync.** When a location-sync-state notification carries value 1,
  the app looks for a location fix younger than 2 hours, waiting at most 10 s.
  With a fix it writes 23 bytes to `0F36EC14-29E5-411A-A1B6-64EE8383F090`.
  Without one it writes nothing.
- **Periodic serial read.** While the link is ready, the app reads `2A25` every
  5000 ms, starting about 5 s after the link becomes ready. If the read cannot
  be issued, the app disconnects. A launch write suspends these reads.

Neither the date-sync write nor the location write is a sequenced registration
step in the app.

## Manifest deviations

- **AP-state read poll.** `legacy-app-establish-wifi-ap` reads AP state every
  1000 ms for up to 45000 ms instead of waiting for an indication with no
  timeout. Both values are client policy. Hardware runs on a paired X-A7 in
  shooting mode (#621) confirmed that both paths reach `01 00` after `04 00`:
  with indications enabled, `01 00` arrives in about 0.44 s to 1.2 s (and
  enabling the CCCD sometimes immediately indicates `00 00`); without
  descriptor writes, read polling returns `00 00` then `01 00` from about
  1.1 s. The manifest keeps read polling so an immediate `00 00` indication on
  subscribe or a pre-launch `00 00` read does not end the launch. States 0 and
  2 keep the poll waiting because one read cannot tell "not launched yet" from
  "launch failed". State 3 ends the walk. An earlier hardware run whose read
  poll timed out with no AP-state change (#355) launched while the camera
  stayed on its pairing screen, matching the behavior seen when launching
  before pairing finishes. A separate hardware run with persisted camera-side
  registration ("iphone") brought the access point up under fixed delays and
  reads, while two earlier indication waits in that run recorded no observed
  indication without reading AP state (#412).
- **Strict serial and SSID reads.** The app continues past any read failure.
  The manifest fails the walk if the `2A25` or SSID read fails: on iOS the
  `2A25` read starts bonding, both values are persisted, and the SSID drives
  the Wi-Fi join.
- **No SSID subscribe.** Legacy app 4.10.2's static CCCD queue lists SSID
  first and skips it at runtime when no `0x2902` descriptor is present. X-A7
  GATT discovery and firmware 1.33 analysis found that SSID is read-only with
  no `0x2902` descriptor, so the manifest subscribes only to the five
  characteristics in that service that expose a `0x2902` descriptor (#622).
- **AP-state subscribe.** Strict, unlike a single CCCD in the app: the app
  never marks the link ready when the remaining CCCD writes fail without a
  callback, as on a dropped link, and a tolerant step cannot express that.
- **Tail AP-state read.** Strict, unlike the app: the app marks the link ready
  without waiting for the tail reads. The manifest keeps this read strict so a
  walk cannot complete on a link that dropped after the AP-state subscribe.
  With these two guards, a link that drops anywhere up to this read fails the
  walk. Only a drop during the final transfer-state read, which is tolerant
  and the last step, can still complete.
- **Tolerance model.** A tolerant manifest step continues past any failure.
  The app's continuation depends on the kind of failure, as listed above.
- **Launch-time reconnect, key write, and resubscribe.**
  `legacy-app-establish-wifi-ap` connects, discovers services, writes the
  persisted 4-byte pairing key (`pairingKeyBytes`), and subscribes to AP state
  before the launch write, so it can run on its own against the camera's
  per-connection pairing-key gate (#620). The app launches on the open
  registration link and adds no key write or subscribe. On an open link the
  connect and discovery steps are checkpoints, rewriting the same key is
  accepted, and the subscribe rewrites the AP-state CCCD.
- **Peripheral name.** On hosts without GAP access, `blePeripheralName` stands
  in for the `2A00` GATT read (schema 11.4b). The manifest issues the second
  name write after that step and before `2A25`, one of the two orders the app
  can produce. The step is strict, while the app continues past a failed
  `2A00` read but then skips the second name write.
- **Registration confirmation.** No step is marked `confirms: registration`,
  so a completed walk does not show that the camera accepted the registration.

## PTP/IP transport

- The command, event, and live-view ports are 55740, 55741, and 55742. The
  event and live-view sockets are plain TCP connects with no init request.
- The command socket starts with the 82-byte legacy initialization request.
  After the acknowledgement it carries USB-framed PTP containers.
- Function mode and feature-version properties select photo receipt, GPS
  assist, photo viewing, remote shooting, remote photo viewing, reserved photo
  receipt, and firmware update.

Live runs on an X-A7 (`DeviceInfo` version `1.32`) over `legacy-app`
(`192.168.0.1:55740`) after BLE launches `03 00` (`photo-viewer`) and `04 00`
(`remote-shooting`) and Wi-Fi join established the following PTP/IP behavior
(#645, #646):

- `legacyApp82` initialization (82 bytes) succeeded with the expected 68-byte
  acknowledgement (responder GUID `0870b0610a8b4593b2e79357dd36e050`, model
  `"X-A7"`).
- `OpenSession` (`0x1002`), `GetDeviceInfo` (`0x1001`, device version
  `1.32`), `GetObjectHandles` (`0x1007`), `CloseSession` (`0x1003`), and the
  `08000000ffffffff` close sentinel all returned `0x2001` (`OK`).
- `GetDevicePropValue(0xd212)` (`0x1015 0xd212`) returned `0x2001` with a
  38-byte record stream: a `u16-le` count (`6`) followed by
  `(propId: u16-le, value: u32-le)` entries for `0xdf00`, `0xd220`, `0xd222`,
  `0xd52f`, `0xd400`, and `0xd401`. The stream is differential: a repeat
  `0x1015 0xd212` read with no state change returns `0` records (`00 00`).
- Direct `GetDevicePropValue(0xdf00)` (`0x1015 0xdf00`) returned `0x2007`
  (`InvalidCodeFormat`), both immediately after `OpenSession` and after
  `0x1001` plus `0x1015 0xd212`.
- `GetDevicePropDesc` (`0x1014`) returned `0x200a` (`DevicePropNotSupported`)
  for `0xdf00`, `0xdf01`, `0xdf22`, and `0xdf24`.
- Direct `GetDevicePropValue` (`0x1015`) returned `5` (`u32`) for `0xdf22` and
  `0x00020009` (`u32`) for `0xdf24`. `0xdf01` is write-only on hardware:
  `0x1015 0xdf01` returns 2 uninitialized bytes.
- On the first Wi-Fi connection from an unconfirmed peer when `0xdf00 == 6`,
  `SetDevicePropValue(0xdf01)` for active modes (`5`, `9`) defers `0x2001` on
  TCP `55740` and transitions the camera display from `"Waiting to connect"` to
  the on-camera `"Transmit?"` (`OK` / `Cancel`) confirmation prompt. Pressing
  `MENU/OK` returns `0x2001` and persists the Wi-Fi peer (`MAC` and
  `terminalName`). Legacy app 4.10.2 uses a 30 s timeout on `0xdf01`.
- Confirmed peer reconnects auto-confirm without prompting. Both
  `photo-viewer` (`0xdf01 = 9` in 22 ms, `0xdf22 = 5`, `0x1007`, `0x1003`) and
  `remote-shooting` (`0xdf01 = 5` in 320 ms, `0xdf24` read `0x00020009` and
  write `0x0002000c`, `0x101c`, TCP `55741` event and `55742` liveView
  channels, `0x1003`) succeeded end-to-end on hardware.
- Non-deferred writes (`0xdf22 = 5`, `0xdf00 = 6`, `0xdf01 = 7`) return
  `0x2001` in 2 to 3 ms even before peer confirmation. Writing `0xdf01 = 6`
  when `0xdf00 == 6` defers the reply without advancing past
  `"Waiting to connect"`.
- `0xdf24` accepts `u32 >= 0x00020009` when `0xdf00 == 5`, and legacy app
  4.10.2 writes `0x0002000c` verbatim.
- After a completed Wi-Fi session closes cleanly, the camera returns to
  shooting mode and stops BLE advertising until re-woken.

The report in #646 also records a BLE firmware revision string of `1.33`.
The inventory leaves firmware unspecified because the PTP and BLE readouts
differ.
