use std::future::Future;

use crate::editor_policy::EditorPolicy;

tokio::task_local! {
  static DOWNLOADS_MAY_WAIT: bool;
}

/// Runs the future with whether its downloads may wait before trying again.
pub async fn with_download_waits<T>(may_wait: bool, future: impl Future<Output = T>) -> T {
  DOWNLOADS_MAY_WAIT.scope(may_wait, future).await
}

/// Whether a failed download may wait before trying again, which it never
/// does for an editor.
pub fn downloads_may_wait() -> bool {
  EditorPolicy::current().is_none() && DOWNLOADS_MAY_WAIT.try_with(|may_wait| *may_wait).unwrap_or(true)
}

#[cfg(test)]
mod test {
  use std::sync::Arc;

  use anyhow::Result;
  use kprint_async_runtime::async_trait;

  use super::*;
  use crate::editor_policy::EditorAuthorizer;
  use crate::editor_policy::EditorOperation;

  struct AllowEverything;

  #[async_trait(?Send)]
  impl EditorAuthorizer for AllowEverything {
    async fn authorize(&self, _operation: EditorOperation<'_>) -> Result<()> {
      Ok(())
    }
  }

  #[tokio::test]
  async fn downloads_wait_unless_an_editor_or_the_caller_cannot() {
    assert!(downloads_may_wait());
    assert!(with_download_waits(true, async { downloads_may_wait() }).await);
    assert!(!with_download_waits(false, async { downloads_may_wait() }).await);
    let editor = EditorPolicy::new(Arc::new(AllowEverything));
    assert!(!editor.scope(with_download_waits(true, async { downloads_may_wait() })).await);
  }
}
