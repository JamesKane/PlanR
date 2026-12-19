//! Portable IRQ domain layer: MSI/MSI-X allocation (LAPIC / `GICv3` ITS) and
//! GSI routing (IOAPIC / GIC SPI), wrapped in RAII [`IrqGrant`] handles
//! tracked in the device manager's verifier ledger.

use devtree::DeviceId;

use crate::arch;
use crate::port::devmgr;
use crate::port::error::Result;
use crate::port::intr::{self, CtxHandler};

/// Hardware address/data pair to program into a PCI MSI or MSI-X capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MsiTarget {
    pub(crate) addr: u64,
    pub(crate) data: u32,
    pub(crate) vector: usize,
}

/// RAII interrupt grant: unregisters the vector, masks any GSI, and releases
/// the verifier ledger count on drop.
#[derive(Debug)]
pub(crate) struct IrqGrant {
    vector: usize,
    gsi: Option<u32>,
    /// `(dev_id, event_id)` of an MSI to release on drop.
    msi: Option<(u32, u32)>,
    owner: Option<DeviceId>,
}

impl IrqGrant {
    #[allow(dead_code)]
    pub(crate) fn vector(&self) -> usize {
        self.vector
    }
}

impl Drop for IrqGrant {
    fn drop(&mut self) {
        if let Some(gsi) = self.gsi {
            arch::disable_gsi(gsi);
        }
        intr::unregister(self.vector);
        if let Some((dev_id, event_id)) = self.msi {
            arch::free_msi(dev_id, event_id, self.vector);
        }
        if let Some(id) = self.owner {
            devmgr::ledger_sub_irq(id);
        }
    }
}

/// Allocates one MSI/MSI-X vector for PCI/ITS requester `dev_id` and `event_id`
/// and installs `handler(ctx)`.
#[allow(dead_code)]
pub(crate) fn alloc_msi(
    owner: Option<DeviceId>,
    dev_id: u32,
    event_id: u32,
    name: &'static str,
    handler: CtxHandler,
    ctx: usize,
) -> Result<(MsiTarget, IrqGrant)> {
    let target = arch::alloc_msi(dev_id, event_id)?;
    intr::register_ctx(target.vector, name, handler, ctx).map_err(|_| "msi vector busy")?;
    if let Some(id) = owner {
        devmgr::ledger_add_irq(id);
    }
    Ok((
        target,
        IrqGrant {
            vector: target.vector,
            gsi: None,
            msi: Some((dev_id, event_id)),
            owner,
        },
    ))
}

/// Claims and enables a level- or edge-triggered GSI (IOAPIC on amd64, GIC
/// SPI on arm64) and installs `handler(ctx)`.
#[allow(dead_code)]
pub(crate) fn claim_gsi(
    owner: Option<DeviceId>,
    gsi: u32,
    level: bool,
    active_low: bool,
    name: &'static str,
    handler: CtxHandler,
    ctx: usize,
) -> Result<IrqGrant> {
    let vector = arch::enable_gsi(gsi, level, active_low)?;
    if intr::register_ctx(vector, name, handler, ctx).is_err() {
        arch::disable_gsi(gsi);
        return Err("gsi vector busy".into());
    }
    if let Some(id) = owner {
        devmgr::ledger_add_irq(id);
    }
    Ok(IrqGrant {
        vector,
        gsi: Some(gsi),
        msi: None,
        owner,
    })
}

// --- Legacy PCI INTx -------------------------------------------------------------------
//
// For a device with no MSI, or run with `nomsi=1`. The pin is a level-triggered, active-low,
// shared line, routed to a GSI by ACPI `_PRT`. The handler cannot know how to acknowledge each
// device, so it does what every PCI function allows: if the function's Interrupt Status bit is
// set it sets the Interrupt Disable bit in the command register (which drops the line), and wakes
// the driver. The driver acknowledges the device in task context and calls
// [`IntxMember::rearm`] to let it interrupt again. A driver that never re-arms degrades to polling.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::port::acpi;
use crate::port::lock::SpinLock;
use crate::port::pci::{self, PciAddr, PciDevice};

const PCI_COMMAND: u16 = 0x04;
const PCI_STATUS: u16 = 0x06;
const CMD_INTX_DISABLE: u16 = 1 << 10;
const STATUS_INTX: u16 = 1 << 3;

/// One function sharing a line.
pub(crate) struct IntxMember {
    addr: PciAddr,
    handler: CtxHandler,
    ctx: usize,
    /// The handler masked the function and nobody has re-armed it.
    masked: AtomicBool,
}

impl IntxMember {
    /// Lets the function interrupt again, once the driver has acknowledged the device. Cheap
    /// when the function was not masked.
    pub(crate) fn rearm(&self) {
        if self.masked.swap(false, Ordering::AcqRel) {
            let cmd = pci::read16(self.addr, PCI_COMMAND);
            pci::write16(self.addr, PCI_COMMAND, cmd & !CMD_INTX_DISABLE);
        }
    }
}

struct IntxLine {
    gsi: u32,
    members: Vec<Arc<IntxMember>>,
    /// The GSI claim; lines are never torn down, so it is held for good.
    _grant: IrqGrant,
}

static INTX: SpinLock<Vec<IntxLine>> = SpinLock::new(Vec::new());
/// Legacy-line interrupts that reached a function, for the tests.
static INTX_TAKEN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub(crate) fn intx_count() -> usize {
    INTX_TAKEN.load(Ordering::Relaxed)
}

/// The line's interrupt: runs with interrupts off, takes no lock but `INTX`'s, and calls only
/// lock-free wakeups.
fn intx_dispatch(line: usize) {
    let lines = INTX.lock();
    let Some(l) = lines.get(line) else {
        return;
    };
    for m in &l.members {
        if pci::read16(m.addr, PCI_STATUS) & STATUS_INTX == 0 {
            continue;
        }
        let cmd = pci::read16(m.addr, PCI_COMMAND);
        pci::write16(m.addr, PCI_COMMAND, cmd | CMD_INTX_DISABLE);
        m.masked.store(true, Ordering::Release);
        INTX_TAKEN.fetch_add(1, Ordering::Relaxed);
        (m.handler)(m.ctx);
    }
}

/// A function's membership of its line; dropping it masks the function for good.
pub(crate) struct IntxGrant {
    member: Arc<IntxMember>,
    line: usize,
}

impl IntxGrant {
    pub(crate) fn member(&self) -> Arc<IntxMember> {
        Arc::clone(&self.member)
    }
}

impl Drop for IntxGrant {
    fn drop(&mut self) {
        let cmd = pci::read16(self.member.addr, PCI_COMMAND);
        pci::write16(self.member.addr, PCI_COMMAND, cmd | CMD_INTX_DISABLE);
        if let Some(l) = INTX.lock().get_mut(self.line) {
            l.members.retain(|m| !Arc::ptr_eq(m, &self.member));
        }
    }
}

/// Joins `pdev` to the line its interrupt pin is routed to, and arranges for `handler(ctx)` to run
/// when it interrupts. Err if the function has no pin, `_PRT` has no direct route for it, or the
/// line cannot be claimed.
pub(crate) fn alloc_intx(pdev: &PciDevice, handler: CtxHandler, ctx: usize) -> Result<IntxGrant> {
    let a = pdev.addr;
    let Some(gsi) = acpi::pci_intx_gsi(a.seg, a.bus, a.dev, pdev.irq_pin) else {
        crate::println!(
            "pci: {:04x}:{:02x}:{:02x}.{}: no direct INTx route (pin {})",
            a.seg,
            a.bus,
            a.dev,
            a.func,
            pdev.irq_pin
        );
        return Err("no INTx route for this device".into());
    };
    let member = Arc::new(IntxMember {
        addr: a,
        handler,
        ctx,
        masked: AtomicBool::new(false),
    });
    let mut lines = INTX.lock();
    let line = if let Some(i) = lines.iter().position(|l| l.gsi == gsi) {
        i
    } else {
        let i = lines.len();
        // `claim_gsi` takes no lock of ours; the handler it installs takes `INTX`'s later.
        let grant = claim_gsi(None, gsi, true, true, "pci-intx", intx_dispatch, i)?;
        lines.push(IntxLine {
            gsi,
            members: Vec::new(),
            _grant: grant,
        });
        i
    };
    // Enable the function's pin, then add it: the line can fire the moment it is a member.
    let cmd = pci::read16(a, PCI_COMMAND);
    pci::write16(a, PCI_COMMAND, cmd & !CMD_INTX_DISABLE);
    lines[line].members.push(Arc::clone(&member));
    crate::println!(
        "pci: {:04x}:{:02x}:{:02x}.{}: INTx on GSI {gsi}",
        a.seg,
        a.bus,
        a.dev,
        a.func
    );
    Ok(IntxGrant { member, line })
}

/// The interrupt a PCI driver holds: an MSI vector, or a share of a legacy line.
pub(crate) enum PciIrq {
    Msi(#[allow(dead_code)] IrqGrant),
    Intx(IntxGrant),
}

impl PciIrq {
    /// The legacy-line membership to re-arm after acknowledging the device, if it is one.
    pub(crate) fn intx(&self) -> Option<Arc<IntxMember>> {
        match self {
            Self::Intx(g) => Some(g.member()),
            Self::Msi(_) => None,
        }
    }
}
