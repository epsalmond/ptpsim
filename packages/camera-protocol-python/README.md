# `camera-protocol-ffi` Python bindings

uniffi-generated Python surface for the ptpsim manufacturer-index FFI.
Same types and methods as the Swift / Kotlin sides; consume from any
Python ≥ 3.9.

Typical consumer: a test-injection harness or operator TUI that uses these
bindings to construct `ScanObservation` values and feed them through
`recognize` and `establishment` for in-process test fixtures without a real
BLE radio.

## Install

Linux wheels are published as GitHub release assets on pushes to `main` when
`.github/workflows/linux.yml` selects `python-wheel`
(`needs.changes.outputs.python == 'true'`), after the `workspace` job passes.
`ci/github-linux-changes.py` sets `python` when a push changes `Cargo.toml`,
`Cargo.lock`, `rust-toolchain.toml`, `crates/`, `tools/uniffi-bindgen/`,
`packages/camera-protocol-python/`, `ci/build-python-wheel.sh`,
`.github/workflows/`, `ci/github-linux-*`, `ci/ensure-github-release`, or
`ci/test-ensure-github-release`, or when commit messages include `[ALL]`.
Published wheels are attached to the merge commit's `sha-<sha8>` release. Pull
a wheel from:

```
https://github.com/epsalmond/ptpsim/releases
```

Then:

```bash
pip install camera_protocol_ffi-<version>-cp3-...-<platform>.whl
```

## Local build (host platform only)

```bash
./ci/build-python-wheel.sh
# Wheel lands in packages/camera-protocol-python/dist/
pip install packages/camera-protocol-python/dist/*.whl
```

The wheel is platform-specific (it bundles `libcamera_protocol_ffi.so`
on Linux / `.dylib` on macOS); a wheel built on Linux/x86_64 won't
install on macOS/arm64.

## Usage

The Python surface mirrors the Swift one in plan §3.3 +
`docs/INTEGRATION.md` §9. Quick recognize → establishment round-trip:

```python
from camera_protocol_ffi import (
    ConfigStore, ScanObservation, Recognition, KeyValue,
)

# Load. modelBodies takes (model_id, yaml_text) pairs.
store = ConfigStore.from_manufacturer_index(
    index_yaml=open("fuji/index.yaml").read(),
    model_bodies=[KeyValue(key="gfx100ii",
                           value=open("fuji/gfx100ii/gfx100ii.yaml").read())],
)

# Inject a synthetic LEGACY advert.
obs = ScanObservation.BLE_ADVERT(
    service_uuids=["AF854C2E-B214-458E-97E2-912C4ECF2CB8"],
    manufacturer_data=bytes.fromhex("02 44 73 2a 80".replace(" ", "")),
    local_name="GFX100 II",
)
result = store.recognize(obs)

if isinstance(result, Recognition.CANDIDATE):
    plan = store.establishment(
        model=result.model,
        connection=result.connection,
        initial_scope=result.runtime_scope,
    )
    # plan.steps is the walkable Step sequence, the same shape the iOS
    # dispatcher consumes.
```

## What's available

Every type from plan §3.3 + §11: `ScanObservation`, `Recognition`,
`Candidate` / `Disambiguate` / `NoMatch`, `EstablishmentPlan`, the
`Step` grammar (every variant of the FFI `Step` enum), `StepOptions`,
`StepValue` (with optional `transform`), `AcquireSource`, `BleNotifyUntil`,
`Predicate`, `PredicateOp`, `Transform`, plus the existing single-body surface
(`connections`, `mode_entry`, `operation_available`, …).

Naming is Python-conventional: snake_case methods, `ScanObservation.BLE_ADVERT`
for enum variants, `bytes` for byte vectors. The uniffi Python codegen
handles the conversions.
