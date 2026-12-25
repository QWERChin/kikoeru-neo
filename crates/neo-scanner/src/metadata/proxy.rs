//! The proxy that metadata and cover requests go through (book/src/contract.md,
//! "服务器设置"). An admin can change it while the server runs, so each
//! source keeps its client in a [`SharedClient`] and rebuilds it on change.

use std::{
    error::Error as _,
    sync::{PoisonError, RwLock},
    time::{Duration, SystemTime},
};

use reqwest::{Client, ClientBuilder, RequestBuilder, Response, header, redirect};
use serde_json::Value;
use tokio::{sync::Mutex, time::Instant};
use url::Url;

use super::MetadataError;

/// How long a proxy check waits for DLsite's answer.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for remote JSON/HTML metadata answers.
pub(super) const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound for remote cover downloads, matching folder covers.
pub(super) const MAX_COVER_BYTES: usize = super::MAX_FOLDER_IMAGE_BYTES as usize;
const MAX_INITIAL_CAPACITY: usize = 64 * 1024;

/// A proxy address that passed the contract's rules, in its normalised form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyUrl(String);

impl ProxyUrl {
    /// `None` for an empty value, which clears the setting. The error is a
    /// Chinese sentence for the admin who typed the value.
    pub fn parse(text: &str) -> Result<Option<Self>, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let example = "比如 http://127.0.0.1:7890";
        let url = Url::parse(text).map_err(|_| format!("不是有效的代理地址，{example}"))?;
        if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") {
            return Err(format!(
                "代理的协议只能是 http、https、socks5 或 socks5h，{example}"
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("代理地址不能带用户名和密码".into());
        }
        let host = match url.host_str() {
            Some(host) if !host.is_empty() => host.to_ascii_lowercase(),
            _ => return Err(format!("代理地址缺少主机名，{example}")),
        };
        if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
            return Err("代理地址只能有协议、主机和端口，不能带路径或参数".into());
        }
        // `Url` drops a port equal to the scheme's default for http and
        // https only. socks5 has no default to `Url`, so its port stays.
        let normalised = match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        };
        reqwest::Proxy::all(&normalised).map_err(|e| format!("不是有效的代理地址：{e}"))?;
        Ok(Some(Self(normalised)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where metadata requests go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProxyChoice {
    /// What reqwest reads from `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and
    /// `NO_PROXY`, which is direct when none is set.
    #[default]
    Environment,
    /// This proxy for every request, whatever the environment says.
    Fixed(ProxyUrl),
}

impl ProxyChoice {
    /// The choice a stored or submitted setting stands for.
    pub fn from_setting(setting: Option<&str>) -> Result<Self, String> {
        Ok(match setting.map(ProxyUrl::parse).transpose()?.flatten() {
            Some(url) => Self::Fixed(url),
            None => Self::Environment,
        })
    }
}

/// Builds a source's client with `proxy` applied.
pub(super) fn build(builder: ClientBuilder, proxy: &ProxyChoice) -> Result<Client, MetadataError> {
    let builder = match proxy {
        ProxyChoice::Environment => builder,
        // Adding a proxy turns off the environment's, NO_PROXY included.
        ProxyChoice::Fixed(url) => builder.proxy(
            reqwest::Proxy::all(url.as_str())
                .map_err(|e| MetadataError::Unavailable(e.to_string()))?,
        ),
    };
    builder
        .build()
        .map_err(|e| MetadataError::Unavailable(e.to_string()))
}

/// A source's client and request pacer, sharing retry/backoff/Retry-After logic.
pub(super) struct PacedClient {
    client: RwLock<Client>,
    spacing: Duration,
    last: Mutex<Option<Instant>>,
    retries: u32,
    backoff: Duration,
    wait_budget: Option<Duration>,
    label: &'static str,
}

pub(super) enum StatusAction {
    NotFound,
    Fail,
    FailMsg(String),
    Retry,
    RetryAfter,
}

impl PacedClient {
    pub(super) fn new(
        client: Client,
        spacing: Duration,
        retries: u32,
        backoff: Duration,
        wait_budget: Option<Duration>,
        label: &'static str,
    ) -> Self {
        Self {
            client: RwLock::new(client),
            spacing,
            last: Mutex::new(None),
            retries,
            backoff,
            wait_budget,
            label,
        }
    }

    pub(super) fn get(&self) -> Client {
        self.client
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn replace(&self, client: Client) {
        *self.client.write().unwrap_or_else(PoisonError::into_inner) = client;
    }

    pub(super) async fn pace(&self) {
        let mut last = self.last.lock().await;
        if let Some(at) = *last {
            tokio::time::sleep_until(at + self.spacing).await;
        }
        *last = Some(Instant::now());
    }

    /// Paced GET with exponential backoff, bounded body reading, and optional
    /// `Retry-After` budget.
    pub(super) async fn get_bytes(
        &self,
        url: Url,
        max_bytes: usize,
        prepare: impl Fn(RequestBuilder) -> RequestBuilder,
        classify: impl Fn(&Url, &Response) -> StatusAction,
    ) -> Result<Vec<u8>, MetadataError> {
        let mut delay = self.backoff;
        let mut budget = self.wait_budget;
        let mut attempt = 0;
        loop {
            self.pace().await;
            let (wait, error) = match prepare(self.get().get(url.clone())).send().await {
                Ok(response) if response.status().is_success() => {
                    match read_limited(response, max_bytes).await {
                        Ok(body) => return Ok(body),
                        Err(ReadError::TooLarge) => {
                            return Err(MetadataError::Unavailable(format!(
                                "{url}: response exceeds {max_bytes} bytes"
                            )));
                        }
                        Err(ReadError::Transport(e)) => (None, format!("{url}: {e}")),
                    }
                }
                Ok(response) => {
                    let http_err = || format!("{url}: HTTP {}", response.status());
                    match classify(&url, &response) {
                        StatusAction::NotFound => return Err(MetadataError::NotFound),
                        StatusAction::Fail => return Err(MetadataError::Unavailable(http_err())),
                        StatusAction::FailMsg(m) => return Err(MetadataError::Unavailable(m)),
                        StatusAction::Retry => (None, http_err()),
                        StatusAction::RetryAfter => (retry_after(response.headers()), http_err()),
                    }
                }
                Err(e) => (None, format!("{url}: {e}")),
            };
            if attempt >= self.retries {
                return Err(MetadataError::Unavailable(error));
            }
            attempt += 1;
            let pause = wait.unwrap_or(delay);
            if let Some(remaining) = &mut budget {
                if pause > *remaining {
                    return Err(MetadataError::Unavailable(format!(
                        "{error}, and asked to wait {pause:?}"
                    )));
                }
                *remaining -= pause;
            }
            tracing::debug!(%error, attempt, "retrying {} request", self.label);
            tokio::time::sleep(pause).await;
            delay *= 2;
        }
    }
}

enum ReadError {
    TooLarge,
    Transport(reqwest::Error),
}

async fn read_limited(mut response: Response, max_bytes: usize) -> Result<Vec<u8>, ReadError> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(ReadError::TooLarge);
    }
    let initial = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(MAX_INITIAL_CAPACITY));
    let mut body = Vec::with_capacity(initial);
    while let Some(chunk) = response.chunk().await.map_err(ReadError::Transport)? {
        if chunk.len() > max_bytes.saturating_sub(body.len()) {
            return Err(ReadError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A source answered a proxy check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reachable {
    pub url: Url,
    pub status: u16,
    pub elapsed: Duration,
}

/// reqwest's own message only says the request failed. The reason, such as
/// a refused or reset connection, is further down the chain.
pub(super) fn describe(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

pub(super) fn client_builder(timeout: Duration, redirects: redirect::Policy) -> ClientBuilder {
    Client::builder()
        .timeout(timeout)
        .redirect(redirects)
        .user_agent(concat!("kikoeru-neo/", env!("CARGO_PKG_VERSION")))
}

/// Follows up to 5 redirects while `allow` accepts the destination URL.
pub(super) fn limited_redirects(
    allow: impl Fn(&Url) -> bool + Send + Sync + 'static,
) -> redirect::Policy {
    redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if allow(attempt.url()) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// `Retry-After` as seconds or an HTTP date.
fn retry_after(headers: &header::HeaderMap) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    httpdate::parse_http_date(value)
        .ok()
        .map(|at| at.duration_since(SystemTime::now()).unwrap_or_default())
}

pub(super) fn non_empty_array(value: &Value, key: &str) -> Option<Value> {
    value
        .get(key)
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        .cloned()
}

pub(super) fn parse_names(array: Option<&Value>) -> Vec<String> {
    array
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("name")?.as_str())
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Result<Option<String>, String> {
        ProxyUrl::parse(text).map(|url| url.map(|u| u.as_str().to_owned()))
    }

    #[test]
    fn normalises_scheme_host_port_and_slash() {
        assert_eq!(
            parsed(" HTTP://LocalHost:7890/ ").unwrap().as_deref(),
            Some("http://localhost:7890")
        );
        assert_eq!(
            parsed("socks5h://Proxy.LAN:1080").unwrap().as_deref(),
            Some("socks5h://proxy.lan:1080")
        );
        assert_eq!(
            parsed("http://127.0.0.1:80").unwrap().as_deref(),
            Some("http://127.0.0.1")
        );
        assert_eq!(
            parsed("socks5://[::1]").unwrap().as_deref(),
            Some("socks5://[::1]")
        );
        assert_eq!(
            parsed("https://[::1]:8443").unwrap().as_deref(),
            Some("https://[::1]:8443")
        );
    }

    #[test]
    fn empty_clears_the_setting() {
        assert_eq!(parsed("").unwrap(), None);
        assert_eq!(parsed("   ").unwrap(), None);
        assert_eq!(
            ProxyChoice::from_setting(None),
            Ok(ProxyChoice::Environment)
        );
        assert_eq!(
            ProxyChoice::from_setting(Some(" ")),
            Ok(ProxyChoice::Environment)
        );
    }

    #[test]
    fn refuses_what_the_contract_rules_out() {
        for text in [
            "127.0.0.1:7890",
            "localhost:7890",
            "ftp://127.0.0.1:21",
            "socks4://127.0.0.1:1080",
            "http://user:secret@127.0.0.1:7890",
            "http://user@127.0.0.1:7890",
            "http://127.0.0.1:7890/path",
            "http://127.0.0.1:7890/?a=1",
            "http://127.0.0.1:7890/#top",
            "socks5://",
            "http://",
        ] {
            assert!(parsed(text).is_err(), "{text} was accepted");
        }
    }
}
