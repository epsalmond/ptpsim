#!/usr/bin/env python3
"""Unit tests for scripts/pcss-probe-kit.py (no camera or network required)."""

from __future__ import annotations

import datetime
import importlib.util
import io
import json
import struct
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from typing import Any

import yaml


SCRIPT_PATH = Path(__file__).resolve().parent / "pcss-probe-kit.py"


def load_kit_module():
    spec = importlib.util.spec_from_file_location("pcss_probe_kit", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


kit = load_kit_module()


def encode_ptp_string(text: str) -> bytes:
    if not text:
        return b"\x00"
    utf16 = (text + "\x00").encode("utf-16-le")
    return bytes([len(text) + 1]) + utf16


def encode_ptp_u16_array(values: list[int]) -> bytes:
    return struct.pack(f"<I{len(values)}H", len(values), *values)


def encode_ptp_u32_array(values: list[int]) -> bytes:
    return struct.pack(f"<I{len(values)}I", len(values), *values)


def compressed_frame(ctype: int, code: int, txid: int, body: bytes = b"") -> bytes:
    return struct.pack("<IHHI", 12 + len(body), ctype, code, txid) + body


def build_synthetic_jpeg(
    width: int = 1024,
    height: int = 768,
    precision: int = 8,
    sampling: tuple[tuple[int, int], tuple[int, int], tuple[int, int]] = ((2, 1), (1, 1), (1, 1)),
    icc_desc: str | None = "sRGB IEC61966-2.1",
    exif_color_space: int | None = 1,
    exif_interop: str | None = "R98",
) -> bytes:
    parts = [b"\xff\xd8"]

    # APP1 EXIF with IFD0 -> ExifIFD -> ColorSpace + InteropIFD -> InteropIndex
    if exif_color_space is not None or exif_interop is not None:
        # Little-endian TIFF
        # Layout:
        #   0..8:   TIFF header (ifd0 at 8)
        #   8..26:  IFD0 (1 entry: 0x8769 ExifIFD at offset 26) + 4B next=0
        #   26..56: ExifIFD (up to 2 entries) + 4B next=0
        #   56..74: InteropIFD (1 entry: 0x0001 InteropIndex ASCII 4B inline) + 4B next=0
        exif_entries = []
        if exif_color_space is not None:
            exif_entries.append(struct.pack("<HHII", 0xA001, 3, 1, exif_color_space))
        interop_offset = 26 + 2 + (len(exif_entries) + (1 if exif_interop else 0)) * 12 + 4
        if exif_interop is not None:
            exif_entries.append(struct.pack("<HHII", 0xA005, 4, 1, interop_offset))

        tiff = bytearray()
        tiff += b"II" + struct.pack("<HI", 42, 8)
        # IFD0: 1 entry pointing to ExifIFD at offset 26
        tiff += struct.pack("<H", 1)
        tiff += struct.pack("<HHII", 0x8769, 4, 1, 26)
        tiff += struct.pack("<I", 0)
        # ExifIFD
        tiff += struct.pack("<H", len(exif_entries))
        for ent in exif_entries:
            tiff += ent
        tiff += struct.pack("<I", 0)
        # InteropIFD
        if exif_interop is not None:
            raw_idx = (exif_interop.encode("ascii") + b"\x00\x00\x00\x00")[:4]
            tiff += struct.pack("<H", 1)
            tiff += struct.pack("<HHI", 0x0001, 2, 4) + raw_idx
            tiff += struct.pack("<I", 0)
        app1_body = b"Exif\x00\x00" + bytes(tiff)
        parts.append(b"\xff\xe1" + struct.pack(">H", len(app1_body) + 2) + app1_body)

    # APP2 ICC profile split across 2 chunks
    if icc_desc is not None:
        desc_ascii = icc_desc.encode("ascii") + b"\x00"
        desc_tag = b"desc" + b"\x00\x00\x00\x00" + struct.pack(">I", len(desc_ascii)) + desc_ascii
        tag_offset = 128 + 4 + 12
        icc = bytearray(b"\x00" * 128)
        icc += struct.pack(">I", 1)  # 1 tag
        icc += b"desc" + struct.pack(">II", tag_offset, len(desc_tag))
        icc += desc_tag
        mid = len(icc) // 2
        for seq, chunk in ((1, bytes(icc[:mid])), (2, bytes(icc[mid:]))):
            body = b"ICC_PROFILE\x00" + bytes([seq, 2]) + chunk
            parts.append(b"\xff\xe2" + struct.pack(">H", len(body) + 2) + body)

    # SOF0
    sof_body = bytearray(struct.pack(">BHHB", precision, height, width, 3))
    for idx, (h, v) in enumerate(sampling, start=1):
        sof_body += bytes([idx, (h << 4) | v, 0])
    parts.append(b"\xff\xc0" + struct.pack(">H", len(sof_body) + 2) + bytes(sof_body))
    parts.append(b"\xff\xd9")
    return b"".join(parts)


def bmff_box(btype: str, payload: bytes) -> bytes:
    return struct.pack(">I", 8 + len(payload)) + btype.encode("ascii") + payload


def build_synthetic_heic(
    width: int = 4000,
    height: int = 3000,
    profile_idc: int = 4,  # RExt
    chroma_idc: int = 2,  # 4:2:2
    bit_depth: int = 10,
    primaries: int = 1,  # BT.709/sRGB
    transfer: int = 13,  # sRGB
    matrix: int = 1,  # BT.709
    full_range: bool = True,
) -> bytes:
    ftyp = bmff_box("ftyp", b"heix" + struct.pack(">I", 0) + b"mif1heic")
    ispe = bmff_box("ispe", struct.pack(">III", 0, width, height))
    pixi = bmff_box("pixi", struct.pack(">IBBBB", 0, 3, bit_depth, bit_depth, bit_depth))

    hvcc_payload = bytearray(23)
    hvcc_payload[0] = 1  # configurationVersion
    hvcc_payload[1] = profile_idc & 0x1F
    hvcc_payload[12] = 150  # general_level_idc (Level 5.0)
    hvcc_payload[16] = 0xFC | (chroma_idc & 0x03)
    hvcc_payload[17] = 0xF8 | ((bit_depth - 8) & 0x07)
    hvcc_payload[18] = 0xF8 | ((bit_depth - 8) & 0x07)
    hvcc = bmff_box("hvcC", bytes(hvcc_payload))

    colr_payload = b"nclx" + struct.pack(">HHHB", primaries, transfer, matrix, 0x80 if full_range else 0x00)
    colr = bmff_box("colr", colr_payload)

    ipco = bmff_box("ipco", ispe + pixi + hvcc + colr)
    iprp = bmff_box("iprp", ipco)
    meta = bmff_box("meta", b"\x00\x00\x00\x00" + iprp)
    return ftyp + meta


class TestTraceAndDecoders(unittest.TestCase):
    def test_parse_compressed_trace_single_and_multichunk(self) -> None:
        # Tx 1: single-record GetDevicePropValue (0x1015, prop=0x5007) -> u16 400
        cmd1 = compressed_frame(1, 0x1015, 1, struct.pack("<I", 0x5007))
        data1 = compressed_frame(2, 0x1015, 1, struct.pack("<H", 400))
        resp1 = compressed_frame(3, 0x2001, 1)

        # Tx 2: wireStart + wireChunk (offset > 0) for GetObject (0x1009, handle=0x11)
        payload2 = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
        cmd2 = compressed_frame(1, 0x1009, 2, struct.pack("<I", 0x11))
        data2 = compressed_frame(2, 0x1009, 2, payload2)
        resp2 = compressed_frame(3, 0x2001, 2)

        # Tx 3: multi-chunk 'wire' records with offset > 0
        payload3 = b"\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a"
        cmd3 = compressed_frame(1, 0x9018, 3)
        data3 = compressed_frame(2, 0x9018, 3, payload3)
        resp3 = compressed_frame(3, 0x2001, 3)

        records = [
            # Non-command frame must be ignored
            {"kind": "wire", "elapsedMs": 5, "direction": "tx", "channel": "pcssDiscovery", "frameId": 1, "offset": 0, "length": 4, "hex": "01020304"},
            # Tx 1
            {"kind": "wire", "elapsedMs": 100, "direction": "tx", "channel": "command", "frameId": 2, "offset": 0, "length": len(cmd1), "hex": cmd1.hex()},
            {"kind": "wire", "elapsedMs": 108, "direction": "rx", "channel": "command", "frameId": 3, "offset": 0, "length": len(data1), "hex": data1.hex()},
            {"kind": "wire", "elapsedMs": 112, "direction": "rx", "channel": "command", "frameId": 4, "offset": 0, "length": len(resp1), "hex": resp1.hex()},
            # Tx 2 (wireStart + 2 wireChunk records)
            {"kind": "wire", "elapsedMs": 200, "direction": "tx", "channel": "command", "frameId": 5, "offset": 0, "length": len(cmd2), "hex": cmd2.hex()},
            {"kind": "wireStart", "elapsedMs": 210, "direction": "rx", "channel": "command", "frameId": 6, "length": len(data2)},
            {"kind": "wireChunk", "elapsedMs": 215, "direction": "rx", "channel": "command", "frameId": 6, "offset": 0, "length": 20, "hex": data2[:20].hex()},
            {"kind": "wireChunk", "elapsedMs": 245, "direction": "rx", "channel": "command", "frameId": 6, "offset": 20, "length": len(data2) - 20, "hex": data2[20:].hex()},
            {"kind": "wire", "elapsedMs": 250, "direction": "rx", "channel": "command", "frameId": 7, "offset": 0, "length": len(resp2), "hex": resp2.hex()},
            # Tx 3 (wire with offset > 0)
            {"kind": "wire", "elapsedMs": 300, "direction": "tx", "channel": "command", "frameId": 8, "offset": 0, "length": len(cmd3), "hex": cmd3.hex()},
            {"kind": "wire", "elapsedMs": 310, "direction": "rx", "channel": "command", "frameId": 9, "offset": 0, "length": 14, "hex": data3[:14].hex()},
            {"kind": "wire", "elapsedMs": 325, "direction": "rx", "channel": "command", "frameId": 9, "offset": 14, "length": len(data3) - 14, "hex": data3[14:].hex()},
            {"kind": "wire", "elapsedMs": 330, "direction": "rx", "channel": "command", "frameId": 10, "offset": 0, "length": len(resp3), "hex": resp3.hex()},
        ]

        with tempfile.TemporaryDirectory() as tmp:
            trace_file = Path(tmp) / "trace.jsonl"
            trace_file.write_text("\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8")
            txns = kit.parse_compressed_trace(trace_file)

        self.assertEqual(len(txns), 3)
        self.assertEqual(txns[0]["op"], 0x1015)
        self.assertEqual(txns[0]["params"], [0x5007])
        self.assertEqual(txns[0]["resp_code"], 0x2001)
        self.assertEqual(txns[0]["dt_ms"], 12)
        self.assertEqual(struct.unpack("<H", txns[0]["rx_data"])[0], 400)

        self.assertEqual(txns[1]["op"], 0x1009)
        self.assertEqual(txns[1]["rx_data"], payload2)
        self.assertEqual(txns[1]["rx_declared_len"], len(payload2))
        self.assertEqual(txns[1]["dt_ms"], 50)
        self.assertEqual(txns[1]["data_ms"], 35)

        self.assertEqual(txns[2]["op"], 0x9018)
        self.assertEqual(txns[2]["rx_data"], payload3)
        self.assertEqual(txns[2]["dt_ms"], 30)

    def test_decode_device_info(self) -> None:
        buf = (
            struct.pack("<HIH", 100, 6, 100)
            + encode_ptp_string("fujifilm.co.jp: 1.0;")
            + struct.pack("<H", 0)
            + encode_ptp_u16_array([0x1001, 0x1002, 0x1014, 0x9018])
            + encode_ptp_u16_array([0x4002])
            + encode_ptp_u16_array([0x5007, 0x5010, 0xD395])
            + encode_ptp_u16_array([0x3801])
            + encode_ptp_u16_array([0x3801, 0x3812, 0xB103])
            + encode_ptp_string("FUJIFILM")
            + encode_ptp_string("GFX100 II")
            + encode_ptp_string("2.51")
            + encode_ptp_string("REDACTED-TEST-SERIAL")
        )
        info = kit.decode_device_info(buf)
        self.assertEqual(info["device_version"], "2.51")
        self.assertEqual(info["manufacturer"], "FUJIFILM")
        self.assertEqual(info["model"], "GFX100 II")
        self.assertEqual(info["operations"], [0x1001, 0x1002, 0x1014, 0x9018])
        self.assertEqual(info["device_properties"], [0x5007, 0x5010, 0xD395])
        self.assertNotIn("serial_number", info)

        raw_info = kit.decode_device_info(buf, redact_serial=False)
        self.assertEqual(raw_info["serial_number"], "REDACTED-TEST-SERIAL")

    def test_decode_device_prop_desc_variants(self) -> None:
        # Signed INT16 enum (0x5010 exposureBias)
        buf_i16 = struct.pack("<HHBhhBHhhh", 0x5010, 0x0003, 1, 0, -333, 2, 3, -1000, -333, 1000)
        d_i16 = kit.decode_device_prop_desc(buf_i16)
        self.assertEqual(d_i16["datatype_name"], "INT16")
        self.assertEqual(d_i16["access"], "RW")
        self.assertEqual(d_i16["default"], 0)
        self.assertEqual(d_i16["current"], -333)
        self.assertEqual(d_i16["form"], {"kind": "enum", "values": [-1000, -333, 1000]})

        # Unsigned UINT32 range (0x500F ISO)
        buf_u32 = struct.pack("<HHBIIBIII", 0x500F, 0x0006, 1, 100, 400, 1, 80, 12800, 20)
        d_u32 = kit.decode_device_prop_desc(buf_u32)
        self.assertEqual(d_u32["datatype_name"], "UINT32")
        self.assertEqual(d_u32["current"], 400)
        self.assertEqual(d_u32["form"], {"kind": "range", "min": 80, "max": 12800, "step": 20})

        # STR range (0xD395 focusArea)
        buf_str_range = (
            struct.pack("<HHB", 0xD395, 0xFFFF, 1)
            + encode_ptp_string("/a,b,c/x,y,z/1,1,1")
            + encode_ptp_string("3,2,4")
            + bytes([1])
            + encode_ptp_string("-6,-4,1")
            + encode_ptp_string("6,4,6")
            + encode_ptp_string("1,1,1")
        )
        d_str = kit.decode_device_prop_desc(buf_str_range)
        self.assertEqual(d_str["datatype_name"], "STR")
        self.assertEqual(d_str["current"], "3,2,4")
        self.assertEqual(
            d_str["form"],
            {"kind": "range", "min": "-6,-4,1", "max": "6,4,6", "step": "1,1,1"},
        )

        # STR enum (0x5003 ImageSize)
        buf_str_enum = (
            struct.pack("<HHB", 0x5003, 0xFFFF, 1)
            + encode_ptp_string("11648x8736")
            + encode_ptp_string("4000x3000")
            + struct.pack("<BH", 2, 2)
            + encode_ptp_string("11648x8736")
            + encode_ptp_string("4000x3000")
        )
        d_se = kit.decode_device_prop_desc(buf_str_enum)
        self.assertEqual(d_se["form"], {"kind": "enum", "values": ["11648x8736", "4000x3000"]})

        # UNDEF (0xD212)
        buf_undef = struct.pack("<HHB", 0xD212, 0x0000, 0)
        d_undef = kit.decode_device_prop_desc(buf_undef)
        self.assertEqual(d_undef["datatype_name"], "UNDEF")
        self.assertEqual(d_undef["access"], "RO")
        self.assertIsNone(d_undef["current"])

        # 0x2002 error handling in extract_census_from_transactions
        txns = [
            {
                "op": 0x1014,
                "params": [0xD246],
                "resp_code": 0x2002,
                "rx_data": b"",
                "dt_ms": 4,
            }
        ]
        _, props = kit.extract_census_from_transactions(txns)
        self.assertEqual(props[0xD246]["resp_code"], 0x2002)
        self.assertEqual(props[0xD246]["resp_hex"], "0x2002")

    def test_diff_censuses_and_catalog_enrichment(self) -> None:
        base = {
            0x5007: {"resp_code": 0x2001, "datatype_name": "UINT16", "get_set": 1, "current": 280, "form": {"kind": "enum", "values": [280, 400]}},
            0x5011: {"resp_code": 0x2001, "datatype_name": "STR", "get_set": 1, "current": "20261229T100000", "form": {"kind": "none"}},
            0xD171: {"resp_code": 0x2002, "resp_hex": "0x2002"},
            0xD208: {"resp_code": 0x2001, "datatype_name": "UINT16", "get_set": 1, "current": 0, "form": {"kind": "none"}},
            0xD001: {"resp_code": 0x2001, "datatype_name": "UINT16", "get_set": 1, "current": 1, "form": {"kind": "enum", "values": [1, 2]}},
        }
        target = {
            0x5007: {"resp_code": 0x2001, "datatype_name": "UINT16", "get_set": 1, "current": 400, "form": {"kind": "enum", "values": [280, 400]}},
            0x5011: {"resp_code": 0x2001, "datatype_name": "STR", "get_set": 1, "current": "20261229T100500", "form": {"kind": "none"}},
            0xD171: {"resp_code": 0x2001, "datatype_name": "UINT16", "get_set": 1, "current": 0, "form": {"kind": "enum", "values": [1, 2, 3]}},
            0xD208: {"resp_code": 0x2002, "resp_hex": "0x2002"},
            0xD001: {"resp_code": 0x2001, "datatype_name": "UINT16", "get_set": 1, "current": 1, "form": {"kind": "enum", "values": [1, 2]}},
        }
        catalog = {
            0x5007: {"catalog_name": "aperture", "native_names": ["_SDK_GetFNumber"]},
            0xD171: {"catalog_name": "focusPosition", "native_names": ["_SDK_SetFocusPos"]},
        }

        diff_default = kit.diff_censuses(base, target, catalog_names=catalog, include_clock=False)
        self.assertEqual([x["prop_code"] for x in diff_default["unlocked"]], [0xD171])
        self.assertEqual(diff_default["unlocked"][0]["catalog_name"], "focusPosition")
        self.assertEqual([x["prop_code"] for x in diff_default["locked"]], [0xD208])
        self.assertEqual([x["prop_code"] for x in diff_default["changed"]], [0x5007])
        self.assertEqual(diff_default["changed"][0]["catalog_name"], "aperture")
        self.assertEqual(diff_default["changed"][0]["changes"]["current"], {"before": 280, "after": 400})
        self.assertEqual(diff_default["unchanged_count"], 1)

        diff_with_clock = kit.diff_censuses(base, target, catalog_names=catalog, include_clock=True)
        self.assertEqual([x["prop_code"] for x in diff_with_clock["changed"]], [0x5007, 0x5011])

    def test_decode_object_info(self) -> None:
        buf = (
            struct.pack(
                "<IHHIHIIIIIIIHII",
                0x00010001,  # storageId
                0x3812,      # format: HEIF
                0,           # protectionStatus
                1310720,     # compressedSize
                0x3801,      # thumbFormat: JPEG
                388000,      # thumbCompressedSize
                1600,        # thumbPixWidth
                1200,        # thumbPixHeight
                4000,        # imagePixWidth
                3000,        # imagePixHeight
                10,          # imageBitDepth
                0,           # parentObject
                0,           # associationType
                0,           # associationDesc
                1,           # sequenceNumber
            )
            + encode_ptp_string("DSCF0001.HIF")
            + encode_ptp_string("20261229T120000")
            + encode_ptp_string("20261229T120000")
            + encode_ptp_string("")
        )
        info = kit.decode_object_info(buf)
        self.assertEqual(info["storage_id"], 0x00010001)
        self.assertEqual(info["format"], 0x3812)
        self.assertEqual(info["format_name"], "HEIF")
        self.assertEqual(info["compressed_size"], 1310720)
        self.assertEqual(info["thumb_format"], 0x3801)
        self.assertEqual(info["thumb_compressed_size"], 388000)
        self.assertEqual(info["thumb_pix"], [1600, 1200])
        self.assertEqual(info["image_pix"], [4000, 3000])
        self.assertEqual(info["filename"], "DSCF0001.HIF")
        self.assertEqual(info["capture_date"], "20261229T120000")

    def test_inspect_jpeg(self) -> None:
        jpg = build_synthetic_jpeg(
            width=4000,
            height=3000,
            precision=8,
            sampling=((2, 1), (1, 1), (1, 1)),
            icc_desc="Adobe RGB (1998)",
            exif_color_space=65535,
            exif_interop="R03",
        )
        meta = kit.inspect_jpeg(jpg)
        self.assertTrue(meta["valid"])
        self.assertEqual(meta["sof"], "SOF0")
        self.assertEqual(meta["width"], 4000)
        self.assertEqual(meta["height"], 3000)
        self.assertEqual(meta["precision"], 8)
        self.assertEqual(meta["subsampling"], "4:2:2")
        self.assertTrue(meta["icc_present"])
        self.assertEqual(meta["icc_chunks"], 2)
        self.assertEqual(meta["icc_description"], "Adobe RGB (1998)")
        self.assertEqual(meta["exif_color_space"], 65535)
        self.assertEqual(meta["exif_interop_index"], "R03")
        self.assertEqual(meta["color_gamut"], "Adobe RGB (R03)")

    def test_inspect_heic_bmff(self) -> None:
        heic = build_synthetic_heic(
            width=4000,
            height=3000,
            profile_idc=4,
            chroma_idc=2,
            bit_depth=10,
            primaries=1,
            transfer=13,
            matrix=1,
            full_range=True,
        )
        meta = kit.inspect_heic_bmff(heic)
        self.assertTrue(meta["valid"])
        self.assertEqual(meta["major_brand"], "heix")
        self.assertEqual(meta["compatible_brands"], ["mif1", "heic"])
        self.assertEqual(meta["width"], 4000)
        self.assertEqual(meta["height"], 3000)
        self.assertEqual(meta["profile"], "RExt")
        self.assertEqual(meta["chroma"], "4:2:2")
        self.assertEqual(meta["bit_depth_luma"], 10)
        self.assertEqual(meta["bit_depth_chroma"], 10)
        self.assertEqual(meta["pixi"], [[10, 10, 10]])
        self.assertEqual(len(meta["colr"]), 1)
        self.assertEqual(meta["colr"][0]["type"], "nclx")
        self.assertEqual(meta["colr"][0]["colour_primaries_name"], "BT.709/sRGB")
        self.assertEqual(meta["colr"][0]["transfer_name"], "sRGB")
        self.assertEqual(meta["colr"][0]["matrix_name"], "BT.709")
        self.assertTrue(meta["colr"][0]["full_range"])


class TestManifestAndPlanBuilders(unittest.TestCase):
    def _sample_base_manifest(self) -> dict[str, Any]:
        # Includes a native datetime.date value (as PyYAML emits from real manifests).
        return {
            "schema": "camera-config/v1",
            "camera": {"manufacturer": "FUJIFILM", "model": "GFX100 II", "firmware": "2.51"},
            "evidence": {
                "docPcssFw251": {
                    "kind": "doc",
                    "path": "evidence/PCSS_FW251_20261229.md",
                    "date": datetime.date(2026, 12, 29),
                }
            },
            "connections": {
                "wireless-tether": {
                    "actions": {
                        "shutter": {"mode": "shooting/stills", "initiator": {"steps": []}},
                        "startLiveView": {"mode": "shooting/stills", "initiator": {"steps": []}},
                        "pollLiveView": {"mode": "shooting/stills", "initiator": {"steps": []}},
                        "stopLiveView": {"mode": "shooting/stills", "initiator": {"steps": []}},
                    }
                }
            },
            "properties": {
                "0x5007": {"name": "aperture", "type": "u16", "access": "readWrite"},
                "0xd395": {"name": "focusArea", "type": "str", "access": "readWrite"},
                "0xd999": {"name": "catalogOnlyProp", "type": None, "access": "readWrite"},
            },
        }

    def test_deepcopy_handles_datetime_date_and_write_sweep_plan(self) -> None:
        base = self._sample_base_manifest()
        entries = [
            {"prop": "0x5007", "test_value": 400, "restore_value": 280},
            {"prop": "0xd395", "test_value": "0,0,4", "restore_value": "3,2,4", "kind": "str"},
            {"prop": "0xd999", "test_value": 2, "restore_value": 1},
        ]
        manifest, plan, restore_items = kit.build_write_sweep_manifest_and_plan(base, entries)

        # Base manifest must remain unmutated, and YAML dump must succeed with datetime.date intact.
        self.assertIsNone(base["properties"]["0xd999"]["type"])
        self.assertEqual(manifest["properties"]["0xd999"]["type"], "u16")
        dumped = yaml.safe_dump(manifest, sort_keys=False)
        self.assertIn("2026-12-29", dumped)

        self.assertEqual(plan["schema"], "camera-initiator-session/v1")
        self.assertEqual([s["id"] for s in plan["steps"]], ["write-sweep", "final-restore"])
        # String values must be bound via runtime parameters on both sweep and restore steps.
        self.assertEqual(plan["steps"][0]["parameters"], {"t_1": "0,0,4", "r_1": "3,2,4"})
        self.assertEqual(plan["steps"][1]["parameters"], {"r_1": "3,2,4"})
        self.assertEqual(len(restore_items), 3)

        restore_steps = manifest["connections"]["wireless-tether"]["actions"]["autofocusRelease"]["initiator"]["steps"]
        self.assertEqual(restore_steps[-1], {"sendOp": "0x1007", "params": [0xFFFFFFFF, 0], "tolerant": True})

    def test_capture_matrix_plan_generation(self) -> None:
        base = self._sample_base_manifest()
        trial = {
            "name": "heic-s-normal",
            "set_props": {"0xd018": {"value": 3, "kind": "u16"}, "0xd1b2": {"value": 18, "kind": "u16"}},
            "image_size": "4000x3000",
            "fetch_thumb": True,
            "fetch_object": True,
            "check_card_capacity": True,
        }
        global_restore = {"0xd018": {"value": 2, "kind": "u16"}, "0xd1b2": {"value": 7, "kind": "u16"}}
        manifest, plan, restore_items = kit.build_capture_trial_manifest_and_plan(
            base, trial, global_restore=global_restore, post_shutter_hold_ms=1500
        )

        self.assertEqual(manifest["connections"]["wireless-tether"]["actions"]["shutter"]["mode"], "")
        self.assertEqual(
            [s["id"] for s in plan["steps"]],
            ["configure", "shoot", "settle", "drain-inspect", "restore-trial"],
        )
        self.assertEqual(plan["steps"][2], {"id": "settle", "kind": "hold", "durationMs": 1500})
        self.assertEqual(plan["steps"][0]["parameters"], {"c_2": "4000x3000"})
        self.assertEqual(manifest["properties"]["0x5003"]["type"], "str")
        self.assertEqual(len(restore_items), 2)

    def test_visual_sheet_plan_generation(self) -> None:
        base = self._sample_base_manifest()
        spec = {
            "pre_start_props": {"0xd174": {"value": 1, "kind": "u16"}},
            "restore": {"0xd01b": {"value": 1, "kind": "u16"}, "0xd174": {"value": 2, "kind": "u16"}},
            "steps": [
                {"name": "zoom-2x", "set_props": {"0xd01b": 2}, "settle_ms": 400, "poll_live_view": True, "scopes": ["0xd2a1"]},
                {"name": "pan-center", "set_props": {"0xd395": "0,0,4"}, "settle_ms": 250, "poll_live_view": True},
            ],
        }
        manifest, plan, restore_items, meta = kit.build_visual_sheet_manifest_and_plan(base, spec)
        step_ids = [s["id"] for s in plan["steps"]]
        # pre-start-props must precede start-lv; stop-lv and restore-visual must close the plan.
        self.assertEqual(step_ids[0], "pre-start-props")
        self.assertEqual(step_ids[1], "start-lv")
        self.assertEqual(step_ids[-2], "stop-lv")
        self.assertEqual(step_ids[-1], "restore-visual")
        self.assertIn("s0-zoom-2x-hold", step_ids)
        self.assertIn("s0-zoom-2x-sc0", step_ids)
        self.assertEqual(len(meta), 2)
        self.assertEqual(len(restore_items), 2)
        self.assertEqual(manifest["connections"]["wireless-tether"]["actions"]["startLiveView"]["mode"], "")


class TestOfflineParseTraceCli(unittest.TestCase):
    def test_parse_trace_cli_modes(self) -> None:
        heic = build_synthetic_heic()
        obj_info = (
            struct.pack(
                "<IHHIHIIIIIIIHII",
                1, 0x3812, 0, len(heic), 0x3801, 0, 0, 0, 4000, 3000, 10, 0, 0, 0, 1
            )
            + encode_ptp_string("DSCF0002.HIF")
            + encode_ptp_string("20261229T120000")
            + encode_ptp_string("")
            + encode_ptp_string("")
        )
        handles_payload = encode_ptp_u32_array([0x10000001])
        empty_handles = encode_ptp_u32_array([])

        frames = [
            ("tx", 10, compressed_frame(1, 0x1007, 1, struct.pack("<II", 0xFFFFFFFF, 0))),
            ("rx", 12, compressed_frame(2, 0x1007, 1, handles_payload)),
            ("rx", 14, compressed_frame(3, 0x2001, 1)),
            ("tx", 20, compressed_frame(1, 0x1008, 2, struct.pack("<I", 0x10000001))),
            ("rx", 24, compressed_frame(2, 0x1008, 2, obj_info)),
            ("rx", 26, compressed_frame(3, 0x2001, 2)),
            ("tx", 30, compressed_frame(1, 0x1009, 3, struct.pack("<I", 0x10000001))),
            ("rx", 40, compressed_frame(2, 0x1009, 3, heic)),
            ("rx", 42, compressed_frame(3, 0x2001, 3)),
            ("tx", 50, compressed_frame(1, 0x100B, 4, struct.pack("<I", 0x10000001))),
            ("rx", 55, compressed_frame(3, 0x2001, 4)),
            ("tx", 60, compressed_frame(1, 0x1007, 5, struct.pack("<II", 0xFFFFFFFF, 0))),
            ("rx", 62, compressed_frame(2, 0x1007, 5, empty_handles)),
            ("rx", 64, compressed_frame(3, 0x2001, 5)),
        ]

        with tempfile.TemporaryDirectory() as tmp:
            trace_path = Path(tmp) / "capture.jsonl"
            lines = [
                json.dumps(
                    {
                        "kind": "wire",
                        "elapsedMs": ms,
                        "direction": direction,
                        "channel": "command",
                        "frameId": i + 1,
                        "offset": 0,
                        "length": len(raw),
                        "hex": raw.hex(),
                    }
                )
                for i, (direction, ms, raw) in enumerate(frames)
            ]
            trace_path.write_text("\n".join(lines) + "\n", encoding="utf-8")

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = kit.main(["parse-trace", str(trace_path), "--mode", "objects", "--json"])
            self.assertEqual(rc, 0)
            parsed = json.loads(buf.getvalue())
            self.assertEqual(parsed["final_queue_count"], 0)
            self.assertEqual(len(parsed["objects"]), 1)
            self.assertEqual(parsed["objects"][0]["object"]["media"]["profile"], "RExt")

            buf2 = io.StringIO()
            with redirect_stdout(buf2):
                rc2 = kit.main(["parse-trace", str(trace_path), "--mode", "inspect-media", "--json"])
            self.assertEqual(rc2, 0)
            media_out = json.loads(buf2.getvalue())
            self.assertEqual(len(media_out["media"]), 1)
            self.assertEqual(media_out["media"][0]["media"]["chroma"], "4:2:2")

            buf3 = io.StringIO()
            with redirect_stdout(buf3):
                rc3 = kit.main(["parse-trace", str(trace_path), "--mode", "summary", "--json"])
            self.assertEqual(rc3, 0)
            summary_out = json.loads(buf3.getvalue())
            self.assertEqual(summary_out["transactions"], 5)
            self.assertEqual(summary_out["non_ok_count"], 0)

    def test_load_observation_bundle_and_catalog_json(self) -> None:
        obs_lines = [
            json.dumps({"schema": "camera-observation/v1", "kind": "bundleHeader", "ordinal": 0}),
            json.dumps(
                {
                    "schema": "camera-observation/v1",
                    "kind": "capability",
                    "subject": {
                        "type": "property",
                        "code": "0x5007",
                        "propertyType": "u16",
                        "access": "readWrite",
                        "supported": True,
                        "descriptor": {"form": "enum", "values": [280, 400]},
                    },
                }
            ),
        ]
        cat_doc = {
            "schema": "camera-static-candidates/v1",
            "candidates": [
                {
                    "kind": "property",
                    "code": "0x5007",
                    "catalogName": "aperture",
                    "nativeNames": ["_SDK_GetFNumber"],
                }
            ],
        }
        with tempfile.TemporaryDirectory() as tmp:
            obs_path = Path(tmp) / "obs.jsonl"
            cat_path = Path(tmp) / "cat.json"
            obs_path.write_text("\n".join(obs_lines) + "\n", encoding="utf-8")
            cat_path.write_text(json.dumps(cat_doc), encoding="utf-8")

            loaded = kit.load_census_source(obs_path)
            self.assertIn(0x5007, loaded)
            self.assertEqual(loaded[0x5007]["resp_code"], 0x2001)
            self.assertEqual(loaded[0x5007]["form"], {"kind": "enum", "values": [280, 400]})

            names = kit.load_catalog_names(cat_path)
            self.assertEqual(names[0x5007]["catalog_name"], "aperture")

    def test_contact_sheet_fallback_without_pillow(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            orig = kit.HAS_PILLOW
            try:
                kit.HAS_PILLOW = False
                built = kit.build_contact_sheet(
                    [{"path": str(Path(tmp) / "missing.jpg"), "label": "test"}],
                    Path(tmp) / "sheet.jpg",
                )
                self.assertFalse(built)
            finally:
                kit.HAS_PILLOW = orig


class TestReviewRegressions(unittest.TestCase):
    def _sample_base_manifest(self) -> dict[str, Any]:
        return {
            "schema": "camera-config/v1",
            "camera": {"manufacturer": "FUJIFILM", "model": "GFX100 II", "firmware": "2.51"},
            "connections": {
                "wireless-tether": {
                    "actions": {
                        "shutter": {"mode": "shooting/stills", "initiator": {"steps": []}},
                        "startLiveView": {"mode": "shooting/stills", "initiator": {"steps": []}},
                        "pollLiveView": {"mode": "shooting/stills", "initiator": {"steps": []}},
                        "stopLiveView": {
                            "mode": "shooting/stills",
                            "initiator": {"steps": [{"sendOp": "0x1018", "params": [1]}]},
                        },
                    }
                }
            },
            "properties": {
                "0x5007": {"name": "aperture", "type": "u16", "access": "readWrite"},
                "0x5010": {"name": "exposureBias", "type": "i16", "access": "readWrite"},
                "0xd171": {"name": "focusPosition", "type": "i16", "access": "readWrite"},
                "0xd20d": {"name": "mediaCapacity", "type": "str", "access": "readOnly"},
                "0xd395": {"name": "focusArea", "type": "str", "access": "readWrite"},
            },
        }

    def test_1_restore_drain_queue_capture_not_tolerant(self) -> None:
        action_def, _, _ = kit.build_restore_action_and_step(
            [("0x5007", 280, "u16")],
            verify_empty_queue=True,
            drain_queue=True,
        )
        steps = action_def["initiator"]["steps"]
        found_capture = False
        found_delete = False
        for step in steps:
            for cap in step.get("captures", []):
                if cap.get("as") == "ptpU32Array":
                    found_capture = True
                    self.assertFalse(step.get("tolerant", False))
            if "loop" in step:
                for body_step in step["loop"]["forEach"]["body"]:
                    if body_step.get("sendOp") == "0x100b":
                        found_delete = True
                        self.assertTrue(body_step.get("tolerant", False))
        self.assertTrue(found_capture)
        self.assertTrue(found_delete)

    def test_2_d20d_media_capacity_decoded_as_ptp_str(self) -> None:
        base = self._sample_base_manifest()
        trial = {"name": "cap-check", "check_card_capacity": True}
        manifest, _, _ = kit.build_capture_trial_manifest_and_plan(base, trial)
        self.assertEqual(manifest["properties"]["0xd20d"]["type"], "str")

        cap_str = "0,0,0,0,541,16,222801664,9,0,0,0,0"
        txns = [
            {
                "txid": 1,
                "op": 0x1015,
                "op_hex": "0x1015",
                "params": [0xD20D],
                "resp_code": 0x2001,
                "rx_data": encode_ptp_string(cap_str),
                "dt_ms": 5,
            }
        ]
        summary = kit.summarize_trace_objects(txns)
        self.assertEqual(len(summary["d20d_capacity_samples"]), 1)
        sample = summary["d20d_capacity_samples"][0]
        self.assertEqual(sample["raw"], cap_str)
        self.assertEqual(sample["values"], [0, 0, 0, 0, 541, 16, 222801664, 9, 0, 0, 0, 0])

    def test_3_visual_sheet_fallback_stop_live_view_is_tolerant(self) -> None:
        base = self._sample_base_manifest()
        fb_manifest, fb_plan = kit.build_visual_sheet_fallback_manifest_and_plan(
            base, [("0xd01b", 1, "u16")]
        )
        stop_lv = fb_manifest["connections"]["wireless-tether"]["actions"]["stopLiveView"]
        self.assertEqual(stop_lv["mode"], "")
        self.assertEqual(len(stop_lv["initiator"]["steps"]), 1)
        self.assertEqual(stop_lv["initiator"]["steps"][0]["sendOp"], "0x1018")
        self.assertTrue(stop_lv["initiator"]["steps"][0].get("tolerant", False))
        self.assertEqual([s["id"] for s in fb_plan["steps"]], ["stop-lv-fb", "fallback-restore"])

    def test_4_diff_trace_against_observation_bundle_and_single_line_jsonl(self) -> None:
        obs_lines = [
            json.dumps({"schema": "camera-observation/v1", "kind": "bundleHeader", "ordinal": 0}),
            json.dumps(
                {
                    "schema": "camera-observation/v1",
                    "kind": "capability",
                    "subject": {
                        "type": "property",
                        "code": "0x5007",
                        "propertyType": "u16",
                        "access": "readWrite",
                        "supported": True,
                        "descriptor": {"form": "enum", "values": [280, 400]},
                    },
                }
            ),
            json.dumps(
                {
                    "schema": "camera-observation/v1",
                    "kind": "capability",
                    "subject": {
                        "type": "property",
                        "code": "0xd158",
                        "propertyType": "i16",
                        "supported": True,
                        "descriptor": {"form": "range", "values": []},
                    },
                }
            ),
        ]
        # Decoded trace props have full UINT16/INT16 names, default/current, and range bounds.
        trace_props = {
            0x5007: {
                "prop_code": 0x5007,
                "resp_code": 0x2001,
                "datatype_name": "UINT16",
                "get_set": 1,
                "default": 280,
                "current": 400,
                "form": {"kind": "enum", "values": [280, 400]},
            },
            0xD158: {
                "prop_code": 0xD158,
                "resp_code": 0x2001,
                "datatype_name": "INT16",
                "get_set": 1,
                "default": 0,
                "current": 0,
                "form": {"kind": "range", "min": -10, "max": 10, "step": 1},
            },
        }
        with tempfile.TemporaryDirectory() as tmp:
            obs_path = Path(tmp) / "bundle.jsonl"
            obs_path.write_text("\n".join(obs_lines) + "\n", encoding="utf-8")
            base_props = kit.load_census_source(obs_path)
            self.assertEqual(base_props[0x5007]["datatype_name"], "UINT16")
            self.assertEqual(base_props[0xD158]["datatype_name"], "INT16")
            self.assertNotIn("get_set", base_props[0xD158])

            diff = kit.diff_censuses(base_props, trace_props)
            self.assertEqual(diff["changed"], [])
            self.assertEqual(diff["unchanged_count"], 2)

            # Single-line .jsonl must still be recognized as JSONL, not census.json.
            single_path = Path(tmp) / "single.jsonl"
            single_path.write_text(obs_lines[1] + "\n", encoding="utf-8")
            single_loaded = kit.load_census_source(single_path)
            self.assertIn(0x5007, single_loaded)

    def test_5_visual_sheet_preserves_negative_signed_int_literals(self) -> None:
        base = self._sample_base_manifest()
        spec = {
            "steps": [
                {"name": "focus-near", "set_props": {"0xd171": {"value": -20, "kind": "i16"}}, "poll_live_view": True},
                {
                    "name": "bias-neg",
                    "set_props": {"0xd901": {"value": -1000, "kind": "i32"}, "0xd395": {"value": "0,0,4", "kind": "str"}},
                    "poll_live_view": True,
                },
            ],
            "restore": {"0xd171": {"value": 0, "kind": "i16"}},
        }
        manifest, plan, _, _ = kit.build_visual_sheet_manifest_and_plan(base, spec)
        action = manifest["connections"]["wireless-tether"]["actions"]["completeObjectTransfer"]
        # Only stepIndex (u64) and STR properties should appear in params (never u64 for signed ints).
        param_map = {p["name"]: p["kind"] for p in action["initiator"]["params"]}
        self.assertEqual(param_map, {"stepIndex": "u64", "s_d395": "string"})

        branches = action["initiator"]["steps"]
        self.assertEqual(len(branches), 2)
        self.assertEqual(branches[0]["if"]["equals"], 0)
        self.assertEqual(branches[0]["if"]["then"][0]["value"], -20)
        self.assertEqual(branches[1]["if"]["equals"], 1)
        self.assertEqual(branches[1]["if"]["then"][0]["value"], -1000)
        self.assertEqual(branches[1]["if"]["then"][1]["value"], {"runtime": "s_d395", "ifMissing": "skip"})

        set_steps = [s for s in plan["steps"] if s.get("action") == "completeObjectTransfer"]
        self.assertEqual(set_steps[0]["parameters"], {"stepIndex": 0})
        self.assertEqual(set_steps[1]["parameters"], {"stepIndex": 1, "s_d395": "0,0,4"})

    def test_6_write_sweep_duplicate_prop_fallback_kind_decode_err_and_catalog(self) -> None:
        entries = [
            {"prop": "0x5007", "test_value": 400, "restore_value": 280, "kind": "u16"},
            {"prop": "0x5007", "test_value": 560, "restore_value": 280, "kind": "u16"},
        ]
        # First entry: 0x1014 fails (0x2002), falls back to kind='u16', succeeds cleanly.
        # Second entry: 0x1014 fails, after_test returns truncated 1-byte payload (caught cleanly).
        txns = [
            # Entry 0
            {"op": 0x1014, "params": [0x5007], "resp_code": 0x2002, "rx_data": b""},
            {"op": 0x1015, "params": [0x5007], "resp_code": 0x2001, "rx_data": struct.pack("<H", 280)},
            {"op": 0x1016, "params": [0x5007], "resp_code": 0x2001, "rx_data": b""},
            {"op": 0x1015, "params": [0x5007], "resp_code": 0x2001, "rx_data": struct.pack("<H", 400)},
            {"op": 0x1016, "params": [0x5007], "resp_code": 0x2001, "rx_data": b""},
            {"op": 0x1015, "params": [0x5007], "resp_code": 0x2001, "rx_data": struct.pack("<H", 280)},
            # Entry 1 (same prop code 0x5007!)
            {"op": 0x1014, "params": [0x5007], "resp_code": 0x2002, "rx_data": b""},
            {"op": 0x1015, "params": [0x5007], "resp_code": 0x2001, "rx_data": struct.pack("<H", 280)},
            {"op": 0x1016, "params": [0x5007], "resp_code": 0x2001, "rx_data": b""},
            {"op": 0x1015, "params": [0x5007], "resp_code": 0x2001, "rx_data": b"\x01"},  # truncated!
            {"op": 0x1016, "params": [0x5007], "resp_code": 0x2001, "rx_data": b""},
            {"op": 0x1015, "params": [0x5007], "resp_code": 0x2001, "rx_data": struct.pack("<H", 280)},
        ]
        catalog = {0x5007: {"catalog_name": "aperture", "native_names": []}}
        rows = kit._parse_write_sweep_results(entries, txns, catalog_names=catalog)
        self.assertEqual(len(rows), 2)
        self.assertTrue(rows[0]["passed"])
        self.assertEqual(rows[0]["name"], "aperture")
        self.assertEqual(rows[0]["after_test"], 400)
        self.assertFalse(rows[1]["passed"])
        self.assertIsNone(rows[1]["after_test"])
        self.assertIn("decode_errors", rows[1])

    def test_7_webcam_cmd_validation_timeout_and_jpeg_check(self) -> None:
        with self.assertRaises(ValueError):
            kit.parse_webcam_cmd("")
        with self.assertRaises(ValueError):
            kit.parse_webcam_cmd("echo 'unterminated")
        self.assertEqual(kit.parse_webcam_cmd("python3 -c 'print(1)'"), ["python3", "-c", "print(1)"])

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "out.jpg"
            # Non-JPEG stdout must be rejected and must not create file.
            ok, err = kit._capture_webcam_jpeg(["python3", "-c", "print('not a jpeg')"], dest, timeout_s=5.0)
            self.assertFalse(ok)
            self.assertIn("JPEG SOI", err or "")
            self.assertFalse(dest.exists())

            # Missing executable returns clean OSError failure.
            ok_os, err_os = kit._capture_webcam_jpeg(["nonexistent-webcam-bin-xyz"], dest, timeout_s=5.0)
            self.assertFalse(ok_os)
            self.assertIn("execution error", err_os or "")

            # Valid JPEG bytes succeed and write file.
            jpg_hex = build_synthetic_jpeg(width=320, height=240).hex()
            ok_good, err_good = kit._capture_webcam_jpeg(
                ["python3", "-c", f"import sys; sys.stdout.buffer.write(bytes.fromhex('{jpg_hex}'))"],
                dest,
                timeout_s=5.0,
            )
            self.assertTrue(ok_good)
            self.assertIsNone(err_good)
            self.assertTrue(dest.read_bytes().startswith(b"\xff\xd8"))

    def test_8_visual_sheet_alignment_preserves_labels_on_failed_step(self) -> None:
        jpg1 = build_synthetic_jpeg(width=640, height=480)
        scope1 = build_synthetic_jpeg(width=320, height=240)
        step_meta = [
            {
                "index": 0,
                "name": "zoom-1x",
                "poll_live_view": True,
                "lv_step_id": "s0-zoom-1x-lv",
                "scopes": ["0xd2a1"],
                "scope_step_ids": [("0xd2a1", "s0-zoom-1x-sc0")],
                "webcam": False,
            },
            {
                "index": 1,
                "name": "zoom-2x",
                "poll_live_view": True,
                "lv_step_id": "s1-zoom-2x-lv",
                "scopes": ["0xd2a1"],
                "scope_step_ids": [("0xd2a1", "s1-zoom-2x-sc0")],
                "webcam": False,
            },
        ]
        # Step 0 fails both live-view (0x2002) and scope (0x2002); step 1 succeeds both.
        txns = [
            {"txid": 10, "op": 0x9018, "params": [], "resp_code": 0x2002, "rx_data": b""},
            {"txid": 11, "op": 0x1015, "params": [0xD2A1], "resp_code": 0x2002, "rx_data": b""},
            {"txid": 12, "op": 0x9018, "params": [], "resp_code": 0x2001, "rx_data": jpg1},
            {"txid": 13, "op": 0x1015, "params": [0xD2A1], "resp_code": 0x2001, "rx_data": scope1},
        ]
        session_report = {
            "steps": [
                {"id": "s0-zoom-1x-lv", "transactionIds": [10]},
                {"id": "s0-zoom-1x-sc0", "transactionIds": [11]},
                {"id": "s1-zoom-2x-lv", "transactionIds": [12]},
                {"id": "s1-zoom-2x-sc0", "transactionIds": [13]},
            ]
        }

        with tempfile.TemporaryDirectory() as tmp:
            # With session-report.json
            tiles_rep = kit.align_visual_step_frames(step_meta, txns, Path(tmp) / "f1", session_report=session_report)
            self.assertEqual([t["step"] for t in tiles_rep], ["zoom-1x", "zoom-1x", "zoom-2x", "zoom-2x"])
            self.assertEqual([t["status"] for t in tiles_rep], ["missing", "missing", "ok", "ok"])
            self.assertIn("zoom-2x", tiles_rep[2]["label"])
            self.assertIn("zoom-2x scope 0xd2a1", tiles_rep[3]["label"])

            # Without session-report.json (trace-only fallback)
            tiles_raw = kit.align_visual_step_frames(step_meta, txns, Path(tmp) / "f2", session_report=None)
            self.assertEqual([t["step"] for t in tiles_raw], ["zoom-1x", "zoom-1x", "zoom-2x", "zoom-2x"])
            self.assertEqual([t["status"] for t in tiles_raw], ["missing", "missing", "ok", "ok"])
            self.assertIn("zoom-2x", tiles_raw[2]["label"])

    def test_9_normalize_hex_code_rules(self) -> None:
        self.assertEqual(kit.normalize_hex_code("0x5007"), (0x5007, "0x5007"))
        self.assertEqual(kit.normalize_hex_code("5007"), (0x5007, "0x5007"))
        self.assertEqual(kit.normalize_hex_code("500a"), (0x500A, "0x500a"))
        self.assertEqual(kit.normalize_hex_code(0x5007), (0x5007, "0x5007"))
        with self.assertRaises(ValueError):
            kit.normalize_hex_code(True)
        with self.assertRaises(ValueError):
            kit.normalize_hex_code(False)
        with self.assertRaises(ValueError):
            kit.normalize_hex_code("42")

    def test_10_usb_cli_and_trace_channels(self) -> None:
        parser = kit.build_arg_parser()
        args = parser.parse_args(
            [
                "capture-matrix",
                "--connection",
                "usb",
                "--manufacturer-index",
                "idx.yaml",
                "--model",
                "custom-body",
                "--usb-bus",
                "002",
                "--usb-address",
                "21",
                "--output-dir",
                "/tmp/out",
                "--spec",
                "spec.yaml",
            ]
        )
        self.assertEqual(args.connection, "usb")
        self.assertEqual(args.manufacturer_index, "idx.yaml")
        self.assertEqual(args.model, "custom-body")
        self.assertEqual(args.usb_bus, "002")
        self.assertEqual(args.usb_address, 21)

        # Ensure capture-matrix forEach step omits unsupported timeoutMs field
        base = {
            "schema": "camera-config/v1",
            "camera": {"manufacturer": "TEST", "model": "BODY", "firmware": "1.0"},
            "connections": {"usb": {"kind": "usb", "actions": {"shutter": {"mode": "", "initiator": {"steps": []}}}}},
        }
        manifest, _, _ = kit.build_capture_trial_manifest_and_plan(
            base,
            {"name": "t1", "fetch_object": True},
            connection="usb",
        )
        drain_steps = manifest["connections"]["usb"]["actions"]["completeObjectTransfer"]["initiator"]["steps"]
        loop_body = drain_steps[1]["loop"]["forEach"]["body"]
        get_object_steps = [s for s in loop_body if s.get("sendOp") == "0x1009"]
        self.assertEqual(len(get_object_steps), 1)
        self.assertEqual(get_object_steps[0].get("timeoutMs"), 60000)

        # Ensure parse_compressed_trace reassembles split USB bulk-in containers and coalesced frames
        # even when camera-initiator emits integer frameIds on every wire record.
        with tempfile.TemporaryDirectory() as tmpdir:
            trace_path = Path(tmpdir) / "usb.jsonl"
            req = struct.pack("<IHHII", 16, 1, 0x1009, 7, 0x00000001)
            payload = bytes(range(200))
            data_container = struct.pack("<IHHI", 12 + len(payload), 2, 0x1009, 7) + payload
            resp_container = struct.pack("<IHHI", 12, 3, 0x2001, 7)
            records = [
                {"kind": "wire", "channel": "usb-bulk-out", "direction": "tx", "frameId": 1, "elapsedMs": 10, "hex": req.hex()},
                {"kind": "wire", "channel": "usb-bulk-in", "direction": "rx", "frameId": 2, "elapsedMs": 15, "hex": data_container[:64].hex()},
                {"kind": "wire", "channel": "usb-bulk-in", "direction": "rx", "frameId": 3, "elapsedMs": 22, "hex": (data_container[64:] + resp_container).hex()},
            ]
            trace_path.write_text("\n".join(json.dumps(r) for r in records) + "\n", encoding="utf-8")
            txns = kit.parse_compressed_trace(trace_path)
            self.assertEqual(len(txns), 1)
            self.assertEqual(txns[0]["op"], 0x1009)
            self.assertEqual(txns[0]["rx_data"], payload)
            self.assertEqual(txns[0]["resp_code"], 0x2001)
            self.assertEqual(txns[0]["dt_ms"], 12)


if __name__ == "__main__":
    unittest.main()
