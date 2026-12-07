# Copyright (C) 2024 The Android Open Source Project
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

load("@gbl//toolchain:gbl_toolchain.bzl", "link_static_cc_library")
load("@gbl_llvm_prebuilts//:info.bzl", "LLVM_PREBUILTS_C_INCLUDE")
load("@rules_rust//rust:defs.bzl", "rust_library", "rust_test")
load("@rules_rust_bindgen//:defs.bzl", "rust_bindgen")

package(
    default_applicable_licenses = ["@gbl//licensing:gbl_license"],
    default_visibility = ["//visibility:public"],
)

link_static_cc_library(
    name = "libdttable_c_static",
    cc_library = "@libufdt_c//:libdttable_c",
)

rust_bindgen(
    name = "libdttable_c_bindgen",
    bindgen_flags = [
        "--use-core",
        "--with-derive-custom-struct=dt_table.*=IntoBytes,FromBytes,Immutable,KnownLayout,PartialEq",
        "--allowlist-type",
        "(dt_table.*)",
        "--allowlist-var",
        "(DT_TABLE.*)",
        "--raw-line",
        """
#![cfg_attr(not(test), no_std)]
#![allow(missing_docs)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};
""",
    ],
    cc_lib = "@libufdt_c//:libdttable_c",
    clang_flags = [
        "-I{}".format(LLVM_PREBUILTS_C_INCLUDE),
        "-nostdinc",
    ],
    header = "@libufdt_c//:utils/src/dt_table.h",
)

rust_library(
    name = "libdttable_bindgen",
    srcs = [":libdttable_c_bindgen"],
    deps = ["@zerocopy"],
)

rust_library(
    name = "libdttable",
    srcs = ["src/lib.rs"],
    crate_name = "dttable",
    edition = "2021",
    deps = [
        ":libdttable_bindgen",
        ":libdttable_c_static",
        "@gbl//liberror",
        "@gbl//libsafemath",
        "@zerocopy",
    ],
)

rust_test(
    name = "libdttable_test",
    size = "small",
    compile_data = [
        "@gbl//libdttable/test/data:all",
    ],
    crate = ":libdttable",
    deps = [
        "@gbl//libfdt",
        "@gbl//libgblutils:libtestutils",
    ],
)
