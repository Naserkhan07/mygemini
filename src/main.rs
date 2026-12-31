mod cookies;
mod openai;

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Request, State},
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
use openai::{settled, split, without_marks, ChatRequest};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    env, fs,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio::time::sleep;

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

#[derive(Default)]
struct SessionTokens {
    snlm0e: Option<String>,
    bl: String,
    f_sid: String,
    req_id: u64,
}

struct AppState {
    http: Client,
    /// Where Gemini is. Tests put their own in its place.
    google: String,
    /// Empty until somebody has signed in.
    cookie_header: RwLock<String>,
    api_key: String,
    tokens: RwLock<SessionTokens>,
    gemini_lock: Mutex<()>,
}

async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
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
    next.run(req).await
}

async fn fetch_session_tokens(http: &Client, google: &str, cookie_header: &str) -> Result<SessionTokens, String> {
    let resp = http
        .get(format!("{google}/app"))
        .header(COOKIE, cookie_header)
        .header("X-Same-Domain", "1")
        .header(
            USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .and_then(|resp| resp.error_for_status())
        .map_err(|e| format!("Failed to reach gemini.google.com: {e}"))?;

    let final_url = resp.url().to_string();
    let html = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading Gemini HTML: {e}"))?;

    let re_snlm0e = Regex::new(r#""SNlM0e"\s*:\s*"([^"]+)""#).unwrap();
    let snlm0e = re_snlm0e
        .captures(&html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    if snlm0e.is_none() {
        eprintln!("[RustGeminiBridge] WARNING: SNlM0e missing (final_url={final_url})");
    }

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

/// The answer so far in one line of Gemini's reply. Each line repeats all of it.
fn answer_in(line: &str) -> Option<String> {
    let outer = serde_json::from_str::<Value>(line.trim()).ok()?;
    outer
        .as_array()?
        .iter()
        .filter(|frame| frame[0] == "wrb.fr")
        .filter_map(|frame| serde_json::from_str::<Value>(frame[2].as_str()?).ok())
        .filter_map(|inner| Some(inner[4][0][1][0].as_str()?.to_string()))
        .max_by_key(String::len)
}

/// Asks Gemini and calls `grew` with the whole answer each time it gets longer.
/// Stops when `grew` says that nobody is listening any more.
async fn send_gemini_prompt(
    state: &AppState,
    prompt: &str,
    mut grew: impl FnMut(&str) -> bool,
) -> Result<String, String> {
    let cookie_header = state.cookie_header.read().await.clone();
    if cookie_header.is_empty() {
        return Err(NO_LOGIN.to_string());
    }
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
        "{}/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate?bl={}&f.sid={}&hl=en&_reqid={}&rt=c",
        state.google,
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
    let Some(at) = snlm0e else {
        return Err(
            "Missing SNlM0e XSRF token: session cookie expired or proxy region blocked login"
                .to_string(),
        );
    };
    let form_body = format!(
        "f.req={}&at={}&",
        urlencoding::encode(&f_req),
        urlencoding::encode(&at)
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded;charset=UTF-8"),
    );
    headers.insert(ORIGIN, HeaderValue::from_static("https://gemini.google.com"));
    headers.insert(REFERER, HeaderValue::from_static("https://gemini.google.com/"));
    headers.insert("X-Same-Domain", HeaderValue::from_static("1"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36",
        ),
    );
    headers.insert(
        COOKIE,
        HeaderValue::from_str(&cookie_header).map_err(|e| e.to_string())?,
    );

    let mut resp = state
        .http
        .post(&url)
        .headers(headers)
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("StreamGenerate request failed: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        let said = resp.text().await.unwrap_or_default();
        return Err(format!("Gemini HTTP {status}: {}", said.chars().take(300).collect::<String>()));
    }

    let (mut waiting, mut answer, mut start) = (Vec::new(), String::new(), String::new());
    loop {
        let chunk = resp.chunk().await.map_err(|e| format!("Failed reading StreamGenerate body: {e}"))?;
        let ended = chunk.is_none();
        waiting.extend_from_slice(&chunk.unwrap_or_default());
        if ended {
            waiting.push(b'\n');
        }
        // Chunks cut lines and letters anywhere, so only whole lines are read.
        while let Some(end) = waiting.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = waiting.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            if start.len() < 300 {
                start.push_str(&line);
            }
            if let Some(longer) = answer_in(&line).filter(|a| a.len() > answer.len()) {
                answer = longer;
                if !grew(&answer) {
                    return Ok(answer);
                }
            }
        }
        if ended {
            break;
        }
    }
    if answer.is_empty() {
        return Err(format!(
            "No assistant text parsed from Gemini response (first 300 chars): {}",
            start.chars().take(300).collect::<String>()
        ));
    }
    Ok(answer)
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

/// Like `send_gemini_prompt`, once more with a fresh session if nothing came.
async fn ask(state: &AppState, prompt: &str, mut grew: impl FnMut(&str) -> bool) -> Result<String, String> {
    let _guard = state.gemini_lock.lock().await;
    let mut began = false;
    let first = send_gemini_prompt(state, prompt, |text| {
        began = true;
        grew(text)
    })
    .await;
    match &first {
        Ok(_) => return first,
        Err(_) if began => return first,
        Err(err) if err.contains("429") => {
            sleep(Duration::from_secs(8)).await;
            let retry = send_gemini_prompt(state, prompt, &mut grew).await;
            if retry.is_ok() {
                return retry;
            }
            return retry;
        }
        Err(_) => {}
    }
    let cookie_header = state.cookie_header.read().await.clone();
    if cookie_header.is_empty() {
        return first;
    }
    *state.tokens.write().await = fetch_session_tokens(&state.http, &state.google, &cookie_header).await?;
    send_gemini_prompt(state, prompt, grew).await
}

fn failed(status: StatusCode, why: &str) -> Response {
    let body = json!({"error": {"message": why, "type": "bridge_error"}});
    (status, Json(body)).into_response()
}

const NO_LOGIN: &str = "There is no Gemini login yet. Run on your computer: gemini-bridge cookies setup";

/// Whether the login still works. Gemini gives the token SNlM0e only to somebody who is signed in.
async fn session(State(state): State<Arc<AppState>>) -> Response {
    let cookie_header = state.cookie_header.read().await.clone();
    if cookie_header.is_empty() {
        return Json(json!({"signed_in": false})).into_response();
    }
    match fetch_session_tokens(&state.http, &state.google, &cookie_header).await {
        Ok(tokens) => Json(json!({"signed_in": tokens.snlm0e.is_some()})).into_response(),
        Err(why) => failed(StatusCode::BAD_GATEWAY, &why),
    }
}

#[derive(Deserialize)]
struct NewLogin {
    cookie_header: String,
}

/// Takes a new login, but only one that works.
async fn renew_session(State(state): State<Arc<AppState>>, Json(new): Json<NewLogin>) -> Response {
    let cookie_header = new.cookie_header.trim();
    if cookie_header.is_empty() || HeaderValue::from_str(cookie_header).is_err() {
        return failed(StatusCode::BAD_REQUEST, "That is no login");
    }
    match fetch_session_tokens(&state.http, &state.google, cookie_header).await {
        Ok(tokens) if tokens.snlm0e.is_some() => {
            *state.cookie_header.write().await = cookie_header.to_string();
            *state.tokens.write().await = tokens;
            println!("[RustGeminiBridge] There is a new Gemini login.");
            Json(json!({"signed_in": true})).into_response()
        }
        Ok(_) => failed(StatusCode::BAD_REQUEST, "Gemini does not accept this login, so the old one was kept"),
        Err(why) => failed(StatusCode::BAD_GATEWAY, &why),
    }
}

static COUNT: AtomicU64 = AtomicU64::new(0);

/// A name nothing else has, for answers and tool calls.
fn unique(kind: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    format!("{kind}-{now:x}{:x}", COUNT.fetch_add(1, Ordering::Relaxed))
}

fn tool_calls(calls: &[Value]) -> Vec<Value> {
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| json!({"index": index, "id": unique("call"), "type": "function", "function": call}))
        .collect()
}

async fn chat_completions(State(state): State<Arc<AppState>>, Json(req): Json<ChatRequest>) -> Response {
    let Some(prompt) = req.prompt() else {
        return failed(StatusCode::BAD_REQUEST, "No message to answer");
    };
    let created = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let id = unique("chatcmpl");
    if req.stream {
        return stream(state, req, prompt, id, created).await;
    }
    let answer = match ask(&state, &prompt, |_| true).await {
        Ok(answer) => split(&without_marks(&answer), req.offered()),
        Err(why) => Err(why),
    };
    match answer {
        Ok((text, calls)) => {
            let mut message = json!({"role": "assistant", "content": text});
            if !calls.is_empty() {
                message["tool_calls"] = json!(tool_calls(&calls));
            }
            let reason = if calls.is_empty() { "stop" } else { "tool_calls" };
            Json(json!({"id": id, "object": "chat.completion", "created": created, "model": req.model,
                "choices": [{"index": 0, "message": message, "finish_reason": reason}]}))
            .into_response()
        }
        Err(why) => failed(StatusCode::BAD_GATEWAY, &why),
    }
}

/// The answer while it is being written, in the format of OpenAI's streams.
async fn stream(state: Arc<AppState>, req: ChatRequest, prompt: String, id: String, created: u64) -> Response {
    let (tx, mut rx) = mpsc::unbounded_channel::<Result<Value, String>>();
    let model = req.model.clone();
    tokio::spawn(async move {
        let tools = !req.offered().is_empty();
        let mut sent = String::new();
        let mut pass_on = |text: &str| {
            // Gemini sometimes rewrites what it wrote; what is sent is sent.
            if let Some(new) = text.strip_prefix(sent.as_str()).filter(|new| !new.is_empty()) {
                let _ = tx.send(Ok(json!({"delta": {"content": new}, "finish_reason": null})));
                sent = text.to_string();
            }
            !tx.is_closed()
        };
        let answer = ask(&state, &prompt, |text| pass_on(settled(&without_marks(text), tools))).await;
        match answer.and_then(|answer| split(&without_marks(&answer), req.offered())) {
            Ok((text, calls)) => {
                pass_on(&text);
                if !calls.is_empty() {
                    let _ = tx.send(Ok(json!({"delta": {"tool_calls": tool_calls(&calls)}, "finish_reason": null})));
                }
                let reason = if calls.is_empty() { "stop" } else { "tool_calls" };
                let _ = tx.send(Ok(json!({"delta": {}, "finish_reason": reason})));
            }
            Err(why) => _ = tx.send(Err(why)),
        }
    });

    // A failure before the first word can still be told with a proper status.
    let first = match rx.recv().await {
        Some(Ok(first)) => first,
        Some(Err(why)) => return failed(StatusCode::BAD_GATEWAY, &why),
        None => return failed(StatusCode::BAD_GATEWAY, "The answer broke off"),
    };
    let line = move |mut choice: Value| {
        choice["index"] = json!(0);
        let chunk = json!({"id": id, "object": "chat.completion.chunk", "created": created, "model": model, "choices": [choice]});
        format!("data: {chunk}\n\n")
    };
    let begin = line(json!({"delta": {"role": "assistant", "content": ""}, "finish_reason": null})) + &line(first);
    let rest = futures_util::stream::unfold(Some((rx, line)), |open| async {
        let (mut rx, line) = open?;
        Some(match rx.recv().await {
            Some(Ok(choice)) => (line(choice), Some((rx, line))),
            Some(Err(why)) => (format!("data: {}\n\n", json!({"error": {"message": why, "type": "bridge_error"}})), None),
            None => ("data: [DONE]\n\n".to_string(), None),
        })
    });
    let body = futures_util::StreamExt::chain(futures_util::stream::iter([begin]), rest);
    let body = futures_util::StreamExt::map(body, |text| Ok::<_, Infallible>(Bytes::from(text)));
    ([("content-type", "text/event-stream"), ("cache-control", "no-cache")], Body::from_stream(body)).into_response()
}

fn routes(state: Arc<AppState>) -> Router {
    let protected_v1 = Router::new()
        .route("/models", get(list_models))
        .route("/chat/completions", post(chat_completions))
        .route("/session", get(session).post(renew_session))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024));

    Router::new()
        .route("/", get(health))
        .nest("/v1", protected_v1)
        .with_state(state)
}

#[tokio::main]
async fn main() {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if arguments.first().is_some_and(|first| first == "cookies") {
        if let Err(why) = cookies::command(arguments.get(1).map(String::as_str)).await {
            eprintln!("{why}");
            std::process::exit(1);
        }
        return;
    }

    let file_cfg: Option<CookieConfig> = fs::read_to_string("gemini_cookies.json")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    // Without a login the server waits until the computer of the user sends one.
    let cookie_header = env::var("COOKIE_HEADER").unwrap_or_else(|_| match &file_cfg {
        Some(cfg) if !cfg.cookie_header.trim().is_empty() => cfg.cookie_header.clone(),
        Some(cfg) if !cfg.psid.trim().is_empty() => {
            let mut h = format!("__Secure-1PSID={}", cfg.psid.trim());
            if !cfg.psidts.trim().is_empty() {
                h.push_str(&format!("; __Secure-1PSIDTS={}", cfg.psidts.trim()));
            }
            h
        }
        _ => String::new(),
    });
    let cookie_header = cookie_header.trim().to_string();

    // Without a key anyone could use this account, so there is no default.
    let api_key = env::var("API_KEY")
        .ok()
        .or_else(|| file_cfg.as_ref().map(|c| c.api_key.clone()))
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .expect("Set the API_KEY env var, or api_key in gemini_cookies.json");

    let port = env::var("PORT").unwrap_or_else(|_| "8000".to_string());
    let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let bind_addr = format!("{host}:{port}");

    let http = Client::builder()
        .read_timeout(Duration::from_secs(60))
        .timeout(Duration::from_secs(180))
        .build()
        .expect("Failed to build HTTP client");

    let google = "https://gemini.google.com".to_string();
    let tokens = if cookie_header.is_empty() {
        println!("[RustGeminiBridge] {NO_LOGIN}");
        SessionTokens::default()
    } else {
        println!("[RustGeminiBridge] Fetching session metadata...");
        let tokens = fetch_session_tokens(&http, &google, &cookie_header)
            .await
            .expect("Startup metadata fetch failed");
        println!("[RustGeminiBridge] bl={}, SNlM0e={}", tokens.bl, tokens.snlm0e.is_some());
        tokens
    };
    println!("[RustGeminiBridge] Listening on http://{bind_addr}");

    let state = Arc::new(AppState {
        http,
        google,
        cookie_header: RwLock::new(cookie_header),
        api_key,
        tokens: RwLock::new(tokens),
        gemini_lock: Mutex::new(()),
    });

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .expect("Failed to bind port");
    axum::serve(listener, routes(state)).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        address
    }

    /// Plays Gemini: only the login "good" is signed in, and "down" gets an error.
    async fn fake_gemini() -> String {
        let page = |headers: HeaderMap| async move {
            match headers.get(COOKIE).and_then(|c| c.to_str().ok()).unwrap_or_default() {
                "good" => (StatusCode::OK, r#"{"SNlM0e":"token","cfb2h":"build"}"#),
                "down" => (StatusCode::SERVICE_UNAVAILABLE, ""),
                _ => (StatusCode::OK, r#"{"cfb2h":"build"}"#),
            }
        };
        let answer = |headers: HeaderMap| async move {
            assert_eq!(headers[COOKIE], "good");
            let inner = json!([null, null, null, null, [["id", ["Hello!"]]]]).to_string();
            json!([["wrb.fr", null, inner]]).to_string()
        };
        let path = "/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate";
        serve(Router::new().route("/app", get(page)).route(path, post(answer))).await
    }

    #[tokio::test]
    async fn a_new_login_is_taken_without_a_restart_but_only_when_it_works() {
        let state = Arc::new(AppState {
            http: Client::new(),
            google: fake_gemini().await,
            cookie_header: RwLock::new(String::new()),
            api_key: "key".into(),
            tokens: RwLock::new(SessionTokens::default()),
        gemini_lock: Mutex::new(()),
        });
        let server = serve(routes(state.clone())).await;
        let http = Client::new();
        let session = format!("{server}/v1/session");
        let send = |key: &str, login: &str| {
            let body = json!({"cookie_header": login}).to_string();
            http.post(&session).bearer_auth(key).header(CONTENT_TYPE, "application/json").body(body).send()
        };
        let signed_in = || async {
            let text = http.get(&session).bearer_auth("key").send().await.unwrap().text().await.unwrap();
            serde_json::from_str::<Value>(&text).unwrap()["signed_in"].clone()
        };
        let chat = || async {
            let body = json!({"model": "m", "messages": [{"role": "user", "content": "Hi"}]}).to_string();
            let request = http.post(format!("{server}/v1/chat/completions")).bearer_auth("key");
            let answer = request.header(CONTENT_TYPE, "application/json").body(body).send().await.unwrap();
            (answer.status().as_u16(), answer.text().await.unwrap())
        };

        // Nobody has signed in yet.
        assert_eq!(signed_in().await, false);
        let (status, text) = chat().await;
        assert!(status == 502 && text.contains("cookies setup"), "{status} {text}");

        // A stranger can neither look nor send.
        assert_eq!(http.get(&session).send().await.unwrap().status(), 401);
        assert_eq!(send("wrong", "good").await.unwrap().status(), 401);
        assert_eq!(signed_in().await, false);

        assert_eq!(send("key", "good").await.unwrap().status(), 200);
        assert_eq!(signed_in().await, true);
        let (status, text) = chat().await;
        assert!(status == 200 && text.contains("Hello!"), "{status} {text}");

        // What does not work never replaces what does.
        for (login, status) in [("old", 400), ("", 400), ("bad\nline", 400), ("down", 502)] {
            assert_eq!(send("key", login).await.unwrap().status(), status, "{login:?}");
            assert_eq!(*state.cookie_header.read().await, "good");
        }

        // An outage of Gemini does not look like an ended login.
        *state.cookie_header.write().await = "down".into();
        assert_eq!(http.get(&session).bearer_auth("key").send().await.unwrap().status(), 502);
    }
}
