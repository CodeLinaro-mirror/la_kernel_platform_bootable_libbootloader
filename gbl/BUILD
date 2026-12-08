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

load("@rules_pkg//pkg:mappings.bzl", "pkg_files", "strip_prefix")
load("@rules_python//python:defs.bzl", "py_test")
load(":readme.bzl", "readme_test")

package(
    default_visibility = ["//visibility:public"],
)

exports_files(["clippy.toml"])

# If we change the path to these files, update the top-level README to match.
# LINT.IfChange
pkg_files(
    name = "gbl_docs_files",
    srcs = glob(["docs/**"]),
    strip_prefix = strip_prefix.from_pkg(),
)
# LINT.ThenChange(/gbl/efi/resources/README.md)

py_test(
    name = "bazel_test",
    size = "small",
    srcs = [
        "bazel.py",
        "bazel_test.py",
    ],
    main = "bazel_test.py",
)

readme_test(
    name = "readme_test",
    size = "small",
    readme = "docs/efi_integration.md",
    # `readme_test` only inspects source files (`CrateInfo.srcs`) and does not
    # transition its UEFI `deps` (such as `@gbl//efi:app`) to their target
    # platforms, so opt it out of Clippy aspect propagation.
    tags = ["no_clippy"],
    # Note: can't read files in subpackages, not sure how to add a dependency on all,
    # globbed, subpackages and all the rust_lib targets they contain.
    deps = [
        "@gbl//efi:app",
        "@gbl//efi:libgbl_efi",
        "@gbl//libasync",
        "@gbl//libavb:sysdeps",
        "@gbl//libboot",
        "@gbl//libbootimg",
        "@gbl//libbootparams",
        "@gbl//libc",
        "@gbl//libefi",
        "@gbl//libefi_types",
        "@gbl//liberror",
        "@gbl//libfastboot",
        "@gbl//libfdt",
        "@gbl//libfit",
        "@gbl//libgbl",
        "@gbl//libgblutils",
        "@gbl//libmisc",
        "@gbl//libsafemath",
        "@gbl//libstorage",
        "@gbl//libutils",
    ],
)
