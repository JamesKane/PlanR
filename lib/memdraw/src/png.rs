//! Pure-Rust PNG (built on `lib/flate`) and PPM (P6) image codecs for host
//! tests, `tools/rterm --headless-gui`, and `xtask` QMP screenshot diffing.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use crate::geom::Rectangle;
use crate::image::{Error, MemImage};
use crate::pixel::{Chan, Rgba};

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

fn write_chunk(out: &mut Vec<u8>, tag: [u8; 4], data: &[u8]) {
    #[allow(clippy::cast_possible_truncation)]
    let len = data.len() as u32;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&tag);
    out.extend_from_slice(data);
    let crc = flate::crc32(0, &out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encodes `img` as an 8-bit RGBA PNG using `flate::zlib_compress`.
#[must_use]
pub fn encode_png(img: &MemImage) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&PNG_SIG);

    let mut ihdr = [0u8; 13];
    #[allow(clippy::cast_possible_truncation)]
    ihdr[0..4].copy_from_slice(&(img.width as u32).to_be_bytes());
    #[allow(clippy::cast_possible_truncation)]
    ihdr[4..8].copy_from_slice(&(img.height as u32).to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // deflate
    ihdr[11] = 0; // adaptive filtering
    ihdr[12] = 0; // non-interlaced
    write_chunk(&mut out, *b"IHDR", &ihdr);

    // Filter type 1 (Sub) compresses flat UI/text screenshots very well.
    let stride = img.width * 4;
    let mut raw = Vec::with_capacity(img.height * (stride + 1));
    for y in 0..img.height {
        raw.push(1); // Sub filter
        let row = &img.pixels[y * img.width..(y + 1) * img.width];
        let mut prev = [0u8; 4];
        for px in row {
            let cur = [px.r, px.g, px.b, px.a];
            for i in 0..4 {
                raw.push(cur[i].wrapping_sub(prev[i]));
            }
            prev = cur;
        }
    }

    let zdata = flate::zlib_compress(&raw, 6);
    write_chunk(&mut out, *b"IDAT", &zdata);
    write_chunk(&mut out, *b"IEND", &[]);
    out
}

/// Decodes a non-interlaced 8-bit RGB (color type 2) or RGBA (color type 6) PNG.
pub fn decode_png(bytes: &[u8]) -> Result<MemImage, Error> {
    if bytes.len() < 8 || bytes[..8] != PNG_SIG {
        return Err(Error::BadPng);
    }
    let mut pos = 8usize;
    let mut width = 0usize;
    let mut height = 0usize;
    let mut color_type = 0u8;
    let mut idat = Vec::new();
    let mut seen_ihdr = false;

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        let tag = [bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len).ok_or(Error::BadPng)?;
        let crc_end = data_end.checked_add(4).ok_or(Error::BadPng)?;
        if crc_end > bytes.len() {
            return Err(Error::BadPng);
        }
        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        if flate::crc32(0, &bytes[pos + 4..data_end]) != expected_crc {
            return Err(Error::BadPng);
        }
        let data = &bytes[data_start..data_end];
        match &tag {
            b"IHDR" => {
                if data.len() != 13 {
                    return Err(Error::BadPng);
                }
                width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
                height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
                let depth = data[8];
                color_type = data[9];
                let interlace = data[12];
                if depth != 8 || !matches!(color_type, 2 | 6) || interlace != 0 {
                    return Err(Error::BadPng);
                }
                seen_ihdr = true;
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos = crc_end;
    }

    if !seen_ihdr || width == 0 || height == 0 {
        return Err(Error::BadPng);
    }
    let raw = flate::zlib_decompress(&idat).map_err(|_| Error::BadPng)?;
    let bpp: usize = if color_type == 6 { 4 } else { 3 };
    let stride = width.checked_mul(bpp).ok_or(Error::TooLarge)?;
    let expected = height.checked_mul(stride + 1).ok_or(Error::TooLarge)?;
    if raw.len() != expected {
        return Err(Error::BadPng);
    }

    let r = Rectangle::new(
        0,
        0,
        i32::try_from(width).map_err(|_| Error::TooLarge)?,
        i32::try_from(height).map_err(|_| Error::TooLarge)?,
    );
    let mut img = MemImage::new(r, Chan::RGBA32, false, 0)?;
    let mut prev_line = vec![0u8; stride];
    let mut cur_line = vec![0u8; stride];

    for y in 0..height {
        let row_off = y * (stride + 1);
        let filter = raw[row_off];
        let src = &raw[row_off + 1..row_off + 1 + stride];
        for i in 0..stride {
            let a = if i >= bpp { cur_line[i - bpp] } else { 0 };
            let b = prev_line[i];
            let c = if i >= bpp { prev_line[i - bpp] } else { 0 };
            cur_line[i] = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(a),
                2 => src[i].wrapping_add(b),
                3 => src[i].wrapping_add(a.midpoint(b)),
                4 => src[i].wrapping_add(paeth(a, b, c)),
                _ => return Err(Error::BadPng),
            };
        }
        for x in 0..width {
            let off = x * bpp;
            let px = if bpp == 4 {
                Rgba::new(cur_line[off], cur_line[off + 1], cur_line[off + 2], cur_line[off + 3])
            } else {
                Rgba::new(cur_line[off], cur_line[off + 1], cur_line[off + 2], 255)
            };
            img.pixels[y * width + x] = px;
        }
        core::mem::swap(&mut prev_line, &mut cur_line);
    }
    Ok(img)
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (ia, ib, ic) = (i32::from(a), i32::from(b), i32::from(c));
    let p = ia + ib - ic;
    let pa = (p - ia).abs();
    let pb = (p - ib).abs();
    let pc = (p - ic).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Encodes `img` as a binary PPM (`P6`) image.
#[must_use]
pub fn encode_ppm(img: &MemImage) -> Vec<u8> {
    let hdr = format!("P6\n{} {}\n255\n", img.width, img.height);
    let mut out = Vec::with_capacity(hdr.len() + img.width * img.height * 3);
    out.extend_from_slice(hdr.as_bytes());
    for px in &img.pixels {
        out.push(px.r);
        out.push(px.g);
        out.push(px.b);
    }
    out
}

/// Decodes a binary PPM (`P6`) image (as produced by QEMU QMP `screendump`).
pub fn decode_ppm(bytes: &[u8]) -> Result<MemImage, Error> {
    let mut pos = 0usize;
    let mut tokens: Vec<&str> = Vec::with_capacity(4);
    while tokens.len() < 4 {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if start == pos {
            return Err(Error::BadPpm);
        }
        let tok = core::str::from_utf8(&bytes[start..pos]).map_err(|_| Error::BadPpm)?;
        tokens.push(tok);
    }
    // Consume the single whitespace separator after maxval.
    if pos >= bytes.len() || !bytes[pos].is_ascii_whitespace() {
        return Err(Error::BadPpm);
    }
    pos += 1;
    if tokens[0] != "P6" {
        return Err(Error::BadPpm);
    }
    let width: usize = tokens[1].parse().map_err(|_| Error::BadPpm)?;
    let height: usize = tokens[2].parse().map_err(|_| Error::BadPpm)?;
    let maxval: u32 = tokens[3].parse().map_err(|_| Error::BadPpm)?;
    if maxval != 255 || width == 0 || height == 0 {
        return Err(Error::BadPpm);
    }
    let need = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(3))
        .ok_or(Error::TooLarge)?;
    let data = bytes.get(pos..pos + need).ok_or(Error::BadPpm)?;

    let r = Rectangle::new(
        0,
        0,
        i32::try_from(width).map_err(|_| Error::TooLarge)?,
        i32::try_from(height).map_err(|_| Error::TooLarge)?,
    );
    let mut img = MemImage::new(r, Chan::XRGB32, false, 0)?;
    for (px, chunk) in img.pixels.iter_mut().zip(data.as_chunks::<3>().0) {
        *px = Rgba::new(chunk[0], chunk[1], chunk[2], 255);
    }
    Ok(img)
}
