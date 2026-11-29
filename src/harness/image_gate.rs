//! A loopback forwarder in front of the hosted chat API.
//!
//! OpenCode, Hermes, OpenClaw and the DeepSeek harness post the whole session
//! themselves. The gateway counts every image in that one request, so pictures
//! from earlier turns block a new one. This gate drops the oldest earlier
//! images before the request is forwarded. MiMo takes none, so its images
//! become a note instead.
//!
//! The upstream connection is pooled. A fresh `ureq::Agent` per request owns a
//! fresh connection pool, so every turn would pay a full TCP + TLS handshake;
//! `codex::start` cites that cost as its reason for not using this gate at all.
//! One agent is built in `start` and moved into the handler, so turns share
//! keep-alive connections the way the translators' `UpstreamPool` does.

use crate::anthropic::translate::{self, MAX_IMAGES_PER_REQUEST};
use crate::net::http1::{ResponseWriter, Server, ServerRequest};
use std::io::Read;

/// How long an idle upstream connection is kept for reuse. A coding session
/// sits idle between turns, so the default 15s would expire before the next
/// prompt and hand back the handshake we are trying to avoid.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// `http://127.0.0.1:<port>/v1` forwarding to `upstream_origin` (no `/v1`).
/// The server lives until this process exits: the harness is a child, and
/// dropping the handle would stop the gate before the child sent anything.
/// `api_key` replaces whatever `Authorization` the harness sent: Hermes names
/// its key variable after the base URL's host, reads none for a loopback
/// address, and sends a placeholder bearer instead.
pub fn start(upstream_origin: &str, api_key: &str) -> Option<String> {
    let origin = upstream_origin.trim_end_matches('/').to_string();
    if origin.is_empty() {
        return None;
    }
    let api_key = api_key.to_string();
    let agent = upstream_agent();
    let mut server = Server::new();
    server.not_found(move |request, writer| forward(&origin, &api_key, &agent, request, writer));
    let (handle, port) = server.bind_and_run("127.0.0.1").ok()?;
    std::mem::forget(handle);
    Some(format!("http://127.0.0.1:{port}/v1"))
}

/// One agent for the life of the gate, so its connection pool is shared across
/// requests instead of rebuilt per turn.
fn upstream_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(None)
        .max_idle_age(IDLE_TIMEOUT)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .build();
    ureq::Agent::new_with_config(config)
}

fn rewrite(path: &str, body: &[u8]) -> Vec<u8> {
    if !path.ends_with("/chat/completions") {
        return body.to_vec();
    }
    let Ok(mut parsed) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    if !parsed.is_object() {
        return body.to_vec();
    }
    let model = parsed
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if model.to_ascii_lowercase().contains("mimo") {
        parsed = translate::without_openai_images(parsed);
    } else {
        parsed = translate::within_openai_image_limit(parsed, MAX_IMAGES_PER_REQUEST);
    }
    serde_json::to_vec(&parsed).unwrap_or_else(|_| body.to_vec())
}

fn forward(
    origin: &str,
    api_key: &str,
    agent: &ureq::Agent,
    request: &ServerRequest,
    writer: &mut ResponseWriter<'_>,
) {
    let query = if request.query.is_empty() {
        String::new()
    } else {
        format!("?{}", request.query)
    };
    let url = format!("{origin}{}{query}", request.path);
    let body = rewrite(&request.path, &request.body);
    let mut builder = ureq::http::Request::builder()
        .method(request.method.as_str())
        .uri(&url);
    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
            || (!api_key.is_empty() && name.eq_ignore_ascii_case("authorization"))
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    if !api_key.is_empty() {
        builder = builder.header("Authorization", format!("Bearer {api_key}"));
    }
    let http_request = match builder.body(body) {
        Ok(request) => request,
        Err(_) => {
            let _ = writer.send_full(502, &[("Content-Type", "text/plain")], b"bad gateway");
            return;
        }
    };
    let response = match agent.run(http_request) {
        Ok(response) => response,
        Err(error) => {
            crate::io::output::error_line(&format!("harness proxy failed: {error}"));
            let _ = writer.send_full(502, &[("Content-Type", "text/plain")], b"bad gateway");
            return;
        }
    };
    let status = response.status().as_u16() as i32;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    // `Content-Encoding` is forwarded because the body is forwarded as ureq
    // delivered it. ureq only decodes when its own gzip/brotli features are on
    // (they are not), and it strips the header exactly when it decodes
    // (`run.rs`, "If the body will be decompressed, strip Content-Encoding").
    // Dropping it for a body that is still gzip would hand the editor
    // compressed bytes it has no way to know are compressed: the request's own
    // `Accept-Encoding` is forwarded a few lines above, so the editor did ask
    // for this encoding and must be told the reply carries it.
    let content_encoding = response
        .headers()
        .get("content-encoding")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("identity"))
        .map(str::to_owned);
    let mut response_headers = vec![("Content-Type", content_type.as_str())];
    if let Some(encoding) = content_encoding.as_deref() {
        response_headers.push(("Content-Encoding", encoding));
    }
    let streaming = content_type.contains("text/event-stream");
    let mut reader = response.into_body().into_reader();
    if streaming {
        if writer.begin_chunked(status, &response_headers).is_err() {
            return;
        }
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if writer.write_chunk(&buf[..n]).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        let _ = writer.end_chunked();
    } else {
        let mut collected = Vec::new();
        if reader.read_to_end(&mut collected).is_err() {
            let _ = writer.send_full(502, &[("Content-Type", "text/plain")], b"bad gateway");
            return;
        }
        // `into_body()` took the response, so this reader owns the connection.
        // Dropping it returns that connection to the pool before the client
        // write, and an editor that stopped reading this reply cannot hold it
        // open. The body is already copied.
        drop(reader);
        let _ = writer.send_full(status, &response_headers, &collected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::http1::{Client, Request};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A gzip `Content-Encoding` on the upstream reply must reach the editor.
    /// The request's own `Accept-Encoding` is forwarded, so the editor asked for
    /// an encoded reply and a proxy that swallows the header hands it bytes it
    /// cannot know are compressed. ureq leaves the body untouched when its gzip
    /// feature is off, which is how this crate is built.
    #[test]
    fn an_encoded_reply_keeps_its_content_encoding() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let mut socket = socket;
                // Read until the request is complete: headers and a
                // `Content-Length` body can arrive in separate packets, and
                // replying after the first one truncates the request.
                let mut buf = [0u8; 8192];
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let mut seen = Vec::new();
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let head_len = seen
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|i| i + 4)
                    .unwrap_or(seen.len());
                let declared = String::from_utf8_lossy(&seen[..head_len])
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while seen.len() < head_len + declared {
                    match socket.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                // A real gzip member for `{}`, so the body is well formed
                // whether or not this build decodes it.
                const GZIP_BODY: [u8; 23] = [
                    0x1f, 0x8b, 0x08, 0x00, 0xa8, 0x33, 0x0b, 0x6b, 0x00, 0x03, 0xab, 0xae, 0x05,
                    0x00, 0x43, 0xbf, 0xa6, 0xa3, 0x02, 0x00, 0x00, 0x00, 0x00,
                ];
                eprintln!(
                    "FAKE got {} bytes: {:?}",
                    seen.len(),
                    String::from_utf8_lossy(&seen[..head_len.min(seen.len())])
                );
                let mut head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                    GZIP_BODY.len()
                )
                .into_bytes();
                head.extend_from_slice(&GZIP_BODY);
                let _ = socket.write_all(&head);
                let _ = socket.flush();
            }
        });

        let gate = start(&format!("http://127.0.0.1:{port}"), "k").expect("gate starts");
        // Read the gate's reply over a plain socket: this crate's `Client`
        // decodes whatever encoding the reply declares, which would answer for
        // the decoder instead of for the header under test.
        let gate_port: u16 = gate
            .rsplit(':')
            .next()
            .and_then(|rest| rest.split('/').next())
            .and_then(|port| port.parse().ok())
            .expect("gate port");
        let mut socket = TcpStream::connect(("127.0.0.1", gate_port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        use std::io::{Read as _, Write as _};
        socket
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nhost: gate\r\n\
                  content-type: application/json\r\naccept-encoding: gzip\r\n\
                  content-length: 2\r\n\r\n{}",
            )
            .unwrap();
        let mut reply = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = socket.read(&mut buf) {
            if n == 0 {
                break;
            }
            reply.extend_from_slice(&buf[..n]);
            if reply.windows(4).any(|w| w == b"\r\n\r\n")
                && reply.len() >= {
                    // Headers plus the 23-byte gzip member.
                    reply
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|i| i + 4 + 23)
                        .unwrap_or(usize::MAX)
                }
            {
                break;
            }
        }
        let head = String::from_utf8_lossy(&reply).to_string();
        assert!(
            head.to_ascii_lowercase().contains("content-encoding: gzip"),
            "the editor asked for gzip and the reply still carries it, got:\n{head}"
        );
        assert!(
            reply.windows(2).any(|w| w == [0x1f, 0x8b]),
            "the gzip body must reach the editor untouched"
        );
    }

    /// A plain-HTTP origin that counts the connections it accepts, so a reused
    /// keep-alive socket is one accept and a fresh one is two.
    fn counting_origin(replies: usize) -> (String, Arc<AtomicUsize>, ServerHandleGuard) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listener_addr = listener.local_addr().unwrap();
        let port = listener_addr.port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let counter = accepts.clone();
        let stop = Arc::new(Mutex::new(false));
        let flag = stop.clone();
        let handle = std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                if *flag.lock().unwrap() {
                    return;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || serve(socket, replies));
            }
        });
        (
            format!("http://127.0.0.1:{port}"),
            accepts,
            ServerHandleGuard {
                stop,
                addr: listener_addr,
                handle: Some(handle),
            },
        )
    }

    /// Answers every request on this socket, so a client that reuses it stays
    /// on the same accept.
    fn serve(mut socket: TcpStream, replies: usize) {
        use std::io::{ErrorKind, Read, Write};
        let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
        let mut answered = 0;
        let mut buf = [0u8; 8192];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match socket.read(&mut buf) {
                Ok(0) => return,
                // A read timeout is not a disconnect. Treating it as one closed
                // the keep-alive connection whenever a busy test binary took
                // more than the timeout between turns, which made the reuse
                // assertion fail on the second accept instead of proving
                // anything about the gate.
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue
                }
                Err(_) => return,
                Ok(n) => pending.extend_from_slice(&buf[..n]),
            }

            // Only answer once a whole request is here. The request can arrive
            // in pieces (a socket read is not a message boundary), and
            // replying to a half-read request makes the client reset the
            // connection instead of reusing it -- which showed up as a second
            // accept under load and looked like the gate opening a new one.
            let Some(head_end) = pending.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&pending[..head_end]).to_ascii_lowercase();
            let content_length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            if pending.len() < head_end + 4 + content_length {
                continue;
            }
            pending.drain(..head_end + 4 + content_length);

            if answered >= replies {
                return;
            }
            answered += 1;
            let _ = socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
            );
            let _ = socket.flush();
        }
    }

    /// Stops the counting origin by waking the accept loop with one last
    /// connection; `stop` makes it return instead of serving that socket.
    struct ServerHandleGuard {
        stop: Arc<Mutex<bool>>,
        addr: SocketAddr,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ServerHandleGuard {
        fn drop(&mut self) {
            *self.stop.lock().unwrap() = true;
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// An HTTP client against the gate, one request per call.
    fn through_gate(gate: &str, path: &str) -> i32 {
        let mut client = Client::new(gate, Duration::from_secs(5), Duration::from_secs(5)).unwrap();
        let request = Request::post(path, br#"{"model":"glm-5.3-flash","messages":[]}"#.to_vec())
            .header("Content-Type", "application/json");
        client.send(&request, None, None).unwrap().status
    }

    /// The point of the change: turns share one upstream connection. A fresh
    /// agent per request made that impossible, which is why the gate cost a
    /// handshake every turn and `codex::start` refused to use it.
    #[test]
    fn turns_reuse_one_upstream_connection() {
        let (origin, accepts, _guard) = counting_origin(8);
        let gate = start(&origin, "k").expect("gate starts");
        for _ in 0..4 {
            assert_eq!(through_gate(&gate, "/v1/chat/completions"), 200);
        }
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "four turns must ride one keep-alive connection, not four handshakes"
        );
    }

    /// Rewriting still happens on the shared path: the images a later turn
    /// resends are trimmed before the request leaves.
    #[test]
    fn the_shared_connection_still_trims_resent_images() {
        assert_eq!(rewrite("/v1/chat/completions", b"{}"), b"{}");
        let nine: Vec<String> = (0..9)
            .map(|i| {
                format!(
                    r#"{{"role":"user","content":[{{"type":"text","text":"t{i}"}},{{"type":"image_url","image_url":{{"url":"data:image/png;base64,AA=="}}}}]}}"#
                )
            })
            .collect();
        let body = format!(
            r#"{{"model":"glm-5.3-flash","messages":[{}]}}"#,
            nine.join(",")
        );
        let out = rewrite("/v1/chat/completions", body.as_bytes());
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let images: usize = parsed["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                message["content"]
                    .as_array()
                    .map(|parts| {
                        parts
                            .iter()
                            .filter(|part| part["type"] == "image_url")
                            .count()
                    })
                    .unwrap_or(0)
            })
            .sum();
        assert_eq!(
            images, MAX_IMAGES_PER_REQUEST,
            "nine resent images are trimmed to the gateway's limit"
        );
    }

    /// A non-chat path is forwarded byte-for-byte; the gate must not rewrite a
    /// model list or a cancel route.
    #[test]
    fn other_paths_are_forwarded_untouched() {
        let body = br#"{"not":"a chat request"}"#;
        assert_eq!(rewrite("/v1/models", body), body);
    }
}
