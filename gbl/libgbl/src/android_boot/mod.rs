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

//! Android boot support.

use crate::{
    device_tree::{DtSourceLocation, SelectedDtComponentsMetadata},
    fastboot::{
        boot_items::{BootItem, BootItemContainer},
        split_loaded_android, AsyncTaskState, GblFastbootEntry, LoadedImageInfo,
    },
    gbl_avb::{ops::query_partition_buffer, ArrayMaxSpecializedParts, LoadPartition, Verification},
    gbl_println,
    metrics::{FirmwareVersionMetrics, GblMetrics, GblTime},
    misc::{read_bootloader_message_to, write_bootloader_message},
    ops::{BootBufferType, OneShotBootMode, RebootMode},
    slots::{slotted_part, Slot},
    GblOps, Result,
};
use bootparams::{bootconfig::BootConfigBuilder, entry::CommandlineParser};
use core::{ffi::CStr, fmt::Write, ops::Range};
use fdt::Fdt;
use libbuild_number::{format_build_fingerprint, format_build_vcs_info, BUILD_NUMBER, VERSION};
use liberror::Error;
use libgblutils::shared::Shared;
use misc::AndroidBootMode;

mod avf;
#[cfg(test)]
pub(crate) use avf::test::DUMMY_VENDOR_HANDOVER;
use avf::{avf_fixup_host_dt, avf_update_bootconfig, BootInfo};

pub(crate) mod hasher;

pub mod device_tree;
use device_tree::{
    fdt_build_bootargs, fdt_fixup_bootargs, fdt_propagate_random, fdt_select, NODE_CHOSEN,
    PROP_BOOTARGS, PROP_INITRD_END, PROP_INITRD_START,
};

pub mod vboot;
pub use vboot::{avb_verify_slot, PartitionsToVerify};

pub(crate) mod kernel;
pub use kernel::LoadedKernel;
pub(crate) mod load;
#[cfg(feature = "fuchsia")]
pub(crate) use load::get_kernel;
use load::{android_load_verified, pvmfw_load, ramdisk_load};

/// A helper to convert a bytes slice containing a null-terminated string to `str`
fn cstr_bytes_to_str(data: &[u8]) -> core::result::Result<&str, Error> {
    Ok(CStr::from_bytes_until_nul(data)?.to_str()?)
}

/// The set of partitions we always verify with libavb for Android boot.
pub const STANDARD_PARTITIONS: &[LoadPartition] = &[
    // LINT.IfChange(always_verify_partitions)
    LoadPartition::Boot,
    LoadPartition::VendorBoot,
    LoadPartition::VendorKernelBoot,
    LoadPartition::InitBoot,
    LoadPartition::Dtb,
    LoadPartition::Dtbo,
    LoadPartition::Pvmfw,
    // LINT.ThenChange(/gbl/docs/gbl_efi_avb_protocol.md:always_verify_partitions)
];

/// Loads Android images from the given slot on disk and fixes up bootconfig, commandline, and FDT.
///
/// On success, returns a tuple of (ramdisk, fdt, kernel).
pub fn android_load_verify_fixup<'a, 'b>(
    ops: &mut impl GblOps<'b>,
    slot: Option<Slot>,
    is_recovery: bool,
    boot_buffer: BootBuffer<'a>,
) -> Result<(&'a [u8], &'a [u8], LoadedKernel<'a>)> {
    let BootBuffer { mut boot_items, kernel, ramdisk, fdt: fdt_load } = boot_buffer;
    let scratch = boot_items.split_unused();

    // Get the list of device-specific partitions to verify.
    let requested_partitions: ArrayMaxSpecializedParts<_> =
        ops.avb_read_partition_attributes()?.filter(|p| p.verification.is_some()).collect();
    gbl_println!(
        ops,
        "FW requested {} extra partitions to be loaded/verified",
        requested_partitions.len()
    );

    // Holds the partitions to verify and their firmware-provided buffers. A buffer is queried when
    // libavb first accesses its partition, so verification overlaps with firmware preloading. The
    // exception is an optional partition that isn't on disk, see below.
    let mut partitions_to_verify = PartitionsToVerify::default();
    for partition in STANDARD_PARTITIONS
        .iter()
        .copied()
        .chain(requested_partitions.iter().map(LoadPartition::PlatformSpecific))
    {
        // TODO(b/578053084): libavb lacks a required/optional partition concept: with verification
        // enabled it requires only requested partitions listed in vbmeta descriptors, whereas with
        // verification disabled it requires all requested partitions. Because of this, GBL has to
        // pre-check the existence of optional partitions before requesting them. Remove this once
        // the required/optional partition concept is introduced into libavb.
        if partition.verification() == Verification::Required
            || ops
                .partition_size(&slotted_part(partition.name(), slot.map(|s| s.suffix)))?
                .is_some()
            // Not on disk, but firmware may provide it as a virtual partition that exists only as
            // a preloaded buffer. GBL must know whether it exists before requesting it (see the
            // TODO above), so its buffer is queried up front. The buffer is released right away
            // and queried again when libavb reads the partition.
            || match query_partition_buffer(ops, partition) {
                Ok(_) => true,
                Err(Error::NotFound) => false,
                Err(e) => return Err(e.into()),
            }
        {
            partitions_to_verify.try_push(partition)?
        }
    }

    let io_before_avb = ops.get_metrics().map(|m| m.total_io_ticks());
    let sw = ops.start_stopwatch();

    #[allow(unused_mut)]
    let mut res = avb_verify_slot(ops, slot, &mut partitions_to_verify);
    #[cfg(feature = "gbl_dev")]
    {
        use crate::android_boot::vboot::avb_fake_verify_slot;

        // AVB failed, try to use fake avb flow since we're in dev flow. Fallback locking state to
        // unlocked since inside dev GBL flow.
        if res.is_err() && ops.avb_read_device_status().map(|s| s.is_unlocked).unwrap_or(true) {
            gbl_println!(
                ops,
                "AVB failed with: {}. Dev flavor of GBL, so trying fake AVB flow.",
                res.as_ref().err().unwrap()
            );

            // Needs to drop explicitly so that `partitions_to_verify` can be used.
            drop(res);
            res = avb_fake_verify_slot(ops, slot, &mut partitions_to_verify);
        }
    }

    if let Some(ticks) = sw.elapsed_ticks(ops.get_time())
        && let Some(mut metrics) = ops.get_metrics()
    {
        metrics.add_avb_ticks(ticks);
        if let Some(io_before_avb) = io_before_avb {
            let avb_io = metrics.total_io_ticks().saturating_sub(io_before_avb);
            metrics.add_avb_io_ticks(avb_io);
        }
    }

    let (verify_data, status, unlocked) = res?;
    // Boot items are added from fastboot. It shall only be used when device is unlocked because it
    // effectively modifies boot images. The lock/unlock state should be the same one used by
    // libavb.
    let boot_items = unlocked.then_some(boot_items);

    let images = android_load_verified(ops, slot, unlocked, is_recovery, &verify_data)?;

    let sw = ops.start_stopwatch();
    let kernel = LoadedKernel::load(images.kernel, kernel)?;
    ops.record_stage_ticks(sw, |m| &mut m.kernel_load_ticks);

    let sw = ops.start_stopwatch();
    let ramdisk_len = ramdisk_load(&images.ramdisks[..], ramdisk)?;

    // Updates bootconfig with AVB results and GBL metadata.

    let mut bootconfig_builder = BootConfigBuilder::new(&mut ramdisk[ramdisk_len..])?;

    // Emit GBL-generated configs first to ensure they take precedence over any duplicates in
    // the commandline passthroughs (due to first-match resolution).
    bootconfig_builder.add_item("androidboot.verifiedbootstate", status.color)?;
    if !is_recovery {
        bootconfig_builder.add_item("androidboot.force_normal_boot", 1)?;
    }
    if let Some(s) = slot {
        bootconfig_builder
            .add_item("androidboot.slot_suffix", format_args!("_{}", s.suffix.as_char()))?;
    }
    add_android_gbl_bootconfig(&mut bootconfig_builder, ops.get_fw_api_level().ok())?;

    // Copy bootconfig items from the avb commandline with filtering to prevent chained vbmeta
    // blobs from trying to override or shadow properties we control.
    //
    // libavb doesn't indicate which commandline descriptors came from which blob, it just mashes
    // them all together, so we treat this whole commandline input as less-trusted.
    vbmeta_cmdline_to_bootconfig(
        ops,
        verify_data.cmdline().to_str().map_err(|_| Error::InvalidInput)?,
        &mut bootconfig_builder,
    )?;

    // Add bootconfig from vendor_boot.
    //
    // This does not need to be filtered because we know it's coming from the vendor boot image
    // which is a higher level of trust than arbitrary chained vbmeta blobs; if it's compromised
    // then we've already lost control of the ramdisk so the bootconfig params are irrelevant.
    bootconfig_builder.add_raw_lines_with(|_, out| {
        out.get_mut(..images.vendor_bootconfig.len())
            .ok_or(Error::BufferTooSmall(Some(images.vendor_bootconfig.len())))?
            .clone_from_slice(images.vendor_bootconfig);
        Ok(images.vendor_bootconfig.len())
    })?;
    ops.record_stage_ticks(sw, |m| &mut m.ramdisk_ticks);

    // Fixes up FDT.

    let sw = ops.start_stopwatch();
    let (selected, _) = fdt_select(ops, &images, scratch)?;
    ops.record_stage_ticks(sw, |m| &mut m.dt_select_ticks);

    let mut fdt = match &selected {
        Some(selected) => {
            let sw = ops.start_stopwatch();
            let mut fdt = Fdt::new_from_init(&mut fdt_load[..], selected.base_dt.dt)?;
            gbl_println!(ops, "Applying {} overlays", selected.overlays.len());
            fdt.multioverlay_apply(selected.overlays.iter().map(|c| c.dt))?;
            gbl_println!(ops, "Overlays applied");
            ops.record_stage_ticks(sw, |m| &mut m.dt_overlay_ticks);
            fdt
        }
        // TODO(b/555762992): This is a stopgap that fakes an empty device tree so the existing
        // fixup path still runs. Drop it once the proper no-device-tree boot flow lands.
        #[cfg(target_arch = "x86_64")]
        None => {
            use crate::constants::KiB;
            gbl_println!(ops, "WARNING: Booting with a synthesized empty device tree");
            let sz = fdt_load.len().min(KiB!(64));
            Fdt::new_empty(&mut fdt_load[..sz])?
        }
        #[cfg(not(target_arch = "x86_64"))]
        None => unreachable!("fdt_select only returns None on x86_64"),
    };

    let overlays = selected.as_ref().map_or(&[][..], |v| &v.overlays[..]);

    // Builds the FDT commandline. Reserves 1024 bytes for separators, kernel command line fixup
    // and FDT fixup.
    let sw = ops.start_stopwatch();
    fdt_build_bootargs(
        ops,
        &mut fdt,
        &images,
        overlays.iter().map(|c| c.dt),
        boot_items.as_ref(),
        1024,
    )?;
    ops.record_stage_ticks(sw, |m| &mut m.dt_fixup_ticks);

    // Builds pvmfw now that device trees are selected, so that its configuration includes the
    // selected VMDTBO, and describes it in the FDT.
    let avf_enabled = !images.pvmfw.is_empty();
    if avf_enabled {
        let sw = ops.start_stopwatch();
        let vmdtbo = selected.as_ref().and_then(|v| v.vmdtbo).map_or(&[][..], |v| v.dt);
        let mut pvmfw_buffer = ops.get_boot_buffer(BootBufferType::PvmfwData)?;
        let (pvmfw, pvmfw_bin_len) = pvmfw_load(
            ops,
            images.pvmfw,
            &mut pvmfw_buffer,
            kernel.attributes(),
            &BootInfo::new(unlocked, is_recovery, status.color, &verify_data),
            vmdtbo,
        )?;
        avf_fixup_host_dt(ops, &mut fdt, pvmfw, pvmfw_bin_len, &verify_data)?;
        ops.record_stage_ticks(sw, |m| &mut m.avf_ticks);
    }

    let selected_metadata = selected.map(|v| v.into_metadata());

    // Notifies platform to process loaded partitions before final bootconfig, kernel command line
    // and FDT fixup, so that backend can add fixup items that depend on certain partition data.
    //
    // Need to explicitly releases the partition buffers for the backend to safely inspect, update
    // or release them.
    drop(images);
    drop(verify_data);
    drop(partitions_to_verify);
    ops.sync_partition_buffer(false)?;

    let sw = ops.start_stopwatch();
    // Looking up /chosen walks every node before it, which takes milliseconds on large device
    // trees, so look it up once for all of its updates below.
    let mut chosen = fdt.find_or_add_node_mut(NODE_CHOSEN)?;

    fdt_propagate_random(ops, &mut chosen)?;

    // Reserves the ramdisk range properties, so that they can be updated in place after the fixup.
    chosen.set_property(PROP_INITRD_START, &0u64.to_be_bytes())?;
    chosen.set_property(PROP_INITRD_END, &0u64.to_be_bytes())?;

    fdt_fixup_bootargs(ops, &mut chosen)?;

    // Make sure we provide an actual device tree size, so FW can calculate amount of space
    // available for fixup.
    fdt.shrink_to_fit()?;
    ops.fixup_device_tree(fdt.as_mut())?;
    // The FDT is not resized after the fixup, so that totalsize reported by FW is preserved.
    ops.record_stage_ticks(sw, |m| &mut m.dt_fixup_ticks);

    // Finalize and fixup bootconfig.
    let bootconfig_sz = finalize_bootconfig(
        ops,
        bootconfig_builder,
        avf_enabled,
        selected_metadata.as_ref(),
        boot_items,
    )?;
    let ramdisk_len = ramdisk_len + bootconfig_sz;

    // Finalizes FDT with ramdisk address.
    let fdt_sz = finalize_dt(ops, fdt_load, &ramdisk[..ramdisk_len])?;

    Ok((&ramdisk[..ramdisk_len], &fdt_load[..fdt_sz], kernel))
}

/// Add gbl properties to be exported to android boot properties.
fn add_android_gbl_bootconfig(builder: &mut impl Write, fw_api_level: Option<u64>) -> Result<()> {
    writeln!(builder, "androidboot.gbl.version={VERSION}").map_err(Error::from)?;
    writeln!(builder, "androidboot.gbl.build_number={BUILD_NUMBER}").map_err(Error::from)?;
    writeln!(builder, "androidboot.gbl.fingerprint={}", format_build_fingerprint!())
        .map_err(Error::from)?;
    writeln!(builder, "androidboot.gbl.vcs={}", format_build_vcs_info!()).map_err(Error::from)?;
    // TODO(b/484066914): Error if this var is missing.
    if let Some(fw_api_level) = fw_api_level {
        writeln!(builder, "androidboot.gbl.fw.api_level={fw_api_level}").map_err(Error::from)?;
    }
    Ok(())
}

/// Validates and appends command line entries to bootconfig.
///
/// The validation prevents any entries which might attempt to modify existing values. The idea here
/// is that GBL has already added its bootconfig values e.g. `androidboot.verifiedbootstate`, and we
/// do not want vbmeta commandline properties to be able to override these entries.
///
/// It's difficult to get the validation exactly right because it depends on how the kernel and init
/// process the bootconfig, and they aren't always in agreement (for example init doesn't currently
/// handle quoting, but just splits on `\n` without considering quotes). To avoid dependencies on
/// specific implementation details, this function is overly cautious and prohibits some entries
/// that might technically be valid. This should be OK because more complicated bootconfigs can
/// still be specified in the boot images; this only filters parameters coming from vbmeta
/// commandline descriptors which should be very simple.
fn vbmeta_cmdline_to_bootconfig<'a>(
    ops: &mut impl GblOps<'a>,
    cmdline: &str,
    builder: &mut BootConfigBuilder,
) -> Result<()> {
    for entry in CommandlineParser::new(cmdline) {
        let entry = entry?;

        // For now, prohibit any use of `:=` or `+=`.
        //
        // There are some subtleties here and we mask out some technically valid entries:
        //   * foo=bar:=baz - valid, creates one item {"foo": "bar:=baz"}
        //   * foo=bar\nbaz:=qux - invalid, creates {"foo": "bar"} and overrides {"baz": "qux"}
        //   * foo="bar\nbaz:=qux" - valid, creates one item {"foo": "bar\nbaz:=qux"}
        //     * note: _not_ valid for init, which doesn't properly escape `\n` inside quotes
        //
        // But this behavior depends on the particular implementation details in the OS, so to
        // be extra safe we just prohibit anything that looks like it might be attempting to
        // override a value.
        let check = |config: &str| match config.contains(":=") || config.contains("+=") {
            true => Err(Error::SecurityViolation),
            false => Ok(()),
        };

        // Log the exact descriptor and error out if we fail - the expectation of vbmeta is that all
        // commandline parameters will get passed into the kernel, if we cannot do this then we
        // should fail loudly instead of silently dropping them.
        builder.add_checked_item(&entry, check).inspect_err(|e| {
            gbl_println!(
                ops,
                "Error: failed to convert commandline descriptor {} to bootconfig: {}",
                &entry,
                e
            );
        })?
    }
    Ok(())
}

/// Sets `linux,initrd-start/end` in FDT without changing its size.
///
/// # Args
///
/// * `ops`: An implementation of GblOps.
/// * `fdt`: Target FDT to fixup.
/// * `ramdisk`: Target ramdisk for setting `linux,initrd-start/end`
fn finalize_dt<'b>(ops: &mut impl GblOps<'b>, fdt: &mut [u8], ramdisk: &[u8]) -> Result<usize> {
    let mut fdt = Fdt::new(fdt)?;
    let Range { start, end } = ramdisk.as_ptr_range();
    let ramdisk_addr = u64::try_from(start as usize)?;
    let ramdisk_end = u64::try_from(end as usize)?;
    let mut chosen = fdt.find_or_add_node_mut(NODE_CHOSEN)?;
    chosen.set_property(PROP_INITRD_START, &ramdisk_addr.to_be_bytes())?;
    chosen.set_property(PROP_INITRD_END, &ramdisk_end.to_be_bytes())?;
    gbl_println!(ops, "linux,initrd-start: {:#x}", ramdisk_addr);
    gbl_println!(ops, "linux,initrd-end: {:#x}", ramdisk_end);
    // Print the final commandline. If the bootargs were changed by the firmware during fdt fixup,
    // then the firmware must ensure the bootargs end with '\0'.
    let final_command_line =
        CStr::from_bytes_until_nul(chosen.get_property(PROP_BOOTARGS)?).map_err(Error::from)?;
    gbl_println!(ops, "final cmdline: {:?}", final_command_line);

    Ok(fdt.size()?)
}

/// Serializes GBL perf metrics to bootconfig.
fn add_perf_metrics(
    builder: &mut BootConfigBuilder,
    metrics: &GblMetrics,
    time: &impl GblTime,
) -> Result<()> {
    let boot_time = metrics.start_tick.and_then(|start| time.elapsed_ticks(start).ok());
    let stages = [
        ("androidboot.gbl.perf.boot_time", boot_time),
        ("androidboot.gbl.perf.avb", metrics.avb_ticks),
        ("androidboot.gbl.perf.avb_fw_cb", metrics.avb_fw_cb_ticks),
        ("androidboot.gbl.perf.avb_io", metrics.avb_io_ticks),
        ("androidboot.gbl.perf.kernel_load", metrics.kernel_load_ticks),
        ("androidboot.gbl.perf.dt_select", metrics.dt_select_ticks),
        ("androidboot.gbl.perf.dt_overlay", metrics.dt_overlay_ticks),
        ("androidboot.gbl.perf.dt_fixup", metrics.dt_fixup_ticks),
        ("androidboot.gbl.perf.ramdisk", metrics.ramdisk_ticks),
        ("androidboot.gbl.perf.avf", metrics.avf_ticks),
    ];
    for (key, ticks) in stages {
        if let Some(ticks) = ticks {
            builder.add_item(key, time.ticks_to_us(ticks))?;
        }
    }
    for (name, ticks) in metrics.io_timings_ticks.iter() {
        if STANDARD_PARTITIONS.iter().any(|p| p.name() == name) {
            let us = time.ticks_to_us(*ticks);
            writeln!(builder, "androidboot.gbl.perf.io.{name}={us}").map_err(Error::from)?;
        }
    }

    Ok(())
}

/// Serializes GBL firmware version metrics to bootconfig using flat syntax.
fn add_firmware_version_metrics(
    builder: &mut BootConfigBuilder,
    proto_metrics: &FirmwareVersionMetrics,
) -> Result<()> {
    for (name, version) in proto_metrics.iter() {
        writeln!(builder, "androidboot.gbl.fw_version.{name}={version}",).map_err(Error::from)?;
    }
    Ok(())
}

/// Helper for performing platform custom bootconfig fixup.
///
/// # Args
///
/// * `ops`: An implementation of GblOps.
/// * `builder`: Bootconfig built so far.
/// * `avf_enabled`: Whether to write AVF-related bootconfig.
/// * `selected_dt_metadata`: Metadata for selected device tree components, or `None` if the boot
///   images provided none and the device tree was synthesized.
/// * `boot_items`: Fastboot boot items.
fn finalize_bootconfig<'b, 'c>(
    ops: &mut impl GblOps<'b>,
    mut builder: BootConfigBuilder,
    avf_enabled: bool,
    selected_dt_metadata: Option<&SelectedDtComponentsMetadata>,
    boot_items: Option<BootItemContainer<'c>>,
) -> Result<usize> {
    let sw = ops.start_stopwatch();
    if avf_enabled {
        let vmdtbo = selected_dt_metadata.and_then(|v| v.vmdtbo.as_ref());
        avf_update_bootconfig(ops, &mut builder, vmdtbo)?;
    }

    if let Some(selected_dt_metadata) = selected_dt_metadata {
        match &selected_dt_metadata.base_dt.location {
            DtSourceLocation::DtIndex(source_index) => {
                builder.add_item("androidboot.dtb_idx", source_index)?;
                builder.add_item("androidboot.dtb_source", selected_dt_metadata.base_dt.source)?;
            }
            DtSourceLocation::FitConfigOffset(config_offset) => {
                builder.add_item("androidboot.fit_source", selected_dt_metadata.base_dt.source)?;
                builder.add_item("androidboot.fit_configuration_offset", config_offset)?;
            }
        }

        builder.add_array(
            "androidboot.dtbo_idx",
            selected_dt_metadata.overlays.iter().filter_map(|m| match m.location {
                DtSourceLocation::DtIndex(source_index) => Some(source_index),
                DtSourceLocation::FitConfigOffset(_) => None,
            }),
        )?;

        builder.add_array(
            "androidboot.dtbo_source",
            selected_dt_metadata.overlays.iter().filter_map(|m| match m.location {
                DtSourceLocation::DtIndex(_source_index) => Some(m.source),
                DtSourceLocation::FitConfigOffset(_) => None,
            }),
        )?;
    }

    if let Some(ref v) = boot_items {
        for val in v.utf8_items(BootItem::Bootconfig) {
            write!(builder, "{}{}", val, if val.ends_with("\n") { "" } else { "\n" })
                .map_err(Error::from)?;
        }
    }
    // Adds platform-specific bootconfig.
    builder.add_raw_lines_with(|bytes, out| {
        Ok(ops.fixup_bootconfig(bytes, out)?.map(|slice| slice.len()).unwrap_or(0))
    })?;
    ops.record_stage_ticks(sw, |m| &mut m.ramdisk_ticks);

    if let Some(metrics) = ops.get_metrics()
        && let Some(time) = ops.get_time()
    {
        add_perf_metrics(&mut builder, &metrics, time)?;
    }

    #[cfg(feature = "gbl_tracing")]
    if let Some(v) = trace::gbl_trace_buffer_info() {
        gbl_println!(ops, "Adding trace buffer info {:#x}:{:#x}", v.start, v.len());
        writeln!(builder, "androidboot.gbl.trace_addr={:#x}", v.start).map_err(Error::from)?;
        writeln!(builder, "androidboot.gbl.trace_size={:#x}", v.len()).map_err(Error::from)?;
    }

    add_firmware_version_metrics(&mut builder, &ops.get_firmware_version_metrics())?;

    Ok(builder.config_bytes().len())
}

/// Gets the target slot to boot.
pub(crate) fn get_boot_slot<'a>(ops: &mut impl GblOps<'a>) -> Result<Option<Slot>> {
    match ops.get_current_slot() {
        Ok(slot) => Ok(Some(slot)),
        #[cfg(feature = "gbl_dev")]
        Err(e @ (Error::Unsupported | Error::NotFound)) => {
            if ops.partition_size("boot_a")?.is_some() {
                gbl_println!(
                    ops,
                    "Slotting is not supported but boot_a exists. Defaulting to 'a' slot. \
                    This is only supported on dev GBL"
                );
                Ok(Some(Slot { suffix: 'a'.try_into().unwrap(), ..Default::default() }))
            } else if ops.partition_size("boot")?.is_some() {
                gbl_println!(
                    ops,
                    "Slotting is not supported and boot_a not found, but boot exists. Defaulting to slotless. \
                    This is only supported on dev GBL"
                );
                Ok(None)
            } else {
                gbl_println!(
                    ops,
                    "Slotting is not supported and neither boot_a nor boot found. Failing."
                );
                Err(e.into())
            }
        }
        Err(e) => {
            gbl_println!(ops, "Failed to get boot slot: {e}");
            Err(e.into())
        }
    }
}

/// Contains loaded, verified and fixed-up images.
#[derive(Copy, Clone)]
pub(crate) struct LoadedImages<'a> {
    pub(crate) ramdisk: &'a [u8],
    pub(crate) fdt: &'a [u8],
    pub(crate) kernel: LoadedKernel<'a>,
}

/// Contains various boot buffers
#[derive(Debug, Default)]
pub struct BootBuffer<'a> {
    /// General load buffer internally manages a BootItemContainer.
    boot_items: BootItemContainer<'a>,
    /// Kernel load buffer.
    pub kernel: &'a mut [u8],
    /// Ramdisk load buffer.
    pub ramdisk: &'a mut [u8],
    /// FDT load buffer.
    pub fdt: &'a mut [u8],
}

impl<'a> BootBuffer<'a> {
    /// Creates a new instance.
    pub fn new(
        buffer: &'a mut [u8],
        kernel: &'a mut [u8],
        ramdisk: &'a mut [u8],
        fdt: &'a mut [u8],
    ) -> Self {
        let boot_items = BootItemContainer::new(buffer);
        Self { boot_items, kernel, ramdisk, fdt }
    }

    /// Creates an instance that borrows internal fields.
    pub fn as_borrowed(&mut self) -> BootBuffer<'_> {
        BootBuffer {
            boot_items: self.boot_items.as_borrowed(),
            kernel: &mut *self.kernel,
            ramdisk: &mut *self.ramdisk,
            fdt: &mut *self.fdt,
        }
    }

    /// Gets unused buffer from general load as scratch.
    pub fn scratch(&mut self) -> &mut [u8] {
        self.boot_items.get_unused()
    }

    /// Gets the boot item container.
    pub(crate) fn boot_items(&mut self) -> &mut BootItemContainer<'a> {
        &mut self.boot_items
    }
}

impl<'a> From<&'a mut [u8]> for BootBuffer<'a> {
    fn from(general: &'a mut [u8]) -> Self {
        Self { boot_items: BootItemContainer::new(general), ..Default::default() }
    }
}

/// Helper for checking that whether `fastboot continue` in paused fastboot mode should reboot.
fn paused_fastboot_continue_should_reboot() -> bool {
    // In prod, don't proceed since device security setting may have been changed.
    // In dev, allow booting since an automated test flow may want to pause in fastboot to
    // check expected device state but still want to continue to test that OS boot works as well.
    cfg!(not(feature = "gbl_dev"))
}

/// Runs full Android bootloader bootflow before kernel handoff.
///
/// The API performs slot selection, handles boot mode, fastboot and loads and verifies Android from
/// disk.
///
/// # Args:
///
/// * `ops`: An implementation of `GblOps`.
/// * `boot_buffer`: Buffers for loading various Android images.
/// * `run_fastboot`: A closure for running GBL fastboot. The closure is passed a
///   `GblFastbootEntry` type which provides methods for running GBL fastboot. The caller is
///   responsible for preparing the required inputs and calling the method in the closure. See
///   `GblFastbootEntry` for more details.
///
/// On success, returns a tuple corresponding to `(ramdisk, FDT, kernel, unused)`
pub fn android_main<'a, 'b, G: GblOps<'a>>(
    ops: &mut G,
    mut boot_buffer: BootBuffer<'b>,
    mut run_fastboot: impl FnMut(GblFastbootEntry<'_, G>),
) -> Result<(&'b [u8], &'b [u8], LoadedKernel<'b>, &'b mut [u8])> {
    let boot_mode = match read_bootloader_message_to(ops, boot_buffer.scratch()) {
        Ok(bcb) => {
            let mode = bcb
                .boot_mode()
                .inspect_err(|e| {
                    let cmd = bcb.boot_command();
                    gbl_println!(ops, "Failed to parse BCB boot command {cmd:?}: {e}");
                })
                .unwrap_or(AndroidBootMode::Normal);
            if matches!(mode, AndroidBootMode::BootloaderBootOnce) {
                bcb.update_boot_command(AndroidBootMode::Normal);
                if let Err(e) = write_bootloader_message(ops, bcb) {
                    gbl_println!(ops, "Failed to clear BCB in misc partition: {e}");
                }
            }
            mode
        }
        Err(e) => {
            gbl_println!(ops, "Failed to read bootloader message from misc partition: {e}");
            gbl_println!(ops, "Ignoring error and assuming normal boot mode");
            AndroidBootMode::Normal
        }
    };
    gbl_println!(ops, "Boot mode from BCB: {boot_mode:?}");

    let one_shot_boot_mode = ops
        .get_one_shot_boot_mode()
        .inspect_err(|e| {
            gbl_println!(ops, "Failed to check hardware triggered boot mode override: {e}");
            gbl_println!(ops, "Ignoring error and assuming not triggered");
        })
        .unwrap_or(None);
    gbl_println!(ops, "Hardware triggered boot mode override: {one_shot_boot_mode:?}");

    let slot_res = get_boot_slot(ops);

    let result = &mut Default::default();
    // Checks and enters fastboot.
    if matches!(
        (one_shot_boot_mode, boot_mode),
        (Some(OneShotBootMode::Bootloader), _) | (None, AndroidBootMode::BootloaderBootOnce)
    ) {
        gbl_println!(ops, "Entering fastboot mode...");
        let async_task_state = Shared::from(AsyncTaskState::default());
        run_fastboot(GblFastbootEntry {
            ops,
            boot_buffer: boot_buffer.as_borrowed(),
            result,
            load_result: None,
            async_task_state: &async_task_state,
        });
        gbl_println!(ops, "Leaving fastboot mode...");

        if !matches!(&result.loaded_image_info, LoadedImageInfo::Android { .. }) {
            // Device state or disk content might have changed. Re-sync preloaded partition buffer.
            ops.sync_partition_buffer(true)?;

            // Checks whether fastboot has set a different active slot. Reboot if it does.
            //
            // Skipping this when `slot_res` is `Err` (e.g. slot metadata not yet provisioned) is
            // not security-relevant: the disk boot path below fails with the same `slot_res`
            // error, and a "fastboot boot" image still requires an unlocked device. Likewise, a
            // missing or corrupted `misc` only affects which boot mode is selected; every boot
            // path still goes through AVB verification and rollback protection.
            if let Ok(Some(s)) = slot_res
                && matches!(result.last_set_active_slot, Some(x) if x != s.suffix.as_char())
            {
                gbl_println!(ops, "Active slot changed by \"fastboot set_active\". Reset..");
                ops.reboot(RebootMode::Normal, false)?;
            }
        }
    }

    let load_res = match &result.loaded_image_info {
        info @ LoadedImageInfo::Android { .. } => {
            gbl_println!(ops, "Booting from \"fastboot boot\"");
            Ok(info.clone())
        }
        _ => {
            let is_recovery = boot_mode.should_enter_recovery()
                || matches!(one_shot_boot_mode, Some(OneShotBootMode::Recovery));
            slot_res.and_then(|slot| {
                android_load_verify_fixup(ops, slot, is_recovery, boot_buffer.as_borrowed()).map(
                    |(ramdisk, fdt, kernel)| LoadedImageInfo::Android {
                        ramdisk: ramdisk.len(),
                        fdt: fdt.len(),
                        kernel: kernel.attributes().raw_size,
                    },
                )
            })
        }
    };

    if result.pause_in_fastboot || ops.one_shot_pause_fastboot_after_load() {
        let result = &mut Default::default();
        // Some fastboot functions require a general load buffer as scratch. Image buffers are
        // only available if load fails, otherwise they hold the loaded images.
        let (load_res, boot_buffer) = match load_res.as_ref() {
            Ok(v) => {
                let (ramdisk, fdt, kernel, unused) =
                    split_loaded_android(v.clone(), boot_buffer.as_borrowed()).unwrap();
                (Ok(LoadedImages { ramdisk, fdt, kernel }), unused.into())
            }
            Err(e) => (Err(e), boot_buffer.as_borrowed()),
        };
        let load_result = Some(load_res.inspect_err(|e| gbl_println!(ops, "Load failed: {e}")));
        gbl_println!(ops, "Pausing in fastboot...");
        // Disable tracing for post-load fastboot as it is for debug/test only and not part of
        // normal functional flow.
        let _guard = trace::TraceGuard::new(false);
        let async_task_state = Shared::from(AsyncTaskState::default());
        run_fastboot(GblFastbootEntry {
            ops,
            boot_buffer,
            result,
            load_result,
            async_task_state: &async_task_state,
        });
        if paused_fastboot_continue_should_reboot() {
            gbl_println!(ops, "Device state may have changed. Rebooting...");
            ops.reboot(RebootMode::Normal, false)?;
        }
    }

    let (ramdisk, fdt, kernel, unused) = split_loaded_android(load_res?, boot_buffer).unwrap();

    // Note: handle_loaded_os must be the last call in the boot flow, as the implementation
    // may take over control flow with firmware-specific HLOS handoff, so never return back.
    match ops.handle_loaded_os(kernel.raw(), ramdisk, fdt) {
        // Loaded OS handling is optional.
        Ok(_) | Err(Error::Unsupported) => {}
        #[cfg(feature = "gbl_dev")]
        Err(Error::NotFound) => {}
        Err(e) => return Err(e.into()),
    }

    Ok((ramdisk, fdt, kernel, unused))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        android_boot::device_tree::{
            KASLR_SEED_PROP, KASLR_SEED_SIZE_BYTES, RNG_SEED_PROP, RNG_SEED_SIZE_BYTES,
        },
        constants::{KiB, MiB, FDT_ALIGNMENT, KERNEL_ALIGNMENT, PAGE_SIZE},
        fastboot::test::{make_expected_transport_out, SharedTestListener},
        gbl_avb::{
            state::{BootStateColor, KeyValidationStatus},
            AvbPartition, AvbProperty, Critical, Fdr, PartitionName, SpecializedPartition,
        },
        metrics::FirmwareVersion,
        misc::test::read_bootloader_message,
        ops::{
            test::{into_refmut_bytes, slot, FakeGblOps, FakeGblOpsStorage, FakeGblTime},
            PartitionBuffer,
        },
        tests::{read_test_data, read_test_data_as_str, test_data_exists, PVMFW_DATA_ALIGNMENT},
        IntegrationError,
    };
    use avf::{
        test::{dummy_pvmfw_partition, DUMMY_VENDOR_HANDOVER},
        PROTECTED_PROP, UNPROTECTED_PROP,
    };
    use bootparams::bootconfig::{extract_bootconfig, BootConfigBuilder, BOOTCONFIG_TRAILER_SIZE};
    use cfg_if::cfg_if;
    use fdt::std_props;
    use libbuild_number::{BUILD_BRANCH, BUILD_NUMBER, BUILD_REVISION, VERSION};
    use libtestutils::AlignedBuffer;
    use std::{
        ascii::escape_default,
        cell::{Cell, RefCell},
        collections::{BTreeMap, HashMap},
        ffi::CString,
        path::Path,
        rc::Rc,
        str::from_utf8,
        string::String,
    };

    /// Rollback index location used in test artifacts.
    pub(crate) const TEST_ROLLBACK_INDEX_LOCATION: usize = 1;
    /// Rollback index value used in test artifacts.
    pub(crate) const TEST_ROLLBACK_INDEX: u64 = 2;

    // The vendor bootconfig in the generated vendor boot image.
    // See libgbl/testdata/gen_test_data.py for test data generation.
    pub(crate) const TEST_VENDOR_BOOTCONFIG: &str =
        "androidboot.config_1=val_1\x0aandroidboot.config_2=val_2\x0a";

    /// A key used to sign test vbmeta images. Each variant carries the public-key
    /// digest libavb reports in `androidboot.vbmeta.public_key_digest` (the sha256
    /// of the AVB-serialized public key).
    #[derive(Clone, Copy)]
    pub(crate) enum TestVbmetaKey {
        Rsa4096,
        Mldsa65,
        Mldsa87,
    }

    impl TestVbmetaKey {
        pub(crate) fn public_key_digest(self) -> &'static str {
            match self {
                Self::Rsa4096 => "7ec02ee1be696366f3fa91240a8ec68125c4145d698f597aa2b3464b59ca7fc3",
                Self::Mldsa65 => "0e84a0f0725841b15919a9db89705791c13d39be002516d2481dec3ed3f2b6ce",
                Self::Mldsa87 => "2ec52b1617dfd35327a766571a410c46a5d3299d2d0f858300a49bd614a8df21",
            }
        }
    }

    /// Boot buffers for tests.
    pub(crate) struct TestBootBuffer {
        general: AlignedBuffer,
        kernel: AlignedBuffer,
        ramdisk: AlignedBuffer,
        fdt: AlignedBuffer,
    }

    impl TestBootBuffer {
        /// Creates a new instance.
        pub(crate) fn new() -> Self {
            Self {
                general: AlignedBuffer::new(MiB!(8), FDT_ALIGNMENT),
                kernel: AlignedBuffer::new(MiB!(64), KERNEL_ALIGNMENT),
                ramdisk: AlignedBuffer::new(MiB!(8), PAGE_SIZE),
                fdt: AlignedBuffer::new(MiB!(1), FDT_ALIGNMENT),
            }
        }

        /// Gets the `BootBuffer`.
        pub(crate) fn get(&mut self) -> BootBuffer<'_> {
            BootBuffer::new(&mut self.general, &mut self.kernel, &mut self.ramdisk, &mut self.fdt)
        }
    }

    /// Expected AVB properties provided by the test data.
    pub(crate) const EXPECTED_AVB_PROPS: &[(&str, &str)] = &[
        ("com.android.build.system.os_version", "1"),
        ("com.android.build.system.security_patch", "1"),
    ];

    // Expected FDT properties provided by `dtb_a`.
    const EXPECTED_DTB_PROPS_A: &[(&str, &CStr, Option<&[u8]>)] =
        &[("/chosen", c"dtb_slot", Some(b"a\0"))];

    // Expected FDT properties aplied by `dtbo_a`.
    const EXPECTED_DTBO_PROPS_A: &[(&str, &CStr, Option<&[u8]>)] = &[
        ("/chosen/first_overlay", c"overlay_a_property", Some(b"overlay_a_val\0")),
        ("/chosen/first_overlay", c"second_overlay_a_property", Some(b"second_overlay_a_val\0")),
    ];

    // Expected FDT properties provided by `dtb_b`.
    const EXPECTED_DTB_PROPS_B: &[(&str, &CStr, Option<&[u8]>)] =
        &[("/chosen", c"dtb_slot", Some(b"b\0"))];

    // Expected FDT properties aplied by `dtbo_b`.
    const EXPECTED_DTBO_PROPS_B: &[(&str, &CStr, Option<&[u8]>)] = &[
        ("/chosen/first_overlay", c"overlay_b_property", Some(b"overlay_b_val\0")),
        ("/chosen/first_overlay", c"second_overlay_b_property", Some(b"second_overlay_b_val\0")),
    ];

    // Expected FDT properties provided by `boot` or `vendor_boot`.
    const EXPECTED_FDT_PROPS: &[(&str, &CStr, Option<&[u8]>)] =
        &[("/chosen", c"builtin", Some(&[1]))];

    /// Generates a readable string for a bootconfig bytes.
    pub(crate) fn dump_bootconfig(data: &[u8]) -> String {
        let s = data.iter().map(|v| escape_default(*v).to_string()).collect::<Vec<_>>().concat();
        let s = s.split("\\\\").collect::<Vec<_>>().join("\\");
        s.split("\\n").collect::<Vec<_>>().join("\n")
    }

    /// A helper for assert checking ramdisk binary and bootconfig separately.
    pub(crate) fn check_ramdisk(ramdisk: &[u8], expected_bin: &[u8], expected_bootconfig: &[u8]) {
        let (ramdisk, bootconfig) = ramdisk.split_at(expected_bin.len());
        assert_eq!(ramdisk, expected_bin);
        assert_eq!(
            bootconfig,
            expected_bootconfig,
            "\nexpect: \n{}\nactual: \n{}\n",
            dump_bootconfig(expected_bootconfig),
            dump_bootconfig(bootconfig),
        );
    }

    /// A helper for generating expected bootconfig with the given parameters.
    pub(crate) struct ExpectedBootconfigBuilder {
        slot: Option<char>,
        vbmeta_size: usize,
        digest: String,
        partition_digests: BTreeMap<String, String>,
        public_key_digest: String,
        color: BootStateColor,
        unlocked: bool,
        force_normal_boot: bool,
        vendor_bootconfig: Option<String>,
        dtb_idx: Option<usize>,
        dtb_source: Option<String>,
        dtbo_idx: Vec<usize>,
        dtbo_source: Vec<String>,
        extra: String,
    }

    impl ExpectedBootconfigBuilder {
        pub(crate) fn new() -> Self {
            Self {
                slot: None,
                vbmeta_size: 0,
                digest: String::new(),
                partition_digests: BTreeMap::new(),
                public_key_digest: String::new(),
                color: BootStateColor::Green,
                unlocked: false,
                force_normal_boot: true,
                vendor_bootconfig: None,
                dtb_idx: None,
                dtb_source: None,
                dtbo_idx: Vec::new(),
                dtbo_source: Vec::new(),
                extra: String::new(),
            }
        }

        pub(crate) fn slot(mut self, slot: char) -> Self {
            self.slot = Some(slot);
            self
        }

        pub(crate) fn vbmeta_size(mut self, size: usize) -> Self {
            self.vbmeta_size = size;
            self
        }

        pub(crate) fn digest(mut self, digest: impl Into<String>) -> Self {
            self.digest = digest.into();
            self
        }

        pub(crate) fn partition_digest(mut self, name: &str, digest: impl Into<String>) -> Self {
            self.partition_digests.insert(name.into(), digest.into());
            self
        }

        pub(crate) fn public_key_digest(mut self, key: TestVbmetaKey) -> Self {
            self.public_key_digest = key.public_key_digest().to_string();
            self
        }

        pub(crate) fn color(mut self, color: BootStateColor) -> Self {
            self.color = color;
            self
        }

        pub(crate) fn unlocked(mut self, unlocked: bool) -> Self {
            self.unlocked = unlocked;
            self
        }

        pub(crate) fn force_normal_boot(mut self, force: bool) -> Self {
            self.force_normal_boot = force;
            self
        }

        pub(crate) fn vendor_bootconfig(mut self, vendor_bootconfig: &str) -> Self {
            self.vendor_bootconfig = Some(vendor_bootconfig.to_string());
            self
        }

        pub(crate) fn dtb_idx(mut self, idx: usize) -> Self {
            self.dtb_idx = Some(idx);
            self
        }

        pub(crate) fn dtb_source(mut self, source: impl Into<String>) -> Self {
            self.dtb_source = Some(source.into());
            self
        }

        pub(crate) fn dtbo_idx(mut self, idx: &[usize]) -> Self {
            self.dtbo_idx = idx.to_vec();
            self
        }

        pub(crate) fn dtbo_source(mut self, source: &[&str]) -> Self {
            self.dtbo_source = source.iter().map(|&s| s.to_owned()).collect();
            self
        }

        pub(crate) fn extra(mut self, extra: impl Into<String>) -> Self {
            self.extra += &extra.into();
            self
        }

        /// Returns the bootconfig properties we expect GBL to add at runtime.
        pub(crate) fn build_string_gbl_props(&self) -> String {
            let mut result = String::new();
            writeln!(result, "androidboot.verifiedbootstate={}", self.color).unwrap();
            if self.force_normal_boot {
                writeln!(result, "androidboot.force_normal_boot=1").unwrap();
            }
            if let Some(slot) = self.slot {
                writeln!(result, "androidboot.slot_suffix=_{slot}").unwrap();
            }
            add_android_gbl_bootconfig(&mut result, Some(202604)).unwrap();
            result
        }

        /// Returns the bootconfig properties we expect AVB to add during verification.
        pub(crate) fn build_string_avb_props(&self) -> String {
            let mut result = String::new();
            let device_state = match self.unlocked {
                true => "unlocked",
                false => "locked",
            };
            let vbmeta_hash_alg = match self.digest.len() {
                64 => "sha256",
                _ => "sha512",
            };
            write!(
                result,
                "androidboot.vbmeta.device=PARTUUID=00000000-0000-0000-0000-000000000000\n\
                androidboot.vbmeta.public_key_digest={}\n\
                androidboot.vbmeta.avb_version=1.4\n\
                androidboot.vbmeta.device_state={device_state}\n\
                androidboot.vbmeta.hash_alg={}\n\
                androidboot.vbmeta.size={}\n\
                androidboot.vbmeta.digest={}\n\
                androidboot.veritymode=enforcing\n\
                androidboot.veritymode.managed=yes\n",
                self.public_key_digest, vbmeta_hash_alg, self.vbmeta_size, self.digest
            )
            .unwrap();

            for (k, v) in &self.partition_digests {
                writeln!(result, "androidboot.vbmeta.{k}.hash_alg=sha256").unwrap();
                writeln!(result, "androidboot.vbmeta.{k}.digest={v}").unwrap();
            }
            result
        }

        /// Returns the bootconfig properties we expect from the vendor_boot image.
        pub(crate) fn build_string_vendor_props(&self) -> String {
            let mut result = String::new();
            if let Some(vendor_bootconfig) = &self.vendor_bootconfig {
                result.push_str(vendor_bootconfig);
            }
            result
        }

        /// Returns the bootconfig properties we expect indicating the DTB selection.
        pub(crate) fn build_string_dtb_props(&self) -> String {
            let mut result = String::new();
            if let Some(dtb_idx) = self.dtb_idx {
                writeln!(result, "androidboot.dtb_idx={dtb_idx}").unwrap();
            }
            if let Some(dtb_source) = &self.dtb_source {
                writeln!(result, "androidboot.dtb_source={dtb_source}").unwrap();
            }
            if !self.dtbo_idx.is_empty() {
                let idx =
                    self.dtbo_idx.iter().map(ToString::to_string).collect::<Vec<_>>().join(",");
                writeln!(result, "androidboot.dtbo_idx={idx}").unwrap();
            }
            if !self.dtbo_source.is_empty() {
                writeln!(result, "androidboot.dtbo_source={}", self.dtbo_source.join(",")).unwrap();
            }
            result
        }

        /// Returns the full bootconfig properties expected without any verified boot.
        pub(crate) fn build_no_avb(self) -> Vec<u8> {
            let mut result = String::new();
            // GBL props should come first, the OS consumers use first-match.
            result.push_str(&self.build_string_gbl_props());
            result.push_str(&self.build_string_vendor_props());
            result.push_str(&self.build_string_dtb_props());
            result.push_str(&self.extra);
            make_bootconfig(result)
        }

        /// Returns the full bootconfig properties expected including verified boot.
        pub(crate) fn build(self) -> Vec<u8> {
            let mut result = String::new();
            // GBL props should come first, the OS consumers use first-match.
            result.push_str(&self.build_string_gbl_props());
            result.push_str(&self.build_string_avb_props());
            result.push_str(&self.build_string_vendor_props());
            result.push_str(&self.build_string_dtb_props());
            result.push_str(&self.extra);
            make_bootconfig(result)
        }
    }

    // A helper for generating expected bootconfig.
    pub(crate) fn make_bootconfig(bootconfig: impl AsRef<str>) -> Vec<u8> {
        let bootconfig = bootconfig.as_ref();
        let mut buffer = vec![0u8; bootconfig.len() + BOOTCONFIG_TRAILER_SIZE];
        let mut res = BootConfigBuilder::new(&mut buffer).unwrap();
        write!(res, "{bootconfig}").unwrap();
        res.config_bytes().to_vec()
    }

    /// Helper for generating expected bootconfig after load and verification.
    ///
    /// # Args
    ///
    /// * `vbmeta`: The test file name for the target vbmeta data and the key it's signed with.
    /// * `unlocked`: True if unlocked mode.
    /// * `color`: The expected boot state color.
    /// * `slot`: The expected slot.
    /// * `vendor_config:` The expected vendor_boot config.
    /// * `fixup_config`: The expected fixup config by GblOps.
    fn make_expected_bootconfig(
        partitions: &[(String, String)],
        vbmeta: Option<(&str, TestVbmetaKey)>,
        unlocked: bool,
        color: BootStateColor,
        slot: char,
        vendor_config: &str,
        fixup_config: &str,
    ) -> Vec<u8> {
        let mut builder = ExpectedBootconfigBuilder::new()
            .color(color)
            .slot(slot)
            .vendor_bootconfig(vendor_config)
            .extra(fixup_config);

        let has_partition = |name: &str| {
            let target = format!("{name}_{slot}");
            partitions.iter().any(|(p, _)| p == &target)
        };

        // Find the first matching source in priority order
        let dtb_sources = ["dtb", "vendor_boot", "boot"];
        if let Some(&source) = dtb_sources.iter().find(|&&s| has_partition(s)) {
            builder = builder.dtb_idx(0).dtb_source(source);
        }
        if has_partition("dtbo") {
            builder = builder.dtbo_idx(&[0, 1]).dtbo_source(&["dtbo", "dtbo"]);
        }

        match vbmeta {
            Some((vbmeta_file, key)) => {
                let vbmeta_file = Path::new(vbmeta_file);
                let vbmeta_name = vbmeta_file.to_str().unwrap();
                let vbmeta_digest = vbmeta_file.with_extension("digest.txt");
                let vbmeta_digest = vbmeta_digest.to_str().unwrap();

                builder = builder
                    .vbmeta_size(read_test_data(vbmeta_name).len())
                    .digest(read_test_data_as_str(vbmeta_digest))
                    .public_key_digest(key)
                    .unlocked(unlocked);

                for (part, _) in partitions {
                    let slotless =
                        part.strip_suffix(&format!("_{slot}")).unwrap_or(part).to_string();
                    let digest = vbmeta_file.with_extension(format!("{slotless}.digest.txt"));
                    let digest = digest.to_str().unwrap();
                    if test_data_exists(digest) {
                        builder.partition_digests.insert(slotless, read_test_data_as_str(digest));
                    }
                }

                builder.build()
            }
            None => builder.build_no_avb(),
        }
    }

    /// Expected loaded images and FDT properties of `android_load_verify_fixup`.
    #[derive(Clone, Copy)]
    struct ExpectedImages<'a> {
        /// Expected loaded kernel.
        kernel: &'a [u8],
        /// Expected loaded ramdisk.
        ramdisk: &'a [u8],
        /// Expected fixed-up FDT properties.
        fdt_property: &'a [(&'a str, &'a CStr, Option<&'a [u8]>)],
    }

    /// Expected results of `android_load_verify_fixup`.
    #[derive(Clone, Copy)]
    struct ExpectedLoad<'a> {
        /// Expected loaded images and FDT properties.
        images: ExpectedImages<'a>,
        /// Expected fixed-up bootconfig.
        bootconfig: &'a [u8],
        /// Expected fixed-up bootargs.
        bootargs: &'a str,
    }

    /// Tests `android_load_verify_fixup` succeeds with the given setup.
    ///
    /// # Args
    ///
    /// * `slot`: Slot.
    /// * `partitions`: LoadPartition data for disk.
    /// * `specialized_partitions`: `SpecializedPartition`s to process.
    /// * `unlock`: Unlock state.
    /// * `rollback_idx`: Rollback index at location TEST_ROLLBACK_INDEX_LOCATION.
    /// * `expected`: Expected results.
    fn test_android_load_verify_fixup(
        slot: Slot,
        partitions: &[(String, String)],
        specialized_partitions: &[SpecializedPartition],
        unlock: bool,
        rollback_idx: u64,
        expected: ExpectedLoad,
    ) {
        let mut storage = FakeGblOpsStorage::default();
        let partitions = partitions.iter().map(|(l, r)| (CString::new(l.clone()).unwrap(), r));
        for (part, file) in partitions.filter(|(_, f)| !f.is_empty()) {
            storage.add_raw_device(&part, read_test_data(file));
        }
        let mut ops = FakeGblOps::new(&storage);
        ops.avb_device_status.is_unlocked = unlock;
        ops.avb_ops.rollbacks = HashMap::from([(TEST_ROLLBACK_INDEX_LOCATION, Ok(rollback_idx))]);
        let mut out_status = None;
        let mut handler = |status,
                           _: Option<&CStr>,
                           _: Option<Vec<AvbProperty<'_>>>,
                           partitions: Option<Vec<AvbPartition<'_>>>| {
            // Checks presence of each `specialized_partitions` that requested verification.
            //
            // This currently only looks for `Required` verification, `IfExists` is a bit tricky to
            // handle correctly because it depends on whether the partition exists and has a hash
            // descriptor in the vbmeta image.
            if let Some(partitions) = partitions {
                for specialized_part in specialized_partitions
                    .iter()
                    .filter(|p| p.verification == Some(Verification::Required))
                {
                    assert!(
                        partitions.iter().any(|p| p.name == specialized_part.name.as_cstr()),
                        "Requested partition: {:?} isn't reported by handle_verification_result",
                        specialized_part
                    );
                }
            }
            out_status = Some(status);
            Ok(())
        };
        ops.avb_handle_verification_result = Some(&mut handler);
        ops.avb_key_validation_status = Some(Ok(KeyValidationStatus::Valid));
        ops.avb_partition_attributes = Some(Ok(specialized_partitions.to_vec()));

        let mut buffers = TestBootBuffer::new();
        let boot_buffer = buffers.get();
        let ramdisk_addr = boot_buffer.ramdisk.as_ptr();
        let fdt_addr = boot_buffer.fdt.as_ptr();
        let kernel_addr = boot_buffer.kernel.as_ptr();
        let (ramdisk, fdt, kernel) =
            android_load_verify_fixup(&mut ops, Some(slot), false, boot_buffer).unwrap();
        assert_eq!(kernel.raw(), expected.images.kernel);
        check_ramdisk(ramdisk, expected.images.ramdisk, expected.bootconfig);
        assert_eq!(ramdisk.as_ptr(), ramdisk_addr);
        assert_eq!(fdt.as_ptr(), fdt_addr);
        assert_eq!(kernel.as_ptr(), kernel_addr);

        let fdt = Fdt::new(fdt).unwrap();
        // Padding reported by FW fixup is preserved.
        let header = fdt.header_ref().unwrap();
        assert_eq!(header.totalsize() - header.actual_size(), FakeGblOps::TEST_FDT_FIXUP_PADDING);
        // "linux,initrd-start/end" are updated.
        assert_eq!(
            fdt.get_property("/chosen", c"linux,initrd-start").unwrap(),
            (ramdisk.as_ptr() as usize).to_be_bytes(),
        );
        assert_eq!(
            fdt.get_property("/chosen", c"linux,initrd-end").unwrap(),
            (ramdisk.as_ptr() as usize + ramdisk.len()).to_be_bytes(),
        );

        // Commandlines are updated.
        assert_eq!(
            CStr::from_bytes_until_nul(fdt.get_property("/chosen", c"bootargs").unwrap()).unwrap(),
            CString::new(expected.bootargs).unwrap().as_c_str(),
        );

        assert_eq!(
            fdt.get_property("/chosen", RNG_SEED_PROP),
            Ok(&FakeGblOps::GBL_TEST_RANDOM_DATA[..RNG_SEED_SIZE_BYTES])
        );

        assert_eq!(
            fdt.get_property("/chosen", KASLR_SEED_PROP),
            Ok(&FakeGblOps::GBL_TEST_RANDOM_DATA[..KASLR_SEED_SIZE_BYTES])
        );

        // Fixup is applied.
        assert_eq!(
            fdt.get_property("/chosen", FakeGblOps::TEST_CUSTOM_FDT_FIXUP_PROP).unwrap(),
            FakeGblOps::GBL_TEST_FDT_FIXUP
        );

        // Bootconfig fixup should happen after DT fixup.
        assert_eq!(fdt.get_property("", c"fixup_bootconfig_calls").unwrap(), &[0]);

        // Other FDT properties are as expected.
        for (path, property, res) in expected.images.fdt_property {
            assert_eq!(
                fdt.get_property(path, property).ok(),
                res.clone(),
                "{path}:{property:?} value doesn't match"
            );
        }
    }

    /// Helper for testing that `android_load_verify_fixup` succeeds for the given partition setup
    /// in various locked/unlocked mode.
    fn test_android_load_verify_fixup_success(
        slot_name: char,
        partitions: &[(String, String)],
        vbmeta: &str,
        expected_images: ExpectedImages,
        expected_vendor_bootconfig: &str,
        expected_bootargs: &str,
        key: TestVbmetaKey,
    ) {
        let test_common = |unlock, color, rollback_idx, vbmeta: Option<&str>| {
            let mut partitions = partitions.to_vec();
            let has_dtbo = partitions.iter().any(|p| p.0 == format!("dtbo_{slot_name}"));
            if let Some(vbmeta) = vbmeta {
                partitions.push((format!("vbmeta_{slot_name}"), vbmeta.into()));
            }
            partitions.push((format!("fw_{slot_name}"), format!("android/fw_{slot_name}.img")));

            let expected_bootconfig = make_expected_bootconfig(
                &partitions,
                vbmeta.map(|v| (v, key)),
                unlock,
                color,
                slot_name,
                expected_vendor_bootconfig,
                FakeGblOps::GBL_TEST_BOOTCONFIG,
            );
            let mut expected_bootargs = String::from(expected_bootargs);
            // Appended via dtbo/bootargs_ext.
            if has_dtbo {
                expected_bootargs
                    .push_str(" top_level_overlay_bootargs_ext fragment_overlay_bootargs_ext");
            }
            // Appended via kernel command line and FDT fixups.
            expected_bootargs.push_str(&format!(
                " {} {}",
                FakeGblOps::GBL_TEST_CMDLINE_FIXUP,
                FakeGblOps::GBL_TEST_FDT_CMDLINE_FIXUP
            ));

            test_android_load_verify_fixup(
                slot(slot_name),
                &partitions,
                &[
                    SpecializedPartition {
                        name: PartitionName::try_from("fw").unwrap(),
                        verification: Some(Verification::Required),
                        ..Default::default()
                    },
                    // Add a set of specialized partitions that should be ignored by verification.
                    //
                    // Putting these in every test case that calls this function is a bit of
                    // overkill, it might be better to have separate focused tests, but setting up
                    // separate tests just for this would require more boilerplate than it's worth
                    // so just leave it here for now.
                    SpecializedPartition {
                        name: PartitionName::try_from("optional_and_not_present").unwrap(),
                        verification: Some(Verification::IfExists),
                        ..Default::default()
                    },
                    SpecializedPartition {
                        name: PartitionName::try_from("fdr").unwrap(),
                        fdr: Fdr::Yes,
                        ..Default::default()
                    },
                    SpecializedPartition {
                        name: PartitionName::try_from("critical").unwrap(),
                        critical: Critical::Yes,
                        ..Default::default()
                    },
                ],
                unlock,
                rollback_idx,
                ExpectedLoad {
                    images: expected_images,
                    bootconfig: &expected_bootconfig,
                    bootargs: &expected_bootargs,
                },
            );
        };

        // All the following variants should succeed for the same setup.

        // AVB verification passes in locked mode.
        println!("\n---sub test: AVB passes, locked mode---\n");
        test_common(false, BootStateColor::Green, 0, Some(vbmeta));
        // AVB verification passes in unlocked mode.
        println!("\n---sub test: AVB passes, unlocked mode---\n");
        test_common(true, BootStateColor::Orange, 0, Some(vbmeta));
        println!("\n---sub test: AVB failed, unlocked mode---\n");
        // Causes rollback protection failure. Tests that in unlocked mode, images will be loaded
        // as usual.
        test_common(true, BootStateColor::Orange, 3, Some(vbmeta));

        // No valid vbmeta partition when unlocked and dev flow.
        if cfg!(feature = "gbl_dev") {
            println!("\n---sub test: No-AVB, unlocked mode, dev flow---\n");
            test_common(true, BootStateColor::Orange, 0, None);
        }
    }

    const EXPECTED_V2_CMDLINE: &str = "existing_arg_1=existing_val_1 existing_arg_2=existing_val_2 cmd_key_1=cmd_val_1,cmd_key_2=cmd_val_2";

    /// Helper for testing `android_load_verify_fixup` for v2 boot image or lower.
    fn test_android_load_verify_fixup_v2_or_lower(
        ver: u8,
        slot: char,
        additional_parts: &[(&str, &str)],
        additional_expected_fdt_properties: &[(&str, &CStr, Option<&[u8]>)],
    ) {
        let vbmeta_file = format!("android/vbmeta_v{ver}_{slot}.img");
        let mut parts = vec![(format!("boot_{slot}"), format!("android/boot_v{ver}_{slot}.img"))];
        for (part, file) in additional_parts.iter().cloned() {
            parts.push((part.into(), file.into()));
        }
        test_android_load_verify_fixup_success(
            slot,
            &parts,
            &vbmeta_file,
            ExpectedImages {
                kernel: &read_test_data(format!("android/kernel_{slot}.img")),
                ramdisk: &read_test_data(format!("android/generic_ramdisk_{slot}.img")),
                fdt_property: additional_expected_fdt_properties,
            },
            "",
            EXPECTED_V2_CMDLINE,
            TestVbmetaKey::Rsa4096,
        )
    }

    #[test]
    fn test_android_load_verify_fixup_v0_slot_a() {
        // V0 image doesn't have built-in dtb. We need to provide from dtb partition.
        let parts = &[("dtb_a", "android/dtb_a.img")];
        test_android_load_verify_fixup_v2_or_lower(0, 'a', parts, EXPECTED_DTB_PROPS_A);
    }

    #[test]
    fn test_android_load_verify_fixup_v0_dtbo_slot_a() {
        let parts = &[("dtbo_a", "android/dtbo_a.img"), ("dtb_a", "android/dtb_a.img")];
        let fdt_prop = [EXPECTED_DTB_PROPS_A, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v2_or_lower(0, 'a', parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v0_slot_b() {
        let parts = &[("dtb_b", "android/dtb_b.img")];
        test_android_load_verify_fixup_v2_or_lower(0, 'b', parts, EXPECTED_DTB_PROPS_B);
    }

    #[test]
    fn test_android_load_verify_fixup_v0_dtbo_slot_b() {
        let parts = &[("dtbo_b", "android/dtbo_b.img"), ("dtb_b", "android/dtb_b.img")];
        let fdt_prop = [EXPECTED_DTB_PROPS_B, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v2_or_lower(0, 'b', parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v1_slot_a() {
        // V1 image doesn't have built-in dtb. We need to provide from dtb partition.
        let parts = &[("dtb_a", "android/dtb_a.img")];
        test_android_load_verify_fixup_v2_or_lower(1, 'a', parts, EXPECTED_DTB_PROPS_A);
    }

    #[test]
    fn test_android_load_verify_fixup_v1_dtbo_slot_a() {
        let parts = &[("dtbo_a", "android/dtbo_a.img"), ("dtb_a", "android/dtb_a.img")];
        let fdt_prop = [EXPECTED_DTB_PROPS_A, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v2_or_lower(1, 'a', parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v1_slot_b() {
        let parts = &[("dtb_b", "android/dtb_b.img")];
        test_android_load_verify_fixup_v2_or_lower(1, 'b', parts, EXPECTED_DTB_PROPS_B);
    }

    #[test]
    fn test_android_load_verify_fixup_v1_dtbo_slot_b() {
        let parts = &[("dtbo_b", "android/dtbo_b.img"), ("dtb_b", "android/dtb_b.img")];
        let fdt_prop = [EXPECTED_DTB_PROPS_B, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v2_or_lower(1, 'b', parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v2_slot_a() {
        // V2 image has built-in dtb. We don't need to provide custom device tree.
        test_android_load_verify_fixup_v2_or_lower(2, 'a', &[], EXPECTED_FDT_PROPS);
    }

    #[test]
    fn test_android_load_verify_fixup_v2_dtbo_slot_a() {
        let parts = &[("dtbo_a", "android/dtbo_a.img")];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v2_or_lower(2, 'a', parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v2_slot_b() {
        test_android_load_verify_fixup_v2_or_lower(2, 'b', &[], EXPECTED_FDT_PROPS);
    }

    #[test]
    fn test_android_load_verify_fixup_v2_dtbo_slot_b() {
        let parts = &[("dtbo_b", "android/dtbo_b.img")];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v2_or_lower(2, 'b', parts, &fdt_prop);
    }

    /// Returns the expected ramdisk for a slotted v3/v4 image in this test module.
    fn expected_v3_v4_ramdisk(slot: char) -> Vec<u8> {
        [
            read_test_data(format!("android/vendor_ramdisk_{slot}.img")),
            read_test_data(format!("android/generic_ramdisk_{slot}.img")),
        ]
        .concat()
    }

    const EXPECTED_V3_V4_CMDLINE: &str = "existing_arg_1=existing_val_1 existing_arg_2=existing_val_2 cmd_key_1=cmd_val_1,cmd_key_2=cmd_val_2 cmd_vendor_key_1=cmd_vendor_val_1,cmd_vendor_key_2=cmd_vendor_val_2";

    /// Common helper for testing `android_load_verify_fixup` for v3/v4 boot image.
    fn test_android_load_verify_fixup_v3_or_v4(
        slot: char,
        partitions: &[(String, String)],
        vbmeta_file: &str,
        expected_vendor_bootconfig: &str,
        additional_expected_fdt_properties: &[(&str, &CStr, Option<&[u8]>)],
        key: TestVbmetaKey,
    ) {
        test_android_load_verify_fixup_success(
            slot,
            partitions,
            vbmeta_file,
            ExpectedImages {
                kernel: &read_test_data(format!("android/kernel_{slot}.img")),
                ramdisk: &expected_v3_v4_ramdisk(slot),
                fdt_property: additional_expected_fdt_properties,
            },
            expected_vendor_bootconfig,
            EXPECTED_V3_V4_CMDLINE,
            key,
        )
    }

    /// Helper for testing `android_load_verify_fixup` for v3/v4 boot image without init_boot.
    fn test_android_load_verify_fixup_v3_or_v4_no_init_boot(
        boot_ver: u32,
        vendor_ver: u32,
        slot: char,
        expected_vendor_bootconfig: &str,
        additional_parts: &[(String, String)],
        additional_expected_fdt_properties: &[(&str, &CStr, Option<&[u8]>)],
    ) {
        let vbmeta = format!("android/vbmeta_v{boot_ver}_v{vendor_ver}_{slot}.img");
        let mut parts = vec![
            (format!("boot_{slot}"), format!("android/boot_v{boot_ver}_{slot}.img")),
            (
                format!("vendor_boot_{slot}"),
                format!("android/vendor_boot_v{vendor_ver}_{slot}.img"),
            ),
        ];
        parts.extend_from_slice(additional_parts);
        test_android_load_verify_fixup_v3_or_v4(
            slot,
            &parts,
            &vbmeta,
            expected_vendor_bootconfig,
            additional_expected_fdt_properties,
            TestVbmetaKey::Rsa4096,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_no_init_boot_slot_a() {
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            3,
            3,
            'a',
            "",
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_no_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(3, 3, 'a', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_no_init_boot_slot_b() {
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            3,
            3,
            'b',
            "",
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_no_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(3, 3, 'b', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_no_init_boot_slot_a() {
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            4,
            3,
            'a',
            "",
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_no_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(4, 3, 'a', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_no_init_boot_slot_b() {
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            4,
            3,
            'b',
            "",
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_no_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(4, 3, 'b', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_no_init_boot_slot_a() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            3,
            4,
            'a',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_no_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(3, 4, 'a', config, parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_no_init_boot_slot_b() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            3,
            4,
            'b',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_no_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(3, 4, 'b', config, parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_no_init_boot_slot_a() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            4,
            4,
            'a',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_no_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(4, 4, 'a', config, parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_no_init_boot_slot_b() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(
            4,
            4,
            'b',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_no_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_no_init_boot(4, 4, 'b', config, parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_pqc_mldsa65_slot_a() {
        test_android_load_verify_fixup_v3_or_v4(
            'a',
            &[
                (String::from("boot_a"), String::from("android/boot_v4_a.img")),
                (String::from("vendor_boot_a"), String::from("android/vendor_boot_v4_a.img")),
            ],
            "android/vbmeta_v4_v4_mldsa65_a.img",
            TEST_VENDOR_BOOTCONFIG,
            EXPECTED_FDT_PROPS,
            TestVbmetaKey::Mldsa65,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_pqc_mldsa87_slot_a() {
        test_android_load_verify_fixup_v3_or_v4(
            'a',
            &[
                (String::from("boot_a"), String::from("android/boot_v4_a.img")),
                (String::from("vendor_boot_a"), String::from("android/vendor_boot_v4_a.img")),
            ],
            "android/vbmeta_v4_v4_mldsa87_a.img",
            TEST_VENDOR_BOOTCONFIG,
            EXPECTED_FDT_PROPS,
            TestVbmetaKey::Mldsa87,
        );
    }

    /// Helper for testing `android_load_verify_fixup` with dttable vendor_boot
    fn test_android_load_verify_fixup_v4_vendor_boot_dttable(
        slot: char,
        expected_vendor_bootconfig: &str,
        additional_parts: &[(String, String)],
        additional_expected_fdt_properties: &[(&str, &CStr, Option<&[u8]>)],
    ) {
        let vbmeta = format!("android/vbmeta_v4_dttable_{slot}.img");
        let mut parts = vec![
            (format!("boot_{slot}"), format!("android/boot_v4_{slot}.img")),
            (format!("vendor_boot_{slot}"), format!("android/vendor_boot_v4_dttable_{slot}.img")),
        ];
        parts.extend_from_slice(additional_parts);
        test_android_load_verify_fixup_v3_or_v4(
            slot,
            &parts,
            &vbmeta,
            expected_vendor_bootconfig,
            additional_expected_fdt_properties,
            TestVbmetaKey::Rsa4096,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_no_init_boot_slot_dttable_vendor_boot_a() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v4_vendor_boot_dttable('a', config, &[], EXPECTED_FDT_PROPS);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_no_init_boot_slot_dttable_vendor_boot_b() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v4_vendor_boot_dttable('b', config, &[], EXPECTED_FDT_PROPS);
    }

    /// Helper for testing `android_load_verify_fixup` for v3/v4 boot image with init_boot.
    fn test_android_load_verify_fixup_v3_or_v4_init_boot(
        boot_ver: u32,
        vendor_ver: u32,
        slot: char,
        expected_vendor_bootconfig: &str,
        additional_parts: &[(String, String)],
        additional_expected_fdt_properties: &[(&str, &CStr, Option<&[u8]>)],
    ) {
        let vbmeta = format!("android/vbmeta_v{boot_ver}_v{vendor_ver}_init_boot_{slot}.img");
        let mut parts = vec![
            (format!("boot_{slot}"), format!("android/boot_no_ramdisk_v{boot_ver}_{slot}.img")),
            (
                format!("vendor_boot_{slot}"),
                format!("android/vendor_boot_v{vendor_ver}_{slot}.img"),
            ),
            (format!("init_boot_{slot}"), format!("android/init_boot_{slot}.img")),
        ];
        parts.extend_from_slice(additional_parts);
        test_android_load_verify_fixup_v3_or_v4(
            slot,
            &parts,
            &vbmeta,
            expected_vendor_bootconfig,
            additional_expected_fdt_properties,
            TestVbmetaKey::Rsa4096,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_init_boot_slot_a() {
        test_android_load_verify_fixup_v3_or_v4_init_boot(3, 3, 'a', "", &[], EXPECTED_FDT_PROPS);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(3, 3, 'a', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_init_boot_slot_b() {
        test_android_load_verify_fixup_v3_or_v4_init_boot(3, 3, 'b', "", &[], EXPECTED_FDT_PROPS);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v3_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(3, 3, 'b', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_init_boot_slot_a() {
        test_android_load_verify_fixup_v3_or_v4_init_boot(4, 3, 'a', "", &[], EXPECTED_FDT_PROPS);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(4, 3, 'a', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_init_boot_slot_b() {
        test_android_load_verify_fixup_v3_or_v4_init_boot(4, 3, 'b', "", &[], EXPECTED_FDT_PROPS);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v3_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(4, 3, 'b', "", parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_init_boot_slot_a() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_init_boot(
            3,
            4,
            'a',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(3, 4, 'a', config, parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_init_boot_slot_b() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_init_boot(
            3,
            4,
            'b',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v3_v4_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(3, 4, 'b', config, parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_init_boot_slot_a() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_init_boot(
            4,
            4,
            'a',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_init_boot_dtbo_slot_a() {
        let parts = &[("dtbo_a".into(), "android/dtbo_a.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_A].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(4, 4, 'a', config, parts, &fdt_prop);
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_init_boot_slot_b() {
        let config = TEST_VENDOR_BOOTCONFIG;
        test_android_load_verify_fixup_v3_or_v4_init_boot(
            4,
            4,
            'b',
            config,
            &[],
            EXPECTED_FDT_PROPS,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_v4_v4_init_boot_dtbo_slot_b() {
        let parts = &[("dtbo_b".into(), "android/dtbo_b.img".into())];
        let config = TEST_VENDOR_BOOTCONFIG;
        let fdt_prop = [EXPECTED_FDT_PROPS, EXPECTED_DTBO_PROPS_B].concat();
        test_android_load_verify_fixup_v3_or_v4_init_boot(4, 4, 'b', config, parts, &fdt_prop);
    }

    /// Helper for testing v4 boot image with different kernel compression.
    fn test_android_load_verify_boot_v4_compression_slot(compression: &str) {
        let vbmeta = format!("android/vbmeta_v4_{compression}_a.img");
        let parts = vec![
            ("boot_a".to_string(), format!("android/boot_v4_{compression}_a.img")),
            ("vendor_boot_a".to_string(), "android/vendor_boot_v4_a.img".to_string()),
            ("vbmeta_a".to_string(), vbmeta.clone()),
        ];
        test_android_load_verify_fixup(
            slot('a'),
            &parts,
            &[],
            false,
            0,
            ExpectedLoad {
                images: ExpectedImages {
                    kernel: &read_test_data(format!(
                        "android/gki_boot_{compression}_kernel_uncompressed"
                    )),
                    ramdisk: &expected_v3_v4_ramdisk('a'),
                    fdt_property: &[],
                },
                bootconfig: &make_expected_bootconfig(
                    &parts,
                    Some((&vbmeta, TestVbmetaKey::Rsa4096)),
                    false,
                    BootStateColor::Green,
                    'a',
                    TEST_VENDOR_BOOTCONFIG,
                    FakeGblOps::GBL_TEST_BOOTCONFIG,
                ),
                bootargs: &format!(
                    "{EXPECTED_V3_V4_CMDLINE} {} {}",
                    FakeGblOps::GBL_TEST_CMDLINE_FIXUP,
                    FakeGblOps::GBL_TEST_FDT_CMDLINE_FIXUP
                ),
            },
        )
    }

    #[test]
    fn test_android_load_verify_gzip_boot_v4_vendor_v4_slot_a() {
        test_android_load_verify_boot_v4_compression_slot("gz")
    }

    #[test]
    fn test_android_load_verify_lz4_boot_v4_vendor_v4_slot_a() {
        test_android_load_verify_boot_v4_compression_slot("lz4")
    }

    fn test_android_load_verify_fixup_fails_if_vbmeta_missing_partitions(unlocked: bool) {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_no_ramdisk_v4_a.img"));
        storage.add_raw_device(c"vendor_boot_a", read_test_data("android/vendor_boot_v4_a.img"));
        storage.add_raw_device(c"init_boot_a", read_test_data("android/init_boot_a.img"));
        // vbmeta_noop.img has no partition descriptors. Thus nothing should be loaded by avb.
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_noop.img"));
        let mut ops = FakeGblOps::new(&storage);
        ops.avb_device_status.is_unlocked = unlocked;
        ops.avb_ops.rollbacks = HashMap::from([(TEST_ROLLBACK_INDEX_LOCATION, Ok(0))]);
        let mut out_status = None;
        let mut handler = |status,
                           _: Option<&CStr>,
                           _: Option<Vec<AvbProperty<'_>>>,
                           _: Option<Vec<AvbPartition<'_>>>| {
            out_status = Some(status);
            Ok(())
        };
        ops.avb_handle_verification_result = Some(&mut handler);
        ops.avb_key_validation_status = Some(Ok(KeyValidationStatus::Valid));
        let mut buffers = TestBootBuffer::new();
        assert!(android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).is_err());
    }

    #[test]
    fn test_android_load_verify_fixup_fails_if_vbmeta_missing_partitions_unlocked() {
        test_android_load_verify_fixup_fails_if_vbmeta_missing_partitions(true)
    }

    #[test]
    fn test_android_load_verify_fixup_fails_if_vbmeta_missing_partitions_locked() {
        test_android_load_verify_fixup_fails_if_vbmeta_missing_partitions(false)
    }

    #[test]
    fn test_android_load_verify_fixup_with_vendor_kernel_boot() {
        let parts = vec![
            ("boot_a".into(), "android/boot_no_ramdisk_v4_a.img".into()),
            ("vendor_kernel_boot_a".into(), "android/vendor_kernel_boot_a.img".into()),
            ("vendor_boot_a".into(), "android/vendor_boot_v4_a.img".into()),
            ("init_boot_a".into(), "android/init_boot_a.img".into()),
        ];
        test_android_load_verify_fixup_success(
            'a',
            &parts,
            "android/vbmeta_v4_v4_init_boot_a.img",
            ExpectedImages {
                kernel: &read_test_data("android/kernel_a.img"),
                ramdisk: &[
                    read_test_data("android/vendor_ramdisk_a.img"),
                    read_test_data("android/vendor_kernel_a.img"),
                    read_test_data("android/generic_ramdisk_a.img"),
                ]
                .concat(),
                fdt_property: &[("/chosen", c"vendor_kernel", Some(b"1\0"))],
            },
            TEST_VENDOR_BOOTCONFIG,
            EXPECTED_V3_V4_CMDLINE,
            TestVbmetaKey::Rsa4096,
        );
    }

    #[test]
    fn test_android_load_verify_fixup_with_partition_buffers() {
        let mut storage = FakeGblOpsStorage::default();
        // Zeroes only. Will be provided via preloaded buffer.
        storage.add_raw_device(c"boot_a", vec![0; 1024]);
        // Zeroes only. Will be provided via preloaded buffer.
        storage.add_raw_device(c"vendor_kernel_boot_a", vec![0; 1024]);
        storage.add_raw_device(c"vendor_boot_a", read_test_data("android/vendor_boot_v4_a.img"));
        storage.add_raw_device(c"init_boot_a", read_test_data("android/init_boot_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v4_v4_init_boot_a.img"));

        let image_buffers: Vec<(LoadPartition, RefCell<Vec<u8>>, bool)> = vec![
            // Preloaded.
            (LoadPartition::Boot, read_test_data("android/boot_no_ramdisk_v4_a.img").into(), true),
            (
                LoadPartition::VendorKernelBoot,
                read_test_data("android/vendor_kernel_boot_a.img").into(),
                true,
            ),
            // Designated load
            (
                LoadPartition::VendorBoot,
                vec![0u8; read_test_data("android/vendor_boot_v4_a.img").len()].into(),
                false,
            ),
            (
                LoadPartition::InitBoot,
                vec![0u8; read_test_data("android/init_boot_a.img").len()].into(),
                false,
            ),
        ];
        let vendor_boot_addr = image_buffers[2].1.borrow_mut().as_ptr_range();
        let init_boot_addr = image_buffers[3].1.borrow_mut().as_ptr_range();

        let queried = RefCell::new(vec![]);
        let get_partition_buffer_handler = |img: LoadPartition| {
            let (_, buf, pre) = image_buffers.iter().find(|v| v.0 == img).ok_or(Error::NotFound)?;
            queried.borrow_mut().push(img.name().to_string());
            match pre {
                true => Ok(PartitionBuffer::Preloaded(into_refmut_bytes(buf.borrow_mut()))),
                _ => Ok(PartitionBuffer::Designated(into_refmut_bytes(buf.borrow_mut()))),
            }
        };

        let mut sync_partition_called = false;
        const TEST_FDT_FIXUP: &str = "fixup-by-sync-partition-buffer";
        // Not newline-terminated: `finalize_bootconfig` must add the newline itself.
        const TEST_BOOTCONFIG_FIXUP: &str = "fixup-by-sync-partition-buffer=1";
        const TEST_CMDLINE_FIXUP: &str = "fixup-by-sync-partition-buffer=1";
        let mut sync_partition_buffer_handler = |ops: &mut FakeGblOps, sync_preloaded: bool| {
            assert!(!sync_preloaded);
            assert!(
                image_buffers.iter().all(|v| v.1.try_borrow_mut().is_ok()),
                "GBL must release all partition buffers before calling sync_partition_buffer()"
            );
            // Checks that this is called after images are loaded.
            // Designated buffers are loaded with the correct image.
            assert_eq!(
                *image_buffers[2].1.borrow_mut(),
                read_test_data("android/vendor_boot_v4_a.img")
            );
            assert_eq!(vendor_boot_addr, image_buffers[2].1.borrow_mut().as_ptr_range());
            assert_eq!(*image_buffers[3].1.borrow_mut(), read_test_data("android/init_boot_a.img"));
            assert_eq!(init_boot_addr, image_buffers[3].1.borrow_mut().as_ptr_range());

            // Override test custom FDT/bootconfig/command line fixup. Checks that this is called
            // before final FDT/bootconfig/command line fixup.
            ops.test_custom_fdt_fixup = Some(TEST_FDT_FIXUP.into());
            ops.test_custom_bootconfig_fixup = Some(TEST_BOOTCONFIG_FIXUP.into());
            ops.test_custom_cmdline_fixup = Some(TEST_CMDLINE_FIXUP.into());

            sync_partition_called = true;
            Ok(())
        };

        let mut ops = default_test_gbl_ops(&storage);
        let device_status = ops.avb_device_status.0.clone();
        let mut queried_before_avb = None;
        let mut avb_read_device_status_handler = || {
            queried_before_avb.get_or_insert_with(|| queried.borrow().clone());
            device_status.clone()
        };
        ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        ops.avb_read_device_status_handler = Some(&mut avb_read_device_status_handler);
        ops.sync_partition_buffer_handler = Some(&mut sync_partition_buffer_handler);

        let mut buffers = TestBootBuffer::new();
        let (ramdisk, fdt, kernel) =
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).unwrap();

        let expected_bootconfig = make_expected_bootconfig(
            &[
                ("boot_a".into(), "android/boot_no_ramdisk_v4_a.img".into()),
                ("vendor_kernel_boot_a".into(), "android/vendor_kernel_boot_a.img".into()),
                ("vendor_boot_a".into(), "android/vendor_boot_v4_a.img".into()),
                ("init_boot_a".into(), "android/init_boot_a.img".into()),
            ],
            Some(("android/vbmeta_v4_v4_init_boot_a.img", TestVbmetaKey::Rsa4096)),
            false,
            BootStateColor::Green,
            'a',
            TEST_VENDOR_BOOTCONFIG,
            &format!("{TEST_BOOTCONFIG_FIXUP}\n"),
        );
        let expected_ramdisk = &[
            read_test_data("android/vendor_ramdisk_a.img"),
            read_test_data("android/vendor_kernel_a.img"),
            read_test_data("android/generic_ramdisk_a.img"),
        ]
        .concat();
        check_ramdisk(ramdisk, expected_ramdisk, &expected_bootconfig);
        assert_eq!(kernel.raw(), read_test_data("android/kernel_a.img"));

        // sync_partition_buffer is called and can affect fixup.
        let fdt = Fdt::new(fdt).unwrap();
        assert_eq!(
            fdt.get_property("/chosen", FakeGblOps::TEST_CUSTOM_FDT_FIXUP_PROP),
            Ok(TEST_FDT_FIXUP.as_bytes())
        );
        assert!(CStr::from_bytes_until_nul(fdt.get_property("/chosen", c"bootargs").unwrap())
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(&format!(
                " {TEST_CMDLINE_FIXUP} {}",
                FakeGblOps::GBL_TEST_FDT_CMDLINE_FIXUP
            )));
        assert!(sync_partition_called);
        assert_eq!(
            queried_before_avb,
            Some(vec![]),
            "partition buffers must not be queried before AVB starts"
        );
        assert_eq!(
            *queried.borrow(),
            ["boot", "init_boot", "vendor_boot", "vendor_kernel_boot"],
            "partition buffers must be queried in vbmeta descriptor order"
        );
    }

    #[test]
    fn test_android_load_verify_fixup_partition_buffer_error() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        let get_partition_buffer_handler = |img: LoadPartition| match img {
            LoadPartition::Boot => Err(Error::DeviceError),
            _ => Err(Error::NotFound),
        };
        let mut ops = default_test_gbl_ops(&storage);
        ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        let mut buffers = TestBootBuffer::new();
        assert_eq!(
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).err(),
            Some(avb::SlotVerifyError::Io.into())
        );
    }

    #[test]
    fn test_android_load_verify_fixup_unlocked_partition_buffer_size() {
        let mut storage = FakeGblOpsStorage::default();
        let boot = read_test_data("android/boot_v2_a.img");
        // Zeroes only and larger than the preloaded buffer.
        storage.add_raw_device(c"boot_a", vec![0; boot.len() + 4096]);
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        let buf = RefCell::new(boot);
        let get_partition_buffer_handler = |img: LoadPartition| match img {
            LoadPartition::Boot => {
                Ok(PartitionBuffer::Preloaded(into_refmut_bytes(buf.borrow_mut())))
            }
            _ => Err(Error::NotFound),
        };
        let mut ops = default_test_gbl_ops(&storage);
        ops.avb_device_status.is_unlocked = true;
        ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        let mut buffers = TestBootBuffer::new();
        let (_, _, kernel) =
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).unwrap();
        assert_eq!(kernel.raw(), read_test_data("android/kernel_a.img"));
    }

    #[test]
    #[cfg(feature = "gbl_dev")]
    fn test_android_load_verify_fixup_partition_buffer_fake_avb() {
        let mut storage = FakeGblOpsStorage::default();
        // Zeroes only. Will be provided via preloaded buffer.
        storage.add_raw_device(c"boot_a", vec![0; 1024]);
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        let buf = RefCell::new(read_test_data("android/boot_v2_a.img"));
        // Fails if the buffer returned for the failed verification is still in use.
        let get_partition_buffer_handler = |img: LoadPartition| match img {
            LoadPartition::Boot => {
                let buf = buf.try_borrow_mut().or(Err(Error::NotReady))?;
                Ok(PartitionBuffer::Preloaded(into_refmut_bytes(buf)))
            }
            _ => Err(Error::NotFound),
        };
        // Fails the verification after libavb has loaded the partitions.
        let mut handler =
            |_,
             _: Option<&CStr>,
             _: Option<Vec<AvbProperty<'_>>>,
             _: Option<Vec<AvbPartition<'_>>>| Err(avb::IoError::Io);
        let mut ops = default_test_gbl_ops(&storage);
        ops.avb_device_status.is_unlocked = true;
        ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        ops.avb_handle_verification_result = Some(&mut handler);
        let mut buffers = TestBootBuffer::new();
        let (_, _, kernel) =
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).unwrap();
        assert_eq!(kernel.raw(), read_test_data("android/kernel_a.img"));
    }

    /// Helper for checking V2 image loaded from slot A and in normal mode.
    pub(crate) fn checks_loaded_v2_slot_a_normal_mode(ramdisk: &[u8], kernel: &[u8]) {
        let expected_bootconfig = ExpectedBootconfigBuilder::new()
            .vbmeta_size(read_test_data("android/vbmeta_v2_a.img").len())
            .digest(read_test_data_as_str("android/vbmeta_v2_a.digest.txt"))
            .partition_digest("boot", read_test_data_as_str("android/vbmeta_v2_a.boot.digest.txt"))
            .public_key_digest(TestVbmetaKey::Rsa4096)
            .slot('a')
            .dtb_idx(0)
            .dtb_source("boot")
            .extra(FakeGblOps::GBL_TEST_BOOTCONFIG)
            .build();
        check_ramdisk(
            ramdisk,
            &read_test_data("android/generic_ramdisk_a.img"),
            &expected_bootconfig,
        );
        assert_eq!(kernel, read_test_data("android/kernel_a.img"));
    }

    /// Helper for checking V2 image loaded in slotless and normal mode.
    pub(crate) fn checks_loaded_v2_slotless_normal_mode(ramdisk: &[u8], kernel: &[u8]) {
        let expected_bootconfig = ExpectedBootconfigBuilder::new()
            .vbmeta_size(read_test_data("android/vbmeta_v2_a.img").len())
            .digest(read_test_data_as_str("android/vbmeta_v2_a.digest.txt"))
            .partition_digest("boot", read_test_data_as_str("android/vbmeta_v2_a.boot.digest.txt"))
            .public_key_digest(TestVbmetaKey::Rsa4096)
            .dtb_idx(0)
            .dtb_source("boot")
            .extra(FakeGblOps::GBL_TEST_BOOTCONFIG)
            .build();
        check_ramdisk(
            ramdisk,
            &read_test_data("android/generic_ramdisk_a.img"),
            &expected_bootconfig,
        );
        assert_eq!(kernel, read_test_data("android/kernel_a.img"));
    }

    /// Helper for checking V2 image loaded from slot A and in unlocked mode.
    pub(crate) fn checks_loaded_v2_slot_a_unlocked_mode(ramdisk: &[u8], kernel: &[u8]) {
        let expected_bootconfig = ExpectedBootconfigBuilder::new()
            .vbmeta_size(read_test_data("android/vbmeta_v2_a.img").len())
            .digest(read_test_data_as_str("android/vbmeta_v2_a.digest.txt"))
            .partition_digest("boot", read_test_data_as_str("android/vbmeta_v2_a.boot.digest.txt"))
            .public_key_digest(TestVbmetaKey::Rsa4096)
            .slot('a')
            .dtb_idx(0)
            .dtb_source("boot")
            .unlocked(true)
            .color(BootStateColor::Orange)
            .extra(FakeGblOps::GBL_TEST_BOOTCONFIG)
            .build();
        check_ramdisk(
            ramdisk,
            &read_test_data("android/generic_ramdisk_a.img"),
            &expected_bootconfig,
        );
        assert_eq!(kernel, read_test_data("android/kernel_a.img"));
    }

    /// Helper for checking V2 image loaded from slot A and in recovery mode.
    fn checks_loaded_v2_slot_a_recovery_mode(ramdisk: &[u8], kernel: &[u8]) {
        let expected_bootconfig = ExpectedBootconfigBuilder::new()
            .vbmeta_size(read_test_data("android/vbmeta_v2_a.img").len())
            .digest(read_test_data_as_str("android/vbmeta_v2_a.digest.txt"))
            .partition_digest("boot", read_test_data_as_str("android/vbmeta_v2_a.boot.digest.txt"))
            .public_key_digest(TestVbmetaKey::Rsa4096)
            .force_normal_boot(false)
            .slot('a')
            .dtb_idx(0)
            .dtb_source("boot")
            .extra(FakeGblOps::GBL_TEST_BOOTCONFIG)
            .build();
        check_ramdisk(
            ramdisk,
            &read_test_data("android/generic_ramdisk_a.img"),
            &expected_bootconfig,
        );
        assert_eq!(kernel, read_test_data("android/kernel_a.img"));
    }

    /// Helper for getting default FakeGblOps for tests.
    pub(crate) fn default_test_gbl_ops<'p>(storage: &FakeGblOpsStorage) -> FakeGblOps<'_, 'p> {
        let mut ops = FakeGblOps::new(storage);
        ops.avb_ops.rollbacks = HashMap::from([(TEST_ROLLBACK_INDEX_LOCATION, Ok(0))]);
        ops.avb_key_validation_status = Some(Ok(KeyValidationStatus::Valid));
        ops
    }

    #[test]
    fn test_android_load_verify_fixup_recovery_mode() {
        // Recovery mode is specified by the absence of bootconfig arg
        // "androidboot.force_normal_boot=1\n" and therefore independent of image versions. We can
        // pick any image version for test. Use v2 for simplicity.
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));

        let mut ops = default_test_gbl_ops(&storage);
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel) =
            android_load_verify_fixup(&mut ops, Some(slot('a')), true, buffers.get()).unwrap();
        checks_loaded_v2_slot_a_recovery_mode(ramdisk, kernel.raw())
    }

    #[test]
    fn test_android_load_verify_fixup_fdt_buffer_too_small() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));

        let mut ops = default_test_gbl_ops(&storage);
        let mut buffers = TestBootBuffer::new();
        let boot_buffer = BootBuffer { fdt: &mut [0; 1], ..buffers.get() };
        assert_eq!(
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, boot_buffer).err(),
            Some(Error::Other(Some("FDT_ERR_NOSPACE")).into())
        );
    }

    #[test]
    fn test_android_load_verify_fixup_ramdisk_buffer_too_small_for_bootconfig() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));

        let mut ops = default_test_gbl_ops(&storage);
        let mut buffers = TestBootBuffer::new();
        // Fits the ramdisk but not the bootconfig.
        let mut ramdisk = vec![0u8; read_test_data("android/generic_ramdisk_a.img").len()];
        let boot_buffer = BootBuffer { ramdisk: &mut ramdisk, ..buffers.get() };
        assert_eq!(
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, boot_buffer).err(),
            Some(Error::BufferTooSmall(Some(BOOTCONFIG_TRAILER_SIZE)).into())
        );
    }

    const TEST_PVMFW_FILL_VALUE: u8 = 0xAB;
    const TEST_PVMFW_FILL_COUNT: usize = 0xC00;

    #[test]
    fn test_android_load_verify_fixup_pvmfw_load() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        // We are just interested in pvmfw load behavior. Don't care about avb verification.
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_disabled.img"));
        let (pvmfw_part, min_exp_size) =
            dummy_pvmfw_partition(TEST_PVMFW_FILL_VALUE, TEST_PVMFW_FILL_COUNT);
        storage.add_raw_device(c"pvmfw_a", pvmfw_part);

        let pvmfw_data = RefCell::new(AlignedBuffer::new(KiB!(32), PVMFW_DATA_ALIGNMENT));
        let expected_addr = pvmfw_data.borrow().as_ptr() as usize;
        let get_boot_buffer_handler = |ty: BootBufferType| {
            assert_eq!(ty, BootBufferType::PvmfwData);
            Ok(into_refmut_bytes(pvmfw_data.borrow_mut()))
        };

        let mut ops = default_test_gbl_ops(&storage);
        // Rollback required by `vbmeta_disabled.img`.
        ops.avb_ops.rollbacks = HashMap::from([(0, Ok(0))]);
        ops.avf_is_supported = true;
        ops.avb_device_status.is_unlocked = true;
        ops.avf_vendor_dice_handover = Some(&DUMMY_VENDOR_HANDOVER[..]);
        ops.get_boot_buffer_handler = Some(&get_boot_buffer_handler);
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, fdt, _) =
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).unwrap();

        let bootconfig = extract_bootconfig(ramdisk).unwrap();
        bootconfig.find(&format!("{PROTECTED_PROP}=1")).unwrap();
        bootconfig.find(&format!("{UNPROTECTED_PROP}=1")).unwrap();

        let fdt = Fdt::new(fdt).unwrap();
        assert_eq!(
            fdt.get_property("/reserved-memory/pkvm_guest_firmware", std_props::COMPATIBLE)
                .unwrap(),
            b"linux,pkvm-guest-firmware-memory\0",
        );
        assert_eq!(
            fdt.get_property("/reserved-memory/pkvm_guest_firmware", std_props::NO_MAP).unwrap(),
            &[]
        );
        let reg_prop =
            fdt.get_property("/reserved-memory/pkvm_guest_firmware", std_props::REG).unwrap();
        let pvmfw_addr = usize::from_be_bytes(reg_prop[..8].try_into().unwrap());
        assert_eq!(pvmfw_addr, expected_addr);

        let mut length_bytes = reg_prop[8..].to_vec();
        // The length field is sometimes less than 8 bytes. Converts to little endian and resizes
        // to 8 bytes.
        length_bytes.reverse();
        length_bytes.resize(8, 0);
        assert!(usize::from_le_bytes(length_bytes.try_into().unwrap()) >= min_exp_size);

        let pvmfw_data = pvmfw_data.borrow();
        assert!(pvmfw_data[..TEST_PVMFW_FILL_COUNT].iter().all(|&b| b == TEST_PVMFW_FILL_VALUE));
    }

    /// Runs `android_load_verify_fixup()` and checks that it doesn't request the pvmfw buffer.
    fn check_android_load_verify_fixup_no_pvmfw_buffer(avf_is_supported: bool, has_pvmfw: bool) {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_disabled.img"));
        if has_pvmfw {
            let (pvmfw_part, _) =
                dummy_pvmfw_partition(TEST_PVMFW_FILL_VALUE, TEST_PVMFW_FILL_COUNT);
            storage.add_raw_device(c"pvmfw_a", pvmfw_part);
        }

        let get_boot_buffer_handler =
            |ty: BootBufferType| panic!("Unexpected request for the {ty:?} buffer");

        let mut ops = default_test_gbl_ops(&storage);
        // Rollback required by `vbmeta_disabled.img`.
        ops.avb_ops.rollbacks = HashMap::from([(0, Ok(0))]);
        ops.avf_is_supported = avf_is_supported;
        ops.avb_device_status.is_unlocked = true;
        ops.get_boot_buffer_handler = Some(&get_boot_buffer_handler);
        let mut buffers = TestBootBuffer::new();
        android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).unwrap();
    }

    #[test]
    fn test_android_load_verify_fixup_no_pvmfw_buffer_if_avf_unsupported() {
        check_android_load_verify_fixup_no_pvmfw_buffer(false, true);
    }

    #[test]
    fn test_android_load_verify_fixup_no_pvmfw_buffer_if_no_pvmfw_partition() {
        check_android_load_verify_fixup_no_pvmfw_buffer(true, false);
    }

    /// Runs `android_load_verify_fixup()` with a pvmfw partition and the given pvmfw buffer.
    fn android_load_verify_fixup_pvmfw_err(pvmfw_data: &mut [u8]) -> Option<IntegrationError> {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_disabled.img"));
        let (pvmfw_part, _) = dummy_pvmfw_partition(TEST_PVMFW_FILL_VALUE, TEST_PVMFW_FILL_COUNT);
        storage.add_raw_device(c"pvmfw_a", pvmfw_part);

        let pvmfw_data = RefCell::new(pvmfw_data);
        let get_boot_buffer_handler =
            |_: BootBufferType| Ok(into_refmut_bytes(pvmfw_data.borrow_mut()));

        let mut ops = default_test_gbl_ops(&storage);
        // Rollback required by `vbmeta_disabled.img`.
        ops.avb_ops.rollbacks = HashMap::from([(0, Ok(0))]);
        ops.avf_is_supported = true;
        ops.avb_device_status.is_unlocked = true;
        ops.avf_vendor_dice_handover = Some(&DUMMY_VENDOR_HANDOVER[..]);
        ops.get_boot_buffer_handler = Some(&get_boot_buffer_handler);
        let mut buffers = TestBootBuffer::new();
        android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).err()
    }

    #[test]
    fn test_android_load_verify_fixup_pvmfw_buffer_too_small() {
        let pvmfw_bin_size = TEST_PVMFW_FILL_COUNT.next_multiple_of(PAGE_SIZE);
        let mut pvmfw_data = AlignedBuffer::new(pvmfw_bin_size - 1, PVMFW_DATA_ALIGNMENT);
        assert_eq!(
            android_load_verify_fixup_pvmfw_err(&mut pvmfw_data),
            Some(Error::BufferTooSmall(Some(pvmfw_bin_size)).into())
        );
    }

    #[test]
    fn test_android_load_verify_fixup_pvmfw_buffer_misaligned() {
        let mut pvmfw_data = AlignedBuffer::new(KiB!(32), PVMFW_DATA_ALIGNMENT);
        assert_eq!(
            android_load_verify_fixup_pvmfw_err(&mut pvmfw_data[1..]),
            Some(Error::InvalidAlignment.into())
        );
    }

    #[test]
    fn test_android_main_bcb_normal_mode() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();
        checks_loaded_v2_slot_a_normal_mode(ramdisk, kernel.raw())
    }

    #[test]
    fn test_android_main_bcb_recovery_mode() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.write_to_partition_sync("misc", 0, &mut b"boot-recovery".to_vec()).unwrap();
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();

        let bcb = read_bootloader_message(&mut ops).unwrap();
        assert_eq!(bcb.boot_mode(), Ok(AndroidBootMode::Recovery));
        checks_loaded_v2_slot_a_recovery_mode(ramdisk, kernel.raw())
    }

    /// Helper for checking V2 image loaded from slot B and in normal mode.
    pub(crate) fn checks_loaded_v2_slot_b_normal_mode(ramdisk: &[u8], kernel: &[u8]) {
        let expected_bootconfig = ExpectedBootconfigBuilder::new()
            .vbmeta_size(read_test_data("android/vbmeta_v2_b.img").len())
            .digest(read_test_data_as_str("android/vbmeta_v2_b.digest.txt"))
            .partition_digest("boot", read_test_data_as_str("android/vbmeta_v2_b.boot.digest.txt"))
            .public_key_digest(TestVbmetaKey::Rsa4096)
            .slot('b')
            .dtb_idx(0)
            .dtb_source("boot")
            .extra(FakeGblOps::GBL_TEST_BOOTCONFIG)
            .build();
        check_ramdisk(
            ramdisk,
            &read_test_data("android/generic_ramdisk_b.img"),
            &expected_bootconfig,
        );
        assert_eq!(kernel, read_test_data("android/kernel_b.img"));
    }

    /// Helper for checking V2 image loaded from slot B and in unlocked mode.
    pub(crate) fn checks_loaded_v2_slot_b_unlocked_mode(ramdisk: &[u8], kernel: &[u8]) {
        let expected_bootconfig = ExpectedBootconfigBuilder::new()
            .vbmeta_size(read_test_data("android/vbmeta_v2_b.img").len())
            .digest(read_test_data_as_str("android/vbmeta_v2_b.digest.txt"))
            .partition_digest("boot", read_test_data_as_str("android/vbmeta_v2_b.boot.digest.txt"))
            .public_key_digest(TestVbmetaKey::Rsa4096)
            .slot('b')
            .dtb_idx(0)
            .dtb_source("boot")
            .unlocked(true)
            .color(BootStateColor::Orange)
            .extra(FakeGblOps::GBL_TEST_BOOTCONFIG)
            .build();
        check_ramdisk(
            ramdisk,
            &read_test_data("android/generic_ramdisk_b.img"),
            &expected_bootconfig,
        );
        assert_eq!(kernel, read_test_data("android/kernel_b.img"));
    }

    #[test]
    fn test_android_main_slotted_gbl_slot_a() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();
        checks_loaded_v2_slot_a_normal_mode(ramdisk, kernel.raw())
    }

    #[test]
    fn test_android_main_slotted_gbl_slot_b() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_b", read_test_data("android/boot_v2_b.img"));
        storage.add_raw_device(c"vbmeta_b", read_test_data("android/vbmeta_v2_b.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.current_slot = Some(Ok(1));

        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();
        checks_loaded_v2_slot_b_normal_mode(ramdisk, kernel.raw())
    }

    #[test]
    #[cfg(feature = "gbl_dev")]
    fn test_android_main_unsupported_slot_default_to_a() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.current_slot = Some(Err(Error::Unsupported));
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();
        checks_loaded_v2_slot_a_normal_mode(ramdisk, kernel.raw())
    }

    /// Helper for testing that fastboot mode is triggered.
    fn test_fastboot_is_triggered<'a>(ops: &mut impl GblOps<'a>) {
        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(ops, buffers.get(), |fb| {
            listener.add_transport_input(b"getvar:max-fetch-size");
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        })
        .unwrap();

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY0x20000000", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        checks_loaded_v2_slot_a_normal_mode(ramdisk, kernel.raw());
    }

    #[test]
    fn test_android_main_bootonce_bootloader_bcb_command_is_cleared() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);
        let mut ops = default_test_gbl_ops(&storage);
        ops.write_to_partition_sync("misc", 0, &mut b"bootonce-bootloader".to_vec()).unwrap();
        test_fastboot_is_triggered(&mut ops);

        let bcb = read_bootloader_message(&mut ops).unwrap();
        assert_eq!(
            bcb.boot_mode().unwrap(),
            AndroidBootMode::Normal,
            "BCB mode is expected to be cleared after bootonce-bootloader is handled"
        );
    }

    #[test]
    fn test_android_main_enter_fastboot_via_bcb() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);
        let mut ops = default_test_gbl_ops(&storage);
        ops.write_to_partition_sync("misc", 0, &mut b"bootonce-bootloader".to_vec()).unwrap();
        test_fastboot_is_triggered(&mut ops);
    }

    #[test]
    fn test_android_main_enter_fastboot_via_get_one_shot_boot_mode() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);
        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);

        test_fastboot_is_triggered(&mut ops);
    }

    #[test]
    fn test_android_main_bootonce_bootloader_clear_error_ignored() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        let mut misc = vec![0u8; 4 * 1024 * 1024];
        misc[..b"bootonce-bootloader".len()].copy_from_slice(b"bootonce-bootloader");
        storage.add_raw_device(c"misc", misc);
        let mut ops = default_test_gbl_ops(&storage);
        ops.write_partition_error = Some(Error::WriteProtected);

        test_fastboot_is_triggered(&mut ops);
    }

    #[test]
    fn test_android_main_blank_unprovisioned_disk_enters_fastboot() {
        let storage = FakeGblOpsStorage::default();
        let mut ops = default_test_gbl_ops(&storage);
        ops.current_slot = Some(Err(Error::NotFound));
        ops.slot_count = Some(Err(Error::NotFound));
        ops.avb_device_status.is_unlocked = true;
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);

        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let res = android_main(&mut ops, buffers.get(), |fb| {
            listener.add_transport_input(b"getvar:max-fetch-size");
            listener.add_transport_input(b"set_active:a");
            listener.add_transport_input(b"continue");
            // Simulate slot metadata becoming provisioned before `set_active:a` runs; since
            // `slot_res` before fastboot was `Err`, the `last_set_active_slot` reboot check is
            // skipped and `continue` fails on the still-unprovisioned boot slot.
            fb.ops.slot_count = Some(Ok(2));
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        });

        assert_eq!(res.unwrap_err(), Error::NotFound.into());
        assert_eq!(ops.last_reboot_mode, None);
        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY0x20000000", b"OKAY", b"OKAY"]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_android_main_missing_misc_normal_boot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        let mut ops = default_test_gbl_ops(&storage);
        let mut buffers = TestBootBuffer::new();

        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();
        checks_loaded_v2_slot_a_normal_mode(ramdisk, kernel.raw());
    }

    #[test]
    fn test_android_main_missing_misc_enter_fastboot_via_one_shot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);

        test_fastboot_is_triggered(&mut ops);
    }

    #[test]
    fn test_android_main_missing_misc_enter_recovery_via_one_shot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Recovery);
        let mut buffers = TestBootBuffer::new();

        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();
        checks_loaded_v2_slot_a_recovery_mode(ramdisk, kernel.raw());
    }

    #[test]
    fn test_android_main_enter_fastboot_via_get_one_shot_boot_mode_recovery_via_bcb() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);
        let mut ops = default_test_gbl_ops(&storage);
        ops.write_to_partition_sync("misc", 0, &mut b"boot-recovery".to_vec()).unwrap();
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();

        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |fb| {
            listener.add_transport_input(b"getvar:max-fetch-size");
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        })
        .unwrap();

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY0x20000000", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        let bcb = read_bootloader_message(&mut ops).unwrap();
        assert_eq!(bcb.boot_mode(), Ok(AndroidBootMode::Recovery));
        checks_loaded_v2_slot_a_recovery_mode(ramdisk, kernel.raw())
    }

    #[test]
    fn test_android_main_enter_recovery_mode_via_get_one_shot_boot_mode() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);
        let mut ops = default_test_gbl_ops(&storage);
        ops.write_to_partition_sync("misc", 0, &mut b"bootonce-bootloader".to_vec()).unwrap();
        ops.one_shot_boot_mode = Some(OneShotBootMode::Recovery);
        let mut buffers = TestBootBuffer::new();

        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |_| {}).unwrap();

        let bcb = read_bootloader_message(&mut ops).unwrap();
        assert_eq!(bcb.boot_mode(), Ok(AndroidBootMode::Normal));
        checks_loaded_v2_slot_a_recovery_mode(ramdisk, kernel.raw())
    }

    #[test]
    fn test_android_main_fastboot_boot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);
        let mut ops = default_test_gbl_ops(&storage);
        ops.avb_device_status.is_unlocked = true;
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);

        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let boot_buffer = buffers.get();
        let ramdisk_addr = boot_buffer.ramdisk.as_ptr();
        let fdt_addr = boot_buffer.fdt.as_ptr();
        let kernel_addr = boot_buffer.kernel.as_ptr();
        let (ramdisk, fdt, kernel, _) = android_main(&mut ops, boot_buffer, |fb| {
            let data = read_test_data("android/boot_v2_a.img");
            listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
            listener.add_transport_input(&data);
            listener.add_transport_input(b"boot");
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        })
        .unwrap();

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004000",
                b"OKAY",
                b"INFOBoot image as Android slot a",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        checks_loaded_v2_slot_a_unlocked_mode(ramdisk, kernel.raw());
        assert_eq!(Fdt::new(fdt).unwrap().size().unwrap(), fdt.len());
        assert_eq!(ramdisk.as_ptr(), ramdisk_addr);
        assert_eq!(fdt.as_ptr(), fdt_addr);
        assert_eq!(kernel.as_ptr(), kernel_addr);
    }

    #[test]
    fn test_android_main_reboot_if_set_active_to_different_slot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);
        let mut ops = default_test_gbl_ops(&storage);
        ops.avb_device_status.is_unlocked = true;
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);

        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        assert_eq!(
            android_main(&mut ops, buffers.get(), |fb| {
                listener.add_transport_input(b"set_active:b");
                listener.add_transport_input(b"continue");
                fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
            })
            .unwrap_err(),
            Error::Aborted.into()
        );

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY", b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );
        assert_eq!(ops.last_reboot_mode, Some(RebootMode::Normal));
    }

    #[test]
    fn test_android_main_enter_fastboot_trigger_sync_preloaded_partition() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        // Set up designated load buffer for boot_a image
        let img_len = read_test_data("android/boot_v2_a.img").len();
        let buf = RefCell::new(vec![0u8; img_len]);
        let get_partition_buffer_handler = |img: LoadPartition| match img {
            LoadPartition::Boot => {
                Ok(PartitionBuffer::Designated(into_refmut_bytes(buf.borrow_mut())))
            }
            _ => Err(Error::NotFound),
        };

        // Records the calls and inputs of `GblOps::sync_partitions_buffer()`.
        let mut traces = vec![];
        let mut sync_partition_buffer_handler = |_: &mut FakeGblOps, sync_preloaded: bool| {
            traces.push((sync_preloaded, buf.borrow_mut().clone()));
            Ok(())
        };

        let mut ops = default_test_gbl_ops(&storage);
        ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        ops.sync_partition_buffer_handler = Some(&mut sync_partition_buffer_handler);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);

        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |fb| {
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        })
        .unwrap();

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[b"OKAY",]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        checks_loaded_v2_slot_a_normal_mode(ramdisk, kernel.raw());

        assert_eq!(
            traces,
            vec![
                // Called with `sync_preloaded=true` due to fastboot, image not loaded yet.
                (true, vec![0u8; img_len]),
                // sync_preloaded = false, image loaded.
                (false, read_test_data("android/boot_v2_a.img")),
            ]
        );
    }

    #[test]
    fn test_android_main_fastboot_boot_always_sync_preloaded_partition() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        // Set up designated load buffer for boot_a image
        let img_len = read_test_data("android/boot_v2_a.img").len();
        let buf = RefCell::new(vec![0u8; img_len]);
        let get_partition_buffer_handler = |img: LoadPartition| match img {
            LoadPartition::Boot => {
                Ok(PartitionBuffer::Designated(into_refmut_bytes(buf.borrow_mut())))
            }
            _ => Err(Error::NotFound),
        };

        // Records the calls and inputs of `GblOps::sync_partitions_buffer()`.
        let mut traces = vec![];
        let mut sync_partition_buffer_handler = |_: &mut FakeGblOps, sync_preloaded: bool| {
            traces.push((sync_preloaded, buf.borrow_mut().clone()));
            Ok(())
        };

        let mut ops = default_test_gbl_ops(&storage);
        ops.avb_device_status.is_unlocked = true;
        ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        ops.sync_partition_buffer_handler = Some(&mut sync_partition_buffer_handler);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);

        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |fb| {
            let data = read_test_data("android/boot_v2_a.img");
            listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
            listener.add_transport_input(&data);
            listener.add_transport_input(b"boot");
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        })
        .unwrap();

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"DATA00004000",
                b"OKAY",
                b"INFOBoot image as Android slot a",
                b"OKAY",
            ]),
            "\nActual Transport output:\n{}",
            listener.dump_transport_out_queue()
        );

        checks_loaded_v2_slot_a_unlocked_mode(ramdisk, kernel.raw());

        assert_eq!(
            traces,
            vec![
                // Called with `sync_preloaded=true` due to fastboot, images not loaded yet.
                (true, vec![0u8; img_len]),
                // Called with `sync_preloaded=false`, after images are loaded.
                (false, read_test_data("android/boot_v2_a.img")),
            ]
        );
    }

    #[test]
    fn test_android_main_fastboot_boot_items() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, fdt, kernel, _) = android_main(&mut ops, buffers.get(), |fb| {
            listener.add_transport_input(b"oem gbl-add-cmdline gbl-fb-cmd-1=1");
            listener.add_transport_input(b"oem gbl-add-cmdline gbl-fb-cmd-2=1");
            listener.add_transport_input(b"oem gbl-add-bootconfig gbl-fb-config-1=1");
            listener.add_transport_input(b"oem gbl-add-bootconfig gbl-fb-config-2=1");
            let download_data = b"some test data";
            listener.add_transport_input(format!("download:{:#x}", download_data.len()).as_bytes());
            listener.add_transport_input(download_data);
            listener.add_transport_input(b"oem gbl-add-staged-data test");
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        })
        .unwrap();

        let expected_bootconfig = ExpectedBootconfigBuilder::new()
            .vbmeta_size(read_test_data("android/vbmeta_v2_a.img").len())
            .digest(read_test_data_as_str("android/vbmeta_v2_a.digest.txt"))
            .partition_digest("boot", read_test_data_as_str("android/vbmeta_v2_a.boot.digest.txt"))
            .public_key_digest(TestVbmetaKey::Rsa4096)
            .unlocked(true)
            .color(BootStateColor::Orange)
            .slot('a')
            .dtb_idx(0)
            .dtb_source("boot")
            .extra("gbl-fb-config-1=1\n")
            .extra("gbl-fb-config-2=1\n")
            .extra("gbl.blob.test=c29tZSB0ZXN0IGRhdGE=\n")
            .extra(FakeGblOps::GBL_TEST_BOOTCONFIG)
            .build();
        check_ramdisk(
            ramdisk,
            &read_test_data("android/generic_ramdisk_a.img"),
            &expected_bootconfig,
        );
        assert_eq!(kernel.raw(), read_test_data("android/kernel_a.img"));

        let fdt = Fdt::new(fdt).unwrap();
        from_utf8(fdt.get_property("/chosen", c"bootargs").unwrap())
            .unwrap()
            .find("gbl-fb-cmd-1=1 gbl-fb-cmd-2=1")
            .unwrap();
    }

    #[test]
    fn test_android_main_fastboot_boot_items_ignored_when_locked() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let (ramdisk, fdt, kernel, _) = android_main(&mut ops, buffers.get(), |fb| {
            listener.add_transport_input(b"oem gbl-add-cmdline gbl-fb-cmd-1=1");
            listener.add_transport_input(b"oem gbl-add-cmdline gbl-fb-cmd-2=1");
            listener.add_transport_input(b"oem gbl-add-bootconfig gbl-fb-config-1=1");
            listener.add_transport_input(b"oem gbl-add-bootconfig gbl-fb-config-2=1");
            let download_data = b"some test data";
            listener.add_transport_input(format!("download:{:#x}", download_data.len()).as_bytes());
            listener.add_transport_input(download_data);
            listener.add_transport_input(b"oem gbl-add-staged-data test");
            listener.add_transport_input(b"continue");
            let ops = fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
            // Simulate device re-lock from external channel.
            ops.avb_device_status.is_unlocked = false;
        })
        .unwrap();

        checks_loaded_v2_slot_a_normal_mode(ramdisk, kernel.raw());
        let fdt = Fdt::new(fdt).unwrap();
        assert!(from_utf8(fdt.get_property("/chosen", c"bootargs").unwrap())
            .unwrap()
            .find("gbl-fb-cmd-1=1 gbl-fb-cmd-2=1")
            .is_none());
    }

    #[test]
    fn test_android_main_with_no_rng() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.get_random_bytes_error = Some(Error::NotFound);
        let mut buffers = TestBootBuffer::new();
        let r = android_main(&mut ops, buffers.get(), |_| {});

        cfg_if! {
            if #[cfg(feature = "gbl_dev")] {
                assert!(r.is_ok());
            } else {
                assert_eq!(r, Err(Error::NotFound.into()));
            }
        }
    }

    #[test]
    fn test_android_main_post_load_fastboot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let res = android_main(&mut ops, buffers.get(), |fb| {
            listener.add_transport_input(b"oem gbl-stage kernel");
            listener.add_transport_input(b"oem gbl-stage ramdisk");
            listener.add_transport_input(b"oem gbl-stage fdt");
            listener.add_transport_input(b"oem gbl-pause-fastboot-after-load");
            listener.add_transport_input(b"continue");
            listener.add_transport_input(b"oem gbl-stage kernel");
            listener.add_transport_input(b"upload");
            listener.add_transport_input(b"oem gbl-stage ramdisk");
            listener.add_transport_input(b"upload");
            listener.add_transport_input(b"oem gbl-stage fdt");
            listener.add_transport_input(b"upload");
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        });

        // Only dev builds can continue after stopping post-load, prod builds must reboot.
        match cfg!(feature = "gbl_dev") {
            true => {
                assert!(res.is_ok());
                assert_eq!(ops.last_reboot_mode, None);
            }
            false => {
                assert_eq!(res.unwrap_err(), Error::Aborted.into());
                assert_eq!(ops.last_reboot_mode, Some(RebootMode::Normal));
            }
        }

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"FAILImages not loaded. Run \"oem gbl-pause-fastboot-after-load\"",
                b"FAILImages not loaded. Run \"oem gbl-pause-fastboot-after-load\"",
                b"FAILImages not loaded. Run \"oem gbl-pause-fastboot-after-load\"",
                b"OKAY",
                b"OKAY",
                b"OKAY",
                &listener.transport_out_queue()[6],
                &listener.transport_out_queue()[7],
                &listener.transport_out_queue()[8],
                b"OKAY",
                &listener.transport_out_queue()[10],
                &listener.transport_out_queue()[11],
                &listener.transport_out_queue()[12],
                b"OKAY",
                &listener.transport_out_queue()[14],
                &listener.transport_out_queue()[15],
                &listener.transport_out_queue()[16],
                b"OKAY",
            ]),
            "\nActual USB output:\n{}",
            listener.dump_transport_out_queue()
        );

        // Checks that we have uploaded a valid device tree.
        let fdt = &listener.transport_out_queue()[15];
        let fdt = fdt::Fdt::new(fdt).unwrap();
        fdt.get_property("/chosen", c"linux,initrd-start").unwrap();
        let kernel = listener.transport_out_queue()[7].to_vec();
        let ramdisk = listener.transport_out_queue()[11].to_vec();
        checks_loaded_v2_slot_a_unlocked_mode(&ramdisk, &kernel);
    }

    #[test]
    fn test_android_main_post_load_fastboot_boot_not_supported() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot_a", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;

        let listener: SharedTestListener = Default::default();
        let data = read_test_data("android/boot_v2_a.img");
        listener.add_transport_input(b"oem gbl-pause-fastboot-after-load");
        listener.add_transport_input(b"continue");
        // Post-load fastboot.
        listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
        listener.add_transport_input(&data);
        listener.add_transport_input(b"boot");
        listener.add_transport_input(b"continue");

        let mut buffers = TestBootBuffer::new();
        let res = android_main(&mut ops, buffers.get(), |fb| {
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        });

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"OKAY",
                b"DATA00004000",
                b"OKAY",
                b"FAILNot supported after images are loaded",
                b"OKAY",
            ]),
            "\nActual USB output:\n{}",
            listener.dump_transport_out_queue()
        );

        // Only dev builds can continue after stopping post-load, prod builds must reboot.
        match cfg!(feature = "gbl_dev") {
            true => {
                let (ramdisk, _, kernel, _) = res.unwrap();
                checks_loaded_v2_slot_a_unlocked_mode(ramdisk, kernel.raw());
            }
            false => assert_eq!(res.unwrap_err(), Error::Aborted.into()),
        }
    }

    #[test]
    fn test_android_main_post_load_fastboot_load_failed() {
        let mut storage = FakeGblOpsStorage::default();
        let mut boot_img = read_test_data("android/boot_v2_a.img");
        boot_img[0] = !boot_img[0]; // Corrupt kernel magic bits to trigger boot failure.
        storage.add_raw_device(c"boot_a", boot_img);
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v1_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;
        let listener: SharedTestListener = Default::default();
        let mut buffers = TestBootBuffer::new();
        let res = android_main(&mut ops, buffers.get(), |fb| {
            listener.add_transport_input(b"oem gbl-pause-fastboot-after-load");
            listener.add_transport_input(b"continue");
            listener.add_transport_input(b"oem gbl-stage kernel");
            listener.add_transport_input(b"oem gbl-stage ramdisk");
            listener.add_transport_input(b"oem gbl-stage fdt");
            listener.add_transport_input(b"continue");
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        });

        match cfg!(feature = "gbl_dev") {
            // Dev build should attempt to continue and hit the bad magic error.
            true => assert_eq!(res.unwrap_err(), Error::BadMagic.into()),
            // Prod build should never attempt to continue at all.
            false => assert_eq!(res.unwrap_err(), Error::Aborted.into()),
        }

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"OKAY",
                b"FAILLoad didn't succeed: UnificationError(BadMagic)",
                b"FAILLoad didn't succeed: UnificationError(BadMagic)",
                b"FAILLoad didn't succeed: UnificationError(BadMagic)",
                b"OKAY",
            ]),
            "\nActual USB output:\n{}",
            listener.dump_transport_out_queue()
        );
    }

    #[test]
    fn test_android_main_fastboot_boot_handle_loaded_os() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut calls = 0usize;
        let mut handler = |kernel: &[u8], ramdisk: &[u8], _: &[u8]| {
            calls += 1;
            checks_loaded_v2_slot_a_unlocked_mode(ramdisk, kernel);
            Err(Error::SecurityViolation)
        };

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;
        ops.handle_loaded_os_handler = Some(&mut handler);

        let listener: SharedTestListener = Default::default();
        let data = read_test_data("android/boot_v2_a.img");
        listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
        listener.add_transport_input(&data);
        listener.add_transport_input(b"boot");

        let mut buffers = TestBootBuffer::new();
        let res = android_main(&mut ops, buffers.get(), |fb| {
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        });

        assert_eq!(res.unwrap_err(), Error::SecurityViolation.into());
        assert_eq!(calls, 1);
    }

    #[test]
    fn test_android_main_fastboot_boot_post_load_fastboot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;

        let listener: SharedTestListener = Default::default();
        let data = read_test_data("android/boot_v2_a.img");
        listener.add_transport_input(b"oem gbl-pause-fastboot-after-load");
        listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
        listener.add_transport_input(&data);
        listener.add_transport_input(b"boot");
        // `oem gbl-stage` only succeeds in post-load fastboot after images are loaded.
        listener.add_transport_input(b"oem gbl-stage kernel");
        listener.add_transport_input(b"continue");

        let mut buffers = TestBootBuffer::new();
        let res = android_main(&mut ops, buffers.get(), |fb| {
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        });

        assert_eq!(
            listener.transport_out_queue(),
            make_expected_transport_out(&[
                b"OKAY",
                b"DATA00004000",
                b"OKAY",
                b"INFOBoot image as Android slot a",
                b"OKAY",
                b"OKAY",
                b"OKAY",
            ]),
        );

        if cfg!(feature = "gbl_dev") {
            assert!(res.is_ok());
        } else {
            assert_eq!(res.unwrap_err(), Error::Aborted.into());
        }
    }

    #[test]
    fn test_android_main_set_active_then_fastboot_boot() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"vbmeta_b", read_test_data("android/vbmeta_v2_b.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.one_shot_boot_mode = Some(OneShotBootMode::Bootloader);
        ops.avb_device_status.is_unlocked = true;

        let listener: SharedTestListener = Default::default();
        let data = read_test_data("android/boot_v2_b.img");
        listener.add_transport_input(b"set_active:b");
        listener.add_transport_input(format!("download:{:#x}", data.len()).as_bytes());
        listener.add_transport_input(&data);
        listener.add_transport_input(b"boot");

        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, kernel, _) = android_main(&mut ops, buffers.get(), |fb| {
            fb.run_n::<2>(&mut vec![0u8; 256 * 1024], &mut [&listener], Some(&listener));
        })
        .unwrap();

        checks_loaded_v2_slot_b_unlocked_mode(ramdisk, kernel.raw());
    }

    #[test]
    fn test_get_boot_slot_slotless() {
        let mut storage = FakeGblOpsStorage::default();
        storage.add_raw_device(c"boot", read_test_data("android/boot_v2_a.img"));
        storage.add_raw_device(c"vbmeta", read_test_data("android/vbmeta_v2_a.img"));
        storage.add_raw_device(c"misc", vec![0u8; 4 * 1024 * 1024]);

        let mut ops = default_test_gbl_ops(&storage);
        ops.current_slot = Some(Err(liberror::Error::Unsupported));
        ops.slot_count = Some(Err(liberror::Error::Unsupported));
        let mut buffers = TestBootBuffer::new();

        let r = android_main(&mut ops, buffers.get(), |_| {});
        if cfg!(feature = "gbl_dev") {
            let (ramdisk, _, kernel, _) = r.unwrap();
            checks_loaded_v2_slotless_normal_mode(ramdisk, kernel.raw());
        } else {
            assert_eq!(r.unwrap_err(), liberror::Error::Unsupported.into());
        }
    }

    #[test]
    fn test_add_perf_metrics() {
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();
        let mut metrics = GblMetrics::new(Some(100));
        metrics.add_avb_ticks(500);
        GblMetrics::add_ticks(&mut metrics.avb_fw_cb_ticks, 120);
        metrics.add_avb_io_ticks(180);
        GblMetrics::add_ticks(&mut metrics.kernel_load_ticks, 11);
        GblMetrics::add_ticks(&mut metrics.dt_select_ticks, 22);
        GblMetrics::add_ticks(&mut metrics.dt_overlay_ticks, 33);
        GblMetrics::add_ticks(&mut metrics.dt_fixup_ticks, 44);
        GblMetrics::add_ticks(&mut metrics.ramdisk_ticks, 55);
        metrics.add_io_timing_ticks("boot", 300);
        let time = FakeGblTime::new(vec![1000]);

        add_perf_metrics(&mut builder, &metrics, &time).unwrap();

        let bootconfig = builder.config_bytes();
        let content_len = bootconfig.len() - BOOTCONFIG_TRAILER_SIZE;
        assert_eq!(
            &bootconfig[..content_len],
            b"androidboot.gbl.perf.boot_time=900
androidboot.gbl.perf.avb=500
androidboot.gbl.perf.avb_fw_cb=120
androidboot.gbl.perf.avb_io=180
androidboot.gbl.perf.kernel_load=11
androidboot.gbl.perf.dt_select=22
androidboot.gbl.perf.dt_overlay=33
androidboot.gbl.perf.dt_fixup=44
androidboot.gbl.perf.ramdisk=55
androidboot.gbl.perf.io.boot=300
"
        );
    }

    /// Parses `androidboot.gbl.perf.*` entries from bootconfig into a key -> value map.
    fn parse_perf_metrics(bootconfig: &str) -> BTreeMap<&str, u64> {
        bootconfig
            .lines()
            .filter_map(|line| {
                let (k, v) = line.split_once('=')?;
                k.starts_with("androidboot.gbl.perf.").then(|| (k, v.parse::<u64>().unwrap()))
            })
            .collect()
    }

    fn run_android_load_verify_fixup_perf_test(with_avf: bool) {
        const ENTRY_TICK: u64 = 1_000;
        const PRE_LOAD_TICKS: u64 = 200_000;
        const PRELOAD_WAIT_TICKS: u64 = 50_000;
        const PRE_AVB_VIRTUAL_WAIT_TICKS: u64 = 70_000;
        const FW_CB_WAIT_TICKS: u64 = 10_000_000;
        const CLOCK_STEP: u64 = 10;

        let mut storage = FakeGblOpsStorage::default();
        let boot_img = read_test_data("android/boot_v2_a.img");
        storage.add_raw_device(c"boot_a", boot_img.clone());
        storage.add_raw_device(c"vbmeta_a", read_test_data("android/vbmeta_disabled.img"));
        if with_avf {
            let (pvmfw_part, _) =
                dummy_pvmfw_partition(TEST_PVMFW_FILL_VALUE, TEST_PVMFW_FILL_COUNT);
            storage.add_raw_device(c"pvmfw_a", pvmfw_part);
        }

        // Simulate time elapsed between bootloader entry and `android_load_verify_fixup`
        // (e.g., GPT scan, boot buffers, misc/BCB read, and slot selection).
        let clock = Rc::new(Cell::new(ENTRY_TICK + PRE_LOAD_TICKS));
        let boot_preloaded = RefCell::new(boot_img);
        let virt_preloaded = RefCell::new(vec![0u8; 64]);
        let pre_avb_queried = Cell::new(false);
        let virt_part = SpecializedPartition {
            name: PartitionName::try_from("virt").unwrap(),
            verification: Some(Verification::IfExists),
            fdr: Fdr::No,
            critical: Critical::No,
        };
        let clock_for_part = Rc::clone(&clock);
        let get_partition_buffer_handler = |part: LoadPartition| match part {
            LoadPartition::Boot => {
                clock_for_part.set(clock_for_part.get() + PRELOAD_WAIT_TICKS);
                Ok(PartitionBuffer::Preloaded(into_refmut_bytes(boot_preloaded.borrow_mut())))
            }
            // Optional virtual partition absent from disk: queried upfront before `avb_verify_slot`
            // (incurring the preload wait) and re-queried as a cache hit inside `avb_verify_slot`.
            // Its pre-AVB wait must not be subtracted from `perf.avb`.
            LoadPartition::PlatformSpecific(p) if p.name.as_str() == "virt" => {
                if !pre_avb_queried.replace(true) {
                    clock_for_part.set(clock_for_part.get() + PRE_AVB_VIRTUAL_WAIT_TICKS);
                }
                Ok(PartitionBuffer::Preloaded(into_refmut_bytes(virt_preloaded.borrow_mut())))
            }
            _ => Err(Error::NotFound),
        };

        let pvmfw_data = RefCell::new(AlignedBuffer::new(KiB!(32), PVMFW_DATA_ALIGNMENT));
        let get_boot_buffer_handler = |ty: BootBufferType| {
            assert_eq!(ty, BootBufferType::PvmfwData);
            Ok(into_refmut_bytes(pvmfw_data.borrow_mut()))
        };

        let clock_for_fw_cb = Rc::clone(&clock);
        let mut fw_cb_handler = |_,
                                 _: Option<&CStr>,
                                 _: Option<Vec<AvbProperty<'_>>>,
                                 _: Option<Vec<AvbPartition<'_>>>| {
            clock_for_fw_cb.set(clock_for_fw_cb.get() + FW_CB_WAIT_TICKS);
            Ok(())
        };

        let mut ops = default_test_gbl_ops(&storage);
        ops.avb_ops.rollbacks = HashMap::from([(0, Ok(0))]);
        ops.avb_device_status.is_unlocked = true;
        ops.avb_partition_attributes = Some(Ok(vec![virt_part]));
        ops.avf_is_supported = with_avf;
        ops.avf_vendor_dice_handover = Some(&DUMMY_VENDOR_HANDOVER[..]);
        ops.get_partition_buffer_handler = Some(&get_partition_buffer_handler);
        ops.get_boot_buffer_handler = Some(&get_boot_buffer_handler);
        ops.avb_handle_verification_result = Some(&mut fw_cb_handler);
        ops.time = Some(FakeGblTime::from_clock(Rc::clone(&clock), CLOCK_STEP));
        ops.metrics = Some(RefCell::new(GblMetrics::new(Some(ENTRY_TICK))));

        let mut buffers = TestBootBuffer::new();
        let (ramdisk, _, _) =
            android_load_verify_fixup(&mut ops, Some(slot('a')), false, buffers.get()).unwrap();

        let bootconfig = extract_bootconfig(ramdisk).unwrap();
        let perf = parse_perf_metrics(bootconfig);

        assert!(
            perf["androidboot.gbl.perf.boot_time"]
                >= PRE_LOAD_TICKS
                    + FW_CB_WAIT_TICKS
                    + PRELOAD_WAIT_TICKS
                    + PRE_AVB_VIRTUAL_WAIT_TICKS
        );
        assert!(perf["androidboot.gbl.perf.avb"] >= FW_CB_WAIT_TICKS + PRELOAD_WAIT_TICKS);
        assert!(perf["androidboot.gbl.perf.avb_fw_cb"] >= FW_CB_WAIT_TICKS);
        assert!(perf["androidboot.gbl.perf.avb_io"] >= PRELOAD_WAIT_TICKS);
        // `perf.avb_io` covers only I/O inside `avb_verify_slot`, not the 70k pre-AVB upfront
        // `query_partition_buffer` wait for the optional virtual partition.
        assert!(
            perf["androidboot.gbl.perf.avb_io"] < PRELOAD_WAIT_TICKS + PRE_AVB_VIRTUAL_WAIT_TICKS
        );
        assert!(perf["androidboot.gbl.perf.io.boot"] >= PRELOAD_WAIT_TICKS);
        // Downstream consumers can subtract `avb_fw_cb` and `avb_io` from `avb` for pure AVB time.
        let pure_avb = perf["androidboot.gbl.perf.avb"]
            - perf["androidboot.gbl.perf.avb_fw_cb"]
            - perf["androidboot.gbl.perf.avb_io"];
        assert!(pure_avb > 0);
        assert!(pure_avb < PRELOAD_WAIT_TICKS);
        for key in [
            "androidboot.gbl.perf.kernel_load",
            "androidboot.gbl.perf.dt_select",
            "androidboot.gbl.perf.dt_overlay",
            "androidboot.gbl.perf.dt_fixup",
            "androidboot.gbl.perf.ramdisk",
        ] {
            assert!(perf[key] >= CLOCK_STEP, "missing or zero {key}: {perf:?}");
        }
        if with_avf {
            assert!(perf["androidboot.gbl.perf.avf"] >= CLOCK_STEP);
        } else {
            assert!(!perf.contains_key("androidboot.gbl.perf.avf"));
        }
    }

    #[test]
    fn test_android_load_verify_fixup_perf_metrics_with_avf() {
        run_android_load_verify_fixup_perf_test(true);
    }

    #[test]
    fn test_android_load_verify_fixup_perf_metrics_without_avf() {
        run_android_load_verify_fixup_perf_test(false);
    }

    #[test]
    fn test_add_firmware_version_metrics() {
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();
        let proto_metrics = FirmwareVersionMetrics::from_iter([
            ("gbl_avb", FirmwareVersion { major: 1, minor: 0 }),
            ("gbl_avf", FirmwareVersion { major: 2, minor: 1 }),
        ]);

        add_firmware_version_metrics(&mut builder, &proto_metrics).unwrap();

        let bootconfig = builder.config_bytes();
        let content_len = bootconfig.len() - BOOTCONFIG_TRAILER_SIZE;
        assert_eq!(
            &bootconfig[..content_len],
            b"androidboot.gbl.fw_version.gbl_avb=1.0
androidboot.gbl.fw_version.gbl_avf=2.1
"
        );
    }

    #[test]
    fn test_vbmeta_cmdline_to_bootconfig_valid() {
        let storage = FakeGblOpsStorage::default();
        let mut ops = FakeGblOps::new(&storage);
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();

        vbmeta_cmdline_to_bootconfig(&mut ops, "foo=bar baz=qux", &mut builder).unwrap();

        assert_eq!(builder.config_str(), "foo=bar\nbaz=qux\n");
    }

    #[test]
    fn test_vbmeta_cmdline_to_bootconfig_invalid_override() {
        let storage = FakeGblOpsStorage::default();
        let mut ops = FakeGblOps::new(&storage);
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();

        let res = vbmeta_cmdline_to_bootconfig(
            &mut ops,
            "normal_arg=val1 invalid_arg:=val2",
            &mut builder,
        );
        assert!(res.is_err());
    }

    #[test]
    fn test_vbmeta_cmdline_to_bootconfig_invalid_append() {
        let storage = FakeGblOpsStorage::default();
        let mut ops = FakeGblOps::new(&storage);
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();

        let res = vbmeta_cmdline_to_bootconfig(
            &mut ops,
            "normal_arg=val1 invalid_arg+=val2",
            &mut builder,
        );
        assert!(res.is_err());
    }

    #[test]
    fn test_vbmeta_cmdline_to_bootconfig_invalid_embedded_override() {
        let storage = FakeGblOpsStorage::default();
        let mut ops = FakeGblOps::new(&storage);
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();

        // Reject attempts to sneak a second bootconfig param into a single commandline arg.
        let res = vbmeta_cmdline_to_bootconfig(
            &mut ops,
            "normal_arg=val1\ninvalid_arg+=val2",
            &mut builder,
        );
        assert!(res.is_err());

        let res = vbmeta_cmdline_to_bootconfig(
            &mut ops,
            "normal_arg=val1;invalid_arg+=val2",
            &mut builder,
        );
        assert!(res.is_err());
    }

    #[test]
    #[cfg(feature = "gbl_dev")]
    fn test_add_android_gbl_bootconfig_dev() {
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();

        add_android_gbl_bootconfig(&mut builder, Some(202604)).unwrap();

        let bootconfig = builder.config_bytes();
        let content_len = bootconfig.len() - BOOTCONFIG_TRAILER_SIZE;
        assert_eq!(
            &bootconfig[..content_len],
            format!(
                "androidboot.gbl.version={VERSION}
androidboot.gbl.build_number={BUILD_NUMBER}
androidboot.gbl.fingerprint=dev/{VERSION}/{BUILD_NUMBER}
androidboot.gbl.vcs={BUILD_BRANCH}:{BUILD_REVISION}
androidboot.gbl.fw.api_level=202604
"
            )
            .as_bytes(),
        );
    }

    #[test]
    #[cfg(not(feature = "gbl_dev"))]
    fn test_add_android_gbl_bootconfig_prod() {
        let mut buffer = vec![0u8; 1024];
        let mut builder = BootConfigBuilder::new(&mut buffer[..]).unwrap();

        add_android_gbl_bootconfig(&mut builder, Some(202604)).unwrap();

        let bootconfig = builder.config_bytes();
        let content_len = bootconfig.len() - BOOTCONFIG_TRAILER_SIZE;
        assert_eq!(
            &bootconfig[..content_len],
            format!(
                "androidboot.gbl.version={VERSION}
androidboot.gbl.build_number={BUILD_NUMBER}
androidboot.gbl.fingerprint=prod/{VERSION}/{BUILD_NUMBER}
androidboot.gbl.vcs={BUILD_BRANCH}:{BUILD_REVISION}
androidboot.gbl.fw.api_level=202604
"
            )
            .as_bytes(),
        );
    }
}
