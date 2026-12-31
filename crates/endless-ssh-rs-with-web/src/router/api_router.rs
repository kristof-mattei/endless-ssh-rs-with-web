use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use thiserror::Error;
use tracing::{Level, event};

use crate::db;
use crate::router::ws_router::ws_handler;
use crate::state::ApplicationState;

pub(super) fn build_api_router(state: ApplicationState) -> Router {
    Router::new()
        .route("/ws", get(ws_handler))
        .route("/stats", get(stats_handler))
        .with_state(state)
}

#[derive(Debug, Deserialize)]
pub(super) struct StatsQueryParams {
    from: Option<String>,
    to: Option<String>,
}

#[derive(Debug, Error, PartialEq)]
enum InvalidRange {
    #[error("`from` needs to be before `to`")]
    Reversed,
    #[error("`to` is too early")]
    ToTooEarly,
}

impl StatsQueryParams {
    /// Returns `None` without `from` and `to`. An invalid `to` becomes `now`, and a missing or invalid `from` becomes 24 hours before `to`.
    fn range(&self, now: Timestamp) -> Result<Option<(Timestamp, Timestamp)>, InvalidRange> {
        if self.from.is_none() && self.to.is_none() {
            return Ok(None);
        }

        let to = self
            .to
            .as_deref()
            .and_then(|s| s.parse::<Timestamp>().ok())
            .unwrap_or(now);

        let from = match self
            .from
            .as_deref()
            .and_then(|s| s.parse::<Timestamp>().ok())
        {
            Some(from) => from,
            None => to
                .checked_sub(SignedDuration::from_hours(24))
                .map_err(|_error| InvalidRange::ToTooEarly)?,
        };

        if from > to {
            return Err(InvalidRange::Reversed);
        }

        Ok(Some((from, to)))
    }
}

// GET /api/stats?from=<rfc3339>&to=<rfc3339>
async fn stats_handler(
    Query(params): Query<StatsQueryParams>,
    State(state): State<ApplicationState>,
) -> impl IntoResponse {
    let from_to = match params.range(Timestamp::now()) {
        Ok(from_to) => from_to,
        Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    };

    match db::get_stats(&state.db_pool, from_to).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => {
            event!(Level::ERROR, ?error, "Stats query failed");

            (StatusCode::INTERNAL_SERVER_ERROR, "stats query failed").into_response()
        },
    }
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};
    use pretty_assertions::assert_eq;

    use super::{InvalidRange, StatsQueryParams};

    const NOW: Timestamp = Timestamp::UNIX_EPOCH;

    fn range(
        from: Option<Timestamp>,
        to: Option<Timestamp>,
    ) -> Result<Option<(Timestamp, Timestamp)>, InvalidRange> {
        let params = StatsQueryParams {
            from: from.map(|from| from.to_string()),
            to: to.map(|to| to.to_string()),
        };

        params.range(NOW)
    }

    #[test]
    fn range_without_from_starts_24_hours_before_to() {
        let from = NOW - SignedDuration::from_hours(24);

        assert_eq!(Ok(Some((from, NOW))), range(None, Some(NOW)));
    }

    #[test]
    fn range_rejects_to_without_24_earlier_hours() {
        assert_eq!(
            Err(InvalidRange::ToTooEarly),
            range(None, Some(Timestamp::MIN))
        );
    }

    #[test]
    fn range_rejects_from_after_to() {
        assert_eq!(
            Err(InvalidRange::Reversed),
            range(Some(NOW), Some(Timestamp::MIN))
        );
    }
}
