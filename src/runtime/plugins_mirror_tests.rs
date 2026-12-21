#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    use crate::runtime::plugins::PluginHost;
    use crate::services::mirror::rtsp_sink::{RtspPhase, RtspStreamDeframer, RtspStreamFrame};
    use crate::services::mirror::session::CastSessionState;
    use crate::services::mirror::signaling::{
        cmd_type, verify_step, ClientDeviceInfoData, CmdData, DisplayPreparedData,
        LyraTransMessage, VerifyCodeData,
    };

    #[test]
    fn end_to_end_plugin_host_miplay_signaling_triggers_wfd_rtsp_and_mpeg_ts_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // 启动模拟手机端 `WifiDisplaySource` RTSP + RTP/MPEG-TS 服务端
        let phone_rtsp_server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut deframer = RtspStreamDeframer::new();
            let mut buf = [0u8; 4096];

            // M1：发送 OPTIONS * RTSP/1.0
            sock.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n")
                .unwrap();

            // 等待接收端发送 M2 OPTIONS
            let mut m2_done = false;
            while !m2_done {
                let n = sock.read(&mut buf).unwrap();
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    if m.method() == Some("OPTIONS") {
                        let cseq = m.cseq().unwrap();
                        let resp = format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER\r\n\r\n"
                        );
                        sock.write_all(resp.as_bytes()).unwrap();
                        m2_done = true;
                    }
                }
            }

            // M3：查询接收端能力
            let m3_body = "wfd_video_formats\r\nwfd_audio_codecs\r\nwfd_video_enctype\r\nwfd_client_rtp_ports\r\n";
            let m3 = format!(
                "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                m3_body.len(),
                m3_body
            );
            sock.write_all(m3.as_bytes()).unwrap();

            // M4 + M5：下发协商参数并触发 SETUP
            let m4_body = "wfd_video_enctype: 0\r\nwfd_video_bitrate: 10000000\r\n";
            let m4 = format!(
                "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 3\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                m4_body.len(),
                m4_body
            );
            sock.write_all(m4.as_bytes()).unwrap();

            let m5_body = "wfd_trigger_method: SETUP\r\n";
            let m5 = format!(
                "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 4\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                m5_body.len(),
                m5_body
            );
            sock.write_all(m5.as_bytes()).unwrap();

            // 处理 M6 SETUP 与 M7 PLAY 请求
            let mut playing = false;
            while !playing {
                let n = sock.read(&mut buf).unwrap();
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    match m.method() {
                        Some("SETUP") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 778899;timeout=30\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n"
                            );
                            sock.write_all(resp.as_bytes()).unwrap();
                        }
                        Some("PLAY") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 778899\r\n\r\n"
                            );
                            sock.write_all(resp.as_bytes()).unwrap();
                            playing = true;
                        }
                        _ => {}
                    }
                }
            }

            // 发送包含 H.264 IDR PES TS 分组的交错 RTP 数据包
            let pes = [
                0x00, 0x00, 0x01, 0xE0, // video stream_id
                0x00, 0x11, // pes_packet_length = 17
                0x80, 0x80, 0x05, 0x21, 0x00, 0x05, 0xBF, 0x21, // PTS = 90000
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xFF, // IDR NALU
            ];
            let mut ts = [0xFFu8; 188];
            ts[0] = 0x47;
            ts[1] = 0x41; // PUSI=1, PID=0x0101
            ts[2] = 0x01;
            ts[3] = 0x30; // adaptation + payload
            let stuff = 184 - pes.len();
            ts[4] = (stuff - 1) as u8;
            ts[5] = 0x00;
            ts[188 - pes.len()..].copy_from_slice(&pes);

            let mut rtp = vec![0x80, 33, 0x00, 0x01, 0, 1, 0x5F, 0x90, 9, 8, 7, 6];
            rtp.extend_from_slice(&ts);

            let mut interleaved = vec![b'$', 0];
            interleaved.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
            interleaved.extend_from_slice(&rtp);
            sock.write_all(&interleaved).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });

        // 创建 PluginHost 并驱动 `com.milink.service:miplayService` 信令通道
        let host = PluginHost::new("442F39E7");
        let miplay_id = i32::from(host.miplay_signaling.local_miplay_id());

        // 1. 手机端发送 ClientDeviceInfo（type = 1）
        let info_pkt = LyraTransMessage::ClientDeviceInfo(ClientDeviceInfoData {
            device_id: miplay_id,
            device_name: "Xiaomi 17 Pro".to_string(),
            device_type: 20,
            discovery_type: 260,
            conn_type: 1,
            play_type: 1,
            is_resume_mirror: false,
            host_package_name: "com.milink.service".to_string(),
            host_version_name: "5.0.0.14".to_string(),
            conn_medium_type: 128,
        })
        .encode()
        .unwrap();

        let replies = host.dispatch("com.milink.service:miplayService", "PHONE1", &info_pkt);
        assert_eq!(replies.len(), 2);
        assert!(matches!(
            LyraTransMessage::decode(&replies[0]).unwrap(),
            LyraTransMessage::VerifyCode(VerifyCodeData {
                verify_step: verify_step::CONFIRM_SUCCESS,
                ..
            })
        ));
        assert!(matches!(
            LyraTransMessage::decode(&replies[1]).unwrap(),
            LyraTransMessage::ServerRequestDisplay(_)
        ));

        // 2. 手机端发送携带 RTSP 服务端口的 ClientDisplayReady（type = 3）
        let ready_pkt = LyraTransMessage::ClientDisplayReady(DisplayPreparedData {
            device_id: miplay_id,
            ip_address: addr.ip().to_string(),
            display_port: addr.port(),
            encrypt_key: None,
        })
        .encode()
        .unwrap();

        let replies2 = host.dispatch("com.milink.service:miplayService", "PHONE1", &ready_pkt);
        assert_eq!(replies2.len(), 1);

        // 3. 手机端发送 CmdData（type = 6, cmd = 10001 CONFIGURATION_CHANGED）
        let rot_pkt = LyraTransMessage::Cmd(CmdData {
            device_id: miplay_id,
            cmd: cmd_type::CONFIGURATION_CHANGED,
            extra_data: "0.4500".to_string(),
        })
        .encode()
        .unwrap();
        let _ = host.dispatch("com.milink.service:miplayService", "PHONE1", &rot_pkt);

        // 等待 RTSP 进入 Playing 状态并收到视频帧
        let sink = host.cast.miplay_sink().unwrap();
        let start = std::time::Instant::now();
        while sink.stats().video_frames == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }

        let stats = sink.stats();
        assert_eq!(stats.rtsp_phase, Some(RtspPhase::Playing));
        assert_eq!(stats.video_frames, 1);
        assert_eq!(stats.keyframes, 1);
        assert_eq!(stats.screen_aspect_ratio, Some(0.45));
        assert_eq!(host.cast.current_state(), CastSessionState::Streaming);

        host.cast.stop();
        phone_rtsp_server.join().unwrap();
    }

    #[test]
    fn end_to_end_mirror_cast_channel_signaling_and_reverse_control() {
        use crate::services::mirror::protocol::{
            command_type, msg_type, screen_config, MirrorCastMessage, ProtoHandshake,
            ProtoScreenConfigurationChanged,
        };
        use crate::services::mirror::touch_injector::{MotionAction, TouchInjector};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let phone_rtsp_server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut deframer = RtspStreamDeframer::new();
            let mut buf = [0u8; 4096];

            sock.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n")
                .unwrap();

            let mut m2_done = false;
            while !m2_done {
                let n = sock.read(&mut buf).unwrap();
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    if m.method() == Some("OPTIONS") {
                        let cseq = m.cseq().unwrap();
                        let resp = format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER\r\n\r\n"
                        );
                        sock.write_all(resp.as_bytes()).unwrap();
                        m2_done = true;
                    }
                }
            }

            let m3_body = "wfd_video_formats\r\nwfd_audio_codecs\r\nxiaomi_Screen_Width\r\nxiaomi_Screen_Height\r\nwfd_client_rtp_ports\r\n";
            let m3 = format!(
                "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                m3_body.len(),
                m3_body
            );
            sock.write_all(m3.as_bytes()).unwrap();

            let m4_body = "xiaomi_codec_type: 0\r\nxiaomi_Screen_Width: 1080\r\nxiaomi_Screen_Height: 2400\r\nwfd_trigger_method: SETUP\r\n";
            let m4 = format!(
                "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 3\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                m4_body.len(),
                m4_body
            );
            sock.write_all(m4.as_bytes()).unwrap();

            let mut playing = false;
            while !playing {
                let n = sock.read(&mut buf).unwrap();
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    match m.method() {
                        Some("SETUP") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 112233;timeout=30\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n"
                            );
                            sock.write_all(resp.as_bytes()).unwrap();
                        }
                        Some("PLAY") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 112233\r\n\r\n"
                            );
                            sock.write_all(resp.as_bytes()).unwrap();
                            playing = true;
                        }
                        _ => {}
                    }
                }
            }

            let pes = [
                0x00, 0x00, 0x01, 0xE0, 0x00, 0x11, 0x80, 0x80, 0x05, 0x21, 0x00, 0x05, 0xBF, 0x21,
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xFF,
            ];
            let mut ts = [0xFFu8; 188];
            ts[0] = 0x47;
            ts[1] = 0x41;
            ts[2] = 0x01;
            ts[3] = 0x30;
            let stuff = 184 - pes.len();
            ts[4] = (stuff - 1) as u8;
            ts[5] = 0x00;
            ts[188 - pes.len()..].copy_from_slice(&pes);

            let mut rtp = vec![0x80, 33, 0x00, 0x01, 0, 1, 0x5F, 0x90, 9, 8, 7, 6];
            rtp.extend_from_slice(&ts);

            let mut interleaved = vec![b'$', 0];
            interleaved.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
            interleaved.extend_from_slice(&rtp);
            sock.write_all(&interleaved).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });

        let host = PluginHost::new("442F39E7");
        host.mirror_cast
            .set_peer_ip("PHONE_CAST_1", addr.ip().to_string());

        // 1. 手机端通过 com.xiaomi.mirror:cast 发送 HandshakeMessage（type = 1）
        let phone_hs = MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(
            "PHONE_CAST_1",
            "Xiaomi 15 Pro",
        ))
        .encode();
        let hs_replies = host.dispatch("com.xiaomi.mirror:cast", "PHONE_CAST_1", &phone_hs);
        assert_eq!(hs_replies.len(), 3);
        assert_eq!(hs_replies[0][0], msg_type::TRUST);
        assert_eq!(hs_replies[1][0], msg_type::HANDSHAKE);
        assert_eq!(hs_replies[2][0], msg_type::SCREEN_ACTION);

        // 2. 手机端发送 ScreenConfigurationChanged（ON_CREATE, port = addr.port()）
        let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
            ProtoScreenConfigurationChanged {
                session_id: 77,
                screen_id: 0,
                configuration: screen_config::ON_CREATE,
                ack: true,
                port: u32::from(addr.port()),
                width: 1080,
                height: 2400,
                support: true,
                full_screen: false,
                on_create_from: 0,
                app_id: String::new(),
                support_max: 3,
                phone_screen_type: 0,
                is_landscape: false,
                app_name: String::new(),
                app_icon: Vec::new(),
                screenshot: Vec::new(),
                rounded_corner_radius: None,
                volume_value: 10,
                is_support_change_volume: true,
                is_flip_fold: false,
                real_width: 1080,
                real_height: 2400,
                window_type: 0,
                public_key_encrypted: Vec::new(),
                is_support_sub_screen_with_lock: true,
                screen_on_hide_reason: 0,
            },
        ))
        .encode();
        let _ = host.dispatch("com.xiaomi.mirror:cast", "PHONE_CAST_1", &on_create);
        let auth = crate::services::mirror::protocol::ProtoSimpleEvent {
            session_id: 77,
            event: 23,
            value: Some(
                crate::services::mirror::protocol::proto_simple_event::Value::VStr(
                    r#"{"authKey":"fixture-auth"}"#.into(),
                ),
            ),
        };
        host.dispatch(
            "com.xiaomi.mirror:cast",
            "PHONE_CAST_1",
            &MirrorCastMessage::SimpleEvent(auth).encode(),
        );

        // 3. 通过 com.xiaomi.mirror:cast 入队反向触控与导航指令
        let injector = TouchInjector::with_screen(77, 0, 540.0, 1200.0, 1080, 2400);
        let finger = injector.build_proto_finger(MotionAction::Down, 270.0, 600.0, 0);
        let home_cmd = injector.build_proto_command(command_type::HOME, true);
        host.mirror_cast.queue_message(&finger);
        host.mirror_cast.queue_message(&home_cmd);
        let outbound = host.mirror_cast.drain_outbound();
        assert_eq!(outbound.len(), 2);
        assert_eq!(outbound[0][0], msg_type::FINGER);
        assert_eq!(outbound[1][0], msg_type::COMMAND);

        let sink = host.cast.miplay_sink().unwrap();
        let start = std::time::Instant::now();
        while sink.stats().video_frames == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }

        let stats = sink.stats();
        assert_eq!(stats.rtsp_phase, Some(RtspPhase::Playing));
        assert_eq!(stats.video_frames, 1);
        assert_eq!(stats.screen_aspect_ratio, Some(0.45));
        assert_eq!(host.cast.current_state(), CastSessionState::Streaming);

        host.cast.stop();
        phone_rtsp_server.join().unwrap();
    }

    fn spawn_mock_phone_rtsp(
        listener: TcpListener,
        release: Option<std::sync::mpsc::Receiver<()>>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut deframer = RtspStreamDeframer::new();
            let mut buf = [0u8; 4096];
            sock.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nRequire: org.wfa.wfd1.0\r\n\r\n")
                .unwrap();
            let mut m2_done = false;
            while !m2_done {
                let n = sock.read(&mut buf).unwrap();
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    if m.method() == Some("OPTIONS") {
                        let cseq = m.cseq().unwrap();
                        let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER\r\n\r\n"
                            );
                        sock.write_all(resp.as_bytes()).unwrap();
                        m2_done = true;
                    }
                }
            }
            let m5_body = "wfd_trigger_method: SETUP\r\n";
            let m5 = format!(
                    "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: 2\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                    m5_body.len(),
                    m5_body
                );
            sock.write_all(m5.as_bytes()).unwrap();

            let mut playing = false;
            while !playing {
                let n = sock.read(&mut buf).unwrap();
                deframer.push_bytes(&buf[..n]);
                while let Some(RtspStreamFrame::Message(m)) = deframer.next_frame().unwrap() {
                    match m.method() {
                        Some("SETUP") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 889900;timeout=30\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n"
                                );
                            sock.write_all(resp.as_bytes()).unwrap();
                        }
                        Some("PLAY") => {
                            let cseq = m.cseq().unwrap();
                            let resp = format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 889900\r\n\r\n"
                            );
                            sock.write_all(resp.as_bytes()).unwrap();
                            playing = true;
                        }
                        _ => {}
                    }
                }
            }

            let pes = [
                0x00, 0x00, 0x01, 0xE0, 0x00, 0x11, 0x80, 0x80, 0x05, 0x21, 0x00, 0x05, 0xBF, 0x21,
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xFF,
            ];
            let mut ts = [0xFFu8; 188];
            ts[0] = 0x47;
            ts[1] = 0x41;
            ts[2] = 0x01;
            ts[3] = 0x30;
            let stuff = 184 - pes.len();
            ts[4] = (stuff - 1) as u8;
            ts[5] = 0x00;
            ts[188 - pes.len()..].copy_from_slice(&pes);

            let mut rtp = vec![0x80, 33, 0x00, 0x01, 0, 1, 0x5F, 0x90, 1, 2, 3, 4];
            rtp.extend_from_slice(&ts);

            let mut interleaved = vec![b'$', 0];
            interleaved.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
            interleaved.extend_from_slice(&rtp);
            sock.write_all(&interleaved).unwrap();
            if let Some(release) = release {
                let _ = release.recv_timeout(Duration::from_secs(5));
            } else {
                std::thread::sleep(Duration::from_millis(250));
            }
        })
    }

    #[test]
    fn phone_app_relay_alone_and_beside_mirror_uses_independent_rtsp() {
        use crate::services::mirror::protocol::*;
        for with_main in [false, true] {
            let host = PluginHost::new("FIXTURE_HOST");
            let peer = "FIXTURE_PHONE";
            host.mirror_cast.set_peer_ip(peer, "127.0.0.1");
            let sink = host.cast.miplay_sink().unwrap();
            let mut servers = Vec::new();
            let mut endpoints = Vec::new();
            let send = |msg: MirrorCastMessage| host.dispatch("cast", peer, &msg.encode());
            for screen_id in (if with_main { 0 } else { 1 })..=2u32 {
                let session_id = 100 + u64::from(screen_id);
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let (release, rx) = std::sync::mpsc::channel();
                servers.push((release, spawn_mock_phone_rtsp(listener, Some(rx))));
                if screen_id != 0 {
                    let event = MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                        event: 16,
                        session_id: session_id + 200,
                        value: Some(proto_simple_event::Value::VUint32(1)),
                    });
                    let replies = send(event.clone());
                    assert!(
                        matches!(MirrorCastMessage::decode(replies.last().unwrap()).unwrap(),
                        MirrorCastMessage::ScreenAction(a) if a.action==screen_action::OPEN_MIRROR_SCREEN && a.open_mirror_screen_from==create_screen_reason::SEND_APP)
                    );
                    assert_eq!(send(event).len(), 1);
                }
                let create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged {
                        session_id,
                        screen_id,
                        port: addr.port().into(),
                        configuration: screen_config::ON_CREATE,
                        on_create_from: if screen_id == 0 {
                            0
                        } else {
                            create_screen_reason::SEND_APP
                        },
                        ..Default::default()
                    },
                ));
                send(create.clone());
                send(create);
                send(MirrorCastMessage::SimpleEvent(ProtoSimpleEvent {
                    event: 23,
                    session_id,
                    value: Some(proto_simple_event::Value::VStr(
                        serde_json::json!({"authKey":format!("fixture-{screen_id}")}).to_string(),
                    )),
                }));
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while sink
                    .stats_for(&addr.to_string())
                    .is_none_or(|s| s.video_frames == 0)
                {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "等待屏幕 {screen_id} 播放超时"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                endpoints.push(addr.to_string());
                for target in &endpoints {
                    assert_eq!(
                        host.cast.current_state_for(target),
                        CastSessionState::Streaming
                    );
                }
            }
            send(MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                ProtoScreenConfigurationChanged {
                    session_id: 101,
                    screen_id: 1,
                    configuration: screen_config::ON_HIDE,
                    ..Default::default()
                },
            )));
            assert!(host.mirror_cast.screen_config(peer, 1).is_none());
            assert_eq!(
                host.cast.current_state_for(endpoints.last().unwrap()),
                CastSessionState::Streaming
            );
            if with_main {
                assert_eq!(
                    host.cast.current_state_for(&endpoints[0]),
                    CastSessionState::Streaming
                );
            }
            host.cast.stop();
            for (release, server) in servers {
                let _ = release.send(());
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn multi_device_concurrent_mirror_sessions_and_isolated_reverse_control() {
        use crate::services::mirror::protocol::{
            command_type, msg_type, screen_config, MirrorCastMessage, ProtoHandshake,
            ProtoScreenConfigurationChanged,
        };
        use crate::services::mirror::touch_injector::{MotionAction, TouchInjector};

        let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_b = listener_b.local_addr().unwrap();

        let server_a = spawn_mock_phone_rtsp(listener_a, None);
        let server_b = spawn_mock_phone_rtsp(listener_b, None);

        let host = PluginHost::new("TEST_HOST_01");
        host.mirror_cast.set_peer_ip("TEST_PHONE_A", "127.0.0.1");
        host.mirror_cast.set_peer_ip("TEST_PHONE_B", "127.0.0.1");

        for (peer_id, name, port, w, h) in [
            ("TEST_PHONE_A", "Xiaomi 15", addr_a.port(), 1080, 2400),
            ("TEST_PHONE_B", "Xiaomi Pad 7", addr_b.port(), 1600, 2560),
        ] {
            let hs = MirrorCastMessage::Handshake(ProtoHandshake::default_pc_sink(peer_id, name))
                .encode();
            let _ = host.dispatch("com.xiaomi.mirror:cast", peer_id, &hs);
            let on_create = MirrorCastMessage::ScreenConfigurationChanged(Box::new(
                ProtoScreenConfigurationChanged {
                    session_id: 100,
                    screen_id: 0,
                    configuration: screen_config::ON_CREATE,
                    ack: true,
                    port: u32::from(port),
                    width: w,
                    height: h,
                    support: true,
                    full_screen: false,
                    on_create_from: 0,
                    app_id: String::new(),
                    support_max: 3,
                    phone_screen_type: 0,
                    is_landscape: false,
                    app_name: String::new(),
                    app_icon: Vec::new(),
                    screenshot: Vec::new(),
                    rounded_corner_radius: None,
                    volume_value: 10,
                    is_support_change_volume: true,
                    is_flip_fold: false,
                    real_width: w,
                    real_height: h,
                    window_type: 0,
                    public_key_encrypted: Vec::new(),
                    is_support_sub_screen_with_lock: true,
                    screen_on_hide_reason: 0,
                },
            ))
            .encode();
            let _ = host.dispatch("com.xiaomi.mirror:cast", peer_id, &on_create);
            let auth = crate::services::mirror::protocol::ProtoSimpleEvent {
                session_id: 100,
                event: 23,
                value: Some(
                    crate::services::mirror::protocol::proto_simple_event::Value::VStr(
                        r#"{"authKey":"fixture-auth"}"#.into(),
                    ),
                ),
            };
            host.dispatch(
                "com.xiaomi.mirror:cast",
                peer_id,
                &MirrorCastMessage::SimpleEvent(auth).encode(),
            );
        }

        let sink = host.cast.miplay_sink().unwrap();
        let start = std::time::Instant::now();
        while (sink.stats_for("TEST_PHONE_A").map_or(0, |s| s.video_frames) == 0
            || sink.stats_for("TEST_PHONE_B").map_or(0, |s| s.video_frames) == 0)
            && start.elapsed() < Duration::from_secs(2)
        {
            std::thread::sleep(Duration::from_millis(20));
        }

        // 验证两台设备同时处于活跃推流状态，且各自接收到了 IDR 视频帧
        assert!(host.cast.is_device_active("TEST_PHONE_A"));
        assert!(host.cast.is_device_active("TEST_PHONE_B"));
        assert_eq!(sink.stats_for("TEST_PHONE_A").unwrap().video_frames, 1);
        assert_eq!(sink.stats_for("TEST_PHONE_B").unwrap().video_frames, 1);

        // 验证反向控制队列按设备隔离，不会串流
        let injector = TouchInjector::with_screen(100, 0, 540.0, 1200.0, 1080, 2400);
        let finger_a = injector.build_proto_finger(MotionAction::Down, 100.0, 200.0, 0);
        let cmd_b = injector.build_proto_command(command_type::BACK, true);
        host.mirror_cast
            .queue_message_for("TEST_PHONE_A", &finger_a);
        host.mirror_cast.queue_message_for("TEST_PHONE_B", &cmd_b);

        let out_a = host.mirror_cast.drain_outbound_for("TEST_PHONE_A");
        let out_b = host.mirror_cast.drain_outbound_for("TEST_PHONE_B");
        assert_eq!(out_a.len(), 1);
        assert_eq!(out_a[0][0], msg_type::FINGER);
        assert_eq!(out_b.len(), 1);
        assert_eq!(out_b[0][0], msg_type::COMMAND);

        // 停止设备 A 后，设备 B 仍保持活跃推流状态
        host.cast.stop_device("TEST_PHONE_A");
        assert!(!host.cast.is_device_active("TEST_PHONE_A"));
        assert!(host.cast.is_device_active("TEST_PHONE_B"));
        assert!(host.cast.is_active());

        // 停止设备 B 后，全局投屏状态变为 Terminated
        host.cast.stop_device("TEST_PHONE_B");
        assert!(!host.cast.is_device_active("TEST_PHONE_B"));
        assert_eq!(host.cast.current_state(), CastSessionState::Terminated);

        server_a.join().unwrap();
        server_b.join().unwrap();
    }
}
