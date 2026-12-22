use ::rand::distr::uniform::{SampleRange, SampleUniform};
use rand::RngExt as _;
use rand::rngs::ThreadRng;

#[expect(clippy::inline_modules, reason = "Abstraction for mocking")]
#[cfg_attr(test, expect(clippy::disallowed_types, reason = "Macro"))]
mod get_random {
    use ::rand::distr::uniform::{SampleRange, SampleUniform};

    #[cfg_attr(test, mockall::automock)]
    pub(crate) trait GetRandom {
        fn gen_range<T, R>(&mut self, range: R) -> T
        where
            T: SampleUniform + 'static,
            R: SampleRange<T> + 'static;
    }
}

pub(crate) use get_random::GetRandom;
#[cfg(test)]
pub(crate) use get_random::MockGetRandom;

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

pub(crate) fn thread_rng() -> impl GetRandom {
    GenRange { rng: ::rand::rng() }
}
