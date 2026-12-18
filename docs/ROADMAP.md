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
         │   ├─ P5 Network & distribution (/net, auth, cpu, TLS) ✅
         │   │   └─ P6 Graphics & interactive (draw, rio, acme, sam) ✅
         │   └─ P8 Toolchain (APE2, Rust std port, self-host)  ◀ unblocked
         └─ P4 Devices & storage (PCIe, virtio, NVMe, xHCI, gefs) ✅
             └─ P7 Real hardware (Ryzen, Orange Pi 6 Plus)  ◀ next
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
| **P4** Devices & storage | ✅ Done (QEMU/CI) | `flate`/`gzip`/`tar`, driver framework (`#$`), AML interpreter (`_S5` power-off), PCIe/ECAM, MSI-X/ITS, DMA, `virtio-blk` (`sdF`), NVMe (`sdN`), AHCI (`sdE`), `#S`/`#u` + xHCI/USB HID, `lib/gpt` + `disk/{parts,gpt}`, `lib/fat` + `dossrv`, Rust `gefs` ([ADR 0011](adr/0011-gefs-disk-fs.md)), persistent `gefs` root across reboot (`gefs-real`). |
| **P5** Network & distribution | ✅ Done (QEMU/CI) | ChaCha20 CSPRNG + `virtio-rng`, `lib/sec` (SHA-2/3, BLAKE2/3, AES-GCM, ChaCha20-Poly1305, X25519, Ed25519, P-256, RSA, X.509v3, TLS 1.3), `virtio-net` (`#l`), `lib/net` (IPv4/IPv6 + RFC 9293/SACK/CUBIC TCP), `#I` `/net`, `r::thread` + `r::dial`, `lib/ndb`, `ndb/{cs,dns,query}`, `ip/{ipconfig,ping}`, `srv`/`9fs`, `#a` `devtls` + `tlsclient`/`tlssrv`/`hget`, `lib/auth` (`p9r1`, [ADR 0012](adr/0012-auth-protocol.md)) + `#¤` `devcap`, `auth/{factotum,keyfs,authsrv,secstored,secstore}`, `exportfs`/`import`/`srvfs`/`listen`, `aan`, `cpu`, host `tools/rterm`, `tls-interop` & `net-two-vm` exit tests on amd64 & arm64. |
| **P6** Graphics & interactive | ✅ Done (QEMU/CI) | [ADR 0013](adr/0013-draw-protocol.md), `lib/memdraw` (`DrawServer`, 12 Porter-Duff ops, layers, PNG/PPM), `lib/ttf` (pure-integer Q24.8 antialiased TTF rasterizer + Liberation Sans/Mono), `virtio-gpu` + GOP display, `virtio-input` + `#m` + `/dev/kbd`, `#i` `devdraw`, `lib/draw` (`Display`, `Font`, `Frame`, `menuhit`), `lib/plumb` + `plumber` + `plumb`, `rio` + `window`, `acme` + `/mnt/acme`, `sam` + `samterm`, `stats`, `winwatch`, `tools/rterm` X11 + `--headless-gui`, and `gui-rio` QMP pixel-exact golden PNG CI test on amd64 & arm64. Deferred: `page`, `faces`. |
| **P7** Real hardware | **Next** | Ryzen 9 7900X / X870E first, then Orange Pi 6 Plus (NVMe, RTL8125/8126, netboot, `rio`). |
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

- Archiving & compression (front-loaded): `lib/flate`, `gzip`/`gunzip`,
  and `tar`, tested against 9front / host oracles.
- Driver framework ([DRIVER-MODEL.md](DRIVER-MODEL.md)): `lib/regs`,
  `lib/devtree`, kernel device manager, bindings/gates/verifier, `#$`
  device tree fs, IRQ domains (MSI/MSI-X, GICv3 ITS), and DMA broker.
- **AML interpreter (ours):** `lib/acpi::aml` for `_HID`/`_CID`/`_STA`/
  `_CRS`/`_PRT`/`_INI`/`_OSC`/`_PR0`/`_PR3`/`_PS0`/`_PS3`, PCC operation
  regions, and shutdown/power-off (`_S5`), host-tested and fuzzed against
  `oracle/acpi-corpus`.
- PCIe enumeration via ACPI MCFG (ECAM), BARs, capabilities, FLR.
- Storage & USB drivers: `virtio-pci` + `virtio-blk` (`sdF`), NVMe
  (`sdN`), AHCI (`sdE`) behind `#S` (following 9front's controller
  letters and enforcing Plan R's read-only-by-default safety rule on
  foreign disks); xHCI (PCIe + ACPI `PNP0D10`) behind `#u` with
  user-space `usb/usbd` + `usb/kb` HID keyboard. (Non-storage virtio
  devices align with their phases: `virtio-net`/`virtio-rng` in P5,
  `virtio-gpu`/`virtio-input` in P6.)
- File systems & disk tools: `lib/gpt` + `disk/{parts,gpt}`, `lib/fat` +
  `dossrv` (read/write FAT32 ESP), and a **Rust rewrite of 9front's
  `gefs`** (`lib/gefs` + `cmd/gefs`, [ADR 0011](adr/0011-gefs-disk-fs.md)),
  byte-for-byte on-disk compatible so 9front's `gefs -c` verifies our
  images and `xtask` builds populated persistent roots on the host.

**Exit:** QEMU (`amd64` and `arm64`, `virtio-blk` and `nvme`) boots from
a persistent `gefs` root disk, writes files and snapshots across a clean
ACPI power-off/reboot, passes `gefs -c` (cross-checked with 9front),
exercises `dossrv` on the ESP, `ls /dev/sd*`, `#$` detach/rebind under
I/O, and `qemu-xhci` USB HID keyboard input.

**Slices** (one commit each; amd64 + arm64 in CI):
1. ✅ `lib/flate`, `gzip`/`gunzip`, and `tar` (pure `no_std`+`alloc` library
   + commands, host-tested and oracle-tested).
2. ✅ `lib/regs` (typed MMIO register blocks) and `lib/devtree` (match
   tables, dependency graph, enumeration-order naming, `#$` formats;
   host-tested on `oracle/acpi-corpus`).
3. ✅ AML interpreter (`lib/acpi::aml`): namespace, `_HID`/`_STA`/`_CRS`/
   `_PRT`/`_INI`/`_OSC`/power resources/`_S5`/PCC regions, host-tested on
   all 4 sets in `oracle/acpi-corpus` (including Ryzen's 15 SSDTs and
   Orange Pi's DSDT) and fuzzed.
4. ✅ Kernel device manager (`DeviceRef`, `Binding`, `Gate`, context tokens,
   grant ledger, verifier mode, detach/reset/rebind), `#$` device tree
   fs, early-device adoption, and reverse-topological `quiesce`.
5. ✅ IRQ domains (amd64 MSI/MSI-X + IOAPIC `_PRT`; arm64 GICv3 ITS + LPIs
   with erratum 2941627 + ACPI GED) and DMA broker (coherent/stream/pool,
   direct + bounce, cache maintenance).
6. ✅ ACPI platform bus and PCIe ECAM bus (`MCFG`, multi-window segments,
   BARs, MSI/MSI-X/FLR/PM caps); QEMU `#$` discovery test.
7. ✅ `#S` storage class (`SdQueues`, partition slicing, foreign-disk
   read-only safety rule), `virtio-pci` 1.x transport, and `virtio-blk`
   (`sdF`), with `#$` detach/rebind stress under I/O.
8. ✅ NVMe driver (`sdN`, `#![forbid(unsafe_code)]`, Admin/I/O queues,
   PRPs, flush, reset recovery), tested with QEMU `-device nvme`
   and detach/rebind under I/O.
9. ✅ AHCI driver (`sdE`) + `lib/gpt` (shared with `xtask`) + `disk/parts`
   and `disk/gpt`.
10. ✅ xHCI host controller (`#u/usb/epN.M`, attaching via PCIe and ACPI
    `PNP0D10`) + user-space `usb/usbd` & `usb/kb` HID keyboard, tested
    with QEMU `qemu-xhci` + `usb-kbd`.
11. ✅ `lib/fat` (read/write FAT32 shared with `xtask`, verified with
    `fsck.vfat`) and `cmd/dossrv` (9P server over `#S/sdX0/esp`).
12. ✅ `gefs` core storage engine (`lib/gefs`): 16 KiB blocks, MetroHash64,
    dual superblocks, arenas & allocation logs, CoW B-epsilon tree,
    `ream`, and `check`; host-tested, fuzzed, and crash-recovery tested.
13. ✅ `gefs` snapshots, users & 9P2000 server (`cmd/gefs`): deadlists, O(1)
    snapshots (`adm`/`main`/`empty`/`dump`), `adm/{users,ctl,status}`,
    tested via `ninep::client` on host and over `virtio-blk`/`nvme` in
    QEMU.
14. ✅ Persistent root boot (`cmd/boot` discovering Plan R partitions via
    `disk/parts` and mounting `gefs` as `/`), `xtask` host `gefs` disk
    image builder, and `/dev/reboot` power-off through AML `_S5`.
15. ✅ P4 exit test & CI gate (`gefs-real` multi-boot test on amd64 &
    arm64): persistent `gefs` root across clean ACPI `_S5`/PSCI
    power-off & reboot, `adm` snapshot + `dump` tree verification,
    host + in-guest `gefs -c`, `dossrv` ESP mount, `ls /dev/sd*`,
    `#$` detach/rebind stress (in `boot`), and `qemu-xhci` USB HID
    enumeration.

## P5: Network & distribution

- `virtio-net` (`#l`) and `virtio-rng` (feeding `#c/random` and
  `getrandom`) built on P4's `virtio-pci` transport.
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

**Slices** (one commit each; amd64 + arm64 in CI):
1. ✅ Entropy & randomness: kernel ChaCha20 CSPRNG (`RDRAND`/`RNDR` + jitter),
   `virtio-rng` (`#![forbid(unsafe_code)]`), `#c/random`, and `Sys::Getrandom` (Q7).
2. ✅ `lib/sec` core: constant-time helpers, SHA-2/3, BLAKE2/3, HMAC, HKDF,
   PBKDF2, bitsliced AES-128/256-GCM, ChaCha20-Poly1305; host-tested
   differentially against OpenSSL + RFC/NIST/Wycheproof vectors (ADR 0004).
3. ✅ `lib/sec` asymmetric & X.509: constant-time `BigUint`, X25519, Ed25519,
   P-256 (ECDH/ECDSA), RSA-PSS/PKCS1v1.5 verify-only, ASN.1 DER X.509v3
   parser & PEM decoder; host-tested against OpenSSL.
4. ✅ `virtio-net` (`#![forbid(unsafe_code)]`, multi-queue RX/TX on `virtio-pci`)
   and kernel `#l` (`devether`), with QEMU detach/rebind stress under traffic.
5. ✅ `lib/net` core (pure `no_std`, host-tested): Ethernet, ARP, NDP/SLAAC,
   IPv4 + IPv6 (with fragmentation/reassembly & longest-prefix routing),
   ICMPv4/ICMPv6, and UDPv4/UDPv6.
6. ✅ `lib/net` modern TCP (RFC 9293): Window Scaling (RFC 7323), SACK
   (RFC 2018), Karn/Jacobson RTO, integer fixed-point CUBIC (RFC 9438);
   tested on deterministic lossy/reordering virtual wire.
7. ✅ Kernel `#I` (`devip`) exposing `/net/{ipifc,iproute,arp,ndp,tcp,udp,icmp,icmpv6}`,
   loopback auto-bind, `ipkproc`, and `/lib/namespace` binds.
8. ✅ `libr` user threads/channels (`r::thread` on `rfork(RFPROC|RFMEM)`),
   `r::dial`/`announce`/`listen`/`accept`, and `lib/ndb` (`ndb(6)` parser &
   queries).
9. ✅ Core network commands: `ndb/{cs,dns,query}`, `ip/{ipconfig,ping}`
   (static, DHCPv4, IPv6 SLAAC/DHCPv6), `srv`, and `/rc/bin/9fs`.
10. ✅ TLS 1.3 (`lib/sec::tls` RFC 8446 client/server + PSK), kernel `#a`
    (`devtls` AEAD record layer), `tlsclient`, `tlssrv`, and `hget`;
    verified against host OpenSSL `s_server`/`s_client`.
11. ✅ Auth core: [ADR 0012](adr/0012-auth-protocol.md) (`p9r1` X25519 PAKE +
    AEAD tickets), kernel `#¤` (`devcap` + per-proc `/dev/user`), `lib/auth`,
    and 9P `Tauth`/`Tattach(afid)` hooks.
12. ✅ Auth servers: `auth/factotum`, `auth/keyfs`, `auth/authsrv`, and
    `auth/secstore`/`secstored`.
13. ✅ Distributed namespace tools: `exportfs` (multi-threaded 9P exporter),
    `import`, `srvfs`, and `listen`.
14. ✅ `aan` (Always-Available Network reconnectable stream proxy) and `cpu`
    (TLS 1.3 + `p9r1` PAKE client & server mounting `/mnt/term`).
15. ✅ Host `drawterm`-equivalent client (`tools/rterm`, host-zone zero-dep
    Rust sharing `lib/sec`, `lib/9p`, `lib/auth`; text CPU+9P in P5, GUI
    extended in P6).
16. ✅ P5 exit tests & CI gate (`tls-interop` against host OpenSSL +
    `tools/rterm` and `net-two-vm` dual-QEMU virtual Ethernet IPv4/IPv6
    ping + `import /net` + `cpu` with `/mnt/term` & `#¤` chuid on amd64 &
    arm64); updated docs.

## P6: Graphics & interactive

- Framebuffer from GOP, plus `virtio-gpu` (2D + 64×64 hardware cursor) and
  `virtio-input` (keyboard + mouse + absolute tablet) built on P4's
  `virtio-pci` transport.
- `#i` draw device ([ADR 0013](adr/0013-draw-protocol.md)) powered by
  `lib/memdraw` (`DrawServer`, 32-bit premultiplied `RGBA32`/`XRGB32`,
  12 Porter-Duff ops, `MemLayer`/`MemScreen`, `/dev/draw/dpi`).
- `lib/ttf` pure-integer Q24.8 fixed-point TrueType outline & analytic
  antialiased scanline rasterizer (bit-identical across amd64/arm64) with
  bundled SIL OFL 1.1 `LiberationSans-Regular.ttf` and
  `LiberationMono-Regular.ttf`.
- `lib/draw` (`Display`, `Font`, `MouseCtl`/`KeyboardCtl`, `menuhit`,
  `Frame`) and `lib/plumb` (`PlumbMsg`, `plumb(6)` rules engine).
- `plumber`/`plumb`, `rio`/`window`, `acme` (with `/mnt/acme` 9P fs),
  `sam`/`samterm`, `stats`, `winwatch`, and host `tools/rterm` X11 +
  `--headless-gui` bridge (`page` and `faces` deferred past P6).

**Exit:** a full `rio` session in QEMU (`amd64` and `arm64`) with `acme`
editing files, `plumber` routing, `winwatch`, `sam -d`, pixel-exact QMP
`screendump` comparison against `oracle/screenshots/p6-rio-acme.png`, and
host `rterm --headless-gui` remote `/mnt/term/dev/draw`.

**Slices** (one commit each; amd64 + arm64 in CI):
1. ✅ [ADR 0013](adr/0013-draw-protocol.md) and `lib/memdraw` (`#![forbid(unsafe_code)]`,
   geometry, 12 Porter-Duff ops, `MemImage` raw + Plan 9 `Y` RLE,
   `MemScreen`/`MemLayer`, `#i` wire codec, PNG/PPM codecs).
2. ✅ Bundled `LiberationSans-Regular.ttf` + `LiberationMono-Regular.ttf`
   (SIL OFL 1.1) and `lib/ttf` (`#![forbid(unsafe_code)]`, pure-integer
   Q24.8 fixed-point `sfnt` parser, analytic antialiased scanline
   rasterizer, Plan 9 `Subfont` strip builder).
3. ✅ Kernel display abstraction (`display.rs`, GOP fallback with clean
   `fbtext` handoff/panic restore) and `#![forbid(unsafe_code)]`
   `virtio-gpu` 2D scanout + 64×64 BGRA hardware `cursorq`.
4. ✅ Kernel `#m` (`devmouse`), `/dev/kbd` & `/dev/kbdin` (9front rune
   stream falling back to `/dev/cons`), `#![forbid(unsafe_code)]`
   `virtio-input` (keyboard/mouse/tablet), and `usb/kb` HID mouse/special
   key extensions.
5. ✅ Shared `memdraw::DrawServer` and kernel `#i` (`devdraw`:
   `/dev/draw/{new,dpi,<n>/{ctl,data,colormap,refresh}}`, `/dev/screen`),
   plus `tdraw` guest smoke test on amd64 & arm64.
6. ✅ `r::thread::rfork_proc` (heap-lock-safe CoW `rfork`) and `lib/draw`
   (`Display`, `Font` lazy `#i` subfont upload, `MouseCtl`/`KeyboardCtl`,
   `menuhit`, `Frame`).
7. ✅ Async deferred `Tread`/`Tflush` in `lib/9p::srv`, `lib/plumb`,
   `cmd/plumber`, `plumb`, and `/sys/lib/plumb/{basic,fileaddr}`.
8. ✅ `cmd/rio` multiplexing window system (`#i` public screen/layers,
   per-window 9P `/dev` overlay, `/mnt/wsys` + `/srv/rio.<pid>`, terminal
   `Frame`, B2/B3 menus, `rio -i`) and `/rc/bin/window`.
9. ✅ `cmd/acme` multi-column programmer's editor (yellow/cyan palette,
   B1/B1+B2/B1+B3/B2/B3 chording, Undo/Redo, external `|`/`<`/`>` +
   `+Errors`, `/mnt/plumb/edit`, `/mnt/acme` 9P fs).
10. ✅ `cmd/sam` (`sam -d` structural regexp engine + `samterm` graphical
    frontend on `lib/draw` with `~~sam~~`, B2/B3 menus, and plumber).
11. ✅ `stats`, `winwatch`, `/rc/bin/riostart`, and interactive `desktop`
    profile helper.
12. ✅ Host `tools/rterm` GUI extension (pure-Rust X11 Unix-socket client
    with `~/.Xauthority`, `memdraw::DrawServer`-backed `/mnt/term/dev/*`,
    `--gui` and `--headless-gui <out.png>`).
13. ✅ P6 exit test (`gui-rio`) in `xtask` (`qmp.rs` QMP `screendump` +
    `virtio-tablet`, `oracle/screenshots/p6-rio-acme.png` bit-identical
    across amd64 & arm64, plus `rterm --headless-gui` remote `tdraw`),
    full `xtask ci --all-profiles`, and doc catch-up.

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
| Real hardware bring-up (P7) | Yes (next) | P8 |
| Toolchain & self-hosting (P8) | Yes | P7 |
