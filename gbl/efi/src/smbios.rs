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

use core::ffi::c_void;
use efi_types::{EfiConfigurationTable, EfiGuid};
use static_assertions::const_assert_eq;
use zerocopy::{
    byteorder::little_endian::{U16, U32, U64},
    FromBytes, Immutable, KnownLayout, Unaligned,
};

/// UEFI configuration table GUID for SMBIOS 3.0 (64-bit) Entry Point (UEFI Spec §4.6).
pub(crate) const SMBIOS3_TABLE_GUID: EfiGuid =
    EfiGuid::new(0xf2fd1544, 0x9794, 0x4a2c, [0x99, 0x2e, 0xe5, 0xbb, 0xcf, 0x20, 0xe3, 0x94]);

/// UEFI configuration table GUID for SMBIOS 2.1 (32-bit) Entry Point (UEFI Spec §4.6).
pub(crate) const SMBIOS_TABLE_GUID: EfiGuid =
    EfiGuid::new(0xeb9d2d31, 0x2d88, 0x11d3, [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d]);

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
///
/// # Safety-usable invariant
///
/// Returns `Some(region)` only when `bytes[..0x18]` is a valid checksummed SMBIOS 3.0 entry point
/// (`anchor == b"_SM3_"`, `length == 0x18`) whose `struct_table_phys` and `max_struct_size` are
/// non-zero with a non-overflowing sum, matching `region.table_phys` and `region.table_len`.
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
///
/// # Safety-usable invariant
///
/// Returns `Some(region)` only when `bytes[..0x1f]` is a valid checksummed SMBIOS 2.1 entry point
/// (`anchor == b"_SM_"`, `length` in `{0x1e, 0x1f}`, `ep_rev == 0`, valid `_DMI_` intermediate
/// checksum) whose `struct_table_phys`, `struct_table_length`, and `struct_count` are non-zero
/// with a non-overflowing 32-bit sum, matching `region`.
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

/// Dispatches matching non-null SMBIOS 3.0 (preferred) then 2.1 configuration-table entries.
///
/// # Safety-usable invariant
///
/// Invokes `try_entry(vendor_table, ep_len, parse_ep)` only for a non-null `vendor_table` from an
/// entry in `config_tables` whose `vendor_guid` equals [`SMBIOS3_TABLE_GUID`] (passing
/// `ep_len == 0x18` and `parse_entry_point_30`) or [`SMBIOS_TABLE_GUID`] (passing
/// `ep_len == 0x1f` and `parse_entry_point_21`), without mutating `config_tables` or any
/// pointed-to memory.
fn extract_serial_with(
    config_tables: &[EfiConfigurationTable],
    mut try_entry: impl FnMut(
        *const c_void,
        usize,
        fn(&[u8]) -> Option<TableRegion>,
    ) -> Option<SmbiosSerial>,
) -> Option<SmbiosSerial> {
    const CANDIDATES: [(EfiGuid, usize, fn(&[u8]) -> Option<TableRegion>); 2] = [
        (SMBIOS3_TABLE_GUID, size_of::<EntryPoint30>(), parse_entry_point_30),
        (SMBIOS_TABLE_GUID, size_of::<EntryPoint21>(), parse_entry_point_21),
    ];
    for (guid, ep_len, parse_ep) in CANDIDATES {
        let Some(table) = config_tables.iter().find(|t| t.vendor_guid == guid) else {
            continue;
        };
        if table.vendor_table.is_null() {
            continue;
        }
        if let Some(serial) = try_entry(table.vendor_table, ep_len, parse_ep) {
            return Some(serial);
        }
    }
    None
}

/// Extracts a validated SMBIOS Type 1 serial number from UEFI configuration tables.
///
/// Prefers [`SMBIOS3_TABLE_GUID`] (SMBIOS 3.0) and falls back to [`SMBIOS_TABLE_GUID`]
/// (SMBIOS 2.1) if the 3.0 table is absent, null, invalid, or lacks a valid Type 1 serial.
///
/// TODO(b/594848058): Remove once `ZBI_TYPE_SERIAL_NUMBER` plumbing moves to `HandleLoadedOs()`.
///
/// # Safety
///
/// The caller must ensure that for every entry in `config_tables` whose `vendor_guid` is
/// [`SMBIOS3_TABLE_GUID`] or [`SMBIOS_TABLE_GUID`] and whose `vendor_table` is non-null:
/// * **Entry Point header:** `vendor_table` is valid for reads of the fixed SMBIOS Entry Point
///   header (`0x18` consecutive initialized bytes for 3.0, `0x1f` for 2.1) within a single live
///   allocation, and remains unmutated for the duration of this call.
/// * **Structure Table:** If that header is a valid SMBIOS Entry Point (matching anchor, length,
///   and checksum), the referenced Structure Table (`struct_table_phys`, spanning
///   `max_struct_size` consecutive initialized bytes in 3.0 or `struct_table_length` in 2.1) is
///   valid for reads within a single live allocation via `core::ptr::with_exposed_provenance`
///   (e.g., UEFI `x86_64` 1:1 identity-mapped firmware memory or an exposed allocation), and
///   remains unmutated for the duration of this call.
pub(crate) unsafe fn extract_serial_from_config_tables(
    config_tables: &[EfiConfigurationTable],
) -> Option<SmbiosSerial> {
    extract_serial_with(config_tables, |vendor_table, ep_len, parse_ep| {
        let ep_ptr = vendor_table.cast::<u8>();
        ep_ptr.addr().checked_add(ep_len)?;

        // SAFETY: `slice::from_raw_parts(ep_ptr, ep_len)`:
        // - Non-null, alignment, and bounds: `extract_serial_with`'s `# Safety-usable invariant`
        //   passes a non-null `vendor_table` for a matching SMBIOS entry with `ep_len` in
        //   `{0x18, 0x1f}` (`<= isize::MAX`), `align_of::<u8>() == 1`, and `checked_add` above
        //   rules out address wraparound.
        // - Validity, liveness, and immutability: the `# Safety` Entry Point header precondition
        //   guarantees `ep_len` consecutive initialized readable bytes in a single live, unmutated
        //   allocation for this call; `extract_serial_with` mutates nothing before invoking this
        //   closure, and `ep_bytes` does not escape the call.
        let ep_bytes = unsafe { core::slice::from_raw_parts(ep_ptr, ep_len) };

        let region = parse_ep(ep_bytes)?;
        let table_addr = usize::try_from(region.table_phys).ok()?;
        let table_len = usize::try_from(region.table_len).ok()?;
        if table_addr == 0
            || table_len == 0
            || table_len > isize::MAX as usize
            || table_addr.checked_add(table_len).is_none()
        {
            return None;
        }
        let table_ptr = core::ptr::with_exposed_provenance::<u8>(table_addr);

        // SAFETY: `slice::from_raw_parts(table_ptr, table_len)`:
        // - Non-null, alignment, and bounds: local checks above ensure `table_addr != 0` (non-null
        //   `table_ptr`), `table_len <= isize::MAX`, no wraparound (`checked_add`), and lossless
        //   `usize::try_from` from `region`; `align_of::<u8>() == 1`.
        // - Provenance, validity, liveness, and immutability: `extract_serial_with`'s
        //   `# Safety-usable invariant` pairs the GUID with `parse_entry_point_30` or
        //   `parse_entry_point_21`, whose `# Safety-usable invariant`s ensure `region` came from a
        //   valid Entry Point header. The `# Safety` Structure Table precondition therefore
        //   guarantees `table_ptr` (`with_exposed_provenance`) is valid for reads of `table_len`
        //   consecutive initialized bytes in a single live, unmutated allocation for this call;
        //   nothing mutates or deallocates it here, and `table_bytes` does not escape the call.
        let table_bytes = unsafe { core::slice::from_raw_parts(table_ptr, table_len) };

        extract_serial_from_table(table_bytes, region.struct_count)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        extract_serial_from_config_tables, extract_serial_from_table, extract_serial_with,
        parse_entry_point_21, parse_entry_point_30, SmbiosSerial, TableRegion, MAX_SERIAL_LEN,
        SMBIOS3_TABLE_GUID, SMBIOS_TABLE_GUID,
    };
    use alloc::vec::Vec;
    use efi_types::EfiConfigurationTable;

    fn region(table_phys: u64, table_len: u32, struct_count: Option<u16>) -> Option<TableRegion> {
        Some(TableRegion { table_phys, table_len, struct_count })
    }

    /// # Safety-usable invariant
    ///
    /// Modifies only `bytes[checksum_offset]`; all other bytes in `bytes` remain unchanged.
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

    /// # Safety-usable invariant
    ///
    /// Returns a `0x18`-byte SMBIOS 3.0 entry point whose `max_struct_size` equals
    /// `max_struct_size` and whose `struct_table_phys` equals `table_phys`.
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

    #[test]
    fn test_config_tables_fallback() {
        const TAG_V30_VALID: usize = 1;
        const TAG_V30_BAD_CKSUM: usize = 2;
        const TAG_V30_PLACEHOLDER: usize = 3;
        const TAG_V21_VALID: usize = 4;

        let t30_valid = build_type1_struct(1, &[b"SERIAL-V30"]);
        let t30_placeholder = build_type1_struct(1, &[b"Default string"]);
        let t21_valid = build_type1_struct(1, &[b"SERIAL-V21"]);

        let ep30_valid = build_ep30(0x1_0000_0000, t30_valid.len() as u32);
        let mut ep30_bad = ep30_valid;
        ep30_bad[0x05] ^= 1;
        let ep30_placeholder = build_ep30(0x1_0000_0000, t30_placeholder.len() as u32);
        let ep21_valid = build_ep21(0x000f_0000, t21_valid.len() as u16, 1);

        let entry = |vendor_guid, tag| EfiConfigurationTable {
            vendor_guid,
            vendor_table: core::ptr::without_provenance_mut(tag),
        };
        let cases: &[(&[EfiConfigurationTable], Option<&[u8]>)] = &[
            // 3.0 wins over 2.1 regardless of table order.
            (
                &[
                    entry(SMBIOS_TABLE_GUID, TAG_V21_VALID),
                    entry(SMBIOS3_TABLE_GUID, TAG_V30_VALID),
                ],
                Some(b"SERIAL-V30"),
            ),
            // 3.0 absent, null, corrupt checksum, or placeholder -> falls back to 2.1.
            (&[entry(SMBIOS_TABLE_GUID, TAG_V21_VALID)], Some(b"SERIAL-V21")),
            (
                &[entry(SMBIOS3_TABLE_GUID, 0), entry(SMBIOS_TABLE_GUID, TAG_V21_VALID)],
                Some(b"SERIAL-V21"),
            ),
            (
                &[
                    entry(SMBIOS3_TABLE_GUID, TAG_V30_BAD_CKSUM),
                    entry(SMBIOS_TABLE_GUID, TAG_V21_VALID),
                ],
                Some(b"SERIAL-V21"),
            ),
            (
                &[
                    entry(SMBIOS3_TABLE_GUID, TAG_V30_PLACEHOLDER),
                    entry(SMBIOS_TABLE_GUID, TAG_V21_VALID),
                ],
                Some(b"SERIAL-V21"),
            ),
            // Both absent -> None.
            (&[], None),
        ];

        for &(tables, expected) in cases {
            let res = extract_serial_with(tables, |ptr, ep_len, parse_ep| {
                let (ep, table): (&[u8], &[u8]) = match ptr.addr() {
                    TAG_V30_VALID => (&ep30_valid, &t30_valid),
                    TAG_V30_BAD_CKSUM => (&ep30_bad, &t30_valid),
                    TAG_V30_PLACEHOLDER => (&ep30_placeholder, &t30_placeholder),
                    TAG_V21_VALID => (&ep21_valid, &t21_valid),
                    _ => return None,
                };
                assert_eq!(ep_len, ep.len());
                let region = parse_ep(ep)?;
                extract_serial_from_table(table, region.struct_count)
            });
            assert_eq!(res.as_ref().map(SmbiosSerial::as_bytes), expected);
        }
    }

    #[test]
    fn test_extract_serial_from_config_tables_live_smbios3() {
        let table = build_type1_struct(1, &[b"LIVE-V30-SERIAL"]);
        let table_phys = u64::try_from(table.as_ptr().expose_provenance()).expect("usize fits u64");
        let table_len = u32::try_from(table.len()).expect("test SMBIOS table too large");
        let ep = build_ep30(table_phys, table_len);
        let tables = [EfiConfigurationTable {
            vendor_guid: SMBIOS3_TABLE_GUID,
            vendor_table: ep.as_ptr().cast_mut().cast(),
        }];

        // SAFETY: Discharges `extract_serial_from_config_tables` for the sole `SMBIOS3_TABLE_GUID`
        // entry in `tables`:
        // - Entry Point header: `vendor_table` points to local `ep: [u8; 0x18]`, a single live
        //   stack allocation of `0x18` initialized bytes, unmutated for this synchronous call.
        // - Structure Table: `build_ep30`'s `# Safety-usable invariant` encodes `table_phys` and
        //   `table_len` matching local `table: Vec<u8>`, a single live heap allocation of
        //   `table.len()` initialized bytes whose provenance was exposed via `expose_provenance()`
        //   and which remains live and unmutated until this synchronous call returns.
        let serial = unsafe { extract_serial_from_config_tables(&tables) };
        assert_eq!(
            serial.as_ref().map(SmbiosSerial::as_bytes),
            Some(b"LIVE-V30-SERIAL".as_slice())
        );
    }
}
