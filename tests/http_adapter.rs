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
