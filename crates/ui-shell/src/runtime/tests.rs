mod credential_error_guidance_tests {
    use crate::runtime::*;

    #[test]
    fn credential_store_initialization_and_access_failures_route_to_distinct_guidance() {
        use crate::i18n::{initialize, translations_of};
        let restart = translations_of("backend-error-credential-store-initialization");
        let retry = translations_of("backend-error-credential-store");
        assert_eq!(restart.len(), 2);
        assert_eq!(retry.len(), 2);
        assert!(restart[0].contains("Restore your system credential manager"));
        assert!(restart[0].contains("restart Iris"));
        assert!(retry[0].contains("try again"));
        assert!(!retry[0].contains("restart Iris"));

        for (i, locale) in ["en", "ja"].into_iter().enumerate() {
            initialize(Some(locale));
            let guidance = BackendErrorGuidance::localized();
            assert_ne!(restart[i], retry[i]);
            assert_eq!(
                guidance.format_credential(CredentialError::StoreInitializationFailed),
                restart[i]
            );
            assert_eq!(
                guidance.format_backend(BackendError::CredentialStoreInitializationFailed),
                restart[i]
            );
            assert_eq!(
                guidance.format_credential(CredentialError::StoreUnavailable {
                    message: "store locked".into(),
                }),
                retry[i]
            );
            assert_eq!(
                guidance.format_backend(BackendError::CredentialStoreUnavailable {
                    message: "store locked".into(),
                }),
                retry[i]
            );
        }
    }

    #[test]
    fn transfer_guidance_distinguishes_provider_limits_staging_and_recovery() {
        for locale in ["en", "ja"] {
            crate::i18n::initialize(Some(locale));
            let guidance = BackendErrorGuidance::localized();
            for (operation, key) in [
                (NFS_NO_REPLACE_UNAVAILABLE, "backend-error-nfs-no-replace"),
                (
                    S3_CUSTOM_ENDPOINT_CONDITIONAL_WRITES_UNCONFIRMED,
                    "connections-s3-conditional-writes-required",
                ),
            ] {
                assert_eq!(
                    relay_transfer_error(BackendError::Unsupported { operation }, &guidance),
                    crate::i18n::tr(key)
                );
            }
            let message = |error: StagingError| {
                relay_transfer_error(BackendError::Internal(Box::new(error)), &guidance)
            };
            assert_eq!(
                message(StagingError::NotPrivate),
                crate::i18n::tr("backend-error-private-staging")
            );
            let backup = ".iris-write-test/original";
            assert_eq!(
                message(StagingError::BackupRemaining(backup.into())),
                format!(
                    "{} {backup}",
                    crate::i18n::tr("backend-error-recovery-file")
                )
            );
        }
    }

    #[test]
    fn stale_source_listing_guidance_is_localized_and_captured_before_worker_execution() {
        use crate::i18n::{initialize, translations_of};

        let messages = translations_of("backend-error-source-listing-may-be-stale");
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("Refresh the source folder"));
        assert!(messages[0].contains("listing may be out of date"));
        assert!(messages[1]
            .contains("\u{30d5}\u{30a9}\u{30eb}\u{30c0}\u{30fc}\u{3092}\u{66f4}\u{65b0}"));

        for (index, (ui_locale, worker_locale)) in
            [("en", "ja"), ("ja", "en")].into_iter().enumerate()
        {
            initialize(Some(ui_locale));
            let expected = crate::i18n::tr("backend-error-source-listing-may-be-stale");
            let direct_guidance = BackendErrorGuidance::localized();
            assert_eq!(
                direct_guidance.format_backend(BackendError::SourceListingMayBeStale {
                    detail: "synthetic HTTP 400".into(),
                }),
                expected
            );
            let guidance = BackendErrorGuidance::localized();
            let actual = std::thread::spawn(move || {
                initialize(Some(worker_locale));
                relay_transfer_error(
                    BackendError::SourceListingMayBeStale {
                        detail: "synthetic HTTP 400".into(),
                    },
                    &guidance,
                )
            })
            .join()
            .unwrap();
            assert_eq!(actual, expected, "locale index {index}");
        }
    }

    #[test]
    fn captured_credential_guidance_is_independent_of_worker_locale() {
        for (ui_locale, worker_locale) in [("en", "ja"), ("ja", "en")] {
            crate::i18n::initialize(Some(ui_locale));
            let expected = crate::i18n::tr("backend-error-credential-store-initialization");
            let guidance = BackendErrorGuidance::localized();
            let actual = std::thread::spawn(move || {
                crate::i18n::initialize(Some(worker_locale));
                guidance.format_credential(CredentialError::StoreInitializationFailed)
            })
            .join()
            .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn known_credential_failures_use_specific_localized_guidance() {
        let guidance = BackendErrorGuidance::localized();
        assert_eq!(
            guidance.format_credential(CredentialError::InvalidSavedCredential {
                message: "bad data".into(),
            }),
            crate::i18n::tr("backend-error-credential-repair")
        );
        assert_eq!(
            guidance.format_credential(CredentialError::NotFound {
                key: "pcloud:account".into(),
            }),
            crate::i18n::tr("backend-error-auth")
        );
        assert_eq!(
            guidance.format_backend(BackendError::CredentialRepairRequired {
                message: "invalid token data".into(),
            }),
            crate::i18n::tr("backend-error-credential-repair")
        );
    }
}

#[cfg(test)]
mod move_cancellation_tests {
    use crate::runtime::*;

    #[test]
    fn relay_transfer_cancellation_maps_to_driver_marker_only() {
        for (kind, message, expected) in [
            (
                std::io::ErrorKind::Interrupted,
                "transfer canceled",
                "transfer canceled",
            ),
            (
                std::io::ErrorKind::Other,
                "transfer canceled",
                "internal error: transfer canceled",
            ),
            (
                std::io::ErrorKind::Interrupted,
                "another interruption",
                "internal error: another interruption",
            ),
        ] {
            let error = BackendError::Internal(Box::new(std::io::Error::new(kind, message)));
            let guidance = BackendErrorGuidance::localized();
            assert_eq!(relay_transfer_error(error, &guidance), expected);
        }
    }

    #[tokio::test]
    async fn move_verification_guard_wakes_on_cancellation() {
        let control = TransferControl::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn({
            let control = control.clone();
            async move {
                verify_before_move_delete(&control, async {
                    started_tx.send(()).unwrap();
                    std::future::pending::<Result<(), String>>().await
                })
                .await
            }
        });
        started_rx.await.unwrap();
        control.cancel();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap(),
            Err("transfer canceled".to_string())
        );
    }

    #[tokio::test]
    async fn move_verification_guard_rechecks_and_preserves_uncancelled_results() {
        let control = TransferControl::new();
        assert_eq!(
            verify_before_move_delete(&control, async { Ok(()) }).await,
            Ok(())
        );
        assert_eq!(
            verify_before_move_delete(&control, async { Err::<(), _>("mismatch".to_string()) })
                .await,
            Err("mismatch".to_string())
        );
        assert_eq!(
            verify_before_move_delete(&control, async {
                control.cancel();
                Ok(())
            })
            .await,
            Err("transfer canceled".to_string())
        );
    }
}

#[cfg(test)]
mod cloud_config_tests {
    use crate::runtime::{
        CloudAccountConfig, DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
        DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
    };

    #[test]
    fn pcloud_idle_timeout_has_a_safe_legacy_default_and_round_trips() {
        let mut saved = serde_json::json!({
            "provider": "p_cloud", "backend_id": "pcloud:test", "display_name": "Test",
            "account_id": "account", "api_base": "https://api.pcloud.com"
        });
        let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
        assert!(matches!(
            config,
            CloudAccountConfig::PCloud {
                transfer_idle_timeout_secs: DEFAULT_PCLOUD_TRANSFER_IDLE_TIMEOUT_SECS,
                max_list_folder_json_bytes: DEFAULT_PCLOUD_MAX_LIST_FOLDER_JSON_BYTES,
                ..
            }
        ));

        saved["transfer_idle_timeout_secs"] = 7.into();
        saved["max_list_folder_json_bytes"] = 8_388_608usize.into();
        let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
        assert!(matches!(
            config,
            CloudAccountConfig::PCloud {
                transfer_idle_timeout_secs: 7,
                max_list_folder_json_bytes: 8_388_608,
                ..
            }
        ));
        let round_trip: CloudAccountConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert!(matches!(
            round_trip,
            CloudAccountConfig::PCloud {
                transfer_idle_timeout_secs: 7,
                max_list_folder_json_bytes: 8_388_608,
                ..
            }
        ));
    }

    #[test]
    fn s3_confirmation_defaults_closed_and_round_trips() {
        let mut saved = serde_json::json!({
            "provider": "s3", "backend_id": "s3:test", "display_name": "Test",
            "bucket": "archive", "region": "us-east-1", "endpoint_url": "https://s3.test",
            "prefix": null
        });
        for confirmed in [false, true] {
            if confirmed {
                saved["custom_endpoint_conditional_writes_confirmed"] = true.into();
            }
            let config: CloudAccountConfig = serde_json::from_value(saved.clone()).unwrap();
            assert!(matches!(&config, CloudAccountConfig::S3 {
                custom_endpoint_conditional_writes_confirmed, ..
            } if *custom_endpoint_conditional_writes_confirmed == confirmed));
            let round_trip: CloudAccountConfig =
                serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
            assert!(matches!(round_trip, CloudAccountConfig::S3 {
                custom_endpoint_conditional_writes_confirmed, ..
            } if custom_endpoint_conditional_writes_confirmed == confirmed));
        }
        saved["custom_endpoint_conditional_writes_confirmed"] = "true".into();
        assert!(serde_json::from_value::<CloudAccountConfig>(saved).is_err());
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod native_path_tests {
    use crate::runtime::*;

    #[test]
    fn native_name_directory_mirror_keeps_distinct_keys() {
        use std::os::unix::ffi::OsStringExt;
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let native = std::ffi::OsString::from_vec(b"native-\xff.txt".to_vec());
        let alias = std::ffi::OsString::from("native-\u{fffd}.txt");
        for dir in [src.path(), dst.path()] {
            std::fs::write(dir.join(&native), b"A").unwrap();
            std::fs::write(dir.join(&alias), b"replacement sibling B").unwrap();
            let entries = read_dir_map(dir).unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[&native], dir.join(&native));
            assert_eq!(entries[&alias], dir.join(&alias));
        }
        verify_path_mirror(src.path(), dst.path(), true).unwrap();
        // Same display labels and entry count, but not the same native name.
        let other = std::ffi::OsString::from_vec(b"native-\xfe.txt".to_vec());
        std::fs::rename(dst.path().join(&native), dst.path().join(other)).unwrap();
        assert!(verify_path_mirror(src.path(), dst.path(), true)
            .unwrap_err()
            .contains("missing destination child"));
    }
}
