//! Tauri-independent harness core. Module owners are marked in each file header.

pub mod db;
pub mod events;
pub mod migrate;

// CoreBots
pub mod agent;
pub mod bots;
pub mod compaction;
pub mod memory;
pub mod prefix;
pub mod routines;
pub mod tasks;
pub mod thread;
pub mod tools;

// CoreIssues
pub mod github;
pub mod issues;
pub mod projects;
pub mod scheduler;
pub mod worker;

// Forget
pub mod forget;

// StatsNotify
pub mod notify;
pub mod stats;

use std::path::PathBuf;
use std::sync::Arc;

use router::{Catalog, Llm};
use tokio::sync::broadcast;

pub use db::Db;
pub use events::{CoreEvent, Notification, NotificationKind};

pub struct Core {
    pub db: Db,
    pub llm: Arc<dyn Llm>,
    pub catalog: Arc<Catalog>,
    pub events: broadcast::Sender<CoreEvent>,
    /// Worktrees, large tool outputs, etc. live under here.
    pub data_dir: PathBuf,
}

impl Core {
    pub fn open(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        migrate::migrate_db_file(&data_dir)?;
        let db = Db::open(&data_dir.join(migrate::DB))?;
        Ok(Self::with_db(db, data_dir, llm, catalog))
    }

    /// In-memory DB, for tests.
    pub fn open_in_memory(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
    ) -> anyhow::Result<Arc<Self>> {
        Ok(Self::with_db(Db::open_in_memory()?, data_dir, llm, catalog))
    }

    fn with_db(db: Db, data_dir: PathBuf, llm: Arc<dyn Llm>, catalog: Arc<Catalog>) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        Arc::new(Self {
            db,
            llm,
            catalog,
            events,
            data_dir,
        })
    }

    pub fn emit(&self, event: CoreEvent) {
        let _ = self.events.send(event);
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
