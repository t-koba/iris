use crate::s3::capabilities::s3_capabilities;
use async_trait::async_trait;
use aws_sdk_s3::operation::get_object_attributes::GetObjectAttributesOutput;
use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use aws_sdk_s3::types::{ChecksumType, EncodingType, ObjectAttributes};
use aws_sdk_s3::Client as S3Client;
use base64::{prelude::BASE64_STANDARD, Engine as _};

mod client_builder;
mod multipart;
#[cfg(test)]
mod tests;

use iris_core_domain::backend_adapter::{
    BackendAdapter, CopyControl, PinnedMoveChecksumEvidence, PinnedObjectChecksum,
};
use iris_core_domain::types::capability::CapabilitySet;
use iris_core_domain::types::error::{BackendError, NetworkErrorDetail};
use iris_core_domain::types::list::{
    EntryNameOnly, EntryWithMeta, ListCursor, ListPage, ListedEntry,
};
use iris_core_domain::types::metadata::{MetadataLevel, MetadataResult};
use iris_core_domain::types::multipart::{MultipartPart, MultipartUploadSession};
use iris_core_domain::types::object::{
    BackendId, ObjectContext, ObjectKey, ObjectRef, ObjectSizeHint, StableId,
};
use iris_core_domain::types::operation::{OperationKind, OperationTicket, TicketId, WriteOutcome};
use iris_core_domain::types::options::{ConflictResolution, CopyOptions, DeleteMode, MoveOptions};
use iris_core_domain::types::progress::ByteRange;
use iris_core_domain::types::read_handle::ReadHandle;
use iris_core_domain::types::session::BackendSession;
use multipart::{
    check_copy_cancelled, COPY_OBJECT_MAX_BYTES, MULTIPART_CHUNK_BYTES, SINGLE_GET_MAX_BYTES,
    SINGLE_PART_UPLOAD_MAX_BYTES,
};
use std::borrow::Cow;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::AsyncRead;
use tokio::sync::OnceCell;

const LIST_OBJECTS_PAGE_SIZE: i32 = 1_000;
// Application retries, in addition to the SDK transport retry policy.
const CONDITIONAL_WRITE_RETRIES: usize = 3;

pub const S3_CUSTOM_ENDPOINT_CONDITIONAL_WRITES_UNCONFIRMED: &str =
    "s3_custom_endpoint_conditional_writes_unconfirmed";

#[derive(Clone, Debug)]
pub struct S3Config {
    pub bucket: String,
    pub prefix: Option<String>,
    pub endpoint_url: Option<String>,
    /// User confirmation of all required conditional-write semantics for a custom endpoint.
    /// Defaults to false in saved connections; ignored for the default AWS endpoint.
    pub custom_endpoint_conditional_writes_confirmed: bool,
    pub region: String,
}

/// S3-compatible adapter: range GETs for partial reads and server-side copy within a bucket.
/// Copy-delete moves on the AWS endpoint remove only the captured non-null object version.
/// Pinned Moves capture the exact destination version from `CopyObject` or
/// `CompleteMultipartUpload` and may skip body
/// GETs when AWS returns comparable full-object SHA-256 checksums for the exact pinned
/// source and destination revisions; composite, missing, or unavailable checksums fall back
/// to streaming SHA-256, and definite mismatches fail closed. Pinned S3-source Moves above
/// 5 TB are refused before copying; full-object reads over the single-GetObject limit are
/// rejected before their bytes are exposed, even though multipart copy supports larger objects.
///
/// Non-overwrite writes require the endpoint to honor `If-None-Match: *` on
/// PutObject, CopyObject, and CompleteMultipartUpload. AWS documents these
/// conditional writes (including 412/409 conflicts):
/// <https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html>.
/// Iris does not test custom providers. Custom endpoints are disabled for these
/// writes until the user explicitly confirms support for all three operations;
/// an endpoint that ignores the header cannot provide the no-overwrite guarantee. HEAD only selects a key;
/// the conditional final write protects against concurrent creators.
pub struct S3Adapter {
    config: S3Config,
    backend_id: BackendId,
    client: OnceCell<S3Client>,
    ticket_counter: AtomicU64,
}

// The version belongs to a specific bucket and request key, not just the displayed name
// or an ETag. Keep it out of persisted refs and debug output.
struct MoveSourceVersion {
    object: ObjectKey,
    bucket: String,
    key: String,
    id: String,
}

// Exact destination revision committed by a pinned server-side copy. Like the source
// pin, it binds a key in this bucket to one immutable version for reads and checksum
// verification; only the source pin may authorize deletion.
struct MoveDestinationVersion {
    object: ObjectKey,
    bucket: String,
    key: String,
    id: String,
}

const S3_MULTIPART_COPY_VERSION_REQUIRED: &str =
    "S3 multipart copy requires a non-null source VersionId";
const S3_MOVE_VERSION_REQUIRED: &str = "S3 move requires a non-null source VersionId";
const S3_MOVE_CUSTOM_ENDPOINT: &str = "S3 move requires the default AWS endpoint";
const S3_MOVE_VERIFY_SIZE_LIMIT: &str =
    "S3 move source exceeds the 5 TB single-GetObject verification limit";
const S3_GET_SIZE_LIMIT: &str = "S3 GetObject response exceeds the 5 TB single-request limit";
const S3_GET_SIZE_UNKNOWN: &str = "S3 GetObject response has no known length for the 5 TB limit";

impl S3Adapter {
    async fn client(&self) -> Result<&S3Client, BackendError> {
        self.client
            .get_or_try_init(|| client_builder::build_client(&self.config))
            .await
    }

    fn object_key(&self, object: &ObjectRef) -> String {
        match &self.config.prefix {
            Some(prefix) => format!("{prefix}{}", object.display_path),
            None => object.display_path.clone(),
        }
    }

    fn move_version<'a>(
        &self,
        object: &'a ObjectRef,
        key: &str,
    ) -> Result<Option<&'a str>, BackendError> {
        let Some(version) = object
            .context
            .as_ref()
            .and_then(|ctx| ctx.downcast_ref::<MoveSourceVersion>())
        else {
            return Ok(None);
        };
        if self.config.endpoint_url.is_some() {
            return Err(BackendError::Unsupported {
                operation: S3_MOVE_CUSTOM_ENDPOINT,
            });
        }
        if version.object != object.key
            || object.key.backend_id != self.backend_id
            || version.bucket != self.config.bucket
            || version.key != key
        {
            return Err(BackendError::Unsupported {
                operation: "S3 move source version belongs to a different object",
            });
        }
        Ok(Some(&version.id))
    }

    fn destination_version<'a>(
        &self,
        object: &'a ObjectRef,
        key: &str,
    ) -> Result<Option<&'a str>, BackendError> {
        let Some(version) = object
            .context
            .as_ref()
            .and_then(|ctx| ctx.downcast_ref::<MoveDestinationVersion>())
        else {
            return Ok(None);
        };
        if self.config.endpoint_url.is_some() {
            return Err(BackendError::Unsupported {
                operation: S3_MOVE_CUSTOM_ENDPOINT,
            });
        }
        if version.object != object.key
            || object.key.backend_id != self.backend_id
            || version.bucket != self.config.bucket
            || version.key != key
        {
            return Err(BackendError::Unsupported {
                operation: "S3 move destination version belongs to a different object",
            });
        }
        Ok(Some(&version.id))
    }

    /// Exact pinned revision for fallback streaming reads: the source pin when
    /// present, otherwise the destination pin captured by a pinned copy.
    fn pinned_revision<'a>(
        &self,
        object: &'a ObjectRef,
        key: &str,
    ) -> Result<Option<&'a str>, BackendError> {
        if let Some(version) = self.move_version(object, key)? {
            return Ok(Some(version));
        }
        self.destination_version(object, key)
    }

    fn pinned_destination_ref(
        &self,
        dst: &ObjectRef,
        dst_key: &str,
        version: Option<&str>,
    ) -> Result<ObjectRef, BackendError> {
        let display_path = self.display_path_from_key(dst_key)?;
        let mut destination = ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(dst_key.to_owned()),
            },
            parent_stable_id: dst.parent_stable_id.clone(),
            display_path,
        };
        if let Some(id) = version.filter(|id| !id.is_empty() && *id != "null") {
            destination.context = Some(ObjectContext::new(MoveDestinationVersion {
                object: destination.key.clone(),
                bucket: self.config.bucket.clone(),
                key: dst_key.to_owned(),
                id: id.to_owned(),
            }));
        }
        Ok(destination)
    }

    async fn get_object_attributes(
        &self,
        key: &str,
        version: &str,
    ) -> Result<GetObjectAttributesOutput, BackendError> {
        self.client()
            .await?
            .get_object_attributes()
            .bucket(&self.config.bucket)
            .key(key)
            .version_id(version)
            .object_attributes(ObjectAttributes::Checksum)
            .object_attributes(ObjectAttributes::ObjectSize)
            .send()
            .await
            .map_err(|e| self.network_error("get_object_attributes", e))
    }

    /// Validated per-revision evidence, or `None` when AWS offers no comparable
    /// checksum for this exact revision.
    fn validated_pinned_checksum(
        output: &GetObjectAttributesOutput,
    ) -> Option<PinnedObjectChecksum> {
        let (sha256, size) = Self::full_object_sha256(output)?;
        let size = u64::try_from(size).ok()?;
        Some(PinnedObjectChecksum { sha256, size })
    }

    /// Exact 32-byte SHA-256 for a full object, or `None` when AWS offers no
    /// comparable evidence. Only `ChecksumType::FullObject` with valid Base64
    /// and a valid length counts; composite, unknown, missing, or malformed
    /// checksums are not evidence. ETags are never used.
    fn full_object_sha256(output: &GetObjectAttributesOutput) -> Option<([u8; 32], i64)> {
        let checksum = output.checksum()?;
        if checksum.checksum_type() != Some(&ChecksumType::FullObject) {
            return None;
        }
        let encoded = checksum.checksum_sha256()?;
        let decoded = BASE64_STANDARD.decode(encoded).ok()?;
        if decoded.len() != 32 {
            return None;
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&decoded);
        let size = output.object_size()?;
        if size < 0 {
            return None;
        }
        Some((digest, size))
    }

    // Encode the key and opaque version separately so neither can change the query.
    fn versioned_copy_source(&self, key: &str, version: &str) -> String {
        format!(
            "{}/{}?versionId={}",
            self.config.bucket,
            encode_s3_component(key, true),
            encode_s3_component(version, false),
        )
    }

    // One S3 server-side copy used by both ordinary copies and the pinned-Move
    // hook. Resolves the destination, probes the source when required, and
    // performs the single-part CopyObject loop or a multipart copy. Returns the
    // committed destination key with the version id from the same CopyObject or
    // CompleteMultipartUpload response when usable (`Some` only for non-empty,
    // non-`"null"` ids); otherwise returns `None` so callers fall back to an
    // unpinned destination ref. Cancellation, stale-listing guidance,
    // conflict retries, custom-endpoint behavior, and multipart semantics match
    // the long-standing ordinary copy path.
    async fn copy_object_shared(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: &CopyOptions,
        control: Option<&dyn CopyControl>,
    ) -> Result<(String, Option<String>), BackendError> {
        check_copy_cancelled(control)?;
        let src_key = self.object_key(src);
        let move_version = self.move_version(src, &src_key)?;
        let requested_dst_key = self.object_key(dst);
        let mut dst_key = self
            .resolve_write_key(requested_dst_key.clone(), &options.on_conflict)
            .await?;
        check_copy_cancelled(control)?;
        let listed_small = src
            .context
            .as_ref()
            .and_then(|ctx| ctx.downcast_ref::<ObjectSizeHint>())
            .is_some_and(|size| size.0 <= COPY_OBJECT_MAX_BYTES);
        let stale_small_hint =
            self.config.endpoint_url.is_none() && move_version.is_none() && listed_small;
        let probe_source =
            move_version.is_some() || (self.config.endpoint_url.is_none() && !listed_small);
        let copy_version = if !probe_source {
            // A listing can be stale: keep the single-request copy route. AWS
            // reports the >5 GB limit as InvalidRequest, which has other causes,
            // so no CopyObject error safely identifies a size-only fallback.
            // Custom endpoints also retain their existing CopyObject behavior.
            None
        } else {
            let head = self.head_key(&src_key, move_version).await?;
            self.verify_source_version("copy", move_version, head.version_id())?;
            let size = head
                .content_length()
                .and_then(|size| u64::try_from(size).ok())
                .filter(|_| head.delete_marker() != Some(true))
                .ok_or_else(|| {
                    self.network_error("copy", "invalid source length or delete marker")
                })?;
            if move_version.is_some() && size > SINGLE_GET_MAX_BYTES {
                return Err(BackendError::Unsupported {
                    operation: S3_MOVE_VERIFY_SIZE_LIMIT,
                });
            }
            if size > COPY_OBJECT_MAX_BYTES {
                if move_version.is_none() && matches!(head.version_id(), None | Some("" | "null")) {
                    return self
                        .copy_streamed_multipart(
                            &src_key,
                            size,
                            &requested_dst_key,
                            dst_key,
                            &options.on_conflict,
                            control,
                        )
                        .await;
                } else {
                    return self
                        .copy_pinned_multipart(
                            &src_key,
                            head,
                            size,
                            (&requested_dst_key, dst_key),
                            &options.on_conflict,
                            control,
                        )
                        .await;
                }
            }
            // Ordinary small copies retain current-object CopyObject permissions;
            // only a Move must carry its previously captured source version here.
            if move_version.is_some() {
                head.version_id.filter(|id| !id.is_empty())
            } else {
                None
            }
        };
        let copy_source = match copy_version.as_deref() {
            Some(id) => self.versioned_copy_source(&src_key, id),
            None => format!(
                "{}/{}",
                self.config.bucket,
                encode_s3_component(&src_key, true),
            ),
        };
        let conditional = !matches!(options.on_conflict, ConflictResolution::Overwrite);
        for retry in 0..=CONDITIONAL_WRITE_RETRIES {
            check_copy_cancelled(control)?;
            let error = match self
                .client()
                .await?
                .copy_object()
                .bucket(&self.config.bucket)
                .copy_source(&copy_source)
                .key(&dst_key)
                .set_if_none_match(conditional.then(|| "*".into()))
                .customize()
                .config_override(
                    aws_sdk_s3::config::Builder::new()
                        .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled()),
                )
                .send()
                .await
            {
                Ok(output) => {
                    self.verify_source_version(
                        "copy",
                        copy_version.as_deref(),
                        output.copy_source_version_id(),
                    )?;
                    let version = output
                        .version_id()
                        .filter(|id| !id.is_empty() && *id != "null")
                        .map(str::to_owned);
                    return Ok((dst_key, version));
                }
                Err(error) => error,
            };
            let status = error
                .raw_response()
                .map(|response| response.status().as_u16());
            if status == Some(412)
                && matches!(options.on_conflict, ConflictResolution::Rename)
                && retry < CONDITIONAL_WRITE_RETRIES
            {
                check_copy_cancelled(control)?;
                dst_key = self
                    .resolve_write_key_excluding(
                        requested_dst_key.clone(),
                        &options.on_conflict,
                        Some(&dst_key),
                    )
                    .await?;
            } else if stale_small_hint && status == Some(400) {
                return Err(BackendError::SourceListingMayBeStale {
                    detail: error.to_string(),
                });
            } else {
                return Err(self.write_error("copy", &dst_key, conditional, status, error));
            }
        }
        unreachable!("bounded copy loop always returns")
    }

    fn verify_source_version(
        &self,
        operation: &str,
        expected: Option<&str>,
        actual: Option<&str>,
    ) -> Result<(), BackendError> {
        if expected.is_some() && expected != actual {
            return Err(self.network_error(
                operation,
                "response did not identify the pinned source version",
            ));
        }
        Ok(())
    }

    async fn head_key(
        &self,
        key: &str,
        version: Option<&str>,
    ) -> Result<HeadObjectOutput, BackendError> {
        self.client()
            .await?
            .head_object()
            .bucket(&self.config.bucket)
            .key(key)
            .set_version_id(version.map(str::to_owned))
            .send()
            .await
            .map_err(|e| self.network_error("head", e))
    }

    async fn delete_key(&self, key: &str, version: Option<&str>) -> Result<(), BackendError> {
        self.client()
            .await?
            .delete_object()
            .bucket(&self.config.bucket)
            .key(key)
            .set_version_id(version.map(str::to_owned))
            .send()
            .await
            .map_err(|e| self.network_error("delete", e))?;
        Ok(())
    }

    fn display_path_from_key(&self, key: &str) -> Result<String, BackendError> {
        let prefix = self.config.prefix.as_deref().unwrap_or("");
        let stripped = key.strip_prefix(prefix).ok_or_else(|| {
            BackendError::Internal(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "S3 key '{}' does not start with configured prefix '{}'",
                    key, prefix
                ),
            )))
        })?;
        Ok(stripped.to_string())
    }

    // ListObjectsV2 URL encoding is not form encoding: '+' stays literal.
    // Decode only when the response opts in, and never decode a result twice.
    fn list_key<'a>(&self, key: &'a str, url_encoded: bool) -> Result<Cow<'a, str>, BackendError> {
        if !url_encoded || !key.contains('%') {
            return Ok(Cow::Borrowed(key));
        }
        let invalid = || self.network_error("list_objects_v2", "invalid URL-encoded key or prefix");
        let mut decoded = Vec::with_capacity(key.len());
        let mut bytes = key.bytes();
        while let Some(byte) = bytes.next() {
            decoded.push(if byte == b'%' {
                let high = bytes.next().and_then(|b| (b as char).to_digit(16));
                let low = bytes.next().and_then(|b| (b as char).to_digit(16));
                match (high, low) {
                    (Some(high), Some(low)) => (high * 16 + low) as u8,
                    _ => return Err(invalid()),
                }
            } else {
                byte
            });
        }
        String::from_utf8(decoded)
            .map(Cow::Owned)
            .map_err(|_| invalid())
    }

    fn next_ticket(&self, kind: OperationKind) -> OperationTicket {
        let id = self.ticket_counter.fetch_add(1, Ordering::Relaxed);
        OperationTicket {
            id: TicketId(id),
            kind,
        }
    }

    async fn object_exists(&self, key: &str) -> Result<bool, BackendError> {
        let res = self
            .client()
            .await?
            .head_object()
            .bucket(&self.config.bucket)
            .key(key)
            .send()
            .await;

        match res {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_not_found()) =>
            {
                Ok(false)
            }
            Err(error) => Err(self.network_error("head_object", error)),
        }
    }

    fn require_conditional_writes(
        &self,
        on_conflict: &ConflictResolution,
    ) -> Result<(), BackendError> {
        if !matches!(on_conflict, ConflictResolution::Overwrite)
            && self.config.endpoint_url.is_some()
            && !self.config.custom_endpoint_conditional_writes_confirmed
        {
            return Err(BackendError::Unsupported {
                operation: S3_CUSTOM_ENDPOINT_CONDITIONAL_WRITES_UNCONFIRMED,
            });
        }
        Ok(())
    }

    async fn resolve_write_key(
        &self,
        requested_key: String,
        on_conflict: &ConflictResolution,
    ) -> Result<String, BackendError> {
        self.resolve_write_key_excluding(requested_key, on_conflict, None)
            .await
    }

    // A 412 establishes that this key was occupied, even if a subsequent HEAD
    // would race with a delete. Rename must advance rather than reuse that key.
    async fn resolve_write_key_excluding(
        &self,
        requested_key: String,
        on_conflict: &ConflictResolution,
        occupied: Option<&str>,
    ) -> Result<String, BackendError> {
        self.require_conditional_writes(on_conflict)?;
        match on_conflict {
            // Overwrite does not depend on an existence check.
            ConflictResolution::Overwrite => Ok(requested_key),
            _ if occupied != Some(requested_key.as_str())
                && !self.object_exists(&requested_key).await? =>
            {
                Ok(requested_key)
            }
            ConflictResolution::Rename => {
                let (base, ext) = split_key_extension(&requested_key);
                let mut counter = 1u32;
                loop {
                    let candidate = format!("{} ({}){}", base, counter, ext);
                    if occupied != Some(candidate.as_str())
                        && !self.object_exists(&candidate).await?
                    {
                        return Ok(candidate);
                    }
                    counter += 1;
                }
            }
            ConflictResolution::Fail | ConflictResolution::Skip => {
                Err(self.conflict_error(requested_key))
            }
        }
    }

    fn conflict_error(&self, key: String) -> BackendError {
        BackendError::Conflict {
            object: Box::new(ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: self.backend_id.clone(),
                    stable_id: StableId("unknown".to_string()),
                },
                parent_stable_id: None,
                display_path: key,
            }),
        }
    }

    fn write_error(
        &self,
        operation: &str,
        key: &str,
        was_conditional: bool,
        status: Option<u16>,
        error: impl std::fmt::Display,
    ) -> BackendError {
        if was_conditional && status == Some(412) {
            self.conflict_error(key.to_string())
        } else if was_conditional && status == Some(409) {
            let guidance = match operation {
                "complete_multipart_upload" =>
                    "a new multipart upload and re-upload of all parts is required; completion cannot be retried in place",
                "copy" => "CopyObject 409 was not automatically retried",
                _ => "conditional retry budget exhausted",
            };
            self.network_error(operation, format!("HTTP 409: {guidance}: {error}"))
        } else {
            self.network_error(operation, error)
        }
    }

    fn network_error(&self, operation: &str, error: impl std::fmt::Display) -> BackendError {
        BackendError::Network(NetworkErrorDetail {
            message: format!("S3 {operation} failed: {error}"),
            is_timeout: false,
        })
    }
}

#[async_trait]
impl BackendAdapter for S3Adapter {
    async fn connect(&self) -> Result<BackendSession, BackendError> {
        // Check that the bucket exists.
        self.client()
            .await?
            .head_bucket()
            .bucket(&self.config.bucket)
            .send()
            .await
            .map_err(|e| {
                BackendError::Network(NetworkErrorDetail {
                    message: format!("S3 bucket access failed: {}", e),
                    is_timeout: false,
                })
            })?;

        Ok(BackendSession {
            backend_id: self.backend_id.clone(),
            display_name: format!("S3: s3://{}", self.config.bucket),
        })
    }

    async fn list_names(
        &self,
        dir: &ObjectRef,
        cursor: Option<ListCursor>,
    ) -> Result<ListPage, BackendError> {
        let prefix = if dir.display_path.is_empty() {
            self.config.prefix.clone().unwrap_or_default()
        } else {
            let key = self.object_key(dir);
            if key.ends_with('/') {
                key
            } else {
                format!("{}/", key)
            }
        };

        let mut request = self
            .client()
            .await?
            .list_objects_v2()
            .bucket(&self.config.bucket)
            .prefix(&prefix)
            .delimiter("/")
            .encoding_type(EncodingType::Url)
            .max_keys(LIST_OBJECTS_PAGE_SIZE);

        if let Some(c) = cursor {
            request = request.continuation_token(c.0);
        }

        let response = request.send().await.map_err(|e| {
            BackendError::Network(NetworkErrorDetail {
                message: format!("S3 list failed: {}", e),
                is_timeout: false,
            })
        })?;

        let url_encoded = response.encoding_type() == Some(&EncodingType::Url);
        let mut entries = Vec::new();

        for cp in response.common_prefixes() {
            if let Some(p) = cp.prefix() {
                let decoded = self.list_key(p, url_encoded)?;
                let p = decoded.as_ref();
                let name = p
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(p)
                    .to_string();
                let display_path = self.display_path_from_key(p)?;

                entries.push(ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref: ObjectRef {
                            context: None,
                            local_path_is_lossy: false,
                            key: ObjectKey {
                                backend_id: self.backend_id.clone(),
                                stable_id: StableId(p.to_string()),
                            },
                            parent_stable_id: Some(dir.key.stable_id.clone()),
                            display_path,
                        },
                        name,
                        is_dir: true,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size: None,
                    mtime: None,
                    ctime: None,
                }));
            }
        }

        for obj in response.contents() {
            if let Some(key) = obj.key() {
                let decoded = self.list_key(key, url_encoded)?;
                let key = decoded.as_ref();
                // Skip the prefix itself.
                if key == prefix {
                    continue;
                }

                let name = key.rsplit('/').next().unwrap_or(key).to_string();
                let display_path = self.display_path_from_key(key)?;
                let size = obj.size().and_then(|size| u64::try_from(size).ok());

                entries.push(ListedEntry::WithMeta(EntryWithMeta {
                    name: EntryNameOnly {
                        object_ref: ObjectRef {
                            context: size.map(|size| ObjectContext::new(ObjectSizeHint(size))),
                            local_path_is_lossy: false,
                            key: ObjectKey {
                                backend_id: self.backend_id.clone(),
                                stable_id: StableId(key.to_string()),
                            },
                            parent_stable_id: Some(dir.key.stable_id.clone()),
                            display_path,
                        },
                        name,
                        is_dir: false,
                        is_type_known: true,
                        is_symlink: false,
                        is_inaccessible: false,
                    },
                    size,
                    mtime: obj.last_modified().and_then(|t| {
                        let secs = t.secs();
                        let nanos = t.subsec_nanos();
                        std::time::SystemTime::UNIX_EPOCH
                            .checked_add(std::time::Duration::new(secs as u64, nanos))
                    }),
                    ctime: None,
                }));
            }
        }

        let next_cursor = response
            .next_continuation_token()
            .map(|t| ListCursor(t.to_string()));

        Ok(ListPage {
            entries,
            next_cursor,
        })
    }

    async fn stat(&self, object: &ObjectRef) -> Result<MetadataResult, BackendError> {
        let key = self.object_key(object);

        let version = self.pinned_revision(object, &key)?;
        let response = self.head_key(&key, version).await?;
        self.verify_source_version("move", version, response.version_id())?;

        let mtime = response.last_modified().and_then(|t| {
            let secs = t.secs();
            let nanos = t.subsec_nanos();
            std::time::SystemTime::UNIX_EPOCH
                .checked_add(std::time::Duration::new(secs as u64, nanos))
        });

        Ok(MetadataResult {
            level: MetadataLevel::L1,
            is_dir: false,
            is_type_known: true,
            size: response.content_length().map(|l| l as u64),
            mtime,
            ctime: None,
            content_type: response.content_type().map(|s| s.to_string()),
            etag: response.e_tag().map(|s| s.to_string()),
        })
    }

    async fn read(
        &self,
        object: &ObjectRef,
        range: Option<ByteRange>,
    ) -> Result<ReadHandle, BackendError> {
        let key = self.object_key(object);
        let version = self.pinned_revision(object, &key)?;

        let mut request = self
            .client()
            .await?
            .get_object()
            .bucket(&self.config.bucket)
            .key(&key)
            .set_version_id(version.map(str::to_owned));

        if self.config.endpoint_url.is_none()
            && range
                .as_ref()
                .and_then(|range| range.length)
                .is_some_and(|length| length > SINGLE_GET_MAX_BYTES)
        {
            return Err(BackendError::Unsupported {
                operation: S3_GET_SIZE_LIMIT,
            });
        }

        if let Some(ref r) = range {
            let range_str = match r.length {
                Some(len) => {
                    let end = len
                        .checked_sub(1)
                        .and_then(|last| r.offset.checked_add(last))
                        .ok_or(BackendError::Unsupported {
                            operation: "invalid S3 read range",
                        })?;
                    format!("bytes={}-{}", r.offset, end)
                }
                None => format!("bytes={}-", r.offset),
            };
            request = request.range(range_str);
        }

        let response = request.send().await.map_err(|e| {
            BackendError::Network(NetworkErrorDetail {
                message: format!("S3 get failed: {}", e),
                is_timeout: false,
            })
        })?;

        self.verify_source_version("move", version, response.version_id())?;
        let content_length = response
            .content_length()
            .and_then(|length| u64::try_from(length).ok());
        // Check before returning the stream so strong verification never reads an oversized
        // response; ranges remain capped by the same per-request service limit.
        if self.config.endpoint_url.is_none() {
            match content_length {
                Some(size) if size <= SINGLE_GET_MAX_BYTES => {}
                Some(_) => {
                    return Err(BackendError::Unsupported {
                        operation: S3_GET_SIZE_LIMIT,
                    });
                }
                None => {
                    return Err(BackendError::Unsupported {
                        operation: S3_GET_SIZE_UNKNOWN,
                    });
                }
            }
        }
        let body = response.body.into_async_read();

        Ok(ReadHandle {
            stream: Box::pin(body),
            content_length,
            content_range: range,
        })
    }

    async fn pin_move_source(&self, source: &ObjectRef) -> Result<ObjectRef, BackendError> {
        if self.config.endpoint_url.is_some() {
            return Err(BackendError::Unsupported {
                operation: S3_MOVE_CUSTOM_ENDPOINT,
            });
        }
        if source.key.backend_id != self.backend_id {
            return Err(BackendError::Unsupported {
                operation: "S3 move source belongs to a different backend",
            });
        }
        let key = self.object_key(source);
        if self.move_version(source, &key)?.is_some() {
            // This adapter can create MoveSourceVersion only after validating the exact version's
            // size, so an existing pin already satisfies the verification limit.
            return Ok(source.clone());
        }
        let response = self.head_key(&key, None).await?;
        let id = response
            .version_id()
            .filter(|id| !id.is_empty() && *id != "null" && response.delete_marker() != Some(true))
            .ok_or(BackendError::Unsupported {
                operation: S3_MOVE_VERSION_REQUIRED,
            })?;
        let size = response
            .content_length()
            .and_then(|length| u64::try_from(length).ok())
            .filter(|_| response.delete_marker() != Some(true))
            .ok_or_else(|| self.network_error("move", "invalid source length or delete marker"))?;
        if size > SINGLE_GET_MAX_BYTES {
            return Err(BackendError::Unsupported {
                operation: S3_MOVE_VERIFY_SIZE_LIMIT,
            });
        }
        Ok(ObjectRef {
            context: Some(ObjectContext::new(MoveSourceVersion {
                object: source.key.clone(),
                bucket: self.config.bucket.clone(),
                key,
                id: id.to_owned(),
            })),
            ..source.clone()
        })
    }

    async fn delete_pinned_move_source(&self, source: &ObjectRef) -> Result<(), BackendError> {
        let key = self.object_key(source);
        let version = self
            .move_version(source, &key)?
            .ok_or(BackendError::Unsupported {
                operation: S3_MOVE_VERSION_REQUIRED,
            })?;
        self.delete_key(&key, Some(version)).await
    }

    async fn release_move_source_pin(&self, _source: &ObjectRef) -> Result<(), BackendError> {
        // S3's version binding is an in-memory token, not a held remote resource.
        Ok(())
    }

    async fn write_object(
        &self,
        dst: &ObjectRef,
        data: Vec<u8>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let requested_key = self.object_key(dst);
        let final_key = self
            .resolve_write_key(requested_key.clone(), &on_conflict)
            .await?;
        if data.len() <= SINGLE_PART_UPLOAD_MAX_BYTES {
            self.put_object_bytes(&requested_key, &final_key, data, &on_conflict)
                .await?;
        } else {
            self.upload_buffered_multipart(&requested_key, final_key, data, &on_conflict)
                .await?;
        }

        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn write_from_reader(
        &self,
        dst: &ObjectRef,
        reader: Pin<Box<dyn AsyncRead + Send>>,
        content_length: Option<u64>,
        on_conflict: ConflictResolution,
    ) -> Result<WriteOutcome, BackendError> {
        let requested_key = self.object_key(dst);
        let final_key = self
            .resolve_write_key(requested_key.clone(), &on_conflict)
            .await?;
        self.upload_from_reader(
            &requested_key,
            &final_key,
            reader,
            content_length,
            &on_conflict,
        )
        .await?;
        Ok(self.next_ticket(OperationKind::Copy).into())
    }

    fn multipart_part_size(&self) -> Option<u64> {
        Some(MULTIPART_CHUNK_BYTES as u64)
    }

    async fn create_multipart_upload(
        &self,
        dst: &ObjectRef,
        on_conflict: ConflictResolution,
    ) -> Result<MultipartUploadSession, BackendError> {
        let requested_key = self.object_key(dst);
        let key = self.resolve_write_key(requested_key, &on_conflict).await?;
        let response = self
            .client()
            .await?
            .create_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&key)
            .send()
            .await
            .map_err(|error| self.network_error("create_multipart_upload", error))?;
        let upload_id = response
            .upload_id()
            .map(str::to_string)
            .ok_or_else(|| self.network_error("create_multipart_upload", "missing upload id"))?;

        Ok(MultipartUploadSession {
            destination: ObjectRef {
                context: None,
                local_path_is_lossy: false,
                key: ObjectKey {
                    backend_id: self.backend_id.clone(),
                    stable_id: StableId(upload_id.clone()),
                },
                parent_stable_id: dst.parent_stable_id.clone(),
                display_path: key,
            },
            upload_id,
        })
    }

    async fn list_multipart_parts(
        &self,
        session: &MultipartUploadSession,
    ) -> Result<Vec<MultipartPart>, BackendError> {
        let mut marker = None;
        let mut parts = Vec::new();
        loop {
            let response = self
                .client()
                .await?
                .list_parts()
                .bucket(&self.config.bucket)
                .key(&session.destination.display_path)
                .upload_id(&session.upload_id)
                .set_part_number_marker(marker)
                .send()
                .await
                .map_err(|error| {
                    if error
                        .as_service_error()
                        .is_some_and(|service| service.meta().code() == Some("NoSuchUpload"))
                    {
                        BackendError::NotFound {
                            object: Box::new(session.destination.clone()),
                        }
                    } else {
                        self.network_error("list_parts", error)
                    }
                })?;
            for part in response.parts() {
                let (Some(part_number), Some(etag), Some(size)) =
                    (part.part_number(), part.e_tag(), part.size())
                else {
                    continue;
                };
                let Ok(size) = u64::try_from(size) else {
                    continue;
                };
                parts.push(MultipartPart {
                    part_number,
                    etag: etag.to_string(),
                    size,
                });
            }
            if !response.is_truncated().unwrap_or(false) {
                break;
            }
            marker = response.next_part_number_marker().map(str::to_string);
            if marker.is_none() {
                return Err(self.network_error("list_parts", "truncated response missing marker"));
            }
        }
        Ok(parts)
    }

    async fn upload_multipart_part(
        &self,
        session: &MultipartUploadSession,
        part_number: i32,
        data: Arc<[u8]>,
    ) -> Result<MultipartPart, BackendError> {
        let size = data.len() as u64;
        let response = self
            .client()
            .await?
            .upload_part()
            .bucket(&self.config.bucket)
            .key(&session.destination.display_path)
            .upload_id(&session.upload_id)
            .part_number(part_number)
            .body(aws_sdk_s3::primitives::ByteStream::from(
                bytes::Bytes::from_owner(data),
            ))
            .send()
            .await
            .map_err(|error| self.network_error("upload_part", error))?;
        let etag = response
            .e_tag()
            .map(str::to_string)
            .ok_or_else(|| self.network_error("upload_part", "missing ETag"))?;
        Ok(MultipartPart {
            part_number,
            etag,
            size,
        })
    }

    async fn complete_multipart_upload(
        &self,
        session: &MultipartUploadSession,
        parts: Vec<MultipartPart>,
        on_conflict: ConflictResolution,
    ) -> Result<OperationTicket, BackendError> {
        let completed = parts
            .into_iter()
            .map(|part| {
                aws_sdk_s3::types::CompletedPart::builder()
                    .part_number(part.part_number)
                    .e_tag(part.etag)
                    .build()
            })
            .collect();
        self.complete_multipart_upload_by_key(
            &session.destination.display_path,
            &session.upload_id,
            completed,
            &on_conflict,
        )
        .await?;
        Ok(self.next_ticket(OperationKind::Copy))
    }

    async fn abort_multipart_upload(
        &self,
        session: &MultipartUploadSession,
    ) -> Result<(), BackendError> {
        let result = self
            .client()
            .await?
            .abort_multipart_upload()
            .bucket(&self.config.bucket)
            .key(&session.destination.display_path)
            .upload_id(&session.upload_id)
            .send()
            .await;
        match result {
            Ok(_) => Ok(()),
            // Retrying cleanup after a crash that happened after a successful
            // remote abort but before the local tombstone removal must not
            // retain the record forever. Only the definitive already-absent
            // upload error is idempotent success; every other service,
            // permission, or transport failure stays retryable.
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|service| service.is_no_such_upload()) =>
            {
                Ok(())
            }
            Err(error) => Err(self.network_error("abort_multipart_upload", error)),
        }
    }

    async fn mkdir(&self, parent: &ObjectRef, name: &str) -> Result<ObjectRef, BackendError> {
        // Directories are empty objects whose key ends with a slash.
        let parent_key = self.object_key(parent);
        let dir_key = if parent_key.is_empty() {
            format!("{}/", name)
        } else {
            format!("{}{}/", parent_key.trim_end_matches('/'), name)
        };

        self.client()
            .await?
            .put_object()
            .bucket(&self.config.bucket)
            .key(&dir_key)
            .body(aws_sdk_s3::primitives::ByteStream::from_static(b""))
            .send()
            .await
            .map_err(|e| {
                BackendError::Network(NetworkErrorDetail {
                    message: format!("S3 mkdir failed: {}", e),
                    is_timeout: false,
                })
            })?;

        let display_path = self.display_path_from_key(&dir_key)?;

        Ok(ObjectRef {
            context: None,
            local_path_is_lossy: false,
            key: ObjectKey {
                backend_id: self.backend_id.clone(),
                stable_id: StableId(dir_key),
            },
            parent_stable_id: Some(parent.key.stable_id.clone()),
            display_path,
        })
    }

    async fn copy(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
    ) -> Result<OperationTicket, BackendError> {
        self.copy_with_control(src, dst, options, None).await
    }

    async fn copy_with_control(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<&dyn CopyControl>,
    ) -> Result<OperationTicket, BackendError> {
        // Single shared implementation: ordinary and pinned-Move copies stay in
        // lockstep on destination resolution, cancellation, conflict retries,
        // and multipart semantics. The committed destination version is ignored
        // here; only the pinned-Move hook exposes it.
        self.copy_object_shared(src, dst, &options, control)
            .await
            .map(|_| self.next_ticket(OperationKind::Copy))
    }

    async fn copy_pinned_move(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        options: CopyOptions,
        control: Option<&dyn CopyControl>,
    ) -> Result<Option<ObjectRef>, BackendError> {
        check_copy_cancelled(control)?;
        let src_key = self.object_key(src);
        if self.move_version(src, &src_key)?.is_none() {
            return Ok(None);
        }
        if dst.key.backend_id != self.backend_id {
            return Ok(None);
        }
        // Delegate to the shared copy so an S3 pinned source is copied exactly
        // once with the same behavior as an ordinary copy. The returned ref is
        // pinned only when the same Copy/CompleteMultipart response yields a
        // usable version id; otherwise it stays unpinned so verification falls
        // back to streaming. No later HEAD is consulted for the revision.
        let (final_key, version) = self.copy_object_shared(src, dst, &options, control).await?;
        Ok(Some(self.pinned_destination_ref(
            dst,
            &final_key,
            version.as_deref(),
        )?))
    }

    async fn pinned_move_checksum_evidence(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
    ) -> Result<Option<PinnedMoveChecksumEvidence>, BackendError> {
        let src_key = self.object_key(src);
        let Some(src_version) = self.move_version(src, &src_key)? else {
            return Ok(None);
        };
        let src_version = src_version.to_owned();
        let dst_key = self.object_key(dst);
        let Some(dst_version) = self.destination_version(dst, &dst_key)? else {
            return Ok(None);
        };
        let dst_version = dst_version.to_owned();
        if src.key.backend_id != self.backend_id || dst.key.backend_id != self.backend_id {
            return Ok(None);
        }
        let src_output = match self.get_object_attributes(&src_key, &src_version).await {
            Ok(output) => output,
            Err(_) => return Ok(None),
        };
        if src_output.version_id() != Some(src_version.as_str()) {
            return Err(self.network_error(
                "verify",
                "response did not identify the pinned source version",
            ));
        }
        let dst_output = match self.get_object_attributes(&dst_key, &dst_version).await {
            Ok(output) => output,
            Err(_) => return Ok(None),
        };
        if dst_output.version_id() != Some(dst_version.as_str()) {
            return Err(self.network_error(
                "verify",
                "response did not identify the pinned destination version",
            ));
        }
        if src_output.delete_marker() == Some(true) || dst_output.delete_marker() == Some(true) {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "pinned revision is a delete marker",
            ))));
        }
        let source = Self::validated_pinned_checksum(&src_output);
        let destination = Self::validated_pinned_checksum(&dst_output);
        match (source, destination) {
            (None, None) => Ok(None),
            (Some(src_proof), Some(dst_proof)) => {
                if src_proof == dst_proof {
                    return Ok(Some(PinnedMoveChecksumEvidence {
                        source: Some(src_proof),
                        destination: Some(dst_proof),
                    }));
                }
                Err(BackendError::Internal(Box::new(std::io::Error::other(
                    "pinned checksum mismatch",
                ))))
            }
            (src_only, dst_only) => Ok(Some(PinnedMoveChecksumEvidence {
                source: src_only,
                destination: dst_only,
            })),
        }
    }

    async fn verify_pinned_move_destination_current(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
    ) -> Result<(), BackendError> {
        if dst.key.backend_id != self.backend_id {
            return Ok(());
        }
        let src_key = self.object_key(src);
        if self.move_version(src, &src_key)?.is_none() {
            return Ok(());
        }
        let dst_key = self.object_key(dst);
        let Some(expected) = self.destination_version(dst, &dst_key)? else {
            return Err(BackendError::Unsupported {
                operation: "S3 pinned move destination version is required before source deletion",
            });
        };
        let expected = expected.to_owned();
        if expected.is_empty() || expected == "null" {
            return Err(self.network_error(
                "verify_destination",
                "pinned destination version is missing",
            ));
        }
        let current = self
            .head_key(&dst_key, None)
            .await
            .map_err(|error| self.network_error("verify_destination", error))?;
        if current.delete_marker() == Some(true) {
            return Err(BackendError::Internal(Box::new(std::io::Error::other(
                "pinned destination is a delete marker",
            ))));
        }
        match current.version_id() {
            Some(actual) if actual == expected => Ok(()),
            _ => Err(self.network_error(
                "verify_destination",
                "response did not identify the pinned destination version",
            )),
        }
    }

    async fn move_object(
        &self,
        src: &ObjectRef,
        dst: &ObjectRef,
        _options: MoveOptions,
    ) -> Result<OperationTicket, BackendError> {
        let _ = (src, dst);
        Err(BackendError::Unsupported {
            operation: "direct move on S3 without verify",
        })
    }

    async fn delete(
        &self,
        object: &ObjectRef,
        mode: DeleteMode,
    ) -> Result<OperationTicket, BackendError> {
        match mode {
            DeleteMode::Trash => {
                return Err(BackendError::Unsupported {
                    operation: "trash on S3",
                });
            }
            DeleteMode::Permanent => {
                let key = self.object_key(object);
                if self.move_version(object, &key)?.is_some() {
                    return Err(BackendError::Unsupported {
                        operation: "delete a pinned S3 move source only by its exact version",
                    });
                }
                self.delete_key(&key, None).await?;
            }
        }

        Ok(self.next_ticket(OperationKind::Delete))
    }

    async fn get_metadata(
        &self,
        object: &ObjectRef,
        level: MetadataLevel,
    ) -> Result<MetadataResult, BackendError> {
        let mut result = self.stat(object).await?;
        result.level = level;
        Ok(result)
    }

    async fn get_stable_id(&self, object: &ObjectRef) -> Result<StableId, BackendError> {
        // S3 has no rename-stable file id. Use the exact object key so this
        // agrees with list_names; an ETag is version metadata and is shared
        // between distinct objects with identical content.
        Ok(StableId(self.object_key(object)))
    }

    fn capabilities(&self) -> CapabilitySet {
        s3_capabilities(self.config.endpoint_url.is_none())
    }
}

fn encode_s3_component(value: &str, preserve_slashes: bool) -> String {
    use std::fmt::Write;
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || b"-._~".contains(&byte)
            || (preserve_slashes && byte == b'/')
        {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to String is infallible");
        }
    }
    encoded
}

fn split_key_extension(key: &str) -> (String, String) {
    if let Some((base, ext)) = key.rsplit_once('.') {
        if !base.ends_with('/') {
            return (base.to_string(), format!(".{}", ext));
        }
    }
    (key.to_string(), String::new())
}
