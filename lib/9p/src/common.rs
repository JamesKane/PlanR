//! Shared types and wire framing for [`crate::srv`] and [`crate::client`].

use alloc::borrow::{Cow, ToOwned};
use alloc::boxed::Box;
use alloc::string::String;
use core::fmt;

use abi::Dir;

use crate::Qid;

/// An error's text, as `Rerror` carries it.
pub type Ename = Cow<'static, str>;

pub type Result<T> = core::result::Result<T, Ename>;

/// The smallest message size a session may have.
pub const MSIZE_MIN: u32 = 256;

/// An owned directory entry ([`abi::Dir`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stat {
    pub qid: Qid,
    pub mode: u32,
    pub atime: u32,
    pub mtime: u32,
    pub length: u64,
    pub name: String,
    pub uid: String,
    pub gid: String,
    pub muid: String,
}

impl Stat {
    /// This entry, borrowing its strings.
    #[must_use]
    pub fn as_dir(&self) -> Dir<'_> {
        Dir {
            ty: 0,
            dev: 0,
            qid: self.qid,
            mode: self.mode,
            atime: self.atime,
            mtime: self.mtime,
            length: self.length,
            name: &self.name,
            uid: &self.uid,
            gid: &self.gid,
            muid: &self.muid,
        }
    }

    /// Copies a borrowed [`abi::Dir`] into an owned `Stat`.
    #[must_use]
    pub fn from_dir(d: &Dir<'_>) -> Stat {
        Stat {
            qid: d.qid,
            mode: d.mode,
            atime: d.atime,
            mtime: d.mtime,
            length: d.length,
            name: d.name.to_owned(),
            uid: d.uid.to_owned(),
            gid: d.gid.to_owned(),
            muid: d.muid.to_owned(),
        }
    }
}

/// A byte stream carrying 9P2000 messages.
pub trait Transport {
    /// Reads some bytes; 0 at end of file.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
    fn write(&mut self, buf: &[u8]) -> Result<usize>;
}

/// A trace of the messages, for `-D`.
pub type Chatty = Box<dyn FnMut(fmt::Arguments<'_>)>;

/// Reads one message into `buf`; `None` at end of file before one starts.
pub(crate) fn read_msg(t: &mut impl Transport, buf: &mut [u8]) -> Result<Option<usize>> {
    let mut have = 0;
    loop {
        let need = if have < 4 {
            4
        } else {
            let n = crate::msg_size(&buf[..have]).unwrap_or(0);
            if n < crate::HDRSZ || n > buf.len() {
                return Err("9P message of a bad size".into());
            }
            if have == n {
                return Ok(Some(n));
            }
            n
        };
        match t.read(&mut buf[have..need])? {
            0 if have == 0 => return Ok(None),
            0 => return Err("end of file in a 9P message".into()),
            got => have += got,
        }
    }
}

pub(crate) fn write_all(t: &mut impl Transport, mut b: &[u8]) -> Result<()> {
    while !b.is_empty() {
        match t.write(b)? {
            0 => return Err("9P write wrote nothing".into()),
            n => b = &b[n.min(b.len())..],
        }
    }
    Ok(())
}
