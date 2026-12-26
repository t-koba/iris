use criterion::{criterion_group, criterion_main, Criterion};
use iris_search::segment::{IndexedKind, Segment, SegmentRecord};

fn make_segment(count: usize) -> Segment {
    Segment::new(
        (0..count)
            .map(|index| SegmentRecord {
                native_locator: None,
                local_path_is_lossy: false,
                path: format!("/photos/2024/{index:06}.jpg"),
                name: format!("{index:06}.jpg"),
                size: 1_000_000 + index as u64,
                mtime_secs: 1_700_000_000 + index as i64,
                kind: IndexedKind::Image,
                width: Some(4000),
                height: Some(3000),
                capture_secs: Some(1_700_000_000 + index as i64),
                capture_offset_min: Some(540),
                camera: Some(format!("Camera {}", index % 8)),
                lens: Some(format!("Lens {}", index % 16)),
                gps_lat: Some(35.0 + (index % 100) as f32 / 1000.0),
                gps_lon: Some(139.0 + (index % 100) as f32 / 1000.0),
            })
            .collect(),
    )
}

fn bench_segment_scan(c: &mut Criterion) {
    let segment = make_segment(100_000);
    c.bench_function("segment_scan_100k/camera_date_gps", |b| {
        b.iter(|| {
            let hits = segment.scan(|record| {
                record.camera.as_deref() == Some("Camera 3")
                    && record
                        .capture_secs
                        .is_some_and(|secs| secs >= 1_700_050_000)
                    && record.gps_lat.is_some_and(|lat| lat > 35.05)
            });
            std::hint::black_box(hits.len())
        })
    });
}

criterion_group!(benches, bench_segment_scan);
criterion_main!(benches);
