# 設計: crate を分け、core を永続記憶持ちエージェントのフレームワークにする

task #297 の成果物である。
コードは変えていない。
読んだコードは `main` の 4d86688 (P4 まで入った ioti-core) と、それを使う ioti app (`my-harness` の 1f3e788) の呼び出し側である。
`docs/design-thread-unification.md` (以下「thread の設計書」) は、`main` に入った d5e4a09 (#296 の見直し、D5 まで) の版を読んだ。
本文で「事実」として書くことはコードか DB で確かめた。
確かめていないことは「推測」と書き、確かめ方を添えた。
既存の設計書3本 (`design-multi-speaker.md`、`design-platform-abstraction.md`、`design-thread-unification.md`) は直していない。
この設計に合わせて直す箇所は 10 章に挙げた。

## 言葉の使い方

既存の設計書の言葉 (持ち主、話者、チャンネル、既定の会話、入口、発言、宛先) はそのまま使う。
この文書では次の言葉を足す。

- **ioti app**：Mac の Tauri アプリ (`~/programs/my-harness`、Rust の部分は `src-tauri`)。いままで「ioti アプリ」「my-harness」と呼んでいたもの。
- **udamanami**：udasaba で動く公開ボット。ioti app とは別のマシンの別のプロセスで、ソースも別である。
- **フレームワーク**：ioti-core のリポジトリにある crate (ioti-router、ioti-core、ioti-web、ioti-discord)。
- **ホスト**：フレームワークを使う実行ファイル。ioti app と udamanami の二つ。
- **ツールのレジストリ**：ツールの名前から作り方を引く表。core が持ち、core とホストがツールを登録する (5.1)。
- **範囲**：記憶、スキル、ツールの一覧が属する所。種類 (`scope_kind`、文字列) と番号 (`scope_id`、整数) の組で表す。
- **範囲の種類のレジストリ**：範囲の種類ごとの振る舞いを引く表。core が持ち、起動時に core とホストのコードが登録する (5.3)。
- **ツールの一覧**：範囲ごとに許可するツールの名前の一覧 (5.4)。thread の設計書の `threads.tools` を、範囲ごとの一覧に置き換えたもの。

チャンネルは Discord (入口) の言葉で、core が持つ会話の単位は thread である。
core が知るのは「その thread がチャンネルを持つか」(thread の設計書の `platform` と `address`) までである。

## 1. いまの形

### 1.1 大きさ

core (パッケージ名 `harness-core`、ライブラリ名 `core_lib`) は、テストを含めて 106,237 行ある (事実、`find core/src -name '*.rs' | xargs cat | wc -l`)。
そのうち `core/src/web/` が 40,267 行 (スクレイパだけで 19,363 行)、`core/src/tools/` が 13,018 行、`tasks.rs` が 3,847 行、`bots.rs` が 3,448 行、`forget.rs` と `forget/` が 3,766 行、`stats.rs` が 2,808 行である。
テストは 521 本ある。
`lib.rs` の見出しの OWNER (CoreBots、CoreProjects、Discord、Forget、Skills、StatsNotify、TaskCore) は、いまでも一つの crate の中の持ち場の印にとどまっている。

### 1.2 フレームワークに残るものから ioti app のものへの呼び出し

core に残すもの (記憶、スキル、thread、ターン) から、ioti app へ出すもの (タスク、プロジェクト、報告、通知、統計) を直接呼んでいる所が、分割の難所である。
`crate::` と `use crate::{...}` を数えて、次のものを確かめた (事実)。

| 呼ぶ側 | 呼ばれる側 | 何をしているか |
|---|---|---|
| `bots.rs` `delete` | `tasks::abort_bot`、`discord::forget_bot`、`notify::refresh_badge` | ボットを消す前にタスクを止め、接続を切る |
| `bots.rs` `start` | `reports::post_missing_cards`、`limits::prune` | 起動時の後始末 |
| `bots.rs` `run_turn` | `unread::reply_ended`、`discord::turn_ended`、`discord::in_discord`、`forms::discord_hint`、`invalidate::check_logged` | ターンの終わりの未読、通知、Discord への返信 |
| `bots.rs` `curate_between_turns` | `skills_curate::idle`、`skills_curate::due` | ターンの合間のスキルの整理 |
| `bots.rs` `action_check_needed` | ツールの名前 `task_create`、`ask_user`、`report` | 「やると言ってやらなかった」判定 |
| `bots.rs` `bot_tools` | `tools::task_tools`、`tools::letter_tools`、`tools::routine_tools` | ツールの組み立て |
| `prefix.rs` | `projects`、`tasks::Task`、`worktree` | 前置きの役割の文 (`role_prompt` はタスクの使い方を書く) とタスクの前置き (`for_task`) |
| `skills.rs`、`skills/write.rs` | `projects::get`、`tasks::Task`、`reports`、`skills_curate` | プロジェクトのスキル、振り返りの書き手 |
| `skills/rename.rs` | `tasks::skill_renamed` | 改名をまだ始まっていないタスクの指示に伝える |
| `skills/judge.rs` | `tasks::Task`、`reports::Body` | タスクのターンを振り返りに回すか |
| `memory.rs` | SQL の `FROM projects` (`led_projects`) | 先導するプロジェクトの記憶 |
| `mcp_config.rs` | `projects::get`、`bots::get` | プロジェクトに結んだ vault |
| `limits.rs` | `notify::limit_wait`、`stats::quota` | 待ちの通知と残量 |
| `routines.rs` | `notify::send` | ルーティンの結果の通知 |
| `agent.rs` | `stats::record_request`、`stats::record_tool`、`slots::TurnSlot`、`limits` | 記録と利用上限の待ち |
| `db.rs` | `reports::migrate_m12`、`roles::migrate_legacy`、`forget::index_text`、`memory::derive_title` | 過去の移行 |
| `i18n.rs` | `scope::Kind` | タスクの範囲の文言 |
| `forms.rs`、`bot_icon.rs`、`tools/reports.rs` | `discord::render_card_notice`、`discord::bot_updated`、`discord::in_discord` | 入口の設計の P6c で入口の層へ移る |

逆向き (ioti app のものから core のものへ) の呼び出しは、分割のあとも依存の向きどおりなので問題にならない。
`tasks.rs` は `agent`、`bots`、`compaction`、`prefix`、`thread`、`memory`、`skills`、`slash`、`limits`、`slots`、`mcp_config` を使う。

### 1.3 ホストがツールを足せる口

ない (事実)。
`Tool` の trait は `core/src/agent.rs` にあり、ツールは `Arc<dyn Tool>` だが、名前からツールを引く表はない。
ツールは `core/src/tools/mod.rs` の関数 (`coding_tools`、`configured`、`memory_tools`、`place_memory_tools`、`task_tools`、`letter_tools`、`project_tools`、`routine_tools`、`skill_tool`、`sub_agent_tools`、`review_tools`) で集め、`bots.rs` の `bot_tools`、`tools_for`、`chat_tools` と `tasks.rs` の `task_tools` が組み合わせている。
外から足せるのは MCP だけで、これも設定 (`mcp_config::configured` が `bot_ids` で選ぶサーバー) から足すもので、ホストのコードから足す口ではない。
ホストがコードで差し込める口は、Discord の発言のフック (`discord::DiscordHook`、`Core::discord_hook`) の一つだけである。

### 1.4 ToolCx

`ToolCx` は `thread_id`、`cwd`、`cancel`、`spill_dir`、`web` の五つを持つ (事実)。
前の四つはホストによらない。
`web` は `crate::web::WebEnv` (資格情報、モデルの一覧、設定を読む DB、セッションのモデル) で、web の crate を分けると core の型でなくなる。
`web` を「セッションのモデル」(`model: Option<Model>`) に置き換え、資格情報と設定は web のツールが `Core` から作れば、`ToolCx` はホストによらない形になる (5.1)。

### 1.5 DB の外部キー

core のスキーマの表のいくつかが、ioti app に出す表を外部キーで指している (事実、`core/schema/*.sql`)。

| 指す側 (core に残す表) | 指される側 (ioti app の表) |
|---|---|
| `memories.project_id` | `projects(id) ON DELETE CASCADE` |
| `memories.bot_id`、`threads.bot_id`、`places.bot_id`、`routines.bot_id`、`queued_inputs.bot_id` | `bots(id) ON DELETE CASCADE` (5.6 で bots を ioti app に出す) |
| `skills.created_task`、`skill_events.task_id` | `tasks(id) ON DELETE SET NULL` |
| `memories.speaker_id` | `speakers(id) ON DELETE CASCADE` (台帳を ioti-discord に出すなら、5.7) |

SQLite は、外部キーの親の表が無い DB では、子の表への INSERT を値が NULL でも拒む。
`sqlite3` で `PRAGMA foreign_keys=ON; CREATE TABLE m(id INTEGER PRIMARY KEY, p INTEGER REFERENCES projects(id)); INSERT INTO m(p) VALUES (NULL);` を流すと `no such table: main.projects` で失敗した (事実、このタスクで確かめた)。
したがって、udamanami の DB のように ioti app の表を作らない DB では、いまの `memories` には1行も書けない。
core の表から ioti app の表への外部キーは、列を消すために表の作り直しが要る (6.3)。

### 1.6 利用者の DB にあるもの

インストール済みの ioti app の DB を写して数えた (事実。写しはこのタスクの中で消した)。
この DB は P4 より前の版で、`memories.speaker_id` の列がまだない。

| もの | 数 |
|---|---|
| `bots` | 6 |
| `memories` | 517 行。すべてボットの記憶 (`bot_id` あり、`project_id` なし) |
| `skills` の `scope_kind` | `all` 18、`bot` 3、`project` 19 |
| `skill_events` | 46 行、うち `task_id` あり 38 |
| `skills.created_task` あり | 12 |
| `requests` | 20,738 行、うち `project_id` あり 15,665。`thread_id` が NULL なのは `thread_kind` が `memory` の 1,122 行と `image` の 22 行 |
| `projects`、`tasks`、`routines` | 8、297、0 |

## 2. 線引きの原則

置き場所は次の三つで決める。

1. **両方のホストが使い、エージェントのフレームワークとして要るものは、フレームワークの crate に置く**。core に置くのは、記憶、スキル、MCP、thread、コンテキスト管理 (前置き、要約、統合)、ルーティン、ツールのレジストリ、基本ツール、範囲の種類のレジストリである。
2. **片方のホストしか使わないものは、そのホストに置く**。もう片方が欲しがった時点でフレームワークへ移す。ボットの区別、タスク、プロジェクト、worktree、報告、フォーム、手紙、通知、未読、統計の画面、カレンダー、ヒートマップ、アイコンは ioti app だけが使う。
3. **ホストのものは、core のレジストリとフックに登録して core のターンに入る**。core は ioti app のものの名前を知らない。

規則1と2の境は、コードの依存の向きで強制する。
core の crate は ioti app の crate に依存しないので、core に `tasks` と書けばビルドが通らない。
DB の境は、core のテストが core のスキーマだけで開いた DB で走ることで強制する (6.2)。
core の表から ioti app の表へ外部キーを張れば、1.5 のとおり core のテストの INSERT が落ちる。

## 3. crate の構成

### 3.1 一覧

| crate (ライブラリ名) | 置き場所 | 中身 | 使うホスト |
|---|---|---|---|
| `ioti-router` (`ioti_router`) | ioti-core の `router/` | LLM の接続、資格情報、モデルの一覧 (いまの `router` を改名) | 両方 |
| `ioti-web` (`ioti_web`) | ioti-core の `web/` (新しい) | `core/src/web/` の全部 (検索の連鎖、取得、スクレイパ、文書の変換、内向きのアドレスの守り、画像の縮小) | 両方 (core の基本ツールを通して) |
| `ioti-core` (`ioti_core`) | ioti-core の `core/` | 記憶、スキル、MCP、thread、コンテキスト管理、ルーティン、ターン、入口の層、ツールのレジストリと基本ツール、範囲の種類のレジストリ | 両方 |
| `ioti-discord` (`ioti_discord`) | ioti-core の `discord/` (入口の設計の P6d で作る) | Discord の接続、Discord の発言を `Incoming` に訳すこと、話者の台帳、`speaker` と `discord_role` の範囲の種類 | 両方 |
| ioti app (`my-harness`、`app_lib`) | my-harness の `src-tauri/` | ボット、タスク、プロジェクト、worktree、報告、フォーム、手紙、通知、未読、統計の画面、カレンダー、ヒートマップ、アイコン、忘却、データの引っ越し、Tauri のコマンド | ioti app |

ioti app の中をさらに crate に分けるか (たとえばタスクと統計を別の crate にするか) は ioti app の中の話で、この設計では一つにしておく。
これらは互いを強く呼び合う (バッジがフォームの数を数え、統計がタスクとプロジェクトを結び、報告とタスクとフォームが相互に呼ぶ) ので、分けると二つ目の使い手のいないフックが要るからである。
Tauri なしでテストしたくなったら、`src-tauri` から Tauri のコマンドを除いた部分を `ioti-app` の crate に移す。

### 3.2 依存の向き

```text
ioti-router  <-  ioti-web  <-  ioti-core  <-  ioti-discord
     ^              ^              ^               ^
     +--------------+--------------+---------------+
                          |
              ioti app (src-tauri)、udamanami
```

- `ioti-web` は `ioti-router` だけに依存する (資格情報の `AuthStore` とモデルの一覧の `Catalog` を使う)。`ioti-core` には依存しない。
- `ioti-core` は `ioti-router` と `ioti-web` に依存する。基本ツールの `web_fetch` と `web_search` (`tools/web_fetch.rs`、`tools/web_search.rs`) は core に置き、`ioti_web` の関数を呼ぶ。`read` の行の範囲の読み取り (`web::fetch::selector`) と、画像の縮小 (`web::fetch::binary::resize_image`) も `ioti_web` から使う。
- `ioti-discord` は `ioti-core` に依存する。
- 二つのホストはすべてに依存する。udamanami は ioti app に依存しない。

`ioti-web` を core に依存させない理由は、web のコードが core から要るものが「資格情報、モデルの一覧、設定の値、キャッシュの置き場所、セッションのモデル」の五つしかないからである。
いまの `WebEnv` の `db: Db` は設定を読むためと、docs.rs の取得のキャッシュの置き場所 (DB のファイルの隣の `webcache`) を求めるためだけにあるので、設定を引く関数 (`Arc<dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync>`) とキャッシュのディレクトリ (`cache_dir: Option<PathBuf>`、`None` なら一時ディレクトリ) に置き換える。
`WebEnv` は `ioti-web` の型になり、core の `web_fetch` と `web_search` のツールが `Core` から作って渡す。
X の検索の初期化 (`tools::init_x_search`、いまは `Core::open` が呼ぶ) も、core の `web_search` の登録の中で呼ぶ。

`ioti-web` を core の中のモジュールに残さず crate にするのは、行数の 38% を占め、依存 (`scraper`、`html-to-markdown-rs`、`pdf-extract`、`zip`、`roxmltree`、`encoding_rs` など) の大半を持ち込むのに、core のほかのモジュールからは使われないからである。
crate にすれば、core の変更で web を作り直さず、core のテストが web のビルドを待たない。

### 3.3 循環が出ない理由

core から ioti app を呼んでいた所 (1.2) は、5 章で次の三つのどれかに置き換える。

- ホストがレジストリに登録したものを、core が名前で引く (ツール、範囲の種類)。
- ホストが一度だけ入れるフックの trait を、core が呼ぶ (ターンの設定、ターンの前後、ボットを消す前)。
- core がイベントを出し、ホストが購読する (未読、通知、バッジ)。

どれも core から見て「ホストが入れた何か」を呼ぶだけで、core の crate が ioti app の crate の名前を書く所は残らない。
`ioti-discord` から core への向きと、ホストから両方への向きは、入口の設計の 3.1 と同じである。

## 4. モジュールの仕分け

`core/src` のすべてのモジュールを、置き場所と理由とともに挙げる。
「app」は ioti app、「discord」は ioti-discord、「web」は ioti-web である。

| モジュール | 置き場所 | 理由と切り方 |
|---|---|---|
| `agent.rs` | core | ターンのループ。`Attribution` から `bot_id` と `project_id` を外し、範囲 (`scope`) を持たせる (5.9) |
| `bot_icon.rs`、`bot_icon/` | app | ボットのアイコンを描く。アイコンは ioti app の画面だけのもの。`image_generate` の中身 (`tools::image`) は core の公開の関数として使う |
| `bots.rs` | 分ける | ボットの名簿、並び順、ボットの状態の集計、既定の会話は app。thread ごとのターンの実行 (列、取り消し、要約、統合の起動、prewarm、送信待ち) は core の `turns.rs` (5.6) |
| `build_env.rs` | app | タスクのビルドの並列数を揃える `bash` の環境。worktree 版の `bash` だけが使う |
| `calendar.rs` | app | 活動のカレンダー。`tasks` と `projects` を結ぶ |
| `compaction.rs` | core | 要約と epoch の繰り上げ |
| `consolidate.rs` | core | 記憶の統合。単位をボットから範囲に変える (5.6) |
| `db.rs` | 分ける | 接続、スキーマの適用、設定の読み書きは core。過去の移行 (M12、M16、`roles::migrate_legacy`、`drop_draft_reports`) は ioti app の利用者の DB にしかないので app (6.2) |
| `discord/` | discord | 入口の設計の P6d どおり |
| `embed.rs` | core | 返事の埋め込み (`![[パス]]`)。入口の設計の `reply.rs` に入る |
| `events.rs` | 分ける | バスは core。タスク、報告、フォーム、未読、バッジ、忘却、Discord の接続のイベントは、それぞれの持ち主が出す (5.8) |
| `forget.rs`、`forget/` | app | 忘却のエージェントと確認の画面。調べる表の大半 (`tasks`、`task_reports`、`user_forms`、`project_hooks`、`projects`) が ioti app の表である。core の表 (記憶、thread、スキル) は core の公開の関数で消す。`index_text` は thread の関数なので core の `thread.rs` に移す。範囲ごと消す `forget(kind, id)` は別物で core (5.3) |
| `forms.rs` | app | フォーム。報告とタスクと相互に呼ぶ |
| `heatmap.rs` | app | 統計の画面 |
| `i18n.rs` | 分ける | `Lang`、`lang`、`sep`、`wait` と組み込みコマンドの文言 (`Slash*`) は core。Discord の文言 (`Discord*`) は discord。通知、報告、範囲、プロジェクト、トレイの文言は app |
| `invalidate.rs` | core | 記憶の条件の判定。直近に終わったタスクを読む部分は、記憶の引き金 (`memory_triggers` の `target_kind`) を ioti app が発火させる形にする |
| `judge.rs` | core | 型つきの判定の入口 |
| `limits.rs` | core | 利用上限の待ち。通知はイベント (`CoreEvent::LimitWait`、いまもある) で出し、ioti app が通知にする |
| `mcp.rs` | core | MCP のクライアント |
| `mcp_config.rs` | 分ける | サーバーの設定と接続は core。プロジェクトに結ぶ vault (`VaultLink`、`vault_read`、vault の前置き) は app。サーバーの割り当ては `bot_ids` から範囲 (`(scope_kind, scope_id)` の一覧) に変える (5.2) |
| `memory.rs` | core | 記憶。`Scope` の列挙をやめ、範囲の種類のレジストリで引く (5.3)。`led_projects` は app の `project` の種類へ |
| `notify.rs` | app | OS の通知、Dock のバッジ、Discord の webhook、通知の記録 (`notification_log`) |
| `persona.rs` | core | SOUL.md と USER.md。SOUL.md の場所はホストが渡す (5.6) |
| `places.rs` | core | thread の設計書の U1 で `channel.rs` になる。印 (`mark`)、`<no-reply/>`、量の上限 |
| `prefix.rs` | 分ける | 固定の前置きの仕組み (`frozen`、`load`、hash) と、thread の前置き (SOUL.md、USER.md、スキル、記憶、要約) は core。役割の文はホストが渡す (5.6)。タスクの前置き (`for_task`、`project_rules`) は app |
| `project_backfill.rs` | app | タスクのプロジェクトの推定 |
| `projects.rs` | app | プロジェクト |
| `recall.rs` | core | 想起と話者のカード |
| `relocate.rs` | app | アプリの識別子が変わったときのデータの引っ越し。ioti app の起動だけが使う |
| `report_images.rs`、`reports.rs` | app | 報告 |
| `roles.rs` | core | モデルの役割 (`default`、`smol`、`slow` など) を解決する。値はボットの行でなく、ホストが渡すターンの設定から読む (5.6)。`migrate_legacy` は app |
| `routines.rs` | core | ルーティン。宛先を `bot_id` から thread に変え、結果は通知でなくイベントで出す (5.5) |
| `sandbox.rs` | core | `bash` の実行先 (ホストか podman の箱) |
| `scope.rs` | app | タスクが変えてよいファイルの範囲。名前は似ているが、記憶とスキルの範囲とは別物 |
| `skills.rs`、`skills/` | 分ける | 発見、読み (`read.rs`)、書き (`write.rs`)、履歴 (`history.rs`)、改名 (`rename.rs`)、しまう (`stash.rs`)、途中の知らせ (`notice.rs`) は core。タスクのターンを振り返りに回す判定 (`judge.rs`) と設定の画面の数 (`settings.rs`) は app |
| `skills_curate.rs`、`skills_curate/` | app | スキルの整理。「使えた日」をタスクが走った日で数える |
| `skills_review.rs` | app | タスクの後の振り返り |
| `slash.rs` | core | 組み込みコマンドとスキルの展開。`/tool` を足す (5.4) |
| `slots.rs` | core | 並列の枠 (`Slots`) と、待ちのあいだ返す枠 (`TurnSlot`)。タスクの枠も同じ型を使う |
| `stats.rs` | 分ける | 記録 (`record_request`、`record_tool`、`record_memory_op`、`record_quota`、`record_quota_headers`) と残量 (`quota`) は core。画面の問い合わせ、予算、OTLP の送り出しは app (5.9) |
| `target_size.rs` | app | プロジェクトのリポジトリの `target` の大きさの警告 |
| `tasks.rs` | app | タスク |
| `thread.rs` | core | thread と発言の記録 |
| `unread.rs` | app | 未読。ターンの終わりのイベントで数える (5.8) |
| `web/` | web | 3.2 |
| `worktree.rs` | app | タスクの worktree と統合 |
| `lib.rs` | core | `Core` と `open`。`discord_hook`、`screen`、`skill_review` の欄は持ち主へ移る (それぞれ入口の層、app の未読、app の振り返り) |

`core/src/tools/` は次のとおりである。

| ファイル | 置き場所 | ツール |
|---|---|---|
| `mod.rs` | core | ツールのレジストリと基本ツールの登録 (5.1)。`coding_tools` などの集める関数はなくす |
| `fs.rs`、`hashline/` | core | `read`、`write`、`edit` |
| `search.rs` | core | `grep`、`glob` |
| `shell.rs` | core | `bash` (podman の箱を含む)。worktree 版は app が同じ名前で上書きする (5.2) |
| `memory.rs` | core | `memory_search`、`memory_get`、`memory_add`、`memory_update`、`memory_remove` |
| `skills.rs` | core | `skill`、`skill_manage` |
| `image.rs` | core | `image_generate` |
| `web_fetch.rs`、`web_search.rs` | core | `web_fetch`、`web_search` (中身は `ioti_web`) |
| `routines.rs` | core | `routine_list`、`routine_create`、`routine_update`、`routine_delete`、`routine_run` |
| `tasks.rs` | app | `task_create`、`task_list`、`task_get`、`task_message`、`task_cancel`、`task_move`、`task_merge`、`task_progress` |
| `projects.rs` | app | `project_list`、`project_create`、`project_update` |
| `reports.rs` | app | `report`、`ask_user`、`task_report` |
| `letters.rs` | app | `bot_list`、`bot_message` |
| `tests.rs` | 分ける | 各ツールのテストはツールと一緒に移る |

`core/src/web/` の下 (`fetch/`、`guard.rs`、`http.rs`、`markit/`、`scrapers/`、`search/`、`services/`) は、すべて ioti-web に移る。

## 5. 難所の切り方

### 5.1 ツールのレジストリ

pi と同じく、core はツールのレジストリを持ち、基本ツールをそこに登録する。
ホストは起動のときに自分のツールを足す。
ターンのツールは、レジストリにあるもののうち、そのターンで有効なもの (5.4) である。

```rust
/// 名前からツールの作り方を引く。Core::open が基本ツールを入れ、ホストが起動のときに足す。
pub struct ToolRegistry { /* name -> Arc<dyn MakeTool> と、ToolSource の一覧 */ }

impl ToolRegistry {
    /// 同じ名前があれば置き換える (ホストが基本ツールを上書きできる)。
    pub fn register(&self, name: &'static str, make: Arc<dyn MakeTool>);
    /// ターンごとに名前の変わるツールの出どころ (MCP)。
    pub fn register_source(&self, source: Arc<dyn ToolSource>);
    /// 登録された名前 (設定の画面、`/tool` の補完と確かめ)。MCP はそのとき取れた名前を足す。
    pub async fn names(&self, core: &Arc<Core>, turn: &Turn<'_>) -> Vec<String>;
    /// そのターンのツール。名前の順に並べる。`allowed` は 5.4 の有効な名前。
    pub async fn for_turn(&self, core: &Arc<Core>, turn: &Turn<'_>, allowed: &Allowed) -> TurnTools;
}

/// ターンごとに作る。いまのツールの型 (core と範囲を持って作るもの) をそのまま使える。
pub trait MakeTool: Send + Sync {
    /// None はこの thread では出さない (たとえば手紙はチャンネルを持つ thread では出さない)。
    fn make(&self, core: &Arc<Core>, turn: &Turn<'_>) -> Option<Arc<dyn Tool>>;
}

pub trait ToolSource: Send + Sync {
    /// ツールと、前置きに足す文 (いまの vault の文と同じ)。
    fn tools<'a>(&'a self, core: &'a Arc<Core>, turn: &'a Turn<'a>)
        -> BoxFuture<'a, (Vec<Arc<dyn Tool>>, Option<String>)>;
}

/// ツール、範囲の種類、フックが受け取るターンの文脈。
pub struct Turn<'a> {
    pub thread_id: i64,
    pub setup: &'a TurnSetup,        // 5.6
    pub channel: Option<&'a Channel>, // thread の設計書の platform、address、label
    pub speakers: &'a [i64],          // このターンの入力の話者 (5.7)。thread 全体で引くときは空
    pub cwd: &'a Path,
}
```

ツールの型そのものは変えない。
いまのツールは作るときに `core` と `bot_id` を持つので、名前から直接ツールでなく「作り方」(`MakeTool`) を引く形にした。
ツールの説明が thread によって変わる場合 (チャンネルを持つ thread の記憶のツールは USER.md に触れない説明になる、`tools::place_memory_tools`) も、作り方が `Turn` を見て選べる。
`tools::Refused` (定義は出すが呼ばれたら断る) はそのまま残し、5.4 のターンごとの絞り込みに使う。

MCP のツールも同じレジストリに載せる。
core の `mcp_config` が `ToolSource` を一つ登録し、そのターンの範囲に割り当てたサーバーのツールを返す (5.2)。
MCP のツールの名前 (`<サーバー>__<ツール>`、`mcp::tools`) は、ほかのツールと同じくツールの一覧の名前で絞る。

`ToolCx` は次の形にする。

```rust
pub struct ToolCx {
    pub thread_id: i64,
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub spill_dir: Option<PathBuf>,
    /// 呼び出した thread のモデル (hosted の検索がそのプロバイダを使う)。いまの `web` の代わり。
    pub model: Option<Model>,
}
```

どれもホストによらない。
web のツールは、作るときに持つ `Core` と `ToolCx::model` から `ioti_web::WebEnv` を組む。

タスクのサブエージェントと、スキルの振り返りのツールは、レジストリに載せない。
これらは ioti app のタスクの実行が自分で組む一覧 (`task_progress`、`task_report`、振り返りの `Refused` の組) で、ボットの会話のターンには出ないからである。
ioti app は、基本ツールをレジストリから名前で引き (`MakeTool::make`)、自分のツールと合わせてタスクの `LoopParams::tools` を作る。

### 5.2 ツールの置き場所

| 置き場所 | ツール |
|---|---|
| core (基本ツール) | `read`、`write`、`edit`、`bash` (podman の箱を含む)、`grep`、`glob`、`memory_search`、`memory_get`、`memory_add`、`memory_update`、`memory_remove`、`skill`、`skill_manage`、`image_generate`、`web_fetch`、`web_search`、`routine_list`、`routine_create`、`routine_update`、`routine_delete`、`routine_run`、MCP のサーバーのツール |
| ioti app | `task_create`、`task_list`、`task_get`、`task_message`、`task_cancel`、`task_move`、`task_merge`、`task_progress`、`task_report`、`report`、`ask_user`、`project_list`、`project_create`、`project_update`、`bot_list`、`bot_message`、`vault_read`、worktree 版の `bash` |
| ioti-discord | いまはない。udamanami が要るものは udamanami がレジストリに足す |

worktree 版の `bash` は、ioti app が名前 `bash` で core の `bash` を上書きして入れる。
中身は、core の `bash` の実行 (`shell::run`、箱の設定を読む) に、`build_env::enter` の環境の変数を足して呼ぶものである。
core の `shell.rs` は、変数を足して走らせる関数を公開する。

`web_fetch` の内向きのアドレスを拒む版 (`tools::public_web_fetch`) は、作り方が `Turn::channel` を見て選ぶ。
名前は同じ `web_fetch` で、版を決めるのはチャンネルの有無である (thread の設計書 3.4.6 と同じ)。

MCP のサーバーの割り当て (`ServerConfig::bot_ids`) は、範囲の一覧 (`scopes: [{kind, id}]`) に変える。
ターンで見える範囲 (5.3) のどれかが割り当てに入っていれば、そのサーバーのツールを出す。
ioti app の利用者の設定は `bot_ids: [3]` を `scopes: [{"kind": "bot", "id": 3}]` に書き換えて移す。
プロジェクトに結ぶ vault は、ioti app が別の `ToolSource` として登録する。

### 5.3 範囲の種類のレジストリ

記憶、スキル、ツールの一覧は、どれも範囲 `(scope_kind, scope_id)` に属する。
`scope_kind` は文字列、`scope_id` は整数で、どちらも外部キーを持たない。
範囲の種類は、起動のときに core とホストのコードが登録する固定の集合である。
種類名はそれぞれのコードの定数 (`pub const KIND: &str = "project";` など) で持ち、設定、DB、実行時の入力、モデルの出力からは増やさない。

登録するものは次の六つである。

```rust
pub trait ScopeKind: Send + Sync {
    /// 1. 種類名。コードの定数。
    fn name(&self) -> &'static str;
    /// 2. このターンで見える scope_id と、前置きとツールの答えに出す名前。
    fn visible(&self, core: &Core, turn: &Turn<'_>, use_: Use) -> anyhow::Result<Vec<Visible>>;
    /// 3. 前置きに固定で出すときの順序 (小さいほど先) と見出し。
    fn section(&self) -> Section;
    /// 4. 範囲が消えたときの後始末。core の forget(kind, id) が、core の持つ行を消したあとに呼ぶ。
    fn forget(&self, core: &Core, id: i64) -> anyhow::Result<()> { Ok(()) }
    /// 5. スキルを読み込むディレクトリ。turn が None は発見 (表と揃える) のとき、Some はそのターンで読むとき。
    fn skill_dirs(&self, core: &Core, id: i64, turn: Option<&Turn<'_>>) -> Vec<PathBuf> { vec![] }
    /// 6. `memory_add` の書き先にしてよい id か。既定は visible(.., Use::Memory) に含まれること。
    fn writable(&self, core: &Core, turn: &Turn<'_>, id: i64) -> anyhow::Result<bool> {
        Ok(self.visible(core, turn, Use::Memory)?.iter().any(|v| v.id == id))
    }
}

pub enum Use { Memory, Skills, Tools }
/// group が同じ Visible の一覧は和集合でまとめ、まとめた結果どうしと group のない一覧は積集合にする (5.4.1)。
pub struct Visible { pub id: i64, pub label: String, pub group: Option<i64> }
```

`visible` が `Use` を受けるのは、同じ種類でも記憶とスキルとツールで見える範囲が違うからである。
たとえばプロジェクトの記憶は先導するボットの既定の会話で見えるが、プロジェクトのスキルはそのプロジェクトで働くタスクのターンで見える (いまの `memory::scopes` と `skills::View::project` の違い、事実)。

core の `forget(core, kind, id)` は、その範囲の記憶を消し、スキルをしまい (`archive_reason` は `scope_removed`)、ツールの一覧を消してから、種類の `forget` を呼ぶ。
範囲の持ち主 (ボット、プロジェクト、ロール) が消えたとき、持ち主を消す側のホストがこれを呼ぶ。

登録する種類は次の六つである。

| 種類 | 登録する側 | scope_id の中身 | 見える ID の決め方 | 記憶 | スキル | ツールの一覧 |
|---|---|---|---|---|---|---|
| `all` | core | 0 | いつも `[0]` | ○ | ○ (`data_dir/skills` と外部のディレクトリ) | ○ |
| `thread` | core | `threads.id` | ターンの thread | × (thread の設計書の D4) | × | ○ |
| `bot` | ioti app | ioti app の `bots.id` | その thread を持つボット。タスクの thread はタスクのボット | ○ | ○ (`bots/<id>/skills`) | ○ |
| `project` | ioti app | `projects.id` | 記憶は、ターンのボットが先導するプロジェクト。スキルとツールは、ターンがタスクならそのプロジェクト | ○ | ○ (リポジトリの `.agents/skills` など、`skills-managed/project-<id>`) | ○ |
| `speaker` | ioti-discord | 話者の台帳の id (5.7) | 記憶は、記憶の行がある話者すべて。ツールの一覧は、ターンの入力の話者 (5.7.3) | ○ | × | ○ |
| `discord_role` | ioti-discord | Discord のロール ID | ターンの入力の話者が持つロールの ID。ツールの一覧では話者ごとに `group` を付ける (5.4.2) | ○ | ○ (いまは使わない) | ○ |

スキルの「書いてよい範囲」は、見える範囲と同じである。
記憶の `memory_add` の書き先は、見える範囲 (`visible(.., Use::Memory)`) と同じとは限らない。
`memory_update` と `memory_remove` は、すでにある記憶の行を相手にするので、見える範囲に限る。
`memory_add` が書けるのは、ツールの一覧で `memory_add` が有効なターンで、種類の `writable` が通した id だけである。
`writable` の既定は、見える範囲に含まれることである (`all`、`bot`、`project`、`discord_role` はこれで足りる)。
`speaker` の種類だけがこれを上書きし、話者の台帳に載っている話者ならだれでも通す。
見える話者は記憶の行がある話者に限る (5.7.3) ので、まだ記憶のない話者は見えないが、`memory_add` の書き先にはなれる。
core は台帳を持たないので、書き先の id を確かめるのは種類を登録する側 (ioti-discord) の仕事で、core は `memory_add` の中で `writable` を呼ぶだけである (決定済み。話者の設計書 4.4 と 10 章の決定 9 に合わせる)。
ほかの宣言は持たない。

ボットを `thread` の種類にまとめず別の種類にする理由は、9 章に書いた。
`discord_role` の名前は 5.7 で扱う。

#### 記憶

`memories` は `bot_id`、`project_id`、`speaker_id` の三つの列をやめ、`scope_kind` と `scope_id` の二つにする (6.3)。
いまの `memory::Scope` の列挙 (`Bot`、`Project`、`Speaker`) は、`ScopeRef { kind: &'static str, id: i64 }` に置き換える。
`Scope::sql` が組む WHERE は `(m.scope_kind = ?1 AND m.scope_id = ?2)` の一通りになる。
前置きの記憶の節 (`prefix::render_bot_memory`) は、見える範囲を `section()` の順に並べ、見出しをつけて出す。

`memory_add` などの `project_id` の引数は、`scope` の引数 (`{"kind": "project", "id": 3}`) に置き換える。
`kind` の値は、そのターンで記憶に見える範囲の種類名と、`writable` を上書きした種類名 (`speaker`) を JSON Schema の `enum` に入れ、説明は登録された種類の見出しから組む。
`scope` を省いたときの書き先は、そのターンで記憶に見える範囲 (`writable` で広げた分は含めない) のうち `section()` の順序がいちばん前のものとする。
ioti app のボットの会話では `bot` (いまと同じ、ボットの記憶)、udamanami では `all` になる。

この形の帰結が二つある。

- ioti app でも `all` の記憶が全ボットに見え、書ける。いまは全ボットで共有する記憶がなく (USER.md がその役)、`all` の行は 0 である。
- 話者の記憶は、いまはボットごと (`bot_id` と `speaker_id` の組) だが、`("speaker", id)` だけで持つので、同じ話者についての記憶を ioti app の全ボットが共有する。利用者の DB には話者の記憶がない (1.6)。

#### スキル

`skills` はすでに `scope_kind` と `scope_id` で持っている (事実)。
`scope_kind` の CHECK (`'project','bot','all'`) と `archive_reason` の `project_removed` を外す (6.3)。
`skills::Scope` の列挙と `skills::View { bot, project, own_only }` は、見える範囲の一覧 (`Vec<ScopeRef>`) に置き換える。
`roots` は、core の `all` のディレクトリと、登録された種類の `skill_dirs(core, id, None)` を合わせたものになる。
`skills-managed/project-<id>` は `skills-managed/<kind>-<id>` と読み替えれば、いまのディレクトリの名前のまま使える。

リポジトリの中のスキル (`skills::repo_roots`、`REPO_DIRS` の `.agents/skills`、`.claude/skills`、`.omp/skills`) を読む仕組みは、core の機能にしない。
`project` の種類の `skill_dirs` が返す。
タスクのターンでは worktree の中の版を読む (いまの `skills::thread_tree`、事実) ので、`skill_dirs(core, id, Some(turn))` がそのタスクの worktree を返す。
pi や Claude Code が `cwd` のスキルを読むのは、プロセスが一つの `cwd` で動くからである。
ioti は thread ごとに `cwd` が違い、スキルは表に行として持って履歴と使用回数を数えるので、ターンごとの `cwd` を走査すると一時のディレクトリの行が増える。
udamanami の `cwd` にはリポジトリがないので、いま要る所はない。
要るようになったら、ホストが `cwd` を見る種類を一つ登録すれば足りる。

いまの P5 の守り「チャンネルを持つ thread では自分のスキルだけを見る」(`View::own_only`、事実) は、この形では表せない。
`own_only` は `bot` の範囲だけを残すもので、udamanami には `bot` の種類がない。
`own_only` をやめ、チャンネルを持つ thread でも見える範囲のスキルをすべて出す (決定済み)。
`own_only` が守っていたのは、持ち主のふだんのボットが公開のチャンネルにも出る場合の、持ち主の全体のスキルである。
公開ボットは持ち主のボットと分け、udamanami は別のプロセスの別の DB で動くと決まっている (話者の設計書 10 章の決定 1、2) ので、ioti app のチャンネルは持ち主の私的な使い方になる。
ioti app のチャンネルでスキルを見せたくなければ、そのチャンネルの一覧から `skill` を外せば足りる。

### 5.4 ツールの一覧

#### 5.4.1 一覧の意味

範囲は、許可するツールの名前の一覧を持てる。
ターンで有効なツールは、そのターンでツールに見える範囲 (`visible(.., Use::Tools)`) すべての一覧の積集合である。
拒否の項目は持たない。

- **一覧のない範囲**：制限しない (積集合で何も削らない)。いまの `["*"]` に当たる。
- **空の一覧**：何も許さない。その範囲が見えるターンでは、ツールが一つも有効にならない。

広い範囲 (`all`) の一覧が天井になり、狭い範囲 (`thread`、`speaker`) の一覧はそれを絞るだけで、広げられない。

例外は `group` を付けて返された範囲である。
同じ `group` の範囲の一覧は和集合でまとめ、まとめた結果をほかの一覧と積集合にする。
まとめる中に一覧のない範囲が一つでもあれば、まとめた結果は制限しない。
いま `group` を付けるのは `discord_role` だけである (5.4.2)。
和集合でも天井の一覧との積集合は取るので、狭い範囲が天井を越えることはない。

最後に、レジストリにあり、そのターンで作れたツール (`MakeTool::make` が Some、MCP はそのとき取れたもの) と積を取る。

一覧は1つの表に持つ。

```sql
CREATE TABLE IF NOT EXISTS tool_lists (
  scope_kind TEXT NOT NULL,
  scope_id INTEGER NOT NULL,
  tools TEXT NOT NULL,          -- JSON の名前の配列、名前の順。'[]' = 何も許さない
  PRIMARY KEY (scope_kind, scope_id)
);
-- 行がない範囲は制限しない。
```

#### 5.4.2 話者とロールの一覧

`speaker` の一覧はツールを絞るだけで、権限を上げる道にならない。
たとえば「荒らす人の発言のターンでは `web_fetch` を使わせない」は、その人の `speaker` の範囲に `web_fetch` を含まない一覧を置けば表せる。

ターンの入力の話者が複数いるとき (待ち合わせで複数の発言を1ターンにまとめたとき、話者の設計書 3.4) は、その全員の範囲が見える。
したがってツールは、全員の一覧の積集合になり、いちばん絞られた人に揃う。
一覧のない話者は制限しない。

ツールの一覧に見える話者は「このターンの入力の発言の印 (`mark`) に出る話者」とする。
記憶に見える話者 (記憶の行がある話者すべて、5.7.3) とは違う規則で、`visible` が `Use` を受けるのはこのためである。
記憶の規則をツールにも使うと、一度でも絞られた人がいれば、その人がいないターンでもずっと絞られる。
thread に過去に書いた全員 (`places::thread_speakers`) にしても同じことが起きる。
呼びかけた1人だけにすると、同じターンに入った別の人の発言でモデルにツールを使わせる道が残る。

ロールは、ツールを与えられるようにする (決定済み)。
チャンネル (thread の範囲) が許していても、話者のロールが許していなければ使えない。
一方、話者が複数のロールを持つときは、そのどれかが許せば使える。
つまり、種類の間と話者の間は積集合で、一人の話者が持つロールの間だけ和集合である。

`discord_role` の `visible` は、ツールの一覧では、話者が持つロールそれぞれに `group = 話者の番号` を付けて返す。
同じロールを二人が持てば、そのロールは二つの group に一度ずつ出る。
これで、話者ごとに「持つロールの一覧の和集合」が求まり、それを話者の間で積集合にする。
複数の話者がいるターンでは、いちばん権限の少ない人に揃う (話者の一覧と同じ向き)。
記憶とスキルでは `group` を付けない (和集合も積集合もなく、見える範囲を並べるだけだからである)。

たとえば「Moderator のロールの人だけに `image_generate` を許す」は、次のように表せる。

- thread の範囲の一覧に `image_generate` を入れる (天井)。
- `@everyone` のロール (Discord ではサーバーの全員が持ち、ID はサーバーの ID と同じ) に、`image_generate` を含まない一覧を置く。
- Moderator のロールに、`image_generate` を含む一覧を置く。

Moderator の人は二つのロールの和集合で `image_generate` を使え、ほかの人は `@everyone` だけなので使えない。
一覧のないロールを一つでも持てば、その話者のロールの和集合は制限しない。
このため、ロールで与える使い方をするときは `@everyone` に一覧を置くのが前提になる。
`@everyone` に一覧がなければ、ロールの一覧は誰も絞らない (ロールで絞りも与えもしない、いまの挙動のまま)。

いまの udamanami (棚卸しの H2、H8) に、ロールでツールを分ける機能はない (推測。棚卸しの文書に出てくるロールの扱いは、`jail` でロールを付け外しすることだけである。確かめ方: `udamanami/docs/migration-inventory.md` を読み直す)。

#### 5.4.3 キャッシュとターンごとの絞り込み

ツールの定義はリクエストの先頭に出るので、ターンごとに変えるとプロンプトのキャッシュが崩れる (thread の設計書 3.4.3)。
話者とロールは発言ごとに変わるので、定義と実行で一覧を分ける。

- **定義に出すツール**：話者のいない文脈 (`Turn::speakers` が空) で見える範囲の積集合。`speaker` と `discord_role` の見える ID の関数は、ツールの一覧では話者がいなければ何も返さないので、`all`、`thread`、`bot`、`project` の一覧だけが効く。thread の一覧が変わらない限り、定義は変わらない。
- **実行できるツール**：話者のいる文脈で見える範囲の積集合。定義にあって実行できないツールは `tools::Refused` で包み、呼ばれたら「このターンの発言者には使えない」と返す。

この分け方は、種類ごとの宣言を足さずに、見える ID の関数の結果だけで決まる。

#### 5.4.4 コマンド

一覧は core の組み込みコマンド `/tool` で変える。

```text
/tool                                   いま有効なツールと、どの範囲の一覧で絞られたか
/tool add web_fetch                     既定の範囲の一覧に足す
/tool remove bash                       既定の範囲の一覧から消す
/tool thread 42 add image_generate      範囲を明示する
/tool speaker 7 remove web_fetch
/tool all reset                         一覧をなくし、制限しない状態に戻す
```

- `add` で足せるのは、レジストリにある名前だけである (MCP はそのとき取れた名前)。知らない名前は、ある名前の一覧を添えて断る。thread の設計書 3.4.5 と同じ理由である。
- 一覧のない範囲に `add` すると、その名前だけの一覧ができる (ほかのツールはその範囲で許されなくなる)。答えにそう書く。
- 一覧のない範囲に `remove` すると、そのときレジストリにある名前すべての一覧を作ってから消す。
- `remove` で最後の1つを消すと空の一覧になる。制限しない状態に戻すのは `reset` だけである。
- 範囲の種類が登録されていなければ断る。scope_id が実在するかは確かめない。一覧は絞るだけなので、存在しない範囲の一覧は害にならず、`/tool` の表示で見つかる。
- 答えは打った thread に返し、モデルを呼ばず、thread にも入れない (いまの組み込みコマンドと同じ)。
- 一覧を変えたら、影響する thread の epoch を進める (thread の設計書 3.4.3 の `bump_epoch`)。`thread` の範囲ならその thread、それより広い範囲なら、その範囲が見える thread すべてである。`speaker` と `discord_role` は定義に効かない (5.4.3) ので、epoch を進めない。

thread の設計書の `+name` と `-name` の書き方は、`add` と `remove` に置き換える。

#### 5.4.5 既定の範囲

範囲を省いたときの既定は、ホストが文脈から埋める。
入口は二つで、どちらも「コマンドを実行するときに渡す文脈」で受け、`Platform` の trait には足さない。

```rust
pub struct CommandCx {
    pub thread_id: i64,
    /// 持ち主の発言か。入口の層かホストが決める。
    pub owner: bool,
    /// 範囲を省いた `/tool` の宛先。
    pub default_scope: ScopeRef,
}

/// ホストの画面から打たれたコマンド (ioti app の入力欄)。
pub async fn slash::submit(core: &Arc<Core>, cx: CommandCx, text: &str) -> anyhow::Result<Done>;
```

- **ホストの画面**：ioti app は `slash::submit` に `CommandCx` を渡す。既定の会話から打ったときの既定の範囲は、その thread か、そのボット (`("bot", id)`) のどちらかで、ioti app が決める。ボットの全部の会話に効かせたいなら `bot` を渡す。
- **入口の層を通る発言**：core の入口の層 (入口の設計の `platform::receive`) が組み込みコマンドを実行するとき、既定の範囲を振り分け先の thread にする。Discord のチャンネルならそのチャンネルの thread、持ち主の DM なら既定の会話の thread である。ioti-discord が別の既定を要するようになったら、そのとき入口の登録 (`platform::register`) の引数に足す。

`Platform` の trait に足さないのは、既定の範囲がコマンドを打った所で決まり、入口の種類では決まらないからである。

#### 5.4.6 実行の権限

`/tool` は持ち主だけが実行できる。
持ち主の判定は、いまの組み込みコマンドと同じ所が持つ。
入口の層を通る発言では、core の入口の層が、ioti-discord が渡す持ち主の一覧 (入口の設計の `Audience::owners`) と書き手を照らす。
ホストの画面から打ったものは、ホストが `CommandCx::owner` を `true` にして渡す (ioti app の画面を使うのは持ち主だけである)。
持ち主でない人の `/tool` は、ふつうの発言として会話に入る (話者の設計書 5.3)。

持ち主は、チャンネルの中から `all` や `bot` の一覧も変えられる。
持ち主の権限で打つコマンドで、`all` の一覧はどこから打っても全部の thread に効く、と答えに書く。

#### 5.4.7 初期値

新しい thread の一覧は、thread を作るホスト (または入口の crate) が決めて `thread` の範囲に書く。
core は初期の一覧を持たない。

- **ioti app の既定の会話**：書かない (制限しない)。いまの `["*"]` と同じになる。
- **ioti-discord のチャンネルの thread**：ioti-discord の定数 `CHANNEL_DEFAULT` を書く。中身は thread の設計書 3.4.4 の `tools::CHANNEL_DEFAULT` と同じ (`memory_add`、`memory_get`、`memory_remove`、`memory_search`、`memory_update`、`skill`、`web_fetch`、`web_search`)。`thread::ensure_channel` に初期の一覧を引数で渡す。
- **タスクと振り返りの thread**：書かない。これらのツールは ioti app のタスクの実行が組む (5.1)。

`bots.tools` と `tools_tasks_only` (ボットの設定のコーディングのツール) は、ioti app のボットの設定として残り、ツールの一覧には移さない。
タスクのツールにも、ボットの会話のツールにも、いまのまま `bots::bot_allows` が `for_turn` の後で効かせる。
S8 でボットのモジュールを ioti app に移すときも、この絞り方を一緒に移すだけで形は変えない。
一覧に書かない理由は、一覧が天井として効くため、チャンネルの会話が設定によらず持つ `web_search` と `web_fetch` (thread の設計書 4.5) まで消え、一覧を書いた後に登録したツールや MCP の名前も入らなくなって、挙動が変わるからである。

#### 5.4.8 U1 との関係

thread の設計書の U1 (`threads.tools` の列) はまだ実装されていない (事実、`main` の d5e4a09 時点で設計だけ)。
U1 は `threads.tools` の列を作らず、最初から `tool_lists` の表に `("thread", id)` の行として書く (決定済み)。
thread の設計書の `["*"]` は行を作らないこと (制限しない) に、そのほかの配列はその行の `tools` に当たる。
作業の thread (設計書の NULL) には行を作らない。
列を作ってから移す段階はないので、移し替えの規則は持たない。

### 5.5 ルーティン

ルーティンは core に置く。
宛先は `routines.bot_id` から `routines.thread_id` (宛先の thread) に変える。
thread は入口によらない宛先で、チャンネルの thread を指すようになっても (話者の設計書の P9) 形は変わらない。
いまの `bots::enqueue(core, bot_id, ..)` は `turns::enqueue(core, thread_id, ..)` になる。

結果は通知 (`notify::send`) でなく、イベント `CoreEvent::RoutineEnded { routine_id, thread_id, text, failed }` で出す。
ioti app はこれを受けて OS の通知にする (いまの `NotificationKind::RoutineResult`)。
udamanami は受けなくてよい。
チャンネルの thread が宛先なら、返事はその thread の返事として入口の層が送る。

`tools/routines.rs` の「自分のルーティン」は、「そのターンの thread を宛先にするルーティン」になる。
話者の設計書の P9 (実装済み) で、メインの会話ではこれに、同じ接続のチャンネルの会話 (`Setup::connection` の接続の `Setup::main_thread` がそのターンの thread であるもの) を宛先にするルーティンが加わった。道具の `channel` の引数で、チャンネルの住所を宛先に名指す (話者の設計書の P9 の節)。
利用者の DB の `routines` は 0 行で、移す行はない (1.6)。

### 5.6 ボットを core から外す

ボットの区別を持つのは ioti app だけである。
udamanami はボットが1つで、記憶とスキルは `all` で足りる。
core はボットを知らず、thread を単位に動く。

#### 5.6.1 ターンの設定

いまのターンは、ボットの行からモデル、役割、名前、役割の文、SOUL.md、作業ディレクトリを読む (`bots::run_turn`、`roles::for_bot`、`persona::read_soul(core, bot.id)`、`prefix::role_prompt`、事実)。
ボットを外すと、これを渡す口が要る。
ホストが一度だけ入れるフックにする。

```rust
pub trait Setup: Send + Sync {
    /// その thread のターンを何で走らせるか。
    fn turn(&self, core: &Core, thread_id: i64) -> anyhow::Result<TurnSetup>;
}

pub struct TurnSetup {
    pub name: String,            // 前置きの「You are ...」
    pub title: String,
    pub role_prompt: String,     // 前置きの system の節に core の基本の文のあとに足す (ioti app のタスクの使い方)
    pub model: String,
    pub roles: roles::Roles,     // いまの bots.model_roles
    pub soul: PathBuf,           // SOUL.md
    pub cwd: PathBuf,            // 作業ディレクトリ
}
```

ioti app はボットの行から作る。
udamanami は自分の設定から作る (SOUL.md は udamanami のデータの下に1つ)。
core のテストは固定の設定を入れる。
1つのボットのための既定の実装を core に置かないのは、それを使うのが udamanami だけだからである。

#### 5.6.2 仕分け

| いまのもの | 置き場所 | どうするか |
|---|---|---|
| `bots` の表 | app | ioti app のスキーマに移す。core の表は `bots` を外部キーで指さない |
| `bots.name`、`title`、`role_prompt`、`model`、`model_roles` | app | `TurnSetup` で core に渡す |
| `bots.avatar`、`avatar_subject`、`sort_order`、`unread`、`tools`、`tools_tasks_only` | app | アイコン、並び順、未読、タスクのツール |
| `bots.status` | 分ける | core は thread ごとの状態 (`idle`、`thinking`、`working`、`waiting`、`limited`) を持ち、`CoreEvent::ThreadStatus` で出す。ボットの状態 (サイドバーの印) は ioti app がそのボットの thread から集める |
| `bots.memory_consolidate_pending` | なくす | 統合の要否は範囲ごとに、固定表示の量と予算から都度求める (5.6.3) |
| `bots.thread_id` (既定の会話) | app | 既定の会話は ioti app の概念。ioti-discord が持ち主の DM を送る先は、接続ごとにホストが渡す (入口の設計の `Route::Main`) |
| `threads.bot_id` | app の列 | 6.2 の「ホストが core の表に足す列」にする。core のコードは読まない |
| `places.bot_id` | なくす | thread の設計書の U1 で places は threads の列になる。チャンネルの thread の一意性 (いまの `UNIQUE (bot_id, platform, channel_id)`) は `(platform, address)` にし、ioti-discord が `address` を接続ごとに区別できる形 (`<接続の番号>/<チャンネルの ID>`) で書く。core は `address` の中身を読まない (thread の設計書 3.3) |
| `memories.bot_id` | 範囲 | `("bot", id)` |
| `skills` の `bot` の範囲と `bots/<id>/skills` | app | `bot` の種類の `skill_dirs` が返す |
| SOUL.md (`bots/<id>/SOUL.md`) | 分ける | 読み書きと前置きへの出し方は core (`persona.rs`)。場所は `TurnSetup::soul` でホストが決める |
| 作業ディレクトリ (`bots/<id>`) | 分ける | 同じく `TurnSetup::cwd` |
| `routines.bot_id`、`queued_inputs.bot_id` | core | どちらも `thread_id` にする (5.5、送信待ちは thread ごとの列なので) |
| `requests.bot_id` | 範囲 | 5.9 |
| `tasks.bot_id`、`task_reports.bot_id`、`user_forms.bot_id`、`projects.bot_id`、`forget_jobs.bot_id` | app | ioti app の表のまま |
| Discord の `BotConfig` とトークン (`discord-bot-<id>`) | discord | 接続ごとの設定。接続の番号はホストが決める (ioti app はボットの id、udamanami は 1) |
| ボットの名簿の関数 (`create`、`get`、`list`、`reorder`、`update`、`delete`) | app | `delete` は ioti app が、タスクを止め、ioti-discord の接続を切り、`forget("bot", id)` を呼び、ボットの thread を消す (`thread::delete`) |
| ターンの実行 (`queue`、`run_turn`、`compact_between_turns`、`consolidate_between_turns`、`prewarm`、`cancel`、送信待ち) | core | `turns.rs`。鍵は thread_id |
| `action_check` (やると言ってやらなかった判定) | app | 判定はタスクの道具の名前で決まるので、ターンの後のフック (5.8) |
| 手紙 (`enqueue_letter`、`turn_chain`) | app | `bot_list`、`bot_message` とともに |
| `PLACE_TURNS` (1ボットでチャンネルのターンを同時に2つ) と P5 の「ボットの1日の費用の上限」 | 決める | 5.6.4 |

#### 5.6.3 統合

いまの統合 (`consolidate.rs`) は、ボットごとに、そのボットの固定表示の記憶を予算に収める (事実)。
ボットを外すと、単位は範囲になる。
統合は、記憶に見える範囲ごとに、固定表示の量がその範囲の予算の 80% を超えたら走る。
予算は種類ごとの設定 (いまの `memory::BUDGET_KEYS` を種類名で引く) にする。
統合を走らせる時期は、いまと同じくターンの合間と、しばらく動いていない時 (`queue_idle_consolidations`) で、対象はその thread で記憶に見える範囲である。
同じ範囲を二つの thread が同時に統合しないよう、範囲ごとに鍵をかける。

#### 5.6.4 ボットごとの上限

ボットを外すと、「ボットごと」に数えていた上限が二つ残る。
`PLACE_TURNS` (1ボットがチャンネルのターンを同時に2つまで) と、P5 の `bot_cost_per_day` (チャンネルのリクエストの1日の費用、`places::over` が `requests.bot_id` で数える、事実) である。
どちらも Core 全体の上限にする (決定済み)。
udamanami はボットが1つなので、Core 全体とボットごとは同じである。
ioti app で複数のボットを Discord につないだときは、上限を全ボットで分け合うことになるが、ioti app のチャンネルは持ち主の私的な使い方で、上限が要るのは公開の udamanami である。
ボットごとに数え直すには、core が thread のまとまり (ボット) を知る必要があり、この設計の原則に反する。

### 5.7 話者

#### 5.7.1 いまの台帳

話者の台帳 `speakers` (`id`、`platform`、`external_id`、`name`、`created_at`、`last_seen_at`、`UNIQUE (platform, external_id)`) は `core/schema/10_bots.sql` にあり、`memories.speaker_id` が外部キーで指している (事実)。
`events.speaker_id` は外部キーのない整数である (事実。`db.rs` の `ADDED_COLUMNS` で `INTEGER` として足した)。
core の中で台帳を読む所は次のとおりである (事実)。

| 所 | 使い方 | 台帳を ioti-discord に移したとき |
|---|---|---|
| `places::mark` | `<msg from="名前" speaker="s3" ...>`。名前は入口が渡し、番号は `speakers.id` | 変わらない。ioti-discord が番号と名前を渡す |
| `places::speakers_in`、`thread_speakers` | 印と `events.speaker_id` から番号を拾う | 変わらない (台帳を読まない) |
| `places::speaker_name`、`memory::speaker_label` | 番号から名前 | `speaker` の種類の `visible` が返す `label` を使う |
| `places::over` | 話者ごとの1時間の発言数 (`events.speaker_id` で数える) | 変わらない |
| `thread.rs` の発言の一覧 | `LEFT JOIN speakers` で名前をつけて画面に返す | 名前は ioti app の画面の側で ioti-discord に引く |
| `recall.rs` の話者のカード | 番号から記憶を引く | 範囲 `("speaker", id)` で引く |
| `memory::forget_speaker` | 話者の記憶とカードを消す | core の `forget("speaker", id)` になる |
| `forget.rs` | 台帳の名前を消す対象として調べる | 忘却は ioti app に移り、ioti-discord の表を読む |
| 話者の登録 | 入口の設計では core の入口の層が `Incoming` の書き手から登録する | ioti-discord が登録し、番号を `Incoming` に入れて渡す |

#### 5.7.2 台帳の持ち主

台帳の表ごと ioti-discord に移し、`speaker` の種類も ioti-discord が登録する (決定済み)。

台帳を書くのは Discord の入口だけで、5.7.1 のとおり core が台帳から要るのは名前だけで、それは入口が発言を渡すときと、種類の `visible` が返す `label` で足りる。
記憶の範囲を `scope_kind` と `scope_id` にすると `memories.speaker_id` の外部キーがなくなるので、core の表が台帳を指す所は残らない。
台帳を core に残して種類だけ ioti-discord が登録すると、core に「core のコードがどれも書かず、ioti-discord だけが書く表」が残る。
二つ目の入口ができて同じ人を入口の間で結びたくなったら、そのとき台帳を core に戻す。

thread の印 (`mark`) と `events.speaker_id` は core に残る。
複数の話者の会話を thread に記録するのは core の会話のモデルで、番号の出どころが入口であるだけだからである。
core にとって話者の番号は、入口が決める不透明な整数になる。

#### 5.7.3 見える話者

`speaker` の種類の `visible` は、記憶とツールの一覧で規則が違う (決定済み)。

- **記憶**：記憶の行がある話者すべて (`memories` の `scope_kind = 'speaker'` の `scope_id` の重複を除いたもの)。いまの `memory::scopes` の `speaker_scopes` (ボットが記憶を持つ話者すべて、事実) と同じで、その場にいない人の記憶も `memory_search` で読め、すでに記憶のある話者の記憶は `memory_update` と `memory_remove` で書き換えられる。
- **書き先** (`memory_add`)：見える話者より広く、話者の台帳に載っている話者ならだれでもよい (まだ記憶のない話者への最初の記憶も含む。いまのコードと同じ)。種類の `writable` が台帳で確かめる (5.3)。その場にいない話者への書き込みも通るので、持ち主がアプリの記憶の画面で見て消すことで対処する (話者の設計書 4.4)。見える範囲もツールの一覧の規則も、これでは変わらない。
- **ツールの一覧**：そのターンの入力に印 (`mark`) のある話者 (`Turn::speakers`)。理由は 5.4.2。

いまとの違いは、記憶の行がボットごとでなくなることだけである。
ioti app では、ボットの別なく話者の記憶がすべて見える (5.3)。
udamanami はボットが1つなので、いまと同じになる。

`memories` は core の表なので、ioti-discord の `visible` は core の記憶の関数 (`memory::scope_ids(core, "speaker")`、新しく足す) で引く。
ioti-discord が core の表を SQL で直接読むことはしない。

#### 5.7.4 Discord のロール

`discord_role` の種類の scope_id は Discord のロール ID、見える ID は、ターンの入力の話者が持つロールの ID である。
発言の `Incoming` に書き手のロールの ID を足す (ioti-discord が gateway の `member.roles` から入れる)。
ロールの一覧は発言ごとに変わりうるので、見える ID は発言のたびに入口が渡すものを使い、台帳には持たない。

メンバーがロールを失ったときは何もしない。
次の発言からそのロールが見えなくなるだけで、ロールの範囲の記憶もツールの一覧も残る。
ロールが消されたとき (gateway の `GUILD_ROLE_DELETE`) は、ioti-discord が `forget("discord_role", id)` を呼ぶ。

種類名は `discord_role` にする (決定済み)。
ioti にはすでにモデルの役割 (`roles.rs`、`bots.model_roles`、`tasks.role`、値は `default`、`smol`、`slow` など) が `role` という名前である。
範囲の種類名は DB の値 (`scope_kind`)、`/tool` の引数、記憶のツールの `scope.kind` に出るので、`role` にすると `tasks.role` と同じ綴りの値が別の意味で DB に並び、検索でも見分けがつかない。
`discord_role` は新しい用語ではなく、Discord の「ロール」をそのまま入口の名前で限ったものである。
ほかの種類名 (`all`、`thread`、`bot`、`project`、`speaker`) は入口によらない概念なので接頭辞をつけないが、ロールは Discord の機能で、入口によって意味が違う (Slack にはロールがない)。

#### 5.7.5 ID の幅

Discord の ID (Snowflake) は 64 ビットの符号なし整数で、上位 42 ビットが 2015-01-01 からのミリ秒である。
最上位のビットが立つのは 2^41 ミリ秒 (約 69.7 年) を過ぎてからで、2084 年ごろまでは i64 (SQLite の INTEGER) の正の範囲に収まる (推測。Discord の文書の Snowflake の形から計算した)。
`scope_id` は i64 のまま使い、u64 から i64 への変換は ioti-discord に置く (`i64::try_from`。収まらない値は範囲にせず、ログに出して捨てる)。
core はロール ID の中身を知らない。

### 5.8 フックとイベント

core から ioti app を呼んでいた所 (1.2) を、フックとイベントに置き換える。

```rust
/// ホストが一度だけ入れる。どのメソッドも何もしないのが既定。
pub trait TurnHooks: Send + Sync {
    /// ターンの前に足す note (いまの forms::discord_hint)。
    fn before_turn(&self, core: &Arc<Core>, turn: &Turn<'_>) -> Option<String> { None }
    /// ターンの後。Some を返すと、その文を system input にしてもう1ステップ走らせる (いまの action_check)。
    fn after_turn<'a>(&'a self, core: &'a Arc<Core>, turn: &'a Turn<'a>, messages: &'a [Message])
        -> BoxFuture<'a, Option<String>> { Box::pin(async { None }) }
    /// ターンの合間 (いまの skills_curate::idle)。
    fn between_turns<'a>(&'a self, core: &'a Arc<Core>, thread_id: i64) -> BoxFuture<'a, ()> { Box::pin(async {}) }
    /// スキルの名前が変わった (いまの tasks::skill_renamed)。改名と同じ流れの中で同期に呼ぶ。
    fn skill_renamed(&self, core: &Core, skill: &skills::Skill, old: &str) {}
}
```

| いまの呼び出し | 置き換え |
|---|---|
| `bots::delete` の `tasks::abort_bot`、`discord::forget_bot` | ボットを消すのは ioti app になるので、ioti app が自分で呼ぶ (5.6.2) |
| `bots::start` の `reports::post_missing_cards` | ioti app の起動で呼ぶ |
| `run_turn` の `unread::reply_ended`、`notify::refresh_badge` | `CoreEvent::TurnEnded { thread_id, answer, failed, tools_called }` を ioti app が購読する |
| `run_turn` の `discord::turn_ended`、`in_discord` | 入口の設計の `platform::turn_ended`、`platform::away` (P6c) |
| `run_turn` の `forms::discord_hint` | `TurnHooks::before_turn` |
| `run_turn` の `action_check` | `TurnHooks::after_turn` |
| `curate_between_turns` | `TurnHooks::between_turns` |
| `skills/rename.rs` の `tasks::skill_renamed` | `TurnHooks::skill_renamed`。イベントにしないのは、まだ始まっていないタスクが改名の前の名前で始まらないよう、改名と同じ流れで直すためである |
| `limits.rs` の `notify::limit_wait` | `CoreEvent::LimitWait` (いまもある) を ioti app が購読する |
| `routines.rs` の `notify::send` | `CoreEvent::RoutineEnded` (5.5) |
| `projects::register` の `notify::project_registered` | ioti app の中の呼び出しになる |
| 前置きの役割の文 (`prefix::role_prompt` のタスクと報告の説明) | `TurnSetup::role_prompt` |
| `prefix::for_task` | ioti app。core の `prefix::frozen` を使う |

`CoreEvent` の列挙は、core のイベント (`Stream`、`ThreadChanged`、`ThreadStatus`、`QueueChanged`、`TurnEnded`、`RoutineEnded`、`QuotaChanged`、`LimitWait`) だけにする。
タスク、報告、フォーム、未読、バッジ、忘却、Discord の接続のイベント (`TaskChanged`、`ReportChanged`、`FormChanged`、`BotUnread`、`Badge`、`ForgetChanged`、`DiscordChanged`、`BotChanged`、`Notification`) は、`CoreEvent::Host(serde_json::Value)` に包んで同じバスに流す。
ioti app はバスの全部を webview に `core-event` として送っている (事実、`events.rs` の見出し) ので、バスを一つに保てば送る所は変わらない。
`Host` の値を、`#[serde(untagged)]` で中身の JSON (`{"type": "task_changed", ...}`) のまま出せば、webview が受ける形も変わらない (推測。serde は内部タグの列挙の最後の変種に `untagged` をつけられる。確かめ方: いまの各変種の JSON と包んだ後の JSON を比べるテスト)。
`Notification` と `NotificationKind` は ioti app の型になる。

バッジ (開いたフォームの数と未読の和、いまの `notify::refresh_badge`) は ioti app の中で数える。
core は数えない。

### 5.9 統計

記録は core に残す。
エージェントのループが記録し (`agent.rs` が `stats::record_request` と `record_tool` を呼ぶ、事実)、利用上限の待ち (`limits.rs`) と振り返りの費用の関門が残量 (`stats::quota`) を読むからである。
`requests`、`tool_calls`、`quota_snapshots`、`rate_limit_snapshots`、`memory_ops` の表は core のスキーマに置く。
画面の問い合わせ (`overview`、`time_series`、`breakdown`、`project_compare`、`leaderboard`、`cache_diagnostics`、`provider_health`、`memory` など)、予算 (`budgets`)、CSV と OTLP の送り出しは ioti app に移す。

`requests.bot_id` と `requests.project_id` は、`requests.scope_kind` と `requests.scope_id` にする。
`Attribution` は `thread_kind`、`thread_id`、`scope: Option<ScopeRef>` を持ち、`scope` は「そのリクエストが何の範囲の仕事か」である。
記憶の統合なら統合した範囲、プロジェクトのタスクなら `("project", id)`、ボットの会話なら None (ボットは thread から引ける) を入れる。
ioti app の統計の画面は、ボットを `threads.bot_id` (6.2 の ioti app の列) とタスクの `tasks.bot_id` から、範囲が `bot` の行はその番号から求め、プロジェクトは範囲が `project` の行から求める。
`thread_id` が NULL の行 (記憶の 1,122 行、画像の 22 行、1.6) は、移すときに `bot_id` を `("bot", id)` の範囲に入れるので、ボットは失われない。

`requests.thread_kind` (`bot`、`task`、`forget`、`compaction`、`memory`、`image`、`skill`、`channel`) は文字列の札のまま残す。
`task`、`forget`、`skill` は ioti app が自分の `Attribution` に入れる値で、core は意味を読まない。

## 6. DB のスキーマ

### 6.1 持ち主

DB は一つのファイル (`harness.db`) を、core と ホストのスキーマで共有する。

| 持ち主 | 表 |
|---|---|
| core | `settings`、`threads` (U1 の形)、`events`、`events_fts`、`prefix_snapshots`、`memories`、`memories_fts`、`memory_triggers`、`journal`、`limit_waits`、`routines`、`queued_inputs`、`tool_lists`、`skills`、`skill_reads`、`skill_events`、`skill_versions`、`skill_aliases`、`requests`、`tool_calls`、`quota_snapshots`、`rate_limit_snapshots`、`memory_ops` |
| ioti-discord | `speakers`、`discord_state` (入口の設計の、渡した発言の印) |
| ioti app | `bots`、`tasks`、`task_deps`、`task_reports`、`user_forms`、`projects`、`project_hooks`、`task_turns`、`skill_reviews`、`skill_feedback`、`notification_log`、`forget_jobs`、`forget_audit` |

`places` は U1 で `threads` に入って消える。
`skill_feedback`、`task_turns`、`skill_reviews` は、スキルを指すがタスクから生まれるものなので ioti app に置く (ioti app の表から core の表への外部キーは向きどおりである)。
`core/schema/` のファイルは持ち主ごとに分ける。
core に残すのは `00_core.sql` と、いまの `10_bots.sql`、`30_stats.sql`、`50_skills.sql` のうち core の表の部分である。
`QUEUED_INPUTS` (`db.rs` の中にあり、ponytail の印で schema に移すとしているもの) も core のファイルに移す。

### 6.2 共有のしかた

```rust
/// crate ごとのスキーマ。Core::open が core のものに続けて、渡された順に一つのトランザクションで当てる。
pub struct Schema {
    pub name: &'static str,
    /// 移行のトランザクションの前に、外部キーを切って走らせるもの (いまの m16_set_aside など)。
    pub before: fn(&Connection) -> anyhow::Result<()>,
    pub sql: &'static [&'static str],
    /// 作ったあとに足す列 (いまの ADDED_COLUMNS と同じ。表は別の crate のものでもよい)。
    pub added_columns: &'static [(&'static str, &'static str, &'static str)],
    pub migrate: fn(&Connection) -> anyhow::Result<()>,
}

Core::open(data_dir, llm, catalog, auth, rt, setup, &[&ioti_discord::SCHEMA, &app::SCHEMA])
```

- core のスキーマが先に当たり、ホストのスキーマはその後に、ホストが渡した順に当たる。依存の向きと同じ順になる。
- 一つの接続 (`Db`) を全員で使う。いまの `Db` の一つの接続とミューテックスのままである。
- 外部キーは、ホストの表から core の表へ、またはホストの表から同じホストの表へだけ張る。core の表から外へは張らない。core のテストは core のスキーマだけで DB を開くので、外へ張れば INSERT で落ちる (1.5)。
- ホストは core の表に列を足してよい (`added_columns`)。core のコードはその列を読まない。core のテストの DB にはその列がないので、読めば SQL が落ちる。`threads.bot_id` がこれに当たる。いまの利用者の DB では列がすでにあり (`bots` を指す外部キーつき)、ボットを消すと thread が連鎖で消える挙動もそのまま残る。新しく作る ioti app の DB には、`ALTER TABLE threads ADD COLUMN bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE` で足す (既定が NULL の列なので SQLite は外部キーつきの ADD COLUMN を受ける)。udamanami の DB にはこの列がない。
- 過去の移行 (M12 の報告、M16 の issue の除去、`roles::migrate_legacy`、`drop_draft_reports`) は ioti app の `before` と `migrate` に移す。これらの DB を持つのは ioti app の利用者だけである。core に残す移行は、core の表の形を変えるもの (`memories_v2`、trigram、6.3) だけである。

### 6.3 列の移し替え

core の表から ioti app と ioti-discord の表への外部キー (1.5) は、列を消すか形を変えるので、表の作り直しが要る。
SQLite は外部キーと CHECK を ALTER で外せないからである。
作り直しは SQLite の文書の 12 の手順に従う。
外部キーを切り、新しい表を別の名前で作り、行を写し、古い表を消し、新しい表を元の名前に改める。
古い表を先に別の名前へ改める方法 (いまの `memories_v2_prepare` の `ALTER TABLE memories RENAME TO memories_v1`) は、そのままでは使わない。
SQLite 3.26 から、親の表を改名すると、ほかの表の外部キーがその新しい名前を指すように書き換わるからである (`legacy_alter_table` が OFF のとき)。
`memory_triggers.memory_id` が `memories` を指しているので、`memories` を先に改名すると、`memory_triggers` が古い表を指したままになる。
S4 の実装は、`m16_set_aside` と U1 と同じく、外部キーを切り `legacy_alter_table` を ON にした一つのトランザクションで古い表を `<表>_s3` に改め (`s4_set_aside`)、新しい表を元の名前で作って写し、古い表を消す (`s4_copy`)。`legacy_alter_table` が ON なら、ほかの表の外部キーは書き換わらず元の名前を指したままになる。テストは、移行の後に `_s3` を含む表と SQL が残っていないことを確かめる。

| 表 | 変え方 | 行の写し方 |
|---|---|---|
| `memories` | `bot_id`、`project_id`、`speaker_id` をやめ、`scope_kind TEXT NOT NULL`、`scope_id INTEGER NOT NULL` を足す。索引を `(scope_kind, scope_id, visibility)` に。`memories_fts` の外部内容の表と三つのトリガーを作り直す | `speaker_id` あり → `('speaker', speaker_id)`。`project_id` あり → `('project', project_id)`。それ以外 → `('bot', bot_id)`。id はそのまま (thread と要約に引かれている) |
| `memory_triggers` | `target_kind` の CHECK (`'task','memory'`) を外す。`task` は ioti app が発火させる値になる | そのまま |
| `skills` | `scope_kind` の CHECK と、`archive_reason` の `project_removed` を外し `scope_removed` を足す。`scope_id` を NOT NULL にし、`all` は 0。`created_task` の外部キーを外し、`created_by_kind TEXT`、`created_by_id INTEGER` にする | `scope_id` が NULL → 0。`archive_reason` の `project_removed` → `scope_removed`。`created_task` あり → `('task', created_task)` |
| `skill_events` | `actor` の CHECK (`'review','curator','user','bot'`) を外す。`task_id` の外部キーを外し、`origin_kind TEXT`、`origin_id INTEGER` にする | `task_id` あり → `('task', task_id)` |
| `routines` | `bot_id` を `thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE` に | `bots.thread_id` を引いて写す (いまは 0 行) |
| `queued_inputs` | 同じく `thread_id` に | 同じ |
| `requests` | `scope_kind TEXT`、`scope_id INTEGER` を足し、`bot_id` と `project_id` を消す。外部キーがないので作り直しは要らない (ADD COLUMN、UPDATE、DROP COLUMN) | `thread_id` が NULL で `bot_id` あり (画像の要求。タスクの中で作った画像も) → `('bot', bot_id)`。それ以外で `project_id` あり → `('project', project_id)`。それ以外で `bot_id` あり → `('bot', bot_id)` (ボットの会話の行も含む)。統計のボットの軸は、範囲がボットならその id、そうでなければ要求の thread を持つボット (`threads.bot_id`) から引く |

`skills` を作り直すと、`skill_reads`、`skill_events`、`skill_versions`、`skill_feedback`、`skill_aliases` が `skills(id)` を指しているので、`skills` を最後に元の名前へ改めるまで外部キーを切っておく。
`skill_events` の作り直しはいまの `skill_events_v2_set_aside` と `skill_events_v2_copy` に前例がある。

`skill_events.origin_kind` と `skills.created_by_kind` は範囲ではなく「どの仕事から生まれたか」の札で、範囲の種類のレジストリには載せない。
ioti app の振り返りと整理が `task` を入れ、core は表示のために返すだけである。
これに合わせて、スキルの書き手 (`skills::Actor`) は `User`、`Bot` (いまの `Bot(i64)` を、そのターンの thread と範囲に)、`Host { actor: &'static str, origin: Option<(&'static str, i64)>, may_write: Vec<ScopeRef> }` の三つにする。
いまの `Review { bot, task, project }` と `Curator { round }` は、ioti app が `Host` で作る。

### 6.4 実の DB での確かめ

`db.rs` にはすでに、実の DB の写しを移行する無視つきのテスト (`migrates_a_real_copy`、`HARNESS_DB_COPY=/tmp/copy.db cargo test --workspace -- --ignored real_copy`) がある (事実)。
写しは `sqlite3 'file:<data dir>/harness.db?mode=ro' "VACUUM INTO '/tmp/copy.db'"` で作る。
6.3 の段 (7 章の S4) で、このテストに次を足して、利用者の DB の写しで流す。

- 移行の前後で、`memories` の行の数が同じで、`(bot_id, project_id, speaker_id)` の組ごとの数が `(scope_kind, scope_id)` の組ごとの数に一対一で写っている。
- `memories_fts` の検索の数が、移行の前と同じ (いまのテストの「埋め込み」の確かめと同じ)。
- `skills` の `scope_kind` ごとの数 (設計を書いたときは `all` 18、`bot` 3、`project` 19)、`created_by_kind = 'task'` の数 (12)、`skill_events` の `origin_kind = 'task'` の数 (38) が、移行の前の数と同じ。
- `requests` の `scope_kind = 'project'` の数が、移行の前の `project_id` のある行のうち `thread_id` のある行の数と同じで、`thread_id` のない行にすべて `scope_kind = 'bot'` が入っている。
- `pragma_foreign_key_check` が 0 件、`PRAGMA integrity_check` が `ok`。
- 2回目の `Db::open` が何も変えない (いまのテストと同じく2回回す)。

P4 より後の DB (`memories.speaker_id` がある) は利用者の手元にまだないので、`speaker_id` のある行の写しは、テスト用の DB (`testdata/`) を P4 の形で作って確かめる。

S4 で流した結果 (2026年11月28日の写し) は次のとおりである。

| 確かめ | 移行の前 | 移行の後 |
|---|---|---|
| `memories` | 551 行、すべて `bot_id` あり (`project_id`、`speaker_id` は 0) | 551 行、すべて `bot` の範囲で id は 6 通り |
| `memories_fts` の `the` の検索 | 46 件 | 46 件 |
| `skills` の範囲 | `all` 18、`bot` 4、`project` 21 | 同じ |
| タスクから生まれたスキル | `created_task` 15 | `created_by_kind = 'task'` 15 |
| タスクから出たスキルの出来事 | `task_id` 51 | `origin_kind = 'task'` 51 |
| `requests` (写しを取り直して確かめた) | 23,117 行、`project_id` あり 17,240、`thread_id` なし 1,282 (うち `project_id` あり 6) | `project` 17,234、`bot` 5,883、範囲なし 0 |
| `routines`、`queued_inputs` | 0、0 | 0、0 |
| `pragma_foreign_key_check`、`integrity_check` | | 0 件、`ok` |

2回目の `Db::open` で表の行の数が変わらないことと、ボットごとの記憶とスキル、プロジェクトのタスクのスキルの見え方が移行の前と同じことも、同じテストで確かめた。
`speaker_id` のある行は、P4 の形のテスト用の DB (`testdata/schema_s3.sql` と `s3_db`) で確かめる (`s4_moves_the_columns_and_keeps_the_rows`、途中で落ちたあとの再開、2回目の移行)。

## 7. 移行の順序

各段で、ioti-core の `cargo test --workspace` と、ioti app の `cargo test` と `cargo build` が通ることを条件にする。
ioti app は ioti-core を隣のチェックアウトのパスで使っている (事実、my-harness の `Cargo.toml` の `harness-core = { path = "../ioti-core/core" }`) ので、core の公開の名前が変わる段は、ioti app の追従のコミットと組で入れる。

thread の設計書の U1 と U2 (`threads` の作り直しと、ツールの一覧のコマンド)、入口の設計の P6c と P6d との順序は次のとおりである。
U1 は `bots.rs`、`places.rs`、`thread.rs`、`db.rs` を書き換え、この設計の S1 から S5 も同じファイルに触れるので、同時には走らせない。
U1 を先に入れ、そのときに 5.4.8 のとおり `threads.tools` でなく `tool_lists` で作る (決定済み)。これが作り直しの回数がいちばん少ない。

- **S0 名前を変える**：`router` を `ioti-router` (`ioti_router`)、`harness-core` を `ioti-core` (`ioti_core`) に改める。ディレクトリ (`router/`、`core/`) は変えない。ioti app は `Cargo.toml` の依存の名前と、`use core_lib::` と `router::` を書き換える。コードの意味は変えない。
- **S1 ioti-web を分ける** (済み)：`core/src/web/` を `web/` の crate に移し、`WebEnv` の `db` を設定を引く関数 (`settings`) とキャッシュのディレクトリ (`cache_dir`) にし、`ToolCx::web` を `ToolCx::model` (呼び出した thread のモデル、`agent::run` が `LoopParams::model` から入れる) にした。パッケージ名は S0 の前なので `router` に揃えて `web` にした。テストは web の crate に一緒に移った。web のツールは core に残り、作るときに `Core` を持つ (`coding_tools`、`read_only_tools`、`channel_web_tools` が `core` を受ける)。呼ばれるたびに、持っている `Core` と `ToolCx::model` から `web::WebEnv` を組む (`tools::web_env`)。`init_x_search` は `Core::open` から `WebSearch::new` に移り、プロセスで最初に `web_search` を作るときに X の検索を説明に載せるかを一度だけ決める。`Bot.tools` に選べる名前 (`tools::names`) は `Core` なしで呼ばれるので、名前を並べて持ち、`configured` の名前と一致することをテストで確かめる。移行用の `core/src/web.rs` は消し、`discord/` も `web::` を直接使う。ioti app は `ToolCx` も web のツールを作る関数も使っておらず、変更なしでコンパイルできる。
- **S2 ツールのレジストリ** (済み)：`tools/registry.rs` に `ToolRegistry`、`MakeTool`、`ToolSource`、`Turn` を足し、`Core` が `tools` の項目として持つ。`Core::open` (と `open_in_memory`) が `tools::register_base` (5.2 の基本ツールと、MCP の `mcp_config::Servers`) と `tools::register_app` (タスク、`report`、`ask_user`、プロジェクト、手紙のツール。S8 で ioti app に移る) を呼ぶ。集める関数 (`coding_tools`、`configured`、`channel_web_tools`、`read_only_tools`、`memory_tools`、`channel_memory_tools`、`task_tools`、`letter_tools`、`project_tools`、`routine_tools`) は消した。ボットの会話のツールは、レジストリのツールをボットの設定で絞ったものになる。5.1 の形から次の点を変えた。
  - `Turn` は `thread_id`、`bot_id`、`channel` だけを持つ。`bot_id` は `TurnSetup` (5.6.1) が入る S3 までの代わりで、`speakers` は使う S5 で、`cwd` は作るときに使うツールが出たときに足す。
  - `for_turn` は登録したツールだけを同期で作る。出どころのツールは別の `from_sources` (非同期) で引く。会話は前置きを作る前にツールを決め、MCP のサーバーにはモデルを呼ぶと決まってから、取り消しを待ちながら問い合わせるからである。`allowed` は S5 の `Allowed` が入るまで thread の一覧 (`Option<&[String]>`) である。
  - 一覧が登録した名前しか持たないときは出どころに問い合わせない。いままでの「`__` を含む名前がなければ問い合わせない」を、MCP の名前の形に頼らない形にした。
  - ボットの設定 (`Bot.tools` と `tools_tasks_only`) は作り方の中でなく、`bots::bot_allows` が `for_turn` の後で効かせる。チャンネルを持つ thread の `web_search` と `web_fetch` は設定によらず残す。5.4.7 の `("bot", id)` の一覧に移すのは S5 である。
  - 手紙のツールはチャンネルを持つ thread でも作る (いまの挙動のまま。5.1 の例のように出さなくするのは挙動の変更なので、この段ではしない)。`bash` は箱の設定に従う版 (`ConfiguredBash`)、`web_fetch` と記憶のツールは `Turn::channel` を見て公開版とチャンネル版を選ぶ。
  - タスクのツールは、コーディングのツールを `ToolRegistry::make` で名前から引き、サブエージェントと振り返りのツールと合わせて組む (5.1 のとおり、後者はレジストリに載せない)。タスクの MCP と vault は `mcp_config::configured` を直接呼ぶまま。
  - `Bot.tools` に選べる名前 (`tools::names`) は ioti app が使うので残し、どれも登録されていることをテストで確かめる。`ToolRegistry::names` は登録した名前と出どころの名前を返す。
  ボットの会話と、タスクのツールの組は、変更前のコード (765334f) が書いた `testdata/s2_tools_golden.json` (ボットの設定5通りと会話5通り) と `testdata/s2_task_tools_golden.json` の名前と `prefix::tools_hash` に一致することをテストで確かめる。U1 の `u1_golden` も一致したまま。ioti app は消した関数をどれも使っておらず (使うのは `tools::names`、`tools::image::read_output`、`tools::letters::MAX_KEY` の注記だけ)、変更なしでコンパイルできる。
- **S3 フックとイベント** (済み)：`core/src/hooks.rs` に `TurnSetup`、`Setup`、`TurnHooks`、`AfterTurn` を足し、`Core` が一度だけ入れる欄として持つ (`Core::set_setup`、`set_hooks`。二度目はエラー。`Core::turn_setup`、`hooks` で引き、フックを入れていなければ何もしない)。`CoreEvent` に `ThreadStatus`、`TurnEnded`、`RoutineEnded`、`Host` を足した。ioti app の側は `core/src/app.rs` に集め、`Core::open` (と `open_in_memory`) が `app::register` で、アプリのツール (`tools::register_app`)、ボットの行から作る `Setup`、`TurnHooks`、イベントの購読を入れる。S8 で `app.rs` ごと src-tauri に移る。ターンの側 (`bots.rs` の `runtime` より下、`prefix.rs`、`agent.rs`、`limits.rs`、`routines.rs`、`skills/rename.rs`、`hooks.rs`) から、タスク、報告、フォーム、通知、未読、スキルの整理の名前が消えた。残る名前は、core に残る `stats` の記録と残量 (5.9) と、P6c で入口の層に移る `discord` と、下の `bots` である。ioti app は変更なしでコンパイルでき、テストも通る。
  - `TurnHooks::before_turn` は、5.8 の形に `origins` (そのターンの人の発言の出どころ、`human` と `discord`) を足し、入力を記録する前に呼ぶ。Discord に移ったかは、記録の前の最後の出どころとこのターンの出どころで決まるからである。返した文は `<system-input>` に包んでターンの system input に足す (いまの `forms::discord_hint` と同じ)。既定の会話だけに出す判定もフックの側にある。
  - `TurnHooks::after_turn` は、`messages` の代わりに `AfterTurn` (履歴、ターンの始まり、止まり方、人の発言で始まったか、ターンのモデル、取り消し) を受ける。やると言ってやらなかった判定の条件 (人の発言で始まり、チャンネルがなく、`Stop` で終わり、提出のツールが成功していない) と判定の問い合わせはフックの側に移した。返した文は包まずにそのまま system input として足す。いまの文を1バイトも変えないためである。
  - `TurnHooks::between_turns` は、5分ごとの見回りが、1時間動いていない (`consolidate::IDLE_MS`) ボットの既定の会話に毎回送り、そのボットの記憶の仕事の鍵 (`Lane::maint`) を持って呼ぶ。スキルの整理が今やる頃か (`skills_curate::due`) と、同時に一つだけ走らせることはアプリの側で決める。いままでは整理が「並びの最初の暇なボット」だけに回ったが、いまは同じ見回りで暇なボットが複数あれば、最初に整理を始めたボットのモデルで合わせる。整理は全ボットのスキルを一度に見るので、対象は変わらない。
  - `TurnHooks::skill_renamed` は改名の流れの中で同期に呼ぶ (`tasks::skill_renamed`)。
  - `CoreEvent::TurnEnded` は設計の項目 (`thread_id`、`answer`、`failed`、`tools_called`) に `aborted` と `awaited` (返事を待つ者がいた、いまはルーティン) を足した。未読と通知の条件 (止めたターンは数えない、ルーティンが待つターンは通知しない) に要るからである。モデルを呼んで終わったターンで、チャンネルのものも含めて出す。モデルを呼ばずに終わったターンと、途中のエラーで落ちたターンでは出さない (いまの未読と同じ)。未読と通知はアプリの購読が既定の会話のものだけ数える。ターンは通知を送り終えるのを待たなくなった。
  - `CoreEvent::ThreadStatus` は、会話の列の状態が変わるたびにすべての会話で出す。`bots.status` への書き込みと `BotStatus`、`ChannelStatus` は、アプリの購読が `ThreadStatus` から作る。どちらも ioti app と画面が使うので S8 まで残す。列の最初の状態は `bots.status` を読まずに `idle` にした。起動の `bots::start` が全ボットを `idle` に戻すので同じである。
  - `CoreEvent::LimitWait` に `started` (その待ちが今始まった、更新でも前回の残りでもない) を足した。いままで `limits::enter` が一度だけ送っていた通知を、アプリの購読がこの印で一度だけ送る。中身は `limits::get` で行から読む。
  - `CoreEvent::RoutineEnded` の `thread_id` は、`routines` がまだ `bot_id` を持つので、そのボットの既定の会話にした (ボットがなければ 0)。`text` はいまの通知の本文 (`last_result`)、`failed` は返事が来なかったとき (始まらない、途中で終わった、30分で終わらない)。通知の題に要るボットの名前はアプリが thread から引く。
  - `CoreEvent::Host` は `#[serde(untagged)]` の最後の変種で、中身の JSON のまま出て、知らない `type` は `Host` として読み戻る (テストで確かめた)。ただしこの段では、既存のアプリのイベント (`TaskChanged`、`Notification`、`Badge` など) を `Host` に包まない。ioti app が `CoreEvent::Notification`、`Badge`、`BotChanged` を名前で使っているので、包むのは ioti app を付け替える S8 である。
  - `Setup` の実装はボットの行から作る。前置きの `system` の節は「You are {name}, {title}」、チャンネルがあれば core のチャンネルの文、そのあとに `TurnSetup::role_prompt` の順に並べる。持ち主との会話の文 (いままでの `prefix::role_prompt`。続く会話であること、記憶、SOUL.md と USER.md、手紙、タスクと報告の使い方) は丸ごと ioti app の `role_prompt` (`bots::role_prompt`) に入れた。この文はボットの設定 (`tools_tasks_only`) で変わり、手紙とタスクにも触れるので、core の分だけを切り出すと前置きの文字が変わるからである。ゴールデン (`u1_golden`、`s2_golden`) は一致したまま。ターンのモデル、役割、SOUL.md、作業ディレクトリも `TurnSetup` から読む。`prefix::for_task` と `project_rules` は `tasks.rs` に移した。
  - `bots::start` (ioti app が呼ぶので名前を残す) は、状態を `idle` に戻すことと `reports::post_missing_cards` をアプリの側で行い、ターンの起動 (`start_turns`) を呼ぶ。`bots::delete` は名簿の関数なので、`tasks::abort_bot` などを呼んだまま S8 で ioti app に移る。
  - ターンの側にはまだ `bots` の名前が残る。列の鍵がボットであること、既定の会話、ツールの設定 (`bot_allows`)、送信待ち (`queued_inputs.bot_id`)、ボットの一覧 (起動と見回り)、記憶と想起の範囲 (`bot_id`) である。範囲と `queued_inputs` は S4、ツールの設定は S5、残りはボットの名簿を出す S8 で消え、そのとき `bots.rs` の `runtime` から下が `turns.rs` になる。`tools::Turn::bot_id` も S4 まで残す。
  - 1.2 のうちこの段で置き換えないもの：`skills.rs` と `skills/write.rs` のプロジェクト (S4 の範囲の種類)、`skills/judge.rs` (app に移る)、`skills/history.rs` と `skills/stash.rs` の `skills_curate` (スキルの側で、S8)、`memory.rs` の `led_projects` (S4)、`mcp_config.rs` の vault (S8)、`db.rs` の過去の移行 (S6)、`i18n.rs` (S8)、`forms.rs`、`bot_icon.rs`、`tools/reports.rs` の `discord` (P6c)。
  - `Core::open` が `HOME` を作る前に渡すようにした (アプリの購読が `Core` の弱い参照を持つので、作ったあとに `Arc::get_mut` で書き換えられない)。
- **S4 範囲の種類のレジストリと列の移し替え** (済み)：`ScopeKind` を足し、`all` と `thread` を core が、`bot` と `project` をまだ core の中にある ioti app のモジュールが登録する。`memories`、`skills`、`skill_events`、`memory_triggers`、`routines`、`queued_inputs`、`requests` を 6.3 のとおり移し、記憶のツールの `project_id` を `scope` にする。6.4 の確かめを実の DB の写しで流す。
  - `core/src/scopes.rs` に `ScopeRef`、`ScopeKind`、`ScopeKinds`、`Use`、`Visible`、`Section` と、`visible`、`section`、`forget` を足し、`Core` が `scopes` の項目として持つ。`Core::with_db` が `register_base` で `all` (順序 20) と `thread` (順序 50、ツールの一覧だけ) を、`app::register` が `bot` (順序 10、`bots.rs`)、`project` (順序 30、`projects.rs`)、`speaker` (順序 40、`channel.rs`) を登録する。`speaker` は S7 で ioti-discord に移るまで `channel.rs` に置く。
  - `ScopeRef` は `{"kind": "bot", "id": 3}` の JSON で出し入れする。行や画面から読んだ種類名は、プロセスの間だけ残す名前の表 (`intern`) で `&'static str` にする。
  - 5.3 の trait から変えた所が三つある。`skill_dirs(core, id, turn)` は、発見のときに種類の全部の範囲のディレクトリを返す `skill_roots(core)` にした。ターンで読む worktree の版 (`skills::thread_tree`) は移さず、いまの所に残した。`memory_add` の `scope` の `enum` にどの種類を出すかを決める `offered` を足した (既定は記憶に見える ID があること。`speaker` はチャンネルのターンで出す)。`Section` に、記憶を前置きの記憶の節に出すかの `prefix` を足した。`bot` と `all` が `prefix` で、前置きは二つを一つの節にまとめる (いままでどおりボットの記憶と同じ所に出る)。`project` と `speaker` は前置きに出さず、ツールで読む (いままでどおり)。
  - `memories` は `scope_kind` と `scope_id` だけを持つ。`memory::Scope` は `ScopeRef` の別名にし、ioti app の `Scope` の JSON (`{"kind": "bot", "id": 3}`) はそのまま通る。`Memory` の JSON は `bot_id`、`project_id`、`speaker_id` の代わりに `scope` を持つ。`led_projects` は `projects::led` に移した。`memory_add` などの `project_id` の引数は `scope` (`{"kind", "id"}`、`id` はその種類で見える ID が一つなら省ける) になり、答えは前置きに出ない範囲の記憶に `, speaker 7` のように範囲を添える。ツールの名前は変わらず、`memory_add` を含む一覧のツールの hash と、チャンネルのロールの前置きの一文だけが変わった (金の写しを書き直した)。
  - 話者の記憶は 5.3 のとおり全ボットで共有する。統合 (`consolidate`) はボットごとのまま、ボットの記憶と先導するプロジェクトの記憶と、記憶の行がある話者の記憶を相手にする。古くなった記憶の見直し (`invalidate`) は話者の記憶を相手にしない。`all` の検索で何も当たらなかったときは、想起の統計が変わらないように `memory_ops` に書かない。`memory_ops.bot_id` は変えない。
  - `scopes::forget` は記憶とツールの一覧を消してから種類の `forget` を呼ぶ。5.3 の「スキルをしまう」はしない。いまはプロジェクトのスキルを、整理 (`skills_curate`) が範囲の持ち主がいないと見てしまう (`archive_reason` は `scope_removed`) ので、二つの所でしまうことになるからである。`bots::delete` と `projects::delete` がこれを呼び、`speaker` の `forget` は想起の札を消す。
  - `skills::Scope` の列挙と `skills::View { bot, project, .. }` は、ioti app が組むので S8 まで残す。ターンの見える範囲はレジストリの `Use::Skills` から組む (`View::of_turn`)。列挙は `as_ref` と `from_columns` で `ScopeRef` と行き来し、`all` は id 0。`roots` は `base_roots` と、種類の `skill_roots` (`bot` と `project` の種類が `skills::bot_roots` と `skills::project_roots` を返す) を合わせる。`skills::Actor` を `Host` にまとめ直すこと (6.3 の最後) はこの段ではせず、行に書く値 (`created_by_*`、`origin_*`) だけを変えた。整理の報告の `Change.reason` は画面のために `project_removed` のまま返す。
  - `skill_aliases` も、`scope_kind` の CHECK を外し `scope_id` を NOT NULL にするために作り直した (6.3 の表になかった)。`created_by_id` と `origin_id` は外部キーを持たないので、消えたタスクを指すことがある。
  - `requests` の範囲は、プロジェクトがあればプロジェクト、なければボットにした (6.3 の表の `thread_id` が NULL のときだけボット、から変えた。ボットの会話の行も、ボットの軸で数えるのにボットの範囲が要るからである)。thread を持たない画像の要求は、タスクの中で作ったものもボットの範囲にする (決定済み。写しでは 6 行がプロジェクトからボットに移る)。記録の側 (`tools::image::record`) もボットだけを書き、タスクのプロジェクトを引かない。統計の問い合わせ (`stats.rs` の `req_bot!`、`req_project!`) は、範囲と `threads.bot_id` から `bot_id` と `project_id` を組み直して、画面と同じ形で返す。CSV の書き出しは `bot_id`、`project_id` の代わりに範囲の列を出す。画像の要求は統計のプロジェクトの軸から外れる。
  - `routines` と `queued_inputs` はボットの既定の会話の thread を指す。`Routine` は `thread_id` と、`bots.thread_id` から引いた `bot_id` を返し、`RoutineInput.bot_id` はその既定の会話に写すので、ioti app の呼び出しは変わらない。ルーティンをボットで引く口は S8 まで残す。
  - `tools::Turn::bot_id` は、ioti app のツールが使うので残す。
  - ioti app (my-harness の 3ad7a8d) は変更なしで `cargo check` と `cargo test` が通る。app の SQL は `bots` の表の列 (`model`、`model_roles`、`tools_tasks_only`、`avatar` など) しか書かない。画面 (`src/`) で追従が要るのは、スキルのしまった理由に出る `scope_removed` の訳 (いまは `project_removed` の訳しかなく、生の値が出る) と、`api.ts` の `Memory` と `SkillEntry` の型 (`bot_id`、`project_id`、`created_task` を読む所はない) で、S8 で直す。
- **S5 ツールの一覧と /tool** (済み)：5.4 の有効な名前の求め方 (積集合と `group` の和集合)、`/tool` のコマンド、`CommandCx` を足す。`tool_lists` の表は U1 で入っている。thread の設計書の U2 (`/tool` と警告) もこの段で入れた。表と列は変えていない。
  - `core/src/tools/lists.rs` に `Allowed` (名前の集合、None は制限なし) と、`get`、`set`、`allowed`、`narrowing` (`/tool` の表示のために、効いた一覧も返す)、`turn_of` (話者のいない会話のターン) を足した。`ToolRegistry::for_turn` と `from_sources` は `&Allowed` を受ける。`thread::tools` と `set_tools` は thread の範囲についての `get` と `set` の薄い包みとして残した。`set` は thread が実在するかを確かめなくなった (5.4.4)。
  - `set` が epoch を進める thread は、すべての会話について、話者のいないターンで種類の `visible(.., Use::Tools)` がその ID を返すものである。`all` は全部の会話、`bot` はそのボットの会話、`thread` はその会話になり、`speaker` は話者のいないターンで何も返さないので進めない。作業の thread (タスク、振り返り) はツールを一覧で決めない (5.4.7) ので数えない。
  - `tools::Turn` に `speakers` (そのターンの入力の話者) を足した。チャンネルの会話で、`Input::User` の書き手と発言の印に出る話者を集める。`speaker` の種類は `Use::Tools` でこれを返す。定義は `speakers` が空のターンで決め、話者のいるターンで許されないツールは、MCP のものも含めて `tools::Refused` で包む (5.4.3)。
  - `group` の和集合は、同じ `group` の一覧を先に合わせ (一つでも一覧がなければ制限なし)、そのあとで残りと積集合を取る。`discord_role` はまだないので、テストの中で `group` を付ける種類を登録して確かめた。
  - ボットの設定 (`Bot.tools`、`tools_tasks_only`) は `("bot", id)` の一覧に移さず、`bots::bot_allows` が `for_turn` の後で効かせるまま残した (5.4.7)。`bot` の種類は `Use::Tools` でそのボットを返すので、`("bot", id)` の一覧は `/tool` で書けば効く。
  - `slash::CommandCx` は `thread_id`、`owner`、`default_scope` を持ち、`CommandCx::owner_in(thread_id)` が持ち主の、その thread を既定にする文脈を作る。`slash::run` は `&CommandCx` を、`run_in_channel` は `&CommandCx` と文を受ける。ioti app が使う `slash::submit(core, bot_id, text)` は形を変えず、ボットの既定の会話の thread を既定の範囲にする (5.4.5 の `submit(core, cx, text)` にするのは、ioti app が既定の範囲を選ぶようになったとき)。Discord の持ち主の DM (`Route::Main`) も既定の会話の thread を既定にする。
  - `/tool` の形：`all` は番号を省ける。`/tool <種類> <番号>` だけならその範囲の一覧を見せる。`add` と `remove` は名前を複数受ける。足せる名前は、打った会話の話者のいないターンで `ToolRegistry::names` が返すもの (登録した名前と、そのとき出どころが返した名前) で、`remove` は一覧にある名前ならレジストリから消えた名前も消せる。`/tool` だけなら、その会話で定義に出るツール (`bots::conversation_tool_names`、ボットの設定も含む) と、効いた一覧を範囲ごとに並べる。チャンネルを持つ thread の範囲に足したときは thread の設計書 3.4.6 の警告を、`all` を変えたときは全部の会話に効くことを添える。
  - 答えは `slash::Done::Tool { text }` で、文はアプリの言語 (`i18n::lang`) の `Msg::Tool*` から作る。モデルを呼ばず、thread にも入れない。
  - ioti app (my-harness の 3ad7a8d) は変更なしで `cargo check` と `cargo test` が通る。app が使う `slash::submit`、`builtin`、`entries` の形は変えていない。`/tool` は Discord から使うコマンドとし、ioti app ではツールの設定をボットの設定の画面で行う (ユーザーの判断)。そのため画面の候補の一覧 (`slash::entries`) には `/tool` を出さず、画面を `/tool` に追従させる作業も行わない。
- **S6 スキーマを分ける** (済み)：`Schema` を足し、`core/schema/` を core の分と ioti app の分に分ける (ioti app の分はまだ core の crate の中のファイル)。core のスキーマだけで開く DB で core のテストを走らせる仕組みを入れる。ここで落ちるテストは、core の表から外を指しているか、ioti app の表を読んでいる所である。
  - `db::Schema` は 6.2 の形 (`name`、`before`、`sql`、`added_columns`、`migrate`) で、core の分は `db::CORE`、ioti app の分は `app::SCHEMA` (`core/src/app/schema.rs`) である。`Db::open_with(path, hosts)` と `Db::open_in_memory_with(hosts)` が core のものに続けて `hosts` を当てる。ioti app が使う `Db::open` と `Db::open_in_memory`、`Core::open` と `Core::open_in_memory` は形を変えず、`&[&app::SCHEMA]` を渡す。`Core::open` が `Schema` の並びを受けるのは S8 である。
  - 当てる順：すべての `before` (core のもの、続いてホストのもの) をトランザクションの前に走らせ、一つのトランザクションの中で、スキーマごとに `sql`、`added_columns`、`migrate` の順に当てる。M10 の `memories_v2` と trigram の作り直しは、全部のスキーマを挟む形で `Db::init_with` に残した。前の段 (`memories_v2_prepare`、`trigram_prepare`) をトランザクションの中で `sql` より前に、後の段 (`memories_v2_copy`、`trigram_fill`) を全部の `migrate` の後に置かないと、途中で落ちたときに索引が空のまま残るか、いままでと順序が変わるからである。
  - core のファイルは `00_core.sql`、`10_threads.sql` (いまの `10_bots.sql` の core の表と `QUEUED_INPUTS`)、`30_stats.sql`、`50_skills.sql` (それぞれ core の表だけ) である。ioti app のファイルは `10_bots.sql` (`bots`、`tasks`、`task_deps`、`task_reports`、`user_forms`)、`20_projects.sql`、`35_notify.sql` (`notification_log`)、`40_forget.sql`、`55_task_skills.sql` (`skill_feedback`、`task_turns`、`skill_reviews`) である。ファイルを消さないため、名前がそのまま合う `10_bots.sql`、`20_projects.sql`、`40_forget.sql` は ioti app のファイルとして残した。
  - `speakers` (`15_speakers.sql`) は 6.1 のとおり Discord の表で、`discord::speakers::SCHEMA` (名前 `discord`) が core のものの後、ioti app のものの前に当てる (`Db::open` が渡す並びは `discord`、`ioti`。6.2 の `Core::open` の形と同じ順)。台帳を読むのは `discord::speakers` の `speaker` の種類 (`SpeakerScope`、`app::register` が登録する) と ioti app の忘却だけにした。core の発言の一覧 (`thread::events`) は名前を引かず、`EventRow::speaker_id` (入口が渡した番号) だけを返す (5.7.1。いままでの `speaker` の `{id, name}` はどこも読んでいなかった)。core が話者の名前を要る所 (想起の札、記憶の更新の見出し、統合の見出し、`speaker_add` の宛先の確かめ) は、範囲の種類の `ScopeKind::label` (`scopes::label`、既定は None) で引く。S7 は `discord::speakers` を ioti-discord に移すだけでよい。
  - `ADDED_COLUMNS` は持ち主で分けた。core の表に足した列のうち `threads.bot_id` だけが ioti app の `added_columns` にある。6.2 の過去の移行 (M12、M16、`roles::migrate_legacy`、`drop_draft_reports`) に加え、U1 (`u1_set_aside`、`u1_copy`)、`skill_reviews.in_turn` の削除、`bots.sort_order` の埋め込み、S4 の `routines` と `queued_inputs` の移し替え (`s4_set_aside` の二つの表と `s4_copy_to_threads`) を ioti app の `before` と `migrate` に移した。どれも `bots` か ioti app の表を読むからである。core の `before` と `migrate` には `skill_events_v2` と S4 の残り (記憶とスキルの五つの表と `requests`) が残る。
  - core のテストの仕組み：`Core::open_core_only` (テストだけ) は core のスキーマだけの DB を開き、ioti app のもの (`app::register` の範囲の種類、ツール、`Setup`、フック、イベントの購読) を何も登録しない。テストからは `agent::testutil::core_only`、スキルのテストの `env_core_only`、統計のテストの `core_only` で使う。`db.rs` の `core_schema_stands_alone` は、core のスキーマだけの DB で、外部キーが指す表がすべて core の表であることと、ioti app の表と `threads.bot_id` がないことを確かめる。`memory.rs` の `the_global_memory_needs_only_cores_tables` は `all` の記憶の書き込み、trigram の検索、引き金、削除を core のスキーマだけで確かめる。
  - core のモジュールのテストを core のスキーマだけで一度走らせ、DB を開いて通ったもののうち 39 本 (`agent`、`compaction`、`persona`、`judge`、`mcp_config` のサーバーの設定、`slash` のスキルの展開、`stats` の記録と残量、スキルの発見と書き込みと履歴、ツールのレジストリ、`web_fetch`) を core のスキーマだけの DB に移し、上の 2 本を足した。通っても移さなかったのは、統計の画面の問い合わせ (`overview_on_seeded_rows`、ioti app に移る分)、ioti app のツールも含めて説明の長さを確かめる `descriptions_are_short`、利用上限の通知のテストと道具を共有する `cancel_while_waiting_ends_the_wait` である。落ちた 94 本 (84 本がボットを `bots::create` で作って会話と `bot` の範囲を得るもの、残りがプロジェクト、タスク、`notification_log`、`forget_audit`、`threads.bot_id` を読むもの) は、試すコードそのものがボットを鍵にしていたので、5.6 のボットを core から外す作業のうち core の側をこの段で行い (ユーザーの判断)、core のモジュールのテストを core のスキーマだけの DB に移した (下の各項)。core のスキーマだけで動かないまま残るテストは、ioti app に移るモジュール (`tasks`、`worktree`、`skills_review`、`skills_curate`、`legwork`、`reports`、`forms`、`unread`、手紙のツール)、ボットの名簿と ioti app のフック (やると言ってやらなかった判定、未読と通知、ゴールデンの `u1_golden` と `s2_golden`)、Discord (`discord/` のテスト、S7)、それに `slash` の `candidates_are_the_builtins_then_the_skills_the_view_can_call` (ボットのスキルの見え方、`skills::View::bot` を ioti app が組む S8 まで) だけである。
  - `tools::Turn` から `bot_id` を外した。ioti app の範囲の種類 (`bot`、`project`) とツール (タスク、報告、プロジェクト、手紙) は thread のボットを `bots::of_thread` (ioti app の列 `threads.bot_id`) で引く。ボットのいない thread には ioti app のツールを作らない。core のツールのうちまだボットを鍵にする `image_generate` と `skill_manage` は、ボット 0 (何もない) で作る (S8 で範囲にする)。記憶のツールは呼ばれた thread のターンで範囲を引き、統計 (`memory_ops.bot_id`) は `memory::own_bot` (thread の自分の記憶の範囲が `bot` ならそのボット) に数える。
  - 自分の記憶 (`memory::own_scope`)：thread の記憶に見える範囲のうち前置きに出る最初のもの (ioti app ではボットの範囲、core だけでは `all`) を、その会話の自分の記憶とした。更新の手順 (`memory::update_pass_in`)、統合、見直し、USER.md の整理 (`persona::apply_user_ops`、`tidy_if_over`)、要求の帰属 (`Attribution::scope`) は、ボットの id でなくこの範囲を受ける。
  - 統合 (`consolidate::run(core, thread_id, setup)`) は、5.6.3 のとおり会話の記憶に見える範囲で行う。自分の記憶と、見える範囲から `all` (自分の記憶でないとき) と話者を除いたもの (ioti app ではボットと先導するプロジェクト) を一つの呼び出しで、話者の分を別の呼び出しで扱う。見出しは自分の記憶が種類の名前 (`Bot`)、ほかは種類と `label` (`Project ioti-core`、`Speaker s7 (arx)`) で、いままでの文と同じになる。モデルは `TurnSetup` の `smol` の役割から引く (`consolidate::model(core, setup)`)。`bots.memory_consolidate_pending` は書かず読まない (列は残す)。暇なときの統合が要るか (`consolidate::due`) は、5.6.3 のとおり固定表示の量が予算の 80% を超えているかをその都度見て、前回の後に動きがあったとき、または失敗した前回から1時間たったときに走らせる。
  - 記憶の条件の見直し (`invalidate::check(core, thread_id, ..)`) は統合と同じ範囲 (話者を除く) を相手にする。ioti app の「最近終わったタスク」は `TurnHooks::recent_events` で ioti app が渡し (`tasks::finished_since`)、プロンプトの文は変わらない。core だけではその節がない。
  - ターンの実行は `turns.rs` (core) に移し、鍵を thread にした。`turns::send_user_input`、`send_channel_input`、`queue_user_message`、`queued`、`unqueue`、`enqueue`、`cancel`、`status`、`compact`、`consolidate`、`prewarm`、`tool_names`、`start` は thread を受ける。ioti app が使う `bots::send_user_message` などボットを受ける関数は、ボットの既定の会話の thread に渡す薄い包みとして名前と形を残した。記憶の仕事の鍵 (`Lane`) は自分の記憶の範囲ごとで、ioti app ではいままでどおりボットごとになる。チャンネルのターンの枠 (`CHANNEL_TURNS`) と、話者ごとと1日の費用の上限 (`channel::over`、`Limits::cost_per_day`) は、5.6.4 の決定のとおり Core 全体で数える (ioti app で複数のボットを Discord につないだときだけ挙動が変わる)。
  - ホストに求める口を足した。`TurnSetup::without` (一覧の後にホストが外すツール。ioti app ではボットの設定 `bot_allows`)、`Setup::conversations` (ホストの会話の thread。起動のときに続きを走らせ、暇な会話を見回る対象。ioti app ではボットごとに既定の会話、続いてチャンネル)、`TurnHooks::turn_ended` (ターンの答えを外へ送る。ioti app では既定の会話の Discord への返事)、`TurnHooks::recent_events`、`CoreEvent::ThreadQueueChanged` (ioti app が既定の会話のものを `QueueChanged { bot_id }` にして画面に出す)。core のテストは `agent::testutil::core_only` が入れる固定の `Setup` (`testutil::turn_setup`、すべての thread が会話) で動く (5.6.1)。
  - ボットの会話 (`Conversation`、`conversation`、`conversations`、`all_conversations`) は `bots.rs` (ioti app) に移した。core の `thread.rs` は thread のチャンネルの列だけを読む (`thread::channel`、`find_channel`、ボットを持たない `ensure_channel`)。ボットのチャンネルの持ち主の確かめは `bots::ensure_channel` が行う。前置き (`prefix::for_thread`)、想起 (`recall::attach`、`find`)、`/memory sync` (その会話の統合)、チャンネルでのスキルの展開 (`slash::expand_in_channel`)、`/tool` の見せ方も thread で引く。発言の出どころを推す元 (`thread::source_of`) は、チャンネルならその場、なければ thread の最初の出どころのある発言のもの、なければ `system` とし、core は `tasks` と `bots` を読まない。出どころなしで残っていた行 (写しでは 266 行) は、ioti app の移行 (`s6_fill_origins`) がいままでの推し方で埋める。
  - ルーティンは thread を鍵にした (`routines::create_in`、`list_in`、`update_in`。`fire` は thread の列に入れる)。ルーティンのツールは呼ばれた会話のルーティンだけを扱う (チャンネルの既定の一覧にルーティンのツールはないので、ioti app ではボットの既定の会話のものになる)。ioti app の画面が使う `routines::create`、`list`、`update` は `RoutineInput::bot_id` の既定の会話に渡す包みとして残し、`Routine::bot_id` は `memory::own_bot` で埋める。
  - ioti app の側に移った確かめ (未読と通知、利用上限の通知、ルーティンの通知、ボットのチャンネルの持ち主と削除、出どころの移行) は `bots.rs` のテストに足した。
  - 実の DB の写し (2026年11月28日、すでに S4 の形) で `migrates_a_real_copy` を流し、移行の前と後で `sqlite_master` の表、索引、トリガーの SQL と全部の表の行の数が変わらないことを確かめた (このテストに足した。S4 より前の写しでは、いままでどおり 6.4 の確かめを行う)。ioti app (my-harness の 2ef889a) は変更なしで `cargo check` と `cargo test` が通る (`thread::Conversation` と `EventRow::speaker` は使っていない)。
- **S7 P6c と P6d** (済み)：入口の設計のとおり入口の層を作り、Discord を `discord/` の ioti-discord に移す。この設計に合わせて、`discord_role` の種類も ioti-discord に入れる (5.7)。話者の台帳 (`speakers`) と `speaker` の種類は S6 で `discord::speakers` (スキーマ `discord`) にまとめたので、それを移す。
  - 入口の層 (`core/src/platform.rs`) と返事の組み立て (`core/src/reply.rs`) を足し、Discord は `discord/` の `ioti-discord` に移った。core は twilight に依存しない。細部は入口の設計の 10 章に書いた。
  - `speakers` の表は `ioti_discord::SCHEMA` に、`speaker` と `discord_role` の種類は `ioti_discord::register` に移った。`Core::open` は他の crate のスキーマの並び (`hosts`) を最後の引数に受け、core、`hosts`、ioti app の順に当てる (6.2 の形のうち `setup` と `app::SCHEMA` を渡すのは S8)。core の表から台帳を読む所はない。台帳を読むのは `ioti-discord` と、ioti app の忘却 (`forget.rs`、S8 で ioti app に移る) だけである。
  - 報告カードとクイックフォームを入口に投稿する仕組みは、ioti app の `forms.rs` に置いた (`forms::post_in_chat`)。`forms.rs` と `reports.rs` が ioti app のものだからである。
  - U1 の移行 (`app/schema.rs` の `u1_copy`) が使う `chat` の一覧は、その時点の値の定数 (`U1_CHAT`) にした。core から ioti-discord の `CHANNEL_DEFAULT` を名指しできないからで、値は同じである。
  - 実の DB の写し (2026年11月28日) で `migrates_a_real_copy` を、ioti app と同じ並び (台帳の表、ioti app) で流し、`sqlite_master` と全部の表の行の数が変わらないことを確かめた。
  - ioti app は書き換えが要る (`ioti_core::discord` はもうない)。書き換えは、`Cargo.toml` の `[workspace.dependencies]` に `ioti-discord = { path = "../ioti-core/discord" }`、`src-tauri/Cargo.toml` に `ioti-discord.workspace = true`、`Core::open` の最後の引数に `&[&ioti_discord::SCHEMA]`、その直後に `ioti_discord::register(&core)`、`ioti_core::discord::{start, bot_updated, CONFIG_KEY, status, set_token, remove_token, connect, Status}` を `ioti_discord::` の同じ名前に、である。この書き換えをした my-harness の main (2ef889a) の写しで `cargo check` と `cargo test` が通った。
- **S8 ioti app へ移す** (済み。core の側の後に、my-harness の側が別のタスクで入った)：ioti app に出すモジュール (4 章) を `src-tauri` に移し、core から消す。一度に移す。これらは互いを呼び合うので、分けて移すと移す途中の段でだけ要る口ができるからである。ioti app 側の作業は 8 章のとおり。core のテストの道具 (`agent::testutil`、`ScriptedLlm` を使う Core の作り方) は、`testutil` の feature で公開する。ターンの実行は S6 で `turns.rs` に分けたので、`bots.rs` は名簿と、ボットを受ける包み (`bots::send_user_message` など) と、`Setup` と `TurnHooks` の ioti app の分だけを移す。core に残るボットの名前は、`image_generate` と `skill_manage` と MCP のサーバーの割り当てがボットを鍵にすること、`skills::View::bot`、記憶の引き金の `task` の確かめ (`tasks` を読む)、`slash::submit`、`routines` のボットを受ける包みで、これらを範囲にするか ioti app へ移す。
  - core の側を済ませた。4 章で ioti app に出すモジュール (`app`、`bot_icon`、`bots`、`build_env`、`calendar`、`forget`、`forms`、`heatmap`、`legwork`、`notify`、`project_backfill`、`projects`、`relocate`、`report_images`、`reports`、`scope`、`skills_curate`、`skills_review`、`target_size`、`tasks`、`unread`、`worktree`、`tools/{tasks,projects,reports,letters}`、`skills/{judge,settings}`) と、そのテストの資料 (`testdata` の黄金のファイルと古い形のスキーマ) を `core/src` から消した。core に ioti app のモジュールの名前は残っていない。移す先の中身は ioti-core の daf06b1 の `core/src/<同じパス>` にある。
  - 分けたモジュール (`stats`、`i18n`、`tools`、`skills`、`roles`、`routines`、`slash`) は core に残る部分があるので、ioti app に同じ名前のモジュールを置き、`pub use ioti_core::<名前>::*;` で core の分を出したうえで ioti app の分を足す。移したコードの `crate::stats` などはそのままで済む。`stats` は記録と残量と `query` と `scope_bot` が core、画面の問い合わせ、予算、OTLP が ioti app。`i18n` は `Lang`、`lang`、`wait` と、ルーティン、Discord、組み込みコマンド、`/tool` の文言が core で、通知、報告、フォーム、トレイの文言は ioti app の別の `Msg` になる。`roles` はボットの行を受ける `for_bot`、`model_for` と移行 (`migrate_legacy`、`migrate_own_effort`) が ioti app。`routines` のボットを受ける `create`、`list`、`update` と `slash::submit` も ioti app の同名のモジュールに置いた。
  - `Core::open` は `setup` を受けず、最後に登録の関数 (`register: impl FnOnce(&Arc<Core>)`) を受ける。`skills::init` より前に呼ぶので、スキルの置き場を範囲の種類に聞く最初の同期に ioti app の種類が間に合う。ioti app は `|core| { ioti_discord::register(core, ..); app::register(core) }` を渡す。`open_in_memory` と `open_in_memory_with` は何も登録しない (core だけの `open_core_only` は要らなくなったので消した)。
  - ホストの状態は `Core::state::<T>()` (型ごとに一つ、`Default` で作る) に持つ。ioti app の画面に出ている会話 (`unread::Screen`)、スキルの振り返りを一つずつ走らせる枠 (`skills_review::Slot`)、Discord のホストの接続 (`ioti_discord::Connections`) をここに置いた。`Core` から `screen` と `skill_review` の欄を外した。
  - 範囲の種類に既定の関数を三つ足した。`check` (その番号の範囲があるか。スキルの書き先と MCP のサーバーの割り当てが使う)、`repo_autofix` (リポジトリのスキルを振り返りが直してよいか、7.7)、`worktree` (その thread が読むリポジトリのスキルの worktree)。ioti app の `bot` と `project` が答える。種類名は `scopes::BOT` と `scopes::PROJECT` の定数にし、`scopes::check` と、ターンのボットを引く `scopes::turn_bot` (種類 `bot` の `Use::Tools` の最初の番号) を足した。`skill_manage` と MCP のサーバーはこれでボットを引くので、core から `bots` を呼ばない。
  - `Setup::main_thread(core, connection)` を必須の関数にした。入口の層が接続 (ioti app ではボット) の既定の会話を引く。Discord は接続の一覧と名前とアイコンを `ioti_discord::Connections` で受ける (`register` の第2引数)。
  - `image_generate` の core の既定は、記録の範囲を `memory::own_scope`、モデルの役割を `Core::turn_setup` から取る。ioti app は同じ名前で登録し直し、いままでどおり thread のボットの範囲とボットの役割を使う。`bash` の環境 (ビルドのジョブ数と sccache) は `tools::shell::set_command_env` でホストが渡す (ioti app の `build_env::init` が入れる)。
  - スキルをしまう所と戻す所 (`PASS`、`stash_target`、`move_event`、`restore`、`restore_in_group`) は、履歴の取り消しが使うので `skills::stash` (core) に移し、ioti app の `skills_curate` はそれを使う。スキルの一覧の大きさ (`skills::list_sizes`) は、画面の順のボットの番号を受ける。忘却の全文索引の文 (`index_text`) は `thread::index_text` (core) にした。
  - `testutil` の feature で `agent::testutil` を公開した。ioti app のテストのために、ターンを直接回す関数 (`turns::{Input, Handle, handle, run_turn, turn_opts, tools_for, build_context, user}`) を `pub` にし、利用上限の待ち時間の定数と `i18n::system_lang` をこの feature でもテストの値にした。ioti app のテストの Core は ioti app の `testutil.rs` が組む (core のスキーマ、Discord の台帳、ioti app のスキーマ、`app::register`)。
  - DB の移行のテストのうち ioti app の表のもの (M16、U1、S4 など) と、実の DB の写しで全部を確かめる `migrates_a_real_copy` は ioti app の `app/schema/tests.rs` に移した。core には、core のスキーマだけで立つことと、core の表の移行 (`skill_events`) と、実の DB の写しを core のスキーマだけで開いても表と行が変わらないこと (`opens_a_real_copy_with_cores_schema_only`) を残した。実の DB の写し (2026年11月28日) で両方が通った。
  - この段で残したもの：`mcp_config` の vault の部分 (設定の JSON の形を core が読むため)、ioti app の `CoreEvent` の変種 (`BotChanged`、`TaskChanged`、`ReportChanged`、`FormChanged`、`BotUnread`、`Badge`、`ForgetChanged`、`DiscordChanged` など。`Host` に包むのは画面の型と一緒に変える)、名前としてのボットとプロジェクト (`skills::Scope::{Bot, Project}`、`View { bot, project }`、`Actor::{Bot, Review}`、`memory::own_bot`)。`core/schema` の ioti app の SQL (`10_bots.sql`、`20_projects.sql`、`35_notify.sql`、`40_forget.sql`、`55_task_skills.sql`) は core のコードがもう読まず、ioti app の `src-tauri/schema` に写したものを使う (core の側は S9 で消した)。
  - my-harness の側 (Cargo の依存、移すファイル、`use` の書き換え、起動の配線) は、my-harness の b1ad3aa に当てた写しで `cargo check`、`cargo test` (214 本)、`cargo clippy` (移したコードには警告なし。触っていない既存の行に4件) が通り、実の DB の写しで `migrates_a_real_copy` が通った。この写しは別のタスクで my-harness の main に入った (a334230 から 3eae29a)。
- **S9 片づけ** (済み)：`lib.rs` の OWNER の見出しと各ファイルの `OWNER:` を直し、設計書3本の直し (10 章) を済ませ、`core/schema` の ioti app の SQL を消した。
  - core の OWNER は `Core` (ターン、thread、記憶、ツール、範囲の種類、DB、イベント、フック、文言)、`Platform` (入口の層、返事の組み立て、埋め込み)、`Skills` (スキルと組み込みコマンド)、`Stats` (記録と残量) の四つにした。S8 で ioti app に出たもの (ボット、プロジェクト、忘却、タスク、通知) の名前 (`CoreBots`、`CoreProjects`、`Forget`、`TaskCore`、`StatsNotify`) は消え、core の中の `Discord` は ioti-discord と紛れるので入口の層の名前にした。`slots` (`TaskCore`) と `i18n` (`StatsNotify`) は `Core` に、見出しのなかった `db`、`events`、`hooks` も `Core` に入れ、OWNER のなかった `db`、`embed`、`events`、`mcp`、`mcp_config`、`sandbox`、`turns` に足した。ioti-web の `lib.rs` は `Web` にした。ioti-router (`RouterCore`、`RouterAuth`) と ioti-discord (`Discord`) はそのまま。
  - `lib.rs` の見出しとモジュールの1行目の `OWNER:` が合うことは、`lib.rs` のテスト (`owners::each_module_header_names_its_heading`) が確かめる。
  - 設計書3本の 10 章の直しは task #298 で入っていた。この段では、実装と食い違っていた残りを直した。thread の設計書 3.4.2 のボットの設定 (`("bot", id)` の一覧でなく `TurnSetup::without`、5.4.7)、話者の設計書 4.4 の書き先の確かめ (`writable`、D5)、入口の設計書の言葉の使い方の crate の名前 (S0 と S1 の前の名前)。
  - 消した SQL は `10_bots.sql`、`20_projects.sql`、`35_notify.sql`、`40_forget.sql`、`55_task_skills.sql` で、core の `include_str!` もテストも読んでいなかった。ioti app は同じ中身の写しを `src-tauri/schema` から読む。core のスキーマの読み込みは変えていない。実の DB の写し (2026年11月28日) で core の `opens_a_real_copy_with_cores_schema_only` と ioti app の `migrates_a_real_copy` が通り、my-harness の main (9b6d2d5) は変更なしで `cargo check --tests` と `cargo test --lib` が通った。

S2 の `tools_for` の置き換えは U1 の `tools_for` の変更と重なるので、S2 は U1 の後にする。
S1 は、crate の移動を U1 と並行して入れ、`ToolCx::model` への付け替えを U1 の後に入れた。

## 8. ioti app の付け替え

### 8.1 Cargo

my-harness の `Cargo.toml` の依存を次のとおり付け替える。

```toml
[workspace.dependencies]
ioti-router = { path = "../ioti-core/router" }
ioti-web = { path = "../ioti-core/web" }
ioti-core = { path = "../ioti-core/core" }
ioti-discord = { path = "../ioti-core/discord" }
```

`src-tauri/Cargo.toml` の `router.workspace = true` と `harness-core.workspace = true` を、四つの crate に置き換える。
ioti app に移すモジュールが使う crate (`cron`、`chrono`、`similar`、`regex`、`globset`、`ignore`、`sha2`、`image` など、いまの `core/Cargo.toml` にあるもの) を `src-tauri` の依存に足す。
どれが要るかは、移したコードの `use` から決める。

### 8.2 起動

いまの `src-tauri/src/lib.rs` は、`Core::open` のあと `build_env::init`、`project_backfill::run_once`、`bots::start`、`tasks::start`、`routines::start`、`stats::start_otlp`、`target_size::start`、`discord::start`、`notify::start` を呼ぶ (事実)。
付け替えた後は次の順になる。

1. `Core::open(.., setup, &[&ioti_discord::SCHEMA, &app::SCHEMA])`。`setup` はボットの行からターンの設定を作る ioti app の `Setup` (5.6.1)。
2. ioti app の登録：範囲の種類 `bot` と `project`、ツール (タスク、報告、`ask_user`、プロジェクト、手紙、worktree 版の `bash`)、vault の `ToolSource`、`TurnHooks`。
3. `ioti_core::turns::start`、`ioti_core::routines::start`。
4. ioti app の `build_env::init`、`project_backfill::run_once`、`tasks::start`、`reports::post_missing_cards`、`stats::start_otlp`、`target_size::start`、`notify::start` (`CoreEvent` を購読して通知と未読とバッジにする)。
5. `ioti_discord::start`。接続ごとに、接続の番号 (ボットの id)、既定の会話の thread、名前とアイコンを渡す。

### 8.3 呼び出しの書き換え

| いまの呼び出し (`core_lib::`) | 付け替えた後 |
|---|---|
| `bots`、`bots::start`、`bots::skill_view` | ボットの名簿は ioti app の `bots`。ターンは `ioti_core::turns`。`skill_view` は見える範囲を求める `ioti_core::scope::visible` |
| `tasks`、`tasks::start`、`tasks::get`、`tasks::apply_concurrency`、`projects`、`project_backfill::run_once`、`worktree::ROOT_KEY`、`build_env::*`、`scope::CHECK_KEY`、`reports`、`reports::answered`、`forms`、`skills_curate`、`target_size::*` | ioti app の中のモジュール |
| `stats`、`stats::start_otlp`、`heatmap::*`、`calendar::*` | 記録は `ioti_core::stats`。画面の問い合わせと OTLP は ioti app |
| `notify::start`、`notify::test_send`、`unread::set_open`、`unread::set_focused` | ioti app |
| `bot_icon::on_created`、`bot_icon::redraw` | ioti app |
| `forget`、`forget::recover` | ioti app |
| `relocate::run`、`relocate::copy_tree` | ioti app (`src-tauri` の起動) |
| `discord`、`discord::start`、`discord::bot_updated`、`discord::CONFIG_KEY` | `ioti_discord` (入口の設計の 3.2) |
| `slash::builtin`、`slash::submit`、`slash::entries`、`slash::Entry`、`slash::Done` | `ioti_core::slash`。`submit` は `CommandCx` を受ける (5.4.5) |
| `memory`、`memory::BUDGET_KEYS`、`persona`、`persona::USER_MAX_KEY`、`consolidate::Report`、`invalidate::INTERVAL_KEY`、`skills`、`skills::THRESHOLDS_KEY`、`thread`、`embed`、`events`、`mcp_config`、`sandbox::*`、`routines`、`now_ms` | `ioti_core::` の同じ名前。`skills::THRESHOLDS_KEY` (タスクのターンを振り返りに回すしきい値、`skills/judge.rs`) は ioti app。`mcp_config` の vault の部分は ioti app |
| `tools::image`、`tools::names` | `ioti_core::tools::image`。`names` は `ToolRegistry::names` |
| `i18n` | `Lang` と `lang` は `ioti_core::i18n`。通知とトレイの文言は ioti app |

設定の画面 (`src-tauri/src/commands/settings.rs` の `KEYS`) が持つ設定の名前は、持ち主の crate の定数を引くように変える。
画面 (`src/`) の型は、5.8 の `Host` のイベントが同じ JSON を出す限り変わらない。
統計の画面の型 (`src/api.ts` の `project_id`、`bot_id`) は、ioti app の問い合わせが範囲から組み直して同じ形で返すので変わらない。

## 9. 採らなかった案

- **web を core の中に残す**：core の 38% の行と依存の大半を持ち込み、core のほかのモジュールは使わない (3.2)。core の変更のたびに web を作り直すことになる。
- **ioti-web を ioti-core に依存させ、web のツールを ioti-web に置く**：web のツールが core の `Tool` を実装するために core に依存すると、基本ツールが core の外になり、core を単体で使うと `web_fetch` がない。web のコードが core から要るものは四つだけなので、向きを ioti-web から core でなく core から ioti-web にした。
- **core にプロジェクトを残す**：記憶とスキルの `project` の範囲、リポジトリのスキル、vault はプロジェクトを使う。しかしプロジェクトを使うのはタスクと worktree で、どちらも ioti app のものである。core に残すと、udamanami の DB にも `projects` の表が要り、`memories.project_id` の外部キーのために中身のない表を作ることになる。
- **範囲の種類を列挙 (`enum`) で固定する**：種類を足すたびに core を直し、core が `project` や `speaker` の名前を知ることになる。種類の集合は起動時に固定でよいので、列挙で得られる網羅の確かめは、登録のレジストリと種類名の定数で足りる。
- **範囲ごとに外部キーの列を持つ (`bot_id`、`project_id`、`speaker_id`)**：種類を足すたびに列と作り直しが要り、core の表がホストの表を指すことになる (1.5)。
- **プロジェクトの記憶を ioti app の別の表に持つ**：検索、全文索引、固定表示、統合、想起、忘却を二重に持つことになる。
- **bot を thread の範囲にまとめる**：ボットは複数の thread (既定の会話、チャンネル、タスク) をまとめる共有の範囲である。thread にまとめると、チャンネルの thread が既定の会話の記憶を見られなくなり、見せるには thread の親子の仕組みが要る。
- **core にボットの行を残す (エージェントの表)**：ターンの設定 (5.6.1) を渡す口が要らなくなるが、core が複数のボットを区別することになる。udamanami はボットが1つで要らない。
- **ボットごとに Core を一つ開く**：ioti app の全ボットが共有する USER.md、`all` のスキル、プロジェクト、タスク、手紙が、Core の間をまたぐことになる。
- **ツールの一覧に拒否を持つ (許可は和集合、拒否が勝つ)**：広い範囲で許したものを狭い範囲で外すには拒否の項目が要り、どの範囲の何が効いたかが二つの表から決まる。積集合なら、狭い範囲は絞るだけで、効いたものは一覧を並べれば分かる (5.4.1)。
- **話者の一覧を認めない**：積集合では話者の一覧は絞るだけで、権限を上げる道にならない (5.4.2)。認めない理由がない。
- **ツールの一覧の可否を種類ごとに宣言する**：見える ID の関数が `Use::Tools` で何を返すかで足りる。宣言を足すと、同じことを二か所で決めることになる。
- **ツールの定義を話者ごとに変える**：話者が変わるたびにプロンプトのキャッシュが崩れる。定義は thread の範囲で決め、話者とロールは実行のときに断る (5.4.3)。
- **既定の範囲を入口の trait (`Platform`) に持たせる**：既定の範囲は打った所で決まり、入口の種類では決まらない (5.4.5)。
- **台帳を core に残し、種類だけ ioti-discord が登録する**：core のコードがどれも書かない表が core に残る (5.7.2)。
- **ロールの種類名を `role` にする**：モデルの役割と DB の値と検索で見分けがつかない (5.7.4)。
- **ioti app の中をタスク、通知、統計などの crate に分ける**：互いを呼び合うので、分けるとその境のためだけのフックが要る (3.1)。
- **`requests` の `bot_id` と `project_id` をそのまま残す**：core がボットとプロジェクトの名前を持つことになる。`thread_id` から引けない行 (記憶と画像) にはボットが要るので、範囲の列で持つ (5.9)。

## 10. 既存の設計書で直す所

次の所を直した (済み。task #298 で直し、実装と食い違った残りを S9 で直した)。

### 10.1 design-thread-unification.md

- 「言葉の使い方」の **ツールの一覧** (`threads.tools`)：範囲ごとの一覧 (`tool_lists`) にする。
- 2.4 記憶：範囲を `Scope::Bot`、`Scope::Project`、`Scope::Speaker` でなく範囲の種類 (`all`、`bot`、`project`、`speaker`) で書き、話者の記憶がボットごとでなくなること (5.3) と、見える話者の規則 (5.7.3) を反映する。
- 3.2 の表の「持ち主の会話のツールの一覧 | `threads.tools`」の行。
- 3.3 の `threads` の作り直しの SQL：`tools` の列と CHECK `address IS NULL OR tools IS NOT NULL` を除き、`bot_id` を core の列から外して ioti app の足す列にし、一意の索引を `(platform, address)` にする (5.6.2)。
- 3.4 ツールの一覧の全体 (3.4.1 から 3.4.6)：`threads.tools` を `tool_lists` に、`*` と展開の規則を「一覧のない範囲は制限しない」に、`+name` と `-name` を `add` と `remove` に、`/channel tool` を `/tool` に、初期値の二つの定数を「ホストが thread の範囲に書く」(5.4.7) に改める。3.4.6 の P5 の守りのうち `View::own_only` (5.3)。
- 3.5 関数の対応と 3.6 名前の付け替え：`places::Tier` の行き先を `threads.tools` でなく `tool_lists` に。
- 5.2 の U1 と U2：U1 が `tool_lists` を作ること、U2 のコマンドが `/tool` になること。
- 6 章の表の「ツールの一覧、初期値の二つの定数、`/channel tool`」の行と「既定の会話 (`bots.thread_id`)」の行：置き場所を 5.4 と 5.6.2 に合わせる。
- 7 章の「外す一覧 (deny の一覧) を持つ」：理由を積集合 (5.4.1) に合わせる。
- 8 章の D3 と D5：D5 の `/channel tool` を `/tool` に読み替える。

### 10.2 design-platform-abstraction.md

- 「言葉の使い方」の **フレームワーク**：crate の名前 (`ioti-router`、`ioti-web`、`ioti-core`、`ioti-discord`)。
- 3.1 ワークスペースと依存の図：`web/` と ioti-web を足し、名前を改める。
- 3.2：`core_lib::discord` を `ioti_core` の名前に。
- 4 章の `Incoming`：書き手の話者の番号 (ioti-discord が台帳から引く) と、書き手のロールの ID を足す (5.7)。話者の登録を core の入口の層から ioti-discord に移す。
- 4.4 の手順：組み込みコマンドに `CommandCx` の既定の範囲を渡すこと (5.4.5)。
- 6 章の表の「話者の登録」の行：ioti-discord に。
- 7.2 の P6c：`Core::discord_hook` の移り先とともに、`core_lib` の名前。

### 10.3 design-multi-speaker.md

- 4.2 データの形：`memories.speaker_id` を範囲の列に。
- 4.5 読み込みの経路と 10 章の決定 5：話者の記憶を同じボットの全部のチャンネルで使うことは変わらないが、ioti app ではほかのボットとも共有になる (5.3)。
- 5.2 段階ごとのツール：段階は #296 でなくなり、この設計で範囲ごとの一覧になる。
- 6 章の Discord の台帳の記述と、P1 の話者の台帳：表の持ち主を ioti-discord に。
- 9.3 のフックの節の `DiscordHook`：入口の設計の `InputHook` のまま (この設計では変えない)。

## 11. 決定事項

- **D1 ボットを外したあとの上限**：決定済み。`PLACE_TURNS` と1日の費用の上限を Core 全体で数える (5.6.4)。
- **D2 話者の台帳の持ち主**：決定済み。表ごと ioti-discord に移す (5.7.2)。
- **D3 ロールでツールを与えるか**：決定済み。最初から、一人の話者が持つロールの中は和集合、種類の間と話者の間は積集合にする (5.4.1、5.4.2)。
- **D4 ロールの種類名**：決定済み。`discord_role` (5.7.4)。
- **D5 見える話者**：決定済み。記憶に見える話者はいまのとおり記憶の行がある話者すべて、ツールの一覧に見える話者はターンの入力に印のある話者 (5.7.3)。`memory_add` の書き先は見える範囲とは別で、話者の台帳に載っている話者ならだれでもよく、台帳を持つ ioti-discord が種類の `writable` で確かめる (5.3)。
- **D6 チャンネルでのスキル**：決定済み。`own_only` をやめ、見える範囲のスキルをすべて出す (5.3)。
- **D7 U1 との順序**：決定済み。U1 は `threads.tools` を作らず、最初から `tool_lists` で作る (5.4.8)。
