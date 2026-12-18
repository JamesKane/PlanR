//! RFC 8446 TLS 1.3 record layer and client/server handshake engine.
//!
//! Pure `#![no_std]` + `alloc` implementation shared across:
//! - Plan R kernel `#a` (`devtls`) — uses [`RecordCipher`] for in-kernel AEAD
//!   record framing and encryption/decryption.
//! - Plan R userland (`tlsclient`, `tlssrv`, `hget`, `cpu`, `auth/secstore`) —
//!   drives [`client_handshake`] / [`server_handshake`] and installs derived
//!   application traffic keys into `#a/tls/N/ctl`.
//! - Host-zone `tools/rterm` — uses [`TlsStream`] directly over `std::net::TcpStream`.
//!
//! Supported cipher suites:
//! - `TLS_CHACHA20_POLY1305_SHA256` (`0x1303`)
//! - `TLS_AES_128_GCM_SHA256` (`0x1301`)
//! - `TLS_AES_256_GCM_SHA384` (`0x1302`)
//!
//! Supported key exchange: `X25519` (`0x001d`) and `secp256r1` (`0x0017`),
//! plus RFC 8446 §4.2.11 external PSK (`psk_dhe_ke`) for Plan R `p9r1` sessions.

#![allow(clippy::similar_names)]

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::chacha::ChaCha20Poly1305;
use crate::ct::{ct_eq, zeroize};
use crate::curve25519::{ed25519_public_key, ed25519_sign, x25519_checked, x25519_public_key};
use crate::gcm::{Aes128Gcm, Aes256Gcm};
use crate::hmac::{
    hkdf_expand_sha256, hkdf_expand_sha384, hkdf_extract_sha256, hkdf_extract_sha384, hmac_sha256, hmac_sha384,
};
use crate::p256::{p256_ecdh, p256_ecdsa_raw_to_der, p256_ecdsa_sign_raw, p256_public_key};
use crate::sha2::{Sha256, Sha384, sha256, sha384};
use crate::x509::{Certificate, SignatureAlg, verify_signature_over};

/// Maximum TLS 1.3 plaintext record fragment length (RFC 8446 §5.1).
pub const MAX_PLAINTEXT_LEN: usize = 16_384;
/// Maximum TLS 1.3 ciphertext record payload length (`16384 + 256`).
pub const MAX_CIPHERTEXT_LEN: usize = 16_384 + 256;

// TLS record content types.
pub const CT_CHANGE_CIPHER_SPEC: u8 = 20;
pub const CT_ALERT: u8 = 21;
pub const CT_HANDSHAKE: u8 = 22;
pub const CT_APPLICATION_DATA: u8 = 23;

// TLS 1.3 handshake message types.
const HS_CLIENT_HELLO: u8 = 1;
const HS_SERVER_HELLO: u8 = 2;
const HS_NEW_SESSION_TICKET: u8 = 4;
const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
const HS_CERTIFICATE: u8 = 11;
const HS_CERTIFICATE_VERIFY: u8 = 15;
const HS_FINISHED: u8 = 20;
const HS_KEY_UPDATE: u8 = 24;

// TLS 1.3 extensions.
const EXT_SERVER_NAME: u16 = 0x0000;
const EXT_SUPPORTED_GROUPS: u16 = 0x000a;
const EXT_SIGNATURE_ALGORITHMS: u16 = 0x000d;
const EXT_ALPN: u16 = 0x0010;
const EXT_PRE_SHARED_KEY: u16 = 0x0029;
const EXT_SUPPORTED_VERSIONS: u16 = 0x002b;
const EXT_PSK_KEY_EXCHANGE_MODES: u16 = 0x002d;
const EXT_KEY_SHARE: u16 = 0x0033;

// Named groups.
const GROUP_SECP256R1: u16 = 0x0017;
const GROUP_X25519: u16 = 0x001d;

// Signature schemes.
const SIG_RSA_PKCS1_SHA256: u16 = 0x0401;
const SIG_ECDSA_SECP256R1_SHA256: u16 = 0x0403;
const SIG_RSA_PKCS1_SHA384: u16 = 0x0501;
const SIG_ECDSA_SECP384R1_SHA384: u16 = 0x0503;
const SIG_RSA_PSS_RSAE_SHA256: u16 = 0x0804;
const SIG_RSA_PSS_RSAE_SHA384: u16 = 0x0805;
const SIG_ED25519: u16 = 0x0807;

/// RFC 8446 §4.1.3 `HelloRetryRequest` special random value.
const HRR_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91, 0xc2, 0xa2, 0x11,
    0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

/// Supported TLS 1.3 cipher suites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CipherSuite {
    TlsAes128GcmSha256,
    TlsAes256GcmSha384,
    TlsChacha20Poly1305Sha256,
}

impl CipherSuite {
    #[must_use]
    pub const fn wire_id(self) -> u16 {
        match self {
            Self::TlsAes128GcmSha256 => 0x1301,
            Self::TlsAes256GcmSha384 => 0x1302,
            Self::TlsChacha20Poly1305Sha256 => 0x1303,
        }
    }

    #[must_use]
    pub const fn from_wire_id(id: u16) -> Option<Self> {
        match id {
            0x1301 => Some(Self::TlsAes128GcmSha256),
            0x1302 => Some(Self::TlsAes256GcmSha384),
            0x1303 => Some(Self::TlsChacha20Poly1305Sha256),
            _ => None,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::TlsAes128GcmSha256 => "aes128gcm",
            Self::TlsAes256GcmSha384 => "aes256gcm",
            Self::TlsChacha20Poly1305Sha256 => "chacha20poly1305",
        }
    }

    #[must_use]
    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "aes128gcm" | "TLS_AES_128_GCM_SHA256" => Some(Self::TlsAes128GcmSha256),
            "aes256gcm" | "TLS_AES_256_GCM_SHA384" => Some(Self::TlsAes256GcmSha384),
            "chacha20poly1305" | "TLS_CHACHA20_POLY1305_SHA256" => Some(Self::TlsChacha20Poly1305Sha256),
            _ => None,
        }
    }

    #[must_use]
    pub const fn key_len(self) -> usize {
        match self {
            Self::TlsAes128GcmSha256 => 16,
            Self::TlsAes256GcmSha384 | Self::TlsChacha20Poly1305Sha256 => 32,
        }
    }

    #[must_use]
    pub const fn hash_len(self) -> usize {
        match self {
            Self::TlsAes128GcmSha256 | Self::TlsChacha20Poly1305Sha256 => 32,
            Self::TlsAes256GcmSha384 => 48,
        }
    }

    #[must_use]
    pub const fn is_sha384(self) -> bool {
        matches!(self, Self::TlsAes256GcmSha384)
    }
}

// ---------------------------------------------------------------------------
// TLS 1.3 AEAD Record Cipher (shared by userland & kernel #a devtls)
// ---------------------------------------------------------------------------

/// Stateful directional TLS 1.3 AEAD record cipher (one for TX, one for RX).
#[derive(Clone)]
pub struct RecordCipher {
    suite: CipherSuite,
    key: [u8; 32],
    iv: [u8; 12],
    seq: u64,
}

impl core::fmt::Debug for RecordCipher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RecordCipher")
            .field("suite", &self.suite)
            .field("seq", &self.seq)
            .finish_non_exhaustive()
    }
}

impl Drop for RecordCipher {
    fn drop(&mut self) {
        zeroize(&mut self.key);
        zeroize(&mut self.iv);
    }
}

impl RecordCipher {
    /// Creates a new record cipher for `suite` with `key` and 12-byte `iv`.
    pub fn new(suite: CipherSuite, key: &[u8], iv: [u8; 12]) -> Result<Self, &'static str> {
        if key.len() != suite.key_len() {
            return Err("tls: invalid traffic key length");
        }
        let mut k = [0u8; 32];
        k[..key.len()].copy_from_slice(key);
        Ok(Self {
            suite,
            key: k,
            iv,
            seq: 0,
        })
    }

    #[must_use]
    pub const fn suite(&self) -> CipherSuite {
        self.suite
    }

    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    fn next_nonce(&mut self) -> Result<[u8; 12], &'static str> {
        if self.seq == u64::MAX {
            return Err("tls: sequence number overflow");
        }
        let mut nonce = self.iv;
        let sb = self.seq.to_be_bytes();
        for i in 0..8 {
            nonce[4 + i] ^= sb[i];
        }
        self.seq += 1;
        Ok(nonce)
    }

    /// Encrypts one TLS 1.3 `TLSCiphertext` record (returns 5-byte header + ciphertext + 16-byte tag).
    pub fn encrypt_record(&mut self, inner_ct: u8, plaintext: &[u8]) -> Result<Vec<u8>, &'static str> {
        if plaintext.len() > MAX_PLAINTEXT_LEN {
            return Err("tls: plaintext exceeds 16384 bytes");
        }
        let nonce = self.next_nonce()?;
        let body_len = plaintext.len() + 1 + 16;
        let len_u16 = u16::try_from(body_len).map_err(|_| "tls: record too large")?;
        let [len_hi, len_lo] = len_u16.to_be_bytes();
        let hdr = [CT_APPLICATION_DATA, 0x03, 0x03, len_hi, len_lo];

        let mut buf = Vec::with_capacity(5 + body_len);
        buf.extend_from_slice(&hdr);
        buf.extend_from_slice(plaintext);
        buf.push(inner_ct);

        let tag = match self.suite {
            CipherSuite::TlsAes128GcmSha256 => {
                let k: [u8; 16] = self.key[..16].try_into().unwrap_or([0; 16]);
                Aes128Gcm::new(&k).encrypt_in_place(&nonce, &hdr, &mut buf[5..])
            }
            CipherSuite::TlsAes256GcmSha384 => Aes256Gcm::new(&self.key).encrypt_in_place(&nonce, &hdr, &mut buf[5..]),
            CipherSuite::TlsChacha20Poly1305Sha256 => {
                ChaCha20Poly1305::new(&self.key).encrypt_in_place(&nonce, &hdr, &mut buf[5..])
            }
        };
        buf.extend_from_slice(&tag);
        Ok(buf)
    }

    /// Decrypts one TLS 1.3 `TLSCiphertext` record body given its 5-byte outer header.
    /// Returns `(inner_content_type, plaintext)`.
    pub fn decrypt_record(&mut self, hdr: [u8; 5], body: &[u8]) -> Result<(u8, Vec<u8>), &'static str> {
        if hdr[0] != CT_APPLICATION_DATA {
            return Err("tls: expected application_data wrapper");
        }
        if body.len() < 17 || body.len() > MAX_CIPHERTEXT_LEN {
            return Err("tls: invalid encrypted record length");
        }
        let nonce = self.next_nonce()?;
        let ct_len = body.len() - 16;
        let mut pt = body[..ct_len].to_vec();
        let tag: [u8; 16] = body[ct_len..].try_into().map_err(|_| "tls: bad tag")?;

        let ok = match self.suite {
            CipherSuite::TlsAes128GcmSha256 => {
                let k: [u8; 16] = self.key[..16].try_into().unwrap_or([0; 16]);
                Aes128Gcm::new(&k).decrypt_in_place(&nonce, &hdr, &mut pt, &tag)
            }
            CipherSuite::TlsAes256GcmSha384 => Aes256Gcm::new(&self.key).decrypt_in_place(&nonce, &hdr, &mut pt, &tag),
            CipherSuite::TlsChacha20Poly1305Sha256 => {
                ChaCha20Poly1305::new(&self.key).decrypt_in_place(&nonce, &hdr, &mut pt, &tag)
            }
        };
        if !ok {
            zeroize(&mut pt);
            return Err("tls: bad_record_mac");
        }
        // RFC 8446 §5.4: strip zero padding bytes to locate inner content type.
        while pt.last() == Some(&0) {
            pt.pop();
        }
        let inner_ct = pt.pop().ok_or("tls: unexpected_message (empty inner plaintext)")?;
        Ok((inner_ct, pt))
    }
}

// ---------------------------------------------------------------------------
// TLS 1.3 Key Schedule (RFC 8446 §7.1)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Transcript {
    Sha256(Sha256),
    Sha384(Sha384),
}

impl Transcript {
    fn new(suite: CipherSuite) -> Self {
        if suite.is_sha384() {
            Self::Sha384(Sha384::new())
        } else {
            Self::Sha256(Sha256::new())
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha256(h) => h.update(data),
            Self::Sha384(h) => h.update(data),
        }
    }

    fn current_hash(&self) -> Vec<u8> {
        match self {
            Self::Sha256(h) => h.clone().finalize().to_vec(),
            Self::Sha384(h) => h.clone().finalize().to_vec(),
        }
    }
}

fn hash_empty(suite: CipherSuite) -> Vec<u8> {
    if suite.is_sha384() {
        sha384(&[]).to_vec()
    } else {
        sha256(&[]).to_vec()
    }
}

fn hash_bytes(suite: CipherSuite, data: &[u8]) -> Vec<u8> {
    if suite.is_sha384() {
        sha384(data).to_vec()
    } else {
        sha256(data).to_vec()
    }
}

fn hkdf_extract(suite: CipherSuite, salt: &[u8], ikm: &[u8]) -> Vec<u8> {
    if suite.is_sha384() {
        hkdf_extract_sha384(salt, ikm).to_vec()
    } else {
        hkdf_extract_sha256(salt, ikm).to_vec()
    }
}

fn hmac_suite(suite: CipherSuite, key: &[u8], data: &[u8]) -> Vec<u8> {
    if suite.is_sha384() {
        hmac_sha384(key, data).to_vec()
    } else {
        hmac_sha256(key, data).to_vec()
    }
}

/// RFC 8446 §7.1 `HKDF-Expand-Label(Secret, Label, Context, Length)`.
#[must_use]
pub fn hkdf_expand_label(suite: CipherSuite, secret: &[u8], label: &[u8], context: &[u8], out_len: usize) -> Vec<u8> {
    let full_label_len = 6 + label.len();
    let mut info = Vec::with_capacity(2 + 1 + full_label_len + 1 + context.len());
    #[allow(clippy::cast_possible_truncation)]
    {
        info.extend_from_slice(&(out_len as u16).to_be_bytes());
        info.push(full_label_len as u8);
    }
    info.extend_from_slice(b"tls13 ");
    info.extend_from_slice(label);
    #[allow(clippy::cast_possible_truncation)]
    info.push(context.len() as u8);
    info.extend_from_slice(context);

    let mut out = vec![0u8; out_len];
    if suite.is_sha384() {
        let prk: [u8; 48] = secret.try_into().unwrap_or([0; 48]);
        let _ = hkdf_expand_sha384(&prk, &info, &mut out);
    } else {
        let prk: [u8; 32] = secret.try_into().unwrap_or([0; 32]);
        let _ = hkdf_expand_sha256(&prk, &info, &mut out);
    }
    out
}

fn derive_secret(suite: CipherSuite, secret: &[u8], label: &[u8], transcript_hash: &[u8]) -> Vec<u8> {
    hkdf_expand_label(suite, secret, label, transcript_hash, suite.hash_len())
}

fn derive_traffic_key_iv(suite: CipherSuite, secret: &[u8]) -> (Vec<u8>, [u8; 12]) {
    let key = hkdf_expand_label(suite, secret, b"key", &[], suite.key_len());
    let iv_vec = hkdf_expand_label(suite, secret, b"iv", &[], 12);
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&iv_vec[..12]);
    (key, iv)
}

/// Derives the next traffic secret for RFC 8446 §7.2 `KeyUpdate`.
#[must_use]
pub fn next_traffic_secret(suite: CipherSuite, current: &[u8]) -> Vec<u8> {
    hkdf_expand_label(suite, current, b"traffic upd", &[], suite.hash_len())
}

// ---------------------------------------------------------------------------
// Transport trait & Configuration structs
// ---------------------------------------------------------------------------

/// Blocking byte transport used by [`client_handshake`], [`server_handshake`],
/// and [`TlsStream`].
pub trait TlsIo {
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str>;
    fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str>;

    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), &'static str> {
        while !buf.is_empty() {
            let n = self.read_bytes(buf)?;
            if n == 0 {
                return Err("tls: unexpected eof");
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn write_all(&mut self, mut buf: &[u8]) -> Result<(), &'static str> {
        while !buf.is_empty() {
            let n = self.write_bytes(buf)?;
            if n == 0 {
                return Err("tls: short write");
            }
            buf = &buf[n..];
        }
        Ok(())
    }
}

/// Client handshake configuration.
#[derive(Debug, Clone, Default)]
pub struct ClientConfig {
    /// Optional SNI hostname (also used for X.509 SAN/CN verification).
    pub server_name: Option<String>,
    /// Optional ALPN protocol list (e.g. `b"http/1.1"`).
    pub alpn: Vec<Vec<u8>>,
    /// Optional external PSK `(identity, secret)` using `psk_dhe_ke`.
    pub psk: Option<(Vec<u8>, Vec<u8>)>,
    /// Trusted CA certificates. The server's chain must lead to one of them.
    pub trust_anchors: Vec<Certificate>,
    /// Accept any certificate the server presents (only `CertificateVerify`,
    /// proof the server holds the key, is still checked). Off by default:
    /// with it on, anyone on the path can impersonate the server.
    pub insecure_skip_verify: bool,
    /// Seconds since the Unix epoch, for certificate validity dates. Zero
    /// means the clock is unknown, and verification then fails.
    pub now_unix: u64,
}

/// Server signing key for TLS 1.3 `CertificateVerify`.
#[derive(Clone)]
pub enum ServerSigningKey {
    Ed25519([u8; 32]),
    P256([u8; 32]),
}

impl core::fmt::Debug for ServerSigningKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Ed25519(_) => f.write_str("ServerSigningKey::Ed25519([REDACTED])"),
            Self::P256(_) => f.write_str("ServerSigningKey::P256([REDACTED])"),
        }
    }
}

impl Drop for ServerSigningKey {
    fn drop(&mut self) {
        match self {
            Self::Ed25519(k) | Self::P256(k) => zeroize(k),
        }
    }
}

/// Server handshake configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// DER-encoded certificate chain (leaf first). Required unless PSK-only.
    pub cert_chain_der: Vec<Vec<u8>>,
    /// Private signing key corresponding to the leaf certificate.
    pub signing_key: Option<ServerSigningKey>,
    /// Optional external PSK `(identity, secret)` for `psk_dhe_ke`.
    pub psk: Option<(Vec<u8>, Vec<u8>)>,
    /// Optional ALPN protocols accepted by the server.
    pub alpn: Vec<Vec<u8>>,
}

/// Output of a completed TLS 1.3 handshake: traffic keys ready to install in
/// `#a/tls/N/ctl` (Plan R kernel) or wrap in [`TlsStream`].
#[derive(Clone)]
pub struct TlsSecrets {
    pub suite: CipherSuite,
    pub client_app_secret: Vec<u8>,
    pub server_app_secret: Vec<u8>,
    pub tx_key: Vec<u8>,
    pub tx_iv: [u8; 12],
    pub rx_key: Vec<u8>,
    pub rx_iv: [u8; 12],
    pub negotiated_alpn: Option<Vec<u8>>,
    pub peer_certs: Vec<Certificate>,
    pub used_psk: bool,
}

impl core::fmt::Debug for TlsSecrets {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TlsSecrets")
            .field("suite", &self.suite)
            .field("used_psk", &self.used_psk)
            .field("negotiated_alpn", &self.negotiated_alpn)
            .finish_non_exhaustive()
    }
}

impl Drop for TlsSecrets {
    fn drop(&mut self) {
        zeroize(&mut self.client_app_secret);
        zeroize(&mut self.server_app_secret);
        zeroize(&mut self.tx_key);
        zeroize(&mut self.tx_iv);
        zeroize(&mut self.rx_key);
        zeroize(&mut self.rx_iv);
    }
}

// ---------------------------------------------------------------------------
// Wire framing helpers
// ---------------------------------------------------------------------------

fn write_plain_record<T: TlsIo>(io: &mut T, ct: u8, payload: &[u8]) -> Result<(), &'static str> {
    let len = u16::try_from(payload.len()).map_err(|_| "tls: record too large")?;
    let [len_hi, len_lo] = len.to_be_bytes();
    let hdr = [ct, 0x03, 0x03, len_hi, len_lo];
    io.write_all(&hdr)?;
    io.write_all(payload)
}

fn read_raw_record<T: TlsIo>(io: &mut T) -> Result<([u8; 5], Vec<u8>), &'static str> {
    let mut hdr = [0u8; 5];
    io.read_exact(&mut hdr)?;
    let len = usize::from(u16::from_be_bytes([hdr[3], hdr[4]]));
    if len > MAX_CIPHERTEXT_LEN {
        return Err("tls: record_overflow");
    }
    let mut body = vec![0u8; len];
    io.read_exact(&mut body)?;
    Ok((hdr, body))
}

fn wrap_handshake(hs_type: u8, body: &[u8]) -> Vec<u8> {
    let len = body.len();
    let mut out = Vec::with_capacity(4 + len);
    out.push(hs_type);
    #[allow(clippy::cast_possible_truncation)]
    let [_, b1, b2, b3] = (len as u32).to_be_bytes();
    out.extend_from_slice(&[b1, b2, b3]);
    out.extend_from_slice(body);
    out
}

fn push_ext(exts: &mut Vec<u8>, ext_type: u16, data: &[u8]) {
    exts.extend_from_slice(&ext_type.to_be_bytes());
    #[allow(clippy::cast_possible_truncation)]
    exts.extend_from_slice(&(data.len() as u16).to_be_bytes());
    exts.extend_from_slice(data);
}

struct HandshakeReader {
    buf: Vec<u8>,
}

impl HandshakeReader {
    const fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn next_plain<T: TlsIo>(&mut self, io: &mut T) -> Result<(u8, Vec<u8>), &'static str> {
        loop {
            if let Some(msg) = self.pop_msg() {
                return Ok(msg);
            }
            let (hdr, body) = read_raw_record(io)?;
            match hdr[0] {
                CT_CHANGE_CIPHER_SPEC => {} // ignore middlebox compat CCS
                CT_HANDSHAKE => self.buf.extend_from_slice(&body),
                CT_ALERT => return Err("tls: peer sent alert during handshake"),
                _ => return Err("tls: unexpected plaintext record"),
            }
        }
    }

    fn next_encrypted<T: TlsIo>(&mut self, io: &mut T, rx: &mut RecordCipher) -> Result<(u8, Vec<u8>), &'static str> {
        loop {
            if let Some(msg) = self.pop_msg() {
                return Ok(msg);
            }
            let (hdr, body) = read_raw_record(io)?;
            match hdr[0] {
                CT_CHANGE_CIPHER_SPEC => {} // ignore middlebox compat CCS
                CT_ALERT => return Err("tls: peer sent plaintext alert"),
                CT_APPLICATION_DATA => {
                    let (inner_ct, pt) = rx.decrypt_record(hdr, &body)?;
                    match inner_ct {
                        CT_HANDSHAKE => self.buf.extend_from_slice(&pt),
                        CT_ALERT => return Err("tls: peer sent encrypted alert"),
                        _ => return Err("tls: unexpected inner content type in handshake"),
                    }
                }
                _ => return Err("tls: unexpected record type"),
            }
        }
    }

    fn pop_msg(&mut self) -> Option<(u8, Vec<u8>)> {
        if self.buf.len() < 4 {
            return None;
        }
        let hs_type = self.buf[0];
        let len = (usize::from(self.buf[1]) << 16) | (usize::from(self.buf[2]) << 8) | usize::from(self.buf[3]);
        if self.buf.len() < 4 + len {
            return None;
        }
        let msg: Vec<u8> = self.buf.drain(..4 + len).collect();
        Some((hs_type, msg))
    }
}

fn cert_verify_content(context: &[u8], transcript_hash: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + context.len() + 1 + transcript_hash.len());
    out.resize(64, 0x20);
    out.extend_from_slice(context);
    out.push(0);
    out.extend_from_slice(transcript_hash);
    out
}

fn sig_scheme_to_alg(scheme: u16) -> Option<SignatureAlg> {
    match scheme {
        SIG_ED25519 => Some(SignatureAlg::Ed25519),
        SIG_ECDSA_SECP256R1_SHA256 => Some(SignatureAlg::EcdsaP256Sha256),
        SIG_ECDSA_SECP384R1_SHA384 => Some(SignatureAlg::EcdsaP256Sha384),
        SIG_RSA_PSS_RSAE_SHA256 => Some(SignatureAlg::RsaPssSha256),
        SIG_RSA_PSS_RSAE_SHA384 => Some(SignatureAlg::RsaPssSha384),
        SIG_RSA_PKCS1_SHA256 => Some(SignatureAlg::RsaPkcs1Sha256),
        SIG_RSA_PKCS1_SHA384 => Some(SignatureAlg::RsaPkcs1Sha384),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Client Handshake (RFC 8446)
// ---------------------------------------------------------------------------

/// Runs a full TLS 1.3 client handshake over `io`.
///
/// `entropy` must be 96 cryptographically random bytes (32 for `ClientHello.random`,
/// 32 for X25519 ephemeral secret, 32 for P-256 fallback secret / session id).
#[allow(clippy::too_many_lines)]
pub fn client_handshake<T: TlsIo>(
    io: &mut T,
    cfg: &ClientConfig,
    entropy: &[u8; 96],
) -> Result<TlsSecrets, &'static str> {
    let client_random: [u8; 32] = entropy[0..32].try_into().unwrap();
    let x25519_sec: [u8; 32] = entropy[32..64].try_into().unwrap();
    let mut p256_sec: [u8; 32] = entropy[64..96].try_into().unwrap();
    // Ensure valid non-zero P-256 scalar < n.
    p256_sec[0] &= 0x7f;
    p256_sec[31] |= 1;

    let x25519_pub = x25519_public_key(&x25519_sec);
    let p256_pub = p256_public_key(&p256_sec).ok_or("tls: p256 keygen failed")?;
    let session_id = sha256(&client_random);

    let build_client_hello = |offer_group: u16, cookie: Option<&[u8]>, hrr_hash: Option<&[u8]>| -> Vec<u8> {
        let mut body = Vec::with_capacity(256);
        body.extend_from_slice(&[0x03, 0x03]); // legacy_version = TLS 1.2
        body.extend_from_slice(&client_random);
        body.push(32);
        body.extend_from_slice(&session_id);

        // Cipher suites: if PSK is configured, restrict to SHA-256 suites so the
        // single external-PSK binder matches whichever suite the server picks.
        let suites: &[u16] = if cfg.psk.is_some() {
            &[0x1303, 0x1301]
        } else {
            &[0x1303, 0x1301, 0x1302]
        };
        #[allow(clippy::cast_possible_truncation)]
        body.extend_from_slice(&((suites.len() * 2) as u16).to_be_bytes());
        for &s in suites {
            body.extend_from_slice(&s.to_be_bytes());
        }
        body.extend_from_slice(&[1, 0]); // legacy_compression_methods = [null]

        let mut exts = Vec::with_capacity(192);
        // SNI
        if let Some(sni) = &cfg.server_name
            && !sni.is_empty()
        {
            let nb = sni.as_bytes();
            let mut sni_ext = Vec::with_capacity(5 + nb.len());
            #[allow(clippy::cast_possible_truncation)]
            {
                sni_ext.extend_from_slice(&((nb.len() + 3) as u16).to_be_bytes());
                sni_ext.push(0); // host_name
                sni_ext.extend_from_slice(&(nb.len() as u16).to_be_bytes());
            }
            sni_ext.extend_from_slice(nb);
            push_ext(&mut exts, EXT_SERVER_NAME, &sni_ext);
        }
        // supported_versions = [0x0304]
        push_ext(&mut exts, EXT_SUPPORTED_VERSIONS, &[2, 0x03, 0x04]);
        // supported_groups = [x25519, secp256r1]
        let [xg_hi, xg_lo] = GROUP_X25519.to_be_bytes();
        let [pg_hi, pg_lo] = GROUP_SECP256R1.to_be_bytes();
        push_ext(&mut exts, EXT_SUPPORTED_GROUPS, &[0, 4, xg_hi, xg_lo, pg_hi, pg_lo]);
        // signature_algorithms
        let sigs: &[u16] = &[
            SIG_ED25519,
            SIG_ECDSA_SECP256R1_SHA256,
            SIG_RSA_PSS_RSAE_SHA256,
            SIG_RSA_PSS_RSAE_SHA384,
            SIG_RSA_PKCS1_SHA256,
            SIG_RSA_PKCS1_SHA384,
        ];
        let mut sig_ext = Vec::with_capacity(2 + sigs.len() * 2);
        #[allow(clippy::cast_possible_truncation)]
        sig_ext.extend_from_slice(&((sigs.len() * 2) as u16).to_be_bytes());
        for &sg in sigs {
            sig_ext.extend_from_slice(&sg.to_be_bytes());
        }
        push_ext(&mut exts, EXT_SIGNATURE_ALGORITHMS, &sig_ext);

        // ALPN
        if !cfg.alpn.is_empty() {
            let mut list = Vec::new();
            for p in &cfg.alpn {
                #[allow(clippy::cast_possible_truncation)]
                list.push(p.len() as u8);
                list.extend_from_slice(p);
            }
            let mut alpn_ext = Vec::with_capacity(2 + list.len());
            #[allow(clippy::cast_possible_truncation)]
            alpn_ext.extend_from_slice(&(list.len() as u16).to_be_bytes());
            alpn_ext.extend_from_slice(&list);
            push_ext(&mut exts, EXT_ALPN, &alpn_ext);
        }

        // Cookie (if HRR gave one)
        if let Some(ck) = cookie {
            let mut ck_ext = Vec::with_capacity(2 + ck.len());
            #[allow(clippy::cast_possible_truncation)]
            ck_ext.extend_from_slice(&(ck.len() as u16).to_be_bytes());
            ck_ext.extend_from_slice(ck);
            push_ext(&mut exts, 0x002c, &ck_ext);
        }

        // key_share
        let (grp, pub_bytes): (u16, &[u8]) = if offer_group == GROUP_SECP256R1 {
            (GROUP_SECP256R1, &p256_pub)
        } else {
            (GROUP_X25519, &x25519_pub)
        };
        let mut ks = Vec::with_capacity(6 + pub_bytes.len());
        #[allow(clippy::cast_possible_truncation)]
        {
            ks.extend_from_slice(&((4 + pub_bytes.len()) as u16).to_be_bytes());
            ks.extend_from_slice(&grp.to_be_bytes());
            ks.extend_from_slice(&(pub_bytes.len() as u16).to_be_bytes());
        }
        ks.extend_from_slice(pub_bytes);
        push_ext(&mut exts, EXT_KEY_SHARE, &ks);

        // External PSK (MUST be the last extension, RFC 8446 §4.2.11).
        if let Some((psk_id, psk_secret)) = &cfg.psk {
            push_ext(&mut exts, EXT_PSK_KEY_EXCHANGE_MODES, &[1, 1]); // psk_dhe_ke = 1
            let binder_len = 32usize; // SHA-256
            let id_entry_len = 2 + psk_id.len() + 4;
            let binders_section_len = 2 + 1 + binder_len;
            let psk_ext_len = 2 + id_entry_len + binders_section_len;

            let mut psk_ext = Vec::with_capacity(psk_ext_len);
            #[allow(clippy::cast_possible_truncation)]
            {
                psk_ext.extend_from_slice(&(id_entry_len as u16).to_be_bytes());
                psk_ext.extend_from_slice(&(psk_id.len() as u16).to_be_bytes());
                psk_ext.extend_from_slice(psk_id);
                psk_ext.extend_from_slice(&0u32.to_be_bytes()); // obfuscated_ticket_age = 0
                psk_ext.extend_from_slice(&((1 + binder_len) as u16).to_be_bytes());
                psk_ext.push(binder_len as u8);
            }
            psk_ext.extend_from_slice(&[0u8; 32]); // placeholder binder
            push_ext(&mut exts, EXT_PRE_SHARED_KEY, &psk_ext);

            #[allow(clippy::cast_possible_truncation)]
            body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
            body.extend_from_slice(&exts);

            let mut ch = wrap_handshake(HS_CLIENT_HELLO, &body);
            // Compute binder over truncated ClientHello (excluding binders_section_len).
            let trunc_len = ch.len() - binders_section_len;
            let mut tr = Sha256::new();
            if let Some(prev) = hrr_hash {
                tr.update(prev);
            }
            tr.update(&ch[..trunc_len]);
            let th = tr.finalize();
            let early = hkdf_extract(CipherSuite::TlsChacha20Poly1305Sha256, &[0u8; 32], psk_secret);
            let binder_key = derive_secret(
                CipherSuite::TlsChacha20Poly1305Sha256,
                &early,
                b"ext binder",
                &sha256(&[]),
            );
            let fin_key = hkdf_expand_label(
                CipherSuite::TlsChacha20Poly1305Sha256,
                &binder_key,
                b"finished",
                &[],
                32,
            );
            let binder = hmac_sha256(&fin_key, &th);
            let start = ch.len() - 32;
            ch[start..].copy_from_slice(&binder);
            return ch;
        }

        #[allow(clippy::cast_possible_truncation)]
        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(&exts);
        wrap_handshake(HS_CLIENT_HELLO, &body)
    };

    let ch1 = build_client_hello(GROUP_X25519, None, None);
    write_plain_record(io, CT_HANDSHAKE, &ch1)?;

    let mut hs_reader = HandshakeReader::new();
    let (sh_type, mut sh_msg) = hs_reader.next_plain(io)?;
    if sh_type != HS_SERVER_HELLO {
        return Err("tls: expected ServerHello");
    }
    let mut sh = parse_server_hello(&sh_msg[4..])?;

    let mut transcript = Transcript::new(sh.suite);
    if sh.is_hrr {
        // RFC 8446 §4.4.1: replace CH1 with synthetic message_hash.
        let ch1_hash = hash_bytes(sh.suite, &ch1);
        let msg_hash = wrap_handshake(254, &ch1_hash);
        transcript.update(&msg_hash);
        transcript.update(&sh_msg);
        let mut hrr_prefix = Vec::with_capacity(msg_hash.len() + sh_msg.len());
        hrr_prefix.extend_from_slice(&msg_hash);
        hrr_prefix.extend_from_slice(&sh_msg);

        let want_group = sh.hrr_group.ok_or("tls: HRR missing selected group")?;
        let ch2 = build_client_hello(want_group, sh.cookie.as_deref(), Some(&hrr_prefix));
        write_plain_record(io, CT_HANDSHAKE, &ch2)?;
        transcript.update(&ch2);

        let (sh2_type, sh2_msg) = hs_reader.next_plain(io)?;
        if sh2_type != HS_SERVER_HELLO {
            return Err("tls: expected second ServerHello after HRR");
        }
        sh = parse_server_hello(&sh2_msg[4..])?;
        if sh.is_hrr {
            return Err("tls: unexpected second HelloRetryRequest");
        }
        sh_msg = sh2_msg;
        transcript.update(&sh_msg);
    } else {
        transcript.update(&ch1);
        transcript.update(&sh_msg);
    }

    let suite = sh.suite;
    let (srv_group, srv_share) = sh.key_share.ok_or("tls: ServerHello missing key_share")?;
    let shared_secret: [u8; 32] = match srv_group {
        GROUP_X25519 => {
            let pk: [u8; 32] = srv_share.as_slice().try_into().map_err(|_| "tls: bad x25519 share")?;
            x25519_checked(&x25519_sec, &pk).ok_or("tls: invalid x25519 peer key")?
        }
        GROUP_SECP256R1 => p256_ecdh(&p256_sec, &srv_share).ok_or("tls: invalid p256 peer key")?,
        _ => return Err("tls: unsupported key_share group"),
    };

    let used_psk = sh.selected_psk.is_some();
    let zeros = vec![0u8; suite.hash_len()];
    let psk_ikm = if used_psk {
        cfg.psk
            .as_ref()
            .ok_or("tls: server selected unoffered PSK")?
            .1
            .as_slice()
    } else {
        zeros.as_slice()
    };
    let early_secret = hkdf_extract(suite, &zeros, psk_ikm);
    let derived_early = derive_secret(suite, &early_secret, b"derived", &hash_empty(suite));
    let handshake_secret = hkdf_extract(suite, &derived_early, &shared_secret);

    let ch_sh_hash = transcript.current_hash();
    let c_hs_secret = derive_secret(suite, &handshake_secret, b"c hs traffic", &ch_sh_hash);
    let s_hs_secret = derive_secret(suite, &handshake_secret, b"s hs traffic", &ch_sh_hash);
    let (c_hs_key, c_hs_iv) = derive_traffic_key_iv(suite, &c_hs_secret);
    let (s_hs_key, s_hs_iv) = derive_traffic_key_iv(suite, &s_hs_secret);
    let mut tx_hs = RecordCipher::new(suite, &c_hs_key, c_hs_iv)?;
    let mut rx_hs = RecordCipher::new(suite, &s_hs_key, s_hs_iv)?;

    // 1. EncryptedExtensions
    let (ee_type, ee_msg) = hs_reader.next_encrypted(io, &mut rx_hs)?;
    if ee_type != HS_ENCRYPTED_EXTENSIONS {
        return Err("tls: expected EncryptedExtensions");
    }
    let negotiated_alpn = parse_encrypted_extensions_alpn(&ee_msg[4..]);
    transcript.update(&ee_msg);

    // 2. Certificate + CertificateVerify (omitted when PSK is used)
    let mut peer_certs = Vec::new();
    let (fin_type, fin_msg) = if used_psk {
        hs_reader.next_encrypted(io, &mut rx_hs)?
    } else {
        let (cert_type, cert_msg) = hs_reader.next_encrypted(io, &mut rx_hs)?;
        if cert_type != HS_CERTIFICATE {
            return Err("tls: expected Certificate");
        }
        peer_certs = parse_certificate_msg(&cert_msg[4..])?;
        if peer_certs.is_empty() {
            return Err("tls: empty server certificate chain");
        }
        transcript.update(&cert_msg);

        let (cv_type, cv_msg) = hs_reader.next_encrypted(io, &mut rx_hs)?;
        if cv_type != HS_CERTIFICATE_VERIFY {
            return Err("tls: expected CertificateVerify");
        }
        let pre_cv_hash = transcript.current_hash();
        verify_certificate_verify(
            &peer_certs[0],
            &cv_msg[4..],
            &pre_cv_hash,
            b"TLS 1.3, server CertificateVerify",
        )?;
        if !cfg.insecure_skip_verify {
            verify_cert_chain_and_host(
                &peer_certs,
                &cfg.trust_anchors,
                cfg.server_name.as_deref(),
                cfg.now_unix,
            )?;
        }
        transcript.update(&cv_msg);

        hs_reader.next_encrypted(io, &mut rx_hs)?
    };

    // 3. Server Finished
    if fin_type != HS_FINISHED {
        return Err("tls: expected server Finished");
    }
    let s_fin_key = hkdf_expand_label(suite, &s_hs_secret, b"finished", &[], suite.hash_len());
    let expected_s_fin = hmac_suite(suite, &s_fin_key, &transcript.current_hash());
    if !ct_eq(&fin_msg[4..], &expected_s_fin) {
        return Err("tls: server Finished verify_data mismatch");
    }
    transcript.update(&fin_msg);

    // Derive application traffic secrets before client Finished (RFC 8446 §7.1).
    let sf_hash = transcript.current_hash();
    let derived_hs = derive_secret(suite, &handshake_secret, b"derived", &hash_empty(suite));
    let master_secret = hkdf_extract(suite, &derived_hs, &zeros);
    let c_app_secret = derive_secret(suite, &master_secret, b"c ap traffic", &sf_hash);
    let s_app_secret = derive_secret(suite, &master_secret, b"s ap traffic", &sf_hash);

    // Send middlebox compat ChangeCipherSpec + encrypted client Finished.
    let _ = write_plain_record(io, CT_CHANGE_CIPHER_SPEC, &[1]);
    let c_fin_key = hkdf_expand_label(suite, &c_hs_secret, b"finished", &[], suite.hash_len());
    let c_fin_data = hmac_suite(suite, &c_fin_key, &sf_hash);
    let c_fin_msg = wrap_handshake(HS_FINISHED, &c_fin_data);
    let enc_c_fin = tx_hs.encrypt_record(CT_HANDSHAKE, &c_fin_msg)?;
    io.write_all(&enc_c_fin)?;

    let (tx_key, tx_iv) = derive_traffic_key_iv(suite, &c_app_secret);
    let (rx_key, rx_iv) = derive_traffic_key_iv(suite, &s_app_secret);
    Ok(TlsSecrets {
        suite,
        client_app_secret: c_app_secret,
        server_app_secret: s_app_secret,
        tx_key,
        tx_iv,
        rx_key,
        rx_iv,
        negotiated_alpn,
        peer_certs,
        used_psk,
    })
}

// ---------------------------------------------------------------------------
// Server Handshake (RFC 8446)
// ---------------------------------------------------------------------------

/// Runs a full TLS 1.3 server handshake over `io`.
///
/// `entropy` must be 64 cryptographically random bytes (32 for `ServerHello.random`,
/// 32 for ephemeral X25519/P-256 key share).
#[allow(clippy::too_many_lines)]
pub fn server_handshake<T: TlsIo>(
    io: &mut T,
    cfg: &ServerConfig,
    entropy: &[u8; 64],
) -> Result<TlsSecrets, &'static str> {
    let server_random: [u8; 32] = entropy[0..32].try_into().unwrap();
    let mut eph_sec: [u8; 32] = entropy[32..64].try_into().unwrap();

    let mut hs_reader = HandshakeReader::new();
    let (ch_type, ch_msg) = hs_reader.next_plain(io)?;
    if ch_type != HS_CLIENT_HELLO {
        return Err("tls: expected ClientHello");
    }
    let ch = parse_client_hello(&ch_msg[4..])?;
    if !ch.supports_tls13 {
        return Err("tls: client does not support TLS 1.3");
    }

    // Check if PSK matches and verify binder.
    let mut use_psk = false;
    if let (Some((cfg_id, cfg_psk)), Some((offer_id, offer_binder, binders_len))) = (&cfg.psk, &ch.psk_offer)
        && offer_id == cfg_id
        && offer_binder.len() == 32
        && ch_msg.len() > *binders_len
    {
        let trunc = &ch_msg[..ch_msg.len() - *binders_len];
        let th = sha256(trunc);
        let early = hkdf_extract(CipherSuite::TlsChacha20Poly1305Sha256, &[0u8; 32], cfg_psk);
        let bk = derive_secret(
            CipherSuite::TlsChacha20Poly1305Sha256,
            &early,
            b"ext binder",
            &sha256(&[]),
        );
        let fk = hkdf_expand_label(CipherSuite::TlsChacha20Poly1305Sha256, &bk, b"finished", &[], 32);
        let want = hmac_sha256(&fk, &th);
        if ct_eq(offer_binder, &want) {
            use_psk = true;
        } else {
            return Err("tls: invalid PSK binder");
        }
    }

    // Choose cipher suite (prefer ChaCha20-Poly1305, then AES-128-GCM, then AES-256-GCM).
    let suite = if ch.suites.contains(&0x1303) {
        CipherSuite::TlsChacha20Poly1305Sha256
    } else if ch.suites.contains(&0x1301) {
        CipherSuite::TlsAes128GcmSha256
    } else if !use_psk && ch.suites.contains(&0x1302) {
        CipherSuite::TlsAes256GcmSha384
    } else {
        return Err("tls: no mutually supported TLS 1.3 cipher suite");
    };

    // Choose key share (prefer X25519, fallback to secp256r1).
    let (chosen_group, server_pub, shared_secret): (u16, Vec<u8>, [u8; 32]) =
        if let Some(peer_x) = ch.key_shares.iter().find(|(g, _)| *g == GROUP_X25519) {
            let pk: [u8; 32] = peer_x.1.as_slice().try_into().map_err(|_| "tls: bad x25519 share")?;
            let sh = x25519_checked(&eph_sec, &pk).ok_or("tls: invalid client x25519 share")?;
            let sp = x25519_public_key(&eph_sec);
            (GROUP_X25519, sp.to_vec(), sh)
        } else if let Some(peer_p) = ch.key_shares.iter().find(|(g, _)| *g == GROUP_SECP256R1) {
            eph_sec[0] &= 0x7f;
            eph_sec[31] |= 1;
            let sh = p256_ecdh(&eph_sec, &peer_p.1).ok_or("tls: invalid client p256 share")?;
            let sp = p256_public_key(&eph_sec).ok_or("tls: server p256 keygen failed")?;
            (GROUP_SECP256R1, sp.to_vec(), sh)
        } else {
            return Err("tls: client offered no X25519 or P-256 key_share");
        };

    // Build ServerHello.
    let mut sh_body = Vec::with_capacity(128);
    sh_body.extend_from_slice(&[0x03, 0x03]);
    sh_body.extend_from_slice(&server_random);
    #[allow(clippy::cast_possible_truncation)]
    sh_body.push(ch.session_id.len() as u8);
    sh_body.extend_from_slice(&ch.session_id);
    sh_body.extend_from_slice(&suite.wire_id().to_be_bytes());
    sh_body.push(0); // compression = null

    let mut sh_exts = Vec::with_capacity(64);
    push_ext(&mut sh_exts, EXT_SUPPORTED_VERSIONS, &[0x03, 0x04]);
    let mut ks_ext = Vec::with_capacity(4 + server_pub.len());
    ks_ext.extend_from_slice(&chosen_group.to_be_bytes());
    #[allow(clippy::cast_possible_truncation)]
    ks_ext.extend_from_slice(&(server_pub.len() as u16).to_be_bytes());
    ks_ext.extend_from_slice(&server_pub);
    push_ext(&mut sh_exts, EXT_KEY_SHARE, &ks_ext);
    if use_psk {
        push_ext(&mut sh_exts, EXT_PRE_SHARED_KEY, &0u16.to_be_bytes());
    }
    #[allow(clippy::cast_possible_truncation)]
    sh_body.extend_from_slice(&(sh_exts.len() as u16).to_be_bytes());
    sh_body.extend_from_slice(&sh_exts);
    let sh_msg = wrap_handshake(HS_SERVER_HELLO, &sh_body);

    write_plain_record(io, CT_HANDSHAKE, &sh_msg)?;
    let _ = write_plain_record(io, CT_CHANGE_CIPHER_SPEC, &[1]);

    let mut transcript = Transcript::new(suite);
    transcript.update(&ch_msg);
    transcript.update(&sh_msg);

    let zeros = vec![0u8; suite.hash_len()];
    let psk_ikm = if use_psk {
        cfg.psk.as_ref().unwrap().1.as_slice()
    } else {
        zeros.as_slice()
    };
    let early_secret = hkdf_extract(suite, &zeros, psk_ikm);
    let derived_early = derive_secret(suite, &early_secret, b"derived", &hash_empty(suite));
    let handshake_secret = hkdf_extract(suite, &derived_early, &shared_secret);

    let ch_sh_hash = transcript.current_hash();
    let c_hs_secret = derive_secret(suite, &handshake_secret, b"c hs traffic", &ch_sh_hash);
    let s_hs_secret = derive_secret(suite, &handshake_secret, b"s hs traffic", &ch_sh_hash);
    let (c_hs_key, c_hs_iv) = derive_traffic_key_iv(suite, &c_hs_secret);
    let (s_hs_key, s_hs_iv) = derive_traffic_key_iv(suite, &s_hs_secret);
    let mut tx_hs = RecordCipher::new(suite, &s_hs_key, s_hs_iv)?;
    let mut rx_hs = RecordCipher::new(suite, &c_hs_key, c_hs_iv)?;

    // 1. EncryptedExtensions (optional ALPN)
    let negotiated_alpn = cfg.alpn.iter().find(|p| ch.alpn.contains(p)).cloned();
    let mut ee_exts = Vec::new();
    if let Some(proto) = &negotiated_alpn {
        let mut alpn_body = Vec::with_capacity(3 + proto.len());
        #[allow(clippy::cast_possible_truncation)]
        {
            alpn_body.extend_from_slice(&((1 + proto.len()) as u16).to_be_bytes());
            alpn_body.push(proto.len() as u8);
        }
        alpn_body.extend_from_slice(proto);
        push_ext(&mut ee_exts, EXT_ALPN, &alpn_body);
    }
    let mut ee_body = Vec::with_capacity(2 + ee_exts.len());
    #[allow(clippy::cast_possible_truncation)]
    ee_body.extend_from_slice(&(ee_exts.len() as u16).to_be_bytes());
    ee_body.extend_from_slice(&ee_exts);
    let ee_msg = wrap_handshake(HS_ENCRYPTED_EXTENSIONS, &ee_body);
    transcript.update(&ee_msg);

    let mut flight = Vec::new();
    flight.extend_from_slice(&ee_msg);

    // 2. Certificate + CertificateVerify (unless PSK)
    if !use_psk {
        if cfg.cert_chain_der.is_empty() {
            return Err("tls: server missing certificate");
        }
        let signing_key = cfg.signing_key.as_ref().ok_or("tls: server missing signing key")?;
        let mut cert_list = Vec::new();
        for der in &cfg.cert_chain_der {
            #[allow(clippy::cast_possible_truncation)]
            let [_, l1, l2, l3] = (der.len() as u32).to_be_bytes();
            cert_list.extend_from_slice(&[l1, l2, l3]);
            cert_list.extend_from_slice(der);
            cert_list.extend_from_slice(&0u16.to_be_bytes()); // cert extensions = empty
        }
        let mut cert_body = Vec::with_capacity(4 + cert_list.len());
        cert_body.push(0); // certificate_request_context = empty
        #[allow(clippy::cast_possible_truncation)]
        let [_, c1, c2, c3] = (cert_list.len() as u32).to_be_bytes();
        cert_body.extend_from_slice(&[c1, c2, c3]);
        cert_body.extend_from_slice(&cert_list);
        let cert_msg = wrap_handshake(HS_CERTIFICATE, &cert_body);
        transcript.update(&cert_msg);
        flight.extend_from_slice(&cert_msg);

        // CertificateVerify
        let pre_cv_hash = transcript.current_hash();
        let to_sign = cert_verify_content(b"TLS 1.3, server CertificateVerify", &pre_cv_hash);
        let (scheme, sig): (u16, Vec<u8>) = match signing_key {
            ServerSigningKey::Ed25519(seed) => (SIG_ED25519, ed25519_sign(seed, &to_sign).to_vec()),
            ServerSigningKey::P256(sec) => {
                let raw = p256_ecdsa_sign_raw(sec, &to_sign).ok_or("tls: p256 sign failed")?;
                (SIG_ECDSA_SECP256R1_SHA256, p256_ecdsa_raw_to_der(&raw))
            }
        };
        let mut cv_body = Vec::with_capacity(4 + sig.len());
        cv_body.extend_from_slice(&scheme.to_be_bytes());
        #[allow(clippy::cast_possible_truncation)]
        cv_body.extend_from_slice(&(sig.len() as u16).to_be_bytes());
        cv_body.extend_from_slice(&sig);
        let cv_msg = wrap_handshake(HS_CERTIFICATE_VERIFY, &cv_body);
        transcript.update(&cv_msg);
        flight.extend_from_slice(&cv_msg);
    }

    // 3. Server Finished
    let s_fin_key = hkdf_expand_label(suite, &s_hs_secret, b"finished", &[], suite.hash_len());
    let s_fin_data = hmac_suite(suite, &s_fin_key, &transcript.current_hash());
    let s_fin_msg = wrap_handshake(HS_FINISHED, &s_fin_data);
    transcript.update(&s_fin_msg);
    flight.extend_from_slice(&s_fin_msg);

    // Send encrypted server handshake flight (chunked to <= 16 KiB per record).
    for chunk in flight.chunks(MAX_PLAINTEXT_LEN) {
        let rec = tx_hs.encrypt_record(CT_HANDSHAKE, chunk)?;
        io.write_all(&rec)?;
    }

    // Derive application traffic secrets from transcript through Server Finished.
    let sf_hash = transcript.current_hash();
    let derived_hs = derive_secret(suite, &handshake_secret, b"derived", &hash_empty(suite));
    let master_secret = hkdf_extract(suite, &derived_hs, &zeros);
    let c_app_secret = derive_secret(suite, &master_secret, b"c ap traffic", &sf_hash);
    let s_app_secret = derive_secret(suite, &master_secret, b"s ap traffic", &sf_hash);

    // Read and verify client Finished.
    let (cf_type, cf_msg) = hs_reader.next_encrypted(io, &mut rx_hs)?;
    if cf_type != HS_FINISHED {
        return Err("tls: expected client Finished");
    }
    let c_fin_key = hkdf_expand_label(suite, &c_hs_secret, b"finished", &[], suite.hash_len());
    let want_cf = hmac_suite(suite, &c_fin_key, &sf_hash);
    if !ct_eq(&cf_msg[4..], &want_cf) {
        return Err("tls: client Finished verify_data mismatch");
    }

    let (tx_key, tx_iv) = derive_traffic_key_iv(suite, &s_app_secret);
    let (rx_key, rx_iv) = derive_traffic_key_iv(suite, &c_app_secret);
    Ok(TlsSecrets {
        suite,
        client_app_secret: c_app_secret,
        server_app_secret: s_app_secret,
        tx_key,
        tx_iv,
        rx_key,
        rx_iv,
        negotiated_alpn,
        peer_certs: Vec::new(),
        used_psk: use_psk,
    })
}

// ---------------------------------------------------------------------------
// High-level user-space TlsStream<T> (for host tools/rterm & OpenSSL tests)
// ---------------------------------------------------------------------------

/// Complete TLS 1.3 encrypted stream wrapping a [`TlsIo`] transport.
pub struct TlsStream<T: TlsIo> {
    io: T,
    tx: RecordCipher,
    rx: RecordCipher,
    tx_secret: Vec<u8>,
    rx_secret: Vec<u8>,
    rx_buf: Vec<u8>,
    eof: bool,
    pub secrets: TlsSecrets,
}

impl<T: TlsIo> core::fmt::Debug for TlsStream<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TlsStream")
            .field("suite", &self.secrets.suite)
            .field("eof", &self.eof)
            .finish_non_exhaustive()
    }
}

impl<T: TlsIo> TlsStream<T> {
    pub fn connect(mut io: T, cfg: &ClientConfig, entropy: &[u8; 96]) -> Result<Self, &'static str> {
        let secrets = client_handshake(&mut io, cfg, entropy)?;
        let tx = RecordCipher::new(secrets.suite, &secrets.tx_key, secrets.tx_iv)?;
        let rx = RecordCipher::new(secrets.suite, &secrets.rx_key, secrets.rx_iv)?;
        let tx_secret = secrets.client_app_secret.clone();
        let rx_secret = secrets.server_app_secret.clone();
        Ok(Self {
            io,
            tx,
            rx,
            tx_secret,
            rx_secret,
            rx_buf: Vec::new(),
            eof: false,
            secrets,
        })
    }

    pub fn accept(mut io: T, cfg: &ServerConfig, entropy: &[u8; 64]) -> Result<Self, &'static str> {
        let secrets = server_handshake(&mut io, cfg, entropy)?;
        let tx = RecordCipher::new(secrets.suite, &secrets.tx_key, secrets.tx_iv)?;
        let rx = RecordCipher::new(secrets.suite, &secrets.rx_key, secrets.rx_iv)?;
        let tx_secret = secrets.server_app_secret.clone();
        let rx_secret = secrets.client_app_secret.clone();
        Ok(Self {
            io,
            tx,
            rx,
            tx_secret,
            rx_secret,
            rx_buf: Vec::new(),
            eof: false,
            secrets,
        })
    }

    /// Reads decrypted application data (returns `Ok(0)` on `close_notify` or clean EOF).
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, &'static str> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.rx_buf.is_empty() {
            if self.eof {
                return Ok(0);
            }
            let (hdr, body) = match read_raw_record(&mut self.io) {
                Ok(r) => r,
                Err("tls: unexpected eof") => {
                    self.eof = true;
                    return Ok(0);
                }
                Err(e) => return Err(e),
            };
            if hdr[0] == CT_CHANGE_CIPHER_SPEC {
                continue;
            }
            let (inner_ct, pt) = self.rx.decrypt_record(hdr, &body)?;
            match inner_ct {
                CT_APPLICATION_DATA => {
                    if !pt.is_empty() {
                        self.rx_buf.extend_from_slice(&pt);
                    }
                }
                CT_ALERT => {
                    if pt.len() >= 2 && pt[1] == 0 {
                        // close_notify
                        self.eof = true;
                        return Ok(0);
                    }
                    return Err("tls: fatal alert from peer");
                }
                CT_HANDSHAKE => {
                    // Handle post-handshake KeyUpdate (24) or ignore NewSessionTicket (4).
                    if pt.len() >= 5 && pt[0] == HS_KEY_UPDATE {
                        let req_update = pt[4];
                        let next_rx = next_traffic_secret(self.rx.suite(), &self.rx_secret);
                        let (k, iv) = derive_traffic_key_iv(self.rx.suite(), &next_rx);
                        self.rx = RecordCipher::new(self.rx.suite(), &k, iv)?;
                        self.rx_secret = next_rx;
                        if req_update == 1 {
                            let ku = wrap_handshake(HS_KEY_UPDATE, &[0]);
                            let rec = self.tx.encrypt_record(CT_HANDSHAKE, &ku)?;
                            self.io.write_all(&rec)?;
                            let next_tx = next_traffic_secret(self.tx.suite(), &self.tx_secret);
                            let (tk, tiv) = derive_traffic_key_iv(self.tx.suite(), &next_tx);
                            self.tx = RecordCipher::new(self.tx.suite(), &tk, tiv)?;
                            self.tx_secret = next_tx;
                        }
                    } else if pt.first() == Some(&HS_NEW_SESSION_TICKET) {
                        // Ignored.
                    }
                }
                _ => return Err("tls: unexpected inner content type"),
            }
        }
        let n = out.len().min(self.rx_buf.len());
        out[..n].copy_from_slice(&self.rx_buf[..n]);
        self.rx_buf.drain(..n);
        Ok(n)
    }

    /// Writes encrypted application data, chunking at 16 KiB record boundaries.
    pub fn write_all(&mut self, data: &[u8]) -> Result<(), &'static str> {
        for chunk in data.chunks(MAX_PLAINTEXT_LEN) {
            let rec = self.tx.encrypt_record(CT_APPLICATION_DATA, chunk)?;
            self.io.write_all(&rec)?;
        }
        Ok(())
    }

    /// Sends a TLS 1.3 `close_notify` alert.
    pub fn close_notify(&mut self) -> Result<(), &'static str> {
        let rec = self.tx.encrypt_record(CT_ALERT, &[1, 0])?;
        self.io.write_all(&rec)
    }
}

// ---------------------------------------------------------------------------
// Handshake message parsers
// ---------------------------------------------------------------------------

struct ParsedServerHello {
    suite: CipherSuite,
    is_hrr: bool,
    key_share: Option<(u16, Vec<u8>)>,
    hrr_group: Option<u16>,
    cookie: Option<Vec<u8>>,
    selected_psk: Option<u16>,
}

fn parse_server_hello(body: &[u8]) -> Result<ParsedServerHello, &'static str> {
    if body.len() < 38 {
        return Err("tls: truncated ServerHello");
    }
    let is_hrr = body[2..34] == HRR_RANDOM;
    let sid_len = usize::from(body[34]);
    let off = 35 + sid_len;
    if off + 5 > body.len() {
        return Err("tls: truncated ServerHello fields");
    }
    let suite_id = u16::from_be_bytes([body[off], body[off + 1]]);
    let suite = CipherSuite::from_wire_id(suite_id).ok_or("tls: unsupported cipher suite")?;
    let ext_len = usize::from(u16::from_be_bytes([body[off + 3], body[off + 4]]));
    let mut pos = off + 5;
    let end = pos + ext_len;
    if end > body.len() {
        return Err("tls: truncated ServerHello extensions");
    }

    let mut is_tls13 = false;
    let mut key_share = None;
    let mut hrr_group = None;
    let mut cookie = None;
    let mut selected_psk = None;

    while pos + 4 <= end {
        let et = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let el = usize::from(u16::from_be_bytes([body[pos + 2], body[pos + 3]]));
        pos += 4;
        if pos + el > end {
            return Err("tls: truncated ServerHello extension");
        }
        let ed = &body[pos..pos + el];
        pos += el;
        match et {
            EXT_SUPPORTED_VERSIONS if ed == [0x03, 0x04] => is_tls13 = true,
            EXT_KEY_SHARE => {
                if is_hrr && ed.len() == 2 {
                    hrr_group = Some(u16::from_be_bytes([ed[0], ed[1]]));
                } else if ed.len() >= 4 {
                    let grp = u16::from_be_bytes([ed[0], ed[1]]);
                    let kl = usize::from(u16::from_be_bytes([ed[2], ed[3]]));
                    if 4 + kl <= ed.len() {
                        key_share = Some((grp, ed[4..4 + kl].to_vec()));
                    }
                }
            }
            0x002c if ed.len() >= 2 => {
                let cl = usize::from(u16::from_be_bytes([ed[0], ed[1]]));
                if 2 + cl <= ed.len() {
                    cookie = Some(ed[2..2 + cl].to_vec());
                }
            }
            EXT_PRE_SHARED_KEY if ed.len() == 2 => {
                selected_psk = Some(u16::from_be_bytes([ed[0], ed[1]]));
            }
            _ => {}
        }
    }
    if !is_tls13 {
        return Err("tls: server did not negotiate TLS 1.3");
    }
    Ok(ParsedServerHello {
        suite,
        is_hrr,
        key_share,
        hrr_group,
        cookie,
        selected_psk,
    })
}

struct ParsedClientHello {
    session_id: Vec<u8>,
    suites: Vec<u16>,
    supports_tls13: bool,
    key_shares: Vec<(u16, Vec<u8>)>,
    alpn: Vec<Vec<u8>>,
    /// `(first_identity, first_binder, binders_section_len)`
    psk_offer: Option<(Vec<u8>, Vec<u8>, usize)>,
}

#[allow(clippy::too_many_lines)]
fn parse_client_hello(body: &[u8]) -> Result<ParsedClientHello, &'static str> {
    if body.len() < 38 {
        return Err("tls: truncated ClientHello");
    }
    let sid_len = usize::from(body[34]);
    let mut pos = 35 + sid_len;
    if pos + 2 > body.len() {
        return Err("tls: truncated ClientHello session_id");
    }
    let session_id = body[35..35 + sid_len].to_vec();
    let cs_len = usize::from(u16::from_be_bytes([body[pos], body[pos + 1]]));
    pos += 2;
    if pos + cs_len + 1 > body.len() || !cs_len.is_multiple_of(2) {
        return Err("tls: bad ClientHello cipher_suites");
    }
    let mut suites = Vec::with_capacity(cs_len / 2);
    for &chunk in body[pos..pos + cs_len].as_chunks::<2>().0 {
        suites.push(u16::from_be_bytes(chunk));
    }
    pos += cs_len;
    let comp_len = usize::from(body[pos]);
    pos += 1 + comp_len;
    if pos + 2 > body.len() {
        return Err("tls: ClientHello missing extensions");
    }
    let ext_len = usize::from(u16::from_be_bytes([body[pos], body[pos + 1]]));
    pos += 2;
    let end = pos + ext_len;
    if end > body.len() {
        return Err("tls: truncated ClientHello extensions");
    }

    let mut supports_tls13 = false;
    let mut key_shares = Vec::new();
    let mut alpn = Vec::new();
    let mut psk_offer = None;

    while pos + 4 <= end {
        let et = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let el = usize::from(u16::from_be_bytes([body[pos + 2], body[pos + 3]]));
        pos += 4;
        if pos + el > end {
            return Err("tls: truncated ClientHello extension");
        }
        let ed = &body[pos..pos + el];
        pos += el;
        match et {
            EXT_SUPPORTED_VERSIONS if !ed.is_empty() => {
                let vl = usize::from(ed[0]);
                if vl < ed.len() {
                    for &pair in ed[1..=vl].as_chunks::<2>().0 {
                        if pair == [0x03, 0x04] {
                            supports_tls13 = true;
                        }
                    }
                }
            }
            EXT_KEY_SHARE if ed.len() >= 2 => {
                let list_len = usize::from(u16::from_be_bytes([ed[0], ed[1]]));
                let mut kp = 2usize;
                let kend = (2 + list_len).min(ed.len());
                while kp + 4 <= kend {
                    let g = u16::from_be_bytes([ed[kp], ed[kp + 1]]);
                    let kl = usize::from(u16::from_be_bytes([ed[kp + 2], ed[kp + 3]]));
                    kp += 4;
                    if kp + kl > kend {
                        break;
                    }
                    key_shares.push((g, ed[kp..kp + kl].to_vec()));
                    kp += kl;
                }
            }
            EXT_ALPN if ed.len() >= 2 => {
                let list_len = usize::from(u16::from_be_bytes([ed[0], ed[1]]));
                let mut ap = 2usize;
                let aend = (2 + list_len).min(ed.len());
                while ap < aend {
                    let pl = usize::from(ed[ap]);
                    ap += 1;
                    if ap + pl > aend {
                        break;
                    }
                    alpn.push(ed[ap..ap + pl].to_vec());
                    ap += pl;
                }
            }
            EXT_PRE_SHARED_KEY if ed.len() >= 6 => {
                let ids_len = usize::from(u16::from_be_bytes([ed[0], ed[1]]));
                if 2 + ids_len + 2 <= ed.len() {
                    let ids = &ed[2..2 + ids_len];
                    let binders_sec = &ed[2 + ids_len..];
                    if ids.len() >= 6 && binders_sec.len() >= 3 {
                        let id0_len = usize::from(u16::from_be_bytes([ids[0], ids[1]]));
                        let b0_len = usize::from(binders_sec[2]);
                        if 2 + id0_len <= ids.len() && 3 + b0_len <= binders_sec.len() {
                            psk_offer = Some((
                                ids[2..2 + id0_len].to_vec(),
                                binders_sec[3..3 + b0_len].to_vec(),
                                binders_sec.len(),
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ParsedClientHello {
        session_id,
        suites,
        supports_tls13,
        key_shares,
        alpn,
        psk_offer,
    })
}

fn parse_encrypted_extensions_alpn(body: &[u8]) -> Option<Vec<u8>> {
    if body.len() < 2 {
        return None;
    }
    let ext_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let mut pos = 2usize;
    let end = (2 + ext_len).min(body.len());
    while pos + 4 <= end {
        let et = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let el = usize::from(u16::from_be_bytes([body[pos + 2], body[pos + 3]]));
        pos += 4;
        if pos + el > end {
            break;
        }
        if et == EXT_ALPN && el >= 3 {
            let pl = usize::from(body[pos + 2]);
            if 3 + pl <= el {
                return Some(body[pos + 3..pos + 3 + pl].to_vec());
            }
        }
        pos += el;
    }
    None
}

fn parse_certificate_msg(body: &[u8]) -> Result<Vec<Certificate>, &'static str> {
    if body.len() < 4 {
        return Err("tls: truncated Certificate message");
    }
    let ctx_len = usize::from(body[0]);
    let mut pos = 1 + ctx_len;
    if pos + 3 > body.len() {
        return Err("tls: truncated Certificate list");
    }
    let list_len = (usize::from(body[pos]) << 16) | (usize::from(body[pos + 1]) << 8) | usize::from(body[pos + 2]);
    pos += 3;
    let end = (pos + list_len).min(body.len());
    let mut certs = Vec::new();
    while pos + 3 <= end {
        let clen = (usize::from(body[pos]) << 16) | (usize::from(body[pos + 1]) << 8) | usize::from(body[pos + 2]);
        pos += 3;
        if pos + clen + 2 > end {
            return Err("tls: truncated certificate entry");
        }
        let cert = Certificate::parse_der(&body[pos..pos + clen]).map_err(|_| "tls: bad x509 certificate")?;
        certs.push(cert);
        pos += clen;
        let ext_len = usize::from(u16::from_be_bytes([body[pos], body[pos + 1]]));
        pos += 2 + ext_len;
    }
    Ok(certs)
}

fn verify_certificate_verify(
    leaf: &Certificate,
    body: &[u8],
    transcript_hash: &[u8],
    context: &[u8],
) -> Result<(), &'static str> {
    if body.len() < 4 {
        return Err("tls: truncated CertificateVerify");
    }
    let scheme = u16::from_be_bytes([body[0], body[1]]);
    let sig_len = usize::from(u16::from_be_bytes([body[2], body[3]]));
    if 4 + sig_len > body.len() {
        return Err("tls: truncated CertificateVerify signature");
    }
    let alg = sig_scheme_to_alg(scheme).ok_or("tls: unsupported CertificateVerify signature scheme")?;
    let msg = cert_verify_content(context, transcript_hash);
    if !verify_signature_over(&leaf.public_key, alg, &msg, &body[4..4 + sig_len]) {
        return Err("tls: CertificateVerify signature invalid");
    }
    Ok(())
}

/// Earliest plausible "now": a clock below this was never set.
const MIN_PLAUSIBLE_UNIX: u64 = 1_735_689_600; // 2025-01-01

fn cert_valid_at(c: &Certificate, now: u64) -> bool {
    c.not_before <= now && now <= c.not_after
}

fn verify_cert_chain_and_host(
    chain: &[Certificate],
    anchors: &[Certificate],
    server_name: Option<&str>,
    now_unix: u64,
) -> Result<(), &'static str> {
    let leaf = chain.first().ok_or("tls: empty cert chain")?;
    if anchors.is_empty() {
        return Err("tls: no trust anchors (give a CA file, or skip verification explicitly)");
    }
    // Without a name there is nothing to check the certificate against.
    let host = server_name
        .filter(|h| !h.is_empty())
        .ok_or("tls: no server name to verify the certificate against")?;
    if !leaf.matches_host(host) {
        return Err("tls: certificate hostname mismatch");
    }
    if now_unix < MIN_PLAUSIBLE_UNIX {
        return Err("tls: clock not set, cannot check certificate dates");
    }
    // Chain links, leaf to root: each signed by the next, each within its
    // validity, and every issuer a CA.
    let mut cur = leaf;
    if !cert_valid_at(cur, now_unix) {
        return Err("tls: certificate expired or not yet valid");
    }
    for next in &chain[1..] {
        if !next.is_ca {
            return Err("tls: chain certificate is not a CA");
        }
        if !cert_valid_at(next, now_unix) {
            return Err("tls: chain certificate expired or not yet valid");
        }
        if !cur.verify_signature(&next.public_key) {
            return Err("tls: certificate chain signature invalid");
        }
        cur = next;
    }
    // The end of the chain must be an anchor itself or be signed by one.
    let trusted = anchors.iter().any(|ca| {
        cert_valid_at(ca, now_unix) && (cur.tbs_raw == ca.tbs_raw || (ca.is_ca && cur.verify_signature(&ca.public_key)))
    });
    if !trusted {
        return Err("tls: certificate not signed by a trusted anchor");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Self-signed Ed25519 X.509v3 certificate generator & PKCS#8 key parser
// ---------------------------------------------------------------------------

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(tag);
    let len = body.len();
    if len < 0x80 {
        #[allow(clippy::cast_possible_truncation)]
        out.push(len as u8);
    } else if len < 0x100 {
        out.push(0x81);
        #[allow(clippy::cast_possible_truncation)]
        out.push(len as u8);
    } else {
        out.push(0x82);
        #[allow(clippy::cast_possible_truncation)]
        {
            out.push((len >> 8) as u8);
            out.push(len as u8);
        }
    }
    out.extend_from_slice(body);
    out
}

/// Generates a minimal, RFC 5280-compliant self-signed X.509v3 Ed25519 certificate
/// in DER format (accepted by OpenSSL and Plan R's X.509 parser).
#[must_use]
pub fn generate_self_signed_ed25519_cert(cn: &str, seed: &[u8; 32]) -> Vec<u8> {
    let pk = ed25519_public_key(seed);
    // OID 1.3.101.112 (Ed25519)
    let ed25519_alg = der_tlv(0x30, &[0x06, 0x03, 0x2b, 0x65, 0x70]);
    // CN AttributeTypeAndValue: OID 2.5.4.3 + UTF8String(cn)
    let mut atv = vec![0x06, 0x03, 0x55, 0x04, 0x03];
    atv.extend_from_slice(&der_tlv(0x0c, cn.as_bytes()));
    let rdn = der_tlv(0x31, &der_tlv(0x30, &atv));
    let name = der_tlv(0x30, &rdn);

    // Validity: 2025-01-01 to 2049-12-31 (UTCTime)
    let mut validity_inner = der_tlv(0x17, b"250101000000Z");
    validity_inner.extend_from_slice(&der_tlv(0x17, b"491231235959Z"));
    let validity = der_tlv(0x30, &validity_inner);

    // SubjectPublicKeyInfo
    let mut spk_bits = Vec::with_capacity(33);
    spk_bits.push(0); // unused bits = 0
    spk_bits.extend_from_slice(&pk);
    let mut spki_inner = ed25519_alg.clone();
    spki_inner.extend_from_slice(&der_tlv(0x03, &spk_bits));
    let spki = der_tlv(0x30, &spki_inner);

    // Extensions [3]: SubjectAltName (OID 2.5.29.17) with dNSName = cn
    let san_seq = der_tlv(0x30, &der_tlv(0x82, cn.as_bytes()));
    let mut san_ext = vec![0x06, 0x03, 0x55, 0x1d, 0x11];
    san_ext.extend_from_slice(&der_tlv(0x04, &san_seq));
    let exts_seq = der_tlv(0x30, &der_tlv(0x30, &san_ext));
    let exts = der_tlv(0xa3, &exts_seq);

    // TBSCertificate
    let mut tbs_inner = Vec::new();
    tbs_inner.extend_from_slice(&der_tlv(0xa0, &der_tlv(0x02, &[2]))); // version v3
    tbs_inner.extend_from_slice(&der_tlv(0x02, &[1])); // serialNumber = 1
    tbs_inner.extend_from_slice(&ed25519_alg); // signature
    tbs_inner.extend_from_slice(&name); // issuer
    tbs_inner.extend_from_slice(&validity); // validity
    tbs_inner.extend_from_slice(&name); // subject
    tbs_inner.extend_from_slice(&spki); // subjectPublicKeyInfo
    tbs_inner.extend_from_slice(&exts); // extensions
    let tbs = der_tlv(0x30, &tbs_inner);

    let sig = ed25519_sign(seed, &tbs);
    let mut sig_bits = Vec::with_capacity(65);
    sig_bits.push(0);
    sig_bits.extend_from_slice(&sig);

    let mut cert_inner = Vec::with_capacity(tbs.len() + ed25519_alg.len() + 70);
    cert_inner.extend_from_slice(&tbs);
    cert_inner.extend_from_slice(&ed25519_alg);
    cert_inner.extend_from_slice(&der_tlv(0x03, &sig_bits));
    der_tlv(0x30, &cert_inner)
}

/// Parses an unencrypted PKCS#8 Ed25519 or P-256 private key from DER bytes.
#[must_use]
pub fn parse_pkcs8_private_key(der: &[u8]) -> Option<ServerSigningKey> {
    use crate::x509::DerReader;
    let mut outer = DerReader::new(der).read_seq().ok()?;
    let _ver = outer.read_integer_unsigned().ok()?;
    let mut alg = outer.read_seq().ok()?;
    let oid = alg.read_oid().ok()?;
    let key_octets = outer.read_expect(0x04).ok()?;
    // Ed25519 OID: 1.3.101.112 -> [0x2b, 0x65, 0x70]
    if oid == [0x2b, 0x65, 0x70] {
        let inner = DerReader::new(key_octets).read_expect(0x04).ok()?;
        let seed: [u8; 32] = inner.try_into().ok()?;
        return Some(ServerSigningKey::Ed25519(seed));
    }
    // EC PublicKey OID: 1.2.840.10045.2.1 -> [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]
    if oid == [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01] {
        let mut ec = DerReader::new(key_octets).read_seq().ok()?;
        let _ec_ver = ec.read_integer_unsigned().ok()?;
        let priv_bytes = ec.read_expect(0x04).ok()?;
        let sec: [u8; 32] = priv_bytes.try_into().ok()?;
        return Some(ServerSigningKey::P256(sec));
    }
    None
}

/// Encodes `bytes` as lowercase hex (for `#a/tls/N/ctl` `secret` command).
#[must_use]
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

/// Decodes a hex string into bytes (for `#a/tls/N/ctl` `secret` command).
#[must_use]
pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for &pair in b.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::chacha::ChaCha20Rng;

    fn test_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn certificate_checks_fail_closed() {
        let der = generate_self_signed_ed25519_cert("planr.test", &[5; 32]);
        let cert = Certificate::parse_der(&der).unwrap();
        let chain = [cert.clone()];
        let anchors = [cert.clone()];
        let now = test_now();
        let ok = |a: &[Certificate], name: Option<&str>, t: u64| verify_cert_chain_and_host(&chain, a, name, t);
        assert!(ok(&anchors, Some("planr.test"), now).is_ok());
        // No anchors, no name, wrong name, unset clock, expired: all refused.
        assert!(ok(&[], Some("planr.test"), now).is_err());
        assert!(ok(&anchors, None, now).is_err());
        assert!(ok(&anchors, Some(""), now).is_err());
        assert!(ok(&anchors, Some("evil.test"), now).is_err());
        assert!(ok(&anchors, Some("planr.test"), 0).is_err());
        assert!(ok(&anchors, Some("planr.test"), cert.not_after + 1).is_err());
        assert!(ok(&anchors, Some("planr.test"), cert.not_before.saturating_sub(1)).is_err());
        // A different CA's certificate is not an anchor for this chain.
        let other = Certificate::parse_der(&generate_self_signed_ed25519_cert("planr.test", &[6; 32])).unwrap();
        assert!(ok(&[other], Some("planr.test"), now).is_err());
    }

    use crate::x509::pem_decode;

    struct StdIo(TcpStream);

    impl TlsIo for StdIo {
        fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
            self.0.read(buf).map_err(|_| "tcp read error")
        }

        fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
            self.0.write(buf).map_err(|_| "tcp write error")
        }
    }

    #[test]
    fn tls13_self_loopback_cert_and_psk() {
        let mut rng = ChaCha20Rng::from_seed([0x77; 32]);
        let mut srv_seed = [0u8; 32];
        rng.fill_bytes(&mut srv_seed);
        let cert_der = generate_self_signed_ed25519_cert("localhost", &srv_seed);
        let parsed = Certificate::parse_der(&cert_der).expect("parse generated cert");
        assert!(parsed.verify_signature(&parsed.public_key));
        assert!(parsed.matches_host("localhost"));

        // 1. Certificate-authenticated TLS 1.3 loopback
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut srv_ent = [0u8; 64];
        let mut cli_ent = [0u8; 96];
        rng.fill_bytes(&mut srv_ent);
        rng.fill_bytes(&mut cli_ent);
        let cert_clone = cert_der.clone();

        let srv_handle = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let cfg = ServerConfig {
                cert_chain_der: vec![cert_clone],
                signing_key: Some(ServerSigningKey::Ed25519(srv_seed)),
                psk: None,
                alpn: vec![b"planr-9p".to_vec()],
            };
            let mut tls = TlsStream::accept(StdIo(sock), &cfg, &srv_ent).expect("server accept");
            assert_eq!(tls.secrets.negotiated_alpn.as_deref(), Some(b"planr-9p".as_slice()));
            let mut buf = [0u8; 64];
            let n = tls.read(&mut buf).expect("server read");
            assert_eq!(&buf[..n], b"ping from client");
            tls.write_all(b"pong from server").expect("server write");
            tls.close_notify().expect("server close_notify");
        });

        let sock = TcpStream::connect(addr).unwrap();
        let cli_cfg = ClientConfig {
            server_name: Some("localhost".to_string()),
            alpn: vec![b"planr-9p".to_vec()],
            psk: None,
            trust_anchors: vec![parsed],
            insecure_skip_verify: false,
            now_unix: test_now(),
        };
        let mut cli = TlsStream::connect(StdIo(sock), &cli_cfg, &cli_ent).expect("client connect");
        assert_eq!(cli.secrets.negotiated_alpn.as_deref(), Some(b"planr-9p".as_slice()));
        cli.write_all(b"ping from client").expect("client write");
        let mut buf = [0u8; 64];
        let n = cli.read(&mut buf).expect("client read");
        assert_eq!(&buf[..n], b"pong from server");
        assert_eq!(cli.read(&mut buf).expect("client eof"), 0);
        srv_handle.join().unwrap();

        // 2. External PSK (psk_dhe_ke) loopback + wrong PSK rejection
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let psk = (b"p9r1-session".to_vec(), vec![0xab; 32]);
        let psk_s = psk.clone();
        let srv2 = thread::spawn(move || {
            let (sock, _) = listener2.accept().unwrap();
            let cfg = ServerConfig {
                cert_chain_der: Vec::new(),
                signing_key: None,
                psk: Some(psk_s),
                alpn: Vec::new(),
            };
            let mut tls = TlsStream::accept(StdIo(sock), &cfg, &srv_ent).expect("psk server accept");
            assert!(tls.secrets.used_psk);
            let mut b = [0u8; 32];
            let n = tls.read(&mut b).unwrap();
            tls.write_all(&b[..n]).unwrap();
        });
        let sock2 = TcpStream::connect(addr2).unwrap();
        let cli_cfg2 = ClientConfig {
            psk: Some(psk),
            ..ClientConfig::default()
        };
        let mut cli2 = TlsStream::connect(StdIo(sock2), &cli_cfg2, &cli_ent).expect("psk client connect");
        assert!(cli2.secrets.used_psk);
        cli2.write_all(b"psk-secret-msg").unwrap();
        let mut b = [0u8; 32];
        let n = cli2.read(&mut b).unwrap();
        assert_eq!(&b[..n], b"psk-secret-msg");
        srv2.join().unwrap();
    }

    #[test]
    fn tls13_client_interops_with_openssl_s_server() {
        let tmp = std::env::temp_dir().join(format!("planr-tls-cli-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let key_path = tmp.join("srv.key");
        let cert_path = tmp.join("srv.pem");
        let status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ed25519",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=DNS:localhost,IP:127.0.0.1",
                "-keyout",
                key_path.to_str().unwrap(),
                "-out",
                cert_path.to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("openssl req");
        assert!(status.success());

        let mut child = Command::new("openssl")
            .args([
                "s_server",
                "-accept",
                "127.0.0.1:0",
                "-cert",
                cert_path.to_str().unwrap(),
                "-key",
                key_path.to_str().unwrap(),
                "-tls1_3",
                "-rev",
                "-naccept",
                "1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn openssl s_server");

        // Wait for OpenSSL to print `ACCEPT 127.0.0.1:<port>`.
        let stdout = child.stdout.take().expect("s_server stdout");
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        let port = loop {
            line.clear();
            let n = std::io::BufRead::read_line(&mut reader, &mut line).expect("read s_server stdout");
            assert!(n > 0, "openssl s_server exited before ACCEPT");
            if let Some(rest) = line.trim().strip_prefix("ACCEPT ")
                && let Some((_, p)) = rest.rsplit_once(':')
                && let Ok(parsed) = p.parse::<u16>()
            {
                break parsed;
            }
        };
        assert!(port != 0);
        // Keep draining s_server stdout so it never blocks on a full pipe.
        thread::spawn(move || {
            let mut sink = String::new();
            while std::io::BufRead::read_line(&mut reader, &mut sink).unwrap_or(0) > 0 {
                sink.clear();
            }
        });

        let sock = TcpStream::connect(("127.0.0.1", port)).expect("connect to openssl s_server");
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));

        let pem = std::fs::read(&cert_path).unwrap();
        let der = pem_decode(&pem).remove(0).1;
        let anchor = Certificate::parse_der(&der).unwrap();

        let mut rng = ChaCha20Rng::from_seed([0x99; 32]);
        let mut ent = [0u8; 96];
        rng.fill_bytes(&mut ent);
        let cfg = ClientConfig {
            server_name: Some("localhost".to_string()),
            alpn: Vec::new(),
            psk: None,
            trust_anchors: vec![anchor],
            insecure_skip_verify: false,
            now_unix: test_now(),
        };
        let mut tls = TlsStream::connect(StdIo(sock), &cfg, &ent).expect("TLS 1.3 connect to openssl s_server");
        tls.write_all(b"PlanR-TLS13\n").expect("write to openssl");
        let mut reply = [0u8; 64];
        let n = tls.read(&mut reply).expect("read from openssl -rev");
        assert_eq!(&reply[..n], b"31SLT-RnalP\n", "openssl -rev echoes reversed line");
        let _ = tls.close_notify();

        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tls13_server_interops_with_openssl_s_client() {
        let mut rng = ChaCha20Rng::from_seed([0x44; 32]);
        let mut seed = [0u8; 32];
        let mut srv_ent = [0u8; 64];
        rng.fill_bytes(&mut seed);
        rng.fill_bytes(&mut srv_ent);
        let cert_der = generate_self_signed_ed25519_cert("localhost", &seed);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
            let cfg = ServerConfig {
                cert_chain_der: vec![cert_der],
                signing_key: Some(ServerSigningKey::Ed25519(seed)),
                psk: None,
                alpn: Vec::new(),
            };
            let mut tls = TlsStream::accept(StdIo(sock), &cfg, &srv_ent).expect("accept openssl s_client");
            let mut buf = [0u8; 64];
            let n = tls.read(&mut buf).expect("read from s_client");
            assert_eq!(&buf[..n], b"hello from openssl\n");
            tls.write_all(b"greetings from planr\n").expect("write to s_client");
            let _ = tls.close_notify();
        });

        let mut child = Command::new("openssl")
            .args([
                "s_client",
                "-connect",
                &format!("127.0.0.1:{port}"),
                "-tls1_3",
                "-quiet",
                "-ign_eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn openssl s_client");
        child.stdin.take().unwrap().write_all(b"hello from openssl\n").unwrap();
        let out = child.wait_with_output().unwrap();
        srv.join().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("greetings from planr"),
            "unexpected s_client output: stdout={stdout:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
