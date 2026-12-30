mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::{TempDir, wait};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use unionid::{ProtocolRequest, ProtocolResponse};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TaskRow {
    id: i64,
    title: String,
}

struct RunningServer {
    child: Child,
    tcp_addr: Option<String>,
    http_addr: String,
}

impl RunningServer {
    fn start(args: &[&str], envs: &[(&str, &str)], expect_tcp: bool) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_unionid"));
        command
            .arg("server")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let expected_lines = if expect_tcp { 2 } else { 1 };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut lines = Vec::with_capacity(expected_lines);
            for _ in 0..expected_lines {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => lines.push(line),
                    Err(error) => {
                        let _ = tx.send(Err(error));
                        return;
                    }
                }
            }
            let _ = tx.send(Ok(lines));
        });
        let lines = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("server startup deadline")
            .unwrap();
        assert_eq!(
            lines.len(),
            expected_lines,
            "unexpected readiness output: {lines:?}"
        );
        let (tcp_addr, http_line) = if expect_tcp {
            let tcp = lines[0]
                .trim()
                .strip_prefix("unionid server listening on ")
                .expect("TCP readiness line")
                .to_owned();
            (Some(tcp), lines[1].trim())
        } else {
            (None, lines[0].trim())
        };
        let http_addr = http_line
            .strip_prefix("unionid HTTP server listening on http://")
            .expect("HTTP readiness line")
            .to_owned();
        Self {
            child,
            tcp_addr,
            http_addr,
        }
    }

    fn shutdown(&mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success(), "failed to send SIGTERM to server");
        wait(&mut self.child);
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn raw_http_request(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, payload) = text.split_once("\r\n\r\n").expect("HTTP response split");
    let status_line = head.lines().next().expect("HTTP status line");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code")
        .parse()
        .unwrap();
    (status_code, payload.to_owned())
}

async fn post_query(addr: &str, bearer: Option<&str>, request: &ProtocolRequest) -> (u16, String) {
    let mut headers = vec![("Content-Type", "application/json")];
    let auth_header;
    if let Some(token) = bearer {
        auth_header = format!("Bearer {token}");
        headers.push(("Authorization", auth_header.as_str()));
    }
    let encoded = serde_json::to_vec(request).unwrap();
    raw_http_request(addr, "POST", "/v1/query", &headers, &encoded).await
}

fn check_database(db: &std::path::Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_unionid"))
        .args(["check", "--db"])
        .arg(db)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "unionid check failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["backend"], "redb");
    assert!(
        report["versions"]["format"]
            .as_u64()
            .is_some_and(|format| format >= 10)
    );
}

#[tokio::test]
async fn cli_http_server_serves_health_queries_idempotency_and_releases_redb_on_shutdown() {
    let dir = TempDir::new();
    let db = dir.0.join("http-live.redb");
    let db_str = db.to_str().unwrap();

    let mut server = RunningServer::start(
        &[
            "--db",
            db_str,
            "--no-tcp",
            "--http-addr",
            "127.0.0.1:0",
            "--http-request-timeout-ms",
            "10000",
        ],
        &[],
        false,
    );

    let (status, health_body) =
        raw_http_request(&server.http_addr, "GET", "/v1/health", &[], &[]).await;
    assert_eq!(status, 200);
    let health: serde_json::Value = serde_json::from_str(&health_body).unwrap();
    assert_eq!(
        health,
        serde_json::json!({
            "version": 1,
            "ok": true,
            "read_only": false,
        })
    );

    // DDL
    let (status, ddl_body) = post_query(
        &server.http_addr,
        None,
        &ProtocolRequest::query(
            "ddl-1",
            "type Task =\n  id int\n  title text\ntable tasks Task\n  key id",
        ),
    )
    .await;
    assert_eq!(status, 200);
    let ddl_resp: ProtocolResponse = serde_json::from_str(&ddl_body).unwrap();
    assert!(ddl_resp.ok, "{}", ddl_resp.message);

    // Idempotent insert + replay
    let row = TaskRow {
        id: 42,
        title: "wasi-outbound-http".into(),
    };
    let insert_req = ProtocolRequest::query("insert-1", "insert tasks $row\nreturning")
        .with_serde_param("row", &row)
        .unwrap()
        .with_idempotency_key("task-42-create")
        .unwrap();
    let (status, first_body) = post_query(&server.http_addr, None, &insert_req).await;
    assert_eq!(status, 200);
    let first_resp: ProtocolResponse = serde_json::from_str(&first_body).unwrap();
    assert!(first_resp.ok, "{}", first_resp.message);
    assert!(!first_resp.idempotency.as_ref().unwrap().replayed);
    assert_eq!(
        first_resp.typed_rows::<TaskRow>().unwrap(),
        vec![row.clone()]
    );

    let mut replay_req = insert_req.clone();
    replay_req.request_id = "insert-1-retry".into();
    let (status, replay_body) = post_query(&server.http_addr, None, &replay_req).await;
    assert_eq!(status, 200);
    let replay_resp: ProtocolResponse = serde_json::from_str(&replay_body).unwrap();
    assert!(replay_resp.ok);
    assert!(replay_resp.idempotency.as_ref().unwrap().replayed);
    assert_eq!(
        replay_resp.typed_rows::<TaskRow>().unwrap(),
        vec![row.clone()]
    );

    // Query
    let (status, list_body) = post_query(
        &server.http_addr,
        None,
        &ProtocolRequest::query("list-1", "from tasks | sort id"),
    )
    .await;
    assert_eq!(status, 200);
    let list_resp: ProtocolResponse = serde_json::from_str(&list_body).unwrap();
    assert_eq!(
        list_resp.typed_rows::<TaskRow>().unwrap(),
        vec![row.clone()]
    );

    // Graceful SIGTERM must release the redb exclusive lock immediately
    server.shutdown();
    check_database(&db);

    // Reopen in --read-only mode and verify GET /v1/health reports read_only: true
    let mut ro_server = RunningServer::start(
        &[
            "--db",
            db_str,
            "--read-only",
            "--no-tcp",
            "--http-addr",
            "127.0.0.1:0",
        ],
        &[],
        false,
    );
    let (status, ro_health_body) =
        raw_http_request(&ro_server.http_addr, "GET", "/v1/health", &[], &[]).await;
    assert_eq!(status, 200);
    let ro_health: serde_json::Value = serde_json::from_str(&ro_health_body).unwrap();
    assert_eq!(
        ro_health,
        serde_json::json!({
            "version": 1,
            "ok": true,
            "read_only": true,
        })
    );

    let (status, ro_read_body) = post_query(
        &ro_server.http_addr,
        None,
        &ProtocolRequest::query("ro-read", "from tasks | sort id"),
    )
    .await;
    assert_eq!(status, 200);
    let ro_read: ProtocolResponse = serde_json::from_str(&ro_read_body).unwrap();
    assert_eq!(ro_read.typed_rows::<TaskRow>().unwrap(), vec![row]);

    let (status, ro_write_body) = post_query(
        &ro_server.http_addr,
        None,
        &ProtocolRequest::query("ro-write", "insert tasks {id = 99, title = \"blocked\"}"),
    )
    .await;
    assert_eq!(status, 200);
    let ro_write: ProtocolResponse = serde_json::from_str(&ro_write_body).unwrap();
    assert!(!ro_write.ok);
    assert_eq!(ro_write.error.unwrap().code, "E_READ_ONLY");

    ro_server.shutdown();
    check_database(&db);
}

#[tokio::test]
async fn cli_http_and_tcp_listeners_share_the_same_concurrent_engine() {
    let dir = TempDir::new();
    let db = dir.0.join("dual-protocol.redb");
    let db_str = db.to_str().unwrap();

    let mut server = RunningServer::start(
        &[
            "--db",
            db_str,
            "--addr",
            "127.0.0.1:0",
            "--http-addr",
            "127.0.0.1:0",
        ],
        &[],
        true,
    );
    let tcp_addr = server.tcp_addr.clone().unwrap();

    let (_, ddl_body) = post_query(
        &server.http_addr,
        None,
        &ProtocolRequest::query(
            "setup",
            "type Task =\n  id int\n  title text\ntable tasks Task\n  key id\ninsert tasks {id = 1, title = \"from-http\"}",
        ),
    )
    .await;
    let ddl_resp: ProtocolResponse = serde_json::from_str(&ddl_body).unwrap();
    assert!(ddl_resp.ok);

    // TCP CLI immediately observes the HTTP commit and writes a second row
    let tcp_write = Command::new(env!("CARGO_BIN_EXE_unionid"))
        .args([
            "cli",
            "--addr",
            &tcp_addr,
            "--query",
            "insert tasks {id = 2, title = \"from-tcp\"}",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(tcp_write.status.success());

    // HTTP immediately observes both commits
    let (_, list_body) = post_query(
        &server.http_addr,
        None,
        &ProtocolRequest::query("read-both", "from tasks | sort id"),
    )
    .await;
    let list_resp: ProtocolResponse = serde_json::from_str(&list_body).unwrap();
    assert_eq!(
        list_resp.typed_rows::<TaskRow>().unwrap(),
        vec![
            TaskRow {
                id: 1,
                title: "from-http".into(),
            },
            TaskRow {
                id: 2,
                title: "from-tcp".into(),
            },
        ]
    );

    server.shutdown();
    check_database(&db);
}

#[tokio::test]
async fn cli_http_auth_token_env_enforces_bearer_token_and_fails_closed() {
    let dir = TempDir::new();
    let untouched_db = dir.0.join("must-not-open.redb");

    // 1. Fail-closed startup checks: database must not be created or locked
    for (args, envs, label) in [
        (
            vec![
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--http-auth-token-env",
                "UNIONID_TEST_MISSING_AUTH_ENV",
            ],
            vec![],
            "missing env var",
        ),
        (
            vec![
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--http-auth-token-env",
                "UNIONID_TEST_EMPTY_AUTH_ENV",
            ],
            vec![("UNIONID_TEST_EMPTY_AUTH_ENV", "")],
            "empty env var",
        ),
        (
            vec![
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--http-auth-token-env",
                "UNIONID_TEST_WHITESPACE_AUTH_ENV",
            ],
            vec![("UNIONID_TEST_WHITESPACE_AUTH_ENV", "bad token")],
            "whitespace token",
        ),
        (
            vec!["--no-tcp", "--http-addr", "0.0.0.0:0"],
            vec![],
            "non-loopback without auth env",
        ),
        (
            vec![
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--http-request-timeout-ms",
                "0",
            ],
            vec![],
            "zero timeout",
        ),
        (
            vec![
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--http-request-timeout-ms",
                "25001",
            ],
            vec![],
            "timeout above 25s bound",
        ),
        (vec!["--no-tcp"], vec![], "--no-tcp without --http-addr"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_unionid"));
        cmd.arg("server").arg("--db").arg(&untouched_db).args(&args);
        cmd.env_remove("UNIONID_TEST_MISSING_AUTH_ENV");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let output = cmd.output().unwrap();
        assert!(!output.status.success(), "unexpectedly accepted {label}");
        assert_eq!(output.status.code(), Some(2), "expected exit 2 for {label}");
        assert!(
            !untouched_db.exists(),
            "database created before failing closed on {label}"
        );
    }

    // 2. Live authenticated server
    let auth_db = dir.0.join("authed.redb");
    let secret = "tok_live_unionid_phase2a_99887766";
    let mut server = RunningServer::start(
        &[
            "--db",
            auth_db.to_str().unwrap(),
            "--no-tcp",
            "--http-addr",
            "127.0.0.1:0",
            "--http-auth-token-env",
            "UNIONID_TEST_HTTP_TOKEN",
        ],
        &[("UNIONID_TEST_HTTP_TOKEN", secret)],
        false,
    );

    // Missing token -> 401
    let (status, missing_body) =
        raw_http_request(&server.http_addr, "GET", "/v1/health", &[], &[]).await;
    assert_eq!(status, 401);
    assert!(!missing_body.contains(secret));
    let missing_json: serde_json::Value = serde_json::from_str(&missing_body).unwrap();
    assert_eq!(missing_json["error"]["code"], "E_UNAUTHORIZED");

    // Wrong token -> 401
    let wrong = "tok_wrong_attempt_112233";
    let (status, wrong_body) = post_query(
        &server.http_addr,
        Some(wrong),
        &ProtocolRequest::query("unauth-q", ".tables"),
    )
    .await;
    assert_eq!(status, 401);
    assert!(!wrong_body.contains(secret));
    assert!(!wrong_body.contains(wrong));

    // Valid token -> 200 on both health and query
    let (status, ok_health) = raw_http_request(
        &server.http_addr,
        "GET",
        "/v1/health",
        &[("Authorization", &format!("Bearer {secret}"))],
        &[],
    )
    .await;
    assert_eq!(status, 200);
    let health_json: serde_json::Value = serde_json::from_str(&ok_health).unwrap();
    assert_eq!(health_json["ok"], true);

    let (status, ok_query) = post_query(
        &server.http_addr,
        Some(secret),
        &ProtocolRequest::query(
            "authed-write",
            "type Item =\n  id int\ntable items Item\n  key id\ninsert items {id = 7}\nfrom items",
        ),
    )
    .await;
    assert_eq!(status, 200);
    let query_resp: ProtocolResponse = serde_json::from_str(&ok_query).unwrap();
    assert!(query_resp.ok, "{}", query_resp.message);
    assert_eq!(query_resp.rows.len(), 1);

    server.shutdown();
    check_database(&auth_db);
}

#[tokio::test]
async fn cli_multi_db_dir_mode_routes_tokens_evicts_idle_and_fails_closed() {
    let dir = TempDir::new();
    let db_dir = dir.0.join("dbs");
    let bad_tokens_file = dir.0.join("bad-tokens.txt");
    std::fs::write(&bad_tokens_file, "../escape=tok_escape\n").unwrap();

    // 1. Fail-closed startup checks
    for (args, envs, label) in [
        (
            vec![
                "--db-dir",
                db_dir.to_str().unwrap(),
                "--http-addr",
                "127.0.0.1:0",
                "--tokens-file",
                bad_tokens_file.to_str().unwrap(),
            ],
            vec![],
            "--db-dir without --no-tcp",
        ),
        (
            vec![
                "--db-dir",
                db_dir.to_str().unwrap(),
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
            ],
            vec![],
            "--db-dir without tokens",
        ),
        (
            vec![
                "--db-dir",
                db_dir.to_str().unwrap(),
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--tokens-file",
                bad_tokens_file.to_str().unwrap(),
            ],
            vec![],
            "path traversal in --tokens-file",
        ),
        (
            vec![
                "--db-dir",
                db_dir.to_str().unwrap(),
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--tokens-env",
                "UNIONID_TEST_MISSING_MULTI_TOKENS",
            ],
            vec![],
            "missing --tokens-env",
        ),
        (
            vec![
                "--db-dir",
                db_dir.to_str().unwrap(),
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--tokens-env",
                "UNIONID_TEST_MULTI_TOKENS",
                "--redb-cache-mb",
                "0",
            ],
            vec![("UNIONID_TEST_MULTI_TOKENS", "pumila=tok_p1")],
            "zero --redb-cache-mb",
        ),
        (
            vec![
                "--db-dir",
                db_dir.to_str().unwrap(),
                "--no-tcp",
                "--http-addr",
                "127.0.0.1:0",
                "--tokens-env",
                "UNIONID_TEST_MULTI_TOKENS",
                "--worker-threads",
                "0",
            ],
            vec![("UNIONID_TEST_MULTI_TOKENS", "pumila=tok_p1")],
            "zero --worker-threads",
        ),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_unionid"));
        cmd.arg("server").args(&args);
        cmd.env_remove("UNIONID_TEST_MISSING_MULTI_TOKENS");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let output = cmd.output().unwrap();
        assert!(!output.status.success(), "unexpectedly accepted {label}");
        assert_eq!(output.status.code(), Some(2), "expected exit 2 for {label}");
    }

    // 2. Live multi-DB hub with --tokens-file, --idle-close-secs 1, --redb-cache-mb 4, --worker-threads 2
    let tokens_file = dir.0.join("tokens.txt");
    let tok_pumila = "tok_pumila_hub_111111";
    let tok_timegrass = "tok_timegrass_hub_222222";
    std::fs::write(
        &tokens_file,
        format!("# hub tokens\npumila={tok_pumila}\ntimegrass={tok_timegrass}\n"),
    )
    .unwrap();

    let mut server = RunningServer::start(
        &[
            "--db-dir",
            db_dir.to_str().unwrap(),
            "--tokens-file",
            tokens_file.to_str().unwrap(),
            "--no-tcp",
            "--http-addr",
            "127.0.0.1:0",
            "--idle-close-secs",
            "1",
            "--redb-cache-mb",
            "4",
            "--worker-threads",
            "2",
        ],
        &[],
        false,
    );

    // Unauthenticated /health -> 401
    let (status, _) = raw_http_request(&server.http_addr, "GET", "/health", &[], &[]).await;
    assert_eq!(status, 401);

    // Authenticated /health -> 200 without opening any DB
    let (status, health_body) = raw_http_request(
        &server.http_addr,
        "GET",
        "/health",
        &[("Authorization", &format!("Bearer {tok_pumila}"))],
        &[],
    )
    .await;
    assert_eq!(status, 200);
    let health: serde_json::Value = serde_json::from_str(&health_body).unwrap();
    assert_eq!(
        health,
        serde_json::json!({
            "version": 1,
            "ok": true,
            "db": "pumila",
            "read_only": false,
            "open_dbs": 0,
            "idle_dbs": 2,
        })
    );

    // Write isolated data into pumila and timegrass
    let ddl = "type Task =\n  id int\n  title text\ntable tasks Task\n  key id";
    for (tok, title) in [(tok_pumila, "pumila-row"), (tok_timegrass, "timegrass-row")] {
        let (status, body) = post_query(
            &server.http_addr,
            Some(tok),
            &ProtocolRequest::query(
                "init",
                format!("{ddl}\ninsert tasks {{id = 1, title = \"{title}\"}}"),
            ),
        )
        .await;
        assert_eq!(status, 200);
        let resp: ProtocolResponse = serde_json::from_str(&body).unwrap();
        assert!(resp.ok, "{}", resp.message);
    }

    // Verify isolation
    let (status, p_body) = post_query(
        &server.http_addr,
        Some(tok_pumila),
        &ProtocolRequest::query("read-p", "from tasks"),
    )
    .await;
    assert_eq!(status, 200);
    let p_rows = serde_json::from_str::<ProtocolResponse>(&p_body)
        .unwrap()
        .typed_rows::<TaskRow>()
        .unwrap();
    assert_eq!(
        p_rows,
        vec![TaskRow {
            id: 1,
            title: "pumila-row".into(),
        }]
    );

    // Wait for idle auto-close
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (status, h_body) = raw_http_request(
            &server.http_addr,
            "GET",
            "/v1/health",
            &[("Authorization", &format!("Bearer {tok_pumila}"))],
            &[],
        )
        .await;
        assert_eq!(status, 200);
        let h: serde_json::Value = serde_json::from_str(&h_body).unwrap();
        if h["open_dbs"] == 0 {
            assert_eq!(h["idle_dbs"], 2);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "idle DBs did not auto-close: {h}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Transparent reopen after idle close + measure cold vs warm HTTP latency
    let cold_started = std::time::Instant::now();
    let (status, reopen_body) = post_query(
        &server.http_addr,
        Some(tok_timegrass),
        &ProtocolRequest::query("reopen-tg", "from tasks"),
    )
    .await;
    let cold_ms = cold_started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(status, 200);
    let tg_rows = serde_json::from_str::<ProtocolResponse>(&reopen_body)
        .unwrap()
        .typed_rows::<TaskRow>()
        .unwrap();
    assert_eq!(
        tg_rows,
        vec![TaskRow {
            id: 1,
            title: "timegrass-row".into(),
        }]
    );

    let warm_started = std::time::Instant::now();
    for i in 0..10_u32 {
        let (status, body) = post_query(
            &server.http_addr,
            Some(tok_timegrass),
            &ProtocolRequest::query(format!("warm-tg-{i}"), "from tasks"),
        )
        .await;
        assert_eq!(status, 200);
        let resp: ProtocolResponse = serde_json::from_str(&body).unwrap();
        assert!(resp.ok);
    }
    let warm_avg_ms = warm_started.elapsed().as_secs_f64() * 1000.0 / 10.0;
    eprintln!(
        "[cli multi-db HTTP benchmark] cold_reopen={cold_ms:.2}ms warm_query_avg={warm_avg_ms:.2}ms"
    );

    server.shutdown();
    check_database(&db_dir.join("pumila.redb"));
    check_database(&db_dir.join("timegrass.redb"));

    // 3. Reopen in --read-only mode using --tokens-env
    let mut ro_server = RunningServer::start(
        &[
            "--db-dir",
            db_dir.to_str().unwrap(),
            "--tokens-env",
            "UNIONID_HUB_TOKENS",
            "--read-only",
            "--no-tcp",
            "--http-addr",
            "127.0.0.1:0",
            "--idle-close-secs",
            "0",
        ],
        &[(
            "UNIONID_HUB_TOKENS",
            &format!("pumila={tok_pumila},timegrass={tok_timegrass}"),
        )],
        false,
    );
    let (status, ro_health) = raw_http_request(
        &ro_server.http_addr,
        "GET",
        "/health",
        &[("Authorization", &format!("Bearer {tok_pumila}"))],
        &[],
    )
    .await;
    assert_eq!(status, 200);
    let ro_health_json: serde_json::Value = serde_json::from_str(&ro_health).unwrap();
    assert_eq!(ro_health_json["read_only"], true);

    let (status, ro_write) = post_query(
        &ro_server.http_addr,
        Some(tok_pumila),
        &ProtocolRequest::query("ro-write", "insert tasks {id = 2, title = \"blocked\"}"),
    )
    .await;
    assert_eq!(status, 200);
    let ro_write_resp: ProtocolResponse = serde_json::from_str(&ro_write).unwrap();
    assert!(!ro_write_resp.ok);
    assert_eq!(ro_write_resp.error.unwrap().code, "E_READ_ONLY");

    ro_server.shutdown();
    check_database(&db_dir.join("pumila.redb"));
    check_database(&db_dir.join("timegrass.redb"));
}

#[tokio::test]
async fn cli_multi_db_admin_cow_fork_and_offline_clone_command() {
    let dir = TempDir::new();
    let db_dir = dir.0.join("dbs");
    let tok_app = "tok_app_prod_1234";
    let tok_admin = "tok_admin_ops_9876";

    let mut server = RunningServer::start(
        &[
            "--db-dir",
            db_dir.to_str().unwrap(),
            "--tokens-env",
            "UNIONID_TEST_TOKENS",
            "--admin-token-env",
            "UNIONID_TEST_ADMIN_TOKEN",
            "--no-tcp",
            "--http-addr",
            "127.0.0.1:0",
            "--idle-close-secs",
            "0",
        ],
        &[
            ("UNIONID_TEST_TOKENS", &format!("app={tok_app}")),
            ("UNIONID_TEST_ADMIN_TOKEN", tok_admin),
        ],
        false,
    );

    // Seed `app`.
    let (status, seed_body) = post_query(
        &server.http_addr,
        Some(tok_app),
        &ProtocolRequest::query(
            "seed",
            "type Task =\n  id int\n  title text\ntable tasks Task\n  key id\ninsert tasks { id: 1, title: \"main\" }",
        ),
    )
    .await;
    assert_eq!(status, 200);
    let seed_resp: ProtocolResponse = serde_json::from_str(&seed_body).unwrap();
    assert!(seed_resp.ok, "{}", seed_resp.message);

    // Fork `app` -> `app_pr_7` via admin API.
    let fork_payload = serde_json::to_vec(&serde_json::json!({
        "source": "app",
        "target": "app_pr_7",
    }))
    .unwrap();
    let (status, fork_body) = raw_http_request(
        &server.http_addr,
        "POST",
        "/v1/admin/dbs/fork",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &format!("Bearer {tok_admin}")),
        ],
        &fork_payload,
    )
    .await;
    assert_eq!(status, 201, "fork response: {fork_body}");
    let fork_json: serde_json::Value = serde_json::from_str(&fork_body).unwrap();
    let fork_token = fork_json["token"].as_str().unwrap().to_owned();
    assert!(fork_token.starts_with("uid_fork_"));

    // Mutate `app_pr_7` and verify `app` stays unchanged.
    let (status, pr_body) = post_query(
        &server.http_addr,
        Some(&fork_token),
        &ProtocolRequest::query(
            "pr-write",
            "insert tasks { id: 2, title: \"preview\" }\nfrom tasks | sort id",
        ),
    )
    .await;
    assert_eq!(status, 200);
    let pr_resp: ProtocolResponse = serde_json::from_str(&pr_body).unwrap();
    assert!(pr_resp.ok, "{}", pr_resp.message);
    assert_eq!(pr_resp.rows.len(), 2);

    let (status, main_body) = post_query(
        &server.http_addr,
        Some(tok_app),
        &ProtocolRequest::query("main-check", "from tasks | sort id"),
    )
    .await;
    assert_eq!(status, 200);
    let main_resp: ProtocolResponse = serde_json::from_str(&main_body).unwrap();
    assert!(main_resp.ok);
    assert_eq!(main_resp.rows.len(), 1);

    // Delete `app_pr_7` via admin API.
    let (status, del_body) = raw_http_request(
        &server.http_addr,
        "DELETE",
        "/v1/admin/dbs/app_pr_7",
        &[("Authorization", &format!("Bearer {tok_admin}"))],
        &[],
    )
    .await;
    assert_eq!(status, 200, "delete response: {del_body}");
    assert!(!db_dir.join("app_pr_7.redb").exists());

    server.shutdown();
    check_database(&db_dir.join("app.redb"));

    // Exercise offline `unionid clone` CLI subcommand.
    let offline_clone = dir.0.join("app-offline-clone.redb");
    let output = Command::new(env!("CARGO_BIN_EXE_unionid"))
        .args([
            "clone",
            "--source",
            db_dir.join("app.redb").to_str().unwrap(),
            "--target",
            offline_clone.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "unionid clone failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["bytes"].as_u64().unwrap() > 0);
    #[cfg(target_os = "macos")]
    assert_eq!(report["mode"], "reflink");
    check_database(&offline_clone);
}
