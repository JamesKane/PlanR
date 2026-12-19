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
