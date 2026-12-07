//! The in-process wire bench (HSP-415): a real HTTP/1.1 server on a
//! loopback port, serving one canned object over the wire the SDK
//! speaks. No container, no network beyond the loopback: what the
//! store's read route counts, it counts against real wire responses,
//! deterministically.

use std::net::SocketAddr;
use std::sync::Arc;

use aws_credential_types::Credentials;
use aws_sdk_s3::Client;

/// The bench: one object served for every key, whole or ranged.
pub struct WireBench {
    address: SocketAddr,
    object: Arc<Vec<u8>>,
}

impl WireBench {
    /// Starts the bench serving `object` and returns it.
    pub async fn serving(object: Vec<u8>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("el banco abre su puerto de loopback");
        let address = listener.local_addr().expect("el banco sabe su direccion");
        let object = Arc::new(object);
        let serving_object = Arc::clone(&object);
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, _)) => {
                        let object = Arc::clone(&serving_object);
                        tokio::spawn(serve_connection(socket, object));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { address, object }
    }

    /// The loopback address the bench serves.
    pub fn the_address(&self) -> SocketAddr {
        self.address
    }

    /// The length of the canned object.
    pub fn the_length(&self) -> u64 {
        self.object.len() as u64
    }

    /// A real client over the loopback bench: path-style addressing,
    /// fixed credentials, no TLS.
    pub async fn the_client(&self) -> Client {
        let credentials = Credentials::from_keys("wire", "wire", None);
        let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(credentials)
            .load()
            .await;
        let s3_config = aws_sdk_s3::config::Builder::from(&sdk)
            .endpoint_url(format!("http://{}", self.address))
            .force_path_style(true)
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .build();
        Client::from_conf(s3_config)
    }
}

/// Serves exactly one request per connection (`connection: close`
/// keeps the bench trivially correct) and dies with the socket.
async fn serve_connection(mut socket: tokio::net::TcpStream, object: Arc<Vec<u8>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut received: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = socket.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        received.extend_from_slice(&buffer[..read]);
        if received.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let request = String::from_utf8_lossy(&received);
    let mut lines = request.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_ascii_uppercase();
    let mut range: Option<(u64, u64)> = None;
    for header in lines {
        let Some((name, value)) = header.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("range") {
            let value = value.trim().strip_prefix("bytes=").unwrap_or_default();
            if let Some((start, end)) = value.split_once('-')
                && let (Ok(start), Ok(end)) =
                    (start.trim().parse::<u64>(), end.trim().parse::<u64>())
            {
                let last = object.len().saturating_sub(1) as u64;
                range = Some((start, end.min(last)));
            }
        }
    }
    let total = object.len();
    let (head, body): (String, &[u8]) = match method.as_str() {
        "HEAD" => (
            format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {total}\r\netag: \"wire\"\r\nconnection: close\r\n\r\n"
            ),
            &[],
        ),
        "GET" => match range {
            Some((start, end)) => {
                let slice = &object[start as usize..=(end as usize)];
                (
                    format!(
                        "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes {start}-{end}/{total}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        slice.len()
                    ),
                    slice,
                )
            }
            None => (
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {total}\r\ncontent-type: application/octet-stream\r\nconnection: close\r\n\r\n"
                ),
                &object[..],
            ),
        },
        _ => (
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
            &[],
        ),
    };
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body).await;
    let _ = socket.shutdown().await;
}
