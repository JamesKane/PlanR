//! Realtek `RTL8125`/`RTL8126` 2.5/5 `GbE` `PCIe` Ethernet driver
//! (`#![forbid(unsafe_code)]`), registered on `#l` (`ether0`, `ether1`, …).
//!
//! Uses `lib/rge` for chip bring-up, MAC/PHY microcode loading, and 32-byte
//! descriptor rings. All DMA rings and packet buffers are allocated strictly
//! below 4 GiB via [`DmaBuf::alloc_below`].

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};
use regs::MmioSpace as _;
use rge::hw::{Chip, MacType, Regs};
use rge::ring::{self, Assembled, Assembler, AtomicBarriers, DESCS, MIN_FRAME, RxRing, SLOT, TxRing, WORDS, Words};
use rge::{LinkSpeed, PCI_DEVICE_RTL8125, PCI_DEVICE_RTL8125_ALT, PCI_DEVICE_RTL8126, PCI_VENDOR_REALTEK};

use crate::port::clock;
use crate::port::devether::{self, NetDevice};
use crate::port::devip;
use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::dma::{DMA_LIMIT_4G, DmaBuf, KernelMmio};
use crate::port::error::Result;
use crate::port::irq::{self, IrqGrant};
use crate::port::lock::SpinLock;
use crate::port::pci;
use crate::port::proc::{self, Rendez, Spawn};

/// Slots packed into each 32 KiB DMA chunk (`16 * 2048 = 32768`).
const SLOTS_PER_CHUNK: usize = 16;
const CHUNK_COUNT: usize = DESCS / SLOTS_PER_CHUNK;
const CHUNK_BYTES: usize = SLOTS_PER_CHUNK * SLOT;

/// Safe MMIO adapter implementing [`rge::hw::Regs`] over [`KernelMmio`].
struct RgeMmio(Arc<KernelMmio>);

impl Regs for RgeMmio {
    fn read8(&self, off: usize) -> u8 {
        self.0.read8(off).unwrap_or(u8::MAX)
    }
    fn read16(&self, off: usize) -> u16 {
        self.0.read16(off).unwrap_or(u16::MAX)
    }
    fn read32(&self, off: usize) -> u32 {
        self.0.read32(off).unwrap_or(u32::MAX)
    }
    fn write8(&self, off: usize, v: u8) {
        let _ = self.0.write8(off, v);
    }
    fn write16(&self, off: usize, v: u16) {
        let _ = self.0.write16(off, v);
    }
    fn write32(&self, off: usize, v: u32) {
        let _ = self.0.write32(off, v);
    }
    fn delay_us(&self, us: u32) {
        clock::spin_until(|| false, u64::from(us).saturating_mul(1_000));
    }
}

/// Temporary `Words` view over a [`DmaBuf`] while holding the controller lock.
struct DmaWords<'a>(RefCell<&'a mut DmaBuf>);

impl Words for DmaWords<'_> {
    fn get(&self, d: usize, w: usize) -> u32 {
        let off = (d * WORDS + w) * 4;
        let buf = self.0.borrow();
        let s = buf.as_slice();
        u32::from_le_bytes([s[off], s[off + 1], s[off + 2], s[off + 3]])
    }

    fn set(&self, d: usize, w: usize, v: u32) {
        let off = (d * WORDS + w) * 4;
        let mut buf = self.0.borrow_mut();
        buf.as_mut_slice()[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
}

fn slot_phys(chunks: &[DmaBuf], slot: usize) -> u64 {
    chunks[slot / SLOTS_PER_CHUNK].phys() + ((slot % SLOTS_PER_CHUNK) * SLOT) as u64
}

struct RgeInner {
    chip: Chip<RgeMmio>,
    rx_ring: RxRing,
    tx_ring: TxRing,
    rx_descs: DmaBuf,
    tx_descs: DmaBuf,
    rx_chunks: Vec<DmaBuf>,
    tx_chunks: Vec<DmaBuf>,
    asm: Assembler,
    rx_scratch: Vec<u8>,
    last_link: LinkSpeed,
    last_oldest_tx: Option<usize>,
    last_oldest_ns: u64,
    _irq: Option<IrqGrant>,
}

impl RgeInner {
    fn reap_tx(&mut self) -> usize {
        self.tx_descs.sync_for_cpu();
        let words = DmaWords(RefCell::new(&mut self.tx_descs));
        let mut reaped = 0usize;
        while self.tx_ring.reap(&words, &AtomicBarriers).is_some() {
            reaped += 1;
        }
        reaped
    }
}

struct RgeDev {
    unit_name: String,
    mac: [u8; 6],
    model: &'static str,
    inner: SpinLock<Option<RgeInner>>,
    in_flight: AtomicUsize,
    stopped: AtomicBool,
}

impl NetDevice for RgeDev {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn model(&self) -> &'static str {
        self.model
    }

    fn transmit(&self, frame: &[u8]) -> Result<()> {
        if frame.is_empty() || frame.len() > SLOT {
            return Err("rge frame length out of range".into());
        }
        let mut guard = self.inner.lock();
        let st = guard.as_mut().ok_or("rge detached")?;
        st.reap_tx();
        if st.tx_ring.free() == 0 {
            self.in_flight.store(st.tx_ring.in_flight(), Ordering::Release);
            return Err("rge tx ring full".into());
        }

        let slot = st.tx_ring.next();
        let padded_len = frame.len().max(MIN_FRAME);
        let chunk = &mut st.tx_chunks[slot / SLOTS_PER_CHUNK];
        let off = (slot % SLOTS_PER_CHUNK) * SLOT;
        let dst = &mut chunk.as_mut_slice()[off..off + padded_len];
        dst[..frame.len()].copy_from_slice(frame);
        if padded_len > frame.len() {
            dst[frame.len()..padded_len].fill(0);
        }
        chunk.sync_for_device();

        let bus = slot_phys(&st.tx_chunks, slot);
        #[allow(clippy::cast_possible_truncation)]
        let segs = [(bus, padded_len as u32)];
        let pushed = {
            let words = DmaWords(RefCell::new(&mut st.tx_descs));
            st.tx_ring.push(&words, &AtomicBarriers, &segs)
        };
        if pushed.is_err() {
            return Err("rge tx push failed".into());
        }
        st.tx_descs.sync_for_device();
        st.chip.kick_tx();
        self.in_flight.store(st.tx_ring.in_flight(), Ordering::Release);
        Ok(())
    }

    fn poll_rx(&self) -> Option<Vec<u8>> {
        let mut guard = self.inner.lock();
        let st = guard.as_mut()?;
        let _ = st.chip.ack();
        st.reap_tx();
        self.in_flight.store(st.tx_ring.in_flight(), Ordering::Release);

        st.rx_descs.sync_for_cpu();
        loop {
            let piece = {
                let words = DmaWords(RefCell::new(&mut st.rx_descs));
                st.rx_ring.take(&words, &AtomicBarriers)
            }?;
            let slot = piece.slot;
            let len = piece.len;
            let chunk = &mut st.rx_chunks[slot / SLOTS_PER_CHUNK];
            chunk.sync_for_cpu();
            let off = (slot % SLOTS_PER_CHUNK) * SLOT;
            st.rx_scratch[..len].copy_from_slice(&chunk.as_slice()[off..off + len]);

            // Immediately repost the consumed RX slot back to hardware.
            let bus = slot_phys(&st.rx_chunks, slot);
            {
                let words = DmaWords(RefCell::new(&mut st.rx_descs));
                RxRing::post(&words, &AtomicBarriers, slot, bus);
            }
            st.rx_descs.sync_for_device();

            match st.asm.add(&piece, &st.rx_scratch[..len]) {
                Assembled::Frame(frame) => return Some(frame),
                Assembled::More | Assembled::Dropped => {}
            }
        }
    }
}

/// Lock-free MSI/MSI-X handler: wakes `ipkproc` immediately.
fn rge_irq(_ctx: usize) {
    devip::wake_rx();
}

/// Background health + lost-doorbell watch kproc for one `rge` NIC.
///
/// Re-kicks `TXSTART` if the oldest in-flight TX descriptor has not moved for
/// more than 1 ms (workaround for lost doorbells observed on X870E
/// `RTL8125D_1`) and checks link state once per second.
fn health_kproc(dev: &RgeDev) {
    let Some(s) = proc::sleepable() else {
        return;
    };
    let wait = Rendez::new();
    let mut last_tick_ns = clock::now_ns();
    while !dev.stopped.load(Ordering::Acquire) {
        let fast = dev.in_flight.load(Ordering::Acquire) > 0;
        let sleep_ns = if fast { 1_000_000 } else { 250_000_000 };
        let _ = wait.tsleep(&s, || false, clock::now_ns().saturating_add(sleep_ns), false);
        if dev.stopped.load(Ordering::Acquire) {
            break;
        }
        let now = clock::now_ns();
        let mut guard = dev.inner.lock();
        let Some(st) = guard.as_mut() else {
            break;
        };
        if !st.chip.responding() {
            crate::println!("net: {}: device stopped responding on PCIe", dev.unit_name);
            break;
        }
        st.reap_tx();
        let in_flight = st.tx_ring.in_flight();
        dev.in_flight.store(in_flight, Ordering::Release);
        match st.tx_ring.oldest() {
            Some(oldest) => {
                if st.last_oldest_tx == Some(oldest) {
                    if now.saturating_sub(st.last_oldest_ns) >= 1_000_000 {
                        st.chip.kick_tx();
                        st.last_oldest_ns = now;
                    }
                } else {
                    st.last_oldest_tx = Some(oldest);
                    st.last_oldest_ns = now;
                }
            }
            None => {
                st.last_oldest_tx = None;
            }
        }
        if now.saturating_sub(last_tick_ns) >= 1_000_000_000 {
            last_tick_ns = now;
            let speed = LinkSpeed::from_phystat(st.chip.phystat());
            if speed != st.last_link {
                st.last_link = speed;
                if speed == LinkSpeed::Down {
                    crate::println!("net: {}: link down", dev.unit_name);
                } else {
                    crate::println!("net: {}: link up ({} Mbps)", dev.unit_name, speed.mbps());
                }
            }
        }
    }
}

struct RgeBinding {
    unit_name: String,
    dev: Arc<RgeDev>,
}

impl DriverBinding for RgeBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        self.dev.stopped.store(true, Ordering::Release);
        devether::unregister_unit(&self.unit_name);
        if let Some(inner) = self.dev.inner.lock().take() {
            let _ = inner.chip.stop();
        }
    }
}

fn alloc_chunks(owner: devtree::DeviceId) -> Result<Vec<DmaBuf>> {
    let mut chunks = Vec::with_capacity(CHUNK_COUNT);
    for _ in 0..CHUNK_COUNT {
        chunks.push(DmaBuf::alloc_below(Some(owner), CHUNK_BYTES, DMA_LIMIT_4G)?);
    }
    Ok(chunks)
}

#[allow(clippy::too_many_lines)]
fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    pci::disable_msi(pdev.addr);
    pci::enable_bus_master(pdev.addr, true);

    // Realtek RTL8125/8126 expose registers in the first memory BAR (usually BAR2).
    let bar = pdev
        .bars
        .iter()
        .find(|b| !b.is_io && b.base != 0)
        .ok_or("rge missing MMIO BAR")?;
    let sz = usize::try_from(bar.size.clamp(0x1_0000, 0x10_0000)).map_err(|_| "rge BAR size")?;
    let mmio = Arc::new(KernelMmio::map(Some(cx.id), bar.base, sz)?);

    let txcfg = mmio.read32(rge::regs::TXCFG).map_err(|_| "rge txcfg read")?;
    let Some(mac_type) = MacType::of(txcfg) else {
        crate::println!("net: {}: unknown Realtek revision {txcfg:#010x}", cx.unit_name);
        return Err("rge unsupported chip revision".into());
    };
    if !mac_type.supported() {
        crate::println!(
            "net: {}: unsupported Realtek revision {}",
            cx.unit_name,
            mac_type.name()
        );
        return Err("rge unsupported chip revision".into());
    }

    let mut chip = Chip::new(RgeMmio(Arc::clone(&mmio)), mac_type);
    chip.chip_init().map_err(|_| "rge chip_init reset timeout")?;
    let mac = chip.get_macaddr();
    chip.phy_config().map_err(|_| "rge phy_config timeout")?;

    // Descriptor rings and packet buffers strictly below 4 GiB.
    let mut rx_descs = DmaBuf::alloc_below(Some(cx.id), DESCS * WORDS * 4, DMA_LIMIT_4G)?;
    let mut tx_descs = DmaBuf::alloc_below(Some(cx.id), DESCS * WORDS * 4, DMA_LIMIT_4G)?;
    let rx_chunks = alloc_chunks(cx.id)?;
    let tx_chunks = alloc_chunks(cx.id)?;

    let mut rx_ring = RxRing::new();
    {
        let words = DmaWords(RefCell::new(&mut rx_descs));
        rx_ring.fill(&words, &AtomicBarriers, |slot| slot_phys(&rx_chunks, slot));
    }
    rx_descs.sync_for_device();

    let mut tx_ring = TxRing::new();
    {
        let words = DmaWords(RefCell::new(&mut tx_descs));
        tx_ring.init(&words);
    }
    tx_descs.sync_for_device();

    chip.configure(rx_descs.phys(), tx_descs.phys(), false);
    // Accept unicast, broadcast, and all multicast (for IPv6 NDP / mDNS).
    chip.set_filter(false, [0xffff_ffff, 0xffff_ffff]);

    // Wire 1 MSI-X (preferred) or MSI vector; fall back gracefully to polling.
    let irq_grant = match irq::alloc_msi(Some(cx.id), pdev.addr.requester_id(), 0, "rge", rge_irq, 0) {
        Ok((target, grant)) => {
            if pci::enable_msix(&pdev, 0, target).is_ok() || pci::enable_msi(pdev.addr, target).is_ok() {
                Some(grant)
            } else {
                None
            }
        }
        Err(_) => None,
    };

    chip.start();
    let link = LinkSpeed::from_phystat(chip.phystat());
    let model = mac_type.name();
    let unit_name = cx.unit_name.clone();

    let dev = Arc::new(RgeDev {
        unit_name: unit_name.clone(),
        mac,
        model,
        inner: SpinLock::new(Some(RgeInner {
            chip,
            rx_ring,
            tx_ring,
            rx_descs,
            tx_descs,
            rx_chunks,
            tx_chunks,
            asm: Assembler::default(),
            rx_scratch: alloc::vec![0u8; SLOT],
            last_link: link,
            last_oldest_tx: None,
            last_oldest_ns: 0,
            _irq: irq_grant,
        })),
        in_flight: AtomicUsize::new(0),
        stopped: AtomicBool::new(false),
    });

    let _gate = devether::register_unit(&unit_name, dev.clone());
    let dev_for_kproc = Arc::clone(&dev);
    let _ = proc::spawn(Spawn::kproc("rged"), move || health_kproc(&dev_for_kproc));

    crate::println!(
        "net: {unit_name}: rge ({model}) MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ({} Mbps)",
        mac[0],
        mac[1],
        mac[2],
        mac[3],
        mac[4],
        mac[5],
        link.mbps()
    );

    // Silence unused import warning for `ring::tx`/`ring::rx` documentation link.
    let _ = ring::CRC_LEN;

    Ok(Box::new(RgeBinding { unit_name, dev }))
}

const SPEC: DriverSpec = DriverSpec {
    name: "rge",
    naming: Naming::Indexed("ether"),
    matches: &[
        MatchEntry::Pci(PciMatch::device(PCI_VENDOR_REALTEK, PCI_DEVICE_RTL8125).with_rank(Rank::Exact)),
        MatchEntry::Pci(PciMatch::device(PCI_VENDOR_REALTEK, PCI_DEVICE_RTL8125_ALT).with_rank(Rank::Exact)),
        MatchEntry::Pci(PciMatch::device(PCI_VENDOR_REALTEK, PCI_DEVICE_RTL8126).with_rank(Rank::Exact)),
    ],
    user_tier: false,
};

/// Registers the Realtek `rge` driver with [`devmgr`].
pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}
