# bash ツールのサンドボックス

`bash` ツールの実行先を、ホスト直接 (既定) と rootless podman の使い捨てコンテナから選べる。実装は `core/src/sandbox.rs` と `core/src/tools/shell.rs`。

## 設定

settings の `sandbox` キーに JSON オブジェクトを入れる。全項目が省略可で、未設定ならホスト実行 (従来どおり)。設定は `bash` の呼び出しごとに読むので、再起動は要らない。

```json
{
  "backend": "podman",
  "podman": "podman",
  "image": "localhost/ioti-sandbox:latest",
  "network": false,
  "memory": "8g",
  "cpus": "1",
  "pids": 256,
  "home_volume": "ioti-sandbox-home"
}
```

| 項目 | 既定 | 意味 |
| --- | --- | --- |
| backend | host | `host` か `podman` |
| podman | podman | 実行ファイル |
| image | localhost/ioti-sandbox:latest | 使うイメージ |
| network | false | false で `--network=none` |
| memory | 8g | `--memory` (swap も同値) |
| cpus | 1 | `--cpus` |
| pids | 256 | `--pids-limit` |
| home_volume | ioti-sandbox-home | `HOME` (`/home/sandbox`) に使う podman の名前付きボリューム。`null` か空文字で無効になり、`HOME=/tmp` で何も残さない |

イメージは `podman build -t localhost/ioti-sandbox:latest containers/sandbox` で作る (bash、coreutils、git、python3、curl、ripgrep など)。

設定の入れ方 (例): `sqlite3 <data_dir>/<db> "INSERT INTO settings(key,value) VALUES('sandbox','{\"backend\":\"podman\"}') ON CONFLICT(key) DO UPDATE SET value=excluded.value"`。

## コンテナの形

`podman run --rm --name ioti-sbox-… --read-only --network=none --memory --memory-swap --cpus --pids-limit --cap-drop=all --security-opt=no-new-privileges --userns=keep-id --tmpfs=/tmp --volume=ioti-sandbox-home:/home/sandbox:rw --env=HOME=/home/sandbox --env=PATH=/home/sandbox/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin --volume=<cwd>:/work:rw [追加のマウント] --workdir=/work <image> bash -c <command>`

`home_volume` を無効にしたときは、ホーム用の `--volume` と `PATH` を渡さず `--env=HOME=/tmp` になる。

追加のマウント (`core/src/tools/shell.rs` の `extra_mounts`)。ホスト側のディレクトリが実在するときだけ付く。データディレクトリそのものはマウントしないので、`auth.json`、DB、`config.json`、`SOUL.md`、`USER.md` はコンテナから見えない。

| コンテナ内 | ホスト側 | 権限 |
| --- | --- | --- |
| `/skills` | `<data_dir>/skills` | 読み書き (rw) |
| `/mcp` | `<data_dir>/mcp` | 読み書き (rw) |
| `/skills-bundled` | `<data_dir>/skills-bundled` | 読み取り専用 (ro) |
| `/tool-outputs` | そのスレッドの spill dir (`<data_dir>/tool-outputs/<thread_id>`) | 読み取り専用 (ro) |
| `/parent-work` | `<data_dir>/work` (作業ディレクトリが `<data_dir>/work/tasks/<id>` のように `work` の下にあるときだけ。`work` そのものが作業ディレクトリなら付かない) | 読み取り専用 (ro) |

- ルートは読み取り専用。書けるのは `/work` (ツールの作業ディレクトリ)、tmpfs の `/tmp`、ホーム用ボリュームの `/home/sandbox`、それに `/skills` と `/mcp` だけ。
- コンテナは実行ごとに消えるが、ホーム用ボリュームは残る。`uv` や `pip install --user` で入れたコマンドとパッケージ、各種キャッシュが次の実行でも使える。`~/.local/bin` に入るコマンドに `PATH` を通してある。ボリュームは初回の実行で podman が自動で作る。
- ホーム用ボリュームは全ての `bash` 実行 (場やタスクの区別なし) で共有される。別にしたいときは `home_volume` に別の名前を入れる。
- 片付け: ホームを初期化したいときや使わなくなったときは、実行中のコンテナが無い状態で `podman volume rm ioti-sandbox-home` を実行する (名前を変えた場合はその名前)。中身と大きさは `podman volume inspect ioti-sandbox-home` で場所を調べて確認できる。使われていないボリュームをまとめて消すなら `podman volume prune`。
- `--userns=keep-id` でコンテナ内のユーザーはホストの実行ユーザーと同じ UID になり、`/work` に書いたファイルの所有者が揃う。ホストの root にはならない。
- ホストの環境変数 (API キーなど) は渡さない。ホスト実行時の `build_env` の変数もコンテナには入らない。
- 後始末: 実行を抜けるとき (正常終了、タイムアウト、キャンセル、future の破棄) に必ず `podman rm -f -t 0 --ignore <name>` を実行する。podman クライアントだけを kill してもコンテナは生き残ることを実機で確認したため、`--rm` に頼らず名前で消している。

## 脅威モデル

守るもの: ホストの資格情報 (`~/.ssh`、トークン、設定ファイル)、データディレクトリ (DB、`auth.json`、`config.json`、他の場の作業ディレクトリ)、ホストのネットワーク。

想定する攻撃者: プロンプトインジェクションや公開ボットの利用者に誘導された、悪意または暴走したコマンド。

防げるもの:
- ホストのファイルの読み出しと改変 (見えるのは作業ディレクトリと上の表の追加マウントだけ)。
- ネットワーク経由の持ち出しと内部ネットワークへの到達 (既定)。
- メモリ、CPU、プロセス数の枯渇 (fork bomb を含む)。
- 常駐 (コンテナは実行ごとに消える。作業ディレクトリとホーム用ボリュームに置いたファイルは残る)。

防げないもの:
- 作業ディレクトリとホーム用ボリュームの中身の破壊と、そこに置かれた秘密の読み出し。どちらにも資格情報を置かないこと。ホーム用ボリュームに置かれたファイル (シェルの設定や `~/.local/bin` のコマンド) は次の実行に影響するので、怪しいときは `podman volume rm` で消す。
- `/skills` と `/mcp` の改変。書き込めるので、スキルや MCP の設定を書き換えて後の実行やほかのスレッドの振る舞いを変えられる。`/skills-bundled`、`/tool-outputs`、`/parent-work` は読み出しだけできる (`/parent-work` からは同じ `work` の下にある他のタスクの作業ディレクトリも読める)。
- カーネルやランタイムの脆弱性によるコンテナ脱出。rootless と cap-drop で被害は実行ユーザー (ai) の権限に限られる。ai に余計な権限を持たせない。
- `network: true` にした場合の外部通信。
- ディスク容量 (作業ディレクトリとホーム用ボリュームは書き放題)。必要ならホスト側でクォータを掛ける。

## 他のツールについての見解

`read` `write` `edit` `grep` `glob` は今はホストで動くが、`ToolCx::cwd` の外へは出られない作りになっている。そのため、コマンドを実行する `bash` だけをコンテナに入れれば、任意コードの実行という主な脅威は塞がる。これらをコンテナに入れても得るものは少なく、足す不利益が大きい (毎回 podman を起動する遅さ、tool-outputs の spill dir など複数ディレクトリのマウント、パス解決の二重化)。残る穴はシンボリックリンクで、コンテナ内の `bash` が作業ディレクトリに作ったリンクを、ホストの `read` が辿る可能性がある。公開運用でこれを塞ぐには、ファイルツール側で解決後のパスが cwd の内側か確認する (canonicalize) のが筋で、コンテナに移すより単純である。この確認は今回の範囲外。`web_fetch` と `web_search` はホスト側のネットワークを使うのでサンドボックスの対象外で、これが公開ボットの外部通信の経路になる。

## 範囲と既知の制限

- 適用先は `tools::configured` が作る `bash` と、タスクの worktree 用 `WorktreeBash` (どちらも同じ設定に従う)。
- 設定キー `sandbox` を ioti アプリの設定画面 (src-tauri の KEYS) から編集できるようにするには、アプリ側のリポジトリでの登録が要る。このリポジトリには src-tauri が無い。
