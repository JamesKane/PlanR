# ADR 0011: Native disk file system is a Rust rewrite of 9front's gefs

- Status: Accepted
- Date: 2026-12-17
- Resolves: OPEN-QUESTIONS Q5

## Context

Plan R needs a crash-safe, copy-on-write persistent disk file system with
checksums and snapshots for P4. Earlier planning left open whether to
build a new, incompatible CoW B-epsilon file system inspired by 9front's
`gefs` or to target `gefs` directly.

Building a brand-new on-disk format from scratch leaves us without an
independent verifier for subtle CoW B-epsilon invariants (pivot buffer
flushes, splits/merges, arena allocation log compaction, and deadlist
reclamation across snapshots). Meanwhile, 9front's `gefs`
(`../9front/sys/src/cmd/gefs`) is compact (~18 C files), battle-tested,
already runs as a user-space 9P2000 server, and is available live in
`../9front-vm`.

## Decision

Plan R's native disk file system is a clean-room Rust rewrite of 9front's
`gefs` (`lib/gefs` + `cmd/gefs`), built on `core` + `alloc` only and
**byte-for-byte compatible with 9front's `gefs` on-disk format**:

- 16 KiB blocks (`Blksz = 16384`), `Bptr { off, hash, gen }`, MetroHash64
  (`0x6765` seed), dual superblocks, arena allocation logs, CoW B-epsilon
  tree (`Kdat`/`Kent`/`Kup`/`Klabel`/`Ksnap`/`Kdlist`/`Kconf`), and
  deadlist-backed snapshots (`adm`, `main`, `empty`, `dump`).
- `lib/gefs` is host-testable and embedded in `xtask` so CI builds
  pre-populated persistent root disk images directly on the host.
- `cmd/gefs` serves 9P2000 over `#S/sdX0/fs` in Plan R user space.

## Consequences

- **Independent oracle:** Disk images `ream`ed and mutated by Plan R's
  `gefs` can be checked and mounted by 9front's `gefs -c` in
  `../9front-vm`, and vice versa.
- **Zero format invention risk:** Subtle snapshot, deadlist, and recovery
  semantics follow a known, audited design.
- **No crates.io dependencies:** MetroHash64 and the B-epsilon engine are
  small pure-Rust `no_std`+`alloc` code in `lib/gefs`.
- Any future archival tier (venti-like) remains optional and separate.
