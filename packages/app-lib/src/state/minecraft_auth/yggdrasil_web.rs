//! Browser-based sign-in for Yggdrasil services that expose a web login page.
//!
//! The login page lives on the service website and hands a Yggdrasil token
//! back to the launcher through a loopback HTTP callback, so no password ever
//! reaches the launcher. Each flow binds the callback to a random `state`
//! value and to a listener the launcher opened for that single sign-in.

use super::Credentials;
use super::yggdrasil::{
    YggdrasilMetadata, YggdrasilProfile, build_web_login_url,
    create_credentials, fetch_yggdrasil_metadata,
};
use crate::ErrorKind;
use crate::state::store::Handle;
use crate::util::network::tcp_listen_any_loopback;
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use rand::RngCore;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

/// How long a single browser sign-in may take before its flow is discarded.
const WEB_LOGIN_LIFETIME: Duration = Duration::from_secs(600);

/// Path the service posts the result back to.
const CALLBACK_PATH: &str = "/auth-response";

/// Largest request this callback server accepts; real callbacks are a few
/// hundred bytes.
const MAX_REQUEST_SIZE: usize = 16 * 1024;

/// What the frontend needs to open the sign-in page.
#[derive(Debug, Clone, Serialize)]
pub struct YggdrasilWebLoginStart {
    /// Identifier to pass to [`finish_yggdrasil_web_login`] once the browser
    /// reports back.
    pub flow_id: Uuid,
    /// URL of the service sign-in page, opened in the user's browser.
    pub authorization_url: String,
}

struct WebLoginFlow {
    created: Instant,
    api_root: String,
    server_name: String,
    receiver: oneshot::Receiver<crate::Result<WebLoginCallback>>,
    cancel: oneshot::Sender<()>,
}

/// The token and profile a completed sign-in hands back.
#[derive(Debug)]
struct WebLoginCallback {
    access_token: String,
    client_token: String,
    profile: YggdrasilProfile,
}

static PENDING_WEB_LOGINS: LazyLock<Mutex<HashMap<Uuid, WebLoginFlow>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Opens a loopback listener and returns the sign-in page the frontend should
/// open in the user's browser.
pub async fn begin_yggdrasil_web_login(
    api_root: &str,
) -> crate::Result<YggdrasilWebLoginStart> {
    let metadata = fetch_yggdrasil_metadata(api_root).await?;
    let listener = tcp_listen_any_loopback().await?;
    let port = listener.local_addr()?.port();
    let callback_url = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let state = random_state();
    let authorization_url =
        build_web_login_url(&metadata, &callback_url, &state)?;
    let flow_id = Uuid::new_v4();

    let (sender, receiver) = oneshot::channel();
    let (cancel, cancelled) = oneshot::channel();
    let expected_state = state.clone();
    tokio::spawn(async move {
        let result =
            accept_callback(listener, &expected_state, cancelled).await;
        let _ = sender.send(result);
    });

    let api_root = metadata.api_root;
    let flow = WebLoginFlow {
        created: Instant::now(),
        api_root: api_root.clone(),
        server_name: metadata.server_name,
        receiver,
        cancel,
    };
    let mut flows = PENDING_WEB_LOGINS.lock().await;
    flows.retain(|_, flow| flow.created.elapsed() < WEB_LOGIN_LIFETIME);
    // A retry replaces the attempt before it: otherwise the old listener would
    // keep its port open and compete for a callback the user already gave up on.
    let superseded: Vec<Uuid> = flows
        .iter()
        .filter(|(_, flow)| flow.api_root == api_root)
        .map(|(id, _)| *id)
        .collect();
    for id in superseded {
        if let Some(flow) = flows.remove(&id) {
            let _ = flow.cancel.send(());
        }
    }
    flows.insert(flow_id, flow);
    drop(flows);

    Ok(YggdrasilWebLoginStart {
        flow_id,
        authorization_url: authorization_url.to_string(),
    })
}

/// Waits for the browser to report a completed sign-in and stores the
/// resulting account.
pub async fn finish_yggdrasil_web_login(
    flow_id: Uuid,
    handle: &Handle,
) -> crate::Result<Credentials> {
    let flow = PENDING_WEB_LOGINS
        .lock()
        .await
        .remove(&flow_id)
        .ok_or_else(|| {
            ErrorKind::InputError(
                "The web sign-in session has expired. Start it again."
                    .to_string(),
            )
            .as_error()
        })?;

    let remaining = WEB_LOGIN_LIFETIME
        .saturating_sub(flow.created.elapsed())
        .max(Duration::from_secs(1));
    let received = tokio::time::timeout(remaining, flow.receiver)
        .await
        .map_err(|_| {
            ErrorKind::OtherError(
                "Timed out waiting for the browser sign-in to finish"
                    .to_string(),
            )
            .as_error()
        })?;
    let callback = received.map_err(|_| {
        ErrorKind::OtherError(
            "The browser sign-in was cancelled before it finished".to_string(),
        )
        .as_error()
    })??;

    let login = callback.profile.name.clone();
    let credentials = create_credentials(
        callback.profile,
        callback.access_token,
        callback.client_token,
        YggdrasilMetadata {
            api_root: flow.api_root,
            server_name: flow.server_name,
            homepage: None,
            raw: String::new(),
        },
        &login,
    );
    credentials.upsert(handle).await?;
    Ok(credentials)
}

/// Stops a pending flow, for example when the user closes the sign-in dialog.
pub async fn cancel_yggdrasil_web_login(flow_id: Uuid) {
    let mut flows = PENDING_WEB_LOGINS.lock().await;
    if let Some(flow) = flows.remove(&flow_id) {
        let _ = flow.cancel.send(());
    }
}

/// Accepts the callback connection, validates it and reports the token.
async fn accept_callback(
    listener: TcpListener,
    expected_state: &str,
    mut cancelled: oneshot::Receiver<()>,
) -> crate::Result<WebLoginCallback> {
    let deadline = tokio::time::Instant::now() + WEB_LOGIN_LIFETIME;
    loop {
        let accept = tokio::time::timeout_at(deadline, listener.accept());
        let accepted = tokio::select! {
            _ = &mut cancelled => {
                return Err(ErrorKind::OtherError(
                    "The browser sign-in was cancelled".to_string(),
                )
                .as_error());
            }
            accepted = accept => accepted.map_err(|_| {
                ErrorKind::OtherError(
                    "Timed out waiting for the browser sign-in to finish"
                        .to_string(),
                )
                .as_error()
            })?,
        };
        let (mut stream, _) = accepted?;
        match handle_connection(&mut stream, expected_state).await {
            Ok(Some(callback)) => return Ok(callback),
            Ok(None) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Reads one HTTP request and answers it. Returns the callback payload when
/// this request carried a valid, completed sign-in.
async fn handle_connection(
    stream: &mut tokio::net::TcpStream,
    expected_state: &str,
) -> crate::Result<Option<WebLoginCallback>> {
    let request =
        match read_request(stream).await {
            Ok(request) => request,
            Err(error) => {
                let _ = respond(stream, 400, "Bad Request", &error_page(
                "Sign-in failed",
                "The browser sent a request this launcher could not read.",
            ))
            .await;
                return Err(error);
            }
        };

    let path = request.path.split('?').next().unwrap_or_default();
    if path != CALLBACK_PATH {
        respond(
            stream,
            404,
            "Not Found",
            &error_page(
                "Nothing here",
                "This address only accepts sign-in results from the service.",
            ),
        )
        .await?;
        return Ok(None);
    }

    let params = request.params;
    if let Some(error) = params.get("error") {
        let description = params
            .get("error_description")
            .map(String::as_str)
            .unwrap_or(error);
        respond(
            stream,
            400,
            "Bad Request",
            &error_page("Sign-in failed", description),
        )
        .await?;
        return Err(ErrorKind::OtherError(format!(
            "The service reported a sign-in failure: {description}"
        ))
        .as_error());
    }

    if params.get("state").map(String::as_str) != Some(expected_state) {
        respond(stream, 401, "Unauthorized", &error_page(
            "Sign-in rejected",
            "This result does not belong to the sign-in this launcher started.",
        ))
        .await?;
        return Err(ErrorKind::InputError(
            "The browser sign-in result failed the state check".to_string(),
        )
        .as_error());
    }

    let callback = match parse_callback(&params) {
        Ok(callback) => callback,
        Err(error) => {
            let _ = respond(
                stream,
                400,
                "Bad Request",
                &error_page(
                    "Sign-in failed",
                    "The service did not send a usable account.",
                ),
            )
            .await;
            return Err(error);
        }
    };

    respond(stream, 200, "OK", &success_page(&callback.profile.name)).await?;
    Ok(Some(callback))
}

fn parse_callback(
    params: &HashMap<String, String>,
) -> crate::Result<WebLoginCallback> {
    let access_token = params
        .get("accessToken")
        .or_else(|| params.get("access_token"))
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| {
            ErrorKind::InputError(
                "The service did not send an access token".to_string(),
            )
            .as_error()
        })?
        .clone();
    let client_token = params
        .get("clientToken")
        .or_else(|| params.get("client_token"))
        .filter(|token| !token.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let profile = match params.get("profile") {
        Some(raw) => {
            serde_json::from_str::<YggdrasilProfile>(raw).map_err(|error| {
                ErrorKind::InputError(format!(
                    "The service sent an invalid profile: {error}"
                ))
                .as_error()
            })?
        }
        None => {
            let id = params
                .get("uuid")
                .or_else(|| params.get("profileId"))
                .or_else(|| params.get("selectedProfile"))
                .ok_or_else(|| {
                    ErrorKind::InputError(
                        "The service did not send a profile".to_string(),
                    )
                    .as_error()
                })?;
            let id = Uuid::parse_str(id.trim()).map_err(|error| {
                ErrorKind::InputError(format!(
                    "The service sent an invalid profile id: {error}"
                ))
                .as_error()
            })?;
            let name = params
                .get("name")
                .or_else(|| params.get("profileName"))
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    ErrorKind::InputError(
                        "The service did not send a profile name".to_string(),
                    )
                    .as_error()
                })?;
            YggdrasilProfile {
                id,
                name: name.clone(),
            }
        }
    };

    if profile.name.trim().is_empty() {
        return Err(ErrorKind::InputError(
            "The service sent an empty profile name".to_string(),
        )
        .as_error());
    }

    Ok(WebLoginCallback {
        access_token,
        client_token,
        profile,
    })
}

struct HttpRequest {
    path: String,
    params: HashMap<String, String>,
}

async fn read_request(
    stream: &mut tokio::net::TcpStream,
) -> crate::Result<HttpRequest> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        if let Some(index) = find_header_end(&buffer) {
            break index;
        }
        if buffer.len() > MAX_REQUEST_SIZE {
            return Err(ErrorKind::InputError(
                "The browser sent an oversized request".to_string(),
            )
            .as_error());
        }
        let read = tokio::time::timeout(
            Duration::from_secs(15),
            stream.read(&mut chunk),
        )
        .await
        .map_err(|_| {
            ErrorKind::OtherError(
                "Timed out reading the browser sign-in result".to_string(),
            )
            .as_error()
        })??;
        if read == 0 {
            return Err(ErrorKind::InputError(
                "The browser closed the connection before sending a request"
                    .to_string(),
            )
            .as_error());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    if !matches!(method.as_str(), "GET" | "POST") || target.is_empty() {
        return Err(ErrorKind::InputError(
            "The browser sent a malformed request".to_string(),
        )
        .as_error());
    }

    let mut content_length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }

    let mut body = buffer[header_end + 4..].to_vec();
    if method == "POST" {
        if content_length > MAX_REQUEST_SIZE {
            return Err(ErrorKind::InputError(
                "The browser sent an oversized sign-in result".to_string(),
            )
            .as_error());
        }
        while body.len() < content_length {
            let read = tokio::time::timeout(
                Duration::from_secs(15),
                stream.read(&mut chunk),
            )
            .await
            .map_err(|_| {
                ErrorKind::OtherError(
                    "Timed out reading the browser sign-in result".to_string(),
                )
                .as_error()
            })??;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(content_length);
    }

    let path = target.clone();
    let params = if method == "POST" {
        form_params(&body)
    } else {
        match target.split_once('?') {
            Some((_, query)) => form_params(query.as_bytes()),
            None => HashMap::new(),
        }
    };

    Ok(HttpRequest { path, params })
}

fn form_params(input: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(input)
        .into_owned()
        .collect::<HashMap<_, _>>()
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn respond(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> crate::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {length}\r\n\
         Cache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        length = body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

fn success_page(name: &str) -> String {
    page(
        "Sign-in complete",
        &format!(
            "Signed in as <strong>{}</strong>. You can close this page and return to the launcher.",
            escape_html(name)
        ),
    )
}

fn error_page(title: &str, message: &str) -> String {
    page(title, &escape_html(message))
}

fn page(title: &str, message: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title><style>\
         body{{font-family:system-ui,sans-serif;background:#0f1115;color:#e6e8ee;\
         display:flex;min-height:100vh;align-items:center;justify-content:center;margin:0}}\
         main{{max-width:30rem;padding:2rem;text-align:center}}\
         h1{{font-size:1.25rem;margin:0 0 0.75rem}}\
         p{{margin:0;color:#a9b0c0;line-height:1.6}}\
         </style></head><body><main><h1>{title}</h1><p>{message}</p></main></body></html>",
        title = escape_html(title)
    )
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            character => escaped.push(character),
        }
    }
    escaped
}

fn random_state() -> String {
    let mut bytes = [0_u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    BASE64_URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_posted_profile_json() {
        let params = HashMap::from([
            ("accessToken".to_string(), "token".to_string()),
            ("clientToken".to_string(), "client".to_string()),
            (
                "profile".to_string(),
                r#"{"id":"0123456789abcdef0123456789abcdef","name":"Player"}"#
                    .to_string(),
            ),
            ("state".to_string(), "state".to_string()),
        ]);

        let callback = parse_callback(&params).unwrap();
        assert_eq!(callback.access_token, "token");
        assert_eq!(callback.client_token, "client");
        assert_eq!(callback.profile.name, "Player");
    }

    #[test]
    fn parses_classic_form_profile() {
        let params = HashMap::from([
            ("access_token".to_string(), "token".to_string()),
            (
                "uuid".to_string(),
                "01234567-89ab-cdef-0123-456789abcdef".to_string(),
            ),
            ("name".to_string(), "Player".to_string()),
        ]);

        let callback = parse_callback(&params).unwrap();
        assert_eq!(
            callback.profile.id,
            Uuid::parse_str("01234567-89ab-cdef-0123-456789abcdef").unwrap()
        );
        assert_eq!(callback.profile.name, "Player");
        assert!(parse_callback(&HashMap::new()).is_err());
    }

    #[test]
    fn builds_callback_url_from_homepage() {
        let metadata = YggdrasilMetadata {
            api_root: "https://server.example/api/yggdrasil".to_string(),
            server_name: "Example".to_string(),
            homepage: Some("https://server.example".to_string()),
            raw: "{}".to_string(),
        };
        let url = build_web_login_url(&metadata, "http://127.0.0.1:1/a", "s")
            .unwrap()
            .to_string();
        assert_eq!(
            url,
            "https://server.example/tcs-launcher/login?callback=http%3A%2F%2F127.0.0.1%3A1%2Fa&state=s"
        );
    }

    #[test]
    fn builds_callback_url_from_api_root_without_homepage() {
        let metadata = YggdrasilMetadata {
            api_root: "https://server.example/api/yggdrasil".to_string(),
            server_name: "Example".to_string(),
            homepage: None,
            raw: "{}".to_string(),
        };
        let url = build_web_login_url(&metadata, "http://127.0.0.1:1/a", "s")
            .unwrap()
            .to_string();
        assert!(
            url.starts_with("https://server.example/tcs-launcher/login?"),
            "{url}"
        );
    }

    #[test]
    fn escapes_html_in_pages() {
        assert_eq!(escape_html("<b>&\"'"), "&lt;b&gt;&amp;&quot;&#39;");
    }
}
