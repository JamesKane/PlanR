# Roadmap

Phases are ordered by dependency, not by calendar. Each one ends with an
**exit criterion** that can be shown in QEMU (later on hardware) and
checked by an automated test. Some tracks run in parallel; see
[Parallel tracks](#parallel-tracks).

For slice-by-slice implementation history of completed phases, see
`git log` and [HANDOFF.md](HANDOFF.md).

```
P0 Foundations ✅
 └─ P1 Boot & bring-up (amd64 + arm64) ✅
     └─ P2 Kernel core (procs, namespaces, Chan/Dev, syscalls) ✅
         ├─ P3 Userland bootstrap (libr, rc, core cmds, lib9p) ✅
         │   ├─ P5 Network & distribution (/net, auth, cpu, TLS)
         │   │   └─ P6 Graphics & interactive (draw, rio, acme, sam)
         │   └─ P8 Toolchain (APE2, Rust std port, self-host)
         └─ P4 Devices & storage (PCIe, virtio, NVMe, xHCI, fs)  ◀ next
             └─ P7 Real hardware (Ryzen, Orange Pi 6 Plus)
                 └─ P9 Accelerators & SoC (IOMMU, GPU, NPU, DPU, power)
                     └─ P10 Hardening → 1.0
```

## Status summary

| Phase | State | Notes |
|---|---|---|
| **P0** Foundations | ✅ Done | Workspace, zero-dep rule (`xtask deps`), reproducible GPT/FAT32 images, CI (`fmt`, pedantic `clippy`, QEMU). Open: hosted CI & contribution guide. |
| **P1** Boot & bring-up | ✅ Done | `9boot` UEFI loader, amd64 & arm64 (EL2/EL1) bring-up, ACPI table parser + corpus, traps/backtraces, APIC/GICv3, timers, SMP, GOP console & log ring, SMEP/SMAP/UMIP/PAN. Passed on both reference boards. Deferred: arm64 BTI (needs stable Rust support). |
| **P2** Kernel core | ✅ Done | Buddy frames, slab heap, `trait Mmu`, preemptive SMP scheduler, syscall ABI (`lib/abi`), segments/CoW `rfork`/ELF `exec`, `Chan`/`Dev` & namespaces (`#/ #c #d #e #p #r #s #| #M #P`), `qio`, notes, timers, semaphores. Audited against 9front; passed on both reference boards. |
| **P3** Userland bootstrap | ✅ Done (QEMU/CI) | `lib/r`, `lib/regexp`, `lib/9p` (codec, server, client), `ramfs`, `rc`, full core file/namespace/text commands (`awk`, `diff`, `mk`, `grep`, `sed`, …), `boot`/`init`/`termrc`/`cpurc`, interactive serial `cons` test, 94-script 9front oracle suite on amd64 & arm64. Pending: manual `test=1` confirmation on physical Ryzen & Orange Pi 6 Plus. |
| **P4** Devices & storage | **Next** | PCIe/ECAM, AML interpreter, virtio 1.x, NVMe/AHCI/xHCI, `#S`/`#u`, FAT ESP & native CoW disk fs. |
| **P5** Network & distribution | Ready to start (libs) | `/net` IPv4/IPv6 + TCP, `cs`/`dns`/`ndb`/`srv`/`9fs`, `lib/sec` crypto, TLS 1.3, PAKE auth (`factotum`), `cpu`/`import`/`exportfs`. |
| **P6** Graphics & interactive | Ready to start (libs) | `#i` draw + `memdraw`/`memlayer`, vector font rasterizer, `rio`, `acme`, `sam`, `plumber`. |
| **P7** Real hardware | Blocked on P4 | Ryzen 9 7900X / X870E first, then Orange Pi 6 Plus (NVMe, RTL8125/8126, netboot, `rio`). |
| **P8** Toolchain & self-hosting | Unblocked (parallel) | Custom Rust targets, APE2, Rust `std` port, cross-built LLVM/`rustc`/`cargo`, native reproducible rebuild. |
| **P9** Accelerators & SoC | Blocked on P7 | IOMMU, `#H` user-space driver framework, `/dev/accel`, GPU/NPU/DPU, ACPI power & heterogeneous scheduler. |
| **P10** Hardening → 1.0 | Blocked on P7–P9 | Fuzzing, crypto & `unsafe` audits, KASLR, MTE, man pages, installer & update tooling. |

---

## Completed phases (P0–P3)

- **P0 Foundations:** Cargo workspace ([ARCHITECTURE.md](ARCHITECTURE.md)),
  pinned Rust toolchain, strict `core`+`alloc` dependency enforcement
  (`cargo xtask deps`), pure-Rust GPT/FAT32 image writer, headless QEMU
  runners (amd64 `q35` + OVMF, arm64 `virt` + AAVMF), MIT license, and
  ADRs (`docs/adr/`).
- **P1 Boot & bring-up:** `9boot` UEFI loader ([ADR 0010](adr/0010-boot-protocol.md)),
  higher-half kernel entry on amd64 and arm64 (EL2 VHE/nVHE and EL1),
  ACPI table parser and captured QEMU/board corpus (`lib/acpi`), traps,
  fixups, stack-overflow reporting, symbolized backtraces (`lib/ksyms`),
  x2APIC/xAPIC/IOAPIC and GICv3, HPET/PIT/TSC and generic timers, SMP,
  GOP framebuffer console (`lib/fbtext`), persistent log ring (`lib/logring`),
  and CPU protections (NX, SMEP/SMAP/UMIP, PAN/PXN). Verified in QEMU and
  on both reference boards.
- **P2 Kernel core:** Physical buddy frame allocator (`lib/frames`), slab
  kernel heap (`lib/heap`), per-arch `trait Mmu` with TLB shootdowns,
  preemptive 20-priority SMP scheduler with `Rendez`/`QLock`/`RwLock`,
  new syscall ABI (`lib/abi`, [ADR 0002](adr/0002-new-syscall-abi.md)),
  demand-paged segments and CoW `rfork`, ELF `exec`, `bootarc`, Plan 9
  `Chan`/`Dev` and per-process namespaces, devices `#/ #c #d #e #p #r #s #| #M #P`,
  `qio`, notes, timers, and semaphores. Audited against 9front (`../9front`)
  and verified in QEMU and on both reference boards.
- **P3 Userland bootstrap:** Console line discipline (`#c/cons`, `consctl`),
  `lib/r` runtime (user heap, formatting, `bio`, args, UTF-8/runes, dirs,
  env, procs, time, `newns`), `lib/regexp`, `lib/9p` (codec, server, and
  client frameworks), `ramfs`, full `rc` shell, core commands (`echo cat ls
  cp mv rm mkdir pwd touch chmod basename cleanname seq date sleep wc tee
  test cmp xd strings tail du bind mount unmount ns ps kill grep sed tr
  sort uniq awk diff mk`), `/boot/boot`, `init`, `/rc/bin/{termrc,cpurc}`,
  `/lib/namespace`, interactive serial `cons` boot test, and a 94-script
  oracle suite against 9front / host plan9port on both amd64 and arm64.
  (`srv`/`9fs` and `ndb`/`auth` moved to P5; `libthread`-style user
  threads/channels moved to P5/P6.)

**Open carry-overs from P0–P3:**
- Physical hardware `test=1` (`hwcheck.ini`) run on the Ryzen and Orange Pi
  6 Plus to record P3 board results (interactive console there waits for
  USB HID in P4).
- Arm64 BTI landing pads once stable Rust supports `-Z branch-protection`
  and ships BTI-enabled `core`.
- Hosted CI service and contribution guide once a public remote is set up.

---

## P4: Devices & storage

- PCIe enumeration via ACPI MCFG (ECAM), BARs, MSI/MSI-X.
- **AML interpreter (ours):** enough for `_PRT`, `_CRS`, `_STA`, `_INI`,
  `_OSC`, `_PS0/_PS3`, power buttons and shutdown/reboot (`_S5`).
  Fuzzed and host-tested against tables in `oracle/acpi-corpus` (QEMU and
  both target boards).
- virtio 1.x over PCI: `blk`, `net`, `rng`, `console`, `input`, `gpu`
  (2D first), `9p` (host share for development).
- Native drivers: NVMe, AHCI, xHCI (keyboard, mouse, mass storage, hubs).
- `#S` sd, `#u` usb as file servers, following the Plan 9 model.
- File systems: FAT (ESP, read/write, ours) and **a new native disk file
  system** (Q5) — copy-on-write with checksums and snapshots, inspired by
  venti/fossil and 9front's gefs, not compatible with them.

**Exit:** QEMU boots from a virtio/NVMe disk image with a persistent root;
`ls /dev/sd*` and USB HID work; reboot and power-off go through ACPI.

## P5: Network & distribution

- **IP stack (ours)** behind the familiar `/net` interface:
  `/net/{tcp,udp,icmp,ipifc,arp,ndp,…}/clone|ctl|data|status|local|remote`.
  IPv4 and IPv6 from the start, with modern TCP (SACK, window scaling,
  CUBIC or similar).
- `cs`, `dns`, `dial`/`announce`/`listen`, `ndb`, `ipconfig` (DHCPv4,
  SLAAC/DHCPv6), plus `srv` and `9fs` (moved from P3).
- **Crypto library (`lib/sec`, ours):** SHA-2/3, BLAKE2/3, HMAC, HKDF,
  AES-GCM, ChaCha20-Poly1305, X25519, Ed25519, P-256, RSA (verify and
  legacy only), and a CSPRNG fed from `RDRAND`/`RNDR`/virtio-rng. Every
  primitive is differentially tested against host OpenSSL/libsodium plus
  Wycheproof vectors ([ADR 0004](adr/0004-host-crypto-oracles.md)).
- **TLS 1.3 (ours)** with a kernel record layer (`#a`-style `devtls`) and
  a user-space handshake, as in Plan 9.
- **Auth:** `auth` library, `factotum`, `secstore`, `keyfs`, and an
  `authsrv` running a new PAKE-based protocol in place of p9sk1/DES (Q6).
- `libthread`-style user threads/channels in `libr` where multi-client
  servers (`factotum`, `exportfs`, and P6's `rio`) need them.
- `exportfs`, `import`, `cpu`, `aan`; a `drawterm`-equivalent host client
  (Linux/macOS, in Rust, host-zone rules) so you can reach Plan R from
  existing machines.

**Exit:** two QEMU instances on a virtual network: `cpu -h other` gets a
shell with the caller's namespace imported; `import` of `/net` works;
TLS 1.3 interop with host OpenSSL `s_server`/`s_client` passes.

## P6: Graphics & interactive

- Framebuffer from GOP, then virtio-gpu.
- `#i` draw device with `memdraw`/`memlayer` rewritten in Rust; the draw
  protocol modernized (32-bit color, alpha, high-DPI scale factor).
- `libdraw`, `libframe`, `libplumb` equivalents in `libr`.
- Fonts: free vector fonts (the Lucida fonts are not redistributable),
  with a rasterizer we write that produces Plan 9-style subfonts on demand.
- `rio`, `acme`, `sam`/`samterm`, `plumber`, `page`, `stats`, `winwatch`,
  `faces` later.

**Exit:** a full `rio` session in QEMU with `acme` editing files and the
plumber routing; screenshots in CI compared against reference images.

## P7: Real hardware

Hardware order: **AMD Ryzen board first** (more mature UEFI/ACPI, closer to
QEMU), then **Orange Pi 6 Plus**. Details in [HARDWARE.md](HARDWARE.md).

- Ryzen 9 7900X / X870E: 15 SSDTs of AMI AML, xAPIC, HPET/TSC (no
  TSC-deadline), NVMe, xHCI, **RTL8125**, GOP on the RTX 4070, FCH
  watchdog (WDRT), AMD-Vi. No serial, so framebuffer and log ring only.
  Writes go only to the designated Plan R NVMe ([HARDWARE.md §5](HARDWARE.md)).
- Orange Pi 6 Plus: EL2 entry, DBG2 console, GICv3 + ITS (erratum
  2941627), generic timer, ECAM PCIe, NVMe, **ACPI-attached xHCI**,
  **RTL8126**, SBSA watchdog via `WOR`, three-class CPU topology from PPTT.
- One RTL8125/8126 driver serves both boards.
- Netboot from a development machine (UEFI HTTP/PXE, or `9boot` fetching
  over TFTP/HTTP) to keep the edit-test loop fast.

**Exit:** both boards boot Plan R from local NVMe and from the network,
reach a `rio` desktop (framebuffer), and serve and use 9P over Ethernet.

## P8: Toolchain & self-hosting

Unblocked now that P3 is done; runs in parallel with P4–P7. See
[TOOLCHAIN.md](TOOLCHAIN.md).

1. Tier-3 Rust targets `x86_64-unknown-planr` / `aarch64-unknown-planr`
   (custom target JSON first, upstream later).
2. **APE2:** a POSIX environment over Plan R syscalls, written in Rust
   (`core` + `alloc`) and exporting a C ABI, replacing the old APE so
   standard C/C++ can be built.
3. The upstream Rust `std` "sys" backend for Plan R, implemented on APE2 or
   directly on `lib/abi` (lives in foreign code, per Q2).
4. Cross-built LLVM/clang, `rustc` and `cargo` from Linux, then native
   builds on Plan R.

**Exit:** Plan R rebuilds its own kernel and userland, on Plan R, with
results identical to the cross-build (reproducible builds).

## P9: Accelerators & SoC

- IOMMU subsystem (AMD-Vi, SMMUv3) with a per-file-server DMA domain.
- **User-space driver framework:** a new `#H` (hardware) device giving a
  privileged file server MMIO segments, interrupts as readable files, and
  IOMMU-bound DMA buffers ([DRIVER-MODEL.md](DRIVER-MODEL.md)).
- **Accelerator file interface** (`/dev/accel/N/…`, see
  [HARDWARE.md § Accelerator model](HARDWARE.md#accelerator-model)): one
  uniform shape for GPU compute, NPU and DPU, with buffers shared as
  segments.
- GPU: Mali (CIX P1) and AMD RDNA. Display/KMS first, then compute, then
  3D. Open Linux drivers (Panthor, amdgpu) are documentation to read, not
  code to port.
- NPU: CIX NPU and AMD XDNA, depending on documentation (Q9).
- DPU and offload: NIC checksum/TSO offload, then SmartNIC/DPU as a 9P
  endpoint.
- Power: ACPI CPPC, P/C-states, DVFS, thermal zones, `/dev/power`,
  suspend-to-RAM later, and a heterogeneous-core scheduler (energy-aware
  placement).

**Exit:** a user program submits a compute job to the GPU or NPU on the
Orange Pi through `/dev/accel` and checks the result; `cpu` into a Ryzen
box and use its accelerator remotely through the imported namespace.

## P10: Hardening → 1.0

Fuzzing campaigns (9P, syscalls, AML, net, fs), an external crypto review,
`unsafe` audit, KASLR, Armv9 MTE where supported, documentation (man
pages in the Plan 9 style), installer, and update tooling (a `replica`
successor).

---

## Parallel tracks

Many remaining subsystems are pure `no_std` libraries (AML, crypto/TLS,
IP/TCP, `memdraw`, native CoW fs format), so they can be built and
host-tested before the kernel drivers arrive:

| Track | Ready now? | Runs alongside |
|---|---|---|
| Kernel & storage (P4) | Yes (next) | everything |
| AML interpreter (host-tested on `oracle/acpi-corpus`) | Yes | P4 |
| Crypto & TLS library (`lib/sec`, host-tested vs OpenSSL) | Yes | P4 |
| Net stack core (host-tested on TAP) | Yes | P4 |
| Graphics (`memdraw` host-tested to PNG) | Yes | P4, P5 |
| Toolchain (P8) | Yes | P4–P7 |
| Hardware bring-up (P7) | After P4 | P5, P6 |
