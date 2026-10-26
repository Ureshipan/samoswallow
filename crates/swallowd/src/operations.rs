use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Shared by every request and background deploy. App locks cover the whole
/// deployment; configuration serializes short state/routing mutations globally.
#[derive(Clone, Default)]
pub struct Operations {
    apps: Arc<Mutex<HashMap<i64, Weak<AsyncMutex<()>>>>>,
    pub configuration: Arc<AsyncMutex<()>>,
}

impl Operations {
    pub async fn app(&self, id: i64) -> OwnedMutexGuard<()> {
        let lock = {
            let mut apps = self.apps.lock().unwrap();
            apps.retain(|_, lock| lock.strong_count() > 0);
            match apps.get(&id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(AsyncMutex::new(()));
                    apps.insert(id, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn same_app_serializes_but_other_apps_can_build() {
        let operations = Operations::default();
        let first = operations.app(1).await;
        let _other = operations.app(2).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), operations.app(1))
                .await
                .is_err()
        );
        drop(first);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), operations.app(1))
                .await
                .is_ok()
        );
    }
}
