//! Reserve, deliver, reconcile and settle a lobby card.

use sqlx::PgPool;
use twilight_model::channel::message::Component;
use two_bot_core::{
    lobby_beacon::Beacon,
    lobby_beacon_store::{self as store, Scope},
};
use two_bot_discord::{
    voice_rooms::{MessageRef, RoomHttp, RoomHttpError},
    ActionExecutor,
};

pub struct BeaconDelivery<'a> {
    pub guild: u64,
    pub pool: &'a PgPool,
    pub http: &'a RoomHttp,
    pub executor: &'a ActionExecutor,
}

pub enum Publication {
    Confirmed(MessageRef),
    Uncertain,
    Declined,
}

pub struct CardEdit<'a> {
    pub id: u64,
    pub text: &'a str,
    pub components: &'a [Component],
    pub peak: usize,
    pub sparked: bool,
    pub closed: bool,
    pub bot: Option<u64>,
    pub nonce_grace_elapsed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Settlement {
    Updated,
    Closed,
    Retry,
}

impl BeaconDelivery<'_> {
    pub async fn publish(
        &self,
        scope: &Scope,
        id: u64,
        card: &Beacon,
        components: &[Component],
        still_valid: impl Fn() -> bool + Send,
    ) -> Publication {
        if scope.guild != self.guild || !still_valid() {
            return Publication::Declined;
        }
        let Ok(Some(ping)) = store::reserve(self.pool, scope, id, card.channel, card.starter).await
        else {
            return Publication::Declined;
        };
        match self
            .http
            .post_lobby_beacon(
                scope.text_channel,
                card,
                components,
                id,
                ping.then_some(scope.role),
                still_valid,
            )
            .await
        {
            Ok(message) => {
                // The caller still needs the real receipt if storage is briefly
                // unavailable. A restart can recover the pending nonce.
                let _ = store::record_message(self.pool, self.guild, id, message.message_id).await;
                Publication::Confirmed(message)
            }
            Err(RoomHttpError::UnknownOutcome) => Publication::Uncertain,
            Err(_) => {
                let _ = store::cancel(self.pool, self.guild, id).await;
                Publication::Declined
            }
        }
    }

    pub async fn edit(&self, message: &mut MessageRef, edit: CardEdit<'_>) -> Settlement {
        if message.message_id == 0 {
            let Some(bot) = edit.bot else {
                return Settlement::Retry;
            };
            let recovered = self
                .executor
                .recover_message_by_nonce(
                    &message.channel_id.to_string(),
                    &edit.id.to_string(),
                    bot,
                )
                .await;
            match recovered {
                Ok(Some(id)) => {
                    let Ok(id) = id.parse() else {
                        return Settlement::Retry;
                    };
                    if store::record_message(self.pool, self.guild, edit.id, id)
                        .await
                        .is_err()
                    {
                        return Settlement::Retry;
                    }
                    message.message_id = id;
                }
                // Timeout or unreadable history preserves the reservation.
                Ok(None) if edit.nonce_grace_elapsed => {}
                _ => return Settlement::Retry,
            }
        }

        let terminal = if message.message_id == 0 {
            true
        } else {
            match self
                .http
                .edit_component_message(*message, edit.text, edit.components)
                .await
            {
                Ok(()) => false,
                Err(
                    RoomHttpError::NotFound
                    | RoomHttpError::AccessDenied
                    | RoomHttpError::Unauthorized
                    | RoomHttpError::InvalidRequest
                    | RoomHttpError::Rejected {
                        status: 400..=499, ..
                    },
                ) => true,
                Err(_) => return Settlement::Retry,
            }
        };
        let closed = edit.closed || terminal;
        if store::record_progress(
            self.pool,
            self.guild,
            edit.id,
            edit.peak,
            edit.sparked,
            closed,
        )
        .await
        .is_err()
        {
            return Settlement::Retry;
        }
        if closed {
            Settlement::Closed
        } else {
            Settlement::Updated
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::StatusCode,
        routing::{patch, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    use two_bot_core::lobby_beacon::Timing;

    #[tokio::test]
    #[ignore = "requires a disposable test database"]
    async fn delivery_settles_receipts_without_repeating_role_mentions() {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let db = two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate::Migrator::DEFAULT)
            .await
            .expect("disposable test database");
        sqlx::raw_sql(include_str!(
            "../../../core/tests/fixtures/lobby_beacon_reservation.sql"
        ))
        .execute(db.pool())
        .await
        .expect("beacon fixture schema");

        let (sent, mut posts) = tokio::sync::mpsc::channel(4);
        let (edited, mut edits) = tokio::sync::mpsc::channel(4);
        let history = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorded = Arc::clone(&history);
        let visible = Arc::new(AtomicBool::new(false));
        let visible_to_server = Arc::clone(&visible);
        let application = Router::new()
            .route("/api/v10/channels/2/messages", post(move |Json(body): Json<Value>| {
                let sent = sent.clone();
                let recorded = Arc::clone(&recorded);
                async move {
                    let content = body["content"].as_str().expect("card text");
                    let (status, response) = if content.contains("<#11>") {
                        (StatusCode::FORBIDDEN, json!({}))
                    } else if content.contains("<#12>") {
                        recorded.lock().expect("history").push(json!({
                            "id": "71", "channel_id": "2", "author": {"id": "99"}, "nonce": body["nonce"],
                        }));
                        (StatusCode::BAD_GATEWAY, json!({}))
                    } else {
                        (StatusCode::OK, json!({"id": "70"}))
                    };
                    sent.try_send(body).expect("capture post");
                    (status, Json(response))
                }
            }).get(move || {
                let history = Arc::clone(&history);
                let visible = visible_to_server.load(Ordering::Relaxed);
                async move { Json(if visible { history.lock().expect("history").clone() } else { vec![] }) }
            }))
            .route("/api/v10/channels/2/messages/{id}", patch(move |Json(body): Json<Value>| {
                let edited = edited.clone();
                async move {
                    if body["content"] == "Denied" {
                        return StatusCode::FORBIDDEN;
                    }
                    edited.try_send(body).expect("capture edit");
                    StatusCode::NO_CONTENT
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let port = listener.local_addr().expect("fixture address").port();
        let server = tokio::spawn(async move { axum::serve(listener, application).await });
        let http = RoomHttp::for_loopback_test(port).expect("loopback rooms transport");
        let executor =
            ActionExecutor::with_proxy("fixture".into(), Some(format!("http://127.0.0.1:{port}")))
                .expect("loopback reconciliation transport");
        let delivery = BeaconDelivery {
            guild: 1,
            pool: db.pool(),
            http: &http,
            executor: &executor,
        };
        let scope = Scope {
            guild: 1,
            text_channel: 2,
            role: 3,
            timing: Timing::default(),
        };
        let make =
            |channel, starter| Beacon::new(channel, starter, "Starter".into(), Duration::ZERO, 1);
        let [confirmed, rejected, uncertain, absent] =
            [(); 4].map(|()| rand::random::<std::num::NonZeroU64>().get());
        let revise = |id, closed| CardEdit {
            id,
            text: "Updated",
            components: &[],
            peak: 2,
            sparked: false,
            closed,
            bot: Some(99),
            nonce_grace_elapsed: false,
        };

        assert!(matches!(
            delivery
                .publish(&scope, confirmed, &make(10, 20), &[], || false)
                .await,
            Publication::Declined
        ));
        assert!(posts.try_recv().is_err());

        let Publication::Confirmed(mut message) = delivery
            .publish(&scope, confirmed, &make(10, 20), &[], || true)
            .await
        else {
            panic!("confirmed receipt");
        };
        let post = posts.try_recv().expect("initial post");
        assert_eq!(post["allowed_mentions"]["roles"], json!(["3"]));
        assert_eq!(post["nonce"], confirmed.to_string());
        assert_eq!(message.message_id, 70);
        assert_eq!(
            delivery.edit(&mut message, revise(confirmed, false)).await,
            Settlement::Updated
        );
        let edit = edits.try_recv().expect("edited card");
        assert_eq!(edit["allowed_mentions"], json!({"parse": []}));
        assert_eq!(
            delivery
                .edit(
                    &mut message,
                    CardEdit {
                        text: "Denied",
                        ..revise(confirmed, false)
                    }
                )
                .await,
            Settlement::Closed
        );
        assert!(edits.try_recv().is_err());
        assert!(matches!(
            delivery
                .publish(&scope, rejected, &make(10, 20), &[], || true)
                .await,
            Publication::Declined
        ));
        assert!(posts.try_recv().is_err());

        assert!(matches!(
            delivery
                .publish(&scope, rejected, &make(11, 21), &[], || true)
                .await,
            Publication::Declined
        ));
        assert_eq!(
            posts.try_recv().expect("rejected post")["allowed_mentions"],
            json!({"parse": []})
        );
        assert!(store::load_open(db.pool(), 1)
            .await
            .expect("released")
            .is_empty());

        assert!(matches!(
            delivery
                .publish(&scope, uncertain, &make(12, 22), &[], || true)
                .await,
            Publication::Uncertain
        ));
        posts.try_recv().expect("ambiguous post");
        let found = store::load_open(db.pool(), 1).await.expect("pending row");
        assert_eq!(found[0].message, None);
        let mut pending = MessageRef {
            channel_id: 2,
            message_id: 0,
        };
        assert_eq!(
            delivery
                .edit(
                    &mut pending,
                    CardEdit {
                        bot: None,
                        ..revise(uncertain, true)
                    }
                )
                .await,
            Settlement::Retry
        );
        assert_eq!(
            delivery.edit(&mut pending, revise(uncertain, true)).await,
            Settlement::Retry
        );
        assert!(edits.try_recv().is_err());
        visible.store(true, Ordering::Relaxed);
        assert_eq!(
            delivery.edit(&mut pending, revise(uncertain, true)).await,
            Settlement::Closed
        );
        assert_eq!(pending.message_id, 71);
        edits.try_recv().expect("recovered card closed");
        assert!(store::load_open(db.pool(), 1)
            .await
            .expect("closed receipt")
            .is_empty());
        assert_eq!(
            store::reserve(db.pool(), &scope, absent, 13, 23)
                .await
                .expect("unconfirmed reservation"),
            Some(false)
        );
        pending.message_id = 0;
        assert_eq!(
            delivery
                .edit(
                    &mut pending,
                    CardEdit {
                        nonce_grace_elapsed: true,
                        ..revise(absent, true)
                    }
                )
                .await,
            Settlement::Closed
        );
        assert!(edits.try_recv().is_err());
        assert!(store::load_open(db.pool(), 1)
            .await
            .expect("closed after grace")
            .is_empty());

        server.abort();
        db.close().await.expect("clean up fixture");
    }
}
