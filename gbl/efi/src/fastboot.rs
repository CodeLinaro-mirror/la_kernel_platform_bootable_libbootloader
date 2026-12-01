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

// This EFI application implements a demo for booting Android/Fuchsia from disk. See
// bootable/libbootloader/gbl/README.md for how to run the demo. See comments of
// `android_boot:android_boot_demo()` and `fuchsia_boot:fuchsia_boot_demo()` for
// supported/unsupported features at the moment.

use crate::utils::FastbootBuffer;
use alloc::{boxed::Box, vec::Vec};
use arrayvec::ArrayVec;
use cfg_if::cfg_if;
use core::{future::Future, mem::take, pin::Pin, time::Duration};
use efi::{
    efi_println,
    protocol::{
        gbl_efi_fastboot_transport::{GblFastbootTransportProtocol, ReceiveMode},
        Protocol,
    },
    EfiEntry, WatchdogTimerCode,
};
use fastboot::{Transport, MAX_COMMAND_SIZE};
use gbl_async::{block_on_mut, YieldCounter};
use liberror::{Error, Result};
use libgbl::{
    fastboot::{
        FastbootDownloadBuffers, FutContext, GblFastbootEntry, GblGenericTransport, PinFutContainer,
    },
    GblOps,
};

const FASTBOOT_WATCHDOG_TIMER_CODE: WatchdogTimerCode = WatchdogTimerCode::new(0x10000);
const FASTBOOT_TRANSPORTS_MAX: usize = 8;

// Network fastboot is only allowed on dev boards.
#[cfg(feature = "gbl_dev")]
mod network_fastboot {
    use crate::net::EfiTcpSocket;
    use core::{num::NonZeroU64, time::Duration};
    use efi::efi_println;
    use libgbl::fastboot::{GblTcpStream, TcpStream};

    pub(super) use crate::net::EfiGblNetwork;
    pub(super) use core::sync::atomic::AtomicU64;

    const FASTBOOT_TCP_PORT: u16 = 5554;
    const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
    /// Maximum synchronous storage write size per poll pass while a TCP session is active, bounding
    /// single-threaded UEFI `BlockIo` stalls so `smoltcp` keeps draining incoming RX packets.
    const TCP_MAX_SYNC_WRITE_SLICE: NonZeroU64 = NonZeroU64::new(256 * 1024).unwrap();

    #[derive(PartialEq)]
    /// Represents the connection state resolution done by previous `accept_new` call.
    enum AcceptNewState {
        /// First call of `accept_new`. No previous state.
        None,
        /// A connection was successfully accepted by a previous `accept_new` call.
        Accepted,
        /// We're actively listening for a new connection.
        Listening,
    }

    pub(super) struct EfiFastbootTcpTransport<'a, 'b, 'c> {
        socket: &'c mut EfiTcpSocket<'a, 'b>,
        accept_new_state: AcceptNewState,
        is_fuchsia: bool,
    }

    impl<'a, 'b, 'c> EfiFastbootTcpTransport<'a, 'b, 'c> {
        pub(super) fn new(socket: &'c mut EfiTcpSocket<'a, 'b>, is_fuchsia: bool) -> Self {
            Self { socket, accept_new_state: AcceptNewState::None, is_fuchsia }
        }
    }

    impl TcpStream for EfiFastbootTcpTransport<'_, '_, '_> {
        async fn read(&mut self, out: &mut [u8]) -> fastboot::Result<usize> {
            Ok(self.socket.receive(out, DEFAULT_TIMEOUT).await?)
        }

        /// Sends exactly `data.len()` number bytes from `data` to the TCP connection.
        async fn write_exact(&mut self, data: &[u8]) -> fastboot::Result<()> {
            Ok(self.socket.send_exact(data, DEFAULT_TIMEOUT).await?)
        }

        const MAX_SYNC_WRITE_SLICE: Option<NonZeroU64> = Some(TCP_MAX_SYNC_WRITE_SLICE);
    }

    impl GblTcpStream for EfiFastbootTcpTransport<'_, '_, '_> {
        fn accept_new(&mut self) -> bool {
            let efi_entry = self.socket.efi_entry;
            self.socket.poll();
            self.accept_new_state = match self.accept_new_state {
                // If first call or connection has been accepted before, just reset to establish a new
                // connection.
                AcceptNewState::None | AcceptNewState::Accepted => {
                    let _ = self
                        .socket
                        .listen(FASTBOOT_TCP_PORT)
                        .inspect_err(|e| efi_println!(efi_entry, "TCP listen error: {:?}", e));

                    if self.is_fuchsia {
                        self.socket.broadcast_fuchsia_fastboot_mdns();
                    }
                    AcceptNewState::Listening
                }
                AcceptNewState::Listening => {
                    // If new connection is accepted, mark and return indication of it.
                    // If it's been `DEFAULT_TIMEOUT`, restart listening in case the remote client
                    // disconnects in the middle of TCP handshake and leaves the socket in a half open
                    // state.
                    if self.socket.is_established() {
                        self.socket.set_io_yield_threshold(1024 * 1024); // 1MB
                        let remote = self.socket.get_socket().remote_endpoint().unwrap();
                        efi_println!(efi_entry, "TCP connection from {}", remote);
                        AcceptNewState::Accepted
                    } else if self.socket.time_since_last_listen() > DEFAULT_TIMEOUT {
                        let _ = self
                            .socket
                            .listen(FASTBOOT_TCP_PORT)
                            .inspect_err(|e| efi_println!(efi_entry, "TCP listen error: {:?}", e));

                        if self.is_fuchsia {
                            self.socket.broadcast_fuchsia_fastboot_mdns();
                        }
                        AcceptNewState::Listening
                    } else {
                        AcceptNewState::Listening
                    }
                }
            };

            self.accept_new_state == AcceptNewState::Accepted
        }
    }
}

/// No-op network fastboot types for prod builds.
///
/// [GblFastbootEntry::run_with_buffers] takes an `Option<impl GblTcpStream>` argument, and
/// unfortunately the Rust compiler does seem to require a real [GblTcpStream]
/// implementation even if we're just passing `None` (since it needs to know how
/// much stack space to reserve when instantiating the function).
///
/// Creating some no-op types that will never actually be used is the simplest
/// solution; we could modify the fastboot library to omit TCP support entirely
/// in prod builds but it would be a much larger refactor, and more conditional
/// compilation generally means less readable code.
///
/// Once never-type is stable, we might be able to delete this workaround and
/// use `None::<!>` instead to represent a TCP connection in prod builds.
#[cfg(not(feature = "gbl_dev"))]
mod network_fastboot {
    use fastboot::FastbootImplementation;
    use libgbl::fastboot::{GblTcpStream, TcpStream};

    pub(super) enum NoOpTcp {}

    impl TcpStream for NoOpTcp {
        async fn read(&mut self, _out: &mut [u8]) -> fastboot::Result<usize> {
            match *self {}
        }

        async fn write_exact(&mut self, _data: &[u8]) -> fastboot::Result<()> {
            match *self {}
        }

        // Overridden so that the TCP fastboot command processor is not instantiated for this
        // placeholder type.
        async fn run_session(
            &mut self,
            _: &mut impl FastbootImplementation,
        ) -> fastboot::Result<()> {
            match *self {}
        }
    }

    impl GblTcpStream for NoOpTcp {
        fn accept_new(&mut self) -> bool {
            match *self {}
        }
    }
}

cfg_if! {
    if #[cfg(feature = "gbl_dev")] {
        use network_fastboot::{AtomicU64, EfiFastbootTcpTransport, EfiGblNetwork};
    } else {
        use network_fastboot::NoOpTcp;
    }
}

/// `EfiFastbootTransport` implements the `fastboot::Transport` trait using
/// EFI_GBL_FASTBOOT_TRANSPORT_PROTOCOL. Adding packed prefetching and yielding
struct EfiFastbootTransport<'a> {
    protocol: Protocol<'a, GblFastbootTransportProtocol>,
    io_yield_counter: YieldCounter,
    // Buffer for prefetching an incoming packet in `wait_for_packet()`.
    // Alternatively we can also consider adding an EFI event for packet arrive. But UEFI firmware
    // may be more complicated.
    prefetched: (Vec<u8>, usize),
}

impl<'a> EfiFastbootTransport<'a> {
    fn new(protocol: Protocol<'a, GblFastbootTransportProtocol>) -> Self {
        Self {
            protocol,
            io_yield_counter: YieldCounter::new(1024 * 1024),
            prefetched: (vec![0u8; MAX_COMMAND_SIZE + 1], 0),
        }
    }

    /// Polls and cache the next packet.
    ///
    /// Returns Ok(true) if there is a new packet. Ok(false) if there is no incoming packet. Err()
    /// otherwise.
    fn poll_next_packet(&mut self) -> Result<bool> {
        match &mut self.prefetched {
            (pkt, len) if *len == 0 => {
                match self.protocol.receive(pkt, ReceiveMode::SinglePacket) {
                    Ok(0) | Err(Error::NotReady) => Ok(false),
                    Ok(out_size) => {
                        *len = out_size;
                        Ok(true)
                    }
                    Err(e) => Err(e),
                }
            }
            _ => Ok(true),
        }
    }
}

impl Transport for EfiFastbootTransport<'_> {
    async fn receive(&mut self, out: &mut [u8]) -> fastboot::Result<(usize, usize)> {
        let len = match &mut self.prefetched {
            (pkt, len) if *len > 0 => {
                let out = out.get_mut(..*len).ok_or(fastboot::Error::BufferTooSmall(Some(*len)))?;
                let src =
                    pkt.get(..*len).ok_or(fastboot::Error::Other(Some("Invalid read size")))?;
                out.clone_from_slice(src);
                take(len)
            }
            _ => {
                let mode = if out.len() <= MAX_COMMAND_SIZE {
                    ReceiveMode::SinglePacket
                } else {
                    ReceiveMode::FixedLength
                };
                self.protocol.receive_packet(out, mode).await?
            }
        };
        // Forces a yield to the executor if the data received/sent reaches a certain
        // threshold. This is to prevent the async code from holding up the CPU for too long
        // in case IO speed is high and the executor uses cooperative scheduling.
        self.io_yield_counter.increment(len.try_into().unwrap()).await;
        // Notes: For `ReceiveMode::FixedLength` mode, any amount of data can be considered as a
        // packet. We rely on the backend to handle partial physical packet.
        Ok((len, 0))
    }

    /// Sends data over the transport channel.
    async fn send_packet(&mut self, packet: &[u8]) -> fastboot::Result<()> {
        Ok(self.protocol.send_all(packet).await?)
    }
}

impl GblGenericTransport for EfiFastbootTransport<'_> {
    fn has_packet(&mut self) -> bool {
        let efi_entry = self.protocol.efi_entry();
        self.poll_next_packet()
            .inspect_err(|e| efi_println!(efi_entry, "Error while polling next packet: {:?}", e))
            .unwrap_or(false)
    }
}

impl Drop for EfiFastbootTransport<'_> {
    fn drop(&mut self) {
        let entry = self.protocol.efi_entry();
        let _ = self
            .protocol
            .stop()
            .inspect_err(|e| efi_println!(entry, "Failed to stop transport: {e}"));
    }
}

// Wrapper of a bounded FIFO queue of pinned futures.
struct VecPinFut<'a> {
    tasks: Vec<(Pin<Box<dyn Future<Output = ()> + 'a>>, FutContext)>,
    max_tasks: usize,
}

impl VecPinFut<'_> {
    fn new(max_tasks: usize) -> Self {
        Self { tasks: Vec::with_capacity(max_tasks), max_tasks }
    }
}

impl<'a> PinFutContainer<'a> for VecPinFut<'a> {
    fn add_with<F: Future<Output = ()> + 'a>(&mut self, f: impl FnOnce() -> F) {
        if self.tasks.len() < self.max_tasks {
            self.tasks.push((Box::pin(f()), FutContext { trace_config: true }));
        }
    }

    fn for_each_remove_if(
        &mut self,
        mut cb: impl FnMut(&mut Pin<&mut (dyn Future<Output = ()> + 'a)>, &mut FutContext) -> bool,
    ) {
        // Polls in FIFO order so the oldest task runs as the head task
        // (`AsyncTaskState::is_head_task`), writes sequentially to disk, and releases its buffer
        // to the pool first.
        let mut idx = 0;
        while idx < self.tasks.len() {
            let (f, b) = &mut self.tasks[idx];
            if cb(&mut f.as_mut(), b) {
                drop(self.tasks.remove(idx));
            } else {
                idx += 1;
            }
        }
    }
}

/// Helper for handling fastboot mode.
pub(crate) fn efi_gbl_fastboot_entry<'a, G: GblOps<'a>>(
    entry: &EfiEntry,
    fb: GblFastbootEntry<'_, G>,
    #[cfg_attr(not(feature = "gbl_dev"), allow(unused_variables))] is_fuchsia: bool,
) {
    // Not expected to fail since this function is the only user of the buffer.
    let mut buffer = FastbootBuffer::new(entry).unwrap();
    let buffer = buffer.get();

    let boot_services = entry.system_table().boot_services();
    let handle_buffer =
        boot_services.locate_handle_buffer_by_protocol::<GblFastbootTransportProtocol>();

    match handle_buffer {
        Ok(ref h) => efi_println!(
            entry,
            "Fastboot Transport Protocols count: {}.",
            h.handles().iter().count()
        ),
        Err(e) => efi_println!(entry, "Locate Fastboot Transport Protocols: {e}."),
    }

    let mut transport_protocols = handle_buffer
        .as_ref()
        .into_iter()
        .flat_map(|i| i.handles().iter())
        .filter_map(|handle| {
            let protocol = boot_services
                .open_protocol::<GblFastbootTransportProtocol>(*handle)
                .inspect_err(|e| efi_println!(entry, "Failed to open Fastboot Transport. {e}."))
                .inspect(|p| {
                    efi_println!(entry, "Opened Fastboot Transport. {:?}.", p.description())
                })
                .ok()?;

            match protocol.stop() {
                Err(e) if e != Error::NotStarted => Err(e),
                _ => (|| {
                    protocol.start()?;
                    Ok(EfiFastbootTransport::new(protocol))
                })(),
            }
            .inspect(|p| {
                efi_println!(entry, "Started Fastboot Channel: {:?}.", p.protocol.description())
            })
            .inspect_err(|e| efi_println!(entry, "Failed to start Fastboot Channel. {e}."))
            .ok()
        })
        .collect::<ArrayVec<_, FASTBOOT_TRANSPORTS_MAX>>();

    #[cfg(not(feature = "gbl_dev"))]
    let tcp: Option<NoOpTcp> = None;

    // This is super ugly, but the lifetimes require these objects to remain
    // on the stack so we can't put it all in a single scope gated behind the
    // "gbl_dev" feature. Instead each statement has to be individually gated.
    #[cfg(feature = "gbl_dev")]
    let ts = AtomicU64::new(0);
    #[cfg(feature = "gbl_dev")]
    let mut net: EfiGblNetwork = Default::default();
    #[cfg(feature = "gbl_dev")]
    let mut tcp = net
        .init(entry, &ts)
        .inspect(|v| {
            efi_println!(entry, "Started Fastboot over TCP");
            efi_println!(entry, "IP address:");
            v.interface().ip_addrs().iter().for_each(|v| {
                efi_println!(entry, "\t{}", v.address());
            });
        })
        .inspect_err(|e| efi_println!(entry, "Failed to start EFI network. {:?}.", e))
        .ok();
    #[cfg(feature = "gbl_dev")]
    let tcp = tcp.as_mut().map(|v| EfiFastbootTcpTransport::new(v, is_fuchsia));

    if !transport_protocols.is_empty() || tcp.is_some() {
        // LINT.IfChange
        let _ = entry
            .system_table()
            .boot_services()
            .set_watchdog_timer(Duration::ZERO, FASTBOOT_WATCHDOG_TIMER_CODE)
            .inspect(|_| efi_println!(entry, "Watchdog successfully reset for fastboot."))
            .inspect_err(|e| efi_println!(entry, "Failed to reset watchdog. {:?}.", e));
        // LINT.ThenChange(/gbl/tests/qemu/qemu_test_utils.py)
    }

    // Partition the bulk download buffer into download pool buffers (plus a dedicated `stream-fill`
    // buffer when large enough), while allowing background tasks to queue without stalling
    // `schedule_task`.
    const GBL_FB_MAX_ASYNC_TASKS: usize = 16;
    let buffers = FastbootDownloadBuffers::new(buffer);
    let mut fut = Box::pin(fb.run_with_buffers(
        &buffers,
        VecPinFut::new(GBL_FB_MAX_ASYNC_TASKS),
        &mut transport_protocols,
        tcp,
    ));
    block_on_mut(&mut fut);
}

#[cfg(test)]
mod test {
    use super::*;
    use core::cell::RefCell;

    #[test]
    fn test_vec_pin_fut_fifo_and_capacity_bound() {
        let log = RefCell::new(Vec::new());
        let mut q = VecPinFut::new(2);
        let mut dropped_created = false;

        q.add_with(|| async { log.borrow_mut().push(1) });
        q.add_with(|| async { log.borrow_mut().push(2) });
        // Third task exceeds capacity and must not even evaluate the closure.
        q.add_with(|| {
            dropped_created = true;
            async { log.borrow_mut().push(3) }
        });
        assert!(!dropped_created);

        let mut visit_order = Vec::new();
        let mut step = 0usize;
        q.for_each_remove_if(|f, _| {
            step += 1;
            visit_order.push(step);
            // Complete only the first task on this pass so task #2 shifts to index 0.
            if step == 1 {
                block_on_mut(f);
                true
            } else {
                false
            }
        });
        assert_eq!(visit_order, vec![1, 2]);
        assert_eq!(*log.borrow(), vec![1]);

        // Now one slot is free again and task #3 queues behind task #2.
        q.add_with(|| async { log.borrow_mut().push(3) });
        q.for_each_remove_if(|f, _| {
            block_on_mut(f);
            true
        });
        assert_eq!(*log.borrow(), vec![1, 2, 3]);
    }
}
