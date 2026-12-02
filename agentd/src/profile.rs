//! The agent's kind:0 profile (its display name).
//!
//! agentd signs everything here with the agent's own key: the kind:0 event
//! (with the owner's NIP-OA tag, as the buzz CLI adds it) and a one-shot
//! NIP-98 header for each request. A helper container only carries the
//! signed requests to the relay, so it never sees the agent's key, and agentd
//! reads the raw relay answers itself:
//!
//! - any kind:0 by the agent, readable or not, means "has a profile": it is
//!   left alone, never replaced;
//! - a publish counts only when the relay says `accepted: true` for the
//!   event ID we signed. Anything else is a failure, retried later.

use base64::Engine;
use nostr::{EventBuilder, JsonUtil, Keys, Kind, Tag};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// One signed HTTP request for the helper to send (always POST, JSON body).
#[derive(Debug)]
pub struct Request {
    pub url: String,
    /// `Authorization` header value (`Nostr <base64 event>`).
    pub auth: String,
    pub body: String,
}

/// The relay's HTTP base from the URL agents dial (ws → http, wss → https).
pub fn http_base(relay_url: &str) -> String {
    relay_url
        .trim()
        .replacen("wss://", "https://", 1)
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string()
}

/// A NIP-98 header bound to this URL, method and exact body, as the buzz CLI signs it.
fn nip98(keys: &Keys, url: &str, body: &str) -> Result<String, String> {
    let tag = |parts: &[&str]| Tag::parse(parts.iter().copied()).map_err(|e| e.to_string());
    let tags = vec![
        tag(&["u", url])?,
        tag(&["method", "POST"])?,
        tag(&["nonce", &uuid::Uuid::new_v4().to_string()])?,
        tag(&["payload", &hex::encode(Sha256::digest(body.as_bytes()))])?,
    ];
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .sign_with_keys(keys)
        .map_err(|e| format!("NIP-98 signing failed: {e}"))?;
    Ok(format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(event.as_json())
    ))
}

/// Ask for any kind:0 the agent has published.
pub fn query_request(keys: &Keys, base: &str) -> Result<Request, String> {
    let url = format!("{base}/query");
    let body =
        json!([{ "kinds": [0], "authors": [keys.public_key().to_hex()], "limit": 1 }]).to_string();
    Ok(Request {
        auth: nip98(keys, &url, &body)?,
        url,
        body,
    })
}

/// Whether the query answer holds a kind:0 by this agent. Its content is not
/// parsed: an unreadable profile is still the agent's, and is kept. Anything
/// but a JSON array is an error, never "no profile".
pub fn has_profile(answer: &str, pubkey: &str) -> Result<bool, String> {
    let events: Vec<Value> = serde_json::from_str(answer)
        .map_err(|_| format!("profile query: not an event list: {}", preview(answer)))?;
    Ok(events.iter().any(|e| {
        e.get("kind").and_then(Value::as_u64) == Some(0)
            && e.get("pubkey")
                .and_then(Value::as_str)
                .is_some_and(|p| p.eq_ignore_ascii_case(pubkey))
    }))
}

/// The kind:0 the buzz CLI's `users set-profile --name` would publish for a
/// new agent, with the owner's NIP-OA tag.
pub fn profile_event(keys: &Keys, auth_tag_json: &str, name: &str) -> Result<nostr::Event, String> {
    let parts: Vec<String> =
        serde_json::from_str(auth_tag_json).map_err(|_| "auth tag is not a JSON array")?;
    let auth = Tag::parse(parts).map_err(|e| format!("auth tag: {e}"))?;
    EventBuilder::new(Kind::Metadata, json!({ "display_name": name }).to_string())
        .tags([auth])
        .sign_with_keys(keys)
        .map_err(|e| format!("signing the profile failed: {e}"))
}

/// Submit a signed event.
pub fn submit_request(keys: &Keys, base: &str, event: &nostr::Event) -> Result<Request, String> {
    let url = format!("{base}/events");
    let body = event.as_json();
    Ok(Request {
        auth: nip98(keys, &url, &body)?,
        url,
        body,
    })
}

/// Ok only for `accepted: true` naming exactly the event we sent.
pub fn check_accepted(answer: &str, event_id: &str) -> Result<(), String> {
    let v: Value = serde_json::from_str(answer)
        .map_err(|_| format!("profile publish: unreadable answer: {}", preview(answer)))?;
    let accepted = v.get("accepted").and_then(Value::as_bool) == Some(true);
    let id = v.get("event_id").and_then(Value::as_str).unwrap_or("");
    if accepted && id.eq_ignore_ascii_case(event_id) {
        return Ok(());
    }
    let message = v.get("message").and_then(Value::as_str).unwrap_or("");
    Err(format!(
        "profile publish not accepted (accepted={accepted}, event_id={id:?}): {message}"
    ))
}

/// Split the helper's output (`<body>\n<http status>`) and require a 2xx.
pub fn split_status(output: &str) -> Result<&str, String> {
    let (body, code) = output.rsplit_once('\n').unwrap_or(("", output));
    match code.trim().parse::<u16>() {
        Ok(code) if (200..300).contains(&code) => Ok(body),
        Ok(code) => Err(format!("relay answered {code}: {}", preview(body))),
        Err(_) => Err(format!("helper output has no status: {}", preview(output))),
    }
}

fn preview(text: &str) -> String {
    text.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_auth(auth: &str) -> nostr::Event {
        let b64 = auth.strip_prefix("Nostr ").unwrap();
        let json = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        nostr::Event::from_json(json).unwrap()
    }

    #[test]
    fn relay_url_becomes_the_http_base() {
        assert_eq!(http_base("wss://hive.example/"), "https://hive.example");
        assert_eq!(http_base("ws://192.0.2.10:3000"), "http://192.0.2.10:3000");
    }

    #[test]
    fn requests_are_signed_by_the_agent_for_this_url_and_body() {
        let keys = Keys::generate();
        let q = query_request(&keys, "https://hive.example").unwrap();
        assert_eq!(q.url, "https://hive.example/query");
        let auth = decode_auth(&q.auth);
        auth.verify().unwrap();
        assert_eq!(auth.pubkey, keys.public_key());
        assert_eq!(auth.kind, Kind::Custom(27235));
        let tag = |name: &str| {
            auth.tags
                .iter()
                .find(|t| t.as_slice()[0] == name)
                .map(|t| t.as_slice()[1].clone())
        };
        assert_eq!(tag("u").as_deref(), Some("https://hive.example/query"));
        assert_eq!(tag("method").as_deref(), Some("POST"));
        assert_eq!(
            tag("payload"),
            Some(hex::encode(Sha256::digest(q.body.as_bytes())))
        );
        assert!(!q.body.contains('\n') && q.body.contains(&keys.public_key().to_hex()));
    }

    #[test]
    fn any_own_kind0_counts_even_unreadable_and_errors_are_not_none() {
        let pk = "ab".repeat(32);
        let raw = json!([{ "kind": 0, "pubkey": pk, "content": "not json" }]).to_string();
        assert!(has_profile(&raw, &pk).unwrap(), "malformed content is kept");
        assert!(!has_profile("[]", &pk).unwrap());
        let other = json!([{ "kind": 0, "pubkey": "cd".repeat(32), "content": "{}" }]).to_string();
        assert!(!has_profile(&other, &pk).unwrap());
        for bad in ["", "{\"error\":\"x\"}", "<html>", "null"] {
            assert!(
                has_profile(bad, &pk).is_err(),
                "{bad:?} must not read as no profile"
            );
        }
    }

    #[test]
    fn profile_event_carries_the_name_and_owner_tag() {
        let keys = Keys::generate();
        let tag = json!(["auth", "ef".repeat(32), "", "00".repeat(64)]).to_string();
        let event = profile_event(&keys, &tag, "Phone \"Helper\"\nx").unwrap();
        event.verify().unwrap();
        assert_eq!(event.kind, Kind::Metadata);
        let content: Value = serde_json::from_str(&event.content).unwrap();
        assert_eq!(content, json!({ "display_name": "Phone \"Helper\"\nx" }));
        assert_eq!(event.tags.len(), 1);
        assert_eq!(event.tags.iter().next().unwrap().as_slice()[0], "auth");
        let submit = submit_request(&keys, "https://h", &event).unwrap();
        assert!(!submit.body.contains('\n'), "fits one env-file line");
    }

    #[test]
    fn only_accepted_true_for_our_event_counts() {
        let id = "12".repeat(32);
        let ok = json!({ "event_id": id, "accepted": true, "message": "" }).to_string();
        assert!(check_accepted(&ok, &id).is_ok());
        let rejected = json!({ "event_id": id, "accepted": false, "message": "blocked" });
        let other_id = json!({ "event_id": "34".repeat(32), "accepted": true });
        let no_id = json!({ "accepted": true });
        let string_true = json!({ "event_id": id, "accepted": "true" });
        for bad in [rejected, other_id, no_id, string_true] {
            assert!(check_accepted(&bad.to_string(), &id).is_err(), "{bad}");
        }
        for bad in ["", "ok", "[]", "{\"event_id\":"] {
            assert!(check_accepted(bad, &id).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn helper_output_needs_a_2xx_status() {
        assert_eq!(split_status("[]\n200").unwrap(), "[]");
        assert!(split_status("{\"error\":\"no\"}\n403").is_err());
        assert!(split_status("[]").is_err());
        assert!(split_status("").is_err());
    }
}
