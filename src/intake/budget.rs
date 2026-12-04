//! One budget of bytes for everything intake holds while it reads requests: their bodies as they
//! arrive, then the text they decode to and the events made from it. Past it, intake answers 503.

use std::sync::Arc;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::http::AppState;

/// Bytes intake holds at once by default: the largest body PostHog takes decoded, with room.
pub const DEFAULT_BYTES: usize = 256 * 1024 * 1024;
/// No intake route takes a larger body; `/s/` takes the most.
const MAX_BODY_BYTES: usize = crate::replay::MAX_BODY_BYTES;

/// The bytes intake may hold, shared by every request.
#[derive(Clone)]
pub struct Budget(Arc<Semaphore>);

impl Budget {
    pub fn new(bytes: usize) -> Self {
        Self(Arc::new(Semaphore::new(bytes)))
    }

    /// An empty share of this budget, to grow with [`Held::take`].
    pub fn share(&self) -> Held {
        Held {
            budget: Some(self.0.clone()),
            permit: None,
        }
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self::new(DEFAULT_BYTES)
    }
}

/// The budget is spent: the request is refused with 503, which the SDKs retry.
#[derive(Debug, PartialEq, Eq)]
pub struct Spent;

/// Bytes one request holds of the budget, given back when dropped.
#[derive(Debug, Default)]
pub struct Held {
    budget: Option<Arc<Semaphore>>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Held {
    /// Holds `bytes` more, or fails at once when the budget hasn't them; without a budget, always holds.
    pub fn take(&mut self, bytes: usize) -> Result<(), Spent> {
        let Some(budget) = &self.budget else {
            return Ok(());
        };
        let bytes = u32::try_from(bytes).map_err(|_| Spent)?;
        if bytes == 0 {
            return Ok(());
        }
        let permit = budget
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| Spent)?;
        match &mut self.permit {
            Some(held) => held.merge(permit),
            None => self.permit = Some(permit),
        }
        Ok(())
    }
}

/// The 503 SDKs retry, as intake answers when its queue is full.
pub fn busy() -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        "transient error, please retry",
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

fn too_large() -> Response {
    (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response()
}

/// Reads an intake request's body into the budget before its handler runs, and holds it until
/// the handler answers; one larger than any route takes is refused unread.
pub async fn hold_body(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    let path = request.uri().path();
    let flags = path.starts_with("/flags") || path.starts_with("/decide");
    let (bound, busy): (usize, fn() -> Response) = if flags {
        (super::flags::MAX_BODY_BYTES, super::flags::retry)
    } else {
        (MAX_BODY_BYTES, busy)
    };
    if declared.is_some_and(|length| length > bound) {
        return too_large();
    }
    let (parts, mut body) = request.into_parts();
    let mut held = state.in_flight.share();
    let mut buffer = Vec::with_capacity(declared.unwrap_or(0));
    if held.take(buffer.capacity()).is_err() {
        return busy();
    }
    while let Some(frame) =
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
    {
        let Ok(frame) = frame else {
            return (StatusCode::BAD_REQUEST, "failed to read the request body").into_response();
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let needed = buffer.len() + data.len();
        if needed > bound {
            return too_large();
        }
        if needed > buffer.capacity() {
            let target = needed.max(buffer.capacity() * 2).min(bound);
            if held.take(target - buffer.capacity()).is_err() {
                return busy();
            }
            buffer.reserve_exact(target - buffer.len());
        }
        buffer.extend_from_slice(&data);
    }
    let request = Request::from_parts(parts, Body::from(Bytes::from(buffer)));
    let response = next.run(request).await;
    drop(held);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_grows_until_the_budget_is_spent_and_gives_it_back() {
        let budget = Budget::new(100);
        let mut first = budget.share();
        first.take(60).unwrap();
        first.take(30).unwrap();
        let mut second = budget.share();
        assert_eq!(second.take(20), Err(Spent));
        drop(first);
        second.take(100).unwrap();
        let mut unbounded = Held::default();
        unbounded.take(usize::MAX).unwrap();
    }
}
