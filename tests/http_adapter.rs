use std::pin::Pin;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request as HttpRequest, StatusCode};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use tower::ServiceExt;
use unionid::asynchronous::http::{self, Config};
use unionid::protocol::PRODUCTION_VERSION;
use unionid::scalars::Uuid;
use unionid::stream::{self, Frame};
use unionid::{ConcurrentEngine, Engine, PageSpec, ProtocolRequest, ProtocolResponse};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Item {
    id: i64,
    label: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct NativeItem {
    id: i64,
    token: Uuid,
}

async fn post_json<T: Serialize>(
    app: &axum::Router,
    path: &str,
    value: &T,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            HttpRequest::post(path)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(value).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn query(app: &axum::Router, request: ProtocolRequest) -> ProtocolResponse {
    let response = post_json(app, http::QUERY_PATH, &request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn official_http_adapter_runs_typed_mutations_and_pages() {
    let app = http::router(ConcurrentEngine::new(Engine::memory()), Config::default());
    let setup = query(
        &app,
        ProtocolRequest::query(
            "setup",
            "type Item =\n  id int\n  label text\ntable items Item\n  key id",
        ),
    )
    .await;
    assert!(setup.ok, "{}", setup.message);

    let values = vec![
        Item {
            id: 1,
            label: "a".into(),
        },
        Item {
            id: 2,
            label: "b".into(),
        },
        Item {
            id: 3,
            label: "c".into(),
        },
    ];
    let insert = ProtocolRequest::query("insert", "insert many items $rows\nreturning")
        .with_serde_param("rows", &values)
        .unwrap()
        .with_idempotency_key("http-items")
        .unwrap();
    let inserted = query(&app, insert).await;
    assert_eq!(inserted.typed_rows::<Item>().unwrap(), values);

    let first = query(
        &app,
        ProtocolRequest::query("page-1", "from items\nsort id").with_page(PageSpec::forward(2)),
    )
    .await
    .typed_page::<Item>()
    .unwrap();
    assert_eq!(first.rows, values[..2]);

    let second = query(
        &app,
        ProtocolRequest::query("page-2", "from items\nsort id")
            .with_page(first.page.next_page().unwrap()),
    )
    .await
    .typed_page::<Item>()
    .unwrap();
    assert_eq!(second.rows, values[2..]);
    assert!(second.page.next_page().is_none());

    let token = Uuid::from_bytes([7; 16]);
    let native_query = "from items\nderive token = $token\nsort id\nselect { id, token }";
    let version_one = ProtocolRequest::query("native-v1", native_query)
        .with_serde_param("token", &token)
        .unwrap();
    let rejected = query(&app, version_one).await;
    assert_eq!(rejected.error.unwrap().code, "E_PROTOCOL_TYPE");

    let version_two = ProtocolRequest::query("native-v2", native_query)
        .with_version(PRODUCTION_VERSION)
        .unwrap()
        .with_serde_param("token", &token)
        .unwrap();
    let native = query(&app, version_two)
        .await
        .typed_rows::<NativeItem>()
        .unwrap();
    assert_eq!(native.len(), values.len());
    assert!(native.iter().all(|row| row.token == token));
}

#[tokio::test]
async fn official_http_stream_can_be_cancelled_after_accepted() {
    let app = http::router(ConcurrentEngine::new(Engine::memory()), Config::default());
    assert!(
        query(
            &app,
            ProtocolRequest::query(
                "setup",
                "type Item =\n  id int\n  label text\ntable items Item\n  key id"
            ),
        )
        .await
        .ok
    );

    let response = post_json(
        &app,
        http::STREAM_PATH,
        &stream::Request::Query {
            stream_version: stream::VERSION,
            request: ProtocolRequest::query("stream", "from items\nsort id"),
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let accepted = std::future::poll_fn(|context| Pin::new(&mut body).poll_next(context))
        .await
        .unwrap()
        .unwrap();
    let accepted: Frame = serde_json::from_slice(&accepted).unwrap();
    let operation_id = match accepted {
        Frame::Accepted { operation_id, .. } => operation_id,
        frame => panic!("expected accepted frame, got {frame:?}"),
    };

    let cancelled = post_json(
        &app,
        http::CANCEL_PATH,
        &stream::Request::Cancel {
            stream_version: stream::VERSION,
            request_id: "cancel".into(),
            operation_id: operation_id.clone(),
        },
    )
    .await;
    let cancelled = to_bytes(cancelled.into_body(), 1024 * 1024).await.unwrap();
    let cancelled: stream::CancelResponse = serde_json::from_slice(&cancelled).unwrap();
    assert!(cancelled.ok);

    let mut terminal = None;
    while let Some(chunk) =
        std::future::poll_fn(|context| Pin::new(&mut body).poll_next(context)).await
    {
        let frame: Frame = serde_json::from_slice(&chunk.unwrap()).unwrap();
        if matches!(frame, Frame::Complete { .. } | Frame::Error { .. }) {
            terminal = Some(frame);
            break;
        }
    }
    assert!(matches!(
        terminal,
        Some(Frame::Error { operation_id: ref id, ref error, .. })
            if id == &operation_id && error.code == "E_CANCELLED"
    ));
}

#[tokio::test]
async fn official_http_adapter_preserves_deadline_errors() {
    let mut engine = Engine::memory();
    assert!(
        engine
            .execute("type Item =\n  id int\n  label text\ntable items Item\n  key id")
            .ok
    );
    let app = http::router(
        ConcurrentEngine::new(engine),
        Config {
            request_timeout: Duration::ZERO,
        },
    );
    let response = query(&app, ProtocolRequest::query("expired", "from items")).await;
    assert!(!response.ok);
    assert_eq!(response.error.unwrap().code, "E_TIMEOUT");
    assert!(response.page.is_none());
}

#[tokio::test]
async fn http_guard_failure_rolls_back_and_success_replays_summaries() {
    let app = http::router(ConcurrentEngine::new(Engine::memory()), Config::default());
    assert!(query(&app, ProtocolRequest::query("setup",
        "struct Account {id: int, balance: int}\ntable accounts: Account {key id}\ninsert many accounts [{id: 1, balance: 100}, {id: 2, balance: 0}]")).await.ok);
    let failed = query(&app, ProtocolRequest::query("failed",
        "update accounts | filter id == 1 | set balance = 50\nexpect affected == 1\nupdate accounts | filter id == 99 | set balance = 50\nexpect affected == 1")).await;
    assert_eq!(failed.error.unwrap().statement_index, Some(4));
    assert!(failed.statements.is_empty());
    assert_eq!(
        query(
            &app,
            ProtocolRequest::query("unchanged", "from accounts | filter balance == 100")
        )
        .await
        .rows
        .len(),
        1
    );
    let request = ProtocolRequest::query("guarded", "update accounts | filter id == 1 | set balance = balance - 10\nreturning {id, balance}\nexpect affected == 1")
        .with_idempotency_key("http-guard").unwrap();
    let first = query(&app, request.clone()).await;
    assert!(first.ok, "{}", first.message);
    assert_eq!(first.statements.len(), 2);
    assert_eq!(first.affected_rows, Some(1));
    let replay = query(&app, request).await;
    assert_eq!(replay.statements, first.statements);
    assert_eq!(
        serde_json::to_value(replay.rows).unwrap(),
        serde_json::to_value(first.rows).unwrap()
    );
}

#[tokio::test]
async fn official_http_health_endpoint_reports_read_only_boundary_without_business_data() {
    let writable = http::router(ConcurrentEngine::new(Engine::memory()), Config::default());
    let response = writable
        .oneshot(
            HttpRequest::get(http::HEALTH_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "version": 1,
            "ok": true,
            "read_only": false,
        })
    );

    let read_only = http::router(
        ConcurrentEngine::new(Engine::memory().with_read_only(true)),
        Config::default(),
    );
    let response = read_only
        .oneshot(
            HttpRequest::get(http::HEALTH_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "version": 1,
            "ok": true,
            "read_only": true,
        })
    );
}

#[tokio::test]
async fn bearer_auth_middleware_guards_every_route_and_redacts_secrets() {
    assert!(http::BearerAuth::new("").is_err());
    assert!(http::BearerAuth::new("contains space").is_err());
    assert!(http::BearerAuth::new("contains\nnewline").is_err());

    let secret = "super-secret-wasi-token-918273";
    let auth = http::BearerAuth::new(secret).unwrap();
    let debug = format!("{auth:?}");
    assert!(debug.contains("[redacted]"));
    assert!(!debug.contains(secret));

    let app = http::router_with_bearer_auth(
        ConcurrentEngine::new(Engine::memory()),
        Config::default(),
        auth,
    );

    // Missing header -> 401
    let missing = app
        .clone()
        .oneshot(
            HttpRequest::get(http::HEALTH_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(missing.headers().get("www-authenticate").unwrap(), "Bearer");
    let missing_bytes = to_bytes(missing.into_body(), 4096).await.unwrap();
    let missing_json: serde_json::Value = serde_json::from_slice(&missing_bytes).unwrap();
    assert_eq!(missing_json["ok"], false);
    assert_eq!(missing_json["error"]["code"], "E_UNAUTHORIZED");

    // Wrong token -> 401 and never echoes candidate or secret
    let wrong_candidate = "wrong-token-probe-value";
    let wrong = app
        .clone()
        .oneshot(
            HttpRequest::post(http::QUERY_PATH)
                .header("authorization", format!("Bearer {wrong_candidate}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&ProtocolRequest::query("probe", ".tables")).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let wrong_text =
        String::from_utf8(to_bytes(wrong.into_body(), 4096).await.unwrap().to_vec()).unwrap();
    assert!(!wrong_text.contains(secret));
    assert!(!wrong_text.contains(wrong_candidate));

    // Duplicate Authorization headers -> 401
    let duplicate = app
        .clone()
        .oneshot(
            HttpRequest::get(http::HEALTH_PATH)
                .header("authorization", format!("Bearer {secret}"))
                .header("authorization", format!("Bearer {secret}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::UNAUTHORIZED);

    // Valid Bearer token (including case-insensitive scheme) -> 200
    for header_value in [format!("Bearer {secret}"), format!("bearer {secret}")] {
        let ok = app
            .clone()
            .oneshot(
                HttpRequest::get(http::HEALTH_PATH)
                    .header("authorization", header_value)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    }
}

fn temp_test_dir(prefix: &str) -> std::path::PathBuf {
    let mut nonce = [0_u8; 8];
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    for (i, byte) in nonce.iter_mut().enumerate() {
        *byte = ((nanos >> ((i % 8) * 8)) as u8) ^ (i as u8).wrapping_mul(31);
    }
    let hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("unionid-{prefix}-{pid}-{hex}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn post_json_authed<T: Serialize>(
    app: &axum::Router,
    path: &str,
    token: &str,
    value: &T,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            HttpRequest::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(value).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[test]
fn multi_db_token_router_validates_names_rejects_traversal_and_redacts_secrets() {
    use unionid::asynchronous::multi_db::{TokenRouter, validate_db_name};

    for bad in [
        "",
        ".",
        "..",
        "../etc",
        "a/b",
        "a\\b",
        "app.redb",
        "has space",
        "bad\nname",
        &"a".repeat(129),
    ] {
        assert!(validate_db_name(bad).is_err(), "must reject '{bad}'");
    }
    for good in ["pumila", "timegrass", "app-01", "app_02", "A1_b-2"] {
        assert!(validate_db_name(good).is_ok(), "must accept '{good}'");
    }

    assert!(TokenRouter::parse_lines("").is_err());
    assert!(TokenRouter::parse_lines("# comment only\n\n").is_err());
    assert!(TokenRouter::parse_lines("missing_equals").is_err());
    assert!(TokenRouter::parse_lines("../escape=tok_1").is_err());
    assert!(TokenRouter::parse_lines("a=dup_tok\nb=dup_tok\n").is_err());
    assert!(TokenRouter::parse_lines("a=bad token\n").is_err());

    let router = TokenRouter::parse_lines(
        "# per-db tokens\npumila = tok_pumila_abc==\n\ntimegrass = tok_timegrass_xyz\n",
    )
    .unwrap();
    assert_eq!(router.db_names(), &["pumila", "timegrass"]);
    assert_eq!(
        router.resolve_token("tok_pumila_abc==").as_deref(),
        Some("pumila")
    );
    assert_eq!(
        router.resolve_token("tok_timegrass_xyz").as_deref(),
        Some("timegrass")
    );
    assert_eq!(router.resolve_token("tok_unknown"), None);

    let debug = format!("{router:?}");
    assert!(debug.contains("[redacted]"));
    assert!(!debug.contains("tok_pumila_abc=="));
    assert!(!debug.contains("tok_timegrass_xyz"));

    let env_router =
        TokenRouter::parse_env_value("alpha=tok_a1, beta=tok_b2\ngamma=tok_g3").unwrap();
    assert_eq!(env_router.db_names(), &["alpha", "beta", "gamma"]);
    assert_eq!(env_router.resolve_token("tok_b2").as_deref(), Some("beta"));

    // Dynamic token registration and revocation.
    env_router.register_token("preview_1", "tok_p1").unwrap();
    assert_eq!(
        env_router.resolve_token("tok_p1").as_deref(),
        Some("preview_1")
    );
    assert!(env_router.register_token("preview_2", "tok_p1").is_err());
    assert_eq!(env_router.remove_db("preview_1"), 1);
    assert_eq!(env_router.resolve_token("tok_p1"), None);
    assert!(!env_router.db_names().iter().any(|name| name == "preview_1"));
}

#[tokio::test]
async fn multi_db_router_enforces_strict_isolation_lazy_open_idle_close_and_concurrency() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;
    use unionid::asynchronous::multi_db::{self, MultiDbConfig, MultiDbPool, TokenRouter};

    let dir = temp_test_dir("multi-db-adapter");
    let tok_alpha = "tok_alpha_secret_1111";
    let tok_beta = "tok_beta_secret_2222";
    let token_router = TokenRouter::from_pairs([("alpha", tok_alpha), ("beta", tok_beta)]).unwrap();
    let pool = MultiDbPool::new(
        MultiDbConfig {
            db_dir: dir.clone(),
            read_only: false,
            idle_close: Some(Duration::from_secs(1)),
            redb_cache_bytes: 4 * 1024 * 1024,
        },
        &token_router.db_names(),
    )
    .unwrap();

    let shutdown = Arc::new(AtomicBool::new(false));
    let reaper = pool.spawn_reaper(Arc::clone(&shutdown)).unwrap();
    let app = multi_db::router(
        pool.clone(),
        Config::default(),
        token_router,
        Some(Arc::clone(&shutdown)),
    );

    // 1. Missing and invalid tokens -> 401 without echoing secrets
    let unauth = app
        .clone()
        .oneshot(
            HttpRequest::get(multi_db::LEGACY_HEALTH_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let wrong = app
        .clone()
        .oneshot(
            HttpRequest::get(http::HEALTH_PATH)
                .header("authorization", "Bearer wrong_probe_token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let wrong_text =
        String::from_utf8(to_bytes(wrong.into_body(), 4096).await.unwrap().to_vec()).unwrap();
    assert!(!wrong_text.contains(tok_alpha));
    assert!(!wrong_text.contains("wrong_probe_token"));

    // 2. GET /health and GET /v1/health do not wake idle DBs
    for health_path in [multi_db::LEGACY_HEALTH_PATH, http::HEALTH_PATH] {
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::get(health_path)
                    .header("authorization", format!("Bearer {tok_alpha}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "version": 1,
                "ok": true,
                "db": "alpha",
                "read_only": false,
                "open_dbs": 0,
                "idle_dbs": 2,
            })
        );
    }
    assert!(!pool.is_open("alpha"));
    assert!(!pool.is_open("beta"));

    // 3. First query lazily opens alpha only
    let ddl = "type Item =\n  id int\n  label text\ntable items Item\n  key id";
    let resp = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_alpha,
        &ProtocolRequest::query("alpha-ddl", ddl),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ddl_resp: ProtocolResponse =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert!(ddl_resp.ok, "{}", ddl_resp.message);
    assert!(pool.is_open("alpha"));
    assert!(!pool.is_open("beta"));

    let resp = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_alpha,
        &ProtocolRequest::query(
            "alpha-insert",
            "insert items {id = 1, label = \"alpha-secret\"}",
        ),
    )
    .await;
    let ins_resp: ProtocolResponse =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert!(ins_resp.ok, "{}", ins_resp.message);

    // 4. Concurrent cold open on beta + concurrent reads on alpha & beta
    let beta_ddl = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_beta,
        &ProtocolRequest::query("beta-ddl", ddl),
    )
    .await;
    let beta_ddl_resp: ProtocolResponse =
        serde_json::from_slice(&to_bytes(beta_ddl.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert!(beta_ddl_resp.ok);

    let mut handles = Vec::new();
    for i in 1..=8_i64 {
        let app_clone = app.clone();
        handles.push(tokio::spawn(async move {
            let r = post_json_authed(
                &app_clone,
                http::QUERY_PATH,
                tok_beta,
                &ProtocolRequest::query(
                    format!("beta-ins-{i}"),
                    format!("insert items {{id = {i}, label = \"beta-{i}\"}}"),
                ),
            )
            .await;
            let body: ProtocolResponse =
                serde_json::from_slice(&to_bytes(r.into_body(), 1024 * 1024).await.unwrap())
                    .unwrap();
            assert!(body.ok, "{}", body.message);
        }));
    }
    for i in 1..=8_i64 {
        let app_clone = app.clone();
        handles.push(tokio::spawn(async move {
            let r = post_json_authed(
                &app_clone,
                http::QUERY_PATH,
                tok_alpha,
                &ProtocolRequest::query(format!("alpha-read-{i}"), "from items | sort id"),
            )
            .await;
            let body: ProtocolResponse =
                serde_json::from_slice(&to_bytes(r.into_body(), 1024 * 1024).await.unwrap())
                    .unwrap();
            assert!(body.ok, "{}", body.message);
            let rows = body.typed_rows::<Item>().unwrap();
            assert_eq!(
                rows,
                vec![Item {
                    id: 1,
                    label: "alpha-secret".into(),
                }]
            );
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    // Verify strict cross-DB isolation
    let beta_read = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_beta,
        &ProtocolRequest::query("beta-read", "from items | sort id"),
    )
    .await;
    let beta_rows = serde_json::from_slice::<ProtocolResponse>(
        &to_bytes(beta_read.into_body(), 1024 * 1024).await.unwrap(),
    )
    .unwrap()
    .typed_rows::<Item>()
    .unwrap();
    assert_eq!(beta_rows.len(), 8);
    assert!(beta_rows.iter().all(|row| row.label.starts_with("beta-")));

    // 5. Wait for idle auto-close (1s idle timeout + reaper tick)
    let deadline = Instant::now() + Duration::from_secs(5);
    while pool.stats().open_dbs > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(pool.stats().open_dbs, 0, "idle DBs must auto-close");
    assert_eq!(pool.stats().idle_dbs, 2);

    // Confirm OS file lock on alpha.redb is actually released while server stays up
    {
        let direct = Engine::open_redb(dir.join("alpha.redb")).unwrap();
        drop(direct);
    }

    // 6. Measure cold-reopen latency and warm-query latency
    let cold_started = Instant::now();
    let cold_resp = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_alpha,
        &ProtocolRequest::query("alpha-reopen", "from items | sort id"),
    )
    .await;
    let cold_elapsed = cold_started.elapsed();
    let cold_body: ProtocolResponse =
        serde_json::from_slice(&to_bytes(cold_resp.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert!(cold_body.ok);
    assert_eq!(cold_body.typed_rows::<Item>().unwrap().len(), 1);
    assert!(pool.is_open("alpha"));
    assert!(!pool.is_open("beta"));

    let warm_iters = 20_u32;
    let warm_started = Instant::now();
    for i in 0..warm_iters {
        let warm_resp = post_json_authed(
            &app,
            http::QUERY_PATH,
            tok_alpha,
            &ProtocolRequest::query(format!("alpha-warm-{i}"), "from items | sort id"),
        )
        .await;
        let warm_body: ProtocolResponse =
            serde_json::from_slice(&to_bytes(warm_resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert!(warm_body.ok);
    }
    let warm_avg = warm_started.elapsed() / warm_iters;
    eprintln!(
        "[multi-db benchmark] cold_reopen={:.2}ms warm_query_avg={:.2}ms (n={warm_iters})",
        cold_elapsed.as_secs_f64() * 1000.0,
        warm_avg.as_secs_f64() * 1000.0
    );

    shutdown.store(true, Ordering::Release);
    reaper.abort();
    let _ = reaper.await;
    drop(app);
    drop(pool);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn multi_db_admin_cow_fork_isolation_and_lifecycle() {
    use axum::http::Request;
    use unionid::asynchronous::http::BearerAuth;
    use unionid::asynchronous::multi_db::{
        self, AdminDeleteDbResponse, AdminForkDbRequest, AdminForkDbResponse, AdminListDbsResponse,
        MultiDbConfig, MultiDbPool, TokenRouter,
    };
    use unionid::cow::CloneMode;

    let dir = temp_test_dir("multi-db-cow-fork");
    let tok_main = "tok_main_app_1111";
    let tok_admin = "tok_admin_secret_9999";
    let token_router = TokenRouter::from_pairs([("main_app", tok_main)]).unwrap();
    let pool = MultiDbPool::new(
        MultiDbConfig {
            db_dir: dir.clone(),
            read_only: false,
            idle_close: None,
            redb_cache_bytes: 4 * 1024 * 1024,
        },
        &token_router.db_names(),
    )
    .unwrap();
    let admin_auth = BearerAuth::new(tok_admin).unwrap();
    let app = multi_db::router_with_admin(
        pool.clone(),
        http::Config {
            request_timeout: Duration::from_secs(5),
        },
        token_router,
        Some(admin_auth),
        None,
    );

    // 1. Admin routes reject unauthenticated requests and regular per-DB tokens.
    let no_auth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(multi_db::ADMIN_DBS_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);

    let db_tok_on_admin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(multi_db::ADMIN_DBS_PATH)
                .header("authorization", format!("Bearer {tok_main}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(db_tok_on_admin.status(), StatusCode::UNAUTHORIZED);

    // Admin token cannot query data routes.
    let admin_tok_on_data = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_admin,
        &ProtocolRequest::query("admin-blocked", "from items"),
    )
    .await;
    assert_eq!(admin_tok_on_data.status(), StatusCode::UNAUTHORIZED);

    // 2. Seed main_app (this leaves main_app OPEN in the pool).
    let ddl = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_main,
        &ProtocolRequest::query(
            "seed-main",
            "type Item =\n  id int\n  label text\ntable items Item\n  key id\ninsert items { id: 1, label: \"prod\" }",
        ),
    )
    .await;
    assert_eq!(ddl.status(), StatusCode::OK);
    let ddl_body: ProtocolResponse =
        serde_json::from_slice(&to_bytes(ddl.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert!(ddl_body.ok, "{}", ddl_body.message);
    assert!(pool.is_open("main_app"));

    // 3. Fork main_app -> rev_preview_1 while main_app is live-open.
    let fork_resp = post_json_authed(
        &app,
        multi_db::ADMIN_FORK_PATH,
        tok_admin,
        &AdminForkDbRequest {
            source: "main_app".into(),
            target: "rev_preview_1".into(),
            token: None,
            require_reflink: false,
        },
    )
    .await;
    assert_eq!(fork_resp.status(), StatusCode::CREATED);
    let fork_body: AdminForkDbResponse =
        serde_json::from_slice(&to_bytes(fork_resp.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert!(fork_body.ok);
    assert_eq!(fork_body.source, "main_app");
    assert_eq!(fork_body.target, "rev_preview_1");
    assert!(fork_body.bytes > 0);
    assert!(fork_body.token.starts_with("uid_fork_"));
    #[cfg(target_os = "macos")]
    assert_eq!(fork_body.clone_mode, CloneMode::Reflink);
    #[cfg(not(target_os = "macos"))]
    assert!(matches!(
        fork_body.clone_mode,
        CloneMode::Reflink | CloneMode::Copy
    ));

    // Scale-to-0 preserved: neither source nor target is left open after fork.
    assert!(!pool.is_open("main_app"));
    assert!(!pool.is_open("rev_preview_1"));

    // 4. Query and mutate rev_preview_1 with its newly issued token.
    let fork_insert = post_json_authed(
        &app,
        http::QUERY_PATH,
        &fork_body.token,
        &ProtocolRequest::query(
            "fork-insert",
            "insert items { id: 2, label: \"preview-only\" }\nfrom items | sort id",
        ),
    )
    .await;
    assert_eq!(fork_insert.status(), StatusCode::OK);
    let fork_insert_body: ProtocolResponse = serde_json::from_slice(
        &to_bytes(fork_insert.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(fork_insert_body.ok, "{}", fork_insert_body.message);
    assert_eq!(fork_insert_body.rows.len(), 2);

    // 5. Verify main_app still has only 1 row (complete CoW isolation).
    let main_read = post_json_authed(
        &app,
        http::QUERY_PATH,
        tok_main,
        &ProtocolRequest::query("main-read", "from items | sort id"),
    )
    .await;
    assert_eq!(main_read.status(), StatusCode::OK);
    let main_read_body: ProtocolResponse =
        serde_json::from_slice(&to_bytes(main_read.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert!(main_read_body.ok);
    assert_eq!(main_read_body.rows.len(), 1);

    // 6. List DBs via admin API.
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(multi_db::ADMIN_DBS_PATH)
                .header("authorization", format!("Bearer {tok_admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_body: AdminListDbsResponse =
        serde_json::from_slice(&to_bytes(list_resp.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(list_body.dbs.len(), 2);
    assert!(
        list_body
            .dbs
            .iter()
            .any(|d| d.name == "main_app" && !d.dynamic)
    );
    assert!(
        list_body
            .dbs
            .iter()
            .any(|d| d.name == "rev_preview_1" && d.dynamic && d.exists)
    );

    // 7. Duplicate fork target returns 409 Conflict.
    let dup_fork = post_json_authed(
        &app,
        multi_db::ADMIN_FORK_PATH,
        tok_admin,
        &AdminForkDbRequest {
            source: "main_app".into(),
            target: "rev_preview_1".into(),
            token: None,
            require_reflink: false,
        },
    )
    .await;
    assert_eq!(dup_fork.status(), StatusCode::CONFLICT);

    // 8. Deleting a static DB is forbidden (403).
    let del_static = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/admin/dbs/main_app")
                .header("authorization", format!("Bearer {tok_admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_static.status(), StatusCode::FORBIDDEN);

    // 9. Deleting the dynamic forked DB closes it, revokes its token, and unlinks the file.
    let del_fork = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/admin/dbs/rev_preview_1")
                .header("authorization", format!("Bearer {tok_admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_fork.status(), StatusCode::OK);
    let del_body: AdminDeleteDbResponse =
        serde_json::from_slice(&to_bytes(del_fork.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert!(del_body.ok);
    assert!(del_body.removed_file);
    assert_eq!(del_body.revoked_tokens, 1);
    assert!(!dir.join("rev_preview_1.redb").exists());

    // Old fork token is immediately rejected.
    let revoked = post_json_authed(
        &app,
        http::QUERY_PATH,
        &fork_body.token,
        &ProtocolRequest::query("after-delete", "from items"),
    )
    .await;
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);

    drop(app);
    drop(pool);
    let _ = std::fs::remove_dir_all(&dir);
}
