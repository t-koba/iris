use super::active_cloud_form_mut;
use super::oauth::{oauth_connect_completed, open_oauth_browser};
use crate::i18n::tr;
use crate::messages::{ConnectionMessage, Message, SharePointMessage};
use crate::runtime::{app_runtime, SharePointDiscovery, SharePointPage, SharePointPickerSession};
use crate::state::{
    AppState, CloudConnectFormState, CloudOAuthAttempt, CloudProvider, SharePointPicker,
};
use iced::Task;
use iris_backends::one_drive::oauth::{OAuthErrorKind, SharePointOAuth};
use iris_backends::one_drive::GraphError;
use std::{future::Future, sync::Arc};
use tokio::sync::watch;

pub(super) fn perform_connect(
    form: &mut CloudConnectFormState,
    open_url: impl FnOnce(&str) -> bool + Send + 'static,
) -> Task<Message> {
    if !form.can_connect() {
        return Task::none();
    }
    form.error_message = None;
    if let Some(picker) = form.sharepoint_picker.take() {
        let picker = *picker;
        // `can_connect` required an explicit choice from the site's discovered libraries.
        let (Some(site), Some(library), Some(attempt)) =
            (picker.site, picker.library, &form.oauth_attempt)
        else {
            return Task::none();
        };
        let id = attempt.id.clone();
        let display_name = form.display_name.trim().to_owned();
        attempt.approved.send_replace(true);
        return Task::perform(
            async move {
                app_runtime()
                    .connect_sharepoint_account(display_name, picker.session, site.id, library)
                    .await
                    .map_err(|_| "connections-sharepoint-connect-failed")
            },
            move |result| {
                ConnectionMessage::CloudOAuthCompleted {
                    id: id.clone(),
                    persistence_approved: true,
                    result,
                }
                .into()
            },
        );
    }

    let client_id = form.sharepoint_client_id.trim().to_owned();
    let id = Arc::new(());
    let (approved, cancel) = watch::channel(false);
    form.oauth_attempt = Some(CloudOAuthAttempt {
        id: id.clone(),
        approved,
    });
    cancellable(cancel, async move {
        let result = authorize(client_id, open_url).await;
        SharePointMessage::Authorized { id, result }.into()
    })
}

async fn authorize(
    client_id: String,
    open_url: impl FnOnce(&str) -> bool + Send + 'static,
) -> Result<Arc<SharePointPickerSession>, &'static str> {
    let oauth = SharePointOAuth::new(&client_id).map_err(|error| oauth_error(error.kind()))?;
    let pending = oauth
        .begin()
        .await
        .map_err(|error| oauth_error(error.kind()))?;
    open_oauth_browser(pending.authorization_url().to_string(), open_url).await?;
    let tokens = pending
        .complete()
        .await
        .map_err(|error| oauth_error(error.kind()))?;
    SharePointPickerSession::new(client_id, oauth, tokens)
        .map(Arc::new)
        .map_err(|error| match error {
            GraphError::TokenUnavailable => "connections-onedrive-refresh-token-missing",
            _ => "connections-sharepoint-auth-failed",
        })
}

fn oauth_error(error: &OAuthErrorKind) -> &'static str {
    match error {
        OAuthErrorKind::InvalidClientId => "connections-onedrive-client-id-invalid",
        OAuthErrorKind::CallbackTimeout => "connections-onedrive-auth-timeout",
        OAuthErrorKind::AuthorizationRejected => "connections-onedrive-auth-rejected",
        OAuthErrorKind::ScopeMismatch => "connections-sharepoint-scope-mismatch",
        _ => "connections-sharepoint-auth-failed",
    }
}

fn cancellable(
    mut cancel: watch::Receiver<bool>,
    operation: impl Future<Output = Message> + Send + 'static,
) -> Task<Message> {
    Task::future(async move {
        tokio::select! {
            biased;
            _ = cancel.changed() => None,
            message = operation => Some(message),
        }
    })
    .and_then(Task::done)
}

pub(super) fn handle(state: &mut AppState, message: SharePointMessage) -> Task<Message> {
    let Some(form) = active_cloud_form_mut(&mut state.active_dialog)
        .filter(|form| form.provider == CloudProvider::SharePoint)
    else {
        return Task::none();
    };
    let Some(attempt) = form
        .oauth_attempt
        .as_ref()
        .filter(|attempt| !attempt.is_finishing())
    else {
        return Task::none();
    };
    if let SharePointMessage::Authorized { id, result } = message {
        if Arc::ptr_eq(&id, &attempt.id) && form.sharepoint_picker.is_none() {
            match result {
                Ok(session) => {
                    form.sharepoint_picker = Some(Box::new(SharePointPicker::new(session)));
                }
                Err(key) => return oauth_connect_completed(state, &id, false, Err(key)),
            }
        }
        return Task::none();
    }
    let Some(picker) = &mut form.sharepoint_picker else {
        return Task::none();
    };
    if let SharePointMessage::Discovered {
        id,
        discovery,
        result,
    } = message
    {
        if Arc::ptr_eq(&id, &attempt.id) && picker.loading {
            picker.loading = false;
            match result {
                Ok(page) => {
                    let target = match discovery {
                        SharePointDiscovery::Sites(_) => &mut picker.sites,
                        SharePointDiscovery::Libraries(_) => &mut picker.libraries,
                    };
                    let target = target.get_or_insert_with(SharePointPage::default);
                    target.items.extend(page.items);
                    target.next = page.next;
                }
                Err(key) => form.error_message = Some(tr(key)),
            }
        }
        return Task::none();
    }
    if picker.loading {
        return Task::none();
    }
    let (discovery, cursor) = match message {
        SharePointMessage::QueryChanged(query) => {
            picker.query = query;
            picker.sites = None;
            picker.clear_site();
            form.error_message = None;
            return Task::none();
        }
        SharePointMessage::Search { more } => {
            let query = picker.query.trim();
            if query.is_empty() {
                return Task::none();
            }
            let discovery = SharePointDiscovery::Sites(query.to_owned());
            let cursor = if more {
                let Some(next) = picker.sites.as_ref().and_then(|page| page.next.clone()) else {
                    return Task::none();
                };
                Some(next)
            } else {
                picker.sites = None;
                picker.clear_site();
                None
            };
            (discovery, cursor)
        }
        SharePointMessage::SiteSelected(id) => {
            let Some(site) = picker
                .sites
                .as_ref()
                .and_then(|page| page.items.iter().find(|site| site.id == id))
                .cloned()
            else {
                return Task::none();
            };
            picker.clear_site();
            picker.site = Some(site);
            (SharePointDiscovery::Libraries(id), None)
        }
        SharePointMessage::LoadLibraries { more } => {
            let Some(site) = &picker.site else {
                return Task::none();
            };
            let cursor = if more {
                let Some(next) = picker.libraries.as_ref().and_then(|page| page.next.clone())
                else {
                    return Task::none();
                };
                Some(next)
            } else if picker.libraries.is_none() {
                None // Retry after a failed initial request.
            } else {
                return Task::none();
            };
            (SharePointDiscovery::Libraries(site.id.clone()), cursor)
        }
        SharePointMessage::LibrarySelected(id) => {
            if let Some(library) = picker
                .libraries
                .as_ref()
                .and_then(|page| page.items.iter().find(|library| library.id == id))
            {
                picker.library = Some(library.clone());
                form.error_message = None;
            }
            return Task::none();
        }
        SharePointMessage::Authorized { .. } | SharePointMessage::Discovered { .. } => {
            return Task::none()
        }
    };
    let id = attempt.id.clone();
    let session = picker.session.clone();
    picker.loading = true;
    form.error_message = None;
    cancellable(attempt.approved.subscribe(), async move {
        let result =
            session
                .discover(&discovery, cursor.as_ref())
                .await
                .map_err(|_| match discovery {
                    SharePointDiscovery::Sites(_) => "connections-sharepoint-search-failed",
                    SharePointDiscovery::Libraries(_) => "connections-sharepoint-libraries-failed",
                });
        SharePointMessage::Discovered {
            id,
            discovery,
            result,
        }
        .into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::SharePointChoice;
    use crate::state::DialogState;
    use iced::futures::StreamExt;
    use iris_backends::one_drive::oauth::OAuthTokens;
    use std::time::{Duration, SystemTime};

    const CLIENT: &str = "00000000-1111-2222-3333-444444444444";
    const WAIT: Duration = Duration::from_secs(5);

    fn dialog() -> AppState {
        let mut state = AppState::default();
        state.active_dialog = Some(DialogState::ConnectCloud {
            form: CloudConnectFormState {
                provider: CloudProvider::SharePoint,
                display_name: "Team Documents".into(),
                ..CloudConnectFormState::default()
            },
        });
        let _ = super::super::handle(
            &mut state,
            ConnectionMessage::CloudOAuthClientIdChanged(CloudProvider::SharePoint, CLIENT.into()),
        );
        state
    }

    fn form(state: &AppState) -> &CloudConnectFormState {
        super::super::active_cloud_form(&state.active_dialog).unwrap()
    }

    fn start(
        state: &mut AppState,
        open_url: impl FnOnce(&str) -> bool + Send + 'static,
    ) -> Task<Message> {
        perform_connect(
            active_cloud_form_mut(&mut state.active_dialog).unwrap(),
            open_url,
        )
    }

    async fn outputs(task: Task<Message>) -> Vec<Message> {
        let mut values = Vec::new();
        if let Some(mut stream) = iced_runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action {
                    values.push(message);
                }
            }
        }
        values
    }

    fn fake_session() -> Arc<SharePointPickerSession> {
        Arc::new(
            SharePointPickerSession::new(
                CLIENT.into(),
                SharePointOAuth::new(CLIENT).unwrap(),
                OAuthTokens {
                    access_token: "synthetic-picker-access".into(),
                    refresh_token: Some("synthetic-picker-refresh".into()),
                    expires_at: SystemTime::now() + Duration::from_secs(3600),
                },
            )
            .unwrap(),
        )
    }

    fn start_picker(state: &mut AppState) -> (Arc<()>, std::sync::Weak<SharePointPickerSession>) {
        // Supply a synthetic OAuth completion; never poll the browser or Graph tasks.
        drop(start(state, |_| {
            panic!("synthetic OAuth should not open a browser")
        }));
        let id = form(state).oauth_attempt.as_ref().unwrap().id.clone();
        let session = fake_session();
        let weak = Arc::downgrade(&session);
        let _ = handle(
            state,
            SharePointMessage::Authorized {
                id: id.clone(),
                result: Ok(session),
            },
        );
        (id, weak)
    }

    #[test]
    fn picker_debug_never_contains_access_or_refresh_tokens() {
        let form = CloudConnectFormState {
            sharepoint_picker: Some(Box::new(SharePointPicker::new(fake_session()))),
            ..CloudConnectFormState::default()
        };
        let debug = format!("{form:?}");
        assert!(!debug.contains("synthetic-picker-access"));
        assert!(!debug.contains("synthetic-picker-refresh"));
    }

    fn discovered(
        id: &Arc<()>,
        discovery: SharePointDiscovery,
        values: &[&str],
    ) -> SharePointMessage {
        SharePointMessage::Discovered {
            id: id.clone(),
            discovery,
            result: Ok(SharePointPage {
                items: values
                    .iter()
                    .map(|value| SharePointChoice {
                        id: (*value).into(),
                        label: (*value).into(),
                    })
                    .collect(),
                next: None,
            }),
        }
    }

    #[tokio::test]
    async fn sharepoint_requests_organizational_site_and_file_access_separately() {
        let mut state = dialog();
        assert!(form(&state).one_drive_client_id.is_empty());
        assert!(form(&state).drive_client_id.is_empty());
        let (opened, url) = tokio::sync::oneshot::channel();
        let task = start(&mut state, |url| {
            opened.send(reqwest::Url::parse(url).unwrap()).unwrap();
            true // Don't open a browser or contact Microsoft.
        });
        let running = tokio::spawn(outputs(task));
        let url = tokio::time::timeout(WAIT, url).await.unwrap().unwrap();
        assert_eq!(url.host_str(), Some("login.microsoftonline.com"));
        assert_eq!(url.path(), "/organizations/oauth2/v2.0/authorize");
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(
            query["scope"],
            "Sites.Read.All Files.ReadWrite offline_access"
        );
        assert_eq!(query["client_id"], CLIENT);
        assert!(!form(&state).can_connect());
        super::super::set_cloud_provider(&mut state, CloudProvider::OneDrive);
        assert!(tokio::time::timeout(WAIT, running)
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        assert!(!form(&state).can_connect());
    }

    #[test]
    fn sharepoint_connect_requires_a_library_from_the_current_site() {
        let mut state = dialog();
        let (id, _) = start_picker(&mut state);
        let blocked = |state: &mut AppState| {
            assert!(!form(state).can_connect());
            assert!(
                iced_runtime::task::into_stream(super::super::perform_connect_cloud(state))
                    .is_none()
            );
        };
        blocked(&mut state);
        let _ = handle(&mut state, SharePointMessage::QueryChanged("team".into()));
        let search = handle(&mut state, SharePointMessage::Search { more: false });
        assert!(iced_runtime::task::into_stream(search).is_some());
        let _ = handle(
            &mut state,
            discovered(
                &id,
                SharePointDiscovery::Sites("team".into()),
                &["site-a", "site-b"],
            ),
        );
        blocked(&mut state);
        let task = handle(&mut state, SharePointMessage::SiteSelected("site-a".into()));
        assert!(iced_runtime::task::into_stream(task).is_some());
        let _ = handle(
            &mut state,
            discovered(
                &id,
                SharePointDiscovery::Libraries("site-a".into()),
                &["library-a"],
            ),
        );
        blocked(&mut state); // Even a single result is not implicitly selected.
        let _ = handle(
            &mut state,
            SharePointMessage::LibrarySelected("library-a".into()),
        );
        assert!(form(&state).can_connect());
        assert!(!form(&state).oauth_attempt.as_ref().unwrap().is_finishing());

        drop(handle(
            &mut state,
            SharePointMessage::SiteSelected("site-b".into()),
        ));
        let _ = handle(
            &mut state,
            discovered(
                &id,
                SharePointDiscovery::Libraries("site-b".into()),
                &["library-b"],
            ),
        );
        let _ = handle(
            &mut state,
            SharePointMessage::LibrarySelected("library-a".into()),
        );
        blocked(&mut state);
        let _ = handle(
            &mut state,
            SharePointMessage::LibrarySelected("library-b".into()),
        );
        assert!(form(&state).can_connect());
        // Inspect, but don't run the task that would validate the library and persist it.
        let task = super::super::perform_connect_cloud(&mut state);
        assert!(iced_runtime::task::into_stream(task).is_some());
        assert!(form(&state).oauth_attempt.as_ref().unwrap().is_finishing());
        assert!(form(&state).sharepoint_picker.is_none());
    }

    #[tokio::test]
    async fn sharepoint_cancel_or_provider_change_drops_the_picker_and_ignores_late_results() {
        for cancel in [
            ConnectionMessage::CancelCloudOAuth,
            ConnectionMessage::SetCloudProvider(CloudProvider::OneDrive),
        ] {
            let mut state = dialog();
            let (old_id, weak) = start_picker(&mut state);
            let _ = handle(&mut state, SharePointMessage::QueryChanged("team".into()));
            let task = handle(&mut state, SharePointMessage::Search { more: false });
            let _ = super::super::handle(&mut state, cancel);
            assert!(form(&state).sharepoint_picker.is_none());
            assert!(form(&state).oauth_attempt.is_none());
            // Poll only after cancellation so the synthetic discovery cannot reach Graph.
            assert!(tokio::time::timeout(WAIT, outputs(task))
                .await
                .unwrap()
                .is_empty());
            assert!(weak.upgrade().is_none());
            super::super::set_cloud_provider(&mut state, CloudProvider::SharePoint);
            let (new_id, _) = start_picker(&mut state);
            assert!(!Arc::ptr_eq(&new_id, &old_id));
            let _ = handle(&mut state, SharePointMessage::QueryChanged("team".into()));
            drop(handle(
                &mut state,
                SharePointMessage::Search { more: false },
            ));
            let _ = handle(
                &mut state,
                discovered(
                    &old_id,
                    SharePointDiscovery::Sites("team".into()),
                    &["old-site"],
                ),
            );
            let picker = form(&state).sharepoint_picker.as_ref().unwrap();
            assert!(picker.loading);
            assert!(picker.sites.is_none());
        }
    }
}
