//! Work that would hold up the window, run on a thread of its own.

use smudge::core::channel::channel;
use smudge::core::reactive::Owner;

/// Runs `work` on a thread called `name` and passes its answer to `done` on
/// the UI thread. `done` runs even when the view that asked is gone by then.
///
/// # Panics
///
/// Panics when the system starts no thread.
pub(crate) fn run<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    let Some(app) = Owner::app_root() else {
        return;
    };
    let mut done = Some(done);
    let answer = app.with(|| {
        channel(move |answer| {
            if let Some(done) = done.take() {
                done(answer);
            }
        })
    });
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let _ = answer.send(work());
        })
        .expect("the system starts a thread");
}
