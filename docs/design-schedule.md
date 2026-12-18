# 設計: 1回きりのスケジュール (`schedule_*` ツール)

task #960 の成果物である。
コードは変えていない。
読んだコードは ioti-core の `main` の ee790b7 と、それを使う ioti app (`/Users/naot/programs/my-harness` の e92b9c7) と udamanami (`/Users/naot/programs/udamanami` の c6346c2) の呼び出し側である。
本文で「事実」として書くことはコードで確かめた。
確かめていないことは「推測」と書き、確かめ方を添えた。
ファイルは絶対パスで示す。
ioti-core のファイルは、main の checkout (`/Users/naot/programs/ioti-core`) のパスで書く。

## 言葉の使い方

- **ルーティン**：いまある cron 式による定期実行 (`/Users/naot/programs/ioti-core/core/src/routines.rs`)。
- **スケジュール**：この設計で足す、指定した時間のあとか指定した時刻に1回だけプロンプトを会話へ積む仕組み。ツールの名前は `schedule_` で始める。
- **会話**、**既定の会話**、**チャンネル**、**チャンネルを持つ会話**：`/Users/naot/programs/ioti-core/docs/design-thread-unification.md` と同じ意味である。
- **crate 分割の設計**：`/Users/naot/programs/ioti-core/docs/design-crate-split.md`。章は「crate 分割の設計 5.5」のように引く。
- **system 入力**：`turns::enqueue` で会話に積む、利用者の発言でない入力 (`Input::System`)。ターンでは `<system-input>` で包まれる。

## 1. 目的

ボットが「あとで確かめる」「あとで続きをする」ための受け皿を作る。
いまはその手段がルーティンしかない。
ルーティンは cron 式専用なので、1回だけ起きたいボットは次のどちらかをしている (課題の報告による)。

- `bash` の `sleep` で待ち、そのあいだターンを占有する。
- `routine_create` で作り、プロンプトに「終わったら `routine_delete` で消す」と書き添える。消し忘れると毎日、毎年などの周期で動き続ける。

`bash` の `sleep` は禁止しない。
ボットがターンを終えて待てる道を用意し、ツールの説明でそちらへ誘導する。

## 2. いまの仕組み (事実)

### 2.1 ルーティンのデータ

表は `/Users/naot/programs/ioti-core/core/schema/10_threads.sql` の `routines` である。

```sql
CREATE TABLE IF NOT EXISTS routines (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  cron TEXT NOT NULL,
  prompt TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  last_run_at INTEGER,
  last_result TEXT
);
```

`last_result` はあとから足した列で、`/Users/naot/programs/ioti-core/core/src/db.rs` の `ADDED_COLUMNS` が `ALTER TABLE` で足す。
宛先は `thread_id` だけで、ボットの列はない (crate 分割の設計 5.5)。
`Routine::bot_id` は表の列でなく、読むときに `memory::own_bot` で thread から引く (`with_bot`)。
thread が消えると行も消える (`ON DELETE CASCADE`)。
ボットを消すと thread が消えるので、ルーティンも消える (`/Users/naot/programs/my-harness/src-tauri/src/bots.rs` の `delete`)。

### 2.2 ルーティンの発火

`routines::start` が分ごとのタイマーを回す。
毎分0秒に起き、前回から今回までに cron の発生があるルーティン (`due`) を `fire` に渡す。
アプリを閉じていたあいだの発生はやり直さない (`start` の doc コメント)。

`fire` は次の順に動く。

1. `last_run_at` に今の時刻を書く。
2. ``Routine #<id> (`<cron>`):`` の行とプロンプトを改行でつないだ文面を `turns::enqueue(core, thread_id, text, Some(tx), 0)` で会話に積む。
3. ターンの返事を最長30分 (`RESULT_TIMEOUT`) 待つ。
4. 返事の先頭3行 (300字まで) か、失敗の文 (`i18n::Msg::Routine*`) を `last_result` に書く。
5. `CoreEvent::RoutineEnded { routine_id, thread_id, text, failed }` を出す。

ioti app は `RoutineEnded` を受け、種類 `routine_result` の通知を出す (`/Users/naot/programs/my-harness/src-tauri/src/app.rs` の `routine_ended`)。
返事を待つ者がいるターンは `TurnEnded::awaited` が真になり、app はそのターンの返事の通知 (`bot_reply`) を出さない (同じファイルの `reply_ended`)。
未読の数は付ける (`/Users/naot/programs/my-harness/src-tauri/src/unread.rs` の `reply_ended`)。

### 2.3 system 入力が会話に入るまで

`turns::enqueue` は会話の列 (メモリ上の `mpsc`) に `Input::System` を送るだけである (`/Users/naot/programs/ioti-core/core/src/turns.rs`)。
会話がターン中なら、system 入力は待って次のターンにまとめて入る。
ターンが始まると、まとめた system 入力を `<system-input>` で包み、一つの user の行として `events` に origin `system` で書く (`thread::append_input`)。
モデルを呼ぶ前に書くので、モデルの設定が壊れていても入力は失われない (同じファイルのコメント)。
再起動で途中になったターンは `turns::start` が `Input::Resume` で続ける。

一方、列で待っているあいだの system 入力はメモリにしかない。
ターンが始まる前にアプリが終わると、その入力は消える。
ルーティンにもこの穴がある。

チャンネルを持つ会話に積んだ system 入力は、そのチャンネルの会話のターンになり、返事はそのチャンネルに送られる。
ルーティン側に特別な処理はなく、会話のターンの仕組みでそうなる (`/Users/naot/programs/ioti-core/core/src/platform/tests.rs` の `a_routine_of_a_channel_posts_its_reply_there`)。

### 2.4 ルーティンのツールと使える会話

ツールは `routine_list`、`routine_create`、`routine_update`、`routine_delete`、`routine_run` の5つで、`/Users/naot/programs/ioti-core/core/src/tools/routines.rs` にある。
`register_base` (`/Users/naot/programs/ioti-core/core/src/tools/mod.rs`) が登録するので、ツールの一覧 (`tool_lists`) で外さない会話はすべて持つ。

会話が触れるのは自分のルーティンだけである。
自分のルーティンとは、その会話の thread を宛先にするものと、同じ接続のチャンネルの会話を宛先にするもの (`Destinations`) である。
ほかの会話のルーティンは「存在しない」と答える。
`channel` の引数にチャンネルの住所を渡すと、そのチャンネルの会話を宛先にできる。

チャンネルを持つ会話の初めのツールの一覧 (`/Users/naot/programs/ioti-core/discord/src/lib.rs` の `CHANNEL_DEFAULT`) にルーティンのツールはない。
そこで話す誰もが使えてしまうからである。
持ち主が名前で足すことはできる。

タスクはルーティンのツールを持たない。
タスクのツールは `task_tools` (`/Users/naot/programs/my-harness/src-tauri/src/tasks.rs`) が組み、ツールのレジストリからは `tools::names()` (コーディングのツールと `image_generate`) だけを取るからである。

### 2.5 ホストの起動

ルーティンのタイマーはホストが起こす。

- ioti app：`/Users/naot/programs/my-harness/src-tauri/src/lib.rs` の `start_core` が、`bots::start` (中で `turns::start`)、`tasks::start` のあとに `routines::start` を呼ぶ。
- udamanami：`/Users/naot/programs/udamanami/manami/src/main.rs` が `turns::start` のあとに `ioti_core::routines::start` を呼ぶ。

### 2.6 app の API と画面

Tauri のコマンドは `routines_list`、`routine_create`、`routine_update`、`routine_delete` の4つである (`/Users/naot/programs/my-harness/src-tauri/src/commands/bots.rs`)。
app の `routines::list(core, bot_id)` はボットの既定の会話のルーティンだけを返す (`/Users/naot/programs/my-harness/src-tauri/src/routines.rs`)。
チャンネルを宛先にしたルーティンは画面に出ない。
画面はボットの画面のタブ `routines` (`/Users/naot/programs/my-harness/src/views/BotView.tsx` の `Routines`) で、開いたときに一覧を読む。
ルーティンの変化を知らせるイベントはない。
会話の画面では、system 入力は折りたたんだブロックで出る (`/Users/naot/programs/my-harness/src/views/Transcript.tsx`)。

## 3. 決定の一覧

| 論点 | 決定 | 節 |
| --- | --- | --- |
| ツールの構成 | `schedule_create`、`schedule_list`、`schedule_cancel` の3つ。変更と即時実行のツールは作らない | 4 |
| 時間の指定 | `after` (今からの時間、`15m`、`2h30m` など) か `at` (日時) のどちらか一つ | 4.4 |
| タイムゾーン | ルーティンと同じく、ホストの機械のローカル時刻。結果には時差を付けて出す | 4.4 |
| データ | 新しい表 `schedules`。`routines` は広げない | 5 |
| 発火後 | 会話が受け取ったことを確かめたら行を消す。履歴は会話そのものに残る | 6.1、6.4 |
| アプリが止まっていたあいだに時刻を過ぎたもの | 次に起動したときにすぐ発火し、遅れを文面に書く | 6.5 |
| 再起動で失われた発火 | 起動時に会話へ入っていないものを発火し直す | 6.6 |
| 結果の伝え方 | 返事を待たない。ほかの返事と同じ道 (未読、`bot_reply` の通知、Discord) で伝わる | 6.8 |
| 宛先 | 作った会話。`channel` で同じ接続のチャンネルの会話も選べる (ルーティンと同じ) | 4.1、4.6 |
| タスク | 使えない (ルーティンと同じ) | 4.6 |
| 画面との境界 | core が `schedules` モジュールとイベント `ScheduleChanged` を出す。app はスケジュール専用の一覧と取り消しのコマンドを持つ | 7 |

## 4. ツールの仕様

ツールの説明、引数の説明、結果、エラーは英語で書く。
`/Users/naot/programs/ioti-core/core/src/i18n.rs` の方針 (エラー、プロンプト、ツールの説明、system 入力は英語のまま) に合わせる。
時刻の書き方は、どの結果でも `2026-05-01 09:00:00 +09:00` (ローカル時刻と時差) にする。
以下、この書き方を「時刻の表記」と呼ぶ。

### 4.1 `schedule_create`

引数は次のとおりである。

| 引数 | 型 | 必須 | 意味 |
| --- | --- | --- | --- |
| `prompt` | string | はい | 発火したときに会話に積む文。空白だけは不可 |
| `after` | string | `at` とどちらか一つ | 今からの時間 (4.4) |
| `at` | string | `after` とどちらか一つ | 発火する日時 (4.4) |
| `channel` | string | いいえ | 宛先のチャンネルの住所。省くとこの会話。意味と検査は `routine_create` の `channel` と同じ |

検査は次の順に行い、最初に引っかかったものをエラーにする。

1. `after` と `at` のちょうど一つがある。どちらもない、または両方あると `` Give exactly one of `after` and `at`. ``。
2. `after` か `at` が読める (4.4)。読めないときは受け付ける形を添えたエラー。
3. 発火の時刻が今より後である。過ぎた `at` は `` `at` is in the past. Now <時刻の表記>. ``。今の時刻を添えるのは、ボットが日付を知らないことがあるからである (`/Users/naot/programs/ioti-core/core/src/prefix.rs` と `/Users/naot/programs/my-harness/src-tauri/src/bots.rs` に、前置きへ今日の日付を入れる箇所は見つからなかった。チャンネルの発言の印には日時が付く)。
4. `prompt` が空でない。
5. `channel` が自分の宛先にある (`Destinations`)。ないときは `routine_create` と同じく、宛先にできるチャンネルの一覧を添える。

結果は次の形にする。

```text
Created: #12 2026-05-01 09:00:00 +09:00 (in 15 min). Now 2026-05-01 08:45:00 +09:00.
```

チャンネルを宛先にしたときは、`routine_create` と同じく末尾に `` , in `1/50` #general `` を足す。
残りの時間は `in 40 s`、`in 15 min`、`in 2 h 5 min`、`in 3 d 4 h` のように、大きい単位から二つまで出す。

ツールの説明は次の文にする。

```text
Wake yourself once later: `prompt` is queued to you at one time (`after` a duration from now, or `at` a date
and time), here or, with `channel`, in your conversation in that channel. Use it instead of waiting inside a
tool (such as `sleep` in bash) when you need to check back later: end your turn, and the prompt starts a new
one. It runs once and then goes away by itself; for a repeating schedule use routine_create. If the app was not
running at that time, it runs as soon as the app starts again and the prompt says how late it is. Write the
prompt so it makes sense with no other context.
```

`routine_create` の説明にある「頼まれていないものを作る前に利用者に聞く」は入れない。
スケジュールの主な使い道はボットが自分の続きを予約することで、1回で消えるので、消し忘れによる害がないからである。

### 4.2 `schedule_list`

引数は `id` (integer、省略可) だけである。

`id` を省くと、自分のスケジュール (4.6 の範囲) を発火の時刻の順に並べる。
1行目に今の時刻を出す。
最後に、チャンネルを宛先にできるときは `routine_list` と同じくチャンネルの一覧を出す。

```text
Now 2026-05-01 08:46:02 +09:00.
#12 2026-05-01 09:00:00 +09:00 (in 13 min): check the CI of PR #34
#13 2026-05-01 08:45:00 +09:00, fired, waiting for the conversation to take it: say good morning, in `1/50` #general
Channels a schedule can post in (`channel`): `1/50` #general
```

各行にはプロンプトの1行目を80字まで出す。
ルーティンの一覧は cron 式で見分けがつくが、スケジュールは時刻しかなく、取り消す相手を選ぶのにプロンプトが要るからである。
発火したが会話がまだ受け取っていないもの (6.1) は `fired, waiting for the conversation to take it` と出す。
1件もないときは `No schedules. Create one with schedule_create.` と出す。

`id` を渡すと、その1件の行、作った時刻、プロンプトの全文を出す。
自分のものでない id は、ルーティンと同じく `Schedule #<id> does not exist. Call schedule_list for your schedules.` と答える。

ツールの説明は次の文にする。

```text
List your schedules that have not run yet (one-time prompts queued to you later, from schedule_create): the
current local time, then `#id time (in ...)` with the start of the prompt and the channel for one that posts in
a channel, then the channels a schedule can post in. With `id`: the full prompt. A schedule goes away once it
has run; its prompt and your reply stay in the conversation. You cannot see other bots' schedules.
```

### 4.3 `schedule_cancel`

引数は `id` (integer、必須) だけである。

まだ発火していないスケジュールを消す。
結果は `Cancelled. It was:` に続けて、`schedule_list` の `id` 付きと同じ詳細を出す。
消すと戻せないので、作り直せるように全文を返す (`routine_delete` と同じ考え)。

発火済みで会話が受け取る前のもの (6.1) は取り消せない。
会話の列はメモリ上の `mpsc` で、入った入力を取り出す口がないからである (2.3)。
このときは `Schedule #<id> has already fired; its prompt is queued to the conversation and cannot be taken back.` と答える。

ツールの説明は次の文にする。

```text
Cancel a schedule that has not run yet. The result shows it in full, so it can be created again.
```

### 4.4 時間の指定

`after` は、数と単位の組を1つ以上並べた文字列である。

- 単位は `s` (秒)、`m` (分)、`h` (時間)、`d` (日) の4つ。
- 組は空白をはさんでもよい (`2h30m` と `2h 30m` は同じ)。
- 合計が1秒以上であること。
- 読めない例：`15` (単位なし)、`1.5h` (小数)、`15min` (知らない単位)。エラーは `` `after` must be like `90s`, `15m`, `2h30m` or `1d`. `` にする。

`at` は次の二つの形を受け付ける。

- `YYYY-MM-DD HH:MM` と `YYYY-MM-DD HH:MM:SS`：ホストの機械のローカル時刻 (`chrono::Local`)。
- RFC 3339 の時差付きの日時 (`2026-05-01T09:00:00+09:00`)：書かれた時差で読む。

ローカル時刻が夏時間の切り替えで二つあるときは早いほう (`earliest`) を取り、存在しないときはエラーにする。
日本の時刻に夏時間はないので、ioti app では起きない。

タイムゾーンをホストのローカル時刻にするのは、ルーティンの cron 式と揃えるためである (`routines::due` は `Local` で比べる、事実)。
結果に必ず時差を付けるので、ボットは読み違えに気づける。

時刻だけの指定 (`09:00` を「次の9時」と読むこと) は受け付けない。
今日か明日かを道具が決めると、9時5分に「9時」と書いたボットの意図が黙って翌日にずれるからである。
ボットは結果とエラーに出る今の時刻で日付を知れる。

`after` と `at` を読む関数は `schedules::when` として core に置き、単体テストをそこに書く (7.1)。
`humantime` などの crate は足さない。
今の依存 (`chrono`) と20行ほどの手書きで足りるからである。

### 4.5 `routine_create` の説明の変更

`routine_create` の説明の末尾に `For a single run at one time, use schedule_create instead.` を足す。
プロンプトに消す指示を書き添えて `routine_create` で作る使い方は、ツールの説明の側で止める。

### 4.6 使える会話

スケジュールのツールも `register_base` で登録する。
ツールの一覧で外さない会話は、ルーティンのツールと同じくすべて持つ。

自分のスケジュールの範囲はルーティンと同じにする。
その会話の thread を宛先にするものと、同じ接続のチャンネルの会話を宛先にするもの (`Destinations`) である。
`channel` を持たせるのは、1回だけチャンネルに投稿したいとき (18時に告知する、など) にも、ボットが `routine_create` と消す指示の組み合わせに戻らないようにするためである。
`Destinations` はいまのコードをそのまま使う (7.1)。

チャンネルを持つ会話の初めの一覧 (`CHANNEL_DEFAULT`) には足さない。
ルーティンと同じく、そこで話す誰もがボットを好きな時刻に起こせてしまうからである。
持ち主は名前で足せる。
足したチャンネルの会話では、`Destinations` が空なので、宛先はその会話だけになる。

タスクには持たせない。
理由は三つある。

1. タスクのツールは `task_tools` が組み、ルーティンのツールもない (2.4)。
2. タスクの thread のターンは app のタスクの実行の仕組み (`/Users/naot/programs/my-harness/src-tauri/src/tasks.rs`) が回し、core の会話の列 (`turns::enqueue`) は使わない。タスクの thread に system 入力を積むと、タスクの仕組みの外でその thread のターンが走る (推測。確かめるには、タスクの thread に `turns::enqueue` するテストを書き、タスクの状態と報告の流れを通るかを見る)。
3. タスクのターンの終わりは報告とマージの合図であり、「ターンを終えて待つ」使い方と合わない。

タスクの待ちが要るときは、タスクを持つボットがスケジュールを作り、起きたら `task_message` などで続ける。

## 5. データモデル

`/Users/naot/programs/ioti-core/core/schema/10_threads.sql` の `routines` の後に、新しい表を足す。

```sql
-- A prompt queued once to `thread_id` at `run_at` (`schedules.rs`). fired_at: when it was queued to the
-- conversation; the row goes once the conversation has taken it (its system input is in `events`).
CREATE TABLE IF NOT EXISTS schedules (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  run_at INTEGER NOT NULL,
  prompt TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  fired_at INTEGER
);
```

時刻の列はどれも、ほかの表と同じく UNIX 時刻のミリ秒 (`now_ms`) である。
索引は付けない。
行は待っているスケジュールだけで、発火すると消えるので、表は小さいままだからである。

`CREATE TABLE IF NOT EXISTS` で足すだけなので、移行のコードは要らない。
既存の DB には空の表ができる。

### 5.1 `routines` を広げない理由

`routines` に `run_at` を足し、`cron` が NULL の行を1回きりとする案は採らない。
理由は次のとおりである。

- `cron` は `NOT NULL` で、SQLite では制約を変えられない。表を別名に退避して作り直す移行 (S4 の `s4_set_aside` と同じ形) が要り、app の `app::schema` も `routines` を退避の対象として扱っている。
- `enabled`、`last_run_at`、`last_result` はスケジュールに意味がない。1回きりの行では使わない列が増え、`due`、`line`、画面の `Routine` 型がどちらの行かで分岐する。
- 画面で定期実行と1回きりを分けて出すとき (7.3)、表が別なら一覧の API も型も初めから別になる。

### 5.2 Rust の型

`/Users/naot/programs/ioti-core/core/src/schedules.rs` に置く。

```rust
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Schedule {
    pub id: i64,
    /// Where the prompt goes.
    pub thread_id: i64,
    /// The bot whose memory is the thread's own (`memory::own_bot`); 0 for none.
    pub bot_id: i64,
    /// When it fires (ms).
    pub run_at: i64,
    pub prompt: String,
    pub created_at: i64,
    /// When it was queued to the conversation; None while it waits.
    pub fired_at: Option<i64>,
}
```

`bot_id` はルーティンと同じく列でなく、読むときに `memory::own_bot` で引く。
app がボットの名前で出すためである。

## 6. 発火とライフサイクル

### 6.1 状態

スケジュールの状態は二つで、`fired_at` で見分ける。

- **待ち**：`fired_at` が NULL。`schedule_cancel` で消せる。
- **発火済み**：`fired_at` がある。会話の列に積んだが、会話がまだ受け取っていない (ターンが始まっていない)。取り消せない。

会話が受け取ると行は消える (6.4)。
完了の状態や履歴の行は持たない。
発火した事実とプロンプトは会話に system 入力として残り、ボットの返事もその後に続くので、会話そのものが履歴になる。
画面でも会話の中に折りたたんだブロックで出る (2.6)。
行を消すので、表に完了した行がたまらず、自動で整理する規則も要らない。

### 6.2 タイマー

`schedules::start(core)` が一つのループを回す。
ルーティンの分ごとのタイマーには載せない。
`after: "30s"` のような短い待ちが最大1分遅れると、`sleep` の代わりにならないからである。

ループの1回は次のとおりである。

1. 発火済みの行のうち、会話が受け取ったものを消す (6.4)。
2. 起動して最初の1回だけ、残った発火済みの行を待ちに戻す (6.6)。
3. `fired_at IS NULL AND run_at <= now` の行を `run_at`、`id` の順に発火する (6.3)。
4. 待ちの行の最も早い `run_at` (`SELECT MIN(run_at) FROM schedules WHERE fired_at IS NULL`) までの時間と60秒の短いほうだけ眠る。そのあいだに起こされたらすぐ次の回に進む。

眠りを60秒で切るのは二つの理由による。
一つは、Mac がスリープしたあいだ tokio の `sleep` の時計が進まないことである (推測。Rust の `Instant` は macOS で `CLOCK_UPTIME_RAW` を使い、スリープ中は止まる。確かめるには、`after: "5m"` で作って3分後にスリープし、10分後に復帰して発火までの時間を見る)。
60秒で切れば、復帰から60秒以内に時刻を見直す。
もう一つは、機械の時計が変わったときも60秒以内に追いつくことである。
比べるのは毎回の `now_ms()` なので、時刻の判定そのものは時計に従う。

起こす仕組みは `static WAKE: tokio::sync::Notify` とし、`create_in` と `cancel` のあとに `WAKE.notify_waiters()` を呼ぶ。
新しいスケジュールがいま眠っている時刻より早いとき、ループが眠りを切って計算し直すためである。
`notify_waiters` は待っている者をすべて起こし、許可を残さない。
テストで一つのプロセスに Core が複数あっても、ほかの Core のループが余計に1回回るだけで害はない。
ループが眠りに入る直前に作られた分を取りこぼしても、60秒の上限で拾われる。

### 6.3 発火

`fire(core, schedule)` は次の順に動く。

1. `UPDATE schedules SET fired_at = ?now WHERE id = ?id AND fired_at IS NULL` を実行する。変わった行が0なら、その間に取り消されたので何もしない。
2. 文面 (下記) を `turns::enqueue(core, thread_id, text, None, 0)` で会話に積む。返事は待たない (6.8)。
3. `CoreEvent::ScheduleChanged` を出す (7.2)。

`turns::enqueue` が失敗したら、`fired_at` を NULL に戻し、`tracing::error!` に残す。
次の回 (最長60秒後) にもう一度発火する。
`turns::enqueue` が失敗するのは、会話の列を作るときの DB の読み出し (`thread::channel`、`memory::own_scope`) が失敗したときだけである (事実)。
thread が消えたときは行も消えている (`ON DELETE CASCADE`)。

文面は次の形にする。

```text
Schedule #12 (set 2026-05-01 08:45:00 +09:00 for 2026-05-01 09:00:00 +09:00, now 2026-05-01 09:00:01 +09:00):
check the CI of PR #34
```

発火が `run_at` より1分以上遅れたときは、括弧の中の末尾に `, 6 h 12 min late` を足す。
先頭の `Schedule #<id> (` は、会話が受け取ったかを確かめる印にも使う (6.4)。
`chain` は 0 にする。
ルーティンと同じく、利用者の入力に続くものでなく時刻から始まる入力だからである。

### 6.4 会話が受け取ったことの確かめ方

発火済みの行は、その会話の `events` に印が入ったら消す。

```sql
DELETE FROM schedules
WHERE fired_at IS NOT NULL
  AND EXISTS (
    SELECT 1 FROM events e
    WHERE e.thread_id = schedules.thread_id
      AND e.origin = 'system'
      AND e.created_at >= schedules.fired_at
      AND e.body LIKE '%Schedule #' || schedules.id || ' (%'
  )
RETURNING id, thread_id;
```

消した行ごとに `ScheduleChanged` を出す。

この形にするのは、会話の列に system 入力が入ったことは分かっても、ターンが始まって `events` に書かれた時点を外から受け取る口がないからである (2.3)。
返事を待つ `oneshot` を使えば終わりは分かるが、それを使うとターンが `awaited` になり、app が返事の通知を出さなくなる (2.2、6.8)。
`events` はターンが始まるときに必ず書かれ (2.3)、追記だけの表なので、印を探せば受け取ったかが確実に分かる。
`events` の `body` は `router::Message` の JSON で、印の `Schedule #12 (` は JSON の文字列の中でもそのまま残る。
`#12` の後の空白と括弧があるので、`#123` の行とは混ざらない。
`idx_events_thread` (`thread_id, id`) があるので、探すのはその会話の行だけである。

### 6.5 アプリが止まっていたあいだに時刻を過ぎたもの

次に起動したとき、ループの最初の回 (6.2 の手順3) で `run_at <= now` の行としてそのまま発火する。
文面には予定の時刻、今の時刻、遅れ (6.3) が入るので、ボットはまだ意味があるかを自分で判断できる。

ルーティンと違ってやり直すのは、スケジュールが「あとで続きをする」という約束だからである。
黙って消えると、ボットが続きをしないまま誰も気づかない。
これは `routine_create` に消す指示を書き添える使い方と同じ失敗であり、この機能で無くしたいものである。

期限切れにして消す案と、スケジュールごとに選ばせる案は採らない (8 章)。

### 6.6 再起動で失われた発火のやり直し

起動したとき、6.4 で消えずに残った発火済みの行は、列で待っているあいだにアプリが終わって失われた発火である (2.3)。
ループの最初の1回だけ、6.4 のあとに `UPDATE schedules SET fired_at = NULL WHERE fired_at IS NOT NULL` で待ちに戻す。
続く手順3で、ほかの過ぎた行と同じく発火し直す (6.5)。

この順なので、受け取ってからターンの途中でアプリが終わったものは6.4で消え、二重には発火しない。
そのターンは `turns::start` が `Input::Resume` で続ける (2.3)。
ルーティンには同じ穴があるが、この設計では直さない (8 章)。

忘却 (Forget) は `events` の行を消すか、本文を書き換える (`/Users/naot/programs/my-harness/src-tauri/src/forget.rs`、事実)。
会話が受け取ってから6.4で行が消えるまで (最長60秒) のあいだに忘却がその system 入力の印を消すと、次の起動でそのスケジュールはもう一度発火する。
このあいだは短く、忘却は利用者が選んだ内容を消す操作なので、扱わない。
また、忘却は `routines` を探さない (事実) ので、スケジュールのプロンプトも探す対象にしない。
待っているスケジュールのプロンプトに消したい内容があれば、利用者は取り消しで消せる (7.3)。

### 6.7 消えるとき

スケジュールの行が消えるのは次の三つだけである。

- 会話が受け取ったとき (6.4)。
- `schedule_cancel` か app の取り消しのコマンドで消したとき (待ちのものだけ)。
- 宛先の thread が消えたとき (`ON DELETE CASCADE`)。ボットを消したときもこれで消える (2.1)。

### 6.8 結果の伝わり方

スケジュールは返事を待たず、`RoutineEnded` に当たるイベントも通知も持たない。
スケジュールで始まったターンの返事は、ほかの返事と同じ道で伝わる。

- 既定の会話：その会話を画面に出していなければ未読が付き、種類 `bot_reply` の通知が出る。持ち主が Discord にいるとき (`platform::away`) は返事が Discord に届き、OS の通知は出ない (2.2 の `reply_ended`)。
- チャンネルを持つ会話：返事はそのチャンネルに送られる (2.3)。持ち主への通知はない (app の `reply_ended` は既定の会話だけを扱う、事実)。

ルーティンの通知の形 (題名 `<ボット名>: routine #<id>` と返事の要約) に揃えない理由は二つある。
一つは、スケジュールの多くはボットが自分の続きのために作るもので、起きたあとの返事は普段の返事と同じ扱いが自然なことである。
もう一つは、返事を待つとそのターンが `awaited` になり、app が普段の通知を止めるので、スケジュール専用の通知の種類、題名、文言を app に足すことになるからである。

## 7. UI と API の境界

### 7.1 core の公開 API

`/Users/naot/programs/ioti-core/core/src/schedules.rs` に置き、`/Users/naot/programs/ioti-core/core/src/lib.rs` に `pub mod schedules;` を足す。

```rust
/// A schedule of the conversation on `thread_id`, firing at `run_at` (ms); it must be later than now and
/// `prompt` must not be empty.
pub fn create_in(core: &Core, thread_id: i64, run_at: i64, prompt: &str) -> anyhow::Result<Schedule>;
pub fn get(core: &Core, id: i64) -> anyhow::Result<Schedule>;
/// The schedules of the conversation on `thread_id`, by `run_at` then id; every schedule for None.
pub fn list_in(core: &Core, thread_id: Option<i64>) -> anyhow::Result<Vec<Schedule>>;
/// Deletes a schedule that has not fired (`DELETE ... WHERE id = ?1 AND fired_at IS NULL`) and returns it.
/// An error for one that has fired or does not exist.
pub fn cancel(core: &Core, id: i64) -> anyhow::Result<Schedule>;
/// The time `after` (a duration from `now`) or `at` (a date and time) names: exactly one of them (4.4).
pub fn when(after: Option<&str>, at: Option<&str>, now: DateTime<Local>) -> anyhow::Result<DateTime<Local>>;
/// The timer (6.2). `routines::start` calls it.
pub fn start(core: Arc<Core>);
```

`create_in` と `cancel` は、成功したら `ScheduleChanged` を出し、`WAKE` で起こす。
`fire` と6.4、6.6の処理は `pub(crate)` にし、テストから呼べるようにする。

`schedules::start` は `routines::start` の先頭から呼ぶ。
ホストに新しい呼び出しを足させないためである。
ioti app と udamanami はどちらも `routines::start` を呼んでおり (2.5)、ホストが呼び忘れるとスケジュールは作れるのに黙って発火しなくなる。
入口を一つにすれば、その失敗が起きる余地がない。
`routines::start` の doc コメントには「スケジュールのタイマーも起こす」と書く。

ツールは `/Users/naot/programs/ioti-core/core/src/tools/schedules.rs` に置き、`register_base` で `routines::NAMES` と同じ形で登録する。
`Destinations` は `/Users/naot/programs/ioti-core/core/src/tools/routines.rs` のまま `pub(super)` にして共有する。
`Destinations::listed` の文 `Channels a routine can post in` は、呼ぶ側が名詞 (`routine`、`schedule`) を渡す形にする。

### 7.2 イベント

`/Users/naot/programs/ioti-core/core/src/events.rs` の `CoreEvent` に次を足す。

```rust
/// A schedule (`schedules.rs`) was created, cancelled, fired or taken by its conversation; read the list again.
ScheduleChanged {
    schedule_id: i64,
    /// Where its prompt goes.
    thread_id: i64,
},
```

ルーティンの画面は開いたときに読むだけだが (2.6)、スケジュールはボットが作り、時刻が来ると勝手に消える。
画面を開いたまま一覧が古くならないように、変化をイベントで出す。
app はいま `CoreEvent` を `_ => {}` 付きで match しているので (`/Users/naot/programs/my-harness/src-tauri/src/app.rs`)、足してもコンパイルは壊れない。
画面 (`/Users/naot/programs/my-harness/src/api.ts`) は知らない `type` を無視する。

### 7.3 ioti app の側

app の変更はこのタスクの範囲の外で、ここでは境界だけを決める。

- `/Users/naot/programs/my-harness/src-tauri/src/schedules.rs` を足し、`ioti_core::schedules::*` を再公開して、`list(core, bot_id)` を置く。`list` はボットのすべての会話 (`bots::conversations`、既定の会話とチャンネルを持つ会話) のスケジュールを返す。ルーティンと違ってチャンネルの会話も含めるのは、ボットが `channel` で作ったスケジュールを持ち主が見て取り消せるようにするためである。
- Tauri のコマンドは `schedules_list(bot_id)` と `schedule_cancel(id)` の二つにする。画面から作るコマンドは、頼まれていないので作らない。
- `/Users/naot/programs/my-harness/src/api.ts` の型は `Schedule { id, thread_id, bot_id, run_at, prompt, created_at, fired_at }` とし、`Routine` と別にする。
- `ScheduleChanged` を受けて一覧を読み直す。
- 画面の形 (ルーティンのタブの中に分けて出すか、別のタブにするか) は、作る前に持ち主と決める。この設計では決めない。

app には、ツールが増えることに伴う変更も要る。

- `/Users/naot/programs/my-harness/src-tauri/src/bots.rs` のテストの `ORCHESTRATION` に3つの名前を足す。
- `/Users/naot/programs/my-harness/src-tauri/src/testdata/s2_tools_golden.json` と `/Users/naot/programs/my-harness/src-tauri/src/testdata/u1_golden.json` を作り直す (どちらも `routine_update` を含む、事実)。
- 役割の文の `Messages wrapped in <system-input> come from routines, your tasks or other bots` (`/Users/naot/programs/my-harness/src-tauri/src/bots.rs`) を `routines, schedules, your tasks or other bots` にする。

### 7.4 udamanami

`routines::start` から起こすので、コードの変更は要らない。
ツールの一覧で外していなければ、会話はスケジュールのツールを持つ。
udamanami はサーバーで動くので、ローカル時刻がその機械の設定になる (推測。サーバーのタイムゾーンは確かめていない。確かめるには udasaba で `date +%Z` を見る)。
結果に時差が出るので、ボットは読み違えに気づける。

## 8. 見送った案

- **ルーティンに1回きりの印を足す** (`routine_create` に `once` を足す、`routines` に `run_at` を足す)：5.1 の理由で採らない。ツールを分けると、説明で「繰り返すならルーティン、1回ならスケジュール」と言い分けられる。
- **アプリが止まっていたあいだに過ぎたものを期限切れにして消す**：黙って続きが失われる (6.5)。ボットに伝えるなら発火して伝えるのが早い。
- **過ぎたときの扱いをスケジュールごとに選ばせる** (`if_missed: run | skip`)：作るときのボットは、どれだけ遅れるかを知らない。起きたときのボットは遅れを知っている (6.3) ので、そこで判断させるほうが正しく決まり、引数も増えない。
- **返事を待って要約を通知する** (ルーティンの `fire` と同じ形)：6.8 の理由で採らない。
- **完了した行を残して履歴にする**：会話が履歴になる (6.1)。残すと、整理の規則や上限を新しく決めることになる。
- **`schedule_update` と `schedule_run`**：1回きりなので、取り消して作り直せば足りる。今すぐ動かしたいなら、ボットはそのターンで行えばよい。
- **時刻だけの `at`** (`09:00`)：4.4 の理由で採らない。
- **ルーティンの分ごとのタイマーに載せる**：6.2 の理由で採らない。
- **ルーティンの「列で待つあいだに失われる」穴も直す**：ルーティンは次の周期で動くので害が小さく、このタスクの範囲の外である。直すなら 6.4、6.6 と同じ形が使える。
- **数や連鎖の上限** (1会話のスケジュールの数、スケジュールで起きたターンが作れる数)：頼まれていない。ボットが自分を5分ごとに起こして様子を見るのは正しい使い方である。
- **`bash` の `sleep` を禁止する、または説明で止める**：課題の指示により行わない。誘導は `schedule_create` の説明でだけ行う。

## 9. 実装の手順

一つのタスクで ioti-core に入れ、そのあと app の変更 (7.3) を別のタスクで入れる。

ioti-core で変えるファイルは次のとおりである。

| ファイル | 変更 |
| --- | --- |
| `/Users/naot/programs/ioti-core/core/schema/10_threads.sql` | 表 `schedules` (5 章) |
| `/Users/naot/programs/ioti-core/core/src/schedules.rs` | 新規。型、`when`、CRUD、タイマー、発火、受け取りの確かめ (5.2、6 章、7.1) |
| `/Users/naot/programs/ioti-core/core/src/lib.rs` | `pub mod schedules;` |
| `/Users/naot/programs/ioti-core/core/src/routines.rs` | `start` の先頭で `schedules::start` を呼ぶ |
| `/Users/naot/programs/ioti-core/core/src/events.rs` | `CoreEvent::ScheduleChanged` (7.2) |
| `/Users/naot/programs/ioti-core/core/src/tools/schedules.rs` | 新規。3つのツール (4 章) |
| `/Users/naot/programs/ioti-core/core/src/tools/mod.rs` | `mod schedules;` と登録。モジュールの doc コメントと `register_base` の doc コメントにスケジュールを足す |
| `/Users/naot/programs/ioti-core/core/src/tools/routines.rs` | `Destinations` を `pub(super)` にし、`listed` に名詞を渡す。`routine_create` の説明 (4.5) |

テストは次を書く。

- `/Users/naot/programs/ioti-core/core/src/schedules.rs`：`when` の読める形と読めない形 (単位の組み合わせ、空白、単位なし、小数、両方、どちらもなし、過ぎた `at`、RFC 3339)。`create_in`、`list_in`、`cancel` (発火済みは取り消せない)。期限の来た行だけが発火すること。発火した行が `events` に印が入るまで残り、入ったら消えること。起動の最初の回で、印のない発火済みの行が発火し直され、印のある行は発火し直されないこと。遅れた発火の文面に遅れが入ること。
- `/Users/naot/programs/ioti-core/core/src/tools/schedules.rs`：ルーティンの `crud_is_limited_to_the_conversations_own_routines` と `a_routine_may_post_in_a_channel_of_the_connection` と同じ形で、ほかの会話のスケジュールに触れないこと、チャンネルを宛先にできること。

受け入れの確認は `core-change-acceptance` のスキルの手順で行う。
app の `cargo check` と `cargo test` は、7.3 の `ORCHESTRATION` と golden の2つのファイルが古いので落ちる (推測。ツールの一覧の比べ方による。確かめるには、スキルの手順で app のテストを流す)。
その差分がスケジュールの3つのツールだけであることを確かめて報告する。

## 10. 確かめていないこと

- ツールが3つ増えると、すべての会話でツールの定義が変わり、更新後の最初のターンでプロンプトのキャッシュが一度外れる (推測。ツールの一覧はキャッシュの鍵の一部である、`/Users/naot/programs/ioti-core/core/src/tools/lists.rs` の `set` の doc コメント)。ルーティンのツールを足したときと同じで、避ける手段はとらない。
- Mac のスリープ中に tokio の `sleep` の時計が止まること (6.2 に確かめ方)。
- udamanami のサーバーのタイムゾーン (7.4 に確かめ方)。
