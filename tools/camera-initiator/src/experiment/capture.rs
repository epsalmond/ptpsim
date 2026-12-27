use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use camera_protocol_ffi::{
    parse_device_info, parse_device_prop_desc, parse_device_prop_desc_list, parse_record_stream,
    ActionVerb, Availability, ConfigStore, PtpExecutorTransport, PtpFraming,
};
use ptp_core::codes::datatype_code::UINT16;

use super::{
    catalog, read_request, reduced_ptp_device_version, Framing, Measurement, Plan, Shape, Status,
    Step, Target, TargetKind, Transport, OK,
};
use crate::probe::exchange_single_data_frame;
use crate::transport::current_platform;

const READ_DEADLINE: Duration = Duration::from_secs(3);
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

pub fn validate_connection(
    plan: &Plan,
    store: &ConfigStore,
    target: &Target,
) -> Result<PtpFraming> {
    if plan.ceremony.framing == Framing::Transaction {
        bail!("daemon-attached reads use the typed transaction transport");
    }
    let identity = store.camera_identity();
    if !identity
        .manufacturer
        .eq_ignore_ascii_case(&target.manufacturer)
        || !identity.model.eq_ignore_ascii_case(&target.model)
        || target.manufacturer != plan.manufacturer
        || target.transport != plan.transport
        || target.connection != plan.connection
        || target.mode != plan.mode
    {
        bail!("selected manifest or scope does not match the experiment target");
    }
    if target.kind == TargetKind::Simulator
        && (plan.model != target.model
            || plan.firmware != target.firmware
            || plan
                .firmware
                .as_deref()
                .is_some_and(|firmware| firmware != identity.firmware))
    {
        bail!("simulator must load the reference model and firmware");
    }
    let connection = store
        .connections(current_platform())
        .into_iter()
        .find(|connection| connection.id == plan.connection)
        .context("connection is unavailable on this platform")?;
    let framing = connection
        .command_framing
        .context("connection has no command framing")?;
    let correct_framing = matches!(
        (plan.ceremony.framing, framing),
        (Framing::Compressed, PtpFraming::Compressed) | (Framing::Usb, PtpFraming::Usb)
    );
    let ceremony = store
        .connection_establishment(plan.connection.clone())
        .context("connection has no establishment declaration")?;
    let activity_matches = ceremony.activities.iter().any(|activity| {
        Some(activity.id.as_str()) == plan.ceremony.activity_id.as_deref()
            && Some(activity.version) == plan.ceremony.activity_version
    });
    if !correct_framing
        || ceremony.mechanism.as_deref() != Some(&plan.ceremony.mechanism)
        || !activity_matches
    {
        bail!("connection ceremony does not match the reviewed plan");
    }
    if !store
        .modes(plan.connection.clone())
        .iter()
        .any(|mode| mode.path == plan.mode)
    {
        bail!("plan mode is absent from the selected connection");
    }
    for step in &plan.steps[1..] {
        if !read_available(plan, step, store)? && !step.optional {
            bail!("'{}' is unavailable in the selected manifest", step.step_id);
        }
    }
    Ok(framing)
}

fn read_available(plan: &Plan, step: &Step, store: &ConfigStore) -> Result<bool> {
    let (op, property) = read_request(plan, step)?;
    let declared_action = step.expected_shape == Shape::DeviceInfo
        && store
            .action(plan.connection.clone(), ActionVerb::ReadDeviceInfo)
            .is_some();
    let operation = declared_action
        || matches!(
            store.operation_available(plan.connection.clone(), plan.mode.clone(), op, vec![]),
            Availability::Available
        );
    Ok(operation
        && property.is_none_or(|code| store.properties().iter().any(|prop| prop.code == code)))
}

/// Execute one reviewed read on the caller's exclusive, already established
/// command session. The caller owns mode entry, stop conditions, and closure.
/// Discard the transport on a transport error or cancellation. A late reply
/// can leave the command stream out of sync.
pub async fn capture_read(
    plan_id: &str,
    step_id: &str,
    target: &Target,
    store: &ConfigStore,
    transport: &dyn PtpExecutorTransport,
) -> Result<Measurement> {
    let plan = catalog().plan(plan_id)?;
    if plan.transport != Transport::Ptpip {
        if plan.ceremony.framing == Framing::Transaction {
            bail!("run DeviceInfo on the existing daemon-attached transaction session");
        }
        bail!("reuse the native USB establishment's DeviceInfo read");
    }
    let framing = validate_connection(plan, store, target)?;
    let step = plan
        .steps
        .iter()
        .find(|step| step.step_id == step_id)
        .context("unknown experiment step")?;
    if !read_available(plan, step, store)? {
        return Ok(Measurement::new(step, Status::Missing));
    }
    let (operation, parameter) = read_request(plan, step)?;
    let params = parameter.into_iter().map(u32::from).collect();
    let started = Instant::now();
    let reply = tokio::time::timeout(
        READ_DEADLINE,
        exchange_single_data_frame(transport, framing, operation, params, None),
    )
    .await;
    let mut measurement = match reply {
        Ok(Ok(reply)) => {
            let mut value = if reply.response != OK {
                Measurement::observed(step, reply.response, None, None)
            } else {
                match decode(
                    step.expected_shape,
                    target,
                    store,
                    reply.saw_data,
                    reply.payload,
                ) {
                    Ok(decoded) => Measurement {
                        ptp_device_version: decoded.ptp_device_version,
                        ..Measurement::observed(
                            step,
                            reply.response,
                            Some(step.expected_shape),
                            decoded.value,
                        )
                    },
                    Err(status) => Measurement {
                        response_code: Some(OK),
                        ..Measurement::new(step, status)
                    },
                }
            };
            value.transaction_id = Some(reply.transaction_id);
            value
        }
        _ => Measurement::new(step, Status::TransportError),
    };
    measurement.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    Ok(measurement)
}

#[derive(Debug, Default)]
struct DecodedRead {
    value: Option<u16>,
    ptp_device_version: Option<String>,
}

fn decode(
    shape: Shape,
    target: &Target,
    store: &ConfigStore,
    saw_data: bool,
    data: Vec<u8>,
) -> Result<DecodedRead, Status> {
    let malformed = Status::Malformed;
    if !saw_data || data.len() > MAX_PAYLOAD_BYTES {
        return Err(malformed);
    }
    match shape {
        Shape::SessionOpen => return Err(malformed),
        Shape::DeviceInfo => {
            let info = parse_device_info(data).map_err(|_| malformed)?;
            if !info.manufacturer.eq_ignore_ascii_case(&target.manufacturer)
                || !info.model.eq_ignore_ascii_case(&target.model)
            {
                return Err(Status::IdentityMismatch);
            }
            return Ok(DecodedRead {
                ptp_device_version: reduced_ptp_device_version(&info.device_version),
                ..DecodedRead::default()
            });
        }
        Shape::ApertureDescriptor => {
            let descriptor = parse_device_prop_desc(data).map_err(|_| malformed)?;
            if descriptor.code != 0x5007 || descriptor.datatype != UINT16 {
                return Err(malformed);
            }
        }
        Shape::Uint16Le => {
            let bytes: [u8; 2] = data.try_into().map_err(|_| malformed)?;
            return Ok(DecodedRead {
                value: Some(u16::from_le_bytes(bytes)),
                ..DecodedRead::default()
            });
        }
        Shape::PropertyDescriptorList => {
            let descriptors = parse_device_prop_desc_list(data).map_err(|_| malformed)?;
            if !descriptors
                .iter()
                .any(|descriptor| descriptor.code == 0x5007 && descriptor.datatype == UINT16)
            {
                return Err(malformed);
            }
        }
        Shape::PropertyRecordStream => {
            let descriptor = store.property_payload(0xd212).ok_or(malformed)?;
            parse_record_stream(data, descriptor).map_err(|_| malformed)?;
        }
    }
    Ok(DecodedRead::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn catalog_sources_exist_and_legacy_status_uses_retained_manifest_ceremony() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for plan in catalog().plans() {
            for source in &plan.sources {
                assert!(
                    root.join(source).is_file(),
                    "missing plan evidence {source}"
                );
            }
        }
        let legacy = catalog()
            .plan("fujifilm-x-a7-legacy-photo-viewer-v1")
            .unwrap();
        let store = ConfigStore::from_tiers(
            include_str!("../../../../packages/camera-config-data/fuji/xa7/xa7.yaml").into(),
            Some(include_str!("../../../../packages/camera-config-data/fuji/fuji.yaml").into()),
            vec![],
        )
        .unwrap();
        let target = Target::reference(legacy, TargetKind::Simulator);
        assert!(matches!(
            validate_connection(legacy, &store, &target),
            Ok(PtpFraming::Usb)
        ));
        let status = decode(
            Shape::PropertyRecordStream,
            &target,
            &store,
            true,
            vec![0, 0],
        )
        .unwrap();
        assert!(status.value.is_none());
    }

    #[test]
    fn retains_protocol_version_separately_from_camera_firmware() {
        let plan = catalog()
            .plan("fujifilm-wireless-tether-aperture-v1")
            .unwrap();
        let store = ConfigStore::from_tiers(
            include_str!("../../../../packages/camera-config-data/fuji/gfx100ii/gfx100ii.yaml")
                .into(),
            Some(include_str!("../../../../packages/camera-config-data/fuji/fuji.yaml").into()),
            vec![],
        )
        .unwrap();
        let mut target = Target::reference(plan, TargetKind::Camera);
        let info = ptp_core::DeviceInfo {
            manufacturer: "FUJIFILM".into(),
            model: "GFX100 II".into(),
            device_version: "2.10".into(),
            serial_number: "omit-me".into(),
            ..ptp_core::DeviceInfo::default()
        };
        let mut data = ptp_core::Writer::new();
        info.encode(&mut data).unwrap();
        let bytes = data.into_vec();
        for firmware in [Some("2.30".to_owned()), None] {
            target.firmware.clone_from(&firmware);
            let decoded = decode(Shape::DeviceInfo, &target, &store, true, bytes.clone()).unwrap();
            assert_eq!(decoded.ptp_device_version.as_deref(), Some("2.10"));
            assert_eq!(target.firmware, firmware);
        }
    }

    #[test]
    fn daemon_attached_plan_matches_the_apple_manifest_connection() {
        use super::super::{compare, Run, RunEnd};
        use camera_protocol_ffi::{FfiSessionOwnership, Platform};

        let plan = catalog()
            .plan("fujifilm-usb-passthrough-device-info-v1")
            .unwrap();
        let store = ConfigStore::from_tiers(
            include_str!("../../../../packages/camera-config-data/fuji/gfx100ii/gfx100ii.yaml")
                .into(),
            Some(include_str!("../../../../packages/camera-config-data/fuji/fuji.yaml").into()),
            vec![],
        )
        .unwrap();
        for platform in [Platform::Ios, Platform::Macos] {
            let connection = store
                .connections(platform)
                .into_iter()
                .find(|row| row.id == plan.connection)
                .unwrap();
            assert!(matches!(
                connection.session_ownership,
                Some(FfiSessionOwnership::DaemonAttached)
            ));
            assert!(connection.command_framing.is_none());
        }
        assert!(plan.firmware.is_none());
        assert!(store
            .modes(plan.connection.clone())
            .iter()
            .any(|mode| mode.path == plan.mode));
        let action = store
            .action(plan.connection.clone(), ActionVerb::ReadDeviceInfo)
            .unwrap();
        assert!(action.mode.is_empty());
        let [connect, read] = plan.steps.as_slice() else {
            panic!("expected attachment and DeviceInfo steps");
        };
        assert_eq!(read_request(plan, read).unwrap(), (0x1001, None));
        let target = Target::reference(plan, TargetKind::Camera);
        assert!(validate_connection(plan, &store, &target).is_err());
        let mut run = Run::new(plan, "attached-run".into(), target).unwrap();
        run.measurements.push(Measurement::observed(
            connect,
            OK,
            Some(Shape::SessionOpen),
            None,
        ));
        run.measurements.push(Measurement::observed(
            read,
            OK,
            Some(Shape::DeviceInfo),
            None,
        ));
        run.end = RunEnd::Complete;
        assert_eq!(compare(&run, None).unwrap().score.same, 2);
    }
}
