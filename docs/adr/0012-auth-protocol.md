# ADR 0012: Plan R authentication protocol (`p9r1`)

- Status: Accepted
- Date: 2026-12-17
- Resolves: OPEN-QUESTIONS Q6

## Context

Plan 9's original `p9sk1` authentication protocol relies on 56-bit DES and
password-derived keys vulnerable to offline dictionary attacks. 9front's
`dp9ik` replaces DES with ChaCha20-Poly1305 and adds an augmented PAKE
(`authpak`), but depends on Ed448, Elligator2-on-Ed448, PBKDF2-HMAC-SHA1,
and legacy `form1` binary ticket structs.

Plan R ships a pure-Rust, zero-dependency `lib/sec` (ADR 0001, ADR 0004)
standardized on modern primitives: SHA-2/3, BLAKE2/3, HKDF-SHA256,
AES-GCM, ChaCha20-Poly1305, X25519, Ed25519, and P-256.

## Decision

Define **`p9r1`**, a modernized Plan 9 three-party authentication protocol
preserving Plan 9's `authsrv` / `factotum` / `#¤` capability architecture
and `p9any` negotiation while using only `lib/sec`'s modern primitives:

1. **Key derivation:** User passwords derive a 32-byte long-term secret
   `K_u = PBKDF2-HMAC-SHA256(password, "planr-p9r1-v1:" || authdom || "\0" || user, 100_000)`.
   Host keys (`keyfs`) store `K_u` encrypted under the hostowner master key
   with ChaCha20-Poly1305.
2. **PAKE with `authsrv`:** Client and `authsrv` perform an X25519
   ephemeral key exchange bound to `K_u` (augmented SPAKE2-EE style:
   ephemeral X25519 DH combined with HMAC-SHA256 key confirmation and
   transcript binding `H("p9r1-pak" || authdom || client_id || server_id || pub_c || pub_s || K_u)`),
   deriving a single-use ticket encryption key `K_pak` resistant to
   passive eavesdropping and active MitM without exposing `K_u`.
3. **AEAD Tickets & Authenticators:**
   - `TicketReq` carries `(authdom, hostid, uid, client_nonce[16], server_nonce[16])`.
   - `authsrv` mints a fresh 32-byte session key `K_s` and returns two
     `ChaCha20-Poly1305` AEAD tickets:
     - `T_c = AEAD(K_pak, nonce_c, AAD="p9r1-tc", (K_s, cuid, suid, client_nonce, server_nonce))`
     - `T_s = AEAD(K_server, nonce_s, AAD="p9r1-ts", (K_s, cuid, suid, client_nonce, server_nonce))`
   - Client and server exchange mutual `ChaCha20-Poly1305` authenticators
     encrypted under `K_s` proving possession of `K_s` and echoing the
     peer's nonce.
4. **TLS 1.3 Channel Binding:** For `cpu`, `import`/`exportfs`, and
   `rterm`, `K_s` is fed directly as an external TLS 1.3 PSK (with
   `psk_dhe_ke` over X25519 for forward secrecy), encrypting the entire
   session via kernel `#a` (`devtls`).
5. **Identity Switch:** Authenticated servers obtain a single-use
   `HMAC-SHA256` capability from `#¤/caphash` and switch the child
   process's `/dev/user` via `#¤/capuse`.

## Consequences

- Zero legacy cryptography (no DES, MD5, SHA-1, or Ed448) in `lib/sec`.
- Full Plan 9 `factotum` / `authsrv` / `keyfs` / `secstore` / `devcap`
  workflow preserved with forward secrecy and AEAD integrity.
- Plan R's host client (`tools/rterm`) speaks `p9r1` + TLS 1.3 directly,
  sharing `lib/sec`, `lib/auth`, and `lib/9p` with the guest OS.
