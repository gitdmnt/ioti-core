# 設計: thread の kind をやめ、チャンネルを thread の属性にする

task #294 の成果物で、task #296 でツールの許可と言葉を直した。
task #298 で、crate を分ける設計 (`docs/design-crate-split.md`、以下「crate 分割の設計」) に合わせて、ツールの一覧を範囲ごとの表 `tool_lists` に置き換え、ボットの区別を core の列から外した。
コードは変えていない。
読んだコードは `main` の 4d86688 (話者の設計の P4、P5、P6 まで入った ioti-core) と、ioti app (`my-harness`) の呼び出し側である。
本文で「事実」として書くことはコードで確かめた。
確かめていないことは「推測」と書き、確かめ方を添えた。

前提の設計は `docs/design-multi-speaker.md` で、以下「話者の設計」と呼び、章を「話者の設計 2.2」のように引く。
Discord の接続を core から切り出す設計 (#293、`docs/design-platform-abstraction.md`、以下「入口の設計」) と並行して書き、先に `main` に入った入口の設計に言葉と順序を合わせた。
二つの設計の接点は 5.2、5.4、6 章にまとめた。

目的は三つある。
一つは、thread の kind をやめることである。
ボットは1体で記憶を共有し、会話ごとの違いは使えるツールとチャンネルの有無だけ、というユーザーの考えを形にする。
二つ目は、thread と places の二重構造をなくすことである。
三つ目は、会話の権限を段階 (`chat` と `full`) の二つの名前でなく、許可するツールの名前の一覧で表すことである (#296)。
一覧は crate 分割の設計で範囲ごとの表 (`tool_lists`) になり、この設計が扱うのはそのうち thread の範囲の一覧である。

## 言葉の使い方

この文書では次の言葉を次の意味で使う。
話者の設計と同じ言葉 (持ち主、話者、チャンネル) は同じ意味である。

- **会話**：ボットが誰かと話す thread。持ち主の会話 (いまのメインの会話) と、サーバーのチャンネルや持ち主以外との DM の会話がある。
- **作業の thread**：会話でない thread。タスクのサブエージェント、忘却のエージェント、スキルの振り返りが使う。
- **チャンネル**：会話がつながっている外の所。プラットフォームの名前 (`discord`)、そのプラットフォームでの宛先の id、前置きに出す表示名の三つで表す。Discord では、サーバーのチャンネル、Discord スレッド、DM のどれもチャンネルである。話者の設計では表 (`places`) だったが、この設計では thread の属性にする。
- **チャンネルを持つ会話**、**チャンネルを持たない会話**：チャンネルの属性を持つ会話と持たない会話。チャンネルを持たない会話には持ち主だけが書く (5.4 の振り分けによる)。持ち主との DM もチャンネルだが、入口の層がその発言を既定の会話へ送るので、既定の会話はチャンネルを持たないままである。
- **既定の会話**：ボットの行が指す会話 (`bots.thread_id`)。ボットを作ると一緒にでき、bot_id だけを受け取る関数の宛先になる。いまのメインの会話がこれに当たる。ボットは crate 分割の設計の S8 で ioti app に移り、既定の会話も ioti app の概念になる (crate 分割の設計 5.6.2)。U1 の時点ではボットはまだ core にある。
- **ツールの一覧**：範囲ごとに許可するツールの名前の一覧 (`tool_lists`、crate 分割の設計 5.4)。範囲は種類 (`scope_kind`) と番号 (`scope_id`) の組で、この設計が扱うのは thread の範囲 `("thread", thread_id)` の一覧である。一覧のない範囲は制限しない。持ち主がコマンド `/tool` で1つずつ足し引きする (3.4)。

コードの名前 (`places`、`place_id`、`send_place_input` など) は、U1 で channel の名前に改める (3.6)。
この文書でいまのコードを指すときは、いまの名前で書く。

## 1. いまの形

### 1.1 kind の値と、それを読む所

`threads.kind` の値は `bot`、`task`、`forget`、`skill`、`channel` の五つである (事実。`core/schema/10_bots.sql` の説明)。
kind を読む所は次のとおりである。

| ファイル | 関数や定数 | kind で決めていること |
|---|---|---|
| `core/src/bots.rs` | `SELECT`、`create` | `t.kind = 'bot'` の JOIN で `Bot.thread_id` を決める。ボットを作るとき `bot` の thread を作る |
| `core/src/places.rs` | `ensure` | チャンネルの会話を作るとき `channel` の thread を作る |
| `core/src/tasks.rs` | タスクの作成 | `task` の thread を作る |
| `core/src/forget.rs` | `THREAD_SCOPE`、再起動の後始末 | 忘却のエージェントが探す範囲から `forget` の thread を外す。残った `forget` の thread を消す |
| `core/src/skills_review.rs` | `sweep` | 再起動のとき `skill` の thread を空にする |
| `core/src/consolidate.rs` | `last_activity` | `bot` の thread の最後の発言で、ボットが暇かを決める |
| `core/src/thread.rs` | `infer_origin` | origin を持たない利用者行の origin を kind から推す |
| `core/src/stats.rs` | `PROJECT_GROUP_SQL`、`TASK_THREAD_SQL` | `th.kind = 'task'` でタスクの請求を分ける |

`requests.thread_kind` (利用の統計) は別の列である。
値に `compaction`、`memory`、`image` があり、これらは thread の kind ではない。
この列は「何のための請求か」の札で、threads の kind を写したものではない (7 章)。

実行の列が持ち主の会話とチャンネルの会話を分ける所は、kind を読んでいない (事実)。
`bots.rs` の `thread_handle` は、thread_id がボットの `Bot.thread_id` と同じなら `main`、`places::by_thread` で行が引けたらチャンネルの会話としている。
つまり、メインかチャンネルかの区別は、いまでも「ボットの行が指しているか」と「places の行があるか」で決まっている。
kind の `bot` と `channel` が効いているのは、`Bot.thread_id` を JOIN で決める1か所だけである。

### 1.2 thread と places の二重構造、段階の二つの名前

places は話者の設計 2.2 で足した表で、チャンネル1つに thread 1本を持つ。
この形には五つの問題がある。

一つ目は、識別子が二つあることである。
チャンネルの会話を指す関数 (`send_place_input`、`cancel_place`、`place_status`、`CoreEvent::PlaceStatus`) は `places.id` を取り、ほかの thread の関数は thread_id を取る。
同じ会話を二つの番号で呼ぶので、呼ぶ側はいつも `places::get` か `places::by_thread` で付け替えている。

二つ目は、持ち主の会話に places の行がないことである。
`bots.rs` の `tools_for` は、行がないことから `bot_tools` を選んでいる (`_ => bot_tools(core, bot)`)。
持ち主の会話だけが「行がない」という形で表されていて、ほかの会話と同じ設定で語れない。

三つ目は、places の列に Discord の言葉が入っていることである。
`kind` (`channel` か `dm`) は前置きの文 (`prefix.rs` の `place_role_prompt`) で言い回しを変えるのに使うだけで、`guild_id` は core のどこでも読んでいない (事実。`discord` の外で `guild_id` を検索した)。

四つ目は、ツールの範囲の設定が二か所にあることである。
P6 は Discord の設定のチャンネルごとの項目に `ChannelConfig.tier` を足し、`places.tier` にも同じ値がある。
どちらを正とするかは決まっていない。

五つ目は、ツールの範囲を `chat` と `full` の二つの名前 (`places::Tier`) でしか表せないことである。
`chat` は `bots.rs` の `chat_tools` が決め打ちした組で、`full` は持ち主の会話と同じ組である。
`chat` に1つだけ足したいときの置き場所がなく、P6 は `image_generate` のために `ChannelConfig.image` という別の項目を足した (事実。使う所はまだない)。
足したいツールが出るたびに項目が増える形である。

なお、places の行を作るのはいまテストだけである (事実。`places::ensure` の呼び出しはテストにしかなく、P6 の `take` は `Route::Place` を P7 まで捨てる)。
利用者の DB の places は空である。

## 2. kind をやめた後の表し方

### 2.1 三つの事実

thread の振る舞いの違いは、次の三つだけで決める。

- **ツールの一覧**：`tool_lists` の thread の範囲 `("thread", thread_id)` の行 (3.4)。threads の列には持たない。この会話で何を許すかを、持ち主がツールの名前で書いたものである。ここで話す人をどこまで信頼するかは、持ち主がこの一覧で表す。
- **チャンネル**：thread の列 `platform`、`address`、`label`。ここで話すのが持ち主だけか、ほかの人もかを表す。発言の印、黙り方、話者の記憶、入力を取り消さないこと、ターンの枠、USER.md を前置きに入れないこと、更新パスが USER.md に触れないこと、記憶のツールと `web_fetch` の版、公開のチャンネルの守り (3.4.6) がこれで決まる。
- **既定の会話**：ボットの列 `thread_id`。ボット単位のもの (サイドバーの状態、未読、通知、送信待ち、報告とフォームの置き場所) をどの会話に結びつけるかを表す。

ツールの一覧とチャンネルは別の問いに答えている。
一覧は持ち主が許したことで、チャンネルは話し手の顔ぶれである。
持ち主の会話は「一覧なし (ボットのツールすべて)、チャンネルなし、既定の会話」になる。
公開のチャンネルの会話は「チャンネルの初期の一覧、チャンネルあり」で始まり、持ち主がコマンドで一覧を変える (3.4)。

既定の会話を指す列は、kind の言い換えではない。
kind は thread が自分の種類を持ち、実行の側がそれを見て分岐するものだった。
`bots.thread_id` は「ボット単位のものをどの会話に付けるか」というボットの側の事実で、ターンの中身 (前置き、ツール、記憶) はこれを見ない。
これを見るのは、bot_id を受け取る公開の関数と、ボットに1つしかない表示 (状態、未読) だけである (2.3 の表の 9 から 13)。

### 2.2 メインの会話の表し方

いまメインの会話だけが持つものは、次のように三つの事実へ割り当てる。

- **強いツール** (ファイル、bash、タスク、報告、フォーム、ルーティン、手紙、`skill_manage`、MCP)：ツールの一覧を持たないこと (制限しない)。
- **プロジェクトの記憶**：記憶のツールが先導するプロジェクトを読み書きする (いまの `memory::scopes` のまま。crate 分割の設計の S4 で `project` の範囲になる)。記憶のツールを使えるかは、ほかのツールと同じく一覧で決まる (2.4)。
- **USER.md を前置きに入れること**：チャンネルなし。
- **更新パスが USER.md に書くこと** (`user_add`、`user_rewrite`)：チャンネルなし。チャンネルの会話の更新パスは USER.md を読まず、全体と話者の記憶にだけ書く (P4 の `memory::update_pass_in`)。
- **入力が届いたら走っているターンを取り消すこと**：入力を送る関数 (いまと同じ。P3 で決めたとおり、取り消すかは送る関数で決まる)。
- **報告、フォーム、タスクの結果、宛先のないルーティン、手紙の届く先**：既定の会話。どれも bot_id で宛てられていて、bot_id は既定の会話に解決する。
- **アプリのサイドバーの状態、未読、通知、送信待ち**：既定の会話。

USER.md の読み書きをチャンネルに付けるのは、どちらも「ここで話しているのは持ち主だ」という前提に立つからである。
前置きの USER.md は持ち主の人物像で、ほかの人がいる所で見せる理由がない。
メインの会話の更新パスは、発言を持ち主の事実とみなして USER.md に書く。
チャンネルでは話しているのが持ち主とは限らないので、チャンネルの会話の更新パスは USER.md に触れない。
これは設定でなく、チャンネルの有無で決まる (P4 で入った)。

持ち主がチャンネルの会話の一覧に `read` を足せば、ファイルのツールで USER.md を読める (`tools/mod.rs` の `resolve_in` は共有の USER.md を許している)。
これは持ち主が一覧で選んだことで、前置きに USER.md を入れるかとは別である。

### 2.3 いまの分岐の行き先

いまのコードで「メインかチャンネルか」を見て分けている所を、三つの事実のどれで決めるかに置き換える。

| | いまの分岐 | いまの条件 | 統合後の条件 | 理由 |
|---|---|---|---|---|
| 1 | 前置き (`prefix::for_bot`、`for_place`) | places の行の有無 | チャンネルの有無と、有効なツールに `skill` があるかで一つの関数が組む | 2.5 |
| 2 | ツール (`bots::tools_for`) | `place.tier` | ボットが持つツールのうち、一覧にあるもの (一覧がなければすべて) | 3.4.2 |
| 3 | MCP のツール (`run_turn`) | チャンネルなしか `full` | 一覧にある名前 (`サーバー__ツール`) だけ (一覧がなければすべて) | 3.4.2 |
| 4 | スキルの見え方 (`place_skill_view` の `own_only`) | `chat` | 分けない。チャンネルでも見える範囲のスキルをすべて出す | `own_only` はやめると決まった (crate 分割の設計の D6、3.4.6) |
| 5 | 要約の指示 (`compaction::is_place`) | places の行の有無 | チャンネルあり | 話者ごとの約束を残すのは複数人の会話だけでよい |
| 6 | 黙る印 (`places::is_no_reply`) | places の行の有無 | チャンネルあり | 黙る書き方を教えるのはチャンネルの会話の前置きだけ |
| 7 | ターンの枠 (`PLACE_TURNS`) | メイン以外 | チャンネルあり | 枠は多くのチャンネルから同時に呼ばれることへの備えである |
| 8 | 取りこぼしの確認 (`action_check`) | メイン | チャンネルなし | 持ち主の頼みを確かめるもので、チャンネルでは話しているのが持ち主とは限らない |
| 9 | `bots.status` と `CoreEvent::BotStatus` | メイン | 既定の会話。ほかの会話は `CoreEvent::ChannelStatus` | サイドバーにボット1つの状態を出すため |
| 10 | 送信待ち (`queued_inputs`) | メイン | 既定の会話 | アプリの Cmd+Enter はボット単位で溜める |
| 11 | フォームの知らせ (`forms::discord_hint`) | メイン | 既定の会話 | フォームは既定の会話に置かれる |
| 12 | 未読と通知 (`unread::reply_ended`) | メイン | 既定の会話 | アプリが見せる会話だけを数える |
| 13 | 返信の送り先 (`discord::turn_ended`) | メイン | 既定の会話はいまの返信先、チャンネルの会話はそのチャンネル | 入口の設計の返信先 (`platform::turn_ended`) が受ける |
| 14 | 更新パスが USER.md に触れるか (`update_pass_in` の `place`) | places の行の有無 | チャンネルなし | 2.2 |
| 15 | `infer_origin` | kind | 作業の thread でタスクのものなら `bot`、チャンネルありならその `platform`、チャンネルなしの会話なら `human`、ほかは `system` | 既存の行で結果は変わらない (4.3) |
| 16 | `consolidate::last_activity` | kind `bot` | ボットの会話すべて (既定の会話と、チャンネルを持つ thread) | 記憶は全部の会話で共有するので、どれかの会話が動いている間は暇ではない |
| 17 | 忘却の探す範囲 (`forget::THREAD_SCOPE`) | kind が `forget` でない | `forget_jobs.thread_id` に載っていない | 2.6 |
| 18 | 振り返りの後始末 (`skills_review::sweep`) | kind `skill` | `skill_reviews.thread_id` | 2.6 |
| 19 | 統計のタスクの分け方 (`stats.rs`) | `th.kind = 'task'` | `tasks` に thread_id がある | タスクの thread はもともと `tasks.thread_id` から指されている |

16 はチャンネルの会話で挙動が変わる。
にぎやかなサーバーでは、ボットが1時間暇になる時間 (`consolidate::IDLE_MS`) がなかなか来ず、統合が遅れるおそれがある。
udamanami を動かしてそうなったら、統合の条件を見直す。
いまはチャンネルの会話が本番にないので、変えても誰の挙動も変わらない。

### 2.4 記憶

記憶の範囲は、crate 分割の設計の範囲の種類 (`scope_kind`) で表す (crate 分割の設計 5.3)。
記憶に使う種類は、`all` (すべてのボットで共有する)、`bot` (そのボットのすべての会話で共有する。P4 の「全体」)、`project` (プロジェクト。ioti app の既定の会話とタスクが使う)、`speaker` (話者) の四つである。
`thread` の種類は記憶に使わず、会話ごとの範囲は持たない (8 章の D4)。
記憶は会話の間で共有するもので、会話の違いはツールの一覧とチャンネルの有無だけ、という 2.1 の考えに合わせる。

いまのコードは P4 (4d86688) の形で、範囲を `memories` の列 (`bot_id`、`project_id`、`speaker_id`) と `memory::Scope` の列挙で表している。
範囲の種類への付け替えは crate 分割の設計の S4 (同 6.3) で行い、U1 は記憶の形を変えない (5.3)。
以下は付け替えたあとの形で書く。
U1 の時点の振る舞いとの違いは、`all` の範囲がまだないことと、話者の記憶がまだボットごとであることだけである。

| 範囲 | 読む | 書く |
|---|---|---|
| `all`、`bot` | 前置き (どの会話でも)。記憶のツール | 記憶のツール。更新パス |
| `speaker` | チャンネルあり：話者のカードと想起 (話者の設計 4.5)。記憶のツール | チャンネルあり：記憶のツール (`memory_add` の `scope`) と更新パス (`speaker_add`) |
| `project` | 記憶のツール (先導するプロジェクト) | 記憶のツール (先導するプロジェクト) |
| USER.md | 前置き (チャンネルなし) | 更新パス (チャンネルなし) |

話者の記憶は範囲 `("speaker", id)` だけで持ち、ボットごとに分けない (crate 分割の設計 5.3)。
ioti app では、同じ話者についての記憶をすべてのボットが共有する。
udamanami はボットが1つなので、いまと同じになる。

記憶に見える話者は、記憶の行がある話者すべてである (crate 分割の設計 5.7.3)。
その場にいない人の記憶も、記憶のツールで読み書きできる。
`memory_add` の書き先の話者はそれより広く、話者の表にいる話者ならだれでもよい (まだ記憶のない話者も含む。話者の設計 4.4、10 章の決定 9)。
ツールの一覧に見える話者 (そのターンの入力の印に出る話者、3.4.2) とは規則が違う。

「記憶のツール」は `memory_search`、`memory_get`、`memory_add`、`memory_update`、`memory_remove` で、使えるかはほかのツールと同じく一覧で1つずつ決まる。
ツールの中の範囲 (そのターンで記憶に見える範囲。いまの `memory::scopes`) は一覧で変えない。
チャンネルの会話では、同じ名前のツールがチャンネル用の版 (`tools::place_memory_tools`。USER.md に触れない説明と、`memory_add` の `scope` 引数を持つ) になる。
版を決めるのはチャンネルの有無で、一覧は名前で入れるかだけを決める (`web_fetch` と同じ、3.4.2)。

プロジェクトの範囲を会話によって絞る仕組みは置かない。
公開ボットの udamanami は、ioti app のふだん使いのボットとは別のプロセスで別の DB を使い (話者の設計 10 章の決定 1、2)、`project` の種類を登録しないので、絞る相手がない。
ioti app のボットのチャンネルに記憶のツールを許せばプロジェクトの記憶も読めるが、それは持ち主が一覧で選んだことである。

記憶の範囲を、ツールの一覧と別の設定にはしない (8 章の D1)。

### 2.5 前置き

前置きは `prefix::for_thread` 一つで組む。
節は、いまと同じ `system`、`soul`、`user`、`skills`、`memory`、`history` である。

- `system`：基本の文、チャンネルの文、ボットの役割の文 (`bot.role_prompt`) をこの順につなぐ。チャンネルなしの文はいまの `role_prompt` (持ち主と話している、返信は持ち主のチャットに流れる、タスクと報告とフォームの決まり) で、チャンネルありの文はいまの `place_role_prompt` (どこにいるか (`label` と `platform`)、発言の印の読み方、黙り方、ここは私的な所ではない、持ち主のことを話さない) である。
- `user`：チャンネルなしのときだけ USER.md を入れる。
- `skills`：有効なツールに `skill` があるときだけ入れる。チャンネルの有無によらず、見える範囲のスキルをすべて出す (2.3 の 4)。
- `memory`：全体の記憶。いまの `render_bot_memory` と同じ規則である。

いまの二つの組み合わせは、統合の前と1バイトも違わない前置きを出すこと。
一覧のないチャンネルなしの既定の会話は、いまの `for_bot` と同じでなければならない (話者の設計 7.1 のキャッシュの条件)。
チャンネルの初期の一覧 (3.4.4) でチャンネルありの会話は、いまの `for_place` と同じにする。
ただし `skills` の節は、`own_only` をやめる分だけ違い、見える範囲のスキルすべてになる (2.3 の 4)。
本番にチャンネルの会話はまだない (1.2 の終わり) ので、この違いで崩れるキャッシュはない。
いまの `role_prompt` と `place_role_prompt` を上の部品に分けるとき、この二つが元の文字列に戻るように切る。

チャンネルの会話の一覧に `report` や `task_create` を足しても、`system` の文は変わらない。
タスクと報告の決まりはチャンネルなしの文にあり、ツールの説明 (`ToolDef::description`) に使い方が書いてあるからである。
前置きが一覧に頼るのは `skills` の節だけで、一覧を変えたときの扱いは 3.4.3 に書いた。

### 2.6 作業の thread

作業の thread は、それを使う行から thread_id で指し、thread の側には何者かを持たせない。

- タスク：いまも `tasks.thread_id` で指している。
- 忘却：`forget_jobs.thread_id` を足し、走っている間の thread を指す。探す段と確かめる段は順に走るので、1列で足りる。終わったら thread を消し、列を NULL に戻す。再起動のときは、この列が指す thread を消す。
- スキルの振り返り：`skill_reviews.thread_id` を足す。いまと同じく thread の行は残して中身だけ消す (`requests` と `tool_calls` が thread_id を持ち続けるため)。

会話かどうかは、既定の会話 (ボットの行が指す thread) か、チャンネルを持つ thread かで分かる。
作業の thread にはツールの一覧の行を作らず、ツールはその thread を走らせる側 (タスク、忘却、振り返り) が組む (crate 分割の設計 5.4.7)。
一覧の行がないことは「制限しない」の意味で、既定の会話も行を持たないので、行の有無では会話かどうかを見分けない。
「会話かどうか」を聞く所は、2.3 の 15 と 16、再起動のときに途中のターンを続ける所 (`bots::start`)、ボットの会話の一覧の四つだけである。

## 3. places と threads のまとめ方

### 3.1 三つの形

次の三つを比べた。

- **形A (1行にまとめる)**：threads に `platform`、`address`、`label` の列を足し、places をなくす。#296 の版ではツールの一覧の列 `tools` も足していたが、crate 分割の設計で一覧は threads の列でなく `tool_lists` の表に置くことになった (3.4.1)。
- **形B (いまの places を残す)**：places は自分の id を持ったまま残す。kind だけを消し、持ち主の会話にも places の行を作る。
- **形C (会話の設定の表にする)**：places を、thread_id を主キーにした設定の表に作り直す。自分の id は持たない。持ち主の会話にも行を作る。

### 3.2 比べた結果

| | 形A | 形B | 形C |
|---|---|---|---|
| 会話の識別子 | thread_id だけ | thread_id と places.id | thread_id だけ |
| 会話かどうかの見分け | 既定の会話か、チャンネルを持つ | places に行がある | 設定の表に行がある |
| 同じ接続の同じ宛先を1本にする制約 | 部分一意索引 `(platform, address) WHERE address IS NOT NULL`。`address` は入口が接続ごとに区別できる形で書く (3.3) | いまの `UNIQUE (bot_id, platform, channel_id)`。チャンネルなしの行は宛先が NULL になる | 設定の表の `(platform, address)` の一意索引で守れる |
| 作業の thread への影響 | NULL の列が3つ付く | ない | ない |
| 移行 | threads を作り直し、places を消す | places に行を足す | places を作り直す |

形Bは採らない。
二重構造の中心である二つの識別子が残るからである。
もし形Bにすれば、P9 の `routines` の宛先も places.id で増え、付け替えの関数がなくならない。

形Cは識別子が一つになり、作業の thread も汚さない。
しかし、チャンネルの三つの列のためだけに表を一つ増やすことになる。
#296 の版では、一意の制約に bot_id が要るので bot_id を threads と設定の表の二か所に持つことになる、という点も理由にしていた。
crate 分割の設計で `address` を接続ごとに区別できる形にしたので、この理由はなくなった。
持ち主の会話にも設定の行を作るのは、その行にツールの一覧を持つためだったが、一覧は `tool_lists` に移ったので、その行にも持たせるものがない。

ツールの一覧は、どの形でも `tool_lists` の thread の範囲の行に持つので、比べる項目から外した。

### 3.3 推奨：形A

形Aを推奨する。
会話は「設定を持った thread」になり、thread は thread のまま1行で済む。
作業の thread に付く NULL の列は、「チャンネルを持たない」をそのまま表しているので、意味のない列ではない。

```sql
-- threads (作り直したあと。core の表)
CREATE TABLE IF NOT EXISTS threads (
  id INTEGER PRIMARY KEY,
  epoch INTEGER NOT NULL DEFAULT 0,
  platform TEXT,                  -- チャンネルの入口。NULL = チャンネルなし
  address TEXT,                   -- その入口での宛先。入口が接続ごとに区別できる形で書く。core は中身を読まない
  label TEXT NOT NULL DEFAULT '', -- 前置きに出すチャンネルの名前 (#general など)
  created_at INTEGER NOT NULL,
  CHECK ((platform IS NULL) = (address IS NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS threads_channel
  ON threads(platform, address) WHERE address IS NOT NULL;

-- ツールの一覧 (core の表、crate 分割の設計 5.4.1)。行がない範囲は制限しない
CREATE TABLE IF NOT EXISTS tool_lists (
  scope_kind TEXT NOT NULL,
  scope_id INTEGER NOT NULL,
  tools TEXT NOT NULL,          -- JSON の名前の配列、名前の順。'[]' = 何も許さない
  PRIMARY KEY (scope_kind, scope_id)
);

-- ボットを持つホストが threads に足す列 (crate 分割の設計 6.2)
--   bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE
-- bots に足す列
--   thread_id INTEGER REFERENCES threads(id)  -- 既定の会話
-- 作業の thread を指す列
--   forget_jobs.thread_id INTEGER REFERENCES threads(id) ON DELETE SET NULL
--   skill_reviews.thread_id INTEGER REFERENCES threads(id) ON DELETE SET NULL
```

places の `kind` と `guild_id` は core から消す。
DM かチャンネルかの言い回しは、チャンネルの名前 (`label`) を作る側 (入口の設計の入口の層、5.4) が決める。
たとえばサーバーのチャンネルなら `#general`、DM なら `a direct message` を渡す。
前置きは `label` を手を加えずに出す。
いまの `place_role_prompt` は `#` を自分で足しているので、`label` に `#` を含めて渡せば出る文字列は変わらない。

チャンネルの thread の一意性は `(platform, address)` で守る。
いまの `UNIQUE (bot_id, platform, channel_id)` の bot_id が担っていた接続ごとの区別は、入口が `address` を接続ごとに区別できる形で書くことで表す (crate 分割の設計 5.6.2)。
Discord の `address` は `<接続の番号>/<チャンネルの ID>` で、接続の番号は ioti app ではボットの id、udamanami では 1 である。
core は `address` の中身を読まず、入口から受け取ったものを書き、返事を送るときに入口へそのまま返す (5.4)。

`threads.bot_id` は core の表の列にせず、ボットを持つホストが core の表に足す列にする (crate 分割の設計 6.2)。
いまの利用者の DB では列がすでにあり、ボットを消すと thread が連鎖で消える挙動もそのまま残る。
U1 では、作り直した threads にこの列を `ADDED_COLUMNS` で足す (4.2 の手順 3)。
U1 の時点ではボットのコードがまだ core にあるので、`bots.rs` などがこの列を読む。
core のテストの DB からこの列がなくなるのは、crate 分割の設計の S6 (スキーマを分ける段) である。
それまでに、この列を読む所をボットのモジュール (S8 で ioti app に移るもの) に寄せておく。

`bots.thread_id` は NULL を許す列にする。
ボットを作るときは、ボットの行、thread の行、ボットの行の更新を一つのトランザクションで行う (いまの `bots::create` もトランザクションの中で thread を作っている)。
NOT NULL にするには、ボットと thread が互いを指すので、外部キーを遅延 (`DEFERRABLE INITIALLY DEFERRED`) にしなければならず、bots の表の作り直しも要る。
得られるのは DB の側での保証だけで、コードの側の不変条件 (作るときに必ず埋まる) で足りる。

### 3.4 ツールの一覧

#### 3.4.1 持ち場所

一覧は core の表 `tool_lists` に、範囲 `("thread", thread_id)` の行として持つ (crate 分割の設計 5.4.1、決定 D7)。
threads に一覧の列 (`threads.tools`) は作らない。
行のない thread は制限しない。
Discord の設定 (`BotConfig.channels`) には持たない。
理由は四つある。

- 既定の会話にも一覧が要りうるが、既定の会話は Discord の設定にない。
- 一覧を変えるのは持ち主のコマンド (3.4.5) で、コマンドを実行するのは core である。core が DB に書けば、書く所と読む所が一つになる。
- Discord の設定と DB の両方に持つと、どちらが正かという問題 (1.2 の四つ目) がまた起きる。
- thread の範囲の一覧と同じ表、同じ規則で、`all`、`bot`、`project`、`speaker`、`discord_role` の範囲の一覧も持てる (crate 分割の設計 5.4)。

`tool_lists` は外部キーを持たない (`scope_id` はどの表も指さない)。
`threads.id` は `AUTOINCREMENT` のない `INTEGER PRIMARY KEY` なので、いちばん大きい id の thread を消すと、次に作る thread が同じ id を得る (SQLite の rowid の決め方)。
消した thread の一覧が新しい thread に効かないよう、thread を消すときは同じトランザクションで、その thread の範囲の行も消す。
ボットを消すと thread は外部キーで連鎖して消えるので、ボットを消す関数 (`bots::delete`) は、先にそのボットの thread の範囲の行を消す。
crate 分割の設計の後は、これが core の `forget("thread", id)` の一部になる (同 5.3)。

これで `ChannelConfig.tier` と `ChannelConfig.image` は要らなくなり、U1 で消す (5.2)。
Discord の設定に残るのは、発言をどの会話へ送るかの規則 (モード、`reply_rate` など) だけである。

#### 3.4.2 値の意味

値はツールの名前の JSON 配列で、名前の順に並べ、重ねない。
行のない thread は制限せず、空の配列 (`[]`) は何も許さない。
#296 の版の `*` (ボットが持つツールすべて) は、行を作らないことで表す。

U1 の時点で会話で使えるツールは、ボットが持つツールのうち、thread の範囲の一覧に名前があるもの (一覧がなければすべて) である。
ボットが持つツールは、いまと同じくボットの設定で決まる。
コーディングのツールは `Bot.tools` と `tools_tasks_only`、MCP のツールは MCP の設定でそのボットに割り当てたサーバー (`mcp_config.rs` の `server.bot_ids`) のもの、記憶とスキルとタスクとルーティンと手紙のツールは core が持つ。
一覧はこれを絞るだけで、ボットが持たないツールを足すことはない。
ただしチャンネルの会話は、ボットの設定によらず `web_search` と内向きのアドレスを拒む `web_fetch` を持つ (4.5)。

crate 分割の設計の S5 からは、有効なツールは、そのターンでツールに見える範囲すべての一覧の積集合になる (同 5.4.1)。
thread の範囲の一覧はそのうちの一つで、広い範囲 (`all`、`bot`、`project`) の一覧が天井になり、thread の一覧はそれを絞るだけで広げられない。
`speaker` と `discord_role` の一覧はツールの定義に出さず、実行のときに絞る (同 5.4.3)。
ツールの一覧に見える話者は、そのターンの入力の印に出る話者である (同 5.4.2、5.7.3)。
ロールの一覧だけは、一人の話者が持つロールの間で和集合をとってから積集合に入る (同 5.4.2)。
ボットが持つツールの設定 (`Bot.tools`、`tools_tasks_only`) は `("bot", id)` の一覧に移さず、ioti app が一覧の後で外す (`TurnSetup::without`、同 5.4.7)。

MCP のツールも同じ名前の一覧で扱う。
名前はサーバーの名前とツールの名前を `__` でつないだもの (`mcp.rs` の `tools` が `{namespace}__{name}` で作る、事実) で、一覧にはその名前を書く。
MCP のツールはターンのたびにサーバーから取るので、サーバーが落ちている間は一覧に名前があっても出ない。
一覧の名前はそのまま残り、サーバーが戻れば出る。

`web_fetch` は、チャンネルを持つ会話では内向きのアドレスを拒む版 (`tools::public_web_fetch`) になる。
記憶のツールも、チャンネルを持つ会話ではチャンネル用の版 (`tools::place_memory_tools`、2.4) になる。
一覧の名前は同じで、版を決めるのはチャンネルの有無である (3.4.6)。

#### 3.4.3 変えたとき

話者の設計 5.1 は、ツールの一覧を thread の一生を通して固定するとしていた。
理由はキャッシュで、ツールの定義はリクエストの先頭に出るので、変えればキャッシュがすべて崩れる。
一方、いまのコードは一覧をターンのたびに組んでいて (`bots::build_context` が毎回 `tools_for` を呼ぶ、事実)、前置きの控え (`prefix_snapshots`) にも一覧は入っていない (事実。控えが持つのは前置きの節と節ごとの hash とスキルの一覧で、`prefix::tools_hash` は統計の hash にだけ使う)。
MCP のツールもターンのたびに取り直している。
固定は正しさの条件ではなく、キャッシュのための約束である。

そこで、一覧を変えたら次のように扱う。

- 新しい一覧は次のターンから効く。走っているターンは、始めたときの一覧のまま終わる。
- 一覧を変えた範囲が見える thread の epoch を進める (`thread::bump_epoch`。いまの `places::set_tier` と同じ)。thread の範囲ならその thread だけで、`all` などそれより広い範囲なら、その範囲が見える thread すべてである。`speaker` と `discord_role` の一覧はツールの定義に効かないので進めない (crate 分割の設計 5.4.3、5.4.4)。epoch を進めると前置きの控えが組み直され、一覧に頼る `skills` の節 (2.5) も新しい一覧に合う。会話の履歴は消えない。モデルに見せる履歴は最後の要約より後の発言で (`thread::load_live`、事実)、`bump_epoch` は要約を足さずに epoch だけを進めるからである。どのみちツールの定義が変わってキャッシュは崩れるので、組み直しの費用は増えない。
- 消した名前のツールの呼び出しは、履歴にそのまま残る。モデルがもう一度呼べば、いまの `agent.rs` が `Unknown tool` と使えるツールの名前を返す (事実)。

「一覧は thread の一生で固定」は、「一覧は epoch の間で固定」と読み替える。
一覧が変わるのは持ち主がコマンドを打ったときだけなので、キャッシュが崩れるのもそのときだけである。

一覧にないツールの呼び出しを履歴に持つリクエストを、各社の API がそのまま受けるかは確かめていない。
推測では受ける (Anthropic の API が拒むのは、ツールの定義が一つもないのに履歴にツールの呼び出しがある場合だと理解している)。
U1 の確かめで、`read` を外したあとの会話を Anthropic と OpenAI のモデルで1ターンずつ回して確かめる。
拒まれたら、消した名前の呼び出しを含むときだけ要約を作ってから epoch を進める (`/compact` と同じ道) ことにする。

#### 3.4.4 初期値

core は初期の一覧を持たない (crate 分割の設計 5.4.7)。
thread を作る側が初期の一覧を決めて thread の範囲に書き、DB には `chat` や `full` という名前を残さない。
`chat` や `full` という名前は初期の一覧の由来として説明に出るだけで、core の概念にはしない。

- **既定の会話**：一覧を書かない (制限しない)。ボットを作るときも何も書かない。いまのメインの会話と同じツールになる。
- **チャンネルの会話**：`thread::ensure_channel` が初期の一覧を引数で受け、会話を作るときに thread の範囲に書く。Discord のチャンネルの初期の一覧は Discord のコードの定数 `CHANNEL_DEFAULT` で、U1 の時点では core の Discord のモジュールに、入口の設計の P6d のあとは `ioti-discord` に置く。中身はいまの `chat_tools` と同じで、`memory_add`、`memory_get`、`memory_remove`、`memory_search`、`memory_update`、`skill`、`web_fetch`、`web_search` である。
- **作業の thread**：書かない。ツールはその thread を走らせる側が組む (2.6)。

初期値をボットごとに変える設定は置かない。
いま要るのは udamanami の公開のチャンネルで、その既定はいまの `chat_tools` のままでよい。
チャンネルごとに違うものは、持ち主がコマンドで足し引きする。
ボットごとの初期値が要るようになったら、そのとき入口の設定 (`Audience`) に足す。

#### 3.4.5 コマンド

一覧は core の組み込みコマンド `/tool` で変える。
コマンドの形と規則は crate 分割の設計 5.4.4 にあり、ここでは会話から打つときの要点を書く。

```text
/tool                                   いま有効なツールと、どの範囲の一覧で絞られたか
/tool add web_fetch                     既定の範囲 (打った会話の thread) の一覧に足す
/tool remove bash                       既定の範囲の一覧から消す
/tool thread 42 add image_generate      範囲を明示する (/tool <scope_kind> <scope_id> add|remove)
/tool all reset                         一覧をなくし、制限しない状態に戻す
```

- 範囲を省いたときは、打った会話の thread の範囲の一覧を変える。入口の層を通る発言では、チャンネルの会話ならそのチャンネルの thread、持ち主の DM なら既定の会話の thread である。ioti app の画面から打ったときの既定の範囲は、ioti app が既定の会話の thread かそのボット (`("bot", id)`) に決める (crate 分割の設計 5.4.5)。
- `add` で足せるのは、ツールのレジストリにある名前だけである (MCP のツールは、そのとき取れた名前)。知らない名前は、ある名前の一覧を添えて断る。打ち間違いで効かない名前が残るのを防ぐためである。
- 一覧のない範囲に `add` すると、その名前だけの一覧ができ、ほかのツールはその範囲で許されなくなる。答えにそう書く。
- 一覧のない範囲に `remove` すると、そのときレジストリにある名前すべての一覧を作ってから消す。拒否の項目 (deny の一覧) は持たない。
- `remove` で最後の1つを消すと空の一覧 (何も許さない) になる。制限しない状態に戻すのは `reset` だけである。
- 答えは打った会話のチャンネルに返す (いまの組み込みコマンドと同じ)。答えにはモデルを呼ばず、thread にも入れない。

持ち主だけが実行できる (crate 分割の設計 5.4.6)。
チャンネルの会話では、いまの `slash::run_in_place` と同じく、入口の層が発言の書き手を持ち主の一覧 (入口の設計の `Audience::owners`) と照らし、持ち主のときだけ実行する。
ほかの人の `/tool` は、ふつうの発言として会話に入る (話者の設計 5.3)。
ioti app の画面から打ったものは、ioti app が持ち主の発言として渡す (画面を使うのは持ち主だけである)。
持ち主は、チャンネルの中から `all` や `bot` の一覧も変えられ、`all` の一覧はどこから打っても全部の thread に効く、と答えに書く。

置き場所は core の組み込みコマンド (`slash.rs` の `Builtin`) にする (8 章の D5)。
`/compact` と同じ道を通り、Discord でもアプリでも同じように打てる。
一覧は core の DB にあり、持ち主の判定も組み込みコマンドの実行も、入口の設計で core の入口の層 (`platform::receive` の手順 4) にある。
Discord のアプリのスラッシュコマンド (interaction) として `ioti-discord` に置くと、名前の補完と、打った人にだけ見える答え (ephemeral) が得られる。
しかし、interaction の受け口と持ち主の判定を `ioti-discord` にもう一つ作り、アプリの既定の会話には別の道が要る。
答えが周りに見えることは、モデルに聞けば使えるツールを答えるので、隠しても守りにならない。
このため、ユーザーは core の組み込みコマンドを選んだ。

#### 3.4.6 強いツールを足したときの警告と、公開のチャンネルの守り

チャンネルを持つ thread の範囲に `add` で名前を足したときは、答えに次の一文を添える。

> このチャンネルで話せる人は全員、`<名前>` を使えるようになりました。

#296 の版は「`CHANNEL_DEFAULT` にない名前を足したとき」としていたが、初期の一覧は core が持たず thread を作る側が決める (3.4.4) ので、core には初期の一覧との比べようがない。
このため、チャンネルを持つ thread の一覧に足すときはいつも添える。
話者とロールの一覧 (3.4.2) でさらに絞られている人には当たらないが、警告は持ち主に広がりを知らせるもので、細かく分けない。

警告は答えに添えるだけで、確かめの手順 (もう一度打たせるなど) は置かない。
持ち主が名前を1つずつ打って足すので、それ自体が確かめになっている。
どのツールが危ないかを core が細かく分けることもしない。
初期の一覧の外はどれも、持ち主の機械か、持ち主の権限で触る外のサービスに届くからである。
既定の会話 (チャンネルなし) では警告しない。

一覧とは別に、チャンネルを持つ会話ではいつも次の守りがかかる (話者の設計 5.3、P5 で入った)。
一覧に何を足しても外れない、別の層である。

- 返信の埋め込み (`![[パス]]`) を展開しない。添付するのはそのターンに `image_generate` が作った画像だけである。
- 組み込みコマンドとスキルの展開は持ち主の発言のときだけ行う。
- `web_fetch` は内向きのアドレスを拒む版になる。
- 話者、チャンネル、ボットの量の上限 (話者の設計 5.4)。`image_generate` を一覧に足したときは、話者ごとの画像の枚数の上限も効く。ボットごとのターンの枠と1日の費用の上限は、crate 分割の設計の後は Core 全体で数える (同 5.6.4)。

P5 で入った「スキルは自分のスキルだけを見る」(`skills::View::own_only`) は、守りの層から外し、U1 でやめる (crate 分割の設計の D6、5.3)。
チャンネルを持つ会話でも、見える範囲のスキルをすべて出す。
公開ボットは持ち主のボットと分け、udamanami は別のプロセスの別の DB で動く (話者の設計 10 章の決定 1、2) ので、ioti app のチャンネルは持ち主の私的な使い方になる。
チャンネルでスキルを見せたくなければ、その thread の一覧から `skill` を外す。
U1 は `bots::place_skill_view` を書き換える (3.5) ので、そのときにやめれば、あとで消すための `own_only` を書かずに済む。

### 3.5 関数の対応

| いま | 統合後 |
|---|---|
| `thread::create(core, kind, bot_id)` | 作業の thread は `thread::create(core, bot_id)`。会話は下の二つで作る |
| `bots::create` の中の kind `bot` の thread | 一覧を書かずに (制限しない) チャンネルなしの会話を作り、`bots.thread_id` に入れる |
| `places::ensure(core, bot_id, &NewPlace)` | `thread::ensure_channel(core, bot_id, &Channel { platform, address, label }, initial)`。なければ作って `initial` を thread の範囲の一覧に書き、thread_id を返す |
| `places::get(core, place_id)`、`places::by_thread` | `thread::conversation(core, thread_id)` (チャンネルと、既定の会話かを返す。作業の thread なら None)。一覧は `thread::tools(core, thread_id)` で読む (行がなければ None、制限しない) |
| `places::list(core, bot_id)` | `thread::conversations(core, bot_id)` (既定の会話を含む) |
| `places::set_tier(core, place_id, tier)` | `thread::set_tools(core, thread_id, Option<&[String]>)` (`tool_lists` の thread の範囲の行を書く。None は行を消して制限しない状態に戻す。既定の会話にも使える。3.4.3 のとおり epoch を進める)。crate 分割の設計の S5 で、範囲を受ける形に広がる |
| `bots::bot_tools`、`chat_tools`、`tools_for(core, bot, Option<&Place>)` | `bots::tools_for(core, bot, &Conversation)` (ボットが持つツールを thread の範囲の一覧で絞る) |
| `run_turn` の MCP の分岐 (`p.tier == Tier::Full`) | MCP のツールも `tools_for` と同じく一覧で絞る |
| `prefix::for_bot`、`prefix::for_place` | `prefix::for_thread` (2.5) |
| `bots::compact_place(core, place_id, ..)` (P5) | `bots::compact_thread(core, thread_id, ..)` (既定の会話の `compact` と一つにする) |
| `bots::place_skill_view(bot_id, &Place)` (P5) | なくし、既定の会話と同じ `bots::skill_view` を使う (`own_only` をやめる、3.4.6) |
| `places::over(core, &Place, ..)` (P5) | `channel::over(core, &Conversation, ..)`。数え方は今もチャンネルの会話の thread_id で events と requests を数えているので変わらない |

`places::mark`、`NO_REPLY`、`is_no_reply` は台帳ではなく話者の発言の整形なので、台帳の関数が `thread.rs` に移ったあとも残し、モジュールの名前を `channel.rs` にする (3.6)。

bot_id を受け取るいまの公開の関数 (`bots::send_user_message`、`send_user_input`、`queue_user_message`、`enqueue_system_input`、`cancel`、`prewarm`、`consolidate`、`compact`) は、既定の会話について今と同じに動く (話者の設計 7.1)。
アプリが使う `Bot.thread_id` の JSON の形も変わらない。
アプリの `src/api.ts` は `PlaceStatus` も places も使っていないので (事実。`my-harness` を検索した)、名前を変えてもアプリの型は変わらない。

### 3.6 名前の付け替え

places の表を threads に統合するときに、コードの「place」の名前を「channel」の名前に改める。
説明の言葉 (チャンネル) とコードの名前を揃えるためである。
U1 の中で行い、別の段階にはしない。
同じ関数を U1 で書き換えるので、名前だけを別に変えると二度触ることになる。

| いま | U1 のあと |
|---|---|
| places の表、`places.platform`、`channel_id`、`name` | threads の列 `platform`、`address`、`label` |
| `places::Place`、`NewPlace` | `thread::Channel { platform, address, label }` と、チャンネルを持つ `thread::Conversation` |
| `places::Tier`、`places.tier` | なくす (`tool_lists` の thread の範囲の行、3.4.1) |
| `places.bot_id` と `UNIQUE (bot_id, platform, channel_id)` | threads の部分一意索引 `(platform, address)`。bot_id はホストが足す列 `threads.bot_id` (3.3) |
| `core/src/places.rs` (`mark`、`NO_REPLY`、`is_no_reply`、`LIMITS`、`over`) | `core/src/channel.rs` |
| `places::ensure` | `thread::ensure_channel` |
| `places::set_tier` | `thread::set_tools` |
| `bots::send_place_input(core, place_id, ..)` | `bots::send_channel_input(core, thread_id, ..)` (取り消さない) |
| `bots::place_handle` | `bots::channel_handle` (thread_id を取る) |
| `bots::cancel_place`、`bots::place_status` | `bots::cancel_channel`、`bots::channel_status` (thread_id を取る) |
| `CoreEvent::PlaceStatus { place_id, .. }` | `CoreEvent::ChannelStatus { thread_id, .. }` |
| `PLACE_TURNS` | `CHANNEL_TURNS` |
| `prefix::place_role_prompt` | `prefix::channel_role_prompt` (`for_thread` の部品) |
| `compaction::is_place`、`PLACE_SUMMARY` | `compaction::in_channel`、`CHANNEL_SUMMARY` |
| `tools::place_memory_tools` (P4) | `tools::channel_memory_tools` |
| `memory::update_pass_in` の引数 `place` (P4) | `in_channel` |
| `consolidate::PLACE_PROMPT` (P4) | `consolidate::CHANNEL_PROMPT` |
| `places::thread_speakers`、`speaker_name`、`speakers_in`、`unmark` (P4) | `channel.rs` の同じ名前 |
| `slash::run_in_place(core, place_id, ..)`、`slash::expand_in_place(core, &Place, ..)` (P5) | `slash::run_in_channel(core, thread_id, ..)`、`slash::expand_in_channel(core, &Conversation, ..)` |
| `discord::Route::Place`、`PlaceKey` | `Route::Channel`、`ChannelKey` (P6c で `platform.rs` に移すときの名前。入口の設計 4.2) |
| `ChannelConfig.tier`、`ChannelConfig.image` | 消す (3.4.1) |
| `routines.place_id` (P9 の計画) | `routines.thread_id` |

テストの関数の名前 (`a_chat_place_has_no_shell_files_tasks_or_reports` など) も同じ規則で改める。
`requests.thread_kind` の値 `channel` は保存済みのデータの値で、名前の付け替えの対象にしない (7 章)。

## 4. 既存データの移行

### 4.1 利用者の DB にあるもの

利用者の DB には、kind が `bot`、`task`、`forget`、`skill` の thread がある。
places は空で、kind `channel` の thread もない (1.2 の終わり)。
それでも、移行はテストで作った DB (places の行がある) でも正しく動くように書く。

### 4.2 手順

移行は `core/src/db.rs` の M16 の threads の作り直し (`m16_set_aside` と `m16_copy`) と同じ型で書く。
この型は、threads を一度作り直した実績がある。

1. **脇へ寄せる** (トランザクションの前、外部キーを切り、`legacy_alter_table` を入れる)：threads に `kind` の列があり、`threads_u1` がまだなければ、`ALTER TABLE threads RENAME TO threads_u1` とする。外部キーを入れたまま名前を変えると、子の表 (events、tasks、prefix_snapshots、journal、limit_waits、places) の `REFERENCES threads` が `threads_u1` に書き換わってしまう。`m16_set_aside` の説明にあるのと同じ理由である。
2. **新しい表を作る**：スキーマのファイルの threads を 3.3 の形に書き換え、places の `CREATE` を消し、`tool_lists` の `CREATE` を足す。脇へ寄せた DB では新しい threads がここでできる。部分一意索引もスキーマに置いてよい (列は作り直した表に最初からある)。
3. **列を足す**：`ADDED_COLUMNS` に `threads.bot_id` (3.3)、`bots.thread_id`、`forget_jobs.thread_id`、`skill_reviews.thread_id` を足す。
4. **写す** (3 の後。`threads.bot_id` と `bots.thread_id` を埋めるため。いまの `Db::init` は `m16_copy` を `migrate` の前に呼んでいるので、この手順は `migrate` の終わりに置く)。`:chat` は Discord の `CHANNEL_DEFAULT` (3.4.4) の JSON で、コードから渡す：

```sql
INSERT INTO threads(id, bot_id, epoch, platform, address, label, created_at)
  SELECT t.id, t.bot_id, t.epoch,
         p.platform, p.bot_id || '/' || p.channel_id,
         CASE WHEN p.id IS NULL THEN ''
              WHEN p.kind = 'dm' THEN 'a direct message'
              WHEN trim(p.name) = '' THEN 'a channel of a server'
              ELSE '#' || ltrim(trim(p.name), '#') END,
         t.created_at
  FROM threads_u1 t LEFT JOIN places p ON p.thread_id = t.id
  ORDER BY t.id;
INSERT INTO tool_lists(scope_kind, scope_id, tools)
  SELECT 'thread', t.id, :chat
  FROM threads_u1 t LEFT JOIN places p ON p.thread_id = t.id
  WHERE t.kind = 'channel' AND p.tier IS NOT 'full';
UPDATE bots SET thread_id =
  (SELECT MIN(id) FROM threads_u1 WHERE bot_id = bots.id AND kind = 'bot');
```

   一覧の行を作るのは `chat` のチャンネルだけである。kind `bot` の thread と `full` のチャンネルは、#296 の版の `["*"]` に当たるので行を作らない (制限しない)。作業の thread にも行を作らない (crate 分割の設計 5.4.8)。`address` は、接続の番号 (U1 の時点ではボットの id) を前に付けて写す (3.3)。places の行がない thread では `p.bot_id` が NULL なので、`address` も NULL になる。

5. **作業の thread を片付ける**：kind `skill` の thread は中身 (events、prefix_snapshots、journal、limit_waits) を消す。いまの `skills_review::sweep` が再起動のときにしていることで、古い振り返りには `skill_reviews.thread_id` がないので、移行のときに済ませる。kind `forget` の thread は消す (いまも再起動の後始末で消している)。
6. **捨てる**：`DROP TABLE places`、`DROP TABLE threads_u1`。

脇へ寄せる手順のあとで落ちても、次の起動で 2 から先が走って終わる。
`threads_u1` があることを目印にするからで、`m16_finishes_after_a_crash_between_rename_and_copy` のテストと同じ形で確かめる。
2 から 6 は一つのトランザクションの中にあり、途中で落ちれば元に戻る。

Discord の設定の JSON にある `tier` と `image` は写さない。
本番にチャンネルの会話はなく (4.1)、P7 まで Discord の発言はチャンネルの会話に入らないので、この二つの値はどこにも効いていない。
アプリの設定画面もこの二つを書いていない (事実。`my-harness/src` を `tier` で検索した)。
`ChannelConfig` から項目を消しても、`BotConfig` は知らない項目を拒まないので (事実。`deny_unknown_fields` がない)、古い JSON はそのまま読める。

### 4.3 落とし穴

- **places を指す外部キー**：外部キーを入れたまま `DROP TABLE places` を行うと、SQLite は先に places の行を消し、places を指す行に削除の動作 (CASCADE なら連鎖して消える) か外部キー違反が起きる。いまのスキーマに places を指す外部キーはない (事実。`REFERENCES places` を検索した。P4 の `memories.speaker_id` が指すのは `speakers` である)。
- **互いを指す外部キー**：`bots.thread_id` は threads を、`threads.bot_id` は bots を指す。ボットを消すと、ボットの行が消えたあとに thread が連鎖して消えるので、`bots.thread_id` は削除を止めない (推測。ボットを消すテストで確かめる)。
- **origin の推し方**：2.3 の 15 の規則は、既存の kind ごとに同じ値を返す。`bot` はチャンネルなしの会話で `human`、`task` は `tasks` に載っていて `bot`、`channel` は `platform` の `discord`、`forget` と `skill` は会話でなく `system` である。
- **チャンネルの名前**：4 の `label` は、いまの `place_role_prompt` が組む言い回しをそのまま写したものである。これで、テストで作ったチャンネルの会話の前置きも移行の前後で変わらない。

### 4.4 テスト

- いまのスキーマで作った DB (どの kind の thread もあり、places の行もある) を移行すると、id、epoch、events がそのまま残ること。`bot` の thread に一覧の行がなく、`bots.thread_id` がそれを指すこと。`chat` のチャンネルに `CHANNEL_DEFAULT` の行ができ、`full` のチャンネルと作業の thread には行がないこと。宛先が接続の番号つきで、名前とともに写ること。`threads.bot_id` が写ること。
- 移行を二度走らせても変わらないこと (`migration_runs_twice` と同じ形)。
- 脇へ寄せたあとで落ちた DB が、次の起動で移行を終えること。
- 既定の会話の前置きとツール一覧が、統合の前後で1バイトも変わらないこと (統合の前の文字列を固定してから移す)。初期の一覧のチャンネルの会話のツール一覧が、いまの `chat_tools` と同じであること。その前置きが、`skills` の節 (`own_only` をやめた分、2.5) のほかは、いまの `for_place` と同じであること。
- 一覧から `bash` を外すと次のターンの一覧から消え、epoch が進み、履歴はそのまま見えること。
- MCP のツールが一覧の名前で絞られること。チャンネルの会話の `web_fetch` が、一覧によらず内向きのアドレスを拒む版であること。
- ボットを消すと、既定の会話もチャンネルの会話も、それらの thread の範囲の一覧も消えること。thread を消すと、その thread の範囲の一覧も消えること (3.4.1)。
- 同じチャンネルの ID でも、接続の番号が違えば別の会話になること (`(platform, address)` の一意索引、3.3)。
- 既存のテストは期待値を変えない。ただし、`thread::create(core, "channel", ..)` と `places::ensure` を呼んでいるテストは呼び出し方と名前を直す (3.6)。話者の設計 7.3 の「既存のテストが変更なしで通る」の例外で、直すのは呼び出しと名前だけである。
- アプリ (`my-harness`) の `cargo test` と `bun run build` が通ること。

### 4.5 U1 の実装で決めたこと

- **チャンネルの web のツール**：チャンネルの会話は、ボットの設定 (`tools_tasks_only` や `Bot.tools`) によらず `web_search` と、内向きのアドレスを拒む版の `web_fetch` を持つ (`tools::channel_web_tools`)。記憶のツールと同じく、ボットのツールを置き換える扱いで、一覧はほかのツールと同じくこれらも絞る。3.4.2 の「一覧はボットのツールを絞るだけ」の例外で、ユーザーの判断による。これで 4.4 の「初期の一覧のチャンネルのツール一覧が `chat_tools` と同じ」が、どのボットでも成り立つ (事実。統合の前の前置きとツール一覧を `core/src/testdata/u1_golden.json` に固定し、作業だけのボットも含めて一致した)。`full` だったチャンネルの `web_fetch` も内向きのアドレスを拒む版になる (3.4.6)。
- **MCP**：一覧に `__` を含む名前がなければ、MCP のサーバーに問い合わせない。
- **places の表がない DB**：利用者の DB には places の表がない (事実。kind `bot` が 6、`skill` が 66、`task` が 310)。移行は空の places を作ってから写す。
- **`ensure_channel`**：ほかのボットの宛先を渡すとエラーにする。
- **`set_tools`**：一覧が変わらないときは epoch を進めない。

## 5. P4 から P6 との順序

### 5.1 いまの状態

読んだ時点で、P1 から P6 と P6b は `main` に入っている (事実。P6 は b40e550、P5 は cfc0957、P4 は 4d86688)。
P5 は places を指す列を足していない (事実。チャンネルごとの上限は、チャンネルの会話の thread_id で events と requests をその都度数える)。places.id を取るのは関数の引数だけで、U1 で 3.5 と 3.6 の表のとおり書き換える。
P4 (#290、記憶の範囲) は 4d86688 で `main` に入った (5.3)。
#293 の入口の設計は 5bb08c7 で `main` に入った。入口の設計は、P6 と P7 の間に P6c (入口を core の `platform.rs` に作る) と P6d (twilight の部分を `ioti-discord` の crate に移す) を置き、どちらも P4 と P5 を待つ。
P7 から先は始まっていない。

### 5.2 順序

1. **この設計書**：文書だけなので、どの段階とも衝突しない。
2. **P4**：入った (4d86688)。U1 は P4 の記憶の形をそのまま使う (5.3)。
3. **U1 (この設計の実装)**：P4 が `main` に入ったので、次に行う。threads の作り直し、`tool_lists` の表と、thread の範囲の一覧による `tools_for` の絞り込み (threads に `tools` の列は作らない。crate 分割の設計 5.4.8)、`threads.bot_id` をホストの足す列にすること (3.3)、`places::Tier` と `ChannelConfig.tier` と `ChannelConfig.image` の撤去、`own_only` の撤去 (3.4.6)、名前の付け替え (3.6) を一つの段階にする。U1 は `bots.rs`、`prefix.rs`、`thread.rs`、`places.rs`、`db.rs`、`consolidate.rs`、`forget.rs`、`skills_review.rs`、`stats.rs`、`tasks.rs`、`slash.rs`、`compaction.rs`、`discord/mod.rs` を書き換える。P4 が入ったので、`memory.rs`、`tools/memory.rs`、`recall.rs`、`consolidate.rs` との衝突はもうない。U1 がこれらに触れるのは名前の付け替え (3.6) だけである。
4. **U2 (一覧のコマンド)** (済み、crate 分割の設計の S5 で入れた)：`/tool` (3.4.5) と警告 (3.4.6)。コマンドは、ツールのレジストリ、範囲の種類のレジストリ、有効なツールの求め方 (積集合) の上に載るので、crate 分割の設計の S5 (ツールの一覧と `/tool`) として行う。U2 と S5 は同じ作業で、別に作らない。`slash.rs` の `Builtin` と、チャンネルの会話での持ち主の判定 (`run_in_channel`) に手を入れる。U1 と分けるのは、U1 が移行と名前の付け替えで大きく、コマンドはその上に小さく載るからである。U1 のあと U2 までの間も、一覧は初期値のまま正しく動く。
5. **P6c と P6d (入口の設計 7.2、7.3)**：U2 のあとに、crate 分割の設計の S7 として行う。入口の設計 7.1 は、thread の統合と P6c を同時に走らせず、どちらかを先に入れるとしている。U1 を先にするのは、P6c が作る入口の層と P7 が、最初から thread_id とチャンネル (3.5 の関数と 3.6 の名前) の上に書けるからである。P6c を先にすると、入口の層が `places::ensure` と `places.id` を使って書かれ、U1 でそれを書き直すことになる。U2 を P6c より先にするのは、P6c が組み込みコマンドを `platform.rs` に移すとき、`/tool` も一緒に移せるからである。U1 と P6c が両方触れるのは `bots.rs` の `run_turn` の返信の周り (2.3 の 9 から 13) だと見ている (推測。P6c を始めるときに U1 の差分と突き合わせる)。
6. **P7**：入口の層の上で、`thread::ensure_channel` を使ってチャンネルの会話を作る。
7. **P8 から P11**：P9 のルーティンの宛先は `routines.thread_id` にする。crate 分割の設計 5.5 では、ルーティンの宛先は `routines.thread_id` だけになり、`routines.bot_id` はなくなる。

crate 分割の設計 7 章の段 (S0 から S9) との順序は次のとおりである。
U1 は S2 から S5 と同じファイル (`bots.rs`、`places.rs`、`thread.rs`、`db.rs`) に触れるので、同時には走らせず、U1 を先に入れる (crate 分割の設計の D7)。
S1 (ioti-web を分ける) は `web/` にしか触れないので U1 と並行してよい。
S2 (ツールのレジストリ) は `tools_for` の置き換えが U1 の `tools_for` の変更と重なるので、U1 のあとにする。
U2 は S5、P6c と P6d は S7 で、S0 から S9 は番号の順に進める。
P7 から先は入口の層の上に載るので、S7 のあとに行う。

U1 は一つの段階 (一つの PR) にする。
threads の作り直しは一度で済ませたいので、会話の統合、作業の thread の kind の撤去、ツールの一覧を分けない。
分けると、前半の段階では kind や tier の列を残したまま新しい列を足すことになり、作り直しが二度になる。

### 5.3 P4 の形と U1

P4 (4d86688) は、記憶の範囲を全体、プロジェクト、話者の三つにして入った (話者の設計の P4)。
`memories.place_id` も、それに代わる thread_id の列も、`Scope::Place` も `Scope::Thread` もない (事実)。
`memories.speaker_id` は `speakers` を指し、places を指す外部キーはない (事実)。
このため U1 は memories に手を入れず、移行の手順 (4.2) にも記憶の列の付け替えはない。
記憶の範囲を範囲の種類 (`scope_kind`、`scope_id`) に付け替えるのは、U1 のあとの crate 分割の設計の S4 である (2.4)。

P4 がチャンネルの有無で分けている所は三つで、どれも places の行で判定している。
U1 では「チャンネルあり」(`thread::conversation` が返すチャンネル) で判定し、名前を 3.6 のとおり改める。

- 記憶のツールの版 (`tools::place_memory_tools`)。いまの `tools_for` は、`full` のチャンネルでは `bot_tools` の記憶のツールをこの版に差し替え、`chat` のチャンネルでは `chat_tools` に入れている (事実)。U1 では、チャンネルのある会話でいつもこの版を使い、入れるかは一覧の名前で決める。
- 更新パス (`memory::update_pass_in` の `place` の引数)。チャンネルのある会話では USER.md を読まず書かず、全体と話者の記憶に書く。
- 統合の話者の記憶の扱い (`consolidate::PLACE_PROMPT`) と、話者のカードと想起 (`recall::speaker_card`、チャンネルで話した話者を探す)。

どれも段階 (`places::Tier`) を読んでいないので、U1 で段階をやめても記憶の振る舞いは変わらない。
P4 が places.rs に足した話者の印の関数 (`thread_speakers`、`speaker_name`、`speakers_in`、`unmark`) は、`mark` と同じく `channel.rs` に移す。

### 5.4 入口の設計と P6 との接点

core の threads はチャンネルを `platform`、`address`、`label` の三つの文字列として持ち、ターンの側 (前置き、記憶、ツール) は中身を読まない。
入口の層 (入口の設計の `platform.rs`、core の中) は、入口から受け取る `ChannelRef` をこの三つに直してから `thread::ensure_channel` に渡す。
`address` は、入口が接続ごとに区別できる形で作った `ChannelRef::address` (Discord では `<接続の番号>/<チャンネルの ID>`、3.3。入口の設計 4.1) で、`label` は `ChannelRef` の `group` の有無と `name` から作る (3.3 の `#general` か `a direct message`)。
`group` (サーバー) と `parent` (Discord スレッドの親) は、入口の層が振り分けと設定を引くのに使い、threads には写さない。
ツールの初期の一覧は入口が決め (Discord では `CHANNEL_DEFAULT`、入口の設計 4.3 の `Platform::channel_tools`)、入口の層が `ensure_channel` に渡す。
`ensure_channel` は会話を作るときだけそれを thread の範囲に書き (3.4.4)、あとは持ち主のコマンドで変わる。
入口の規則 (`ChannelRule`) から `tier` と `image` を消す (入口の設計 4.2)。
持ち主の DM と、公開でないサーバーでの持ち主のメンションを既定の会話へ送る判断 (`Route::Main`) は入口の層に残る。
U1 の時点では bot_id を受け取る関数を呼べばよいので、既定の会話の thread_id を知らなくてよい。
crate 分割の設計の後は core がボットを知らないので、既定の会話の thread は、接続ごとにホストが渡す (同 5.6.2、8.2)。

## 6. フレームワークとホストの線引き

ioti と udamanami は別のマシンの別のプロセスで、ソースも別である。
core はどちらにも属さないライブラリで、両方がこれを使う。
crate の分け方とフレームワークとホストの線引きの全体は crate 分割の設計 2 章から 4 章にあり、この章の表はそのうちこの設計で扱うものである。
線引きの基準は、両方が要るものだけを core に置き、片方だけが要るものはホストの側に置く、というものである。
もう片方が欲しがった時点で core に移す。

この設計で扱うものを、この基準で分けると次のようになる。

| もの | 要るホスト | 置き場所 | 理由 |
|---|---|---|---|
| ツールの一覧 (`tool_lists`) と `/tool` | 両方 (ioti app は既定の会話に一覧を書かない、udamanami はチャンネルが初期の一覧) | core | ツールの一覧は core のターンが組み、コマンドは core の組み込みコマンドである |
| チャンネルの初期の一覧 (`CHANNEL_DEFAULT`) | 両方 (Discord のチャンネルを使うとき) | Discord の入口 (U1 の時点は core の Discord のモジュール、P6d のあとは `ioti-discord`) | core は初期の一覧を持たず、thread を作る側が決める (crate 分割の設計 5.4.7) |
| チャンネルの三つの列と `ensure_channel` | udamanami の公開のチャンネル。どちらも入口を通して使う | core (ターンの側は中身を読まない) | 前置き、更新パス、ターンの枠、黙る印、公開のチャンネルの守りがチャンネルの有無で変わる。core の外からは足せない |
| 振り分けの言葉 (サーバー、DM かチャンネルか、反応のモード、呼び名、`reply_rate`、無視する人) | 両方 (入口の層を通して) | 入口の設計どおり core の入口の層 (`platform.rs`)。threads の列には持たない。places の `kind` と `guild_id` は U1 で消す | 会話の設定でなく、発言をどの会話へ送るかの規則だからである |
| 既定の会話 (`bots.thread_id`) | ioti app のサイドバー。udamanami の持ち主の DM も既定の会話に入る | U1 の時点は core。crate 分割の設計の S8 で ioti app に移る | 既定の会話はボットの概念で、ボットは ioti app に移る。ioti-discord が持ち主の DM を送る先の thread は、接続ごとにホストが渡す (crate 分割の設計 5.6.2) |
| 未読、OS の通知、送信待ち、`bots.status` | ioti app だけ | U1 の時点は core にあり、既定の会話に結びつけたまま、ほかの会話に広げない。crate 分割の設計の S8 で、未読と通知は ioti app に移り、送信待ちは thread ごとの列として core に残り、`bots.status` は core の thread ごとの状態と ioti app のボットの状態に分かれる | crate 分割の設計 5.6.2、5.8 |
| チャンネルなしの会話を一つのボットに何本も作る関数 | どちらも要らない | 作らない | |
| 会話ごとのモデル、会話ごとの役割の文、会話ごとの記憶の範囲 | どちらも要らない | 作らない | |

threads の新しい列には Discord の名前を出さない。
一覧はツールの名前、チャンネルは `platform` の文字列で、`discord` はデータとして入るだけである。
twilight と Discord の JSON の設定は、入口の設計の P6d で `ioti-discord` に移る。

## 7. 採らなかった案

- **kind を残して値だけ整理する**：`bot` と `channel` を `conversation` にまとめる案である。kind を見て分岐する作りが残り、メインの会話は「places の行がない」という形で表されたままになる。
- **threads に「メインか」の列を足す**：kind の言い換えで、`bots.thread_id` と同じ事実を二か所に持つことになる。どの会話がボット単位のものを受けるかはボットの側の事実なので、ボットの行に持つ。
- **段階 (`chat` と `full`) を残す**：二つの名前では、`chat` に1つだけ足すことを表せない。`ChannelConfig.image` のように、足したいツールごとに項目が増える (1.2 の五つ目)。名前の一覧なら、MCP のツールも含めて同じ形で足し引きできる。
- **一覧を Discord の設定 (`BotConfig.channels`) に持つ**：3.4.1 のとおり。既定の会話の一覧の置き場所がなく、二か所に持つ問題も残る。
- **外す一覧 (deny の一覧) を持つ**：既定の会話から1つだけ外すために、許す一覧と外す一覧の二つを持つ案である。有効なツールは見える範囲の一覧の積集合なので、狭い範囲の一覧は絞るだけで、外したい名前は一覧に入れなければ足りる。一覧のない範囲から1つ外すときは、ある名前すべての一覧を作ってから消す (3.4.5)。拒否を持つと、どの範囲の何が効いたかが二つの表から決まり、積集合なら一覧を並べれば分かる (crate 分割の設計 5.4.1、9 章)。
- **初期値をボットごとの設定にする**：いま要る所がない (3.4.4)。
- **強いツールを足すとき確かめを求める**：持ち主が名前を打つこと自体が確かめになっている (3.4.6)。
- **報告とタスクの結果を、頼んだ会話へ返す**：`task_create` を一覧に足したチャンネルの会話でタスクを作ったら、結果はその会話に返すほうが自然に見える。しかし、報告のカードとフォームは既定の会話に置き、アプリで答えるものである。いまそうしたチャンネルの会話を使う人はいないので、要るようになったら `tasks` に頼んだ会話の列を足す。
- **チャンネルと thread の対応を入口の設定 (JSON) に持つ**：ボットを消したときに対応が残り、外部キーで消せない。同じ宛先を1本にする制約も DB で守れない。
- **形B と形C**：3.2 のとおり。
- **`requests.thread_kind` の名前を変える**：値は請求の用途の札で、thread の kind ではない (1.1)。名前は紛らわしいが、変えるとアプリの統計の画面と型 (`src/api.ts` の `thread_kind`、`BreakdownBy`) も変わる。thread の統合とは別の話なので、この設計では扱わない。
- **`bots.thread_id` を NOT NULL にする**：3.3 のとおり。
- **`last_activity` を既定の会話だけで測る**：いまの挙動に近いが、共有の記憶を書いている最中のチャンネルの会話を無視して統合を走らせることになる。2.3 の 16 の注意つきで、ボットの会話すべてで測る。

## 8. ユーザーの判断

- **D1 記憶の範囲を独立した設定にするか**：独立させない。ユーザーが推奨のとおり決めた。#296 で、範囲は全体、話者、プロジェクトだけになり、ツールの一覧は記憶のツールを許すかだけを決める形に改めた (2.4)。その後 crate 分割の設計で、範囲は種類 (`all`、`bot`、`project`、`speaker`、`discord_role`) と番号の組になった。
- **D2 P4 と P5 に、鍵を thread_id にするよう今伝えるか**：今伝える。ユーザーが推奨のとおり決めた。その後 D4 でチャンネルごとの記憶の範囲そのものをやめ、P4 はその形で入ったので、鍵の話はなくなった (5.3)。
- **D3 段階をやめ、ツールの名前の一覧にする**：ユーザーの方針 (#296)。`chat` と `full` は初期値の由来にとどめる (3.4.4)。web_fetch の守りや埋め込みの禁止など P5 の守りは、一覧と関係なくチャンネルの会話にいつもかかる別の層とする (3.4.6)。その後 crate 分割の設計で、一覧は threads の列でなく範囲ごとの表 `tool_lists` になり、U1 は最初から `tool_lists` で作ると決まった (crate 分割の設計の D7)。
- **D4 チャンネルごとの記憶の範囲を作らず、チャンネルのターンでは USER.md に書かない**：ユーザーの方針で、P4 (4d86688) がこの形で入った。P4 の範囲は全体、プロジェクト、話者の三つで、crate 分割の設計の S4 で範囲の種類に付け替える (2.4)。誰の発言でも全体の記憶に書けることは決定済み (話者の設計 10 章の決定 3) で、記憶のツールもほかのツールと同じく一覧で1つずつ許す。
- **D5 一覧のコマンドの置き場所**：core の組み込みコマンドにする。ユーザーが推奨のとおり決めた。`/compact` と同じ道で、Discord でもアプリでも同じように打てる (3.4.5)。決めたときのコマンドの名前は `/channel tool` で、crate 分割の設計で範囲を受ける `/tool` になった。
