# 設計: チャンネルの入口を core の抽象にし、Discord を別 crate にする

task #293 の成果物である。
task #298 で、crate を分ける設計 (`docs/design-crate-split.md`、以下「crate 分割の設計」) に合わせて、crate の名前、話者の台帳の持ち主、ツールの一覧の記述を直した。
コードは変えていない。
task #366 で P6c と P6d を実装し、実装で決めたことを 10 章に足した。
読んだコードは `main` の b40e550 (P6 まで入った ioti-core) と、それを使う ioti app (`my-harness` の 1f3e788) の呼び出し側、および udamanami の棚卸し (`udamanami/docs/migration-inventory.md`、ca448b3) である。
パスの書き方は `docs/design-multi-speaker.md` (以下「話者の設計書」) と同じにする。
本文で「事実」として書くことはコードで確かめた。
確かめていないことは「推測」と書き、確かめ方を添えた。

目的は、core が twilight (Discord の Rust ライブラリ) を知らないようにすることである。
core にはチャンネルの入口のインターフェースだけを置き、Discord の接続はワークスペースの別 crate `ioti-discord` に移す。
ioti app (Mac の Tauri アプリ) と udamanami (udasaba で動く別プロセス、別リポジトリ) の両方が、この crate を使う。
話者の設計書の段階 P7 以降は、この設計の上に載せる。

## 言葉の使い方

話者の設計書の言葉 (持ち主、話者、チャンネル、会話、メインの会話、ツールの一覧) はそのまま使う。
この文書では次の言葉を足す。

- **入口**：チャンネルを外の世界につなぐもの。いまは Discord だけである。Rust では trait `Platform` で表し、`threads.platform` (U1 の前は `places.platform`) と `speakers.platform` の列の値 (`discord`) がその名前になる。
- **発言**：入口が受け取った1通。Rust では `Incoming`。
- **宛先**：入口が文を送る所。Discord ならチャンネル (Discord スレッドを含む) と、返信にするなら元の発言。Rust では `Address`。
- **フレームワーク**：ioti-core のワークスペースにある crate。`ioti-router` (`ioti_router`、S0 の前の `router`)、`ioti-web` (`ioti_web`、S1 の前の `core/src/web`)、`ioti-core` (`ioti_core`、S0 の前のパッケージ名 `harness-core`、ライブラリ名 `core_lib`)、この設計で足す `ioti-discord` (`ioti_discord`) の四つ (crate 分割の設計 3.1)。
- **ホスト**：フレームワークを使う実行ファイル。ioti app と udamanami の二つ。

## 1. いまの結びつき

### 1.1 core の中の Discord

`core/Cargo.toml` は `twilight-gateway`、`twilight-http`、`twilight-model` に依存している。
twilight の型を使うのは `core/src/discord/mod.rs` と `core/src/discord/tests.rs` だけである。
ただし `discord/mod.rs` の中身は、Discord の API に結びついたものと、Discord に関係のない会話の処理が混ざっている。

| 種類 | `core/src/discord/` の中のもの |
|---|---|
| Discord の API | `run` (gateway、インテント、`close_reason`)、`Live` と `CONNS`、`set_token`、`allow_owner`、`sync_profile`、`avatar_data`、`greet`、`catch_up`、`create`、`retry`、`transient`、`send_reply`、`send_part`、`images_lost`、`start_typing` の8秒ごとの送信、`clean_text`、`is_image` |
| Discord の上限 | `split.rs` (2,000 文字)、`images.rs` の `PER_MESSAGE`、`MAX_FILE`、`MAX_MESSAGE`、`fit`、`batches`、`parts`、`MAX_PARTS` (長い返事を1つのファイルにする) |
| 会話の処理 | `route`、`Mode`、`ChannelConfig` と `BotConfig` の意味、`DiscordHook` と `hooked`、`take` の中の組み込みコマンド (`slash::builtin`)、画像の取り込み (`fetch_image`)、`send_user_input` への受け渡し、`reply_channel`、`in_discord`、`turn_ended`、`watch`、`form_questions`、`report_notice`、`form_notice`、`render_card_notice`、入力中の表示を止める判断 (ボットの状態を見る) |
| 返事の組み立て | `images.rs` の `prepare`、`generated`、`Roots`、`unmark` と印の仕組み、`embeds.rs` の `expand` |

「会話の処理」と「返事の組み立て」は twilight の型を使っていない (`images.rs` と `embeds.rs` は事実として twilight を import していない)。
`route` と `hooked` は twilight の `Message` を引数に取るが、見ているのは送り手、サーバー、チャンネル、メンション、返信先、本文だけである。

### 1.2 core の残りから Discord への呼び出し

| ファイル | 関数 | 何をしているか |
|---|---|---|
| `core/src/bots.rs` | `delete` | `discord::forget_bot` |
| `core/src/bots.rs` | `queue`、`run_turn` | `discord::turn_ended` (メインの会話だけ)、`discord::in_discord` (通知を出すか) |
| `core/src/bots.rs` | `run_turn` | `origin == "discord"` で `forms::discord_hint` を出す |
| `core/src/bots.rs` | `send_place_input` | origin を `"discord"` に決め打ちしている |
| `core/src/bot_icon.rs` | `changed` | `discord::bot_updated` |
| `core/src/tools/reports.rs` | `report`、`ask_user` | `discord::in_discord` で「持ち主は Discord にいる」と添える |
| `core/src/forms.rs` | `answer_from_discord`、`discord_hint` | 最新の利用者入力の origin が `discord` かを見る |
| `core/src/thread.rs` | `last_user_input`、`infer_origin` | SQL の `origin IN ('human', 'discord')`、kind `channel` の行を `discord` とみなす |
| `core/src/lib.rs` | `Core::discord_hook` | フックの欄 |
| `core/src/events.rs` | `CoreEvent::DiscordChanged` | 接続の状態が変わった知らせ (アプリが受ける) |
| `core/src/i18n.rs` | `Msg::Discord*` | Discord に送る文言 |

`core/src/notify.rs` の Discord は webhook の URL に POST する通知の出口で、twilight を使わず、チャンネルとも関係がない。
この設計の対象外とする (8 章の案H)。

### 1.3 ホストからの呼び出し

ioti app は `core_lib::discord` の `start`、`connect`、`status`、`set_token`、`remove_token`、`bot_updated`、`Status`、`CONFIG_KEY` を使う (`my-harness/src-tauri/src/lib.rs`、`src-tauri/src/commands/discord.rs`、`commands/bots.rs`、`commands/settings.rs`)。
設定の JSON (`discord_bots`) はアプリの設定画面 (`my-harness/src/views/Discord.tsx`) が読み書きする。

udamanami はまだ ioti-core を使っていない。
棚卸しによれば、LLM 以外に、`!` で始まるコマンド (dice、calc など)、Discord のスラッシュコマンド (interaction の defer と edit_response)、ボタンと collector を使う対戦 (`cclemon`)、ロールを付け外しする `jail`、発言の編集と削除のログ、起動時のあいさつを持つ (棚卸しの H2、H3、H8、K9、K10)。

## 2. 線引きの原則

置き場所は次の三つの規則で決める。

1. **会話に関わり、入口によらず同じものは core に置く**。チャンネルの振り分け、話者の記録、フック、組み込みコマンド、返事に出してよいファイルの判断、返信先、入力中の表示を出す時期がこれに当たる。
2. **Discord の API が決めるもので、両方のホストが要るものは `ioti-discord` に置く**。接続、トークン、Discord の発言を `Incoming` に訳すこと、文字数とファイルの上限、送信の再試行がこれに当たる。
3. **一つのホストだけが要るものはホストに置く**。アプリの設定画面、udamanami のコマンドとスラッシュコマンドがこれに当たる。

規則1で core に置いたものは、入口がもう一つ増えても書き直さずに済む。
ただし、増やすために core に先回りの仕組みを足すことはしない (YAGNI)。
入口はいまも当面も Discord だけなので、インターフェースは Discord の実装がいま使う形だけにする。
先回りしない例は 8 章に挙げた。

## 3. crate の分け方

### 3.1 ワークスペース

```text
ioti-core/
  router/          ioti-router (ioti_router)。いまの router を改名する (crate 分割の設計の S0)
  web/             ioti-web (ioti_web)。core/src/web を移す (同 S1)
  core/            ioti-core (ioti_core)。いまの harness-core (core_lib) を改名する (同 S0)。twilight に依存しない
  discord/         ioti-discord (ioti_discord)。新しい crate
```

依存の向きは次のとおりである (crate 分割の設計 3.2)。

```text
ioti-router  <-  ioti-web  <-  ioti-core  <-  ioti-discord
     ^              ^              ^               ^
     +--------------+--------------+---------------+
                          |
              ioti app (src-tauri)、udamanami
```

`ioti_discord` は `ioti_core` に依存し、逆はない。
core は twilight の crate を依存に持たないので、core に twilight の型を書けばビルドが通らない。
「core は twilight を知らない」は、注意書きではなく依存の向きで強制される。

crate を別リポジトリにせずワークスペースに置く理由は、`Incoming` や `Platform` の形を変えるときに core と Discord の実装を一つのコミットで直せるからである。
二つのホストは、どちらも ioti-core のリポジトリを一つ取り込めば両方の crate を得る。
udamanami の取り込み方 (git 依存か submodule か) は棚卸しの Q8 で決める。

### 3.2 ioti-discord の公開の関数

アプリが使う関数は、名前と引数を今のまま `ioti_discord` に移す。

```rust
pub const CONFIG_KEY: &str = "discord_bots";
pub struct Status { /* 今と同じ */ }
pub fn start(core: Arc<Core>);                       // 入口を core に登録してから接続する
pub async fn connect(core: &Arc<Core>, bot_id: i64);
pub fn status(core: &Core, bot_id: i64) -> Status;
pub async fn set_token(core: &Arc<Core>, bot_id: i64, token: &str) -> anyhow::Result<Status>;
pub fn remove_token(core: &Core, bot_id: i64) -> anyhow::Result<()>;
pub fn bot_updated(core: &Arc<Core>, bot_id: i64);
```

アプリの変更は、`Cargo.toml` に `ioti-discord` を足し、`ioti_core::discord` を `ioti_discord` に書き換えるだけで済む。
P6d (7.3) は crate 分割の設計の S7 で、S0 の改名のあとなので、このとき ioti app が書き換える名前は `ioti_core::discord` である (S0 の前の名前は `core_lib::discord`)。
接続の表 (`CONNS`) は、いまと同じく Core の番地とボットの id を鍵にした static のまま crate に移す。
bots の実行の列 (`bots.rs` の `runtimes`) と同じ作りで、テストが複数の Core を立てても混ざらない。

この文書の `bot_id` (この節の関数、4.3 の `Platform`、4.4 の `receive` など) は、ボットがまだ core にある P6c と P6d の時点の書き方である。
crate 分割の設計の S8 でボットが ioti app に移ったあとは、ホストが決める接続の番号 (ioti app ではボットの id、udamanami では 1) と読み替える (crate 分割の設計 5.6.2)。
`Main` の発言を送る既定の会話の thread は、接続ごとにホストが `ioti_discord::start` に渡す (同 8.2)。
ボットを消すときに接続を切るのは、ボットを消す ioti app である (同 5.6.2)。

## 4. 入口のインターフェース

インターフェースは新しいモジュール `core/src/platform.rs` に置く。
受け取るもの (4.1)、振り分けの規則 (4.2)、送る側 (4.3)、core の入口の関数 (4.4) の四つからなる。

### 4.1 受け取るもの

```rust
/// 入口が受け取った1通の発言。
pub struct Incoming {
    /// 入口の発言の id (返信先と、ホストのログのため)。
    pub id: String,
    pub at_ms: i64,
    pub channel: ChannelRef,
    pub author: Author,
    /// 本文。ボット自身へのメンションは取り除いてある。
    pub text: String,
    pub attachments: Vec<Attachment>,
    /// ボットをメンションした。
    pub mentioned: bool,
    /// ボットの発言への返信である。
    pub reply_to_bot: bool,
    /// 入口が再接続のあとに読み直して渡した発言である。`reply_rate` で拾わず、溜めるだけにする。
    pub replayed: bool,
}

pub struct ChannelRef {
    /// サーバー。DM なら None。
    pub group: Option<String>,
    /// チャンネルの id。Discord スレッドならそのスレッド。設定 (`Audience::channels`) を引く鍵。
    pub id: String,
    /// threads.address に書く宛先。入口が接続ごとに区別できる形で作る (Discord は `<接続の番号>/<id>`)。core は中身を読まない。
    pub address: String,
    /// Discord スレッドの親のチャンネル。設定を親から引くため。
    pub parent: Option<String>,
    /// #チャンネル名 (チャンネルの前置きに出す)。
    pub name: String,
}

pub struct Author {
    /// 入口のユーザー id (ioti-discord の表 speakers の external_id)。
    pub id: String,
    /// 表示名。サーバーのニックネーム、なければ表示名、なければユーザー名 (話者の設計書 3.2)。
    pub name: String,
    /// 話者の台帳 (speakers) の id。入口が台帳に登録して引く。
    pub speaker: i64,
    /// 書き手が持つロールの ID。DM では空。discord_role の範囲の見える ID になる。
    pub roles: Vec<i64>,
}

pub struct Attachment {
    pub name: String,
    pub mime: Option<String>,
    pub size: u64,
    /// core が取りに行く URL。
    pub url: String,
}
```

話者、チャンネル、本文、添付、メンションかどうか、が受け取るものである。
チャンネルの kind (`channel` か `dm`) は `group` の有無で決まるので、項目にしない。
「ボットに向けた発言」(話者の設計書 6.2) のうち、メンションと返信は Discord の型を見ないと分からないので入口が判定し、呼び名 (`call_names`) は本文だけで分かるので core が判定する。
いまの `HookMessage::mentions_bot` と `route` の `mentioned` はメンションだけを見ているので、`mentioned` と `reply_to_bot` を分けて持つ。

話者の登録は入口が行う (crate 分割の設計 5.7.2、決定 D2)。
話者の台帳 `speakers` は表ごと `ioti-discord` の表になり、`ioti-discord` が書き手を台帳に登録して (なければ足し、表示名と最後に見た時刻を書き直す)、その id を `Author::speaker` に入れて渡す。
core は話者の番号を、入口が決める不透明な整数として、発言の頭の印 (`mark`) と `events.speaker_id` に書くだけで、台帳を読まない。
話者の名前が要る所 (記憶の範囲の見出しなど) は、`speaker` の範囲の種類 (`ioti-discord` が登録する) の `visible` が返す名前を使う (同 5.7.1)。

ロールの ID は発言ごとに変わりうるので台帳に持たず、`ioti-discord` が gateway の `member.roles` から発言のたびに入れる (同 5.7.4)。
サーバーの発言では、`@everyone` のロール (ID はサーバーの ID と同じ) も入れる。
ロールで与える一覧 (同 5.4.2) は `@everyone` に一覧を置くことを前提にしているからである。
`member.roles` に `@everyone` が含まれないことは確かめていない (推測。Discord の開発者ドキュメントの Guild Member の `roles` の説明と、実際の gateway の発言で確かめる)。
Discord の ID は 64 ビットの符号なし整数なので、`i64` への変換は `ioti-discord` が行い、収まらない値は捨ててログに出す (同 5.7.5)。

`address` を入口が作るのは、threads の一意索引 `(platform, address)` で接続ごとの区別を表すためである (`docs/design-thread-unification.md` 3.3、crate 分割の設計 5.6.2)。
チャンネルの会話に返事を送るとき、core は `threads.address` をそのまま `Address::channel` に入れて渡し、入口がそれを読み解く (4.3)。

入口は、次の発言を core に渡す前に落とす。

- ボットの発言と、ボット自身の発言。
- 通常の発言と返信以外の種類 (ピン留めの知らせなど)。
- すでに渡した発言 (Discord なら `last_message_id` 以前のもの)。

どれも Discord の型を見て決まり、いまの `route` と `hooked` が最初に落としているものと同じである。
渡した発言の印 (`discord_state` の `last_message_id`) は入口が持ち、core に渡した時点で進める。
いまは「取り込んだ発言」と「フックが処理した発言」だけが印を進めるが、渡した発言を全部進めても違いは出ない。
読み直し (`catch_up`) は返信先のチャンネルを印より後から読むだけで、無視された発言を読み直してもまた無視されるからである。

### 4.2 振り分けの規則

振り分け (`route`) は core に移す。
P6 の `route` の判定の順と結果 (`Ignore`、`Main`、`Place`、`Ambient`) はそのまま保ち、引数を twilight の `Message` から `Incoming` に替える。
`Place` と `PlaceKey` は、移すときに `Channel` と `ChannelKey` に名前を改める (`docs/design-thread-unification.md` 3.6)。
規則の中身は次の型で表す。

```rust
/// ボットがその入口で誰とどこで話すか (話者の設計書 6.1)。
pub struct Audience {
    pub owners: Vec<String>,
    pub blocked: Vec<String>,
    /// 公開でないサーバーで、持ち主のメンションをメインの会話に入れる。
    pub owner_mentions: bool,
    /// 公開のサーバー。
    pub public_groups: Vec<String>,
    pub default_mode: Mode,
    /// チャンネルの id ごと。
    pub channels: HashMap<String, ChannelRule>,
    pub call_names: Vec<String>,
    pub member_dms: bool,
    /// ある: このロールを持つ人なら誰でも話せる。持ち主を軸にした項目は使わず、DM もサーバーのチャンネルも
    /// チャンネルの会話に入り、`mention` のチャンネルも聞こえた発言を溜める (multi-speaker 6.2.1)。
    pub role: Option<i64>,
}

pub enum Mode { Off, Mention, Listen }

pub struct ChannelRule {
    pub mode: Option<Mode>,
    pub reply_rate: Option<u8>,
}
```

`Audience` は入口が返す (`Platform::audience`、4.3)。
設定の保存の仕方は入口が決める。
`ioti-discord` は、いまの `discord_bots` の JSON を今の `BotConfig` (`allowed_users`、`server_mentions`、`guilds` などの名前のまま) で読み、`Audience` に写して返す。
JSON の名前はアプリの設定画面との約束なので、`ioti-discord` の側に置き、core の型には持ち込まない。
発言のたびに読むので、設定の編集はすぐ効く (いまと同じ)。

チャンネルの規則は、発言をどの会話へ送るかだけを決める。
会話で使えるツールは規則に持たず、core の `tool_lists` (範囲ごとに許可するツールの名前の一覧、crate 分割の設計 5.4) に持つ (`docs/design-thread-unification.md` 3.4)。
P6 が `ChannelConfig` に足した `tier` と `image` は U1 で消し、`ChannelRule` にも写さない。
一覧は、チャンネルの会話を作るときに入口の層が入口の初期の一覧 (`Platform::channel_tools`、4.3) を thread の範囲に書き、あとは持ち主の組み込みコマンド (`/tool add 名前`、`/tool remove 名前`) で変わる。
どちらが正かという問題は、置き場所を一つにしたので起きない。

Discord スレッドの設定は、自分の `channels` の項目がなければ `parent` の項目を使う。
P6 の実装は親が分からないので発言のチャンネルだけで引いている (話者の設計書の P6 の注記)。
親は Discord の型からしか分からないので、入口が `ChannelRef::parent` に入れて渡す。

### 4.3 送る側

```rust
use futures::future::BoxFuture;

/// チャンネルの入口。ホストが `platform::register` で core に登録する。入口ごとに1つで、ボットは引数で指す。
pub trait Platform: Send + Sync {
    /// threads.platform、speakers.platform、events.origin の値。
    fn name(&self) -> &'static str;
    /// ボットの振り分けの規則 (4.2)。発言のたびに呼ぶ。
    fn audience(&self, bot_id: i64) -> Audience;
    /// チャンネルの会話を作るときに thread の範囲に書く、ツールの初期の一覧 (ioti-discord は CHANNEL_DEFAULT)。
    fn channel_tools(&self) -> &'static [&'static str];
    /// ボットがこの入口につながっている (つなぎかけを含む)。
    fn online(&self, bot_id: i64) -> bool;
    /// 文と添付を送る。分割と再試行は入口が行う。
    fn send<'a>(&'a self, bot_id: i64, to: &'a Address, out: Outgoing)
        -> BoxFuture<'a, anyhow::Result<()>>;
    /// 入力中の表示を出す (`true`) か止める (`false`)。出し続ける更新は入口が行う。
    fn typing(&self, bot_id: i64, at: &Address, on: bool);
    /// ボットの名前やアイコンが変わった。
    fn bot_changed(&self, _bot_id: i64) {}
    /// ボットが消された。接続、トークン、設定を消す。
    fn bot_removed(&self, _bot_id: i64) {}
}

pub struct Address {
    /// 送り先。チャンネルの会話への返事では threads.address、メインの会話の返事では返信先 (4.5)。どちらも入口が作った値で、core は中身を読まない。
    pub channel: String,
    /// この発言への返信にする (話者の設計書 6.4 の message reference)。
    pub reply_to: Option<String>,
}

/// 送る返事。`text` には、添付を見せる位置に印 (`reply::mark`) がある。
pub struct Outgoing {
    pub text: String,
    pub files: Vec<File>,
}

pub struct File {
    pub name: String,
    pub data: Vec<u8>,
}
```

送る側は、送信、入力中の表示、添付の三つである (添付は `Outgoing::files`)。
編集は入れない。
core に編集を呼ぶ所がないからである (8 章の案D)。

`channel_tools` を trait に置くのは、チャンネルの会話の初期の一覧が入口の種類で決まり、core は初期の一覧を持たないからである (crate 分割の設計 5.4.7)。
組み込みコマンドの既定の範囲 (同 5.4.5) は打った所で決まるので trait に置かないのと、ちょうど逆の理由である。

`send` を `async fn` にせず `BoxFuture` を返すのは、`dyn Platform` で呼ぶためである。
trait の `async fn` は Rust 2024 でも `dyn` にできない。
`futures` は core の依存にすでにある。

返事の組み立ては core と入口で次のように分ける。

- **core** (`core/src/reply.rs`、いまの `images.rs` の `prepare`、`generated`、`Roots`、印の関数と、`embeds.rs`)：返事に出してよいファイルを決め、埋め込みを展開し、画像を集め、見せる位置に印を置く。P5 の制限 (チャンネルの返信では埋め込みを展開せず、そのターンに作った画像だけを送る) もここにある。外に出してよいかはチャンネルの信頼の判断で、入口によらないからである。
- **入口** (`ioti-discord`)：印で文を分け (`split.rs`、`parts`)、添付をまとめ (`batches`)、上限を超える画像を縮め (`fit`)、長すぎる返事を1つのファイルにし、誰にも通知しない設定で送り、失敗を再試行する。どれも Discord の上限で決まるからである。

このため `fit` は `prepare` から外れ、入口が送る直前に呼ぶ。
縮めると拡張子が変わることがあるので、添付の名前の拡張子は入口が付け直す。
`images.rs` のテストは、この線で core のテストと `ioti-discord` のテストに分かれる。

### 4.4 core の入口の関数

```rust
/// 入口を登録する (名前ごとに1つ、あとの登録が勝つ)。
pub fn register(core: &Core, platform: Arc<dyn Platform>);

/// 入口が受け取った発言を、届いた順に渡す (一度に読み直した分は1回で)。
pub async fn receive(core: &Arc<Core>, bot_id: i64, platform: &str, batch: Vec<Incoming>);

/// 会話が入口にあるか (いまの discord::in_discord)。
pub fn away(core: &Core, bot_id: i64) -> bool;

/// ボットとして宛先に文を送る (いまの discord::send_to)。
pub async fn send_text(core: &Core, bot_id: i64, platform: &str, to: &Address, text: &str)
    -> anyhow::Result<()>;

/// フックを入れる (5 章)。
pub fn set_hook(core: &Core, hook: Arc<dyn InputHook>);

/// ターンが終わった。bots.rs が呼ぶ (crate の中だけ)。
pub(crate) fn turn_ended(core: &Arc<Core>, thread_id: i64, result: Option<(&str, StopReason)>,
    turn: &[router::Message]);
```

登録は `Core` の欄 (`Mutex<HashMap<&'static str, Arc<dyn Platform>>>`) に持つ。
入口のない Core (テストや、Discord を使わないホスト) では、`turn_ended` も `away` も何もしない。

`receive` は1通ずつ次の順に処理する。
いまの `take` の順と同じである。

1. `blocked` の人の発言を落とす。
2. フックに見せる (5 章)。`Handled` なら返事を同じチャンネルに送って次の発言へ。
3. `route` で行き先を決める。
4. 組み込みコマンド (`slash::builtin`) なら、書き手が持ち主 (`Audience::owners`) のときだけ、`CommandCx` (crate 分割の設計 5.4.5) を渡して実行し、答えを同じチャンネルに送る。`CommandCx::default_scope` は振り分け先の thread の範囲で、`Channel` ならそのチャンネルの thread (`thread::ensure_channel` で得たもの)、`Main` なら既定の会話の thread である。範囲を省いた `/tool` はここに効く。持ち主でない人の組み込みコマンドは、ふつうの発言として次の手順へ進む (話者の設計書 5.3)。ロールを設定したボット (`Audience::role`) には持ち主の区別がないので、`/` で始まる発言はいつもふつうの発言である。組み込みコマンドは Discord のスラッシュコマンドで受ける (4.8)。
5. 添付の画像を取りに行く (モデルが画像を受けるとき)。
6. 行き先へ渡す。`Main` は `bots::send_user_input` (origin は入口の名前)、`Channel` は `bots::send_channel_input` (P7。U1 の前の名前は `send_place_input`)、`Ambient` は呼ばれていない発言のバッファ (P8。次にチャンネルの会話へ渡す入力に、届いた順に入る)。
7. 取れなかった画像やスキルの誤りの知らせを同じチャンネルに送る。

話者の設計書で「Discord の受け口 (`inbox`) で行う」とした待ち合わせ (3.4) と、呼ばれていない発言のバッファ (3.6) も `receive` の側 (core) で持つ。
どちらもチャンネルの会話の振る舞いで、Discord の型を見ないからである。
入口は届いた順に `receive` を await するだけでよい。

### 4.5 メインの会話の返信先

いまはボットに1つの返信先 (`discord_state` の `channel_id`) を Discord のモジュールが持ち、`reply_channel` が「最新の利用者入力が Discord からか」と合わせて決めている。
返信先は会話の事実なので core に移す。
core の設定 `main_reply_to` に、ボットごとに `{ "platform": "discord", "channel": "<ChannelRef::address>" }` を持ち、`receive` が `Main` の発言を渡すたびに書く。
`channel` の値は入口が作った宛先で、送るときに `Address::channel` としてそのまま入口に返す (4.1)。
返す先の入口は、最新の利用者入力の origin (入口の名前) で決まる。

移すときは、`ioti-discord` が起動のときに一度だけ、`main_reply_to` が空なら `discord_state` の `channel_id` を、接続の番号を前に付けた `address` の形にして写す。
写さないと、移行の直後に持ち主が Discord で書く前に終わったターンの返事が、どこにも送られない。
`greet` が最初の DM のチャンネルを返信先に入れる処理 (`s.channel_id.get_or_insert`) は移さない。
返信先が使われるのは最新の利用者入力が Discord からのときだけで、そのときは必ずその発言が返信先を書いているからである。

報告カードとクイックフォームの投稿 (`watch`) と、その文の組み立て (`form_questions`、`report_notice`、`form_notice`、`render_card_notice`) も core に移し、メインの返信先へ `send` で送る。

### 4.6 入力中の表示

いまは発言を取り込んだときに表示を始め、`turn_ended` で止め、止め忘れに備えて8秒ごとにボットの状態 (`idle` か `blocked`) を見ている。
core は会話の状態を知っているので、状態を見て止める判断は core に移す。

- 会話に入力を渡したとき：返信先があれば `typing(at, true)`。
- 会話の状態が `idle` か `blocked` になったとき (`Handle::set_status`)：`typing(at, false)`。

入口は、`true` から `false` までの間、Discord の表示を8秒ごとに出し直し、30 分で打ち切る。
チャンネルごとの表示 (話者の設計書 6.4) は、宛先ごとに表示を持てばそのまま得られる。

### 4.7 core に残る Discord という名前

次のものは Discord という名前を持ったまま core に残す。
どれも twilight の型ではなく、文字列か列挙の名前である。

| もの | 残す理由 |
|---|---|
| origin の値 `discord`、`threads.platform` の値 | 保存済みのデータの値である。入口の名前 (`Platform::name`) と同じ文字列として扱う。同じ値を持つ `speakers.platform` は、台帳ごと `ioti-discord` の表に移る (4.1) |
| 前置きとツールの説明の「Discord」(`prefix.rs`、`tools/reports.rs`) | メインの会話の前置きとツール一覧は1バイトも変えない (話者の設計書 7.1)。キャッシュの鍵が変わるからである |
| `i18n::Msg::Discord*` | 利用者に見せる文言の表は1つにまとめる。`ioti-discord` も core の `Msg` を使う |
| `CoreEvent::DiscordChanged` | アプリが受けている。`ioti-discord` が送る |
| `notify.rs` の Discord の webhook | チャンネルの入口ではない (8 章の案H) |

一方、判断に Discord の名前を使う所は入口の名前で書き直す。

| いま | 書き直し |
|---|---|
| `thread::last_user_input` の `origin IN ('human', 'discord')` | `origin NOT IN ('bot', 'system', 'note')` (人が書いた行)。いまの origin の値では同じ結果になる |
| `thread::infer_origin` の kind `channel` を `discord` とみなす所 | チャンネルの `platform` |
| `bots::send_place_input` の `origin: "discord"` | チャンネルの `platform` |
| `bots::run_turn` の `from_discord`、`forms::discord_hint`、`forms::answer_from_discord` | `origin != "human"` で判定し、名前を `from_chat`、`chat_hint`、`answer_from_chat` にする |
| `discord::in_discord`、`discord::turn_ended`、`discord::forget_bot`、`discord::bot_updated` (core の中からの呼び出し) | `platform::away`、`platform::turn_ended`、`Platform::bot_removed`、`Platform::bot_changed` |

### 4.8 Discord のスラッシュコマンド

`/tool`、`/compact`、`/memory sync` は、Discord のアプリケーションコマンドとして登録する。
`/` で始まるふつうの発言を解釈する動き (4.4 の手順 4) は、ロールを設定していないボット (ioti app) のためにそのまま残る。
ロールを設定したボットでは、その発言はふつうの発言として会話に入る。

登録は `ioti-discord` の `commands.rs` が持つ。
セッションの開始 (`Ready`) のたびに、組み込みの三つとホストが足したものを、グローバルのコマンドとして一度に送り、前にあったものを置き換える。
変更があったときだけ送る比較はしない。
`/tool` は文字列のオプション `args` (範囲と足し引き。省くと一覧)、`/compact` は文字列のオプション `focus`、`/memory` はサブコマンド `sync` を持つ。
説明は UI の言語 (`i18n::lang`) の日本語か英語である。

interaction (`INTERACTION_CREATE`) は次の順で処理する。

1. 使える人か判定する。発言の `route` と同じ条件である。`blocked_users` の人は断る。`BotConfig.role` があれば、そのロールを持つ人だけで、サーバーでは interaction の `member.roles` (と `@everyone` のサーバー id) を見る。DM の interaction には member がないので、発言の入口と同じ `dm_roles` (`guild_member` の REST) で引く。`role` がなければ `owners` の人だけである。使えない人には本人にだけ見える (ephemeral) 応答で断り、何も実行しない。
2. 使える人には、実行より先に deferred 応答を返す (Discord は3秒しか待たない。圧縮と記憶の統合は長い)。
3. 対象の会話は、interaction が来たチャンネルの会話である (`platform::command_cx`。DM ならそのユーザーの DM の会話で、なければ作る)。`role` のないボットの持ち主の DM だけは、発言と同じくメインの会話になる。
4. 実行は発言の組み込みコマンドと同じ関数 (`slash::run`、`done_text`。`platform::run_command` に共通化した) で、結果の文字列を応答の本文に編集して返す。2000字を超えるときは続きを followup で送る。応答はメンションで誰も呼ばない。

ホストは `ioti_discord::add_command(core, HostCommand)` でコマンドを足せる。
`HostCommand` は名前、説明、文字列のオプション (`HostOption`。選択肢を持てる) と、`HostCall` を受けて応答の文字列を返す非同期の処理 `run` である。
`HostCall` は `core`、`bot_id`、対象の会話の `thread_id`、`user_id`、`channel_id`、`guild_id`、オプションの値を持つ。
`run` は手順 1 の判定を通ったあとに呼ばれ、そのあとは手順 2 から 4 と同じ扱いである。ホストはボットごとの判定を自分で足さなくてよい。
組み込みと同じ名前 (`tool`、`compact`、`memory`) は足せない。登録は次のセッションの開始で送るので、`start` の前に足す。
`/model` と `/effort` のような個別のコマンドは、この口を使うホストが書く。ioti-core には入れない。

`HostCall` はこれに加えて次を持つ。

- `rest: Rest`。Discord の REST の口である。`add_role`、`remove_role` (サーバーのメンバーのロール)、`members` (サーバーのメンバー一覧。新しいほうへ ID 順で最大1000件、`after` で区切れる。Discord の開発者ポータルでアプリの Server Members Intent を有効にしていないとエラーになる。接続側の intent は変えない)、`member` (メンバー1人とその持つロール。この intent は要らない)、`messages` (チャンネルの過去の発言。新しい順で最大100件、`before` で区切れる)、`send` (任意のチャンネルへ。2000字ごとに分け、誰にも通知しない)、`send_buttons` (ボタンの行つきの発言)、`edit` (ボット自身の発言の本文とボタンの書き換え)。`Rest` は複製でき、コマンドの応答のあとも使える (一定時間後のロール解除、時間切れでボタンを外す、など)。呼び出しのたびに接続を引くので、再接続をまたいで使える。接続がなければエラーを返す。起動時の仕事のように `HostCall` がない場面では `rest(core, bot_id)` で得る。
- オプションの型。`HostOption::kind` は `String` (既定)、`User`、`Channel`、`Integer` (`min`、`max` で範囲) を取り、値はどれも文字列として `options` に入る (ユーザーとチャンネルは id、整数は10進)。`HostCall::integer(name)` で整数に読める。

ボタンは `add_button_handler(core, prefix, handler)` で受ける。`custom_id` の最初の `:` より前が `prefix` のハンドラに渡り、`ButtonPress` (押した人、チャンネル、発言の id と本文、`custom_id`、`rest`) を受けて `ButtonReply` を返す。`Update` は押されたボタンのある発言を書き換え (`buttons` が `Some(vec![])` ならボタンを外す)、`Private` は押した人にだけ見える文を返し、`Ignore` は何も変えない。押した人は、コマンドと同じ `allowed` の判定を通った人だけである。ハンドラのないボタン (再起動で登録が消えたものなど) は、押した人にだけ見える断りを返す。Discord は3秒しか待たないので、重い処理は `Ignore` を返してから `rest` で行う。

チャンネルごとの設定は `BotConfig::channels` (`mode`、`reply_rate`) をそのまま使う。`set_channel(core, bot_id, channel_id, |c| ...)` が設定 `discord_bots` を書き換え、次の発言から入口の判定 (`Audience`) に効く。アプリの設定画面と同じ保存先なので、画面にも見える。`BotConfig::channel_mode` は、そのチャンネルに実際に効くモード (自分の指定、なければ `default_mode`) を返す。`role` のないボットで初めて `listen` のチャンネルができるときは、MESSAGE_CONTENT の intent が接続時に決まるので、再接続が要る。

## 5. フックの一般化

P6b の `DiscordHook` を、入口によらないフックにする。

```rust
/// 入口が受け取った発言を、振り分けと LLM の前に見る。ホストが1つ入れる (最初の1回だけ効く)。
pub trait InputHook: Send + Sync {
    /// `mode` は公開のサーバーのチャンネルのモード。DM と公開でないサーバーでは None。
    fn on_input(&self, bot_id: i64, platform: &str, msg: &Incoming, mode: Option<Mode>) -> HookResult;
}

pub enum HookResult {
    Pass,
    /// 処理した。発言は thread にもバッファにも入らない。Some はその文を同じチャンネルに送る。
    Handled(Option<String>),
}
```

呼ぶ位置は P6b と同じで、ボットの発言、自分の発言、種類の違う発言、`blocked` の人の発言を落としたあと、チャンネルのモードと持ち主の一覧を見る前である (4.4 の手順の2)。
前の三つは入口が落とし、`blocked` は core が落とす。
`Handled` の発言は、返信先も動かさない (いまと同じ)。
フックは受信の処理の中で同期に呼ぶので、時間のかかる処理はフックが自分でタスクを起こし、あとで `platform::send_text` で返す (話者の設計書 9.3 と同じ)。

`HookMessage` の項目は `Incoming` に次のように移る。

| `HookMessage` | `Incoming` と引数 |
|---|---|
| `id` | `id` (文字列) |
| `channel_id`、`guild_id` | `channel.id`、`channel.group` (文字列) |
| `author_id`、`author_name` | `author.id`、`author.name` |
| `content` (ボットのメンションを含む) | `text` (ボットのメンションを除く) |
| `mentions_bot` | `mentioned` |
| `mode` | 引数の `mode` |

`content` からボット自身のメンションを除くのは、`<@id>` の書き方が Discord のものだからである。
udamanami はいま、生の本文が `!` で始まるかでコマンドを見分けている (`udamanami/app/src/lib.rs` の `msg.content.starts_with('!')`、事実)。
ボットのメンションを除いた本文で見分けると、「@まなみ !dice」のようにメンションを前に置いた発言もコマンドになる。
メンションしてコマンドを打つ人にとって自然な方向の違いなので、生の本文は `Incoming` に持たせない。
ほかの人へのメンション (`!cclemon <相手>` の相手) は本文に残る。

udamanami のコマンドのうち、Discord の機能そのものを使うもの (ボタンと collector の `cclemon`、ロールの `jail`、発言の編集と削除のログ) は、core のフックでは表さない。スラッシュコマンドは `ioti-discord` が登録と interaction の受信を持ち、ホストは名前と処理だけを渡す (4.8)。
これらはホストが `ioti-discord` を直接使って書く。
そのために `ioti-discord` は、P11 で次の二つを公開する。

- `ioti_discord::http(core, bot_id) -> Option<Arc<twilight_http::Client>>`：そのボットの接続の HTTP クライアント。
- `ioti_discord::subscribe(core) -> broadcast::Receiver<(i64, Arc<twilight_gateway::Event>)>`：gateway の生のイベント。

ホストは Discord を知っていてよいので、twilight の型をそのまま出す。
core を通さないので、core のインターフェースに編集やボタンを足さずに済む。
P11 まで使う所がないので、P11 で足す。

この線引きには udamanami 側の費用がある。
udamanami のボタンはいま serenity で書かれていて、接続を `ioti-discord` に一本化すると twilight で書き直すことになる。
同じトークンで二本の gateway 接続を張るのは避けるので (棚卸しの 1.2)、serenity の接続を残す道はない。
話者の設計書の決定8 (接続は ioti-core 側が持つ) を選んだ時点でこの費用は決まっていて、この設計で増えるものではない。

## 6. フレームワークとホストの線引き

| 機能 | core | ioti-discord | ホスト |
|---|---|---|---|
| gateway の接続、インテント、再接続、閉じた理由 | | ○ | |
| トークンの確かめと保存 (`discord-bot-<id>`)、アプリの持ち主を持ち主の一覧に入れる | | ○ | アプリはトークンを入れる画面 |
| 接続の状態 (`Status`、`DiscordChanged`)、招待の URL | | ○ | アプリが表示する |
| 名前とアイコンを Discord に合わせる、最初の DM | | ○ | |
| 再接続のあとの読み直し、渡した発言の印 (`discord_state`) | | ○ | |
| Discord の発言を `Incoming` に訳す (メンション、返信、表示名、Discord スレッドの親、接続ごとの `address`、書き手のロールの ID) | | ○ | |
| 話者の台帳 (`speakers`) と話者の登録、`speaker` と `discord_role` の範囲の種類 (crate 分割の設計 5.7) | | ○ | |
| チャンネルの会話のツールの初期の一覧 (`CHANNEL_DEFAULT`、`Platform::channel_tools`) | | ○ | |
| 設定の JSON (`discord_bots`) を読み、`Audience` に写す | | ○ | アプリは設定画面 |
| 文の分割、添付のまとめ、画像を縮める、長い返事をファイルにする、通知しない、再試行 | | ○ | |
| 入力中の表示を出し続ける | | ○ | |
| 振り分け (`route`)、呼び名、`blocked` | ○ | | |
| フックを呼ぶ所と順 | ○ | | フックの中身 (udamanami) |
| 組み込みコマンド (`/tool` を含む)、スキルの展開 | ○ | | |
| 添付の画像を取りに行き、モデル向けに縮める | ○ | | |
| 発言の頭の印、待ち合わせ、呼ばれていない発言のバッファ (P7、P8) | ○ | | |
| 返事に出してよいファイル、埋め込みの展開、画像を集める (P5 の制限) | ○ | | |
| 返信先、入力中の表示を出す時期、`<no-reply/>` なら送らない | ○ | | |
| 報告カードとフォームを返信先に投稿する | ○ | | |
| 組み込みのスラッシュコマンドの登録と interaction の受信、許可の判定 (4.8) | | ○ | |
| ホスト独自のスラッシュコマンドの中身 (udamanami の `/model` など) | | 口だけ (`add_command`) | ○ |
| ボタン、ロール、発言のログ (udamanami) | | 生の口だけ (P11) | ○ |
| dice、calc、var、代筆などの `!` のコマンド (udamanami) | | | ○ (`InputHook`) |
| 起動 (`Core::open`、`ioti_discord::start`、フックを入れる) | | | ○ |

ホストに残るものをホストごとにまとめる。

- **ioti app**：起動のときに `ioti_discord::start` を呼ぶ。トークン、状態、再接続の Tauri コマンドは `ioti_discord` の関数を呼ぶ。設定画面が `discord_bots` を読み書きする。フックは入れない。
- **udamanami**：`Core::open` で core を開き、`ioti_discord::start` の前に `platform::set_hook` で `InputHook` を入れる。`!` のコマンドと代筆はフックで、スラッシュコマンドは `ioti_discord::add_command` で足し、ボタン、ロール、発言のログは `ioti_discord` の生の口で書く。計算の変数や発言のログはホストの SQLite に持つ (棚卸しの K3、Q4)。

## 7. 移行の順序

### 7.1 いま走っている作業との関係

P6 (#292、Discord の設定と振り分け、`blocked_users`、`route`) は b40e550 で `main` に入った。
この設計を書いた時点では、P4 (#290、記憶の範囲) と P5 (#291、公開のチャンネルの安全装置) が走っていた。その後 P5 は cfc0957、P4 は 4d86688 で `main` に入った。

- P5 は `core/src/discord/images.rs` と `embeds.rs` (チャンネルの返信で埋め込みとローカル画像を送らない) と組み込みコマンドの扱いを直す。この設計で移すファイルそのものなので、P5 が入る前に移すと、どちらかを書き直すことになる。
- P4 は記憶のファイル (`memory.rs`、`tools/memory.rs`、`recall.rs`、`consolidate.rs`) が中心だが、`update_pass` を会話ごとにするために `bots.rs` の `run_turn` にも触れうる。この設計も `run_turn` の `turn_ended` の呼び出しを直す。

このため、移行は P4 と P5 が `main` に入ってから始める。
話者の設計書の段階の番号に合わせ、P6 と P7 の間に P6c と P6d を入れる。
P6b (コマンドのフック) はすでに入っているので、その次の文字を使う。

thread の統合 (U1、`docs/design-thread-unification.md`) とツールの一覧のコマンド (U2) も `bots.rs`、`places.rs`、`thread.rs`、`slash.rs` に触れる。
P6c と同時に走らせると衝突するので、U1 と U2 を先に入れてから P6c を始める (同 5.2)。
P6c は、最初から thread_id とチャンネルの名前 (`ChannelRef`、`Route::Channel`、`thread::ensure_channel`) の上に書く。

crate 分割の設計 7 章の段では、P6c と P6d は S7 に当たる。
U1 は S2 から S5 より先に入り (S1 とは並行してよい)、U2 はツールの一覧と `/tool` の段 S5 として入る (thread の設計書 5.2)。
このため P6c を始める時点で、crate の名前は S0 で `ioti_core` に改まり、範囲の種類のレジストリ (S4)、`/tool` と `CommandCx` (S5)、crate ごとのスキーマ (S6) がそろっている。

### 7.2 P6c 入口を core に作る

core の中の整理で、twilight はまだ core にある。
アプリから見た挙動は変えない。

- `core/src/platform.rs` を足す：`Incoming`、`ChannelRef`、`Author`、`Attachment`、`Address`、`Outgoing`、`File`、`Audience`、`Mode`、`ChannelRule`、`Platform`、`InputHook`、`HookResult`、`register`、`receive`、`away`、`send_text`、`set_hook`、`turn_ended`。
- `route`、`addressed` の呼び名の判定、`hooked`、組み込みコマンド、画像の取り込み、`watch` とカードの文、返信先、入力中の表示の時期を `discord/mod.rs` から `platform.rs` に移す。
- `images.rs` の `prepare`、`generated`、`Roots`、印の関数と `embeds.rs` を `core/src/reply.rs` に移す。`split.rs`、`parts`、`batches`、`fit` は `discord/` に残す。
- `discord/mod.rs` は `Platform` を実装し、Discord の発言を `Incoming` に訳して `receive` に渡す作りにする。`BotConfig` を `Audience` に写す。
- `Core::discord_hook` の欄は入口の層 (`platform.rs`) の欄に移し、`platform::set_hook` で入れる (crate 分割の設計 4 章の `lib.rs` の行)。`DiscordHook` は `InputHook` に替える。使っているホストはまだないので、別名は残さない。
- 話者の登録を、入口の層でなく Discord のコードに置く。Discord のコードが書き手を台帳に登録して `Author::speaker` に入れ、書き手のロールの ID を `Author::roles` に、接続ごとの宛先を `ChannelRef::address` に入れる (4.1)。
- `Platform::channel_tools` に `CHANNEL_DEFAULT` を返させ、入口の層がチャンネルの会話を作るときに `thread::ensure_channel` へ渡す (4.2)。
- 4.7 の表のとおり、判断に Discord の名前を使う所を直す。
- `main_reply_to` を足し、`discord_state` の `channel_id` を一度だけ写す (4.5)。

テストは次の形にする。

- 話者の設計書 7.3 のとおり、既存のテストが通ることを完了の条件にする。
- `route` とフックのテスト (`a_public_server_sorts_messages_by_the_channels_mode` など) は、入力を twilight の `Message` から `Incoming` に替えて `platform.rs` に移す。場合と期待する結果は1対1で変えない。入力の型が変わるのは関数が移るためで、挙動の変更ではない。
- Discord の発言を `Incoming` に訳すテスト (ボット自身のメンションを除く、返信先がボットか) を `discord/` に足す。
- 送ったものを記録する偽の入口 (`Platform` の実装) を core のテストに足し、メインの会話の返事が返信先に送られることを twilight なしで確かめる。P7 の「二つのチャンネルの返事がそれぞれのチャンネルに行く」もこの偽の入口で書ける。

### 7.3 P6d Discord を ioti-discord に移す

ファイルを移すだけで、中身は変えない。

- `core/src/discord/` (P6c のあとに残る twilight の部分) を `discord/src/` に移し、ワークスペースの `members` に `discord` を足す。
- `core/Cargo.toml` から `twilight-gateway`、`twilight-http`、`twilight-model` を消し、`discord/Cargo.toml` に移す。`core/src/lib.rs` の `pub mod discord` を消す。
- ioti app の変更 (`ioti-discord` を依存に足し、`ioti_core::discord` を `ioti_discord` に替える) を同じ日に入れる。アプリは path 依存なので、core の変更だけが先に入るとアプリのビルドが通らない。アプリの変更は my-harness の作業として、ioti-core の P6d と対で起票する。
- 話者の台帳の表 (`speakers`) の `CREATE` を `ioti-discord` のスキーマ (crate 分割の設計 6.2 の `Schema`) に移し、`speaker` と `discord_role` の範囲の種類を `ioti-discord` が登録する (同 5.7、S7)。
- 確かめ方：`cargo tree -p ioti-core` に twilight が出ないこと。core のテストと `ioti-discord` のテストと、アプリの `cargo test` と `bun run build` が通ること。

P6c と P6d を一つにしないのは、P6c は一つの crate の中で挙動が変わらないことをテストで示せる整理で、P6d は二つのリポジトリにまたがる機械的な移動だからである。
分けておけば、P6d で壊れたときに原因が移動だけに絞れる。

### 7.4 P7 以降の読み替え

| 段階 | core | ioti-discord |
|---|---|---|
| P7 Discord のチャンネルごとの送受信 | `receive` の `Channel` (印、待ち合わせ)、チャンネルの返信先と返信の `reply_to`、チャンネルごとの入力中の表示、`<no-reply/>` なら送らない | 話者の登録と表示名 (台帳)、書き手のロールの ID、Discord スレッドの親 (`parent`)、返信の message reference、チャンネルの読み直しとチャンネルごとの印 |
| P8 listen のモード | 呼ばれていない発言のバッファ、`reply_rate` | `listen` のチャンネルか呼び名があるときに MESSAGE_CONTENT のインテントを足す |
| P9 ルーティンの宛先 | チャンネルへの発火 | 変更なし |
| P10 アプリの画面 | 変更なし | 変更なし (アプリが `discord_bots` の新しい項目を書く) |
| P11 udamanami を載せる | 変更なし | `http` と `subscribe` の生の口 (5 章) |

P7 の大半が core に入るので、P7 のテストは偽の入口で書け、Discord の HTTP を偽装する `fake_discord` は送信の形 (分割と添付) を見るテストだけに残る。
P7 は実装済みで、決めた細部は話者の設計書の P7 にある。チャンネルの会話の thread を接続に結ぶために、`Setup` に `channel_thread` と `connection` を足した (ホストの側の実装が要る)。

P8 の再接続の読み直しには一つ注意がある。
4.1 のとおり入口は渡した発言の印を進めるので、再起動で消えた呼ばれていない発言のバッファを読み直しで取り戻すには、印より前の発言を「文脈だけ」として渡す区別が要る。
いまは使う所がないので、`Incoming` には足さない。
P8 でバッファを取り戻す方法を決めるときに、その区別を足すか、バッファを取り戻さないかを決める。
P8 で、取り戻さないと決めた (`Incoming` に区別は足さない)。
接続が切れていた間に書かれた発言は印より後なので、読み直しでそのまま届き、バッファに入る。
理由と細部は話者の設計書の P8 にある。

### 7.5 この順にする理由

抽象を P7 より先に入れる理由は、P7 が入口の仕組みのいちばん大きな利用者だからである。
P7 を先にすると、待ち合わせ、話者の登録、チャンネルごとの返信先を `discord/mod.rs` に書いてから core に移すことになり、同じものを二度書く。
抽象が先なら、P7 は最初から core に入り、偽の入口でテストできる。

P4 と P5 を待つ理由は 7.1 に書いた。
P4 と P5 が入るまでの間に P6c の作業を始めないのは、どちらも移すファイルに触れていて、並行させると片方の作業が書き直しになるからである。

## 8. 採らなかった案

### 案A 振り分けを入口に置く

入口が `Main`、`Place`、`Ambient` を決めてから core に渡す案である。
core のインターフェースは、いまの `send_user_input` と `send_place_input` で足りる。
採らない理由は二つある。
一つは、フックを振り分けの手前で呼ぶ順を守るには、入口が「フックを呼ぶ、振り分ける、渡す」を正しい順で呼ぶ必要があり、その順を入口ごとに守らせることになる点である。
`receive` 一つに入れれば、順は core が一か所で守る。
もう一つは、待ち合わせ、呼ばれていない発言のバッファ、入力中の表示の時期が、どれも会話の振る舞いで入口によらない点である。
入口に置くと、入口ごとに同じものを書く。

### 案B 設定の JSON を core が読む

core が `discord_bots` の JSON を直接読み、`Platform::audience` を置かない案である。
core が Discord の設定の名前 (`guilds`、`server_mentions`) とその保存場所を知ることになる。
設定はアプリの画面と `ioti-discord` の間の約束なので、`ioti-discord` に置き、core には意味だけ (`Audience`) を渡す。

### 案C フックを ioti-discord に置く

いまの `DiscordHook` を `ioti-discord` に移し、twilight の型のままホストに見せる案である。
dice や calc は本文だけを見るので、Discord の型は要らない。
フックを呼ぶ位置 (振り分けの手前) は core の `receive` の中にあるので、フックも core に置くのが筋である。
Discord の機能そのものを使うコマンドは、フックではなく `ioti-discord` の生の口で書く (5 章)。

### 案D 編集、削除、リアクションを trait に入れる

送る側に編集を入れる案である。
core に編集を呼ぶ所はない。
返事は最後に一度だけ送り、途中経過を流していないからである。
udamanami の interaction の edit_response は Discord の機能で、ホストが生の口で書く。
返事を途中から流す (送ってから編集で伸ばす) ことにしたときに、そのとき足す。
`send` の戻り値に送った発言の id を返す形にもしない。
使う所がないからである。

### 案E 入口をボットごとのオブジェクトにする

接続ごと (ボットごと) に `Platform` のオブジェクトを登録する案である。
ボットの追加と削除のたびに登録を出し入れすることになり、トークンを入れたときの再接続も core の登録を通ることになる。
入口ごとに1つにして、ボットは引数で指すほうが、core の登録が変わらず単純である。

### 案F 送る側をイベントにする

core が `CoreEvent` で「ターンが終わった、この文を送れ」を出し、入口が購読して送る案である。
イベントの購読は遅れると `Lagged` で落ちうる (`discord::watch` が `RecvError::Lagged` を読み飛ばしている)。
返事は落とせないので、直接呼ぶ trait にする。

### 案G core の feature で Discord を切り替える

`core` に `discord` の feature を置き、udamanami とアプリが有効にする案である。
core のソースに twilight が残り、「core は twilight を知らない」にならない。

### 案H Discord の webhook の通知も入口に通す

`notify.rs` の Discord の通知を、入口の `send` で持ち主の DM に送る案である。
webhook の通知はチャンネルと関係がなく、Discord のボットを持たない人も使っている出口である。
入口に通す理由が今はないので、変えない。

### 案I core の中の Discord という名前を全部消す

origin の値、前置きの文、`Msg::Discord*`、`CoreEvent::DiscordChanged` を入口によらない名前にする案である。
前置きの文を変えるとメインの会話のキャッシュが崩れ、origin の値を変えると保存済みの行の書き換えが要り、`DiscordChanged` を変えるとアプリを直すことになる。
入口は Discord だけで、名前を替えて得るものがないので、判断に使う所だけを直す (4.7)。

### 案J ioti-discord を別のリポジトリにする

core と同じワークスペースに置かず、別のリポジトリにする案である。
`Incoming` や `Platform` を変えるたびに二つのリポジトリの版を合わせることになる。
ワークスペースに置けば一つのコミットで済み、ホストの取り込みも一つのリポジトリで済む (3.1)。

## 9. 話者の設計書との関係

話者の設計書は、Discord の接続を core の Discord モジュールが持つ前提で書かれている。
この設計で次のように読み替える。

- 6 章の「Discord モジュール」のうち、振り分け (6.2)、返信先 (6.4)、待ち合わせ (3.4)、呼ばれていない発言のバッファ (3.6)、`<no-reply/>` で送らない判断 (3.5) は core の `platform.rs` に入る。インテント (6.3) と Discord の型の読み方は `ioti-discord` に入る。
- 9.3 と決定8 の「core のフック」は、`InputHook` (5 章) である。Discord の接続を持つのは `ioti-discord` である。
- 8 章の段階は、P6 と P7 の間に P6c と P6d が入り (7.2、7.3)、P7 以降は 7.4 の表のとおりに分かれる。

話者の設計書の側には、この文書への参照と、上の読み替えに当たる箇所の注記だけを足した。

## 10. 実装で決めたこと (P6c と P6d、task #366)

P6c と P6d は crate 分割の設計の S7 として入った。
この設計が決めていなかった細部と、この設計から変えた所を書く。

### 10.1 置き場所

- 入口の層は `core/src/platform.rs`、返事の組み立ては `core/src/reply.rs` (と `core/src/reply/embeds.rs`) にある。Discord の入口は `discord/` の crate (`ioti-discord`、lib 名 `ioti_discord`) にある。`cargo tree -p ioti-core` に twilight は出ない。
- 報告カードとクイックフォームの投稿 (4.5 の `watch`) と、その文の組み立て (`form_questions`、`report_notice`、`form_notice`、`render_card_notice`) は、`platform.rs` でなく ioti app の側の `forms.rs` に置いた (`forms::post_in_chat`。`app::register` が起こす)。crate 分割の設計 4 章で `forms.rs` と `reports.rs` は ioti app のものなので、core の入口の層に置くと S8 でまた動かすことになるからである。送り先は入口の層の `platform::main_address` (会話が入口にあるときの入口の名前と宛先) で引き、`platform::send_text` で送る。
- `Platform` の関数は 3 章のとおりボットの id を受ける。ボットの既定の会話の thread は、入口の層の中の一か所 (`platform.rs` の `main_thread`、`bots::get`) で引く。S8 でホストが渡す形に替えるときは、ここだけを直せばよい。
- `turn_ended` は `turn_ended(core, bot_id, result, turn)` にした。呼ぶのは、ioti app の `TurnHooks::turn_ended` (既定の会話のときだけ) である。返事に出してよいファイルの作業ディレクトリ (`Roots::cwd`) は、ボットの行でなく `TurnSetup::cwd` から読む。
- 4.7 の「core の中からの呼び出し」の書き直しは `platform::away`、`platform::turn_ended`、`platform::bot_changed` (登録した入口すべての `Platform::bot_changed`)、`platform::bot_removed` (入口すべての `Platform::bot_removed` と、そのボットの `main_reply_to` を消す) である。
- `Core::discord_hook` の欄は `Core::platforms` (`platform::Platforms`、入口の表、フック、入力中の表示) になった。`DiscordHook` と `HookMessage` は消した (使っているホストはない)。
- `ChannelKey` の項目は文字列 (`group`、`id`) にした。`Mode` は core の型で、Discord の設定の JSON と同じ綴り (`off`、`mention`、`listen`) で読み書きできる。設定の JSON の型 (`BotConfig`、`ChannelConfig`) は `ioti-discord` にあり、`BotConfig::audience` が `Audience` に写す。

### 10.2 振り分けと受け取り

- 振り分けの場合と結果は P6 のテストと1対1で同じである (`platform/tests.rs`)。Discord スレッドの規則の親からの引き継ぎ (4.2) は、`ChannelRef::parent` に値があるときだけ効く。Discord の発言からは親が分からないので、S7 の時点の `ioti-discord` は `parent` を入れていなかった。P7 で、公開のサーバーの発言にはチャンネルの情報を引いて `parent` と `name` を入れるようにした (話者の設計書の P7)。
- 呼び名は、ボットのメンションを除いた本文の頭で見る。メンションで始まる発言はもともとメンションで呼ばれているので、結果は変わらない。
- フックに見せる本文は、5 章のとおりボットのメンションを除いたものである。
- 渡した発言の印 (`discord_state` の `last_message_id`) は、4.1 のとおり入口が落とさずに core に渡した発言すべてで進める。

### 10.3 話者とロール

- 話者の台帳に載せるのは、会話に届きうる発言の書き手だけにした。DM、公開のサーバー (`guilds`)、ボットへのメンションか返信のどれかである。それ以外 (公開でないサーバーで、ボットに向けていない発言) の書き手は台帳に書かず、`Author::speaker` は 0 で渡す。4.1 は渡す発言すべてを登録すると書いているが、GUILD_MESSAGES のインテントでは、ボットのいるサーバーのすべての発言が届く。会話に関わらない人の表示名を発言のたびに台帳に書くことになるので、避けた。いまの振り分けでは、この線の外の発言は `Ignore` になるか、フックにしか見えない。
- 台帳への登録は `speakers::register` (なければ足し、あれば表示名と `last_seen_at` を書き直す) である。表示名は、サーバーのニックネーム、表示名 (`global_name`)、ユーザー名の順に、空でない最初のものである。
- 書き手のロールは、発言の `member.roles` とサーバーの ID (`@everyone`) である。i64 に収まらない ID はログに出して捨てる。ロールは台帳に持たず、`ioti-discord` がプロセスの間だけ、Core と話者ごとに最後の発言のロールを覚える (`roles::seen`)。`discord_role` の種類は、ツールの一覧ではターンの話者それぞれのロールに `group = 話者の番号` を付けて返し、記憶ではターンの話者のロールを重ねずに返し、スキルでは何も返さない。前置きの順序は 45 (`speaker` の 40 の次)、前置きの記憶の節には出さない。名前 (`label`) はロールの ID の文字列である。GUILD_ROLE_DELETE を受けると `scopes::forget(("discord_role", id))` を呼ぶ。
- S7 の時点では振り分けのチャンネルの会話がつながっていなかった (P7 でつないだ) ので、話者のいるターンはなかった。`discord_role` の種類を登録しても、ツールの定義、前置き、記憶のツールの説明は変わらない (`memory_add` が `discord_role` を出すのは、記憶に見えるロールがあるときだけである)。

### 10.4 送る側

- メインの会話の返信先は、設定 `main_reply_to` にボットの id ごとの `{"platform", "channel"}` で持つ (`platform::main_reply_to`、`set_main_reply_to`)。`ioti_discord::register` が、`main_reply_to` にそのボットの項目がなければ `discord_state` の `channel_id` を `<ボットの id>/<チャンネルの id>` の形で写し、写したあと `discord_state` から `channel_id` を消す。これで一度だけになる。再接続のあとの読み直し (`catch_up`) は、`main_reply_to` の Discord のチャンネルを読む (P7 で、チャンネルの会話のあるチャンネルも、チャンネルごとの印から読むようにした)。
- 入力中の表示は、入口の層が thread ごとに覚える。メインの会話に入力を渡したときに `typing(at, true)`、`turn_ended`、入力を渡せなかったとき、会話の列の状態が `idle` か `blocked` になったとき (`turns.rs` の `Handle::set_status_if` が `platform::status_changed` を呼ぶ) に `typing(at, false)` を送る。止めたターンの終わりは、次の入力が待っていれば `waiting` になるので、表示は続く。Discord の側は 8 秒ごとの出し直しと 30 分の打ち切りだけを持ち、ボットの状態を見て止める判断 (20 秒たって `idle` か `blocked` なら止める) はなくした。
- `fit` は返事を送る直前に `ioti-discord` が呼ぶ (`images::fitted`)。添付の名前は `reply::prepare` が画像の形式 (`ioti_router::sniff_image`) の拡張子で付け、縮めて形式が変わったときは入口が拡張子を付け直す。縮めても `MAX_FILE` に収まらない画像は、いままでは Markdown の画像のまま文に残ったが、いまは印の位置から外れて送られず、「送れなかった画像」の知らせに数える。8 MiB を超えて縮めても収まらない画像だけの違いである。画像でない添付 (埋め込みの長い文) は縮めない。

### 10.5 4.7 の書き直し

- `thread::last_user_input` は `origin NOT IN ('bot', 'system', 'note')`、`turns::send_channel_input` の origin はチャンネルの `platform` (`scopes::intern` で `&'static str` にする)、`forms::discord_hint` と `answer_from_discord` は `chat_hint` と `answer_from_chat` (判定は `origin != "human"`、`answered_via` には最新の発言の origin を書く) にした。ツールの答えと前置きの文は1バイトも変えていない。
- 表にない所で、チャンネルの量の上限 (`channel::over`) が発言を `origin = 'discord'` で数えていたのを、その thread の `platform` と同じ origin で数える形にした。いまの値では同じ数になる。

### 10.6 スキーマと起動

- `speakers` の `CREATE` は `discord/schema/15_speakers.sql` にあり、`ioti_discord::SCHEMA` (名前 `discord`) で当てる。core は ioti-discord を名指しできないので、`Core::open` が他の crate のスキーマの並び (`hosts`) を受けるようにした。当てる順は core、`hosts`、ioti app (`app::SCHEMA`、S8 までは core の crate の中) である。crate 分割の設計 6.2 の `Core::open(.., setup, &[&ioti_discord::SCHEMA, &app::SCHEMA])` のうち、`setup` と `app::SCHEMA` を渡すのは S8 である。テストとホストの試験のために `Core::open_in_memory_with` も足した (`open_in_memory` は形を変えていない)。
- ホストは `Core::open(.., &[&ioti_discord::SCHEMA])` の直後、ターンが動く前に `ioti_discord::register(&core)` を呼び、そのあとで `ioti_discord::start` を呼ぶ。`register` は入口と、範囲の種類 `speaker` と `discord_role` を登録し、返信先を一度だけ写す。`speaker` の種類はチャンネルのターンのツールの一覧を絞る安全装置でもあるので、ターンより後に登録すると、その間のターンで話者の一覧が効かない。そのため `start` (いまの ioti app では起動の最後) でなく、開いた直後に登録する。
- core のテストは ioti-discord を使えないので、`agent::testutil` に代わりのもの (台帳の表の `SPEAKERS`、同じ見出しと規則の `speaker` の種類) を置き、`testutil::core` (ioti app の Core) が両方を入れる。ゴールデン (`u1_golden`、`s2_golden`) は一致したままである。
