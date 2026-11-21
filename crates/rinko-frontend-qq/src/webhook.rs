use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, Signer, SigningKey};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::{AckMode, QqConfig};
use crate::inbox::{Admission, Event, Inbox, ReplyTo, Target};

#[derive(Clone)]
struct Webhook {
    bot_id: String,
    key: SigningKey,
    inbox: Inbox,
    ack_mode: AckMode,
    max_age_secs: u64,
    reply_window_ms: i64,
}

pub fn router(config: &QqConfig, inbox: Inbox) -> anyhow::Result<Router> {
    config.validate()?;
    let state = Webhook {
        bot_id: config.app_id.clone(),
        key: signing_key(&config.client_secret),
        inbox,
        ack_mode: config.ack_mode,
        max_age_secs: config.signature_max_age_secs,
        reply_window_ms: config.reply_window_secs as i64 * 1000,
    };
    Ok(Router::new()
        .route(&config.webhook_path, post(callback))
        .route("/healthz", get(|| async { StatusCode::OK }))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state))
}

fn signing_key(secret: &str) -> SigningKey {
    let mut seed = [0; 32];
    for (byte, source) in seed.iter_mut().zip(secret.bytes().cycle()) {
        *byte = source;
    }
    SigningKey::from_bytes(&seed)
}

#[derive(Deserialize)]
struct Envelope {
    op: u8,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    t: String,
    #[serde(default)]
    d: Value,
}

#[derive(Deserialize)]
struct Challenge {
    plain_token: String,
    event_ts: String,
}

async fn callback(State(state): State<Webhook>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(app_id) = headers.get("x-bot-appid")
        && app_id.as_bytes() != state.bot_id.as_bytes()
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let Ok(envelope) = serde_json::from_slice::<Envelope>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if envelope.op == 13 {
        tracing::info!("Handling QQ webhook validation challenge (op=13)");
        return challenge(&state.key, envelope.d);
    }
    if envelope.op != 0 {
        tracing::warn!(op = envelope.op, "Ignoring unexpected QQ webhook opcode");
        return StatusCode::BAD_REQUEST.into_response();
    }

    let now = Utc::now().timestamp_millis();
    let Some(signed_at_ms) = verify_dispatch(&state, &headers, &body, now) else {
        tracing::warn!(event_type = %envelope.t, "QQ webhook signature verification failed");
        return StatusCode::UNAUTHORIZED.into_response();
    };

    let result = match actionable_event(&state, &envelope, now, signed_at_ms) {
        Ok(Some(event)) => {
            tracing::info!(
                event_type = %envelope.t,
                envelope_id = %event.envelope_id,
                text = %event.text,
                "Accepted QQ webhook event"
            );
            state.inbox.accept(event).await
        }
        Ok(None) => {
            let Some(id) = envelope.id.filter(|id| valid_id(id)) else {
                // Some platform notifications omit IDs and have no work to persist.
                return ack(state.ack_mode);
            };
            state.inbox.ignore(state.bot_id, id, now).await
        }
        Err(()) => {
            tracing::warn!(event_type = %envelope.t, "Malformed QQ webhook dispatch payload");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    match result {
        Ok(Admission::Full) => {
            tracing::warn!("QQ inbox is full; returning 503");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Ok(admission @ (Admission::Queued | Admission::Ignored | Admission::Duplicate)) => {
            tracing::debug!(?admission, event_type = %envelope.t, "Committed QQ webhook event");
            ack(state.ack_mode)
        }
        Err(_) => {
            tracing::warn!("failed to commit QQ callback to inbox");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

fn challenge(key: &SigningKey, data: Value) -> Response {
    let Ok(challenge) = serde_json::from_value::<Challenge>(data) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // Keep challenge tokens distinct from JSON event bodies: both signature
    // protocols use the same Ed25519 key and concatenate a timestamp and bytes.
    if parse_timestamp(&challenge.event_ts).is_none()
        || challenge.plain_token.is_empty()
        || challenge.plain_token.len() > 256
        || !challenge
            .plain_token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/=_-".contains(&byte))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let message = format!("{}{}", challenge.event_ts, challenge.plain_token);
    Json(json!({
        "plain_token": challenge.plain_token,
        "signature": hex::encode(key.sign(message.as_bytes()).to_bytes()),
    }))
    .into_response()
}

fn parse_timestamp(timestamp: &str) -> Option<i64> {
    if !(1..=12).contains(&timestamp.len()) || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    timestamp.parse::<i64>().ok()?.checked_mul(1000)
}

fn verify_dispatch(state: &Webhook, headers: &HeaderMap, body: &[u8], now: i64) -> Option<i64> {
    let timestamp = headers.get("x-signature-timestamp")?.to_str().ok()?;
    let signed_at = parse_timestamp(timestamp)?;
    if now.abs_diff(signed_at) > state.max_age_secs * 1000 {
        return None;
    }
    let mut signature = [0; 64];
    hex::decode_to_slice(
        headers.get("x-signature-ed25519")?.as_bytes(),
        &mut signature,
    )
    .ok()?;
    let mut message = Vec::with_capacity(timestamp.len() + body.len());
    message.extend(timestamp.as_bytes());
    message.extend(body);
    state
        .key
        .verifying_key()
        .verify_strict(&message, &Signature::from_bytes(&signature))
        .ok()?;
    Some(signed_at)
}

fn ack(mode: AckMode) -> Response {
    match mode {
        AckMode::Http200 => StatusCode::OK.into_response(),
        AckMode::Http204 => StatusCode::NO_CONTENT.into_response(),
        AckMode::Op12Json => Json(json!({"op": 12, "d": 0})).into_response(),
    }
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}

fn id_at<'a>(data: &'a Value, pointer: &str) -> Option<&'a str> {
    data.pointer(pointer)?.as_str().filter(|id| valid_id(id))
}

fn actionable_event(
    state: &Webhook,
    envelope: &Envelope,
    now: i64,
    signed_at_ms: i64,
) -> Result<Option<Event>, ()> {
    let data = &envelope.d;
    let (direct, requires_command, supports_event_reply) = match envelope.t.as_str() {
        "GROUP_AT_MESSAGE_CREATE" => (false, false, false),
        "GROUP_MESSAGE_CREATE" => (false, true, false),
        "C2C_MESSAGE_CREATE" => (true, false, false),
        "GROUP_MSG_RECEIVE" => (false, true, true),
        "C2C_MSG_RECEIVE" => (true, false, true),
        _ => return Ok(None),
    };
    let text = data
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let text = if envelope.t == "GROUP_AT_MESSAGE_CREATE" {
        strip_leading_mentions(text)
    } else {
        text
    };
    if text.is_empty() || (requires_command && !text.starts_with('/')) {
        return Ok(None);
    }
    let (target, sender) = if direct {
        let sender = id_at(data, "/author/user_openid").ok_or(())?;
        (Target::Direct(sender.into()), sender)
    } else {
        (
            Target::Group(id_at(data, "/group_openid").ok_or(())?.into()),
            id_at(data, "/author/member_openid").ok_or(())?,
        )
    };
    let qq_envelope_id = envelope.id.as_deref().filter(|id| valid_id(id));
    let reply_to = match id_at(data, "/id") {
        Some(message_id) => ReplyTo::Message(message_id.into()),
        None if supports_event_reply => ReplyTo::Event(qq_envelope_id.ok_or(())?.into()),
        None => return Err(()),
    };
    let source_seq = data
        .get("msg_seq")
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
        .unwrap_or(0);
    let business_key = json!([
        target.resource(),
        target.id(),
        reply_to.field(),
        reply_to.id(),
        source_seq,
    ])
    .to_string();

    let event_time = data
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|timestamp| DateTime::parse_from_rfc3339(timestamp).ok())
        .map_or(signed_at_ms, |time| time.timestamp_millis());
    let envelope_id =
        qq_envelope_id.map_or_else(|| format!("derived:{business_key}"), str::to_owned);
    Ok(Some(Event {
        bot_id: state.bot_id.clone(),
        envelope_id,
        business_key,
        target,
        sender_id: sender.into(),
        text: text.into(),
        reply_to,
        received_at_ms: now,
        deadline_ms: event_time
            .min(signed_at_ms)
            .min(now)
            .saturating_add(state.reply_window_ms),
    }))
}

fn strip_leading_mentions(mut text: &str) -> &str {
    while let Some((id, tail)) = text
        .strip_prefix("<@")
        .and_then(|rest| rest.split_once('>'))
    {
        let id = id.strip_prefix('!').unwrap_or(id);
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            break;
        }
        text = tail.trim_start();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_matches_qq_reference_signature_and_rejects_json_signing() {
        let key = signing_key("DG5FNA");
        assert_eq!(key.to_bytes(), *b"DG5FNADG5FNADG5FNADG5FNADG5FNADG");
        let official = signing_key("DG5g3B4j9X2KOErG");
        let raw = "1725442341Arq0D5A61EgUu4OxUvOp";
        assert_eq!(
            hex::encode(official.sign(raw.as_bytes()).to_bytes()),
            "87befc99c42c651b3aac0278e71ada338433ae26fcb24307bdc5ad38c1adc2d01bcfcadc0842edac85e85205028a1132afe09280305f13aa6909ffc2d652c706"
        );
        assert_eq!(
            challenge(
                &key,
                json!({"event_ts":"1725442341","plain_token":"{\"op\":0}"})
            )
            .status(),
            StatusCode::BAD_REQUEST
        );
    }
}
