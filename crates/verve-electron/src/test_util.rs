//! What the crate's own tests share.

/// Runs `body` on a thread of its own and fails the test if it is not done in `seconds`: a test
/// that holds a file or makes a junction must not be able to stop a whole run.
pub(crate) fn bounded<F: FnOnce() + Send + 'static>(seconds: u64, body: F) {
    let (done, wait) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
        wait.recv_timeout(std::time::Duration::from_secs(seconds))
    {
        panic!("the test did not finish in {seconds} s");
    }
    if let Err(panic) = worker.join() {
        std::panic::resume_unwind(panic);
    }
}
