//! 已认证 WLAN 互传的附属数据连接。端口仅在这条逻辑通道有效，文件审批和完成确认仍走加密控制流。

use super::{manifest::Manifest, socket_confirmation_alive, verified_file::VerifiedFile};
use super::super::{
    channel_inbound::{build_stream_rcv_begin, build_stream_rcv_end},
    protocol::{encode_mishare_cancel_frame, MiShareFileSendRequest, TlvExpressFrame, TlvHandshake,
        wlan_express::{DataCipher, DATA_HEADER_LEN}}, FileTransferEngine,
};
use crate::continuity::channel_rpc::{wrap_packet_bytes, EncryptedChannelStream};
use anyhow::{ensure, Context, Result};
use std::{
    io::{ErrorKind, Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    path::PathBuf,
    time::{Duration, Instant},
};

pub(super) struct DataReceiver {
    listener: TcpListener,
    peer: IpAddr,
    cipher: DataCipher,
    socket: Option<TcpStream>,
    request: Option<MiShareFileSendRequest>,
}

impl DataReceiver {
    pub(super) fn offer(stream: &mut EncryptedChannelStream<'_>) -> Result<Self> {
        let (local, peer) = stream.connected_ips()?;
        ensure!(!local.is_unspecified() && !peer.is_unspecified(), "互传控制通道地址不可用");
        let listener = TcpListener::bind((local, 0))?;
        listener.set_nonblocking(true)?;
        let key: [u8;16] = rand::random();
        let cipher = DataCipher::new(&key)?;
        let offer = TlvExpressFrame::Handshake(TlvHandshake {
            port_or_channel: i32::from(listener.local_addr()?.port()),
            service_or_key: key.to_vec(), connection_count: 1, use_primary: 0, ..Default::default()
        }).encode();
        stream.send_control_packet(&wrap_packet_bytes(&offer)?)?;
        tracing::info!("WLAN Express 已协商单次接收端口");
        Ok(Self { listener, peer, cipher, socket: None, request: None })
    }

    /// 同条认证通道只接受首个任务。手机可能在收到同意后继续重发请求，
    /// 再次应答会重复启动文件流，甚至覆盖尚未消费的接收清单。
    pub(super) fn new_request(&mut self, request: &MiShareFileSendRequest) -> Result<bool> {
        if let Some(previous) = &self.request {
            ensure!(previous.job_id == request.job_id && previous.file_info == request.file_info,
                "互传通道已有不同的接收任务");
            return Ok(false);
        }
        self.request = Some(request.clone());
        Ok(true)
    }

    pub(super) fn receive(
        &mut self, stream: &mut EncryptedChannelStream<'_>, transfer: &FileTransferEngine,
        manifest: &mut Manifest, payload: &[u8],
    ) -> Result<()> {
        let TlvExpressFrame::StreamSnd(request) = TlvExpressFrame::decode_control(payload)? else {
            anyhow::bail!("互传流描述无效");
        };
        let stream_id = request.stream_id;
        ensure!(stream_id > 0, "互传流编号无效");
        let file = manifest.take_stream(&request.filename, request.content_length, &request.file_tag)?;
        let id = manifest.progress_id();
        let mut done = 0;
        let active = || transfer.is_inbound_enabled() && !transfer.is_cancelled(&id);
        ensure!(active() && socket_confirmation_alive(stream), "互传接收已取消");
        transfer.report_progress(&id, &file.name, 0, file.size, false);
        transfer.set_transfer_context(&id, "", "Wi-Fi", None);
        let result = (|| -> Result<PathBuf> {
            let mut writer = VerifiedFile::create(&transfer.download_dir(), &file.hash)?;
            stream.send_control_packet(&wrap_packet_bytes(&build_stream_rcv_begin(stream_id, 3))?)?;
            let mut last = Instant::now();
            let mut check = || -> Result<()> {
                ensure!(active() && socket_confirmation_alive(stream), "互传接收已取消");
                Ok(())
            };
            if self.socket.is_none() {
                self.socket = Some(self.accept(
                    &mut check,
                    transfer.rate_coordinator().as_deref(),
                )?);
            }
            let socket = self.socket.as_mut().context("互传数据连接尚未就绪")?;
            let mut last_recv_buf: Option<usize> = None;
            loop {
                let mut hdr = [0; DATA_HEADER_LEN];
                read_frame_bytes(socket, &mut hdr, &mut check)?;
                let size = DataCipher::payload_len(&hdr)?;
                let mut packet = vec![0; size];
                read_frame_bytes(socket, &mut packet, &mut check)?;
                let bytes = self.cipher.decode(&mut packet, stream_id, done)?;
                ensure!(done + bytes.len() as i64 <= file.size, "互传数据超过清单长度");
                if bytes.is_empty() {
                    ensure!(done == file.size, "互传数据过早结束");
                    break;
                }
                writer.write_all(bytes)?;
                done += bytes.len() as i64;
                if let Some(coord) = transfer.rate_coordinator() {
                    let (recv_buf, delay) = coord.recommended_tcp_recv_window_and_delay();
                    if last_recv_buf != Some(recv_buf) {
                        let _ = socket2::SockRef::from(&*socket).set_recv_buffer_size(recv_buf);
                        last_recv_buf = Some(recv_buf);
                    }
                    if !delay.is_zero() {
                        let wait_until = Instant::now() + delay;
                        while Instant::now() < wait_until {
                            check()?;
                            let slice = wait_until
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(5));
                            std::thread::sleep(slice);
                        }
                    }
                }
                if last.elapsed() >= Duration::from_millis(50) || done == file.size {
                    last = Instant::now();
                    transfer.report_progress(&id, &file.name, done, file.size, false);
                }
            }
            writer.flush()?;
            check()?;
            writer.commit(&file.name)
        })();
        let path = match result {
            Ok(path) => path,
            Err(error) => {
                tracing::warn!(%error, received = done, "WLAN Express 接收中止");
                let _ = stream.send_control_packet(&wrap_packet_bytes(&build_stream_rcv_end(stream_id, -1))?);
                if transfer.is_cancelled(&id) {
                    let cancel = encode_mishare_cancel_frame(&manifest.job_id);
                    let _ = stream.send_control_packet(&wrap_packet_bytes(&super::wrap_tlv_tag2_frame(&cancel))?);
                }
                let _ = stream.flush_packets(Duration::from_millis(300));
                transfer.report_failure(&id, &file.name, done, file.size, "互传数据接收或保存失败");
                return Err(error);
            }
        };
        transfer.set_transfer_context(&id, "", "Wi-Fi", Some(&path));
        if let Err(err) = stream.send_control_packet(&wrap_packet_bytes(&build_stream_rcv_end(stream_id, 1))?) {
            transfer.report_failure(&id, &file.name, done, file.size, "文件已保存，未能向发送方确认");
            return Err(err);
        }
        transfer.report_progress(&id, &file.name, done, file.size, true);
        let _ = super::super::postprocess_received_file(&path);
        #[cfg(not(test))]
        crate::host::notify::mishare_received(&file.name, None, path);
        tracing::info!(done, "WLAN Express 已保存并确认流");
        Ok(())
    }

    fn accept(
        &self,
        check: &mut impl FnMut() -> Result<()>,
        coordinator: Option<&interconnect_core::sdk::TransferRateCoordinator>,
    ) -> Result<TcpStream> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            check()?;
            ensure!(Instant::now() < deadline, "等待互传数据连接超时");
            match self.listener.accept() {
                Ok((socket, addr)) if addr.ip() == self.peer => {
                    socket.set_nonblocking(false)?;
                    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
                    if let Some(coord) = coordinator {
                        let (recv_buf, _) = coord.recommended_tcp_recv_window_and_delay();
                        let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(recv_buf);
                    }
                    return Ok(socket);
                }
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn read_frame_bytes(socket: &mut TcpStream, mut buf: &mut [u8], check: &mut impl FnMut() -> Result<()>) -> Result<()> {
    let mut last = Instant::now();
    while !buf.is_empty() {
        check()?;
        ensure!(last.elapsed() < Duration::from_secs(20), "等待互传数据帧超时");
        match socket.read(buf) {
            Ok(0) => anyhow::bail!("互传数据流提前关闭"),
            Ok(n) => { buf = &mut buf[n..]; last = Instant::now(); }
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
