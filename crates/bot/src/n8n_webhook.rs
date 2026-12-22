use std::time::Duration;

use http_body_util::Full;
use hyper::{body::Bytes, header, Request, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use time::OffsetDateTime;
use tracing::instrument::WithSubscriber;
use two_bot_core::Secret;

pub const TIMEOUT: Duration = Duration::from_secs(5);
pub type Signer = fn(&[u8], &str, &str, &[u8]) -> String;
pub type ClientType = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

pub fn client() -> ClientType {
    let https = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_only()
        .enable_http1()
        .build();
    Client::builder(TokioExecutor::new())
        .retry_canceled_requests(false)
        .build(https)
}

#[derive(Debug)]
pub struct Destination {
    pub(crate) url: Secret<Uri>,
    key: Secret<String>,
}

impl Destination {
    pub fn parse(url: &str, key: String) -> Option<Self> {
        let url = url::Url::parse(url).ok()?;
        if url.as_str().len() > 2048
            || url.scheme() != "https"
            || url.domain().is_none()
            || url.as_str().contains(['?', '#'])
            || url.authority().contains('@')
            || !(32..=256).contains(&key.len())
            || key.trim() != key
        {
            return None;
        }
        Some(Self {
            url: Secret::new(url.as_str().parse().ok()?),
            key: Secret::new(key),
        })
    }

    fn request(
        &self,
        sign: Signer,
        id: &str,
        body: String,
        at: &str,
    ) -> Option<Request<Full<Bytes>>> {
        let signed = sign(self.key.expose().as_bytes(), at, id, body.as_bytes());
        Request::post(self.url.expose().clone())
            .header(header::CONTENT_TYPE, "application/json")
            .header("idempotency-key", id)
            .header("x-two-timestamp", at)
            .header("x-two-signature", signed)
            .body(Full::new(Bytes::from(body)))
            .ok()
    }

    pub async fn deliver(&self, client: &ClientType, sign: Signer, id: &str, body: String) -> bool {
        self.deliver_at(client, sign, id, body, OffsetDateTime::now_utc())
            .await
    }

    /// Like [`Self::deliver`], signed for `at`. Receivers refuse a request that is
    /// more than five minutes from its signed time.
    pub async fn deliver_at(
        &self,
        client: &ClientType,
        sign: Signer,
        id: &str,
        body: String,
        at: OffsetDateTime,
    ) -> bool {
        let at = at.unix_timestamp().to_string();
        let Some(request) = self.request(sign, id, body, &at) else {
            return false;
        };
        matches!(tokio::time::timeout(TIMEOUT, async { client.request(request).await }
                     .with_subscriber(tracing::Dispatch::none())).await,
                 Ok(Ok(response)) if response.status().is_success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::{Hmac, KeyInit, Mac};
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn request_signs_the_exact_body_and_scope() -> Result<(), Box<dyn std::error::Error>> {
        let key = "synthetic-test-key-".repeat(2);
        let target = Destination::parse("https://example.test/hook", key.clone())
            .ok_or("fixture destination is invalid")?;
        let signers: [(&str, Signer); 3] = [
            ("/game-night/v1", two_bot_core::game_night::sign),
            ("/event-published/v1", two_bot_core::event_social::sign),
            ("/retention-alert/v1", two_bot_core::retention_alert::sign),
        ];
        for (scope, sign) in signers {
            let request = target
                .request(sign, "event-key", "Hi There".into(), "1795914000")
                .ok_or("fixture request is invalid")?;
            assert_eq!(request.method(), "POST");
            assert_eq!(request.headers()["idempotency-key"], "event-key");
            assert_eq!(request.headers()["x-two-timestamp"], "1795914000");
            let header = request.headers()["x-two-signature"].to_str()?;
            let tag = hex::decode(
                header
                    .strip_prefix("sha256=")
                    .ok_or("missing signature prefix")?,
            )?;
            let body = request.into_body().collect().await?.to_bytes();
            assert_eq!(body, "Hi There");
            let canonical = format!("POST\n{scope}\n1795914000\nevent-key\ncc6d5896d770101ef0280c943a2d3c3f24cd5b11464a5186daf7a238477162ac");
            let mac = Hmac::<sha2::Sha256>::new_from_slice(key.as_bytes())
                .map_err(|_| "fixture HMAC key length")?;
            mac.chain_update(canonical)
                .verify_slice(&tag)
                .map_err(|_| "signature mismatch")?;
        }
        Ok(())
    }
}
