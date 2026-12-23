//! Signing in with OAuth 2.0 (Gmail, Microsoft) instead of a stored password.
//!
//! The flow is the one for desktop apps (RFC 8252): Halcyon opens the
//! provider's sign-in page in the system browser, listens on a loopback port
//! for the redirect, and exchanges the code for tokens with PKCE (RFC 7636),
//! so an intercepted code is useless. Only the refresh token is kept, in the
//! system keychain; access tokens live in memory and are renewed when they
//! run out.
//!
//! Which provider to ask is decided by the IMAP or SMTP host, like
//! Thunderbird's provider list: the endpoints and scopes are the provider's,
//! not something a server announces. Client IDs come from the build
//! (`HALCYON_GOOGLE_CLIENT_ID`, …) or the environment, never from the code:
//! each distributor registers their own app.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::imap::Credentials;
use crate::model::{Account, AuthMethod, ServerConfig};
use crate::secrets::{self, SecretKind};
use crate::{Error, Result};

/// How long the browser sign-in may take before Halcyon stops waiting.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
/// Renew access tokens this long before they expire.
const EXPIRY_MARGIN_SECS: i64 = 120;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// An OAuth provider: where to sign in and what to ask for.
#[derive(Debug)]
pub struct Provider {
    pub id: &'static str,
    /// Shown on the sign-in button ("Mit Google anmelden").
    pub name: &'static str,
    auth_url: &'static str,
    token_url: &'static str,
    scopes: &'static [&'static str],
    /// IMAP and SMTP hosts that sign in here (exact names, lower case).
    hosts: &'static [&'static str],
    client_id_build: Option<&'static str>,
    client_secret_build: Option<&'static str>,
    client_id_env: &'static str,
    client_secret_env: &'static str,
}

static PROVIDERS: [Provider; 2] = [
    Provider {
        id: "google",
        name: "Google",
        auth_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        // IMAP and SMTP need full mail access at Google.
        scopes: &["https://mail.google.com/"],
        hosts: &[
            "imap.gmail.com",
            "smtp.gmail.com",
            "imap.googlemail.com",
            "smtp.googlemail.com",
        ],
        client_id_build: option_env!("HALCYON_GOOGLE_CLIENT_ID"),
        // Google's desktop clients carry a "secret" that is not one (it ships
        // with every copy); it is still required by the token endpoint.
        client_secret_build: option_env!("HALCYON_GOOGLE_CLIENT_SECRET"),
        client_id_env: "HALCYON_GOOGLE_CLIENT_ID",
        client_secret_env: "HALCYON_GOOGLE_CLIENT_SECRET",
    },
    Provider {
        id: "microsoft",
        name: "Microsoft",
        auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
        token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token",
        scopes: &[
            "https://outlook.office.com/IMAP.AccessAsUser.All",
            "https://outlook.office.com/SMTP.Send",
            "offline_access",
        ],
        hosts: &[
            "outlook.office365.com",
            "smtp.office365.com",
            "imap-mail.outlook.com",
            "smtp-mail.outlook.com",
        ],
        client_id_build: option_env!("HALCYON_MICROSOFT_CLIENT_ID"),
        client_secret_build: None,
        client_id_env: "HALCYON_MICROSOFT_CLIENT_ID",
        client_secret_env: "HALCYON_MICROSOFT_CLIENT_SECRET",
    },
];

/// The registered app Halcyon signs in as.
#[derive(Clone, Debug)]
pub struct Client {
    pub id: String,
    pub secret: Option<String>,
}

impl Provider {
    /// The client for this build, if one was configured.
    pub fn client(&self) -> Option<Client> {
        // An unset CI secret arrives as an empty string; treat it as unset.
        let set = |v: &str| !v.trim().is_empty();
        let build = |v: Option<&str>| v.filter(|v| set(v)).map(str::to_string);
        let env = |name: &str| std::env::var(name).ok().filter(|v| set(v));
        let id = env(self.client_id_env).or_else(|| build(self.client_id_build))?;
        let secret = env(self.client_secret_env).or_else(|| build(self.client_secret_build));
        Some(Client { id, secret })
    }
}

/// The provider an IMAP or SMTP server signs in with, if any.
pub fn provider_for(host: &str) -> Option<&'static Provider> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    PROVIDERS.iter().find(|p| p.hosts.contains(&host.as_str()))
}

pub fn provider_by_id(id: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.id == id)
}

/// What the account dialog needs to offer the sign-in button.
#[derive(Clone, Debug, Serialize)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    /// This build has a client ID for the provider.
    pub available: bool,
}

pub fn provider_info(server: &ServerConfig) -> Option<ProviderInfo> {
    provider_for(&server.host).map(|p| ProviderInfo {
        id: p.id.into(),
        name: p.name.into(),
        available: p.client().is_some(),
    })
}

/// PKCE: the verifier stays here, the challenge goes to the browser.
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn generate() -> Result<Self> {
        Ok(Self::from_verifier(random_token(32)?))
    }

    fn from_verifier(verifier: String) -> Self {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Pkce {
            verifier,
            challenge,
        }
    }
}

fn random_token(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| Error::Other(format!("no random source: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// The address of the provider's sign-in page.
pub fn authorization_url(
    provider: &Provider,
    client: &Client,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
    login_hint: &str,
) -> String {
    let scope = provider.scopes.join(" ");
    let mut params = vec![
        ("response_type", "code"),
        ("client_id", client.id.as_str()),
        ("redirect_uri", redirect_uri),
        ("scope", scope.as_str()),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("login_hint", login_hint),
    ];
    if provider.id == "google" {
        // Without these Google hands out no refresh token on a repeated
        // sign-in, and the account would need signing in every hour.
        params.push(("access_type", "offline"));
        params.push(("prompt", "consent"));
    }
    Url::parse_with_params(provider.auth_url, &params)
        .map(String::from)
        .unwrap_or_default()
}

/// Tokens from the provider.
#[derive(Clone, Debug)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Unix seconds.
    pub expires_at: i64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    error: Option<String>,
    error_description: Option<String>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_token_response(body: &str) -> Result<Tokens> {
    let r: TokenResponse = serde_json::from_str(body)
        .map_err(|e| Error::Auth(format!("unexpected answer from the sign-in server: {e}")))?;
    if let Some(error) = r.error {
        let detail = r.error_description.unwrap_or_default();
        return Err(Error::Auth(format!("{error} {detail}").trim().to_string()));
    }
    let access_token = r
        .access_token
        .ok_or_else(|| Error::Auth("the sign-in server sent no access token".into()))?;
    Ok(Tokens {
        access_token,
        refresh_token: r.refresh_token,
        expires_at: now() + r.expires_in.unwrap_or(3600),
    })
}

async fn token_request(provider: &Provider, form: &[(&str, &str)]) -> Result<Tokens> {
    let http = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .user_agent(concat!("Halcyon/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| Error::Other(e.to_string()))?;
    let body = http
        .post(provider.token_url)
        .form(form)
        .send()
        .await
        .map_err(|e| Error::Auth(e.to_string()))?
        .text()
        .await
        .map_err(|e| Error::Auth(e.to_string()))?;
    parse_token_response(&body)
}

/// The `code` from the redirect, after checking `state`.
fn code_from_request(request_line: &str, expected_state: &str) -> Result<Option<String>> {
    // "GET /?code=…&state=… HTTP/1.1"
    let Some(target) = request_line.split_whitespace().nth(1) else {
        return Ok(None);
    };
    let url = Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|_| Error::Auth("invalid redirect".into()))?;
    if url.path() != "/" {
        // The browser also asks for /favicon.ico.
        return Ok(None);
    }
    let pairs: HashMap<String, String> = url.query_pairs().into_owned().collect();
    if let Some(error) = pairs.get("error") {
        let detail = pairs.get("error_description").cloned().unwrap_or_default();
        return Err(Error::Auth(format!("{error} {detail}").trim().to_string()));
    }
    if pairs.get("state").map(String::as_str) != Some(expected_state) {
        return Err(Error::Auth(
            "the sign-in answer does not belong to this request".into(),
        ));
    }
    Ok(pairs.get("code").cloned())
}

const DONE_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Halcyon</title>\
    <body style=\"font:16px system-ui;margin:15vh auto;max-width:28em;text-align:center\">\
    <h1 style=\"font-size:22px\">Angemeldet</h1>\
    <p>Du kannst dieses Fenster schließen und zu Halcyon zurückkehren.</p>";

/// Runs the browser sign-in for `email`. `open` shows the given address in
/// the system browser. Returns the tokens; the refresh token is not stored
/// here (see [`complete_sign_in`]).
pub async fn sign_in(
    provider: &Provider,
    email: &str,
    open: impl FnOnce(&str) -> Result<()>,
) -> Result<Tokens> {
    let client = provider.client().ok_or_else(|| {
        Error::Auth(format!(
            "Diese Halcyon-Version ist nicht für die Anmeldung bei {} eingerichtet.",
            provider.name
        ))
    })?;
    // Loopback on an ephemeral port; both providers accept any port for
    // desktop apps.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://localhost:{port}/");
    let pkce = Pkce::generate()?;
    let state = random_token(16)?;
    open(&authorization_url(
        provider,
        &client,
        &redirect_uri,
        &state,
        &pkce.challenge,
        email,
    ))?;

    let code = tokio::time::timeout(SIGN_IN_TIMEOUT, async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await?;
            let request = String::from_utf8_lossy(&buf[..n]);
            let first = request.lines().next().unwrap_or_default();
            let result = code_from_request(first, &state);
            let page = match &result {
                Ok(Some(_)) => DONE_PAGE.to_string(),
                Ok(None) => String::new(),
                Err(e) => format!(
                    "<!doctype html><meta charset=utf-8><p style=\"font:16px system-ui\">\
                     Anmeldung fehlgeschlagen: {}</p>",
                    html_escape(&e.to_string())
                ),
            };
            let status = if page.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
                        page.len()
                    )
                    .as_bytes(),
                )
                .await;
            let _ = socket.shutdown().await;
            match result {
                Ok(Some(code)) => return Ok::<String, Error>(code),
                Ok(None) => continue,
                Err(e) => return Err(e),
            }
        }
    })
    .await
    .map_err(|_| Error::Auth("Die Anmeldung im Browser wurde nicht abgeschlossen.".into()))??;

    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", client.id.as_str()),
        ("code_verifier", pkce.verifier.as_str()),
    ];
    if let Some(secret) = &client.secret {
        form.push(("client_secret", secret.as_str()));
    }
    let tokens = token_request(provider, &form).await?;
    if tokens.refresh_token.is_none() {
        return Err(Error::Auth(
            "Der Anbieter hat keine dauerhafte Anmeldung erlaubt (kein Refresh-Token).".into(),
        ));
    }
    Ok(tokens)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Keeps the refresh token in the keychain and the access token in memory.
pub async fn complete_sign_in(email: &str, tokens: &Tokens) -> Result<()> {
    let refresh = tokens
        .refresh_token
        .clone()
        .ok_or_else(|| Error::Auth("no refresh token".into()))?;
    let key = email.to_string();
    tokio::task::spawn_blocking(move || {
        secrets::store(&key, SecretKind::OAuthRefreshToken, &refresh)
    })
    .await
    .map_err(|e| Error::Other(e.to_string()))??;
    remember(email, tokens);
    Ok(())
}

fn cache() -> &'static Mutex<HashMap<String, (String, i64)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, i64)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn remember(email: &str, tokens: &Tokens) {
    if let Ok(mut c) = cache().lock() {
        c.insert(
            email.to_ascii_lowercase(),
            (tokens.access_token.clone(), tokens.expires_at),
        );
    }
}

/// Forgets a cached access token (after the server refused it).
pub fn forget(email: &str) {
    if let Ok(mut c) = cache().lock() {
        c.remove(&email.to_ascii_lowercase());
    }
}

/// A valid access token for an OAuth account, renewed if needed.
pub async fn access_token(account: &Account) -> Result<String> {
    let email = account.email.to_ascii_lowercase();
    if let Ok(c) = cache().lock()
        && let Some((token, expires_at)) = c.get(&email)
        && *expires_at - EXPIRY_MARGIN_SECS > now()
    {
        return Ok(token.clone());
    }
    let provider = provider_for(&account.imap.host)
        .ok_or_else(|| Error::Auth(format!("no OAuth provider known for {}", account.imap.host)))?;
    let client = provider
        .client()
        .ok_or_else(|| Error::Auth(format!("no client ID for {}", provider.name)))?;
    let key = account.email.clone();
    let refresh =
        tokio::task::spawn_blocking(move || secrets::load(&key, SecretKind::OAuthRefreshToken))
            .await
            .map_err(|e| Error::Other(e.to_string()))??
            .ok_or_else(|| Error::Auth("Bitte melde dich für dieses Konto erneut an.".into()))?;
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", client.id.as_str()),
    ];
    if let Some(secret) = &client.secret {
        form.push(("client_secret", secret.as_str()));
    }
    let tokens = token_request(provider, &form).await?;
    // Microsoft rotates refresh tokens; keep the newest.
    if let Some(new_refresh) = tokens.refresh_token.clone().filter(|r| *r != refresh) {
        let key = account.email.clone();
        let _ = tokio::task::spawn_blocking(move || {
            secrets::store(&key, SecretKind::OAuthRefreshToken, &new_refresh)
        })
        .await;
    }
    remember(&account.email, &tokens);
    Ok(tokens.access_token)
}

/// How to log in to the account's IMAP server: the stored password, or a
/// fresh OAuth access token.
pub async fn imap_credentials(account: &Account) -> Result<Credentials> {
    match account.imap.auth {
        AuthMethod::OAuth2 => Ok(Credentials::OAuth2(access_token(account).await?)),
        AuthMethod::Password => {
            let email = account.email.clone();
            tokio::task::spawn_blocking(move || secrets::load(&email, SecretKind::ImapPassword))
                .await
                .map_err(|e| Error::Other(e.to_string()))??
                .map(Credentials::Password)
                .ok_or_else(|| Error::Secret("kein Passwort im Schlüsselbund".into()))
        }
    }
}

/// How to log in to the account's SMTP server, if it has one: OAuth like
/// IMAP, the SMTP password, or – for accounts set up before SMTP passwords
/// were kept separately – the IMAP password when both use the same login.
pub async fn smtp_credentials(account: &Account) -> Result<Option<Credentials>> {
    let Some(smtp) = &account.smtp else {
        return Ok(None);
    };
    if smtp.auth == AuthMethod::OAuth2 {
        return Ok(Some(Credentials::OAuth2(access_token(account).await?)));
    }
    let email = account.email.clone();
    let same_login = smtp.username == account.imap.username;
    let password = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
        if let Some(pw) = secrets::load(&email, SecretKind::SmtpPassword)? {
            return Ok(Some(pw));
        }
        if same_login {
            return secrets::load(&email, SecretKind::ImapPassword);
        }
        Ok(None)
    })
    .await
    .map_err(|e| Error::Other(e.to_string()))??;
    Ok(password.map(Credentials::Password))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Client {
        Client {
            id: "123.apps.example".into(),
            secret: None,
        }
    }

    #[test]
    fn pkce_matches_the_rfc_example() {
        // RFC 7636, Appendix B.
        let p = Pkce::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into());
        assert_eq!(p.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let a = Pkce::generate().unwrap();
        let b = Pkce::generate().unwrap();
        assert_ne!(a.verifier, b.verifier);
        assert!(a.verifier.len() >= 43);
    }

    #[test]
    fn providers_are_found_by_host_only() {
        assert_eq!(provider_for("imap.gmail.com").unwrap().id, "google");
        assert_eq!(provider_for("SMTP.Office365.com.").unwrap().id, "microsoft");
        assert!(provider_for("imap.example.org").is_none());
        // A look-alike must not match.
        assert!(provider_for("imap.gmail.com.example.org").is_none());
    }

    #[test]
    fn the_sign_in_address_carries_pkce_and_state() {
        let p = provider_by_id("microsoft").unwrap();
        let url = authorization_url(
            p,
            &client(),
            "http://localhost:4711/",
            "st4te",
            "ch4ll",
            "max@example.org",
        );
        let parsed = Url::parse(&url).unwrap();
        let q: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(parsed.host_str(), Some("login.microsoftonline.com"));
        assert_eq!(q["code_challenge"], "ch4ll");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "st4te");
        assert_eq!(q["redirect_uri"], "http://localhost:4711/");
        assert_eq!(q["login_hint"], "max@example.org");
        assert!(q["scope"].contains("offline_access"));
        assert!(!q.contains_key("access_type"));

        let g = provider_by_id("google").unwrap();
        let url = authorization_url(
            g,
            &client(),
            "http://localhost:1/",
            "s",
            "c",
            "max@example.org",
        );
        assert!(url.contains("access_type=offline"));
    }

    #[test]
    fn the_redirect_is_checked() {
        assert_eq!(
            code_from_request("GET /?code=abc&state=s1 HTTP/1.1", "s1").unwrap(),
            Some("abc".into())
        );
        assert!(code_from_request("GET /?code=abc&state=other HTTP/1.1", "s1").is_err());
        assert!(code_from_request("GET /?error=access_denied HTTP/1.1", "s1").is_err());
        assert_eq!(
            code_from_request("GET /favicon.ico HTTP/1.1", "s1").unwrap(),
            None
        );
    }

    #[test]
    fn token_answers_are_read() {
        let t = parse_token_response(
            r#"{"access_token":"at","refresh_token":"rt","expires_in":3599,"token_type":"Bearer"}"#,
        )
        .unwrap();
        assert_eq!(t.access_token, "at");
        assert_eq!(t.refresh_token.as_deref(), Some("rt"));
        assert!(t.expires_at > now());
        let e = parse_token_response(r#"{"error":"invalid_grant","error_description":"expired"}"#)
            .unwrap_err();
        assert!(e.to_string().contains("invalid_grant"));
    }

    #[tokio::test]
    async fn the_loopback_receives_the_code() {
        // A provider without client cannot start; with one, the redirect
        // completes up to the token request (which needs the network).
        let p = provider_by_id("microsoft").unwrap();
        // SAFETY: tests in this module run in one process; no other test
        // reads this variable.
        unsafe { std::env::set_var("HALCYON_MICROSOFT_CLIENT_ID", "test-client") };
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let task = tokio::spawn(async move {
            sign_in(p, "max@example.org", move |url| {
                let _ = tx.send(url.to_string());
                Ok(())
            })
            .await
        });
        let url = rx.await.unwrap();
        let parsed = Url::parse(&url).unwrap();
        let q: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        let redirect = Url::parse(&q["redirect_uri"]).unwrap();
        let port = redirect.port().unwrap();
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        s.write_all(b"GET /?code=c0de&state=wrong HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).await.unwrap();
        assert!(answer.contains("Anmeldung fehlgeschlagen"));
        let result = task.await.unwrap();
        assert!(result.is_err());
        unsafe { std::env::remove_var("HALCYON_MICROSOFT_CLIENT_ID") };
    }
}
