//! Plan 9 channel descriptors (`image(6)`), premultiplied RGBA pixels, and
//! all 12 Porter-Duff compositing operators.

use alloc::string::String;

/// Plan 9 channel component tags (high nibble of each byte in `Chan`).
pub const CRED: u8 = 0;
pub const CGREEN: u8 = 1;
pub const CBLUE: u8 = 2;
pub const CGREY: u8 = 3;
pub const CALPHA: u8 = 4;
pub const CMAP: u8 = 5;
pub const CIGNORE: u8 = 6;

/// Packs up to 4 channel descriptors (each `(kind << 4) | nbits`) into a 32-bit
/// Plan 9 channel descriptor, matching 9front's `CHAN1..CHAN4`.
#[must_use]
pub const fn chan1(a: u8, na: u8) -> u32 {
    ((a as u32) << 4) | (na as u32 & 0xf)
}

#[must_use]
pub const fn chan2(a: u8, na: u8, b: u8, nb: u8) -> u32 {
    (chan1(a, na) << 8) | chan1(b, nb)
}

#[must_use]
pub const fn chan3(a: u8, na: u8, b: u8, nb: u8, c: u8, nc: u8) -> u32 {
    (chan2(a, na, b, nb) << 8) | chan1(c, nc)
}

#[allow(clippy::too_many_arguments)]
#[must_use]
pub const fn chan4(a: u8, na: u8, b: u8, nb: u8, c: u8, nc: u8, d: u8, nd: u8) -> u32 {
    (chan3(a, na, b, nb, c, nc) << 8) | chan1(d, nd)
}

/// Plan 9 pixel channel format descriptor (`image(6)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Chan(pub u32);

impl Chan {
    pub const GREY1: Chan = Chan(chan1(CGREY, 1));
    pub const GREY2: Chan = Chan(chan1(CGREY, 2));
    pub const GREY4: Chan = Chan(chan1(CGREY, 4));
    pub const GREY8: Chan = Chan(chan1(CGREY, 8));
    pub const CMAP8: Chan = Chan(chan1(CMAP, 8));
    pub const RGB24: Chan = Chan(chan3(CRED, 8, CGREEN, 8, CBLUE, 8));
    pub const BGR24: Chan = Chan(chan3(CBLUE, 8, CGREEN, 8, CRED, 8));
    /// Canonical Plan R 32-bit premultiplied RGBA (memory order: A, B, G, R in
    /// Plan 9 big-endian-channel convention; or packed `0xRRGGBBAA` as `u32`).
    pub const RGBA32: Chan = Chan(chan4(CRED, 8, CGREEN, 8, CBLUE, 8, CALPHA, 8));
    pub const ARGB32: Chan = Chan(chan4(CALPHA, 8, CRED, 8, CGREEN, 8, CBLUE, 8));
    pub const ABGR32: Chan = Chan(chan4(CALPHA, 8, CBLUE, 8, CGREEN, 8, CRED, 8));
    pub const XRGB32: Chan = Chan(chan4(CIGNORE, 8, CRED, 8, CGREEN, 8, CBLUE, 8));
    pub const XBGR32: Chan = Chan(chan4(CIGNORE, 8, CBLUE, 8, CGREEN, 8, CRED, 8));
    pub const RGBX32: Chan = Chan(chan4(CRED, 8, CGREEN, 8, CBLUE, 8, CIGNORE, 8));
    pub const BGRX32: Chan = Chan(chan4(CBLUE, 8, CGREEN, 8, CRED, 8, CIGNORE, 8));

    /// Total bits per pixel (1, 2, 4, 8, 16, 24, or 32).
    #[must_use]
    pub const fn depth(self) -> usize {
        let mut d = 0usize;
        let mut v = self.0;
        while v != 0 {
            d += (v & 0xf) as usize;
            v >>= 8;
        }
        d
    }

    /// True if the descriptor has an explicit alpha channel.
    #[must_use]
    pub const fn has_alpha(self) -> bool {
        let mut v = self.0;
        while v != 0 {
            if ((v >> 4) & 0xf) == CALPHA as u32 {
                return true;
            }
            v >>= 8;
        }
        false
    }

    /// Formats the Plan 9 channel string (e.g. `"r8g8b8a8"`, `"x8r8g8b8"`, `"k8"`).
    #[must_use]
    pub fn to_plan9_str(self) -> String {
        let mut parts = [(0u8, 0u8); 4];
        let mut n = 0usize;
        let mut v = self.0;
        while v != 0 && n < 4 {
            #[allow(clippy::cast_possible_truncation)]
            let ty = ((v >> 4) & 0xf) as u8;
            #[allow(clippy::cast_possible_truncation)]
            let bits = (v & 0xf) as u8;
            parts[n] = (ty, bits);
            n += 1;
            v >>= 8;
        }
        let mut s = String::new();
        for &(ty, bits) in parts[..n].iter().rev() {
            let ch = match ty {
                CRED => 'r',
                CGREEN => 'g',
                CBLUE => 'b',
                CGREY => 'k',
                CALPHA => 'a',
                CMAP => 'm',
                CIGNORE => 'x',
                _ => '?',
            };
            s.push(ch);
            if bits < 10 {
                s.push((b'0' + bits) as char);
            }
        }
        s
    }

    /// Parses a Plan 9 channel string (e.g. `"r8g8b8a8"`, `"x8r8g8b8"`, `"k8"`).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let bytes = s.trim().as_bytes();
        if bytes.is_empty() || !bytes.len().is_multiple_of(2) || bytes.len() > 8 {
            return None;
        }
        let mut acc = 0u32;
        for pair in bytes.as_chunks::<2>().0 {
            let ty = match pair[0] {
                b'r' => CRED,
                b'g' => CGREEN,
                b'b' => CBLUE,
                b'k' => CGREY,
                b'a' => CALPHA,
                b'm' => CMAP,
                b'x' => CIGNORE,
                _ => return None,
            };
            if !pair[1].is_ascii_digit() || pair[1] == b'0' {
                return None;
            }
            let bits = pair[1] - b'0';
            acc = (acc << 8) | chan1(ty, bits);
        }
        Some(Chan(acc))
    }

    /// Bytes needed for `width` pixels in a single scanline.
    #[must_use]
    pub const fn bytes_per_line(self, width: usize) -> usize {
        let d = self.depth();
        if d == 0 {
            return 0;
        }
        (width.saturating_mul(d)).div_ceil(8)
    }
}

/// Premultiplied 32-bit RGBA pixel (`r, g, b <= a`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba { r: 0, g: 0, b: 0, a: 0 };
    pub const BLACK: Rgba = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
    pub const WHITE: Rgba = Rgba {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };

    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Creates a premultiplied `Rgba` from a Plan 9 `0xRRGGBBAA` color word
    /// (straight alpha in Plan 9 color constants; premultiplied here).
    #[must_use]
    pub const fn from_plan9_color(rgba: u32) -> Self {
        #[allow(clippy::cast_possible_truncation)]
        let r = ((rgba >> 24) & 0xff) as u8;
        #[allow(clippy::cast_possible_truncation)]
        let g = ((rgba >> 16) & 0xff) as u8;
        #[allow(clippy::cast_possible_truncation)]
        let b = ((rgba >> 8) & 0xff) as u8;
        #[allow(clippy::cast_possible_truncation)]
        let a = (rgba & 0xff) as u8;
        if a == 255 {
            Self { r, g, b, a }
        } else if a == 0 {
            Self::TRANSPARENT
        } else {
            Self {
                r: mul255(r, a),
                g: mul255(g, a),
                b: mul255(b, a),
                a,
            }
        }
    }

    #[must_use]
    pub const fn from_u32_premul(rgba: u32) -> Self {
        #[allow(clippy::cast_possible_truncation)]
        Self {
            r: ((rgba >> 24) & 0xff) as u8,
            g: ((rgba >> 16) & 0xff) as u8,
            b: ((rgba >> 8) & 0xff) as u8,
            a: (rgba & 0xff) as u8,
        }
    }

    #[must_use]
    pub const fn to_u32(self) -> u32 {
        ((self.r as u32) << 24) | ((self.g as u32) << 16) | ((self.b as u32) << 8) | (self.a as u32)
    }

    /// Converts to `0x00RRGGBB` / `0xAARRGGBB` little-endian `B,G,R,A` word used
    /// by `Bgrx` / `virtio-gpu` `B8G8R8X8_UNORM` / X11 `TrueColor` `ZPixmap`.
    #[must_use]
    pub const fn to_bgra_u32(self) -> u32 {
        (self.b as u32) | ((self.g as u32) << 8) | ((self.r as u32) << 16) | ((self.a as u32) << 24)
    }

    /// Converts to little-endian `R,G,B,A` word used by `Rgbx` GOP framebuffers.
    #[must_use]
    pub const fn to_rgba_le_u32(self) -> u32 {
        (self.r as u32) | ((self.g as u32) << 8) | ((self.b as u32) << 16) | ((self.a as u32) << 24)
    }

    /// Luminance approximation (BT.601) for RGB -> GREY conversions.
    #[must_use]
    pub const fn luma(self) -> u8 {
        #[allow(clippy::cast_possible_truncation)]
        let y = (77u32 * self.r as u32 + 150u32 * self.g as u32 + 29u32 * self.b as u32 + 128) >> 8;
        y as u8
    }
}

/// Exact integer `round(a * b / 255)` for 8-bit channels.
#[inline]
#[must_use]
pub const fn mul255(a: u8, b: u8) -> u8 {
    let t = (a as u32) * (b as u32) + 128;
    #[allow(clippy::cast_possible_truncation)]
    let out = (t + (t >> 8)) >> 8;
    out as u8
}

/// All 12 Plan 9 / Porter-Duff compositing operators (matching 9front `Drawop`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DrawOp {
    Clear = 0,
    SinD = 8,
    DinS = 4,
    #[default]
    SoverD = 11,
    DoverS = 7,
    SoutD = 2,
    DoutS = 1,
    SatopD = 10,
    DatopS = 5,
    SxorD = 3,
    S = 12,
    D = 6,
}

impl DrawOp {
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => DrawOp::Clear,
            1 => DrawOp::DoutS,
            2 => DrawOp::SoutD,
            3 => DrawOp::SxorD,
            4 => DrawOp::DinS,
            5 => DrawOp::DatopS,
            6 => DrawOp::D,
            7 => DrawOp::DoverS,
            8 => DrawOp::SinD,
            10 => DrawOp::SatopD,
            11 => DrawOp::SoverD,
            12 => DrawOp::S,
            _ => return None,
        })
    }
}

#[inline]
const fn blend_chan(sc: u8, fa: u8, dc: u8, fb: u8) -> u8 {
    let v = (mul255(sc, fa) as u16) + (mul255(dc, fb) as u16);
    if v > 255 { 255 } else { v as u8 }
}

/// Composites premultiplied source `s`, mask alpha `ma`, and premultiplied
/// destination `d` using Porter-Duff operator `op`.
#[inline]
#[must_use]
pub const fn composite(s: Rgba, ma: u8, d: Rgba, op: DrawOp) -> Rgba {
    // Effective source modulated by mask alpha: S' = S * ma.
    let s = if ma == 255 {
        s
    } else if ma == 0 {
        Rgba::TRANSPARENT
    } else {
        Rgba {
            r: mul255(s.r, ma),
            g: mul255(s.g, ma),
            b: mul255(s.b, ma),
            a: mul255(s.a, ma),
        }
    };

    let (fa, fb) = match op {
        DrawOp::Clear => return Rgba::TRANSPARENT,
        DrawOp::S => return s,
        DrawOp::D => return d,
        DrawOp::SoverD => (255u8, 255 - s.a),
        DrawOp::DoverS => (255 - d.a, 255u8),
        DrawOp::SinD => (d.a, 0u8),
        DrawOp::DinS => (0u8, s.a),
        DrawOp::SoutD => (255 - d.a, 0u8),
        DrawOp::DoutS => (0u8, 255 - s.a),
        DrawOp::SatopD => (d.a, 255 - s.a),
        DrawOp::DatopS => (255 - d.a, s.a),
        DrawOp::SxorD => (255 - d.a, 255 - s.a),
    };

    Rgba {
        r: blend_chan(s.r, fa, d.r, fb),
        g: blend_chan(s.g, fa, d.g, fb),
        b: blend_chan(s.b, fa, d.b, fb),
        a: blend_chan(s.a, fa, d.a, fb),
    }
}

/// Converts a standard Plan 9 8-bit `CMAP8` palette index to RGB.
#[must_use]
pub const fn cmap8_to_rgba(idx: u8) -> Rgba {
    const fn clamp255(v: usize) -> u8 {
        #[allow(clippy::cast_possible_truncation)]
        if v > 255 { 255 } else { v as u8 }
    }
    let i = idx as usize;
    let r = ((i >> 6) & 3) * 85;
    let g = ((i >> 4) & 3) * 85;
    let b = ((i >> 2) & 3) * 85;
    let sub = (i & 3) * 17;
    Rgba::new(clamp255(r + sub), clamp255(g + sub), clamp255(b + sub), 255)
}
