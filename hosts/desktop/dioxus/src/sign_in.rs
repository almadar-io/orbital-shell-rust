//! The desktop host's sign-in (RFC 8252 loopback; owner 2026-11-23). The host opens the app's hand-off page (`native-sign-in.html`, the web template's second page) in the
//! system browser with a loopback port and a one-time state. The page signs the viewer in on the site's issuer and
//! form-POSTs the ID token and refresh token back here, and the host keeps the refresh token and renews the ID token
//! through that issuer. The kernel and core know no provider: the host hands the ID token to the
//! transport's bearer slot (EXEC-IDENTITY-4) and answers `auth/sign-in` with the viewer it names (EXEC-DIST-13).
//! Everything here is std only with the transport passed in, so it is tested with the crate's default features.

use orbital_core::{Value, ValueMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

/// The pair the hand-off page returns and a refresh renews.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTokens {
    pub id_token: String,
    pub refresh_token: String,
}

/// A refresh's answer: the new pair and how long the ID token lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renewed {
    pub tokens: DeviceTokens,
    pub expires_in_secs: u64,
}

/// Who the ID token names, read from its claims for the `auth/sign-in` answer; the server verifies the token itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    pub uid: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub expires_at_secs: u64,
}

impl Viewer {
    /// The `auth/sign-in` success payload (EXEC-DIST-13): `{ uid, email?, displayName? }`. The token never enters it.
    pub fn answer(&self) -> Value {
        let mut fields = ValueMap::new();
        fields.insert("uid".into(), Value::string(self.uid.as_str()));
        if let Some(email) = &self.email {
            fields.insert("email".into(), Value::string(email.as_str()));
        }
        if let Some(name) = &self.display_name {
            fields.insert("displayName".into(), Value::string(name.as_str()));
        }
        Value::object(fields)
    }
}

/// A one-time state: 32 bytes from the OS CSPRNG, base64url.
pub fn new_state() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| format!("no randomness for the sign-in state: {e}"))?;
    Ok(orbital_core::codec::base64url_encode(&bytes))
}

/// The hand-off page on the app's web site, told where to post back.
pub fn sign_in_url(site: &str, port: u16, state: &str) -> String {
    format!("{}/native-sign-in.html?port={port}&state={state}", site.trim_end_matches('/'))
}

const RETURNED: &str = "<!DOCTYPE html><meta charset=\"utf-8\"><title>Signed in</title><p>Signed in. You can return to the app.</p>";
const REFUSED: &str = "<!DOCTYPE html><meta charset=\"utf-8\"><title>Not signed in</title><p>This sign-in did not come from the app. Start again from the app.</p>";

/// Accept the hand-off page's POST on `listener` and answer the browser. Only a form whose `state` equals the one
/// this sign-in drew, carrying both tokens, hands them over; anything else is refused with a 400 and hands nothing.
/// A viewer who never finishes in the browser ends the sign-in at `within`.
pub fn accept_callback(listener: &TcpListener, state: &str, within: std::time::Duration) -> Result<DeviceTokens, String> {
    let deadline = std::time::Instant::now() + within;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Err("sign-in was not finished in the browser in time".into());
            }
            Err(e) => return Err(format!("sign-in callback: {e}")),
        }
    };
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    let outcome = read_form(&mut stream).and_then(|form| tokens_of(&form, state));
    let (status, page) = if outcome.is_ok() { ("200 OK", RETURNED) } else { ("400 Bad Request", REFUSED) };
    let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{page}", page.len());
    outcome
}

fn read_form(stream: &mut std::net::TcpStream) -> Result<Vec<(String, String)>, String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    if !line.starts_with("POST /callback ") {
        return Err("sign-in callback: not the hand-off page's POST".into());
    }
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).map_err(|e| e.to_string())?;
        if header == "\r\n" || header.is_empty() {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().map_err(|_| "sign-in callback: bad content-length".to_string())?;
        }
    }
    if length > 64 * 1024 {
        return Err("sign-in callback: the form is too large".into());
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    Ok(form_urlencoded::parse(&body).into_owned().collect())
}

fn tokens_of(form: &[(String, String)], state: &str) -> Result<DeviceTokens, String> {
    let field = |name: &str| form.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    if field("state").as_deref() != Some(state) {
        return Err("sign-in callback: the state does not match this sign-in".into());
    }
    match (field("idToken"), field("refreshToken")) {
        (Some(id_token), Some(refresh_token)) => Ok(DeviceTokens { id_token, refresh_token }),
        _ => Err("sign-in callback: the form carries no ID token or no refresh token".into()),
    }
}

/// Which sign-in owns the host's bearer and kept token: a later sign-in or a sign-out ends the one before it.
#[derive(Debug, Default)]
pub struct SignIns(std::sync::Mutex<u64>);

impl SignIns {
    pub const fn new() -> Self {
        Self(std::sync::Mutex::new(0))
    }

    pub fn begin(&self) -> u64 {
        let mut current = self.current();
        *current += 1;
        *current
    }

    pub fn end(&self) {
        *self.current() += 1;
    }

    /// Run `act` only while `sign_in` is the current one; no sign-in begins or ends while it runs.
    pub fn while_current<T>(&self, sign_in: u64, act: impl FnOnce() -> T) -> Option<T> {
        let current = self.current();
        (*current == sign_in).then(act)
    }

    fn current(&self) -> std::sync::MutexGuard<'_, u64> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The publisher's `/__/auth.json` when the app signs in on our own issuer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuerDeclaration {
    pub issuer: String,
    pub app: String,
    pub google_client_id: String,
}

/// What the site's `/__/auth.json` declares: a 200 is the issuer, a 404 is no sign-in; anything else is an error, never a fallback.
pub fn parse_declaration(status: u16, text: &str) -> Result<Option<IssuerDeclaration>, String> {
    if status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        return Err(format!("/__/auth.json answered {status}"));
    }
    let file: serde_json::Value = orbital_core::json_value::from_json_str(text).map_err(|e| format!("/__/auth.json: {e}"))?;
    let field = |name: &str| {
        file.get(name)
            .and_then(serde_json::Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("/__/auth.json has no {name}"))
    };
    Ok(Some(IssuerDeclaration { issuer: field("issuer")?, app: field("app")?, google_client_id: field("googleClientId")? }))
}

/// The issuer's refresh call: the URL and the JSON body, posted by the caller's HTTPS transport.
pub fn issuer_refresh_request(declaration: &IssuerDeclaration, refresh_token: &str) -> (String, String) {
    let body = serde_json::json!({ "app": declaration.app, "refreshToken": refresh_token }).to_string();
    (format!("{}/v1/refresh", declaration.issuer.trim_end_matches('/')), body)
}

/// Read the issuer's refresh answer. A 401 means the refresh token is revoked, expired or reused: the viewer is signed out.
pub fn parse_issuer_refresh(status: u16, text: &str) -> Result<Renewed, String> {
    let answer: serde_json::Value = orbital_core::json_value::from_json_str(text).map_err(|e| format!("token refresh: {e}"))?;
    if !(200..300).contains(&status) {
        let name = answer.get("error").and_then(serde_json::Value::as_str).unwrap_or("unnamed");
        return Err(format!("token refresh refused ({status}): {name}"));
    }
    let text_of = |name: &str| answer.get(name).and_then(serde_json::Value::as_str).map(str::to_string);
    match (text_of("idToken"), text_of("refreshToken"), answer.get("expiresIn").and_then(serde_json::Value::as_u64)) {
        (Some(id_token), Some(refresh_token), Some(expires_in_secs)) => {
            Ok(Renewed { tokens: DeviceTokens { id_token, refresh_token }, expires_in_secs })
        }
        _ => Err("token refresh: the answer carries no idToken, refreshToken or expiresIn".into()),
    }
}

/// The viewer an ID token names, from its claims (`sub`, `email`, `name`, `exp`).
pub fn viewer_of(id_token: &str) -> Result<Viewer, String> {
    let mut parts = id_token.split('.');
    let (Some(_), Some(body), Some(_), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("the ID token is not three segments".into());
    };
    let bytes = orbital_core::codec::base64url_decode(body)?;
    let claims: serde_json::Value = orbital_core::json_value::from_json_slice(&bytes).map_err(|e| format!("the ID token's claims: {e}"))?;
    let text = |name: &str| claims.get(name).and_then(serde_json::Value::as_str).map(str::to_string);
    let uid = text("sub").filter(|s| !s.is_empty()).ok_or_else(|| "the ID token names no subject".to_string())?;
    let expires_at_secs = claims.get("exp").and_then(serde_json::Value::as_u64).ok_or_else(|| "the ID token has no exp".to_string())?;
    Ok(Viewer { uid, email: text("email"), display_name: text("name"), expires_at_secs })
}

/// The desktop glue: the system browser, the OS keychain and the HTTPS calls around the std logic above.
#[cfg(all(feature = "native-sign-in", not(any(target_os = "android", target_os = "ios"))))]
pub mod desktop {
    use super::*;
    use orbital_core::client::client_kernel::{ClientIn, FileKept, PortKeeper};
    use orbital_core::effects::FrameIdentity;
    use std::sync::OnceLock;

    /// How long a viewer has to finish signing in in the browser.
    const SIGN_IN_WITHIN: std::time::Duration = std::time::Duration::from_secs(300);
    /// Renew the ID token this long before it expires.
    const RENEW_AHEAD_SECS: u64 = 300;
    const KEYCHAIN_SERVICE: &str = "almadar-native-sign-in";

    static SITE: OnceLock<String> = OnceLock::new();

    /// The app's web site whose hand-off page signs the viewer in, as the launch declared it (`--sign-in-site`).
    pub fn set_site(site: String) {
        let _ = SITE.set(site);
    }

    pub fn site() -> Option<&'static str> {
        SITE.get().map(String::as_str)
    }

    static SIGN_INS: SignIns = SignIns::new();

    /// Hold `tokens` as a new sign-in: the bearer is set and the refresh token kept.
    pub fn begin(site: &str, bridge: &dyn orbital_core::client::bridge::ServerBridge, tokens: &DeviceTokens) -> u64 {
        let sign_in = SIGN_INS.begin();
        bridge.set_bearer(Some(tokens.id_token.clone()));
        keep_token(site, &tokens.refresh_token);
        sign_in
    }

    /// Sign-out: the current sign-in ends, its kept token and bearer go.
    pub fn end(site: &str, bridge: &dyn orbital_core::client::bridge::ServerBridge) {
        SIGN_INS.end();
        forget(site);
        bridge.set_bearer(None);
    }

    pub fn is_current(sign_in: u64) -> bool {
        SIGN_INS.while_current(sign_in, || ()).is_some()
    }

    fn keep_token(site: &str, refresh_token: &str) {
        if let Err(error) = remember(site, refresh_token) {
            tracing::error!(%error, "sign-in: the refresh token was not kept; the next launch signs in again");
        }
    }

    /// Sign the viewer in through the browser: the viewer the token names and the pair.
    pub fn sign_in(site: &str) -> Result<(Viewer, DeviceTokens), String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("sign-in: no loopback port: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let state = new_state()?;
        webbrowser::open(&sign_in_url(site, port, &state)).map_err(|e| format!("sign-in: the browser did not open: {e}"))?;
        let tokens = accept_callback(&listener, &state, SIGN_IN_WITHIN)?;
        Ok((viewer_of(&tokens.id_token)?, tokens))
    }

    fn body_of(outcome: Result<ureq::Response, ureq::Error>) -> Result<(u16, String), String> {
        match outcome {
            Ok(reply) => {
                let status = reply.status();
                Ok((status, reply.into_string().map_err(|e| e.to_string())?))
            }
            Err(ureq::Error::Status(status, reply)) => Ok((status, reply.into_string().map_err(|e| e.to_string())?)),
            Err(e) => Err(format!("{e}")),
        }
    }

    /// Renew the pair with the refresh token through the issuer the site declares.
    pub fn renew(site: &str, refresh_token: &str) -> Result<Renewed, String> {
        let (status, declaration) = body_of(ureq::get(&format!("{}/__/auth.json", site.trim_end_matches('/'))).call())
            .map_err(|e| format!("sign-in: the site's auth declaration: {e}"))?;
        let issuer = parse_declaration(status, &declaration)?.ok_or_else(|| format!("sign-in: {site} declares no issuer"))?;
        let (url, body) = issuer_refresh_request(&issuer, refresh_token);
        let (status, answer) = body_of(ureq::post(&url).set("content-type", "application/json").send_string(&body))
            .map_err(|e| format!("token refresh: {e}"))?;
        parse_issuer_refresh(status, &answer)
    }

    fn entry(site: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(KEYCHAIN_SERVICE, site).map_err(|e| format!("keychain: {e}"))
    }

    /// Deletes a kept credential; one that is already absent is deleted.
    fn delete(entry: &keyring::Entry) -> Result<(), String> {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(format!("keychain: {e}")),
        }
    }

    /// Keep the refresh token in the OS keychain under the site.
    pub fn remember(site: &str, refresh_token: &str) -> Result<(), String> {
        entry(site)?.set_password(refresh_token).map_err(|e| format!("keychain: {e}"))
    }

    /// The refresh token the keychain holds for the site, if any.
    pub fn recall(site: &str) -> Option<String> {
        entry(site).ok()?.get_password().ok()
    }

    /// Forget the site's refresh token (sign-out).
    pub fn forget(site: &str) {
        if let Err(error) = entry(site).and_then(|e| delete(&e)) {
            tracing::error!(target: "almadar::client", account = %site, %error, "kept credential not deleted");
        }
    }

    /// A [`PortKeeper`] that holds the viewer's identity (the user record included) in the OS keychain under
    /// `<program>#identity`, apart from the refresh-token account, and the locale in a file that holds nothing else.
    pub struct KeychainKept {
        account: String,
        locale: FileKept,
    }

    impl KeychainKept {
        pub fn new(program: &str, locale_file: impl Into<std::path::PathBuf>) -> Self {
            let locale = FileKept::at(locale_file);
            // A file written before the identity moved to the keychain may still hold it in plain text.
            locale.keep_identity(None);
            Self { account: format!("{program}#identity"), locale }
        }

        /// The kept identity, or why the keychain could not give it; no entry is nothing kept.
        fn read_identity(&self) -> Result<Option<FrameIdentity>, String> {
            let text = entry(&self.account).and_then(|e| match e.get_password() {
                Ok(text) => Ok(Some(text)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(format!("keychain: {e}")),
            })?;
            text.map(|text| orbital_core::json_value::from_json_str(&text).map_err(|e| format!("keychain {}: {e}", self.account))).transpose()
        }
    }

    impl PortKeeper for KeychainKept {
        fn kept(&self) -> ClientIn {
            let (locale, locale_unread) = match self.locale.kept() {
                ClientIn::Kept { locale, unread, .. } => (locale, unread),
                _ => (None, None),
            };
            let (identity, identity_unread) = match self.read_identity() {
                Ok(identity) => (identity, None),
                Err(reason) => (None, Some(reason)),
            };
            let unread = match (identity_unread, locale_unread) {
                (Some(a), Some(b)) => Some(format!("{a}; {b}")),
                (a, b) => a.or(b),
            };
            ClientIn::Kept { identity, locale, trails: None, unread }
        }

        fn keep_identity(&self, identity: Option<FrameIdentity>) {
            let written = match identity {
                Some(identity) => serde_json::to_string(&identity)
                    .map_err(|e| e.to_string())
                    .and_then(|text| entry(&self.account)?.set_password(&text).map_err(|e| format!("keychain: {e}"))),
                None => entry(&self.account).and_then(|e| delete(&e)),
            };
            if let Err(error) = written {
                tracing::error!(target: "almadar::client", account = %self.account, %error, "kept identity not written");
            }
        }

        fn keep_locale(&self, locale: Option<String>) {
            self.locale.keep_locale(locale);
        }
    }

    /// Keep `bridge`'s bearer current for `sign_in` until it ends: each round sleeps until shortly before the token
    /// expires, renews and re-stores. Blocks; `true` when a failed renewal took the credential from the current sign-in.
    pub fn keep_fresh(
        site: &str,
        bridge: &dyn orbital_core::client::bridge::ServerBridge,
        mut tokens: DeviceTokens,
        sign_in: u64,
    ) -> bool {
        let error = loop {
            let viewer = match viewer_of(&tokens.id_token) {
                Ok(viewer) => viewer,
                Err(error) => break error,
            };
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let wait = viewer.expires_at_secs.saturating_sub(now).saturating_sub(RENEW_AHEAD_SECS);
            std::thread::sleep(std::time::Duration::from_secs(wait.max(1)));
            if !is_current(sign_in) {
                return false;
            }
            match renew(site, &tokens.refresh_token) {
                Ok(renewed) => {
                    tokens = renewed.tokens;
                    let held = SIGN_INS.while_current(sign_in, || {
                        bridge.set_bearer(Some(tokens.id_token.clone()));
                        keep_token(site, &tokens.refresh_token);
                    });
                    if held.is_none() {
                        return false;
                    }
                }
                Err(error) => break error,
            }
        };
        SIGN_INS
            .while_current(sign_in, || {
                tracing::error!(%error, "sign-in: renewal failed; the viewer is signed out");
                bridge.set_bearer(None);
            })
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn unsigned_token(claims: serde_json::Value) -> String {
        let header = orbital_core::codec::base64url_encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = orbital_core::codec::base64url_encode(claims.to_string().as_bytes());
        format!("{header}.{body}.c2ln")
    }

    #[test]
    fn a_renewal_of_an_ended_sign_in_applies_nothing_after_another_began() {
        let sign_ins = SignIns::new();
        let first = sign_ins.begin();
        sign_ins.end();
        let second = sign_ins.begin();
        assert_eq!(sign_ins.while_current(first, || "applied"), None);
        assert_eq!(sign_ins.while_current(second, || "applied"), Some("applied"), "control: the current one applies");
        let third = sign_ins.begin();
        assert_eq!(sign_ins.while_current(second, || "applied"), None, "a second sign-in with no sign-out ends the first");
        assert_eq!(sign_ins.while_current(third, || "applied"), Some("applied"));
    }

    #[test]
    fn a_state_is_long_random_and_url_safe() {
        let a = new_state().unwrap();
        let b = new_state().unwrap();
        assert_ne!(a, b);
        assert!(a.len() >= 43, "32 random bytes, base64url");
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn the_sign_in_url_names_the_hand_off_page_the_port_and_the_state() {
        let url = sign_in_url("https://family.web.app/", 51234, "abc_DEF-123");
        assert_eq!(url, "https://family.web.app/native-sign-in.html?port=51234&state=abc_DEF-123");
    }

    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    #[test]
    fn control_no_callback_before_the_deadline_ends_the_sign_in() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let started = std::time::Instant::now();
        assert!(accept_callback(&listener, "s1", std::time::Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    fn post(port: u16, body: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(stream, "POST /callback HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        reply
    }

    #[test]
    fn the_callback_with_the_right_state_hands_over_both_tokens_and_tells_the_browser() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || post(port, "state=s1&idToken=id%2E1&refreshToken=r1"));
        let tokens = accept_callback(&listener, "s1", WAIT).unwrap();
        assert_eq!(tokens, DeviceTokens { id_token: "id.1".into(), refresh_token: "r1".into() });
        assert!(browser.join().unwrap().starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn control_a_callback_with_another_state_is_refused_and_hands_over_nothing() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || post(port, "state=forged&idToken=i&refreshToken=r"));
        assert!(accept_callback(&listener, "s1", WAIT).is_err());
        assert!(browser.join().unwrap().starts_with("HTTP/1.1 400"));
    }

    #[test]
    fn control_a_callback_missing_a_token_is_refused() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = std::thread::spawn(move || post(port, "state=s1&idToken=i"));
        assert!(accept_callback(&listener, "s1", WAIT).is_err());
        assert!(browser.join().unwrap().starts_with("HTTP/1.1 400"));
    }

    fn declaration() -> IssuerDeclaration {
        IssuerDeclaration { issuer: "https://auth.example.io/".into(), app: "kflow".into(), google_client_id: "g".into() }
    }

    #[test]
    fn a_200_declaration_names_the_issuer_and_a_404_declares_no_sign_in() {
        let file = r#"{"issuer":"https://auth.example.io/","app":"kflow","googleClientId":"g"}"#;
        assert_eq!(parse_declaration(200, file).unwrap(), Some(declaration()));
        assert_eq!(parse_declaration(404, "").unwrap(), None);
    }

    #[test]
    fn control_any_other_answer_or_a_malformed_declaration_is_an_error_not_a_fallback() {
        assert!(parse_declaration(500, "").is_err());
        assert!(parse_declaration(403, "{}").is_err());
        assert!(parse_declaration(200, "not json").is_err());
        assert!(parse_declaration(200, r#"{"issuer":"https://auth.example.io","app":"kflow"}"#).is_err());
        assert!(parse_declaration(200, r#"{"issuer":"","app":"kflow","googleClientId":"g"}"#).is_err());
    }

    #[test]
    fn the_issuer_refresh_posts_app_and_token_and_reads_the_rotated_pair() {
        let (url, body) = issuer_refresh_request(&declaration(), "r1");
        assert_eq!(url, "https://auth.example.io/v1/refresh");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&body).unwrap(), serde_json::json!({ "app": "kflow", "refreshToken": "r1" }));
        let renewed = parse_issuer_refresh(200, r#"{"idToken":"id2","refreshToken":"r2","expiresIn":3600,"user":{"uid":"u1"}}"#).unwrap();
        assert_eq!(renewed, Renewed { tokens: DeviceTokens { id_token: "id2".into(), refresh_token: "r2".into() }, expires_in_secs: 3600 });
    }

    #[test]
    fn control_a_revoked_refresh_token_is_refused_and_a_partial_answer_is_an_error() {
        let refused = parse_issuer_refresh(401, r#"{"error":"invalid-refresh-token"}"#).unwrap_err();
        assert!(refused.contains("401") && refused.contains("invalid-refresh-token"));
        assert!(parse_issuer_refresh(200, r#"{"idToken":"id2","refreshToken":"r2"}"#).is_err());
    }

    #[test]
    fn the_viewer_answered_to_the_program_is_read_from_the_id_tokens_claims() {
        let token = unsigned_token(serde_json::json!({ "sub": "u1", "email": "m@x.si", "name": "Mama", "exp": 2000 }));
        let viewer = viewer_of(&token).unwrap();
        assert_eq!(viewer.uid, "u1");
        assert_eq!(viewer.email.as_deref(), Some("m@x.si"));
        assert_eq!(viewer.display_name.as_deref(), Some("Mama"));
        assert_eq!(viewer.expires_at_secs, 2000);
        assert!(viewer_of("not-a-token").is_err(), "control: no three segments, no viewer");
        let answer = viewer.answer();
        assert_eq!(answer.as_object().and_then(|o| o.get("uid")), Some(&orbital_core::Value::string("u1")));
        assert!(answer.as_object().is_some_and(|o| o.get("idToken").is_none()), "edge: the token never reaches the program");
    }
}
