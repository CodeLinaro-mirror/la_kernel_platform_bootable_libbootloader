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
//! [`GBL_EFI_FASTBOOT_PROTOCOL`](https://android.googlesource.com/platform/bootable/libbootloader/+/refs/heads/gbl-mainline/gbl/docs/gbl_efi_fastboot_protocol.md).

use alloc::vec::Vec;
use core::{
    ffi::{c_void, CStr},
    ptr::NonNull,
};

use crate::{
    defs::{
        EfiGuid, EfiStatus, FastbootMessageSender, GblEfiFastbootCommandExecResult,
        GblEfiFastbootMessageType, GblEfiFastbootProtocol, GetVarAllCallback,
        GBL_EFI_FASTBOOT_SERIAL_NUMBER_MAX_LEN_UTF8,
    },
    protocol::{
        check_required_params, slice_from_raw_parts, slice_from_raw_parts_mut, BridgeToRust,
        Provider,
    },
    status::{EfiError, EfiResult},
    Identified,
};

/// Protocol Rust API for `GBL_EFI_FASTBOOT_PROTOCOL`.
pub trait GblEfiFastboot {
    /// Returns the protocol revision that the implementation is providing.
    fn revision(&self) -> u64;

    /// Returns the serial number.
    fn serial_number(&self) -> EfiResult<&str>;

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetVar`.
    fn get_var<'a>(
        &self,
        args: impl Iterator<Item = &'a str>,
        buffer: &mut [u8],
    ) -> EfiResult<usize>;

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetVarAll`.
    fn get_var_all(&self, cb: &mut dyn FnMut(&[&CStr], &CStr) -> EfiResult<()>) -> EfiResult<()>;

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetStaged`.
    fn get_staged(&self, buffer: &mut [u8]) -> EfiResult<(usize, usize)>;

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.CommandExec`.
    fn command_exec<'a>(
        &self,
        args: impl Iterator<Item = &'a str>,
        download_buffer: &mut [u8],
        download_buffer_used: usize,
        sender: &mut dyn FnMut(GblEfiFastbootMessageType, &str) -> EfiResult<()>,
    ) -> EfiResult<GblEfiFastbootCommandExecResult>;

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetPartitionType`.
    fn get_partition_type(&self, part_name: &CStr, part_type: &mut [u8]) -> EfiResult<usize>;
}

impl Identified for GblEfiFastbootProtocol {
    const GUID: EfiGuid = EfiGuid::from_u64s(
        crate::defs::GBL_EFI_FASTBOOT_PROTOCOL_GUID_U64_0,
        crate::defs::GBL_EFI_FASTBOOT_PROTOCOL_GUID_U64_1,
    );
}

// SAFETY:
// * our wrapper functions adhere to the protocol spec
unsafe impl<R: GblEfiFastboot> BridgeToRust<R> for GblEfiFastbootProtocol {
    unsafe fn create_bridge(rust_impl: &R) -> Self {
        let mut serial_number = [0; GBL_EFI_FASTBOOT_SERIAL_NUMBER_MAX_LEN_UTF8 as usize];
        if let Ok(sn) = rust_impl.serial_number() {
            let sn_bytes = sn.as_bytes();
            let len = sn_bytes.len().min(serial_number.len() - 1);
            serial_number[..len].copy_from_slice(&sn_bytes[..len]);
        }
        Self {
            revision: rust_impl.revision(),
            serial_number,
            get_var: Some(Provider::<_, R>::get_var),
            get_var_all: Some(Provider::<_, R>::get_var_all),
            get_staged: Some(Provider::<_, R>::get_staged),
            command_exec: Some(Provider::<_, R>::command_exec),
            get_partition_type: Some(Provider::<_, R>::get_partition_type),
        }
    }
}

impl<R: GblEfiFastboot> Provider<'_, GblEfiFastbootProtocol, R> {
    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetVar`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    /// * `interface` is a pointer from [`Self::to_ptr`] for a live, pinned `Self` that outlives
    ///   the call, invoked within the protocol's TPL/concurrency rules.
    /// * If `num_args > 0` and `args` is non-null and aligned, `args` is valid for reads of
    ///   `num_args` initialized pointers for the call, and each non-null entry points to a valid
    ///   NUL-terminated C string valid for reads for the call.
    /// * If `buffer_size` is non-null, it is aligned and exclusively valid for reads and writes of
    ///   an initialized `usize` for the call, disjoint from `interface`, `args` (and its strings),
    ///   and `buffer`.
    /// * If `buffer_size` is valid with `*buffer_size > 0` and `buffer` is non-null, `buffer` is
    ///   exclusively valid for reads and writes of `*buffer_size` initialized bytes for the call,
    ///   disjoint from `interface`, `buffer_size`, and `args` (and its strings).
    unsafe extern "efiapi" fn get_var(
        interface: *mut GblEfiFastbootProtocol,
        num_args: usize,
        args: *const *const u8,
        buffer_size: *mut usize,
        buffer: *mut u8,
    ) -> EfiStatus {
        // SAFETY: By `# Safety`, `interface` is a valid `Self::to_ptr` pointer for this call and
        // obeys the protocol's TPL/concurrency rules.
        let rust_impl = unsafe { Self::to_rust(interface) };
        (|| {
            // SAFETY: `buffer_size.as_mut()` checks non-null and `slice_from_raw_parts_mut` ignores
            // `buffer` when `*out_size == 0` and checks non-null otherwise (`u8` align is 1). By
            // `# Safety`, `buffer_size` is aligned and both are exclusively valid for reads and
            // writes of initialized values for this call, mutually disjoint and disjoint from
            // `interface` and `args` (and its strings).
            let (buffer, out_size) = unsafe {
                let out_size = buffer_size.as_mut().ok_or(EfiError::InvalidParameter)?;
                (slice_from_raw_parts_mut(buffer, *out_size)?, out_size)
            };
            // SAFETY: `slice_from_raw_parts` ignores `args` when `num_args == 0` and checks
            // non-null and alignment otherwise; each entry is checked non-null before
            // `CStr::from_ptr`. By `# Safety`, `args` and each non-null C string are valid for
            // reads for this call.
            let args = unsafe {
                let ptrs = slice_from_raw_parts(args, num_args)?
                    .iter()
                    .map(|&v| NonNull::new(v as *mut _));
                if ptrs.clone().any(|v| v.is_none()) {
                    return Err(EfiError::InvalidParameter);
                }
                ptrs.map(|v| CStr::from_ptr(v.unwrap().as_ptr()).to_str().unwrap())
            };

            match rust_impl.get_var(args, buffer) {
                rep @ Ok(size) | rep @ Err(EfiError::BufferTooSmall(size)) => {
                    *out_size = size;
                    rep
                }
                v => v,
            }
        })()
        .into()
    }

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetVarAll`.
    ///
    /// # Safety
    ///
    /// * Caller must guarantee that `interface` is a valid pointer to a
    ///   `GblEfiFastbootProtocol` struct inside a `Self` struct.
    /// * Caller must guarantee that `cb` is a valid callback function pointer and `context`
    ///   is a valid context data pointer for the callback.
    unsafe extern "efiapi" fn get_var_all(
        interface: *mut GblEfiFastbootProtocol,
        context: *mut c_void,
        cb: GetVarAllCallback,
    ) -> EfiStatus {
        // SAFETY: By safety contract, `interface` is a valid pointer to a
        // `GblEfiFastbootProtocol` struct inside a `Self` struct. Since it comes as the
        // first field, `interface` is also a valid pointer to the `Self` struct.
        let rust_impl = unsafe { Self::to_rust(interface) };
        (|| {
            let cb = cb.ok_or(EfiError::InvalidParameter)?;
            rust_impl.get_var_all(&mut |args, val| {
                let c_args: Vec<*const u8> = args.iter().map(|s| s.as_ptr() as *const u8).collect();
                // SAFETY: `cb` is a valid callback pointer by contract and context is a matching
                // context data pointer.
                unsafe {
                    cb(context, c_args.len(), c_args.as_ptr() as _, val.as_ptr() as _);
                }
                Ok(())
            })
        })()
        .into()
    }

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetStaged`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    /// * `interface` is a pointer from [`Self::to_ptr`] for a live, pinned `Self` that outlives
    ///   the call, invoked within the protocol's TPL/concurrency rules.
    /// * If `buffer_size` is non-null, it is aligned and exclusively valid for reads and writes of
    ///   an initialized `usize` for the call, disjoint from `interface`, `buffer_remains`, and
    ///   `buffer`.
    /// * If `buffer_remains` is non-null, it is aligned and exclusively valid for reads and writes
    ///   of an initialized `usize` for the call, disjoint from `interface`, `buffer_size`, and
    ///   `buffer`.
    /// * If `buffer_size` is valid with `*buffer_size > 0` and `buffer` is non-null, `buffer` is
    ///   exclusively valid for reads and writes of `*buffer_size` initialized bytes for the call,
    ///   disjoint from `interface`, `buffer_size`, and `buffer_remains`.
    unsafe extern "efiapi" fn get_staged(
        interface: *mut GblEfiFastbootProtocol,
        buffer_size: *mut usize,
        buffer_remains: *mut usize,
        buffer: *mut u8,
    ) -> EfiStatus {
        // SAFETY: By `# Safety`, `interface` is a valid `Self::to_ptr` pointer for this call and
        // obeys the protocol's TPL/concurrency rules.
        let rust_impl = unsafe { Self::to_rust(interface) };
        (|| {
            // SAFETY: `as_mut()` checks non-null on `buffer_size` and `buffer_remains`;
            // `slice_from_raw_parts_mut` ignores `buffer` when `*out_size == 0` and checks non-null
            // otherwise (`u8` align is 1). By `# Safety`, `buffer_size` and `buffer_remains` are
            // aligned and all three are exclusively valid for reads and writes of initialized
            // values for this call, mutually disjoint and disjoint from `interface`. Read
            // `*out_size` via `out_size` rather than `buffer_size` so `out_size`'s Stacked Borrows
            // `Unique` tag stays valid.
            let (out_size, buffer_remains, buffer) = unsafe {
                let out_size = buffer_size.as_mut().ok_or(EfiError::InvalidParameter)?;
                let buffer_remains = buffer_remains.as_mut().ok_or(EfiError::InvalidParameter)?;
                let buf = slice_from_raw_parts_mut(buffer, *out_size)?;
                (out_size, buffer_remains, buf)
            };
            let (written, remains) = rust_impl.get_staged(buffer)?;
            *out_size = written;
            *buffer_remains = remains;
            Ok(())
        })()
        .into()
    }

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.CommandExec`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    /// * `interface` is a pointer from [`Self::to_ptr`] for a live, pinned `Self` that outlives
    ///   the call, invoked within the protocol's TPL/concurrency rules.
    /// * If `num_args > 0` and `args` is non-null and aligned, `args` is valid for reads of
    ///   `num_args` initialized pointers for the call, and each non-null entry points to a valid
    ///   NUL-terminated C string valid for reads for the call.
    /// * If `download_buffer_size > 0` and `download_buffer` is non-null, `download_buffer` is
    ///   exclusively valid for reads and writes of all `download_buffer_size` initialized bytes
    ///   (including any spare capacity beyond `download_buffer_used_size`) for the call, disjoint
    ///   from `interface`, `args` (and its strings), and `implementation`.
    /// * If `implementation` is non-null and aligned, it is exclusively valid for writes of a
    ///   `GblEfiFastbootCommandExecResult` for the call, disjoint from `interface`, `args` (and
    ///   its strings), and `download_buffer`.
    /// * If `sender` is `Some`, it is safe to call zero or more times during the call with
    ///   `context`, a `GblEfiFastbootMessageType`, and a `(msg_len, msg)` slice valid only for the
    ///   callback's duration, without unwinding into Rust or aliasing/invalidating any active
    ///   borrows (`interface`, `args` and its strings, `download_buffer`, `implementation`).
    unsafe extern "efiapi" fn command_exec(
        interface: *mut GblEfiFastbootProtocol,
        num_args: usize,
        args: *const *const u8,
        download_buffer_size: usize,
        download_buffer_used_size: usize,
        download_buffer: *mut u8,
        implementation: *mut GblEfiFastbootCommandExecResult,
        sender: FastbootMessageSender,
        context: *mut c_void,
    ) -> EfiStatus {
        // SAFETY: By `# Safety`, `interface` is a valid `Self::to_ptr` pointer for this call and
        // obeys the protocol's TPL/concurrency rules.
        let rust_impl = unsafe { Self::to_rust(interface) };
        (|| {
            check_required_params(&[&implementation])?;
            // SAFETY: `slice_from_raw_parts` ignores `args` when `num_args == 0` and checks
            // non-null and alignment otherwise; each entry is checked non-null before
            // `CStr::from_ptr`. By `# Safety`, `args` and each non-null C string are valid for
            // reads for this call.
            let args = unsafe {
                let ptrs = slice_from_raw_parts(args, num_args)?
                    .iter()
                    .map(|&v| NonNull::new(v as *mut _));
                if ptrs.clone().any(|v| v.is_none()) {
                    return Err(EfiError::InvalidParameter);
                }
                ptrs.map(|v| CStr::from_ptr(v.unwrap().as_ptr()).to_str().unwrap())
            };
            // SAFETY: `slice_from_raw_parts_mut` ignores `download_buffer` when
            // `download_buffer_size == 0` and checks non-null otherwise (`u8` align is 1). By
            // `# Safety`, `download_buffer` is exclusively valid for reads and writes of all
            // `download_buffer_size` initialized bytes for this call, disjoint from the other
            // parameters and `sender`.
            let download_buffer =
                unsafe { slice_from_raw_parts_mut(download_buffer, download_buffer_size)? };

            let sender_cb = sender.ok_or(EfiError::InvalidParameter)?;
            let exec_res = rust_impl.command_exec(
                args,
                download_buffer,
                download_buffer_used_size,
                &mut |msg_type, msg| {
                    let msg_bytes = msg.as_bytes();
                    // SAFETY: `sender_cb` was unwrapped from `Some(sender)`, `msg_bytes` is valid
                    // for reads of `msg_bytes.len()` bytes for the callback, and by `# Safety`
                    // `sender_cb` does not unwind or violate active borrows in `command_exec`.
                    let status = unsafe {
                        sender_cb(context, msg_type, msg_bytes.len(), msg_bytes.as_ptr() as _)
                    };
                    EfiResult::from(status)
                },
            )?;
            // SAFETY: `check_required_params` verified `implementation` is non-null and aligned; by
            // `# Safety` it is exclusively valid for writes for this call (`ptr::write` does not
            // read prior contents).
            unsafe { implementation.write(exec_res) };
            Ok(())
        })()
        .into()
    }

    /// Implementation of `GBL_EFI_FASTBOOT_PROTOCOL.GetPartitionType`.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    /// * `interface` is a pointer from [`Self::to_ptr`] for a live, pinned `Self` that outlives
    ///   the call, invoked within the protocol's TPL/concurrency rules.
    /// * If `part_name` is non-null, it points to a valid NUL-terminated C string valid for reads
    ///   for the call.
    /// * If `part_type_len` is non-null, it is aligned and exclusively valid for reads and writes
    ///   of an initialized `usize` for the call, disjoint from `interface`, `part_name`, and
    ///   `part_type`.
    /// * If `part_type_len` is valid with `*part_type_len > 0` and `part_type` is non-null,
    ///   `part_type` is exclusively valid for reads and writes of `*part_type_len` initialized
    ///   bytes for the call, disjoint from `interface`, `part_name`, and `part_type_len`.
    unsafe extern "efiapi" fn get_partition_type(
        interface: *mut GblEfiFastbootProtocol,
        part_name: *const u8,
        part_type_len: *mut usize,
        part_type: *mut u8,
    ) -> EfiStatus {
        // SAFETY: By `# Safety`, `interface` is a valid `Self::to_ptr` pointer for this call and
        // obeys the protocol's TPL/concurrency rules.
        let rust_impl = unsafe { Self::to_rust(interface) };
        (|| {
            check_required_params(&[&part_name])?;
            // SAFETY: `check_required_params` verified `part_name` is non-null; by `# Safety` it
            // points to a valid NUL-terminated C string valid for reads for this call.
            let part_name = unsafe { CStr::from_ptr(part_name as *const _) };
            // SAFETY: `part_type_len.as_mut()` checks non-null and `slice_from_raw_parts_mut`
            // ignores `part_type` when `*out_len == 0` and checks non-null otherwise (`u8` align is
            // 1). By `# Safety`, `part_type_len` is aligned and both are exclusively valid for
            // reads and writes of initialized values for this call, mutually disjoint and disjoint
            // from `interface` and `part_name`.
            let (part_type_buf, out_len) = unsafe {
                let out_len = part_type_len.as_mut().ok_or(EfiError::InvalidParameter)?;
                (slice_from_raw_parts_mut(part_type, *out_len)?, out_len)
            };
            match rust_impl.get_partition_type(part_name, part_type_buf) {
                rep @ Ok(size) | rep @ Err(EfiError::BufferTooSmall(size)) => {
                    *out_len = size;
                    rep
                }
                v => v,
            }
        })()
        .into()
    }
}
