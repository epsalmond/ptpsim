//! Render UniFFI library metadata as a surface snapshot.
//!
//! The Swift and Kotlin bindings are both generated from this metadata, the
//! crate's `uniffi.toml`, and the UniFFI generator version, so the snapshot
//! records all three. Names are the Rust names; each binding derives its own
//! names from them by fixed case conversion. Docstrings, checksums and FFI
//! symbol details are omitted because consumers do not compile against them.
//!
//! The matches below are exhaustive on purpose: a UniFFI upgrade that adds
//! metadata stops this tool from compiling until the new shape is rendered.

use std::collections::{BTreeMap, BTreeSet};

use uniffi_meta::{
    DefaultValueMetadata, EnumShape, FieldMetadata, FnParamMetadata, LiteralMetadata, Metadata,
    ObjectImpl, Type, UniffiTraitMetadata,
};

use crate::compare::{key, Item};

/// Item order in the snapshot file. Items of one kind sort by key.
fn rank(header: &str) -> u8 {
    match header.split_whitespace().next().unwrap_or("") {
        "generator" => 0,
        "config" => 1,
        "namespace" => 2,
        "custom" => 3,
        "record" => 4,
        "enum" => 5,
        "object" => 6,
        "callback_interface" => 7,
        "trait_impl" => 8,
        "uniffi_trait" => 9,
        "fn" => 10,
        _ => 11,
    }
}

/// `(crate_name, type_name)` identity for cross-crate type lookups.
type TypeKey = (String, String);

fn type_key(module_path: &str, name: &str) -> TypeKey {
    (
        uniffi_meta::crate_name(module_path).to_string(),
        name.to_string(),
    )
}

/// Qualify an item or type name with its owning crate when it differs from
/// `primary_crate`. UniFFI groups bindings by crate, not submodule, so only
/// the leading crate segment of `module_path` affects consumers.
fn qualified(module_path: &str, name: &str, primary_crate: &str) -> String {
    let crate_name = uniffi_meta::crate_name(module_path);
    if crate_name == primary_crate {
        name.to_string()
    } else {
        format!("{crate_name}::{name}")
    }
}

/// Build snapshot items from library metadata, binding config entries and the
/// generator version. Items and type references owned by `primary_crate` are
/// rendered unqualified; items from any other crate are prefixed with
/// `<crate>::`.
pub fn items(
    metadata: Vec<Metadata>,
    config: &[(String, String)],
    generator_version: &str,
    primary_crate: &str,
) -> Result<Vec<Item>, String> {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    // Fields and cases keep declaration order; other members are sorted.
    let mut ordered: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unordered: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Methods and constructors are attached to their type after all types
    // are known.
    let mut attached: Vec<(String, String)> = Vec::new();

    let mut add = |header: String, members: Vec<String>| -> Result<(), String> {
        let item_key = key(&header);
        if headers.insert(item_key.clone(), header).is_some() {
            return Err(format!("metadata defines `{item_key}` twice"));
        }
        ordered.insert(item_key, members);
        Ok(())
    };

    let graph = field_types(&metadata);
    let object_qualifier = |module_path: &str, name: &str| {
        if contains_object(&type_key(module_path, name), &graph) {
            " contains_object"
        } else {
            ""
        }
    };

    add(format!("generator uniffi {generator_version}"), Vec::new())?;
    for (name, value) in config {
        add(format!("config {name} = {value}"), Vec::new())?;
    }

    for item in metadata {
        match item {
            Metadata::Namespace(meta) => add(
                format!(
                    "namespace {}",
                    qualified(&meta.crate_name, &meta.name, primary_crate)
                ),
                Vec::new(),
            )?,
            Metadata::UdlFile(meta) => {
                return Err(format!(
                    "UDL file `{}` found; UDL-defined items are not in library metadata and this snapshot cannot cover them",
                    meta.file_stub
                ));
            }
            Metadata::Func(meta) => add(
                format!(
                    "fn {}",
                    callable(
                        &qualified(&meta.module_path, &meta.name, primary_crate),
                        &meta.inputs,
                        meta.is_async,
                        meta.throws.as_ref(),
                        meta.return_type.as_ref(),
                        primary_crate,
                    )
                ),
                Vec::new(),
            )?,
            Metadata::Object(meta) => {
                let qualifier = match meta.imp {
                    ObjectImpl::Struct => "",
                    ObjectImpl::Trait => " trait",
                    ObjectImpl::CallbackTrait => " callback_trait",
                };
                let item_name = qualified(&meta.module_path, &meta.name, primary_crate);
                add(format!("object {item_name}{qualifier}"), Vec::new())?;
            }
            Metadata::CallbackInterface(meta) => {
                let item_name = qualified(&meta.module_path, &meta.name, primary_crate);
                add(format!("callback_interface {item_name}"), Vec::new())?
            }
            Metadata::Record(meta) => {
                let item_name = qualified(&meta.module_path, &meta.name, primary_crate);
                let fields = meta
                    .fields
                    .iter()
                    .map(|f| format!("field {}", field(f, primary_crate)))
                    .collect();
                add(
                    format!(
                        "record {item_name}{}",
                        object_qualifier(&meta.module_path, &meta.name)
                    ),
                    fields,
                )?;
            }
            Metadata::Enum(meta) => {
                let item_name = qualified(&meta.module_path, &meta.name, primary_crate);
                let mut header = format!("enum {item_name}");
                if let Some(discr_type) = &meta.discr_type {
                    header.push_str(&format!(" repr={}", ty(discr_type, primary_crate)));
                }
                let flat_error = meta.shape == EnumShape::Error { flat: true };
                match meta.shape {
                    EnumShape::Enum => {}
                    EnumShape::Error { flat: false } => header.push_str(" error"),
                    EnumShape::Error { flat: true } => header.push_str(" flat_error"),
                }
                if meta.non_exhaustive {
                    header.push_str(" non_exhaustive");
                }
                header.push_str(object_qualifier(&meta.module_path, &meta.name));
                let cases = meta
                    .variants
                    .iter()
                    .map(|variant| {
                        let mut case = format!("case {}", variant.name);
                        // Flat errors expose only the case name and a message.
                        if !flat_error && !variant.fields.is_empty() {
                            let fields: Vec<String> = variant
                                .fields
                                .iter()
                                .map(|f| field(f, primary_crate))
                                .collect();
                            case.push_str(&format!("({})", fields.join(", ")));
                        }
                        if let Some(discr) = &variant.discr {
                            case.push_str(&format!(" = {}", literal(discr, primary_crate)));
                        }
                        case
                    })
                    .collect();
                add(header, cases)?;
            }
            Metadata::Constructor(meta) => attached.push((
                qualified(&meta.module_path, &meta.self_name, primary_crate),
                format!(
                    "constructor {}",
                    callable(
                        &meta.name,
                        &meta.inputs,
                        meta.is_async,
                        meta.throws.as_ref(),
                        None,
                        primary_crate,
                    )
                ),
            )),
            Metadata::Method(meta) => attached.push((
                qualified(&meta.module_path, &meta.self_name, primary_crate),
                format!(
                    "method {}",
                    callable(
                        &meta.name,
                        &meta.inputs,
                        meta.is_async,
                        meta.throws.as_ref(),
                        meta.return_type.as_ref(),
                        primary_crate,
                    )
                ),
            )),
            Metadata::TraitMethod(meta) => attached.push((
                qualified(&meta.module_path, &meta.trait_name, primary_crate),
                format!(
                    "method {}",
                    callable(
                        &meta.name,
                        &meta.inputs,
                        meta.is_async,
                        meta.throws.as_ref(),
                        meta.return_type.as_ref(),
                        primary_crate,
                    )
                ),
            )),
            Metadata::CustomType(meta) => {
                let item_name = qualified(&meta.module_path, &meta.name, primary_crate);
                add(
                    format!("custom {item_name} = {}", ty(&meta.builtin, primary_crate)),
                    Vec::new(),
                )?
            }
            Metadata::UniffiTrait(meta) => {
                let (trait_name, method) = match &meta {
                    UniffiTraitMetadata::Debug { fmt } => ("Debug", fmt),
                    UniffiTraitMetadata::Display { fmt } => ("Display", fmt),
                    UniffiTraitMetadata::Eq { eq, .. } => ("Eq", eq),
                    UniffiTraitMetadata::Hash { hash } => ("Hash", hash),
                    UniffiTraitMetadata::Ord { cmp } => ("Ord", cmp),
                };
                let self_name = qualified(&method.module_path, &method.self_name, primary_crate);
                add(format!("uniffi_trait {self_name}.{trait_name}"), Vec::new())?;
            }
            Metadata::ObjectTraitImpl(meta) => add(
                format!(
                    "trait_impl {}.{}",
                    ty(&meta.ty, primary_crate),
                    ty(&meta.trait_ty, primary_crate)
                ),
                Vec::new(),
            )?,
        }
    }

    // Attach constructors and methods to the type that declares them.
    let owners: BTreeMap<String, String> = headers
        .keys()
        .filter_map(|item_key| {
            let (kind, name) = item_key.split_once(' ')?;
            matches!(kind, "object" | "callback_interface" | "record" | "enum")
                .then(|| (name.to_string(), item_key.clone()))
        })
        .collect();
    for (self_name, member) in attached {
        let owner = owners.get(&self_name).ok_or_else(|| {
            format!("`{member}` belongs to `{self_name}`, which the metadata does not define")
        })?;
        unordered.entry(owner.clone()).or_default().push(member);
    }

    let mut items: Vec<Item> = headers
        .into_iter()
        .map(|(item_key, header)| {
            let mut members = ordered.remove(&item_key).unwrap_or_default();
            let mut rest = unordered.remove(&item_key).unwrap_or_default();
            rest.sort_by(|a, b| {
                (!a.starts_with("constructor "), a).cmp(&(!b.starts_with("constructor "), b))
            });
            members.extend(rest);
            Item { header, members }
        })
        .collect();
    items.sort_by_key(|item| (rank(&item.header), key(&item.header)));
    Ok(items)
}

/// The types each record, enum and callback interface refers to, keyed by
/// `(crate_name, type_name)`: fields and variant fields, plus the parameters,
/// return and error types of its constructors and methods. This is the set
/// UniFFI's `item_contains_object_references` walks.
fn field_types(metadata: &[Metadata]) -> BTreeMap<TypeKey, Vec<Type>> {
    let mut graph: BTreeMap<TypeKey, Vec<Type>> = BTreeMap::new();
    let mut callable =
        |module_path: &str, owner: &str, inputs: &[FnParamMetadata], other: [Option<&Type>; 2]| {
            graph
                .entry(type_key(module_path, owner))
                .or_default()
                .extend(
                    inputs
                        .iter()
                        .map(|p| p.ty.clone())
                        .chain(other.into_iter().flatten().cloned()),
                );
        };
    for item in metadata {
        match item {
            Metadata::Constructor(meta) => callable(
                &meta.module_path,
                &meta.self_name,
                &meta.inputs,
                [meta.throws.as_ref(), None],
            ),
            Metadata::Method(meta) => callable(
                &meta.module_path,
                &meta.self_name,
                &meta.inputs,
                [meta.return_type.as_ref(), meta.throws.as_ref()],
            ),
            Metadata::TraitMethod(meta) => callable(
                &meta.module_path,
                &meta.trait_name,
                &meta.inputs,
                [meta.return_type.as_ref(), meta.throws.as_ref()],
            ),
            _ => {}
        }
    }
    for item in metadata {
        match item {
            Metadata::Record(meta) => graph
                .entry(type_key(&meta.module_path, &meta.name))
                .or_default()
                .extend(meta.fields.iter().map(|f| f.ty.clone())),
            Metadata::Enum(meta) => graph
                .entry(type_key(&meta.module_path, &meta.name))
                .or_default()
                .extend(
                    meta.variants
                        .iter()
                        .flat_map(|v| v.fields.iter().map(|f| f.ty.clone())),
                ),
            _ => {}
        }
    }
    graph
}

/// Whether a record or enum reaches an object, directly or through
/// containers, custom types, other records and enums, and callback
/// interfaces. UniFFI's Swift generator drops `Equatable`, `Hashable` and
/// `Codable` from such types (each unless exported), and Kotlin adds
/// `Disposable`.
fn contains_object(owner: &TypeKey, graph: &BTreeMap<TypeKey, Vec<Type>>) -> bool {
    fn reaches(
        ty: &Type,
        graph: &BTreeMap<TypeKey, Vec<Type>>,
        seen: &mut BTreeSet<TypeKey>,
    ) -> bool {
        match ty {
            Type::Object { .. } => true,
            Type::Optional { inner_type } | Type::Sequence { inner_type } => {
                reaches(inner_type, graph, seen)
            }
            Type::Map {
                key_type,
                value_type,
            } => reaches(key_type, graph, seen) || reaches(value_type, graph, seen),
            Type::Custom { builtin, .. } => reaches(builtin, graph, seen),
            Type::Record {
                module_path, name, ..
            }
            | Type::Enum {
                module_path, name, ..
            }
            | Type::CallbackInterface {
                module_path, name, ..
            } => {
                let target = type_key(module_path, name);
                seen.insert(target.clone())
                    && graph
                        .get(&target)
                        .is_some_and(|types| types.iter().any(|t| reaches(t, graph, seen)))
            }
            _ => false,
        }
    }
    let mut seen = BTreeSet::from([owner.clone()]);
    graph
        .get(owner)
        .is_some_and(|types| types.iter().any(|t| reaches(t, graph, &mut seen)))
}

/// Snapshot file text: the preamble followed by every item.
pub fn text(preamble: &str, items: &[Item]) -> String {
    let mut out = String::from(preamble);
    for item in items {
        out.push('\n');
        out.push_str(&item.header);
        out.push('\n');
        for member in &item.members {
            out.push_str("  ");
            out.push_str(member);
            out.push('\n');
        }
    }
    out
}

fn callable(
    name: &str,
    inputs: &[FnParamMetadata],
    is_async: bool,
    throws: Option<&Type>,
    return_type: Option<&Type>,
    primary_crate: &str,
) -> String {
    let params: Vec<String> = inputs
        .iter()
        .map(|param| {
            let mut out = format!("{}: {}", param.name, ty(&param.ty, primary_crate));
            if let Some(default) = &param.default {
                out.push_str(&format!(" = {}", default_value(default, primary_crate)));
            }
            out
        })
        .collect();
    let mut out = format!("{name}({})", params.join(", "));
    if is_async {
        out.push_str(" async");
    }
    if let Some(error) = throws {
        out.push_str(&format!(" throws({})", ty(error, primary_crate)));
    }
    if let Some(returned) = return_type {
        out.push_str(&format!(" -> {}", ty(returned, primary_crate)));
    }
    out
}

fn field(field: &FieldMetadata, primary_crate: &str) -> String {
    let mut out = format!("{}: {}", field.name, ty(&field.ty, primary_crate));
    if let Some(default) = &field.default {
        out.push_str(&format!(" = {}", default_value(default, primary_crate)));
    }
    out
}

fn ty(ty: &Type, primary_crate: &str) -> String {
    match ty {
        Type::UInt8 => "u8".into(),
        Type::Int8 => "i8".into(),
        Type::UInt16 => "u16".into(),
        Type::Int16 => "i16".into(),
        Type::UInt32 => "u32".into(),
        Type::Int32 => "i32".into(),
        Type::UInt64 => "u64".into(),
        Type::Int64 => "i64".into(),
        Type::Float32 => "f32".into(),
        Type::Float64 => "f64".into(),
        Type::Boolean => "bool".into(),
        Type::String => "String".into(),
        Type::Bytes => "Bytes".into(),
        Type::Timestamp => "Timestamp".into(),
        Type::Duration => "Duration".into(),
        Type::Object {
            module_path, name, ..
        }
        | Type::Record {
            module_path, name, ..
        }
        | Type::Enum {
            module_path, name, ..
        }
        | Type::CallbackInterface {
            module_path, name, ..
        }
        | Type::Custom {
            module_path, name, ..
        } => qualified(module_path, name, primary_crate),
        Type::Optional { inner_type } => {
            format!("Option<{}>", self::ty(inner_type, primary_crate))
        }
        Type::Sequence { inner_type } => format!("Vec<{}>", self::ty(inner_type, primary_crate)),
        Type::Map {
            key_type,
            value_type,
        } => {
            format!(
                "Map<{}, {}>",
                self::ty(key_type, primary_crate),
                self::ty(value_type, primary_crate)
            )
        }
    }
}

fn default_value(value: &DefaultValueMetadata, primary_crate: &str) -> String {
    match value {
        DefaultValueMetadata::Default => "default".into(),
        DefaultValueMetadata::Literal(literal) => self::literal(literal, primary_crate),
    }
}

fn literal(literal: &LiteralMetadata, primary_crate: &str) -> String {
    match literal {
        LiteralMetadata::Boolean(value) => value.to_string(),
        LiteralMetadata::String(value) => format!("{value:?}"),
        LiteralMetadata::UInt(value, _, _) => value.to_string(),
        LiteralMetadata::Int(value, _, _) => value.to_string(),
        LiteralMetadata::Float(value, _) => value.clone(),
        LiteralMetadata::Enum(case, enum_type) => {
            format!("{}.{case}", ty(enum_type, primary_crate))
        }
        LiteralMetadata::EmptySequence => "[]".into(),
        LiteralMetadata::EmptyMap => "{}".into(),
        LiteralMetadata::None => "None".into(),
        LiteralMetadata::Some { inner } => format!("Some({})", default_value(inner, primary_crate)),
    }
}

/// Flatten a TOML table into sorted `(path, value)` entries, each of which
/// renders as one snapshot line with a unique key.
///
/// A path segment is written bare when it is a non-empty TOML bare key
/// (`A-Za-z0-9_-`) and JSON-quoted otherwise, so distinct paths stay distinct
/// and a quoted segment can hold `.`, ` = ` or a newline. Values use a
/// one-line encoding in which strings are JSON-quoted.
pub fn config_entries(table: &toml::Table) -> Vec<(String, String)> {
    fn walk(prefix: &str, table: &toml::Table, out: &mut Vec<(String, String)>) {
        for (name, value) in table {
            let segment = config_segment(name);
            let path = if prefix.is_empty() {
                segment
            } else {
                format!("{prefix}.{segment}")
            };
            match value {
                // An empty table is a setting in its own right: for example an
                // empty `custom_types.<Name>` table changes the Swift output.
                toml::Value::Table(inner) if inner.is_empty() => out.push((path, "{}".into())),
                toml::Value::Table(inner) => walk(&path, inner, out),
                other => out.push((path, config_value(other))),
            }
        }
    }
    let mut out = Vec::new();
    walk("", table, &mut out);
    out.sort();
    out
}

fn config_segment(name: &str) -> String {
    let bare = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if bare {
        name.to_string()
    } else {
        json_string(name)
    }
}

fn config_value(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => json_string(text),
        toml::Value::Integer(number) => number.to_string(),
        toml::Value::Float(number) => format!("{number:?}"),
        toml::Value::Boolean(flag) => flag.to_string(),
        toml::Value::Datetime(datetime) => datetime.to_string(),
        toml::Value::Array(values) => {
            let values: Vec<String> = values.iter().map(config_value).collect();
            format!("[{}]", values.join(", "))
        }
        toml::Value::Table(table) => {
            let entries: Vec<String> = table
                .iter()
                .map(|(name, value)| format!("{} = {}", config_segment(name), config_value(value)))
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
    }
}

/// A JSON string literal: quoted, with quotes, backslashes and control
/// characters escaped.
fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The `uniffi_bindgen` version recorded in a Cargo.lock file.
pub fn generator_version(lockfile: &str) -> Result<String, String> {
    let mut versions = Vec::new();
    let mut lines = lockfile.lines();
    while let Some(line) = lines.next() {
        if line.trim() == "name = \"uniffi_bindgen\"" {
            let version = lines
                .next()
                .and_then(|next| next.trim().strip_prefix("version = \""))
                .and_then(|rest| rest.strip_suffix('"'))
                .ok_or("Cargo.lock: uniffi_bindgen entry has no version line")?;
            versions.push(version.to_string());
        }
    }
    match versions.as_slice() {
        [version] => Ok(version.clone()),
        [] => Err("Cargo.lock: no uniffi_bindgen package".into()),
        _ => Err(format!(
            "Cargo.lock: several uniffi_bindgen versions: {}",
            versions.join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniffi_meta::{
        CallbackInterfaceMetadata, EnumMetadata, FnMetadata, MethodMetadata, ObjectMetadata,
        RecordMetadata, TraitMethodMetadata, VariantMetadata,
    };

    const MODULE: &str = "camera_protocol_ffi";

    fn record_type(name: &str) -> Type {
        Type::Record {
            module_path: MODULE.into(),
            name: name.into(),
        }
    }

    fn field_of(name: &str, ty: Type) -> FieldMetadata {
        FieldMetadata {
            name: name.into(),
            ty,
            default: None,
            docstring: None,
        }
    }

    fn variant(name: &str, fields: Vec<FieldMetadata>) -> VariantMetadata {
        VariantMetadata {
            name: name.into(),
            discr: None,
            fields,
            docstring: None,
        }
    }

    fn enum_of(name: &str, shape: EnumShape, variants: Vec<VariantMetadata>) -> Metadata {
        Metadata::Enum(EnumMetadata {
            module_path: MODULE.into(),
            name: name.into(),
            shape,
            remote: false,
            variants,
            discr_type: None,
            non_exhaustive: false,
            docstring: Some("ignored".into()),
        })
    }

    fn render(metadata: Vec<Metadata>) -> String {
        text("", &items(metadata, &[], "0.31.1", MODULE).unwrap())
    }

    #[test]
    fn renders_function_signature_with_async_throws_and_return() {
        let out = render(vec![Metadata::Func(FnMetadata {
            module_path: MODULE.into(),
            name: "decode".into(),
            is_async: true,
            inputs: vec![FnParamMetadata::simple("bytes", Type::Bytes)],
            return_type: Some(Type::Optional {
                inner_type: Box::new(record_type("Frame")),
            }),
            throws: Some(Type::Enum {
                module_path: MODULE.into(),
                name: "FfiError".into(),
            }),
            checksum: Some(1),
            docstring: None,
        })]);
        assert!(out.contains("\nfn decode(bytes: Bytes) async throws(FfiError) -> Option<Frame>\n"));
    }

    #[test]
    fn renders_record_fields_in_declaration_order() {
        let out = render(vec![Metadata::Record(RecordMetadata {
            module_path: MODULE.into(),
            name: "Descriptor".into(),
            remote: false,
            fields: vec![
                field_of("title", Type::String),
                field_of(
                    "id",
                    Type::Sequence {
                        inner_type: Box::new(Type::UInt8),
                    },
                ),
            ],
            docstring: None,
        })]);
        assert!(out.contains("\nrecord Descriptor\n  field title: String\n  field id: Vec<u8>\n"));
        assert!(!out.contains("ignored"));
    }

    #[test]
    fn renders_enum_case_fields_but_not_flat_error_fields() {
        let out = render(vec![
            enum_of(
                "Step",
                EnumShape::Enum,
                vec![variant("Mtu", vec![field_of("requested", Type::UInt16)])],
            ),
            enum_of(
                "FfiError",
                EnumShape::Error { flat: true },
                vec![variant("Io", vec![field_of("detail", Type::String)])],
            ),
        ]);
        assert!(out.contains("\nenum Step\n  case Mtu(requested: u16)\n"));
        assert!(out.contains("\nenum FfiError flat_error\n  case Io\n"));
    }

    #[test]
    fn attaches_trait_methods_to_callback_interfaces_and_objects() {
        let method = |owner: &str, name: &str, index| {
            Metadata::TraitMethod(TraitMethodMetadata {
                module_path: MODULE.into(),
                trait_name: owner.into(),
                index,
                name: name.into(),
                is_async: false,
                inputs: Vec::new(),
                return_type: None,
                throws: None,
                takes_self_by_arc: false,
                checksum: None,
                docstring: None,
            })
        };
        let out = render(vec![
            Metadata::Object(ObjectMetadata {
                module_path: MODULE.into(),
                name: "Transport".into(),
                remote: false,
                imp: ObjectImpl::CallbackTrait,
                docstring: None,
            }),
            Metadata::CallbackInterface(CallbackInterfaceMetadata {
                module_path: MODULE.into(),
                name: "Listener".into(),
                docstring: None,
            }),
            method("Transport", "write", 1),
            method("Transport", "read", 0),
            method("Listener", "changed", 0),
        ]);
        assert!(
            out.contains("\nobject Transport callback_trait\n  method read()\n  method write()\n")
        );
        assert!(out.contains("\ncallback_interface Listener\n  method changed()\n"));
    }

    #[test]
    fn method_without_owner_is_an_error() {
        let orphan = Metadata::TraitMethod(TraitMethodMetadata {
            module_path: MODULE.into(),
            trait_name: "Missing".into(),
            index: 0,
            name: "read".into(),
            is_async: false,
            inputs: Vec::new(),
            return_type: None,
            throws: None,
            takes_self_by_arc: false,
            checksum: None,
            docstring: None,
        });
        assert!(items(vec![orphan], &[], "0.31.1", MODULE).is_err());
    }

    #[test]
    fn rendered_text_parses_back_to_the_same_items() {
        let rendered = items(
            vec![enum_of(
                "Step",
                EnumShape::Enum,
                vec![variant("Read", Vec::new())],
            )],
            &[("bindings.swift.module_name".into(), "\"M\"".into())],
            "0.31.1",
            MODULE,
        )
        .unwrap();
        let parsed = crate::compare::parse(&text("# preamble\n", &rendered)).unwrap();
        assert_eq!(parsed, rendered);
    }

    #[test]
    fn config_entries_flatten_nested_tables() {
        let table: toml::Table = toml::from_str(
            "[bindings.swift]\nmodule_name = \"M\"\n[bindings.kotlin]\npackage_name = \"p\"\n",
        )
        .unwrap();
        assert_eq!(
            config_entries(&table),
            [
                (
                    "bindings.kotlin.package_name".to_string(),
                    "\"p\"".to_string()
                ),
                (
                    "bindings.swift.module_name".to_string(),
                    "\"M\"".to_string()
                ),
            ]
        );
    }

    /// `update` writes `text(PREAMBLE, items)`; `check` parses that file and
    /// compares it with freshly rendered items. The pair must always agree.
    fn assert_update_then_check_passes(config: &[(String, String)]) {
        let rendered = items(Vec::new(), config, "0.31.1", MODULE).unwrap();
        let written = text("# preamble\n", &rendered);
        let parsed = crate::compare::parse(&written).unwrap();
        assert_eq!(parsed, rendered, "{written}");
        assert!(
            crate::compare::compare(&parsed, &rendered).is_empty(),
            "{written}"
        );
    }

    #[test]
    fn multi_line_config_value_renders_on_one_line() {
        let table: toml::Table =
            toml::from_str("[bindings.kotlin.custom_types.Foo]\nlift = \"\"\"\nx\ny\"\"\"\n")
                .unwrap();
        let entries = config_entries(&table);
        assert_eq!(
            entries,
            [(
                "bindings.kotlin.custom_types.Foo.lift".to_string(),
                "\"x\\ny\"".to_string()
            )]
        );
        assert_update_then_check_passes(&entries);
    }

    #[test]
    fn quoted_config_keys_stay_distinct() {
        let table: toml::Table = toml::from_str(
            "[bindings.swift.rename]\n\"a-b\" = \"x\"\n\"a-c\" = \"y\"\n\"a.b\" = \"z\"\n",
        )
        .unwrap();
        let entries = config_entries(&table);
        assert_eq!(entries.len(), 3);
        assert_update_then_check_passes(&entries);
    }

    #[test]
    fn empty_config_table_is_rendered() {
        let table: toml::Table = toml::from_str("[bindings.swift.custom_types.Foo]\n").unwrap();
        assert_eq!(
            config_entries(&table),
            [(
                "bindings.swift.custom_types.Foo".to_string(),
                "{}".to_string()
            )]
        );
        let absent: toml::Table = toml::from_str("[bindings.swift]\n").unwrap();
        assert_ne!(config_entries(&table), config_entries(&absent));
    }

    fn object_type(name: &str) -> Type {
        Type::Object {
            module_path: MODULE.into(),
            name: name.into(),
            imp: ObjectImpl::Struct,
        }
    }

    fn record_of(name: &str, fields: Vec<FieldMetadata>) -> Metadata {
        Metadata::Record(RecordMetadata {
            module_path: MODULE.into(),
            name: name.into(),
            remote: false,
            fields,
            docstring: None,
        })
    }

    #[test]
    fn records_and_enums_reaching_an_object_are_marked_transitively() {
        let out = render(vec![
            Metadata::Object(ObjectMetadata {
                module_path: MODULE.into(),
                name: "Store".into(),
                remote: false,
                imp: ObjectImpl::Struct,
                docstring: None,
            }),
            record_of(
                "Inner",
                vec![field_of(
                    "store",
                    Type::Optional {
                        inner_type: Box::new(object_type("Store")),
                    },
                )],
            ),
            record_of("Outer", vec![field_of("inner", record_type("Inner"))]),
            record_of("Plain", vec![field_of("id", Type::String)]),
            // A cycle without an object must terminate and stay unmarked.
            record_of(
                "Loop",
                vec![field_of(
                    "next",
                    Type::Optional {
                        inner_type: Box::new(record_type("Loop")),
                    },
                )],
            ),
            enum_of(
                "Event",
                EnumShape::Enum,
                vec![variant(
                    "Batch",
                    vec![field_of(
                        "items",
                        Type::Sequence {
                            inner_type: Box::new(record_type("Outer")),
                        },
                    )],
                )],
            ),
        ]);
        assert!(out.contains("\nrecord Inner contains_object\n"));
        assert!(out.contains("\nrecord Outer contains_object\n"));
        assert!(out.contains("\nrecord Plain\n"));
        assert!(out.contains("\nrecord Loop\n"));
        assert!(out.contains("\nenum Event contains_object\n"));
    }

    fn method_of(owner: &str, name: &str, return_type: Option<Type>) -> Metadata {
        Metadata::Method(MethodMetadata {
            module_path: MODULE.into(),
            self_name: owner.into(),
            name: name.into(),
            is_async: false,
            inputs: Vec::new(),
            return_type,
            throws: None,
            takes_self_by_arc: false,
            checksum: None,
            docstring: None,
        })
    }

    #[test]
    fn methods_and_callback_interfaces_count_like_uniffi() {
        // UniFFI's item_contains_object_references also walks record and enum
        // methods and constructors, and callback interface methods.
        let store = Metadata::Object(ObjectMetadata {
            module_path: MODULE.into(),
            name: "Store".into(),
            remote: false,
            imp: ObjectImpl::Struct,
            docstring: None,
        });
        let listener = |name: &str| {
            Metadata::CallbackInterface(CallbackInterfaceMetadata {
                module_path: MODULE.into(),
                name: name.into(),
                docstring: None,
            })
        };
        let trait_method = |owner: &str, returns: Option<Type>| {
            Metadata::TraitMethod(TraitMethodMetadata {
                module_path: MODULE.into(),
                trait_name: owner.into(),
                index: 0,
                name: "changed".into(),
                is_async: false,
                inputs: Vec::new(),
                return_type: returns,
                throws: None,
                takes_self_by_arc: false,
                checksum: None,
                docstring: None,
            })
        };
        let callback = |name: &str| Type::CallbackInterface {
            module_path: MODULE.into(),
            name: name.into(),
        };
        let out = render(vec![
            store,
            record_of("WithMethod", vec![field_of("id", Type::String)]),
            method_of("WithMethod", "open", Some(object_type("Store"))),
            listener("Reaching"),
            trait_method("Reaching", Some(object_type("Store"))),
            listener("Plain"),
            trait_method("Plain", Some(Type::String)),
            record_of("Holder", vec![field_of("listener", callback("Reaching"))]),
            record_of("PlainHolder", vec![field_of("listener", callback("Plain"))]),
        ]);
        assert!(
            out.contains("\nrecord WithMethod contains_object\n"),
            "{out}"
        );
        assert!(out.contains("\nrecord Holder contains_object\n"), "{out}");
        assert!(out.contains("\nrecord PlainHolder\n"), "{out}");
    }

    /// Structural equality that tells apart values `==` conflates or
    /// separates incorrectly for this purpose (`NaN`, `-0.0`).
    fn same(a: &toml::Value, b: &toml::Value) -> bool {
        use toml::Value::*;
        match (a, b) {
            (Float(x), Float(y)) => x.to_bits() == y.to_bits(),
            (Array(x), Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y)),
            (Table(x), Table(y)) => same_table(x, y),
            (Datetime(x), Datetime(y)) => x == y,
            _ => std::mem::discriminant(a) == std::mem::discriminant(b) && a == b,
        }
    }

    fn same_table(a: &toml::Table, b: &toml::Table) -> bool {
        a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
    }

    #[test]
    fn distinct_configs_render_distinct_snapshots() {
        let render_config = |config: &toml::Table| {
            text(
                "",
                &items(Vec::new(), &config_entries(config), "0.31.1", MODULE).unwrap(),
            )
        };
        // Explicit near-collisions.
        let cases = [
            "[a.b]\n",
            "[a]\n",
            "a = []\n",
            "a = [[]]\n",
            "a = {}\n",
            "a = [{}]\n",
            "a = 1\n",
            "a = 1.0\n",
            "a = \"1\"\n",
            "a = \"1.0\"\n",
            "a = true\n",
            "a = \"true\"\n",
            "a = 1979-05-27T07:32:00Z\n",
            "a = 1979-05-27T07:32:00+00:00\n",
            "a = 1979-05-27T07:32:00\n",
            "a = 1979-05-27\n",
            "a = 07:32:00\n",
            "a = \"1979-05-27\"\n",
            "\"a.b\" = 1\n",
            "a.b = 1\n",
            "\"\" = 1\n",
            "a = \"x\\ny\"\n",
            "a = \"x\\\\ny\"\n",
        ];
        let mut seen: Vec<(String, toml::Table)> = Vec::new();
        let mut check = |config: toml::Table| {
            let rendered = render_config(&config);
            for (other_text, other) in &seen {
                if *other_text == rendered {
                    assert!(
                        same_table(other, &config),
                        "{other:?} and {config:?} render to\n{rendered}"
                    );
                }
            }
            seen.push((rendered, config));
        };
        for case in cases {
            check(toml::from_str(case).unwrap());
        }
        for seed in 1..=500_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            check(table(&mut rng, 2));
        }
    }

    /// Small deterministic generator for the round-trip property.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn pick<'a>(&mut self, options: &[&'a str]) -> &'a str {
            options[(self.next() % options.len() as u64) as usize]
        }
    }

    const KEYS: [&str; 14] = [
        "a",
        "a-b",
        "a-c",
        "a.b",
        "",
        " ",
        "a = b",
        "\"q\"",
        "x\\y",
        "\u{fc}n",
        "#h",
        "  lead",
        "tab\tkey",
        "line\nkey",
    ];
    const STRINGS: [&str; 9] = [
        "plain",
        "",
        "two\nlines",
        "crlf\r\nend",
        "\"\"\"",
        " = ",
        "tab\there",
        "\\",
        "\u{2028}",
    ];

    fn value(rng: &mut Rng, depth: u32) -> toml::Value {
        match rng.next() % if depth == 0 { 6 } else { 8 } {
            0 => toml::Value::String(rng.pick(&STRINGS).to_string()),
            1 => toml::Value::Integer((rng.next() % 3) as i64),
            2 => toml::Value::Float(match rng.next() % 4 {
                0 => f64::NAN,
                1 => f64::INFINITY,
                2 => -0.0,
                _ => (rng.next() % 3) as f64,
            }),
            3 => toml::Value::Boolean(rng.next().is_multiple_of(2)),
            4 => toml::Value::Datetime(
                rng.pick(&[
                    "1979-05-27T07:32:00Z",
                    "1979-05-27T07:32:00+00:00",
                    "1979-05-27T07:32:00",
                    "1979-05-27",
                    "07:32:00",
                ])
                .parse()
                .unwrap(),
            ),
            5 => match rng.next() % 3 {
                0 => toml::Value::Array(Vec::new()),
                1 => toml::Value::Table(toml::Table::new()),
                _ => toml::Value::String(rng.pick(&["1", "1.0", "true", "{}", "[]"]).to_string()),
            },
            6 => toml::Value::Array((0..3).map(|_| value(rng, depth - 1)).collect()),
            _ => toml::Value::Table(table(rng, depth - 1)),
        }
    }

    fn table(rng: &mut Rng, depth: u32) -> toml::Table {
        let mut out = toml::Table::new();
        for _ in 0..(rng.next() % 5) {
            out.insert(rng.pick(&KEYS).to_string(), value(rng, depth));
        }
        out
    }

    #[test]
    fn update_then_check_passes_for_generated_configs() {
        for seed in 1..=500_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let config = table(&mut rng, 3);
            assert_update_then_check_passes(&config_entries(&config));
        }
    }

    #[test]
    fn generator_version_reads_the_single_uniffi_bindgen_entry() {
        let lock = "[[package]]\nname = \"uniffi_bindgen\"\nversion = \"0.31.1\"\n";
        assert_eq!(generator_version(lock).unwrap(), "0.31.1");
        assert!(generator_version("").is_err());
        assert!(generator_version(&format!("{lock}{lock}")).is_err());
    }

    #[test]
    fn same_named_items_in_two_crates_do_not_collide() {
        use uniffi_meta::{
            ConstructorMetadata, CustomTypeMetadata, NamespaceMetadata, ObjectTraitImplMetadata,
        };

        let other = "camera_config";
        let metadata = vec![
            Metadata::Namespace(NamespaceMetadata {
                crate_name: MODULE.into(),
                name: MODULE.into(),
            }),
            Metadata::Namespace(NamespaceMetadata {
                crate_name: other.into(),
                name: other.into(),
            }),
            Metadata::Object(ObjectMetadata {
                module_path: format!("{MODULE}::store"),
                name: "Store".into(),
                remote: false,
                imp: ObjectImpl::Struct,
                docstring: None,
            }),
            Metadata::Constructor(ConstructorMetadata {
                module_path: format!("{MODULE}::store"),
                self_name: "Store".into(),
                name: "new".into(),
                is_async: false,
                inputs: vec![FnParamMetadata::simple("path", Type::String)],
                throws: None,
                checksum: None,
                docstring: None,
            }),
            Metadata::Method(MethodMetadata {
                module_path: format!("{MODULE}::store"),
                self_name: "Store".into(),
                name: "local_only".into(),
                is_async: false,
                inputs: Vec::new(),
                return_type: Some(Type::Record {
                    module_path: format!("{other}::models"),
                    name: "Descriptor".into(),
                }),
                throws: None,
                takes_self_by_arc: false,
                checksum: None,
                docstring: None,
            }),
            Metadata::Object(ObjectMetadata {
                module_path: format!("{other}::types"),
                name: "Store".into(),
                remote: false,
                imp: ObjectImpl::Struct,
                docstring: None,
            }),
            Metadata::Method(MethodMetadata {
                module_path: format!("{other}::methods"),
                self_name: "Store".into(),
                name: "other_only".into(),
                is_async: false,
                inputs: Vec::new(),
                return_type: None,
                throws: None,
                takes_self_by_arc: false,
                checksum: None,
                docstring: None,
            }),
            // Local Descriptor has no object; camera_config::Descriptor does.
            Metadata::Record(RecordMetadata {
                module_path: format!("{MODULE}::models"),
                name: "Descriptor".into(),
                remote: false,
                fields: vec![field_of("id", Type::String)],
                docstring: None,
            }),
            Metadata::Record(RecordMetadata {
                module_path: format!("{other}::models"),
                name: "Descriptor".into(),
                remote: false,
                fields: vec![field_of(
                    "store",
                    Type::Object {
                        module_path: format!("{other}::types"),
                        name: "Store".into(),
                        imp: ObjectImpl::Struct,
                    },
                )],
                docstring: None,
            }),
            Metadata::Enum(EnumMetadata {
                module_path: format!("{other}::models"),
                name: "Mode".into(),
                shape: EnumShape::Enum,
                remote: false,
                variants: vec![variant("Read", Vec::new())],
                discr_type: None,
                non_exhaustive: false,
                docstring: None,
            }),
            Metadata::CustomType(CustomTypeMetadata {
                module_path: other.into(),
                name: "Handle".into(),
                builtin: Type::UInt64,
                docstring: None,
            }),
            Metadata::Func(FnMetadata {
                module_path: MODULE.into(),
                name: "version".into(),
                is_async: false,
                inputs: Vec::new(),
                return_type: Some(Type::String),
                throws: None,
                checksum: None,
                docstring: None,
            }),
            Metadata::Func(FnMetadata {
                module_path: format!("{other}::api"),
                name: "version".into(),
                is_async: false,
                inputs: vec![FnParamMetadata {
                    name: "mode".into(),
                    ty: Type::Enum {
                        module_path: format!("{other}::models"),
                        name: "Mode".into(),
                    },
                    by_ref: false,
                    optional: false,
                    default: Some(DefaultValueMetadata::Literal(LiteralMetadata::Enum(
                        "Read".into(),
                        Type::Enum {
                            module_path: format!("{other}::models"),
                            name: "Mode".into(),
                        },
                    ))),
                }],
                return_type: Some(Type::String),
                throws: None,
                checksum: None,
                docstring: None,
            }),
            Metadata::UniffiTrait(UniffiTraitMetadata::Eq {
                eq: MethodMetadata {
                    module_path: other.into(),
                    self_name: "Descriptor".into(),
                    name: "uniffi_trait_eq_eq".into(),
                    is_async: false,
                    inputs: Vec::new(),
                    return_type: None,
                    throws: None,
                    takes_self_by_arc: false,
                    checksum: None,
                    docstring: None,
                },
                ne: MethodMetadata {
                    module_path: other.into(),
                    self_name: "Descriptor".into(),
                    name: "uniffi_trait_eq_ne".into(),
                    is_async: false,
                    inputs: Vec::new(),
                    return_type: None,
                    throws: None,
                    takes_self_by_arc: false,
                    checksum: None,
                    docstring: None,
                },
            }),
            Metadata::CallbackInterface(CallbackInterfaceMetadata {
                module_path: MODULE.into(),
                name: "Listener".into(),
                docstring: None,
            }),
            Metadata::TraitMethod(TraitMethodMetadata {
                module_path: MODULE.into(),
                trait_name: "Listener".into(),
                index: 0,
                name: "on_local".into(),
                is_async: false,
                inputs: Vec::new(),
                return_type: Some(Type::String),
                throws: None,
                takes_self_by_arc: false,
                checksum: None,
                docstring: None,
            }),
            Metadata::CallbackInterface(CallbackInterfaceMetadata {
                module_path: other.into(),
                name: "Listener".into(),
                docstring: None,
            }),
            Metadata::TraitMethod(TraitMethodMetadata {
                module_path: other.into(),
                trait_name: "Listener".into(),
                index: 0,
                name: "on_other".into(),
                is_async: false,
                inputs: Vec::new(),
                return_type: Some(Type::Object {
                    module_path: other.into(),
                    name: "Store".into(),
                    imp: ObjectImpl::Struct,
                }),
                throws: None,
                takes_self_by_arc: false,
                checksum: None,
                docstring: None,
            }),
            Metadata::Record(RecordMetadata {
                module_path: MODULE.into(),
                name: "LocalListenerHolder".into(),
                remote: false,
                fields: vec![field_of(
                    "listener",
                    Type::CallbackInterface {
                        module_path: MODULE.into(),
                        name: "Listener".into(),
                    },
                )],
                docstring: None,
            }),
            Metadata::Record(RecordMetadata {
                module_path: MODULE.into(),
                name: "ForeignListenerHolder".into(),
                remote: false,
                fields: vec![field_of(
                    "listener",
                    Type::CallbackInterface {
                        module_path: other.into(),
                        name: "Listener".into(),
                    },
                )],
                docstring: None,
            }),
            Metadata::ObjectTraitImpl(ObjectTraitImplMetadata {
                ty: object_type("Store"),
                trait_ty: Type::Object {
                    module_path: other.into(),
                    name: "Logger".into(),
                    imp: ObjectImpl::Trait,
                },
            }),
        ];

        let rendered_items = items(metadata, &[], "0.31.1", MODULE).unwrap();
        let snapshot = text("# preamble\n", &rendered_items);

        assert!(
            snapshot.contains("\nnamespace camera_protocol_ffi\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\nnamespace camera_config::camera_config\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\nrecord Descriptor\n  field id: String\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains(
                "\nrecord camera_config::Descriptor contains_object\n  field store: camera_config::Store\n"
            ),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\nrecord LocalListenerHolder\n  field listener: Listener\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains(
                "\nrecord ForeignListenerHolder contains_object\n  field listener: camera_config::Listener\n"
            ),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\ncallback_interface Listener\n  method on_local() -> String\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains(
                "\ncallback_interface camera_config::Listener\n  method on_other() -> camera_config::Store\n"
            ),
            "{snapshot}"
        );
        assert!(
            snapshot.contains(
                "\nobject Store\n  constructor new(path: String)\n  method local_only() -> camera_config::Descriptor\n"
            ),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\nobject camera_config::Store\n  method other_only()\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\ncustom camera_config::Handle = u64\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\nfn version() -> String\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains(
                "\nfn camera_config::version(mode: camera_config::Mode = camera_config::Mode.Read) -> String\n"
            ),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\nuniffi_trait camera_config::Descriptor.Eq\n"),
            "{snapshot}"
        );
        assert!(
            snapshot.contains("\ntrait_impl Store.camera_config::Logger\n"),
            "{snapshot}"
        );

        let parsed = crate::compare::parse(&snapshot).unwrap();
        assert_eq!(parsed, rendered_items);
        assert!(crate::compare::compare(&parsed, &rendered_items).is_empty());
    }

    #[test]
    fn type_moving_to_another_crate_is_reported_as_breaking() {
        let surface_for = |descriptor_module: &str| {
            let rendered = items(
                vec![
                    Metadata::Record(RecordMetadata {
                        module_path: descriptor_module.into(),
                        name: "Descriptor".into(),
                        remote: false,
                        fields: vec![field_of("id", Type::String)],
                        docstring: None,
                    }),
                    Metadata::Func(FnMetadata {
                        module_path: MODULE.into(),
                        name: "read_descriptor".into(),
                        is_async: false,
                        inputs: Vec::new(),
                        return_type: Some(Type::Record {
                            module_path: descriptor_module.into(),
                            name: "Descriptor".into(),
                        }),
                        throws: None,
                        checksum: None,
                        docstring: None,
                    }),
                ],
                &[],
                "0.31.1",
                MODULE,
            )
            .unwrap();
            crate::compare::parse(&text("# preamble\n", &rendered)).unwrap()
        };

        // Moving between submodules of the same crate does not change the snapshot.
        let local_a = surface_for("camera_protocol_ffi::alpha");
        let local_b = surface_for("camera_protocol_ffi::beta");
        assert!(crate::compare::compare(&local_a, &local_b).is_empty());

        // Moving to another crate reports both the moved type and its reference as breaking.
        let foreign_a = surface_for("camera_config::alpha");
        let findings = crate::compare::compare(&local_a, &foreign_a);
        let breaking: Vec<&str> = findings
            .iter()
            .filter(|f| f.severity == crate::compare::Severity::Breaking)
            .map(|f| f.summary.as_str())
            .collect();
        assert_eq!(
            breaking,
            [
                "removed `record Descriptor`",
                "changed `fn read_descriptor`"
            ]
        );

        // Moving between submodules of a foreign crate is also a no-op.
        let foreign_b = surface_for("camera_config::beta");
        assert!(crate::compare::compare(&foreign_a, &foreign_b).is_empty());

        // Moving between two distinct non-primary crates is breaking.
        let third_crate = surface_for("protocol_primitives::models");
        let cross_findings = crate::compare::compare(&foreign_a, &third_crate);
        let cross_breaking: Vec<&str> = cross_findings
            .iter()
            .filter(|f| f.severity == crate::compare::Severity::Breaking)
            .map(|f| f.summary.as_str())
            .collect();
        assert_eq!(
            cross_breaking,
            [
                "removed `record camera_config::Descriptor`",
                "changed `fn read_descriptor`",
            ]
        );
    }
}
