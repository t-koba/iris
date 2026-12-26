//! PDF thumbnails: Core Graphics on macOS (no external library), pdfium-render elsewhere.

#[cfg(not(feature = "pdf"))]
use iris_core_domain::types::thumbnail::ThumbnailResult;
#[cfg(feature = "pdf")]
use iris_core_domain::types::thumbnail::{ImageFormat, ThumbnailResult, ThumbnailSource};
use std::path::Path;
#[cfg(feature = "pdf")]
use tracing::debug;

/// Renders the first page; best effort, `None` on failure.
#[cfg(feature = "pdf")]
pub fn extract_pdf_thumbnail(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
    platform::render_first_page(file_path, max_dimension)
}

#[cfg(feature = "pdf")]
pub fn pdf_page_count(file_path: &Path) -> Option<u32> {
    platform::page_count(file_path)
}

#[cfg(not(feature = "pdf"))]
pub fn extract_pdf_thumbnail(_file_path: &Path, _max_dimension: u32) -> Option<ThumbnailResult> {
    None
}

#[cfg(not(feature = "pdf"))]
pub fn pdf_page_count(_file_path: &Path) -> Option<u32> {
    None
}

/// Whether the platform's native PDF renderer is currently available.
///
/// On non-macOS builds this may bind the optional PDFium runtime; it does not parse a document.
#[cfg(feature = "pdf")]
pub fn pdf_renderer_available() -> bool {
    platform::renderer_available()
}

#[cfg(not(feature = "pdf"))]
pub const fn pdf_renderer_available() -> bool {
    false
}

/// Path of the local PDFium library actually bound by this process, when known.
///
/// There is no dynamically loaded PDFium on macOS or without the `pdf` feature.
pub fn loaded_pdfium_library() -> Option<&'static Path> {
    #[cfg(all(feature = "pdf", not(target_os = "macos")))]
    {
        platform::loaded_pdfium_library()
    }
    #[cfg(any(not(feature = "pdf"), target_os = "macos"))]
    {
        None
    }
}

#[cfg(feature = "pdf")]
pub const fn supports_pdf_thumbnails() -> bool {
    true
}

#[cfg(not(feature = "pdf"))]
pub const fn supports_pdf_thumbnails() -> bool {
    false
}

#[cfg(all(feature = "pdf", target_os = "macos"))]
mod platform {
    use super::*;
    use crate::macos_ffi::*;
    use std::os::raw::c_void;

    type CGPDFDocumentRef = *const c_void;
    type CGPDFPageRef = *const c_void;

    const K_CG_PDF_MEDIA_BOX: i32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPDFDocumentCreateWithURL(url: CFURLRef) -> CGPDFDocumentRef;
        fn CGPDFDocumentGetNumberOfPages(document: CGPDFDocumentRef) -> usize;
        fn CGPDFDocumentGetPage(document: CGPDFDocumentRef, page_number: usize) -> CGPDFPageRef;
        fn CGPDFDocumentRelease(document: CGPDFDocumentRef);
        fn CGPDFPageGetBoxRect(page: CGPDFPageRef, box_type: i32) -> CGRect;
        fn CGContextSetRGBFillColor(context: CGContextRef, r: f64, g: f64, b: f64, a: f64);
        fn CGContextFillRect(context: CGContextRef, rect: CGRect);
        fn CGContextScaleCTM(context: CGContextRef, sx: f64, sy: f64);
        fn CGContextDrawPDFPage(context: CGContextRef, page: CGPDFPageRef);
        fn CGBitmapContextGetData(context: CGContextRef) -> *const u8;
    }

    /// RAII wrapper owning a CGPDFDocument.
    struct PdfDoc(CGPDFDocumentRef);

    impl PdfDoc {
        fn open(file_path: &Path) -> Option<Self> {
            if !file_path.is_file() {
                return None;
            }
            let path_str = file_path.to_str()?;
            let path_bytes = path_str.as_bytes();
            unsafe {
                let url = CFURLCreateFromFileSystemRepresentation(
                    std::ptr::null(),
                    path_bytes.as_ptr(),
                    path_bytes.len() as isize,
                    false,
                );
                if url.is_null() {
                    return None;
                }
                let doc = CGPDFDocumentCreateWithURL(url);
                CFRelease(url);
                if doc.is_null() {
                    None
                } else {
                    Some(Self(doc))
                }
            }
        }

        fn num_pages(&self) -> usize {
            unsafe { CGPDFDocumentGetNumberOfPages(self.0) }
        }

        fn page(&self, number: usize) -> CGPDFPageRef {
            unsafe { CGPDFDocumentGetPage(self.0, number) }
        }
    }

    impl Drop for PdfDoc {
        fn drop(&mut self) {
            unsafe { CGPDFDocumentRelease(self.0) }
        }
    }

    pub fn render_first_page(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
        let doc = PdfDoc::open(file_path)?;
        let num_pages = doc.num_pages();
        if num_pages == 0 {
            return None;
        }

        let page = doc.page(1); // 1-based
        if page.is_null() {
            return None;
        }

        let media_box = unsafe { CGPDFPageGetBoxRect(page, K_CG_PDF_MEDIA_BOX) };
        let page_w = media_box.size.width;
        let page_h = media_box.size.height;
        if page_w <= 0.0 || page_h <= 0.0 {
            return None;
        }

        let scale = if page_w > page_h {
            max_dimension as f64 / page_w
        } else {
            max_dimension as f64 / page_h
        };
        let render_w = (page_w * scale).round() as usize;
        let render_h = (page_h * scale).round() as usize;
        if render_w == 0 || render_h == 0 {
            return None;
        }

        unsafe {
            let color_space = CGColorSpaceCreateDeviceRGB();
            let bytes_per_row = render_w * 4;
            let ctx = CGBitmapContextCreate(
                std::ptr::null_mut(),
                render_w,
                render_h,
                8,
                bytes_per_row,
                color_space,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            );
            CGColorSpaceRelease(color_space);
            if ctx.is_null() {
                return None;
            }

            // Fill with a white background.
            let full_rect = CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: render_w as f64,
                    height: render_h as f64,
                },
            };
            CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
            CGContextFillRect(ctx, full_rect);

            CGContextScaleCTM(ctx, scale, scale);
            CGContextDrawPDFPage(ctx, page);

            let data_ptr = CGBitmapContextGetData(ctx);
            if data_ptr.is_null() {
                CGContextRelease(ctx);
                return None;
            }
            let pixel_data =
                std::slice::from_raw_parts(data_ptr, render_h * bytes_per_row).to_vec();
            CGContextRelease(ctx);

            let img = image::RgbaImage::from_raw(render_w as u32, render_h as u32, pixel_data)?;
            // Reserve a close estimate of the JPEG payload so encoding does not
            // repeatedly grow the buffer inside the timed extraction.
            let jpeg_capacity = (render_w * render_h * 3 / 8).max(4096);
            let mut jpeg_buf = std::io::Cursor::new(Vec::with_capacity(jpeg_capacity));
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut jpeg_buf, image::ImageFormat::Jpeg)
                .ok()?;

            debug!(
                "rendered PDF first page {}x{} ({} pages) from {:?} via CoreGraphics",
                render_w, render_h, num_pages, file_path
            );

            Some(ThumbnailResult {
                data: jpeg_buf.into_inner(),
                format: ImageFormat::Jpeg,
                width: render_w as u32,
                height: render_h as u32,
                source: ThumbnailSource::FullDecode,
                duration_secs: None,
                page_count: u32::try_from(num_pages).ok(),
            })
        }
    }

    pub(super) const fn renderer_available() -> bool {
        true
    }

    pub fn page_count(file_path: &Path) -> Option<u32> {
        let doc = PdfDoc::open(file_path)?;
        u32::try_from(doc.num_pages()).ok()
    }
}

#[cfg(all(feature = "pdf", not(target_os = "macos")))]
pub(crate) use platform::{page_count_from_reader, render_first_page_from_reader};

#[cfg(all(feature = "pdf", not(target_os = "macos")))]
mod platform {
    use super::*;
    use crate::io::binary_reader::RemoteRangeReader;
    use pdfium_render::prelude::*;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    /// Directories that may hold a packaged PDFium library, in precedence order: beside the
    /// executable, in the installation prefix's `lib/iris`, then the working directory. The
    /// system search path is consulted after these.
    fn pdfium_dirs(exe: Option<&Path>, cwd: Option<PathBuf>) -> Vec<PathBuf> {
        let mut dirs = Vec::with_capacity(3);
        if let Some(exe_dir) = exe.and_then(Path::parent) {
            dirs.push(exe_dir.to_path_buf());
            if let Some(prefix) = exe_dir.parent() {
                dirs.push(prefix.join("lib").join("iris"));
            }
        }
        if let Some(cwd) = cwd {
            dirs.push(cwd);
        }
        dirs
    }

    /// File candidates honoured when the provenance gate is set.
    ///
    /// Exe-relative directories plus the working directory cover an in-tree
    /// helper, but the installed-preview helper runs outside the install tree
    /// with `cwd` set to the corpus directory, so those directories never
    /// contain the staged library. The required file itself is the only
    /// additional allowed candidate; the canonical-match filter in `pdfium()`
    /// still restricts binding to that file with no system fallback.
    fn gated_library_candidates(
        exe: Option<&Path>,
        cwd: Option<PathBuf>,
        required: &Path,
    ) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = pdfium_dirs(exe, cwd)
            .into_iter()
            .map(|dir| Pdfium::pdfium_platform_library_name_at_path(&dir))
            .collect();
        if !files.iter().any(|candidate| candidate == required) {
            files.push(required.to_path_buf());
        }
        files
    }

    /// Opt-in gate naming the provenance-verified local library a candidate smoke must bind.
    const REQUIRED_LIBRARY_ENV: &str = "IRIS_PDFIUM_REQUIRE_LIBRARY";

    /// Records the local library path used for the one binding in this process.
    static LOADED_LIBRARY: OnceLock<Option<PathBuf>> = OnceLock::new();

    /// A candidate is allowed only when both paths resolve to the same file.
    fn canonicalized_library_matches(candidate: &Path, required: &Path) -> bool {
        match (
            std::fs::canonicalize(candidate),
            std::fs::canonicalize(required),
        ) {
            (Ok(candidate), Ok(required)) => candidate == required,
            _ => false,
        }
    }

    /// Read-only view of the local library bound by the loader, for candidate smokes.
    pub fn loaded_pdfium_library() -> Option<&'static Path> {
        LOADED_LIBRARY.get().and_then(Option::as_deref)
    }

    /// Binds pdfium once per process.
    ///
    /// `Pdfium::default()` panics when the shared library is missing, and the release profile
    /// aborts on panic, so binding goes through the fallible API. pdfium is optional at run time:
    /// without it PDFs simply get no thumbnail. Unless `IRIS_PDFIUM_REQUIRE_LIBRARY` is set, the
    /// library next to the executable wins, then the installation prefix's `lib/iris` directory
    /// used by Linux packages, then the working directory, then the system search path. The gate
    /// limits binding to the named local library, with no system fallback and no binding at all
    /// if either path cannot be canonicalized.
    fn pdfium() -> Option<&'static Pdfium> {
        static PDFIUM: OnceLock<Option<Pdfium>> = OnceLock::new();
        PDFIUM
            .get_or_init(|| {
                let exe = std::env::current_exe().ok();
                let candidates = pdfium_dirs(exe.as_deref(), std::env::current_dir().ok())
                    .into_iter()
                    .map(|dir| Pdfium::pdfium_platform_library_name_at_path(&dir));
                let required = std::env::var_os(REQUIRED_LIBRARY_ENV)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);

                let (bindings, local_path) = if let Some(required) = required.as_deref() {
                    let exe = exe.as_deref();
                    let cwd = std::env::current_dir().ok();
                    let bound = gated_library_candidates(exe, cwd, required)
                        .into_iter()
                        .filter(|candidate| canonicalized_library_matches(candidate, required))
                        .find_map(|candidate| {
                            Pdfium::bind_to_library(&candidate)
                                .ok()
                                .map(|bindings| (bindings, candidate))
                        });
                    match bound {
                        Some((bindings, path)) => (bindings, Some(path)),
                        None => {
                            tracing::info!(
                                "pdfium is unavailable; required library {:?} was not bound",
                                required
                            );
                            let _ = LOADED_LIBRARY.set(None);
                            return None;
                        }
                    }
                } else {
                    let bound =
                        candidates
                            .filter(|candidate| candidate.is_file())
                            .find_map(|candidate| {
                                Pdfium::bind_to_library(&candidate)
                                    .ok()
                                    .map(|bindings| (bindings, candidate))
                            });
                    match bound {
                        Some((bindings, path)) => (bindings, Some(path)),
                        None => match Pdfium::bind_to_system_library() {
                            Ok(bindings) => (bindings, None),
                            Err(error) => {
                                tracing::info!(
                                    "pdfium is unavailable; PDF thumbnails are disabled: {error}"
                                );
                                let _ = LOADED_LIBRARY.set(None);
                                return None;
                            }
                        },
                    }
                };
                let _ = LOADED_LIBRARY.set(local_path);
                Some(Pdfium::new(bindings))
            })
            .as_ref()
    }

    pub fn render_first_page(file_path: &Path, max_dimension: u32) -> Option<ThumbnailResult> {
        let document = pdfium()?
            .load_pdf_from_reader(crate::io::open_media(file_path).ok()?, None)
            .ok()?;
        render_document_first_page(&document, file_path, max_dimension)
    }

    pub(crate) fn render_first_page_from_reader(
        reader: RemoteRangeReader,
        file_path: &Path,
        max_dimension: u32,
    ) -> Option<ThumbnailResult> {
        let document = pdfium()?.load_pdf_from_reader(reader, None).ok()?;
        render_document_first_page(&document, file_path, max_dimension)
    }

    pub(crate) fn page_count_from_reader(reader: RemoteRangeReader) -> Option<u32> {
        let document = pdfium()?.load_pdf_from_reader(reader, None).ok()?;
        document_page_count(&document)
    }

    fn render_document_first_page(
        document: &PdfDocument<'_>,
        file_path: &Path,
        max_dimension: u32,
    ) -> Option<ThumbnailResult> {
        let page = document.pages().get(0).ok()?;

        let width = page.width().value;
        let height = page.height().value;
        if !(width.is_finite() && height.is_finite()) || width <= 0.0 || height <= 0.0 {
            return None;
        }

        let scale = max_dimension.max(1) as f32 / width.max(height);
        let render_width = ((width * scale).round() as i32).max(1);
        let render_height = ((height * scale).round() as i32).max(1);

        let bitmap = page
            .render_with_config(
                &PdfRenderConfig::new()
                    .set_target_width(render_width)
                    .set_target_height(render_height),
            )
            .ok()?;

        // JPEG has no alpha channel; the image crate refuses to encode RGBA as JPEG.
        let rgb = image::DynamicImage::ImageRgb8(bitmap.as_image().ok()?.into_rgb8());
        // Reserve a close estimate of the JPEG payload so encoding does not
        // repeatedly grow the buffer inside the timed extraction.
        let jpeg_capacity = (rgb.width() as usize * rgb.height() as usize * 3 / 8).max(4096);
        let mut buf = Cursor::new(Vec::with_capacity(jpeg_capacity));
        rgb.write_to(&mut buf, image::ImageFormat::Jpeg).ok()?;

        debug!(
            "rendered PDF first page {}x{} from {:?} via pdfium",
            render_width, render_height, file_path
        );

        Some(ThumbnailResult {
            data: buf.into_inner(),
            format: ImageFormat::Jpeg,
            width: rgb.width(),
            height: rgb.height(),
            source: ThumbnailSource::FullDecode,
            duration_secs: None,
            page_count: document_page_count(document),
        })
    }

    pub(super) fn renderer_available() -> bool {
        pdfium().is_some()
    }

    pub fn page_count(file_path: &Path) -> Option<u32> {
        let document = pdfium()?
            .load_pdf_from_reader(crate::io::open_media(file_path).ok()?, None)
            .ok()?;
        document_page_count(&document)
    }

    fn document_page_count(document: &PdfDocument<'_>) -> Option<u32> {
        u32::try_from(document.pages().len()).ok()
    }

    #[cfg(test)]
    mod tests {
        use super::{canonicalized_library_matches, gated_library_candidates, pdfium_dirs};
        use std::path::{Path, PathBuf};

        #[tokio::test]
        async fn remote_pdfium_renders_and_counts_without_downloading_unused_data() {
            use crate::pipeline::{SourceSize, ThumbnailPipeline};
            use crate::test_fixtures::{object, MemoryBackend};
            use iris_core_domain::types::{error::BackendError, thumbnail::ThumbnailHint};
            use std::io::Write;
            use std::sync::{atomic::Ordering, Arc};
            use tokio_util::sync::CancellationToken;

            if super::pdfium().is_none() {
                eprintln!("skipping native remote PDF assertions: PDFium library not available");
                return;
            }

            let mut pdf = b"%PDF-1.4\n".to_vec();
            let mut offsets = Vec::new();
            for (index, object) in [
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Resources << >> >>",
            ]
            .iter()
            .enumerate()
            {
                offsets.push(pdf.len());
                writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
            }
            // A large unreferenced stream separates the first page from the cross-reference table.
            offsets.push(pdf.len());
            let padding = 2 * 1024 * 1024;
            writeln!(pdf, "4 0 obj\n<< /Length {padding} >>\nstream").unwrap();
            pdf.resize(pdf.len() + padding, b' ');
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
            let xref = pdf.len();
            pdf.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
            for offset in offsets {
                writeln!(pdf, "{offset:010} 00000 n ").unwrap();
            }
            writeln!(
                pdf,
                "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
            )
            .unwrap();

            for (count_only, range_read_error) in [
                (false, None),
                (true, None),
                (false, Some("injected range failure")),
                (true, Some("injected range failure")),
            ] {
                let backend = Arc::new(MemoryBackend {
                    bytes: pdf.clone(),
                    range_read_error,
                    ..MemoryBackend::default()
                });
                let object = object("sample.pdf");
                let token = CancellationToken::new();
                let result = if count_only {
                    ThumbnailPipeline::extract_pdf_page_count(
                        backend.clone(),
                        &object,
                        SourceSize::Cached,
                        &token,
                    )
                    .await
                } else {
                    ThumbnailPipeline::generate(
                        backend.clone(),
                        &object,
                        // Exercise thumbnail generation with the same Cached provenance
                        // produced when catalog metadata may contain a stale length.
                        SourceSize::Cached,
                        Default::default(),
                        &ThumbnailHint {
                            max_dimension: 64,
                            preferred_formats: vec![super::ImageFormat::Jpeg],
                        },
                        None,
                        &token,
                    )
                    .await
                    .map(|thumbnail| {
                        assert_eq!((thumbnail.width, thumbnail.height), (64, 32));
                        thumbnail.page_count
                    })
                };
                if let Some(expected) = range_read_error {
                    assert!(matches!(result, Err(BackendError::Internal(error))
                        if error.to_string().contains(expected)));
                } else {
                    assert_eq!(result.unwrap(), Some(1));
                    assert!(backend.bytes_read.load(Ordering::Relaxed) < pdf.len());
                }
                assert_eq!(backend.stat_calls.load(Ordering::Relaxed), 1);
                let reads = backend.reads.lock().unwrap();
                assert!(!reads.is_empty());
                assert!(reads.iter().all(|range| range
                    .as_ref()
                    .is_some_and(|range| range.length.is_some_and(|len| len <= 256 * 1024))));
            }
        }

        #[test]
        fn search_order_prefers_executable_then_install_prefix_then_working_directory() {
            let dirs = pdfium_dirs(
                Some(Path::new("/usr/bin/Iris")),
                Some(PathBuf::from("/work")),
            );
            assert_eq!(
                dirs,
                vec![
                    PathBuf::from("/usr/bin"),
                    PathBuf::from("/usr/lib/iris"),
                    PathBuf::from("/work"),
                ]
            );
        }

        #[test]
        fn search_order_without_executable_or_working_directory_is_empty() {
            assert!(pdfium_dirs(None, None).is_empty());
        }

        #[test]
        fn required_library_is_candidate_outside_executable_and_working_directory() {
            // Installed-preview runs the helper outside the install tree with
            // cwd set to the corpus directory: exe/cwd-derived files never
            // equal the staged library, so the gate must still offer the
            // required file itself (canonical matching still decides).
            let required = PathBuf::from("/opt/iris/pdfium.dll");
            let files = gated_library_candidates(
                Some(Path::new("/tmp/tools/preview_corpus_smoke")),
                Some(PathBuf::from("/tmp/corpus")),
                &required,
            );
            assert!(files.iter().any(|candidate| candidate == &required));
            assert!(!files.is_empty());
        }

        #[test]
        fn required_library_match_denies_unresolvable_paths() {
            let dir = std::env::temp_dir();
            let required = dir.join(format!("iris-pdfium-required-{}", std::process::id()));
            let other = dir.join(format!("iris-pdfium-other-{}", std::process::id()));
            let missing = dir.join(format!("iris-pdfium-missing-{}", std::process::id()));
            std::fs::write(&required, b"library").unwrap();
            std::fs::write(&other, b"library").unwrap();
            assert!(canonicalized_library_matches(&required, &required));
            assert!(!canonicalized_library_matches(&other, &required));
            assert!(!canonicalized_library_matches(&missing, &required));
            assert!(!canonicalized_library_matches(&required, &missing));
            std::fs::remove_file(&required).unwrap();
            std::fs::remove_file(&other).unwrap();
        }
    }
}
