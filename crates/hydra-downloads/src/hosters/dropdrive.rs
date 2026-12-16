//! DropDrive: JSON API. File info, then proof-of-work verification, then a
//! storage server choice and a download token that redirects to signed R2
//! storage.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::Url;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::errors::{DlError, DlResult, key};
use crate::user_agent;

const HOST: &str = "dropdrive.rip";
const BASE_URL: &str = "https://dropdrive.rip";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const POW_MAX_COUNT: usize = 256;
const POW_MAX_DIFFICULTY: u32 = 32;
const POW_MAX_HASHES: u64 = 16_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub url: String,
    pub filename: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileInfo {
    filename: Option<String>,
    size: Option<u64>,
    download_redirect: bool,
}

pub fn is_host(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| {
                let host = host.to_ascii_lowercase();
                host == HOST || host.ends_with(&format!(".{HOST}"))
            })
    })
}

fn file_code(uri: &str) -> DlResult<String> {
    let invalid = || DlError::msg("Invalid DropDrive URL");
    let url = Url::parse(uri).map_err(|_| invalid())?;
    if !is_host(uri) {
        return Err(invalid());
    }
    let segments: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    if segments.len() != 2 || !matches!(segments[0], "d" | "f") {
        return Err(invalid());
    }
    let code = segments[1];
    if code.is_empty() || !code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(invalid());
    }
    Ok(code.to_string())
}

fn unavailable() -> DlError {
    DlError::msg(key::HOSTER_UNLOCK_UNAVAILABLE)
}

fn not_found() -> DlError {
    DlError::msg(key::HOSTER_UNLOCK_FILE_NOT_FOUND)
}

fn parse_file_info(file: &Value) -> DlResult<FileInfo> {
    if let Some(error) = file.get("error").filter(|value| !value.is_null()) {
        let message = error.as_str().unwrap_or_default().trim();
        log::warn!("[DropDrive] API error: {message}");
        let lower = message.to_ascii_lowercase();
        if lower.contains("not found")
            || lower.contains("does not exist")
            || lower.contains("deleted")
        {
            return Err(not_found());
        }
        return Err(unavailable());
    }
    if file.get("requiresPassword").and_then(Value::as_bool) == Some(true) {
        log::warn!("[DropDrive] The file requires a password.");
        return Err(unavailable());
    }
    if let Some(status) = file.get("serverStatus").and_then(Value::as_str)
        && status != "online"
    {
        log::warn!("[DropDrive] Storage server is {status}.");
        return Err(unavailable());
    }
    if file.get("id").is_none() {
        return Err(DlError::msg("DropDrive file information is missing."));
    }
    let filename = file
        .get("name")
        .or_else(|| file.get("originalName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let size = match file.get("size") {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    };
    Ok(FileInfo {
        filename,
        size,
        download_redirect: file
            .get("downloadRedirectEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn remember_cookies(headers: &HeaderMap, cookies: &mut BTreeMap<String, String>) {
    for value in headers.get_all("set-cookie").iter() {
        let Ok(text) = value.to_str() else { continue };
        let pair = text.split(';').next().unwrap_or_default();
        if let Some(separator) = pair.find('=')
            && separator > 0
        {
            cookies.insert(
                pair[..separator].to_string(),
                pair[separator + 1..].to_string(),
            );
        }
    }
}

fn cookie_header(cookies: &BTreeMap<String, String>) -> Option<String> {
    (!cookies.is_empty()).then(|| {
        cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

struct Session {
    cookies: BTreeMap<String, String>,
    referer: String,
}

impl Session {
    fn new(code: &str) -> Self {
        Self {
            cookies: BTreeMap::new(),
            referer: format!("{BASE_URL}/d/{code}"),
        }
    }

    fn apply(
        &self,
        builder: reqwest::RequestBuilder,
        body: Option<&Value>,
    ) -> reqwest::RequestBuilder {
        let mut builder = builder
            .header("User-Agent", user_agent::browser())
            .header("Accept", "application/json")
            .header("Origin", BASE_URL)
            .header("Referer", &self.referer)
            .header("X-File-Referrer", "none")
            .timeout(REQUEST_TIMEOUT);
        if let Some(cookie) = cookie_header(&self.cookies) {
            builder = builder.header("Cookie", cookie);
        }
        if let Some(body) = body {
            builder = builder.json(body);
        }
        builder
    }

    async fn send(&mut self, builder: reqwest::RequestBuilder, body: Option<&Value>) -> DlResult<Value> {
        let response = self.apply(builder, body).send().await?;
        let status = response.status().as_u16();
        remember_cookies(response.headers(), &mut self.cookies);
        let text = response.text().await?;
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == 404 || status == 410 {
            return Err(not_found());
        }
        if status >= 400 {
            return Err(DlError::Http {
                status,
                body: (!parsed.is_null()).then_some(parsed),
            });
        }
        if parsed.is_null() && !text.trim().is_empty() {
            return Err(DlError::msg("DropDrive returned invalid JSON."));
        }
        Ok(parsed)
    }

    async fn get(&mut self, url: &str) -> DlResult<Value> {
        self.send(super::client().get(url), None).await
    }

    async fn post(&mut self, url: &str, body: &Value) -> DlResult<Value> {
        self.send(super::client().post(url), Some(body)).await
    }
}

fn leading_zero_bits(hash: &[u8], difficulty: u32) -> bool {
    let full = (difficulty / 8) as usize;
    let remaining = difficulty % 8;
    if hash[..full].iter().any(|byte| *byte != 0) {
        return false;
    }
    if remaining > 0 {
        let mask = 0xffu8 << (8 - remaining);
        if hash[full] & mask != 0 {
            return false;
        }
    }
    true
}

fn solve_challenge(challenge: &Value) -> DlResult<Vec<u64>> {
    let seed = challenge
        .get("seed")
        .and_then(Value::as_str)
        .filter(|seed| !seed.is_empty())
        .ok_or_else(|| DlError::msg("DropDrive captcha challenge is missing its seed."))?;
    let count = challenge
        .get("count")
        .and_then(Value::as_u64)
        .ok_or_else(|| DlError::msg("DropDrive captcha challenge is missing its count."))?
        as usize;
    let difficulty = challenge
        .get("difficulty")
        .and_then(Value::as_u64)
        .ok_or_else(|| DlError::msg("DropDrive captcha challenge is missing its difficulty."))?
        as u32;
    if count == 0 || count > POW_MAX_COUNT || difficulty > POW_MAX_DIFFICULTY {
        return Err(unavailable());
    }
    let expected_hashes = (count as u64).saturating_mul(1u64 << difficulty);
    if expected_hashes > POW_MAX_HASHES {
        log::warn!("[DropDrive] Proof of work challenge is too large ({expected_hashes} expected hashes).");
        return Err(unavailable());
    }
    let mut input = String::with_capacity(seed.len() + 32);
    let mut nonces = Vec::with_capacity(count);
    for index in 0..count {
        let mut nonce = 0u64;
        loop {
            use std::fmt::Write as _;
            input.clear();
            write!(&mut input, "{seed}:{index}:{nonce}").expect("write to string");
            let digest = Sha256::digest(input.as_bytes());
            if leading_zero_bits(&digest, difficulty) {
                nonces.push(nonce);
                break;
            }
            nonce = nonce
                .checked_add(1)
                .ok_or_else(|| DlError::msg("DropDrive proof of work ran out of nonces."))?;
        }
    }
    Ok(nonces)
}

async fn verify(session: &mut Session) -> DlResult<()> {
    let challenge_url = format!("{BASE_URL}/api/captcha/challenge");
    let verify_url = format!("{BASE_URL}/api/files/download-verification");
    for attempt in 1..=2 {
        let answer = session.post(&challenge_url, &json!({ "scope": "download" })).await?;
        if answer.get("provider").and_then(Value::as_str) == Some("turnstile") {
            log::warn!("[DropDrive] Turnstile verification is required.");
            return Err(unavailable());
        }
        let Some(challenge) = answer.get("challenge").filter(|value| value.is_object()) else {
            log::warn!("[DropDrive] Captcha challenge is missing: {answer}");
            continue;
        };
        let Some(token) = challenge.get("token").and_then(Value::as_str) else {
            log::warn!("[DropDrive] Captcha challenge has no token.");
            continue;
        };
        let challenge_for_solving = challenge.clone();
        let nonces = match tokio::task::spawn_blocking(move || solve_challenge(&challenge_for_solving)).await {
            Ok(Ok(nonces)) => nonces,
            Ok(Err(error)) => {
                log::warn!("[DropDrive] Captcha challenge could not be solved: {error}");
                continue;
            }
            Err(error) => {
                log::warn!("[DropDrive] Captcha challenge solver stopped: {error}");
                return Err(unavailable());
            }
        };
        let body = json!({
            "pow_solution": { "token": token, "nonces": nonces },
        });
        match session.post(&verify_url, &body).await {
            Ok(result)
                if result.get("success").and_then(Value::as_bool) == Some(true)
                    && result.get("verified").and_then(Value::as_bool) == Some(true) =>
            {
                return Ok(());
            }
            Ok(result) => log::warn!("[DropDrive] Verification attempt {attempt} failed: {result}"),
            Err(error) => log::warn!("[DropDrive] Verification attempt {attempt} failed: {error}"),
        }
    }
    Err(unavailable())
}

fn download_url(raw: &str) -> DlResult<String> {
    let base = Url::parse(BASE_URL).map_err(|_| DlError::msg("DropDrive base URL is invalid."))?;
    let url = base
        .join(raw.trim())
        .map_err(|_| DlError::msg("DropDrive returned an invalid download URL."))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(unavailable());
    }
    Ok(url.to_string())
}

/// The CDN serves the first request on a fresh token as the whole file
/// (ignoring Range) and only serves byte ranges after that; ask once with
/// Range, read a byte and let go, so the real download (and any resume) can
/// use Range.
async fn prime(url: &str) -> DlResult<()> {
    let mut response = super::client()
        .get(url)
        .header("User-Agent", user_agent::browser())
        .header("Range", "bytes=0-0")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await?;
    let status = response.status().as_u16();
    if status >= 400 {
        return Err(DlError::Http { status, body: None });
    }
    let _ = response.chunk().await?;
    Ok(())
}

fn parse_token_response(response: &Value) -> DlResult<String> {
    if response.get("success").and_then(Value::as_bool) != Some(true) {
        log::warn!("[DropDrive] Could not get a download token: {response}");
        return Err(unavailable());
    }
    let raw = response
        .get("downloadUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            log::warn!("[DropDrive] The token response has no download URL: {response}");
            unavailable()
        })?;
    download_url(raw)
}

pub async fn resolve(uri: &str) -> DlResult<Resolved> {
    let code = file_code(uri)?;
    let mut session = Session::new(&code);
    let file = session
        .get(&format!("{BASE_URL}/api/files/{code}?view=1"))
        .await?;
    let info = parse_file_info(&file)?;
    verify(&mut session).await?;
    let server_id = if info.download_redirect
        || !info.size.is_some_and(|size| size >= 1_000_000_000)
    {
        None
    } else {
        session
            .get(&format!("{BASE_URL}/api/files/{code}/download-servers"))
            .await
            .ok()
            .and_then(|servers| {
                servers
                    .get("servers")
                    .and_then(Value::as_array)
                    .and_then(|list| {
                        list.iter().find_map(|server| {
                            server
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                                .map(str::to_string)
                        })
                    })
            })
    };
    let token = session
        .post(
            &format!("{BASE_URL}/api/files/{code}/token"),
            &json!({ "pwd": "", "storageServerId": server_id, "purpose": "download" }),
        )
        .await?;
    let url = parse_token_response(&token)?;
    prime(&url).await?;
    log::info!("[DropDrive] Successfully extracted download link");
    Ok(Resolved {
        url,
        filename: info.filename,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    const CODE: &str = "PDpph34i";
    const PAGE_URL: &str = "https://dropdrive.rip/d/PDpph34i";

    #[test]
    fn accepts_only_dropdrive_file_urls() {
        assert_eq!(file_code(PAGE_URL).unwrap(), CODE);
        assert_eq!(file_code("https://dropdrive.rip/f/PDpph34i").unwrap(), CODE);
        assert!(file_code("http://dropdrive.rip/d/PDpph34i").is_err());
        assert!(file_code("https://dropdrive.rip.evil.test/d/PDpph34i").is_err());
        assert!(file_code("https://dropdrive.rip/files/PDpph34i").is_err());
        assert!(file_code("https://dropdrive.rip/d/").is_err());
        assert!(file_code("https://dropdrive.rip/d/bad_code!").is_err());
    }

    #[test]
    fn parses_file_info_and_errors() {
        let ok = parse_file_info(&json!({
            "id": "142b9a30-fd46-421b-a599-1c4602ca63c2",
            "name": "Floor Plan 2 VR.7z",
            "size": "901807251",
            "downloadRedirectEnabled": false,
            "serverStatus": "online"
        }))
        .unwrap();
        assert_eq!(ok.filename.as_deref(), Some("Floor Plan 2 VR.7z"));
        assert_eq!(ok.size, Some(901_807_251));
        assert!(!ok.download_redirect);
        assert!(parse_file_info(&json!({ "error": "File not found" }))
            .unwrap_err()
            .is(key::HOSTER_UNLOCK_FILE_NOT_FOUND));
        assert!(parse_file_info(&json!({ "error": "Rate limited" }))
            .unwrap_err()
            .is(key::HOSTER_UNLOCK_UNAVAILABLE));
        assert!(parse_file_info(&json!({ "error": null, "id": "x" })).is_ok());
        assert!(parse_file_info(&json!({ "id": "x", "requiresPassword": true }))
            .unwrap_err()
            .is(key::HOSTER_UNLOCK_UNAVAILABLE));
        assert!(parse_file_info(&json!({ "id": "x", "serverStatus": "offline" }))
            .unwrap_err()
            .is(key::HOSTER_UNLOCK_UNAVAILABLE));
        assert!(parse_file_info(&json!({})).is_err());
    }

    #[test]
    fn solves_proof_of_work_challenges() {
        let challenge = json!({ "seed": "abc123", "count": 3, "difficulty": 9 });
        let nonces = solve_challenge(&challenge).unwrap();
        assert_eq!(nonces.len(), 3);
        for (index, nonce) in nonces.into_iter().enumerate() {
            let mut hasher = Sha256::new();
            hasher.update(format!("abc123:{index}:{nonce}").as_bytes());
            assert!(leading_zero_bits(&hasher.finalize(), 9));
        }
        assert!(solve_challenge(&json!({ "seed": "a", "count": 0, "difficulty": 1 })).is_err());
        assert!(solve_challenge(&json!({ "seed": "a", "count": 1000, "difficulty": 1 })).is_err());
        assert!(solve_challenge(&json!({ "seed": "a", "count": 1, "difficulty": 40 })).is_err());
        assert!(solve_challenge(&json!({ "count": 1, "difficulty": 1 })).is_err());
        assert!(solve_challenge(&json!({ "seed": "a", "count": 256, "difficulty": 20 })).is_err());
    }

    #[test]
    fn resolves_relative_and_absolute_download_urls() {
        assert_eq!(
            parse_token_response(&json!({
                "success": true,
                "downloadUrl": "/api/files/142b/content?token=abc"
            }))
            .unwrap(),
            "https://dropdrive.rip/api/files/142b/content?token=abc"
        );
        assert_eq!(
            parse_token_response(&json!({
                "success": true,
                "downloadUrl": "https://cdn-us01.dropdrive.rip/file"
            }))
            .unwrap(),
            "https://cdn-us01.dropdrive.rip/file"
        );
        assert!(parse_token_response(&json!({
            "success": true,
            "downloadUrl": "http://cdn-us01.dropdrive.rip/file"
        }))
        .is_err());
        assert!(parse_token_response(&json!({
            "success": false,
            "code": "DOWNLOAD_VERIFICATION_REQUIRED"
        }))
        .is_err());
        assert!(parse_token_response(&json!({ "success": true })).is_err());
        assert!(download_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn remembers_session_cookies() {
        let mut headers = HeaderMap::new();
        headers.append(
            "set-cookie",
            HeaderValue::from_static("download_verification=v1.123.sig; Max-Age=1800; Path=/api/files; HttpOnly"),
        );
        let mut cookies = BTreeMap::new();
        remember_cookies(&headers, &mut cookies);
        assert_eq!(
            cookie_header(&cookies).as_deref(),
            Some("download_verification=v1.123.sig")
        );
    }
}
