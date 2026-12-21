use super::*;

pub(super) fn choose_best_candidate(
    mut candidates: Vec<StructuredJpegCandidate>,
    max_dimension: u32,
) -> Option<StructuredJpegCandidate> {
    if candidates.is_empty() {
        return None;
    }

    let desired = max_dimension.max(1);
    candidates.sort_by(|a, b| {
        let a_sufficient = a.longest_edge() >= desired;
        let b_sufficient = b.longest_edge() >= desired;
        match (a_sufficient, b_sufficient) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => a
                .longest_edge()
                .cmp(&b.longest_edge())
                .then(a.byte_len.cmp(&b.byte_len)),
            (false, false) => b
                .longest_edge()
                .cmp(&a.longest_edge())
                .then(b.byte_len.cmp(&a.byte_len)),
        }
    });

    candidates.into_iter().next()
}

pub(super) fn choose_primary_dimensions(
    mut candidates: Vec<PrimaryImageDimensionsCandidate>,
) -> Option<(u32, u32)> {
    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by(|a, b| match (a.reduced_resolution, b.reduced_resolution) {
        (false, true) => std::cmp::Ordering::Less,
        (true, false) => std::cmp::Ordering::Greater,
        _ => b
            .area()
            .cmp(&a.area())
            .then(b.width.max(b.height).cmp(&a.width.max(a.height))),
    });

    candidates
        .first()
        .map(|candidate| (candidate.width, candidate.height))
}

pub(super) fn is_reduced_resolution_ifd(
    new_subfile_type: Option<u32>,
    subfile_type: Option<u32>,
) -> bool {
    new_subfile_type.is_some_and(|value| value & 0x1 != 0) || subfile_type == Some(2)
}

pub(super) fn panasonic_image_dimension(start: Option<u32>, end: Option<u32>) -> Option<u32> {
    match (start, end) {
        (Some(start), Some(end)) if end > start => Some(end - start),
        _ => None,
    }
}

pub(super) fn candidate_from_range(
    source: &impl BlockingBinaryReader,
    start: u64,
    len: usize,
) -> Option<StructuredJpegCandidate> {
    if len < MIN_JPEG_BYTES || start.checked_add(u64::try_from(len).ok()?)? > source.len() {
        return None;
    }

    let probe_len = len.min(JPEG_PROBE_BYTES);
    let mut probe = source.read_range(start, probe_len)?;
    // A RAW sample without JPEG SOI cannot contain a late SOF; avoid reading its full payload.
    if !probe.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let (width, height) = match crate::jpeg::jpeg_dimensions(&probe) {
        Some(dimensions) => dimensions,
        None if probe_len < len => {
            let middle_len = len.min(JPEG_MIDDLE_PROBE_BYTES);
            let missing_len = middle_len.checked_sub(probe_len)?;
            if missing_len != 0 {
                let missing_start = start.checked_add(u64::try_from(probe_len).ok()?)?;
                probe.extend_from_slice(&source.read_range(missing_start, missing_len)?);
            }
            match crate::jpeg::jpeg_dimensions(&probe) {
                Some(dimensions) => dimensions,
                None if middle_len < len => {
                    let remaining_len = len.checked_sub(middle_len)?;
                    let remaining_start = start.checked_add(u64::try_from(middle_len).ok()?)?;
                    probe.extend_from_slice(&source.read_range(remaining_start, remaining_len)?);
                    crate::jpeg::jpeg_dimensions(&probe)?
                }
                None => return None,
            }
        }
        None => return None,
    };

    Some(StructuredJpegCandidate {
        source: StructuredCandidateSource::FileRange { start, len },
        width,
        height,
        byte_len: len,
    })
}

/// A JPEG stored as strips or tiles: read in place when contiguous, otherwise assembled.
pub(super) fn candidate_from_segments(
    source: &impl BlockingBinaryReader,
    offsets: &[u64],
    counts: &[u64],
) -> Option<StructuredJpegCandidate> {
    if offsets.is_empty() || offsets.len() != counts.len() {
        return None;
    }
    let mut segments = Vec::with_capacity(offsets.len());
    let mut total = 0usize;
    let mut contiguous = true;
    for (&offset, &count) in offsets.iter().zip(counts) {
        let len = usize::try_from(count).ok().filter(|len| *len > 0)?;
        if offset.checked_add(count)? > source.len() {
            return None;
        }
        contiguous &= offset == offsets[0] + total as u64;
        total = total.checked_add(len)?;
        segments.push((offset, len));
    }
    if contiguous {
        return candidate_from_range(source, offsets[0], total);
    }
    // Strips of one JPEG are disjoint file regions, so their total cannot
    // exceed the file itself; overlapping ranges would otherwise reserve many
    // times the file size from a crafted container.
    if u64::try_from(total).ok()? > source.len() {
        return None;
    }
    let mut bytes = Vec::with_capacity(total);
    for (offset, len) in segments {
        bytes.extend_from_slice(&source.read_range(offset, len)?);
    }
    candidate_from_bytes(bytes)
}

pub(super) fn candidate_from_bytes(bytes: Vec<u8>) -> Option<StructuredJpegCandidate> {
    if bytes.len() < MIN_JPEG_BYTES {
        return None;
    }
    let (width, height) = crate::jpeg::jpeg_dimensions(&bytes)?;
    Some(StructuredJpegCandidate {
        byte_len: bytes.len(),
        source: StructuredCandidateSource::InlineBytes(bytes),
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;

    struct RecordingSource {
        data: Vec<u8>,
        reads: RefCell<Vec<(u64, usize)>>,
    }

    impl BlockingBinaryReader for RecordingSource {
        fn read_range(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
            let start = usize::try_from(offset).ok()?;
            let end = start.checked_add(len)?;
            self.reads.borrow_mut().push((offset, len));
            Some(self.data.get(start..end)?.to_vec())
        }

        fn len(&self) -> u64 {
            self.data.len() as u64
        }
    }

    fn sof0(width: u16, height: u16) -> [u8; 10] {
        [
            0xFF,
            0xC0,
            0x00,
            0x08,
            0x08,
            (height >> 8) as u8,
            height as u8,
            (width >> 8) as u8,
            width as u8,
            0x01,
        ]
    }

    fn max_length_app_segment(marker: u8) -> Vec<u8> {
        let mut segment = vec![0xFF, marker, 0xFF, 0xFF];
        // Marker plus a maximum-length segment (length field and payload).
        segment.resize(2 + 65535, 0);
        segment
    }

    fn assert_exact_candidate_sha(
        candidate: StructuredJpegCandidate,
        source: &RecordingSource,
        start: usize,
        len: usize,
    ) {
        let expected = Sha256::digest(&source.data[start..start + len]);
        let extracted = candidate
            .into_bytes(source)
            .expect("read selected JPEG range");
        assert_eq!(Sha256::digest(&extracted), expected);
    }

    #[test]
    fn overlapping_strips_cannot_reserve_more_than_the_file() {
        // Two strips covering the same bytes assemble to twice the file, which
        // no real JPEG strip layout produces: reject it before reserving.
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&sof0(16, 16));
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg.resize(MIN_JPEG_BYTES, 0);
        let source = RecordingSource {
            data: jpeg.clone(),
            reads: RefCell::new(Vec::new()),
        };
        let len = jpeg.len() as u64;

        assert!(candidate_from_segments(&source, &[0, 0], &[len, len]).is_none());
        assert!(source.reads.borrow().is_empty());
    }

    #[test]
    fn non_jpeg_sample_stops_after_the_initial_prefix() {
        let len = 2 * 1024 * 1024;
        let source = RecordingSource {
            data: vec![0; len],
            reads: RefCell::new(Vec::new()),
        };

        assert!(candidate_from_range(&source, 0, len).is_none());
        assert_eq!(source.reads.borrow().as_slice(), &[(0, JPEG_PROBE_BYTES)]);
    }

    #[test]
    fn sofs_after_64k_stay_in_the_current_single_prefix() {
        let mut data = vec![0xFF, 0xD8];
        data.extend_from_slice(&max_length_app_segment(0xE0));
        // Model a SOF beyond the former 64 KiB probe but inside the current 256 KiB prefix.
        data.extend_from_slice(&sof0(200, 100));
        data.extend_from_slice(&[0xFF, 0xD9]);
        let total = 2 * 1024 * 1024;
        data.resize(total, 0);
        let source = RecordingSource {
            data,
            reads: RefCell::new(Vec::new()),
        };
        let candidate = candidate_from_range(&source, 0, total).unwrap();
        assert_eq!((candidate.width, candidate.height), (200, 100));
        assert_eq!(source.reads.borrow().as_slice(), &[(0, JPEG_PROBE_BYTES)]);
    }

    #[test]
    fn mid_sof_uses_only_the_bounded_middle_probe_and_preserves_exact_bytes() {
        let start = 37;
        let mut data = vec![0; start];
        data.extend_from_slice(&[0xFF, 0xD8]);
        for marker in [0xE0, 0xE1, 0xE0, 0xE1] {
            data.extend_from_slice(&max_length_app_segment(marker));
        }
        // Four maximum APP segments place SOF just beyond the 256 KiB prefix.
        data.extend_from_slice(&sof0(640, 480));
        data.extend_from_slice(&[0xFF, 0xD9]);
        let len = 2 * 1024 * 1024;
        data.resize(start + len, 0);
        let source = RecordingSource {
            data,
            reads: RefCell::new(Vec::new()),
        };
        let start_u64 = start as u64;
        let candidate = candidate_from_range(&source, start_u64, len).unwrap();
        assert_eq!((candidate.width, candidate.height), (640, 480));
        assert_eq!(candidate.byte_len, len);
        let probe_reads = source.reads.borrow().clone();
        let probe_bytes: usize = probe_reads.iter().map(|(_, size)| size).sum();
        assert_eq!(
            probe_reads,
            vec![
                (start_u64, JPEG_PROBE_BYTES),
                (
                    start_u64 + JPEG_PROBE_BYTES as u64,
                    JPEG_MIDDLE_PROBE_BYTES - JPEG_PROBE_BYTES
                ),
            ]
        );
        assert_eq!(probe_bytes, JPEG_MIDDLE_PROBE_BYTES);
        assert_exact_candidate_sha(candidate, &source, start, len);
    }

    #[test]
    fn very_late_sof_scans_the_remainder_once_and_preserves_exact_bytes() {
        let mut data = vec![0xFF, 0xD8];
        // Eight maximum APP segments put SOF just beyond the 512 KiB middle bound.
        for marker in [0xE0, 0xE1, 0xE0, 0xE1, 0xE0, 0xE1, 0xE0, 0xE1] {
            data.extend_from_slice(&max_length_app_segment(marker));
        }
        data.extend_from_slice(&sof0(640, 480));
        data.extend_from_slice(&[0xFF, 0xD9]);
        let len = 2 * 1024 * 1024;
        data.resize(len, 0);
        let source = RecordingSource {
            data,
            reads: RefCell::new(Vec::new()),
        };
        let candidate = candidate_from_range(&source, 0, len).unwrap();
        assert_eq!((candidate.width, candidate.height), (640, 480));
        assert_eq!(candidate.byte_len, len);
        let probe_reads = source.reads.borrow().clone();
        let probe_bytes: usize = probe_reads.iter().map(|(_, size)| size).sum();
        assert_eq!(
            probe_reads,
            vec![
                (0, JPEG_PROBE_BYTES),
                (
                    JPEG_PROBE_BYTES as u64,
                    JPEG_MIDDLE_PROBE_BYTES - JPEG_PROBE_BYTES,
                ),
                (
                    JPEG_MIDDLE_PROBE_BYTES as u64,
                    len - JPEG_MIDDLE_PROBE_BYTES,
                ),
            ]
        );
        assert_eq!(probe_bytes, len);
        assert_exact_candidate_sha(candidate, &source, 0, len);
    }
}
