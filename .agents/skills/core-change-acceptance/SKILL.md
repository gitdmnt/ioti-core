---
name: core-change-acceptance
description: "ioti-core のスキーマ、移行、公開 API を変えたあとの受け入れ確認の手順。my-harness app の cargo check、実 DB の写しでの移行テスト、前置きとツール一覧を固定して前後を比べるテストを行い、app への影響を報告するときに使う。"
---

# core の変更の受け入れ確認

ioti-core (worktree) でスキーマ、移行、公開の型や関数を変えたあと、コミットしてターンを終える前に使う。
受け入れには、たいてい次の三つの確認と「ioti app がどう壊れるか」の報告が含まれる。

## 1. app (my-harness) の cargo check

main の checkout は使わず、`/tmp` に組み立てる。app の workspace の依存が git 指定なら、一時 worktree の `Cargo.toml` だけで `ioti-core`、`ioti-router`、`ioti-discord` をそれぞれ `../ioti-core/core`、`../ioti-core/router`、`../ioti-core/discord` のパス指定に変える。git 指定のままでは変更前の crate を検査して成功するので、`cargo check` の出力で検査中の各 crate がこの worktree のパスを指すことを必ず確かめる。

```bash
R=/tmp/accept-root; mkdir -p $R
ln -s <この worktree の絶対パス> $R/ioti-core
(cd ~/programs/my-harness && git worktree add --detach $R/mh main)   # 指定のコミット以降か merge-base --is-ancestor で確かめる
mkdir -p $R/mh/dist && [ -f $R/mh/dist/index.html ] || touch $R/mh/dist/index.html
cd $R/mh/src-tauri && CARGO_TARGET_DIR=$R/target cargo check && CARGO_TARGET_DIR=$R/target cargo test
```

- worktree の外 (`$R/mh`) から `../ioti-core` を辿るので、シンボリックリンクの名前は必ず `ioti-core` にする。
- 壊れたら、原因を core の変更と app の古さに分ける。app のコミットが、core の main にまだない derive などを前提にしていることがある (`git log` で core 側の対応コミットを探す)。app の修正は作業範囲の外なので、直さず報告の決定事項に出す。
- S0 以降、app が使う crate 名は `ioti_core` と `ioti_router` (パッケージ名 `ioti-core`、`ioti-router`)。grep は `ioti_core::` で引く。ツール周りで app が使うのは `ioti_core::tools::names()` (引数なし) と `tools::image::read_output` (と注記の `tools::letters::MAX_KEY`) だけなので、ツールの組み方を変えるときもこの形は保つ。
- 初回のビルドを速くするには、`cargo check` の前に `mkdir -p $R/target && cp -cR ~/programs/my-harness/target/debug $R/target/` (APFS の clonefile で数秒) をしておく。依存は作り直されず、ワークスペースの crate だけが作られる。
- `CoreEvent` に変種や項目を足すときは、app 側の使い方を `grep -rn "CoreEvent::" src-tauri/src` で確かめる (いまは `Notification`、`Badge` を match し `BotChanged` を作るだけで、`_ =>` がある)。項目を足した変種を core の中で `{ a, b }` と全項目で match している所はコンパイルが落ちるので `..` にする。画面 (`src/api.ts`) は知らない `type` と余分な項目を無視する。
- `ioti_router::Content` に変種を足すときは、app の `src-tauri/src/forget.rs` (`render_event`) が全変種を match していてコンパイルが落ちるので、1行足せば通ることを `$R/mh` で確かめて報告に写す。画面は `src/api.ts` の `Content` の型と `src/views/Transcript.tsx` の `ContentView` に新しい `type` がなく、何も描かれない (落ちはしない)。core の中の全変種の match は `core/src/thread.rs` と `core/src/stats.rs`、router は `wire/anthropic.rs` の `assistant_block`。
- `$R/mh` を書き換えたあと、ゴールデンを書き直して差分を見るには `S2_GOLDEN_WRITE=1 U1_GOLDEN_WRITE=1 cargo test golden` と `S2_GOLDEN_WRITE=1 cargo test tools_are_those` を `$R/mh/src-tauri` で走らせる (ioti-core の側にはこのゴールデンがなく、0 件で終わる)。ツールの説明を変えると、ツールの hash に加えて u1 の `hashes.system` も変わる (前置きの文は同じまま)。
- 報告には、app が使っていない型と関数 (grep で確かめる) と、起動時に起きる振る舞いの変化 (移行、ツールの増減) を書く。
- core の trait に既定実装の付きのメソッドを足したときは、app が cargo check を通っても機能が働いていないことがある (既定が「何もしない」なら、発言が黙って捨てられる)。app の `impl` で上書きが要るかを報告の決定事項に出し、既定の挙動 (ログに出すなど) を報告に書く。
- app の書き換えが避けられない変更 (core から crate を分ける、`Core::open` の引数を変える、名前を消す) では、まず手を入れない `$R/mh` で check が落ちることを確かめ、次に同じ `$R/mh` に最小の書き換え (依存の追加、`use` と呼び出しの付け替え) を当てて `cargo check` と `cargo test` を通す。`git diff -- . ':!Cargo.lock'` を書き換えの一覧として報告に写し、`hold_merge` を true にする (親が my-harness 側のタスクと続けて入れる)。my-harness の本体にはコミットしない。core は新しい crate を名指しできない (逆向きの依存) ので、`ioti_core::<旧モジュール>` を re-export で残す手はない。
- core のモジュールを app へ移す (S8 の形) ときは `references/move-modules-to-app.md` の手順と落とし穴を先に読む。
- S7 以降、Discord は `ioti_discord` (`discord/`) にあり、app は `Core::open(.., &[&ioti_discord::SCHEMA])` の直後に `ioti_discord::register(&core)` を呼ぶ。core のテストは ioti-discord を使えないので、話者の台帳の表と `speaker` の種類は `agent::testutil` の代わり (`SPEAKERS`、`testutil::core` が入れる) で動く。ホストの crate へ表や範囲の種類を移すときは、同じ形で testutil に代わりを置くとゴールデンが保てる。
- 列を動かしたときは app の SQL を `grep -rnE "SELECT|INSERT|UPDATE |DELETE FROM" src-tauri/src` で洗い、触る表と列を報告に書く。
- cargo check が通っても画面は壊れうる。core の型の JSON (項目名、serde の形、列挙の値) を変えたら、`src/api.ts` の型と `src/views/` で `\.(<旧項目名>)\b` を grep し、DB に入る文字列の値 (例 `archive_reason`) を変えたら `src/i18n/*.ts` の訳の表を見る。読む所がない古い項目は型だけのずれ、訳のない値は生で出ると分けて書く。
- 組み込みコマンド (`slash::Builtin`、`slash::Done`) を足すときは特に注意する。画面の `src/views/Transcript.tsx` は候補の説明を `const [desc, hint] = t.slash.builtin[e.builtin]` で引くので、訳のない値が `slash::entries` に出ると候補の一覧の描画が落ちる。画面に訳が入るまで `entries` からは外す。`src/views/BotView.tsx` の `slashDoneText` は知らない `kind` の `Done` に何も出さない (落ちはしない)。app が使う `slash::submit(core, bot_id, text)`、`builtin`、`entries` の形は保つ。
- `register_base` に組み込みツールを足すと、app の `src-tauri/src/bots.rs` のテストの `ORCHESTRATION` (既定の会話のツール名の一覧) と、app の `src-tauri/src/testdata/s2_tools_golden.json`、`u1_golden.json` が変わる。名前の差分が足したツールだけかを確かめる。タスクには入らない (app の `tasks.rs` の `task_tools` はレジストリから `tools::names()` だけを取る)。チャンネルの会話の初めの一覧は `discord/src/lib.rs` の `CHANNEL_DEFAULT` で決まる。
- core に常駐のループを足すときは、ホストが起こす入口を確かめる。ioti app は `src-tauri/src/lib.rs` の `start_core`、udamanami は `~/programs/udamanami/manami/src/main.rs` で、どちらも `turns::start` と `routines::start` を呼ぶ。新しい `start` を両方に足させるより、既存の `start` から呼ぶとホストの呼び忘れが起きない。

## 2. 実 DB の写しでの移行テスト

```bash
sqlite3 "$HOME/Library/Application Support/net.udama.ioti/harness.db" "VACUUM INTO '/tmp/accept_copy.db'"
HARNESS_DB_COPY=/tmp/accept_copy.db cargo test -p ioti-core --lib -- --ignored real_copy
```

- `VACUUM INTO` は WAL の中身も含めた一貫した写しを作る。元の DB に書き込まない。
- app の `migrates_a_real_copy` は `HARNESS_DB_COPY` の写しを**その場で**開いて移行するので、2 回目に走らせると移行済みの形を見る。走らせるたびに `VACUUM INTO` で新しい写しを作る。
- 利用者の DB は手元のスキーマより古い版のことがある (表がない、列がない)。移行はない表を空で作ってから写すようにし、real_copy のテストに前後の数の照合を足す。
- 逆に、インストール済みのアプリが main の core で動いているので、実 DB がすでに最新の形に移行済みのこともある (例: S4 の後は `memories.bot_id` がない)。「移行の前の形」を読む確かめは、その形のときだけ走らせる (列の有無で分ける)。最新の形の写しには、開く前後で `sqlite_master` の (type, name, sql) と全表の行数が変わらないことを確かめる (`migrates_a_real_copy` の `schema_sql` と `table_counts`)。スキーマの分割や移行の並べ替えのように「何も変えないはず」の変更は、これがいちばん強い確かめになる。
- 列を足す移行を書いたら、`migrates_a_real_copy` の「最新の形」の条件 (`current`) に `has_column(&c, "<表>", "<新しい列>")` を足す。足さないと、まだ列のない実 DB の写しで `schema_sql` の比較が落ちる。あわせて、移行の前に古い所から読んだ値と、移行の後に新しい列から読んだ値が同じことの照合を足す (SQL の `json_extract` で古い JSON から読める)。
- core 側の `db.rs` の `opens_a_real_copy_with_cores_schema_only` (real_copy) も、写しの形と開いた後の `schema_sql` を比べるので、列や表を足すと落ちる。こちらは `current` で止めず (止めると今の実 DB で走らない)、写しに新しい列がないときだけ、開いた後の `schema_sql` と `table_counts` から新しい表と索引を除き、足した表の `sql` から `ALTER` が末尾に付けた `, <列> <型>)` を `)` に戻してから比べる (#770 の `had_peak` の形)。
- 一度だけ走らせたいデータ移行は、`ADDED_COLUMNS` を使わず、`migrate` の中で `if !has_column(...)` を見てから列を足し、値を写す。`ADDED_COLUMNS` は `migrate` より先に列を足すので、`migrate` の中からはその列が足されたばかりかどうか分からない。新しい DB は `CREATE` に列を書いておけば、移行は何もしない。列を消した DB を `Db::open` で開き直すテストで確かめられる (`ALTER TABLE ... DROP COLUMN`)。
- スキーマは `db::CORE` と `app::SCHEMA` (`core/src/app/schema.rs`) に分かれている (S6)。表や移行を足すときは持ち主の側に置き、`db.rs` の `core_schema_stands_alone` (core のスキーマだけの DB で外部キーが core の表しか指さない) を通す。core のテストは `agent::testutil::core_only` / `Core::open_core_only` で開ける。

## 3. 前後で変わらないことの固定 (ゴールデン)

前置きやツール一覧が「1バイトも変わらない」ことが受け入れにあるときは、変更の前のコミットを別の worktree (`git worktree add --detach /tmp/base <base>`) に出し、そこで値を JSON に書き出すテストを一時的に足して走らせる。
出力を `core/src/testdata/` に置き、変更後のテストで読み比べる。
データのパスなど環境で変わる値はハッシュせず、キーだけで比べる。

別の worktree を作らない手もある: 変更の前に、同じ worktree で「`S2_GOLDEN_WRITE=1` のような環境変数があれば `concat!(env!("CARGO_MANIFEST_DIR"), "/src/testdata/<名前>.json")` に書き、なければ `include_str!` と比べる」テストを足し、中身 `{}` の空ファイルを置いて書き出しを一度走らせ、そのテストだけを先にコミットする。そのあとで本体を変える。前の版で通ったことがコミットの履歴に残る。ツールの組は `agent::tool_defs` の名前と `prefix::tools_hash` (説明と引数まで含む) を比べ、ボットの設定 (`tools`、`tools_tasks_only`) と会話の種類 (既定の会話、一覧のあるチャンネル、ないチャンネル、一覧で絞ったもの) の組み合わせを並べる。

変更でゴールデンが変わるのが正しいとき (ツールの説明や前置きの文を変えた) は、`U1_GOLDEN_WRITE=1` や `S2_GOLDEN_WRITE=1` を付けて該当テストを走らせて書き直し、`git diff core/src/testdata/` で、ツールの名前が変わらず、変わったのが意図した hash と文だけかを確かめてから報告に書く。

## 4. 仕上げ

- 手順1の前に `git log --oneline main..` と `git log --oneline HEAD..main` を見る。作業中に main が進み、my-harness の main がそれを前提にしている (新しい列や項目) と、app のテストは core の変更と関係なく落ちる。自分で `git rebase main` して衝突を直し (動かしたコードへの main の変更は移した先に手で写す)、そのあと `git rebase -x "cargo test -p ioti-core --lib --no-run -q" main` で全コミットが単独で通ることを確かめる。
- テストを core のスキーマだけ (`core_only`) に移す作業では、`agent::testutil::core` の中身を一時的に `Core::open_core_only` と固定の `Setup` に差し替えて全件を流すと、まだ app の表に頼るテストがモジュールごとに一覧できる。確かめたら元に戻す。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets`、`cargo fmt --check`。
- Windows でも通す方針 (7b9688f 以降): OS ごとの処理と libc は ioti-platform だけに置き、core などのテストでも cfg と libc を使わない (プロセスの確かめは platform の tests に置く)。Mac から確かめられるのは `cargo clippy -p ioti-platform --all-targets --target x86_64-pc-windows-msvc -- -D warnings` (と `x86_64-unknown-linux-gnu`) まで。ワークスペース全体は aws-lc-sys や rusqlite の bundled が windows.h を求めて落ちるので、報告にそう書く。
- `ScriptedLlm` と multi_thread の tokio を使うテスト (`consolidate_now_rerenders_the_prefix`、`reply_off_screen_is_unread_and_notified` など) は、全件を並べて走らせると時々落ちる。単独で走らせて通るなら、変更の前のコミットの worktree (`CARGO_TARGET_DIR=<worktree>/target/base` で依存を使い回す) で数回走らせ、前から不安定かどうかを確かめて報告のリスクに書く。終わったら `target/base` も消す。
- app と画面を並行タスクが直しているときは、`~/programs/my-harness` の main の `git log` を見る。相手がもう合わせて入れていれば、手順1の check はその main で走らせ、決定事項には出さない。
- `git worktree remove --force $R/mh && git worktree prune` (my-harness 側で) と `rm -rf $R /tmp/accept_copy.db /tmp/base`。
- 設計書との食い違い (二つの節が矛盾するなど) は、実装でどちらかに合わせ、設計書に「実装で決めたこと」の節を足し、報告の決定事項に出す。
