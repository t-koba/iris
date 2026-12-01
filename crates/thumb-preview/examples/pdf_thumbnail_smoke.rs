//! Renders a generated PDF to verify that a packaged PDFium runtime is usable.

use iris_core_domain::types::thumbnail::ThumbnailResult;
use std::{fmt::Write as _, path::Path};

fn stream(dict: &str, content: &str) -> String {
    format!(
        "<< {dict} /Length {} >>\nstream\n{content}endstream",
        content.len()
    )
}

fn build_pdf(soft_mask: bool) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
    ];
    if soft_mask {
        objects.extend([
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] \
             /Contents 4 0 R /Resources << /ExtGState << /Masked 5 0 R >> >> >>"
                .to_string(),
            stream(
                "",
                "0 0 1 rg 0 0 200 100 re f\nq /Masked gs 1 0 0 rg 25 20 150 60 re f Q\n",
            ),
            "<< /Type /ExtGState /SMask << /S /Alpha /G 6 0 R >> >>".to_string(),
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 200 100] \
                 /Group << /S /Transparency /CS /DeviceRGB /I true >> \
                 /Resources << /ExtGState << /Half << /Type /ExtGState /ca 0.5 >> >> >>",
                "/Half gs 1 1 1 rg 0 0 100 100 re f\n",
            ),
        ]);
    } else {
        objects.extend([
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] \
             /Contents 4 0 R /Resources << >> >>"
                .to_string(),
            stream("", "0 0 0 rg\n20 20 160 160 re f\n"),
        ]);
    }

    let xref_size = objects.len() + 1;
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::with_capacity(objects.len());
    for (index, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        writeln!(out, "{} 0 obj\n{body}\nendobj", index + 1).expect("writing to a String");
    }
    let xref_start = out.len();
    write!(out, "xref\n0 {xref_size}\n0000000000 65535 f \n").expect("writing to a String");
    for offset in offsets {
        writeln!(out, "{offset:010} 00000 n ").expect("writing to a String");
    }
    write!(
        out,
        "trailer\n<< /Size {xref_size} /Root 1 0 R >>\nstartxref\n{xref_start}\n%%EOF\n"
    )
    .expect("writing to a String");
    out.into_bytes()
}

/// Attribute the bound PDFium library for opt-in candidate gates; no token is printed.
fn print_pdfium_runtime() {
    let required =
        std::env::var_os("IRIS_PDFIUM_REQUIRE_LIBRARY").is_some_and(|value| !value.is_empty());
    if let Some(path) = iris_thumb_preview::pdf::loaded_pdfium_library() {
        println!(
            "PREVIEW_PDFIUM_RUNTIME {}",
            serde_json::json!({"path": path.to_string_lossy(), "required": required})
        );
    }
}

fn render(path: &Path, soft_mask: bool) -> Result<ThumbnailResult, Box<dyn std::error::Error>> {
    std::fs::write(path, build_pdf(soft_mask))?;
    let thumbnail = iris_thumb_preview::pdf::extract_pdf_thumbnail(path, 256).ok_or(
        "PDF thumbnail extraction failed; is the packaged PDFium runtime present and compatible?",
    )?;
    if !thumbnail.data.starts_with(&[0xFF, 0xD8]) {
        return Err("PDF thumbnail is not JPEG-encoded".into());
    }
    if thumbnail.width == 0 || thumbnail.height == 0 {
        return Err("PDF thumbnail has empty dimensions".into());
    }
    Ok(thumbnail)
}

fn compatibility(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use sha2::{Digest, Sha256};

    for (fixture, soft_mask, dimensions) in [
        ("nonuniform", false, (256, 256)),
        ("soft-mask", true, (256, 128)),
    ] {
        let thumbnail = render(path, soft_mask)?;
        let rgb = image::load_from_memory_with_format(&thumbnail.data, image::ImageFormat::Jpeg)?
            .into_rgb8();
        if rgb.dimensions() != dimensions {
            return Err("unexpected decoded PDF preview dimensions".into());
        }
        // Sample well inside each region. Allow JPEG/color rounding and do not
        // require exact pixels or an identical candidate digest across platforms.
        let [r, g, b] = rgb.get_pixel(96, 64).0;
        let [outer_r, outer_g, outer_b] = rgb.get_pixel(16, 64).0;
        let blue = |[r, g, b]: [u8; 3]| r < 40 && g < 40 && b > 215;
        let correct = if soft_mask {
            (48..=216).contains(&r)
                && g < 40
                && (48..=216).contains(&b)
                && blue([outer_r, outer_g, outer_b])
                && blue(rgb.get_pixel(160, 64).0)
        } else {
            [r, g, b].into_iter().all(|v| v < 40)
                && [outer_r, outer_g, outer_b].into_iter().all(|v| v > 215)
        };
        if !correct {
            return Err(format!("wrong compositing or contrast in {fixture} PDF preview").into());
        }
        let mut rgb_sha256 = String::with_capacity(64);
        for byte in Sha256::digest(rgb.as_raw()) {
            write!(rgb_sha256, "{byte:02x}")?;
        }
        println!(
            "PREVIEW_PDF_FIXTURE {}",
            serde_json::json!({"fixture": fixture, "width": dimensions.0, "height": dimensions.1,
               "rgb_sha256": rgb_sha256}),
        );
    }
    print_pdfium_runtime();
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let work = tempfile::tempdir()?;
    let path = work.path().join("fixture.pdf");
    if std::env::args().nth(1).as_deref() == Some("--compatibility") {
        return compatibility(&path);
    }

    let thumbnail = render(&path, false)?;
    print_pdfium_runtime();
    println!(
        "PDFium smoke passed: {}x{}, {} bytes",
        thumbnail.width,
        thumbnail.height,
        thumbnail.data.len()
    );
    Ok(())
}
