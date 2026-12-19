//! `xHCI` USB 3.x host controller driver (`#![forbid(unsafe_code)]`), attaching
//! via `PCIe` (class `0x0c_03_30`) or ACPI (`PNP0D10`) and exposing USB
//! endpoints on `#u/usb/epN.M`.

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, fence};

use devtree::{DeviceId, DriverSpec, MatchEntry, Naming, PciMatch, Rank, Resource};
use regs::MmioSpace as _;

use crate::port::clock;
use crate::port::devmgr::{self, AttachCx, DriverBinding, Gate, StopCx};
use crate::port::devusb::{self, EpKind, UsbEndpoint, UsbEndpointOps};
use crate::port::dma::{DmaBuf, KernelMmio};
use crate::port::error::Result;
use crate::port::irq::{self, IntxMember, PciIrq};
use crate::port::lock::SpinLock;
use crate::port::pci;
use crate::port::proc::{self, Rendez, Sleepable, Spawn};

const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEV: u32 = 11;
const TRB_CONFIG_EP: u32 = 12;
const TRB_EVAL_CTX: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_STOP_EP: u32 = 15;
const TRB_SET_TR_DEQ: u32 = 16;
const TRB_EVT_TRANSFER: u32 = 32;
const TRB_EVT_CMD_COMP: u32 = 33;

const CC_SUCCESS: u32 = 1;
const CC_SHORT_PKT: u32 = 13;

const RING_TRBS: usize = 256;
const MAX_HUB_DEPTH: u8 = 3;
const POLL_INTERVAL_NS: u64 = 200_000_000;

/// A controller's interrupt wakeup, in a static slot so that the MSI handler (which gets one
/// word of context) needs no lock and no pointer. `pending` is the kproc's wake condition.
struct IrqSlot {
    pending: AtomicBool,
    wait: Rendez,
}

const MAX_IRQ_SLOTS: usize = 16;
static IRQ_SLOTS: [IrqSlot; MAX_IRQ_SLOTS] = [const {
    IrqSlot {
        pending: AtomicBool::new(false),
        wait: Rendez::new(),
    }
}; MAX_IRQ_SLOTS];
static NEXT_IRQ_SLOT: AtomicUsize = AtomicUsize::new(0);

/// MSI handler: only says an event is waiting. The kproc acknowledges the controller.
fn xhci_irq(slot: usize) {
    if let Some(s) = IRQ_SLOTS.get(slot) {
        s.pending.store(true, Ordering::Release);
        s.wait.wakeup_all();
    }
}

const USBCMD_RS: u32 = 1 << 0;
const USBCMD_HCRST: u32 = 1 << 1;
const USBSTS_HCH: u32 = 1 << 0;
const USBSTS_EINT: u32 = 1 << 3;
const USBCMD_INTE: u32 = 1 << 2;
const IMAN_IP: u32 = 1 << 0;
const IMAN_IE: u32 = 1 << 1;
const USBSTS_CNR: u32 = 1 << 11;

const PORTSC_CCS: u32 = 1 << 0;
const PORTSC_PED: u32 = 1 << 1;
const PORTSC_PR: u32 = 1 << 4;
const PORTSC_PP: u32 = 1 << 9;
const PORTSC_CSC: u32 = 1 << 17;
const PORTSC_PEC: u32 = 1 << 18;
const PORTSC_WRC: u32 = 1 << 19;
const PORTSC_OCC: u32 = 1 << 20;
const PORTSC_PRC: u32 = 1 << 21;
const PORTSC_PLC: u32 = 1 << 22;
const PORTSC_CEC: u32 = 1 << 23;
const PORTSC_W1C: u32 = PORTSC_CSC | PORTSC_PEC | PORTSC_WRC | PORTSC_OCC | PORTSC_PRC | PORTSC_PLC | PORTSC_CEC;

/// Failed interrupt transfers logged so far (capped, so a dead device cannot flood the log).
static INTR_ERRS: AtomicU32 = AtomicU32::new(0);
/// Interrupt completions logged so far, whatever their code (capped).
static INTR_EVENTS: AtomicU32 = AtomicU32::new(0);

/// Chatty USB diagnostics, off: the first interrupt completions, a silent interrupt endpoint,
/// full-speed EP0 packet-size updates, and the EP0 dump with its stop/reset/set-dequeue recovery
/// after a control timeout. Turn on to debug a device on a board with only a serial cable.
const USB_DEBUG: bool = false;

/// Global unique USB device numbering across all xHCI controllers (`ep{id}.M`).
static NEXT_USB_DEV: AtomicU32 = AtomicU32::new(1);

fn wait_ms(timeout_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = clock::now_ns().saturating_add(timeout_ms.saturating_mul(1_000_000));
    loop {
        if cond() {
            return true;
        }
        if clock::now_ns() >= deadline {
            return cond();
        }
        core::hint::spin_loop();
    }
}

struct TrbRing {
    buf: DmaBuf,
    enq: usize,
    cycle: u32,
}

impl TrbRing {
    fn alloc(owner: DeviceId) -> Result<Self> {
        let mut buf = DmaBuf::alloc(Some(owner), RING_TRBS * 16)?;
        // Last slot is a Link TRB wrapping back to slot 0 with Toggle Cycle.
        let link_off = (RING_TRBS - 1) * 16;
        let phys = buf.phys();
        let s = buf.as_mut_slice();
        s[link_off..link_off + 8].copy_from_slice(&phys.to_le_bytes());
        s[link_off + 8..link_off + 12].copy_from_slice(&0u32.to_le_bytes());
        let ctrl = (TRB_LINK << 10) | (1 << 1); // Toggle Cycle; cycle bit written on wrap
        s[link_off + 12..link_off + 16].copy_from_slice(&ctrl.to_le_bytes());
        buf.sync_for_device();
        Ok(Self { buf, enq: 0, cycle: 1 })
    }

    fn phys(&self) -> u64 {
        self.buf.phys()
    }

    fn push(&mut self, param: u64, status: u32, ctrl: u32) {
        let off = self.enq * 16;
        let s = self.buf.as_mut_slice();
        s[off..off + 8].copy_from_slice(&param.to_le_bytes());
        s[off + 8..off + 12].copy_from_slice(&status.to_le_bytes());
        s[off + 12..off + 16].copy_from_slice(&((ctrl & !1) | self.cycle).to_le_bytes());
        self.enq += 1;
        if self.enq == RING_TRBS - 1 {
            // Update Link TRB cycle bit and toggle producer cycle state.
            let link_off = (RING_TRBS - 1) * 16;
            let link_ctrl = (TRB_LINK << 10) | (1 << 1) | self.cycle;
            s[link_off + 12..link_off + 16].copy_from_slice(&link_ctrl.to_le_bytes());
            self.enq = 0;
            self.cycle ^= 1;
        }
        self.buf.sync_for_device();
    }
}

/// The endpoint context at byte `off` of a device context: its state (the low 3 bits of the
/// first word) and its TR dequeue pointer.
fn endpoint_state(dev_ctx: &DmaBuf, off: usize) -> (u32, u64) {
    dev_ctx.sync_for_cpu();
    let bytes = dev_ctx.as_slice();
    let word = |at: usize| {
        u32::from_le_bytes([
            bytes[off + at],
            bytes[off + at + 1],
            bytes[off + at + 2],
            bytes[off + at + 3],
        ])
    };
    (word(0) & 7, u64::from(word(8)) | (u64::from(word(12)) << 32))
}

struct IntrEp {
    dci: u8,
    max_pkt: u16,
    ring: TrbRing,
    buf: DmaBuf,
    armed: bool,
    armed_len: usize,
    /// When the transfer was armed (ns), and whether its silence has been logged.
    armed_at: u64,
    warned: bool,
    queue: VecDeque<Vec<u8>>,
}

struct RootPortState {
    present: bool,
    slot: Option<u8>,
}

struct SlotState {
    dev_id: u32,
    speed: u8,
    max_pkt0: u16,
    root_port: u8,
    route_string: u32,
    tt_hub_slot: u8,
    tt_port: u8,
    max_dci: u8,
    hub_ports: u8,
    hub_depth: u8,
    hub_children: BTreeMap<u8, u8>,
    hub_port_present: BTreeMap<u8, bool>,
    ep_names: Vec<String>,
    dev_ctx: DmaBuf,
    in_ctx: DmaBuf,
    ep0_ring: TrbRing,
    data_buf: DmaBuf,
    intr_eps: BTreeMap<u8, IntrEp>,
}

struct Controller {
    owner: DeviceId,
    unit_name: String,
    mmio: KernelMmio,
    op_off: usize,
    rt_off: usize,
    db_off: usize,
    ctx_sz: usize,
    max_ports: usize,
    root_ports: Vec<RootPortState>,
    dcbaa: DmaBuf,
    _scratch_arr: Option<DmaBuf>,
    _scratch_pages: Vec<DmaBuf>,
    cmd_ring: TrbRing,
    evt_ring: DmaBuf,
    erst: DmaBuf,
    evt_deq: usize,
    evt_cycle: u32,
    pending_cmd: VecDeque<(u64, u32, u32)>,
    pending_ep0: BTreeMap<u8, VecDeque<(u64, u32, u32)>>,
    slots: BTreeMap<u8, SlotState>,
    published_eps: Vec<String>,
}

impl Controller {
    fn op_r32(&self, off: usize) -> Result<u32> {
        self.mmio
            .read32(self.op_off + off)
            .map_err(|_| "xhci op read failed".into())
    }

    fn op_w32(&self, off: usize, val: u32) -> Result<()> {
        self.mmio
            .write32(self.op_off + off, val)
            .map_err(|_| "xhci op write failed".into())
    }

    /// Clears the interrupter's pending bit and USBSTS.EINT (both write-1-to-clear) so the next
    /// event raises the MSI again. Harmless when interrupts are off.
    fn ack_interrupt(&self) {
        let _ = self.op_w32(0x04, USBSTS_EINT);
        let _ = self.rt_w32(0x20, IMAN_IP | IMAN_IE);
    }

    fn op_w64(&self, off: usize, val: u64) -> Result<()> {
        #[allow(clippy::cast_possible_truncation)]
        {
            self.op_w32(off, val as u32)?;
            self.op_w32(off + 4, (val >> 32) as u32)
        }
    }

    fn rt_w32(&self, off: usize, val: u32) -> Result<()> {
        self.mmio
            .write32(self.rt_off + off, val)
            .map_err(|_| "xhci rt write failed".into())
    }

    fn rt_w64(&self, off: usize, val: u64) -> Result<()> {
        #[allow(clippy::cast_possible_truncation)]
        {
            self.rt_w32(off, val as u32)?;
            self.rt_w32(off + 4, (val >> 32) as u32)
        }
    }

    fn ring_db(&self, slot: u8, target: u32) -> Result<()> {
        fence(Ordering::SeqCst);
        self.mmio
            .write32(self.db_off + usize::from(slot) * 4, target)
            .map_err(|_| "xhci doorbell write failed".into())
    }

    /// Drains all ready events from the event ring without blocking, routing
    /// command completions, EP0 transfer completions, and interrupt IN packets
    /// to their respective queues.
    fn drain_events(&mut self) -> Result<()> {
        for _ in 0..RING_TRBS {
            self.evt_ring.sync_for_cpu();
            let off = self.evt_deq * 16;
            let s = self.evt_ring.as_slice();
            let ctrl = u32::from_le_bytes([s[off + 12], s[off + 13], s[off + 14], s[off + 15]]);
            if (ctrl & 1) != self.evt_cycle {
                break;
            }
            let param = u64::from_le_bytes([
                s[off],
                s[off + 1],
                s[off + 2],
                s[off + 3],
                s[off + 4],
                s[off + 5],
                s[off + 6],
                s[off + 7],
            ]);
            let status = u32::from_le_bytes([s[off + 8], s[off + 9], s[off + 10], s[off + 11]]);
            let ty = (ctrl >> 10) & 0x3f;
            #[allow(clippy::cast_possible_truncation)]
            let slot_id = ((ctrl >> 24) & 0xff) as u8;
            #[allow(clippy::cast_possible_truncation)]
            let ep_dci = ((ctrl >> 16) & 0x1f) as u8;

            self.evt_deq += 1;
            if self.evt_deq == RING_TRBS {
                self.evt_deq = 0;
                self.evt_cycle ^= 1;
            }
            let erdp = (self.evt_ring.phys() + (self.evt_deq * 16) as u64) | (1 << 3);
            self.rt_w64(0x20 + 0x18, erdp)?;

            match ty {
                TRB_EVT_CMD_COMP => {
                    self.pending_cmd.push_back((param, status, ctrl));
                }
                TRB_EVT_TRANSFER if ep_dci == 1 => {
                    self.pending_ep0
                        .entry(slot_id)
                        .or_default()
                        .push_back((param, status, ctrl));
                }
                TRB_EVT_TRANSFER if ep_dci > 1 => {
                    let ep_num = ep_dci / 2;
                    if let Some(slot) = self.slots.get_mut(&slot_id)
                        && let Some(ep) = slot.intr_eps.get_mut(&ep_num)
                    {
                        ep.armed = false;
                        let cc = (status >> 24) & 0xff;
                        if USB_DEBUG && INTR_EVENTS.fetch_add(1, Ordering::Relaxed) < 12 {
                            ep.buf.sync_for_cpu();
                            crate::println!(
                                "usb: slot {slot_id} ep dci {ep_dci}: interrupt event, completion code {cc}, residual {} of {} bytes, buffer {:02x?}",
                                status & 0x00ff_ffff,
                                ep.armed_len,
                                &ep.buf.as_slice()[..ep.armed_len.min(16)]
                            );
                        }
                        if cc == CC_SUCCESS || cc == CC_SHORT_PKT {
                            let residual = (status & 0x00ff_ffff) as usize;
                            let got = ep.armed_len.saturating_sub(residual);
                            if got > 0 && ep.queue.len() < 32 {
                                ep.buf.sync_for_cpu();
                                ep.queue.push_back(ep.buf.as_slice()[..got].to_vec());
                            }
                        } else if INTR_ERRS.fetch_add(1, Ordering::Relaxed) < 16 {
                            // An error on an interrupt endpoint halts it (a babble, a stall,
                            // a transaction error), and nothing here resets it: say so, since
                            // otherwise the device just goes quiet.
                            crate::println!(
                                "usb: slot {slot_id} ep dci {ep_dci}: interrupt transfer failed, completion code {cc} \
                                 (armed {} bytes, max packet {})",
                                ep.armed_len,
                                ep.max_pkt
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn run_cmd(&mut self, param: u64, status: u32, ctrl: u32) -> Result<(u32, u8)> {
        self.pending_cmd.clear();
        self.cmd_ring.push(param, status, ctrl);
        self.ring_db(0, 0)?;
        let deadline = clock::now_ns().saturating_add(250_000_000);
        let ev = loop {
            self.drain_events()?;
            if let Some(ev) = self.pending_cmd.pop_front() {
                break ev;
            }
            if clock::now_ns() >= deadline {
                return Err("xhci command timeout".into());
            }
            core::hint::spin_loop();
        };
        let cc = (ev.1 >> 24) & 0xff;
        #[allow(clippy::cast_possible_truncation)]
        let slot = ((ev.2 >> 24) & 0xff) as u8;
        if cc != CC_SUCCESS {
            return Err("xhci command completion error".into());
        }
        Ok((cc, slot))
    }

    fn write_ctx_dw(ctx: &mut DmaBuf, idx: usize, ctx_sz: usize, dw: usize, val: u32) {
        let off = idx * ctx_sz + dw * 4;
        ctx.as_mut_slice()[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    #[allow(clippy::too_many_arguments)]
    fn write_slot_ctx(
        ctx: &mut DmaBuf,
        ctx_sz: usize,
        entries: u8,
        speed: u8,
        root_port: u8,
        route_string: u32,
        tt_hub_slot: u8,
        tt_port: u8,
        hub_ports: u8,
    ) {
        let hub_bit = if hub_ports > 0 { 1u32 << 26 } else { 0 };
        let dw0 = (u32::from(entries) << 27) | hub_bit | (u32::from(speed) << 20) | (route_string & 0x000f_ffff);
        let dw1 = (u32::from(hub_ports) << 24) | (u32::from(root_port) << 16);
        let dw2 = if tt_hub_slot != 0 {
            (u32::from(tt_port) << 8) | u32::from(tt_hub_slot)
        } else {
            0
        };
        Self::write_ctx_dw(ctx, 1, ctx_sz, 0, dw0);
        Self::write_ctx_dw(ctx, 1, ctx_sz, 1, dw1);
        Self::write_ctx_dw(ctx, 1, ctx_sz, 2, dw2);
    }

    fn check_slot_dev(&self, slot_id: u8, dev_id: u32) -> Result<()> {
        match self.slots.get(&slot_id) {
            Some(st) if st.dev_id == dev_id => Ok(()),
            _ => Err("xhci device detached".into()),
        }
    }

    fn disable_slot_hw(&mut self, slot_id: u8) {
        let _ = self.run_cmd(0, 0, (u32::from(slot_id) << 24) | (TRB_DISABLE_SLOT << 10));
        let d_off = usize::from(slot_id) * 8;
        self.dcbaa.as_mut_slice()[d_off..d_off + 8].fill(0);
        self.dcbaa.sync_for_device();
    }

    fn address_device(
        &mut self,
        speed: u8,
        root_port: u8,
        route_string: u32,
        tt_hub_slot: u8,
        tt_port: u8,
    ) -> Result<u8> {
        let max_pkt0: u16 = match speed {
            3 => 64,  // High Speed
            4 => 512, // SuperSpeed
            _ => 8,   // Low Speed / Full Speed initial EP0 max packet
        };

        let (_, slot_id) = self.run_cmd(0, 0, TRB_ENABLE_SLOT << 10)?;
        if slot_id == 0 {
            return Err("xhci returned slot 0".into());
        }

        let init = (|| -> Result<(DmaBuf, DmaBuf, TrbRing, DmaBuf)> {
            let dev_ctx = DmaBuf::alloc(Some(self.owner), 4096)?;
            let mut in_ctx = DmaBuf::alloc(Some(self.owner), 4096)?;
            let ep0_ring = TrbRing::alloc(self.owner)?;
            let data_buf = DmaBuf::alloc(Some(self.owner), 4096)?;

            let d_off = usize::from(slot_id) * 8;
            self.dcbaa.as_mut_slice()[d_off..d_off + 8].copy_from_slice(&dev_ctx.phys().to_le_bytes());
            self.dcbaa.sync_for_device();

            // Input Control Context (idx 0): Add Slot (bit 0) + EP0 (bit 1).
            Self::write_ctx_dw(&mut in_ctx, 0, self.ctx_sz, 1, 0x3);
            Self::write_slot_ctx(
                &mut in_ctx,
                self.ctx_sz,
                1,
                speed,
                root_port,
                route_string,
                tt_hub_slot,
                tt_port,
                0,
            );
            // EP0 Context (idx 2, DCI 1): CErr=3, EPType=4 (Control), MaxPacketSize.
            Self::write_ctx_dw(
                &mut in_ctx,
                2,
                self.ctx_sz,
                1,
                (3 << 1) | (4 << 3) | (u32::from(max_pkt0) << 16),
            );
            let tr_deq = ep0_ring.phys() | 1;
            #[allow(clippy::cast_possible_truncation)]
            {
                Self::write_ctx_dw(&mut in_ctx, 2, self.ctx_sz, 2, tr_deq as u32);
                Self::write_ctx_dw(&mut in_ctx, 2, self.ctx_sz, 3, (tr_deq >> 32) as u32);
            }
            Self::write_ctx_dw(&mut in_ctx, 2, self.ctx_sz, 4, 8);
            in_ctx.sync_for_device();

            self.run_cmd(in_ctx.phys(), 0, (u32::from(slot_id) << 24) | (TRB_ADDRESS_DEV << 10))?;
            Ok((dev_ctx, in_ctx, ep0_ring, data_buf))
        })();

        let (dev_ctx, in_ctx, ep0_ring, data_buf) = match init {
            Ok(v) => v,
            Err(e) => {
                self.disable_slot_hw(slot_id);
                return Err(e);
            }
        };

        let dev_id = NEXT_USB_DEV.fetch_add(1, Ordering::Relaxed);
        self.slots.insert(
            slot_id,
            SlotState {
                dev_id,
                speed,
                max_pkt0,
                root_port,
                route_string,
                tt_hub_slot,
                tt_port,
                max_dci: 1,
                hub_ports: 0,
                hub_depth: 0,
                hub_children: BTreeMap::new(),
                hub_port_present: BTreeMap::new(),
                ep_names: Vec::new(),
                dev_ctx,
                in_ctx,
                ep0_ring,
                data_buf,
                intr_eps: BTreeMap::new(),
            },
        );
        Ok(slot_id)
    }

    /// For Full-Speed devices, probes the initial 8-byte device descriptor and
    /// updates EP0 `MaxPacketSize` via `Evaluate Context` when `bMaxPacketSize0`
    /// is 16, 32, or 64 (xHCI §4.3).
    fn maybe_update_ep0_mps(&mut self, slot_id: u8) {
        let Some((speed, cur_mps)) = self.slots.get(&slot_id).map(|s| (s.speed, s.max_pkt0)) else {
            return;
        };
        if speed != 1 {
            return;
        }
        let mut dev8 = [0u8; 8];
        let Ok(n) = self.control_xfer(slot_id, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 8, 0x00], &mut dev8) else {
            return;
        };
        if n < 8 || dev8[1] != 1 {
            return;
        }
        let actual_mps = u16::from(dev8[7]);
        if USB_DEBUG {
            crate::println!(
                "usb: {}: slot {slot_id}: full-speed device, bMaxPacketSize0 {actual_mps}, controller has {cur_mps}",
                self.unit_name
            );
        }
        if !matches!(actual_mps, 16 | 32 | 64) || actual_mps == cur_mps {
            return;
        }
        let in_ctx_phys = {
            let Some(st) = self.slots.get_mut(&slot_id) else {
                return;
            };
            st.in_ctx.as_mut_slice().fill(0);
            // Input Control Context: Add EP0 (bit 1).
            Self::write_ctx_dw(&mut st.in_ctx, 0, self.ctx_sz, 1, 0x2);
            Self::write_ctx_dw(
                &mut st.in_ctx,
                2,
                self.ctx_sz,
                1,
                (3 << 1) | (4 << 3) | (u32::from(actual_mps) << 16),
            );
            st.in_ctx.sync_for_device();
            st.in_ctx.phys()
        };
        match self.run_cmd(in_ctx_phys, 0, (u32::from(slot_id) << 24) | (TRB_EVAL_CTX << 10)) {
            Ok((cc, _)) => {
                if USB_DEBUG {
                    crate::println!(
                        "usb: {}: slot {slot_id}: evaluate context for ep0 max packet {actual_mps}: {cc:?}",
                        self.unit_name
                    );
                }
                if let Some(st) = self.slots.get_mut(&slot_id) {
                    st.max_pkt0 = actual_mps;
                }
            }
            Err(e) => crate::println!(
                "usb: {}: slot {slot_id}: evaluate context for ep0 max packet failed: {e}",
                self.unit_name
            ),
        }
    }

    /// Recursively tears down `slot_id` and any downstream hub children:
    /// issues `Disable Slot`, clears `DCBAA`, drops slot DMA buffers, and
    /// unpublishes all `#u/usb` endpoints into `gates` so the caller can close
    /// the gates after releasing the controller lock.
    fn teardown_slot(&mut self, slot_id: u8, gates: &mut Vec<Arc<Gate<UsbEndpoint>>>) {
        let children: Vec<u8> = self
            .slots
            .get_mut(&slot_id)
            .map(|st| core::mem::take(&mut st.hub_children).into_values().collect())
            .unwrap_or_default();
        for child in children {
            self.teardown_slot(child, gates);
        }

        self.pending_ep0.remove(&slot_id);
        self.disable_slot_hw(slot_id);

        if let Some(st) = self.slots.remove(&slot_id) {
            crate::println!("usb: {}: detached ep{}.0", self.unit_name, st.dev_id);
            for name in &st.ep_names {
                self.published_eps.retain(|e| e != name);
                if let Some(gate) = devusb::take_ep(name) {
                    gates.push(gate);
                }
            }
        }
    }

    fn clear_hub_port_changes(&mut self, hub_slot: u8, hub_port: u8, port_change: u16) {
        let mut empty = [];
        // C_PORT_CONNECTION (16), C_PORT_ENABLE (17), C_PORT_RESET (20)
        for (bit, feature) in [(0x0001u16, 16u8), (0x0002, 17), (0x0010, 20)] {
            if port_change & bit != 0 {
                let _ = self.control_xfer(
                    hub_slot,
                    [0x23, 0x01, feature, 0x00, hub_port, 0x00, 0x00, 0x00],
                    &mut empty,
                );
            }
        }
    }

    /// After a control transfer produced no event: says what the controller thinks EP0 is doing
    /// (state and dequeue pointer from the output device context, against this ring's enqueue
    /// pointer), then stops the endpoint and points its dequeue pointer at the ring's enqueue
    /// pointer, so the stuck transfer does not hold up every request after it. A device that
    /// `NAK`s for ever gives no event, and nothing else would clear the transfer.
    fn recover_ep0(&mut self, slot_id: u8) {
        let ctx_sz = self.ctx_sz;
        let Some(slot) = self.slots.get(&slot_id) else {
            return;
        };
        let (state, dequeue) = endpoint_state(&slot.dev_ctx, ctx_sz);
        let ring = slot.ep0_ring.phys();
        let (enq, cycle) = (slot.ep0_ring.enq, slot.ep0_ring.cycle);
        let usbsts = self.op_r32(0x04).unwrap_or(u32::MAX);
        // The root port this device hangs off: a status change during a transfer (the port
        // reset or the link bouncing) would leave the device not answering the data stage.
        let root_port = usize::from(slot.root_port).saturating_sub(1);
        let portsc = self.op_r32(0x400 + root_port * 0x10).unwrap_or(u32::MAX);
        crate::println!(
            "usb: {}: slot {slot_id}: ep0 state {state} dequeue {dequeue:x}, ring {ring:x} enqueue {:x} cycle {cycle}, USBSTS {usbsts:08x}, PORTSC {portsc:08x}",
            self.unit_name,
            ring + (enq as u64) * 16
        );
        let base = u32::from(slot_id) << 24 | 1 << 16;
        let r1 = self.run_cmd(0, 0, base | (TRB_STOP_EP << 10));
        let r2 = self.run_cmd(0, 0, base | (TRB_RESET_EP << 10));
        let deq = (ring + (enq as u64) * 16) | u64::from(cycle);
        let r3 = self.run_cmd(deq, 0, base | (TRB_SET_TR_DEQ << 10));
        crate::println!(
            "usb: {}: slot {slot_id}: ep0 recovery: stop {}, reset {}, set dequeue {}",
            self.unit_name,
            if r1.is_ok() { "ok" } else { "failed" },
            if r2.is_ok() { "ok" } else { "failed" },
            if r3.is_ok() { "ok" } else { "failed" }
        );
    }

    fn control_xfer(&mut self, slot_id: u8, setup: [u8; 8], data: &mut [u8]) -> Result<usize> {
        let is_in = (setup[0] & 0x80) != 0;
        let wlen = usize::from(u16::from_le_bytes([setup[6], setup[7]]));
        let xfer_len = wlen.min(data.len()).min(4096);

        if let Some(q) = self.pending_ep0.get_mut(&slot_id) {
            q.clear();
        }
        let slot = self.slots.get_mut(&slot_id).ok_or("xhci unknown slot")?;
        let trt: u32 = if xfer_len == 0 {
            0
        } else if is_in {
            3
        } else {
            2
        };
        let setup_u64 = u64::from_le_bytes(setup);
        slot.ep0_ring
            .push(setup_u64, 8, (trt << 16) | (TRB_SETUP << 10) | (1 << 6));

        if xfer_len > 0 {
            if !is_in {
                slot.data_buf.as_mut_slice()[..xfer_len].copy_from_slice(&data[..xfer_len]);
            }
            slot.data_buf.sync_for_device();
            let dir_bit = if is_in { 1 << 16 } else { 0 };
            #[allow(clippy::cast_possible_truncation)]
            slot.ep0_ring
                .push(slot.data_buf.phys(), xfer_len as u32, dir_bit | (TRB_DATA << 10));
        }
        // Status stage direction is opposite of data stage (IN if no data or OUT).
        let status_dir = if xfer_len > 0 && is_in { 0 } else { 1 << 16 };
        slot.ep0_ring.push(0, 0, status_dir | (TRB_STATUS << 10) | (1 << 5));

        self.ring_db(slot_id, 1)?;
        let deadline = clock::now_ns().saturating_add(500_000_000);
        let ev = loop {
            self.drain_events()?;
            if let Some(q) = self.pending_ep0.get_mut(&slot_id)
                && let Some(ev) = q.pop_front()
            {
                break ev;
            }
            if clock::now_ns() >= deadline {
                crate::println!(
                    "usb: {}: slot {slot_id}: control transfer timed out, no event (setup {setup:02x?}, ep0 max packet {})",
                    self.unit_name,
                    self.slots.get(&slot_id).map_or(0, |s| s.max_pkt0)
                );
                if USB_DEBUG {
                    self.recover_ep0(slot_id);
                }
                return Err("xhci control transfer timeout".into());
            }
            core::hint::spin_loop();
        };
        let cc = (ev.1 >> 24) & 0xff;
        if cc != CC_SUCCESS && cc != CC_SHORT_PKT {
            crate::println!(
                "usb: {}: slot {slot_id}: control transfer failed, completion code {cc} (setup {setup:02x?})",
                self.unit_name
            );
            return Err("xhci control transfer failed".into());
        }
        let residual = (ev.1 & 0x00ff_ffff) as usize;
        let got = xfer_len.saturating_sub(residual);
        if is_in && got > 0 {
            let slot = self.slots.get(&slot_id).ok_or("xhci unknown slot")?;
            slot.data_buf.sync_for_cpu();
            data[..got].copy_from_slice(&slot.data_buf.as_slice()[..got]);
        }
        Ok(got)
    }

    fn open_intr_in(&mut self, slot_id: u8, ep_num: u8, max_pkt: u16, interval: u8) -> Result<u8> {
        let dci = ep_num * 2 + 1; // Interrupt IN DCI
        let owner = self.owner;
        let ctx_sz = self.ctx_sz;

        let ring = TrbRing::alloc(owner)?;
        let buf = DmaBuf::alloc(Some(owner), 4096)?;
        let tr_deq = ring.phys() | 1;

        let in_ctx_phys = {
            let slot = self.slots.get_mut(&slot_id).ok_or("xhci unknown slot")?;
            slot.in_ctx.as_mut_slice().fill(0);
            // Add Slot (bit 0) and this endpoint (bit dci).
            Self::write_ctx_dw(&mut slot.in_ctx, 0, ctx_sz, 1, 1 | (1 << u32::from(dci)));
            slot.max_dci = slot.max_dci.max(dci);
            Self::write_slot_ctx(
                &mut slot.in_ctx,
                ctx_sz,
                slot.max_dci,
                slot.speed,
                slot.root_port,
                slot.route_string,
                slot.tt_hub_slot,
                slot.tt_port,
                slot.hub_ports,
            );
            // Endpoint Context at index (1 + dci): Interrupt IN (type 7).
            let ep_idx = 1 + usize::from(dci);
            let xhci_interval = u32::from(interval.clamp(3, 10));
            Self::write_ctx_dw(&mut slot.in_ctx, ep_idx, ctx_sz, 0, xhci_interval << 16);
            Self::write_ctx_dw(
                &mut slot.in_ctx,
                ep_idx,
                ctx_sz,
                1,
                (3 << 1) | (7 << 3) | (u32::from(max_pkt) << 16),
            );
            #[allow(clippy::cast_possible_truncation)]
            {
                Self::write_ctx_dw(&mut slot.in_ctx, ep_idx, ctx_sz, 2, tr_deq as u32);
                Self::write_ctx_dw(&mut slot.in_ctx, ep_idx, ctx_sz, 3, (tr_deq >> 32) as u32);
            }
            Self::write_ctx_dw(
                &mut slot.in_ctx,
                ep_idx,
                ctx_sz,
                4,
                u32::from(max_pkt) | (u32::from(max_pkt) << 16),
            );
            slot.in_ctx.sync_for_device();
            slot.intr_eps.insert(
                ep_num,
                IntrEp {
                    dci,
                    max_pkt,
                    ring,
                    buf,
                    armed: false,
                    armed_len: 0,
                    armed_at: 0,
                    warned: false,
                    queue: VecDeque::new(),
                },
            );
            slot.in_ctx.phys()
        };

        self.run_cmd(in_ctx_phys, 0, (u32::from(slot_id) << 24) | (TRB_CONFIG_EP << 10))?;
        Ok(dci)
    }

    /// Says once, for an interrupt endpoint whose transfer has been armed for 3 s with no event,
    /// what the controller thinks the endpoint is doing: a running endpoint with the dequeue
    /// pointer still at our TRB is a device sending `NAK`s (a mouse that is not moving does that too);
    /// a halted or stopped one needs a reset.
    fn note_silent_intr(&mut self, slot_id: u8, ep_num: u8) {
        let ctx_sz = self.ctx_sz;
        let Some(slot) = self.slots.get_mut(&slot_id) else {
            return;
        };
        let Some(ep) = slot.intr_eps.get_mut(&ep_num) else {
            return;
        };
        if !ep.armed || ep.warned || clock::now_ns().saturating_sub(ep.armed_at) < 3_000_000_000 {
            return;
        }
        ep.warned = true;
        let (dci, ring, enq, cycle) = (usize::from(ep.dci), ep.ring.phys(), ep.ring.enq, ep.ring.cycle);
        // The device context has no control context in front: the endpoint is at its DCI.
        let (state, dequeue) = endpoint_state(&slot.dev_ctx, ctx_sz * dci);
        crate::println!(
            "usb: {}: slot {slot_id} ep dci {dci}: no report for 3 s: state {state} (0 disabled, 1 running, 2 halted, 3 stopped, 4 error), dequeue {dequeue:x}, ring {ring:x} enqueue {:x} cycle {cycle}",
            self.unit_name,
            ring + (enq as u64) * 16
        );
    }

    /// Non-blocking interrupt IN read: drains completed events, returns any
    /// queued report, or arms a fresh TRB and returns `Ok(0)` immediately so
    /// multiple HID devices on the same controller never starve each other.
    fn intr_read(&mut self, slot_id: u8, ep_num: u8, out: &mut [u8]) -> Result<usize> {
        self.drain_events()?;
        let mut need_doorbell = None;
        {
            let slot = self.slots.get_mut(&slot_id).ok_or("xhci unknown slot")?;
            let ep = slot.intr_eps.get_mut(&ep_num).ok_or("xhci ep not configured")?;
            if let Some(pkt) = ep.queue.pop_front() {
                let n = pkt.len().min(out.len());
                out[..n].copy_from_slice(&pkt[..n]);
                return Ok(n);
            }
            if !ep.armed {
                // The endpoint's whole packet, not the caller's buffer: a packet longer than the TRB is a
                // babble error, which halts the endpoint. The copy below truncates to `out`.
                let len = usize::from(ep.max_pkt).clamp(1, 4096);
                ep.buf.sync_for_device();
                #[allow(clippy::cast_possible_truncation)]
                ep.ring.push(ep.buf.phys(), len as u32, (TRB_NORMAL << 10) | (1 << 5));
                ep.armed = true;
                ep.armed_len = len;
                ep.armed_at = clock::now_ns();
                need_doorbell = Some(ep.dci);
            }
        }
        if USB_DEBUG {
            self.note_silent_intr(slot_id, ep_num);
        }
        if let Some(dci) = need_doorbell {
            self.ring_db(slot_id, u32::from(dci))?;
            self.drain_events()?;
            let slot = self.slots.get_mut(&slot_id).ok_or("xhci unknown slot")?;
            let ep = slot.intr_eps.get_mut(&ep_num).ok_or("xhci ep not configured")?;
            if let Some(pkt) = ep.queue.pop_front() {
                let n = pkt.len().min(out.len());
                out[..n].copy_from_slice(&pkt[..n]);
                return Ok(n);
            }
        }
        Ok(0)
    }

    fn halt(&self) {
        let _ = self.op_w32(0x00, 0);
        wait_ms(200, || self.op_r32(0x04).is_ok_and(|s| s & USBSTS_HCH != 0));
    }
}

struct XhciHost {
    inner: SpinLock<Option<Controller>>,
    stopped: AtomicBool,
    poll_wait: Rendez,
    /// The `IRQ_SLOTS` entry the controller's interrupt wakes, if it has one.
    irq_slot: Option<usize>,
    /// On a legacy `INTx` line, re-armed after each acknowledge (its handler masks the function).
    intx: Option<Arc<IntxMember>>,
}

impl XhciHost {
    fn pause_ms(&self, ms: u64, sleepable: Option<&Sleepable>) {
        let ns = ms.saturating_mul(1_000_000);
        if let Some(s) = sleepable {
            let _ = self.poll_wait.tsleep(
                s,
                || self.stopped.load(Ordering::Acquire),
                clock::now_ns().saturating_add(ns),
                false,
            );
        } else {
            clock::spin_until(|| self.stopped.load(Ordering::Acquire), ns);
        }
    }

    fn publish_slot_ep0(self: &Arc<Self>, ctrl: &mut Controller, slot_id: u8) {
        let Some(st) = ctrl.slots.get_mut(&slot_id) else {
            return;
        };
        let dev_id = st.dev_id;
        let speed_str = speed_name(st.speed);
        let max_pkt = st.max_pkt0;
        let ep_name = format!("ep{dev_id}.0");
        if !st.ep_names.contains(&ep_name) {
            st.ep_names.push(ep_name.clone());
        }
        if !ctrl.published_eps.contains(&ep_name) {
            ctrl.published_eps.push(ep_name.clone());
        }
        let ops = Arc::new(XhciEpOps {
            host: Arc::clone(self),
            dev_id,
            slot_id,
            ep_num: 0,
            speed_str,
            max_pkt,
        });
        let _ = devusb::register_ep(&ep_name, EpKind::Control, ops);
    }

    /// Enumerates a root port (if connected), releasing `host.inner` across
    /// port-reset and recovery delays so active devices are never stalled.
    #[allow(clippy::too_many_lines)]
    fn enumerate_root_port(self: &Arc<Self>, port: usize, sleepable: Option<&Sleepable>, log_hotplug: bool) -> usize {
        let port_reg = 0x400 + port * 0x10;
        let need_reset = {
            let mut g = self.inner.lock();
            let Some(ctrl) = g.as_mut() else {
                return 0;
            };
            let Ok(sc) = ctrl.op_r32(port_reg) else {
                return 0;
            };
            if sc == u32::MAX {
                return 0;
            }
            if sc & PORTSC_W1C != 0 {
                let _ = ctrl.op_w32(port_reg, PORTSC_PP | (sc & PORTSC_W1C));
            }
            let ccs = (sc & PORTSC_CCS) != 0;
            ctrl.root_ports[port].present = ccs;
            if !ccs {
                return 0;
            }
            if sc & PORTSC_PED == 0 {
                if ctrl.op_w32(port_reg, PORTSC_PP | PORTSC_PR).is_err() {
                    crate::println!("usb: {}: port {}: reset write failed", ctrl.unit_name, port + 1);
                    return 0;
                }
                true
            } else {
                false
            }
        };

        if need_reset {
            let deadline = clock::now_ns().saturating_add(200_000_000);
            let mut reset_ok = false;
            while !self.stopped.load(Ordering::Acquire) {
                let done = {
                    let g = self.inner.lock();
                    let Some(ctrl) = g.as_ref() else {
                        return 0;
                    };
                    match ctrl.op_r32(port_reg) {
                        Ok(cur) if cur == u32::MAX || cur & PORTSC_CCS == 0 => return 0,
                        Ok(cur) if cur & PORTSC_PR == 0 && cur & PORTSC_PED != 0 => {
                            if cur & PORTSC_W1C != 0 {
                                let _ = ctrl.op_w32(port_reg, PORTSC_PP | (cur & PORTSC_W1C));
                            }
                            true
                        }
                        _ => false,
                    }
                };
                if done {
                    reset_ok = true;
                    break;
                }
                if clock::now_ns() >= deadline {
                    break;
                }
                self.pause_ms(5, sleepable);
            }
            if !reset_ok || self.stopped.load(Ordering::Acquire) {
                if !reset_ok {
                    let unit = self
                        .inner
                        .lock()
                        .as_ref()
                        .map(|c| c.unit_name.clone())
                        .unwrap_or_default();
                    crate::println!(
                        "usb: {unit}: port {}: reset did not enable the port within 200 ms",
                        port + 1
                    );
                }
                return 0;
            }
            self.pause_ms(10, sleepable);
        }

        let slot_id = {
            let mut g = self.inner.lock();
            let Some(ctrl) = g.as_mut() else {
                return 0;
            };
            let Ok(sc) = ctrl.op_r32(port_reg) else {
                return 0;
            };
            if sc == u32::MAX || sc & PORTSC_CCS == 0 || sc & PORTSC_PED == 0 {
                crate::println!(
                    "usb: {}: port {}: not connected and enabled after reset (PORTSC {sc:#010x})",
                    ctrl.unit_name,
                    port + 1
                );
                return 0;
            }
            #[allow(clippy::cast_possible_truncation)]
            let speed = ((sc >> 10) & 0x0f) as u8;
            #[allow(clippy::cast_possible_truncation)]
            let root_port = (port as u8) + 1;
            let slot_id = match ctrl.address_device(speed, root_port, 0, 0, 0) {
                Ok(id) => id,
                Err(e) => {
                    crate::println!(
                        "usb: {}: port {root_port}: addressing a {} speed device failed: {e}",
                        ctrl.unit_name,
                        speed_name(speed)
                    );
                    return 0;
                }
            };
            ctrl.maybe_update_ep0_mps(slot_id);
            ctrl.root_ports[port].slot = Some(slot_id);
            ctrl.root_ports[port].present = true;
            self.publish_slot_ep0(ctrl, slot_id);
            if log_hotplug && let Some(st) = ctrl.slots.get(&slot_id) {
                crate::println!(
                    "usb: {}: attached ep{}.0 ({} speed) on port {}",
                    ctrl.unit_name,
                    st.dev_id,
                    speed_name(st.speed),
                    root_port
                );
            }
            slot_id
        };

        1 + self.maybe_init_hub(slot_id, 0, sleepable, log_hotplug)
    }

    /// If `hub_slot` is a USB 2.0/3.0 hub (`bDeviceClass == 9`), configures it,
    /// powers its ports (without holding `host.inner` during power-on delay),
    /// and recursively enumerates connected downstream devices.
    #[allow(clippy::too_many_lines)]
    fn maybe_init_hub(
        self: &Arc<Self>,
        hub_slot: u8,
        depth: u8,
        sleepable: Option<&Sleepable>,
        log_hotplug: bool,
    ) -> usize {
        if depth >= MAX_HUB_DEPTH || self.stopped.load(Ordering::Acquire) {
            return 0;
        }
        let hub_info = {
            let mut g = self.inner.lock();
            let Some(ctrl) = g.as_mut() else {
                return 0;
            };
            let mut dev_desc = [0u8; 18];
            let Ok(n) = ctrl.control_xfer(hub_slot, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00], &mut dev_desc)
            else {
                return 0;
            };
            if n < 8 || dev_desc[4] != 0x09 {
                return 0;
            }
            let Some(hub_speed) = ctrl.slots.get(&hub_slot).map(|st| st.speed) else {
                return 0;
            };

            // SET_CONFIGURATION(1)
            let mut empty = [];
            if ctrl
                .control_xfer(hub_slot, [0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00], &mut empty)
                .is_err()
            {
                return 0;
            }
            if hub_speed >= 4 {
                // SET_HUB_DEPTH for SuperSpeed hubs.
                let _ = ctrl.control_xfer(hub_slot, [0x20, 0x0c, depth, 0x00, 0x00, 0x00, 0x00, 0x00], &mut empty);
            }
            // GET_DESCRIPTOR(Hub: 0x2a for USB3 SuperSpeed, 0x29 for USB2)
            let desc_ty = if hub_speed >= 4 { 0x2au8 } else { 0x29u8 };
            let mut hub_desc = [0u8; 16];
            let Ok(hn) = ctrl.control_xfer(
                hub_slot,
                [0xa0, 0x06, 0x00, desc_ty, 0x00, 0x00, 16, 0x00],
                &mut hub_desc,
            ) else {
                return 0;
            };
            if hn < 6 {
                return 0;
            }
            let nports = hub_desc[2].min(15);
            let pwr_ms = (u64::from(hub_desc[5]) * 2).clamp(20, 200);
            if nports == 0 {
                return 0;
            }

            // Update hub Slot Context so xHCI knows Hub=1 and Number of Ports.
            let in_ctx_phys = {
                let Some(st) = ctrl.slots.get_mut(&hub_slot) else {
                    return 0;
                };
                st.hub_ports = nports;
                st.hub_depth = depth;
                st.in_ctx.as_mut_slice().fill(0);
                Controller::write_ctx_dw(&mut st.in_ctx, 0, ctrl.ctx_sz, 1, 0x1);
                Controller::write_slot_ctx(
                    &mut st.in_ctx,
                    ctrl.ctx_sz,
                    st.max_dci,
                    st.speed,
                    st.root_port,
                    st.route_string,
                    st.tt_hub_slot,
                    st.tt_port,
                    nports,
                );
                st.in_ctx.sync_for_device();
                st.in_ctx.phys()
            };
            let _ = ctrl.run_cmd(in_ctx_phys, 0, (u32::from(hub_slot) << 24) | (TRB_EVAL_CTX << 10));

            // Power on all hub ports.
            for p in 1..=nports {
                let _ = ctrl.control_xfer(hub_slot, [0x23, 0x03, 0x08, 0x00, p, 0x00, 0x00, 0x00], &mut empty);
            }
            Some((nports, pwr_ms))
        };

        let Some((nports, pwr_ms)) = hub_info else {
            return 0;
        };
        self.pause_ms(pwr_ms, sleepable);
        if self.stopped.load(Ordering::Acquire) {
            return 0;
        }

        let mut count = 0;
        for p in 1..=nports {
            count += self.enumerate_hub_port(hub_slot, p, depth, sleepable, log_hotplug);
        }
        count
    }

    #[allow(clippy::too_many_lines)]
    fn enumerate_hub_port(
        self: &Arc<Self>,
        hub_slot: u8,
        p: u8,
        depth: u8,
        sleepable: Option<&Sleepable>,
        log_hotplug: bool,
    ) -> usize {
        if self.stopped.load(Ordering::Acquire) {
            return 0;
        }
        let reset_issued = {
            let mut g = self.inner.lock();
            let Some(ctrl) = g.as_mut() else {
                return 0;
            };
            if !ctrl.slots.contains_key(&hub_slot) {
                return 0;
            }
            let mut st_buf = [0u8; 4];
            if ctrl
                .control_xfer(hub_slot, [0xa3, 0x00, 0x00, 0x00, p, 0x00, 0x04, 0x00], &mut st_buf)
                .unwrap_or(0)
                < 4
            {
                return 0;
            }
            let port_status = u16::from_le_bytes([st_buf[0], st_buf[1]]);
            let port_change = u16::from_le_bytes([st_buf[2], st_buf[3]]);
            ctrl.clear_hub_port_changes(hub_slot, p, port_change);
            let connected = (port_status & 0x0001) != 0;
            if let Some(hub) = ctrl.slots.get_mut(&hub_slot) {
                hub.hub_port_present.insert(p, connected);
            }
            if !connected {
                return 0;
            }
            let mut empty = [];
            ctrl.control_xfer(hub_slot, [0x23, 0x03, 0x04, 0x00, p, 0x00, 0x00, 0x00], &mut empty)
                .is_ok()
        };
        if !reset_issued {
            return 0;
        }

        self.pause_ms(50, sleepable);
        let deadline = clock::now_ns().saturating_add(200_000_000);
        let mut cur_status = 0u16;
        let mut ready = false;
        while !self.stopped.load(Ordering::Acquire) {
            let step = {
                let mut g = self.inner.lock();
                let Some(ctrl) = g.as_mut() else {
                    return 0;
                };
                if !ctrl.slots.contains_key(&hub_slot) {
                    return 0;
                }
                let mut sb = [0u8; 4];
                if ctrl
                    .control_xfer(hub_slot, [0xa3, 0x00, 0x00, 0x00, p, 0x00, 0x04, 0x00], &mut sb)
                    .unwrap_or(0)
                    >= 4
                {
                    let ps = u16::from_le_bytes([sb[0], sb[1]]);
                    cur_status = ps;
                    if ps & 0x0001 == 0 {
                        Some(false) // unplugged during reset
                    } else if ps & 0x0010 == 0 && ps & 0x0002 != 0 {
                        Some(true)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            match step {
                Some(true) => {
                    ready = true;
                    break;
                }
                Some(false) => break,
                None => {}
            }
            if clock::now_ns() >= deadline {
                break;
            }
            self.pause_ms(5, sleepable);
        }

        {
            let mut g = self.inner.lock();
            if let Some(ctrl) = g.as_mut()
                && ctrl.slots.contains_key(&hub_slot)
            {
                let mut empty = [];
                // Clear C_PORT_RESET (20) and C_PORT_CONNECTION (16).
                let _ = ctrl.control_xfer(hub_slot, [0x23, 0x01, 20, 0x00, p, 0x00, 0x00, 0x00], &mut empty);
                let _ = ctrl.control_xfer(hub_slot, [0x23, 0x01, 16, 0x00, p, 0x00, 0x00, 0x00], &mut empty);
            }
        }
        if !ready || self.stopped.load(Ordering::Acquire) {
            return 0;
        }
        self.pause_ms(10, sleepable);

        let child_slot = {
            let mut g = self.inner.lock();
            let Some(ctrl) = g.as_mut() else {
                return 0;
            };
            let Some((hub_speed, root_port, parent_route, parent_tt_hub, parent_tt_port)) = ctrl
                .slots
                .get(&hub_slot)
                .map(|st| (st.speed, st.root_port, st.route_string, st.tt_hub_slot, st.tt_port))
            else {
                return 0;
            };
            let child_speed = if hub_speed >= 4 {
                4
            } else if cur_status & (1 << 9) != 0 {
                2 // Low Speed
            } else if cur_status & (1 << 10) != 0 {
                3 // High Speed
            } else {
                1 // Full Speed
            };
            let child_route = parent_route | ((u32::from(p) & 0x0f) << (u32::from(depth) * 4));
            let (tt_hub, tt_port) = if hub_speed == 3 && (child_speed == 1 || child_speed == 2) {
                (hub_slot, p)
            } else {
                (parent_tt_hub, parent_tt_port)
            };
            let Ok(child_slot) = ctrl.address_device(child_speed, root_port, child_route, tt_hub, tt_port) else {
                return 0;
            };
            ctrl.maybe_update_ep0_mps(child_slot);
            if let Some(hub) = ctrl.slots.get_mut(&hub_slot) {
                hub.hub_children.insert(p, child_slot);
                hub.hub_port_present.insert(p, true);
            }
            self.publish_slot_ep0(ctrl, child_slot);
            if log_hotplug && let Some(st) = ctrl.slots.get(&child_slot) {
                crate::println!(
                    "usb: {}: attached ep{}.0 ({} speed) on hub slot {} port {}",
                    ctrl.unit_name,
                    st.dev_id,
                    speed_name(st.speed),
                    hub_slot,
                    p
                );
            }
            child_slot
        };

        1 + self.maybe_init_hub(child_slot, depth + 1, sleepable, log_hotplug)
    }

    #[allow(clippy::too_many_lines)]
    fn poll_once(self: &Arc<Self>, s: &Sleepable) -> bool {
        let max_ports = {
            let mut g = self.inner.lock();
            let Some(ctrl) = g.as_mut() else {
                return false;
            };
            ctrl.ack_interrupt();
            let _ = ctrl.drain_events();
            ctrl.max_ports
        };

        // 1. Poll root ports for connect/disconnect changes.
        for port in 0..max_ports {
            if self.stopped.load(Ordering::Acquire) {
                return false;
            }
            let mut gates = Vec::new();
            let should_enum = {
                let mut g = self.inner.lock();
                let Some(ctrl) = g.as_mut() else {
                    return false;
                };
                let port_reg = 0x400 + port * 0x10;
                let Ok(sc) = ctrl.op_r32(port_reg) else {
                    return false;
                };
                if sc == u32::MAX {
                    return false;
                }
                let ccs = (sc & PORTSC_CCS) != 0;
                let csc = (sc & PORTSC_CSC) != 0;
                let old_present = ctrl.root_ports[port].present;
                if !csc && ccs == old_present {
                    false
                } else {
                    if sc & PORTSC_W1C != 0 {
                        let _ = ctrl.op_w32(port_reg, PORTSC_PP | (sc & PORTSC_W1C));
                    }
                    crate::println!(
                        "usb: {}: port {}: {} (PORTSC {sc:#010x})",
                        ctrl.unit_name,
                        port + 1,
                        if ccs { "device connected" } else { "device removed" },
                    );
                    ctrl.root_ports[port].present = ccs;
                    if let Some(old_slot) = ctrl.root_ports[port].slot.take() {
                        ctrl.teardown_slot(old_slot, &mut gates);
                    }
                    ccs
                }
            };
            for gate in gates {
                gate.close();
            }
            if should_enum {
                let _ = self.enumerate_root_port(port, Some(s), true);
            }
        }

        // 2. Poll active hubs (outermost first) for downstream port changes.
        let mut hubs: Vec<(u8, u8, u8)> = {
            let g = self.inner.lock();
            let Some(ctrl) = g.as_ref() else {
                return false;
            };
            ctrl.slots
                .iter()
                .filter(|(_, st)| st.hub_ports > 0)
                .map(|(&slot_id, st)| (st.hub_depth, slot_id, st.hub_ports))
                .collect()
        };
        hubs.sort_by_key(|&(depth, slot_id, _)| (depth, slot_id));

        for (depth, hub_slot, nports) in hubs {
            for p in 1..=nports {
                if self.stopped.load(Ordering::Acquire) {
                    return false;
                }
                let mut gates = Vec::new();
                let mut hub_gone = false;
                let should_enum = {
                    let mut g = self.inner.lock();
                    let Some(ctrl) = g.as_mut() else {
                        return false;
                    };
                    if ctrl.slots.contains_key(&hub_slot) {
                        let mut st_buf = [0u8; 4];
                        if ctrl
                            .control_xfer(hub_slot, [0xa3, 0x00, 0x00, 0x00, p, 0x00, 0x04, 0x00], &mut st_buf)
                            .unwrap_or(0)
                            < 4
                        {
                            hub_gone = true;
                            false
                        } else {
                            let port_status = u16::from_le_bytes([st_buf[0], st_buf[1]]);
                            let port_change = u16::from_le_bytes([st_buf[2], st_buf[3]]);
                            let ccs = (port_status & 0x0001) != 0;
                            let csc = (port_change & 0x0001) != 0;
                            let old_present = ctrl
                                .slots
                                .get(&hub_slot)
                                .and_then(|h| h.hub_port_present.get(&p).copied())
                                .unwrap_or(false);
                            if csc || ccs != old_present {
                                crate::println!(
                                    "usb: {}: hub slot {hub_slot} port {p}: {} (status {port_status:#06x}, change {port_change:#06x})",
                                    ctrl.unit_name,
                                    if ccs { "device connected" } else { "device removed" },
                                );
                                ctrl.clear_hub_port_changes(hub_slot, p, port_change);
                                let old_child = ctrl.slots.get_mut(&hub_slot).and_then(|h| {
                                    h.hub_port_present.insert(p, ccs);
                                    h.hub_children.remove(&p)
                                });
                                if let Some(child_slot) = old_child {
                                    ctrl.teardown_slot(child_slot, &mut gates);
                                }
                                ccs
                            } else {
                                false
                            }
                        }
                    } else {
                        hub_gone = true;
                        false
                    }
                };
                for gate in gates {
                    gate.close();
                }
                if hub_gone {
                    break;
                }
                if should_enum {
                    let _ = self.enumerate_hub_port(hub_slot, p, depth, Some(s), true);
                }
            }
        }
        true
    }

    fn poll_kproc(self: &Arc<Self>) {
        let Some(s) = proc::sleepable() else {
            return;
        };
        while !self.stopped.load(Ordering::Acquire) {
            // The interrupt, when there is one, ends the sleep early; the interval stays as
            // the fallback for a controller whose MSI never arrives.
            let slot = self.irq_slot.map(|i| &IRQ_SLOTS[i]);
            let deadline = clock::now_ns().saturating_add(POLL_INTERVAL_NS);
            let _ = if let Some(sl) = slot {
                sl.wait.tsleep(
                    &s,
                    || self.stopped.load(Ordering::Acquire) || sl.pending.load(Ordering::Acquire),
                    deadline,
                    false,
                )
            } else {
                self.poll_wait
                    .tsleep(&s, || self.stopped.load(Ordering::Acquire), deadline, false)
            };
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            if let Some(sl) = slot {
                sl.pending.store(false, Ordering::Release);
            }
            let more = self.poll_once(&s);
            if let Some(m) = &self.intx {
                // The controller was acknowledged at the top of `poll_once`.
                m.rearm();
            }
            if !more {
                break;
            }
        }
    }
}

struct XhciEpOps {
    host: Arc<XhciHost>,
    dev_id: u32,
    slot_id: u8,
    ep_num: u8,
    speed_str: &'static str,
    max_pkt: u16,
}

impl UsbEndpointOps for XhciEpOps {
    fn speed(&self) -> &'static str {
        self.speed_str
    }

    fn max_packet(&self) -> u16 {
        self.max_pkt
    }

    fn control_xfer(&self, setup: [u8; 8], data: &mut [u8]) -> Result<usize> {
        let mut g = self.host.inner.lock();
        let ctrl = g.as_mut().ok_or("xhci detached")?;
        ctrl.check_slot_dev(self.slot_id, self.dev_id)?;
        ctrl.control_xfer(self.slot_id, setup, data)
    }

    fn intr_read(&self, buf: &mut [u8]) -> Result<usize> {
        let mut g = self.host.inner.lock();
        let ctrl = g.as_mut().ok_or("xhci detached")?;
        ctrl.check_slot_dev(self.slot_id, self.dev_id)?;
        ctrl.intr_read(self.slot_id, self.ep_num, buf)
    }

    fn open_intr_in(&self, ep_num: u8, max_pkt: u16, interval: u8) -> Result<String> {
        let name = format!("ep{}.{ep_num}", self.dev_id);
        let mut g = self.host.inner.lock();
        let ctrl = g.as_mut().ok_or("xhci detached")?;
        ctrl.check_slot_dev(self.slot_id, self.dev_id)?;
        let already_open = ctrl
            .slots
            .get(&self.slot_id)
            .is_some_and(|st| st.intr_eps.contains_key(&ep_num));
        if !already_open {
            ctrl.open_intr_in(self.slot_id, ep_num, max_pkt, interval)?;
        }
        let need_register = ctrl.slots.get_mut(&self.slot_id).is_some_and(|st| {
            if st.ep_names.contains(&name) {
                false
            } else {
                st.ep_names.push(name.clone());
                true
            }
        });
        if need_register {
            if !ctrl.published_eps.contains(&name) {
                ctrl.published_eps.push(name.clone());
            }
            let ops = Arc::new(XhciEpOps {
                host: Arc::clone(&self.host),
                dev_id: self.dev_id,
                slot_id: self.slot_id,
                ep_num,
                speed_str: self.speed_str,
                max_pkt,
            });
            let _ = devusb::register_ep(&name, EpKind::InterruptIn, ops);
        }
        Ok(name)
    }
}

struct XhciBinding {
    host: Arc<XhciHost>,
    /// Held so the vector is released when the binding goes.
    _irq: Option<PciIrq>,
}

impl DriverBinding for XhciBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        self.host.stopped.store(true, Ordering::Release);
        self.host.poll_wait.wakeup_all();
        if let Some(i) = self.host.irq_slot {
            IRQ_SLOTS[i].wait.wakeup_all();
        }
        let mut gates = Vec::new();
        if let Some(mut ctrl) = self.host.inner.lock().take() {
            for name in ctrl.published_eps.drain(..) {
                if let Some(gate) = devusb::take_ep(&name) {
                    gates.push(gate);
                }
            }
            ctrl.halt();
        }
        for gate in gates {
            gate.close();
        }
    }
}

const fn speed_name(speed: u8) -> &'static str {
    match speed {
        1 => "full",
        2 => "low",
        3 => "high",
        4 => "super",
        _ => "unknown",
    }
}

/// Performs xHCI BIOS-to-OS legacy handoff via the `USBLEGSUP` extended
/// capability (`HCCPARAMS1.xECP`, capability ID 1) and disables BIOS SMIs.
fn bios_handoff(mmio: &KernelMmio, mmio_size: usize, cap_params1: u32) {
    let mut off = (((cap_params1 >> 16) & 0xffff) as usize) * 4;
    for _ in 0..32 {
        if off == 0 || off + 8 > mmio_size {
            break;
        }
        let Ok(cap) = mmio.read32(off) else {
            break;
        };
        if cap == u32::MAX {
            break;
        }
        let cap_id = cap & 0xff;
        let next_dw = ((cap >> 8) & 0xff) as usize;
        if cap_id == 1 {
            if cap & (1 << 16) != 0 {
                let _ = mmio.write32(off, cap | (1 << 24));
                let _ = wait_ms(500, || mmio.read32(off).is_ok_and(|v| v & (1 << 16) == 0));
            }
            if let Ok(ctl) = mmio.read32(off + 4) {
                // Disable SMI enables; preserve R/W bits and W1C SMI status bits.
                let _ = mmio.write32(off + 4, (ctl & 0x000e_1fee) | 0xe000_0000);
            }
            break;
        }
        if next_dw == 0 {
            break;
        }
        off = off.saturating_add(next_dw * 4);
    }
}

fn find_mmio_bar(cx: &AttachCx) -> Result<(u64, usize)> {
    if let Ok(pdev) = pci::device(cx.id) {
        pci::enable_bus_master(pdev.addr, true);
        let bar0 = pdev
            .bars
            .iter()
            .find(|b| b.index == 0 && !b.is_io && b.base != 0)
            .ok_or("xhci missing PCI BAR0")?;
        let sz = usize::try_from(bar0.size.clamp(0x4000, 0x10_0000)).map_err(|_| "xhci BAR0 size")?;
        return Ok((bar0.base, sz));
    }
    for res in &cx.resources {
        if let Resource::Mmio { base, len, .. } = *res
            && base != 0
            && len >= 0x1000
        {
            let sz = usize::try_from(len.clamp(0x4000, 0x10_0000)).map_err(|_| "xhci ACPI MMIO size")?;
            return Ok((base, sz));
        }
    }
    Err("xhci missing MMIO resource".into())
}

/// One interrupt for a PCI controller, waking its kproc: an MSI or MSI-X vector, else the legacy
/// `INTx` pin. None (polling only) for a controller that is not on PCI, has neither, or when the
/// slots are used up.
fn wire_msi(cx: &AttachCx) -> (Option<usize>, Option<PciIrq>) {
    let Ok(pdev) = pci::device(cx.id) else {
        return (None, None);
    };
    pci::disable_msi(pdev.addr);
    let slot = NEXT_IRQ_SLOT.fetch_add(1, Ordering::AcqRel);
    if slot >= MAX_IRQ_SLOTS {
        return (None, None);
    }
    if !crate::port::config::no_msi()
        && let Ok((target, grant)) = irq::alloc_msi(Some(cx.id), pdev.addr.requester_id(), 0, "xhci", xhci_irq, slot)
        && (pci::enable_msix(&pdev, 0, target).is_ok() || pci::enable_msi(pdev.addr, target).is_ok())
    {
        return (Some(slot), Some(PciIrq::Msi(grant)));
    }
    if let Ok(g) = irq::alloc_intx(&pdev, xhci_irq, slot) {
        return (Some(slot), Some(PciIrq::Intx(g)));
    }
    (None, None)
}

#[allow(clippy::too_many_lines)]
fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let (base, mmio_size) = find_mmio_bar(cx)?;
    let mmio = KernelMmio::map(Some(cx.id), base, mmio_size)?;

    let cap0 = mmio.read32(0x00).map_err(|_| "xhci cap0")?;
    let caplen = (cap0 & 0xff) as usize;
    #[allow(clippy::cast_possible_truncation)]
    let hciversion = (cap0 >> 16) as u16;
    if cap0 == u32::MAX || cap0 == 0 || caplen < 0x20 || caplen + 0x400 > mmio_size {
        return Err("xhci unclocked or invalid capability header".into());
    }
    let hcsparams1 = mmio.read32(0x04).map_err(|_| "xhci hcsparams1")?;
    let hcsparams2 = mmio.read32(0x08).map_err(|_| "xhci hcsparams2")?;
    let cap_params1 = mmio.read32(0x10).map_err(|_| "xhci hccparams1")?;
    let dboff = (mmio.read32(0x14).map_err(|_| "xhci dboff")? & !0x3) as usize;
    let rtsoff = (mmio.read32(0x18).map_err(|_| "xhci rtsoff")? & !0x1f) as usize;
    if dboff >= mmio_size || rtsoff + 0x40 > mmio_size {
        return Err("xhci dboff/rtsoff out of range".into());
    }

    bios_handoff(&mmio, mmio_size, cap_params1);

    let max_slots = (hcsparams1 & 0xff).min(64);
    let max_ports = ((hcsparams1 >> 24) & 0xff) as usize;
    let ctx_sz = if (cap_params1 & (1 << 2)) != 0 { 64 } else { 32 };
    let max_scratch = (((hcsparams2 >> 21) & 0x1f) << 5) | ((hcsparams2 >> 27) & 0x1f);

    // Wait for Controller Not Ready to clear.
    if !wait_ms(500, || {
        mmio.read32(caplen + 0x04)
            .is_ok_and(|s| s != u32::MAX && s & USBSTS_CNR == 0)
    }) {
        return Err("xhci controller not ready (CNR timeout)".into());
    }

    // Halt and reset the host controller.
    let cmd = mmio.read32(caplen).map_err(|_| "xhci usbcmd")?;
    mmio.write32(caplen, cmd & !USBCMD_RS).map_err(|_| "xhci stop")?;
    let _ = wait_ms(200, || mmio.read32(caplen + 0x04).is_ok_and(|s| s & USBSTS_HCH != 0));
    mmio.write32(caplen, USBCMD_HCRST).map_err(|_| "xhci reset")?;
    if !wait_ms(500, || {
        let c = mmio.read32(caplen).unwrap_or(u32::MAX);
        let s = mmio.read32(caplen + 0x04).unwrap_or(u32::MAX);
        (c & USBCMD_HCRST == 0) && (s & USBSTS_CNR == 0)
    }) {
        return Err("xhci HCRST timeout".into());
    }

    let mut dcbaa = DmaBuf::alloc(Some(cx.id), 4096)?;
    let mut scratch_pages = Vec::new();
    let scratch_arr = if max_scratch > 0 {
        let mut arr = DmaBuf::alloc(Some(cx.id), 4096)?;
        for i in 0..(max_scratch as usize).min(512) {
            let page = DmaBuf::alloc(Some(cx.id), 4096)?;
            arr.as_mut_slice()[i * 8..(i + 1) * 8].copy_from_slice(&page.phys().to_le_bytes());
            scratch_pages.push(page);
        }
        arr.sync_for_device();
        dcbaa.as_mut_slice()[0..8].copy_from_slice(&arr.phys().to_le_bytes());
        Some(arr)
    } else {
        None
    };
    dcbaa.sync_for_device();

    let cmd_ring = TrbRing::alloc(cx.id)?;
    let evt_ring = DmaBuf::alloc(Some(cx.id), RING_TRBS * 16)?;
    let mut erst = DmaBuf::alloc(Some(cx.id), 4096)?;
    erst.as_mut_slice()[0..8].copy_from_slice(&evt_ring.phys().to_le_bytes());
    #[allow(clippy::cast_possible_truncation)]
    erst.as_mut_slice()[8..12].copy_from_slice(&(RING_TRBS as u32).to_le_bytes());
    erst.sync_for_device();

    let root_ports = (0..max_ports)
        .map(|_| RootPortState {
            present: false,
            slot: None,
        })
        .collect();

    let ctrl = Controller {
        owner: cx.id,
        unit_name: cx.unit_name.clone(),
        mmio,
        op_off: caplen,
        rt_off: rtsoff,
        db_off: dboff,
        ctx_sz,
        max_ports,
        root_ports,
        dcbaa,
        _scratch_arr: scratch_arr,
        _scratch_pages: scratch_pages,
        cmd_ring,
        evt_ring,
        erst,
        evt_deq: 0,
        evt_cycle: 1,
        pending_cmd: VecDeque::new(),
        pending_ep0: BTreeMap::new(),
        slots: BTreeMap::new(),
        published_eps: Vec::new(),
    };

    ctrl.op_w32(0x38, max_slots)?;
    ctrl.op_w64(0x30, ctrl.dcbaa.phys())?;
    ctrl.op_w64(0x18, ctrl.cmd_ring.phys() | 1)?;
    ctrl.rt_w32(0x20 + 0x08, 1)?;
    ctrl.rt_w64(0x20 + 0x18, ctrl.evt_ring.phys())?;
    ctrl.rt_w64(0x20 + 0x10, ctrl.erst.phys())?;
    let (irq_slot, irq_grant) = wire_msi(cx);
    if irq_slot.is_some() {
        ctrl.rt_w32(0x20, IMAN_IP | IMAN_IE)?;
    }
    ctrl.op_w32(0x00, USBCMD_RS | if irq_slot.is_some() { USBCMD_INTE } else { 0 })?;
    if !wait_ms(200, || ctrl.op_r32(0x04).is_ok_and(|s| s & USBSTS_HCH == 0)) {
        return Err("xhci failed to start (HCH stayed set)".into());
    }

    let host = Arc::new(XhciHost {
        inner: SpinLock::new(Some(ctrl)),
        stopped: AtomicBool::new(false),
        poll_wait: Rendez::new(),
        intx: irq_grant.as_ref().and_then(PciIrq::intx),
        irq_slot,
    });

    let mut attached_count = 0usize;
    for port in 0..max_ports {
        attached_count += host.enumerate_root_port(port, None, false);
    }

    let host_for_kproc = Arc::clone(&host);
    let _ = proc::spawn(Spawn::kproc("xhcid"), move || host_for_kproc.poll_kproc());

    crate::println!(
        "usb: {}: xHCI {:#x}, {max_ports} ports, {attached_count} device(s), {}",
        cx.unit_name,
        hciversion,
        match &irq_grant {
            Some(PciIrq::Msi(_)) => "MSI",
            Some(PciIrq::Intx(_)) => "INTx",
            None => "polled",
        }
    );
    Ok(Box::new(XhciBinding { host, _irq: irq_grant }))
}

const SPEC: DriverSpec = DriverSpec {
    name: "xhci",
    naming: Naming::Indexed("xhci"),
    matches: &[
        MatchEntry::Pci(PciMatch::class(0x0c_03_30).with_rank(Rank::Default)),
        MatchEntry::Acpi {
            hid: "PNP0D10",
            rank: Rank::Default,
            quirks: 0,
        },
    ],
    user_tier: false,
};

/// Registers the `xHCI` host controller driver with [`devmgr`].
pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}

pub(crate) mod ktests {
    use crate::port::{
        devmgr, devusb,
        ktest::{Fail, TestResult},
        pci,
    };

    pub(crate) fn xhci_enumerates_usb_kbd() -> TestResult {
        let ep0s: alloc::vec::Vec<_> = devusb::ep_names().into_iter().filter(|n| n.ends_with(".0")).collect();
        if ep0s.is_empty() {
            return Err(Fail::Skipped("no xHCI USB device attached"));
        }

        let mut kbd_gate = None;
        for ep0_name in ep0s {
            let Some(gate) = devusb::get_ep(&ep0_name) else {
                continue;
            };
            let is_kbd = {
                let Ok(ep) = gate.enter() else {
                    continue;
                };
                // GET_DESCRIPTOR (Device, 18 bytes): 80 06 00 01 00 00 12 00
                let setup_dev = [0x80u8, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00];
                if ep.write_data(&setup_dev).is_err() {
                    continue;
                }
                let mut dev_desc = [0u8; 18];
                let Ok(n) = ep.read_data(&mut dev_desc) else {
                    continue;
                };
                if n < 18 || dev_desc[0] != 18 || dev_desc[1] != 1 {
                    continue;
                }
                // GET_DESCRIPTOR (Config, 128 bytes): 80 06 00 02 00 00 80 00
                let setup_cfg = [0x80u8, 0x06, 0x00, 0x02, 0x00, 0x00, 128, 0x00];
                if ep.write_data(&setup_cfg).is_err() {
                    continue;
                }
                let mut cfg = [0u8; 128];
                let Ok(cn) = ep.read_data(&mut cfg) else {
                    continue;
                };
                if cn < 9 || cfg[1] != 2 {
                    continue;
                }
                let mut found = false;
                let mut off = 0usize;
                while off + 2 <= cn {
                    let len = usize::from(cfg[off]);
                    let dtype = cfg[off + 1];
                    if len < 2 || off + len > cn {
                        break;
                    }
                    if dtype == 4 && len >= 9 && cfg[off + 5] == 3 && cfg[off + 6] == 1 && cfg[off + 7] == 1 {
                        found = true;
                    }
                    off += len;
                }
                found
            };
            if is_kbd {
                kbd_gate = Some(gate);
                break;
            }
        }

        let Some(gate) = kbd_gate else {
            return Err(Fail::Skipped("no HID boot keyboard attached"));
        };

        // Reset every xHCI controller (an endpoint doesn't say which one owns
        // it, and a board has several) and verify zero verifier grant leaks and
        // clean re-enumeration. A real controller needs a moment to find its
        // devices again.
        let xhcis: alloc::vec::Vec<_> = pci::all_devices()
            .into_iter()
            .filter(|d| d.class == 0x0c_03_30)
            .map(|d| d.id)
            .collect();
        if !xhcis.is_empty() {
            for id in xhcis {
                devmgr::reset(id).map_err(|_| "xhci reset failed")?;
            }
            if gate.enter().is_ok() {
                return Err("old USB ep0 gate still open after xHCI reset".into());
            }
            drop(gate);
            if !crate::port::clock::wait_until(|| devusb::ep_names().iter().any(|n| n.ends_with(".0")), 5_000_000_000) {
                return Err("no USB device after xHCI reset".into());
            }
        }
        Ok(())
    }
}
