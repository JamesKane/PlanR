//! RSA signature verification only (RFC 8017): RSASSA-PSS and RSASSA-PKCS1-v1_5
//! with SHA-256 and SHA-384 (for X.509 & TLS 1.3 certificate verification).

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::bigint::BigUint;
use crate::ct::ct_eq;
use crate::sha2::{Sha256, Sha384, sha256, sha384};

/// Public RSA key (`modulus n`, `public exponent e`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RsaPublicKey {
    pub n: BigUint,
    pub e: BigUint,
}

impl RsaPublicKey {
    /// Constructs a validated RSA public key (`1024..=4096` bits, odd modulus, odd `e >= 3`).
    #[must_use]
    pub fn from_be_bytes(n_be: &[u8], e_be: &[u8]) -> Option<Self> {
        let n = BigUint::from_be_bytes(n_be);
        let e = BigUint::from_be_bytes(e_be);
        let bits = n.bit_len();
        if !(1024..=4096).contains(&bits) || !n.is_odd() || !e.is_odd() || e.bit_len() < 2 || e.bit_len() > 64 {
            return None;
        }
        Some(Self { n, e })
    }

    fn k_bytes(&self) -> usize {
        self.n.bit_len().div_ceil(8)
    }

    fn rsa_vp1(&self, sig: &[u8]) -> Option<Vec<u8>> {
        let k = self.k_bytes();
        if sig.len() != k {
            return None;
        }
        let s = BigUint::from_be_bytes(sig);
        if s.cmp_val(&self.n) != Ordering::Less {
            return None;
        }
        let m = s.mod_pow(&self.e, &self.n);
        Some(m.to_be_bytes_padded(k))
    }

    /// Verifies an RSASSA-PKCS1-v1_5 SHA-256 signature.
    #[must_use]
    pub fn verify_pkcs1v15_sha256(&self, msg: &[u8], sig: &[u8]) -> bool {
        // RFC 8017 §9.2 DigestInfo prefix for SHA-256.
        const PREFIX: &[u8] = &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04,
            0x20,
        ];
        self.verify_pkcs1v15(PREFIX, &sha256(msg), sig)
    }

    /// Verifies an RSASSA-PKCS1-v1_5 SHA-384 signature.
    #[must_use]
    pub fn verify_pkcs1v15_sha384(&self, msg: &[u8], sig: &[u8]) -> bool {
        // RFC 8017 §9.2 DigestInfo prefix for SHA-384.
        const PREFIX: &[u8] = &[
            0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02, 0x05, 0x00, 0x04,
            0x30,
        ];
        self.verify_pkcs1v15(PREFIX, &sha384(msg), sig)
    }

    fn verify_pkcs1v15(&self, prefix: &[u8], digest: &[u8], sig: &[u8]) -> bool {
        let Some(em) = self.rsa_vp1(sig) else { return false };
        let t_len = prefix.len() + digest.len();
        if em.len() < t_len + 11 {
            return false;
        }
        let ps_len = em.len() - t_len - 3;
        let mut expected = Vec::with_capacity(em.len());
        expected.push(0x00);
        expected.push(0x01);
        expected.extend(core::iter::repeat_n(0xff, ps_len));
        expected.push(0x00);
        expected.extend_from_slice(prefix);
        expected.extend_from_slice(digest);
        ct_eq(&em, &expected)
    }

    /// Verifies an RSASSA-PSS signature using SHA-256 and MGF1-SHA256
    /// (`salt_len = 32`, matching TLS 1.3 `rsa_pss_rsae_sha256`).
    #[must_use]
    pub fn verify_pss_sha256(&self, msg: &[u8], sig: &[u8]) -> bool {
        self.verify_pss(PssHash::Sha256, &sha256(msg), 32, sig)
    }

    /// Verifies an RSASSA-PSS signature using SHA-384 and MGF1-SHA384
    /// (`salt_len = 48`, matching TLS 1.3 `rsa_pss_rsae_sha384`).
    #[must_use]
    pub fn verify_pss_sha384(&self, msg: &[u8], sig: &[u8]) -> bool {
        self.verify_pss(PssHash::Sha384, &sha384(msg), 48, sig)
    }

    fn verify_pss(&self, hash_alg: PssHash, m_hash: &[u8], s_len: usize, sig: &[u8]) -> bool {
        let Some(em) = self.rsa_vp1(sig) else { return false };
        let em_bits = self.n.bit_len() - 1;
        let em_len = em_bits.div_ceil(8);
        let em = if em.len() > em_len {
            if em[..em.len() - em_len].iter().any(|&b| b != 0) {
                return false;
            }
            &em[em.len() - em_len..]
        } else {
            em.as_slice()
        };

        let h_len = m_hash.len();
        if em_len < h_len + s_len + 2 || em[em_len - 1] != 0xbc {
            return false;
        }
        let db_len = em_len - h_len - 1;
        let masked_db = &em[..db_len];
        let h = &em[db_len..db_len + h_len];

        let top_unused_bits = 8 * em_len - em_bits;
        let top_mask = 0xffu8 >> top_unused_bits;
        if (masked_db[0] & !top_mask) != 0 {
            return false;
        }

        let mask = mgf1(hash_alg, h, db_len);
        let mut db = vec![0u8; db_len];
        for i in 0..db_len {
            db[i] = masked_db[i] ^ mask[i];
        }
        db[0] &= top_mask;

        let ps_len = db_len - s_len - 1;
        if db[..ps_len].iter().any(|&b| b != 0) || db[ps_len] != 0x01 {
            return false;
        }
        let salt = &db[ps_len + 1..];

        let h_prime = match hash_alg {
            PssHash::Sha256 => {
                let mut st = Sha256::new();
                st.update(&[0u8; 8]);
                st.update(m_hash);
                st.update(salt);
                st.finalize().to_vec()
            }
            PssHash::Sha384 => {
                let mut st = Sha384::new();
                st.update(&[0u8; 8]);
                st.update(m_hash);
                st.update(salt);
                st.finalize().to_vec()
            }
        };
        ct_eq(h, &h_prime)
    }
}

#[derive(Clone, Copy)]
enum PssHash {
    Sha256,
    Sha384,
}

fn mgf1(alg: PssHash, seed: &[u8], out_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(out_len);
    let mut ctr = 0u32;
    while out.len() < out_len {
        match alg {
            PssHash::Sha256 => {
                let mut h = Sha256::new();
                h.update(seed);
                h.update(&ctr.to_be_bytes());
                out.extend_from_slice(&h.finalize());
            }
            PssHash::Sha384 => {
                let mut h = Sha384::new();
                h.update(seed);
                h.update(&ctr.to_be_bytes());
                out.extend_from_slice(&h.finalize());
            }
        }
        ctr = ctr.wrapping_add(1);
    }
    out.truncate(out_len);
    out
}
