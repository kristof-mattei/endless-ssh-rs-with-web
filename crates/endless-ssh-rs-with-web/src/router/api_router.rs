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
    from: Option<Timestamp>,
    to: Option<Timestamp>,
}

#[derive(Debug, Error, PartialEq)]
enum InvalidRange {
    #[error("`from` needs to be before `to`")]
    Reversed,
    #[error("`to` is too early")]
    ToTooEarly,
}

impl StatsQueryParams {
    /// Returns `None` without `from` and `to`. A missing `to` becomes `now`, and a missing `from` becomes 24 hours before `to`.
    fn range(&self, now: Timestamp) -> Result<Option<(Timestamp, Timestamp)>, InvalidRange> {
        if self.from.is_none() && self.to.is_none() {
            return Ok(None);
        }

        let to = self.to.unwrap_or(now);

        let from = match self.from {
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
    use axum::extract::Query;
    use axum::http::{StatusCode, Uri};
    use jiff::{SignedDuration, Timestamp};
    use pretty_assertions::assert_eq;

    use super::{InvalidRange, StatsQueryParams};

    const NOW: Timestamp = Timestamp::UNIX_EPOCH;

    fn parse(uri: &'static str) -> Result<StatsQueryParams, StatusCode> {
        Query::try_from_uri(&Uri::from_static(uri))
            .map(|Query(params)| params)
            .map_err(|rejection| rejection.status())
    }

    #[test]
    fn range_without_from_starts_24_hours_before_to() {
        let from = NOW - SignedDuration::from_hours(24);

        assert_eq!(
            Ok(Some((from, NOW))),
            StatsQueryParams {
                from: None,
                to: Some(NOW)
            }
            .range(NOW)
        );
    }

    #[test]
    fn range_rejects_to_without_24_earlier_hours() {
        assert_eq!(
            Err(InvalidRange::ToTooEarly),
            StatsQueryParams {
                from: None,
                to: Some(Timestamp::MIN)
            }
            .range(NOW)
        );
    }

    #[test]
    fn range_rejects_from_after_to() {
        assert_eq!(
            Err(InvalidRange::Reversed),
            StatsQueryParams {
                from: Some(NOW),
                to: Some(Timestamp::MIN)
            }
            .range(NOW)
        );
    }

    #[test]
    fn query_accepts_rfc3339_timestamps() {
        let params =
            parse("/stats?from=1970-01-01T00%3A00%3A00Z&to=1970-01-01T00%3A00%3A00.123456789Z")
                .unwrap();

        assert_eq!(Some(NOW), params.from);
        assert_eq!(
            Some(NOW + SignedDuration::from_nanos(123_456_789)),
            params.to
        );
    }

    #[test]
    fn query_rejects_invalid_timestamps() {
        for uri in ["/stats?from=x", "/stats?to=x", "/stats?from="] {
            assert_eq!(Some(StatusCode::BAD_REQUEST), parse(uri).err());
        }
    }
}
