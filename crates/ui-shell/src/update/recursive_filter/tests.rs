use super::*;
use iris_search::filter::GpsBounds;

#[test]
fn media_metadata_need_includes_all_gps_predicates_except_any() {
    let mut model = FilterModel::default();
    assert!(!filter_needs_media_metadata(&model));

    model.gps = GpsFilter::Absent;
    assert!(filter_needs_media_metadata(&model));

    model.gps = GpsFilter::Bounds(GpsBounds {
        min_lat: 35.0,
        max_lat: 36.0,
        min_lon: 138.0,
        max_lon: 140.0,
    });
    assert!(filter_needs_media_metadata(&model));
}

#[test]
fn media_metadata_updates_segment_record_filter_fields() {
    let mut record = SegmentRecord {
        native_locator: None,
        local_path_is_lossy: false,
        path: "/tmp/photo.jpg".to_string(),
        name: "photo.jpg".to_string(),
        size: 10,
        mtime_secs: 1,
        kind: IndexedKind::Image,
        width: None,
        height: None,
        capture_secs: None,
        capture_offset_min: None,
        camera: None,
        lens: None,
        gps_lat: None,
        gps_lon: None,
        content_signature: None,
    };
    let media = MediaMetadata {
        width: Some(4000),
        height: Some(3000),
        capture_naive_secs: Some(1_700_000_000),
        capture_offset_min: Some(540),
        camera_make: Some("Canon".to_string()),
        camera_model: Some("Canon EOS R5".to_string()),
        lens_model: Some("RF 35mm".to_string()),
        gps_lat: Some(35.681236),
        gps_lon: Some(139.767125),
    };

    apply_media_metadata_to_record(&mut record, &media);

    assert_eq!(record.width, Some(4000));
    assert_eq!(record.height, Some(3000));
    assert_eq!(record.capture_secs, Some(1_700_000_000));
    assert_eq!(record.capture_offset_min, Some(540));
    assert_eq!(record.camera.as_deref(), Some("Canon EOS R5"));
    assert_eq!(record.lens.as_deref(), Some("RF 35mm"));
    assert_eq!(record.gps_lat, Some(35.681236_f32));
    assert_eq!(record.gps_lon, Some(139.767_12_f32));
}

#[cfg(unix)]
#[tokio::test]
async fn recursive_lossy_hits_with_colliding_display_paths_have_distinct_stable_ids() {
    use iris_platform_integration::staging::encode_path;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join(OsString::from_vec(b"a\xff.txt".to_vec()));
    let second = dir.path().join(OsString::from_vec(b"a\xfe.txt".to_vec()));
    let display_path = first.to_string_lossy().into_owned();
    assert_eq!(display_path, second.to_string_lossy());
    let locators = [encode_path(&first), encode_path(&second)];
    let entries = list_entries_for_paths_with_annotations(
        locators
            .iter()
            .map(|locator| (display_path.clone(), None, true, Some(locator.clone())))
            .collect(),
    )
    .await;

    assert_eq!(entries.len(), 2);
    assert_ne!(
        entries[0].object_ref.key.stable_id,
        entries[1].object_ref.key.stable_id
    );
    for (entry, locator) in entries.iter().zip(&locators) {
        assert_eq!(
            entry.object_ref.key.stable_id,
            StableId(format!("lossy:{locator}"))
        );
        assert_eq!(entry.object_ref.display_path, display_path);
        assert!(entry.object_ref.local_path_is_lossy);
        assert!(entry.is_inaccessible);
        assert!(entry.object_ref.ensure_operable().is_err());
        assert_eq!(entry.size, None);
        assert_eq!(entry.mtime, None);
    }
    let fallback =
        list_entries_for_paths_with_annotations(vec![(display_path.clone(), None, true, None)])
            .await;
    assert_eq!(
        fallback[0].object_ref.key.stable_id,
        StableId(format!("lossy:{}", encode_path(Path::new(&display_path))))
    );
    assert!(fallback[0].is_inaccessible);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn recursive_pdf_lossy_paths_never_read_unicode_siblings() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path()
            .join(OsString::from_vec(b"native-\xff.pdf".to_vec())),
        b"<< >>\nstream\n(native secret)\nendstream",
    )
    .unwrap();
    for name in ["native-\u{FFFD}.pdf", "\u{65e5}\u{672c}\u{8a9e}.pdf"] {
        std::fs::write(
            temp.path().join(name),
            b"<< >>\nstream\n(sibling invoice)\nendstream",
        )
        .unwrap();
    }
    let mut records = walk_local(temp.path(), &WalkOptions::default(), || false)
        .unwrap()
        .records;
    assert_eq!(records.len(), 3);
    assert_eq!(
        records
            .iter()
            .filter(|record| record.local_path_is_lossy)
            .count(),
        1
    );
    let model = FilterModel {
        content: true,
        text: "invoice".into(),
        ..FilterModel::default()
    };
    let limits = crate::config::PdfTextSearchSettings::default().limits();
    enrich_recursive_records_if_needed(
        &mut records,
        &model,
        &CancellationToken::new(),
        false,
        limits,
    )
    .await;
    let labels = PdfScanLabels {
        incomplete: "incomplete".into(),
        unknown: "unknown".into(),
    };
    for record in &records {
        let annotation =
            recursive_content_annotation(true, record, &model.text, limits, &labels).await;
        if record.local_path_is_lossy {
            assert!(
                record.content_signature.is_none(),
                "lossy path read the Unicode sibling's PDF signature"
            );
            assert_eq!(
                annotation, None,
                "lossy path read the Unicode sibling's annotation"
            );
        } else {
            assert!(record
                .content_signature
                .as_ref()
                .unwrap()
                .might_contain_query("invoice"));
            assert!(annotation.unwrap().contains("invoice"));
        }
    }

    let items = records
        .iter()
        .map(|record| {
            (
                record.path.clone(),
                Some("display annotation".into()),
                record.local_path_is_lossy,
                record.native_locator.clone(),
            )
        })
        .collect();
    let entries = list_entries_for_paths_with_annotations(items).await;
    assert_eq!(entries.len(), 3);
    let lossy = entries
        .iter()
        .find(|entry| entry.object_ref.local_path_is_lossy)
        .unwrap();
    assert!(lossy.is_inaccessible);
    assert!(!lossy.is_dir);
    assert_eq!(lossy.size, None);
    assert_eq!(lossy.mtime, None);
    assert!(lossy.object_ref.ensure_operable().is_err());
    assert_eq!(lossy.annotation.as_deref(), Some("display annotation"));
    let sibling = entries
        .iter()
        .find(|entry| {
            !entry.object_ref.local_path_is_lossy
                && entry.object_ref.display_path == lossy.object_ref.display_path
        })
        .unwrap();
    assert!(!sibling.is_inaccessible);
    assert!(sibling.size.unwrap() > 0);
    assert!(sibling.object_ref.ensure_operable().is_ok());
    assert_eq!(
        lossy.object_ref.key.backend_id,
        sibling.object_ref.key.backend_id
    );
    assert_ne!(
        lossy.object_ref.key.stable_id,
        sibling.object_ref.key.stable_id
    );
    let repeated = list_entries_for_paths_with_annotations(vec![(
        lossy.object_ref.display_path.clone(),
        None,
        true,
        records
            .iter()
            .find(|record| record.local_path_is_lossy)
            .unwrap()
            .native_locator
            .clone(),
    )])
    .await;
    assert_eq!(repeated[0].object_ref.key, lossy.object_ref.key);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn recursive_image_lossy_paths_never_read_unicode_siblings() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path()
            .join(OsString::from_vec(b"native-\xff.png".to_vec())),
        b"not an image",
    )
    .unwrap();
    image::RgbImage::new(7, 11)
        .save(temp.path().join("native-\u{FFFD}.png"))
        .unwrap();
    let mut records = walk_local(temp.path(), &WalkOptions::default(), || false)
        .unwrap()
        .records;
    assert_eq!(records.len(), 2);
    let mut model = FilterModel {
        content: true,
        text: "invoice".into(),
        ..FilterModel::default()
    };
    let limits = crate::config::PdfTextSearchSettings::default().limits();
    let token = CancellationToken::new();
    enrich_recursive_records_if_needed(&mut records, &model, &token, false, limits).await;
    assert!(records.iter().all(|record| record.width.is_none()));

    model.gps = GpsFilter::Absent;
    enrich_recursive_records_if_needed(&mut records, &model, &token, false, limits).await;
    let lossy = records
        .iter()
        .find(|record| record.local_path_is_lossy)
        .unwrap();
    let unicode = records
        .iter()
        .find(|record| !record.local_path_is_lossy)
        .unwrap();
    assert_eq!(lossy.path, unicode.path);
    assert_eq!((lossy.width, lossy.height), (None, None));
    assert_eq!((unicode.width, unicode.height), (Some(7), Some(11)));
}

#[tokio::test]
async fn pdf_content_rescan_replaces_cached_signature_and_keeps_partial_candidates() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_path = temp.path().join("root.idx");
    let path = temp.path().join("doc.pdf");
    std::fs::write(&path, b"<< >>\nstream\n(invoice total)\nendstream").unwrap();
    let mut cached = SegmentRecord {
        native_locator: None,
        local_path_is_lossy: false,
        path: temp.path().join("doc.pdf").to_string_lossy().to_string(),
        name: "doc.pdf".to_string(),
        size: 42,
        mtime_secs: 100,
        kind: IndexedKind::Pdf,
        width: None,
        height: None,
        capture_secs: None,
        capture_offset_min: None,
        camera: None,
        lens: None,
        gps_lat: None,
        gps_lon: None,
        content_signature: Some(BloomSignature::from_content("invoice total")),
    };
    Segment::new(vec![cached.clone()])
        .write_atomic(&cache_path)
        .expect("write index cache");
    cached.content_signature = None;

    let segment = reconcile_records_with_index_cache(&cache_path, vec![cached]);

    assert!(segment.records()[0]
        .content_signature
        .as_ref()
        .is_some_and(|signature| signature.might_contain_query("invoice")));

    let limits = PdfTextLimits {
        text_bytes: 3,
        ..crate::config::PdfTextSearchSettings::default().limits()
    };
    let model = FilterModel {
        content: true,
        text: "unseenword".into(),
        ..FilterModel::default()
    };
    let mut records = segment.into_records();
    enrich_recursive_records_if_needed(
        &mut records,
        &model,
        &CancellationToken::new(),
        false,
        limits,
    )
    .await;
    let compiled = iris_search::filter::CompiledFilter::new(model.clone());
    assert!(
        compiled
            .matches_record(&records[0])
            .unwrap()
            .content_candidate
    );
    crate::i18n::initialize(Some("en"));
    let labels = PdfScanLabels::localized();
    let snippet = recursive_content_annotation(true, &records[0], &model.text, limits, &labels)
        .await
        .unwrap();
    assert!(snippet.contains("incomplete") && snippet.contains("unknown"));
    let found = pdf_content_snippet(&path, "inv", limits, &labels).unwrap();
    assert!(found.contains("inv") && found.contains("incomplete"));

    // A complete empty scan must also clear the previous cached signature.
    std::fs::write(&path, b"<< >>\nstream\n( )\nendstream").unwrap();
    enrich_recursive_records_if_needed(
        &mut records,
        &model,
        &CancellationToken::new(),
        false,
        crate::config::PdfTextSearchSettings::default().limits(),
    )
    .await;
    assert!(records[0].content_signature.is_none());
}

#[test]
fn pdf_content_signature_keeps_nested_decode_parameters_as_candidates() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("doc.pdf");
    for filter in ["ASCII85Decode", "FlateDecode"] {
        std::fs::write(
            &path,
            format!(
                "<< /Filter /{filter} /DecodeParms << /Columns 5 >> >>\nstream\n(encoded text)\nendstream"
            ),
        )
        .unwrap();
        let signature = pdf_content_signature(
            &path,
            crate::config::PdfTextSearchSettings::default().limits(),
        )
        .expect("incomplete scan must retain a signature");
        assert!(
            signature.might_contain_query("arbitrary unseen query"),
            "{filter}"
        );
    }
}

#[test]
fn pdf_content_search_reads_stream_after_dictionary_comment() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("doc.pdf");
    std::fs::write(
        &path,
        b"%PDF-1.4\n<< /Length 12 /Metadata (a >> b) >> % comment\nstream\n(needle) Tj\nendstream",
    )
    .unwrap();
    let limits = crate::config::PdfTextSearchSettings::default().limits();
    let signature = pdf_content_signature(&path, limits).expect("text signature");
    assert!(signature.might_contain_query("needle"));
    assert_eq!(
        pdf_content_snippet(&path, "needle", limits, &PdfScanLabels::localized()),
        Some("needle".to_string())
    );
}

#[test]
fn pdf_content_signature_reads_text_layer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("doc.pdf");
    std::fs::write(
        &path,
        b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Contents 4 0 R >> endobj
4 0 obj << /Length 33 >> stream
BT (invoice total) Tj ET
endstream endobj
%%EOF",
    )
    .expect("write pdf");

    let signature = pdf_content_signature(
        &path,
        crate::config::PdfTextSearchSettings::default().limits(),
    )
    .expect("signature");

    assert!(signature.might_contain_query("invoice"));
}

#[test]
fn pdf_content_snippet_keeps_caller_locale_on_worker() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("doc.pdf");
    std::fs::write(&path, b"<< >>\nstream\n(invoice total)\nendstream").unwrap();
    let limits = PdfTextLimits {
        text_bytes: 3,
        ..crate::config::PdfTextSearchSettings::default().limits()
    };
    for (locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
        crate::i18n::initialize(Some(locale));
        let labels = PdfScanLabels::localized();
        let expected_incomplete = labels.incomplete.clone();
        let expected_unknown = labels.unknown.clone();
        assert_ne!(expected_incomplete, "pdf-text-scan-incomplete");
        assert_ne!(expected_unknown, "pdf-text-scan-match-unknown");
        let path = path.clone();
        std::thread::spawn(move || {
            crate::i18n::initialize(Some(worker_locale));
            assert_ne!(PdfScanLabels::localized().incomplete, expected_incomplete);
            assert_eq!(
                pdf_content_snippet(&path, "inv", limits, &labels).unwrap(),
                format!("inv [{expected_incomplete}]")
            );
            assert_eq!(
                pdf_content_snippet(&path, "unseenword", limits, &labels).unwrap(),
                expected_unknown
            );
        })
        .join()
        .unwrap();
    }
}

#[test]
fn pdf_content_snippet_verifies_text_layer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("doc.pdf");
    std::fs::write(
        &path,
        b"%PDF-1.4
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj
3 0 obj << /Type /Page /Contents 4 0 R >> endobj
4 0 obj << /Length 46 >> stream
BT (invoice total due on Friday) Tj ET
endstream endobj
%%EOF",
    )
    .expect("write pdf");

    let snippet = pdf_content_snippet(
        &path,
        "total due",
        crate::config::PdfTextSearchSettings::default().limits(),
        &PdfScanLabels::localized(),
    )
    .expect("snippet");

    assert!(snippet.contains("total due"));
}
