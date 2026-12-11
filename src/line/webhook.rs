//! Inbound webhook: signature check and the subset of event fields we use.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;

/// Checks `x-line-signature`: base64(HMAC-SHA256(channel_secret, raw body)).
/// Must run on the raw bytes exactly as received; any re-serialization breaks it.
/// The comparison is constant-time (`verify_slice`).
pub fn verify_signature(channel_secret: &str, body: &[u8], signature: &str) -> bool {
    let Ok(expected) = STANDARD.decode(signature.trim()) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(channel_secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// Webhook request body. Events stay raw JSON here so that one event of a
/// type we don't model cannot make the whole batch fail to parse; see
/// [`Event::parse_all`].
#[derive(Deserialize)]
pub struct Payload {
    pub events: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// Stable across redeliveries; used for dedupe.
    pub webhook_event_id: String,
    pub source: Source,
    /// Absent on some event types (e.g. leave, memberLeft).
    pub reply_token: Option<String>,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Source {
    #[serde(rename_all = "camelCase")]
    User { user_id: String },
    /// `user_id` is "not always included" per the spec.
    #[serde(rename_all = "camelCase")]
    Group {
        group_id: String,
        user_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Room {
        room_id: String,
        user_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum EventKind {
    Message {
        message: Message,
    },
    Postback {
        postback: Postback,
    },
    /// The bot was added to a group.
    Join,
    MemberJoined {
        joined: Members,
    },
    /// Every event type we don't act on.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Message {
    Text {
        text: String,
        /// Present when the text mentions someone; `isSelf` marks the bot.
        #[serde(default)]
        mention: Option<Mention>,
        /// Set when the message quotes (replies to) an earlier message.
        #[serde(default, rename = "quotedMessageId")]
        quoted_message_id: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Mention {
    pub mentionees: Vec<Mentionee>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mentionee {
    #[serde(default)]
    pub is_self: bool,
}

impl Message {
    /// Whether this message @-mentions the bot itself.
    pub fn mentions_bot(&self) -> bool {
        matches!(self, Message::Text { mention: Some(m), .. } if m.mentionees.iter().any(|x| x.is_self))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Postback {
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Members {
    pub members: Vec<Member>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    pub user_id: String,
}

impl Event {
    /// Parses each raw event independently, logging and skipping the ones
    /// that don't fit our model instead of rejecting the batch.
    pub fn parse_all(raw: Vec<serde_json::Value>) -> Vec<Event> {
        raw.into_iter()
            .filter_map(|v| match serde_json::from_value(v) {
                Ok(e) => Some(e),
                Err(err) => {
                    tracing::warn!(error = %err, "skipping unparseable webhook event");
                    None
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Expected value computed independently:
    // printf '%s' '{"destination":"x","events":[]}' | openssl dgst -sha256 -hmac testsecret -binary | base64
    const BODY: &[u8] = br#"{"destination":"x","events":[]}"#;
    const SIG: &str = "F22xU+8jdsLs6heg7RxaQbsNI8aOZvqc6tBlWZ865xE=";

    #[test]
    fn signature_accepts_valid() {
        assert!(verify_signature("testsecret", BODY, SIG));
    }

    #[test]
    fn signature_rejects_tampering() {
        assert!(!verify_signature("othersecret", BODY, SIG));
        assert!(!verify_signature(
            "testsecret",
            br#"{"destination":"y","events":[]}"#,
            SIG
        ));
        assert!(!verify_signature("testsecret", BODY, "not base64!"));
        assert!(!verify_signature("testsecret", BODY, ""));
    }

    #[test]
    fn parses_group_text_message() {
        // Shape from the "Receive messages (webhook)" doc example.
        let e: Event = serde_json::from_value(json!({
            "type": "message",
            "message": {"type": "text", "id": "468789577898262530", "text": "今天"},
            "webhookEventId": "01H810YECXQQZ37VAXPF6H9E6T",
            "deliveryContext": {"isRedelivery": false},
            "timestamp": 1692251666727u64,
            "source": {"type": "group", "groupId": "Ca56", "userId": "U4af"},
            "replyToken": "38ef",
            "mode": "active"
        }))
        .unwrap();
        assert_eq!(
            e.source,
            Source::Group {
                group_id: "Ca56".into(),
                user_id: Some("U4af".into())
            }
        );
        assert_eq!(e.reply_token.as_deref(), Some("38ef"));
        assert_eq!(
            e.kind,
            EventKind::Message {
                message: Message::Text {
                    text: "今天".into(),
                    mention: None,
                    quoted_message_id: None,
                }
            }
        );
    }

    #[test]
    fn parses_join_postback_member_joined() {
        let base = |kind: serde_json::Value| {
            let mut v = json!({
                "webhookEventId": "id",
                "source": {"type": "group", "groupId": "C1"},
                "replyToken": "rt",
            });
            v.as_object_mut()
                .unwrap()
                .extend(kind.as_object().unwrap().clone());
            serde_json::from_value::<Event>(v).unwrap().kind
        };
        assert_eq!(base(json!({"type": "join"})), EventKind::Join);
        assert_eq!(
            base(json!({"type": "postback", "postback": {"data": "a=done&i=3"}})),
            EventKind::Postback {
                postback: Postback {
                    data: "a=done&i=3".into()
                }
            }
        );
        assert_eq!(
            base(
                json!({"type": "memberJoined", "joined": {"members": [{"type": "user", "userId": "U1"}]}})
            ),
            EventKind::MemberJoined {
                joined: Members {
                    members: vec![Member {
                        user_id: "U1".into()
                    }]
                }
            }
        );
        assert_eq!(base(json!({"type": "unsend"})), EventKind::Other);
        assert_eq!(
            base(json!({"type": "message", "message": {"type": "sticker", "id": "1"}})),
            EventKind::Message {
                message: Message::Other
            }
        );
    }

    #[test]
    fn detects_mention_of_the_bot() {
        // Shape from the reference's "mention to a bot" example.
        let m: Message = serde_json::from_value(json!({
            "type": "text", "id": "1", "text": "@hearth 明天提醒我",
            "mention": {"mentionees": [
                {"index": 0, "length": 7, "type": "user", "userId": "Ubot", "isSelf": true}
            ]}
        }))
        .unwrap();
        assert!(m.mentions_bot());
        let other: Message = serde_json::from_value(json!({
            "type": "text", "id": "1", "text": "@Vicky 嗨",
            "mention": {"mentionees": [{"index": 0, "length": 6, "type": "user", "userId": "Uv", "isSelf": false}]}
        }))
        .unwrap();
        assert!(!other.mentions_bot());
    }

    #[test]
    fn parses_quoted_message_id() {
        let m: Message = serde_json::from_value(json!({
            "type": "text", "id": "2", "text": "好，七點", "quotedMessageId": "468789577898262530"
        }))
        .unwrap();
        assert!(
            matches!(m, Message::Text { quoted_message_id: Some(ref q), .. } if q == "468789577898262530")
        );
    }

    #[test]
    fn bad_event_does_not_drop_batch() {
        let events = Event::parse_all(vec![
            json!({"type": "join"}), // missing webhookEventId / source
            json!({"type": "join", "webhookEventId": "ok", "source": {"type": "group", "groupId": "C1"}}),
        ]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].webhook_event_id, "ok");
    }
}
