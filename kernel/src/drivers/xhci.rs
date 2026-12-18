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
use core::sync::atomic::{AtomicU32, Ordering, fence};

use devtree::{DeviceId, DriverSpec, MatchEntry, Naming, PciMatch, Rank, Resource};
use regs::MmioSpace as _;

use crate::port::clock;
use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::devusb::{self, EpKind, UsbEndpointOps};
use crate::port::dma::{DmaBuf, KernelMmio};
use crate::port::error::Result;
use crate::port::lock::SpinLock;
use crate::port::pci;

const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_ADDRESS_DEV: u32 = 11;
const TRB_CONFIG_EP: u32 = 12;
const TRB_EVAL_CTX: u32 = 13;
const TRB_EVT_TRANSFER: u32 = 32;
const TRB_EVT_CMD_COMP: u32 = 33;

const CC_SUCCESS: u32 = 1;
const CC_SHORT_PKT: u32 = 13;

const RING_TRBS: usize = 256;
const MAX_HUB_DEPTH: u8 = 3;

const USBCMD_RS: u32 = 1 << 0;
const USBCMD_HCRST: u32 = 1 << 1;
const USBSTS_HCH: u32 = 1 << 0;
const USBSTS_CNR: u32 = 1 << 11;

const PORTSC_CCS: u32 = 1 << 0;
const PORTSC_PED: u32 = 1 << 1;
const PORTSC_PR: u32 = 1 << 4;
const PORTSC_PP: u32 = 1 << 9;
const PORTSC_PRC: u32 = 1 << 21;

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

fn delay_ms(ms: u64) {
    clock::spin_until(|| false, ms.saturating_mul(1_000_000));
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

struct IntrEp {
    dci: u8,
    max_pkt: u16,
    ring: TrbRing,
    buf: DmaBuf,
    armed: bool,
    armed_len: usize,
    queue: VecDeque<Vec<u8>>,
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
    _dev_ctx: DmaBuf,
    in_ctx: DmaBuf,
    ep0_ring: TrbRing,
    data_buf: DmaBuf,
    intr_eps: BTreeMap<u8, IntrEp>,
}

struct Controller {
    owner: DeviceId,
    mmio: KernelMmio,
    op_off: usize,
    rt_off: usize,
    db_off: usize,
    ctx_sz: usize,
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
                        if cc == CC_SUCCESS || cc == CC_SHORT_PKT {
                            let residual = (status & 0x00ff_ffff) as usize;
                            let got = ep.armed_len.saturating_sub(residual);
                            if got > 0 && ep.queue.len() < 32 {
                                ep.buf.sync_for_cpu();
                                ep.queue.push_back(ep.buf.as_slice()[..got].to_vec());
                            }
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
                _dev_ctx: dev_ctx,
                in_ctx,
                ep0_ring,
                data_buf,
                intr_eps: BTreeMap::new(),
            },
        );
        Ok(slot_id)
    }

    fn enumerate_port(&mut self, port: usize) -> Result<Option<u8>> {
        let port_reg = 0x400 + port * 0x10;
        let sc = self.op_r32(port_reg)?;
        if sc == u32::MAX || sc & PORTSC_CCS == 0 {
            return Ok(None);
        }
        // Reset USB2 ports so PED becomes 1; USB3 ports are enabled automatically.
        if sc & PORTSC_PED == 0 {
            self.op_w32(port_reg, PORTSC_PP | PORTSC_PR)?;
            let ok = wait_ms(200, || {
                self.op_r32(port_reg)
                    .is_ok_and(|cur| cur & PORTSC_PR == 0 && cur & PORTSC_PED != 0)
            });
            if !ok {
                return Ok(None);
            }
            let _ = self.op_w32(port_reg, PORTSC_PP | PORTSC_PRC);
            delay_ms(10);
        }
        let sc = self.op_r32(port_reg)?;
        #[allow(clippy::cast_possible_truncation)]
        let speed = ((sc >> 10) & 0x0f) as u8;
        #[allow(clippy::cast_possible_truncation)]
        let root_port = (port as u8) + 1;
        let slot_id = self.address_device(speed, root_port, 0, 0, 0)?;
        Ok(Some(slot_id))
    }

    /// If `slot_id` is a USB 2.0/3.0 hub (`bDeviceClass == 9`), powers its
    /// ports and recursively enumerates connected downstream devices.
    #[allow(clippy::too_many_lines)]
    fn maybe_enumerate_hub(&mut self, hub_slot: u8, depth: u8, out: &mut Vec<u8>) {
        if depth >= MAX_HUB_DEPTH {
            return;
        }
        let mut dev_desc = [0u8; 18];
        let Ok(n) = self.control_xfer(hub_slot, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00], &mut dev_desc) else {
            return;
        };
        if n < 8 || dev_desc[4] != 0x09 {
            return;
        }
        let (hub_speed, root_port, parent_route, parent_tt_hub, parent_tt_port) = {
            let Some(st) = self.slots.get(&hub_slot) else {
                return;
            };
            (st.speed, st.root_port, st.route_string, st.tt_hub_slot, st.tt_port)
        };

        // SET_CONFIGURATION(1)
        let mut empty = [];
        if self
            .control_xfer(hub_slot, [0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00], &mut empty)
            .is_err()
        {
            return;
        }
        // GET_DESCRIPTOR(Hub: 0x2a for USB3 SuperSpeed, 0x29 for USB2)
        let desc_ty = if hub_speed >= 4 { 0x2au8 } else { 0x29u8 };
        let mut hub_desc = [0u8; 16];
        let Ok(hn) = self.control_xfer(
            hub_slot,
            [0xa0, 0x06, 0x00, desc_ty, 0x00, 0x00, 16, 0x00],
            &mut hub_desc,
        ) else {
            return;
        };
        if hn < 6 {
            return;
        }
        let nports = hub_desc[2].min(15);
        let pwr_ms = (u64::from(hub_desc[5]) * 2).clamp(20, 200);
        if nports == 0 {
            return;
        }

        // Update hub Slot Context so xHCI knows Hub=1 and Number of Ports.
        let in_ctx_phys = {
            let Some(st) = self.slots.get_mut(&hub_slot) else {
                return;
            };
            st.hub_ports = nports;
            st.in_ctx.as_mut_slice().fill(0);
            Self::write_ctx_dw(&mut st.in_ctx, 0, self.ctx_sz, 1, 0x1);
            Self::write_slot_ctx(
                &mut st.in_ctx,
                self.ctx_sz,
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
        let _ = self.run_cmd(in_ctx_phys, 0, (u32::from(hub_slot) << 24) | (TRB_EVAL_CTX << 10));

        // Power on all hub ports.
        for p in 1..=nports {
            let _ = self.control_xfer(hub_slot, [0x23, 0x03, 0x08, 0x00, p, 0x00, 0x00, 0x00], &mut empty);
        }
        delay_ms(pwr_ms);

        for p in 1..=nports {
            let mut st_buf = [0u8; 4];
            if self
                .control_xfer(hub_slot, [0xa3, 0x00, 0x00, 0x00, p, 0x00, 0x04, 0x00], &mut st_buf)
                .unwrap_or(0)
                < 4
            {
                continue;
            }
            let port_status = u16::from_le_bytes([st_buf[0], st_buf[1]]);
            if port_status & 0x0001 == 0 {
                continue; // not connected
            }
            // Reset port (PORT_RESET = 4).
            if self
                .control_xfer(hub_slot, [0x23, 0x03, 0x04, 0x00, p, 0x00, 0x00, 0x00], &mut empty)
                .is_err()
            {
                continue;
            }
            delay_ms(50);
            let mut cur_status = 0u16;
            let ready = wait_ms(200, || {
                let mut sb = [0u8; 4];
                if self
                    .control_xfer(hub_slot, [0xa3, 0x00, 0x00, 0x00, p, 0x00, 0x04, 0x00], &mut sb)
                    .unwrap_or(0)
                    >= 4
                {
                    cur_status = u16::from_le_bytes([sb[0], sb[1]]);
                    cur_status & 0x0010 == 0 && cur_status & 0x0002 != 0
                } else {
                    false
                }
            });
            // Clear C_PORT_RESET (feature 20).
            let _ = self.control_xfer(hub_slot, [0x23, 0x01, 20, 0x00, p, 0x00, 0x00, 0x00], &mut empty);
            if !ready {
                continue;
            }
            delay_ms(10);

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
            if let Ok(child_slot) = self.address_device(child_speed, root_port, child_route, tt_hub, tt_port) {
                out.push(child_slot);
                self.maybe_enumerate_hub(child_slot, depth + 1, out);
            }
        }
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
                return Err("xhci control transfer timeout".into());
            }
            core::hint::spin_loop();
        };
        let cc = (ev.1 >> 24) & 0xff;
        if cc != CC_SUCCESS && cc != CC_SHORT_PKT {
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
                    queue: VecDeque::new(),
                },
            );
            slot.in_ctx.phys()
        };

        self.run_cmd(in_ctx_phys, 0, (u32::from(slot_id) << 24) | (TRB_CONFIG_EP << 10))?;
        Ok(dci)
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
                let len = out.len().min(usize::from(ep.max_pkt)).min(4096);
                ep.buf.sync_for_device();
                #[allow(clippy::cast_possible_truncation)]
                ep.ring.push(ep.buf.phys(), len as u32, (TRB_NORMAL << 10) | (1 << 5));
                ep.armed = true;
                ep.armed_len = len;
                need_doorbell = Some(ep.dci);
            }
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
        ctrl.control_xfer(self.slot_id, setup, data)
    }

    fn intr_read(&self, buf: &mut [u8]) -> Result<usize> {
        let mut g = self.host.inner.lock();
        let ctrl = g.as_mut().ok_or("xhci detached")?;
        ctrl.intr_read(self.slot_id, self.ep_num, buf)
    }

    fn open_intr_in(&self, ep_num: u8, max_pkt: u16, interval: u8) -> Result<String> {
        let name = format!("ep{}.{ep_num}", self.dev_id);
        {
            let mut g = self.host.inner.lock();
            let ctrl = g.as_mut().ok_or("xhci detached")?;
            ctrl.open_intr_in(self.slot_id, ep_num, max_pkt, interval)?;
            if !ctrl.published_eps.contains(&name) {
                ctrl.published_eps.push(name.clone());
            }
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
        Ok(name)
    }
}

struct XhciBinding {
    host: Arc<XhciHost>,
}

impl DriverBinding for XhciBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        let mut eps = Vec::new();
        if let Some(mut ctrl) = self.host.inner.lock().take() {
            eps.append(&mut ctrl.published_eps);
            ctrl.halt();
        }
        for name in eps {
            devusb::unregister_ep(&name);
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

    let mut ctrl = Controller {
        owner: cx.id,
        mmio,
        op_off: caplen,
        rt_off: rtsoff,
        db_off: dboff,
        ctx_sz,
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
    ctrl.op_w32(0x00, USBCMD_RS)?;
    if !wait_ms(200, || ctrl.op_r32(0x04).is_ok_and(|s| s & USBSTS_HCH == 0)) {
        return Err("xhci failed to start (HCH stayed set)".into());
    }

    let mut slots_found = Vec::new();
    for port in 0..max_ports {
        if let Ok(Some(slot_id)) = ctrl.enumerate_port(port) {
            slots_found.push(slot_id);
            ctrl.maybe_enumerate_hub(slot_id, 0, &mut slots_found);
        }
    }

    let attached: Vec<(u32, u8, &'static str, u16)> = slots_found
        .iter()
        .filter_map(|&slot_id| {
            let st = ctrl.slots.get(&slot_id)?;
            Some((st.dev_id, slot_id, speed_name(st.speed), st.max_pkt0))
        })
        .collect();

    let host = Arc::new(XhciHost {
        inner: SpinLock::new(Some(ctrl)),
    });
    for (dev_id, slot_id, spd, max_pkt) in &attached {
        let ep_name = format!("ep{dev_id}.0");
        if let Some(c) = host.inner.lock().as_mut() {
            c.published_eps.push(ep_name.clone());
        }
        let ops = Arc::new(XhciEpOps {
            host: Arc::clone(&host),
            dev_id: *dev_id,
            slot_id: *slot_id,
            ep_num: 0,
            speed_str: spd,
            max_pkt: *max_pkt,
        });
        let _ = devusb::register_ep(&ep_name, EpKind::Control, ops);
    }

    crate::println!(
        "usb: {}: xHCI {:#x}, {max_ports} ports, {} device(s)",
        cx.unit_name,
        hciversion,
        attached.len()
    );
    Ok(Box::new(XhciBinding { host }))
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
