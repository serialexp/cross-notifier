//! End-to-end tests: drive the router over real TCP + real WebSockets and
//! assert the wait / long-poll / expiry behaviour.

use std::time::Duration;

use cross_notifier_core::{
    Action, ActionMessage, ExpiredMessage, Message, MessageType, Notification, PendingResponse,
    ResolvedMessage, router, state::CoreState,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{
    Message as WsMessage,
    client::IntoClientRequest,
    http::{HeaderValue, StatusCode as WsStatus},
};

const SECRET: &str = "test-secret";

struct Harness {
    base: String,
    state: CoreState,
}

async fn spawn() -> Harness {
    let state = CoreState::new(SECRET);
    let app = router(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Harness {
        base: format!("http://{addr}"),
        state,
    }
}

/// Small-body echo target so action-URL HTTP calls succeed.
async fn spawn_echo() -> String {
    use axum::{Router, routing::any};
    let app: Router = Router::new().route("/", any(|| async { axum::http::StatusCode::OK }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn connect_ws(
    base: &str,
    name: &str,
) -> (
    futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        WsMessage,
    >,
    futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
) {
    let url = format!("{}/ws", base.replace("http", "ws"));
    let mut req = url.into_client_request().unwrap();
    req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {SECRET}")).unwrap(),
    );
    req.headers_mut()
        .insert("x-client-name", HeaderValue::from_str(name).unwrap());
    let (stream, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    stream.split()
}

async fn read_notification_id<S>(stream: &mut S) -> String
where
    S: futures_util::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("ws read timeout")
            .expect("stream ended")
            .expect("ws error");
        let text = match msg {
            WsMessage::Text(t) => t,
            _ => continue,
        };
        let env: Message = Message::decode(&text).unwrap();
        if env.msg_type != MessageType::Notification {
            continue;
        }
        let n: Notification = serde_json::from_value(env.data).unwrap();
        return n.id;
    }
}

async fn wait_for_expired<S>(stream: &mut S) -> ExpiredMessage
where
    S: futures_util::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("ws read timeout")
            .expect("stream ended")
            .expect("ws error");
        let text = match msg {
            WsMessage::Text(t) => t,
            _ => continue,
        };
        let env: Message = Message::decode(&text).unwrap();
        if env.msg_type == MessageType::Expired {
            return serde_json::from_value(env.data).unwrap();
        }
    }
}

fn bearer(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header("authorization", format!("Bearer {SECRET}"))
}

#[tokio::test]
async fn post_blocks_until_resolved() {
    let h = spawn().await;
    let echo = spawn_echo().await;
    let (mut sink, mut stream) = connect_ws(&h.base, "client-a").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let post = tokio::spawn({
        let url = h.base.clone();
        let echo = echo.clone();
        async move {
            let client = reqwest::Client::new();
            bearer(client.post(format!("{url}/notify")))
                .json(&json!({
                    "source": "test",
                    "title": "approve?",
                    "wait": 5,
                    "actions": [{"label": "yes", "url": echo}],
                }))
                .send()
                .await
                .unwrap()
        }
    });

    let id = read_notification_id(&mut stream).await;
    let action = Message::encode(
        MessageType::Action,
        &ActionMessage {
            notification_id: id.clone(),
            action_index: 0,
        },
    )
    .unwrap();
    sink.send(WsMessage::Text(action.into())).await.unwrap();

    let resp = post.await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let got: ResolvedMessage = resp.json().await.unwrap();
    assert_eq!(got.notification_id, id);
    assert_eq!(got.action_label, "yes");
    assert!(got.success);
}

#[tokio::test]
async fn post_short_timeout_returns_pending() {
    let h = spawn().await;
    let _ws = connect_ws(&h.base, "client-a").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify", h.base)))
        .json(&json!({
            "source": "test",
            "title": "hi",
            "wait": 1,
            "maxWait": 10,
            "actions": [{"label": "ok", "url": "http://127.0.0.1:1"}],
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let loc = resp.headers().get("location").unwrap().to_str().unwrap();
    assert!(loc.ends_with("/wait"), "unexpected Location: {loc}");
    let body: PendingResponse = resp.json().await.unwrap();
    assert_eq!(body.status, "pending");
    assert!(!body.id.is_empty());
}

#[tokio::test]
async fn maxwait_expiry_broadcasts_and_cleans_up() {
    let h = spawn().await;
    let (_sink, mut stream) = connect_ws(&h.base, "client-a").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify", h.base)))
        .json(&json!({
            "source": "test",
            "title": "expiring",
            "wait": 1,
            "maxWait": 1,
            "actions": [{"label": "ok", "url": "http://127.0.0.1:1"}],
        }))
        .send()
        .await
        .unwrap();
    // With wait == maxWait the POST itself will see the expiry.
    assert!(matches!(
        resp.status(),
        reqwest::StatusCode::GONE | reqwest::StatusCode::ACCEPTED
    ));

    let _ = read_notification_id(&mut stream).await;
    let _ = wait_for_expired(&mut stream).await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.state.pending_count().await, 0);
}

#[tokio::test]
async fn long_poll_returns_resolved() {
    let h = spawn().await;
    let echo = spawn_echo().await;
    let (mut sink, mut stream) = connect_ws(&h.base, "client-a").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify", h.base)))
        .json(&json!({
            "source": "test",
            "title": "poll me",
            "wait": 1,
            "maxWait": 10,
            "actions": [{"label": "yes", "url": echo}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    let pending: PendingResponse = resp.json().await.unwrap();

    let id_for_post = pending.id.clone();
    let poll = tokio::spawn({
        let url = h.base.clone();
        let id = pending.id.clone();
        async move {
            let client = reqwest::Client::new();
            bearer(client.get(format!("{url}/notify/{id}/wait?timeout=5")))
                .send()
                .await
                .unwrap()
        }
    });

    let id = read_notification_id(&mut stream).await;
    assert_eq!(id, id_for_post);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let action = Message::encode(
        MessageType::Action,
        &ActionMessage {
            notification_id: id.clone(),
            action_index: 0,
        },
    )
    .unwrap();
    sink.send(WsMessage::Text(action.into())).await.unwrap();

    let resp = poll.await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let got: ResolvedMessage = resp.json().await.unwrap();
    assert_eq!(got.notification_id, id);
    assert!(got.success);
}

#[tokio::test]
async fn long_poll_unknown_id_returns_gone() {
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = bearer(client.get(format!("{}/notify/nope/wait?timeout=1", h.base)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::GONE);
}

#[tokio::test]
async fn fire_and_forget_is_fast() {
    let h = spawn().await;
    let _ws = connect_ws(&h.base, "client-a").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let start = std::time::Instant::now();
    let resp = bearer(client.post(format!("{}/notify", h.base)))
        .json(&json!({"source": "test", "title": "fyi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    assert!(start.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn openapi_json_is_valid() {
    let h = spawn().await;
    let resp = reqwest::get(format!("{}/openapi.json", h.base))
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert!(v["paths"]["/notify"].is_object());
    assert!(v["paths"]["/notify/{id}/wait"].is_object());
}

#[tokio::test]
async fn missing_auth_is_unauthorized() {
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/notify", h.base))
        .json(&json!({"source": "test", "title": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
}

// --- /notify/alertmanager end-to-end -----------------------------------
//
// Drives the full wire path: real HTTP POST of an Alertmanager v4 webhook,
// the router translates to a Notification, broadcast goes out over the
// real WebSocket, the subscriber decodes it. Unit tests in
// `crates/core/src/alertmanager.rs` cover translation in isolation; these
// tests prove the route is wired, auth is enforced, and the broadcast
// path actually fires.

/// Read the next Notification off a WS stream. Skips non-Notification
/// messages (e.g. the ServerInfo handshake message that lands first).
async fn read_notification<S>(stream: &mut S) -> Notification
where
    S: futures_util::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("ws read timeout")
            .expect("stream ended")
            .expect("ws error");
        let text = match msg {
            WsMessage::Text(t) => t,
            _ => continue,
        };
        let env: Message = Message::decode(&text).unwrap();
        if env.msg_type != MessageType::Notification {
            continue;
        }
        return serde_json::from_value(env.data).unwrap();
    }
}

/// A representative Alertmanager v4 firing payload. Used by multiple
/// tests below so the shape is defined once.
fn firing_payload() -> serde_json::Value {
    json!({
        "version": "4",
        "groupKey": "{}/{alertname=\"DiskFull\"}:{instance=\"db-1\"}",
        "truncatedAlerts": 0,
        "status": "firing",
        "receiver": "cross-notifier",
        "groupLabels": {"alertname": "DiskFull"},
        "commonLabels": {"alertname": "DiskFull", "severity": "page"},
        "commonAnnotations": {
            "summary": "Disk usage on db-1 above 90%",
            "description": "data dir at 91% — restore disk before WAL backs up"
        },
        "externalURL": "https://alertmanager.example.com",
        "alerts": [{
            "status": "firing",
            "labels": {"alertname": "DiskFull", "instance": "db-1", "severity": "page"},
            "annotations": {},
            "startsAt": "2025-05-11T12:00:00Z",
            "endsAt": "0001-01-01T00:00:00Z",
            "generatorURL": "https://prom.example.com/graph?...",
            "fingerprint": "abc123"
        }]
    })
}

#[tokio::test]
async fn alertmanager_webhook_broadcasts_translated_notification() {
    let h = spawn().await;
    let (_sink, mut stream) = connect_ws(&h.base, "ops-laptop").await;
    // Give the WS handshake a beat so the subscriber is registered before
    // we fire the POST — otherwise we race against `state.add_subscriber`.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify/alertmanager", h.base)))
        .json(&firing_payload())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

    let n = read_notification(&mut stream).await;
    assert_eq!(n.source, "alertmanager");
    assert_eq!(n.title, "Disk usage on db-1 above 90%");
    assert!(
        n.message.contains("data dir at 91%"),
        "message did not include description: {}",
        n.message
    );
    assert_eq!(n.status, "error");
    // ID is hashed from groupKey — exact value doesn't matter, but it
    // must be present and follow the `am-` prefix convention.
    assert!(n.id.starts_with("am-"), "id missing prefix: {}", n.id);
    // Both action buttons should be present, in canonical order.
    let labels: Vec<&str> = n.actions.iter().map(|a| a.label.as_str()).collect();
    assert_eq!(labels, vec!["Open in Prometheus", "Open Alertmanager"]);
}

#[tokio::test]
async fn alertmanager_webhook_dedup_id_is_stable_across_refires() {
    // Alertmanager re-sends `firing` payloads every `repeat_interval`
    // (default 4h). The notification id we synthesise from groupKey must
    // be identical across re-fires so clients can update the existing
    // card rather than stacking duplicates.
    let h = spawn().await;
    let (_sink, mut stream) = connect_ws(&h.base, "ops-laptop").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    for _ in 0..2 {
        let resp = bearer(client.post(format!("{}/notify/alertmanager", h.base)))
            .json(&firing_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
    }

    let first = read_notification(&mut stream).await;
    let second = read_notification(&mut stream).await;
    assert_eq!(
        first.id, second.id,
        "re-fire of the same alert group produced a different id; \
         client-side dedup would silently break"
    );
}

#[tokio::test]
async fn alertmanager_resolved_status_maps_to_success() {
    let h = spawn().await;
    let (_sink, mut stream) = connect_ws(&h.base, "ops-laptop").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut payload = firing_payload();
    payload["status"] = json!("resolved");
    payload["alerts"][0]["status"] = json!("resolved");

    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify/alertmanager", h.base)))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

    let n = read_notification(&mut stream).await;
    assert_eq!(n.status, "success");
    assert!(
        n.message.starts_with("Resolved."),
        "resolved alert message should lead with 'Resolved.': {}",
        n.message
    );
}

#[tokio::test]
async fn alertmanager_webhook_requires_auth() {
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/notify/alertmanager", h.base))
        .json(&firing_payload())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn alertmanager_webhook_rejects_malformed_json() {
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify/alertmanager", h.base)))
        .header("content-type", "application/json")
        .body("{not actually json}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn alertmanager_webhook_rejects_empty_payload() {
    // A syntactically valid but semantically empty payload — no summary,
    // no alertname, no alerts. There's nothing to display, so the
    // endpoint should reject rather than broadcast a blank notification.
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify/alertmanager", h.base)))
        .json(&json!({
            "version": "4",
            "status": "firing"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

// --- /notify/alertmanager/api/v2/alerts end-to-end ---------------------
//
// The Alertmanager v2 push API path that Grafana uses as an external
// Alertmanager (it appends `/api/v2/alerts` to the configured base URL).
// The body is a flat JSON array of postable alerts. Translation is unit-
// tested in `crates/core/src/alertmanager.rs`; these prove the extra route
// is wired, auth is enforced, and the batch fans out over the WS broadcast.

/// A representative v2 firing alert array. `endsAt` is far in the future so
/// the alert reads as firing regardless of the wall clock at test time.
fn v2_firing_payload() -> serde_json::Value {
    json!([{
        "labels": {"alertname": "DiskFull", "severity": "page", "instance": "db-1"},
        "annotations": {
            "summary": "Disk usage on db-1 above 90%",
            "description": "data dir at 91% — restore disk before WAL backs up"
        },
        "startsAt": "2025-05-11T12:00:00Z",
        "endsAt": "2999-01-01T00:00:00Z",
        "generatorURL": "https://grafana.example.com/alerting/grafana/abc/view"
    }])
}

#[tokio::test]
async fn grafana_v2_alerts_broadcasts_translated_notification() {
    let h = spawn().await;
    let (_sink, mut stream) = connect_ws(&h.base, "ops-laptop").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify/alertmanager/api/v2/alerts", h.base)))
        .json(&v2_firing_payload())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

    let n = read_notification(&mut stream).await;
    assert_eq!(n.source, "alertmanager");
    assert_eq!(n.title, "Disk usage on db-1 above 90%");
    assert_eq!(n.status, "error");
    assert!(n.id.starts_with("am-"), "id missing prefix: {}", n.id);
    let labels: Vec<&str> = n.actions.iter().map(|a| a.label.as_str()).collect();
    assert_eq!(labels, vec!["Open source"]);
}

#[tokio::test]
async fn grafana_v2_alerts_requires_auth() {
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/notify/alertmanager/api/v2/alerts", h.base))
        .json(&v2_firing_payload())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn grafana_v2_alerts_rejects_malformed_json() {
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify/alertmanager/api/v2/alerts", h.base)))
        .header("content-type", "application/json")
        .body("[not actually json]")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn grafana_v2_alerts_accepts_empty_array() {
    // Grafana sends an empty array when nothing is firing. That's a valid
    // no-op: accept it, broadcast nothing.
    let h = spawn().await;
    let client = reqwest::Client::new();
    let resp = bearer(client.post(format!("{}/notify/alertmanager/api/v2/alerts", h.base)))
        .json(&json!([]))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);
}

// Prevent unused-import warnings for the `Action` re-export when the list grows.
#[allow(dead_code)]
fn _uses() -> Action {
    Action::default()
}

// Make sure the WsStatus reference stays live even if axum upgrades its http types.
#[allow(dead_code)]
const _WS_STATUS_SANITY: WsStatus = WsStatus::SWITCHING_PROTOCOLS;
