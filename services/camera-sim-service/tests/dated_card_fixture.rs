//! Service integration tests for the opt-in deterministic dated card fixture (#695).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use camera_config::CameraManifest;
use camera_media_store::dated_card::parse_ptp_datetime;
use camera_sim::{DatedCardFixtureConfig, DatedCardShutterFilesSpec, DatedCardShutterPlanSpec};
use camera_sim_service::{Config, Server, SimulationOptions};
use protocol_primitives::{build_app_init, fuji_framing};
use ptp_core::codes::{format, op as code, resp};
use ptp_core::{ObjectInfo, OperationRequest, PtpCodec, PtpIpPacket, Reader};

const GFX_MANIFEST_PATH: &str =
    "packages/camera-config-data/fuji/gfx100ii/gfx100ii.consolidated.yaml";
const SHIPPED_DATED_CARD_FIXTURE: &str = "packages/fixtures/dated-card/burst-and-delayed.yaml";

fn repo_path(relative: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

fn real_gfx_manifest() -> String {
    std::fs::read_to_string(repo_path(GFX_MANIFEST_PATH)).expect("load gfx100ii manifest")
}

fn tmp_static_card() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("DCIM/100_FUJI");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("STATIC01.JPG"), b"\xff\xd8STATIC\xff\xd9").unwrap();
    dir
}

fn app_init_frame(session_guid: u8, name: &str) -> Vec<u8> {
    build_app_init(&[session_guid; 16], name).unwrap()
}

fn op_frame(opcode: u16, tid: u32, params: Vec<u32>) -> Vec<u8> {
    fuji_framing::encode(&PtpIpPacket::OperationRequest(OperationRequest {
        data_phase_info: 1,
        code: opcode,
        transaction_id: tid,
        params,
    }))
    .unwrap()
}

fn write_frame(stream: &mut TcpStream, bytes: &[u8]) {
    stream.write_all(bytes).unwrap();
}

fn read_frame(stream: &mut TcpStream) -> Vec<u8> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).unwrap();
    let total = u32::from_le_bytes(len_buf) as usize;
    assert!(total >= 4, "short frame length {total}");
    let mut buf = vec![0u8; total];
    buf[..4].copy_from_slice(&len_buf);
    stream.read_exact(&mut buf[4..]).unwrap();
    buf
}

fn read_response_code(stream: &mut TcpStream) -> u16 {
    match fuji_framing::decode(&read_frame(stream)).unwrap() {
        PtpIpPacket::OperationResponse(response) => response.code,
        other => panic!("expected OperationResponse, got {other:?}"),
    }
}

fn read_ok(stream: &mut TcpStream) {
    assert_eq!(read_response_code(stream), resp::OK);
}

fn read_data_reply(stream: &mut TcpStream) -> Vec<u8> {
    let mut payload = Vec::new();
    loop {
        match fuji_framing::decode(&read_frame(stream)).unwrap() {
            PtpIpPacket::Data(data) => payload.extend_from_slice(&data.payload),
            PtpIpPacket::OperationResponse(response) => {
                assert_eq!(response.code, resp::OK, "expected OK after data phase");
                return payload;
            }
            other => panic!("unexpected packet in data reply: {other:?}"),
        }
    }
}

fn set_prop(stream: &mut TcpStream, tid: u32, prop_code: u16, data: &[u8]) {
    write_frame(
        stream,
        &op_frame(code::SET_DEVICE_PROP_VALUE, tid, vec![prop_code.into()]),
    );
    write_frame(
        stream,
        &fuji_framing::encode_data(code::SET_DEVICE_PROP_VALUE, tid, data),
    );
    read_ok(stream);
}

fn connect_app_session(addr: SocketAddr, client_id: u8) -> TcpStream {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write_frame(&mut stream, &app_init_frame(client_id, "dated-card-test"));
    assert!(matches!(
        PtpIpPacket::decode(&read_frame(&mut stream)).unwrap(),
        PtpIpPacket::InitCommandAck(_)
    ));
    write_frame(&mut stream, &op_frame(code::OPEN_SESSION, 1, vec![1]));
    read_ok(&mut stream);
    stream
}

fn enter_image_transfer_and_bootstrap(stream: &mut TcpStream, tid: &mut u32) {
    let mut next = || {
        *tid += 1;
        *tid
    };
    set_prop(stream, next(), 0xdf01, &0x14u16.to_le_bytes());
    write_frame(stream, &op_frame(0x9050, next(), vec![]));
    read_ok(stream);
    write_frame(
        stream,
        &op_frame(code::GET_DEVICE_PROP_VALUE, next(), vec![0xd212]),
    );
    let _ = read_data_reply(stream);
    write_frame(
        stream,
        &op_frame(code::GET_DEVICE_PROP_VALUE, next(), vec![0xd22b]),
    );
    let _ = read_data_reply(stream);
    write_frame(stream, &op_frame(0x9053, next(), vec![0, 30_000]));
    read_ok(stream);
    write_frame(
        stream,
        &op_frame(code::GET_DEVICE_PROP_VALUE, next(), vec![0xd212]),
    );
    let _ = read_data_reply(stream);
}

fn read_object_count_and_handles(stream: &mut TcpStream, tid: &mut u32) -> (u32, Vec<u32>) {
    *tid += 1;
    write_frame(
        stream,
        &op_frame(code::GET_DEVICE_PROP_VALUE, *tid, vec![0xd620]),
    );
    let count_bytes = read_data_reply(stream);
    let count = Reader::new(&count_bytes).u32().unwrap();

    *tid += 1;
    write_frame(
        stream,
        &op_frame(code::GET_DEVICE_PROP_VALUE, *tid, vec![0xd621]),
    );
    let handles_bytes = read_data_reply(stream);
    let handles = Reader::new(&handles_bytes).ptp_array(|r| r.u32()).unwrap();
    (count, handles)
}

fn read_object_info(stream: &mut TcpStream, tid: &mut u32, handle: u32) -> ObjectInfo {
    *tid += 1;
    write_frame(stream, &op_frame(code::GET_OBJECT_INFO, *tid, vec![handle]));
    let bytes = read_data_reply(stream);
    ObjectInfo::decode(&bytes).unwrap()
}

fn read_thumb(stream: &mut TcpStream, tid: &mut u32, handle: u32) -> Vec<u8> {
    *tid += 1;
    write_frame(stream, &op_frame(code::GET_THUMB, *tid, vec![handle]));
    read_data_reply(stream)
}

fn download_object_partial(
    stream: &mut TcpStream,
    tid: &mut u32,
    handle: u32,
    total_size: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(total_size as usize);
    let mut offset = 0u32;
    let chunk = 4096u32;
    while offset < total_size {
        let want = chunk.min(total_size - offset);
        *tid += 1;
        write_frame(
            stream,
            &op_frame(
                code::GET_PARTIAL_OBJECT,
                *tid,
                vec![handle, offset, want, 0],
            ),
        );
        let part = read_data_reply(stream);
        assert!(
            !part.is_empty(),
            "empty chunk before EOF at offset {offset}"
        );
        out.extend_from_slice(&part);
        offset += part.len() as u32;
    }
    out
}

fn fire_app_still_shutter(stream: &mut TcpStream, tid: &mut u32) -> Vec<u8> {
    *tid += 1;
    write_frame(stream, &op_frame(code::INITIATE_CAPTURE, *tid, vec![0, 0]));
    read_ok(stream);
    *tid += 1;
    write_frame(stream, &op_frame(0x9022, *tid, vec![]));
    read_data_reply(stream)
}

fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = match body {
        Some(payload) => format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        ),
        None => format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
    };
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .expect("HTTP response terminator");
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let json = serde_json::from_str(body).expect("JSON control body");
    (status, json)
}

fn assert_decodable_jpeg(bytes: &[u8]) {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    let pixels = decoder.decode().expect("JPEG bytes should decode cleanly");
    assert!(!pixels.is_empty());
}

fn read_d212_reserved_count(
    stream: &mut TcpStream,
    tid: &mut u32,
    manifest: &CameraManifest,
) -> u32 {
    *tid += 1;
    write_frame(
        stream,
        &op_frame(code::GET_DEVICE_PROP_VALUE, *tid, vec![0xd212]),
    );
    let bytes = read_data_reply(stream);
    let payload = manifest
        .property(0xd212)
        .and_then(|prop| prop.payload.as_ref())
        .expect("D212 payload descriptor in manifest");
    let (count_width, code_width, default_value_width) = payload.record_widths();
    let descriptor = protocol_primitives::quirk::RecordStreamDescriptor::new(
        protocol_primitives::quirk::RecordStreamLayout::new(
            count_width,
            code_width,
            default_value_width,
        )
        .unwrap(),
        payload.members.iter().map(|member| {
            let code = camera_config::parse_hex_code(member.code()).unwrap();
            let encoding = match member.encoding(default_value_width) {
                camera_config::RecordValueEncoding::Fixed { width } => {
                    protocol_primitives::quirk::RecordValueEncoding::Fixed { width }
                }
                camera_config::RecordValueEncoding::Signed { width } => {
                    protocol_primitives::quirk::RecordValueEncoding::Signed { width }
                }
                camera_config::RecordValueEncoding::SignedZeroExtended {
                    width,
                    signed_width,
                } => protocol_primitives::quirk::RecordValueEncoding::SignedZeroExtended {
                    width,
                    signed_width,
                },
                camera_config::RecordValueEncoding::PtpString => {
                    protocol_primitives::quirk::RecordValueEncoding::PtpString
                }
            };
            (code, encoding)
        }),
    )
    .unwrap();
    protocol_primitives::quirk::parse_typed_record_stream(&bytes, &descriptor)
        .unwrap()
        .records
        .into_iter()
        .find_map(|(code, value)| match (code, value) {
            (0xdf41, ptp_core::PropValue::U32(value)) => Some(value),
            _ => None,
        })
        .expect("DF41 reserved count in D212")
}

fn extract_exif_datetimes(jpeg: &[u8]) -> (String, String) {
    assert!(jpeg.starts_with(&[0xff, 0xd8]));
    let mut pos = 2usize;
    while pos + 4 <= jpeg.len() {
        assert_eq!(jpeg[pos], 0xff);
        let marker = jpeg[pos + 1];
        let seg_len = u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]) as usize;
        let data_start = pos + 4;
        let data_end = pos + 2 + seg_len;
        if marker == 0xe1 && jpeg[data_start..data_end].starts_with(b"Exif\0\0") {
            let tiff = &jpeg[data_start + 6..data_end];
            assert_eq!(&tiff[0..2], b"II");
            let u16_le = |off: usize| u16::from_le_bytes([tiff[off], tiff[off + 1]]);
            let u32_le = |off: usize| {
                u32::from_le_bytes([tiff[off], tiff[off + 1], tiff[off + 2], tiff[off + 3]])
            };
            let ifd0 = u32_le(4) as usize;
            let count0 = u16_le(ifd0) as usize;
            let mut date_time = None;
            let mut exif_ifd = None;
            for i in 0..count0 {
                let entry = ifd0 + 2 + i * 12;
                let tag = u16_le(entry);
                let count = u32_le(entry + 4) as usize;
                let value_or_offset = u32_le(entry + 8) as usize;
                match tag {
                    0x0132 => {
                        date_time = Some(
                            std::str::from_utf8(&tiff[value_or_offset..value_or_offset + count])
                                .unwrap()
                                .to_string(),
                        );
                    }
                    0x8769 => exif_ifd = Some(value_or_offset),
                    _ => {}
                }
            }
            let exif_offset = exif_ifd.expect("ExifIFDPointer tag 0x8769");
            let count_exif = u16_le(exif_offset) as usize;
            let mut date_time_original = None;
            for i in 0..count_exif {
                let entry = exif_offset + 2 + i * 12;
                let tag = u16_le(entry);
                let count = u32_le(entry + 4) as usize;
                let offset = u32_le(entry + 8) as usize;
                if tag == 0x9003 {
                    date_time_original = Some(
                        std::str::from_utf8(&tiff[offset..offset + count])
                            .unwrap()
                            .to_string(),
                    );
                }
            }
            return (
                date_time.expect("DateTime tag 0x0132"),
                date_time_original.expect("DateTimeOriginal tag 0x9003"),
            );
        }
        pos = data_end;
    }
    panic!("no EXIF APP1 segment found");
}

#[test]
fn dated_card_reconciles_still_captures_burst_missing_delayed_failed_cancelled_and_reset() {
    let static_card = tmp_static_card();
    let manifest_yaml = real_gfx_manifest();
    let manifest = CameraManifest::from_yaml(&manifest_yaml).expect("parse gfx100ii manifest");
    let raw_fixture = std::fs::read_to_string(repo_path(SHIPPED_DATED_CARD_FIXTURE))
        .expect("read shipped fixture");
    let parsed_fixture: DatedCardFixtureConfig =
        serde_yaml::from_str(&raw_fixture).expect("parse shipped dated card fixture");
    let dated_card = parsed_fixture
        .into_store_config()
        .expect("validate shipped dated card fixture");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (command_addr, control_addr, shutdown_tx, handle) = rt.block_on(async {
        let server = Server::bind_with_options(
            Config {
                instance_id: "dated-card-e2e".into(),
                profile: "fuji/gfx100ii/fw0230".into(),
                connection: "app".into(),
                manifest_yaml,
                media_root: static_card.path().to_path_buf(),
                command_bind: Some("127.0.0.1:0".parse().unwrap()),
                liveview_bind: Some("127.0.0.1:0".parse().unwrap()),
                event_bind: Some("127.0.0.1:0".parse().unwrap()),
                knock_bind: None,
                pcss_init_fails: 0,
                pcss_shutter_enqueue_count: 0,
                control_bind: "127.0.0.1:0".parse().unwrap(),
                liveview_dir: None,
                state_callback: None,
            },
            SimulationOptions {
                dated_card: Some(dated_card),
                ..SimulationOptions::default()
            },
        )
        .await
        .unwrap();
        let command_addr = server.command_addr();
        let control_addr = server.control_addr();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(server.run(rx));
        (command_addr, control_addr, tx, handle)
    });

    // Control status and /state reflect the active dated card baseline.
    let (status, card_status) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert_eq!(card_status["enabled"], true);
    assert_eq!(card_status["cardId"], "dated-card-burst-delayed");
    assert_eq!(card_status["storageId"], "0x00010001");
    assert_eq!(card_status["visibleObjects"], 4);
    assert_eq!(card_status["pendingObjects"], 0);

    let (status, state_json) = http_request(control_addr, "GET", "/state", None);
    assert_eq!(status, 200);
    assert_eq!(
        state_json["dated_card"]["cardId"],
        "dated-card-burst-delayed"
    );

    // Connection #1: check baseline count, handles, GetObjectInfo, previews, and downloaded bytes.
    let mut cmd = connect_app_session(command_addr, 1);
    let mut tid = 1u32;

    enter_image_transfer_and_bootstrap(&mut cmd, &mut tid);
    assert_eq!(read_d212_reserved_count(&mut cmd, &mut tid, &manifest), 4);
    let (baseline_count, baseline_handles) = read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(baseline_count, 4);
    assert_eq!(baseline_handles, vec![3, 4, 5, 6]);

    let baseline_jpg_info = read_object_info(&mut cmd, &mut tid, 3);
    let baseline_raf_info = read_object_info(&mut cmd, &mut tid, 4);
    assert_eq!(baseline_jpg_info.storage_id, 0x0001_0001);
    assert_eq!(baseline_jpg_info.filename, "DSCF0001.JPG");
    assert_eq!(baseline_jpg_info.object_format, format::EXIF_JPEG);
    assert_eq!(baseline_jpg_info.capture_date, "20260518T114900");
    assert!(parse_ptp_datetime(&baseline_jpg_info.capture_date).is_ok());
    assert_eq!(baseline_jpg_info.thumb_format, format::EXIF_JPEG);
    assert!(baseline_jpg_info.thumb_compressed_size > 0);
    assert_eq!(baseline_raf_info.filename, "DSCF0001.RAF");
    assert_eq!(
        baseline_raf_info.object_format,
        camera_media_store::fmt::RAF
    );
    assert_eq!(baseline_raf_info.capture_date, "20260518T114900");
    assert_eq!(baseline_raf_info.thumb_format, format::EXIF_JPEG);
    assert!(baseline_raf_info.thumb_compressed_size > 0);
    assert_eq!(
        read_object_info(&mut cmd, &mut tid, 5).capture_date,
        "20260518T114905"
    );

    let baseline_jpg_thumb = read_thumb(&mut cmd, &mut tid, 3);
    assert_eq!(
        baseline_jpg_thumb.len() as u32,
        baseline_jpg_info.thumb_compressed_size
    );
    assert_decodable_jpeg(&baseline_jpg_thumb);

    let baseline_raf_thumb = read_thumb(&mut cmd, &mut tid, 4);
    assert_eq!(
        baseline_raf_thumb.len() as u32,
        baseline_raf_info.thumb_compressed_size
    );
    assert_decodable_jpeg(&baseline_raf_thumb);

    let baseline_jpg_bytes = download_object_partial(
        &mut cmd,
        &mut tid,
        3,
        baseline_jpg_info.object_compressed_size,
    );
    assert_decodable_jpeg(&baseline_jpg_bytes);
    assert_eq!(
        extract_exif_datetimes(&baseline_jpg_bytes),
        (
            "2026:05:18 11:49:00\0".to_string(),
            "2026:05:18 11:49:00\0".to_string(),
        )
    );
    let baseline_raf_bytes = download_object_partial(
        &mut cmd,
        &mut tid,
        4,
        baseline_raf_info.object_compressed_size,
    );
    assert!(baseline_raf_bytes.starts_with(b"FUJIFILMCCD-RAW"));
    let raf_preview_offset =
        u32::from_be_bytes(baseline_raf_bytes[0x54..0x58].try_into().unwrap()) as usize;
    let raf_preview_len =
        u32::from_be_bytes(baseline_raf_bytes[0x58..0x5c].try_into().unwrap()) as usize;
    assert_eq!(
        extract_exif_datetimes(
            &baseline_raf_bytes[raf_preview_offset..raf_preview_offset + raf_preview_len]
        ),
        (
            "2026:05:18 11:49:00\0".to_string(),
            "2026:05:18 11:49:00\0".to_string(),
        )
    );

    // Switch mode in-session to shooting/stills and open live view.
    tid += 1;
    set_prop(&mut cmd, tid, 0xdf01, &0x16u16.to_le_bytes());
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);

    // Failed release (injected DeviceBusy on InitiateCapture) must not create a photo.
    let (status, _) = http_request(
        control_addr,
        "POST",
        "/faults",
        Some(
            r#"{"operation":"0x100e","count":1,"mutation":{"type":"failResponse","response":"0x2019"}}"#,
        ),
    );
    assert_eq!(status, 200);
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::INITIATE_CAPTURE, tid, vec![0, 0]));
    assert_eq!(read_response_code(&mut cmd), resp::DEVICE_BUSY);

    // Cancelled release (InitiateCapture followed by TerminateOpenCapture before 0x9022)
    // must not create a photo either.
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::INITIATE_CAPTURE, tid, vec![0, 0]));
    read_ok(&mut cmd);
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::TERMINATE_OPEN_CAPTURE, tid, vec![3]),
    );
    read_ok(&mut cmd);

    // Faulted 0x9022 postview read must not create a photo either.
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);
    let (status, _) = http_request(
        control_addr,
        "POST",
        "/faults",
        Some(
            r#"{"operation":"0x9022","count":1,"mutation":{"type":"failResponse","response":"0x2002"}}"#,
        ),
    );
    assert_eq!(status, 200);
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::INITIATE_CAPTURE, tid, vec![0, 0]));
    read_ok(&mut cmd);
    tid += 1;
    write_frame(&mut cmd, &op_frame(0x9022, tid, vec![]));
    assert_eq!(read_response_code(&mut cmd), resp::GENERAL_ERROR);
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::TERMINATE_OPEN_CAPTURE, tid, vec![3]),
    );
    read_ok(&mut cmd);

    // Cancelled release via CloseSession before 0x9022 must not create a photo.
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::INITIATE_CAPTURE, tid, vec![0, 0]));
    read_ok(&mut cmd);
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::CLOSE_SESSION, tid, vec![]));
    read_ok(&mut cmd);
    drop(cmd);

    // Cancelled release via abrupt TCP disconnect before 0x9022 must not create a photo.
    let mut cmd = connect_app_session(command_addr, 11);
    let mut tid = 1u32;
    tid += 1;
    set_prop(&mut cmd, tid, 0xdf01, &0x16u16.to_le_bytes());
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::INITIATE_CAPTURE, tid, vec![0, 0]));
    read_ok(&mut cmd);
    drop(cmd);
    // Allow the service to observe EOF and clear the prior session before reconnecting.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while http_request(control_addr, "GET", "/state", None).1["session_open"] == true {
        assert!(
            std::time::Instant::now() < deadline,
            "session should close after disconnect"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Verify none of the failed or cancelled releases created a photo.
    let mut cmd = connect_app_session(command_addr, 12);
    let mut tid = 1u32;
    enter_image_transfer_and_bootstrap(&mut cmd, &mut tid);
    assert_eq!(read_d212_reserved_count(&mut cmd, &mut tid, &manifest), 4);
    let (after_failed_count, after_failed_handles) =
        read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(after_failed_count, 4);
    assert_eq!(after_failed_handles, baseline_handles);

    // Re-enter live view and fire two adjacent captures in the same second (burst).
    tid += 1;
    set_prop(&mut cmd, tid, 0xdf01, &0x16u16.to_le_bytes());
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);

    let postview1 = fire_app_still_shutter(&mut cmd, &mut tid);
    assert_decodable_jpeg(&postview1);
    let postview2 = fire_app_still_shutter(&mut cmd, &mut tid);
    assert_decodable_jpeg(&postview2);

    // Close and drop the command socket, then reconnect on a fresh TCP session.
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::CLOSE_SESSION, tid, vec![]));
    read_ok(&mut cmd);
    drop(cmd);

    // Connection #2: card identity, baseline objects, and both burst pairs survive reconnection.
    let mut cmd = connect_app_session(command_addr, 2);
    let mut tid = 1u32;
    let (status, reconnect_status) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert_eq!(reconnect_status["cardId"], "dated-card-burst-delayed");
    assert_eq!(reconnect_status["storageId"], "0x00010001");
    enter_image_transfer_and_bootstrap(&mut cmd, &mut tid);

    let (burst_count, burst_handles) = read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(burst_count, 8);
    assert_eq!(burst_handles, vec![3, 4, 5, 6, 7, 8, 9, 10]);
    assert_eq!(read_d212_reserved_count(&mut cmd, &mut tid, &manifest), 8);
    assert_eq!(
        http_request(control_addr, "GET", "/state", None).1["props"]["0xdf41"],
        8
    );

    // Baseline bytes remain stable across mode change and reconnection.
    assert_eq!(
        download_object_partial(
            &mut cmd,
            &mut tid,
            3,
            baseline_jpg_info.object_compressed_size
        ),
        baseline_jpg_bytes
    );

    let shot1_jpg = read_object_info(&mut cmd, &mut tid, 7);
    let shot1_raf = read_object_info(&mut cmd, &mut tid, 8);
    let shot2_jpg = read_object_info(&mut cmd, &mut tid, 9);
    let shot2_raf = read_object_info(&mut cmd, &mut tid, 10);
    assert_eq!(shot1_jpg.filename, "DSCF0003.JPG");
    assert_eq!(shot1_raf.filename, "DSCF0003.RAF");
    assert_eq!(shot2_jpg.filename, "DSCF0004.JPG");
    assert_eq!(shot2_raf.filename, "DSCF0004.RAF");
    assert_eq!(shot1_jpg.capture_date, "20260518T114910");
    assert_eq!(shot1_raf.capture_date, "20260518T114910");
    assert_eq!(shot2_jpg.capture_date, "20260518T114910");
    assert_eq!(shot2_raf.capture_date, "20260518T114910");
    assert_eq!(shot1_jpg.parent_object, baseline_jpg_info.parent_object);
    assert_eq!(shot2_raf.parent_object, baseline_raf_info.parent_object);

    let shot1_jpg_bytes =
        download_object_partial(&mut cmd, &mut tid, 7, shot1_jpg.object_compressed_size);
    let shot2_jpg_bytes =
        download_object_partial(&mut cmd, &mut tid, 9, shot2_jpg.object_compressed_size);
    let shot1_raf_bytes =
        download_object_partial(&mut cmd, &mut tid, 8, shot1_raf.object_compressed_size);
    assert_decodable_jpeg(&shot1_jpg_bytes);
    assert_decodable_jpeg(&shot2_jpg_bytes);
    assert_eq!(
        extract_exif_datetimes(&shot1_jpg_bytes),
        (
            "2026:05:18 11:49:10\0".to_string(),
            "2026:05:18 11:49:10\0".to_string(),
        )
    );
    assert_eq!(
        extract_exif_datetimes(&shot2_jpg_bytes),
        (
            "2026:05:18 11:49:10\0".to_string(),
            "2026:05:18 11:49:10\0".to_string(),
        )
    );
    assert_ne!(shot1_jpg_bytes, shot2_jpg_bytes);
    assert!(shot1_raf_bytes.starts_with(b"FUJIFILMCCD-RAW"));
    assert_eq!(
        download_object_partial(&mut cmd, &mut tid, 7, shot1_jpg.object_compressed_size),
        shot1_jpg_bytes,
        "source bytes must stay stable across repeated reads"
    );

    // Switch back to shooting/stills for the missing-file shutter and delayed-file shutter.
    tid += 1;
    set_prop(&mut cmd, tid, 0xdf01, &0x16u16.to_le_bytes());
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);

    // Shutter #3: missing file (succeeds on wire, creates no card files).
    let postview3 = fire_app_still_shutter(&mut cmd, &mut tid);
    assert_decodable_jpeg(&postview3);
    // Shutter #4: delayed file (hidden for 1 handle enumeration).
    let postview4 = fire_app_still_shutter(&mut cmd, &mut tid);
    assert_decodable_jpeg(&postview4);

    enter_image_transfer_and_bootstrap(&mut cmd, &mut tid);
    // Before pass 1 enumerates handles, delayed handle 11 is not exposed yet.
    tid += 1;
    write_frame(&mut cmd, &op_frame(code::GET_OBJECT_INFO, tid, vec![11]));
    assert_eq!(read_response_code(&mut cmd), resp::INVALID_OBJECT_HANDLE);

    // Enumeration pass 1: missing shutter added nothing, delayed shutter is still hidden.
    assert_eq!(read_d212_reserved_count(&mut cmd, &mut tid, &manifest), 8);
    let (pass1_count, pass1_handles) = read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(pass1_count, 8);
    assert_eq!(pass1_handles, vec![3, 4, 5, 6, 7, 8, 9, 10]);

    // Enumeration pass 2: delayed capture is now exposed, and 0xdf41 stays in sync.
    assert_eq!(read_d212_reserved_count(&mut cmd, &mut tid, &manifest), 10);
    assert_eq!(
        http_request(control_addr, "GET", "/state", None).1["props"]["0xdf41"],
        10
    );
    let (pass2_count, pass2_handles) = read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(pass2_count, 10);
    assert_eq!(pass2_handles, vec![3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    let delayed_jpg = read_object_info(&mut cmd, &mut tid, 11);
    let delayed_raf = read_object_info(&mut cmd, &mut tid, 12);
    assert_eq!(delayed_jpg.filename, "DSCF0005.JPG");
    assert_eq!(delayed_raf.filename, "DSCF0005.RAF");
    assert_eq!(delayed_jpg.capture_date, "20260518T114920");
    assert_eq!(delayed_raf.capture_date, "20260518T114920");
    let delayed_jpg_bytes =
        download_object_partial(&mut cmd, &mut tid, 11, delayed_jpg.object_compressed_size);
    assert_decodable_jpeg(&delayed_jpg_bytes);

    // Reset the scenario and verify deterministic baseline returns without restarting.
    let (status, reset_json) =
        http_request(control_addr, "POST", "/control/dated-card/reset", None);
    assert_eq!(status, 200);
    assert_eq!(reset_json["visibleObjects"], 4);
    assert_eq!(reset_json["capturesCompleted"], 0);
    assert_eq!(read_d212_reserved_count(&mut cmd, &mut tid, &manifest), 4);

    let (reset_count, reset_handles) = read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(reset_count, 4);
    assert_eq!(reset_handles, baseline_handles);
    assert_eq!(
        download_object_partial(
            &mut cmd,
            &mut tid,
            3,
            baseline_jpg_info.object_compressed_size
        ),
        baseline_jpg_bytes
    );

    // Disable the fixture and verify the ordinary file-backed card returns.
    let (status, disabled) = http_request(control_addr, "DELETE", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert_eq!(disabled["enabled"], false);
    let (static_count, static_handles) = read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(static_count, 1);
    assert_eq!(static_handles.len(), 1);
    let static_info = read_object_info(&mut cmd, &mut tid, static_handles[0]);
    assert_eq!(static_info.filename, "STATIC01.JPG");
    assert_eq!(static_info.capture_date, "");

    drop(cmd);
    let _ = shutdown_tx.send(());
    rt.block_on(handle).unwrap();
}

#[test]
fn dated_card_supports_runtime_opt_in_reveal_and_rejects_pcss_conflicts() {
    let static_card = tmp_static_card();
    let rt = tokio::runtime::Runtime::new().unwrap();

    // Binding with dated_card on PCSS is rejected up front.
    let err = rt.block_on(async {
        Server::bind_with_options(
            Config {
                instance_id: "pcss-conflict".into(),
                profile: "fuji/gfx100ii/fw0230".into(),
                connection: "wireless-tether".into(),
                manifest_yaml: real_gfx_manifest(),
                media_root: static_card.path().to_path_buf(),
                command_bind: Some("127.0.0.1:0".parse().unwrap()),
                liveview_bind: None,
                event_bind: None,
                knock_bind: None,
                pcss_init_fails: 0,
                pcss_shutter_enqueue_count: 1,
                control_bind: "127.0.0.1:0".parse().unwrap(),
                liveview_dir: None,
                state_callback: None,
            },
            SimulationOptions {
                dated_card: Some(camera_media_store::DatedCardConfig::default()),
                ..SimulationOptions::default()
            },
        )
        .await
        .err()
    });
    assert!(
        err.expect("PCSS + dated_card must fail")
            .to_string()
            .contains("incompatible with PCSS"),
        "expected PCSS conflict message"
    );

    // Runtime PUT /control/dated-card on an active PCSS server returns 400.
    let (pcss_control, pcss_stop, pcss_handle) = rt.block_on(async {
        let server = Server::bind(Config {
            instance_id: "pcss-running".into(),
            profile: "fuji/gfx100ii/fw0230".into(),
            connection: "wireless-tether".into(),
            manifest_yaml: real_gfx_manifest(),
            media_root: static_card.path().to_path_buf(),
            command_bind: Some("127.0.0.1:0".parse().unwrap()),
            liveview_bind: None,
            event_bind: None,
            knock_bind: None,
            pcss_init_fails: 0,
            pcss_shutter_enqueue_count: 0,
            control_bind: "127.0.0.1:0".parse().unwrap(),
            liveview_dir: None,
            state_callback: None,
        })
        .await
        .unwrap();
        let control = server.control_addr();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(server.run(rx));
        (control, tx, handle)
    });
    let (status, body) = http_request(pcss_control, "PUT", "/control/dated-card", Some("{}"));
    assert_eq!(status, 400, "PCSS server must reject dated card: {body}");

    // DELETE /control/dated-card while disabled must be a no-op that never rescans
    // --media-root or disturbs an active PCSS transfer queue.
    let pcss_state_before = http_request(pcss_control, "GET", "/state", None).1;
    std::fs::write(
        static_card.path().join("DCIM/100_FUJI/ADDED_LATER.JPG"),
        b"\xff\xd8LATER\xff\xd9",
    )
    .unwrap();
    let (status, deleted) = http_request(pcss_control, "DELETE", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert_eq!(deleted["enabled"], false);
    let pcss_state_after = http_request(pcss_control, "GET", "/state", None).1;
    assert_eq!(
        pcss_state_after["media"]["objects"],
        pcss_state_before["media"]["objects"]
    );
    assert_eq!(
        pcss_state_after["transfer_queues"],
        pcss_state_before["transfer_queues"]
    );
    std::fs::remove_file(static_card.path().join("DCIM/100_FUJI/ADDED_LATER.JPG")).unwrap();
    let _ = pcss_stop.send(());
    rt.block_on(pcss_handle).unwrap();

    // Runtime opt-in + explicit reveal on an app server works cleanly.
    let (command_addr, control_addr, stop_tx, handle) = rt.block_on(async {
        let server = Server::bind(Config {
            instance_id: "runtime-reveal".into(),
            profile: "fuji/gfx100ii/fw0230".into(),
            connection: "app".into(),
            manifest_yaml: real_gfx_manifest(),
            media_root: static_card.path().to_path_buf(),
            command_bind: Some("127.0.0.1:0".parse().unwrap()),
            liveview_bind: Some("127.0.0.1:0".parse().unwrap()),
            event_bind: Some("127.0.0.1:0".parse().unwrap()),
            knock_bind: None,
            pcss_init_fails: 0,
            pcss_shutter_enqueue_count: 0,
            control_bind: "127.0.0.1:0".parse().unwrap(),
            liveview_dir: None,
            state_callback: None,
        })
        .await
        .unwrap();
        let cmd = server.command_addr();
        let ctl = server.control_addr();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let h = tokio::spawn(server.run(rx));
        (cmd, ctl, tx, h)
    });

    // Disabled by default: ordinary file-backed card stays intact.
    let (status, initial) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert_eq!(initial["enabled"], false);

    let custom = DatedCardFixtureConfig {
        card_id: "runtime-card".into(),
        baseline_pairs: 1,
        shutters: vec![
            DatedCardShutterPlanSpec {
                delay_enumerations: 5,
                ..Default::default()
            },
            DatedCardShutterPlanSpec {
                files: DatedCardShutterFilesSpec::JpegOnly,
                ..Default::default()
            },
            DatedCardShutterPlanSpec {
                delay_enumerations: 1,
                ..Default::default()
            },
        ],
        ..DatedCardFixtureConfig::default()
    };
    let (status, enabled) = http_request(
        control_addr,
        "PUT",
        "/control/dated-card",
        Some(&serde_json::to_string(&custom).unwrap()),
    );
    assert_eq!(status, 200);
    assert_eq!(enabled["visibleObjects"], 2);

    let mut cmd = connect_app_session(command_addr, 3);
    let mut tid = 1u32;
    tid += 1;
    set_prop(&mut cmd, tid, 0xdf01, &0x16u16.to_le_bytes());
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);
    let _ = fire_app_still_shutter(&mut cmd, &mut tid);

    let (status, pending) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert_eq!(pending["visibleObjects"], 2);
    assert_eq!(pending["pendingObjects"], 2);

    // Explicit reveal makes the 5-enumeration delayed files visible immediately.
    let (status, revealed) = http_request(control_addr, "POST", "/control/dated-card/reveal", None);
    assert_eq!(status, 200);
    assert_eq!(revealed["revealed"], 2);
    assert_eq!(revealed["visibleObjects"], 4);
    assert_eq!(revealed["pendingObjects"], 0);

    // Second shutter exercises files: "jpegOnly" (adds DSCF0003.JPG with no RAF sibling).
    let _ = fire_app_still_shutter(&mut cmd, &mut tid);
    // Third shutter adds a 1-enumeration delayed pair to check upper-bit narrowed 0x0001_d621.
    let _ = fire_app_still_shutter(&mut cmd, &mut tid);

    enter_image_transfer_and_bootstrap(&mut cmd, &mut tid);
    // Narrowed property code 0x0001_d621 enumerates handles AND ticks delayed visibility.
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::GET_DEVICE_PROP_VALUE, tid, vec![0x0001_d621]),
    );
    let narrowed_bytes = read_data_reply(&mut cmd);
    let narrowed_handles = Reader::new(&narrowed_bytes).ptp_array(|r| r.u32()).unwrap();
    assert_eq!(narrowed_handles, vec![3, 4, 5, 6, 7]);
    assert_eq!(
        read_object_info(&mut cmd, &mut tid, 5).filename,
        "DSCF0002.JPG"
    );
    assert_eq!(
        read_object_info(&mut cmd, &mut tid, 6).filename,
        "DSCF0002.RAF"
    );
    let jpeg_only = read_object_info(&mut cmd, &mut tid, 7);
    assert_eq!(jpeg_only.filename, "DSCF0003.JPG");
    assert_eq!(jpeg_only.object_format, format::EXIF_JPEG);

    // Next enumeration sees the delayed pair revealed by the narrowed 0x0001_d621 read.
    let (count, handles) = read_object_count_and_handles(&mut cmd, &mut tid);
    assert_eq!(count, 7);
    assert_eq!(handles, vec![3, 4, 5, 6, 7, 8, 9]);
    assert_eq!(
        read_object_info(&mut cmd, &mut tid, 8).filename,
        "DSCF0004.JPG"
    );
    assert_eq!(
        read_object_info(&mut cmd, &mut tid, 9).filename,
        "DSCF0004.RAF"
    );

    drop(cmd);
    let _ = stop_tx.send(());
    rt.block_on(handle).unwrap();
}

#[test]
fn dated_card_control_reports_and_clears_last_error() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let static_card = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(static_card.path().join("DCIM/100_FUJI")).unwrap();
    std::fs::write(
        static_card.path().join("DCIM/100_FUJI/STATIC01.JPG"),
        b"\xff\xd8STATIC\xff\xd9",
    )
    .unwrap();

    let (command_addr, control_addr, stop_tx, handle) = rt.block_on(async {
        let server = Server::bind(Config {
            instance_id: "dated-card-last-error".into(),
            profile: "fuji/gfx100ii/fw0230".into(),
            connection: "app".into(),
            manifest_yaml: real_gfx_manifest(),
            media_root: static_card.path().to_path_buf(),
            command_bind: Some("127.0.0.1:0".parse().unwrap()),
            liveview_bind: Some("127.0.0.1:0".parse().unwrap()),
            event_bind: Some("127.0.0.1:0".parse().unwrap()),
            knock_bind: None,
            pcss_init_fails: 0,
            pcss_shutter_enqueue_count: 0,
            control_bind: "127.0.0.1:0".parse().unwrap(),
            liveview_dir: None,
            state_callback: None,
        })
        .await
        .unwrap();
        let cmd = server.command_addr();
        let ctl = server.control_addr();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let h = tokio::spawn(server.run(rx));
        (cmd, ctl, tx, h)
    });

    // Configure the card at DCF number 9999 so the next still release fails
    // atomically and populates optional lastError.
    let at_limit = DatedCardFixtureConfig {
        card_id: "dcf-limit-card".into(),
        baseline_pairs: 1,
        first_number: 9999,
        ..DatedCardFixtureConfig::default()
    };
    let (status, enabled) = http_request(
        control_addr,
        "PUT",
        "/control/dated-card",
        Some(&serde_json::to_string(&at_limit).unwrap()),
    );
    assert_eq!(status, 200);
    assert_eq!(enabled["visibleObjects"], 2);
    assert!(enabled.get("lastError").is_none());

    let (status, before) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert!(before.get("lastError").is_none());

    let mut cmd = connect_app_session(command_addr, 7);
    let mut tid = 1u32;
    tid += 1;
    set_prop(&mut cmd, tid, 0xdf01, &0x16u16.to_le_bytes());
    tid += 1;
    write_frame(
        &mut cmd,
        &op_frame(code::INITIATE_OPEN_CAPTURE, tid, vec![0, 0]),
    );
    read_ok(&mut cmd);
    let _ = fire_app_still_shutter(&mut cmd, &mut tid);

    let (status, errored) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert_eq!(errored["visibleObjects"], 2);
    assert_eq!(errored["capturesCompleted"], 0);
    let last_error = errored["lastError"]
        .as_str()
        .expect("lastError string must be reported after a failed dated-card capture");
    assert!(
        last_error.contains("9999"),
        "expected DCF limit message, got: {last_error}"
    );

    // Reveal preserves lastError while the failed capture error remains active.
    let (status, revealed) = http_request(control_addr, "POST", "/control/dated-card/reveal", None);
    assert_eq!(status, 200);
    assert_eq!(revealed["lastError"].as_str(), Some(last_error));

    // Reset clears lastError.
    let (status, reset) = http_request(control_addr, "POST", "/control/dated-card/reset", None);
    assert_eq!(status, 200);
    assert!(reset.get("lastError").is_none());
    let (status, after_reset) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert!(after_reset.get("lastError").is_none());

    // Re-trigger lastError and verify PUT /control/dated-card clears it.
    let _ = fire_app_still_shutter(&mut cmd, &mut tid);
    let (status, errored_again) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert!(errored_again["lastError"].is_string());

    let fresh = DatedCardFixtureConfig {
        card_id: "fresh-card".into(),
        baseline_pairs: 1,
        first_number: 1,
        ..DatedCardFixtureConfig::default()
    };
    let (status, replaced) = http_request(
        control_addr,
        "PUT",
        "/control/dated-card",
        Some(&serde_json::to_string(&fresh).unwrap()),
    );
    assert_eq!(status, 200);
    assert!(replaced.get("lastError").is_none());
    let (status, after_replace) = http_request(control_addr, "GET", "/control/dated-card", None);
    assert_eq!(status, 200);
    assert!(after_replace.get("lastError").is_none());

    drop(cmd);
    let _ = stop_tx.send(());
    rt.block_on(handle).unwrap();
}
