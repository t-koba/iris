//! OAuth authorization and persistence flow for cloud connections.

use super::*;
enum AuthorizedCloud {
    GoogleDrive(DriveTokens, DriveScope),
    OneDrive(OneDriveTokens),
}

pub(super) fn perform_connect_oauth(
    form: &mut CloudConnectFormState,
    open_url: impl FnOnce(&str) -> bool + Send + 'static,
) -> Task<Message> {
    let Some(client_id) = form.oauth_client_id().filter(|_| form.can_connect()) else {
        return Task::none();
    };
    let client_id = client_id.trim().to_owned();
    let id = Arc::new(());
    let (approved, approval) = watch::channel(false);
    form.oauth_attempt = Some(CloudOAuthAttempt {
        id: id.clone(),
        approved,
    });
    form.error_message = None;
    let display_name = form.display_name.trim().to_owned();
    let provider = form.provider;
    let scope = form.drive_scope;
    let authorize = async move {
        let tokens = match provider {
            CloudProvider::GoogleDrive => {
                let oauth = DriveOAuth::new(&client_id).map_err(drive_oauth_error)?;
                let pending = oauth.begin(scope).await.map_err(drive_oauth_error)?;
                open_oauth_browser(pending.authorization_url().to_string(), open_url).await?;
                AuthorizedCloud::GoogleDrive(
                    pending.complete().await.map_err(drive_oauth_error)?,
                    scope,
                )
            }
            CloudProvider::OneDrive => {
                let oauth = OneDriveOAuth::new(&client_id)
                    .map_err(|error| one_drive_oauth_error(error.kind()))?;
                let pending = oauth
                    .begin()
                    .await
                    .map_err(|error| one_drive_oauth_error(error.kind()))?;
                open_oauth_browser(pending.authorization_url().to_string(), open_url).await?;
                let tokens = pending
                    .complete()
                    .await
                    .map_err(|error| one_drive_oauth_error(error.kind()))?;
                if tokens.refresh_token.is_none() {
                    return Err("connections-onedrive-refresh-token-missing");
                }
                AuthorizedCloud::OneDrive(tokens)
            }
            _ => unreachable!("the selected provider has no desktop OAuth client ID"),
        };
        Ok((client_id, tokens))
    };
    oauth_connect_task(
        id,
        approval,
        authorize,
        move |(client_id, tokens)| async move {
            match tokens {
                AuthorizedCloud::GoogleDrive(tokens, scope) => app_runtime()
                    .connect_google_drive_account(display_name, client_id, scope, tokens)
                    .await
                    .map_err(|_| "connections-drive-connect-failed"),
                AuthorizedCloud::OneDrive(tokens) => app_runtime()
                    .connect_one_drive_account(display_name, client_id, tokens)
                    .await
                    .map_err(|_| "connections-onedrive-connect-failed"),
            }
        },
    )
}

pub(super) async fn open_oauth_browser(
    url: String,
    open_url: impl FnOnce(&str) -> bool + Send + 'static,
) -> Result<(), &'static str> {
    if tokio::task::spawn_blocking(move || open_url(&url))
        .await
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err("connections-oauth-browser-failed")
    }
}

pub(super) fn oauth_connect_task<T: Send + 'static, P>(
    id: Arc<()>,
    mut approval: watch::Receiver<bool>,
    authorize: impl Future<Output = Result<T, &'static str>> + Send + 'static,
    persist: impl FnOnce(T) -> P + Send + 'static,
) -> Task<Message>
where
    P: Future<Output = Result<Vec<CloudSidebarLocation>, &'static str>> + Send + 'static,
{
    Task::run(
        iced::stream::channel(1, async move |mut events| {
            let authorized = tokio::select! {
                biased;
                _ = approval.changed() => return, // The form dropped the sender before approval.
                result = authorize => result,
            };
            let (persistence_approved, result) = match authorized {
                Err(key) => (false, Err(key)),
                Ok(tokens) => {
                    // Only a form that still owns this attempt may approve persistence. The task
                    // keeps the tokens while waiting, and the loopback listener is already closed.
                    if events
                        .send(ConnectionMessage::CloudOAuthReady(id.clone()))
                        .await
                        .is_err()
                        || approval.wait_for(|approved| *approved).await.is_err()
                    {
                        return;
                    }
                    (true, persist(tokens).await)
                }
            };
            let _ = events
                .send(ConnectionMessage::CloudOAuthCompleted {
                    id,
                    persistence_approved,
                    result,
                })
                .await;
        }),
        Message::from,
    )
}

fn drive_oauth_error(error: OAuthError) -> &'static str {
    match error {
        OAuthError::InvalidClientId => "connections-drive-client-id-invalid",
        OAuthError::CallbackTimeout => "connections-drive-auth-timeout",
        OAuthError::AuthorizationRejected => "connections-drive-auth-rejected",
        OAuthError::ScopeMismatch => "connections-drive-scope-mismatch",
        _ => "connections-drive-auth-failed",
    }
}

fn one_drive_oauth_error(error: &OAuthErrorKind) -> &'static str {
    match error {
        OAuthErrorKind::InvalidClientId => "connections-onedrive-client-id-invalid",
        OAuthErrorKind::CallbackTimeout => "connections-onedrive-auth-timeout",
        OAuthErrorKind::AuthorizationRejected => "connections-onedrive-auth-rejected",
        OAuthErrorKind::ScopeMismatch => "connections-onedrive-scope-mismatch",
        _ => "connections-onedrive-auth-failed",
    }
}

pub(super) fn oauth_connect_completed(
    state: &mut AppState,
    id: &Arc<()>,
    persistence_approved: bool,
    result: Result<Vec<CloudSidebarLocation>, &'static str>,
) -> Task<Message> {
    let active = active_oauth_attempt(state, id).is_some();
    match result {
        Ok(locations) if active => return connect_cloud_completed(state, Ok(locations)),
        Ok(locations) => {
            // Persistence was already approved. Show the saved connection without interrupting
            // the user's current dialog or navigation.
            add_cloud_locations(state, locations);
        }
        Err(key) if active => {
            if let Some(form) = active_cloud_form_mut(&mut state.active_dialog) {
                form.oauth_attempt = None;
                form.error_message = Some(tr(key));
            }
        }
        Err(key) if persistence_approved => state.add_notification(
            NotificationSeverity::Error,
            tr("notification-cloud-oauth-connect-failed-title"),
            tr(key),
            vec![NotificationAction::Dismiss],
        ),
        Err(_) => {}
    }
    Task::none()
}

pub(super) fn active_oauth_attempt<'a>(
    state: &'a AppState,
    id: &Arc<()>,
) -> Option<&'a CloudOAuthAttempt> {
    active_cloud_form(&state.active_dialog)?
        .oauth_attempt
        .as_ref()
        .filter(|attempt| Arc::ptr_eq(&attempt.id, id))
}
