//! What is said about an upstream server that failed.
//!
//! The text goes to whoever made the call and to the terminal. It names the
//! host at most, not the rest of the address nor what the headers hold.

use super::config::ResolvedServer;
use reqwest::Url;

const HIDDEN: &str = "…";
/// Shorter parts of an address, such as `mcp`, are words and stay.
const SHORTEST: usize = 8;
/// The same for a user or a password, which are never just words.
const SHORTEST_CREDENTIAL: usize = 3;
/// How the HTTP client names the address of a request that failed.
const REQUEST_ADDRESS: &str = "for url (";

/// The error as it may be shown, with its causes.
pub fn shown(error: &anyhow::Error, name: &str, server: &ResolvedServer) -> anyhow::Error {
    let mut text = shorten_request_addresses(&format!("{error:#}"));
    for value in private_values(server) {
        // The name of the server is said anyway.
        if !name.contains(&value) {
            text = text.replace(&value, HIDDEN);
        }
    }
    anyhow::Error::msg(text)
}

/// Every `for url (<address>)` with only the scheme and the host left.
fn shorten_request_addresses(text: &str) -> String {
    let mut short = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(REQUEST_ADDRESS) {
        let (before, after) = rest.split_at(start + REQUEST_ADDRESS.len());
        // An address holds no space, but it may hold a parenthesis.
        let word = after.find(char::is_whitespace).unwrap_or(after.len());
        let end = after[..word].rfind(')').unwrap_or(word);
        short.push_str(before);
        short.push_str(&origin(&after[..end]));
        rest = &after[end..];
    }
    short.push_str(rest);
    short
}

fn origin(address: &str) -> String {
    Url::parse(address).ok().filter(Url::has_host).map_or_else(
        || HIDDEN.to_owned(),
        |url| url.origin().ascii_serialization(),
    )
}

/// The values of the address and the headers that a text must not repeat, the
/// longest first, so that none is left in part because of a shorter one.
fn private_values(server: &ResolvedServer) -> Vec<String> {
    let mut values = Vec::new();
    // One that cannot be expanded was never sent.
    let expanded = |value: &str| server.expand(value).ok();
    if let Some(address) = server.config.url.as_deref().and_then(expanded) {
        if let Ok(url) = Url::parse(&address) {
            address_values(url.as_str(), &mut values);
        }
        address_values(&address, &mut values);
    }
    for value in server
        .config
        .headers
        .values()
        .filter_map(|value| expanded(value))
    {
        // Without the scheme too, as in `Bearer <token>`.
        let words = value.split_whitespace().map(str::to_owned);
        values.extend(words.filter(|word| word.len() >= SHORTEST));
        if value.len() >= SHORTEST {
            values.push(value);
        }
    }
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

/// The values in an address, as they are written and as they are meant.
fn address_values(address: &str, values: &mut Vec<String>) {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, rest) = rest.split_at(host_end);
    let credentials = authority.rfind('@').map_or("", |at| &authority[..at]);
    let mut add = |part: &str, shortest: usize| {
        // The same decoding as for a form, where the name is what is decoded.
        let meant = reqwest::Url::parse(&format!("x:?{part}"))
            .ok()
            .and_then(|url| url.query_pairs().next().map(|(name, _)| name.into_owned()));
        for value in [Some(part.to_owned()), meant].into_iter().flatten() {
            if value.len() >= shortest {
                values.push(value);
            }
        }
    };
    for part in credentials.split(':') {
        add(part, SHORTEST_CREDENTIAL);
    }
    for part in rest.split(['/', '?', '#', '&', '=', ';']) {
        add(part, SHORTEST);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        config::{McpServerConfig, ServerOrigin},
        transport::{Handshake, connect_server},
    };
    use super::*;
    use anyhow::{Context, anyhow};
    use tokio::net::TcpListener;

    /// Parts of the address and the headers below, none of which may be shown.
    const PARTS: [&str; 6] = [
        "someuser",
        "pa55",
        "path-t0ken",
        "query-t0ken",
        "header-t0ken",
        "with space",
    ];

    fn server(port: u16) -> ResolvedServer {
        ResolvedServer {
            config: McpServerConfig {
                url: Some(format!(
                    "http://someuser:pa55@127.0.0.1:{port}/s/path-t0ken/mcp?key=query-t0ken&n=with%20space"
                )),
                headers: [("X-Key".to_owned(), "header-t0ken".to_owned())].into(),
                ..Default::default()
            },
            origin: ServerOrigin::User,
        }
    }

    async fn failure(server: &ResolvedServer) -> (String, String) {
        let root = tempfile::tempdir().expect("tempdir");
        let error = match connect_server(server, root.path(), Handshake::Ask).await.0 {
            Ok(_) => panic!("nobody is there"),
            Err(error) => error.context("Could not connect to MCP server `notes`"),
        };
        (
            format!("{error:#}"),
            shown(&error, "notes", server).to_string(),
        )
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_reached_is_named_by_its_host_only() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("an address").port();
        drop(listener);

        let (raw, text) = failure(&server(port)).await;

        // What the HTTP client says, or there would be nothing to test.
        assert!(
            raw.contains("path-t0ken") && raw.contains("query-t0ken"),
            "{raw}"
        );
        assert_eq!(PARTS.iter().position(|part| text.contains(part)), None);
        assert!(
            text.contains(&format!("for url (http://127.0.0.1:{port})")),
            "{text}"
        );
        assert!(
            text.contains("Could not connect to MCP server `notes`"),
            "{text}"
        );
    }

    /// As the HTTP client passes on the answer to a call, after its status.
    #[test]
    fn a_server_that_repeats_what_it_was_sent_is_not_quoted_on_it() {
        let said = "unexpected server response: HTTP 404 Not Found: Cannot POST /s/path-t0ken/mcp?key=query-t0ken&n=with%20space (with space) for someuser:pa55 and header-t0ken";
        let error = anyhow!(said).context("MCP tool `notes/list` failed");
        let text = shown(&error, "notes", &server(1)).to_string();
        assert_eq!(PARTS.iter().position(|part| text.contains(part)), None);
        assert_eq!(
            text,
            "MCP tool `notes/list` failed: unexpected server response: HTTP 404 Not Found: Cannot POST /s/…/mcp?key=…&n=… (…) for …:… and …"
        );
    }

    #[test]
    fn what_a_server_says_on_purpose_stays() {
        let said =
            "Mcp error: -32001: Sign in at https://auth.example/start?state=abcdefgh first (mcp)";
        let error = anyhow!("{said}").context("MCP tool `notes/list` failed");
        let text = shown(&error, "notes", &server(1)).to_string();
        assert_eq!(text, format!("MCP tool `notes/list` failed: {said}"));
    }

    #[test]
    fn the_name_of_the_server_stays_when_the_address_holds_it() {
        let mut server = server(1);
        server.config.url = Some("https://example.com/team-notes/abcdefgh".to_owned());
        let error = anyhow!("abcdefgh is unknown").context("MCP tool `team-notes/list` failed");
        assert_eq!(
            shown(&error, "team-notes", &server).to_string(),
            "MCP tool `team-notes/list` failed: … is unknown"
        );
    }

    #[test]
    fn an_address_may_hold_a_parenthesis_or_be_none() {
        for (address, short) in [
            ("https://a.example:8443/x)y?t=1", "https://a.example:8443"),
            ("https://u:p@a.example/", "https://a.example"),
            ("nonsense", HIDDEN),
        ] {
            let error = Err::<(), _>(anyhow!("error sending request for url ({address})"))
                .context("Client error")
                .expect_err("an error");
            assert_eq!(
                shorten_request_addresses(&format!("{error:#}: tcp connect error")),
                format!("Client error: error sending request for url ({short}): tcp connect error")
            );
        }
    }
}
