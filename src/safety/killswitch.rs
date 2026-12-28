//! Emergency kill-switch (`sky-crash stop` sentinel file + `SIGINT`/`SIGUSR1` handlers).

use crate::actuation::ydotool::ActuationError;
use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub fn default_sentinel_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("skycrash.stop")
}

pub struct KillSwitch {
    triggered: AtomicBool,
    sentinel_path: PathBuf,
}

impl KillSwitch {
    pub fn new() -> Self {
        Self::with_sentinel_path(default_sentinel_path())
    }

    pub fn with_sentinel_path(sentinel_path: PathBuf) -> Self {
        Self {
            triggered: AtomicBool::new(false),
            sentinel_path,
        }
    }

    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::SeqCst);
    }

    pub fn is_triggered(&self) -> bool {
        if self.triggered.load(Ordering::SeqCst) {
            return true;
        }
        if self.sentinel_path.exists() {
            self.triggered.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    pub fn check(&self) -> Result<(), ActuationError> {
        if self.is_triggered() {
            Err(ActuationError::AbortedByUser)
        } else {
            Ok(())
        }
    }

    pub fn install_signal_handlers(self: &Arc<Self>) {
        let ks1 = Arc::clone(self);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            ks1.trigger();
        });
        #[cfg(unix)]
        {
            let ks2 = Arc::clone(self);
            tokio::spawn(async move {
                if let Ok(mut sig) =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                {
                    let _ = sig.recv().await;
                    ks2.trigger();
                }
            });
        }
    }

    pub fn trigger_stop_sentinel(path: Option<PathBuf>) -> Result<PathBuf> {
        let p = path.unwrap_or_else(default_sentinel_path);
        std::fs::write(&p, b"STOP\n")?;
        Ok(p)
    }

    pub fn clear_stop_sentinel(path: Option<PathBuf>) -> Result<()> {
        let p = path.unwrap_or_else(default_sentinel_path);
        if p.exists() {
            std::fs::remove_file(&p)?;
        }
        Ok(())
    }
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_triggers_and_clears() {
        let p = PathBuf::from(format!("/tmp/skycrash_test_{}.stop", uuid::Uuid::new_v4()));
        let ks = KillSwitch::with_sentinel_path(p.clone());
        assert!(!ks.is_triggered());
        KillSwitch::trigger_stop_sentinel(Some(p.clone())).unwrap();
        assert!(ks.is_triggered());
        assert!(ks.check().is_err());
        KillSwitch::clear_stop_sentinel(Some(p)).unwrap();
    }
}
