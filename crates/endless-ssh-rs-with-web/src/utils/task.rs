use tokio::task::{Builder, JoinHandle};

#[track_caller]
pub(crate) fn spawn_with_name<Fut>(name: &str, future: Fut) -> JoinHandle<Fut::Output>
where
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let builder: Builder<'_> = Builder::new();

    let builder = builder.name(name);

    // `Builder::spawn` contains the same code as `tokio::spawn` and no `?`, but `Builder::spawn` returns `io::Result<JoinHandle>` and not `JoinHandle`

    // builder: https://github.com/tokio-rs/tokio/blob/56870433289f6906716c9d9b2a28da5c9e76352e/tokio/src/task/builder.rs#L87-L98
    // direct spawn: https://github.com/tokio-rs/tokio/blob/56870433289f6906716c9d9b2a28da5c9e76352e/tokio/src/task/spawn.rs#L166-L177

    // thus the `expect`. `Builder` is an unstable tokio API, so its signature can change in a later release
    builder
        .spawn(future)
        .expect("Launching task should not fail")
}
