//! Asks the website, before each leaderboard read, whether the hides stored
//! here are the ones its members have saved. A hide saved a second ago, or one
//! whose delivery failed, makes the answer no, so the boards withhold instead
//! of showing that member until the next list arrives.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, Uri};
use hyper_rustls::{ConfigBuilderExt as _, HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};

const PATH: &str = "/leaderboards/discord-sync";
const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BODY: usize = 1024;

#[derive(serde::Deserialize)]
struct Answer {
    list: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WebsiteHides {
    client: Client<HttpsConnector<HttpConnector>, Empty<Bytes>>,
    uri: Uri,
}

impl WebsiteHides {
    /// `None` when the origin or the TLS roots are unusable: boards withhold.
    #[must_use]
    pub fn new(origin: &str) -> Option<Self> {
        let uri = format!("{origin}{PATH}").parse().ok()?;
        let tls = rustls::ClientConfig::builder()
            .try_with_platform_verifier()
            .ok()?
            .with_no_client_auth();
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .build();
        Some(Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
            uri,
        })
    }

    /// The read time of the list the website confirmed, or `None` when the
    /// stored hides are out of date or the website gave no usable answer.
    pub async fn confirmed_list(&self) -> Option<String> {
        let request = Request::get(self.uri.clone())
            .header("accept", "application/json")
            .header("user-agent", "two-bot")
            .body(Empty::new())
            .ok()?;
        tokio::time::timeout(TIMEOUT, async {
            let response = self.client.request(request).await.ok()?;
            if response.status() != hyper::StatusCode::OK {
                return None;
            }
            let body = Limited::new(response.into_body(), MAX_BODY)
                .collect()
                .await
                .ok()?;
            serde_json::from_slice::<Answer>(&body.to_bytes())
                .ok()?
                .list
        })
        .await
        .ok()?
    }
}
