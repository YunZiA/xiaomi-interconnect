//! HTTP 请求解析、响应编码及 URI 查询参数处理，与具体互传路由分离。

use super::model::{PcEnvelope, PcErrorData, status};
use anyhow::{Context, bail};
use std::{collections::HashMap, path::PathBuf};
use tokio::io::AsyncWriteExt;

/// 从原始 TCP 流解析出的 HTTP 请求。
#[derive(Debug, Clone, Default)]
pub struct PcHttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl PcHttpRequest {
    pub fn query_param(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// 从 `buffer` 解析单个 HTTP 请求，返回请求对象及已消费字节数，便于 keep-alive 循环继续读取。
    pub fn parse(buffer: &[u8]) -> anyhow::Result<(Self, usize)> {
        let header_end = find_subslice(buffer, b"\r\n\r\n")
            .ok_or_else(|| anyhow::anyhow!("truncated HTTP header"))?;
        let header_bytes = &buffer[..header_end];
        let header_text =
            std::str::from_utf8(header_bytes).context("HTTP header is not valid UTF-8")?;
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or("/").to_owned();
        if method.is_empty() {
            bail!("missing HTTP method");
        }
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path.to_owned(), parse_query(query)),
            None => (target, HashMap::new()),
        };
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let content_length: usize = headers
            .get("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        if buffer.len() < body_start + content_length {
            bail!("truncated HTTP body");
        }
        let body = buffer[body_start..body_start + content_length].to_vec();
        Ok((
            Self {
                method,
                path,
                query,
                headers,
                body,
            },
            body_start + content_length,
        ))
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (percent_decode(key), percent_decode(value)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    None => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// PC 路由生成的 HTTP 响应。
pub enum PcHttpResponse {
    Json {
        status: i32,
        body: Vec<u8>,
    },
    /// 从磁盘流式传输的文件响应体（`/api/1.0/file`、`/download`）。
    File {
        path: PathBuf,
        mime_type: String,
        file_name: String,
    },
    /// 原始八位字节流响应体（缩略图）。
    Bytes {
        content_type: String,
        body: Vec<u8>,
    },
}

impl PcHttpResponse {
    pub fn json<T: serde::Serialize>(status: i32, data: T) -> Self {
        let body = serde_json::to_vec(&PcEnvelope { status, data }).unwrap_or_default();
        Self::Json { status, body }
    }

    pub fn error(code: i32) -> Self {
        Self::json(
            code,
            PcErrorData {
                reason: reason_for(code).to_owned(),
            },
        )
    }
}

fn reason_for(code: i32) -> &'static str {
    match code {
        status::HTTP_METHOD_ERROR => "HTTP method error",
        status::LACK_NECESSARY_INFO => "lack necessary info",
        status::NOT_FOUND_TASK => "user or task wrong",
        status::PERMISSION_DENY => "permission deny",
        status::FILE_ERROR => "server error,file opened",
        status::FILE_NOT_EXIST => "server error,file not exist",
        status::SERVER_FILE_ERROR => "server error,file operate fail",
        status::USER_CANCELED => "user canceled",
        status::FILE_VERIFY_FAIL => "md5 verify fail",
        _ => "",
    }
}

/// 极简 HTTP 服务端响应写入器。
pub async fn write_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    response: PcHttpResponse,
) -> anyhow::Result<()> {
    match response {
        PcHttpResponse::Json { status, body } => {
            let code = match status {
                status::NO_ERROR | status::FILE_VERIFY_FAIL => "200 OK",
                status::LACK_NECESSARY_INFO
                | status::HTTP_METHOD_ERROR
                | status::PERMISSION_DENY => "400 Bad Request",
                status::NOT_FOUND_TASK | status::FILE_NOT_EXIST | status::USER_CANCELED => {
                    "404 Not Found"
                }
                _ => "500 Internal Server Error",
            };
            let head = format!(
                "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            writer.write_all(head.as_bytes()).await?;
            writer.write_all(&body).await?;
        }
        PcHttpResponse::File {
            path,
            mime_type,
            file_name,
        } => {
            let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            let safe_name = file_name.replace(['\r', '\n', '"'], "_");
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime_type}\r\nContent-Length: {}\r\ncontent-disposition: attachment;filename={safe_name}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            writer.write_all(head.as_bytes()).await?;
            writer.write_all(&bytes).await?;
        }
        PcHttpResponse::Bytes { content_type, body } => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            writer.write_all(head.as_bytes()).await?;
            writer.write_all(&body).await?;
        }
    }
    writer.flush().await?;
    Ok(())
}

pub(super) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            byte => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_each_request_in_a_shared_buffer() {
        let first = b"POST /api/1.0/report?user=test+user&task=example%2Ftask HTTP/1.1\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{}";
        let second = b"GET /api/1.0/fileinfo HTTP/1.1\r\n\r\n";
        let combined = [first.as_slice(), second.as_slice()].concat();
        let (request, consumed) = PcHttpRequest::parse(&combined).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/1.0/report");
        assert_eq!(request.query_param("user"), Some("test user"));
        assert_eq!(request.query_param("task"), Some("example/task"));
        assert_eq!(request.header("Content-Type"), Some("application/json"));
        assert_eq!(request.body, b"{}");
        assert_eq!(consumed, first.len());
        let (request, consumed) = PcHttpRequest::parse(&combined[consumed..]).unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/1.0/fileinfo");
        assert!(request.body.is_empty());
        assert_eq!(consumed, second.len());
    }

    #[test]
    fn request_waits_for_complete_header_and_body() {
        let request = b"POST /api/1.0/report HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        assert!(PcHttpRequest::parse(&request[..20]).is_err());
        assert!(PcHttpRequest::parse(&request[..request.len() - 1]).is_err());
        assert_eq!(PcHttpRequest::parse(request).unwrap().1, request.len());
    }

    #[test]
    fn encodes_query_value_as_utf8_bytes() {
        let value = "测试 文件+example/?.txt";
        let encoded = percent_encode(value);
        assert!(encoded.contains("%20"));
        assert!(encoded.contains("%2B"));
        assert!(encoded.is_ascii());
        assert_eq!(percent_decode(&encoded), value);
    }

    #[tokio::test]
    async fn writes_json_response_with_status_and_body_length() {
        let mut bytes = Vec::new();
        write_response(&mut bytes, PcHttpResponse::error(status::NOT_FOUND_TASK))
            .await
            .unwrap();
        let header_end = find_subslice(&bytes, b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let body = &bytes[header_end + 4..];
        assert!(head.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(head.contains("Content-Type: application/json\r\n"));
        assert!(head.contains(&format!("Content-Length: {}\r\n", body.len())));
        let value: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(value["status"], status::NOT_FOUND_TASK);
        assert_eq!(value["data"]["reason"], "user or task wrong");
    }
}
