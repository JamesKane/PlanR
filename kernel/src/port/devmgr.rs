//! Kernel device manager: device tree, driver bindings, class gates, grant
//! ledger, verifier mode, lifecycle (`attach`/`stop`/`detach`/`reset`),
//! early-device adoption, and reverse-topological `quiesce`
//! ([DRIVER-MODEL.md §4–§5]).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use devtree::{BusIdent, DepKind, DetachReason, DevTree, DeviceId, DriverSpec, NodeState, PowerState, Resource};

use crate::port::error::{EBADCTL, EHUNGUP, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;

/// Execution context token for interrupt filters (no sleeping).
#[derive(Debug)]
pub(crate) struct IrqCx(());
/// Execution context token for thread/kproc contexts.
#[derive(Debug)]
pub(crate) struct ThreadCx(());
/// Execution context token passed to `Driver::attach`.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct AttachCx {
    pub(crate) id: DeviceId,
    pub(crate) unit_name: String,
    pub(crate) resources: Vec<Resource>,
}
/// Execution context token passed to `Driver::start`.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StartCx(pub(crate) DeviceId);
/// Execution context token passed to `Driver::stop`.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StopCx {
    pub(crate) id: DeviceId,
    pub(crate) reason: DetachReason,
}

impl IrqCx {
    #[allow(dead_code)]
    pub(crate) const fn new() -> Self {
        Self(())
    }
}

impl ThreadCx {
    #[allow(dead_code)]
    pub(crate) const fn new() -> Self {
        Self(())
    }
}

/// Revocable handle gate protecting a class object ([DRIVER-MODEL.md §4.1]).
///
/// Open `Chan`s hold an `Arc<Gate<T>>`. Once [`Gate::close`] runs during
/// detach, all subsequent [`Gate::enter`] calls fail with `EHUNGUP`
/// (`"i/o on hungup channel"`), and `close` spins until in-flight callers leave.
#[derive(Debug)]
pub(crate) struct Gate<T> {
    inner: T,
    closed: AtomicBool,
    active: AtomicUsize,
}

/// Active borrow through a [`Gate`]; decrements the in-flight counter on drop.
#[derive(Debug)]
pub(crate) struct GateGuard<'a, T> {
    gate: &'a Gate<T>,
}

impl<T> core::ops::Deref for GateGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.gate.inner
    }
}

impl<T> Drop for GateGuard<'_, T> {
    fn drop(&mut self) {
        self.gate.active.fetch_sub(1, Ordering::Release);
    }
}

impl<T> Gate<T> {
    pub(crate) const fn new(inner: T) -> Self {
        Self {
            inner,
            closed: AtomicBool::new(false),
            active: AtomicUsize::new(0),
        }
    }

    /// Enters the gate if it has not been revoked; fails with `EHUNGUP` once
    /// closed.
    pub(crate) fn enter(&self) -> Result<GateGuard<'_, T>> {
        self.active.fetch_add(1, Ordering::AcqRel);
        if self.closed.load(Ordering::Acquire) {
            self.active.fetch_sub(1, Ordering::Release);
            return Err(EHUNGUP.into());
        }
        Ok(GateGuard { gate: self })
    }

    /// Revokes the gate and waits for all in-flight callers to finish.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        while self.active.load(Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }
    }

    #[allow(dead_code)]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

/// Per-binding resource grant counters checked at detach time in verifier mode
/// ([DRIVER-MODEL.md §5.1, §5.3]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GrantCounts {
    pub(crate) mmio: usize,
    pub(crate) irq: usize,
    pub(crate) dma: usize,
}

impl GrantCounts {
    pub(crate) const fn is_empty(self) -> bool {
        self.mmio == 0 && self.irq == 0 && self.dma == 0
    }
}

/// Trait implemented by an active kernel-tier driver binding.
pub(crate) trait DriverBinding: Send {
    fn start(&mut self, _cx: &mut StartCx) -> Result<()> {
        Ok(())
    }
    fn may_detach(&self) -> bool {
        true
    }
    fn stop(&mut self, cx: &mut StopCx);
}

/// Factory function instantiating a driver binding during `attach`.
pub(crate) type AttachFn = fn(&AttachCx) -> Result<Box<dyn DriverBinding>>;

#[derive(Clone, Copy)]
pub(crate) struct RegisteredDriver {
    pub(crate) spec: DriverSpec,
    pub(crate) attach: AttachFn,
}

/// No-op binding used for adopted early devices (UART, APIC/GIC, clock).
struct EarlyBinding;
impl DriverBinding for EarlyBinding {
    fn may_detach(&self) -> bool {
        false
    }
    fn stop(&mut self, _cx: &mut StopCx) {}
}

struct DevMgr {
    tree: DevTree,
    drivers: Vec<RegisteredDriver>,
    bindings: BTreeMap<DeviceId, Box<dyn DriverBinding>>,
    ledger: BTreeMap<DeviceId, GrantCounts>,
    events: Vec<String>,
    frozen: bool,
    verifier: bool,
    root: Option<DeviceId>,
}

const MAX_EVENTS: usize = 256;

impl DevMgr {
    const fn new() -> Self {
        Self {
            tree: DevTree::new(),
            drivers: Vec::new(),
            bindings: BTreeMap::new(),
            ledger: BTreeMap::new(),
            events: Vec::new(),
            frozen: false,
            verifier: cfg!(debug_assertions),
            root: None,
        }
    }

    fn emit(&mut self, line: String) {
        if self.events.len() >= MAX_EVENTS {
            self.events.remove(0);
        }
        self.events.push(line);
    }

    fn specs(&self) -> Vec<DriverSpec> {
        self.drivers.iter().map(|d| d.spec).collect()
    }
}

static DEVMGR: SpinLock<DevMgr> = SpinLock::new(DevMgr::new());

/// Initializes the device tree root and adopts early P1 devices (`console`,
/// `intr`, `clock`) into `#$`.
pub(crate) fn init(arch_name: &str, console_kind: &str) {
    let mut mgr = DEVMGR.lock();
    if mgr.root.is_some() {
        return;
    }
    let root = mgr.tree.add_node(
        None,
        BusIdent::Platform {
            name: String::from(arch_name),
        },
        Vec::new(),
    );
    if let Some(n) = mgr.tree.node_mut(root) {
        n.driver = Some("platform");
        n.unit_name = String::from("root");
        n.state = NodeState::Attached(PowerState::D0);
    }
    mgr.bindings.insert(root, Box::new(EarlyBinding));
    mgr.root = Some(root);

    let early = [
        ("console", console_kind, "cons0"),
        ("intr", arch_name, "intr0"),
        ("clock", arch_name, "clock0"),
    ];
    for (kind, _detail, unit) in early {
        let id = mgr.tree.add_node(
            Some(root),
            BusIdent::Early {
                kind: String::from(kind),
                addr: 0,
            },
            Vec::new(),
        );
        if let Some(n) = mgr.tree.node_mut(id) {
            n.driver = Some("early");
            n.unit_name = String::from(unit);
            n.state = NodeState::Attached(PowerState::D0);
        }
        mgr.bindings.insert(id, Box::new(EarlyBinding));
        let ident = mgr.tree.node(id).map(|n| n.ident.format_ident()).unwrap_or_default();
        mgr.emit(format!("attach {id} {unit} {ident}"));
    }
}

/// Returns the root platform node ID.
pub(crate) fn root_id() -> Option<DeviceId> {
    DEVMGR.lock().root
}

/// Records an active resource grant for `id` in the verifier ledger.
pub(crate) fn ledger_add_mmio(id: DeviceId) {
    DEVMGR.lock().ledger.entry(id).or_default().mmio += 1;
}

/// Releases a previously recorded MMIO grant for `id`.
pub(crate) fn ledger_sub_mmio(id: DeviceId) {
    let mut mgr = DEVMGR.lock();
    let e = mgr.ledger.entry(id).or_default();
    e.mmio = e.mmio.saturating_sub(1);
}

/// Records an active IRQ grant for `id`.
#[allow(dead_code)]
pub(crate) fn ledger_add_irq(id: DeviceId) {
    DEVMGR.lock().ledger.entry(id).or_default().irq += 1;
}

/// Releases an IRQ grant for `id`.
#[allow(dead_code)]
pub(crate) fn ledger_sub_irq(id: DeviceId) {
    let mut mgr = DEVMGR.lock();
    let e = mgr.ledger.entry(id).or_default();
    e.irq = e.irq.saturating_sub(1);
}

/// Records an active DMA grant for `id`.
#[allow(dead_code)]
pub(crate) fn ledger_add_dma(id: DeviceId) {
    DEVMGR.lock().ledger.entry(id).or_default().dma += 1;
}

/// Releases a DMA grant for `id`.
#[allow(dead_code)]
pub(crate) fn ledger_sub_dma(id: DeviceId) {
    let mut mgr = DEVMGR.lock();
    let e = mgr.ledger.entry(id).or_default();
    e.dma = e.dma.saturating_sub(1);
}

/// Registers a kernel driver in the device manager.
pub(crate) fn register_driver(spec: DriverSpec, attach: AttachFn) {
    let mut mgr = DEVMGR.lock();
    if mgr.drivers.iter().any(|d| d.spec.name == spec.name) {
        return;
    }
    mgr.drivers.push(RegisteredDriver { spec, attach });
}

/// Adds a discovered device node under `parent`.
pub(crate) fn add_node(parent: Option<DeviceId>, ident: BusIdent, resources: Vec<Resource>) -> DeviceId {
    let mut mgr = DEVMGR.lock();
    let parent = parent.or(mgr.root);
    mgr.tree.add_node(parent, ident, resources)
}

/// Adds a supplier -> consumer dependency edge.
#[allow(dead_code)]
pub(crate) fn add_dep(supplier: DeviceId, consumer: DeviceId, kind: DepKind) {
    DEVMGR.lock().tree.add_dep(supplier, consumer, kind);
}

/// Runs declarative matching, assigns deterministic unit names, and attaches
/// every matched unbound node in topological order.
pub(crate) fn probe_all() {
    let order = {
        let mut mgr = DEVMGR.lock();
        if mgr.frozen {
            return;
        }
        let specs = mgr.specs();
        if let Err(tie) = devtree::check_driver_tables(&specs) {
            crate::println!("devmgr: driver table tie: {tie}");
            return;
        }
        if let Err(tie) = mgr.tree.match_and_name(&specs) {
            crate::println!("devmgr: match tie: {tie}");
            return;
        }
        match mgr.tree.attach_order() {
            Ok(o) => o,
            Err(cyc) => {
                crate::println!("devmgr: dependency cycle on {} nodes", cyc.members.len());
                return;
            }
        }
    };

    for id in order {
        let _ = attach_one(id);
    }
}

/// Attaches a single matched unbound node.
pub(crate) fn attach_one(id: DeviceId) -> Result<()> {
    let (attach_fn, cx, ident_str, drv_name) = {
        let mut mgr = DEVMGR.lock();
        if mgr.frozen {
            return Ok(());
        }
        let Some(node) = mgr.tree.node(id) else {
            return Err(ENONEXIST.into());
        };
        if !matches!(node.state, NodeState::Unbound) {
            return Ok(());
        }
        let Some(drv_name) = node.driver else {
            return Ok(());
        };
        let Some(reg) = mgr.drivers.iter().find(|d| d.spec.name == drv_name).copied() else {
            return Ok(());
        };
        let cx = AttachCx {
            id,
            unit_name: node.unit_name.clone(),
            resources: node.resources.clone(),
        };
        let ident_str = node.ident.format_ident();
        if let Some(n) = mgr.tree.node_mut(id) {
            n.state = NodeState::Attaching;
        }
        (reg.attach, cx, ident_str, drv_name)
    };

    match attach_fn(&cx) {
        Ok(mut binding) => {
            let mut scx = StartCx(id);
            if let Err(e) = binding.start(&mut scx) {
                let mut stop_cx = StopCx {
                    id,
                    reason: DetachReason::Forced,
                };
                binding.stop(&mut stop_cx);
                drop(binding);
                let mut mgr = DEVMGR.lock();
                if let Some(n) = mgr.tree.node_mut(id) {
                    n.state = NodeState::Failed(String::from(e.as_str()));
                }
                drop(mgr);
                crate::println!(
                    "devmgr: {} ({ident_str}): driver {drv_name} start failed: {}",
                    cx.unit_name,
                    e.as_str()
                );
                return Err(e);
            }
            let mut mgr = DEVMGR.lock();
            mgr.bindings.insert(id, binding);
            let unit = if let Some(n) = mgr.tree.node_mut(id) {
                n.state = NodeState::Attached(PowerState::D0);
                n.unit_name.clone()
            } else {
                String::new()
            };
            mgr.emit(format!("attach {id} {unit} {ident_str}"));
            Ok(())
        }
        Err(e) => {
            let mut mgr = DEVMGR.lock();
            if let Some(n) = mgr.tree.node_mut(id) {
                n.state = NodeState::Failed(String::from(e.as_str()));
            }
            drop(mgr);
            crate::println!(
                "devmgr: {} ({ident_str}): driver {drv_name} attach failed: {}",
                cx.unit_name,
                e.as_str()
            );
            Err(e)
        }
    }
}

/// Detaches `id` (and its attached consumers/children first), calls `stop`,
/// drops the binding, and verifies zero leaked grants in verifier mode.
pub(crate) fn detach(id: DeviceId, reason: DetachReason) -> Result<()> {
    let dependents: Vec<DeviceId> = {
        let mgr = DEVMGR.lock();
        if mgr.tree.node(id).is_none() {
            return Err(ENONEXIST.into());
        }
        mgr.tree
            .edges()
            .iter()
            .filter(|e| e.supplier == id)
            .map(|e| e.consumer)
            .collect()
    };

    for dep in dependents {
        let attached = DEVMGR
            .lock()
            .tree
            .node(dep)
            .is_some_and(|n| matches!(n.state, NodeState::Attached(_)));
        if attached {
            detach(dep, DetachReason::Parent)?;
        }
    }

    let (mut binding, unit, verifier) = {
        let mut mgr = DEVMGR.lock();
        let Some(b) = mgr.bindings.get(&id) else {
            return Ok(());
        };
        if reason == DetachReason::Requested && !b.may_detach() {
            return Err("device busy or cannot detach".into());
        }
        let unit = mgr.tree.node(id).map(|n| n.unit_name.clone()).unwrap_or_default();
        if let Some(n) = mgr.tree.node_mut(id) {
            n.state = NodeState::Detaching(reason);
        }
        let b = mgr.bindings.remove(&id).unwrap();
        (b, unit, mgr.verifier)
    };

    let mut stop_cx = StopCx { id, reason };
    binding.stop(&mut stop_cx);
    drop(binding);

    let mut mgr = DEVMGR.lock();
    let leaked = mgr.ledger.remove(&id).unwrap_or_default();
    if verifier && !leaked.is_empty() {
        crate::println!(
            "devmgr: verifier: node {id} ({unit}) leaked grants: mmio={} irq={} dma={}",
            leaked.mmio,
            leaked.irq,
            leaked.dma
        );
    }
    if let Some(n) = mgr.tree.node_mut(id) {
        n.state = NodeState::Unbound;
    }
    mgr.emit(format!("detach {id} {unit} {}", reason.as_str()));
    Ok(())
}

/// Detaches `id` with `DetachReason::Reset` and attaches it again.
pub(crate) fn reset(id: DeviceId) -> Result<()> {
    detach(id, DetachReason::Reset)?;
    attach_one(id)
}

/// Quiesces every attached binding in reverse topological `shutdown_order()`
/// before ACPI S5 power-off or system reset ([DRIVER-MODEL.md §4.4]).
pub(crate) fn quiesce_all() {
    let order = {
        let mgr = DEVMGR.lock();
        mgr.tree.shutdown_order().unwrap_or_default()
    };
    for id in order {
        let _ = detach(id, DetachReason::Shutdown);
    }
}

/// Handles a write to `#$/ctl`.
pub(crate) fn write_global_ctl(cmd: &str) -> Result<()> {
    match cmd.trim() {
        "freeze" => {
            DEVMGR.lock().frozen = true;
            Ok(())
        }
        "thaw" => {
            DEVMGR.lock().frozen = false;
            probe_all();
            Ok(())
        }
        "rescan" => {
            probe_all();
            Ok(())
        }
        _ => Err(EBADCTL.into()),
    }
}

/// Handles a write to `#$/<id>/ctl`.
pub(crate) fn write_node_ctl(id: DeviceId, cmd: &str) -> Result<()> {
    let words: Vec<&str> = cmd.split_ascii_whitespace().collect();
    match words.as_slice() {
        ["detach"] => detach(id, DetachReason::Requested),
        ["detach", "force"] => detach(id, DetachReason::Forced),
        ["attach"] => attach_one(id),
        ["reset"] => reset(id),
        ["driver", name] => {
            let mut mgr = DEVMGR.lock();
            let Some(reg) = mgr.drivers.iter().find(|d| d.spec.name == *name).copied() else {
                return Err(ENONEXIST.into());
            };
            if let Some(n) = mgr.tree.node_mut(id) {
                n.driver = Some(reg.spec.name);
            }
            Ok(())
        }
        _ => Err(EBADCTL.into()),
    }
}

/// Snapshot queries for `#$` (`port/devpnp.rs`).
pub(crate) fn node_ids() -> Vec<DeviceId> {
    DEVMGR.lock().tree.nodes().iter().map(|n| n.id).collect()
}

pub(crate) fn node_exists(id: DeviceId) -> bool {
    DEVMGR.lock().tree.node(id).is_some()
}

pub(crate) fn format_events() -> String {
    let mgr = DEVMGR.lock();
    let mut out = String::new();
    for line in &mgr.events {
        let _ = writeln!(out, "{line}");
    }
    out
}

pub(crate) fn format_waiting() -> String {
    DEVMGR.lock().tree.format_waiting()
}

pub(crate) fn format_graph() -> String {
    DEVMGR.lock().tree.format_graph()
}

pub(crate) fn format_node_file(id: DeviceId, field: &str) -> Result<String> {
    let mgr = DEVMGR.lock();
    let Some(n) = mgr.tree.node(id) else {
        return Err(ENONEXIST.into());
    };
    let s = match field {
        "name" => {
            if n.unit_name.is_empty() {
                String::new()
            } else {
                format!("{}\n", n.unit_name)
            }
        }
        "status" => mgr.tree.format_status(id),
        "ident" => format!("{}\n", n.ident.format_ident()),
        "res" => {
            let mut out = String::new();
            for r in &n.resources {
                let _ = writeln!(out, "{}", r.format_line());
            }
            out
        }
        "deps" => mgr.tree.format_deps(id),
        "parent" => n.parent.map_or_else(String::new, |p| format!("{p}\n")),
        _ => return Err(EPERM.into()),
    };
    Ok(s)
}

pub(crate) fn node_children(id: DeviceId) -> Vec<DeviceId> {
    DEVMGR
        .lock()
        .tree
        .node(id)
        .map(|n| n.children.clone())
        .unwrap_or_default()
}

pub(crate) mod ktests {
    use alloc::boxed::Box;
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use devtree::{BusIdent, DetachReason, DeviceId, DriverSpec, MatchEntry, Naming, NodeState, Rank};

    use super::{AttachCx, DriverBinding, Gate, StopCx};
    use crate::port::ktest::TestResult;

    static STOPPED: AtomicUsize = AtomicUsize::new(0);

    struct DummyBinding {
        id: DeviceId,
        gate: Arc<Gate<u32>>,
    }

    impl DriverBinding for DummyBinding {
        fn stop(&mut self, _cx: &mut StopCx) {
            self.gate.close();
            super::ledger_sub_mmio(self.id);
            STOPPED.fetch_add(1, Ordering::SeqCst);
        }
    }

    static LAST_GATE: crate::port::lock::SpinLock<Option<Arc<Gate<u32>>>> = crate::port::lock::SpinLock::new(None);

    #[allow(clippy::unnecessary_wraps)]
    fn dummy_attach(cx: &AttachCx) -> crate::port::error::Result<Box<dyn DriverBinding>> {
        super::ledger_add_mmio(cx.id);
        let gate = Arc::new(Gate::new(42));
        *LAST_GATE.lock() = Some(Arc::clone(&gate));
        Ok(Box::new(DummyBinding { id: cx.id, gate }))
    }

    const DUMMY_SPEC: DriverSpec = DriverSpec {
        name: "ktest-dummy",
        naming: Naming::Indexed("dummy"),
        matches: &[MatchEntry::Early {
            kind: "ktest-dummy-dev",
            rank: Rank::Exact,
        }],
        user_tier: false,
    };

    pub(crate) fn lifecycle_and_gate() -> TestResult {
        if super::root_id().is_none() {
            return Err("devmgr root not initialized".into());
        }
        STOPPED.store(0, Ordering::SeqCst);
        super::register_driver(DUMMY_SPEC, dummy_attach);
        let id = super::add_node(
            None,
            BusIdent::Early {
                kind: String::from("ktest-dummy-dev"),
                addr: 0x1234,
            },
            Vec::new(),
        );
        super::probe_all();

        let status = super::format_node_file(id, "status").map_err(|_| "status failed")?;
        if !status.starts_with("attached ktest-dummy d0 dummy") {
            return Err("dummy node did not attach".into());
        }
        let gate = LAST_GATE.lock().clone().ok_or("no gate created")?;
        {
            let guard = gate.enter().map_err(|_| "gate enter failed while attached")?;
            if *guard != 42 {
                return Err("gate value mismatch".into());
            }
        }

        // Detach must revoke the gate (subsequent enters fail with Hungup) and call stop.
        super::detach(id, DetachReason::Requested).map_err(|_| "detach failed")?;
        if STOPPED.load(Ordering::SeqCst) != 1 {
            return Err("stop not called on detach".into());
        }
        if gate.enter().is_ok() {
            return Err("gate stayed open after detach".into());
        }
        let unbound = super::DEVMGR
            .lock()
            .tree
            .node(id)
            .is_some_and(|n| matches!(n.state, NodeState::Unbound));
        if !unbound {
            return Err("node not Unbound after detach".into());
        }

        // Re-attach via reset/attach works cleanly.
        super::attach_one(id).map_err(|_| "re-attach failed")?;
        super::detach(id, DetachReason::Requested).map_err(|_| "final detach failed")?;
        Ok(())
    }
}
