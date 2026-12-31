mod conversions;
pub(crate) mod types;

use std::cmp::Ordering;
use std::net::IpAddr;

use color_eyre::eyre::{self, Context as _};
use futures::TryStreamExt as _;
use jiff::SignedDuration;
use jiff_sqlx::ToSqlx as _;
use serde::Serialize;
use sqlx::migrate::MigrateError;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgRow};
use sqlx::{AssertSqlSafe, PgExecutor, PgPool, Row as _};
use tracing::{Level, event};

use crate::db::types::{AllTimeTotals, ConnectionRecord, DbDuration, DbIpAddr, DbPort};
use crate::geoip::{Coordinates, Country, GeoInfo};
use crate::utils::serde::{Elapsed, Timestamp};

pub(crate) async fn create_pool(options: PgConnectOptions) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(10)
        .connect_with(options)
        .await
}

pub(crate) async fn run_migrations(pool: &PgPool) -> Result<(), MigrateError> {
    sqlx::migrate!().run(pool).await
}

/// A completed connection.
struct NewConnection {
    connected_at: jiff::Timestamp,
    disconnected_at: jiff::Timestamp,
    time_spent: SignedDuration,
    bytes_sent: i64,
    ip_address: IpAddr,
    port: u16,
    country_code: Option<String>,
    country_name: Option<String>,
    city: Option<String>,
    latitude: Option<f64>,
    longitude: Option<f64>,
}

#[expect(clippy::too_many_arguments, reason = "One argument per column")]
pub(crate) async fn insert_connection(
    pool: &PgPool,
    ip_address: IpAddr,
    port: u16,
    connected_at: jiff::Timestamp,
    disconnected_at: jiff::Timestamp,
    time_spent: SignedDuration,
    bytes_sent: usize,
    geo: Option<&GeoInfo>,
) -> Result<i64, eyre::Report> {
    let bytes_sent = i64::try_from(bytes_sent)
        .inspect_err(|_| {
            event!(
                Level::TRACE,
                %ip_address,
                bytes_sent,
                "Sent more bytes than what we can represent as `i64`, capping to `i64::MAX`"
            );
        })
        .unwrap_or(i64::MAX);

    let country = geo.and_then(|geo| geo.country.as_ref());
    let coordinates = geo.and_then(|geo| geo.coordinates);

    let row = NewConnection {
        connected_at,
        disconnected_at,
        time_spent,
        bytes_sent,
        ip_address,
        port,
        country_code: country.map(|country| country.code.clone()),
        country_name: country.map(|country| country.name.clone()),
        city: geo.and_then(|geo| geo.city.clone()),
        latitude: coordinates.map(|coordinates| coordinates.latitude),
        longitude: coordinates.map(|coordinates| coordinates.longitude),
    };

    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin the transaction")?;

    let id = insert_feed_row(&mut *tx, &row)
        .await
        .wrap_err("Failed to insert into `connections`")?;

    insert_log_row(&mut *tx, &row)
        .await
        .wrap_err("Failed to insert into `connection_log`")?;

    add_to_totals(&mut *tx, &row)
        .await
        .wrap_err("Failed to update `totals`")?;

    tx.commit()
        .await
        .wrap_err("Failed to commit the transaction")?;

    Ok(id)
}

async fn insert_feed_row(
    executor: impl PgExecutor<'_>,
    row: &NewConnection,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
        INSERT INTO connections (
            connected_at
            , disconnected_at
            , time_spent
            , bytes_sent
            , ip_address
            , port
            , country_code
            , country_name
            , city
            , latitude
            , longitude
        ) VALUES (
            $1
            , $2
            , $3
            , $4
            , $5
            , $6
            , $7
            , $8
            , $9
            , $10
            , $11
        ) RETURNING id
        "#,
        row.connected_at.to_sqlx() as _,
        row.disconnected_at.to_sqlx() as _,
        DbDuration(row.time_spent) as _,
        row.bytes_sent,
        DbIpAddr(row.ip_address) as _,
        i32::from(row.port),
        row.country_code.as_deref(),
        row.country_name.as_deref(),
        row.city.as_deref(),
        row.latitude,
        row.longitude
    )
    .fetch_one(executor)
    .await
}

async fn insert_log_row(
    executor: impl PgExecutor<'_>,
    row: &NewConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
        INSERT INTO connection_log (
            connected_at
            , disconnected_at
            , time_spent
            , bytes_sent
            , ip_address
            , port
            , country_code
            , country_name
            , city
            , latitude
            , longitude
        ) VALUES (
            $1
            , $2
            , $3
            , $4
            , $5
            , $6
            , $7
            , $8
            , $9
            , $10
            , $11
        )
        "#,
        row.connected_at.to_sqlx() as _,
        row.disconnected_at.to_sqlx() as _,
        DbDuration(row.time_spent) as _,
        row.bytes_sent,
        DbIpAddr(row.ip_address) as _,
        i32::from(row.port),
        row.country_code.as_deref(),
        row.country_name.as_deref(),
        row.city.as_deref(),
        row.latitude,
        row.longitude
    )
    .execute(executor)
    .await?;

    Ok(())
}

async fn add_to_totals(
    executor: impl PgExecutor<'_>,
    row: &NewConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
        UPDATE totals
        SET
            total_connections = total_connections + 1
            , total_bytes_sent = total_bytes_sent + $1
            , total_time_spent = total_time_spent + $2
        WHERE id = 1
        "#,
        row.bytes_sent,
        DbDuration(row.time_spent) as _,
    )
    .execute(executor)
    .await?;

    Ok(())
}

/// Return up to `limit` of the most recent connection records, ordered by ascending id.
pub(crate) async fn get_recent_connections<'e, E>(
    executor: E,
    limit: u16,
) -> Result<Vec<ConnectionRecord>, sqlx::Error>
where
    E: PgExecutor<'e>,
{
    let mut rows = sqlx::query!(
        r#"
        SELECT
            id
            , ip_address as "ip_address: DbIpAddr"
            , port as "port: DbPort"
            , connected_at as "connected_at: jiff_sqlx::Timestamp"
            , disconnected_at as "disconnected_at: jiff_sqlx::Timestamp"
            , time_spent as "time_spent: DbDuration"
            , bytes_sent
            , country_code
            , country_name
            , city
            , latitude
            , longitude
        FROM (
            SELECT
                id
                , ip_address
                , port
                , connected_at
                , disconnected_at
                , time_spent
                , bytes_sent
                , country_code
                , country_name
                , city
                , latitude
                , longitude
            FROM
                connections
            ORDER BY
                id DESC
            LIMIT $1
        ) AS subquery
        ORDER BY
            id ASC
        "#,
        i64::from(limit)
    )
    .fetch(executor);

    let mut records = Vec::with_capacity(usize::from(limit));

    while let Some(row) = rows.try_next().await? {
        records.push(ConnectionRecord {
            id: row.id,
            ip_address: row.ip_address,
            port: row.port,
            connected_at: row.connected_at.to_jiff(),
            disconnected_at: row.disconnected_at.to_jiff(),
            time_spent: row.time_spent,
            bytes_sent: row.bytes_sent,
            country: row.country_code.map(|code| Country {
                name: row.country_name.unwrap_or_else(|| code.clone()),
                code,
            }),
            city: row.city,
            coordinates: row
                .latitude
                .zip(row.longitude)
                .map(|(latitude, longitude)| Coordinates {
                    latitude,
                    longitude,
                }),
        });
    }

    Ok(records)
}

pub(crate) async fn get_totals<'e, E>(executor: E) -> Result<AllTimeTotals, sqlx::Error>
where
    E: PgExecutor<'e>,
{
    // one statement means one snapshot, making the max id exactly the newest row these totals cover
    let row = sqlx::query_as!(
        AllTimeTotals,
        r#"
        SELECT
            total_connections AS "total_connections!: i64"
            , total_bytes_sent AS "total_bytes_sent!: i64"
            , total_time_spent AS "total_time_spent!: DbDuration"
            , (
                SELECT
                    COALESCE(MAX(id), 0)
                FROM
                    connections
            ) AS "last_counted_id!: i64"
        FROM totals
        WHERE id = 1
        "#
    )
    .fetch_one(executor)
    .await?;

    Ok(row)
}

/// Aggregated stats returned by the `/api/stats` endpoint.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub(crate) struct StatsRow {
    pub bucket: Timestamp,
    pub country: Option<Country>,
    pub connects: i64,
    pub time_spent: Elapsed,
    pub bytes_sent: i64,
}

impl TryFrom<PgRow> for StatsRow {
    type Error = sqlx::Error;

    fn try_from(row: PgRow) -> Result<Self, Self::Error> {
        let code: Option<String> = row.try_get("country_code")?;
        let name: Option<String> = row.try_get("country_name")?;

        Ok(Self {
            bucket: Timestamp(row.try_get::<jiff_sqlx::Timestamp, _>("bucket")?.to_jiff()),
            country: code.map(|code| Country {
                name: name.unwrap_or_else(|| code.clone()),
                code,
            }),
            connects: row.try_get("connects")?,
            time_spent: Elapsed(row.try_get::<DbDuration, _>("time_spent")?.into()),
            bytes_sent: row.try_get("bytes_sent")?,
        })
    }
}

struct Tier {
    table: &'static str,
    bucket_seconds: u32,
    /// Widest span this tier resolves. `None` means any.
    max_span: Option<SignedDuration>,
    /// `None` means kept forever.
    retention: Option<SignedDuration>,
}

impl Tier {
    /// The finest tier for which `covers` holds. The coarsest tier covers everything.
    fn finest(covers: impl Fn(&Tier) -> bool) -> &'static Tier {
        TIERS.iter().rfold(&TIERS[TIERS.len() - 1], |picked, tier| {
            if covers(tier) { tier } else { picked }
        })
    }

    /// The finest tier that still has data at `from` and permits the span.
    fn for_range(
        (from, to): (jiff::Timestamp, jiff::Timestamp),
        now: jiff::Timestamp,
    ) -> &'static Tier {
        let span = to - from;
        let age = now - from;

        // a long span uses wider buckets, so the query returns fewer rows
        let by_span = Tier::finest(|tier| tier.max_span.is_none_or(|max_span| span <= max_span));

        let by_retention =
            Tier::finest(|tier| tier.retention.is_none_or(|retention| age <= retention));

        by_span.max(by_retention)
    }
}

impl PartialEq for Tier {
    fn eq(&self, other: &Self) -> bool {
        self.bucket_seconds == other.bucket_seconds
    }
}

impl Eq for Tier {}

impl PartialOrd for Tier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Tier {
    fn cmp(&self, other: &Self) -> Ordering {
        self.bucket_seconds.cmp(&other.bucket_seconds)
    }
}

const TIERS: [Tier; 4] = [
    Tier {
        table: "connections_1min",
        bucket_seconds: 60,
        max_span: Some(SignedDuration::from_hours(24)),
        retention: Some(SignedDuration::from_hours(48)),
    },
    Tier {
        table: "connections_5min",
        bucket_seconds: 300,
        // a 7 day range is already older than the 7 day retention when the request arrives
        max_span: Some(SignedDuration::from_hours(5 * 24)),
        retention: Some(SignedDuration::from_hours(7 * 24)),
    },
    Tier {
        table: "connections_1h",
        bucket_seconds: 3600,
        max_span: Some(SignedDuration::from_hours(30 * 24)),
        retention: Some(SignedDuration::from_hours(40 * 24)),
    },
    Tier {
        table: "connections_1day",
        bucket_seconds: 86400,
        max_span: None,
        retention: None,
    },
];

/// Stats rows plus the bucket width they were aggregated at.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub(crate) struct StatsResponse {
    pub bucket_seconds: u32,
    pub rows: Vec<StatsRow>,
}

/// Return rows for [from, to).
async fn get_stats_ranged(
    pool: &PgPool,
    (from, to): (jiff::Timestamp, jiff::Timestamp),
) -> Result<StatsResponse, sqlx::Error> {
    let tier = Tier::for_range((from, to), jiff::Timestamp::now());

    let sql = format!(
        "
        SELECT
            bucket
            , country_code
            , country_name
            , connects
            , time_spent
            , bytes_sent
        FROM
            {}
        WHERE
            bucket >= $1
            AND bucket < $2
        ORDER BY
            bucket
        ",
        tier.table
    );

    // the injected name comes from `TIERS`, a closed set
    let safe_sql = AssertSqlSafe(sql);

    let rows = sqlx::query(safe_sql)
        .bind(from.to_sqlx())
        .bind(to.to_sqlx())
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(StatsRow::try_from)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(StatsResponse {
        bucket_seconds: tier.bucket_seconds,
        rows,
    })
}

/// Return every `connections_1day` row.
async fn get_stats_all(pool: &PgPool) -> Result<StatsResponse, sqlx::Error> {
    // the 1day tier grows forever, so past two years of history the open-ended query serves weeks to keep the row count bounded
    let oldest: Option<jiff_sqlx::Timestamp> =
        sqlx::query_scalar("SELECT MIN(bucket) FROM connections_1day")
            .fetch_one(pool)
            .await?;

    let serve_weekly = oldest.is_some_and(|oldest| {
        jiff::Timestamp::now() - oldest.to_jiff() > SignedDuration::from_hours(2 * 365 * 24)
    });

    if serve_weekly {
        let rows = sqlx::query(
            "
        SELECT
            time_bucket ('7 days', bucket) AS bucket
            , country_code
            , country_name
            , sum(connects)::bigint AS connects
            , sum(time_spent) AS time_spent
            , sum(bytes_sent)::bigint AS bytes_sent
        FROM
            connections_1day
        GROUP BY
            time_bucket ('7 days', bucket)
            , country_code
            , country_name
        ORDER BY
            bucket
        ",
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(StatsRow::try_from)
        .collect::<Result<Vec<_>, _>>()?;

        return Ok(StatsResponse {
            bucket_seconds: 7 * 86400,
            rows,
        });
    }

    let rows = sqlx::query(
        "
        SELECT
            bucket
            , country_code
            , country_name
            , connects
            , time_spent
            , bytes_sent
        FROM
            connections_1day
        ORDER BY
            bucket
        ",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(StatsRow::try_from)
    .collect::<Result<Vec<_>, _>>()?;

    let tier = TIERS.last().expect("`TIERS` is non-empty");

    Ok(StatsResponse {
        bucket_seconds: tier.bucket_seconds,
        rows,
    })
}

/// Aggregated rows for [from, to), or the whole 1day tier when no range is given.
pub(crate) async fn get_stats(
    pool: &PgPool,
    from_to: Option<(jiff::Timestamp, jiff::Timestamp)>,
) -> Result<StatsResponse, sqlx::Error> {
    match from_to {
        Some(from_to) => get_stats_ranged(pool, from_to).await,
        None => get_stats_all(pool).await,
    }
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};
    use pretty_assertions::assert_eq;

    use super::Tier;

    #[test]
    fn tier_for_old_short_range_still_has_data() {
        let now = Timestamp::UNIX_EPOCH;
        let from = now - SignedDuration::from_hours(3 * 24);
        let to = from + SignedDuration::from_hours(1);

        // the span permits `connections_1min`, but its retention is 48 hours
        assert_eq!("connections_5min", Tier::for_range((from, to), now).table);
    }
}
