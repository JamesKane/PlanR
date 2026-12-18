//! `#a` (`devtls`): Plan R's kernel TLS 1.3 record layer (`tls(3)`).
//!
//! Exposes:
//! - `#a/tls/clone` — allocates a session and returns its `ctl` file (`"<n>\n"`).
//! - `#a/tls/<n>/ctl` — control file accepting:
//!   - `fd <fd_num> [version]` — attaches an open transport descriptor.
//!   - `version 0x0304` — selects TLS 1.3.
//!   - `secret <suite> <tx_key_hex> <tx_iv_hex> <rx_key_hex> <rx_iv_hex>` — installs
//!     application (or updated) AEAD traffic keys (`aes128gcm`, `aes256gcm`, `chacha20poly1305`).
//!   - `opened` — transitions `#a/tls/<n>/data` to encrypted TLS 1.3 record mode.
//!   - `alert <level> <desc>` — transmits an encrypted TLS 1.3 Alert record.
//! - `#a/tls/<n>/hand` — raw pass-through to the attached transport during handshake.
//! - `#a/tls/<n>/data` — encrypted TLS 1.3 application-data stream.
//! - `#a/tls/<n>/stats` — record & byte counters plus negotiated cipher suite.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};
use sec::tls::{
    CT_ALERT, CT_APPLICATION_DATA, CT_CHANGE_CIPHER_SPEC, CT_HANDSHAKE, CipherSuite, MAX_CIPHERTEXT_LEN,
    MAX_PLAINTEXT_LEN, RecordCipher, decode_hex,
};

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::error::{EBADARG, EBADCTL, EBADSPEC, EHUNGUP, EINTR, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;
use crate::port::pgrp;
use crate::port::proc;
use crate::port::qlock::QLock;

const F_ROOT: u64 = 0;
const F_TLS_DIR: u64 = 1;
const F_CLONE: u64 = 2;
const F_SESS_DIR: u64 = 3;
const F_CTL: u64 = 4;
const F_DATA: u64 = 5;
const F_HAND: u64 = 6;
const F_STATS: u64 = 7;

fn mk_qid(sess1: usize, file: u64) -> Qid {
    let ty = if matches!(file, F_ROOT | F_TLS_DIR | F_SESS_DIR) {
        QTDIR
    } else {
        QTFILE
    };
    Qid {
        path: ((sess1 as u64) << 8) | file,
        vers: 0,
        ty,
    }
}

fn decode_qid(path: u64) -> (usize, u64) {
    #[allow(clippy::cast_possible_truncation)]
    ((path >> 8) as usize, path & 0xff)
}

struct TxState {
    cipher: Option<RecordCipher>,
    records: u64,
    bytes: u64,
    close_notify_sent: bool,
}

struct RxState {
    cipher: Option<RecordCipher>,
    buf: Vec<u8>,
    eof: bool,
    records: u64,
    bytes: u64,
}

struct TlsSession {
    transport: SpinLock<Option<Arc<Chan>>>,
    opened: SpinLock<bool>,
    version: AtomicU64,
    tx: QLock<TxState>,
    rx: QLock<RxState>,
}

impl TlsSession {
    fn new() -> Self {
        Self {
            transport: SpinLock::new(None),
            opened: SpinLock::new(false),
            version: AtomicU64::new(0x0304),
            tx: QLock::new(TxState {
                cipher: None,
                records: 0,
                bytes: 0,
                close_notify_sent: false,
            }),
            rx: QLock::new(RxState {
                cipher: None,
                buf: Vec::new(),
                eof: false,
                records: 0,
                bytes: 0,
            }),
        }
    }

    fn get_transport(&self) -> Result<Arc<Chan>> {
        self.transport.lock().clone().ok_or_else(|| EHUNGUP.into())
    }
}

struct Slot {
    sess: Arc<TlsSession>,
    refs: usize,
}

static SLOTS: SpinLock<Vec<Option<Slot>>> = SpinLock::new(Vec::new());

fn alloc_slot() -> usize {
    let mut g = SLOTS.lock();
    if let Some(idx) = g.iter().position(Option::is_none) {
        g[idx] = Some(Slot {
            sess: Arc::new(TlsSession::new()),
            refs: 1,
        });
        return idx;
    }
    let idx = g.len();
    g.push(Some(Slot {
        sess: Arc::new(TlsSession::new()),
        refs: 1,
    }));
    idx
}

fn get_sess(idx: usize) -> Result<Arc<TlsSession>> {
    let g = SLOTS.lock();
    g.get(idx)
        .and_then(Option::as_ref)
        .map(|s| Arc::clone(&s.sess))
        .ok_or_else(|| ENONEXIST.into())
}

fn inc_ref(idx: usize) -> bool {
    let mut g = SLOTS.lock();
    if let Some(Some(slot)) = g.get_mut(idx) {
        slot.refs += 1;
        true
    } else {
        false
    }
}

fn send_close_notify_if_needed(sess: &Arc<TlsSession>) {
    if !*sess.opened.lock() {
        return;
    }
    let Ok(ch) = sess.get_transport() else { return };
    let Some(s) = proc::sleepable() else { return };
    let mut tx = sess.tx.lock(&s);
    if tx.close_notify_sent {
        return;
    }
    let Some(cipher) = tx.cipher.as_mut() else { return };
    if let Ok(rec) = cipher.encrypt_record(CT_ALERT, &[1, 0]) {
        let _ = chan_write_all(&ch, &rec);
        tx.records += 1;
        tx.close_notify_sent = true;
    }
}

fn dec_ref(idx: usize) {
    let dropped = {
        let mut g = SLOTS.lock();
        if let Some(Some(slot)) = g.get_mut(idx) {
            slot.refs = slot.refs.saturating_sub(1);
            if slot.refs == 0 { g[idx].take() } else { None }
        } else {
            None
        }
    };
    if let Some(slot) = dropped {
        send_close_notify_if_needed(&slot.sess);
    }
}

fn chan_read_exact(ch: &Arc<Chan>, mut buf: &mut [u8]) -> Result<bool> {
    let mut total = 0usize;
    while !buf.is_empty() {
        let n = ch.dev.read(ch, buf, 0)?;
        if n == 0 {
            if total == 0 {
                return Ok(false);
            }
            return Err(EHUNGUP.into());
        }
        total += n;
        buf = &mut buf[n..];
    }
    Ok(true)
}

fn chan_write_all(ch: &Arc<Chan>, mut buf: &[u8]) -> Result<()> {
    while !buf.is_empty() {
        let n = ch.dev.write(ch, buf, 0)?;
        if n == 0 {
            return Err(EHUNGUP.into());
        }
        buf = &buf[n..];
    }
    Ok(())
}

fn list_dir(c: &Chan) -> Result<Vec<Entry>> {
    let (sess1, file) = decode_qid(c.qid.path);
    match file {
        F_ROOT => Ok(vec![Entry::new("tls", mk_qid(0, F_TLS_DIR), 0, DMDIR | 0o555)]),
        F_TLS_DIR => {
            let mut out = vec![Entry::new("clone", mk_qid(0, F_CLONE), 0, 0o666)];
            let g = SLOTS.lock();
            for (idx, slot) in g.iter().enumerate() {
                if slot.is_some() {
                    out.push(Entry::new(
                        &format!("{idx}"),
                        mk_qid(idx + 1, F_SESS_DIR),
                        0,
                        DMDIR | 0o555,
                    ));
                }
            }
            Ok(out)
        }
        F_SESS_DIR => Ok(vec![
            Entry::new("ctl", mk_qid(sess1, F_CTL), 0, 0o666),
            Entry::new("data", mk_qid(sess1, F_DATA), 0, 0o666),
            Entry::new("hand", mk_qid(sess1, F_HAND), 0, 0o666),
            Entry::new("stats", mk_qid(sess1, F_STATS), 0, 0o444),
        ]),
        _ => Err(ENONEXIST.into()),
    }
}

fn ctl_write(sess: &Arc<TlsSession>, text: &str) -> Result<()> {
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    match words.as_slice() {
        ["fd", fd_s, rest @ ..] => {
            let fd_num: u64 = fd_s.parse().map_err(|_| EBADARG)?;
            let ch = pgrp::fgrp()?.get(fd_num)?;
            if let Some(ver_s) = rest.first()
                && let Some(v) = parse_u64_hex_or_dec(ver_s)
            {
                sess.version.store(v, Ordering::Relaxed);
            }
            *sess.transport.lock() = Some(ch);
            Ok(())
        }
        ["version", ver_s] => {
            let v = parse_u64_hex_or_dec(ver_s).ok_or(EBADCTL)?;
            if v != 0x0304 {
                return Err(EBADCTL.into());
            }
            sess.version.store(v, Ordering::Relaxed);
            Ok(())
        }
        ["secret", suite_s, tx_k_hex, tx_iv_hex, rx_k_hex, rx_iv_hex] => {
            let suite = CipherSuite::from_name(suite_s).ok_or(EBADCTL)?;
            let tx_k = decode_hex(tx_k_hex).ok_or(EBADCTL)?;
            let tx_iv_v = decode_hex(tx_iv_hex).ok_or(EBADCTL)?;
            let rx_k = decode_hex(rx_k_hex).ok_or(EBADCTL)?;
            let rx_iv_v = decode_hex(rx_iv_hex).ok_or(EBADCTL)?;
            let tx_iv: [u8; 12] = tx_iv_v.try_into().map_err(|_| EBADCTL)?;
            let rx_iv: [u8; 12] = rx_iv_v.try_into().map_err(|_| EBADCTL)?;

            let tx_cipher = RecordCipher::new(suite, &tx_k, tx_iv).map_err(|_| EBADCTL)?;
            let rx_cipher = RecordCipher::new(suite, &rx_k, rx_iv).map_err(|_| EBADCTL)?;
            let s = proc::sleepable().ok_or(EINTR)?;
            sess.tx.lock(&s).cipher = Some(tx_cipher);
            sess.rx.lock(&s).cipher = Some(rx_cipher);
            Ok(())
        }
        ["opened"] => {
            *sess.opened.lock() = true;
            Ok(())
        }
        ["alert", level_s, desc_s] => {
            let level: u8 = level_s.parse().map_err(|_| EBADCTL)?;
            let desc: u8 = desc_s.parse().map_err(|_| EBADCTL)?;
            let ch = sess.get_transport()?;
            let s = proc::sleepable().ok_or(EINTR)?;
            let mut tx = sess.tx.lock(&s);
            let Some(cipher) = tx.cipher.as_mut() else {
                return Err(EBADCTL.into());
            };
            let rec = cipher.encrypt_record(CT_ALERT, &[level, desc]).map_err(|_| EBADCTL)?;
            chan_write_all(&ch, &rec)?;
            tx.records += 1;
            if desc == 0 {
                tx.close_notify_sent = true;
            }
            Ok(())
        }
        _ => Err(EBADCTL.into()),
    }
}

fn parse_u64_hex_or_dec(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

fn read_data(sess: &Arc<TlsSession>, out: &mut [u8]) -> Result<usize> {
    if !*sess.opened.lock() {
        return Err("tls: session not opened".into());
    }
    let ch = sess.get_transport()?;
    let s = proc::sleepable().ok_or(EINTR)?;
    let mut rx = sess.rx.lock(&s);

    while rx.buf.is_empty() {
        if rx.eof {
            return Ok(0);
        }
        let mut hdr = [0u8; 5];
        if !chan_read_exact(&ch, &mut hdr)? {
            rx.eof = true;
            return Ok(0);
        }
        let len = usize::from(u16::from_be_bytes([hdr[3], hdr[4]]));
        if len > MAX_CIPHERTEXT_LEN {
            return Err("tls: record overflow".into());
        }
        let mut body = vec![0u8; len];
        if !chan_read_exact(&ch, &mut body)? {
            return Err(EHUNGUP.into());
        }
        if hdr[0] == CT_CHANGE_CIPHER_SPEC {
            continue;
        }
        let Some(cipher) = rx.cipher.as_mut() else {
            return Err("tls: missing rx cipher".into());
        };
        let (inner_ct, pt) = cipher
            .decrypt_record(hdr, &body)
            .map_err(crate::port::error::Error::from)?;
        rx.records += 1;
        match inner_ct {
            CT_APPLICATION_DATA => {
                rx.bytes += pt.len() as u64;
                if !pt.is_empty() {
                    rx.buf.extend_from_slice(&pt);
                }
            }
            CT_ALERT => {
                if pt.len() >= 2 && pt[1] == 0 {
                    // close_notify -> clean EOF
                    rx.eof = true;
                    return Ok(0);
                }
                return Err("tls: fatal alert from peer".into());
            }
            CT_HANDSHAKE => {
                // Skip post-handshake messages such as NewSessionTicket.
            }
            _ => return Err("tls: unexpected inner content type".into()),
        }
    }

    let n = out.len().min(rx.buf.len());
    out[..n].copy_from_slice(&rx.buf[..n]);
    rx.buf.drain(..n);
    Ok(n)
}

fn write_data(sess: &Arc<TlsSession>, data: &[u8]) -> Result<usize> {
    if !*sess.opened.lock() {
        return Err("tls: session not opened".into());
    }
    let ch = sess.get_transport()?;
    let s = proc::sleepable().ok_or(EINTR)?;
    let mut tx = sess.tx.lock(&s);
    for chunk in data.chunks(MAX_PLAINTEXT_LEN) {
        let rec = tx
            .cipher
            .as_mut()
            .ok_or_else(|| crate::port::error::Error::from("tls: missing tx cipher"))?
            .encrypt_record(CT_APPLICATION_DATA, chunk)
            .map_err(crate::port::error::Error::from)?;
        chan_write_all(&ch, &rec)?;
        tx.records += 1;
        tx.bytes += chunk.len() as u64;
    }
    Ok(data.len())
}

pub(crate) struct TlsDev;

pub(crate) static TLS: TlsDev = TlsDev;

impl Dev for TlsDev {
    fn dc(&self) -> char {
        'a'
    }

    fn name(&self) -> &'static str {
        "tls"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&TLS, 0, mk_qid(0, F_ROOT), String::from("#a")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::devwalk(c, names, |cur, elem| {
            if elem == ".." {
                let (_, file) = decode_qid(cur.qid.path);
                let parent = match file {
                    F_SESS_DIR => mk_qid(0, F_TLS_DIR),
                    _ => mk_qid(0, F_ROOT),
                };
                return Ok(Some(cur.child(parent, elem)));
            }
            let entries = list_dir(cur)?;
            Ok(entries
                .into_iter()
                .find(|e| e.name == elem)
                .map(|e| cur.child(e.qid, elem)))
        })
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        let (_, file) = decode_qid(c.qid.path);
        let perm = match file {
            F_ROOT | F_TLS_DIR | F_SESS_DIR => DMDIR | 0o555,
            F_STATS => 0o444,
            _ => 0o666,
        };
        Ok(Entry::new(chan::last_elem(c.name()), c.qid, 0, perm).encode_chan(c))
    }

    fn open(&self, mut c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let (sess1, file) = decode_qid(c.qid.path);
        let perm = match file {
            F_ROOT | F_TLS_DIR | F_SESS_DIR => DMDIR | 0o555,
            F_STATS => 0o444,
            _ => 0o666,
        };
        let tracked = if file == F_CLONE {
            let idx = alloc_slot();
            c.qid = mk_qid(idx + 1, F_CTL);
            Some(idx)
        } else if matches!(file, F_CTL | F_DATA | F_HAND) && sess1 > 0 {
            if !inc_ref(sess1 - 1) {
                return Err(ENONEXIST.into());
            }
            Some(sess1 - 1)
        } else {
            None
        };
        let res = dev::open_checked(c, mode, perm);
        if res.is_err()
            && let Some(idx) = tracked
        {
            dec_ref(idx);
        }
        res
    }

    fn close(&self, c: &Chan) {
        let (sess1, file) = decode_qid(c.qid.path);
        if matches!(file, F_CTL | F_DATA | F_HAND) && sess1 > 0 {
            dec_ref(sess1 - 1);
        }
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        let (sess1, file) = decode_qid(c.qid.path);
        match file {
            F_ROOT | F_TLS_DIR | F_SESS_DIR => {
                let entries = list_dir(c)?;
                dev::dirread_gen(c, buf, offset, &|_, i| entries.get(i).cloned())
            }
            F_CTL => {
                let txt = format!("{}\n", sess1.saturating_sub(1));
                Ok(dev::read_bytes(txt.as_bytes(), buf, offset))
            }
            F_HAND => {
                let sess = get_sess(sess1.saturating_sub(1))?;
                let ch = sess.get_transport()?;
                ch.dev.read(&ch, buf, 0)
            }
            F_DATA => {
                let sess = get_sess(sess1.saturating_sub(1))?;
                read_data(&sess, buf)
            }
            F_STATS => {
                let sess = get_sess(sess1.saturating_sub(1))?;
                let s = proc::sleepable().ok_or(EINTR)?;
                let (suite_name, tx_rec, tx_b) = {
                    let tx = sess.tx.lock(&s);
                    let name = tx.cipher.as_ref().map_or("none", |c| c.suite().name());
                    (name, tx.records, tx.bytes)
                };
                let (rx_rec, rx_b) = {
                    let rx = sess.rx.lock(&s);
                    (rx.records, rx.bytes)
                };
                let txt = format!(
                    "Version: 0x{:04x}\nCipher: {suite_name}\nTxRecords: {tx_rec}\nTxBytes: {tx_b}\nRxRecords: {rx_rec}\nRxBytes: {rx_b}\n",
                    sess.version.load(Ordering::Relaxed)
                );
                Ok(dev::read_bytes(txt.as_bytes(), buf, offset))
            }
            _ => Err(ENONEXIST.into()),
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        let (sess1, file) = decode_qid(c.qid.path);
        match file {
            F_CTL => {
                let sess = get_sess(sess1.saturating_sub(1))?;
                let text = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                ctl_write(&sess, text)?;
                Ok(buf.len())
            }
            F_HAND => {
                let sess = get_sess(sess1.saturating_sub(1))?;
                let ch = sess.get_transport()?;
                ch.dev.write(&ch, buf, 0)
            }
            F_DATA => {
                let sess = get_sess(sess1.saturating_sub(1))?;
                write_data(&sess, buf)
            }
            _ => Err(EPERM.into()),
        }
    }
}
