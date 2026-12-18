# ADR 0013: Plan R draw protocol (`#i`) & high-DPI graphics

- Status: Accepted
- Date: 2026-12-17

## Context

Plan 9's `#i` (`devdraw`) device serves a clean file-based graphics interface
(`/dev/draw/new`, `/dev/draw/n/{ctl,data,colormap,refresh}`) and a compact
little-endian binary command stream (`A`..`Y`) shared across local displays,
`rio` window multiplexing, and remote `drawterm`/`cpu` sessions.

Modern displays and UIs require two capabilities that traditional 8-bit/16-bit
Plan 9 draw setups treated as afterthoughts:
1. Full **32-bit premultiplied RGBA** with Porter-Duff alpha compositing as
   the default fast path everywhere (antialiased vector fonts, smooth borders,
   translucent overlays, hardware cursors).
2. A **high-DPI scale factor** so UI chrome, scrollbars, and TrueType fonts
   scale cleanly across 96 DPI QEMU displays, 144–220 DPI laptops, and 4K
   monitors.

## Decision

1. **Preserve the 9front `#i` file hierarchy and binary wire framing:**
   - `/dev/draw/new` allocates a client slot `n` and returns the standard 12
     space-padded 11-character fields (`id`, `imageid=0`, `chan`, `repl`,
     `r.min.x..r.max.y`, `clipr.min.x..clipr.max.y`).
   - `/dev/draw/n/{ctl,data,colormap,refresh}` carry the standard 9front
     little-endian draw commands (`A,b,c,d,D,e,E,f,F,i,l,L,m,n,N,o,O,p,P,r,s,S,t,v,x,y,Y`).
   - `/dev/screen` provides a read-only Plan 9 `image(6)` snapshot of screen
     image `0`.
2. **32-bit premultiplied RGBA default:**
   - The backing display image (`id = 0`) uses `XRGB32` (opaque 32-bit) or
     `RGBA32` (32-bit premultiplied RGBA), and `lib/memdraw` performs all
     12 Porter-Duff operators (`Clear`, `SinD`, `DinS`, `SoverD`, `DoverS`,
     `SoutD`, `DoutS`, `SatopD`, `DatopS`, `SxorD`, `S`, `D`) in exact
     integer premultiplied 8-bit-per-channel RGBA.
   - `GREY8` masks (used by antialiased TrueType subfonts from `lib/ttf`)
     have a dedicated fast compositing path over `RGBA32`/`XRGB32`.
   - Legacy Plan 9 channel formats (`RGB24`, `GREY8`, `GREY1`, `CMAP8`,
     `ARGB32`, `XBGR32`, `ABGR32`) remain supported via lossless conversion
     to and from canonical RGBA.
3. **High-DPI extension (`/dev/draw/dpi`):**
   - `#i` exposes `/dev/draw/dpi` as a small text file formatted
     `"<dpi> <scale_num> <scale_den>\n"` (default `96 1 1`; e.g.,
     `192 2 1` on HiDPI displays).
   - Reading `/dev/draw/dpi` lets `lib/draw` and `lib/ttf` compute exact
     device pixel dimensions (`px = pt * dpi / 72`) and scaled UI metrics
     (`scale_px(logical) = (logical * scale_num + scale_den / 2) / scale_den`).
   - Writing `/dev/draw/dpi` (host owner only) updates the display DPI and
     notifies clients on resize/reconfigure.
4. **Shared pure-Rust implementation:**
   - `lib/memdraw` (`#![no_std]`, `#![forbid(unsafe_code)]`) implements
     `MemImage`, `MemScreen`/`MemLayer`, wire codec, and PNG/PPM encoding,
     shared directly by the kernel (`#i`), userland (`lib/draw`), host
     `tools/rterm`, and `xtask` CI verification.

## Consequences

- 9front's `draw(3)` semantics, `rio` public-image window multiplexing
  (`/dev/winname` + `N`/`n` commands), and remote `/mnt/term/dev/draw`
  bridging work seamlessly without inventing an incompatible protocol.
- Kernel `#i`, host `rterm`, and unit tests share one audited, safe Rust
  rendering engine.
