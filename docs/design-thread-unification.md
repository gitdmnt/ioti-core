# 設計: thread の kind をやめ、場を thread の属性にする

task #294 の成果物である。
コードは変えていない。
読んだコードは `main` の b40e550 (話者の設計の P6 まで入った ioti-core) と、ioti アプリ (`my-harness`) の呼び出し側である。
本文で「事実」として書くことはコードで確かめた。
確かめていないことは「推測」と書き、確かめ方を添えた。

前提の設計は `docs/design-multi-speaker.md` で、以下「話者の設計」と呼び、章を「話者の設計 2.2」のように引く。
Discord の接続を core から切り出す設計 (#293、`docs/design-platform-abstraction.md`、以下「入口の設計」) と並行して書き、先に `main` に入った入口の設計に言葉と順序を合わせた。
二つの設計の接点は 5.2、5.4、6 章にまとめた。

目的は二つある。
一つは、thread の kind をやめることである。
ボットは1体で記憶を共有し、会話ごとの違いは記憶の読み書きの範囲とツールの強さだけ、というユーザーの考えを形にする。
もう一つは、thread と places の二重構造をなくすことである。

## 言葉の使い方

この文書では次の言葉を次の意味で使う。
話者の設計と同じ言葉 (持ち主、話者、段階) は同じ意味である。

- **会話**：ボットが誰かと話す thread。持ち主の会話 (いまのメインの会話) と、サーバーのチャンネルや持ち主以外との DM の会話がある。
- **作業の thread**：会話でない thread。タスクのサブエージェント、忘却のエージェント、スキルの振り返りが使う。
- **場**：会話がつながっている外の所。プラットフォームの名前 (`discord`)、そのプラットフォームでの宛先の id、前置きに出す表示名の三つで表す。話者の設計では表 (`places`) だったが、この設計では thread の属性にする。
- **場のある会話**、**場のない会話**：場の属性を持つ会話と持たない会話。場のない会話には持ち主だけが書く (5.4 の振り分けによる)。
- **既定の会話**：ボットの行が指す会話 (`bots.thread_id`)。ボットを作ると一緒にでき、bot_id だけを受け取る関数の宛先になる。いまのメインの会話がこれに当たる。

## 1. いまの形

### 1.1 kind の値と、それを読む所

`threads.kind` の値は `bot`、`task`、`forget`、`skill`、`channel` の五つである (事実。`core/schema/10_bots.sql` の説明)。
kind を読む所は次のとおりである。

| ファイル | 関数や定数 | kind で決めていること |
|---|---|---|
| `core/src/bots.rs` | `SELECT`、`create` | `t.kind = 'bot'` の JOIN で `Bot.thread_id` を決める。ボットを作るとき `bot` の thread を作る |
| `core/src/places.rs` | `ensure` | 場を作るとき `channel` の thread を作る |
| `core/src/tasks.rs` | タスクの作成 | `task` の thread を作る |
| `core/src/forget.rs` | `THREAD_SCOPE`、再起動の後始末 | 忘却のエージェントが探す範囲から `forget` の thread を外す。残った `forget` の thread を消す |
| `core/src/skills_review.rs` | `sweep` | 再起動のとき `skill` の thread を空にする |
| `core/src/consolidate.rs` | `last_activity` | `bot` の thread の最後の発言で、ボットが暇かを決める |
| `core/src/thread.rs` | `infer_origin` | origin を持たない利用者行の origin を kind から推す |
| `core/src/stats.rs` | `PROJECT_GROUP_SQL`、`TASK_THREAD_SQL` | `th.kind = 'task'` でタスクの請求を分ける |

`requests.thread_kind` (利用の統計) は別の列である。
値に `compaction`、`memory`、`image` があり、これらは thread の kind ではない。
この列は「何のための請求か」の札で、threads の kind を写したものではない (7 章)。

実行の列が持ち主の会話と場の会話を分ける所は、kind を読んでいない (事実)。
`bots.rs` の `thread_handle` は、thread_id がボットの `Bot.thread_id` と同じなら `main`、`places::by_thread` で場の行が引けたら `place` としている。
つまり、メインか場かの区別は、いまでも「ボットの行が指しているか」と「場の行があるか」で決まっている。
kind の `bot` と `channel` が効いているのは、`Bot.thread_id` を JOIN で決める1か所だけである。

### 1.2 thread と places の二重構造

places は話者の設計 2.2 で足した表で、場1つに thread 1本を持つ。
この形には四つの問題がある。

一つ目は、識別子が二つあることである。
場を指す関数 (`send_place_input`、`cancel_place`、`place_status`、`CoreEvent::PlaceStatus`) は `places.id` を取り、ほかの thread の関数は thread_id を取る。
これから入る P4 の `Scope::Place` と P9 の `routines.place_id` も `places.id` で計画されている (話者の設計 4.2、7.2)。
同じ会話を二つの番号で呼ぶので、呼ぶ側はいつも `places::get` か `places::by_thread` で付け替えている。

二つ目は、持ち主の会話に places の行がないことである。
段階は `places.tier` に書くが、持ち主の会話の段階 `full` はどこにも書かれていない。
`bots.rs` の `tools_for` は、場の行がないことから `bot_tools` を選んでいる (`_ => bot_tools(core, bot)`)。
持ち主の会話だけが「行がない」という形で表されていて、ほかの会話と同じ設定で語れない。

三つ目は、places の列に Discord の言葉が入っていることである。
`kind` (`channel` か `dm`) は前置きの文 (`prefix.rs` の `place_role_prompt`) で言い回しを変えるのに使うだけで、`guild_id` は core のどこでも読んでいない (事実。`discord` の外で `guild_id` を検索した)。

四つ目は、段階が二か所にあることである。
P6 は Discord の設定のチャンネルごとの項目 (`ChannelConfig.tier`) に段階を足した。
`places.tier` にも段階がある。
どちらを正とするかは、まだ決まっていない。

なお、places の行を作るのはいまテストだけである (事実。`places::ensure` の呼び出しはテストにしかなく、P6 の `take` は `Route::Place` を P7 まで捨てる)。
利用者の DB の places は空である。

## 2. kind をやめた後の表し方

### 2.1 三つの事実

thread の振る舞いの違いは、次の三つだけで決める。

- **段階**：thread の列 `tier`。ここで話す人をどこまで信頼するかを表す。強いツールと、持ち主のもの (USER.md と案件の記憶) を見せるかがこれで決まる。
- **場**：thread の列 `platform`、`address`、`label`。ここで話すのが持ち主だけか、ほかの人もかを表す。発言の印、黙り方、話者と場の記憶、入力を取り消さないこと、ターンの枠がこれで決まる。
- **既定の会話**：ボットの列 `thread_id`。ボット単位のもの (サイドバーの状態、未読、通知、送信待ち、報告とフォームの置き場所) をどの会話に結びつけるかを表す。

段階と場は別の問いに答えている。
段階は信頼の度合いで、場は話し手の顔ぶれである。
持ち主の会話は「段階 `full`、場なし、既定の会話」になる。
公開のチャンネルの会話は「段階 `chat`、場あり」になる。
話者の設計 5.2 の `full` の場は「段階 `full`、場あり」である。

既定の会話を指す列は、kind の言い換えではない。
kind は thread が自分の種類を持ち、実行の側がそれを見て分岐するものだった。
`bots.thread_id` は「ボット単位のものをどの会話に付けるか」というボットの側の事実で、ターンの中身 (前置き、ツール、記憶の範囲) はこれを見ない。
これを見るのは、bot_id を受け取る公開の関数と、ボットに1つしかない表示 (状態、未読) だけである (2.3 の表の 9 から 13)。

### 2.2 メインの会話の表し方

いまメインの会話だけが持つものは、次のように三つの事実へ割り当てる。

- **強いツール** (ファイル、bash、タスク、報告、フォーム、ルーティン、手紙、`skill_manage`、MCP)：段階 `full`。
- **案件の記憶**：段階 `full`。
- **USER.md を前置きに入れること**：段階 `full`。
- **更新パスが USER.md に書くこと** (`user_add`、`user_rewrite`)：場なし。
- **入力が届いたら走っているターンを取り消すこと**：入力を送る関数 (いまと同じ。P3 で決めたとおり、取り消すかは送る関数で決まる)。
- **報告、フォーム、タスクの結果、宛先のないルーティン、手紙の届く先**：既定の会話。どれも bot_id で宛てられていて、bot_id は既定の会話に解決する。
- **アプリのサイドバーの状態、未読、通知、送信待ち**：既定の会話。

USER.md を読むことと書くことを別の事実に付けたのには理由がある。
読むことを段階に付けるのは、`full` ではファイルのツールが USER.md を読めるからである (`tools/mod.rs` の `resolve_in` は共有の USER.md を許している)。
`full` で前置きから USER.md を外しても、何も守れない。
書くことを場に付けるのは、更新パスが「この発言は持ち主の事実だ」とみなして書くからである。
場のある会話では、`full` であっても話しているのは持ち主の友人かもしれない。
その人の事実が持ち主の人物像に入るのを防ぐため、場のある会話では更新パスは話者の記憶 (`speaker_add`) に書く (話者の設計 4.4)。

### 2.3 いまの分岐の行き先

いまのコードで「メインか場か」を見て分けている所を、三つの事実のどれで決めるかに置き換える。

| | いまの分岐 | いまの条件 | 統合後の条件 | 理由 |
|---|---|---|---|---|
| 1 | 前置き (`prefix::for_bot`、`for_place`) | 場の行の有無 | 段階と場から一つの関数で組む | 2.5 |
| 2 | ツール (`bots::tools_for`) | `place.tier` | 段階 | 話者の設計 5.2 |
| 3 | MCP のツール (`run_turn`) | 場なしか `full` | 段階 `full` | 同上 |
| 4 | スキルの見え方 (`place_skill_view` の `own_only`) | `chat` | 段階 `chat` | 同上 |
| 5 | 要約の指示 (`compaction::is_place`) | 場の行の有無 | 場あり | 話者ごとの約束を残すのは複数人の会話だけでよい |
| 6 | 黙る印 (`places::is_no_reply`) | 場の行の有無 | 場あり | 黙る書き方を教えるのは場のある会話の前置きだけ |
| 7 | ターンの枠 (`PLACE_TURNS`) | メイン以外 | 場あり | 枠は多くのチャンネルから同時に呼ばれることへの備えである |
| 8 | 取りこぼしの確認 (`action_check`) | メイン | 場なし | 持ち主の頼みを確かめるもので、場のある会話では話しているのが持ち主とは限らない |
| 9 | `bots.status` と `CoreEvent::BotStatus` | メイン | 既定の会話。ほかの会話は `CoreEvent::ThreadStatus` | サイドバーにボット1つの状態を出すため |
| 10 | 送信待ち (`queued_inputs`) | メイン | 既定の会話 | アプリの Cmd+Enter はボット単位で溜める |
| 11 | フォームの知らせ (`forms::discord_hint`) | メイン | 既定の会話 | フォームは既定の会話に置かれる |
| 12 | 未読と通知 (`unread::reply_ended`) | メイン | 既定の会話 | アプリが見せる会話だけを数える |
| 13 | 返信の送り先 (`discord::turn_ended`) | メイン | 既定の会話はいまの返信先、場のある会話はその場 | 入口の設計の返信先 (`platform::turn_ended`) が受ける |
| 14 | 更新パスと想起 (P4) | 会話 | 2.4 | |
| 15 | `infer_origin` | kind | 作業の thread でタスクのものなら `bot`、場ありならその `platform`、場なしの会話なら `human`、ほかは `system` | 既存の行で結果は変わらない (4.3) |
| 16 | `consolidate::last_activity` | kind `bot` | ボットの会話すべて (`tier` が NULL でない thread) | 記憶は全部の会話で共有するので、どれかの会話が動いている間は暇ではない |
| 17 | 忘却の探す範囲 (`forget::THREAD_SCOPE`) | kind が `forget` でない | `forget_jobs.thread_id` に載っていない | 2.6 |
| 18 | 振り返りの後始末 (`skills_review::sweep`) | kind `skill` | `skill_reviews.thread_id` | 2.6 |
| 19 | 統計のタスクの分け方 (`stats.rs`) | `th.kind = 'task'` | `tasks` に thread_id がある | タスクの thread はもともと `tasks.thread_id` から指されている |

16 は場のある会話で挙動が変わる。
にぎやかなサーバーでは、ボットが1時間暇になる時間 (`consolidate::IDLE_MS`) がなかなか来ず、統合が遅れるおそれがある。
udamanami を動かしてそうなったら、統合の条件を見直す。
いまは場の行が本番にないので、変えても誰の挙動も変わらない。

### 2.4 記憶の範囲と書き込み

記憶の範囲は、段階と場から決まる。
話者の設計 4.4 の表は、メインの会話を「段階 `full`、場なし」、チャンネルの会話と持ち主以外の DM を「段階 `chat`、場あり」と読み替えれば、この表と同じになる。

| 範囲 | 読む | 書く |
|---|---|---|
| 全体 (`Scope::Bot`) | いつも | いつも (話者の設計 10 章の決定 3) |
| その会話 (`Scope::Thread`。話者の設計の「場」の範囲) | 場あり | 場あり |
| 話者 | 場あり：その会話に出た話者。段階 `full`：検索ですべて | 場あり：そのターンに話した話者 |
| ほかの会話 | 段階 `full`：検索で | 書かない |
| 案件 | 段階 `full` | 段階 `full` |
| USER.md (前置き) | 段階 `full` | |
| USER.md (更新パス) | | 場なし |

場のない会話には、その会話の範囲を設けない。
場のない会話で話すのは持ち主で、持ち主についてのことは USER.md と全体の記憶に入るからである。
設けると、既定の会話の記憶のツールに範囲の引数が増え、ツールの定義が変わってキャッシュが崩れる (話者の設計 7.1 の「メインの会話のツール一覧は1バイトも変えない」に反する)。

記憶の範囲を、段階と別の設定 (読む範囲の列、書く範囲の列) にはしない。
組み合わせを数えると、独立した設定が意味を持つ所がないからである。
段階 `full` で記憶だけを狭めても、ファイルのツールと bash が DB のファイルと USER.md を読めるので、守りにならない。
段階 `chat` で持ち主の記憶を見せたい会話は、いまのところない。
要る会話が出てきたら、そのとき列を足す (NULL を「段階から決める」とすれば、既存の行はそのままでよい)。
ユーザーはこの判断を認めた (8 章の D1)。

### 2.5 前置き

前置きは `prefix::for_thread` 一つで組む。
節は、いまと同じ `system`、`soul`、`user`、`skills`、`memory`、`history` である。

- `system`：基本の文、場の文、段階の文、ボットの役割の文 (`bot.role_prompt`) をこの順につなぐ。場なしの文は「持ち主と話している、返信は持ち主のチャットに流れる」、場ありの文は「どこにいるか (`label` と `platform`)、発言の印の読み方、黙り方」である。段階 `full` の文はタスク、報告、フォームの決まりで、段階 `chat` の文は「ここは私的な場ではない、持ち主のことを話さない」である。
- `user`：段階 `full` のときだけ USER.md を入れる。
- `skills`：段階の見え方 (2.3 の 4)。
- `memory`：2.4 の読む範囲。

いまの二つの組み合わせは、統合の前と1バイトも違わない前置きを出すこと。
段階 `full` で場なしの組み合わせは、いまの `for_bot` と同じでなければならない (話者の設計 7.1 のキャッシュの条件)。
段階 `chat` で場ありの組み合わせは、いまの `for_place` と同じにする。
いまの `role_prompt` と `place_role_prompt` を上の部品に分けるとき、この二つが元の文字列に戻るように切る。
段階 `full` で場ありの組み合わせは、USER.md と段階 `full` の文が入る点でいまの `for_place` と変わる。
本番にこの組み合わせの会話はないので、変えてよい。

### 2.6 作業の thread

作業の thread は、それを使う行から thread_id で指し、thread の側には何者かを持たせない。

- タスク：いまも `tasks.thread_id` で指している。
- 忘却：`forget_jobs.thread_id` を足し、走っている間の thread を指す。探す段と確かめる段は順に走るので、1列で足りる。終わったら thread を消し、列を NULL に戻す。再起動のときは、この列が指す thread を消す。
- スキルの振り返り：`skill_reviews.thread_id` を足す。いまと同じく thread の行は残して中身だけ消す (`requests` と `tool_calls` が thread_id を持ち続けるため)。

会話かどうかは `tier` が NULL でないことで分かる。
`tier` が NULL の thread は、そのツールを走らせる側 (タスク、忘却、振り返り) が決める、という意味である。
「会話かどうか」を聞く所は、2.3 の 15 と 16、再起動のときに途中のターンを続ける所 (`bots::start`)、ボットの会話の一覧の四つだけである。

## 3. places と threads のまとめ方

### 3.1 三つの形

次の三つを比べた。

- **形A (1行にまとめる)**：threads に `tier`、`platform`、`address`、`label` の列を足し、places をなくす。
- **形B (いまの places を残す)**：places は自分の id を持ったまま残す。kind だけを消し、持ち主の会話にも places の行を作る。
- **形C (会話の設定の表にする)**：places を、thread_id を主キーにした設定の表に作り直す。自分の id は持たない。持ち主の会話にも行を作る。

### 3.2 比べた結果

| | 形A | 形B | 形C |
|---|---|---|---|
| 会話の識別子 | thread_id だけ | thread_id と places.id | thread_id だけ |
| 持ち主の会話の段階 | `threads.tier` | 足した places の行 | 足した設定の行 |
| 会話かどうかの見分け | `tier` が NULL でない | places に行がある | 設定の表に行がある |
| 同じボットの同じ宛先を1本にする制約 | 部分一意索引 `(bot_id, platform, address) WHERE address IS NOT NULL` | いまの `UNIQUE (bot_id, platform, channel_id)`。場なしの行は宛先が NULL になる | bot_id が threads にしかないので、bot_id を写すかコードで守る |
| 作業の thread への影響 | NULL の列が4つ付く | ない | ない |
| 移行 | threads を作り直し、places を消す | places に行を足す | places を作り直す |

形Bは採らない。
二重構造の中心である二つの識別子が残るからである。
もし形Bにすれば、P4 の `Scope::Place` も P9 の `routines.place_id` も places.id のまま増え続け、付け替えの関数がなくならない。

形Cは識別子が一つになり、作業の thread も汚さない。
しかし、一意の制約に bot_id が要るので、bot_id を threads と設定の表の二か所に持つことになる。
二か所に持てば、どちらが正かという問題が段階のとき (1.2 の四つ目) と同じ形でまた起きる。
写さずにコードで守る道もあるが、DB で守れる制約を手放す理由がない。
四つの列のためだけに表を一つ増やすことにもなる。

### 3.3 推奨：形A

形Aを推奨する。
会話は「設定を持った thread」になり、thread は thread のまま1行で済む。
作業の thread に付く NULL の列は、「段階を持たない (ツールは走らせる側が決める)」「場を持たない」をそのまま表しているので、意味のない列ではない。

```sql
-- threads (作り直したあと)
CREATE TABLE IF NOT EXISTS threads (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE,
  epoch INTEGER NOT NULL DEFAULT 0,
  tier TEXT CHECK (tier IN ('full', 'chat')), -- NULL = 作業の thread (ツールは走らせる側が決める)
  platform TEXT,                              -- 場のプラットフォーム。NULL = 場なし
  address TEXT,                               -- そのプラットフォームでの宛先の id。core は中身を読まない
  label TEXT NOT NULL DEFAULT '',             -- 前置きに出す場の名前 (#general など)
  created_at INTEGER NOT NULL,
  CHECK ((platform IS NULL) = (address IS NULL)),
  CHECK (address IS NULL OR tier IS NOT NULL)
);
CREATE UNIQUE INDEX IF NOT EXISTS threads_place
  ON threads(bot_id, platform, address) WHERE address IS NOT NULL;

-- bots に足す列
--   thread_id INTEGER REFERENCES threads(id)  -- 既定の会話
-- 作業の thread を指す列
--   forget_jobs.thread_id INTEGER REFERENCES threads(id) ON DELETE SET NULL
--   skill_reviews.thread_id INTEGER REFERENCES threads(id) ON DELETE SET NULL
```

places の `kind` と `guild_id` は core から消す。
DM かチャンネルかの言い回しは、場の名前 (`label`) を作る側 (入口の設計の入口の層、5.4) が決める。
たとえばチャンネルなら `#general`、DM なら `a direct message` を渡す。
前置きは `label` を手を加えずに出す。
いまの `place_role_prompt` は `#` を自分で足しているので、`label` に `#` を含めて渡せば出る文字列は変わらない。

`bots.thread_id` は NULL を許す列にする。
ボットを作るときは、ボットの行、thread の行、ボットの行の更新を一つのトランザクションで行う (いまの `bots::create` もトランザクションの中で thread を作っている)。
NOT NULL にするには、ボットと thread が互いを指すので、外部キーを遅延 (`DEFERRABLE INITIALLY DEFERRED`) にしなければならず、bots の表の作り直しも要る。
得られるのは DB の側での保証だけで、コードの側の不変条件 (作るときに必ず埋まる) で足りる。

### 3.4 段階の出どころ

core の中で段階を持つのは `threads.tier` だけにする。
場のある会話では、段階の設定の置き場所は P6 の Discord の設定 (`ChannelConfig.tier`。入口の設計では `ChannelRule::tier`) のままとする。
入口の層は、発言を会話へ入れるときに規則の段階を `thread::ensure_place` に渡す。
`ensure_place` は、会話がなければその段階で作り、あって段階が違えば `set_tier` と同じく書き換えて epoch を進める。
これで流れは設定から DB への一方向になり、どちらが正かという問題 (1.2 の四つ目) はなくなる。

udamanami は udasaba で画面なしに動くので、段階を決める場所は設定のほうが合う。
アプリの設定画面 (話者の設計 P10) も、段階の欄を Discord の設定画面に置く計画である。
場のない会話 (既定の会話) の段階は、core の `thread::set_tier` で変える。
ボットを作るときの既定は `full` である。

`ChannelConfig.image` (場ごとに `image_generate` を入れる) も、実装するときは同じ道を通す。
このとき thread の列を足す。
いまは実装がないので、列は足さない。

### 3.5 関数の対応

| いま | 統合後 |
|---|---|
| `thread::create(core, kind, bot_id)` | 作業の thread は `thread::create(core, bot_id)`。会話は下の二つで作る |
| `bots::create` の中の kind `bot` の thread | 段階 `full` の場のない会話を作り、`bots.thread_id` に入れる |
| `places::ensure(core, bot_id, &NewPlace)` | `thread::ensure_place(core, bot_id, &Place { platform, address, label }, tier)`。thread_id を返す |
| `places::get(core, place_id)`、`places::by_thread` | `thread::conversation(core, thread_id)` (段階と場を返す。作業の thread なら None) |
| `places::list(core, bot_id)` | `thread::conversations(core, bot_id)` (既定の会話を含む) |
| `places::set_tier(core, place_id, tier)` | `thread::set_tier(core, thread_id, tier)` (既定の会話にも使える) |
| `bots::send_place_input(core, place_id, ..)` | `bots::send_thread_input(core, thread_id, ..)` (取り消さない) |
| `bots::cancel_place`、`bots::place_status` | `bots::cancel_thread`、`bots::thread_status` |
| `CoreEvent::PlaceStatus { place_id, .. }` | `CoreEvent::ThreadStatus { thread_id, .. }` |
| `prefix::for_bot`、`prefix::for_place` | `prefix::for_thread` (2.5) |
| `bots::tools_for(core, bot, Option<&Place>)` | `bots::tools_for(core, bot, &Conversation)` |
| `bots::compact_place(core, place_id, ..)` (P5) | `bots::compact_thread(core, thread_id, ..)` (既定の会話の `compact` と一つにする) |
| `slash::run_in_place(core, place_id, ..)`、`slash::expand_in_place(core, &Place, ..)` (P5) | thread_id と `Conversation` を取る形にする |
| `bots::place_skill_view(bot_id, &Place)` (P5) | `bots::skill_view_for(bot_id, &Conversation)` (段階 `chat` なら自分のスキルだけ) |
| `places::over(core, &Place, ..)` (P5) | `Conversation` を取る形にする。数え方は今も場の会話の thread_id で events と requests を数えているので変わらない |
| `Scope::Place(place_id)` (P4 の計画) | `Scope::Thread(thread_id)` |
| `routines.place_id` (P9 の計画) | `routines.thread_id` |

`places::mark`、`NO_REPLY`、`is_no_reply` は場の台帳ではなく話者の発言の整形なので、台帳の関数が `thread.rs` に移ったあとも残す。
モジュールの名前は実装で決める。

bot_id を受け取るいまの公開の関数 (`bots::send_user_message`、`send_user_input`、`queue_user_message`、`enqueue_system_input`、`cancel`、`prewarm`、`consolidate`、`compact`) は、既定の会話について今と同じに動く (話者の設計 7.1)。
アプリが使う `Bot.thread_id` の JSON の形も変わらない。
アプリの `src/api.ts` は `PlaceStatus` も places も使っていないので (事実。`my-harness` を検索した)、名前を変えてもアプリの型は変わらない。

## 4. 既存データの移行

### 4.1 利用者の DB にあるもの

利用者の DB には、kind が `bot`、`task`、`forget`、`skill` の thread がある。
places は空で、kind `channel` の thread もない (1.2 の終わり)。
P4 が `memories.place_id` を入れていれば、その値もすべて NULL である (場の行がないので)。
それでも、移行はテストで作った DB (場の行がある) でも正しく動くように書く。

### 4.2 手順

移行は `core/src/db.rs` の M16 の threads の作り直し (`m16_set_aside` と `m16_copy`) と同じ型で書く。
この型は、threads を一度作り直した実績がある。

1. **脇へ寄せる** (トランザクションの前、外部キーを切り、`legacy_alter_table` を入れる)：threads に `kind` の列があり、`threads_u1` がまだなければ、`ALTER TABLE threads RENAME TO threads_u1` とする。外部キーを入れたまま名前を変えると、子の表 (events、tasks、prefix_snapshots、journal、limit_waits、places) の `REFERENCES threads` が `threads_u1` に書き換わってしまう。`m16_set_aside` の説明にあるのと同じ理由である。
2. **新しい表を作る**：スキーマのファイルの threads を 3.3 の形に書き換え、places の `CREATE` を消す。脇へ寄せた DB では新しい threads がここでできる。部分一意索引もスキーマに置いてよい (列は作り直した表に最初からある)。
3. **列を足す**：`ADDED_COLUMNS` に `bots.thread_id`、`forget_jobs.thread_id`、`skill_reviews.thread_id` を足す。
4. **写す** (3 の後。`bots.thread_id` を埋めるため。いまの `Db::init` は `m16_copy` を `migrate` の前に呼んでいるので、この手順は `migrate` の終わりに置く)：

```sql
INSERT INTO threads(id, bot_id, epoch, tier, platform, address, label, created_at)
  SELECT t.id, t.bot_id, t.epoch,
         CASE t.kind WHEN 'bot' THEN 'full' WHEN 'channel' THEN COALESCE(p.tier, 'chat') END,
         p.platform, p.channel_id,
         CASE WHEN p.id IS NULL THEN ''
              WHEN p.kind = 'dm' THEN 'a direct message'
              WHEN trim(p.name) = '' THEN 'a channel of a server'
              ELSE '#' || ltrim(trim(p.name), '#') END,
         t.created_at
  FROM threads_u1 t LEFT JOIN places p ON p.thread_id = t.id
  ORDER BY t.id;
UPDATE bots SET thread_id =
  (SELECT MIN(id) FROM threads_u1 WHERE bot_id = bots.id AND kind = 'bot');
```

5. **作業の thread を片付ける**：kind `skill` の thread は中身 (events、prefix_snapshots、journal、limit_waits) を消す。いまの `skills_review::sweep` が再起動のときにしていることで、古い振り返りには `skill_reviews.thread_id` がないので、移行のときに済ませる。kind `forget` の thread は消す (いまも再起動の後始末で消している)。
6. **P4 の列を付け替える**：P4 が `memories.place_id` を入れていた場合だけ行う (5.3)。
7. **捨てる**：`DROP TABLE places`、`DROP TABLE threads_u1`。

脇へ寄せる手順のあとで落ちても、次の起動で 2 から先が走って終わる。
`threads_u1` があることを目印にするからで、`m16_finishes_after_a_crash_between_rename_and_copy` のテストと同じ形で確かめる。
2 から 7 は一つのトランザクションの中にあり、途中で落ちれば元に戻る。

### 4.3 落とし穴

- **places を指す外部キー**：外部キーを入れたまま `DROP TABLE places` を行うと、SQLite は先に places の行を消し、places を指す行に削除の動作 (CASCADE なら連鎖して消える) か外部キー違反が起きる。P4 が `memories.place_id` に `REFERENCES places` を付けていれば、6 を 7 より前に済ませなければならない。
- **列を消せない場合**：SQLite の `ALTER TABLE DROP COLUMN` は、索引に入っている列と外部キーの列を消せない。`memories.place_id` に索引があれば先に索引を消す。外部キーが付いていれば、memories を作り直すことになる (`memories_v2_prepare` と `memories_v2_copy` の型。全文検索の表と trigger も作り直す)。これを避けるため、P4 には places を指さない形で作ってもらいたい (5.3、8 章の D2)。
- **互いを指す外部キー**：`bots.thread_id` は threads を、`threads.bot_id` は bots を指す。ボットを消すと、ボットの行が消えたあとに thread が連鎖して消えるので、`bots.thread_id` は削除を止めない (推測。ボットを消すテストで確かめる)。
- **origin の推し方**：2.3 の 15 の規則は、既存の kind ごとに同じ値を返す。`bot` は場なしの会話で `human`、`task` は `tasks` に載っていて `bot`、`channel` は `platform` の `discord`、`forget` と `skill` は会話でなく `system` である。
- **場の名前**：4 の `label` は、いまの `place_role_prompt` が組む言い回しをそのまま写したものである。これで、テストで作った場の前置きも移行の前後で変わらない。

### 4.4 テスト

- いまのスキーマで作った DB (どの kind の thread もあり、場の行もある) を移行すると、id、epoch、events がそのまま残ること。`bot` の thread の段階が `full` になり、`bots.thread_id` がそれを指すこと。場の段階、宛先、名前が写ること。
- 移行を二度走らせても変わらないこと (`migration_runs_twice` と同じ形)。
- 脇へ寄せたあとで落ちた DB が、次の起動で移行を終えること。
- 既定の会話の前置きとツール一覧が、統合の前後で1バイトも変わらないこと (統合の前の文字列を固定してから移す)。
- ボットを消すと、既定の会話も場のある会話も消えること。
- 既存のテストは期待値を変えない。ただし、`thread::create(core, "channel", ..)` と `places::ensure` を呼んでいるテストは呼び出し方を直す。話者の設計 7.3 の「既存のテストが変更なしで通る」の例外で、直すのは呼び出しだけである。
- アプリ (`my-harness`) の `cargo test` と `bun run build` が通ること。

## 5. P4 から P6 との順序

### 5.1 いまの状態

読んだ時点で、P1、P2、P3、P6、P6b は `main` に入っている (事実。P6 は b40e550)。
P5 (#291、公開の場の安全装置) は cfc0957 で `main` に入った。
P5 は places を指す列を足していない (事実。場ごとの上限は、場の会話の thread_id で events と requests をその都度数える)。places.id を取るのは関数の引数だけで、U1 で 3.5 の表のとおり書き換える。
P4 (#290、記憶の範囲) は作業ツリーで動いていて、読んだ時点ではまだ `main` に入っていない。
#293 の入口の設計は 5bb08c7 で `main` に入った。入口の設計は、P6 と P7 の間に P6c (入口を core の `platform.rs` に作る) と P6d (twilight の部分を `ioti-discord` の crate に移す) を置き、どちらも P4 と P5 を待つ。
P7 から先は始まっていない。

### 5.2 順序

1. **この設計書**：文書だけなので、どの段階とも衝突しない。
2. **P4**：今のまま進める。ただし、会話ごとに新しく持つものの鍵は `places.id` でなく thread_id にしてもらう (5.3)。
3. **U1 (この設計の実装)**：P4 が `main` に入ってから行う。U1 は `bots.rs`、`prefix.rs`、`thread.rs`、`places.rs`、`db.rs`、`consolidate.rs`、`forget.rs`、`skills_review.rs`、`stats.rs`、`tasks.rs`、`slash.rs` と記憶の範囲の規則 (P4 が書く `memory.rs`、`tools/memory.rs`) を書き換える。P5 は `bots.rs`、`places.rs`、`slash.rs`、`discord/images.rs`、`tools/web_fetch.rs`、`web` に手を入れた (事実。cfc0957)。話者の設計 8 章の項目から推すと、P4 は `memory.rs`、`tools/memory.rs`、`consolidate.rs`、`recall.rs`、`prefix.rs` (話者のカード) に手を入れる (推測。P4 の差分が出たら突き合わせる)。並べて走らせると同じファイルでぶつかる。
4. **P6c と P6d (入口の設計 7.2、7.3)**：U1 のあとに行う。入口の設計 7.1 は、thread の統合と P6c を同時に走らせず、どちらかを先に入れるとしている。U1 を先にするのは、P6c が作る入口の層と P7 が、最初から thread_id と場 (3.5 の関数) の上に書けるからである。P6c を先にすると、入口の層が `places::ensure` と `places.id` を使って書かれ、U1 でそれを書き直すことになる。U1 と P6c が両方触れるのは `bots.rs` の `run_turn` の返信の周り (2.3 の 9 から 13) だと見ている (推測。P6c を始めるときに U1 の差分と突き合わせる)。
5. **P7**：入口の層の上で、`thread::ensure_place` を使って場の会話を作る。
6. **P8 から P11**：P9 のルーティンの宛先は `routines.place_id` でなく `routines.thread_id` にする。

U1 は一つの段階 (一つの PR) にする。
threads の作り直しは一度で済ませたいので、会話の統合と作業の thread の kind の撤去を分けない。
分けると、前半の段階では kind の列を残したまま新しい列を足すことになり、作り直しが二度になる。

### 5.3 P4 と P5 への申し送り

P4 には次の二つを頼む。

- 場の範囲の記憶は `memories.thread_id` (場の会話の thread_id) で持ち、`Scope::Thread(thread_id)` とする。places を指す外部キーは付けない。いまのコードでも、場の会話の thread_id は `Place.thread_id` で分かり、記憶のツールは `ToolCx::thread_id` を受け取っているので、places.id を経由する理由がない。
- 範囲を決めるときに `threads.kind` と `places.kind` を新しく読まない。場かどうかは `places::by_thread`、段階は `place.tier` で決める。U1 でそれぞれ「場あり」と `threads.tier` に置き換わる。

P5 は申し送りの前に `main` に入ったが、上限は場の会話の thread_id で数えているので、頼むはずだったことは満たされている。

P4 がすでに `memories.place_id` で入っていたら、U1 の手順 6 で付け替える。
`memories.thread_id` を足し、`UPDATE memories SET thread_id = (SELECT thread_id FROM places WHERE id = memories.place_id) WHERE place_id IS NOT NULL` で写し、`place_id` を消す (4.3 の条件に注意する)。
`Scope` の JSON の種類は `place` から `thread` に変わるが、アプリはまだ使っていない (話者の設計 P10)。
どちらの道でも最後の形は同じで、違いは U1 の手間と落とし穴の数である。

### 5.4 入口の設計と P6 との接点

core の threads は場を `platform`、`address`、`label` の三つの文字列として持ち、ターンの側 (前置き、記憶の範囲、ツール) は中身を読まない。
入口の層 (入口の設計の `platform.rs`、core の中) は、入口から受け取る `PlaceRef` をこの三つに直してから `thread::ensure_place` に渡す。
`address` は `PlaceRef::channel` (Discord スレッドならそのスレッドの id)、`label` は `PlaceRef` の `group` の有無と `name` から作る (3.3 の `#general` か `a direct message`)。
`group` (サーバー) と `parent` (Discord スレッドの親) は、入口の層が振り分けと設定を引くのに使い、threads には写さない。
段階は、入口の層が規則 (`ChannelRule::tier`) の値で `ensure_place` に渡す (3.4。入口の設計 4 章の「規則を正とする」と同じ決め方である)。
持ち主の DM と、公開でないサーバーでの持ち主のメンションを既定の会話へ送る判断 (`Route::Main`) は入口の層に残り、bot_id を受け取る関数を呼べばよいので、既定の会話の thread_id を知らなくてよい。

## 6. フレームワークとホストの線引き

ioti と udamanami は別のマシンの別のプロセスで、ソースも別である。
core はどちらにも属さないライブラリで、両方がこれを使う。
線引きの基準は、両方が要るものだけを core に置き、片方だけが要るものはホストの側に置く、というものである。
もう片方が欲しがった時点で core に移す。

この設計で扱うものを、この基準で分けると次のようになる。

| もの | 要るホスト | 置き場所 | 理由 |
|---|---|---|---|
| 段階と、段階ごとのツールの組 | 両方 (ioti は既定の会話が `full`、udamanami はチャンネルが `chat`) | core | ツールの一覧は core のターンが組む |
| 場の三つの列と `ensure_place` | udamanami の公開のチャンネル。どちらも入口を通して使う | core (ターンの側は中身を読まない) | 前置き、記憶の範囲、ターンの枠、黙る印が場の有無で変わる。core の外からは足せない |
| 振り分けの言葉 (サーバー、DM かチャンネルか、反応のモード、呼び名、`reply_rate`、無視する人) | 両方 (入口の層を通して) | 入口の設計どおり core の入口の層 (`platform.rs`)。threads の列には持たない。places の `kind` と `guild_id` は U1 で消す | 会話の設定でなく、発言をどの会話へ送るかの規則だからである |
| 既定の会話 (`bots.thread_id`) | 両方 (ioti のサイドバー、udamanami の持ち主の DM) | core | bot_id を受け取る関数の宛先である |
| 未読、OS の通知、送信待ち、`bots.status` | ioti だけ | いまは core にある。この設計では既定の会話に結びつけたまま、ほかの会話に広げない | core から出すかは、ホストの入口を整理する段階で扱う |
| 場のない会話を一つのボットに何本も作る関数 | どちらも要らない | 作らない | |
| 会話ごとのモデル、会話ごとの役割の文、会話の間で記憶の範囲を分け合う仕組み | どちらも要らない | 作らない | |

threads の新しい列には Discord の名前を出さない。
段階は `full` と `chat`、場は `platform` の文字列で、`discord` はデータとして入るだけである。
twilight と Discord の JSON の設定は、入口の設計の P6d で `ioti-discord` に移る。

## 7. 採らなかった案

- **kind を残して値だけ整理する**：`bot` と `channel` を `conversation` にまとめる案である。kind を見て分岐する作りが残り、メインの会話は「places の行がない」という形で表されたままになる。
- **threads に「メインか」の列を足す**：kind の言い換えで、`bots.thread_id` と同じ事実を二か所に持つことになる。どの会話がボット単位のものを受けるかはボットの側の事実なので、ボットの行に持つ。
- **記憶の範囲を独立した列にする** (読む範囲と書く範囲)：2.4 のとおり、独立させても意味を持つ組み合わせがない (8 章の D1 でユーザーが認めた)。
- **報告とタスクの結果を、頼んだ会話へ返す**：段階 `full` の場のある会話でタスクを作ったら、結果はその会話に返すほうが自然に見える。しかし、報告のカードとフォームは既定の会話に置き、アプリで答えるものである。いま段階 `full` の場のある会話を使う人はいないので、要るようになったら `tasks` に頼んだ会話の列を足す。
- **場と thread の対応を入口の設定 (JSON) に持つ**：ボットを消したときに対応が残り、外部キーで消せない。同じ宛先を1本にする制約も DB で守れない。
- **形B と形C**：3.2 のとおり。
- **段階を Discord の設定だけに持つ**：既定の会話にも段階が要るが、既定の会話は Discord の設定にない。core が段階を持ち、設定はそれを書く側に回る (3.4)。
- **`requests.thread_kind` の名前を変える**：値は請求の用途の札で、thread の kind ではない (1.1)。名前は紛らわしいが、変えるとアプリの統計の画面と型 (`src/api.ts` の `thread_kind`、`BreakdownBy`) も変わる。thread の統合とは別の話なので、この設計では扱わない。
- **`bots.thread_id` を NOT NULL にする**：3.3 のとおり。
- **場のない会話にも、その会話の範囲の記憶を持たせる**：2.4 のとおり。
- **`last_activity` を既定の会話だけで測る**：いまの挙動に近いが、共有の記憶を書いている最中の場の会話を無視して統合を走らせることになる。2.3 の 16 の注意つきで、ボットの会話すべてで測る。

## 8. ユーザーの判断

- **D1 記憶の範囲を独立した設定にするか**：独立させず、段階と場から決める (2.4)。ユーザーが推奨のとおり決めた。
- **D2 P4 と P5 に、鍵を thread_id にするよう今伝えるか**：今伝える (5.3)。ユーザーが推奨のとおり決めた。P5 はすでに `main` に入っていて、鍵は thread_id になっているので、伝える先は P4 だけである。P4 が `memories.place_id` で入った場合は、U1 で付け替える (4.2 の手順 6)。
