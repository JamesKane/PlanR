//! Modern TCP (RFC 9293) over IPv4 and IPv6 with Window Scaling (RFC 7323),
//! Selective Acknowledgments (RFC 2018), Jacobson/Karels RTO, and integer
//! fixed-point CUBIC congestion control (RFC 9438).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use crate::addr::{IpAddr, SocketAddr};
use crate::checksum::transport_checksum;
use crate::ip::PROTO_TCP;

pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;

pub const DEFAULT_MSS: u16 = 1440;
pub const OUR_WSCALE: u8 = 7; // up to 65535 << 7 = ~8 MiB window
const RX_BUF_CAP_U32: u32 = 256 * 1024;
const RX_BUF_CAP: usize = RX_BUF_CAP_U32 as usize;
const INIT_RTO_MS: u64 = 300;
const MIN_RTO_MS: u64 = 200;
const MAX_RTO_MS: u64 = 10_000;

/// Parsed TCP header + modern options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpHeader {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub mss: Option<u16>,
    pub wscale: Option<u8>,
    pub sack_permitted: bool,
    pub sack_blocks: Vec<(u32, u32)>,
}

impl TcpHeader {
    pub const MIN_LEN: usize = 20;

    #[must_use]
    pub fn parse(src: IpAddr, dst: IpAddr, pkt: &[u8]) -> Option<(Self, &[u8])> {
        if pkt.len() < Self::MIN_LEN {
            return None;
        }
        let data_off = usize::from(pkt[12] >> 4) * 4;
        if data_off < Self::MIN_LEN || data_off > pkt.len() {
            return None;
        }
        if transport_checksum(src, dst, PROTO_TCP, pkt) != 0 {
            return None;
        }
        let mut hdr = Self {
            src_port: u16::from_be_bytes([pkt[0], pkt[1]]),
            dst_port: u16::from_be_bytes([pkt[2], pkt[3]]),
            seq: u32::from_be_bytes(pkt[4..8].try_into().ok()?),
            ack: u32::from_be_bytes(pkt[8..12].try_into().ok()?),
            flags: pkt[13],
            window: u16::from_be_bytes([pkt[14], pkt[15]]),
            mss: None,
            wscale: None,
            sack_permitted: false,
            sack_blocks: Vec::new(),
        };

        // Parse TCP options (bytes 20..data_off).
        let opts = &pkt[Self::MIN_LEN..data_off];
        let mut i = 0;
        while i < opts.len() {
            match opts[i] {
                0 => break,  // End of options
                1 => i += 1, // NOP
                kind => {
                    if i + 1 >= opts.len() {
                        break;
                    }
                    let len = usize::from(opts[i + 1]);
                    if len < 2 || i + len > opts.len() {
                        break;
                    }
                    let body = &opts[i + 2..i + len];
                    match kind {
                        2 if body.len() == 2 => hdr.mss = Some(u16::from_be_bytes([body[0], body[1]])),
                        3 if body.len() == 1 => hdr.wscale = Some(body[0].min(14)),
                        4 if body.is_empty() => hdr.sack_permitted = true,
                        5 if body.len().is_multiple_of(8) => {
                            for blk in body.as_chunks::<8>().0 {
                                let l = u32::from_be_bytes([blk[0], blk[1], blk[2], blk[3]]);
                                let r = u32::from_be_bytes([blk[4], blk[5], blk[6], blk[7]]);
                                hdr.sack_blocks.push((l, r));
                            }
                        }
                        _ => {}
                    }
                    i += len;
                }
            }
        }
        Some((hdr, &pkt[data_off..]))
    }

    #[must_use]
    pub fn encode(&self, src: IpAddr, dst: IpAddr, payload: &[u8]) -> Vec<u8> {
        let mut opts = Vec::new();
        if let Some(mss) = self.mss {
            opts.extend_from_slice(&[2, 4]);
            opts.extend_from_slice(&mss.to_be_bytes());
        }
        if let Some(ws) = self.wscale {
            opts.extend_from_slice(&[3, 3, ws.min(14)]);
        }
        if self.sack_permitted {
            opts.extend_from_slice(&[4, 2]);
        }
        if !self.sack_blocks.is_empty() {
            let n = self.sack_blocks.len().min(3);
            opts.push(5);
            #[allow(clippy::cast_possible_truncation)]
            opts.push((2 + n * 8) as u8);
            for &(l, r) in &self.sack_blocks[..n] {
                opts.extend_from_slice(&l.to_be_bytes());
                opts.extend_from_slice(&r.to_be_bytes());
            }
        }
        while !opts.len().is_multiple_of(4) {
            opts.push(1); // NOP padding
        }
        let hdr_len = Self::MIN_LEN + opts.len();
        let mut pkt = Vec::with_capacity(hdr_len + payload.len());
        pkt.extend_from_slice(&self.src_port.to_be_bytes());
        pkt.extend_from_slice(&self.dst_port.to_be_bytes());
        pkt.extend_from_slice(&self.seq.to_be_bytes());
        pkt.extend_from_slice(&self.ack.to_be_bytes());
        #[allow(clippy::cast_possible_truncation)]
        pkt.push(((hdr_len / 4) as u8) << 4);
        pkt.push(self.flags);
        pkt.extend_from_slice(&self.window.to_be_bytes());
        pkt.extend_from_slice(&[0, 0]); // checksum placeholder
        pkt.extend_from_slice(&[0, 0]); // urgent pointer
        pkt.extend_from_slice(&opts);
        pkt.extend_from_slice(payload);
        let csum = transport_checksum(src, dst, PROTO_TCP, &pkt);
        pkt[16..18].copy_from_slice(&csum.to_be_bytes());
        pkt
    }
}

/// RFC 9293 TCP connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpState {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

impl TcpState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "Closed",
            Self::Listen => "Listen",
            Self::SynSent => "Syn_sent",
            Self::SynReceived => "Syn_received",
            Self::Established => "Established",
            Self::FinWait1 => "Finwait1",
            Self::FinWait2 => "Finwait2",
            Self::CloseWait => "Close_wait",
            Self::Closing => "Closing",
            Self::LastAck => "Last_ack",
            Self::TimeWait => "Time_wait",
        }
    }
}

/// Pure integer fixed-point CUBIC congestion controller (RFC 9438, zero FP).
#[derive(Debug, Clone)]
pub struct CubicState {
    pub mss: u32,
    pub cwnd: u32,
    pub ssthresh: u32,
    pub w_max: u32,
    pub epoch_start_ms: Option<u64>,
    pub k_ms: u64,
    pub w_est: u32,
}

impl CubicState {
    #[must_use]
    pub fn new(mss: u16) -> Self {
        let m = u32::from(mss).max(536);
        Self {
            mss: m,
            cwnd: m * 10, // RFC 6928 IW10
            ssthresh: u32::MAX,
            w_max: 0,
            epoch_start_ms: None,
            k_ms: 0,
            w_est: m * 10,
        }
    }

    /// Integer cube root `floor(cbrt(x))` via binary search.
    fn icbrt(x: u64) -> u64 {
        let mut lo = 0u64;
        let mut hi = 2_642_245u64; // cbrt(u64::MAX)
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if mid.saturating_mul(mid).saturating_mul(mid) <= x {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    pub fn on_ack(&mut self, acked_bytes: u32, now_ms: u64) {
        if acked_bytes == 0 {
            return;
        }
        if self.cwnd < self.ssthresh {
            // Slow start
            self.cwnd = self
                .cwnd
                .saturating_add(acked_bytes.min(self.mss * 2))
                .min(RX_BUF_CAP_U32);
            return;
        }
        let start = *self.epoch_start_ms.get_or_insert_with(|| {
            if self.cwnd < self.w_max {
                // K = cbrt(W_max * (1 - 0.7) / 0.4) in segments, converted to ms:
                // K_ms = cbrt(W_max_segs * 750_000_000)
                let w_segs = u64::from((self.w_max / self.mss).max(1));
                self.k_ms = Self::icbrt(w_segs.saturating_mul(750_000_000));
            } else {
                self.k_ms = 0;
                self.w_max = self.cwnd;
            }
            self.w_est = self.cwnd;
            now_ms
        });

        let t_ms = now_ms.saturating_sub(start);
        let diff_ms = t_ms.abs_diff(self.k_ms);
        // C * (t - K)^3 in bytes: C = 0.4 segs/s^3 = 4 * mss / (10 * 10^9 ms^3)
        let delta_segs = diff_ms
            .saturating_mul(diff_ms)
            .saturating_mul(diff_ms)
            .saturating_mul(4)
            / 10_000_000_000;
        let delta_bytes = u32::try_from(delta_segs.saturating_mul(u64::from(self.mss))).unwrap_or(u32::MAX);
        let w_cubic = if t_ms < self.k_ms {
            self.w_max.saturating_sub(delta_bytes)
        } else {
            self.w_max.saturating_add(delta_bytes)
        };
        // TCP-friendly Reno estimate: ~1 MSS per cwnd of ACKed bytes.
        let inc = (u64::from(acked_bytes) * u64::from(self.mss) / u64::from(self.cwnd.max(self.mss))).max(1);
        self.w_est = self.w_est.saturating_add(u32::try_from(inc).unwrap_or(self.mss));
        let target = w_cubic.max(self.w_est);
        if target > self.cwnd {
            self.cwnd = target.min(RX_BUF_CAP_U32);
        }
    }

    pub fn on_loss(&mut self) {
        self.epoch_start_ms = None;
        self.w_max = self.cwnd;
        // RFC 9438 multiplicative decrease beta = 0.7
        let reduced = u32::try_from(u64::from(self.cwnd) * 7 / 10).unwrap_or(self.cwnd);
        self.ssthresh = reduced.max(self.mss * 2);
        self.cwnd = self.ssthresh;
    }

    pub fn on_timeout(&mut self) {
        self.on_loss();
        self.cwnd = self.mss * 2;
    }
}

/// Wrapping sequence comparison helpers (RFC 1982).
#[inline]
#[must_use]
pub const fn seq_lt(a: u32, b: u32) -> bool {
    a.wrapping_sub(b).cast_signed() < 0
}

#[inline]
#[must_use]
pub const fn seq_le(a: u32, b: u32) -> bool {
    a.wrapping_sub(b).cast_signed() <= 0
}

#[inline]
#[must_use]
pub const fn seq_gt(a: u32, b: u32) -> bool {
    a.wrapping_sub(b).cast_signed() > 0
}

/// An outgoing TCP packet generated by the state machine.
#[derive(Debug, Clone)]
pub struct OutSegment {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub payload: Vec<u8>,
}

/// One TCP connection / listener control block.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TcpSocket {
    pub state: TcpState,
    pub local_ip: Option<IpAddr>,
    pub local_port: u16,
    pub remote: Option<SocketAddr>,
    pub parent_listener: Option<usize>,
    pub accept_queue: VecDeque<usize>,

    pub snd_una: u32,
    pub snd_nxt: u32,
    pub snd_wnd: u32,
    pub snd_wscale: u8,
    pub rcv_nxt: u32,
    pub rcv_wscale: u8,
    pub wscale_enabled: bool,
    pub sack_enabled: bool,
    pub peer_mss: u16,

    pub tx_buf: VecDeque<u8>,
    pub tx_fin_queued: bool,
    pub tx_fin_sent: bool,
    pub tx_sacked: Vec<(u32, u32)>,
    pub rx_buf: VecDeque<u8>,
    pub rx_ooo: BTreeMap<u32, Vec<u8>>,
    pub rx_eof: bool,

    pub dup_acks: u8,
    pub srtt_ms: u64,
    pub rttvar_ms: u64,
    pub rto_ms: u64,
    pub rto_deadline_ms: Option<u64>,
    pub rtt_sample_seq: Option<(u32, u64)>,
    pub time_wait_deadline_ms: Option<u64>,
    pub cubic: CubicState,
    /// Set by the host/kernel when no open file descriptors reference this slot.
    pub reusable: bool,
}

impl TcpSocket {
    #[must_use]
    pub fn new(iss: u32) -> Self {
        Self {
            state: TcpState::Closed,
            local_ip: None,
            local_port: 0,
            remote: None,
            parent_listener: None,
            accept_queue: VecDeque::new(),
            snd_una: iss,
            snd_nxt: iss,
            snd_wnd: 65_535,
            snd_wscale: 0,
            rcv_nxt: 0,
            rcv_wscale: OUR_WSCALE,
            wscale_enabled: false,
            sack_enabled: false,
            peer_mss: DEFAULT_MSS,
            tx_buf: VecDeque::new(),
            tx_fin_queued: false,
            tx_fin_sent: false,
            tx_sacked: Vec::new(),
            rx_buf: VecDeque::new(),
            rx_ooo: BTreeMap::new(),
            rx_eof: false,
            dup_acks: 0,
            srtt_ms: 0,
            rttvar_ms: 0,
            rto_ms: INIT_RTO_MS,
            rto_deadline_ms: None,
            rtt_sample_seq: None,
            time_wait_deadline_ms: None,
            cubic: CubicState::new(DEFAULT_MSS),
            reusable: false,
        }
    }

    /// Drops receive-side heap allocations once userspace has closed all handles.
    pub fn release_rx_buffers(&mut self) {
        self.accept_queue = VecDeque::new();
        self.rx_buf = VecDeque::new();
        self.rx_ooo = BTreeMap::new();
    }

    /// Drops heap allocations held by this socket once it is no longer needed.
    pub fn release_buffers(&mut self) {
        self.release_rx_buffers();
        self.tx_buf = VecDeque::new();
        self.tx_sacked = Vec::new();
    }

    #[must_use]
    pub fn advertised_window(&self) -> u16 {
        let free = RX_BUF_CAP.saturating_sub(self.rx_buf.len());
        let scaled = if self.wscale_enabled {
            free >> self.rcv_wscale
        } else {
            free
        };
        u16::try_from(scaled.min(usize::from(u16::MAX))).unwrap_or(u16::MAX)
    }

    /// Builds up to 3 RFC 2018 SACK blocks describing contiguous out-of-order regions.
    #[must_use]
    pub fn build_sack_blocks(&self) -> Vec<(u32, u32)> {
        if !self.sack_enabled || self.rx_ooo.is_empty() {
            return Vec::new();
        }
        let mut ranges: Vec<(u32, u32)> = self
            .rx_ooo
            .iter()
            .map(|(&seq, data)| {
                #[allow(clippy::cast_possible_truncation)]
                (seq, seq.wrapping_add(data.len() as u32))
            })
            .collect();
        ranges.sort_by(|a, b| {
            if seq_lt(a.0, b.0) {
                core::cmp::Ordering::Less
            } else if a.0 == b.0 {
                core::cmp::Ordering::Equal
            } else {
                core::cmp::Ordering::Greater
            }
        });
        let mut merged: Vec<(u32, u32)> = Vec::new();
        for (l, r) in ranges {
            if let Some(last) = merged.last_mut()
                && seq_le(l, last.1)
            {
                if seq_gt(r, last.1) {
                    last.1 = r;
                }
                continue;
            }
            merged.push((l, r));
            if merged.len() == 3 {
                break;
            }
        }
        merged
    }

    #[must_use]
    pub fn build_segment(&self, flags: u8, seq: u32, payload: &[u8]) -> Option<OutSegment> {
        let src = self.local_ip?;
        let rem = self.remote?;
        let is_syn = (flags & TCP_SYN) != 0;
        let hdr = TcpHeader {
            src_port: self.local_port,
            dst_port: rem.port,
            seq,
            ack: if (flags & TCP_ACK) != 0 { self.rcv_nxt } else { 0 },
            flags,
            window: if is_syn {
                u16::try_from(RX_BUF_CAP.min(usize::from(u16::MAX))).unwrap_or(u16::MAX)
            } else {
                self.advertised_window()
            },
            mss: is_syn.then_some(DEFAULT_MSS),
            wscale: is_syn.then_some(OUR_WSCALE),
            sack_permitted: is_syn,
            sack_blocks: if !is_syn && (flags & TCP_ACK) != 0 {
                self.build_sack_blocks()
            } else {
                Vec::new()
            },
        };
        Some(OutSegment {
            src,
            dst: rem.ip,
            payload: hdr.encode(src, rem.ip, payload),
        })
    }

    /// Inserts received segment data at `seg_seq`, advancing `rcv_nxt` and
    /// draining any contiguous out-of-order segments into `rx_buf`.
    pub fn ingest_data(&mut self, mut seg_seq: u32, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        // Trim any bytes already below rcv_nxt.
        if seq_lt(seg_seq, self.rcv_nxt) {
            let skip = self.rcv_nxt.wrapping_sub(seg_seq) as usize;
            if skip >= data.len() {
                return;
            }
            data = &data[skip..];
            seg_seq = self.rcv_nxt;
        }
        let room = RX_BUF_CAP.saturating_sub(self.rx_buf.len());
        if seg_seq == self.rcv_nxt {
            let take = data.len().min(room);
            self.rx_buf.extend(&data[..take]);
            #[allow(clippy::cast_possible_truncation)]
            {
                self.rcv_nxt = self.rcv_nxt.wrapping_add(take as u32);
            }
            // Drain contiguous out-of-order entries.
            loop {
                let next_key = self.rx_ooo.keys().copied().find(|&k| seq_le(k, self.rcv_nxt));
                let Some(k) = next_key else { break };
                let chunk = self.rx_ooo.remove(&k).expect("present");
                let skip = self.rcv_nxt.wrapping_sub(k) as usize;
                if skip < chunk.len() {
                    let rem = &chunk[skip..];
                    let take2 = rem.len().min(RX_BUF_CAP.saturating_sub(self.rx_buf.len()));
                    self.rx_buf.extend(&rem[..take2]);
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        self.rcv_nxt = self.rcv_nxt.wrapping_add(take2 as u32);
                    }
                }
            }
        } else if self.rx_ooo.len() < 64 {
            let entry = self.rx_ooo.entry(seg_seq).or_default();
            if data.len() > entry.len() {
                *entry = data.to_vec();
            }
        }
    }

    pub fn update_rtt(&mut self, sample_ms: u64) {
        let s = sample_ms.max(1);
        if self.srtt_ms == 0 {
            self.srtt_ms = s;
            self.rttvar_ms = s / 2;
        } else {
            let err = self.srtt_ms.abs_diff(s);
            self.rttvar_ms = (3 * self.rttvar_ms + err) / 4;
            self.srtt_ms = (7 * self.srtt_ms + s) / 8;
        }
        self.rto_ms = (self.srtt_ms + (4 * self.rttvar_ms).max(100)).clamp(MIN_RTO_MS, MAX_RTO_MS);
    }

    /// Generates all ready outgoing data/FIN segments permitted by `min(cwnd, snd_wnd)`.
    pub fn flush_tx(&mut self, now_ms: u64) -> Vec<OutSegment> {
        let mut out = Vec::new();
        if !matches!(self.state, TcpState::Established | TcpState::CloseWait) {
            return out;
        }
        let mss = usize::from(self.peer_mss).clamp(536, usize::from(DEFAULT_MSS));
        let eff_wnd = (self.cubic.cwnd as usize).min(self.snd_wnd as usize).max(mss);
        loop {
            let in_flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
            let unsent_off = in_flight;
            if unsent_off >= self.tx_buf.len() || in_flight >= eff_wnd {
                break;
            }
            let avail_wnd = eff_wnd - in_flight;
            let take = (self.tx_buf.len() - unsent_off).min(mss).min(avail_wnd);
            let mut chunk = Vec::with_capacity(take);
            for i in 0..take {
                chunk.push(self.tx_buf[unsent_off + i]);
            }
            let seq = self.snd_nxt;
            #[allow(clippy::cast_possible_truncation)]
            {
                self.snd_nxt = self.snd_nxt.wrapping_add(take as u32);
            }
            if self.rtt_sample_seq.is_none() {
                self.rtt_sample_seq = Some((self.snd_nxt, now_ms));
            }
            if let Some(seg) = self.build_segment(TCP_ACK | TCP_PSH, seq, &chunk) {
                out.push(seg);
            }
            if self.rto_deadline_ms.is_none() {
                self.rto_deadline_ms = Some(now_ms.saturating_add(self.rto_ms));
            }
        }

        // Send FIN once all buffered bytes have been sent.
        let in_flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        if self.tx_fin_queued && !self.tx_fin_sent && in_flight == self.tx_buf.len() {
            let seq = self.snd_nxt;
            self.snd_nxt = self.snd_nxt.wrapping_add(1);
            self.tx_fin_sent = true;
            self.state = match self.state {
                TcpState::CloseWait => TcpState::LastAck,
                _ => TcpState::FinWait1,
            };
            if let Some(seg) = self.build_segment(TCP_FIN | TCP_ACK, seq, &[]) {
                out.push(seg);
            }
            self.rto_deadline_ms = Some(now_ms.saturating_add(self.rto_ms));
        }
        out
    }

    /// Retransmits the first un-SACKed hole (or `snd_una`) of up to one MSS.
    pub fn retransmit_head(&mut self, now_ms: u64) -> Option<OutSegment> {
        self.rtt_sample_seq = None; // Karn's algorithm: do not sample retransmits
        match self.state {
            TcpState::SynSent => self.build_segment(TCP_SYN, self.snd_una, &[]),
            TcpState::SynReceived => self.build_segment(TCP_SYN | TCP_ACK, self.snd_una, &[]),
            TcpState::FinWait1 | TcpState::Closing | TcpState::LastAck if self.tx_buf.is_empty() => {
                self.build_segment(TCP_FIN | TCP_ACK, self.snd_una, &[])
            }
            _ => {
                if self.tx_buf.is_empty() {
                    return None;
                }
                let mss = usize::from(self.peer_mss).clamp(536, usize::from(DEFAULT_MSS));
                // Find first byte offset starting at snd_una not covered by tx_sacked.
                let mut seq = self.snd_una;
                let max_seq = self.snd_nxt;
                let mut chosen_off = 0usize;
                while seq_lt(seq, max_seq) {
                    let covered = self.tx_sacked.iter().find(|&&(l, r)| seq_le(l, seq) && seq_lt(seq, r));
                    if let Some(&(_, r)) = covered {
                        seq = r;
                    } else {
                        chosen_off = seq.wrapping_sub(self.snd_una) as usize;
                        break;
                    }
                }
                if chosen_off >= self.tx_buf.len() {
                    chosen_off = 0;
                    seq = self.snd_una;
                }
                let take = (self.tx_buf.len() - chosen_off).min(mss);
                let mut chunk = Vec::with_capacity(take);
                for i in 0..take {
                    chunk.push(self.tx_buf[chosen_off + i]);
                }
                self.rto_deadline_ms = Some(now_ms.saturating_add(self.rto_ms));
                self.build_segment(TCP_ACK | TCP_PSH, seq, &chunk)
            }
        }
    }
}
