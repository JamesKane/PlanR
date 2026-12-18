//! `lib/sec`: Plan R's pure-Rust `#![no_std]` cryptography library (ADR 0001, ADR 0004).
//!
//! Provides constant-time primitives (SHA-2, SHA-3, BLAKE2/3, HMAC, HKDF,
//! PBKDF2, algebraic constant-time AES-128/256-GCM, `ChaCha20-Poly1305`,
//! and `ChaCha20Rng`). Every primitive is differentially tested on the host
//! against system OpenSSL and official NIST/RFC/Wycheproof vectors.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod aes;
pub mod blake;
pub mod chacha;
pub mod ct;
pub mod gcm;
pub mod hmac;
pub mod sha2;
pub mod sha3;

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use crate::aes::{Aes128, Aes256};
    use crate::blake::{Blake2b, Blake2s, Blake3, blake2b_512, blake2s_256, blake3};
    use crate::chacha::{ChaCha20Poly1305, ChaCha20Rng, chacha20_xor};
    use crate::ct::{Secret, ct_cswap, ct_eq, ct_select_u8, zeroize};
    use crate::gcm::{Aes128Gcm, Aes256Gcm};
    use crate::hmac::{
        hkdf_expand_sha256, hkdf_expand_sha384, hkdf_extract_sha256, hkdf_extract_sha384, hmac_sha256, hmac_sha384,
        hmac_sha512, pbkdf2_hmac_sha256,
    };
    use crate::sha2::{Sha256, Sha384, Sha512, sha256, sha384, sha512};
    use crate::sha3::{sha3_256, sha3_512};

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(s.len().is_multiple_of(2));
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn openssl_stdout(args: &[&str], stdin_bytes: &[u8]) -> Vec<u8> {
        let mut child = Command::new("openssl")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("openssl must be installed (ADR 0004)");
        if let Some(mut sin) = child.stdin.take() {
            sin.write_all(stdin_bytes).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn openssl_dgst(alg: &str, data: &[u8]) -> Vec<u8> {
        openssl_stdout(&["dgst", alg, "-binary"], data)
    }

    #[test]
    fn ct_helpers_work() {
        assert!(ct_eq(b"hello", b"hello"));
        assert!(!ct_eq(b"hello", b"hellp"));
        assert!(!ct_eq(b"hello", b"hell"));
        assert_eq!(ct_select_u8(1, 0xaa, 0x55), 0xaa);
        assert_eq!(ct_select_u8(0, 0xaa, 0x55), 0x55);
        let mut a = *b"1234";
        let mut b = *b"abcd";
        ct_cswap(0, &mut a, &mut b);
        assert_eq!(&a, b"1234");
        ct_cswap(1, &mut a, &mut b);
        assert_eq!(&a, b"abcd");
        assert_eq!(&b, b"1234");
        zeroize(&mut a);
        assert_eq!(a, [0u8; 4]);
        let sec = Secret::new([0x42; 16]);
        assert_eq!(format!("{sec:?}"), "Secret<16>([REDACTED])");
    }

    #[test]
    fn hashes_match_openssl_oracle_across_boundary_lengths() {
        let mut rng = ChaCha20Rng::from_seed([0x5a; 32]);
        for len in [
            0usize, 1, 15, 16, 55, 56, 63, 64, 65, 111, 112, 127, 128, 129, 136, 137, 1024, 3000,
        ] {
            let mut data = vec![0u8; len];
            rng.fill_bytes(&mut data);

            assert_eq!(sha256(&data).as_slice(), openssl_dgst("-sha256", &data).as_slice());
            assert_eq!(sha384(&data).as_slice(), openssl_dgst("-sha384", &data).as_slice());
            assert_eq!(sha512(&data).as_slice(), openssl_dgst("-sha512", &data).as_slice());
            assert_eq!(sha3_256(&data).as_slice(), openssl_dgst("-sha3-256", &data).as_slice());
            assert_eq!(sha3_512(&data).as_slice(), openssl_dgst("-sha3-512", &data).as_slice());
            assert_eq!(
                blake2b_512(&data).as_slice(),
                openssl_dgst("-blake2b512", &data).as_slice()
            );
            assert_eq!(
                blake2s_256(&data).as_slice(),
                openssl_dgst("-blake2s256", &data).as_slice()
            );

            // Incremental streaming check (odd chunk sizes).
            let mut s256 = Sha256::new();
            let mut s384 = Sha384::new();
            let mut s512 = Sha512::new();
            for chunk in data.chunks(17) {
                s256.update(chunk);
                s384.update(chunk);
                s512.update(chunk);
            }
            assert_eq!(s256.finalize(), sha256(&data));
            assert_eq!(s384.finalize(), sha384(&data));
            assert_eq!(s512.finalize(), sha512(&data));
        }
    }

    #[test]
    fn blake2_keyed_and_blake3_official_vectors() {
        // RFC 7693 Appendix A: BLAKE2b-512("abc")
        assert_eq!(
            hex(&blake2b_512(b"abc")),
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        );
        // Keyed BLAKE2b & BLAKE2s non-zero sanity & streaming equivalence.
        let mut kb = Blake2b::new(32, b"secret-key");
        kb.update(b"hello ");
        kb.update(b"world");
        let mut out_b = [0u8; 32];
        kb.finalize_into(&mut out_b);
        let mut kb2 = Blake2b::new(32, b"secret-key");
        kb2.update(b"hello world");
        let mut out_b2 = [0u8; 32];
        kb2.finalize_into(&mut out_b2);
        assert_eq!(out_b, out_b2);

        let mut ks = Blake2s::new(16, b"k");
        ks.update(b"payload");
        let mut out_s = [0u8; 16];
        ks.finalize_into(&mut out_s);
        assert_ne!(out_s, [0u8; 16]);

        // Official BLAKE3 test vectors (input[i] = (i % 251) as u8):
        let make_input = |n: usize| -> Vec<u8> { (0..n).map(|i| u8::try_from(i % 251).unwrap()).collect() };
        assert_eq!(
            hex(&blake3(&make_input(0))),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            hex(&blake3(&make_input(1))),
            "2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213"
        );
        assert_eq!(
            hex(&blake3(&make_input(64))),
            "4eed7141ea4a5cd4b788606bd23f46e212af9cacebacdc7d1f4c6dc7f2511b98"
        );
        assert_eq!(
            hex(&blake3(&make_input(1024))),
            "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7"
        );
        assert_eq!(
            hex(&blake3(&make_input(1025))),
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444"
        );
        assert_eq!(
            hex(&blake3(&make_input(2048))),
            "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a"
        );
        // Keyed BLAKE3 vector (key = "whats the Elvish word for friend", input = 0..1025)
        let mut kh = Blake3::new_keyed(b"whats the Elvish word for friend");
        kh.update(&make_input(1025));
        assert_eq!(
            hex(&kh.finalize()),
            "357dc55de0c7e382c900fd6e320acc04146be01db6a8ce7210b7189bd664ea69"
        );
        // Derive-key vector (context = "BLAKE3 2019-12-27 16:29:52 test vectors context", input = 0..1025)
        let mut dh = Blake3::new_derive_key("BLAKE3 2019-12-27 16:29:52 test vectors context");
        dh.update(&make_input(1025));
        assert_eq!(
            hex(&dh.finalize()),
            "effaa245f065fbf82ac186839a249707c3bddf6d3fdda22d1b95a3c970379bcb"
        );
    }

    #[test]
    fn hmac_hkdf_pbkdf2_match_rfc_and_openssl() {
        // Differential HMAC against OpenSSL.
        let key = b"super-secret-hmac-key-for-planr";
        let msg = b"the quick brown fox jumps over the lazy dog";
        for (alg, ours) in [
            ("SHA256", hmac_sha256(key, msg).to_vec()),
            ("SHA384", hmac_sha384(key, msg).to_vec()),
            ("SHA512", hmac_sha512(key, msg).to_vec()),
        ] {
            let out = openssl_stdout(
                &[
                    "mac",
                    "-digest",
                    alg,
                    "-macopt",
                    &format!("hexkey:{}", hex(key)),
                    "HMAC",
                ],
                msg,
            );
            let want = unhex(&String::from_utf8(out).unwrap());
            assert_eq!(ours, want, "HMAC-{alg} mismatch vs OpenSSL");
        }

        // RFC 5869 Test Case 1 (HKDF-SHA256).
        let ikm = [0x0bu8; 22];
        let salt = unhex("000102030405060708090a0b0c");
        let info = unhex("f0f1f2f3f4f5f6f7f8f9");
        let prk = hkdf_extract_sha256(&salt, &ikm);
        assert_eq!(
            hex(&prk),
            "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"
        );
        let mut okm = [0u8; 42];
        assert!(hkdf_expand_sha256(&prk, &info, &mut okm));
        assert_eq!(
            hex(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );

        // HKDF-SHA384 against OpenSSL `openssl kdf HKDF`.
        let prk384 = hkdf_extract_sha384(&salt, &ikm);
        let mut okm384 = [0u8; 64];
        assert!(hkdf_expand_sha384(&prk384, &info, &mut okm384));
        let ossl_hkdf = openssl_stdout(
            &[
                "kdf",
                "-keylen",
                "64",
                "-kdfopt",
                "digest:SHA384",
                "-kdfopt",
                &format!("hexkey:{}", hex(&ikm)),
                "-kdfopt",
                &format!("hexsalt:{}", hex(&salt)),
                "-kdfopt",
                &format!("hexinfo:{}", hex(&info)),
                "HKDF",
            ],
            &[],
        );
        let ossl_hkdf_bytes = unhex(&String::from_utf8(ossl_hkdf).unwrap().replace(':', ""));
        assert_eq!(okm384.as_slice(), ossl_hkdf_bytes.as_slice());

        // PBKDF2-HMAC-SHA256 against OpenSSL `openssl kdf PBKDF2`.
        let mut dk = [0u8; 40];
        pbkdf2_hmac_sha256(b"password", b"salt", 4096, &mut dk);
        let ossl_pbkdf = openssl_stdout(
            &[
                "kdf",
                "-keylen",
                "40",
                "-kdfopt",
                "digest:SHA256",
                "-kdfopt",
                "pass:password",
                "-kdfopt",
                "salt:salt",
                "-kdfopt",
                "iter:4096",
                "PBKDF2",
            ],
            &[],
        );
        let ossl_pbkdf_bytes = unhex(&String::from_utf8(ossl_pbkdf).unwrap().replace(':', ""));
        assert_eq!(dk.as_slice(), ossl_pbkdf_bytes.as_slice());
    }

    #[test]
    fn aes_blocks_match_openssl_and_gcm_matches_nist_vectors() {
        // Differential AES-128 & AES-256 ECB against OpenSSL.
        let mut rng = ChaCha20Rng::from_seed([0x19; 32]);
        for _ in 0..8 {
            let mut k128 = [0u8; 16];
            let mut k256 = [0u8; 32];
            let mut blk = [0u8; 16];
            rng.fill_bytes(&mut k128);
            rng.fill_bytes(&mut k256);
            rng.fill_bytes(&mut blk);

            let mut c128 = blk;
            Aes128::new(&k128).encrypt_block(&mut c128);
            let want128 = openssl_stdout(&["enc", "-aes-128-ecb", "-nopad", "-K", &hex(&k128)], &blk);
            assert_eq!(c128.as_slice(), want128.as_slice());

            let mut c256 = blk;
            Aes256::new(&k256).encrypt_block(&mut c256);
            let want256 = openssl_stdout(&["enc", "-aes-256-ecb", "-nopad", "-K", &hex(&k256)], &blk);
            assert_eq!(c256.as_slice(), want256.as_slice());
        }

        // NIST SP 800-38D AES-128-GCM Test Case 4 (with AAD).
        let key: [u8; 16] = unhex("feffe9928665731c6d6a8f9467308308").try_into().unwrap();
        let iv: [u8; 12] = unhex("cafebabefacedbaddecaf888").try_into().unwrap();
        let aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let pt = unhex(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
        );
        let want_ct = unhex(
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091",
        );
        let want_tag = unhex("5bc94fbc3221a5db94fae95ae7121a47");

        let gcm128 = Aes128Gcm::new(&key);
        let mut buf = pt.clone();
        let tag = gcm128.encrypt_in_place(&iv, &aad, &mut buf);
        assert_eq!(buf, want_ct);
        assert_eq!(tag.as_slice(), want_tag.as_slice());
        // Tamper detection on AAD, ciphertext, and tag.
        let mut bad_tag = tag;
        bad_tag[0] ^= 1;
        assert!(!gcm128.decrypt_in_place(&iv, &aad, &mut buf, &bad_tag));
        assert!(!gcm128.decrypt_in_place(&iv, b"wrong-aad", &mut buf, &tag));
        buf[0] ^= 0x80;
        assert!(!gcm128.decrypt_in_place(&iv, &aad, &mut buf, &tag));
        buf[0] ^= 0x80;
        assert!(gcm128.decrypt_in_place(&iv, &aad, &mut buf, &tag));
        assert_eq!(buf, pt);

        // NIST SP 800-38D AES-256-GCM Test Case 16.
        let key256: [u8; 32] = unhex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308")
            .try_into()
            .unwrap();
        let want_ct256 = unhex(
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662",
        );
        let want_tag256 = unhex("76fc6ece0f4e1768cddf8853bb2d551b");
        let gcm256 = Aes256Gcm::new(&key256);
        let mut buf256 = pt.clone();
        let tag256 = gcm256.encrypt_in_place(&iv, &aad, &mut buf256);
        assert_eq!(buf256, want_ct256);
        assert_eq!(tag256.as_slice(), want_tag256.as_slice());
        assert!(gcm256.decrypt_in_place(&iv, &aad, &mut buf256, &tag256));
        assert_eq!(buf256, pt);
    }

    #[test]
    fn chacha20_poly1305_matches_rfc8439_and_openssl() {
        // RFC 8439 §2.8.2 AEAD test vector.
        let key: [u8; 32] = unhex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
            .try_into()
            .unwrap();
        let nonce: [u8; 12] = unhex("070000004041424344454647").try_into().unwrap();
        let aad = unhex("50515253c0c1c2c3c4c5c6c7");
        let pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let want_ct = unhex(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3ff4def08e4b7a9de576d26586cec64b6116",
        );
        let want_tag = unhex("1ae10b594f09e26a7e902ecbd0600691");

        let cipher = ChaCha20Poly1305::new(&key);
        let mut buf = pt.to_vec();
        let tag = cipher.encrypt_in_place(&nonce, &aad, &mut buf);
        assert_eq!(buf, want_ct);
        assert_eq!(tag.as_slice(), want_tag.as_slice());

        // Differential ChaCha20 raw stream check vs OpenSSL (IV = 4-byte LE counter || 12-byte nonce).
        let mut iv16 = [0u8; 16];
        iv16[0..4].copy_from_slice(&1u32.to_le_bytes());
        iv16[4..16].copy_from_slice(&nonce);
        let ossl_ct = openssl_stdout(&["enc", "-chacha20", "-K", &hex(&key), "-iv", &hex(&iv16)], pt);
        let mut raw = pt.to_vec();
        chacha20_xor(&key, 1, &nonce, &mut raw);
        assert_eq!(raw, ossl_ct);

        // Tamper detection.
        let mut bad = tag;
        bad[15] ^= 1;
        assert!(!cipher.decrypt_in_place(&nonce, &aad, &mut buf, &bad));
        assert!(cipher.decrypt_in_place(&nonce, &aad, &mut buf, &tag));
        assert_eq!(buf.as_slice(), pt.as_slice());
    }
}
