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

//! Rust wrapper for `EFI_DT_FIXUP_PROTOCOL`.

use crate::efi_call;
use crate::{
    protocol::{Protocol, ProtocolInfo, Requirement},
    versioned_protocol,
};
use efi_types::{
    EfiDtFixupProtocol, EfiGuid, EFI_DT_FIXUP_PROTOCOL_GUID_U64_0,
    EFI_DT_FIXUP_PROTOCOL_GUID_U64_1, EFI_DT_FIXUP_PROTOCOL_REVISION,
};
use liberror::Result;

/// `EFI_DT_FIXUP_PROTOCOL` implementation.
pub struct DtFixupProtocol;

impl ProtocolInfo for DtFixupProtocol {
    type InterfaceType = EfiDtFixupProtocol;

    const GUID: EfiGuid =
        EfiGuid::from_u64s(EFI_DT_FIXUP_PROTOCOL_GUID_U64_0, EFI_DT_FIXUP_PROTOCOL_GUID_U64_1);

    const REQUIREMENT: Requirement = Requirement::Optional;
}

versioned_protocol!(DtFixupProtocol, EFI_DT_FIXUP_PROTOCOL_REVISION);

// Protocol interface wrappers.
impl Protocol<'_, DtFixupProtocol> {
    /// Wraps `EFI_DT_FIXUP_PROTOCOL.fixup()`.
    pub fn fixup(&self, device_tree: &mut [u8]) -> Result<()> {
        let mut buffer_size = device_tree.len();

        // SAFETY:
        // * `self.interface_ptr()` points to a valid object established by `Protocol::new()`.
        //   It is an input parameter and is not retained after the call.
        // * `device_tree` is non-null buffer available for write, used only within the call.
        // * `buffer_size` is non-null usize buffer available for write, used only within the call.
        unsafe {
            efi_call!(
                @bufsize buffer_size,
                self.interface().fixup,
                self.interface_ptr(),
                device_tree.as_mut_ptr() as _,
                &mut buffer_size
            )?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use crate::test::run_test_with_mock_protocol;
    use efi_types::{EfiStatus, EFI_STATUS_BUFFER_TOO_SMALL, EFI_STATUS_SUCCESS};
    use liberror::Error;
    use std::{ffi::c_void, slice};

    #[test]
    fn fixup_device_tree_updated() {
        // Don't check actual FDT content for simplicity.
        const DEVICE_TREE_BUFFER: &[u8] = b"this_is_device_tree";
        const UPDATED_DEVICE_TREE_BUFFER: &[u8] = b"this_is_device_trie";

        /// Mock `EFI_DT_FIXUP_PROTOCOL.Fixup` callback that rewrites the FDT in place.
        ///
        /// # Safety
        ///
        /// The caller must ensure that for the duration of this call:
        /// * `buffer_size` is non-null, aligned for `usize`, and valid for reads of an initialized
        ///   `usize` (`*buffer_size <= isize::MAX as usize`) without conflicting writes.
        /// * `device_tree` is non-null and points to `*buffer_size` consecutive initialized `u8`
        ///   bytes within a single live allocation (disjoint from `buffer_size`), valid for
        ///   exclusive reads and writes with no aliasing references.
        unsafe extern "efiapi" fn c_modify(
            _: *mut EfiDtFixupProtocol,
            device_tree: *mut c_void,
            buffer_size: *mut usize,
        ) -> EfiStatus {
            // SAFETY:
            // * Contract (raw pointer read `*buffer_size`): `buffer_size` is non-null, aligned for
            //   `usize`, and points to an initialized `usize` per this function's `# Safety`
            //   contract.
            let len = unsafe { *buffer_size };
            // SAFETY:
            // * Contract (`slice::from_raw_parts_mut`): `device_tree` is non-null, 1-byte aligned
            //   for `u8`, and by this function's `# Safety` contract points to `len`
            //   (`<= isize::MAX`) initialized, exclusively accessible `u8` bytes within a single
            //   live allocation for the duration of this call.
            let fdt_buffer = unsafe { slice::from_raw_parts_mut(device_tree.cast::<u8>(), len) };
            assert_eq!(fdt_buffer, DEVICE_TREE_BUFFER);

            fdt_buffer.copy_from_slice(UPDATED_DEVICE_TREE_BUFFER);

            EFI_STATUS_SUCCESS
        }

        let c_interface = EfiDtFixupProtocol { fixup: Some(c_modify), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |dt_fixup_protocol| {
            let mut fdt_buffer: Vec<u8> = DEVICE_TREE_BUFFER.to_vec();

            assert!(dt_fixup_protocol.fixup(&mut fdt_buffer[..]).is_ok());
            assert_eq!(&fdt_buffer[..], UPDATED_DEVICE_TREE_BUFFER);
        });
    }

    #[test]
    fn fixup_device_tree_fixup_buffer_too_small() {
        const EXPECTED_REQUESTED_FIXUP_SIZE: usize = 256;

        /// Mock `EFI_DT_FIXUP_PROTOCOL.Fixup` callback that reports `EFI_BUFFER_TOO_SMALL`.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `buffer_size` is non-null, aligned for `usize`, and valid
        /// for exclusive writes of one `usize` for the duration of this call.
        unsafe extern "efiapi" fn c_error(
            _: *mut EfiDtFixupProtocol,
            _: *mut c_void,
            buffer_size: *mut usize,
        ) -> EfiStatus {
            // SAFETY:
            // * Contract (raw pointer write `*buffer_size`; `usize: Copy` has no drop glue):
            //   `buffer_size` is non-null, aligned for `usize`, and valid for exclusive writes per
            //   this function's `# Safety` contract.
            unsafe {
                *buffer_size = EXPECTED_REQUESTED_FIXUP_SIZE;
            }
            EFI_STATUS_BUFFER_TOO_SMALL
        }

        let c_interface = EfiDtFixupProtocol { fixup: Some(c_error), ..Default::default() };

        run_test_with_mock_protocol(c_interface, |dt_fixup_protocol| {
            let mut fdt_buffer = [0u8; 128];

            assert_eq!(
                dt_fixup_protocol.fixup(&mut fdt_buffer[..]),
                Err(Error::BufferTooSmall(Some(EXPECTED_REQUESTED_FIXUP_SIZE))),
            );
        });
    }
}
