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

//! Rust wrapper for `EFI_BLOCK_IO2_PROTOCOL`.

use crate::{
    efi_call,
    protocol::{block_io::BlockIoProtocol, MaybeVersioned, Protocol, ProtocolInfo, Requirement},
    BootServices, EfiEntry,
};
use bytes::buf::UninitSlice;
use core::{
    alloc::Layout,
    mem::MaybeUninit,
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering},
};
use efi_types::{
    protocol::block_io::BlockIo as _, EfiBlockIo2Protocol, EfiBlockIoMedia, EfiGuid,
    EFI_BLOCK_IO2_PROTOCOL_GUID_U64_0, EFI_BLOCK_IO2_PROTOCOL_GUID_U64_1,
};
use gbl_async::yield_now;
use liberror::{Error, Result};
use libutils::{KiB, MiB};
use safemath::SafeNum;

/// Maximum bounce-buffer allocation size per async `EFI_BLOCK_IO2_PROTOCOL` chunk.
///
/// Sizing this at 16 MiB keeps multi-MiB transfers (such as fastboot writes) in a single UEFI
/// block transaction instead of splitting them into 1 MiB chunks, which on eMMC controllers would
/// insert extra `CMD25`/`CMD12` stop/flush barriers and degrade sustained throughput. When a large
/// allocation fails on a memory-constrained or fragmented platform, bounce-buffer allocation
/// halves the chunk size down to a single block before falling back to synchronous
/// `EFI_BLOCK_IO_PROTOCOL`.
const MAX_BOUNCE_BUFFER_SIZE: usize = MiB!(16);

impl MaybeVersioned for EfiBlockIo2Protocol {}

/// EFI_BLOCK_IO2_PROTOCOL
pub struct BlockIo2Protocol;

impl ProtocolInfo for BlockIo2Protocol {
    type InterfaceType = EfiBlockIo2Protocol;

    const GUID: EfiGuid =
        EfiGuid::from_u64s(EFI_BLOCK_IO2_PROTOCOL_GUID_U64_0, EFI_BLOCK_IO2_PROTOCOL_GUID_U64_1);

    const REQUIREMENT: Requirement = Requirement::Optional;
}

/// Returns `BootServices` without panicking if the EFI system table or boot services table is
/// unavailable.
fn boot_services_checked(entry: &EfiEntry) -> Result<BootServices<'_>> {
    entry.system_table_checked()?.boot_services_checked()
}

/// Calls `EFI_BOOT_SERVICES.CheckEvent(NULL)` to give polling-only UEFI implementations (such as
/// U-Boot, which lack hardware interrupts) an opportunity to service timer and I/O events.
///
/// On interrupt-driven UEFI implementations (such as EDK2), `CheckEvent(NULL)` returns
/// `EFI_INVALID_PARAMETER` immediately before acquiring event locks or raising TPL, avoiding the
/// polling slowdown observed when calling `CheckEvent` on a live event handle.
fn pump_efi_events(entry: &EfiEntry) {
    if let Ok(bs) = boot_services_checked(entry) {
        // SAFETY:
        // * Contract (`efi_call!` + UEFI Spec §7.1.4 `CheckEvent`): `check_event` must be a valid
        //   UEFI Boot Services function pointer; passing `NULL` is permitted and returns
        //   `EFI_INVALID_PARAMETER` without dereferencing or retaining the pointer.
        // * Evidence: `efi_call!` verifies `bs.boot_services.check_event` is `Some` (`LOCAL FACT`),
        //   and `null_mut()` is accepted per UEFI Spec §7.1.4 (`EXTERNAL SPEC`).
        let _ = unsafe { efi_call!(bs.boot_services.check_event, null_mut()) };
    }
}

/// Helper for waiting for `complete` to become `true` while regularly calling EFI `CheckEvent()`.
pub(crate) async fn wait_completion(entry: &EfiEntry, complete: &AtomicBool) {
    // Disable tracing when waiting for IO.
    let _guard = trace::TraceGuard::new(false);
    while !complete.load(Ordering::Acquire) {
        pump_efi_events(entry);
        yield_now().await;
    }
}

/// Validated async transfer parameters parsed once from cached `EFI_BLOCK_IO_MEDIA`.
///
/// # Invariants
///
/// * `block_size > 0`
/// * `chunk_len > 0`, `chunk_len % block_size == 0`, `blocks_per_chunk == chunk_len / block_size`
/// * `bounce_layout.size() == chunk_len` and `bounce_layout.align()` is a power of two matching
///   `max(1, media.io_align)`
/// * Every chunk LBA for `buffer_len` starting at `lba` fits in `u64` without overflow.
#[derive(Copy, Clone)]
struct TransferPlan {
    media_id: u32,
    block_size: usize,
    blocks_per_chunk: usize,
    chunk_len: usize,
    bounce_layout: Layout,
}

impl TransferPlan {
    /// Parses and validates transfer parameters against `media`.
    ///
    /// Returns `Ok(None)` for a zero-length transfer once `media` itself is validated.
    fn try_new(
        media: EfiBlockIoMedia,
        lba: u64,
        buffer_len: usize,
        max_chunk_size: usize,
    ) -> Result<Option<Self>> {
        let block_size = usize::try_from(media.block_size).map_err(|_| Error::InvalidInput)?;
        if block_size == 0 {
            return Err(Error::InvalidInput);
        }
        let raw_align = usize::try_from(media.io_align).map_err(|_| Error::InvalidInput)?;
        let align = raw_align.max(1);
        if !align.is_power_of_two() {
            return Err(Error::InvalidInput);
        }
        if buffer_len == 0 {
            return Ok(None);
        }
        if !buffer_len.is_multiple_of(block_size) {
            return Err(Error::BadBufferSize);
        }

        // Verify the final accessed LBA fits in `u64` before submitting any chunk.
        let total_blocks = buffer_len / block_size;
        let _last_lba: u64 = (SafeNum::from(lba) + (total_blocks - 1)).try_into()?;

        let max_chunk = max_chunk_size.max(block_size);
        let aligned_max = (max_chunk / block_size) * block_size;
        let chunk_len = aligned_max.min(buffer_len);
        let blocks_per_chunk = chunk_len / block_size;
        let bounce_layout =
            Layout::from_size_align(chunk_len, align).map_err(|_| Error::InvalidInput)?;

        Ok(Some(Self {
            media_id: media.media_id,
            block_size,
            blocks_per_chunk,
            chunk_len,
            bounce_layout,
        }))
    }

    /// Returns a validated [`TransferPlan`] with half as many blocks per chunk (floored, `>= 1`),
    /// or `None` when already at a single block.
    fn halve_chunk(&self) -> Option<Self> {
        if self.blocks_per_chunk <= 1 {
            return None;
        }
        let blocks_per_chunk = self.blocks_per_chunk / 2;
        let chunk_len = blocks_per_chunk.checked_mul(self.block_size)?;
        let bounce_layout = Layout::from_size_align(chunk_len, self.bounce_layout.align()).ok()?;
        Some(Self { blocks_per_chunk, chunk_len, bounce_layout, ..*self })
    }
}

/// Internal module isolating raw-allocation, TPL, and async DMA ownership invariants behind
/// module-private struct fields.
mod resources {
    use super::{boot_services_checked, pump_efi_events, TransferPlan};
    use crate::{efi_call, EfiEntry, EventType, Tpl};
    use core::{
        alloc::Layout,
        ffi::c_void,
        mem::{needs_drop, offset_of, size_of, ManuallyDrop, MaybeUninit},
        ptr::{copy_nonoverlapping, null_mut, NonNull},
        sync::atomic::{AtomicBool, Ordering},
    };
    use efi_types::{EfiBlockIo2Token, EfiEvent, EfiTpl, EFI_STATUS_NOT_READY, EFI_TPL_CALLBACK};
    use gbl_async::yield_now;
    use liberror::{efi_status_to_result, Error, Result};

    /// Allocation policy seam allowing unit tests to inject deterministic OOM failures while
    /// always backing successful allocations with `alloc::alloc::alloc`.
    #[derive(Copy, Clone)]
    pub(super) struct AllocBudget {
        /// `None` permits unlimited allocations; `Some(n)` allows at most `n` more allocations.
        #[cfg(test)]
        remaining: Option<usize>,
        /// `None` permits any allocation size; `Some(max)` fails allocations with `size > max`.
        #[cfg(test)]
        max_alloc_size: Option<usize>,
    }

    #[cfg(not(test))]
    const _: () =
        assert!(size_of::<AllocBudget>() == 0, "AllocBudget must be zero-sized in production");

    impl AllocBudget {
        pub(super) const UNLIMITED: Self = Self {
            #[cfg(test)]
            remaining: None,
            #[cfg(test)]
            max_alloc_size: None,
        };

        #[cfg(test)]
        pub(super) const fn with_limit(remaining: usize) -> Self {
            Self { remaining: Some(remaining), max_alloc_size: None }
        }

        #[cfg(test)]
        pub(super) const fn with_max_alloc_size(max_alloc_size: usize) -> Self {
            Self { remaining: None, max_alloc_size: Some(max_alloc_size) }
        }

        /// Fallibly allocates a non-zero `layout` from the global allocator (`EfiAllocator` on
        /// UEFI builds), returning `None` on OOM or zero size without panicking.
        fn try_alloc(&mut self, layout: Layout) -> Option<RawAlloc> {
            if layout.size() == 0 {
                return None;
            }
            #[cfg(test)]
            if self.max_alloc_size.is_some_and(|max| layout.size() > max) {
                return None;
            }
            #[cfg(test)]
            if let Some(rem) = &mut self.remaining {
                *rem = rem.checked_sub(1)?;
            }
            // SAFETY:
            // * Contract (`alloc::alloc::alloc`): `layout.size()` must be non-zero.
            // * Evidence: `layout.size() == 0` returned `None` above (`LOCAL FACT`).
            let ptr = NonNull::new(unsafe { alloc::alloc::alloc(layout) })?;
            Some(RawAlloc { ptr, layout })
        }
    }

    /// Runtime configuration seam for chunk size and allocation budget.
    #[derive(Copy, Clone)]
    pub(super) struct IoConfig {
        pub(super) max_chunk_size: usize,
        pub(super) alloc_budget: AllocBudget,
    }

    impl IoConfig {
        pub(super) const DEFAULT: Self = Self {
            max_chunk_size: super::MAX_BOUNCE_BUFFER_SIZE,
            alloc_budget: AllocBudget::UNLIMITED,
        };
    }

    /// Owning raw heap allocation from the global allocator.
    ///
    /// Never wrapped in `Box<T>` across FFI/DMA or `.await` points so polling or moving an async
    /// future does not assert `noalias` uniqueness while firmware accesses the buffer.
    struct RawAlloc {
        // Safety invariant: `ptr` points to a live allocation obtained from `alloc::alloc::alloc`
        // with `self.layout` (`self.layout.size() > 0`) that `self` uniquely owns for deallocation.
        ptr: NonNull<u8>,
        layout: Layout,
    }

    impl Drop for RawAlloc {
        fn drop(&mut self) {
            // SAFETY:
            // * Contract (`alloc::alloc::dealloc`): `ptr` must denote a currently allocated block
            //   from the global allocator with the exact `layout` used to allocate it, and must
            //   not be accessed afterward.
            // * Evidence: Guaranteed by `RawAlloc`'s field invariant (`INVARIANT`), and `Drop`
            //   executes at most once when no caller or firmware reference remains.
            unsafe { alloc::alloc::dealloc(self.ptr.as_ptr(), self.layout) };
        }
    }

    /// Heap-allocated per-request state shared with UEFI firmware during async Block I/O 2 calls.
    ///
    /// `token` and `complete` are disjoint fields accessed exclusively via byte-offset raw
    /// pointers (`offset_of!`), never via `&AsyncIoState` or `&mut AsyncIoState`, avoiding any
    /// whole-struct aliasing overlap between firmware writes to `token` and atomic accesses to
    /// `complete`.
    struct AsyncIoState {
        token: EfiBlockIo2Token,
        complete: AtomicBool,
    }

    const _: () = {
        assert!(!needs_drop::<AsyncIoState>(), "AsyncIoState must have no drop glue");
        assert!(size_of::<AsyncIoState>() > 0, "AsyncIoState must be non-zero-sized");
    };

    /// Owning heap allocation sized and aligned for [`AsyncIoState`].
    struct StateAlloc(
        // Safety invariant: `self.0.layout == Layout::new::<AsyncIoState>()`, so `self.0.ptr`
        // points to a live, uniquely owned allocation valid for writes of `AsyncIoState`.
        RawAlloc,
    );

    impl StateAlloc {
        fn try_alloc(budget: &mut AllocBudget) -> Option<Self> {
            budget.try_alloc(Layout::new::<AsyncIoState>()).map(Self)
        }
    }

    /// Static UEFI `EVT_NOTIFY_SIGNAL` callback that marks a heap-allocated `AtomicBool` complete.
    ///
    /// # Safety
    ///
    /// The caller (UEFI firmware invoking this callback at `Tpl::Callback`) must ensure that if
    /// `ctx` is non-null, it is properly aligned for [`AtomicBool`], points to a live initialized
    /// [`AtomicBool`] with no active `&mut AtomicBool` reference, and remains live until this
    /// callback returns.
    unsafe extern "efiapi" fn mark_complete_cb(_event: EfiEvent, ctx: *mut c_void) {
        let Some(flag_ptr) = NonNull::new(ctx.cast::<AtomicBool>()) else {
            return;
        };
        // SAFETY:
        // * Contract (`&*ptr` reference creation): `flag_ptr` must be non-null, aligned for
        //   `AtomicBool`, point to a live initialized `AtomicBool`, and not alias any `&mut`.
        // * Evidence: Non-nullness is verified above (`LOCAL FACT`), alignment, liveness,
        //   initialization, and absence of `&mut` are discharged by `# Safety` (`PRECONDITION`),
        //   and `AtomicBool` uses `UnsafeCell` for concurrent atomic operations.
        // * UEFI TPL (`EXTERNAL SPEC`, UEFI Spec §7.1): performs only an atomic store
        //   (`Ordering::Release`) with no UEFI calls, heap operations, or panics.
        unsafe { &*flag_ptr.as_ptr() }.store(true, Ordering::Release);
    }

    /// Owning guard for the single `EFI_EVENT`, heap [`AsyncIoState`], and optional aligned bounce
    /// buffer reused across all `OutOfResources` retries and chunks of one async Block I/O 2 call.
    ///
    /// If dropped while a transaction is in flight (`in_flight == true`), `Drop` intentionally
    /// leaks the event and heap allocations rather than closing an active event or freeing live
    /// DMA memory. If forgotten via `core::mem::forget`, the same heap allocations and event
    /// likewise stay live without touching any caller stack buffer.
    pub(super) struct AsyncIoResources<'a> {
        efi_entry: &'a EfiEntry,
        // Safety invariant: `state` is a `RawAlloc` of `Layout::new::<AsyncIoState>()` initialized
        // to a valid `AsyncIoState`, wrapped in `ManuallyDrop` so `Drop` leaks it if `in_flight`
        // or if `CloseEvent` fails.
        state: ManuallyDrop<RawAlloc>,
        // Safety invariant: when `Some`, `bounce_buf` is a `RawAlloc` of non-zero size aligned to
        // the requested `io_align`, wrapped in `ManuallyDrop` so `Drop` leaks it while `in_flight`.
        bounce_buf: Option<ManuallyDrop<RawAlloc>>,
        // Safety invariant: `event` is a live, non-null `EventType::NotifySignal` `EFI_EVENT`
        // registered with `mark_complete_cb` and `ctx == self.complete_ptr()`.
        event: NonNull<c_void>,
        // Safety invariant: `true` whenever UEFI firmware has accepted an async request pointing
        // to `event`, `state.token`, and (if present) `bounce_buf`, and completion has not yet
        // been observed via `self.is_complete()`.
        in_flight: bool,
    }

    impl<'a> AsyncIoResources<'a> {
        /// Fallibly allocates heap [`AsyncIoState`] without a bounce buffer, then creates one
        /// reusable `EVT_NOTIFY_SIGNAL` UEFI event.
        ///
        /// Returns `Ok(None)` if heap allocation fails so the caller can fall back to synchronous
        /// `EFI_BLOCK_IO_PROTOCOL`.
        pub(super) fn try_new(
            efi_entry: &'a EfiEntry,
            budget: &mut AllocBudget,
        ) -> Result<Option<Self>> {
            let Some(state) = StateAlloc::try_alloc(budget) else {
                return Ok(None);
            };
            Ok(Some(Self::finalize(efi_entry, state, None)?))
        }

        /// Fallibly allocates heap [`AsyncIoState`] and an aligned bounce buffer sized from
        /// `plan`, halving the chunk size down to a single block on bounce-buffer allocation
        /// failure, then creates one reusable `EVT_NOTIFY_SIGNAL` UEFI event.
        ///
        /// Returns `Ok(None)` if [`AsyncIoState`] or even a single-block bounce buffer fails to
        /// allocate, without creating any UEFI event, so the caller can fall back to synchronous
        /// `EFI_BLOCK_IO_PROTOCOL`.
        ///
        /// # Safety-usable invariant
        ///
        /// When returning `Ok(Some((plan, resources)))`, `resources` owns a live bounce buffer
        /// allocated with `plan.bounce_layout` (size `plan.chunk_len > 0`, aligned to
        /// `plan.bounce_layout.align()`).
        pub(super) fn try_new_with_bounce(
            efi_entry: &'a EfiEntry,
            mut plan: TransferPlan,
            budget: &mut AllocBudget,
        ) -> Result<Option<(TransferPlan, Self)>> {
            let Some(state) = StateAlloc::try_alloc(budget) else {
                return Ok(None);
            };
            let bounce_buf = loop {
                if let Some(buf) = budget.try_alloc(plan.bounce_layout) {
                    break buf;
                }
                let Some(smaller) = plan.halve_chunk() else {
                    // `state` (`StateAlloc(RawAlloc)`) is freed automatically on return.
                    return Ok(None);
                };
                plan = smaller;
            };
            Ok(Some((plan, Self::finalize(efi_entry, state, Some(bounce_buf))?)))
        }

        /// Initializes `state` and creates one reusable `EVT_NOTIFY_SIGNAL` UEFI event bound to
        /// `state.complete`.
        fn finalize(
            efi_entry: &'a EfiEntry,
            state: StateAlloc,
            bounce_buf: Option<RawAlloc>,
        ) -> Result<Self> {
            let state = state.0;
            let state_ptr = state.ptr.as_ptr().cast::<AsyncIoState>();
            // SAFETY:
            // * Contract (`ptr::write`): `state_ptr` must be valid for writes of
            //   `size_of::<AsyncIoState>()` bytes and aligned for `AsyncIoState`.
            // * Evidence: Guaranteed by `StateAlloc`'s field invariant (`INVARIANT`:
            //   `state.layout == Layout::new::<AsyncIoState>()`) together with `RawAlloc`'s field
            //   invariant (`INVARIANT`: `state.ptr` points to a live, uniquely owned allocation of
            //   `state.layout`, `AXIOM`: `GlobalAlloc::alloc` returns an aligned block of the
            //   requested size), and no other reference to `state` exists yet.
            // * State change: both `token` and `complete` fields are now initialized.
            unsafe {
                state_ptr.write(AsyncIoState {
                    token: EfiBlockIo2Token {
                        event: null_mut(),
                        transaction_status: EFI_STATUS_NOT_READY,
                    },
                    complete: AtomicBool::new(false),
                });
            }

            let complete_ctx = state
                .ptr
                .as_ptr()
                .wrapping_byte_add(offset_of!(AsyncIoState, complete))
                .cast::<c_void>();
            let bs = boot_services_checked(efi_entry)?;
            let mut event: EfiEvent = null_mut();
            // SAFETY:
            // * Contract (`efi_call!` + UEFI Spec §7.1.1 `CreateEvent` + `mark_complete_cb`
            //   `# Safety`): `create_event` is valid; `NotifySignal` + `Callback` +
            //   `Some(mark_complete_cb)` are valid arguments; `&mut event` is valid for writes for
            //   the duration of the call; `complete_ctx` points to an initialized, aligned
            //   `AtomicBool` kept live until `CloseEvent` succeeds (or forever if abandoned); and
            //   `mark_complete_cb` obeys `Tpl::Callback` restrictions.
            // * Evidence: `efi_call!` checks `create_event` is `Some`; `state` was initialized
            //   above (`LOCAL FACT`); `AsyncIoResources::drop` closes `event` before deallocating
            //   `state` (and leaks `state` if `in_flight` or `CloseEvent` fails); no `&mut
            //   AtomicBool` is ever formed; and `mark_complete_cb` only performs an atomic store.
            // * Failure cleanup: if `create_event` returns `Err`, `state` and `bounce_buf` are
            //   still unowned by firmware and are automatically deallocated as plain `RawAlloc`s.
            unsafe {
                efi_call!(
                    bs.boot_services.create_event,
                    EventType::NotifySignal as u32,
                    Tpl::Callback as usize,
                    Some(mark_complete_cb),
                    complete_ctx,
                    &mut event
                )
            }?;

            // A NULL `EFI_EVENT` in `EfiBlockIo2Token` would silently request blocking I/O and
            // never invoke `mark_complete_cb`; reject it before wrapping `state`/`bounce_buf`.
            let event = NonNull::new(event).ok_or(Error::InvalidState)?;

            Ok(Self {
                efi_entry,
                state: ManuallyDrop::new(state),
                bounce_buf: bounce_buf.map(ManuallyDrop::new),
                event,
                in_flight: false,
            })
        }

        /// Returns the raw pointer to the disjoint `token` field of `self.state`.
        fn token_ptr(&self) -> *mut EfiBlockIo2Token {
            self.state
                .ptr
                .as_ptr()
                .wrapping_byte_add(offset_of!(AsyncIoState, token))
                .cast::<EfiBlockIo2Token>()
        }

        /// Returns the raw pointer to the disjoint `complete` field of `self.state`.
        fn complete_ptr(&self) -> *const AtomicBool {
            self.state
                .ptr
                .as_ptr()
                .wrapping_byte_add(offset_of!(AsyncIoState, complete))
                .cast::<AtomicBool>()
                .cast_const()
        }

        /// Returns the raw pointer to the aligned bounce buffer, if allocated.
        pub(super) fn bounce_mut_ptr(&self) -> Result<*mut c_void> {
            self.bounce_buf
                .as_ref()
                .map(|buf| buf.ptr.as_ptr().cast::<c_void>())
                .ok_or(Error::InvalidState)
        }

        /// Copies `src` into the bounce buffer while no I/O is in flight and returns a pointer to
        /// the bounce buffer suitable for `EFI_BLOCK_IO2_PROTOCOL.WriteBlocksEx`.
        pub(super) fn copy_into_bounce(&mut self, src: &[u8]) -> Result<*const c_void> {
            if self.in_flight {
                return Err(Error::InvalidState);
            }
            let Some(buf) = self.bounce_buf.as_ref() else {
                return Err(Error::InvalidState);
            };
            if src.len() > buf.layout.size() {
                return Err(Error::InvalidInput);
            }
            // SAFETY:
            // * Contract (`ptr::copy_nonoverlapping`): `src` must be valid for reads of `src.len()`
            //   bytes, `dst` must be valid for writes of `src.len()` bytes, both `u8`-aligned (1),
            //   and the two ranges must not overlap.
            // * Evidence: `src: &[u8]` guarantees read validity (`TYPE FACT`); `buf` is a live
            //   `RawAlloc` of `buf.layout.size() >= src.len()` bytes (`INVARIANT`, `LOCAL FACT`);
            //   `!self.in_flight` guarantees firmware is not concurrently accessing `buf`; and `src`
            //   (caller borrow) and `buf` (uniquely owned `RawAlloc`) are distinct allocations.
            unsafe {
                copy_nonoverlapping(src.as_ptr(), buf.ptr.as_ptr(), src.len());
            }
            Ok(buf.ptr.as_ptr().cast_const().cast::<c_void>())
        }

        /// Copies `dst.len()` bytes from the bounce buffer into `dst` after a completed read while
        /// no I/O is in flight.
        pub(super) fn copy_from_bounce(&self, dst: &mut [MaybeUninit<u8>]) -> Result<()> {
            if self.in_flight {
                return Err(Error::InvalidState);
            }
            let Some(buf) = self.bounce_buf.as_ref() else {
                return Err(Error::InvalidState);
            };
            if dst.len() > buf.layout.size() {
                return Err(Error::InvalidInput);
            }
            // SAFETY:
            // * Contract (`ptr::copy_nonoverlapping`): `src` must be valid for reads of `dst.len()`
            //   `MaybeUninit<u8>` elements, `dst` must be valid for writes of `dst.len()` elements,
            //   both aligned for `MaybeUninit<u8>` (1), and the ranges must not overlap.
            // * Evidence: `buf` is a live `RawAlloc` of `buf.layout.size() >= dst.len()` bytes
            //   (`INVARIANT`, `LOCAL FACT`); `dst: &mut [MaybeUninit<u8>]` guarantees write
            //   validity (`TYPE FACT`); `!self.in_flight` guarantees firmware finished writing
            //   `buf`; copying as `MaybeUninit<u8>` never reads uninitialized bytes as `u8`; and
            //   `buf` and `dst` are distinct allocations (non-overlapping).
            unsafe {
                copy_nonoverlapping(
                    buf.ptr.as_ptr().cast::<MaybeUninit<u8>>(),
                    dst.as_mut_ptr(),
                    dst.len(),
                );
            }
            Ok(())
        }

        fn set_complete(&self, value: bool) {
            // SAFETY:
            // * Contract (`&*ptr` reference creation): pointer must be non-null, aligned for
            //   `AtomicBool`, point to a live initialized `AtomicBool`, and not alias any `&mut`.
            // * Evidence: `self.state` is a live initialized `AsyncIoState` (`INVARIANT`),
            //   `offset_of!` produces an aligned non-null pointer to `complete`, no `&mut
            //   AtomicBool` is ever formed, and this reference drops before returning.
            unsafe { &*self.complete_ptr() }.store(value, Ordering::Release);
        }

        fn is_complete(&self) -> bool {
            // SAFETY:
            // * Contract (`&*ptr` reference creation): pointer must be non-null, aligned for
            //   `AtomicBool`, point to a live initialized `AtomicBool`, and not alias any `&mut`.
            // * Evidence: `self.state` is a live initialized `AsyncIoState` (`INVARIANT`),
            //   `offset_of!` produces an aligned non-null pointer to `complete`, no `&mut
            //   AtomicBool` is ever formed, and this temporary reference drops immediately after
            //   the atomic load (never held across `CheckEvent` or `.await`).
            unsafe { &*self.complete_ptr() }.load(Ordering::Acquire)
        }

        /// Submits one async `EFI_BLOCK_IO2_PROTOCOL` request using `self.event` and `self.state`,
        /// retrying `Error::OutOfResources` with the same resources, then awaits completion and
        /// returns `token.transaction_status`.
        ///
        /// # Safety
        ///
        /// The caller must ensure that `submit`:
        /// 1. Uses the provided `token_ptr` (whose `event` is `self.event`) only for a single
        ///    `EFI_BLOCK_IO2_PROTOCOL` request on `self.bounce_buf` (if any).
        /// 2. Returns `Ok(())` only if UEFI firmware accepted the request and will finish all
        ///    reads/writes to `token_ptr` and `self.bounce_buf` before signaling `self.event`.
        /// 3. Returns `Err(_)` only if UEFI firmware rejected the request without retaining
        ///    `token_ptr`, `self.event`, or `self.bounce_buf` asynchronously.
        pub(super) async unsafe fn submit_and_wait(
            &mut self,
            submit: &mut dyn FnMut(*mut EfiBlockIo2Token) -> Result<()>,
        ) -> Result<()> {
            if self.in_flight {
                return Err(Error::InvalidState);
            }
            let token_ptr = self.token_ptr();
            loop {
                self.set_complete(false);
                let token = EfiBlockIo2Token {
                    event: self.event.as_ptr(),
                    transaction_status: EFI_STATUS_NOT_READY,
                };
                // SAFETY:
                // * Contract (`ptr::write`): `token_ptr` must be valid for writes of
                //   `size_of::<EfiBlockIo2Token>()` bytes and aligned for `EfiBlockIo2Token`.
                // * Evidence: `self.state` is a live `AsyncIoState` allocation (`INVARIANT`),
                //   `offset_of!` yields an aligned pointer to the disjoint `token` field, and
                //   `!self.in_flight` guarantees no active firmware access. `EfiBlockIo2Token` is
                //   `Copy` (no drop glue).
                unsafe { token_ptr.write(token) };

                match submit(token_ptr) {
                    Ok(()) => {
                        self.in_flight = true;
                        break;
                    }
                    // Do not call `CheckEvent(NULL)` here: on single-threaded polling UEFI (e.g.
                    // U-Boot), `OutOfResources` only occurs while an already-queued sibling future
                    // is pumping `CheckEvent(NULL)` in the wait loop (calling it here too would
                    // add extra timer-poll overhead on every retry), whereas interrupt-driven UEFI
                    // platforms make progress via hardware interrupts without `CheckEvent(NULL)`.
                    Err(Error::OutOfResources) => yield_now().await,
                    Err(e) => return Err(e),
                }
            }

            // Disable tracing when waiting for IO.
            let _guard = trace::TraceGuard::new(false);
            while !self.is_complete() {
                pump_efi_events(self.efi_entry);
                yield_now().await;
            }
            // `is_complete()` observed `true` (`Ordering::Acquire`), synchronizing with
            // `mark_complete_cb`'s `Ordering::Release` store. By `# Safety` clause (2) and UEFI
            // Spec §13.10, firmware no longer accesses `token` or `bounce_buf`.
            self.in_flight = false;

            // SAFETY:
            // * Contract (`ptr::read`): `token_ptr` must be valid for reads of
            //   `size_of::<EfiBlockIo2Token>()` bytes, aligned, and initialized to a bit-valid
            //   `EfiBlockIo2Token`.
            // * Evidence: `self.state` is live (`INVARIANT`), `token` was initialized before
            //   submission (`LOCAL FACT`), and completion (`Ordering::Acquire`) synchronized with
            //   firmware's final update to `token.transaction_status` (`PRECONDITION`, `EXTERNAL
            //   SPEC` UEFI Spec §13.10). `EfiBlockIo2Token` is `Copy`.
            let completed = unsafe { token_ptr.read() };
            efi_status_to_result(completed.transaction_status)
        }
    }

    impl Drop for AsyncIoResources<'_> {
        fn drop(&mut self) {
            if self.in_flight {
                // UEFI `EFI_BLOCK_IO2_PROTOCOL` provides no cancellation API. Leak the event,
                // heap token/completion flag, and bounce buffer so late firmware DMA and event
                // signaling remain memory-safe without panicking.
                return;
            }

            let close_res = boot_services_checked(self.efi_entry).and_then(|bs| {
                // SAFETY:
                // * Contract (`efi_call!` + UEFI Spec §7.1.1 `CloseEvent`): `close_event` must be
                //   a valid UEFI function pointer and `self.event` a live unclosed `EFI_EVENT`.
                // * Evidence: `efi_call!` verifies `close_event` is `Some`, `self.event` is a
                //   live unclosed `EFI_EVENT` created in `finalize` (`INVARIANT`), and
                //   `!self.in_flight` guarantees no active Block I/O 2 transaction holds
                //   `self.event`.
                unsafe { efi_call!(bs.boot_services.close_event, self.event.as_ptr()) }
            });

            if let Some(buf) = self.bounce_buf.as_mut() {
                // SAFETY:
                // * Contract (`ManuallyDrop::drop`): must be called at most once and `buf` must
                //   never be accessed afterward.
                // * Evidence: Executed inside `Drop::drop`, `!self.in_flight` guarantees no active
                //   firmware DMA references `buf`, and `mark_complete_cb` never accesses `buf`.
                unsafe { ManuallyDrop::drop(buf) };
            }

            if close_res.is_ok() {
                // SAFETY:
                // * Contract (`ManuallyDrop::drop`): must be called at most once and `self.state`
                //   must never be accessed afterward.
                // * Evidence: Executed inside `Drop::drop`, `!self.in_flight` guarantees no active
                //   Block I/O 2 transaction references `state.token`, and `close_res.is_ok()`
                //   proves `self.event` was closed so `mark_complete_cb` can no longer dereference
                //   `state.complete`.
                unsafe { ManuallyDrop::drop(&mut self.state) };
            }
        }
    }

    /// RAII guard restoring the previous UEFI TPL saved by `RaiseTPL`.
    pub(super) struct TplGuard {
        restore_tpl: unsafe extern "efiapi" fn(EfiTpl),
        prev_tpl: EfiTpl,
    }

    impl TplGuard {
        /// Raises the UEFI TPL to `EFI_TPL_CALLBACK` and returns a guard that restores the prior
        /// TPL on drop.
        ///
        /// # Safety
        ///
        /// The caller must ensure the current UEFI TPL is `<= EFI_TPL_CALLBACK` and that this
        /// guard is dropped in strict LIFO order relative to any other `RaiseTPL` calls.
        pub(super) unsafe fn raise_to_callback(entry: &EfiEntry) -> Result<Self> {
            let bs = boot_services_checked(entry)?.boot_services;
            let raise_tpl = bs.raise_tpl.ok_or(Error::Unsupported)?;
            let restore_tpl = bs.restore_tpl.ok_or(Error::Unsupported)?;
            // SAFETY:
            // * Contract (UEFI Spec §7.1.3 `RaiseTPL`): `new_tpl` must be `>= current_tpl`.
            // * Evidence: Discharged by `# Safety` (`PRECONDITION`); `raise_tpl` was checked
            //   `Some` immediately above (`LOCAL FACT`).
            let prev_tpl = unsafe { raise_tpl(EFI_TPL_CALLBACK) };
            Ok(Self { restore_tpl, prev_tpl })
        }
    }

    impl Drop for TplGuard {
        fn drop(&mut self) {
            // SAFETY:
            // * Contract (UEFI Spec §7.1.3 `RestoreTPL`): `old_tpl` must be the value returned by
            //   the matching `RaiseTPL` call, restored in LIFO order.
            // * Evidence: `self.prev_tpl` was returned by `raise_tpl` in `raise_to_callback`
            //   (`LOCAL FACT`), and LIFO ordering is guaranteed by `raise_to_callback`'s
            //   `# Safety` precondition (`PRECONDITION`).
            unsafe { (self.restore_tpl)(self.prev_tpl) };
        }
    }
}

use resources::{AsyncIoResources, IoConfig, TplGuard};

// Protocol interface wrappers.
impl Protocol<'_, BlockIo2Protocol> {
    /// Reads a snapshot of `EFI_BLOCK_IO2_PROTOCOL.Media` under an `EFI_TPL_CALLBACK` critical
    /// section.
    fn read_media(&self) -> Result<EfiBlockIoMedia> {
        // SAFETY:
        // * Contract (`TplGuard::raise_to_callback`): current TPL must be `<= EFI_TPL_CALLBACK`,
        //   and `_tpl_guard` must be dropped in strict LIFO order.
        // * Evidence: Per UEFI Spec §4.1 (`EXTERNAL SPEC`), UEFI application entry (`efi_main`)
        //   runs at `EFI_TPL_APPLICATION`. No safe API in `libefi` raises TPL above
        //   `EFI_TPL_APPLICATION`, and `EfiEntry` is `!Send + !Sync` (`TYPE FACT`), preventing
        //   safe capture in `EventNotifyCallback` (`+ Sync`) closures running at elevated TPL.
        //   Crate-wide TPL invariant (`INVARIANT`): any caller using `unsafe` TPL-raising APIs
        //   (`TplControl::raise_tpl`, `TplScope::new`, `create_event_with_notification`) must not
        //   invoke `TPL_CALLBACK`-bounded `BlockIo2Protocol` methods while at
        //   `TPL > EFI_TPL_CALLBACK`. `_tpl_guard` is a stack local never moved out, preserving
        //   LIFO restoration.
        let _tpl_guard = unsafe { TplGuard::raise_to_callback(self.efi_entry()) }?;
        let media_ptr = self.interface().media;
        if media_ptr.is_null() || !media_ptr.is_aligned() {
            return Err(Error::InvalidInput);
        }
        // SAFETY:
        // * Contract (raw pointer read `*media_ptr`): `media_ptr` must be non-null, aligned for
        //   `EfiBlockIoMedia`, point to a live initialized bit-valid `EfiBlockIoMedia`, and not be
        //   concurrently mutated during the read.
        // * Evidence: Non-nullness and alignment are checked above (`LOCAL FACT`); `Protocol::new`
        //   establishes a valid firmware `EfiBlockIo2Protocol` whose `Media` points to a live
        //   initialized `EFI_BLOCK_IO_MEDIA` (`INVARIANT`, `EXTERNAL SPEC` UEFI Spec §13.9/§13.10)
        //   whose `BOOLEAN` (`bool`) fields hold valid `0`/`1` bit patterns (`EXTERNAL SPEC`, UEFI
        //   Spec §2.3.1); and `_tpl_guard` holds TPL at `EFI_TPL_CALLBACK`, preventing preemption
        //   by any `TPL_CALLBACK` timer, event, or sibling Block I/O client mutating `Media`
        //   (`EXTERNAL SPEC` UEFI Spec §7.1/§13.10).
        Ok(unsafe { *media_ptr })
    }

    /// Opens synchronous `EFI_BLOCK_IO_PROTOCOL` on the same device handle as a fallback when heap
    /// allocation for an async transfer fails.
    fn open_sync_block_io(&self) -> Result<Protocol<'_, BlockIoProtocol>> {
        boot_services_checked(self.efi_entry())
            .and_then(|bs| bs.open_protocol::<BlockIoProtocol>(self.device))
            .map_err(|_| Error::OutOfResources)
    }

    async fn read_blocks_ex_with_config(
        &self,
        lba: u64,
        buffer: &mut UninitSlice,
        mut config: IoConfig,
    ) -> Result<()> {
        let media = self.read_media()?;
        let Some(plan) = TransferPlan::try_new(media, lba, buffer.len(), config.max_chunk_size)?
        else {
            return Ok(());
        };
        // SAFETY:
        // * Contract (`UninitSlice::as_uninit_slice_mut`): caller must never write uninitialized
        //   bytes into the returned `&mut [MaybeUninit<u8>]`.
        // * Evidence: Both paths below only write initialized bytes into `buffer`:
        //   - Sync fallback (`BlockIo::read_blocks`) guarantees per its `# Safety` contract never
        //     to uninitialize bytes and to fill the buffer on `Ok(())`.
        //   - Async path copies from `bounce_buf` into each chunk only after `ReadBlocksEx`
        //     completes with `EFI_STATUS_SUCCESS`, when UEFI Spec §13.10 guarantees firmware has
        //     initialized all `chunk_len` bytes of `bounce_buf`.
        let buffer: &mut [MaybeUninit<u8>] = unsafe { buffer.as_uninit_slice_mut() };

        let Some((plan, mut resources)) = AsyncIoResources::try_new_with_bounce(
            self.efi_entry(),
            plan,
            &mut config.alloc_budget,
        )?
        else {
            // Per UEFI Spec §13.9, synchronous `EFI_BLOCK_IO_PROTOCOL.ReadBlocks` requires
            // `Buffer` to satisfy `Media->IoAlign`; avoid forwarding misaligned caller buffers.
            if !buffer.as_ptr().addr().is_multiple_of(plan.bounce_layout.align()) {
                return Err(Error::OutOfResources);
            }
            return self
                .open_sync_block_io()?
                .read_blocks(plan.media_id, lba, buffer)
                .map_err(Into::into);
        };

        let bounce_ptr = resources.bounce_mut_ptr()?;
        for (chunk_idx, dst_chunk) in buffer.chunks_mut(plan.chunk_len).enumerate() {
            let chunk_lba: u64 = (SafeNum::from(lba)
                + SafeNum::from(chunk_idx) * plan.blocks_per_chunk)
                .try_into()?;
            let chunk_len = dst_chunk.len();
            let mut submit = |token_ptr| {
                // SAFETY:
                // * `efi_call!` checks `read_blocks_ex` is `Some`.
                // * `self.interface_ptr()` points to a live firmware `EfiBlockIo2Protocol`
                //   established by `Protocol::new()` (`INVARIANT`).
                // * `token_ptr` points to the heap-allocated `EfiBlockIo2Token` owned by
                //   `resources`; `bounce_ptr` points to the heap-allocated `bounce_buf` of size
                //   `plan.chunk_len >= chunk_len` aligned to `max(1, media.io_align)`
                //   (`POSTCONDITION` from `AsyncIoResources::try_new_with_bounce`'s
                //   `# Safety-usable invariant`, `INVARIANT`, `LOCAL FACT`). Both stay live until
                //   completion (or forever if dropped/forgotten while in flight).
                unsafe {
                    efi_call!(
                        self.interface().read_blocks_ex,
                        self.interface_ptr(),
                        plan.media_id,
                        chunk_lba,
                        token_ptr,
                        chunk_len,
                        bounce_ptr
                    )
                }
            };
            // SAFETY:
            // * Contract (`AsyncIoResources::submit_and_wait`): `submit` queues one
            //   `EFI_BLOCK_IO2_PROTOCOL.ReadBlocksEx` using `token_ptr` and `bounce_ptr`,
            //   returning `Ok(())` only if firmware queued the read and will complete all writes
            //   to `token_ptr` and `bounce_ptr` before signaling `token.event`, and `Err(_)` only
            //   if firmware rejected the call without retaining them.
            // * Evidence: Per UEFI Spec §13.10 (`EXTERNAL SPEC`), `ReadBlocksEx` either queues the
            //   transfer and writes `token.transaction_status` + `bounce_ptr[..chunk_len]` before
            //   signaling `token.event` (`EFI_SUCCESS`), or rejects synchronously without retaining
            //   `token_ptr` or `bounce_ptr` (error status).
            unsafe { resources.submit_and_wait(&mut submit) }.await?;
            resources.copy_from_bounce(dst_chunk)?;
        }
        Ok(())
    }

    async fn write_blocks_ex_with_config(
        &self,
        lba: u64,
        buffer: &[u8],
        mut config: IoConfig,
    ) -> Result<()> {
        let media = self.read_media()?;
        let Some(plan) = TransferPlan::try_new(media, lba, buffer.len(), config.max_chunk_size)?
        else {
            return Ok(());
        };

        let Some((plan, mut resources)) = AsyncIoResources::try_new_with_bounce(
            self.efi_entry(),
            plan,
            &mut config.alloc_budget,
        )?
        else {
            // Per UEFI Spec §13.9, synchronous `EFI_BLOCK_IO_PROTOCOL.WriteBlocks` requires
            // `Buffer` to satisfy `Media->IoAlign`; avoid forwarding misaligned caller buffers.
            if !buffer.as_ptr().addr().is_multiple_of(plan.bounce_layout.align()) {
                return Err(Error::OutOfResources);
            }
            return self
                .open_sync_block_io()?
                .write_blocks(plan.media_id, lba, buffer)
                .map_err(Into::into);
        };

        for (chunk_idx, src_chunk) in buffer.chunks(plan.chunk_len).enumerate() {
            let chunk_lba: u64 = (SafeNum::from(lba)
                + SafeNum::from(chunk_idx) * plan.blocks_per_chunk)
                .try_into()?;
            let chunk_len = src_chunk.len();
            let bounce_ptr = resources.copy_into_bounce(src_chunk)?;
            let mut submit = |token_ptr| {
                // SAFETY:
                // * `efi_call!` checks `write_blocks_ex` is `Some`.
                // * `self.interface_ptr()` points to a live firmware `EfiBlockIo2Protocol`
                //   established by `Protocol::new()` (`INVARIANT`).
                // * `token_ptr` points to the heap-allocated `EfiBlockIo2Token` owned by
                //   `resources`; `bounce_ptr` points to the heap-allocated `bounce_buf` initialized
                //   with `chunk_len` bytes by `copy_into_bounce` above and aligned to
                //   `max(1, media.io_align)` (`POSTCONDITION` from
                //   `AsyncIoResources::try_new_with_bounce`'s `# Safety-usable invariant`,
                //   `INVARIANT`, `LOCAL FACT`). Both stay live until completion (or forever if
                //   dropped/forgotten while in flight).
                unsafe {
                    efi_call!(
                        self.interface().write_blocks_ex,
                        self.interface_ptr(),
                        plan.media_id,
                        chunk_lba,
                        token_ptr,
                        chunk_len,
                        bounce_ptr
                    )
                }
            };
            // SAFETY:
            // * Contract (`AsyncIoResources::submit_and_wait`): `submit` queues one
            //   `EFI_BLOCK_IO2_PROTOCOL.WriteBlocksEx` using `token_ptr` and `bounce_ptr`,
            //   returning `Ok(())` only if firmware queued the write and will finish reading
            //   `bounce_ptr` and updating `token_ptr` before signaling `token.event`, and `Err(_)`
            //   only if firmware rejected the call without retaining them.
            // * Evidence: Per UEFI Spec §13.10 (`EXTERNAL SPEC`), `WriteBlocksEx` either queues
            //   the write and finishes accessing `bounce_ptr[..chunk_len]` and `token_ptr` before
            //   signaling `token.event`, or fails synchronously without retaining them.
            unsafe { resources.submit_and_wait(&mut submit) }.await?;
        }
        Ok(())
    }

    async fn flush_blocks_ex_with_config(&self, mut config: IoConfig) -> Result<()> {
        let Some(mut resources) =
            AsyncIoResources::try_new(self.efi_entry(), &mut config.alloc_budget)?
        else {
            return self.open_sync_block_io()?.flush_blocks().map_err(Into::into);
        };

        let mut submit = |token_ptr| {
            // SAFETY:
            // * `efi_call!` checks `flush_blocks_ex` is `Some`.
            // * `self.interface_ptr()` points to a live firmware `EfiBlockIo2Protocol` established
            //   by `Protocol::new()` (`INVARIANT`).
            // * `token_ptr` points to the heap-allocated `EfiBlockIo2Token` owned by `resources`,
            //   kept live until completion (or forever if dropped/forgotten while in flight).
            unsafe { efi_call!(self.interface().flush_blocks_ex, self.interface_ptr(), token_ptr) }
        };
        // SAFETY:
        // * Contract (`AsyncIoResources::submit_and_wait`): `submit` queues one
        //   `EFI_BLOCK_IO2_PROTOCOL.FlushBlocksEx` using `token_ptr`, returning `Ok(())` only if
        //   firmware queued the flush and will update `token_ptr` before signaling `token.event`,
        //   and `Err(_)` only if firmware rejected the call without retaining `token_ptr`.
        // * Evidence: Per UEFI Spec §13.10 (`EXTERNAL SPEC`), `FlushBlocksEx` either queues the
        //   flush and updates `token_ptr` before signaling `token.event`, or fails synchronously
        //   without retaining `token_ptr`.
        unsafe { resources.submit_and_wait(&mut submit) }.await
    }

    /// Wraps `EfiBlockIo2Protocol.read_blocks_ex`.
    ///
    /// Reads `media_id`, `block_size`, and `io_align` once upfront under `TPL_CALLBACK`, transfers
    /// data in bounded aligned bounce-buffer chunks (halving the bounce buffer down to a single
    /// block on allocation failure) reusing a single `EFI_EVENT` across chunks and
    /// `EFI_OUT_OF_RESOURCES` retries, and falls back to synchronous `EFI_BLOCK_IO_PROTOCOL` if
    /// heap allocation still fails and `buffer` satisfies `media.io_align`. Dropping or forgetting
    /// the returned future while a transfer is in flight intentionally leaks the active event,
    /// token, and bounce buffer rather than freeing live DMA memory or touching the caller's
    /// buffer.
    ///
    /// Callers using `unsafe` TPL-raising APIs must ensure current TPL is `<= EFI_TPL_CALLBACK`
    /// (always satisfied by safe `libefi` callers running at `EFI_TPL_APPLICATION`).
    pub async fn read_blocks_ex<'a>(
        &self,
        lba: u64,
        buffer: impl Into<&'a mut UninitSlice>,
    ) -> Result<()> {
        self.read_blocks_ex_with_config(lba, buffer.into(), IoConfig::DEFAULT).await
    }

    /// Wraps `EfiBlockIo2Protocol.write_blocks_ex`.
    ///
    /// Reads `media_id`, `block_size`, and `io_align` once upfront under `TPL_CALLBACK`, transfers
    /// data in bounded aligned bounce-buffer chunks (halving the bounce buffer down to a single
    /// block on allocation failure) reusing a single `EFI_EVENT` across chunks and
    /// `EFI_OUT_OF_RESOURCES` retries, and falls back to synchronous `EFI_BLOCK_IO_PROTOCOL` if
    /// heap allocation still fails and `buffer` satisfies `media.io_align`. Dropping or forgetting
    /// the returned future while a transfer is in flight intentionally leaks the active event,
    /// token, and bounce buffer rather than freeing live DMA memory.
    ///
    /// Callers using `unsafe` TPL-raising APIs must ensure current TPL is `<= EFI_TPL_CALLBACK`
    /// (always satisfied by safe `libefi` callers running at `EFI_TPL_APPLICATION`).
    pub async fn write_blocks_ex(&self, lba: u64, buffer: &mut [u8]) -> Result<()> {
        self.write_blocks_ex_with_config(lba, buffer, IoConfig::DEFAULT).await
    }

    /// Wraps `EFI_BLOCK_IO2_PROTOCOL.flush_blocks_ex()`.
    ///
    /// Reuses a single `EFI_EVENT` and heap token across `EFI_OUT_OF_RESOURCES` retries, and falls
    /// back to synchronous `EFI_BLOCK_IO_PROTOCOL.FlushBlocks()` if heap allocation fails.
    /// Dropping or forgetting the returned future while a flush is in flight intentionally leaks
    /// the active event and token rather than freeing live firmware state.
    ///
    /// Callers using `unsafe` TPL-raising APIs must ensure current TPL is `<= EFI_TPL_CALLBACK`
    /// (always satisfied by safe `libefi` callers running at `EFI_TPL_APPLICATION`).
    pub async fn flush_blocks_ex(&self) -> Result<()> {
        self.flush_blocks_ex_with_config(IoConfig::DEFAULT).await
    }

    /// Wraps `EFI_BLOCK_IO2_PROTOCOL.reset()`
    pub fn reset(&self, extended_verification: bool) -> Result<()> {
        // SAFETY:
        // * `efi_call!` checks `reset` is `Some`.
        // * `self.interface_ptr()` points to a valid `EfiBlockIo2Protocol` established by
        //   `Protocol::new()`, outlives the synchronous call, and is not retained by firmware.
        unsafe { efi_call!(self.interface().reset, self.interface_ptr(), extended_verification) }
    }

    /// Gets a copy of the `EFI_BLOCK_IO2_PROTOCOL.Media` structure under an `EFI_TPL_CALLBACK`
    /// critical section.
    ///
    /// Callers using `unsafe` TPL-raising APIs must ensure current TPL is `<= EFI_TPL_CALLBACK`
    /// (always satisfied by safe `libefi` callers running at `EFI_TPL_APPLICATION`).
    pub fn media(&self) -> Result<EfiBlockIoMedia> {
        self.read_media()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        protocol::block_io2::resources::AllocBudget,
        test::{as_efi_handle, efi_call_traces, run_test, run_test_with_mock_protocol},
        DeviceHandle,
    };
    use core::{
        ffi::c_void,
        mem::{align_of, offset_of, size_of},
        pin::pin,
        ptr::NonNull,
    };
    use efi_types::{
        EfiBlockIo2Token, EfiBlockIoProtocol, EfiBootService, EfiEvent, EfiStatus, EfiSystemTable,
        EfiTpl, EFI_BLOCK_IO_PROTOCOL_REVISION, EFI_STATUS_DEVICE_ERROR,
        EFI_STATUS_INVALID_PARAMETER, EFI_STATUS_MEDIA_CHANGED, EFI_STATUS_NOT_FOUND,
        EFI_STATUS_NOT_READY, EFI_STATUS_OUT_OF_RESOURCES, EFI_STATUS_SUCCESS,
        EFI_STATUS_WRITE_PROTECTED, EFI_TPL_APPLICATION, EFI_TPL_CALLBACK,
    };
    use gbl_async::poll;
    use std::{
        cell::RefCell,
        collections::VecDeque,
        panic::{catch_unwind, AssertUnwindSafe},
    };

    const MEDIA_ID: u32 = 7;
    const BLOCK_SIZE: u32 = 8;
    const TEST_LBA: u64 = 42;
    const TEST_EVENT: EfiEvent = 0xdead_beefusize as EfiEvent;
    const TEST_PAYLOAD: [u8; 8] = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct RecordedCall {
        media_id: u32,
        lba: u64,
        buffer_size: usize,
        token_addr: usize,
        buffer_addr: usize,
    }

    struct PendingDma {
        token: *mut EfiBlockIo2Token,
        buffer: *mut u8,
        len: usize,
        fill_byte: u8,
    }

    #[derive(Default)]
    struct MockBlockIo2State {
        statuses: VecDeque<EfiStatus>,
        tx_statuses: VecDeque<EfiStatus>,
        calls: Vec<RecordedCall>,
        read_pattern: Option<fn(u64, usize) -> u8>,
        written: Vec<(u64, Vec<u8>)>,
        spurious_signal_on_error: bool,
        defer_dma: bool,
        pending_dma: Option<PendingDma>,
    }

    struct MockSyncBlockIoState {
        read_calls: Vec<(u32, u64, usize)>,
        write_calls: Vec<(u32, u64, Vec<u8>)>,
        flush_calls: usize,
        status: EfiStatus,
    }

    impl Default for MockSyncBlockIoState {
        fn default() -> Self {
            Self {
                read_calls: Vec::new(),
                write_calls: Vec::new(),
                flush_calls: 0,
                status: EFI_STATUS_SUCCESS,
            }
        }
    }

    thread_local! {
        static MOCK_BLOCK_IO2: RefCell<MockBlockIo2State> = RefCell::new(Default::default());
        static MOCK_SYNC_BLOCK_IO: RefCell<MockSyncBlockIoState> = RefCell::new(Default::default());
    }

    fn default_media() -> EfiBlockIoMedia {
        EfiBlockIoMedia { media_id: MEDIA_ID, block_size: BLOCK_SIZE, ..Default::default() }
    }

    fn setup_mock_state(statuses: impl Into<VecDeque<EfiStatus>>) {
        let statuses = statuses.into();
        let expected_checks = statuses.iter().filter(|&&s| s == EFI_STATUS_SUCCESS).count();
        MOCK_BLOCK_IO2.with(|s| {
            *s.borrow_mut() = MockBlockIo2State { statuses, ..Default::default() };
        });
        MOCK_SYNC_BLOCK_IO.with(|s| {
            *s.borrow_mut() =
                MockSyncBlockIoState { status: EFI_STATUS_SUCCESS, ..Default::default() };
        });
        efi_call_traces().with(|traces| {
            let mut traces = traces.borrow_mut();
            traces.create_event_trace.outputs = VecDeque::from([TEST_EVENT]);
            traces.check_event_trace.outputs =
                VecDeque::from(vec![EFI_STATUS_INVALID_PARAMETER; expected_checks]);
        });
    }

    /// Simulates UEFI signaling the single notification event registered in `create_event_trace`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `efi_call_traces()`'s `create_event_trace.inputs[0]` holds an
    /// event registered via `CreateEvent` whose `notify_fn` is `Some(mark_complete_cb)` and whose
    /// `notify_ctx` (`inputs[0].3`) satisfies the `# Safety` contract of `mark_complete_cb` (i.e.
    /// points to a live, aligned, initialized `AtomicBool` with no active `&mut AtomicBool`).
    unsafe fn signal_created_event() {
        let (notify_fn, notify_ctx) = efi_call_traces().with(|traces| {
            let traces = traces.borrow();
            let inputs = &traces.create_event_trace.inputs;
            assert_eq!(inputs.len(), 1);
            (inputs[0].2.unwrap(), inputs[0].3)
        });
        // SAFETY:
        // * Contract (`mark_complete_cb` `# Safety`): `notify_ctx` must be null or point to a
        //   live, aligned, initialized `AtomicBool` with no active `&mut AtomicBool`.
        // * Evidence: Discharged by this function's `# Safety` precondition (`PRECONDITION`); the
        //   `traces` borrow ended above.
        unsafe { notify_fn(TEST_EVENT, notify_ctx) };
    }

    /// Writes `status` to `(*token).transaction_status` via raw byte-offset projection without
    /// forming an `&mut EfiBlockIo2Token` reference.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `token` is non-null, properly aligned for `EfiBlockIo2Token`,
    /// valid for writes to its `transaction_status` field, and has no concurrent conflicting
    /// accesses for the duration of this write.
    unsafe fn write_token_status(token: *mut EfiBlockIo2Token, status: EfiStatus) {
        let status_ptr = token
            .cast::<u8>()
            .wrapping_byte_add(offset_of!(EfiBlockIo2Token, transaction_status))
            .cast::<EfiStatus>();
        // SAFETY:
        // * Contract (`ptr::write`): `status_ptr` must be valid for writes of
        //   `size_of::<EfiStatus>()` bytes and properly aligned for `EfiStatus`.
        // * Evidence: Discharged by `# Safety` (`PRECONDITION`) together with `offset_of!`
        //   preserving alignment and in-bounds provenance within `EfiBlockIo2Token`.
        unsafe { status_ptr.write(status) };
    }

    /// Simulates late UEFI firmware DMA completing into the captured heap token and bounce buffer,
    /// then signals the registered completion event.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `MOCK_BLOCK_IO2.pending_dma` holds a leaked/live in-flight
    /// `(token, buffer, len)` from an active async transfer with no concurrent Rust references,
    /// and that `create_event_trace.inputs[0]` satisfies [`signal_created_event`]'s `# Safety`.
    unsafe fn complete_pending_dma() {
        let dma = MOCK_BLOCK_IO2.with(|s| s.borrow_mut().pending_dma.take().unwrap());
        if !dma.buffer.is_null() && dma.len > 0 {
            // SAFETY:
            // * Contract (`ptr::write_bytes`): `dma.buffer` must be valid for writes of `dma.len`
            //   bytes and properly aligned for `u8` (1).
            // * Evidence: Discharged by this function's `# Safety` precondition (`PRECONDITION`).
            unsafe { core::ptr::write_bytes(dma.buffer, dma.fill_byte, dma.len) };
        }
        // SAFETY:
        // * Contract (`write_token_status`): `dma.token` must be non-null, aligned, valid for
        //   writes to `transaction_status`, and unaliased.
        // * Evidence: Discharged by this function's `# Safety` precondition (`PRECONDITION`).
        unsafe { write_token_status(dma.token, EFI_STATUS_SUCCESS) };
        // SAFETY: Discharged by this function's `# Safety` precondition (`PRECONDITION`).
        unsafe { signal_created_event() };
    }

    fn assert_event_counts(created: usize, closed: &[EfiEvent]) {
        efi_call_traces().with(|traces| {
            let traces = traces.borrow();
            assert_eq!(traces.create_event_trace.inputs.len(), created);
            assert_eq!(traces.close_event_trace.inputs, closed);
        });
    }

    fn assert_tpl_locked_once() {
        efi_call_traces().with(|traces| {
            let tpl = &traces.borrow().tpl_trace;
            assert_eq!(tpl.raises, VecDeque::from([(EFI_TPL_CALLBACK, EFI_TPL_APPLICATION)]));
            assert_eq!(tpl.restores, VecDeque::from([EFI_TPL_APPLICATION]));
            assert!(tpl.tpl_stack.is_empty());
        });
    }

    fn remaining_check_events() -> usize {
        efi_call_traces().with(|traces| traces.borrow().check_event_trace.outputs.len())
    }

    /// # Safety
    ///
    /// The caller must ensure for the duration of this call that:
    /// 1. `token` is non-null, properly aligned for `EfiBlockIo2Token`, initialized to a
    ///    bit-valid `EfiBlockIo2Token`, and exclusively accessible for reads and writes.
    /// 2. `buffer` is non-null, valid for writes of `buffer_size` bytes within a single allocated
    ///    object, and disjoint from `token`.
    /// 3. When `MOCK_BLOCK_IO2` has `spurious_signal_on_error` enabled and the next queued status
    ///    is not `EFI_STATUS_SUCCESS`, `create_event_trace.inputs[0]` satisfies
    ///    [`signal_created_event`]'s `# Safety` contract.
    unsafe extern "efiapi" fn mock_read_blocks_ex(
        _: *mut EfiBlockIo2Protocol,
        media_id: u32,
        lba: u64,
        token: *mut EfiBlockIo2Token,
        buffer_size: usize,
        buffer: *mut c_void,
    ) -> EfiStatus {
        let token_addr = token as usize;
        let buffer_addr = buffer as usize;
        // SAFETY:
        // * Contract (`ptr::read`): `token` must be non-null, aligned for `EfiBlockIo2Token`, and
        //   valid for reads of an initialized bit-valid `EfiBlockIo2Token` (`Copy`).
        // * Evidence: Discharged by `# Safety` clause (1) (`PRECONDITION`); reading by value
        //   avoids holding a `Unique` `&mut` borrow across the `defer_dma` branch.
        let initial_token = unsafe { token.read() };
        assert_eq!(initial_token.event, TEST_EVENT);
        assert_eq!(initial_token.transaction_status, EFI_STATUS_NOT_READY);

        let (status, signal_error) = MOCK_BLOCK_IO2.with(|s| {
            let mut s = s.borrow_mut();
            s.calls.push(RecordedCall { media_id, lba, buffer_size, token_addr, buffer_addr });
            let status = s.statuses.pop_front().unwrap();
            if status == EFI_STATUS_SUCCESS {
                if s.defer_dma {
                    s.pending_dma = Some(PendingDma {
                        token,
                        buffer: buffer.cast::<u8>(),
                        len: buffer_size,
                        fill_byte: 0xCC,
                    });
                } else {
                    if let Some(pattern) = s.read_pattern {
                        // SAFETY:
                        // * Contract (`slice::from_raw_parts_mut`): `buffer` must be non-null,
                        //   aligned for `MaybeUninit<u8>` (1), valid for writes of `buffer_size`
                        //   bytes within one allocation (`buffer_size <= isize::MAX`), and
                        //   unaliased for the slice's lifetime.
                        // * Evidence: Discharged by `# Safety` clause (2) (`PRECONDITION`);
                        //   `MaybeUninit<u8>` requires no prior initialization.
                        let dst = unsafe {
                            core::slice::from_raw_parts_mut(
                                buffer.cast::<MaybeUninit<u8>>(),
                                buffer_size,
                            )
                        };
                        for (i, byte) in dst.iter_mut().enumerate() {
                            byte.write(pattern(lba, i));
                        }
                    } else {
                        assert_eq!(buffer_size, TEST_PAYLOAD.len());
                        // SAFETY:
                        // * Contract (`ptr::copy_nonoverlapping`): `TEST_PAYLOAD` is valid for
                        //   reads of `buffer_size` bytes, `buffer` is valid for writes of
                        //   `buffer_size` bytes, both `u8`-aligned, and non-overlapping.
                        // * Evidence: `assert_eq!(buffer_size, TEST_PAYLOAD.len())` above
                        //   (`LOCAL FACT`) and `# Safety` clause (2) (`PRECONDITION`).
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                TEST_PAYLOAD.as_ptr(),
                                buffer.cast::<u8>(),
                                buffer_size,
                            );
                        }
                    }
                    let tx_status = s.tx_statuses.pop_front().unwrap_or(EFI_STATUS_SUCCESS);
                    // SAFETY: Discharged by `# Safety` clause (1) (`PRECONDITION`).
                    unsafe { write_token_status(token, tx_status) };
                }
                (status, false)
            } else {
                // Dirty `transaction_status` to verify retries reset it to `NOT_READY`.
                // SAFETY: Discharged by `# Safety` clause (1) (`PRECONDITION`).
                unsafe { write_token_status(token, status) };
                (status, s.spurious_signal_on_error)
            }
        });
        if signal_error {
            // SAFETY: `signal_error` is `true` only when status != `EFI_STATUS_SUCCESS` and
            // `spurious_signal_on_error` is set; `s` borrow has ended and no `&mut` to `token`
            // exists, so `# Safety` clause (3) discharges `signal_created_event`.
            unsafe { signal_created_event() };
        }
        status
    }

    /// # Safety
    ///
    /// The caller must ensure for the duration of this call that:
    /// 1. `token` is non-null, properly aligned for `EfiBlockIo2Token`, initialized to a
    ///    bit-valid `EfiBlockIo2Token`, and exclusively accessible for reads and writes.
    /// 2. `buffer` is non-null, valid for reads of `buffer_size` initialized bytes within a single
    ///    allocated object (`buffer_size <= isize::MAX as usize`), unmutated during this call, and
    ///    disjoint from `token`.
    unsafe extern "efiapi" fn mock_write_blocks_ex(
        _: *mut EfiBlockIo2Protocol,
        media_id: u32,
        lba: u64,
        token: *mut EfiBlockIo2Token,
        buffer_size: usize,
        buffer: *const c_void,
    ) -> EfiStatus {
        let token_addr = token as usize;
        let buffer_addr = buffer as usize;
        // SAFETY:
        // * Contract (`ptr::read`): `token` must be non-null, aligned for `EfiBlockIo2Token`, and
        //   valid for reads of an initialized bit-valid `EfiBlockIo2Token` (`Copy`).
        // * Evidence: Discharged by `# Safety` clause (1) (`PRECONDITION`); reading by value
        //   avoids holding a `Unique` `&mut` borrow across the `defer_dma` branch.
        let initial_token = unsafe { token.read() };
        assert_eq!(initial_token.event, TEST_EVENT);
        assert_eq!(initial_token.transaction_status, EFI_STATUS_NOT_READY);

        MOCK_BLOCK_IO2.with(|s| {
            let mut s = s.borrow_mut();
            s.calls.push(RecordedCall { media_id, lba, buffer_size, token_addr, buffer_addr });
            let status = s.statuses.pop_front().unwrap();
            if status == EFI_STATUS_SUCCESS {
                if s.defer_dma {
                    s.pending_dma =
                        Some(PendingDma { token, buffer: null_mut(), len: 0, fill_byte: 0 });
                } else {
                    // SAFETY:
                    // * Contract (`slice::from_raw_parts`): `buffer` must be non-null,
                    //   `u8`-aligned, valid for reads of `buffer_size` initialized bytes within
                    //   one allocated object (`buffer_size <= isize::MAX`), and unmutated for the
                    //   returned slice's lifetime.
                    // * Evidence: Discharged by `# Safety` clause (2) (`PRECONDITION`); the slice
                    //   ends before `token` is written and is disjoint from `token`.
                    let bytes =
                        unsafe { core::slice::from_raw_parts(buffer.cast::<u8>(), buffer_size) };
                    s.written.push((lba, bytes.to_vec()));
                    let tx_status = s.tx_statuses.pop_front().unwrap_or(EFI_STATUS_SUCCESS);
                    // SAFETY: Discharged by `# Safety` clause (1) (`PRECONDITION`).
                    unsafe { write_token_status(token, tx_status) };
                }
            } else {
                // SAFETY: Discharged by `# Safety` clause (1) (`PRECONDITION`).
                unsafe { write_token_status(token, status) };
            }
            status
        })
    }

    /// # Safety
    ///
    /// The caller must ensure for the duration of this call that `token` is non-null, properly
    /// aligned for `EfiBlockIo2Token`, initialized to a bit-valid `EfiBlockIo2Token`, and
    /// exclusively accessible for reads and writes.
    unsafe extern "efiapi" fn mock_flush_blocks_ex(
        _: *mut EfiBlockIo2Protocol,
        token: *mut EfiBlockIo2Token,
    ) -> EfiStatus {
        let token_addr = token as usize;
        // SAFETY:
        // * Contract (`ptr::read`): `token` must be non-null, aligned for `EfiBlockIo2Token`, and
        //   valid for reads of an initialized bit-valid `EfiBlockIo2Token` (`Copy`).
        // * Evidence: Discharged by this function's `# Safety` precondition (`PRECONDITION`);
        //   reading by value avoids holding a `Unique` `&mut` borrow across the `defer_dma`
        //   branch.
        let initial_token = unsafe { token.read() };
        assert_eq!(initial_token.event, TEST_EVENT);
        assert_eq!(initial_token.transaction_status, EFI_STATUS_NOT_READY);

        MOCK_BLOCK_IO2.with(|s| {
            let mut s = s.borrow_mut();
            s.calls.push(RecordedCall {
                media_id: 0,
                lba: 0,
                buffer_size: 0,
                token_addr,
                buffer_addr: 0,
            });
            let status = s.statuses.pop_front().unwrap();
            if status == EFI_STATUS_SUCCESS {
                if s.defer_dma {
                    s.pending_dma =
                        Some(PendingDma { token, buffer: null_mut(), len: 0, fill_byte: 0 });
                } else {
                    let tx_status = s.tx_statuses.pop_front().unwrap_or(EFI_STATUS_SUCCESS);
                    // SAFETY: Discharged by this function's `# Safety` precondition
                    // (`PRECONDITION`).
                    unsafe { write_token_status(token, tx_status) };
                }
            } else {
                // SAFETY: Discharged by this function's `# Safety` precondition (`PRECONDITION`).
                unsafe { write_token_status(token, status) };
            }
            status
        })
    }

    /// # Safety
    ///
    /// The caller must ensure `buffer` is non-null and valid for writes of `buffer_size` bytes
    /// within a single allocated object (`buffer_size <= isize::MAX as usize`) for the duration of
    /// this call.
    unsafe extern "efiapi" fn mock_sync_read_blocks(
        _: *mut EfiBlockIoProtocol,
        media_id: u32,
        lba: u64,
        buffer_size: usize,
        buffer: *mut c_void,
    ) -> EfiStatus {
        MOCK_SYNC_BLOCK_IO.with(|s| {
            let mut s = s.borrow_mut();
            s.read_calls.push((media_id, lba, buffer_size));
            if s.status == EFI_STATUS_SUCCESS {
                // SAFETY:
                // * Contract (`slice::from_raw_parts_mut`): `buffer` must be non-null,
                //   aligned for `MaybeUninit<u8>` (1), valid for writes of `buffer_size` bytes
                //   within one allocated object (`buffer_size <= isize::MAX`), and unaliased.
                // * Evidence: Discharged by this function's `# Safety` precondition
                //   (`PRECONDITION`).
                let dst = unsafe {
                    core::slice::from_raw_parts_mut(buffer.cast::<MaybeUninit<u8>>(), buffer_size)
                };
                for (i, byte) in dst.iter_mut().enumerate() {
                    byte.write(TEST_PAYLOAD[i % TEST_PAYLOAD.len()]);
                }
            }
            s.status
        })
    }

    /// # Safety
    ///
    /// The caller must ensure `buffer` is non-null and valid for reads of `buffer_size`
    /// initialized bytes within a single allocated object (`buffer_size <= isize::MAX as usize`)
    /// for the duration of this call.
    unsafe extern "efiapi" fn mock_sync_write_blocks(
        _: *mut EfiBlockIoProtocol,
        media_id: u32,
        lba: u64,
        buffer_size: usize,
        buffer: *mut c_void,
    ) -> EfiStatus {
        MOCK_SYNC_BLOCK_IO.with(|s| {
            let mut s = s.borrow_mut();
            // SAFETY:
            // * Contract (`slice::from_raw_parts`): `buffer` must be non-null, `u8`-aligned (1),
            //   valid for reads of `buffer_size` initialized bytes within one allocated object
            //   (`buffer_size <= isize::MAX`), and unmutated during this borrow.
            // * Evidence: Discharged by this function's `# Safety` precondition (`PRECONDITION`).
            let bytes = unsafe { core::slice::from_raw_parts(buffer.cast::<u8>(), buffer_size) };
            s.write_calls.push((media_id, lba, bytes.to_vec()));
            s.status
        })
    }

    extern "efiapi" fn mock_sync_flush_blocks(_: *mut EfiBlockIoProtocol) -> EfiStatus {
        MOCK_SYNC_BLOCK_IO.with(|s| {
            let mut s = s.borrow_mut();
            s.flush_calls += 1;
            s.status
        })
    }

    fn mock_sync_block_io_protocol() -> EfiBlockIoProtocol {
        EfiBlockIoProtocol {
            revision: EFI_BLOCK_IO_PROTOCOL_REVISION,
            read_blocks: Some(mock_sync_read_blocks),
            write_blocks: Some(mock_sync_write_blocks),
            flush_blocks: Some(mock_sync_flush_blocks),
            ..Default::default()
        }
    }

    #[test]
    fn read_blocks_ex_retries_out_of_resources_with_single_event_token_and_bounce() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            setup_mock_state([
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_SUCCESS,
            ]);
            let mut buf = [0u8; TEST_PAYLOAD.len()];
            {
                let mut fut = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)));

                // Two `OutOfResources` responses yield `Pending` without calling
                // `CheckEvent(NULL)` while reusing one event.
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(remaining_check_events(), 1);
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(remaining_check_events(), 1);

                // Third attempt queues I/O (`EFI_STATUS_SUCCESS`) and waits on the same event.
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(remaining_check_events(), 0);

                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
                assert_event_counts(1, &[TEST_EVENT]);
            }
            assert_eq!(buf, TEST_PAYLOAD);
            assert_tpl_locked_once();
            MOCK_BLOCK_IO2.with(|s| {
                let calls = &s.borrow().calls;
                assert_eq!(calls.len(), 3);
                // Same cached `media_id`, LBA, heap token, and bounce buffer across all retries.
                assert!(calls.iter().all(|c| {
                    c.media_id == MEDIA_ID
                        && c.lba == TEST_LBA
                        && c.token_addr == calls[0].token_addr
                        && c.buffer_addr == calls[0].buffer_addr
                        && c.buffer_addr != buf.as_ptr() as usize
                }));
            });
        });
    }

    #[test]
    fn write_blocks_ex_retries_out_of_resources_with_single_event_token_and_bounce() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            setup_mock_state([
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_SUCCESS,
            ]);
            let mut buf = TEST_PAYLOAD;
            {
                let mut fut = pin!(proto.write_blocks_ex(TEST_LBA, &mut buf));

                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(remaining_check_events(), 0);

                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
                assert_event_counts(1, &[TEST_EVENT]);
            }
            assert_tpl_locked_once();
            MOCK_BLOCK_IO2.with(|s| {
                let s = s.borrow();
                assert_eq!(s.written, vec![(TEST_LBA, TEST_PAYLOAD.to_vec())]);
                assert_eq!(s.calls.len(), 3);
                assert!(s.calls.iter().all(|c| {
                    c.media_id == MEDIA_ID
                        && c.lba == TEST_LBA
                        && c.token_addr == s.calls[0].token_addr
                        && c.buffer_addr == s.calls[0].buffer_addr
                        && c.buffer_addr != buf.as_ptr() as usize
                }));
            });
        });
    }

    #[test]
    fn flush_blocks_ex_retries_out_of_resources_with_single_event_and_token() {
        let c_interface = EfiBlockIo2Protocol {
            flush_blocks_ex: Some(mock_flush_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            setup_mock_state([
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_SUCCESS,
            ]);
            let mut fut = pin!(proto.flush_blocks_ex());

            assert_eq!(poll(&mut fut), None);
            assert_event_counts(1, &[]);
            assert_eq!(poll(&mut fut), None);
            assert_event_counts(1, &[]);
            assert_eq!(poll(&mut fut), None);
            assert_event_counts(1, &[]);
            assert_eq!(remaining_check_events(), 0);

            // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
            // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
            // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
            // never forms `&mut AtomicBool`.
            unsafe { signal_created_event() };
            assert_eq!(poll(&mut fut), Some(Ok(())));
            assert_event_counts(1, &[TEST_EVENT]);
            MOCK_BLOCK_IO2.with(|s| {
                let calls = &s.borrow().calls;
                assert_eq!(calls.len(), 3);
                assert!(calls.iter().all(|c| c.token_addr == calls[0].token_addr));
            });
        });
    }

    #[test]
    fn non_out_of_resources_errors_return_immediately_and_close_event() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            flush_blocks_ex: Some(mock_flush_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // Immediate non-`OutOfResources` failure on `read_blocks_ex`.
            setup_mock_state([EFI_STATUS_DEVICE_ERROR]);
            let mut buf = [0u8; TEST_PAYLOAD.len()];
            let mut read_fut = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)));
            assert_eq!(poll(&mut read_fut), Some(Err(Error::DeviceError)));
            assert_event_counts(1, &[TEST_EVENT]);

            // Non-`OutOfResources` failure after an `OutOfResources` retry on `write_blocks_ex`.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_OUT_OF_RESOURCES, EFI_STATUS_WRITE_PROTECTED]);
            let mut write_buf = TEST_PAYLOAD;
            let mut write_fut = pin!(proto.write_blocks_ex(TEST_LBA, &mut write_buf));
            assert_eq!(poll(&mut write_fut), None);
            assert_event_counts(1, &[]);
            assert_eq!(remaining_check_events(), 0);
            assert_eq!(poll(&mut write_fut), Some(Err(Error::WriteProtected)));
            assert_event_counts(1, &[TEST_EVENT]);

            // Immediate non-`OutOfResources` failure on `flush_blocks_ex`.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_DEVICE_ERROR]);
            let mut flush_fut = pin!(proto.flush_blocks_ex());
            assert_eq!(poll(&mut flush_fut), Some(Err(Error::DeviceError)));
            assert_event_counts(1, &[TEST_EVENT]);
        });
    }

    #[test]
    fn dropping_pending_future_during_out_of_resources_backoff_closes_event() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            setup_mock_state([EFI_STATUS_OUT_OF_RESOURCES, EFI_STATUS_OUT_OF_RESOURCES]);
            let mut buf = [0u8; TEST_PAYLOAD.len()];
            {
                let mut fut = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)));
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(remaining_check_events(), 0);

                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(remaining_check_events(), 0);
                // Dropping while backed off on `OutOfResources` (`in_flight == false`) closes
                // `TEST_EVENT` once cleanly without panicking.
            }
            assert_event_counts(1, &[TEST_EVENT]);
            assert_eq!(MOCK_BLOCK_IO2.with(|s| s.borrow().calls.len()), 2);
        });
    }

    #[test]
    fn spurious_event_signal_on_out_of_resources_is_cleared_before_retry() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            setup_mock_state([
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_OUT_OF_RESOURCES,
                EFI_STATUS_SUCCESS,
            ]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().spurious_signal_on_error = true);
            // Allow one extra wait poll after `EFI_STATUS_SUCCESS` to prove the future stays
            // `Pending` until the real completion signal arrives.
            efi_call_traces().with(|traces| {
                traces
                    .borrow_mut()
                    .check_event_trace
                    .outputs
                    .push_back(EFI_STATUS_INVALID_PARAMETER);
            });

            let mut buf = [0u8; TEST_PAYLOAD.len()];
            {
                let mut fut = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)));

                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);

                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_event_counts(1, &[]);

                // Third attempt returns `EFI_STATUS_SUCCESS`: stale signals must have been cleared
                // so waiting still blocks across polls until the real completion signal.
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(remaining_check_events(), 0);

                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
                assert_event_counts(1, &[TEST_EVENT]);
            }
            assert_eq!(buf, TEST_PAYLOAD);
            assert_eq!(MOCK_BLOCK_IO2.with(|s| s.borrow().calls.len()), 3);
        });
    }

    #[test]
    fn media_id_is_cached_once_before_retries_and_chunks() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // 2 chunks of 8 bytes each; chunk 0 hits `OutOfResources` before succeeding.
            setup_mock_state([EFI_STATUS_OUT_OF_RESOURCES, EFI_STATUS_SUCCESS, EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| {
                s.borrow_mut().read_pattern = Some(|lba, i| (lba as u8) ^ (i as u8));
            });
            let mut buf = [0u8; 16];
            let config = IoConfig { max_chunk_size: 8, alloc_budget: AllocBudget::UNLIMITED };
            {
                let mut fut = pin!(proto.read_blocks_ex_with_config(
                    TEST_LBA,
                    UninitSlice::new(&mut buf),
                    config,
                ));
                assert_eq!(poll(&mut fut), None);
                // Mutate firmware `media.media_id` mid-retry.
                // SAFETY: `proto.interface().media` points to our local `media` with no active
                // reference between `poll` calls.
                unsafe { (*proto.interface().media).media_id = MEDIA_ID + 1 };
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                // Chunk 0 finishes, chunk 1 submits (`Pending`); mutate `media_id` again.
                // SAFETY: `proto.interface().media` points to local `media`, unborrowed here.
                unsafe { (*proto.interface().media).media_id = MEDIA_ID + 2 };
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_event_counts(1, &[TEST_EVENT]);
            assert_tpl_locked_once();
            MOCK_BLOCK_IO2.with(|s| {
                let calls = &s.borrow().calls;
                assert_eq!(calls.len(), 3);
                assert!(calls.iter().all(|c| c.media_id == MEDIA_ID));
            });

            // Repeat for `write_blocks_ex` with updated starting `media_id = MEDIA_ID + 2`.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_OUT_OF_RESOURCES, EFI_STATUS_SUCCESS]);
            let mut write_buf = TEST_PAYLOAD;
            {
                let mut fut = pin!(proto.write_blocks_ex(TEST_LBA, &mut write_buf));
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `proto.interface().media` points to local `media`, unborrowed here.
                unsafe { (*proto.interface().media).media_id = MEDIA_ID + 99 };
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_tpl_locked_once();
            MOCK_BLOCK_IO2.with(|s| {
                let calls = &s.borrow().calls;
                assert_eq!(calls.len(), 2);
                assert!(calls.iter().all(|c| c.media_id == MEDIA_ID + 2));
            });
        });
    }

    #[test]
    fn multi_chunk_read_and_write_reuse_single_event_and_advance_lba() {
        let mut media = EfiBlockIoMedia { media_id: MEDIA_ID, block_size: 4, ..Default::default() };
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // `max_chunk_size = 10` rounds down to 8 bytes (2 blocks of 4B).
            // 20-byte buffer => 3 chunks: 8B @ LBA 42, 8B @ LBA 44, 4B @ LBA 46 (non-multiple).
            let config = IoConfig { max_chunk_size: 10, alloc_budget: AllocBudget::UNLIMITED };
            setup_mock_state([EFI_STATUS_SUCCESS, EFI_STATUS_SUCCESS, EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| {
                s.borrow_mut().read_pattern = Some(|lba, i| ((lba as u8) << 4) | (i as u8));
            });
            let mut read_buf = [0u8; 20];
            {
                let mut fut = pin!(proto.read_blocks_ex_with_config(
                    TEST_LBA,
                    UninitSlice::new(&mut read_buf),
                    config,
                ));
                for _ in 0..3 {
                    assert_eq!(poll(&mut fut), None);
                    // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                    // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed
                    // so `state.complete` remains live, aligned, and initialized, and
                    // `AsyncIoResources` never forms `&mut AtomicBool`.
                    unsafe { signal_created_event() };
                }
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_event_counts(1, &[TEST_EVENT]);
            let expected: Vec<u8> = (0..8)
                .map(|i| ((TEST_LBA as u8) << 4) | i)
                .chain((0..8).map(|i| (((TEST_LBA + 2) as u8) << 4) | i))
                .chain((0..4).map(|i| (((TEST_LBA + 4) as u8) << 4) | i))
                .collect();
            assert_eq!(read_buf.as_slice(), expected.as_slice());
            MOCK_BLOCK_IO2.with(|s| {
                let calls = &s.borrow().calls;
                assert_eq!(calls.len(), 3);
                assert_eq!(
                    calls.iter().map(|c| (c.lba, c.buffer_size)).collect::<Vec<_>>(),
                    vec![(TEST_LBA, 8), (TEST_LBA + 2, 8), (TEST_LBA + 4, 4)]
                );
                assert!(calls.iter().all(|c| {
                    c.token_addr == calls[0].token_addr && c.buffer_addr == calls[0].buffer_addr
                }));
            });

            // Exact chunk-multiple write: 16 bytes => 2 chunks of 8B @ LBA 42, 44.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS, EFI_STATUS_SUCCESS]);
            let write_buf: Vec<u8> = (0u8..16).collect();
            {
                let mut fut = pin!(proto.write_blocks_ex_with_config(TEST_LBA, &write_buf, config));
                for _ in 0..2 {
                    assert_eq!(poll(&mut fut), None);
                    // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                    // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed
                    // so `state.complete` remains live, aligned, and initialized, and
                    // `AsyncIoResources` never forms `&mut AtomicBool`.
                    unsafe { signal_created_event() };
                }
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_event_counts(1, &[TEST_EVENT]);
            MOCK_BLOCK_IO2.with(|s| {
                let s = s.borrow();
                assert_eq!(
                    s.written,
                    vec![(TEST_LBA, (0u8..8).collect()), (TEST_LBA + 2, (8u8..16).collect())]
                );
                assert!(s.calls.iter().all(|c| {
                    c.token_addr == s.calls[0].token_addr && c.buffer_addr == s.calls[0].buffer_addr
                }));
            });

            // `block_size > max_chunk_size`: chunk size clamps up to `block_size` (4 bytes).
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS, EFI_STATUS_SUCCESS]);
            let tiny_config = IoConfig { max_chunk_size: 2, alloc_budget: AllocBudget::UNLIMITED };
            let write_two_blocks = [1u8, 2, 3, 4, 5, 6, 7, 8];
            {
                let mut fut = pin!(proto.write_blocks_ex_with_config(
                    TEST_LBA,
                    &write_two_blocks,
                    tiny_config,
                ));
                for _ in 0..2 {
                    assert_eq!(poll(&mut fut), None);
                    // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                    // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed
                    // so `state.complete` remains live, aligned, and initialized, and
                    // `AsyncIoResources` never forms `&mut AtomicBool`.
                    unsafe { signal_created_event() };
                }
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            MOCK_BLOCK_IO2.with(|s| {
                assert_eq!(
                    s.borrow().written,
                    vec![(TEST_LBA, vec![1, 2, 3, 4]), (TEST_LBA + 1, vec![5, 6, 7, 8])]
                );
            });
        });
    }

    #[test]
    fn bounce_buffer_honors_io_align_for_unaligned_caller_slice() {
        let mut media = EfiBlockIoMedia {
            media_id: MEDIA_ID,
            block_size: BLOCK_SIZE,
            io_align: 4096,
            ..Default::default()
        };
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // Create a deliberately misaligned slice (offset +1 from a 4096-aligned buffer).
            #[repr(align(4096))]
            struct PageAligned([u8; 4096]);
            let mut backing = PageAligned([0u8; 4096]);
            let unaligned = &mut backing.0[1..1 + TEST_PAYLOAD.len()];
            assert_ne!(unaligned.as_ptr() as usize % 4096, 0);

            setup_mock_state([EFI_STATUS_SUCCESS]);
            {
                let mut fut = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(unaligned)));
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_eq!(unaligned, &TEST_PAYLOAD);
            MOCK_BLOCK_IO2.with(|s| {
                let addr = s.borrow().calls[0].buffer_addr;
                assert_eq!(addr % 4096, 0, "bounce buffer {addr:#x} not 4096-byte aligned");
            });

            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS]);
            {
                let mut fut = pin!(proto.write_blocks_ex(TEST_LBA, unaligned));
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            MOCK_BLOCK_IO2.with(|s| {
                let addr = s.borrow().calls[0].buffer_addr;
                assert_eq!(addr % 4096, 0, "bounce buffer {addr:#x} not 4096-byte aligned");
            });
        });
    }

    #[test]
    fn allocation_failure_falls_back_to_sync_block_io_or_returns_out_of_resources() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            flush_blocks_ex: Some(mock_flush_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            let mut sync_proto = mock_sync_block_io_protocol();

            // Read: test both state OOM (`limit = 0`) and bounce-buf OOM (`limit = 1`).
            for limit in [0, 1] {
                efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
                setup_mock_state([]);
                efi_call_traces().with(|t| {
                    t.borrow_mut()
                        .open_protocol_trace
                        .outputs
                        .push_back((as_efi_handle(&mut sync_proto), EFI_STATUS_SUCCESS));
                });
                let mut buf = [0u8; TEST_PAYLOAD.len()];
                let config = IoConfig {
                    max_chunk_size: MAX_BOUNCE_BUFFER_SIZE,
                    alloc_budget: AllocBudget::with_limit(limit),
                };
                assert_eq!(
                    poll(&mut pin!(proto.read_blocks_ex_with_config(
                        TEST_LBA,
                        UninitSlice::new(&mut buf),
                        config,
                    ))),
                    Some(Ok(()))
                );
                assert_eq!(buf, TEST_PAYLOAD);
                assert_event_counts(0, &[]);
                assert_tpl_locked_once();
                MOCK_BLOCK_IO2.with(|s| assert!(s.borrow().calls.is_empty()));
                MOCK_SYNC_BLOCK_IO.with(|s| {
                    assert_eq!(s.borrow().read_calls, vec![(MEDIA_ID, TEST_LBA, buf.len())]);
                });
            }

            // Write: test both state OOM (`limit = 0`) and bounce-buf OOM (`limit = 1`).
            for limit in [0, 1] {
                efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
                setup_mock_state([]);
                efi_call_traces().with(|t| {
                    t.borrow_mut()
                        .open_protocol_trace
                        .outputs
                        .push_back((as_efi_handle(&mut sync_proto), EFI_STATUS_SUCCESS));
                });
                let config = IoConfig {
                    max_chunk_size: MAX_BOUNCE_BUFFER_SIZE,
                    alloc_budget: AllocBudget::with_limit(limit),
                };
                let mut fut =
                    pin!(proto.write_blocks_ex_with_config(TEST_LBA, &TEST_PAYLOAD, config));
                assert_eq!(poll(&mut fut), Some(Ok(())));
                assert_event_counts(0, &[]);
                MOCK_SYNC_BLOCK_IO.with(|s| {
                    assert_eq!(
                        s.borrow().write_calls,
                        vec![(MEDIA_ID, TEST_LBA, TEST_PAYLOAD.to_vec())]
                    );
                });
            }

            // Flush: state OOM (`limit = 0`) falls back to `BlockIo::flush_blocks`.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([]);
            efi_call_traces().with(|t| {
                t.borrow_mut()
                    .open_protocol_trace
                    .outputs
                    .push_back((as_efi_handle(&mut sync_proto), EFI_STATUS_SUCCESS));
            });
            let oom_config = IoConfig {
                max_chunk_size: MAX_BOUNCE_BUFFER_SIZE,
                alloc_budget: AllocBudget::with_limit(0),
            };
            let mut flush_fut = pin!(proto.flush_blocks_ex_with_config(oom_config));
            assert_eq!(poll(&mut flush_fut), Some(Ok(())));
            assert_event_counts(0, &[]);
            MOCK_SYNC_BLOCK_IO.with(|s| assert_eq!(s.borrow().flush_calls, 1));

            // Sync fallback propagates `BlockIo` device errors cleanly.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([]);
            MOCK_SYNC_BLOCK_IO.with(|s| s.borrow_mut().status = EFI_STATUS_DEVICE_ERROR);
            efi_call_traces().with(|t| {
                t.borrow_mut()
                    .open_protocol_trace
                    .outputs
                    .push_back((as_efi_handle(&mut sync_proto), EFI_STATUS_SUCCESS));
            });
            let mut err_buf = [0u8; TEST_PAYLOAD.len()];
            let mut err_fut = pin!(proto.read_blocks_ex_with_config(
                TEST_LBA,
                UninitSlice::new(&mut err_buf),
                oom_config,
            ));
            assert_eq!(poll(&mut err_fut), Some(Err(Error::DeviceError)));

            // Unavailable `BlockIoProtocol` on handle returns `Error::OutOfResources`.
            for op in 0..3 {
                efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
                setup_mock_state([]);
                efi_call_traces().with(|t| {
                    t.borrow_mut()
                        .open_protocol_trace
                        .outputs
                        .push_back((null_mut(), EFI_STATUS_NOT_FOUND));
                });
                let res = match op {
                    0 => {
                        let mut buf = [0u8; TEST_PAYLOAD.len()];
                        let mut f = pin!(proto.read_blocks_ex_with_config(
                            TEST_LBA,
                            UninitSlice::new(&mut buf),
                            oom_config,
                        ));
                        poll(&mut f)
                    }
                    1 => {
                        let mut f = pin!(proto.write_blocks_ex_with_config(
                            TEST_LBA,
                            &TEST_PAYLOAD,
                            oom_config,
                        ));
                        poll(&mut f)
                    }
                    _ => {
                        let mut f = pin!(proto.flush_blocks_ex_with_config(oom_config));
                        poll(&mut f)
                    }
                };
                assert_eq!(res, Some(Err(Error::OutOfResources)));
                assert_event_counts(0, &[]);
            }
        });
    }

    #[test]
    fn early_drop_while_in_flight_leaks_event_token_and_bounce_safely() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            flush_blocks_ex: Some(mock_flush_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // Read: drop while in-flight, verify no `CloseEvent`, caller buffer untouched, and
            // late firmware DMA writes to leaked token/bounce without UAF.
            setup_mock_state([EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().defer_dma = true);
            let mut caller_buf = [0xAAu8; TEST_PAYLOAD.len()];
            {
                let mut fut =
                    pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut caller_buf)));
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                // Dropped while in-flight: must not panic and must not close `TEST_EVENT`.
            }
            assert_event_counts(1, &[]);
            assert_eq!(caller_buf, [0xAAu8; TEST_PAYLOAD.len()]);
            // SAFETY: Dropping while `in_flight == true` intentionally leaked `event`, `state`
            // (`token` + `complete`), and `bounce_buf`, with no remaining Rust references.
            unsafe { complete_pending_dma() };
            assert_eq!(caller_buf, [0xAAu8; TEST_PAYLOAD.len()]);

            // Write: drop while in-flight.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().defer_dma = true);
            let mut write_buf = TEST_PAYLOAD;
            {
                let mut fut = pin!(proto.write_blocks_ex(TEST_LBA, &mut write_buf));
                assert_eq!(poll(&mut fut), None);
            }
            assert_event_counts(1, &[]);
            // SAFETY: Dropping while `in_flight == true` leaked `event`, `state`, and `bounce_buf`.
            unsafe { complete_pending_dma() };

            // Flush: drop while in-flight.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().defer_dma = true);
            {
                let mut fut = pin!(proto.flush_blocks_ex());
                assert_eq!(poll(&mut fut), None);
            }
            assert_event_counts(1, &[]);
            // SAFETY: Dropping while `in_flight == true` leaked `event` and `state`.
            unsafe { complete_pending_dma() };

            // Multi-chunk read dropped while chunk 1 is in-flight: chunk 0 bytes stay intact in
            // caller buffer, chunk 1 bytes stay untouched, and late DMA on chunk 1 is safe.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS, EFI_STATUS_SUCCESS]);
            let mut two_chunks = [0xAAu8; 16];
            let config = IoConfig { max_chunk_size: 8, alloc_budget: AllocBudget::UNLIMITED };
            {
                let mut fut = pin!(proto.read_blocks_ex_with_config(
                    TEST_LBA,
                    UninitSlice::new(&mut two_chunks),
                    config,
                ));
                // Chunk 0 completes normally and copies `TEST_PAYLOAD` into `two_chunks[..8]`.
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                // Enable deferred DMA before chunk 1 is submitted on the next poll.
                MOCK_BLOCK_IO2.with(|s| s.borrow_mut().defer_dma = true);
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                // Drop `fut` while chunk 1 is in-flight.
            }
            assert_event_counts(1, &[]);
            assert_eq!(&two_chunks[..8], &TEST_PAYLOAD);
            assert_eq!(&two_chunks[8..], &[0xAAu8; 8]);
            // SAFETY: Dropping while chunk 1 was in-flight leaked `event`, `state`, and
            // `bounce_buf`, with no active Rust references.
            unsafe { complete_pending_dma() };
            assert_eq!(&two_chunks[..8], &TEST_PAYLOAD);
            assert_eq!(&two_chunks[8..], &[0xAAu8; 8]);
        });
    }

    #[test]
    fn box_pin_and_mem_forget_while_in_flight_is_sound_after_caller_buffer_freed() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            setup_mock_state([EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().defer_dma = true);
            {
                // Allocate caller buffer on the heap so dropping it frees the backing memory
                // immediately after `core::mem::forget(fut)`.
                let mut caller_buf = vec![0xBBu8; TEST_PAYLOAD.len()];
                let mut fut =
                    Box::pin(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut caller_buf)));
                assert_eq!(poll(&mut fut.as_mut()), None);
                assert_event_counts(1, &[]);
                core::mem::forget(fut);
                // `caller_buf` is immediately reusable and then freed at block exit!
                assert_eq!(caller_buf, vec![0xBBu8; TEST_PAYLOAD.len()]);
                caller_buf.fill(0x55);
            }
            assert_event_counts(1, &[]);
            // Simulate late firmware DMA after `caller_buf` has been completely deallocated.
            // SAFETY: `mem::forget(fut)` skipped `Drop`, keeping the heap `state` (`token` +
            // `complete`), heap `bounce_buf`, and `TEST_EVENT` permanently live with no active
            // Rust references.
            unsafe { complete_pending_dma() };
        });
    }

    #[test]
    fn create_event_and_close_event_errors_are_handled_without_panicking() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // `CreateEvent` failure returns error cleanly without calling `CloseEvent`.
            setup_mock_state([]);
            efi_call_traces().with(|t| {
                t.borrow_mut().create_event_trace.statuses.push_back(EFI_STATUS_OUT_OF_RESOURCES);
            });
            let mut buf = [0u8; TEST_PAYLOAD.len()];
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)))),
                Some(Err(Error::OutOfResources))
            );
            assert_event_counts(1, &[]);

            // `CreateEvent` returning `EFI_STATUS_SUCCESS` with a NULL event handle is rejected
            // rather than silently performing blocking I/O and hanging.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([]);
            efi_call_traces().with(|t| {
                t.borrow_mut().create_event_trace.outputs = VecDeque::from([null_mut()]);
            });
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)))),
                Some(Err(Error::InvalidState))
            );
            assert_event_counts(1, &[]);
            MOCK_BLOCK_IO2.with(|s| assert!(s.borrow().calls.is_empty()));

            // `CheckEvent(NULL)` returning an error while in-flight does not abort waiting or
            // close `TEST_EVENT` early.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS]);
            efi_call_traces().with(|t| {
                t.borrow_mut().check_event_trace.outputs =
                    VecDeque::from([EFI_STATUS_DEVICE_ERROR, EFI_STATUS_INVALID_PARAMETER]);
            });
            {
                let mut fut = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)));
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_event_counts(1, &[TEST_EVENT]);

            // `CloseEvent` failure on idle drop must not panic and must keep `state` live so a
            // stray callback cannot UAF `state.complete`.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS]);
            efi_call_traces().with(|t| {
                t.borrow_mut().close_event_trace.outputs.push_back(EFI_STATUS_INVALID_PARAMETER);
            });
            {
                let mut fut = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)));
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut fut), Some(Ok(())));
                // Dropping `fut` triggers `CloseEvent` -> error; must not panic and must leak
                // `state`.
            }
            assert_event_counts(1, &[TEST_EVENT]);
            // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
            // `state.complete` (`AtomicBool`), `CloseEvent` returned an error so
            // `AsyncIoResources::drop` intentionally leaked `state` (keeping `state.complete`
            // live, aligned, and initialized), and no `&mut AtomicBool` ever exists.
            unsafe { signal_created_event() };
        });
    }

    #[test]
    fn validation_and_transaction_status_error_edge_cases() {
        // Null `media` pointer -> `Error::InvalidInput`.
        let null_media_iface = EfiBlockIo2Protocol {
            media: null_mut(),
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(null_media_iface, |proto| {
            let mut buf = [0u8; 8];
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)))),
                Some(Err(Error::InvalidInput))
            );
            assert_eq!(
                poll(&mut pin!(proto.write_blocks_ex(TEST_LBA, &mut buf))),
                Some(Err(Error::InvalidInput))
            );
        });

        // `block_size == 0` -> `Error::InvalidInput`.
        let mut zero_blk =
            EfiBlockIoMedia { media_id: MEDIA_ID, block_size: 0, ..Default::default() };
        let zero_blk_iface = EfiBlockIo2Protocol {
            media: &mut zero_blk,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(zero_blk_iface, |proto| {
            let mut buf = [0u8; 8];
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)))),
                Some(Err(Error::InvalidInput))
            );
            assert_eq!(
                poll(&mut pin!(proto.write_blocks_ex(TEST_LBA, &mut buf))),
                Some(Err(Error::InvalidInput))
            );
            assert_event_counts(0, &[]);
        });

        // Non-power-of-two `io_align` -> `Error::InvalidInput`.
        let mut bad_align = EfiBlockIoMedia {
            media_id: MEDIA_ID,
            block_size: 8,
            io_align: 3,
            ..Default::default()
        };
        let bad_align_iface = EfiBlockIo2Protocol {
            media: &mut bad_align,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(bad_align_iface, |proto| {
            let mut buf = [0u8; 8];
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)))),
                Some(Err(Error::InvalidInput))
            );
            assert_eq!(
                poll(&mut pin!(proto.write_blocks_ex(TEST_LBA, &mut buf))),
                Some(Err(Error::InvalidInput))
            );
            assert_event_counts(0, &[]);
        });

        // Empty buffer, non-block-multiple size, LBA overflow / `u64::MAX`, and
        // `token.transaction_status` errors.
        let mut media = EfiBlockIoMedia {
            media_id: MEDIA_ID,
            block_size: 8,
            io_align: 1,
            ..Default::default()
        };
        let iface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(iface, |proto| {
            // Empty buffer returns `Ok(())` without allocating or creating an event.
            setup_mock_state([]);
            let mut empty = [];
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut empty)))),
                Some(Ok(()))
            );
            assert_eq!(poll(&mut pin!(proto.write_blocks_ex(TEST_LBA, &mut empty))), Some(Ok(())));
            assert_event_counts(0, &[]);

            // Non-block-multiple buffer size -> `Error::BadBufferSize`.
            let mut unaligned_sz = [0u8; 12];
            assert_eq!(
                poll(
                    &mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut unaligned_sz)))
                ),
                Some(Err(Error::BadBufferSize))
            );
            assert_eq!(
                poll(&mut pin!(proto.write_blocks_ex(TEST_LBA, &mut unaligned_sz))),
                Some(Err(Error::BadBufferSize))
            );
            assert_event_counts(0, &[]);

            // LBA overflow rejected before submitting chunk 0.
            let mut two_blocks = [0u8; 16];
            assert!(matches!(
                poll(&mut pin!(proto.read_blocks_ex(u64::MAX, UninitSlice::new(&mut two_blocks)))),
                Some(Err(Error::ArithmeticOverflow(_)))
            ));
            assert!(matches!(
                poll(&mut pin!(proto.write_blocks_ex(u64::MAX, &mut two_blocks))),
                Some(Err(Error::ArithmeticOverflow(_)))
            ));
            assert_event_counts(0, &[]);
            MOCK_BLOCK_IO2.with(|s| assert!(s.borrow().calls.is_empty()));

            // Single block at `u64::MAX` succeeds without overflowing past `u64::MAX`.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS]);
            let mut one_block = [0u8; 8];
            {
                let mut r = pin!(proto.read_blocks_ex(u64::MAX, UninitSlice::new(&mut one_block)));
                assert_eq!(poll(&mut r), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `r` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut r), Some(Ok(())));
            }
            assert_eq!(one_block, TEST_PAYLOAD);

            // `proto.media()` snapshots `EFI_BLOCK_IO_MEDIA` under `TPL_CALLBACK`.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            assert_eq!(
                proto.media(),
                Ok(EfiBlockIoMedia {
                    media_id: MEDIA_ID,
                    block_size: 8,
                    io_align: 1,
                    ..Default::default()
                })
            );
            assert_tpl_locked_once();

            // `token.transaction_status` error propagates cleanly and closes event.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| {
                s.borrow_mut().tx_statuses.push_back(EFI_STATUS_MEDIA_CHANGED);
            });
            let mut err_buf = [0xAAu8; 8];
            {
                let mut r = pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut err_buf)));
                assert_eq!(poll(&mut r), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb` with
                // `state.complete` (`AtomicBool`), `r` is live and `TEST_EVENT` is unclosed so
                // `state.complete` remains live, aligned, and initialized, and `AsyncIoResources`
                // never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };
                assert_eq!(poll(&mut r), Some(Err(Error::MediaChanged)));
            }
            // Caller buffer must remain untouched when `transaction_status` reports an error.
            assert_eq!(err_buf, [0xAAu8; 8]);
            assert_event_counts(1, &[TEST_EVENT]);
        });
    }

    #[test]
    fn oom_fallback_rejects_unaligned_buffer_without_calling_sync_block_io() {
        let mut media = EfiBlockIoMedia {
            media_id: MEDIA_ID,
            block_size: BLOCK_SIZE,
            io_align: 4096,
            ..Default::default()
        };
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            #[repr(align(4096))]
            struct PageAligned([u8; 4096]);
            let mut backing = PageAligned([0u8; 4096]);
            let unaligned = &mut backing.0[1..1 + TEST_PAYLOAD.len()];
            assert!(!unaligned.as_ptr().addr().is_multiple_of(4096));

            let oom_config = IoConfig {
                max_chunk_size: MAX_BOUNCE_BUFFER_SIZE,
                alloc_budget: AllocBudget::with_limit(0),
            };
            setup_mock_state([]);
            // Note: do NOT queue any `open_protocol_trace.outputs`; calling `OpenProtocol` for
            // synchronous `BlockIoProtocol` would panic, proving misaligned buffers short-circuit
            // to `Error::OutOfResources` before touching `BlockIoProtocol`.
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex_with_config(
                    TEST_LBA,
                    UninitSlice::new(unaligned),
                    oom_config,
                ))),
                Some(Err(Error::OutOfResources))
            );
            assert_eq!(
                poll(
                    &mut pin!(proto.write_blocks_ex_with_config(TEST_LBA, unaligned, oom_config,))
                ),
                Some(Err(Error::OutOfResources))
            );
            assert_event_counts(0, &[]);
            efi_call_traces().with(|t| assert!(t.borrow().open_protocol_trace.inputs.is_empty()));
            MOCK_SYNC_BLOCK_IO.with(|s| {
                assert!(s.borrow().read_calls.is_empty());
                assert!(s.borrow().write_calls.is_empty());
            });
        });
    }

    #[test]
    fn misaligned_media_pointer_returns_invalid_input() {
        assert!(align_of::<EfiBlockIoMedia>() > 1);
        let mut raw_storage = [0u8; size_of::<EfiBlockIoMedia>() + align_of::<EfiBlockIoMedia>()];
        let base_ptr = raw_storage.as_mut_ptr();
        let misaligned_ptr = if base_ptr.cast::<EfiBlockIoMedia>().is_aligned() {
            base_ptr.wrapping_add(1).cast::<EfiBlockIoMedia>()
        } else {
            base_ptr.cast::<EfiBlockIoMedia>()
        };
        assert!(!misaligned_ptr.is_aligned());

        let iface = EfiBlockIo2Protocol {
            media: misaligned_ptr,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(iface, |proto| {
            let mut buf = [0u8; 8];
            assert_eq!(proto.media(), Err(Error::InvalidInput));
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)))),
                Some(Err(Error::InvalidInput))
            );
            assert_eq!(
                poll(&mut pin!(proto.write_blocks_ex(TEST_LBA, &mut buf))),
                Some(Err(Error::InvalidInput))
            );
            assert_event_counts(0, &[]);
        });
    }

    #[test]
    fn missing_raise_or_restore_tpl_returns_unsupported() {
        extern "efiapi" fn stub_raise_tpl(_: EfiTpl) -> EfiTpl {
            EFI_TPL_APPLICATION
        }
        extern "efiapi" fn stub_restore_tpl(_: EfiTpl) {}

        for (raise_tpl, restore_tpl) in [
            (None, Some(stub_restore_tpl as unsafe extern "efiapi" fn(EfiTpl))),
            (Some(stub_raise_tpl as unsafe extern "efiapi" fn(EfiTpl) -> EfiTpl), None),
        ] {
            run_test(|image_handle, _| {
                let mut bs = EfiBootService { raise_tpl, restore_tpl, ..Default::default() };
                let mut systab =
                    EfiSystemTable { boot_services: &mut bs as *mut _, ..Default::default() };
                let efi_entry = EfiEntry { image_handle, systab_ptr: &mut systab as *mut _ };
                let mut media = default_media();
                let mut c_interface = EfiBlockIo2Protocol {
                    media: &mut media,
                    read_blocks_ex: Some(mock_read_blocks_ex),
                    write_blocks_ex: Some(mock_write_blocks_ex),
                    ..Default::default()
                };
                // SAFETY: `c_interface` is a valid initialized `EfiBlockIo2Protocol` that outlives
                // `proto` and is exclusively accessed through `proto`.
                let proto = unsafe {
                    Protocol::<BlockIo2Protocol>::new(
                        DeviceHandle::new(null_mut()),
                        NonNull::from(&mut c_interface),
                        &efi_entry,
                    )
                };
                let mut buf = [0u8; 8];
                assert_eq!(proto.media(), Err(Error::Unsupported));
                assert_eq!(
                    poll(&mut pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut buf)))),
                    Some(Err(Error::Unsupported))
                );
                assert_eq!(
                    poll(&mut pin!(proto.write_blocks_ex(TEST_LBA, &mut buf))),
                    Some(Err(Error::Unsupported))
                );
            });
        }
    }

    #[test]
    fn unwinding_panic_while_in_flight_leaks_safely_without_abort() {
        let mut media = default_media();
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            setup_mock_state([EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().defer_dma = true);
            let mut caller_buf = [0xAAu8; TEST_PAYLOAD.len()];

            let unwind_res = catch_unwind(AssertUnwindSafe(|| {
                let mut fut =
                    pin!(proto.read_blocks_ex(TEST_LBA, UninitSlice::new(&mut caller_buf)));
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
                // Trigger stack unwinding while `fut` is live with `in_flight == true`.
                // `AsyncIoResources::drop` must leak cleanly without panicking (which would abort).
                panic!("simulated caller panic while async BlockIo2 DMA is in flight");
            }));
            assert!(unwind_res.is_err());
            assert_event_counts(1, &[]);
            assert_eq!(caller_buf, [0xAAu8; TEST_PAYLOAD.len()]);

            // Late firmware DMA completes cleanly into the leaked bounce buffer and token.
            // SAFETY: Unwinding ran `AsyncIoResources::drop` while `in_flight == true`, which
            // intentionally leaked `TEST_EVENT`, `state` (`token` + `complete`), and `bounce_buf`
            // with no remaining Rust references; `mark_complete_cb` was registered with
            // `state.complete` and no `&mut AtomicBool` exists.
            unsafe { complete_pending_dma() };
            assert_eq!(caller_buf, [0xAAu8; TEST_PAYLOAD.len()]);
        });
    }

    #[test]
    fn default_max_bounce_buffer_size_is_16_mib() {
        assert_eq!(MAX_BOUNCE_BUFFER_SIZE, MiB!(16));
        let media = EfiBlockIoMedia {
            media_id: MEDIA_ID,
            block_size: 512,
            io_align: 512,
            ..Default::default()
        };
        let plan = TransferPlan::try_new(media, TEST_LBA, MiB!(32), MAX_BOUNCE_BUFFER_SIZE)
            .unwrap()
            .unwrap();
        assert_eq!(plan.chunk_len, MiB!(16));
        assert_eq!(plan.blocks_per_chunk, MiB!(16) / 512);
    }

    #[test]
    fn oom_halving_read_and_write_steps_down_and_reuses_single_event() {
        const BLK: u32 = 512;
        const IO_ALIGN: u32 = 4096;
        let mut media = EfiBlockIoMedia {
            media_id: MEDIA_ID,
            block_size: BLK,
            io_align: IO_ALIGN,
            ..Default::default()
        };
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // 8 blocks (4096 B) requested, allocator rejects > 1024 B => halves 4096 -> 2048 -> 1024
            // (strictly smaller than `io_align = 4096`, verifying alignment preservation).
            let config = IoConfig {
                max_chunk_size: 4096,
                alloc_budget: AllocBudget::with_max_alloc_size(1024),
            };
            let pattern = |lba: u64, i: usize| (lba as u8).wrapping_add((i >> 4) as u8 ^ (i as u8));

            // Read 4096 B => 4 chunks of 1024 B (2 blocks each) at LBAs +0, +2, +4, +6.
            setup_mock_state([EFI_STATUS_SUCCESS; 4]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().read_pattern = Some(pattern));
            let mut read_buf = vec![0u8; 4096];
            {
                let mut fut = pin!(proto.read_blocks_ex_with_config(
                    TEST_LBA,
                    UninitSlice::new(&mut read_buf),
                    config,
                ));
                for _ in 0..4 {
                    assert_eq!(poll(&mut fut), None);
                    // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb`
                    // with `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is
                    // unclosed so `state.complete` remains live, aligned, and initialized, and
                    // `AsyncIoResources` never forms `&mut AtomicBool`.
                    unsafe { signal_created_event() };
                }
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_event_counts(1, &[TEST_EVENT]);
            let expected_read: Vec<u8> = (0u64..4)
                .flat_map(|chunk| (0..1024).map(move |i| pattern(TEST_LBA + chunk * 2, i)))
                .collect();
            assert_eq!(read_buf, expected_read);
            MOCK_BLOCK_IO2.with(|s| {
                let calls = &s.borrow().calls;
                assert_eq!(
                    calls.iter().map(|c| (c.lba, c.buffer_size)).collect::<Vec<_>>(),
                    vec![
                        (TEST_LBA, 1024),
                        (TEST_LBA + 2, 1024),
                        (TEST_LBA + 4, 1024),
                        (TEST_LBA + 6, 1024),
                    ]
                );
                assert!(calls.iter().all(|c| {
                    c.token_addr == calls[0].token_addr
                        && c.buffer_addr == calls[0].buffer_addr
                        && c.buffer_addr.is_multiple_of(IO_ALIGN as usize)
                }));
            });

            // Write 4096 B => same halving sequence and 4 chunks of 1024 B.
            efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
            setup_mock_state([EFI_STATUS_SUCCESS; 4]);
            let write_buf: Vec<u8> = (0..4096).map(|i| ((i * 7) ^ (i >> 3)) as u8).collect();
            {
                let mut fut = pin!(proto.write_blocks_ex_with_config(TEST_LBA, &write_buf, config));
                for _ in 0..4 {
                    assert_eq!(poll(&mut fut), None);
                    // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb`
                    // with `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is
                    // unclosed so `state.complete` remains live, aligned, and initialized, and
                    // `AsyncIoResources` never forms `&mut AtomicBool`.
                    unsafe { signal_created_event() };
                }
                assert_eq!(poll(&mut fut), Some(Ok(())));
            }
            assert_event_counts(1, &[TEST_EVENT]);
            MOCK_BLOCK_IO2.with(|s| {
                let s = s.borrow();
                assert_eq!(
                    s.written,
                    vec![
                        (TEST_LBA, write_buf[0..1024].to_vec()),
                        (TEST_LBA + 2, write_buf[1024..2048].to_vec()),
                        (TEST_LBA + 4, write_buf[2048..3072].to_vec()),
                        (TEST_LBA + 6, write_buf[3072..4096].to_vec()),
                    ]
                );
                assert!(s.calls.iter().all(|c| {
                    c.token_addr == s.calls[0].token_addr
                        && c.buffer_addr == s.calls[0].buffer_addr
                        && c.buffer_addr.is_multiple_of(IO_ALIGN as usize)
                }));
            });
        });
    }

    #[test]
    fn oom_halving_non_power_of_two_blocks_reaches_single_block_and_trailing_remainder() {
        const BLK: usize = 512;
        let mut media =
            EfiBlockIoMedia { media_id: MEDIA_ID, block_size: BLK as u32, ..Default::default() };
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            let cases: &[(usize, usize, &[(u64, usize)])] = &[
                // 3 blocks -> 1 block (single halving step to 1 block).
                (3 * BLK, BLK, &[(TEST_LBA, BLK), (TEST_LBA + 1, BLK), (TEST_LBA + 2, BLK)]),
                // 5 blocks -> 2 blocks (leaves 1-block trailing remainder).
                (
                    5 * BLK,
                    2 * BLK,
                    &[(TEST_LBA, 2 * BLK), (TEST_LBA + 2, 2 * BLK), (TEST_LBA + 4, BLK)],
                ),
                // 5 blocks -> 2 blocks -> 1 block (two halving steps to 1 block).
                (
                    5 * BLK,
                    BLK,
                    &[
                        (TEST_LBA, BLK),
                        (TEST_LBA + 1, BLK),
                        (TEST_LBA + 2, BLK),
                        (TEST_LBA + 3, BLK),
                        (TEST_LBA + 4, BLK),
                    ],
                ),
            ];

            for &(buf_len, max_alloc_size, expected_chunks) in cases {
                efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
                setup_mock_state(vec![EFI_STATUS_SUCCESS; expected_chunks.len()]);
                let write_buf: Vec<u8> =
                    (0..buf_len).map(|i| ((i / BLK) as u8).wrapping_mul(17) ^ (i as u8)).collect();
                let config = IoConfig {
                    max_chunk_size: buf_len,
                    alloc_budget: AllocBudget::with_max_alloc_size(max_alloc_size),
                };
                {
                    let mut fut =
                        pin!(proto.write_blocks_ex_with_config(TEST_LBA, &write_buf, config));
                    for _ in expected_chunks {
                        assert_eq!(poll(&mut fut), None);
                        // SAFETY: `AsyncIoResources::finalize` registered
                        // `mark_complete_cb` with `state.complete` (`AtomicBool`), `fut` is live
                        // and `TEST_EVENT` is unclosed so `state.complete` remains live, aligned,
                        // and initialized, and `AsyncIoResources` never forms `&mut AtomicBool`.
                        unsafe { signal_created_event() };
                    }
                    assert_eq!(poll(&mut fut), Some(Ok(())));
                }
                assert_event_counts(1, &[TEST_EVENT]);
                MOCK_BLOCK_IO2.with(|s| {
                    let s = s.borrow();
                    let actual: Vec<(u64, usize)> =
                        s.calls.iter().map(|c| (c.lba, c.buffer_size)).collect();
                    assert_eq!(actual.as_slice(), expected_chunks);
                    let reassembled: Vec<u8> =
                        s.written.iter().flat_map(|(_, bytes)| bytes.iter().copied()).collect();
                    assert_eq!(reassembled, write_buf);
                });
            }
        });
    }

    #[test]
    fn oom_below_single_block_falls_back_to_sync_or_returns_out_of_resources() {
        const BLK: usize = 512;
        // Aligned fallback when `max_alloc_size < block_size` (both state-succeeds/bounce-fails at
        // 256 B and state-fails at 0 B).
        let mut media =
            EfiBlockIoMedia { media_id: MEDIA_ID, block_size: BLK as u32, ..Default::default() };
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            let mut sync_proto = mock_sync_block_io_protocol();
            for max_alloc_size in [256, 0] {
                let config = IoConfig {
                    max_chunk_size: 4096,
                    alloc_budget: AllocBudget::with_max_alloc_size(max_alloc_size),
                };

                // Read falls back to sync `EFI_BLOCK_IO_PROTOCOL` with zero `CreateEvent` calls.
                efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
                setup_mock_state([]);
                efi_call_traces().with(|t| {
                    t.borrow_mut()
                        .open_protocol_trace
                        .outputs
                        .push_back((as_efi_handle(&mut sync_proto), EFI_STATUS_SUCCESS));
                });
                let mut read_buf = vec![0u8; 2 * BLK];
                assert_eq!(
                    poll(&mut pin!(proto.read_blocks_ex_with_config(
                        TEST_LBA,
                        UninitSlice::new(&mut read_buf),
                        config,
                    ))),
                    Some(Ok(()))
                );
                assert_event_counts(0, &[]);
                MOCK_BLOCK_IO2.with(|s| assert!(s.borrow().calls.is_empty()));
                MOCK_SYNC_BLOCK_IO.with(|s| {
                    assert_eq!(s.borrow().read_calls, vec![(MEDIA_ID, TEST_LBA, 2 * BLK)]);
                });

                // Write falls back to sync `EFI_BLOCK_IO_PROTOCOL` with zero `CreateEvent` calls.
                efi_call_traces().with(|t| *t.borrow_mut() = Default::default());
                setup_mock_state([]);
                efi_call_traces().with(|t| {
                    t.borrow_mut()
                        .open_protocol_trace
                        .outputs
                        .push_back((as_efi_handle(&mut sync_proto), EFI_STATUS_SUCCESS));
                });
                let write_buf: Vec<u8> = (0..2 * BLK).map(|i| (i & 0xff) as u8).collect();
                assert_eq!(
                    poll(&mut pin!(
                        proto.write_blocks_ex_with_config(TEST_LBA, &write_buf, config,)
                    )),
                    Some(Ok(()))
                );
                assert_event_counts(0, &[]);
                MOCK_BLOCK_IO2.with(|s| assert!(s.borrow().calls.is_empty()));
                MOCK_SYNC_BLOCK_IO.with(|s| {
                    assert_eq!(s.borrow().write_calls, vec![(MEDIA_ID, TEST_LBA, write_buf)]);
                });
            }
        });

        // Unaligned caller buffer with `max_alloc_size < block_size` returns `Error::OutOfResources`
        // without calling `OpenProtocol` or `CreateEvent`.
        let mut aligned_media = EfiBlockIoMedia {
            media_id: MEDIA_ID,
            block_size: BLK as u32,
            io_align: 4096,
            ..Default::default()
        };
        let aligned_iface = EfiBlockIo2Protocol {
            media: &mut aligned_media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            write_blocks_ex: Some(mock_write_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(aligned_iface, |proto| {
            #[repr(align(4096))]
            struct PageAligned([u8; 4096]);
            let mut backing = PageAligned([0u8; 4096]);
            let unaligned = &mut backing.0[1..1 + 2 * BLK];
            assert!(!unaligned.as_ptr().addr().is_multiple_of(4096));

            let config = IoConfig {
                max_chunk_size: 4096,
                alloc_budget: AllocBudget::with_max_alloc_size(256),
            };
            setup_mock_state([]);
            assert_eq!(
                poll(&mut pin!(proto.read_blocks_ex_with_config(
                    TEST_LBA,
                    UninitSlice::new(unaligned),
                    config,
                ))),
                Some(Err(Error::OutOfResources))
            );
            assert_eq!(
                poll(&mut pin!(proto.write_blocks_ex_with_config(TEST_LBA, unaligned, config))),
                Some(Err(Error::OutOfResources))
            );
            assert_event_counts(0, &[]);
            efi_call_traces().with(|t| assert!(t.borrow().open_protocol_trace.inputs.is_empty()));
        });
    }

    #[test]
    fn early_drop_during_halved_chunk_transfer_leaks_safely() {
        const BLK: usize = 512;
        let mut media =
            EfiBlockIoMedia { media_id: MEDIA_ID, block_size: BLK as u32, ..Default::default() };
        let c_interface = EfiBlockIo2Protocol {
            media: &mut media,
            read_blocks_ex: Some(mock_read_blocks_ex),
            ..Default::default()
        };
        run_test_with_mock_protocol::<BlockIo2Protocol>(c_interface, |proto| {
            // 4 blocks (2048 B) halved to 2 blocks (1024 B) => 2 chunks.
            let config = IoConfig {
                max_chunk_size: 2048,
                alloc_budget: AllocBudget::with_max_alloc_size(1024),
            };
            let pattern = |lba: u64, i: usize| (lba as u8) ^ (i as u8);
            setup_mock_state([EFI_STATUS_SUCCESS, EFI_STATUS_SUCCESS]);
            MOCK_BLOCK_IO2.with(|s| s.borrow_mut().read_pattern = Some(pattern));

            let mut caller_buf = vec![0xAAu8; 2048];
            {
                let mut fut = pin!(proto.read_blocks_ex_with_config(
                    TEST_LBA,
                    UninitSlice::new(&mut caller_buf),
                    config,
                ));
                // Chunk 0 (1024 B @ TEST_LBA) completes and copies into `caller_buf[..1024]`.
                assert_eq!(poll(&mut fut), None);
                // SAFETY: `AsyncIoResources::finalize` registered `mark_complete_cb`
                // with `state.complete` (`AtomicBool`), `fut` is live and `TEST_EVENT` is unclosed
                // so `state.complete` remains live, aligned, and initialized, and
                // `AsyncIoResources` never forms `&mut AtomicBool`.
                unsafe { signal_created_event() };

                // Defer DMA for chunk 1 (1024 B @ TEST_LBA + 2), then drop `fut` mid-transfer.
                MOCK_BLOCK_IO2.with(|s| s.borrow_mut().defer_dma = true);
                assert_eq!(poll(&mut fut), None);
                assert_event_counts(1, &[]);
            }
            assert_event_counts(1, &[]);
            let expected_chunk0: Vec<u8> = (0..1024).map(|i| pattern(TEST_LBA, i)).collect();
            assert_eq!(&caller_buf[..1024], expected_chunk0.as_slice());
            assert_eq!(&caller_buf[1024..], &[0xAAu8; 1024]);

            // Late firmware DMA completes cleanly into the leaked halved bounce buffer without
            // touching `caller_buf`.
            // SAFETY: Dropping while chunk 1 was in-flight leaked `TEST_EVENT`, `state` (`token` +
            // `complete`), and the 1024 B `bounce_buf` with no remaining Rust references;
            // `mark_complete_cb` was registered with `state.complete` and no `&mut AtomicBool`
            // exists.
            unsafe { complete_pending_dma() };
            assert_eq!(&caller_buf[..1024], expected_chunk0.as_slice());
            assert_eq!(&caller_buf[1024..], &[0xAAu8; 1024]);
        });
    }
}
