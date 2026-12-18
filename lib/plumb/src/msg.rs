//! Plan 9 `plumb(6)` message wire format (`PlumbMsg` pack/unpack and client helpers).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use r::{Access, Fd, OpenFlags, OpenMode};

/// One Plan 9 plumbing message (`plumb(6)`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PlumbMsg {
    pub src: String,
    pub dst: String,
    pub wdir: String,
    pub kind: String,
    pub attrs: Vec<(String, String)>,
    pub data: Vec<u8>,
}

impl PlumbMsg {
    #[must_use]
    pub fn text(src: &str, dst: &str, wdir: &str, data: &str) -> Self {
        Self {
            src: String::from(src),
            dst: String::from(dst),
            wdir: String::from(wdir),
            kind: String::from("text"),
            attrs: Vec::new(),
            data: data.as_bytes().to_vec(),
        }
    }

    #[must_use]
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn set_attr(&mut self, name: &str, value: &str) {
        if let Some((_, v)) = self.attrs.iter_mut().find(|(k, _)| k == name) {
            *v = String::from(value);
        } else {
            self.attrs.push((String::from(name), String::from(value)));
        }
    }

    pub fn delete_attr(&mut self, name: &str) {
        self.attrs.retain(|(k, _)| k != name);
    }

    #[must_use]
    pub fn data_str(&self) -> &str {
        core::str::from_utf8(&self.data).unwrap_or("")
    }

    /// Encodes `self` into the textual `plumb(6)` format.
    #[must_use]
    pub fn pack(&self) -> Vec<u8> {
        let attr_str = format_attrs(&self.attrs);
        let hdr = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            self.src,
            self.dst,
            self.wdir,
            self.kind,
            attr_str,
            self.data.len()
        );
        let mut out = Vec::with_capacity(hdr.len() + self.data.len());
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    /// Decodes a `plumb(6)` message, returning `(msg, bytes_consumed)`.
    #[must_use]
    pub fn unpack(bytes: &[u8]) -> Option<(Self, usize)> {
        let mut pos = 0usize;
        let mut fields: [String; 6] = Default::default();
        for slot in &mut fields {
            let nl = bytes[pos..].iter().position(|&b| b == b'\n')?;
            *slot = String::from(core::str::from_utf8(&bytes[pos..pos + nl]).ok()?);
            pos += nl + 1;
        }
        let ndata: usize = fields[5].trim().parse().ok()?;
        let end = pos.checked_add(ndata)?;
        let data = bytes.get(pos..end)?.to_vec();
        let attrs = parse_attrs(&fields[4]);
        let [src, dst, wdir, kind, _, _] = fields;
        Some((
            Self {
                src,
                dst,
                wdir,
                kind,
                attrs,
                data,
            },
            end,
        ))
    }
}

/// Formats `name=value` attributes using Plan 9 single-quote escaping when needed.
#[must_use]
pub fn format_attrs(attrs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in attrs.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(k);
        out.push('=');
        if v.is_empty() || v.chars().any(|c| c.is_whitespace() || c == '\'' || c == '=') {
            out.push('\'');
            for ch in v.chars() {
                if ch == '\'' {
                    out.push('\'');
                }
                out.push(ch);
            }
            out.push('\'');
        } else {
            out.push_str(v);
        }
    }
    out
}

/// Parses `name=value` attribute list respecting Plan 9 `''` quoting.
#[must_use]
pub fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let k_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            break;
        }
        let key: String = chars[k_start..i].iter().collect();
        i += 1; // skip '='
        let mut val = String::new();
        if i < chars.len() && chars[i] == '\'' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if i + 1 < chars.len() && chars[i + 1] == '\'' {
                        val.push('\'');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    val.push(chars[i]);
                    i += 1;
                }
            }
        } else {
            while i < chars.len() && !chars[i].is_whitespace() {
                val.push(chars[i]);
                i += 1;
            }
        }
        out.push((key, val));
    }
    out
}

/// Sends `msg` to `/mnt/plumb/send`.
pub fn send(msg: &PlumbMsg) -> Result<(), &'static str> {
    let c = r::cstr(b"/mnt/plumb/send").map_err(|_| "bad plumb path")?;
    let fd = r::open(
        &c,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open /mnt/plumb/send")?;
    let bytes = msg.pack();
    let res = r::write(fd, &bytes);
    let _ = r::close(fd);
    res.map(drop).map_err(|_| "plumb send failed")
}

/// Opens `/mnt/plumb/<port>` for reading incoming plumbed messages.
pub fn open_port(port: &str) -> Result<Fd, &'static str> {
    let path = format!("/mnt/plumb/{port}");
    let c = r::cstr(path.as_bytes()).map_err(|_| "bad port path")?;
    r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open plumb port")
}

/// Reads and unpacks one [`PlumbMsg`] from an open plumber port fd.
#[must_use]
pub fn recv(fd: Fd) -> Option<PlumbMsg> {
    let mut buf = alloc::vec![0u8; 16 * 1024];
    let n = r::read(fd, &mut buf).ok()?;
    if n == 0 {
        return None;
    }
    let (msg, _) = PlumbMsg::unpack(&buf[..n])?;
    Some(msg)
}
