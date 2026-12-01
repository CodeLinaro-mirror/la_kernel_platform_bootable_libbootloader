// Copyright (C) 2026 The Android Open Source Project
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

//! Fastboot bulk download buffer partitioning and dedicated `stream-fill` backing.

use core::{
    array::from_fn,
    mem::{align_of, size_of, take},
    ops::{Deref, DerefMut},
};
use libgblutils::{
    buffer_pool::{BufferPool, ScopedBuffer},
    shared::Shared,
};
use libutils::constants::{KiB, MiB};

/// Maximum number of bytes of a buffer that a fill task fills with its pattern and then writes
/// repeatedly. Filling a whole download buffer (hundreds of MiB) would cost tens of milliseconds
/// of CPU time per `stream-fill`, while an 8 MiB chunk initializes in well under a millisecond and
/// amortizes synchronous block write overhead across large transfers.
pub(crate) const MAX_FILL_CHUNK_SIZE: usize = MiB!(8);

/// Minimum aligned download buffer size required to split a bulk allocation into multiple download
/// buffers (and minimum per-buffer download size required before carving a dedicated fill buffer).
const MIN_SPLIT_DOWNLOAD_SIZE: usize = MiB!(8);

/// Number of parallel download buffers split from a bulk download allocation (`>= 8 MiB`).
const DOWNLOAD_BUFFER_COUNT: usize = 2;

/// Byte alignment enforced for each carved fill buffer and split download buffer (`4 KiB`).
///
/// `4 KiB` is a conservative alignment for memory buffers used with block I/O, avoiding runtime
/// data shuffling without requiring callers to query every disk's alignment upfront.
const DOWNLOAD_CHUNK_ALIGN: usize = KiB!(4);

/// Minimum aligned bulk download size (`24 MiB`) at which carving a `MAX_FILL_CHUNK_SIZE` (`8 MiB`)
/// fill buffer still leaves `DOWNLOAD_BUFFER_COUNT` download buffers of at least
/// `MIN_SPLIT_DOWNLOAD_SIZE` (`8 MiB`) each.
const MIN_CARVED_FILL_DOWNLOAD_SIZE: usize =
    MAX_FILL_CHUNK_SIZE + DOWNLOAD_BUFFER_COUNT * MIN_SPLIT_DOWNLOAD_SIZE;

/// Inline fixed-capacity download buffer array for [`FastbootDownloadBuffers`].
///
/// [`BufferPool`] has a blanket implementation for `T: DerefMut<Target = [Option<B>]>`, which
/// covers slice and vector containers rather than bare arrays `[Option<B>; N]`. Wrapping the array
/// here lets [`FastbootDownloadBuffers`] own its pool storage inline without heap allocation or
/// self-referential slice borrows.
pub(crate) struct DownloadPool<'b>([Option<&'b mut [u8]>; DOWNLOAD_BUFFER_COUNT]);

impl<'b> Deref for DownloadPool<'b> {
    type Target = [Option<&'b mut [u8]>];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'b> DerefMut for DownloadPool<'b> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Dedicated scratch slice carved from a bulk download allocation for `stream-fill` tasks.
///
/// # Invariants
/// - Any `Some(buf)` stored inside `self.0` can yield at least one `u32`-aligned word.
pub(crate) struct FillBuffer<'b>(Shared<Option<&'b mut [u8]>>);

impl<'b> FillBuffer<'b> {
    /// Creates a `FillBuffer` from `buf`, or returns `None` if `buf` is too small to hold at least
    /// one `u32`-aligned word after accounting for any unaligned leading prefix.
    pub(crate) fn new(buf: &'b mut [u8]) -> Option<Self> {
        let align_prefix = buf.as_ptr().align_offset(align_of::<u32>());
        if buf.len().saturating_sub(align_prefix) < size_of::<u32>() {
            return None;
        }
        Some(Self(Shared::from(Some(buf))))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_acquire(&self) -> Option<FillGuard<'_, 'b>> {
        let buf = self.0.borrow_mut().take()?;
        Some(FillGuard { fill: self, buf })
    }
}

/// RAII guard returning a borrowed fill slice to [`FillBuffer`] on drop.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct FillGuard<'a, 'b> {
    fill: &'a FillBuffer<'b>,
    buf: &'b mut [u8],
}

impl AsMut<[u8]> for FillGuard<'_, '_> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.buf
    }
}

impl Drop for FillGuard<'_, '_> {
    fn drop(&mut self) {
        *self.fill.0.borrow_mut() = Some(take(&mut self.buf));
    }
}

/// Pre-partitioned fastboot download pool and optional dedicated `stream-fill` buffer carved from
/// a single bulk download allocation.
pub struct FastbootDownloadBuffers<'b> {
    #[cfg_attr(not(test), allow(dead_code))]
    pool: Shared<DownloadPool<'b>>,
    #[cfg_attr(not(test), allow(dead_code))]
    fill: Option<FillBuffer<'b>>,
}

impl<'b> FastbootDownloadBuffers<'b> {
    /// Partitions `download` into download pool buffers plus a dedicated `8 MiB` `stream-fill`
    /// buffer when the `4 KiB`-aligned tail of `download` is at least `24 MiB`.
    pub fn new(download: &'b mut [u8]) -> Self {
        let (bufs, fill) = partition_download_buffer(download);
        Self { pool: Shared::from(DownloadPool(bufs)), fill }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn pool(&self) -> &Shared<DownloadPool<'b>> {
        &self.pool
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn fill(&self) -> Option<&FillBuffer<'b>> {
        self.fill.as_ref()
    }
}

/// Backing storage acquired for a `stream-fill` task: either the dedicated carved [`FillBuffer`]
/// or a fallback buffer borrowed from the download [`BufferPool`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum FillBacking<'a, 'b, P: BufferPool> {
    Dedicated(FillGuard<'a, 'b>),
    Pooled(ScopedBuffer<'a, P>),
}

impl<P: BufferPool> AsMut<[u8]> for FillBacking<'_, '_, P> {
    fn as_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Dedicated(buf) => buf.as_mut(),
            Self::Pooled(buf) => buf,
        }
    }
}

/// Acquires scratch storage for a `stream-fill` task, preferring `fill` when available and
/// falling back to `pool` if `fill` is absent or already borrowed.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn acquire_fill_backing<'a, 'b, P: BufferPool>(
    fill: Option<&'a FillBuffer<'b>>,
    pool: &'a Shared<P>,
) -> FillBacking<'a, 'b, P> {
    if let Some(guard) = fill.and_then(FillBuffer::try_acquire) {
        return FillBacking::Dedicated(guard);
    }
    let buf = match pool.allocate() {
        Some(buf) => buf,
        None => pool.allocate_async().await,
    };
    FillBacking::Pooled(buf)
}

/// Partitions a bulk fastboot `download` buffer into download pool slices and an optional
/// dedicated [`FillBuffer`].
///
/// Any unaligned `< 4 KiB` leading prefix is discarded before evaluating split thresholds so every
/// carved fill buffer and split download chunk is `4 KiB`-aligned regardless of base alignment. If
/// the remaining `4 KiB`-aligned tail is smaller than `8 MiB` (including empty or tiny `< 4 KiB`
/// slices where `align_offset >= download.len()`), the original `download` slice is returned intact
/// as a single unsplit buffer:
///
/// - Aligned tail `< 8 MiB`: 1 unsplit download buffer (`[Some(download), None]`), `None` fill
///   buffer.
/// - Aligned tail `8 MiB .. < 24 MiB`: 2 equal `4 KiB`-aligned download buffers, `None` fill
///   buffer.
/// - Aligned tail `>= 24 MiB`: an `8 MiB` `4 KiB`-aligned [`FillBuffer`] carved from the front
///   plus 2 equal `4 KiB`-aligned download buffers (`>= 8 MiB` each) from the remainder.
fn partition_download_buffer(
    download: &mut [u8],
) -> ([Option<&mut [u8]>; DOWNLOAD_BUFFER_COUNT], Option<FillBuffer<'_>>) {
    let align_prefix = download.as_ptr().align_offset(DOWNLOAD_CHUNK_ALIGN);
    if download.len().saturating_sub(align_prefix) < MIN_SPLIT_DOWNLOAD_SIZE {
        return ([Some(download), None], None);
    }
    let (_, aligned) = download.split_at_mut(align_prefix);
    let (fill, rest) = if aligned.len() >= MIN_CARVED_FILL_DOWNLOAD_SIZE {
        let (fill, rest) = aligned.split_at_mut(MAX_FILL_CHUNK_SIZE);
        (FillBuffer::new(fill), rest)
    } else {
        (None, aligned)
    };
    let chunk_size = (rest.len() / DOWNLOAD_BUFFER_COUNT) & !(DOWNLOAD_CHUNK_ALIGN - 1);
    let mut chunks = rest.chunks_exact_mut(chunk_size);
    (from_fn(|_| chunks.next()), fill)
}

#[cfg(test)]
mod test {
    use super::*;
    use gbl_async::block_on;
    use libtestutils::AlignedBuffer;

    fn assert_4k_aligned(slice: &[u8], context: &str) {
        assert_eq!(
            slice.as_ptr().align_offset(DOWNLOAD_CHUNK_ALIGN),
            0,
            "misaligned slice ({context})"
        );
    }

    #[test]
    fn test_partition_download_buffer_thresholds_and_alignment() {
        let mut backing = AlignedBuffer::new(MiB!(64), KiB!(4));

        // `< 8 MiB`: 1 unsplit download buffer, `None` fill buffer.
        // `8 MiB .. < 24 MiB`: 2 equal `4 KiB`-aligned download buffers, `None` fill buffer.
        let uncarved_cases: &[(usize, &[usize])] = &[
            (0, &[0]),
            (KiB!(4), &[KiB!(4)]),
            (MiB!(8) - 1, &[MiB!(8) - 1]),
            (MiB!(8), &[MiB!(4), MiB!(4)]),
            (MiB!(12), &[MiB!(6), MiB!(6)]),
            (MiB!(16), &[MiB!(8), MiB!(8)]),
            (MiB!(24) - 1, &[MiB!(12) - KiB!(4), MiB!(12) - KiB!(4)]),
        ];
        for &(total_len, expected_lens) in uncarved_cases {
            let buffers = FastbootDownloadBuffers::new(&mut backing[..total_len]);
            assert!(buffers.fill().is_none(), "unexpected fill buffer for len={total_len:#x}");
            let pool = buffers.pool().borrow();
            let actual_lens: Vec<usize> = pool.iter().flatten().map(|b| b.len()).collect();
            assert_eq!(actual_lens, expected_lens, "len={total_len:#x}");
            if expected_lens.len() > 1 {
                for slice in pool.iter().flatten() {
                    assert_4k_aligned(slice, &format!("len={total_len:#x}"));
                }
            }
            drop(pool);
            let checked_out: Vec<ScopedBuffer<'_, _>> =
                core::iter::from_fn(|| buffers.pool().allocate()).collect();
            assert_eq!(checked_out.len(), expected_lens.len(), "len={total_len:#x}");
        }

        // `>= 24 MiB`: `8 MiB` dedicated fill buffer + 2 equal `4 KiB`-aligned download buffers.
        let carved_cases: &[(usize, usize)] =
            &[(MiB!(24), MiB!(8)), (MiB!(24) + 6145, MiB!(8)), (MiB!(64), MiB!(28))];
        for &(total_len, expected_dl_len) in carved_cases {
            let buffers = FastbootDownloadBuffers::new(&mut backing[..total_len]);
            let fill = buffers
                .fill()
                .unwrap_or_else(|| panic!("expected fill buffer for len={total_len:#x}"));
            let mut guard = fill.try_acquire().unwrap();
            assert_eq!(guard.as_mut().len(), MiB!(8), "len={total_len:#x}");
            assert_4k_aligned(guard.as_mut(), &format!("fill len={total_len:#x}"));
            drop(guard);

            let pool = buffers.pool().borrow();
            assert_eq!(pool.iter().flatten().count(), 2, "len={total_len:#x}");
            for slice in pool.iter().flatten() {
                assert_eq!(slice.len(), expected_dl_len, "len={total_len:#x}");
                assert_4k_aligned(slice, &format!("dl len={total_len:#x}"));
            }
        }
    }

    #[test]
    fn test_partition_download_buffer_unaligned_base() {
        let mut backing = AlignedBuffer::new(MiB!(25), KiB!(4));

        // `(base_offset, slice_len, expected_pool_lens, expects_fill)`
        // Prefix trimmed to reach the next 4 KiB boundary is `4096 - base_offset`.
        let cases: &[(usize, usize, &[usize], bool)] = &[
            // Tiny `< 4 KiB` / `align_offset >= len` slices fall back safely to 1 unsplit slot.
            (37, 0, &[0], false),
            (37, 100, &[100], false),
            (37, KiB!(4), &[KiB!(4)], false),
            // Exact `8 MiB` unaligned leaves `< 8 MiB` aligned tail -> single unsplit slot.
            (1, MiB!(8), &[MiB!(8)], false),
            // `8 MiB + (4096 - 1)` leaves exact `8 MiB` aligned tail -> 2 x `4 MiB` aligned slots.
            (1, MiB!(8) + KiB!(4) - 1, &[MiB!(4), MiB!(4)], false),
            // Exact `24 MiB` unaligned leaves `24 MiB - 4059` aligned tail -> uncarved 2-way split.
            (37, MiB!(24), &[MiB!(12) - KiB!(4), MiB!(12) - KiB!(4)], false),
            // `24 MiB + (4096 - 37)` leaves `24 MiB` aligned tail -> carved fill + 2 x `8 MiB`.
            (37, MiB!(24) + KiB!(4) - 37, &[MiB!(8), MiB!(8)], true),
            (1, MiB!(24) + KiB!(4) - 1, &[MiB!(8), MiB!(8)], true),
        ];

        for &(offset, len, expected_pool_lens, expects_fill) in cases {
            let buffers = FastbootDownloadBuffers::new(&mut backing[offset..offset + len]);
            let ctx = format!("offset={offset}, len={len:#x}");
            assert_eq!(buffers.fill().is_some(), expects_fill, "{ctx}");
            if let Some(fill) = buffers.fill() {
                let mut guard = fill.try_acquire().unwrap();
                assert_eq!(guard.as_mut().len(), MiB!(8), "{ctx}");
                assert_4k_aligned(guard.as_mut(), &ctx);
            }

            let pool = buffers.pool().borrow();
            let actual_lens: Vec<usize> = pool.iter().flatten().map(|b| b.len()).collect();
            assert_eq!(actual_lens, expected_pool_lens, "{ctx}");
            if expected_pool_lens.len() > 1 {
                for slice in pool.iter().flatten() {
                    assert_4k_aligned(slice, &ctx);
                }
            }
        }
    }

    #[test]
    fn test_fill_buffer_new_alignment_and_raii() {
        let mut backing = AlignedBuffer::new(16, align_of::<u32>());

        // `(offset, len, expects_some)`: `Some` iff at least one `u32`-aligned word fits.
        let cases: &[(usize, usize, bool)] = &[
            (0, 0, false),
            (0, 3, false),
            (0, 4, true),
            (1, 4, false),
            (2, 4, false),
            (3, 4, false),
            (2, 5, false),
            (3, 5, true),
            (1, 6, false),
            (2, 6, true),
            (1, 7, true),
        ];
        for &(offset, len, expects_some) in cases {
            let fill = FillBuffer::new(&mut backing[offset..offset + len]);
            assert_eq!(fill.is_some(), expects_some, "offset={offset}, len={len}");
        }

        // Exclusive RAII checkout returns the slice on drop.
        let fill = FillBuffer::new(&mut backing[1..10]).unwrap();
        let mut g1 = fill.try_acquire().unwrap();
        assert_eq!(g1.as_mut().len(), 9);
        assert!(fill.try_acquire().is_none());
        drop(g1);
        assert!(fill.try_acquire().is_some());
    }

    #[test]
    fn test_acquire_fill_backing_dedicated_and_pool_fallback() {
        let mut carved = [0u8; 64];
        let fill = FillBuffer::new(&mut carved).unwrap();
        let dl_pool = Shared::from(vec![Some(vec![0u8; 64]); 1]);

        let first = block_on(acquire_fill_backing(Some(&fill), &dl_pool));
        assert!(matches!(first, FillBacking::Dedicated(_)));
        assert!(dl_pool.borrow().check_buffer_sizes(64));

        let second = block_on(acquire_fill_backing(Some(&fill), &dl_pool));
        assert!(matches!(second, FillBacking::Pooled(_)));
        assert!(dl_pool.allocate().is_none());

        drop(second);
        assert!(dl_pool.allocate().is_some());
        drop(first);
        assert!(fill.try_acquire().is_some());

        let fallback = block_on(acquire_fill_backing(None, &dl_pool));
        assert!(matches!(fallback, FillBacking::Pooled(_)));
    }
}
