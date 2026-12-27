use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use camera_config::{ActionVerb, CameraManifest, ConfigStore, Connection};
use serde::{Deserialize, Serialize};

const INDEX: &str = "packages/camera-config-data/camera-compatibility-sources.yaml";
const SNAPSHOT: &str = "packages/camera-config-data/camera-compatibility-v1.json";

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct ManifestSelection {
    manifest: String,
    firmware_overlay: Option<String>,
    entries: Vec<Selection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    connection: String,
    mode: Option<String>,
    capability: Capability,
    #[serde(default)]
    evidence: Vec<Source>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
enum Capability {
    HttpTransport,
    HttpsTransport,
    ImageBrowsing,
    ImageTransfer,
    LiveView,
    RemoteShutter,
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
    let index_text = fs::read_to_string(root.join(INDEX))?;
    let selections: Vec<ManifestSelection> = serde_yaml::from_str(&index_text)?;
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
                || !connection.is_some_and(|connection| declares(manifest, connection, &scope))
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
            let status = if row.evidence.is_empty() {
                Status::Declared
            } else {
                Status::Observed
            };
            for source in row.evidence {
                if source.kind == SourceKind::Manifest {
                    return Err(format!("hardware evidence required for {:?}", scope).into());
                }
                repository_file(&root, &source.path, &["md", "jsonl"])?;
                sources.push(source);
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

fn declares(manifest: &CameraManifest, connection: &Connection, scope: &Scope) -> bool {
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
    match scope.capability {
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
    }
}

fn transport_scheme(connection: &Connection) -> Option<&str> {
    connection.extra.get("transport")?.get("scheme")?.as_str()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn checked_in_snapshot_matches_generation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let generated = render(&root).unwrap();
        assert_eq!(generated, fs::read_to_string(root.join(SNAPSHOT)).unwrap());

        let snapshot: Value = serde_json::from_str(&generated).unwrap();
        let rows = snapshot["entries"].as_array().unwrap();
        assert_eq!(snapshot["schema"], "camera-compatibility/v1");
        assert_eq!(rows.len(), 10);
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
    }

    fn fixture(index: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("packages/camera-config-data")).unwrap();
        fs::write(root.path().join(INDEX), index).unwrap();
        fs::write(
            root.path().join("camera.yaml"),
            r#"
schema: camera-config/v1
camera: { manufacturer: Example, model: Test }
connections:
  web: { transport: { scheme: http } }
"#,
        )
        .unwrap();
        root
    }

    #[test]
    fn unscoped_firmware_stays_null_and_manifest_only_stays_declared() {
        let root = fixture(
            "- manifest: camera.yaml\n  entries: [{ connection: web, capability: http-transport }]\n",
        );
        let json: Value = serde_json::from_str(&render(root.path()).unwrap()).unwrap();
        let entry = &json["entries"][0];
        assert!(entry["firmware"].is_null());
        assert!(entry["mode"].is_null());
        assert_eq!(entry["status"], "declared");
        assert_eq!(entry["sources"][0]["path"], "camera.yaml");
    }

    #[test]
    fn unsupported_scope_fails_generation() {
        let root = fixture(
            "- manifest: camera.yaml\n  entries: [{ connection: web, capability: https-transport }]\n",
        );
        let error = render(root.path()).unwrap_err().to_string();
        assert!(error.contains("is absent from camera.yaml"), "{error}");
    }

    #[test]
    fn duplicate_scope_fails_generation() {
        let root = fixture(
            r#"
- manifest: camera.yaml
  entries:
    - { connection: web, capability: http-transport }
    - { connection: web, capability: http-transport }
"#,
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
- manifest: camera.yaml
  entries:
    - connection: web
      capability: http-transport
      evidence: [{ kind: experiment, path: ../outside.md }]
"#,
        );
        assert!(render(root.path())
            .unwrap_err()
            .to_string()
            .contains("invalid repository path"));
    }
}
