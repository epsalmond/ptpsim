#!/usr/bin/env python3
"""Reusable PCSS camera probe kit wrapping camera-initiator.

Provides deterministic capture, decoding, diffing, media inspection, and
guaranteed-restore workflows for PTP/IP wireless-tether camera probing.
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import re
import shlex
import shutil
import struct
import subprocess
import sys
from pathlib import Path
from typing import Any

import yaml

try:
    from PIL import Image, ImageDraw, ImageFont

    HAS_PILLOW = True
except ImportError:
    Image = None  # type: ignore[assignment]
    ImageDraw = None  # type: ignore[assignment]
    ImageFont = None  # type: ignore[assignment]
    HAS_PILLOW = False


DEFAULT_MANIFEST = "packages/camera-config-data/fuji/gfx100ii/gfx100ii.consolidated.yaml"
DEFAULT_MANUFACTURER = "packages/camera-config-data/fuji/fuji.yaml"
DEFAULT_CONNECTION = "wireless-tether"
DEFAULT_TERMINAL_NAME = "ptpsim-probe"

CLOCK_PROP_CODE = 0x5011

PTP_DATATYPES: dict[int, tuple[str, str | None]] = {
    0x0000: ("UNDEF", None),
    0x0001: ("INT8", "<b"),
    0x0002: ("UINT8", "<B"),
    0x0003: ("INT16", "<h"),
    0x0004: ("UINT16", "<H"),
    0x0005: ("INT32", "<i"),
    0x0006: ("UINT32", "<I"),
    0x0007: ("INT64", "<q"),
    0x0008: ("UINT64", "<Q"),
    0xFFFF: ("STR", None),
}

MANIFEST_TYPE_MAP: dict[str, str] = {
    "i8": "i8",
    "int8": "i8",
    "u8": "u8",
    "uint8": "u8",
    "i16": "i16",
    "int16": "i16",
    "u16": "u16",
    "uint16": "u16",
    "i32": "i32",
    "int32": "i32",
    "u32": "u32",
    "uint32": "u32",
    "i64": "i64",
    "int64": "i64",
    "u64": "u64",
    "uint64": "u64",
    "str": "str",
    "string": "str",
}

OBSERVATION_TYPE_TO_PTP: dict[str, str] = {
    "undef": "UNDEF",
    "i8": "INT8",
    "int8": "INT8",
    "u8": "UINT8",
    "uint8": "UINT8",
    "i16": "INT16",
    "int16": "INT16",
    "u16": "UINT16",
    "uint16": "UINT16",
    "i32": "INT32",
    "int32": "INT32",
    "u32": "UINT32",
    "uint32": "UINT32",
    "i64": "INT64",
    "int64": "INT64",
    "u64": "UINT64",
    "uint64": "UINT64",
    "str": "STR",
    "string": "STR",
    "u8a": "ARRAY_UINT8",
    "u16a": "ARRAY_UINT16",
    "u32a": "ARRAY_UINT32",
}

KIND_TO_PTP_CODE: dict[str, int] = {
    "undef": 0x0000,
    "i8": 0x0001,
    "int8": 0x0001,
    "u8": 0x0002,
    "uint8": 0x0002,
    "i16": 0x0003,
    "int16": 0x0003,
    "u16": 0x0004,
    "uint16": 0x0004,
    "i32": 0x0005,
    "int32": 0x0005,
    "u32": 0x0006,
    "uint32": 0x0006,
    "i64": 0x0007,
    "int64": 0x0007,
    "u64": 0x0008,
    "uint64": 0x0008,
    "str": 0xFFFF,
    "string": 0xFFFF,
}

PTP_OBJECT_FORMATS: dict[int, str] = {
    0x300D: "MOV",
    0x3801: "JPEG",
    0x3812: "HEIF",
    0xB103: "RAF",
    0xB105: "FUJI_HEIF",
    0xB982: "MP4",
}

PTP_RESPONSE_NAMES: dict[int, str] = {
    0x2001: "OK",
    0x2002: "GeneralError",
    0x2003: "SessionNotOpen",
    0x2004: "InvalidTransactionID",
    0x2005: "OperationNotSupported",
    0x2006: "ParameterNotSupported",
    0x2009: "InvalidObjectHandle",
    0x200A: "DevicePropNotSupported",
    0x200F: "AccessDenied",
    0x2019: "DeviceBusy",
    0x201B: "InvalidDevicePropFormat",
    0x201C: "InvalidDevicePropValue",
    0x201D: "InvalidParameter",
    0x201E: "SessionAlreadyOpen",
}

HEVC_PROFILES: dict[int, str] = {
    1: "Main",
    2: "Main 10",
    3: "Main Still Picture",
    4: "RExt",
}

HEVC_CHROMA: dict[int, str] = {
    0: "Monochrome",
    1: "4:2:0",
    2: "4:2:2",
    3: "4:4:4",
}

CICP_PRIMARIES: dict[int, str] = {
    1: "BT.709/sRGB",
    5: "BT.601-625",
    6: "BT.601-525",
    9: "BT.2020",
    12: "Display P3",
}

CICP_TRANSFER: dict[int, str] = {
    1: "BT.709",
    6: "BT.601",
    13: "sRGB",
    14: "BT.2020-10bit",
    16: "PQ/ST2084",
    18: "HLG",
}

CICP_MATRIX: dict[int, str] = {
    0: "Identity",
    1: "BT.709",
    5: "BT.601-625",
    6: "BT.601-525",
    9: "BT.2020-NCL",
}

STEP_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]*$")


def normalize_hex_code(code: int | str) -> tuple[int, str]:
    """Return (int_code, '0xabcd') for an integer or hexadecimal string code."""
    if isinstance(code, bool):
        raise ValueError(f"Boolean is not a valid 16-bit code: {code!r}")
    if isinstance(code, int):
        val = code
    elif isinstance(code, str):
        text = code.strip()
        if not text:
            raise ValueError("Empty property or operation code")
        if text.lower().startswith("0x"):
            val = int(text, 16)
        elif re.fullmatch(r"[0-9A-Fa-f]{4}", text):
            val = int(text, 16)
        else:
            raise ValueError(
                f"Ambiguous string code {code!r}: use '0x' prefix or a 4-digit hex code"
            )
    else:
        raise ValueError(f"Unsupported property or operation code: {code!r}")
    if not (0 <= val <= 0xFFFF):
        raise ValueError(f"16-bit code out of range: {val:#x}")
    return val, f"0x{val:04x}"


def format_hex(val: int | None) -> str:
    if val is None:
        return "none"
    return f"0x{val:04x}"


def sanitize_step_id(raw: str) -> str:
    cleaned = re.sub(r"[^A-Za-z0-9_-]+", "-", raw.strip()).strip("-_")
    if not cleaned or not cleaned[0].isalnum():
        cleaned = f"s-{cleaned}" if cleaned else "step"
    return cleaned


def decode_ptp_string(buf: bytes, offset: int) -> tuple[str, int]:
    """Decode a PTP UTF-16LE length-prefixed string."""
    if offset >= len(buf):
        return "", offset
    num_chars = buf[offset]
    offset += 1
    if num_chars == 0:
        return "", offset
    byte_len = num_chars * 2
    end = offset + byte_len
    if end > len(buf):
        raise ValueError(
            f"Truncated PTP string at offset {offset}: need {byte_len} bytes, have {len(buf) - offset}"
        )
    raw = buf[offset:end]
    text = raw.decode("utf-16-le", errors="replace").rstrip("\x00")
    return text, end


def decode_ptp_u16_array(buf: bytes, offset: int) -> tuple[list[int], int]:
    """Decode a PTP u32-counted u16 little-endian array."""
    if offset + 4 > len(buf):
        raise ValueError(f"Truncated PTP u16 array count at offset {offset}")
    (count,) = struct.unpack_from("<I", buf, offset)
    offset += 4
    byte_len = count * 2
    if offset + byte_len > len(buf):
        raise ValueError(
            f"Truncated PTP u16 array body at offset {offset}: count={count}, remaining={len(buf) - offset}"
        )
    values = list(struct.unpack_from(f"<{count}H", buf, offset))
    return values, offset + byte_len


def decode_ptp_u32_array(buf: bytes, offset: int = 0) -> tuple[list[int], int]:
    """Decode a PTP u32-counted u32 little-endian array (e.g. GetObjectHandles)."""
    if offset + 4 > len(buf):
        raise ValueError(f"Truncated PTP u32 array count at offset {offset}")
    (count,) = struct.unpack_from("<I", buf, offset)
    offset += 4
    byte_len = count * 4
    if offset + byte_len > len(buf):
        raise ValueError(
            f"Truncated PTP u32 array body at offset {offset}: count={count}, remaining={len(buf) - offset}"
        )
    values = list(struct.unpack_from(f"<{count}I", buf, offset))
    return values, offset + byte_len


def decode_ptp_scalar(buf: bytes, offset: int, datatype: int) -> tuple[Any, int]:
    """Decode a single PTP datatype value from buf starting at offset."""
    if datatype == 0x0000:
        return None, offset
    if datatype == 0xFFFF:
        return decode_ptp_string(buf, offset)
    if datatype in PTP_DATATYPES:
        _, fmt = PTP_DATATYPES[datatype]
        assert fmt is not None
        size = struct.calcsize(fmt)
        if offset + size > len(buf):
            raise ValueError(
                f"Truncated PTP scalar {datatype:#06x} at offset {offset}: need {size}, have {len(buf) - offset}"
            )
        (val,) = struct.unpack_from(fmt, buf, offset)
        return val, offset + size
    # Array datatypes 0x4001..0x4008
    if 0x4001 <= datatype <= 0x4008:
        elem_type = datatype & 0x0FFF
        _, fmt = PTP_DATATYPES[elem_type]
        assert fmt is not None
        if offset + 4 > len(buf):
            raise ValueError(f"Truncated PTP array count for {datatype:#06x} at offset {offset}")
        (count,) = struct.unpack_from("<I", buf, offset)
        offset += 4
        elem_size = struct.calcsize(fmt)
        if offset + count * elem_size > len(buf):
            raise ValueError(f"Truncated PTP array body for {datatype:#06x} at offset {offset}")
        items = list(struct.unpack_from(f"<{count}{fmt[1:]}", buf, offset))
        return items, offset + count * elem_size
    raise ValueError(f"Unsupported PTP datatype: {datatype:#06x}")


def decode_prop_value(buf: bytes, datatype: int) -> Any:
    """Decode a GetDevicePropValue (0x1015) payload given its PTP datatype."""
    if not buf:
        return None
    val, _ = decode_ptp_scalar(buf, 0, datatype)
    return val


def decode_device_info(buf: bytes, redact_serial: bool = True) -> dict[str, Any]:
    """Decode a PTP 0x1001 DeviceInfo payload."""
    if len(buf) < 10:
        raise ValueError(f"DeviceInfo payload too short: {len(buf)} bytes")
    off = 0
    standard_version, vendor_ext_id, vendor_ext_version = struct.unpack_from("<HIH", buf, off)
    off += 8
    vendor_ext_desc, off = decode_ptp_string(buf, off)
    if off + 2 > len(buf):
        raise ValueError("Truncated DeviceInfo functionalMode")
    (functional_mode,) = struct.unpack_from("<H", buf, off)
    off += 2
    operations, off = decode_ptp_u16_array(buf, off)
    events, off = decode_ptp_u16_array(buf, off)
    device_properties, off = decode_ptp_u16_array(buf, off)
    capture_formats, off = decode_ptp_u16_array(buf, off)
    image_formats, off = decode_ptp_u16_array(buf, off)
    manufacturer, off = decode_ptp_string(buf, off)
    model, off = decode_ptp_string(buf, off)
    device_version, off = decode_ptp_string(buf, off)
    serial_number, off = decode_ptp_string(buf, off)

    result: dict[str, Any] = {
        "standard_version": standard_version,
        "vendor_extension_id": vendor_ext_id,
        "vendor_extension_version": vendor_ext_version,
        "vendor_extension_desc": vendor_ext_desc,
        "functional_mode": functional_mode,
        "operations": operations,
        "operations_hex": [f"0x{op:04x}" for op in operations],
        "events": events,
        "events_hex": [f"0x{ev:04x}" for ev in events],
        "device_properties": device_properties,
        "device_properties_hex": [f"0x{p:04x}" for p in device_properties],
        "capture_formats": capture_formats,
        "image_formats": image_formats,
        "manufacturer": manufacturer,
        "model": model,
        "device_version": device_version,
    }
    if not redact_serial:
        result["serial_number"] = serial_number
    return result


def decode_device_prop_desc(buf: bytes) -> dict[str, Any]:
    """Decode a PTP 0x1014 DevicePropDesc payload."""
    if len(buf) < 5:
        raise ValueError(f"DevicePropDesc payload too short: {len(buf)} bytes")
    prop_code, datatype, get_set = struct.unpack_from("<HHB", buf, 0)
    off = 5
    if datatype in PTP_DATATYPES:
        datatype_name = PTP_DATATYPES[datatype][0]
    elif 0x4001 <= datatype <= 0x4008:
        datatype_name = f"ARRAY_{PTP_DATATYPES[datatype & 0x0FFF][0]}"
    else:
        datatype_name = f"0x{datatype:04x}"

    if datatype == 0x0000:
        return {
            "prop_code": prop_code,
            "prop_hex": f"0x{prop_code:04x}",
            "datatype": datatype,
            "datatype_name": datatype_name,
            "get_set": get_set,
            "access": "RW" if get_set == 1 else "RO",
            "default": None,
            "current": None,
            "form": {"kind": "none"},
        }

    default_val, off = decode_ptp_scalar(buf, off, datatype)
    current_val, off = decode_ptp_scalar(buf, off, datatype)

    form: dict[str, Any] = {"kind": "none"}
    if off < len(buf):
        form_flag = buf[off]
        off += 1
        if form_flag == 0:
            form = {"kind": "none"}
        elif form_flag == 1:
            min_v, off = decode_ptp_scalar(buf, off, datatype)
            max_v, off = decode_ptp_scalar(buf, off, datatype)
            step_v, off = decode_ptp_scalar(buf, off, datatype)
            form = {"kind": "range", "min": min_v, "max": max_v, "step": step_v}
        elif form_flag == 2:
            if off + 2 > len(buf):
                raise ValueError(f"Truncated enum count in DevicePropDesc {prop_code:#06x}")
            (count,) = struct.unpack_from("<H", buf, off)
            off += 2
            values = []
            for _ in range(count):
                item, off = decode_ptp_scalar(buf, off, datatype)
                values.append(item)
            form = {"kind": "enum", "values": values}
        else:
            form = {"kind": f"unknown({form_flag})", "raw_hex": buf[off:].hex()}

    return {
        "prop_code": prop_code,
        "prop_hex": f"0x{prop_code:04x}",
        "datatype": datatype,
        "datatype_name": datatype_name,
        "get_set": get_set,
        "access": "RW" if get_set == 1 else "RO",
        "default": default_val,
        "current": current_val,
        "form": form,
    }


def decode_object_info(buf: bytes) -> dict[str, Any]:
    """Decode a PTP 1.1 0x1008 ObjectInfo payload."""
    if len(buf) < 52:
        raise ValueError(f"ObjectInfo payload too short: {len(buf)} bytes")
    # PTP 1.1 ObjectInfo fixed header (52 bytes):
    # 0:u32 storageId, 4:u16 format, 6:u16 protection, 8:u32 compressedSize,
    # 12:u16 thumbFormat, 14:u32 thumbCompressedSize, 18:u32 thumbPixWidth,
    # 22:u32 thumbPixHeight, 26:u32 imagePixWidth, 30:u32 imagePixHeight,
    # 34:u32 imageBitDepth, 38:u32 parentObject, 42:u16 assocType,
    # 44:u32 assocDesc, 48:u32 sequenceNumber.
    (
        storage_id,
        obj_format,
        protection_status,
        compressed_size,
        thumb_format,
        thumb_compressed_size,
        thumb_pix_w,
        thumb_pix_h,
        image_pix_w,
        image_pix_h,
        image_bit_depth,
        parent_object,
        assoc_type,
        assoc_desc,
        seq_number,
    ) = struct.unpack_from("<IHHIHIIIIIIIHII", buf, 0)
    off = 52
    filename, off = decode_ptp_string(buf, off)
    capture_date, off = decode_ptp_string(buf, off)
    modification_date, off = decode_ptp_string(buf, off)
    keywords, off = decode_ptp_string(buf, off)

    return {
        "storage_id": storage_id,
        "format": obj_format,
        "format_hex": f"0x{obj_format:04x}",
        "format_name": PTP_OBJECT_FORMATS.get(obj_format, f"0x{obj_format:04x}"),
        "protection_status": protection_status,
        "compressed_size": compressed_size,
        "thumb_format": thumb_format,
        "thumb_format_hex": f"0x{thumb_format:04x}",
        "thumb_compressed_size": thumb_compressed_size,
        "thumb_pix": [thumb_pix_w, thumb_pix_h],
        "image_pix": [image_pix_w, image_pix_h],
        "image_bit_depth": image_bit_depth,
        "parent_object": parent_object,
        "association_type": assoc_type,
        "association_desc": assoc_desc,
        "sequence_number": seq_number,
        "filename": filename,
        "capture_date": capture_date,
        "modification_date": modification_date,
        "keywords": keywords,
    }


def _parse_exif_color_tags(tiff_bytes: bytes) -> tuple[int | None, str | None]:
    """Extract EXIF ColorSpace (0xA001) and InteropIndex (0x0001) from a TIFF header."""
    if len(tiff_bytes) < 8:
        return None, None
    endian_mark = tiff_bytes[:2]
    if endian_mark == b"II":
        endian = "<"
    elif endian_mark == b"MM":
        endian = ">"
    else:
        return None, None
    (magic, ifd0_off) = struct.unpack_from(f"{endian}HI", tiff_bytes, 2)
    if magic != 42:
        return None, None

    def read_ifd(ifd_off: int) -> dict[int, tuple[int, int, bytes]]:
        if ifd_off < 0 or ifd_off + 2 > len(tiff_bytes):
            return {}
        (count,) = struct.unpack_from(f"{endian}H", tiff_bytes, ifd_off)
        entries: dict[int, tuple[int, int, bytes]] = {}
        pos = ifd_off + 2
        for _ in range(count):
            if pos + 12 > len(tiff_bytes):
                break
            tag, typ, cnt = struct.unpack_from(f"{endian}HHI", tiff_bytes, pos)
            val_field = tiff_bytes[pos + 8 : pos + 12]
            entries[tag] = (typ, cnt, val_field)
            pos += 12
        return entries

    def decode_ascii(cnt: int, val_field: bytes) -> str:
        if cnt <= 4:
            raw = val_field[:cnt]
        else:
            (off,) = struct.unpack_from(f"{endian}I", val_field, 0)
            if off + cnt > len(tiff_bytes):
                return ""
            raw = tiff_bytes[off : off + cnt]
        return raw.rstrip(b"\x00").decode("ascii", errors="replace")

    ifd0 = read_ifd(ifd0_off)
    if 0x8769 not in ifd0:
        return None, None
    (_, _, exif_off_bytes) = ifd0[0x8769]
    (exif_off,) = struct.unpack_from(f"{endian}I", exif_off_bytes, 0)
    exif_ifd = read_ifd(exif_off)

    color_space: int | None = None
    if 0xA001 in exif_ifd:
        (_, _, cs_bytes) = exif_ifd[0xA001]
        (color_space,) = struct.unpack_from(f"{endian}H", cs_bytes, 0)

    interop_index: str | None = None
    if 0xA005 in exif_ifd:
        (_, _, interop_off_bytes) = exif_ifd[0xA005]
        (interop_off,) = struct.unpack_from(f"{endian}I", interop_off_bytes, 0)
        interop_ifd = read_ifd(interop_off)
        if 0x0001 in interop_ifd:
            (_, cnt, val_field) = interop_ifd[0x0001]
            interop_index = decode_ascii(cnt, val_field)

    return color_space, interop_index


def _extract_icc_description(icc_bytes: bytes) -> str | None:
    """Best-effort extraction of ICC profile 'desc' tag text without third-party libs."""
    if len(icc_bytes) < 132:
        return None
    (tag_count,) = struct.unpack_from(">I", icc_bytes, 128)
    pos = 132
    for _ in range(min(tag_count, 256)):
        if pos + 12 > len(icc_bytes):
            break
        sig = icc_bytes[pos : pos + 4]
        off, size = struct.unpack_from(">II", icc_bytes, pos + 4)
        pos += 12
        if sig == b"desc" and off + size <= len(icc_bytes) and size >= 12:
            tag_type = icc_bytes[off : off + 4]
            if tag_type == b"desc" and size >= 12:
                (slen,) = struct.unpack_from(">I", icc_bytes, off + 8)
                if off + 12 + slen <= len(icc_bytes):
                    return icc_bytes[off + 12 : off + 12 + slen].rstrip(b"\x00").decode("ascii", errors="replace")
            elif tag_type == b"mluc" and size >= 28:
                (rec_count,) = struct.unpack_from(">I", icc_bytes, off + 8)
                if rec_count >= 1:
                    str_len, str_off = struct.unpack_from(">II", icc_bytes, off + 20)
                    start = off + str_off
                    if start + str_len <= len(icc_bytes):
                        return icc_bytes[start : start + str_len].decode("utf-16-be", errors="replace").rstrip("\x00")
    return None


def inspect_jpeg(buf: bytes) -> dict[str, Any]:
    """Inspect JPEG SOF dimensions, precision, subsampling, APP2 ICC, and EXIF color tags."""
    result: dict[str, Any] = {
        "valid": False,
        "size_bytes": len(buf),
        "sof": None,
        "width": None,
        "height": None,
        "precision": None,
        "components": None,
        "subsampling": None,
        "icc_present": False,
        "icc_chunks": 0,
        "icc_bytes": 0,
        "icc_description": None,
        "exif_color_space": None,
        "exif_interop_index": None,
        "color_gamut": "unknown",
    }
    if len(buf) < 4 or buf[0:2] != b"\xff\xd8":
        return result
    result["valid"] = True
    icc_parts: dict[int, bytes] = {}
    pos = 2
    n = len(buf)
    while pos < n - 1:
        if buf[pos] != 0xFF:
            pos += 1
            continue
        while pos < n and buf[pos] == 0xFF:
            pos += 1
        if pos >= n:
            break
        marker = buf[pos]
        pos += 1
        if marker in (0xD8, 0xD9, 0x01) or (0xD0 <= marker <= 0xD7):
            if marker == 0xD9:
                break
            continue
        if pos + 2 > n:
            break
        (seg_len,) = struct.unpack_from(">H", buf, pos)
        if seg_len < 2 or pos + seg_len > n:
            break
        seg_data = buf[pos + 2 : pos + seg_len]
        pos += seg_len

        if marker in (0xC0, 0xC1, 0xC2) and len(seg_data) >= 6:
            sof_names = {0xC0: "SOF0", 0xC1: "SOF1", 0xC2: "SOF2"}
            precision = seg_data[0]
            height, width = struct.unpack_from(">HH", seg_data, 1)
            comp_count = seg_data[5]
            result["sof"] = sof_names[marker]
            result["precision"] = precision
            result["width"] = width
            result["height"] = height
            result["components"] = comp_count
            if comp_count == 1:
                result["subsampling"] = "grayscale"
            elif comp_count >= 3 and len(seg_data) >= 6 + comp_count * 3:
                factors = []
                for idx in range(comp_count):
                    sf = seg_data[6 + idx * 3 + 1]
                    factors.append((sf >> 4, sf & 0x0F))
                h0, v0 = factors[0]
                h1, v1 = factors[1]
                h2, v2 = factors[2]
                if h1 == h2 and v1 == v2:
                    if (h0, v0) == (h1, v1):
                        result["subsampling"] = "4:4:4"
                    elif h0 == 2 * h1 and v0 == v1:
                        result["subsampling"] = "4:2:2"
                    elif h0 == 2 * h1 and v0 == 2 * v1:
                        result["subsampling"] = "4:2:0"
                    elif h0 == h1 and v0 == 2 * v1:
                        result["subsampling"] = "4:4:0"
                    else:
                        result["subsampling"] = f"{h0}x{v0}/{h1}x{v1}"
        elif marker == 0xE2 and seg_data.startswith(b"ICC_PROFILE\x00") and len(seg_data) >= 14:
            seq = seg_data[12]
            icc_parts[seq] = seg_data[14:]
        elif marker == 0xE1 and seg_data.startswith(b"Exif\x00\x00"):
            cs, interop = _parse_exif_color_tags(seg_data[6:])
            if cs is not None:
                result["exif_color_space"] = cs
            if interop is not None:
                result["exif_interop_index"] = interop
        elif marker == 0xDA:
            # Start of Scan; metadata markers precede SOS.
            break

    if icc_parts:
        icc_blob = b"".join(icc_parts[k] for k in sorted(icc_parts))
        result["icc_present"] = True
        result["icc_chunks"] = len(icc_parts)
        result["icc_bytes"] = len(icc_blob)
        result["icc_description"] = _extract_icc_description(icc_blob)

    if result["exif_interop_index"] == "R03":
        result["color_gamut"] = "Adobe RGB (R03)"
    elif result["exif_interop_index"] == "R98" or result["exif_color_space"] == 1:
        result["color_gamut"] = "sRGB"
    elif result["icc_description"]:
        result["color_gamut"] = str(result["icc_description"])
    elif result["exif_color_space"] == 65535:
        result["color_gamut"] = "Uncalibrated"

    return result


def _iter_bmff_boxes(buf: bytes, start: int, end: int) -> list[tuple[str, int, int]]:
    """Iterate ISO BMFF boxes within buf[start:end], returning (box_type, payload_start, box_end)."""
    boxes: list[tuple[str, int, int]] = []
    pos = start
    while pos + 8 <= end:
        (size32,) = struct.unpack_from(">I", buf, pos)
        btype = buf[pos + 4 : pos + 8].decode("latin-1")
        header_len = 8
        if size32 == 1:
            if pos + 16 > end:
                break
            (size,) = struct.unpack_from(">Q", buf, pos + 8)
            header_len = 16
        elif size32 == 0:
            size = end - pos
        else:
            size = size32
        if size < header_len or pos + size > end:
            break
        boxes.append((btype, pos + header_len, pos + size))
        pos += size
    return boxes


def inspect_heic_bmff(buf: bytes) -> dict[str, Any]:
    """Inspect ISO BMFF HEIC/HEIF metadata (ftyp, ispe, pixi, hvcC, colr/nclx)."""
    result: dict[str, Any] = {
        "valid": False,
        "size_bytes": len(buf),
        "major_brand": None,
        "minor_version": None,
        "compatible_brands": [],
        "width": None,
        "height": None,
        "ispe": [],
        "pixi": [],
        "hvcc": [],
        "colr": [],
        "profile": None,
        "chroma": None,
        "bit_depth_luma": None,
        "bit_depth_chroma": None,
    }
    top_boxes = _iter_bmff_boxes(buf, 0, len(buf))
    if not top_boxes or top_boxes[0][0] != "ftyp":
        return result
    result["valid"] = True

    def parse_ipco(p_start: int, p_end: int) -> None:
        for btype, c_start, c_end in _iter_bmff_boxes(buf, p_start, p_end):
            payload = buf[c_start:c_end]
            if btype == "ispe" and len(payload) >= 12:
                width, height = struct.unpack_from(">II", payload, 4)
                result["ispe"].append({"width": width, "height": height})
            elif btype == "pixi" and len(payload) >= 5:
                num_ch = payload[4]
                if len(payload) >= 5 + num_ch:
                    bits = list(payload[5 : 5 + num_ch])
                    result["pixi"].append(bits)
            elif btype == "hvcC" and len(payload) >= 19:
                cfg_ver = payload[0]
                b1 = payload[1]
                profile_space = (b1 >> 6) & 0x03
                tier_flag = (b1 >> 5) & 0x01
                profile_idc = b1 & 0x1F
                level_idc = payload[12]
                chroma_idc = payload[16] & 0x03
                bit_luma = (payload[17] & 0x07) + 8
                bit_chroma = (payload[18] & 0x07) + 8
                result["hvcc"].append(
                    {
                        "configuration_version": cfg_ver,
                        "profile_space": profile_space,
                        "tier_flag": tier_flag,
                        "profile_idc": profile_idc,
                        "profile": HEVC_PROFILES.get(profile_idc, f"idc({profile_idc})"),
                        "level_idc": level_idc,
                        "chroma_idc": chroma_idc,
                        "chroma": HEVC_CHROMA.get(chroma_idc, f"idc({chroma_idc})"),
                        "bit_depth_luma": bit_luma,
                        "bit_depth_chroma": bit_chroma,
                    }
                )
            elif btype == "colr" and len(payload) >= 4:
                colour_type = payload[:4].decode("latin-1")
                if colour_type == "nclx" and len(payload) >= 11:
                    primaries, transfer, matrix = struct.unpack_from(">HHH", payload, 4)
                    full_range = bool((payload[10] >> 7) & 1)
                    result["colr"].append(
                        {
                            "type": "nclx",
                            "colour_primaries": primaries,
                            "colour_primaries_name": CICP_PRIMARIES.get(primaries, f"cicp({primaries})"),
                            "transfer_characteristics": transfer,
                            "transfer_name": CICP_TRANSFER.get(transfer, f"cicp({transfer})"),
                            "matrix_coefficients": matrix,
                            "matrix_name": CICP_MATRIX.get(matrix, f"cicp({matrix})"),
                            "full_range": full_range,
                        }
                    )
                elif colour_type in ("rICC", "prof"):
                    icc_blob = payload[4:]
                    result["colr"].append(
                        {
                            "type": colour_type,
                            "icc_bytes": len(icc_blob),
                            "icc_description": _extract_icc_description(icc_blob),
                        }
                    )

    for btype, p_start, p_end in top_boxes:
        if btype == "ftyp" and p_end - p_start >= 8:
            result["major_brand"] = buf[p_start : p_start + 4].decode("latin-1")
            (result["minor_version"],) = struct.unpack_from(">I", buf, p_start + 4)
            brands = []
            for bpos in range(p_start + 8, p_end - 3, 4):
                brands.append(buf[bpos : bpos + 4].decode("latin-1"))
            result["compatible_brands"] = brands
        elif btype == "meta" and p_end - p_start >= 4:
            # 'meta' is a FullBox (4-byte version/flags) containing child boxes.
            for mtype, m_start, m_end in _iter_bmff_boxes(buf, p_start + 4, p_end):
                if mtype == "iprp":
                    for itype, i_start, i_end in _iter_bmff_boxes(buf, m_start, m_end):
                        if itype == "ipco":
                            parse_ipco(i_start, i_end)

    if result["ispe"]:
        primary = max(result["ispe"], key=lambda item: item["width"] * item["height"])
        result["width"] = primary["width"]
        result["height"] = primary["height"]
    if result["hvcc"]:
        first_hvcc = result["hvcc"][0]
        result["profile"] = first_hvcc["profile"]
        result["chroma"] = first_hvcc["chroma"]
        result["bit_depth_luma"] = first_hvcc["bit_depth_luma"]
        result["bit_depth_chroma"] = first_hvcc["bit_depth_chroma"]

    return result


def parse_compressed_trace(trace_path: str | Path) -> list[dict[str, Any]]:
    """Reassemble Fuji compressed PTP command frames from a camera-initiator JSONL trace.

    Handles single-record 'wire' frames, streamed 'wireStart'/'wireChunk' sequences,
    and multi-chunk 'wire' records with offset > 0.
    """
    path = Path(trace_path)
    frames: list[dict[str, Any]] = []
    # Active multi-chunk frames keyed by frameId
    in_flight: dict[int, dict[str, Any]] = {}
    # Ordered list of frameIds for deterministic flushing
    frame_order: list[tuple[str, Any]] = []
    # Raw stream buffer for USB bulk-in transfers (which emit unchunked `wire` records
    # without frameId and may split large containers across multiple 64 KiB reads or
    # coalesce adjacent containers into one transfer).
    usb_rx_buf = bytearray()
    usb_rx_start_ms: Any = None
    usb_rx_end_ms: Any = None

    def _flush_usb_rx_frames(current_elapsed: Any) -> None:
        nonlocal usb_rx_start_ms
        while len(usb_rx_buf) >= 4:
            declared = struct.unpack_from("<I", usb_rx_buf, 0)[0]
            if declared < 12:
                usb_rx_buf.clear()
                usb_rx_start_ms = None
                break
            if len(usb_rx_buf) < declared:
                break
            frame_bytes = bytes(usb_rx_buf[:declared])
            del usb_rx_buf[:declared]
            frame_order.append(
                (
                    "single",
                    {
                        "frame_id": None,
                        "direction": "rx",
                        "start_ms": usb_rx_start_ms,
                        "end_ms": usb_rx_end_ms,
                        "bytes": frame_bytes,
                    },
                )
            )
            # Any subsequent coalesced container in the same transfer starts at
            # this transfer's timestamp rather than inheriting an earlier chunk.
            usb_rx_start_ms = current_elapsed if usb_rx_buf else None

    with path.open("r", encoding="utf-8") as fh:
        for line_no, raw_line in enumerate(fh, start=1):
            text = raw_line.strip()
            if not text:
                continue
            try:
                rec = json.loads(text)
            except json.JSONDecodeError as exc:
                raise ValueError(f"Malformed JSONL at {path}:{line_no}: {exc}") from exc

            kind = rec.get("kind")
            channel = rec.get("channel")
            if channel not in ("command", "usb-bulk-out", "usb-bulk-in"):
                continue
            direction = rec.get("direction")
            elapsed = rec.get("elapsedMs")
            frame_id = rec.get("frameId")

            if kind == "wire" and channel == "usb-bulk-in" and int(rec.get("offset", 0)) == 0:
                raw_bytes = bytes.fromhex(rec.get("hex", ""))
                if not raw_bytes:
                    continue
                if not usb_rx_buf:
                    usb_rx_start_ms = elapsed
                usb_rx_end_ms = elapsed
                usb_rx_buf.extend(raw_bytes)
                _flush_usb_rx_frames(elapsed)
                continue

            if kind == "wireStart":
                if frame_id is None:
                    continue
                total_len = int(rec.get("length", 0))
                entry = {
                    "frame_id": frame_id,
                    "direction": direction,
                    "declared_total": total_len,
                    "start_ms": elapsed,
                    "end_ms": elapsed,
                    "chunks": {},
                }
                in_flight[frame_id] = entry
                frame_order.append(("chunked", frame_id))
            elif kind == "wireChunk":
                if frame_id is None:
                    continue
                entry = in_flight.get(frame_id)
                if entry is None:
                    entry = {
                        "frame_id": frame_id,
                        "direction": direction,
                        "declared_total": None,
                        "start_ms": elapsed,
                        "end_ms": elapsed,
                        "chunks": {},
                    }
                    in_flight[frame_id] = entry
                    frame_order.append(("chunked", frame_id))
                offset = int(rec.get("offset", 0))
                chunk_bytes = bytes.fromhex(rec.get("hex", ""))
                entry["chunks"][offset] = chunk_bytes
                if elapsed is not None:
                    entry["end_ms"] = elapsed
            elif kind == "wire":
                offset = int(rec.get("offset", 0))
                raw_bytes = bytes.fromhex(rec.get("hex", ""))
                if offset == 0:
                    if frame_id is not None and frame_id in in_flight:
                        in_flight[frame_id]["chunks"][0] = raw_bytes
                        if elapsed is not None:
                            in_flight[frame_id]["end_ms"] = elapsed
                    else:
                        # Peek declared length from header to detect whether more offset>0 wire chunks follow
                        declared = struct.unpack_from("<I", raw_bytes, 0)[0] if len(raw_bytes) >= 4 else len(raw_bytes)
                        if frame_id is not None and declared > len(raw_bytes):
                            entry = {
                                "frame_id": frame_id,
                                "direction": direction,
                                "declared_total": declared,
                                "start_ms": elapsed,
                                "end_ms": elapsed,
                                "chunks": {0: raw_bytes},
                            }
                            in_flight[frame_id] = entry
                            frame_order.append(("chunked", frame_id))
                        else:
                            frame_order.append(
                                (
                                    "single",
                                    {
                                        "frame_id": frame_id,
                                        "direction": direction,
                                        "start_ms": elapsed,
                                        "end_ms": elapsed,
                                        "bytes": raw_bytes,
                                    },
                                )
                            )
                else:
                    # Multi-chunk 'wire' record with offset > 0
                    target = in_flight.get(frame_id) if frame_id is not None else None
                    if target is None:
                        # Fallback: attach to most recent incomplete frame in same direction
                        for item_kind, item_val in reversed(frame_order):
                            if item_kind == "chunked":
                                cand = in_flight[item_val]
                                if cand["direction"] == direction:
                                    target = cand
                                    break
                    if target is not None:
                        target["chunks"][offset] = raw_bytes
                        if elapsed is not None:
                            target["end_ms"] = elapsed

    for item_kind, item_val in frame_order:
        if item_kind == "single":
            frames.append(item_val)
        else:
            entry = in_flight[item_val]
            assembled = bytearray()
            for off in sorted(entry["chunks"]):
                chunk = entry["chunks"][off]
                if off > len(assembled):
                    assembled.extend(b"\x00" * (off - len(assembled)))
                assembled[off : off + len(chunk)] = chunk
            frames.append(
                {
                    "frame_id": entry["frame_id"],
                    "direction": entry["direction"],
                    "start_ms": entry["start_ms"],
                    "end_ms": entry["end_ms"],
                    "bytes": bytes(assembled),
                }
            )

    transactions: list[dict[str, Any]] = []
    active_by_txid: dict[int, dict[str, Any]] = {}

    for frame in frames:
        raw = frame["bytes"]
        if len(raw) < 12:
            continue
        declared_len, ctype, code, txid = struct.unpack_from("<IHHI", raw, 0)
        if ctype not in (1, 2, 3) or declared_len < 12:
            continue
        body = raw[12:declared_len] if len(raw) >= declared_len else raw[12:]
        direction = frame["direction"]
        start_ms = frame["start_ms"]
        end_ms = frame["end_ms"]

        if ctype == 1 and direction == "tx":
            param_count = len(body) // 4
            params = list(struct.unpack_from(f"<{param_count}I", body, 0)) if param_count else []
            txn: dict[str, Any] = {
                "txid": txid,
                "op": code,
                "op_hex": f"0x{code:04x}",
                "params": params,
                "tx_data": b"",
                "tx_declared_len": 0,
                "rx_data": b"",
                "rx_declared_len": 0,
                "resp_code": None,
                "resp_hex": None,
                "resp_params": [],
                "tx_ms": start_ms,
                "rx_ms": None,
                "dt_ms": None,
                "data_ms": None,
            }
            transactions.append(txn)
            active_by_txid[txid] = txn
        elif ctype == 2:
            txn = active_by_txid.get(txid)
            if txn is None:
                txn = {
                    "txid": txid,
                    "op": code,
                    "op_hex": f"0x{code:04x}",
                    "params": [],
                    "tx_data": b"",
                    "tx_declared_len": 0,
                    "rx_data": b"",
                    "rx_declared_len": 0,
                    "resp_code": None,
                    "resp_hex": None,
                    "resp_params": [],
                    "tx_ms": start_ms,
                    "rx_ms": None,
                    "dt_ms": None,
                    "data_ms": None,
                }
                transactions.append(txn)
                active_by_txid[txid] = txn
            if direction == "tx":
                txn["tx_data"] = body
                txn["tx_declared_len"] = declared_len - 12
            else:
                txn["rx_data"] = body
                txn["rx_declared_len"] = declared_len - 12
                if start_ms is not None and end_ms is not None:
                    txn["data_ms"] = end_ms - start_ms
        elif ctype == 3 and direction == "rx":
            txn = active_by_txid.get(txid)
            if txn is None:
                continue
            param_count = len(body) // 4
            resp_params = list(struct.unpack_from(f"<{param_count}I", body, 0)) if param_count else []
            txn["resp_code"] = code
            txn["resp_hex"] = f"0x{code:04x}"
            txn["resp_params"] = resp_params
            txn["rx_ms"] = end_ms
            if txn["tx_ms"] is not None and end_ms is not None:
                txn["dt_ms"] = end_ms - txn["tx_ms"]

    return transactions


def load_catalog_names(catalog_path: str | Path | None) -> dict[int, dict[str, Any]]:
    """Load property names from camera-static-candidates/v1 JSON or a code->name map."""
    if catalog_path is None:
        return {}
    data = json.loads(Path(catalog_path).read_text(encoding="utf-8"))
    out: dict[int, dict[str, Any]] = {}
    if isinstance(data, dict) and isinstance(data.get("candidates"), list):
        for row in data["candidates"]:
            if row.get("kind") != "property" or "code" not in row:
                continue
            code_int, _ = normalize_hex_code(row["code"])
            out[code_int] = {
                "catalog_name": row.get("catalogName"),
                "native_names": row.get("nativeNames", []),
            }
    elif isinstance(data, dict):
        for k, v in data.items():
            try:
                code_int, _ = normalize_hex_code(k)
            except ValueError:
                continue
            if isinstance(v, str):
                out[code_int] = {"catalog_name": v, "native_names": []}
            elif isinstance(v, dict):
                out[code_int] = {
                    "catalog_name": v.get("catalog_name") or v.get("catalogName") or v.get("name"),
                    "native_names": v.get("native_names") or v.get("nativeNames") or [],
                }
    return out


def extract_census_from_transactions(txns: list[dict[str, Any]]) -> tuple[dict[str, Any] | None, dict[int, dict[str, Any]]]:
    """Extract DeviceInfo (0x1001) and DevicePropDesc (0x1014) census map from transactions."""
    dev_info: dict[str, Any] | None = None
    props: dict[int, dict[str, Any]] = {}
    for txn in txns:
        if txn["op"] == 0x1001 and txn["resp_code"] == 0x2001 and txn["rx_data"]:
            dev_info = decode_device_info(txn["rx_data"], redact_serial=True)
        elif txn["op"] == 0x1014 and txn["params"]:
            pcode = txn["params"][0]
            resp_code = txn["resp_code"]
            entry: dict[str, Any] = {
                "prop_code": pcode,
                "prop_hex": f"0x{pcode:04x}",
                "resp_code": resp_code,
                "resp_hex": format_hex(resp_code),
                "dt_ms": txn["dt_ms"],
            }
            if resp_code == 0x2001 and txn["rx_data"]:
                try:
                    entry.update(decode_device_prop_desc(txn["rx_data"]))
                except ValueError as exc:
                    entry["decode_error"] = str(exc)
            props[pcode] = entry
    return dev_info, props


def _is_jsonl_census_file(path: Path, raw: str) -> bool:
    """Distinguish JSONL (even single-line) from a single census.json object."""
    suffix = path.suffix.lower()
    if suffix == ".jsonl":
        return True
    if suffix == ".json":
        return False
    lines = [ln.strip() for ln in raw.splitlines() if ln.strip()]
    if not lines:
        return False
    if len(lines) > 1:
        try:
            json.loads(lines[0])
            return True
        except json.JSONDecodeError:
            return False
    try:
        first_obj = json.loads(lines[0])
    except json.JSONDecodeError:
        return False
    if isinstance(first_obj, dict):
        if first_obj.get("schema") == "camera-observation/v1":
            return True
        if first_obj.get("kind") in (
            "wire",
            "wireStart",
            "wireChunk",
            "step",
            "session",
            "outcome",
            "bundleHeader",
            "capability",
        ):
            return True
    return False


def _forms_differ(base_form: Any, target_form: Any) -> bool:
    """Compare two DevicePropDesc forms, tolerating partial range records without bounds."""
    if base_form == target_form:
        return False
    if not isinstance(base_form, dict) or not isinstance(target_form, dict):
        return True
    if base_form.get("kind") != target_form.get("kind"):
        return True
    if base_form.get("kind") == "range":
        bound_keys = ("min", "max", "step")
        base_has_bounds = any(k in base_form for k in bound_keys)
        target_has_bounds = any(k in target_form for k in bound_keys)
        if not base_has_bounds or not target_has_bounds:
            return False
    return base_form != target_form


def load_census_source(path: str | Path) -> dict[int, dict[str, Any]]:
    """Load a census map from census.json, a trace .jsonl, or a camera-observation/v1 .jsonl."""
    p = Path(path)
    raw = p.read_text(encoding="utf-8")
    if not _is_jsonl_census_file(p, raw):
        data = json.loads(raw)
        src = data.get("properties", data) if isinstance(data, dict) else {}
        out: dict[int, dict[str, Any]] = {}
        for k, v in src.items():
            code_int, _ = normalize_hex_code(k)
            item = dict(v)
            item.setdefault("prop_code", code_int)
            item.setdefault("prop_hex", f"0x{code_int:04x}")
            out[code_int] = item
        return out

    # JSONL: check whether canonical camera-observation/v1 or camera-initiator trace
    first_line = next((ln.strip() for ln in raw.splitlines() if ln.strip()), "")
    first_obj = json.loads(first_line) if first_line else {}
    if first_obj.get("schema") == "camera-observation/v1":
        out = {}
        for ln in raw.splitlines():
            ln = ln.strip()
            if not ln:
                continue
            rec = json.loads(ln)
            if rec.get("kind") != "capability":
                continue
            subj = rec.get("subject", {})
            if subj.get("type") != "property" or "code" not in subj:
                continue
            code_int, code_hex = normalize_hex_code(subj["code"])
            supported = bool(subj.get("supported", True))
            entry: dict[str, Any] = {
                "prop_code": code_int,
                "prop_hex": code_hex,
                "resp_code": 0x2001 if supported else 0x2002,
                "resp_hex": "0x2001" if supported else "0x2002",
            }
            raw_ptype = subj.get("propertyType")
            if isinstance(raw_ptype, str) and raw_ptype.strip():
                entry["datatype_name"] = OBSERVATION_TYPE_TO_PTP.get(
                    raw_ptype.strip().lower(), raw_ptype.strip().upper()
                )
            access_str = subj.get("access")
            if isinstance(access_str, str) and access_str.strip():
                if access_str == "readWrite":
                    entry["get_set"] = 1
                    entry["access"] = "RW"
                elif access_str == "readOnly":
                    entry["get_set"] = 0
                    entry["access"] = "RO"
                elif access_str.startswith("gs") and access_str[2:].isdigit():
                    entry["get_set"] = int(access_str[2:])
                    entry["access"] = access_str
            desc = subj.get("descriptor")
            if isinstance(desc, dict) and desc.get("form"):
                form_kind = desc["form"]
                form: dict[str, Any] = {"kind": form_kind}
                if form_kind == "enum":
                    form["values"] = desc.get("values", [])
                elif form_kind == "range":
                    for fld in ("min", "max", "step"):
                        if fld in desc:
                            form[fld] = desc[fld]
                entry["form"] = form
            out[code_int] = entry
        return out

    txns = parse_compressed_trace(p)
    _, props = extract_census_from_transactions(txns)
    return props


def _normalize_census_map(raw_map: dict[int | str, dict[str, Any]]) -> dict[int, dict[str, Any]]:
    norm: dict[int, dict[str, Any]] = {}
    for k, v in raw_map.items():
        code_int, _ = normalize_hex_code(k)
        norm[code_int] = v
    return norm


def diff_censuses(
    base_map: dict[int | str, dict[str, Any]],
    target_map: dict[int | str, dict[str, Any]],
    catalog_names: dict[int, dict[str, Any]] | None = None,
    include_clock: bool = False,
) -> dict[str, Any]:
    """Compare two property censuses into added, removed, unlocked, locked, and changed buckets."""
    base = _normalize_census_map(base_map)
    target = _normalize_census_map(target_map)
    cat = catalog_names or {}

    def enrich(code: int, payload: dict[str, Any]) -> dict[str, Any]:
        item = {"prop_code": code, "prop_hex": f"0x{code:04x}", **payload}
        if code in cat:
            if cat[code].get("catalog_name"):
                item["catalog_name"] = cat[code]["catalog_name"]
            if cat[code].get("native_names"):
                item["native_names"] = cat[code]["native_names"]
        return item

    added: list[dict[str, Any]] = []
    removed: list[dict[str, Any]] = []
    unlocked: list[dict[str, Any]] = []
    locked: list[dict[str, Any]] = []
    changed: list[dict[str, Any]] = []
    unchanged = 0

    for code in sorted(set(base) | set(target)):
        if not include_clock and code == CLOCK_PROP_CODE:
            continue
        in_base = code in base
        in_target = code in target
        if not in_base and in_target:
            added.append(enrich(code, {"after": target[code]}))
            continue
        if in_base and not in_target:
            removed.append(enrich(code, {"before": base[code]}))
            continue

        b = base[code]
        t = target[code]
        b_ok = b.get("resp_code") == 0x2001
        t_ok = t.get("resp_code") == 0x2001

        if not b_ok and t_ok:
            unlocked.append(
                enrich(
                    code,
                    {
                        "before_resp": b.get("resp_hex") or format_hex(b.get("resp_code")),
                        "after": t,
                    },
                )
            )
        elif b_ok and not t_ok:
            locked.append(
                enrich(
                    code,
                    {
                        "before": b,
                        "after_resp": t.get("resp_hex") or format_hex(t.get("resp_code")),
                    },
                )
            )
        elif not b_ok and not t_ok:
            if b.get("resp_code") != t.get("resp_code"):
                changed.append(
                    enrich(
                        code,
                        {
                            "changes": {
                                "resp_code": {
                                    "before": format_hex(b.get("resp_code")),
                                    "after": format_hex(t.get("resp_code")),
                                }
                            }
                        },
                    )
                )
            else:
                unchanged += 1
        else:
            diffs: dict[str, dict[str, Any]] = {}
            for field in ("datatype_name", "get_set", "default", "current", "form"):
                if field not in b or field not in t:
                    continue
                bv = b[field]
                tv = t[field]
                if bv is None or tv is None:
                    continue
                if field == "form":
                    if _forms_differ(bv, tv):
                        diffs[field] = {"before": bv, "after": tv}
                elif bv != tv:
                    diffs[field] = {"before": bv, "after": tv}
            if diffs:
                changed.append(enrich(code, {"changes": diffs}))
            else:
                unchanged += 1

    return {
        "added": added,
        "removed": removed,
        "unlocked": unlocked,
        "locked": locked,
        "changed": changed,
        "unchanged_count": unchanged,
    }


def ensure_property_declared(
    manifest: dict[str, Any],
    prop_code: int | str,
    kind: str | None = None,
    sample_value: Any = None,
) -> str:
    """Ensure prop_code has a concrete type in the temporary manifest copy."""
    _, code_hex = normalize_hex_code(prop_code)
    props = manifest.setdefault("properties", {})
    existing = props.get(code_hex)

    resolved_type: str | None = None
    if kind is not None:
        resolved_type = MANIFEST_TYPE_MAP.get(kind.strip().lower(), kind.strip().lower())
    elif isinstance(existing, dict) and existing.get("type"):
        resolved_type = str(existing["type"])
    elif isinstance(sample_value, str):
        resolved_type = "str"
    elif isinstance(sample_value, int):
        resolved_type = "i16" if sample_value < 0 else "u16"
    else:
        resolved_type = "u16"

    if existing is None or not isinstance(existing, dict):
        props[code_hex] = {
            "name": f"probeProp{code_hex[2:].upper()}",
            "type": resolved_type,
            "access": "readWrite",
        }
    elif not existing.get("type") or (kind is not None and existing.get("type") != resolved_type):
        existing["type"] = resolved_type
        existing.setdefault("access", "readWrite")

    return resolved_type


def build_probe_manifest(
    base_manifest: dict[str, Any],
    actions_override: dict[str, dict[str, Any]],
    connection: str = DEFAULT_CONNECTION,
    property_hints: list[tuple[int | str, str | None, Any]] | None = None,
    mode_neutral_verbs: list[str] | None = None,
) -> dict[str, Any]:
    """Deep-copy a base manifest and inject temporary mode-neutral probe actions."""
    # Always copy.deepcopy rather than json round-trip because YAML manifests
    # contain native datetime.date objects (e.g. evidence.*.date).
    manifest = copy.deepcopy(base_manifest)
    connections = manifest.setdefault("connections", {})
    conn_cfg = connections.setdefault(connection, {})
    actions = conn_cfg.setdefault("actions", {})

    for verb in mode_neutral_verbs or []:
        if verb in actions and isinstance(actions[verb], dict):
            actions[verb]["mode"] = ""

    for verb, action_def in actions_override.items():
        actions[verb] = copy.deepcopy(action_def)

    for pcode, kind, sample in property_hints or []:
        ensure_property_declared(manifest, pcode, kind=kind, sample_value=sample)

    return manifest


def build_session_plan(steps: list[dict[str, Any]]) -> dict[str, Any]:
    """Validate and wrap steps in a camera-initiator-session/v1 plan."""
    if not steps:
        raise ValueError("Session plan must contain at least one step")
    seen: set[str] = set()
    for step in steps:
        sid = step.get("id", "")
        if not STEP_ID_RE.match(sid):
            raise ValueError(f"Invalid session step id: {sid!r}")
        if sid in seen:
            raise ValueError(f"Duplicate session step id: {sid!r}")
        seen.add(sid)
    return {
        "schema": "camera-initiator-session/v1",
        "steps": steps,
    }


def make_set_prop_step(
    prop_code: int | str,
    value: Any,
    param_name: str,
    tolerant: bool = True,
) -> tuple[dict[str, Any], dict[str, Any] | None, tuple[str, Any] | None]:
    """Build a manifest setProp step, returning (step, optional_param_decl, optional_runtime_arg)."""
    _, code_hex = normalize_hex_code(prop_code)
    if isinstance(value, str):
        step: dict[str, Any] = {"setProp": code_hex, "value": {"runtime": param_name}}
        if tolerant:
            step["tolerant"] = True
        param_decl = {"name": param_name, "kind": "string", "required": True}
        return step, param_decl, (param_name, value)
    if isinstance(value, int) and not isinstance(value, bool):
        step = {"setProp": code_hex, "value": int(value)}
        if tolerant:
            step["tolerant"] = True
        return step, None, None
    raise ValueError(f"Unsupported property value for {code_hex}: {value!r}")


def build_restore_action_and_step(
    restore_items: list[tuple[int | str, Any, str | None]],
    verify_empty_queue: bool = True,
    drain_queue: bool = False,
    step_id: str = "restore-all",
    action_verb: str = "autofocusRelease",
) -> tuple[dict[str, Any], dict[str, Any], list[tuple[int | str, str | None, Any]]]:
    """Build a guaranteed restore action definition and session step."""
    steps: list[dict[str, Any]] = []
    params_decl: list[dict[str, Any]] = []
    runtime_args: dict[str, Any] = {}
    prop_hints: list[tuple[int | str, str | None, Any]] = []

    for idx, (pcode, val, kind) in enumerate(restore_items):
        _, code_hex = normalize_hex_code(pcode)
        prop_hints.append((code_hex, kind, val))
        s, pdecl, rarg = make_set_prop_step(code_hex, val, f"r_{idx}", tolerant=True)
        steps.append(s)
        steps.append({"getProp": code_hex, "tolerant": True})
        if pdecl:
            params_decl.append(pdecl)
        if rarg:
            runtime_args[rarg[0]] = rarg[1]

    if drain_queue:
        # ptpU32Array capture must not be tolerant (camera-config contract).
        steps.append(
            {
                "sendOp": "0x1007",
                "params": [0xFFFFFFFF, 0],
                "captures": [{"bind": "objectHandles", "as": "ptpU32Array"}],
            }
        )
        steps.append(
            {
                "loop": {
                    "forEach": {
                        "in": "objectHandles",
                        "bind": "handle",
                        "body": [
                            {"sendOp": "0x100b", "params": [{"runtime": "handle"}], "tolerant": True}
                        ],
                    }
                }
            }
        )

    if verify_empty_queue:
        steps.append({"sendOp": "0x1007", "params": [0xFFFFFFFF, 0], "tolerant": True})

    if not steps:
        steps.append({"sendOp": "0x1001", "params": []})

    action_def: dict[str, Any] = {
        "mode": "",
        "initiator": {
            "steps": steps,
        },
    }
    if params_decl:
        action_def["initiator"]["params"] = params_decl

    session_step: dict[str, Any] = {
        "id": sanitize_step_id(step_id),
        "kind": "action",
        "action": action_verb,
    }
    if runtime_args:
        session_step["parameters"] = runtime_args

    return action_def, session_step, prop_hints


def resolve_initiator_bin(explicit: str | None = None) -> str:
    """Locate the camera-initiator binary."""
    if explicit:
        return explicit
    for candidate in ("target/debug/camera-initiator", "target/release/camera-initiator"):
        if Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return candidate
    found = shutil.which("camera-initiator")
    if found:
        return found
    raise FileNotFoundError(
        "camera-initiator binary not found; build with 'cargo build -p camera-initiator' or pass --initiator-bin"
    )


def run_initiator_session(
    *,
    initiator_bin: str,
    manifest_obj: dict[str, Any],
    manufacturer_path: str,
    connection: str,
    terminal_name: str,
    plan_obj: dict[str, Any],
    run_dir: Path,
    camera: str | None = None,
    interface: str | None = None,
    run_id: str | None = None,
    max_frame_bytes: int | None = None,
    manufacturer_index: str | None = None,
    model: str | None = None,
    usb_bus: str | None = None,
    usb_address: int | None = None,
) -> tuple[int, Path, Path, Path, str, str]:
    """Write temp manifest and plan, invoke camera-initiator session, and return artifact paths."""
    run_dir.mkdir(parents=True, exist_ok=True)
    manifest_path = run_dir / "probe-manifest.yaml"
    plan_path = run_dir / "session-plan.yaml"
    trace_path = run_dir / "trace.jsonl"
    obs_path = run_dir / "observation.jsonl"
    session_out_dir = run_dir / "session-output"
    if session_out_dir.exists():
        # camera-initiator requires a fresh non-existent output dir.
        suffix = 1
        while (run_dir / f"session-output-{suffix}").exists():
            suffix += 1
        session_out_dir = run_dir / f"session-output-{suffix}"

    manifest_path.write_text(yaml.safe_dump(manifest_obj, sort_keys=False), encoding="utf-8")
    plan_path.write_text(yaml.safe_dump(plan_obj, sort_keys=False), encoding="utf-8")

    cmd = [
        initiator_bin,
        "--manifest",
        str(manifest_path),
        "--manufacturer",
        str(manufacturer_path),
        "--connection",
        connection,
        "--param",
        f"terminalName={terminal_name}",
        "--trace",
        str(trace_path),
        "--observation",
        str(obs_path),
    ]
    if manufacturer_index:
        cmd.extend(["--manufacturer-index", str(manufacturer_index)])
    if model:
        cmd.extend(["--model", str(model)])
    if usb_bus:
        cmd.extend(["--usb-bus", str(usb_bus)])
    if usb_address is not None:
        cmd.extend(["--usb-address", str(usb_address)])
    if camera:
        cmd.extend(["--camera", camera])
    if interface:
        cmd.extend(["--interface", interface])
    if run_id:
        cmd.extend(["--run-id", run_id])
    if max_frame_bytes is not None:
        cmd.extend(["--max-frame-bytes", str(max_frame_bytes)])
    cmd.extend(["session", "--plan", str(plan_path), "--output-dir", str(session_out_dir)])

    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    return proc.returncode, trace_path, obs_path, session_out_dir, proc.stdout, proc.stderr


def load_yaml_file(path: str | Path) -> Any:
    return yaml.safe_load(Path(path).read_text(encoding="utf-8"))


def extract_embedded_jpeg(buf: bytes) -> bytes | None:
    """Extract the first embedded JPEG (SOI..EOI) from a payload buffer."""
    soi = buf.find(b"\xff\xd8")
    if soi == -1:
        return None
    eoi = buf.rfind(b"\xff\xd9")
    if eoi == -1 or eoi <= soi:
        return buf[soi:]
    return buf[soi : eoi + 2]


def inspect_media_bytes(buf: bytes) -> dict[str, Any]:
    """Auto-detect and inspect JPEG or HEIC/HEIF bytes."""
    if len(buf) >= 2 and buf[:2] == b"\xff\xd8":
        info = inspect_jpeg(buf)
        info["media_kind"] = "jpeg"
        return info
    if len(buf) >= 12 and buf[4:8] == b"ftyp":
        info = inspect_heic_bmff(buf)
        info["media_kind"] = "heic"
        return info
    embedded = extract_embedded_jpeg(buf)
    if embedded is not None:
        info = inspect_jpeg(embedded)
        info["media_kind"] = "embedded-jpeg"
        info["container_size_bytes"] = len(buf)
        return info
    return {"media_kind": "unknown", "valid": False, "size_bytes": len(buf)}


def build_contact_sheet(
    tiles: list[dict[str, Any]],
    output_path: Path,
    tile_width: int = 640,
    cols: int = 3,
) -> bool:
    """Assemble labeled JPEG tiles into a single contact sheet when Pillow is available."""
    if not HAS_PILLOW or not tiles:
        return False
    assert Image is not None and ImageDraw is not None and ImageFont is not None

    loaded: list[tuple[str, Any]] = []
    for tile in tiles:
        raw_path = tile.get("path")
        if not raw_path:
            continue
        img_path = Path(raw_path)
        if not img_path.is_file():
            continue
        with Image.open(img_path) as im:
            rgb = im.convert("RGB")
            ratio = tile_width / max(rgb.width, 1)
            new_h = max(1, int(round(rgb.height * ratio)))
            resized = rgb.resize((tile_width, new_h))
            loaded.append((tile.get("label", img_path.name), resized))
    if not loaded:
        return False

    label_h = 34
    pad = 12
    cols = max(1, min(cols, len(loaded)))
    rows = (len(loaded) + cols - 1) // cols
    cell_h = max(im.height for _, im in loaded) + label_h
    sheet_w = cols * tile_width + (cols + 1) * pad
    sheet_h = rows * cell_h + (rows + 1) * pad

    sheet = Image.new("RGB", (sheet_w, sheet_h), (24, 24, 28))
    draw = ImageDraw.Draw(sheet)
    font = ImageFont.load_default()

    for idx, (label, im) in enumerate(loaded):
        r, c = divmod(idx, cols)
        x = pad + c * (tile_width + pad)
        y = pad + r * (cell_h + pad)
        sheet.paste(im, (x, y + label_h))
        draw.rectangle([x, y, x + tile_width, y + label_h - 2], fill=(40, 42, 48))
        draw.text((x + 8, y + 10), label, fill=(240, 240, 245), font=font)

    output_path.parent.mkdir(parents=True, exist_ok=True)
    sheet.save(output_path, format="JPEG", quality=90)
    return True


def _summarize_census_counts(props: dict[int, dict[str, Any]]) -> dict[str, int]:
    counts = {"total": len(props), "rw_multi": 0, "rw_single": 0, "ro": 0, "error": 0}
    for item in props.values():
        if item.get("resp_code") != 0x2001:
            counts["error"] += 1
        elif item.get("get_set") == 1:
            form = item.get("form") or {}
            if form.get("kind") == "enum" and len(form.get("values", [])) <= 1:
                counts["rw_single"] += 1
            else:
                counts["rw_multi"] += 1
        else:
            counts["ro"] += 1
    return counts


def _print_diff_summary(diff: dict[str, Any]) -> None:
    print(
        f"Diff: added={len(diff['added'])} removed={len(diff['removed'])} "
        f"unlocked={len(diff['unlocked'])} locked={len(diff['locked'])} "
        f"changed={len(diff['changed'])} unchanged={diff['unchanged_count']}"
    )
    for bucket in ("added", "removed", "unlocked", "locked", "changed"):
        rows = diff[bucket]
        if not rows:
            continue
        print(f"\n[{bucket}] ({len(rows)})")
        for row in rows:
            label = row.get("catalog_name") or ""
            if bucket == "unlocked":
                after = row["after"]
                print(
                    f"  {row['prop_hex']} {label:<28} {row['before_resp']} -> 0x2001 "
                    f"({after.get('datatype_name')} {after.get('access')} cur={after.get('current')})"
                )
            elif bucket == "locked":
                print(f"  {row['prop_hex']} {label:<28} 0x2001 -> {row['after_resp']}")
            elif bucket == "changed":
                fields = ", ".join(
                    f"{k}: {v['before']!r} -> {v['after']!r}" for k, v in row["changes"].items()
                )
                print(f"  {row['prop_hex']} {label:<28} {fields}")
            else:
                print(f"  {row['prop_hex']} {label}")


def _check_queue_count_from_trace(txns: list[dict[str, Any]]) -> int | None:
    """Return the handle count from the final 0x1007 GetObjectHandles transaction."""
    for txn in reversed(txns):
        if txn["op"] == 0x1007 and txn["resp_code"] == 0x2001 and len(txn["rx_data"]) >= 4:
            handles, _ = decode_ptp_u32_array(txn["rx_data"], 0)
            return len(handles)
    return None


def cmd_census(args: argparse.Namespace) -> int:
    initiator_bin = resolve_initiator_bin(args.initiator_bin)
    base_manifest = load_yaml_file(args.manifest)
    out_dir = Path(args.output_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    catalog = load_catalog_names(args.catalog)

    prop_list: list[int] = []
    if args.props:
        for raw in args.props.split(","):
            raw = raw.strip()
            if raw:
                code_int, _ = normalize_hex_code(raw)
                prop_list.append(code_int)

    dev_info: dict[str, Any] | None = None
    if not prop_list:
        # Phase 1: GetDeviceInfo (0x1001) to discover advertised properties.
        phase1_manifest = build_probe_manifest(
            base_manifest,
            actions_override={
                "readDeviceInfo": {
                    "mode": "",
                    "initiator": {"steps": [{"sendOp": "0x1001", "params": []}]},
                }
            },
            connection=args.connection,
        )
        phase1_plan = build_session_plan(
            [{"id": "device-info", "kind": "action", "action": "readDeviceInfo"}]
        )
        rc, trace1, _, _, _, stderr1 = run_initiator_session(
            initiator_bin=initiator_bin,
            manifest_obj=phase1_manifest,
            manufacturer_path=args.manufacturer,
            connection=args.connection,
            terminal_name=args.terminal_name,
            plan_obj=phase1_plan,
            run_dir=out_dir / "phase1-device-info",
            camera=args.camera,
            interface=args.interface,
            run_id=f"{args.run_id}-devinfo",
            max_frame_bytes=args.max_frame_bytes,
            **_usb_kwargs(args),
        )
        if rc != 0:
            print(f"census phase 1 (GetDeviceInfo) failed (rc={rc}):\n{stderr1}", file=sys.stderr)
            return rc
        txns1 = parse_compressed_trace(trace1)
        dev_info, _ = extract_census_from_transactions(txns1)
        if dev_info is None:
            print("census phase 1 did not yield a valid 0x1001 DeviceInfo payload", file=sys.stderr)
            return 1
        prop_list = list(dev_info["device_properties"])

    # Phase 2: GetDeviceInfo + full GetDevicePropDesc sweep in one retained session.
    sweep_steps: list[dict[str, Any]] = [{"sendOp": "0x1001", "params": []}]
    for pcode in prop_list:
        sweep_steps.append({"sendOp": "0x1014", "params": [pcode], "tolerant": True})

    phase2_manifest = build_probe_manifest(
        base_manifest,
        actions_override={
            "keepalive": {
                "mode": "",
                "initiator": {"steps": sweep_steps},
            }
        },
        connection=args.connection,
    )
    phase2_plan = build_session_plan(
        [{"id": "census-sweep", "kind": "action", "action": "keepalive"}]
    )
    rc, trace2, obs2, _, _, stderr2 = run_initiator_session(
        initiator_bin=initiator_bin,
        manifest_obj=phase2_manifest,
        manufacturer_path=args.manufacturer,
        connection=args.connection,
        terminal_name=args.terminal_name,
        plan_obj=phase2_plan,
        run_dir=out_dir,
        camera=args.camera,
        interface=args.interface,
        run_id=args.run_id,
        max_frame_bytes=args.max_frame_bytes,
        **_usb_kwargs(args),
    )
    if rc != 0:
        print(f"census sweep failed (rc={rc}):\n{stderr2}", file=sys.stderr)
        return rc

    txns = parse_compressed_trace(trace2)
    dev_info2, props = extract_census_from_transactions(txns)
    dev_info = dev_info2 or dev_info
    counts = _summarize_census_counts(props)

    census_doc = {
        "schema": "pcss-probe-census/v1",
        "device_info": dev_info,
        "counts": counts,
        "properties": {f"0x{k:04x}": v for k, v in sorted(props.items())},
        "artifacts": {"trace": str(trace2), "observation": str(obs2)},
    }
    census_path = out_dir / "census.json"
    census_path.write_text(json.dumps(census_doc, indent=2) + "\n", encoding="utf-8")

    ver = dev_info["device_version"] if dev_info else "unknown"
    ops_n = len(dev_info["operations"]) if dev_info else 0
    print(
        f"Census saved to {census_path}: DeviceVersion={ver} ops={ops_n} "
        f"props={counts['total']} (rw_multi={counts['rw_multi']}, "
        f"rw_single={counts['rw_single']}, ro={counts['ro']}, err={counts['error']})"
    )

    if args.diff_against:
        base_props = load_census_source(args.diff_against)
        diff = diff_censuses(
            base_props,
            props,
            catalog_names=catalog,
            include_clock=args.include_clock,
        )
        diff_path = out_dir / "diff.json"
        diff_path.write_text(json.dumps(diff, indent=2) + "\n", encoding="utf-8")
        _print_diff_summary(diff)

    return 0


def build_write_sweep_manifest_and_plan(
    base_manifest: dict[str, Any],
    entries: list[dict[str, Any]],
    connection: str = DEFAULT_CONNECTION,
    verify_empty_queue: bool = True,
) -> tuple[dict[str, Any], dict[str, Any], list[tuple[int | str, Any, str | None]]]:
    """Build temporary manifest and session plan for reversible write-sweep entries."""
    steps: list[dict[str, Any]] = []
    params_decl: list[dict[str, Any]] = []
    runtime_args: dict[str, Any] = {}
    prop_hints: list[tuple[int | str, str | None, Any]] = []
    restore_items: list[tuple[int | str, Any, str | None]] = []

    for idx, entry in enumerate(entries):
        _, code_hex = normalize_hex_code(entry["prop"])
        test_val = entry["test_value"]
        restore_val = entry["restore_value"]
        kind = entry.get("kind")
        prop_hints.append((code_hex, kind, test_val))
        restore_items.append((code_hex, restore_val, kind))

        steps.append({"sendOp": "0x1014", "params": [int(code_hex, 16)], "tolerant": True})
        steps.append({"getProp": code_hex, "tolerant": True})
        set_test, p_test, a_test = make_set_prop_step(code_hex, test_val, f"t_{idx}", tolerant=True)
        steps.append(set_test)
        if p_test:
            params_decl.append(p_test)
        if a_test:
            runtime_args[a_test[0]] = a_test[1]
        steps.append({"getProp": code_hex, "tolerant": True})
        set_rest, p_rest, a_rest = make_set_prop_step(code_hex, restore_val, f"r_{idx}", tolerant=True)
        steps.append(set_rest)
        if p_rest:
            params_decl.append(p_rest)
        if a_rest:
            runtime_args[a_rest[0]] = a_rest[1]
        steps.append({"getProp": code_hex, "tolerant": True})

    if verify_empty_queue:
        steps.append({"sendOp": "0x1007", "params": [0xFFFFFFFF, 0], "tolerant": True})

    sweep_action: dict[str, Any] = {"mode": "", "initiator": {"steps": steps}}
    if params_decl:
        sweep_action["initiator"]["params"] = params_decl

    restore_action, restore_step, restore_hints = build_restore_action_and_step(
        restore_items,
        verify_empty_queue=verify_empty_queue,
        step_id="final-restore",
        action_verb="autofocusRelease",
    )

    manifest = build_probe_manifest(
        base_manifest,
        actions_override={
            "keepalive": sweep_action,
            "autofocusRelease": restore_action,
        },
        connection=connection,
        property_hints=prop_hints + restore_hints,
    )

    sweep_step: dict[str, Any] = {"id": "write-sweep", "kind": "action", "action": "keepalive"}
    if runtime_args:
        sweep_step["parameters"] = runtime_args
    plan = build_session_plan([sweep_step, restore_step])
    return manifest, plan, restore_items


def _fallback_datatype_for_entry(entry: dict[str, Any]) -> int:
    kind = entry.get("kind")
    if isinstance(kind, str) and kind.strip():
        mapped = KIND_TO_PTP_CODE.get(kind.strip().lower())
        if mapped is not None:
            return mapped
    val = entry.get("test_value")
    if isinstance(val, str):
        return 0xFFFF
    if isinstance(val, int) and val < 0:
        return 0x0003
    return 0x0004


def _parse_write_sweep_results(
    entries: list[dict[str, Any]],
    txns: list[dict[str, Any]],
    catalog_names: dict[int, dict[str, Any]] | None = None,
) -> list[dict[str, Any]]:
    """Correlate write-sweep spec entries sequentially with trace 0x1014/0x1015/0x1016 txns."""
    cat = catalog_names or {}
    prop_ops = [t for t in txns if t["op"] in (0x1014, 0x1015, 0x1016) and t["params"]]
    cursor = 0
    rows: list[dict[str, Any]] = []

    for entry in entries:
        code_int, code_hex = normalize_hex_code(entry["prop"])
        # Advance to this entry's leading 0x1014 (or first matching op for code_int).
        while cursor < len(prop_ops) and prop_ops[cursor]["params"][0] != code_int:
            cursor += 1
        entry_txns: list[dict[str, Any]] = []
        if cursor < len(prop_ops) and prop_ops[cursor]["params"][0] == code_int:
            # Each write-sweep entry emits: 0x1014, 0x1015, 0x1016, 0x1015, 0x1016, 0x1015.
            expected_ops = (0x1014, 0x1015, 0x1016, 0x1015, 0x1016, 0x1015)
            # Consume up to 6 ops matching code_int, stopping before a second 0x1014.
            for exp_op in expected_ops:
                if cursor >= len(prop_ops):
                    break
                cand = prop_ops[cursor]
                if cand["params"][0] != code_int:
                    break
                if cand["op"] == 0x1014 and entry_txns:
                    break
                if cand["op"] == exp_op:
                    entry_txns.append(cand)
                    cursor += 1

        datatype = _fallback_datatype_for_entry(entry)
        for t in entry_txns:
            if t["op"] == 0x1014 and t["resp_code"] == 0x2001 and t["rx_data"]:
                try:
                    desc = decode_device_prop_desc(t["rx_data"])
                    if desc["datatype"] != 0x0000:
                        datatype = desc["datatype"]
                except (ValueError, struct.error):
                    pass
                break

        sets = [t for t in entry_txns if t["op"] == 0x1016]
        gets = [t for t in entry_txns if t["op"] == 0x1015]
        decode_errors: list[str] = []

        def val_at(seq: list[dict[str, Any]], i: int) -> Any:
            if i >= len(seq) or seq[i]["resp_code"] != 0x2001:
                return None
            try:
                return decode_prop_value(seq[i]["rx_data"], datatype)
            except (ValueError, struct.error) as exc:
                decode_errors.append(str(exc))
                return None

        set_test_rc = sets[0]["resp_code"] if len(sets) >= 1 else None
        set_restore_rc = sets[1]["resp_code"] if len(sets) >= 2 else None
        before_val = val_at(gets, 0)
        after_test_val = val_at(gets, 1)
        after_restore_val = val_at(gets, 2)
        passed = (
            set_test_rc == 0x2001
            and after_test_val == entry["test_value"]
            and set_restore_rc == 0x2001
            and after_restore_val == entry["restore_value"]
        )
        name = entry.get("name") or (cat[code_int].get("catalog_name") if code_int in cat else "") or ""
        row: dict[str, Any] = {
            "prop_hex": code_hex,
            "name": name,
            "test_value": entry["test_value"],
            "restore_value": entry["restore_value"],
            "before": before_val,
            "set_test_resp": format_hex(set_test_rc),
            "after_test": after_test_val,
            "set_restore_resp": format_hex(set_restore_rc),
            "after_restore": after_restore_val,
            "passed": passed,
        }
        if decode_errors:
            row["decode_errors"] = decode_errors
        rows.append(row)
    return rows


def cmd_write_sweep(args: argparse.Namespace) -> int:
    initiator_bin = resolve_initiator_bin(args.initiator_bin)
    base_manifest = load_yaml_file(args.manifest)
    spec = load_yaml_file(args.spec)
    catalog = load_catalog_names(args.catalog)
    entries = spec["entries"] if isinstance(spec, dict) else spec
    if not isinstance(entries, list) or not entries:
        print("write-sweep spec must contain a non-empty list of entries", file=sys.stderr)
        return 2

    out_dir = Path(args.output_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    manifest, plan, restore_items = build_write_sweep_manifest_and_plan(
        base_manifest,
        entries,
        connection=args.connection,
        verify_empty_queue=not args.skip_queue_check,
    )

    rc = 1
    trace_path: Path | None = None
    stderr_text = ""
    try:
        rc, trace_path, _, _, _, stderr_text = run_initiator_session(
            initiator_bin=initiator_bin,
            manifest_obj=manifest,
            manufacturer_path=args.manufacturer,
            connection=args.connection,
            terminal_name=args.terminal_name,
            plan_obj=plan,
            run_dir=out_dir,
            camera=args.camera,
            interface=args.interface,
            run_id=args.run_id,
            max_frame_bytes=args.max_frame_bytes,
            **_usb_kwargs(args),
        )
    finally:
        # Guaranteed restore fallback if the primary session aborted before completing restore.
        if rc != 0:
            restore_action, restore_step, restore_hints = build_restore_action_and_step(
                restore_items,
                verify_empty_queue=not args.skip_queue_check,
                step_id="fallback-restore",
                action_verb="autofocusRelease",
            )
            fb_manifest = build_probe_manifest(
                base_manifest,
                actions_override={"autofocusRelease": restore_action},
                connection=args.connection,
                property_hints=restore_hints,
            )
            fb_plan = build_session_plan([restore_step])
            run_initiator_session(
                initiator_bin=initiator_bin,
                manifest_obj=fb_manifest,
                manufacturer_path=args.manufacturer,
                connection=args.connection,
                terminal_name=args.terminal_name,
                plan_obj=fb_plan,
                run_dir=out_dir / "fallback-restore",
                camera=args.camera,
                interface=args.interface,
                run_id=f"{args.run_id}-restore",
                max_frame_bytes=args.max_frame_bytes,
                **_usb_kwargs(args),
            )

    if rc != 0 or trace_path is None or not trace_path.is_file():
        print(f"write-sweep session failed (rc={rc}):\n{stderr_text}", file=sys.stderr)
        return rc or 1

    txns = parse_compressed_trace(trace_path)
    rows = _parse_write_sweep_results(entries, txns, catalog_names=catalog)
    queue_count = _check_queue_count_from_trace(txns)

    report = {
        "schema": "pcss-probe-write-sweep/v1",
        "rows": rows,
        "final_queue_count": queue_count,
        "all_passed": all(r["passed"] for r in rows) and (args.skip_queue_check or queue_count == 0),
    }
    (out_dir / "write-sweep.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    print(f"{'PROP':<8} {'NAME':<20} {'SET':<8} {'TEST->READ':<22} {'REST->READ':<22} {'STATUS'}")
    for r in rows:
        status = "PASS" if r["passed"] else "FAIL"
        print(
            f"{r['prop_hex']:<8} {r['name']:<20} {r['set_test_resp']:<8} "
            f"{str(r['test_value']) + '->' + str(r['after_test']):<22} "
            f"{str(r['restore_value']) + '->' + str(r['after_restore']):<22} {status}"
        )
    print(f"Final 0x1007 queue count: {queue_count}")
    return 0 if report["all_passed"] else 1


def _normalize_prop_map(raw: dict[str, Any] | None) -> list[tuple[str, Any, str | None]]:
    items: list[tuple[str, Any, str | None]] = []
    if not raw:
        return items
    for k, v in raw.items():
        _, code_hex = normalize_hex_code(k)
        if isinstance(v, dict):
            items.append((code_hex, v["value"], v.get("kind")))
        else:
            items.append((code_hex, v, None))
    return items


def build_capture_trial_manifest_and_plan(
    base_manifest: dict[str, Any],
    trial: dict[str, Any],
    global_restore: dict[str, Any] | None = None,
    connection: str = DEFAULT_CONNECTION,
    post_shutter_hold_ms: int = 2000,
) -> tuple[dict[str, Any], dict[str, Any], list[tuple[int | str, Any, str | None]]]:
    """Build manifest and session plan for one capture-matrix trial."""
    set_items = _normalize_prop_map(trial.get("set_props"))
    if trial.get("image_size"):
        set_items.append(("0x5003", str(trial["image_size"]), "str"))

    check_cap = bool(trial.get("check_card_capacity", False))
    fetch_thumb = bool(trial.get("fetch_thumb", True))
    fetch_object = bool(trial.get("fetch_object", True))
    hold_ms = int(trial.get("hold_ms", post_shutter_hold_ms))

    # Configure action (keepalive)
    cfg_steps: list[dict[str, Any]] = []
    cfg_params: list[dict[str, Any]] = []
    cfg_args: dict[str, Any] = {}
    prop_hints: list[tuple[int | str, str | None, Any]] = []

    if check_cap:
        # 0xD20D (getMediaCapacity) is a PTP UTF-16LE STR property.
        prop_hints.append(("0xd20d", "str", ""))
        cfg_steps.append({"getProp": "0xd20d", "tolerant": True})

    for idx, (code_hex, val, kind) in enumerate(set_items):
        prop_hints.append((code_hex, kind, val))
        s, pdecl, rarg = make_set_prop_step(code_hex, val, f"c_{idx}", tolerant=True)
        cfg_steps.append(s)
        if pdecl:
            cfg_params.append(pdecl)
        if rarg:
            cfg_args[rarg[0]] = rarg[1]

    if not cfg_steps:
        cfg_steps.append({"sendOp": "0x1001", "params": []})

    cfg_action: dict[str, Any] = {"mode": "", "initiator": {"steps": cfg_steps}}
    if cfg_params:
        cfg_action["initiator"]["params"] = cfg_params

    # Drain/inspect action (completeObjectTransfer)
    loop_body: list[dict[str, Any]] = [
        {"sendOp": "0x1008", "params": [{"runtime": "handle"}], "tolerant": True},
    ]
    if fetch_thumb:
        loop_body.append({"sendOp": "0x100a", "params": [{"runtime": "handle"}], "tolerant": True})
    if fetch_object:
        loop_body.append(
            {
                "sendOp": "0x1009",
                "params": [{"runtime": "handle"}],
                "timeoutMs": 60000,
                "tolerant": True,
            }
        )
    loop_body.append({"sendOp": "0x100b", "params": [{"runtime": "handle"}], "tolerant": True})

    drain_steps: list[dict[str, Any]] = []
    if check_cap:
        drain_steps.append({"getProp": "0xd20d", "tolerant": True})
    drain_steps.extend(
        [
            {
                "sendOp": "0x1007",
                "params": [0xFFFFFFFF, 0],
                "captures": [{"bind": "objectHandles", "as": "ptpU32Array"}],
            },
            {
                "loop": {
                    "forEach": {
                        "in": "objectHandles",
                        "bind": "handle",
                        "body": loop_body,
                    }
                }
            },
        ]
    )
    if check_cap:
        drain_steps.append({"getProp": "0xd20d", "tolerant": True})
    drain_steps.append({"sendOp": "0x1007", "params": [0xFFFFFFFF, 0], "tolerant": True})

    drain_action: dict[str, Any] = {"mode": "", "initiator": {"steps": drain_steps}}

    # Merged restore map: global_restore + trial.restore
    merged_restore: dict[str, Any] = {}
    if global_restore:
        merged_restore.update(global_restore)
    if trial.get("restore"):
        merged_restore.update(trial["restore"])
    restore_items: list[tuple[int | str, Any, str | None]] = [
        (code_hex, val, kind) for code_hex, val, kind in _normalize_prop_map(merged_restore)
    ]
    restore_action, restore_step, restore_hints = build_restore_action_and_step(
        restore_items,
        verify_empty_queue=True,
        step_id="restore-trial",
        action_verb="autofocusRelease",
    )

    manifest = build_probe_manifest(
        base_manifest,
        actions_override={
            "keepalive": cfg_action,
            "completeObjectTransfer": drain_action,
            "autofocusRelease": restore_action,
        },
        connection=connection,
        property_hints=prop_hints + restore_hints,
        mode_neutral_verbs=["shutter"],
    )

    cfg_step: dict[str, Any] = {"id": "configure", "kind": "action", "action": "keepalive"}
    if cfg_args:
        cfg_step["parameters"] = cfg_args

    plan = build_session_plan(
        [
            cfg_step,
            {"id": "shoot", "kind": "action", "action": "shutter"},
            {"id": "settle", "kind": "hold", "durationMs": hold_ms},
            {"id": "drain-inspect", "kind": "action", "action": "completeObjectTransfer"},
            restore_step,
        ]
    )
    return manifest, plan, restore_items


def decode_media_capacity(buf: bytes) -> dict[str, Any]:
    """Decode 0xD20D (getMediaCapacity) PTP UTF-16LE string payload."""
    raw_str, _ = decode_ptp_string(buf, 0)
    sample: dict[str, Any] = {"raw": raw_str}
    if raw_str:
        parts = [p.strip() for p in raw_str.split(",")]
        try:
            sample["values"] = [int(p) for p in parts]
        except ValueError:
            pass
    return sample


def summarize_trace_objects(
    txns: list[dict[str, Any]],
    extract_dir: Path | None = None,
) -> dict[str, Any]:
    """Decode 0x1007/0x1008/0x100A/0x1009/0x100B transactions and media metadata."""
    handle_lists: list[list[int]] = []
    objects: dict[int, dict[str, Any]] = {}
    d20d_samples: list[dict[str, Any]] = []

    if extract_dir is not None:
        extract_dir.mkdir(parents=True, exist_ok=True)

    for txn in txns:
        op = txn["op"]
        rc = txn["resp_code"]
        if op == 0x1015 and txn["params"] and txn["params"][0] == 0xD20D and rc == 0x2001 and txn["rx_data"]:
            try:
                d20d_samples.append(decode_media_capacity(txn["rx_data"]))
            except ValueError as exc:
                d20d_samples.append({"raw": None, "decode_error": str(exc)})
        elif op == 0x1007 and rc == 0x2001 and len(txn["rx_data"]) >= 4:
            handles, _ = decode_ptp_u32_array(txn["rx_data"], 0)
            handle_lists.append(handles)
        elif op in (0x1008, 0x100A, 0x1009, 0x100B) and txn["params"]:
            handle = txn["params"][0]
            rec = objects.setdefault(handle, {"handle": handle, "handle_hex": f"0x{handle:08x}"})
            if op == 0x1008 and rc == 0x2001 and txn["rx_data"]:
                rec["object_info"] = decode_object_info(txn["rx_data"])
            elif op == 0x100A:
                size_b = len(txn["rx_data"])
                dt = txn["dt_ms"]
                mbps = round((size_b * 8) / (dt * 1000.0), 2) if dt and dt > 0 else None
                thumb_meta = inspect_media_bytes(txn["rx_data"]) if rc == 0x2001 and txn["rx_data"] else None
                rec["thumb"] = {
                    "resp_hex": format_hex(rc),
                    "bytes": size_b,
                    "dt_ms": dt,
                    "mbps": mbps,
                    "media": thumb_meta,
                }
                if extract_dir is not None and rc == 0x2001 and txn["rx_data"]:
                    out_p = extract_dir / f"thumb-{handle:08x}.jpg"
                    out_p.write_bytes(txn["rx_data"])
                    rec["thumb"]["extracted_path"] = str(out_p)
            elif op == 0x1009:
                size_b = len(txn["rx_data"])
                dt = txn["dt_ms"]
                mbps = round((size_b * 8) / (dt * 1000.0), 2) if dt and dt > 0 else None
                obj_meta = inspect_media_bytes(txn["rx_data"]) if rc == 0x2001 and txn["rx_data"] else None
                rec["object"] = {
                    "resp_hex": format_hex(rc),
                    "bytes": size_b,
                    "declared_bytes": txn["rx_declared_len"],
                    "dt_ms": dt,
                    "mbps": mbps,
                    "media": obj_meta,
                }
                if extract_dir is not None and rc == 0x2001 and txn["rx_data"]:
                    ext = "heic" if (obj_meta and obj_meta.get("media_kind") == "heic") else "jpg"
                    fname = rec.get("object_info", {}).get("filename") or f"obj-{handle:08x}.{ext}"
                    out_p = extract_dir / Path(fname).name
                    out_p.write_bytes(txn["rx_data"])
                    rec["object"]["extracted_path"] = str(out_p)
            elif op == 0x100B:
                rec["delete"] = {"resp_hex": format_hex(rc), "dt_ms": txn["dt_ms"]}

    return {
        "handle_lists": handle_lists,
        "final_queue_count": len(handle_lists[-1]) if handle_lists else None,
        "d20d_capacity_samples": d20d_samples,
        "objects": [objects[h] for h in sorted(objects)],
    }


def cmd_capture_matrix(args: argparse.Namespace) -> int:
    initiator_bin = resolve_initiator_bin(args.initiator_bin)
    base_manifest = load_yaml_file(args.manifest)
    spec = load_yaml_file(args.spec)
    trials = spec["trials"] if isinstance(spec, dict) else spec
    global_restore = spec.get("restore") if isinstance(spec, dict) else None
    if not isinstance(trials, list) or not trials:
        print("capture-matrix spec must contain a non-empty 'trials' list", file=sys.stderr)
        return 2

    out_dir = Path(args.output_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    trial_reports: list[dict[str, Any]] = []
    any_failed = False

    for idx, trial in enumerate(trials):
        tname = sanitize_step_id(str(trial.get("name", f"trial-{idx}")))
        trial_dir = out_dir / f"{idx:02d}-{tname}"
        manifest, plan, restore_items = build_capture_trial_manifest_and_plan(
            base_manifest,
            trial,
            global_restore=global_restore,
            connection=args.connection,
            post_shutter_hold_ms=args.post_shutter_hold_ms,
        )
        rc = 1
        trace_path: Path | None = None
        stderr_text = ""
        try:
            rc, trace_path, _, _, _, stderr_text = run_initiator_session(
                initiator_bin=initiator_bin,
                manifest_obj=manifest,
                manufacturer_path=args.manufacturer,
                connection=args.connection,
                terminal_name=args.terminal_name,
                plan_obj=plan,
                run_dir=trial_dir,
                camera=args.camera,
                interface=args.interface,
                run_id=f"{args.run_id}-{tname}",
                max_frame_bytes=args.max_frame_bytes,
                **_usb_kwargs(args),
            )
        finally:
            if rc != 0:
                restore_action, restore_step, restore_hints = build_restore_action_and_step(
                    restore_items,
                    verify_empty_queue=True,
                    drain_queue=True,
                    step_id="fallback-restore",
                    action_verb="autofocusRelease",
                )
                fb_manifest = build_probe_manifest(
                    base_manifest,
                    actions_override={"autofocusRelease": restore_action},
                    connection=args.connection,
                    property_hints=restore_hints,
                )
                run_initiator_session(
                    initiator_bin=initiator_bin,
                    manifest_obj=fb_manifest,
                    manufacturer_path=args.manufacturer,
                    connection=args.connection,
                    terminal_name=args.terminal_name,
                    plan_obj=build_session_plan([restore_step]),
                    run_dir=trial_dir / "fallback-restore",
                    camera=args.camera,
                    interface=args.interface,
                    run_id=f"{args.run_id}-{tname}-restore",
                    max_frame_bytes=args.max_frame_bytes,
                    **_usb_kwargs(args),
                )

        if rc != 0 or trace_path is None or not trace_path.is_file():
            any_failed = True
            trial_reports.append({"name": tname, "status": "failed", "rc": rc, "stderr": stderr_text})
            print(f"[{tname}] FAILED (rc={rc})", file=sys.stderr)
            continue

        txns = parse_compressed_trace(trace_path)
        obj_summary = summarize_trace_objects(txns, extract_dir=trial_dir / "media")
        trial_reports.append({"name": tname, "status": "ok", **obj_summary})

        print(f"\n=== Trial: {tname} (final queue={obj_summary['final_queue_count']}) ===")
        if obj_summary["d20d_capacity_samples"]:
            rendered = [s.get("raw") for s in obj_summary["d20d_capacity_samples"]]
            print(f"  0xD20D capacity samples (pre/post/post-del): {rendered}")
        for obj in obj_summary["objects"]:
            oinfo = obj.get("object_info", {})
            fname = oinfo.get("filename", obj["handle_hex"])
            fmt = oinfo.get("format_name", "?")
            ob = obj.get("object")
            th = obj.get("thumb")
            ob_str = (
                f"obj={ob['bytes']}B/{ob['dt_ms']}ms/{ob['mbps']}Mbps"
                if ob
                else "obj=skipped"
            )
            th_str = f"thumb={th['bytes']}B/{th['dt_ms']}ms" if th else "thumb=skipped"
            media_str = ""
            if ob and ob.get("media"):
                m = ob["media"]
                if m.get("media_kind") == "jpeg":
                    media_str = (
                        f" [{m.get('width')}x{m.get('height')} {m.get('precision')}b "
                        f"{m.get('subsampling')} {m.get('color_gamut')}]"
                    )
                elif m.get("media_kind") == "heic":
                    colr = m["colr"][0] if m.get("colr") else {}
                    media_str = (
                        f" [{m.get('width')}x{m.get('height')} {m.get('profile')} "
                        f"{m.get('chroma')} {m.get('bit_depth_luma')}b "
                        f"{colr.get('colour_primaries_name', '')}/{colr.get('transfer_name', '')}]"
                    )
            print(f"  {fname} ({fmt}): {th_str}, {ob_str}{media_str}")

    report_path = out_dir / "capture-matrix.json"
    report_path.write_text(
        json.dumps({"schema": "pcss-probe-capture-matrix/v1", "trials": trial_reports}, indent=2) + "\n",
        encoding="utf-8",
    )
    return 1 if any_failed else 0


def build_visual_sheet_manifest_and_plan(
    base_manifest: dict[str, Any],
    spec: dict[str, Any],
    connection: str = DEFAULT_CONNECTION,
    default_scope_settle_ms: int = 800,
) -> tuple[dict[str, Any], dict[str, Any], list[tuple[int | str, Any, str | None]], list[dict[str, Any]]]:
    """Build manifest and plan for live-view and scope visual-sheet capture."""
    pre_start_items = _normalize_prop_map(spec.get("pre_start_props"))
    steps_spec = spec.get("steps") or []
    restore_items: list[tuple[int | str, Any, str | None]] = [
        (code_hex, val, kind) for code_hex, val, kind in _normalize_prop_map(spec.get("restore"))
    ]

    prop_hints: list[tuple[int | str, str | None, Any]] = []
    manifest_actions: dict[str, dict[str, Any]] = {}
    session_steps: list[dict[str, Any]] = []
    step_meta: list[dict[str, Any]] = []

    # Optional pre-start properties (e.g. 0xD174 liveViewImageSize before startLiveView)
    if pre_start_items:
        pre_steps: list[dict[str, Any]] = []
        pre_params: list[dict[str, Any]] = []
        pre_args: dict[str, Any] = {}
        for idx, (code_hex, val, kind) in enumerate(pre_start_items):
            prop_hints.append((code_hex, kind, val))
            s, pdecl, rarg = make_set_prop_step(code_hex, val, f"pre_{idx}", tolerant=True)
            pre_steps.append(s)
            if pdecl:
                pre_params.append(pdecl)
            if rarg:
                pre_args[rarg[0]] = rarg[1]
        pre_action: dict[str, Any] = {"mode": "", "initiator": {"steps": pre_steps}}
        if pre_params:
            pre_action["initiator"]["params"] = pre_params
        manifest_actions["keepalive"] = pre_action
        st: dict[str, Any] = {"id": "pre-start-props", "kind": "action", "action": "keepalive"}
        if pre_args:
            st["parameters"] = pre_args
        session_steps.append(st)

    session_steps.append({"id": "start-lv", "kind": "action", "action": "startLiveView"})

    # Dispatch per-step property writes through one completeObjectTransfer action
    # keyed by `stepIndex`. Integer properties are baked directly as signed or
    # unsigned YAML literals (preserving negative i8/i16/i32/i64 values cleanly);
    # only STR properties use runtime string parameters.
    str_prop_params: dict[str, str] = {}
    setter_params: list[dict[str, Any]] = [{"name": "stepIndex", "kind": "u64", "required": True}]
    dispatch_branches: list[dict[str, Any]] = []
    has_any_scopes = False

    for idx, step_cfg in enumerate(steps_spec):
        set_items = _normalize_prop_map(step_cfg.get("set_props"))
        if step_cfg.get("scopes"):
            has_any_scopes = True
        if not set_items:
            continue
        branch_steps: list[dict[str, Any]] = []
        for code_hex, val, kind in set_items:
            prop_hints.append((code_hex, kind, val))
            if isinstance(val, str):
                if code_hex not in str_prop_params:
                    pname = f"s_{code_hex[2:]}"
                    str_prop_params[code_hex] = pname
                    setter_params.append({"name": pname, "kind": "string", "required": False})
                branch_steps.append(
                    {
                        "setProp": code_hex,
                        "value": {"runtime": str_prop_params[code_hex], "ifMissing": "skip"},
                        "tolerant": True,
                    }
                )
            elif isinstance(val, int) and not isinstance(val, bool):
                branch_steps.append({"setProp": code_hex, "value": int(val), "tolerant": True})
            else:
                raise ValueError(f"Unsupported property value for {code_hex}: {val!r}")
        dispatch_branches.append(
            {
                "if": {
                    "slot": "stepIndex",
                    "equals": idx,
                    "then": branch_steps,
                }
            }
        )

    if dispatch_branches:
        manifest_actions["completeObjectTransfer"] = {
            "mode": "",
            "initiator": {
                "params": setter_params,
                "steps": dispatch_branches,
            },
        }

    if has_any_scopes:
        manifest_actions["getObjectInfo"] = {
            "mode": "",
            "initiator": {
                "params": [{"name": "scopeProp", "kind": "u64", "required": True}],
                "steps": [
                    {
                        "retry": {
                            "whenResponseCodes": ["0x2002", "0x2019"],
                            "maxAttempts": 6,
                            "retryDelayMs": 200,
                            "steps": [{"sendOp": "0x1015", "params": [{"runtime": "scopeProp"}]}],
                        },
                        "tolerant": True,
                    }
                ],
            },
        }

    for idx, step_cfg in enumerate(steps_spec):
        sname = sanitize_step_id(str(step_cfg.get("name", f"step-{idx}")))
        set_items = _normalize_prop_map(step_cfg.get("set_props"))
        scopes = [normalize_hex_code(sc)[1] for sc in step_cfg.get("scopes", [])]
        poll_lv = bool(step_cfg.get("poll_live_view", True))
        settle_ms = int(step_cfg.get("settle_ms", default_scope_settle_ms if scopes else 0))
        lv_step_id = sanitize_step_id(f"s{idx}-{sname}-lv") if poll_lv else None
        scope_step_ids: list[tuple[str, str]] = []

        if set_items:
            call_args: dict[str, Any] = {"stepIndex": idx}
            for code_hex, val, _ in set_items:
                if isinstance(val, str):
                    call_args[str_prop_params[code_hex]] = val
            session_steps.append(
                {
                    "id": sanitize_step_id(f"s{idx}-{sname}-set"),
                    "kind": "action",
                    "action": "completeObjectTransfer",
                    "parameters": call_args,
                }
            )
        if settle_ms > 0:
            session_steps.append(
                {
                    "id": sanitize_step_id(f"s{idx}-{sname}-hold"),
                    "kind": "hold",
                    "durationMs": settle_ms,
                }
            )
        if poll_lv and lv_step_id is not None:
            session_steps.append(
                {
                    "id": lv_step_id,
                    "kind": "action",
                    "action": "pollLiveView",
                }
            )
        for s_idx, sc_hex in enumerate(scopes):
            sc_sid = sanitize_step_id(f"s{idx}-{sname}-sc{s_idx}")
            scope_step_ids.append((sc_hex, sc_sid))
            session_steps.append(
                {
                    "id": sc_sid,
                    "kind": "action",
                    "action": "getObjectInfo",
                    "parameters": {"scopeProp": int(sc_hex, 16)},
                }
            )

        step_meta.append(
            {
                "index": idx,
                "name": sname,
                "poll_live_view": poll_lv,
                "lv_step_id": lv_step_id,
                "scopes": scopes,
                "scope_step_ids": scope_step_ids,
                "webcam": bool(step_cfg.get("webcam", False)),
            }
        )

    session_steps.append({"id": "stop-lv", "kind": "action", "action": "stopLiveView"})

    restore_action, restore_step, restore_hints = build_restore_action_and_step(
        restore_items,
        verify_empty_queue=True,
        step_id="restore-visual",
        action_verb="autofocusRelease",
    )
    manifest_actions["autofocusRelease"] = restore_action
    session_steps.append(restore_step)

    manifest = build_probe_manifest(
        base_manifest,
        actions_override=manifest_actions,
        connection=connection,
        property_hints=prop_hints + restore_hints,
        mode_neutral_verbs=["startLiveView", "pollLiveView", "stopLiveView"],
    )
    plan = build_session_plan(session_steps)
    return manifest, plan, restore_items, step_meta


def build_visual_sheet_fallback_manifest_and_plan(
    base_manifest: dict[str, Any],
    restore_items: list[tuple[int | str, Any, str | None]],
    connection: str = DEFAULT_CONNECTION,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Build fallback restore manifest with tolerant stopLiveView so restore always runs."""
    restore_action, restore_step, restore_hints = build_restore_action_and_step(
        restore_items,
        verify_empty_queue=True,
        step_id="fallback-restore",
        action_verb="autofocusRelease",
    )
    tolerant_stop_lv: dict[str, Any] = {
        "mode": "",
        "initiator": {
            "steps": [{"sendOp": "0x1018", "params": [1], "tolerant": True}],
        },
    }
    fb_manifest = build_probe_manifest(
        base_manifest,
        actions_override={
            "stopLiveView": tolerant_stop_lv,
            "autofocusRelease": restore_action,
        },
        connection=connection,
        property_hints=restore_hints,
    )
    fb_plan = build_session_plan(
        [
            {"id": "stop-lv-fb", "kind": "action", "action": "stopLiveView"},
            restore_step,
        ]
    )
    return fb_manifest, fb_plan


def parse_webcam_cmd(webcam_cmd: str) -> list[str]:
    """Validate and split --webcam-cmd with shlex.split (no implicit shell)."""
    argv = shlex.split(webcam_cmd)
    if not argv:
        raise ValueError("--webcam-cmd must not be empty")
    return argv


def _capture_webcam_jpeg(
    webcam_cmd: list[str] | str,
    dest: Path,
    timeout_s: float = 20.0,
) -> tuple[bool, str | None]:
    """Invoke user-supplied webcam command that emits JPEG bytes on stdout."""
    try:
        argv = parse_webcam_cmd(webcam_cmd) if isinstance(webcam_cmd, str) else list(webcam_cmd)
    except ValueError as exc:
        msg = f"invalid --webcam-cmd: {exc}"
        print(f"webcam capture failed: {msg}", file=sys.stderr)
        return False, msg

    try:
        proc = subprocess.run(argv, capture_output=True, timeout=timeout_s, check=False)
    except subprocess.TimeoutExpired:
        msg = f"command timed out after {timeout_s}s"
        print(f"webcam capture failed: {msg}", file=sys.stderr)
        return False, msg
    except OSError as exc:
        msg = f"command execution error: {exc}"
        print(f"webcam capture failed: {msg}", file=sys.stderr)
        return False, msg

    if proc.returncode != 0:
        err_tail = proc.stderr.decode("utf-8", errors="replace").strip()
        msg = f"exit code {proc.returncode}" + (f": {err_tail}" if err_tail else "")
        print(f"webcam capture failed: {msg}", file=sys.stderr)
        return False, msg

    jpg = extract_embedded_jpeg(proc.stdout)
    if jpg is None or not jpg.startswith(b"\xff\xd8"):
        msg = "stdout did not contain JPEG SOI (0xFFD8)"
        print(f"webcam capture failed: {msg}", file=sys.stderr)
        return False, msg

    dest.write_bytes(jpg)
    return True, None


def _group_retry_attempts(
    txns: list[dict[str, Any]],
    op: int,
    param0: int | None = None,
) -> list[dict[str, Any]]:
    """Collapse retry bursts of a single op into one terminal txn per logical attempt."""
    attempts: list[dict[str, Any]] = []
    i = 0
    n = len(txns)
    while i < n:
        t = txns[i]
        matches = t["op"] == op and (param0 is None or (t["params"] and t["params"][0] == param0))
        if not matches:
            i += 1
            continue
        # A retry burst consists of consecutive retryable errors (0x2002/0x2019)
        # immediately followed by the final attempt for the same op/param.
        last = t
        if t["resp_code"] in (0x2002, 0x2019):
            j = i + 1
            while j < n:
                nxt = txns[j]
                nxt_matches = nxt["op"] == op and (
                    param0 is None or (nxt["params"] and nxt["params"][0] == param0)
                )
                if not nxt_matches:
                    break
                last = nxt
                j += 1
                if nxt["resp_code"] == 0x2001:
                    break
            i = j
        else:
            i += 1
        attempts.append(last)
    return attempts


def align_visual_step_frames(
    step_meta: list[dict[str, Any]],
    txns: list[dict[str, Any]],
    frames_dir: Path,
    session_report: dict[str, Any] | None = None,
) -> list[dict[str, Any]]:
    """Align visual-sheet steps 1:1 with live-view and scope transactions without label shift."""
    frames_dir.mkdir(parents=True, exist_ok=True)
    txn_by_id = {t["txid"]: t for t in txns}
    step_txids: dict[str, list[int]] = {}
    if isinstance(session_report, dict):
        for st in session_report.get("steps", []):
            if isinstance(st, dict) and st.get("id"):
                step_txids[str(st["id"])] = list(st.get("transactionIds") or [])

    use_report = bool(step_txids)
    lv_attempts = [] if use_report else _group_retry_attempts(txns, 0x9018)
    lv_cursor = 0
    scope_attempts_cache: dict[int, list[dict[str, Any]]] = {}
    scope_cursors: dict[int, int] = {}

    tiles: list[dict[str, Any]] = []
    for meta in step_meta:
        sname = meta["name"]
        if meta["poll_live_view"]:
            txn: dict[str, Any] | None = None
            lv_sid = meta.get("lv_step_id")
            if use_report and lv_sid and lv_sid in step_txids:
                candidates = [txn_by_id[tid] for tid in step_txids[lv_sid] if tid in txn_by_id and txn_by_id[tid]["op"] == 0x9018]
                txn = candidates[-1] if candidates else None
            elif not use_report and lv_cursor < len(lv_attempts):
                txn = lv_attempts[lv_cursor]
                lv_cursor += 1

            jpg = extract_embedded_jpeg(txn["rx_data"]) if (txn and txn["resp_code"] == 0x2001 and txn["rx_data"]) else None
            if jpg is not None:
                fp = frames_dir / f"{meta['index']:02d}-{sname}.jpg"
                fp.write_bytes(jpg)
                info = inspect_jpeg(jpg)
                label = f"{sname} ({info['width']}x{info['height']}, {len(jpg) // 1024}KB)"
                tiles.append(
                    {
                        "step": sname,
                        "kind": "liveView",
                        "status": "ok",
                        "path": str(fp),
                        "label": label,
                        "jpeg": info,
                    }
                )
            else:
                tiles.append(
                    {
                        "step": sname,
                        "kind": "liveView",
                        "status": "missing",
                        "resp_hex": format_hex(txn["resp_code"]) if txn else "none",
                        "label": f"{sname} (missing)",
                    }
                )

        scope_pairs = meta.get("scope_step_ids") or [(sc, None) for sc in meta.get("scopes", [])]
        for sc_hex, sc_sid in scope_pairs:
            sc_int = int(sc_hex, 16)
            txn = None
            if use_report and sc_sid and sc_sid in step_txids:
                candidates = [
                    txn_by_id[tid]
                    for tid in step_txids[sc_sid]
                    if tid in txn_by_id and txn_by_id[tid]["op"] == 0x1015
                ]
                txn = candidates[-1] if candidates else None
            elif not use_report:
                if sc_int not in scope_attempts_cache:
                    scope_attempts_cache[sc_int] = _group_retry_attempts(txns, 0x1015, param0=sc_int)
                cur = scope_cursors.get(sc_int, 0)
                if cur < len(scope_attempts_cache[sc_int]):
                    txn = scope_attempts_cache[sc_int][cur]
                    scope_cursors[sc_int] = cur + 1

            jpg = extract_embedded_jpeg(txn["rx_data"]) if (txn and txn["resp_code"] == 0x2001 and txn["rx_data"]) else None
            if jpg is not None:
                fp = frames_dir / f"{meta['index']:02d}-{sname}-scope-{sc_hex}.jpg"
                fp.write_bytes(jpg)
                info = inspect_jpeg(jpg)
                label = f"{sname} scope {sc_hex} ({info['width']}x{info['height']})"
                tiles.append(
                    {
                        "step": sname,
                        "kind": f"scope:{sc_hex}",
                        "status": "ok",
                        "path": str(fp),
                        "label": label,
                        "jpeg": info,
                    }
                )
            else:
                tiles.append(
                    {
                        "step": sname,
                        "kind": f"scope:{sc_hex}",
                        "status": "missing",
                        "resp_hex": format_hex(txn["resp_code"]) if txn else "none",
                        "label": f"{sname} scope {sc_hex} (missing)",
                    }
                )
    return tiles


def cmd_visual_sheet(args: argparse.Namespace) -> int:
    webcam_argv: list[str] | None = None
    if args.webcam_cmd is not None:
        try:
            webcam_argv = parse_webcam_cmd(args.webcam_cmd)
        except ValueError as exc:
            print(f"invalid --webcam-cmd: {exc}", file=sys.stderr)
            return 2

    initiator_bin = resolve_initiator_bin(args.initiator_bin)
    base_manifest = load_yaml_file(args.manifest)
    spec = load_yaml_file(args.spec)
    out_dir = Path(args.output_dir)
    frames_dir = out_dir / "frames"
    frames_dir.mkdir(parents=True, exist_ok=True)

    manifest, plan, restore_items, step_meta = build_visual_sheet_manifest_and_plan(
        base_manifest,
        spec,
        connection=args.connection,
        default_scope_settle_ms=args.scope_settle_ms,
    )

    rc = 1
    trace_path: Path | None = None
    session_out_dir: Path | None = None
    stderr_text = ""
    try:
        rc, trace_path, _, session_out_dir, _, stderr_text = run_initiator_session(
            initiator_bin=initiator_bin,
            manifest_obj=manifest,
            manufacturer_path=args.manufacturer,
            connection=args.connection,
            terminal_name=args.terminal_name,
            plan_obj=plan,
            run_dir=out_dir,
            camera=args.camera,
            interface=args.interface,
            run_id=args.run_id,
            max_frame_bytes=args.max_frame_bytes,
            **_usb_kwargs(args),
        )
    finally:
        if rc != 0:
            fb_manifest, fb_plan = build_visual_sheet_fallback_manifest_and_plan(
                base_manifest, restore_items, connection=args.connection
            )
            run_initiator_session(
                initiator_bin=initiator_bin,
                manifest_obj=fb_manifest,
                manufacturer_path=args.manufacturer,
                connection=args.connection,
                terminal_name=args.terminal_name,
                plan_obj=fb_plan,
                run_dir=out_dir / "fallback-restore",
                camera=args.camera,
                interface=args.interface,
                run_id=f"{args.run_id}-restore",
                max_frame_bytes=args.max_frame_bytes,
                **_usb_kwargs(args),
            )

    if rc != 0 or trace_path is None or not trace_path.is_file():
        print(f"visual-sheet session failed (rc={rc}):\n{stderr_text}", file=sys.stderr)
        return rc or 1

    txns = parse_compressed_trace(trace_path)
    session_report: dict[str, Any] | None = None
    if session_out_dir is not None:
        report_file = session_out_dir / "session-report.json"
        if report_file.is_file():
            try:
                session_report = json.loads(report_file.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                session_report = None

    tiles = align_visual_step_frames(step_meta, txns, frames_dir, session_report=session_report)

    if webcam_argv is not None:
        webcam_steps = [m for m in step_meta if m["webcam"]]
        if webcam_steps:
            for meta in webcam_steps:
                sname = meta["name"]
                fp = frames_dir / f"{meta['index']:02d}-{sname}-webcam.jpg"
                ok, err = _capture_webcam_jpeg(webcam_argv, fp, timeout_s=args.webcam_timeout)
                if ok:
                    info = inspect_jpeg(fp.read_bytes())
                    tiles.append(
                        {"step": sname, "kind": "webcam", "status": "ok", "path": str(fp), "label": f"{sname} webcam", "jpeg": info}
                    )
                else:
                    tiles.append({"step": sname, "kind": "webcam", "status": "missing", "error": err, "label": f"{sname} webcam (missing)"})
        else:
            fp = frames_dir / "webcam-snapshot.jpg"
            ok, err = _capture_webcam_jpeg(webcam_argv, fp, timeout_s=args.webcam_timeout)
            if ok:
                info = inspect_jpeg(fp.read_bytes())
                tiles.append(
                    {"step": "webcam", "kind": "webcam", "status": "ok", "path": str(fp), "label": "webcam", "jpeg": info}
                )
            else:
                tiles.append({"step": "webcam", "kind": "webcam", "status": "missing", "error": err, "label": "webcam (missing)"})

    sheet_path = out_dir / "contact-sheet.jpg"
    sheet_built = build_contact_sheet(tiles, sheet_path, tile_width=args.tile_width, cols=args.cols)

    manifest_out = {
        "schema": "pcss-probe-visual-sheet/v1",
        "pillow_available": HAS_PILLOW,
        "contact_sheet": str(sheet_path) if sheet_built else None,
        "tiles": tiles,
    }
    (out_dir / "visual-sheet.json").write_text(json.dumps(manifest_out, indent=2) + "\n", encoding="utf-8")

    ok_count = sum(1 for t in tiles if t.get("status") == "ok")
    print(f"Saved {ok_count}/{len(tiles)} frame(s) under {frames_dir}")
    if sheet_built:
        print(f"Contact sheet written to {sheet_path}")
    elif not HAS_PILLOW:
        print("Pillow not installed: skipped contact sheet assembly; individual JPEGs retained.", file=sys.stderr)
    return 0


def cmd_parse_trace(args: argparse.Namespace) -> int:
    txns = parse_compressed_trace(args.trace_path)
    mode = args.mode

    if mode == "summary":
        op_counts: dict[str, int] = {}
        non_ok: list[dict[str, Any]] = []
        for t in txns:
            op_counts[t["op_hex"]] = op_counts.get(t["op_hex"], 0) + 1
            if t["resp_code"] is not None and t["resp_code"] != 0x2001:
                non_ok.append(
                    {
                        "txid": t["txid"],
                        "op": t["op_hex"],
                        "params": [f"0x{p:x}" for p in t["params"]],
                        "resp": t["resp_hex"],
                        "dt_ms": t["dt_ms"],
                    }
                )
        dts = [t["dt_ms"] for t in txns if t["dt_ms"] is not None]
        summary = {
            "transactions": len(txns),
            "op_counts": dict(sorted(op_counts.items())),
            "non_ok_count": len(non_ok),
            "non_ok": non_ok[:50],
            "max_dt_ms": max(dts) if dts else None,
        }
        if args.json:
            print(json.dumps(summary, indent=2))
        else:
            print(
                f"Transactions: {summary['transactions']}  Non-OK: {summary['non_ok_count']}  "
                f"Max dt_ms: {summary['max_dt_ms']}"
            )
            for op_hex, cnt in summary["op_counts"].items():
                print(f"  {op_hex}: {cnt}")
        return 0

    if mode == "census":
        dev_info, props = extract_census_from_transactions(txns)
        counts = _summarize_census_counts(props)
        doc = {
            "device_info": dev_info,
            "counts": counts,
            "properties": {f"0x{k:04x}": v for k, v in sorted(props.items())},
        }
        if args.json:
            print(json.dumps(doc, indent=2))
        else:
            ver = dev_info["device_version"] if dev_info else "unknown"
            print(
                f"DeviceVersion={ver} props={counts['total']} "
                f"(rw_multi={counts['rw_multi']}, rw_single={counts['rw_single']}, "
                f"ro={counts['ro']}, err={counts['error']})"
            )
        return 0

    if mode == "diff":
        if not args.diff_against:
            print("--mode diff requires --diff-against <path>", file=sys.stderr)
            return 2
        _, target_props = extract_census_from_transactions(txns)
        base_props = load_census_source(args.diff_against)
        catalog = load_catalog_names(args.catalog)
        diff = diff_censuses(
            base_props,
            target_props,
            catalog_names=catalog,
            include_clock=args.include_clock,
        )
        if args.json:
            print(json.dumps(diff, indent=2))
        else:
            _print_diff_summary(diff)
        return 0

    if mode == "objects":
        extract_dir = Path(args.extract_dir) if args.extract_dir else None
        report = summarize_trace_objects(txns, extract_dir=extract_dir)
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            print(
                f"Handles lists: {len(report['handle_lists'])}  "
                f"Final queue: {report['final_queue_count']}  "
                f"Objects: {len(report['objects'])}"
            )
            for obj in report["objects"]:
                oinfo = obj.get("object_info", {})
                print(
                    f"  {obj['handle_hex']} {oinfo.get('filename', '')} "
                    f"fmt={oinfo.get('format_name', '?')} "
                    f"size={oinfo.get('compressed_size', '?')}"
                )
        return 0

    if mode == "inspect-media":
        extract_dir = Path(args.extract_dir) if args.extract_dir else None
        if extract_dir is not None:
            extract_dir.mkdir(parents=True, exist_ok=True)
        items: list[dict[str, Any]] = []
        for idx, t in enumerate(txns):
            if t["resp_code"] != 0x2001 or not t["rx_data"]:
                continue
            if t["op"] not in (0x1009, 0x100A, 0x9018, 0x1015):
                continue
            meta = inspect_media_bytes(t["rx_data"])
            if not meta.get("valid"):
                continue
            entry = {
                "txid": t["txid"],
                "op_hex": t["op_hex"],
                "params": [f"0x{p:x}" for p in t["params"]],
                "dt_ms": t["dt_ms"],
                "media": meta,
            }
            if extract_dir is not None:
                ext = "heic" if meta.get("media_kind") == "heic" else "jpg"
                out_p = extract_dir / f"{idx:04d}-op{t['op']:04x}-tx{t['txid']}.{ext}"
                blob = extract_embedded_jpeg(t["rx_data"]) if meta.get("media_kind") == "embedded-jpeg" else t["rx_data"]
                out_p.write_bytes(blob or t["rx_data"])
                entry["extracted_path"] = str(out_p)
            items.append(entry)
        if args.json:
            print(json.dumps({"media": items}, indent=2))
        else:
            print(f"Found {len(items)} media payload(s)")
            for it in items:
                m = it["media"]
                print(
                    f"  tx={it['txid']} op={it['op_hex']} kind={m['media_kind']} "
                    f"{m.get('width')}x{m.get('height')} bytes={m.get('size_bytes')}"
                )
        return 0

    print(f"Unknown parse-trace mode: {mode}", file=sys.stderr)
    return 2


def _usb_kwargs(args: argparse.Namespace) -> dict[str, Any]:
    return {
        "manufacturer_index": getattr(args, "manufacturer_index", None),
        "model": getattr(args, "model", None),
        "usb_bus": getattr(args, "usb_bus", None),
        "usb_address": getattr(args, "usb_address", None),
    }


def _add_common_camera_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--camera", default=None, help="Camera IPv4/IPv6 address (omit for subnet broadcast)")
    parser.add_argument("--interface", default=None, help="IPv4 interface name for broadcast discovery")
    parser.add_argument("--manifest", default=DEFAULT_MANIFEST, help="Base body manifest YAML path")
    parser.add_argument("--manufacturer", default=DEFAULT_MANUFACTURER, help="Manufacturer YAML path")
    parser.add_argument("--manufacturer-index", default=None, help="Manufacturer index YAML path (for raw USB sessions)")
    parser.add_argument("--model", default=None, help="Model id inside --manufacturer-index (for raw USB sessions)")
    parser.add_argument("--usb-bus", default=None, help="Explicit OS USB bus identifier (for raw USB sessions)")
    parser.add_argument("--usb-address", type=int, default=None, help="Explicit OS USB device address 1..127")
    parser.add_argument("--connection", default=DEFAULT_CONNECTION, help="Manifest connection id")
    parser.add_argument("--terminal-name", default=DEFAULT_TERMINAL_NAME, help="PCSS terminalName parameter")
    parser.add_argument("--initiator-bin", default=None, help="Path to camera-initiator binary")
    parser.add_argument("--run-id", default="pcss-probe", help="Run id passed to camera-initiator")
    parser.add_argument("--max-frame-bytes", type=int, default=None, help="Override --max-frame-bytes")
    parser.add_argument("--output-dir", required=True, help="Output directory for run artifacts")


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="pcss-probe-kit.py",
        description="Reusable PCSS camera probe kit wrapping camera-initiator.",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_census = sub.add_parser("census", help="Run GetDeviceInfo and full GetDevicePropDesc census")
    _add_common_camera_args(p_census)
    p_census.add_argument("--props", default=None, help="Comma-separated hex property codes to query")
    p_census.add_argument("--diff-against", default=None, help="Prior trace, census JSON, or observation JSONL")
    p_census.add_argument("--catalog", default=None, help="Optional candidate catalog JSON for name enrichment")
    p_census.add_argument("--include-clock", action="store_true", help="Include 0x5011 clock changes in diff")
    p_census.set_defaults(func=cmd_census)

    p_sweep = sub.add_parser("write-sweep", help="Run reversible write/readback/restore sweep from YAML spec")
    _add_common_camera_args(p_sweep)
    p_sweep.add_argument("--spec", required=True, help="YAML spec with entries of {prop, test_value, restore_value, kind?}")
    p_sweep.add_argument("--catalog", default=None, help="Optional candidate catalog JSON")
    p_sweep.add_argument("--skip-queue-check", action="store_true", help="Skip trailing 0x1007 empty-queue check")
    p_sweep.set_defaults(func=cmd_write_sweep)

    p_cap = sub.add_parser("capture-matrix", help="Run capture/transfer/inspection trials from YAML spec")
    _add_common_camera_args(p_cap)
    p_cap.add_argument("--spec", required=True, help="YAML spec of capture trials and restore properties")
    p_cap.add_argument("--post-shutter-hold-ms", type=int, default=2000, help="Default post-shutter hold delay in ms")
    p_cap.set_defaults(func=cmd_capture_matrix)

    p_vis = sub.add_parser("visual-sheet", help="Capture live-view/scope/webcam frames into a contact sheet")
    _add_common_camera_args(p_vis)
    p_vis.add_argument("--spec", required=True, help="YAML spec of live-view, scope, and restore steps")
    p_vis.add_argument(
        "--webcam-cmd",
        default=None,
        help="Optional user command (split via shlex.split) printing JPEG bytes to stdout",
    )
    p_vis.add_argument("--webcam-timeout", type=float, default=20.0, help="Webcam command timeout in seconds")
    p_vis.add_argument("--scope-settle-ms", type=int, default=800, help="Default settle delay for hardware scopes")
    p_vis.add_argument("--tile-width", type=int, default=640, help="Contact-sheet tile width in pixels")
    p_vis.add_argument("--cols", type=int, default=3, help="Number of columns in the contact sheet")
    p_vis.set_defaults(func=cmd_visual_sheet)

    p_parse = sub.add_parser("parse-trace", help="Analyze an existing camera-initiator JSONL trace offline")
    p_parse.add_argument("trace_path", help="Path to camera-initiator JSONL trace")
    p_parse.add_argument(
        "--mode",
        choices=["summary", "census", "diff", "objects", "inspect-media"],
        default="summary",
        help="Offline analysis mode",
    )
    p_parse.add_argument("--diff-against", default=None, help="Baseline trace/census/observation path for --mode diff")
    p_parse.add_argument("--catalog", default=None, help="Optional candidate catalog JSON")
    p_parse.add_argument("--include-clock", action="store_true", help="Include 0x5011 clock changes in diff")
    p_parse.add_argument("--extract-dir", default=None, help="Directory to extract media payloads")
    p_parse.add_argument("--json", action="store_true", help="Emit JSON output")
    p_parse.set_defaults(func=cmd_parse_trace)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
