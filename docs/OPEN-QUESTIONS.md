# Open questions

Numbered so other documents can refer to them. When one is resolved, record
it as an ADR and link it here.

| # | Question | Proposal | Needed by |
|---|---|---|---|
| Q1 | ~~May host-side tools use host `std`, crates.io crates, or system C libraries?~~ | **Resolved, [ADR 0006](adr/0006-host-zone-tools.md):** host tools and `std` yes; no crates.io or other unauditable dependency chains in the source. | — |
| Q2 | How is upstream code (LLVM, rustc, Rust `std` platform module, libc++) needed for self-hosting handled, given the core+alloc rule? | Quarantine it in `foreign/`, built against APE2, outside the dependency rule, and optional to install. | P8 |
| Q3 | ~~Project license?~~ | **Resolved, [ADR 0008](adr/0008-license-mit.md):** MIT. | — |
| Q4 | ~~Any 9P extensions (`9P2000.R`)?~~ | **Resolved (P5):** Pure `9P2000` with larger `msize` (up to 1 MiB) and full `Tauth`/`Tattach(afid)` over TLS 1.3; defer any extensions until measured. | — |
| Q5 | ~~Native disk file system design: venti+fossil-like, cwfs-like, or gefs-like CoW B-tree?~~ | **Resolved, [ADR 0011](adr/0011-gefs-disk-fs.md):** Rust rewrite of 9front's `gefs` (`lib/gefs` + `cmd/gefs`), on-disk compatible so 9front's `gefs -c` serves as an oracle. | — |
| Q6 | ~~Authentication protocol to replace p9sk1?~~ | **Resolved, [ADR 0012](adr/0012-auth-protocol.md):** `p9r1` — X25519 augmented PAKE with HKDF-SHA256 and ChaCha20-Poly1305 AEAD tickets, paired with TLS 1.3 PSK. | — |
| Q7 | ~~Randomness API: `#c/random` only, or also a `getrandom` syscall?~~ | **Resolved (P5 Slice 1):** Both — `Sys::Getrandom` for early runtime/APE2 and `#c/random` for scripts/Plan 9 programs. | — |
| Q8 | ~~Which Ryzen board and CPU?~~ | **Resolved, [ADR 0009](adr/0009-reference-machines.md):** Ryzen 9 7900X on X870E AORUS ELITE WIFI7, shared with AbyssBSD. | — |
| Q9 | Can we get CIX P1 NPU (Zhouyi) and GPU (Immortalis-G720) documentation and firmware licensing? | Contact the vendor early. Panthor/Arm docs cover the GPU; the Zhouyi NPU may be blocked. | P9 |
| Q10 | ~~AMD64 baseline ISA level?~~ | **Resolved, [ADR 0007](adr/0007-amd64-baseline-x86-64-v2.md):** x86-64-v2, with runtime dispatch for newer extensions. | — |
| Q11 | Orange Pi 6 Plus ACPI gaps? | Mostly answered by AbyssBSD's bring-up: ACPI is usable. Known gaps: no SPCR (use DBG2), dangling `I2C0.UXC*` references, clocks via AML→PCC→SCMI. Handle them in code; no device tree needed. | P7 |
| Q12 | Kernel wait primitive for multiplexing many fds (needed by APE2 `poll` and useful natively)? | Prototype in P3 using helper procs (Plan 9 style); add a kernel primitive only if measurements demand it. | P8 |
| Q13 | Kernel-resident vs user-space drivers for storage/net on the hot path? | Kernel for NVMe/virtio/NICs (performance, boot); user-space via `#H` for GPU/NPU/USB class drivers. Placement rule in [DRIVER-MODEL.md §3.1](DRIVER-MODEL.md). | P4 |
| Q14 | Keep `troff`/`postscript` documentation tooling? | Keep `man` working (a smaller man-macro renderer); defer full troff. | Later |
