use std::{env, sync::Arc, time::Instant};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use uuid::Uuid;
use web_push::{
    ContentEncoding, IsahcWebPushClient, PartialVapidSignatureBuilder, SubscriptionInfo, Urgency,
    VapidSignatureBuilder, WebPushClient, WebPushMessageBuilder,
};

use crate::{
    error::AppError,
    models::{Game, GameStatus, SeatKind},
    presence::Foreground,
    users::{PushSubscription, UserStore},
};

const LOCAL_DEV_VAPID_PRIVATE_KEY: &str = "GOUXfxqzqhlIXF7mcuoriQnHt7rmodZJQvRK1vD16Bc";

#[derive(Clone)]
pub struct PushService {
    inner: Option<Arc<PushServiceInner>>,
    pub foreground: Arc<Foreground>,
}

struct PushServiceInner {
    vapid: PartialVapidSignatureBuilder,
    public_key: String,
    subject: String,
    client: IsahcWebPushClient,
}

#[derive(Serialize)]
struct GameNotification<'a> {
    title: &'a str,
    body: String,
    url: String,
    tag: String,
}

#[derive(Debug, Serialize)]
pub struct PushSendReport {
    pub configured: bool,
    pub subscriptions: usize,
    pub sent: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

impl PushService {
    pub fn from_env() -> Result<Self, AppError> {
        let private_key = match env::var("VAPID_PRIVATE_KEY") {
            Ok(private_key) if !private_key.trim().is_empty() => private_key,
            Ok(_) => {
                return Err(AppError::internal(
                    "VAPID_PRIVATE_KEY is set but empty; unset it or provide a key",
                ));
            }
            Err(_) if cfg!(debug_assertions) => LOCAL_DEV_VAPID_PRIVATE_KEY.to_string(),
            Err(_) => return Ok(Self::disabled()),
        };

        let subject =
            env::var("VAPID_SUBJECT").unwrap_or_else(|_| "mailto:admin@example.com".to_string());
        Self::from_private_key(&private_key, &subject)
    }

    pub fn from_private_key(private_key: &str, subject: &str) -> Result<Self, AppError> {
        let vapid = VapidSignatureBuilder::from_base64_no_sub(private_key)
            .map_err(|err| AppError::internal(format!("invalid VAPID_PRIVATE_KEY: {err}")))?;
        let public_key = URL_SAFE_NO_PAD.encode(vapid.get_public_key());
        let client = IsahcWebPushClient::new().map_err(AppError::internal)?;

        Ok(Self {
            foreground: Arc::default(),
            inner: Some(Arc::new(PushServiceInner {
                vapid,
                public_key,
                subject: subject.to_string(),
                client,
            })),
        })
    }

    pub fn disabled() -> Self {
        Self {
            inner: None,
            foreground: Arc::default(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    pub fn public_key(&self) -> Option<&str> {
        self.inner.as_ref().map(|inner| inner.public_key.as_str())
    }

    pub async fn notify_turn(&self, users: &UserStore, game: &Game) {
        let Some(user_id) = current_human_turn(game) else {
            return;
        };
        let names = users.player_names().await;
        let body = game
            .moves
            .last()
            .filter(|mv| mv.seat != game.turn)
            .and_then(|mv| game.seats.get(mv.seat))
            .map(|seat| names.seat(seat))
            .map(|name| format!("{name} just played. It is your turn."))
            .unwrap_or_else(|| "It is your turn in Scrabble.".to_string());
        let notification = GameNotification {
            title: "Your turn!",
            body,
            url: format!("/games/{}", game.id),
            tag: format!("turn-{}", game.id),
        };
        self.deliver(users, user_id, game.id, notification).await;
    }

    pub async fn notify_invite(
        &self,
        users: &UserStore,
        user_id: Uuid,
        game_id: Uuid,
        sender: &str,
    ) {
        self.deliver(
            users,
            user_id,
            game_id,
            GameNotification {
                title: "Scrabble invitation",
                body: format!("{sender} invited you to play Scrabble."),
                url: "/#invitations".to_string(),
                tag: format!("invite-{game_id}"),
            },
        )
        .await;
    }

    async fn deliver(
        &self,
        users: &UserStore,
        user_id: Uuid,
        game_id: Uuid,
        notification: GameNotification<'_>,
    ) {
        let Some(inner) = &self.inner else {
            return;
        };
        let Some(user) = users.get(user_id).await else {
            return;
        };
        if user.settings.away_state(chrono::Utc::now()).is_active() {
            return;
        }
        let payload = match serde_json::to_vec(&notification) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(error = %err, %game_id, "could not serialize push payload");
                return;
            }
        };

        let topic = game_id.simple().to_string();
        if user.push_subscriptions.is_empty() {
            tracing::info!(%game_id, %user_id, "no registered device for game notification");
        }
        for subscription in user.push_subscriptions {
            if self
                .foreground
                .visible(user_id, &subscription.endpoint, Instant::now())
            {
                continue;
            }

            match send_one(inner, &subscription, &topic, &payload).await {
                Ok(()) => {
                    tracing::info!(%game_id, %user_id, "push provider accepted game notification")
                }
                Err(
                    web_push::WebPushError::EndpointNotFound(_)
                    | web_push::WebPushError::EndpointNotValid(_)
                    | web_push::WebPushError::InvalidUri,
                ) => {
                    if let Err(err) = users
                        .update(user_id, |user| {
                            user.push_subscriptions.retain(|sub| sub != &subscription)
                        })
                        .await
                    {
                        tracing::warn!(%err, %user_id, "could not remove push subscription");
                    }
                    tracing::info!(%game_id, %user_id, "push subscription removed");
                }
                Err(err) => {
                    tracing::warn!(error = %err, %game_id, %user_id, "web push send failed")
                }
            }
        }
    }

    pub async fn send_test(&self, users: &UserStore, user_id: Uuid) -> PushSendReport {
        let Some(inner) = &self.inner else {
            return PushSendReport {
                configured: false,
                subscriptions: 0,
                sent: 0,
                failed: 0,
                errors: Vec::new(),
            };
        };
        let subscriptions = users
            .get(user_id)
            .await
            .map(|user| user.push_subscriptions)
            .unwrap_or_default();

        let notification = GameNotification {
            title: "Scrabble notification test",
            body: "If you can see this, server push is working.".to_string(),
            url: "/debug/notifications".to_string(),
            tag: "screwball-notification-debug".to_string(),
        };
        let payload = match serde_json::to_vec(&notification) {
            Ok(payload) => payload,
            Err(err) => {
                return PushSendReport {
                    configured: true,
                    subscriptions: subscriptions.len(),
                    sent: 0,
                    failed: subscriptions.len(),
                    errors: vec![format!("could not serialize push payload: {err}")],
                };
            }
        };

        let mut report = PushSendReport {
            configured: true,
            subscriptions: subscriptions.len(),
            sent: 0,
            failed: 0,
            errors: Vec::new(),
        };
        for subscription in subscriptions {
            match send_one(inner, &subscription, "notification-debug", &payload).await {
                Ok(()) => report.sent += 1,
                Err(err) => {
                    report.failed += 1;
                    report
                        .errors
                        .push(format!("{}: {err}", subscription.endpoint));
                    tracing::warn!(
                        error = %err,
                        user_id = %user_id,
                        endpoint = %subscription.endpoint,
                        "debug web push send failed"
                    );
                }
            }
        }
        report
    }
}

/// Push notification endpoints must use HTTPS. Plain HTTP is accepted only for
/// loopback hosts so local development keeps working. The authority is parsed
/// carefully: userinfo (`user:pass@host`) is stripped before the host is
/// compared, otherwise `http://127.0.0.1:***@169.254.169.254/` would look
/// loopback while curl actually connects to 169.254.169.254 (SSRF bypass).
/// Validation runs at subscribe time and again at send time so legacy stored
/// subscriptions are never POSTed blindly.
pub(crate) fn endpoint_allowed(endpoint: &str) -> bool {
    let endpoint = endpoint.trim();
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '\\']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains(['?', '#']) {
        return false;
    }
    // The host follows the last '@'; anything before it is userinfo.
    let authority = authority.rsplit('@').next().unwrap_or_default();
    // Split host and port so malformed ports (non-numeric, empty, out of
    // range) are rejected here instead of failing later as Unspecified.
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            return false;
        };
        let rest = &bracketed[end + 1..];
        let port = rest.strip_prefix(':');
        if !rest.is_empty() && port.is_none() {
            return false;
        }
        (&bracketed[..end], port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() || port.is_some_and(|port| port.parse::<u16>().is_err()) {
        return false;
    }
    if scheme.eq_ignore_ascii_case("https") {
        return true;
    }
    scheme.eq_ignore_ascii_case("http")
        && (host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1")
}

async fn send_one(
    inner: &PushServiceInner,
    subscription: &PushSubscription,
    topic: &str,
    payload: &[u8],
) -> Result<(), web_push::WebPushError> {
    if !endpoint_allowed(&subscription.endpoint) {
        // Legacy rows can predate subscribe-time validation; refuse to POST
        // to them instead of sending to a blindly-chosen host.
        return Err(web_push::WebPushError::InvalidUri);
    }
    let subscription_info = SubscriptionInfo::new(
        subscription.endpoint.clone(),
        subscription.keys.p256dh.clone(),
        subscription.keys.auth.clone(),
    );
    let mut signature_builder = inner.vapid.clone().add_sub_info(&subscription_info);
    signature_builder.add_claim("sub", inner.subject.clone());

    let mut message = WebPushMessageBuilder::new(&subscription_info);
    message.set_payload(ContentEncoding::Aes128Gcm, payload);
    message.set_ttl(86_400);
    message.set_urgency(Urgency::High);
    message.set_topic(topic.to_string());
    message.set_vapid_signature(signature_builder.build()?);
    inner.client.send(message.build()?).await
}

fn current_human_turn(game: &Game) -> Option<Uuid> {
    if game.status != GameStatus::Active {
        return None;
    }
    let seat = game.seats.get(game.turn)?;
    match seat.kind {
        SeatKind::Human {
            user_id: Some(user),
        } => Some(user),
        SeatKind::Human { user_id: None } | SeatKind::Bot { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::endpoint_allowed;

    #[test]
    fn endpoint_allowed_accepts_https_and_loopback_http() {
        for endpoint in [
            "https://push.example.com/sub/1",
            "HTTPS://PUSH.EXAMPLE.COM/sub/1",
            "https://localhost:8443/sub",
            "http://localhost/sub",
            "http://localhost:8080/sub?x=1",
            "http://127.0.0.1:3000/sub",
            "http://[::1]:8080/sub",
            "https://push.example.com:8443/sub",
            "http://user@localhost/sub",
        ] {
            assert!(endpoint_allowed(endpoint), "should allow {endpoint}");
        }
    }

    #[test]
    fn endpoint_allowed_rejects_non_loopback_http_and_malformed_urls() {
        for endpoint in [
            "http://push.example.com/sub/1",
            // userinfo must not make a non-loopback host look loopback
            "http://127.0.0.1:secret@169.254.169.254/latest/meta-data/",
            "http://localhost:secret@evil.example/x",
            "http://***@127.0.0.1.nip.io/x",
            "http://localhost.evil.com/x",
            "http://127.0.0.1.evil.com/x",
            // malformed ports must be rejected here, not fail later as Unspecified
            "http://localhost:bad/sub",
            "http://localhost:/sub",
            "http://localhost:99999/sub",
            "http://localhost:8080:90/sub",
            "http://[::1]:bad/sub",
            "http://[::1/sub",
            "https://",
            "https:///path",
            "https://?x",
            "http://",
            "ftp://localhost/x",
            "localhost",
            "",
        ] {
            assert!(!endpoint_allowed(endpoint), "should reject {endpoint}");
        }
    }
}
