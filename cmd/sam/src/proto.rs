//! Structured wire protocol between `sam` (backend) and `samterm` (GUI).

use alloc::string::String;
use alloc::vec::Vec;

/// Message from `sam` backend to `samterm` frontend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostMsg {
    /// Open or refresh a file window with full text and selection.
    Sync {
        id: u32,
        name: String,
        text: String,
        p0: u32,
        p1: u32,
        dirty: bool,
        current: bool,
    },
    /// Remove a closed file from the menu.
    Close { id: u32 },
    /// Append diagnostic or command output to `~~sam~~`.
    Out { text: String },
    /// Backend is exiting.
    Quit,
}

/// Message from `samterm` frontend to `sam` backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermMsg {
    /// Execute a command line typed in `~~sam~~`.
    Cmd { text: String },
    /// Replace char range `[p0..p1)` in file `id` with `text`.
    Edit { id: u32, p0: u32, p1: u32, text: String },
    /// Update dot selection in file `id`.
    Select { id: u32, p0: u32, p1: u32 },
    /// Switch current file.
    Switch { id: u32 },
    /// Write file `id` to disk.
    Write { id: u32 },
    /// Close file `id`.
    CloseReq { id: u32 },
    /// Open (or focus) a file by name (e.g. from plumber or menu).
    OpenReq { name: String, addr: String },
    /// Frontend is exiting.
    Quit,
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let len = u32::try_from(s.len()).unwrap_or(u32::MAX);
    put_u32(out, len);
    out.extend_from_slice(&s.as_bytes()[..len as usize]);
}

fn get_u32(buf: &[u8], off: &mut usize) -> Option<u32> {
    let slice = buf.get(*off..*off + 4)?;
    *off += 4;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn get_str(buf: &[u8], off: &mut usize) -> Option<String> {
    let len = get_u32(buf, off)? as usize;
    let slice = buf.get(*off..*off + len)?;
    *off += len;
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    put_u32(&mut out, u32::try_from(body.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(body);
    out
}

impl HostMsg {
    /// Encodes a backend message into a length-prefixed frame.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        match self {
            Self::Sync {
                id,
                name,
                text,
                p0,
                p1,
                dirty,
                current,
            } => {
                put_u32(&mut body, *id);
                put_u32(&mut body, *p0);
                put_u32(&mut body, *p1);
                body.push(u8::from(*dirty));
                body.push(u8::from(*current));
                put_str(&mut body, name);
                put_str(&mut body, text);
                frame(1, &body)
            }
            Self::Close { id } => {
                put_u32(&mut body, *id);
                frame(2, &body)
            }
            Self::Out { text } => {
                put_str(&mut body, text);
                frame(3, &body)
            }
            Self::Quit => frame(4, &body),
        }
    }

    /// Decodes a backend message from `(tag, body)`.
    #[must_use]
    pub fn decode(tag: u8, body: &[u8]) -> Option<Self> {
        let mut off = 0usize;
        match tag {
            1 => {
                let id = get_u32(body, &mut off)?;
                let p0 = get_u32(body, &mut off)?;
                let p1 = get_u32(body, &mut off)?;
                let dirty = *body.get(off)? != 0;
                off += 1;
                let current = *body.get(off)? != 0;
                off += 1;
                let name = get_str(body, &mut off)?;
                let text = get_str(body, &mut off)?;
                Some(Self::Sync {
                    id,
                    name,
                    text,
                    p0,
                    p1,
                    dirty,
                    current,
                })
            }
            2 => Some(Self::Close {
                id: get_u32(body, &mut off)?,
            }),
            3 => Some(Self::Out {
                text: get_str(body, &mut off)?,
            }),
            4 => Some(Self::Quit),
            _ => None,
        }
    }
}

impl TermMsg {
    /// Encodes a frontend message into a length-prefixed frame.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        match self {
            Self::Cmd { text } => {
                put_str(&mut body, text);
                frame(1, &body)
            }
            Self::Edit { id, p0, p1, text } => {
                put_u32(&mut body, *id);
                put_u32(&mut body, *p0);
                put_u32(&mut body, *p1);
                put_str(&mut body, text);
                frame(2, &body)
            }
            Self::Select { id, p0, p1 } => {
                put_u32(&mut body, *id);
                put_u32(&mut body, *p0);
                put_u32(&mut body, *p1);
                frame(3, &body)
            }
            Self::Switch { id } => {
                put_u32(&mut body, *id);
                frame(4, &body)
            }
            Self::Write { id } => {
                put_u32(&mut body, *id);
                frame(5, &body)
            }
            Self::CloseReq { id } => {
                put_u32(&mut body, *id);
                frame(6, &body)
            }
            Self::OpenReq { name, addr } => {
                put_str(&mut body, name);
                put_str(&mut body, addr);
                frame(7, &body)
            }
            Self::Quit => frame(8, &body),
        }
    }

    /// Decodes a frontend message from `(tag, body)`.
    #[must_use]
    pub fn decode(tag: u8, body: &[u8]) -> Option<Self> {
        let mut off = 0usize;
        match tag {
            1 => Some(Self::Cmd {
                text: get_str(body, &mut off)?,
            }),
            2 => Some(Self::Edit {
                id: get_u32(body, &mut off)?,
                p0: get_u32(body, &mut off)?,
                p1: get_u32(body, &mut off)?,
                text: get_str(body, &mut off)?,
            }),
            3 => Some(Self::Select {
                id: get_u32(body, &mut off)?,
                p0: get_u32(body, &mut off)?,
                p1: get_u32(body, &mut off)?,
            }),
            4 => Some(Self::Switch {
                id: get_u32(body, &mut off)?,
            }),
            5 => Some(Self::Write {
                id: get_u32(body, &mut off)?,
            }),
            6 => Some(Self::CloseReq {
                id: get_u32(body, &mut off)?,
            }),
            7 => Some(Self::OpenReq {
                name: get_str(body, &mut off)?,
                addr: get_str(body, &mut off)?,
            }),
            8 => Some(Self::Quit),
            _ => None,
        }
    }
}
