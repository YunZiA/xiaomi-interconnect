use super::*;

    fn logical_request(service_name: &str, further_confirm: bool) -> LogiConnRequestFrame {
        LogiConnRequestFrame {
            further_confirm,
            service_name: service_name.to_owned(),
            private_data: Vec::new(),
            trust_level: SAME_ACCOUNT_TRUST_LEVEL,
            timeout: LOGICAL_SYNC_TIMEOUT_MS,
            request_conn_type: WIFI_LAN_MEDIUM_GROUP,
            field7_enabled: true,
            options: Vec::new(),
        }
    }

    #[test]
    fn supported_logical_service_recognizes_both_clipboard_packages() {
        assert_eq!(
            supported_logical_service(MESSAGE_CENTER_SYNC_SERVICE),
            Some(SupportedLogicalService::MessageCenter)
        );
        assert_eq!(
            supported_logical_service(UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE),
            Some(SupportedLogicalService::UniversalClipboard)
        );
        assert_eq!(
            supported_logical_service(MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE),
            Some(SupportedLogicalService::UniversalClipboard)
        );
        assert_eq!(supported_logical_service("unknown:service"), None);
    }

    #[test]
    fn dedicated_clipboard_request_accepts_response_ack_profile() {
        for service_name in [
            UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE,
            MILINK_UNIVERSAL_CLIPBOARD_CHANNEL_SERVICE,
        ] {
            let mut request = logical_request(service_name, true);
            request.private_data = vec![1, 2, 3];
            assert!(validate_message_center_request(&request).is_ok());
        }
    }

    #[test]
    fn generic_message_center_rejects_response_ack_profile() {
        let request = logical_request(MESSAGE_CENTER_SYNC_SERVICE, true);
        assert!(validate_message_center_request(&request).is_err());
    }

    #[test]
    fn outbound_linux_master_request_omits_confirm_info() {
        let request = linux_master_message_center_request();
        assert!(request.private_data.is_empty());
        assert!(!request.further_confirm);
        assert!(validate_message_center_request(&request).is_ok());
    }

    #[test]
    fn incoming_generic_slave_confirm_info_is_accepted() {
        let mut request = logical_request(MESSAGE_CENTER_SYNC_SERVICE, false);
        request.private_data = ConfirmInfoFrame::generic_local_slave()
            .encode_private_data()
            .unwrap();
        assert!(validate_message_center_request(&request).is_ok());
    }

    #[test]
    fn realtime_failure_diagnostics_are_stable_and_data_free() {
        assert_eq!(
            AttemptFailure::OpenTransport.diagnostic_code(),
            "kcp_open_failed"
        );
        assert_eq!(
            AttemptFailure::PhysicalRejected(123).diagnostic_code(),
            "physical_sync_rejected"
        );
        assert_eq!(
            AttemptFailure::Timeout {
                physical_accepted: true,
                auth_frames: 0,
                client_auth_payloads: 0,
                phase: SameAccountClientPhase::NotStarted,
                peer_acknowledged: false,
                logical_request_sent: false,
                logical_connected: false,
                device_info_request_sent: false,
                device_info_reply_received: false,
                remote_device_info_received: false,
                adv_request_sent: false,
                remote_adv_key_received: false,
                local_adv_key_sent: false,
                clipboard_sent: false,
                clipboard_messages_received: 0,
                clipboard_expected_match: false,
            }
            .diagnostic_code(),
            "message_center_timeout"
        );
    }

    #[test]
    fn file_receive_diagnostics_expose_only_the_failed_stage() {
        let info_error =
            anyhow::anyhow!("phone rejected request").context("file_channel_file_info_receive");
        assert_eq!(
            clipboard_file_receive_diagnostic_code(&info_error),
            "clipboard_file_info_failed"
        );

        let stream_error =
            anyhow::anyhow!("offset mismatch").context("file_channel_file_stream_receive");
        assert_eq!(
            clipboard_file_receive_diagnostic_code(&stream_error),
            "clipboard_file_stream_failed"
        );

        let persist_error =
            anyhow::anyhow!("permission denied").context("persist received Xiaomi clipboard file");
        assert_eq!(
            clipboard_file_receive_diagnostic_code(&persist_error),
            "clipboard_file_persist_failed"
        );
    }
