//! Tauri-independent harness core. Module owners are marked in each file header.

pub mod db;
pub mod events;
pub mod relocate;

// CoreBots
pub mod agent;
pub mod bot_icon;
pub mod bots;
pub mod channel;
pub mod compaction;
pub mod consolidate;
pub mod embed;
pub mod forms;
pub mod invalidate;
pub mod judge;
pub mod limits;
pub mod mcp;
pub mod mcp_config;
pub mod memory;
pub mod persona;
pub mod prefix;
pub mod recall;
pub mod report_images;
pub mod reports;
pub mod roles;
pub mod routines;
pub mod sandbox;
pub mod scope;
pub mod slots;
pub mod tasks;
pub mod thread;
pub mod tools;
pub mod unread;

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
pub mod heatmap;
pub mod i18n;
pub mod notify;
pub mod stats;
pub mod target_size;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ioti_router::{AuthStore, Catalog, Llm};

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
    /// The tools a turn may have (`tools::ToolRegistry`): the base and app tools from the start; a host adds its own.
    pub tools: tools::ToolRegistry,
    /// Which bot conversation is on screen (`unread.rs`).
    pub(crate) screen: Mutex<unread::Screen>,
    /// One skill review runs at a time (`skills_review.rs`, design-skills 6.5).
    pub(crate) skill_review: Arc<tokio::sync::Semaphore>,
    /// The tokio runtime the background work runs on. Always present, handed in when the Core is built (see `Core::spawn`).
    rt: tokio::runtime::Handle,
    /// Sees Discord messages before the conversation does (`discord::DiscordHook`). None in the app.
    pub(crate) discord_hook: std::sync::OnceLock<Arc<dyn discord::DiscordHook>>,
}

impl Core {
    pub fn open(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        auth: Arc<AuthStore>,
        rt: tokio::runtime::Handle,
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        // Worktrees of the removed issue workers (M3). Task worktrees live under `worktree_root`.
        let _ = std::fs::remove_dir_all(data_dir.join("worktrees"));
        let db = Db::open(&data_dir.join("harness.db"))?;
        let mut core = Self::with_db(db, data_dir, llm, catalog, auth, rt);
        Arc::get_mut(&mut core).expect("fresh Core").home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        // The global skills directory exists from the start (the user drops skills there), and the table is
        // brought in line with whatever is on disk.
        skills::init(&core);
        Ok(core)
    }

    /// In-memory DB and credential store, for tests. The runtime is the current one, or a shared one when the
    /// test is not inside tokio, so `spawn` always has somewhere to run.
    ///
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
            tokio::runtime::Handle::try_current().unwrap_or_else(|_| fallback_runtime()),
        ))
    }

    fn with_db(
        db: Db,
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        auth: Arc<AuthStore>,
        rt: tokio::runtime::Handle,
    ) -> Arc<Self> {
        let registry = tools::ToolRegistry::default();
        tools::register_base(&registry);
        tools::register_app(&registry);
        Arc::new(Self {
            db,
            llm,
            catalog,
            auth,
            events: events::Bus::default(),
            data_dir,
            home: None,
            tools: registry,
            screen: Mutex::default(),
            skill_review: Arc::new(tokio::sync::Semaphore::new(1)),
            rt,
            discord_hook: std::sync::OnceLock::new(),
        })
    }

    /// Spawns on the Core's runtime even when the caller is not inside it: a synchronous Tauri command runs on the
    /// main thread, where a bare `tokio::spawn` panics. Every spawn reachable from such a caller goes through here.
    pub fn spawn<F>(&self, fut: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.rt.spawn(fut)
    }

    pub fn emit(&self, event: CoreEvent) {
        self.events.send(event);
    }
}

/// A runtime shared by in-memory Cores built outside tokio (tests on plain threads).
fn fallback_runtime() -> tokio::runtime::Handle {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().expect("fallback tokio runtime"))
        .handle()
        .clone()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[cfg(test)]
mod spawn_tests {
    use super::*;

    fn core() -> Arc<Core> {
        Core::open_in_memory(
            std::env::temp_dir().join(format!("harness-spawn-{}", std::process::id())),
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap()
    }

    /// A Core built and used with no tokio runtime anywhere (a plain test, the main thread of the app) still runs
    /// what it spawns.
    #[test]
    fn spawn_from_a_plain_thread_without_a_runtime() {
        let core = core();
        let (tx, rx) = std::sync::mpsc::channel();
        core.spawn(async move { tx.send(7).unwrap() });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(7));
    }

    /// A std thread inside a tokio test has no runtime context; the Core's own handle carries the work.
    #[tokio::test(flavor = "multi_thread")]
    async fn spawn_from_a_std_thread_next_to_a_tokio_test() {
        let core = core();
        let out = std::thread::spawn(move || core.spawn(async { 7 }))
            .join()
            .unwrap();
        assert_eq!(out.await.unwrap(), 7);
    }
}
