#![cfg(test)]

use std::ops::RangeInclusive;

use mockall::predicate;

use crate::cli;
use crate::config::Config;
use crate::random::MockGetRandom;

#[expect(unused, reason = "Library code")]
pub(crate) fn build_config() -> Config {
    let config = cli::parse_cli_from(["...", "--database-url", "postgres://localhost"]).unwrap();

    config
}

pub(crate) fn mock_rng<I>(bytes: I, max_length: usize) -> MockGetRandom
where
    I: IntoIterator<Item = u8, IntoIter: ExactSizeIterator + Send + 'static>,
{
    let mut rng = MockGetRandom::new();

    let mut random_bytes = bytes.into_iter();
    let count = random_bytes.len();

    rng.expect_gen_range::<usize, RangeInclusive<usize>>()
        .with(predicate::eq(3..=max_length))
        .times(1)
        .return_const(count + b"\r\n".len());

    rng.expect_gen_range::<u8, RangeInclusive<u8>>()
        .with(predicate::eq(b' '..=b'~'))
        .times(count)
        .returning(move |_| random_bytes.next().expect("`times` limits the calls"));

    rng
}
