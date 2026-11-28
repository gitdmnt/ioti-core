//! Tauri-independent harness core. Module owners are marked in each file header.

pub mod db;
pub mod events;
pub mod hooks;
pub mod relocate;

// The ioti app's hooks, turn setup and event handlers, registered from here until S8 (design-crate-split 7).
mod app;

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
pub mod legwork;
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
pub mod scopes;
pub mod slots;
pub mod tasks;
pub mod thread;
pub mod tools;
pub mod turns;
pub mod unread;

// CoreProjects
pub mod build_env;
pub mod project_backfill;
pub mod projects;
pub mod worktree;

// Discord
pub mod platform;
pub mod reply;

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
pub use hooks::{AfterTurn, Setup, TurnHooks, TurnSetup};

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
    /// What memories, skills and tool lists belong to (`scopes::ScopeKinds`): core's kinds from the start; a host
    /// adds its own.
    pub scopes: scopes::ScopeKinds,
    /// Which bot conversation is on screen (`unread.rs`).
    pub(crate) screen: Mutex<unread::Screen>,
    /// One skill review runs at a time (`skills_review.rs`, design-skills 6.5).
    pub(crate) skill_review: Arc<tokio::sync::Semaphore>,
    /// The tokio runtime the background work runs on. Always present, handed in when the Core is built (see `Core::spawn`).
    rt: tokio::runtime::Handle,
    /// The channel entrances, the hook that sees their messages first, and the typing indicators (`platform.rs`).
    pub(crate) platforms: platform::Platforms,
    /// What a conversation's turn runs with (`hooks::Setup`), set once.
    setup: std::sync::OnceLock<Arc<dyn Setup>>,
    /// Around a conversation's turn (`hooks::TurnHooks`), set once.
    hooks: std::sync::OnceLock<Arc<dyn TurnHooks>>,
}

impl Core {
    /// `hosts`: the schemas of the other crates the host uses (`ioti_discord::SCHEMA`), applied after core's and
    /// before the app's (design-crate-split 6.2).
    pub fn open(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        auth: Arc<AuthStore>,
        rt: tokio::runtime::Handle,
        hosts: &[&db::Schema],
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        // Worktrees of the removed issue workers (M3). Task worktrees live under `worktree_root`.
        let _ = std::fs::remove_dir_all(data_dir.join("worktrees"));
        let db = Db::open_with(&data_dir.join("harness.db"), &with_app(hosts))?;
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        let core = Self::with_db(db, data_dir, home, llm, catalog, auth, rt);
        app::register(&core);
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
        Self::open_in_memory_with(data_dir, llm, catalog, &[])
    }

    /// `open_in_memory` with the schemas of other crates, as `open` takes them.
    pub fn open_in_memory_with(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        hosts: &[&db::Schema],
    ) -> anyhow::Result<Arc<Self>> {
        let auth = Arc::new(AuthStore::in_memory());
        let core = Self::with_db(
            Db::open_in_memory_with(&with_app(hosts))?,
            data_dir,
            None,
            llm,
            catalog,
            auth,
            tokio::runtime::Handle::try_current().unwrap_or_else(|_| fallback_runtime()),
        );
        app::register(&core);
        Ok(core)
    }

    /// `open_in_memory` with `home` as `$HOME` (tests of the external skill directories).
    #[cfg(test)]
    pub(crate) fn open_in_memory_at_home(data_dir: PathBuf, home: PathBuf) -> Arc<Self> {
        let core = Self::with_db(
            Db::open_in_memory().unwrap(),
            data_dir,
            Some(home),
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(Catalog::from_models(vec![])),
            Arc::new(AuthStore::in_memory()),
            tokio::runtime::Handle::try_current().unwrap_or_else(|_| fallback_runtime()),
        );
        app::register(&core);
        core
    }

    /// A Core with core's schema only and nothing of the ioti app registered (design-crate-split 6.2): core's tests
    /// run on it, so a core table pointing at the app's, or core code reading them, fails there.
    #[cfg(test)]
    pub(crate) fn open_core_only(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
    ) -> Arc<Self> {
        Self::with_db(
            Db::open_in_memory_with(&[]).unwrap(),
            data_dir,
            None,
            llm,
            catalog,
            Arc::new(AuthStore::in_memory()),
            tokio::runtime::Handle::try_current().unwrap_or_else(|_| fallback_runtime()),
        )
    }

    fn with_db(
        db: Db,
        data_dir: PathBuf,
        home: Option<PathBuf>,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        auth: Arc<AuthStore>,
        rt: tokio::runtime::Handle,
    ) -> Arc<Self> {
        let registry = tools::ToolRegistry::default();
        tools::register_base(&registry);
        let kinds = scopes::ScopeKinds::default();
        scopes::register_base(&kinds);
        Arc::new(Self {
            db,
            llm,
            catalog,
            auth,
            events: events::Bus::default(),
            data_dir,
            home,
            tools: registry,
            scopes: kinds,
            screen: Mutex::default(),
            skill_review: Arc::new(tokio::sync::Semaphore::new(1)),
            rt,
            platforms: platform::Platforms::default(),
            setup: std::sync::OnceLock::new(),
            hooks: std::sync::OnceLock::new(),
        })
    }

    /// Sets what the conversations' turns run with; an error when it is set already.
    pub fn set_setup(&self, setup: Arc<dyn Setup>) -> anyhow::Result<()> {
        self.setup
            .set(setup)
            .map_err(|_| anyhow::anyhow!("the turn setup is set already"))
    }

    /// Sets the hooks around the conversations' turns; an error when they are set already.
    pub fn set_hooks(&self, hooks: Arc<dyn TurnHooks>) -> anyhow::Result<()> {
        self.hooks
            .set(hooks)
            .map_err(|_| anyhow::anyhow!("the turn hooks are set already"))
    }

    /// What the turns of the conversation on `thread_id` run with.
    pub fn turn_setup(&self, thread_id: i64) -> anyhow::Result<TurnSetup> {
        self.setup
            .get()
            .ok_or_else(|| anyhow::anyhow!("no turn setup"))?
            .turn(self, thread_id)
    }

    /// The host's conversations (`Setup::conversations`); none without a setup.
    pub fn conversations(&self) -> anyhow::Result<Vec<i64>> {
        match self.setup.get() {
            Some(s) => s.conversations(self),
            None => Ok(Vec::new()),
        }
    }

    /// The hooks around the conversations' turns (none set: they do nothing).
    pub fn hooks(&self) -> &dyn TurnHooks {
        match self.hooks.get() {
            Some(h) => h.as_ref(),
            None => &hooks::NoHooks,
        }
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

/// `hosts`, then the app's schema (in core until S8).
fn with_app<'a>(hosts: &[&'a db::Schema]) -> Vec<&'a db::Schema> {
    let mut all = hosts.to_vec();
    all.push(&app::SCHEMA);
    all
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
