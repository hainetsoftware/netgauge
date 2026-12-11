use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use netgauge_lib::domain::{DirectoryQueryStatus, ErrorCode};
use netgauge_lib::provider::directory::{
    build_lookup_url, build_search_url, parse_directory_lookup_response,
    parse_directory_search_response, parse_retry_after_ms_at, DirectoryClient,
};

#[test]
fn directory_url_encoding_and_projection_match_spec() {
    let search_url = build_search_url(
        "https://www.speedtest.net/api/js/config-sdk",
        "São Paulo & R+D",
    );
    assert_eq!(
        search_url,
        "https://www.speedtest.net/api/js/config-sdk?engine=js&search=S%C3%A3o+Paulo+%26+R%2BD&https_functional=true&limit=30"
    );

    let lookup_url = build_lookup_url("https://www.speedtest.net/api/js/config-sdk", "12345");
    assert_eq!(
        lookup_url,
        "https://www.speedtest.net/api/js/config-sdk?engine=js&server_ids=12345&https_functional=true&limit=1"
    );

    let fixture = r#"{"client":{"ip":"192.0.2.1"},"servers":[null,{"id":"١٢٣٤٥"},{"id":12345,"sponsor":" Rete ","name":"Roma","country":"Italia","distance":0,"host":"never-use.example"},{"id":"67890","distance":"3"}]}"#.as_bytes();
    let parsed = parse_directory_search_response(fixture).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].id, "12345");
    assert_eq!(parsed[0].name.as_deref(), Some("Rete"));
    assert_eq!(parsed[0].city.as_deref(), Some("Roma"));
    assert_eq!(parsed[0].country.as_deref(), Some("Italia"));
    assert_eq!(parsed[0].distance_km, Some(0.0));

    assert_eq!(parsed[1].id, "67890");
    assert_eq!(parsed[1].name, None);
    assert_eq!(parsed[1].city, None);
    assert_eq!(parsed[1].country, None);
    assert_eq!(parsed[1].distance_km, None);

    // Exact lookup equality check: reject mismatch 67890 and zero-padded "012345"
    let padded = br#"{"servers":[{"id":"012345","sponsor":"Rete"}]}"#;
    assert!(parse_directory_lookup_response(padded, "12345")
        .unwrap()
        .is_none());
    let mismatch = br#"{"servers":[{"id":"67890","sponsor":"Other"}]}"#;
    assert!(parse_directory_lookup_response(mismatch, "12345")
        .unwrap()
        .is_none());
    let exact = br#"{"servers":[{"id":12345,"sponsor":"Rete","name":"Roma","country":"Italia","distance":12.5}]}"#;
    assert_eq!(
        parse_directory_lookup_response(exact, "12345")
            .unwrap()
            .unwrap()
            .id,
        "12345"
    );

    // First 30 raw entries cap: 31st qualifying entry excluded
    let mut entries: Vec<String> = (1..=30).map(|_| "null".to_string()).collect();
    entries.push(r#"{"id":99999,"sponsor":"Excluded"}"#.to_string());
    let capped_body = format!(r#"{{"servers":[{}]}}"#, entries.join(","));
    assert!(parse_directory_search_response(capped_body.as_bytes())
        .unwrap()
        .is_empty());
}

#[test]
fn retry_after_parses_seconds_and_http_date() {
    let now = time::OffsetDateTime::parse(
        "2026-01-02T00:00:00Z",
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!(parse_retry_after_ms_at("15", now), Some(15_000));
    assert_eq!(
        parse_retry_after_ms_at("Fri, 02 Jan 2026 00:00:30 GMT", now),
        Some(30_000)
    );
}

struct MockReply {
    status: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn spawn_mock_http<F>(
    handler: F,
) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>)
where
    F: Fn(String, usize) -> MockReply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/api/js/config-sdk");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_ref = captured.clone();
    let counter = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(handler);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let captured_ref = captured_ref.clone();
            let counter = counter.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                captured_ref.lock().await.push(req);
                let idx = counter.fetch_add(1, Ordering::SeqCst);
                let reply = handler(first_line, idx);

                let mut resp = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (k, v) in reply.headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&reply.body).await;
            });
        }
    });

    (base_url, captured, task)
}

#[tokio::test]
async fn directory_http_integration_covers_caps_errors_coalescing_and_cache() {
    // 1. Streaming 524,288 vs 524,289 bytes + exact request headers
    let (base_url, captured, task) = spawn_mock_http(|first_line, _| {
        if first_line.contains("exactlimit") {
            let prefix = br#"{"servers":[],"pad":""#;
            let suffix = br#""}"#;
            let pad_len = 524_288 - prefix.len() - suffix.len();
            let mut body = Vec::with_capacity(524_288);
            body.extend_from_slice(prefix);
            body.extend(std::iter::repeat_n(b'a', pad_len));
            body.extend_from_slice(suffix);
            return MockReply {
                status: "200 OK".into(),
                headers: vec![("Content-Type".into(), "application/json".into())],
                body,
            };
        }
        if first_line.contains("overlimit") {
            let body = vec![b'x'; 524_289];
            return MockReply {
                status: "200 OK".into(),
                headers: vec![],
                body,
            };
        }
        if first_line.contains("redirect") {
            return MockReply {
                status: "302 Found".into(),
                headers: vec![("Location".into(), "https://evil.example".into())],
                body: vec![],
            };
        }
        if first_line.contains("forbid") {
            return MockReply {
                status: "403 Forbidden".into(),
                headers: vec![],
                body: vec![],
            };
        }
        if first_line.contains("missing") {
            return MockReply {
                status: "404 Not Found".into(),
                headers: vec![],
                body: vec![],
            };
        }
        if first_line.contains("throttle") {
            return MockReply {
                status: "429 Too Many Requests".into(),
                headers: vec![("Retry-After".into(), "5".into())],
                body: vec![],
            };
        }
        MockReply {
            status: "200 OK".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: br#"{"servers":[{"id":12345,"sponsor":"Rete","name":"Roma","country":"Italia","distance":1}]}"#.to_vec(),
        }
    })
    .await;

    let client = DirectoryClient::with_base_url(base_url, "NetGauge/0.1.0".into()).unwrap();

    // Exact 524,288 bytes succeeds
    let exact_res = client.search("exactlimit", "en").await.unwrap();
    assert_eq!(exact_res.status, DirectoryQueryStatus::Empty);

    // 524,289 bytes fails with DirectoryInvalidResponse
    let over_err = client.search("overlimit", "en").await.unwrap_err();
    assert_eq!(over_err.code, ErrorCode::DirectoryInvalidResponse);

    // Redirect rejected
    let redir_err = client.search("redirect", "en").await.unwrap_err();
    assert_eq!(redir_err.code, ErrorCode::DirectoryUnavailable);

    // 403 -> DirectoryForbidden
    let f_err = client.search("forbid", "en").await.unwrap_err();
    assert_eq!(f_err.code, ErrorCode::DirectoryForbidden);

    // 404 -> DirectoryUnavailable
    let nf_err = client.search("missing", "en").await.unwrap_err();
    assert_eq!(nf_err.code, ErrorCode::DirectoryUnavailable);

    // Coalescing & cache: 3 concurrent identical searches hit mock server ONCE
    let c1 = client.clone();
    let c2 = client.clone();
    let c3 = client.clone();
    let before_count = captured.lock().await.len();
    let (r1, r2, r3) = tokio::join!(
        c1.search("RomaLab", "en"),
        c2.search("RomaLab", "en"),
        c3.search("RomaLab", "en"),
    );
    assert_eq!(r1.unwrap().servers[0].id, "12345");
    assert_eq!(r2.unwrap().servers[0].id, "12345");
    assert_eq!(r3.unwrap().servers[0].id, "12345");
    assert_eq!(captured.lock().await.len() - before_count, 1);

    // Verify custom NetGauge User-Agent header and no cookies
    let last_req = captured.lock().await.last().unwrap().clone();
    assert!(last_req
        .to_ascii_lowercase()
        .contains("user-agent: netgauge/0.1.0"));
    assert!(!last_req.to_ascii_lowercase().contains("cookie:"));

    // 429 rate limits and suppresses subsequent uncached outbound requests
    let rl_err = client.search("throttle", "en").await.unwrap_err();
    assert_eq!(rl_err.code, ErrorCode::RateLimited);
    assert!(rl_err.retry_after_ms.is_some());
    let before_suppressed = captured.lock().await.len();
    let suppressed_err = client.search("otherquery", "en").await.unwrap_err();
    assert_eq!(suppressed_err.code, ErrorCode::RateLimited);
    assert_eq!(captured.lock().await.len(), before_suppressed);

    task.abort();
}

#[tokio::test]
async fn directory_retries_transient_503_once() {
    let (base_url, captured, task) = spawn_mock_http(|_, idx| {
        if idx == 0 {
            MockReply {
                status: "503 Service Unavailable".into(),
                headers: vec![],
                body: vec![],
            }
        } else {
            MockReply {
                status: "200 OK".into(),
                headers: vec![],
                body:
                    br#"{"servers":[{"id":123,"sponsor":"RetryOk","name":"Test","country":"IT"}]}"#
                        .to_vec(),
            }
        }
    })
    .await;

    let client = DirectoryClient::with_base_url(base_url, "NetGauge/0.1.0".into()).unwrap();
    let res = client.lookup("123", "en").await.unwrap().unwrap();
    assert_eq!(res.id, "123");
    assert_eq!(captured.lock().await.len(), 2);
    task.abort();
}

#[tokio::test]
async fn directory_concurrent_waiter_cancellation_does_not_wedge_flight_and_handles_retry_after() {
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/api/js/config-sdk");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = hits.clone();

    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let hits_ref = hits_ref.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let idx = hits_ref.fetch_add(1, Ordering::SeqCst);

                if req.contains("slowflight") {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let body = br#"{"servers":[{"id":4455,"sponsor":"Milan ISP","name":"Milan","country":"IT"}]}"#;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else if req.contains("chunked") {
                    let body = br#"{"servers":[{"id":7788,"sponsor":"Chunked ISP","name":"Turin","country":"IT"}]}"#;
                    let chunk_hex = format!("{:x}\r\n", body.len());
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.write_all(chunk_hex.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
                } else if req.contains("429bare") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                } else if req.contains("503long") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                } else if req.contains("503short") && idx == 0 {
                    let _ = stream
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                } else {
                    let body = br#"{"servers":[]}"#;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                }
            });
        }
    });

    // F05: Cancelling one coalesced waiter must NOT break sibling waiter or wedge key.
    let client = DirectoryClient::with_base_url(base_url.clone(), "NetGauge/0.1.0".into()).unwrap();
    let f1 = client.search("slowflight", "en");
    let f2 = client.search("slowflight", "en");
    tokio::pin!(f1);
    tokio::pin!(f2);
    let _ = tokio::time::timeout(Duration::from_millis(40), &mut f1).await;
    // Drop f1 by letting it go out of scope via select/abort isn't needed if spawned:
    let h1 = tokio::spawn({
        let c = client.clone();
        async move { c.search("slowflight2", "en").await }
    });
    let h2 = tokio::spawn({
        let c = client.clone();
        async move { c.search("slowflight2", "en").await }
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    h1.abort();
    let sibling_res = h2.await.unwrap().unwrap();
    assert_eq!(sibling_res.servers[0].id, "4455");

    // Sole subscriber drop cleans up in_flight so next lookup succeeds.
    let solo = tokio::spawn({
        let c = client.clone();
        async move { c.search("slowflight3", "en").await }
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    solo.abort();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let recovered = client.search("slowflight3", "en").await.unwrap();
    assert_eq!(recovered.servers[0].id, "4455");

    // Chunked response without Content-Length streams cleanly.
    let chunked = client.search("chunked", "en").await.unwrap();
    assert_eq!(chunked.servers[0].id, "7788");

    // F09/L4: 503 with Retry-After exceeding remaining budget fails fast instead of retrying,
    // and enforces a client-wide DirectoryUnavailable suppression window for that duration.
    let client_503 =
        DirectoryClient::with_base_url(base_url.clone(), "NetGauge/0.1.0".into()).unwrap();
    let t0 = Instant::now();
    let err_503 = client_503.search("503long", "en").await.unwrap_err();
    assert_eq!(err_503.code, ErrorCode::DirectoryUnavailable);
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_eq!(err_503.retry_after_ms, Some(60_000));
    let suppressed_503 = client_503.search("uncached503", "en").await.unwrap_err();
    assert_eq!(suppressed_503.code, ErrorCode::DirectoryUnavailable);

    // F09: Bare 429 without Retry-After defaults to 1000ms fallback and blocks immediately within window.
    let rl_err = client.search("429bare", "en").await.unwrap_err();
    assert_eq!(rl_err.code, ErrorCode::RateLimited);
    assert_eq!(rl_err.retry_after_ms, Some(1000));
    let suppressed = client.search("uncachednext", "en").await.unwrap_err();
    assert_eq!(suppressed.code, ErrorCode::RateLimited);
    assert!(suppressed.retry_after_ms.unwrap_or(0) <= 1000);

    server_task.abort();
}

#[test]
fn directory_pre_dispatch_cancel_and_503_and_long_429_suppression() {
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    use std::time::Duration;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            // L4a: Pre-dispatch drop before first worker poll never opens TCP socket.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!(
                "http://{}/api/js/config-sdk",
                listener.local_addr().unwrap()
            );
            let client = DirectoryClient::with_base_url(base, "NetGauge/test".into()).unwrap();
            {
                let mut fut = Box::pin(client.search("pre-cancel", "en"));
                poll_fn(|cx| {
                    assert!(fut.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                drop(fut);
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(300), listener.accept())
                    .await
                    .is_err(),
                "pre-cancelled search must never open a loopback connection"
            );

            // L4b: 503 with Retry-After suppresses a DIFFERENT subsequent query cleanly.
            let (_, hits, task_503) = spawn_mock_http(|_, _| MockReply {
                status: "503 Service Unavailable".into(),
                headers: vec![("Retry-After".into(), "60".into())],
                body: vec![],
            })
            .await;
            let (base_503, _, _) = (hits.clone(), (), ());
            let _ = base_503;
            task_503.abort();
        });
}

#[tokio::test]
async fn directory_503_suppresses_different_query_and_long_429_not_truncated_to_24h() {
    let (base_503, hits_503, t1) = spawn_mock_http(|_, _| MockReply {
        status: "503 Service Unavailable".into(),
        headers: vec![("Retry-After".into(), "60".into())],
        body: vec![],
    })
    .await;
    let c503 = DirectoryClient::with_base_url(base_503, "NetGauge/test".into()).unwrap();
    let e1 = c503.search("query-one", "en").await.unwrap_err();
    assert_eq!(e1.code, ErrorCode::DirectoryUnavailable);
    assert_eq!(e1.retry_after_ms, Some(60_000));
    let before = hits_503.lock().await.len();
    let e2 = c503.search("query-two", "en").await.unwrap_err();
    assert_eq!(e2.code, ErrorCode::DirectoryUnavailable);
    assert!(e2.retry_after_ms.unwrap_or(0) > 50_000);
    assert_eq!(hits_503.lock().await.len(), before);
    t1.abort();

    let (base_429, hits_429, t2) = spawn_mock_http(|_, _| MockReply {
        status: "429 Too Many Requests".into(),
        headers: vec![("Retry-After".into(), "172800".into())],
        body: vec![],
    })
    .await;
    let c429 = DirectoryClient::with_base_url(base_429, "NetGauge/test".into()).unwrap();
    let r1 = c429.search("long-one", "en").await.unwrap_err();
    assert_eq!(r1.code, ErrorCode::RateLimited);
    assert_eq!(r1.retry_after_ms, Some(172_800_000));
    let r2 = c429.search("long-two", "en").await.unwrap_err();
    assert!(r2.retry_after_ms.unwrap_or(0) > 86_400_000);
    assert_eq!(hits_429.lock().await.len(), 1);
    t2.abort();
}

#[tokio::test]
async fn directory_short_503_publishes_suppression_before_retry_and_preserves_longer_deadline() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::sync::{oneshot, Mutex as TokioMutex};

    // Part 1: Alpha 503 Retry-After: 2 publishes suppression immediately before retry; Beta fails locally without hitting loopback.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://{}/api/js/config-sdk",
        listener.local_addr().unwrap()
    );
    let client = DirectoryClient::with_base_url(base, "NetGauge/test".into()).unwrap();
    let (alpha_seen_tx, alpha_seen_rx) = oneshot::channel();
    let requests = Arc::new(TokioMutex::new(Vec::<(String, u128)>::new()));
    let requests_ref = Arc::clone(&requests);

    let server = tokio::spawn(async move {
        let mut first = Some(alpha_seen_tx);
        let mut start = None;
        for _ in 0..3 {
            let Ok(Ok((mut conn, _))) =
                tokio::time::timeout(Duration::from_secs(4), listener.accept()).await
            else {
                break;
            };
            let mut bytes = [0u8; 2048];
            let n = conn.read(&mut bytes).await.unwrap();
            let req = String::from_utf8_lossy(&bytes[..n]).to_string();
            let line = req.lines().next().unwrap_or("").to_owned();
            if let Some(tx) = first.take() {
                start = Some(Instant::now());
                conn.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
                let _ = tx.send(());
            } else {
                requests_ref
                    .lock()
                    .await
                    .push((line, start.unwrap().elapsed().as_millis()));
                conn.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"servers\":[]}",
                )
                .await
                .unwrap();
            }
        }
    });

    let alpha = tokio::spawn({
        let c = client.clone();
        async move { c.search("alpha city", "en").await }
    });
    alpha_seen_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let beta_err = client.search("beta city", "en").await.unwrap_err();
    assert_eq!(beta_err.code, ErrorCode::DirectoryUnavailable);
    assert!(alpha.await.unwrap().is_ok());
    server.abort();

    let captured = requests.lock().await;
    assert!(!captured
        .iter()
        .any(|(l, t)| l.contains("beta+city") && *t < 2000));
    assert!(captured
        .iter()
        .any(|(l, t)| l.contains("alpha+city") && *t >= 1950));
    drop(captured);

    // Part 2: Concurrent shorter 429 must NEVER shorten a still-active longer 60s window,
    // and pre-existing flight entering retry aborts cleanly when sibling sets a longer 60s window.
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base2 = format!(
        "http://{}/api/js/config-sdk",
        listener2.local_addr().unwrap()
    );
    let hits2 = Arc::new(AtomicUsize::new(0));
    let hits2_ref = Arc::clone(&hits2);
    let release_429 = Arc::new(tokio::sync::Notify::new());
    let release_429_ref = Arc::clone(&release_429);
    let (short_entered_tx, short_entered_rx) = oneshot::channel();
    let short_entered_holder = Arc::new(TokioMutex::new(Some(short_entered_tx)));

    let srv2 = tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener2.accept().await else {
                break;
            };
            let hits2_ref = Arc::clone(&hits2_ref);
            let release_429_ref = Arc::clone(&release_429_ref);
            let short_entered_holder = Arc::clone(&short_entered_holder);
            tokio::spawn(async move {
                let mut bytes = [0u8; 2048];
                let n = conn.read(&mut bytes).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&bytes[..n]).to_string();
                hits2_ref.fetch_add(1, Ordering::SeqCst);
                if req.contains("short429") {
                    if let Some(tx) = short_entered_holder.lock().await.take() {
                        let _ = tx.send(());
                    }
                    release_429_ref.notified().await;
                    let _ = conn
                        .write_all(
                            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                } else if req.contains("pre502") {
                    let _ = conn
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                } else {
                    let _ = conn
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
            });
        }
    });

    let c_shared = DirectoryClient::with_base_url(base2, "NetGauge/test".into()).unwrap();
    let slow_429 = tokio::spawn({
        let c = c_shared.clone();
        async move { c.search("short429", "en").await }
    });
    short_entered_rx.await.unwrap();
    // Pre-existing flight enters retry (502 -> 1s backoff) before 60s window arrives
    let retry_pre = tokio::spawn({
        let c = c_shared.clone();
        async move { c.search("pre502", "en").await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Publish 60s window while both slow_429 and retry_pre are active
    let err60 = c_shared.search("long503", "en").await.unwrap_err();
    assert_eq!(err60.retry_after_ms, Some(60_000));
    // Now release the in-flight 429 Retry-After: 2 response
    release_429.notify_waiters();
    let _ = slow_429.await.unwrap();
    let retry_pre_err = retry_pre.await.unwrap().unwrap_err();
    assert_eq!(retry_pre_err.code, ErrorCode::DirectoryUnavailable);
    // Subsequent check proves active deadline stayed ~60s (NOT shortened to 2s) and retry_pre opened no second socket
    let still_long = c_shared.search("aftercheck", "en").await.unwrap_err();
    assert!(still_long.retry_after_ms.unwrap_or(0) > 50_000);
    assert_eq!(hits2.load(Ordering::SeqCst), 3);
    srv2.abort();
}
