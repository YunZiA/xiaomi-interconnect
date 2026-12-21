//! MessageConvert 编解码与流式拆帧。

use super::*;

/// 已解析的 MessageConvert 消息（type: u8，length: u32_le，protobuf）。
#[derive(Debug, Clone, PartialEq)]
pub enum MirrorCastMessage {
    Heartbeat,
    Handshake(ProtoHandshake),
    Mouse(ProtoMouse),
    Keyboard(ProtoKeyboard),
    ScreenConfigurationChanged(Box<ProtoScreenConfigurationChanged>),
    Command(ProtoCommand),
    ScreenAction(ProtoScreenAction),
    RequestAppScreen(ProtoRequestAppScreen),
    DeviceInfo(ProtoPhoneInfo),
    SimpleEvent(ProtoSimpleEvent),
    Finger(ProtoFinger),
    UpdateMirrorPort(ProtoMirrorPort),
    AudioChannel(ProtoAudioChannel),
    VolumeValue(ProtoVolumeValue),
    ShareOpenScreen(ProtoShareOpenScreen),
    CrossFileShare(ProtoCrossFileShare),
    RecentApps(ProtoRecentApps),
    ValueChanged(ProtoValueChanged),
    Trust(ProtoTrust),
    MirrorSettingStatus(ProtoMirrorSettingStatus),
    Raw { msg_type: u8, payload: Vec<u8> },
}

impl MirrorCastMessage {
    pub fn msg_type(&self) -> u8 {
        match self {
            Self::Heartbeat => msg_type::HEARTBEAT,
            Self::Handshake(_) => msg_type::HANDSHAKE,
            Self::Mouse(_) => msg_type::MOUSE,
            Self::Keyboard(_) => msg_type::KEYBOARD,
            Self::ScreenConfigurationChanged(_) => msg_type::SCREEN_CONFIGURATION_CHANGED,
            Self::Command(_) => msg_type::COMMAND,
            Self::ScreenAction(_) => msg_type::SCREEN_ACTION,
            Self::RequestAppScreen(_) => msg_type::REQUEST_APP_SCREEN,
            Self::DeviceInfo(_) => msg_type::DEVICE_INFO,
            Self::SimpleEvent(_) => msg_type::SIMPLE_EVENT,
            Self::Finger(_) => msg_type::FINGER,
            Self::UpdateMirrorPort(_) => msg_type::UPDATE_MIRROR_PORT,
            Self::AudioChannel(_) => msg_type::AUDIO_CHANNEL,
            Self::VolumeValue(_) => msg_type::VOLUME_VALUE,
            Self::ShareOpenScreen(_) => msg_type::SHARE_OPEN_SCREEN,
            Self::CrossFileShare(_) => msg_type::CROSS_FILE_SHARE,
            Self::RecentApps(_) => msg_type::RECENT_APPS,
            Self::ValueChanged(_) => msg_type::DEVICE_STATUS,
            Self::Trust(_) => msg_type::TRUST,
            Self::MirrorSettingStatus(_) => msg_type::MIRROR_SETTING_STATUS,
            Self::Raw { msg_type, .. } => *msg_type,
        }
    }

    /// 编码为 MessageConvert 线路格式（type: u8，length: u32_le，protobuf）。
    ///
    /// 对应 MessageConvert.encodeMsg（MessageConvert.java:681–683）：
    /// `ByteBuffer.allocate(size + 5).order(ByteOrder.LITTLE_ENDIAN).put(type).putInt(size).put(bytes)`
    pub fn encode(&self) -> Vec<u8> {
        let (ty, payload) = match self {
            Self::Heartbeat => (msg_type::HEARTBEAT, Vec::new()),
            Self::Handshake(m) => (msg_type::HANDSHAKE, m.encode_to_vec()),
            Self::Mouse(m) => (msg_type::MOUSE, m.encode_to_vec()),
            Self::Keyboard(m) => (msg_type::KEYBOARD, m.encode_to_vec()),
            Self::ScreenConfigurationChanged(m) => {
                (msg_type::SCREEN_CONFIGURATION_CHANGED, m.encode_to_vec())
            }
            Self::Command(m) => (msg_type::COMMAND, m.encode_to_vec()),
            Self::ScreenAction(m) => (msg_type::SCREEN_ACTION, m.encode_to_vec()),
            Self::RequestAppScreen(m) => (msg_type::REQUEST_APP_SCREEN, m.encode_to_vec()),
            Self::DeviceInfo(m) => (msg_type::DEVICE_INFO, m.encode_to_vec()),
            Self::SimpleEvent(m) => (msg_type::SIMPLE_EVENT, m.encode_to_vec()),
            Self::Finger(m) => (msg_type::FINGER, m.encode_to_vec()),
            Self::UpdateMirrorPort(m) => (msg_type::UPDATE_MIRROR_PORT, m.encode_to_vec()),
            Self::AudioChannel(m) => (msg_type::AUDIO_CHANNEL, m.encode_to_vec()),
            Self::VolumeValue(m) => (msg_type::VOLUME_VALUE, m.encode_to_vec()),
            Self::ShareOpenScreen(m) => (msg_type::SHARE_OPEN_SCREEN, m.encode_to_vec()),
            Self::CrossFileShare(m) => (msg_type::CROSS_FILE_SHARE, m.encode_to_vec()),
            Self::RecentApps(m) => (msg_type::RECENT_APPS, m.encode_to_vec()),
            Self::ValueChanged(m) => (msg_type::DEVICE_STATUS, m.encode_to_vec()),
            Self::Trust(m) => (msg_type::TRUST, m.encode_to_vec()),
            Self::MirrorSettingStatus(m) => (msg_type::MIRROR_SETTING_STATUS, m.encode_to_vec()),
            Self::Raw { msg_type, payload } => (*msg_type, payload.clone()),
        };

        let len = payload.len() as u32;
        let mut out = Vec::with_capacity(MESSAGE_CONVERT_HEADER_LEN + payload.len());
        out.push(ty);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// 解码完整的单个 MessageConvert 帧。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let (msg, consumed) = Self::decode_prefix(bytes)?;
        if consumed != bytes.len() {
            debug!(
                consumed,
                total = bytes.len(),
                "MirrorCastMessage::decode had trailing bytes"
            );
        }
        Ok(msg)
    }

    /// 解码输入中的首帧，返回消息及实际消费字节数。
    pub fn decode_prefix(bytes: &[u8]) -> Result<(Self, usize)> {
        if bytes.len() < MESSAGE_CONVERT_HEADER_LEN {
            bail!(
                "MessageConvert frame too short: {} < {}",
                bytes.len(),
                MESSAGE_CONVERT_HEADER_LEN
            );
        }
        let ty = bytes[0];
        let len_u32 = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        let len = len_u32 as usize;
        if len > MAX_MESSAGE_CONVERT_PAYLOAD_LEN {
            bail!("MessageConvert frame length {len} exceeds maximum limit");
        }
        let total = MESSAGE_CONVERT_HEADER_LEN + len;
        if bytes.len() < total {
            bail!(
                "MessageConvert frame truncated: have {} bytes, need {}",
                bytes.len(),
                total
            );
        }
        let body = &bytes[MESSAGE_CONVERT_HEADER_LEN..total];
        let parsed = Self::decode_body(ty, body)?;
        Ok((parsed, total))
    }

    /// 解码缓冲区内的所有连续 MessageConvert 帧。
    pub fn decode_all(mut bytes: &[u8]) -> Result<Vec<Self>> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let (msg, consumed) = Self::decode_prefix(bytes)?;
            out.push(msg);
            bytes = &bytes[consumed..];
        }
        Ok(out)
    }

    pub fn decode_body(ty: u8, body: &[u8]) -> Result<Self> {
        match ty {
            msg_type::HEARTBEAT => Ok(Self::Heartbeat),
            msg_type::REQUEST_APP_SCREEN => Ok(Self::RequestAppScreen(ProtoRequestAppScreen::decode(body)?)),
            msg_type::HANDSHAKE => Ok(Self::Handshake(
                ProtoHandshake::decode(body).context("invalid ProtoHandshake")?,
            )),
            msg_type::MOUSE => Ok(Self::Mouse(
                ProtoMouse::decode(body).context("invalid ProtoMouse")?,
            )),
            msg_type::KEYBOARD => Ok(Self::Keyboard(
                ProtoKeyboard::decode(body).context("invalid ProtoKeyboard")?,
            )),
            msg_type::SCREEN_CONFIGURATION_CHANGED => {
                Ok(Self::ScreenConfigurationChanged(Box::new(
                    ProtoScreenConfigurationChanged::decode(body)
                        .context("invalid ProtoScreenConfigurationChanged")?,
                )))
            }
            msg_type::COMMAND => Ok(Self::Command(
                ProtoCommand::decode(body).context("invalid ProtoCommand")?,
            )),
            msg_type::SCREEN_ACTION => Ok(Self::ScreenAction(
                ProtoScreenAction::decode(body).context("invalid ProtoScreenAction")?,
            )),
            msg_type::DEVICE_INFO => Ok(Self::DeviceInfo(
                ProtoPhoneInfo::decode(body).context("invalid ProtoPhoneInfo")?,
            )),
            msg_type::SIMPLE_EVENT => Ok(Self::SimpleEvent(
                ProtoSimpleEvent::decode(body).context("invalid ProtoSimpleEvent")?,
            )),
            msg_type::FINGER => Ok(Self::Finger(
                ProtoFinger::decode(body).context("invalid ProtoFinger")?,
            )),
            msg_type::UPDATE_MIRROR_PORT => Ok(Self::UpdateMirrorPort(
                ProtoMirrorPort::decode(body).context("invalid ProtoMirrorPort")?,
            )),
            msg_type::AUDIO_CHANNEL => Ok(Self::AudioChannel(
                ProtoAudioChannel::decode(body).context("invalid ProtoAudioChannel")?,
            )),
            msg_type::VOLUME_VALUE => Ok(Self::VolumeValue(
                ProtoVolumeValue::decode(body).context("invalid ProtoVolumeValue")?,
            )),
            msg_type::SHARE_OPEN_SCREEN => Ok(Self::ShareOpenScreen(
                ProtoShareOpenScreen::decode(body).context("invalid ProtoShareOpenScreen")?,
            )),
            msg_type::CROSS_FILE_SHARE => Ok(Self::CrossFileShare(
                ProtoCrossFileShare::decode(body).context("invalid ProtoCrossFileShare")?,
            )),
            msg_type::RECENT_APPS => Ok(Self::RecentApps(
                ProtoRecentApps::decode(body).context("invalid ProtoRecentApps")?,
            )),
            msg_type::DEVICE_STATUS => Ok(Self::ValueChanged(
                ProtoValueChanged::decode(body).context("invalid ProtoValueChanged")?,
            )),
            msg_type::TRUST => Ok(Self::Trust(
                ProtoTrust::decode(body).context("invalid ProtoTrust")?,
            )),
            msg_type::MIRROR_SETTING_STATUS => Ok(Self::MirrorSettingStatus(
                ProtoMirrorSettingStatus::decode(body)
                    .context("invalid ProtoMirrorSettingStatus")?,
            )),
            other => Ok(Self::Raw {
                msg_type: other,
                payload: body.to_vec(),
            }),
        }
    }
}

/// TCP 65502 或分块通道的流式拆帧器，参考 MessageCodec.java。
#[derive(Default)]
pub struct MirrorMessageDeframer {
    buf: Vec<u8>,
}

impl MirrorMessageDeframer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn push_bytes(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_message(&mut self) -> Result<Option<MirrorCastMessage>> {
        if self.buf.len() < MESSAGE_CONVERT_HEADER_LEN {
            return Ok(None);
        }
        let len = u32::from_le_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > MAX_MESSAGE_CONVERT_PAYLOAD_LEN {
            self.buf.clear();
            bail!("MirrorMessageDeframer: payload length {len} exceeds limit");
        }
        let total = MESSAGE_CONVERT_HEADER_LEN + len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let frame_bytes: Vec<u8> = self.buf.drain(..total).collect();
        let (msg, _) = MirrorCastMessage::decode_prefix(&frame_bytes)?;
        Ok(Some(msg))
    }
}
