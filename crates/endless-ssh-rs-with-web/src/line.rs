use ::rand::distr::uniform::{SampleRange, SampleUniform};
use rand::RngExt as _;
use rand::rngs::ThreadRng;

#[expect(clippy::inline_modules, reason = "Abstraction for mocking")]
#[cfg_attr(test, expect(clippy::disallowed_types, reason = "Macro"))]
mod get_random {
    use ::rand::distr::uniform::{SampleRange, SampleUniform};

    #[cfg_attr(test, mockall::automock)]
    pub(super) trait GetRandom {
        fn gen_range<T, R>(&mut self, range: R) -> T
        where
            T: SampleUniform + 'static,
            R: SampleRange<T> + 'static;
    }
}

use get_random::GetRandom;

struct GenRange<R> {
    rng: R,
}

impl GetRandom for GenRange<ThreadRng> {
    fn gen_range<T, R>(&mut self, range: R) -> T
    where
        T: SampleUniform + 'static,
        R: SampleRange<T> + 'static,
    {
        self.rng.random_range(range)
    }
}

pub(crate) fn randline(max_length: usize) -> Box<[u8]> {
    randline_from(GenRange { rng: ::rand::rng() }, max_length)
}

fn randline_from(mut rng: impl GetRandom, max_length: usize) -> Box<[u8]> {
    // original did 3 + rand(s) % (maxlen - 2)
    // so if rand(s) was 47, maxlen 50, the outcome is 3 + (47 % 48)
    // we have a length of 50
    // with a range we don't need to do - 2
    // at least one printable byte before the CRLF
    let length = rng.gen_range(3..=max_length);

    let mut buffer = Box::<[u8]>::new_uninit_slice(length);

    let (line, crlf) = buffer.split_at_mut(length - 2);

    for c in line {
        // ASCII 32 .. (including) ASCII 126
        c.write(rng.gen_range(32..=126));
    }

    crlf.write_copy_of_slice(b"\r\n");

    // SAFETY: `line` and `crlf` are the full buffer, and both are initialized
    let mut buffer = unsafe { buffer.assume_init() };

    // ensure start doesn't begin with "SSH-"
    if buffer.starts_with(b"SSH-") {
        buffer[0] = b'X';
    }

    buffer
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use mockall::predicate;
    use pretty_assertions::assert_eq;

    use crate::line::get_random::MockGetRandom;
    use crate::line::randline_from;

    const MAX_LENGTH: usize = 50;

    fn mock_rng(bytes: &'static [u8]) -> MockGetRandom {
        let mut rng = MockGetRandom::new();

        rng.expect_gen_range::<usize, RangeInclusive<usize>>()
            .with(predicate::eq(3..=MAX_LENGTH))
            .times(1)
            .return_const(bytes.len() + b"\r\n".len());

        let mut random_bytes = bytes.iter().copied();

        rng.expect_gen_range::<u8, RangeInclusive<u8>>()
            .with(predicate::eq(b' '..=b'~'))
            .times(bytes.len())
            .returning(move |_| random_bytes.next().expect("`times` limits the calls"));

        rng
    }

    #[test]
    fn randline_from_ends_with_crlf() {
        assert_eq!(randline_from(mock_rng(b"a"), MAX_LENGTH).as_ref(), b"a\r\n");
        assert_eq!(
            randline_from(mock_rng(b"abcdef"), MAX_LENGTH).as_ref(),
            b"abcdef\r\n"
        );
    }

    #[test]
    fn randline_from_fills_line_of_maximum_length() {
        const BYTES: [u8; MAX_LENGTH - 2] = [b'a'; MAX_LENGTH - 2];

        let line = randline_from(mock_rng(&BYTES), MAX_LENGTH);

        assert_eq!(line.as_ref(), [BYTES.as_slice(), b"\r\n"].concat());
    }

    #[test]
    fn randline_from_replaces_ssh_prefix() {
        assert_eq!(
            randline_from(mock_rng(b"SSH-"), MAX_LENGTH).as_ref(),
            b"XSH-\r\n"
        );
        assert_eq!(
            randline_from(mock_rng(b"SSH-2.0"), MAX_LENGTH).as_ref(),
            b"XSH-2.0\r\n"
        );
    }

    #[test]
    fn randline_from_keeps_ssh_without_dash() {
        assert_eq!(
            randline_from(mock_rng(b"SSH"), MAX_LENGTH).as_ref(),
            b"SSH\r\n"
        );
    }
}
