// Copyright 2024, The Android Open Source Project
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

//! Rust wrapper for `GBL_EFI_AVB_PROTOCOL`.

use crate::{
    efi_call, efi_println,
    protocol::{Protocol, ProtocolInfo},
    versioned_protocol,
};
use arrayvec::ArrayVec;
use core::{ffi::CStr, ptr::null};
use efi_types::{
    EfiGuid, GblEfiAvbDeviceStatus, GblEfiAvbKeyValidationStatus, GblEfiAvbLockState,
    GblEfiAvbLockType, GblEfiAvbPartitionAttributes, GblEfiAvbProtocol,
    GblEfiAvbVerificationResult, GBL_EFI_AVB_PARTITION_FLAG_FDR,
    GBL_EFI_AVB_PARTITION_FLAG_FLASH_CRITICAL, GBL_EFI_AVB_PARTITION_FLAG_VERIFY,
    GBL_EFI_AVB_PARTITION_FLAG_VERIFY_IF_EXISTS, GBL_EFI_AVB_PROTOCOL_GUID_U64_0,
    GBL_EFI_AVB_PROTOCOL_GUID_U64_1, GBL_EFI_AVB_PROTOCOL_REVISION,
};
use liberror::{Error, Result};
use libgbl::gbl_avb::{Critical, Fdr, PartitionName, SpecializedPartition, Verification};

/// `GBL_EFI_AVB_PROTOCOL` implementation.
pub struct GblAvbProtocol;

versioned_protocol!(GblAvbProtocol, GBL_EFI_AVB_PROTOCOL_REVISION);

impl ProtocolInfo for GblAvbProtocol {
    type InterfaceType = GblEfiAvbProtocol;

    const GUID: EfiGuid =
        EfiGuid::from_u64s(GBL_EFI_AVB_PROTOCOL_GUID_U64_0, GBL_EFI_AVB_PROTOCOL_GUID_U64_1);

    const METRICS_TAG: Option<&'static str> = Some("gbl_avb");

    #[cfg(feature = "gbl_dev")]
    const REQUIREMENT: crate::protocol::Requirement = crate::protocol::Requirement::Optional;
}

// Protocol interface wrappers.
impl Protocol<'_, GblAvbProtocol> {
    /// Wraps `GBL_EFI_AVB_PROTOCOL.read_partition_attributes()`.
    ///
    /// The returned `ArrayVec` will contain the number of provided partitions, each with a
    /// validated, nul-terminated UTF-8 name.
    ///
    /// # Errors
    ///
    /// * `BufferTooSmall(Some(size))` - `N` is not large enough to hold all partitions.
    /// * `InvalidInput` - a returned partition name is not valid UTF-8 or contains an embedded nul
    ///   byte, or partition flags are invalid.
    /// * other - implementation reported a different error.
    ///
    /// # Panics
    ///
    /// Panics if the protocol overflowed the partition array or any of the partition name buffers.
    /// This is an API violation and likely indicates memory corruption so is not recoverable.
    pub fn read_partition_attributes<const N: usize>(
        &self,
    ) -> Result<ArrayVec<SpecializedPartition, N>> {
        // Scratch storage for the raw partition names and protocol attributes written by firmware.
        let mut name_buffers = [[0u8; PartitionName::MAX_LEN]; N];
        let mut partitions_ffi = [GblEfiAvbPartitionAttributes::default(); N];

        for (name_buffer, partition_ffi) in name_buffers.iter_mut().zip(partitions_ffi.iter_mut()) {
            partition_ffi.base_name_len = name_buffer.len();
            partition_ffi.base_name = name_buffer.as_mut_ptr();
        }

        let mut num_partitions = partitions_ffi.len();

        // SAFETY:
        // * `self.interface_ptr()` (in) points to a valid object established by `Protocol::new()`.
        // * `num_partitions` (in/out) points to a writeable usize.
        // * `partitions_ffi` (in/out) points to `num_partitions` consecutive writable
        //   `GblEfiAvbPartitionAttributes`.
        // * Each `partitions_ffi[i].base_name` points to a writable buffer of at least
        //   `partitions_ffi[i].base_name_len` bytes.
        //
        // All parameters are only borrowed for the duration of the function.
        unsafe {
            efi_call!(
                @bufsize num_partitions,
                self.interface().read_partition_attributes,
                self.interface_ptr(),
                &mut num_partitions,
                partitions_ffi.as_mut_ptr(),
            )?;
        }

        // Validate and translate the results into Rust `SpecializedPartition` objects.
        let mut partitions = ArrayVec::new();
        for (name_buffer, partition_ffi) in
            name_buffers.iter().zip(&partitions_ffi[..num_partitions])
        {
            // Slicing `name_buffer` by `base_name_len` also serves as a safety check that the
            // protocol didn't overflow the name buffer, since this will panic if `base_name_len`
            // was set past `PartitionName::MAX_LEN`.
            let name = PartitionName::try_from(&name_buffer[..partition_ffi.base_name_len])?;

            // Translate the verification bitmask.
            const VERIFY_MASK: u64 =
                GBL_EFI_AVB_PARTITION_FLAG_VERIFY | GBL_EFI_AVB_PARTITION_FLAG_VERIFY_IF_EXISTS;
            let verification = match partition_ffi.flags & VERIFY_MASK {
                0 => None,
                GBL_EFI_AVB_PARTITION_FLAG_VERIFY => Some(Verification::Required),
                GBL_EFI_AVB_PARTITION_FLAG_VERIFY_IF_EXISTS => Some(Verification::IfExists),
                VERIFY_MASK => {
                    // Providing both VERIFY and VERIFY_IF_EXISTS is an API violation.
                    efi_println!(
                        self.efi_entry,
                        "Error: '{:?}' cannot specify both VERIFY and VERIFY_IF_EXISTS",
                        name.as_cstr()
                    );
                    return Err(Error::InvalidInput);
                }
                // The compiler doesn't take bitmasks into account for `match` so it
                // still requires us to provide a catch-all arm.
                _ => unreachable!(),
            };

            // Translate the other bitflags.
            let fdr = match partition_ffi.flags & GBL_EFI_AVB_PARTITION_FLAG_FDR {
                0 => Fdr::No,
                _ => Fdr::Yes,
            };
            let critical = match partition_ffi.flags & GBL_EFI_AVB_PARTITION_FLAG_FLASH_CRITICAL {
                0 => Critical::No,
                _ => Critical::Yes,
            };

            partitions.push(SpecializedPartition { name, verification, fdr, critical });
        }

        Ok(partitions)
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.read_device_status()`.
    pub fn read_device_status(&self) -> Result<GblEfiAvbDeviceStatus> {
        let mut flags = 0;

        // SAFETY:
        // * `self.interface_ptr()` points to a valid object established by `Protocol::new()`
        // * `flags` is non-null buffer points to a `u64` available to write, must be used
        //   only within the call
        unsafe { efi_call!(self.interface().read_device_status, self.interface_ptr(), &mut flags)? }

        Ok(flags)
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.validate_vbmeta_public_key()`.
    pub fn validate_vbmeta_public_key(
        &self,
        public_key: &[u8],
        public_key_metadata: Option<&[u8]>,
    ) -> Result<GblEfiAvbKeyValidationStatus> {
        let mut validation_status = efi_types::GBL_EFI_AVB_KEY_VALIDATION_STATUS_INVALID;

        // SAFETY:
        // * `self.interface_ptr()` points to a valid object established by `Protocol::new()`
        // * `public_key` pointer is not-null and used only within the call
        // * `public_key_metadata` pointer (can be null), used only within the call
        // * `validation_status` non-null pointer available to write
        unsafe {
            efi_call!(
                self.interface().validate_vbmeta_public_key,
                self.interface_ptr(),
                public_key.len(),
                public_key.as_ptr() as *const _,
                public_key_metadata.map_or(0, |m| m.len()),
                public_key_metadata.map_or(null(), |m| m.as_ptr() as *const _),
                &mut validation_status,
            )?
        }

        Ok(validation_status as _)
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.read_rollback_index()`.
    pub fn read_rollback_index(&self, index_location: usize) -> Result<u64> {
        let mut rollback_index: u64 = 0;

        // SAFETY:
        // * `self.interface_ptr()` guarantees `self.interface_ptr()` is non-null and points to a valid
        //   object established by `Protocol::new()`.
        // * `rollback_index` is a valid pointer to a `u64` available for write.
        unsafe {
            efi_call!(
                self.interface().read_rollback_index,
                self.interface_ptr(),
                index_location,
                &mut rollback_index,
            )?
        }

        Ok(rollback_index)
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.write_rollback_index()`.
    pub fn write_rollback_index(&self, index_location: usize, rollback_index: u64) -> Result<()> {
        // SAFETY:
        // * `self.interface_ptr()` guarantees `self.interface_ptr()` is non-null and points to a valid
        //   object established by `Protocol::new()`.
        unsafe {
            efi_call!(
                self.interface().write_rollback_index,
                self.interface_ptr(),
                index_location,
                rollback_index,
            )?
        }

        Ok(())
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.read_persistent_value()`.
    pub fn read_persistent_value(&self, name: &CStr, value: &mut [u8]) -> Result<usize> {
        let mut value_buffer_size = value.len();

        let value_ptr = match value.is_empty() {
            true => core::ptr::null_mut(),
            false => value.as_mut_ptr(),
        };

        // SAFETY:
        // * `self.interface_ptr()` guarantees `self.interface_ptr()` is non-null and points to a valid
        //   object established by `Protocol::new()`.
        // * `name` is a valid pointer to a null-terminated string used only within the call.
        // * `value_buffer_size` holds a mutable reference to `usize`, used only within the call.
        // * `value_ptr` is either a valid pointer to a writable buffer or a null pointer, used only
        //   within the call
        unsafe {
            efi_call!(
                @bufsize value_buffer_size,
                self.interface().read_persistent_value,
                self.interface_ptr(),
                name.as_ptr() as _,
                &mut value_buffer_size,
                value_ptr,
            )?
        }

        Ok(value_buffer_size)
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.write_persistent_value()`.
    pub fn write_persistent_value(&self, name: &CStr, value: Option<&[u8]>) -> Result<()> {
        let (value_ptr, value_len) = match value {
            Some(v) => (v.as_ptr(), v.len()),
            None => (core::ptr::null(), 0),
        };

        // SAFETY:
        // * `self.interface_ptr()` guarantees `self.interface_ptr()` is non-null and points to a valid
        //   object established by `Protocol::new()`.
        // * `name` is a valid pointer to a null-terminated string used only within the call.
        // * `value_ptr` is a valid pointer to `value_len` sized buffer or null, used only within
        //   the call.
        unsafe {
            efi_call!(
                self.interface().write_persistent_value,
                self.interface_ptr(),
                name.as_ptr() as _,
                value_len,
                value_ptr,
            )?
        }

        Ok(())
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.handle_verification_result()`.
    pub fn handle_verification_result(
        &self,
        verification_result: &GblEfiAvbVerificationResult,
    ) -> Result<()> {
        // SAFETY:
        // * `self.interface_ptr()` points to a valid object established by `Protocol::new()`.
        // * `verification_result` pointer is not-null and used only within the call.
        unsafe {
            efi_call!(
                self.interface().handle_verification_result,
                self.interface_ptr(),
                verification_result as *const _
            )
        }
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.write_lock_state()`.
    pub fn write_lock_state(
        &self,
        lock_type: GblEfiAvbLockType,
        lock_state: GblEfiAvbLockState,
    ) -> Result<()> {
        // Safety:
        // * `self.interface_ptr()` points to a valid object established by `Protocol::new()`.
        unsafe {
            efi_call!(
                self.interface().write_lock_state,
                self.interface_ptr(),
                lock_type,
                lock_state
            )
        }
    }

    /// Wraps `GBL_EFI_AVB_PROTOCOL.FactoryDataReset()`.
    pub fn factory_data_reset(&self) -> Result<()> {
        // Safety: `self.interface_ptr()` points to a valid object established by `Protocol::new()`.
        unsafe { efi_call!(self.interface().factory_data_reset, self.interface_ptr()) }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{test::run_test_with_mock_protocol, Error};
    use efi_types::defs::{
        EfiStatus, GblEfiAvbBootColorFlags, GblEfiAvbDeviceStatus, EFI_STATUS_ACCESS_DENIED,
        EFI_STATUS_BUFFER_TOO_SMALL, EFI_STATUS_INVALID_PARAMETER, EFI_STATUS_OUT_OF_RESOURCES,
        EFI_STATUS_SUCCESS, GBL_EFI_AVB_BOOT_COLOR_RED,
    };
    use std::{
        cell::Cell,
        cmp::min,
        ptr,
        slice::{from_raw_parts, from_raw_parts_mut},
    };

    /// Test helper for `read_partition_attributes()` taking raw byte slices for partition names.
    fn read_partition_attributes_bytes_test<const N: usize>(
        names_and_flags: &[(&'static [u8], u64)],
        return_value: EfiStatus,
    ) -> Result<ArrayVec<SpecializedPartition, N>> {
        // The UEFI protocol API is just a C function pointer so can't see any local state.
        // Stash the partition information in static thread storage so we can access it there.
        thread_local! {
            static NAMES_AND_FLAGS: Cell<Vec<(&'static [u8], u64)>> = Default::default();
            static RETURN_VALUE: Cell<EfiStatus> = const { Cell::new(EFI_STATUS_SUCCESS) };
        }
        NAMES_AND_FLAGS.set(names_and_flags.to_vec());
        RETURN_VALUE.set(return_value);

        /// Mock `GBL_EFI_AVB_PROTOCOL.ReadPartitionAttributes` backend implementation.
        ///
        /// # Safety
        ///
        /// The caller must ensure that for the duration of this call:
        /// * `num_partitions` is non-null, aligned for `usize`, and valid for exclusive reads and
        ///   writes of one initialized `usize`.
        /// * `partitions` is non-null, aligned for [`GblEfiAvbPartitionAttributes`], disjoint from
        ///   `num_partitions`, and points to `*num_partitions` consecutive initialized
        ///   [`GblEfiAvbPartitionAttributes`] elements within a single live allocation
        ///   (byte length `*num_partitions * size_of::<GblEfiAvbPartitionAttributes>()` at most
        ///   `isize::MAX as usize`), valid for exclusive reads and writes.
        /// * For each element `partition` in `0..*num_partitions`, `partition.base_name` is
        ///   non-null and valid for exclusive writes of `partition.base_name_len` bytes within a
        ///   single live allocation disjoint from `num_partitions`, `partitions`, and every other
        ///   partition's `base_name` buffer.
        unsafe extern "efiapi" fn read_partition_attributes(
            _: *mut GblEfiAvbProtocol,
            num_partitions: *mut usize,
            partitions: *mut GblEfiAvbPartitionAttributes,
        ) -> EfiStatus {
            // Fetch our stashed arguments from thread-local storage.
            let names_and_flags = NAMES_AND_FLAGS.take();
            let return_value = RETURN_VALUE.replace(EFI_STATUS_SUCCESS);

            // SAFETY:
            // * Contract (`pointer::as_mut`): by this function's `# Safety` contract,
            //   `num_partitions` is non-null, aligned for `usize`, initialized, and exclusively
            //   accessible (disjoint from `partitions` and all `base_name` buffers) for the
            //   duration of this call.
            let num_partitions = unsafe { num_partitions.as_mut() }.unwrap();

            // SAFETY:
            // * Contract (`slice::from_raw_parts_mut`): by this function's `# Safety` contract,
            //   `partitions` is non-null, aligned for `GblEfiAvbPartitionAttributes`, and points to
            //   `*num_partitions` (`* size_of::<GblEfiAvbPartitionAttributes>() <= isize::MAX`)
            //   initialized, exclusively accessible elements in a single live allocation disjoint
            //   from `num_partitions` and all `base_name` buffers for the duration of this call.
            let partitions = unsafe { from_raw_parts_mut(partitions, *num_partitions) };

            for ((name_bytes, flags), partition) in
                names_and_flags.iter().zip(partitions.iter_mut())
            {
                let copy_len = min(partition.base_name_len, name_bytes.len());
                // SAFETY:
                // * Contract (`ptr::copy_nonoverlapping`): `copy_len <= name_bytes.len()` so
                //   `name_bytes.as_ptr()` (`&'static [u8]`) is valid for reads of `copy_len` bytes;
                //   by this function's `# Safety` contract `partition.base_name` is non-null,
                //   1-byte aligned, and valid for exclusive writes of `copy_len`
                //   (`<= partition.base_name_len`) bytes; and `'static` `name_bytes` cannot overlap
                //   the caller's mutable `partition.base_name` buffer.
                unsafe {
                    ptr::copy_nonoverlapping(name_bytes.as_ptr(), partition.base_name, copy_len)
                };

                // Update the length field to indicate how much we wrote.
                // If the input name was too large, this value will indicate we overflowed the name
                // buffer (even though we didn't actually).
                partition.base_name_len = name_bytes.len();

                // Copy the flags.
                partition.flags = *flags;
            }

            // Update `num_partition` to indicate how many we filled, or would have filled if there
            // was enough room.
            *num_partitions = names_and_flags.len();

            return_value
        }

        // Create the protocol struct with our test function populated.
        let c_interface = GblEfiAvbProtocol {
            read_partition_attributes: Some(read_partition_attributes),
            ..Default::default()
        };

        // Create our Rust wrapper around the test protocol and call it.
        let mut result = None;
        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            result = Some(avb_protocol.read_partition_attributes::<N>());
        });
        result.unwrap()
    }

    /// Test helper for `read_partition_attributes()`.
    ///
    /// Sets up a fake C backend for the UEFI protocol API which will populate the partition
    /// attributes, calls it using our Rust wrapper, and then returns the result.
    ///
    /// If the provided partition information cannot fit in the buffers, this function will not
    /// overflow but will update the length fields as if it had. This can be used to test that
    /// our Rust wrapper is properly panicking if it detects memory corruption.
    ///
    /// # Arguments
    ///
    /// * `names_and_flags` - the list of partition names and flags to populate.
    /// * `return_value` - the EFI status value to return from the fake C backend.
    fn read_partition_attributes_test<const N: usize>(
        names_and_flags: &[(&'static str, u64)],
        return_value: EfiStatus,
    ) -> Result<ArrayVec<SpecializedPartition, N>> {
        let bytes_and_flags: Vec<_> =
            names_and_flags.iter().map(|(name, flags)| (name.as_bytes(), *flags)).collect();
        read_partition_attributes_bytes_test(&bytes_and_flags, return_value)
    }

    #[test]
    fn read_partition_attributes_success() {
        let result = read_partition_attributes_test::<16>(
            &[
                ("no_flags", 0),
                ("verify", GBL_EFI_AVB_PARTITION_FLAG_VERIFY),
                ("verify_if_exists", GBL_EFI_AVB_PARTITION_FLAG_VERIFY_IF_EXISTS),
                ("fdr", GBL_EFI_AVB_PARTITION_FLAG_FDR),
                ("critical", GBL_EFI_AVB_PARTITION_FLAG_FLASH_CRITICAL),
            ],
            EFI_STATUS_SUCCESS,
        );

        assert_eq!(
            &result.unwrap()[..],
            [
                SpecializedPartition {
                    name: PartitionName::try_from("no_flags").unwrap(),
                    ..Default::default()
                },
                SpecializedPartition {
                    name: PartitionName::try_from("verify").unwrap(),
                    verification: Some(Verification::Required),
                    ..Default::default()
                },
                SpecializedPartition {
                    name: PartitionName::try_from("verify_if_exists").unwrap(),
                    verification: Some(Verification::IfExists),
                    ..Default::default()
                },
                SpecializedPartition {
                    name: PartitionName::try_from("fdr").unwrap(),
                    fdr: Fdr::Yes,
                    ..Default::default()
                },
                SpecializedPartition {
                    name: PartitionName::try_from("critical").unwrap(),
                    critical: Critical::Yes,
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn read_partition_attributes_multiple_flags() {
        let result = read_partition_attributes_test::<16>(
            &[
                (
                    "fdr_and_critical",
                    GBL_EFI_AVB_PARTITION_FLAG_FDR | GBL_EFI_AVB_PARTITION_FLAG_FLASH_CRITICAL,
                ),
                (
                    "verify_and_critical",
                    GBL_EFI_AVB_PARTITION_FLAG_VERIFY | GBL_EFI_AVB_PARTITION_FLAG_FLASH_CRITICAL,
                ),
            ],
            EFI_STATUS_SUCCESS,
        );

        assert_eq!(
            &result.unwrap()[..],
            [
                SpecializedPartition {
                    name: PartitionName::try_from("fdr_and_critical").unwrap(),
                    fdr: Fdr::Yes,
                    critical: Critical::Yes,
                    ..Default::default()
                },
                SpecializedPartition {
                    name: PartitionName::try_from("verify_and_critical").unwrap(),
                    verification: Some(Verification::Required),
                    critical: Critical::Yes,
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn read_partition_attributes_invalid_utf8() {
        let result =
            read_partition_attributes_bytes_test::<16>(&[(b"\xff\xfe", 0)], EFI_STATUS_SUCCESS);

        assert_eq!(result, Err(Error::InvalidInput));
    }

    #[test]
    fn read_partition_attributes_embedded_nul() {
        let result =
            read_partition_attributes_bytes_test::<16>(&[(b"boot\0extra", 0)], EFI_STATUS_SUCCESS);

        assert_eq!(result, Err(Error::InvalidInput));
    }

    #[test]
    fn read_partition_attributes_invalid_flags() {
        // Specifying both VERIFY flags is ambiguous and breaks API requirements, should error.
        let result = read_partition_attributes_test::<16>(
            &[(
                "verify_and_if_exists",
                GBL_EFI_AVB_PARTITION_FLAG_VERIFY | GBL_EFI_AVB_PARTITION_FLAG_VERIFY_IF_EXISTS,
            )],
            EFI_STATUS_SUCCESS,
        );

        assert_eq!(result, Err(Error::InvalidInput));
    }

    #[test]
    fn read_partition_attributes_buffer_too_small() {
        // Only allocate space for 2 partitions but the backend needs 3.
        let result = read_partition_attributes_test::<2>(
            &[("1", 0), ("2", 0), ("3", 0)],
            EFI_STATUS_BUFFER_TOO_SMALL,
        );

        assert_eq!(result, Err(Error::BufferTooSmall(Some(3))));
    }

    #[test]
    fn read_partition_attributes_error() {
        // Backend reports some other error.
        let result = read_partition_attributes_test::<16>(&[], EFI_STATUS_OUT_OF_RESOURCES);

        assert_eq!(result, Err(Error::OutOfResources));
    }

    #[test]
    #[should_panic]
    fn read_partition_attributes_name_buffer_overflow() {
        // Fake a buffer overflow in a partition name buffer by "writing" too long of a name but
        // returning SUCCESS.
        // This should panic since it looks like memory has been corrupted.
        let _ = read_partition_attributes_test::<16>(
            &[("this_name_is_36_characters_long_____", 0)],
            EFI_STATUS_SUCCESS,
        );
    }

    #[test]
    #[should_panic]
    fn read_partition_attributes_partitions_buffer_overflow() {
        // Fake a buffer overflow in a partitions buffer by "writing" too many partitions but
        // returning SUCCESS.
        // This should panic since it looks like memory has been corrupted.
        let _ = read_partition_attributes_test::<2>(
            &[("1", 0), ("2", 0), ("3", 0)],
            EFI_STATUS_SUCCESS,
        );
    }

    #[test]
    fn read_device_status_returns_unlocked() {
        /// Mock `GBL_EFI_AVB_PROTOCOL.ReadDeviceStatus` callback setting `UNLOCKED` status.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `flags_ptr` is non-null, aligned for
        /// [`GblEfiAvbDeviceStatus`], and valid for exclusive writes of one
        /// [`GblEfiAvbDeviceStatus`] for the duration of this call.
        unsafe extern "efiapi" fn c_return_unlocked_and_ok(
            _: *mut GblEfiAvbProtocol,
            flags_ptr: *mut GblEfiAvbDeviceStatus,
        ) -> EfiStatus {
            // SAFETY:
            // * Contract (raw pointer write `*flags_ptr`; `u64: Copy` has no drop glue):
            //   `flags_ptr` is non-null, aligned for `GblEfiAvbDeviceStatus`, and valid for
            //   exclusive writes per this function's `# Safety` contract.
            unsafe { *flags_ptr = efi_types::GBL_EFI_AVB_DEVICE_STATUS_UNLOCKED };
            EFI_STATUS_SUCCESS
        }

        let c_interface = GblEfiAvbProtocol {
            read_device_status: Some(c_return_unlocked_and_ok),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            let expected_flags = efi_types::GBL_EFI_AVB_DEVICE_STATUS_UNLOCKED;
            assert_eq!(avb_protocol.read_device_status(), Ok(expected_flags));
        });
    }

    #[test]
    fn read_device_status_error_handled() {
        // C callback implementation that returns an error.
        extern "efiapi" fn c_return_error(
            _: *mut GblEfiAvbProtocol,
            _: *mut GblEfiAvbDeviceStatus,
        ) -> EfiStatus {
            EFI_STATUS_INVALID_PARAMETER
        }

        let c_interface =
            GblEfiAvbProtocol { read_device_status: Some(c_return_error), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(avb_protocol.read_device_status(), Err(Error::InvalidInput));
        });
    }

    #[test]
    fn validate_vbmeta_public_key_status_provided() {
        const EXPECTED_PUBLIC_KEY: &[u8] = b"test_key";
        const EXPECTED_STATUS: GblEfiAvbKeyValidationStatus =
            efi_types::GBL_EFI_AVB_KEY_VALIDATION_STATUS_VALID_CUSTOM_KEY;

        /// Mock `GBL_EFI_AVB_PROTOCOL.ValidateVbmetaPublicKey` callback returning
        /// `VALID_CUSTOM_KEY`.
        ///
        /// # Safety
        ///
        /// The caller must ensure that for the duration of this call:
        /// * `public_key_ptr` is non-null and points to `public_key_len` (`<= isize::MAX as usize`)
        ///   consecutive initialized `u8` bytes within a single live allocation, valid for reads
        ///   without conflicting mutation.
        /// * `validation_status_ptr` is non-null, aligned for [`GblEfiAvbKeyValidationStatus`],
        ///   disjoint from the `public_key_ptr` buffer, and valid for exclusive writes of one
        ///   [`GblEfiAvbKeyValidationStatus`].
        unsafe extern "efiapi" fn c_return_error(
            _: *mut GblEfiAvbProtocol,
            public_key_len: usize,
            public_key_ptr: *const u8,
            _metadata_len: usize,
            _metadata_ptr: *const u8,
            validation_status_ptr: *mut GblEfiAvbKeyValidationStatus,
        ) -> EfiStatus {
            // SAFETY:
            // * Contract (`slice::from_raw_parts`): `public_key_ptr` is non-null, 1-byte aligned
            //   for `u8`, and by this function's `# Safety` contract points to `public_key_len`
            //   (`<= isize::MAX`) initialized, unmutated bytes in a single live allocation for the
            //   duration of this call.
            let public_key_buffer = unsafe { from_raw_parts(public_key_ptr, public_key_len) };

            assert_eq!(public_key_buffer, EXPECTED_PUBLIC_KEY);

            // SAFETY:
            // * Contract (raw pointer write `*validation_status_ptr`; `Copy` integer type has no
            //   drop glue): `validation_status_ptr` is non-null, aligned for
            //   `GblEfiAvbKeyValidationStatus`, and valid for exclusive writes per this function's
            //   `# Safety` contract.
            unsafe { *validation_status_ptr = EXPECTED_STATUS };

            EFI_STATUS_SUCCESS
        }

        let c_interface = GblEfiAvbProtocol {
            validate_vbmeta_public_key: Some(c_return_error),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(
                avb_protocol.validate_vbmeta_public_key(EXPECTED_PUBLIC_KEY, None),
                Ok(EXPECTED_STATUS)
            );
        });
    }

    #[test]
    fn validate_vbmeta_public_key_error_handled() {
        // C callback implementation that returns an error
        extern "efiapi" fn c_return_error(
            _: *mut GblEfiAvbProtocol,
            _public_key_len: usize,
            _public_key_ptr: *const u8,
            _metadata_len: usize,
            _metadata_ptr: *const u8,
            _validation_status_ptr: *mut GblEfiAvbKeyValidationStatus,
        ) -> EfiStatus {
            EFI_STATUS_INVALID_PARAMETER
        }

        let c_interface = GblEfiAvbProtocol {
            validate_vbmeta_public_key: Some(c_return_error),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert!(avb_protocol.validate_vbmeta_public_key(b"test_key", None).is_err());
        });
    }

    #[test]
    fn handle_verification_result_data_provided() {
        const COLOR: GblEfiAvbBootColorFlags = GBL_EFI_AVB_BOOT_COLOR_RED;

        /// Mock `GBL_EFI_AVB_PROTOCOL.HandleVerificationResult` callback checking `color_flags`.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `result` is non-null, aligned for
        /// [`GblEfiAvbVerificationResult`], and valid for reads of one initialized
        /// [`GblEfiAvbVerificationResult`] without conflicting mutation for the duration of this
        /// call.
        unsafe extern "efiapi" fn c_return_success(
            _: *mut GblEfiAvbProtocol,
            result: *const GblEfiAvbVerificationResult,
        ) -> EfiStatus {
            // SAFETY:
            // * Contract (raw pointer field read `(*result).color_flags`): by this function's
            //   `# Safety` contract, `result` is non-null, aligned for
            //   `GblEfiAvbVerificationResult`, and points to an initialized, unmutated instance
            //   whose `color_flags` (`Copy`) field is valid for reads.
            assert_eq!(unsafe { (*result).color_flags }, COLOR);
            EFI_STATUS_SUCCESS
        }

        let c_interface = GblEfiAvbProtocol {
            handle_verification_result: Some(c_return_success),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            let verification_result =
                GblEfiAvbVerificationResult { color_flags: COLOR, ..Default::default() };

            assert!(avb_protocol.handle_verification_result(&verification_result).is_ok());
        });
    }

    #[test]
    fn handle_verification_result_error() {
        // C callback implementation that returns an error.
        extern "efiapi" fn c_return_error(
            _: *mut GblEfiAvbProtocol,
            _: *const GblEfiAvbVerificationResult,
        ) -> EfiStatus {
            EFI_STATUS_INVALID_PARAMETER
        }

        let c_interface = GblEfiAvbProtocol {
            handle_verification_result: Some(c_return_error),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            let verification_result = GblEfiAvbVerificationResult::default();

            assert!(avb_protocol.handle_verification_result(&verification_result).is_err());
        });
    }

    #[test]
    fn read_rollback_index_returns_value() {
        const EXPECTED_INDEX_LOCATION: usize = 1;
        const EXPECTED_ROLLBACK_INDEX: u64 = 42;

        /// Mock `GBL_EFI_AVB_PROTOCOL.ReadRollbackIndex` callback returning
        /// `EXPECTED_ROLLBACK_INDEX`.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `rollback_index_ptr` is non-null, aligned for `u64`, and
        /// valid for exclusive writes of one `u64` for the duration of this call.
        unsafe extern "efiapi" fn c_return_value(
            _: *mut GblEfiAvbProtocol,
            index_location: usize,
            rollback_index_ptr: *mut u64,
        ) -> EfiStatus {
            assert_eq!(index_location, EXPECTED_INDEX_LOCATION);

            // SAFETY:
            // * Contract (raw pointer write `*rollback_index_ptr`; `u64: Copy` has no drop glue):
            //   `rollback_index_ptr` is non-null, aligned for `u64`, and valid for exclusive writes
            //   per this function's `# Safety` contract.
            unsafe { *rollback_index_ptr = EXPECTED_ROLLBACK_INDEX };
            EFI_STATUS_SUCCESS
        }

        let c_interface =
            GblEfiAvbProtocol { read_rollback_index: Some(c_return_value), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(
                avb_protocol.read_rollback_index(EXPECTED_INDEX_LOCATION),
                Ok(EXPECTED_ROLLBACK_INDEX)
            );
        });
    }

    #[test]
    fn read_rollback_index_error_handled() {
        // C callback implementation that returns an error.
        extern "efiapi" fn c_return_error(
            _: *mut GblEfiAvbProtocol,
            _: usize,
            _: *mut u64,
        ) -> EfiStatus {
            EFI_STATUS_INVALID_PARAMETER
        }

        let c_interface =
            GblEfiAvbProtocol { read_rollback_index: Some(c_return_error), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert!(avb_protocol.read_rollback_index(0).is_err());
        });
    }

    #[test]
    fn write_rollback_index_success() {
        const EXPECTED_INDEX_LOCATION: usize = 1;
        const EXPECTED_ROLLBACK_INDEX: u64 = 42;

        // C callback implementation that checks the passed parameters and returns success.
        extern "efiapi" fn c_return_success(
            _: *mut GblEfiAvbProtocol,
            index_location: usize,
            rollback_index: u64,
        ) -> EfiStatus {
            assert_eq!(index_location, EXPECTED_INDEX_LOCATION);
            assert_eq!(rollback_index, EXPECTED_ROLLBACK_INDEX);
            EFI_STATUS_SUCCESS
        }

        let c_interface = GblEfiAvbProtocol {
            write_rollback_index: Some(c_return_success),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert!(avb_protocol
                .write_rollback_index(EXPECTED_INDEX_LOCATION, EXPECTED_ROLLBACK_INDEX)
                .is_ok());
        });
    }

    #[test]
    fn write_rollback_index_error_handled() {
        // C callback implementation that returns an error.
        extern "efiapi" fn c_return_error(
            _: *mut GblEfiAvbProtocol,
            _: usize,
            _: u64,
        ) -> EfiStatus {
            EFI_STATUS_INVALID_PARAMETER
        }

        let c_interface =
            GblEfiAvbProtocol { write_rollback_index: Some(c_return_error), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert!(avb_protocol.write_rollback_index(0, 0).is_err());
        });
    }

    #[test]
    fn read_persistent_value_success() {
        const EXPECTED_NAME: &CStr = c"test_key";
        const EXPECTED_VALUE: &[u8] = b"test_value";

        /// Mock `GBL_EFI_AVB_PROTOCOL.ReadPersistentValue` callback writing `EXPECTED_VALUE`.
        ///
        /// # Safety
        ///
        /// The caller must ensure that for the duration of this call:
        /// * `name` is non-null and points to a NUL-terminated C string of initialized bytes within
        ///   a single live allocation (total byte length including NUL `<= isize::MAX`), valid for
        ///   reads without conflicting mutation.
        /// * `value_size` is non-null, aligned for `usize`, disjoint from `name` and `value`, and
        ///   valid for reads of one initialized `usize`.
        /// * If `*value_size > 0`, `value` is non-null and points to `*value_size`
        ///   (`<= isize::MAX as usize`) consecutive initialized `u8` bytes within a single live
        ///   allocation (disjoint from `name` and `value_size`), valid for exclusive reads and
        ///   writes.
        unsafe extern "efiapi" fn c_read_persistent_value_success(
            _: *mut GblEfiAvbProtocol,
            name: *const u8,
            value_size: *mut usize,
            value: *mut u8,
        ) -> EfiStatus {
            assert_eq!(
                // SAFETY:
                // * Contract (`CStr::from_ptr`): `name` is non-null and by this function's
                //   `# Safety` contract points to an initialized, unmutated NUL-terminated byte
                //   string within a single live allocation of `<= isize::MAX` bytes for the
                //   duration of this call.
                unsafe { CStr::from_ptr(name as _) },
                EXPECTED_NAME
            );
            assert_eq!(
                // SAFETY:
                // * Contract (`ptr::read` of `usize: Copy`): `value_size` is non-null, aligned for
                //   `usize`, and points to an initialized `usize` per this function's `# Safety`
                //   contract.
                unsafe { ptr::read(value_size) },
                EXPECTED_VALUE.len()
            );

            // SAFETY:
            // * Contract (`slice::from_raw_parts_mut`): the assertion above established
            //   `*value_size == EXPECTED_VALUE.len() > 0` (`<= isize::MAX`), so by this function's
            //   `# Safety` contract `value` is non-null, 1-byte aligned for `u8`, and points to
            //   `EXPECTED_VALUE.len()` initialized, exclusively accessible `u8` bytes in a single
            //   live allocation disjoint from `name` and `value_size` for the duration of this
            //   call.
            let value_buffer = unsafe { from_raw_parts_mut(value, EXPECTED_VALUE.len()) };
            value_buffer.copy_from_slice(EXPECTED_VALUE);

            EFI_STATUS_SUCCESS
        }

        let c_interface = GblEfiAvbProtocol {
            read_persistent_value: Some(c_read_persistent_value_success),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            let mut buffer = [0u8; EXPECTED_VALUE.len()];

            assert_eq!(
                avb_protocol.read_persistent_value(EXPECTED_NAME, &mut buffer),
                Ok(EXPECTED_VALUE.len())
            );
            assert_eq!(&buffer, EXPECTED_VALUE);
        });
    }

    #[test]
    fn read_persistent_value_buffer_too_small() {
        const EXPECTED_BUFFER_SIZE: usize = 12;

        /// Mock `GBL_EFI_AVB_PROTOCOL.ReadPersistentValue` callback reporting buffer too small.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `value_size` is non-null, aligned for `usize`, and valid for
        /// exclusive writes of one `usize` for the duration of this call.
        unsafe extern "efiapi" fn c_read_persistent_value_buffer_too_small(
            _: *mut GblEfiAvbProtocol,
            _: *const u8,
            value_size: *mut usize,
            _: *mut u8,
        ) -> EfiStatus {
            // SAFETY:
            // * Contract (`ptr::write`): `value_size` is non-null, aligned for `usize`, and valid
            //   for exclusive writes per this function's `# Safety` contract.
            unsafe { ptr::write(value_size, EXPECTED_BUFFER_SIZE) };

            EFI_STATUS_BUFFER_TOO_SMALL
        }

        let c_interface = GblEfiAvbProtocol {
            read_persistent_value: Some(c_read_persistent_value_buffer_too_small),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            let mut buffer = [0u8; 0];

            assert_eq!(
                avb_protocol.read_persistent_value(c"name", &mut buffer),
                Err(Error::BufferTooSmall(Some(EXPECTED_BUFFER_SIZE)))
            );
        });
    }

    #[test]
    fn write_persistent_value_success() {
        const EXPECTED_NAME: &CStr = c"test_key";
        const EXPECTED_VALUE: &[u8] = b"test_value";

        /// Mock `GBL_EFI_AVB_PROTOCOL.WritePersistentValue` callback verifying written bytes.
        ///
        /// # Safety
        ///
        /// The caller must ensure that for the duration of this call:
        /// * `name` is non-null and points to a NUL-terminated C string of initialized bytes within
        ///   a single live allocation (total byte length including NUL `<= isize::MAX`), valid for
        ///   reads without conflicting mutation.
        /// * If `value_size > 0`, `value` is non-null and points to `value_size`
        ///   (`<= isize::MAX as usize`) consecutive initialized `u8` bytes within a single live
        ///   allocation, valid for reads without conflicting mutation.
        unsafe extern "efiapi" fn c_write_persistent_value_success(
            _: *mut GblEfiAvbProtocol,
            name: *const u8,
            value_size: usize,
            value: *const u8,
        ) -> EfiStatus {
            assert_eq!(
                // SAFETY:
                // * Contract (`CStr::from_ptr`): `name` is non-null and by this function's
                //   `# Safety` contract points to an initialized, unmutated NUL-terminated byte
                //   string within a single live allocation of `<= isize::MAX` bytes for the
                //   duration of this call.
                unsafe { CStr::from_ptr(name as _) },
                EXPECTED_NAME
            );
            assert_eq!(value_size, EXPECTED_VALUE.len());

            // SAFETY:
            // * Contract (`slice::from_raw_parts`): the assertion above established
            //   `value_size == EXPECTED_VALUE.len() > 0` (`<= isize::MAX`), so by this function's
            //   `# Safety` contract `value` is non-null, 1-byte aligned for `u8`, and points to
            //   `value_size` initialized, unmutated bytes in a single live allocation for the
            //   duration of this call.
            let value_buffer = unsafe { from_raw_parts(value, value_size) };
            assert_eq!(value_buffer, EXPECTED_VALUE);

            EFI_STATUS_SUCCESS
        }

        let c_interface = GblEfiAvbProtocol {
            write_persistent_value: Some(c_write_persistent_value_success),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(
                avb_protocol.write_persistent_value(EXPECTED_NAME, Some(EXPECTED_VALUE)),
                Ok(())
            );
        });
    }

    #[test]
    fn write_persistent_value_delete() {
        const EXPECTED_NAME: &CStr = c"test_key";

        /// Mock `GBL_EFI_AVB_PROTOCOL.WritePersistentValue` callback verifying deletion (`NULL`).
        ///
        /// # Safety
        ///
        /// The caller must ensure that `name` is non-null and points to a NUL-terminated C string
        /// of initialized bytes within a single live allocation (total byte length including NUL
        /// `<= isize::MAX`), valid for reads without conflicting mutation for the duration of this
        /// call.
        unsafe extern "efiapi" fn c_write_persistent_value_delete(
            _: *mut GblEfiAvbProtocol,
            name: *const u8,
            value_size: usize,
            value: *const u8,
        ) -> EfiStatus {
            assert_eq!(
                // SAFETY:
                // * Contract (`CStr::from_ptr`): `name` is non-null and by this function's
                //   `# Safety` contract points to an initialized, unmutated NUL-terminated byte
                //   string within a single live allocation of `<= isize::MAX` bytes for the
                //   duration of this call.
                unsafe { CStr::from_ptr(name as _) },
                EXPECTED_NAME
            );
            assert!(value.is_null());
            assert_eq!(value_size, 0);

            EFI_STATUS_SUCCESS
        }

        let c_interface = GblEfiAvbProtocol {
            write_persistent_value: Some(c_write_persistent_value_delete),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(avb_protocol.write_persistent_value(EXPECTED_NAME, None), Ok(()));
        });
    }

    #[test]
    fn write_persistent_value_error_handled() {
        const EXPECTED_NAME: &CStr = c"test_key";
        const EXPECTED_VALUE: &[u8] = b"test_value";

        /// Mock `GBL_EFI_AVB_PROTOCOL.WritePersistentValue` callback returning an error.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `name` is non-null and points to a NUL-terminated C string
        /// of initialized bytes within a single live allocation (total byte length including NUL
        /// `<= isize::MAX`), valid for reads without conflicting mutation for the duration of this
        /// call.
        unsafe extern "efiapi" fn c_write_persistent_value_error(
            _: *mut GblEfiAvbProtocol,
            name: *const u8,
            _: usize,
            _: *const u8,
        ) -> EfiStatus {
            assert_eq!(
                // SAFETY:
                // * Contract (`CStr::from_ptr`): `name` is non-null and by this function's
                //   `# Safety` contract points to an initialized, unmutated NUL-terminated byte
                //   string within a single live allocation of `<= isize::MAX` bytes for the
                //   duration of this call.
                unsafe { CStr::from_ptr(name as _) },
                EXPECTED_NAME
            );

            EFI_STATUS_INVALID_PARAMETER
        }

        let c_interface = GblEfiAvbProtocol {
            write_persistent_value: Some(c_write_persistent_value_error),
            ..Default::default()
        };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(
                avb_protocol.write_persistent_value(EXPECTED_NAME, Some(EXPECTED_VALUE)),
                Err(Error::InvalidInput),
            );
        });
    }

    #[test]
    fn factory_data_reset_success() {
        // C callback implementation that returns success.
        extern "efiapi" fn c_return_success(_: *mut GblEfiAvbProtocol) -> EfiStatus {
            EFI_STATUS_SUCCESS
        }

        let c_interface =
            GblEfiAvbProtocol { factory_data_reset: Some(c_return_success), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(avb_protocol.factory_data_reset(), Ok(()));
        });
    }

    #[test]
    fn factory_data_reset_error() {
        // C callback implementation that returns an error.
        extern "efiapi" fn c_return_error(_: *mut GblEfiAvbProtocol) -> EfiStatus {
            EFI_STATUS_ACCESS_DENIED
        }

        let c_interface =
            GblEfiAvbProtocol { factory_data_reset: Some(c_return_error), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |avb_protocol| {
            assert_eq!(avb_protocol.factory_data_reset(), Err(Error::AccessDenied));
        });
    }
}
