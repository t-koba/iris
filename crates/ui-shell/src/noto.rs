use flate2::{Decompress, FlushDecompress, Status};

pub fn font() -> Vec<u8> {
    let compressed = include_bytes!(concat!(env!("OUT_DIR"), "/noto.otf.zlib"));
    let len = env!("NOTO_LEN").parse().expect("invalid Noto font length");
    let mut font = vec![0; len];
    let mut decoder = Decompress::new(true);
    let status = decoder
        .decompress(compressed, &mut font, FlushDecompress::Finish)
        .expect("invalid embedded Noto font");
    assert_eq!(status, Status::StreamEnd);
    assert_eq!(decoder.total_out(), len as u64);
    font
}

#[test]
fn embedded_font_matches_subset() {
    let original = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/fonts/NotoSansCJKjp-Regular-subset.otf"
    ))
    .unwrap();
    assert!(font() == original);
}
