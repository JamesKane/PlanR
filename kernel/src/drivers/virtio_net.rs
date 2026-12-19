//! Virtio 1.x network device driver (`#![forbid(unsafe_code)]`), registered on
//! `#l` (`ether0`, `ether1`, …).

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};
use regs::MmioSpace as _;

use crate::drivers::virtio_pci::{VirtioPci, Virtqueue};
use crate::port::devether::{self, NetDevice};
use crate::port::devip;
use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::dma::DmaBuf;
use crate::port::error::Result;
use crate::port::irq::{self, IrqGrant};
use crate::port::lock::SpinLock;
use crate::port::pci;

const VIRTIO_NET_F_MAC: u32 = 1 << 5;
const VIRTIO_NET_F_STATUS: u32 = 1 << 16;

/// Size of `virtio_net_hdr_v1` (Virtio 1.2 §5.1.6).
const HDR_LEN: usize = 12;
const RX_SLOTS: usize = 16;
const RX_SLOT_BYTES: usize = 2048;

struct Inner {
    pci: VirtioPci,
    rx_vq: Virtqueue,
    tx_vq: Virtqueue,
    rx_buf: DmaBuf,
    tx_buf: DmaBuf,
}

struct VirtioNetDev {
    mac: [u8; 6],
    inner: SpinLock<Option<Inner>>,
}

impl NetDevice for VirtioNetDev {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn model(&self) -> &'static str {
        "virtio-net"
    }

    fn transmit(&self, frame: &[u8]) -> Result<()> {
        if frame.is_empty() || frame.len() + HDR_LEN > 2048 {
            return Err("virtio-net frame out of range".into());
        }
        let mut guard = self.inner.lock();
        let Inner { pci, tx_vq, tx_buf, .. } = guard.as_mut().ok_or("virtio-net detached")?;
        let slice = tx_buf.as_mut_slice();
        slice[..HDR_LEN].fill(0);
        slice[HDR_LEN..HDR_LEN + frame.len()].copy_from_slice(frame);
        tx_buf.sync_for_device();

        #[allow(clippy::cast_possible_truncation)]
        let total = (HDR_LEN + frame.len()) as u32;
        tx_vq.exec_chain(pci.notify_mmio(), &[(tx_buf.phys(), total, 0)])?;
        pci.ack_isr();
        Ok(())
    }

    fn poll_rx(&self) -> Option<Vec<u8>> {
        let mut guard = self.inner.lock();
        let Inner { pci, rx_vq, rx_buf, .. } = guard.as_mut()?;
        let (desc_idx, written) = rx_vq.poll_used()?;
        pci.ack_isr();
        rx_buf.sync_for_cpu();

        let slot = usize::from(desc_idx);
        let written = written as usize;
        let frame = if slot < RX_SLOTS && written > HDR_LEN && written <= RX_SLOT_BYTES {
            let off = slot * RX_SLOT_BYTES;
            Some(rx_buf.as_slice()[off + HDR_LEN..off + written].to_vec())
        } else {
            None
        };

        // Immediately repost the consumed RX descriptor back to the device.
        if slot < RX_SLOTS {
            let phys = rx_buf.phys() + (slot * RX_SLOT_BYTES) as u64;
            #[allow(clippy::cast_possible_truncation)]
            let _ = rx_vq.push_rx_buf(pci.notify_mmio(), desc_idx, phys, RX_SLOT_BYTES as u32);
        }
        frame
    }
}

struct VirtioNetBinding {
    unit_name: String,
    dev: Arc<VirtioNetDev>,
    /// Held so the vector is released when the binding goes.
    _irq: Option<IrqGrant>,
}

/// Lock-free MSI-X handler: a frame is waiting, so wake `ipkproc` now rather than at its next tick.
fn virtio_net_irq(_ctx: usize) {
    devip::wake_rx();
}

impl DriverBinding for VirtioNetBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        devether::unregister_unit(&self.unit_name);
        if let Some(inner) = self.dev.inner.lock().take() {
            inner.pci.reset();
        }
    }
}

fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    let vpci = VirtioPci::init(cx.id, &pdev, VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS)?;
    let mut rx_vq = vpci.setup_queue(cx.id, 0)?;
    let tx_vq = vpci.setup_queue(cx.id, 1)?;

    let mut mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    if vpci.features_lo() & VIRTIO_NET_F_MAC != 0
        && let Some(cfg) = vpci.device_cfg()
    {
        for (i, byte) in mac.iter_mut().enumerate() {
            *byte = cfg.read8(i).map_err(|_| "virtio-net mac read")?;
        }
    }

    let rx_buf = DmaBuf::alloc(Some(cx.id), RX_SLOTS * RX_SLOT_BYTES)?;
    let tx_buf = DmaBuf::alloc(Some(cx.id), 4096)?;
    // One MSI-X vector for receive; transmit completes by polling. Without it receive waits for
    // `ipkproc`'s tick.
    let irq_grant = match irq::alloc_msi(
        Some(cx.id),
        pdev.addr.requester_id(),
        0,
        "virtio-net",
        virtio_net_irq,
        0,
    ) {
        Ok((target, grant)) if pci::enable_msix(&pdev, 0, target).is_ok() && vpci.set_queue_vector(0, 0) => Some(grant),
        _ => None,
    };
    vpci.set_driver_ok()?;

    // Pre-populate RX ring with device-writable buffers.
    let nslots = RX_SLOTS.min(usize::from(rx_vq.size()));
    for slot in 0..nslots {
        let phys = rx_buf.phys() + (slot * RX_SLOT_BYTES) as u64;
        #[allow(clippy::cast_possible_truncation)]
        rx_vq.push_rx_buf(vpci.notify_mmio(), slot as u16, phys, RX_SLOT_BYTES as u32)?;
    }

    let dev = Arc::new(VirtioNetDev {
        mac,
        inner: SpinLock::new(Some(Inner {
            pci: vpci,
            rx_vq,
            tx_vq,
            rx_buf,
            tx_buf,
        })),
    });
    let unit_name = cx.unit_name.clone();
    let _gate = devether::register_unit(&unit_name, dev.clone());
    crate::println!(
        "net: {unit_name}: virtio-net MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0],
        mac[1],
        mac[2],
        mac[3],
        mac[4],
        mac[5]
    );
    Ok(Box::new(VirtioNetBinding {
        unit_name,
        dev,
        _irq: irq_grant,
    }))
}

const SPEC: DriverSpec = DriverSpec {
    name: "virtio-net",
    naming: Naming::Indexed("ether"),
    matches: &[
        MatchEntry::Pci(PciMatch::device(0x1af4, 0x1041).with_rank(Rank::Exact)),
        MatchEntry::Pci(PciMatch::device(0x1af4, 0x1000).with_rank(Rank::Default)),
    ],
    user_tier: false,
};

/// Registers the `virtio-net` driver with [`devmgr`].
pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}

pub(crate) mod ktests {
    use crate::port::{
        clock, devether, devmgr,
        ktest::{Fail, TestResult},
        pci,
    };

    /// Builds a 42-byte Ethernet ARP Who-Has request targeting `target_ip`.
    fn build_arp_request(src_mac: [u8; 6], src_ip: [u8; 4], target_ip: [u8; 4]) -> [u8; 42] {
        let mut f = [0u8; 42];
        f[0..6].fill(0xff); // broadcast dst
        f[6..12].copy_from_slice(&src_mac);
        f[12..14].copy_from_slice(&0x0806u16.to_be_bytes()); // ARP
        f[14..16].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
        f[16..18].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
        f[18] = 6; // HLEN
        f[19] = 4; // PLEN
        f[20..22].copy_from_slice(&1u16.to_be_bytes()); // Request
        f[22..28].copy_from_slice(&src_mac);
        f[28..32].copy_from_slice(&src_ip);
        f[38..42].copy_from_slice(&target_ip);
        f
    }

    fn exchange_arp_with_slirp(unit: &devether::NetUnit) -> Result<(), &'static str> {
        let req = build_arp_request(unit.mac, [10, 0, 2, 15], [10, 0, 2, 2]);
        unit.transmit(&req).map_err(|_| "virtio-net ARP TX failed")?;
        let deadline = clock::now_ns().saturating_add(2_000_000_000);
        while clock::now_ns() < deadline {
            if let Some(frame) = unit.poll_rx_raw()
                && frame.len() >= 42
                && frame[12..14] == 0x0806u16.to_be_bytes()
                && frame[20..22] == 2u16.to_be_bytes()
                && frame[28..32] == [10, 0, 2, 2]
            {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err("virtio-net timed out waiting for SLIRP ARP reply")
    }

    pub(crate) fn virtio_net_arp_and_reset() -> TestResult {
        let Some(gate) = devether::get_unit("ether0") else {
            return Err(Fail::Skipped("no virtio-net device attached"));
        };
        {
            let unit = gate.enter().map_err(|_| "ether0 gate closed")?;
            if unit.model() != "virtio-net" {
                return Err(Fail::Skipped("ether0 is not virtio-net"));
            }
            exchange_arp_with_slirp(&unit)?;
        }

        let vnet_id = pci::all_devices()
            .into_iter()
            .find(|d| d.vendor == 0x1af4 && (d.device == 0x1000 || d.device == 0x1041))
            .map(|d| d.id)
            .ok_or("virtio-net PCI node not found")?;
        for _ in 0..2 {
            devmgr::reset(vnet_id).map_err(|_| "virtio-net reset failed")?;
        }
        if gate.enter().is_ok() {
            return Err("old ether0 gate still open after reset".into());
        }
        drop(gate);

        let gate2 = devether::get_unit("ether0").ok_or("ether0 missing after reset")?;
        let unit2 = gate2.enter().map_err(|_| "ether0 gate closed after reset")?;
        exchange_arp_with_slirp(&unit2)?;
        Ok(())
    }
}
