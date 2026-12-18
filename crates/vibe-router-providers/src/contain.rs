//! Panic containment for background tasks.
//!
//! The serve loops (catalog sync, discovery, config hot-reload,
//! health maintenance, measured stats, portable snapshot) run as
//! spawned tasks with dropped handles: nothing supervises them, so
//! a panic unwinding one stops that maintenance silently for the
//! life of the process while the server keeps answering requests.
//! [`contain_panic`] converts a panic in one loop iteration into
//! the `Err` the loop already logs, so the next tick retries.
//!
//! `AssertUnwindSafe` is justified the same way the catalog sync
//! originally justified it: the loops hold no in-flight flag to
//! wedge, RAII guards still drop during unwinding (publishing
//! whatever state was already mutated), parking_lot locks do not
//! poison, and the next iteration reconciles from shared state as
//! usual. Shared state stays internally consistent, only possibly
//! one iteration behind. This relies on the workspace not setting
//! `panic = "abort"` — with abort there is nothing to catch.

/// Run `fut`, converting a panic into an `Err` naming `label` and
/// the panic payload, logged at error level. Ordinary output
/// passes through untouched.
pub async fn contain_panic<F>(label: &str, fut: F) -> Result<F::Output, String>
where
    F: std::future::Future,
{
    match CatchUnwindFuture::new(fut).await {
        Ok(output) => Ok(output),
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic payload".to_string());
            tracing::error!(
                task = label,
                panic = %detail,
                "{label} panicked; contained so the background loop retries on its next tick"
            );
            Err(format!("{label} panicked ({detail})"))
        }
    }
}

/// Hand-rolled `catch_unwind` for one future (the futures-util
/// equivalent needs its `std` feature, which this workspace does
/// not enable): a panic while polling is caught and returned as
/// the payload instead of unwinding the caller.
struct CatchUnwindFuture<F> {
    fut: std::pin::Pin<Box<F>>,
}

impl<F> CatchUnwindFuture<F> {
    fn new(fut: F) -> Self {
        Self { fut: Box::pin(fut) }
    }
}

impl<F: std::future::Future> std::future::Future for CatchUnwindFuture<F> {
    type Output = Result<F::Output, Box<dyn std::any::Any + Send>>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // AssertUnwindSafe: see the module docs — no in-flight
        // flag, guards drop during unwinding, parking_lot locks
        // do not poison, next iteration reconciles.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.fut.as_mut().poll(cx)))
        {
            Ok(std::task::Poll::Ready(output)) => std::task::Poll::Ready(Ok(output)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(payload) => std::task::Poll::Ready(Err(payload)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::contain_panic;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn contain_panic_converts_panic_to_err_and_stays_usable() {
        let err = contain_panic("demo loop", async {
            panic!("boom in iteration");
            #[allow(unreachable_code)]
            0usize
        })
        .await
        .expect_err("panic becomes an Err, not an unwind");
        assert!(err.contains("demo loop"), "{err}");
        assert!(err.contains("panicked"), "{err}");
        assert!(err.contains("boom in iteration"), "{err}");

        // The wrapper is still usable afterwards and ordinary
        // output passes through untouched.
        let ok = contain_panic("demo loop", async { 7usize })
            .await
            .expect("success passes through");
        assert_eq!(ok, 7);
    }

    #[tokio::test]
    async fn contained_loop_survives_an_injected_panic() {
        // The serve-loop shape: a spawned task with a dropped
        // handle iterating forever. A panic in one iteration must
        // not kill the task; later iterations still run.
        let successes = Arc::new(AtomicUsize::new(0));
        let counter = successes.clone();
        let handle = tokio::spawn(async move {
            for iteration in 0..3 {
                let counter = counter.clone();
                let _ = contain_panic("demo loop", async move {
                    if iteration == 0 {
                        panic!("injected first-iteration panic");
                    }
                    counter.fetch_add(1, Ordering::Relaxed);
                })
                .await;
            }
        });
        handle.await.expect("loop task survives the panic");
        assert_eq!(successes.load(Ordering::Relaxed), 2);
    }
}
