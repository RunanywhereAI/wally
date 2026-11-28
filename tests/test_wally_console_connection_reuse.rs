//! console.rs keeps one ureq Agent across requests, so repeated calls to one
//! console origin reuse a single TCP+TLS connection instead of paying a
//! handshake each time.
//!
//! Counted at the socket, not at the call site: the test stands up a plain TCP
//! listener that counts accepted connections and answers a fixed JSON body. A
//! shared agent answers the whole sequence over one connection; a fresh agent
//! per request opens a new one each time.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use wally::account::console::ConsoleClient;

/// A one-endpoint console that counts how many TCP connections it accepts and
/// serves a fixed JSON body on each.
fn counting_console() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);

    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            counter.fetch_add(1, Ordering::SeqCst);

            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    break;
                }
                let mut content_length = 0usize;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 {
                        break;
                    }
                    let header = header.trim_end();
                    if header.is_empty() {
                        break;
                    }
                    let lower = header.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                if content_length > 0 {
                    let mut body = vec![0u8; content_length];
                    if reader.read_exact(&mut body).is_err() {
                        break;
                    }
                }

                let body = r#"{"object":"list","data":[]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                    body.len()
                );
                if stream.write_all(response.as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        }
    });

    (format!("http://127.0.0.1:{port}"), accepted)
}

#[test]
fn consecutive_console_requests_share_one_connection() {
    let (origin, accepted) = counting_console();
    let client = ConsoleClient::default();

    // Three sequential calls to one console origin. The model list is fetched
    // on every catalog refresh, and usage pages are fetched one after another
    // behind a cursor, so this is the real shape of a repeated console call.
    for _ in 0..3 {
        let (_identity, models, error) = client.fetch_models(&origin, "test-token");
        assert_eq!(error, "", "the counting console answers every call");
        assert_eq!(models.len(), 0);
    }

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "three console requests should reuse one connection, not open one each"
    );
}
