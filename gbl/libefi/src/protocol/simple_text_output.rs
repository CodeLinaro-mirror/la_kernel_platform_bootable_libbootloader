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

//! Rust wrapper for `EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL`.

use crate::efi_call;
use crate::protocol::{MaybeVersioned, Protocol, ProtocolInfo};
use core::fmt::{Error, Write};
use efi_types::{
    EfiGuid, EfiSimpleTextOutputProtocol, EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID_U64_0,
    EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID_U64_1,
};
use liberror::Result;

impl MaybeVersioned for EfiSimpleTextOutputProtocol {}

/// EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL
pub struct SimpleTextOutputProtocol;

impl ProtocolInfo for SimpleTextOutputProtocol {
    type InterfaceType = EfiSimpleTextOutputProtocol;

    const GUID: EfiGuid = EfiGuid::from_u64s(
        EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID_U64_0,
        EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL_GUID_U64_1,
    );
}

impl Protocol<'_, SimpleTextOutputProtocol> {
    /// Wrapper of `EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL.Reset()`
    pub fn reset(&self, extended: bool) -> Result<()> {
        // SAFETY:
        // `self.interface()` is non-null and points to a valid object.
        // `self.interface_ptr()` is an input parameter and is not retained. It outlives the call.
        unsafe { efi_call!(self.interface().reset, self.interface_ptr(), extended) }
    }

    /// Wrapper of `EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL.OutputString()`
    pub fn output_string(&self, msg: &mut [u16]) -> Result<()> {
        if !msg.contains(&0) {
            return Err(liberror::Error::InvalidInput);
        }
        // SAFETY:
        // `self.interface_ptr()` guarantees `self.interface_ptr()` is non-null and points to a valid object
        // established by `Protocol::new()`.
        // `self.interface_ptr()` is input parameter and will not be retained. It outlives the call.
        // `msg` is null-terminated, for input only, and will not be retained.
        unsafe { efi_call!(self.interface().output_string, self.interface_ptr(), msg.as_mut_ptr()) }
    }
}

/// Number of `u16` code units in the stack chunk buffer used by [`Write::write_str`], including
/// the trailing NUL terminator required by UEFI `OutputString`.
const UTF16_CHUNK_LEN: usize = 128;

/// Implement formatted write for `EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL`, so that we can print by
/// writing to it. i.e.:
///
/// ```
/// let protocol: Protocol<SimpleTextOutputProtocol> = ...;
/// write!(protocol, "Value = {}\n", 1234);
/// ```
impl Write for Protocol<'_, SimpleTextOutputProtocol> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        const MAX_CODE_UNITS: usize = UTF16_CHUNK_LEN - 1;
        let mut buf = [0u16; UTF16_CHUNK_LEN];
        let mut len = 0;
        let mut prev = '\0';

        for ch in s.chars() {
            if ch == '\0' {
                if len > 0 {
                    buf[len] = 0;
                    self.output_string(&mut buf[..=len]).map_err(|_| Error)?;
                    len = 0;
                }
                prev = ch;
                continue;
            }

            let needs_cr = ch == '\n' && prev != '\r';
            let needed = usize::from(needs_cr) + ch.len_utf16();
            if len + needed > MAX_CODE_UNITS {
                buf[len] = 0;
                self.output_string(&mut buf[..=len]).map_err(|_| Error)?;
                len = 0;
            }
            if needs_cr {
                buf[len] = u16::from(b'\r');
                len += 1;
            }
            len += ch.encode_utf16(&mut buf[len..]).len();
            prev = ch;
        }

        if len > 0 {
            buf[len] = 0;
            self.output_string(&mut buf[..=len]).map_err(|_| Error)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        test::{efi_call_traces, run_test},
        EfiEntry,
    };

    #[test]
    fn write_str_empty_makes_zero_ffi_calls() {
        run_test(|image_handle, systab_ptr| {
            let entry = EfiEntry { image_handle, systab_ptr };
            let mut con_out = entry.system_table().con_out().unwrap();
            con_out.write_str("").unwrap();

            efi_call_traces().with(|traces| {
                let trace = &traces.borrow().console_out_trace;
                assert!(trace.strings.is_empty());
                assert_eq!(trace.as_single_string(), "");
            });
        });
    }

    #[test]
    fn write_str_normalizes_lone_lf_without_doubling_crlf() {
        run_test(|image_handle, systab_ptr| {
            let entry = EfiEntry { image_handle, systab_ptr };
            let mut con_out = entry.system_table().con_out().unwrap();
            con_out.write_str("squid\nclam\r\nwhelk\r\r\n\n").unwrap();

            efi_call_traces().with(|traces| {
                let trace = &traces.borrow().console_out_trace;
                assert_eq!(trace.strings.len(), 1);
                assert_eq!(trace.as_single_string(), "squid\r\nclam\r\nwhelk\r\r\n\r\n");
            });
        });
    }

    #[test]
    fn write_str_flushes_around_embedded_nul() {
        run_test(|image_handle, systab_ptr| {
            let entry = EfiEntry { image_handle, systab_ptr };
            let mut con_out = entry.system_table().con_out().unwrap();
            con_out.write_str("\0squid\0clam\0\0whelk\0").unwrap();

            efi_call_traces().with(|traces| {
                let trace = &traces.borrow().console_out_trace;
                assert_eq!(trace.strings.len(), 3);
                assert_eq!(trace.as_single_string(), "squidclamwhelk");
            });
        });
    }

    #[test]
    fn write_str_batches_multi_chunk_strings() {
        run_test(|image_handle, systab_ptr| {
            let entry = EfiEntry { image_handle, systab_ptr };
            let mut con_out = entry.system_table().con_out().unwrap();
            let input = "squid clam whelk ".repeat(24);
            con_out.write_str(&input).unwrap();

            efi_call_traces().with(|traces| {
                let trace = &traces.borrow().console_out_trace;
                // 408 code units at 127 code units per chunk -> ceil(408 / 127) == 4 calls.
                assert_eq!(trace.strings.len(), 4);
                assert_eq!(trace.as_single_string(), input);
            });
        });
    }

    #[test]
    fn write_str_keeps_surrogate_pairs_and_crlf_intact_across_chunk_boundaries() {
        let filler = "squidclamwhelk".repeat(10);
        for prefix_len in [UTF16_CHUNK_LEN - 3, UTF16_CHUNK_LEN - 2, UTF16_CHUNK_LEN - 1] {
            run_test(|image_handle, systab_ptr| {
                let entry = EfiEntry { image_handle, systab_ptr };
                let mut con_out = entry.system_table().con_out().unwrap();
                let prefix = &filler[..prefix_len];
                // '🦀' (U+1F980) encodes as a 2-`u16` UTF-16 surrogate pair.
                let input = format!("{prefix}🦀\nwhelk");
                let expected = format!("{prefix}🦀\r\nwhelk");
                con_out.write_str(&input).unwrap();

                efi_call_traces().with(|traces| {
                    let trace = &traces.borrow().console_out_trace;
                    assert_eq!(trace.strings.len(), 2);
                    assert_eq!(trace.as_single_string(), expected);
                });
            });
        }
    }
}
