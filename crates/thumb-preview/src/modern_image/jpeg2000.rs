//! JPEG 2000 decoding and codestream consistency checks.

use super::*;

pub(super) fn decode_jpeg2000(data: &[u8]) -> Option<DynamicImage> {
    if !j2k_tlm_sot_consistent(data) {
        return None;
    }
    let format = openjp2::Format::detect(data).unwrap_or(openjp2::Format::J2k);
    // Header-only geometry check: sample buffers are sized from the SIZ
    // declaration (tiles are clipped to the image bounds), so an oversized
    // declaration must be rejected before decoding.
    let info = openjp2::Decoder::inspect(data, format).ok()?;
    if !preview_dimensions_supported(info.width, info.height) {
        return None;
    }
    let decoded = openjp2::Decoder::new(format)
        .ok()?
        .decode_slice(data)
        .ok()?;
    openjp2_to_dynamic(&decoded)
}

/// Convert decoded OpenJPEG component planes into the same `DynamicImage`
/// variants the previous JPEG 2000 decoder produced.
pub(super) fn openjp2_to_dynamic(image: &openjp2::Image) -> Option<DynamicImage> {
    let width = image.width as usize;
    let height = image.height as usize;
    let components = image.components.as_slice();
    let first = components.first()?;
    let pixels = first.width as usize * first.height as usize;
    if pixels != width * height
        || components
            .iter()
            .any(|c| c.width as usize * c.height as usize != pixels || c.data.len() != pixels)
    {
        return None;
    }
    // The decoder leaves colour transforms to the caller. Keep the previous
    // decoder's fail-closed behaviour for spaces we cannot convert faithfully.
    match image.color_space {
        openjp2::ColorSpace::Unknown
        | openjp2::ColorSpace::Srgb
        | openjp2::ColorSpace::Greyscale => {}
        _ => return None,
    }
    let max_precision = components
        .iter()
        .fold(0u32, |max, c| max.max(u32::from(c.precision.clamp(1, 31))));
    if max_precision > 16 {
        return None;
    }
    if max_precision <= 8 {
        let planes: Vec<Vec<u8>> = components.iter().map(|c| scale_u8(c, pixels)).collect();
        return match planes.as_slice() {
            [luma] => image::GrayImage::from_vec(width as u32, height as u32, luma.clone())
                .map(DynamicImage::ImageLuma8),
            [luma, alpha] => image::GrayAlphaImage::from_vec(
                width as u32,
                height as u32,
                luma.iter().zip(alpha).flat_map(|(l, a)| [*l, *a]).collect(),
            )
            .map(DynamicImage::ImageLumaA8),
            [r, g, b] => image::RgbImage::from_vec(
                width as u32,
                height as u32,
                r.iter()
                    .zip(g)
                    .zip(b)
                    .flat_map(|((r, g), b)| [*r, *g, *b])
                    .collect(),
            )
            .map(DynamicImage::ImageRgb8),
            [r, g, b, a] => image::RgbaImage::from_vec(
                width as u32,
                height as u32,
                r.iter()
                    .zip(g)
                    .zip(b)
                    .zip(a)
                    .flat_map(|(((r, g), b), a)| [*r, *g, *b, *a])
                    .collect(),
            )
            .map(DynamicImage::ImageRgba8),
            _ => None,
        };
    }
    let planes: Vec<Vec<u16>> = components.iter().map(|c| scale_u16(c, pixels)).collect();
    match planes.as_slice() {
        [luma] => image::ImageBuffer::from_vec(width as u32, height as u32, luma.clone())
            .map(DynamicImage::ImageLuma16),
        [luma, alpha] => image::ImageBuffer::from_vec(
            width as u32,
            height as u32,
            luma.iter().zip(alpha).flat_map(|(l, a)| [*l, *a]).collect(),
        )
        .map(DynamicImage::ImageLumaA16),
        [r, g, b] => image::ImageBuffer::from_vec(
            width as u32,
            height as u32,
            r.iter()
                .zip(g)
                .zip(b)
                .flat_map(|((r, g), b)| [*r, *g, *b])
                .collect(),
        )
        .map(DynamicImage::ImageRgb16),
        [r, g, b, a] => image::ImageBuffer::from_vec(
            width as u32,
            height as u32,
            r.iter()
                .zip(g)
                .zip(b)
                .zip(a)
                .flat_map(|(((r, g), b), a)| [*r, *g, *b, *a])
                .collect(),
        )
        .map(DynamicImage::ImageRgba16),
        _ => None,
    }
}

pub(super) fn scale_u8(component: &openjp2::ImageComponent, pixels: usize) -> Vec<u8> {
    // Only reached when every component has at most 8 bits. A 256-entry table
    // removes a runtime integer division per sample from this hot path; the
    // table entries are the same `(v * 255) / old_max` values as before.
    let prec = u32::from(component.precision.clamp(1, 8));
    let old_max = (1u32 << prec) - 1;
    let mut lut = [0u8; 256];
    for (value, entry) in lut.iter_mut().enumerate().take(old_max as usize + 1) {
        *entry = ((value * 255) / old_max as usize) as u8;
    }
    let offset = if component.signed {
        1i64 << (prec - 1)
    } else {
        0
    };
    let limit = i64::from(old_max);
    component.data[..pixels]
        .iter()
        .map(|&sample| lut[(i64::from(sample) + offset).clamp(0, limit) as usize])
        .collect()
}

pub(super) fn scale_u16(component: &openjp2::ImageComponent, pixels: usize) -> Vec<u16> {
    let prec = u32::from(component.precision.clamp(1, 31));
    let offset = if component.signed {
        1i64 << (prec - 1)
    } else {
        0
    };
    let old_max = (1i64 << prec) - 1;
    component.data[..pixels]
        .iter()
        .map(|&sample| {
            let v = (i64::from(sample) + offset).clamp(0, old_max);
            ((v * 65535) / old_max) as u16
        })
        .collect()
}

/// OSV-2025-219: unpatched OpenJPEG sizes a tile's tile-part index from the
/// number of TLM entries for that tile, then writes through the SOT's TPsot
/// without a bounds check. Reject that inconsistent pair in Rust before the
/// decoder is called. The parser keeps three explicit states: main header,
/// tile-part header (after SOT, before SOD), and between tile parts (after
/// SOD). Tile data is opaque; the only marker accepted there is the terminal
/// EOC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum J2kParseState {
    MainHeader,
    TilePartHeader,
    BetweenTileParts,
}

pub(super) fn j2k_tlm_sot_consistent(data: &[u8]) -> bool {
    let Some(codestream) = jpeg2000_codestream(data) else {
        return false;
    };
    if !codestream.starts_with(&[0xff, 0x4f]) {
        return false;
    }

    let mut pos = 2usize; // after SOC
    let mut state = J2kParseState::MainHeader;
    let mut tile_end = 0usize; // start of the next tile part or EOC
    let mut final_tile_part = false; // SOT declared Psot == 0
    let mut counts: HashMap<u32, u32> = HashMap::new();
    let mut entries_seen = 0u32;
    let mut saw_tlm = false;

    while pos < codestream.len() {
        if final_tile_part && state == J2kParseState::BetweenTileParts {
            // Psot == 0: SOD has been parsed, so everything up to the terminal
            // EOC is tile data and must not be interpreted as markers.
            return pos + 2 <= codestream.len()
                && codestream[codestream.len() - 2..] == [0xff, 0xd9];
        }
        if pos + 2 > codestream.len() {
            return false;
        }
        let marker = u16::from_be_bytes([codestream[pos], codestream[pos + 1]]);
        match marker {
            0xffd9 => {
                // EOC is terminal: only the between-tile-parts state may end
                // the codestream, and the marker must be its last two bytes.
                return state == J2kParseState::BetweenTileParts && pos + 2 == codestream.len();
            }
            0xff93 => {
                // SOD closes the tile-part header. Do not skip it silently:
                // even the final (Psot == 0) tile part must contain one.
                if state != J2kParseState::TilePartHeader {
                    return false;
                }
                let sod_end = pos + 2;
                if !final_tile_part && sod_end > tile_end {
                    return false;
                }
                state = J2kParseState::BetweenTileParts;
                pos = sod_end;
                if !final_tile_part {
                    if pos > tile_end || tile_end > codestream.len() {
                        return false;
                    }
                    pos = tile_end;
                }
                continue;
            }
            0xff4f => return false, // duplicate SOC
            _ => {}
        }
        // Between tile parts only the next SOT or the terminal EOC is valid.
        if state == J2kParseState::BetweenTileParts && marker != 0xff90 {
            return false;
        }
        if pos + 4 > codestream.len() {
            return false;
        }
        let length = usize::from(u16::from_be_bytes([
            codestream[pos + 2],
            codestream[pos + 3],
        ]));
        if length < 2 {
            return false;
        }
        let Some(end) = pos
            .checked_add(2)
            .and_then(|value| value.checked_add(length))
        else {
            return false;
        };
        let limit = if state == J2kParseState::TilePartHeader {
            tile_end
        } else {
            codestream.len()
        };
        if end > limit {
            return false;
        }

        match marker {
            0xff55 => {
                // TLM belongs to the main header. A malformed TLM fails the
                // whole codestream; it never waives the TPsot comparison.
                if state != J2kParseState::MainHeader
                    || !read_tlm(&codestream[pos + 4..end], &mut counts, &mut entries_seen)
                {
                    return false;
                }
                saw_tlm = true;
            }
            0xff90 => {
                // SOT: Lsot is fixed at 10, so the marker segment is 12 bytes.
                if length != 10 || final_tile_part {
                    return false;
                }
                let tile = u32::from(u16::from_be_bytes([
                    codestream[pos + 4],
                    codestream[pos + 5],
                ]));
                let psot = u32::from_be_bytes([
                    codestream[pos + 6],
                    codestream[pos + 7],
                    codestream[pos + 8],
                    codestream[pos + 9],
                ]);
                let tpsot = u32::from(codestream[pos + 10]);
                if saw_tlm && tpsot >= counts.get(&tile).copied().unwrap_or(0) {
                    return false;
                }
                if psot == 0 {
                    // A zero Psot declares the last tile-part; its tile data
                    // extends to EOC, but SOD is still parsed below.
                    final_tile_part = true;
                } else {
                    let Some(declared_end) = (pos as u64)
                        .checked_add(u64::from(psot))
                        .and_then(|value| usize::try_from(value).ok())
                    else {
                        return false;
                    };
                    if declared_end < end + 2 || declared_end > codestream.len() {
                        return false;
                    }
                    tile_end = declared_end;
                }
                state = J2kParseState::TilePartHeader;
            }
            _ => {}
        }
        pos = end;
    }

    // EOF is never a valid terminal marker, whatever state we stopped in.
    false
}

/// Counts TLM tile-part entries like unpatched OpenJPEG's `opj_j2k_read_tlm`:
/// ST selects the tile-index width, SP selects the Ptlm width, and ST == 0
/// uses a running entry counter as the tile index. False invalidates TLM.
/// That implicit value is a TILE index, not the one-byte TPsot tile-part index;
/// SOT's Isot is two bytes, so tail entries must keep their native indices
/// rather than being folded into tile 255.
pub(super) fn read_tlm(
    payload: &[u8],
    counts: &mut HashMap<u32, u32>,
    entries_seen: &mut u32,
) -> bool {
    if payload.len() < 2 {
        return false;
    }
    let stlm = payload[1];
    let st = (stlm >> 4) & 3;
    if st == 3 {
        return false;
    }
    let sp = (stlm >> 6) & 1;
    let entry_size = (usize::from(sp) + 1) * 2 + usize::from(st);
    let entries = &payload[2..];
    if entries.is_empty() || !entries.len().is_multiple_of(entry_size) {
        return false;
    }
    for entry in entries.chunks_exact(entry_size) {
        let tile = if st == 0 {
            *entries_seen
        } else {
            let mut tile = 0u32;
            for byte in &entry[..usize::from(st)] {
                tile = (tile << 8) | u32::from(*byte);
            }
            tile
        };
        let count = counts.entry(tile).or_insert(0);
        *count = count.saturating_add(1);
        *entries_seen = entries_seen.saturating_add(1);
    }
    true
}

/// Returns the raw J2K codestream, or the `jp2c` box payload of a JP2 file.
pub(super) fn jpeg2000_codestream(data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(&[0xff, 0x4f]) {
        return Some(data);
    }
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?);
        let kind = &data[pos + 4..pos + 8];
        let (header, end) = match size {
            0 => (8usize, data.len()),
            1 => {
                if pos + 16 > data.len() {
                    return None;
                }
                let large = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?);
                // XLBox counts the 16-byte extended box header itself.
                if large < 16 {
                    return None;
                }
                // XLBox is the full box size, header included.
                let box_size = usize::try_from(large).ok()?;
                (16usize, pos.checked_add(box_size)?)
            }
            size => {
                if size < 8 {
                    return None;
                }
                (8usize, (size as usize).checked_add(pos)?)
            }
        };
        if end > data.len() || end < pos + header {
            return None;
        }
        if kind == b"jp2c" {
            return Some(&data[pos + header..end]);
        }
        if size == 0 {
            break;
        }
        pos = end;
    }
    None
}
