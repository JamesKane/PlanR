//! Device tree model, declarative matching, dependency graph, deterministic
//! enumeration-order naming, and `#$` text formatting ([DRIVER-MODEL.md §4, §6]).
//!
//! Pure `no_std` + `alloc`, host-tested against `oracle/acpi-corpus`.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Write as _};

/// Stable index of a node in a [`DevTree`] (also its directory name in `#$`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub u32);

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// ACPI / PCI device power state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerState {
    D0,
    D1,
    D2,
    D3Hot,
    D3Cold,
    Off,
}

impl PowerState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            PowerState::D0 => "d0",
            PowerState::D1 => "d1",
            PowerState::D2 => "d2",
            PowerState::D3Hot => "d3hot",
            PowerState::D3Cold => "d3cold",
            PowerState::Off => "off",
        }
    }
}

/// Why a matched node has not attached yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitReason {
    Supplier(DeviceId),
    Unresolved(String),
    Frozen,
}

/// Why a binding is detaching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachReason {
    Requested,
    Forced,
    Parent,
    Gone,
    Shutdown,
    Reset,
    DriverChange,
    ServerExit,
}

impl DetachReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            DetachReason::Requested => "requested",
            DetachReason::Forced => "forced",
            DetachReason::Parent => "parent",
            DetachReason::Gone => "gone",
            DetachReason::Shutdown => "shutdown",
            DetachReason::Reset => "reset",
            DetachReason::DriverChange => "driver-change",
            DetachReason::ServerExit => "server-exit",
        }
    }
}

/// Lifecycle state of one device node ([DRIVER-MODEL.md §4.2]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeState {
    Unbound,
    Waiting(WaitReason),
    Attaching,
    Attached(PowerState),
    Detaching(DetachReason),
    Failed(String),
    Gone,
}

impl NodeState {
    #[must_use]
    pub fn kind_str(&self) -> &'static str {
        match self {
            NodeState::Unbound => "unbound",
            NodeState::Waiting(_) => "waiting",
            NodeState::Attaching => "attaching",
            NodeState::Attached(_) => "attached",
            NodeState::Detaching(_) => "detaching",
            NodeState::Failed(_) => "failed",
            NodeState::Gone => "gone",
        }
    }
}

/// Bus-level identity of a discovered device node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusIdent {
    Platform {
        name: String,
    },
    Early {
        kind: String,
        addr: u64,
    },
    Pci {
        seg: u16,
        bus: u8,
        dev: u8,
        func: u8,
        vendor: u16,
        device: u16,
        sub_vendor: u16,
        sub_device: u16,
        class: u32,
        rev: u8,
    },
    Acpi {
        path: String,
        hid: String,
        cid: Vec<String>,
        uid: Option<String>,
    },
}

impl BusIdent {
    /// Formats the `ident` file line ([DRIVER-MODEL.md §6.1]).
    #[must_use]
    pub fn format_ident(&self) -> String {
        match self {
            BusIdent::Platform { name } => format!("platform {name}"),
            BusIdent::Early { kind, addr } => format!("early {kind} {addr:#x}"),
            BusIdent::Pci {
                seg,
                bus,
                dev,
                func,
                vendor,
                device,
                sub_vendor,
                sub_device,
                class,
                rev,
            } => format!(
                "pci {seg:04x}:{bus:02x}:{dev:02x}.{func} {vendor:04x}:{device:04x} sub {sub_vendor:04x}:{sub_device:04x} class {class:06x} rev {rev:02x}"
            ),
            BusIdent::Acpi { path, hid, uid, .. } => match uid {
                Some(u) => format!("acpi {path} hid {hid} uid {u}"),
                None => format!("acpi {path} hid {hid}"),
            },
        }
    }
}

/// Hardware resource advertised by firmware or a parent bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    Mmio { base: u64, len: u64, prefetchable: bool },
    IoPort { base: u16, len: u16 },
    Irq { gsi: u32, level: bool, active_low: bool },
    Msi { count: u16 },
    Pcc { subspace: u8 },
}

impl Resource {
    /// Formats one line of `#$/N/res`.
    #[must_use]
    pub fn format_line(&self) -> String {
        match *self {
            Resource::Mmio {
                base,
                len,
                prefetchable,
            } => {
                let pf = if prefetchable { " prefetch" } else { "" };
                format!("mmio {base:#x} {len:#x}{pf}")
            }
            Resource::IoPort { base, len } => format!("ioport {base:#x} {len:#x}"),
            Resource::Irq { gsi, level, active_low } => {
                let trig = if level { "level" } else { "edge" };
                let pol = if active_low { "low" } else { "high" };
                format!("irq {gsi} {trig} {pol}")
            }
            Resource::Msi { count } => format!("msi {count}"),
            Resource::Pcc { subspace } => format!("pcc {subspace}"),
        }
    }
}

/// Match precedence: higher value wins ([DRIVER-MODEL.md §4.5]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i32)]
pub enum Rank {
    Fallback = -1000,
    Class = -100,
    Default = -20,
    Vendor = -10,
    Exact = 0,
}

/// Declarative PCI match entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciMatch {
    pub vendor: Option<u16>,
    pub device: Option<u16>,
    pub class: Option<u32>,
    pub class_mask: u32,
    pub rank: Rank,
    pub quirks: u32,
}

impl PciMatch {
    #[must_use]
    pub const fn class(class: u32) -> Self {
        Self {
            vendor: None,
            device: None,
            class: Some(class),
            class_mask: 0x00ff_ffff,
            rank: Rank::Class,
            quirks: 0,
        }
    }

    #[must_use]
    pub const fn device(vendor: u16, device: u16) -> Self {
        Self {
            vendor: Some(vendor),
            device: Some(device),
            class: None,
            class_mask: 0,
            rank: Rank::Exact,
            quirks: 0,
        }
    }

    #[must_use]
    pub const fn with_rank(mut self, rank: Rank) -> Self {
        self.rank = rank;
        self
    }

    #[must_use]
    pub const fn with_quirks(mut self, quirks: u32) -> Self {
        self.quirks = quirks;
        self
    }

    #[must_use]
    pub const fn matches_pci(&self, vendor: u16, device: u16, class: u32) -> bool {
        if let Some(v) = self.vendor
            && v != vendor
        {
            return false;
        }
        if let Some(d) = self.device
            && d != device
        {
            return false;
        }
        if let Some(c) = self.class
            && (class & self.class_mask) != (c & self.class_mask)
        {
            return false;
        }
        true
    }
}

/// Declarative match rule for a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchEntry {
    Pci(PciMatch),
    Acpi { hid: &'static str, rank: Rank, quirks: u32 },
    Early { kind: &'static str, rank: Rank },
}

/// How unit names are generated for a driver's devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Naming {
    /// `<prefix><0..>` (e.g. `ether0`, `usbxhci0`, `uart0`).
    Indexed(&'static str),
    /// 9front `#S` letter scheme: `sd<base_letter + idx>` (e.g. `sdN`, `sdE`, `sdF`).
    SdLetter(u8),
}

/// Static declaration of one driver in the kernel's reviewed driver table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverSpec {
    pub name: &'static str,
    pub naming: Naming,
    pub matches: &'static [MatchEntry],
    pub user_tier: bool,
}

/// Two drivers matched the same device (or rule) at equal top rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TieError {
    pub first: &'static str,
    pub second: &'static str,
    pub rank: Rank,
}

impl fmt::Display for TieError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "driver match tie at rank {:?}: {} vs {}",
            self.rank, self.first, self.second
        )
    }
}

/// Evaluates `drivers` against `ident`, returning the winning driver index and
/// quirks mask, or `Err(TieError)` if two drivers tie at the highest rank.
pub fn match_driver(ident: &BusIdent, drivers: &[DriverSpec]) -> Result<Option<(usize, u32)>, TieError> {
    let mut best: Option<(usize, Rank, u32)> = None;

    for (idx, drv) in drivers.iter().enumerate() {
        let mut drv_best: Option<(Rank, u32)> = None;
        for rule in drv.matches {
            let hit = match (ident, rule) {
                (
                    BusIdent::Pci {
                        vendor, device, class, ..
                    },
                    MatchEntry::Pci(pm),
                ) if pm.matches_pci(*vendor, *device, *class) => Some((pm.rank, pm.quirks)),
                (
                    BusIdent::Acpi { hid, cid, .. },
                    MatchEntry::Acpi {
                        hid: want,
                        rank,
                        quirks,
                    },
                ) if hid == want || cid.iter().any(|c| c == want) => Some((*rank, *quirks)),
                (BusIdent::Early { kind, .. }, MatchEntry::Early { kind: want, rank }) if kind == want => {
                    Some((*rank, 0))
                }
                _ => None,
            };
            if let Some((r, q)) = hit
                && drv_best.is_none_or(|(br, _)| r > br)
            {
                drv_best = Some((r, q));
            }
        }
        if let Some((r, q)) = drv_best {
            match best {
                None => best = Some((idx, r, q)),
                Some((_, br, _)) if r > br => best = Some((idx, r, q)),
                Some((bi, br, _)) if r == br => {
                    return Err(TieError {
                        first: drivers[bi].name,
                        second: drv.name,
                        rank: r,
                    });
                }
                Some(_) => {}
            }
        }
    }

    Ok(best.map(|(idx, _, q)| (idx, q)))
}

/// Static table sanity check: verifies no two drivers declare identical match
/// entries at the same rank (intended for CI).
pub fn check_driver_tables(drivers: &[DriverSpec]) -> Result<(), TieError> {
    for (i, a) in drivers.iter().enumerate() {
        for b in &drivers[i + 1..] {
            for ra in a.matches {
                for rb in b.matches {
                    if ra == rb {
                        let rank = match *ra {
                            MatchEntry::Pci(pm) => pm.rank,
                            MatchEntry::Acpi { rank, .. } | MatchEntry::Early { rank, .. } => rank,
                        };
                        return Err(TieError {
                            first: a.name,
                            second: b.name,
                            rank,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

/// Whether a dependency edge blocks attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepKind {
    Required,
    Optional,
}

impl DepKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            DepKind::Required => "required",
            DepKind::Optional => "optional",
        }
    }
}

/// Directed supplier -> consumer dependency edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepEdge {
    pub supplier: DeviceId,
    pub consumer: DeviceId,
    pub kind: DepKind,
}

/// Error returned when required dependency edges contain a cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleError {
    pub members: Vec<DeviceId>,
}

/// One node in the device tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceNode {
    pub id: DeviceId,
    pub parent: Option<DeviceId>,
    pub children: Vec<DeviceId>,
    pub ident: BusIdent,
    pub resources: Vec<Resource>,
    pub driver: Option<&'static str>,
    pub unit_name: String,
    pub state: NodeState,
    pub unresolved_deps: Vec<String>,
}

/// The complete device tree, dependency graph, and `#$` formatting engine.
#[derive(Debug, Default)]
pub struct DevTree {
    nodes: Vec<DeviceNode>,
    edges: Vec<DepEdge>,
}

impl DevTree {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            edges: Vec::new(),
        }
    }

    /// Adds a discovered node as a child of `parent` (adding a required
    /// parent -> child dependency edge automatically).
    pub fn add_node(&mut self, parent: Option<DeviceId>, ident: BusIdent, resources: Vec<Resource>) -> DeviceId {
        #[allow(clippy::cast_possible_truncation)]
        let id = DeviceId(self.nodes.len() as u32);
        self.nodes.push(DeviceNode {
            id,
            parent,
            children: Vec::new(),
            ident,
            resources,
            driver: None,
            unit_name: String::new(),
            state: NodeState::Unbound,
            unresolved_deps: Vec::new(),
        });
        if let Some(pid) = parent {
            if let Some(p) = self.nodes.get_mut(pid.0 as usize) {
                p.children.push(id);
            }
            self.add_dep(pid, id, DepKind::Required);
        }
        id
    }

    /// Adds a supplier -> consumer dependency edge (deduplicating identical edges).
    pub fn add_dep(&mut self, supplier: DeviceId, consumer: DeviceId, kind: DepKind) {
        if supplier == consumer {
            return;
        }
        if !self
            .edges
            .iter()
            .any(|e| e.supplier == supplier && e.consumer == consumer && e.kind == kind)
        {
            self.edges.push(DepEdge {
                supplier,
                consumer,
                kind,
            });
        }
    }

    /// Records a firmware supplier reference that no node satisfies (e.g. Orange
    /// Pi's dangling `\_SB.I2C0.UXC0`).
    pub fn add_unresolved(&mut self, consumer: DeviceId, target: String) {
        if let Some(n) = self.node_mut(consumer) {
            if !n.unresolved_deps.contains(&target) {
                n.unresolved_deps.push(target.clone());
            }
            if matches!(n.state, NodeState::Unbound) {
                n.state = NodeState::Waiting(WaitReason::Unresolved(target));
            }
        }
    }

    #[must_use]
    pub fn nodes(&self) -> &[DeviceNode] {
        &self.nodes
    }

    #[must_use]
    pub fn node(&self, id: DeviceId) -> Option<&DeviceNode> {
        self.nodes.get(id.0 as usize)
    }

    pub fn node_mut(&mut self, id: DeviceId) -> Option<&mut DeviceNode> {
        self.nodes.get_mut(id.0 as usize)
    }

    #[must_use]
    pub fn edges(&self) -> &[DepEdge] {
        &self.edges
    }

    /// Matches every unbound node against `drivers` in deterministic
    /// enumeration order (`DeviceId` order) and assigns stable unit names
    /// before any driver attaches ([DRIVER-MODEL.md §4.3]).
    pub fn match_and_name(&mut self, drivers: &[DriverSpec]) -> Result<(), TieError> {
        let mut indexed_counts: BTreeMap<&'static str, u32> = BTreeMap::new();
        let mut sd_counts: BTreeMap<u8, u8> = BTreeMap::new();

        for node in &mut self.nodes {
            if node.driver.is_some() {
                continue;
            }
            if let Some((idx, _quirks)) = match_driver(&node.ident, drivers)? {
                let spec = drivers[idx];
                node.driver = Some(spec.name);
                node.unit_name = match spec.naming {
                    Naming::Indexed(prefix) => {
                        let n = indexed_counts.entry(prefix).or_insert(0);
                        let name = format!("{prefix}{n}");
                        *n += 1;
                        name
                    }
                    Naming::SdLetter(base) => {
                        let offset = sd_counts.entry(base).or_insert(0);
                        let letter = base.saturating_add(*offset) as char;
                        *offset = offset.saturating_add(1);
                        format!("sd{letter}")
                    }
                };
            }
        }
        Ok(())
    }

    /// Deterministic topological order over all required dependency edges
    /// (Kahn's algorithm breaking ties by lowest `DeviceId`).
    pub fn attach_order(&self) -> Result<Vec<DeviceId>, CycleError> {
        let n = self.nodes.len();
        let mut indeg = alloc::vec![0usize; n];
        let mut adj: Vec<Vec<usize>> = alloc::vec![Vec::new(); n];

        for e in &self.edges {
            if e.kind == DepKind::Required {
                let s = e.supplier.0 as usize;
                let c = e.consumer.0 as usize;
                if s < n && c < n {
                    adj[s].push(c);
                    indeg[c] += 1;
                }
            }
        }

        let mut ready: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
        let mut order = Vec::with_capacity(n);

        while !ready.is_empty() {
            // Deterministic lowest-id pop.
            ready.sort_unstable();
            let u = ready.remove(0);
            #[allow(clippy::cast_possible_truncation)]
            order.push(DeviceId(u as u32));
            for &v in &adj[u] {
                indeg[v] -= 1;
                if indeg[v] == 0 {
                    ready.push(v);
                }
            }
        }

        if order.len() != n {
            #[allow(clippy::cast_possible_truncation)]
            let members = (0..n).filter(|&i| indeg[i] > 0).map(|i| DeviceId(i as u32)).collect();
            return Err(CycleError { members });
        }

        Ok(order)
    }

    /// Reverse topological order for shutdown, reboot, and suspend.
    pub fn shutdown_order(&self) -> Result<Vec<DeviceId>, CycleError> {
        let mut order = self.attach_order()?;
        order.reverse();
        Ok(order)
    }

    /// Formats `#$/N/status`.
    #[must_use]
    pub fn format_status(&self, id: DeviceId) -> String {
        let Some(n) = self.node(id) else {
            return String::new();
        };
        let drv = n.driver.unwrap_or("none");
        let power = match n.state {
            NodeState::Attached(p) => p.as_str(),
            _ => "off",
        };
        let unit = if n.unit_name.is_empty() { "-" } else { &n.unit_name };
        format!("{} {drv} {power} {unit}\n", n.state.kind_str())
    }

    /// Formats `#$/N/deps`.
    #[must_use]
    pub fn format_deps(&self, id: DeviceId) -> String {
        let mut out = String::new();
        for e in &self.edges {
            if e.consumer == id
                && let Some(sup) = self.node(e.supplier)
            {
                let _ = writeln!(out, "{} {} {}", e.kind.as_str(), e.supplier, sup.state.kind_str());
            }
        }
        if let Some(n) = self.node(id) {
            for u in &n.unresolved_deps {
                let _ = writeln!(out, "required unresolved {u}");
            }
        }
        out
    }

    /// Formats `#$/graph` (one `supplier -> consumer kind` edge per line).
    #[must_use]
    pub fn format_graph(&self) -> String {
        let mut out = String::new();
        for e in &self.edges {
            let _ = writeln!(out, "{} -> {} {}", e.supplier, e.consumer, e.kind.as_str());
        }
        out
    }

    /// Formats `#$/waiting` (every `Waiting` node and its reason).
    #[must_use]
    pub fn format_waiting(&self) -> String {
        let mut out = String::new();
        for n in &self.nodes {
            if let NodeState::Waiting(reason) = &n.state {
                let detail = match reason {
                    WaitReason::Supplier(s) => format!("supplier {s}"),
                    WaitReason::Unresolved(p) => format!("unresolved {p}"),
                    WaitReason::Frozen => String::from("frozen"),
                };
                let _ = writeln!(out, "{} {} {detail}", n.id, n.ident.format_ident());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const TEST_DRIVERS: &[DriverSpec] = &[
        DriverSpec {
            name: "nvme",
            naming: Naming::SdLetter(b'N'),
            matches: &[MatchEntry::Pci(PciMatch::class(0x01_08_02))],
            user_tier: false,
        },
        DriverSpec {
            name: "ahci",
            naming: Naming::SdLetter(b'E'),
            matches: &[MatchEntry::Pci(PciMatch::class(0x01_06_01))],
            user_tier: false,
        },
        DriverSpec {
            name: "virtio-blk",
            naming: Naming::SdLetter(b'F'),
            matches: &[MatchEntry::Pci(PciMatch::device(0x1af4, 0x1042))],
            user_tier: false,
        },
        DriverSpec {
            name: "xhci",
            naming: Naming::Indexed("usbxhci"),
            matches: &[
                MatchEntry::Pci(PciMatch::class(0x0c_03_30)),
                MatchEntry::Acpi {
                    hid: "PNP0D10",
                    rank: Rank::Default,
                    quirks: 0,
                },
            ],
            user_tier: false,
        },
    ];

    #[test]
    fn matching_naming_and_order() {
        check_driver_tables(TEST_DRIVERS).expect("no ties");

        let mut tree = DevTree::new();
        let root = tree.add_node(
            None,
            BusIdent::Platform {
                name: String::from("root"),
            },
            Vec::new(),
        );
        let pci_bus = tree.add_node(
            Some(root),
            BusIdent::Acpi {
                path: String::from("\\_SB.PCI0"),
                hid: String::from("PNP0A08"),
                cid: Vec::new(),
                uid: Some(String::from("0")),
            },
            Vec::new(),
        );
        let nvme0 = tree.add_node(
            Some(pci_bus),
            BusIdent::Pci {
                seg: 0,
                bus: 1,
                dev: 0,
                func: 0,
                vendor: 0x144d,
                device: 0xa80a,
                sub_vendor: 0,
                sub_device: 0,
                class: 0x01_08_02,
                rev: 0,
            },
            alloc::vec![Resource::Msi { count: 4 }],
        );
        let nvme1 = tree.add_node(
            Some(pci_bus),
            BusIdent::Pci {
                seg: 0,
                bus: 2,
                dev: 0,
                func: 0,
                vendor: 0x1e0f,
                device: 0x0001,
                sub_vendor: 0,
                sub_device: 0,
                class: 0x01_08_02,
                rev: 0,
            },
            Vec::new(),
        );
        let vblk = tree.add_node(
            Some(pci_bus),
            BusIdent::Pci {
                seg: 0,
                bus: 0,
                dev: 4,
                func: 0,
                vendor: 0x1af4,
                device: 0x1042,
                sub_vendor: 0,
                sub_device: 0,
                class: 0x01_00_00,
                rev: 1,
            },
            Vec::new(),
        );
        let xhci_acpi = tree.add_node(
            Some(root),
            BusIdent::Acpi {
                path: String::from("\\_SB.XHC0"),
                hid: String::from("PNP0D10"),
                cid: Vec::new(),
                uid: Some(String::from("0")),
            },
            Vec::new(),
        );

        tree.match_and_name(TEST_DRIVERS).expect("match_and_name");
        assert_eq!(tree.node(nvme0).unwrap().unit_name, "sdN");
        assert_eq!(tree.node(nvme1).unwrap().unit_name, "sdO");
        assert_eq!(tree.node(vblk).unwrap().unit_name, "sdF");
        assert_eq!(tree.node(xhci_acpi).unwrap().unit_name, "usbxhci0");

        let order = tree.attach_order().expect("acyclic");
        assert_eq!(order[0], root);
        let shut = tree.shutdown_order().expect("shutdown");
        assert_eq!(*shut.last().unwrap(), root);
        assert!(tree.format_graph().contains("0 -> 1 required"));
    }

    #[test]
    fn tie_and_cycle_detected() {
        const DUP: &[DriverSpec] = &[
            DriverSpec {
                name: "drv_a",
                naming: Naming::Indexed("a"),
                matches: &[MatchEntry::Pci(PciMatch::class(0x01_08_02))],
                user_tier: false,
            },
            DriverSpec {
                name: "drv_b",
                naming: Naming::Indexed("b"),
                matches: &[MatchEntry::Pci(PciMatch::class(0x01_08_02))],
                user_tier: false,
            },
        ];
        assert!(check_driver_tables(DUP).is_err());

        let mut tree = DevTree::new();
        let a = tree.add_node(
            None,
            BusIdent::Early {
                kind: String::from("a"),
                addr: 0,
            },
            Vec::new(),
        );
        let b = tree.add_node(
            None,
            BusIdent::Early {
                kind: String::from("b"),
                addr: 1,
            },
            Vec::new(),
        );
        tree.add_dep(a, b, DepKind::Required);
        tree.add_dep(b, a, DepKind::Required);
        assert!(tree.attach_order().is_err());
    }

    struct SliceMem<'a>(&'a [u8]);

    impl acpi::PhysMem for SliceMem<'_> {
        fn read(&self, phys: u64, len: usize) -> Option<&[u8]> {
            let start = usize::try_from(phys).ok()?;
            self.0.get(start..start + len)
        }
    }

    #[test]
    fn builds_tree_from_acpi_corpus_mcfg_and_iort() {
        let corpus = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../oracle/acpi-corpus");
        for board in ["qemu-q35", "qemu-virt", "ryzen-x870e", "opi6p"] {
            let dir = corpus.join(board);
            let mut tree = DevTree::new();
            let root = tree.add_node(
                None,
                BusIdent::Platform {
                    name: String::from(board),
                },
                Vec::new(),
            );
            if let Ok(mcfg) = std::fs::read(dir.join("MCFG.dat"))
                && let Ok(sdt) = acpi::Sdt::read(&SliceMem(&mcfg), 0)
            {
                for entry in acpi::mcfg_entries(sdt) {
                    let len = (u64::from(entry.bus_end) - u64::from(entry.bus_start) + 1) << 20;
                    tree.add_node(
                        Some(root),
                        BusIdent::Acpi {
                            path: format!("\\_SB.PCI{}", entry.segment),
                            hid: String::from("PNP0A08"),
                            cid: Vec::new(),
                            uid: Some(format!("{}", entry.bus_start)),
                        },
                        alloc::vec![Resource::Mmio {
                            base: entry.base,
                            len,
                            prefetchable: false,
                        }],
                    );
                }
            }
            if let Ok(iort_bytes) = std::fs::read(dir.join("IORT.dat"))
                && let Ok(sdt) = acpi::Sdt::read(&SliceMem(&iort_bytes), 0)
            {
                let iort = acpi::Iort::new(sdt);
                let mut its_count = 0usize;
                for node in iort.nodes() {
                    if matches!(node.kind, acpi::IortKind::ItsGroup(_)) {
                        its_count += 1;
                    }
                }
                assert!(its_count >= 1, "{board}: expected ITS group in IORT");
            }
            assert!(tree.nodes().len() >= 2, "{board}: expected MCFG host bridge nodes");
            assert!(tree.attach_order().is_ok(), "{board}: tree must be acyclic");
        }
    }
}
