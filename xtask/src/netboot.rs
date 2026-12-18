//! Zero-dependency RFC 1350 / RFC 2347-2349 read-only UDP TFTP server for
//! `cargo xtask netboot`, supporting `blksize` and `tsize` negotiation so UEFI
//! `EFI_PXE_BASE_CODE_PROTOCOL` transfers kernels and boot archives quickly.

use std::fs;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

const OP_RRQ: u16 = 1;
const OP_DATA: u16 = 3;
const OP_ACK: u16 = 4;
const OP_ERROR: u16 = 5;
const OP_OACK: u16 = 6;

const ERR_NOT_FOUND: u16 = 1;
const ERR_ACCESS: u16 = 2;
const ERR_ILLEGAL: u16 = 4;

const DEFAULT_BLKSIZE: usize = 512;
const MAX_BLKSIZE: usize = 1468;

/// Safely resolves a TFTP request path under `root`, rejecting traversal.
fn resolve_path(root: &Path, raw: &str) -> Result<PathBuf, u16> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(ERR_NOT_FOUND);
    }
    let mut out = root.to_path_buf();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return Err(ERR_ACCESS),
        }
    }
    Ok(out)
}

fn send_error(sock: &UdpSocket, peer: SocketAddr, code: u16, msg: &str) {
    let mut pkt = Vec::with_capacity(5 + msg.len());
    pkt.extend_from_slice(&OP_ERROR.to_be_bytes());
    pkt.extend_from_slice(&code.to_be_bytes());
    pkt.extend_from_slice(msg.as_bytes());
    pkt.push(0);
    let _ = sock.send_to(&pkt, peer);
}

fn parse_rrq(pkt: &[u8]) -> Option<(String, Vec<(String, String)>)> {
    if pkt.len() < 4 || u16::from_be_bytes([pkt[0], pkt[1]]) != OP_RRQ {
        return None;
    }
    let mut fields = pkt[2..]
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned());
    let filename = fields.next()?;
    let _mode = fields.next()?; // octet / netascii
    let mut opts = Vec::new();
    while let (Some(k), Some(v)) = (fields.next(), fields.next()) {
        if k.is_empty() {
            break;
        }
        opts.push((k.to_ascii_lowercase(), v));
    }
    Some((filename, opts))
}

#[allow(clippy::too_many_lines)]
fn handle_rrq(root: &Path, peer: SocketAddr, filename: &str, opts: &[(String, String)]) {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return;
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));

    let path = match resolve_path(root, filename) {
        Ok(p) => p,
        Err(code) => {
            send_error(&sock, peer, code, "access denied");
            return;
        }
    };
    let Ok(data) = fs::read(&path) else {
        send_error(&sock, peer, ERR_NOT_FOUND, "file not found");
        return;
    };

    let mut blksize = DEFAULT_BLKSIZE;
    let mut oack_pairs: Vec<(String, String)> = Vec::new();
    for (k, v) in opts {
        match k.as_str() {
            "blksize" => {
                if let Ok(req) = v.parse::<usize>() {
                    blksize = req.clamp(8, MAX_BLKSIZE);
                    oack_pairs.push((String::from("blksize"), blksize.to_string()));
                }
            }
            "tsize" => {
                oack_pairs.push((String::from("tsize"), data.len().to_string()));
            }
            _ => {}
        }
    }

    let mut rx = [0u8; 512];
    if !oack_pairs.is_empty() {
        let mut oack = Vec::new();
        oack.extend_from_slice(&OP_OACK.to_be_bytes());
        for (k, v) in &oack_pairs {
            oack.extend_from_slice(k.as_bytes());
            oack.push(0);
            oack.extend_from_slice(v.as_bytes());
            oack.push(0);
        }
        let mut acked = false;
        for _ in 0..8 {
            if sock.send_to(&oack, peer).is_err() {
                return;
            }
            if let Ok((n, from)) = sock.recv_from(&mut rx)
                && from == peer
                && n >= 4
            {
                let op = u16::from_be_bytes([rx[0], rx[1]]);
                let blk = u16::from_be_bytes([rx[2], rx[3]]);
                if op == OP_ACK && blk == 0 {
                    acked = true;
                    break;
                }
                if op == OP_ERROR {
                    // Normal when UEFI `TFTP_GET_FILE_SIZE` probes tsize and aborts.
                    return;
                }
            }
        }
        if !acked {
            return;
        }
    }

    let mut offset = 0usize;
    let mut block: u16 = 1;
    let mut pkt = Vec::with_capacity(4 + blksize);
    loop {
        let end = (offset + blksize).min(data.len());
        let chunk = &data[offset..end];
        pkt.clear();
        pkt.extend_from_slice(&OP_DATA.to_be_bytes());
        pkt.extend_from_slice(&block.to_be_bytes());
        pkt.extend_from_slice(chunk);

        let mut acked = false;
        for _ in 0..8 {
            if sock.send_to(&pkt, peer).is_err() {
                return;
            }
            if let Ok((n, from)) = sock.recv_from(&mut rx)
                && from == peer
                && n >= 4
            {
                let op = u16::from_be_bytes([rx[0], rx[1]]);
                let ack_blk = u16::from_be_bytes([rx[2], rx[3]]);
                if op == OP_ACK && ack_blk == block {
                    acked = true;
                    break;
                }
                if op == OP_ERROR {
                    return;
                }
            }
        }
        if !acked {
            return;
        }
        if chunk.len() < blksize {
            break;
        }
        offset = end;
        block = block.wrapping_add(1);
    }
}

/// Runs the blocking TFTP server serving files from `root` on `bind_addr`.
pub(crate) fn serve(root: &Path, bind_addr: &str) -> Result<(), String> {
    let sock = UdpSocket::bind(bind_addr).map_err(|e| format!("bind UDP {bind_addr}: {e}"))?;
    let local = sock.local_addr().map_err(|e| format!("local_addr: {e}"))?;
    println!("xtask: TFTP server listening on {local}, root {}", root.display());
    let mut buf = [0u8; 1500];
    loop {
        let (n, peer) = sock.recv_from(&mut buf).map_err(|e| format!("recv_from: {e}"))?;
        let pkt = &buf[..n];
        if let Some((filename, opts)) = parse_rrq(pkt) {
            println!("tftp: {peer} RRQ {filename}");
            let root = root.to_path_buf();
            thread::spawn(move || handle_rrq(&root, peer, &filename, &opts));
        } else if n >= 2 {
            send_error(&sock, peer, ERR_ILLEGAL, "unsupported opcode");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tftp_round_trip_with_oack_and_errors() {
        let tmp = std::env::temp_dir().join(format!("planr-tftp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("planr")).unwrap();
        let payload: Vec<u8> = (0..5000u32).map(|i| (i & 0xff) as u8).collect();
        fs::write(tmp.join("planr/kernel"), &payload).unwrap();

        let srv = UdpSocket::bind("127.0.0.1:0").unwrap();
        let srv_addr = srv.local_addr().unwrap();
        let root_dir = tmp.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 1500];
            for _ in 0..3 {
                if let Ok((n, peer)) = srv.recv_from(&mut buf)
                    && let Some((f, opts)) = parse_rrq(&buf[..n])
                {
                    let r = root_dir.clone();
                    thread::spawn(move || handle_rrq(&r, peer, &f, &opts));
                }
            }
        });

        let cli = UdpSocket::bind("127.0.0.1:0").unwrap();
        cli.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        // 1. Valid file with blksize=1468 & tsize=0.
        let mut rrq = Vec::new();
        rrq.extend_from_slice(&OP_RRQ.to_be_bytes());
        rrq.extend_from_slice(b"planr/kernel\x00octet\x00blksize\x001468\x00tsize\x000\x00");
        cli.send_to(&rrq, srv_addr).unwrap();
        let mut rx = [0u8; 2048];
        let (n, xfer_peer) = cli.recv_from(&mut rx).unwrap();
        assert_eq!(u16::from_be_bytes([rx[0], rx[1]]), OP_OACK);
        let oack_text = String::from_utf8_lossy(&rx[2..n]);
        assert!(oack_text.contains("blksize\x001468"));
        assert!(oack_text.contains("tsize\x005000"));
        // ACK block 0 to start DATA.
        let ack0 = [0, 4, 0, 0];
        cli.send_to(&ack0, xfer_peer).unwrap();

        let mut got = Vec::new();
        let mut expect_blk = 1u16;
        loop {
            let (n, from) = cli.recv_from(&mut rx).unwrap();
            assert_eq!(from, xfer_peer);
            assert_eq!(u16::from_be_bytes([rx[0], rx[1]]), OP_DATA);
            let blk = u16::from_be_bytes([rx[2], rx[3]]);
            assert_eq!(blk, expect_blk);
            got.extend_from_slice(&rx[4..n]);
            let mut ack = [0u8; 4];
            ack[0..2].copy_from_slice(&OP_ACK.to_be_bytes());
            ack[2..4].copy_from_slice(&blk.to_be_bytes());
            cli.send_to(&ack, xfer_peer).unwrap();
            if n - 4 < 1468 {
                break;
            }
            expect_blk = expect_blk.wrapping_add(1);
        }
        assert_eq!(got, payload);

        // 2. Missing file -> ERROR(1).
        let mut bad = Vec::new();
        bad.extend_from_slice(&OP_RRQ.to_be_bytes());
        bad.extend_from_slice(b"planr/nope\0octet\0");
        cli.send_to(&bad, srv_addr).unwrap();
        let (n, _) = cli.recv_from(&mut rx).unwrap();
        assert!(n >= 4);
        assert_eq!(u16::from_be_bytes([rx[0], rx[1]]), OP_ERROR);
        assert_eq!(u16::from_be_bytes([rx[2], rx[3]]), ERR_NOT_FOUND);

        // 3. Path traversal -> ERROR(2).
        let mut trav = Vec::new();
        trav.extend_from_slice(&OP_RRQ.to_be_bytes());
        trav.extend_from_slice(b"../etc/passwd\0octet\0");
        cli.send_to(&trav, srv_addr).unwrap();
        let (n, _) = cli.recv_from(&mut rx).unwrap();
        assert!(n >= 4);
        assert_eq!(u16::from_be_bytes([rx[0], rx[1]]), OP_ERROR);
        assert_eq!(u16::from_be_bytes([rx[2], rx[3]]), ERR_ACCESS);

        let _ = fs::remove_dir_all(&tmp);
    }
}
