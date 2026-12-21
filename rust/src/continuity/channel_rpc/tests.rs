use super::*;


    fn response_bytes(response: ChannelResponse) -> Vec<u8> {
        match response {
            ChannelResponse::Bytes(bytes) => bytes,
            ChannelResponse::File(_) => panic!("expected Packet::FromBytes response"),
        }
    }

    fn channel_server(client_channel_id: u32) -> anyhow::Result<UniversalClipboardChannelServer> {
        let request = RequestOfPeerPort {
            client_channel_id,
            field2_unknown: 0,
            field3_unknown: 0,
            trans_key: vec![0x11; 32],
            user_security_key: vec![0x22; 32],
        };
        let user_info = ChannelUserInfo {
            platform_type: 2,
            app_id: "com.miui.mishare.connectivity".to_string(),
            peer_port_request: request.encode_to_vec(),
            proxy_channel_request: Vec::new(),
            ..Default::default()
        };
        UniversalClipboardChannelServer::from_connection_private_data(&user_info.encode_to_vec())
    }

    fn socket_permission_denied(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
        })
    }

    #[test]
    fn opens_native_channel_before_serving_clipboard_rpc() {
        let server = match channel_server(22) {
            Ok(server) => server,
            Err(error) if socket_permission_denied(&error) => return,
            Err(error) => panic!("create clipboard channel server: {error:#}"),
        };
        let response = server.open_response().unwrap();
        let frame = decode_channel_protocol(&response).unwrap();
        assert_eq!(frame.protocol_type, CHANNEL_PROTOCOL_RESPONSE_PEER_PORT);
        let response = ResponseOfPeerPort::decode(frame.payload).unwrap();
        assert_eq!(response.client_channel_id, 22);
        assert_eq!(response.server_channel_id, server.server_channel_id);
        assert_eq!(response.port, u32::from(server.socket_port));
        assert_eq!(response.sdk_socket, 1);
        assert_eq!(response.status, 0);
        assert_eq!(
            response.user_security_key,
            server.response_user_security_key
        );
    }

    #[test]
    fn matches_recovered_negotiation_and_packet_envelopes() {
        let channel_id = 0x1234_5678;
        let request = build_negotiation_request(channel_id);
        parse_negotiation_request(&request, channel_id).unwrap();
        assert_eq!(
            hex::encode(build_negotiation_response(channel_id)),
            "0101ffff000000220004010000040000001800030000000000041234567800030001000000040000ff00"
        );

        let payload = [0x08, 0x06, 0x42, 0x00];
        let wrapped = wrap_packet_bytes(&payload).unwrap();
        assert_eq!(
            hex::encode(&wrapped),
            "0101ffff000000160001010000010000000c000500000000000408064200"
        );
        assert_eq!(unwrap_packet_bytes(&wrapped).unwrap(), payload);
    }

    #[test]
    fn encrypts_and_reassembles_fragmented_channel_packets() {
        let key = [0x5a; 32];
        let plaintext = vec![0x33; 2501];
        let fragments = encode_encrypted_fragments(&plaintext, &key, 1000).unwrap();
        assert_eq!(fragments.len(), 3);
        let decoded = fragments
            .iter()
            .map(|fragment| decode_encrypted_fragment(fragment, &key).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(decoded[0].index, 0);
        assert_eq!(decoded[0].count, 3);
        assert_eq!(
            decoded
                .into_iter()
                .flat_map(|fragment| fragment.plaintext)
                .collect::<Vec<_>>(),
            plaintext
        );
    }

    #[test]
    fn file_stream_data_matches_native_channel_frame_shape() {
        let frame = wrap_file_stream_data(0x1234_5678, 0x0102_0304_0506_0708, b"PNG").unwrap();
        assert_eq!(
            hex::encode(frame),
            "0101ffff0000003d00030100000300000033000300000000000412345678000400010000000801020304050607080003000200000004000000030005000300000003504e47"
        );
    }

    #[test]
    fn accepts_hyperos_empty_file_stream_preamble() {
        let frame = hex::decode(
            "0101ffff0000003a00030100000300000030000300000000000400000000000400010000000800000000000357360003000200000004000000000005000300000000",
        )
        .unwrap();
        let block = parse_file_stream_data(&frame).unwrap();
        assert_eq!(block.packet_id, 0);
        assert_eq!(block.offset, 218_934);
        assert!(block.data.is_empty());
    }

    #[test]
    fn file_stream_states_match_native_channel_frames() {
        let accepted = wrap_file_stream_state(0, 2, 0xffff);
        assert_eq!(
            hex::encode(&accepted),
            "0101ffff0000002c000201000002000000220003000000000004000000000003000100000004000000020101000200000002ffff"
        );
        parse_file_stream_accept(&accepted).unwrap();

        let completed = wrap_file_stream_state(0, 3, 0xffff);
        assert_eq!(
            hex::encode(&completed),
            "0101ffff0000002c000201000002000000220003000000000004000000000003000100000004000000030101000200000002ffff"
        );
        parse_file_stream_success(&completed).unwrap();
    }

    #[test]
    fn socket_worker_serves_thumbnail_history_over_dedicated_kcp() {
        let mut server = match channel_server(35) {
            Ok(server) => server,
            Err(error) if socket_permission_denied(&error) => return,
            Err(error) => panic!("create clipboard channel server: {error:#}"),
        };
        let endpoint = SocketAddr::from(([127, 0, 0, 1], server.socket_port));
        let channel_id = server.server_channel_id;
        let transport_key = server.transport_key;
        let history = OutboundClipboardHistory::new();
        server.start_socket_worker(history.clone()).unwrap();
        // The logical publisher and the dedicated socket worker must observe
        // the same catalog even when the item is published after the worker
        // has taken ownership of its clone.
        history.record_text(12, "socket-channel clipboard");

        let mut client = XiaomiKcpSession::connect(endpoint).unwrap();
        client
            .send_message(&build_negotiation_request(channel_id))
            .unwrap();
        assert_eq!(
            client.receive_message(Duration::from_secs(5)).unwrap(),
            build_negotiation_response(channel_id)
        );

        let request = ChannelMessage {
            message_type: MessageType::RequestThumbnailInfo as i32,
            body: Some(channel_message::Body::RequestThumbnailInfo(
                RequestThumbnailInfo { timestamp: 0 },
            )),
        };
        let request = wrap_packet_bytes(&request.encode_to_vec()).unwrap();
        for fragment in encode_encrypted_fragments(&request, &transport_key, 7).unwrap() {
            client.send_message(&fragment).unwrap();
        }
        let response =
            receive_encrypted_business_packet(&mut client, &transport_key, Duration::from_secs(5))
                .unwrap();
        let response = ChannelMessage::decode(unwrap_packet_bytes(&response).unwrap()).unwrap();
        let channel_message::Body::ResponseThumbnailInfo(response) = response.body.unwrap() else {
            panic!("expected thumbnail response");
        };
        assert_eq!(response.response_status, 0);
        assert_eq!(response.detail_data.len(), 1);
        assert_eq!(response.detail_data[0].sequence_id, 12);
    }

    #[test]
    fn client_fetches_phone_hosted_file_stream() {
        let client = UniversalClipboardChannelClient::new();
        let mut server = match UniversalClipboardChannelServer::from_connection_private_data(
            &client.connection_private_data(),
        ) {
            Ok(server) => server,
            Err(error) if socket_permission_denied(&error) => return,
            Err(error) => panic!("create source clipboard channel: {error:#}"),
        };
        let history = OutboundClipboardHistory::new();
        let data = (0..180_000)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        history
            .record_file(
                42,
                0x9d,
                "image/png",
                "phone-note.png",
                data.clone(),
                Vec::new(),
            )
            .unwrap();
        let open = server.open_response().unwrap();
        server.start_socket_worker(history).unwrap();

        let received = client
            .fetch_file(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                &open,
                42,
                "phone-note.png",
                "image/png",
            )
            .unwrap();
        assert_eq!(received.file_name, "phone-note.png");
        assert_eq!(received.mime_type, "image/png");
        assert_eq!(received.data, data);
    }

    #[test]
    fn thumbnail_request_matches_recovered_android_wire_shape() {
        let request = ChannelMessage {
            message_type: MessageType::RequestThumbnailInfo as i32,
            body: Some(channel_message::Body::RequestThumbnailInfo(
                RequestThumbnailInfo { timestamp: 1 },
            )),
        };
        assert_eq!(
            request.encode_to_vec(),
            [0x08, 0x06, 0x42, 0x02, 0x08, 0x01]
        );
    }

    #[test]
    fn serves_thumbnail_and_full_text_for_a_published_clipboard() {
        let history = OutboundClipboardHistory::new();
        history.record_text(12, "abcdefghijklmnopqrstuvwxyz完整文本");

        let thumbnail_request = ChannelMessage {
            message_type: MessageType::RequestThumbnailInfo as i32,
            body: Some(channel_message::Body::RequestThumbnailInfo(
                RequestThumbnailInfo { timestamp: 0 },
            )),
        };
        let response = history
            .handle_channel_request(&thumbnail_request.encode_to_vec())
            .unwrap()
            .unwrap();
        let response = response_bytes(response);
        let response = ChannelMessage::decode(response.as_slice()).unwrap();
        let channel_message::Body::ResponseThumbnailInfo(response) = response.body.unwrap() else {
            panic!("expected thumbnail response");
        };
        assert_eq!(response.response_status, 0);
        assert_eq!(response.detail_data.len(), 1);
        assert_eq!(response.latest_sequence_id, 12);
        assert_eq!(response.detail_data[0].sequence_id, 12);
        assert_eq!(
            response.detail_data[0].thumbnail_data[0].mime_type,
            TEXT_MIME_CODE
        );
        assert!(!response.detail_data[0].thumbnail_data[0].is_complete_data);

        let text_request = ChannelMessage {
            message_type: MessageType::RequestTextContent as i32,
            body: Some(channel_message::Body::RequestTextContent(
                RequestTextContent {
                    sequence_id: 12,
                    item_id: 0,
                    mime_type: TEXT_MIME_CODE,
                },
            )),
        };
        let response = history
            .handle_channel_request(&text_request.encode_to_vec())
            .unwrap()
            .unwrap();
        let response = response_bytes(response);
        let response = ChannelMessage::decode(response.as_slice()).unwrap();
        let channel_message::Body::ResponseTextContent(response) = response.body.unwrap() else {
            panic!("expected text response");
        };
        assert_eq!(response.response_status, 0);
        assert_eq!(response.text_content, "abcdefghijklmnopqrstuvwxyz完整文本");

        let html_request = ChannelMessage {
            message_type: MessageType::RequestTextContent as i32,
            body: Some(channel_message::Body::RequestTextContent(
                RequestTextContent {
                    sequence_id: 12,
                    item_id: 0,
                    mime_type: HTML_MIME_CODE,
                },
            )),
        };
        let html_response = history
            .handle_channel_request(&html_request.encode_to_vec())
            .unwrap()
            .unwrap();
        let html_response =
            ChannelMessage::decode(response_bytes(html_response).as_slice()).unwrap();
        let channel_message::Body::ResponseTextContent(html_response) =
            html_response.body.unwrap()
        else {
            panic!("expected html text response");
        };
        assert_eq!(html_response.response_status, 0);
        assert_eq!(html_response.text_content, "abcdefghijklmnopqrstuvwxyz完整文本");

        let empty_thumbnail_request = ChannelMessage {
            message_type: MessageType::RequestThumbnailInfo as i32,
            body: Some(channel_message::Body::RequestThumbnailInfo(
                RequestThumbnailInfo {
                    timestamp: u64::MAX,
                },
            )),
        };
        let empty_response = history
            .handle_channel_request(&empty_thumbnail_request.encode_to_vec())
            .unwrap()
            .unwrap();
        let empty_response =
            ChannelMessage::decode(response_bytes(empty_response).as_slice()).unwrap();
        let channel_message::Body::ResponseThumbnailInfo(empty_response) =
            empty_response.body.unwrap()
        else {
            panic!("expected empty thumbnail response");
        };
        assert_eq!(empty_response.response_status, 1);
        assert_eq!(empty_response.latest_sequence_id, 12);
        assert!(empty_response.detail_data.is_empty());
    }

    #[test]
    fn client_fetches_phone_hosted_text_over_channel() {
        let client = UniversalClipboardChannelClient::new();
        let mut server = match UniversalClipboardChannelServer::from_connection_private_data(
            &client.connection_private_data(),
        ) {
            Ok(server) => server,
            Err(error) if socket_permission_denied(&error) => return,
            Err(error) => panic!("create source clipboard channel: {error:#}"),
        };
        let history = OutboundClipboardHistory::new();
        history.record_text(19, "remote-text-over-channel");
        let open = server.open_response().unwrap();
        server.start_socket_worker(history).unwrap();

        let fetched = client
            .fetch_text(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                &open,
                19,
                MimeCode::TextAndHtml,
            )
            .unwrap();
        assert_eq!(fetched, "remote-text-over-channel");
    }

    #[test]
    fn sequence_ids_increment_modulo_127() {
        let history = OutboundClipboardHistory {
            inner: Arc::new(Mutex::new(OutboundClipboardHistoryInner {
                next_sequence_id: 126,
                next_topic_sequence: 15,
                records: VecDeque::new(),
                prepared_commands: VecDeque::new(),
            })),
        };
        assert_eq!(history.next_sequences(), (126, 15));
        assert_eq!(history.next_sequences(), (0, 0));
    }

    #[test]
    fn file_metadata_matches_xiaomi_native_sdk_capture() {
        let packet = wrap_packet_file_metadata(23, "image/png", "tiny.png").unwrap();
        assert_eq!(
            hex::encode(packet),
            "0101ffff0000006d00020100000200000063000300000000000400000000000300010000000400000001010100020000004300000100000000000039000400000000000800000000000000170005000100000009696d6167652f706e67000500020000000874696e792e706e670005000300000000"
        );
    }

    #[test]
    fn outbound_history_enforces_total_byte_budget() {
        let history = OutboundClipboardHistory::new();
        let twenty_five_mb = vec![0x42u8; 25 * 1024 * 1024];
        history
            .record_file(1, 0x00, "application/octet-stream", "a.bin", twenty_five_mb.clone(), Vec::new())
            .unwrap();
        history
            .record_file(2, 0x00, "application/octet-stream", "b.bin", twenty_five_mb.clone(), Vec::new())
            .unwrap();
        // 50 MiB fits within the 64 MiB budget
        assert_eq!(history.lock_inner().records.len(), 2);

        // Adding another 25 MiB file exceeds 64 MiB and evicts sequence 1
        history
            .record_file(3, 0x00, "application/octet-stream", "c.bin", twenty_five_mb, Vec::new())
            .unwrap();
        let inner = history.lock_inner();
        assert_eq!(inner.records.len(), 2);
        assert!(inner.total_bytes() <= MAX_OUTBOUND_HISTORY_BYTES);
        assert_eq!(inner.records[0].sequence_id(), 2);
        assert_eq!(inner.records[1].sequence_id(), 3);
    }

