//! Keeps the Gemini login of the server fresh. This part runs on the computer of the user: a
//! browser profile of its own stays signed in, and its login goes to the server whenever the one
//! there has stopped working.

use std::{
    env, fs,
    io::{self, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tungstenite::{client, Message, WebSocket};

const TASK: &str = "My Gemini cookies";
const GEMINI: &str = "https://gemini.google.com/app";
const SIGN_IN: &str = "https://accounts.google.com/ServiceLogin?continue=https://gemini.google.com/app";
const HELP: &str = "gemini-bridge cookies setup   sign in once, then look after the login
gemini-bridge cookies now     send the login to the server at once
gemini-bridge cookies watch   send it only when the one on the server does not work any more
gemini-bridge cookies stop    end the automatic check";

const RENDER: &str = "https://api.render.com/v1";

/// The server needs only these. The rest of the Google account stays on this computer.
const NEEDED: [&str; 2] = ["__Secure-1PSID", "__Secure-1PSIDTS"];

type Result<T> = std::result::Result<T, String>;

/// Where the login goes.
#[derive(Serialize, Deserialize)]
struct Server {
    address: String,
    api_key: String,
    #[serde(default)]
    render: Option<Render>,
}

/// The service on render.com, when the login is to be kept in its settings too. Without that the
/// server forgets it each time Render restarts it.
#[derive(Serialize, Deserialize)]
struct Render {
    service: String,
    api_key: String,
}

pub async fn command(what: Option<&str>) -> Result<()> {
    match what {
        Some("setup") => setup().await,
        Some("now") => now(&Server::load()?).await,
        Some("watch") => watch(&Server::load()?).await,
        Some("stop") => stop(),
        _ => Err(HELP.to_string()),
    }
}

// ---------------------------------------------------------------- the commands

async fn setup() -> Result<()> {
    let address = checked_address(&question("Address of your server (https://...)")?)?;
    let api_key = question("API key of your server")?;
    let mut server = Server { address, api_key, render: None };
    // Asked first, so that a wrong key is noticed before the sign-in.
    works(&server).await?;
    let service = entered("Render service, srv-... (only Enter: do not save the login on Render)")?;
    if !service.is_empty() {
        let render = Render { service: checked_service(&service)?, api_key: question("Render API key, rnd_...")? };
        println!("Found on Render: {}", render.name(RENDER).await?);
        server.render = Some(render);
    }
    server.save()?;
    println!(
        "A browser window opens. Sign in to Gemini there, best with a SPARE Google account.\n\
         Then close the window."
    );
    // How the browser ended does not matter: whether there is a login is looked at next.
    browser(&home()?.join("browser"))?
        .arg(SIGN_IN)
        .status()
        .map_err(|e| format!("The browser could not be started: {e}"))?;
    now(&server).await?;
    watch_by_itself()?;
    println!(
        "Done. Every 30 minutes this computer checks whether the server needs a new login, and\n\
         sends one when it does. To end that: gemini-bridge cookies stop"
    );
    Ok(())
}

async fn now(server: &Server) -> Result<()> {
    let profile = home()?.join("browser");
    if !profile.exists() {
        return Err("Nobody has signed in yet. Start with: gemini-bridge cookies setup".into());
    }
    let cookies = read_cookies(&profile, GEMINI, &[])?;
    let Some(login) = login(&cookies) else {
        return Err("The browser is not signed in to Gemini, so the login on the server was left as \
                    it is. Sign in again with: gemini-bridge cookies setup"
            .into());
    };
    send(server, &login).await?;
    println!("The new Gemini login is on the server, and it works.");
    if let Some(render) = &server.render {
        let saved = render.save(RENDER, &login).await;
        saved.map_err(|why| format!("But it could not be saved on Render: {why}"))?;
        println!("It is saved on Render as COOKIE_HEADER too. Render restarts the server with it.");
    }
    Ok(())
}

async fn watch(server: &Server) -> Result<()> {
    if works(server).await? {
        println!("The login on the server still works.");
        return Ok(());
    }
    now(server).await
}

fn stop() -> Result<()> {
    powershell(&format!("Unregister-ScheduledTask -TaskName '{TASK}' -Confirm:$false"))?;
    println!(
        "This computer does not look after the login any more. The browser with the login is in {}; \
         delete that folder to sign out here.",
        home()?.join("browser").display()
    );
    Ok(())
}

fn question(text: &str) -> Result<String> {
    Some(entered(text)?).filter(|answer| !answer.is_empty()).ok_or_else(|| "Nothing was entered.".into())
}

fn entered(text: &str) -> Result<String> {
    print!("{text}: ");
    let mut answer = String::new();
    io::stdout().flush().and_then(|()| io::stdin().read_line(&mut answer)).map_err(|e| e.to_string())?;
    Ok(answer.trim().to_string())
}

// ---------------------------------------------------------------- the server

impl Server {
    fn file() -> Result<PathBuf> {
        Ok(home()?.join("server.json"))
    }

    fn load() -> Result<Self> {
        let text = fs::read_to_string(Self::file()?)
            .map_err(|_| "Nothing is set up yet. Start with: gemini-bridge cookies setup")?;
        serde_json::from_str(&text).map_err(|e| format!("server.json has a mistake in it: {e}"))
    }

    fn save(&self) -> Result<()> {
        fs::create_dir_all(home()?).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(Self::file()?, text).map_err(|e| e.to_string())
    }
}

/// A login must never travel unencrypted, except inside this computer.
fn checked_address(address: &str) -> Result<String> {
    let url = reqwest::Url::parse(address.trim()).map_err(|e| format!("That is no address: {e}"))?;
    let here = matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
    if url.scheme() != "https" && !(url.scheme() == "http" && here) {
        return Err("The address has to begin with https://".into());
    }
    Ok(url.origin().ascii_serialization())
}

/// Servers that sleep when nobody uses them need a while for the first answer. A redirect could
/// carry the login to somebody else, so none is followed.
fn http() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

async fn answer(request: reqwest::RequestBuilder) -> Result<Value> {
    let response = request.send().await.map_err(|e| format!("The server could not be reached: {e}"))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    if status == 404 {
        return Err("The server is an older version without /v1/session. Deploy the new one first.".into());
    }
    if !status.is_success() {
        let why = body["error"]["message"].as_str().unwrap_or("no reason given");
        return Err(format!("The server answered {status}: {why}"));
    }
    Ok(body)
}

async fn works(server: &Server) -> Result<bool> {
    let url = format!("{}/v1/session", server.address);
    let body = answer(http()?.get(url).bearer_auth(&server.api_key)).await?;
    body["signed_in"].as_bool().ok_or_else(|| "The server gave an answer that makes no sense".into())
}

async fn send(server: &Server, login: &str) -> Result<()> {
    let url = format!("{}/v1/session", server.address);
    let request = http()?.post(url).bearer_auth(&server.api_key);
    answer(request.json(&json!({ "cookie_header": login }))).await.map(|_| ())
}

// ---------------------------------------------------------------- render.com

/// The id of a service, also out of the address of its page in Render's dashboard.
fn checked_service(text: &str) -> Result<String> {
    text.split('/')
        .find(|part| part.starts_with("srv-") && part[4..].chars().all(|c| c.is_ascii_alphanumeric()) && part.len() > 4)
        .map(str::to_string)
        .ok_or_else(|| "That is no Render service. Its id begins with srv-".into())
}

impl Render {
    async fn ask(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let response = request.bearer_auth(&self.api_key).send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("Render answered {status}: {}", body["message"].as_str().unwrap_or("no reason given")));
        }
        Ok(body)
    }

    async fn name(&self, api: &str) -> Result<String> {
        let service = self.ask(http()?.get(format!("{api}/services/{}", self.service))).await?;
        Ok(service["name"].as_str().unwrap_or("a service without a name").to_string())
    }

    /// Render uses a changed setting only after a deploy. The program itself is not built again.
    async fn save(&self, api: &str, login: &str) -> Result<()> {
        let service = format!("{api}/services/{}", self.service);
        let setting = http()?.put(format!("{service}/env-vars/COOKIE_HEADER"));
        self.ask(setting.json(&json!({ "value": login }))).await?;
        let deploy = http()?.post(format!("{service}/deploys"));
        self.ask(deploy.json(&json!({ "deployMode": "deploy_only" }))).await?;
        Ok(())
    }
}

// ---------------------------------------------------------------- the browser

/// Everything of this program on this computer, with a browser profile apart from the user's own.
fn home() -> Result<PathBuf> {
    let home = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
    Ok(PathBuf::from(home.ok_or("This computer has no home folder")?).join(".mygemini"))
}

fn browser(folder: &Path) -> Result<Command> {
    let program = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(|name| env::var_os(name).map(PathBuf::from))
        .flat_map(|folder| {
            ["Google/Chrome/Application/chrome.exe", "Microsoft/Edge/Application/msedge.exe"]
                .map(|file| folder.join(file))
        })
        .chain(["/usr/bin/google-chrome", "/usr/bin/chromium"].map(PathBuf::from))
        .find(|file| file.exists())
        .ok_or("Neither Chrome nor Edge is on this computer")?;
    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let mut command = Command::new(program);
    command
        .arg(format!("--user-data-dir={}", folder.display()))
        .args(["--no-first-run", "--no-default-browser-check", "--disable-background-mode"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

/// Opens `page` without a window, so that Google renews the login itself, and reads the cookies.
/// Tests give the browser some cookies first.
fn read_cookies(folder: &Path, page: &str, given: &[Value]) -> Result<Vec<Value>> {
    let port_file = folder.join("DevToolsActivePort");
    let _ = fs::remove_file(&port_file);
    let mut running = browser(folder)?
        .args(["--headless=new", "--remote-debugging-port=0", "about:blank"])
        .spawn()
        .map_err(|e| format!("The browser could not be started: {e}"))?;
    let result = talk(&port_file, page, given);
    end(&mut running);
    result
}

fn talk(port_file: &Path, page: &str, given: &[Value]) -> Result<Vec<Value>> {
    let started = Instant::now();
    let address = loop {
        let text = fs::read_to_string(port_file).unwrap_or_default();
        if let Some((port, path)) = text.split_once('\n').filter(|(_, path)| !path.is_empty()) {
            break format!("127.0.0.1:{}{}", port.trim(), path.trim());
        }
        if started.elapsed() > Duration::from_secs(30) {
            return Err("The browser did not answer. Close its sign-in window if it is still open".into());
        }
        sleep(Duration::from_millis(200));
    };
    let stream = TcpStream::connect(address.split('/').next().unwrap_or_default()).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
    let (mut socket, _) =
        client(format!("ws://{address}"), stream).map_err(|e| format!("The browser did not answer: {e}"))?;
    if !given.is_empty() {
        ask(&mut socket, 1, "Storage.setCookies", json!({ "cookies": given }))?;
    }
    ask(&mut socket, 2, "Target.createTarget", json!({ "url": page }))?;
    // The page needs a moment to renew the login.
    sleep(Duration::from_secs(if given.is_empty() { 15 } else { 1 }));
    let answer = ask(&mut socket, 3, "Storage.getCookies", json!({}))?;
    let _ = ask(&mut socket, 4, "Browser.close", json!({}));
    Ok(answer["cookies"].as_array().cloned().unwrap_or_default())
}

fn ask(socket: &mut WebSocket<TcpStream>, id: u32, method: &str, what: Value) -> Result<Value> {
    let question = json!({ "id": id, "method": method, "params": what });
    socket.send(Message::text(question.to_string())).map_err(|e| e.to_string())?;
    loop {
        let Message::Text(text) = socket.read().map_err(|e| e.to_string())? else { continue };
        let answer: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if answer["id"] == id {
            return match answer.get("error") {
                Some(error) => Err(format!("The browser refused {method}: {}", error["message"])),
                None => Ok(answer["result"].clone()),
            };
        }
    }
}

fn end(running: &mut Child) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        if matches!(running.try_wait(), Ok(Some(_))) {
            return;
        }
        sleep(Duration::from_millis(200));
    }
    let _ = running.kill();
    let _ = running.wait();
}

/// What the server needs out of all cookies, or nothing when nobody is signed in.
fn login(cookies: &[Value]) -> Option<String> {
    let value = |name: &str| {
        cookies
            .iter()
            .find(|cookie| cookie["name"] == name && cookie["domain"] == ".google.com")
            .and_then(|cookie| cookie["value"].as_str())
            .filter(|value| !value.is_empty())
    };
    value(NEEDED[0])?;
    let parts: Vec<String> =
        NEEDED.iter().filter_map(|name| Some(format!("{name}={}", value(name)?))).collect();
    Some(parts.join("; "))
}

// ---------------------------------------------------------------- every 30 minutes

fn watch_by_itself() -> Result<()> {
    if !cfg!(windows) {
        println!("Let your computer start this every 30 minutes: gemini-bridge cookies watch");
        return Ok(());
    }
    // The program is copied, so that building it anew does not get in the way.
    let program = home()?.join("gemini-bridge.exe");
    let this = env::current_exe().map_err(|e| e.to_string())?;
    if this != program {
        fs::copy(this, &program).map_err(|e| format!("The program could not be copied: {e}"))?;
    }
    powershell(&task(&program)).map_err(|why| format!("Windows did not take the task: {why}"))
}

/// `conhost --headless` keeps a black window from flashing up each time.
fn task(program: &Path) -> String {
    let arguments = format!("--headless \"{}\" cookies watch", program.display()).replace('\'', "''");
    format!(
        "$what = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument '{arguments}'; \
         $when = New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(30) \
         -RepetitionInterval (New-TimeSpan -Minutes 30); \
         $how = New-ScheduledTaskSettingsSet -StartWhenAvailable -AllowStartIfOnBatteries \
         -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 10); \
         Register-ScheduledTask -TaskName '{TASK}' -Action $what -Trigger $when -Settings $how -Force"
    )
}

fn powershell(what: &str) -> Result<()> {
    let done = Command::new("powershell")
        .args(["-NoProfile", "-Command", &format!("$ErrorActionPreference = 'Stop'; {what}")])
        .output()
        .map_err(|e| e.to_string())?;
    if done.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&done.stderr).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, domain: &str) -> Value {
        json!({ "name": name, "value": format!("{name}-value"), "domain": domain, "path": "/", "secure": true })
    }

    #[test]
    fn only_what_the_server_needs_leaves_the_computer() {
        let all = [
            cookie("SID", ".google.com"),
            cookie("__Secure-1PSIDTS", ".google.com"),
            cookie("__Secure-1PSID", ".youtube.com"),
            cookie("__Secure-1PSID", ".google.com"),
            cookie("SAPISID", ".google.com"),
        ];
        let wanted = "__Secure-1PSID=__Secure-1PSID-value; __Secure-1PSIDTS=__Secure-1PSIDTS-value";
        assert_eq!(login(&all).as_deref(), Some(wanted));
        assert_eq!(login(&all[..3]), None);
    }

    #[test]
    fn a_render_service_is_found_in_its_address() {
        for text in ["srv-abc123", "https://dashboard.render.com/web/srv-abc123/env"] {
            assert_eq!(checked_service(text).unwrap(), "srv-abc123");
        }
        for wrong in ["", "srv-", "srv-a?b", "https://dashboard.render.com/web"] {
            assert!(checked_service(wrong).is_err(), "{wrong}");
        }
    }

    #[tokio::test]
    async fn the_login_is_saved_on_render_and_then_deployed() {
        use axum::{extract::Request, http::StatusCode, Router};
        use std::sync::{Arc, Mutex};

        let asked = Arc::new(Mutex::new(Vec::new()));
        let notes = asked.clone();
        let app = Router::new().fallback(move |request: Request| {
            let notes = notes.clone();
            async move {
                let key = request.headers()["authorization"].to_str().unwrap().to_string();
                let what = format!("{} {}", request.method(), request.uri());
                let body = axum::body::to_bytes(request.into_body(), 10_000).await.unwrap();
                notes.lock().unwrap().push(format!("{what} {}", String::from_utf8_lossy(&body)));
                if key == "Bearer rnd_right" {
                    (StatusCode::OK, r#"{"name":"mygemini"}"#)
                } else {
                    (StatusCode::UNAUTHORIZED, r#"{"message":"unauthorized"}"#)
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut render = Render { service: "srv-abc".into(), api_key: "rnd_right".into() };
        assert_eq!(render.name(&api).await.unwrap(), "mygemini");
        render.save(&api, "a=b; c=d").await.unwrap();
        assert_eq!(
            asked.lock().unwrap()[..],
            [
                "GET /services/srv-abc ",
                r#"PUT /services/srv-abc/env-vars/COOKIE_HEADER {"value":"a=b; c=d"}"#,
                r#"POST /services/srv-abc/deploys {"deployMode":"deploy_only"}"#,
            ]
        );

        // Nothing is deployed when the setting was not saved.
        render.api_key = "rnd_wrong".into();
        assert!(render.save(&api, "x=y").await.unwrap_err().contains("unauthorized"));
        assert_eq!(asked.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_login_never_travels_unencrypted() {
        assert_eq!(checked_address(" https://me.example.com/v1/ ").unwrap(), "https://me.example.com");
        assert_eq!(checked_address("http://localhost:8000").unwrap(), "http://localhost:8000");
        for wrong in ["http://me.example.com", "http://localhost.example.com", "me.example.com", "ftp://localhost"] {
            assert!(checked_address(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    #[ignore = "needs Chrome or Edge and the internet"]
    fn a_browser_that_is_not_signed_in_is_noticed() {
        let folder = env::temp_dir().join(format!("mygemini-out-{}", std::process::id()));
        let cookies = read_cookies(&folder, GEMINI, &[]);
        let _ = fs::remove_dir_all(&folder);
        let cookies = cookies.unwrap();
        // Google was really asked: it gives everybody some cookies.
        assert!(cookies.iter().any(|cookie| cookie["domain"] == ".google.com"), "{cookies:?}");
        assert_eq!(login(&cookies), None);
    }

    #[test]
    #[ignore = "needs Chrome or Edge"]
    fn a_real_browser_gives_its_login() {
        let folder = env::temp_dir().join(format!("mygemini-{}", std::process::id()));
        let mut given = [cookie("__Secure-1PSID", ".google.com"), cookie("SID", ".google.com")];
        given.iter_mut().for_each(|cookie| cookie["expires"] = json!(1_900_000_000));
        let cookies = read_cookies(&folder, "about:blank", &given);
        let _ = fs::remove_dir_all(&folder);
        assert_eq!(login(&cookies.unwrap()).as_deref(), Some("__Secure-1PSID=__Secure-1PSID-value"));
    }
}
