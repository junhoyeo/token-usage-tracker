use reqwest::{Client, StatusCode};
use std::time::Duration;

const MAX_RETRIES: u32 = 3;
const INITIAL_BACKOFF_MS: u64 = 200;

pub(crate) fn pricing_client() -> Result<Client, String> {
    crate::network::require_online("Pricing fetch")?;
    crate::http::client_builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())
}

/// Fetch a complete body, retrying transient failures in either the request
/// headers or the response stream. Reading `Response::json`/`text` outside
/// this loop would retry only the request and let a single interrupted body
/// fall straight back to stale pricing.
pub(crate) async fn get_with_retry(
    client: &Client,
    url: &str,
    source: &str,
) -> Result<Vec<u8>, String> {
    let mut last_error = None;

    for attempt in 0..MAX_RETRIES {
        match client.get(url).send().await {
            Ok(response) if response.status().is_success() => match response.bytes().await {
                Ok(body) => return Ok(body.to_vec()),
                Err(error) => {
                    last_error = Some(format!(
                        "{source} response body error: {}",
                        super::describe_error(&error)
                    ));
                }
            },
            Ok(response) => {
                let status = response.status();
                if !status.is_server_error() && status != StatusCode::TOO_MANY_REQUESTS {
                    return Err(format!("{source} HTTP {status}"));
                }
                last_error = Some(format!("{source} HTTP {status}"));
            }
            Err(error) => {
                last_error = Some(format!(
                    "{source} network error: {}",
                    super::describe_error(&error)
                ))
            }
        }

        if attempt < MAX_RETRIES - 1 {
            tokio::time::sleep(Duration::from_millis(INITIAL_BACKOFF_MS * (1 << attempt))).await;
        }
    }

    Err(last_error.unwrap_or_else(|| format!("{source} fetch ended without a response")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reserve a port, then release it, so a connect to it is refused rather
    /// than timing out. Binding first is what makes the port reliably free:
    /// hardcoding one would race any other listener on the machine.
    fn refused_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = listener.local_addr().expect("read the bound port").port();
        drop(listener);
        format!("http://127.0.0.1:{port}/pricing.json")
    }

    #[tokio::test]
    async fn retries_an_interrupted_success_response_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pricing.json", listener.local_addr().unwrap());
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);
        std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept pricing request");
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).unwrap();
                server_attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    // A 200 response whose advertised body is cut short fails
                    // while streaming, after `send()` has already succeeded.
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"partial\":",
                        )
                        .unwrap();
                } else {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .unwrap();
                }
            }
        });

        let body = get_with_retry(&pricing_client().unwrap(), &url, "TestSource")
            .await
            .expect("a following complete response should replace the interrupted body");

        assert_eq!(body, b"ok");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    // @keep: this is the #1238 regression, and the assertion is deliberately
    // not on reqwest's or hyper's wording.
    //
    // `reqwest::Error`'s Display for a send failure is "error sending request
    // for url (...)" no matter what went wrong underneath, so a rejected
    // certificate, a refused connection and a DNS failure all print the same
    // line. #1238 arrived with exactly that line and could not be triaged from
    // it. What this pins is the property that made triage possible: the
    // message `get_with_retry` returns must carry more than Display does.
    #[tokio::test]
    async fn network_error_carries_the_cause_display_alone_would_drop() {
        let url = refused_url();
        let client = pricing_client().expect("build the pricing client");

        let message = get_with_retry(&client, &url, "TestSource")
            .await
            .expect_err("a connect to a closed port must fail");

        assert!(
            message.starts_with("TestSource network error: "),
            "the source label must still lead the message, got: {message}"
        );

        // The bare Display, which is what this code used to print. Anchoring on
        // "longer than Display" rather than on the literal cause text keeps a
        // dependency bump from reddening this test for rewording its prose.
        let displayed = crate::http::client()
            .get(&url)
            .send()
            .await
            .expect_err("a connect to a closed port must fail")
            .to_string();
        assert!(
            message.len() > format!("TestSource network error: {displayed}").len(),
            "describe_error must add the source chain beyond Display, got: {message}"
        );
    }
}
