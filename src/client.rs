use crate::dlm_error::{DlmError, root_cause};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, RANGE};
use reqwest::{Client, Proxy, RequestBuilder};
use std::time::Duration;

/// Sent on every request when the user does not pass `--user-agent` or
/// `--random-user-agent`. Identifies the tool to server admins (better than
/// reqwest's generic default) without impersonating a browser.
const DEFAULT_USER_AGENT: &str = concat!("dlm/", env!("CARGO_PKG_VERSION"));

pub struct ClientConfig<'a> {
    /// Resolved once per run, see [`crate::user_agents::UserAgent::into_header_value`].
    pub user_agent: Option<&'a str>,
    pub proxy: Option<&'a str>,
    pub connection_timeout_secs: u32,
    pub read_timeout_secs: u32,
    pub insecure: bool,
    pub basic_auth: Option<(&'a str, &'a str)>,
    pub headers: &'a [(String, String)],
}

/// A `reqwest` client along with the headers to send on every request.
///
/// They are not given to `reqwest` as default headers because it sends only
/// one value per name of those, which would drop repeated `-H` flags.
pub struct HttpClient {
    client: Client,
    headers: HeaderMap,
}

impl HttpClient {
    pub fn new(config: &ClientConfig<'_>) -> Result<Self, DlmError> {
        Ok(Self {
            headers: build_headers(config)?,
            client: make_client(config)?,
        })
    }

    pub fn head(&self, url: &str) -> RequestBuilder {
        self.client.head(url).headers(self.headers.clone())
    }

    /// GET the whole resource, or the given range of it (`bytes=0-0`).
    pub fn get(&self, url: &str, range: Option<HeaderValue>) -> RequestBuilder {
        let mut headers = self.headers.clone();
        if let Some(range) = range {
            headers.insert(RANGE, range);
        }
        self.client.get(url).headers(headers)
    }
}

fn make_client(config: &ClientConfig<'_>) -> Result<Client, DlmError> {
    let connect_timeout = Duration::from_secs(u64::from(config.connection_timeout_secs));
    let client_builder = Client::builder()
        .connect_timeout(connect_timeout)
        .danger_accept_invalid_certs(config.insecure);

    // `connect_timeout` only bounds establishing the connection. `read_timeout`
    // bounds how long the server may go silent — chiefly before sending the
    // response headers (which the download loop's per-chunk timeout never
    // reaches). It is kept separate from, and more generous than, the connect
    // timeout so that slow-to-respond servers are tolerated instead of being
    // aborted and retried in a loop. `0` disables it entirely (wait
    // indefinitely, like `wget`).
    let client_builder = if config.read_timeout_secs == 0 {
        client_builder
    } else {
        client_builder.read_timeout(Duration::from_secs(u64::from(config.read_timeout_secs)))
    };

    let client_builder = client_builder.user_agent(config.user_agent.unwrap_or(DEFAULT_USER_AGENT));

    let client_builder = match config.proxy {
        Some(p) => {
            // the value is left out, it may hold credentials
            let proxy = Proxy::all(p).map_err(|e| DlmError::CliArgumentError {
                message: format!("invalid --proxy URL - {}", root_cause(&e)),
            })?;
            client_builder.proxy(proxy)
        }
        None => client_builder,
    };

    // redirects are followed, up to reqwest's default of 10
    Ok(client_builder.build()?)
}

/// The headers of every request. A custom `-H` replaces the built-in header of
/// the same name, and can itself be repeated.
fn build_headers(config: &ClientConfig<'_>) -> Result<HeaderMap, DlmError> {
    let mut headers = HeaderMap::new();

    // The file must be saved as the server stores it, at the size it reports:
    // a compressed transfer has neither the size nor the byte offsets of the
    // file, which breaks both the completeness check and resuming.
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

    if let Some((user, pass)) = config.basic_auth {
        let encoded = BASE64.encode(format!("{user}:{pass}"));
        let value = HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|e| {
            DlmError::CliArgumentError {
                message: format!("invalid basic-auth value: {e}"),
            }
        })?;
        headers.insert(AUTHORIZATION, value);
    }

    let mut custom_headers = HeaderMap::new();
    for (name, value) in config.headers {
        let header_name = name
            .parse::<HeaderName>()
            .map_err(|e| DlmError::CliArgumentError {
                message: format!("invalid header name '{name}': {e}"),
            })?;
        let header_value =
            HeaderValue::from_str(value).map_err(|e| DlmError::CliArgumentError {
                message: format!("invalid header value for '{name}': {e}"),
            })?;
        custom_headers.append(header_name, header_value);
    }
    // `extend` replaces the names already there and keeps repeated new ones
    headers.extend(custom_headers);

    Ok(headers)
}

#[cfg(test)]
mod client_tests {
    use super::*;

    fn headers(basic_auth: Option<(&str, &str)>, custom: &[(&str, &str)]) -> HeaderMap {
        let custom: Vec<_> = custom
            .iter()
            .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
            .collect();
        build_headers(&ClientConfig {
            user_agent: None,
            proxy: None,
            connection_timeout_secs: 1,
            read_timeout_secs: 1,
            insecure: false,
            basic_auth,
            headers: &custom,
        })
        .unwrap()
    }

    fn values(headers: &HeaderMap, name: &str) -> Vec<String> {
        headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn repeated_custom_headers_are_all_kept() {
        let h = headers(None, &[("X-Tag", "a"), ("x-tag", "b")]);
        assert_eq!(values(&h, "x-tag"), ["a", "b"]);
    }

    #[test]
    fn custom_headers_replace_the_built_in_ones() {
        let h = headers(Some(("alice", "pw")), &[]);
        assert_eq!(values(&h, "accept-encoding"), ["identity"]);
        assert_eq!(values(&h, "authorization"), ["Basic YWxpY2U6cHc="]);

        let h = headers(
            Some(("alice", "pw")),
            &[("Authorization", "Bearer t"), ("Accept-Encoding", "br")],
        );
        assert_eq!(values(&h, "accept-encoding"), ["br"]);
        assert_eq!(values(&h, "authorization"), ["Bearer t"]);
    }
}
