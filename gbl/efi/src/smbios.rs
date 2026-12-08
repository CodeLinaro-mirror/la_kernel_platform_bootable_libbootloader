// Copyright 2026, The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! SMBIOS 2.1 / 3.0 entry-point parsing and Type 1 serial number extraction for x86_64 UEFI
//! Fuchsia boots.
//!
//! TODO(b/594848058): Move `ZBI_TYPE_SERIAL_NUMBER` plumbing into `HandleLoadedOs()` and remove
//! this temporary SMBIOS workaround.

use static_assertions::const_assert_eq;
use zerocopy::{
    byteorder::little_endian::{U16, U32, U64},
    FromBytes, Immutable, KnownLayout, Unaligned,
};

/// Maximum length of `ZBI_TYPE_SERIAL_NUMBER` accepted by `fuchsia.sysinfo::SERIAL_NUMBER_LEN`.
const MAX_SERIAL_LEN: usize = 32;

// SMBIOS 2.1 specification errata wrote 0x1e instead of 0x1f for the 31-byte entry point.
const SMBIOS2_ERRATA_LEN: u8 = 0x1e;
const SMBIOS_TYPE_SYSTEM_INFO: u8 = 1;
const SMBIOS_TYPE_END_OF_TABLE: u8 = 127;
const TYPE1_SERIAL_STR_IDX_OFFSET: usize = 7;

// Common unprogrammed OEM/UEFI firmware placeholder strings seen in practice (not mandated by
// DSP0134). Multi-word placeholders (e.g. "To Be Filled By O.E.M.", "Default string") and
// punctuation-bearing ones (e.g. "<null>", "n/a") are already rejected by the character filter.
const PLACEHOLDER_SERIALS: &[&[u8]] = &[b"none", b"default", b"unknown"];

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct EntryPoint30 {
    anchor: [u8; 5],
    checksum: u8,
    length: u8,
    major_ver: u8,
    minor_ver: u8,
    docrev: u8,
    ep_rev: u8,
    reserved: u8,
    max_struct_size: U32,
    struct_table_phys: U64,
}
const_assert_eq!(size_of::<EntryPoint30>(), 0x18);

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct EntryPoint21 {
    anchor: [u8; 4],
    checksum: u8,
    length: u8,
    major_ver: u8,
    minor_ver: u8,
    max_struct_size: U16,
    ep_rev: u8,
    formatted_area: [u8; 5],
    intermediate_anchor: [u8; 5],
    intermediate_checksum: u8,
    struct_table_length: U16,
    struct_table_phys: U32,
    struct_count: U16,
    bcd_revision: u8,
}
const_assert_eq!(size_of::<EntryPoint21>(), 0x1f);

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct StructureHeader {
    struct_type: u8,
    length: u8,
    handle: U16,
}
const_assert_eq!(size_of::<StructureHeader>(), 4);

/// Validated SMBIOS serial number stored inline on the stack (`1..=32` ASCII alphanumeric, `'-'`,
/// or `'_'` bytes—a strict subset of ZBI's printable non-whitespace ASCII requirement—excluding
/// all-zero strings and OEM placeholders, with zeroed tail bytes).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SmbiosSerial {
    buf: [u8; MAX_SERIAL_LEN],
    len: usize,
}

impl SmbiosSerial {
    /// Trims ASCII spaces, validates `raw` for `ZBI_TYPE_SERIAL_NUMBER` (accepting ASCII
    /// alphanumeric bytes plus `'-'` and `'_'`, e.g., `EM-64F44C0DA`), and copies it inline.
    pub(crate) fn from_raw(raw: &[u8]) -> Option<Self> {
        let trimmed = trim_spaces(raw);
        if trimmed.is_empty()
            || trimmed.len() > MAX_SERIAL_LEN
            || !trimmed.iter().all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || trimmed.iter().all(|&b| b == b'0')
            || PLACEHOLDER_SERIALS.iter().any(|p| trimmed.eq_ignore_ascii_case(p))
        {
            return None;
        }
        let mut buf = [0u8; MAX_SERIAL_LEN];
        buf[..trimmed.len()].copy_from_slice(trimmed);
        Some(Self { buf, len: trimmed.len() })
    }

    /// Returns the validated serial number bytes (unterminated ASCII alphanumeric / `'-'` / `'_'`).
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// Validated SMBIOS structure table location parsed from a fixed-size SMBIOS 2.1 or 3.0 entry
/// point.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct TableRegion {
    table_phys: u64,
    table_len: u32,
    struct_count: Option<u16>,
}

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Parses and validates a fixed-size (`0x18`-byte) SMBIOS 3.0 Entry Point (DSP0134 §5.2.2).
fn parse_entry_point_30(bytes: &[u8]) -> Option<TableRegion> {
    let ep_bytes = bytes.get(..size_of::<EntryPoint30>())?;
    let ep = EntryPoint30::ref_from_bytes(ep_bytes).ok()?;
    if ep.anchor != *b"_SM3_"
        || usize::from(ep.length) != size_of::<EntryPoint30>()
        || checksum(ep_bytes) != 0
    {
        return None;
    }
    let table_phys = ep.struct_table_phys.get();
    let table_len = ep.max_struct_size.get();
    if table_phys == 0 || table_len == 0 || table_phys.checked_add(u64::from(table_len)).is_none() {
        return None;
    }
    Some(TableRegion { table_phys, table_len, struct_count: None })
}

/// Parses and validates a fixed-size (`0x1f`-byte, with `0x1e` errata) SMBIOS 2.1 Entry Point
/// (DSP0134 §5.2.1).
fn parse_entry_point_21(bytes: &[u8]) -> Option<TableRegion> {
    let ep_bytes = bytes.get(..size_of::<EntryPoint21>())?;
    let ep = EntryPoint21::ref_from_bytes(ep_bytes).ok()?;
    let valid_len =
        usize::from(ep.length) == size_of::<EntryPoint21>() || ep.length == SMBIOS2_ERRATA_LEN;
    if !valid_len {
        return None;
    }
    // DSP0134 §5.2.1: Primary checksum covers `Entry Point Length` bytes (`0x1f`, or `0x1e`
    // under the SMBIOS 2.1 erratum); intermediate checksum covers `0x0f` bytes starting at `0x10`.
    let ep_checksum_bytes = ep_bytes.get(..usize::from(ep.length))?;
    let ieps = ep_bytes.get(0x10..0x1f)?;
    if ep.anchor != *b"_SM_"
        || checksum(ep_checksum_bytes) != 0
        || ep.ep_rev != 0
        || ep.intermediate_anchor != *b"_DMI_"
        || checksum(ieps) != 0
    {
        return None;
    }
    let table_phys = ep.struct_table_phys.get();
    let table_len = ep.struct_table_length.get();
    let struct_count = ep.struct_count.get();
    if table_phys == 0
        || table_len == 0
        || struct_count == 0
        || table_phys.checked_add(u32::from(table_len)).is_none()
    {
        return None;
    }
    Some(TableRegion {
        table_phys: u64::from(table_phys),
        table_len: u32::from(table_len),
        struct_count: Some(struct_count),
    })
}

// Trims only ASCII spaces (`b' '`); other whitespace (`\t`, `\r`, `\n`) must be rejected.
fn trim_spaces(mut bytes: &[u8]) -> &[u8] {
    while let [b' ', rest @ ..] = bytes {
        bytes = rest;
    }
    while let [rest @ .., b' '] = bytes {
        bytes = rest;
    }
    bytes
}

/// Walks an SMBIOS structure table and extracts a validated Type 1 (System Information) serial.
fn extract_serial_from_table(
    mut cursor: &[u8],
    mut remaining: Option<u16>,
) -> Option<SmbiosSerial> {
    while !cursor.is_empty() {
        if let Some(rem) = &mut remaining {
            *rem = rem.checked_sub(1)?;
        }

        let (header, _) = StructureHeader::ref_from_prefix(cursor).ok()?;
        let hdr_len = usize::from(header.length);
        if hdr_len < size_of::<StructureHeader>() || header.struct_type == SMBIOS_TYPE_END_OF_TABLE
        {
            return None;
        }
        let (formatted, rest) = cursor.split_at_checked(hdr_len)?;

        // DSP0134 §6.1.3: every structure's string-set terminates with `\0\0` (immediately after
        // the formatted area when there are zero strings).
        let term = rest.windows(2).position(|pair| pair == [0, 0])?;
        let (strings, [0, 0, next @ ..]) = rest.split_at_checked(term)? else {
            return None;
        };
        cursor = next;

        if header.struct_type == SMBIOS_TYPE_SYSTEM_INFO
            && let Some(&idx) = formatted.get(TYPE1_SERIAL_STR_IDX_OFFSET)
            && let Some(zero_based) = idx.checked_sub(1)
            && !strings.is_empty()
            && let Some(raw) = strings.split(|&b| b == 0).nth(usize::from(zero_based))
            && let Some(serial) = SmbiosSerial::from_raw(raw)
        {
            return Some(serial);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        extract_serial_from_table, parse_entry_point_21, parse_entry_point_30, SmbiosSerial,
        TableRegion, MAX_SERIAL_LEN,
    };
    use alloc::vec::Vec;

    fn region(table_phys: u64, table_len: u32, struct_count: Option<u16>) -> Option<TableRegion> {
        Some(TableRegion { table_phys, table_len, struct_count })
    }

    fn fix_checksum(bytes: &mut [u8], checksum_offset: usize) {
        bytes[checksum_offset] = 0;
        let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        bytes[checksum_offset] = sum.wrapping_neg();
    }

    fn build_struct(struct_type: u8, formatted_body: &[u8], strings: &[&[u8]]) -> Vec<u8> {
        let len = u8::try_from(4 + formatted_body.len()).expect("formatted struct too large");
        let mut out = Vec::new();
        out.extend_from_slice(&[struct_type, len, 0x01, 0x00]);
        out.extend_from_slice(formatted_body);
        for s in strings {
            out.extend_from_slice(s);
            out.push(0);
        }
        out.extend_from_slice(if strings.is_empty() { &[0, 0][..] } else { &[0][..] });
        out
    }

    fn build_type1_struct(serial_idx: u8, strings: &[&[u8]]) -> Vec<u8> {
        build_struct(1, &[0, 0, 0, serial_idx], strings)
    }

    fn build_ep30(table_phys: u64, max_struct_size: u32) -> [u8; 0x18] {
        let mut ep = [0u8; 0x18];
        ep[0x00..0x05].copy_from_slice(b"_SM3_");
        ep[0x06] = 0x18;
        ep[0x07] = 3;
        ep[0x0c..0x10].copy_from_slice(&max_struct_size.to_le_bytes());
        ep[0x10..0x18].copy_from_slice(&table_phys.to_le_bytes());
        fix_checksum(&mut ep, 0x05);
        ep
    }

    fn build_ep21(table_phys: u32, table_len: u16, struct_count: u16) -> [u8; 0x1f] {
        let mut ep = [0u8; 0x1f];
        ep[0x00..0x04].copy_from_slice(b"_SM_");
        ep[0x05] = 0x1f;
        ep[0x06] = 2;
        ep[0x10..0x15].copy_from_slice(b"_DMI_");
        ep[0x16..0x18].copy_from_slice(&table_len.to_le_bytes());
        ep[0x18..0x1c].copy_from_slice(&table_phys.to_le_bytes());
        ep[0x1c..0x1e].copy_from_slice(&struct_count.to_le_bytes());
        fix_checksum(&mut ep[0x10..0x1f], 0x05);
        fix_checksum(&mut ep, 0x04);
        ep
    }

    #[test]
    fn test_parse_entry_point_30() {
        let valid = build_ep30(0x1000_0000_0000, 128);
        assert_eq!(parse_entry_point_30(&valid), region(0x1000_0000_0000, 128, None));
        assert_eq!(
            parse_entry_point_30(&build_ep30(u64::MAX - 15, 15)),
            region(u64::MAX - 15, 15, None)
        );

        let mut bad_cksum = valid;
        bad_cksum[0x05] ^= 1;
        for ep in [
            &valid[..0x17],
            &bad_cksum[..],
            &build_ep30(0, 64),
            &build_ep30(0x2000, 0),
            &build_ep30(u64::MAX - 7, 16),
        ] {
            assert_eq!(parse_entry_point_30(ep), None);
        }
        // Bad anchor, length < 0x18, and non-standard length > 0x18 (re-checksummed).
        for (offset, val) in [(4, b'X'), (0x06, 0x17), (0x06, 0x20)] {
            let mut ep = valid;
            ep[offset] = val;
            fix_checksum(&mut ep, 0x05);
            assert_eq!(parse_entry_point_30(&ep), None);
        }
    }

    #[test]
    fn test_parse_entry_point_21() {
        let valid = build_ep21(0x000f_0000, 256, 4);
        assert_eq!(parse_entry_point_21(&valid), region(0x000f_0000, 256, Some(4)));

        // SMBIOS 2.1 errata: length == 0x1e checksums 0x1e bytes even when `bcd_revision` (offset
        // 0x1e) is non-zero, while the IEPS checksum still covers 0x10..0x1f.
        let mut errata = valid;
        errata[0x05] = 0x1e;
        errata[0x1e] = 0x21;
        fix_checksum(&mut errata[0x10..0x1f], 0x05);
        fix_checksum(&mut errata[..0x1e], 0x04);
        assert_eq!(parse_entry_point_21(&errata), region(0x000f_0000, 256, Some(4)));
        let mut errata_bad_cksum = errata;
        errata_bad_cksum[0x04] ^= 1;
        assert_eq!(parse_entry_point_21(&errata_bad_cksum), None);
        let mut errata_full_cksum = errata;
        fix_checksum(&mut errata_full_cksum, 0x04);
        assert_eq!(parse_entry_point_21(&errata_full_cksum), None);
        assert_eq!(
            parse_entry_point_21(&build_ep21(u32::MAX - 15, 15, 1)),
            region(u64::from(u32::MAX - 15), 15, Some(1))
        );

        let mut bad_primary = valid;
        bad_primary[0x04] ^= 1;
        let mut bad_ieps = valid;
        bad_ieps[0x15] ^= 1;
        fix_checksum(&mut bad_ieps, 0x04);
        for ep in [
            &valid[..0x1e],
            &bad_primary[..],
            &bad_ieps[..],
            &build_ep21(0, 128, 2),
            &build_ep21(0x000f_0000, 0, 2),
            &build_ep21(0x000f_0000, 128, 0),
            &build_ep21(u32::MAX - 7, 16, 1),
        ] {
            assert_eq!(parse_entry_point_21(ep), None);
        }
        // Bad anchor, invalid lengths (< 0x1e or > 0x1f), non-zero ep_rev, bad `_DMI_` anchor.
        for (offset, val, fix_ieps) in [
            (3, b'X', false),
            (0x05, 0x1d, false),
            (0x05, 0x20, false),
            (0x0a, 1, false),
            (0x14, b'X', true),
        ] {
            let mut ep = valid;
            ep[offset] = val;
            if fix_ieps {
                fix_checksum(&mut ep[0x10..0x1f], 0x05);
            }
            fix_checksum(&mut ep, 0x04);
            assert_eq!(parse_entry_point_21(&ep), None);
        }
    }

    #[test]
    fn test_extract_serial_from_table_walking_and_edges() {
        let eot = build_struct(127, &[], &[]);
        let table = [
            build_struct(0, &[1, 2], &[b"Vendor", b"1.0"]),
            build_struct(3, &[0, 0], &[]),
            build_type1_struct(3, &[b"Acme", b"NUC11", b"EM-64F44C0DA"]),
            eot.clone(),
        ]
        .concat();

        let serial = extract_serial_from_table(&table, None).expect("expected valid serial");
        assert_eq!(serial.as_bytes(), b"EM-64F44C0DA");
        assert_eq!(extract_serial_from_table(&table, Some(3)), Some(serial));
        assert_eq!(extract_serial_from_table(&table, Some(2)), None);
        assert_eq!(extract_serial_from_table(&table, Some(0)), None);

        // Type 127 stops walk; Type 2 (Baseboard) is never used as fallback.
        for no_serial in [
            [eot.clone(), build_type1_struct(1, &[b"AFTER-EOT"])].concat(),
            [build_struct(2, &[0, 0, 0, 1], &[b"BASEBOARD-SN"]), eot.clone()].concat(),
            [build_type1_struct(1, &[b"None"]), build_struct(2, &[0, 0, 0, 1], &[b"BASEBOARD-SN"])]
                .concat(),
        ] {
            assert_eq!(extract_serial_from_table(&no_serial, None), None);
        }

        // Multiple Type 1 structures: placeholder falls through to second valid serial.
        let multi = [
            build_type1_struct(1, &[b"Default string"]),
            build_type1_struct(1, &[b"SECOND-TYPE1"]),
            eot,
        ]
        .concat();
        assert_eq!(
            extract_serial_from_table(&multi, None),
            SmbiosSerial::from_raw(b"SECOND-TYPE1")
        );
    }

    #[test]
    fn test_extract_serial_from_table_malformed_structures() {
        for bad in [
            vec![0, 3, 0, 0, 0, 0],
            vec![1, 0, 0, 0, 0, 0],
            vec![1, 8, 0],
            vec![1, 8, 0, 0, 0, 0, 0],
            build_struct(1, &[0, 0, 0], &[b"SERIAL123"]),
            build_type1_struct(0, &[b"SERIAL123"]),
            build_type1_struct(2, &[b"SERIAL123"]),
            build_type1_struct(1, &[]),
        ] {
            assert_eq!(extract_serial_from_table(&bad, None), None);
        }

        // Missing `\0\0` terminator (single NUL and no NUL) and leading empty string.
        let mut missing_nul = build_type1_struct(1, &[b"SERIAL123"]);
        for _ in 0..2 {
            missing_nul.pop();
            assert_eq!(extract_serial_from_table(&missing_nul, None), None);
        }
        let mut leading_empty = [&[1, 8, 1, 0, 0, 0, 0, 2, 0][..], b"SECOND\0\0"].concat();
        assert_eq!(
            extract_serial_from_table(&leading_empty, None),
            SmbiosSerial::from_raw(b"SECOND")
        );
        leading_empty[7] = 1;
        assert_eq!(extract_serial_from_table(&leading_empty, None), None);
    }

    #[test]
    fn test_serial_validation_and_placeholders() {
        let exact_32 = [b'Z'; MAX_SERIAL_LEN];
        let padded_32 = [&b"   "[..], &exact_32, b"  "].concat();
        assert_eq!(SmbiosSerial::from_raw(&exact_32).unwrap().as_bytes(), &exact_32);
        assert_eq!(SmbiosSerial::from_raw(&padded_32).unwrap().as_bytes(), &exact_32);
        for (input, exp) in [
            ("X", "X"),
            ("  EM-64F44C0DA  ", "EM-64F44C0DA"),
            ("BOARD_01", "BOARD_01"),
            ("00123", "00123"),
        ] {
            assert_eq!(
                SmbiosSerial::from_raw(input.as_bytes()).unwrap().as_bytes(),
                exp.as_bytes()
            );
        }

        assert_eq!(SmbiosSerial::from_raw(&[b'A'; MAX_SERIAL_LEN + 1]), None);
        assert_eq!(SmbiosSerial::from_raw(b"ABC\x80"), None);
        let rejected = |cases: &[&str]| {
            for s in cases {
                assert_eq!(SmbiosSerial::from_raw(s.as_bytes()), None);
            }
        };
        rejected(&["", "   ", "AB CD", "\tABC", "ABC\t", "ABC\r", "ABC\n", "ABC\0"]);
        rejected(&["!~", "SN:123", "A/B"]);
        rejected(&["ABC\x1f", "ABC\x7f", "To Be Filled By O.E.M.", "Default string"]);
        rejected(&["  <NuLl>  ", "None", "N/A", "DEFAULT", "unknown", "0", "  0000  "]);
    }
}
