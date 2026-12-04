//! Опциональный веб-доступ к панели из браузера и API для мобильного приложения
//! (оба по умолчанию выключены). Те же команды, события — через WebSocket.
use crate::core::{self, APP, BUS};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, Request};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Json, Router};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use tokio::sync::oneshot;

static RUNNING: Lazy<Mutex<Option<WebServer>>> = Lazy::new(|| Mutex::new(None));
pub static STATE: Lazy<Mutex<Value>> = Lazy::new(|| Mutex::new(json!({ "running": false })));

#[derive(Clone, PartialEq)]
struct Cfg { host: String, port: u16, pw: String, web_ui: bool, mobile: bool }
struct WebServer { config: Cfg, stop: oneshot::Sender<()> }

fn config() -> Option<Cfg> {
    let web_ui = core::set_bool("webEnabled");
    let mobile = crate::mobile::enabled();
    if !web_ui && !mobile { return None; }
    let pw = core::set_str("webPassword");
    // из сети — только с паролем (браузер) или токеном устройства (телефон)
    let lan = mobile || (web_ui && core::set_bool("webLan") && !pw.is_empty());
    Some(Cfg { host: if lan { "0.0.0.0" } else { "127.0.0.1" }.into(), port: core::set_u64("port").clamp(1, 65535) as u16, pw, web_ui, mobile })
}

/// Запускает, перезапускает или останавливает веб-сервер по текущим настройкам.
pub fn apply() {
    let cfg = config();
    let mut r = RUNNING.lock();
    if r.as_ref().map(|s| &s.config) == cfg.as_ref() { return; }
    if let Some(server) = r.take() { let _ = server.stop.send(()); }
    *STATE.lock() = json!({ "running": false });
    let Some(cfg) = cfg else { return };
    let (host, port) = (cfg.host.clone(), cfg.port);
    let (tx, rx) = oneshot::channel();
    let mut random = [0; 32];
    if cfg.web_ui && cfg.pw.is_empty() && getrandom::getrandom(&mut random).is_err() {
        *STATE.lock() = json!({ "running": false, "error": "Не удалось создать токен веб-доступа" });
        return;
    }
    let browser_token = hex::encode(random);
    *r = Some(WebServer { config: cfg.clone(), stop: tx });
    tauri::async_runtime::spawn(async move {
        let c2 = cfg.clone();
        let app = Router::new()
            .route("/api/call/{cmd}", post(call))
            .route("/api/events", any(events))
            .route("/api/pair", post(pair))
            .route("/api/ping", any(|| async { Json(json!({ "app": "mc-admin-panel", "version": env!("CARGO_PKG_VERSION") })) }))
            .fallback(asset)
            .layer(middleware::from_fn(move |req: Request, next: Next| { let c = c2.clone(); let token = browser_token.clone(); async move { auth(c, &token, req, next).await } }));
        match tokio::net::TcpListener::bind((host.as_str(), port)).await {
            Ok(l) => {
                *STATE.lock() = json!({ "running": true, "url": format!("http://{}:{port}", if host == "0.0.0.0" { "IP-компьютера" } else { "localhost" }) });
                let _ = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(async { let _ = rx.await; }).await;
            }
            Err(e) => { *STATE.lock() = json!({ "running": false, "error": format!("Порт {port} занят или недоступен: {e}") }); }
        }
    });
}

fn token_matches(a: &str, b: &str) -> bool {
    use sha2::{Digest, Sha256};
    let a = Sha256::digest(a.as_bytes());
    let b = Sha256::digest(b.as_bytes());
    let mut difference = 0u8;
    for (x, y) in a.iter().zip(b.iter()) { difference |= x ^ y; }
    std::hint::black_box(difference) == 0
}

async fn auth(cfg: Cfg, browser_token: &str, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let local = req.extensions().get::<ConnectInfo<SocketAddr>>().is_some_and(|c| c.0.ip().is_loopback());
    let headers = req.headers();
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let allowed_host = host.parse::<axum::http::uri::Authority>().is_ok_and(|authority| {
        if authority.port_u16().unwrap_or(80) != cfg.port { return false; }
        let name = authority.host();
        name.eq_ignore_ascii_case("localhost")
            || name.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| {
                ip.is_loopback() || (cfg.host == "0.0.0.0" && if_addrs::get_if_addrs()
                    .is_ok_and(|interfaces| interfaces.iter().any(|interface| interface.ip() == ip)))
            })
    });
    let origin = headers.get(header::ORIGIN);
    if !allowed_host || origin.is_some_and(|v| v.as_bytes() != format!("http://{host}").as_bytes()) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Недопустимый адрес веб-доступа" }))).into_response();
    }
    if !path.starts_with("/api/") {
        if !cfg.web_ui { return StatusCode::NOT_FOUND.into_response(); }
        let index = path == "/" || path == "/index.html";
        let mut response = next.run(req).await;
        if index && local && cfg.pw.is_empty() {
            if let Ok(cookie) = format!("mcpanel_session={browser_token}; HttpOnly; SameSite=Strict; Path=/api").parse() {
                response.headers_mut().insert(header::SET_COOKIE, cookie);
            }
            response.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
        }
        return response;
    }
    let events = path == "/api/events";
    if path == "/api/pair" && !cfg.mobile {
        return StatusCode::NOT_FOUND.into_response();
    }
    if path != "/api/ping" && path != "/api/pair" {
        let header_token = headers.get("x-token").and_then(|v| v.to_str().ok())
            .or_else(|| headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer "))
            .filter(|t| !t.is_empty());
        let query = if events {
            req.uri().query().unwrap_or("").split('&').find_map(|s| s.strip_prefix("token="))
                .and_then(|s| urlencoding::decode(s).ok())
        } else { None };
        let token = header_token.or(query.as_deref()).unwrap_or_default();
        let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()).unwrap_or("")
            .split(';').find_map(|v| v.trim().strip_prefix("mcpanel_session=")).unwrap_or("");
        let browser = cfg.web_ui && origin.is_some() && (
            (local && cfg.pw.is_empty() && token_matches(cookie, browser_token)) ||
            (!cfg.pw.is_empty() && token_matches(token, &cfg.pw))
        );
        let mobile = cfg.mobile && crate::mobile::check_token(token);
        if !browser && !mobile {
            return (StatusCode::UNAUTHORIZED, [(header::CACHE_CONTROL, "no-store")], Json(json!({ "error": "auth" }))).into_response();
        }
    }
    let mut response = next.run(req).await;
    response.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    response
}

async fn pair(body: Json<Value>) -> Response {
    let code = body["code"].as_str().unwrap_or("");
    let name = body["name"].as_str().unwrap_or("");
    match crate::mobile::pair_finish(code, name) {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::FORBIDDEN, Json(json!({ "error": e }))).into_response(),
    }
}

async fn call(Path(cmd): Path<String>, body: Option<Json<Value>>) -> Response {
    let args = body.map(|b| b.0).unwrap_or(json!({}));
    match crate::api::dispatch(&cmd, args, true).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn events(ws: WebSocketUpgrade, q: Query<HashMap<String, String>>) -> Response {
    // ?types=status,crash — только нужные события (телефону не нужен поток статистики)
    let types: Vec<String> = q.get("types").map(|t| t.split(',').filter(|x| !x.is_empty()).map(|x| format!("\"type\":\"{x}\"")).collect()).unwrap_or_default();
    ws.on_upgrade(move |mut sock: WebSocket| async move {
        let mut rx = BUS.subscribe();
        loop {
            tokio::select! {
                m = rx.recv() => match m {
                    Ok(s) => if (types.is_empty() || types.iter().any(|t| s.contains(t.as_str()))) && sock.send(Message::Text(s.as_str().into())).await.is_err() { break },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                },
                r = sock.recv() => if matches!(r, None | Some(Err(_)) | Some(Ok(Message::Close(_)))) { break },
            }
        }
    })
}

async fn asset(uri: Uri, _h: HeaderMap) -> Response {
    let Some(app) = APP.get() else { return StatusCode::SERVICE_UNAVAILABLE.into_response() };
    let mut p = uri.path().trim_start_matches('/').to_string();
    if p.is_empty() { p = "index.html".into(); }
    // в отладочной сборке отдаём UI прямо с диска — правки видны без пересборки
    #[cfg(debug_assertions)]
    if std::path::Path::new(&p).components().all(|c| matches!(c, std::path::Component::Normal(_))) {
        let f = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui").join(&p);
        if let Ok(b) = std::fs::read(&f) {
            let mime = match f.extension().and_then(|e| e.to_str()) { Some("html") => "text/html", Some("css") => "text/css", Some("js") => "text/javascript", Some("svg") => "image/svg+xml", Some("png") => "image/png", _ => "application/octet-stream" };
            return ([(header::CONTENT_TYPE, format!("{mime}; charset=utf-8")), (header::CACHE_CONTROL, "no-cache".into())], b).into_response();
        }
    }
    match app.asset_resolver().get(p) {
        Some(a) => ([(header::CONTENT_TYPE, a.mime_type.clone()), (header::CACHE_CONTROL, "no-cache".into())], a.bytes.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
