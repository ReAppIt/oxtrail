//! Session cookies: a random token in the browser, only its SHA-256 in the `sessions` table.

use axum::http::{HeaderMap, HeaderValue, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::clock::now_ms;
use crate::models::{Session, User};

/// The cookie over plain HTTP: loopback names, or `OXTRAIL_HTTPS=false`.
pub const COOKIE: &str = "oxtrail_session";
/// The cookie over HTTPS: browsers keep a `__Host-` cookie only if `Secure`, and never from a subdomain.
pub const SECURE_COOKIE: &str = "__Host-oxtrail_session";
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
/// Unused this long, a session ends.
const IDLE_MS: i64 = 30 * DAY_MS;
/// Used or not, a session ends this long after sign-in.
const ABSOLUTE_MS: i64 = 90 * DAY_MS;
/// `last_seen_ms` is written at most this often.
const TOUCH_MS: i64 = 5 * 60 * 1_000;

/// Starts a session for `user_id`; returns the token for the cookie.
pub async fn start(db: &mut toasty::Db, user_id: uuid::Uuid) -> anyhow::Result<String> {
    let token = random_token()?;
    let now = now_ms();
    toasty::create!(Session {
        token_hash: token_hash(&token),
        user_id,
        created_at_ms: now,
        last_seen_ms: now,
    })
    .exec(db)
    .await?;
    Ok(token)
}

/// The signed-in user, if the request carries a live session cookie (the `__Host-` one if `secure`).
pub async fn user(
    db: &mut toasty::Db,
    headers: &HeaderMap,
    secure: bool,
) -> toasty::Result<Option<User>> {
    let Some(token) = token(headers, secure) else {
        return Ok(None);
    };
    let Some(mut session) = Session::filter_by_token_hash(token_hash(token))
        .first()
        .exec(db)
        .await?
    else {
        return Ok(None);
    };
    let now = now_ms();
    // Deleting an ended session and noting a use are housekeeping: the request goes on without them.
    if now - session.last_seen_ms > IDLE_MS || now - session.created_at_ms > ABSOLUTE_MS {
        if let Err(error) = session.delete().exec(db).await {
            tracing::warn!(%error, "couldn't delete an ended session");
        }
        return Ok(None);
    }
    if now - session.last_seen_ms > TOUCH_MS
        && let Err(error) = toasty::update!(session { last_seen_ms: now })
            .exec(db)
            .await
    {
        tracing::warn!(%error, "couldn't note a session's use");
    }
    User::filter_by_id(session.user_id).first().exec(db).await
}

/// Ends the request's session, if any.
pub async fn end(db: &mut toasty::Db, headers: &HeaderMap, secure: bool) -> toasty::Result<()> {
    if let Some(token) = token(headers, secure) {
        Session::filter_by_token_hash(token_hash(token))
            .delete()
            .exec(db)
            .await?;
    }
    Ok(())
}

/// Ends every session of `user_id` but the one whose token is `keep`.
pub async fn end_others(
    db: &mut dyn toasty::Executor,
    user_id: uuid::Uuid,
    keep: Option<&str>,
) -> toasty::Result<()> {
    let keep = keep.map(token_hash);
    for session in Session::filter_by_user_id(user_id).exec(db).await? {
        if Some(&session.token_hash) != keep.as_ref() {
            session.delete().exec(db).await?;
        }
    }
    Ok(())
}

/// `Set-Cookie` for a new session: `__Host-` and `Secure` when the request is over HTTPS.
pub fn set_cookie(token: &str, secure: bool) -> HeaderValue {
    let max_age = ABSOLUTE_MS / 1_000;
    let (name, flag) = names(secure);
    HeaderValue::from_str(&format!(
        "{name}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{flag}"
    ))
    .expect("token is base64url")
}

/// `Set-Cookie` that removes the session cookie.
pub fn clear_cookie(secure: bool) -> HeaderValue {
    let (name, flag) = names(secure);
    HeaderValue::from_str(&format!(
        "{name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{flag}"
    ))
    .expect("static text")
}

fn names(secure: bool) -> (&'static str, &'static str) {
    match secure {
        true => (SECURE_COOKIE, "; Secure"),
        false => (COOKIE, ""),
    }
}

/// The request's session token: only the `__Host-` cookie counts over HTTPS.
pub(crate) fn token(headers: &HeaderMap, secure: bool) -> Option<&str> {
    let wanted = names(secure).0;
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name == wanted && !value.is_empty()).then_some(value)
        })
}

/// 32 random bytes, base64url: for cookies and links.
pub(crate) fn random_token() -> anyhow::Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// SHA-256, hex: the only form of a token Oxtrail stores.
pub(crate) fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
