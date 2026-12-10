//! The loopback provider stub must give its socket back when it is dropped.
//!
//! Every test in this binary shares one process and one descriptor table. A
//! stub that keeps its listener after the test ends leaks one socket per test,
//! and a few hundred tests later every `bind`, `spawn` and file write fails
//! with "Too many open files".

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use crate::support::{Plan, Reply, Stub};

#[test]
fn a_dropped_stub_stops_accepting_connections() {
    let stub = Stub::start(Plan::default());
    let address = stub.address.clone();
    TcpStream::connect(&address).expect("a live stub accepts connections");

    drop(stub);

    let deadline = Instant::now() + Duration::from_secs(5);
    while TcpStream::connect(&address).is_ok() {
        assert!(
            Instant::now() < deadline,
            "{address} still accepts connections 5s after its stub was dropped"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

// Catches: an incomplete request body shuts down the sequential listener.
#[test]
fn stub_serves_next_connection_after_incomplete_body() {
    let stub = scripted_stub();
    let response = exchange(
        &stub,
        "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 2\r\n\r\n{",
    );
    assert!(
        response.is_empty(),
        "the incomplete request received {response}"
    );

    let response = exchange(
        &stub,
        "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.contains("scripted reply"), "{response}");
}

// Catches: an unknown route silently consumes the next scripted generation.
#[test]
fn stub_rejects_unknown_route_without_consuming_reply() {
    let stub = scripted_stub();
    let response = exchange(
        &stub,
        "POST /wrong-route HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
    assert!(
        response.contains("unexpected stub request: POST /wrong-route"),
        "{response}"
    );

    let response = exchange(
        &stub,
        "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.contains("scripted reply"), "{response}");
}

fn scripted_stub() -> Stub {
    Stub::start(Plan {
        completions: vec![
            Reply::WireSse("data: scripted reply\n\n".into()),
            Reply::Status(500),
        ],
        ..Plan::default()
    })
}

fn exchange(stub: &Stub, request: &str) -> String {
    let timeout = Duration::from_secs(2);
    let address = stub.address.parse().expect("stub socket address");
    let mut stream = TcpStream::connect_timeout(&address, timeout).expect("stub accepts exchange");
    stream
        .set_read_timeout(Some(timeout))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(timeout))
        .expect("set write timeout");
    stream
        .write_all(request.as_bytes())
        .expect("write fixture request");
    stream.shutdown(Shutdown::Write).expect("finish sending");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("stub exchange completes");
    response
}
