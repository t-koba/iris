use super::*;
use proptest::prelude::*;

proptest! {
    #[test]
    fn smb_relative_path_normalizes_separators(
        components in prop::collection::vec("[A-Za-z0-9_-]{1,12}", 0..16),
        use_backslash in any::<bool>(),
    ) {
        let separator = if use_backslash { "\\" } else { "/" };
        let display_path = components.join(separator);

        prop_assert_eq!(
            smb_relative_path(&display_path).expect("relative components should be valid"),
            components.join("\\")
        );
    }

    #[test]
    fn smb_relative_path_rejects_parent_traversal(
        prefix in prop::collection::vec("[A-Za-z0-9_-]{1,12}", 0..8),
        suffix in prop::collection::vec("[A-Za-z0-9_-]{1,12}", 0..8),
    ) {
        let mut components = prefix;
        components.push("..".to_string());
        components.extend(suffix);

        prop_assert!(smb_relative_path(&components.join("/")).is_err());
    }
}

#[test]
fn query_directory_status_reports_negotiated_limit_and_request_shape() {
    let error = smb_list_directory_error(
        SmbConnectionError::UnexpectedQueryDirectoryStatus {
            status: 0xc000_000d,
            message_id: 17,
            file_information_class: 0x25,
            flags: 0x01,
            file_index: 0,
            file_id_persistent: 0x0102_0304_0506_0708,
            file_id_volatile: 0x1112_1314_1516_1718,
            file_name_bytes: 2,
            output_buffer_length: 65_536,
            request_credit_charge: 0,
            response_credits_granted: 3,
        },
        Smb2Dialect::Smb311,
        8 * 1024 * 1024,
    );
    let BackendError::Internal(error) = error else {
        panic!("server status must remain a non-retryable internal error");
    };
    let message = error.to_string();
    assert!(message.contains("max_transact_size=8388608"));
    assert!(message.contains("output_buffer_length=65536"));
    assert!(message.contains("class=0x25"));
    assert!(message.contains("flags=0x01"));
    assert!(message.contains("file_index=0"));
    assert!(message.contains("file_id_persistent=0x0102030405060708"));
    assert!(message.contains("file_id_volatile=0x1112131415161718"));
    assert!(message.contains("file_name_bytes=2"));
    assert!(message.contains("request_credit_charge=0"));
    assert!(message.contains("response_credits_granted=3"));
    assert!(message.contains("dialect=Smb311"));
    assert!(!message.contains("*"), "do not print filename patterns");
}

#[test]
fn smb_status_and_fsctl_errors_do_not_trigger_connection_retries() {
    let status = smb_network_error(
        "probe",
        SmbConnectionError::UnexpectedStatus {
            command: Smb2Command::Create,
            status: 0xc000_0022,
        },
    );
    let fsctl_status = smb_network_error(
        "server-side copy",
        SmbConnectionError::UnexpectedFsctlStatus {
            name: "FSCTL_SRV_COPYCHUNK",
            ctl_code: FSCTL_SRV_COPYCHUNK,
            status: 0xc000_0022,
        },
    );
    let disconnect = smb_network_error(
        "probe",
        SmbConnectionError::ActorStopped {
            reason: "connection closed".to_string(),
        },
    );

    assert!(matches!(status, BackendError::Internal(_)));
    assert!(matches!(fsctl_status, BackendError::Internal(_)));
    assert!(matches!(disconnect, BackendError::Network(_)));
}

#[test]
fn smb_timeouts_are_reported_as_timeouts() {
    let deadline = smb_network_error("read", SmbConnectionError::RequestTimedOut { seconds: 30 });
    let socket = smb_network_error(
        "read",
        SmbConnectionError::Transport(SmbTransportError::Io(std::io::Error::from(
            std::io::ErrorKind::TimedOut,
        ))),
    );
    let refused = smb_network_error(
        "read",
        SmbConnectionError::Transport(SmbTransportError::Io(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
        ))),
    );

    assert!(matches!(
        deadline,
        BackendError::Network(NetworkErrorDetail {
            is_timeout: true,
            ..
        })
    ));
    assert!(matches!(
        socket,
        BackendError::Network(NetworkErrorDetail {
            is_timeout: true,
            ..
        })
    ));
    assert!(matches!(
        refused,
        BackendError::Network(NetworkErrorDetail {
            is_timeout: false,
            ..
        })
    ));
}
