use super::{S3Adapter, S3Config};
use aws_sdk_s3::config::{RequestChecksumCalculation, ResponseChecksumValidation};
use aws_sdk_s3::Client as S3Client;
use aws_smithy_http_client::{tls, Builder as HttpClientBuilder};
use iris_core_domain::types::error::BackendError;
use iris_core_domain::types::object::BackendId;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

const S3_KEEPALIVE_SECS: u64 = 30;

impl S3Adapter {
    pub fn new(mut config: S3Config, backend_id: BackendId) -> Self {
        config.prefix = config.prefix.map(|prefix| {
            if prefix.is_empty() {
                prefix
            } else {
                format!("{}/", prefix.trim_end_matches('/'))
            }
        });
        Self {
            config,
            backend_id,
            client: tokio::sync::OnceCell::new(),
            ticket_counter: AtomicU64::new(1),
        }
    }
}

pub(super) async fn build_client(config: &S3Config) -> Result<S3Client, BackendError> {
    let http_client = build_tuned_http_client();
    let sdk_config_loader = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new(config.region.clone()))
        .http_client(http_client);

    let sdk_config = sdk_config_loader.load().await;
    let mut s3_config = aws_sdk_s3::config::Builder::from(&sdk_config);
    apply_connection_endpoint(&mut s3_config, config);
    Ok(S3Client::from_conf(s3_config.build()))
}

/// Shape the per-connection endpoint on the SDK builder.
///
/// The connection's endpoint is authoritative: without this the AWS SDK may
/// inherit an environment/profile endpoint, bypassing per-connection
/// custom-endpoint conditional-write confirmation.
///
/// A custom endpoint targets an S3-compatible service, where two AWS-oriented
/// SDK defaults break writes that otherwise work: `WhenSupported` request
/// checksums add an `x-amz-checksum-crc32` header to PutObject/UploadPart
/// that older or niche implementations reject, and virtual-hosted addressing
/// turns a hostname endpoint into `bucket.<host>`, which fails DNS/TLS
/// without wildcard bucket-subdomain records. Custom endpoints therefore use
/// path-style addressing and checksums only when required; the AWS endpoint
/// keeps the SDK defaults.
fn apply_connection_endpoint(builder: &mut aws_sdk_s3::config::Builder, config: &S3Config) {
    builder.set_endpoint_url(config.endpoint_url.clone());
    if config.endpoint_url.is_some() {
        builder.set_force_path_style(Some(true));
        builder.set_request_checksum_calculation(Some(RequestChecksumCalculation::WhenRequired));
        builder.set_response_checksum_validation(Some(ResponseChecksumValidation::WhenRequired));
    }
}

fn build_tuned_http_client() -> aws_sdk_s3::config::SharedHttpClient {
    HttpClientBuilder::new()
        .pool_idle_timeout(Duration::from_secs(S3_KEEPALIVE_SECS))
        .tls_provider(tls::Provider::Rustls(
            tls::rustls_provider::CryptoMode::Ring,
        ))
        .build_https()
}

#[cfg(any(test, feature = "s3-test-support"))]
#[doc(hidden)]
impl S3Adapter {
    /// Test-only injection of a prebuilt client with synthetic transport.
    /// Production keeps building its client from `S3Config`; this never
    /// changes endpoint policy, it only avoids network access in tests.
    pub fn with_test_client(config: S3Config, backend_id: BackendId, client: S3Client) -> Self {
        let adapter = Self::new(config, backend_id);
        adapter
            .client
            .set(client)
            .expect("test S3 client must be unset");
        adapter
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(endpoint_url: Option<String>) -> S3Config {
        S3Config {
            bucket: "archive".into(),
            prefix: None,
            endpoint_url,
            custom_endpoint_conditional_writes_confirmed: false,
            region: "us-east-1".into(),
        }
    }

    fn shaped_config(config: &S3Config) -> aws_sdk_s3::Config {
        let mut builder = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest());
        apply_connection_endpoint(&mut builder, config);
        builder.build()
    }

    #[test]
    fn custom_endpoint_limits_checksums_to_when_required() {
        let custom = shaped_config(&connection(Some("https://s3.example.test".into())));
        assert_eq!(
            custom.request_checksum_calculation(),
            Some(&RequestChecksumCalculation::WhenRequired)
        );
        assert_eq!(
            custom.response_checksum_validation(),
            Some(&ResponseChecksumValidation::WhenRequired)
        );

        let aws = shaped_config(&connection(None));
        assert_eq!(aws.request_checksum_calculation(), None);
        assert_eq!(aws.response_checksum_validation(), None);
    }

    #[tokio::test]
    async fn custom_endpoint_addresses_requests_path_style() {
        use crate::s3::test_support::{mock_http, response};

        let mock = mock_http(vec![response(200, "")]);
        let mut builder = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "synthetic-key",
                "synthetic-secret",
                None,
                None,
                "test",
            ))
            .retry_config(aws_sdk_s3::config::retry::RetryConfig::disabled())
            .http_client(mock.clone());
        apply_connection_endpoint(
            &mut builder,
            &connection(Some("https://s3.example.test".into())),
        );
        let client = S3Client::from_conf(builder.build());
        client
            .head_object()
            .bucket("archive")
            .key("file.bin")
            .send()
            .await
            .unwrap();

        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "HEAD");
        assert_eq!(requests[0].1, "https://s3.example.test/archive/file.bin");
    }

    #[test]
    fn adapter_construction_does_not_initialize_aws_client() {
        let adapter = S3Adapter::new(
            S3Config {
                bucket: "archive".into(),
                prefix: None,
                endpoint_url: Some("http://127.0.0.1:1".into()),
                custom_endpoint_conditional_writes_confirmed: false,
                region: "us-east-1".into(),
            },
            BackendId("s3:test".into()),
        );

        assert!(adapter.client.get().is_none());
    }
}
