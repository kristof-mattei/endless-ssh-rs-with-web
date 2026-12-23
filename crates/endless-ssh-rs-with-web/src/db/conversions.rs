use std::net::IpAddr;

use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use jiff::SignedDuration;
use sqlx::postgres::types::PgInterval;

/// Converts `IpAddr` to `IpNet` for the `PostgreSQL` `INET` type.
/// An `IpAddr` bind also gives an `INET` value. This conversion shows the prefix length in the code.
pub(super) fn to_inet(ip: IpAddr) -> IpNet {
    match ip {
        IpAddr::V4(v4) => IpNet::V4(Ipv4Net::new(v4, 32).expect("32 is a valid IPv4 prefix")),
        IpAddr::V6(v6) => IpNet::V6(Ipv6Net::new(v6, 128).expect("128 is a valid IPv6 prefix")),
    }
}

pub(super) fn to_interval(duration: SignedDuration) -> PgInterval {
    // let's talk about this conversion for a moment:
    // our duration is never negative (we should encode this into the type system though!)
    // now, let's talk about what it means for `as_micros()` to exceed `i64::MAX`:
    // that is 106_751_991 days, or 292_471 years.
    // What are the chances that someone is connected that long, considering we'd have at least one
    // * power outage
    // * internet outage
    // * thermonuclear war?
    // Anyway, I watched Terminator 2 at least 10 times, and played a lot of Fallout (not to mention I rewatched the show 3 times), so I'm prepared for all possibilities.
    // And in case I'm wrong, we'll cap the value at `i64::MAX`, which is good enough for now.
    let microseconds = duration.as_micros().try_into().unwrap_or(i64::MAX);

    PgInterval {
        months: 0,
        days: 0,
        microseconds,
    }
}

pub(super) fn to_duration(interval: PgInterval) -> SignedDuration {
    let total_days = (i64::from(interval.months) * 30) + i64::from(interval.days);

    SignedDuration::from_hours(total_days * 24) + SignedDuration::from_micros(interval.microseconds)
}
