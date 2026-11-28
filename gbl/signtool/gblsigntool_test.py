#
# Copyright 2025, The Android Open Source Project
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
#


from contextlib import contextmanager
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest


def GetResource(*args):
  return Path(sys.argv[0]).absolute().parent.joinpath(*args)


def Gblsigntool(*args):
  return subprocess.run([GetResource('gblsigntool')] + list(args), check=True)


TEST_KEY_PATH = GetResource('testdata', 'testkey_RSA4096.pem')
TEST_PUBKEY_PATH = GetResource('testdata', 'testkey_RSA4096_pub.pem')

# These are originally testkey-signed by another key, _not_ the above key.
TEST_EFI_PATH = GetResource('testdata', 'gbl_aarch64_prod.efi')
TEST_IMG_ZIP_PATH = GetResource('testdata', 'gbl-img-13454081.zip')

# PE/COFF header constants (source of truth: winnt.h)
IMAGE_NT_OPTIONAL_HDR32_MAGIC = 0x010B
IMAGE_NT_OPTIONAL_HDR64_MAGIC = 0x020B
SIZEOF_IMAGE_PE_HEADER = 24
OFFSET_E_LFANEW = 0x3C
OFFSET_OPTIONAL_HDR_CHECKSUM = 64
OFFSET_OPTIONAL_HDR32_DATA_DIRECTORY = 96
OFFSET_OPTIONAL_HDR64_DATA_DIRECTORY = 112
CERTIFICATE_TABLE_IDX = 4
SIZEOF_DATA_DIRECTORY_ENTRY = 8


class GblSigntoolTest(unittest.TestCase):

  def testInfo_success(self):
    Gblsigntool('info', TEST_EFI_PATH)

  def testInfo_withTail_success(self):
    with tmp_wrapped_image(
        TEST_EFI_PATH, tail=b'\x00' * 4 * 4096
    ) as test_efi_with_tail:
      Gblsigntool('info', test_efi_with_tail)

  def testInfo_notPEImage_failure(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      regular_file = Path(temp_dir).joinpath('regular_file')
      with open(regular_file, 'wb') as f:
        f.write(b'blah' * 1000)
      with self.assertRaises(subprocess.CalledProcessError):
        Gblsigntool('info', regular_file)

  def testInfo_unsigned_failure(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      unsigned_efi = Path(temp_dir).joinpath('unsigned.efi')
      Gblsigntool('remove', TEST_EFI_PATH, '-o', unsigned_efi)
      with self.assertRaises(subprocess.CalledProcessError):
        Gblsigntool('info', unsigned_efi)

  def testRemove_idempotent(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      unsigned_efi = Path(temp_dir).joinpath('unsigned.efi')
      Gblsigntool('remove', TEST_EFI_PATH, '-o', unsigned_efi)
      unsigned_twice_efi = Path(temp_dir).joinpath('unsigned_twice.efi')
      Gblsigntool('remove', unsigned_efi, '-o', unsigned_twice_efi)
      with open(unsigned_efi, 'rb') as f:
        unsigned_bytes = f.read()
      with open(unsigned_twice_efi, 'rb') as f:
        unsigned_twice_bytes = f.read()
      self.assertEqual(unsigned_bytes, unsigned_twice_bytes)

  def testVerify_success(self):
    Gblsigntool('verify', TEST_EFI_PATH)

  def testVerify_withTail_success(self):
    with tmp_wrapped_image(
        TEST_EFI_PATH, tail=b'\x00' * 4 * 4096
    ) as test_efi_with_tail:
      Gblsigntool('verify', test_efi_with_tail)

  def testVerify_withWinCertificateAfterAvbFooter_success(self):
    with (
        tmp_with_win_certificate(TEST_EFI_PATH) as cert_efi,
        tempfile.TemporaryDirectory() as temp_dir,
    ):
      Gblsigntool('info', cert_efi)
      Gblsigntool('verify', cert_efi)

      unsigned_efi = Path(temp_dir) / 'unsigned.efi'
      Gblsigntool('remove', TEST_EFI_PATH, '-o', unsigned_efi)
      removed_efi = Path(temp_dir) / 'removed.efi'
      Gblsigntool('remove', cert_efi, '-o', removed_efi)
      self.assertEqual(removed_efi.read_bytes(), unsigned_efi.read_bytes())

  def testVerify_pubkeyMismatch_failure(self):
    with self.assertRaises(subprocess.CalledProcessError):
      Gblsigntool('verify', TEST_EFI_PATH, '--key', TEST_PUBKEY_PATH)

  def testVerify_notPEImage_failure(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      regular_file = Path(temp_dir).joinpath('regular_file')
      with open(regular_file, 'wb') as f:
        f.write(b'blah' * 1000)
      with self.assertRaises(subprocess.CalledProcessError):
        Gblsigntool('verify', regular_file)

  def testVerify_unsigned_failure(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      unsigned_efi = Path(temp_dir).joinpath('unsigned.efi')
      Gblsigntool('remove', TEST_EFI_PATH, '-o', unsigned_efi)
      with self.assertRaises(subprocess.CalledProcessError):
        Gblsigntool('verify', unsigned_efi)

  def testSign_success(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      unsigned_efi = Path(temp_dir).joinpath('unsigned.efi')
      Gblsigntool('remove', TEST_EFI_PATH, '-o', unsigned_efi)
      signed_efi = Path(temp_dir).joinpath('signed.efi')
      Gblsigntool(
          'sign',
          unsigned_efi,
          '-o',
          signed_efi,
          '--avbtool_args',
          f'--key "{TEST_KEY_PATH}" --algorithm SHA256_RSA4096',
      )
      Gblsigntool('verify', signed_efi, '--key', TEST_PUBKEY_PATH)

  def testSign_resign_success(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      signed_efi = Path(temp_dir).joinpath('signed.efi')
      Gblsigntool(
          'sign',
          TEST_EFI_PATH,
          '-o',
          signed_efi,
          '--avbtool_args',
          f'--key "{TEST_KEY_PATH}" --algorithm SHA256_RSA4096',
      )
      Gblsigntool('verify', signed_efi, '--key', TEST_PUBKEY_PATH)

  def testSignArchive_success(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      unpack_dir = Path(temp_dir).joinpath('unpack')
      shutil.unpack_archive(TEST_IMG_ZIP_PATH, unpack_dir)
      for efi in unpack_dir.glob('gbl*.efi'):
        with self.assertRaises(subprocess.CalledProcessError):
          Gblsigntool('verify', efi, '--key', TEST_PUBKEY_PATH)

      signed_zip = Path(temp_dir).joinpath('signed.zip')
      Gblsigntool(
          'sign_archive',
          TEST_IMG_ZIP_PATH,
          '-o',
          signed_zip,
          '--avbtool_args',
          f'--key "{TEST_KEY_PATH}" --algorithm SHA256_RSA4096',
      )
      unpack_signed_dir = Path(temp_dir).joinpath('unpack_signed')
      shutil.unpack_archive(signed_zip, unpack_signed_dir)
      for signed_efi in unpack_signed_dir.glob('gbl*.efi'):
        Gblsigntool('verify', signed_efi, '--key', TEST_PUBKEY_PATH)

  def testDig_offset0_success(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      dug_efi = Path(temp_dir) / 'dug.efi'
      Gblsigntool('dig', TEST_EFI_PATH, '-o', dug_efi)
      self.assertEqual(dug_efi.read_bytes(), TEST_EFI_PATH.read_bytes())

  def testDig_512AlignedHeaderWithDecoyMZ_success(self):
    # Prepend a 512-byte vendor header starting with decoy DOS magic "MZ".
    header = b'MZ' + b'\x00' * 510
    tail = b'\x00' * 4 * 4096
    with (
        tmp_wrapped_image(TEST_EFI_PATH, header=header, tail=tail) as raw_img,
        tempfile.TemporaryDirectory() as temp_dir,
    ):
      dug_efi = Path(temp_dir) / 'dug.efi'
      Gblsigntool('dig', raw_img, '-o', dug_efi)
      self.assertEqual(dug_efi.read_bytes(), TEST_EFI_PATH.read_bytes() + tail)

  def testDig_20KiBHeader_success(self):
    header = b'\x5a' * (20 * 1024)
    tail = b'\x00' * 8 * 4096
    with (
        tmp_wrapped_image(TEST_EFI_PATH, header=header, tail=tail) as raw_img,
        tempfile.TemporaryDirectory() as temp_dir,
    ):
      dug_efi = Path(temp_dir) / 'dug.efi'
      Gblsigntool('dig', raw_img, '-o', dug_efi)
      self.assertEqual(dug_efi.read_bytes(), TEST_EFI_PATH.read_bytes() + tail)

  def testDig_unalignedHeader_failure(self):
    with (
        tmp_wrapped_image(TEST_EFI_PATH, header=b'\x00' * 256) as raw_img,
        tempfile.TemporaryDirectory() as temp_dir,
    ):
      dug_efi = Path(temp_dir) / 'dug.efi'
      with self.assertRaises(subprocess.CalledProcessError):
        Gblsigntool('dig', raw_img, '-o', dug_efi)

  def testDig_notPEImage_failure(self):
    with tempfile.TemporaryDirectory() as temp_dir:
      regular_file = Path(temp_dir) / 'regular_file'
      regular_file.write_bytes(b'blah' * 1000)
      dug_efi = Path(temp_dir) / 'dug.efi'
      with self.assertRaises(subprocess.CalledProcessError):
        Gblsigntool('dig', regular_file, '-o', dug_efi)


@contextmanager
def tmp_wrapped_image(path, header=b'', tail=b''):
  with tempfile.TemporaryDirectory() as temp_dir:
    wrapped_path = Path(temp_dir) / path.name
    with open(path, 'rb') as f:
      content = f.read()
    with open(wrapped_path, 'wb') as f:
      f.write(header)
      f.write(content)
      f.write(tail)
    yield wrapped_path


@contextmanager
def tmp_with_win_certificate(path):
  """Appends a dummy WIN_CERTIFICATE after EOF and updates PE header fields."""
  with tempfile.TemporaryDirectory() as temp_dir:
    out_path = Path(temp_dir) / path.name
    buf = bytearray(Path(path).read_bytes())
    pe_offset = struct.unpack_from('<I', buf, OFFSET_E_LFANEW)[0]
    opt_offset = pe_offset + SIZEOF_IMAGE_PE_HEADER
    opt_magic = struct.unpack_from('<H', buf, opt_offset)[0]
    if opt_magic == IMAGE_NT_OPTIONAL_HDR64_MAGIC:
      data_dir_offset = opt_offset + OFFSET_OPTIONAL_HDR64_DATA_DIRECTORY
    elif opt_magic == IMAGE_NT_OPTIONAL_HDR32_MAGIC:
      data_dir_offset = opt_offset + OFFSET_OPTIONAL_HDR32_DATA_DIRECTORY
    else:
      raise AssertionError(
          f'Unexpected optional header magic: 0x{opt_magic:04X}'
      )
    cert_dir_offset = (
        data_dir_offset + CERTIFICATE_TABLE_IDX * SIZEOF_DATA_DIRECTORY_ENTRY
    )

    cert_offset = len(buf)
    cert_size = 1024
    struct.pack_into(
        '<I', buf, opt_offset + OFFSET_OPTIONAL_HDR_CHECKSUM, 0x12345678
    )
    struct.pack_into('<II', buf, cert_dir_offset, cert_offset, cert_size)
    buf.extend(b'\xab' * cert_size)
    out_path.write_bytes(buf)
    yield out_path


if __name__ == '__main__':
  unittest.main(verbosity=2)
