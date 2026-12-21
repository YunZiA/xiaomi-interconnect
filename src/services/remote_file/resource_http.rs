//! Mirror HTTP 资源读取。

use super::*;

impl RemoteFileService {
    pub(super) fn fetch_mirror_resource_url(url: &str) -> Result<Vec<u8>> {
        let parsed = reqwest::Url::parse(url)?;
        let host = parsed
            .host_str()
            .ok_or_else(|| anyhow!("missing host in URL"))?;
        let port = parsed.port_or_known_default().unwrap_or(8080);
        let path_q = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
        let addr: SocketAddr = format!("{host}:{port}").parse()?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let req = format!("GET {path_q} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(raw[pos + 4..].to_vec());
        }
        Ok(raw)
    }
}
