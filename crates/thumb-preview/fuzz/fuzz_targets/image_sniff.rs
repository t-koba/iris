#![no_main]

use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailHint};
use iris_thumb_preview::image_generic::{
    extract_image_thumbnail_from_bytes, probe_passthrough_candidate,
};
use libfuzzer_sys::fuzz_target;

fn install_non_aborting_panic_hook() {
    // libfuzzer-sys normally aborts in its panic hook before application
    // catch_unwind boundaries can contain decoder panics. Its outer input
    // wrapper still aborts if a panic escapes the preview boundary.
    std::panic::set_hook(Box::new(|panic| eprintln!("{panic:?}")));
}

fuzz_target!(init: install_non_aborting_panic_hook(), |data: &[u8]| {
    if data.len() > 2 * 1024 * 1024 {
        return;
    }

    let hint = ThumbnailHint {
        max_dimension: 256,
        preferred_formats: vec![ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP],
    };
    let _ = probe_passthrough_candidate(data, &hint);
    let _ = extract_image_thumbnail_from_bytes(data, &hint);
});
