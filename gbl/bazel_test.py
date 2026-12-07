# Copyright (C) 2026 The Android Open Source Project
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#       http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

import os
import pathlib
import unittest
from unittest import mock

import bazel


class BazelWrapperEnvironTest(unittest.TestCase):

  def _make_wrapper(self, env=None):
    return bazel.BazelWrapper(
        workspace_dir=pathlib.Path("/workspace"),
        bazel_args=["build"],
        env=env,
    )

  def test_empty_env(self):
    self.assertEqual(self._make_wrapper(env={})._build_environ(), {})

  def test_strips_each_ignored_jvm_var(self):
    for var in ("_JAVA_OPTIONS", "JAVA_TOOL_OPTIONS", "JDK_JAVA_OPTIONS"):
      with self.subTest(var=var):
        original = {var: "-XX:UseAVX=2", "HOME": "/home/user"}
        result = self._make_wrapper(env=original)._build_environ()
        self.assertEqual(result, {"HOME": "/home/user"})
        self.assertIn(var, original)

  def test_strips_all_ignored_vars_and_preserves_unrelated(self):
    original = {
        "_JAVA_OPTIONS": "-XX:UseAVX=2",
        "JAVA_TOOL_OPTIONS": "-Dfile.encoding=UTF-8",
        "JDK_JAVA_OPTIONS": "-Xmx2g",
        "PATH": "/usr/bin",
        "HOME": "/home/user",
        "LD_PRELOAD": "/lib/custom.so",
        "CUSTOM_VAR": "keep",
    }
    expected = {
        "PATH": "/usr/bin",
        "HOME": "/home/user",
        "LD_PRELOAD": "/lib/custom.so",
        "CUSTOM_VAR": "keep",
    }
    result = self._make_wrapper(env=original)._build_environ()
    self.assertEqual(result, expected)
    self.assertEqual(len(original), 7)

  def test_default_env_reads_os_environ_and_strips_ignored(self):
    patched = {
        "_JAVA_OPTIONS": "-XX:UseAVX=2",
        "JAVA_TOOL_OPTIONS": "-Xmx1g",
        "JDK_JAVA_OPTIONS": "-Xms256m",
        "PATH": "/usr/bin",
    }
    with mock.patch.dict(os.environ, patched, clear=True):
      wrapper = bazel.BazelWrapper(
          workspace_dir=pathlib.Path("/workspace"),
          bazel_args=["build"],
      )
      self.assertEqual(wrapper._build_environ(), {"PATH": "/usr/bin"})
      self.assertIn("_JAVA_OPTIONS", os.environ)


if __name__ == "__main__":
  unittest.main()
