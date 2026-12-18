//! PEM decoding, strict ASN.1 DER parsing, and X.509v3 certificate parsing & verification.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::curve25519::ed25519_verify;
use crate::p256::{p256_ecdsa_verify_der, p256_ecdsa_verify_sha384_der};
use crate::rsa::RsaPublicKey;

/// Errors returned while parsing PEM, DER, or X.509 certificates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X509Error {
    Truncated,
    BadTag,
    BadLength,
    BadInteger,
    BadBitString,
    BadTime,
    UnsupportedAlgorithm,
    BadKey,
    TrailingBytes,
}

impl fmt::Display for X509Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Truncated => "truncated DER/X.509 input",
            Self::BadTag => "unexpected ASN.1 DER tag",
            Self::BadLength => "invalid ASN.1 DER length",
            Self::BadInteger => "invalid ASN.1 INTEGER",
            Self::BadBitString => "invalid ASN.1 BIT STRING",
            Self::BadTime => "invalid X.509 time",
            Self::UnsupportedAlgorithm => "unsupported X.509 algorithm",
            Self::BadKey => "invalid X.509 public key",
            Self::TrailingBytes => "unexpected trailing DER bytes",
        })
    }
}

/// Decodes all PEM blocks (`-----BEGIN LABEL-----` ... `-----END LABEL-----`) in `input`.
#[must_use]
pub fn pem_decode(input: &[u8]) -> Vec<(String, Vec<u8>)> {
    let Ok(text) = core::str::from_utf8(input) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cur_label: Option<String> = None;
    let mut b64 = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ")
            && let Some(label) = rest.strip_suffix("-----")
        {
            cur_label = Some(String::from(label));
            b64.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix("-----END ")
            && let Some(label) = rest.strip_suffix("-----")
        {
            if cur_label.as_deref() == Some(label)
                && let Some(der) = base64_decode(&b64)
            {
                out.push((String::from(label), der));
            }
            cur_label = None;
            b64.clear();
            continue;
        }
        if cur_label.is_some() {
            b64.extend_from_slice(line.as_bytes());
        }
    }
    out
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes standard Base64 (ignoring ASCII whitespace).
#[must_use]
pub fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let pad = usize::from(chunk[2] == b'=') + usize::from(chunk[3] == b'=');
        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        let v2 = if pad >= 2 { 0 } else { b64_val(chunk[2])? };
        let v3 = if pad >= 1 { 0 } else { b64_val(chunk[3])? };
        let bits = (u32::from(v0) << 18) | (u32::from(v1) << 12) | (u32::from(v2) << 6) | u32::from(v3);
        out.push(((bits >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((bits >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((bits & 0xff) as u8);
        }
    }
    Some(out)
}

/// Strict ASN.1 DER cursor.
#[derive(Debug, Clone, Copy)]
pub struct DerReader<'a> {
    buf: &'a [u8],
}

impl<'a> DerReader<'a> {
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[must_use]
    pub fn peek_tag(&self) -> Option<u8> {
        self.buf.first().copied()
    }

    /// Reads one `(tag, full_tlv_bytes, value_bytes)` element.
    pub fn read_tlv(&mut self) -> Result<(u8, &'a [u8], &'a [u8]), X509Error> {
        if self.buf.len() < 2 {
            return Err(X509Error::Truncated);
        }
        let tag = self.buf[0];
        let l0 = self.buf[1];
        let (hdr_len, val_len) = if l0 < 0x80 {
            (2usize, usize::from(l0))
        } else {
            let n = usize::from(l0 & 0x7f);
            if n == 0 || n > 4 || self.buf.len() < 2 + n {
                return Err(X509Error::BadLength);
            }
            // Reject non-minimal DER lengths.
            if self.buf[2] == 0 {
                return Err(X509Error::BadLength);
            }
            let mut len = 0usize;
            for &b in &self.buf[2..2 + n] {
                len = (len << 8) | usize::from(b);
            }
            if len < 0x80 {
                return Err(X509Error::BadLength);
            }
            (2 + n, len)
        };
        let end = hdr_len.checked_add(val_len).ok_or(X509Error::BadLength)?;
        if end > self.buf.len() {
            return Err(X509Error::Truncated);
        }
        let full = &self.buf[..end];
        let val = &self.buf[hdr_len..end];
        self.buf = &self.buf[end..];
        Ok((tag, full, val))
    }

    pub fn read_expect(&mut self, tag: u8) -> Result<&'a [u8], X509Error> {
        let (t, _, v) = self.read_tlv()?;
        if t != tag {
            return Err(X509Error::BadTag);
        }
        Ok(v)
    }

    pub fn read_seq(&mut self) -> Result<DerReader<'a>, X509Error> {
        Ok(DerReader::new(self.read_expect(0x30)?))
    }

    pub fn read_oid(&mut self) -> Result<&'a [u8], X509Error> {
        self.read_expect(0x06)
    }

    pub fn read_integer_unsigned(&mut self) -> Result<&'a [u8], X509Error> {
        let v = self.read_expect(0x02)?;
        if v.is_empty() || (v[0] & 0x80) != 0 {
            return Err(X509Error::BadInteger);
        }
        if v.len() > 1 && v[0] == 0x00 {
            if v[1] & 0x80 == 0 {
                return Err(X509Error::BadInteger);
            }
            Ok(&v[1..])
        } else {
            Ok(v)
        }
    }

    pub fn read_bit_string(&mut self) -> Result<&'a [u8], X509Error> {
        let v = self.read_expect(0x03)?;
        if v.is_empty() || v[0] != 0 {
            return Err(X509Error::BadBitString);
        }
        Ok(&v[1..])
    }
}

// Well-known DER-encoded OIDs (value bytes without 0x06/len).
const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
const OID_SAN: &[u8] = &[0x55, 0x1d, 0x11];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];

const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_SHA256_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const OID_SHA384_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const OID_RSASSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_ECDSA_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];

const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const OID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];

/// Supported X.509 signature algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureAlg {
    Ed25519,
    EcdsaP256Sha256,
    EcdsaP256Sha384,
    RsaPkcs1Sha256,
    RsaPkcs1Sha384,
    RsaPssSha256,
    RsaPssSha384,
}

/// Supported X.509 subject public key types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicKey {
    Ed25519([u8; 32]),
    P256([u8; 65]),
    Rsa(RsaPublicKey),
}

/// Subject Alternative Name entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SanEntry {
    Dns(String),
    Ip4([u8; 4]),
    Ip6([u8; 16]),
}

/// Parsed X.509v3 certificate.
#[derive(Debug, Clone)]
pub struct Certificate {
    pub tbs_raw: Vec<u8>,
    pub sig_alg: SignatureAlg,
    pub signature: Vec<u8>,
    pub issuer_cn: Option<String>,
    pub subject_cn: Option<String>,
    pub not_before: u64,
    pub not_after: u64,
    pub public_key: PublicKey,
    pub san: Vec<SanEntry>,
    pub is_ca: bool,
}

impl Certificate {
    /// Parses a DER-encoded X.509 certificate.
    pub fn parse_der(der: &[u8]) -> Result<Self, X509Error> {
        let mut outer = DerReader::new(der);
        let mut cert_seq = outer.read_seq()?;
        if !outer.is_empty() {
            return Err(X509Error::TrailingBytes);
        }

        let (tbs_tag, tbs_full, tbs_val) = cert_seq.read_tlv()?;
        if tbs_tag != 0x30 {
            return Err(X509Error::BadTag);
        }
        let sig_alg = parse_sig_alg(&mut cert_seq)?;
        let signature = cert_seq.read_bit_string()?.to_vec();

        let mut tbs = DerReader::new(tbs_val);
        // Optional [0] EXPLICIT version.
        if tbs.peek_tag() == Some(0xa0) {
            let _ = tbs.read_tlv()?;
        }
        // Serial number (may be negative in legacy certs, so accept any INTEGER).
        let _serial = tbs.read_expect(0x02)?;
        // Signature algorithm inside TBS.
        let _tbs_alg = parse_sig_alg(&mut tbs)?;
        let issuer_cn = parse_name_cn(&mut tbs)?;
        let (not_before, not_after) = parse_validity(&mut tbs)?;
        let subject_cn = parse_name_cn(&mut tbs)?;
        let public_key = parse_spki(&mut tbs)?;

        let mut san = Vec::new();
        let mut is_ca = false;
        while !tbs.is_empty() {
            let (tag, _, val) = tbs.read_tlv()?;
            if tag == 0xa3 {
                // [3] EXPLICIT Extensions ::= SEQUENCE OF Extension
                let mut ext_wrap = DerReader::new(val);
                let mut exts = ext_wrap.read_seq()?;
                while !exts.is_empty() {
                    let mut ext = exts.read_seq()?;
                    let oid = ext.read_oid()?;
                    if ext.peek_tag() == Some(0x01) {
                        let _critical = ext.read_tlv()?;
                    }
                    let ext_val = ext.read_expect(0x04)?;
                    if oid == OID_SAN {
                        parse_san(ext_val, &mut san)?;
                    } else if oid == OID_BASIC_CONSTRAINTS {
                        let mut bc = DerReader::new(ext_val).read_seq()?;
                        if bc.peek_tag() == Some(0x01) {
                            let b = bc.read_expect(0x01)?;
                            is_ca = b == [0xff];
                        }
                    }
                }
            }
        }

        Ok(Self {
            tbs_raw: tbs_full.to_vec(),
            sig_alg,
            signature,
            issuer_cn,
            subject_cn,
            not_before,
            not_after,
            public_key,
            san,
            is_ca,
        })
    }

    /// Verifies this certificate's signature against `issuer_key`.
    #[must_use]
    pub fn verify_signature(&self, issuer_key: &PublicKey) -> bool {
        verify_signature_over(issuer_key, self.sig_alg, &self.tbs_raw, &self.signature)
    }

    /// Checks whether `host` matches any DNS SAN (or CN if no DNS SANs exist),
    /// supporting single-label RFC 6125 wildcards (`*.example.com`).
    #[must_use]
    pub fn matches_host(&self, host: &str) -> bool {
        let mut has_dns_san = false;
        for entry in &self.san {
            if let SanEntry::Dns(pat) = entry {
                has_dns_san = true;
                if dns_matches(pat, host) {
                    return true;
                }
            }
        }
        if !has_dns_san && let Some(cn) = &self.subject_cn {
            return dns_matches(cn, host);
        }
        false
    }
}

/// Verifies a signature over arbitrary `message` using a parsed X.509 [`PublicKey`].
#[must_use]
pub fn verify_signature_over(key: &PublicKey, alg: SignatureAlg, msg: &[u8], sig: &[u8]) -> bool {
    match (key, alg) {
        (PublicKey::Ed25519(pk), SignatureAlg::Ed25519) => {
            let Ok(s): Result<[u8; 64], _> = sig.try_into() else {
                return false;
            };
            ed25519_verify(pk, msg, &s)
        }
        (PublicKey::P256(pk), SignatureAlg::EcdsaP256Sha256) => p256_ecdsa_verify_der(pk, msg, sig),
        (PublicKey::P256(pk), SignatureAlg::EcdsaP256Sha384) => p256_ecdsa_verify_sha384_der(pk, msg, sig),
        (PublicKey::Rsa(rsa), SignatureAlg::RsaPkcs1Sha256) => rsa.verify_pkcs1v15_sha256(msg, sig),
        (PublicKey::Rsa(rsa), SignatureAlg::RsaPkcs1Sha384) => rsa.verify_pkcs1v15_sha384(msg, sig),
        (PublicKey::Rsa(rsa), SignatureAlg::RsaPssSha256) => rsa.verify_pss_sha256(msg, sig),
        (PublicKey::Rsa(rsa), SignatureAlg::RsaPssSha384) => rsa.verify_pss_sha384(msg, sig),
        _ => false,
    }
}

fn dns_matches(pattern: &str, host: &str) -> bool {
    if pattern.eq_ignore_ascii_case(host) {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix("*.")
        && let Some((label, rest)) = host.split_once('.')
    {
        return !label.is_empty() && rest.eq_ignore_ascii_case(suffix);
    }
    false
}

fn parse_sig_alg(r: &mut DerReader<'_>) -> Result<SignatureAlg, X509Error> {
    let mut seq = r.read_seq()?;
    let oid = seq.read_oid()?;
    match oid {
        OID_ED25519 => Ok(SignatureAlg::Ed25519),
        OID_ECDSA_SHA256 => Ok(SignatureAlg::EcdsaP256Sha256),
        OID_ECDSA_SHA384 => Ok(SignatureAlg::EcdsaP256Sha384),
        OID_SHA256_RSA => Ok(SignatureAlg::RsaPkcs1Sha256),
        OID_SHA384_RSA => Ok(SignatureAlg::RsaPkcs1Sha384),
        OID_RSASSA_PSS => {
            // Inspect optional RSASSA-PSS-params [0] hashAlgorithm OID (defaults to SHA-256 here if specified).
            let mut alg = SignatureAlg::RsaPssSha256;
            if !seq.is_empty() {
                let mut params = seq.read_seq()?;
                if params.peek_tag() == Some(0xa0) {
                    let (_, _, h_wrap) = params.read_tlv()?;
                    let mut h_seq = DerReader::new(h_wrap).read_seq()?;
                    let h_oid = h_seq.read_oid()?;
                    if h_oid == OID_SHA256 {
                        alg = SignatureAlg::RsaPssSha256;
                    } else if h_oid == OID_SHA384 {
                        alg = SignatureAlg::RsaPssSha384;
                    } else {
                        return Err(X509Error::UnsupportedAlgorithm);
                    }
                }
            }
            Ok(alg)
        }
        _ => Err(X509Error::UnsupportedAlgorithm),
    }
}

fn parse_spki(r: &mut DerReader<'_>) -> Result<PublicKey, X509Error> {
    let mut spki = r.read_seq()?;
    let mut alg = spki.read_seq()?;
    let oid = alg.read_oid()?;
    let bits = spki.read_bit_string()?;

    match oid {
        OID_ED25519 => {
            let pk: [u8; 32] = bits.try_into().map_err(|_| X509Error::BadKey)?;
            Ok(PublicKey::Ed25519(pk))
        }
        OID_EC_PUBLIC_KEY => {
            let curve_oid = alg.read_oid()?;
            if curve_oid != OID_PRIME256V1 {
                return Err(X509Error::UnsupportedAlgorithm);
            }
            let pk: [u8; 65] = bits.try_into().map_err(|_| X509Error::BadKey)?;
            Ok(PublicKey::P256(pk))
        }
        OID_RSA_ENCRYPTION => {
            let mut key_seq = DerReader::new(bits).read_seq()?;
            let n = key_seq.read_integer_unsigned()?;
            let e = key_seq.read_integer_unsigned()?;
            let rsa = RsaPublicKey::from_be_bytes(n, e).ok_or(X509Error::BadKey)?;
            Ok(PublicKey::Rsa(rsa))
        }
        _ => Err(X509Error::UnsupportedAlgorithm),
    }
}

fn parse_name_cn(r: &mut DerReader<'_>) -> Result<Option<String>, X509Error> {
    let mut seq = r.read_seq()?;
    let mut cn = None;
    while !seq.is_empty() {
        let set_bytes = seq.read_expect(0x31)?;
        let mut set = DerReader::new(set_bytes);
        while !set.is_empty() {
            let mut atv = set.read_seq()?;
            let oid = atv.read_oid()?;
            let (_, _, val) = atv.read_tlv()?;
            if oid == OID_CN
                && let Ok(s) = core::str::from_utf8(val)
            {
                cn = Some(String::from(s));
            }
        }
    }
    Ok(cn)
}

fn parse_san(ext_val: &[u8], out: &mut Vec<SanEntry>) -> Result<(), X509Error> {
    let mut seq = DerReader::new(ext_val).read_seq()?;
    while !seq.is_empty() {
        let (tag, _, val) = seq.read_tlv()?;
        match tag {
            0x82 => {
                if let Ok(s) = core::str::from_utf8(val) {
                    out.push(SanEntry::Dns(String::from(s)));
                }
            }
            0x87 if val.len() == 4 => {
                out.push(SanEntry::Ip4(val.try_into().expect("4")));
            }
            0x87 if val.len() == 16 => {
                out.push(SanEntry::Ip6(val.try_into().expect("16")));
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_validity(r: &mut DerReader<'_>) -> Result<(u64, u64), X509Error> {
    let mut seq = r.read_seq()?;
    let nb = parse_time(&mut seq)?;
    let na = parse_time(&mut seq)?;
    Ok((nb, na))
}

fn parse_time(r: &mut DerReader<'_>) -> Result<u64, X509Error> {
    let (tag, _, val) = r.read_tlv()?;
    let s = core::str::from_utf8(val).map_err(|_| X509Error::BadTime)?;
    let bytes = s.as_bytes();
    let d2 = |off: usize| -> Result<u64, X509Error> {
        let a = bytes.get(off).copied().ok_or(X509Error::BadTime)?;
        let b = bytes.get(off + 1).copied().ok_or(X509Error::BadTime)?;
        if !a.is_ascii_digit() || !b.is_ascii_digit() {
            return Err(X509Error::BadTime);
        }
        Ok(u64::from(a - b'0') * 10 + u64::from(b - b'0'))
    };
    let (year, off) = match tag {
        0x17 if bytes.len() == 13 && bytes[12] == b'Z' => {
            let yy = d2(0)?;
            let y = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            (y, 2usize)
        }
        0x18 if bytes.len() == 15 && bytes[14] == b'Z' => (d2(0)? * 100 + d2(2)?, 4usize),
        _ => return Err(X509Error::BadTime),
    };
    let mon = d2(off)?;
    let day = d2(off + 2)?;
    let hour = d2(off + 4)?;
    let min = d2(off + 6)?;
    let sec = d2(off + 8)?;
    if !(1..=12).contains(&mon) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return Err(X509Error::BadTime);
    }
    Ok(civil_to_unix(year, mon, day, hour, min, sec))
}

fn is_leap(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

fn civil_to_unix(year: u64, mon: u64, day: u64, hour: u64, min: u64, sec: u64) -> u64 {
    const MDAYS: [u64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if year < 1970 {
        return 0;
    }
    let mut days = 0u64;
    for y in 1970..year {
        days += if is_leap(y) { 366 } else { 365 };
    }
    for m in 1..mon {
        let idx = usize::try_from(m - 1).unwrap_or(0);
        days += MDAYS[idx];
        if m == 2 && is_leap(year) {
            days += 1;
        }
    }
    days += day - 1;
    days * 86_400 + hour * 3600 + min * 60 + sec
}
