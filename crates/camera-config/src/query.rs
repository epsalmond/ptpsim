//! Compatibility queries the simulator and app both use. All lookups are by the
//! parsed `u16` code so callers don't deal in hex strings.

use crate::model::{
    parse_hex_code, Action, ActionVerb, CameraManifest, Control, Operation, OperationKind,
    Property, PropertyValueDecoder, PropertyValueProfile, PropertyValueProfileRow, SentinelMask,
    Workflow,
};
use crate::predicate::PropView;
use crate::version::VersionScheme;

/// Whether an operation is available, and in the queried workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    /// Supported and listed for this workflow.
    InWorkflow,
    /// Defined by the camera but not for this workflow.
    WrongWorkflow,
    /// Not defined at all.
    Unsupported,
}

/// Availability of an operation across the orthogonal `(connection, mode)` axes
/// plus its runtime prerequisite — the precise reason it is or isn't usable now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Valid in this connection + mode and its `requires` predicate holds.
    Available,
    /// Defined, but not in this mode path.
    WrongMode,
    /// Defined, but not over this connection.
    WrongConnection,
    /// Valid here, but its `requires` prerequisite is unmet by observed state.
    Blocked,
    /// Not defined at all.
    Unavailable,
}

/// Does an operation's `modes` set (path-prefix matched) cover `mode_path`?
/// Empty = valid in all modes. A `Shooting` entry covers `Shooting/Stills`.
pub(crate) fn mode_matches(op_modes: &[String], mode_path: &str) -> bool {
    op_modes.is_empty()
        || op_modes
            .iter()
            .any(|m| mode_path == m || mode_path.starts_with(&format!("{m}/")))
}

impl CameraManifest {
    /// Look up an operation by code regardless of workflow.
    pub fn operation(&self, code: u16) -> Option<&Operation> {
        self.operations
            .iter()
            .find(|(k, _)| parse_hex_code(k) == Some(code))
            .map(|(_, v)| v)
    }

    /// Is `code` supported, and is it valid in `workflow`?
    pub fn supports_operation(&self, workflow: &str, code: u16) -> Support {
        match self.operation(code) {
            None => Support::Unsupported,
            Some(op) if op.kind == OperationKind::AdvertisedOnly => Support::Unsupported,
            Some(op) => {
                if op.workflows.is_empty() || op.workflows.iter().any(|w| w == workflow) {
                    Support::InWorkflow
                } else {
                    Support::WrongWorkflow
                }
            }
        }
    }

    pub fn property(&self, code: u16) -> Option<&Property> {
        self.properties
            .iter()
            .find(|(k, _)| parse_hex_code(k) == Some(code))
            .map(|(_, v)| v)
    }

    /// Resolve the concrete control mechanism for a property in a given mode/
    /// workflow — the "intent → mechanism" lookup the app relies on.
    pub fn control_for(&self, property_code: u16, mode: &str) -> Option<&Control> {
        self.property(property_code)
            .and_then(|p| p.controls.get(mode))
    }

    /// Human label for a property value, if the manifest defines one.
    pub fn value_label(&self, property_code: u16, value: i64) -> Option<&str> {
        self.property(property_code)
            .and_then(|p| p.static_value_label(value))
    }

    /// Decode a raw property value to a presentation label. Exact manifest rows
    /// win. Sentinel metadata and the optional numeric decoder handle values
    /// that do not have authored rows.
    pub fn decode_property_label(&self, property_code: u16, raw: i64) -> Option<String> {
        let p = self.property(property_code)?;
        if let Some(label) = p.static_value_label(raw) {
            return Some(label.to_string());
        }
        for sentinel in p.encoding_masks() {
            let equals = sentinel.equals.unwrap_or(sentinel.mask);
            if raw & sentinel.mask != equals {
                continue;
            }
            let base_raw = raw & !sentinel.mask;
            let base_label = p
                .static_value_label(base_raw)
                .map(str::to_string)
                .or_else(|| p.decode_algorithmically(base_raw));
            let Some(base_label) = base_label else {
                continue;
            };
            return Some(format!("{} {base_label}", sentinel.label_prefix));
        }
        p.decode_algorithmically(raw)
    }

    /// Encode a presentation label to its raw property value. Exact manifest
    /// rows win; if absent, a generic sentinel/mask descriptor can combine the
    /// sentinel bits with the raw value of the label suffix, and an invertible
    /// numeric decoder handles unauthored numeric labels.
    pub fn encode_property_raw(&self, property_code: u16, label: &str) -> Option<i64> {
        let p = self.property(property_code)?;
        if let Some(raw) = p.raw_for_label(label) {
            return Some(raw);
        }
        let masks = p.encoding_masks();
        for sentinel in &masks {
            let prefix = sentinel.label_prefix.as_str();
            let Some(base_label) = label.strip_prefix(prefix).and_then(|s| s.strip_prefix(' '))
            else {
                continue;
            };
            let Some(base_raw) = p
                .raw_for_label(base_label)
                .or_else(|| p.encode_algorithmically(base_label))
            else {
                continue;
            };
            if masks
                .iter()
                .any(|mask| base_raw & mask.mask == mask.equals.unwrap_or(mask.mask))
            {
                continue;
            }
            if base_raw & sentinel.mask != 0 {
                continue;
            }
            return Some(base_raw | sentinel.equals.unwrap_or(sentinel.mask));
        }
        p.encode_algorithmically(label)
    }

    /// Resolve the scoped value profile for a property. Exact connection and
    /// mode matches win; an empty axis is a wildcard, and a profile mode covers
    /// child mode paths the same way operation gates do.
    pub fn value_profile_for(
        &self,
        property_code: u16,
        connection: &str,
        mode: &str,
    ) -> Option<&PropertyValueProfile> {
        self.property(property_code)
            .and_then(|p| p.value_profile_for(connection, mode))
    }

    pub fn workflow(&self, id: &str) -> Option<&Workflow> {
        self.workflows.get(id)
    }

    /// Resolve a named action on a connection. The closed `ActionVerb` enum
    /// gates new verbs to schema PRs; if a connection doesn't declare an
    /// action for this verb, returns `None` and the caller surfaces it as
    /// "not supported here" (e.g. `ActionVerb::Shutter` on a read-only
    /// transport). Mode-gating against the action's `mode:` field is the
    /// caller's responsibility — same pattern as `control_for`. See
    /// `docs/plans/action-verbs.md`.
    pub fn action(&self, connection: &str, verb: ActionVerb) -> Option<&Action> {
        self.connections.get(connection)?.actions.get(&verb)
    }
}

impl Property {
    pub fn value_profile_for(&self, connection: &str, mode: &str) -> Option<&PropertyValueProfile> {
        self.value_profiles
            .iter()
            .filter(|profile| {
                profile.connection.as_ref().is_none_or(|c| c == connection)
                    && profile
                        .mode
                        .as_ref()
                        .is_none_or(|m| mode == m || mode.starts_with(&format!("{m}/")))
            })
            .max_by_key(|profile| {
                (
                    profile.connection.is_some(),
                    profile.mode.as_ref().map(|m| m.len()).unwrap_or(0),
                )
            })
    }

    pub fn profile_row_for_write<'a>(
        &'a self,
        profile: &'a PropertyValueProfile,
        raw: i64,
    ) -> Option<&'a PropertyValueProfileRow> {
        profile
            .rows
            .iter()
            .find(|row| row.raw == raw || row.aliases.contains(&raw))
    }

    pub fn encoding_masks(&self) -> Vec<&SentinelMask> {
        let Some(enc) = &self.value_encoding else {
            return Vec::new();
        };
        let mut masks = Vec::new();
        if let Some(sentinel) = &enc.sentinel {
            masks.push(sentinel);
        }
        for mask in &enc.masks {
            if !masks.iter().any(|existing| {
                existing.mask == mask.mask
                    && existing.equals == mask.equals
                    && existing.label_prefix == mask.label_prefix
            }) {
                masks.push(mask);
            }
        }
        masks
    }

    /// Whether this property has no current value in the given scope (#464).
    /// Evaluates each `valueless` disposition's connection/mode/predicate.
    pub fn is_valueless(&self, connection: &str, mode: Option<&str>, observed: &PropView) -> bool {
        self.dispositions.iter().any(|d| {
            d.disposition == crate::model::PropertyDispositionKind::Valueless
                && disposition_scope_matches(
                    &d.connections,
                    &d.modes,
                    &d.when,
                    connection,
                    mode,
                    observed,
                )
        })
    }

    /// Whether writes to this property are silently refused in the given scope (#465).
    pub fn is_write_silent_refusal(
        &self,
        connection: &str,
        mode: Option<&str>,
        observed: &PropView,
    ) -> bool {
        self.dispositions.iter().any(|d| {
            d.disposition == crate::model::PropertyDispositionKind::SilentRefusal
                && disposition_scope_matches(
                    &d.connections,
                    &d.modes,
                    &d.when,
                    connection,
                    mode,
                    observed,
                )
        })
    }

    /// Matching descriptor disposition (`DescriptorUnsupported` or
    /// `DescriptorEmptyPayload`) for `GetDevicePropDesc` in the given scope.
    ///
    /// When multiple descriptor dispositions match the same scope, the first
    /// matching entry in declaration order wins.
    pub fn descriptor_disposition(
        &self,
        connection: &str,
        mode: Option<&str>,
        observed: &PropView,
    ) -> Option<crate::model::PropertyDispositionKind> {
        self.dispositions.iter().find_map(|d| {
            (matches!(
                d.disposition,
                crate::model::PropertyDispositionKind::DescriptorUnsupported
                    | crate::model::PropertyDispositionKind::DescriptorEmptyPayload
            ) && disposition_scope_matches(
                &d.connections,
                &d.modes,
                &d.when,
                connection,
                mode,
                observed,
            ))
            .then_some(d.disposition)
        })
    }

    /// Whether direct `GetDevicePropDesc` yields no usable descriptor for this
    /// property in the given scope (either `DescriptorUnsupported` or
    /// `DescriptorEmptyPayload`).
    ///
    /// Both variants mean direct `GetDevicePropDesc` cannot supply a parseable
    /// `DevicePropDesc` dataset, so keeping this predicate true for both lets
    /// skip-decision callers (including the FFI query tracked in #658) handle
    /// both uniformly. Callers that distinguish the `0x200a` vs empty `0x2001`
    /// wire replies use [`Property::descriptor_disposition`] or
    /// [`Property::is_descriptor_empty_payload`].
    pub fn is_descriptor_unsupported(
        &self,
        connection: &str,
        mode: Option<&str>,
        observed: &PropView,
    ) -> bool {
        self.descriptor_disposition(connection, mode, observed)
            .is_some()
    }

    /// Whether `GetDevicePropDesc` returns OK (0x2001) with a 0-byte payload
    /// for this property in the given scope.
    pub fn is_descriptor_empty_payload(
        &self,
        connection: &str,
        mode: Option<&str>,
        observed: &PropView,
    ) -> bool {
        self.descriptor_disposition(connection, mode, observed)
            == Some(crate::model::PropertyDispositionKind::DescriptorEmptyPayload)
    }

    /// Non-OK response code when direct `GetDevicePropValue` is refused in the given scope.
    pub fn direct_read_refusal_code(
        &self,
        connection: &str,
        mode: Option<&str>,
        observed: &PropView,
    ) -> Option<u16> {
        self.dispositions.iter().find_map(|d| {
            (d.disposition == crate::model::PropertyDispositionKind::DirectReadRefused
                && disposition_scope_matches(
                    &d.connections,
                    &d.modes,
                    &d.when,
                    connection,
                    mode,
                    observed,
                ))
            .then(|| d.response_code.as_deref().and_then(parse_hex_code))
            .flatten()
        })
    }

    /// Non-OK response code when direct `SetDevicePropValue` is refused in the given scope.
    pub fn direct_write_refusal_code(
        &self,
        connection: &str,
        mode: Option<&str>,
        observed: &PropView,
    ) -> Option<u16> {
        self.dispositions.iter().find_map(|d| {
            (d.disposition == crate::model::PropertyDispositionKind::DirectWriteRefused
                && disposition_scope_matches(
                    &d.connections,
                    &d.modes,
                    &d.when,
                    connection,
                    mode,
                    observed,
                ))
            .then(|| d.response_code.as_deref().and_then(parse_hex_code))
            .flatten()
        })
    }

    fn static_value_label(&self, value: i64) -> Option<&str> {
        self.value_rows
            .iter()
            .find(|row| row.raw == value)
            .map(|row| row.label.as_str())
            .or_else(|| self.labels.get(&value.to_string()).map(|s| s.as_str()))
    }

    fn decode_algorithmically(&self, raw: i64) -> Option<String> {
        match self.value_encoding.as_ref()?.decoder.as_ref()? {
            PropertyValueDecoder::Integer { min, max } => {
                if min.is_some_and(|min| raw < min) || max.is_some_and(|max| raw > max) {
                    return None;
                }
                Some(raw.to_string())
            }
            PropertyValueDecoder::ShutterSpeed {
                fraction_mask,
                scale,
            } => {
                if *fraction_mask <= 0 || *scale <= 0 || raw < 0 {
                    return None;
                }
                if raw & fraction_mask == *fraction_mask {
                    let scaled_denominator = raw & !fraction_mask;
                    if scaled_denominator <= 0 || scaled_denominator % scale != 0 {
                        return None;
                    }
                    Some(format!("1/{}", scaled_denominator / scale))
                } else if raw & fraction_mask == 0 {
                    format_scaled_decimal(raw, *scale).map(|seconds| format!("{seconds}\""))
                } else {
                    None
                }
            }
            PropertyValueDecoder::FNumber { scale } => {
                if *scale <= 0 || raw <= 0 {
                    return None;
                }
                format_fnumber(raw, *scale)
            }
        }
    }

    fn encode_algorithmically(&self, label: &str) -> Option<i64> {
        match self.value_encoding.as_ref()?.decoder.as_ref()? {
            PropertyValueDecoder::Integer { .. } | PropertyValueDecoder::ShutterSpeed { .. } => {
                None
            }
            PropertyValueDecoder::FNumber { scale } => parse_fnumber(label, *scale),
        }
    }

    fn raw_for_label(&self, label: &str) -> Option<i64> {
        self.value_rows
            .iter()
            .find(|row| row.label == label)
            .map(|row| row.raw)
            .or_else(|| {
                self.labels
                    .iter()
                    .find(|(_, v)| v.as_str() == label)
                    .and_then(|(raw, _)| raw.parse::<i64>().ok())
            })
    }
}

fn format_scaled_decimal(raw: i64, scale: i64) -> Option<String> {
    let decimal_places = scale.checked_ilog10()? as usize;
    if 10_i64.checked_pow(decimal_places as u32)? != scale {
        return None;
    }
    let whole = raw / scale;
    let remainder = raw % scale;
    if remainder == 0 {
        return Some(whole.to_string());
    }
    let mut fraction = format!("{remainder:0decimal_places$}");
    while fraction.ends_with('0') {
        fraction.pop();
    }
    Some(format!("{whole}.{fraction}"))
}

fn format_fnumber(raw: i64, scale: i64) -> Option<String> {
    let decimal_places = scale.checked_ilog10()? as usize;
    if 10_i64.checked_pow(decimal_places as u32)? != scale {
        return None;
    }
    let whole = raw / scale;
    let remainder = raw % scale;
    if remainder == 0 {
        return if whole < 10 {
            Some(format!("F{whole}.0"))
        } else {
            Some(format!("F{whole}"))
        };
    }
    let mut fraction = format!("{remainder:0decimal_places$}");
    while fraction.ends_with('0') {
        fraction.pop();
    }
    Some(format!("F{whole}.{fraction}"))
}

fn parse_fnumber(label: &str, scale: i64) -> Option<i64> {
    if scale <= 0 {
        return None;
    }
    let decimal_places = scale.checked_ilog10()? as usize;
    if 10_i64.checked_pow(decimal_places as u32)? != scale {
        return None;
    }

    let rest = label.strip_prefix('F')?;
    let mut parts = rest.split('.');
    let whole_str = parts.next()?;
    let frac_str = parts.next();
    if parts.next().is_some() {
        return None;
    }

    if whole_str.is_empty()
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
        || (whole_str.len() > 1 && whole_str.starts_with('0'))
    {
        return None;
    }
    let whole = whole_str.parse::<i64>().ok()?;
    let scaled_whole = whole.checked_mul(scale)?;

    let scaled_frac = match frac_str {
        None => 0,
        Some(frac) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            if decimal_places == 0 {
                // `format_fnumber` emits `F2.0` for values below 10 even at scale 1.
                if frac != "0" {
                    return None;
                }
                0
            } else {
                if frac.len() > decimal_places {
                    return None;
                }
                let frac_value = frac.parse::<i64>().ok()?;
                let pad_factor = 10_i64.checked_pow((decimal_places - frac.len()) as u32)?;
                frac_value.checked_mul(pad_factor)?
            }
        }
    };

    let raw = scaled_whole.checked_add(scaled_frac)?;
    if raw <= 0 {
        return None;
    }
    Some(raw)
}

/// Does a disposition's scope cover the current connection, mode, and observed
/// state? All three axes are intersected; an empty `connections` or `modes` set
/// means "all". `mode` is `None` before any mode has been detected: a
/// disposition that names modes cannot be shown to apply yet, so it does not
/// match, mirroring the predetect split in operation availability (#407).
fn disposition_scope_matches(
    connections: &[String],
    modes: &[String],
    when: &Option<crate::predicate::Predicate>,
    connection: &str,
    mode: Option<&str>,
    observed: &PropView,
) -> bool {
    if !connections.is_empty() && !connections.iter().any(|c| c == connection) {
        return false;
    }
    match mode {
        Some(mode) if !mode_matches(modes, mode) => return false,
        None if !modes.is_empty() => return false,
        _ => {}
    }
    if let Some(pred) = when {
        if !pred.eval(observed) {
            return false;
        }
    }
    true
}

impl CameraManifest {
    /// The response a simulator state declares for operation `code`, or `None`
    /// when no active state covers this request (MANIFEST_SCHEMA §11.32).
    /// `active` holds the names of the active states. The loader rejects
    /// overlapping responses for one operation, so at most one entry matches.
    /// `mode` is the detected mode, or `None` before detection, using the same
    /// scope rules as dispositions.
    pub fn state_response(
        &self,
        active: &std::collections::BTreeSet<String>,
        connection: &str,
        mode: Option<&str>,
        code: u16,
    ) -> Option<u16> {
        let no_observed_values = PropView::new();
        active
            .iter()
            .filter_map(|name| self.states.get(name))
            .flat_map(|state| &state.responses)
            .find(|response| {
                parse_hex_code(&response.operation) == Some(code)
                    && disposition_scope_matches(
                        &response.connections,
                        &response.modes,
                        &None,
                        connection,
                        mode,
                        &no_observed_values,
                    )
            })
            .and_then(|response| parse_hex_code(&response.response))
    }
}

impl Operation {
    /// Whether this operation's effects and emits are silently suppressed in the
    /// given scope (#465). Evaluates each `silentRefusal` disposition.
    pub fn is_silent_refusal(
        &self,
        connection: &str,
        mode: Option<&str>,
        observed: &PropView,
    ) -> bool {
        self.dispositions.iter().any(|d| {
            d.disposition == crate::model::OperationDispositionKind::SilentRefusal
                && disposition_scope_matches(
                    &d.connections,
                    &d.modes,
                    &d.when,
                    connection,
                    mode,
                    observed,
                )
        })
    }
}

/// Orthogonal-axis queries (decisions #4–#8): gating intersects connection × mode
/// and evaluates `requires`/`detect` predicates over client-supplied observed
/// state. All side-effect-free; the engine does no I/O.
impl CameraManifest {
    /// Is `code` usable over `connection` in `mode_path`, given `observed`
    /// property values? Intersects the operation's `connections` and `modes`
    /// sets, then evaluates its `requires` predicate.
    pub fn operation_available(
        &self,
        connection: &str,
        mode_path: &str,
        code: u16,
        observed: &PropView,
    ) -> Availability {
        self.evaluate_availability(connection, Some(mode_path), code, observed)
    }

    /// Availability exactly as the simulator's dispatcher applies the catalog
    /// (#407). `mode` is the detected mode, or `None` before detection. An
    /// operation absent from the catalog is not gated. `GetDeviceInfo`,
    /// `OpenSession`, and `CloseSession` are session bootstrap operations a
    /// camera answers regardless of catalog context. The three property-access
    /// operations skip the mode axis: the property surface is modeled per
    /// property (`access`, `requiresGate`), and the catalog's mode rows for
    /// those standard operations are transport observations, not refusals.
    /// The engine and the load-time simulator-state check both use this rule.
    pub fn dispatch_availability(
        &self,
        connection: &str,
        mode: Option<&str>,
        code: u16,
        observed: &PropView,
    ) -> Availability {
        use ptp_core::codes::op;
        if self.operation(code).is_none()
            || matches!(
                code,
                op::GET_DEVICE_INFO | op::OPEN_SESSION | op::CLOSE_SESSION
            )
        {
            return Availability::Available;
        }
        let property_access = matches!(
            code,
            op::GET_DEVICE_PROP_DESC | op::GET_DEVICE_PROP_VALUE | op::SET_DEVICE_PROP_VALUE
        );
        match mode {
            Some(mode) if !property_access => {
                self.operation_available(connection, mode, code, observed)
            }
            _ => self.operation_available_predetect(connection, code, observed),
        }
    }

    /// Availability before any workflow mode is detected: the connection,
    /// kind, and `requires` axes still gate, but the mode axis is
    /// unconstrained (#407). Some transports never flip a mode selector at
    /// all (PCSS enters transfer implicitly), and a fresh session has no
    /// detected mode — refusing ops off a guessed fallback mode would invent
    /// a persona the evidence doesn't assert.
    pub fn operation_available_predetect(
        &self,
        connection: &str,
        code: u16,
        observed: &PropView,
    ) -> Availability {
        self.evaluate_availability(connection, None, code, observed)
    }

    fn evaluate_availability(
        &self,
        connection: &str,
        mode_path: Option<&str>,
        code: u16,
        observed: &PropView,
    ) -> Availability {
        let Some(op) = self.operation(code) else {
            return Availability::Unavailable;
        };
        if op.kind == OperationKind::AdvertisedOnly {
            return Availability::Unavailable;
        }
        if !op.connections.is_empty() && !op.connections.iter().any(|c| c == connection) {
            return Availability::WrongConnection;
        }
        if let Some(mode_path) = mode_path {
            if !mode_matches(op.modes_for_connection(connection), mode_path) {
                return Availability::WrongMode;
            }
        }
        if let Some(req) = &op.requires {
            if !req.eval(observed) {
                return Availability::Blocked;
            }
        }
        Availability::Available
    }

    /// Connection ids available under `firmware` (a connection with an
    /// `availableWhen` firmware range is filtered by [`VersionScheme`]). An
    /// unconditional connection is always listed.
    pub fn connections_available(&self, firmware: &str, scheme: VersionScheme) -> Vec<&str> {
        self.connections
            .iter()
            .filter(|(_, c)| {
                c.available_when
                    .as_ref()
                    .is_none_or(|w| w.matches(firmware, scheme))
            })
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Which mode does `observed` put the camera in on `connection`? Scoped
    /// predicates (`detectByConnection[connection]`, or `detect` when
    /// `detectConnections` includes `connection`) are evaluated first and
    /// outrank unscoped `detect` predicates. Within each group the first path
    /// in BTreeMap order wins (MANIFEST_SCHEMA §11.34). `None` means no
    /// predicate holds, and the client should fall back to a picker over the
    /// keys of `modes`.
    pub fn detect_mode(&self, connection: &str, observed: &PropView) -> Option<&str> {
        let scoped = self.modes.iter().find(|(_, mode)| {
            if let Some(predicate) = mode.detect_by_connection.get(connection) {
                predicate.eval(observed)
            } else {
                mode.detect_connections.iter().any(|id| id == connection)
                    && mode.detect.as_ref().is_some_and(|p| p.eval(observed))
            }
        });
        if let Some((path, _)) = scoped {
            return Some(path.as_str());
        }
        self.modes
            .iter()
            .find(|(_, mode)| {
                mode.detect_connections.is_empty()
                    && mode.detect.as_ref().is_some_and(|p| p.eval(observed))
            })
            .map(|(path, _)| path.as_str())
    }

    /// Like [`Self::operation_available`], but also returns a [`ResolutionTrace`]
    /// explaining the decision (the gating checks + the `requires` predicate's leaf
    /// evaluations) — for telemetry / config iteration. Same outcome as the fast path.
    pub fn operation_available_explained(
        &self,
        connection: &str,
        mode_path: &str,
        code: u16,
        observed: &PropView,
    ) -> (Availability, crate::trace::ResolutionTrace) {
        use crate::trace::ResolutionTrace;
        let mut connection_ok = false;
        let mut mode_ok = false;
        let mut requires = None;

        let (availability, reason) = match self.operation(code) {
            None => (
                Availability::Unavailable,
                format!("operation 0x{code:04x} is not defined"),
            ),
            Some(op) => {
                if op.kind == OperationKind::AdvertisedOnly {
                    return (
                        Availability::Unavailable,
                        ResolutionTrace {
                            query: "operation_available".to_string(),
                            connection: connection.to_string(),
                            mode: mode_path.to_string(),
                            op: code,
                            outcome: format!("{:?}", Availability::Unavailable),
                            connection_ok: false,
                            mode_ok: false,
                            requires: None,
                            reason: "operation is advertisedOnly, not executable".to_string(),
                        },
                    );
                }
                connection_ok =
                    op.connections.is_empty() || op.connections.iter().any(|c| c == connection);
                let modes = op.modes_for_connection(connection);
                mode_ok = mode_matches(modes, mode_path);
                requires = op.requires.as_ref().map(|p| p.explain(observed));
                if !connection_ok {
                    (
                        Availability::WrongConnection,
                        format!("op valid over {:?}, not '{connection}'", op.connections),
                    )
                } else if !mode_ok {
                    (
                        Availability::WrongMode,
                        format!("op valid in modes {:?}, not '{mode_path}'", modes),
                    )
                } else if requires.as_ref().is_some_and(|r| !r.passed) {
                    (
                        Availability::Blocked,
                        "requires prerequisite unmet (see trace leaves)".to_string(),
                    )
                } else {
                    (Availability::Available, "available".to_string())
                }
            }
        };

        let trace = ResolutionTrace {
            query: "operation_available".to_string(),
            connection: connection.to_string(),
            mode: mode_path.to_string(),
            op: code,
            outcome: format!("{availability:?}"),
            connection_ok,
            mode_ok,
            requires,
            reason,
        };
        (availability, trace)
    }

    /// Capabilities in effect at `mode_path`, inheriting from ancestor paths
    /// (`Shooting` caps apply under `Shooting/Stills`). Order: root→leaf.
    pub fn capabilities(&self, mode_path: &str) -> Vec<&str> {
        let mut caps = Vec::new();
        let mut acc = String::new();
        for seg in mode_path.split('/') {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            if let Some(m) = self.modes.get(&acc) {
                caps.extend(m.capabilities.iter().map(|s| s.as_str()));
            }
        }
        caps
    }
}

#[cfg(test)]
mod orthogonal_tests {
    use super::*;
    use crate::predicate::PropView;

    const M: &str = r#"
schema: camera-config/v1
camera: { manufacturer: FUJIFILM, model: GFX100 II, firmware: "2.30" }
operations:
  "0x902d": { name: StepFNumber, modes: [Shooting/Stills], connections: [xlv-http] }
  "0x9000": { name: raw_0x9000, kind: advertisedOnly, modes: [Shooting/Stills], connections: [xlv-http] }
  "0x1007": { name: GetObjectHandles, modes: [ImageTransfer] }
  "0x101c":
    name: InitiateOpenCapture
    modes: [Shooting]
    requires: { prop: "0xd212", mask: 0x00ff, ne: 0 }
modes:
  Shooting: { capabilities: [exposureControl] }
  Shooting/Stills: { capabilities: [liveView], detect: { prop: "0xdf01", eq: 0x1600 } }
  ImageTransfer: { detect: { prop: "0xdf01", eq: 0x1400 } }
connections:
  xlv-http: { kind: http }
  instax-printer: { ref: instax-printer, availableWhen: { firmware: { lt: "2.40" } } }
"#;

    fn m() -> CameraManifest {
        CameraManifest::from_yaml(M).unwrap()
    }

    #[test]
    fn gating_intersects_connection_and_mode() {
        let m = m();
        let any = PropView::new();
        // StepFNumber: valid in Shooting/Stills over xlv-http.
        assert_eq!(
            m.operation_available("xlv-http", "Shooting/Stills", 0x902d, &any),
            Availability::Available
        );
        // Wrong mode.
        assert_eq!(
            m.operation_available("xlv-http", "ImageTransfer", 0x902d, &any),
            Availability::WrongMode
        );
        // Wrong connection.
        assert_eq!(
            m.operation_available("usb", "Shooting/Stills", 0x902d, &any),
            Availability::WrongConnection
        );
        // Unknown op.
        assert_eq!(
            m.operation_available("xlv-http", "Shooting/Stills", 0x9999, &any),
            Availability::Unavailable
        );
        assert_eq!(
            m.operation_available("xlv-http", "Shooting/Stills", 0x9000, &any),
            Availability::Unavailable
        );
        assert_eq!(m.supports_operation("", 0x9000), Support::Unsupported);
        let (availability, trace) =
            m.operation_available_explained("xlv-http", "Shooting/Stills", 0x9000, &any);
        assert_eq!(availability, Availability::Unavailable);
        assert!(trace.reason.contains("advertisedOnly"));
    }

    fn disposition_manifest() -> CameraManifest {
        CameraManifest::from_yaml(
            r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
properties:
  "0x5010":
    name: exposureBias
    type: i16
    dispositions:
      - disposition: valueless
        connections: [usb]
        modes: ["shooting/stills"]
        when: { prop: "0x500e", eq: 1 }
  "0x500a":
    name: focusMode
    type: u16
    dispositions: [{ disposition: silentRefusal }]
"#,
        )
        .unwrap()
    }

    #[test]
    fn disposition_scope_intersects_connection_mode_and_predicate() {
        let m = disposition_manifest();
        let bias = m.property(0x5010).unwrap();
        let focus = m.property(0x500a).unwrap();
        let manual = PropView::new().with(0x500e, 1);
        let aperture = PropView::new().with(0x500e, 3);

        // An empty scope matches everything, including before mode detection.
        assert!(focus.is_write_silent_refusal("usb", Some("shooting/stills"), &manual));
        assert!(focus.is_write_silent_refusal("xlv-http", None, &PropView::new()));

        // All three axes must hold.
        assert!(bias.is_valueless("usb", Some("shooting/stills"), &manual));
        assert!(
            !bias.is_valueless("xlv-http", Some("shooting/stills"), &manual),
            "non-matching connection"
        );
        assert!(
            !bias.is_valueless("usb", Some("imageImport"), &manual),
            "non-matching mode"
        );
        assert!(
            !bias.is_valueless("usb", Some("shooting/stills"), &aperture),
            "predicate false"
        );

        // Mode paths match by path segment, not string prefix.
        assert!(bias.is_valueless("usb", Some("shooting/stills/manual"), &manual));
        assert!(
            !bias.is_valueless("usb", Some("shooting/still"), &manual),
            "a near-miss segment is not a prefix match"
        );

        // Before detection a mode-scoped disposition cannot be shown to apply.
        assert!(
            !bias.is_valueless("usb", None, &manual),
            "mode-scoped disposition must not match off a guessed mode"
        );
    }

    #[test]
    fn mode_prefix_inheritance() {
        let m = m();
        let any = PropView::new();
        // 0x101c declares modes:[Shooting]; valid under the child Shooting/Stills.
        // requires 0xd212 low byte != 0:
        let ready = PropView::new().with(0xd212, 0x01);
        assert_eq!(
            m.operation_available("xlv-http", "Shooting/Stills", 0x101c, &ready),
            Availability::Available
        );
        // Prerequisite unmet -> Blocked, not WrongMode.
        assert_eq!(
            m.operation_available("xlv-http", "Shooting/Stills", 0x101c, &any),
            Availability::Blocked
        );
    }

    #[test]
    fn detect_mode_and_capabilities() {
        let m = m();
        assert_eq!(
            m.detect_mode("xlv-http", &PropView::new().with(0xdf01, 0x1600)),
            Some("Shooting/Stills")
        );
        assert_eq!(
            m.detect_mode("xlv-http", &PropView::new().with(0xdf01, 0x1400)),
            Some("ImageTransfer")
        );
        assert_eq!(
            m.detect_mode("xlv-http", &PropView::new().with(0xdf01, 0x9999)),
            None
        );
        // Inherited capability + own capability.
        let caps = m.capabilities("Shooting/Stills");
        assert!(caps.contains(&"exposureControl")); // from Shooting
        assert!(caps.contains(&"liveView")); // from Shooting/Stills
    }

    /// Stills is detected everywhere from the function mode. Video is scoped
    /// to `app` and also needs the selector. `a/scoped` and `z/scoped` are two
    /// scoped modes on `app` that both match when 0xd001 is 7.
    fn scoped_detection() -> CameraManifest {
        CameraManifest::from_yaml(
            r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  app: { kind: ptpip, modes: [shooting/stills, shooting/video, a/scoped, z/scoped] }
  tether: { kind: ptpip }
properties:
  "0xdf01": { name: functionMode, type: u16 }
  "0xd246": { name: selector, type: u8 }
  "0xd001": { name: other, type: u8 }
modes:
  shooting/stills: { detect: { prop: "0xdf01", eq: 0x16 } }
  shooting/video:
    detect: { all: [ { prop: "0xdf01", eq: 0x16 }, { prop: "0xd246", eq: 1 } ] }
    detectConnections: [app]
  z/scoped: { detect: { prop: "0xd001", eq: 7 }, detectConnections: [app] }
  a/scoped: { detect: { prop: "0xd001", eq: 7 }, detectConnections: [app] }
"#,
        )
        .unwrap()
    }

    #[test]
    fn scoped_detection_outranks_unscoped_detection() {
        let m = scoped_detection();
        let video = PropView::new().with(0xdf01, 0x16).with(0xd246, 1);
        assert_eq!(m.detect_mode("app", &video), Some("shooting/video"));
        let stills = PropView::new().with(0xdf01, 0x16).with(0xd246, 0);
        assert_eq!(m.detect_mode("app", &stills), Some("shooting/stills"));
    }

    #[test]
    fn scoped_detection_is_ignored_on_another_connection() {
        let m = scoped_detection();
        let video = PropView::new().with(0xdf01, 0x16).with(0xd246, 1);
        assert_eq!(m.detect_mode("tether", &video), Some("shooting/stills"));
        assert_eq!(m.detect_mode("", &video), Some("shooting/stills"));
    }

    #[test]
    fn unobserved_scoped_property_falls_back_to_unscoped_detection() {
        let m = scoped_detection();
        let no_selector = PropView::new().with(0xdf01, 0x16);
        assert_eq!(m.detect_mode("app", &no_selector), Some("shooting/stills"));
    }

    #[test]
    fn two_scoped_matches_resolve_by_path_order() {
        let m = scoped_detection();
        let both = PropView::new().with(0xdf01, 0x16).with(0xd001, 7);
        assert_eq!(m.detect_mode("app", &both), Some("a/scoped"));
    }

    #[test]
    fn detect_by_connection_and_modes_by_connection_scope_independently() {
        let m = CameraManifest::from_yaml(
            r#"
schema: camera-config/v1
camera: { manufacturer: Test, model: Test, firmware: "1" }
connections:
  app: { kind: ptpip, modes: [shooting/stills, shooting/video] }
  wireless-tether: { kind: ptpip, modes: [shooting/stills, shooting/video] }
  usb: { kind: usb, modes: [shooting/stills] }
properties:
  "0xdf01": { name: functionMode, type: u16 }
  "0xd246": { name: appSelector, type: u8 }
  "0xd037": { name: tetherSelector, type: u16 }
modes:
  shooting/stills:
    detect: { prop: "0xdf01", eq: 0x16 }
    detectByConnection:
      wireless-tether: { prop: "0xd037", eq: 1 }
  shooting/video:
    detectByConnection:
      app: { all: [ { prop: "0xdf01", eq: 0x16 }, { prop: "0xd246", eq: 1 } ] }
      wireless-tether: { prop: "0xd037", eq: 257 }
operations:
  "0x100e":
    name: InitiateCapture
    modes: [shooting/stills]
    modesByConnection:
      wireless-tether: [shooting/stills, shooting/video]
    connections: [app, wireless-tether]
"#,
        )
        .unwrap();

        let app_video = PropView::new().with(0xdf01, 0x16).with(0xd246, 1);
        assert_eq!(m.detect_mode("app", &app_video), Some("shooting/video"));
        assert_eq!(
            m.detect_mode("wireless-tether", &app_video),
            Some("shooting/stills")
        );
        assert_eq!(m.detect_mode("usb", &app_video), Some("shooting/stills"));

        let pcss_video = PropView::new().with(0xd037, 257);
        assert_eq!(
            m.detect_mode("wireless-tether", &pcss_video),
            Some("shooting/video")
        );
        assert_eq!(m.detect_mode("app", &pcss_video), None);

        let pcss_stills = PropView::new().with(0xd037, 1);
        assert_eq!(
            m.detect_mode("wireless-tether", &pcss_stills),
            Some("shooting/stills")
        );

        let empty = PropView::new();
        assert_eq!(
            m.operation_available("app", "shooting/video", 0x100e, &empty),
            Availability::WrongMode
        );
        assert_eq!(
            m.operation_available("wireless-tether", "shooting/video", 0x100e, &empty),
            Availability::Available
        );
        let (avail, trace) =
            m.operation_available_explained("wireless-tether", "shooting/video", 0x100e, &empty);
        assert_eq!(avail, Availability::Available);
        assert!(trace.mode_ok);
    }

    #[test]
    fn instax_connection_gated_by_firmware() {
        let m = m();
        let s = VersionScheme::DottedInt;
        assert!(m
            .connections_available("2.30", s)
            .contains(&"instax-printer"));
        assert!(!m
            .connections_available("2.40", s)
            .contains(&"instax-printer"));
        // xlv-http is unconditional.
        assert!(m.connections_available("2.40", s).contains(&"xlv-http"));
    }
}
