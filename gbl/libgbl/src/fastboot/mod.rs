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

//! Fastboot backend for libgbl.

#[cfg(feature = "fuchsia")]
use crate::{
    android_boot::get_kernel,
    fuchsia_boot::{
        zbi_split_unused_buffer_ref, zircon_load_verify_abr_with_buffer, GblAbrOps,
        LoadedVerifiedZircon,
    },
};
use crate::{
    android_boot::{
        android_load_verify_fixup, get_boot_slot, BootBuffer, LoadedImages, LoadedKernel,
    },
    gbl_avb::{ops::GblAvbOps, Critical, Fdr},
    gbl_println,
    misc::{
        read_bootloader_message_to, read_misc_gsi_message, read_virtual_ab_message,
        write_bootloader_message, write_misc_gsi_message, write_virtual_ab_message,
        AndroidBootMode, MergeStatus, MiscGsiStatus, MiscVirtualAbMessage, MISC_PARTITION,
    },
    ops::{CommandExecType, RambootOps},
    partition::{
        check_part_unique, split_partition_suffix, AccessMode, GblDisk, MultiPartitionIo,
        Partition, PartitionIo, ReadOnly, ReadWrite,
    },
    slots::{slotted_part, Bootability, Slot, Suffix},
    GblOps, IntegrationError,
};
pub use abr::{mark_slot_active, set_one_shot_bootloader, set_one_shot_recovery, SlotIndex};
use arrayvec::ArrayVec;
#[cfg(feature = "fuchsia")]
use core::ops::Range;
use core::{
    array::from_fn,
    cell::RefCell,
    cmp::min,
    convert::Infallible,
    ffi::CStr,
    fmt::{Display, Write},
    future::Future,
    marker::PhantomData,
    mem::{size_of, take},
    ops::DerefMut,
    pin::{pin, Pin},
    str::from_utf8,
};
use fastboot::{
    process_next_command, DownloadBuilder, Downloader, FailSender, FastbootImplementation,
    GsiCommand, InfoSender, LockState, LockType, OkaySender, RebootMode, StreamCommand,
    StreamOperation, Unlockability, UploadBuilder, Uploader, VarInfoSender, MAX_COMMAND_SIZE,
};

const ERR_DEVICE_LOCKED: &str = "Device is locked";
const ERR_CRITICAL_LOCKED: &str = "Device is critical-locked";
const ERR_UNLOCK_PROHIBITED: &str = "Flashing unlock is not allowed";
const ERR_ALREADY_LOCKED: &str = "Already locked";
const ERR_ALREADY_UNLOCKED: &str = "Already unlocked";
use gbl_async::{block_on, join, join_mut, select, yield_now};
use gbl_storage::{BlockIo, Disk, Gpt, GptSyncResult};
use liberror::Error;
use libgblutils::{
    buffer_pool::{BufferPool, ScopedBuffer},
    shared::Shared,
};
use libutils::{
    constants::{KiB, MiB},
    next_arg, FormattedBytes, FromHexStr,
};
use safemath::SafeNum;
use trace::{gbl_trace_get_enable, TraceGuard};
#[cfg(feature = "fuchsia")]
use zbi::{ZbiContainer, ZbiType};
use zerocopy::IntoBytes;

mod error;
pub(crate) use error::CommandResult;
pub use error::GblFastbootError;
pub(crate) mod vars;

pub(crate) mod sparse;
use sparse::is_sparse_image;

mod pin_fut_container;
pub(crate) use pin_fut_container::{
    ActiveTransportGuard, AsyncTaskState, PinFutContainerTyped, PinFutSlice,
    WaitingForAsyncTasksGuard,
};
pub use pin_fut_container::{FutContext, PinFutContainer};

// Re-exports dependency types
pub use fastboot::{TcpStream, Transport};

pub(crate) mod boot_items;
use boot_items::{BootItem, BootItemContainer};

mod buffers;
pub use buffers::FastbootDownloadBuffers;
pub(crate) use buffers::MAX_FILL_CHUNK_SIZE;
use buffers::{acquire_fill_backing, FillBuffer};

/// Reserved name for indicating flashing GPT.
const FLASH_GPT_PART: &str = "gpt";

/// Partition name for the Android dynamic partitions container.
const SUPER_PARTITION: &str = "super";

/// Maximum number of partitions for `MultiPartitionIo` in the fastboot context.
/// This is determined by the maximum number slots supported.
const MAX_IO_PARTS: usize = 2;

/// Number of bytes hashed between yields when computing the CRC32 of downloaded data.
///
/// GBL's native TCP stack needs CPU time to process incoming frames, and hashing too much data at
/// once delays it. A chunk takes some tens of microseconds, which the network device absorbs.
const CRC_CHUNK_SIZE: usize = KiB!(64);

/// Downloads at least this large are logged once complete.
const LOG_DOWNLOAD_MIN_SIZE: usize = MiB!(128);

/// Tracks runs of data commands (`download`, `stream-flash` and `stream-fill`) so that only the
/// first command of a run is logged and the rest are summarized when the run ends.
#[derive(Default)]
struct DataCommandLog {
    // Whether the first command of a run was logged.
    in_run: bool,
    // Numbers of the run's commands that were not logged, by command.
    download: usize,
    stream_flash: usize,
    stream_fill: usize,
}

impl DataCommandLog {
    /// Returns the counter for `cmd` if it is a data command.
    fn counter(&mut self, cmd: &str) -> Option<&mut usize> {
        match cmd.split(':').next() {
            Some("download") => Some(&mut self.download),
            Some("stream-flash") => Some(&mut self.stream_flash),
            Some("stream-fill") => Some(&mut self.stream_fill),
            _ => None,
        }
    }

    /// Starts a run of data commands if `cmd` is one, after its caller logged it.
    fn start(&mut self, cmd: &str) {
        self.in_run = self.counter(cmd).is_some();
    }

    /// Counts `cmd` instead of logging it if it continues a run of data commands.
    ///
    /// Returns whether `cmd` was counted.
    fn add(&mut self, cmd: &str) -> bool {
        if !self.in_run {
            return false;
        }
        match self.counter(cmd) {
            Some(v) => {
                *v += 1;
                true
            }
            None => false,
        }
    }

    /// Ends the current run, if any. Returns the run's counts if any command was counted.
    fn take(&mut self) -> Option<Self> {
        let log = take(self);
        (log.download + log.stream_flash + log.stream_fill > 0).then_some(log)
    }
}

impl Display for DataCommandLog {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let total = self.download + self.stream_flash + self.stream_fill;
        write!(f, "{total} more:")?;
        let counts = [
            ("download", self.download),
            ("stream-flash", self.stream_flash),
            ("stream-fill", self.stream_fill),
        ];
        let mut sep = "";
        for (cmd, count) in counts.into_iter().filter(|(_, v)| *v > 0) {
            write!(f, "{sep} {cmd} x{count}")?;
            sep = ",";
        }
        Ok(())
    }
}

/// Writes `data` starting at `base_off` on `io`. When running as a background async task on
/// synchronous storage while the active transport specifies a synchronous write slice limit, yields
/// once on initial scheduling and writes at most one slice per `poll_all` pass, draining any
/// remaining bytes in a single unchunked write if the slice limit is cleared or a foreground wait
/// begins.
async fn write_sync_chunked<B: BlockIo, P2: BufferPool>(
    io: &MultiPartitionIo<'_, B, P2, MAX_IO_PARTS, ReadWrite>,
    base_off: u64,
    data: &mut [u8],
    is_async_task: bool,
    state: Option<&Shared<AsyncTaskState>>,
) -> Result<(), Error> {
    let Some(state) = state.filter(|s| {
        is_async_task && !io.is_async() && s.borrow().effective_sync_write_slice().is_some()
    }) else {
        return io.write(base_off, data).await;
    };
    yield_now().await;
    let mut written = 0;
    while written < data.len() {
        let Some(slice_len) = state.borrow().effective_sync_write_slice() else {
            return io.write(base_off + u64::try_from(written)?, &mut data[written..]).await;
        };
        if !state.borrow_mut().take_sync_write_budget() {
            yield_now().await;
            continue;
        }
        let chunk_len =
            min(data.len() - written, usize::try_from(slice_len.get()).unwrap_or(usize::MAX));
        io.write(base_off + u64::try_from(written)?, &mut data[written..written + chunk_len])
            .await?;
        written += chunk_len;
        if written < data.len() {
            yield_now().await;
        }
    }
    Ok(())
}

/// Represents the workload of a GBL Fastboot async task.
enum TaskWorkload<'a, 'b, 'f, B: BlockIo, P2: BufferPool, P: BufferPool> {
    /// Image flashing task. (partition io, downloaded data, data size)
    Flash(MultiPartitionIo<'a, B, P2, MAX_IO_PARTS, ReadWrite>, ScopedBuffer<'b, P>, usize),
    /// Streaming image flashing task (`stream-flash`). (partition io, downloaded data, data size,
    /// async task state)
    ///
    /// Write slicing (`write_sync_chunked`) is intentionally scoped to `StreamFlash` and `Fill`,
    /// which pipeline back-to-back segments over the transport. Classical `Flash` and
    /// `FlashSparse` are left unchunked to avoid extra per-call storage overhead on non-streaming
    /// flashes and storage backends such as eMMC/UFS.
    StreamFlash(
        MultiPartitionIo<'a, B, P2, MAX_IO_PARTS, ReadWrite>,
        ScopedBuffer<'b, P>,
        usize,
        Option<&'b Shared<AsyncTaskState>>,
    ),
    /// Sparse image flashing task. (partition io, downloaded data, data size)
    FlashSparse(MultiPartitionIo<'a, B, P2, MAX_IO_PARTS, ReadWrite>, ScopedBuffer<'b, P>, usize),
    /// Fill a partition range with a 32 bit value. (partition io, dedicated fill buffer, fallback
    /// buffer pool, value, state)
    Fill(
        MultiPartitionIo<'a, B, P2, MAX_IO_PARTS, ReadWrite>,
        Option<&'b FillBuffer<'f>>,
        &'b Shared<P>,
        u32,
        Option<&'b Shared<AsyncTaskState>>,
    ),
    /// Image erase task.
    Erase(MultiPartitionIo<'a, B, P2, MAX_IO_PARTS, ReadWrite>, ScopedBuffer<'b, P>),
    None,
}

impl<'a, 'b, 'f, B: BlockIo, P2: BufferPool, P: BufferPool> TaskWorkload<'a, 'b, 'f, B, P2, P> {
    /// Runs the task and returns the result, task will be reset to None.
    async fn run(&mut self, is_async_task: bool) -> Result<(), Error> {
        let res = match self {
            Self::Flash(io, data, size) => io.write(0, &mut data[..*size]).await,
            Self::StreamFlash(io, data, size, state) => {
                write_sync_chunked(io, 0, &mut data[..*size], is_async_task, *state).await
            }
            Self::FlashSparse(io, data, size) => io.write_sparse(data, *size).await,
            Self::Fill(io, fill, pool, payload, state) => {
                // Wait until earlier queued tasks have finished so `stream-fill` preserves FIFO
                // partition write ordering and, when falling back to `pool`, leaves the second
                // pool buffer free for the next concurrent `download`.
                while !state.is_none_or(|s| s.borrow().is_head_task()) {
                    yield_now().await;
                }
                let mut buffer = acquire_fill_backing(*fill, pool).await;
                let io_size = io.size_bytes();

                // SAFETY: All bit values are valid for u32.
                let (_, fill_buffer, _) = unsafe { buffer.as_mut().align_to_mut::<u32>() };
                let max_words = usize::try_from(io_size / (size_of::<u32>() as u64))?;
                let fill_buffer_len =
                    min(min(fill_buffer.len(), max_words), MAX_FILL_CHUNK_SIZE / size_of::<u32>());
                let fill_buffer = &mut fill_buffer[..fill_buffer_len];

                fill_buffer.fill(*payload);

                // Download buffer is now aligned on u32 and filled with the payload.
                let buffer = fill_buffer.as_mut_bytes();
                // Unlikely, but prevents a panic below in `step_by(buffer.len())`
                if buffer.is_empty() {
                    return Err(Error::BadBufferSize);
                }

                for off in (0..io_size).step_by(buffer.len()) {
                    // io_size is always larger than or equal to off,
                    // so the subtraction never overflows.
                    let rem = usize::try_from(io_size - off)?;
                    let write_len = min(buffer.len(), rem);
                    write_sync_chunked(io, off, &mut buffer[..write_len], is_async_task, *state)
                        .await?;
                }
                Ok(())
            }
            Self::Erase(io, buffer) => match io.erase(buffer).await {
                Err(Error::Unsupported) => io.zeroize(buffer).await,
                v => v,
            },
            _ => Ok(()),
        };
        *self = Self::None;
        res
    }
}

/// Resolves the 0-based index and metadata of the currently booted slot reported by
/// `GblOps::get_current_slot` (`GBL_EFI_BOOT_CONTROL_PROTOCOL.GetCurrentSlot()`), or `Ok(None)` if
/// slotting is unsupported or no current slot is reported.
fn current_slot_with_index<'a>(gbl_ops: &mut impl GblOps<'a>) -> Result<Option<(u8, Slot)>, Error> {
    let cur = match gbl_ops.get_current_slot() {
        Ok(slot) => slot,
        Err(Error::Unsupported | Error::NotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    let count = match gbl_ops.get_slot_count() {
        Ok(count) => count,
        Err(Error::Unsupported | Error::NotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    for idx in 0..count {
        if gbl_ops.get_slot_info(idx)?.suffix == cur.suffix {
            return Ok(Some((idx, cur)));
        }
    }
    Ok(None)
}

/// Strips the slot suffix from an exactly matched partition `name` if that suffix is a real device
/// slot suffix, returning the base name; otherwise returns `name` unchanged.
///
/// This never fails: explicit slotted names must remain usable for recovery even when the boot
/// control protocol is unavailable or broken.
fn strip_device_slot_suffix<'a, 's>(gbl_ops: &mut impl GblOps<'a>, name: &'s str) -> &'s str {
    // Only consult the device slots when the name has a candidate `_[a-z]` suffix.
    let Some((lexical_base, _)) = split_partition_suffix(name) else {
        return name;
    };
    match vars::SlotSuffixMask::new(gbl_ops) {
        Ok(Some(mask)) => match mask.split(name) {
            Some((base, _)) => base,
            None => name,
        },
        // Without slotting `_[a-z]` is never a slot suffix.
        Ok(None) => name,
        // Fall back to the lexical split on a slot query error. `parse_and_get_partition_io`
        // matches partition attributes against both the base name and the exact name, so neither
        // form's attributes are bypassed.
        Err(e) => {
            gbl_println!(
                gbl_ops,
                "Warning: failed to query device slots ({e}); treating `{name}` as slotted"
            );
            lexical_base
        }
    }
}

/// Virtual A/B snapshot cancellation action required before executing a partition write task.
enum SnapshotMergeCancel {
    /// No snapshot merge cancellation is required before scheduling the task.
    None,
    /// Target is `super`; read `misc` and cancel any active snapshot merge if present.
    IfPresent,
    /// Target modifies `userdata`, `metadata`, or another non-`misc` `Fdr::Yes` partition while
    /// the currently booted slot matches `source_slot` on a `Snapshotted` record in `misc` (e.g.
    /// after rolling back and rebooting into the pre-OTA slot); transition `msg` to `Cancelled` so
    /// the wiped snapshot cannot be resurrected.
    Message(MiscVirtualAbMessage),
}

/// Represents a GBL Fastboot async task.
struct Task<'a, 'b, 'f, B: BlockIo, P2: BufferPool, P: BufferPool> {
    workload: TaskWorkload<'a, 'b, 'f, B, P2, P>,
    context: [u8; MAX_COMMAND_SIZE],
}

impl<'a, 'b, 'f, B: BlockIo, P2: BufferPool, P: BufferPool> Task<'a, 'b, 'f, B, P2, P> {
    /// Creates a new instance with the given workload and context description callback.
    /// The context description is defined as a callback to support string formatting
    /// on a provided buffer.
    fn new(
        workload: TaskWorkload<'a, 'b, 'f, B, P2, P>,
        mut f: impl FnMut(&mut dyn Write) -> Result<(), core::fmt::Error>,
    ) -> Self {
        let mut s = Self { workload, context: [0u8; MAX_COMMAND_SIZE] };
        let _ = f(&mut FormattedBytes::new(&mut s.context[..]));
        s
    }

    /// Runs the task and returns the result.
    async fn run_checked(&mut self) -> Result<(), Error> {
        self.workload.run(false).await
    }

    /// Runs the task. Panics on error.
    ///
    /// The method is intended for use in the context of parallel/background async tasks where
    /// errors can't be easily handled by the main routine.
    async fn run(mut self) {
        if let Err(e) = self.workload.run(true).await {
            panic!(
                "A Fastboot async task failed: {e:?}, context: {}",
                from_utf8(&self.context[..]).unwrap_or("")
            )
        }
    }

    /// Checks if task is None.
    fn is_none(&self) -> bool {
        matches!(self.workload, TaskWorkload::None)
    }
}

impl<'a, 'b, 'f, B: BlockIo, P2: BufferPool, P: BufferPool> Default for Task<'a, 'b, 'f, B, P2, P> {
    fn default() -> Self {
        // Creates a noop task. This is mainly used for type inference for inline declaration of
        // pre-allocated task pool.
        Self::new(TaskWorkload::None, |_| Ok(()))
    }
}

/// Contains the load buffer layout of images loaded by "fastboot boot".
#[derive(Clone, Debug, Default, PartialEq)]
pub enum LoadedImageInfo {
    /// None
    #[default]
    None,
    /// Android loaded images. Images start at offset 0 of their `BootBuffer` buffers.
    Android {
        /// Size of ramdisk.
        ramdisk: usize,
        /// Size of fdt.
        fdt: usize,
        /// Raw decompressed size of kernel.
        kernel: usize,
    },
    /// Fuchsia loaded images.
    #[cfg(feature = "fuchsia")]
    Fuchsia {
        /// Address range of ZBI items.
        zbi_items: Range<*const u8>,
        /// Address range of kernel.
        kernel: Range<*const u8>,
        /// Selected slot,
        slot: SlotIndex,
    },
}

/// Helper function for splitting loaded android images from a boot buffer. Images are sliced from
/// offset 0 of their `boot_buffer` buffers.
pub fn split_loaded_android<'a>(
    info: LoadedImageInfo,
    mut boot_buffer: BootBuffer<'a>,
) -> Option<(&'a [u8], &'a [u8], LoadedKernel<'a>, &'a mut [u8])> {
    let LoadedImageInfo::Android { ramdisk, fdt, kernel } = info else {
        return None;
    };
    let unused = boot_buffer.boot_items().split_unused();
    let kernel = LoadedKernel::new(boot_buffer.kernel, kernel).ok()?;
    Some((&boot_buffer.ramdisk[..ramdisk], &boot_buffer.fdt[..fdt], kernel, unused))
}

/// Contains result data returned by GBL Fastboot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GblFastbootResult {
    /// Buffer layout for images loaded by "fastboot boot"
    pub loaded_image_info: LoadedImageInfo,
    /// Slot suffix that was last set active by "fastboot set_active"
    pub last_set_active_slot: Option<char>,
    /// Whether to stop in fastboot mode after load verify fixup.
    pub pause_in_fastboot: bool,
}

impl GblFastbootResult {
    /// Splits the given buffer into `(zbi_items, kernel)` according to layout info in
    /// `Self::loaded_image_info` if it is a `Some(LoadedImageInfo::Fuchsia)`. `load` should be the
    /// same buffer passed to GblFastboot.
    #[cfg(feature = "fuchsia")]
    pub(crate) fn split_loaded_fuchsia<'a>(
        &self,
        load: &'a mut [u8],
    ) -> Option<(&'a mut [u8], &'a mut [u8])> {
        let LoadedImageInfo::Fuchsia { zbi_items, kernel, .. } = &self.loaded_image_info else {
            return None;
        };
        let zbi_items = sub_slice_range(&load.as_ptr_range(), zbi_items).unwrap();
        let kernel = sub_slice_range(&load.as_ptr_range(), kernel).unwrap();
        let (zbi_items_buf, rem) = load[zbi_items.start..].split_at_mut(zbi_items.len());
        let (kernel_buf, _) = rem[kernel.start - zbi_items.end..].split_at_mut(kernel.len());
        Some((zbi_items_buf, kernel_buf))
    }
}

/// Computes the index range of `sub` in the parent slice `buf`.
///
/// Returns None if the `sub` is not a subslice of `buf`
#[cfg(feature = "fuchsia")]
fn sub_slice_range(buf: &Range<*const u8>, sub: &Range<*const u8>) -> Option<Range<usize>> {
    let start = (sub.start as usize).checked_sub(buf.start as _)?;
    let end = (sub.end as usize).checked_sub(buf.start as _)?;
    (sub.end <= buf.end).then_some(start..end)
}

// Represents GBL specific stage data type
#[derive(Copy, Clone, Debug)]
enum StageDataType {
    LoadedKernel,
    LoadedRamdisk,
    LoadedFdt,
    Trace,
}

#[derive(Default)]
pub(crate) struct GblFbData<'a> {
    pub(crate) boot_buffer: BootBuffer<'a>,
    pub(crate) load_result: Option<Result<LoadedImages<'a>, &'a IntegrationError>>,
    pub(crate) async_task_state: Option<&'a Shared<AsyncTaskState>>,
}

/// Enum indicating how to resolve a fastboot partition name.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolveMode {
    /// If an exact match isn't found, try appending the current slot only.
    CurrentSlot,
    /// If an exact match isn't found, try appending all slots.
    AllSlots,
}

/// `GblFastbootState` holds the fastboot session state for [GblFastboot].
///
/// # Lifetimes
///
/// * `'a`: [GblOps] and disks lifetime.
/// * `'b`: Lifetime for the buffer allocated by `P`.
/// * `'c`: Lifetime of the pinned [Future]s in task container `task`.
/// * `'d`: Lifetime of the borrowed `tasks` object.
/// * `'f`: Backing slice lifetime of the optional dedicated [`FillBuffer`].
///
/// # Generics
///
/// * `B`: Type that implements [BlockIo] in the [Disk] parameter of [GblDisk] for `Self::disks`.
/// * `P2`: Type of scratch buffer in the [Disk] parameter of [GblDisk] for `Self::disks`.
/// * `T`: Type of gpt buffer in the [Gpt] parameter of [GblDisk] for `Self::disks`.
/// * `P`: Type of `Self::buffer_pool` which implements [BufferPool].
/// * `C`: Type of `Self::tasks` which implements [PinFutContainerTyped].
/// * `F`: Type of [Future] stored by `Self::Tasks`.
struct GblFastbootState<'a, 'b, 'c, 'd, 'f, B, P2, T, P, C, F>
where
    B: BlockIo,
    P2: BufferPool,
    T: DerefMut<Target = [u8]>,
    P: BufferPool,
{
    // We store the partition devices returned by `gbl_ops.disks()` directly instead of getting it
    // from `gbl_ops` later because we need to establish to the compiler that the hidden type of
    // [BlockIo] in `GblDisk<Disk<impl BlockIO...>...>` returned by `gbl_ops.disks()` will be the
    // same as the [BlockIo] type (denoted as B) in the function pointer
    // `task_mapper`: fn(Task<'a, 'b, 'f, B, P2, P>) -> F`. Otherwise, compiler won't allow
    // `fn flash()` to call `task_mapper` with a `Task` constructed from
    // `GblDisk<Disk<impl BlockIO...>...>`.
    disks: &'a [GblDisk<Disk<B, P2>, Gpt<T>>],
    buffer_pool: &'b Shared<P>,
    fill_buffer: Option<&'b FillBuffer<'f>>,
    task_mapper: fn(Task<'a, 'b, 'f, B, P2, P>) -> F,
    tasks: &'d Shared<C>,
    current_download_buffer: Option<ScopedBuffer<'b, P>>,
    current_download_size: usize,
    // CRC32 of the current download, computed while it was received.
    current_download_crc: Option<u32>,
    enable_async_task: bool,
    expected_download_crc: Option<u32>,
    default_block: Option<usize>,
    data: GblFbData<'b>,
    stage_data_type: Option<StageDataType>,
    // Stores the taken trace.
    gbl_trace: Option<(&'static mut [u8], usize)>,
    result: GblFastbootResult,
    async_info_sent: bool,
    pending_misc_task: bool,
    data_command_log: DataCommandLog,
    // Introduces marker type so that we can enforce constraint 'd <= min('b, 'c).
    // The constraint is expressed in the implementation block for the `FastbootImplementation`
    // trait.
    _tasks_context_lifetime: PhantomData<&'c P>,
}

/// `GblFastboot` implements fastboot commands in the GBL context.
///
/// # Lifetimes
///
/// * `'d`: Lifetime of the borrowed `gbl_ops` object.
///
/// # Generics
///
/// * `G`: Type of `Self::gbl_ops` which implements [GblOps].
/// * `S`: Type of `Self::state` ([GblFastbootState]).
struct GblFastboot<'d, G, S> {
    pub(crate) gbl_ops: &'d mut G,
    state: S,
}

// See definition of [GblFastboot] and [GblFastbootState] for docs on lifetimes and generics.
impl<'a: 'c, 'b: 'c, 'c, 'd, 'f: 'c, G, B, P2, T, P, C, F>
    GblFastboot<'d, G, GblFastbootState<'a, 'b, 'c, 'd, 'f, B, P2, T, P, C, F>>
where
    G: GblOps<'a>,
    B: BlockIo,
    P2: BufferPool,
    T: DerefMut<Target = [u8]>,
    P: BufferPool,
    C: PinFutContainerTyped<'c, F>,
    F: Future<Output = ()> + 'c,
{
    /// Creates a new [GblFastboot] without a dedicated fill buffer.
    ///
    /// Delegates to [`Self::new_with_fill`] with `fill_buffer = None`.
    fn new(
        gbl_ops: &'d mut G,
        disks: &'a [GblDisk<Disk<B, P2>, Gpt<T>>],
        task_mapper: fn(Task<'a, 'b, 'f, B, P2, P>) -> F,
        tasks: &'d Shared<C>,
        buffer_pool: &'b Shared<P>,
        data: GblFbData<'b>,
    ) -> Self {
        Self::new_with_fill(gbl_ops, disks, task_mapper, tasks, buffer_pool, None, data)
    }

    /// Creates a new [GblFastboot] with an optional dedicated [`FillBuffer`].
    ///
    /// # Args
    ///
    /// * `gbl_ops`: An implementation of `GblOps`.
    /// * `disks`: The disk devices returned by `gbl_ops.disks()`. This is needed for expressing the
    ///   property that the hidden [BlockIo] type is the same as that in `task_mapper`.
    /// * `task_mapper`: A function pointer that maps `Task<'a, 'b, 'f, B, P2, P>` to the target
    ///   [Future] type `F` for input to `PinFutContainerTyped<F>::add_with()`.
    /// * `tasks`: A shared instance of `PinFutContainerTyped<F>`.
    /// * `buffer_pool`: A shared instance of `BufferPool`.
    /// * `fill_buffer`: An optional dedicated [`FillBuffer`] used by `stream-fill` tasks before
    ///   falling back to `buffer_pool`.
    /// * `data`: Additional data provided to fastboot.
    ///
    /// The combination of `task_mapper` and `tasks` allows type `F`, which will be running the
    /// async function `Task::run()`, to be defined at the callsite. This is necessary for the
    /// usage of preallocated pinned futures (by `run_gbl_fastboot_stack()`) because the returned
    /// type of a `async fn` is compiler-generated and can't be named. The only way to create a
    /// preallocated slice of anonymous future is to keep the type generic and pass in the
    /// anonymous future instance at the initialization callsite (aka defining use) and let compiler
    /// infer and propagate it.
    fn new_with_fill(
        gbl_ops: &'d mut G,
        disks: &'a [GblDisk<Disk<B, P2>, Gpt<T>>],
        task_mapper: fn(Task<'a, 'b, 'f, B, P2, P>) -> F,
        tasks: &'d Shared<C>,
        buffer_pool: &'b Shared<P>,
        fill_buffer: Option<&'b FillBuffer<'f>>,
        data: GblFbData<'b>,
    ) -> Self {
        let state = GblFastbootState {
            disks,
            task_mapper,
            tasks,
            buffer_pool,
            fill_buffer,
            current_download_buffer: None,
            current_download_size: 0,
            current_download_crc: None,
            enable_async_task: false,
            expected_download_crc: None,
            default_block: None,
            data,
            stage_data_type: None,
            gbl_trace: None,
            result: Default::default(),
            async_info_sent: false,
            pending_misc_task: false,
            data_command_log: Default::default(),
            _tasks_context_lifetime: PhantomData,
        };
        Self { gbl_ops, state }
    }

    /// Returns the shared task container.
    // Rust edition 2024 by default catpures all lifetimes, which is unnecessarily strict. Thus use
    // explicit `use` capture. Rust requires all type parameters be added in use.
    fn tasks(
        &self,
    ) -> &'d Shared<impl PinFutContainerTyped<'c, F> + use<'c, G, B, P2, T, P, C, F>> {
        self.state.tasks
    }

    /// Logs the summary of the data commands that `log_command()` counted instead of logging.
    fn flush_data_command_log(&mut self) {
        if let Some(log) = self.state.data_command_log.take() {
            gbl_println!(self.gbl_ops, "Fastboot Command: ... and {log}");
        }
    }

    /// Listens on the given transports and TCP channels and runs fastboot.
    async fn run<Tr: GblGenericTransport, Tcp: GblTcpStream>(
        &mut self,
        transports: &mut [Tr],
        mut tcp: Option<Tcp>,
    ) {
        if transports.is_empty() && tcp.is_none() {
            gbl_println!(self.gbl_ops, "No transports found for GBL Fastboot");
            return;
        }
        let tasks = self.tasks();
        let async_task_state = self.state.data.async_task_state;
        // The fastboot command loop task for interacting with the remote host.
        let cmd_loop_end = Shared::from(false);
        let trace_config_orig = gbl_trace_get_enable();

        // This is main loop for processing all transports one by one.
        // `process_next_command()` may be calling `receive()` multiple times.
        // This may delay processing of other protocols.
        //
        // E.g.
        // If any transport protocol perform long operation like `flash`.
        // It would delay calls to transport implementation responsible for UI.
        let cmd_loop_task = &mut pin!(async {
            // Disable tracing by default to avoid having too many polling traces.
            let _guard = TraceGuard::new(false);
            // For packet-based `GblGenericTransport`s, each command is a separate
            // `process_next_command()` call and background tasks run across the idle polling
            // iterations between commands, so the guard is retained across iterations unless a TCP
            // session takes over. By contrast, `v.run_session()` spans an entire multi-command TCP
            // session.
            let mut active_transport_guard = None;
            'outer: loop {
                for t in transports.iter_mut() {
                    if t.has_packet() {
                        // Enable trace when actually doing useful work.
                        let _guard = TraceGuard::new(trace_config_orig);
                        active_transport_guard.get_or_insert_with(|| {
                            ActiveTransportGuard::new(async_task_state, Tr::MAX_SYNC_WRITE_SLICE)
                        });
                        match process_next_command(t, self).await {
                            Ok(true) => break 'outer,
                            Err(e) => {
                                self.flush_data_command_log();
                                gbl_println!(self.gbl_ops, "GBL Fastboot transport error: {e}");
                            }
                            _ => (),
                        };
                    }
                }

                if let Some(v) = tcp.as_mut()
                    && v.accept_new()
                {
                    // Enable trace when actually doing useful work.
                    let _guard = TraceGuard::new(trace_config_orig);
                    active_transport_guard = None;
                    let res = {
                        let _transport_guard =
                            ActiveTransportGuard::new(async_task_state, Tcp::MAX_SYNC_WRITE_SLICE);
                        v.run_session(self).await
                    };
                    self.flush_data_command_log();
                    match res {
                        Ok(()) => break 'outer,
                        Err(e) if e != fastboot::Error::Disconnected => {
                            gbl_println!(self.gbl_ops, "GBL Fastboot TCP session error: {e}");
                        }
                        _ => (),
                    };
                }

                yield_now().await;
            }
            drop(active_transport_guard);
            *cmd_loop_end.borrow_mut() = true;
        });

        // Schedules [Task] spawned by GBL fastboot.
        let gbl_fb_tasks = &mut pin!(async {
            // Disable tracing for the poll loop. async tasks polled by poll_all() have their local
            // trace config.
            let _guard = TraceGuard::new(false);
            while tasks.borrow_mut().poll_all(async_task_state) > 0 || !*cmd_loop_end.borrow_mut() {
                yield_now().await;
            }
        });

        let _ = join_mut(cmd_loop_task, gbl_fb_tasks).await;
    }
}

impl<'a: 'c, 'b: 'c, 'c, 'd, 'f: 'c, B, P2, T, P, C, F>
    GblFastbootState<'a, 'b, 'c, 'd, 'f, B, P2, T, P, C, F>
where
    B: BlockIo,
    P2: BufferPool,
    T: DerefMut<Target = [u8]>,
    P: BufferPool,
    C: PinFutContainerTyped<'c, F>,
    F: Future<Output = ()> + 'c,
{
    /// Extracts the next argument and verifies that it is a valid block device ID if present.
    ///
    /// # Returns
    ///
    /// * Returns `Ok(Some(blk_id))` if next argument is present and is a valid block device ID.
    /// * Returns `None` if next argument is not available and there are more than one block
    ///   devices.
    /// * Returns `Err(())` if next argument is present but is an invalid block device ID.
    fn check_next_arg_blk_id<'s>(
        &self,
        args: &mut impl Iterator<Item = &'s str>,
    ) -> CommandResult<Option<usize>> {
        let devs = self.disks;
        let blk_id = match next_arg(args) {
            Some(v) => {
                let v = FromHexStr::try_from_hex_str(v)?;
                // Checks out of range.
                devs.get(v).ok_or("Invalid block ID")?;
                Some(v)
            }
            _ => self.default_block,
        };
        let blk_id = blk_id.or((devs.len() == 1).then_some(0));
        Ok(blk_id)
    }

    /// Returns the ID of the only GPT block device, or if multiple GPT-capable block devices
    /// exist, the only one that currently holds a valid GPT. Returns `None` if zero or multiple
    /// devices match.
    fn unique_gpt_blk_id(&self) -> Option<usize> {
        let unique_disk = |pred: fn(&GblDisk<_, _>) -> bool| {
            let mut ids = self.disks.iter().enumerate().filter_map(|(i, v)| pred(v).then_some(i));
            match (ids.next(), ids.next()) {
                (Some(id), None) => Some(id),
                _ => None,
            }
        };
        unique_disk(GblDisk::is_gpt).or_else(|| unique_disk(GblDisk::has_valid_gpt))
    }

    /// Parses and checks the argument for "fastboot flash gpt/<blk_idx>/"resize".
    ///
    /// Also verifies that the device is critically-unlocked if necessary.
    ///
    /// # Returns
    ///
    /// * Returns `Ok(Some((blk_idx, resize)))` if command is a GPT flashing command.
    /// * Returns `Ok(None)` if command is not a GPT flashing command.
    /// * Returns `Err()` otherwise.
    pub(crate) fn parse_flash_gpt_args(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        part: &str,
    ) -> CommandResult<Option<(usize, bool)>> {
        // Syntax: flash gpt/<blk_idx>/"resize"
        let mut args = part.split('/');
        if next_arg(&mut args).filter(|v| *v == FLASH_GPT_PART).is_none() {
            return Ok(None);
        }
        // Parses block device ID. Falls back to `unique_gpt_blk_id()` if not resolved, so that raw
        // or unformatted devices do not make a single valid GPT target ambiguous.
        let blk_id = self
            .check_next_arg_blk_id(&mut args)?
            .or_else(|| self.unique_gpt_blk_id())
            .ok_or("Block ID is required for flashing GPT")?;
        // Parses resize option.
        let resize = match next_arg(&mut args) {
            Some("resize") => true,
            Some(_) => return Err("Unknown argument".into()),
            _ => false,
        };
        // Check the critical lock - GPT modification gives the ability to modify any other
        // partition, so we check for full-disk access.
        self.check_full_disk_critical_unlocked(gbl_ops)?;
        Ok(Some((blk_id, resize)))
    }

    /// Helper for parsing partition argument.
    ///
    ///   <partition>/<blk id>/<offset>/<size>
    fn parse_partition_arg<'s>(
        &self,
        part: &'s str,
    ) -> CommandResult<(Option<&'s str>, Option<usize>, Option<u64>, Option<u64>)> {
        let mut args = part.split('/');
        // Parses partition name.
        let part = next_arg(&mut args);
        // Parses block device ID.
        let blk_id = self.check_next_arg_blk_id(&mut args)?;
        // Parses sub window offset.
        let window_offset = FromHexStr::parse_optional(next_arg(&mut args))?;
        // Parses sub window size.
        let window_size = FromHexStr::parse_optional(next_arg(&mut args))?;
        Ok((part, blk_id, window_offset, window_size))
    }

    /// Helper for resolving the block device ID and partition info for given optional partition
    /// name and block device ID.
    ///
    /// Returns `Err(Error::PartitionNotFound)` if the partition does not exist on GBL's disks.
    fn find_partition<'s>(
        &self,
        part: Option<&'s str>,
        blk_id: Option<usize>,
    ) -> Result<(usize, Partition), Error> {
        let devs = self.disks;
        // Checks uniqueness of the partition and resolves its block device ID.
        let find = |p: Option<&'s str>| match blk_id {
            None => Ok::<_, Error>(check_part_unique(devs, p.ok_or(Error::NotUnique)?)?),
            Some(v) => {
                let dev = devs.get(v).ok_or(Error::NotFound)?;
                Ok((v, dev.find_partition(p)?))
            }
        };
        Ok(match find(part) {
            // Some legacy Fuchsia devices in the field uses name "fuchsia-fvm" for the standard
            // "fvm" partition. However all of our infra uses the standard name "fvm" when flashing.
            // Here we do a one off mapping if the device falls into this case. Once we have a
            // solution for migrating those devices off the legacy name, we can remove this.
            //
            // If we run into more of such legacy aliases that we can't migrate, consider adding
            // interfaces in GblOps for this.
            #[cfg(feature = "fuchsia")]
            Err(Error::PartitionNotFound) if part == Some("fvm") => find(Some("fuchsia-fvm"))?,
            v => v?,
        })
    }

    /// Resolves partition targets with special handling for slotted syntax.
    ///
    /// The following are checked in order:
    ///
    ///  1. If there is an exact match of a partition, return the match
    ///  2. If target has format `<base>_ab`, override `resolve_mode` to [ResolveMode::AllSlots]
    ///  3. Depending on [ResolveMode]:
    ///     * `CurrentSlot`: look for `<base>_<current slot>`
    ///     * `AllSlots`: look for all `<base>_<slot>` partitions
    ///
    /// # Arguments
    ///
    /// * `target`: the given target name, or `None` for raw disk access.
    /// * `blk_id`: the block device to locate the partition on, or `None` for any.
    /// * `resolve_mode`: default name resolution behavior.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    ///
    /// * The base name of the resolved partition without its device slot suffix (if any), or
    ///   `None` for raw disk.
    /// * The list of `(block device ID, Partition)` tuples corresponding to this partition.
    ///
    /// # Errors
    ///
    /// * `Error::PartitionNotFound` if neither `target` nor any `<base>_<slot>` variant exists.
    /// * `Error::PartitionSlotMissing(slot)` if `<base>_<slot>` variants exist for some device
    ///   slots but not for the one(s) required by `resolve_mode`.
    fn resolve_slotted_partitions<'s>(
        &self,
        gbl_ops: &mut impl GblOps<'a>,
        target: Option<&'s str>,
        blk_id: Option<usize>,
        resolve_mode: ResolveMode,
    ) -> Result<(Option<&'s str>, ArrayVec<(usize, Partition), MAX_IO_PARTS>), Error> {
        match self.find_partition(target, blk_id) {
            // If there is an exact match, use it.
            Ok(block_id_and_part) => {
                let basename = target.map(|name| strip_device_slot_suffix(gbl_ops, name));
                Ok((basename, [block_id_and_part].into_iter().collect()))
            }
            // If we didn't match but have a target name, check for slot suffixes.
            Err(Error::PartitionNotFound) if target.is_some() => {
                let target = target.unwrap();

                // Without slotting there are no slotted variants to resolve `target` to.
                let Some(slot_count) = vars::slot_count_if_supported(gbl_ops)? else {
                    return Err(Error::PartitionNotFound);
                };

                // `_ab` suffix is a way for users to force all-slots mode.
                let (base, resolve_mode) = match target.strip_suffix("_ab") {
                    Some(base) => (base, ResolveMode::AllSlots),
                    None => (target, resolve_mode),
                };
                let find_slotted = |slot: Suffix| {
                    self.find_partition(Some(slotted_part(base, Some(slot)).as_str()), blk_id)
                };

                let mut res = ArrayVec::new();
                match resolve_mode {
                    ResolveMode::AllSlots => {
                        // Every device slot must exist.
                        let mut missing = None;
                        for idx in 0..slot_count {
                            let slot = gbl_ops.get_slot_suffix(idx)?;
                            match find_slotted(slot) {
                                Ok(v) => res
                                    .try_push(v)
                                    .map_err(|_| Error::TooManyPartitions(MAX_IO_PARTS))?,
                                Err(Error::PartitionNotFound) => missing = missing.or(Some(slot)),
                                Err(e) => return Err(e),
                            }
                        }
                        match missing {
                            _ if res.is_empty() => return Err(Error::PartitionNotFound),
                            Some(slot) => return Err(Error::PartitionSlotMissing(slot.as_char())),
                            None => {}
                        }
                    }
                    ResolveMode::CurrentSlot => {
                        let current = gbl_ops.get_current_slot()?.suffix;
                        match find_slotted(current) {
                            Ok(v) => res.push(v),
                            // Only probe the other slots when the current one is missing, to
                            // tell "missing for this slot" apart from "does not exist at all".
                            Err(Error::PartitionNotFound) => {
                                for idx in 0..slot_count {
                                    let slot = gbl_ops.get_slot_suffix(idx)?;
                                    if slot != current && find_slotted(slot).is_ok() {
                                        return Err(Error::PartitionSlotMissing(current.as_char()));
                                    }
                                }
                                return Err(Error::PartitionNotFound);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                Ok((Some(base), res))
            }
            // Failed to find the partition.
            Err(e) => Err(e),
        }
    }

    /// Converts a fastboot disk access target into an I/O object.
    ///
    /// This does a few things:
    ///
    /// 1. Parses the target, which could be a simple partition name or something more complex
    ///    e.g. using the extended partition syntax.
    /// 2. Checks for access permission to make sure the caller is allowed to read or write
    ///    the target.
    /// 3. Creates a [MultiPartitionIo] that can be used to access the corresponding disk bytes.
    /// 4. Waits asynchronously until the [MultiPartitionIo] is ready to use.
    ///
    /// # Arguments
    ///
    /// * `target`: the provided flash/fetch target.
    /// * `read_only`: true to restrict the IO to read-only.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    ///
    /// * The [MultiPartitionIo] for disk access
    /// * An [Fdr] indicating whether we need to FDR after modifying these partitions
    /// * A [SnapshotMergeCancel] action to perform in [Self::schedule_task] before modifying disk
    ///
    /// If FDR is required, the caller must call [sync_tasks_and_fdr] after registering the I/O
    /// task to ensure proper sequencing and disk consistency.
    async fn parse_and_get_partition_io<'s, A: AccessMode>(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        target: &'s str,
    ) -> CommandResult<(MultiPartitionIo<'a, B, P2, MAX_IO_PARTS, A>, Fdr, SnapshotMergeCancel)>
    {
        let (part, blk_id, off, sz) = self.parse_partition_arg(target)?;

        // Currently raw disk access is only allowed for:
        //   * dev builds
        //   * unlocked prod builds for read-only access (i.e. `fastboot fetch`)
        if part.is_none() && !(cfg!(feature = "gbl_dev") || A::IS_READ_ONLY) {
            return Err("partition name is required".into());
        }

        let (basename, block_ids_and_parts) =
            self.resolve_slotted_partitions(gbl_ops, part, blk_id, ResolveMode::CurrentSlot)?;

        // Determine if we need to FDR, check critical lock protection, and enforce Virtual A/B
        // write guards.
        let (fdr, snapshot_cancel) = if A::IS_READ_ONLY {
            // Read-only access never requires FDR, critical lock, or snapshot cancellation.
            (Fdr::No, SnapshotMergeCancel::None)
        } else {
            match basename {
                // Named partition access.
                Some(basename) => {
                    // Check partition attributes for FDR or critical. An attribute declared for
                    // either the resolved base name or the exact requested name is honored.
                    let (mut fdr, mut critical) = (Fdr::No, Critical::No);
                    for attr in gbl_ops.avb_read_partition_attributes()? {
                        let name = attr.name.as_str();
                        if name != basename && Some(name) != part {
                            continue;
                        }
                        if attr.fdr == Fdr::Yes {
                            fdr = Fdr::Yes;
                        }
                        if attr.critical == Critical::Yes {
                            critical = Critical::Yes;
                        }
                    }
                    if critical == Critical::Yes {
                        self.check_critical_unlocked(gbl_ops)?
                    }
                    // During an unmerged Virtual A/B OTA, `userdata` holds the COW snapshot files,
                    // `metadata` holds `libsnapshot` state and COW block mappings, and `misc` holds
                    // `MiscVirtualAbMessage`. Overwriting or erasing any of them (or any partition
                    // configured with `Fdr::Yes`, such as `cache`, whose modification triggers
                    // `factory_data_reset()` and cryptographically shreds `userdata`) while leaving
                    // `super` untouched or half-merged breaks the COW state needed to mount or
                    // finish merging `super`.
                    //
                    // `userdata`, `metadata`, and `misc` are fixed Android platform requirements
                    // (mandated by the Virtual A/B spec, `fastbootd`, and `first_stage_init`, and
                    // already assumed by GBL for `MISC_PARTITION` and default FDR attributes)
                    // rather than device-specific names configured via `GBL_EFI_AVB_PROTOCOL`.
                    let snapshot_cancel = if basename == SUPER_PARTITION {
                        // Defer reading/canceling `misc` to `schedule_task` so download, range, and
                        // stream CRC checks run before mutating `misc`.
                        SnapshotMergeCancel::IfPresent
                    } else if matches!(basename, "userdata" | "misc" | "metadata")
                        || fdr == Fdr::Yes
                    {
                        match self.read_virtual_ab_msg_if_present(gbl_ops).await? {
                            Some(msg)
                                if matches!(
                                    self.effective_merge_status(gbl_ops, &msg)?,
                                    MergeStatus::Snapshotted | MergeStatus::Merging
                                ) =>
                            {
                                return Err(
                                    "Cannot flash/erase partition while a snapshot update is in \
                                    progress"
                                        .into(),
                                );
                            }
                            Some(msg)
                                if msg.merge_status() == MergeStatus::Snapshotted
                                    && basename != MISC_PARTITION =>
                            {
                                // Currently booted slot matches `source_slot` (e.g. after rolling
                                // back and rebooting into the pre-OTA slot), permitting writes to
                                // `userdata`, `metadata`, and `Fdr::Yes` partitions. Wiping them
                                // destroys the COW backing files and `/metadata/ota` rollback
                                // markers, so transition `misc` to `Cancelled` once the write task
                                // is scheduled.
                                SnapshotMergeCancel::Message(msg)
                            }
                            _ => SnapshotMergeCancel::None,
                        }
                    } else {
                        SnapshotMergeCancel::None
                    };
                    if basename == MISC_PARTITION {
                        self.pending_misc_task = true;
                    }
                    (fdr, snapshot_cancel)
                }
                // Raw disk access.
                None => {
                    // Critical only if the device has defined any critical partitions.
                    // If we have critically-protected partitions, we must also critically-protect
                    // raw disk access or else it defeats the purpose since raw disk writes could
                    // get around the critical lock. We could try to lookup which partition(s) this
                    // raw access hits and be more precise with the lock, but we should wait until
                    // we have a use case before adding that complexity.
                    self.check_full_disk_critical_unlocked(gbl_ops)?;
                    self.pending_misc_task = true;

                    // No FDR.
                    // Raw disk access is advanced usage, it's up the caller to know if they're
                    // messing with userdata or not, and auto-triggering FDR on non-secure disk
                    // modification is a developer convenience, not security load-bearing.
                    (Fdr::No, SnapshotMergeCancel::None)
                }
            }
        };

        // We've checked locking and FDR requirements, we can grab the I/O now.
        let part_io = self.get_partition_io_unchecked::<A>(block_ids_and_parts, off, sz).await?;
        Ok((part_io, fdr, snapshot_cancel))
    }

    /// Creates a [MultiPartitionIo] from resolved partitions.
    ///
    /// Note: the caller MUST ensure that partition attributes are respected, this function does
    /// not apply any lock or FDR checks.
    ///
    /// # Arguments
    ///
    /// * `block_ids_and_parts`: a list of resolved block IDs and partition locations
    /// * `off`: the offset within the partition
    /// * `sz`: the size within the partition
    ///
    /// # Returns
    ///
    /// The [MultiPartitionIo] for disk access.
    async fn get_partition_io_unchecked<A: AccessMode>(
        &mut self,
        block_ids_and_parts: ArrayVec<(usize, Partition), MAX_IO_PARTS>,
        off: Option<u64>,
        sz: Option<u64>,
    ) -> CommandResult<MultiPartitionIo<'a, B, P2, MAX_IO_PARTS, A>> {
        let _guard = TraceGuard::new(false);
        loop {
            // Determine the exact byte range on each disk we're going to use.
            //
            // We re-create this list on each loop so that we can pass ownership into
            // `create_multi_partition_io()`, otherwise we'd have to clone it. Since N is small
            // it probably doesn't matter either way, but a potential stack overflow is much worse
            // than a negligible amount of extra time for fastboot operations.
            let mut parts_info = ArrayVec::new();
            for (id, part) in &block_ids_and_parts {
                let (start, end) = part.sub(off, sz)?;
                parts_info.push((*id, start, end));
            }

            match crate::partition::create_multi_partition_io::<_, _, _, A>(self.disks, parts_info)
            {
                Err(Error::NotReady) => yield_now().await,
                v => return Ok(v?),
            }
        }
    }

    /// Waits until a Disk device is ready and get the [PartitionIo] for `part`.
    pub async fn wait_partition_io(
        &self,
        blk: usize,
        part: Option<&str>,
    ) -> CommandResult<PartitionIo<'a, B, P2>> {
        let _guard = TraceGuard::new(false);
        loop {
            match self.disks[blk].partition_io(part) {
                Err(Error::NotReady) => yield_now().await,
                v => return Ok(v?),
            }
        }
    }

    /// Schedules a partition write [Task] after performing any required `misc` Virtual A/B
    /// snapshot cancellation (`snapshot_cancel`). If `Self::enable_async_task` is true, adds
    /// `task` to the background task list; otherwise executes `task` directly.
    ///
    /// # Arguments
    ///
    /// * `task`: the [Task] to run
    /// * `snapshot_cancel`: Virtual A/B `misc` cancellation action computed for this write target
    /// * `responder`: an object to send `INFO` messages back to the host with
    async fn schedule_task(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        task: &mut Task<'a, 'b, 'f, B, P2, P>,
        snapshot_cancel: SnapshotMergeCancel,
        responder: &mut impl InfoSender,
    ) -> CommandResult<()> {
        match snapshot_cancel {
            SnapshotMergeCancel::None => {}
            SnapshotMergeCancel::IfPresent => {
                self.cancel_active_snapshot_merge_if_present(gbl_ops).await?;
            }
            SnapshotMergeCancel::Message(msg) => {
                self.write_cancelled_virtual_ab_msg(gbl_ops, msg).await?;
            }
        }
        if self.enable_async_task {
            // `add_with` requires that the closure is lazily evaluated. If task cannot be
            // added, it must not be evaluated.
            self.tasks.borrow_mut().add_with(|| (self.task_mapper)(take(task)));
            if !task.is_none() {
                let _wait_guard = WaitingForAsyncTasksGuard::new(self.data.async_task_state);
                while !task.is_none() {
                    yield_now().await;
                    self.tasks.borrow_mut().add_with(|| (self.task_mapper)(take(task)));
                }
            }

            self.tasks.borrow_mut().poll_all(self.data.async_task_state);
            if !self.async_info_sent {
                let info = "Launched async task. Run \"oem gbl-sync-tasks\" to sync.";
                responder.send_info(info).await?;
                self.async_info_sent = true;
            }
        } else {
            task.run_checked().await?;
        }
        Ok(())
    }

    /// Waits for all async tasks to complete.
    ///
    /// Currently GBL fastboot only allows processing one command at a time, so any other
    /// transports will be blocked until this completes. One benefit of this is that new tasks
    /// can't be added while we're waiting here for the task pool to drain.
    ///
    /// INFO messages will be sent to the host if any async tasks are currently running that
    /// require blocking on; otherwise this will return immediately without any INFO.
    ///
    /// # Arguments
    ///
    /// * `responder`: an object to send `INFO` messages back to the host with
    /// * `tag`: a string to tag the `INFO` message with
    async fn sync_tasks(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        responder: &mut impl InfoSender,
        tag: &str,
    ) {
        let async_task_state = self.data.async_task_state;
        let mut num_tasks = 0;
        let mut wait_guard = None;
        loop {
            let new_num_tasks = self.tasks.borrow_mut().poll_all(async_task_state);
            if new_num_tasks == 0 {
                self.pending_misc_task = false;
                break;
            }
            if new_num_tasks != num_tasks {
                if let Err(e) = responder
                    .send_formatted_info(|f| {
                        write!(f, "{tag} waiting on {new_num_tasks} I/O task(s)").unwrap()
                    })
                    .await
                {
                    // We're probably broken if we can't transmit an INFO message, but just log
                    // the error and hope we can recover when we get back to the main loop.
                    gbl_println!(gbl_ops, "sync_tasks() failed to send INFO message: {}", e);
                }
                num_tasks = new_num_tasks;
            }
            // Once the initial INFO status has been sent, no bulk download is active until all
            // tasks finish, so allow synchronous storage backends to drain remaining writes at full
            // unchunked speed.
            wait_guard.get_or_insert_with(|| WaitingForAsyncTasksGuard::new(async_task_state));
            yield_now().await;
        }
    }

    /// Implementation for "fastboot oem gbl-sync-tasks".
    async fn oem_sync_tasks(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        responder: &mut impl InfoSender,
    ) -> CommandResult<()> {
        self.sync_tasks(gbl_ops, responder, "Sync").await;
        Ok(())
    }

    /// Re-reads GPT partition tables across all GPT block devices.
    async fn sync_gpts(&mut self, gbl_ops: &mut impl GblOps<'a>) {
        for (idx, disk) in self.disks.iter().enumerate().filter(|(_, d)| d.is_gpt()) {
            // GPT operations are not scheduled as background tasks. No need to wait.
            let had_valid_gpt = disk.has_valid_gpt();
            match disk.sync_gpt().await {
                Ok(Some(GptSyncResult::BothValid)) | Ok(None) => {}
                Ok(Some(GptSyncResult::NoValidGpt { .. })) if !had_valid_gpt => {}
                Ok(Some(res)) => gbl_println!(gbl_ops, "Block #{idx} GPT sync result: {res}"),
                Err(e) => gbl_println!(gbl_ops, "Block #{idx} error while syncing GPT: {e}"),
            }
        }
    }

    /// Sets the boot mode for the next reboot.
    ///
    /// On Android, updating the `misc` BCB is best-effort so that `fastboot reboot-*` commands do
    /// not hard-fail when `misc` is missing or not yet provisioned (e.g. during early factory
    /// bringup): on failure, a warning is logged and sent to the host as `INFO`.
    ///
    /// Returns whether the boot mode was persisted.
    async fn set_boot_mode(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        mode: AndroidBootMode,
        responder: &mut impl InfoSender,
    ) -> CommandResult<bool> {
        #[cfg(feature = "fuchsia")]
        if gbl_ops.expected_os_is_fuchsia()? {
            match mode {
                AndroidBootMode::BootloaderBootOnce => {
                    set_one_shot_bootloader(&mut GblAbrOps(gbl_ops), true)?;
                }
                AndroidBootMode::Recovery => {
                    set_one_shot_recovery(&mut GblAbrOps(gbl_ops), true)?;
                }
                _ => return Err(Error::Unsupported.into()),
            }
            return Ok(true);
        }

        if let Err(e) = read_bootloader_message_to(gbl_ops, self.data.boot_buffer.scratch())
            .and_then(|bcb| {
                bcb.update_boot_command(mode);
                write_bootloader_message(gbl_ops, bcb)
            })
        {
            gbl_println!(gbl_ops, "Warning: Failed to update BCB in misc partition: {e}");
            responder
                .send_formatted_info(|f| {
                    let _ = write!(f, "Warning: Failed to update misc BCB ({e})");
                })
                .await?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Drains background fastboot tasks if a pending background task could modify `misc`.
    async fn wait_pending_misc_task(&mut self) {
        if self.pending_misc_task {
            let _wait_guard = WaitingForAsyncTasksGuard::new(self.data.async_task_state);
            while self.tasks.borrow_mut().poll_all(self.data.async_task_state) > 0 {
                yield_now().await;
            }
            self.pending_misc_task = false;
        }
    }

    /// Reads the `MiscVirtualAbMessage` from `misc`, draining any pending `misc` write task and
    /// polling background fastboot tasks while awaiting disk I/O.
    async fn read_virtual_ab_msg(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
    ) -> Result<MiscVirtualAbMessage, Error> {
        self.wait_pending_misc_task().await;
        let tasks = self.tasks;
        let async_task_state = self.data.async_task_state;
        select(read_virtual_ab_message(gbl_ops), async {
            loop {
                yield_now().await;
                tasks.borrow_mut().poll_all(async_task_state);
            }
        })
        .await
        .0
        .unwrap()
    }

    /// Reads the `MiscVirtualAbMessage` from `misc` if Virtual A/B metadata is present and
    /// initialized.
    ///
    /// Returns `Ok(None)` silently when the target OS does not use Android `misc`
    /// (`Error::Unsupported`). When `misc` is absent (`Error::PartitionNotFound`), smaller than
    /// system space
    /// (`Error::OutOfRange`), or lacks a valid `MiscVirtualAbMessage` header at `misc` + 32 KiB
    /// (`Error::InvalidInput`), logs a console warning (so non-standard Boot Control HALs surface
    /// during bring-up) and returns `Ok(None)`. Propagates genuine storage/device I/O errors.
    async fn read_virtual_ab_msg_if_present(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
    ) -> CommandResult<Option<MiscVirtualAbMessage>> {
        match self.read_virtual_ab_msg(gbl_ops).await {
            Ok(msg) => Ok(Some(msg)),
            Err(Error::Unsupported) => Ok(None),
            Err(e @ (Error::PartitionNotFound | Error::OutOfRange | Error::InvalidInput)) => {
                gbl_println!(
                    gbl_ops,
                    "Warning: unusable Virtual A/B metadata in misc ({e}); skipping Virtual A/B \
                    guards"
                );
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Computes the effective Virtual A/B snapshot merge status from `msg`.
    ///
    /// Matches AOSP `libboot_control` (`GetMiscVirtualAbMergeStatus`): if `msg` records
    /// `MergeStatus::Snapshotted` and the currently booted slot (`GetCurrentSlot()`) matches
    /// `msg.source_slot()` (e.g. after rolling back and rebooting into the pre-OTA slot),
    /// `first_stage_init` will discard the snapshot on boot, so report `MergeStatus::None`.
    fn effective_merge_status(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        msg: &MiscVirtualAbMessage,
    ) -> Result<MergeStatus, Error> {
        let status = msg.merge_status();
        if status == MergeStatus::Snapshotted
            && current_slot_with_index(gbl_ops)?.map(|(idx, _)| idx) == Some(msg.source_slot())
        {
            return Ok(MergeStatus::None);
        }
        Ok(status)
    }

    /// Returns the current Virtual A/B snapshot merge status from `misc`, draining any pending
    /// `misc` write task and polling background fastboot tasks while awaiting disk I/O.
    pub(crate) async fn snapshot_merge_status(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
    ) -> CommandResult<MergeStatus> {
        let msg = self.read_virtual_ab_msg(gbl_ops).await?;
        Ok(self.effective_merge_status(gbl_ops, &msg)?)
    }

    /// Transitions `msg` in `misc` to `MergeStatus::Cancelled` if it represents an in-progress
    /// snapshot merge (`Snapshotted` or `Merging`).
    async fn write_cancelled_virtual_ab_msg(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        mut msg: MiscVirtualAbMessage,
    ) -> CommandResult<()> {
        if matches!(msg.merge_status(), MergeStatus::Snapshotted | MergeStatus::Merging) {
            msg.set_merge_status(MergeStatus::Cancelled);
            self.wait_pending_misc_task().await;
            let tasks = self.tasks;
            let async_task_state = self.data.async_task_state;
            select(write_virtual_ab_message(gbl_ops, msg), async {
                loop {
                    yield_now().await;
                    tasks.borrow_mut().poll_all(async_task_state);
                }
            })
            .await
            .0
            .unwrap()?;
        }
        Ok(())
    }

    /// Cancels an in-progress Virtual A/B snapshot merge (`Snapshotted` or `Merging`) by setting
    /// the merge status in `misc` to `MergeStatus::Cancelled`.
    ///
    /// If no snapshot merge is in progress, this is a no-op. Fails if `misc` is unavailable or
    /// uninitialized.
    async fn cancel_snapshot_merge(&mut self, gbl_ops: &mut impl GblOps<'a>) -> CommandResult<()> {
        let msg = self.read_virtual_ab_msg(gbl_ops).await?;
        self.write_cancelled_virtual_ab_msg(gbl_ops, msg).await
    }

    /// Cancels an in-progress Virtual A/B snapshot merge if Virtual A/B metadata is present and
    /// active in `misc`, no-oping when `misc` is missing, undersized, uninitialized, or
    /// non-Android.
    async fn cancel_active_snapshot_merge_if_present(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
    ) -> CommandResult<()> {
        if let Some(msg) = self.read_virtual_ab_msg_if_present(gbl_ops).await? {
            self.write_cancelled_virtual_ab_msg(gbl_ops, msg).await?;
        }
        Ok(())
    }

    /// Syncs all tasks and reboots.
    async fn sync_tasks_and_reboot(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        mode: RebootMode,
        mut resp: impl InfoSender + OkaySender,
    ) -> CommandResult<Infallible> {
        self.sync_tasks(gbl_ops, &mut resp, "Reboot").await;
        let (persisted, msg) = match mode {
            RebootMode::Normal => (true, "Rebooting..."),
            RebootMode::Bootloader => (
                self.set_boot_mode(gbl_ops, AndroidBootMode::BootloaderBootOnce, &mut resp).await?,
                "Rebooting to bootloader...",
            ),
            RebootMode::Fastboot => (
                self.set_boot_mode(gbl_ops, AndroidBootMode::Fastboot, &mut resp).await?,
                "Rebooting to userspace fastboot...",
            ),
            RebootMode::Recovery => (
                self.set_boot_mode(gbl_ops, AndroidBootMode::Recovery, &mut resp).await?,
                "Rebooting to recovery...",
            ),
        };
        resp.send_info(msg).await?;
        resp.send_okay("").await?;
        Ok(gbl_ops.reboot(mode, !persisted)?)
    }

    /// Syncs all tasks and performs factory data reset.
    ///
    /// It is important to sync tasks first rather than calling `gbl_ops.factory_data_reset()`
    /// directly because we allow devices to modify the disk as part of FDR if they want, e.g. to
    /// re-initialize user data partitions to a default state using the newly-rotated keys. We don't
    /// want to be modying the disk ourselves concurrently or we might end up in an inconsistent
    /// state.
    async fn sync_tasks_and_fdr(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        responder: &mut impl InfoSender,
    ) -> CommandResult<()> {
        gbl_println!(gbl_ops, "Performing FDR");
        self.sync_tasks(gbl_ops, responder, "FDR").await;
        Ok(gbl_ops.factory_data_reset()?)
    }

    /// Appends a staged payload as bootloader file.
    #[cfg(feature = "fuchsia")]
    async fn add_staged_bootloader_file(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        file_name: &str,
    ) -> CommandResult<()> {
        let buffer = gbl_ops
            .get_zbi_bootloader_files_buffer_aligned()
            .ok_or("No ZBI bootloader file buffer is provided")?;
        let data = self.current_download_buffer.as_mut().ok_or("No file staged")?;
        let data = &mut data[..self.current_download_size];
        let mut zbi = match ZbiContainer::parse(&mut buffer[..]) {
            Ok(v) => v,
            _ => ZbiContainer::new(&mut buffer[..])?,
        };
        let next_payload = zbi.get_next_payload()?;
        // Format: name length (1 byte) | name | file content.
        let (name_len, rest) = next_payload.split_at_mut_checked(1).ok_or("Buffer too small")?;
        let (name, rest) = rest.split_at_mut_checked(file_name.len()).ok_or("Buffer too small")?;
        let file_content = rest.get_mut(..data.len()).ok_or("Buffer too small")?;
        name_len[0] = file_name.len().try_into().map_err(|_| "File name length overflows 256")?;
        name.clone_from_slice(file_name.as_bytes());
        file_content.clone_from_slice(data);
        // Creates the entry;
        zbi.create_entry(
            ZbiType::BootloaderFile,
            0,
            Default::default(),
            1 + file_name.len() + data.len(),
        )?;
        Ok(())
    }

    /// Sets active slot.
    async fn set_active_slot(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        suffix: char,
        responder: &mut impl InfoSender,
    ) -> CommandResult<()> {
        self.sync_tasks(gbl_ops, responder, "set_active").await;

        let mut target_idx = None;
        for idx in 0..gbl_ops.get_slot_count()? {
            if let Ok(slot_suffix) = gbl_ops.get_slot_suffix(idx)
                && slot_suffix.as_char() == suffix
            {
                target_idx = Some(idx);
                break;
            }
        }
        let idx = target_idx.ok_or("Invalid slot")?;

        // Switching slots is unsafe during `Merging` (when COW blocks are actively overwriting the
        // old slot's base extents in `super`), whereas `Snapshotted` has not modified the old slot
        // yet and still permits slot rollback. Re-selecting the merging slot itself remains
        // permitted during `Merging` (e.g. `fastboot flashall` runs `set_active` before canceling
        // snapshots):
        // - Identify the merging slot from `MiscVirtualAbMessage::source_slot`, which Android
        //   writes as the booted target slot when setting `MergeStatus::Merging` (remaining
        //   accurate even if that slot later exhausts its tries and vendor firmware boots the
        //   other slot or returns `NotFound` from `get_current_slot`), and log a console warning
        //   if `source_slot` disagrees with a bootable `get_current_slot` so custom Boot Control
        //   HALs that leave `source_slot` stale surface during bring-up.
        // - Skip `GblOps::set_active_slot` (which clears `Successful` with no protocol method to
        //   re-mark it) only when the merging slot is already the currently booted slot, is
        //   `Successful`, and all other bootable slots have lower priority.
        if let Some(msg) = self.read_virtual_ab_msg_if_present(gbl_ops).await?
            && msg.merge_status() == MergeStatus::Merging
        {
            let current_slot = current_slot_with_index(gbl_ops)?;
            let slot_count = gbl_ops.get_slot_count()?;
            let merging_slot_idx = if msg.source_slot() < slot_count {
                if let Some((cur_idx, cur)) = current_slot
                    && cur_idx != msg.source_slot()
                    && !matches!(cur.bootability, Bootability::Unbootable(_))
                {
                    gbl_println!(
                        gbl_ops,
                        "Warning: Virtual A/B source_slot ({}) differs from bootable current \
                        slot '{}' (index {}) during Merging",
                        msg.source_slot(),
                        cur.suffix.as_char(),
                        cur_idx,
                    );
                }
                Some(msg.source_slot())
            } else {
                gbl_println!(
                    gbl_ops,
                    "Warning: Virtual A/B source_slot ({}) out of range (slot_count={}) during \
                    Merging; falling back to current slot",
                    msg.source_slot(),
                    slot_count,
                );
                current_slot.map(|(cur_idx, _)| cur_idx)
            };
            if merging_slot_idx != Some(idx) {
                return Err("Cannot change slots while a snapshot update is in progress".into());
            }
            let target_slot = gbl_ops.get_slot_info(idx)?;
            if current_slot.map(|(cur_idx, _)| cur_idx) == Some(idx)
                && matches!(target_slot.bootability, Bootability::Successful(_))
            {
                let mut highest_priority = true;
                for other_idx in 0..slot_count {
                    if other_idx != idx {
                        let other = gbl_ops.get_slot_info(other_idx)?;
                        if !matches!(other.bootability, Bootability::Unbootable(_))
                            && other.priority >= target_slot.priority
                        {
                            highest_priority = false;
                            break;
                        }
                    }
                }
                if highest_priority {
                    let info = "Skipping set_active reset of current slot during snapshot merge";
                    gbl_println!(gbl_ops, "{info}");
                    responder.send_info(info).await?;
                    return Ok(());
                }
            }
        }

        Ok(gbl_ops.set_active_slot(idx)?)
    }

    /// Helper for "fastboot boot" in Android image.
    async fn boot_android(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        img: &[u8],
        mut resp: impl InfoSender,
    ) -> CommandResult<()> {
        let slot = get_boot_slot(gbl_ops)?;
        let boot_part = slotted_part("boot", slot.map(|s| s.suffix));
        let mut ramboot_ops =
            RambootOps { ops: gbl_ops, ram_partitions: &[(boot_part.as_str(), img)] };
        let boot_buffer = self.data.boot_buffer.as_borrowed();
        let (ramdisk, fdt, kernel) =
            android_load_verify_fixup(&mut ramboot_ops, slot, false, boot_buffer)?;
        self.result.loaded_image_info = LoadedImageInfo::Android {
            ramdisk: ramdisk.len(),
            fdt: fdt.len(),
            kernel: kernel.attributes().raw_size,
        };
        resp.send_formatted_info(|f| match slot {
            Some(s) => write!(f, "Boot image as Android slot {}", s.suffix.as_char()).unwrap(),
            None => write!(f, "Boot image as Android slotless").unwrap(),
        })
        .await?;
        Ok(())
    }

    /// Helper for "fastboot boot" Fuchsia image.
    #[cfg(feature = "fuchsia")]
    async fn boot_fuchsia(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        img: &[u8],
        mut resp: impl InfoSender,
    ) -> CommandResult<()> {
        let load_buffer = self.data.boot_buffer.scratch();
        // Format is ZBI + Vbmeta.
        let (zbi, vbmeta) = zbi_split_unused_buffer_ref(get_kernel(img)?)?;
        let mut ramboot_ops = RambootOps {
            ops: gbl_ops,
            ram_partitions: &[
                ("zircon_a", zbi),
                ("vbmeta_a", vbmeta),
                ("zircon_b", zbi),
                ("vbmeta_b", vbmeta),
                ("zircon_r", zbi),
                ("vbmeta_r", vbmeta),
            ],
        };
        let LoadedVerifiedZircon { zbi_items, kernel, slot } =
            zircon_load_verify_abr_with_buffer(&mut ramboot_ops, load_buffer)?;
        self.result.loaded_image_info = LoadedImageInfo::Fuchsia {
            zbi_items: zbi_items.as_ptr_range(),
            kernel: kernel.as_ptr_range(),
            slot,
        };
        resp.send_formatted_info(|f| {
            write!(f, "Boot image as Fuchsia slot {}", char::from(slot)).unwrap()
        })
        .await?;
        Ok(())
    }

    /// Helper for dumping all partition info
    async fn oem_dump_partition_info(&mut self, mut resp: impl InfoSender) -> CommandResult<()> {
        let disks = self.disks;
        resp.send_formatted_info(|f| {
            write!(f, "<block ID>: <partition>, <range>, <size>").unwrap()
        })
        .await?;
        for (idx, blk) in disks.iter().enumerate() {
            for ptn_idx in 0..blk.num_partitions().unwrap_or(0) {
                let ptn = blk.get_partition_by_idx(ptn_idx)?;
                let sz: u64 = ptn.size()?;
                let part = ptn.name()?;
                let (start, end) = ptn.absolute_range()?;
                // Format  block ID, <partition name>, <range>, <size>
                resp.send_formatted_info(|f| {
                    write!(f, "{idx}: {part}, [{start:#x}, {end:#x}), {sz:#x}").unwrap()
                })
                .await?;
            }
        }
        Ok(())
    }

    /// Helper for checking and getting a `BootItemContainer` from general load buffer.
    fn boot_item_container(&mut self) -> CommandResult<&mut BootItemContainer<'b>> {
        let v = self.data.boot_buffer.boot_items();
        if v.check_valid().is_err() {
            v.init().map_err(GblFastbootError::BootItemInit)?;
        }
        Ok(v)
    }

    /// Returns `Ok` if the device lock is unlocked.
    fn check_unlocked(&self, gbl_ops: &mut impl GblOps<'a>) -> CommandResult<()> {
        match GblAvbOps::new(gbl_ops, None, &mut [], false).avb_read_device_status() {
            Err(e) => Err(GblFastbootError::LockState(e)),
            Ok(status) if status.is_unlocked => Ok(()),
            _ => Err(ERR_DEVICE_LOCKED.into()),
        }
    }

    /// Returns `Ok` if the critical lock is unlocked.
    fn check_critical_unlocked(&self, gbl_ops: &mut impl GblOps<'a>) -> CommandResult<()> {
        match GblAvbOps::new(gbl_ops, None, &mut [], false).avb_read_device_status() {
            Err(e) => Err(GblFastbootError::LockState(e)),
            Ok(status) if status.is_unlocked_critical => Ok(()),
            _ => Err(ERR_CRITICAL_LOCKED.into()),
        }
    }

    /// Returns `Ok` if the critical lock is unlocked or never required.
    ///
    /// This is useful for checking full-disk access e.g. GPT or raw disk. In this case, write
    /// access also provides the ability to modify any other partition on disk, so we require the
    /// critical lock if any partitions require it.
    fn check_full_disk_critical_unlocked(
        &self,
        gbl_ops: &mut impl GblOps<'a>,
    ) -> CommandResult<()> {
        // Check partition attributes first, it's probably cheaper. Even though it may involve
        // copying some partition name buffers around and looping on them, it will likely be done
        // entirely in UEFI whereas checking lock state requires a secure-world context switch.
        match gbl_ops.avb_read_partition_attributes()?.any(|p| p.critical == Critical::Yes) {
            true => self.check_critical_unlocked(gbl_ops),
            false => Ok(()),
        }
    }

    /// Takes the download data and resets the download size.
    ///
    /// Returns `None` if there is no download, e.g. because the last one failed.
    fn take_download(&mut self) -> Option<(ScopedBuffer<'b, P>, usize)> {
        self.take_download_with_crc().map(|(data, size, _)| (data, size))
    }

    /// Same as [Self::take_download] but also returns the CRC32 of the download if it is known.
    fn take_download_with_crc(&mut self) -> Option<(ScopedBuffer<'b, P>, usize, Option<u32>)> {
        // Downloads are never empty, so a zero size means that there is no download.
        if self.current_download_size == 0 {
            return None;
        }
        let data = self.current_download_buffer.take()?;
        let crc = self.current_download_crc.take();
        Some((data, take(&mut self.current_download_size), crc))
    }

    /// Gets or allocates a download buffer and returns it by value.
    ///
    /// Any current download is discarded.
    async fn take_or_allocate_download_buffer(&mut self) -> ScopedBuffer<'b, P> {
        self.current_download_size = 0;
        self.current_download_crc = None;
        if let Some(buf) = self.current_download_buffer.take() {
            buf
        } else if let Some(buf) = self.buffer_pool.allocate() {
            buf
        } else {
            let _wait_guard = WaitingForAsyncTasksGuard::new(self.data.async_task_state);
            self.buffer_pool.allocate_async().await
        }
    }

    /// Gets or allocates a download buffer and returns it by reference.
    async fn get_download_buffer(&mut self) -> &mut ScopedBuffer<'b, P> {
        let current = &mut self.current_download_buffer;
        if let Some(buf) = current {
            buf
        } else if let Some(buf) = self.buffer_pool.allocate() {
            current.insert(buf)
        } else {
            let _wait_guard = WaitingForAsyncTasksGuard::new(self.data.async_task_state);
            current.insert(self.buffer_pool.allocate_async().await)
        }
    }

    /// Helper for processing Self::load_result and emitting error messages.
    fn get_load_result(&self) -> CommandResult<LoadedImages<'b>> {
        match self.data.load_result {
            None => Err("Images not loaded. Run \"oem gbl-pause-fastboot-after-load\"".into()),
            Some(Err(e)) => Err(GblFastbootError::LoadFailed(e.clone())),
            Some(Ok(v)) => Ok(v),
        }
    }

    /// Upload OEM specific data.
    async fn upload_oem_data(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        mut responder: impl UploadBuilder + InfoSender,
    ) -> CommandResult<()> {
        // Makes sure a download buffer can be allocated.
        if self.take_download().is_some() {
            responder.send_info("A previous download is discarded.").await?;
        }
        let mut buffer = self.take_or_allocate_download_buffer().await;
        let (_, total) = gbl_ops.fastboot_get_staged(&mut [][..])?;
        if total == 0 {
            return Err("No data staged.".into());
        } else if total >= 0x7fffffff {
            return Err("Cannot upload more than 0x7fffffff bytes of data".into());
        }

        responder
            .send_formatted_info(|v| write!(v, "Uploading {} bytes...", total).unwrap())
            .await?;
        // `total` already checked to be no more than 0x7fffffff.
        let mut uploader = responder.initiate_upload(total.try_into().unwrap()).await?;
        let mut left = total;
        let mut read_len: CommandResult<usize> = Ok(0);
        while left > 0 {
            read_len = read_len
                .and_then(|_| Ok(gbl_ops.fastboot_get_staged(&mut buffer)?))
                .and_then(|(read, remains)| match left >= remains && left - remains == read {
                    true => Ok(read),
                    _ => Err("Staged data size changed when uploading".into()),
                });
            // On success, upload the actual amount of read data. On any failure, continue to upload
            // arbitrary data until we pass the data phase, so that we can send the error message
            // and process future fastboot commands.
            let to_upload = read_len.as_ref().cloned().unwrap_or(min(left, buffer.len()));
            uploader.upload(&buffer[..to_upload]).await?;
            left -= to_upload
        }
        read_len?;
        Ok(())
    }

    /// Helper for handling "oem gbl-stage"
    fn gbl_stage<'arg>(
        &mut self,
        mut args: impl Iterator<Item = &'arg str>,
    ) -> CommandResult<StageDataType> {
        let arg = next_arg(&mut args).ok_or("Missing data type")?;
        match arg {
            "kernel" => self.get_load_result().map(|_| StageDataType::LoadedKernel),
            "ramdisk" => self.get_load_result().map(|_| StageDataType::LoadedRamdisk),
            "fdt" => self.get_load_result().map(|_| StageDataType::LoadedFdt),
            "trace" => Ok(StageDataType::Trace),
            _ => Err("Unknown data type".into()),
        }
    }

    /// Erases all FDR-linked partitions.
    ///
    /// This is non-security-critical so is best-effort; any errors will be logged but not
    /// propagated up to the caller because we want to ensure that locking and unlocking a
    /// device is still possible, otherwise errors in this step could brick a device by
    /// preventing unlock and therefore preventing re-flashing.
    ///
    /// Callers are expected to always FDR following this.
    async fn wipe_fdr_partitions(
        &mut self,
        gbl_ops: &mut impl GblOps<'a>,
        responder: &mut impl InfoSender,
    ) {
        // Wait for any async disk I/O to complete.
        self.sync_tasks(gbl_ops, responder, "Userdata wipe").await;

        // Pre-FDR wipe and the subsequent FDR destroy `userdata` and `metadata` (where Virtual A/B
        // COW snapshot files and `libsnapshot` state live) without going through
        // `parse_and_get_partition_io`. Best-effort cancel any active snapshot merge in `misc` so
        // subsequent fastboot commands and `IBootControl` clients do not observe a stale
        // `Snapshotted` or `Merging` status after lock or unlock.
        if let Err(e) = self.cancel_active_snapshot_merge_if_present(gbl_ops).await {
            gbl_println!(gbl_ops, "Failed to cancel snapshot merge during pre-FDR wipe ({:?})", e);
        }

        let attributes = match gbl_ops.avb_read_partition_attributes() {
            Ok(attributes) => attributes,
            Err(e) => {
                gbl_println!(
                    gbl_ops,
                    "Failed to determine FDR partitions, skipping pre-FDR wipe ({:?})",
                    e
                );
                return;
            }
        };

        for attribute in attributes.filter(|p| p.fdr == Fdr::Yes) {
            let basename = attribute.name.as_str();
            let block_ids_and_parts = match self.resolve_slotted_partitions(
                gbl_ops,
                Some(basename),
                None,
                ResolveMode::AllSlots,
            ) {
                // Missing partition may be pretty standard since we inject some defaults,
                // just no-op this case.
                Err(Error::PartitionNotFound) => continue,
                Err(e) => {
                    gbl_println!(
                        gbl_ops,
                        "Failed to resolve partition '{}', skipping pre-FDR wipe ({:?})",
                        basename,
                        e
                    );
                    continue;
                }
                Ok((_, parts)) => parts,
            };

            // We are adhering to partition attributes because:
            //
            // * The caller will FDR immediately after we return
            // * If for some reason a partition is critical but is also marked for FDR, FDR
            //   takes priority so we don't need to check lock state. The critical lock is
            //   just to guard direct user modification
            let part_io = match self
                .get_partition_io_unchecked::<ReadWrite>(block_ids_and_parts, Some(0), None)
                .await
            {
                Ok(part_io) => part_io,
                Err(e) => {
                    gbl_println!(
                        gbl_ops,
                        "Failed to locate partition '{}', skipping pre-FDR wipe ({:?})",
                        basename,
                        e
                    );
                    continue;
                }
            };
            if basename == MISC_PARTITION {
                self.pending_misc_task = true;
            }
            let mut task = Task::new(
                TaskWorkload::Erase(part_io, self.take_or_allocate_download_buffer().await),
                |f| write!(f, "erase:{basename}"),
            );

            if let Err(e) =
                self.schedule_task(gbl_ops, &mut task, SnapshotMergeCancel::None, responder).await
            {
                gbl_println!(
                    gbl_ops,
                    "Failed to erase partition '{}', skipping pre-FDR wipe ({:?})",
                    basename,
                    e
                );
            }
        }
    }
}

// See definition of [GblFastboot] and [GblFastbootState] for docs on lifetimes and generics.
impl<'a: 'c, 'b: 'c, 'c, 'd, 'f: 'c, G, B, P2, T, P, C, F> FastbootImplementation
    for GblFastboot<'d, G, GblFastbootState<'a, 'b, 'c, 'd, 'f, B, P2, T, P, C, F>>
where
    G: GblOps<'a>,
    B: BlockIo,
    P2: BufferPool,
    T: DerefMut<Target = [u8]>,
    P: BufferPool,
    C: PinFutContainerTyped<'c, F>,
    F: Future<Output = ()> + 'c,
{
    type Error = GblFastbootError;

    async fn get_var(
        &mut self,
        var: &CStr,
        args: impl Iterator<Item = &'_ CStr> + Clone,
        out: &mut [u8],
        _: impl InfoSender,
    ) -> CommandResult<usize> {
        Ok(self.state.get_var_internal(self.gbl_ops, var, args, out).await?.len())
    }

    async fn get_var_all(&mut self, mut resp: impl VarInfoSender) -> CommandResult<()> {
        self.state.get_var_all_internal(self.gbl_ops, &mut resp).await
    }

    async fn flash(&mut self, part: &str, mut responder: impl InfoSender) -> CommandResult<()> {
        self.state.check_unlocked(self.gbl_ops)?;
        let disks = self.state.disks;

        // Checks if we are flashing new GPT partition table.
        if let Some((blk_idx, resize)) = self.state.parse_flash_gpt_args(self.gbl_ops, part)? {
            self.state.wait_partition_io(blk_idx, None).await?;
            let (mut gpt, size) = self.state.take_download().ok_or("No GPT downloaded")?;
            responder.send_info("Updating GPT...").await?;
            return match disks[blk_idx].update_gpt(&mut gpt[..size], resize).await {
                Err(Error::NotReady) => panic!("Should not be busy"),
                Err(Error::Unsupported) => Err("Block device is not for GPT".into()),
                v => Ok(v?),
            };
        }

        let (part_io, fdr, snapshot_cancel) =
            self.state.parse_and_get_partition_io::<ReadWrite>(self.gbl_ops, part).await?;
        let (data, sz) = self.state.take_download().ok_or("No download")?;
        // Only the first `sz` bytes are downloaded data. The rest of the buffer holds stale data,
        // e.g. from an earlier download.
        let mut task = Task::new(
            match is_sparse_image(&data[..sz]) {
                Ok(v) => TaskWorkload::FlashSparse(part_io.sub(0, v.data_size())?, data, sz),
                _ => TaskWorkload::Flash(part_io.sub(0, sz.try_into().unwrap())?, data, sz),
            },
            |f| write!(f, "flash:{part}"),
        );
        self.state.schedule_task(self.gbl_ops, &mut task, snapshot_cancel, &mut responder).await?;
        if fdr == Fdr::Yes {
            self.state.sync_tasks_and_fdr(self.gbl_ops, &mut responder).await?;
        }
        Ok(())
    }

    async fn erase(&mut self, part: &str, mut responder: impl InfoSender) -> CommandResult<()> {
        self.state.check_unlocked(self.gbl_ops)?;
        let disks = self.state.disks;

        // Checks if we are erasing GPT partition table.
        if let Some((blk_idx, _)) = self.state.parse_flash_gpt_args(self.gbl_ops, part)? {
            self.state.wait_partition_io(blk_idx, None).await?;
            return match disks[blk_idx].erase_gpt().await {
                Err(Error::NotReady) => panic!("Should not be busy"),
                Err(Error::Unsupported) => Err("Block device is not for GPT".into()),
                v => Ok(v?),
            };
        }

        let (part_io, fdr, snapshot_cancel) =
            self.state.parse_and_get_partition_io::<ReadWrite>(self.gbl_ops, part).await?;
        let mut task = Task::new(
            TaskWorkload::Erase(part_io, self.state.take_or_allocate_download_buffer().await),
            |f| write!(f, "erase:{part}"),
        );
        self.state.schedule_task(self.gbl_ops, &mut task, snapshot_cancel, &mut responder).await?;
        if fdr == Fdr::Yes {
            self.state.sync_tasks_and_fdr(self.gbl_ops, &mut responder).await?;
        }
        Ok(())
    }

    async fn download(
        &mut self,
        responder: impl DownloadBuilder + InfoSender,
    ) -> CommandResult<()> {
        // The download overwrites the buffer of the current download, so discard the current one
        // first: if this download fails, no later command may use a mix of old and new data.
        self.state.current_download_size = 0;
        self.state.current_download_crc = None;
        let expected_crc = self.state.expected_download_crc.take();
        self.state.get_download_buffer().await;
        let Self { gbl_ops, state } = self;
        let buf = &mut state.current_download_buffer.as_mut().unwrap()[..];
        let res = async {
            let total = responder.total();
            if total > buf.len() {
                return Err(GblFastbootError::BufferTooSmall { size: buf.len(), needed: total });
            }

            let mut downloader = responder.initiate_download().await?;
            let channel = DataChannel::default();
            // Computes the CRC32 of the data while it arrives, so that commands that verify it,
            // e.g. `stream-flash`, don't need another pass over the data after the download.
            let (dl, crc) =
                join(download(&mut downloader, buf, &channel), download_crc32(&channel)).await;
            dl?;
            let crc = crc?;
            if let Some(expected) = expected_crc
                && expected != crc
            {
                return Err(GblFastbootError::CrcMismatch { expected, actual: crc });
            }

            // Logs large downloads once all data is in: printing to a slow console while data
            // arrives would stall the network.
            if total >= LOG_DOWNLOAD_MIN_SIZE {
                gbl_println!(gbl_ops, "\tDownloaded {total} bytes");
            }
            Ok::<_, GblFastbootError>((total, crc))
        }
        .await;

        match res {
            Ok((size, crc)) => {
                self.state.current_download_size = size;
                self.state.current_download_crc = Some(crc);
                Ok(())
            }
            Err(e) => {
                // Releases the partially overwritten buffer.
                self.state.current_download_buffer = None;
                self.flush_data_command_log();
                gbl_println!(self.gbl_ops, "Fastboot download failed: {e}");
                Err(e)
            }
        }
    }

    async fn upload(&mut self, responder: impl UploadBuilder + InfoSender) -> CommandResult<()> {
        let Some(data_type) = self.state.stage_data_type.take() else {
            // If the device has provided some custom OEM command with upload data, allow it
            // regardless of lock state. This can be necessary e.g. for authenticated unlock.
            return self.state.upload_oem_data(self.gbl_ops, responder).await;
        };

        // Our debug commands should always be gated behind device unlock.
        self.state.check_unlocked(self.gbl_ops)?;

        let data = match data_type {
            StageDataType::LoadedRamdisk => self.state.get_load_result()?.ramdisk,
            StageDataType::LoadedFdt => self.state.get_load_result()?.fdt,
            StageDataType::LoadedKernel => self.state.get_load_result()?.kernel.raw(),
            StageDataType::Trace => {
                self.state.gbl_trace =
                    self.state.gbl_trace.take().or(trace::gbl_trace_take_buffer());
                self.state.gbl_trace.as_ref().map(|(b, s)| &b[..*s]).ok_or("Trace unavailable")?
            }
        };
        let mut uploader = responder.initiate_upload(data.len().try_into().unwrap()).await?;
        Ok(uploader.upload(data).await?)
    }

    async fn fetch(
        &mut self,
        part: &str,
        offset: u64,
        size: u32,
        mut responder: impl UploadBuilder + InfoSender,
    ) -> CommandResult<()> {
        self.state.check_unlocked(self.gbl_ops)?;
        let (part_io, fdr, snapshot_cancel) =
            self.state.parse_and_get_partition_io::<ReadOnly>(self.gbl_ops, part).await?;
        // FDR or snapshot cancellation should never be requested for read-only - this would
        // indicate a bug in GBL.
        if fdr != Fdr::No || !matches!(snapshot_cancel, SnapshotMergeCancel::None) {
            return Err("Internal error: write side-effects requested during fetch".into());
        }
        let mut buffer = self.state.take_or_allocate_download_buffer().await;
        // 4MB batches (chosen empirically) or as large as the download buffer permits.
        let batch_sz = min(4 * 1024 * 1024, buffer.len() / 2);
        let (mut read_buf, mut send_buf) = buffer.split_at_mut(batch_sz);
        let end = u64::try_from(SafeNum::from(offset) + size)?;
        let (mut read_off, mut upload_off) = (offset, offset);
        responder
            .send_formatted_info(|v| write!(v, "Uploading {} bytes...", size).unwrap())
            .await?;
        let mut uploader = responder.initiate_upload(size).await?;
        while upload_off < end {
            let to_send = min(usize::try_from(end - read_off)?, batch_sz);
            let read = part_io.read(read_off, &mut read_buf[..to_send]);
            let send = uploader.upload(&send_buf[..usize::try_from(read_off - upload_off)?]);
            let (read_res, send_res) = join(read, send).await;
            read_res?;
            send_res?;
            upload_off = read_off;
            read_off += u64::try_from(to_send)?;
            core::mem::swap(&mut read_buf, &mut send_buf);
        }
        Ok(())
    }

    async fn reboot(
        &mut self,
        mode: RebootMode,
        resp: impl InfoSender + OkaySender,
    ) -> CommandResult<Infallible> {
        self.state.sync_tasks_and_reboot(self.gbl_ops, mode, resp).await
    }

    async fn r#continue(&mut self, mut resp: impl InfoSender) -> CommandResult<()> {
        self.state.sync_tasks(self.gbl_ops, &mut resp, "Continue").await;
        Ok(())
    }

    async fn set_active(&mut self, slot: &str, mut resp: impl InfoSender) -> CommandResult<()> {
        self.state.check_unlocked(self.gbl_ops)?;
        if slot.len() > 1 {
            return Err("Slot suffix must be one character".into());
        }

        let slot_ch = slot.chars().next().ok_or("Invalid slot")?;
        self.state.set_active_slot(self.gbl_ops, slot_ch, &mut resp).await?;
        self.state.result.last_set_active_slot = Some(slot_ch);
        Ok(())
    }

    async fn snapshot_update(
        &mut self,
        cmd: &str,
        mut responder: impl InfoSender,
    ) -> CommandResult<()> {
        self.state.sync_tasks(self.gbl_ops, &mut responder, "snapshot-update").await;
        match cmd.trim() {
            "" => {
                let status = self.state.snapshot_merge_status(self.gbl_ops).await?;
                responder.send_info(status.into()).await?;
                Ok(())
            }
            "cancel" => {
                self.state.check_unlocked(self.gbl_ops)?;
                self.state.cancel_snapshot_merge(self.gbl_ops).await
            }
            _ => Err("Invalid parameter to snapshot-update".into()),
        }
    }

    async fn oem(
        &mut self,
        cmd_str: &str,
        mut responder: impl InfoSender + OkaySender + FailSender,
    ) -> CommandResult<()> {
        let mut args = cmd_str.split(' ');
        let cmd = args.next().ok_or("Missing command")?;
        self.state.stage_data_type = None;
        match cmd {
            "gbl-sync-tasks" => {
                self.state.async_info_sent = false;
                self.state.oem_sync_tasks(self.gbl_ops, &mut responder).await
            }
            "gbl-enable-async-task" => {
                self.state.async_info_sent = false;
                self.state.enable_async_task = true;
                Ok(())
            }
            "gbl-disable-async-task" => {
                self.state.enable_async_task = false;
                Ok(())
            }
            "gbl-set-download-crc" => {
                // Longer term, if this feature is useful enough, it can be added to fastboot
                // upstream, i.e. download:<size>:<crc>
                let crc = FromHexStr::try_parse_next(&mut args)
                    .map_err(|_| GblFastbootError::from("Missing CRC32 value"))?;
                self.state.expected_download_crc = Some(crc);
                Ok(())
            }
            "gbl-unset-download-crc" => {
                self.state.expected_download_crc = None;
                Ok(())
            }
            "gbl-unset-default-block" => {
                self.state.default_block = None;
                Ok(())
            }
            "gbl-set-default-block" => {
                let id: usize = FromHexStr::try_parse_next(&mut args)
                    .map_err(|_| GblFastbootError::from("Missing block device ID"))?;
                self.state.disks.get(id).ok_or("Out of range")?;
                self.state.default_block = Some(id);
                responder
                    .send_formatted_info(|f| write!(f, "Default block device: {id:#x}").unwrap())
                    .await?;
                Ok(())
            }
            #[cfg(feature = "fuchsia")]
            "add-staged-bootloader-file" => {
                self.state.check_unlocked(self.gbl_ops)?;
                let file_name = next_arg(&mut args).ok_or("Missing file name")?;
                self.state.add_staged_bootloader_file(self.gbl_ops, file_name).await?;
                Ok(())
            }
            "gbl-partition-info" => self.state.oem_dump_partition_info(responder).await,
            "gbl-sync-gpt" => {
                let mut args = args.filter(|v| !v.is_empty());
                let blk_arg = args.next().ok_or("Missing block device ID")?;
                if args.next().is_some() {
                    return Err("Too many arguments".into());
                }
                let blk_idx: usize = FromHexStr::try_from_hex_str(blk_arg)?;
                let blk = self.state.disks.get(blk_idx).ok_or("Invalid block index")?;
                if !blk.is_gpt() {
                    return Err("Block device is not for GPT".into());
                }
                self.state.sync_tasks(self.gbl_ops, &mut responder, "GPT sync").await;
                while matches!(blk.num_partitions(), Err(Error::NotReady)) {
                    yield_now().await;
                }
                if let Some(res) = blk.sync_gpt().await? {
                    res.res()?;
                    if !matches!(res, GptSyncResult::BothValid) {
                        gbl_println!(self.gbl_ops, "Block #{blk_idx} GPT sync result: {res}");
                    }
                }
                Ok(())
            }
            "gbl-add-cmdline" => {
                self.state.check_unlocked(self.gbl_ops)?;
                let arg = next_arg(&mut args).ok_or("Missing cmdline arg")?;
                Ok(self
                    .state
                    .boot_item_container()?
                    .append_item(BootItem::Cmdline, arg.as_bytes())?)
            }
            "gbl-add-bootconfig" => {
                self.state.check_unlocked(self.gbl_ops)?;
                let arg = next_arg(&mut args).ok_or("Missing bootconfig arg")?;
                Ok(self
                    .state
                    .boot_item_container()?
                    .append_item(BootItem::Bootconfig, arg.as_bytes())?)
            }
            "gbl-add-staged-data" => {
                self.state.check_unlocked(self.gbl_ops)?;
                let arg = next_arg(&mut args).ok_or("Missing tag")?;
                let (data, sz) = self.state.take_download().ok_or("No download")?;
                Ok(self.state.boot_item_container()?.append_blob(arg, &data[..sz])?)
            }
            "gbl-stage" => {
                self.state.check_unlocked(self.gbl_ops)?;
                self.state.stage_data_type = Some(self.state.gbl_stage(args)?);
                Ok(())
            }
            "gbl-pause-fastboot-after-load" => {
                self.state.check_unlocked(self.gbl_ops)?;
                let v: u64 = FromHexStr::try_from_hex_str(next_arg(&mut args).unwrap_or("1"))?;
                self.state.result.pause_in_fastboot = v != 0;
                Ok(())
            }
            #[cfg(feature = "gbl_dev")]
            "stack-smash-demo" => {
                smash::stack_smash_demo(self.gbl_ops);
                Err("Stack smash demo failed to restart system".into())
            }
            _ => Err("Command not found".into()),
        }
    }

    async fn stream(
        &mut self,
        command: StreamCommand<&str>,
        mut responder: impl InfoSender,
    ) -> CommandResult<()> {
        let res = async {
            self.state.check_unlocked(self.gbl_ops)?;
            let (part_io, fdr, snapshot_cancel) = self
                .state
                .parse_and_get_partition_io::<ReadWrite>(self.gbl_ops, command.partition.as_ref())
                .await?;
            let mut task = match command.operation {
                StreamOperation::Fill { size, payload } => {
                    let io = part_io.sub(command.offset, size)?;
                    // Release any idle or staged download buffer back to `buffer_pool`; the fill
                    // task allocates its scratch buffer lazily once it reaches the head of the
                    // task queue.
                    self.state.current_download_buffer = None;
                    self.state.current_download_size = 0;
                    self.state.current_download_crc = None;
                    Task::new(
                        TaskWorkload::Fill(
                            io,
                            self.state.fill_buffer,
                            self.state.buffer_pool,
                            payload,
                            self.state.data.async_task_state,
                        ),
                        |f| {
                            write!(
                                f,
                                "stream-fill:{}:{:#x}:{:#x}",
                                command.partition, command.offset, size
                            )
                        },
                    )
                }
                StreamOperation::Flash { checksum } => {
                    let (download, size, crc) =
                        self.state.take_download_with_crc().ok_or("No downloaded data")?;
                    let io = part_io.sub(command.offset, size.try_into()?)?;
                    match crc {
                        Some(actual) if actual != checksum => {
                            return Err(GblFastbootError::ChecksumMismatch {
                                expected: checksum,
                                actual,
                            });
                        }
                        Some(_) => {}
                        None => verify_stream_crc32(&download[..size], checksum).await?,
                    }
                    Task::new(
                        TaskWorkload::StreamFlash(
                            io,
                            download,
                            size,
                            self.state.data.async_task_state,
                        ),
                        |f| {
                            write!(
                                f,
                                "stream-flash:{}:{:#x}:{:#x}",
                                command.partition, command.offset, size
                            )
                        },
                    )
                }
            };

            self.state
                .schedule_task(self.gbl_ops, &mut task, snapshot_cancel, &mut responder)
                .await?;
            if fdr == Fdr::Yes {
                self.state.sync_tasks_and_fdr(self.gbl_ops, &mut responder).await?;
            }
            Ok::<_, GblFastbootError>(())
        }
        .await;
        if let Err(e) = &res {
            // Stream commands are not logged one by one (see `log_command()`), so flush the run
            // summary first and then log the failure.
            self.flush_data_command_log();
            gbl_println!(self.gbl_ops, "Fastboot stream command failed: {command:?}: {e}");
        }
        res
    }

    async fn boot(&mut self, mut resp: impl InfoSender + OkaySender) -> CommandResult<()> {
        // Post-load fastboot continues with the images loaded before it.
        if self.state.data.load_result.is_some() {
            return Err("Not supported after images are loaded".into());
        }
        self.state.check_unlocked(self.gbl_ops)?;
        let (img, sz) = self.state.take_download().ok_or("No boot image staged")?;
        // Drain pending async tasks before re-syncing partition caches or reading partitions
        // synchronously during boot. Two concurrent background writers can otherwise hold all
        // `Disk::pool` scratch buffers while a boot image is staged, deadlocking synchronous reads
        // and leaving unflushed writes on disk.
        self.state.sync_tasks(self.gbl_ops, &mut resp, "Boot").await;
        // Re-sync preloaded partitions. Device state or disk content might have changed due to
        // flashing etc.
        self.gbl_ops.sync_partition_buffer(true)?;
        #[cfg(feature = "fuchsia")]
        if is_fuchsia_fastboot_boot_image(&img[..sz]) {
            return self.state.boot_fuchsia(self.gbl_ops, &img[..sz], resp).await;
        }

        self.state.boot_android(self.gbl_ops, &img[..sz], resp).await
    }

    async fn flashing_write_lock_state(
        &mut self,
        lock_type: LockType,
        lock_state: LockState,
        mut responder: impl InfoSender,
    ) -> CommandResult<()> {
        // Check before the wipe below: user data must not be lost for a request that does not
        // change the lock state or that the platform will reject.
        let status = GblAvbOps::new(self.gbl_ops, None, &mut [], false)
            .avb_read_device_status()
            .map_err(GblFastbootError::LockState)?;
        let is_unlocked = match lock_type {
            LockType::Device => status.is_unlocked,
            LockType::Critical => status.is_unlocked_critical,
        };
        match (lock_state, is_unlocked) {
            (LockState::Locked, false) => return Err(ERR_ALREADY_LOCKED.into()),
            (LockState::Unlocked, true) => return Err(ERR_ALREADY_UNLOCKED.into()),
            (LockState::Unlocked, false) if !status.is_unlockable => {
                return Err(ERR_UNLOCK_PROHIBITED.into())
            }
            _ => {}
        }

        // NOTE: This creates a usability edge case: if a user has unlocked both DEVICE and
        // CRITICAL locks, and then locks DEVICE first, they will be unable to lock CRITICAL
        // because the DEVICE lock must be unlocked.
        if lock_type == LockType::Critical && !status.is_unlocked {
            return Err(ERR_DEVICE_LOCKED.into());
        }

        if lock_type == LockType::Device {
            // 1. Wipe all FDR-linked partitions
            //
            // This puts the device in a consistent state ready for re-initialization. It's not
            // security-critical - the upcoming FDR itself will securely shred all this data when it
            // rotates keys - but this provides some extra level of assurance that no data will
            // inadvertently leak across lock states.
            //
            // For dev boards that do not yet implement key rotation, this is necessary to wipe
            // user data and essentially performs a non-secure FDR.
            self.state.wipe_fdr_partitions(self.gbl_ops, &mut responder).await;

            // 2. Perform FDR
            //
            // This is security-critical - we must not allow any user data to leak across lock
            // states in either direction. FDR rotates encryption keys to irreversably shred any
            // user data.
            self.state.sync_tasks_and_fdr(self.gbl_ops, &mut responder).await?;
        }

        Ok(self.gbl_ops.avb_write_lock_state(lock_type, lock_state)?)
    }

    async fn flashing_get_unlock_ability(&mut self) -> CommandResult<Unlockability> {
        self.gbl_ops.fastboot_get_unlock_ability().map_err(|e| e.into())
    }

    async fn gsi(&mut self, cmd: GsiCommand, mut responder: impl InfoSender) -> CommandResult<()> {
        self.state.sync_tasks(self.gbl_ops, &mut responder, "gsi").await;

        let mut gsi = match read_misc_gsi_message(self.gbl_ops) {
            // `misc` holds no valid GSI message header, i.e. no GSI is installed.
            Err(Error::BadMagic) => return Err("No DSU is installed".into()),
            res => res?,
        };
        let status = gsi.status()?.ok_or("No DSU is installed")?;

        match cmd {
            GsiCommand::Wipe | GsiCommand::Disable => {
                if gsi.is_locked_dsu()? {
                    self.state.check_unlocked(self.gbl_ops).map_err(|e| match e {
                        GblFastbootError::Msg(ERR_DEVICE_LOCKED) => {
                            "Command not available on locked DSU/devices".into()
                        }
                        e => e,
                    })?;
                }
                gsi.set_status(match cmd {
                    GsiCommand::Wipe => MiscGsiStatus::Wipe,
                    GsiCommand::Disable => MiscGsiStatus::Disabled,
                    GsiCommand::Status => unreachable!(),
                });
                write_misc_gsi_message(self.gbl_ops, gsi)?;
            }
            GsiCommand::Status => {
                let active_slot = gsi.active_slot()?;
                responder.send_formatted_info(|f| write!(f, "{status:?}").unwrap()).await?;
                responder
                    .send_formatted_info(|f| write!(f, "Active slot: {active_slot}").unwrap())
                    .await?;
            }
        }

        Ok(())
    }

    async fn command_exec(
        &mut self,
        mut args: impl Iterator<Item = &'_ CStr> + Clone,
        responder: impl InfoSender + OkaySender + FailSender,
    ) -> CommandResult<CommandExecType> {
        let current_download_size = self
            .state
            .current_download_buffer
            .as_ref()
            .map_or(0, |_| self.state.current_download_size);
        // `fastboot_command_exec` takes `&mut [u8]`; invalidate the cached CRC if a custom
        // implementation handles the command (or fails) after potentially mutating the buffer.
        let res = self.gbl_ops.fastboot_command_exec(
            args.clone(),
            self.state.current_download_buffer.as_mut().map_or(&mut [][..], |v| &mut v[..]),
            current_download_size,
            responder,
        );
        if !matches!(res, Ok(CommandExecType::DefaultImpl)) {
            self.state.current_download_crc = None;
        }
        let res = res?;
        if matches!(res, CommandExecType::CustomImpl)
            && [Some(c"flash"), Some(c"erase")].contains(&args.next())
        {
            self.state.sync_gpts(self.gbl_ops).await;
        }
        Ok(res)
    }

    fn log_line(&mut self, message: impl Display) {
        gbl_println!(self.gbl_ops, "{}", message);
    }

    fn log_command(&mut self, cmd: &str) {
        // A streaming or sparse flash sends dozens of data commands in a row. At ~5 ms per line on
        // a 115200 baud serial console, logging each of them would take longer than running many
        // of them, so only the first one of a run is logged and the rest are summarized.
        if self.state.data_command_log.add(cmd) {
            return;
        }
        self.flush_data_command_log();
        gbl_println!(self.gbl_ops, "Fastboot Command: {cmd}");
        self.state.data_command_log.start(cmd);
    }
}

#[cfg(feature = "gbl_dev")]
mod smash {
    use crate::{gbl_println, GblOps};
    use libutils::get_sp;

    #[inline(never)]
    fn smash<'a>(ops: &mut impl GblOps<'a>, caller_sp: usize) {
        let sp = get_sp();
        let stack_size_bytes = caller_sp - sp;
        let terminus = (stack_size_bytes) / size_of::<usize>();

        for i in 0..=terminus {
            // SAFETY: this is NOT SAFE.
            // It is a demo used to show stack smashing protection.
            // It DELIBERATELY violates stack integrity!
            //
            // This module requires the "gbl_dev" feature which precludes
            // use on production devices.
            unsafe {
                let ptr = (sp as *mut usize).add(i);
                gbl_println!(ops, "old val for stack @ sp + {} = 0x{:x}", i, *ptr);
                // Hack to keep RISC-V from crashing in the wrong way
                // for the wrong reason :P
                if i > 4 {
                    *ptr += 1;
                }
            }
        }
        gbl_println!(ops, "Finished smashing stack");
    }

    #[inline(never)]
    pub(super) fn stack_smash_demo<'a>(ops: &mut impl GblOps<'a>) {
        gbl_println!(ops, "Stack smashing demo");
        let base_stack = get_sp();
        smash(ops, base_stack);
    }
}

/// `GblGenericTransport` defines transport interfaces for running GBL fastboot over
/// EfiFastbootTransport.
pub trait GblGenericTransport: Transport {
    /// Checks whether there is a new packet.
    fn has_packet(&mut self) -> bool;
}

/// `GblTcpStream` defines transport interfaces for running GBL fastboot over TCP.
pub trait GblTcpStream: TcpStream {
    /// Accepts a new TCP connection.
    ///
    /// If a connection is in progress, it should be aborted first.
    ///
    /// Returns true if a new connection is established, false otherwise.
    fn accept_new(&mut self) -> bool;
}

#[derive(Default)]
enum Request<'a> {
    #[default]
    Pending,
    Ready(&'a mut [u8]),
}

/// Contains state data of a `DataChannel`
#[derive(Default)]
struct DataChannelInternal<'a> {
    // Represents a read request made by `DataChannel::read`.
    //
    // `None`: No data read request.
    // `Some(Request::Pending)`: Request is pending.
    // `Some(Request::Ready(_))`: Request data is ready.
    request: Option<Request<'a>>,
    // Stores the result when download is complete.
    //
    // Completed: Some(Ok(<unread data>))
    // Failed: Some(Err(_))
    result: Option<Result<&'a mut [u8], Error>>,
}

/// `DataChannel` contains shared state and buffer for async code to read and download data in
/// parallel.
#[derive(Default)]
struct DataChannel<'a>(RefCell<DataChannelInternal<'a>>);

impl<'a> DataChannel<'a> {
    // Waits and reads data from the channel.
    async fn read(&self) -> Result<Option<&'a mut [u8]>, Error> {
        let _guard = TraceGuard::new(false);
        loop {
            if let Some(Request::Ready(v)) = self.0.borrow_mut().request.take() {
                return Ok(Some(v));
            }
            match &mut self.0.borrow_mut().result {
                Some(Ok(v)) => return Ok((!v.is_empty()).then_some(take(v))),
                Some(Err(e)) => return Err(*e),
                _ => {}
            }
            self.0.borrow_mut().request = Some(Request::Pending);
            yield_now().await;
        }
    }
}

/// Computes the CRC32 of the data streamed over `channel` during `download`.
async fn download_crc32(channel: &DataChannel<'_>) -> CommandResult<u32> {
    let mut hasher = crc32fast::Hasher::new();
    while let Some(v) = channel.read().await? {
        // Yields between chunks so that the network keeps being serviced. Other media such as USB,
        // where hardware delivers the data, are not affected.
        for v in v.chunks(CRC_CHUNK_SIZE) {
            hasher.update(v);
            yield_now().await;
        }
    }
    Ok(hasher.finalize())
}

/// Verifies the mandatory CRC32 checksum of a `stream:flash` payload.
///
/// Only needed if the CRC32 of the download is unknown: `download` computes it while receiving.
async fn verify_stream_crc32(data: &[u8], expected: u32) -> CommandResult<()> {
    let mut hasher = crc32fast::Hasher::new();
    for v in data.chunks(CRC_CHUNK_SIZE) {
        hasher.update(v);
        yield_now().await;
    }
    let actual = hasher.finalize();
    if actual != expected {
        return Err(GblFastbootError::ChecksumMismatch { expected, actual });
    }
    Ok(())
}

/// Download data to the given buffer until either the buffer is filled or download is complete.
///
/// # Args:
///
/// * `downloader`: The `Downloader` for receiving download data.
/// * `buffer`: The target buffer to receive the data.
/// * `channel`: A `DataChannel` for other async code to read downloaded data in parallel.
async fn download<'a>(
    downloader: &mut impl Downloader,
    buffer: &'a mut [u8],
    channel: &DataChannel<'a>,
) -> Result<(), Error> {
    let res = async {
        let sz = min(downloader.remaining(), buffer.len());
        let mut to_download = &mut buffer[..sz];
        let mut downloaded;
        let mut curr = 0;
        while curr < to_download.len() {
            curr += downloader.download(&mut to_download[curr..]).await?;
            if matches!(channel.0.borrow_mut().request, Some(Request::Pending)) {
                (downloaded, to_download) = to_download.split_at_mut(take(&mut curr));
                channel.0.borrow_mut().request = Some(Request::Ready(downloaded));
            }
        }
        Ok(to_download)
    }
    .await;
    channel.0.borrow_mut().result.insert(res).as_ref().map_err(|e| *e)?;
    Ok(())
}

/// Provides methods to run GBL fastboot for both Android and Fuchsia boot flows.
pub struct GblFastbootEntry<'a, G> {
    pub(crate) ops: &'a mut G,
    pub(crate) boot_buffer: BootBuffer<'a>,
    pub(crate) result: &'a mut GblFastbootResult,
    pub(crate) load_result: Option<core::result::Result<LoadedImages<'a>, &'a IntegrationError>>,
    pub(crate) async_task_state: &'a Shared<AsyncTaskState>,
}

impl<'a, 'b, G> GblFastbootEntry<'b, G>
where
    G: GblOps<'a>,
{
    /// Runs GBL fastboot with the given buffer pool, tasks container, and transports/tcp channels.
    ///
    /// Unlike [`Self::run_with_buffers`], this does not carve a dedicated `stream-fill` buffer;
    /// callers wanting automatic download/fill buffer partitioning should construct
    /// [`FastbootDownloadBuffers`] and call [`Self::run_with_buffers`].
    ///
    /// # Args
    ///
    /// * `buffer_pool`: An implementation of `BufferPool` wrapped in `Shared` for allocating
    ///   download buffers.
    /// * `tasks`: An implementation of `PinFutContainer` used as task container for GBL fastboot to
    ///   schedule dynamically spawned async tasks.
    /// * `transports`: Implementation of `GblGenericTransport` which exchanges fastboot packet
    ///   from platform-specific channels i.e. USB.
    /// * `tcp`: An implementation of `GblTcpStream` that represents TCP channel.
    ///
    /// Returns the user-defined GblOps on completion.
    pub async fn run<'c: 'd, 'd>(
        self,
        buffer_pool: &'c Shared<impl BufferPool>,
        tasks: impl PinFutContainer<'d> + 'd,
        transports: &mut [impl GblGenericTransport],
        tcp: Option<impl GblTcpStream>,
    ) -> &'b mut G
    where
        'a: 'd,
        'b: 'd,
    {
        let data = GblFbData {
            boot_buffer: self.boot_buffer,
            load_result: self.load_result,
            async_task_state: Some(self.async_task_state),
        };
        *self.result = run_gbl_fastboot(self.ops, buffer_pool, tasks, transports, tcp, data).await;
        self.ops
    }

    /// Runs GBL fastboot with pre-partitioned [`FastbootDownloadBuffers`], the given task
    /// container, and transports/TCP channels.
    ///
    /// Returns the user-defined `GblOps` on completion.
    pub async fn run_with_buffers<'c: 'd, 'd>(
        self,
        buffers: &'c FastbootDownloadBuffers<'_>,
        tasks: impl PinFutContainer<'d> + 'd,
        transports: &mut [impl GblGenericTransport],
        tcp: Option<impl GblTcpStream>,
    ) -> &'b mut G
    where
        'a: 'd,
        'b: 'd,
    {
        let data = GblFbData {
            boot_buffer: self.boot_buffer,
            load_result: self.load_result,
            async_task_state: Some(self.async_task_state),
        };
        *self.result = run_gbl_fastboot_with_fill(
            self.ops,
            buffers.pool(),
            buffers.fill(),
            tasks,
            transports,
            tcp,
            data,
        )
        .await;
        self.ops
    }

    /// Runs fastboot with N pre-allocated async worker tasks.
    ///
    /// Comparing to `Self::run()`, this API simplifies the input by handling the implementation of
    /// `BufferPool` and `PinFutContainer` internally. However it only supports up to N parallel
    /// tasks where N is determined at build time. The download buffer will be split into N chunks
    /// evenly without carving a dedicated `stream-fill` buffer, so `stream-fill` tasks share the
    /// download pool. Callers wanting automatic download/fill buffer partitioning should construct
    /// [`FastbootDownloadBuffers`] and call [`Self::run_with_buffers`].
    ///
    /// The choice of N depends on the level of parallelism the platform can support. For platform
    /// with `n` storage devices that can independently perform non-blocking IO, it will require
    /// `N = n + 1` in order to achieve parallel flashing to all storages plus a parallel download.
    /// However, it is common for partitions that need to be flashed to be on the same block device
    /// so flashing of them becomes sequential, in which case N can be smaller. Caller should take
    /// into consideration usage pattern for determining N. If platform only has one physical disk
    /// or does not expect disks to be parallelizable, a common choice is N=2 which allows
    /// downloading and flashing to be performed in parallel.
    ///
    /// Returns the user-defined GblOps on completion.
    pub fn run_n<const N: usize>(
        self,
        download: &mut [u8],
        transports: &mut [impl GblGenericTransport],
        tcp: Option<impl GblTcpStream>,
    ) -> &'b mut G {
        if N < 1 {
            return self.run_n::<1>(download, transports, tcp);
        }
        // Splits into N download buffers.
        let pool: ArrayVec<_, N> =
            ArrayVec::from_iter(download.chunks_exact_mut(download.len() / N).map(Some));
        let data = GblFbData {
            boot_buffer: self.boot_buffer,
            load_result: self.load_result,
            async_task_state: Some(self.async_task_state),
        };
        *self.result = block_on(run_gbl_fastboot_stack::<N>(self.ops, pool, transports, tcp, data));
        self.ops
    }

    /// Returns the user defined GblOps.
    pub fn ops(&mut self) -> &mut G {
        self.ops
    }
}

/// Runs GBL fastboot on the given USB/TCP channels.
///
/// # Args:
///
/// * `gbl_ops`: An instance of [GblOps].
/// * `buffer_pool`: An implementation of [BufferPool].
/// * `tasks`: An implementation of [PinFutContainer]
/// * `transports`: Implementations of [GblGenericTransport].
/// * `tcp`: An optional implementation of [GblTcpStream].
///
/// # Lifetimes
/// * `'a`: Lifetime of [GblOps].
/// * `'b`: Lifetime of `download_buffers`.
/// * `'c`: Lifetime of `tasks`.
pub(crate) async fn run_gbl_fastboot<'a: 'c, 'b: 'c, 'c>(
    gbl_ops: &mut impl GblOps<'a>,
    buffer_pool: &'b Shared<impl BufferPool>,
    tasks: impl PinFutContainer<'c> + 'c,
    transports: &mut [impl GblGenericTransport],
    tcp: Option<impl GblTcpStream>,
    data: GblFbData<'b>,
) -> GblFastbootResult {
    run_gbl_fastboot_with_fill(gbl_ops, buffer_pool, None, tasks, transports, tcp, data).await
}

/// Shared fastboot runner accepting an optional dedicated [`FillBuffer`].
///
/// Invoked directly by [`GblFastbootEntry::run_with_buffers`] (the production EFI entry path),
/// while [`run_gbl_fastboot`] is a thin wrapper passing `None` for legacy, stack-allocated, and
/// test callers.
async fn run_gbl_fastboot_with_fill<'a: 'c, 'b: 'c, 'c, 'f: 'c>(
    gbl_ops: &mut impl GblOps<'a>,
    buffer_pool: &'b Shared<impl BufferPool>,
    fill_buffer: Option<&'b FillBuffer<'f>>,
    tasks: impl PinFutContainer<'c> + 'c,
    transports: &mut [impl GblGenericTransport],
    tcp: Option<impl GblTcpStream>,
    data: GblFbData<'b>,
) -> GblFastbootResult {
    let tasks = tasks.into();
    let disks = gbl_ops.disks();
    let mut fb = GblFastboot::new_with_fill(
        gbl_ops,
        disks,
        Task::run,
        &tasks,
        buffer_pool,
        fill_buffer,
        data,
    );
    fb.run(transports, tcp).await;
    fb.state.result
}

/// Runs GBL fastboot on the given transports' channels with N stack allocated worker tasks.
///
/// The choice of N depends on the level of parallelism the platform can support. For platform with
/// `n` storage devices that can independently perform non-blocking IO, it will required `N = n`
/// and a `buffer_pool` that can allocate at least n+1 buffers at the same time in order to achieve
/// parallel flashing to all storages plus a parallel downloading. However, it is common for
/// partitions that need to be flashed to be on the same block deviece so flashing of them becomes
/// sequential, in which case N can be smaller. Caller should take into consideration usage pattern
/// for determining N.
///
/// # Args:
///
/// * `gbl_ops`: An instance of [GblOps].
/// * `buffer_pool`: An implementation of [BufferPool].
/// * `transports`: Implementations of [GblGenericTransport].
/// * `tcp`: An optional implementation of [GblTcpStream].
pub(crate) async fn run_gbl_fastboot_stack<'a, const N: usize>(
    gbl_ops: &mut impl GblOps<'a>,
    buffer_pool: impl BufferPool,
    transports: &mut [impl GblGenericTransport],
    tcp: Option<impl GblTcpStream>,
    data: GblFbData<'_>,
) -> GblFastbootResult {
    let buffer_pool = buffer_pool.into();
    let async_task_state = Shared::from(AsyncTaskState::default());
    let data = GblFbData {
        async_task_state: Some(data.async_task_state.unwrap_or(&async_task_state)),
        ..data
    };
    // Creates N worker tasks.
    let mut tasks: [_; N] = from_fn(|_| Task::default().run());
    // It is possible to avoid the use of the unsafe `Pin::new_unchecked` by delaring the array and
    // manually pinning each element i.e.
    //
    // ```
    // let mut tasks = [
    //     core::pin::pin!(Task::None.run()),
    //     core::pin::pin!(Task::None.run()),
    //     core::pin::pin!(Task::None.run()),
    // ];
    // ```
    //
    // Parameterization of `N` will be an issue, but might be solvable with procedural macro.
    // SAFETY: `tasks` is immediately shadowed and thus guaranteed not moved for the rest of its
    // lifetime.
    let mut tasks: [_; N] = tasks
        .each_mut()
        .map(|v| (unsafe { Pin::new_unchecked(v) }, FutContext { trace_config: true }));
    let tasks = PinFutSlice::new(&mut tasks[..]).into();
    let disks = gbl_ops.disks();
    let mut fb = GblFastboot::new(gbl_ops, disks, Task::run, &tasks, &buffer_pool, data);
    fb.run(transports, tcp).await;
    fb.state.result
}

/// Pre-generates a Fuchsia Fastboot MDNS service broadcast packet.
///
/// Fuchsia ffx development flow can detect fastboot devices that broadcast a "_fastboot·_tcp"
/// MDNS service. This API generates the broadcast MDNS packet for Ipv6. Caller is reponsible for
/// sending this packet via UDP at the following address and port (defined by MDNS):
///
/// * ipv6: ff02::fb
/// * port: 5353
///
/// # Args
///
/// * `node_name`: The Fuchsia node name for the service. Must be a 22 character ASCII string in the
///   format "fuchsia-xxxx-xxxx-xxxx".
/// * `ipv6_addr`: The Ipv6 address bytes.
///
/// The packet generated by the API contains the given IPv6 address and a fuchsia node name derived
/// from the given ethernet mac address `eth_mac`.
pub fn fuchsia_fastboot_mdns_packet(node_name: &str, ipv6_addr: &[u8]) -> Result<[u8; 140], Error> {
    // Pre-generated Fuchsia fastboot MDNS service packet template.
    // It contains the node name and ipv6 address. We simply replace with the device's node name and
    // ipv6 address.
    let mut packet: [u8; 140] = [
        0x00, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x09, 0x5f, 0x66,
        0x61, 0x73, 0x74, 0x62, 0x6f, 0x6f, 0x74, 0x04, 0x5f, 0x74, 0x63, 0x70, 0x05, 0x6c, 0x6f,
        0x63, 0x61, 0x6c, 0x00, 0x00, 0x0c, 0x80, 0x01, 0x00, 0x00, 0x00, 0x78, 0x00, 0x19, 0x16,
        0x66, 0x75, 0x63, 0x68, 0x73, 0x69, 0x61, 0x2d, 0x34, 0x38, 0x32, 0x31, 0x2d, 0x30, 0x62,
        0x33, 0x31, 0x2d, 0x65, 0x61, 0x66, 0x38, 0xc0, 0x0c, 0xc0, 0x2c, 0x00, 0x21, 0x80, 0x01,
        0x00, 0x00, 0x00, 0x78, 0x00, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x15, 0xb2, 0x16, 0x66, 0x75,
        0x63, 0x68, 0x73, 0x69, 0x61, 0x2d, 0x34, 0x38, 0x32, 0x31, 0x2d, 0x30, 0x62, 0x33, 0x31,
        0x2d, 0x65, 0x61, 0x66, 0x38, 0xc0, 0x1b, 0xc0, 0x57, 0x00, 0x1c, 0x80, 0x01, 0x00, 0x00,
        0x00, 0x78, 0x00, 0x10, 0xfe, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4a, 0x21, 0x0b,
        0xff, 0xfe, 0x31, 0xea, 0xf8,
    ];
    // Offsets to the fuchsia node name field.
    const NODE_NAME_OFFSETS: &[usize; 2] = &[45, 88];
    // Offset to the IPv6 address field.
    const IP6_ADDR_OFFSET: usize = 124;

    if node_name.len() != 22 {
        return Err(Error::InvalidInput);
    }

    for off in NODE_NAME_OFFSETS {
        packet[*off..][..node_name.len()].clone_from_slice(node_name.as_bytes());
    }
    packet[IP6_ADDR_OFFSET..][..ipv6_addr.len()].clone_from_slice(ipv6_addr);
    Ok(packet)
}

/// Checks if a fastboot boot image is a fuchsia image.
#[cfg(feature = "fuchsia")]
fn is_fuchsia_fastboot_boot_image(img: &[u8]) -> bool {
    get_kernel(img).and_then(|v| ZbiContainer::parse(v).map_err(|_| Error::Other(None))).is_ok()
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::{
        android_boot::tests::{
            checks_loaded_v2_slot_a_unlocked_mode, checks_loaded_v2_slot_b_unlocked_mode,
            default_test_gbl_ops, TestBootBuffer,
        },
        constants::{KiB, MiB, KERNEL_ALIGNMENT},
        gbl_avb::{AvbDeviceStatus, LoadPartition, PartitionName, SpecializedPartition},
        misc::{
            test::{read_bootloader_message, RawMiscGsiMessage},
            write_virtual_ab_message, MiscGsiMessage, MiscVirtualAbMessage,
            SYSTEM_SPACE_OFFSET_IN_MISC,
        },
        ops::{
            test::{
                into_refmut_bytes, slot, slot_successful, slot_unbootable, CounterCallback,
                FakeGblOps, FakeGblOpsStorage, SenderMessage, TestGblDisk,
            },
            FastbootPartitionType, PartitionBuffer,
        },
        slots::{Priority, Tries},
        tests::read_test_data,
        Os,
    };
    #[cfg(feature = "fuchsia")]
    use abr::{
        get_and_clear_one_shot_bootloader, get_boot_slot, mark_slot_unbootable, UnbootableReason,
        ABR_DATA_SIZE,
    };
    use core::{
        num::NonZeroU64,
        ops::Deref,
        pin::{pin, Pin},
    };
    use fastboot::{test_utils::TestUploadBuilder, CommandExecType, MAX_RESPONSE_SIZE};
    use gbl_async::{block_on, poll, poll_n_times};
    use gbl_storage::{new_gpt_max, GPT_GUID_LEN};
    use libbuild_number::BUILD_NUMBER;
    use liberror::Error;
    use libtestutils::AlignedBuffer;
    use spin::{Mutex, Spin};
    use std::{
        cell::RefCell,
        collections::{HashMap, VecDeque},
        ffi::CString,
        io::Read,
    };

    type MutexGuard<'a, T> = spin::MutexGuard<'a, T, Spin>;

    /// A test implementation of [InfoSender] and [OkaySender].
    #[derive(Default)]
    struct TestResponder {
        okay_sent: Mutex<bool>,
        info_messages: Mutex<Vec<String>>,
    }

    impl InfoSender for &TestResponder {
        async fn send_formatted_info<F: FnOnce(&mut dyn Write)>(
            &mut self,
            cb: F,
        ) -> fastboot::Result<()> {
            let mut msg: String = "".into();
            cb(&mut msg);
            self.info_messages.try_lock().unwrap().push(msg);
            Ok(())
        }
    }

    impl OkaySender for &TestResponder {
        async fn send_formatted_okay<F: FnOnce(&mut dyn Write)>(
            self,
            _: F,
        ) -> fastboot::Result<()> {
            *self.okay_sent.try_lock().unwrap() = true;
            Ok(())
        }
    }

    impl FailSender for &TestResponder {
        async fn send_formatted_fail<F: FnOnce(&mut dyn Write)>(
            self,
            _: F,
        ) -> fastboot::Result<()> {
            Ok(())
        }
    }

    /// Helper to test fastboot variable value.
    fn check_var(
        gbl_fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        var: &str,
        args: &str,
        expected: &str,
    ) {
        let resp: TestResponder = Default::default();
        let args_c = if args.is_empty() {
            Vec::new()
        } else {
            args.split(':').map(|v| CString::new(v).unwrap()).collect::<Vec<_>>()
        };
        let args_c = args_c.iter().map(|v| v.as_c_str());
        let var_c = CString::new(var).unwrap();
        let mut out = vec![0u8; MAX_RESPONSE_SIZE];
        let val =
            block_on(gbl_fb.get_var_as_str(var_c.as_c_str(), args_c, &resp, &mut out[..])).unwrap();
        assert_eq!(val, expected, "var {}:{} = {} != {}", var, args, val, expected,);
    }

    /// Helper to test fastboot variable failure.
    fn check_var_failure(
        gbl_fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        var: &str,
        args: &str,
    ) {
        let resp: TestResponder = Default::default();
        let args_c = if args.is_empty() {
            Vec::new()
        } else {
            args.split(':').map(|v| CString::new(v).unwrap()).collect::<Vec<_>>()
        };
        let args_c = args_c.iter().map(|v| v.as_c_str());
        let var_c = CString::new(var).unwrap();
        let mut out = vec![0u8; MAX_RESPONSE_SIZE];
        assert!(
            block_on(gbl_fb.get_var_as_str(var_c.as_c_str(), args_c, &resp, &mut out[..])).is_err()
        );
    }

    /// A helper to set the download content.
    fn set_download(
        gbl_fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        data: &[u8],
    ) {
        block_on(gbl_fb.set_download(data)).unwrap()
    }

    impl<'a> PinFutContainer<'a> for Vec<(Pin<Box<dyn Future<Output = ()> + 'a>>, FutContext)> {
        fn add_with<F: Future<Output = ()> + 'a>(&mut self, f: impl FnOnce() -> F) {
            self.push((Box::pin(f()), FutContext { trace_config: true }));
        }

        fn for_each_remove_if(
            &mut self,
            mut cb: impl FnMut(&mut Pin<&mut (dyn Future<Output = ()> + 'a)>, &mut FutContext) -> bool,
        ) {
            let mut idx = 0;
            while idx < self.len() {
                let (f, b) = &mut self[idx];
                if cb(&mut f.as_mut(), b) {
                    drop(self.remove(idx));
                } else {
                    idx += 1;
                }
            }
        }
    }

    /// Test helper to set up a `GblFastboot` and call `resolve_slotted_partitions()`.
    ///
    /// # Arguments
    ///
    /// * `parts`: partition names to install as raw storage devices
    /// * `target`: passed to `resolve_slotted_partitions()`
    /// * `block_id`: passed to `resolve_slotted_partitions()`
    /// * `mode`: passed to `resolve_slotted_partitions()`
    ///
    /// # Returns
    ///
    /// The result of `resolve_slotted_partitions()`, except the resolved `ArrayVec` of
    /// `(block_id, Partition)` is converted to a `Vec` of `(block_id, name)` for easier test use.
    fn resolve_slotted_partition<'a>(
        parts: &[&CStr],
        target: Option<&'a str>,
        block_id: Option<usize>,
        mode: ResolveMode,
    ) -> Result<(Option<&'a str>, Vec<(u32, String)>), Error> {
        let storage = raw_partitions_storage(parts);
        let mut gbl_ops = FakeGblOps::new(&storage);
        resolve_slotted_partition_with_ops(&mut gbl_ops, target, block_id, mode)
    }

    /// Creates a storage with one 4 KiB raw partition per name in `parts`.
    fn raw_partitions_storage(parts: &[&CStr]) -> FakeGblOpsStorage {
        let mut storage = FakeGblOpsStorage::default();
        for part in parts {
            storage.add_raw_device(part, vec![0u8; KiB!(4)]);
        }
        storage
    }

    /// Same as [resolve_slotted_partition] but uses the caller's (possibly customized) `gbl_ops`.
    fn resolve_slotted_partition_with_ops<'a>(
        gbl_ops: &mut FakeGblOps<'_, '_>,
        target: Option<&'a str>,
        block_id: Option<usize>,
        mode: ResolveMode,
    ) -> Result<(Option<&'a str>, Vec<(u32, String)>), Error> {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let gbl_fb = GblFastboot::new(gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        let (basename, block_ids_and_parts) =
            gbl_fb.state.resolve_slotted_partitions(gbl_fb.gbl_ops, target, block_id, mode)?;

        // Convert the result into a format that's easier for tests to validate.
        let mut result = Vec::new();
        for (block_id, part) in block_ids_and_parts {
            // We unconditionally use `add_raw_device()` above with 4KiB size.
            let Partition::Raw(raw_name, size) = part else {
                panic!("Unexpected partition {:?}", part);
            };
            assert_eq!(size, KiB!(4));

            // Convert `block_id` to `u32` so comparisons don't have to explicitly say `0usize`.
            // Convert `raw_name` to `String` so it outlives this function.
            result.push((block_id.try_into().unwrap(), raw_name.to_str().to_string()));
        }

        Ok((basename, result))
    }

    #[test]
    fn test_resolve_slotted_partitions_exact_match() {
        let (basename, parts) =
            resolve_slotted_partition(&[c"boot_a"], Some("boot_a"), None, ResolveMode::CurrentSlot)
                .unwrap();
        assert_eq!(basename, Some("boot"));
        assert_eq!(parts, vec![(0, "boot_a".to_string())]);
    }

    #[test]
    fn test_resolve_slotted_partitions_non_slot_suffix() {
        let (basename, parts) = resolve_slotted_partition(
            &[c"protect_f"],
            Some("protect_f"),
            None,
            ResolveMode::CurrentSlot,
        )
        .unwrap();
        assert_eq!(basename, Some("protect_f"));
        assert_eq!(parts, vec![(0, "protect_f".to_string())]);
    }

    #[test]
    fn test_resolve_slotted_partitions_ab_expansion() {
        let (basename, parts) = resolve_slotted_partition(
            &[c"vendor_a", c"vendor_b"],
            // `_ab` suffix should resolve to both partitions.
            Some("vendor_ab"),
            None,
            ResolveMode::CurrentSlot,
        )
        .unwrap();
        assert_eq!(basename, Some("vendor"));
        assert_eq!(parts, vec![(0, "vendor_a".to_string()), (1, "vendor_b".to_string())]);
    }

    #[test]
    fn test_resolve_slotted_partitions_current_slot() {
        let (basename, parts) = resolve_slotted_partition(
            &[c"system_a", c"system_b"],
            Some("system"),
            None,
            // `CurrentSlot` mode should only resolve to the A partition.
            ResolveMode::CurrentSlot,
        )
        .unwrap();
        assert_eq!(basename, Some("system"));
        assert_eq!(parts, vec![(0, "system_a".to_string())]);
    }

    #[test]
    fn test_resolve_slotted_partitions_all_slots() {
        let (basename, parts) = resolve_slotted_partition(
            &[c"system_a", c"system_b"],
            Some("system"),
            None,
            // `AllSlots` mode should resolve to both partitions.
            ResolveMode::AllSlots,
        )
        .unwrap();
        assert_eq!(basename, Some("system"));
        assert_eq!(parts, vec![(0, "system_a".to_string()), (1, "system_b".to_string())]);
    }

    #[test]
    fn test_resolve_slotted_partitions_none() {
        let (basename, parts) =
            resolve_slotted_partition(&[c"raw_0"], None, Some(0), ResolveMode::CurrentSlot)
                .unwrap();
        assert_eq!(basename, None);
        // Finding raw partitions by disk ID just returns the empty string, the name is not needed.
        assert_eq!(parts, vec![(0, "".to_string())]);
    }

    #[test]
    fn test_resolve_slotted_partitions_partition_not_found() {
        assert_eq!(
            resolve_slotted_partition(
                &[c"boot_a"],
                Some("vendor_a"),
                None,
                ResolveMode::CurrentSlot
            ),
            Err(Error::PartitionNotFound)
        );
    }

    #[test]
    fn test_resolve_slotted_partitions_slot_missing() {
        // `boot_ab` requires every device slot; only `boot_a` exists.
        assert_eq!(
            resolve_slotted_partition(&[c"boot_a"], Some("boot_ab"), None, ResolveMode::AllSlots),
            Err(Error::PartitionSlotMissing('b'))
        );
        // Current slot is `a` but only `boot_b` exists.
        assert_eq!(
            resolve_slotted_partition(&[c"boot_b"], Some("boot"), None, ResolveMode::CurrentSlot),
            Err(Error::PartitionSlotMissing('a'))
        );
    }

    #[test]
    fn test_resolve_slotted_partitions_many_slots() {
        let four_slots = [Ok(slot('a')), Ok(slot('b')), Ok(slot('c')), Ok(slot('d'))];

        let storage = raw_partitions_storage(&[c"boot_a", c"boot_b", c"boot_c", c"boot_d"]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.slot_count = Some(Ok(4));
        gbl_ops.slot_infos = four_slots.to_vec();
        // Current-slot resolution only needs the current slot, regardless of slot count.
        let (basename, resolved) = resolve_slotted_partition_with_ops(
            &mut gbl_ops,
            Some("boot"),
            None,
            ResolveMode::CurrentSlot,
        )
        .unwrap();
        assert_eq!(basename, Some("boot"));
        assert_eq!(resolved, vec![(0, "boot_a".to_string())]);
        // `_ab` means every device slot; more than `MAX_IO_PARTS` cannot be represented.
        assert_eq!(
            resolve_slotted_partition_with_ops(
                &mut gbl_ops,
                Some("boot_ab"),
                None,
                ResolveMode::AllSlots
            ),
            Err(Error::TooManyPartitions(MAX_IO_PARTS))
        );

        // A slot without the partition is reported as missing.
        let storage = raw_partitions_storage(&[c"boot_a", c"boot_b"]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.slot_count = Some(Ok(4));
        gbl_ops.slot_infos = four_slots.to_vec();
        assert_eq!(
            resolve_slotted_partition_with_ops(
                &mut gbl_ops,
                Some("boot_ab"),
                None,
                ResolveMode::AllSlots
            ),
            Err(Error::PartitionSlotMissing('c'))
        );
    }

    #[test]
    fn test_resolve_slotted_partitions_other_slot_error() {
        let broken_slot_b = [Ok(slot('a')), Err(Error::Other(Some("slot b broken")))];

        // A failing query for a non-current slot must not affect current-slot resolution.
        let storage = raw_partitions_storage(&[c"boot_a", c"boot_b"]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.slot_infos = broken_slot_b.to_vec();
        let (basename, resolved) = resolve_slotted_partition_with_ops(
            &mut gbl_ops,
            Some("boot"),
            None,
            ResolveMode::CurrentSlot,
        )
        .unwrap();
        assert_eq!(basename, Some("boot"));
        assert_eq!(resolved, vec![(0, "boot_a".to_string())]);

        // Probing the other slots (needed only when the current slot is missing) propagates it.
        let storage = raw_partitions_storage(&[c"boot_b"]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.slot_infos = broken_slot_b.to_vec();
        assert_eq!(
            resolve_slotted_partition_with_ops(
                &mut gbl_ops,
                Some("boot"),
                None,
                ResolveMode::CurrentSlot
            ),
            Err(Error::Other(Some("slot b broken")))
        );
    }

    #[test]
    fn test_resolve_slotted_partitions_exact_match_without_slotting() {
        // Without slotting a trailing `_[a-z]` is never a slot suffix.
        for slot_count in [Ok(0), Err(Error::Unsupported), Err(Error::NotFound)] {
            let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
            let mut storage = FakeGblOpsStorage::default();
            storage.add_raw_device(c"boot_a", vec![0u8; KiB!(4)]);
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.slot_count = Some(slot_count);
            let tasks = vec![].into();
            let parts = gbl_ops.disks();
            let gbl_fb = GblFastboot::new(
                &mut gbl_ops,
                parts,
                Task::run,
                &tasks,
                &dl_buffers,
                Default::default(),
            );
            let (basename, _) = gbl_fb
                .state
                .resolve_slotted_partitions(
                    gbl_fb.gbl_ops,
                    Some("boot_a"),
                    None,
                    ResolveMode::CurrentSlot,
                )
                .unwrap();
            assert_eq!(basename, Some("boot_a"));
        }
    }

    #[test]
    fn test_resolve_slotted_partitions_disk_not_found() {
        assert_eq!(
            resolve_slotted_partition(&[c"raw_0"], None, Some(1), ResolveMode::CurrentSlot),
            Err(Error::NotFound)
        );
    }

    #[test]
    fn test_resolve_slotted_partitions_ambiguous_disk() {
        assert_eq!(
            // 2 disks, but we don't specify a particular disk ID.
            resolve_slotted_partition(&[c"raw_0", c"raw_1"], None, None, ResolveMode::CurrentSlot),
            Err(Error::NotUnique)
        );
    }

    #[test]
    fn test_get_var_gbl() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let storage = FakeGblOpsStorage::default();
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        check_var(
            &mut gbl_fb,
            FakeGblOps::GBL_TEST_VAR,
            "arg",
            format!("{}:Some(\"arg\")", FakeGblOps::GBL_TEST_VAR_VAL).as_str(),
        );
        check_var(&mut gbl_fb, "version-gbl", "", expected_version_gbl().as_str());
    }

    #[test]
    fn test_get_var_slot_info() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let storage = FakeGblOpsStorage::default();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.slot_count = Some(Ok(3));
        gbl_ops.slot_infos =
            vec![Ok(slot('a')), Ok(slot_successful('b')), Ok(slot_unbootable('c'))];
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        check_var(&mut gbl_fb, "slot-count", "", "3");
        check_var(&mut gbl_fb, "current-slot", "", "a");
        check_var(&mut gbl_fb, "slot-successful", "a", "no");
        check_var(&mut gbl_fb, "slot-unbootable", "a", "no");
        check_var(&mut gbl_fb, "slot-retry-count", "a", "7");
        check_var(&mut gbl_fb, "slot-successful", "b", "yes");
        check_var(&mut gbl_fb, "slot-unbootable", "b", "no");
        check_var(&mut gbl_fb, "slot-retry-count", "b", "7");
        check_var(&mut gbl_fb, "slot-successful", "c", "no");
        check_var(&mut gbl_fb, "slot-unbootable", "c", "yes");
        check_var(&mut gbl_fb, "slot-retry-count", "c", "0");
    }

    #[test]
    fn test_get_var_partition_info() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_1", [0x55u8; KiB!(8)]);
        storage.add_raw_device(c"userdata", [0u8; KiB!(8)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops
            .partition_type
            .insert("userdata".to_owned(), FastbootPartitionType::from_slice(b"ext4").unwrap());
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        // Check different semantics
        check_var(&mut gbl_fb, "partition-size", "boot_a", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a/", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a//", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a///", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a/0", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a/0/", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a//0", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a/0/0", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a//0x1000", "0x1000");

        check_var(&mut gbl_fb, "partition-size", "boot_b/0", "0x3000");
        check_var(&mut gbl_fb, "partition-size", "vendor_boot_a/1", "0x1000");
        check_var(&mut gbl_fb, "partition-size", "vendor_boot_b/1", "0x1800");
        check_var(&mut gbl_fb, "partition-size", "boot_a//0x1000", "0x1000");
        check_var(&mut gbl_fb, "partition-size", "raw_0", "0x1000");
        check_var(&mut gbl_fb, "partition-size", "raw_1", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "userdata", "0x2000");

        check_var(&mut gbl_fb, "partition-type", "boot_a", "raw");
        check_var(&mut gbl_fb, "partition-type", "boot_b", "raw");
        check_var(&mut gbl_fb, "partition-type", "vendor_boot_a", "raw");
        check_var(&mut gbl_fb, "partition-type", "vendor_boot_a/1", "raw");
        check_var(&mut gbl_fb, "partition-type", "raw_0", "raw");
        check_var(&mut gbl_fb, "partition-type", "userdata", "ext4");

        check_var(&mut gbl_fb, "partition-start", "boot_a", "0x4400");
        check_var(&mut gbl_fb, "partition-start", "boot_b", "0x6400");

        check_var(&mut gbl_fb, "partition-guid", "boot_a", "42aaac2e-37e3-43ba-9930-42dfa96e6334");
        check_var(&mut gbl_fb, "partition-guid", "boot_b", "bdadfeca-879c-43e9-8f0d-8ef7da29b5e7");

        check_var_failure(&mut gbl_fb, "partition-guid", "raw_1");
        check_var_failure(&mut gbl_fb, "partition-guid", "non-existent");
        check_var_failure(&mut gbl_fb, "partition", "non-existent");

        check_var(&mut gbl_fb, "has-slot", "boot", "yes");
        check_var(&mut gbl_fb, "has-slot", "vendor_boot", "yes");
        check_var(&mut gbl_fb, "has-slot", "raw_0", "no");
        check_var(&mut gbl_fb, "has-slot", "raw_1", "no");
        check_var(&mut gbl_fb, "has-slot", "userdata", "no");

        check_var_failure(&mut gbl_fb, "has-slot", "");
        check_var_failure(&mut gbl_fb, "has-slot", "boot_a");
        check_var_failure(&mut gbl_fb, "has-slot", "boot_b");
        check_var_failure(&mut gbl_fb, "has-slot", "raw");
    }

    #[test]
    fn test_fastboot_getvar_dynamic_partitions_has_slot() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_raw_device(c"super", *include_bytes!("../../../liblp/testdata/super.bin"));
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        // Static GPT partition + super partition + dynamic partitions from super.bin
        check_var(&mut gbl_fb, "has-slot", "boot", "yes");
        check_var(&mut gbl_fb, "has-slot", "super", "no");
        check_var(&mut gbl_fb, "has-slot", "system", "yes");
        check_var(&mut gbl_fb, "has-slot", "system_dlkm", "yes");
        check_var(&mut gbl_fb, "has-slot", "system_ext", "yes");
        check_var(&mut gbl_fb, "has-slot", "product", "yes");
        check_var(&mut gbl_fb, "has-slot", "vendor", "yes");
        check_var(&mut gbl_fb, "has-slot", "vendor_dlkm", "yes");
        check_var_failure(&mut gbl_fb, "has-slot", "system_a");

        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert!(logger.0.contains(&"has-slot:system: yes".to_string()));
        assert!(logger.0.contains(&"has-slot:vendor: yes".to_string()));
        assert!(logger.0.contains(&"has-slot:product: yes".to_string()));
    }

    #[test]
    fn test_stream_vars() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin",));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin",));
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops
            .partition_type
            .insert("userdata".to_owned(), FastbootPartitionType::from_slice(b"ext4").unwrap());
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        check_var(&mut gbl_fb, "stream-segment-size", "", "0x1000");
    }

    #[test]
    fn test_get_var_block_geometry() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        // GPT test disks use 512-byte blocks and raw test disks use 1-byte blocks. Erase blocks
        // span 2 blocks for both.
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.custom_fastboot_vars = vec![
            // Virtual partitions not managed by GBL fall back to the platform.
            custom_var_entry(&["erase-block-size", "bootloader_a"], "0x80000"),
            // Poison entries for GBL-managed values.
            custom_var_entry(&["erase-block-size"], "0xdead"),
            custom_var_entry(&["logical-block-size:raw_0"], "0xdead"),
            // Extended '/' syntax must not fall back to the platform.
            custom_var_entry(&["erase-block-size", "boot_a/2"], "0xdead"),
        ];
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        // Without a partition and default block, reports the maximum among all block devices.
        check_var(&mut gbl_fb, "logical-block-size", "", "0x200");
        check_var(&mut gbl_fb, "erase-block-size", "", "0x400");

        // With a partition, reports the block device containing it.
        check_var(&mut gbl_fb, "logical-block-size", "boot_a", "0x200");
        check_var(&mut gbl_fb, "erase-block-size", "boot_a", "0x400");
        check_var(&mut gbl_fb, "logical-block-size", "raw_0", "0x1");
        check_var(&mut gbl_fb, "erase-block-size", "raw_0", "0x2");
        check_var(&mut gbl_fb, "erase-block-size", "vendor_boot_a/1", "0x400");
        check_var(&mut gbl_fb, "erase-block-size", "/2", "0x2");
        check_var(&mut gbl_fb, "erase-block-size", "bootloader_a", "0x80000");
        check_var_failure(&mut gbl_fb, "erase-block-size", "non-existent");
        check_var_failure(&mut gbl_fb, "erase-block-size", "boot_a/2");

        // Without a partition, reports the default block device if set.
        gbl_fb.state.default_block = Some(2);
        check_var(&mut gbl_fb, "logical-block-size", "", "0x1");
        check_var(&mut gbl_fb, "erase-block-size", "", "0x2");
        gbl_fb.state.default_block = None;

        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        for expected in [
            "logical-block-size: 0x200",
            "erase-block-size: 0x400",
            "erase-block-size:bootloader_a: 0x80000",
        ] {
            assert!(logger.0.iter().any(|v| v == expected), "missing expected var: {expected}");
        }
        for forbidden in [
            "erase-block-size: 0xdead",
            "logical-block-size:raw_0: 0xdead",
            "erase-block-size:boot_a/2: 0xdead",
        ] {
            assert!(!logger.0.iter().any(|v| v == forbidden), "unexpected var leaked: {forbidden}");
        }
    }

    #[test]
    fn test_get_var_block_geometry_no_disks() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let storage = FakeGblOpsStorage::default();
        let mut gbl_ops = FakeGblOps::new(&storage);
        // Without block devices, GBL leaves these variables to the platform.
        gbl_ops.custom_fastboot_vars = vec![custom_var_entry(&["erase-block-size"], "0x80000")];
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        check_var(&mut gbl_fb, "erase-block-size", "", "0x80000");
        check_var_failure(&mut gbl_fb, "logical-block-size", "");

        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert!(logger.0.iter().any(|v| v == "erase-block-size: 0x80000"));
        assert!(!logger.0.iter().any(|v| v.starts_with("logical-block-size")));
    }

    /// `TestVarSender` implements `TestVarSender`. It stores outputs in a vector of string.
    struct TestVarSender(Vec<String>);

    impl VarInfoSender for &mut TestVarSender {
        async fn send_var_info(
            &mut self,
            name: &str,
            args: impl IntoIterator<Item = &'_ str>,
            val: &str,
        ) -> fastboot::Result<()> {
            let args = [vec![name], args.into_iter().collect::<Vec<_>>()].concat();
            self.0.push(format!("{}: {}", args.join(":"), val));
            Ok(())
        }
    }

    /// Returns the expected value of the `version-gbl` variable.
    fn expected_version_gbl() -> String {
        format!("gbl.{BUILD_NUMBER}")
    }

    #[test]
    fn test_get_var_all() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        let fp_a = "google/cf_x86_64/vsoc_x86_64:15/MAIN/1001:userdebug/test-keys";
        let fp_b = "google/cf_x86_64/vsoc_x86_64:15/MAIN/1002:userdebug/test-keys";
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_1", [0x55u8; KiB!(8)]);
        storage.add_raw_device(c"raw_1", [0x55u8; KiB!(8)]);
        storage.add_raw_device(
            c"vbmeta_a",
            make_test_vbmeta_with_props(&[("com.android.build.system.fingerprint", fp_a)], &[]),
        );
        storage.add_raw_device(
            c"vbmeta_b",
            make_test_vbmeta_with_props(&[("com.android.build.system.fingerprint", fp_b)], &[]),
        );
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_ops.rollbacks.insert(0, Ok(0));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert_eq!(
            logger.0,
            [
                "max-download-size: 0x20000",
                "is-userspace: no",
                format!("version-gbl: {}", expected_version_gbl()).as_str(),
                "slot-count: 2",
                "current-slot: a",
                "slot-successful:a: no",
                "slot-unbootable:a: no",
                "slot-retry-count:a: 7",
                format!("fingerprint:system_a: {fp_a}").as_str(),
                "slot-successful:b: no",
                "slot-unbootable:b: no",
                "slot-retry-count:b: 7",
                format!("fingerprint:system_b: {fp_b}").as_str(),
                "has-slot:boot: yes",
                "has-slot:vendor_boot: yes",
                "has-slot:raw_0: no",
                "has-slot:raw_1: no",
                "has-slot:vbmeta: yes",
                "max-fetch-size: 0x20000000",
                "block-device:0:total-blocks: 0x80",
                "block-device:0:block-size: 0x200",
                "block-device:1:total-blocks: 0x100",
                "block-device:1:block-size: 0x200",
                "block-device:2:total-blocks: 0x100",
                "block-device:2:block-size: 0x200",
                "block-device:3:total-blocks: 0x1000",
                "block-device:3:block-size: 0x1",
                "block-device:4:total-blocks: 0x2000",
                "block-device:4:block-size: 0x1",
                "block-device:5:total-blocks: 0x2000",
                "block-device:5:block-size: 0x1",
                "block-device:6:total-blocks: 0x1c0",
                "block-device:6:block-size: 0x1",
                "block-device:7:total-blocks: 0x1c0",
                "block-device:7:block-size: 0x1",
                "gbl-default-block: None",
                "logical-block-size: 0x200",
                "erase-block-size: 0x400",
                "partition-start:boot_a: 0x4400",
                "partition-size:boot_a: 0x2000",
                "partition-type:boot_a: raw",
                "partition-guid:boot_a: 42aaac2e-37e3-43ba-9930-42dfa96e6334",
                "partition-start:boot_b: 0x6400",
                "partition-size:boot_b: 0x3000",
                "partition-type:boot_b: raw",
                "partition-guid:boot_b: bdadfeca-879c-43e9-8f0d-8ef7da29b5e7",
                "partition-start:vendor_boot_a/1: 0x4400",
                "partition-size:vendor_boot_a/1: 0x1000",
                "partition-type:vendor_boot_a/1: raw",
                "partition-guid:vendor_boot_a/1: 42aaac2e-37e3-43ba-9930-42dfa96e6334",
                "partition-start:vendor_boot_b/1: 0x5400",
                "partition-size:vendor_boot_b/1: 0x1800",
                "partition-type:vendor_boot_b/1: raw",
                "partition-guid:vendor_boot_b/1: bdadfeca-879c-43e9-8f0d-8ef7da29b5e7",
                "partition-start:vendor_boot_a/2: 0x4400",
                "partition-size:vendor_boot_a/2: 0x1000",
                "partition-type:vendor_boot_a/2: raw",
                "partition-guid:vendor_boot_a/2: 42aaac2e-37e3-43ba-9930-42dfa96e6334",
                "partition-start:vendor_boot_b/2: 0x5400",
                "partition-size:vendor_boot_b/2: 0x1800",
                "partition-type:vendor_boot_b/2: raw",
                "partition-guid:vendor_boot_b/2: bdadfeca-879c-43e9-8f0d-8ef7da29b5e7",
                "partition-start:raw_0: 0x0",
                "partition-size:raw_0: 0x1000",
                "partition-type:raw_0: raw",
                "partition-start:raw_1/4: 0x0",
                "partition-size:raw_1/4: 0x2000",
                "partition-type:raw_1/4: raw",
                "partition-start:raw_1/5: 0x0",
                "partition-size:raw_1/5: 0x2000",
                "partition-type:raw_1/5: raw",
                "partition-start:vbmeta_a: 0x0",
                "partition-size:vbmeta_a: 0x1c0",
                "partition-type:vbmeta_a: raw",
                "partition-start:vbmeta_b: 0x0",
                "partition-size:vbmeta_b: 0x1c0",
                "partition-type:vbmeta_b: raw",
                "stream-segment-size: 0x1000",
                "unlocked: no",
                "unlocked-critical: no",
                format!("{}:1: {}:1", FakeGblOps::GBL_TEST_VAR, FakeGblOps::GBL_TEST_VAR_VAL)
                    .as_str(),
                format!("{}:2: {}:2", FakeGblOps::GBL_TEST_VAR, FakeGblOps::GBL_TEST_VAR_VAL)
                    .as_str(),
                format!(
                    "{}: {}",
                    FakeGblOps::GBL_TEST_VAR_UNSPLIT,
                    FakeGblOps::GBL_TEST_VAR_UNSPLIT_VAL
                )
                .as_str(),
            ]
        );
    }

    #[test]
    fn test_get_var_all_dont_abort_on_individual_failures() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut gbl_ops = crate::ops::test::OpsAllUnsupported::default();
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert_eq!(
            logger.0,
            [
                "max-download-size: 0x20000",
                "is-userspace: no",
                format!("version-gbl: {}", expected_version_gbl()).as_str(),
                "max-fetch-size: 0x20000000",
                "gbl-default-block: None",
                "stream-segment-size: 0x1000"
            ],
        );
    }

    /// Helper to construct `(Vec<CString>, CString)` entries for `FakeGblOps::custom_fastboot_vars`.
    fn custom_var_entry(args: &[&str], val: &str) -> (Vec<CString>, CString) {
        (args.iter().map(|s| CString::new(*s).unwrap()).collect(), CString::new(val).unwrap())
    }

    #[test]
    fn test_virtual_partition_vars_getvar_and_getvar_all() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_1", [0x55u8; KiB!(8)]);
        storage.add_raw_device(c"userdata", [0u8; KiB!(8)]);
        storage.add_raw_device(c"super", *include_bytes!("../../../liblp/testdata/super.bin"));
        // Partially slotted partition: only slot `a` exists.
        storage.add_raw_device(c"partial_a", [0u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops
            .partition_type
            .insert("userdata".to_owned(), FastbootPartitionType::from_slice(b"ext4").unwrap());
        gbl_ops.custom_fastboot_vars = vec![
            // Valid custom scalar and virtual partition variables (split and ':'-concatenated).
            custom_var_entry(&["product"], "test-board"),
            custom_var_entry(&["has-slot", "bootloader"], "yes"),
            custom_var_entry(&["has-slot:radio"], "yes"),
            custom_var_entry(&["has-slot", "virtual_unslotted"], "no"),
            custom_var_entry(&["partition-size", "bootloader_a"], "0x1000000"),
            custom_var_entry(&["partition-type:bootloader_a"], "raw"),
            custom_var_entry(
                &["partition-guid", "bootloader_a"],
                "11111111-2222-3333-4444-555555555555",
            ),
            custom_var_entry(&["partition-start:bootloader_a"], "0x8000"),
            custom_var_entry(&["partition-size", "system_a"], "0x2000000"),
            custom_var_entry(&["partition-type", "system_a"], "raw"),
            // Poison entries for GBL-managed GPT, raw block, and `super` dynamic partitions: must
            // be ignored in `getvar` (even when GBL returns an error) and filtered in `getvar all`.
            custom_var_entry(&["has-slot", "boot"], "no"),
            custom_var_entry(&["has-slot", "boot_a"], "yes"),
            custom_var_entry(&["has-slot", "raw_0"], "yes"),
            custom_var_entry(&["has-slot", "system"], "no"),
            custom_var_entry(&["partition-size", "boot"], "0xdead"),
            custom_var_entry(&["partition-size:boot_a"], "0xdead"),
            custom_var_entry(&["partition-size", "boot_ab"], "0xdead"),
            custom_var_entry(&["partition-size", "partial_ab"], "0xdead"),
            custom_var_entry(&["partition-size", "userdata"], "0xdead"),
            custom_var_entry(&["partition-type:boot_a"], "vendor-override"),
            custom_var_entry(&["partition-type", "userdata"], "vendor-override"),
            custom_var_entry(&["partition-guid", "boot_a"], "00000000-0000-0000-0000-000000000000"),
            custom_var_entry(&["partition-guid", "raw_0"], "00000000-0000-0000-0000-000000000000"),
            custom_var_entry(&["partition-start", "boot_a"], "0xdead"),
            custom_var_entry(&["partition-start:raw_0"], "0xdead"),
            // Poison entries for reserved scalar / security-sensitive GBL variables.
            custom_var_entry(&["unlocked"], "yes"),
            custom_var_entry(&["unlocked-critical"], "yes"),
            custom_var_entry(&["is-userspace"], "yes"),
            custom_var_entry(&["max-download-size"], "0xdead"),
            custom_var_entry(&["current-slot"], "z"),
            custom_var_entry(&["gbl-default-block"], "0xdead"),
            // Extended '/' syntax and malformed args: must be rejected in `getvar` and filtered
            // out in `getvar all`.
            custom_var_entry(&["partition-size:/0"], "0xdead"),
            custom_var_entry(&["partition-size", "bootloader_a/0"], "0xdead"),
            custom_var_entry(&["partition-type", "bootloader_a/0"], "vendor-override"),
            custom_var_entry(&["has-slot", "bootloader/0"], "yes"),
            custom_var_entry(&["has-slot", ""], "no"),
            custom_var_entry(&["has-slot:"], "no"),
        ];

        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        // Custom scalar and virtual/dynamic partition vars fall back to `fastboot_variable`.
        check_var(&mut gbl_fb, "product", "", "test-board");
        check_var(&mut gbl_fb, "has-slot", "bootloader", "yes");
        check_var(&mut gbl_fb, "has-slot", "radio", "yes");
        check_var(&mut gbl_fb, "has-slot", "virtual_unslotted", "no");
        check_var(&mut gbl_fb, "partition-size", "bootloader_a", "0x1000000");
        check_var(&mut gbl_fb, "partition-type", "bootloader_a", "raw");
        check_var(
            &mut gbl_fb,
            "partition-guid",
            "bootloader_a",
            "11111111-2222-3333-4444-555555555555",
        );
        check_var(&mut gbl_fb, "partition-start", "bootloader_a", "0x8000");
        check_var(&mut gbl_fb, "partition-size", "system_a", "0x2000000");
        check_var(&mut gbl_fb, "partition-type", "system_a", "raw");
        check_var_failure(&mut gbl_fb, "has-slot", "unknown_virtual");
        check_var_failure(&mut gbl_fb, "partition-size", "unknown_virtual");

        // Wire-level `process_next_command` exercises real argument splitting (including 0-arg
        // scalar `getvar:product` and missing-arg `getvar:has-slot`).
        for (cmd, expected_prefix) in [
            (&b"getvar:product"[..], &b"OKAYtest-board"[..]),
            (&b"getvar:has-slot:bootloader"[..], &b"OKAYyes"[..]),
            (&b"getvar:has-slot"[..], &b"FAIL"[..]),
        ] {
            let listener: SharedTestListener = Default::default();
            listener.add_transport_input(cmd);
            block_on(process_next_command(&mut &listener, &mut gbl_fb)).unwrap();
            let out = listener.transport_out_queue();
            assert!(out[0].starts_with(expected_prefix), "cmd {cmd:?} -> {:?}", out[0]);
        }

        // GBL-managed GPT, raw block, `super` dynamic, and reserved scalar variables never fall
        // back to platform `custom_fastboot_vars`.
        check_var(&mut gbl_fb, "unlocked", "", "no");
        check_var(&mut gbl_fb, "unlocked-critical", "", "no");
        check_var(&mut gbl_fb, "is-userspace", "", "no");
        check_var(&mut gbl_fb, "current-slot", "", "a");
        check_var(&mut gbl_fb, "gbl-default-block", "", "None");
        check_var(&mut gbl_fb, "has-slot", "boot", "yes");
        // `boot_a` is not in the has-slot table but exists on disk: no vendor fallback.
        check_var_failure(&mut gbl_fb, "has-slot", "boot_a");
        check_var(&mut gbl_fb, "has-slot", "raw_0", "no");
        check_var(&mut gbl_fb, "has-slot", "system", "yes");
        check_var(&mut gbl_fb, "partition-size", "boot", "0x2000");
        check_var(&mut gbl_fb, "partition-size", "boot_a", "0x2000");
        // `boot_a` (0x2000) != `boot_b` (0x3000) in `gpt_test_1.bin`: GBL returns an error other
        // than `PartitionNotFound` without falling back to platform's `0xdead`.
        check_var_failure(&mut gbl_fb, "partition-size", "boot_ab");
        // `partial_b` is missing: `PartitionSlotMissing`, not `PartitionNotFound`, so no fallback.
        check_var(&mut gbl_fb, "partition-size", "partial", "0x1000");
        check_var_failure(&mut gbl_fb, "partition-size", "partial_ab");
        check_var(&mut gbl_fb, "partition-size", "userdata", "0x2000");
        check_var(&mut gbl_fb, "partition-type", "boot_a", "raw");
        check_var(&mut gbl_fb, "partition-type", "userdata", "ext4");
        check_var(&mut gbl_fb, "partition-guid", "boot_a", "42aaac2e-37e3-43ba-9930-42dfa96e6334");
        // `raw_0` exists but is not a GPT partition: error without vendor fallback.
        check_var_failure(&mut gbl_fb, "partition-guid", "raw_0");
        check_var(&mut gbl_fb, "partition-start", "boot_a", "0x4400");
        check_var(&mut gbl_fb, "partition-start", "raw_0", "0x0");

        // Raw block device syntax is served natively; other extended '/' syntax and malformed
        // args fail without falling back to platform's poison entries.
        let disk_size = include_bytes!("../../../libstorage/test/gpt_test_1.bin").len();
        check_var(&mut gbl_fb, "partition-size", "/0", &format!("{disk_size:#x}"));
        check_var_failure(&mut gbl_fb, "partition-size", "bootloader_a/0");
        check_var_failure(&mut gbl_fb, "partition-type", "bootloader_a/0");
        check_var_failure(&mut gbl_fb, "has-slot", "bootloader/0");
        check_var_failure(&mut gbl_fb, "has-slot", "");
        check_var_failure(&mut gbl_fb, "has-slot", ":");

        // `gbl-default-block` is served natively whether or not a default block is set. Reset it
        // afterwards so partition lookups below search all disks.
        gbl_fb.state.default_block = Some(1);
        check_var(&mut gbl_fb, "gbl-default-block", "", "0x1");
        gbl_fb.state.default_block = None;

        // `getvar all` includes custom/virtual entries and filters out GBL-managed / malformed
        // platform entries.
        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        for expected in [
            "product: test-board",
            "gbl-default-block: None",
            "has-slot:bootloader: yes",
            "has-slot:radio: yes",
            "has-slot:virtual_unslotted: no",
            "partition-size:bootloader_a: 0x1000000",
            "partition-type:bootloader_a: raw",
            "partition-guid:bootloader_a: 11111111-2222-3333-4444-555555555555",
            "partition-start:bootloader_a: 0x8000",
            "partition-size:system_a: 0x2000000",
            "partition-type:system_a: raw",
        ] {
            assert!(logger.0.iter().any(|v| v == expected), "missing expected var: {expected}");
        }
        for forbidden in [
            "has-slot:boot: no",
            "has-slot:boot_a: yes",
            "has-slot:raw_0: yes",
            "has-slot:system: no",
            "partition-size:boot: 0xdead",
            "partition-size:boot_a: 0xdead",
            "partition-size:boot_ab: 0xdead",
            "partition-size:partial_ab: 0xdead",
            "partition-size:userdata: 0xdead",
            "partition-type:boot_a: vendor-override",
            "partition-type:userdata: vendor-override",
            "partition-guid:boot_a: 00000000-0000-0000-0000-000000000000",
            "partition-guid:raw_0: 00000000-0000-0000-0000-000000000000",
            "partition-start:boot_a: 0xdead",
            "partition-start:raw_0: 0xdead",
            "unlocked: yes",
            "unlocked-critical: yes",
            "is-userspace: yes",
            "max-download-size: 0xdead",
            "current-slot: z",
            "gbl-default-block: 0xdead",
            "partition-size:/0: 0xdead",
            "partition-size:bootloader_a/0: 0xdead",
            "partition-type:bootloader_a/0: vendor-override",
            "has-slot:bootloader/0: yes",
            "has-slot:: no",
        ] {
            assert!(!logger.0.iter().any(|v| v == forbidden), "unexpected var leaked: {forbidden}");
        }

        // Security-critical AVB failures must still fail in `getvar` and be suppressed in
        // `getvar all` rather than falling back to vendor `unlocked: yes`.
        gbl_fb.gbl_ops.avb_device_status = avb::IoError::NotImplemented.into();
        check_var_failure(&mut gbl_fb, "unlocked", "");
        check_var_failure(&mut gbl_fb, "unlocked-critical", "");
        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert!(!logger.0.iter().any(|v| v.starts_with("unlocked:")));
        assert!(!logger.0.iter().any(|v| v.starts_with("unlocked-critical:")));
    }

    #[test]
    fn test_virtual_partition_has_slot_when_slotting_unsupported() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"super", *include_bytes!("../../../liblp/testdata/super.bin"));
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.custom_fastboot_vars = vec![
            custom_var_entry(&["partition-size", "bootloader"], "0x1000000"),
            // Poison vendor entries: without slotting GBL answers `no` for every `has-slot`.
            custom_var_entry(&["has-slot", "bootloader"], "yes"),
            custom_var_entry(&["has-slot", "boot_a"], "yes"),
            custom_var_entry(&["has-slot", "raw_0"], "yes"),
            custom_var_entry(&["slot-count"], "dont-care"),
            custom_var_entry(&["current-slot"], "dont-care"),
            custom_var_entry(&["version-gbl"], "dont-care"),
            custom_var_entry(&["unlocked"], "yes"),
        ];
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        for slot_count_case in [Err(Error::Unsupported), Err(Error::NotFound), Ok(0)] {
            gbl_fb.gbl_ops.slot_count = Some(slot_count_case);
            gbl_fb.gbl_ops.current_slot = Some(Err(Error::Unsupported));

            // Virtual partition still falls back to platform `fastboot_variable` across all
            // no-slotting representations (`Err(Unsupported)`, `Err(NotFound)`, and `Ok(0)`).
            check_var(&mut gbl_fb, "partition-size", "bootloader", "0x1000000");
            check_var(&mut gbl_fb, "partition-size", "raw_0", "0x1000");
            // Without slotting every `has-slot` is `no` (never the vendor's `yes`).
            check_var(&mut gbl_fb, "has-slot", "bootloader", "no");
            check_var(&mut gbl_fb, "has-slot", "boot_a", "no");
            check_var(&mut gbl_fb, "has-slot", "raw_0", "no");
            check_var(&mut gbl_fb, "has-slot", "boot", "no");
            check_var_failure(&mut gbl_fb, "has-slot", "");
            // Without slotting neither `boot` nor `boot_ab` resolves to a GBL partition, so the
            // vendor may answer for them (it has no entries here).
            check_var_failure(&mut gbl_fb, "partition-size", "boot");
            check_var_failure(&mut gbl_fb, "partition-size", "boot_ab");

            let mut logger = TestVarSender(vec![]);
            block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
            assert!(logger.0.iter().any(|v| v == "partition-size:bootloader: 0x1000000"));
            for forbidden in [
                "has-slot:bootloader: yes",
                "has-slot:boot_a: yes",
                "has-slot:raw_0: yes",
                "slot-count: dont-care",
                "current-slot: dont-care",
                "version-gbl: dont-care",
                "unlocked: yes",
            ] {
                assert!(
                    !logger.0.iter().any(|v| v == forbidden),
                    "case {slot_count_case:?} leaked {forbidden}"
                );
            }
        }

        // Genuine slot-info errors when slotting IS enabled (`slot_count = Ok(2)`) must propagate
        // as an error rather than silently falling back to platform `custom_fastboot_vars`.
        gbl_fb.gbl_ops.slot_count = Some(Ok(2));
        gbl_fb.gbl_ops.slot_infos[0] = Err(Error::NotFound);
        check_var_failure(&mut gbl_fb, "has-slot", "bootloader");
    }

    #[test]
    fn test_fastboot_getvar_has_slot_non_slot_suffix() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_raw_device(c"protect_f", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"protect_s", [0x55u8; KiB!(4)]);
        // Present only in the non-default slot.
        storage.add_raw_device(c"only_b", [0x33u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        // Conflicting platform override must be ignored/filtered because GBL natively owns
        // `protect_f` as an unslotted partition (`_f` is not in device slots `['a', 'b']`).
        gbl_ops.custom_fastboot_vars = vec![custom_var_entry(&["has-slot", "protect_f"], "yes")];
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        check_var(&mut gbl_fb, "has-slot", "protect_f", "no");
        check_var(&mut gbl_fb, "has-slot", "protect_s", "no");
        check_var_failure(&mut gbl_fb, "has-slot", "protect");
        // Any device slot suffix (not just the default slot) marks a partition as slotted.
        check_var(&mut gbl_fb, "has-slot", "only", "yes");
        assert_eq!(
            gbl_fb.state.resolve_slotted_partitions(
                gbl_fb.gbl_ops,
                Some("only"),
                None,
                ResolveMode::CurrentSlot
            ),
            Err(Error::PartitionSlotMissing('a'))
        );

        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert!(logger.0.iter().any(|v| v == "has-slot:protect_f: no"));
        assert!(logger.0.iter().any(|v| v == "has-slot:protect_s: no"));
        assert!(logger.0.iter().any(|v| v == "has-slot:only: yes"));
        assert!(!logger.0.iter().any(|v| v == "has-slot:protect_f: yes"));
        assert!(!logger.0.iter().any(|v| v.starts_with("has-slot:protect:")));
    }

    /// Builds an unsigned vbmeta image containing the given `(key, value)` property descriptors
    /// and chained partition descriptors.
    fn make_test_vbmeta_with_props(props: &[(&str, &str)], chained_partitions: &[&str]) -> Vec<u8> {
        use avb_bindgen::{AvbDescriptorTag, AvbVBMetaImageHeader};

        let mut descriptors_buf = Vec::new();
        for (key, val) in props {
            let body_len = 16 + key.len() + 1 + val.len() + 1;
            let descriptor_len_aligned = body_len.next_multiple_of(8);
            for v in [
                u64::from(AvbDescriptorTag::AVB_DESCRIPTOR_TAG_PROPERTY),
                descriptor_len_aligned as u64,
                key.len() as u64,
                val.len() as u64,
            ] {
                descriptors_buf.extend_from_slice(&v.to_be_bytes());
            }
            descriptors_buf.extend_from_slice(key.as_bytes());
            descriptors_buf.push(0);
            descriptors_buf.extend_from_slice(val.as_bytes());
            descriptors_buf.push(0);
            descriptors_buf.resize(descriptors_buf.len().next_multiple_of(8), 0);
        }
        for (idx, part_name) in chained_partitions.iter().enumerate() {
            // `AvbChainPartitionDescriptor` has 76 bytes after `AvbDescriptor`:
            // rollback_index_location (u32), partition_name_len (u32), public_key_len (u32),
            // flags (u32), reserved ([u8; 60]), followed by `part_name`.
            let body_len = (76 + part_name.len()).next_multiple_of(8);
            descriptors_buf.extend_from_slice(
                &u64::from(AvbDescriptorTag::AVB_DESCRIPTOR_TAG_CHAIN_PARTITION).to_be_bytes(),
            );
            descriptors_buf.extend_from_slice(&(body_len as u64).to_be_bytes());
            descriptors_buf.extend_from_slice(&((idx + 1) as u32).to_be_bytes());
            descriptors_buf.extend_from_slice(&(part_name.len() as u32).to_be_bytes());
            descriptors_buf.resize(descriptors_buf.len() + 68, 0);
            descriptors_buf.extend_from_slice(part_name.as_bytes());
            descriptors_buf.resize(descriptors_buf.len().next_multiple_of(8), 0);
        }

        let aux_size = descriptors_buf.len().next_multiple_of(64);
        let header = AvbVBMetaImageHeader {
            magic: *b"AVB0",
            required_libavb_version_major: 1u32.to_be(),
            auxiliary_data_block_size: (aux_size as u64).to_be(),
            descriptors_size: (descriptors_buf.len() as u64).to_be(),
            ..Default::default()
        };
        let mut img = Vec::from(header.as_bytes());
        img.extend_from_slice(&descriptors_buf);
        img.resize(size_of_val(&header) + aux_size, 0);
        img
    }

    #[test]
    fn test_get_var_fingerprint() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut storage = FakeGblOpsStorage::default();
        let fp_a = "google/cf_x86_64/vsoc_x86_64:15/MAIN/1001:userdebug/test-keys";
        let fp_b = "google/cf_x86_64/vsoc_x86_64:15/MAIN/1002:userdebug/test-keys";

        // Slot a has system fingerprint in `vbmeta_a`.
        storage.add_raw_device(
            c"vbmeta_a",
            make_test_vbmeta_with_props(
                &[
                    ("com.android.build.system.os_version", "15"),
                    ("com.android.build.system.fingerprint", fp_a),
                ],
                &[],
            ),
        );
        // Slot b has `vbmeta_b` chaining `vbmeta_system_b`, which contains the system fingerprint.
        storage.add_raw_device(
            c"vbmeta_b",
            make_test_vbmeta_with_props(
                &[("com.android.build.boot.fingerprint", "boot_fp")],
                &["vbmeta_system"],
            ),
        );
        storage.add_raw_device(
            c"vbmeta_system_b",
            make_test_vbmeta_with_props(&[("com.android.build.system.fingerprint", fp_b)], &[]),
        );
        // Slot c has a `vbmeta_c` that fails `avb_vbmeta_image_verify` (non-zero `algorithm_type`
        // without a valid hash/signature).
        let mut invalid_vbmeta =
            make_test_vbmeta_with_props(&[("com.android.build.system.fingerprint", fp_a)], &[]);
        // `algorithm_type` is at byte offset 28 in `AvbVBMetaImageHeader`.
        invalid_vbmeta[28..32].copy_from_slice(&1u32.to_be_bytes());
        storage.add_raw_device(c"vbmeta_c", invalid_vbmeta);
        // Slot d has a `vbmeta_d` with non-graphic ASCII characters (spaces) in its fingerprint.
        storage.add_raw_device(
            c"vbmeta_d",
            make_test_vbmeta_with_props(
                &[("com.android.build.system.fingerprint", "invalid fp with spaces")],
                &[],
            ),
        );

        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_ops.rollbacks.insert(0, Ok(0));
        gbl_ops.avb_ops.rollbacks.insert(1, Ok(0));
        gbl_ops.slot_count = Some(Ok(4));
        gbl_ops.slot_infos = vec![Ok(slot('a')), Ok(slot('b')), Ok(slot('c')), Ok(slot('d'))];
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );

        check_var(&mut gbl_fb, "fingerprint", "system_a", fp_a);
        check_var(&mut gbl_fb, "fingerprint", "system_b", fp_b);

        check_var_failure(&mut gbl_fb, "fingerprint", "");
        check_var_failure(&mut gbl_fb, "fingerprint", "system");
        check_var_failure(&mut gbl_fb, "fingerprint", "system_c");
        check_var_failure(&mut gbl_fb, "fingerprint", "system_d");
        check_var_failure(&mut gbl_fb, "fingerprint", "system_e");
        check_var_failure(&mut gbl_fb, "fingerprint", "boot_a");
    }

    #[test]
    fn test_flash_invalid_partition_arg() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        // Flashing 1 byte.
        set_download(&mut gbl_fb, &[0u8; 1]);
        // Offset overflows
        assert!(block_on(gbl_fb.flash("boot_a//0x2001", &resp)).is_err());
        assert!(block_on(gbl_fb.flash("boot_a//0x2000", &resp)).is_err());

        // Size overflows
        assert!(block_on(gbl_fb.flash("boot_a//0/0x2001", &resp)).is_err());

        // Offset + size overflows.
        assert!(block_on(gbl_fb.flash("boot_a//0x1FFF/2", &resp)).is_err());

        // Download size overflows partition size
        set_download(&mut gbl_fb, &[0u8; 0x2001]);
        assert!(block_on(gbl_fb.flash("boot_a", &resp)).is_err());
    }

    #[test]
    fn test_erase_invalid_partition_arg() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        // Offset overflows
        assert!(block_on(gbl_fb.erase("boot_a//0x2001", &resp)).is_err());
        assert!(block_on(gbl_fb.erase("boot_a//0x2000/1", &resp)).is_err());

        // Size overflows from offset 0
        assert!(block_on(gbl_fb.erase("boot_a//0/0x2001", &resp)).is_err());

        // Offset + erase size overflows
        assert!(block_on(gbl_fb.erase("boot_a//0x1FFF/2", &resp)).is_err());
    }

    /// A helper for fetching partition from a `GblFastboot`
    fn fetch<EOff: core::fmt::Debug, ESz: core::fmt::Debug>(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        part: String,
        off: impl TryInto<u64, Error = EOff>,
        size: impl TryInto<u32, Error = ESz>,
    ) -> CommandResult<Vec<u8>> {
        let off = off.try_into().unwrap();
        let size = size.try_into().unwrap();
        let mut upload_out = vec![0u8; usize::try_from(size).unwrap()];
        let test_uploader = TestUploadBuilder(&mut upload_out[..]);
        block_on(fb.fetch(part.as_str(), off, size, test_uploader))?;
        Ok(upload_out)
    }

    #[test]
    fn test_fetch_invalid_partition_arg() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        // Missing mandatory block device ID for raw block partition.
        assert!(fetch(&mut gbl_fb, "//0/0".into(), 0, 0).is_err());

        // GPT partition does not exist.
        assert!(fetch(&mut gbl_fb, "non///".into(), 0, 0).is_err());

        // GPT Partition is not unique.
        assert!(fetch(&mut gbl_fb, "vendor_boot_a///".into(), 0, 0).is_err());

        // Offset overflows.
        assert!(fetch(&mut gbl_fb, "boot_a//0x2001/".into(), 0, 1).is_err());
        assert!(fetch(&mut gbl_fb, "boot_a".into(), 0x2000, 1).is_err());

        // Size overflows.
        assert!(fetch(&mut gbl_fb, "boot_a///0x2001".into(), 0, 0).is_err());
        assert!(fetch(&mut gbl_fb, "boot_a".into(), 0, 0x2001).is_err());
    }

    /// A helper for testing raw block upload. It verifies that data read from block device
    /// `blk_id` in range [`off`, `off`+`size`) is the same as `disk[off..][..size]`.
    fn check_upload(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        part_and_block_id: &str,
        off: u64,
        size: u64,
        expected: CommandResult<&[u8]>,
    ) {
        let result = fetch(fb, format!("{}/{:#x}/{:#x}", part_and_block_id, off, size), 0, size);

        // The result should be the exact same when we pass offset/size as separate args rather than
        // embedding them in the target string.
        assert_eq!(result, fetch(fb, part_and_block_id.to_string(), off, size));

        // For convenience the caller passes in the whole disk; verify that the fetched bytes match
        // the indicated section.
        assert_eq!(
            result,
            expected
                .map(|disk| disk[off.try_into().unwrap()..][..size.try_into().unwrap()].to_vec())
        );
    }

    #[test]
    fn test_fetch_raw_block() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        let disk_0 = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let disk_1 = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        storage.add_gpt_device(disk_0);
        storage.add_gpt_device(disk_1);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        let off = 512;
        let size = 512;
        check_upload(&mut gbl_fb, "/0", off, size, Ok(disk_0));
        check_upload(&mut gbl_fb, "/1", off, size, Ok(disk_1));
    }

    #[test]
    fn test_fetch_raw_block_unlocked() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        let disk_0 = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let disk_1 = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        storage.add_gpt_device(disk_0);
        storage.add_gpt_device(disk_1);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        let off = 512;
        let size = 512;

        let expected_0 = disk_0[off.try_into().unwrap()..][..size.try_into().unwrap()].to_vec();
        let expected_1 = disk_1[off.try_into().unwrap()..][..size.try_into().unwrap()].to_vec();

        let part_arg_0 = format!("/0/{:#x}/{:#x}", off, size);
        let part_arg_1 = format!("/1/{:#x}/{:#x}", off, size);

        let res_unlocked_0 = fetch(&mut gbl_fb, part_arg_0, 0, size);
        let res_unlocked_1 = fetch(&mut gbl_fb, part_arg_1, 0, size);

        assert_eq!(res_unlocked_0.unwrap(), expected_0);
        assert_eq!(res_unlocked_1.unwrap(), expected_1);
    }

    #[test]
    fn test_fetch_partition() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_1", [0x55u8; KiB!(8)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        let expect_boot_a = include_bytes!("../../../libstorage/test/boot_a.bin");
        let expect_boot_b = include_bytes!("../../../libstorage/test/boot_b.bin");
        let expect_vendor_boot_a = include_bytes!("../../../libstorage/test/vendor_boot_a.bin");
        let expect_vendor_boot_b = include_bytes!("../../../libstorage/test/vendor_boot_b.bin");

        let size = 512;
        let off = 512;

        check_upload(&mut gbl_fb, "boot_a/0", off, size, Ok(expect_boot_a));
        check_upload(&mut gbl_fb, "boot_b/0", off, size, Ok(expect_boot_b));
        check_upload(&mut gbl_fb, "vendor_boot_a/1", off, size, Ok(expect_vendor_boot_a));
        check_upload(&mut gbl_fb, "vendor_boot_b/1", off, size, Ok(expect_vendor_boot_b));
        check_upload(&mut gbl_fb, "raw_0/2", off, size, Ok(&[0xaau8; KiB!(4)]));
        check_upload(&mut gbl_fb, "raw_1/3", off, size, Ok(&[0x55u8; KiB!(8)]));

        // No block device id
        check_upload(&mut gbl_fb, "boot_a/", off, size, Ok(expect_boot_a));
        check_upload(&mut gbl_fb, "boot_b/", off, size, Ok(expect_boot_b));
        check_upload(&mut gbl_fb, "vendor_boot_a/", off, size, Ok(expect_vendor_boot_a));
        check_upload(&mut gbl_fb, "vendor_boot_b/", off, size, Ok(expect_vendor_boot_b));
        check_upload(&mut gbl_fb, "raw_0/", off, size, Ok(&[0xaau8; KiB!(4)]));
        check_upload(&mut gbl_fb, "raw_1/", off, size, Ok(&[0x55u8; KiB!(8)]));
    }

    /// A helper function to get a bit-flipped copy of the input data.
    fn flipped_bits(data: &[u8]) -> Vec<u8> {
        data.iter().map(|v| !(*v)).collect::<Vec<_>>()
    }

    /// A helper function to flash data to a partition
    fn flash_part(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        part: &str,
        data: &[u8],
    ) {
        // Prepare a download buffer.
        let download = data.to_vec();
        let resp: TestResponder = Default::default();
        set_download(fb, &download[..]);
        block_on(fb.flash(part, &resp)).unwrap();
    }

    /// A helper for testing multi partition flashing.
    fn check_flash_multi_part(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        part: &str,
        actual_parts: &[&str],
        expected: &[u8],
    ) {
        flash_part(fb, part, expected);
        assert!(actual_parts
            .iter()
            .all(|v| fetch(fb, (*v).into(), 0, expected.len()).unwrap() == *expected));

        // Also flashes bit-wise reversed version in case the initial content is the same.
        let expected = &flipped_bits(expected);
        flash_part(fb, part, expected);
        assert!(actual_parts
            .iter()
            .all(|v| fetch(fb, (*v).into(), 0, expected.len()).unwrap() == *expected));
    }

    /// A helper for testing single partition flashing.
    fn check_flash_part(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        part: &str,
        expected: &[u8],
    ) {
        check_flash_multi_part(fb, part, &[part], expected);
    }

    #[test]
    fn test_flash_partition() {
        let disk_0 = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let disk_1 = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk_0);
        storage.add_gpt_device(disk_1);
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_1", [0x55u8; KiB!(8)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.current_slot = Some(Ok(1));
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        let expect_boot_a = include_bytes!("../../../libstorage/test/boot_a.bin");
        let expect_boot_b = include_bytes!("../../../libstorage/test/boot_b.bin");
        check_flash_part(&mut gbl_fb, "boot_a", expect_boot_a);
        check_flash_part(&mut gbl_fb, "boot_b", expect_boot_b);
        check_flash_part(&mut gbl_fb, "raw_0", &[0xaau8; KiB!(4)]);
        check_flash_part(&mut gbl_fb, "raw_1", &[0x55u8; KiB!(8)]);
        #[cfg(feature = "gbl_dev")]
        check_flash_part(&mut gbl_fb, "/0", disk_0);
        #[cfg(feature = "gbl_dev")]
        check_flash_part(&mut gbl_fb, "/1", disk_1);
        check_flash_multi_part(&mut gbl_fb, "boot_ab", &["boot_a", "boot_b"], expect_boot_a);
        check_flash_multi_part(&mut gbl_fb, "boot", &["boot_b"], expect_boot_a);

        // Partial flash
        let range = 0x200..0x400;
        check_flash_part(&mut gbl_fb, "boot_a//200", &expect_boot_a[range.clone()]);
        check_flash_part(&mut gbl_fb, "boot_b//200", &expect_boot_b[range.clone()]);
        // Maps to all slots
        check_flash_multi_part(
            &mut gbl_fb,
            "boot_ab//200",
            &["boot_a//200", "boot_b//200"],
            &expect_boot_a[range.clone()],
        );
        // Maps to current slot
        check_flash_multi_part(
            &mut gbl_fb,
            "boot//200",
            &["boot_b//200"],
            &expect_boot_a[range.clone()],
        );
        #[cfg(feature = "gbl_dev")]
        check_flash_part(&mut gbl_fb, "/0/200", &disk_0[range.clone()]);
        #[cfg(feature = "gbl_dev")]
        check_flash_part(&mut gbl_fb, "/1/200", &disk_1[range.clone()]);
    }

    #[test]
    fn test_flash_partition_sparse() {
        let raw = include_bytes!("../../testdata/sparse_test_raw.bin");
        let sparse = include_bytes!("../../testdata/sparse_test.bin");
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw", vec![0u8; raw.len()]);
        storage.add_raw_device(c"raw_0_a", vec![0u8; raw.len()]);
        storage.add_raw_device(c"raw_0_b", vec![0u8; raw.len()]);
        storage.add_raw_device(c"raw_1_b", vec![0u8; raw.len()]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.current_slot = Some(Ok(1));
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        let download = sparse.to_vec();
        let resp: TestResponder = Default::default();
        set_download(&mut gbl_fb, &download[..]);
        #[cfg(feature = "gbl_dev")]
        block_on(gbl_fb.flash("/0", &resp)).unwrap();
        #[cfg(feature = "gbl_dev")]
        assert_eq!(fetch(&mut gbl_fb, "/0".into(), 0, raw.len()).unwrap(), raw);

        // Maps to both slots
        set_download(&mut gbl_fb, &download[..]);
        block_on(gbl_fb.flash("raw_0_ab", &resp)).unwrap();
        assert_eq!(fetch(&mut gbl_fb, "raw_0_a".into(), 0, raw.len()).unwrap(), raw);
        assert_eq!(fetch(&mut gbl_fb, "raw_0_b".into(), 0, raw.len()).unwrap(), raw);
        // Maps to current slot.
        set_download(&mut gbl_fb, &download[..]);
        block_on(gbl_fb.flash("raw_1", &resp)).unwrap();
        assert_eq!(fetch(&mut gbl_fb, "raw_1_b".into(), 0, raw.len()).unwrap(), raw);
    }

    #[test]
    fn test_flash_partition_ignore_slot_suffix_with_exact_match() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_ab", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"boot", [0xaau8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.current_slot = Some(Ok(1));
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        // It should not attempt to write boot_a or boot_b partitions since there is a partition
        // of exact match.
        check_flash_part(&mut gbl_fb, "boot_ab", &[0x55u8; KiB!(4)]);
        check_flash_part(&mut gbl_fb, "boot", &[0x55u8; KiB!(4)]);
    }

    #[cfg(not(feature = "gbl_dev"))]
    #[test]
    fn test_flash_rejects_missing_partition() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let storage = FakeGblOpsStorage::default();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let listener: SharedTestListener = Default::default();
        listener.add_transport_input(b"flash:");
        use fastboot::process_next_command;
        let _ = block_on(process_next_command(&mut &listener, &mut gbl_fb));
        let out = listener.transport_out_queue();
        assert_eq!(out[0], b"FAILpartition name is required");
    }

    const FAIL_MESSAGE_CRITICAL_LOCK: &[u8] = b"FAILDevice is critical-locked";
    const FAIL_MESSAGE_NOT_FOUND: &[u8] = b"FAILPartitionNotFound";

    /// Attempts to flash 4KiB of 0xAA to `part` and returns the response.
    fn fb_flash(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        part: &str,
    ) -> Vec<u8> {
        set_download(fb, &[0xAAu8; KiB!(4)]);

        let listener: SharedTestListener = Default::default();
        listener.add_transport_input(format!("flash:{part}").as_bytes());
        block_on(fastboot::process_next_command(&mut &listener, fb)).unwrap();
        listener.transport_out_queue()[0].clone()
    }

    /// Runs `fastboot flashing unlock_critical` and returns the response.
    fn fb_unlock_critical(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
    ) -> Vec<u8> {
        let listener: SharedTestListener = Default::default();
        listener.add_transport_input(b"flashing unlock_critical");
        block_on(fastboot::process_next_command(&mut &listener, fb)).unwrap();
        listener.transport_out_queue()[0].clone()
    }

    #[test]
    fn test_flash_partition_critical_slotted() {
        const INITIAL_CONTENTS: [u8; KiB!(4)] = [0x11u8; KiB!(4)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"critical_a", INITIAL_CONTENTS);
        storage.add_raw_device(c"critical_b", INITIAL_CONTENTS);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlockable = true;
        gbl_ops.current_slot = Some(Ok(1));
        // Mark the "critical" partition as critically-locked.
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("critical").unwrap(),
            critical: Critical::Yes,
            ..Default::default()
        }]));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        // All these variations should be guarded by the critical lock.
        assert_eq!(fb_flash(&mut gbl_fb, "critical"), FAIL_MESSAGE_CRITICAL_LOCK);
        assert_eq!(fb_flash(&mut gbl_fb, "critical_a"), FAIL_MESSAGE_CRITICAL_LOCK);
        assert_eq!(fb_flash(&mut gbl_fb, "critical_b"), FAIL_MESSAGE_CRITICAL_LOCK);
        assert_eq!(fb_flash(&mut gbl_fb, "critical_ab"), FAIL_MESSAGE_CRITICAL_LOCK);

        // Make sure the disk was not actually modified.
        assert_eq!(
            fetch(&mut gbl_fb, "critical_a".into(), 0, INITIAL_CONTENTS.len()).unwrap(),
            INITIAL_CONTENTS
        );
        assert_eq!(
            fetch(&mut gbl_fb, "critical_b".into(), 0, INITIAL_CONTENTS.len()).unwrap(),
            INITIAL_CONTENTS
        );

        // Unlock the critical lock, then flashing should work.
        assert_eq!(fb_unlock_critical(&mut gbl_fb), b"OKAY");

        check_flash_part(&mut gbl_fb, "critical", &[0x55u8; KiB!(4)]);
        check_flash_part(&mut gbl_fb, "critical_a", &[0x55u8; KiB!(4)]);
        check_flash_part(&mut gbl_fb, "critical_b", &[0x55u8; KiB!(4)]);
        // check_flash_part() doesn't work on `*_ab` because it attempts to read the data back
        // to confirm flashing, but it doesn't make sense to read multiple partitions at a time.
        // Just check that we get the success response here.
        assert_eq!(fb_flash(&mut gbl_fb, "critical_ab"), b"OKAY");
    }

    #[test]
    fn test_flash_partition_critical_unslotted() {
        const INITIAL_CONTENTS: [u8; KiB!(4)] = [0x11u8; KiB!(4)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"critical", INITIAL_CONTENTS);
        storage.add_raw_device(c"protect_f", INITIAL_CONTENTS);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlockable = true;
        gbl_ops.current_slot = Some(Ok(1));
        // Mark the "critical" and non-slot-suffixed "protect_f" partitions as critically-locked.
        gbl_ops.avb_partition_attributes = Some(Ok(vec![
            SpecializedPartition {
                name: PartitionName::try_from("critical").unwrap(),
                critical: Critical::Yes,
                ..Default::default()
            },
            SpecializedPartition {
                name: PartitionName::try_from("protect_f").unwrap(),
                critical: Critical::Yes,
                ..Default::default()
            },
        ]));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        // The exact names should be guarded by the critical lock.
        assert_eq!(fb_flash(&mut gbl_fb, "critical"), FAIL_MESSAGE_CRITICAL_LOCK);
        assert_eq!(fb_flash(&mut gbl_fb, "protect_f"), FAIL_MESSAGE_CRITICAL_LOCK);

        // Slotted variations do not exist.
        assert_eq!(fb_flash(&mut gbl_fb, "critical_a"), FAIL_MESSAGE_NOT_FOUND);
        assert_eq!(fb_flash(&mut gbl_fb, "critical_b"), FAIL_MESSAGE_NOT_FOUND);
        assert_eq!(fb_flash(&mut gbl_fb, "critical_ab"), FAIL_MESSAGE_NOT_FOUND);

        // Make sure the disk was not actually modified.
        assert_eq!(
            fetch(&mut gbl_fb, "critical".into(), 0, INITIAL_CONTENTS.len()).unwrap(),
            INITIAL_CONTENTS
        );
        assert_eq!(
            fetch(&mut gbl_fb, "protect_f".into(), 0, INITIAL_CONTENTS.len()).unwrap(),
            INITIAL_CONTENTS
        );

        // Unlock the critical lock, then flashing should work.
        assert_eq!(fb_unlock_critical(&mut gbl_fb), b"OKAY");

        check_flash_part(&mut gbl_fb, "critical", &[0x55u8; KiB!(4)]);
        check_flash_part(&mut gbl_fb, "protect_f", &[0x55u8; KiB!(4)]);
    }

    /// Builds critically-locked fake ops with attributes `critical` and `protect_f` marked
    /// `Critical::Yes`.
    fn critical_lock_test_ops(storage: &FakeGblOpsStorage) -> FakeGblOps<'_, '_> {
        let mut gbl_ops = FakeGblOps::new(storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlockable = true;
        gbl_ops.avb_partition_attributes = Some(Ok(vec![
            SpecializedPartition {
                name: PartitionName::try_from("critical").unwrap(),
                critical: Critical::Yes,
                ..Default::default()
            },
            SpecializedPartition {
                name: PartitionName::try_from("protect_f").unwrap(),
                critical: Critical::Yes,
                ..Default::default()
            },
        ]));
        gbl_ops
    }

    #[test]
    fn test_flash_partition_critical_slot_query_error() {
        // A slot query error must never bypass the critical lock (neither for a slotted partition
        // whose attribute uses the base name, nor for an unslotted `_[a-z]` partition whose
        // attribute uses the full name), while explicit slotted names stay flashable.
        for (slot_count, slot_infos) in [
            (Some(Ok(2)), vec![Ok(slot('a')), Err(Error::Other(None))]),
            (Some(Err(Error::UnsupportedVersion)), vec![Ok(slot('a')), Ok(slot('b'))]),
        ] {
            let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
            let mut storage = FakeGblOpsStorage::default();
            for name in [c"critical_a", c"critical_b", c"protect_f", c"boot_a", c"boot_b"] {
                storage.add_raw_device(name, [0x11u8; KiB!(4)]);
            }
            let mut gbl_ops = critical_lock_test_ops(&storage);
            gbl_ops.slot_count = slot_count;
            gbl_ops.slot_infos = slot_infos;
            let tasks = vec![].into();
            let parts = gbl_ops.disks();
            let mut gbl_fb = GblFastboot::new(
                &mut gbl_ops,
                parts,
                Task::run,
                &tasks,
                &dl_buffers,
                Default::default(),
            );

            assert_eq!(fb_flash(&mut gbl_fb, "critical_a"), FAIL_MESSAGE_CRITICAL_LOCK);
            assert_eq!(fb_flash(&mut gbl_fb, "protect_f"), FAIL_MESSAGE_CRITICAL_LOCK);
            check_flash_part(&mut gbl_fb, "boot_a", &[0x55u8; KiB!(4)]);
        }
    }

    #[test]
    fn test_flash_partition_critical_without_slotting() {
        // Without slotting, attributes are matched by the full partition name only.
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        for name in [c"critical_a", c"critical_b", c"protect_f"] {
            storage.add_raw_device(name, [0x11u8; KiB!(4)]);
        }
        let mut gbl_ops = critical_lock_test_ops(&storage);
        gbl_ops.slot_count = Some(Err(Error::Unsupported));
        gbl_ops.current_slot = Some(Err(Error::Unsupported));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            Default::default(),
        );

        assert_eq!(fb_flash(&mut gbl_fb, "protect_f"), FAIL_MESSAGE_CRITICAL_LOCK);
        // `critical` (attribute name) is not a partition, and `critical_a` is not matched by it.
        assert_eq!(fb_flash(&mut gbl_fb, "critical"), FAIL_MESSAGE_NOT_FOUND);
        check_flash_part(&mut gbl_fb, "critical_a", &[0x55u8; KiB!(4)]);
    }

    // We only allow raw disk writes in dev builds.
    #[cfg(feature = "gbl_dev")]
    #[test]
    fn test_flash_partition_raw_not_critical() {
        const INITIAL_CONTENTS: [u8; KiB!(8)] = [0x11u8; KiB!(8)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw", INITIAL_CONTENTS);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.current_slot = Some(Ok(1));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        // If there are no critical partitions, then raw disk write is not critical either.
        check_flash_part(&mut gbl_fb, "/0/100", &[0x55u8; KiB!(4)]);
    }

    // We only allow raw disk writes in dev builds.
    #[cfg(feature = "gbl_dev")]
    #[test]
    fn test_flash_partition_raw_critical() {
        const INITIAL_CONTENTS: [u8; KiB!(8)] = [0x11u8; KiB!(8)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw", INITIAL_CONTENTS);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlockable = true;
        gbl_ops.current_slot = Some(Ok(1));
        // If any partition is critically-locked - even partitions that don't currently exist
        // on disk - then raw disk access is critically-locked.
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("critical").unwrap(),
            critical: Critical::Yes,
            ..Default::default()
        }]));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        assert_eq!(fb_flash(&mut gbl_fb, "/0/100"), FAIL_MESSAGE_CRITICAL_LOCK);

        // Unlock the critical lock, then raw disk flashing should work.
        assert_eq!(fb_unlock_critical(&mut gbl_fb), b"OKAY");

        check_flash_part(&mut gbl_fb, "/0/100", &[0x55u8; KiB!(4)]);
    }

    /// A helper to invoke OEM commands.
    ///
    /// Returns the result and INFO strings.
    async fn oem(
        fb: &mut impl FastbootImplementation<Error = GblFastbootError>,
        oem_cmd: &str,
        resp: impl InfoSender + OkaySender + FailSender,
    ) -> CommandResult<()> {
        fb.oem(oem_cmd, resp).await?;
        Ok(())
    }

    #[test]
    fn test_async_flash() {
        // Creates two block devices for writing raw and sparse image.
        let sparse_raw = include_bytes!("../../testdata/sparse_test_raw.bin");
        let sparse = include_bytes!("../../testdata/sparse_test.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage[0].get_blk_io().set_blocking(true);
        storage.add_gpt_device(vec![0u8; sparse_raw.len() + 67 * 512]);
        storage[1].get_blk_io().set_blocking(true);
        let mut gpt_builder = storage[1].gpt_builder().unwrap();
        gpt_builder.add("sparse", [1u8; GPT_GUID_LEN], [1u8; GPT_GUID_LEN], 0, None).unwrap();
        block_on(gpt_builder.persist()).unwrap();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        // "oem gbl-sync-tasks" should return immediately when there is no pending IOs.
        assert!(poll(&mut pin!(oem(&mut gbl_fb, "gbl-sync-tasks", &resp))).unwrap().is_ok());
        // Enable async IO.
        assert!(poll(&mut pin!(oem(&mut gbl_fb, "gbl-enable-async-task", &resp))).unwrap().is_ok());

        // Flashes "boot_a".
        let expect_boot_a = flipped_bits(include_bytes!("../../../libstorage/test/boot_a.bin"));
        set_download(&mut gbl_fb, expect_boot_a.as_slice());
        block_on(gbl_fb.flash("boot_a", &resp)).unwrap();

        // Flashes the "sparse" partition on the different block device.
        set_download(&mut gbl_fb, sparse);
        block_on(gbl_fb.flash("sparse", &resp)).unwrap();

        {
            // "oem gbl-sync-tasks" should block.
            let oem_sync_blk_fut = &mut pin!(oem(&mut gbl_fb, "gbl-sync-tasks", &resp));
            assert!(poll(oem_sync_blk_fut).is_none());
            // Schedules the disk IO tasks to completion.
            tasks.borrow_mut().run();
            // "oem gbl-sync-tasks" should now be able to finish.
            assert!(poll(oem_sync_blk_fut).unwrap().is_ok());
        }

        // Verifies flashed image.
        assert_eq!(
            fetch(&mut gbl_fb, "boot_a".into(), 0, expect_boot_a.len()).unwrap(),
            expect_boot_a
        );
        assert_eq!(fetch(&mut gbl_fb, "sparse".into(), 0, sparse_raw.len()).unwrap(), sparse_raw);
    }

    #[test]
    #[should_panic(
        expected = "A Fastboot async task failed: Other(Some(\"test\")), context: flash:boot_a"
    )]
    fn test_async_flash_error() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage[0].get_blk_io().set_blocking(true);
        *storage[0].partition_io(None).unwrap().dev().io().error.borrow_mut() =
            Some(liberror::Error::Other(Some("test")));

        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        // Enable async IO.
        assert!(poll(&mut pin!(oem(&mut gbl_fb, "gbl-enable-async-task", &resp))).unwrap().is_ok());
        // Flashes boot_a partition.
        let expect_boot_a = flipped_bits(include_bytes!("../../../libstorage/test/boot_a.bin"));
        set_download(&mut gbl_fb, expect_boot_a.as_slice());
        block_on(gbl_fb.flash("boot_a", &resp)).unwrap();
        // Schedules the disk IO tasks to completion.
        tasks.borrow_mut().run();
    }

    #[test]
    fn test_async_erase() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        // Add blocking devices so they don't finish in a single poll.
        storage.add_raw_device(c"raw_0", [0xaau8; 4096]);
        storage[0].get_blk_io().set_blocking(true);
        storage.add_raw_device(c"raw_1", [0x55u8; 4096]);
        storage[1].get_blk_io().set_blocking(true);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        // Enable async IO.
        assert!(poll(&mut pin!(oem(&mut gbl_fb, "gbl-enable-async-task", &resp))).unwrap().is_ok());

        // Erases "raw_0".
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();

        // Erases second half of "raw_1"
        block_on(gbl_fb.erase("raw_1//800", &resp)).unwrap();

        {
            // "oem gbl-sync-tasks" should block until the I/O tasks complete.
            let oem_sync_blk_fut = &mut pin!(oem(&mut gbl_fb, "gbl-sync-tasks", &resp));
            assert!(poll(oem_sync_blk_fut).is_none());

            // Info message should indicate 2 blocked tasks.
            assert_eq!(
                resp.info_messages.try_lock().unwrap().last().unwrap(),
                "Sync waiting on 2 I/O task(s)"
            );

            // Run the pending tasks to completion.
            tasks.borrow_mut().run();
            // The blocked future can now finish.
            assert!(poll(oem_sync_blk_fut).unwrap().is_ok());
        }

        // The mock storage device erases data by flipping bits. Thus 0x55 <--> 0xaa.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref(),
            [0x55u8; 4096]
        );
        assert_eq!(
            storage[1].partition_io(None).unwrap().dev().io().storage().deref(),
            [[0x55u8; 2048], [0xaau8; 2048]].concat()
        );
    }

    #[test]
    fn test_async_info_sent_reset() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0", [0xaau8; 4096]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();
        let expected_info = "Launched async task. Run \"oem gbl-sync-tasks\" to sync.";

        // Enable async IO.
        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();

        // First task sends the info message; second task does not.
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();
        assert_eq!(resp.info_messages.try_lock().unwrap().as_slice(), &[expected_info]);
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();
        assert_eq!(resp.info_messages.try_lock().unwrap().as_slice(), &[expected_info]);

        // "oem gbl-sync-tasks" resets `async_info_sent`.
        block_on(oem(&mut gbl_fb, "gbl-sync-tasks", &resp)).unwrap();
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();
        assert_eq!(
            resp.info_messages.try_lock().unwrap().as_slice(),
            &[expected_info, expected_info]
        );
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();
        assert_eq!(
            resp.info_messages.try_lock().unwrap().as_slice(),
            &[expected_info, expected_info]
        );

        // "oem gbl-enable-async-task" also resets `async_info_sent`.
        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();
        assert_eq!(
            resp.info_messages.try_lock().unwrap().as_slice(),
            &[expected_info, expected_info, expected_info]
        );
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();
        assert_eq!(
            resp.info_messages.try_lock().unwrap().as_slice(),
            &[expected_info, expected_info, expected_info]
        );
    }

    #[test]
    fn test_async_erase_unsupported_fallback_to_zeroize() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0", [0xaau8; 4096]);
        storage[0].get_blk_io().error = Some(Error::Unsupported).into();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();
        // Erases "raw_0".
        block_on(gbl_fb.erase("raw_0", &resp)).unwrap();
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref(),
            [0u8; 4096]
        );
    }

    #[test]
    #[should_panic(
        expected = "A Fastboot async task failed: Other(Some(\"test\")), context: erase:boot_a"
    )]
    fn test_async_erase_error() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage[0].get_blk_io().error = Some(Error::Other(Some("test"))).into();

        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;

        // Injects an error.
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        // Enable async IO.
        assert!(poll(&mut pin!(oem(&mut gbl_fb, "gbl-enable-async-task", &resp))).unwrap().is_ok());
        // Erases boot_a partition.
        block_on(gbl_fb.erase("boot_a", &resp)).unwrap();
        // Schedules the disk IO tasks to completion.
        tasks.borrow_mut().run();
    }

    #[test]
    fn test_erase_multi_parts() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0_a", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_0_b", [0xaau8; KiB!(8)]);
        storage.add_raw_device(c"raw_1_b", [0x55u8; KiB!(12)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.current_slot = Some(Ok(1));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        // Erases "raw_0_a/b"
        block_on(gbl_fb.erase("raw_0_ab", &resp)).unwrap();
        block_on(gbl_fb.erase("raw_1", &resp)).unwrap();

        // The mock storage device erases data by flipping bits. Thus 0x55 <--> 0xaa.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref(),
            [0x55u8; KiB!(4)]
        );
        assert_eq!(
            storage[1].partition_io(None).unwrap().dev().io().storage().deref(),
            [0x55u8; KiB!(8)]
        );
        assert_eq!(
            storage[2].partition_io(None).unwrap().dev().io().storage().deref(),
            [0xaau8; KiB!(12)]
        );

        // Tests with additional offset/size
        block_on(gbl_fb.erase("raw_0_ab//400/400", &resp)).unwrap();
        block_on(gbl_fb.erase("raw_1//400/400", &resp)).unwrap();
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref(),
            [vec![0x55u8; KiB!(1)], vec![0xaau8; KiB!(1)], vec![0x55u8; KiB!(2)]].concat()
        );
        assert_eq!(
            storage[1].partition_io(None).unwrap().dev().io().storage().deref(),
            [vec![0x55u8; KiB!(1)], vec![0xaau8; KiB!(1)], vec![0x55u8; KiB!(6)]].concat()
        );
        assert_eq!(
            storage[2].partition_io(None).unwrap().dev().io().storage().deref(),
            [vec![0xaau8; KiB!(1)], vec![0x55u8; KiB!(1)], vec![0xaau8; KiB!(10)]].concat()
        );
    }

    // Ideally we would break these into separate test cases, but the setup boilerplate is too large
    // so for now we do it in the same test.
    #[test]
    fn test_fdr_logic() {
        const INITIAL_CONTENTS: [u8; KiB!(4)] = [0x11u8; KiB!(4)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"userdata", INITIAL_CONTENTS);
        storage.add_raw_device(c"boot", INITIAL_CONTENTS);
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        let mut gbl_ops = FakeGblOps::new(&storage);
        let counter = CounterCallback::new();
        let mut fdr_handler = counter.handler();
        gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);
        // Mark "userdata" as requiring FDR.
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("userdata").unwrap(),
            fdr: Fdr::Yes,
            ..Default::default()
        }]));
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        // 1. FDR does not trigger on FDR partition fetch.
        let _ = fetch(&mut gbl_fb, "userdata".into(), 0, INITIAL_CONTENTS.len()).unwrap();
        assert_eq!(counter.count(), 0);

        // 2. FDR does not trigger on non-FDR partition modification.
        set_download(&mut gbl_fb, &[0x22u8; KiB!(4)]);
        block_on(gbl_fb.flash("boot", &resp)).unwrap();
        assert_eq!(counter.count(), 0);

        // 3. FDR does trigger on FDR partition flash.
        set_download(&mut gbl_fb, &[0x33u8; KiB!(4)]);
        block_on(gbl_fb.flash("userdata", &resp)).unwrap();
        assert_eq!(counter.count(), 1);

        // 4. FDR does trigger on FDR partition erase.
        block_on(gbl_fb.erase("userdata", &resp)).unwrap();
        assert_eq!(counter.count(), 2);

        // 5. FDR does trigger on FDR partition stream flash.
        let stream_data = [0x44u8; KiB!(4)];
        let checksum = crc32fast::hash(&stream_data);
        set_download(&mut gbl_fb, &stream_data);
        let stream_cmd = format!("stream-flash:userdata:0:{:#x}", checksum);
        block_on(gbl_fb.stream(stream_cmd.as_str().try_into().unwrap(), &resp)).unwrap();
        assert_eq!(counter.count(), 3);

        // 6. FDR does trigger on FDR partition stream fill.
        let stream_cmd = "stream-fill:userdata:0:0x100:0xF005500F";
        block_on(gbl_fb.stream(stream_cmd.try_into().unwrap(), &resp)).unwrap();
        assert_eq!(counter.count(), 4);

        // 7. FDR does not trigger on GPT partition flashing.
        //
        // Currently we do not trigger FDR when re-flashing GPT, even though this might result in
        // modified user data partition contents. This is OK because flashing the GPT is a full
        // reset, and the user is expected to immediately re-flash all necessary partitions, so in
        // the common case FDR will be performed shortly.
        //
        // Additionally, performing FDR on non-secure disk modification is a developer convenience
        // to ensure consistent state, not security load-bearing, so if someone does use flash a GPT
        // to modify user data contents without performing FDR it's OK; the OS will recognize on the
        // next boot that user data is invalid and take action accordingly.
        let gpt = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        set_download(&mut gbl_fb, &gpt[..34 * 512]);
        block_on(gbl_fb.flash("gpt/2", &resp)).unwrap();
        assert_eq!(counter.count(), 4);
    }

    #[test]
    fn test_fdr_blocks_on_async_tasks() {
        const INITIAL_CONTENTS: [u8; KiB!(4)] = [0x11u8; KiB!(4)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        // Add blocking devices so they don't finish in a single poll.
        storage.add_raw_device(c"userdata", INITIAL_CONTENTS);
        storage[0].get_blk_io().set_blocking(true);
        storage.add_raw_device(c"boot", INITIAL_CONTENTS);
        storage[1].get_blk_io().set_blocking(true);
        let mut gbl_ops = FakeGblOps::new(&storage);
        let counter = CounterCallback::new();
        let mut fdr_handler = counter.handler();
        gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);
        // Mark "userdata" as requiring FDR.
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("userdata").unwrap(),
            fdr: Fdr::Yes,
            ..Default::default()
        }]));
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        // Enable async IO.
        assert!(poll(&mut pin!(oem(&mut gbl_fb, "gbl-enable-async-task", &resp))).unwrap().is_ok());

        // Schedule an async flash to `boot`.
        set_download(&mut gbl_fb, &[0x22u8; KiB!(4)]);
        block_on(gbl_fb.flash("boot", &resp)).unwrap();

        {
            // Schedule an async flash to `userdata`.
            // We can't use `block_on()` here because the FDR sync logic would spin until the
            // pool drains and all tasks complete, so we manually schedule and poll it once.
            set_download(&mut gbl_fb, &[0x33u8; KiB!(4)]);
            let mut flash_fut = pin!(gbl_fb.flash("userdata", &resp));
            assert!(poll(&mut flash_fut).is_none());

            // FDR should not trigger until after all pending tasks have completed.
            assert_eq!(counter.count(), 0);

            // Info message should indicate 2 blocked tasks.
            assert_eq!(
                resp.info_messages.try_lock().unwrap().last().unwrap(),
                "FDR waiting on 2 I/O task(s)"
            );

            // Run the pending tasks to completion.
            tasks.borrow_mut().run();

            // Complete the flash future.
            assert!(poll(&mut flash_fut).unwrap().is_ok());
        }

        // FDR should have been called after I/O completed.
        assert_eq!(counter.count(), 1);
    }

    #[test]
    fn test_default_block() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        let disk_dup = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        storage.add_gpt_device(disk_dup);
        storage.add_gpt_device(disk_dup);
        let raw_a = [0xaau8; KiB!(4)];
        let raw_b = [0x55u8; KiB!(8)];
        storage.add_raw_device(c"raw", raw_a);
        storage.add_raw_device(c"raw", raw_b);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        let boot_a = include_bytes!("../../../libstorage/test/boot_a.bin");
        // Flips the bits on partition "vendor_boot_a" on block device #2 to make it different from
        // block #1.
        let vendor_boot_a =
            flipped_bits(include_bytes!("../../../libstorage/test/vendor_boot_a.bin"));
        flash_part(&mut gbl_fb, "vendor_boot_a/2", &vendor_boot_a);

        let size = 512;
        let off = 512;

        check_var(&mut gbl_fb, "gbl-default-block", "", "None");
        // Sets default block to #2
        block_on(oem(&mut gbl_fb, "gbl-set-default-block 2", &resp)).unwrap();
        check_var(&mut gbl_fb, "gbl-default-block", "", "0x2");
        // The following fetch should succeed and fetch from "vendor_boot_a" on block 2.
        check_upload(&mut gbl_fb, "vendor_boot_a/", off, size, Ok(&vendor_boot_a[..]));

        // Sets default block to #4 (raw_b)
        block_on(oem(&mut gbl_fb, "gbl-set-default-block 4", &resp)).unwrap();
        check_var(&mut gbl_fb, "gbl-default-block", "", "0x4");
        // The following fetch should succeed and fetch from "raw" on block 4.
        check_upload(&mut gbl_fb, "raw/", off, size, Ok(&raw_b[..]));

        // Fetches with explicit storage ID shouldn't be affected.
        check_upload(&mut gbl_fb, "boot_a/0", off, size, Ok(&boot_a[..]));
        check_upload(&mut gbl_fb, "raw/3", off, size, Ok(&raw_a[..]));
        check_upload(&mut gbl_fb, "/1", off, size, Ok(&disk_dup[..]));

        // Fetching without storage ID should use default ID and thus the following should fail.
        check_upload(&mut gbl_fb, "boot_a/", off, size, Err(Error::PartitionNotFound.into()));

        // Sets default block to #1 (unmodified `disk_dup`)
        block_on(oem(&mut gbl_fb, "gbl-set-default-block 1", &resp)).unwrap();
        check_var(&mut gbl_fb, "gbl-default-block", "", "0x1");
        // Fetches whole raw block but without block ID should use the default block.
        check_upload(&mut gbl_fb, "/", off, size, Ok(&disk_dup[..]));

        // Unset default block
        block_on(oem(&mut gbl_fb, "gbl-unset-default-block", &resp)).unwrap();
        check_var(&mut gbl_fb, "gbl-default-block", "", "None");
        // Fetching non-unique partitions should now fail.
        check_upload(&mut gbl_fb, "raw/", off, size, Err(Error::NotUnique.into()));
        check_upload(&mut gbl_fb, "vendor_boot_a/", off, size, Err(Error::NotUnique.into()));
        check_upload(&mut gbl_fb, "/", off, size, Err(Error::NotUnique.into()));
    }

    #[test]
    fn test_set_default_block_invalid_arg() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let storage = FakeGblOpsStorage::default();
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();
        // Missing block device ID.
        assert!(block_on(oem(&mut gbl_fb, "gbl-set-default-block ", &resp)).is_err());
        // Invalid block device ID.
        assert!(block_on(oem(&mut gbl_fb, "gbl-set-default-block zzz", &resp)).is_err());
        // Out of range block device ID. (We've added no block device).
        assert!(block_on(oem(&mut gbl_fb, "gbl-set-default-block 0", &resp)).is_err());
    }

    #[test]
    fn test_reboot_sync_tasks() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage[0].get_blk_io().set_blocking(true);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();

        // Flashes "boot_a".
        let expect_boot_a = flipped_bits(include_bytes!("../../../libstorage/test/boot_a.bin"));
        set_download(&mut gbl_fb, expect_boot_a.as_slice());
        block_on(gbl_fb.flash("boot_a", &resp)).unwrap();
        // Checks initial state, okay_sent=false.
        assert!(!(*resp.okay_sent.try_lock().unwrap()));
        // Performs a reboot.
        let mut reboot_fut = pin!(gbl_fb.reboot(RebootMode::Normal, &resp));
        // There is a pending flash task. Reboot should wait.
        assert!(poll(&mut reboot_fut).is_none());
        assert!(!(*resp.okay_sent.try_lock().unwrap()));
        assert_eq!(resp.info_messages.try_lock().unwrap()[1], "Reboot waiting on 1 I/O task(s)");
        // Schedules the disk IO tasks to completion.
        tasks.borrow_mut().run();
        // The reboot can now complete.
        assert!(poll(&mut reboot_fut).is_some());
        assert!((*resp.okay_sent.try_lock().unwrap()));
        assert_eq!(resp.info_messages.try_lock().unwrap()[2], "Rebooting...");
    }

    #[test]
    fn test_continue_sync_tasks() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage[0].get_blk_io().set_blocking(true);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();

        // Flashes "boot_a".
        let expect_boot_a = flipped_bits(include_bytes!("../../../libstorage/test/boot_a.bin"));
        set_download(&mut gbl_fb, expect_boot_a.as_slice());
        block_on(gbl_fb.flash("boot_a", &resp)).unwrap();
        // Performs a continue.
        let mut continue_fut = pin!(gbl_fb.r#continue(&resp));
        // There is a pending flash task. Continue should wait.
        assert!(poll(&mut continue_fut).is_none());
        assert!(!(*resp.okay_sent.try_lock().unwrap()));
        assert_eq!(resp.info_messages.try_lock().unwrap()[1], "Continue waiting on 1 I/O task(s)");
        // Schedules the disk IO tasks to completion.
        tasks.borrow_mut().run();
        // The continue can now complete.
        assert!(poll(&mut continue_fut).is_some());
    }

    /// Generates a length prefixed byte sequence.
    fn length_prefixed(data: &[u8]) -> Vec<u8> {
        [&data.len().to_be_bytes()[..], data].concat()
    }

    /// Used for a test implementation of [GblGenericTransport] and [GblTcpStream].
    #[derive(Default)]
    struct TestListener<'a> {
        transport_in_queue: VecDeque<Result<VecDeque<u8>, Error>>,
        transport_out_queue: VecDeque<Vec<u8>>,
        // Optional closure for injecting send errors.
        transport_out_err: Option<&'a mut dyn FnMut(&[u8]) -> Result<(), Error>>,

        tcp_in_queue: VecDeque<u8>,
        tcp_out_queue: VecDeque<u8>,
    }

    /// A shared [TestListener].
    #[derive(Default)]
    pub(crate) struct SharedTestListener<'a>(Mutex<TestListener<'a>>);

    impl<'a> SharedTestListener<'a> {
        /// Locks the listener
        fn lock(&self) -> MutexGuard<'_, TestListener<'a>> {
            self.0.try_lock().unwrap()
        }

        /// Adds packet to Transport input
        pub(crate) fn add_transport_input(&self, packet: &[u8]) {
            self.lock().transport_in_queue.push_back(Ok(packet.to_vec().into()));
        }

        /// Adds packet to Transport input
        pub(crate) fn add_transport_err(&self, err: Error) {
            self.lock().transport_in_queue.push_back(Err(err));
        }

        /// Adds bytes to input stream.
        pub(crate) fn add_tcp_input(&self, data: &[u8]) {
            self.lock().tcp_in_queue.append(&mut data.to_vec().into());
        }

        /// Adds a length pre-fixed bytes stream.
        pub(crate) fn add_tcp_length_prefixed_input(&self, data: &[u8]) {
            self.add_tcp_input(&length_prefixed(data));
        }

        /// Gets a copy of `Self::transport_out_queue`.
        pub(crate) fn transport_out_queue(&self) -> VecDeque<Vec<u8>> {
            self.lock().transport_out_queue.clone()
        }

        /// Gets a copy of `Self::tcp_out_queue`.
        pub(crate) fn tcp_out_queue(&self) -> VecDeque<u8> {
            self.lock().tcp_out_queue.clone()
        }

        /// A helper for decoding Transport output packets as a string
        pub(crate) fn dump_transport_out_queue(&self) -> String {
            let mut res = String::from("");
            for (i, v) in self.lock().transport_out_queue.iter().enumerate() {
                let v = match v.len() <= MAX_RESPONSE_SIZE {
                    true => {
                        format!("b{:?}", String::from_utf8(v.clone()).unwrap_or(format!("{:?}", v)))
                    }
                    _ => format!("(packet #{i}, {} bytes)", v.len()),
                };
                res += format!("{v},\n").as_str();
            }
            res
        }

        /// A helper for decoding TCP output data as a string
        pub(crate) fn dump_tcp_out_queue(&self) -> String {
            let mut data = self.lock();
            let mut v;
            let (_, mut remains) = data.tcp_out_queue.make_contiguous().split_at(4);
            let mut res = String::from("");
            while !remains.is_empty() {
                // Parses length-prefixed payload.
                let (len, rest) = remains.split_first_chunk::<{ size_of::<u64>() }>().unwrap();
                (v, remains) = rest.split_at(u64::from_be_bytes(*len).try_into().unwrap());
                let s = String::from_utf8(v.to_vec()).unwrap_or(format!("{:?}", v));
                res += format!("b{:?},\n", s).as_str();
            }
            res
        }
    }

    impl Transport for &SharedTestListener<'_> {
        async fn receive(&mut self, out: &mut [u8]) -> fastboot::Result<(usize, usize)> {
            match self.lock().transport_in_queue.pop_front() {
                Some(Ok(mut v)) => {
                    let (sz, rem) = v.read(out).map(|s| (s, v.len())).unwrap();
                    if rem > 0 {
                        self.lock().transport_in_queue.push_front(Ok(v));
                    }
                    Ok((sz, rem))
                }
                Some(Err(e)) => Err(e.into()),
                _ => Err(fastboot::Error::Other(Some("No more data"))),
            }
        }

        async fn send_packet(&mut self, packet: &[u8]) -> fastboot::Result<()> {
            self.lock().transport_out_err.as_mut().map(|f| f(packet)).unwrap_or(Ok(()))?;
            self.lock().transport_out_queue.push_back(packet.into());
            Ok(())
        }
    }

    impl GblGenericTransport for &SharedTestListener<'_> {
        fn has_packet(&mut self) -> bool {
            !self.lock().transport_in_queue.is_empty()
        }
    }

    impl TcpStream for &SharedTestListener<'_> {
        async fn read(&mut self, out: &mut [u8]) -> fastboot::Result<usize> {
            match self.lock().tcp_in_queue.read(out).unwrap() {
                0 => Err(fastboot::Error::Other(Some("No more data"))),
                v => Ok(v),
            }
        }

        async fn write_exact(&mut self, data: &[u8]) -> fastboot::Result<()> {
            self.lock().tcp_out_queue.append(&mut data.to_vec().into());
            Ok(())
        }
    }

    impl GblTcpStream for &SharedTestListener<'_> {
        fn accept_new(&mut self) -> bool {
            !self.lock().tcp_in_queue.is_empty()
        }
    }

    /// A helper to make an expected stream of Transport output.
    pub(crate) fn make_expected_transport_out(data: &[&[u8]]) -> VecDeque<Vec<u8>> {
        VecDeque::from(data.iter().map(|v| v.to_vec()).collect::<Vec<_>>())
    }

    /// A helper to make an expected stream of TCP output.
    fn make_expected_tcp_out(data: &[&[u8]]) -> VecDeque<u8> {
        let mut res = VecDeque::<u8>::from(b"FB01".to_vec());
        for v in data.iter() {
            res.append(&mut length_prefixed(v).into());
        }
        res
    }

    #[test]
    fn test_run_gbl_fastboot() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"getvar:version-gbl");
        listener.add_tcp_input(b"FB01");
        listener.add_tcp_length_prefixed_input(b"getvar:max-download-size");
        listener.add_tcp_length_prefixed_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[format!("OKAY{}", expected_version_gbl()).as_bytes()]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(
            listener.tcp_out_queue(),
            make_expected_tcp_out(&[b"OKAY0x20000", b"OKAY"]),
            "\nActual TCP output:\n{}",
            listener.dump_tcp_out_queue()
        );
    }

    #[test]
    fn test_run_gbl_fastboot_parallel_task() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0", [0u8; KiB!(4)]);
        storage.add_raw_device(c"raw_1", [0u8; KiB!(8)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // New scope to release reference on local
        {
            let mut fb_fut = pin!(run_gbl_fastboot_stack::<3>(
                &mut gbl_ops,
                buffers,
                transports,
                Some(tcp),
                Default::default(),
            ));

            listener.add_transport_input(b"oem gbl-enable-async-task");
            listener.add_transport_input(format!("download:{:#x}", KiB!(4)).as_bytes());
            listener.add_transport_input(&[0x55u8; KiB!(4)]);
            listener.add_transport_input(b"flash:raw_0");

            listener.add_tcp_input(b"FB01");
            listener.add_tcp_length_prefixed_input(format!("download:{:#x}", KiB!(8)).as_bytes());
            listener.add_tcp_length_prefixed_input(&[0xaau8; KiB!(8)]);
            listener.add_tcp_length_prefixed_input(b"flash:raw_1");

            assert!(poll_n_times(&mut fb_fut, 100).is_none());
        }

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY", b"DATA00001000", b"OKAY", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(
            listener.tcp_out_queue(),
            make_expected_tcp_out(&[
                b"DATA00002000",
                b"OKAY",
                b"INFOLaunched async task. Run \"oem gbl-sync-tasks\" to sync.",
                b"OKAY",
            ]),
            "\nActual TCP output:\n{}",
            listener.dump_tcp_out_queue()
        );

        // Verifies flashed image on raw_0.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref(),
            [0x55u8; KiB!(4)]
        );

        // Verifies flashed image on raw_1.
        assert_eq!(
            storage[1].partition_io(None).unwrap().dev().io().storage().deref(),
            [0xaau8; KiB!(8)]
        );
    }

    #[test]
    fn test_run_gbl_fastboot_download_oversize() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"download:0x401");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILBuffer too small 0x400. Needs 0x401", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_oem_add_staged_bootloader_file() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.get_zbi_bootloader_files_buffer().unwrap().fill(0);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // Stages two zbi files.
        listener.add_transport_input(format!("download:{:#x}", 3).as_bytes());
        listener.add_transport_input(b"foo");
        listener.add_transport_input(b"oem add-staged-bootloader-file file_1");
        listener.add_transport_input(format!("download:{:#x}", 3).as_bytes());
        listener.add_transport_input(b"bar");
        listener.add_transport_input(b"oem add-staged-bootloader-file file_2");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        let buffer = gbl_ops.get_zbi_bootloader_files_buffer_aligned().unwrap();
        let container = ZbiContainer::parse(&buffer[..]).unwrap();
        let mut iter = container.iter();
        assert_eq!(iter.next().unwrap().payload.as_bytes(), b"\x06file_1foo");
        assert_eq!(iter.next().unwrap().payload.as_bytes(), b"\x06file_2bar");
        assert!(iter.next().is_none());
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_oem_add_staged_bootloader_file_missing_file_name() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(format!("download:{:#x}", 3).as_bytes());
        listener.add_transport_input(b"foo");
        listener.add_transport_input(b"oem add-staged-bootloader-file");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000003",
                b"OKAY",
                b"FAILMissing file name",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        )
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_oem_add_staged_bootloader_file_missing_download() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"oem add-staged-bootloader-file file1");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILNo file staged", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_oem_add_staged_bootloader_file_fail_when_locked() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        // Device is locked by default in FakeGblOps.
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(format!("download:{:#x}", 3).as_bytes());
        listener.add_transport_input(b"foo");
        listener.add_transport_input(b"oem add-staged-bootloader-file file1");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000003",
                b"OKAY",
                b"FAILDevice is locked",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_oem_gbl_stage_fail_when_locked() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"oem gbl-stage trace");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILDevice is locked", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_oem_gbl_pause_fastboot_after_load_fail_when_locked() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"oem gbl-pause-fastboot-after-load");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILDevice is locked", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_upload_staged_data_fail_when_locked() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let storage = FakeGblOpsStorage::default();
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);

        gbl_fb.state.stage_data_type = Some(StageDataType::Trace);

        let mut upload_out = [0u8; 100];
        let test_uploader = TestUploadBuilder(&mut upload_out[..]);

        let res = block_on(gbl_fb.upload(test_uploader));
        assert!(res.is_err());
        assert!(format!("{:?}", res).contains("Device is locked"));
    }

    #[test]
    fn test_oem_vendor_cmd() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"download:0x1000");
        listener.add_transport_input(&[0x55u8; 0x1000]);
        listener.add_transport_input(b"oem test-oem");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00001000",
                b"OKAY",
                format!("INFO{}", FakeGblOps::GBL_OEM_CMD_INFO_MSG).as_bytes(),
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_fuchsia_fastboot_mdns_packet() {
        let expected = [
            0x00, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x09, 0x5f,
            0x66, 0x61, 0x73, 0x74, 0x62, 0x6f, 0x6f, 0x74, 0x04, 0x5f, 0x74, 0x63, 0x70, 0x05,
            0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x00, 0x00, 0x0c, 0x80, 0x01, 0x00, 0x00, 0x00, 0x78,
            0x00, 0x19, 0x16, 0x66, 0x75, 0x63, 0x68, 0x73, 0x69, 0x61, 0x2d, 0x35, 0x32, 0x35,
            0x34, 0x2d, 0x30, 0x30, 0x31, 0x32, 0x2d, 0x33, 0x34, 0x35, 0x36, 0xc0, 0x0c, 0xc0,
            0x2c, 0x00, 0x21, 0x80, 0x01, 0x00, 0x00, 0x00, 0x78, 0x00, 0x1f, 0x00, 0x00, 0x00,
            0x00, 0x15, 0xb2, 0x16, 0x66, 0x75, 0x63, 0x68, 0x73, 0x69, 0x61, 0x2d, 0x35, 0x32,
            0x35, 0x34, 0x2d, 0x30, 0x30, 0x31, 0x32, 0x2d, 0x33, 0x34, 0x35, 0x36, 0xc0, 0x1b,
            0xc0, 0x57, 0x00, 0x1c, 0x80, 0x01, 0x00, 0x00, 0x00, 0x78, 0x00, 0x10, 0xfe, 0x80,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x50, 0x54, 0x00, 0xff, 0xfe, 0x12, 0x34, 0x56,
        ];
        let ip6_addr = &[
            0xfe, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x50, 0x54, 0x00, 0xff, 0xfe, 0x12,
            0x34, 0x56,
        ];
        assert_eq!(
            fuchsia_fastboot_mdns_packet("fuchsia-5254-0012-3456", ip6_addr).unwrap(),
            expected
        );
    }

    #[test]
    fn test_fuchsia_fastboot_mdns_packet_invalid_node_name() {
        let ip6_addr = &[
            0xfe, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x50, 0x54, 0x00, 0xff, 0xfe, 0x12,
            0x34, 0x56,
        ];
        assert!(fuchsia_fastboot_mdns_packet("fuchsia-5254-0012-345", ip6_addr).is_err());
        assert!(fuchsia_fastboot_mdns_packet("fuchsia-5254-0012-34567", ip6_addr).is_err());
    }

    #[test]
    fn test_update_gpt() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        // Erase the primary and secondary header.
        let mut disk = disk_orig.to_vec();
        disk[512..][..512].fill(0);
        disk.last_chunk_mut::<512>().unwrap().fill(0);

        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(&disk);
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // Checks that there is no valid partitions for block #0.
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        // No partitions on block #0 should show up in `getvar:all` despite being a GPT device,
        // since the GPTs are corrupted.
        listener.add_transport_input(b"getvar:all");
        // Download a GPT
        let gpt = &disk_orig[..34 * 512];
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(gpt);
        listener.add_transport_input(b"flash:gpt/0");
        // Checks that we can get partition info now.
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        listener.add_transport_input(b"getvar:all");

        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILNotFound",
                b"FAILNotFound",
                b"INFOmax-download-size: 0x20000",
                b"INFOis-userspace: no",
                format!("INFOversion-gbl: {}", expected_version_gbl()).as_bytes(),
                b"INFOslot-count: 2",
                b"INFOcurrent-slot: a",
                b"INFOslot-successful:a: no",
                b"INFOslot-unbootable:a: no",
                b"INFOslot-retry-count:a: 7",
                b"INFOslot-successful:b: no",
                b"INFOslot-unbootable:b: no",
                b"INFOslot-retry-count:b: 7",
                b"INFOhas-slot:vendor_boot: yes",
                b"INFOmax-fetch-size: 0x20000000",
                b"INFOblock-device:0:total-blocks: 0x80",
                b"INFOblock-device:0:block-size: 0x200",
                b"INFOblock-device:1:total-blocks: 0x100",
                b"INFOblock-device:1:block-size: 0x200",
                b"INFOgbl-default-block: None",
                b"INFOlogical-block-size: 0x200",
                b"INFOerase-block-size: 0x400",
                b"INFOpartition-start:vendor_boot_a: 0x4400",
                b"INFOpartition-size:vendor_boot_a: 0x1000",
                b"INFOpartition-type:vendor_boot_a: raw",
                b"INFOpartition-guid:vendor_boot_a: 42aaac2e-37e3-43ba-9930-42dfa96e6334",
                b"INFOpartition-start:vendor_boot_b: 0x5400",
                b"INFOpartition-size:vendor_boot_b: 0x1800",
                b"INFOpartition-type:vendor_boot_b: raw",
                b"INFOpartition-guid:vendor_boot_b: bdadfeca-879c-43e9-8f0d-8ef7da29b5e7",
                b"INFOstream-segment-size: 0x1000",
                b"INFOunlocked: yes",
                b"INFOunlocked-critical: no",
                format!("INFO{}:1: {}:1", FakeGblOps::GBL_TEST_VAR, FakeGblOps::GBL_TEST_VAR_VAL)
                    .as_bytes(),
                format!("INFO{}:2: {}:2", FakeGblOps::GBL_TEST_VAR, FakeGblOps::GBL_TEST_VAR_VAL)
                    .as_bytes(),
                format!(
                    "INFO{}: {}",
                    FakeGblOps::GBL_TEST_VAR_UNSPLIT,
                    FakeGblOps::GBL_TEST_VAR_UNSPLIT_VAL
                )
                .as_bytes(),
                b"OKAY",
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY0x2000",
                b"OKAY0x3000",
                b"INFOmax-download-size: 0x20000",
                b"INFOis-userspace: no",
                format!("INFOversion-gbl: {}", expected_version_gbl()).as_bytes(),
                b"INFOslot-count: 2",
                b"INFOcurrent-slot: a",
                b"INFOslot-successful:a: no",
                b"INFOslot-unbootable:a: no",
                b"INFOslot-retry-count:a: 7",
                b"INFOslot-successful:b: no",
                b"INFOslot-unbootable:b: no",
                b"INFOslot-retry-count:b: 7",
                b"INFOhas-slot:boot: yes",
                b"INFOhas-slot:vendor_boot: yes",
                b"INFOmax-fetch-size: 0x20000000",
                b"INFOblock-device:0:total-blocks: 0x80",
                b"INFOblock-device:0:block-size: 0x200",
                b"INFOblock-device:1:total-blocks: 0x100",
                b"INFOblock-device:1:block-size: 0x200",
                b"INFOgbl-default-block: None",
                b"INFOlogical-block-size: 0x200",
                b"INFOerase-block-size: 0x400",
                b"INFOpartition-start:boot_a: 0x4400",
                b"INFOpartition-size:boot_a: 0x2000",
                b"INFOpartition-type:boot_a: raw",
                b"INFOpartition-guid:boot_a: 42aaac2e-37e3-43ba-9930-42dfa96e6334",
                b"INFOpartition-start:boot_b: 0x6400",
                b"INFOpartition-size:boot_b: 0x3000",
                b"INFOpartition-type:boot_b: raw",
                b"INFOpartition-guid:boot_b: bdadfeca-879c-43e9-8f0d-8ef7da29b5e7",
                b"INFOpartition-start:vendor_boot_a: 0x4400",
                b"INFOpartition-size:vendor_boot_a: 0x1000",
                b"INFOpartition-type:vendor_boot_a: raw",
                b"INFOpartition-guid:vendor_boot_a: 42aaac2e-37e3-43ba-9930-42dfa96e6334",
                b"INFOpartition-start:vendor_boot_b: 0x5400",
                b"INFOpartition-size:vendor_boot_b: 0x1800",
                b"INFOpartition-type:vendor_boot_b: raw",
                b"INFOpartition-guid:vendor_boot_b: bdadfeca-879c-43e9-8f0d-8ef7da29b5e7",
                b"INFOstream-segment-size: 0x1000",
                b"INFOunlocked: yes",
                b"INFOunlocked-critical: no",
                format!("INFO{}:1: {}:1", FakeGblOps::GBL_TEST_VAR, FakeGblOps::GBL_TEST_VAR_VAL)
                    .as_bytes(),
                format!("INFO{}:2: {}:2", FakeGblOps::GBL_TEST_VAR, FakeGblOps::GBL_TEST_VAR_VAL)
                    .as_bytes(),
                format!(
                    "INFO{}: {}",
                    FakeGblOps::GBL_TEST_VAR_UNSPLIT,
                    FakeGblOps::GBL_TEST_VAR_UNSPLIT_VAL
                )
                .as_bytes(),
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_update_gpt_resize() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut disk = disk_orig.to_vec();
        // Doubles the size of the disk
        disk.resize(disk_orig.len() * 2, 0);

        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_gpt_device(&disk);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // Checks current size of last partition `boot_b`.
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        // Sets a default block.
        listener.add_transport_input(b"oem gbl-set-default-block 1");
        let gpt = &disk_orig[..34 * 512];
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(gpt);
        // No need to specify block device index
        listener.add_transport_input(b"flash:gpt//resize");
        // Checks updated size of last partition `boot_b`.
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY0x3000",
                b"INFODefault block device: 0x1",
                b"OKAY",
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY0x15a00",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_update_gpt_no_downloaded_gpt() {
        let disk = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"flash:gpt/0");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILNo GPT downloaded", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_update_gpt_bad_gpt() {
        let disk = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        // Download a bad GPT.
        let mut gpt = disk[..34 * 512].to_vec();
        gpt[512] = !gpt[512];
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(&gpt);
        listener.add_transport_input(b"flash:gpt/0");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"FAILGptError(\n    IncorrectMagic(\n        6075990659671082682,\n    ),\n)",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_update_gpt_invalid_input() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk_orig);
        storage.add_gpt_device(disk_orig);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let gpt = &disk_orig[..34 * 512];
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(gpt);
        // Missing block device ID.
        listener.add_transport_input(b"flash:gpt");
        // Out of range block device ID.
        listener.add_transport_input(b"flash:gpt/2");
        // Invalid option.
        listener.add_transport_input(b"flash:gpt/0/invalid-arg");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004400",
                b"OKAY",
                b"FAILBlock ID is required for flashing GPT",
                b"FAILInvalid block ID",
                b"FAILUnknown argument",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_update_gpt_fail_on_raw_blk() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0", vec![0u8; KiB!(1024)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let gpt = &disk_orig[..34 * 512];
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(gpt);
        listener.add_transport_input(b"flash:gpt/0");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"FAILBlock device is not for GPT",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_update_gpt_unique_gpt_blk_with_raw_blks() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut disk = disk_orig.to_vec();
        disk[512..][..512].fill(0);
        disk.last_chunk_mut::<512>().unwrap().fill(0);
        let raw_0 = [0xaau8; KiB!(4)];
        let raw_1 = [0x55u8; KiB!(4)];
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0", raw_0);
        storage.add_gpt_device(&disk);
        storage.add_raw_device(c"raw_1", raw_1);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let gpt = &disk_orig[..34 * 512];
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(gpt);
        listener.add_transport_input(b"flash:gpt");
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"erase:gpt");
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(gpt);
        listener.add_transport_input(b"flash:gpt//resize");
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"oem gbl-set-default-block 2");
        listener.add_transport_input(format!("download:{:#x}", gpt.len()).as_bytes());
        listener.add_transport_input(gpt);
        listener.add_transport_input(b"flash:gpt");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY0x2000",
                b"OKAY",
                b"FAILNotFound",
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY0x2000",
                b"INFODefault block device: 0x2",
                b"OKAY",
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"FAILBlock device is not for GPT",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &raw_0
        );
        assert_eq!(
            storage[2].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &raw_1
        );
    }

    #[test]
    fn test_update_gpt_single_valid_gpt_with_unformatted_gpt_blks() {
        let disk_1 = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let disk_2 = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        let mut unformatted = disk_1.to_vec();
        unformatted[512..][..512].fill(0);
        unformatted.last_chunk_mut::<512>().unwrap().fill(0);
        let mut valid_disk = disk_2.to_vec();
        valid_disk.resize(disk_1.len() * 2, 0);
        let raw_0 = [0xaau8; KiB!(4)];

        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0", raw_0);
        storage.add_gpt_device(&unformatted);
        storage.add_gpt_device(&valid_disk);
        storage.add_gpt_device(&unformatted);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let gpt_1 = &disk_1[..34 * 512];
        listener.add_transport_input(format!("download:{:#x}", gpt_1.len()).as_bytes());
        listener.add_transport_input(gpt_1);
        listener.add_transport_input(b"flash:gpt");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        listener.add_transport_input(b"getvar:partition-size:vendor_boot_a");
        listener.add_transport_input(format!("download:{:#x}", gpt_1.len()).as_bytes());
        listener.add_transport_input(gpt_1);
        listener.add_transport_input(b"flash:gpt//resize");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        listener.add_transport_input(b"erase:gpt");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        // Once the only valid GPT is erased, multiple unformatted GPT disks are ambiguous.
        listener.add_transport_input(format!("download:{:#x}", gpt_1.len()).as_bytes());
        listener.add_transport_input(gpt_1);
        listener.add_transport_input(b"flash:gpt");
        listener.add_transport_input(b"erase:gpt");
        // Flashing with an explicit block ID restores a single valid GPT on disk 2.
        listener.add_transport_input(b"flash:gpt/2");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        // When a second GPT-capable disk also receives a valid GPT, bare `flash:gpt` and
        // `erase:gpt` become ambiguous again.
        listener.add_transport_input(format!("download:{:#x}", gpt_1.len()).as_bytes());
        listener.add_transport_input(gpt_1);
        listener.add_transport_input(b"flash:gpt/1");
        listener.add_transport_input(format!("download:{:#x}", gpt_1.len()).as_bytes());
        listener.add_transport_input(gpt_1);
        listener.add_transport_input(b"flash:gpt");
        listener.add_transport_input(b"erase:gpt");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY0x3000",
                b"FAILNotFound",
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY0x15a00",
                b"OKAY",
                b"FAILNotFound",
                b"DATA00004400",
                b"OKAY",
                b"FAILBlock ID is required for flashing GPT",
                b"FAILBlock ID is required for flashing GPT",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY0x3000",
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"DATA00004400",
                b"OKAY",
                b"FAILBlock ID is required for flashing GPT",
                b"FAILBlock ID is required for flashing GPT",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &raw_0
        );
        assert_eq!(
            storage[3].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &unformatted
        );
    }

    #[test]
    fn test_update_gpt_critical_locked() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let gpt_new = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk_orig);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlocked_critical = false;
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("critical").unwrap(),
            critical: Critical::Yes,
            ..Default::default()
        }]));

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let gpt_to_flash = &gpt_new[..34 * 512];

        listener.add_transport_input(format!("download:{:#x}", gpt_to_flash.len()).as_bytes());
        listener.add_transport_input(gpt_to_flash);
        listener.add_transport_input(b"flash:gpt/0");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            // Critical lock should have prevented GPT modification.
            make_expected_transport_out(&[
                b"DATA00004400",
                b"OKAY",
                b"FAILDevice is critical-locked",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        // Disk contents should be unchanged.
        assert_eq!(
            &storage[0].partition_io(None).unwrap().dev().io().storage.borrow().as_slice(),
            disk_orig
        );
    }

    #[test]
    fn test_update_gpt_critical_unlocked() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk_orig);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlocked_critical = true;
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("critical").unwrap(),
            critical: Critical::Yes,
            ..Default::default()
        }]));

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let gpt_new = include_bytes!("../../../libstorage/test/gpt_test_2.bin");
        let gpt_to_flash = &gpt_new[..34 * 512];

        listener.add_transport_input(format!("download:{:#x}", gpt_to_flash.len()).as_bytes());
        listener.add_transport_input(gpt_to_flash);
        listener.add_transport_input(b"flash:gpt/0");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004400",
                b"OKAY",
                b"INFOUpdating GPT...",
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        // Disk contents should have changed.
        assert_ne!(
            &storage[0].partition_io(None).unwrap().dev().io().storage.borrow().as_slice(),
            disk_orig
        );
    }

    #[test]
    fn test_erase_gpt_critical_locked() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk_orig);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlocked_critical = false;
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("critical").unwrap(),
            critical: Critical::Yes,
            ..Default::default()
        }]));

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"erase:gpt/0");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            // Critical lock should have prevented GPT modification.
            make_expected_transport_out(&[b"FAILDevice is critical-locked", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        // Disk contents should be unchanged.
        assert_eq!(
            &storage[0].partition_io(None).unwrap().dev().io().storage.borrow().as_slice(),
            disk_orig
        );
    }

    #[test]
    fn test_erase_gpt_critical_unlocked() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk_orig);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlocked_critical = true;
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("critical").unwrap(),
            critical: Critical::Yes,
            ..Default::default()
        }]));

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"erase:gpt/0");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        // Disk contents should have changed.
        assert_ne!(
            &storage[0].partition_io(None).unwrap().dev().io().storage.borrow().as_slice(),
            disk_orig
        );
    }

    #[test]
    fn test_oem_erase_gpt() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // Erases the GPT on disk #0.
        listener.add_transport_input(b"erase:gpt/0");
        // Checks that we can no longer get partition info on disk #0.
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        // Checks that we can still get partition info on disk #1.
        listener.add_transport_input(b"getvar:partition-size:vendor_boot_a");
        listener.add_transport_input(b"getvar:partition-size:vendor_boot_b");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"FAILNotFound",
                b"FAILNotFound",
                b"OKAY0x1000",
                b"OKAY0x1800",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_oem_erase_gpt_fail_on_raw_blk() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw_0", vec![0u8; KiB!(1024)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"erase:gpt/0");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILBlock device is not for GPT", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    /// Helper for testing fastboot set_active in fuchsia A/B/R mode.
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_set_active_fuchsia_abr(slot_ch: char, slot: SlotIndex) {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"durable_boot", [0x00u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.os = Some(Os::Fuchsia);
        gbl_ops.disable_boot_control(Error::Unsupported);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        mark_slot_unbootable(&mut GblAbrOps(&mut gbl_ops), SlotIndex::A, UnbootableReason::None)
            .unwrap();
        mark_slot_unbootable(&mut GblAbrOps(&mut gbl_ops), SlotIndex::B, UnbootableReason::None)
            .unwrap();

        // Flash some data to `durable_boot` after A/B/R metadata. This is for testing that sync
        // storage is done first.
        let data = vec![0x55u8; KiB!(4) - ABR_DATA_SIZE];
        listener.add_transport_input(b"oem gbl-enable-async-task");
        listener.add_transport_input(format!("download:{:#x}", KiB!(4) - ABR_DATA_SIZE).as_bytes());
        listener.add_transport_input(&data);
        listener
            .add_transport_input(format!("flash:durable_boot//{:#x}", ABR_DATA_SIZE).as_bytes());
        // Issues set_active commands
        listener.add_transport_input(format!("set_active:{slot_ch}").as_bytes());
        listener.add_transport_input(b"continue");
        let res = block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));
        assert_eq!(res.last_set_active_slot, Some(slot_ch));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"DATA00000fe0",
                b"OKAY",
                b"INFOLaunched async task. Run \"oem gbl-sync-tasks\" to sync.",
                b"OKAY",
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(get_boot_slot(&mut GblAbrOps(&mut gbl_ops), true), (slot, false));
        // Verifies storage sync
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref()[ABR_DATA_SIZE..],
            data
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_set_active_fuchsia_abr_a() {
        test_run_gbl_fastboot_set_active_fuchsia_abr('a', SlotIndex::A);
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_set_active_fuchsia_abr_b() {
        test_run_gbl_fastboot_set_active_fuchsia_abr('b', SlotIndex::B);
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_set_active_fuchsia_abr_invalid_slot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"durable_boot", [0x00u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.os = Some(Os::Fuchsia);
        gbl_ops.disable_boot_control(Error::Unsupported);

        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[(b"set_active:r", b"FAILInvalid slot"), (b"continue", b"OKAY")],
        );
    }

    #[cfg(feature = "fuchsia")]
    fn fuchsia_abr_test_storage(abr_part: Option<&CStr>) -> FakeGblOpsStorage {
        let mut storage = FakeGblOpsStorage::default();
        if let Some(abr_part) = abr_part {
            storage.add_raw_device(abr_part, [0x00u8; KiB!(4)]);
        }
        storage.add_raw_device(c"zircon_a", [0x11u8; KiB!(4)]);
        storage.add_raw_device(c"zircon_b", [0x22u8; KiB!(8)]);
        storage.add_raw_device(c"zircon_r", [0x33u8; KiB!(12)]);
        storage.add_raw_device(c"fvm", [0x00u8; KiB!(4)]);
        storage
    }

    #[cfg(feature = "fuchsia")]
    fn fuchsia_abr_test_ops<'a>(
        storage: &'a FakeGblOpsStorage,
        boot_control_err: Error,
    ) -> FakeGblOps<'a, 'a> {
        let mut gbl_ops = FakeGblOps::new(storage);
        gbl_ops.os = Some(Os::Fuchsia);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.disable_boot_control(boot_control_err);
        gbl_ops
    }

    #[cfg(feature = "fuchsia")]
    fn fuchsia_abr_vendor_slot_vars() -> Vec<(Vec<CString>, CString)> {
        vec![
            custom_var_entry(&["slot-count"], "dont-care"),
            custom_var_entry(&["current-slot"], "dont-care"),
            custom_var_entry(&["slot-successful", "a"], "dont-care"),
            custom_var_entry(&["slot-unbootable", "a"], "dont-care"),
            custom_var_entry(&["slot-retry-count", "a"], "dont-care"),
        ]
    }

    #[cfg(feature = "fuchsia")]
    fn collect_getvar_all<'a>(gbl_ops: &mut impl GblOps<'a>) -> Vec<String> {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { boot_buffer: load_buffer.as_mut().into(), ..Default::default() },
        );
        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        logger.0
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_getvar_slots_fuchsia_abr_default_and_active() {
        let storage = fuchsia_abr_test_storage(Some(c"durable_boot"));
        let mut gbl_ops = fuchsia_abr_test_ops(&storage, Error::Unsupported);

        // Default uninitialized metadata: A active with 7 tries, B inactive with 7 tries,
        // R successful/bootable with no retry-count.
        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[
                (b"getvar:slot-count", b"OKAY2"),
                (b"getvar:current-slot", b"OKAYa"),
                (b"getvar:slot-successful:a", b"OKAYno"),
                (b"getvar:slot-unbootable:a", b"OKAYno"),
                (b"getvar:slot-retry-count:a", b"OKAY7"),
                (b"getvar:slot-successful:b", b"OKAYno"),
                (b"getvar:slot-unbootable:b", b"OKAYno"),
                (b"getvar:slot-retry-count:b", b"OKAY7"),
                (b"getvar:slot-successful:r", b"OKAYyes"),
                (b"getvar:slot-unbootable:r", b"OKAYno"),
                (b"getvar:slot-retry-count:r", b"FAILInvalid slot"),
                (b"getvar:slot-successful:c", b"FAILInvalid slot"),
                (b"getvar:has-slot:zircon", b"OKAYyes"),
                (b"getvar:has-slot:zircon_r", b"OKAYno"),
                (b"getvar:has-slot:fvm", b"OKAYno"),
                (b"set_active:b", b"OKAY"),
                (b"getvar:current-slot", b"OKAYb"),
                (b"continue", b"OKAY"),
            ],
        );

        // Mark B successful and verify reflected state.
        abr::mark_slot_successful(&mut GblAbrOps(&mut gbl_ops), SlotIndex::B, false).unwrap();
        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[
                (b"getvar:current-slot", b"OKAYb"),
                (b"getvar:slot-successful:b", b"OKAYyes"),
                (b"getvar:slot-unbootable:b", b"OKAYno"),
                (b"getvar:slot-retry-count:b", b"OKAY0"),
                (b"continue", b"OKAY"),
            ],
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_getvar_slots_fuchsia_abr_unbootable_fallback_to_r() {
        let storage = fuchsia_abr_test_storage(Some(c"durable_boot"));
        let mut gbl_ops = fuchsia_abr_test_ops(&storage, Error::Unsupported);

        // Mark both A and B unbootable -> current-slot falls back to `r`.
        mark_slot_unbootable(
            &mut GblAbrOps(&mut gbl_ops),
            SlotIndex::B,
            UnbootableReason::NoMoreTries,
        )
        .unwrap();
        mark_slot_unbootable(
            &mut GblAbrOps(&mut gbl_ops),
            SlotIndex::A,
            UnbootableReason::VerificationFailure,
        )
        .unwrap();
        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[
                (b"getvar:current-slot", b"OKAYr"),
                (b"getvar:slot-unbootable:a", b"OKAYyes"),
                (b"getvar:slot-retry-count:a", b"OKAY0"),
                (b"getvar:slot-unbootable:b", b"OKAYyes"),
                (b"getvar:slot-successful:r", b"OKAYyes"),
                (b"getvar:slot-unbootable:r", b"OKAYno"),
                (b"getvar:slot-retry-count:r", b"FAILInvalid slot"),
                (b"continue", b"OKAY"),
            ],
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_getvar_all_fuchsia_abr() {
        let storage = fuchsia_abr_test_storage(Some(c"durable_boot"));
        let mut gbl_ops = fuchsia_abr_test_ops(&storage, Error::Unsupported);
        gbl_ops.custom_fastboot_vars = fuchsia_abr_vendor_slot_vars();
        mark_slot_unbootable(
            &mut GblAbrOps(&mut gbl_ops),
            SlotIndex::B,
            UnbootableReason::NoMoreTries,
        )
        .unwrap();
        mark_slot_unbootable(
            &mut GblAbrOps(&mut gbl_ops),
            SlotIndex::A,
            UnbootableReason::VerificationFailure,
        )
        .unwrap();

        // Verify `getvar all` reports A/B slots, current-slot `r`, has-slot, and filters vendor
        // duplicates without enumerating slot `r`.
        let vars = collect_getvar_all(&mut gbl_ops);
        for expected in [
            "slot-count: 2",
            "current-slot: r",
            "slot-successful:a: no",
            "slot-unbootable:a: yes",
            "slot-retry-count:a: 0",
            "slot-successful:b: no",
            "slot-unbootable:b: yes",
            "slot-retry-count:b: 0",
            "has-slot:zircon: yes",
            "has-slot:zircon_r: no",
            "has-slot:fvm: no",
        ] {
            assert!(vars.iter().any(|v| v == expected), "missing `{expected}` in {vars:?}");
        }
        for forbidden in [
            "slot-successful:r: yes",
            "slot-unbootable:r: no",
            "slot-retry-count:r: 0",
            "slot-count: dont-care",
            "current-slot: dont-care",
            "slot-successful:a: dont-care",
            "slot-unbootable:a: dont-care",
            "slot-retry-count:a: dont-care",
        ] {
            assert!(!vars.iter().any(|v| v == forbidden), "unexpected `{forbidden}` in {vars:?}");
        }
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_fuchsia_abr_partition_resolution() {
        // Use legacy `misc` alias for A/B/R metadata.
        let storage = fuchsia_abr_test_storage(Some(c"misc"));
        let mut gbl_ops = fuchsia_abr_test_ops(&storage, Error::NotFound);

        // Resolve unslotted `zircon` via active ABR slot (`a` -> `b` -> `r`) and `_ab` to A+B only.
        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[
                (b"getvar:partition-size:zircon", b"OKAY0x1000"),
                (b"set_active:b", b"OKAY"),
                (b"getvar:partition-size:zircon", b"OKAY0x2000"),
                (b"erase:zircon_ab", b"OKAY"),
                (b"continue", b"OKAY"),
            ],
        );
        // The mock storage device erases data by flipping bits (`0x11 -> 0xee`, `0x22 -> 0xdd`).
        assert!(storage[1]
            .partition_io(None)
            .unwrap()
            .dev()
            .io()
            .storage()
            .iter()
            .all(|&b| b == !0x11u8));
        assert!(storage[2]
            .partition_io(None)
            .unwrap()
            .dev()
            .io()
            .storage()
            .iter()
            .all(|&b| b == !0x22u8));
        assert!(storage[3]
            .partition_io(None)
            .unwrap()
            .dev()
            .io()
            .storage()
            .iter()
            .all(|&b| b == 0x33));

        mark_slot_unbootable(&mut GblAbrOps(&mut gbl_ops), SlotIndex::A, UnbootableReason::None)
            .unwrap();
        mark_slot_unbootable(&mut GblAbrOps(&mut gbl_ops), SlotIndex::B, UnbootableReason::None)
            .unwrap();
        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[(b"getvar:partition-size:zircon", b"OKAY0x3000"), (b"continue", b"OKAY")],
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_fuchsia_abr_missing_metadata() {
        // Without `durable_boot` or `misc`, static slot-count / has-slot / invalid-slot rejection
        // still succeed without disk I/O, while metadata-dependent queries propagate `AbrError`.
        let storage = fuchsia_abr_test_storage(None);
        let mut gbl_ops = fuchsia_abr_test_ops(&storage, Error::Unsupported);
        gbl_ops.custom_fastboot_vars = fuchsia_abr_vendor_slot_vars();
        gbl_ops.custom_fastboot_vars.push(custom_var_entry(&["vendor-var"], "kept"));
        let expected_abr_err =
            format!("FAIL{}", Error::AbrError("Failed to find A/B/R metadata partition".into()));
        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[
                (b"getvar:slot-count", b"OKAY2"),
                (b"getvar:has-slot:zircon", b"OKAYyes"),
                (b"getvar:slot-successful:c", b"FAILInvalid slot"),
                (b"getvar:current-slot", expected_abr_err.as_bytes()),
                (b"getvar:slot-successful:a", expected_abr_err.as_bytes()),
                (b"continue", b"OKAY"),
            ],
        );

        // Verify `getvar all` probe_only filtering drops vendor duplicates of all slot variables
        // without performing ABR disk I/O, while preserving non-reserved vendor variables.
        let vars = collect_getvar_all(&mut gbl_ops);
        for expected in ["slot-count: 2", "has-slot:zircon: yes", "vendor-var: kept"] {
            assert!(vars.iter().any(|v| v == expected), "missing `{expected}` in {vars:?}");
        }
        for forbidden in [
            "slot-count: dont-care",
            "current-slot: dont-care",
            "slot-successful:a: dont-care",
            "slot-unbootable:a: dont-care",
            "slot-retry-count:a: dont-care",
        ] {
            assert!(!vars.iter().any(|v| v == forbidden), "unexpected `{forbidden}` in {vars:?}");
        }
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_fuchsia_boot_control_protocol_precedence() {
        // Present `durable_boot` with default A/B/R metadata (slot `a` active, 7 tries) alongside
        // a Boot Control protocol reporting slot `b` active and successful.
        let storage = fuchsia_abr_test_storage(Some(c"durable_boot"));
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.os = Some(Os::Fuchsia);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.slot_infos = vec![Ok(slot('a')), Ok(slot_successful('b'))];
        gbl_ops.current_slot = Some(Ok(1));

        check_fastboot_command_pairs(
            &mut gbl_ops,
            &[
                (b"getvar:slot-count", b"OKAY2"),
                (b"getvar:current-slot", b"OKAYb"),
                (b"getvar:slot-successful:b", b"OKAYyes"),
                (b"getvar:slot-successful:r", b"FAILInvalid slot"),
                (b"getvar:partition-size:zircon", b"OKAY0x2000"),
                (b"set_active:a", b"OKAY"),
                (b"getvar:current-slot", b"OKAYa"),
                (b"getvar:partition-size:zircon", b"OKAY0x1000"),
                (b"continue", b"OKAY"),
            ],
        );

        // `durable_boot` must remain untouched when Boot Control protocol handled `set_active`.
        let mut raw = [0u8; ABR_DATA_SIZE];
        gbl_ops.read_from_partition_sync("durable_boot", 0, &mut raw[..]).unwrap();
        assert_eq!(raw, [0u8; ABR_DATA_SIZE]);
    }

    #[test]
    fn test_run_gbl_fastboot_set_active_android() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.os = Some(Os::Android);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"getvar:current-slot");
        listener.add_transport_input(b"set_active:b");
        listener.add_transport_input(b"getvar:current-slot");
        listener.add_transport_input(b"continue");
        let res = block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAYa", b"OKAY", b"OKAYb", b"OKAY",]),
            "\nActual USB output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(res.last_set_active_slot, Some('b'));
    }

    #[test]
    fn test_run_gbl_fastboot_set_active_multichar_slot() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"set_active:ab");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILSlot suffix must be one character", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    fn test_fastboot_reboot(
        reboot_command: &[u8],
        expected_info: &[u8],
        expected_boot_mode: AndroidBootMode,
        expected_reboot_mode: RebootMode,
    ) {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);

        listener.add_transport_input(reboot_command);
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut load_buffer[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[expected_info, b"OKAY", b"FAILAborted", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        let bcb = read_bootloader_message(&mut gbl_ops).unwrap();
        assert_eq!(bcb.boot_mode(), Ok(expected_boot_mode));
        assert_eq!(gbl_ops.last_reboot_mode, Some(expected_reboot_mode));
        assert!(!gbl_ops.last_reboot_one_shot);
    }

    #[test]
    fn test_run_gbl_fastboot_reboot() {
        test_fastboot_reboot(
            b"reboot",
            b"INFORebooting...",
            AndroidBootMode::Normal,
            RebootMode::Normal,
        );
    }

    #[test]
    fn test_run_gbl_fastboot_bootloader() {
        test_fastboot_reboot(
            b"reboot-bootloader",
            b"INFORebooting to bootloader...",
            AndroidBootMode::BootloaderBootOnce,
            RebootMode::Bootloader,
        );
    }

    #[test]
    fn test_run_gbl_fastboot_reboot_fastboot() {
        test_fastboot_reboot(
            b"reboot-fastboot",
            b"INFORebooting to userspace fastboot...",
            AndroidBootMode::Fastboot,
            RebootMode::Fastboot,
        );
    }

    #[test]
    fn test_run_gbl_fastboot_reboot_recovery() {
        test_fastboot_reboot(
            b"reboot-recovery",
            b"INFORebooting to recovery...",
            AndroidBootMode::Recovery,
            RebootMode::Recovery,
        );
    }

    fn test_fastboot_reboot_without_misc(
        reboot_command: &[u8],
        expected_packets: &[&[u8]],
        expected_reboot_mode: RebootMode,
    ) {
        let storage = FakeGblOpsStorage::default();
        let mut gbl_ops = FakeGblOps::new(&storage);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);

        listener.add_transport_input(reboot_command);
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut load_buffer[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(expected_packets),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(gbl_ops.last_reboot_mode, Some(expected_reboot_mode));
        // `misc` is missing, so firmware is asked to report the boot mode once.
        assert_eq!(gbl_ops.last_reboot_one_shot, expected_reboot_mode != RebootMode::Normal);
    }

    #[test]
    fn test_run_gbl_fastboot_reboot_without_misc() {
        test_fastboot_reboot_without_misc(
            b"reboot",
            &[b"INFORebooting...", b"OKAY", b"FAILAborted", b"OKAY"],
            RebootMode::Normal,
        );
    }

    #[test]
    fn test_run_gbl_fastboot_bootloader_without_misc() {
        test_fastboot_reboot_without_misc(
            b"reboot-bootloader",
            &[
                b"INFOWarning: Failed to update misc BCB (PartitionNotFound)",
                b"INFORebooting to bootloader...",
                b"OKAY",
                b"FAILAborted",
                b"OKAY",
            ],
            RebootMode::Bootloader,
        );
    }

    #[test]
    fn test_run_gbl_fastboot_reboot_fastboot_without_misc() {
        test_fastboot_reboot_without_misc(
            b"reboot-fastboot",
            &[
                b"INFOWarning: Failed to update misc BCB (PartitionNotFound)",
                b"INFORebooting to userspace fastboot...",
                b"OKAY",
                b"FAILAborted",
                b"OKAY",
            ],
            RebootMode::Fastboot,
        );
    }

    #[test]
    fn test_run_gbl_fastboot_reboot_recovery_without_misc() {
        test_fastboot_reboot_without_misc(
            b"reboot-recovery",
            &[
                b"INFOWarning: Failed to update misc BCB (PartitionNotFound)",
                b"INFORebooting to recovery...",
                b"OKAY",
                b"FAILAborted",
                b"OKAY",
            ],
            RebootMode::Recovery,
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_fuchsia_reboot_bootloader_abr() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"durable_boot", [0x00u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.os = Some(Os::Fuchsia);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"reboot-bootloader");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"INFORebooting to bootloader...",
                b"OKAY",
                b"FAILAborted",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(get_and_clear_one_shot_bootloader(&mut GblAbrOps(&mut gbl_ops)), Ok(true));
        assert_eq!(gbl_ops.last_reboot_mode, Some(RebootMode::Bootloader));
        assert!(!gbl_ops.last_reboot_one_shot);
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_fuchsia_reboot_recovery_abr() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"durable_boot", [0x00u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.os = Some(Os::Fuchsia);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"reboot-recovery");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"INFORebooting to recovery...",
                b"OKAY",
                b"FAILAborted",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        // One shot recovery is set.
        assert_eq!(get_boot_slot(&mut GblAbrOps(&mut gbl_ops), true), (SlotIndex::R, false));
        assert_eq!(get_boot_slot(&mut GblAbrOps(&mut gbl_ops), true), (SlotIndex::A, false));
        assert_eq!(gbl_ops.last_reboot_mode, Some(RebootMode::Recovery));
        assert!(!gbl_ops.last_reboot_one_shot);
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_fuchsia_reboot_missing_abr_fails() {
        for cmd in [&b"reboot-bootloader"[..], b"reboot-recovery"] {
            let storage = FakeGblOpsStorage::default();
            let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.os = Some(Os::Fuchsia);
            let listener: SharedTestListener = Default::default();
            let (transports, tcp) = (&mut [&listener], &listener);

            listener.add_transport_input(cmd);
            listener.add_transport_input(b"continue");
            block_on(run_gbl_fastboot_stack::<3>(
                &mut gbl_ops,
                buffers,
                transports,
                Some(tcp),
                Default::default(),
            ));

            assert_eq!(listener.transport_out_queue().len(), 2);
            assert!(listener.transport_out_queue()[0].starts_with(b"FAIL"));
            assert_eq!(listener.transport_out_queue()[1].as_slice(), b"OKAY");
            assert_eq!(gbl_ops.last_reboot_mode, None);
        }
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_run_gbl_fastboot_fuchsia_reboot_fastboot_unsupported_preserves_misc() {
        // Legacy Fuchsia boards may store ABR metadata in `"misc"` (`&["misc", "durable_boot"]`).
        // `reboot-fastboot` must reject with `Unsupported` without touching `"misc"`.
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0xa5u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.os = Some(Os::Fuchsia);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        let mut load_buffer = AlignedBuffer::new(MiB!(8), KERNEL_ALIGNMENT);

        listener.add_transport_input(b"reboot-fastboot");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut load_buffer[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILUnsupported", b"OKAY"]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(gbl_ops.last_reboot_mode, None);
        let mut misc_bytes = vec![0u8; KiB!(4)];
        gbl_ops.read_from_partition_sync("misc", 0, &mut misc_bytes[..]).unwrap();
        assert_eq!(misc_bytes, vec![0xa5u8; KiB!(4)]);
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_legacy_fvm_partition_alias() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"fuchsia-fvm", [0x00u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.os = Some(Os::Fuchsia);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(format!("download:{:#x}", KiB!(4)).as_bytes());
        listener.add_transport_input(&[0xaau8; KiB!(4)]);
        listener.add_transport_input(b"flash:fvm");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"DATA00001000", b"OKAY", b"OKAY", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_async_flash_early_errors() {
        let sparse_raw = include_bytes!("../../testdata/sparse_test_raw.bin");
        let sparse = include_bytes!("../../testdata/sparse_test.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw", vec![0u8; sparse_raw.len() - 1]);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"oem gbl-enable-async-task");
        // Flashes an oversized image.
        listener.add_transport_input(format!("download:{:#x}", sparse_raw.len()).as_bytes());
        listener.add_transport_input(&vec![0xaau8; sparse_raw.len()]);
        listener.add_transport_input(b"flash:raw");
        // Flashes an oversized sparse image.
        listener.add_transport_input(format!("download:{:#x}", sparse.len()).as_bytes());
        listener.add_transport_input(sparse);
        listener.add_transport_input(b"flash:raw");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        // The out-of-range errors should be caught before async task is launched.
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"DATA0000e000",
                b"OKAY",
                b"FAILOutOfRange",
                b"DATA00006080",
                b"OKAY",
                b"FAILOutOfRange",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    fn test_fastboot_boot_slot(
        idx: u8,
        suffix: char,
        boot_buffer: &mut TestBootBuffer,
    ) -> (&[u8], &[u8], LoadedKernel<'_>, &mut [u8]) {
        let mut storage = FakeGblOpsStorage::default();
        let vbmeta = CString::new(format!("vbmeta_{suffix}")).unwrap();
        let vbmeta_img = read_test_data(format!("android/vbmeta_v2_{suffix}.img"));
        storage.add_raw_device(&vbmeta, vbmeta_img);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = default_test_gbl_ops(&storage);
        gbl_ops.current_slot = Some(Ok(idx));
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let data = read_test_data(format!("android/boot_v2_{suffix}.img"));
        listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
        listener.add_transport_input(&data);
        listener.add_transport_input(b"boot");
        listener.add_transport_input(b"continue");

        let res = block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: boot_buffer.get(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004000",
                b"OKAY",
                format!("INFOBoot image as Android slot {suffix}").as_bytes(),
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        split_loaded_android(res.loaded_image_info, boot_buffer.get()).unwrap()
    }

    #[test]
    fn test_fastboot_boot_slot_a() {
        let mut boot_buffer = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = test_fastboot_boot_slot(0, 'a', &mut boot_buffer);
        checks_loaded_v2_slot_a_unlocked_mode(ramdisk, kernel.raw());
    }

    #[test]
    fn test_fastboot_boot_slot_b() {
        let mut boot_buffer = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = test_fastboot_boot_slot(1, 'b', &mut boot_buffer);
        checks_loaded_v2_slot_b_unlocked_mode(ramdisk, kernel.raw());
    }

    #[test]
    fn test_fastboot_boot_reentrant() {
        // Tests that "fastboot boot" is reentrant valid.
        let mut storage = FakeGblOpsStorage::default();
        let vbmeta = CString::new("vbmeta_a").unwrap();
        let vbmeta_img = read_test_data("android/vbmeta_v4_v4_init_boot_a.img");
        storage.add_raw_device(&vbmeta, vbmeta_img);

        // Use preloaded buffers so that we can test that `GblOps::get_partition_buffer()` allows
        // backend to handle buffer acquire and release.
        let preloaded = [
            (LoadPartition::VendorKernelBoot, "android/vendor_kernel_boot_a.img"),
            (LoadPartition::VendorBoot, "android/vendor_boot_v4_a.img"),
            (LoadPartition::InitBoot, "android/init_boot_a.img"),
        ];
        let buffers = HashMap::<String, RefCell<Vec<u8>>>::from_iter(
            preloaded.iter().map(|(p, f)| (p.name().to_owned(), read_test_data(f).into())),
        );
        let get_partition_buffer_handler = |n: LoadPartition| {
            Ok(PartitionBuffer::Preloaded(into_refmut_bytes(
                buffers.get(n.name()).ok_or(Error::NotFound)?.borrow_mut(),
            )))
        };

        let mut gbl_ops = default_test_gbl_ops(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // "fastboot boot" should fail because the image data is invalid.
        let data = vec![0xAAu8; 100]; // Invalid data to force failure
        listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
        listener.add_transport_input(&data);
        listener.add_transport_input(b"boot");

        // "fastboot boot boot_no_ramdisk_v4_a.img", from the same state, should succeed.
        let data = read_test_data("android/boot_no_ramdisk_v4_a.img");
        listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
        listener.add_transport_input(&data);
        listener.add_transport_input(b"boot");
        listener.add_transport_input(b"continue");

        let mut boot_buffer = TestBootBuffer::new();
        let res = block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: boot_buffer.get(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000064",
                b"OKAY",
                b"FAILUnificationError(BufferTooSmall(None))",
                b"DATA00002000",
                b"OKAY",
                b"INFOBoot image as Android slot a",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        let (ramdisk, _, kernel, _) =
            split_loaded_android(res.loaded_image_info, boot_buffer.get()).unwrap();
        assert_eq!(kernel.raw(), read_test_data("android/kernel_a.img"));
        assert!(ramdisk.starts_with(
            &[
                read_test_data("android/vendor_ramdisk_a.img"),
                read_test_data("android/vendor_kernel_a.img"),
                read_test_data("android/generic_ramdisk_a.img"),
            ]
            .concat()
        ));
    }

    #[test]
    fn test_fastboot_no_channels() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = default_test_gbl_ops(&storage);
        let no_transports: &mut [&SharedTestListener] = &mut [];

        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            no_transports,
            None::<&SharedTestListener>,
            Default::default(),
        ));
    }

    #[test]
    fn test_fastboot_getvar_slot_count() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.slot_count = Some(Ok(123));
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"getvar:slot-count");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY123", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_upload() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);

        // Uploads 2k of data
        let mut data: &[u8] = &vec![0x55u8; KiB!(2)];
        let handler = &mut |out: &mut [u8]| {
            let to_read = min(out.len(), data.len());
            out[..to_read].clone_from_slice(&data[..to_read]);
            data = &data[to_read..];
            Ok((to_read, data.len()))
        };
        gbl_ops.get_staged_handler = Some(handler);

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"upload");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"INFOUploading 2048 bytes...",
                b"DATA00000800",
                &vec![0x55u8; 1024],
                &vec![0x55u8; 1024],
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_upload_recycle_download_buffer() {
        let storage = FakeGblOpsStorage::default();
        // Provides only 1 download buffer to test recycling.
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);

        // Uploads 2k of data
        let mut data: &[u8] = &vec![0x55u8; KiB!(2)];
        let handler = &mut |out: &mut [u8]| {
            let to_read = min(out.len(), data.len());
            out[..to_read].clone_from_slice(&data[..to_read]);
            data = &data[to_read..];
            Ok((to_read, data.len()))
        };
        gbl_ops.get_staged_handler = Some(handler);

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"download:0x400");
        listener.add_transport_input(&[0xaau8; 0x400]);
        listener.add_transport_input(b"upload");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000400",
                b"OKAY",
                b"INFOA previous download is discarded.",
                b"INFOUploading 2048 bytes...",
                b"DATA00000800",
                &vec![0x55u8; 1024],
                &vec![0x55u8; 1024],
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_upload_no_data() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);

        let handler = &mut |_: &mut [u8]| Ok((0, 0));
        gbl_ops.get_staged_handler = Some(handler);

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"upload");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILNo data staged.", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_upload_size_overflows() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);

        let handler = &mut |_: &mut [u8]| Ok((0, 0x80000000));
        gbl_ops.get_staged_handler = Some(handler);

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"upload");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILCannot upload more than 0x7fffffff bytes of data",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_upload_inconsistent_data_size() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);

        // Returns a `remains` that always equals 10.
        let handler = &mut |_: &mut [u8]| Ok((1, 10));
        gbl_ops.get_staged_handler = Some(handler);

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"upload");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"INFOUploading 10 bytes...",
                b"DATA0000000a",
                b"\0\0\0\0\0\0\0\0\0\0",
                b"FAILStaged data size changed when uploading",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_fastboot_flashing_lock_unlock() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlocked_critical = true;
        gbl_ops.avb_device_status.is_unlockable = true;
        let fdr_counter = CounterCallback::new();
        let mut fdr_handler = fdr_counter.handler();
        gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"flashing lock");
        listener.add_transport_input(b"flashing unlock");
        listener.add_transport_input(b"flashing lock_critical");
        listener.add_transport_input(b"flashing unlock_critical");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY", b"OKAY", b"OKAY", b"OKAY", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(
            gbl_ops.write_lock_state_traces,
            vec![
                (LockType::Device, LockState::Locked),
                (LockType::Device, LockState::Unlocked),
                (LockType::Critical, LockState::Locked),
                (LockType::Critical, LockState::Unlocked),
            ]
        );

        // We should have FDR'd twice, on device lock/unlock. See below for a more targeted
        // test of FDR behavior, but this is useful as an end-to-end check with the full command
        // processing loop.
        assert_eq!(fdr_counter.count(), 2);
    }

    #[test]
    fn test_fastboot_flashing_lock_unlock_no_wipe_without_change() {
        const INITIAL_CONTENTS: [u8; KiB!(4)] = [0x11u8; KiB!(4)];
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"userdata", INITIAL_CONTENTS);
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        // Locked and not unlockable.
        let mut gbl_ops = FakeGblOps::new(&storage);
        let fdr_counter = CounterCallback::new();
        let mut fdr_handler = fdr_counter.handler();
        gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("userdata").unwrap(),
            fdr: Fdr::Yes,
            ..Default::default()
        }]));
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"flashing lock");
        listener.add_transport_input(b"flashing unlock");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILAlready locked",
                b"FAILFlashing unlock is not allowed",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &INITIAL_CONTENTS
        );
        assert!(gbl_ops.write_lock_state_traces.is_empty());
        assert_eq!(fdr_counter.count(), 0);
        assert!(!gbl_ops.avb_device_status.is_unlocked);
    }

    #[test]
    fn test_fastboot_flashing_critical_unchanged_fails() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlocked_critical = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"flashing unlock_critical");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILAlready unlocked", b"OKAY"]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert!(gbl_ops.write_lock_state_traces.is_empty());
    }

    #[test]
    fn test_fastboot_flashing_unlock_critical_prohibited() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        // Device unlocked, critical locked, not unlockable.
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"flashing unlock_critical");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"FAILFlashing unlock is not allowed", b"OKAY"]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert!(gbl_ops.write_lock_state_traces.is_empty());
    }

    #[test]
    fn test_fastboot_flashing_lock_unlock_fdr() {
        const INITIAL_CONTENTS: [u8; KiB!(4)] = [0x11u8; KiB!(4)];
        // `RamBlockIo` simulates erase by flipping all bits, !0x11 (initial) = 0xEE.
        const ERASED_CONTENTS: [u8; KiB!(4)] = [0xEEu8; KiB!(4)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"userdata", INITIAL_CONTENTS);
        // It's not common for FDR partitions to be slotted, but if a device ever does want this
        // we should handle it properly and wipe both.
        storage.add_raw_device(c"metadata_a", INITIAL_CONTENTS);
        storage.add_raw_device(c"metadata_b", INITIAL_CONTENTS);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlockable = true;
        let fdr_counter = CounterCallback::new();
        let mut fdr_handler = fdr_counter.handler();
        gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);
        // Mark "userdata" and "metadata" as FDR-linked.
        gbl_ops.avb_partition_attributes = Some(Ok(vec![
            SpecializedPartition {
                name: PartitionName::try_from("userdata").unwrap(),
                fdr: Fdr::Yes,
                ..Default::default()
            },
            SpecializedPartition {
                name: PartitionName::try_from("metadata").unwrap(),
                fdr: Fdr::Yes,
                ..Default::default()
            },
        ]));
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        // Unlock the device.
        block_on(gbl_fb.flashing_write_lock_state(LockType::Device, LockState::Unlocked, &resp))
            .unwrap();
        // We should have erased FDR partitions, triggered FDR, and unlocked.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &ERASED_CONTENTS
        );
        assert_eq!(
            storage[1].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &ERASED_CONTENTS
        );
        assert_eq!(
            storage[2].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &ERASED_CONTENTS
        );
        assert_eq!(fdr_counter.count(), 1);
        assert!(gbl_fb.gbl_ops.avb_device_status.is_unlocked);

        // Re-lock the device.
        block_on(gbl_fb.flashing_write_lock_state(LockType::Device, LockState::Locked, &resp))
            .unwrap();
        // We should have erased FDR partitions, triggered FDR, and unlocked.
        // Since "erasing" in tests flips the bits, we should be back to the initial contents.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &INITIAL_CONTENTS
        );
        assert_eq!(
            storage[1].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &INITIAL_CONTENTS
        );
        assert_eq!(
            storage[2].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &INITIAL_CONTENTS
        );
        assert_eq!(fdr_counter.count(), 2);
        assert!(!gbl_fb.gbl_ops.avb_device_status.is_unlocked);
    }

    #[test]
    fn test_fastboot_flashing_lock_unlock_critical_no_fdr() {
        const INITIAL_CONTENTS: [u8; KiB!(4)] = [0x11u8; KiB!(4)];
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 2]);
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"userdata", INITIAL_CONTENTS);
        let mut gbl_ops = FakeGblOps::new(&storage);
        let fdr_counter = CounterCallback::new();
        let mut fdr_handler = fdr_counter.handler();
        gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);
        // Mark "userdata" as FDR-linked.
        gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
            name: PartitionName::try_from("userdata").unwrap(),
            fdr: Fdr::Yes,
            ..Default::default()
        }]));
        // Device must be unlocked to change critical lock state.
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlockable = true;

        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &dl_buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        // Unlock critical.
        block_on(gbl_fb.flashing_write_lock_state(LockType::Critical, LockState::Unlocked, &resp))
            .unwrap();
        // Changing the critical lock state should not modify FDR partitions or trigger FDR.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &INITIAL_CONTENTS
        );
        assert_eq!(fdr_counter.count(), 0);

        // Re-lock critical.
        block_on(gbl_fb.flashing_write_lock_state(LockType::Critical, LockState::Locked, &resp))
            .unwrap();
        // Changing the critical lock state should not modify FDR partitions or trigger FDR.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &INITIAL_CONTENTS
        );
        assert_eq!(fdr_counter.count(), 0);
    }

    #[test]
    fn test_fastboot_command_exec_custom_impl() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut download_trace = vec![];
        let mut handler = |cmd: Vec<String>, download: &mut [u8], download_used: usize| {
            assert_eq!(download.len(), download_used);
            download_trace.push(download.to_vec());
            match cmd.join(":").as_str() {
                "flash custom_test_okay" => Ok(CommandExecType::CustomImpl),
                "flash custom_test_fail" => Ok(CommandExecType::CustomImpl),
                _ => Ok(CommandExecType::DefaultImpl),
            }
        };
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.command_exec_send_messages = vec![
            vec![
                SenderMessage::Info("okay info 1".to_string()),
                SenderMessage::Info("okay info 2".to_string()),
                SenderMessage::Okay("ok".to_string()),
            ],
            vec![
                SenderMessage::Info("fail info".to_string()),
                SenderMessage::Fail("fail".to_string()),
            ],
        ]
        .into();
        gbl_ops.fastboot_command_exec_handler = Some(&mut handler);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"flash custom_test_okay");
        listener.add_transport_input(b"flash custom_test_fail");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"INFOokay info 1",
                b"INFOokay info 2",
                b"OKAYok",
                b"INFOfail info",
                b"FAILfail",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(download_trace, vec![vec![], vec![], vec![]]);
    }

    #[test]
    fn test_fastboot_command_exec_custom_no_reply() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut download_trace = vec![];
        let mut handler = |cmd: Vec<String>, download: &mut [u8], download_used: usize| {
            assert_eq!(download.len(), download_used);
            download_trace.push(download.to_vec());
            match cmd.join(":").as_str() {
                "flash custom_test_no_reply" => Ok(CommandExecType::CustomImpl),
                _ => Ok(CommandExecType::DefaultImpl),
            }
        };
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.fastboot_command_exec_handler = Some(&mut handler);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"flash custom_test_no_reply");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(download_trace, vec![vec![], vec![]]);
    }

    #[test]
    fn test_fastboot_command_exec() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        const BUFFER_SIZE: usize = KiB!(2);
        let buffers = vec![Some(vec![0u8; BUFFER_SIZE]); 1];
        let mut download_trace: Vec<(Vec<u8>, usize)> = vec![];
        let mut handler = |cmd: Vec<String>, download: &mut [u8], download_used: usize| {
            download_trace.push((download.to_vec(), download_used));
            match cmd.join(":").as_str() {
                "flash not_allowed" => Ok(CommandExecType::Prohibited),
                _ => Ok(CommandExecType::DefaultImpl),
            }
        };
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.fastboot_command_exec_handler = Some(&mut handler);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        let download_data = &[0xaau8; 0x400];
        listener.add_transport_input(format!("download:{:#x}", download_data.len()).as_bytes());
        listener.add_transport_input(download_data);
        listener.add_transport_input(b"flash:boot_a");
        // Fails due to permission.
        listener.add_transport_input(b"flash not_allowed");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000400",
                b"OKAY",
                b"OKAY",
                b"FAILCommand not allowed.",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        let mut expected_download_data_buffer = vec![0u8; BUFFER_SIZE];
        expected_download_data_buffer[..download_data.len()].copy_from_slice(download_data);
        assert_eq!(
            download_trace,
            vec![
                (vec![], 0),
                (expected_download_data_buffer.to_vec(), download_data.len()),
                (vec![], 0),
                (vec![], 0),
            ]
        );
    }

    #[test]
    fn test_fastboot_command_exec_locked() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        const BUFFER_SIZE: usize = KiB!(2);
        let buffers = vec![Some(vec![0u8; BUFFER_SIZE]); 1];
        let mut handler = |cmd: Vec<String>, _download: &mut [u8], _download_used: usize| match cmd
            .join(":")
            .as_str()
        {
            "flash:allowed_when_locked" => Ok(CommandExecType::CustomImpl),
            _ => Ok(CommandExecType::DefaultImpl),
        };
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = false;
        gbl_ops.command_exec_send_messages =
            vec![vec![], vec![], vec![SenderMessage::Okay("".to_string())]].into();
        gbl_ops.fastboot_command_exec_handler = Some(&mut handler);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        let download_data = &[0xaau8; 0x400];
        listener.add_transport_input(format!("download:{:#x}", download_data.len()).as_bytes());
        listener.add_transport_input(download_data);
        // DefaultImpl falls through to standard flash handler, which is blocked when locked.
        listener.add_transport_input(b"flash:boot_a");
        // CustomImpl override succeeds even when device is locked.
        listener.add_transport_input(b"flash:allowed_when_locked");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000400",
                b"OKAY",
                b"FAILDevice is locked",
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_fastboot_command_exec_protected_commands() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"vendor_boot_a", [0x5au8; KiB!(4)]);
        storage.add_raw_device(c"frp", [0xeeu8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(4)]); 1];
        let mut handler = |cmd: Vec<String>, _download: &mut [u8], _download_used: usize| {
            let cmd_slices: Vec<&str> = cmd.iter().map(String::as_str).collect();
            match cmd_slices.as_slice() {
                ["fetch", part, _, _]
                    if ["super", "vendor_boot", "vendor_boot_a", "vendor_boot_b"]
                        .contains(part) =>
                {
                    Ok(CommandExecType::DefaultImpl)
                }
                ["fetch", "override_attempt", _, _] => Ok(CommandExecType::CustomImpl),
                ["fetch", ..] => Ok(CommandExecType::Prohibited),
                _ => Ok(CommandExecType::DefaultImpl),
            }
        };
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.fastboot_command_exec_handler = Some(&mut handler);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"fetch:vendor_boot_a:0:10");
        listener.add_transport_input(b"fetch:frp:0:10");
        listener.add_transport_input(b"fetch:/0:0:10");
        listener.add_transport_input(b"fetch:override_attempt:0:10");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"INFOUploading 16 bytes...",
                b"DATA00000010",
                &[0x5au8; 0x10],
                b"OKAY",
                b"FAILCommand not allowed.",
                b"FAILCommand not allowed.",
                b"FAILInternal error: firmware attempted to override a protected command",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_fastboot_command_exec_custom_flash_erase_gpt_sync() {
        fn build_4k_gpt_image(parts: &[(&str, u64)]) -> Vec<u8> {
            let disk = TestGblDisk::new_gpt(
                Disk::new_ram_alloc(KiB!(4), KiB!(4), vec![0u8; KiB!(128)]).unwrap(),
                new_gpt_max(),
            );
            let mut builder = disk.gpt_builder().unwrap();
            for (idx, (name, size)) in parts.iter().enumerate() {
                let uid = [u8::try_from(idx + 1).unwrap(); GPT_GUID_LEN];
                builder.add(name, [1u8; GPT_GUID_LEN], uid, 0, Some(*size)).unwrap();
            }
            block_on(builder.persist()).unwrap();
            let mut img = vec![0u8; KiB!(128)];
            block_on(disk.partition_io(None).unwrap().read(0, &mut img[..])).unwrap();
            img
        }

        fn write_disk(s: &FakeGblOpsStorage, idx: usize, off: u64, mut data: Vec<u8>) {
            block_on(s[idx].partition_io(None).unwrap().write(off, &mut data)).unwrap();
        }

        let disk0_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let ufs_gpt_v1 = build_4k_gpt_image(&[("ufs_4k_a", 0x2000), ("ufs_4k_b", 0x3000)]);
        let ufs_gpt_v2 =
            build_4k_gpt_image(&[("pad", 0x1000), ("ufs_4k_a", 0x2000), ("ufs_4k_b", 0x3000)]);

        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk0_orig);
        storage.add_raw_device(c"raw_0", [0u8; KiB!(4)]);
        // Blank 4K-sector UFS LUNs: #2 is populated via custom flash, #3 stays unformatted.
        for _ in 0..2 {
            storage.0.push(TestGblDisk::new_gpt(
                Disk::new_ram_alloc(KiB!(4), KiB!(4), vec![0u8; KiB!(128)]).unwrap(),
                new_gpt_max(),
            ));
        }

        let mut handler =
            |cmd: Vec<String>, download: &mut [u8], used: usize| match cmd.join(":").as_str() {
                "flash:partition:0" => {
                    write_disk(&storage, 2, 0, download[..used].to_vec());
                    Ok(CommandExecType::CustomImpl)
                }
                "flash:bootloader" => {
                    write_disk(&storage, 2, 0, ufs_gpt_v2.clone());
                    Ok(CommandExecType::CustomImpl)
                }
                "erase:gpt" => {
                    let mut erased = disk0_orig.to_vec();
                    erased[512..][..512].fill(0);
                    erased.last_chunk_mut::<512>().unwrap().fill(0);
                    write_disk(&storage, 0, 0, erased);
                    Ok(CommandExecType::CustomImpl)
                }
                _ => Ok(CommandExecType::DefaultImpl),
            };

        let buffers = vec![Some(vec![0u8; KiB!(32)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.fastboot_command_exec_handler = Some(&mut handler);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // 24 KiB primary-GPT-only 4K UFS image (MBR + primary header + 128 entries).
        listener.add_transport_input(format!("download:{:#x}", KiB!(24)).as_bytes());
        listener.add_transport_input(&ufs_gpt_v1[..KiB!(24)]);
        listener.add_transport_input(b"flash:partition:0");
        listener.add_transport_input(b"getvar:partition-size:ufs_4k_a");
        listener.add_transport_input(b"getvar:partition-size:ufs_4k_b");
        // Custom `flash:bootloader` shifts `ufs_4k_a` from LBA 6 (0x6000) to LBA 7 (0x7000).
        listener.add_transport_input(b"flash:bootloader");
        listener.add_transport_input(format!("download:{:#x}", KiB!(4)).as_bytes());
        listener.add_transport_input(&[0x5au8; KiB!(4)]);
        listener.add_transport_input(b"flash:ufs_4k_a");
        // Custom `erase:gpt` wipes Disk #0 without affecting Disk #2.
        listener.add_transport_input(b"erase:gpt");
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"getvar:partition-size:ufs_4k_a");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00006000",
                b"OKAY",
                b"OKAY",
                b"OKAY0x2000",
                b"OKAY0x3000",
                b"OKAY",
                b"DATA00001000",
                b"OKAY",
                b"OKAY",
                b"OKAY",
                b"FAILNotFound",
                b"OKAY0x2000",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        let mut old_and_new_lba = vec![0u8; KiB!(8)];
        block_on(storage[2].partition_io(None).unwrap().read(0x6000, &mut old_and_new_lba[..]))
            .unwrap();
        assert_eq!(&old_and_new_lba[..KiB!(4)], &[0u8; KiB!(4)], "Old ufs_4k_a LBA overwritten");
        assert_eq!(
            &old_and_new_lba[KiB!(4)..],
            &[0x5au8; KiB!(4)],
            "Updated ufs_4k_a LBA missing flash payload"
        );
    }

    #[cfg(feature = "gbl_dev")]
    #[test]
    fn test_oem_sync_gpt() {
        let disk_orig = include_bytes!("../../../libstorage/test/gpt_test_1.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(disk_orig);
        storage[0].get_blk_io().set_blocking(true);
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"oem gbl-enable-async-task");
        // Erase the primary and secondary header.
        let mut disk = disk_orig.to_vec();
        disk[512..][..512].fill(0);
        disk.last_chunk_mut::<512>().unwrap().fill(0);
        listener.add_transport_input(format!("download:{:#x}", disk.len()).as_bytes());
        listener.add_transport_input(&disk);
        listener.add_transport_input(b"flash:/0");
        // Fails because GPT header has been erased.
        listener.add_transport_input(b"oem gbl-sync-gpt 0");
        // Can no longer get partition info on block 0, while block 1 is unaffected.
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        listener.add_transport_input(b"oem gbl-partition-info");
        // Flashes the primary header to restore (including the first MBR block).
        listener.add_transport_input(format!("download:{:#x}", 1024).as_bytes());
        listener.add_transport_input(&disk_orig[..1024]);
        listener.add_transport_input(b"flash:/0");
        listener.add_transport_input(b"oem gbl-sync-gpt 0");
        // Can get partition info again.
        listener.add_transport_input(b"getvar:partition-size:boot_a");
        listener.add_transport_input(b"getvar:partition-size:boot_b");
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"DATA00010000",
                b"OKAY",
                b"INFOLaunched async task. Run \"oem gbl-sync-tasks\" to sync.",
                b"OKAY",
                b"INFOGPT sync waiting on 1 I/O task(s)",
                b"FAILGptError(\n    IncorrectMagic(\n        0,\n    ),\n)",
                b"FAILNotFound",
                b"FAILNotFound",
                b"INFO<block ID>: <partition>, <range>, <size>",
                b"INFO1: vendor_boot_a, [0x4400, 0x5400), 0x1000",
                b"INFO1: vendor_boot_b, [0x5400, 0x6c00), 0x1800",
                b"OKAY",
                b"DATA00000400",
                b"OKAY",
                b"OKAY",
                b"INFOGPT sync waiting on 1 I/O task(s)",
                b"OKAY",
                b"OKAY0x2000",
                b"OKAY0x3000",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_oem_sync_gpt_invalid_input() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_raw_device(c"raw_0", [0u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        listener.add_transport_input(b"oem gbl-sync-gpt");
        listener.add_transport_input(b"oem gbl-sync-gpt  ");
        listener.add_transport_input(b"oem gbl-sync-gpt  zzz");
        listener.add_transport_input(b"oem gbl-sync-gpt 0  extra");
        listener.add_transport_input(b"oem gbl-sync-gpt 2");
        listener.add_transport_input(b"oem gbl-sync-gpt 1");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILMissing block device ID",
                b"FAILMissing block device ID",
                b"FAILInvalid hex string",
                b"FAILToo many arguments",
                b"FAILInvalid block index",
                b"FAILBlock device is not for GPT",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_gbl_oem_dump_partition_info() {
        let mut storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_raw_device(c"raw_0", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_1", [0x55u8; KiB!(8)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"oem gbl-partition-info");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"INFO<block ID>: <partition>, <range>, <size>",
                b"INFO0: boot_a, [0x4400, 0x6400), 0x2000",
                b"INFO0: boot_b, [0x6400, 0x9400), 0x3000",
                b"INFO1: vendor_boot_a, [0x4400, 0x5400), 0x1000",
                b"INFO1: vendor_boot_b, [0x5400, 0x6c00), 0x1800",
                b"INFO2: raw_0, [0x0, 0x1000), 0x1000",
                b"INFO3: raw_1, [0x0, 0x2000), 0x2000",
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_gbl_getvar_slotted_partition() {
        let mut storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_2.bin"));
        storage.add_raw_device(c"raw_a", [0xaau8; KiB!(4)]);
        storage.add_raw_device(c"raw_b", [0x55u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.current_slot = Some(Ok(1));
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"getvar:partition-size:boot_ab");
        listener.add_transport_input(b"getvar:partition-size:raw_ab");
        listener.add_transport_input(b"getvar:partition-size:boot");
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILSlotted partitions have different sizes: 0x2000 vs 0x3000",
                b"OKAY0x1000",
                b"OKAY0x3000",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    fn gbl_getvar_unlocked_test_helper(command: &str, status: AvbDeviceStatus, expected_str: &str) {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        *gbl_ops.avb_device_status = status;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(command.as_bytes());
        listener.add_transport_input(b"continue");
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[expected_str.as_bytes(), b"OKAY"]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_gbl_getvar_unlocked_device_unlocked() {
        gbl_getvar_unlocked_test_helper(
            "getvar:unlocked",
            AvbDeviceStatus { is_unlocked: true, ..Default::default() },
            "OKAYyes",
        );
    }

    #[test]
    fn test_gbl_getvar_unlocked_device_locked() {
        gbl_getvar_unlocked_test_helper(
            "getvar:unlocked",
            AvbDeviceStatus { is_unlocked: false, ..Default::default() },
            "OKAYno",
        );
    }

    #[test]
    fn test_gbl_getvar_unlocked_critical_unlocked() {
        gbl_getvar_unlocked_test_helper(
            "getvar:unlocked-critical",
            AvbDeviceStatus { is_unlocked_critical: true, ..Default::default() },
            "OKAYyes",
        );
    }

    #[test]
    fn test_gbl_getvar_unlocked_critical_locked() {
        gbl_getvar_unlocked_test_helper(
            "getvar:unlocked-critical",
            AvbDeviceStatus { is_unlocked_critical: false, ..Default::default() },
            "OKAYno",
        );
    }

    #[test]
    fn test_gbl_oem_add_cmdline_bootconfig() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"oem gbl-add-cmdline");
        listener.add_transport_input(b"oem gbl-add-bootconfig");
        listener.add_transport_input(b"oem gbl-add-cmdline arg0=val0");
        listener.add_transport_input(b"oem gbl-add-bootconfig arg1=val2");
        listener.add_transport_input(b"oem gbl-add-cmdline arg2=val2");
        listener.add_transport_input(b"oem gbl-add-bootconfig arg3=val3");
        let download_data = b"some test data";
        listener.add_transport_input(format!("download:{:#x}", download_data.len()).as_bytes());
        listener.add_transport_input(download_data);
        listener.add_transport_input(b"oem gbl-add-staged-data"); // Failed. Missing tag.
        listener.add_transport_input(b"oem gbl-add-staged-data test");
        listener.add_transport_input(b"continue");
        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILMissing cmdline arg",
                b"FAILMissing bootconfig arg",
                b"OKAY",
                b"OKAY",
                b"OKAY",
                b"OKAY",
                b"DATA0000000e",
                b"OKAY",
                b"FAILMissing tag",
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        let container = BootItemContainer::new(&mut general[..]);
        assert_eq!(
            container
                .iter()
                .map(|(i, v)| (i, String::from_utf8(v.to_vec()).unwrap()))
                .collect::<Vec<_>>(),
            vec![
                (BootItem::Cmdline, "arg0=val0".into()),
                (BootItem::Bootconfig, "arg1=val2".into()),
                (BootItem::Cmdline, "arg2=val2".into()),
                (BootItem::Bootconfig, "arg3=val3".into()),
                (BootItem::Bootconfig, "gbl.blob.test=c29tZSB0ZXN0IGRhdGE=".into()),
            ]
        );
    }

    #[test]
    fn test_gbl_oem_add_cmdline_bootconfig_fail_whiled_locked() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = false;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        listener.add_transport_input(b"oem gbl-add-cmdline arg0=val0");
        listener.add_transport_input(b"oem gbl-add-bootconfig arg1=val2");
        let download_data = b"some test data";
        listener.add_transport_input(format!("download:{:#x}", download_data.len()).as_bytes());
        listener.add_transport_input(download_data);
        listener.add_transport_input(b"oem gbl-add-staged-data test");
        listener.add_transport_input(b"continue");
        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILDevice is locked",
                b"FAILDevice is locked",
                b"DATA0000000e",
                b"OKAY",
                b"FAILDevice is locked",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(BootItemContainer::new(&mut general[..]).iter().next(), None);
    }

    #[test]
    fn test_gbl_fastboot_disconnection() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"raw", [0u8; KiB!(2)]);
        let buffers = vec![Some(vec![0u8; KiB!(2)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let mut transport_out_err = |v: &[u8]| -> Result<(), Error> {
            // The response is from "getvar:partition-size:raw"
            if v == b"OKAY0x800" {
                return Err(Error::Disconnected);
            }
            // Data uploaded by '"fetch:raw:0:0x800"
            if v[0] == 0x55 {
                return Err(Error::Disconnected);
            }
            Ok(())
        };
        let listener: SharedTestListener = Default::default();
        listener.lock().transport_out_err = Some(&mut transport_out_err);
        let (transports, tcp) = (&mut [&listener], &listener);

        // Download interrupted
        listener.add_transport_input(format!("download:{:#x}", KiB!(2)).as_bytes());
        listener.add_transport_input(&[0x55u8; KiB!(1)]);
        listener.add_transport_err(Error::Disconnected);
        // Previous donwload failure shouldn't affect future commands or download.
        listener.add_transport_input(format!("download:{:#x}", KiB!(2)).as_bytes());
        listener.add_transport_input(&[0x55u8; KiB!(2)]);
        listener.add_transport_input(b"flash:raw");
        // Transport send error.
        listener.add_transport_input(b"getvar:partition-size:raw");
        // Transpor send error during data upload.
        listener.add_transport_input(b"fetch:raw:0:0x800");
        // Previous send error shouldn't affect future commands.
        listener.add_transport_input(b"continue");
        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000800",
                b"DATA00000800",
                b"OKAY",
                b"OKAY",
                b"INFOUploading 2048 bytes...",
                b"DATA00000800",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        // Verifies flashed image on raw.
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref(),
            [0x55u8; KiB!(2)]
        );
    }

    #[test]
    fn test_run_gbl_fastboot_multiple_transports() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let listener1: SharedTestListener = Default::default();
        let listener2: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener1, &listener2], &listener);

        listener1.add_transport_input(b"getvar:version-gbl");
        listener2.add_transport_input(b"oem test-oem");
        listener.add_tcp_input(b"FB01");
        listener.add_tcp_length_prefixed_input(b"getvar:max-download-size");
        listener.add_tcp_length_prefixed_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener1.transport_out_queue(),
            make_expected_transport_out(&[format!("OKAY{}", expected_version_gbl()).as_bytes()]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(
            listener2.transport_out_queue(),
            make_expected_transport_out(&[
                format!("INFO{}", FakeGblOps::GBL_OEM_CMD_INFO_MSG).as_bytes(),
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        assert_eq!(
            listener.tcp_out_queue(),
            make_expected_tcp_out(&[b"OKAY0x20000", b"OKAY"]),
            "\nActual TCP output:\n{}",
            listener.dump_tcp_out_queue()
        );
    }

    #[test]
    fn test_run_gbl_fastboot_tcp_no_transports() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (transports, tcp): (&mut [&SharedTestListener], _) = (&mut [], &listener);

        listener.add_tcp_input(b"FB01");
        listener.add_tcp_length_prefixed_input(b"getvar:max-download-size");
        listener.add_tcp_length_prefixed_input(b"continue");
        block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        assert_eq!(
            listener.tcp_out_queue(),
            make_expected_tcp_out(&[b"OKAY0x20000", b"OKAY"]),
            "\nActual TCP output:\n{}",
            listener.dump_tcp_out_queue()
        );
    }

    #[test]
    fn test_run_gbl_fastboot_no_transports() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(128)]); 2];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let transports: &mut [&SharedTestListener] = &mut [];
        let res = block_on(run_gbl_fastboot_stack::<3>(
            &mut gbl_ops,
            buffers,
            transports,
            None::<&SharedTestListener>,
            Default::default(),
        ));

        assert_eq!(res, Default::default());
    }

    #[test]
    fn test_gbl_fastboot_download_crc_check() {
        let storage = FakeGblOpsStorage::default();
        let buffers = vec![Some(vec![0u8; KiB!(2)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        let listener: SharedTestListener = Default::default();
        let (generic, tcp) = (&mut [&listener], &listener);

        // By default no crc check
        listener.add_transport_input(format!("download:{:#x}", KiB!(2)).as_bytes());
        listener.add_transport_input(&[0x55u8; KiB!(2)]);
        // Mismatched crc value
        listener.add_transport_input(b"oem gbl-set-download-crc 0");
        listener.add_transport_input(format!("download:{:#x}", KiB!(2)).as_bytes());
        listener.add_transport_input(&[0x55u8; KiB!(2)]);
        // "oem gbl-set-download-crc" takes effect only once.
        listener.add_transport_input(format!("download:{:#x}", KiB!(2)).as_bytes());
        listener.add_transport_input(&[0x55u8; KiB!(2)]);
        // Correct crc value.
        listener.add_transport_input(b"oem gbl-set-download-crc b47c63c1");
        listener.add_transport_input(format!("download:{:#x}", KiB!(2)).as_bytes());
        listener.add_transport_input(&[0x55u8; KiB!(2)]);
        // Canceled crc check.
        listener.add_transport_input(b"oem gbl-set-download-crc 0");
        listener.add_transport_input(b"oem gbl-unset-download-crc");
        listener.add_transport_input(format!("download:{:#x}", KiB!(2)).as_bytes());
        listener.add_transport_input(&[0x55u8; KiB!(2)]);
        listener.add_transport_input(b"continue");

        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            generic,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000800",
                b"OKAY",
                b"OKAY",
                b"DATA00000800",
                b"FAILCRC check failed. expected: 0x0, actual: 0xb47c63c1",
                b"DATA00000800",
                b"OKAY",
                b"OKAY",
                b"DATA00000800",
                b"OKAY",
                b"OKAY",
                b"OKAY",
                b"DATA00000800",
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual USB output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_gbl_stream_flash() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        let buffers = vec![Some(vec![0u8; KiB!(2)]); 1].into();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;

        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &buffers, boot_buffer);

        let resp: TestResponder = Default::default();
        let img = &[0x55u8; KiB!(2)];

        // Image fills download buffer, no offset.
        set_download(&mut gbl_fb, img);
        let cmd = "stream-flash:boot_a:0:0xb47c63c1".try_into().unwrap();
        assert!(block_on(gbl_fb.stream(cmd, &resp)).is_ok());
        assert_eq!(fetch(&mut gbl_fb, "boot_a".into(), 0, KiB!(2)).unwrap(), img);

        // Image fills download buffer, nonzero offset.
        set_download(&mut gbl_fb, img);
        let offset_cmd = "stream-flash:boot_a:0x400:0xb47c63c1".try_into().unwrap();
        assert!(block_on(gbl_fb.stream(offset_cmd, &resp)).is_ok());
        assert_eq!(fetch(&mut gbl_fb, "boot_a".into(), 0x400, KiB!(2)).unwrap(), img);

        // Image does not fill download buffer.
        let new_img = &[0xFFu8; KiB!(1)];
        set_download(&mut gbl_fb, new_img);
        let cmd = "stream-flash:boot_a:0:0xb83afff4".try_into().unwrap();
        assert!(block_on(gbl_fb.stream(cmd, &resp)).is_ok());
        assert_eq!(fetch(&mut gbl_fb, "boot_a".into(), 0, new_img.len()).unwrap(), new_img);
        assert_eq!(
            fetch(&mut gbl_fb, "boot_a".into(), new_img.len(), KiB!(2) - new_img.len()).unwrap(),
            img[..img.len() - new_img.len()]
        );

        // Bad checksum
        set_download(&mut gbl_fb, img);
        let bad_checksum_cmd = "stream-flash:boot_a:0:0xDEADBEEF".try_into().unwrap();
        assert_eq!(
            block_on(gbl_fb.stream(bad_checksum_cmd, &resp)),
            Err(GblFastbootError::ChecksumMismatch { expected: 0xdeadbeef, actual: 0xb47c63c1 })
        );

        set_download(&mut gbl_fb, img);
        let bad_offset_cmd = "stream-flash:boot_a:0xFFFFFF:0xb47c63c1".try_into().unwrap();
        assert_eq!(block_on(gbl_fb.stream(bad_offset_cmd, &resp)), Err(Error::OutOfRange.into()));

        set_download(&mut gbl_fb, img);
        let bad_partition_cmd = "stream-flash:boot_d:0:0xb47c63c1".try_into().unwrap();
        assert_eq!(
            block_on(gbl_fb.stream(bad_partition_cmd, &resp)),
            Err(Error::PartitionNotFound.into())
        );
    }

    fn gbl_stream_fill_test_helper(fill_size: usize, offset: usize) {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        let buffers = vec![Some(vec![0u8; KiB!(2)]); 1].into();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;

        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &buffers, boot_buffer);
        let resp: TestResponder = Default::default();

        let expected_data = vec![0xF005500Fu32; fill_size / size_of::<u32>()];
        let cmd = format!("stream-fill:boot_b:{:x}:{:x}:0xF005500F", offset, fill_size);

        assert!(block_on(gbl_fb.stream(cmd.as_str().try_into().unwrap(), &resp)).is_ok());
        assert_eq!(
            fetch(&mut gbl_fb, "boot_b".into(), offset, fill_size).unwrap(),
            expected_data.as_bytes()
        );
    }

    #[test]
    fn test_gbl_stream_fill() {
        gbl_stream_fill_test_helper(KiB!(2), 0);
    }

    #[test]
    fn test_gbl_stream_fill_bigger_than_download_buffer() {
        gbl_stream_fill_test_helper(KiB!(8), 0);
    }

    #[test]
    fn test_gbl_stream_fill_smaller_than_download_buffer() {
        gbl_stream_fill_test_helper(512, 0);
    }

    #[test]
    fn test_gbl_stream_fill_offset() {
        gbl_stream_fill_test_helper(KiB!(4), 512);
    }

    fn gbl_stream_fill_error_test_helper(cmd: StreamCommand<&str>, err: GblFastbootError) {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        let buffers = vec![Some(vec![0u8; KiB!(2)]); 1].into();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;

        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let boot_buffer = Default::default();
        let mut gbl_fb =
            GblFastboot::new(&mut gbl_ops, parts, Task::run, &tasks, &buffers, boot_buffer);

        let resp: TestResponder = Default::default();
        assert_eq!(block_on(gbl_fb.stream(cmd, &resp)), Err(err));
    }

    #[test]
    fn test_gbl_stream_fill_bad_partition() {
        gbl_stream_fill_error_test_helper(
            "stream-fill:boot_d:0:1000:0xF005500F".try_into().unwrap(),
            Error::PartitionNotFound.into(),
        );
    }

    #[test]
    fn test_gbl_stream_fill_out_of_range() {
        gbl_stream_fill_error_test_helper(
            "stream-fill:boot_a:0:0x400000:0xF005500F".try_into().unwrap(),
            Error::OutOfRange.into(),
        );
    }

    #[test]
    fn test_gbl_stream_fill_bad_offset() {
        gbl_stream_fill_error_test_helper(
            "stream-fill:boot_a:0x400000:800:0xF005500F".try_into().unwrap(),
            Error::OutOfRange.into(),
        )
    }

    // Locked Command Tests
    // These tests verify that restricted commands fail when the device is locked.

    fn check_fastboot_locked(commands: &[&[u8]], expected: &[&[u8]]) {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = false;
        gbl_ops.avb_device_status.is_unlockable = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        for cmd in commands {
            listener.add_transport_input(cmd);
        }

        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(expected),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_fastboot_flash_fail_when_locked() {
        check_fastboot_locked(
            &[b"download:0x4", b"test", b"flash:boot_a", b"continue"],
            &[b"DATA00000004", b"OKAY", b"FAILDevice is locked", b"OKAY"],
        );
    }

    #[test]
    fn test_fastboot_erase_fail_when_locked() {
        check_fastboot_locked(&[b"erase:boot_a", b"continue"], &[b"FAILDevice is locked", b"OKAY"]);
    }

    #[test]
    fn test_fastboot_fetch_fail_when_locked() {
        check_fastboot_locked(
            &[b"fetch:boot_a:0:0x200", b"continue"],
            &[b"FAILDevice is locked", b"OKAY"],
        );
    }

    #[test]
    fn test_fastboot_boot_fail_when_locked() {
        check_fastboot_locked(&[b"boot", b"continue"], &[b"FAILDevice is locked", b"OKAY"]);
    }

    #[test]
    fn test_fastboot_flashing_unlock_critical_fail_when_locked() {
        check_fastboot_locked(
            &[b"flashing unlock_critical", b"continue"],
            &[b"FAILDevice is locked", b"OKAY"],
        );
    }

    #[test]
    fn test_avb_unavailable_dev_fallback_lock_state() {
        use avb::IoError as AvbIoError;

        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(1)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status = AvbIoError::NotImplemented.into();
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        let commands = [
            b"download:0x4".as_slice(),
            b"test".as_slice(),
            b"flash:boot_a".as_slice(),
            b"continue".as_slice(),
        ];
        for cmd in commands {
            listener.add_transport_input(cmd);
        }

        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        let expected = make_expected_transport_out(&[
            b"DATA00000004",
            b"OKAY",
            #[cfg(feature = "gbl_dev")]
            b"OKAY",
            #[cfg(not(feature = "gbl_dev"))]
            b"FAILFailed to read lock state: Function not implemented",
            b"OKAY",
        ]);

        assert_eq!(
            listener.transport_out_queue(),
            expected,
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    fn set_test_virtual_ab_msg<'a>(
        ops: &mut impl GblOps<'a>,
        status: MergeStatus,
        source_slot: u8,
    ) {
        let mut msg = MiscVirtualAbMessage::default();
        msg.set_merge_status(status);
        msg.set_source_slot(source_slot);
        block_on(write_virtual_ab_message(ops, msg)).unwrap();
    }

    fn set_test_merge_status<'a>(ops: &mut impl GblOps<'a>, status: MergeStatus) {
        // Mirror Android `libboot_control` (`SetMiscVirtualAbMergeStatus`): `Snapshotted` is
        // written from the pre-OTA slot (distinct from the newly active target slot), whereas
        // `Merging` is written after booting into the target slot (`source_slot == current_slot`).
        let cur_is_b = matches!(ops.get_current_slot(), Ok(cur) if cur.suffix.as_char() == 'b');
        let source_slot = match status {
            MergeStatus::Snapshotted => u8::from(!cur_is_b),
            _ => u8::from(cur_is_b),
        };
        set_test_virtual_ab_msg(ops, status, source_slot);
    }

    fn check_fastboot_commands<'a>(
        gbl_ops: &mut impl GblOps<'a>,
        commands: &[&[u8]],
        expected: &[&[u8]],
    ) -> GblFastbootResult {
        let buffers = vec![Some(vec![0u8; KiB!(64)]); 2];
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        for cmd in commands {
            listener.add_transport_input(cmd);
        }
        let mut general = vec![0u8; 1024];
        let res = block_on(run_gbl_fastboot_stack::<2>(
            gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(expected),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        res
    }

    #[cfg(feature = "fuchsia")]
    fn check_fastboot_command_pairs<'a>(
        gbl_ops: &mut impl GblOps<'a>,
        pairs: &[(&[u8], &[u8])],
    ) -> GblFastbootResult {
        let (commands, expected): (Vec<&[u8]>, Vec<&[u8]>) = pairs.iter().copied().unzip();
        check_fastboot_commands(gbl_ops, &commands, &expected)
    }

    #[test]
    fn test_get_var_snapshot_update_status() {
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);

        // Missing or too-small misc partition fails getvar and is omitted from getvar:all.
        for has_small_misc in [false, true] {
            let mut storage = FakeGblOpsStorage::default();
            if has_small_misc {
                storage.add_raw_device(c"misc", [0u8; KiB!(4)]);
            }
            let mut gbl_ops = FakeGblOps::new(&storage);
            let tasks = vec![].into();
            let parts = gbl_ops.disks();
            let mut gbl_fb = GblFastboot::new(
                &mut gbl_ops,
                parts,
                Task::run,
                &tasks,
                &dl_buffers,
                Default::default(),
            );
            check_var_failure(&mut gbl_fb, "snapshot-update-status", "");
            let mut logger = TestVarSender(vec![]);
            block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
            assert!(
                !logger.0.iter().any(|s| s.starts_with("snapshot-update-status:")),
                "unexpected snapshot-update-status in getvar all: {:?}",
                logger.0
            );
            let expected_err = if has_small_misc { "OutOfRange" } else { "PartitionNotFound" };
            assert!(
                gbl_ops
                    .console_logs
                    .contains(&format!("snapshot-update-status unavailable: {expected_err}")),
                "missing getvar all error log for has_small_misc={has_small_misc}: {:?}",
                gbl_ops.console_logs
            );
        }

        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            Default::default(),
        );

        // Uninitialized misc partition fails getvar and is omitted from getvar:all.
        check_var_failure(&mut gbl_fb, "snapshot-update-status", "");
        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert!(
            !logger.0.iter().any(|s| s.starts_with("snapshot-update-status:")),
            "unexpected snapshot-update-status in getvar all: {:?}",
            logger.0
        );
        assert!(
            gbl_fb
                .gbl_ops
                .console_logs
                .contains("snapshot-update-status unavailable: InvalidInput"),
            "missing getvar all error log for uninitialized misc: {:?}",
            gbl_fb.gbl_ops.console_logs
        );

        for (status, expected) in [
            (MergeStatus::None, "none"),
            (MergeStatus::Unknown, "none"),
            (MergeStatus::Snapshotted, "snapshotted"),
            (MergeStatus::Merging, "merging"),
            (MergeStatus::Cancelled, "none"),
        ] {
            set_test_merge_status(gbl_fb.gbl_ops, status);
            check_var(&mut gbl_fb, "snapshot-update-status", "", expected);
        }

        // Verify getvar:all also includes snapshot-update-status when misc has a valid message.
        set_test_merge_status(gbl_fb.gbl_ops, MergeStatus::Snapshotted);
        gbl_fb.gbl_ops.console_logs.clear();
        let mut logger = TestVarSender(vec![]);
        block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
        assert!(
            logger.0.contains(&"snapshot-update-status: snapshotted".to_string()),
            "missing snapshot-update-status in getvar all: {:?}",
            logger.0
        );
        assert!(
            !gbl_fb.gbl_ops.console_logs.contains("snapshot-update-status unavailable:"),
            "unexpected getvar all error log with valid misc: {:?}",
            gbl_fb.gbl_ops.console_logs
        );
    }

    #[test]
    fn test_snapshot_update_command() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        set_test_merge_status(&mut gbl_ops, MergeStatus::Snapshotted);

        check_fastboot_commands(
            &mut gbl_ops,
            &[
                b"snapshot-update",
                b"snapshot-update:",
                b"snapshot-update:invalid",
                b"snapshot-update:cancel",
                b"snapshot-update:",
                b"getvar:snapshot-update-status",
                b"continue",
            ],
            &[
                b"INFOsnapshotted",
                b"OKAY",
                b"INFOsnapshotted",
                b"OKAY",
                b"FAILInvalid parameter to snapshot-update",
                b"OKAY",
                b"INFOnone",
                b"OKAY",
                b"OKAYnone",
                b"OKAY",
            ],
        );
        assert_eq!(
            block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
            MergeStatus::Cancelled
        );

        // Cancelling from Merging also transitions to Cancelled.
        set_test_merge_status(&mut gbl_ops, MergeStatus::Merging);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"snapshot-update", b"snapshot-update:cancel", b"snapshot-update", b"continue"],
            &[b"INFOmerging", b"OKAY", b"OKAY", b"INFOnone", b"OKAY", b"OKAY"],
        );
        assert_eq!(
            block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
            MergeStatus::Cancelled
        );

        // Cancelling when None is a no-op (remains None rather than writing Cancelled).
        set_test_merge_status(&mut gbl_ops, MergeStatus::None);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"snapshot-update:cancel", b"continue"],
            &[b"OKAY", b"OKAY"],
        );
        assert_eq!(
            block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
            MergeStatus::None
        );
    }

    #[test]
    fn test_snapshot_update_cancel_fail_when_locked() {
        check_fastboot_locked(
            &[b"snapshot-update:cancel", b"continue"],
            &[b"FAILDevice is locked", b"OKAY"],
        );
    }

    #[test]
    fn test_snapshot_update_unavailable_misc() {
        for (misc_size, expected_err) in [
            (None, &b"FAILPartitionNotFound"[..]),
            (Some(KiB!(4)), &b"FAILOutOfRange"[..]),
            (Some(KiB!(64)), &b"FAILInvalidInput"[..]),
        ] {
            let mut storage = FakeGblOpsStorage::default();
            if let Some(sz) = misc_size {
                storage.add_raw_device(c"misc", vec![0u8; sz]);
            }
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;

            check_fastboot_commands(
                &mut gbl_ops,
                &[
                    b"getvar:snapshot-update-status",
                    b"snapshot-update",
                    b"snapshot-update:cancel",
                    b"continue",
                ],
                &[expected_err, expected_err, expected_err, b"OKAY"],
            );
        }
    }

    #[test]
    fn test_snapshot_update_blocks_userdata_misc_metadata() {
        for status in [MergeStatus::Snapshotted, MergeStatus::Merging] {
            let mut storage = FakeGblOpsStorage::default();
            storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
            storage.add_raw_device(c"userdata", [0xaa; KiB!(4)]);
            storage.add_raw_device(c"metadata", [0u8; KiB!(4)]);
            storage.add_raw_device(c"cache", [0u8; KiB!(4)]);
            storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;
            let fdr_counter = CounterCallback::new();
            let mut fdr_handler = fdr_counter.handler();
            gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);
            gbl_ops.avb_partition_attributes = Some(Ok(vec![SpecializedPartition {
                name: PartitionName::try_from("cache").unwrap(),
                fdr: Fdr::Yes,
                ..Default::default()
            }]));
            set_test_merge_status(&mut gbl_ops, status);

            check_fastboot_commands(
                &mut gbl_ops,
                &[
                    b"download:0x4",
                    b"test",
                    b"flash:userdata",
                    b"flash:misc",
                    b"flash:metadata",
                    b"flash:cache",
                    b"erase:userdata",
                    b"erase:misc",
                    b"erase:metadata",
                    b"erase:cache",
                    b"erase:userdata/1/0/0x4",
                    b"stream-fill:userdata:0:0x4:0x12345678",
                    b"stream-fill:cache:0:0x4:0x12345678",
                    // Flashing other partitions and read-only fetch remain allowed.
                    b"flash:boot_a",
                    b"fetch:userdata:0:0x4",
                    // Canceling the snapshot merge unblocks userdata/metadata/misc/FDR partitions.
                    b"snapshot-update:cancel",
                    b"erase:userdata",
                    b"erase:metadata",
                    b"erase:cache",
                    b"erase:misc",
                    b"continue",
                ],
                &[
                    b"DATA00000004",
                    b"OKAY",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"FAILCannot flash/erase partition while a snapshot update is in progress",
                    b"OKAY",
                    b"INFOUploading 4 bytes...",
                    b"DATA00000004",
                    &[0xaa; 4],
                    b"OKAY",
                    b"OKAY",
                    b"OKAY",
                    b"OKAY",
                    b"OKAY",
                    b"OKAY",
                    b"OKAY",
                ],
            );
            // `userdata`, `metadata` (default `Fdr::Yes`), and `cache` (explicit `Fdr::Yes`)
            // were all blocked before `snapshot-update:cancel` and each triggered FDR once after.
            assert_eq!(fdr_counter.count(), 3);
        }
    }

    #[test]
    fn test_snapshot_update_super_auto_cancels_merge() {
        for status in [MergeStatus::Snapshotted, MergeStatus::Merging] {
            let mut storage = FakeGblOpsStorage::default();
            storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
            storage.add_raw_device(c"super", [0u8; KiB!(4)]);
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;

            // 1. Failed flash/stream on super must not cancel an active merge; valid flash cancels.
            set_test_merge_status(&mut gbl_ops, status);
            let expected_active = format!("OKAY{status}");
            check_fastboot_commands(
                &mut gbl_ops,
                &[
                    b"flash:super",
                    b"stream-fill:super:0:0x2000:0x11223344",
                    b"download:0x4",
                    b"test",
                    b"stream-flash:super:0:0xdeadbeef",
                    b"getvar:snapshot-update-status",
                    b"download:0x4",
                    b"test",
                    b"flash:super",
                    b"getvar:snapshot-update-status",
                    b"continue",
                ],
                &[
                    b"FAILNo download",
                    b"FAILOutOfRange",
                    b"DATA00000004",
                    b"OKAY",
                    b"FAILChecksum mismatch: expected 0xdeadbeef, got 0xd87f7e0c",
                    expected_active.as_bytes(),
                    b"DATA00000004",
                    b"OKAY",
                    b"OKAY",
                    b"OKAYnone",
                    b"OKAY",
                ],
            );
            assert_eq!(
                block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
                MergeStatus::Cancelled
            );

            // 2. Erase, ranged erase, and stream-fill on super auto-cancel merge.
            for cmd in [
                b"erase:super".as_slice(),
                b"erase:super/1/0/0x4".as_slice(),
                b"stream-fill:super:0:0x4:0x11223344".as_slice(),
            ] {
                set_test_merge_status(&mut gbl_ops, status);
                check_fastboot_commands(
                    &mut gbl_ops,
                    &[cmd, b"getvar:snapshot-update-status", b"continue"],
                    &[b"OKAY", b"OKAYnone", b"OKAY"],
                );
                assert_eq!(
                    block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
                    MergeStatus::Cancelled
                );
            }

            // 3. Modifying super when status is None leaves status as None.
            set_test_merge_status(&mut gbl_ops, MergeStatus::None);
            check_fastboot_commands(
                &mut gbl_ops,
                &[b"erase:super", b"continue"],
                &[b"OKAY", b"OKAY"],
            );
            assert_eq!(
                block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
                MergeStatus::None
            );
        }
    }

    #[test]
    fn test_snapshot_update_fdr_lock_unlock_cancels_merge() {
        const USERDATA_INIT: [u8; KiB!(4)] = [0x11; KiB!(4)];
        const METADATA_INIT: [u8; KiB!(4)] = [0x22; KiB!(4)];
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        storage.add_raw_device(c"userdata", USERDATA_INIT);
        storage.add_raw_device(c"metadata", METADATA_INIT);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlockable = true;
        let fdr_counter = CounterCallback::new();
        let mut fdr_handler = fdr_counter.handler();
        gbl_ops.factory_data_reset_handler = Some(&mut fdr_handler);

        // No-op `flashing unlock` when already unlocked fails without canceling the snapshot merge.
        set_test_merge_status(&mut gbl_ops, MergeStatus::Snapshotted);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"flashing unlock", b"getvar:snapshot-update-status", b"continue"],
            &[b"FAILAlready unlocked", b"OKAYsnapshotted", b"OKAY"],
        );
        assert_eq!(fdr_counter.count(), 0);

        // `flashing lock` wipes userdata/metadata, runs FDR, and cancels the Snapshotted merge.
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"flashing lock", b"getvar:snapshot-update-status", b"continue"],
            &[b"OKAY", b"OKAYnone", b"OKAY"],
        );
        assert_eq!(
            block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
            MergeStatus::Cancelled
        );
        assert_eq!(
            storage[1].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &[0xee; KiB!(4)]
        );
        assert_eq!(
            storage[2].partition_io(None).unwrap().dev().io().storage.borrow().deref(),
            &[0xdd; KiB!(4)]
        );
        assert_eq!(fdr_counter.count(), 1);
        assert!(!gbl_ops.avb_device_status.is_unlocked, "device should be locked after lock");

        // `flashing unlock` wipes userdata/metadata, runs FDR, and cancels a Merging snapshot.
        set_test_merge_status(&mut gbl_ops, MergeStatus::Merging);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"flashing unlock", b"getvar:snapshot-update-status", b"continue"],
            &[b"OKAY", b"OKAYnone", b"OKAY"],
        );
        assert_eq!(
            block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
            MergeStatus::Cancelled
        );
        assert_eq!(fdr_counter.count(), 2);
        assert!(gbl_ops.avb_device_status.is_unlocked, "device should be unlocked after unlock");
    }

    #[test]
    fn test_set_active_blocked_only_when_merging() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        storage.add_raw_device(c"userdata", [0u8; KiB!(4)]);
        storage.add_raw_device(c"metadata", [0u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.slot_count = Some(Ok(2));
        gbl_ops.slot_infos = vec![Ok(slot('a')), Ok(slot('b'))];
        gbl_ops.current_slot = Some(Ok(1));

        // Simulate an unmerged OTA from slot `a` (`source_slot = 0`) to booted slot `b` (`1`):
        // - While booted on slot `b`, status is `snapshotted` and `userdata` writes are blocked.
        // - `set_active:a` is permitted for rollback. Note that `FakeGblOps::set_active_slot`
        //   updates `current_slot` eagerly, whereas
        //   `GBL_EFI_BOOT_CONTROL_PROTOCOL.GetCurrentSlot()` reports the currently booted slot
        //   (`b`) until reboot: verify that while still booted on `b` (`current_slot = Ok(1)`),
        //   status remains `snapshotted` and `userdata` writes stay blocked.
        // - Once rebooted into rolled-back slot `a` (`current_slot = Ok(0)`), `GetCurrentSlot()`
        //   matches `source_slot`, so status reports `none`; a failed `flash:userdata` (no
        //   download) leaves `misc` untouched, so rebooting back into slot `b` (`current_slot =
        //   Ok(1)`) without wiping resumes `snapshotted`.
        // - Rebooting into rolled-back slot `a` (`current_slot = Ok(0)`) permits
        //   `userdata`/`metadata` erases (matching `libboot_control` and `fastbootd`), and wiping
        //   snapshot backing state transitions the reverted `Snapshotted` record in `misc` to
        //   `Cancelled` so rebooting back into slot `b` (`current_slot = Ok(1)`) cannot resurrect a
        //   wiped snapshot.
        set_test_virtual_ab_msg(&mut gbl_ops, MergeStatus::Snapshotted, 0);
        let res = check_fastboot_commands(
            &mut gbl_ops,
            &[b"getvar:snapshot-update-status", b"erase:userdata", b"set_active:a", b"continue"],
            &[
                b"OKAYsnapshotted",
                b"FAILCannot flash/erase partition while a snapshot update is in progress",
                b"OKAY",
                b"OKAY",
            ],
        );
        assert_eq!(res.last_set_active_slot, Some('a'));

        // Before rebooting, `GetCurrentSlot()` on booted-slot firmware still reports `b` (`1`).
        gbl_ops.current_slot = Some(Ok(1));
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"getvar:snapshot-update-status", b"erase:userdata", b"continue"],
            &[
                b"OKAYsnapshotted",
                b"FAILCannot flash/erase partition while a snapshot update is in progress",
                b"OKAY",
            ],
        );

        // Simulate rebooting into rolled-back slot `a` (`current_slot = Ok(0)`): failed
        // `flash:userdata` leaves `misc` untouched, and `set_active:b` schedules booting back into
        // `b` without changing the booted slot mid-session.
        gbl_ops.current_slot = Some(Ok(0));
        let res = check_fastboot_commands(
            &mut gbl_ops,
            &[
                b"getvar:snapshot-update-status",
                b"snapshot-update",
                b"flash:userdata",
                b"set_active:b",
                b"continue",
            ],
            &[b"OKAYnone", b"INFOnone", b"OKAY", b"FAILNo download", b"OKAY", b"OKAY"],
        );
        assert_eq!(res.last_set_active_slot, Some('b'));

        // Before rebooting into `b`, `GetCurrentSlot()` still reports booted slot `a` (`0`).
        gbl_ops.current_slot = Some(Ok(0));
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"getvar:snapshot-update-status", b"continue"],
            &[b"OKAYnone", b"OKAY"],
        );

        // Simulate rebooting back into slot `b` (`current_slot = Ok(1)`): `snapshotted` resumes
        // because neither boot nor wipe consumed the snapshot; roll back to `a` again.
        gbl_ops.current_slot = Some(Ok(1));
        let res = check_fastboot_commands(
            &mut gbl_ops,
            &[b"getvar:snapshot-update-status", b"erase:userdata", b"set_active:a", b"continue"],
            &[
                b"OKAYsnapshotted",
                b"FAILCannot flash/erase partition while a snapshot update is in progress",
                b"OKAY",
                b"OKAY",
            ],
        );
        assert_eq!(res.last_set_active_slot, Some('a'));

        // Simulate rebooting into rolled-back slot `a` (`current_slot = Ok(0)`): `erase:metadata`
        // succeeds and cancels the reverted `Snapshotted` record in `misc`.
        gbl_ops.current_slot = Some(Ok(0));
        let res = check_fastboot_commands(
            &mut gbl_ops,
            &[b"erase:metadata", b"set_active:b", b"continue"],
            &[b"OKAY", b"OKAY", b"OKAY"],
        );
        assert_eq!(res.last_set_active_slot, Some('b'));
        assert_eq!(
            block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
            MergeStatus::Cancelled
        );

        // Simulate rebooting back into slot `b` (`current_slot = Ok(1)`): canceled record stays
        // `none` and `erase:userdata` is permitted.
        gbl_ops.current_slot = Some(Ok(1));
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"getvar:snapshot-update-status", b"erase:userdata", b"continue"],
            &[b"OKAYnone", b"OKAY", b"OKAY"],
        );

        // Slotless platforms (`get_current_slot` returning `Unsupported`) keep `Snapshotted`
        // active regardless of `source_slot`.
        gbl_ops.current_slot = Some(Err(Error::Unsupported));
        set_test_virtual_ab_msg(&mut gbl_ops, MergeStatus::Snapshotted, 0);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"getvar:snapshot-update-status", b"erase:userdata", b"continue"],
            &[
                b"OKAYsnapshotted",
                b"FAILCannot flash/erase partition while a snapshot update is in progress",
                b"OKAY",
            ],
        );
        gbl_ops.current_slot = Some(Ok(1));

        // Mark booted slot `b` (`index = 1`) as highest-priority `Successful` (`15 > 14`) during
        // `Merging` (`source_slot = 1`, written on the target slot and never treated as reverted):
        // - Invalid slots still fail with `Invalid slot`.
        // - Switching to a different slot (`a`) is rejected.
        // - Re-selecting the already-booted highest-priority `Successful` slot (`b`) emits an
        //   `INFO` + console log and succeeds without clearing `Successful`.
        gbl_ops.slot_infos[0] = Ok(Slot { priority: Priority::from(14u8), ..slot('a') });
        gbl_ops.slot_infos[1] = Ok(Slot { priority: Priority::from(15u8), ..slot_successful('b') });
        gbl_ops.console_logs.clear();
        set_test_virtual_ab_msg(&mut gbl_ops, MergeStatus::Merging, 1);
        let res = check_fastboot_commands(
            &mut gbl_ops,
            &[
                b"getvar:snapshot-update-status",
                b"set_active:z",
                b"set_active:a",
                b"set_active:b",
                b"getvar:slot-successful:b",
                b"continue",
            ],
            &[
                b"OKAYmerging",
                b"FAILInvalid slot",
                b"FAILCannot change slots while a snapshot update is in progress",
                b"INFOSkipping set_active reset of current slot during snapshot merge",
                b"OKAY",
                b"OKAYyes",
                b"OKAY",
            ],
        );
        assert_eq!(res.last_set_active_slot, Some('b'));
        assert!(
            gbl_ops
                .console_logs
                .contains("Skipping set_active reset of current slot during snapshot merge"),
            "missing console log when skipping set_active reset during Merging: {:?}",
            gbl_ops.console_logs
        );
        assert!(
            matches!(
                gbl_ops.slot_infos[1],
                Ok(Slot { bootability: Bootability::Successful(_), .. })
            ),
            "set_active on already-booted Successful slot during Merging must preserve Successful"
        );

        // If another tool raised bootable slot `a` to tie or exceed merging slot `b`'s priority
        // (`15 >= 15`, where slot selectors tie-break to slot `a`) without clearing `b`'s
        // `Successful` flag while still booted on `b`, `set_active:b` must invoke
        // `GblOps::set_active_slot` rather than skipping the call.
        gbl_ops.slot_infos[0] = Ok(Slot { priority: Priority::from(15u8), ..slot('a') });
        gbl_ops.slot_infos[1] = Ok(Slot { priority: Priority::from(15u8), ..slot_successful('b') });
        gbl_ops.console_logs.clear();
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"set_active:b", b"getvar:slot-successful:b", b"continue"],
            &[b"OKAY", b"OKAYno", b"OKAY"],
        );
        assert!(
            !gbl_ops
                .console_logs
                .contains("Skipping set_active reset of current slot during snapshot merge"),
            "unexpected skip when another bootable slot did not have lower priority: {:?}",
            gbl_ops.console_logs
        );
        gbl_ops.slot_infos[0] = Ok(Slot { priority: Priority::from(14u8), ..slot('a') });
        gbl_ops.slot_infos[1] = Ok(Slot { priority: Priority::from(15u8), ..slot_successful('b') });

        // If `GetCurrentSlot()` reports bootable slot `a` (`Ok(0)`) while `misc` says `source_slot
        // = 1` is `Merging` (e.g. another tool switched priority and rebooted, or a custom HAL
        // left `source_slot` mismatched), `set_active` logs a console warning, rejects `a`, and
        // invokes `GblOps::set_active_slot` on `b` rather than skipping.
        gbl_ops.current_slot = Some(Ok(0));
        gbl_ops.console_logs.clear();
        let res = check_fastboot_commands(
            &mut gbl_ops,
            &[
                b"getvar:current-slot",
                b"getvar:slot-successful:b",
                b"set_active:a",
                b"set_active:b",
                b"getvar:slot-successful:b",
                b"continue",
            ],
            &[
                b"OKAYa",
                b"OKAYyes",
                b"FAILCannot change slots while a snapshot update is in progress",
                b"OKAY",
                b"OKAYno",
                b"OKAY",
            ],
        );
        assert_eq!(res.last_set_active_slot, Some('b'));
        assert!(
            gbl_ops.console_logs.contains(
                "Warning: Virtual A/B source_slot (1) differs from bootable current slot 'a' \
                (index 0) during Merging"
            ),
            "missing source_slot mismatch warning during Merging: {:?}",
            gbl_ops.console_logs
        );
        assert!(
            !gbl_ops
                .console_logs
                .contains("Skipping set_active reset of current slot during snapshot merge"),
            "unexpected skip when merging slot was not current: {:?}",
            gbl_ops.console_logs
        );

        // If the merging slot (`b`) is `Retriable` with depleted tries (`2`), `set_active:b` calls
        // `GblOps::set_active_slot` and resets `slot-retry-count` back to default (`7`).
        gbl_ops.slot_infos[1] = Ok(Slot {
            suffix: 'b'.try_into().unwrap(),
            bootability: Bootability::Retriable(Tries::from(2u8)),
            ..Default::default()
        });
        check_fastboot_commands(
            &mut gbl_ops,
            &[
                b"getvar:slot-retry-count:b",
                b"set_active:b",
                b"getvar:slot-retry-count:b",
                b"continue",
            ],
            &[b"OKAY2", b"OKAY", b"OKAY7", b"OKAY"],
        );

        // If `source_slot` is out of range, `set_active` logs a warning, falls back to
        // `get_current_slot`, and propagates underlying `GblOps` errors rather than masking them.
        set_test_virtual_ab_msg(&mut gbl_ops, MergeStatus::Merging, 99);
        gbl_ops.console_logs.clear();
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"set_active:a", b"continue"],
            &[b"FAILCannot change slots while a snapshot update is in progress", b"OKAY"],
        );
        assert!(
            gbl_ops.console_logs.contains(
                "Warning: Virtual A/B source_slot (99) out of range (slot_count=2) during \
                Merging; falling back to current slot"
            ),
            "missing out-of-range source_slot warning: {:?}",
            gbl_ops.console_logs
        );
        gbl_ops.current_slot = Some(Err(Error::DeviceError));
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"set_active:a", b"continue"],
            &[b"FAILDeviceError", b"OKAY"],
        );
        set_test_virtual_ab_msg(&mut gbl_ops, MergeStatus::Merging, 1);

        // When the merging slot (`b`, `source_slot = 1`) exhausts its tries (`Unbootable`), vendor
        // firmware may fall back to booting the other slot (`a`, `GetCurrentSlot() => Ok(0)`) — or
        // on firmware that derives `GetCurrentSlot()` from bootable slot metadata, return
        // `Err(Error::NotFound)` if no slot is bootable. In both cases, `set_active:a` must remain
        // blocked while `set_active:b` clears `slot-unbootable` on the merging slot (`fastboot
        // flashall` recovery).
        for fallback_current in [Ok(0), Err(Error::NotFound)] {
            gbl_ops.slot_infos[1] = Ok(slot_unbootable('b'));
            gbl_ops.current_slot = Some(fallback_current);
            check_fastboot_commands(
                &mut gbl_ops,
                &[
                    b"getvar:slot-unbootable:b",
                    b"set_active:a",
                    b"set_active:b",
                    b"getvar:slot-unbootable:b",
                    b"continue",
                ],
                &[
                    b"OKAYyes",
                    b"FAILCannot change slots while a snapshot update is in progress",
                    b"OKAY",
                    b"OKAYno",
                    b"OKAY",
                ],
            );
        }

        let res = check_fastboot_commands(
            &mut gbl_ops,
            &[b"snapshot-update:cancel", b"set_active:a", b"continue"],
            &[b"OKAY", b"OKAY", b"OKAY"],
        );
        assert_eq!(res.last_set_active_slot, Some('a'));
    }

    #[test]
    fn test_snapshot_update_guards_allow_unavailable_or_uninitialized_misc() {
        for (misc_size, expected_err) in [
            (None, "PartitionNotFound"),
            (Some(KiB!(4)), "OutOfRange"),
            (Some(KiB!(64)), "InvalidInput"),
        ] {
            let mut storage = FakeGblOpsStorage::default();
            if let Some(sz) = misc_size {
                storage.add_raw_device(c"misc", vec![0u8; sz]);
            }
            storage.add_raw_device(c"userdata", [0u8; KiB!(4)]);
            storage.add_raw_device(c"metadata", [0u8; KiB!(4)]);
            storage.add_raw_device(c"super", [0u8; KiB!(4)]);
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;
            gbl_ops.slot_count = Some(Ok(2));
            gbl_ops.slot_infos = vec![Ok(slot('a')), Ok(slot('b'))];

            let mut cmds = vec![
                b"download:0x4".as_slice(),
                b"test".as_slice(),
                b"flash:userdata".as_slice(),
                b"erase:metadata".as_slice(),
                b"erase:super".as_slice(),
                b"set_active:b".as_slice(),
            ];
            let mut expected = vec![
                b"DATA00000004".as_slice(),
                b"OKAY".as_slice(),
                b"OKAY".as_slice(),
                b"OKAY".as_slice(),
                b"OKAY".as_slice(),
                b"OKAY".as_slice(),
            ];
            let expected_warnings = if misc_size.is_some() {
                cmds.push(b"erase:misc");
                expected.push(b"OKAY");
                5
            } else {
                4
            };
            cmds.push(b"continue");
            expected.push(b"OKAY");
            let res = check_fastboot_commands(&mut gbl_ops, &cmds, &expected);
            assert_eq!(res.last_set_active_slot, Some('b'));
            let expected_warning = format!(
                "Warning: unusable Virtual A/B metadata in misc ({expected_err}); \
                skipping Virtual A/B guards"
            );
            assert_eq!(
                gbl_ops.console_logs.matches(&expected_warning).count(),
                expected_warnings,
                "unexpected Virtual A/B guard warning count ({expected_err}): {:?}",
                gbl_ops.console_logs
            );
        }

        // Valid `misc` does not emit the unusable-metadata warning when guards run.
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        storage.add_raw_device(c"userdata", [0u8; KiB!(4)]);
        storage.add_raw_device(c"super", [0u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        set_test_merge_status(&mut gbl_ops, MergeStatus::None);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"erase:userdata", b"erase:super", b"continue"],
            &[b"OKAY", b"OKAY", b"OKAY"],
        );
        assert!(
            !gbl_ops.console_logs.contains("Warning: unusable Virtual A/B metadata in misc"),
            "unexpected Virtual A/B guard warning with valid misc: {:?}",
            gbl_ops.console_logs
        );

        // Genuine errors looking up `misc` (e.g., duplicate `misc` partitions -> `NotUnique`) still
        // propagate from normal command guards, while `flashing lock` remains best-effort.
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        storage.add_raw_device(c"userdata", [0u8; KiB!(4)]);
        storage.add_raw_device(c"super", [0u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.avb_device_status.is_unlockable = true;
        gbl_ops.slot_count = Some(Ok(2));
        gbl_ops.slot_infos = vec![Ok(slot('a')), Ok(slot('b'))];
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"erase:userdata", b"erase:super", b"set_active:b", b"flashing lock", b"continue"],
            &[b"FAILNotUnique", b"FAILNotUnique", b"FAILNotUnique", b"OKAY", b"OKAY"],
        );
        assert!(!gbl_ops.avb_device_status.is_unlocked, "device should be locked after lock");
    }

    #[test]
    fn test_snapshot_update_async_scratch_exhaustion_and_misc_race() {
        let mut storage = FakeGblOpsStorage::default();
        storage.0.push(TestGblDisk::new_gpt(
            Disk::new_ram_alloc(512, 512, vec![0u8; KiB!(256)]).unwrap(),
            new_gpt_max(),
        ));
        let mut builder = storage[0].gpt_builder().unwrap();
        for (idx, (name, size)) in [
            ("boot_a", KiB!(4)),
            ("boot_b", KiB!(4)),
            ("userdata", KiB!(4)),
            ("super", KiB!(16)),
            ("misc", KiB!(64)),
        ]
        .into_iter()
        .enumerate()
        {
            let uid = [u8::try_from(idx + 1).unwrap(); GPT_GUID_LEN];
            builder.add(name, [1u8; GPT_GUID_LEN], uid, 0, Some(size as u64)).unwrap();
        }
        block_on(builder.persist()).unwrap();
        storage[0].get_blk_io().set_blocking(true);

        // 1. Direct `GblFastboot` calls while 2 async tasks hold both disk scratch buffers on the
        //    same GPT disk.
        {
            let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(64)]); 4]);
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;
            set_test_merge_status(&mut gbl_ops, MergeStatus::Snapshotted);

            let tasks = vec![].into();
            let parts = gbl_ops.disks();
            let mut gbl_fb = GblFastboot::new(
                &mut gbl_ops,
                parts,
                Task::run,
                &tasks,
                &dl_buffers,
                Default::default(),
            );
            let resp: TestResponder = Default::default();
            gbl_fb.state.enable_async_task = true;

            block_on(gbl_fb.erase("boot_a", &resp)).unwrap();
            block_on(gbl_fb.erase("boot_b", &resp)).unwrap();
            assert_eq!(tasks.borrow().len(), 2);

            check_var(&mut gbl_fb, "snapshot-update-status", "", "snapshotted");
            let mut logger = TestVarSender(vec![]);
            block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
            assert!(
                logger.0.contains(&"snapshot-update-status: snapshotted".to_string()),
                "missing snapshot-update-status in getvar all: {:?}",
                logger.0
            );

            // `super` stream chunk cancels active merge in `misc` even while sibling tasks are
            // queued on the same GPT disk.
            block_on(gbl_fb.stream(
                StreamCommand {
                    partition: "super",
                    offset: 0,
                    operation: StreamOperation::Fill { size: 4, payload: 0x11223344 },
                },
                &resp,
            ))
            .unwrap();
            block_on(gbl_fb.state.oem_sync_tasks(gbl_fb.gbl_ops, &mut (&resp))).unwrap();
            check_var(&mut gbl_fb, "snapshot-update-status", "", "none");

            // Async `flash:misc` with `Snapshotted` drains before subsequent `super` stream chunk.
            let mut snap_msg = MiscVirtualAbMessage::default();
            snap_msg.set_merge_status(MergeStatus::Snapshotted);
            snap_msg.set_source_slot(1);
            let snap_bytes: [u8; MiscVirtualAbMessage::SIZE_BYTES] = snap_msg.into();
            let mut misc_img = vec![0u8; KiB!(64)];
            misc_img[SYSTEM_SPACE_OFFSET_IN_MISC..][..MiscVirtualAbMessage::SIZE_BYTES]
                .copy_from_slice(&snap_bytes);
            set_download(&mut gbl_fb, &misc_img);
            block_on(gbl_fb.flash("misc", &resp)).unwrap();
            block_on(gbl_fb.stream(
                StreamCommand {
                    partition: "super",
                    offset: 4,
                    operation: StreamOperation::Fill { size: 4, payload: 0x11223344 },
                },
                &resp,
            ))
            .unwrap();
            block_on(gbl_fb.state.oem_sync_tasks(gbl_fb.gbl_ops, &mut (&resp))).unwrap();
            check_var(&mut gbl_fb, "snapshot-update-status", "", "none");
        }

        // 2. Full `run_gbl_fastboot_stack::<2>` under 2-task scratch buffer exhaustion and async
        //    `erase:misc` / `flash:misc` pipelining.
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        set_test_merge_status(&mut gbl_ops, MergeStatus::Snapshotted);

        let mut snap_msg = MiscVirtualAbMessage::default();
        snap_msg.set_merge_status(MergeStatus::Snapshotted);
        snap_msg.set_source_slot(1);
        let snap_bytes: [u8; MiscVirtualAbMessage::SIZE_BYTES] = snap_msg.into();
        let mut misc_img = vec![0u8; KiB!(64)];
        misc_img[SYSTEM_SPACE_OFFSET_IN_MISC..][..MiscVirtualAbMessage::SIZE_BYTES]
            .copy_from_slice(&snap_bytes);

        let buffers = vec![Some(vec![0u8; KiB!(64)]); 4];
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        for cmd in [
            b"oem gbl-enable-async-task".as_slice(),
            b"erase:boot_a",
            b"erase:boot_b",
            b"getvar:snapshot-update-status",
            b"erase:userdata",
            b"stream-fill:super:0:0x4:0x11223344",
            b"stream-fill:super:0x4:0x4:0x11223344",
            b"getvar:snapshot-update-status",
            // `misc` is now `Cancelled` (`none`); async `erase:misc` must drain before `getvar`.
            b"erase:misc",
            b"getvar:snapshot-update-status",
            // Async `flash:misc` with `Snapshotted` must drain before `erase:userdata` / `super`.
            b"download:0x10000",
            &misc_img,
            b"flash:misc",
            b"erase:userdata",
            b"erase:super",
            b"getvar:snapshot-update-status",
            b"continue",
        ] {
            listener.add_transport_input(cmd);
        }

        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"INFOLaunched async task. Run \"oem gbl-sync-tasks\" to sync.",
                b"OKAY",
                b"OKAY",
                b"OKAYsnapshotted",
                b"FAILCannot flash/erase partition while a snapshot update is in progress",
                b"OKAY",
                b"OKAY",
                b"OKAYnone",
                b"OKAY",
                b"FAILInvalidInput",
                b"DATA00010000",
                b"OKAY",
                b"OKAY",
                b"FAILCannot flash/erase partition while a snapshot update is in progress",
                b"OKAY",
                b"OKAYnone",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(
            block_on(read_virtual_ab_message(&mut gbl_ops)).unwrap().merge_status(),
            MergeStatus::Cancelled
        );
    }

    #[test]
    #[cfg(feature = "fuchsia")]
    fn test_snapshot_update_ignored_on_fuchsia() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", [0u8; KiB!(64)]);
        storage.add_raw_device(c"userdata", [0u8; KiB!(4)]);
        storage.add_raw_device(c"super", [0u8; KiB!(4)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        set_test_merge_status(&mut gbl_ops, MergeStatus::Merging);
        gbl_ops.os = Some(Os::Fuchsia);
        gbl_ops.avb_device_status.is_unlocked = true;

        {
            let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(128)]); 1]);
            let tasks = vec![].into();
            let parts = gbl_ops.disks();
            let mut gbl_fb = GblFastboot::new(
                &mut gbl_ops,
                parts,
                Task::run,
                &tasks,
                &dl_buffers,
                Default::default(),
            );
            let mut logger = TestVarSender(vec![]);
            block_on(gbl_fb.get_var_all(&mut logger)).unwrap();
            assert!(
                !logger.0.iter().any(|s| s.starts_with("snapshot-update-status:")),
                "unexpected snapshot-update-status in Fuchsia getvar all: {:?}",
                logger.0
            );
        }

        check_fastboot_commands(
            &mut gbl_ops,
            &[
                b"getvar:snapshot-update-status",
                b"snapshot-update",
                b"erase:userdata",
                b"erase:super",
                b"erase:misc",
                b"continue",
            ],
            &[b"FAILUnsupported", b"FAILUnsupported", b"OKAY", b"OKAY", b"OKAY", b"OKAY"],
        );
        assert!(
            !gbl_ops.console_logs.contains("snapshot-update-status unavailable"),
            "unexpected snapshot-update-status getvar all log on Fuchsia: {:?}",
            gbl_ops.console_logs
        );
        assert!(
            !gbl_ops.console_logs.contains("Warning: unusable Virtual A/B metadata in misc"),
            "unexpected Virtual A/B guard warning on Fuchsia: {:?}",
            gbl_ops.console_logs
        );
    }

    #[test]
    fn test_failed_download_invalidates_previous_download() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(2)]); 1];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);

        // First download succeeds.
        listener.add_transport_input(b"download:0x800");
        listener.add_transport_input(&[0x55u8; KiB!(2)]);
        // Second download overwrites part of the buffer and then fails CRC verification.
        listener.add_transport_input(b"oem gbl-set-download-crc 0xdeadbeef");
        listener.add_transport_input(b"download:0x400");
        listener.add_transport_input(&[0xaau8; KiB!(1)]);
        // Subsequent flash and stream-flash must reject the invalidated download.
        listener.add_transport_input(b"flash:boot_a");
        listener.add_transport_input(b"stream-flash:boot_a:0:0xb47c63c1");
        listener.add_transport_input(b"continue");

        let mut general = vec![0u8; 1024];
        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            GblFbData { boot_buffer: (&mut general[..]).into(), ..Default::default() },
        ));

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000800",
                b"OKAY",
                b"OKAY",
                b"DATA00000400",
                b"FAILCRC check failed. expected: 0xdeadbeef, actual: 0x3c6f327d",
                b"FAILNo download",
                b"FAILNo downloaded data",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(
            storage[0].partition_io(None).unwrap().dev().io().storage().deref(),
            [0u8; KiB!(4)]
        );
    }

    #[test]
    fn test_fetch_discards_previous_download_and_releases_buffer() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0x77u8; KiB!(4)]);
        storage.add_raw_device(c"boot_b", [0u8; KiB!(4)]);
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(2)]); 1]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            Default::default(),
        );
        let resp: TestResponder = Default::default();

        set_download(&mut gbl_fb, &[0x11u8; 512]);
        assert_eq!(fetch(&mut gbl_fb, "boot_a".into(), 0, 512).unwrap(), [0x77u8; 512]);
        // Pool buffer was returned on `fetch` exit, and the overwritten download was discarded.
        assert!(dl_buffers.allocate().is_some());
        assert_eq!(block_on(gbl_fb.flash("boot_b", &resp)), Err("No download".into()));
    }

    #[test]
    fn test_flash_sparse_ignores_trailing_buffer_garbage() {
        let sparse_raw = include_bytes!("../../testdata/sparse_test_raw.bin");
        let sparse = include_bytes!("../../testdata/sparse_test.bin");
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"sparse", vec![0u8; sparse_raw.len()]);
        // Pre-fill the larger download buffer with non-zero bytes so trailing bytes past `sparse`
        // would corrupt parsing if not sliced to `&data[..sz]`.
        let dl_buffers = Shared::from(vec![Some(vec![0xffu8; sparse.len() + KiB!(8)]); 1]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            Default::default(),
        );
        let resp: TestResponder = Default::default();

        set_download(&mut gbl_fb, sparse);
        assert_eq!(block_on(gbl_fb.flash("sparse", &resp)), Ok(()));
        assert_eq!(fetch(&mut gbl_fb, "sparse".into(), 0, sparse_raw.len()).unwrap(), sparse_raw);
    }

    #[test]
    fn test_data_command_log_summarizes_runs() {
        let mut log = DataCommandLog::default();
        assert!(!log.add("download:0x1000"));
        assert!(log.take().is_none());

        log.start("download:0x1000");
        assert!(log.add("stream-flash:fvm:0x0:0x1234"));
        assert!(log.add("stream-fill:fvm:0x1000:0x2000:0x0"));
        assert!(log.add("download:0x1000"));
        assert!(log.add("stream-flash:fvm:0x3000:0x5678"));
        assert!(!log.add("getvar:version"));

        let summary = log.take().unwrap();
        assert_eq!(summary.to_string(), "4 more: download x1, stream-flash x2, stream-fill x1");
        assert!(log.take().is_none());
    }

    #[test]
    fn test_async_stream_flash_fill_does_not_starve_concurrent_download() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_gpt_device(include_bytes!("../../../libstorage/test/gpt_test_1.bin"));
        storage[0].get_blk_io().set_blocking(true);
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(2)]); 2]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let async_task_state = Shared::from(AsyncTaskState::default());
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { async_task_state: Some(&async_task_state), ..Default::default() },
        );
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        // Querying max-download-size must not hoard a pool buffer.
        assert_eq!(block_on(gbl_fb.state.max_download_size()), KiB!(2));
        {
            let b0 = dl_buffers.allocate();
            let b1 = dl_buffers.allocate();
            assert!(b0.is_some() && b1.is_some());
        }

        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();

        // Queue async `stream-flash` (takes buffer #0) followed immediately by `stream-fill`.
        let chunk1 = [0x55u8; KiB!(2)];
        let crc1 = crc32fast::hash(&chunk1);
        set_download(&mut gbl_fb, &chunk1);
        let flash_cmd = format!("stream-flash:boot_a:0:{crc1:#x}");
        block_on(gbl_fb.stream(flash_cmd.as_str().try_into().unwrap(), &resp)).unwrap();

        let fill_cmd = "stream-fill:boot_a:0x800:0x800:0xF005500F";
        block_on(gbl_fb.stream(fill_cmd.try_into().unwrap(), &resp)).unwrap();

        // Buffer #1 must remain free so the next `download` can overlap with disk I/O!
        {
            let concurrent_dl_buf = dl_buffers.allocate();
            assert!(
                concurrent_dl_buf.is_some(),
                "Queued stream-fill must not claim the second download buffer while stream-flash is still running"
            );
        }

        tasks.borrow_mut().run_with_state(&async_task_state);
        assert_eq!(fetch(&mut gbl_fb, "boot_a".into(), 0, KiB!(2)).unwrap(), chunk1);
        assert_eq!(
            fetch(&mut gbl_fb, "boot_a".into(), KiB!(2), KiB!(2)).unwrap(),
            [0xF005500Fu32; KiB!(2) / size_of::<u32>()].as_bytes()
        );
    }

    #[test]
    fn test_custom_command_exec_invalidates_cached_download_crc() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        let buffers = vec![Some(vec![0u8; KiB!(2)]); 1];
        let mut handler = |cmd: Vec<String>, download: &mut [u8], download_used: usize| {
            if cmd == ["oem mutate-download"] {
                download[..download_used].fill(0xbb);
                Ok(CommandExecType::CustomImpl)
            } else {
                Ok(CommandExecType::DefaultImpl)
            }
        };
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        gbl_ops.fastboot_command_exec_handler = Some(&mut handler);

        let orig = [0xaau8; KiB!(1)];
        let mutated = [0xbbu8; KiB!(1)];
        let orig_crc = crc32fast::hash(&orig);
        let mutated_crc = crc32fast::hash(&mutated);

        let listener: SharedTestListener = Default::default();
        let (transports, tcp) = (&mut [&listener], &listener);
        // 1. Download `orig`, mutate via custom command, then try `stream-flash` with stale CRC.
        listener.add_transport_input(b"download:0x400");
        listener.add_transport_input(&orig);
        listener.add_transport_input(b"oem mutate-download");
        listener.add_transport_input(format!("stream-flash:boot_a:0:{orig_crc:#x}").as_bytes());
        // 2. Download `orig`, mutate via custom command, then `stream-flash` with mutated CRC.
        listener.add_transport_input(b"download:0x400");
        listener.add_transport_input(&orig);
        listener.add_transport_input(b"oem mutate-download");
        listener.add_transport_input(format!("stream-flash:boot_a:0:{mutated_crc:#x}").as_bytes());
        listener.add_transport_input(b"continue");

        block_on(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            transports,
            Some(tcp),
            Default::default(),
        ));

        let expected_fail =
            format!("FAILChecksum mismatch: expected {orig_crc:#x}, got {mutated_crc:#x}");
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00000400",
                b"OKAY",
                b"OKAY",
                expected_fail.as_bytes(),
                b"DATA00000400",
                b"OKAY",
                b"OKAY",
                b"OKAY",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(
            &storage[0].partition_io(None).unwrap().dev().io().storage().deref()[..KiB!(1)],
            &mutated[..]
        );
    }

    #[test]
    fn test_error_paths_flush_data_command_log() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", [0u8; KiB!(4)]);
        let dl_buffers = Shared::from(vec![Some(vec![0u8; KiB!(2)]); 1]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            Default::default(),
        );
        let resp: TestResponder = Default::default();

        // Simulate a run of suppressed data commands followed by a failing `stream` command.
        gbl_fb.log_command("download:0x800");
        gbl_fb.log_command("stream-fill:boot_a:0x0:0x800:0x0");
        gbl_fb.log_command("stream-flash:missing_part:0x0:0x0");
        assert!(
            gbl_fb.state.data_command_log.stream_fill == 1
                && gbl_fb.state.data_command_log.stream_flash == 1
        );
        assert!(block_on(
            gbl_fb.stream("stream-flash:missing_part:0x0:0x0".try_into().unwrap(), &resp)
        )
        .is_err());
        assert!(
            gbl_fb.state.data_command_log.take().is_none(),
            "stream() error path must flush data_command_log before logging the failure"
        );
    }

    const TEST_SLICE_256K: Option<NonZeroU64> = NonZeroU64::new(KiB!(256) as u64);

    /// Wrapper around [`SharedTestListener`] reporting a 256 KiB `MAX_SYNC_WRITE_SLICE` on both
    /// [`Transport`] and [`TcpStream`].
    struct SlicedTestListener<'a, 'b>(&'a SharedTestListener<'b>);

    impl Transport for SlicedTestListener<'_, '_> {
        const MAX_SYNC_WRITE_SLICE: Option<NonZeroU64> = TEST_SLICE_256K;

        async fn receive(&mut self, out: &mut [u8]) -> fastboot::Result<(usize, usize)> {
            (&*self.0).receive(out).await
        }

        async fn send_packet(&mut self, packet: &[u8]) -> fastboot::Result<()> {
            (&*self.0).send_packet(packet).await
        }
    }

    impl GblGenericTransport for SlicedTestListener<'_, '_> {
        fn has_packet(&mut self) -> bool {
            (&*self.0).has_packet()
        }
    }

    impl TcpStream for SlicedTestListener<'_, '_> {
        const MAX_SYNC_WRITE_SLICE: Option<NonZeroU64> = TEST_SLICE_256K;

        async fn read(&mut self, out: &mut [u8]) -> fastboot::Result<usize> {
            (&*self.0).read(out).await
        }

        async fn write_exact(&mut self, data: &[u8]) -> fastboot::Result<()> {
            (&*self.0).write_exact(data).await
        }
    }

    impl GblTcpStream for SlicedTestListener<'_, '_> {
        fn accept_new(&mut self) -> bool {
            (&*self.0).accept_new()
        }
    }

    /// Creates a two-partition (`part_0`, `part_1`) 1 MiB RAM storage fixture for sync write
    /// slicing tests.
    fn make_two_part_storage() -> FakeGblOpsStorage {
        let mut storage = FakeGblOpsStorage::default();
        for name in [c"part_0", c"part_1"] {
            storage.0.push(
                TestGblDisk::new_raw(
                    Disk::new_ram_alloc(512, 512, vec![0u8; MiB!(1)]).unwrap(),
                    name,
                )
                .unwrap(),
            );
        }
        storage
    }

    #[test]
    fn test_sync_write_slicing_stream_flash_budget_and_wait_drain() {
        let storage = make_two_part_storage();
        let dl_buffers = Shared::from(vec![
            Some(AlignedBuffer::new(MiB!(1), 512)),
            Some(AlignedBuffer::new(MiB!(1), 512)),
        ]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let async_task_state = Shared::from(AsyncTaskState::default());
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { async_task_state: Some(&async_task_state), ..Default::default() },
        );
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();
        let part0 = storage[0].partition_io(None).unwrap();
        let part1 = storage[1].partition_io(None).unwrap();
        let io0 = part0.dev().io();
        let io1 = part1.dev().io();
        io0.reset_accesses();
        io1.reset_accesses();

        // Two queued `StreamFlash` tasks share one 256 KiB sync write budget per `poll_all` pass,
        // yield once on scheduling, and drain unchunked under `WaitingForAsyncTasksGuard`.
        let payload0 = vec![0xa5u8; MiB!(1)];
        let crc0 = crc32fast::hash(&payload0);
        let payload1 = vec![0x5au8; KiB!(512)];
        let crc1 = crc32fast::hash(&payload1);
        let _transport_guard = ActiveTransportGuard::new(Some(&async_task_state), TEST_SLICE_256K);
        set_download(&mut gbl_fb, &payload0);
        let cmd0 = format!("stream-flash:part_0:0:{crc0:#x}");
        block_on(gbl_fb.stream(cmd0.as_str().try_into().unwrap(), &resp)).unwrap();
        assert_eq!(io0.num_writes(), 0);

        set_download(&mut gbl_fb, &payload1);
        let cmd1 = format!("stream-flash:part_1:0:{crc1:#x}");
        block_on(gbl_fb.stream(cmd1.as_str().try_into().unwrap(), &resp)).unwrap();
        assert_eq!(io0.num_writes(), 1);
        assert_eq!(io1.num_writes(), 0);

        // Second pass: task #0 writes its second 256 KiB slice; task #1 stays deferred.
        assert_eq!(tasks.borrow_mut().poll_all(Some(&async_task_state)), 2);
        assert_eq!(io0.num_writes(), 2);
        assert_eq!(io1.num_writes(), 0);

        // Entering `WaitingForAsyncTasksGuard` drains remaining bytes unchunked.
        {
            let _wait_guard = WaitingForAsyncTasksGuard::new(Some(&async_task_state));
            assert_eq!(tasks.borrow_mut().poll_all(Some(&async_task_state)), 0);
        }
        assert_eq!(io0.num_writes(), 3);
        assert_eq!(io1.num_writes(), 1);
        assert_eq!(io0.storage().deref(), payload0.as_slice());
        assert_eq!(&io1.storage().deref()[..KiB!(512)], payload1.as_slice());
    }

    #[test]
    fn test_sync_write_slicing_guard_drop_drains_remaining_write() {
        let storage = make_two_part_storage();
        let dl_buffers = Shared::from(vec![Some(AlignedBuffer::new(MiB!(1), 512))]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let async_task_state = Shared::from(AsyncTaskState::default());
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { async_task_state: Some(&async_task_state), ..Default::default() },
        );
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();
        let part0 = storage[0].partition_io(None).unwrap();
        let io0 = part0.dev().io();
        io0.reset_accesses();

        // Dropping `ActiveTransportGuard` mid-task resets `max_sync_write_slice` to `None`, so the
        // next `poll_all` drains the remaining 768 KiB in a single unchunked write.
        let payload = vec![0x3cu8; MiB!(1)];
        let crc = crc32fast::hash(&payload);
        let transport_guard = ActiveTransportGuard::new(Some(&async_task_state), TEST_SLICE_256K);
        set_download(&mut gbl_fb, &payload);
        let cmd = format!("stream-flash:part_0:0:{crc:#x}");
        block_on(gbl_fb.stream(cmd.as_str().try_into().unwrap(), &resp)).unwrap();
        assert_eq!(io0.num_writes(), 0);

        assert_eq!(tasks.borrow_mut().poll_all(Some(&async_task_state)), 1);
        assert_eq!(io0.num_writes(), 1);
        drop(transport_guard);

        assert_eq!(tasks.borrow_mut().poll_all(Some(&async_task_state)), 0);
        assert_eq!(io0.num_writes(), 2);
        assert_eq!(io0.storage().deref(), payload.as_slice());
    }

    #[test]
    fn test_sync_write_slicing_fill_yields_and_slices_writes() {
        let storage = make_two_part_storage();
        let dl_buffers = Shared::from(vec![Some(AlignedBuffer::new(MiB!(1), 512))]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let async_task_state = Shared::from(AsyncTaskState::default());
        let tasks = vec![].into();
        let parts = gbl_ops.disks();
        let mut gbl_fb = GblFastboot::new(
            &mut gbl_ops,
            parts,
            Task::run,
            &tasks,
            &dl_buffers,
            GblFbData { async_task_state: Some(&async_task_state), ..Default::default() },
        );
        let tasks = gbl_fb.tasks();
        let resp: TestResponder = Default::default();

        block_on(oem(&mut gbl_fb, "gbl-enable-async-task", &resp)).unwrap();
        let part0 = storage[0].partition_io(None).unwrap();
        let io0 = part0.dev().io();
        io0.reset_accesses();

        // `Fill` yields once on scheduling and writes one 256 KiB slice per `poll_all` pass.
        let _transport_guard = ActiveTransportGuard::new(Some(&async_task_state), TEST_SLICE_256K);
        let fill_cmd = "stream-fill:part_0:0x0:0x100000:0x12345678";
        block_on(gbl_fb.stream(fill_cmd.try_into().unwrap(), &resp)).unwrap();
        assert_eq!(io0.num_writes(), 0);
        for expected_writes in 1..=3 {
            assert_eq!(tasks.borrow_mut().poll_all(Some(&async_task_state)), 1);
            assert_eq!(io0.num_writes(), expected_writes);
        }
        assert_eq!(tasks.borrow_mut().poll_all(Some(&async_task_state)), 0);
        assert_eq!(io0.num_writes(), 4);
        assert_eq!(
            io0.storage().deref(),
            vec![0x12345678u32; MiB!(1) / size_of::<u32>()].as_bytes()
        );
    }

    #[test]
    fn test_sliced_transport_and_tcp_slice_stream_flash_and_fill_only() {
        let sparse_raw = include_bytes!("../../testdata/sparse_test_raw.bin");
        let sparse = include_bytes!("../../testdata/sparse_test.bin");

        // Measure baseline write count of `sparse_test.bin` on an unsliced transport so we can
        // verify `FlashSparse` performs the exact same unchunked writes on sliced transports.
        let expected_sparse_writes = {
            let mut storage = FakeGblOpsStorage::default();
            storage.0.push(
                TestGblDisk::new_raw(
                    Disk::new_ram_alloc(512, 512, vec![0u8; sparse_raw.len()]).unwrap(),
                    c"sparse",
                )
                .unwrap(),
            );
            let dl_buffers =
                Shared::from(vec![Some(AlignedBuffer::new(sparse.len() + KiB!(8), 512))]);
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;
            let tasks = vec![].into();
            let parts = gbl_ops.disks();
            let mut gbl_fb = GblFastboot::new(
                &mut gbl_ops,
                parts,
                Task::run,
                &tasks,
                &dl_buffers,
                Default::default(),
            );
            let resp: TestResponder = Default::default();
            let part = storage[0].partition_io(None).unwrap();
            let io = part.dev().io();
            io.reset_accesses();
            set_download(&mut gbl_fb, sparse);
            block_on(gbl_fb.flash("sparse", &resp)).unwrap();
            io.num_writes()
        };

        // Both a `GblGenericTransport` with `MAX_SYNC_WRITE_SLICE = Some(256 KiB)` (`use_tcp =
        // false`) and a `TcpStream` with `MAX_SYNC_WRITE_SLICE = Some(256 KiB)` (`use_tcp = true`)
        // slice sync `StreamFlash` and `Fill` into four 256 KiB writes while leaving `Flash` (1
        // write) and `FlashSparse` (`expected_sparse_writes`) unchunked.
        for use_tcp in [false, true] {
            let mut storage = FakeGblOpsStorage::default();
            storage.0.push(
                TestGblDisk::new_raw(
                    Disk::new_ram_alloc(512, 512, vec![0u8; MiB!(3)]).unwrap(),
                    c"part",
                )
                .unwrap(),
            );
            storage.0.push(
                TestGblDisk::new_raw(
                    Disk::new_ram_alloc(512, 512, vec![0u8; sparse_raw.len()]).unwrap(),
                    c"sparse",
                )
                .unwrap(),
            );
            let buffers = vec![
                Some(AlignedBuffer::new(MiB!(1), 512)),
                Some(AlignedBuffer::new(MiB!(1), 512)),
            ];
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;
            let listener: SharedTestListener = Default::default();

            let enqueue_cmd = |cmd: &[u8]| {
                if use_tcp {
                    listener.add_tcp_length_prefixed_input(cmd);
                } else {
                    listener.add_transport_input(cmd);
                }
            };

            let stream_payload = vec![0x77u8; MiB!(1)];
            let stream_crc = crc32fast::hash(&stream_payload);
            let raw_payload = vec![0x88u8; MiB!(1)];

            if use_tcp {
                listener.add_tcp_input(b"FB01");
            }
            // Overlap 1 MiB `stream-flash` (4 slices) with a 1 MiB `download` (for `flash` later),
            // then overlap 1 MiB `stream-fill` (4 slices) with a second `download`, then run raw
            // `flash` (1 unchunked write) and `flash:sparse` (`expected_sparse_writes` writes).
            enqueue_cmd(b"oem gbl-enable-async-task");
            enqueue_cmd(b"download:0x100000");
            enqueue_cmd(&stream_payload);
            enqueue_cmd(format!("stream-flash:part:0:{stream_crc:#x}").as_bytes());
            enqueue_cmd(b"download:0x100000");
            enqueue_cmd(&raw_payload);
            enqueue_cmd(b"oem gbl-sync-tasks");
            enqueue_cmd(b"stream-fill:part:0x100000:0x100000:0xfeedface");
            enqueue_cmd(b"download:0x100000");
            enqueue_cmd(&raw_payload);
            enqueue_cmd(b"oem gbl-sync-tasks");
            // `Flash` on a 1 MiB raw image: must run unchunked (1 write).
            enqueue_cmd(b"download:0x100000");
            enqueue_cmd(&raw_payload);
            enqueue_cmd(b"flash:part//200000");
            enqueue_cmd(b"oem gbl-sync-tasks");
            // `FlashSparse`: must run unchunked (`expected_sparse_writes`).
            enqueue_cmd(format!("download:{:#x}", sparse.len()).as_bytes());
            enqueue_cmd(sparse);
            enqueue_cmd(b"flash:sparse");
            enqueue_cmd(b"oem gbl-sync-tasks");
            enqueue_cmd(b"continue");

            let part = storage[0].partition_io(None).unwrap();
            let io = part.dev().io();
            let sparse_part = storage[1].partition_io(None).unwrap();
            let sparse_io = sparse_part.dev().io();
            io.reset_accesses();
            sparse_io.reset_accesses();

            if use_tcp {
                let empty_transports: &mut [&SharedTestListener] = &mut [];
                block_on(run_gbl_fastboot_stack::<2>(
                    &mut gbl_ops,
                    buffers,
                    empty_transports,
                    Some(SlicedTestListener(&listener)),
                    Default::default(),
                ));
            } else {
                let mut transports = [SlicedTestListener(&listener)];
                block_on(run_gbl_fastboot_stack::<2>(
                    &mut gbl_ops,
                    buffers,
                    &mut transports,
                    None::<&SharedTestListener>,
                    Default::default(),
                ));
            }

            // 4 (`StreamFlash`) + 4 (`Fill`) + 1 (`Flash`) = 9 writes on `part`.
            assert_eq!(io.num_writes(), 9, "use_tcp={use_tcp}");
            assert_eq!(sparse_io.num_writes(), expected_sparse_writes, "use_tcp={use_tcp}");
            assert_eq!(&io.storage().deref()[..MiB!(1)], stream_payload.as_slice());
            assert_eq!(
                &io.storage().deref()[MiB!(1)..MiB!(2)],
                vec![0xfeedfaceu32; MiB!(1) / size_of::<u32>()].as_bytes()
            );
            assert_eq!(&io.storage().deref()[MiB!(2)..MiB!(3)], raw_payload.as_slice());
            assert_eq!(sparse_io.storage().deref(), sparse_raw);
        }
    }

    #[test]
    fn test_unsliced_transport_and_async_storage_write_unchunked() {
        // Default `GblGenericTransport` (`None`) on sync storage AND sliced transport on async
        // storage (`io.is_async() == true`) both execute 1 unchunked write per command (`3` total).
        for storage_is_async in [false, true] {
            let mut storage = FakeGblOpsStorage::default();
            let mut disk = Disk::new_ram_alloc(512, 512, vec![0u8; MiB!(3)]).unwrap();
            disk.io_mut().set_async(storage_is_async);
            storage.0.push(TestGblDisk::new_raw(disk, c"part").unwrap());
            let buffers = vec![
                Some(AlignedBuffer::new(MiB!(1), 512)),
                Some(AlignedBuffer::new(MiB!(1), 512)),
            ];
            let mut gbl_ops = FakeGblOps::new(&storage);
            gbl_ops.avb_device_status.is_unlocked = true;
            let listener: SharedTestListener = Default::default();

            let flash_payload = vec![0x55u8; MiB!(1)];
            let crc = crc32fast::hash(&flash_payload);
            let raw_payload = vec![0x66u8; MiB!(1)];

            listener.add_transport_input(b"oem gbl-enable-async-task");
            listener.add_transport_input(b"download:0x100000");
            listener.add_transport_input(&flash_payload);
            listener.add_transport_input(format!("stream-flash:part:0:{crc:#x}").as_bytes());
            listener.add_transport_input(b"download:0x100000");
            listener.add_transport_input(&raw_payload);
            listener.add_transport_input(b"oem gbl-sync-tasks");
            listener.add_transport_input(b"stream-fill:part:0x100000:0x100000:0x89abcdef");
            listener.add_transport_input(b"download:0x100000");
            listener.add_transport_input(&raw_payload);
            listener.add_transport_input(b"oem gbl-sync-tasks");
            listener.add_transport_input(b"flash:part//200000");
            listener.add_transport_input(b"oem gbl-sync-tasks");
            listener.add_transport_input(b"continue");

            let part = storage[0].partition_io(None).unwrap();
            let io = part.dev().io();
            io.reset_accesses();
            if storage_is_async {
                let mut transports = [SlicedTestListener(&listener)];
                block_on(run_gbl_fastboot_stack::<2>(
                    &mut gbl_ops,
                    buffers,
                    &mut transports,
                    None::<&SharedTestListener>,
                    Default::default(),
                ));
            } else {
                let mut transports = [&listener];
                block_on(run_gbl_fastboot_stack::<2>(
                    &mut gbl_ops,
                    buffers,
                    &mut transports,
                    None::<&SharedTestListener>,
                    Default::default(),
                ));
            }
            assert_eq!(io.num_writes(), 3, "storage_is_async={storage_is_async}");
            assert_eq!(&io.storage().deref()[..MiB!(1)], flash_payload.as_slice());
            assert_eq!(
                &io.storage().deref()[MiB!(1)..MiB!(2)],
                vec![0x89abcdefu32; MiB!(1) / size_of::<u32>()].as_bytes()
            );
            assert_eq!(&io.storage().deref()[MiB!(2)..MiB!(3)], raw_payload.as_slice());
        }
    }

    #[test]
    fn test_active_transport_guard_restores_unsliced_on_switch() {
        let payload = vec![0x99u8; MiB!(1)];
        let crc = crc32fast::hash(&payload);

        // Verify that disconnecting from a sliced `TcpStream` (`Some(256 KiB)`) drops its
        // `ActiveTransportGuard`, so continuing on an unsliced `GblGenericTransport` (`None`)
        // executes an unchunked write.
        let mut storage = FakeGblOpsStorage::default();
        storage.0.push(
            TestGblDisk::new_raw(
                Disk::new_ram_alloc(512, 512, vec![0u8; MiB!(2)]).unwrap(),
                c"part",
            )
            .unwrap(),
        );
        let buffers =
            vec![Some(AlignedBuffer::new(MiB!(1), 512)), Some(AlignedBuffer::new(MiB!(1), 512))];
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let sliced_tcp: SharedTestListener = Default::default();
        let unsliced_transport: SharedTestListener = Default::default();

        sliced_tcp.add_tcp_input(b"FB01");
        sliced_tcp.add_tcp_length_prefixed_input(b"oem gbl-enable-async-task");
        sliced_tcp.add_tcp_length_prefixed_input(b"download:0x100000");
        sliced_tcp.add_tcp_length_prefixed_input(&payload);
        sliced_tcp
            .add_tcp_length_prefixed_input(format!("stream-flash:part:0:{crc:#x}").as_bytes());
        sliced_tcp.add_tcp_length_prefixed_input(b"download:0x100000");
        sliced_tcp.add_tcp_length_prefixed_input(&payload);
        sliced_tcp.add_tcp_length_prefixed_input(b"oem gbl-sync-tasks");

        let part = storage[0].partition_io(None).unwrap();
        let io = part.dev().io();
        io.reset_accesses();
        let mut transports = [&unsliced_transport];
        let mut fb_fut = pin!(run_gbl_fastboot_stack::<2>(
            &mut gbl_ops,
            buffers,
            &mut transports,
            Some(SlicedTestListener(&sliced_tcp)),
            Default::default(),
        ));
        // Poll until all queued TCP input is consumed and all 4 sliced writes complete, then poll
        // once more so `run_session()` observes EOF and drops its `ActiveTransportGuard`.
        let mut polls = 0;
        while !sliced_tcp.lock().tcp_in_queue.is_empty() || io.num_writes() < 4 {
            assert!(poll(&mut fb_fut).is_none());
            polls += 1;
            assert!(polls < 1000, "TCP session did not finish within expected poll bound");
        }
        assert!(poll(&mut fb_fut).is_none());
        assert_eq!(io.num_writes(), 4);

        io.reset_accesses();
        unsliced_transport.add_transport_input(b"download:0x100000");
        unsliced_transport.add_transport_input(&payload);
        unsliced_transport
            .add_transport_input(format!("stream-flash:part:0x100000:{crc:#x}").as_bytes());
        unsliced_transport.add_transport_input(b"download:0x100000");
        unsliced_transport.add_transport_input(&payload);
        unsliced_transport.add_transport_input(b"oem gbl-sync-tasks");
        unsliced_transport.add_transport_input(b"continue");
        block_on(fb_fut);
        assert_eq!(io.num_writes(), 1);
    }

    /// Creates a test storage containing a zeroed 64 KiB `misc` partition.
    fn make_gsi_test_storage() -> FakeGblOpsStorage {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", vec![0u8; KiB!(64)]);
        storage
    }

    /// Writes a [`RawMiscGsiMessage`] to `misc`, e.g. to simulate an invalid or corrupt message.
    fn write_raw_misc_gsi_message<'a>(ops: &mut impl GblOps<'a>, mut raw: RawMiscGsiMessage) {
        ops.write_to_partition_sync(
            MISC_PARTITION,
            MiscGsiMessage::OFFSET_IN_MISC,
            raw.as_mut_bytes(),
        )
        .unwrap();
    }

    /// Checks that `gsi:status`, `gsi:wipe`, and `gsi:disable` all fail with `fail_msg` when
    /// `misc` contains `raw`.
    fn check_gsi_error(raw: RawMiscGsiMessage, fail_msg: &[u8]) {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        write_raw_misc_gsi_message(&mut gbl_ops, raw);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"gsi:status", b"gsi:wipe", b"gsi:disable", b"continue"],
            &[fail_msg, fail_msg, fail_msg, b"OKAY"],
        );
    }

    /// Writes a `MiscGsiMessage` with `status` and `slot` and checks `gsi:status` output.
    fn check_gsi_status(status: MiscGsiStatus, slot: &str, expected: &[&[u8]]) {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(status);
        gsi.set_active_slot(slot).unwrap();
        write_misc_gsi_message(&mut gbl_ops, gsi).unwrap();
        check_fastboot_commands(&mut gbl_ops, &[b"gsi:status", b"continue"], expected);
    }

    #[test]
    fn test_fastboot_gsi_zeroed_misc() {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        check_fastboot_commands(
            &mut gbl_ops,
            &[b"gsi:status", b"gsi:wipe", b"gsi:disable", b"continue"],
            &[
                b"FAILNo DSU is installed",
                b"FAILNo DSU is installed",
                b"FAILNo DSU is installed",
                b"OKAY",
            ],
        );
    }

    #[test]
    fn test_fastboot_gsi_undefined_status() {
        check_gsi_error(MiscGsiMessage::default().into(), b"FAILNo DSU is installed");
    }

    #[test]
    fn test_fastboot_gsi_unsupported_version() {
        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(MiscGsiStatus::BootSuccess);
        let mut raw = RawMiscGsiMessage::from(gsi);
        raw.version = 2;
        check_gsi_error(raw, b"FAILUnsupportedVersion");
    }

    #[test]
    fn test_fastboot_gsi_invalid_status() {
        let mut raw = RawMiscGsiMessage::from(MiscGsiMessage::default());
        raw.status = 0xff;
        check_gsi_error(raw, b"FAILInvalidInput");
    }

    #[test]
    fn test_fastboot_gsi_status() {
        check_gsi_status(
            MiscGsiStatus::BootAttempt(0),
            "dsu",
            &[b"INFOBootAttempt(0)", b"INFOActive slot: dsu", b"OKAY", b"OKAY"],
        );
    }

    #[test]
    fn test_fastboot_gsi_status_empty_active_slot() {
        check_gsi_status(
            MiscGsiStatus::Wipe,
            "",
            &[b"INFOWipe", b"INFOActive slot: ", b"OKAY", b"OKAY"],
        );
    }

    #[test]
    fn test_fastboot_gsi_corrupt_active_slot() {
        // Corrupt `active_slot` (missing NUL terminator) fails cleanly when reading the active DSU
        // slot without emitting partial `INFO` output.
        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(MiscGsiStatus::BootSuccess);
        let mut raw = RawMiscGsiMessage::from(gsi);
        raw.active_slot.fill(b'x');
        check_gsi_error(raw, b"FAILInvalidInput");
    }

    #[test]
    fn test_fastboot_gsi_disable() {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(MiscGsiStatus::BootAttempt(3));
        gsi.set_active_slot("dsu").unwrap();
        write_misc_gsi_message(&mut gbl_ops, gsi).unwrap();

        check_fastboot_commands(&mut gbl_ops, &[b"gsi:disable", b"continue"], &[b"OKAY", b"OKAY"]);

        gsi.set_status(MiscGsiStatus::Disabled);
        assert_eq!(read_misc_gsi_message(&mut gbl_ops), Ok(gsi));
    }

    #[test]
    fn test_fastboot_gsi_wipe() {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(MiscGsiStatus::BootAttempt(2));
        gsi.set_active_slot("dsu").unwrap();
        write_misc_gsi_message(&mut gbl_ops, gsi).unwrap();

        check_fastboot_commands(&mut gbl_ops, &[b"gsi:wipe", b"continue"], &[b"OKAY", b"OKAY"]);

        gsi.set_status(MiscGsiStatus::Wipe);
        assert_eq!(read_misc_gsi_message(&mut gbl_ops), Ok(gsi));
    }

    #[test]
    fn test_fastboot_gsi_locked_dsu_locked_device() {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = false;

        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(MiscGsiStatus::BootSuccess);
        gsi.set_active_slot("dsu.lock").unwrap();
        write_misc_gsi_message(&mut gbl_ops, gsi).unwrap();

        check_fastboot_commands(
            &mut gbl_ops,
            &[b"gsi:wipe", b"gsi:disable", b"gsi:status", b"continue"],
            &[
                b"FAILCommand not available on locked DSU/devices",
                b"FAILCommand not available on locked DSU/devices",
                b"INFOBootSuccess",
                b"INFOActive slot: dsu.lock",
                b"OKAY",
                b"OKAY",
            ],
        );
        assert_eq!(read_misc_gsi_message(&mut gbl_ops).unwrap(), gsi);
    }

    #[test]
    fn test_fastboot_gsi_locked_dsu_lock_state_error() {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status = avb::IoError::Io.into();

        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(MiscGsiStatus::BootSuccess);
        gsi.set_active_slot("dsu.lock").unwrap();
        write_misc_gsi_message(&mut gbl_ops, gsi).unwrap();

        check_fastboot_commands(
            &mut gbl_ops,
            &[b"gsi:wipe", b"gsi:disable", b"continue"],
            &[
                b"FAILFailed to read lock state: I/O error",
                b"FAILFailed to read lock state: I/O error",
                b"OKAY",
            ],
        );
        assert_eq!(read_misc_gsi_message(&mut gbl_ops).unwrap(), gsi);
    }

    #[test]
    fn test_fastboot_gsi_locked_dsu_unlocked_device() {
        let storage = make_gsi_test_storage();
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;

        let mut gsi = MiscGsiMessage::default();
        gsi.set_status(MiscGsiStatus::BootSuccess);
        gsi.set_active_slot("dsu.lock").unwrap();
        write_misc_gsi_message(&mut gbl_ops, gsi).unwrap();

        check_fastboot_commands(
            &mut gbl_ops,
            &[b"gsi:disable", b"gsi:wipe", b"continue"],
            &[b"OKAY", b"OKAY", b"OKAY"],
        );
        assert_eq!(
            read_misc_gsi_message(&mut gbl_ops).unwrap().status(),
            Ok(Some(MiscGsiStatus::Wipe))
        );
    }

    /// Creates a blocking 2-scratch-buffer GPT disk containing `vbmeta_a` (populated with
    /// `android/vbmeta_v2_a.img`) plus `extra_parts`, enabling `set_blocking(true)` so async
    /// storage writers stay in flight across polls.
    fn make_blocking_android_gpt_storage(extra_parts: &[(&str, usize)]) -> FakeGblOpsStorage {
        let vbmeta_img = read_test_data("android/vbmeta_v2_a.img");
        let mut storage = FakeGblOpsStorage::default();
        storage.0.push(TestGblDisk::new_gpt(
            Disk::new_ram_alloc(512, 512, vec![0u8; KiB!(256)]).unwrap(),
            new_gpt_max(),
        ));
        let mut builder = storage[0].gpt_builder().unwrap();
        let parts = core::iter::once(("vbmeta_a", vbmeta_img.len().next_multiple_of(512)))
            .chain(extra_parts.iter().copied());
        for (idx, (name, size)) in parts.enumerate() {
            let uid = [u8::try_from(idx + 1).unwrap(); GPT_GUID_LEN];
            builder.add(name, [1u8; GPT_GUID_LEN], uid, 0, Some(size as u64)).unwrap();
        }
        block_on(builder.persist()).unwrap();
        let mut vbmeta_data = vbmeta_img;
        block_on(storage[0].partition_io(Some("vbmeta_a")).unwrap().write(0, &mut vbmeta_data))
            .unwrap();
        storage[0].get_blk_io().set_blocking(true);
        storage
    }

    /// Reads `size` bytes from GPT partition `name` on disk 0.
    fn read_gpt_partition(storage: &FakeGblOpsStorage, name: &str, size: usize) -> Vec<u8> {
        let mut buf = vec![0u8; size];
        block_on(storage[0].partition_io(Some(name)).unwrap().read(0, &mut buf[..])).unwrap();
        buf
    }

    #[test]
    fn test_boot_syncs_pending_async_fill_and_flash_with_two_disk_scratch_buffers() {
        // Reproduce the `Disk::pool` exhaustion deadlock when a 3-slot download buffer pool lets
        // two concurrent background disk writers (`Fill` + `StreamFlash`) hold both scratch
        // buffers of a 2-scratch-buffer GPT disk while a boot image is staged in the third slot
        // and `boot` performs synchronous partition reads (`vbmeta_a`).
        let boot_img = read_test_data("android/boot_v2_a.img");
        let storage =
            make_blocking_android_gpt_storage(&[("part_fill", KiB!(16)), ("part_flash", KiB!(16))]);

        let mut gbl_ops = default_test_gbl_ops(&storage);
        gbl_ops.current_slot = Some(Ok(0));
        gbl_ops.avb_device_status.is_unlocked = true;

        let async_task_state = Shared::from(AsyncTaskState::default());
        let mut result = GblFastbootResult::default();
        let mut boot_buffer = TestBootBuffer::new();
        let buffer_pool = Shared::from(vec![Some(vec![0u8; boot_img.len().max(KiB!(64))]); 3]);
        let listener: SharedTestListener = Default::default();

        let flash_payload = vec![0x5Au8; KiB!(16)];
        let flash_crc = crc32fast::hash(&flash_payload);

        listener.add_transport_input(b"oem gbl-enable-async-task");
        listener.add_transport_input(b"stream-fill:part_fill:0x0:0x4000:0x13579bdf");
        listener.add_transport_input(format!("download:{:#x}", flash_payload.len()).as_bytes());
        listener.add_transport_input(&flash_payload);
        listener
            .add_transport_input(format!("stream-flash:part_flash:0x0:{flash_crc:#x}").as_bytes());
        listener.add_transport_input(format!("download:{:#x}", boot_img.len()).as_bytes());
        listener.add_transport_input(&boot_img);
        listener.add_transport_input(b"boot");

        let entry = GblFastbootEntry {
            ops: &mut gbl_ops,
            boot_buffer: boot_buffer.get(),
            result: &mut result,
            load_result: None,
            async_task_state: &async_task_state,
        };
        let mut transports = [&listener];
        block_on(entry.run(&buffer_pool, Vec::new(), &mut transports, None::<&SharedTestListener>));

        let out = listener.transport_out_queue();
        assert!(
            out.iter().any(|p| p == b"INFOBoot waiting on 2 I/O task(s)"),
            "expected boot to wait on 2 pending I/O tasks:\n{}",
            listener.dump_transport_out_queue()
        );
        assert!(
            out.iter().any(|p| p == b"INFOBoot image as Android slot a"),
            "expected boot to succeed for Android slot a:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(out.back().map(Vec::as_slice), Some(b"OKAY".as_slice()));

        let (ramdisk, _, kernel, _) =
            split_loaded_android(result.loaded_image_info, boot_buffer.get()).unwrap();
        checks_loaded_v2_slot_a_unlocked_mode(ramdisk, kernel.raw());

        // Confirm both background writes landed on disk before `boot` completed.
        assert_eq!(
            read_gpt_partition(&storage, "part_fill", KiB!(16)).as_slice(),
            [0x13579bdfu32; KiB!(16) / size_of::<u32>()].as_bytes()
        );
        assert_eq!(read_gpt_partition(&storage, "part_flash", KiB!(16)), flash_payload);
    }

    fn run_fastboot_with_buffers_session(
        gbl_ops: &mut FakeGblOps<'_, '_>,
        download: &mut [u8],
        boot_buffer: BootBuffer<'_>,
        inputs: &[&[u8]],
    ) -> (SharedTestListener<'static>, GblFastbootResult) {
        let (async_task_state, mut result) =
            (Shared::from(AsyncTaskState::default()), GblFastbootResult::default());
        let listener: SharedTestListener = Default::default();
        for input in inputs {
            listener.add_transport_input(input);
        }
        let entry = GblFastbootEntry {
            ops: gbl_ops,
            boot_buffer,
            result: &mut result,
            load_result: None,
            async_task_state: &async_task_state,
        };
        let mut transports = [&listener];
        let buffers = FastbootDownloadBuffers::new(download);
        block_on(entry.run_with_buffers(
            &buffers,
            Vec::new(),
            &mut transports,
            None::<&SharedTestListener>,
        ));
        (listener, result)
    }

    fn run_single_slot_blocking_fastboot_session(
        extra_partitions: &[(&str, usize)],
        boot_buffer: BootBuffer<'_>,
        inputs: &[&[u8]],
    ) -> (FakeGblOpsStorage, SharedTestListener<'static>, GblFastbootResult) {
        let storage = make_blocking_android_gpt_storage(extra_partitions);
        let mut download = AlignedBuffer::new(MiB!(4), KiB!(4));
        let mut gbl_ops = default_test_gbl_ops(&storage);
        gbl_ops.current_slot = Some(Ok(0));
        gbl_ops.avb_device_status.is_unlocked = true;
        let (listener, result) =
            run_fastboot_with_buffers_session(&mut gbl_ops, &mut download, boot_buffer, inputs);
        drop(gbl_ops);
        (storage, listener, result)
    }

    #[test]
    fn test_run_with_buffers_dedicated_fill_allows_concurrent_downloads() {
        // `24 MiB` bulk download buffer: `max-download-size == 0x800000`, active `stream-fill`
        // (`80 MiB` = ten `8 MiB` chunks / `320` sliced `256 KiB` writes) uses the dedicated
        // `8 MiB` fill buffer, leaving BOTH `8 MiB` download buffers free for concurrent
        // `stream-flash` + `download` while `stream-fill` is still in flight.
        let mut storage = FakeGblOpsStorage::default();
        storage.0.push(
            TestGblDisk::new_raw(
                Disk::new_ram_alloc(512, 512, vec![0u8; MiB!(96)]).unwrap(),
                c"part",
            )
            .unwrap(),
        );
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let (async_task_state, mut result) =
            (Shared::from(AsyncTaskState::default()), GblFastbootResult::default());
        let mut download = AlignedBuffer::new(MiB!(24), KiB!(4));
        let listener: SharedTestListener = Default::default();

        let mut squid_payload = vec![0x11u8; MiB!(8)];
        squid_payload[..5].copy_from_slice(b"squid");
        let squid_cmd =
            format!("stream-flash:part:0x5000000:{:#x}", crc32fast::hash(&squid_payload));
        let mut clam_payload = vec![0x22u8; MiB!(8)];
        clam_payload[..4].copy_from_slice(b"clam");
        let clam_cmd = format!("stream-flash:part:0x5800000:{:#x}", crc32fast::hash(&clam_payload));
        for input in [
            b"oem gbl-enable-async-task".as_slice(),
            b"getvar:max-download-size",
            b"stream-fill:part:0x0:0x5000000:0x13579bdf",
            b"download:0x800000",
            &squid_payload,
            squid_cmd.as_bytes(),
            b"download:0x800000",
            &clam_payload,
        ] {
            listener.add_transport_input(input);
        }

        let part = storage[0].partition_io(None).unwrap();
        let io = part.dev().io();
        io.reset_accesses();

        let entry = GblFastbootEntry {
            ops: &mut gbl_ops,
            boot_buffer: Default::default(),
            result: &mut result,
            load_result: None,
            async_task_state: &async_task_state,
        };
        let mut transports = [SlicedTestListener(&listener)];
        let buffers = FastbootDownloadBuffers::new(&mut download);
        let mut fb_fut = pin!(entry.run_with_buffers(
            &buffers,
            Vec::new(),
            &mut transports,
            None::<&SharedTestListener>,
        ));

        let mut polls = 0;
        let expected_mid = make_expected_transport_out(&[
            b"OKAY",
            b"OKAY0x800000",
            b"INFOLaunched async task. Run \"oem gbl-sync-tasks\" to sync.",
            b"OKAY",
            b"DATA00800000",
            b"OKAY",
            b"OKAY",
            b"DATA00800000",
            b"OKAY",
        ]);
        while listener.transport_out_queue().len() < expected_mid.len() {
            assert!(poll(&mut fb_fut).is_none());
            polls += 1;
            // Generous hang guard so a pool-contention stall fails fast instead of spinning.
            assert!(
                polls < 2000,
                "second 8 MiB download stalled while stream-fill was active:\n{}",
                listener.dump_transport_out_queue()
            );
        }
        assert_eq!(listener.transport_out_queue(), expected_mid);
        // Verify the `80 MiB / 256 KiB = 320`-slice fill started and remained in flight holding
        // `FillBuffer` while both `8 MiB` download slots were exercised.
        let mid_writes = io.num_writes();
        assert!(
            mid_writes > 0 && mid_writes < 320,
            "expected stream-fill to still be in flight holding FillBuffer, got {mid_writes} writes"
        );

        for input in [clam_cmd.as_bytes(), b"oem gbl-sync-tasks", b"continue"] {
            listener.add_transport_input(input);
        }
        block_on(fb_fut);

        let disk = io.storage();
        assert_eq!(
            &disk.deref()[..MiB!(80)],
            vec![0x13579bdfu32; MiB!(80) / size_of::<u32>()].as_bytes()
        );
        assert_eq!(&disk.deref()[MiB!(80)..MiB!(88)], squid_payload.as_slice());
        assert_eq!(&disk.deref()[MiB!(88)..MiB!(96)], clam_payload.as_slice());
    }

    #[test]
    fn test_run_with_buffers_uncarved_fill_falls_back_to_pool() {
        // `16 MiB` bulk download buffer (`< 24 MiB`): no dedicated fill buffer is carved,
        // `max-download-size == 0x800000`, and `stream-fill` falls back cleanly to the pool.
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"part", vec![0u8; KiB!(16)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;
        let mut download = AlignedBuffer::new(MiB!(16), KiB!(4));
        let mut whelk_payload = vec![0x33u8; KiB!(8)];
        whelk_payload[..5].copy_from_slice(b"whelk");
        let whelk_cmd = format!("stream-flash:part:0x2000:{:#x}", crc32fast::hash(&whelk_payload));
        let (listener, _) = run_fastboot_with_buffers_session(
            &mut gbl_ops,
            &mut download,
            Default::default(),
            &[
                b"getvar:max-download-size",
                b"oem gbl-enable-async-task",
                b"stream-fill:part:0x0:0x2000:0x2468ace0",
                b"download:0x2000",
                &whelk_payload,
                whelk_cmd.as_bytes(),
                b"oem gbl-sync-tasks",
                b"continue",
            ],
        );
        assert_eq!(listener.transport_out_queue()[0], b"OKAY0x800000");
        let part = storage[0].partition_io(None).unwrap();
        let disk = part.dev().io().storage();
        assert_eq!(
            &disk.deref()[..KiB!(8)],
            [0x2468ace0u32; KiB!(8) / size_of::<u32>()].as_bytes()
        );
        assert_eq!(&disk.deref()[KiB!(8)..], whelk_payload.as_slice());
    }

    #[test]
    fn test_single_slot_download_buffer_async_stream_fill_interleaved_no_deadlock() {
        // Verify `< 8 MiB` single-slot `FastbootDownloadBuffers` (`fill == None`, 1 download slot)
        // remains deadlock-free under `oem gbl-enable-async-task` with blocking async I/O across
        // interleaved `stream-fill`, `download` + `stream-flash`, `oem gbl-sync-tasks`,
        // `gsi:status`, `fetch`, and `continue`.
        let flash_payload = vec![0xA5u8; KiB!(8)];
        let dl_cmd = format!("download:{:#x}", flash_payload.len());
        let sf_cmd = format!("stream-flash:part_a:0x2000:{:#x}", crc32fast::hash(&flash_payload));
        let (storage, listener, _) = run_single_slot_blocking_fastboot_session(
            &[("part_a", KiB!(16)), ("part_b", KiB!(16)), ("misc", KiB!(64))],
            Default::default(),
            &[
                b"getvar:max-download-size",
                b"oem gbl-enable-async-task",
                b"stream-fill:part_a:0x0:0x4000:0x11112222",
                b"stream-fill:part_b:0x0:0x4000:0x33334444",
                dl_cmd.as_bytes(),
                &flash_payload,
                sf_cmd.as_bytes(),
                b"oem gbl-sync-tasks",
                b"stream-fill:part_b:0x2000:0x2000:0x55556666",
                b"gsi:status",
                b"stream-fill:part_b:0x0:0x2000:0x77778888",
                b"fetch:part_b:0:0x200",
                b"stream-fill:part_a:0x0:0x1000:0x9999aaaa",
                b"continue",
            ],
        );
        let out = listener.transport_out_queue();
        assert_eq!(out.front().map(Vec::as_slice), Some(b"OKAY0x400000".as_slice()));
        assert!(
            out.iter().any(|p| p == [0x77778888u32; 512 / size_of::<u32>()].as_bytes()),
            "expected fetch to return completed fill data:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(out.back().map(Vec::as_slice), Some(b"OKAY".as_slice()));

        let actual_a = read_gpt_partition(&storage, "part_a", KiB!(16));
        assert_eq!(&actual_a[..KiB!(4)], [0x9999aaaau32; KiB!(4) / size_of::<u32>()].as_bytes());
        assert_eq!(
            &actual_a[KiB!(4)..KiB!(8)],
            [0x11112222u32; KiB!(4) / size_of::<u32>()].as_bytes()
        );
        assert_eq!(&actual_a[KiB!(8)..], flash_payload.as_slice());

        let actual_b = read_gpt_partition(&storage, "part_b", KiB!(16));
        assert_eq!(&actual_b[..KiB!(8)], [0x77778888u32; KiB!(8) / size_of::<u32>()].as_bytes());
        assert_eq!(&actual_b[KiB!(8)..], [0x55556666u32; KiB!(8) / size_of::<u32>()].as_bytes());
    }

    #[test]
    fn test_single_slot_download_buffer_async_stream_fill_boot_no_deadlock() {
        // Verify `< 8 MiB` single-slot `FastbootDownloadBuffers` (`fill == None`, 1 download slot)
        // completes back-to-back `stream-fill` -> `download` (boot image) -> `boot` cleanly under
        // `oem gbl-enable-async-task` with blocking async I/O without deadlock.
        let boot_img = read_test_data("android/boot_v2_a.img");
        let mut boot_buffer = TestBootBuffer::new();
        let boot_dl_cmd = format!("download:{:#x}", boot_img.len());
        let (storage, _, result) = run_single_slot_blocking_fastboot_session(
            &[("part_b", KiB!(16))],
            boot_buffer.get(),
            &[
                b"oem gbl-enable-async-task",
                b"stream-fill:part_b:0x0:0x4000:0xdeadbeef",
                boot_dl_cmd.as_bytes(),
                &boot_img,
                b"boot",
            ],
        );
        let (ramdisk, _, kernel, _) =
            split_loaded_android(result.loaded_image_info, boot_buffer.get()).unwrap();
        checks_loaded_v2_slot_a_unlocked_mode(ramdisk, kernel.raw());
        assert_eq!(
            read_gpt_partition(&storage, "part_b", KiB!(16)).as_slice(),
            [0xdeadbeefu32; KiB!(16) / size_of::<u32>()].as_bytes()
        );
    }

    #[test]
    fn test_run_with_buffers_reuses_outer_buffers_across_shorter_entries() {
        // Verify `FastbootDownloadBuffers` pre-allocated in an outer scope can be borrowed via
        // `&buffers` by shorter-lived `GblFastbootEntry` callbacks (matching `android_main` /
        // `zircon_main`) and reused across sequential fastboot sessions.
        fn invoke_with_shorter_entry<'a, G: GblOps<'a>>(
            ops: &mut G,
            mut run_fastboot: impl FnMut(GblFastbootEntry<'_, G>),
        ) {
            let (async_task_state, mut result) =
                (Shared::from(AsyncTaskState::default()), GblFastbootResult::default());
            run_fastboot(GblFastbootEntry {
                ops,
                boot_buffer: Default::default(),
                result: &mut result,
                load_result: None,
                async_task_state: &async_task_state,
            });
        }

        let mut download = AlignedBuffer::new(MiB!(24), KiB!(4));
        let buffers = FastbootDownloadBuffers::new(&mut download);

        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"part", vec![0u8; KiB!(16)]);
        let mut gbl_ops = FakeGblOps::new(&storage);
        gbl_ops.avb_device_status.is_unlocked = true;

        for fill_val in [0x11223344u32, 0x55667788u32] {
            let fill_cmd = format!("stream-fill:part:0x0:0x4000:{fill_val:#x}");
            let listener: SharedTestListener = Default::default();
            for input in [
                b"getvar:max-download-size".as_slice(),
                b"oem gbl-enable-async-task",
                fill_cmd.as_bytes(),
                b"oem gbl-sync-tasks",
                b"continue",
            ] {
                listener.add_transport_input(input);
            }
            invoke_with_shorter_entry(&mut gbl_ops, |entry| {
                let mut transports = [&listener];
                block_on(entry.run_with_buffers(
                    &buffers,
                    Vec::new(),
                    &mut transports,
                    None::<&SharedTestListener>,
                ));
            });
            assert_eq!(listener.transport_out_queue()[0], b"OKAY0x800000");
            let part = storage[0].partition_io(None).unwrap();
            let disk = part.dev().io().storage();
            assert_eq!(disk.deref(), [fill_val; KiB!(16) / size_of::<u32>()].as_bytes());
        }
    }
}
