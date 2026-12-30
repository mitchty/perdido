use std::time::Duration;

use thiserror::Error;

/// Everything that can fail one VM's trip through its lifecycle.
#[derive(Debug, Error)]
pub enum VmError {
    #[error("kubernetes api call failed: {0}")]
    Kube(#[from] kube::Error),

    #[error("reading the console log failed: {0}")]
    Console(#[from] std::io::Error),

    #[error("vm manifest is not a valid kubernetes object: {0}")]
    Manifest(#[from] serde_json::Error),

    #[error("timed out after {after:?} waiting for {what}")]
    Timeout { what: &'static str, after: Duration },

    #[error("vm instance entered the Failed phase ({0})")]
    VmiFailed(String),

    #[error("the vm has no running instance")]
    NoInstance,

    #[error("live migration failed: {0}")]
    MigrationFailed(String),

    #[error("snapshot failed: {0}")]
    SnapshotFailed(String),
}

/// Bound `work` to `after`, naming `what` in the error when it runs long.
///
/// # Errors
/// Whatever `work` fails with, or [`VmError::Timeout`] if it doesn't finish.
pub async fn within<T>(
    what: &'static str,
    after: Duration,
    work: impl Future<Output = Result<T, VmError>>,
) -> Result<T, VmError> {
    tokio::time::timeout(after, work)
        .await
        .map_err(|_| VmError::Timeout { what, after })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn within_reports_what_timed_out() {
        let slow = within("a thing", Duration::from_secs(5), async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        })
        .await;

        assert!(matches!(
            slow,
            Err(VmError::Timeout { what: "a thing", after }) if after == Duration::from_secs(5)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn within_passes_results_through() {
        let fast = within("a thing", Duration::from_secs(5), async { Ok(7) }).await;
        assert!(matches!(fast, Ok(7)));
    }
}
