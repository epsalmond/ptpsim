---
description: The manifest schema contract (template grammar, step/observation vocabulary, predicates, control flow, and wire conventions). When code or any other doc disagrees, this document wins.
status: reference
read-when: Authoring or reviewing camera-config manifests, schema changes, FFI variants, or anything that parses/emits manifest data.
---

# Manifest schema: precise contracts and conventions (§11)

Extracted verbatim from the iOS rewrite P0/P1 plan, whose §11 served as the
schema authority ("contract tiebreaker") while the plan shipped; section
numbering (11.x) is preserved so existing references remain stable. §11.11
(uniffi packaging + iOS bundling) is release engineering, not schema, and
lives in [`APPLE_FFI_RELEASES.md`](APPLE_FFI_RELEASES.md).

This section nails down the conventions earlier sections lean on but don't
formalize. **A clean-context implementer reads this once; everything is a
contract.** Where an earlier section conflicts with §11, §11 wins.

### 11.1 Template grammar

Three reference forms appear inside step values. They are syntactically
distinct so the parser can route them at deserialization time.

| Form | Where it appears | Resolved at | Resolution source |
|---|---|---|---|
| `"{family.path.dotted}"` (bare braces, dotted path) | any string field in YAML | **FFI load** | the model's resolved family-merged tree (e.g. `{ble.advert.manufacturerCompanyId}` → `1240`; nested-map paths like `{ble.advert.serviceUuids.fileTransfer}` dot-walk). Unresolved → load-time error. |
| `{ captured: <name> }` (structured StepValue) | `bleWrite.value`, `udpSend.payload`, similar value-typed fields | **dispatcher walk** | `scope[<name>]` (populated by recognize-seed, `bleRead.capture_as`, `acquire`, `tcpExpect ?<name>`). Unresolved → tolerant-aware error (see §11.6). |
| `{ runtime: <slot>, encoding: <name> }` (structured StepValue) | same places as `captured` | **dispatcher walk** | `runtime_params[<slot>]` (a separate map the app populates at walk start: terminal name, host IP, etc.). Unresolved → tolerant-aware error. |
| `{ template: <string> }` (inline byte/string template with bare `{name}` interpolations) | `udpSend.payload`, anywhere a Vec<u8> is expected from a string | **dispatcher walk** | each `{name}` in the string resolves against scope ∪ runtime_params (scope wins on collision). Unresolved → tolerant-aware error. |

**Phases:**
- *FFI load*: family inheritance is merged into per-model resolved views. Every static path ref (`{ble.advert.manufacturerCompanyId}`) becomes a literal at this point. The plan returned by `establishment()` has only structured `Captured` / `Runtime` / `Template` / `Literal` step values, never raw path refs.
- *`establishment()` call*: the FFI takes `initial_scope` from `Recognition::Candidate` and stamps a `plan_handle`. No template resolution happens here; the plan is returned with structured StepValues intact.
- *Walk*: per-step, the dispatcher resolves each `Captured` / `Runtime` / `Template` against its growing scope + the runtime_params map. Resolved values become bytes via §11.2's encoding rules. `Literal` values are bytes-already.

**Bare `{name}` is not a top-level StepValue form.** It appears ONLY inside a `Template` string. So `bleWrite: { value: "{ssid}" }` is a YAML-author error; use `bleWrite: { value: { captured: ssid } }` or wrap explicitly in `{ template: "{ssid}" }`.

### 11.2 Encoding allowlist

Every place an `encoding:` field appears, it's drawn from this fixed enum.
Anything else is a schema-validation error at FFI load.

| Encoding | Wire bytes ↔ scope string |
|---|---|
| `utf8` | bytes ↔ UTF-8 text. Round-trip fails on invalid UTF-8 (tolerant-aware). |
| `ascii` | bytes ↔ ASCII text. Round-trip fails on non-ASCII bytes (tolerant-aware). |
| `bytes-raw` | bytes ↔ lowercase hex string (no separators). No byte-order semantic. |
| `bytes-le` | bytes ↔ lowercase hex of the bytes in wire (little-endian) order. Semantic hint only; representation matches `bytes-raw`. |
| `bytes-be` | bytes ↔ lowercase hex of the bytes in wire (big-endian) order. Semantic hint only. |
| `u8` | 1 byte ↔ decimal integer string. |
| `u16-le` / `u16-be` | 2 bytes ↔ decimal integer string. |
| `u32-le` / `u32-be` | 4 bytes ↔ decimal integer string. |

The scope (`Vec<KeyValue { key: String, value: String }>`) **always carries strings**. Encoding is the dispatcher's contract for turning bytes-from-wire into scope strings (on capture) and scope strings into bytes-to-wire (on consumption). Integer encodings render as decimal strings ("12345"); byte encodings as hex strings ("44732a80"); text encodings as the literal string.

### 11.2a Chunk framing

`bleWriteChunk` selects one window from the runtime `source` blob using the
captured `index`, `size`, and `sentinelIndex`. The final window contains the
remaining source bytes, including a full window for an exact multiple of
`size`. `frame` declares ordered `index` and `length` fields with integer
encodings. Without `checksum`, length counts only source bytes and the header
is followed by those bytes. Existing empty sources emit an empty sentinel.

The optional `checksum: sourceSum16Le` selects a closed framing policy. It
requires `2 <= size <= 4294967293`, `sentinelIndex: 65535`, and exactly this
header (the u32 length must also fit the two checksum bytes):

```yaml
frame:
  - { field: index, encoding: u16-le }
  - { field: length, encoding: u32-le }
checksum: sourceSum16Le
```

Let C be the sum of every unsigned byte of the complete source modulo 65536.
For a compressed source, C covers compressed bytes. No decompression occurs.
Each checksum is a little-endian u16. Framing bytes never contribute to C.

| Window | Declared length | Body | Write suffix |
|---|---|---|---|
| Ordinary | N | N source bytes | `00 00` |
| Final, index 65535 | N + 2 | N final source bytes, C | C |

For invented source `80 ff`, C = 383 and the complete write is
`ff ff 04 00 00 00 80 ff 7f 01 7f 01`. Empty sources under this policy are
unsupported. Encoders permit at most 4096 windows.

The shared `protocol_primitives::chunk_frame` decoder consumes the fixed
header and declared body. `Backup` ignores all bytes beyond that body, even
nonzero bytes. `Restore` requires exactly the write suffix above. It enforces
ordinary sequence numbers starting at zero, full ordinary windows, one final
window, bounded source bytes and windows, and the final source checksum.
An optional independently known source size detects a premature final window;
without that size, a valid shorter object cannot be distinguished. Do not
assume metadata describing an uncompressed object gives the compressed size.

The fixture at `crates/protocol-primitives/tests/fixtures/chunk-frames.json`
contains 21 vectors made entirely from invented bytes. Its SHA-256 is
`47759dc20511ef504f76db2e3c52949cdda50bed8f655dfa2c9463345645e1a1`.
Negative vectors specify defensive decoder policy, not observed camera
rejection. This foundation defines no backup action, characteristic
subscription mode, ordered request flow, terminal opcode, or result payload.
Those remain evidence-gated in #200. No shipped manifest enables this policy.

### 11.3 GATT-name resolution

Steps in the YAML reference GATT characteristics by symbolic name (`gatt: pairingKey`). **The FFI resolves these to UUID strings at index-build time.** The Step variant returned over the uniffi boundary carries the resolved UUID, NOT the symbolic name. The dispatcher passes the UUID straight to CoreBluetooth.

If a step references a `gatt:` name not declared in the resolved family `gatt:` map, that's a load-time error.

### 11.3a BLE connection notification responses

A BLE establishment can declare `notificationResponses` for the lifetime of
its subscribed link. Each rule names `notifyGatt`, an exact `matchPayload`
hex byte string, `writeGatt`, and a `writeEncoding`. GATT names resolve as in
§11.3. Each source must have a top-level `bleSubscribe` in `notify` mode in
that same plan, and must occur at most once in `notificationResponses`.

```yaml
notificationResponses:
  - { notifyGatt: dateSyncState, matchPayload: "0100", writeGatt: localDateTime, writeEncoding: localDateTime }
```

`localDateTime` encodes a local civil date as a little-endian 16-bit year plus
five bytes for 1-based month, day, 24-hour hour, minute, and second. The host
supplies the time at each request. The rule fires on the whole payload and
characteristic match, including repeated notifications later on the same link.
The rule operates independently of establishment completion and confirmation.

### 11.4 BLE peripheral binding (`bleConnect` contract)

The FFI never sees a `CBPeripheral`. The app holds it.

**Sequence the app implements:**
1. BLE scan delivers an advert → app calls `recognize()` → gets `Candidate`.
2. App captures the matched `CBPeripheral` into its dispatcher-side BLE primitive (`bleIO.boundPeripheral = peripheral`). This is an app-side assignment; no FFI call.
3. App calls `store.establishment(model, "ble", initial_scope: candidate.runtime_scope)` → gets `Plan`.
4. App calls `dispatcher.walk(plan)`. The `BleConnect` step in the plan carries no parameters; the dispatcher's BLE primitive calls `connect()` on its bound peripheral.

`BleConnect` therefore has **no fields** in the Step enum (just `StepOptions`). Earlier draft showed `service_uuid: StepValue`; drop that.

### 11.4a `bleDelay` / `bleRequestMtu` / `bleDiscoverServices`

Sony pairing and Wi-Fi flows request MTU 158 before GATT traffic; Sony,
Canon, and Nikon all make service discovery an explicit state transition.
Three setup verbs make those expressible:

- `bleDelay: { durationMs: <u32> }`: wait for one nonzero, manifest-authored
  interval using the transport clock. The legacy app pairing flow uses it
  between connect and the MTU request; it is not folded into `bleConnect` or
  retry policy.
- `bleRequestMtu: { requestedMtu: <u16>, minimumMtu: <u16>? }`:
  `requestedMtu` is the request target the reference app asks the stack for
  (the Android `requestMtu` argument); a platform without a request API
  (CoreBluetooth negotiates automatically) makes no call. `minimumMtu` is a
  separately evidenced floor below which the flow actually fails; declare it
  only with wire-capture or hardware evidence, never from one data point on
  one camera/phone/OS combination. After any request, the step compares the
  negotiated MTU against a declared `minimumMtu` on every platform and fails
  (tolerant-aware per §11.6) below it; with no floor declared it succeeds at
  any negotiated MTU. `minimumMtu` greater than `requestedMtu` is a
  load-time error.
- `bleDiscoverServices: {}`: on auto-discovering stacks this is a
  completion checkpoint, not a re-trigger. Discovery timeout is dispatcher
  policy.

`bleConnect` stays connection-only (§11.4); setup is separate finite steps,
never options folded into `bleConnect`.

Saved-camera recovery uses a separate manifest-driven decision surface. The
host scans for fresh advertisements, passes each observation plus the saved
pairing scope to `reconnectDecision`, and walks either the returned wake plan or
ready reconnect plan. Wake completion is the camera's expected peer disconnect,
expressed by `bleAwaitDisconnect`; the host then scans again until an awake
signature matches. `reconnectPolicy.scanTimeoutMs` bounds each scan phase.
Reconnect-only signatures are excluded from normal discovery with
`discoverable: false`, and declared identity fields must match persisted scope.
For the legacy GFX100 II, the startup-information service selects the wake
route. The awake route requires the file-transfer service, a model-shaped local
name, and no Fuji manufacturer data; it captures the local-name short serial as
the saved-camera identity. The manufacturer-data form is pairing-mode discovery,
not awake readiness. See issue #264 for the wire observation behind this split.

### 11.4b `blePeripheralName`: platform peripheral-name capture

CoreBluetooth filters the GAP (0x1800) and GATT (0x1801) services from
discovery. A GATT read of the Device Name characteristic (0x2A00) therefore
cannot succeed on iOS, regardless of camera behavior; the same value is only
available as `CBPeripheral.name`. A step that needs the peripheral's name
must not be authored as a 0x2A00 `bleRead`.

- `blePeripheralName: { captureAs: <slot> }` captures the connected
  peripheral's platform name into scope as a UTF-8 string with any NUL
  terminator removed. Hosts without GAP access use the platform
  peripheral-name property. Hosts with GAP access should satisfy the step
  with the 0x2A00 GATT read, because that read is what the reference app
  sends. Whether the camera reacts to the read is unknown. The step implies
  no GATT traffic on checkpoint platforms and takes the usual `StepOptions`.
  An unavailable name (`CBPeripheral.name` is optional) is a transport error,
  never an empty string: the step fails, tolerant-aware as usual.

### 11.5 `refine_establishment` semantics

The FFI validates the plan handle and returns either "no change" or ONLY the
replacement unwalked tail; the dispatcher splices only for `ReplaceTail`.

```rust
pub enum EstablishmentRefinement {
    NoChange,
    ReplaceTail { steps: Vec<Step> },
}

pub fn refine_establishment(
    plan_handle: String,
    firmware: String,
    scope: Vec<KeyValue>,
    next_step_index: u32,    // index of the FIRST step that has not yet executed
) -> Result<EstablishmentRefinement, EstablishmentError>;
```

Dispatcher loop:
```
case .acquireFirmware(let from, _):
    let fw = try await runAcquire(from)
    scope["firmware"] = .string(fw)
    switch try store.refineEstablishment(planHandle, fw, scopeAsKVs(), UInt32(i + 1)) {
    case .noChange:
        break
    case .replaceTail(let steps):
        plan.steps.replaceSubrange((i + 1)..., with: steps)
    }
    // continue: i += 1 falls through to next iteration
```

The refined tail includes any `if:` evaluations that depend on `firmware` already pre-evaluated against the new value (the FFI evaluates conditions whose predicate fields are all present in `scope`; conditions referencing later acquires stay as `If` steps for the dispatcher).

If `refine_establishment` returns `NoChange`, the dispatcher leaves the existing tail in place. Invalid plan handles, unknown plans, or impossible `next_step_index` values are errors, not no-ops.

### 11.6 Tolerant + confirmation + error model

Every Step variant carries
`StepOptions { tolerant, retries, retry_delay_ms, confirms }`. `confirms` is
absent by default; its only value in this schema version is `registration`:

```yaml
- bleRead:
    gatt: transferState
    encoding: bytes
    captureAs: transferState
    tolerant: true
    confirms: registration
```

The marker is legal only on signal-bearing `bleRead`, `bleNotify`, and
`bleAwaitUntil` steps. It may appear inside an `if.then` or `if.else` branch,
because step paths and branch selection remain visible to the executor. It is
not legal in `postExitReadiness`, BLE actions, acquire delegates, retry bodies,
`bleAwaitUntil.onEach`, or failure-evidence steps: those contexts may execute
zero or multiple times and do not define the one-shot establishment verdict.
Exactly one step in an establishment plan's structural `steps` tree may carry
the marker; duplicates are a load-time error.

A completed establishment walk returns this summary in addition to its final
scope and `steps_run`:

```rust
pub struct EstablishmentWalkSummary {
    pub confirm_outcome: EstablishmentConfirmOutcome,
    pub tolerated_step_count: u32,
    pub tolerated_step_paths: Vec<String>,
}

pub enum EstablishmentConfirmOutcome {
    Satisfied,
    Unsatisfied,
    NotDeclared,
}
```

`tolerated_step_paths` uses the same exact nested paths as step reporting, in
execution order, and `tolerated_step_count` is its length. Every terminal
`Tolerated` step report contributes one entry, including nested steps.
`confirm_outcome` is `Satisfied` only when the marked step itself succeeds;
it is `Unsatisfied` when that step fails, whether tolerated or fatal, or when
it is skipped because its `if` branch is not taken. It is `NotDeclared` only
when the plan's structural `steps` tree contains no marker. A tolerated failure
of the marked step still lets the walk continue and complete; tolerance never
converts the confirmation verdict to `Satisfied`. Fatal walks continue to
return the existing executor error rather than a completed-walk summary, while
the marked step's terminal report remains `Failed`.

**Dispatcher's per-step retry loop:**
```
for attempt in 0...retries {
    do { try perform(step); break }
    catch {
        if attempt == retries {
            if step.opts.tolerant {
                log("tolerant step failed, continuing: \(error)")
                break
            }
            throw error
        }
        await sleep(retry_delay_ms.ms)
    }
}
```

**Errors that count as "step failed":**
- Wire-level failure (BLE GATT error, write timeout, read returned error code).
- Capture decode failure (e.g. `encoding: ascii` on a non-ASCII byte).
- Transform-chain failure (out-of-range `slice`, integer op on > 8 bytes; §11.13).
- Template ref unresolved (`{captured: name}` where name isn't in scope).
- `bleRead.capture_as` of a GATT char absent from the camera's exposed catalog.

Fatal executor failures expose a stable failure kind. `DeadlineExceeded` covers
executor-owned verb backstops, step-level budgets, and transport-reported
timeouts; `ConditionRejected` covers a manifest-declared terminal condition;
`Other` covers every remaining failure. The failure also carries a curated
`context` list. Only keys explicitly named by a control-flow step may enter
that list; the executor never exports its complete runtime scope.

The `retry` control-flow step provides predicate-gated recovery when ordinary
per-step retries are too broad:

```yaml
- retry:
    steps: [ <step>, ... ]
    whenFailure: conditionRejected
    onFailure: [ <diagnostic step>, ... ]
    retryWhen: { stateErrorDetails: { eq: 2 } }
    maxAttempts: 2
    retryDelayMs: 200
    failureContext: [apState, stateErrorDetails]
```

`steps` and `onFailure` share the surrounding runtime scope. An unsuccessful
body is handled only when its stable kind equals `whenFailure`; unrelated
failures escape unchanged. On a selected failure, `onFailure` runs before
`retryWhen` is evaluated, so it may capture the diagnostic value used by the
predicate. A missing predicate field is an error. A false predicate or an
exhausted `maxAttempts` rethrows the selected body failure, preserving its
context and adding the named `failureContext` values. A true predicate with
attempts remaining sleeps for `retryDelayMs`, then reruns `steps`. `maxAttempts` includes the
first attempt and must be at least one. The outer step report's `attempts`
counts retries consumed (zero on the first attempt); nested steps retain their
own reports. `onFailure` is
also run for the final selected failure, while an `onFailure` failure escapes
as its own error.

The retry step does not reset transport state. Within one executor walk,
subscribing again to the same GATT characteristic and mode is idempotent: an
already-successful subscription is reused rather than rewriting its CCCD.

**`If` step's `tolerant: bool`:**
- `false` (default): predicate references an unbound scope key → hard dispatcher error.
- `true`: predicate references an unbound scope key → predicate evaluates as `false` → else branch (or skip if no else).

This is the second-class case of tolerance, useful for "if the body exposed this characteristic, do the extra dance; otherwise skip."

### 11.7 Signature match precedence

When multiple signatures match a single observation, **file declaration order wins** (top-of-file first). Authors order signatures by precedence.

When multiple MODELS match the same signature (e.g. a Fuji advert with no model-distinguishing bytes), the result is `Recognition::Disambiguate { candidates: ... }` in model declaration order. The runtime_scope at the Disambiguate level carries facts true for all candidates (e.g. `style: "legacy"`).

The FFI does NOT auto-pick a model from a Disambiguate. The app prompts the user or applies its own heuristic, then passes the chosen model id to `establishment(...)` with the Disambiguate's runtime_scope.

### 11.8 `bleNotify` acceptance condition

One field: `until`, a tagged union of acceptance conditions. No `expect` field (drop it from earlier sections).

```rust
pub enum BleNotifyUntil {
    Any,                              // first notification, any payload
    Equals { value: Vec<u8> },        // payload byte-equals (encoding-decoded if YAML used encoding+string)
    Matches { pattern: String },      // regex match on UTF-8 decoding of payload
}

pub enum Step {
    BleNotify {
        gatt: String,
        until: BleNotifyUntil,
        capture_as: Option<String>,   // bind WHOLE matching payload to scope if set
        capture: Vec<NotifyCapture>,  // field captures: window → transform chain → encoding → scope
        mode: CccdMode,               // notify (default) | indicate: which CCCD value to write
        timeout_ms: u32,
        opts: StepOptions,
    },
    ...
}
```

YAML form:
```yaml
- bleNotify:
    gatt: apState
    until: { equals: 0x8001, encoding: u16-le }
    captureAs: apStatus              # optional: whole payload, for debugging/unknown records
    capture:                         # optional: transformed field captures (§11.13 pipeline)
      - { at: 2, length: 1, encoding: u8, name: wifiStatus }
    mode: notify                     # default; `indicate` for indication CCCDs (Canon/Nikon)
    timeoutMs: 5000
    options: { tolerant: false, retries: 0 }
```

If `until.equals` value is supplied as a string with an `encoding:` field, the FFI decodes to bytes at load time. The Step over the wire carries the decoded `Vec<u8>`.

A failing field capture (window out of range, chain failure, decode mismatch)
is **skipped**, it does not fail the step; `until` alone gates step success.

For CCCD-only flows where the camera advances on the descriptor-write
callback itself (no notification payload is emitted), use `bleSubscribe`
instead, with the same `gatt` + `timeoutMs` + `mode`, no `until` / `captureAs` /
`capture`. The Fuji `mFirstRegisterNotify` / `mSecondRegisterNotify` rounds in
`fuji/index.yaml` are the canonical example.

`mode` selects the CCCD value written by either verb: Android-style
dispatchers write `ENABLE_NOTIFICATION_VALUE` vs `ENABLE_INDICATION_VALUE`;
CoreBluetooth maps both to `setNotifyValue(true)` (the OS picks per the
characteristic's properties), so iOS dispatchers may ignore it.

### 11.9 Inheritance + override rules

When a model's resolved view merges with a family it inherits from, per-field type:

| Field type | Merge rule |
|---|---|
| Scalar (string, int, bool) | Model wins if present; else inherits. |
| Map (e.g. `gatt:`) | Per-key: model's keys add to / override the family's. Family-only keys survive. |
| Array (`establishment.steps`, `signatures.*.capture`, etc.) | Model REPLACES the entire array if present. No partial-array merge in this version. |

For the MVP, no model overrides any establishment array; gatt entries merge per-key (rare); signatures are entirely model-level. Schema-validation passes catch broken inheritance refs at load.

### 11.10 Loader contract (`from_manufacturer_index`)

```rust
pub fn from_manufacturer_index(
    index_yaml: String,
    model_bodies: Vec<KeyValue>,   // (model_id, yaml)
) -> Result<Arc<Self>, ConfigError>;
```

Behavior:
- For every `models[*].id` in the index, `model_bodies` MUST contain an entry with matching key. Missing → `ConfigError::MissingModelBody { id }`.
- Extra entries in `model_bodies` (id not referenced in index) → warned via `tracing::warn!`, ignored.
- YAML parse failure on `index_yaml` → `ConfigError::IndexParse(err)`. Failure on any model body → `ConfigError::BodyParse { id, err }`.
- Inheritance reference to a non-existent family → `ConfigError::UnknownFamily { model_id, family_id }`.
- Signature schema validation (encoding allowlist, gatt-name refs, predicate field names) → `ConfigError::Validation { path, message }`.

The loader is fail-fast: any error aborts the entire load. There is no partial-success path.

### 11.11 uniffi packaging + iOS bundling

Moved to [`APPLE_FFI_RELEASES.md`](APPLE_FFI_RELEASES.md): packaging is
release engineering, not manifest schema.

### 11.12 What's still out of scope after §11

Things explicitly NOT defined here, to be picked up in P2 or as separate decisions:

- mDNS observation shape.
- USB connections and establishment plans: now defined (§11.29).
- WiFi-join primitive's success/failure semantics (platform-dependent).
- Live re-loading of the manifest set after FFI init (not needed for MVP).
- Authentication / signing of the manifest bundle (not needed for MVP).
- Telemetry / trace export for failed walks (the dispatcher logs; how those logs egress is the app's call).

### 11.13 Transform vocabulary (multivendor pass, 2026-06)

The old two-entry `ValueTransform` (`bitOr`/`bitAnd`) is absorbed into a closed,
chainable `Transform` vocabulary. Every `transform:` site accepts a single
single-entry mapping (a 1-element chain) or a list applied in order:

```yaml
transform: { bitOr: 0x20000000 }          # 1-element chain (unchanged authoring)
transform:
  - slice: { at: 3, length: 1 }
  - bits: { mask: 0x0C, shift: 2 }
```

**Allowlist (closed, no arbitrary expressions):**

| primitive | operand | semantics |
|---|---|---|
| `bitOr` / `bitAnd` | u64 | input ≤ 8 bytes read LE, op applied, re-emitted at input width LE |
| `slice` | `{ at, length? }` | window `[at, at+length)`; `length` omitted = to end; out-of-range **fails** (never clamps) |
| `dropPrefix` | usize | sugar for `slice: { at: n }` |
| `reverseBytes` | `{}` | reverse byte order |
| `appendNul` | `{}` | append exactly one zero byte |
| `padRight` | `{ length, byte }` | append `byte` until input is exactly `length`; fail when input is longer or `length > 65535` |
| `uuidFromBytes` | `{}` | exactly 16 bytes → the 36 ASCII bytes of the canonical uppercase 8-4-4-4-12 UUID string (bind with `encoding: ascii`) |
| `bits` | `{ mask, shift? }` | input ≤ 8 bytes read LE: `(value & mask) >> shift`, re-emitted at input width LE |

Transforms are **bytes → bytes** and total: a chain either produces bytes or
fails the step/capture (§11.6). Integer *decode* deliberately lives in the
`encoding` allowlist (§11.2) applied after the chain, not in the transform
vocabulary. This deviates from the risk-pass doc's literal list ("endian
integer decode as transform") to keep the vocabulary closed under
composition.

**Pipelines:**
- capture (read/notify): `wire bytes → transform chain → encoding decode → scope string`
- write value: `resolve (captured/runtime/template) → encoding decode → transform chain → wire bytes`

Statically-invalid operands (`slice.length: 0`, `bits.mask: 0`,
`bits.shift ≥ 64`, `padRight.length: 0`, `padRight.length > 65535`, operands on `reverseBytes`/`appendNul`/`uuidFromBytes`) are load
errors. Reference evaluation: `camera_config::index::eval::apply_transforms`
(its unit tests are the executable spec a dispatcher must match).

`StepValue::Literal` takes no transform: anything a chain could do to a
load-time literal belongs in the authored bytes.

### 11.14 BLE advert predicate model (multivendor pass, 2026-06)

Added by the multivendor schema risk pass. Nikon recognizes by service UUID
+ local name (no manufacturer data), Canon by service UUID + manufacturer
data, Sony by manufacturer-data bitfields. The old
`require: { manufacturerCompanyId, advertContainsService }` +
`manufacturerData:` pair is replaced by a predicate over the observation
plus a `capture:` list.

**Signature shape:**

```yaml
signatures:
  <name>:
    kind: bleAdvert
    require: <predicate>          # single predicate or all/any/not combinator
    capture: [ <capture>, ... ]   # optional field captures (§11.13 pipeline)
    scope: { <literal facts> }    # optional
    suggests: { connection, confidence }
```

**Predicate grammar (closed):** a single-entry mapping, one of

| key | body | semantics |
|---|---|---|
| `all` / `any` | list of predicates (non-empty) | conjunction / disjunction |
| `not` | one predicate | negation (see absent-field caveat below) |
| `manufacturerData` | `{ companyId?, length?/minLength?, assertByte, assertBits }` | over the manufacturer AD record; payload constraints apply to the **post-company-id payload**. `companyId` optional, but data SHOULD pin it whenever the vendor advertises one (false-positive window otherwise; #23) |
| `serviceUuids` | `{ contains: <uuid> }` | advert's service-UUID list contains the UUID (case-insensitive) |
| `serviceData` | `{ uuid, length?/minLength?, assertByte, assertBits }` | over the service-data payload advertised for `uuid` |
| `localName` | exactly one of `{ equals \| prefix \| contains }` | plain string ops; regex is deliberately NOT in the engine vocabulary |
| `txPower` | `{ min?, max? }` (at least one) | advertised TX power within bounds |
| `rawAdRecord` | `{ adType, length?/minLength?, assertByte, assertBits }` | over a raw AD record **as seen on air**; for AD type 0xFF that INCLUDES the 2-byte LE company id |

`assertByte: { index, equals }`; `assertBits: { offset?, mask, equals }`
reads the minimum LE width covering `mask` at byte `offset` and checks
`(value & mask) == equals` (payload too short → false).

**Absent-field rule:** a predicate over a field the advert did not carry (no
manufacturer data, no local name, no TX power, empty AD-record list)
evaluates **false**, never an error. Consequently `not:` over an absent
field evaluates **true**; authors beware. iOS CoreBluetooth never supplies
raw AD records, so `rawAdRecord` predicates never match observations from
that platform; prefer `manufacturerData`/`serviceData`/`serviceUuids` forms
unless the data is Android-only.

**Captures:** `{ source, at?, length?, transform?, encoding, name }`:
source bytes → window `[at, at+length)` (length omitted = to end) →
transform chain (§11.13) → `encoding` decode → runtime_scope under `name`.
Sources: `manufacturerData` (post-company-id payload), `localName` (UTF-8
bytes), `{ rawAdRecord: <adType> }` (as-on-air), `{ serviceData: "<uuid>" }`.
A capture that fails anywhere is skipped; matching is decided by `require`
alone.

**Evaluation** lives in `camera_config::index::eval`
(`BleAdvertFacts`, `advert_matches`, `advert_scope`). Signatures are never
exposed over uniffi; the FFI converts `ScanObservation::BleAdvert` into
`BleAdvertFacts` and delegates. §11.7 precedence and Disambiguate semantics
are unchanged; the Disambiguate-level runtime_scope still intersects

after the user picks).

**Family constants** renamed in the same pass: `ble.advert.fujiCompanyId` →
`ble.advert.manufacturerCompanyId` (now optional),
`ble.advert.legacyServiceUuid` → `ble.advert.serviceUuids.fileTransfer`
(named map). Hard migration with no aliases; pre-production per AGENTS.md.

### 11.15 `bleAwaitUntil`: await / poll-until control flow (2026-06)

The control-flow primitive four camera flows converge on (ptpsim #32-V2 Sony
Wi-Fi handoff, #29 postview-await, #42 AF poll, #46 transfer loop): observe a
characteristic repeatedly until a condition holds, optionally acting each
unsatisfied iteration. Lives in the BLE establishment grammar first (it has
the scope/capture/`Predicate`/timeout machinery and the `ble.rs` reference
walker); **the PTP-IP action/mode-entry grammar mirrors this contract**,
now landed in §11.16 (#29/#42 land there), with its own scope (a `PropView`),
a reference executor (`camera_sim::ptpip::walk_ptpip`), and a PTP-native
condition vocabulary.

```yaml
- bleAwaitUntil:
    source: { notify: { gatt: launchState, mode: notify } }  # or: { read: <gatt> }
    capture: [ { at: 3, length: 1, encoding: u8, name: wifiStatus } ]  # §11.13 pipeline, per iteration
    captureAs: wholePayload         # optional whole value → scope (hex), per iteration
    until: { wifiStatus: { eq: 1 } } # a Predicate over scope (the `if:` vocabulary)
    failWhen: { wifiStatus: { eq: 0 } } # optional terminal rejection
    rejectionReason: launch_declined   # optional semantic identifier
    failureEvidence:                  # optional compound rejection proof
      steps:
        - bleRead: { gatt: failureDetail, encoding: u16-le, captureAs: failureDetail, tolerant: true }
      when: { failureDetail: { ne: 0 } }
    onEach:                          # steps run each iteration `until` is NOT yet met
      - bleWrite: { gatt: launchRequest, value: { literal: "01" } }
    timeoutMs: 5000
    options: { tolerant: false, retries: 0 }
```

**Semantics.** Each iteration: (1) observe one value: a fresh `read` of the
characteristic, or the next `notify` payload (CCCD enabled once up front with
`mode`); (2) apply `capture`/`captureAs` into runtime_scope (§11.13 pipeline,
fail-soft: a window/transform/decode miss is skipped); (3) evaluate `until`
(a [`Predicate`] over scope, §3.3 vocabulary); if it holds, the step
succeeds; (4) otherwise run `onEach` and observe again. The condition is
uniform across `read` and `notify` sources because captures bridge the
observed bytes into scope first.

After captures are applied, `until` is evaluated first. If it is false and the
optional `failWhen` predicate is true, the observation is eligible to fail with
`ConditionRejected`; `onEach` does not run for a confirmed failure. If both
predicates match the same observation, `until` wins. An unbound `failWhen`
field does not match. Without `failureEvidence`, a matching `failWhen` is
immediately terminal.

When `failureEvidence` is present, a matching `failWhen` runs its non-empty
`steps` inside the same await budget. The executor clears the `when` field
before those steps, preventing a tolerated probe failure from reusing stale
evidence. The failure becomes `ConditionRejected` only if `when` matches after
the probe; otherwise observation continues. This models compound rejection
evidence without teaching the engine any manufacturer-specific state values.

For a notify source, those evidence steps cannot read the source characteristic,
including through nested control flow. Callback transports cannot distinguish
that read response from a racing notification, so compound evidence must come
from a separate characteristic.

An optional `rejectionReason` names the confirmed rejection with a
lowercase snake-case identifier starting with a letter. Use ASCII lowercase
letters, digits, and single underscores between segments. It requires
`failWhen`. A terminal `ConditionRejected` exposes that literal under
`rejectionReason` in its failure context. The reason is absent if `until`
wins, if the await times out, or if an operation fails. It adds no captures to
the exported context.
`retry.failureContext` reserves the `rejectionReason` key for this declaration.

A notify source cannot combine `seedRead: true` with `failWhen`. Callback APIs
such as CoreBluetooth deliver read responses and notifications through the
same callback, so a notification racing the read response cannot carry reliable
provenance. When rejection must be causal to a command, read the baseline
before the command, then subscribe, issue the command, and use a
notification-only await with `failWhen`. The loader rejects the unsafe
combination.

When a notification-only await must accept only observations caused by a
particular command attempt, that command's `bleWrite` declares
`notificationFence: <subscribed-gatt>`. The transport atomically discards the
named stream's already-buffered prefix immediately before issuing the write.
This operation is one transport call, not a queue drain followed by a write;
the latter has a race window. A retry repeats the fenced write, so notifications
left over from the prior attempt cannot satisfy or reject the current attempt.

`notify.seedRead` defaults to `false`. When `true`, the dispatcher enables the
CCCD and waits for its acknowledgement, arms the notification accept path,
then issues exactly one fresh read of the same characteristic. The read
response and subsequent notifications use the same captures and `until`
predicate; the first satisfying payload wins. An unsatisfying seed is one
normal observation (`onEach` runs), after which the source is notification-only
and issues no further reads. Subscription/read errors use the normal
step-level retry/tolerant model. This ordering closes the already-in-state gap
without a read-poll loop and prevents a notification arriving between subscribe
and seed-read from being dropped. On callback APIs such as CoreBluetooth, the
read response and notifications must feed one acceptance path rather than
competing per-characteristic waiters.

**Timeout.** `timeoutMs` is the dispatcher's wall-clock budget; the step fails
(tolerant-aware per §11.6) if `until` isn't met before it elapses. `intervalMs`
is the read-poll cadence (the dispatcher sleeps between reads); it's ignored
for `notify`, including seeded notify (cadence is the camera's). The **reference walker** models the
timeout deterministically as **source-exhaustion** (notify queue drained / read
sequence consumed without satisfaction) plus a 256-iteration cap, the analogue
of "retries are first-try-or-never" for the deterministic oracle.

**`onEach`** is a `Vec<Step>` (may be empty for a pure poll). It runs only when
`until` is not yet satisfied, *after* an unsatisfied observation and *before*
the next, so a launch-request write lands once per not-yet-launched status,
never after success. A pre-loop action goes in a `bleWrite` before the
`bleAwaitUntil`, not in `onEach`.

**Not this verb:** bounded-loop / for-each over a known collection (ptpsim #46,
iterate object handles + chunk each) is a *distinct* construct (iteration over
a set, not a condition-wait) and is a separate future addition. `bleAwaitUntil`
waits on an evolving condition; it does not enumerate.

Reference semantics: `camera_sim::ble::run_await_until`. Its tests are the
executable spec a platform dispatcher must match.

### 11.16 PTP-IP `awaitUntil`: poll-until for the action/mode-entry grammar (2026-06)

The PTP-IP step grammar (`camera_config::model::Step`) gains the await/poll-until
verb, mirroring §11.15's **contract**, not its types. The two grammars share the
control-flow semantics (observe until a condition holds, act each unsatisfied
iteration, deterministic timeout); they do **not** share a scope type or a step
enum (decision: two grammars, one contract). PTP-IP is PTP-native where BLE is
GATT/byte-window-native:

| Aspect | BLE `bleAwaitUntil` (§11.15) | PTP-IP `awaitUntil` (§11.16) |
| --- | --- | --- |
| Source | `read` **or** `notify` over byte windows | `poll` a property (`GetDevicePropValue`, loop) **or** `event` push (single-shot, #54) |
| Capture | `capture`/`captureAs` + transform/encoding pipeline | each property read populates the `PropView`; enclosing `captures` may bind the final successful poll without another read |
| Scope | `BTreeMap<String,String>` runtime_scope + encodings | `camera_config::predicate::PropView` (`BTreeMap<u16,i64>`) |
| `until` | `index::Predicate` over string scope | `camera_config::Predicate` over `PropView` (mask/eq/ne/lt/gt + all/any/not); `mask` handles `0xd212` composite sub-fields |
| Reference | `camera_sim::ble::run_await_until` | `camera_sim::ptpip::walk_ptpip` |

```yaml
# An action/entry step (e.g. #42 tap-to-AF then wait for the box to lock):
- sendOp: "0x9026"            # LockS1Lock (tap-to-AF), packed AF-area param
  params: [0x09060403]
- awaitUntil:
    source: { poll: "0xd209" } # poll S1_LOCK_COLOR (GetDevicePropValue)
    until: { prop: "0xd209", eq: 1 }   # the PTP Predicate over observed values
    onEach: []                # steps run each unsatisfied poll (often empty)
    timeoutMs: 5000
    intervalMs: 250           # poll cadence; 0 = dispatcher default
```

**Semantics (poll source).** Each iteration: (1) `GetDevicePropValue(prop)` → the
decoded value lands in the observed `PropView` keyed by its prop code;
(2) evaluate `until` (a `Predicate` over that view); if it holds, the step
succeeds and applies the enclosing step's captures to that final property
reply; (3) otherwise run `onEach` and poll again. `propValue` is the only capture
source valid on `awaitUntil`. It is valid for `poll` and for `event` with
`thenPoll`, invalid for an event without `thenPoll`, and consumes the reply
already obtained for the terminal predicate evaluation rather than issuing an
extra read. The condition is uniform because every poll bridges the wire value
into the typed view first. `awaitUntil` is a condition-wait, distinct from
`repeat` (a bounded loop) and from a future for-each over a collection (#46:
iteration, not a wait).

**Timeout.** `timeoutMs` is the dispatcher's wall-clock budget; the step fails
(tolerant-aware) if `until` isn't met before it elapses. The reference executor
models this deterministically as a 256-iteration cap (`MAX_AWAIT_ITERS`), the
analogue of §11.15's source-exhaustion model.

**Camera-side settle (sim).** An action's responder role may install a generic
`PropertyTransition`: a target property, an optional initial scalar, a terminal
scalar supplied either as a fixed value or by a named responder parameter, and
`settleAfterPolls`. The terminal value becomes visible after that many polls of
the target property. Zero means immediate. An explicit responder invocation
can seed the evolving property for an initiator test. On the simulator's
command socket, an initiator recipe with a contiguous sequence of one or more
required literal property writes and a final literal operation request can
also trigger the responder mutation within its connection and mode. The
recognizer skips leading optional or tolerated writes and a final await. All
responder parameters must have defaults for wire triggering. The shared
operation alone has no action-specific transition. This is the PTP analogue
of the BLE walker's `serve_read_sequence`.

**FFI.** `awaitUntil` mirrors to `EntryStep::AwaitUntil { source, until,
on_each, captures, timeout_ms, interval_ms, tolerant }`, where `source` is a
`FfiAwaitSource` enum (`Poll { prop }` | `Event { code, then_poll }`) mirroring
`cc::AwaitSource`. `until` is a full recursive `FfiPredicate` (a partial mirror
would silently drop `all`/`any`/`not`); the dispatcher owns the loop and
evaluates via the `await_until_satisfied(until, observed)` helper so Swift never
re-implements the predicate logic.

Reference semantics: `camera_sim::ptpip::walk_ptpip`. Its tests
(`af_lock_round_trips_via_op_effect_and_poll_until`,
`af_capture_round_trips_via_event_source_then_single_read`) are the executable
spec a platform dispatcher must match.

#### 11.16.1 Source: poll vs. event (the hybrid push-then-read, #54)

The camera's Wi-Fi-AP `app` (reference app) path has a **wire-proven event push** on the
PTP/IP event socket (55741): capture lifecycle (`0xC004`→`0xC001`→`0x400D`) and
`0xC005` AFCAPTUER arrive unsolicited on fw 02.30. **The critical split:** events
are **completion/lifecycle** signals, NOT value-change signals: the camera emits
**no** `DevicePropChanged (0x4006)` for the `0xD2xx` range on fw 02.30. So the AF
*result* (`0xD209` green/red) is poll-only even though `0xC005` says AF
*finished*. The optimal pattern is therefore a **hybrid**: await the completion
event (push), then do a **single** value read for the result, not a blind poll
loop.

```yaml
- sendOp: "0x9026"                       # tap-to-AF
  params: [0x09060403]
- awaitUntil:
    source: { event: { code: "0xc005", thenPoll: "0xd209" } }
    until: { prop: "0xd209", eq: 1 }     # over the ONE post-event read
    timeoutMs: 5000
```

**Semantics (event source, re-poll, #185).** (1) await an event packet with
`code` on the event socket (single-shot: the push either arrives within the
budget or never will); (2) if `thenPoll` is set, `GetDevicePropValue(thenPoll)`
into the `PropView` and evaluate `until`, **re-polling at `intervalMs` cadence
until it holds or `timeoutMs` elapses**; (3) when it holds, apply any enclosing
`propValue` captures to that final `thenPoll` reply without another read. The
event acknowledges the operation;
it does NOT guarantee the polled value has settled: fw02.30 fires `0xC005`
~100ms after `0x9026` while `0xD209` still reads pre-settle (live wire
capture: a fast consumer's single instantaneous read deterministically lost
the race). `thenPoll: null` = event arrival alone satisfies `until` over the
existing scope (a prior `getProp`); nothing to re-read, one evaluation. The
reference executor's `await_iterations` records the observation count on
satisfaction (`1` = settled on the first read, `≥2` = re-polls absorbed settle
latency) and `0` when a *tolerant* step bails on a missing event. A platform
dispatcher must match this: await `code` on the connection's event socket
(55740+1) within `timeoutMs`, then pace `thenPoll` reads by `intervalMs`
(0 = dispatcher default), letting any already in-flight poll finish under its
per-op deadline before failing on outer expiry (§11.24).

**Event delivery fallback (§11.29).** The single-shot event wait above
assumes a `reliable` event channel: the push either arrives within the
budget or never will. On a `bestEffort` connection any single event may be
lost, so an event wait that exhausts its budget is not proof the event
never fired. Such a step falls back to its `thenPoll` loop instead of
failing: polling starts at the `intervalMs` cadence and continues until
`until` holds or `timeoutMs` elapses. Every event-source `awaitUntil` on a
`bestEffort` connection MUST declare `thenPoll`; the loader rejects one
without it. A connection with `events.delivery: none` forbids event-source
awaits outright. `reliable` keeps the current semantics.

**Emission and settle (authoring note).** An op declares the events it pushes
via `Operation.emits`. A bare code keeps the existing parameterless form. A
detailed emission carries a code plus ordered parameters:

```yaml
emits:
  - "0xc004"
  - code: "0xc005"
    params:
      - { requestParam: 0 }
      - { literal: 1 }
```

`requestParam` is a zero-based operation-request parameter index. A missing
request parameter omits that emission. `literal` is a `u32`. The engine queues
the code and resolved parameters on an OK response, and the event transport
forwards both fields. Event parameters stay ordered and are never interpreted
by the engine.

Media availability has one additional generic emission rule. When the standard
object queue makes a handle available, the engine emits standard PTP
`ObjectAdded` (`0x4002`) with that handle as its first parameter if the event is
present in the manifest event catalog. A manifest without `0x4002` keeps the
previous no-event behavior.

The former "event-coupled effects MUST settle ≤1" invariant is **retired**
(#185):
it assumed the single post-event read, and live wire captures showed
real fw settles the value *after* the event. Author `settleAfterPolls` to the
measured latency (gfx100ii `0x9026` → `0xD209` uses `settle: 2`); the
re-polling event source absorbs it, and simulating the latency is what keeps
consumers honest about pacing. Composite container reads (`0xD212`) tick member
settles exactly like direct member reads, so container-observing consumers see
the same behavior.

**Live event socket.** `camera-sim-service` pushes these for real: the command
loop drains the engine's queued events after each operation and broadcasts the
code plus parameters. Each connected event-socket client writes them with the
connection's declared `eventFraming` (`standard` PTP/IP or USB/PIMA). An
ordinary `emits` entry uses transaction ID zero. The service sends events to
currently connected clients. See `service_pushes_completion_event_on_event_socket`.

`connections.<id>.postview` configures a simulated stills capture on a
streaming connection. `mode`, `selector` (`property` and scalar `value`),
`captureOp`, and `captureParams` identify the observed capture request.
`readOp` takes no parameters and returns the configured `fixture` once per
take. It refers to a parameterless vendor operation with no other handler.
The `jpeg640x480` fixture is a synthetic baseline JPEG. The simulator
queues `pending` and `ready` on capture and `complete` on the successful
postview read. Each contains `code`, `delayMs`, and `counterOffset`. The TCP
service starts each delay when it finishes writing the corresponding OK
reply. `pending.delayMs` precedes `ready.delayMs`. The in-memory executor
consumes the events immediately.

All three events have the declared `eventTransactionId`. Their first two
parameters equal the triggering request's transaction ID plus the event's
`counterOffset`, wrapping at 32 bits. The final two parameters are zero
except that `ready` carries the fixture byte length in the third slot. The
timings and counters select a representative replay. The operation's
parameterless completion emission remains the fallback outside the
configured streaming capture path.

An accepted `TerminateOpenCapture` during streaming clears the simulator's
pending JPEG and cancels its delayed postview events. `CloseSession` and loss
of the owning command transport also discard pending postview work. In the
next matching stream, a parameterless `readOp` returns only OK until another
take queues a JPEG.

**Per-connection applicability.** The `app` (BLE→Wi-Fi-AP reference app, 55740/55741)
connection is the hybrid push-then-read **happy path**: its event channel is
wire-proven. `wireless-tether` (PCSS, 15740) has **no event channel** (wire-audit:
zero event packets across active shooting) → poll-only. USB connections declare
their event behavior per connection with the §11.29 `events.delivery` trait:
`none` is poll-only, `bestEffort` takes the fallback above, and `reliable`
keeps the happy path. The source is per-step manifest data, so poll-only
connections simply keep authoring `{ poll: }` and the engine needs no branch.

**GFX100 II status.** The GFX100 II `app` profile authors `0x9026` with
`emits: ["0xc005"]` and uses `{ event: { code: "0xc005", thenPoll: "0xd212" } }`
in `autofocusLock`: polling the `0xD212` record stream refreshes and carries
member `0xD209`, whereas direct `GetDevicePropValue(0xD209)` stays stale on
firmware 2.51 until `0xD212` is read. Confirming `0xC005` parameter meanings
and `apState` values against a rig capture remains tracked in #52.

### 11.17 Nikon LSS named primitives

Nikon SnapBridge LSS authentication and encrypted connection configuration are
finite engine primitives, never open manifest script. The implementation-independent
wire, compatibility-constant, cipher, failure, provenance, and secret-handling
contract is [`docs/NIKON_LSS.md`](NIKON_LSS.md). The protocol implementation
lives in `protocol-primitives::nikon_lss`; schema, native FFI, UniFFI, executor,
and reference-walker variants are appended without renumbering existing enums.

**Authentication step.**

```yaml
- nikonLssAuthenticate:
    gatt: "{ble.gatt.lssAuthentication}"
    clientDeviceId: { runtime: nikonClientDeviceId, encoding: bytes-raw }
    nonce: { runtime: nikonLssNonce, encoding: bytes-raw }
    timeoutMs: 10000
```

Both inputs must resolve to exactly eight bytes. `clientDeviceId` is persistent;
`nonce` is fresh runtime entropy and therefore cannot be manifest-baked. The
loader requires `retries: 0` because the generic retry wrapper would reuse that
resolved nonce. At the start of an attempt the executor clears any prior LSS
session, enables indications, and uses a notification-fenced write for both
stage 1 and stage 3 so stale buffered indications cannot satisfy either await.
It retains the resulting opaque `NikonLssSession` only in executor state. Nothing
is bound into manifest scope by this step. Missing entropy, timeouts, malformed
lengths/stages, and proof mismatches fail closed.

**Connection-configuration step.**

```yaml
- nikonLssReadConnectionConfiguration:
    gatt: "{ble.gatt.lssConnectionConfiguration}"
    flagsCaptureAs: nikonConnectionFlags
    ssidCaptureAs: wifiSsid
    passwordCaptureAs: wifiPassword
    securityModeCaptureAs: wifiSecurity
    sppMaxLengthCaptureAs: sppMaxLength # optional
```

This step requires the executor-retained authenticated session, performs one
GATT read, and decodes the layout in `docs/NIKON_LSS.md`. It binds only named
configuration fields. Raw keys, derived seeds, expanded schedules, and cipher
contexts are not schema fields, scope values, logs, traces, or FFI values.

### 11.18 Operation/property classification, value rows, profiles, and masks

Operation and property catalog classification separates inventory knowledge
from executable or user-facing behavior.

`Operation.kind` is a closed classification with two values:

- `executable` (the default when `kind` is omitted): an authored operation whose
  existing connection, mode, and predicate gates may resolve to available.
- `advertisedOnly`: a code positively observed in a camera inventory, without a
  claim that invoking it is safe. It remains enumerable, but availability
  resolution MUST return unavailable and consumers MUST NOT execute it solely
  from this row.

Generator-created inventory operations use `advertisedOnly`. Existing authored
operations omit the field and remain executable for compatibility.

`Property.kind` is a closed classification with three values:

- `setting` (the default when `kind` is omitted): an ordinary property that a
  consumer may consider for user-facing settings, subject to its other access
  and capability metadata.
- `scaffold`: protocol machinery such as keepalives or virtual-shutter state
  that may look writable on the wire but MUST NOT appear as a user-facing
  setting.
- `catalogOnly`: a positively observed property inventory row without a
  user-facing setting or implicit write claim. It remains enumerable.

Generator-created unresolved/raw properties use `catalogOnly`; existing
authored `setting` and `scaffold` behavior is unchanged. The default
`executable` and `setting` values are omitted when serializing manifests to keep
the authored form compact. Unknown classification strings are schema errors.
FFI consumers receive the resolved classifications as `OperationKind` and
`PropertyKind`, never as optional or open-ended strings.

`Operation.handler` is a closed set selecting the simulator's dispatch behavior
for a cataloged operation:

- `property.step`: advance the `property` enum one slot; the request's first
  parameter is the direction. The operation MUST declare `property`.
- `object.size`: answer an extended object-size query from the `objectSize`
  block. The operation MUST declare `objectSize`.
- `property.descriptorList`: answer a zero-parameter request with the
  `propertyDescriptorList` block's snapshot for the current numeric value of
  its `selector` property. The selector must name a declared scalar numeric
  property. Each `snapshots` key is a selector value. Each
  value is an ordered list of complete standard `DevicePropDesc` records
  encoded as hex. The selector record must occur once and report the key as
  its current value. A reply is a little-endian `u32` record count followed by
  the ordered records. A little-endian `u32` byte length precedes each record
  and includes the length field itself. Default and current values may differ
  from the record's enum, and enum entries may repeat. The dispatcher serves
  the complete reviewed snapshot with its captured values. Before mode
  detection, a mode-scoped operation acknowledges a zero-parameter request
  without data. A request with parameters returns `0x201D`.

An unknown handler string fails validation. An `objectSize` or
`propertyDescriptorList` block requires its corresponding handler. A cataloged
operation with no handler acknowledges the request without a simulated
camera-side effect.

`Property.access` is a closed set with two values, `readOnly` and
`readWrite`. The simulator answers `SetDevicePropValue` with `AccessDenied`
unless the property declares `readWrite`, and the served `DevicePropDesc`
GetSet flag matches the same claim. A property with no `access` makes no
write claim and is served get-only. Observation intake normalizes an access
value the closed model cannot represent (a legacy reduction carrying a
nonstandard descriptor GetSet byte, e.g. `gs2`) to no claim; the manifest
itself never loads an unknown value.

`Property.computed` is a closed set naming a simulator-computed value source,
served instead of stored property state:

- `objectCount`: the count of currently enumerable objects, served as `u32`.
- `objectHandles`: the enumerable object handles, served as a count-prefixed
  `u32` array (the `GetObjectHandles` encoding).

The manifest names the quantity; the engine holds no per-code special cases.

`Mode.phase` is a closed set (`sessionOpen`, `imageImport`, `liveView`,
`streaming`) mapping a detected mode to a simulator workflow phase. When a
mode's `detect` predicate selects it on a property write, the engine enters
the declared phase. The phase applies on mode transitions; writes that keep
the same mode leave in-session phase state (such as streaming) untouched. A
transition between two modes that declare the same phase also keeps the
current phase and live-view lifecycle, so a selector write that moves a
live-view session between sibling modes does not restart streaming (§11.34).
An unknown phase value is a manifest load error. Leaving a mode whose declared
phase is `imageImport` resets the simulator's bootstrap gate progress,
including transitions into modes that declare no phase. Transport states
(`disconnected`, `queuedReceive`, `closed`) are not declarable workflow
phases.

The simulator enforces catalog availability before it dispatches an
operation: connection, mode, `kind`, and `requires` all resolve first, and a
refused operation answers `OperationNotSupported` (a failed `requires`
prerequisite answers `GeneralError`). An operation may also declare
`modesByConnection`, a map from connection id to mode-path list. When present
for the queried connection, that list replaces `modes` on that connection
(still prefix-matched, empty means all modes), so one shared opcode can be
stills-only on one connection and stills-plus-video on another. Each key in
`modesByConnection` must name a declared connection, appear in `connections`
when `connections` is non-empty, and contain only non-empty mode paths. Three
bootstrap operations are exempt: `OpenSession`, `CloseSession`, and
`GetDeviceInfo`. The mode axis engages
only once a mode is detected; a session with no detected mode gates on
connection, kind, and `requires` alone, because some transports never flip a
mode selector (PCSS enters transfer implicitly). The three property-access
operations (`GetDevicePropDesc`, `GetDevicePropValue`,
`SetDevicePropValue`) skip the mode axis: the property surface is modeled
per property (`access`, `requiresGate`), and catalog mode rows for those
standard operations are transport observations, not camera refusals.
`OpenSession` rejects the session id 0 with `InvalidParameter` (PTP forbids
only zero; non-1 ids are accepted absent wire evidence of refusal) and
answers `SessionAlreadyOpen` on a second open instead of resetting the
session. A camera binds its session to the transport: when the owning command
connection ends without `CloseSession`, the session state (open flag, phase,
gates) is cleared so a reconnecting client can open again.

`initialValue` is the property's seed value before any camera read or
write. A numeric-typed property takes an integer; a `type: str` property takes
a quoted YAML string (`initialValue: "4000x2664"`), and an integer there is a
schema error, as is a string on a numeric type.

Property value metadata has three distinct layers. Consumers must keep them
separate:

- `valueRows`: presentation/codec rows for known raw values. Exact rows win for
  label lookup and preserve non-literal encoded forms for round-trip.
- `valueEncoding.sentinel` and `valueEncoding.masks`: generic bit-mask forms for
  values that share a flag/sentinel plus a base value. `sentinel` is the legacy
  single-mask slot; `masks` adds zero or more peer mask descriptors. The schema
  is shape-based (`mask`, optional `equals`, optional `meaning`, `labelPrefix`)
  and carries no manufacturer code.
- `valueEncoding.decoder`: an optional numeric fallback after exact labels.
  `integer` formats a bounded integer directly. `shutterSpeed` formats a flagged
  scaled denominator as `1/N` and an unflagged scaled value as seconds followed
  by `"`. `fNumber` formats a positive scaled value with `scale` as `F` followed
  by a decimal f-number and inverts `F`-prefixed decimal labels back to raw
  scaled values on encode: `scale` must be a power of ten (such as `10`, `100`,
  or `1000`), and non-power-of-ten scales neither decode nor encode. Values
  below 10 format with at least one decimal place (`F2.0`, `F3.6`, `F9.0`),
  values at or above 10 omit `.0` (`F10`, `F11`, `F32`), and non-zero fractional
  digits drop trailing zeros. Reverse encoding requires an uppercase `F` prefix
  and rejects non-positive, overflowing, or over-precision labels (more
  fractional digits than `scale` represents). Exact `valueRows` and `labels`
  remain authoritative in both directions.
- `structuredText`: an optional grammar for a PTP `STR` property with a
  delimiter and ordered named fields. The first scalar kind is
  `signedInteger`; the FFI encoder validates field count and shape but does not
  infer numeric bounds that the evidence does not provide.
- `valueProfiles`: connection/mode-scoped legal-value metadata. Profiles may
  come from `DevicePropDesc`, a body-specific capture/write walk, or another
  reviewed evidence source. When a matching profile exists, clients use its
  rows to filter write/UI choices for that property/connection/mode. A row's
  `raw` is the canonical write value; `aliases` are alternate readback/input
  forms that map to that canonical row; `legal: false` marks observed/candidate
  values that must not be offered or sent. Absence of a profile for one property
  never permits reusing another property's profile.

Profile matching is exact on `connection`; `mode` matches the declared path and
child paths (`shooting/stills` covers `shooting/stills/manual`). If multiple
profiles match, the most specific connection plus longest-mode profile wins.

Reviewed semantic metadata enters through `camera-observation/v1`, never by
editing a consolidated manifest. Operation and property capability subjects may
carry `canonicalName`; property subjects may additionally carry
`sourceNativeName` and typed `valueRows`. Every name and row contains its own
`evidenceReference` plus epistemic class, confidence, alternatives, and
falsifier. Integer rows use their declared signed/unsigned width; 64- and
128-bit values use canonical decimal text so JSON and foreign-language bridges
cannot round them. `str` rows remain strings. Intake rejects noncanonical or
out-of-range decimal text and rejects any row whose type differs from the
property's declared type.

Proposal review treats each name, each global value row, and each scoped value
profile as an independent digest-bound candidate. Identical assertions merge
their provenance and observed execution contexts in deterministic order, so an
accepted profile still registers the modes in which it was observed. Apply may
replace a generated `raw_0x....` canonical name or the generated standard PTP
name for that code; a different curated name is a hard conflict.
Assertion provenance is retained under the manifest's `semanticAssertions`
ledger and exposed through the catalog FFI. The ledger is query metadata only:
the simulator does not consult it for availability, state, gates, responses,
current/default values, descriptor form, or write behavior.

Evidence roles remain orthogonal. Captures determine wire codes, types, access,
and observed values. Human-authored vendor material may support semantic names
and labels. Firmware strings and secondary implementations remain candidate
evidence at their reviewed confidence; a name or match alone never creates
runtime behavior.

Experimental static client identities may enter through the separate
`camera-static-candidates/v1` intake described in [Static client catalog
candidates](STATIC_CATALOG.md). Digest-bound review can add `catalogOnly`
properties or replace generated raw names. These rows carry `unverified:` YAML
comments and static-client evidence references. Client type hints remain in the
candidate ledger; this path does not create descriptor, access, value, control,
operation-execution or simulator-effect claims. Unknown-model candidates remain
in the ledger and cannot add support to a named camera.

### 11.19 PTP-IP sequence gates

Some responders require an ordered wire ritual before a later property or
operation is answered. This is not a property predicate: it is history over
successful requests in the current session. The schema models that with
simulator-side sequence gates:

```yaml
sequenceGates:
  imageImportBootstrap:
    evidence: [docImageTransfer]

steps:
  - { getProp: "0xd212", tolerant: true, startsGate: imageImportBootstrap }
  - { setProp: "0xdf01", value: 0x14 }
  - { sendOp: "0x9050", tolerant: true }
  - { getProp: "0xd22b", tolerant: true }
  - { sendOp: "0x9053", params: [0, 0x7530], tolerant: true }
  - { getProp: "0xd212", tolerant: true, completesGate: imageImportBootstrap }

properties:
  "0xd620":
    name: imageImportObjectCount
    requiresGate: { name: imageImportBootstrap, failure: noResponse }
```

**Semantics.** A `startsGate` marker begins matching at that successful step.
The gate is satisfied only when each matchable step through the corresponding
`completesGate` succeeds in order. `tolerant: true` only lets a dispatcher
continue after a non-OK PTP response; a tolerated non-OK response does not
advance or satisfy the gate. `CloseSession`, a new `OpenSession`, and
engine-observed mode-exit transitions reset gate state. `failure: noResponse`
means the simulator writes no response and keeps the command socket open, so
clients observe a read timeout rather than a PTP error or a dropped connection.

**Scope.** Gate declarations are body-level today. Do not declare `mode` or
`connections` until the responder consumes that context; `Engine::on_operation`
currently receives only a PTP request, not the active connection id.

**FFI.** Sequence gates are not exported to app consumers by default. Consumers
already receive the executable `EntryStep` sequence, including the extra
`getProp` / `sendOp` steps that satisfy the gate. The gate metadata exists so
the simulator can be a negative oracle for skipped setup. If a future consumer
needs to reason about gates directly, mirror `sequenceGates` / `requiresGate`
through UniFFI with seam tests; do not partially mirror only one side.

### 11.19a Mode-entry execution and outer re-establishment

A mode entry carries exactly one execution variant:

- `ptp` is an ordered list from the PTP `Step` grammar and runs on the current
  session.
- `userInstruction` is a manual camera/host action and contains no wire steps.
- `reestablishConnection` exits the current PTP session, replays the existing
  connection establishment plan with fixed runtime parameters, opens a fresh
  PTP session, and then runs the target mode's cold (`from: null`) entry.

`reestablishConnection` contains `exitSteps` plus `params`. It implicitly targets
the connection containing the entry; the FFI includes that connection id in the
returned variant. The consumer executes the exit steps, closes remaining socket
roles, releases the OS network association, walks the establishment plan's
`postExitReadiness` and `steps`, associates to the returned network, opens a new
PTP session with reset transaction state, and queries the cold entry for `to`.
The cold entry MUST be `ptp`, never another re-establishment, which prevents
recursive plans and keeps the cold vendor bootstrap authored once.

These are load-time invariants, not lints. The containing connection MUST name a
resolvable establishment mechanism, its fixed `params` keys MUST exactly match
that plan's declared runtime parameters when the manufacturer index is present,
and every PTP/exit step MUST have a complete hand-written FFI mirror. Loading
fails rather than returning a partial plan that could destroy the working
session before discovering the missing continuation.

This is composition across existing grammars, not a new BLE or OS verb in the
PTP `Step` vocabulary. `closeSession.transportClose: true` means consume the PTP
CloseSession response, close auxiliary roles normally, send and flush the
connection's declared transport-close frame on the command socket, then perform
a clean shutdown/close. It does not promise that the endpoint remains
immediately redialable.

### 11.20 Camera-initiated pull transfers

Some cameras signal queued media over BLE, bring up a network connection, then
wait for the app to pull a private queue. This is not unsolicited object data and
is not the public card enumeration used by ordinary image import or tethering.

This declaration is not a BLE peripheral implementation. It tells consumers
which GATT state transition signals the transfer and gives the simulator a
separate PTP pull queue. The current simulator service seeds that queue at
startup; it does not advertise a Bluetooth peripheral. A consumer or test
fixture injects the resolved trigger state through the generic state overlay's
`camera_initiated_transfer_active` field. Reserved routing remains disabled
until that field is true. An optional BLE transport adapter remains tracked by
issue #164.

```yaml
cameraInitiatedTransfer:
  trigger:
    match: all
    states:
      - gatt: apState
        triggerValues: ["0380"]
        baselineValues: ["0080"]
      - gatt: transferState
        triggerValues: ["0180"]
        baselineValues: ["0080"]
  handoff:
    connection: app
    socketRole: command
    cachedCredentialsAllowed: true
    functionLaunch: { gatt: functionLaunchRequest, value: "0300", required: false }
  monitorRecovery: savedCameraReconnect
  receive:
    mode: reserved-photo-receive
    # Pre-mode wire values: 8 queued in the comparison capture, 1 in the
    # successful one-object capture.
    count: { property: "0xd212", member: "0xdf41" }
    headIndex: 1
    metadata: { operation: "0x1008", phases: [afterCountBeforeModeEntry, afterModeEntry] }
    data: { operation: "0x101b", chunkLimitProperty: "0xd235" }
    completion: readToEof
  evidence: [wireAutoImageTransfer, wireAutoImageTransferQueued, staticAutoImageTransfer]
```

`match: all` evaluates the latest value of every declared BLE state. Trigger
and baseline values are exact wire-order bytes. Symbolic GATT names resolve
through the model's merged manufacturer-index catalog at load time, exactly as
BLE steps do; an undefined name fails the index load.

In a simulator test, setting `camera_initiated_transfer_active` true enables
reserved queue routing. A BLE socket transfer scenario also emits the declared
trigger values. After the consumer observes the trigger match, it opens the
declared connection/socket role and reads the count source. It performs
metadata immediately after that count read when `phases` contains
`afterCountBeforeModeEntry`, walks
`mode_entry`, and performs metadata afterward when phases contains
`afterModeEntry`. It then reads the chunk limit and pulls the fixed head index
through the declared data operation. GFX100 II
declares both phases: reference app probes `GetObjectInfo(1)`, enters reserved mode and
negotiates the function version, then probes `GetObjectInfo(1)` again. An
intervening operation cancels the pre-mode reserved probe so ordinary public
object lookup cannot alias the fixed reserved index.

The camera owns one transfer queue. `readToEof` completes a head only after
successful delivered byte ranges cover the entire object and the final PTP OK
response is written. Partial reads, failed writes, disconnects, session close,
and transport sentinels do not dequeue. Queue advancement beyond one object is
not claimed for GFX100 II. The checked wire evidence covers a one-object drain
as of 2026-07-07.

The FFI mirrors the complete declaration through
`camera_initiated_transfer(model)`. It returns resolved UUIDs and bytes, the
resolved endpoint, monitor-recovery route, receive fields, and evidence. A
`savedCameraReconnect` monitor recovery means run the existing fresh-advert
`reconnectDecision` loop under `reconnectPolicy`; a disconnected monitor must
not redial a cached peripheral. The query requires a
manufacturer-index store; a single-body store has no shared GATT catalog and
therefore returns no resolved camera-initiated transfers.

### 11.20a Heterogeneous record-stream payloads

A `recordStream` payload declares its count width, record-code width, default
fixed numeric width, and ordered member allowlist. A scalar member entry is
shorthand for the default fixed unsigned encoding. A detailed entry overrides
that encoding for its containing payload only:

```yaml
payload:
  form: recordStream
  countWidth: 2
  record: { codeWidth: 2, valueWidth: 4 }
  members:
    - "0xdf41"
    - code: "0x5010"
      encoding: { kind: signedZeroExtended, width: 4, signedWidth: 2 }
    - code: "0xd22f"
      encoding: { kind: ptpString }
      simulatorValue: ""
```

Detailed encodings are the closed forms `{ kind: fixed, width: 1|2|4 }`,
`{ kind: signed, width: 1|2|4 }`,
`{ kind: signedZeroExtended, width: 2|4, signedWidth: 1|2 }` (with
`signedWidth < width`), and `{ kind: ptpString }`.
`simulatorValue` is optional for numeric members and must fit the declared
encoding when present. A nonnumeric member without matching mutable property
state requires a simulator value so the generic responder does not invent one.

`fixed` is a raw unsigned little-endian field. A signed runtime value is valid
only when it is nonnegative and its full magnitude fits the declared width.
Negative values are rejected for every signed source width; the codec never
infers two's-complement, sign-extension, or zero-extension from the source
value type. A producer that owns a signed-to-raw conversion supplies the
canonical unsigned value. `signed` decodes to the matching signed PTP value and
encodes negative values as two's-complement at its declared width. A narrower
signed source value is sign-extended to that width. `signedZeroExtended`
encodes a signed integer of `signedWidth` bytes as two's-complement in the low
`signedWidth` bytes of a `width`-byte little-endian slot with zero upper
padding bytes. Encoding rejects values outside the `signedWidth`-byte signed
range, and decoding rejects non-zero upper padding bytes before interpreting
the low `signedWidth` bytes as `I8` (`signedWidth: 1`) or `I16`
(`signedWidth: 2`).

The decoder reads records in order. Declared codes consume their payload-local
encoding, including declared fixed, signed, signedZeroExtended, and PTP-string
members. An
undeclared code triggers a bounded re-frame search over the candidate fixed
widths (1, 2, and 4 bytes). A candidate walk is accepted only when it consumes
exactly the declared record count and the complete payload, and the complete
walk with the fewest undeclared members wins. The decoder omits each
undeclared record and adds a `skippedUndeclaredMember` diagnostic containing
its code and raw value at the winning walk's width.

Two distinct minimal walks that both re-frame cleanly are a hard
undeclared-member error rather than a coin flip, as is a payload no candidate
walk completes, and a search that exhausts its state budget fails closed the
same way. Skip diagnostics are best-effort: a misaligned stream that
re-frames cleanly at one unique width can still attribute the wrong width and
raw value to a skipped member. The decoder never guesses an undeclared PTP
string, never pads a short fixed value, and never coerces a PTP string into a
number. Payloads without an undeclared member retain the existing
count-authoritative handling of bytes after the declared record count.
Duplicate members, unsupported widths, incompatible simulator values, and
direct-codec value/encoding mismatches fail loud. The simulator ignores
encoding-incompatible mutable state in favor of a compatible declared fallback
or the encoding's zero value. A compatible positive value that exceeds the
declared width still fails loud rather than falling back or truncating.

The public codec returns a `RecordStreamResult` containing ordered
`RecordStreamRecord` values and collected decode diagnostics. Each record
carries its code and lossless `PtpValue`; the current encodings produce `U32`,
`I8`, `I16`, `I32`, or `Str`. A member lookup returns `Option<PtpValue>`, so malformed input is a
codec error, an absent member is `None`, numeric zero is `Some(U32(0))`, and an
empty PTP string is `Some(Str(""))`. Callers inspect diagnostics to distinguish
a normal absent member from an undeclared fixed-width member that was skipped.
The old fixed-layout `parse_live_status` convenience is not a valid decoder for
heterogeneous D212 payloads and is retired; consumers resolve `PayloadInfo`
from the manifest and call `parse_record_stream`.

Record encodings are scoped to the containing payload. They do not assign a
global datatype to a mode/persona-overloaded property code. The PTP executor
adds only numeric record values to predicate scope; it consumes and returns
string records without pretending numeric predicates can evaluate them.

### 11.21 PTP failure-selected retry control flow

The PTP mode-entry/action grammar has a closed `retry` step for a logical wire
sequence that is safe to replay only after explicitly selected failures (named
non-OK PTP responses, and optionally whole failure classes):

```yaml
- retry:
    steps: [ <PTP step>, ... ]
    fallback: [ <alternate PTP step>, ... ]
    whenResponseCodes: ["0x2019"]
    whenFailureClasses: ["decode"]
    maxAttempts: 5
    retryDelayMs: 100
```

`maxAttempts` includes the initial attempt. A matching failure reruns the
complete nested `steps` after `retryDelayMs`; transport failures and unselected
failures escape immediately. After the budget is exhausted, the final failure
escapes unless `fallback` is present. A fallback runs once after the final
selected failure and replaces that failure when it succeeds. Unselected and
transport failures never enter it. The outer step's ordinary `tolerant` flag
may accept a final response failure, but it does not broaden which failures
select retry or fallback. `steps` must be non-empty, a present `fallback` must
be non-empty, at least one of `whenResponseCodes`/`whenFailureClasses` must be
non-empty, and `maxAttempts` must be at least one. Neither branch may contain a
`loop`, including through nested control flow. Failure-selected retry belongs
inside the per-element body. This keeps a failure on a later element from
replaying already-completed elements.

Bindings used after the retry must be produced by both the primary and fallback
branches. This permits response-selected acquisition, such as a vendor handle
list with a standard `GetObjectHandles` fallback, without making later steps
branch-aware.

`whenFailureClasses` is a closed vocabulary with a single member today:
`decode`: the step's PTP response was OK but its data payload failed to
decode (truncated record stream, short scalar, malformed array framing).
Field evidence shows cameras can serve a framing-valid but short property
payload while settling into a mode, so a manifest may declare bounded replay
for it. Decode selection never covers manifest/shape contract errors (unbound
slots, capture-kind mismatches) or transport failures, and `tolerant` remains
response-only: a step whose payload cannot be decoded after the retry budget
still fails loud, because silently continuing would skip gate-completing
captures and hide real parser defects.

This is failure policy, not a timer or readiness guess. Manifests may use a
bounded policy that is more reliable than a reference client when field evidence
shows a nominally terminal failure is transient. Such a deviation stays exact,
finite, and data-authored; consumers never string-match an error description.
The FFI mirrors the shape as `EntryStep::Retry`, and the reference simulator
executes the same selection and attempt rules. An action's failure conditions
(§11.33) can classify the failure that remains after the budget is exhausted.
They never change which failures the retry selects.

### 11.22 Captured PTP collections and `forEach`

Collection acquisition is an ordinary, retryable PTP step; iteration performs
no implicit wire I/O. A `getProp` captures a count-prefixed PTP `u32[]` into a
named collection slot, and a later `forEach.in` names that slot:

```yaml
- retry:
    whenResponseCodes: ["0x2002", "0x2013", "0x2019"]
    maxAttempts: 3
    retryDelayMs: 1000
    steps:
      - getProp: "0xd621"
        captures: [{ bind: objectHandles, as: ptpU32Array }]
- loop:
    forEach:
      in: objectHandles
      bind: handle
      body: [ <PTP step>, ... ]
```

`ptpU32Array` decodes the standard PTP array framing (a little-endian `u32`
element count followed by that many little-endian `u32` elements). It is valid
only on a non-tolerant `getProp` and binds collection scope, not the scalar
`PropView`. The collection must be definitely bound before the loop; an unbound
slot or malformed payload fails loud. An empty collection succeeds without
running the body, and the existing deterministic iteration cap still applies.

This separation is the retry boundary: response-selected retry may replay the
collection-producing read, but once it succeeds the loop body runs at most once
per captured element. A body failure escapes normally and never replays an
earlier element. The FFI mirrors the capture as
`CaptureSourceInfo::PtpU32Array` and `FfiLoopKind::ForEach.collection` as the collection
slot name.

An unrepeated `sendOp` may instead capture `transactionId`. The executor binds
the transaction allocated to that successful request, allowing a later step or
old-session exit to reference it through an ordinary runtime parameter. This
capture is invalid on another verb or unless `sendOp.repeat` is exactly one
(including its default), because any other authored count makes the intended
transaction ambiguous. The FFI mirrors it as
`CaptureSourceInfo::TransactionId`. It is also invalid on a connection whose
`session.ownership` is `daemonAttached`, because that seam does not allocate or
report transaction ids.

A connection may select retries for PTP/IP initialization with
`initRetries: { max, backoffMs, whenReasons }`. `whenReasons` is a non-empty
list of hexadecimal InitFail reason codes. Consumers retry only a listed
reason, at most `max` times with `backoffMs` between attempts. An unlisted
reason and every transport failure escape this same-socket InitFail retry
immediately. On PCSS auto-discovery only, unavailability during the first Init
transport attempt may independently select the single outer rendezvous recovery
defined in §11.22a. The FFI exposes the retry list as typed
`InitRetryPolicyInfo` rather than asking consumers to interpret manifest extras.

#### 11.22a PCSS discovery targets

A PCSS rendezvous declares how its discovery datagram may be addressed:

```yaml
knock:
  callbackPort: 51560
  knockPort: 51562
  protocol: "PCSS/1.0"
  cameraName: "GFX100 II"
  discoveryTargets:
    default: subnetBroadcast
    supported: [subnetBroadcast, explicitUnicast]
    recoverEndpointByUnicast: true
```

`supported` is non-empty and duplicate-free, and `default` must be one of its
members. `recoverEndpointByUnicast: true` requires `explicitUnicast` in
`supported` and does not require `subnetBroadcast`, so an `explicitUnicast`-only
body can authorize bounded unicast endpoint recovery on known-address
establishment. `subnetBroadcast` means IPv4 subnet-directed
broadcast, not multicast or the limited broadcast address: the consumer selects
an interface, derives that interface's directed broadcast from its address and
netmask, enables UDP broadcast, binds the callback listener, and sends to the
manifest's `knockPort`. It does not require or accept a camera-address
parameter. The first protocol-valid callback identifies the discovered camera.
Its `DSC` IPv4 field must parse and equal its TCP peer address, and when
`cameraName` is declared the typed `CAMERANAME` field must equal it before the
consumer acknowledges the callback. The callback's advertised `DSCPORT`
selects the command port.

`explicitUnicast` sends the byte-identical discovery datagram directly to a
caller-supplied camera IPv4 address on `knockPort`. In this mode the callback's
`DSC` and TCP peer must both match that address. When
`recoverEndpointByUnicast` is true and a callback's command endpoint or first
Init transport attempt is unavailable, the consumer performs one new rendezvous
round: it sends the byte-identical discovery datagram by unicast to the
callback's validated `DSC`, waits for a fresh validated callback, and uses that
callback's new `DSCPORT`. It does not merely retry the old command
endpoint; a failed recovery round escapes normally. Protocol rejection,
malformed input, and local/clock failures do not authorize this recovery. In
both modes the discovery payload's `HOST` field is the route-selected local
callback IPv4 address, never the UDP destination. The FFI exposes the default,
supported target modes, recovery selection, and parsed camera IPv4 through
`PcssRendezvousInfo` / `PcssNotifyInfo`, so a consumer can make the camera
address optional only when the selected manifest-authored mode permits it.

#### 11.22b Polled live-view lifecycle

`startLiveView`, `pollLiveView`, and `stopLiveView` are exact members of the
closed action-verb vocabulary. Each resolves to a connection-specific,
manifest-authored PTP plan. `pollLiveView` requests exactly one payload: it does
not contain an implicit polling loop, open a new session, or establish the
camera-side live-view state. Callers repeat that action to implement a frame
loop.

The PCSS plan selects vendor-polled delivery with a `D1BC=2` property write,
then starts live view with `0x101c(0, 0)` and stops it with `0x1018(1)`. The
literal stop parameter is connection-specific; it is not the transaction ID
allocated to the start request. A poll may apply a finite response-selected
retry for the captured transient `0x2002` response; transport failures and
every other response still escape immediately under §11.21.

The simulator can start live view from a newly opened session when the selected
connection declares polled delivery and `startLiveView` ends with a literal
arming write followed by a literal `0x101c` request. Any preceding steps in that
recipe must be tolerant. The arming write must succeed in the current session.
At capture time the stored property must match the arming literal, and the
request must match the declared parameters. Across all connections, the
simulator engine enforces the two required ISO 15740 parameters (`StorageID`,
`ObjectFormatCode`) on `InitiateOpenCapture` (`0x101c`) and returns `0x2006`
(`ParameterNotSupported`) when fewer than two parameters are provided. The
queue and stale stream checks
apply to both requests. Ending the session or accepting a terminate request
clears the pending arm. A `SetDevicePropValue` that replaces the arming value
also clears the pending arm.

A caller validating live view followed by transfer invokes `startLiveView`,
`pollLiveView`, `enumerateObjects`, and `stopLiveView` in that order on one open
session. The PCSS `enumerateObjects` action is therefore mode-neutral, and its
`0x1007` operation gate covers both `shooting/stills` and `image-transfer`; the
per-object transfer actions remain image-transfer scoped. No `DF01` mode flip
occurs on this connection. The FFI mirrors all three live-view action verbs;
spelling and casing other than exact lower-camel-case names fail action parsing.

`liveViewDelivery.simulationFixture` optionally selects a built-in frame set
for the simulator. The `jpeg1024x768` set loops two synthetic baseline JPEGs
with those dimensions. The wireless-tether connection selects this set for
`0x9018`. A supplied `--liveview-dir` takes precedence, including an empty
directory. Without either a directory or a fixture declaration, no frames are
loaded. The fixture selection has no effect on the request schedule.

#### 11.22c Simulated push-stream timing

A connection with `liveViewDelivery.kind: stream` can set
`liveViewDelivery.simulationTiming` to configure its simulator push socket.

```yaml
liveViewDelivery:
  kind: stream
  simulationTiming:
    frameIntervalMs: 16
    periodicPause:
      everyMs: 13000
      durationMs: 1200
```

Durations are positive integers in milliseconds. `periodicPause` is optional
and its duration must be shorter than its period. The first pause starts at
the first frame tick at or past the period after streaming begins on a socket.
Subsequent pauses use the same period from the start of the last pause.
Emission resumes on the next frame tick after the pause has elapsed. Frame
counters advance only for emitted frames. Streams without this configuration
use a 33 ms interval with no periodic pause. Poll timing is controlled by
the caller's requests. These settings are simulator parameters.

### 11.23 Semantic connection activities

Connection setup exposes a small, stable activity vocabulary alongside the raw
step stream. Activities let every consumer present coherent progress and seed a
reasonable initial elapsed-time expectation without interpreting GATT verbs,
step paths, or vendor-specific plan structure. They are descriptive metadata:
`defaultExpectedDurationMs` never changes executor deadlines, retries, or wire
behavior. Authored duration defaults are curated p75-like initial seeds: they
are deliberately conservative display estimates, not measured guarantees or a
contract to copy an unreliable reference application exactly.

Each activity descriptor contains a dot-delimited stable `id`, a positive
`version` (initially `1`), a `displayRole`, an optional non-empty `title`, a positive
`defaultExpectedDurationMs`, `interactionRequired`, an `optional` marker, and
exactly one binding:

```yaml
activities:
  - id: camera.link.connect
    version: 1
    displayRole: connecting
    title: Connecting over Bluetooth
    defaultExpectedDurationMs: 4000
    interactionRequired: false
    optional: false
    executorSpan: { sequence: steps, startStep: 0, endStepExclusive: 2 }
```

Consumers prefer `title` over `displayRole` copy for per-activity rows.
`displayRole` remains the connection headline and the fallback when `title` is
absent.

`optional` is presentation metadata only. It lets a consumer distinguish an
activity that is not applicable on a particular walk from one that is still
upcoming; it never alters executor branching or decides whether an activity
runs.

Manufacturer-index establishment plans use `executorSpan`. `sequence` is
`steps` or `postExitReadiness`; bounds are top-level step indices. Spans for
each non-empty sequence MUST be ordered, non-overlapping, in bounds, and cover
the complete sequence. A nested branch, retry body, await callback, or acquire
delegate inherits the activity of its containing top-level step. An empty
sequence needs no span. Authored activity-list order is execution order, so all
`postExitReadiness` spans in a declared establishment list MUST precede all
`steps` spans. Establishment activities cannot use host checkpoints.

Body-manifest connections may use a descriptive `hostCheckpoint`, but use
`hostEstablishment` whenever a consumer must execute a specific host-side gate:

```yaml
activities:
  - id: camera.network.associate
    version: 2
    displayRole: joiningNetwork
    defaultExpectedDurationMs: 12000
    interactionRequired: false
    hostEstablishment:
      networkIdentityExact: { expectedScope: ssid }
  - id: camera.session.open.ap
    version: 2
    displayRole: openingSession
    defaultExpectedDurationMs: 10000
    interactionRequired: false
    hostEstablishment:
      retainedSessionOpen: { socketRole: command }
```

`networkIdentityExact.expectedScope` names a runtime-scope key. The host reads
that value and passes only when its observed network identity equals it exactly;
missing, undisclosed, or mismatched identity is a failed gate. It does not
permit route equality as a substitute. On an indexed load, the selected
establishment must declare that key in `persist` or produce it from a
successful establishment step tree. Only outputs available after successful
establishment satisfy the gate: captures from `failureEvidence.steps` and
`retry.onFailure` are diagnostics of a failed path and do not qualify, while
nested success producers such as `bleAwaitUntil.onEach` and `retry.steps`
do. `retainedSessionOpen.socketRole` opens
the real protocol session and retains it as the endpoint-reachability proof; it
is not a TCP connect-and-close or other disposable preflight probe. The host
must execute typed host-establishment activities in declared order.

Host checkpoints remain presentation-only descriptions of work outside the
Rust BLE executor. Their names are unique within a connection, and the executor
never emits their events. Typed host-establishment activities are also
host-owned, but their action and parameters are part of the manifest contract.
Within a connection, exact-network gates cannot repeat the same expected scope
and retained-session gates cannot repeat the same socket role.
Activity ids are unique within a plan or connection. Repeated `(id, version)`
pairs across a loaded store MUST have identical role, title, expected duration,
interaction, optional metadata, and semantic binding. Executor span coordinates
are plan-local, so only the `executorSpan` binding kind participates in that
identity; host-checkpoint names and typed host-establishment actions and
parameters participate in full. Changing an activity boundary or meaning
requires a version bump. Rewording a `title` also requires a version bump:
title participates in identity, so two loaded copies of one `(id, version)`
may not carry different copy. Tuning only the display-duration seed does not;
consumers may replace that seed with their own learned value for the same
activity identity and version.

The initial display roles are `connecting`, `waitingForCamera`,
`confirmingPairing`, `preparingConnection`, `startingNetwork`, `joiningNetwork`,
and `openingSession`. The FFI preserves an unrecognized future token as
`Unknown { raw }`; consumers must not fail merely because a newer manifest adds
a role.

`establishment(...)` returns one merged list in execution order: the selected
plan's establishment spans in authored order, followed by the selected
connection's host activities in authored order. A mechanism-selected reconnect
plan has no connection host activities. `connectionEstablishment(...)` returns
the connection's host activities directly. Their order is the declared contract
because the host owns their execution.

The executor accepts a `ConnectionActivityObserver` alongside `StepObserver`.
It emits `Started`, `Retrying { retry }`, and exactly one terminal `Succeeded`,
`Failed { failure }`, or `Cancelled` event for each executor span it enters.
Every terminal carries a `ConnectionActivityTerminalSummary`. A
`ConnectionActivityRetry` contains the one-based total-attempt `ordinal`, the
local retry `limit`, and a typed `ConnectionActivityFailure`. The failure's
`context` is an ordered list of decoded values named by the retry step's
`failureContext`; retry mechanisms without a manifest context list expose an
empty list, never a raw diagnostic string.

`ordinal` resets for each retry primitive, while the terminal summary's
`retryCount` counts every replay across the complete activity. Its optional
`lastRetry` preserves the most recent retry snapshot, including through a later
successful attempt whose final scope has advanced. A failed terminal carries
the final failure separately from `lastRetry`, so an exhausted attempt cannot
overwrite the failure that authorized the preceding replay. Activity start
precedes the first raw step report, retry capture happens after `onFailure` and
predicate evaluation but before its event, delay, and next attempt, and a
terminal activity event follows the final raw terminal report. Tolerated step
failures do not end the activity. Dropping the executor future emits exactly one
`Cancelled` with the retries already consumed. `StepReport` carries the optional
activity id and version so raw diagnostics remain correlatable without
consumers reconstructing spans.

Firmware refinement replaces both the unwalked step tail and its relative
activity spans. The internal resolver keeps native index steps and descriptors;
the public `ReplaceTail` mirrors FFI steps plus relative replacement spans. The
walker splices both together, so a refined tail remains completely covered and
does not require an FFI-to-schema conversion. When the first replacement span
has the same id, version, and metadata as the activity containing
`acquireFirmware`, that activity continues across the splice with one lifecycle;
a different identity or version ends the current activity before the tail.

### 11.23a Socket binding availability

Socket bindings use a port scalar when the listener is immediately available.
An event or live-view binding MAY use a descriptor to declare that the camera
does not listen until a successful operation completes:

```yaml
bindings:
  command: 55740
  event:
    port: 55741
    availableAfter: { operation: "0x101c" }
  liveView:
    port: 55742
    availableAfter: { operation: "0x101c" }
```

`availableAfter.operation` names an operation in the manifest catalog. It is
valid only on event and live-view bindings. The simulator refuses TCP
connections on that port until the operation succeeds in the current session.
The declared condition takes precedence over the causal prefix inferred from
the connection's `openChannel` steps. A binding without `availableAfter` keeps
the inferred behavior.

`commandListenerVolatile: true` declares that closing the active command
transport may remove its listener. A caller cannot use an immediate redial as
generic recovery. A manifest-authored outer connection re-establishment may
create a new listener. The field defaults to `false`.

### 11.24 Rust-owned PTP entry execution

The `EntryStep` grammar is executed in Rust behind a foreign async
`PtpExecutorTransport`. This is the PTP counterpart to §9.3's BLE executor:
consumers supply raw framed command I/O, event-code-selective raw event I/O,
manifest-triggered auxiliary-channel open, transaction-id reservation,
command-session close/reopen, and a host
`sleep(ms)` clock. Event selection preserves unrelated queued frames for their
normal consumers; Rust still parses and verifies the selected frame. The engine resolves
the connection framing and owns step sequencing, response parsing, retry and
tolerance policy, scalar/collection capture, predicates, loops, and deadlines.
The host continues to own sockets, cached PTP/IP identity, OS network state,
connection establishment replay, and transition selection. `openChannel` keeps
listener availability causal: Rust calls the host only after preceding plan
steps succeed, so consumers do not infer readiness from a role, port, model, or
transport name.
Manifest load accepts `openChannel` only for a bound event or live-view role,
only as a top-level mode-entry or action step, and only after a strict
simulator-matchable wire step; consecutive channel opens share that boundary.

Mode entries and actions MAY carry `activities` using §11.23 descriptors with
`executorSpan.sequence: steps`. A non-empty executable sequence with activities
MUST be covered completely by ordered, non-overlapping, in-bounds top-level
spans. Re-establishment activities cover `exitSteps`; the remaining outer
lifecycle uses the connection/establishment activities already defined in
§11.23. `userInstruction` entries cannot declare executor spans. Current plans
without PTP activity metadata remain valid and emit no semantic activity
events; executors never infer display roles or duration seeds from verbs.

Every PTP transport call has a Rust-owned deadline raced against the host
clock. Ordinary steps also have a 60-second aggregate budget, preventing a
multi-phase or repeated verb from restarting the backstop indefinitely.
Wire-operation steps (`setProp`, `getProp`, `readEcho`, and `sendOp`) accept
an optional `timeoutMs` (`u32`, `> 0`) field that overrides the default
10,000 ms per-operation transport deadline for operations that may wait on
on-camera confirmation or slow mode transitions. Manifest load rejects
`timeoutMs: 0` and rejects `timeoutMs` on `awaitUntil`, `if`, `retry`, `loop`,
`openChannel`, `closeSession`, and `reopenSession`. When a leaf wire step
declares `timeoutMs`, its leaf step deadline is `timeoutMs` for `setProp` and
`getProp`, `2 * timeoutMs` for `readEcho` (read then write), and
`max(1, repeat) * timeoutMs` for `sendOp`. Whole-object streaming actions
(`run_streaming_action`) apply the step's `timeoutMs` as their per-I/O
deadline in place of the 10-second default. For composite steps (`if`,
`retry`, `loop`), when no nested step declares `timeoutMs` or `awaitUntil`,
the 60-second aggregate budget applies unchanged. When a composite step
contains an explicit `timeoutMs` or `awaitUntil`, `if` sums sequential step
budgets in each branch (taking the longer branch for `if`/`else`), `retry`
multiplies its attempt body budget by `maxAttempts` and adds
`(maxAttempts - 1) * retryDelayMs` plus any `fallback` budget, and `loop`
scales its body budget by the runtime iteration count, each with 60,000 ms as
a floor; an outer composite wrapping a budgeted `loop` defers to the loop and
inner step deadlines. Connection setup (`connect_timeout`),
`awaitUntil.timeoutMs`, and `retry` delay budgets remain separate.
`awaitUntil.timeoutMs` gates starting new poll iterations and `onEach` steps,
and bounds event waits and inter-poll sleeps; an already in-flight
command-channel poll or `onEach` step finishes under its own per-op or step
deadline so no command reply is orphaned. If that final in-flight reply
satisfies `until`, the step succeeds and runs captures; otherwise it fails with
a deadline error before further work. Enclosing composite budgets add headroom
for one in-flight poll or `onEach` step (`max(10_000 ms, max onEach step
budget)`) on poll-capable `awaitUntil` steps. The default 10-second per-call
backstop applies where the manifest has no explicit budget. When a deadline wins
a race or the caller cancels the exported future, the losing foreign future is
dropped, and an active semantic activity terminates exactly once as failed or
cancelled.

Standard PTP/IP data-out uses `StartData` followed by `EndData`; data-in must
finish with `EndData` and match the declared total length. Scalar property
reads always populate predicate scope even without a named capture. A
manifest-declared record-stream property instead populates its allowed member
observations, keeping composite polling generic and data-driven.

Only non-OK PTP responses participate in `tolerant` semantics. Retry replays
its nested sequence only for an exact declared response or a declared failure
class (§11.21); an unselected failure escapes immediately, and exhausted retry
may be tolerated only by the enclosing retry step, and only when the final
failure is a non-OK response. A transport/framing/malformed-capture failure is
always fatal, except that a manifest may select bounded replay of payload
*decode* failures via `whenFailureClasses: ["decode"]`. Completed collection elements are
never replayed after a later element fails because schema validation rejects a
loop beneath retry; per-element retries are nested inside the loop body.

The typed result preserves unsigned 64-bit and string scalar bindings, captured
collections, ordered data outputs, response parameters, transaction ids, and
the completed-step count. The shared `StepReport` carries optional PTP
operation/property/response/transaction fields and the declared tolerance in
addition to BLE's characteristic field. Composite reports identify the final
or failure-determining transaction, allowing consumers to retain raw
diagnostics without interpreting error strings.

### 11.25 PCSS discovery and establishment

`FamilyBlock.pcss` owns the manufacturer-family auto-discovery endpoint and
bounded search policy needed before a body manifest is selected. A
`pcssNotify` signature matches the parsed `CAMERANAME` and `SERVICE` fields and
suggests the model's PCSS connection. Recognition consumes typed fields, never
raw HTTP-like text.

PCSS known-address establishment is independently valid. It binds the callback
listener, sends `DISCOVERY` by unicast to the supplied camera address, validates
and acknowledges `NOTIFY`, and connects to the returned `DSC:DSCPORT`.
Auto-discovery performs one family-level subnet-broadcast search, recognizes the
callback, and uses its advertised endpoint directly. When the selected body
permits `recoverEndpointByUnicast`, an unavailable command endpoint or first Init
transport attempt authorizes one fresh unicast rendezvous to the validated
`DSC` (both after auto-discovery and after known-address establishment);
protocol rejection and malformed input do not. A saved or manually supplied
address never depends on broadcast support.

The executor validates the initiator GUID, friendly name, and complete Init
encoding before binding the callback listener or sending discovery. A successful
command Init response is the exact 68-byte PCSS `InitCommandAck`; a header-only
or standard-layout type-2 packet is malformed and terminal.

The Rust-owned executor performs sequencing, deadlines, rendezvous replay, and
InitFail classification behind `PcssExecutorTransport`; the foreign host owns
only UDP/TCP primitives and the wall clock. `next_callback` returns a typed
`PcssCallback` carrying the TCP peer IPv4 address and payload so Rust can
require peer = `DSC`; explicit unicast additionally requires both to equal the
requested address. When the selected body's knock contract declares a camera
name, both auto-discovery and explicit unicast reject a callback whose typed
`CAMERANAME` differs before acknowledging it or opening the command endpoint.
Any u32 InitFail reason may be retried only when selected by manifest policy
(`0x2019` is the current GFX100 II selection). Each retry reuses the active
command socket and the byte-identical Init request. Other reasons and exhausted
retries fail with a typed error. `DSC` and `DSCPORT` are authoritative runtime
values; a manifest command binding is a simulator/default bind, not an initiator
fallback.

`initRetries` is a closed policy: a non-zero `max` requires a non-zero
`backoffMs` and at least one unique hexadecimal `whenReasons` value fitting
u32. A zero `max` requires both companions to be empty or zero.

### 11.26 Canonical observation bundle

`camera-observation/v1` is the only accepted evidence-bundle discriminator. It
is an exact validation token, not a compatibility promise. A JSONL bundle begins
with exactly one `bundleHeader` and contains only the closed record kinds
`lifecycle`, `bleGatt`, `ptpTransaction`, `ptpEvent`, `httpExchange`,
`capability`, `actionInvocation`, and `pushFrame`. Unknown schemas, fields, and
kinds fail the bundle.

The header carries the stable run id; exact sanitized manufacturer, body
pseudonym, model and firmware; client artifact and platform; capture interfaces;
clock definitions and mappings; loss counters; redactions; tool versions; and
artifact length/SHA-256 metadata. Every record carries a stable record id,
unique ordinal, `(connection, mode, state)` context, physical context, artifact
ranges, and epistemic metadata. Correlation keys include connection instance,
session or endpoint set, and transaction id where applicable. PTP events are
separate records and are never folded into a response. They link to a transaction
only when the recorder knows that exact causal record; unmatched asynchronous
events remain explicitly unlinked.

Payloads use inline bytes only below the recorder's bound. Larger bodies carry
streamed length, a whole-payload SHA-256, and contiguous per-range SHA-256
metadata starting at offset zero. Optional artifact ranges are ordered, in
bounds, and consistent with their declared artifact. Hashes are lowercase
64-digit SHA-256 values. Clocks are explicitly named; cross-clock time claims
require a declared mapping.

Transaction `outcome` (`ok`, `nonOk`, `timeout`, `transportAbort`, or
`incomplete`), `evidenceBasis` (`descriptorOnly` or `writeProbe`),
`observedEffect` (`confirmed`, `ackNoEffect`, `protocolRefused`,
`destructiveClamp`, or `unknown`), and `readback` are independent. Readback is a
tagged `observed` value containing baseline, request, settling/deadline, observed
value/time/source, or `notObserved` with a reason. Validator rules reject
combinations that claim knowledge unsupported by the transaction and readback.

Validation accounts for every nonblank line with a stable diagnostic code.
Malformed JSON, missing or duplicate identities/ordinals, dangling links,
invalid clocks/hashes/ranges, incomplete PTP claims, loss/truncation that makes
an assertion unusable, conflicting facts, and incoherent result/effect/readback
block the complete bundle. No accepted subset proceeds to proposal generation.

Proposals preserve each observed `(connection, mode, state)` tuple atomically
and give every candidate a stable content hash. Every accepted input record is
linked to all candidates it supports or marked `evidenceOnly`. Input path,
input order, record order, wall-clock generation time, and host paths do not
affect proposal bytes. Apply recomputes candidate and proposal digests, then
requires a review bound to that digest with exactly one `accept`, `reject`, or
`defer` disposition per candidate. Only accepted assertions are applied; the
complete manifest is validated before atomic replacement.

A successful zero-parameter PTP transaction can annotate its camera-to-host
data phase with `propertyDescriptorListSelector`, the hex property code of the
selector in a counted descriptor list. The inline payload must round-trip
byte for byte through the descriptor-list codec. The generator proposes the observed records in order with their
selector value and camera identity. A digest-bound review selects at most one
snapshot for each selector value. Apply requires an existing executable
operation scoped to the observed connection and mode. An alternative capture
with the same selector value remains available for review.

Every capability record also carries `inventoryCompleteness`, independently
for the operation or property inventory named by its subject. Omission means
`partial`; existing bundles therefore remain partial. `complete` is an explicit
attestation that the inventory covers the exact header camera model, firmware,
and the record's `(connection, mode, state)` observation context. A positive
row in either form means only "advertised here," not "confirmed working here."
Absence from a partial inventory has no negative meaning. A `supported: false`
assertion is valid and reviewable only when its exact record declares
`inventoryCompleteness: complete`; a negative from a partial inventory is a
validation error. Completeness in one context never transfers to another.

A `pushFrame` record describes one complete frame that the host read from a
camera-initiated stream, such as a live-view socket. `connectionInstance` and
`stream` identify the stream. `sequence` is the zero-based position of the frame
among all complete frames the host read from that stream, and appears at most
once per stream in a run. `frameCounter` is the counter decoded from the
envelope, when the framing has one; it is recorded as sent and may skip or
repeat.

`hostRead.firstRead` is the time of the host read that returned the frame's
first byte. The optional `hostRead.lastRead` is the time of the read that
returned its final byte. Both name declared clocks, so the clock and its origin
stay explicit. A clock that differs from the record clock requires a declared
mapping, and `lastRead` cannot precede `firstRead` on the same clock. These
times describe reads at the client. They combine camera delivery, transport,
and client scheduling, and are not camera timestamps. Their resolution is the
named clock's unit; on a millisecond clock, frames read less than 1 ms apart can
share a value.

`envelope.framing` names the framing contract that parsed the packet. The
validator knows each accepted framing's fixed header length and rejects an
unknown framing; `fuji-liveview-v1` (the shared live-view framing) has an
18-byte header.
`envelope.declaredLength` is the whole packet length the envelope declares, and
`envelope.bodyOffset` is where the body begins. `envelope.header` is the
framing's fixed header, the first packet bytes, and must carry inline bytes, so
envelope fields with unknown meaning are preserved without interpretation.
`bodyOffset` cannot precede the end of the header. Bytes between the header and
`bodyOffset`, which a framing's offset adjustment can insert, are counted by
`bodyOffset` and described only by `envelope.gapSha256`, their SHA-256, which is
present exactly when that gap is nonempty. The header length must equal the framing's
header length. `body.payload` is nonempty, starts at `bodyOffset`, and ends at
`declaredLength`. `body.mediaType` names the
body format, and optional `body.image` records `width`, `height`, `precision`,
and `components` from structural checks, all nonzero. A body payload never
carries inline bytes: the record holds length, SHA-256, and structure, while
image bytes stay in separately retained artifacts. Public fixtures do not carry
raw camera images unless separately cleared. The generator validates
`pushFrame` records and links them as evidence only; it proposes no manifest
candidate from them.

### 11.27 Shared action identity and roles

Each connection action has one stable id, shared parameters, triggers, evidence,
and explicit role bindings. `initiator` contains runtime parameters, PTP steps,
and semantic activities. Optional `responder` contains runtime parameters and
one closed simulator mutation or replay primitive. Triggers are declarations;
neither role executes them implicitly. Movie recording uses the closed verbs
`startRecording` (`ActionVerb::StartRecording`) and `stopRecording`
(`ActionVerb::StopRecording`), which resolve to connection-specific recipes and
cross the FFI unchanged.

Initiator parameter declarations normalize to `{ name, kind, required }`.
Existing bare names remain valid shorthand for `{ name: <bare-name>, kind:
u64, required: true }`; the expanded form supports `u64` or `string` and may set
`required: false`. The deterministic catalog exposes the normalized form, with
`String` alongside its numeric parameter kinds. Optional means the caller may
omit the argument: absence is valid and does not synthesize a value.

Each supplied invocation value is an `ActionArgument`. Its serde/HTTP form is
untagged (a JSON unsigned number or JSON string, never a discriminator object)
and its UniFFI mirror is a closed enum with `U64` and `String` variants.
Resolution checks each value against the declared kind. Wrong types, like all
other invocation-shape failures, are rejected before transport I/O or simulator
mutation.

`setProp.value` is either an integer literal or a runtime-slot reference. A
runtime reference carries `ifMissing: error | skip`; `error` is the default.
`skip` is legal only when the slot names an optional initiator parameter. A
missing skipped value completes the step successfully with no transport I/O;
using `skip` for a required or undeclared parameter is a schema error. Present
values are validated against the target property's manifest type before I/O:
integer property types require a numeric argument, while `str` requires a
string. When that property declares `structuredText`, string validation also
enforces its delimiter, exact field count, and declared field kinds. Thus an
optional value can suppress a write, but can never weaken type or structured-
text validation when present.

An `awaitUntil` step may carry the enclosing `captures` field described in
§11.16. Only `propValue` is valid there, and it binds the final property reply
that satisfied a `poll` or an event source's `thenPoll`; it never causes an
additional `GetDevicePropValue`.

A `getProp` step targeting a `recordStream` property may capture one or more
numeric members from that reply:

```yaml
- getProp: "0xd212"
  captures:
    - bind: cameraFunctionMode
      as: recordMember
      member: "0xdf00"
```

`recordMember` is valid only on a `getProp` step whose target property declares
a `recordStream` payload. `bind` must be non-empty, `member` must be a valid
16-bit hex code declared in that payload's `members`, and the member's encoding
must be numeric (`fixed`, `signed`, or `signedZeroExtended`, never `ptpString`). `member` is forbidden
on all other capture sources, and non-`recordMember` captures are forbidden on
`recordStream` `getProp` steps. At runtime, executors decode the record stream
from that single reply, update observed member values, and look up `member`
directly in that reply's decoded records (never from previously observed state).
An absent, non-numeric, or negative member value is a decode failure. The FFI
mirrors this source as `CaptureSourceInfo::RecordMember { member: u16 }`.

A `getProp` `propValue` capture may declare a response-selected literal
fallback:

```yaml
captures:
  - bind: chunkSize
    as: propValue
    fallback:
      value: 0x00200000
      whenResponseCodes: ["0x200a"]
```

An OK response always decodes and binds the returned property value. A listed
non-OK response binds the authored literal and completes the step. When one
step has multiple captures, every capture must select that response before any
fallback is bound. An unlisted response remains terminal. Transport and decode
failures remain terminal. The fallback is valid only on a strict `getProp`
`propValue` capture. Its response list must be non-empty, contain valid non-OK
PTP response codes, and contain no duplicates. The executor never reads a
property catalog `initialValue` for this purpose. The FFI mirrors the literal
and parsed response-code list on `CaptureInfo`.

A deterministic catalog exposes catalog revision, action id, connection, mode,
supported roles, exact parameter declarations, triggers, and availability. An
invocation carries the revision, id, role, mode, and an ordered parameter map.
Unknown action or connection, wrong mode or role, stale revision, duplicate,
missing, or extra parameters fail before transport I/O or simulator mutation.
Rust's PTP entry point is explicitly initiator execution. FFI conversion of an
action step, activity, or trigger is fallible and all-or-error; it never uses
`filter_map` to discard an unrepresentable member.

The initial responder proof binds wireless-tether `shutter` to enqueue the
explicitly requested `objectCount`. The parameter defaults to one and is bounded
by that action's declared `objectsAvailable` range. This is a role binding, not
general simulator state injection.

For the PCSS action covered by #340, `0xD395` is optional independently on each
attempt. When absent, its `setProp` uses `ifMissing: skip` and performs no I/O;
when present, the property's `structuredText` contract requires exactly three
signed decimal fields. `0xD209` remains the polled terminal result, and the
action captures the final satisfying value directly from `awaitUntil` for the
caller. The corresponding responder proof uses `PropertyTransition` for
`0xD209`, so the terminal result is invocation-scoped rather than an
unconditional effect of the shared operation.

### 11.28 Observation and operator HTTP surfaces

The initiator transport and simulator command path write the same canonical
observation records. The simulator exposes `GET /actions`,
`POST /actions/{id}`, and cursor-based
`GET /observations?after=<cursor>`. `camera-sim-service` persists its bundle to
`<media-root>/.ptpsim/observations-<file-id>.jsonl`, where `<file-id>` is
`--instance-id` with any character outside ASCII alphanumerics, `-`, and `_`
replaced by `_`. `ObservationRecorder::open` validates existing records and
appends across restarts rather than truncating, failing closed on a partial or
mismatched bundle. Observation cursors survive ordinary service restart when
the configured log is reused, and consumers reading the file or querying
`GET /observations` without `after` see earlier sessions that shared the same
`--media-root` and `--instance-id`. The media scanner skips the reserved
`.ptpsim/` directory (case-insensitively) and rejects links into it, so
observation logs are never served as camera media. `/trace` remains a bounded
human operator projection and explicitly reports dropped events, truncated
fields, and its current cursor.

The TUI fetches and proxies the simulator catalog. Local phase patches and quit
are named under reserved `operator:*` ids and use `/operator/actions/{id}`;
they never appear as manifest actions.

### 11.29 USB connections and establishment plans

USB adds two connection `kind` values and a USB step vocabulary for their
establishment plans (#342). Both kinds carry PTP over USB. They differ in
who owns the session, the framing, and the transaction ids.

- `usb` (raw). The initiator owns the device handle, the interface claim,
  the bulk OUT/IN and interrupt IN endpoints, the PTP session, and
  transaction ids. PTP containers ride the bulk endpoints with USB/PIMA
  framing; events ride the interrupt IN endpoint.
- `usb-passthrough`. A platform daemon owns the device, framing, session,
  and transaction ids. The host speaks typed PTP transactions and never
  handles raw containers. Establishment attaches to the session the daemon
  already opened: no interface claim, no `OpenSession`.

Both kinds remain ordinary `connections.<id>` entries. Platform
availability stays data-driven through `connections(platform)`; modes,
actions, and mode entries are declared per connection exactly as on the
existing kinds. A `platforms:` list gates a connection per host OS against
the closed token set `ios|macos|android|linux`; the loader rejects an
unknown token with an error naming the token and the connection.

USB attachment recognition uses typed connection discovery data (#462):

```yaml
discovery:
  mechanism: usb
  announces: attachment
  platforms: [ios, macos]
  vid: 0x04cb
  # pid: 0x1234  # optional, only when descriptor evidence establishes it
```

`discovery.mechanism` is a lowercase kebab-case token. Whitespace is invalid.
`discovery.platforms` controls automatic recognition and must be a subset of
the connection's `platforms` list. USB discovery requires at least one entry.
The list may be narrower than connection availability. macOS can therefore
expose raw `usb` for an explicit adapter while its ImageCapture attachment
selects `usb-passthrough`.

`vid` is required and nonzero for `mechanism: usb`. `pid` is optional and
nonzero when declared. An absent PID is a vendor-level candidate, not durable
camera identity. The consumer runs the manifest `readDeviceInfo` action over
the selected transport, parses the result with `parse_device_info`, and calls
`confirm_device_info(model, deviceInfo)`. The engine normalizes and compares
the parsed manufacturer and model to the selected body's manifest identity.
A mismatch fails confirmation.

**Connection trait fields.** Two per-connection trait fields in the #81
pattern (declarative data the consumer selects behavior from, never an
`id` branch):

```yaml
connections:
  usbTether:
    kind: usb
    establishment: usb-claim-session
    session: { ownership: initiatorOwned }
    events: { delivery: reliable }
```

- `session.ownership` is `initiatorOwned` (the executor opens and owns the
  PTP session) or `daemonAttached` (a platform daemon owns the session; the
  executor attaches and sends no session-management operations). A `usb`
  connection is `initiatorOwned`; a `usb-passthrough` connection is
  `daemonAttached`. The trait field, not the `kind` string, selects
  executor behavior.
- `events.delivery` is `reliable` (every pushed event is delivered; the
  current event-socket semantics of §11.16.1), `bestEffort` (pushed events
  exist but any single event may be lost), or `none` (the connection has no
  event channel). The `thenPoll` requirement scopes to the `EntryStep`
  `awaitUntil` grammar: on a `bestEffort` connection every event-source
  `awaitUntil` MUST declare `thenPoll` so a missed event reconciles by
  polling (§11.16.1); the loader rejects an event-source await without
  `thenPoll` on such a connection. `none` forbids event-source awaits on
  the connection outright, and the loader also rejects a `none` connection
  whose USB establishment plan awaits interrupt frames.

**Family `usb` block.** `families.<fam>.usb` owns the family-level USB
facts, parallel to `ble` (§11.4) and `pcss` (§11.25):

```yaml
families:
  fuji:
    usb:
      interfaces:
        stillImage: { class: 6, subclass: 1, protocol: 1 }
        vendor: { class: 255, subclass: 255, protocol: 0 }
      establishments:
        usb-claim-session:
          mechanism: usb-claim-session
          steps:
            - usbClaim: { interface: stillImage }
            - usbBulkOut: { data: { captured: openSessionContainer } }
            - usbBulkIn: { maxLength: 512, encoding: bytes-raw, captureAs: openSessionResponse }
```

- `interfaces` maps a symbolic interface name to its USB
  class/subclass/protocol triple (each a u8). `usbClaim` references the
  symbolic name; the FFI resolves it to the triple at index-build time,
  exactly like §11.3 GATT-name resolution. The Step variant returned over
  the uniffi boundary carries the resolved triple, not the name. A step
  naming an undeclared interface is a load-time error.
- `establishments` are named plans keyed by mechanism. A connection's
  `establishment:` field selects one. The plans reuse the §11
  `EstablishmentBlock` shape (`params`, `persist`, `activities`,
  `postExitReadiness`, `steps`).

**USB verbs.** One-entry YAML mappings carrying the usual `StepOptions`,
mirroring the BLE verb design (§11.4, §11.4a):

- `usbClaim: { interface: <symbolic name> }`: claim the resolved interface
  on the bound device. Valid only in a raw `usb` establishment; a
  `daemonAttached` connection has no interface to claim.
- `usbBulkOut: { data: <StepValue> }`: resolve `data` per §11.1 and write
  the bytes to the bulk OUT endpoint. The §11.13 write pipeline applies
  (resolve → encoding decode → transform chain → wire bytes).
- `usbBulkIn: { maxLength: <u32>, encoding: <Encoding>, captureAs: <slot>, transform?: [...] }`:
  read up to `maxLength` bytes from the bulk IN endpoint, then run the
  §11.13 capture pipeline (transform chain → encoding decode → scope
  string) and bind the result under `captureAs`. One step reads one bulk
  IN transfer. Each PTP-over-USB phase is its own transfer, so a data-in
  operation such as GetDeviceInfo takes two `usbBulkIn` steps: the data
  container, then the response container. A plan that skips the response
  read leaves it queued, and the next transaction reads it as its own reply.
- `usbAwaitInterrupt: { encoding: <Encoding>, captureAs: <slot>, transform?: [...], timeoutMs?: <u32> }`:
  await one interrupt IN event frame and capture it with the same pipeline
  as `usbBulkIn`. A strict wait verb: a miss fails the step after its
  budget. The budget is `timeoutMs`; absent, the executor's 10-second
  single-call backstop applies, so plans authored before the field existed
  are unaffected. The `events.delivery` `thenPoll` rule does not govern it
  (that rule scopes to the `EntryStep` `awaitUntil` grammar), but a
  connection declaring `events.delivery: none` has no event channel, so the
  loader rejects its establishment plan when the plan awaits an interrupt
  frame.

The connection trait describes camera capability. Simulator delivery faults are
runtime controls and do not change it. Runtime event-delivery fault controls
(such as batching or dropping pushed events) are not yet implemented in
`camera-sim-service`; the service currently forwards every event immediately.

USB verbs are valid only inside `families.<fam>.usb.establishments` plans;
the loader rejects them anywhere else. BLE verbs keep their existing
scoping. A `usb-passthrough` connection runs no USB verbs: its mode entries
and actions execute the existing `EntryStep` transaction grammar over
`PtpTransactionTransport` instead.

`acquireFirmware.from` is source-scoped with its enclosing establishment.
Raw USB plans accept `userPrompt`; they reject the BLE-derived `bleRead` and
`bleAdvert` sources.

**Raw executor transport.** `UsbExecutorTransport` is the foreign
(`with_foreign`) async trait a host implements for raw `usb`
establishments, the USB counterpart to §9.3's BLE executor. It is raw I/O
only. Rust owns step sequencing, capture/transform/encoding evaluation,
retry and tolerance policy, and deadlines.

| method | contract |
|---|---|
| `claim_interface(class: u8, subclass: u8, protocol: u8)` | claim the interface matching the resolved triple |
| `bulk_out(data: Vec<u8>)` | write one bulk OUT transfer |
| `bulk_in(max_length: u32) -> Vec<u8>` | read one bulk IN transfer of at most `max_length` bytes |
| `next_interrupt_event() -> Vec<u8>` | await one interrupt IN event frame; may pend indefinitely, the executor owns every deadline |
| `release_and_close()` | release the claimed interface and close the device handle |
| `sleep(ms: u32)` | the host wall clock |

Every method is fallible with `UsbTransportError`:

| variant | raised when |
|---|---|
| `NotConnected` | no matching device is attached |
| `DeviceGone` | the device detached mid-operation |
| `Stall` | an endpoint answered STALL |
| `Timeout` | a transfer exceeded its deadline |
| `NotAuthorized` | the platform denied USB access |
| `ClaimFailed { owner }` | another driver holds the interface; `owner` names it when the platform reports one |
| `OpenFailed` | the device could not be opened |
| `Failed` | any remaining failure |

Deadlines are executor-owned: the executor races each pending transport
call against `sleep`, the same contract as the BLE trait. A lost or
cancelled race drops the foreign future, so every method must be
cancellation-safe. Failure cleanup races `release_and_close` against the same
10-second per-call backstop and preserves the original step failure if cleanup
fails or times out.

**Transaction transport.** `PtpTransactionTransport` is the foreign async
trait a host implements for `daemonAttached` connections. The daemon owns
framing and session state, so the seam is typed transactions, not byte
frames.

| method | contract |
|---|---|
| `execute(opcode: u16, params: Vec<u32>, data_out: Option<Vec<u8>>, timeout_ms: u32) -> PtpTransactionResult` | run one typed PTP transaction; `PtpTransactionResult` carries `response_code`, response `params`, and optional `data_in`; the daemon enforces the per-call `timeout_ms` |
| `read_partial_object(handle: u32, offset: u64, length: u32, timeout_ms: u32) -> Vec<u8>` | read one object range |
| `next_event(event_code: u16) -> PtpTransactionEvent` | return the next event matching `event_code` as `{ event_code, params }`; code-selective, the host retains unrelated events for their normal consumers, the same contract as `PtpExecutorTransport::next_event_frame` (§11.24) |
| `shutdown()` | detach from the daemon session (named `shutdown`: a `close` method clashes with `AutoCloseable.close()` in the Kotlin bindings) |
| `sleep(ms: u32)` | the host wall clock |

Every method is fallible with `PtpTransactionError` (`NotConnected`,
`DeviceGone`, `Stall`, `Timeout`, `NotAuthorized`, `Failed`), the
`UsbTransportError` vocabulary minus the claim/open variants the daemon
owns. The executor supplies `timeout_ms` from the wire-operation step's manifest
`timeoutMs` override (`10_000 ms` default when absent; §11.24 rules apply)
and races the call against the same deadline. Connection setup
(`connect_timeout`), `awaitUntil.timeoutMs`, `retry` delay budgets, and the
step aggregate (leaf scaled `timeoutMs` or composite budget under §11.24)
remain separate executor-owned budgets raced against `sleep`.

**Executor entry points.**

| call | walks |
|---|---|
| `run_usb_establishment` | a raw `usb` establishment plan over `UsbExecutorTransport` |
| `run_mode_entry_txn` | a mode entry's `EntryStep` grammar over `PtpTransactionTransport` |
| `run_initiator_action_txn` | one action's initiator binding over `PtpTransactionTransport` |
| `run_initiator_action_txn_to_sink` | the same initiator walk over `PtpTransactionTransport`, streaming each completed data output to `PtpDataOutputSink` |

The transaction entry points run the same grammar, retry, tolerance,
capture, predicate, loop, and deadline semantics as their frame-based
counterparts (§11.24); only the transport seam differs. The existing
frame-based entry points are unchanged.

The GFX100 II pass-through row exposes `readDeviceInfo` and image-transfer
actions over typed transactions. Its image-transfer entry sends no PTP
transactions. Standard `GetObjectHandles` is the authoritative enumeration
path, and its returned handle order is preserved. The row uses no ImageCapture
catalog or download APIs. It does not claim USB live view.

### 11.29a Value dispositions (#464, #465)

Some bodies expose a property that has no current value in certain modes or
when a physical control owns it. The simulator must present absence instead of
a zero default. Other properties and operations acknowledge a write with OK but
leave state unchanged or suppress their normal side effects. These are modeled
as declarative dispositions.

A `dispositions` entry carries a closed `disposition` kind, optional
`connections` and `modes` filters (empty = all), an optional `when`
predicate over observed property values, and optional `evidence` ids. Empty
disposition list = default behavior. All
scopes are intersected: the disposition applies only when connection matches,
mode prefix-matches (so `shooting/stills` covers `shooting/stills/manual`),
and the predicate holds.

`evidence` defaults to an empty list and is omitted when empty during
serialization. It records provenance for the behavioral claim and is exposed
on the property and operation FFI disposition records. It does not affect
scope matching.

`CameraManifest::validate` reports non-fatal warnings for unknown connection
ids, mode scopes that match no declared mode, malformed or undeclared property
codes in any `when` leaf, and undefined evidence ids. Mode scopes match an
exact declared path or its descendants at a `/` boundary. A parent scope is
valid even if only its descendants are declared. Property references are
compared as numeric codes, so hexadecimal letter case does not matter. Each
warning identifies the owning property or operation and disposition index.

```yaml
properties:
  "0x5010":
    name: exposureBias
    type: i16
    dispositions:
      - disposition: valueless
        when: { prop: "0x500e", eq: 1 }   # M, dial owns it
  "0x500a":
    name: focusMode
    type: u16
    dispositions:
      - disposition: silentRefusal       # latched at session start, writes ACK unchanged
operations:
  "0x9026":
    name: afLock
    dispositions:
      - disposition: silentRefusal
        when: { prop: "0x500a", eq: 1 }  # MF never emits 0xC005
```

The `modes` filter is matched against the *detected* mode only. Before the
simulator has detected one, a disposition that names modes does not apply: the
same predetect split operation availability uses (§11.18). Absence or refusal
scoped to a persona the session hasn't entered would be invented behavior, not
observed behavior. A disposition with no `modes` still applies before detection.

`valueless` means the property has no current value in that scope. The engine
returns `DevicePropNotSupported` for `GetDevicePropValue`, `GetDevicePropDesc`,
and `SetDevicePropValue`, omits the code from `GetDeviceInfo`, and omits the
member from the `0xD212` record stream. A write is refused rather than silently
swallowed: there is no value there to change. An unsatisfied `requiresGate`
outranks the disposition on both reads. The camera answers with silence,
having never reached the point of refusing.

`silentRefusal` on a property means `SetDevicePropValue` returns OK without
changing stored state. On an operation it means the operation returns OK but
suppresses its declared `effects`, `emits`, and handler side effects
(property-step), for standard and vendor operations alike. The decision is taken
once per request, before any effect runs, so an operation whose effect writes the
property its own `when` predicate reads is either wholly applied or wholly
suppressed, never half.

`descriptorUnsupported` on a property means `GetDevicePropDesc` (`0x1014`)
returns `DevicePropNotSupported` (`0x200a`) in that scope. Direct
`GetDevicePropValue`, `SetDevicePropValue`, `GetDeviceInfo`, and record-stream
membership remain unaffected.

`descriptorEmptyPayload` on a property means `GetDevicePropDesc` (`0x1014`)
returns `OK` (`0x2001`) with a 0-byte data phase instead of a parseable
`DevicePropDesc` dataset in that scope. Direct `GetDevicePropValue`,
`SetDevicePropValue`, `GetDeviceInfo`, and record-stream membership remain
unaffected. FFI consumers that inspect `PropertyInfo.dispositions` directly
should treat both `descriptorUnsupported` and `descriptorEmptyPayload` as
signaling no usable direct descriptor and skip direct `GetDevicePropDesc`,
obtaining descriptors from another declared source when available (such as
`0x902B` for `0xD240`). When multiple descriptor dispositions
(`descriptorUnsupported` or `descriptorEmptyPayload`) match the same scope,
the first matching entry in declaration order applies.

`directReadRefused` on a property requires a `responseCode` field carrying a
valid non-OK PTP response code (standard `0x2000..=0x2FFF` or vendor
`0xA000..=0xAFFF`, excluding `0x2001`). In that scope, direct
`GetDevicePropValue` (`0x1015`) returns that response code, while
`SetDevicePropValue`, `GetDeviceInfo`, and record-stream membership remain
unaffected.

`directWriteRefused` on a property requires the same non-OK `responseCode`
field. In that scope, direct `SetDevicePropValue` (`0x1016`) returns that
response code without mutating stored state or decoding the payload, while
`GetDevicePropValue`, `GetDevicePropDesc`, `GetDeviceInfo`, and record-stream
membership remain unaffected. When multiple `directReadRefused` or
`directWriteRefused` dispositions match the same scope, the first matching
entry in declaration order applies.

`responseCode` is forbidden on all property disposition kinds other than
`directReadRefused` and `directWriteRefused`. On reads, unsatisfied
`requiresGate`, active queue-scoped computed values, and `valueless`
dispositions take precedence over `directReadRefused`, `descriptorUnsupported`,
and `descriptorEmptyPayload`. On writes, `valueless` takes precedence over
`directWriteRefused`, which takes precedence over generic `access` refusal
(`AccessDenied` for non-`readWrite` properties), payload decoding, and
`silentRefusal`.

Property and operation dispositions are exposed through
`PropertyInfo.dispositions` (with `response_code: Option<u16>`) and
`OperationInfo.dispositions` respectively. The kinds are closed sets and an
unknown value is a load error. A disposition whose `when` predicate or
`responseCode` fails to cross the FFI is dropped whole rather than surfaced with
`when: null`, which would read as unconditional.

### 11.30 Media reported-size sentinel (#356)

`media.objectInfoSizeSentinel` is an optional unsigned integer. It names the
value a body reports in the 32-bit `ObjectInfo.ObjectCompressedSize` field when
the object is too large to fit, typically `0xffffffff`. A consumer that reads
this value treats the reported size as unknown and takes the real size from
another source, such as the transfer itself. It is not a transfer limit: the
object can still be downloaded. The FFI exposes it as
`ConfigStore.object_info_size_sentinel()`, which returns `None` when the body
declares no sentinel.

```yaml
media:
  objectInfoSizeSentinel: 0xffffffff
```

The former key `wirelessTransferCeiling` is retired. A manifest that still uses
it no longer sets the sentinel; the key is kept as an unrecognized `media`
entry.

### 11.31 Wi-Fi handoff policy (#486)

A BLE establishment plan that launches the camera's Wi-Fi access point leaves
the network credentials in runtime scope (for Fuji, `ssid` and `passphrase`).
The consumer then joins that network and opens the PTP/IP session. This step is
called the handoff. ptpsim does not run it; the consumer does, with the
platform's Wi-Fi API. The optional `wifiHandoff` block on the plan carries the
handoff timing and retry values whose right value depends on the camera or the
launch mechanism.

```yaml
ble-establish-wifi-ap:
  mechanism: ble-establish-wifi-ap
  steps: [...]
  wifiHandoff:
    maxAttempts: 2
    retryDelayMs: 2000
    join:
      settleMs: 4000
      associationTimeoutMs: 20000
    sessionOpen:
      settleMs: 3000
      maxAttempts: 2
      retryDelayMs: 2000
```

| Field | Rule | Meaning |
|---|---|---|
| `maxAttempts` | greater than zero | Handoff attempts, counting the first. One attempt is one join followed by one session-open sequence. |
| `retryDelayMs` | zero or more | Wait before each handoff retry, once the retry checks pass. |
| `join.settleMs` | zero or more | Wait before the first join request of a fresh launch. |
| `join.associationTimeoutMs` | greater than zero | Upper bound on confirming, after the join request resolves, that the phone is on the returned network. |
| `sessionOpen.settleMs` | zero or more | Wait before the first session open of a fresh launch. |
| `sessionOpen.maxAttempts` | greater than zero | Session opens within one handoff attempt, counting the first. |
| `sessionOpen.retryDelayMs` | zero or more | Wait before each session-open retry within one handoff attempt. |

Every field in the table is required and takes an unsigned 32-bit integer.
Fields ending in `Ms` are in milliseconds. Other fields are counts. An unknown
field is a load error.
Validation errors name the field, for example
`models.<id>.establishments.<mechanism>.wifiHandoff.join.associationTimeoutMs`.
The block is optional. A plan without it declares no policy, and the consumer
applies its own defaults. The block is meaningful only on a plan that leaves a
network for the consumer to join, such as a plan that launches the camera's
access point and reads its credentials. Pairing, wake, and reconnect plans
should not carry it. The loader does not enforce this on BLE plans, because
the schema has no generic marker for a plan that returns a network. A USB
establishment plan (§11.29) cannot carry the block; that is a load error.
`EstablishmentBlock` itself rejects unknown keys, so a misspelled
`wifiHandoff` fails at load instead of being ignored.

`join.expiry` is optional. Author the plan's steps so the walk completes only
after the camera reports that its access point is up. Load-time validation
checks only the observation fields. The block declares a GATT characteristic
to read on the same BLE link during the Wi-Fi join window.
The first read occurs when the consumer starts observing. Subsequent reads
wait `intervalMs` after each read, and the exact `value` payload signals that
the camera has stopped waiting for a Wi-Fi client.

```yaml
join:
  settleMs: 4000
  associationTimeoutMs: 20000
  expiry: { gatt: apState, value: "0000", intervalMs: 1000 }
```

`gatt` accepts a symbolic name or a UUID (§11.3). `value` is a nonempty
hexadecimal byte string. `intervalMs` is an unsigned 32-bit integer greater
than zero. All three fields are required when the block is present.

The executor reads current state so indications queued before launch cannot
signal expiry. Expiry ends the join for this launch. A BLE failure leaves the
AP state unknown. The consumer owns the join window and cancels observation
after association, when the handoff ends, or before another plan uses the
same transport. A cached-credential rejoin has no observer from a fresh walk.

**Fresh launch.** A fresh launch is a handoff in which the consumer walked this
plan's `steps` and the walk completed. A handoff that joins with credentials
kept from an earlier launch is not a fresh launch. Examples are rejoining an
access point still held from a previous handoff, or joining for a
camera-initiated transfer with cached credentials. A handoff that is not a
fresh launch skips both settles. The shipped iOS consumer runs such a handoff
as a single attempt.

**Clock origins.**

- `join.settleMs` starts when the walk of `steps` completes, which is when the
  last step returns. It covers the camera reporting its access point as
  launched before the radio is beaconing.
- `join.associationTimeoutMs` starts when the join request resolves, and
  restarts with each attempt's new join request. It is an upper bound. A
  consumer may apply a shorter bound of its own in a later handoff that
  follows a wrong-network failure (a handoff whose phone joined a different
  network). That shorter value is consumer policy and is not carried in the
  manifest.
- `sessionOpen.settleMs` starts when association is confirmed in the first
  attempt. It covers the PTP/IP responder starting after the network is up.
- `sessionOpen.retryDelayMs` starts when the previous session open fails.
- `retryDelayMs` starts when the retry checks below pass, including the
  network check made after the failure. It is applied only when a retry will
  happen, so it is skipped when a check fails or the handoff has already
  ended.

**One handoff, step by step.**

1. On a fresh launch, wait `join.settleMs`.
2. Issue one join request for the returned network.
3. Confirm that the phone is on the returned network within
   `join.associationTimeoutMs`.
4. On the first attempt of a fresh launch, wait `sessionOpen.settleMs`.
5. Open the session on a new socket. If it fails, wait
   `sessionOpen.retryDelayMs` and try again on another new socket, up to
   `sessionOpen.maxAttempts` opens in total. Any session-open failure is retried
   within this sequence.
6. The handoff succeeds when a session opens. Otherwise the attempt fails.

A failed attempt is retried, up to `maxAttempts` attempts in total, only when
all of these hold:

- The failure was a join or association failure (steps 2 and 3), or the last
  session open of step 5 failed before the socket connected or could send.
  A failure after the socket connected (the camera rejected or did not answer
  the session handshake) is not retried, because the camera was reached and
  rejoining cannot change its answer.
- The failure is not a terminal join outcome: the user declined the join, the
  platform's join confirmation prompt expired, or the platform reported that
  another join request was already pending.
- The join did not resolve onto a confirmed different network. A confirmed
  wrong-network observation is never retried.
- A network check made after the failure shows the phone on the returned
  network, matched exactly by name.
- The handoff has not been cancelled or replaced by a newer connection
  attempt.

When every check passes, the consumer waits `retryDelayMs`. After the wait it
checks again that the handoff has not been cancelled or replaced, then runs
steps 2 to 6 again. It does not reapply either settle. The association bound
and the session-open count start fresh for each attempt. No time limit spans
attempts; the attempt counts and the per-step bounds bound the total.

**Consumer policy kept out of the manifest.** Values that depend on the
phone's operating system rather than the camera stay in the consumer: how long
to wait for a join confirmation prompt, how often to check association, and how
long to wait before treating association as complete when the platform does not
disclose the joined network's name. That last rule never applies to a
connection that requires `networkIdentityExact` (§11.23).

**Per-body values.** A body that needs different values adds a family layer
after the shared family in its `inherits` list and overrides only the fields
that differ (§11.9). Scalars from the later layer win; the rest of the block is
kept.

**FFI.** `EstablishmentPlan.wifi_handoff: Option<WifiHandoffPolicy>` mirrors
the block, with nested `WifiJoinPolicy` (`settle_ms`, `association_timeout_ms`)
and `SessionOpenPolicy` (`settle_ms`, `max_attempts`, `retry_delay_ms`)
records. The field is the last one in the record and defaults to nil (Swift)
or null (Kotlin) in generated initializers.

### 11.32 Simulator states (#164, #352)

A simulator state is a named physical condition of one camera body, such as an
empty memory card slot. While a state is active, the simulator answers the
operations the state lists with the PTP response code the state declares.
States are simulator data. They are not exported through the FFI, and
consumers do not read them.

A state exists only as an evidence-backed manifest entry. The control surface
can switch a declared state on or off. It cannot supply a response the
manifest does not declare. Test-only response injection uses the separate
fault registry described in `DESIGN.md`.

```yaml
evidence:
  docEmptySlot: { kind: doc, path: "evidence/IMAGE_IMPORT_EMPTY_SLOT_20260718.md" }
states:
  memoryCardSlot1Empty:
    summary: >-
      Memory card slot 1 holds no card and slot 2 holds one. Image import
      0x9050 answers 0x2019 on every attempt. Nothing else is modeled.
    responses:
      - { operation: "0x9050", response: "0x2019", connections: [app], modes: [image-transfer] }
    evidence: [docEmptySlot]
```

**Fields.** `states` maps a state name to its declaration. `summary` describes
the observed configuration and says what is not modeled. `responses` lists one
or more overrides. Each override names an `operation`, the `response` to
answer with, and optional `connections` and `modes` filters. `evidence` lists
the evidence ids behind the state. Unknown fields are load errors.

**Load-time contract errors.** The manifest fails to load when:

- a state has an empty `summary`, `responses`, or `evidence`;
- an `operation` is not a hexadecimal code declared under `operations`;
- a `response` is not a PTP response code (standard `0x2000` to `0x2FFF`, or
  vendor `0xA000` to `0xAFFF`), or is `0x2001` (OK);
- a `connections` entry names no declared connection, or a `modes` entry
  matches no declared mode (exactly or as an ancestor at a `/` boundary);
- the simulator's dispatcher would refuse the operation on every declared
  connection and mode in the response's scope, so the response could never be
  reached. The check uses the same availability rule as the dispatcher
  (`CameraManifest::dispatch_availability`). A `requires` predicate depends on
  runtime values and is not part of this check;
- two response entries for the same operation have overlapping scopes, in one
  state or in two different states.

Two scopes overlap when their connection lists share a connection (an empty
list covers every connection) and their mode lists share a mode or an
ancestor and descendant (an empty list covers every mode). Because overlaps
are rejected, at most one active state can answer any request, and the result
never depends on which states are active together.

**Lints.** `CameraManifest::validate` warns about an undefined evidence id,
naming the state.

**Scope matching.** Filters follow the value-disposition rules: an empty
`connections` or `modes` list means all, and a mode scope matches the declared
path and its descendants. `modes` is matched against the detected mode only.
Before the simulator has detected a mode, an override that names modes does
not apply. Sibling modes are separate scopes: `shooting/stills` does not cover
`shooting/video`, and `shooting` covers both. A connection-scoped detection
(§11.34) can therefore move a session out of a response's mode scope.

**Precedence.** These replies outrank a state response, in order: an installed
fault, the missing-session refusal (`0x2003`), the silence of an unsatisfied
`requiresGate`, the shutter-busy reply, camera-initiated queue routing, and
catalog availability. An operation outside its declared connections or modes
therefore still answers `0x2005`. A state response outranks a `silentRefusal`
disposition and every handler.

**Dispatch availability.** The dispatcher never applies the catalog to
`GetDeviceInfo`, `OpenSession`, or `CloseSession`. The property-access
operations (`GetDevicePropDesc`, `GetDevicePropValue`, `SetDevicePropValue`)
ignore the catalog's mode axis, because properties are scoped one by one. A
state response on a property-access operation can still name `modes`; it then
applies only while one of those modes is detected.

**Session operations.** A state may answer a session operation. The engine
lets `OpenSession` and `GetDeviceInfo` through without an open session, so a
state response on either applies before any session exists. For
`OpenSession` it also comes before the refusal of a second open (`0x201E`).
`CloseSession` without a session still answers `0x2003` first. A state that
answers `OpenSession` with an error leaves the simulator unable to open a
session until the control surface leaves the state.

**Side effects.** A state response is a failure reply with no parameters and no
data phase. The operation runs no handler, applies no `effects`, queues no
`emits`, and does not start or advance a sequence gate.

**Lifetime.** An active state is a physical camera condition. It survives
`CloseSession`, a new `OpenSession`, transport loss, and mode changes. Only the
control surface enters or leaves it.

**Entering and leaving.** The state overlay's `states` field maps a declared
state name to `true` (enter) or `false` (leave). The same field works in
`PATCH /state`, in a `--startup-state` file, and in
`camera-simctl state patch --overlay`. An unknown name rejects the whole
overlay, changes nothing, and the error lists the declared state names.
`GET /state` reports the active state names, sorted, under `states`.

**Not modeled yet.** A state has no `when` predicate, property values, events,
entry trigger, or automatic clearing.

**What the consumer sees.** A state never reaches the consumer directly. An
action that can meet the state's response declares a failure condition for it
(§11.33), and the executor reports a matching failure with that condition.

### 11.33 Action failure conditions (#352)

An action initiator may declare `failureConditions`. Each rule classifies a
PTP response failure that ends the action, so the consumer can show specific,
cautious guidance instead of a raw response code. A rule changes only how the
final failure is reported. It never changes which failures a `retry` replays,
which failures `tolerant` accepts, or whether a `fallback` runs.

```yaml
actions:
  enumerateObjects:
    mode: image-transfer
    initiator:
      steps: [ ... ]
      failureConditions:
        - operation: "0x9050"
          whenResponseCodes: ["0x2019"]
          condition: mediaSlotUnavailable
          context: { slot: "1" }
          evidence: [fieldImageImportSlot1Empty20260718]
```

**Fields.** `operation` is the hexadecimal code of an operation that a
`sendOp` step in this initiator sends. The step may be nested in a `retry`
(including its `fallback`), an `if`, a `loop` body, or an `awaitUntil`
`onEach`. `whenResponseCodes` lists the non-OK responses the rule matches.
`condition` names one member of the closed vocabulary below. `context` maps
string keys to string values and holds exactly the keys the condition
requires. `evidence` lists the evidence ids behind the rule. Unknown fields
are load errors.

**Conditions.** The vocabulary is closed. Adding a member is a schema change.

| condition | required context | meaning |
|---|---|---|
| `mediaSlotUnavailable` | `slot`: the 1-based memory card slot number, a decimal string such as `"1"` | The camera refused the operation in a way the evidence links to the card in `slot`. The slot may be empty, or its card may not have been ready. Consumer copy should stay cautious, such as "Check the card in slot 1". It should not state that no card is present. |

**Load-time contract errors.** The manifest fails to load when:

- `operation` is not a hexadecimal code, or no `sendOp` step in the initiator
  sends it;
- `whenResponseCodes` is empty, contains a code that is not a PTP response
  code (standard `0x2000` to `0x2FFF`, or vendor `0xA000` to `0xAFFF`),
  contains `0x2001` (OK), or repeats a code;
- `context` is missing a key the condition requires or has any other key, or
  a value is malformed (`slot` must be a positive decimal integer with no
  sign, spaces, or leading zero);
- `evidence` is empty;
- two rules in one initiator name the same operation and share a response
  code, so at most one rule can match a failure.

Because `context` may hold only the condition's required keys, a declared key
can never replace the executor's own `operation`, `response`,
`transactionId`, or `condition` entries.

**Lints.** `CameraManifest::validate` warns about an undefined evidence id,
naming the action.

**Matching.** A rule applies only to the failure that the executor returns for
the action. That failure must be a non-OK PTP response whose operation equals
`operation` and whose response code is listed. Transport failures, deadlines,
payload decode failures, and plan errors are never classified. A failure that
a `retry` replays, that `tolerant` accepts, or that a successful `fallback`
replaces does not leave the action, so it is never classified either. When a
`retry` exhausts its budget on a listed response, the final attempt's failure
is the one that leaves the action.

A rule matches by operation code, not by step. It applies to the final failure
of that operation from any step of the action, including a second `sendOp` of
the same code elsewhere in the initiator. The load-time check only requires
that at least one `sendOp` step sends the operation.

**Report.** A matching failure is `StepFailed` with kind `ConditionRejected`.
`step` and `detail` are unchanged. `context` lists `operation`, `response`, and
`transactionId` as for every PTP response failure, then `condition` with the
condition name, then the declared context keys in sorted order. An unmatched
failure keeps kind `Other` and the three response entries only.

**A classified failure is a hint, not proof.** For `mediaSlotUnavailable` on
the GFX100 II, the same response was once seen briefly while a card was
present and the camera was still settling. The rule sees only the short retry
inside one action. Only a response that persists across attempts and across
connections separates an empty slot from a camera that is still settling. A
consumer should therefore offer a retry next to the hint, and should not
treat one classified failure as confirmation of the condition.

**Slot number.** The evidence does not establish whether changing the
camera's selected import slot changes which slot this response reflects.
`slot: "1"` describes the one observed configuration: slot 1 empty and a card
in slot 2.

If a semantic activity (§11.23) is active when the failure leaves the action,
it fails with the same kind. Its context holds `condition` and the declared
context keys. It leaves out `operation`, `response`, and `transactionId`,
because activity context carries only manifest-selected values. Retry
transitions before the final failure keep kind `Other`. Step reports are
unchanged.

**Scope.** Only action initiators declare failure conditions. Mode entries and
re-establishment exits report failures without classification. The
selected-object preparation projection carries any `importObjects` failure
condition whose `operation` is sent by a `sendOp` step in the projected
preparation steps; conditions targeting operations outside the preparation
prefix stay outside the preparation result.

**FFI.** The rules do not cross the FFI as a type. The `Action` and
`ActionInitiator` records do not carry them. The executor reads them from the
loaded manifest, so the consumer sees only the kind and context strings on the
existing error. A consumer should treat a `condition` value it does not
recognize as an unclassified failure.

**Compatibility.** `ActionInitiator` rejects unknown fields. A library built
before this section was added rejects any manifest that declares
`failureConditions`, so the whole manifest fails to load. Vendor the library
and the manifests from the same revision.

### 11.34 Mode detection (#570)

A mode node may declare how the simulator and the consumer recognize it from
observed property values. The simulator runs detection after every accepted
`SetDevicePropValue`; a consumer runs it through the FFI `detect_mode`.

```yaml
modes:
  shooting/stills:
    detect: { prop: "0xdf01", eq: 0x16 }
    detectByConnection:
      wireless-tether: { prop: "0xd037", eq: 1 }
    phase: liveView
  shooting/video:
    detectByConnection:
      app: { all: [ { prop: "0xdf01", eq: 0x16 }, { prop: "0xd246", eq: 1 } ] }
      wireless-tether: { prop: "0xd037", eq: 257 }
    phase: liveView
```

**Fields.** `detect` is a predicate in the closed grammar shared with
`requires`: a leaf compares one property value (`eq`, `ne`, `lt`, `gt`, with an
optional `mask`), and `all`, `any`, and `not` combine leaves. A leaf over a
property that has not been observed is false, so `not` of that leaf is true.
`detectConnections` lists the connection ids on which `detect` applies. An
empty or absent list means every connection. `detectByConnection` maps
individual connection ids to connection-specific predicates when two
connections detect the same mode through different properties.

**Selection.** Detection first checks connection-scoped predicates for the
session's connection (`detectByConnection[connection]`, or `detect` when
`detectConnections` includes `connection`). If no scoped predicate holds,
detection falls back to modes with an unscoped `detect` (empty
`detectConnections`). Within each rank, the first mode path in byte order wins.
A scoped mode is therefore chosen only on a positive match. When its predicate
fails, including when one of its properties was never observed, detection falls
back to the unscoped modes. A scoped predicate is never evaluated on another
connection, so other connections keep their detection by construction. When two
scoped modes match on one connection, path order decides without a warning.

**Load-time contract errors.** The manifest fails to load when:

- a mode declares `detectConnections` without `detect`;
- a `detectConnections` or `detectByConnection` entry names no declared
  connection;
- a `detectConnections` or `detectByConnection` entry names a connection whose
  non-empty `modes` list does not contain the mode's exact path;
- a connection id appears in both `detectConnections` and `detectByConnection`
  on the same mode.

**Phase.** A transition between two modes that declare the same `phase` keeps
the current phase and live-view lifecycle (§11.18). A selector write that moves
a live-view session from one sibling mode to another therefore leaves
streaming running.

**Operation scope.** Detection only selects the mode. Which operations a mode
accepts is still the operation row's `modes` list, or `modesByConnection[connection]`
when that connection overrides `modes` (§11.18). When a new mode is
split from an existing one, each operation row on that connection must say
whether it applies in the new mode. The convention for recording that choice
is structural:

- An operation positively observed in the new mode lists the mode in `modes`
  and carries an `observedScopes` entry for the connection and mode, with the
  evidence id in the row's `evidence`.
- An operation carried into the new mode from current behavior, without
  observation, lists the mode in `modes` and has no `observedScopes` entry for
  it.
- An operation left out of the new mode answers `OperationNotSupported` there.

**Persistence.** Detection reads the simulator's current property values.
`OpenSession` does not reset properties, so a selector value left from an
earlier session still selects its mode on the next detection. This is a
consequence of the property model, not camera evidence.

**FFI.** `detect_mode(connection, observed)` applies the same selection for
the given connection id. Mode nodes are not exported, so consumers see the
result and not the predicates.

### 11.35 Media format categories (#661)

Each entry in `media.formats` maps a hex PTP object-format code to a
`MediaFormat` record with a required closed `category` field:

- `raw`: camera RAW image formats (for example, Fujifilm RAF).
- `heif`: HEIF/HEIC still image formats.
- `jpeg`: JPEG still image formats (for example, standard EXIF/JPEG `0x3801`).
- `movie`: movie and video container formats (for example, QuickTime MOV `0x300d`).
- `other`: non-image or uncategorized object formats.

```yaml
media:
  formats:
    "0x3801": { name: exifJpeg, vendor: standard, category: jpeg, isPhotosCompatible: true }
    "0xb103": { name: raf, vendor: fuji, category: raw, isRaw: true, isPhotosCompatible: true }
    "0xb105": { name: heif, vendor: fuji, category: heif, isPhotosCompatible: true }
    "0x300d": { name: mov, vendor: standard, category: movie, isMovie: true, isPhotosCompatible: true }
```

**Relationship to `isRaw` and `isMovie`.** `category` is authoritative. When
`isRaw` or `isMovie` is omitted in YAML, the loader sets `isRaw` to
`category == raw` and `isMovie` to `category == movie`. When `isRaw` or
`isMovie` is written explicitly, it must agree with `category`; any
contradiction (such as `category: jpeg` with `isRaw: true` or `category: raw`
with `isRaw: false`) is a load-time error. Keys in `media.formats` must also
parse as hex object-format codes.

**FFI.** `ConfigStore.media_format(code)` returns `MediaFormatInfo`, which
carries `category: MediaFormatCategory` alongside the existing `is_raw`,
`is_movie`, `is_photos_compatible`, and `embedded_jpeg` fields. Consumers use
`category` to distinguish RAW, HEIF, JPEG, movie, and other formats without
matching display names.
