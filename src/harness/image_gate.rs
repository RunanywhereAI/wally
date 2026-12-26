//! A loopback forwarder in front of the hosted chat API.
//!
//! OpenCode, Hermes, OpenClaw and the DeepSeek harness post the whole session
//! themselves. The gateway counts every image in that one request, so pictures
//! from earlier turns block a new one. This gate drops the oldest earlier
//! images before the request is forwarded. MiMo takes none, so its images
//! become a note instead.

use crate::anthropic::translate::{self, MAX_IMAGES_PER_REQUEST};
use crate::net::http1::{ResponseWriter, Server, ServerRequest};
use std::io::Read;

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
    let mut server = Server::new();
    server.not_found(move |request, writer| forward(&origin, &api_key, request, writer));
    let (handle, port) = server.bind_and_run("127.0.0.1").ok()?;
    std::mem::forget(handle);
    Some(format!("http://127.0.0.1:{port}/v1"))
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

fn forward(origin: &str, api_key: &str, request: &ServerRequest, writer: &mut ResponseWriter<'_>) {
    let query = if request.query.is_empty() {
        String::new()
    } else {
        format!("?{}", request.query)
    };
    let url = format!("{origin}{}{query}", request.path);
    let body = rewrite(&request.path, &request.body);
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(None)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut builder = ureq::http::Request::builder()
        .method(request.method.as_str())
        .uri(&url);
    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("accept-encoding")
            || (!api_key.is_empty() && name.eq_ignore_ascii_case("authorization"))
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    // Bytes are relayed as they come, and a compressed stream reaches the tool
    // in late lumps. Leaving the header out would let the server pick one.
    builder = builder.header("Accept-Encoding", "identity");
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
    // Retry-After: a 429 or 503 says how long to wait, and the tool backs off
    // by it. Content-Encoding: without it a compressed body is unreadable.
    let relayed: Vec<(&str, String)> = ["Retry-After", "Content-Encoding"]
        .into_iter()
        .filter_map(|name| {
            let value = response.headers().get(name)?.to_str().ok()?;
            Some((name, value.to_string()))
        })
        .collect();
    let mut headers = vec![("Content-Type", content_type.as_str())];
    headers.extend(relayed.iter().map(|(name, value)| (*name, value.as_str())));
    let streaming = content_type.contains("text/event-stream");
    let mut reader = response.into_body().into_reader();
    if streaming {
        if writer.begin_chunked(status, &headers).is_err() {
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
        let _ = writer.send_full(status, &headers, &collected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    /// One request through the gate to a stand-in for the hosted API: the
    /// headers that API saw, and the reply head the tool got.
    fn through_gate(
        status: i32,
        reply: &'static [(&'static str, &'static str)],
    ) -> (Vec<(String, String)>, String) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let mut hosted = Server::new();
        hosted.not_found(move |request, writer| {
            *record.lock().unwrap() = request.headers.clone();
            let _ = writer.send_full(status, reply, b"{}");
        });
        let (_hosted, port) = hosted.bind_and_run("127.0.0.1").unwrap();
        let gate = start(&format!("http://127.0.0.1:{port}"), "key").unwrap();
        let address = gate
            .trim_start_matches("http://")
            .trim_end_matches("/v1")
            .to_string();

        let mut stream = std::net::TcpStream::connect(&address).unwrap();
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {address}\r\n\
             Accept-Encoding: gzip, br\r\nX-Tool: kept\r\nContent-Length: 2\r\n\
             Connection: close\r\n\r\n{{}}"
        )
        .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let head = raw.split("\r\n\r\n").next().unwrap().to_string();
        let sent = seen.lock().unwrap().clone();
        (sent, head)
    }

    #[test]
    fn a_refusal_keeps_its_retry_after() {
        for status in [429, 503] {
            let (_, head) = through_gate(
                status,
                &[("Content-Type", "application/json"), ("Retry-After", "7")],
            );
            assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
            assert!(head.contains("\r\nRetry-After: 7"), "{head}");
        }
    }

    // `wally command-code` asked for brotli and got it unlabelled, which it
    // reported as "Unable to connect to the API".
    #[test]
    fn compression_is_not_asked_for_and_never_unlabelled() {
        let (sent, head) = through_gate(
            200,
            &[
                ("Content-Type", "application/json"),
                ("Content-Encoding", "br"),
            ],
        );
        let asked = |name: &str| -> Vec<&str> {
            sent.iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect()
        };
        assert_eq!(asked("x-tool"), ["kept"]);
        assert_eq!(asked("accept-encoding"), ["identity"]);
        assert!(head.contains("\r\nContent-Encoding: br"), "{head}");
    }

    #[test]
    fn an_ordinary_reply_gains_no_headers() {
        let (_, head) = through_gate(200, &[("Content-Type", "application/json")]);
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200 "), "{head}");
        assert!(!head.contains("retry-after"), "{head}");
        assert!(!head.contains("content-encoding"), "{head}");
    }
}
