# Copyright (C) 2026 The Android Open Source Project
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

load("@rules_rust//rust:defs.bzl", "rust_library", "rust_test")

package(
    default_applicable_licenses = ["@gbl//licensing:gbl_license"],
    default_visibility = ["//visibility:public"],
)

rust_library(
    name = "libdecompress",
    srcs = ["src/lib.rs"],
    crate_name = "gbl_decompress",
    edition = "2024",
    # Kernel decompression: keep it fast.
    rustc_flags = [
        "-C",
        "opt-level=3",
    ],
    deps = [
        "@gbl//liberror",
        "@gbl//libtrace",
        "@lz4_flex",
        "@zune_inflate",
    ],
)

rust_test(
    name = "libdecompress_test",
    size = "small",
    compile_data = [
        "@gbl//libgbl/testdata",
    ],
    crate = ":libdecompress",
)
