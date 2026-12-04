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

//! Rust trait for
//! [`GBL_EFI_AVF_PROTOCOL`](https://android.googlesource.com/platform/bootable/libbootloader/+/refs/heads/gbl-mainline/gbl/docs/gbl_efi_avf_protocol.md).

use core::mem::MaybeUninit;
use libutils::zero_init_slice;

use crate::{
    defs::{EfiGuid, EfiStatus, GblEfiAvfProtocol},
    protocol::{check_required_params, slice_from_raw_parts_mut, BridgeToRust, Provider},
    status::{EfiError, EfiResult},
    Identified,
};

/// Protocol Rust API for `GBL_EFI_AVF_PROTOCOL`.
#[cfg_attr(feature = "mocks", mockall::automock)]
pub trait GblEfiAvf {
    /// Returns the protocol revision that the implementation is providing.
    fn revision(&self) -> u64;

    /// Implementation of `GBL_EFI_AVF_PROTOCOL.ReadVendorDiceHandover`.
    ///
    /// # Returns
    ///
    /// * `Ok(size)` - the number of bytes written into `buffer`.
    /// * `Err(EfiError::BufferTooSmall(required))` - `buffer` is too small; `required` is the
    ///   size needed to hold the handover.
    fn read_vendor_dice_handover(&self, buffer: &mut [u8]) -> EfiResult<usize>;

    /// Implementation of `GBL_EFI_AVF_PROTOCOL.ReadSecretKeeperPublicKey`.
    ///
    /// # Returns
    ///
    /// * `Ok(size)` - the number of bytes written into `buffer`.
    /// * `Err(EfiError::BufferTooSmall(required))` - `buffer` is too small; `required` is the
    ///   size needed to hold the key.
    /// * `Err(EfiError::Unsupported)` - this firmware provides no Secretkeeper public key. GBL
    ///   omits the corresponding device tree property in that case. Do not report this by
    ///   returning `Ok(0)`, which GBL reads as a present-but-empty key.
    fn read_secretkeeper_public_key(&self, buffer: &mut [u8]) -> EfiResult<usize>;
}

impl Identified for GblEfiAvfProtocol {
    const GUID: EfiGuid = EfiGuid::from_u64s(
        crate::defs::GBL_EFI_AVF_PROTOCOL_GUID_U64_0,
        crate::defs::GBL_EFI_AVF_PROTOCOL_GUID_U64_1,
    );
}

// SAFETY: `GblEfiAvfProtocol` holds only a `u64` revision and static function pointers (no
// borrowed data pointers), and both wrapper functions adhere to the `GBL_EFI_AVF_PROTOCOL` spec.
unsafe impl<R: GblEfiAvf> BridgeToRust<R> for GblEfiAvfProtocol {
    unsafe fn create_bridge(rust_impl: &R) -> Self {
        Self {
            revision: rust_impl.revision(),
            read_vendor_dice_handover: Some(Provider::<_, R>::read_vendor_dice_handover),
            read_secretkeeper_public_key: Some(Provider::<_, R>::read_secretkeeper_public_key),
        }
    }
}

impl<R: GblEfiAvf> Provider<'_, GblEfiAvfProtocol, R> {
    /// Implementation of `GBL_EFI_AVF_PROTOCOL.ReadVendorDiceHandover`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// * `interface` is a pointer from [`Self::to_ptr`] for a live, pinned `Self` that outlives the
    ///   call, invoked within the protocol's TPL/concurrency rules.
    /// * If `handover_size` is non-null and aligned, it is exclusively valid for reads and writes
    ///   of an initialized `usize` for the call, disjoint from `interface`.
    /// * If `handover_size` is valid with `*handover_size > 0` and `handover` is non-null,
    ///   `handover` is exclusively valid for reads and writes of `*handover_size` (possibly
    ///   uninitialized) bytes for the call, disjoint from `handover_size` and `interface`.
    ///
    /// On return, if a non-empty, non-null `handover` buffer was provided, all `*handover_size`
    /// input bytes are initialized.
    unsafe extern "efiapi" fn read_vendor_dice_handover(
        interface: *mut GblEfiAvfProtocol,
        handover_size: *mut usize,
        handover: *mut u8,
    ) -> EfiStatus {
        // SAFETY: By `# Safety`, `interface` is a valid `Self::to_ptr` pointer for this call and
        // obeys the protocol's TPL/concurrency rules.
        let rust_impl = unsafe { Self::to_rust(interface) };
        (|| {
            check_required_params(&[&handover_size])?;
            // SAFETY: `handover_size` is non-null and aligned (checked above) and, by `# Safety`,
            // exclusively valid for reads and writes of an initialized `usize` for this call.
            let size = unsafe { &mut *handover_size };
            // SAFETY: `slice_from_raw_parts_mut` ignores `handover` when `*size == 0` and rejects
            // null otherwise. When non-empty and non-null, by `# Safety`, `handover` is exclusively
            // valid for reads and writes of `*size` bytes for this call, disjoint from `size` and
            // `interface`; `MaybeUninit<u8>` requires no initialization or alignment > 1.
            let uninit_buf =
                unsafe { slice_from_raw_parts_mut(handover.cast::<MaybeUninit<u8>>(), *size)? };
            let buf = zero_init_slice(uninit_buf);
            match rust_impl.read_vendor_dice_handover(buf) {
                rep @ Ok(used) | rep @ Err(EfiError::BufferTooSmall(used)) => {
                    *size = used;
                    rep
                }
                v => v,
            }
        })()
        .into()
    }

    /// Implementation of `GBL_EFI_AVF_PROTOCOL.ReadSecretKeeperPublicKey`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// * `interface` is a pointer from [`Self::to_ptr`] for a live, pinned `Self` that outlives the
    ///   call, invoked within the protocol's TPL/concurrency rules.
    /// * If `key_size` is non-null and aligned, it is exclusively valid for reads and writes of an
    ///   initialized `usize` for the call, disjoint from `interface`.
    /// * If `key_size` is valid with `*key_size > 0` and `key` is non-null, `key` is exclusively
    ///   valid for reads and writes of `*key_size` (possibly uninitialized) bytes for the call,
    ///   disjoint from `key_size` and `interface`.
    ///
    /// On return, if a non-empty, non-null `key` buffer was provided, all `*key_size` input bytes
    /// are initialized.
    unsafe extern "efiapi" fn read_secretkeeper_public_key(
        interface: *mut GblEfiAvfProtocol,
        key_size: *mut usize,
        key: *mut u8,
    ) -> EfiStatus {
        // SAFETY: By `# Safety`, `interface` is a valid `Self::to_ptr` pointer for this call and
        // obeys the protocol's TPL/concurrency rules.
        let rust_impl = unsafe { Self::to_rust(interface) };
        (|| {
            check_required_params(&[&key_size])?;
            // SAFETY: `key_size` is non-null and aligned (checked above) and, by `# Safety`,
            // exclusively valid for reads and writes of an initialized `usize` for this call.
            let size = unsafe { &mut *key_size };
            // SAFETY: `slice_from_raw_parts_mut` ignores `key` when `*size == 0` and rejects null
            // otherwise. When non-empty and non-null, by `# Safety`, `key` is exclusively valid
            // for reads and writes of `*size` bytes for this call, disjoint from `size` and
            // `interface`; `MaybeUninit<u8>` requires no initialization or alignment > 1.
            let uninit_buf =
                unsafe { slice_from_raw_parts_mut(key.cast::<MaybeUninit<u8>>(), *size)? };
            let buf = zero_init_slice(uninit_buf);
            match rust_impl.read_secretkeeper_public_key(buf) {
                rep @ Ok(used) | rep @ Err(EfiError::BufferTooSmall(used)) => {
                    *size = used;
                    rep
                }
                v => v,
            }
        })()
        .into()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        defs::{
            EFI_STATUS_BUFFER_TOO_SMALL, EFI_STATUS_INVALID_PARAMETER, EFI_STATUS_SUCCESS,
            EFI_STATUS_UNSUPPORTED,
        },
        protocol::test::buffer_range,
    };
    use core::{
        pin::{pin, Pin},
        ptr::{null_mut, without_provenance_mut},
    };
    use itertools::iproduct;

    const TEST_REVISION: u64 = 0x1234_5678;

    fn create_mock() -> MockGblEfiAvf {
        let mut mock = MockGblEfiAvf::new();
        mock.expect_revision().return_const(TEST_REVISION);
        mock
    }

    /// Returns the provider's raw `GblEfiAvfProtocol` pointer and a by-value copy of its protocol
    /// table so callers can invoke the shims without keeping `&GblEfiAvfProtocol` live.
    ///
    /// # Safety-usable invariant
    ///
    /// The returned pointer is from [`Provider::to_ptr`] with full `Provider` provenance and
    /// remains valid while `provider` stays live and pinned; the returned table holds `Provider`'s
    /// shims for `R`.
    fn protocol_ptr_and_table<R: GblEfiAvf>(
        provider: Pin<&Provider<'_, GblEfiAvfProtocol, R>>,
    ) -> (*mut GblEfiAvfProtocol, GblEfiAvfProtocol) {
        let ptr = provider.to_ptr().as_ptr();
        // SAFETY: `ptr` is from `Provider::to_ptr` on a live pinned `Provider`, so it is valid for
        // reads of an initialized `GblEfiAvfProtocol` (`Copy`) with no concurrent mutation.
        let table = unsafe { ptr.read() };
        (ptr, table)
    }

    #[test]
    fn register() {
        let mock = create_mock();
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (_, table) = protocol_ptr_and_table(provider.as_ref());

        assert_eq!(table.revision, TEST_REVISION);
    }

    #[test]
    fn null_or_misaligned_size_invalid_parameter() {
        let mock = create_mock();
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (interface, table) = protocol_ptr_and_table(provider.as_ref());
        let mut backing = [0usize; 2];
        let unaligned_in_buf = backing.as_mut_ptr().wrapping_byte_add(1);
        assert!(!unaligned_in_buf.is_aligned());

        for (read_fn, bad_size) in iproduct!(
            [table.read_vendor_dice_handover.unwrap(), table.read_secretkeeper_public_key.unwrap(),],
            [null_mut(), without_provenance_mut::<usize>(1), unaligned_in_buf],
        ) {
            // SAFETY: `interface` is from `Provider::to_ptr` for the live pinned `provider` (per
            // `protocol_ptr_and_table`); `bad_size` is null or misaligned, so `read_fn` rejects it
            // before dereferencing `bad_size` or `null_mut()`.
            let status = unsafe { read_fn(interface, bad_size, null_mut()) };
            assert_eq!(status, EFI_STATUS_INVALID_PARAMETER);
        }
    }

    #[test]
    fn read_vendor_dice_handover_zero_len_buffer_too_small() {
        let mut mock = create_mock();
        mock.expect_read_vendor_dice_handover().returning(|buf| {
            assert!(buf.is_empty(), "expected empty slice for zero-size query");
            Err(EfiError::BufferTooSmall(64))
        });
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (interface, table) = protocol_ptr_and_table(provider.as_ref());
        let read_fn = table.read_vendor_dice_handover.unwrap();
        let mut size = 0;

        // SAFETY: `interface` is from `Provider::to_ptr` for the live pinned `provider` (per
        // `protocol_ptr_and_table`); `&mut size` is a disjoint local `usize` (`0`), so null is
        // allowed.
        let status = unsafe { read_fn(interface, &mut size, null_mut()) };

        assert_eq!(status, EFI_STATUS_BUFFER_TOO_SMALL);
        assert_eq!(size, 64);
    }

    #[test]
    fn read_secretkeeper_public_key_zero_len_buffer_too_small() {
        let mut mock = create_mock();
        mock.expect_read_secretkeeper_public_key().returning(|buf| {
            assert!(buf.is_empty(), "expected empty slice for zero-size query");
            Err(EfiError::BufferTooSmall(96))
        });
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (interface, table) = protocol_ptr_and_table(provider.as_ref());
        let read_fn = table.read_secretkeeper_public_key.unwrap();
        let mut size = 0;

        // SAFETY: `interface` is from `Provider::to_ptr` for the live pinned `provider` (per
        // `protocol_ptr_and_table`); `&mut size` is a disjoint local `usize` (`0`), so null is
        // allowed.
        let status = unsafe { read_fn(interface, &mut size, null_mut()) };

        assert_eq!(status, EFI_STATUS_BUFFER_TOO_SMALL);
        assert_eq!(size, 96);
    }

    #[test]
    fn nonzero_size_null_buffer_invalid_parameter() {
        let mock = create_mock();
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (interface, table) = protocol_ptr_and_table(provider.as_ref());

        for read_fn in
            [table.read_vendor_dice_handover.unwrap(), table.read_secretkeeper_public_key.unwrap()]
        {
            let mut size = 16;
            // SAFETY: `interface` is from `Provider::to_ptr` for the live pinned `provider` (per
            // `protocol_ptr_and_table`); `&mut size` is a disjoint local `usize`, and a null buffer
            // is rejected before dereference.
            let status = unsafe { read_fn(interface, &mut size, null_mut()) };
            assert_eq!(status, EFI_STATUS_INVALID_PARAMETER);
            assert_eq!(size, 16);
        }
    }

    #[test]
    fn read_vendor_dice_handover_uninit_buffer_success() {
        const HANDOVER: &[u8] = b"dice-handover";
        let mut buffer = [MaybeUninit::<u8>::uninit(); 32];
        let expected_range = buffer_range(&buffer);

        let mut mock = create_mock();
        mock.expect_read_vendor_dice_handover().returning(move |buf| {
            assert_eq!(buffer_range(buf), expected_range);
            // Reading `buf` must be sound even though the caller passed uninitialized storage.
            assert!(buf.iter().all(|&b| b == 0));
            buf[..HANDOVER.len()].copy_from_slice(HANDOVER);
            Ok(HANDOVER.len())
        });
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (interface, table) = protocol_ptr_and_table(provider.as_ref());
        let read_fn = table.read_vendor_dice_handover.unwrap();
        let mut size = buffer.len();

        // SAFETY: `interface` is from `Provider::to_ptr` for the live pinned `provider` (per
        // `protocol_ptr_and_table`); `size` and `buffer` are valid, disjoint locals for this call
        // (`buffer` has `size` uninitialized bytes).
        let status = unsafe { read_fn(interface, &mut size, buffer.as_mut_ptr().cast::<u8>()) };

        assert_eq!(status, EFI_STATUS_SUCCESS);
        assert_eq!(size, HANDOVER.len());
        // SAFETY: By `read_vendor_dice_handover`'s postcondition, all input bytes of `buffer` are
        // initialized on return, and `size == HANDOVER.len() <= buffer.len()`.
        let written = unsafe { buffer[..size].assume_init_ref() };
        assert_eq!(written, HANDOVER);
    }

    #[test]
    fn read_secretkeeper_public_key_uninit_buffer_success() {
        const PUBLIC_KEY: &[u8] = b"secretkeeper-key";
        let mut buffer = [MaybeUninit::<u8>::uninit(); 32];
        let expected_range = buffer_range(&buffer);

        let mut mock = create_mock();
        mock.expect_read_secretkeeper_public_key().returning(move |buf| {
            assert_eq!(buffer_range(buf), expected_range);
            // Reading `buf` must be sound even though the caller passed uninitialized storage.
            assert!(buf.iter().all(|&b| b == 0));
            buf[..PUBLIC_KEY.len()].copy_from_slice(PUBLIC_KEY);
            Ok(PUBLIC_KEY.len())
        });
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (interface, table) = protocol_ptr_and_table(provider.as_ref());
        let read_fn = table.read_secretkeeper_public_key.unwrap();
        let mut size = buffer.len();

        // SAFETY: `interface` is from `Provider::to_ptr` for the live pinned `provider` (per
        // `protocol_ptr_and_table`); `size` and `buffer` are valid, disjoint locals for this call
        // (`buffer` has `size` uninitialized bytes).
        let status = unsafe { read_fn(interface, &mut size, buffer.as_mut_ptr().cast::<u8>()) };

        assert_eq!(status, EFI_STATUS_SUCCESS);
        assert_eq!(size, PUBLIC_KEY.len());
        // SAFETY: By `read_secretkeeper_public_key`'s postcondition, all input bytes of `buffer`
        // are initialized on return, and `size == PUBLIC_KEY.len() <= buffer.len()`.
        let written = unsafe { buffer[..size].assume_init_ref() };
        assert_eq!(written, PUBLIC_KEY);
    }

    #[test]
    fn read_secretkeeper_public_key_unsupported() {
        let mut mock = create_mock();
        mock.expect_read_secretkeeper_public_key().returning(|_| Err(EfiError::Unsupported));
        let provider = pin!(Provider::<GblEfiAvfProtocol, _>::new(&mock));
        let (interface, table) = protocol_ptr_and_table(provider.as_ref());
        let read_fn = table.read_secretkeeper_public_key.unwrap();
        let mut buffer = [MaybeUninit::<u8>::uninit(); 16];
        let mut size = buffer.len();

        // SAFETY: `interface` is from `Provider::to_ptr` for the live pinned `provider` (per
        // `protocol_ptr_and_table`); `size` and `buffer` are valid, disjoint locals for this call
        // (`buffer` has `size` uninitialized bytes).
        let status = unsafe { read_fn(interface, &mut size, buffer.as_mut_ptr().cast::<u8>()) };

        assert_eq!(status, EFI_STATUS_UNSUPPORTED);
        assert_eq!(size, buffer.len());
    }
}
