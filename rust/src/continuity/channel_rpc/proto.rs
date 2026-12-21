#![allow(unused_imports)]
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub(crate) enum MessageType {
    RequestTextContent = 0,
    RequestFileInfo = 1,
    ResponseTextContent = 2,
    ResponseFileInfo = 3,
    RequestFileContent = 4,
    ResponseFileContent = 5,
    RequestThumbnailInfo = 6,
    ResponseThumbnailInfo = 7,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct ChannelMessage {
    #[prost(enumeration = "MessageType", tag = "1")]
    pub(crate) message_type: i32,
    #[prost(oneof = "channel_message::Body", tags = "2, 3, 4, 5, 6, 7, 8, 9")]
    pub(crate) body: Option<channel_message::Body>,
}

pub(crate) mod channel_message {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "2")]
        RequestTextContent(RequestTextContent),
        #[prost(message, tag = "3")]
        RequestFileInfo(RequestFileInfo),
        #[prost(message, tag = "4")]
        ResponseTextContent(ResponseTextContent),
        #[prost(message, tag = "5")]
        ResponseFileInfo(ResponseFileInfo),
        #[prost(message, tag = "6")]
        RequestFileContent(RequestFileContent),
        #[prost(message, tag = "7")]
        ResponseFileContent(ResponseFileContent),
        #[prost(message, tag = "8")]
        RequestThumbnailInfo(RequestThumbnailInfo),
        #[prost(message, tag = "9")]
        ResponseThumbnailInfo(ResponseThumbnailInfo),
    }
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct RequestTextContent {
    #[prost(int32, tag = "1")]
    pub(crate) sequence_id: i32,
    #[prost(int32, tag = "2")]
    pub(crate) item_id: i32,
    #[prost(int32, tag = "3")]
    pub(crate) mime_type: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct ResponseTextContent {
    #[prost(int32, tag = "1")]
    pub(crate) sequence_id: i32,
    #[prost(int32, tag = "2")]
    pub(crate) item_id: i32,
    #[prost(int32, tag = "3")]
    pub(crate) mime_type: i32,
    #[prost(int32, tag = "4")]
    pub(crate) response_status: i32,
    #[prost(string, tag = "5")]
    pub(crate) text_content: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct RequestFileInfo {
    #[prost(int32, tag = "1")]
    pub(crate) sequence_id: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct ResponseFileInfo {
    #[prost(int32, tag = "1")]
    pub(crate) sequence_id: i32,
    #[prost(int32, tag = "2")]
    pub(crate) response_status: i32,
    #[prost(map = "int32, message", tag = "3")]
    pub(crate) file_info_map: HashMap<i32, FileInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct FileInfo {
    #[prost(string, tag = "1")]
    pub(crate) file_names: String,
    #[prost(uint64, tag = "2")]
    pub(crate) file_sizes: u64,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct RequestFileContent {
    #[prost(int32, tag = "1")]
    pub(crate) sequence_id: i32,
    #[prost(int32, tag = "2")]
    pub(crate) item_id: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct ResponseFileContent {
    #[prost(int32, tag = "1")]
    pub(crate) sequence_id: i32,
    #[prost(int32, tag = "2")]
    pub(crate) item_id: i32,
    #[prost(int32, tag = "3")]
    pub(crate) response_status: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct RequestThumbnailInfo {
    #[prost(uint64, tag = "1")]
    pub(crate) timestamp: u64,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct ResponseThumbnailInfo {
    #[prost(int32, tag = "1")]
    pub(crate) latest_sequence_id: i32,
    #[prost(message, repeated, tag = "2")]
    pub(crate) detail_data: Vec<ThumbnailDetailData>,
    #[prost(int32, tag = "3")]
    pub(crate) response_status: i32,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct ThumbnailDetailData {
    #[prost(int32, tag = "1")]
    pub(crate) sequence_id: i32,
    #[prost(uint64, tag = "2")]
    pub(crate) timestamp: u64,
    #[prost(message, repeated, tag = "3")]
    pub(crate) thumbnail_data: Vec<ThumbnailData>,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct ThumbnailData {
    #[prost(int32, tag = "1")]
    pub(crate) mime_type: i32,
    #[prost(string, tag = "2")]
    pub(crate) file_name: String,
    #[prost(uint64, tag = "3")]
    pub(crate) data_size: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub(crate) transfer_data: Vec<u8>,
    #[prost(bool, tag = "5")]
    pub(crate) is_complete_data: bool,
}

