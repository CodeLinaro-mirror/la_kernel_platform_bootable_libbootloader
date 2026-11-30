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

//! Linux kernel image header attribute parsing for GBL Android boot.

use gbl_decompress::decompress_or_copy;
use liberror::Error;

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const MISSED_IMAGE_SIZE_ERROR_MSG: &str = "Cannot boot kernel: image_size is unspecified or zero";

#[cfg(target_arch = "aarch64")]
const MISSED_PAGE_SIZE_ERROR_MSG: &str = "Cannot boot kernel: page_size is unspecified";

/// Loaded kernel buffer spanning the full reserved memory region (`..reserved_size`, i.e. raw
/// decompressed payload plus trailing reserved space).
#[derive(Copy, Clone)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct LoadedKernel<'a> {
    buffer: &'a [u8],
    attrs: KernelAttributes,
}

impl<'a> LoadedKernel<'a> {
    /// Parses kernel attributes from `buffer[..raw_size]`, validates `reserved_size`, and wraps
    /// the kernel buffer spanning `..attrs.reserved_size`.
    pub(crate) fn new(buffer: &'a [u8], raw_size: usize) -> Result<Self, Error> {
        let raw = buffer.get(..raw_size).ok_or(Error::BufferTooSmall(Some(raw_size)))?;
        Self::from_attrs(buffer, parse_kernel_attributes(raw)?)
    }

    /// Validates `buffer` spans `attrs.reserved_size` and wraps the kernel region.
    fn from_attrs(buffer: &'a [u8], attrs: KernelAttributes) -> Result<Self, Error> {
        debug_assert!(
            attrs.reserved_size >= attrs.raw_size,
            "LoadedKernel::raw() (`..raw_size`) would slice out of bounds",
        );
        let buffer = buffer
            .get(..attrs.reserved_size)
            .ok_or(Error::BufferTooSmall(Some(attrs.reserved_size)))?;
        Ok(Self { buffer, attrs })
    }

    /// Decompresses and loads `kernel` into `load`, validating that `load` spans the kernel's
    /// `reserved_size`.
    pub(crate) fn load(kernel: &[u8], load: &'a mut [u8]) -> Result<Self, Error> {
        let decompressed_size = decompress_or_copy(kernel, load)?;
        Self::new(load, decompressed_size)
    }

    /// Returns a raw pointer to the start of the loaded kernel buffer.
    pub fn as_ptr(&self) -> *const u8 {
        self.buffer.as_ptr()
    }

    /// Returns the raw decompressed kernel image bytes (`..raw_size`).
    pub fn raw(&self) -> &'a [u8] {
        &self.buffer[..self.attrs.raw_size]
    }

    /// Returns the full reserved kernel memory region (`..reserved_size`).
    pub fn reserved(&self) -> &'a [u8] {
        self.buffer
    }

    /// Returns the parsed kernel attributes.
    pub(crate) fn attributes(&self) -> &KernelAttributes {
        &self.attrs
    }
}

/// Kernel attributes parsed from the image header.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct KernelAttributes {
    /// Raw decompressed size of the kernel image.
    pub(crate) raw_size: usize,
    /// Memory footprint of the kernel region.
    pub(crate) reserved_size: usize,
    /// Alignment page size.
    pub(crate) page_size: usize,
}

/// Parses the kernel image header for the current target architecture.
fn parse_kernel_attributes(kernel: &[u8]) -> Result<KernelAttributes, Error> {
    let raw_size = kernel.len();
    cfg_select! {
        target_arch = "aarch64" => {{
            let h = boot::parse_aarch64(kernel)?;
            let image_size = h.image_size.ok_or(Error::Other(Some(MISSED_IMAGE_SIZE_ERROR_MSG)))?;
            let page_size = h.page_size.ok_or(Error::Other(Some(MISSED_PAGE_SIZE_ERROR_MSG)))?;
            Ok(KernelAttributes {
                raw_size,
                // Account for potential appended payloads so kernel size exceeds header image_size.
                reserved_size: raw_size.max(image_size),
                page_size,
            })
        }}
        target_arch = "riscv64" => {{
            let h = boot::parse_riscv64(kernel)?;
            let image_size = h.image_size.ok_or(Error::Other(Some(MISSED_IMAGE_SIZE_ERROR_MSG)))?;
            Ok(KernelAttributes {
                raw_size,
                // Account for potential appended payloads so kernel size exceeds header image_size.
                reserved_size: raw_size.max(image_size),
                page_size: crate::constants::PAGE_SIZE,
            })
        }}
        _ => Ok(KernelAttributes {
            raw_size,
            reserved_size: raw_size,
            page_size: crate::constants::PAGE_SIZE,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{constants::PAGE_SIZE, tests::read_test_data};

    #[test]
    fn test_loaded_kernel_new_rejects_out_of_bounds_raw_size() {
        let buf = [0u8; 8];

        assert_eq!(LoadedKernel::new(&buf, 9), Err(Error::BufferTooSmall(Some(9))));
    }

    #[test]
    fn test_loaded_kernel_load_buffer_too_small() {
        let kernel = read_test_data("android/kernel_a.img");
        let mut load = vec![0u8; kernel.len() - 1];

        assert_eq!(
            LoadedKernel::load(&kernel, &mut load),
            Err(Error::BufferTooSmall(Some(kernel.len())))
        );
    }

    #[test]
    fn test_loaded_kernel_load_right_sized_buffer() {
        let kernel = read_test_data("android/kernel_a.img");
        let mut load = vec![0u8; kernel.len()];

        let loaded = LoadedKernel::load(&kernel, &mut load).unwrap();

        assert_eq!(loaded.raw(), &kernel[..]);
        assert_eq!(loaded.reserved(), &kernel[..]);
        assert_eq!(
            *loaded.attributes(),
            KernelAttributes {
                raw_size: kernel.len(),
                reserved_size: kernel.len(),
                page_size: PAGE_SIZE,
            }
        );
    }

    #[test]
    fn test_loaded_kernel_from_attrs_trims_to_reserved_size() {
        let buf = [1u8, 2, 3, 4, 0, 0, 0, 0, 0xaa, 0xaa];
        let attrs = KernelAttributes { raw_size: 4, reserved_size: 8, page_size: PAGE_SIZE };

        let loaded = LoadedKernel::from_attrs(&buf, attrs).unwrap();

        assert_eq!(loaded.raw(), &buf[..4]);
        assert_eq!(loaded.reserved(), &buf[..8]);
        assert_eq!(*loaded.attributes(), attrs);
    }

    #[test]
    fn test_loaded_kernel_from_attrs_buffer_too_small() {
        let buf = [0u8; 7];
        let attrs = KernelAttributes { raw_size: 4, reserved_size: 8, page_size: PAGE_SIZE };

        assert_eq!(LoadedKernel::from_attrs(&buf, attrs), Err(Error::BufferTooSmall(Some(8))));
    }
}
