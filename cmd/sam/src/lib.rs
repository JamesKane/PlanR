//! Core `sam` structural editing engine and `sam`/`samterm` wire protocol.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod engine;
pub mod proto;

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use crate::proto::{HostMsg, TermMsg};

    #[test]
    fn proto_roundtrip() {
        let hm = HostMsg::Sync {
            id: 7,
            name: String::from("/tmp/a.txt"),
            text: String::from("hello\n"),
            p0: 1,
            p1: 4,
            dirty: true,
            current: true,
        };
        let bytes = hm.encode();
        let len = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
        assert_eq!(HostMsg::decode(bytes[0], &bytes[5..5 + len]), Some(hm));

        let tm = TermMsg::OpenReq {
            name: String::from("/tmp/b.txt"),
            addr: String::from("12"),
        };
        let tbytes = tm.encode();
        let tlen = u32::from_le_bytes([tbytes[1], tbytes[2], tbytes[3], tbytes[4]]) as usize;
        assert_eq!(TermMsg::decode(tbytes[0], &tbytes[5..5 + tlen]), Some(tm));
    }
}
