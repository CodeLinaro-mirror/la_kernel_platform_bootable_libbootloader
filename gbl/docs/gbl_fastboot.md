# Fastboot in GBL

This document describes Fastboot in the [GBL UEFI bootloader](../efi/BUILD).

## Transport

The GBL UEFI bootloader supports both Fastboot over TCP and USB. To enable
Fastboot over TCP, the UEFI loader needs to implement the
`EFI_SIMPLE_NETWORK_PROTOCOL`. To enable Fastboot on other platform-specific
channels such as USB, the
[`GBL_EFI_FASTBOOT_TRANSPORT_PROTOCOL`][gbl_efi_fastboot_transport_protocol]
protocol is required. GBL automatically establishes the corresponding transport
channel if the required protocol is available.

## Common Target Variables

GBL fastboot supports flexible access to storage using this format:

`fastboot {flash,erase,fetch} part/storage_id/offset/size`

The following variables are used to construct targets across various commands:

- `<part>` (Optional): The name of the partition to operate on. Omitting this
  targets the raw block device entirely. On development (`gbl_dev`) builds, this
  is fully unrestricted. However, on production builds, omitting the partition
  name is restricted exclusively to the `fetch` command on unlocked devices.
- `<storage_id>` (Optional): A hex string representing a unique integer ID
  assigned to each storage device detected by GBL. If `storage_id` is not given,
  GBL will check if a default storage ID is set via
  `fastboot oem gbl-set-default-block <storage_id>` and use the default ID if
  set. If the default ID is not set, GBL will check that `part` can match to a
  unique partition. Otherwise, it will be rejected. The default ID can be unset
  via `fastboot oem gbl-unset-default-block`.
- `<offset>` (Optional): A 64-bit integer hex string which defaults to 0 if not
  given.
- `<size>` (Optional): A 64-bit integer that defaults to the rest of the
  partition after `offset` if not given.

## Lock Policy

To ensure device security, GBL Fastboot enforces that most data modification and
extraction commands are only available when the device is **unlocked**:

- `fastboot flash`
- `fastboot erase`
- `fastboot fetch`
- `fastboot boot`
- `fastboot snapshot-update cancel`
- `fastboot flashing lock_critical`
- `fastboot flashing unlock_critical`

Attempts to run these commands on a locked device will result in a Fastboot failure.

## Fastboot Variables

GBL implements the Fastboot variables tied to functionality it owns, such as
`max-download-size`, `current-slot`, `partition-size`, `unlocked`, or
`snapshot-update-status`. Common variables whose values are vendor-specific,
such as `product`, `serialno`, `secure` or `version-baseband`, are not
implemented by GBL. Firmware should report them via
[`GBL_EFI_FASTBOOT_PROTOCOL`][gbl_efi_fastboot_protocol] `GetVar()` and
`GetVarAll()`.

For virtual partitions not managed by GBL (for example, packed firmware images
that do not exist as GPT or raw block partitions, and, for `has-slot`, are not
dynamic partitions inside `super`), firmware may also report `has-slot`,
`partition-size`, `partition-type`, `partition-guid`, `partition-start`,
`logical-block-size`, and `erase-block-size` via `GetVar()` and `GetVarAll()`.
Because GBL currently implements `partition-*` only for GPT and raw block
partitions, firmware may also supply `partition-*` for dynamic partitions inside
`super`. Partitions managed by GBL always take precedence and cannot be
overridden by firmware. When device slotting is unsupported, GBL answers `no`
for every `has-slot` query without consulting firmware.

`logical-block-size` and `erase-block-size` report block device sizes in bytes,
as hex. With a partition argument (e.g.
`fastboot getvar erase-block-size:userdata`), GBL reports the values of the
block device that the argument resolves to, following the rules in the next
section. Without one, GBL reports the values of the default block device if set
via `fastboot oem gbl-set-default-block`, or otherwise the maximum among all
block devices, computed separately for each variable. Firmware values for these
variables without a partition argument are only used if GBL has no block device.
`getvar all` lists only the values without a partition argument.

## The Partition Argument

Fastboot commands such as `fastboot flash`, `fastboot fetch` and
`fastboot getvar partition-size` operate on partitions and require a partition
name argument. See this [doc](./partitions.md) for how GBL defines and handles
partitions on storage devices. The information of detected storage devices is
included in the output of `getvar all`. The partition layout for each of them
can be displayed by `oem gbl-partition-info`.

GBL fastboot additionally supports accessing sub ranges of partitions and
disambiguating between same name partitions on multiple storage devices (i.e. in
the presence of external or removable boot storage). The following summarizes
the supported syntaxes for the partition name argument in fastboot.

- Partition

  ```sh
  <part>[/<storage_id>]
  <part>/[<storage_id>][/<offset>]
  <part>/[<storage_id>]/[<offset>][/<size>]
  ```

  This specifies the range `[offset, offset+size)` in partition `part` on the
  storage device with ID `storage_id`.

  Examples:
  - `fastboot flash boot_a` -- If there is only one storage or a default storage
    ID is set via `fastboot oem gbl-set-default-block <default ID>`, flashes in
    the entire range of the storage. If not, checks that `boot_a` can match to a
    unique partition among all storage devices and flashes to it.
  - `fastboot flash boot_a/0x0` or `boot_a/0` -- Flashes in the entire range of
    partition "boot_a" on storage device 0.
  - `fastboot flash boot_a/0/200` -- Flashes only in range `[512, end)` of
    partition "boot_a" on storage device 0.
  - `fastboot flash boot_a/0/200/200` -- Flashes only in range `[512, 1024)` of
    partition "boot_a" on storage device 0.
  - `fastboot flash boot_a///` -- Same as `"fastboot flash boot_a"`.
  - `fastboot flash boot_a//200/200` -- Same as `"fastboot flash boot_a///"`,
    except that it only flashes in range `[512, 1024)`

- Raw storage devices via empty partition name

  Note: On production builds, accessing the underlying block device directly by
  omitting the partition name is only supported for the `fastboot fetch` command,
  and additionally requires the device's bootloader to be unlocked. On development
  builds (`gbl_dev`), omitting the partition name to access the raw block device is
  permitted for `fetch`, `flash`, and `erase` operations, but `flash` and `erase`
  may require the critical lock if critical partitions are defined.

  ```
  /[<storage_id>]
  /[<storage_id>][/<offset>]
  /[<storage_id>][/<offset>][/<size>]
  ```

  This specifies the range `[offset, offset+size)` on the raw storage device. If
  `storage_id` is omitted, it defaults to the `fastboot oem gbl-set-default-block`
  value (or `0` if only one device exists). If multiple devices exist and no default
  is set, the command is rejected. Both `<offset>` and `<size>` are optional,
  defaulting to the start and the remainder of the block device, respectively.
  This syntax applies equally to all detected GPT or raw storage devices.

  Examples:
  - `fastboot fetch /` -- If there is only one storage or a default storage ID
    is set via `fastboot oem gbl-set-default-block <default ID>`, fetches the
    entire range of the storage.
  - `fastboot fetch /0/200` -- Fetches only in range `[512, end)` of storage
    device 0.
  - `fastboot fetch ///` -- Same as `"fastboot fetch /"`.

  On development builds (`gbl_dev`), omitting the partition name to access the raw block device is fully permitted for `flash` and `erase` operations as well. Examples:
  - `fastboot flash /` -- If there is only one storage or a default storage ID is set via `fastboot oem gbl-set-default-block <default ID>`, flashes in the entire range of the storage.
  - `fastboot flash /0x0` or `/0` -- Flashes in the entire range of storage device 0.
  - `fastboot flash /0/200` -- Flashes only in range `[512, end)` of storage device 0.
  - `fastboot flash /0/200/200` -- Flashes only in range `[512, 1024)` of storage device 0.
  - `fastboot flash ///` -- Same as `"fastboot flash /"`.
  - `fastboot flash //200/200` -- Same as `"fastboot flash ///"`, except that it only flashes in range `[512, 1024)`.

Note: AOSP fastboot client tool introduces a special flash command syntax
`fastboot flash vendor_boot_a:<part_size>` for performing vendor ramdisk
repacking and flashing. This however, does not work with GBL's `'/'` syntax
discussed above, i.e. `fastboot flash vendor_boot_a/0:<part_size>` will not
trigger the repack and flash flow for the vendor_boot_a partition on storage 0
as might be expected. Instead, in this case, user should run
`fastboot oem gbl-set-default-block 0` to set the default block to 0 first and
then use `fastboot flash vendor_boot_a:<part size>` normally.

### Updating GPT Partition Table

GBL supports the following syntaxes for updating GPT partition table on a
storage device:

```sh
fastboot flash gpt <path to MBR+primary GPT blob file>
fastboot flash gpt/<storage_id> <path to MBR+primary GPT blob file>
fastboot flash gpt/[<storage_id>][/resize] <path to MBR+primary GPT blob file>
```

User must provide an image file that contains a MBR block and the primary GPT
header and entries. The above command will verify the given GPT and update it to
the specified storage device. If the `resize` option is given, GBL will adjust
the ending block of the last partition entry to cover the rest of the storage.
This is useful for sharing one single GPT blob file for different devices with
varying size of storage.

Examples:

- `fastboot flash gpt` -- If there is only one storage or a default storage ID
  is set via `fastboot oem gbl-set-default-block <default ID>`, updates the GPT
  of that storage. Otherwise, if exactly one storage uses the GPT partition
  scheme (or, when multiple storages support GPT, only one currently holds a
  valid GPT), updates the GPT of that storage. Raw storage devices (see
  [partitions](./partitions.md)) are not considered.
- `fastboot flash gpt//resize` -- Same as `fastboot flash gpt` but also performs
  resizing.
- `fastboot flash gpt/0` -- Update GPT to storage device 0.
- `fastboot flash gpt/0/resize` -- Same as `fastboot flash gpt/0` but also
  performs resizing.

To erase existing GPT partition table on a storage device, use:

```sh
fastboot erase gpt
fastboot erase gpt/<storage_id>
```

Note: The above only erases GPT partition table. Partition content remains
unchanged.

Examples:

- `fastboot erase gpt` -- Resolves the storage device the same way as
  `fastboot flash gpt` and erases its GPT. Note that on devices with multiple
  GPT-capable storages, erasing the only valid GPT leaves no valid GPT to
  disambiguate between them, so a subsequent `fastboot flash gpt` requires an
  explicit `<storage_id>` (or `fastboot oem gbl-set-default-block`).
- `fastboot erase gpt/0` -- Erase GPT to storage device 0.

If a storage device's GPT is modified outside of `fastboot flash gpt` /
`fastboot erase gpt` or a platform-overridden `fastboot flash` /
`fastboot erase` (for example via raw block flashing `fastboot flash
/<storage_id>`), GBL's cached partition table can be refreshed without
rebooting via:

```sh
fastboot oem gbl-sync-gpt <storage_id>
```

## Non-blocking Flash

If the UEFI firmware supports `EFI_BLOCK_IO2_PROTOCOL` for the storage devices,
GBL Fastboot provides an option to make `fastboot flash` non-blocking.
Specifically, after the image is downloaded, GBL Fastboot will launch a separate
task in the background for writing the image to the device, while itself will
continue to listen for the next Fastboot command from the host, including a new
`fastboot flash` command. This provides some parallelism between downloading and
flashing when the host is flashing multiple images. Example:

```sh
fastboot oem gbl-enable-async-task
fastboot flash boot_a <image>
fastboot flash boot_b <image>
fastboot flash vendor_boot_a <image>
...
fastboot oem gbl-sync-blocks
fastboot oem gbl-disable-async-task
```

If a storage device is busy processing a previous flash when a new image is
downloaded and ready to be flashed, it will be blocked until the previous flash
is completed. Different storage devices are independent to each other.

Because IO is now non-blocking, the return status of a `fastboot flash` does not
necessarily represent the status of the IO. If a storage device encounters
errors while processing a non-blocking IO, all subsequent flash requests will be
rejected and the host should reboot the device. `fastboot oem gbl-sync-blocks`
can be used to wait until all currently pending flashes are completed. The
command returns error if any previous or current flash encounters errors.

## Virtual A/B

Android devices using Virtual A/B with GBL must provide a `misc` partition large
enough to hold AOSP system space (`>= 32 KiB + 64 B`) and must configure the
Android Boot Control HAL (`IBootControl`) to store the snapshot merge status in
[`misc_virtual_ab_message`][misc_virtual_ab_message] at `misc` + 32 KiB
([`SYSTEM_SPACE_OFFSET_IN_MISC`][system_space_offset_in_misc]), matching AOSP
`libboot_control` and `libbootloader_message`:

- `source_slot` must be written as the currently booted slot on every
  `merge_status` update (so `Snapshotted` records the pre-OTA slot and `Merging`
  records the OTA target slot, as AOSP `SetMiscVirtualAbMergeStatus` does).
- `source_slot` must use the same 0-based slot index numbering as
  [`GBL_EFI_BOOT_CONTROL_PROTOCOL.GetSlotInfo(Idx)`][boot_control_protocol].

GBL does not initialize an uninitialized `misc` record. Until Android
initializes `misc_virtual_ab_message`, or if `misc` is missing, undersized, or
lacks a valid `misc_virtual_ab_message` header:

- `fastboot getvar snapshot-update-status`, `fastboot snapshot-update`, and
  `fastboot snapshot-update cancel` return an error, and
  `snapshot-update-status` is omitted from `fastboot getvar all`.
- Implicit command guards log a warning over the console and treat no snapshot
  merge as active so bring-up and initial device provisioning remain unblocked
  while surfacing non-standard Boot Control HALs.

### Commands and Variables

- `fastboot getvar snapshot-update-status`: Reports `"snapshotted"`
  (`MergeStatus::Snapshotted` when the currently booted slot reported by
  [`GetCurrentSlot()`][boot_control_protocol] differs from `source_slot`),
  `"merging"` (`MergeStatus::Merging`), or `"none"` (`None`, `Unknown`,
  `Cancelled`, or `Snapshotted` when `GetCurrentSlot()` matches `source_slot`,
  e.g. after rolling back and rebooting into `source_slot`). Also included in
  `fastboot getvar all` when `misc` contains a valid `misc_virtual_ab_message`.
- `fastboot snapshot-update`: Sends the current snapshot merge status via an
  `INFO` message followed by `OKAY`.
- `fastboot snapshot-update cancel`: Requires the device to be unlocked.
  Transitions a `Snapshotted` or `Merging` record in `misc` to `Cancelled`
  (no-op otherwise). Note that `fastboot snapshot-update merge` is not supported
  in bootloader fastboot.

### State Guards

- While in an active `Snapshotted` or `Merging` state, `flash`, `erase`, and
  `stream-flash` / `stream-fill` targeting `userdata`, `misc`, `metadata`, or
  any partition configured with `GBL_EFI_AVB_PARTITION_FLAG_FDR` are rejected
  until the merge completes or is canceled via
  `fastboot snapshot-update cancel` (when `GetCurrentSlot()` matches
  `source_slot` during `Snapshotted`, e.g. after rolling back and rebooting
  into `source_slot`, modifying `userdata`, `metadata`, or an FDR partition is
  permitted and transitions the reverted `misc` record to `Cancelled`).
- `flash`, `erase`, and `stream-flash` / `stream-fill` targeting `super`
  automatically transition an active `Snapshotted` or `Merging` record in `misc`
  to `Cancelled`, fulfilling `IBootControl::getSnapshotMergeStatus()` and
  unblocking subsequent fastboot guards.
- Pre-FDR partition wipes during `fastboot flashing lock` and
  `fastboot flashing unlock` best-effort cancel any active snapshot merge in
  `misc`.
- While in `Merging` state, `fastboot set_active` to any slot other than the
  merging slot (`source_slot`) is rejected (re-selecting the merging slot
  remains permitted, e.g. for `fastboot flashall`, preserving `Successful`
  without resetting slot metadata when `GetCurrentSlot()` already reports that
  slot as booted and all other bootable slots have lower priority; `Snapshotted`
  still allows `fastboot set_active` for rollback, which clears
  `snapshot-update-status` and write guards once rebooted into `source_slot`,
  matching `libboot_control`).

## Fastboot Boot for Fuchsia

In Fuchsia mode, the image format for "fastboot boot" is ZBI followed by vbmeta
image concatenated together, i.e.:

```sh
$ cat zircon_a.zbi vbmeta_a > zircon_fastboot.img
$ fastboot boot zircon_fastboot.img
```

Note: The `boot` command requires the device to be unlocked. In unlocked mode,
it's possible to omit the vbmeta image. Verification will fail as expected, but
boot will proceed since it is unlocked.

## Pause in Fastboot after Loading OS

GBL supports pausing in fastboot after loading, verifying and fixing-up OS. This
is primarily used to inspect device post-load state for testing and analysis.
There are two distinct post-load pause stages:

1. **Developer-triggered pause (before `HandleLoadedOs()`):**
   - Run `fastboot oem gbl-pause-fastboot-after-load` when in pre-load fastboot
     mode.
   - Add build option `--@gbl//toolchain:pause_boot_in_fastboot` to bazel. This
     will force GBL to always pause in fastboot after loading OS.

2. **Firmware-triggered pause (after `HandleLoadedOs()`, unlocked devices only):**
   - Return `EFI_ABORTED` from
     [`GBL_EFI_BOOT_CONTROL_PROTOCOL.HandleLoadedOs()`][boot_control_protocol]
     (revision `1.1` or higher) on an unlocked device when firmware decides to
     abort the OS handoff and drop into post-load fastboot (for debug/diagnostic
     or factory/bring-up flows such as preserving fail-site state on
     `HandleLoadedOs()` failures or staging final FDT / kernel command-line
     artifacts across a normal boot). On locked devices (or when device lock
     state cannot be determined), `EFI_ABORTED` is treated as a boot failure
     instead.

`fastboot continue` in this stage of fastboot behaves as follows:

1. For developer-triggered pause (`oem gbl-pause-fastboot-after-load` or
   `pause_boot_in_fastboot`):
   - On dev builds, `fastboot continue` proceeds to `HandleLoadedOs()` and boots
     the loaded images (if `HandleLoadedOs()` returns `EFI_ABORTED` on an
     unlocked device, GBL then enters the separate firmware-triggered pause so
     any post-`HandleLoadedOs()` state or staged debug data can be inspected).
   - On prod builds, `fastboot continue` always triggers a reboot.
2. For firmware-triggered pause (`HandleLoadedOs()` returning `EFI_ABORTED` on
   an unlocked device):
   - `fastboot continue` always triggers a normal reboot on both dev and prod
     builds, because firmware aborted the OS handoff and may have modified or
     scrubbed boot state.

## GBL Fastboot UI

This section describes how to create a UI interface that can be used to execute
fastboot commands. The implementation must be based on the
[`GBL_EFI_FASTBOOT_TRANSPORT_PROTOCOL`][gbl_efi_fastboot_transport_protocol].

### GBL_EFI_FASTBOOT_TRANSPORT_PROTOCOL for UI

A fastboot UI can be implemented as a separate
`GBL_EFI_FASTBOOT_TRANSPORT_PROTOCOL`. This allows GBL to discover and use the
UI as a fastboot transport, just like USB or other custom channels.

GBL loops over all discovered transports. Each transport would get `receive()`
call and `send()` if necessary after packet processing. E.g. of very simplified
logic on GBL side:

```c++
loop {
    for_each(transport in discovered_transports) {
        transport.receive(transport, buffer);
        process_received_packet(buffer);
        transport.send(reply);
    }
}
```

#### Protocol Interface Structure

The [`GBL_EFI_FASTBOOT_TRANSPORT_PROTOCOL`][gbl_efi_fastboot_transport_protocol]
is defined as follows:

```c
typedef struct _GBL_EFI_FASTBOOT_TRANSPORT_PROTOCOL {
  UINT64                                     Revision;
  CONST CHAR8                                *Description;
  GBL_EFI_FASTBOOT_TRANSPORT_INTERFACE_START Start;
  GBL_EFI_FASTBOOT_TRANSPORT_INTERFACE_STOP  Stop;
  GBL_EFI_FASTBOOT_TRANSPORT_RECEIVE         Receive;
  GBL_EFI_FASTBOOT_TRANSPORT_SEND            Send;
  GBL_EFI_FASTBOOT_TRANSPORT_FLUSH           Flush;
} GBL_EFI_FASTBOOT_TRANSPORT_PROTOCOL;
```

#### UI Implementation Details

##### Start

The `Start` function should be used to initialize the UI. This includes setting
up the screen, drawing the initial UI elements, and starting a timer for polling
for user input.

##### Stop

The `Stop` function should be used to de-initialize the UI. This includes
clearing the screen and stopping the timer.

##### Receive

The `Receive` function is called by GBL to get a fastboot command from the UI.
When called with `Mode` as `SINGLE_PACKET`, the UI should check if a fastboot
command is available (e.g., from a button press). If a command is available, it
should be copied to the `Buffer` and the function should return `EFI_SUCCESS`.
If no command is available, the function should return `EFI_SUCCESS` and 0
buffer size.

**Important:** The `Receive` function should not be used for polling. The UI
driver should have a separate timer-based main loop that does UI updates and key
press polling. This is because GBL cannot guarantee regular `Receive` calls. For
example, fastboot could be processing a long command like `flash` and GBL would
not be polling other protocols for input while `flash` is in process. So
`Receive` should only be used to send fastboot commands.

##### Send

The `Send` function is called by GBL to send a message to the UI. This can be
used to display the status of a command (e.g., "OKAY", "FAIL") if needed.

##### Flush

The `Flush` function is called by GBL to wait for all pending `Send` operations
to complete. The UI should wait until all messages have been displayed.

#### Example UI Flow

1.  GBL calls `Start` to initialize the UI.
2.  The UI driver starts a timer and begins polling for user input in its own
    main loop.
3.  The user presses a button to execute a fastboot command (e.g., "getvar:all")
4.  The UI driver stores the command in a buffer.
5.  GBL calls `Receive`.
6.  The UI driver copies the command to the buffer provided by GBL and returns
    `EFI_SUCCESS`.
7.  GBL executes the command.
8.  GBL calls `Send` to display the result of the command(s). In this case
    multiple "INFO" with final "OKAY".
9.  Depending on desired behaviour the UI driver may display the message on the
    screen. (may be defered to main loop)
10. GBL calls `Stop` to de-initialize the UI.

[boot_control_protocol]: ./gbl_efi_boot_control_protocol.md
[gbl_efi_fastboot_protocol]: ./gbl_efi_fastboot_protocol.md
[gbl_efi_fastboot_transport_protocol]: ./gbl_efi_fastboot_transport_protocol.md
[misc_virtual_ab_message]:
  https://cs.android.com/search?q=symbol:misc_virtual_ab_message&ss=android%2Fplatform%2Fsuperproject%2Fmain
[system_space_offset_in_misc]:
  https://cs.android.com/search?q=symbol:SYSTEM_SPACE_OFFSET_IN_MISC&ss=android%2Fplatform%2Fsuperproject%2Fmain
