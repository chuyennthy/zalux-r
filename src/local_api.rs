//! Server API cục bộ cho zalux-r (mô-đun nhỏ, chạy nền trong chính app).
//!
//! Bọc một lớp HTTP REST + WebSocket mỏng quanh `crate::api::*` (cầu nối duy nhất
//! tới `zalo_app::AppCore` đã được phân tích trong `docs/analysis/`). Không sửa
//! giao thức Zalo, không sửa UI GPUI. Chỉ gọi các hàm public có sẵn.
//!
//! - Bind cục bộ `127.0.0.1:<port>` (mặc định `DEFAULT_PORT`, đổi qua env `ZALUX_API_PORT`).
//! - Đọc tin: `GET /messages?thread_id=&before_id=&before_ts=&after_ts=&limit=`
//! - Gửi tin (văn bản): `POST /messages` `{thread_id, text, client_id?, quote?, mentions?}`
//! - Gửi tin (ảnh/file): `POST /messages/media` `{thread_id, file_path? | data_base64+filename?, caption?, client_id?}`
//! - Login QR: `POST /login/qr` → `{qr_base64, expires_in}`; `GET /login/status` → trạng thái phiên.
//! - Realtime: `WS /events` — đẩy sự kiện `(kind, payload)` của app thành JSON `{type, data}`.
//!
//! `client_id` được dùng làm khoá idempotency cục bộ để retry không gửi trùng tin.
//!
//! SPDX-License-Identifier: GPL-3.0-only
//! Provenance: fork từ repo `zalux-r` (commit 05241e0), nhánh `feature/api`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::{
    extract::{
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc::{unbounded_channel, UnboundedReceiver}};

/// Cổng mặc định (bind cục bộ, chỉ trong máy này).
pub const DEFAULT_PORT: u16 = 18777;

/// Kênh broadcast các sự kiện (JSON string) tới mọi client WS `/events`.
static EVENTS_TX: OnceLock<broadcast::Sender<String>> = OnceLock::new();

fn events_tx() -> broadcast::Sender<String> {
    EVENTS_TX
        .get_or_init(|| {
            let (tx, _rx) = broadcast::channel(512);
            tx
        })
        .clone()
}

/// Receiver dành riêng cho UI pump (re-feed từ nguồn sự kiện duy nhất để API và UI
/// cùng thấy sự kiện mà không đánh cắp kênh của nhau).
static UI_EVENTS: OnceLock<Mutex<Option<UnboundedReceiver<(String, Value)>>>> = OnceLock::new();

/// Lấy receiver sự kiện cho UI. Nếu server API chưa chạy (hoặc chưa chiếm kênh),
/// trả `None` để UI rơi về `api::take_events()` như cũ.
pub fn take_ui_events() -> Option<UnboundedReceiver<(String, Value)>> {
    UI_EVENTS
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()?
        .take()
}

/// Trạng thái dùng chung giữa các connection.
#[derive(Clone)]
struct AppState {
    /// Khoá idempotency: `"t:{thread}:c:{client_id}" -> phản hồi đã trả`.
    dedup: Arc<Mutex<HashMap<String, Value>>>,
}

/// Khởi động server API trong nền. Gọi trước `app::events::start_event_pump` để
/// chiếm `api::take_events()` và re-feed cho UI.
pub fn start(port: u16) -> std::io::Result<()> {
    // Bắt đầu forward sự kiện (target UI lẫn WS) trước khi bind.
    spawn_event_forwarder();

    let state = AppState {
        dedup: Arc::new(Mutex::new(HashMap::new())),
    };

    let router = Router::new()
        .route("/health", get(health))
        .route("/threads", get(threads))
        .route("/login/qr", post(login_qr))
        .route("/login/status", get(login_status))
        .route("/messages", get(get_messages).post(post_messages))
        .route("/messages/media", post(post_media))
        .route("/events", get(events_ws))
        .with_state(state);

    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;

    crate::app::spawn_bg(async move {
        if let Err(e) = axum::serve(listener, router).await {
            tracing::warn!("[local-api] server dừng: {e}");
        }
    });

    tracing::info!("[local-api] đang nghe 127.0.0.1:{port}");
    Ok(())
}

/// Chiếm kênh sự kiện duy nhất của app (`api::take_events()`) và phát tới:
/// 1) UI (qua `UI_EVENTS`, để UI hoạt động bình thường), và
/// 2) các client WS `/events` (kênh realtime của API).
fn spawn_event_forwarder() {
    let Some(mut src_rx) = crate::api::take_events() else {
        return;
    };
    let (ui_tx, ui_rx) = unbounded_channel::<(String, Value)>();
    if let Ok(mut slot) = UI_EVENTS.get_or_init(|| Mutex::new(None)).lock() {
        *slot = Some(ui_rx);
    }
    let ev_tx = events_tx();
    crate::app::spawn_bg(async move {
        while let Some((kind, payload)) = src_rx.recv().await {
            let _ = ui_tx.send((kind.clone(), payload.clone()));
            let Ok(msg) = serde_json::to_string(&json!({"type": kind, "data": payload})) else {
                continue;
            };
            let _ = ev_tx.send(msg);
        }
    });
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn health() -> Response {
    Json(json!({"ok": true})).into_response()
}

async fn login_qr() -> Response {
    match crate::api::qr_start().await {
        Ok(qr_base64) => Json(json!({
            "ok": true,
            "qr_base64": qr_base64,
            "expires_in": 120
        }))
        .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn login_status() -> Response {
    let session = crate::api::restore().await;
    let logged_in = session.get("logged_in").and_then(|x| x.as_bool()).unwrap_or(false);
    let session_gen = crate::api::current_session_gen();
    Json(json!({
        "logged_in": logged_in,
        "session_gen": session_gen,
        "session": session
    }))
    .into_response()
}

fn thread_to_json(t: &crate::api::Thread) -> Value {
    json!({
        "id": t.id,
        "name": t.name,
        "last": t.last,
        "avatar": t.avatar,
        "group": t.group,
        "oa": t.oa,
        "cloud": t.cloud,
        "unread": t.unread,
        "last_ts": t.last_ts,
        "pinned": t.pinned,
        "muted": t.muted,
        "archived": t.archived,
        "hidden": t.hidden,
    })
}

async fn threads() -> Response {
    match crate::api::threads().await {
        Ok(list) => {
            let arr: Vec<Value> = list.iter().map(thread_to_json).collect();
            Json(json!({"threads": arr})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct MsgQuery {
    thread_id: String,
    #[serde(default)]
    before_id: Option<String>,
    #[serde(default)]
    before_ts: Option<i64>,
    #[serde(default)]
    after_ts: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
}

fn message_to_json(m: &crate::api::Message) -> Value {
    json!({
        "id": m.id,
        "client_id": m.cli_id,
        "text": m.text,
        "ts": m.ts,
        "mine": m.mine,
        "sender": m.sender,
        "sender_uid": m.sender_uid,
        "kind": m.kind,
        "pending": m.pending,
        "failed": m.failed,
    })
}

async fn get_messages(Query(q): Query<MsgQuery>) -> Response {
    let tid = q.thread_id.trim();
    if tid.is_empty() {
        return err(StatusCode::BAD_REQUEST, "`thread_id` là bắt buộc");
    }
    let limit = q.limit.unwrap_or(50).min(200);

    // `before_id` (chuỗi id của 1 tin) trước tiên được giải về mốc `ts` bằng cách
    // tìm trong lịch sử gần nhất; nếu không khớp thì thử coi nó như epoch-ms.
    let before_ts_resolved = if let Some(before_id) = &q.before_id {
        match crate::api::history(tid).await {
            Ok(msgs) => msgs
                .iter()
                .find(|m| &m.id == before_id)
                .map(|m| m.ts)
                .or_else(|| before_id.parse::<i64>().ok()),
            Err(_) => before_id.parse::<i64>().ok(),
        }
    } else {
        q.before_ts
    };

    let result = if let Some(after) = q.after_ts {
        crate::api::history_newer(tid, after).await
    } else if let Some(before) = before_ts_resolved {
        crate::api::history_before(tid, before).await
    } else {
        crate::api::history(tid).await
    };

    match result {
        Ok(msgs) => {
            let mut out: Vec<Value> = msgs.iter().map(message_to_json).collect();
            if out.len() > limit {
                out.truncate(limit);
            }
            Json(json!({"thread_id": tid, "messages": out})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct SendTextReq {
    thread_id: String,
    text: String,
    #[serde(default)]
    quote: Option<Value>,
    #[serde(default)]
    mentions: Option<Value>,
    #[serde(default)]
    styles: Option<Value>,
    #[serde(default)]
    client_id: Option<String>,
}

async fn post_messages(State(st): State<AppState>, Json(req): Json<SendTextReq>) -> Response {
    let tid = req.thread_id.trim().to_string();
    if tid.is_empty() || req.text.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "`thread_id` và `text` là bắt buộc");
    }

    if let Some(cached) = dedup_get(&st, &tid, req.client_id.as_deref()) {
        return Json(json!({"ok": true, "idempotent": true, "result": cached})).into_response();
    }

    match crate::api::send_text_full(&tid, &req.text, req.quote.clone(), req.mentions.clone(), req.styles.clone())
        .await
    {
        Ok((mid, cli_id)) => {
            let resp = json!({"msg_id": mid, "client_id": cli_id});
            dedup_put(&st, &tid, req.client_id.as_deref(), &resp);
            Json(json!({"ok": true, "result": resp})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct SendMediaReq {
    thread_id: String,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    data_base64: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
}

async fn post_media(State(st): State<AppState>, Json(req): Json<SendMediaReq>) -> Response {
    let tid = req.thread_id.trim().to_string();
    if tid.is_empty() {
        return err(StatusCode::BAD_REQUEST, "`thread_id` là bắt buộc");
    }

    if let Some(cached) = dedup_get(&st, &tid, req.client_id.as_deref()) {
        return Json(json!({"ok": true, "idempotent": true, "result": cached})).into_response();
    }

    // Quy về một đường dẫn file cục bộ để gọi `send_file_with_options`.
    let path = if let Some(p) = &req.file_path {
        let p = p.trim();
        if p.is_empty() || !std::path::Path::new(p).exists() {
            return err(StatusCode::BAD_REQUEST, "`file_path` không tồn tại");
        }
        p.to_string()
    } else if let Some(b64) = &req.data_base64 {
        let bytes = match B64.decode(b64.trim()) {
            Ok(b) => b,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("`data_base64` không hợp lệ: {e}")),
        };
        if bytes.is_empty() {
            return err(StatusCode::BAD_REQUEST, "`data_base64` rỗng");
        }
        let ext = std::path::Path::new(req.filename.as_deref().unwrap_or("file"))
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("bin")
            .to_string();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let sp = std::env::temp_dir().join(format!("zalux-api-media-{ts}.{ext}"));
        if std::fs::write(&sp, &bytes).is_err() {
            return err(StatusCode::INTERNAL_SERVER_ERROR, "không ghi được file tạm media");
        }
        sp.to_string_lossy().into_owned()
    } else {
        return err(StatusCode::BAD_REQUEST, "cần `file_path` hoặc `data_base64` + `filename`");
    };

    match crate::api::send_file_with_options(&tid, &path, &req.caption, None, None).await {
        Ok(()) => {
            let resp = json!({"file": path, "caption": req.caption});
            dedup_put(&st, &tid, req.client_id.as_deref(), &resp);
            Json(json!({"ok": true, "result": resp})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn events_ws(ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(events_loop)
}

async fn events_loop(mut socket: WebSocket) {
    let mut rx = events_tx().subscribe();
    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(text) => {
                        if socket.send(WsMessage::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn err(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

fn dedup_key(tid: &str, client_id: Option<&str>) -> Option<String> {
    client_id.filter(|c| !c.trim().is_empty()).map(|c| format!("t:{tid}:c:{c}"))
}

fn dedup_get(st: &AppState, tid: &str, client_id: Option<&str>) -> Option<Value> {
    let key = dedup_key(tid, client_id)?;
    st.dedup.lock().ok().and_then(|m| m.get(&key).cloned())
}

fn dedup_put(st: &AppState, tid: &str, client_id: Option<&str>, resp: &Value) {
    let Some(key) = dedup_key(tid, client_id) else {
        return;
    };
    if let Ok(mut m) = st.dedup.lock() {
        m.insert(key, resp.clone());
    }
}
