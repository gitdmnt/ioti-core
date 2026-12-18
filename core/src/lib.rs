//! Tauri-independent harness core. Module owners are marked in each file header.

// Core
pub mod agent;
pub mod channel;
pub mod compaction;
pub mod consolidate;
pub mod db;
pub mod events;
pub mod hooks;
pub mod i18n;
pub mod invalidate;
pub mod judge;
pub mod limits;
pub mod mcp;
pub mod mcp_config;
pub mod memory;
pub mod persona;
pub mod prefix;
pub mod recall;
pub mod roles;
pub mod routines;
pub mod sandbox;
pub mod schedules;
pub mod scopes;
pub mod slots;
pub mod thread;
pub mod tools;
pub mod turns;

// Platform
pub mod embed;
pub mod platform;
pub mod reply;

// Skills
pub mod skills;
pub mod slash;

// Stats
pub mod stats;

use std::any::{Any, TypeId};
use std::collections::HashMap;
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
    /// Directories whose images may be included in transcripts and private replies. Empty at first, so no image
    /// can be read until the host adds directories through `set_image_roots` or `add_image_root`.
    image_roots: Mutex<Vec<PathBuf>>,
    /// `~` in the external skill directories (the user's home). None in tests, so they never read the real home.
    pub home: Option<PathBuf>,
    /// The tools a turn may have (`tools::ToolRegistry`): the base and app tools from the start; a host adds its own.
    pub tools: tools::ToolRegistry,
    /// What memories, skills and tool lists belong to (`scopes::ScopeKinds`): core's kinds from the start; a host
    /// adds its own.
    pub scopes: scopes::ScopeKinds,
    /// What the host keeps per Core (`Core::state`), one value per type.
    state: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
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
    /// `hosts`: the schemas of the crates the host uses (`ioti_discord::SCHEMA`, then the ioti app's), applied after
    /// core's in that order (design-crate-split 6.2). `register` puts the host's scope kinds, tools, turn setup and
    /// hooks on the new Core before its first look at the skill directories, which asks the scope kinds for theirs.
    pub fn open(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        auth: Arc<AuthStore>,
        rt: tokio::runtime::Handle,
        hosts: &[&db::Schema],
        register: impl FnOnce(&Arc<Self>),
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        // Worktrees of the removed issue workers (M3). Task worktrees live under `worktree_root`.
        let _ = std::fs::remove_dir_all(data_dir.join("worktrees"));
        let db = Db::open_with(&data_dir.join("harness.db"), hosts)?;
        let home = ioti_platform::dirs::home();
        let core = Self::with_db(db, data_dir, home, llm, catalog, auth, rt);
        register(&core);
        // The global skills directory exists from the start (the user drops skills there), and the table is
        // brought in line with whatever is on disk.
        skills::init(&core);
        stats::start_sampling(&core);
        // The Antigravity CLI sessions of deleted conversations go.
        let threads: Vec<i64> = core.db.with(|c| {
            Ok(c.prepare("SELECT id FROM threads")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })?;
        core.auth
            .retain_agy_sessions(threads.into_iter().map(turns::session_id));
        Ok(core)
    }

    /// In-memory DB with core's schema only and credential store, for tests; nothing of a host is registered. The
    /// runtime is the current one, or a shared one when the test is not inside tokio, so `spawn` always has
    /// somewhere to run.
    pub fn open_in_memory(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::open_in_memory_with(data_dir, llm, catalog, &[])
    }

    /// `open_in_memory` with the schemas of other crates, as `open` takes them; the caller registers the host's.
    pub fn open_in_memory_with(
        data_dir: PathBuf,
        llm: Arc<dyn Llm>,
        catalog: Arc<Catalog>,
        hosts: &[&db::Schema],
    ) -> anyhow::Result<Arc<Self>> {
        Ok(Self::with_db(
            Db::open_in_memory_with(hosts)?,
            data_dir,
            None,
            llm,
            catalog,
            Arc::new(AuthStore::in_memory()),
            tokio::runtime::Handle::try_current().unwrap_or_else(|_| fallback_runtime()),
        ))
    }

    /// `open_in_memory` with `home` as the user's home (tests of the external skill directories).
    #[cfg(test)]
    pub(crate) fn open_in_memory_at_home(data_dir: PathBuf, home: PathBuf) -> Arc<Self> {
        Self::with_db(
            Db::open_in_memory().unwrap(),
            data_dir,
            Some(home),
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(Catalog::from_models(vec![])),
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
            image_roots: Mutex::default(),
            home,
            tools: registry,
            scopes: kinds,
            state: Mutex::default(),
            rt,
            platforms: platform::Platforms::default(),
            setup: std::sync::OnceLock::new(),
            hooks: std::sync::OnceLock::new(),
        })
    }

    /// Replaces the directories whose image files may be read for a transcript or attached to a private reply.
    /// The initial value is empty, and while it is empty no image can be read.
    pub fn set_image_roots(&self, roots: Vec<PathBuf>) {
        *self.image_roots.lock().unwrap_or_else(|e| e.into_inner()) = roots;
    }

    /// Adds a directory whose image files may be read for a transcript or attached to a private reply.
    pub fn add_image_root(&self, root: PathBuf) {
        self.image_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(root);
    }

    /// The configured directories whose image files may be read for a transcript or private reply.
    pub fn image_roots(&self) -> Vec<PathBuf> {
        self.image_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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

    /// The main conversation's thread of the entrances' connection `connection` (`Setup::main_thread`).
    pub fn main_thread(&self, connection: i64) -> anyhow::Result<i64> {
        self.setup
            .get()
            .ok_or_else(|| anyhow::anyhow!("no turn setup"))?
            .main_thread(self, connection)
    }

    /// The conversation with `channel` on the entrances' connection `connection` (`Setup::channel_thread`).
    pub fn channel_thread(
        &self,
        connection: i64,
        channel: &thread::Channel,
        initial: &[String],
    ) -> anyhow::Result<i64> {
        self.setup
            .get()
            .ok_or_else(|| anyhow::anyhow!("no turn setup"))?
            .channel_thread(self, connection, channel, initial)
    }

    /// The connection the conversation with a channel on `thread_id` belongs to (`Setup::connection`).
    pub fn connection_of(&self, thread_id: i64) -> Option<i64> {
        self.setup.get()?.connection(self, thread_id)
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

    /// The host's value of type `T` on this Core, made with `T::default()` the first time it is asked for (the
    /// ioti app keeps the conversation on screen and its one skill review at a time here).
    pub fn state<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()))
            .clone()
            .downcast()
            .expect("stored under its own type")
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

    #[test]
    fn image_roots_start_empty() {
        assert!(core().image_roots().is_empty());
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

#[cfg(test)]
mod owners {
    /// Every module under a `// <owner>` heading above says `OWNER: <owner>.` on its first line.
    #[test]
    fn each_module_header_names_its_heading() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut owner = None;
        for line in include_str!("lib.rs").lines() {
            if let Some(heading) = line.strip_prefix("// ") {
                owner = Some(heading);
            } else if let Some(m) = line
                .strip_prefix("pub mod ")
                .and_then(|m| m.strip_suffix(';'))
            {
                let file = [format!("{m}.rs"), format!("{m}/mod.rs")]
                    .into_iter()
                    .map(|f| src.join(f))
                    .find(|f| f.exists())
                    .unwrap();
                let owner = owner.unwrap_or_else(|| panic!("`{m}` has no owner heading"));
                let first = std::fs::read_to_string(&file).unwrap();
                let first = first.lines().next().unwrap_or_default();
                assert!(
                    first.starts_with(&format!("//! OWNER: {owner}. ")),
                    "{}: {first}",
                    file.display()
                );
            }
        }
    }
}
