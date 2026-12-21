use axum::{
    extract::{Request, State},
    http::{header::AUTHORIZATION, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use regex::Regex;
use reqwest::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, USER_AGENT},
    Client,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{env, fs, sync::Arc};
use tokio::sync::RwLock;

#[derive(Deserialize)]
struct CookieConfig {
    #[serde(default)]
    cookie_header: String,
    #[serde(rename = "Secure_1PSID", default)]
    psid: String,
    #[serde(rename = "Secure_1PSIDTS", default)]
    psidts: String,
    #[serde(default)]
    api_key: String,
}

struct SessionTokens {
    snlm0e: Option<String>,
    bl: String,
    f_sid: String,
    req_id: u64,
}

struct AppState {
    http: Client,
    cookie_header: String,
    api_key: String,
    tokens: RwLock<SessionTokens>,
}

#[derive(Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatCompletionRequest {
    #[serde(default = "default_model")]
    model: String,
    messages: Vec<ChatMessage>,
}

fn default_model() -> String {
    "my-gemini-model".to_string()
}

#[derive(Serialize)]
struct ChatCompletionResponse {
    id: String,
    object: String,
    model: String,
    choices: Vec<Choice>,
}

#[derive(Serialize)]
struct Choice {
    index: usize,
    message: ResponseMessage,
    finish_reason: String,
}

#[derive(Serialize)]
struct ResponseMessage {
    role: String,
    content: String,
}

async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    if !state.api_key.is_empty() {
        let expected = format!("Bearer {}", state.api_key);
        let provided = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        if provided != expected {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": {
                        "message": "Invalid API key. Pass Authorization: Bearer <YOUR_API_KEY>",
                        "type": "invalid_request_error"
                    }
                })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

async fn fetch_session_tokens(http: &Client, cookie_header: &str) -> Result<SessionTokens, String> {
    let resp = http
        .get("https://gemini.google.com/app")
        .header(COOKIE, cookie_header)
        .header(
            USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .map_err(|e| format!("Failed to reach gemini.google.com: {e}"))?;

    let html = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading Gemini HTML: {e}"))?;

    let re_snlm0e = Regex::new(r#""SNlM0e"\s*:\s*"([^"]+)""#).unwrap();
    let snlm0e = re_snlm0e
        .captures(&html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    let re_bl = Regex::new(r#""cfb2h"\s*:\s*"([^"]+)""#).unwrap();
    let bl = re_bl
        .captures(&html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "boq_gemini-web-uiserver_20261218.13_p0".to_string());

    let re_sid = Regex::new(r#""FdrFJe"\s*:\s*"([^"]+)""#).unwrap();
    let f_sid = re_sid
        .captures(&html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "0".to_string());

    Ok(SessionTokens {
        snlm0e,
        bl,
        f_sid,
        req_id: 100000,
    })
}

fn parse_gemini_stream(raw: &str) -> Result<String, String> {
    let mut best_text = String::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('[') {
            continue;
        }
        let Ok(outer) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(frames) = outer.as_array() else {
            continue;
        };

        for frame in frames {
            let Some(arr) = frame.as_array() else {
                continue;
            };
            if arr.first().and_then(|v| v.as_str()) != Some("wrb.fr") {
                continue;
            }
            let Some(inner_str) = arr.get(2).and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(inner) = serde_json::from_str::<Value>(inner_str) else {
                continue;
            };

            if let Some(text) = inner
                .get(4)
                .and_then(|v| v.get(0))
                .and_then(|v| v.get(1))
                .and_then(|v| v.get(0))
                .and_then(|v| v.as_str())
            {
                if text.len() >= best_text.len() {
                    best_text = text.to_string();
                }
            }
        }
    }

    if best_text.is_empty() {
        Err(format!(
            "No assistant text parsed from Gemini response (first 300 chars): {}",
            &raw.chars().take(300).collect::<String>()
        ))
    } else {
        Ok(best_text)
    }
}

async fn send_gemini_prompt(state: &AppState, prompt: &str) -> Result<String, String> {
    let (snlm0e, bl, f_sid, req_id) = {
        let mut guard = state.tokens.write().await;
        guard.req_id += 100000;
        (
            guard.snlm0e.clone(),
            guard.bl.clone(),
            guard.f_sid.clone(),
            guard.req_id,
        )
    };

    let url = format!(
        "https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate?bl={}&f.sid={}&hl=en&_reqid={}&rt=c",
        urlencoding::encode(&bl),
        urlencoding::encode(&f_sid),
        req_id
    );

    let inner_payload = json!([
        [prompt, 0, null, [], null, null, 0],
        ["en"],
        ["", "", "", null, null, null, null, null, null, ""],
        null,
        null,
        null,
        [1],
        1,
        null,
        null,
        1,
        0,
        null,
        null,
        null,
        null,
        null,
        [[0]],
        1,
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        null,
        1
    ]);

    let f_req = json!([null, inner_payload.to_string()]).to_string();
    let mut form_body = format!("f.req={}&", urlencoding::encode(&f_req));
    if let Some(at) = snlm0e {
        form_body.push_str(&format!("at={}&", urlencoding::encode(&at)));
    }

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded;charset=UTF-8"),
    );
    headers.insert(ORIGIN, HeaderValue::from_static("https://gemini.google.com"));
    headers.insert(REFERER, HeaderValue::from_static("https://gemini.google.com/"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        ),
    );
    headers.insert(
        COOKIE,
        HeaderValue::from_str(&state.cookie_header).map_err(|e| e.to_string())?,
    );

    let resp = state
        .http
        .post(&url)
        .headers(headers)
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("StreamGenerate request failed: {e}"))?;

    let status = resp.status();
    let raw_text = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading StreamGenerate body: {e}"))?;

    if !status.is_success() {
        return Err(format!(
            "Gemini HTTP {status}: {}",
            &raw_text.chars().take(300).collect::<String>()
        ));
    }

    parse_gemini_stream(&raw_text)
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "running",
        "backend": "rust-gemini-web",
        "endpoint": "/v1/chat/completions"
    }))
}

async fn list_models() -> Json<Value> {
    Json(json!({
        "object": "list",
        "data": [
            { "id": "my-gemini-model", "object": "model", "owned_by": "naveed" },
            { "id": "gemini-4-carbon", "object": "model", "owned_by": "google" },
            { "id": "gemini-4-neon", "object": "model", "owned_by": "google" },
            { "id": "gemini-helium", "object": "model", "owned_by": "google" },
            { "id": "gemini-4-hydrogen", "object": "model", "owned_by": "google" },
            { "id": "gemini-3.8-flash", "object": "model", "owned_by": "google" },
            { "id": "gemini-3.1-pro-preview", "object": "model", "owned_by": "google" },
            { "id": "gemini-3.5-flash-lite", "object": "model", "owned_by": "google" }
        ]
    }))
}

async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ChatCompletionRequest>,
) -> impl IntoResponse {
    let Some(last_user_msg) = req.messages.iter().rev().find(|m| m.role == "user") else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": "No user message found" })),
        )
            .into_response();
    };

    let reply = match send_gemini_prompt(&state, &last_user_msg.content).await {
        Ok(text) => Ok(text),
        Err(_) => match fetch_session_tokens(&state.http, &state.cookie_header).await {
            Ok(fresh) => {
                *state.tokens.write().await = fresh;
                send_gemini_prompt(&state, &last_user_msg.content).await
            }
            Err(e) => Err(e),
        },
    };

    match reply {
        Ok(answer) => (
            StatusCode::OK,
            Json(ChatCompletionResponse {
                id: "chatcmpl-my-gemini".to_string(),
                object: "chat.completion".to_string(),
                model: req.model,
                choices: vec![Choice {
                    index: 0,
                    message: ResponseMessage {
                        role: "assistant".to_string(),
                        content: answer,
                    },
                    finish_reason: "stop".to_string(),
                }],
            }),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "detail": err })),
        )
            .into_response(),
    }
}

#[tokio::main]
async fn main() {
    let file_cfg: Option<CookieConfig> = fs::read_to_string("gemini_cookies.json")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    let cookie_header = env::var("COOKIE_HEADER").unwrap_or_else(|_| {
        let cfg = file_cfg
            .as_ref()
            .expect("Set COOKIE_HEADER env var or provide gemini_cookies.json");
        if !cfg.cookie_header.trim().is_empty() {
            cfg.cookie_header.trim().to_string()
        } else {
            let mut h = format!("__Secure-1PSID={}", cfg.psid.trim());
            if !cfg.psidts.trim().is_empty() {
                h.push_str(&format!("; __Secure-1PSIDTS={}", cfg.psidts.trim()));
            }
            h
        }
    });

    let api_key = env::var("API_KEY").unwrap_or_else(|_| {
        file_cfg
            .as_ref()
            .map(|c| c.api_key.trim().to_string())
            .unwrap_or_else(|| "sk-my-gemini-secret-2026".to_string())
    });

    let port = env::var("PORT").unwrap_or_else(|_| "8000".to_string());
    let bind_addr = format!("0.0.0.0:{port}");

    let http = Client::builder()
        .cookie_store(true)
        .build()
        .expect("Failed to build HTTP client");

    println!("[RustGeminiBridge] Fetching session metadata...");
    let tokens = fetch_session_tokens(&http, &cookie_header)
        .await
        .expect("Startup metadata fetch failed");
    println!(
        "[RustGeminiBridge] Ready (bl={}, SNlM0e={})! Listening on http://{}",
        tokens.bl,
        tokens.snlm0e.is_some(),
        bind_addr
    );

    let state = Arc::new(AppState {
        http,
        cookie_header,
        api_key,
        tokens: RwLock::new(tokens),
    });

    let protected_v1 = Router::new()
        .route("/models", get(list_models))
        .route("/chat/completions", post(chat_completions))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    let app = Router::new()
        .route("/", get(health))
        .nest("/v1", protected_v1)
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .expect("Failed to bind port");
    axum::serve(listener, app).await.unwrap();
}