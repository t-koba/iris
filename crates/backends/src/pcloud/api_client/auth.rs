use super::{PCloudApiClient, PCloudResponse};
use iris_core_domain::types::error::{AuthErrorDetail, BackendError};

/// pCloud result meaning the access token is no longer usable.
/// 1000: log in required. 2000: log in failed.
const LOG_IN_REQUIRED: i32 = 1000;
const LOG_IN_FAILED: i32 = 2000;

impl PCloudApiClient {
    pub(super) fn ensure_success<T>(
        endpoint: &str,
        body: &PCloudResponse<T>,
    ) -> Result<(), BackendError> {
        if body.result == 0 {
            return Ok(());
        }

        let message = match &body.error {
            Some(err) => format!("pCloud {} failed: {}", endpoint, err),
            None => format!(
                "pCloud {} failed with result={} and no error message",
                endpoint, body.result
            ),
        };
        if matches!(body.result, LOG_IN_REQUIRED | LOG_IN_FAILED) {
            return Err(BackendError::Auth(AuthErrorDetail {
                message,
                is_token_expired: true,
            }));
        }
        Err(BackendError::Internal(Box::new(std::io::Error::other(
            message,
        ))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(result: i32) -> PCloudResponse<()> {
        PCloudResponse {
            result,
            error: Some("message".to_string()),
            data: None,
        }
    }

    #[test]
    fn log_in_results_are_expired_auth_errors() {
        for result in [LOG_IN_REQUIRED, LOG_IN_FAILED] {
            match PCloudApiClient::ensure_success("listfolder", &response(result)) {
                Err(BackendError::Auth(detail)) => assert!(detail.is_token_expired),
                other => panic!("result {result} must be an expired auth error, got {other:?}"),
            }
        }
    }

    #[test]
    fn other_results_stay_internal_errors() {
        assert!(matches!(
            PCloudApiClient::ensure_success("listfolder", &response(4000)),
            Err(BackendError::Internal(_))
        ));
        assert!(PCloudApiClient::ensure_success("listfolder", &response(0)).is_ok());
    }
}
