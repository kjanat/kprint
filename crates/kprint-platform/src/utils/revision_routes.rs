use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use anyhow::bail;
use parking_lot::Mutex;
use url::Url;

use crate::environment::DownloadRevision;

/// Revision selections shared by all resolutions in one download session.
#[derive(Clone, Default)]
pub struct RevisionRoutes(Arc<Mutex<HashMap<String, DownloadRevision>>>);

struct Selection {
  key: String,
  origin: Url,
  revision: DownloadRevision,
}

impl Selection {
  fn check(&self, key: &str, revision: &DownloadRevision) -> Result<()> {
    // Either parent could supply a child under overlapping ref names.
    let nested = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'));
    if self.key == key && &self.revision != revision {
      bail!("Conflicting revisions for {}", self.origin);
    }
    if nested(&self.key, key) || nested(key, &self.key) {
      bail!("Overlapping GitHub refs for {}", self.origin);
    }
    Ok(())
  }
}

tokio::task_local! {
  static PENDING: RefCell<Vec<(RevisionRoutes, Selection)>>;
}

impl RevisionRoutes {
  pub fn get(&self, key: &str) -> Option<DownloadRevision> {
    PENDING
      .try_with(|pending| {
        pending
          .borrow()
          .iter()
          .find(|(routes, entry)| Arc::ptr_eq(&self.0, &routes.0) && entry.key == key)
          .map(|(_, entry)| entry.revision.clone())
      })
      .ok()
      .flatten()
      .or_else(|| self.0.lock().get(key).cloned())
  }

  /// A redirect can select a revision before we know whether its target
  /// is usable. Stage the selection until the caller accepts the chain.
  pub fn select(&self, key: String, origin: &Url, revision: &DownloadRevision) -> Result<()> {
    let entry = Selection {
      key,
      origin: origin.clone(),
      revision: revision.clone(),
    };
    let mut routes = self.0.lock();
    for (key, pin) in routes.iter() {
      entry.check(key, pin)?;
    }
    if PENDING.try_with(|_| ()).is_ok() {
      return PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        for (session, other) in pending.iter() {
          if !Arc::ptr_eq(&self.0, &session.0) {
            bail!("Multiple download sessions in one redirect chain");
          }
          entry.check(&other.key, &other.revision)?;
        }
        pending.push((self.clone(), entry));
        Ok(())
      });
    }
    routes.insert(entry.key, entry.revision);
    Ok(())
  }

  pub(super) async fn scope<T>(future: impl Future<Output = T>) -> T {
    PENDING.scope(Default::default(), future).await
  }

  pub(super) fn checkpoint() -> usize {
    PENDING.with(|pending| pending.borrow().len())
  }

  pub(super) fn rollback(checkpoint: usize) {
    PENDING.with(|pending| pending.borrow_mut().truncate(checkpoint));
  }

  pub(super) fn commit() -> Result<()> {
    let pending = PENDING.with(|pending| pending.take());
    let Some((session, _)) = pending.first() else {
      return Ok(());
    };
    // Selections already agree with one another. A concurrent resolution
    // may have published a conflicting pin while we awaited a response.
    let mut routes = session.0.lock();
    for (_, entry) in &pending {
      for (key, pin) in routes.iter() {
        entry.check(key, pin)?;
      }
    }
    for (_, entry) in &pending {
      routes.insert(entry.key.clone(), entry.revision.clone());
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn conflicting_second_repository_does_not_publish_the_first() {
    let routes = RevisionRoutes::default();
    let pin = |digit: &str| DownloadRevision {
      name: "master".into(),
      commit: Some(digit.repeat(40)),
      github_only: false,
    };
    let first = Url::parse("https://raw.githubusercontent.com/org/first/master/config.json").unwrap();
    let second = Url::parse("https://raw.githubusercontent.com/org/second/master/config.json").unwrap();
    tokio::runtime::Builder::new_current_thread()
      .build()
      .unwrap()
      .block_on(RevisionRoutes::scope(async {
        routes.select("first:master".into(), &first, &pin("1")).unwrap();
        routes.select("second:master".into(), &second, &pin("2")).unwrap();
        RevisionRoutes::scope(async {
          routes.select("second:master".into(), &second, &pin("3")).unwrap();
          RevisionRoutes::commit().unwrap();
        })
        .await;
        assert!(RevisionRoutes::commit().is_err());
      }));
    assert_eq!(routes.get("first:master"), None);
    assert_eq!(routes.get("second:master"), Some(pin("3")));
  }
}
