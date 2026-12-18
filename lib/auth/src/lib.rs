//! `lib/auth`: Plan R's modernized `p9r1` authentication protocol (ADR 0012),
//! X25519 PAKE, `ChaCha20-Poly1305` AEAD tickets & authenticators, `p9any`
//! negotiation, capability helpers, and `factotum` RPC wire framing.
//!
//! Pure `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, shared between
//! Plan R userland (`auth/{factotum,keyfs,authsrv,secstore,secstored}`,
//! `cpu`, `exportfs`, `import`) and the host-zone `tools/rterm` client.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![allow(clippy::similar_names)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use sec::chacha::ChaCha20Poly1305;
use sec::ct::{ct_eq, zeroize};
use sec::curve25519::{x25519_checked, x25519_public_key};
use sec::hmac::{hkdf_expand_sha256, hkdf_extract_sha256, hmac_sha256, pbkdf2_hmac_sha256};
use sec::tls::{decode_hex, encode_hex};

/// ADR 0012 PBKDF2-HMAC-SHA256 iteration count for deriving `K_u`.
pub const PBKDF2_ITERS: u32 = 100_000;

/// Protocol name announced in `p9any` banners.
pub const PROTO_P9R1: &str = "p9r1";

/// AEAD Associated Data labels for domain separation.
pub const AAD_CLIENT_TICKET: &[u8] = b"p9r1-tc";
pub const AAD_SERVER_TICKET: &[u8] = b"p9r1-ts";
pub const AAD_CLIENT_AUTH: &[u8] = b"p9r1-auth-c";
pub const AAD_SERVER_AUTH: &[u8] = b"p9r1-auth-s";
pub const AAD_KEYFS_RECORD: &[u8] = b"p9r1-keyfs-v1";

// ---------------------------------------------------------------------------
// Key derivation (ADR 0012 §1)
// ---------------------------------------------------------------------------

/// Derives a 32-byte long-term user/host secret key:
/// `K_u = PBKDF2-HMAC-SHA256(password, "planr-p9r1-v1:" || authdom || "\0" || user, 100_000)`.
#[must_use]
pub fn derive_user_key(password: &[u8], authdom: &str, user: &str) -> [u8; 32] {
    derive_user_key_iters(password, authdom, user, PBKDF2_ITERS)
}

/// Parameterized variant (used by unit tests for fast vectors).
#[must_use]
pub fn derive_user_key_iters(password: &[u8], authdom: &str, user: &str, iters: u32) -> [u8; 32] {
    let mut salt = Vec::with_capacity(16 + authdom.len() + user.len());
    salt.extend_from_slice(b"planr-p9r1-v1:");
    salt.extend_from_slice(authdom.as_bytes());
    salt.push(0);
    salt.extend_from_slice(user.as_bytes());
    let mut out = [0u8; 32];
    pbkdf2_hmac_sha256(password, &salt, iters, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Augmented X25519 PAKE (ADR 0012 §2)
// ---------------------------------------------------------------------------

/// Derived PAKE session secrets binding ephemeral X25519 DH with `K_u`.
#[derive(Clone)]
pub struct PakDerived {
    /// Single-use key (`K_pak` for `authsrv` ticket encryption, or `K_s` in direct 2-party mode).
    pub key: [u8; 32],
    /// Client key-confirmation MAC (`HMAC-SHA256(key, "p9r1-confirm-c" || transcript)`).
    pub confirm_c: [u8; 32],
    /// Server key-confirmation MAC (`HMAC-SHA256(key, "p9r1-confirm-s" || transcript)`).
    pub confirm_s: [u8; 32],
}

impl core::fmt::Debug for PakDerived {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PakDerived").finish_non_exhaustive()
    }
}

impl Drop for PakDerived {
    fn drop(&mut self) {
        zeroize(&mut self.key);
        zeroize(&mut self.confirm_c);
        zeroize(&mut self.confirm_s);
    }
}

/// Computes `K_pak` and mutual confirmation MACs from ephemeral X25519 DH and `K_u`.
#[allow(clippy::too_many_arguments)]
pub fn pak_derive(
    k_u: &[u8; 32],
    authdom: &str,
    client_id: &str,
    server_id: &str,
    pub_c: &[u8; 32],
    pub_s: &[u8; 32],
    my_sec: &[u8; 32],
    peer_pub: &[u8; 32],
) -> Result<PakDerived, &'static str> {
    let mut dh = x25519_checked(my_sec, peer_pub).ok_or("p9r1: invalid x25519 public key")?;
    let mut transcript = Vec::with_capacity(96 + authdom.len() + client_id.len() + server_id.len());
    transcript.extend_from_slice(b"p9r1-pak\0");
    transcript.extend_from_slice(authdom.as_bytes());
    transcript.push(0);
    transcript.extend_from_slice(client_id.as_bytes());
    transcript.push(0);
    transcript.extend_from_slice(server_id.as_bytes());
    transcript.push(0);
    transcript.extend_from_slice(pub_c);
    transcript.extend_from_slice(pub_s);

    let mut prk = hkdf_extract_sha256(k_u, &dh);
    zeroize(&mut dh);

    let mut key = [0u8; 32];
    let ok = hkdf_expand_sha256(&prk, &transcript, &mut key);
    zeroize(&mut prk);
    if !ok {
        return Err("p9r1: hkdf expand failed");
    }

    let mut c_msg = Vec::with_capacity(14 + transcript.len());
    c_msg.extend_from_slice(b"p9r1-confirm-c");
    c_msg.extend_from_slice(&transcript);
    let confirm_c = hmac_sha256(&key, &c_msg);

    let mut s_msg = Vec::with_capacity(14 + transcript.len());
    s_msg.extend_from_slice(b"p9r1-confirm-s");
    s_msg.extend_from_slice(&transcript);
    let confirm_s = hmac_sha256(&key, &s_msg);

    Ok(PakDerived {
        key,
        confirm_c,
        confirm_s,
    })
}

/// Convenience wrapper for generating an X25519 public key from 32 random bytes.
#[must_use]
pub fn pak_public_key(secret: &[u8; 32]) -> [u8; 32] {
    x25519_public_key(secret)
}

// ---------------------------------------------------------------------------
// Wire encoding helpers
// ---------------------------------------------------------------------------

fn put_str(out: &mut Vec<u8>, s: &str) -> Result<(), &'static str> {
    let b = s.as_bytes();
    let len = u16::try_from(b.len()).map_err(|_| "p9r1: string too long")?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(b);
    Ok(())
}

fn get_str<'a>(buf: &mut &'a [u8]) -> Result<&'a str, &'static str> {
    if buf.len() < 2 {
        return Err("p9r1: truncated string len");
    }
    let len = usize::from(u16::from_be_bytes([buf[0], buf[1]]));
    *buf = &buf[2..];
    if buf.len() < len {
        return Err("p9r1: truncated string");
    }
    let s = core::str::from_utf8(&buf[..len]).map_err(|_| "p9r1: invalid utf8")?;
    *buf = &buf[len..];
    Ok(s)
}

fn get_bytes<'a>(buf: &mut &'a [u8], n: usize) -> Result<&'a [u8], &'static str> {
    if buf.len() < n {
        return Err("p9r1: truncated bytes");
    }
    let res = &buf[..n];
    *buf = &buf[n..];
    Ok(res)
}

// ---------------------------------------------------------------------------
// Tickets & Authenticators (ADR 0012 §3)
// ---------------------------------------------------------------------------

/// Request sent to `authsrv` (`tcp!*!567`) to obtain `(T_c, T_s)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketReq {
    pub authdom: String,
    pub hostid: String,
    pub uid: String,
    pub client_nonce: [u8; 16],
    pub server_nonce: [u8; 16],
    pub client_pak_pub: [u8; 32],
}

impl TicketReq {
    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        let mut out = Vec::with_capacity(96 + self.authdom.len() + self.hostid.len() + self.uid.len());
        out.extend_from_slice(b"P9R1"); // magic + version 1
        out.push(1); // type = TicketReq
        put_str(&mut out, &self.authdom)?;
        put_str(&mut out, &self.hostid)?;
        put_str(&mut out, &self.uid)?;
        out.extend_from_slice(&self.client_nonce);
        out.extend_from_slice(&self.server_nonce);
        out.extend_from_slice(&self.client_pak_pub);
        Ok(out)
    }

    pub fn decode(mut buf: &[u8]) -> Result<Self, &'static str> {
        let magic = get_bytes(&mut buf, 5)?;
        if magic != b"P9R1\x01" {
            return Err("p9r1: bad TicketReq header");
        }
        let authdom = get_str(&mut buf)?.to_string();
        let hostid = get_str(&mut buf)?.to_string();
        let uid = get_str(&mut buf)?.to_string();
        let client_nonce: [u8; 16] = get_bytes(&mut buf, 16)?.try_into().unwrap();
        let server_nonce: [u8; 16] = get_bytes(&mut buf, 16)?.try_into().unwrap();
        let client_pak_pub: [u8; 32] = get_bytes(&mut buf, 32)?.try_into().unwrap();
        Ok(Self {
            authdom,
            hostid,
            uid,
            client_nonce,
            server_nonce,
            client_pak_pub,
        })
    }
}

/// Reply returned by `authsrv`: server PAKE public key + confirmation MAC + sealed `(T_c, T_s)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketReply {
    pub server_pak_pub: [u8; 32],
    pub server_confirm: [u8; 32],
    pub client_ticket: Vec<u8>,
    pub server_ticket: Vec<u8>,
}

impl TicketReply {
    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        let tc_len = u16::try_from(self.client_ticket.len()).map_err(|_| "p9r1: ticket too large")?;
        let ts_len = u16::try_from(self.server_ticket.len()).map_err(|_| "p9r1: ticket too large")?;
        let mut out = Vec::with_capacity(73 + self.client_ticket.len() + self.server_ticket.len());
        out.extend_from_slice(b"P9R1\x02");
        out.extend_from_slice(&self.server_pak_pub);
        out.extend_from_slice(&self.server_confirm);
        out.extend_from_slice(&tc_len.to_be_bytes());
        out.extend_from_slice(&self.client_ticket);
        out.extend_from_slice(&ts_len.to_be_bytes());
        out.extend_from_slice(&self.server_ticket);
        Ok(out)
    }

    pub fn decode(mut buf: &[u8]) -> Result<Self, &'static str> {
        let magic = get_bytes(&mut buf, 5)?;
        if magic != b"P9R1\x02" {
            return Err("p9r1: bad TicketReply header");
        }
        let server_pak_pub: [u8; 32] = get_bytes(&mut buf, 32)?.try_into().unwrap();
        let server_confirm: [u8; 32] = get_bytes(&mut buf, 32)?.try_into().unwrap();
        let tc_len = usize::from(u16::from_be_bytes(get_bytes(&mut buf, 2)?.try_into().unwrap()));
        let client_ticket = get_bytes(&mut buf, tc_len)?.to_vec();
        let ts_len = usize::from(u16::from_be_bytes(get_bytes(&mut buf, 2)?.try_into().unwrap()));
        let server_ticket = get_bytes(&mut buf, ts_len)?.to_vec();
        Ok(Self {
            server_pak_pub,
            server_confirm,
            client_ticket,
            server_ticket,
        })
    }
}

/// Plaintext payload sealed inside `T_c` and `T_s`.
#[derive(Clone, PartialEq, Eq)]
pub struct TicketBody {
    pub session_key: [u8; 32],
    pub cuid: String,
    pub suid: String,
    pub client_nonce: [u8; 16],
    pub server_nonce: [u8; 16],
}

impl core::fmt::Debug for TicketBody {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TicketBody")
            .field("cuid", &self.cuid)
            .field("suid", &self.suid)
            .finish_non_exhaustive()
    }
}

impl Drop for TicketBody {
    fn drop(&mut self) {
        zeroize(&mut self.session_key);
    }
}

/// Seals a [`TicketBody`] with `ChaCha20-Poly1305` (`nonce[12] || ct || tag[16]`).
pub fn seal_ticket(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], body: &TicketBody) -> Result<Vec<u8>, &'static str> {
    let mut pt = Vec::with_capacity(72 + body.cuid.len() + body.suid.len());
    pt.extend_from_slice(&body.session_key);
    put_str(&mut pt, &body.cuid)?;
    put_str(&mut pt, &body.suid)?;
    pt.extend_from_slice(&body.client_nonce);
    pt.extend_from_slice(&body.server_nonce);

    let tag = ChaCha20Poly1305::new(key).encrypt_in_place(nonce, aad, &mut pt);
    let mut out = Vec::with_capacity(12 + pt.len() + 16);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&pt);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Opens and authenticates a sealed ticket.
pub fn open_ticket(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Result<TicketBody, &'static str> {
    if sealed.len() < 12 + 16 {
        return Err("p9r1: truncated ticket");
    }
    let nonce: [u8; 12] = sealed[..12].try_into().unwrap();
    let ct_end = sealed.len() - 16;
    let mut pt = sealed[12..ct_end].to_vec();
    let tag: [u8; 16] = sealed[ct_end..].try_into().unwrap();
    if !ChaCha20Poly1305::new(key).decrypt_in_place(&nonce, aad, &mut pt, &tag) {
        zeroize(&mut pt);
        return Err("p9r1: ticket authentication failed");
    }
    let mut slice = pt.as_slice();
    let session_key: [u8; 32] = get_bytes(&mut slice, 32)?.try_into().unwrap();
    let cuid = get_str(&mut slice)?.to_string();
    let suid = get_str(&mut slice)?.to_string();
    let client_nonce: [u8; 16] = get_bytes(&mut slice, 16)?.try_into().unwrap();
    let server_nonce: [u8; 16] = get_bytes(&mut slice, 16)?.try_into().unwrap();
    zeroize(&mut pt);
    Ok(TicketBody {
        session_key,
        cuid,
        suid,
        client_nonce,
        server_nonce,
    })
}

/// Seals a mutual authenticator proving knowledge of `session_key` and echoing `peer_nonce`.
#[must_use]
pub fn seal_authenticator(
    session_key: &[u8; 32],
    nonce: &[u8; 12],
    role_aad: &[u8],
    echoed_nonce: &[u8; 16],
    extra: &[u8],
) -> Vec<u8> {
    let mut pt = Vec::with_capacity(16 + extra.len());
    pt.extend_from_slice(echoed_nonce);
    pt.extend_from_slice(extra);
    let tag = ChaCha20Poly1305::new(session_key).encrypt_in_place(nonce, role_aad, &mut pt);
    let mut out = Vec::with_capacity(12 + pt.len() + 16);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&pt);
    out.extend_from_slice(&tag);
    out
}

/// Opens a mutual authenticator and checks that its echoed nonce matches `expected_nonce`.
pub fn open_authenticator(
    session_key: &[u8; 32],
    role_aad: &[u8],
    expected_nonce: &[u8; 16],
    sealed: &[u8],
) -> Result<Vec<u8>, &'static str> {
    if sealed.len() < 12 + 16 + 16 {
        return Err("p9r1: truncated authenticator");
    }
    let nonce: [u8; 12] = sealed[..12].try_into().unwrap();
    let ct_end = sealed.len() - 16;
    let mut pt = sealed[12..ct_end].to_vec();
    let tag: [u8; 16] = sealed[ct_end..].try_into().unwrap();
    if !ChaCha20Poly1305::new(session_key).decrypt_in_place(&nonce, role_aad, &mut pt, &tag) {
        zeroize(&mut pt);
        return Err("p9r1: authenticator mac invalid");
    }
    if !ct_eq(&pt[..16], expected_nonce) {
        zeroize(&mut pt);
        return Err("p9r1: authenticator nonce mismatch");
    }
    let extra = pt[16..].to_vec();
    zeroize(&mut pt);
    Ok(extra)
}

/// Issues a `(TicketReply, session_key)` pair on the `authsrv` side given `k_client` and `k_server`.
pub fn authsrv_issue_tickets(
    req: &TicketReq,
    k_client: &[u8; 32],
    k_server: &[u8; 32],
    entropy: &[u8; 88],
) -> Result<(TicketReply, [u8; 32]), &'static str> {
    let srv_pak_sec: [u8; 32] = entropy[0..32].try_into().unwrap();
    let session_key: [u8; 32] = entropy[32..64].try_into().unwrap();
    let nonce_c: [u8; 12] = entropy[64..76].try_into().unwrap();
    let nonce_s: [u8; 12] = entropy[76..88].try_into().unwrap();

    let server_pak_pub = pak_public_key(&srv_pak_sec);
    let pak = pak_derive(
        k_client,
        &req.authdom,
        &req.uid,
        &req.hostid,
        &req.client_pak_pub,
        &server_pak_pub,
        &srv_pak_sec,
        &req.client_pak_pub,
    )?;

    let body = TicketBody {
        session_key,
        cuid: req.uid.clone(),
        suid: req.uid.clone(),
        client_nonce: req.client_nonce,
        server_nonce: req.server_nonce,
    };
    let client_ticket = seal_ticket(&pak.key, &nonce_c, AAD_CLIENT_TICKET, &body)?;
    let server_ticket = seal_ticket(k_server, &nonce_s, AAD_SERVER_TICKET, &body)?;
    Ok((
        TicketReply {
            server_pak_pub,
            server_confirm: pak.confirm_s,
            client_ticket,
            server_ticket,
        },
        session_key,
    ))
}

// ---------------------------------------------------------------------------
// Result of authentication (`AuthInfo`) & `#¤` capability helpers
// ---------------------------------------------------------------------------

/// Authenticated identity and session key returned by `factotum` / `auth_proxy`.
#[derive(Clone)]
pub struct AuthInfo {
    /// Authenticated client user name.
    pub cuid: String,
    /// Local user name on the server.
    pub suid: String,
    /// Optional `#¤/capuse` capability string (`from@to@secret`).
    pub cap: Option<String>,
    /// Shared 32-byte session secret (`K_s`), suitable as a TLS 1.3 external PSK.
    pub secret: [u8; 32],
}

impl core::fmt::Debug for AuthInfo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AuthInfo")
            .field("cuid", &self.cuid)
            .field("suid", &self.suid)
            .field("has_cap", &self.cap.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for AuthInfo {
    fn drop(&mut self) {
        zeroize(&mut self.secret);
    }
}

impl AuthInfo {
    /// Serializes `AuthInfo` for `factotum` `authinfo` RPC replies.
    #[must_use]
    pub fn encode_rpc(&self) -> String {
        let cap = self.cap.as_deref().unwrap_or("");
        format!(
            "cuid={} suid={} cap={} secret={}",
            self.cuid,
            self.suid,
            cap,
            encode_hex(&self.secret)
        )
    }

    /// Parses an `AuthInfo` from a `factotum` `authinfo` RPC reply.
    pub fn decode_rpc(text: &str) -> Result<Self, &'static str> {
        let mut cuid = String::new();
        let mut suid = String::new();
        let mut cap = None;
        let mut secret = [0u8; 32];
        let mut has_secret = false;
        for tok in text.split_ascii_whitespace() {
            if let Some((k, v)) = tok.split_once('=') {
                match k {
                    "cuid" => cuid = v.to_string(),
                    "suid" => suid = v.to_string(),
                    "cap" if !v.is_empty() => cap = Some(v.to_string()),
                    "secret" => {
                        let bytes = decode_hex(v).ok_or("auth: bad secret hex")?;
                        secret = bytes.try_into().map_err(|_| "auth: bad secret len")?;
                        has_secret = true;
                    }
                    _ => {}
                }
            }
        }
        if cuid.is_empty() || !has_secret {
            return Err("auth: incomplete AuthInfo");
        }
        if suid.is_empty() {
            suid.clone_from(&cuid);
        }
        Ok(Self {
            cuid,
            suid,
            cap,
            secret,
        })
    }
}

/// Generates a `(caphash_32_bytes, capuse_string)` pair for `#¤/caphash` and `#¤/capuse`.
#[must_use]
pub fn make_capability(from: &str, to: &str, random_secret: &[u8; 24]) -> ([u8; 32], String) {
    let key_hex = encode_hex(random_secret);
    let pair = format!("{from}@{to}");
    let hash = hmac_sha256(key_hex.as_bytes(), pair.as_bytes());
    let cap_str = format!("{from}@{to}@{key_hex}");
    (hash, cap_str)
}

// ---------------------------------------------------------------------------
// p9any negotiation & keyfs AEAD sealing
// ---------------------------------------------------------------------------

/// Formats a `p9any` server banner: `"v.2 p9r1@<authdom>\0"`.
#[must_use]
pub fn p9any_server_banner(authdom: &str) -> Vec<u8> {
    let mut b = format!("v.2 {PROTO_P9R1}@{authdom}").into_bytes();
    b.push(0);
    b
}

/// Parses a `p9any` server banner and extracts the `authdom` for `p9r1`.
pub fn p9any_parse_banner(banner: &[u8]) -> Result<String, &'static str> {
    let s = core::str::from_utf8(banner)
        .map_err(|_| "p9any: bad utf8")?
        .trim_end_matches('\0');
    for tok in s.split_ascii_whitespace() {
        if let Some(dom) = tok.strip_prefix("p9r1@")
            && !dom.is_empty()
        {
            return Ok(dom.to_string());
        }
    }
    Err("p9any: server does not offer p9r1")
}

/// Formats a `p9any` client selection: `"p9r1 <authdom>\0"`.
#[must_use]
pub fn p9any_client_select(authdom: &str) -> Vec<u8> {
    let mut b = format!("{PROTO_P9R1} {authdom}").into_bytes();
    b.push(0);
    b
}

/// Seals a `keyfs` record (`nonce[12] || ct || tag[16]`) under the hostowner master key.
#[must_use]
pub fn keyfs_seal(master_key: &[u8; 32], nonce: &[u8; 12], plaintext: &[u8]) -> Vec<u8> {
    let mut ct = plaintext.to_vec();
    let tag = ChaCha20Poly1305::new(master_key).encrypt_in_place(nonce, AAD_KEYFS_RECORD, &mut ct);
    let mut out = Vec::with_capacity(12 + ct.len() + 16);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    out
}

/// Opens a `keyfs` sealed record.
pub fn keyfs_open(master_key: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>, &'static str> {
    if sealed.len() < 12 + 16 {
        return Err("keyfs: truncated ciphertext");
    }
    let nonce: [u8; 12] = sealed[..12].try_into().unwrap();
    let ct_end = sealed.len() - 16;
    let mut pt = sealed[12..ct_end].to_vec();
    let tag: [u8; 16] = sealed[ct_end..].try_into().unwrap();
    if !ChaCha20Poly1305::new(master_key).decrypt_in_place(&nonce, AAD_KEYFS_RECORD, &mut pt, &tag) {
        zeroize(&mut pt);
        return Err("keyfs: bad key or tampered keyfile");
    }
    Ok(pt)
}

// ---------------------------------------------------------------------------
// Direct 2-party p9r1 PAKE handshake (used by cpu / rterm / secstore)
// ---------------------------------------------------------------------------

/// Blocking stream trait for running direct `p9r1` PAKE over any transport (TCP, TLS, pipe).
pub trait AuthIo {
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), &'static str>;
    fn write_all(&mut self, buf: &[u8]) -> Result<(), &'static str>;
}

fn write_frame<T: AuthIo>(io: &mut T, payload: &[u8]) -> Result<(), &'static str> {
    let len = u16::try_from(payload.len()).map_err(|_| "p9r1: frame too large")?;
    io.write_all(&len.to_be_bytes())?;
    io.write_all(payload)
}

fn read_frame<T: AuthIo>(io: &mut T) -> Result<Vec<u8>, &'static str> {
    let mut hdr = [0u8; 2];
    io.read_exact(&mut hdr)?;
    let len = usize::from(u16::from_be_bytes(hdr));
    if len > 8192 {
        return Err("p9r1: frame overflow");
    }
    let mut buf = alloc::vec![0u8; len];
    io.read_exact(&mut buf)?;
    Ok(buf)
}

/// Runs a direct 2-party `p9r1` X25519 PAKE as the client, returning [`AuthInfo`]
/// whose `secret` is used as a TLS 1.3 external PSK.
pub fn p9r1_direct_client<T: AuthIo>(
    io: &mut T,
    authdom: &str,
    user: &str,
    server_id: &str,
    k_u: &[u8; 32],
    entropy: &[u8; 60],
) -> Result<AuthInfo, &'static str> {
    let sec: [u8; 32] = entropy[0..32].try_into().unwrap();
    let c_nonce: [u8; 16] = entropy[32..48].try_into().unwrap();
    let aead_nonce: [u8; 12] = entropy[48..60].try_into().unwrap();
    let pub_c = pak_public_key(&sec);

    // Msg 1 (Client -> Server): "P9D1" || authdom || user || pub_c[32] || c_nonce[16]
    let mut m1 = Vec::with_capacity(64 + authdom.len() + user.len());
    m1.extend_from_slice(b"P9D1");
    put_str(&mut m1, authdom)?;
    put_str(&mut m1, user)?;
    m1.extend_from_slice(&pub_c);
    m1.extend_from_slice(&c_nonce);
    write_frame(io, &m1)?;

    // Msg 2 (Server -> Client): pub_s[32] || s_nonce[16] || confirm_s[32] || auth_s
    let m2 = read_frame(io)?;
    let mut s2 = m2.as_slice();
    let pub_s: [u8; 32] = get_bytes(&mut s2, 32)?.try_into().unwrap();
    let s_nonce: [u8; 16] = get_bytes(&mut s2, 16)?.try_into().unwrap();
    let srv_confirm: [u8; 32] = get_bytes(&mut s2, 32)?.try_into().unwrap();
    let auth_s = s2;

    let pak = pak_derive(k_u, authdom, user, server_id, &pub_c, &pub_s, &sec, &pub_s)?;
    if !ct_eq(&srv_confirm, &pak.confirm_s) {
        return Err("p9r1: server key confirmation failed (wrong password?)");
    }
    let _ = open_authenticator(&pak.key, AAD_SERVER_AUTH, &c_nonce, auth_s)?;

    // Msg 3 (Client -> Server): confirm_c[32] || auth_c
    let auth_c = seal_authenticator(&pak.key, &aead_nonce, AAD_CLIENT_AUTH, &s_nonce, &[]);
    let mut m3 = Vec::with_capacity(32 + auth_c.len());
    m3.extend_from_slice(&pak.confirm_c);
    m3.extend_from_slice(&auth_c);
    write_frame(io, &m3)?;

    Ok(AuthInfo {
        cuid: user.to_string(),
        suid: user.to_string(),
        cap: None,
        secret: pak.key,
    })
}

/// Runs a direct 2-party `p9r1` X25519 PAKE as the server.
/// `lookup_key(authdom, user)` returns `Ok(K_u)` for valid users.
pub fn p9r1_direct_server<T, F>(
    io: &mut T,
    server_id: &str,
    entropy: &[u8; 60],
    lookup_key: F,
) -> Result<AuthInfo, &'static str>
where
    T: AuthIo,
    F: FnOnce(&str, &str) -> Result<[u8; 32], &'static str>,
{
    let sec: [u8; 32] = entropy[0..32].try_into().unwrap();
    let s_nonce: [u8; 16] = entropy[32..48].try_into().unwrap();
    let aead_nonce: [u8; 12] = entropy[48..60].try_into().unwrap();
    let pub_s = pak_public_key(&sec);

    let m1 = read_frame(io)?;
    let mut s1 = m1.as_slice();
    if get_bytes(&mut s1, 4)? != b"P9D1" {
        return Err("p9r1: bad direct client header");
    }
    let authdom = get_str(&mut s1)?.to_string();
    let user = get_str(&mut s1)?.to_string();
    let pub_c: [u8; 32] = get_bytes(&mut s1, 32)?.try_into().unwrap();
    let c_nonce: [u8; 16] = get_bytes(&mut s1, 16)?.try_into().unwrap();

    let mut k_u = lookup_key(&authdom, &user)?;
    let pak = pak_derive(&k_u, &authdom, &user, server_id, &pub_c, &pub_s, &sec, &pub_c)?;
    zeroize(&mut k_u);

    let auth_s = seal_authenticator(&pak.key, &aead_nonce, AAD_SERVER_AUTH, &c_nonce, &[]);
    let mut m2 = Vec::with_capacity(80 + auth_s.len());
    m2.extend_from_slice(&pub_s);
    m2.extend_from_slice(&s_nonce);
    m2.extend_from_slice(&pak.confirm_s);
    m2.extend_from_slice(&auth_s);
    write_frame(io, &m2)?;

    let m3 = read_frame(io)?;
    if m3.len() < 32 {
        return Err("p9r1: truncated client confirmation");
    }
    if !ct_eq(&m3[..32], &pak.confirm_c) {
        return Err("p9r1: client key confirmation failed");
    }
    let _ = open_authenticator(&pak.key, AAD_CLIENT_AUTH, &s_nonce, &m3[32..])?;

    Ok(AuthInfo {
        cuid: user.clone(),
        suid: user,
        cap: None,
        secret: pak.key,
    })
}

// ---------------------------------------------------------------------------
// Plan R `rcpu` multiplexed TLS 1.3 framing (shared by `cpu` and `tools/rterm`)
// ---------------------------------------------------------------------------

/// Multiplexed channel tags for Plan R's `rcpu` session over TLS 1.3.
pub mod rcpu {
    use alloc::vec;
    use alloc::vec::Vec;

    use crate::AuthIo;

    /// Client -> Server stdin bytes (empty payload signals stdin EOF).
    pub const CHAN_STDIN: u8 = 1;
    /// Server -> Client stdout/stderr bytes.
    pub const CHAN_STDOUT: u8 = 2;
    /// Server (9P client mounting `/mnt/term`) -> Client (9P exporter) `Tmsg`.
    pub const CHAN_9P_C2S: u8 = 3;
    /// Client (9P exporter) -> Server (`devmnt` `/mnt/term`) `Rmsg`.
    pub const CHAN_9P_S2C: u8 = 4;
    /// Server -> Client child exit status string.
    pub const CHAN_EXIT: u8 = 5;

    /// Writes one `[chan: u8, len: u32_be, payload]` frame.
    pub fn write_frame<T: AuthIo>(io: &mut T, chan: u8, payload: &[u8]) -> Result<(), &'static str> {
        let len = u32::try_from(payload.len()).map_err(|_| "rcpu: frame too large")?;
        let mut hdr = [0u8; 5];
        hdr[0] = chan;
        hdr[1..5].copy_from_slice(&len.to_be_bytes());
        io.write_all(&hdr)?;
        if !payload.is_empty() {
            io.write_all(payload)?;
        }
        Ok(())
    }

    /// Reads one `[chan: u8, len: u32_be, payload]` frame.
    pub fn read_frame<T: AuthIo>(io: &mut T) -> Result<(u8, Vec<u8>), &'static str> {
        let mut hdr = [0u8; 5];
        io.read_exact(&mut hdr)?;
        let chan = hdr[0];
        let len = usize::try_from(u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]))
            .map_err(|_| "rcpu: bad frame length")?;
        if len > 256 * 1024 {
            return Err("rcpu: frame overflow");
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            io.read_exact(&mut payload)?;
        }
        Ok((chan, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sec::chacha::ChaCha20Rng;

    #[test]
    fn p9r1_three_party_tickets_and_authenticators() {
        let mut rng = ChaCha20Rng::from_seed([0x31; 32]);
        let k_alice = derive_user_key_iters(b"hunter2-planr", "planr.local", "alice", 1000);
        let k_srv = derive_user_key_iters(b"host-secret-key", "planr.local", "cpu1", 1000);

        let mut c_pak_sec = [0u8; 32];
        let mut c_nonce = [0u8; 16];
        let mut s_nonce = [0u8; 16];
        let mut authsrv_ent = [0u8; 88];
        let mut n_ac = [0u8; 12];
        let mut n_as = [0u8; 12];
        rng.fill_bytes(&mut c_pak_sec);
        rng.fill_bytes(&mut c_nonce);
        rng.fill_bytes(&mut s_nonce);
        rng.fill_bytes(&mut authsrv_ent);
        rng.fill_bytes(&mut n_ac);
        rng.fill_bytes(&mut n_as);

        let req = TicketReq {
            authdom: "planr.local".into(),
            hostid: "cpu1".into(),
            uid: "alice".into(),
            client_nonce: c_nonce,
            server_nonce: s_nonce,
            client_pak_pub: pak_public_key(&c_pak_sec),
        };
        let req_wire = req.encode().unwrap();
        let req_dec = TicketReq::decode(&req_wire).unwrap();
        assert_eq!(req, req_dec);

        let (reply, ks_issued) = authsrv_issue_tickets(&req_dec, &k_alice, &k_srv, &authsrv_ent).unwrap();
        let rep_wire = reply.encode().unwrap();
        let rep_dec = TicketReply::decode(&rep_wire).unwrap();

        // Client derives K_pak and opens T_c.
        let c_pak = pak_derive(
            &k_alice,
            "planr.local",
            "alice",
            "cpu1",
            &req.client_pak_pub,
            &rep_dec.server_pak_pub,
            &c_pak_sec,
            &rep_dec.server_pak_pub,
        )
        .unwrap();
        assert!(ct_eq(&c_pak.confirm_s, &rep_dec.server_confirm));
        let tc = open_ticket(&c_pak.key, AAD_CLIENT_TICKET, &rep_dec.client_ticket).unwrap();
        assert_eq!(tc.session_key, ks_issued);
        assert_eq!(tc.cuid, "alice");
        assert_eq!(tc.client_nonce, c_nonce);
        assert_eq!(tc.server_nonce, s_nonce);

        // Wrong password must fail confirmation and ticket decryption.
        let k_wrong = derive_user_key_iters(b"wrong-pass", "planr.local", "alice", 1000);
        let bad_pak = pak_derive(
            &k_wrong,
            "planr.local",
            "alice",
            "cpu1",
            &req.client_pak_pub,
            &rep_dec.server_pak_pub,
            &c_pak_sec,
            &rep_dec.server_pak_pub,
        )
        .unwrap();
        assert!(!ct_eq(&bad_pak.confirm_s, &rep_dec.server_confirm));
        assert!(open_ticket(&bad_pak.key, AAD_CLIENT_TICKET, &rep_dec.client_ticket).is_err());

        // Server opens T_s and cannot swap AAD with T_c.
        assert!(open_ticket(&k_srv, AAD_CLIENT_TICKET, &rep_dec.server_ticket).is_err());
        let ts = open_ticket(&k_srv, AAD_SERVER_TICKET, &rep_dec.server_ticket).unwrap();
        assert_eq!(ts.session_key, tc.session_key);

        // Tampered ticket must be rejected.
        let mut tampered = rep_dec.server_ticket.clone();
        tampered[20] ^= 0x01;
        assert!(open_ticket(&k_srv, AAD_SERVER_TICKET, &tampered).is_err());

        // Mutual authenticators + replay/wrong-nonce rejection.
        let auth_c = seal_authenticator(&tc.session_key, &n_ac, AAD_CLIENT_AUTH, &s_nonce, b"ok");
        assert_eq!(
            open_authenticator(&ts.session_key, AAD_CLIENT_AUTH, &s_nonce, &auth_c).unwrap(),
            b"ok"
        );
        assert!(open_authenticator(&ts.session_key, AAD_CLIENT_AUTH, &c_nonce, &auth_c).is_err());
        assert!(open_authenticator(&ts.session_key, AAD_SERVER_AUTH, &s_nonce, &auth_c).is_err());

        let auth_s = seal_authenticator(&ts.session_key, &n_as, AAD_SERVER_AUTH, &c_nonce, b"");
        assert!(open_authenticator(&tc.session_key, AAD_SERVER_AUTH, &c_nonce, &auth_s).is_ok());
    }

    #[test]
    fn p9r1_direct_pake_and_caps_and_keyfs_roundtrip() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::thread;

        struct NetIo(TcpStream);
        impl AuthIo for NetIo {
            fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), &'static str> {
                self.0.read_exact(buf).map_err(|_| "eof")
            }
            fn write_all(&mut self, buf: &[u8]) -> Result<(), &'static str> {
                self.0.write_all(buf).map_err(|_| "write")
            }
        }

        let k_u = derive_user_key_iters(b"topsecret", "planr.local", "glenda", 1000);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let ent = [0x42u8; 60];
            p9r1_direct_server(&mut NetIo(sock), "cpu0", &ent, |dom, user| {
                assert_eq!(dom, "planr.local");
                assert_eq!(user, "glenda");
                Ok(k_u)
            })
            .unwrap()
        });

        let sock = TcpStream::connect(addr).unwrap();
        let c_ent = [0x24u8; 60];
        let cli_ai = p9r1_direct_client(&mut NetIo(sock), "planr.local", "glenda", "cpu0", &k_u, &c_ent).unwrap();
        let srv_ai = srv.join().unwrap();
        assert_eq!(cli_ai.secret, srv_ai.secret);
        assert_eq!(cli_ai.cuid, "glenda");

        // AuthInfo RPC serialization roundtrip
        let (cap_h, cap_s) = make_capability("eve", "glenda", &[0x77; 24]);
        let mut ai = srv_ai;
        ai.cap = Some(cap_s.clone());
        let enc = ai.encode_rpc();
        let dec = AuthInfo::decode_rpc(&enc).unwrap();
        assert_eq!(dec.cuid, "glenda");
        assert_eq!(dec.cap.as_deref(), Some(cap_s.as_str()));
        assert_eq!(dec.secret, ai.secret);

        // Capability hash matches devcap computation
        let key_part = cap_s.rsplit('@').next().unwrap();
        assert_eq!(hmac_sha256(key_part.as_bytes(), b"eve@glenda"), cap_h);

        // p9any & keyfs roundtrip
        let banner = p9any_server_banner("planr.local");
        assert_eq!(p9any_parse_banner(&banner).unwrap(), "planr.local");
        let sealed = keyfs_seal(&[0xaa; 32], &[0xbb; 12], b"alice:deadbeef");
        assert_eq!(keyfs_open(&[0xaa; 32], &sealed).unwrap(), b"alice:deadbeef");
        assert!(keyfs_open(&[0xac; 32], &sealed).is_err());
    }
}
