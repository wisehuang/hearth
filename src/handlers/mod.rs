//! Webhook entry point and event dispatch.

pub mod assistant;
pub mod commands;
pub mod snapshot;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};

use crate::AppState;
use crate::domain::conversation;
use crate::handlers::assistant::{Reply, Request};
use crate::line::client::Message;
use crate::line::webhook::{
    Event, EventKind, Message as InboundMessage, Payload, Source, verify_signature,
};

/// `POST /callback`. Verifies the signature on the raw body, then answers 200
/// immediately and processes events in the background (tracked, so shutdown
/// waits for them), so LINE never times out waiting on our DB or API calls.
pub async fn callback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(signature) = headers
        .get("x-line-signature")
        .and_then(|v| v.to_str().ok())
    else {
        tracing::warn!("webhook without x-line-signature");
        return StatusCode::BAD_REQUEST;
    };
    if !verify_signature(&state.channel_secret, &body, signature) {
        tracing::warn!("webhook signature mismatch");
        return StatusCode::BAD_REQUEST;
    }

    // A correctly signed body that we can't parse won't parse on redelivery
    // either, so acknowledge it rather than invite retries.
    let payload: Payload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            tracing::error!(error = %err, "signed webhook body is not valid JSON");
            return StatusCode::OK;
        }
    };
    let events = Event::parse_all(payload.events);
    if !events.is_empty() {
        state.tasks.spawn(dispatch(state.clone(), events));
    }
    StatusCode::OK
}

async fn dispatch(state: Arc<AppState>, events: Vec<Event>) {
    for event in events {
        match route(&event, state.allowed_group_id.as_deref()) {
            Route::Handle => {
                match crate::db::first_delivery(&state.db, &event.webhook_event_id).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::info!(event_id = %event.webhook_event_id, "skipping redelivered event");
                        continue;
                    }
                    // Fail closed: without dedupe a redelivery could double-apply
                    // a command (e.g. a memo saved twice).
                    Err(err) => {
                        tracing::error!(error = %err, event_id = %event.webhook_event_id, "dedupe check failed; dropping event");
                        continue;
                    }
                }
                handle(&state, &event).await;
            }
            Route::Pair { group_id } => {
                // The log line is the fallback if the reply fails.
                tracing::warn!(%group_id, "pairing mode: set ALLOWED_GROUP_ID to this group id");
                if let Some(token) = &event.reply_token {
                    let text = format!("請把此 ID 設為 ALLOWED_GROUP_ID：\n{group_id}");
                    if let Err(err) = state.line.reply(token, &[Message::text(text)]).await {
                        tracing::error!(error = %err, "pairing reply failed");
                    }
                }
            }
            Route::Ignore => {
                tracing::debug!(event_id = %event.webhook_event_id, "ignored event");
            }
        }
    }
}

/// One event from the allowed group. Text for the bot ("hearth …",
/// @-mention, a reply quoting a bot message, or the next thing said by
/// someone the bot just asked a question) goes to the AI; anything else is
/// chat and stays local. Postbacks are 完成 button taps (「今天」 and pushed reminders). Every reply is
/// recorded as conversation context.
async fn handle(state: &AppState, event: &Event) {
    let user_id = match &event.source {
        Source::Group { user_id, .. } => user_id.as_deref(),
        _ => None,
    };
    let now = jiff::Timestamp::now();
    let result = match &event.kind {
        EventKind::Postback { postback } => commands::postback(state, user_id, &postback.data, now)
            .await
            .map(|r| r.map(Reply::text)),
        EventKind::Message {
            message:
                message @ InboundMessage::Text {
                    text,
                    quoted_message_id,
                    ..
                },
        } => {
            let quoted = quoted_message_id.as_deref();
            let asked = was_asked(state, user_id, now).await;
            let request = match assistant::trigger(text, message.mentions_bot()) {
                Some(request) => Some((request, false)),
                None => match quoted {
                    Some(q) if quotes_bot(state, q).await => Some((text.trim(), false)),
                    // Quoting someone else: talking to them.
                    Some(_) => None,
                    None => asked.then_some((text.trim(), true)),
                },
            };
            match request {
                Some((text, maybe_chat)) => {
                    let request = Request {
                        user_id,
                        text,
                        quoted,
                        maybe_chat,
                    };
                    match assistant::respond(state, request, now).await {
                        // Fails only before doing anything. This may be plain
                        // chat, which must never draw an error reply.
                        Err(err) if maybe_chat => {
                            tracing::error!(error = format!("{err:#}"), "answer not processed");
                            Ok(None)
                        }
                        result => result,
                    }
                }
                None => Ok(commands::bind_prompt_once(state, user_id)
                    .await
                    .map(|m| Reply {
                        messages: vec![m],
                        awaiting_answer: false,
                    })),
            }
        }
        _ => {
            tracing::debug!(event_id = %event.webhook_event_id, kind = ?event.kind, "no handler for event");
            return;
        }
    };
    let reply = match result {
        Ok(Some(reply)) => reply,
        Ok(None) => return,
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), event_id = %event.webhook_event_id, "command failed");
            Reply::text("出了點問題，請稍後再試")
        }
    };
    let Some(token) = &event.reply_token else {
        return;
    };
    match state.line.reply(token, &reply.messages).await {
        Ok(ids) => {
            let at = jiff::Timestamp::now();
            // The question, if any, is in the last message.
            let awaiting = user_id.filter(|_| reply.awaiting_answer);
            let last = reply.messages.len().saturating_sub(1);
            for (i, message) in reply.messages.iter().enumerate() {
                let id = ids.get(i).map(String::as_str);
                let awaiting = awaiting.filter(|_| i == last);
                if let Err(err) =
                    conversation::record_bot(&state.db, at, message.plain_text(), id, awaiting)
                        .await
                {
                    tracing::warn!(error = %err, "recording reply failed");
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, event_id = %event.webhook_event_id, "reply failed");
        }
    }
}

/// Whether the bot just asked this person something. A DB error counts as
/// no, like in [`quotes_bot`].
async fn was_asked(state: &AppState, user_id: Option<&str>, now: jiff::Timestamp) -> bool {
    let Some(uid) = user_id else {
        return false;
    };
    conversation::take_awaited(&state.db, uid, now)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "open question lookup failed");
            false
        })
}

/// Whether `quoted` is a message the bot sent. A DB error counts as no:
/// the message is then treated as chat and stays silent.
async fn quotes_bot(state: &AppState, quoted: &str) -> bool {
    conversation::is_bot_message(&state.db, quoted)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "quoted message lookup failed");
            false
        })
}

#[derive(Debug, PartialEq)]
enum Route {
    Handle,
    Pair { group_id: String },
    Ignore,
}

/// Single-group allow-list. With no group configured (pairing mode) the only
/// thing we act on is being invited into a group, to reveal its id.
fn route(event: &Event, allowed_group_id: Option<&str>) -> Route {
    let Source::Group { group_id, .. } = &event.source else {
        return Route::Ignore;
    };
    match allowed_group_id {
        Some(allowed) if allowed == group_id => Route::Handle,
        Some(_) => Route::Ignore,
        None if event.kind == EventKind::Join => Route::Pair {
            group_id: group_id.clone(),
        },
        None => Route::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(source: Source, kind: EventKind) -> Event {
        Event {
            webhook_event_id: "id".into(),
            source,
            reply_token: Some("rt".into()),
            kind,
        }
    }

    fn group(id: &str) -> Source {
        Source::Group {
            group_id: id.into(),
            user_id: Some("U1".into()),
        }
    }

    #[test]
    fn allowed_group_is_handled_others_ignored() {
        let allowed = Some("C1");
        assert_eq!(
            route(&event(group("C1"), EventKind::Join), allowed),
            Route::Handle
        );
        assert_eq!(
            route(&event(group("C2"), EventKind::Join), allowed),
            Route::Ignore
        );
        let dm = Source::User {
            user_id: "U1".into(),
        };
        assert_eq!(route(&event(dm, EventKind::Other), allowed), Route::Ignore);
        let room = Source::Room {
            room_id: "C1".into(),
            user_id: None,
        };
        assert_eq!(
            route(&event(room, EventKind::Other), allowed),
            Route::Ignore
        );
    }

    #[test]
    fn pairing_mode_only_reacts_to_join() {
        assert_eq!(
            route(&event(group("C9"), EventKind::Join), None),
            Route::Pair {
                group_id: "C9".into()
            }
        );
        assert_eq!(
            route(&event(group("C9"), EventKind::Other), None),
            Route::Ignore
        );
        let dm = Source::User {
            user_id: "U1".into(),
        };
        assert_eq!(route(&event(dm, EventKind::Join), None), Route::Ignore);
    }
}
