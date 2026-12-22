use super::*;

pub(super) fn copy_tagging(tags: &[Tag]) -> Option<String> {
    (!tags.is_empty()).then(|| {
        tags.iter()
            .map(|tag| {
                format!(
                    "{}={}",
                    encode_s3_component(tag.key(), false),
                    encode_s3_component(tag.value(), false)
                )
            })
            .collect::<Vec<_>>()
            .join("&")
    })
}

#[derive(Debug)]
pub(super) struct WholeGetResponse;

impl Intercept for WholeGetResponse {
    fn name(&self) -> &'static str {
        "WholeGetResponse"
    }

    fn read_after_deserialization(
        &self,
        context: &AfterDeserializationInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if context.output_or_error().is_ok() && context.response().status().as_u16() != 200 {
            return Err("expected HTTP 200 for a whole-object S3 GET".into());
        }
        Ok(())
    }
}

// The SDK fills in missing required XML fields with defaults. Check that an
// empty tag set/value was actually sent rather than invented by deserialization.
#[derive(Debug)]
pub(super) struct CompleteTagSet;

impl Intercept for CompleteTagSet {
    fn name(&self) -> &'static str {
        "CompleteTagSet"
    }

    fn read_after_deserialization(
        &self,
        context: &AfterDeserializationInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use xml::reader::XmlEvent::{EndElement, StartElement};
        let Ok(output) = context.output_or_error() else {
            return Ok(());
        };
        let output = output
            .downcast_ref::<GetObjectTaggingOutput>()
            .ok_or("expected tag response")?;
        let body = context
            .response()
            .body()
            .bytes()
            .ok_or("missing tag response body")?;
        let mut elements =
            xml::EventReader::new(body)
                .into_iter()
                .filter_map(|event| match event {
                    Ok(StartElement { name, .. }) => Some((true, name.local_name)),
                    Ok(EndElement { name }) => Some((false, name.local_name)),
                    Err(_) => Some((false, String::new())),
                    _ => None,
                });
        let mut expect = |start, name| {
            elements
                .next()
                .is_some_and(|(s, n)| s == start && n == name)
        };
        if expect(true, "Tagging")
            && expect(true, "TagSet")
            && output.tag_set().iter().all(|_| {
                expect(true, "Tag")
                    && expect(true, "Key")
                    && expect(false, "Key")
                    && expect(true, "Value")
                    && expect(false, "Value")
                    && expect(false, "Tag")
            })
            && expect(false, "TagSet")
            && expect(false, "Tagging")
            && elements.next().is_none()
        {
            Ok(())
        } else {
            Err("incomplete S3 tag set".into())
        }
    }
}

pub(crate) fn check_copy_cancelled(control: Option<&dyn CopyControl>) -> Result<(), BackendError> {
    control.map_or(Ok(()), CopyControl::check_cancelled)
}

pub(super) fn check_single_get_copy_size(size: u64) -> Result<(), BackendError> {
    if size > SINGLE_GET_MAX_BYTES {
        return Err(BackendError::Unsupported {
            operation: "S3 versionless copy exceeds the 5 TB single GetObject limit",
        });
    }
    Ok(())
}

pub(super) fn streamed_copy_part_size(size: u64) -> u64 {
    size.div_ceil(STREAMED_COPY_TARGET_PARTS)
        .max(MULTIPART_CHUNK_BYTES as u64)
        .min(COPY_PART_MAX_BYTES)
}

pub(super) fn copy_part_body<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    length: u64,
) -> (ByteStream, tokio::sync::oneshot::Receiver<R>) {
    let (sender, returned) = tokio::sync::oneshot::channel();
    if length == 0 {
        let _ = sender.send(reader);
        return (ByteStream::default(), returned);
    }
    let stream =
        futures_util::stream::try_unfold(Some((reader, length, sender)), |state| async move {
            let Some((mut reader, remaining, sender)) = state else {
                return Ok(None);
            };
            // Bound each read independently of the UploadPart request length.
            let limit = remaining.min(MULTIPART_CHUNK_BYTES as u64) as usize;
            let mut chunk = BytesMut::with_capacity(limit);
            let read = reader.read_buf(&mut (&mut chunk).limit(limit)).await?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short S3 source body",
                ));
            }
            let next = if remaining == read as u64 {
                // HTTP may not poll again after receiving the last payload bytes.
                let _ = sender.send(reader);
                None
            } else {
                Some((reader, remaining - read as u64, sender))
            };
            Ok(Some((chunk.freeze(), next)))
        });
    (
        ByteStream::new(SdkBody::from_body_1_x(reqwest::Body::wrap_stream(stream))),
        returned,
    )
}

pub(super) async fn read_chunk(
    reader: &mut Pin<Box<dyn AsyncRead + Send>>,
    chunk_size: usize,
) -> Result<Vec<u8>, BackendError> {
    let mut buffer = vec![0u8; chunk_size];
    let mut bytes_read = 0usize;
    while bytes_read < chunk_size {
        let read_now = reader
            .read(&mut buffer[bytes_read..])
            .await
            .map_err(|error| BackendError::Internal(Box::new(error)))?;
        if read_now == 0 {
            break;
        }
        bytes_read += read_now;
    }
    buffer.truncate(bytes_read);
    Ok(buffer)
}

pub(super) fn enqueue_upload_part<'a>(
    adapter: &'a S3Adapter,
    key: &'a str,
    upload_id: &'a str,
    part_number: i32,
    chunk: Vec<u8>,
    in_flight: &mut FuturesUnordered<MultipartUploadFuture<'a>>,
) {
    in_flight.push(Box::pin(async move {
        adapter
            .upload_part(key, upload_id, part_number, chunk)
            .await
            .map(|part| (part_number, part))
    }));
}

pub(super) async fn await_uploaded_part(
    in_flight: &mut FuturesUnordered<MultipartUploadFuture<'_>>,
) -> Result<(i32, CompletedPart), BackendError> {
    in_flight.next().await.ok_or_else(|| {
        BackendError::Internal(Box::new(std::io::Error::other(
            "multipart upload queue unexpectedly empty",
        )))
    })?
}
