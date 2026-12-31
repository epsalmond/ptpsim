---
description: How a client app consumes camera-protocol-ffi: the platform-neutral seam, binding generation, both query surfaces (single-body and manufacturer-index pull model), and the action catalog.
status: reference
read-when: Wiring an iOS/macOS/Android/Linux app to the FFI, or changing the FFI surface consumers depend on.
---

# Integrating `camera-protocol-ffi` (iOS / macOS / Android / Linux)

How a client app adopts ptpsim as its camera-protocol brain. **Platform-neutral on
purpose**: the seam is identical across languages; only binding generation + native
packaging differ. iOS/macOS get Swift, Android gets Kotlin, from the *same* crate and
the *same* command.

Full surface and design rationale: `docs/plans/ffi-surface.md`. The manifest
engine model is in `docs/plans/camera-config.md`. The manifest contract is in
`docs/MANIFEST_SCHEMA.md`.

Two seams ship from this crate:

* **Single-body queries** (`(connection, mode)`-keyed, §2–§7 below). The original
  surface; app already knows which body it's talking to. Used by the existing
  adoption path.
* **Manufacturer-index pull model** (§9). ScanObservation in → decision out; the app
  carries zero camera knowledge and the manifest tells it what each scanned advert /
  enumerated device means. Used by the iOS rewrite for BLE pairing and forward.

Both seams coexist on `ConfigStore`; different constructors choose which one you
get.

Both also expose the same deterministic action catalog. A catalog record carries
its revision, action id, mode, supported roles, exact typed parameter
declarations, triggers, and availability. Initiator declarations normalize to
`{ name, kind, required }`; a bare name means required `u64`, while the
expanded form can declare `string` and optional parameters. Resolve an
invocation against that revision before creating any transport request or
simulator mutation. Unknown action or connection, wrong mode or role, stale
revision, duplicate, missing required, extra, or wrong-typed parameters are
typed failures with zero side effects. Omitting an optional parameter is valid.

## 1. Mental model: ptpsim is the brain, you are the hands (sans-io)

ptpsim does **no I/O**. It never opens a socket, USB endpoint, BLE GATT, or Wi-Fi
join. **Your app owns every byte on the wire and every OS API.** ptpsim:

- answers `(connection, mode)` questions (*which connections exist here, which modes,
  is this operation valid now, how do I set this property, how do I enter this mode,
  how do I bring this connection up*) over manifest **data** + values you observed;
- turns intents ↔ bytes (the codec functions).

The payoff: **adding a transport or a camera is a data change + your own I/O code,
never a change to this binding surface.** That is the whole reason the seam is
`(connection, mode)`-keyed. Corollary (anti-vcam): **no PTP opcodes, prop codes, mode
constants, or ports as literals in app source**; ask the manifest.

## 2. The seam (what you call)

A single `ConfigStore`, built once from the bundled manifest YAML, then queried:

| call | gives you |
|---|---|
| `ConfigStore.from_bundle(body, manufacturer?)` | the loaded store (single-body) |
| `ConfigStore.from_tiers(body, manufacturer?, fw_overlays)` | as above, with firmware-tier overlays merged onto the body |
| `ConfigStore.model_store(modelId)` | a direct-query view whose body is the selected model from a manufacturer-index store. Use this after recognition before calling body-scoped APIs; otherwise those APIs intentionally retain the index's primary (first-declared) body. |
| `camera_identity()` | active body's manifest identity (`manufacturer`, `model`, `firmware`, and declared `identities` key/value pairs). |
| `connections(platform)` | connections valid on this platform and firmware. iOS exposes daemon-owned USB pass-through while raw USB stays hidden. |
| `ConnectionInfo.command_listener_volatile` | whether closing the active PTP/IP transport may remove the command listener, so a consumer must not assume it can immediately redial the same endpoint as generic recovery. A manifest-authored outer connection re-establishment may create a new listener. |
| `ConnectionInfo.postview` | optional simulator postview contract with the capture and read operations, mode selector, fixture, and event parameters. |
| `connection_establishment(connection)` | how to bring a connection up (PCSS knock ports, BLE→Wi-Fi handover) **as data; you drive the I/O** *(renamed from `establishment(connection)`; the bare name now belongs to the pull-model flow §9)* |
| `connection_transition(fromConnection, targetConnection, targetMode?)` | a mode-qualified connection edge plus fixed establishment bindings. Legacy app connections (such as the X-A7 profile) use this to expose each feature's `launchMode` without app-side vendor literals. When the manifest gates the edge, `ConnectionEstablishmentInfo.requires` carries the predicate; evaluate it with `await_until_satisfied` over props you observed and take the edge only when it holds. `connection_establishment(connection)` returns the same record with `requires` empty; only mode-qualified transitions are gated. |
| `connection_init(connection)` | pre-built `InitCommandRequest` (`InitShapeInfo`) for `app82`, `legacyApp82`, or `standardPtpIp` when all identity values are fixed in the manifest. Returns `None` when the connection declares no such shape or `init` block, when any identity field uses a non-fixed value policy (such as generated, pairing-derived, or `client-derived`), or when hex, IPv4, or packet assembly fails; use `connection_init_with_runtime` when supplying runtime scope. |
| `connection_init_with_runtime(connection, runtimeScope)` / `connection_init_identity_with_runtime(connection, runtimeScope)` | resolve a manifest-owned `app82`, `legacyApp82`, or canonical `standardPtpIp` `InitCommandRequest`, or the shape-independent initiator GUID and friendly name. `legacyApp82` additionally consumes the route-selected local IPv4 runtime value. Normalize the raw host name once with `normalize_client_name`, store that result in the shared `terminalName` runtime slot used during pairing, and use the identity query for PCSS and other layouts; do not reinterpret a returned packet. |
| `connection_expected_responder_guid(connection)` | fixed responder identity required by init shapes that authenticate the camera acknowledgment. Pass it to `validate_legacy_app_init_ack`; an empty or mismatched GUID is a hard init failure. |
| `connection_init_retry_policy(connection)` | typed InitFail retry limit, backoff, and selected u32 reason codes. Retry only listed reasons on the same socket; transport failures and unlisted reasons escape that retry loop. On PCSS establishment, first-Init transport unavailability may separately select the one manifest-authorized outer unicast rendezvous recovery. |
| `pcss_rendezvous(connection)` + `build_pcss_discovery` / `parse_pcss_notify` / `build_pcss_callback_ack` / `build_pcss_init` | typed discovery-target, callback/knock, expected camera identity, and retry policy plus byte-exact PCSS packet codecs. The host supplies the route-selected local IPv4 address, initiator GUID, and friendly name. The camera may keep its callback TCP socket open: stop after receiving the rendezvous record's exact manifest-rendered terminator bytes, including the final CRLF, then pass the accumulated payload to `parse_pcss_notify`. `NOTIFY` supplies the camera address and command port; neither is inferred from a captured default. When the rendezvous record supplies `camera_name`, match it to the parsed typed `CAMERANAME` before acknowledging the callback or opening the command endpoint. |
| `run_pcss_auto_establishment` / `run_pcss_known_address_establishment` | Rust-owned PCSS discovery and establishment. Auto-discovery uses the first recognized broadcast callback directly, and known-address establishment starts with explicit unicast; when manifest policy permits, an unavailable command endpoint or first Init transport attempt triggers one fresh unicast rendezvous to that camera address. The host implements raw socket I/O through `PcssExecutorTransport` (mapping TCP EOF, connection reset, broken pipe, and write-zero failures to `TransportError::Disconnected`); `next_callback` returns a typed `PcssCallback` containing the TCP peer IPv4 and payload. |
| `run_pcss_known_address_establishment_observed` | Known-address establishment with optional typed `PcssEstablishmentObserver` progress. |
| `pcss_auto_callback_terminator(store)` | Complete TCP callback terminator from the same unambiguous manufacturer family policy used in auto establishment. |
| `run_pcss_auto_establishment_observed` | Auto establishment with typed `PcssAutoEstablishmentObserver` progress for the broadcast and recovery-unicast phases. |
| `open_ptp_ip_session(store, connection, transport)` / `close_ptp_ip_session(store, connection, transport)` | Rust-owned session bootstrap and teardown on a host-owned PTP/IP command socket after Init acknowledgement. |
| `inspect_buffered_ptp_ip_frame_prefix(prefix)` | the required prefix size or the declared frame length for a buffered PTP/IP TCP receive, including init, command, and event frames. A per-frame limit applies before the host reads or allocates the body. |
| `decode_init_command_response(packet)` | a typed response for canonical standard PTP/IP Ack/InitFail packets and the fixed-width 68-byte PCSS Ack. `Acknowledged.protocol_version` is `Some(version)` for standard Ack and `None` for PCSS, whose wire shape omits that field. The InitFail reason drives manifest-owned retry policy; consumers do not inspect packet-type literals or offsets. |
| `validate_legacy_app_init_ack(packet, expectedResponderGuid)` | `legacyApp82` 68-byte Ack check: exact length and type plus the fixed responder GUID. Bytes after the GUID are intentionally opaque rather than forced through PCSS's camera-name and padding grammar. |
| `port_for_role(connection, role)` / `socket_bindings(connection)` | the port to bind for a socket role (`command` / `event` / `liveView`); bind by role, not by the Fuji command port + `+1`/`+2` offsets. Equal command/event ports mean both roles share one listener and are demultiplexed by their first standard PTP/IP init packet; do not bind the address twice. `None` = the connection has no such socket (e.g. poll-based `wireless-tether` has no event socket) |
| `camera_initiated_transfer(model)` | BLE trigger states, optional/cached handoff, resolved endpoint, reserved count/head, metadata/data operations, chunk limit, and completion policy for the camera-controlled pull queue. Requires a manufacturer-index store so symbolic GATT names resolve. |
| `transport_close(connection)` | the manifest-resolved frame plus its declared `when` context (Fuji `app`: the 8-byte sentinel before image-transfer re-establishment), `None` when absent; malformed sentinel data is an error. Use it only in the declared context; sending it does not by itself guarantee that the endpoint is immediately redialable. |
| `modes(connection)` / `capabilities(connection, mode)` | the modes + what they can do |
| `detect_mode(connection, observed)` | which mode the camera is in, from props you read on that connection. A mode whose detection is scoped to the connection outranks an unscoped one (schema §11.34), so pass the session's real connection id. |
| `mode_entry(connection, from, to)` | a closed execution plan: PTP wire steps, a manual instruction, or an outer connection re-establishment that exits the old session and reuses the target mode's cold entry. `ModeEntryPlan.requires` is the manifest's precondition predicate for the entry; when present, evaluate it with `await_until_satisfied` over observed props before executing, exactly like `detect_mode` gating. |
| `action(connection, verb)` | the parameterized recipe for a verb (e.g. `shutter`, `getObject`). `Action.initiator.params` declares normalized `{ name, kind, required }` runtime slots, `Action.initiator.steps` is the wire sequence, and `Action.triggers` declares post-conditions (e.g. `objectsAvailable { min, max }` for PCSS shutter queue growth). A bare parameter name remains required `u64`; expanded declarations add `string` and optional values. A `PtpU32Array` capture binds a count-prefixed property reply as a collection; `TransactionId` binds the executor-allocated id of one unrepeated `sendOp`; `ForEach.collection` names a captured collection and performs no additional read. See schema §§11.22 and 11.27. |
| `selected_object_transfer(connection)` | typed lazy-gallery projection of the canonical `importObjects` per-handle preparation plus the existing chunk-read action; exposes the preparation-step index whose response is ObjectInfo and manifest-owned u64 transfer-size/u32 chunk-size slots without requiring consumers to inspect nested action ASTs; returns a contract error when a connection declares the actions with an invalid shape |
| `object_transfer_contract(connection)` | transfer strategy (`chunked` or `wholeObject`), resume policy, read/completion actions, completion timing, and per-format confidence. A completion action is eligible only after the host has atomically committed the object locally. |
| `media_format(code)` | `MediaFormatInfo` for a PTP object-format code (`name`, `vendor`, `category: MediaFormatCategory` (`Raw`/`Heif`/`Jpeg`/`Movie`/`Other`), `is_raw`, `is_movie`, `is_photos_compatible`, and optional `embedded_jpeg`), or `None` when unlisted. Filter downloads by `category` instead of matching format names. |
| `object_info_size_sentinel()` | manifest-declared `ObjectInfo.ObjectCompressedSize` sentinel (`Option<u64>`) for oversized objects, or `None` when the camera declares none. |
| `operation_available(connection, mode, op, observed)` | `Available / WrongMode / WrongConnection / Blocked / Unavailable` |
| `operations()` | the complete operation catalog: code, semantic or stable raw name, `executable`/`advertisedOnly` classification, atomic positive observed scopes, and evidence ids |
| `control_for(connection, mode, prop)` | the set-mechanism (absolute vs vendor-step; differs by connection) |
| `control_surface(connection, mode)` | semantic control roles mapped to manifest-owned properties, write effects/evidence state, effective owner, and the existing set/readback mechanism. `descriptorOnly` and other non-confirmed effects must be presented as experimental and verified by readback. |
| `focus_grid()` | tap-to-focus AF grid dimensions (`FocusGridInfo { columns, rows }`), or `None` when the manifest declares none. Pass these dimensions to `pack_af_area`. |
| `property_payload(prop)` | composite record-stream layout and allowed member list (`PayloadInfo`) for a composite property (such as `0xD212`), or `None` for a scalar or unknown property. Pass to `parse_record_stream`. |
| `property_value_width(prop)` | the manifest property's generic scalar encoder width (`u8`, `u16`, `u32`, `i16`, or `i32`), or `None` for non-scalar/unknown types |
| `descriptor_unsupported(connection, mode?, prop, observed)` | whether direct `GetDevicePropDesc` yields no usable descriptor for `prop` in the given scope (`descriptorUnsupported` or `descriptorEmptyPayload`), delegating to `camera-config` disposition matching (empty connection/mode wildcards, slash-delimited mode prefixes, `None` matching only mode-unscoped dispositions, and `when` predicates evaluated against `observed`; `false` for unknown properties) |
| `properties()` | the complete property catalog: semantic and optional source-native/PTP names, `setting`/`scaffold`/`catalogOnly` classification, atomic positive observed scopes, descriptor form/source, evidence ids, a typed descriptor-value list (`int` or `string`, matching the property type), and value metadata |
| `fixed_value(key)` | fixed scalar string for a `values:` key, or `None` when the key's policy is generated, pairing-derived, client-derived, or absent. Use `value(key)` when you need the full `ResolvedValue`. |
| `value(key)` / `value_label(prop, value)` / `decode_property(prop, raw)` / `encode_property(prop, label)` | value-policy resolution, human labels, and manifest-backed property decoding and encoding using exact rows/labels, sentinel/mask metadata, and algorithmic `PropertyValueDecoderInfo` fallbacks (`decode_property` supports `Integer`, `ShutterSpeed`, and `FNumber`; `encode_property` reverses only `FNumber` algorithmically) |
| `encode_property_text(prop, value)` / `encode_structured_integer_property(prop, values)` | PTP `STR` encoding. The structured form validates manifest-declared field count and separators without inventing model-specific limits. |

`OperationInfo.evidence`, `PropertyInfo.evidence`, and
`PropertyValueInfo.evidence` preserve entity or row provenance. Consumers can
therefore distinguish directly exercised values from accepted reference-defined
rows even when both belong to one semantic property.

Byte codecs (build/parse PTP packets, decode datasets, encode values) are exported
functions. The **G1–G3 set is complete** (see §6).

For a buffered PTP/IP TCP receive, pass an empty prefix to
`inspect_buffered_ptp_ip_frame_prefix` to get `NeedMore.required_bytes`. Read that
many bytes from the start of the frame and call again. `Ready.total_bytes`
includes the prefix and gives the number of bytes to deliver to the
complete-frame decoder or callback. Keep any surplus bytes for the next
frame. The call validates the common TCP length field and rejects each frame
whose declared length exceeds 16 MiB. The complete-frame decoder checks the
packet layout. For transfers that can exceed this receive limit, including the
`wholeObject` transfer strategy, use `PtpStreamingTransport` to read the data
phase into a sink. The complete-frame executor retains its separate data-phase
limit.

## 3. Generate bindings (uniffi 0.31, library mode, no UDL)

Build the library, then point the bundled generator at it. One binary generates
Swift, Kotlin, and Python bindings (`-l <lang>` selects the target; uniffi 0.31
auto-detects library mode without `--library`).

**Run from the workspace root.** Bindgen discovers `uniffi.toml` via cargo
metadata starting at the *current* directory; running from a subdirectory
silently falls back to default snake_case names (`camera_protocol_ffi.swift`
instead of `CameraProtocolFFI.swift`) and may fail to detect library mode
at all ("UDL file does not appear to be inside a crate").

```bash
# 1. Build the library in release mode. Pick the extension your platform produces:
#       macOS  → libcamera_protocol_ffi.a       (staticlib; also dylib for dev)
#       Linux  → libcamera_protocol_ffi.so
#       iOS    → built per-target from ci/build-xcframework.sh
cargo build -p camera-protocol-ffi --release

# 2. Build the host-only bindgen tool ONCE. It is a separate package so its
#    CLI dependencies are never cross-compiled into an iOS/Android target.
cargo build -p ptpsim-uniffi-bindgen --bin uniffi-bindgen
BINDGEN=target/debug/uniffi-bindgen

# 3. Pick the .a (or .so on Linux) and generate.
LIB=target/release/libcamera_protocol_ffi.a   # .so on Linux; .a is canonical on macOS

# Swift (iOS / macOS)
"$BINDGEN" generate -l swift  -o generated/swift  "$LIB"

# Kotlin (Android)
"$BINDGEN" generate -l kotlin -o generated/kotlin "$LIB"

# Python (Linux, optional external adapters)
"$BINDGEN" generate -l python -o generated/python "$LIB"
```

Swift emits `CameraProtocolFFI.swift` + `CameraProtocolFFIFFI.{h,modulemap}` (the
PascalCase names come from `crates/camera-protocol-ffi/uniffi.toml`). Kotlin emits
`dev/ptpsim/cameraprotocol/camera_protocol_ffi.kt` in package
`dev.ptpsim.cameraprotocol`, also set in `uniffi.toml`. A consumer that wants
its own package passes a `--config` file with a `[bindings.kotlin]
package_name` override to `generate`. Python emits
`camera_protocol_ffi.py`. Optional formatters (`swiftformat`/`ktlint`/`ruff`) run
automatically when on PATH; harmless warning if absent.

### Troubleshooting

| symptom | fix |
|---|---|
| `UDL file does not appear to be inside a crate` | You're running bindgen against a path it can't resolve to a crate. Confirm you're in the workspace root (not a subdirectory), the `--release` build actually produced `target/release/libcamera_protocol_ffi.{a,so,dylib}`, and you're passing the staticlib (`.a` on macOS) rather than the rlib. |
| Swift file is `camera_protocol_ffi.swift` (snake_case) instead of `CameraProtocolFFI.swift` | Same root cause as above: bindgen didn't find `crates/camera-protocol-ffi/uniffi.toml`, so the PascalCase override didn't apply. Re-run from the workspace root after `cargo clean -p camera-protocol-ffi`. |
| `Warning: Unable to auto-format … using swiftformat` | Harmless. Install `swiftformat` to suppress, or pass `-n` / `--no-format` to skip the attempt. The `.swift` file is still produced. |
| `cargo run --bin uniffi-bindgen` hangs over non-interactive SSH | Cargo's stdin forwarding to the child process misbehaves over headless ssh. Build the binary once (`cargo build -p ptpsim-uniffi-bindgen --bin uniffi-bindgen`) and invoke `target/debug/uniffi-bindgen` directly. |

## 4. Build + package the native library (per platform)

`camera-protocol-ffi` is `crate-type = ["lib", "staticlib", "cdylib"]`. Standard
per-platform packaging:

- **iOS:** build the **staticlib** (`.a`) for device arm64 plus arm64 and
  x86_64 simulators, `lipo`-combine the simulator archives, then
  `xcodebuild -create-xcframework`. **Verified end-to-end recipe in
  `docs/APPLE_FFI_RELEASES.md` "Build recipe"**; that's the recipe
  the explicit GitHub Actions promotion workflow ships; reuse it for local builds.
  Each promoted release
  publishes `CameraProtocolFFI-<sha8>.xcframework.zip` + a `.checksum`
  sibling for SPM `binaryTarget(url:, checksum:)`; consumer-side wiring
  is **`docs/SPM_INTEGRATION.md`** (one-line render via
  `ci/spm-snippet.sh <sha-tag>`). See `docs/APPLE_FFI_RELEASES.md` for the
  supported-slice and pinning policy. macOS is not a current release target.
- **Android:** build the **cdylib** (`.so`) per ABI (`aarch64-linux-android`,
  `armv7-linux-androideabi`, `x86_64-linux-android`), compile the uniffi `.kt`
  to a `classes.jar`, and wrap both (+ `AndroidManifest.xml` + `jni/<abi>/*.so`)
  as a real Android Archive (`CameraProtocolFFI-<sha8>.aar`) the consumer adds as
  a Gradle file dependency (`implementation(files("libs/…​.aar"))`) plus the JNA
  `@aar`. **Consumer-side: `docs/ANDROID_INTEGRATION.md`.** Built by
  `ci/build-android.sh` with the Android toolchain (`kotlinc` + JNA; `android.jar`
  from the installed Android SDK).
- **Linux / Python:** the `.so` + generated `camera_protocol_ffi.py` remain an
  adapter surface. New first-party observations come from the shipping Rust
  initiator; an external adapter must emit the same canonical contract and does
  not own a parallel action vocabulary.

`parseObservationRecord(json)` validates the exact
`camera-observation/v1` discriminator through the Rust model and returns the
complete hand-written typed mirror. Closed record variants, nested outcome and
readback enums, capture metadata, payload streaming ranges, and action roles are
all explicit in generated bindings. Arbitrary JSON values are preserved as
canonical JSON leaves so foreign bindings do not invent a second value grammar.

## 5. Integration pattern

1. **Embed the data bundle.** Ship `camera-config-data/fuji/fuji.yaml` (manufacturer)
   plus the body manifest selected by recognition (for example
   `…/gfx100ii/gfx100ii.consolidated.yaml` or `…/xa7/xa7.yaml`) as app resources; pass their
   contents to `from_bundle`. When `ci/github-linux-changes.py` selects the
   manifest-data job for a `main` push (a change under
   `packages/camera-config-data/`, a CI workflow, selector, or release-helper
   change, or a commit message containing `[ALL]`), CI attaches
   `camera-config-data-<sha8>.tar.gz` and a `.checksum` to that
   commit's `sha-<sha8>` release; extract it to vendor the bundle without
   cloning the source tree. Other releases, including Apple promotions, attach
   no data tarball. Take the data for such an FFI release from the source tree
   at the same commit so the binary and the YAML cannot drift. (Co-shipped pre-data-repo-split;
   the eventual Apache-licensed data repo will publish its own versioned
   releases.) OTA bundle loading lands later; bundled baseline for now.

   The GFX100 II consolidated manifest includes the reviewed operation and
   property inventories. Its authored `gfx100ii.yaml` source contains the
   executable recipes and curated behavior. Inventory rows marked
   `advertisedOnly` remain unavailable for execution. Positive `observedScopes`
   on an executable row record advertisement without extending its callable
   connection or mode gates. See the [firmware 2.30 audit reconciliation](../packages/camera-config-data/fuji/gfx100ii/evidence/FIRMWARE_230_AUDIT.md)
   for the captured scopes and remaining evidence questions.
2. **Pick a connection.** `connections(platform)` → present what's actually available
   here. Bring it up: `connection_establishment(connection)` returns the recipe (knock
   ports, GATT char UUIDs). BLE/Wi-Fi association remains host-owned; Rust-owned
   executors drive BLE and PCSS protocol sequencing over foreign raw-I/O traits. Bind sockets by
   role with `port_for_role(connection, role)` (`ConnectionInfo.command_framing` /
   `event_framing` tell you which codec framing each channel uses).

   PCSS has two entry paths. `run_pcss_known_address_establishment` sends
   `DISCOVERY` directly to a saved or manually supplied camera IPv4.
   `run_pcss_auto_establishment` first sends the same payload to the
   route-selected subnet-directed broadcast address and uses the first recognized,
   peer-validated callback directly. Both paths perform one fresh unicast
   rendezvous to that camera address when body policy permits recovery and the
   advertised command endpoint or first Init transport attempt is unavailable.
   Socket EOF, connection reset, broken pipe, and write-zero failures map to
   `TransportError::Disconnected`. Broadcast is not a prerequisite for PCSS.
   Both paths bind the callback listener before
   sending, require callback peer = `DSC` (and, for explicit unicast, both equal
   the requested address), parse `CAMERANAME`, `DSCPORT`, and `SERVICE`, acknowledge
   the validated callback, and connect to its `DSC:DSCPORT`. The executor retries
   any manifest-selected u32 InitFail reason with an identical request on the
   same command socket (`0x2019` is the current GFX100 II selection); other
   InitFail reasons remain fatal. Captured application delays are not protocol
   constants. Resolve the initiator identity from the same normalized
   `terminalName` supplied during pairing; do not synthesize a second PCSS-only
   friendly name.

   Before automatic discovery, use `pcss_auto_callback_terminator` to set up
   the callback stream reader. Its bytes include the final CRLF, so the host
   can return the full callback without waiting for EOF or a NUL. The lookup
   requires the same unambiguous family PCSS policy as automatic discovery.
   The observed executor reuses this listener and delimiter for recovery
   unicast. If the recognized connection specifies a different callback
   port or protocol, the observed executor returns `UnknownPlan` before
   sending a recovery knock.

   The observed entry points report discovery attempt start and
   completion, including the actual retry disposition. `CallbackReceiveFailed`
   covers errors from the receive operation or its deadline clock. Callback
   receipt means the callback won the executor's deadline race. The accepted callback event
   follows protocol and peer validation, before acknowledgment. The
   command-open event follows successful TCP connect, before Init. Both carry
   the advertised command port. In automatic discovery, acceptance also
   follows model recognition, and each event identifies its broadcast or
   recovery-unicast phase. Attempt counts start at one within each rendezvous
   round. On known-address establishment, a second
   `DiscoveryAttemptStarted { ordinal: 1, .. }` after `CallbackAccepted` or
   `CommandOpened` indicates that manifest-authorized endpoint recovery started
   a fresh unicast rendezvous.
   The successful auto-establishment outcome supplies the camera address.
   Known-address callers already have the target used to correlate stages.
   The observer runs synchronously at each transition. Keep callbacks short
   and use a monotonic clock for timing.
   Dropping an in-flight discovery attempt reports cancellation when Rust
   disposes of the future. Swift hosts using UniFFI 0.31.1 also cancel their I/O
   to end a pending call.
3. **Enter a mode.** `mode_entry(connection, from, to)` returns one
   `ModeEntryExecution`: execute `Ptp.steps` with `run_mode_entry` over the
   current transport, surface `UserInstruction`, or orchestrate
   `ReestablishConnection` as described below. Each PTP step may be `tolerant` (a
   non-OK PTP *response* is advisory: log + continue; only a transport failure
   aborts). A `retry` step reruns its complete nested sequence only for the exact
   manifest-declared PTP response codes; transport failures and unselected
   responses escape immediately. `sendOp` `params` are literals **or** a named
   runtime slot (`EntryParam.Runtime { slot }`). Callers supply ordinary runtime
   values, while a manifest `capture: transactionId` binds the executor-allocated
   transaction ID for a later step (for example reference app's `openCaptureTxId`). PCSS
   live-view stop is separately manifest-authored as literal `0x1018(1)` and does
   not consume that reference app transaction capture.

   `ReestablishConnection` is an outer lifecycle, not a PTP step. Execute its
   `exitSteps` on the old session, including any orderly transport close; release
   the current network association; obtain `establishment(model, connection, ...)`;
   walk `postExitReadiness` and then `steps` with the supplied
   `establishmentParams`; associate to the resulting network; open a fresh PTP/IP
   session with reset transaction state; then execute the cold
   `mode_entry(connection, None, to)`. Do not substitute an immediate redial when
   `commandListenerVolatile` is true. A `CloseSession { transportClose: true }`
   closes auxiliary socket roles normally, sends the resolved transport-close
   frame on the command socket after the PTP CloseSession response, flushes it,
   and closes the command socket cleanly.

   Store construction fails closed when a re-establishment has no connection
   establishment mechanism, no cold PTP entry, an incomplete UniFFI step mirror,
   or (for manufacturer-index stores) parameter keys that do not exactly match
   the resolved establishment plan. A consumer never receives a destructive
   partial plan.
4. **Drive controls, gated.** Before any op: `operation_available(...)`. To set a
   value: `control_for(...)` tells you the mechanism; the codec encodes the bytes.
5. **Detect state.** Feed observed prop values to `detect_mode` / `operation_available`
   (the predicate `requires`). You read them off the wire; the engine evaluates.

On the GFX100 II, a `wireless-tether` client can drain the capture queue during
`shooting/stills` with live view open. Enumerate handles, read object info and
an optional thumbnail, then download the whole object. Delete the queued object
after a successful download. This sequence needs no switch to `image-transfer`.

For a camera-initiated transfer, retain the latest values for every returned BLE
trigger state and act only when its match rule holds. Open the resolved endpoint,
read the declared count, and execute the returned mode entry. Run the metadata
probe immediately after the count read when `metadata_phases` contains
`afterCountBeforeModeEntry`, and after the mode entry when it contains
`afterModeEntry`; both may be declared. Then read the chunk limit and pull the
fixed queue head. A head completes only after the full data phase and its final
OK response arrive; neither socket close nor a transport sentinel is a
queue-completion signal.

The service seeds the PTP pull queue from its media inputs. Set
`camera_initiated_transfer_active` through the generic state overlay to activate
reserved routing. An ordinary count read before activation cannot redirect
public object lookup. The optional BLE socket can serve the manifest's baseline
and trigger values with the [wake and transfer scenario](TRANSPORTS.md#scenario-ptpsim-ble-scenariov1).

## 6. Status: what's ready vs pending

- **Ready:** the §A query surface (above) + `operation_available_explained`
  (`GateExplanation`, the resolution trace for telemetry); per-connection socket
  bindings by role + wire framing (`port_for_role` / `transport_close` /
  `command_framing`, #133/#140); the GFX100 II manifest across **all five connections**
  (`app` WiFi-AP, `ble`, `wireless-tether` PCSS, `usb`, `xlv` HTTP); firmware-tier
  overlays via `ConfigStore.from_tiers(body, manufacturer, fw_overlays)` (e.g.
  `fw2.40.yaml` flips XLV to HTTPS).
- **Codecs (§B): G1–G3 landed + in the bindings.** G1: manifest-built `app82`,
  `legacyApp82`, and `standardPtpIp` init packets plus `validate_init_ack` /
  `validate_legacy_app_init_ack`; transport-close frames come from `transport_close`. G2:
  `encode_value(raw, width)` (generic 8-, 16-, and 32-bit scalar
  width encoder) plus `ConfigStore.encode_property(prop, label)` /
  `decode_property(prop, raw)` for manifest-backed property value rows, generic
  sentinel/mask forms, and algorithmic decoders (`PropertyValueDecoderInfo`).
  Per-value semantics live in data, not app switch tables. G3: packet
  framing `build_command` / `build_data` / `parse_response` / `parse_data_payload` /
  `parse_data_phase` (standard framing streams `StartData`/`Data`/`EndData`; the Fuji
  compressed and USB channels deliver the whole data phase in one type-2 `Data` frame,
  reconciled byte-exact against the wire, #143) / `parse_event`, plus dataset codecs
  `parse_object_info` / `parse_device_prop_desc` / `parse_device_prop_desc_list` /
  `parse_record_stream` (manifest-declared composite properties) /
  `parse_object_handle_list` (0xd621). Framing is selected per call by
  `PtpFraming { Standard | Compressed | Usb }`, which you **read from the manifest**
  (`ConnectionInfo.command_framing` / `event_framing`), never a `kind→framing` map in app
  source.
- **Property value capabilities are scoped.** `PropertyInfo.value_profiles` carries
  connection/mode-specific legal rows when a camera path does not expose a useful
  `DevicePropDesc` list, or when a descriptor is too broad for a body/mode. Clients should
  filter UI/write choices from those profiles when present, use each row's `raw` as the
  canonical write value, treat `aliases` as readback/input matches, and avoid sending rows
  marked `legal: false`. `value_encoding.masks` carries additional flag/sentinel forms
  alongside the legacy single `sentinel`, and `value_encoding.decoder` exposes optional
  algorithmic `PropertyValueDecoderInfo` fallbacks (`Integer { min, max }`,
  `ShutterSpeed { fraction_mask, scale }`, and `FNumber { scale }`). Exact `value_rows`
  and `labels` win first; `FNumber` formats positive power-of-ten scaled values as
  `F`-prefixed decimals (such as `F2.0` or `F11`) and also supports reverse encoding of
  `F`-prefixed labels in `encode_property`.
- **Semantic assertions retain their evidence.** Catalog rows expose canonical-name,
  source-native-name, typed value-row, and scoped-profile provenance from the durable
  `semanticAssertions` ledger. Each provenance record includes the evidence reference,
  epistemic class, confidence, alternatives, and falsifier. Wide integers remain
  canonical decimal strings in the typed value enum. This surface is descriptive only;
  it does not change operation availability, property access, state, gates, responses,
  current/default values, descriptors, or write behavior.
- **Sync only.** A stateful session driver (feed/poll) is a later phase; today's
  surface is synchronous pure queries.

## 7. Golden rules

- **Transport = data + your I/O.** Adding wireless-tether/USB/HTTP is: the manifest
  already has it (or add a row) + your platform's socket/USB/BLE code. The binding
  surface does not change. If you find yourself wanting to change the seam to add a
  transport, stop: that's the thing we designed against.
- **No protocol literals in app source.** Opcodes, prop codes, mode values, ports → ask
  the manifest. A CI grep for PTP hex literals in app sources should stay empty.
- **No shutter, live-view, recording, or transfer sequences in app source either.** Verbs
  like startLiveView / pollLiveView / stopLiveView / startRecording /
  stopRecording / shutter / enumerateObjects / getObject are connection-specific recipes:
  the PCSS shutter is a 3-beat `0xD039 + 0x100E` dance, the reference app shutter is
  `0x100E + 0x9022` cleanup. Don't hardcode either; ask
  `action(connection, ActionVerb::<verb>)`. Read `.triggers` (e.g.
  `[ObjectsAvailable]`) to plan UX side-effects without per-transport knowledge;
  the camera-knowledge that's coming next stays out of your code.
  See `docs/plans/action-verbs.md`.
- **Collection reads and iteration are separate steps.** Execute a
  `GetProp` carrying `CaptureSourceInfo::PtpU32Array` through its declared retry
  policy, store the decoded elements under the capture's `bind`, then let
  `FfiLoopKind::ForEach.collection` iterate that collection. Do not re-read the property
  inside the loop or widen the collection retry around its body; a failed body
  must not replay completed object work.
- **Catalog classification is a safety boundary.** `OperationInfo.kind` is
  `executable` for authored behavior and `advertisedOnly` for inventory rows.
  The latter means only that the code was advertised in each listed atomic
  `(connection, mode, state)` scope. It is enumerable, but
  `operation_available` returns `Unavailable` and it must not be invoked solely
  from that row. Observation inventories default to `partial`; absence has no
  negative meaning. Only an explicitly `complete` inventory for the exact
  camera, firmware, connection, mode, state, and observation context can support
  a reviewed negative assertion.
- **Settings UI filters on `PropertyInfo.kind`.** The typed `PropertyKind`
  resolves omitted manifest classifications to `setting`. Props classified as
  `scaffold` (the wireless-tether `0xD039 / 0xD1BC / 0xD21C / 0xD207`
  virtual-shutter, live-view selector, and keepalives) look writable on the
  wire but are protocol mechanics, NOT
  user-facing values. Don't surface them in settings UI; a generic
  set-prop-by-name path must skip them. `catalogOnly` properties are likewise
  enumerable but are neither settings nor implicit write claims.
- **Keepalives are actions.** For a connection that declares
  `ActionVerb::Keepalive`, execute that action as the caller-scheduled session
  maintenance iteration. The manifest names the wire writes; it does not encode
  a fixed cadence.
- **Secrets stay out of the bundle.** Access-gate material (the XLV bearer token, BLE
  pairing secrets) is **not** in `camera-config-data` and never comes over this surface;
  your app supplies it out-of-band (a private overlay). The manifest only says *that*
  a token is required, not how to mint it.

## 8. Validate against the simulator

`services/camera-sim-service` runs the same manifest as a responder (IPv6 + control
HTTP). Point your app at it to exercise connect / live-view / browse / download without
a physical camera, and to A/B the FFI path against your legacy codec before cutover.
The occurrence-scoped `GET`/`POST`/`DELETE /faults` contract and trace evidence
are defined in `DESIGN.md`; consumers should use that registry rather than add
camera-specific simulator branches.

A startup `StateOverlay` can pin property values before `Server::run`. A props-only
overlay changes only the listed properties. It preserves the current phase, session
state, active mode, and gate progress. The same overlay shape is available at runtime
through `PATCH /state`.

`GET /state-overlays` returns a bookmark for the current service run. The
response contains a `generation` unique to that run, the configured `profile`
and `connection`, the latest accepted overlay `cursor` (initially zero), and an
empty `entries` array. Save bookmarks before and after the interval to capture.

`GET /state-overlays?after=N` returns the same fields with all retained entries
after N in application order. Each entry contains its `cursor` and a validated
`overlay` suitable for `PATCH /state`. The service retains the latest 64 applied
runtime patches across all control clients. A patch that fails validation
returns HTTP 400 and leaves the cursor unchanged. If an auxiliary listener
fails to synchronize after application, the patch returns HTTP 500 and its
overlay is already in the history. An expired or future cursor returns HTTP 400.
Check that both bookmarks and the export have the same generation, then take
entries through the ending bookmark. Replay them on a fresh service with the
same profile, connection, starting state and fixture sets.
Startup overlays, other control verbs, and wire traffic have separate semantics
and do not advance this cursor. The export contains no HTTP request metadata.

The overlay's `states` field enters or leaves a manifest-declared simulator state
(`MANIFEST_SCHEMA.md` §11.32), such as the GFX100 II's empty memory card slot 1. A
state changes only the simulator's responses to the operations the manifest lists for
it. States are not part of the FFI surface. The executor reports the resulting
failure like any other PTP failure, unless the action declares a failure condition
for it (`MANIFEST_SCHEMA.md` §11.33; see "PTP failure conditions" below). The GFX100 II
`enumerateObjects` and `importObjects` actions both declare one for the empty slot 1
response, because both run the same page-selection step that the camera refuses.

`POST /control/advance-property` accepts a property code such as
`{"code":"0x500D"}`. It advances the current value by one position in the loaded
manifest descriptor enumeration and wraps the final value to the first. Existing
property reads return the new value on the active session.

### Opt-in dated card fixture

Ordinary runs serve the static files scanned from `--media-root` and keep PCSS
queue policies unchanged. To exercise live-view still capture and later
image-transfer reconciliation without replacing catalog or `ObjectInfo` replies
through `/faults`, opt into the deterministic dated card fixture with
`--dated-card-fixture`, `--dated-card-config <file>` (schema
`ptpsim-dated-card-fixture/v1`, example at
`packages/fixtures/dated-card/burst-and-delayed.yaml`), or
`PUT /control/dated-card`.

When enabled, the card starts with a deterministic pre-shoot catalog of numbered
JPEG and RAW pairs (`DSCF0001.JPG`, `DSCF0001.RAF`, `DSCF0002.JPG`,
`DSCF0002.RAF` by default) under a stable `storage_id` (`0x00010001`) and
`cardId`. Each file supplies a decodable PTP `capture_date`
(`YYYYMMDDTHHMMSS`), exact file size, embedded preview thumbnail via `GetThumb`,
and stable deterministic source bytes via `GetObject` and `GetPartialObject`.
Each completed still release appends the next numbered JPEG and RAW sibling and
keeps the card, its identity, and existing handles intact across mode changes
and reconnections. Failed releases (for example a faulted or out-of-mode
`InitiateCapture` or failed postview read) and cancelled releases (for example
`TerminateOpenCapture`, `CloseSession`, or disconnect before postview read) do
not create photos or advance the shutter plan.

Each entry in `shutters` configures one subsequent successful still release:

- `timestampDeltaSecs`: seconds added to the previous capture timestamp. Omit to
  use `captureIntervalSecs`, or set `0` to place two adjacent captures in the
  same second.
- `files`: `"pair"` (default, numbered JPEG and RAW sibling), `"jpegOnly"`
  (numbered JPEG without its RAW sibling), or `"missing"` (shutter succeeds on
  the wire without adding card files).
- `delayEnumerations`: number of catalog handle enumerations (`GetObjectHandles`
  or computed `objectHandles` reads such as `0xd621`) that keep the capture
  hidden before exposing it. `POST /control/dated-card/reveal` exposes pending
  delayed files immediately.

Reset or disable the scenario through the control endpoint or `camera-simctl`:

- `POST /control/dated-card/reset` (or `camera-simctl dated-card reset`)
  restores the configured pre-shoot catalog, handles, and shutter plan cursor
  without restarting the service.
- `PUT /control/dated-card` (or `camera-simctl dated-card set --config ...`)
  loads a fresh configuration and resets the card to its baseline.
- `DELETE /control/dated-card` (or `camera-simctl dated-card clear`) disables
  the fixture and restores the ordinary file-backed scan of `--media-root`.
- `GET /control/dated-card` (or `camera-simctl dated-card get`) reports the
  current `cardId`, `storageId`, visible and pending counts, completed capture
  count, active configuration, and optional `lastError` string. `lastError` is
  omitted when no dated-card capture error is active or when the fixture is
  disabled. When a completed still capture fails to update the dated card (for
  example, DCF file numbering exceeds `9999` or a capture timestamp overflows),
  `GET /control/dated-card` and `POST /control/dated-card/reveal` include
  `lastError` with the error message. A subsequent successful dated-card
  capture, `PUT /control/dated-card`, `POST /control/dated-card/reset`, or
  `DELETE /control/dated-card` clears `lastError`.

When a camera-initiated transfer queue is active, newly visible compatible
handles from still captures or delayed reveals append to the queue without
resetting in-progress queue position or delivered byte ranges. Replacing,
resetting, or disabling the dated card rebuilds the queue from the resulting
catalog.

The dated card fixture is incompatible with PCSS transfer queues
(`--pcss-shutter-enqueue-count > 0`, `--pcss-reusable-queue`, or a `pcssKnock`
connection).

The bounded `scripts/acceptance-transfer-teardown.sh` runner completes an
image transfer, then exercises orderly `CloseSession`, a typed close response
failure, a close response timeout, abrupt command-socket loss, and a
simulator-requested command abort. It uses the generic `/faults` API for the
failure cases and checks `/state` after the transfer and after cleanup. The
`/trace` response includes a `ptpip.close_session` event with the operation
transaction and response outcome, followed by `ptpip.command.closed`. The
closed-event outcomes are:

- `peerClosedAfterCloseSession`: the peer reached EOF after a successful close response;
- `transportLost`: the peer reached EOF without a successful close response;
- `transportAbort`: a command read or write failed at the service boundary;
- `serverAborted`: an injected simulator close fault intentionally dropped the command socket;
- `serverCancelled`: the service stopped an active standard command connection.

The transport outcomes confirm simulator session cleanup and do not establish
that a physical camera completed its own graceful shutdown.

## 9. Pull-model surface: manufacturer index (BLE-MVP)

The seam the **greenfield iOS rewrite** consumes. Same `ConfigStore`, different
constructor + a few new methods. The app pushes observations to the FFI and gets
decisions back. **No UUIDs, byte literals, or model names in app source.**

Authoritative spec: `docs/MANIFEST_SCHEMA.md` (the contract tiebreaker).

### 9.1 Load (manufacturer index + every model body it references)

```swift
let store = try ConfigStore.fromManufacturerIndexWithDefaults(
    indexYaml: bundleString("fuji/index.yaml"),
    manufacturerYaml: bundleString("fuji/fuji.yaml"),
    modelBodies: [
        KeyValue(key: "gfx100ii", value: bundleString("fuji/gfx100ii/gfx100ii.consolidated.yaml")),
        KeyValue(key: "xa7", value: bundleString("fuji/xa7/xa7.yaml")),
        KeyValue(key: "fuji-generic", value: bundleString("fuji/fuji-generic/fuji-generic.yaml")),
    ]
)
```

Fail-fast: missing body → `MissingModelBody`; unknown family → `UnknownFamily`; bad
YAML at any layer → `IndexParse` / `BodyParse`; unresolved or malformed transport
identity values → `Contract`. The defaults-free `fromManufacturerIndex` remains
available for manufacturers whose indexed bodies are entirely self-contained.

### 9.2 Pull-model calls

| call | gives you |
|---|---|
| `recognize(observation)` | `Recognition::Candidate{model, connection, confidence, runtimeScope}` / `Disambiguate{family, candidates, runtimeScope, hint}` / `NoMatch`. `runtimeScope` is `Vec<KeyValue>` carrying facts derived from the observation. |
| `confirmDeviceInfo(model, deviceInfo)` | Confirms parsed PTP manufacturer and model against the selected manifest body after normalization. Use this before persisting a vendor-level USB candidate. |
| `isFallbackModel(model)` | Returns `true` for an indexed family baseline and `false` for an indexed specific profile. Returns `nil` for an unknown model or a store without a manufacturer index. This is manifest metadata, not evidence of physical camera identity. |
| `reconnectPolicy(model)` | The manifest-authored saved-camera scan window. `None` means the model has no automatic BLE reconnect contract. |
| `reconnectDecision(model, observation, persistedScope)` | Classifies a fresh advert for one saved camera as `Wake{plan, runtimeScope}`, `Ready{plan, runtimeScope}`, or `NoMatch`. The manifest owns advert-state recognition, identity keys, and plan selection; callers must not infer readiness from a cached peripheral. |
| `recognizeReadyForReconnect(observation, persistedScope)` | Returns `ReadyReconnectRecognition::NoMatch`, `Candidate{candidate}`, or `Disambiguate{candidates}`. Each `ReadyReconnectCandidate` contains `model` and `isFallback`. Candidates are profiles whose existing reconnect decision is `Ready` for the supplied observation and saved scope. |
| `establishment(model, connection, initialScope)` | `EstablishmentPlan { planHandle, mechanism, prerequisite?, postExitReadiness: [Step], steps: [Step], activities: [ConnectionActivityDescriptor], wifiHandoff? }`. Activities contain the plan's executor spans followed by the selected connection's host activities (§11.23). A typed host establishment is executable contract: `networkIdentityExact` requires the observed identity to exactly match its runtime-scope key, and `retainedSessionOpen` opens and keeps the real session as reachability proof. Each descriptor's `optional` presentation marker distinguishes a conditionally inapplicable activity from one that is still upcoming; it never controls whether the executor runs that activity. `initialScope` is typically the `runtimeScope` from a `Candidate`. After an orderly feature exit, walk the optional `postExitReadiness` sequence before replaying `steps`; do not infer readiness by negating a launch predicate. |
| `bleAction(model, action)` | `BleActionPlan { action, params, steps, evidence }` for a named BLE-native control action (such as `remote-shutter` or `write-gps`) runnable over the resting BLE link via `runBleAction`, or `None` when the model or action is unknown or the store has no manufacturer index. |
| `refineEstablishment(planHandle, firmware, scope, nextStepIndex)` | validates the plan handle and returns `NoChange` or `ReplaceTail{steps, activities}` per §11.5/§11.23; replacement activity spans are relative to the returned tail. Invalid handles/indices are errors. Current manifests return `NoChange` because no establishment overlays exist yet. |
| `connectionEstablishment(connection)` | Single-body connection bring-up, including the connection's host-owned activity descriptors. Descriptive work uses `hostCheckpoint`; executable gates use typed `hostEstablishment` actions (§11.23). |

`ScanObservation::BleAdvert` carries `{ serviceUuids, manufacturerData?:
{ companyId, payload }, serviceData: [{uuid, payload}], localName?,
txPower?, adRecords: [{adType, payload}] }`. Populate every field your
platform exposes and leave the rest nil/empty; signature predicates over an
absent field evaluate false, never error (plan §11.14). `manufacturerData.payload`
is the bytes AFTER the 2-byte company id: split iOS
`CBAdvertisementDataManufacturerDataKey` into `(companyId LE, payload)`;
Android `getManufacturerSpecificData(id)` is already the payload.
CoreBluetooth cannot supply `adRecords`; leave it empty on iOS.

`ScanObservation::UsbAttachment` carries `{ platform, vendorId, productId }`.
The engine matches the raw IDs against each connection's USB discovery data
and its automatic-recognition platform list. Product ID matching applies only
when the manifest declares an evidenced PID. The current GFX100 II row is a
vendor-level candidate, so run its `readDeviceInfo` action and require
`confirmDeviceInfo` before saving the model identity.

A plan that launches a camera Wi-Fi access point can carry `wifiHandoff`, a
`WifiHandoffPolicy { maxAttempts, retryDelayMs, join: { settleMs,
associationTimeoutMs }, sessionOpen: { settleMs, maxAttempts, retryDelayMs } }`.
After walking `steps`, the consumer uses it to join the returned network and
open the PTP/IP session: settle, join, confirm association, settle, open with
bounded retries, then retry the whole join and open on qualifying failures.
The settles apply only to a fresh launch; a rejoin with held credentials skips
them. MANIFEST_SCHEMA §11.31 defines the
loop, the clock origins, and which failures are retried. `wifiHandoff` is nil
when the plan declares no policy; the consumer then uses its own defaults.

Use `runEstablishmentWithWifiJoinExpiry` for a fresh Wi-Fi launch. It returns
the usual walk result in `outcome` and a single-use `wifiJoinExpiry` object
when the successful plan declares `wifiHandoff.join.expiry`. Run its async
`awaitExpiry()` alongside the Wi-Fi join and association check, including the
fresh-launch settle. The method returns `Expired` when
it reads the declared expiry value over the walk's BLE transport. End the
join for that launch if expiry wins. A thrown `ExecutorError` indicates
observation failed and leaves the AP state unknown. Call the object's
`cancel()` and await completion when association succeeds, the join ends,
or the attempt is superseded. An interrupted watch returns `Cancelled`.
The explicit call also works in host bindings that do not propagate task
cancellation into Rust. Keep the
walk's BLE link bound to that launch until observation ends. An unused
object performs no I/O. Walks without the declaration return nil for
`wifiJoinExpiry`. Each read emits the usual `StepObserver` reports at the path
`wifiHandoff.join.expiry`.

Saved-camera reconnect is a fresh-observation loop. For each advert, call
`reconnectDecision` with the scope persisted from pairing. `Wake` means walk the
returned wake plan, expect the peer to disconnect while booting, then resume the
scan. `Ready` means walk the returned reconnect plan. `NoMatch` is ignored. Stop
after `reconnectPolicy.scanTimeoutMs` and surface unavailable/retry UI. Startup and
already-paired signatures can be reconnect-only, so they do not appear in normal
`recognize` results.

A reconnect route requires every declared identity key to be present in both
the fresh observation scope and the persisted scope, with equal values. Missing
captures, missing saved values, and unequal values reject that route. Matching
routes retain their manifest order and their declared `Wake` or `Ready` result.
Profile selection and baseline metadata do not authorize changing saved model
ids or replacing saved credentials with observation scope.

`recognizeReadyForReconnect` evaluates indexed profiles in declaration order.
Only `Ready` decisions are eligible. An earlier eligible `Wake` route within a
profile excludes that profile even if a later route could return `Ready`.
Fallback candidates are removed only when a specific `Ready` candidate survives.
Multiple remaining candidates retain declaration order in `Disambiguate`; the
selector does not choose among them. Non-BLE observations and stores without a
manufacturer index return `NoMatch`. Pairing recognition has separate eligibility
rules and is unchanged.

These candidates are advisory compatible profiles, not proof of the physical
camera model. Continue using `reconnectDecision` for the original saved model
to obtain its executable plan and fresh scope. A candidate must not turn that
model's `NoMatch` into another profile's connection or silently change its saved
model id. The selector returns no executable plans or replacement credentials.

X-A7 migration is intentionally one-time and explicit. Records created before
the dedicated `xa7` model remain keyed as `fuji-generic`; persistence ids are
never silently re-keyed. Delete the saved X-A7 and pair it again so recognition
selects `xa7` and the legacy app establishment and transport contract.

### 9.3 Walking plans: the Rust executor

The engine walks its own plans (#246). Implement two small foreign traits and
hand them to the executor entry points; Rust owns plan walking,
capture/transform/predicate evaluation, the retry ladder, wall-clock budgets,
`if`/`replaceTail`, and the per-step telemetry stream:

- `BleExecutorTransport` (a `with_foreign` async trait, raw I/O only):
  `connect` / `awaitDisconnect` / `requestMtu` / `ensureServicesDiscovered` /
  `read` / `peripheralName` / `write` / `writeWithNotificationFence` / `subscribe` /
  `nextNotification` / `sleep`.
  `awaitDisconnect` resolves when the connected peer drops the link and may
  pend indefinitely; the executor races it against the step's manifest
  `timeoutMs`. `peripheralName` returns the bound peripheral's platform name
  as UTF-8 with any NUL terminator removed (`CBPeripheral.name` on
  CoreBluetooth, which hides the GAP service). A host whose stack exposes the
  GAP service should answer it with a GATT 0x2A00 read, which is what the
  reference app sends (§11.4b). An unavailable name is a transport error,
  never an empty string.
- `UsbExecutorTransport` (a `with_foreign` async trait): raw USB I/O only,
  for `usb` (raw) connection establishments (§11.29). `claimInterface` /
  `bulkOut` / `bulkIn` / `nextInterruptEvent` / `releaseAndClose` / `sleep`.
  `claimInterface` takes the interface's resolved class/subclass/protocol
  triple. `nextInterruptEvent` may pend indefinitely; the executor owns
  every deadline and races each pending call against `sleep`, exactly like
  the BLE trait. Every method fails with `UsbTransportError`
  (`NotConnected`, `DeviceGone`, `Stall`, `Timeout`, `NotAuthorized`,
  `ClaimFailed { owner }`, `OpenFailed`, `Failed`).
- `StepObserver` receives the `StepReport` outcome stream: `Started` plus
  exactly one terminal (`Succeeded` / `Tolerated` / `Failed`) per step at every
  nesting level, with a `stepPath` position path (`steps[3].bleWrite`,
  `steps[5].if.then[0].bleRead`). Reports include optional activity id/version
  correlation. Map them onto your diagnostic telemetry bus.
- `ConnectionActivityObserver` receives the semantic activity stream from
  manifest-declared executor spans: `Started`, `Retrying`, and one terminal
  `Succeeded`, `Failed`, or `Cancelled`. A retry carries its local attempt
  ordinal/limit plus a typed failure whose context contains only
  manifest-selected, decoded scope values. Terminal events carry an
  activity-wide retry summary so consumers can aggregate retries without
  reconstructing them from local ordinals. Host-checkpoint activities are
  driven by the host and are never emitted by this executor. Use the
  descriptor's `optional` marker only when presenting declared activities; it
  is not an executor branch or run condition.

| call | walks |
|---|---|
| `runEstablishment(store, planHandle, transport, observer, activityObserver, initialScope, initialEncodings, runtimeParams)` | the plan's `steps`, including §11.5 `acquireFirmware` refinement. `initialScope` / `initialEncodings` are the `Candidate`'s `runtimeScope` / `runtimeScopeEncodings`; thread both verbatim so a `{ captured: … }` write-back re-encodes with the capture's true encoding instead of an app-side guess (#43). The returned `ExecutionOutcome.summary` carries the establishment confirmation verdict and tolerated-step aggregate described below. |
| `runBleAction(store, model, action, transport, observer, initialScope, runtimeParams)` | a named BLE-native control action (#91) over an already-established link; no refinement. |
| `runPostExitReadiness(store, planHandle, transport, observer, activityObserver, initialScope, initialEncodings, runtimeParams)` | the plan's `postExitReadiness` gate. Run it after an orderly feature exit, before replaying `runEstablishment`. A plan whose establishment declares no gate returns immediately with `stepsRun == 0` and touches no I/O; a handle with no establishment at all is `UnknownPlan`, same as `runEstablishment`. |
| `run_usb_establishment(store, planHandle, transport, observer, activityObserver, initialScope, initialEncodings, runtimeParams)` | a raw `usb` connection's establishment plan (§11.29): USB verbs over `UsbExecutorTransport`, with the same scope and encoding threading as `runEstablishment`. |

Activity display roles are consumer-neutral hints: `connecting`,
`waitingForCamera`, `confirmingPairing`, `preparingConnection`,
`startingNetwork`, `joiningNetwork`, and `openingSession`. Unknown future role
tokens cross the FFI as `Unknown { raw }`. An activity may also carry an
optional `title`: consumers prefer `title` over `displayRole` copy for
per-activity rows, while `displayRole` remains the connection headline and the
fallback when `title` is absent. `title` is authored per activity and is absent
by design outside the activities that have curated copy (the shipped
`camera.session.open.usb` and `camera.reconnect.restore` activities are
untitled); a missing `title` is not a data bug, so the fallback path stays
live. `defaultExpectedDurationMs` is a
curated p75-like initial display seed only; it is a conservative estimate, not
a measured guarantee, and MUST NOT be used as an execution deadline. The
executor emits retry ordinals as total-attempt positions (`2` of `3`), keeps an
activity alive across tolerated failures, and emits exactly one `Cancelled` if
its future is dropped while an activity is active (§11.23).
`ConnectionActivityRetry.ordinal` and `limit` apply to the retry primitive that
emitted the event; they may reset when a later primitive retries within the same
activity. `ConnectionActivityTerminalSummary.retryCount` counts every replay
across the complete activity. Its optional `lastRetry` preserves the exact
failure that triggered the most recent replay, including manifest-curated
context captured before the scope advances on a recovered attempt. A terminal
`Failed` event additionally carries the final failure; non-manifest retry paths
have an empty curated context rather than exposing diagnostic strings as
policy. Session correlation, timestamps, camera/client identity, and build
provenance remain host-owned telemetry-envelope fields rather than executor
events.
Firmware refinement preserves one activity lifecycle across the splice when
the first replacement span repeats the active descriptor's id, version, and
metadata; a different identity or version starts a new lifecycle.

`ExecutionOutcome.summary` is an `EstablishmentWalkSummary` with
`confirmOutcome`, `toleratedStepCount`, and `toleratedStepPaths`.
`confirmOutcome` is `Satisfied` only when the one manifest step marked
`confirms: registration` succeeds, `Unsatisfied` when that step fails or its
`if` branch is skipped, and `NotDeclared` when the plan has no marker. A
tolerated anchor failure still completes the walk. Tolerated paths are the same
strings emitted by `StepObserver` (for example,
`steps[5].if.then[0].bleRead`), ordered as executed. Hosts that walk the
loader-visible `EstablishmentPlan.steps` themselves receive the same marker as
`StepOptions.confirms` and must apply these semantics. The loader permits the
marker only on `bleRead`, `bleNotify`, and `bleAwaitUntil`, including inside a
one-shot `if` branch, and rejects duplicate markers.

`ConfigStore.ble_notification_response_sources(plan_handle)` returns the
notification UUIDs with connection-lifetime responses. Start one consumer per
source when the plan's subscribe succeeds and retain it while that peripheral
is connected. Drain the transport's buffer from subscription time and handle
subsequent deliveries through the same consumer. Rebind on reconnect and stop
the consumer when its link ends. Use the current local civil date and time for
each `ble_notification_response(plan_handle, characteristic, notification, local_time)`
call. Both queries return `CodecError` for an unresolvable BLE plan handle.
A plan that declares no responses yields an empty source list and no write. A matching response returns
a characteristic and bytes for an acknowledged write on that same link.
Serialize writes and discard work that belongs to a closed link. The finite
establishment executor returns normally while this host-owned consumer runs.

The X-A7 `legacy-app-pair` and `legacy-app-reconnect` plans declare no marker,
so their `confirmOutcome` is `NotDeclared`. A completed walk does not show that
the camera accepted the registration; which event ends the X-A7 pairing screen
is unknown (#355). Several of their steps are tolerant because the legacy
vendor mobile app continues past the same failures. Check `toleratedStepPaths`
before treating the body as fully registered. When one of these paths is
tolerated, this is what is missing:

| path | missing when tolerated |
|---|---|
| `steps[11].bleRead` | `reservationAfterShooting`. The app uses it only for analytics. |
| `steps[12].bleRead` | `pairedSmartDeviceCount`. |
| `steps[13].bleRead` | `firmware`, the 0x2A26 firmware version string. |

Other tolerant steps cover optional writes, reads, and subscribes that the app
treats the same way. The serial (`steps[9]`) and SSID (`steps[10]`)
reads are strict, so a walk without them fails. Two later steps are strict
as guards against a dropped link. The AP-state subscribe (`steps[22]`) is
strict because the app never marks the link ready when its remaining CCCD
writes fail without a callback, as on a dropped link. The tail AP-state read
(`steps[27]`) is strict because the app marks the link ready without waiting
for it, so the manifest needs a later strict step to catch a drop after the
subscribe. A link that drops anywhere up to `steps[27]` fails the walk. Only a
drop during the final transfer-state read (`steps[28]`, tolerant, the last
step) can still complete.

`legacy-app-establish-wifi-ap` fails with `ConditionRejected` when the camera
reports AP state 3. In the legacy vendor mobile app, state 3 means reserved or
automatic transfer, and the launch ends as not connectable. Present it as the
camera being in its reserved (automatic) transfer state, so it cannot start
this function now, rather than as a refusal of the request.

### 9.4 Walking PTP entry and action plans

`PtpExecutorTransport` is the raw PTP/IP seam for mode entries and named
actions. The host retains socket ownership, cached session identity, network
association, and outer transition orchestration. Rust owns the `EntryStep`
grammar, transaction ordering, PTP/IP framing, response tolerance, retries,
captures, predicates, loops, deadlines, and outcome streams.

The transport reserves transaction ids, exchanges complete command-channel
frames, pulls complete event-channel frames by requested event code, opens an
auxiliary channel when the plan reaches `openChannel`, closes or reopens the
command session when a plan says so, and provides `sleep(ms)` as the host clock.
The host MUST NOT eagerly open manifest-managed auxiliary channels: their camera
listeners may be unavailable until the preceding PTP operation succeeds. Opening
a channel establishes transport only; the host starts long-lived readers and mode
polling after `runModeEntry` returns successfully. Event delivery MUST retain
nonmatching frames for their normal
consumers; the executor parses and verifies the returned matching frame. The
executor uses the connection's declared command/event framing, including the
standard PTP/IP `StartData`/`EndData` sequence, and races every pending
transport call against that clock. An ordinary step has a 60-second aggregate
budget in addition to the 10-second per-call backstop. Wire-operation steps
declaring `timeoutMs` override the 10-second per-call backstop and scale their
leaf or enclosing composite step deadline accordingly. `awaitUntil.timeoutMs`
gates starting new polls and `onEach` steps, and bounds event waits and
inter-poll sleeps; an already in-flight command-channel poll or `onEach` step
finishes under its own per-op or step deadline so no command reply is orphaned,
succeeds if its final reply satisfies `until`, and adds single-step overrun
headroom to enclosing composite budgets. When a deadline wins a race or the
caller cancels the whole exported future, the losing foreign future is dropped.
Socket reads may therefore remain pending indefinitely: consumers must not add a
second semantic timeout or retry policy around them.

After command initialization, call `open_ptp_ip_session` on the held command
lane before ordinary transactions. Rust uses the manifest's command framing and
the native initiator's default session ID. Use the same lane and transaction
allocator for actions and `close_ptp_ip_session`. Each call reserves one
transaction ID and returns only after checking a matching OK response. The
host owns the socket and may send close after acquiring session ownership.
`SessionAlreadyOpen` is a typed `Rejected` result. Retire the unowned command
socket and leave the current session with its owner. A fresh connection may
try again after that owner releases the session.

Both calls use the host clock for a 10-second transaction deadline. Keep the
command lane exclusive for each call and make the callbacks cancellation-safe.
Retire the lane after an incomplete or invalid reply, including on timeout or
cancellation, so a late response cannot reach the next caller.

`standardPtpIp` is the exception whose event channel is part of transport
initialization rather than a later manifest step. The native initiator sends
`InitCommandRequest`, retains the acknowledged connection number, opens the
event role with `InitEventRequest` and requires `InitEventAck`, reads
`GetDeviceInfo` as transaction 0 before a session exists, then sends
`OpenSession` as transaction 1. Standard probes use packet types 13/14 on the
initialized event channel. Closing either associated socket closes the pair.

`PtpTransactionTransport` is the typed-transaction seam for `usb-passthrough`
connections, where a platform daemon owns the device, framing, session, and
transaction ids (§11.29). The host supplies `execute` (one typed PTP
transaction with a per-call daemon timeout, returning the response code,
response parameters, and optional data-in), `readPartialObject` (one object
range), code-selective `nextEvent` (the host retains unrelated events for
their normal consumers, the same contract as
`PtpExecutorTransport::next_event_frame`),
`close`-equivalent `shutdown` (named to avoid the Kotlin
`AutoCloseable.close()` clash), and the host `sleep` clock. Every method fails with
`PtpTransactionError` (`NotConnected`, `DeviceGone`, `Stall`, `Timeout`,
`NotAuthorized`, `Failed`). Rust owns the same grammar, retry, tolerance,
capture, predicate, and aggregate-deadline semantics as the frame-based
executor; only the transport seam differs.

The daemon-attached GFX100 II connection declares `readDeviceInfo` and
image-transfer actions. Its image-transfer entry sends no PTP transactions,
and standard `GetObjectHandles` is the authoritative enumeration path. This
contract does not use ImageCapture catalog or download APIs and does not claim
USB live-view behavior.

| call | walks |
|---|---|
| `runModeEntry(store, connection, from, to, transport, observer, activityObserver, runtimeParams)` | a current-session `ptp` mode entry. `UserInstruction` and `ReestablishConnection` fail with `UnsupportedPlan` so the host cannot accidentally skip their outer lifecycle. |
| `runModeReestablishmentExit(store, connection, from, to, transport, observer, activityObserver, runtimeParams)` | only the old-session `exitSteps` of a `ReestablishConnection` entry. Establishment replay, network association, fresh session creation, and the cold entry remain explicit host orchestration. |
| `actionCatalog()` / `resolveActionInvocation(request)` | fetch the deterministic role-aware registry, then reject stale revisions, wrong connection/mode/role, missing required or extra parameters, and argument-kind mismatches before any effect. Optional parameters may be absent. |
| `runInitiatorAction(store, connection, action, transport, observer, activityObserver, runtimeParams)` | execute one action's explicit initiator binding on the current session. |
| `runInitiatorActionToSink(store, connection, action, transport, observer, activityObserver, sink, runtimeParams)` | the same initiator walker, delivering each completed ordinary data output to `PtpDataOutputSink` after its response has been consumed instead of accumulating payloads in the outcome. A sink failure fails the step but leaves the synchronized command session reusable. |
| `runSelectedObjectPreparation(store, connection, transport, observer, activityObserver, runtimeParams)` | the selected-object prefix projected from the canonical import action, preserving capture bindings for later chunk reads and any `importObjects` failure conditions whose operation is sent by the projected preparation steps. |
| `runStreamingAction(store, connection, action, transport, sink, runtimeParams, expectedPayloadBytes)` | one compressed, single-`sendOp` data-in action through bounded raw reads. Rust validates the 12-byte data header, streams the exact body to `PtpStreamingSink` in chunks no larger than 1 MiB, then validates the separate final response. |
| `run_mode_entry_txn(store, connection, from, to, transport, observer, activityObserver, runtimeParams)` | `runModeEntry` over `PtpTransactionTransport` (`usb-passthrough`, §11.29). The grammar and plan-shape rules are identical; only the transport seam differs. |
| `run_selected_object_preparation_txn(store, connection, transport, observer, activityObserver, runtimeParams)` | Runs the selected-object preparation projection over `PtpTransactionTransport`. It retains the frame entry point's captures, retries, deadlines, cancellation, and response policy. |
| `run_initiator_action_txn(store, connection, action, transport, observer, activityObserver, runtimeParams)` | `runInitiatorAction` over `PtpTransactionTransport`: one action's initiator binding on the daemon-owned session. |
| `run_initiator_action_txn_to_sink(store, connection, action, transport, observer, activityObserver, sink, runtimeParams)` | `runInitiatorActionToSink` over `PtpTransactionTransport`: each completed ordinary data output goes to `PtpDataOutputSink` instead of accumulating in the outcome. |

Invocation parameter values are `ActionArgument`: untagged unsigned numbers or
strings in serde/HTTP, and a closed `U64`/`String` enum across UniFFI. Catalog
parameter kinds include `String`; callers must send the declared kind rather
than stringify numeric values. The resolver performs this check before the
initiator transport or responder mutation is selected.

For PTP actions, `setProp.value` accepts an integer literal or a runtime slot.
Runtime values default to `ifMissing: error`; `ifMissing: skip` is valid only
for a declared optional parameter and makes absence a successful no-I/O step.
A present value is checked against the target property before transport I/O:
numeric property types accept numeric arguments, while `str` accepts strings
and applies any `structuredText` grammar, including its exact signed-decimal
field count.

`awaitUntil` may apply its enclosing `captures` to the final polled property.
Only `propValue` is valid, and only for a `poll` source or an event source with
`thenPoll`; capture reuses the reply that satisfied the predicate and performs
no additional read. An event source without `thenPoll` cannot declare such a
capture.

The generic responder `PropertyTransition` mutation identifies a target
property, an optional initial scalar, a terminal fixed or parameter-supplied
scalar, and `settleAfterPolls`. An explicit responder invocation seeds the
state observed by the initiator. On the simulator's command socket, a
transition with responder defaults also runs after a matching initiator
sequence of required literal property writes and a literal operation request.
The sequence is scoped to its manifest connection and mode. An explicit
result supplied before the matching sequence takes precedence once. Status
reads before that sequence observe the requested result without consuming the
override. The matching final operation restarts the poll count. Closing the
session or losing its transport discards any unused override.

For the #340 PCSS action, `0xD395` is optional on every attempt. Absence skips
its write; presence must encode exactly three signed decimal fields according
to the property's `structuredText` declaration. The action polls `0xD209` and
captures the terminal value from the satisfying poll without a follow-up read.
The simulator returns the manifest's default lock result, `3`, on the
second poll. To exercise a successful lock, invoke the responder role with
`result: 2` before sending the wire sequence.

`PtpExecutionOutcome` returns numeric and string scalar scope, captured
collections, ordered data outputs (payload plus final response parameters and
transaction id), and the number of completed steps. Numeric runtime values
cross the FFI as unsigned 64-bit values so object sizes and offsets are not
truncated. Collection loop bindings are lexical: the prior value is restored
after each element, and a failure on one element never replays completed
elements. A `retry` may not contain a `loop`; put failure-selected retry inside
the per-element body so a later failure cannot restart earlier elements.

`StepReport` is shared by the BLE and PTP executors. PTP reports add optional
operation, property, response-code, and transaction-id correlation plus the
step's declared tolerance. A composite step reports the transaction that
determined its terminal outcome. Raw transport failures are never tolerated;
only a non-OK PTP response may be swallowed by `tolerant: true`, and `retry`
selects only the response codes declared in the manifest. A step carries one
deferred-tolerance slot: when a single step both tolerates a non-OK response
and records a record-stream skip diagnostic, the later detail replaces the
earlier one, and only the surviving detail surfaces on the step's tolerated
outcome.

Scalar property reads always update predicate scope, whether or not they bind a
named capture. A property with a manifest-declared record-stream payload is
decoded into typed allowed-member records. Numeric members update
predicate scope; PTP-string members remain available in `RecordStreamResult`
but are not coerced into numeric observations. The decoder walks declared
members at their declared size. An undeclared member triggers a bounded
re-frame search over the candidate fixed widths (1, 2, 4): a walk is accepted
only when exactly the declared record count consumes the complete payload, the
walk with the fewest undeclared members wins, and a tie between distinct
minimal walks is an undeclared-member codec error, as is a search that
exhausts its state budget.
`RecordStreamResult.diagnostics` reports the skipped code and raw value at the
winning walk's width; treat skip diagnostics as best-effort, since a uniquely
clean re-frame of a misaligned stream can still guess the wrong width.
`record_stream_value` returns an optional typed value: absence is `None`, a
present zero is the member's decoded zero (`U32(0)` for fixed members, the
matching signed zero for signed members), and malformed payloads remain codec
errors. Composite
polling therefore remains manifest-driven and does not move camera-specific
parsing into the host.

Mode entries and actions may declare complete, ordered `executorSpan`
activities over their top-level steps (§11.24). When present, the PTP executor
emits them through the same `ConnectionActivityObserver` contract as
establishment walking; absent metadata produces no invented activity or
duration. Cancellation emits exactly one `Cancelled` for the active span.

For a complete host implementation of this seam, including manifest-driven
reference app/PCSS establishment, raw frame traces, streamed object reads, and outer
mode re-establishment, see [Driving a real camera over PTP/IP](REAL_CAMERA_PTPIP.md).

`PtpStreamingTransport` is intentionally separate from `PtpExecutorTransport`:
its `receiveCommandBytes(maxBytes)` must never return more than requested, which
prevents a length-prefixed whole-object frame from being assembled in host or
Rust memory. Each raw read has a 10-second idle deadline; there is no aggregate
whole-transfer deadline. Once the command write begins, cancellation, malformed
or truncated framing, a deadline, or any sink failure invokes
`invalidateCommandSession` synchronously. The host must cancel and poison that
command session because unread compressed-frame bytes cannot be resynchronized.
A fully consumed non-OK PTP response is different: the session is synchronized
and remains reusable. The sink owns temporary-file durability; run the
manifest's completion action only after an atomic local commit.

`planHandle` has the stable form `<model>:<selector>`. Plans obtained through
`establishment(model, connection, ...)` use the connection id as the selector;
`Wake`/`Ready` plans returned by `reconnectDecision` use their establishment
mechanism (`ble-wake`, `ble-reconnect`). Resolution is connection-first: when
the selector names a declared body connection, that connection must declare an
establishment; only a selector that is not a connection falls back to a direct
mechanism lookup. Consumers treat the handle as opaque and echo it unchanged to
`runEstablishment`, `runPostExitReadiness`, and `refineEstablishment`.

Two transport contracts carry the correctness load:

- **Notification buffering.** `subscribe` succeeds on the CCCD descriptor-write
  ack, and from that moment the transport must buffer every notification on
  that characteristic (per-characteristic FIFO) until consumed via
  `nextNotification`. Acceptance logic (until-predicates, seed-read routing)
  lives in the executor: a payload arriving between subscribe and the first
  `nextNotification` call must not be lost. `nextNotification` may stay pending
  indefinitely; the executor owns every deadline (including a backstop on each
  transport verb, so a silently-stalled transport cannot hang a walk). A
  `bleWrite.notificationFence` uses `writeWithNotificationFence`: atomically
  discard that subscribed characteristic's already-buffered prefix immediately
  before issuing the write. Notifications caused by the write remain buffered;
  implementing this as an executor-side drain followed by a separate write is
  invalid because a notification can race into the gap.
- **The host clock.** `sleep(ms)` resolves after `ms` milliseconds of
  wall-clock time. The executor races I/O futures against it for timeouts and
  retry backoff, so the library carries no async runtime of its own.
  Cancellation propagates both ways: when a deadline lapses (or your app
  cancels the whole walk), the dropped Rust future cancels the corresponding
  foreign task through the generated bindings, so make each transport method
  cancellation-safe.

A fatal step returns `ExecutorError::StepFailed { step, kind, detail, context }`.
`kind` is the stable `ExecutorStepFailureKind`: `DeadlineExceeded` covers
executor-owned verb backstops, step-level notification/poll budgets, and a
transport-reported timeout; `ConditionRejected` identifies a manifest-declared
terminal condition (a BLE rejection predicate, or a PTP action failure condition
described below); `Other` covers every remaining failure. `context` contains
only the key/value pairs explicitly selected by the controlling manifest step;
the complete executor scope is never exposed. Consumers may map
`DeadlineExceeded` from a readiness gate to retryable UI while keeping
`detail` for diagnostics only. Never string-match `detail` for control flow.
Tolerated failures remain step reports and do not escape as `ExecutorError`.

For an AP-launch establishment, `ConditionRejected` is a camera refusal over
the still-valid BLE link. Keep that link as the resting home: a connected camera
does not advertise, and a subsequent launch is expected to reuse it. Do not
infer the same disposition from `DeadlineExceeded`, `Other`, the step path, or
the diagnostic text. A transport/link failure is not a refusal; release the
failed BLE link before offering a scan/reconnect path.

#### BLE await rejection reasons

An await with a confirmed `failWhen` match can declare a semantic
`rejectionReason` (Manifest Schema §11.15). The result has kind
`ConditionRejected` and the manifest-authored value in
`context["rejectionReason"]`. The reason is absent on timeouts and transport
errors. The context keeps runtime captures private unless the plan explicitly
exports them.

The legacy AP-launch plan declares `reserved_image_transfer` when it
observes AP state 3. Keep the resting BLE link and explain that automatic
image transfer is active. The identifier lets the host select this guidance
without decoding the value or reading the diagnostic string.

#### PTP failure conditions

PTP actions can now end with kind `ConditionRejected`. Before this, only BLE
plans produced that kind. The access-point launch handling above applies only to
a BLE AP-launch establishment. Do not apply it to a PTP action failure: for a PTP
action, branch on `context["condition"]` instead.

Every PTP response failure that escapes an action carries `operation`,
`response`, and `transactionId` in `context`. An action may declare failure
conditions (`MANIFEST_SCHEMA.md` §11.33). When the failure that ends the action
matches one, `PtpExecutorError::StepFailed` has kind `ConditionRejected`, and
`context` adds `condition` followed by the condition's declared keys. A semantic
activity active at that point fails with the same kind and with `condition` and
the declared keys as its context. Retries, tolerance, and fallbacks behave
exactly as they would without the rule. `runSelectedObjectPreparation` and
`run_selected_object_preparation_txn` apply the subset of `importObjects`
failure conditions whose operation is sent by a `sendOp` step in the projected
preparation steps.

| `condition` | extra context | suggested handling |
|---|---|---|
| `mediaSlotUnavailable` | `slot` (decimal, 1-based) | Ask the user to check the card in that slot, for example "Check the card in slot 1", and offer a retry next to the hint. One classified failure is not proof: the same response was once seen briefly while a card was present and the camera was still settling, and the rule sees only the short retry inside one action. Only a response that persists across attempts and connections separates the two cases. Do not tell the user that no card is present. |

Branch on `kind` and `context["condition"]`, never on `detail`, the step path,
or the response code alone. Treat a
`condition` value you do not recognize as an unclassified failure. The rules are
read from the loaded manifest, so no FFI type describes them; they reach the app
only as these context strings.

### 9.5 The Step grammar (reference)

The executor implements this grammar for you. Read this section as the verb
reference, not permission to create a second app-side protocol authority. Each
verb carries
`StepOptions { tolerant, retries, retryDelayMs, confirms }`. Wrap each verb
body in one retry loop and the same code handles all of them. `confirms` is
normally absent; `registration` is legal only on the signal-bearing verbs
called out above.

| verb | what to do |
|---|---|
| `bleConnect` | connect to the peripheral your I/O primitive captured at recognize time. *No parameters* (§11.4: peripheral binding is app-side). |
| `bleDelay` | sleep for exactly `durationMs` using the transport clock. This is an authored inter-operation delay, distinct from retry backoff. |
| `bleAwaitDisconnect` | wait up to `timeoutMs` for the connected peer to disconnect. A disconnect is success; expiry is a step failure. Used by wake plans where connecting to a startup advertisement triggers camera boot. |
| `bleRequestMtu` | request ATT MTU `requestedMtu` before GATT traffic (no call where the platform has no request API; CoreBluetooth negotiates on its own). When the manifest declares `minimumMtu`, fail on any platform when the negotiated MTU is below it; with none declared, succeed at any negotiated MTU. |
| `bleDiscoverServices` | explicit service-discovery state transition. If your stack auto-discovers, complete when discovery has completed; don't re-trigger. Discovery timeout is your policy. |
| `bleRead` | read the resolved UUID, apply the `transform` chain to the wire bytes (§11.13; empty chain = no-op), decode per `encoding`, store in scope under `captureAs`. |
| `blePeripheralName` | store the connected peripheral's platform name in scope under `captureAs` (UTF-8, any NUL terminator removed). Use `CBPeripheral.name` on CoreBluetooth, which filters the GAP service from discovery, so a GATT 0x2A00 read cannot succeed there. Hosts whose stack exposes the GAP service should use a GATT 0x2A00 read, which is what the reference app sends (§11.4b). An unavailable name is a step failure, never an empty string. |
| `bleWrite` | resolve `value` → bytes (see StepValue table), write. Optional `notificationFence` names a subscribed GATT characteristic whose buffered prefix the transport atomically fences immediately before issuing this write; notifications caused by the write remain consumable. |
| `bleWriteChunk` | frame and write one manifest-declared window from a runtime blob, using the captured chunk index, frame fields, size, sentinel index, and optional checksum policy (§11.2a). |
| `bleSubscribe` | enable CCCD on the resolved UUID (`mode`: notify/indicate; CoreBluetooth maps both to `setNotifyValue(true)`); success on descriptor-write ack; no notification payload is waited for. Use for CCCD-only finalization rounds where the camera advances on the write callback itself. |
| `bleNotify` | subscribe (`mode` as above) AND wait for `until` (Any / Equals / Matches); bind whole payload via `captureAs` and/or extract fields via `capture` (window → transform chain → encoding → scope; a failing capture is skipped, not a step failure). |
| `bleAwaitUntil` | observe `source` (poll a `read` characteristic, or consume its `notify` stream) until `until` (a `Predicate` over scope) holds, up to `timeoutMs`. A notify source may set `seedRead`: subscribe + arm notifications, issue one read through the same captures and predicates, then remain notification-only. `seedRead` cannot be combined with `failWhen`, because callback transports cannot reliably distinguish a read response from a racing notification; use an explicit pre-command read plus a notification-only rejection await. Each observation applies `capture`/`captureAs`; `until` wins, otherwise a matching `failWhen` fails as `ConditionRejected`. When `failureEvidence` is present, its `steps` run inside the await budget and rejection is terminal only if its `when` predicate matches fresh evidence; otherwise observation continues. An optional `rejectionReason` requires `failWhen` and adds its value to `context["rejectionReason"]` on confirmed rejection. For a notify source, evidence steps cannot read that same characteristic, including through nested control flow; use a separate evidence characteristic so racing callbacks retain unambiguous provenance. If no rejection is confirmed, run `onEach` and observe again. `intervalMs` is the read-poll cadence (ignored for notify). Reference semantics (§11.15) in `camera_sim::ble::run_await_until`. |
| `acquire` | run inner step (`from[0]`, a `Vec<Step>` of length 1; uniffi 0.31 doesn't accept `Box<Step>` for recursive enums), bind result to `name`. |
| `acquireFirmware` | read fw via `AcquireSource`, then call `refineEstablishment(...)`. Raw USB plans accept `userPrompt`; BLE-derived `bleRead` and `bleAdvert` sources are invalid there. |
| `if` | evaluate `condition` (`Predicate{field, op, value}`) against scope; walk `thenBranch` or `elseBranch`. If `tolerant: true` and the predicate's `field` isn't in scope, evaluate `false` rather than erroring. |
| `retry` | run `steps`; when a failure's stable kind equals `whenFailure`, run `onFailure` in the same scope and evaluate `retryWhen`. Retry only when it is true and `maxAttempts` is not exhausted, sleeping `retryDelayMs` first. Unselected failures escape unchanged. A terminal selected failure retains its context and adds the named `failureContext` values. Repeated subscriptions to the same GATT characteristic and mode are reused within the walk. |
| `nikonLssAuthenticate` | resolve `clientDeviceId` and fresh runtime `nonce` to exactly 8 bytes each; enable indications on `gatt`; perform the exact four 17-byte LSS stages. Retain the resulting opaque cipher session only inside the walk. Bind nothing to scope or FFI. Optional `timeoutMs` is the per-stage budget (default 10 seconds). |
| `nikonLssReadConnectionConfiguration` | require the executor-private LSS session, read `gatt` once, decrypt/decode its fixed flags/Wi-Fi/security/optional-SPP layout, and bind only the declared `*CaptureAs` fields. Malformed lengths and calls before authentication fail the step. |

### 9.6 StepValue resolution

| variant | bytes by |
|---|---|
| `Literal{bytes}` | verbatim |
| `Template{value, transform}` | substitute `{name}` against scope ∪ runtimeParams, then apply the transform chain |
| `Runtime{slot, encoding?, transform}` | look up `slot` in runtimeParams, decode per encoding, apply the transform chain |
| `Captured{name, transform}` | look up `name` in scope, apply the transform chain |

`transform`: a `Vec<Transform>` chain from the closed vocabulary (plan §11.13:
`bitOr`, `bitAnd`, `slice`, `dropPrefix`, `reverseBytes`, `appendNul`, `padRight`, `uuidFromBytes`,
`bits`), applied in order; empty = no transform. Reference semantics live in
`camera_config::index::eval::apply_transforms`; implement your dispatcher to
match its unit tests; a failing chain counts as step failure under §11.6.
`appendNul` appends exactly one zero byte and is used for peer-required C-string
writes; it does not inspect or normalize an existing trailing byte.
`padRight { length, byte }` extends input to exactly `length` bytes by appending
`byte`; input already at the target is unchanged and longer input fails. The
finite protocol-field ceiling is 65,535 bytes; larger authored or
programmatically constructed targets fail without allocating.
Models e.g. the RED `F557D96B` echo (read 4 bytes → `value | 0x20000000` →
write); not iOS-specific (reference app Android does the same OR). The transform lives
in the schema, not in your dispatcher logic; you just honour it.

`runtimeParams` is a separate map you populate at walk start (terminal name, host
IP, anything app-supplied), distinct from `scope` (recognize-seed + step captures).

Saved-camera routes are fail-fast too. The loader rejects a reconnect route
without a family policy, a zero scan timeout, an unknown establishment
mechanism, an empty identity list, or an identity key the signature neither
captures nor places in literal scope.

For Fuji, startup-service routes select `ble-wake` (`bleConnect` followed by
`bleAwaitDisconnect`) and awake-service routes select `ble-reconnect`. Both
phases use the manifest's 60-second scan window. A bonded legacy body's awake
advert carries the file-transfer service UUID and a serial-bearing local name,
but no Fuji manufacturer data; its reconnect identity is the captured
`shortSerial`, while the cached `pairingKeyBytes` still seed the reconnect plan.
The manufacturer-data form remains pairing-mode discovery. Clients do not add a
post-registration power-property gate. See issue #264 for the wire evidence.

For the provisional Nikon family, `ble-pair` and
`ble-establish-wifi-ap` are separate walks. Each walk receives the persisted
eight-byte client id plus a fresh eight-byte nonce and creates its own opaque
LSS session. Pairing enables CCCDs in manifest order, authenticates, writes the
32-byte `Android_<ClientName>` field, and reads the server/model/serial/firmware
and four feature observations. The optional `currentTime` runtime value is left
unbound for a D850 reporting server name `D850`, matching the app's exception.
The on-demand Wi-Fi plan re-authenticates, decrypts connection configuration,
and writes establishment byte `0x02`; `0x01` belongs to the out-of-scope
Bluetooth RFCOMM path. The body profile is APK-static/provisional until a live
D850 validates exposure, persistence, reconnect, and returned DeviceInfo.

### 9.7 Zero camera knowledge in app source

If you find yourself hardcoding a UUID, byte literal, or Fuji-specific behaviour
in app source, something's wrong on the ptpsim side: flag it. The whole point of
the pull model is that the app source is identical with one manifest or fifty.

### 9.8 Out of scope (queued for P2+)

USB verbs and their I/O primitives are defined in schema §11.29. Still queued:
mDNS / UDP / WiFi-join verbs and their I/O primitives.
`promptableModels()`. The `dev-direct` assertive PTP/IP flow. Full PTP session
layer / live-view socket. BLE plans can expose credentials and request camera
AP establishment, but OS network association, DHCP, and AP management remain
host-owned. Adding another I/O primitive is one schema verb + one dispatcher
case; no other layer changes.

### 9.9 Dynamic connection lifecycle contract

`ptpsim-connection-lifecycle/v1` records five independent runtime layers:
network persona, command listener, proxy transport, PTP session, and feature
mode. Each layer carries `unknown`, `unconfirmed`, or `confirmed` evidence over
a closed state vocabulary. The contract contains no firewall state and is not
a manifest-authored state machine. One snapshot tracks one logical connection;
callers key snapshots by their own connection identity.

A confirmed PTP `CloseSession` closes the PTP session and makes the feature
inactive. It does not change the proxy transport, listener, or network persona.
A lost or locally closed transport preserves the listener and network persona.
It changes a previously open session and active feature to unconfirmed because
the host action does not prove camera-side cleanup. Only a separate confirmed
network-persona exit proves that the camera left the persona.

The simulator engine exposes the current snapshot and a bounded deterministic
transition-trace tail. Sequence numbers reveal when older events were dropped.
The FFI exposes pure initial-snapshot and transition functions over
caller-owned values. Those functions do not read simulator mutable state, so a
production consumer must supply transitions from its own observations. The
checked-in JSON Schema is
`packages/camera-config-data/ptpsim-connection-lifecycle-v1.schema.json`. Run
`camera-config-generate schema --contract connection-lifecycle --check <path>`
to verify that it still matches the Rust types.

`camera-sim-service` exposes `GET /connection-lifecycles` as the additive
`ptpsim-service-connection-lifecycles/v1` control surface. It keys each
snapshot and trace by the canonical observation `sessionSequence` and matching
`connectionInstance`. A command handler records its terminal reason as an
acknowledged `CloseSession`, local clean close, peer EOF, or transport error.
Acknowledged `CloseSession` followed by EOF is a local clean transport close,
not a transport loss. Each key keeps the core 512-event trace tail. The service
retains every active key and the 64 most recent completed keys.

The service engine shares one PTP session across command connections. An
operation from an overlapping connection keeps the existing wire behavior.
Its session and feature transitions update the current session owner's
tracker and the sender's tracker. Other lifecycle layers remain specific to
each connection. A successful session open assigns the sender as owner; a
session close clears ownership. Teardown of a previous connection cannot clear
a replacement session. When the owning connection's transport ends, the service
clears the shared session and records `sharedSessionOwnerEnded` on each other
active tracker holding confirmed open-session or active-feature evidence. That
transition downgrades the stale session and feature evidence to unconfirmed
and leaves the listener, network-persona, and proxy-transport layers untouched.
It does not claim a camera-side session close; no `CloseSession` crossed the
wire. These rules describe simulator state, not camera-side
connection ownership or operation gating.

Cancellation or handler unwinding records a local clean transport close.
The service drains cancelled command tasks before returning from shutdown, so
retained lifecycle handles contain only completed command records at that
point. Local transport closure leaves camera-side session cleanup unconfirmed.

## 10. camera-sim-tui external plugin protocol v1

`camera-sim-tui` supports external operator plugins as spawned commands or attached
loopback HTTP services. Plugins are never Rust traits, dylibs, or feature-gated
consumer code; they are separate processes the TUI discovers, validates, and
proxies.

### 10.1 Discovery and versioning

A plugin declares a JSON manifest matching
`tools/camera-sim-tui/schemas/plugin-manifest-v1.schema.json` with required
`protocolVersion`, `id`, `version`, `displayName`, `panels`, and `actions`, and
exactly one of `endpoint` (attached) or `spawn` (spawned). `spawn` carries
`program`, optional `args`/`env`, and the expected `endpoint`.

* Discovery is fail-closed. Malformed JSON, missing required fields, or unknown
  major `protocolVersion` rejects the plugin. Only major `1` is accepted; minor
  and patch are compatible.
* Endpoints must be loopback (`http://127.0.0.1:<port>` or `http://[::1]:<port>`).
* Panel and action counts and payload sizes are bounded (manifest and all HTTP
  bodies under 64 KiB, panels under 16, actions under 32, rows under 32, spans
  under 16, text under 2048). Exceeding a bound rejects the plugin or the
  request with `413 Payload Too Large`.

Lifecycle:

* `--plugin-manifest <path>` loads a manifest file. If it contains `spawn`, the
  TUI spawns `program` and polls `GET <endpoint>/manifest` until it returns a
  valid manifest (timeout 3 s, poll 100 ms) or kills the child and reports the
  error.
* `--plugin-url <url>` attaches to an already-running service by fetching
  `GET <url>/manifest`.
* On shutdown the TUI terminates spawned children via `SIGTERM`/`kill` and waits.

Versioning: bump `protocolVersion` major for wire-incompatible changes; minor
for compatible additions. The TUI rejects any manifest whose major is not `1`.

### 10.2 Panel and action contract

Panels are purely data. Each panel has `id`, `title`, `priority`, and `rows` of
generic `rows: string[][]` as `span[]` with `text` and `style` (`plain`, `muted`,
`info`, `success`, `warning`, `error`). The TUI sorts panels by `priority`
descending and renders the top few; plugins never inject widgets or control
layout beyond priority.

Actions are generic POST proxies. Each action declares `id`, `label`, `path`,
and optional `hotkey`/`description`. The plugin serves `GET /manifest`,
`GET /panels`, and `POST <path>` for each action. The TUI exposes plugin actions
under `POST /plugins/{pluginId}/actions/{actionId}` and never through
`POST /actions/{id}`, which remains the manifest-backed camera catalog
(`GET /actions`).

Headless parity: `GET /healthz`, `GET /state`, `GET /plugins`, and
`GET /plugins/{id}` return the same JSON in headless and curses modes.
`GET /state` includes `panels` sorted by priority.

Hotkeys: core hotkeys win deterministic collisions; a plugin hotkey that
collides with a core binding is ignored and not proxied.

Connection errors and timeouts are observable: unreachable endpoints surface as
`502 Bad Gateway` with the underlying error, timeouts after 5 s read timeout,
and log lines prefixed with `plugin <id>`. Spawn failures are reported at
startup and do not crash the TUI.

Manufacturer-neutral: the plugin surface carries no camera or brand constants;
plugins are generic operator extensions.

### 10.3 Schemas

* `tools/camera-sim-tui/schemas/plugin-manifest-v1.schema.json`: plugin
  identity, panels, actions, and endpoint/spawn.
* `tools/camera-sim-tui/schemas/plugin-panel-v1.schema.json`: `GET /panels`
  response shape.

See also `tools/camera-sim-tui/fake-plugin/` for a minimal in-repo fake plugin
proving discovery, pushed panel content, one proxied operator action, and clean
shutdown for both spawned and attached modes.
