use super::http::{
    DeleteOutcome, DiscordDeleteClient, DiscordDeleteError, DiscordLiveMessageBinding,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

const TOKEN: &str = "synthetic.discord.token-value_123456789";
const CONTENT: &str = "synthetic message";
const UNKNOWN_MESSAGE: &str = r#"{"message":"Unknown Message","code":10008}"#;
const TIMESTAMP_MILLIS: i64 = 1_893_553_445_123;

fn binding() -> DiscordLiveMessageBinding {
    DiscordLiveMessageBinding::new(CONTENT, TIMESTAMP_MILLIS)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn server(
    status: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let status = status.to_owned();
    let headers = headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect::<Vec<_>>();
    let body = body.to_owned();
    let handle = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = vec![0_u8; 16 * 1024];
        let count = socket.read(&mut request).unwrap();
        request.truncate(count);
        let request = String::from_utf8(request).unwrap();
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (name, value) in headers {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        response.push_str("\r\n");
        response.push_str(&body);
        socket.write_all(response.as_bytes()).unwrap();
        request
    });
    (format!("http://{address}/api/v10/"), handle)
}

fn scripted_server(responses: Vec<(String, String)>) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        responses
            .into_iter()
            .map(|(status, body)| {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = vec![0_u8; 16 * 1024];
                let count = socket.read(&mut request).unwrap();
                request.truncate(count);
                if status == "DROP" {
                    return String::from_utf8(request).unwrap();
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).unwrap();
                String::from_utf8(request).unwrap()
            })
            .collect()
    });
    (format!("http://{address}/api/v10/"), handle)
}

fn live_message() -> String {
    r#"{"id":"1985931830091579393","channel_id":"9007199254741101","author":{"id":"9007199254741001"},"content":"synthetic message","timestamp":"2030-01-02T03:04:05.123000+00:00"}"#.into()
}

fn run_verify(
    status: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (Result<(), DiscordDeleteError>, String) {
    let (base, handle) = server(status, headers, body);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = DiscordDeleteClient::for_test(&base).unwrap();
    let result = runtime.block_on(client.verify_owned(
        "9007199254741101",
        "1985931830091579393",
        "9007199254741001",
        &binding(),
        TOKEN,
        &AtomicBool::new(false),
    ));
    (result, handle.join().unwrap())
}

fn stalled_rate_limit_server(
    response_head: String,
    body_prefix: Vec<u8>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = vec![0_u8; 16 * 1024];
        let _ = socket.read(&mut request).unwrap();
        socket.write_all(response_head.as_bytes()).unwrap();
        socket.write_all(&body_prefix).unwrap();
        socket.flush().unwrap();
        thread::sleep(Duration::from_secs(1));
    });
    (format!("http://{address}/api/v10/"), handle)
}

fn run_verify_with_timeout(
    base: &str,
) -> Result<Result<(), DiscordDeleteError>, tokio::time::error::Elapsed> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = DiscordDeleteClient::for_test(base).unwrap();
    runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_millis(400),
            client.verify_owned(
                "9007199254741101",
                "1985931830091579393",
                "9007199254741001",
                &binding(),
                TOKEN,
                &AtomicBool::new(false),
            ),
        )
        .await
    })
}

#[test]
fn delete_uses_exact_route_and_authority_and_accepts_deleted_or_absent() {
    for (status, body, expected) in [
        ("204 No Content", "", DeleteOutcome::Deleted),
        (
            "404 Not Found",
            UNKNOWN_MESSAGE,
            DeleteOutcome::AlreadyAbsent,
        ),
    ] {
        let (base, server) = scripted_server(vec![
            ("200 OK".into(), live_message()),
            (status.into(), body.into()),
        ]);
        let client = DiscordDeleteClient::for_test(&base).unwrap();
        let result = runtime().block_on(client.delete_owned(
            "9007199254741101",
            "1985931830091579393",
            "9007199254741001",
            &binding(),
            TOKEN,
            &AtomicBool::new(false),
        ));
        assert_eq!(result.unwrap(), expected);
        let requests = server.join().unwrap();
        let request = &requests[1];
        assert!(request.starts_with(
            "DELETE /api/v10/channels/9007199254741101/messages/1985931830091579393 HTTP/1.1"
        ));
        assert!(
            request
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&format!("authorization: {TOKEN}")))
        );
    }
}

#[test]
fn authentication_permission_and_rate_limits_have_closed_outcomes() {
    type Case<'a> = (
        &'a str,
        Vec<(&'a str, &'a str)>,
        &'a str,
        DiscordDeleteError,
    );
    let cases: Vec<Case<'_>> = vec![
        (
            "401 Unauthorized",
            vec![],
            "",
            DiscordDeleteError::Authentication,
        ),
        ("403 Forbidden", vec![], "", DiscordDeleteError::Permission),
        (
            "429 Too Many Requests",
            vec![("Content-Type", "application/json")],
            r#"{"retry_after":0.25,"global":true}"#,
            DiscordDeleteError::RateLimited {
                retry_after_millis: Some(250),
                global: true,
            },
        ),
    ];
    for (status, headers, body, expected) in cases {
        let (result, _) = run_verify(status, &headers, body);
        assert_eq!(result.unwrap_err(), expected);
    }
}

#[test]
fn rate_limit_preserves_full_delays_and_rounds_up_fractional_milliseconds() {
    for (seconds, expected_millis) in [
        ("300.5", 300_500),
        ("0.00001", 1),
        ("300", 300_000),
        ("0.125", 125),
    ] {
        for global in [false, true] {
            let body = format!(r#"{{"retry_after":{seconds},"global":{global}}}"#);
            let (result, request) = run_verify(
                "429 Too Many Requests",
                &[("Content-Type", "application/json")],
                &body,
            );
            assert_eq!(
                result,
                Err(DiscordDeleteError::RateLimited {
                    retry_after_millis: Some(expected_millis),
                    global,
                }),
                "retry_after={seconds}, global={global}"
            );
            assert!(request.starts_with("GET "));
        }
    }
}

#[test]
fn reviewed_requests_do_not_follow_redirects() {
    let (result, _) = run_verify(
        "307 Temporary Redirect",
        &[("Location", "/different-message")],
        "",
    );
    assert_eq!(result, Err(DiscordDeleteError::Permanent));
}

#[test]
fn reopening_an_account_preserves_its_rate_limits_only() {
    let (base, server) = server(
        "429 Too Many Requests",
        &[],
        r#"{"retry_after":600,"global":true}"#,
    );
    let session = super::session_tests::test_session();
    let client = || {
        DiscordDeleteClient::for_test_with_limits(&base, session.rate_limits("9007199254741001"))
    };
    let cancelled = AtomicBool::new(false);
    runtime().block_on(async {
        let result = client()
            .unwrap()
            .verify_owned(
                "9007199254741101",
                "1985931830091579393",
                "9007199254741001",
                &binding(),
                TOKEN,
                &cancelled,
            )
            .await;
        assert!(matches!(
            result,
            Err(DiscordDeleteError::RateLimited { global: true, .. })
        ));
        server.join().unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(301)).await;
        let reopened = client().unwrap();
        assert!(matches!(
            reopened
                .check_rate_limit("9007199254741102", &cancelled)
                .await,
            Err(DiscordDeleteError::RateLimited { global: true, .. })
        ));
        let other = DiscordDeleteClient::for_test_with_limits(
            &base,
            session.rate_limits("9007199254741002"),
        )
        .unwrap();
        other
            .check_rate_limit("9007199254741102", &cancelled)
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(300)).await;
        reopened
            .check_rate_limit("9007199254741102", &cancelled)
            .await
            .unwrap();
    });
}

#[test]
fn rate_limit_blocks_requests_past_the_wait_ceiling_then_rechecks_the_reviewed_message() {
    for global in [false, true] {
        let (base, server) = scripted_server(vec![
            ("200 OK".into(), live_message()),
            (
                "429 Too Many Requests".into(),
                format!(r#"{{"retry_after":600,"global":{global}}}"#),
            ),
            (
                "200 OK".into(),
                live_message().replace(CONTENT, "edited message"),
            ),
        ]);
        let client = DiscordDeleteClient::for_test(&base).unwrap();
        let reviewed = binding();
        let cancelled = AtomicBool::new(false);
        let delete = || {
            client.delete_owned(
                "9007199254741101",
                "1985931830091579393",
                "9007199254741001",
                &reviewed,
                TOKEN,
                &cancelled,
            )
        };
        runtime().block_on(async {
            assert_eq!(
                delete().await,
                Err(DiscordDeleteError::RateLimited {
                    retry_after_millis: Some(600_000),
                    global,
                })
            );
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(301)).await;
            assert!(matches!(
                delete().await,
                Err(DiscordDeleteError::RateLimited { .. })
            ));
            cancelled.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(delete().await, Err(DiscordDeleteError::Cancelled));
            cancelled.store(false, std::sync::atomic::Ordering::Release);
            tokio::time::advance(Duration::from_secs(299)).await;
            tokio::time::resume();
            assert_eq!(delete().await, Err(DiscordDeleteError::OwnershipMismatch));
        });
        let requests = server.join().unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|r| r.split_whitespace().next().unwrap())
                .collect::<Vec<_>>(),
            ["GET", "DELETE", "GET"]
        );
    }
}

#[test]
fn rate_limit_rejects_invalid_delays_without_panicking() {
    for seconds in [
        "0",
        "-1",
        "1e300",
        "18446744073709551616",
        "1e400",
        "null",
        r#""not-a-number""#,
    ] {
        let body = format!(r#"{{"retry_after":{seconds},"global":true}}"#);
        let (result, _) = run_verify(
            "429 Too Many Requests",
            &[("Content-Type", "application/json")],
            &body,
        );
        assert_eq!(
            result,
            Err(DiscordDeleteError::RateLimited {
                retry_after_millis: None,
                global: true
            }),
            "{seconds}"
        );
    }
}

#[test]
fn deletion_proves_the_exact_live_message_owner_before_issuing_delete() {
    let (base, server) = scripted_server(vec![
        ("200 OK".into(), live_message()),
        ("204 No Content".into(), String::new()),
    ]);
    let runtime = runtime();
    let client = DiscordDeleteClient::for_test(&base).unwrap();

    assert_eq!(
        runtime.block_on(client.delete_owned(
            "9007199254741101",
            "1985931830091579393",
            "9007199254741001",
            &binding(),
            TOKEN,
            &AtomicBool::new(false),
        )),
        Ok(DeleteOutcome::Deleted)
    );
    let requests = server.join().unwrap();
    assert!(requests[0].starts_with(
        "GET /api/v10/channels/9007199254741101/messages/1985931830091579393 HTTP/1.1"
    ));
    assert!(requests[1].starts_with(
        "DELETE /api/v10/channels/9007199254741101/messages/1985931830091579393 HTTP/1.1"
    ));
    for request in &requests {
        assert!(
            request
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&format!("authorization: {TOKEN}")))
        );
    }
}

#[test]
fn live_message_identity_mismatch_fails_closed_before_delete() {
    for body in [
        r#"{"id":"1985931830091579394","channel_id":"9007199254741101","author":{"id":"9007199254741001"},"content":"synthetic message","timestamp":"2030-01-02T03:04:05.123Z"}"#,
        r#"{"id":"1985931830091579393","channel_id":"9007199254741102","author":{"id":"9007199254741001"},"content":"synthetic message","timestamp":"2030-01-02T03:04:05.123Z"}"#,
        r#"{"id":"1985931830091579393","channel_id":"9007199254741101","author":{"id":"9007199254741002"},"content":"synthetic message","timestamp":"2030-01-02T03:04:05.123Z"}"#,
        r#"{"id":"1985931830091579393","channel_id":"9007199254741101","author":{"id":"9007199254741001"},"content":"attacker-selected description","timestamp":"2030-01-02T03:04:05.123Z"}"#,
        r#"{"id":"1985931830091579393","channel_id":"9007199254741101","author":{"id":"9007199254741001"},"content":"synthetic message","timestamp":"2030-01-02T03:04:06.123Z"}"#,
        r#"{"id":"1985931830091579393","channel_id":"9007199254741101","author":{"id":"9007199254741001"},"content":"synthetic message","timestamp":"2030-01-02T03:04:05.123Z","attachments":[{"filename":"misleading.pdf"}]}"#,
        r#"{"id":"1985931830091579393"}"#,
    ] {
        let (base, server) = scripted_server(vec![("200 OK".into(), body.into())]);
        let runtime = runtime();
        let client = DiscordDeleteClient::for_test(&base).unwrap();
        assert_eq!(
            runtime.block_on(client.verify_owned(
                "9007199254741101",
                "1985931830091579393",
                "9007199254741001",
                &binding(),
                TOKEN,
                &AtomicBool::new(false),
            )),
            Err(DiscordDeleteError::OwnershipMismatch)
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET "));
    }
}

#[test]
fn delete_rechecks_reviewed_content_and_timestamp_before_mutation() {
    for body in [
        r#"{"id":"1985931830091579393","channel_id":"9007199254741101","author":{"id":"9007199254741001"},"content":"different live content","timestamp":"2030-01-02T03:04:05.123Z"}"#,
        r#"{"id":"1985931830091579393","channel_id":"9007199254741101","author":{"id":"9007199254741001"},"content":"synthetic message","timestamp":"2030-01-02T03:04:06.123Z"}"#,
    ] {
        let (base, server) = scripted_server(vec![("200 OK".into(), body.into())]);
        let client = DiscordDeleteClient::for_test(&base).unwrap();

        assert_eq!(
            runtime().block_on(client.delete_owned(
                "9007199254741101",
                "1985931830091579393",
                "9007199254741001",
                &binding(),
                TOKEN,
                &AtomicBool::new(false),
            )),
            Err(DiscordDeleteError::OwnershipMismatch)
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET "));
    }
}

#[test]
fn missing_live_message_is_not_counted_as_an_already_successful_delete() {
    let (base, server) = scripted_server(vec![("404 Not Found".into(), UNKNOWN_MESSAGE.into())]);
    let runtime = runtime();
    let client = DiscordDeleteClient::for_test(&base).unwrap();

    assert_eq!(
        runtime.block_on(client.delete_owned(
            "9007199254741101",
            "1985931830091579393",
            "9007199254741001",
            &binding(),
            TOKEN,
            &AtomicBool::new(false),
        )),
        Err(DiscordDeleteError::NotFound)
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET "));
}

#[test]
fn non_message_404_never_proves_exact_absence_on_get_or_delete() {
    let oversized = format!(r#"{{"code":10008,"message":"{}"}}"#, "x".repeat(4096));
    for body in [
        r#"{"code":10003,"message":"Unknown Channel"}"#,
        "",
        "invalid",
        "{}",
        "[10008]",
        r#"{"code":"10008"}"#,
        r#"{"code":10003,"code":10008}"#,
        oversized.as_str(),
    ] {
        let (result, request) = run_verify("404 Not Found", &[], body);
        assert_eq!(result, Err(DiscordDeleteError::Permanent));
        assert!(request.starts_with("GET "));

        let (base, server) = scripted_server(vec![
            ("200 OK".into(), live_message()),
            ("404 Not Found".into(), body.into()),
        ]);
        let client = DiscordDeleteClient::for_test(&base).unwrap();
        assert_eq!(
            runtime().block_on(client.delete_owned(
                "9007199254741101",
                "1985931830091579393",
                "9007199254741001",
                &binding(),
                TOKEN,
                &AtomicBool::new(false),
            )),
            Err(DiscordDeleteError::Permanent)
        );
        assert_eq!(server.join().unwrap().len(), 2);
    }
}

#[test]
fn rate_limit_rejects_oversized_content_length_without_waiting_for_the_body() {
    let response = concat!(
        "HTTP/1.1 429 Too Many Requests\r\n",
        "Content-Type: application/json\r\n",
        "Content-Length: 4097\r\n",
        "Connection: close\r\n\r\n"
    );
    let (base, server) = stalled_rate_limit_server(response.into(), Vec::new());

    assert_eq!(
        run_verify_with_timeout(&base).unwrap(),
        Err(DiscordDeleteError::RateLimited {
            retry_after_millis: None,
            global: true
        })
    );
    server.join().unwrap();
}

#[test]
fn rate_limit_stops_streaming_once_the_bounded_body_limit_is_exceeded() {
    let response = concat!(
        "HTTP/1.1 429 Too Many Requests\r\n",
        "Content-Type: application/json\r\n",
        "Transfer-Encoding: chunked\r\n",
        "Connection: close\r\n\r\n"
    );
    let body = vec![b'a'; 4097];
    let mut chunk = format!("{:x}\r\n", body.len()).into_bytes();
    chunk.extend_from_slice(&body);
    chunk.extend_from_slice(b"\r\n");
    let (base, server) = stalled_rate_limit_server(response.into(), chunk);

    assert_eq!(
        run_verify_with_timeout(&base).unwrap(),
        Err(DiscordDeleteError::RateLimited {
            retry_after_millis: None,
            global: true
        })
    );
    server.join().unwrap();
}

#[test]
fn live_message_probe_rejects_oversized_content_length_without_waiting_for_the_body() {
    let response = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: application/json\r\n",
        "Content-Length: 65537\r\n",
        "Connection: close\r\n\r\n"
    );
    let (base, server) = stalled_rate_limit_server(response.into(), Vec::new());

    assert_eq!(
        run_verify_with_timeout(&base).unwrap(),
        Err(DiscordDeleteError::Transient)
    );
    server.join().unwrap();
}

#[test]
fn invalid_ids_and_preflight_cancellation_never_open_a_connection() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = DiscordDeleteClient::for_test("http://127.0.0.1:9/api/v10/").unwrap();
    assert_eq!(
        runtime.block_on(client.verify_owned(
            "01",
            "2",
            "3",
            &binding(),
            TOKEN,
            &AtomicBool::new(false),
        )),
        Err(DiscordDeleteError::InvalidTarget)
    );
    assert_eq!(
        runtime.block_on(client.verify_owned(
            "1",
            "2",
            "3",
            &binding(),
            TOKEN,
            &AtomicBool::new(true),
        )),
        Err(DiscordDeleteError::Cancelled)
    );
}

#[test]
fn server_failures_retry_a_bounded_number_of_times_and_end_uncertain() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (base, recovered) = scripted_server(vec![
        ("200 OK".into(), live_message()),
        ("503 Service Unavailable".into(), String::new()),
        ("200 OK".into(), live_message()),
        ("204 No Content".into(), String::new()),
    ]);
    let client = DiscordDeleteClient::for_test(&base).unwrap();
    assert_eq!(
        runtime.block_on(client.delete_owned(
            "9007199254741101",
            "1985931830091579393",
            "9007199254741001",
            &binding(),
            TOKEN,
            &AtomicBool::new(false),
        )),
        Ok(DeleteOutcome::Deleted)
    );
    assert_eq!(recovered.join().unwrap().len(), 4);

    let (base, exhausted) = scripted_server(vec![
        ("200 OK".into(), live_message()),
        ("503 Service Unavailable".into(), String::new()),
        ("200 OK".into(), live_message()),
        ("503 Service Unavailable".into(), String::new()),
        ("200 OK".into(), live_message()),
        ("503 Service Unavailable".into(), String::new()),
    ]);
    let client = DiscordDeleteClient::for_test(&base).unwrap();
    assert_eq!(
        runtime.block_on(client.delete_owned(
            "9007199254741101",
            "1985931830091579393",
            "9007199254741001",
            &binding(),
            TOKEN,
            &AtomicBool::new(false),
        )),
        Err(DiscordDeleteError::Ambiguous)
    );
    assert_eq!(exhausted.join().unwrap().len(), 6);
}

#[test]
fn lost_delete_response_stays_uncertain_on_absence_or_a_later_rate_limit() {
    for (extra_check, status, body) in [
        (false, "404 Not Found", UNKNOWN_MESSAGE),
        (false, "404 Not Found", ""),
        (false, "429 Too Many Requests", r#"{"retry_after":0.25}"#),
        (true, "404 Not Found", UNKNOWN_MESSAGE),
        (true, "404 Not Found", ""),
        (true, "429 Too Many Requests", r#"{"retry_after":0.25}"#),
    ] {
        let mut responses = vec![
            ("200 OK".into(), live_message()),
            ("DROP".into(), String::new()),
        ];
        if extra_check {
            responses.push(("200 OK".into(), live_message()));
        }
        responses.push((status.into(), body.into()));
        let (base, server) = scripted_server(responses);
        let client = DiscordDeleteClient::for_test(&base).unwrap();
        assert_eq!(
            runtime().block_on(client.delete_owned(
                "9007199254741101",
                "1985931830091579393",
                "9007199254741001",
                &binding(),
                TOKEN,
                &AtomicBool::new(false)
            )),
            Err(DiscordDeleteError::Ambiguous),
            "extra_check={extra_check} status={status}"
        );
        let requests = server.join().unwrap();
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("DELETE ")).count(),
            1 + usize::from(extra_check)
        );
    }
}
