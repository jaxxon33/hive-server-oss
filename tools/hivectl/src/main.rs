//! hivectl: a stand-in for the Hive app in server tests.
//!
//! hivectl keygen                         → "<secret-hex> <pubkey-hex>"
//! hivectl pubkey <sk>
//! hivectl auth-tag <owner-sk> <agent-pk>  → NIP-OA tag JSON
//! hivectl api <server> <sk> <METHOD> <path> [json-body]
//!     One NIP-98-signed request to hive-api; prints the body, exits 1 on a
//!     non-2xx status. The claim is `api <server> <sk> POST /api/setup/claim '{"code":"…"}'`.
//! hivectl event <sk> <METHOD> <url> [body]
//!     The signed NIP-98 event alone: what a browser sends to sign in, or the
//!     `Authorization` value before base64.

use anyhow::{bail, Context, Result};
use base64::Engine;
use nostr::prelude::*;
use sha2::{Digest, Sha256};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["keygen"] => {
            let keys = Keys::generate();
            println!("{} {}", keys.secret_key().to_secret_hex(), keys.public_key().to_hex());
        }
        ["pubkey", sk] => println!("{}", Keys::parse(sk)?.public_key().to_hex()),
        ["auth-tag", owner_sk, agent_pk] => println!("{}", auth_tag(&Keys::parse(owner_sk)?, agent_pk)?),
        ["api", server, sk, method, path] => api(server, &Keys::parse(sk)?, method, path, None)?,
        ["api", server, sk, method, path, body] => api(server, &Keys::parse(sk)?, method, path, Some(body))?,
        ["event", sk, method, url] => println!("{}", event(&Keys::parse(sk)?, method, url, None)?.as_json()),
        ["event", sk, method, url, body] => println!("{}", event(&Keys::parse(sk)?, method, url, Some(body))?.as_json()),
        _ => bail!(
            "usage: hivectl keygen | pubkey <sk> | auth-tag <owner-sk> <agent-pk> | api <server> <sk> <METHOD> <path> [json] | event <sk> <METHOD> <url> [body]"
        ),
    }
    Ok(())
}

/// NIP-OA owner attestation with no conditions:
/// sig = schnorr(owner, sha256("nostr:agent-auth:<agent-hex>:")).
fn auth_tag(owner: &Keys, agent_pk: &str) -> Result<String> {
    let agent = PublicKey::from_hex(agent_pk).context("agent pubkey")?;
    let digest: [u8; 32] = Sha256::digest(format!("nostr:agent-auth:{}:", agent.to_hex())).into();
    let sig = owner.sign_schnorr(&nostr::secp256k1::Message::from_digest(digest));
    Ok(serde_json::json!(["auth", owner.public_key().to_hex(), "", sig.to_string()]).to_string())
}

/// The NIP-98 event for one request.
fn event(keys: &Keys, method: &str, url: &str, body: Option<&str>) -> Result<Event> {
    // A nonce keeps two requests signed in the same second distinct (hive-api
    // refuses a reused NIP-98 event id).
    let nonce = Keys::generate().public_key().to_hex();
    let mut tags = vec![
        Tag::parse(["u", url])?,
        Tag::parse(["method", method])?,
        Tag::parse(["nonce", &nonce[..16]])?,
    ];
    if let Some(body) = body {
        let hash = hex::encode(Sha256::digest(body.as_bytes()));
        tags.push(Tag::parse(["payload", hash.as_str()])?);
    }
    Ok(EventBuilder::new(Kind::Custom(27235), "").tags(tags).sign_with_keys(keys)?)
}

fn api(server: &str, keys: &Keys, method: &str, path: &str, body: Option<&str>) -> Result<()> {
    let url = format!("{}{}", server.trim_end_matches('/'), path);
    let event = event(keys, method, &url, body)?;
    let header = format!("Nostr {}", base64::engine::general_purpose::STANDARD.encode(event.as_json()));
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let json = "application/json";
    let mut response = match (method, body) {
        ("GET", None) => agent.get(&url).header("Authorization", &header).call()?,
        ("DELETE", None) => agent.delete(&url).header("Authorization", &header).call()?,
        ("POST", None) => agent.post(&url).header("Authorization", &header).send_empty()?,
        ("POST", Some(b)) => agent.post(&url).header("Authorization", &header).header("Content-Type", json).send(b)?,
        ("PUT", Some(b)) => agent.put(&url).header("Authorization", &header).header("Content-Type", json).send(b)?,
        (m, _) => bail!("unsupported: {m} with/without body"),
    };
    let status = response.status().as_u16();
    let text = response.body_mut().read_to_string().unwrap_or_default();
    println!("{text}");
    if !(200..300).contains(&status) {
        eprintln!("HTTP {status}");
        std::process::exit(1);
    }
    Ok(())
}
