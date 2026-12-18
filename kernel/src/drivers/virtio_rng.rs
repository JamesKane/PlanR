//! Virtio 1.x entropy (RNG) device driver (`#![forbid(unsafe_code)]`).
//!
//! Feeds host hardware entropy into [`crate::port::rng`] on attach and
//! provides on-demand hardware entropy refills behind a revocable [`Gate`].

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::sync::Arc;

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};

use crate::drivers::virtio_pci::{VRING_DESC_F_WRITE, VirtioPci, Virtqueue};
use crate::port::devmgr::{self, AttachCx, DriverBinding, Gate, StopCx};
use crate::port::dma::DmaBuf;
use crate::port::error::Result;
use crate::port::lock::SpinLock;
use crate::port::{pci, rng};

const ENTROPY_CHUNK: usize = 64;

struct Inner {
    pci: VirtioPci,
    vq: Virtqueue,
    buf: DmaBuf,
}

struct VirtioRngDev {
    inner: SpinLock<Option<Inner>>,
}

impl VirtioRngDev {
    fn read_entropy(&self, out: &mut [u8]) -> Result<()> {
        let mut guard = self.inner.lock();
        let Inner { pci, vq, buf } = guard.as_mut().ok_or("virtio-rng detached")?;
        for chunk in out.chunks_mut(ENTROPY_CHUNK) {
            #[allow(clippy::cast_possible_truncation)]
            let len = chunk.len() as u32;
            buf.as_mut_slice()[..chunk.len()].fill(0);
            buf.sync_for_device();
            vq.exec_chain(pci.notify_mmio(), &[(buf.phys(), len, VRING_DESC_F_WRITE)])?;
            pci.ack_isr();
            buf.sync_for_cpu();
            chunk.copy_from_slice(&buf.as_slice()[..chunk.len()]);
        }
        Ok(())
    }
}

struct RngHandle(Arc<VirtioRngDev>);

impl RngHandle {
    fn read_entropy(&self, out: &mut [u8]) -> Result<()> {
        self.0.read_entropy(out)
    }
}

static ACTIVE_HANDLE: SpinLock<Option<Arc<Gate<RngHandle>>>> = SpinLock::new(None);

struct VirtioRngBinding {
    gate: Arc<Gate<RngHandle>>,
    dev: Arc<VirtioRngDev>,
}

impl DriverBinding for VirtioRngBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        self.gate.close();
        {
            let mut slot = ACTIVE_HANDLE.lock();
            if slot.as_ref().is_some_and(|g| Arc::ptr_eq(g, &self.gate)) {
                *slot = None;
            }
        }
        if let Some(inner) = self.dev.inner.lock().take() {
            inner.pci.reset();
        }
    }
}

fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    let vpci = VirtioPci::init(cx.id, &pdev, 0)?;
    let vq = vpci.setup_queue(cx.id, 0)?;
    vpci.set_driver_ok()?;

    let buf = DmaBuf::alloc(Some(cx.id), 4096)?;
    let dev = Arc::new(VirtioRngDev {
        inner: SpinLock::new(Some(Inner { pci: vpci, vq, buf })),
    });

    let mut seed = [0u8; ENTROPY_CHUNK];
    dev.read_entropy(&mut seed)?;
    rng::mix_entropy(&seed);
    rng::mark_virtio_seeded();
    crate::println!("rng: virtio-rng0: seeded CSPRNG ({ENTROPY_CHUNK} bytes)");

    let gate = Arc::new(Gate::new(RngHandle(dev.clone())));
    *ACTIVE_HANDLE.lock() = Some(gate.clone());
    Ok(Box::new(VirtioRngBinding { gate, dev }))
}

/// Reads fresh hardware entropy from the attached `virtio-rng` device, if any.
pub(crate) fn read_hw_entropy(out: &mut [u8]) -> Result<()> {
    let gate = ACTIVE_HANDLE.lock().clone().ok_or("no virtio-rng device attached")?;
    let guard = gate.enter().map_err(|_| "virtio-rng gate closed")?;
    guard.read_entropy(out)
}

const SPEC: DriverSpec = DriverSpec {
    name: "virtio-rng",
    naming: Naming::Indexed("rng"),
    matches: &[
        MatchEntry::Pci(PciMatch::device(0x1af4, 0x1044).with_rank(Rank::Exact)),
        MatchEntry::Pci(PciMatch::device(0x1af4, 0x1005).with_rank(Rank::Default)),
    ],
    user_tier: false,
};

/// Registers the `virtio-rng` driver with [`devmgr`].
pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}

pub(crate) mod ktests {
    use crate::port::{devmgr, ktest::TestResult, pci, rng};

    pub(crate) fn virtio_rng_seeds_and_resets() -> TestResult {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        rng::fill_bytes(&mut a);
        rng::fill_bytes(&mut b);
        if a == [0u8; 32] || b == [0u8; 32] || a == b {
            return Err("CSPRNG returned zero or duplicate blocks".into());
        }

        let Some(rng_id) = pci::all_devices()
            .into_iter()
            .find(|d| d.vendor == 0x1af4 && (d.device == 0x1005 || d.device == 0x1044))
            .map(|d| d.id)
        else {
            return Ok(());
        };
        if !rng::virtio_seeded() {
            return Err("virtio-rng present on PCI but did not seed CSPRNG".into());
        }

        let mut hw1 = [0u8; 32];
        super::read_hw_entropy(&mut hw1).map_err(|_| "virtio-rng read failed")?;
        if hw1 == [0u8; 32] {
            return Err("virtio-rng returned all zeroes".into());
        }

        // Reset twice and verify clean rebind + zero verifier grant leaks.
        for _ in 0..2 {
            devmgr::reset(rng_id).map_err(|_| "virtio-rng reset failed")?;
        }
        let mut hw2 = [0u8; 32];
        super::read_hw_entropy(&mut hw2).map_err(|_| "virtio-rng post-reset read failed")?;
        if hw2 == [0u8; 32] || hw1 == hw2 {
            return Err("virtio-rng post-reset draw invalid".into());
        }
        Ok(())
    }
}
