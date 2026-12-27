use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use camera_config::index::{ModelView, ResolvedManufacturerIndex};
use camera_config::{
    ActionVerb, CameraManifest, ConfigStore, Connection, ConnectionActivityDisplayRole,
};
use serde::{Deserialize, Serialize};

const DATA: &str = "packages/camera-config-data";
const SELECTIONS: &str = "packages/camera-config-data/camera-compatibility-sources.yaml";
const SNAPSHOT: &str = "packages/camera-config-data/camera-compatibility-v1.json";

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct ManifestSelection {
    manifest: String,
    firmware_overlay: Option<String>,
    expected_camera: ModelIdentity,
    entries: Vec<Selection>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct ModelIdentity {
    manufacturer: String,
    model: String,
    firmware: Option<String>,
}

impl From<&CameraManifest> for ModelIdentity {
    fn from(manifest: &CameraManifest) -> Self {
        let camera = &manifest.camera;
        Self {
            manufacturer: camera.manufacturer.clone(),
            model: camera.model.clone(),
            firmware: (!camera.firmware.is_empty()).then(|| camera.firmware.clone()),
        }
    }
}

#[derive(Serialize)]
struct Model {
    #[serde(flatten)]
    identity: ModelIdentity,
    manifest: String,
}

struct IndexedModelSource {
    manifest: String,
    index: String,
    view: ModelView,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    connection: String,
    mode: Option<String>,
    capability: Capability,
    #[serde(default)]
    evidence: Vec<HardwareEvidence>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HardwareEvidence {
    kind: SourceKind,
    path: String,
    firmware: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
enum Capability {
    BlePairing,
    HttpTransport,
    HttpsTransport,
    ImageBrowsing,
    ImageTransfer,
    LiveView,
    RemoteShutter,
    WifiApLaunch,
}

#[derive(Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct Scope {
    manufacturer: String,
    model: String,
    firmware: Option<String>,
    connection: String,
    mode: Option<String>,
    capability: Capability,
}

#[derive(Serialize)]
struct Entry {
    #[serde(flatten)]
    scope: Scope,
    status: Status,
    sources: Vec<Source>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Declared,
    Observed,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct Source {
    kind: SourceKind,
    path: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
enum SourceKind {
    Manifest,
    WireCapture,
    Experiment,
}

#[derive(Serialize)]
struct Inventory {
    schema: &'static str,
    models: Vec<Model>,
    entries: Vec<Entry>,
}

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("camera-compatibility: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if matches!(args.as_slice(), [arg] if arg == "--help" || arg == "-h") {
        println!(
            "Usage: camera-compatibility [--check | --write]\nRun from the ptpsim repository root."
        );
        return Ok(());
    }
    let operation = match args.as_slice() {
        [] => "",
        [arg] if arg == "--check" || arg == "--write" => arg,
        _ => return Err("usage: camera-compatibility [--check | --write]".into()),
    };
    let root = std::env::current_dir()?;
    let json = render(&root)?;
    match operation {
        "--write" => fs::write(root.join(SNAPSHOT), json)?,
        "--check" => {
            if fs::read(root.join(SNAPSHOT))? != json.as_bytes() {
                return Err(
                    format!("{SNAPSHOT} is stale. Run camera-compatibility --write").into(),
                );
            }
        }
        _ => print!("{json}"),
    }
    Ok(())
}

fn render(root: &Path) -> Result<String, Box<dyn Error>> {
    let root = root.canonicalize()?;
    let indexed = indexed_models(&root)?;
    let mut models: BTreeMap<_, _> = indexed
        .iter()
        .map(|(identity, source)| (identity.clone(), source.manifest.clone()))
        .collect();
    let selections_text = fs::read_to_string(root.join(SELECTIONS))?;
    let selections: Vec<ManifestSelection> = serde_yaml::from_str(&selections_text)?;
    let mut entries = BTreeMap::new();
    for selected in selections {
        let base = fs::read_to_string(repository_file(&root, &selected.manifest, &["yaml"])?)?;
        let manifest = if let Some(overlay_path) = &selected.firmware_overlay {
            let overlay = fs::read_to_string(repository_file(&root, overlay_path, &["yaml"])?)?;
            CameraManifest::from_tiers(&base, &[&overlay])?
        } else {
            CameraManifest::from_yaml(&base)?
        };
        manifest.require_supported_schema()?;
        let identity = ModelIdentity::from(&manifest);
        let expected = &selected.expected_camera;
        if &identity != expected {
            // An updated manifest must not silently carry forward earlier hardware evidence.
            return Err(format!(
                "{} resolves to {:?} {:?} firmware {:?}, expected {expected:?}",
                selected.manifest, identity.manufacturer, identity.model, identity.firmware
            )
            .into());
        }
        let same_body = |model: &ModelIdentity| {
            model.manufacturer == identity.manufacturer && model.model == identity.model
        };
        if !indexed.keys().any(same_body) {
            return Err(format!(
                "reviewed camera is missing from manufacturer indexes: {identity:?}"
            )
            .into());
        }
        let index_model = indexed.get(&identity).or_else(|| {
            indexed
                .iter()
                .find(|(model, source)| same_body(model) && source.manifest == selected.manifest)
                .map(|(_, source)| source)
        });
        models.entry(identity).or_insert_with(|| {
            selected
                .firmware_overlay
                .as_ref()
                .unwrap_or(&selected.manifest)
                .clone()
        });
        let store = ConfigStore::new(manifest);
        let declared_connections = store.connections_available();
        for row in selected.entries {
            let manifest = &store.manifest;
            let identity = &manifest.camera;
            let scope = Scope {
                manufacturer: identity.manufacturer.clone(),
                model: identity.model.clone(),
                firmware: (!identity.firmware.is_empty()).then(|| identity.firmware.clone()),
                connection: row.connection,
                mode: row.mode,
                capability: row.capability,
            };
            let connection = manifest.connections.get(&scope.connection);
            if !declared_connections.contains(&scope.connection.as_str())
                || !connection.is_some_and(|connection| {
                    declares(
                        manifest,
                        connection,
                        &scope,
                        index_model,
                        &declared_connections,
                    )
                })
            {
                return Err(format!("{:?} is absent from {}", scope, selected.manifest).into());
            }
            let mut sources = vec![Source {
                kind: SourceKind::Manifest,
                path: selected.manifest.clone(),
            }];
            if let Some(path) = &selected.firmware_overlay {
                sources.push(Source {
                    kind: SourceKind::Manifest,
                    path: path.clone(),
                });
            }
            if matches!(
                scope.capability,
                Capability::BlePairing | Capability::WifiApLaunch
            ) {
                let index_model = index_model.ok_or("establishment requires an indexed body")?;
                sources.push(Source {
                    kind: SourceKind::Manifest,
                    path: index_model.index.clone(),
                });
            }
            let status = if row.evidence.is_empty() {
                Status::Declared
            } else {
                Status::Observed
            };
            for evidence in row.evidence {
                if evidence.kind == SourceKind::Manifest {
                    return Err(format!("hardware evidence required for {:?}", scope).into());
                }
                if scope.firmware.as_deref() != Some(evidence.firmware.as_str()) {
                    return Err(format!(
                        "evidence {} records firmware {:?}, but the selected scope has firmware {:?}",
                        evidence.path, evidence.firmware, scope.firmware
                    )
                    .into());
                }
                repository_file(&root, &evidence.path, &["md", "jsonl"])?;
                sources.push(Source {
                    kind: evidence.kind,
                    path: evidence.path,
                });
            }
            // Sort sources and scopes to keep the snapshot independent of input order.
            sources.sort();
            sources.dedup();
            if entries.insert(scope, (status, sources)).is_some() {
                return Err("duplicate camera compatibility scope and capability".into());
            }
        }
    }
    let inventory = Inventory {
        schema: "camera-compatibility/v1",
        models: models
            .into_iter()
            .map(|(identity, manifest)| Model { identity, manifest })
            .collect(),
        entries: entries
            .into_iter()
            .map(|(scope, (status, sources))| Entry {
                scope,
                status,
                sources,
            })
            .collect(),
    };
    Ok(serde_json::to_string_pretty(&inventory)? + "\n")
}

fn indexed_models(
    root: &Path,
) -> Result<BTreeMap<ModelIdentity, IndexedModelSource>, Box<dyn Error>> {
    let mut models = BTreeMap::new();
    for directory in fs::read_dir(root.join(DATA))? {
        let directory = directory?;
        if !directory.file_type()?.is_dir() || !directory.path().join("index.yaml").try_exists()? {
            continue;
        }
        let name = directory
            .file_name()
            .into_string()
            .map_err(|name| format!("manufacturer directory is not valid UTF-8: {name:?}"))?;
        let directory = format!("{DATA}/{name}");
        let index_path = format!("{directory}/index.yaml");
        let path = repository_file(root, &index_path, &["yaml"])?;
        let index = ResolvedManufacturerIndex::from_yaml(&fs::read_to_string(path)?)?;
        for model in index.models.into_iter().filter(|model| !model.fallback) {
            let relative = model
                .manifest_path
                .to_str()
                .ok_or("manifest path is not valid UTF-8")?;
            let path = format!("{directory}/{relative}");
            let yaml = fs::read_to_string(repository_file(root, &path, &["yaml"])?)?;
            let manifest = CameraManifest::from_yaml(&yaml)?;
            manifest.require_supported_schema()?;
            let identity = ModelIdentity::from(&manifest);
            if identity.manufacturer != index.manufacturer || identity.model.is_empty() {
                return Err(format!(
                    "{path} has invalid model identity {identity:?} for index manufacturer {:?}",
                    index.manufacturer
                )
                .into());
            }
            let source = IndexedModelSource {
                manifest: path.clone(),
                index: index_path.clone(),
                view: model,
            };
            if models.insert(identity, source).is_some() {
                return Err(format!("duplicate indexed camera and firmware: {path}").into());
            }
        }
    }
    if models.is_empty() {
        return Err("manufacturer indexes declare no real cameras".into());
    }
    Ok(models)
}

fn repository_file(
    root: &Path,
    relative: &str,
    extensions: &[&str],
) -> Result<PathBuf, Box<dyn Error>> {
    if relative.split('/').any(|part| {
        part.is_empty()
            || part.starts_with('.')
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
    }) {
        return Err(format!("invalid repository path {relative:?}").into());
    }
    let path = root.join(relative).canonicalize()?;
    if !path.starts_with(root)
        || !path.is_file()
        || !path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|extension| extensions.contains(&extension))
    {
        return Err(
            format!("expected a repository file of type {extensions:?}: {relative}").into(),
        );
    }
    Ok(path)
}

fn declares(
    manifest: &CameraManifest,
    connection: &Connection,
    scope: &Scope,
    indexed_model: Option<&IndexedModelSource>,
    declared_connections: &[&str],
) -> bool {
    let mode = scope.mode.as_deref();
    // This version of the inventory has no axis for required accessories.
    if connection.requires_hardware.is_some()
        || mode.is_some_and(|mode| {
            !manifest.modes.contains_key(mode)
                || !connection.modes.iter().any(|value| value == mode)
        })
    {
        return false;
    }
    let action = |verb| {
        connection.actions.get(&verb).is_some_and(|action| {
            action.mode == mode.unwrap_or_default() && action.initiator.is_some()
        })
    };
    let establishment = || {
        indexed_model?
            .view
            .ble
            .as_ref()?
            .establishment(connection.establishment.as_deref()?)
            .filter(|plan| !plan.steps.is_empty())
    };
    match scope.capability {
        Capability::BlePairing => {
            mode.is_none()
                && connection
                    .discovery
                    .as_ref()
                    .is_some_and(|discovery| discovery.mechanism == "ble")
                && establishment().is_some_and(|plan| {
                    plan.activities.iter().any(|activity| {
                        activity.display_role == ConnectionActivityDisplayRole::ConfirmingPairing
                    })
                })
        }
        Capability::LiveView => {
            connection.live_view_delivery.is_some()
                && mode.is_some_and(|mode| {
                    manifest.modes[mode]
                        .capabilities
                        .iter()
                        .any(|id| id == "liveView")
                })
        }
        Capability::RemoteShutter => action(ActionVerb::Shutter),
        Capability::ImageBrowsing => {
            action(ActionVerb::EnumerateObjects) && action(ActionVerb::GetObjectInfo)
        }
        Capability::ImageTransfer => connection
            .object_transfer
            .as_ref()
            .is_some_and(|contract| action(contract.read_action)),
        Capability::HttpTransport => mode.is_none() && transport_scheme(connection) == Some("http"),
        Capability::HttpsTransport => {
            mode.is_none() && transport_scheme(connection) == Some("https")
        }
        Capability::WifiApLaunch => establishment().is_some_and(|plan| {
            plan.wifi_handoff.is_some()
                && declared_connections.iter().any(|source| {
                    let source = &manifest.connections[*source];
                    source.requires_hardware.is_none()
                        && source
                            .discovery
                            .as_ref()
                            .is_some_and(|discovery| discovery.mechanism == "ble")
                        && source.establishment.as_deref() == plan.prerequisite.as_deref()
                        && source.enables.iter().any(|transition| {
                            transition.to == scope.connection
                                && transition.mechanism.as_deref() == Some(plan.mechanism.as_str())
                                && transition.mode.as_deref() == mode
                                && plan
                                    .params
                                    .iter()
                                    .all(|param| transition.params.contains_key(param))
                        })
                })
        }),
    }
}

fn transport_scheme(connection: &Connection) -> Option<&str> {
    connection.extra.get("transport")?.get("scheme")?.as_str()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    const TEST_MANIFEST: &str = "packages/camera-config-data/example/camera.yaml";

    #[test]
    fn checked_in_snapshot_matches_generation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let generated = render(&root).unwrap();
        assert_eq!(generated, fs::read_to_string(root.join(SNAPSHOT)).unwrap());

        let snapshot: Value = serde_json::from_str(&generated).unwrap();
        let rows = snapshot["entries"].as_array().unwrap();
        assert_eq!(snapshot["schema"], "camera-compatibility/v1");
        let models = snapshot["models"].as_array().unwrap();
        assert!(models.iter().any(|row| {
            row["model"] == "GFX100 II"
                && row["firmware"] == "2.30"
                && row["manifest"] == "packages/camera-config-data/fuji/gfx100ii/gfx100ii.yaml"
        }));
        assert!(models.iter().any(|row| {
            row["model"] == "GFX100 II"
                && row["firmware"] == "2.40"
                && row["manifest"] == "packages/camera-config-data/fuji/gfx100ii/fw2.40.yaml"
        }));
        let xa7_models: Vec<_> = models.iter().filter(|row| row["model"] == "X-A7").collect();
        assert_eq!(xa7_models.len(), 1);
        assert!(xa7_models[0]["firmware"].is_null());
        assert_eq!(
            xa7_models[0]["manifest"],
            "packages/camera-config-data/fuji/xa7/xa7.yaml"
        );
        assert!(rows.iter().all(|row| {
            row["model"] != "X-A7" || (row["firmware"].is_null() && row["status"] == "declared")
        }));
        for (mode, capability) in [
            ("photo-viewer", "image-browsing"),
            ("photo-viewer", "image-transfer"),
            ("remote-shooting", "live-view"),
        ] {
            let xa7 = rows
                .iter()
                .find(|row| {
                    row["model"] == "X-A7"
                        && row["connection"] == "legacy-app"
                        && row["mode"] == mode
                        && row["capability"] == capability
                })
                .unwrap();
            assert!(xa7["firmware"].is_null());
            assert_eq!(xa7["status"], "declared");
            assert_eq!(xa7["sources"].as_array().unwrap().len(), 1);
        }
        let pairing = rows
            .iter()
            .find(|row| row["model"] == "X-A7" && row["capability"] == "ble-pairing")
            .unwrap();
        assert_eq!(pairing["connection"], "ble");
        assert!(pairing["mode"].is_null());
        assert!(pairing["firmware"].is_null());
        assert_eq!(pairing["status"], "declared");
        assert_eq!(
            pairing["sources"][0]["path"],
            "packages/camera-config-data/fuji/index.yaml"
        );
        let access_point_modes: Vec<_> = rows
            .iter()
            .filter(|row| row["model"] == "X-A7" && row["capability"] == "wifi-ap-launch")
            .map(|row| {
                assert!(row["firmware"].is_null());
                assert_eq!(row["connection"], "legacy-app");
                assert_eq!(row["status"], "declared");
                row["mode"].as_str().unwrap()
            })
            .collect();
        assert_eq!(access_point_modes, ["photo-viewer", "remote-shooting"]);
        let fw240: Vec<_> = rows
            .iter()
            .filter(|row| row["firmware"] == "2.40")
            .collect();
        assert_eq!(fw240.len(), 1);
        assert_eq!(fw240[0]["connection"], "xlv");
        assert_eq!(fw240[0]["capability"], "https-transport");
        assert_eq!(fw240[0]["status"], "declared");
        assert_eq!(fw240[0]["sources"].as_array().unwrap().len(), 2);
        let object_read = rows
            .iter()
            .find(|row| {
                row["connection"] == "wireless-tether" && row["capability"] == "image-transfer"
            })
            .unwrap();
        assert_eq!(object_read["firmware"], "2.30");
        assert!(object_read["mode"].is_null());
        assert_eq!(object_read["status"], "observed");
        for capability in ["live-view", "remote-shutter"] {
            let pcss_stills = rows
                .iter()
                .find(|row| {
                    row["connection"] == "wireless-tether"
                        && row["mode"] == "shooting/stills"
                        && row["capability"] == capability
                })
                .unwrap();
            assert_eq!(pcss_stills["status"], "declared");
        }
    }

    #[test]
    fn wifi_ap_launch_requires_an_establishment_edge_to_the_exact_mode() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let models = indexed_models(&root).unwrap();
        let (identity, source) = models.iter().find(|(key, _)| key.model == "X-A7").unwrap();
        let manifest =
            CameraManifest::from_yaml(&fs::read_to_string(root.join(&source.manifest)).unwrap())
                .unwrap();
        let store = ConfigStore::new(manifest);
        let connections = store.connections_available();
        let connection = &store.manifest.connections["legacy-app"];
        assert!(connection
            .modes
            .iter()
            .any(|mode| mode == "remote-photo-view"));
        for (mode, expected) in [("photo-viewer", true), ("remote-photo-view", false)] {
            let scope = Scope {
                manufacturer: identity.manufacturer.clone(),
                model: identity.model.clone(),
                firmware: identity.firmware.clone(),
                connection: "legacy-app".into(),
                mode: Some(mode.into()),
                capability: Capability::WifiApLaunch,
            };
            assert_eq!(
                declares(
                    &store.manifest,
                    connection,
                    &scope,
                    Some(source),
                    &connections
                ),
                expected,
            );
        }
    }

    fn fixture(entries: &str, firmware: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let firmware = firmware
            .map(|firmware| format!(", firmware: '{firmware}'"))
            .unwrap_or_default();
        let example = root.path().join(DATA).join("example");
        fs::create_dir_all(&example).unwrap();
        fs::write(
            example.join("index.yaml"),
            "manufacturer: Example\nmodels:\n  - { id: test, displayName: Test, manifest: camera.yaml }\n",
        )
        .unwrap();
        fs::write(
            root.path().join(SELECTIONS),
            format!(
                "- manifest: {TEST_MANIFEST}\n  expected-camera: {{ manufacturer: Example, model: Test{firmware} }}\n{entries}"
            ),
        )
        .unwrap();
        fs::write(
            root.path().join(TEST_MANIFEST),
            format!(
                "
schema: camera-config/v1
camera: {{ manufacturer: Example, model: Test{firmware} }}
connections:
  web: {{ transport: {{ scheme: http }} }}
"
            ),
        )
        .unwrap();
        root
    }

    #[test]
    fn discovers_new_indexed_body_without_reviewed_capabilities() {
        let root = fixture("  entries: []\n", None);
        let vendor = root.path().join(DATA).join("new-vendor");
        fs::create_dir(&vendor).unwrap();
        fs::write(
            vendor.join("index.yaml"),
            r#"
manufacturer: Another vendor
models:
  - { id: new, displayName: New body, manifest: body.yaml }
  - { id: generic, displayName: Generic, manifest: generic.yaml, fallback: true }
"#,
        )
        .unwrap();
        fs::write(
            vendor.join("body.yaml"),
            "schema: camera-config/v1\ncamera: { manufacturer: Another vendor, model: New body }\n",
        )
        .unwrap();
        fs::write(
            vendor.join("generic.yaml"),
            "schema: camera-config/v1\ncamera: { manufacturer: Another vendor, model: Generic }\n",
        )
        .unwrap();
        let snapshot: Value = serde_json::from_str(&render(root.path()).unwrap()).unwrap();
        assert_eq!(
            snapshot["models"][0],
            serde_json::json!({
                "manufacturer": "Another vendor",
                "model": "New body",
                "firmware": null,
                "manifest": format!("{DATA}/new-vendor/body.yaml"),
            })
        );
        assert_eq!(snapshot["models"].as_array().unwrap().len(), 2);
        assert!(snapshot["entries"].as_array().unwrap().is_empty());
    }

    #[test]
    fn unscoped_firmware_stays_null_and_manifest_only_stays_declared() {
        let root = fixture(
            "  entries: [{ connection: web, capability: http-transport }]\n",
            None,
        );
        let json: Value = serde_json::from_str(&render(root.path()).unwrap()).unwrap();
        let entry = &json["entries"][0];
        assert!(entry["firmware"].is_null());
        assert!(entry["mode"].is_null());
        assert_eq!(entry["status"], "declared");
        assert_eq!(entry["sources"][0]["path"], TEST_MANIFEST);
    }

    #[test]
    fn unsupported_scope_fails_generation() {
        let root = fixture(
            "  entries: [{ connection: web, capability: https-transport }]\n",
            None,
        );
        let error = render(root.path()).unwrap_err().to_string();
        assert!(
            error.contains(&format!("is absent from {TEST_MANIFEST}")),
            "{error}"
        );
    }

    #[test]
    fn changed_body_firmware_cannot_inherit_evidence() {
        let root = fixture(
            "  entries: [{ connection: web, capability: http-transport, evidence: [{ kind: experiment, path: observed.md, firmware: '1.00' }] }]\n",
            Some("1.00"),
        );
        fs::write(
            root.path().join("observed.md"),
            "Evidence for firmware 1.00",
        )
        .unwrap();
        let path = root.path().join(TEST_MANIFEST);
        let manifest = fs::read_to_string(&path)
            .unwrap()
            .replace("firmware: '1.00'", "firmware: '2.00'");
        fs::write(path, manifest).unwrap();
        let error = render(root.path()).unwrap_err().to_string();
        assert!(
            error.contains("firmware Some(\"2.00\"), expected"),
            "{error}"
        );
    }

    #[test]
    fn earlier_firmware_evidence_cannot_qualify_an_overlay() {
        let root = fixture(
            "  entries: [{ connection: web, capability: http-transport, evidence: [{ kind: experiment, path: observed.md, firmware: '1.00' }] }]\n",
            Some("1.00"),
        );
        let index_path = root.path().join(SELECTIONS);
        let index = fs::read_to_string(&index_path)
            .unwrap()
            .replace(
                &format!("- manifest: {TEST_MANIFEST}\n"),
                &format!("- manifest: {TEST_MANIFEST}\n  firmware-overlay: overlay.yaml\n"),
            )
            .replace(
                "model: Test, firmware: '1.00' }",
                "model: Test, firmware: '2.00' }",
            );
        fs::write(index_path, index).unwrap();
        fs::write(
            root.path().join("overlay.yaml"),
            "schema: camera-config/v1\ncamera: { firmware: '2.00' }\n",
        )
        .unwrap();
        fs::write(
            root.path().join("observed.md"),
            "Evidence for firmware 1.00",
        )
        .unwrap();
        let error = render(root.path()).unwrap_err().to_string();
        assert!(
            error.contains(
                "records firmware \"1.00\", but the selected scope has firmware Some(\"2.00\")"
            ),
            "{error}"
        );
    }

    #[test]
    fn duplicate_scope_fails_generation() {
        let root = fixture(
            r#"
  entries:
    - { connection: web, capability: http-transport }
    - { connection: web, capability: http-transport }
"#,
            None,
        );
        assert!(render(root.path())
            .unwrap_err()
            .to_string()
            .contains("duplicate camera compatibility scope"));
    }

    #[test]
    fn invalid_evidence_path_fails_generation() {
        let root = fixture(
            r#"
  entries:
    - connection: web
      capability: http-transport
      evidence: [{ kind: experiment, path: ../outside.md, firmware: '1.00' }]
"#,
            Some("1.00"),
        );
        assert!(render(root.path())
            .unwrap_err()
            .to_string()
            .contains("invalid repository path"));
    }
}
