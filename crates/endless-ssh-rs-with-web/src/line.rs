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

pub(crate) fn randline(max_length: usize) -> Vec<u8> {
    randline_from(GenRange { rng: ::rand::rng() }, max_length)
}

fn randline_from(mut rng: impl GetRandom, max_length: usize) -> Vec<u8> {
    // original did 3 + rand(s) % (maxlen - 2)
    // so if rand(s) was 47, maxlen 50, the outcome is 3 + (47 % 48)
    // we have a length of 50
    // with a range we don't need to do - 2
    // at least one printable byte before the CRLF
    let length = rng.gen_range(3..=max_length);

    let mut buffer = vec![0_u8; length];

    for c in buffer.iter_mut().take(length - 2) {
        // ASCII 32 .. (including) ASCII 126
        *c = rng.gen_range(32..=126);
    }

    buffer
        .get_mut(length - 2..length)
        .expect("minimum length is 3")
        .copy_from_slice(&[13_u8, 10]);

    // ensure start doesn't begin with "SSH-"
    if buffer.starts_with(b"SSH-") {
        buffer[0] = b'X';
    }

    buffer
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use pretty_assertions::assert_eq;

    use crate::line::get_random::MockGetRandom;
    use crate::line::randline_from;

    #[test]
    fn randline() {
        let mut mock_rng = MockGetRandom::new();

        // set random length to requested maximum length
        mock_rng
            .expect_gen_range::<usize, RangeInclusive<usize>>()
            .returning(|x| *x.end());

        // every byte will be 97, or 'a'
        mock_rng
            .expect_gen_range::<u8, RangeInclusive<u8>>()
            .return_const(b'a');

        let max_length = 50;
        let randline = randline_from(mock_rng, max_length);

        assert_eq!(randline.len(), max_length);

        assert_eq!(randline[..(max_length - 2)], vec![b'a'; max_length - 2]);
    }

    #[test]
    fn randline_carriage_return_line_feed() {
        let mut context = MockGetRandom::new();

        // set random length to requested maximum length
        context
            .expect_gen_range::<usize, RangeInclusive<usize>>()
            .returning(|x| *x.end());

        context
            .expect_gen_range::<u8, RangeInclusive<u8>>()
            .return_const(b'a');

        let max_length = 50;
        let randline = randline_from(context, max_length);

        assert_eq!(randline.len(), max_length);

        assert_eq!(randline[(max_length - 2)..], [b'\r', b'\n']);
    }

    #[test]
    fn randline_no_ssh_prefix() {
        let mut context = MockGetRandom::new();

        // set random length to requested maximum length
        context
            .expect_gen_range::<usize, RangeInclusive<usize>>()
            .returning(|x| *x.end());

        let fake_randoms = *b"SSH-";

        context
            .expect_gen_range::<u8, RangeInclusive<u8>>()
            .times(1)
            .return_const(fake_randoms[0]);
        context
            .expect_gen_range::<u8, RangeInclusive<u8>>()
            .times(1)
            .return_const(fake_randoms[1]);
        context
            .expect_gen_range::<u8, RangeInclusive<u8>>()
            .times(1)
            .return_const(fake_randoms[2]);
        context
            .expect_gen_range::<u8, RangeInclusive<u8>>()
            .times(1)
            .return_const(fake_randoms[3]);

        let max_length = 6;
        let randline = randline_from(context, max_length);

        assert_eq!(randline.len(), max_length);

        let xsh = *b"XSH-";
        assert_eq!(randline[..xsh.len()], xsh);
    }
}
