mod sftp;

use crate::config::SavedSftpLocation;
use crate::i18n::tr;
use crate::messages::{ConnectionMessage, DialogMessage, Message, SharePointMessage};
use crate::state::{
    CloudConnectFormState, CloudProvider, NetworkConnectFormState, NetworkProtocol,
    SftpLocationForm, SharePointPicker,
};
use crate::views::theme;
use iced::widget::{button, checkbox, column, container, pick_list, row, text, text_input};
use iced::{Element, Length};
use iris_backends::google_drive::oauth::DriveScope;

pub(super) fn build_connections_settings_section<'a>(
    network_form: &'a NetworkConnectFormState,
    cloud_form: &'a CloudConnectFormState,
    sftp_form: &SftpLocationForm,
    saved_sftp_locations: &[SavedSftpLocation],
    sftp_busy: bool,
) -> Element<'a, Message> {
    let network_can_connect = network_form.can_connect();

    column![
        text(tr("connections-description"))
            .size(10)
            .style(theme::muted_text_style),
        container(
            column![
                text(tr("connections-network-title")).size(14),
                text(tr("connections-network-description"))
                    .size(10)
                    .style(theme::muted_text_style),
                iced::widget::rule::horizontal(1),
                build_network_connect_fields(network_form),
                row![
                    iced::widget::space::horizontal(),
                    button(text(tr("connections-connect")).size(12))
                        .on_press_maybe(
                            network_can_connect
                                .then_some(ConnectionMessage::PerformConnectNetwork.into())
                        )
                        .padding(8),
                ]
                .spacing(8),
            ]
            .spacing(12),
        )
        .padding(16)
        .style(theme::dialog_card_style),
        sftp::card(sftp_form, saved_sftp_locations, sftp_busy),
        container(
            column![
                text(tr("connections-cloud-title")).size(14),
                text(tr("connections-cloud-description"))
                    .size(10)
                    .style(theme::muted_text_style),
                iced::widget::rule::horizontal(1),
                build_cloud_connect_fields(cloud_form),
                row![
                    iced::widget::space::horizontal(),
                    cloud_connect_action(cloud_form),
                ]
                .spacing(8),
            ]
            .spacing(12),
        )
        .padding(16)
        .style(theme::dialog_card_style),
    ]
    .spacing(16)
    .into()
}

fn build_network_connect_fields<'a>(
    form: &'a NetworkConnectFormState,
) -> iced::widget::Column<'a, Message> {
    let mut content = column![].spacing(12);
    let proto_picker = pick_list(
        NetworkProtocol::ALL.as_slice(),
        Some(form.protocol),
        |protocol| ConnectionMessage::SetNetworkProtocol(protocol).into(),
    )
    .text_size(11)
    .padding(4);

    content = content.push(labeled(
        tr("connections-protocol-label"),
        90.0,
        proto_picker,
    ));

    if form.protocol == NetworkProtocol::Smb {
        content = content.push(labeled(
            tr("connections-smb-transport-label"),
            90.0,
            text(tr("connections-smb-native-mode")).size(12),
        ));
        content = content.push(
            row![
                text("").width(Length::Fixed(90.0)),
                checkbox(form.smb_allow_guest)
                    .label(tr("connections-smb-allow-guest"))
                    .on_toggle(|value| {
                        ConnectionMessage::NetworkSmbAllowGuestChanged(value).into()
                    })
                    .size(14),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center),
        );
    }

    content = content.push(labeled(
        tr("connections-server-label"),
        90.0,
        text_input(&tr("connections-server-placeholder"), &form.server)
            .on_input(|value| ConnectionMessage::NetworkServerChanged(value).into())
            .padding(6)
            .size(12),
    ));

    if form.protocol == NetworkProtocol::Smb {
        content = content.push(labeled(
            tr("connections-smb-port-label"),
            90.0,
            text_input(
                &tr("connections-smb-port-placeholder"),
                &form.smb_port_input,
            )
            .on_input(|value| ConnectionMessage::NetworkSmbPortChanged(value).into())
            .padding(6)
            .size(12)
            .width(Length::Fixed(96.0)),
        ));
    }

    content = content.push(labeled(
        tr("connections-username-label"),
        90.0,
        text_input(&tr("connections-optional-placeholder"), &form.username)
            .on_input(|value| ConnectionMessage::NetworkUsernameChanged(value).into())
            .padding(6)
            .size(12),
    ));

    if form.protocol == NetworkProtocol::Smb {
        content = content.push(labeled(
            tr("connections-smb-domain-label"),
            90.0,
            text_input(&tr("connections-optional-placeholder"), &form.smb_domain)
                .on_input(|value| ConnectionMessage::NetworkSmbDomainChanged(value).into())
                .padding(6)
                .size(12),
        ));
        content = content.push(labeled(
            tr("connections-password-label"),
            90.0,
            text_input(&tr("connections-optional-placeholder"), &form.smb_password)
                .on_input(|value| ConnectionMessage::NetworkSmbPasswordChanged(value).into())
                .padding(6)
                .size(12)
                .secure(true),
        ));
    }

    let browse_btn_label = if form.browsing_shares {
        tr("connections-browsing-shares")
    } else {
        tr("connections-browse-shares")
    };
    content = content.push(
        row![
            text("").width(Length::Fixed(90.0)),
            button(text(browse_btn_label).size(11))
                .on_press_maybe(if !form.browsing_shares && !form.server.is_empty() {
                    Some(ConnectionMessage::BrowseNetworkShares.into())
                } else {
                    None
                })
                .padding([4, 12])
                .style(button::secondary),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
    );

    let share_label = match form.protocol {
        NetworkProtocol::Smb => tr("connections-share-label"),
        NetworkProtocol::Nfs => tr("connections-export-label"),
    };
    let share_hint = match form.protocol {
        NetworkProtocol::Smb => tr("connections-share-placeholder"),
        NetworkProtocol::Nfs => tr("connections-export-placeholder"),
    };

    if let Some(shares) = form.available_shares.as_deref() {
        let share_options: Vec<String> = shares.to_vec();
        let selected = if form.share_path.is_empty() {
            None
        } else {
            Some(form.share_path.clone())
        };
        let share_picker = pick_list(share_options, selected, |share| {
            ConnectionMessage::NetworkShareSelected(share).into()
        })
        .text_size(11)
        .padding(4)
        .width(Length::Fill);
        content = content.push(labeled(share_label, 90.0, share_picker));
    } else {
        content = content.push(labeled(
            share_label,
            90.0,
            text_input(&share_hint, &form.share_path)
                .on_input(|value| ConnectionMessage::NetworkShareChanged(value).into())
                .padding(6)
                .size(12),
        ));
    }

    if let Some(error) = form.error_message.as_deref() {
        content = content.push(error_card(error));
    }

    content
}

pub fn view_connect_network_dialog<'a>(form: &'a NetworkConnectFormState) -> Element<'a, Message> {
    let can_connect = form.can_connect();
    let content = column![
        text(tr("connections-network-dialog-title")).size(16),
        iced::widget::rule::horizontal(1),
        build_network_connect_fields(form),
        row![
            iced::widget::space::horizontal(),
            button(text(tr("common-cancel")).size(12))
                .on_press(DialogMessage::Close.into())
                .padding(8)
                .style(button::secondary),
            button(text(tr("connections-connect")).size(12))
                .on_press_maybe(
                    can_connect.then_some(ConnectionMessage::PerformConnectNetwork.into())
                )
                .padding(8),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .padding(theme::DIALOG_PADDING);

    container(content)
        .width(Length::Fixed(420.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

fn build_cloud_connect_fields<'a>(
    form: &'a CloudConnectFormState,
) -> iced::widget::Column<'a, Message> {
    let mut content = column![].spacing(12);
    let provider_picker = pick_list(
        CloudProvider::ALL.as_slice(),
        Some(form.provider),
        |provider| ConnectionMessage::SetCloudProvider(provider).into(),
    )
    .text_size(11)
    .padding(4);

    content = content.push(labeled(
        tr("connections-provider-label"),
        110.0,
        provider_picker,
    ));
    content = content.push(labeled(
        tr("connections-display-name-label"),
        110.0,
        text_input(
            &tr("connections-display-name-placeholder"),
            &form.display_name,
        )
        .on_input_maybe(
            form.oauth_attempt
                .is_none()
                .then_some(|value| ConnectionMessage::CloudDisplayNameChanged(value).into()),
        )
        .padding(6)
        .size(12),
    ));

    match form.provider {
        CloudProvider::S3 => {
            content = content.push(labeled(
                tr("connections-s3-bucket-label"),
                110.0,
                text_input(&tr("connections-s3-bucket-placeholder"), &form.s3_bucket)
                    .on_input(|value| ConnectionMessage::CloudS3BucketChanged(value).into())
                    .padding(6)
                    .size(12),
            ));
            content = content.push(labeled(
                tr("connections-s3-region-label"),
                110.0,
                text_input(&tr("connections-s3-region-placeholder"), &form.s3_region)
                    .on_input(|value| ConnectionMessage::CloudS3RegionChanged(value).into())
                    .padding(6)
                    .size(12),
            ));
            content = content.push(labeled(
                tr("connections-s3-endpoint-label"),
                110.0,
                text_input(
                    &tr("connections-optional-placeholder"),
                    &form.s3_endpoint_url,
                )
                .on_input(|value| ConnectionMessage::CloudS3EndpointChanged(value).into())
                .padding(6)
                .size(12),
            ));
            content = content.push(
                text(tr("connections-s3-conditional-writes-note"))
                    .size(10)
                    .style(theme::muted_text_style),
            );
            if !form.s3_endpoint_url.is_empty() {
                content = content.push(
                    checkbox(form.s3_conditional_writes_confirmed)
                        .label(tr("connections-s3-conditional-writes-confirm"))
                        .on_toggle(|value| {
                            ConnectionMessage::CloudS3ConditionalWritesConfirmed(value).into()
                        }),
                );
            }
            content = content.push(labeled(
                tr("connections-s3-prefix-label"),
                110.0,
                text_input(&tr("connections-optional-placeholder"), &form.s3_prefix)
                    .on_input(|value| ConnectionMessage::CloudS3PrefixChanged(value).into())
                    .padding(6)
                    .size(12),
            ));
        }
        CloudProvider::PCloud => {
            content = content.push(labeled(
                tr("connections-pcloud-client-id-label"),
                110.0,
                text_input(
                    &tr("connections-pcloud-client-id-placeholder"),
                    &form.pcloud_client_id,
                )
                .on_input(|value| ConnectionMessage::CloudPCloudClientIdChanged(value).into())
                .padding(6)
                .size(12),
            ));
            content = content.push(labeled(
                tr("connections-pcloud-redirect-label"),
                110.0,
                text_input(
                    &tr("connections-pcloud-redirect-placeholder"),
                    &form.pcloud_redirect_url,
                )
                .on_input(|value| ConnectionMessage::CloudPCloudRedirectUrlChanged(value).into())
                .padding(6)
                .size(12),
            ));
            if let Some(auth_url) = form.pcloud_auth_url.as_deref() {
                content = content.push(
                    container(text(auth_url).size(10))
                        .padding(8)
                        .style(theme::dialog_card_style),
                );
            }
            content = content.push(labeled(
                tr("connections-pcloud-callback-label"),
                110.0,
                text_input(
                    &tr("connections-pcloud-callback-placeholder"),
                    &form.pcloud_callback_url,
                )
                .on_input(|value| ConnectionMessage::CloudPCloudCallbackChanged(value).into())
                .padding(6)
                .size(12),
            ));
            content = content.push(
                button(text(tr("connections-open-auth-page")).size(12))
                    .on_press(ConnectionMessage::StartCloudAuthorization.into())
                    .padding(8)
                    .style(button::secondary),
            );
        }
        CloudProvider::GoogleDrive | CloudProvider::OneDrive => {
            let provider = form.provider;
            let google = provider == CloudProvider::GoogleDrive;
            let editable = form.oauth_attempt.is_none();
            content = content
                .push(labeled(
                    tr("connections-oauth-client-id-label"),
                    110.0,
                    text_input(
                        &tr(if google {
                            "connections-drive-client-id-placeholder"
                        } else {
                            "connections-onedrive-client-id-placeholder"
                        }),
                        form.oauth_client_id().unwrap_or_default(),
                    )
                    .on_input_maybe(editable.then_some(move |value| {
                        ConnectionMessage::CloudOAuthClientIdChanged(provider, value).into()
                    }))
                    .padding(6)
                    .size(12),
                ))
                .push(
                    text(tr(if google {
                        "connections-drive-client-id-note"
                    } else {
                        "connections-onedrive-client-id-note"
                    }))
                    .size(10)
                    .style(theme::muted_text_style),
                );
            if google {
                content = content
                    .push(text(tr("connections-drive-file-note")).size(12))
                    .push(
                        checkbox(form.drive_scope == DriveScope::FullDrive)
                            .label(tr("connections-drive-full-choice"))
                            .on_toggle_maybe(editable.then_some(|full| {
                                ConnectionMessage::CloudDriveScopeChanged(if full {
                                    DriveScope::FullDrive
                                } else {
                                    DriveScope::File
                                })
                                .into()
                            })),
                    )
                    .push(text(tr("connections-drive-full-warning")).size(12));
            }
            if let Some(attempt) = &form.oauth_attempt {
                content = content.push(
                    text(tr(match (google, attempt.is_finishing()) {
                        (true, true) => "connections-drive-finishing",
                        (true, false) => "connections-drive-authorizing",
                        (false, true) => "connections-onedrive-finishing",
                        (false, false) => "connections-onedrive-authorizing",
                    }))
                    .size(12),
                );
            }
        }
        CloudProvider::SharePoint => {
            if let Some(picker) = &form.sharepoint_picker {
                content = content.push(sharepoint_picker(picker));
            } else {
                content = content
                    .push(labeled(
                        tr("connections-oauth-client-id-label"),
                        110.0,
                        text_input(
                            &tr("connections-onedrive-client-id-placeholder"),
                            &form.sharepoint_client_id,
                        )
                        .on_input_maybe(form.oauth_attempt.is_none().then_some(|value| {
                            ConnectionMessage::CloudOAuthClientIdChanged(
                                CloudProvider::SharePoint,
                                value,
                            )
                            .into()
                        }))
                        .padding(6)
                        .size(12),
                    ))
                    .push(text(tr("connections-sharepoint-permissions")).size(12));
                if let Some(attempt) = &form.oauth_attempt {
                    content = content.push(
                        text(tr(if attempt.is_finishing() {
                            "connections-sharepoint-finishing"
                        } else {
                            "connections-onedrive-authorizing"
                        }))
                        .size(12),
                    );
                }
            }
        }
        CloudProvider::WebDav => {
            content = content
                .push(labeled(
                    tr("connections-webdav-url-label"),
                    110.0,
                    text_input(
                        &tr("connections-webdav-url-placeholder"),
                        form.webdav_base_url.as_str(),
                    )
                    .on_input(|value| {
                        ConnectionMessage::CloudWebDavBaseUrlChanged(value.into()).into()
                    })
                    .padding(6)
                    .size(12),
                ))
                .push(labeled(
                    tr("connections-username-label"),
                    110.0,
                    text_input("", form.webdav_username.as_str())
                        .on_input(|value| {
                            ConnectionMessage::CloudWebDavUsernameChanged(value.into()).into()
                        })
                        .padding(6)
                        .size(12),
                ))
                .push(labeled(
                    tr("connections-password-label"),
                    110.0,
                    text_input("", form.webdav_password.as_str())
                        .secure(true)
                        .on_input(|value| {
                            ConnectionMessage::CloudWebDavPasswordChanged(value.into()).into()
                        })
                        .padding(6)
                        .size(12),
                ));
        }
    }

    if let Some(error) = form.error_message.as_deref() {
        content = content.push(error_card(error));
    }

    content
}

fn sharepoint_picker(picker: &SharePointPicker) -> Element<'_, Message> {
    let idle = !picker.loading;
    let search = (idle && !picker.query.trim().is_empty())
        .then_some(SharePointMessage::Search { more: false }.into());
    let mut content = column![
        text(tr("connections-sharepoint-picker-note")).size(12),
        row![
            text_input(
                &tr("connections-sharepoint-search-placeholder"),
                &picker.query
            )
            .on_input_maybe(idle.then_some(|value| SharePointMessage::QueryChanged(value).into()))
            .on_submit_maybe(search.clone())
            .padding(6)
            .size(12),
            button(text(tr("connections-sharepoint-search")).size(12))
                .on_press_maybe(search)
                .padding(6),
        ]
        .spacing(8),
    ]
    .spacing(8);
    if let Some(sites) = &picker.sites {
        if sites.items.is_empty() {
            content = content.push(text(tr("connections-sharepoint-no-sites")).size(12));
        } else {
            content = content.push(
                pick_list(sites.items.as_slice(), picker.site.as_ref(), |site| {
                    SharePointMessage::SiteSelected(site.id).into()
                })
                .placeholder(tr("connections-sharepoint-choose-site"))
                .width(Length::Fill)
                .text_size(12),
            );
        }
        if sites.next.is_some() {
            content = content.push(
                button(text(tr("connections-sharepoint-more-sites")).size(12))
                    .on_press_maybe(idle.then_some(SharePointMessage::Search { more: true }.into()))
                    .style(button::secondary),
            );
        }
    }
    if let Some(libraries) = &picker.libraries {
        if libraries.items.is_empty() {
            content = content.push(text(tr("connections-sharepoint-no-libraries")).size(12));
        } else {
            content = content.push(
                pick_list(
                    libraries.items.as_slice(),
                    picker.library.as_ref(),
                    |library| SharePointMessage::LibrarySelected(library.id).into(),
                )
                .placeholder(tr("connections-sharepoint-choose-library"))
                .width(Length::Fill)
                .text_size(12),
            );
        }
        if libraries.next.is_some() {
            content = content.push(
                button(text(tr("connections-sharepoint-more-libraries")).size(12))
                    .on_press_maybe(
                        idle.then_some(SharePointMessage::LoadLibraries { more: true }.into()),
                    )
                    .style(button::secondary),
            );
        }
    } else if picker.site.is_some() && idle {
        content = content.push(
            button(text(tr("connections-sharepoint-retry-libraries")).size(12))
                .on_press(SharePointMessage::LoadLibraries { more: false }.into())
                .style(button::secondary),
        );
    }
    if picker.loading {
        content = content.push(text(tr("connections-sharepoint-loading")).size(12));
    }
    content.into()
}

fn cloud_connect_action(form: &CloudConnectFormState) -> Element<'_, Message> {
    if let Some(attempt) = &form.oauth_attempt {
        if !attempt.is_finishing() {
            let cancel = button(text(tr("connections-oauth-cancel-auth")).size(12))
                .on_press(ConnectionMessage::CancelCloudOAuth.into())
                .padding(8)
                .style(button::secondary);
            if form.sharepoint_picker.is_some() {
                return row![
                    cancel,
                    button(text(tr("connections-sharepoint-connect-library")).size(12))
                        .on_press_maybe(
                            form.can_connect()
                                .then_some(ConnectionMessage::PerformConnectCloud.into())
                        )
                        .padding(8),
                ]
                .spacing(8)
                .into();
            }
            return cancel.into();
        }
    }
    let label = match form.provider {
        CloudProvider::S3 | CloudProvider::WebDav => "connections-connect",
        CloudProvider::PCloud => "connections-connect-after-auth",
        CloudProvider::GoogleDrive | CloudProvider::OneDrive => "connections-oauth-authorize",
        CloudProvider::SharePoint => "connections-oauth-authorize",
    };
    button(text(tr(label)).size(12))
        .on_press_maybe(
            form.can_connect()
                .then_some(ConnectionMessage::PerformConnectCloud.into()),
        )
        .padding(8)
        .into()
}

pub fn view_connect_cloud_dialog<'a>(form: &'a CloudConnectFormState) -> Element<'a, Message> {
    let dismiss_label = if form
        .oauth_attempt
        .as_ref()
        .is_some_and(|attempt| attempt.is_finishing())
    {
        "common-close"
    } else {
        "common-cancel"
    };
    let content = column![
        text(tr("connections-cloud-dialog-title")).size(16),
        iced::widget::rule::horizontal(1),
        build_cloud_connect_fields(form),
        row![
            iced::widget::space::horizontal(),
            button(text(tr(dismiss_label)).size(12))
                .on_press(DialogMessage::Close.into())
                .padding(8)
                .style(button::secondary),
            cloud_connect_action(form),
        ]
        .spacing(8),
    ]
    .spacing(12)
    .padding(theme::DIALOG_PADDING);

    container(content)
        .width(Length::Fixed(520.0))
        .padding(theme::DIALOG_PADDING)
        .style(theme::dialog_card_style)
        .into()
}

/// A form row: a fixed-width label and its field.
fn labeled<'a>(
    label: impl iced::widget::text::IntoFragment<'a>,
    label_width: f32,
    field: impl Into<Element<'a, Message>>,
) -> iced::widget::Row<'a, Message> {
    row![
        text(label).size(12).width(Length::Fixed(label_width)),
        field.into()
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)
}

fn error_card<'a>(error: impl iced::widget::text::IntoFragment<'a>) -> Element<'a, Message> {
    container(
        text(error)
            .size(11)
            .color(iced::Color::from_rgb(0.9, 0.3, 0.3)),
    )
    .padding(8)
    .style(theme::dialog_card_style)
    .into()
}
