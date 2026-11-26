//! Tauri-independent harness core. Module owners are marked in each file header.

pub mod db;
pub mod events;
pub mod relocate;

// CoreBots
pub mod agent;
pub mod bot_icon;
pub mod bots;
pub mod compaction;
pub mod consolidate;
pub mod forms;
pub mod invalidate;
pub mod limits;
pub mod memory;
pub mod persona;
pub mod prefix;
pub mod reports;
pub mod roles;
pub mod routines;
pub mod scope;
pub mod slots;
pub mod tasks;
pub mod thread;
pub mod tools;
pub mod unread;
pub mod web;

// CoreProjects
pub mod build_env;
pub mod project_backfill;
pub mod projects;
pub mod worktree;

// Discord
pub mod discord;

// Forget
pub mod forget;

// Skills
pub mod skills;
pub mod skills_curate;
pub mod skills_review;
pub mod slash;

// StatsNotify
pub mod calendar;
pub mod i18n;
pub mod notify;
pub mod stats;
pub mod target_size;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use router::{AuthStore, Catalog, Llm};

pub use db::Db;
pub use events::{CoreEvent, Notification, NotificationKind};

pub struct Core {
    pub db: Db,
    pub llm: Arc<dyn Llm>,
    pub catalog: Arc<Catalog>,
    /// Credentials for web search/fetch services and hosted-search models.
    pub auth: Arc<AuthStore>,
    /// Core -> UI events (`events.rs`): none is dropped except stream deltas of a subscriber far behind.
    pub events: events::Bus,
    /// The database, bot workspaces, large tool outputs, etc. live under here.
    pub data_dir: PathBuf,
    /// `~` in the external skill directories (`$HOME`). None in tests, so they never read the real home.
    pub home: Option<PathBuf>,
    /// Which bot conversation is on screen (`unread.rs`).
    pub(crate) screen: Mutex<unread::Screen>,
    /// One skill review runs at a time (`skills_review.rs`, design-skills 6.5).
    pub(crate) skill_review: Arc<tokio::sync::Semaphore>,
}

impl Core {
    pub fn open(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        auth: Arc<AuthStore>,
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        // Worktrees of the removed issue workers (M3). Task worktrees live under `worktree_root`.
        let _ = std::fs::remove_dir_all(data_dir.join("worktrees"));
        let db = Db::open(&data_dir.join("harness.db"))?;
        let mut core = Self::with_db(db, data_dir, llm, catalog, auth);
        Arc::get_mut(&mut core).expect("fresh Core").home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        // The global skills directory exists from the start (the user drops skills there), and the table is
        // brought in line with whatever is on disk.
        skills::init(&core);
        tools::init_x_search(&web::WebEnv::new(&core, None));
        Ok(core)
    }

    /// In-memory DB and credential store, for tests.
    pub fn open_in_memory(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
    ) -> anyhow::Result<Arc<Self>> {
        let auth = Arc::new(AuthStore::in_memory());
        Ok(Self::with_db(
            Db::open_in_memory()?,
            data_dir,
            llm,
            catalog,
            auth,
        ))
    }

    fn with_db(
        db: Db,
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        auth: Arc<AuthStore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            llm,
            catalog,
            auth,
            events: events::Bus::default(),
            data_dir,
            home: None,
            screen: Mutex::default(),
            skill_review: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    pub fn emit(&self, event: CoreEvent) {
        self.events.send(event);
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
