# core のモジュールを ioti app (my-harness) へ移すとき

core から消したモジュールを app に移し、app で通るかを `/tmp` の写しで確かめるときの手順と落とし穴。

## 手順

1. 移す先の中身は git の履歴から取る (`git -C <core> show <base>:core/src/<path>`)。手でコピーせず、スクリプト (移すファイルの一覧、testdata、`core/schema` の SQL を `src-tauri/schema/` へ) にして、my-harness の写しで「機械的な移動」を1コミットにする。手で直す分は2つ目のコミットにすると、引き継ぎのパッチが読める。
2. スクリプトの書き換え:
   - 移したファイル: core のモジュールを指す `crate::X` を `ioti_core::X` に。`use crate::{a, b::{..}}` の並びは項目ごとに app と core に分ける。
   - 元からある app のファイル (commands、`lib.rs`、`shell.rs`): `ioti_core::<app のモジュール>` を `crate::` に。
   - テストの Core と DB: `Core::open_in_memory(_with)`、`Db::open(_in_memory)` を app の `testutil.rs` の関数 (core のスキーマ、`ioti_discord::SCHEMA`、`app::SCHEMA`、`app::register`) に。
   - 手で書くファイル (下の同名の層、`testutil.rs`) は第2パスの対象から外す。外さないと `pub use ioti_core::X::*;` が `crate::X::*` になり、自分を glob import して壊れる。
3. core と app にまたがるモジュール (stats、i18n、tools、skills、roles など) は、app に同じ名前のモジュールを置き `pub use ioti_core::X::*;` に app の分を足す。移したコードの `crate::X` を変えずに済む。名前がぶつかる型 (`i18n::Msg`) は glob をやめて名前を並べて re-export する。
4. `CARGO_TARGET_DIR=/tmp/<root>/target cargo check --tests --message-format short 2>&1 | grep -E "^src-tauri" | sort -u` を回し、出たものを、core の `pub` 化 (worktree 側を直す) と app の手直しに分けて潰す。
5. 依存は core と同じ版にする (rusqlite は同じ版でないと SQLite が二つになる)。dev-dependencies に `ioti-core = { workspace = true, features = ["testutil"] }` と `tempfile`。
6. 引き継ぎは `git format-patch <base>..HEAD` と `git bundle create` を `/tmp` でない置き場 (`~/Library/Caches/net.udama.ioti/<名前>/`) に置き、my-harness 側のタスクの後に消すと報告に書く。

## 落とし穴

- core の `cfg!(test)` や `#[cfg(test)]` の値は app のテストでは効かない (依存の crate は test cfg で作られない)。待ち時間などの定数は `cfg!(any(test, feature = "testutil"))` にする。症状は app のテストの「condition not reached within 10s」。
- core に `pub(crate)` のものは `pub use` で出し直せない。app のテストが core の内部 (ターンを回す関数など) を使うなら `pub` にする。
- 移した後は、core で `pub` だったため警告の出なかった使われない関数が app で dead_code になる。消すか、テストだけが使うものに `#[cfg(test)]` を付ける。
- core の DB の移行テストのうち app の表を使うものは app へ、core の表だけのものは core のスキーマだけで (`Db::init_with(conn, &[])`) core に残す。`include_str!` の相対パスは移した先で直す。
- 長い `&&` の連鎖で変数を設定すると、途中で落ちたとき後ろの `ls $D` などが空の変数で走る。引き継ぎの置き場を作る前に git の状態 (`git log`、`git reflog`) を確かめる。
