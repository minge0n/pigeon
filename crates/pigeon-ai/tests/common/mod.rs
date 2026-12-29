use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub method: String,
    pub target: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

#[allow(dead_code)]
#[derive(Clone)]
pub enum MockResponse {
    Json {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    Sse {
        status: u16,
        chunks: Vec<String>,
        delay_per_chunk: Duration,
    },
    SseBytes {
        status: u16,
        chunks: Vec<Vec<u8>>,
        delay_per_chunk: Duration,
    },
    DelayedJson {
        status: u16,
        delay: Duration,
        body: String,
    },
}

pub struct MockHttpServer {
    pub base_url: String,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: JoinHandle<()>,
}

type RequestValidator = Arc<dyn Fn(&RecordedRequest) -> Result<(), String> + Send + Sync>;

impl MockHttpServer {
    pub async fn start(responses: Vec<MockResponse>) -> Self {
        Self::start_inner(responses, None).await
    }

    #[allow(dead_code)]
    pub async fn start_with_validator<F>(responses: Vec<MockResponse>, validator: F) -> Self
    where
        F: Fn(&RecordedRequest) -> Result<(), String> + Send + Sync + 'static,
    {
        Self::start_inner(responses, Some(Arc::new(validator))).await
    }

    async fn start_inner(
        responses: Vec<MockResponse>,
        validator: Option<RequestValidator>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));

        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded_req = match read_http_request(&mut stream).await {
                    Some(req) => req,
                    None => continue,
                };
                let validation_err = validator.as_ref().and_then(|v| v(&recorded_req).err());
                recorded_clone
                    .lock()
                    .expect("lock recorded")
                    .push(recorded_req);

                if let Some(reason) = validation_err {
                    let body = serde_json::json!({ "error": { "message": reason } }).to_string();
                    let head = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                    let _ = stream.shutdown().await;
                    continue;
                }

                let next = queue.lock().expect("lock queue").pop_front();
                match next {
                    Some(MockResponse::Json {
                        status,
                        headers,
                        body,
                    }) => {
                        let mut head = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        for (k, v) in headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                    Some(MockResponse::DelayedJson {
                        status,
                        delay,
                        body,
                    }) => {
                        tokio::time::sleep(delay).await;
                        let head = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                    Some(MockResponse::Sse {
                        status,
                        chunks,
                        delay_per_chunk,
                    }) => {
                        let head = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                        );
                        if stream.write_all(head.as_bytes()).await.is_err() {
                            continue;
                        }
                        for chunk in chunks {
                            if !delay_per_chunk.is_zero() {
                                tokio::time::sleep(delay_per_chunk).await;
                            }
                            let frame = format!("{:x}\r\n{}\r\n", chunk.len(), chunk);
                            if stream.write_all(frame.as_bytes()).await.is_err() {
                                break;
                            }
                            let _ = stream.flush().await;
                        }
                        let _ = stream.write_all(b"0\r\n\r\n").await;
                        let _ = stream.shutdown().await;
                    }
                    Some(MockResponse::SseBytes {
                        status,
                        chunks,
                        delay_per_chunk,
                    }) => {
                        let head = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                        );
                        if stream.write_all(head.as_bytes()).await.is_err() {
                            continue;
                        }
                        for chunk in chunks {
                            if !delay_per_chunk.is_zero() {
                                tokio::time::sleep(delay_per_chunk).await;
                            }
                            let prefix = format!("{:x}\r\n", chunk.len());
                            if stream.write_all(prefix.as_bytes()).await.is_err()
                                || stream.write_all(&chunk).await.is_err()
                                || stream.write_all(b"\r\n").await.is_err()
                            {
                                break;
                            }
                            let _ = stream.flush().await;
                        }
                        let _ = stream.write_all(b"0\r\n\r\n").await;
                        let _ = stream.shutdown().await;
                    }
                    None => {
                        let body = r#"{"error":"unexpected request"}"#;
                        let head = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(body.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            recorded,
            handle,
        }
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().expect("lock recorded").clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 1024];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut body_bytes = buf[header_end + 4..].to_vec();
    while body_bytes.len() < content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&tmp[..n]);
    }
    body_bytes.truncate(content_len);

    Some(RecordedRequest {
        method,
        target,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}
