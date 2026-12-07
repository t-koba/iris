use super::{
    encode_s3_component, S3Adapter, S3Client, CONDITIONAL_WRITE_RETRIES,
    S3_MULTIPART_COPY_VERSION_REQUIRED,
};
use aws_sdk_s3::config::interceptors::AfterDeserializationInterceptorContextRef;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::{ConfigBag, Intercept, RuntimeComponents};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::complete_multipart_upload::builders::CompleteMultipartUploadFluentBuilder;
use aws_sdk_s3::operation::create_multipart_upload::builders::CreateMultipartUploadFluentBuilder;
use aws_sdk_s3::operation::get_object_tagging::GetObjectTaggingOutput;
use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use aws_sdk_s3::primitives::{ByteStream, SdkBody};
use aws_sdk_s3::types::{CompletedPart, Tag};
use bytes::{BufMut, BytesMut};
use futures_util::stream::{FuturesUnordered, StreamExt};
use futures_util::Future;
use iris_core_domain::backend_adapter::CopyControl;
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::options::ConflictResolution;
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncReadExt};

pub(super) const SINGLE_PART_UPLOAD_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MULTIPART_CHUNK_BYTES: usize = 16 * 1024 * 1024;
const MULTIPART_UPLOAD_CONCURRENCY: usize = 8;

// AWS S3 limits: CopyObject caps at 5 GB; multipart copy has at most 10,000
// parts of up to 5 GiB (48.8 TiB by part arithmetic), but the object maximum is 50 TB.
// Use the smaller object cap: https://docs.aws.amazon.com/AmazonS3/latest/userguide/download-objects.html
// and https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html. Only the final part may
// be under 5 MiB.
pub(super) const COPY_OBJECT_MAX_BYTES: u64 = 5_000_000_000;
pub(super) const COPY_PART_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const MULTIPART_MAX_PARTS: u64 = 10_000;
const MULTIPART_PARTS_MAX_BYTES: u64 = MULTIPART_MAX_PARTS * COPY_PART_MAX_BYTES;
const S3_MAX_OBJECT_BYTES: u64 = 50_000_000_000_000;
const STREAMED_COPY_TARGET_PARTS: u64 = 1_000;
// GetObject serves at most 5 TB in one request, independently of multipart limits.
pub(super) const SINGLE_GET_MAX_BYTES: u64 = 5_000_000_000_000;
pub(super) const MULTIPART_MAX_OBJECT_BYTES: u64 =
    if S3_MAX_OBJECT_BYTES < MULTIPART_PARTS_MAX_BYTES {
        S3_MAX_OBJECT_BYTES
    } else {
        MULTIPART_PARTS_MAX_BYTES
    };

type MultipartUploadFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(i32, CompletedPart), BackendError>> + Send + 'a>>;

// Only a completion response carries a retryable status. Part/start/reader
// failures must never be mistaken for permission to replay a whole upload.
struct MultipartFailure {
    status: Option<u16>,
    error: Box<BackendError>,
}

impl From<BackendError> for MultipartFailure {
    fn from(error: BackendError) -> Self {
        Self {
            status: None,
            error: Box::new(error),
        }
    }
}

struct PendingCopyUpload {
    client: S3Client,
    bucket: String,
    key: String,
    id: String,
    runtime: tokio::runtime::Handle,
}

impl PendingCopyUpload {
    async fn abort(&mut self) {
        // If cleanup fails or is canceled, Drop retries it in the background.
        if abort_upload(&self.client, &self.bucket, &self.key, &self.id).await {
            self.id.clear();
        }
    }
}

impl Drop for PendingCopyUpload {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            let client = self.client.clone();
            let bucket = std::mem::take(&mut self.bucket);
            let key = std::mem::take(&mut self.key);
            let id = std::mem::take(&mut self.id);
            self.runtime
                .spawn(async move { abort_upload(&client, &bucket, &key, &id).await });
        }
    }
}

async fn abort_upload(client: &S3Client, bucket: &str, key: &str, id: &str) -> bool {
    match client
        .abort_multipart_upload()
        .bucket(bucket)
        .key(key)
        .upload_id(id)
        .send()
        .await
    {
        Ok(_) => true,
        Err(error)
            if error
                .as_service_error()
                .is_some_and(|service| service.is_no_such_upload()) =>
        {
            true
        }
        Err(_) => false,
    }
}

impl S3Adapter {
    // Shared server-side copy helper. Returns the committed destination key and,
    // when the same CompleteMultipartUpload response exposes one, its version id.
    // A missing version means the caller must use an unpinned destination ref so
    // checksum verification falls back to streaming; no later HEAD is consulted.
    pub(super) async fn copy_pinned_multipart(
        &self,
        src_key: &str,
        head: HeadObjectOutput,
        size: u64,
        destination: (&str, String),
        on_conflict: &ConflictResolution,
        control: Option<&dyn CopyControl>,
    ) -> Result<(String, Option<String>), BackendError> {
        let (requested_key, mut key) = destination;
        check_copy_cancelled(control)?;
        self.require_conditional_writes(on_conflict)?;
        let version = head
            .version_id
            .as_deref()
            .filter(|id| !id.is_empty() && *id != "null")
            .ok_or(BackendError::Unsupported {
                operation: S3_MULTIPART_COPY_VERSION_REQUIRED,
            })?;
        if size > MULTIPART_MAX_OBJECT_BYTES {
            return Err(BackendError::Unsupported {
                operation: "S3 copy exceeds the multipart object size limit",
            });
        }
        if head.missing_meta().is_some_and(|count| count != 0) {
            return Err(
                self.network_error("multipart copy", "pinned source metadata is incomplete")
            );
        }
        let client = self.client().await?;
        let tags = client
            .get_object_tagging()
            .bucket(&self.config.bucket)
            .key(src_key)
            .version_id(version)
            .send()
            .await
            .map_err(|error| self.network_error("get_object_tagging", error))?;
        self.verify_source_version("get_object_tagging", Some(version), tags.version_id())?;
        // Like CopyObject, carry user metadata and content headers, including
        // website redirects; ACL, storage class, and encryption use destination
        // defaults. The SDK exposes the HTTP Expires header through its typed field.
        #[allow(deprecated)]
        let expires = head.expires;
        if expires.is_none() && head.expires_string.is_some() {
            return Err(
                self.network_error("multipart copy", "pinned source Expires cannot be copied")
            );
        }
        let create = client
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .set_metadata(head.metadata)
            .set_cache_control(head.cache_control)
            .set_content_disposition(head.content_disposition)
            .set_content_encoding(head.content_encoding)
            .set_content_language(head.content_language)
            .set_content_type(head.content_type)
            .set_website_redirect_location(head.website_redirect_location)
            .set_expires(expires)
            .set_tagging(copy_tagging(tags.tag_set()));
        let copy_source = self.versioned_copy_source(src_key, version);

        for retry in 0..=CONDITIONAL_WRITE_RETRIES {
            check_copy_cancelled(control)?;
            let mut upload = self.start_copy_upload(client, &key, create.clone()).await?;

            let result = async {
                let parts = self
                    .copy_pinned_parts(&upload, &copy_source, version, size, control)
                    .await?;
                check_copy_cancelled(control)?;
                self.complete_multipart_copy(&mut upload, parts, on_conflict)
                    .await
            }
            .await;
            match result {
                Ok(version) => return Ok((key, version)),
                Err(failure) => {
                    if upload.id.is_empty() {
                        return Err(*failure.error); // Completion may have installed the object.
                    }
                    upload.abort().await;
                    check_copy_cancelled(control)?;
                    match self
                        .multipart_retry_key(
                            requested_key,
                            &key,
                            on_conflict,
                            retry,
                            failure.status,
                        )
                        .await?
                    {
                        Some(next) => key = next,
                        None => return Err(*failure.error),
                    }
                }
            }
        }
        unreachable!("bounded multipart copy loop always returns")
    }

    // Shared helper for versionless sources. Returns the committed destination key
    // and, when the same completion response exposes one, its version id.
    pub(super) async fn copy_streamed_multipart(
        &self,
        src_key: &str,
        head_size: u64,
        requested_key: &str,
        mut key: String,
        on_conflict: &ConflictResolution,
        control: Option<&dyn CopyControl>,
    ) -> Result<(String, Option<String>), BackendError> {
        check_copy_cancelled(control)?;
        self.require_conditional_writes(on_conflict)?;
        check_single_get_copy_size(head_size)?;
        let client = self.client().await?;

        for retry in 0..=CONDITIONAL_WRITE_RETRIES {
            check_copy_cancelled(control)?;
            // Each attempt streams one complete response. A destination conflict
            // starts a new GET; partial streams are never resumed or mixed.
            let source = client
                .get_object()
                .bucket(&self.config.bucket)
                .key(src_key)
                .customize()
                .interceptor(WholeGetResponse)
                .send()
                .await
                .map_err(|error| self.network_error("get_object", error))?;
            check_copy_cancelled(control)?;
            let size = source
                .content_length()
                .and_then(|length| u64::try_from(length).ok())
                .filter(|_| {
                    source.content_range().is_none() && source.delete_marker() != Some(true)
                })
                .ok_or_else(|| {
                    self.network_error("get_object", "invalid whole-object response length")
                })?;
            check_single_get_copy_size(size)?;
            #[allow(deprecated)]
            let expires = source.expires;
            if source.missing_meta().is_some_and(|count| count != 0)
                || (expires.is_none() && source.expires_string.is_some())
            {
                return Err(self.network_error("get_object", "source metadata is incomplete"));
            }

            // The key may have become versioned since HEAD. Pin the tag read if
            // GET identified a version; otherwise tags are a separate observation.
            let version = source
                .version_id()
                .filter(|id| !id.is_empty() && *id != "null");
            let tags = client
                .get_object_tagging()
                .bucket(&self.config.bucket)
                .key(src_key)
                .set_version_id(version.map(str::to_owned))
                .customize()
                .interceptor(CompleteTagSet)
                .send()
                .await
                .map_err(|error| self.network_error("get_object_tagging", error))?;
            check_copy_cancelled(control)?;
            if version
                != tags
                    .version_id()
                    .filter(|id| !id.is_empty() && *id != "null")
                || source
                    .tag_count()
                    .is_some_and(|count| usize::try_from(count) != Ok(tags.tag_set().len()))
            {
                return Err(
                    self.network_error("get_object_tagging", "source version or tag count changed")
                );
            }
            let create = client
                .create_multipart_upload()
                .bucket(&self.config.bucket)
                .set_metadata(source.metadata)
                .set_cache_control(source.cache_control)
                .set_content_disposition(source.content_disposition)
                .set_content_encoding(source.content_encoding)
                .set_content_language(source.content_language)
                .set_content_type(source.content_type)
                .set_website_redirect_location(source.website_redirect_location)
                .set_expires(expires)
                .set_tagging(copy_tagging(tags.tag_set()));
            check_copy_cancelled(control)?;
            let mut upload = self.start_copy_upload(client, &key, create).await?;
            let parts_result: Result<Vec<CompletedPart>, BackendError> = async {
                check_copy_cancelled(control)?;
                let part_size = streamed_copy_part_size(size);
                let count = size.div_ceil(part_size).max(1) as i32;
                let mut reader = source.body.into_async_read();
                let mut parts = Vec::with_capacity(count as usize);
                let mut remaining = size;
                for number in 1..=count {
                    check_copy_cancelled(control)?;
                    let length = remaining.min(part_size);
                    let (body, mut returned) = copy_part_body(reader, length);
                    let response = client
                        .upload_part()
                        .bucket(&upload.bucket)
                        .key(&key)
                        .upload_id(&upload.id)
                        .part_number(number)
                        .content_length(length as i64)
                        .body(body)
                        // This body consumes the one-shot GET stream. Retrying
                        // it could replay only a suffix or empty body.
                        .customize()
                        .config_override(
                            aws_sdk_s3::config::Builder::new()
                                .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled()),
                        )
                        .send()
                        .await
                        .map_err(|error| self.network_error("upload_part", error))?;
                    check_copy_cancelled(control)?;
                    reader = returned.try_recv().map_err(|_| {
                        self.network_error(
                            "upload_part",
                            "part did not consume the declared source length",
                        )
                    })?;
                    remaining -= length;
                    let token = response
                        .e_tag()
                        .filter(|token| !token.is_empty())
                        .ok_or_else(|| self.network_error("upload_part", "missing part ETag"))?;
                    parts.push(
                        CompletedPart::builder()
                            .part_number(number)
                            .e_tag(token)
                            .build(),
                    );
                }
                if reader
                    .read(&mut [0])
                    .await
                    .map_err(|error| self.network_error("get_object", error))?
                    != 0
                {
                    return Err(
                        self.network_error("get_object", "source body exceeds its content length")
                    );
                }
                check_copy_cancelled(control)?;
                Ok(parts)
            }
            .await;
            let result = match parts_result {
                Ok(parts) => {
                    if let Err(error) = check_copy_cancelled(control) {
                        upload.abort().await;
                        return Err(error);
                    }
                    self.complete_multipart_copy(&mut upload, parts, on_conflict)
                        .await
                }
                Err(error) => Err(MultipartFailure::from(error)),
            };
            match result {
                Ok(version) => {
                    upload.id.clear();
                    return Ok((key, version));
                }
                Err(failure) => {
                    if upload.id.is_empty() {
                        return Err(*failure.error); // Completion outcome is ambiguous.
                    }
                    upload.abort().await;
                    check_copy_cancelled(control)?;
                    match self
                        .multipart_retry_key(
                            requested_key,
                            &key,
                            on_conflict,
                            retry,
                            failure.status,
                        )
                        .await?
                    {
                        Some(next) => key = next,
                        None => return Err(*failure.error),
                    }
                }
            }
        }
        unreachable!("bounded streamed multipart copy loop always returns")
    }

    async fn start_copy_upload(
        &self,
        client: &S3Client,
        key: &str,
        create: CreateMultipartUploadFluentBuilder,
    ) -> Result<PendingCopyUpload, BackendError> {
        let create = create.key(key);
        let (client, bucket, upload_key) =
            (client.clone(), self.config.bucket.clone(), key.to_owned());
        // Let an issued Create finish even if the caller drops the future. If
        // its result is abandoned, the returned guard schedules the abort.
        tokio::spawn(async move {
            create.send().await.map(|response| {
                response
                    .upload_id()
                    .filter(|id| !id.is_empty())
                    .map(|id| PendingCopyUpload {
                        client,
                        bucket,
                        key: upload_key,
                        id: id.to_owned(),
                        runtime: tokio::runtime::Handle::current(),
                    })
            })
        })
        .await
        .map_err(|error| self.network_error("create_multipart_upload", error))?
        .map_err(|error| self.network_error("create_multipart_upload", error))?
        .ok_or_else(|| self.network_error("create_multipart_upload", "missing upload id"))
    }

    async fn copy_pinned_parts(
        &self,
        upload: &PendingCopyUpload,
        copy_source: &str,
        version: &str,
        size: u64,
        control: Option<&dyn CopyControl>,
    ) -> Result<Vec<CompletedPart>, BackendError> {
        let count = size.div_ceil(COPY_PART_MAX_BYTES);
        if count > MULTIPART_MAX_PARTS {
            return Err(BackendError::Unsupported {
                operation: "S3 copy exceeds the multipart part-count limit",
            });
        }
        let count = i32::try_from(count).map_err(|_| BackendError::Unsupported {
            operation: "S3 copy exceeds the multipart part-count limit",
        })?;
        let mut parts = Vec::with_capacity(count as usize);
        let mut start = 0u64;
        for number in 1..=count {
            let invalid_range = || self.network_error("upload_part_copy", "invalid source range");
            let length = size
                .checked_sub(start)
                .ok_or_else(invalid_range)?
                .min(COPY_PART_MAX_BYTES);
            let next = start.checked_add(length).ok_or_else(invalid_range)?;
            let end = next
                .checked_sub(1)
                .filter(|end| *end >= start)
                .ok_or_else(invalid_range)?;
            check_copy_cancelled(control)?;
            let response = upload
                .client
                .upload_part_copy()
                .bucket(&upload.bucket)
                .key(&upload.key)
                .upload_id(&upload.id)
                .part_number(number)
                .copy_source(copy_source)
                .copy_source_range(format!("bytes={start}-{end}"))
                .send()
                .await;
            check_copy_cancelled(control)?;
            let response =
                response.map_err(|error| self.network_error("upload_part_copy", error))?;
            self.verify_source_version(
                "upload_part_copy",
                Some(version),
                response.copy_source_version_id(),
            )?;
            let token = response
                .copy_part_result()
                .and_then(|part| part.e_tag())
                .filter(|token| !token.is_empty())
                .ok_or_else(|| self.network_error("upload_part_copy", "missing part ETag"))?;
            parts.push(
                CompletedPart::builder()
                    .part_number(number)
                    .e_tag(token)
                    .build(),
            );
            start = next;
        }
        Ok(parts)
    }

    pub(super) async fn put_object_bytes(
        &self,
        requested_key: &str,
        key: &str,
        data: Vec<u8>,
        on_conflict: &ConflictResolution,
    ) -> Result<(), BackendError> {
        self.require_conditional_writes(on_conflict)?;
        let conditional = !matches!(on_conflict, ConflictResolution::Overwrite);
        // ByteStream clones share these buffered bytes; no stream is re-read.
        let body = bytes::Bytes::from(data);
        let mut key = key.to_string();
        for retry in 0..=CONDITIONAL_WRITE_RETRIES {
            let error = match self
                .client()
                .await?
                .put_object()
                .bucket(&self.config.bucket)
                .key(&key)
                .set_if_none_match(conditional.then(|| "*".into()))
                .body(aws_sdk_s3::primitives::ByteStream::from(body.clone()))
                .send()
                .await
            {
                Ok(_) => return Ok(()),
                Err(error) => error,
            };
            let status = error
                .raw_response()
                .map(|response| response.status().as_u16());
            if conditional
                && retry < CONDITIONAL_WRITE_RETRIES
                && (status == Some(409)
                    || (status == Some(412) && matches!(on_conflict, ConflictResolution::Rename)))
            {
                key = self
                    .resolve_write_key_excluding(
                        requested_key.to_string(),
                        on_conflict,
                        (status == Some(412)).then_some(key.as_str()),
                    )
                    .await?;
            } else {
                return Err(self.write_error("put", &key, conditional, status, error));
            }
        }
        unreachable!("bounded put loop always returns")
    }

    pub(super) async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: i32,
        chunk: Vec<u8>,
    ) -> Result<CompletedPart, BackendError> {
        let response = self
            .client()
            .await?
            .upload_part()
            .bucket(&self.config.bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(part_number)
            .body(aws_sdk_s3::primitives::ByteStream::from(chunk))
            .send()
            .await
            .map_err(|error| self.network_error("upload_part", error))?;

        Ok(CompletedPart::builder()
            .part_number(part_number)
            .set_e_tag(response.e_tag().map(str::to_string))
            .build())
    }

    pub(super) async fn complete_multipart_upload_by_key(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<CompletedPart>,
        on_conflict: &ConflictResolution,
    ) -> Result<(), BackendError> {
        self.complete_multipart_upload_attempt(key, upload_id, parts, on_conflict)
            .await
            .map_err(|failure| *failure.error)
    }

    async fn complete_multipart_copy(
        &self,
        upload: &mut PendingCopyUpload,
        parts: Vec<CompletedPart>,
        on_conflict: &ConflictResolution,
    ) -> Result<Option<String>, MultipartFailure> {
        // Once completion starts, only a definitive rejection makes it safe to abort.
        // Disarm the drop guard and disable SDK retries so a lost response cannot be
        // followed by another completion (whose response could mask the first outcome).
        let id = std::mem::take(&mut upload.id);
        let conditional = !matches!(on_conflict, ConflictResolution::Overwrite);
        let operation = "complete_multipart_upload";
        let output = match self
            .complete_request(&upload.client, &upload.key, &id, parts, conditional)
            .customize()
            .config_override(
                aws_sdk_s3::config::Builder::new().retry_config(RetryConfig::disabled()),
            )
            .send()
            .await
        {
            // A successfully parsed completion response is authoritative. Part ETags are
            // opaque write tokens and are never treated as source-content proof.
            // The committed destination version, when exposed, is returned so the
            // caller can pin the copied revision without another lookup.
            Ok(output) => {
                return Ok(output
                    .version_id()
                    .filter(|id| !id.is_empty() && *id != "null")
                    .map(str::to_owned));
            }
            Err(error) => error,
        };
        let error = output;
        let status = error
            .raw_response()
            .map(|response| response.status().as_u16());
        let code = error
            .as_service_error()
            .and_then(ProvideErrorMetadata::code);
        let conflict = match (status, code) {
            (Some(409), Some("ConditionalRequestConflict"))
            | (Some(412), Some("PreconditionFailed")) => status,
            _ => None,
        };
        if matches!(error, SdkError::ConstructionFailure(_))
            || (matches!(status, Some(400..=499))
                && status != Some(408)
                && code.is_some_and(|code| code != "RequestTimeout"))
        {
            upload.id = id;
            Err(MultipartFailure {
                status: conflict,
                error: Box::new(self.write_error(
                    operation,
                    &upload.key,
                    conditional,
                    conflict,
                    error,
                )),
            })
        } else {
            Err(self
                .network_error(operation, format!("completion outcome is unknown: {error}"))
                .into())
        }
    }

    fn complete_request(
        &self,
        client: &S3Client,
        key: &str,
        upload_id: &str,
        parts: Vec<CompletedPart>,
        conditional: bool,
    ) -> CompleteMultipartUploadFluentBuilder {
        client
            .complete_multipart_upload()
            .set_if_none_match(conditional.then(|| "*".into()))
            .bucket(&self.config.bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(
                aws_sdk_s3::types::CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            )
    }

    async fn complete_multipart_upload_attempt(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<CompletedPart>,
        on_conflict: &ConflictResolution,
    ) -> Result<(), MultipartFailure> {
        self.require_conditional_writes(on_conflict)?;
        let conditional = !matches!(on_conflict, ConflictResolution::Overwrite);
        self.complete_request(self.client().await?, key, upload_id, parts, conditional)
            .send()
            .await
            .map_err(|error| {
                let status = error
                    .raw_response()
                    .map(|response| response.status().as_u16());
                MultipartFailure {
                    status,
                    error: Box::new(self.write_error(
                        "complete_multipart_upload",
                        key,
                        conditional,
                        status,
                        error,
                    )),
                }
            })?;
        Ok(())
    }

    pub(super) async fn start_multipart_upload(&self, key: &str) -> Result<String, BackendError> {
        let response = self
            .client()
            .await?
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(key)
            .send()
            .await
            .map_err(|error| self.network_error("create_multipart_upload", error))?;
        response
            .upload_id()
            .map(str::to_string)
            .ok_or_else(|| self.network_error("create_multipart_upload", "missing upload id"))
    }

    pub(super) async fn upload_multipart_chunks(
        &self,
        key: &str,
        chunks: Vec<Vec<u8>>,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        on_conflict: &ConflictResolution,
    ) -> Result<(), BackendError> {
        self.upload_multipart_attempt(key, chunks, reader, on_conflict)
            .await
            .map_err(|failure| *failure.error)
    }

    async fn upload_multipart_attempt(
        &self,
        key: &str,
        mut chunks: Vec<Vec<u8>>,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        on_conflict: &ConflictResolution,
    ) -> Result<(), MultipartFailure> {
        self.require_conditional_writes(on_conflict)?;
        let upload_id = self.start_multipart_upload(key).await?;

        let result = async {
            let mut parts = Vec::new();
            let mut in_flight = FuturesUnordered::<MultipartUploadFuture<'_>>::new();
            let mut part_number = 1i32;

            for chunk in chunks.drain(..) {
                enqueue_upload_part(self, key, &upload_id, part_number, chunk, &mut in_flight);
                if in_flight.len() >= MULTIPART_UPLOAD_CONCURRENCY {
                    parts.push(await_uploaded_part(&mut in_flight).await?);
                }
                part_number += 1;
            }

            loop {
                let chunk = read_chunk(&mut reader, MULTIPART_CHUNK_BYTES).await?;
                if chunk.is_empty() {
                    break;
                }
                enqueue_upload_part(self, key, &upload_id, part_number, chunk, &mut in_flight);
                if in_flight.len() >= MULTIPART_UPLOAD_CONCURRENCY {
                    parts.push(await_uploaded_part(&mut in_flight).await?);
                }
                part_number += 1;
            }

            while !in_flight.is_empty() {
                parts.push(await_uploaded_part(&mut in_flight).await?);
            }

            parts.sort_by_key(|(part_number, _)| *part_number);
            self.complete_multipart_upload_attempt(
                key,
                &upload_id,
                parts.into_iter().map(|(_, part)| part).collect(),
                on_conflict,
            )
            .await
        }
        .await;

        if result.is_err() {
            if let Some(client) = self.client.get() {
                abort_upload(client, &self.config.bucket, key, &upload_id).await;
            }
        }
        result
    }

    // Streamed writes and session completion cannot reconstruct consumed parts.
    // A buffered upload and a version-pinned copy can replay theirs.
    pub(super) async fn upload_buffered_multipart(
        &self,
        requested_key: &str,
        mut key: String,
        data: Vec<u8>,
        on_conflict: &ConflictResolution,
    ) -> Result<(), BackendError> {
        for retry in 0..=CONDITIONAL_WRITE_RETRIES {
            let chunks = data
                .chunks(MULTIPART_CHUNK_BYTES)
                .map(<[u8]>::to_vec)
                .collect();
            let failure = match self
                .upload_multipart_attempt(&key, chunks, Box::pin(tokio::io::empty()), on_conflict)
                .await
            {
                Ok(()) => return Ok(()),
                Err(failure) => failure,
            };
            match self
                .multipart_retry_key(requested_key, &key, on_conflict, retry, failure.status)
                .await?
            {
                Some(next) => key = next,
                None => return Err(*failure.error),
            }
        }
        unreachable!("bounded multipart loop always returns")
    }

    async fn multipart_retry_key(
        &self,
        requested_key: &str,
        key: &str,
        on_conflict: &ConflictResolution,
        retry: usize,
        status: Option<u16>,
    ) -> Result<Option<String>, BackendError> {
        if retry < CONDITIONAL_WRITE_RETRIES
            && !matches!(on_conflict, ConflictResolution::Overwrite)
            && (status == Some(409)
                || (status == Some(412) && matches!(on_conflict, ConflictResolution::Rename)))
        {
            self.resolve_write_key_excluding(
                requested_key.to_owned(),
                on_conflict,
                (status == Some(412)).then_some(key),
            )
            .await
            .map(Some)
        } else {
            Ok(None)
        }
    }

    pub(super) async fn upload_from_reader(
        &self,
        requested_key: &str,
        key: &str,
        mut reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: &ConflictResolution,
    ) -> Result<(), BackendError> {
        if content_length.is_some_and(|len| len <= SINGLE_PART_UPLOAD_MAX_BYTES as u64) {
            let small = read_chunk(&mut reader, SINGLE_PART_UPLOAD_MAX_BYTES).await?;
            return self
                .put_object_bytes(requested_key, key, small, on_conflict)
                .await;
        }

        let first_chunk = read_chunk(&mut reader, MULTIPART_CHUNK_BYTES).await?;
        if first_chunk.is_empty() {
            return self
                .put_object_bytes(requested_key, key, Vec::new(), on_conflict)
                .await;
        }

        if content_length.is_none() && first_chunk.len() < SINGLE_PART_UPLOAD_MAX_BYTES {
            let second_chunk = read_chunk(&mut reader, MULTIPART_CHUNK_BYTES).await?;
            if second_chunk.is_empty() {
                return self
                    .put_object_bytes(requested_key, key, first_chunk, on_conflict)
                    .await;
            }
            return self
                .upload_multipart_chunks(key, vec![first_chunk, second_chunk], reader, on_conflict)
                .await;
        }

        self.upload_multipart_chunks(key, vec![first_chunk], reader, on_conflict)
            .await
    }
}

fn copy_tagging(tags: &[Tag]) -> Option<String> {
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
struct WholeGetResponse;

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
struct CompleteTagSet;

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

pub(super) fn check_copy_cancelled(control: Option<&dyn CopyControl>) -> Result<(), BackendError> {
    control.map_or(Ok(()), CopyControl::check_cancelled)
}

fn check_single_get_copy_size(size: u64) -> Result<(), BackendError> {
    if size > SINGLE_GET_MAX_BYTES {
        return Err(BackendError::Unsupported {
            operation: "S3 versionless copy exceeds the 5 TB single GetObject limit",
        });
    }
    Ok(())
}

fn streamed_copy_part_size(size: u64) -> u64 {
    size.div_ceil(STREAMED_COPY_TARGET_PARTS)
        .max(MULTIPART_CHUNK_BYTES as u64)
        .min(COPY_PART_MAX_BYTES)
}

fn copy_part_body<R: AsyncRead + Unpin + Send + 'static>(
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

fn enqueue_upload_part<'a>(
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

async fn await_uploaded_part(
    in_flight: &mut FuturesUnordered<MultipartUploadFuture<'_>>,
) -> Result<(i32, CompletedPart), BackendError> {
    in_flight.next().await.ok_or_else(|| {
        BackendError::Internal(Box::new(std::io::Error::other(
            "multipart upload queue unexpectedly empty",
        )))
    })?
}

#[cfg(test)]
#[tokio::test]
async fn streamed_copy_grows_part_length_without_growing_stream_buffers() {
    let part_size = streamed_copy_part_size(SINGLE_GET_MAX_BYTES);
    assert!(part_size > MULTIPART_CHUNK_BYTES as u64);
    assert!(part_size <= COPY_PART_MAX_BYTES);
    assert_eq!(
        SINGLE_GET_MAX_BYTES.div_ceil(part_size),
        STREAMED_COPY_TARGET_PARTS
    );
    assert!(SINGLE_GET_MAX_BYTES.div_ceil(part_size) <= MULTIPART_MAX_PARTS);

    let length = MULTIPART_CHUNK_BYTES as u64 + 1;
    let (mut body, mut returned) = copy_part_body(tokio::io::repeat(42), length);
    assert!(returned.try_recv().is_err());
    let mut count = 0;
    while let Some(chunk) = body.try_next().await.unwrap() {
        assert!(!chunk.is_empty() && chunk.len() <= MULTIPART_CHUNK_BYTES);
        count += chunk.len() as u64;
    }
    assert_eq!(count, length);
    assert_eq!(returned.try_recv().unwrap().read_u8().await.unwrap(), 42);
}
