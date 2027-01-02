use super::*;

fn decode_modern(data: &[u8]) -> Option<DynamicImage> {
    decode_bytes(data, PREVIEW_MAX_DIMENSION)
}

fn fixture_j2k() -> &'static [u8] {
    &include_bytes!("../../tests/fixtures/gray-1x1.jp2")[85..]
}

fn jp2_prefix() -> &'static [u8] {
    &include_bytes!("../../tests/fixtures/gray-1x1.jp2")[..77]
}

fn main_header(j2k: &[u8]) -> &[u8] {
    let sot = j2k
        .windows(2)
        .position(|bytes| bytes == [0xff, 0x90])
        .expect("fixture has no SOT");
    &j2k[..sot]
}

fn boxed_jp2(codestream: &[u8]) -> Vec<u8> {
    let mut file = jp2_prefix().to_vec();
    let size = 8u32 + u32::try_from(codestream.len()).unwrap();
    file.extend_from_slice(&size.to_be_bytes());
    file.extend_from_slice(b"jp2c");
    file.extend_from_slice(codestream);
    file
}

fn extended_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut bytes = 1u32.to_be_bytes().to_vec();
    bytes.extend_from_slice(kind);
    bytes.extend_from_slice(&(16u64 + u64::try_from(payload.len()).unwrap()).to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn sot_segment(tile: u16, psot: u32, tpsot: u8, tnsot: u8) -> [u8; 12] {
    let mut segment = [0u8; 12];
    segment[..2].copy_from_slice(&[0xff, 0x90]);
    segment[2..4].copy_from_slice(&10u16.to_be_bytes());
    segment[4..6].copy_from_slice(&tile.to_be_bytes());
    segment[6..10].copy_from_slice(&psot.to_be_bytes());
    segment[10] = tpsot;
    segment[11] = tnsot;
    segment
}

fn tile_part(tile: u16, tpsot: u8, tnsot: u8, data: &[u8]) -> Vec<u8> {
    let psot = u32::try_from(12 + 2 + data.len()).unwrap();
    let mut part = sot_segment(tile, psot, tpsot, tnsot).to_vec();
    part.extend_from_slice(&[0xff, 0x93]);
    part.extend_from_slice(data);
    part
}

fn final_tile_part(tile: u16, tpsot: u8, data: &[u8]) -> Vec<u8> {
    let mut part = sot_segment(tile, 0, tpsot, 1).to_vec();
    part.extend_from_slice(&[0xff, 0x93]);
    part.extend_from_slice(data);
    part
}

fn synthetic_codestream(
    main_extra: &[u8],
    parts: &[Vec<u8>],
    final_part: Option<&[u8]>,
) -> Vec<u8> {
    let mut codestream = main_header(fixture_j2k()).to_vec();
    codestream.extend_from_slice(main_extra);
    for part in parts {
        codestream.extend_from_slice(part);
    }
    if let Some(part) = final_part {
        codestream.extend_from_slice(part);
    }
    codestream.extend_from_slice(&[0xff, 0xd9]);
    codestream
}

fn tlm_st1(tile: u8, ptlm: u16) -> [u8; 9] {
    let mut marker = [0u8; 9];
    marker[..4].copy_from_slice(&[0xff, 0x55, 0x00, 0x07]);
    marker[4] = 0x00; // Ztlm
    marker[5] = 0x10; // ST=1, SP=0
    marker[6] = tile;
    marker[7..].copy_from_slice(&ptlm.to_be_bytes());
    marker
}

fn tlm_implicit(entries: usize) -> Vec<u8> {
    let mut marker = vec![0xff, 0x55];
    marker.extend_from_slice(&u16::try_from(2 + 2 + entries * 2).unwrap().to_be_bytes());
    marker.extend_from_slice(&[0x00, 0x00]); // Ztlm, ST=0/SP=0
    for _ in 0..entries {
        marker.extend_from_slice(&15u16.to_be_bytes());
    }
    marker
}

/// Adds one TLM entry for tile 0 to the fixture's main header and sets
/// the SOT's TPsot. Ptlm is the fixture's Psot (15 bytes).
fn fixture_with_tlm(tpsot: u8) -> Vec<u8> {
    let jp2 = include_bytes!("../../tests/fixtures/gray-1x1.jp2");
    let j2k = &jp2[85..]; // Payload of the fixture's jp2c box.
    let sot = j2k
        .windows(2)
        .position(|marker| marker == [0xff, 0x90])
        .unwrap_or(0);
    assert!(sot > 0, "fixture has no SOT marker");
    let ptlm = u16::from_be_bytes([j2k[sot + 8], j2k[sot + 9]]);

    let mut codestream = Vec::with_capacity(j2k.len() + 9);
    codestream.extend_from_slice(&j2k[..sot]);
    // ST=1 (one-byte tile index), SP=0 (two-byte Ptlm), one entry.
    codestream.extend_from_slice(&[0xff, 0x55, 0x00, 0x07, 0x00, 0x10, 0x00]);
    codestream.extend_from_slice(&ptlm.to_be_bytes());
    codestream.extend_from_slice(&j2k[sot..]);
    // Nine bytes of TLM were inserted before SOT; TPsot is 10 bytes
    // after the SOT marker.
    codestream[sot + 9 + 10] = tpsot;

    let mut wrapped = Vec::with_capacity(jp2.len() + 9);
    wrapped.extend_from_slice(&jp2[..77]);
    wrapped.extend_from_slice(&((8 + codestream.len()) as u32).to_be_bytes());
    wrapped.extend_from_slice(b"jp2c");
    wrapped.extend_from_slice(&codestream);
    wrapped
}

#[test]
fn detects_all_container_signatures() {
    assert_eq!(
        detect(&[0xff, 0x4f, 0xff, 0x51]),
        Some(ModernFormat::Jpeg2000)
    );
    assert_eq!(detect(&[0xff, 0x0a]), Some(ModernFormat::JpegXl));
    assert_eq!(
        detect(&[b'I', b'I', 0xbc, 0x01]),
        Some(ModernFormat::JpegXr)
    );
    // Big-endian JXR signature is unsupported; routing it to the native
    // decoder caused an ASan stack-buffer-overflow in image_sniff.
    assert_eq!(detect(&[b'M', b'M', 0x01, 0xbc]), None);

    let mut heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".to_vec();
    heic.resize(32, 0);
    assert_eq!(detect(&heic), Some(ModernFormat::Heic));
}

#[test]
fn decodes_heic_through_iris_entry_point() {
    // This 64x64 flat-red HEIC is the upstream 0.2.0 fixture: a limited-range
    // BT.709 sample with a `colr` box. It exercises Iris's whole HEIC path,
    // not just a direct call into heif-oxide.
    let image = decode_modern(include_bytes!("../../tests/fixtures/flat_red_64.heic"))
        .expect("HEIC fixture should decode through Iris");
    let rgba = image.to_rgba8();
    assert_eq!(rgba.dimensions(), (64, 64));
    for (x, y, pixel) in rgba.enumerate_pixels() {
        assert_eq!(pixel.0, [254, 0, 0, 255], "pixel at ({x}, {y})");
    }
}

#[test]
fn heic_uses_sufficient_embedded_thumbnail_and_falls_back_for_larger_hint() {
    let bytes = include_bytes!("../../tests/fixtures/blue_primary_red_thumbnail.heic");

    let thumbnail = decode_bytes(bytes, 64)
        .expect("embedded HEIC thumbnail")
        .to_rgb8();
    assert_eq!(thumbnail.get_pixel(32, 32).0, [254, 0, 0]);

    let primary = decode_bytes(bytes, 65)
        .expect("full HEIC fallback")
        .to_rgb8();
    let pixel = primary.get_pixel(32, 32).0;
    assert!(
        pixel[2] > 200 && pixel[0] < 20,
        "expected blue primary, got {pixel:?}"
    );
}

#[test]
fn unsupported_jpeg2000_color_spaces_stay_rejected() {
    let component = openjp2::ImageComponent::new(1, 1, 8, false, vec![128]).unwrap();
    for color_space in [
        openjp2::ColorSpace::Sycc,
        openjp2::ColorSpace::Eycc,
        openjp2::ColorSpace::Cmyk,
    ] {
        let image = openjp2::Image::new(1, 1, color_space, vec![component.clone()]).unwrap();
        assert!(openjp2_to_dynamic(&image).is_none());
    }
}

#[test]
fn signed_jpeg2000_components_are_offset_before_scaling() {
    let component =
        openjp2::ImageComponent::new(5, 1, 8, true, vec![-128, -64, 0, 64, 127]).unwrap();
    let image = openjp2::Image::new(5, 1, openjp2::ColorSpace::Greyscale, vec![component]).unwrap();
    let decoded = openjp2_to_dynamic(&image).unwrap().to_luma8();
    assert_eq!(decoded.as_raw(), &[0, 64, 128, 192, 255]);
}

#[test]
fn paired_jpeg2000_fixture_decodes_to_the_pinned_pixels() {
    use sha2::{Digest, Sha256};
    let rgb = image::RgbImage::from_fn(256, 256, |x, y| image::Rgb([x as u8, y as u8, 128]));
    let parameters = jpeg2k::EncodeParameters::new().comment("Iris paired J2K fixture v1");
    let bytes = jpeg2k::Image::from_dynamic_image(&DynamicImage::ImageRgb8(rgb))
        .encode_jp2(parameters)
        .expect("encode fixture");
    assert_eq!(bytes.len(), 393);
    assert_eq!(
        Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        "e44d3480025d87433287c64775c0486cc2e6f7369c6df5b8a249d89f6d2a2caa"
    );
    let decoded = decode_modern(&bytes).expect("decode fixture").to_rgba8();
    assert_eq!(
        Sha256::digest(decoded.as_raw())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
        "108e5ed8cc1a6a83fa1c6dbdd5769596912fde8e3ccc4fd4136546dfbc455440"
    );
}

#[test]
fn decodes_jpeg2000_preview() {
    // Generated with ImageMagick: -size 1x1 xc:'#808080' -colorspace Gray -depth 8 -strip.
    let jp2 = include_bytes!("../../tests/fixtures/gray-1x1.jp2");
    let j2k = &jp2[85..]; // Payload of the fixture's jp2c box.
    for bytes in [jp2.as_slice(), j2k] {
        let decoded = decode_modern(bytes).expect("JPEG 2000 preview").to_luma8();
        assert_eq!(decoded.dimensions(), (1, 1));
        assert_eq!(decoded.as_raw(), &[128]);
    }
}

#[test]
fn declared_jpeg2000_geometry_is_bounded_before_decode() {
    let mut oversized = fixture_j2k().to_vec();
    let siz = oversized
        .windows(2)
        .position(|bytes| bytes == [0xff, 0x51])
        .expect("fixture has no SIZ");
    // marker(2) Lsiz(2) Rsiz(2) Xsiz(4) Ysiz(4) XOsiz(4) YOsiz(4) XTsiz(4):
    // the fixture origin is (0, 0) and one tile spans the image.
    let width = (PREVIEW_MAX_DIMENSION + 1).to_be_bytes();
    oversized[siz + 6..siz + 10].copy_from_slice(&width);
    oversized[siz + 22..siz + 26].copy_from_slice(&width);
    let info = openjp2::Decoder::inspect(&oversized, openjp2::Format::J2k).expect("header");
    assert_eq!(info.width, PREVIEW_MAX_DIMENSION + 1);
    assert!(decode_modern(&oversized).is_none());
}

#[test]
fn rejects_truncated_jpeg2000_codestream() {
    // Recognizable SOC and SIZ markers, but the SIZ segment is missing.
    assert!(decode_modern(&[0xff, 0x4f, 0xff, 0x51]).is_none());
}

#[test]
fn tlm_sot_inconsistency_is_rejected_before_decode() {
    // TLM lists one tile-part for tile 0, but SOT claims TPsot=1.
    let jp2 = fixture_with_tlm(1);
    assert!(!j2k_tlm_sot_consistent(&jp2));
    assert!(decode_modern(&jp2).is_none());
    // The same fixture with TPsot=0 differs only in that byte.
    assert!(j2k_tlm_sot_consistent(&fixture_with_tlm(0)));
}

#[test]
fn tlm_sot_consistent_pair_is_accepted() {
    let jp2 = fixture_with_tlm(0);
    assert!(j2k_tlm_sot_consistent(&jp2));
    let decoded = decode_modern(&jp2).expect("TLM fixture decodes").to_luma8();
    assert_eq!(decoded.dimensions(), (1, 1));
    assert_eq!(decoded.as_raw(), &[128]);
}

#[test]
fn tlm_absent_codestream_is_preserved() {
    let jp2 = include_bytes!("../../tests/fixtures/gray-1x1.jp2");
    assert!(j2k_tlm_sot_consistent(jp2));
    assert!(j2k_tlm_sot_consistent(&jp2[85..]));
}

#[test]
fn tlm_marker_length_overrun_is_rejected() {
    let jp2 = include_bytes!("../../tests/fixtures/gray-1x1.jp2");
    let mut j2k = jp2[85..].to_vec();
    // TLM at offset 45 with LTLM claiming more bytes than remain before SOT.
    j2k.splice(45..45, [0xff, 0x55, 0x7f, 0xff]);
    assert!(!j2k_tlm_sot_consistent(&j2k));
}

#[test]
fn extended_box_before_jp2c_selects_exact_payload() {
    let j2k = fixture_j2k();
    let mut file = jp2_prefix().to_vec();
    file.extend_from_slice(&extended_box(b"free", &[0xaa, 0xbb, 0xcc]));
    let payload_offset = file.len() + 16;
    file.extend_from_slice(&extended_box(b"jp2c", j2k));
    assert_eq!(jpeg2000_codestream(&file), Some(j2k));
    assert_eq!(&file[payload_offset..payload_offset + j2k.len()], j2k);
    assert!(j2k_tlm_sot_consistent(&file));
    assert_eq!(j2k_tlm_sot_consistent(&file), j2k_tlm_sot_consistent(j2k));
}

#[test]
fn terminal_extended_jp2c_selects_exact_payload() {
    let j2k = fixture_j2k();
    let mut file = jp2_prefix().to_vec();
    let payload_offset = file.len() + 16;
    file.extend_from_slice(&extended_box(b"jp2c", j2k));
    assert_eq!(jpeg2000_codestream(&file), Some(j2k));
    assert_eq!(&file[payload_offset..], j2k);
    assert!(j2k_tlm_sot_consistent(&file));
    assert_eq!(j2k_tlm_sot_consistent(&file), j2k_tlm_sot_consistent(j2k));
}

#[test]
fn extended_jp2c_followed_by_another_box_selects_exact_payload() {
    let j2k = fixture_j2k();
    let mut file = jp2_prefix().to_vec();
    let payload_offset = file.len() + 16;
    file.extend_from_slice(&extended_box(b"jp2c", j2k));
    file.extend_from_slice(&8u32.to_be_bytes());
    file.extend_from_slice(b"free");
    assert_eq!(jpeg2000_codestream(&file), Some(j2k));
    assert_eq!(&file[payload_offset..payload_offset + j2k.len()], j2k);
    assert!(j2k_tlm_sot_consistent(&file));
    assert_eq!(j2k_tlm_sot_consistent(&file), j2k_tlm_sot_consistent(j2k));
}

#[test]
fn extended_box_with_xlbox_below_header_is_rejected() {
    let mut file = jp2_prefix().to_vec();
    file.extend_from_slice(&1u32.to_be_bytes());
    file.extend_from_slice(b"jp2c");
    file.extend_from_slice(&15u64.to_be_bytes());
    file.extend_from_slice(fixture_j2k());
    assert!(jpeg2000_codestream(&file).is_none());
    assert!(!j2k_tlm_sot_consistent(&file));
}

#[test]
fn tlm_synthetic_multi_tile_and_multi_tile_part_headers_are_accepted() {
    let parts = vec![
        tile_part(0, 0, 2, &[0x80]),
        tile_part(1, 0, 1, &[0x81]),
        tile_part(1, 1, 1, &[0x82]),
    ];
    let raw = synthetic_codestream(&[], &parts, None);
    assert!(j2k_tlm_sot_consistent(&raw));
    let boxed = boxed_jp2(&raw);
    assert_eq!(jpeg2000_codestream(&boxed), Some(raw.as_slice()));
    assert!(j2k_tlm_sot_consistent(&boxed));
    // These synthetic tile parts reuse the decodable 1x1 fixture's main
    // header: SIZ still declares one tile and the packet bytes are copied
    // from that single tile. Isot=1 and repeated parts therefore disagree
    // with the declared tile grid, so jpeg2k rejects them. Only the
    // byte-level guard is under test here.
    assert!(decode_modern(&raw).is_none());
}

#[test]
fn tlm_split_valid_marker_entries_still_gate_tpsot() {
    let mut main_extra = Vec::new();
    main_extra.extend_from_slice(&tlm_st1(0, 15));
    main_extra.extend_from_slice(&tlm_st1(0, 15));
    let parts = vec![tile_part(0, 0, 2, &[0x80]), tile_part(0, 1, 2, &[0x80])];
    let accepted = synthetic_codestream(&main_extra, &parts, None);
    assert!(j2k_tlm_sot_consistent(&accepted));

    let rejected = synthetic_codestream(&main_extra, &[tile_part(0, 2, 1, &[0x80])], None);
    assert!(!j2k_tlm_sot_consistent(&rejected));
}

#[test]
fn tlm_malformed_marker_is_rejected_without_waiving_comparison() {
    // Each variant fails `read_tlm`; the old guard cleared its counts and
    // then accepted an out-of-range TPsot instead of rejecting the input.
    let bad_markers: [&[u8]; 3] = [
        &[0xff, 0x55, 0x00, 0x06, 0x00, 0x30, 0x00, 0x00], // ST=3
        &[0xff, 0x55, 0x00, 0x05, 0x00, 0x10, 0x00],       // partial entry
        &[0xff, 0x55, 0x00, 0x04, 0x00, 0x10],             // no entries
    ];
    for marker in bad_markers {
        let mut main_extra = marker.to_vec();
        main_extra.extend_from_slice(&tlm_st1(0, 15)); // a later valid TLM
        let codestream = synthetic_codestream(&main_extra, &[tile_part(0, 1, 1, &[0x80])], None);
        assert!(!j2k_tlm_sot_consistent(&codestream));
        assert!(decode_modern(&codestream).is_none());
    }
}

#[test]
fn tlm_implicit_indices_remain_faithful_for_tile_255() {
    // ST=0 assigns entry N to tile N: 257 entries give tile 255 exactly
    // one entry, so TPsot=1 must be rejected rather than folded into a
    // saturated tail count. The same holds with further tail entries.
    for entries in [257, 300] {
        let main_extra = tlm_implicit(entries);
        let accepted = synthetic_codestream(&main_extra, &[tile_part(255, 0, 1, &[0x80])], None);
        assert!(j2k_tlm_sot_consistent(&accepted));
        let rejected = synthetic_codestream(&main_extra, &[tile_part(255, 1, 1, &[0x80])], None);
        assert!(!j2k_tlm_sot_consistent(&rejected));
    }
}

#[test]
fn tlm_final_zero_psot_tile_part_requires_sod_and_terminal_eoc() {
    let final_part = final_tile_part(0, 0, &[0x80, 0x81]);
    let accepted = synthetic_codestream(&[], &[], Some(&final_part));
    assert!(j2k_tlm_sot_consistent(&accepted));
    let boxed = boxed_jp2(&accepted);
    assert!(j2k_tlm_sot_consistent(&boxed));

    let mut trailing = accepted.clone();
    trailing.push(0x00); // bytes after EOC are not a valid end boundary
    assert!(!j2k_tlm_sot_consistent(&trailing));

    let mut missing_sod = main_header(fixture_j2k()).to_vec();
    missing_sod.extend_from_slice(&sot_segment(0, 0, 0, 1));
    missing_sod.extend_from_slice(&[0x80, 0xff, 0xd9]);
    assert!(!j2k_tlm_sot_consistent(&missing_sod));

    let mut eoc_in_header = main_header(fixture_j2k()).to_vec();
    eoc_in_header.extend_from_slice(&sot_segment(0, 30, 0, 1));
    eoc_in_header.extend_from_slice(&[0xff, 0x5c, 0x00, 0x04, 0x40, 0x40]);
    eoc_in_header.extend_from_slice(&[0xff, 0xd9, 0xff, 0x93, 0x80]);
    assert!(!j2k_tlm_sot_consistent(&eoc_in_header));
}

#[test]
fn tlm_eof_is_never_a_success_boundary() {
    let header = main_header(fixture_j2k());
    assert!(!j2k_tlm_sot_consistent(header)); // EOF in main header
    let mut main_eoc = header.to_vec();
    main_eoc.extend_from_slice(&[0xff, 0xd9]); // EOC with no tile part
    assert!(!j2k_tlm_sot_consistent(&main_eoc));

    let mut open_header = header.to_vec();
    open_header.extend_from_slice(&sot_segment(0, 15, 0, 1));
    assert!(!j2k_tlm_sot_consistent(&open_header)); // EOF after SOT
    let mut eoc_after_sot = open_header.clone();
    eoc_after_sot.extend_from_slice(&[0xff, 0xd9]);
    assert!(!j2k_tlm_sot_consistent(&eoc_after_sot));

    let part = tile_part(0, 0, 1, &[0x80]);
    let full = synthetic_codestream(&[], std::slice::from_ref(&part), None);
    assert!(j2k_tlm_sot_consistent(&full));
    assert!(!j2k_tlm_sot_consistent(&full[..full.len() - 2])); // no EOC
    let mut after_sod = header.to_vec();
    after_sod.extend_from_slice(&part);
    assert!(!j2k_tlm_sot_consistent(&after_sod)); // EOF after SOD, no EOC
    after_sod.push(0x00); // stray byte where EOC is required
    assert!(!j2k_tlm_sot_consistent(&after_sod));
}

#[test]
fn does_not_confuse_avif_with_heic() {
    let avif = b"\0\0\0\x18ftypavif\0\0\0\0mif1avif";
    assert_eq!(detect(avif), Some(ModernFormat::Avif));
}

#[test]
fn detects_compatible_brand_in_extended_ftyp_box() {
    let avif = b"\0\0\0\x01ftyp\0\0\0\0\0\0\0\x20mif1\0\0\0\0avifmif1";
    assert_eq!(detect(avif), Some(ModernFormat::Avif));
}

/// A one-item HEIC with an `ispe` declaration and a dummy `hvc1` payload.
/// The payload is never decoded: a pixel-limit rejection happens first.
fn heic_with_ispe(width: u32, height: u32) -> Vec<u8> {
    fn bmff(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }
    fn full(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
        let mut inner = vec![version, 0, 0, 0]; // flags = 0
        inner.extend_from_slice(body);
        bmff(kind, &inner)
    }

    let ftyp = bmff(b"ftyp", b"heic\0\0\0\0heic");
    let payload = [0u8; 8];
    let meta = |offset: u32| {
        let pitm = full(b"pitm", 0, &1u16.to_be_bytes());
        let mut infe_body = 1u16.to_be_bytes().to_vec(); // item id
        infe_body.extend_from_slice(&0u16.to_be_bytes()); // protection index
        infe_body.extend_from_slice(b"hvc1");
        infe_body.push(0); // empty item name
        let mut iinf_body = 1u16.to_be_bytes().to_vec(); // entry count
        iinf_body.extend_from_slice(&full(b"infe", 2, &infe_body));
        let iinf = full(b"iinf", 0, &iinf_body);

        let mut iloc_body = vec![0x44, 0]; // 4-byte offsets and lengths
        iloc_body.extend_from_slice(&1u16.to_be_bytes()); // item count
        iloc_body.extend_from_slice(&1u16.to_be_bytes()); // item id
        iloc_body.extend_from_slice(&0u16.to_be_bytes()); // data reference
        iloc_body.extend_from_slice(&1u16.to_be_bytes()); // extent count
        iloc_body.extend_from_slice(&offset.to_be_bytes());
        iloc_body.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let iloc = full(b"iloc", 0, &iloc_body);

        let mut ispe_body = width.to_be_bytes().to_vec();
        ispe_body.extend_from_slice(&height.to_be_bytes());
        let mut iprp_body = bmff(b"ipco", &full(b"ispe", 0, &ispe_body));
        let mut ipma_body = 1u32.to_be_bytes().to_vec(); // entry count
        ipma_body.extend_from_slice(&1u16.to_be_bytes()); // item id
        ipma_body.push(1); // property count
        ipma_body.push(0x80 | 1); // essential ispe at index 1
        iprp_body.extend_from_slice(&full(b"ipma", 0, &ipma_body));
        let iprp = bmff(b"iprp", &iprp_body);

        let mut meta_body = pitm;
        meta_body.extend_from_slice(&iinf);
        meta_body.extend_from_slice(&iloc);
        meta_body.extend_from_slice(&iprp);
        full(b"meta", 0, &meta_body)
    };
    let mdat_start = ftyp.len() + meta(0).len() + 8;
    let mut file = ftyp;
    file.extend_from_slice(&meta(mdat_start as u32));
    file.extend_from_slice(&bmff(b"mdat", &payload));
    file
}

#[test]
fn heic_ispe_above_preview_ceiling_is_rejected_before_hevc_decode() {
    let bytes = heic_with_ispe(20_000, 20_000);
    assert_eq!(detect(&bytes), Some(ModernFormat::Heic));
    assert!(decode_heic(&bytes, PREVIEW_MAX_DIMENSION).is_none());
    // The declaration itself is the rejection reason; the dummy hvc1
    // payload cannot reach the HEVC decoder.
    assert!(matches!(
        heif_oxide::decode_bytes_with(&bytes, &heic_limits()),
        Err(heif_oxide::HeifError::ImageTooLarge {
            width: 20_000,
            height: 20_000,
            max_pixels: 100_000_000,
        })
    ));
}

#[test]
fn jpeg_xr_decoder_releases_after_failed_initialization() {
    // Iris-owned accounting guard: the facade counts both parse and decode
    // sessions, including the failure path, so an invalid header cannot
    // leave unfinished work behind. Released jxr owns its own Rust
    // allocations; there is no C decoder to Release any more.
    let (started_before, finished_before) = jpegxr::decoder_counts();
    let result = jpegxr::Preview::parse(&[0u8; 2]);
    assert!(result.is_err(), "invalid input must fail closed");
    let (started_after, finished_after) = jpegxr::decoder_counts();
    assert!(
        started_after > started_before,
        "invalid input did not start a counted session"
    );
    assert_eq!(
        started_after - started_before,
        finished_after - finished_before,
        "session started during failed initialization was not finished"
    );
}

#[test]
fn jxr_sample_fixture_decodes_to_pinned_thumbnails() {
    use sha2::{Digest, Sha256};
    let hex = |bytes: &[u8]| {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let sample = include_bytes!("../../tests/fixtures/panel-hdr.jxr");
    assert_eq!(sample.len(), 17_287);
    assert_eq!(
        hex(sample),
        "ea358a1d7d69ae1119bb6c99aa51717bc0995ae3dfdcf94fec3ca8bc85ed0b85"
    );
    let decoded = decode_modern(sample)
        .expect("JPEG XR fixture preview")
        .to_rgba8();
    assert_eq!(decoded.dimensions(), (3440, 1440));
    assert_eq!(
        hex(decoded.as_raw()),
        "3f576a7860eea7bd3a9bbfadef0743e4d0401f9732c000b0dc791afee0e758c6"
    );
    // These three hints were checked against the retired vendored decoder:
    // released jxr produced byte-identical tone-mapped thumbnails.
    for (hint, expected) in [
        (
            128usize,
            "0a182a88ffcf20dcc892515a01db9af1a707814b982b9c21e1d9b3b4b203ceef",
        ),
        (
            256usize,
            "50305cea98c5f6e54be85caf11f04ca853e900d6582b7d14203d8b84677db855",
        ),
        (
            1280usize,
            "d2d11192862d5664fdda94938550b0f2dc645e1ad0eefeb54adc3e9042572e04",
        ),
    ] {
        let thumbnail = image::DynamicImage::ImageRgba8(decoded.clone())
            .thumbnail(hint as u32, hint as u32)
            .to_rgba8();
        assert_eq!(hex(thumbnail.as_raw()), expected, "thumbnail hint {hint}");
    }
}

#[test]
fn preview_dimension_cap_rejects_oversized_declarations() {
    assert!(preview_dimensions_supported(1, 1));
    assert!(preview_dimensions_supported(PREVIEW_MAX_DIMENSION, 1));
    assert!(preview_dimensions_supported(12_000, 10_000)); // exactly 120M pixels
    assert!(!preview_dimensions_supported(0, 1));
    assert!(!preview_dimensions_supported(1, 0));
    assert!(!preview_dimensions_supported(PREVIEW_MAX_DIMENSION + 1, 1));
    assert!(!preview_dimensions_supported(1, PREVIEW_MAX_DIMENSION + 1));
    assert!(!preview_dimensions_supported(u32::MAX, u32::MAX));
    assert!(!preview_dimensions_supported(12_000, 11_000)); // 132M pixels
}

#[test]
fn jxl_header_only_input_with_huge_dimensions_is_rejected() {
    // Fuzz input from image_sniff: the header declares 182151x182151, which
    // made JXL rendering try to allocate ~99 GB before the dimension guard.
    let header = [0xff, 0x0a, 0x34, 0x3c, 0x36, 0x05];
    assert!(decode_jpeg_xl(&header).is_none());
    let decoder = jxl_oxide::integration::JxlDecoder::new(std::io::Cursor::new(header))
        .expect("the fuzz header itself is parseable");
    assert!(
        image::ImageDecoder::total_bytes(&decoder) > JXL_MAX_ALLOC_BYTES,
        "output buffer guard must also reject this header"
    );
}

#[test]
fn jxl_byte_guard_rejects_large_output_within_dimension_caps() {
    // Header-only input declaring 10000x10000 float RGBA. Dimensions stay
    // inside both preview caps, but image would allocate 1.6 GiB for the
    // output buffer, so only the total_bytes() guard can reject it.
    let header = [0xff, 0x0a, 0x7c, 0x38, 0x21, 0xe4, 0x54, 0x02];
    let decoder = jxl_oxide::integration::JxlDecoder::new(Cursor::new(header))
        .expect("the crafted header is parseable");
    let (width, height) = image::ImageDecoder::dimensions(&decoder);
    assert!(preview_dimensions_supported(width, height));
    assert_eq!(
        image::ImageDecoder::color_type(&decoder),
        image::ColorType::Rgba32F,
        "16 bytes per pixel is the output-buffer case the guard bounds"
    );
    let total_bytes = image::ImageDecoder::total_bytes(&decoder);
    assert!(total_bytes > JXL_MAX_ALLOC_BYTES);
    assert_eq!(
        jxl_preallocation_allowed(width, height, total_bytes),
        Err(JxlPreallocationRejection::OutputBuffer),
        "the byte guard must reject this header independently of dimensions"
    );
    assert!(decode_jpeg_xl(&header).is_none());
}

#[test]
fn preview_dimension_cap_rejects_jxl_oom_dimensions() {
    assert!(!preview_dimensions_supported(182_151, 182_151));
    assert!(preview_dimensions_supported(4_000, 3_000));
}

#[test]
fn jxl_alloc_cap_is_finite_and_nonzero() {
    const {
        assert!(JXL_MAX_ALLOC_BYTES > 0);
        assert!(JXL_MAX_ALLOC_BYTES < u64::MAX);
        assert!(JXL_MAX_ALLOC_BYTES >= PREVIEW_MAX_PIXELS * 4);
    }
    let usable_alloc = usize::try_from(JXL_MAX_ALLOC_BYTES).unwrap();
    assert!(usable_alloc > 0 && usable_alloc < usize::MAX);
}

#[test]
fn scale_u8_matches_division_for_eight_bit_samples() {
    for precision in 1..=8u8 {
        let max = (1i64 << precision) - 1;
        for signed in [false, true] {
            let low = if signed {
                -(1i64 << (precision - 1))
            } else {
                0
            };
            let high = if signed {
                (1i64 << (precision - 1)) - 1
            } else {
                max
            };
            let samples: Vec<i32> = std::iter::once(low - 1)
                .chain(low..=high)
                .chain(std::iter::once(high + 1))
                .map(|value| value as i32)
                .collect();
            let component = openjp2::ImageComponent {
                width: samples.len() as u32,
                height: 1,
                dx: 1,
                dy: 1,
                precision,
                signed,
                data: samples.clone(),
            };
            let offset = if signed { 1i64 << (precision - 1) } else { 0 };
            let expected: Vec<u8> = samples
                .iter()
                .map(|&sample| {
                    let value = (i64::from(sample) + offset).clamp(0, max);
                    ((value * 255) / max) as u8
                })
                .collect();
            assert_eq!(
                scale_u8(&component, samples.len()),
                expected,
                "precision {precision}, signed {signed}"
            );
        }
    }
}

#[test]
fn unpremultiplies_jpeg_xr_alpha() {
    let mut pixels = [64, 32, 16, 128, 20, 30, 40, 255];
    unpremultiply_rgba(&mut pixels);
    assert_eq!(pixels, [128, 64, 32, 128, 20, 30, 40, 255]);
}
/// Bounded JPEG 2000 decoder parity matrix (issue wi_8b9d4cb rev2).
///
/// Provenance: the previous decoder was `jpeg2k 0.10.1` with the
/// `openjpeg-sys 1.0.12` C-OpenJPEG backend (removed in commit `7d0b311`
/// "Replace OpenJPEG C decoder with pure-Rust openjp2 backend"). The
/// production route under test is `decode_bytes` -> TLM/SOT guard ->
/// `openjpeg2-pure-rs 0.1.1` (workspace alias `openjp2`) -> scaling in
/// `openjp2_to_dynamic`. Fixtures are encoded in-test by the dev-only
/// `jpeg2k 0.11.0` -> `openjp2 0.7.2` backend with default (lossless
/// reversible 5-3, `num_resolutions(2)` for the 4x3 size) parameters.
///
/// Limitation (read before extending any parity claim): the ENCODER here
/// is single-source, so fixture generation is circular by construction;
/// no golden outputs from the retired C decoder survive in-tree to compare
/// against. What IS independently verified: the same fixture bytes decode
/// to byte-identical pixels under (a) ffmpeg's native `jpeg2000` decoder
/// (`ffmpeg -hide_banner -h decoder=jpeg2000`, exact on all six cases via
/// `-pix_fmt gray/rgb24/rgba/gray16le/rgb48le/ya8`) and (b) ImageMagick
/// `magick identify/convert` (JP2 2.5.3 delegate: correct size/depth on
/// all six, exact gray8 pixels). Both checks were run offline in the
/// sandbox at the time of writing; they are not re-run by this test.
/// This test asserts the production decoder reproduces the source pixels
/// exactly, so any future decoder change fails loudly. It establishes
/// parity only for this bounded matrix, never general JPEG 2000 parity.
///
/// Coverage matrix (4x3, lossless, exact round-trip):
/// gray8->Luma8, rgb8->Rgb8, rgba8->Rgba8, gray16->Luma16,
/// rgb16->Rgb16, luma+alpha8->LumaA8.
#[test]
fn bounded_jpeg2000_parity_matrix_pins_decoder_outputs() {
    let cases: Vec<(&str, DynamicImage, &str)> = vec![
        (
            "gray8",
            DynamicImage::ImageLuma8(image::GrayImage::from_fn(4, 3, |x, y| {
                image::Luma([(x * 64 + y * 16) as u8])
            })),
            "Luma8",
        ),
        (
            "rgb8",
            DynamicImage::ImageRgb8(image::RgbImage::from_fn(4, 3, |x, y| {
                image::Rgb([(x * 64) as u8, (y * 80) as u8, 128])
            })),
            "Rgb8",
        ),
        (
            "rgba8",
            DynamicImage::ImageRgba8(image::RgbaImage::from_fn(4, 3, |x, y| {
                image::Rgba([(x * 64) as u8, (y * 80) as u8, 128, (x * 32 + 127) as u8])
            })),
            "Rgba8",
        ),
        (
            "gray16",
            DynamicImage::ImageLuma16(image::ImageBuffer::from_fn(4, 3, |x, y| {
                image::Luma([((x * 1000 + y * 5000) % 65536) as u16])
            })),
            "Luma16",
        ),
        (
            "rgb16",
            DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(4, 3, |x, y| {
                image::Rgb([
                    ((x * 1000) % 65536) as u16,
                    ((y * 8000) % 65536) as u16,
                    32768,
                ])
            })),
            "Rgb16",
        ),
        (
            "lumaA8",
            DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_fn(4, 3, |x, y| {
                image::LumaA([(x * 64) as u8, (200 - y * 10) as u8])
            })),
            "LumaA8",
        ),
    ];
    for (name, original) in cases.iter().map(|(n, img, _)| (n, img)) {
        let bytes = jpeg2k::Image::from_dynamic_image(original)
            .encode_jp2(
                jpeg2k::EncodeParameters::new()
                    .num_resolutions(2)
                    .comment("iris bounded J2K parity v1"),
            )
            .unwrap_or_else(|error| panic!("encode {name} fixture: {error:?}"));
        // Sanity: the matrix exercises the JP2 container route.
        assert!(
            bytes.starts_with(&[0, 0, 0, 12, b'j', b'P', b' ', b' ']),
            "{name} fixture is not a JP2 file"
        );
        let decoded =
            decode_modern(&bytes).unwrap_or_else(|| panic!("{name} fixture failed to decode"));
        assert_eq!((decoded.width(), decoded.height()), (4, 3), "{name} dims");
        let variant = match &decoded {
            DynamicImage::ImageLuma8(_) => "Luma8",
            DynamicImage::ImageLumaA8(_) => "LumaA8",
            DynamicImage::ImageRgb8(_) => "Rgb8",
            DynamicImage::ImageRgba8(_) => "Rgba8",
            DynamicImage::ImageLuma16(_) => "Luma16",
            DynamicImage::ImageLumaA16(_) => "LumaA16",
            DynamicImage::ImageRgb16(_) => "Rgb16",
            DynamicImage::ImageRgba16(_) => "Rgba16",
            _ => "OTHER",
        };
        let expected_variant = cases.iter().find(|(n, _, _)| n == name).unwrap().2;
        assert_eq!(variant, expected_variant, "{name} color conversion");
        // Lossless 5-3: production output must equal the source pixels.
        assert_eq!(decoded.as_bytes(), original.as_bytes(), "{name} pixels");
    }
}

/// Rewrites the first `ispe` box's width and height, keeping the rest intact.
fn with_ispe_dimensions(bytes: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut patched = bytes.to_vec();
    let position = patched
        .windows(4)
        .position(|window| window == b"ispe")
        .expect("encoded avif has an ispe box");
    patched[position + 8..position + 12].copy_from_slice(&width.to_be_bytes());
    patched[position + 12..position + 16].copy_from_slice(&height.to_be_bytes());
    patched
}

#[test]
fn avif_declared_geometry_is_bounded_before_decode() {
    let image = image::DynamicImage::new_rgb8(18, 12);
    let mut bytes = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Avif,
        )
        .expect("encode avif");
    assert!(avif_rust::parse_native_info(&bytes, &avif_limits(bytes.len())).is_ok());

    // One past the shared dimension cap: still a legal AV1 dimension, so only
    // the bounded parse rejects it before the decoder can allocate for it.
    let patched = with_ispe_dimensions(&bytes, PREVIEW_MAX_DIMENSION + 1, 12);
    assert!(avif_rust::parse_native_info(&patched, &avif_limits(patched.len())).is_err());
    assert!(decode_modern(&patched).is_none());
}
