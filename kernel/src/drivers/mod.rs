//! Device drivers.

pub(crate) mod ahci;
#[cfg(target_arch = "x86_64")]
pub(crate) mod hpet;
pub(crate) mod nvme;
#[cfg(target_arch = "x86_64")]
pub(crate) mod pit;
pub(crate) mod pl011;
pub(crate) mod uart16550;
pub(crate) mod virtio_blk;
pub(crate) mod virtio_gpu;
pub(crate) mod virtio_input;
pub(crate) mod virtio_net;
pub(crate) mod virtio_pci;
pub(crate) mod virtio_rng;
pub(crate) mod xhci;
