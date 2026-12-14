# bash ツールのサンドボックス

`bash` ツールの実行先を、ホスト直接 (既定) と rootless podman の使い捨てコンテナから選べる。実装は `core/src/sandbox.rs` と `core/src/tools/shell.rs`。

## 設定

settings の `sandbox` キーに JSON オブジェクトを入れる。全項目が省略可で、未設定ならホスト実行 (従来どおり)。設定は `bash` の呼び出しごとに読むので、再起動は要らない。

```json
{
  "backend": "podman",
  "podman": "podman",
  "image": "localhost/ioti-sandbox:latest",
  "network": "none",
  "allow_cidrs": [],
  "memory": "512m",
  "cpus": "1",
  "pids": 256
}
```

| 項目 | 既定 | 意味 |
| --- | --- | --- |
| backend | host | `host` か `podman` |
| podman | podman | 実行ファイル |
| image | localhost/ioti-sandbox:latest | 使うイメージ |
| network | none | `none` (`--network=none`、完全オフライン)、`public` (外のインターネットのみ)、`unrestricted` (`--network=private`、制限なし)。旧形式の bool も読める (`false`=none、`true`=unrestricted) |
| allow_cidrs | [] | `public` のとき遮断から除外する IP/CIDR の配列 (例 `["10.1.2.3/32"]`) |
| memory | 512m | `--memory` (swap も同値) |
| cpus | 1 | `--cpus` |
| pids | 256 | `--pids-limit` |

イメージは `podman build -t localhost/ioti-sandbox:latest containers/sandbox` で作る (bash、coreutils、git、python3、curl、ripgrep など)。

設定の入れ方 (例): `sqlite3 <data_dir>/<db> "INSERT INTO settings(key,value) VALUES('sandbox','{\"backend\":\"podman\"}') ON CONFLICT(key) DO UPDATE SET value=excluded.value"`。

## network: public

コンテナの netns の中で iptables / ip6tables の OUTPUT ルールを入れる方式。`--cap-add=NET_ADMIN,SETUID,SETGID` と `--user=0:0` (keep-id の userns 内の root) で起動し、入口スクリプト `containers/sandbox/entrypoint.sh` (イメージ内 `/usr/local/bin/ioti-sandbox-entry`) がルールを入れてから、`setpriv` で `/work` の所有者 UID/GID に戻り、bounding/inheritable capability を全て落として `bash -c <command>` を実行する。ルール投入に失敗したらコマンドは実行しない (fail closed)。

遮断 (REJECT) する宛先: `10.0.0.0/8` `172.16.0.0/12` `192.168.0.0/16` `169.254.0.0/16` `127.0.0.0/8` `100.64.0.0/10`、IPv6 は `::1/128` `fc00::/7` `fe80::/10`。コンテナ自身の loopback も遮断対象なので、コンテナ内のローカルサーバーに繋ぎたい場合は `allow_cidrs` に `127.0.0.0/8` を足す。

- DNS: `/etc/resolv.conf` の nameserver が private 帯にある場合 (pasta/slirp のゲートウェイ等) に備え、その nameserver 宛の 53 番 (udp/tcp) だけは許可する。
- `allow_cidrs` は許可ルールとして遮断より前に入る。不正な文字列は無視される (Rust 側と入口スクリプト側の両方で検証)。
- 実行するコマンドは capability を持たないので、ルールを消せない。ただし `no-new-privileges` と capability 全落としが前提で、イメージに setuid バイナリを足さないこと。
- 制限: 名前解決を許す resolver 経由の DNS トンネルは防げない。IPv4/IPv6 以外 (raw ソケット等) は capability が無いので使えない。
- 未検証: この変更は podman の無い環境で書いたため、実機のコンテナ起動 (pasta/slirp4netns での DNS、`--user=0:0` + `--userns=keep-id` の UID 対応) は未確認。

## コンテナの形

`network: none` の場合: `podman run --rm --name ioti-sbox-… --read-only --network=none --memory --memory-swap --cpus --pids-limit --cap-drop=all --security-opt=no-new-privileges --userns=keep-id --tmpfs=/tmp --env=HOME=/tmp --volume=<cwd>:/work:rw --workdir=/work <image> bash -c <command>`

- ルートは読み取り専用。書けるのは `/work` (ツールの作業ディレクトリ) と tmpfs の `/tmp` だけ。
- `--userns=keep-id` でコンテナ内のユーザーはホストの実行ユーザーと同じ UID になり、`/work` に書いたファイルの所有者が揃う。ホストの root にはならない。
- ホストの環境変数 (API キーなど) は渡さない。ホスト実行時の `build_env` の変数もコンテナには入らない。
- 後始末: 実行を抜けるとき (正常終了、タイムアウト、キャンセル、future の破棄) に必ず `podman rm -f -t 0 --ignore <name>` を実行する。podman クライアントだけを kill してもコンテナは生き残ることを実機で確認したため、`--rm` に頼らず名前で消している。

## 脅威モデル

守るもの: ホストの資格情報 (`~/.ssh`、トークン、設定ファイル)、データディレクトリ (DB、他の場の作業ディレクトリ)、ホストのネットワーク。

想定する攻撃者: プロンプトインジェクションや公開ボットの利用者に誘導された、悪意または暴走したコマンド。

防げるもの:
- ホストのファイルの読み出しと改変 (見えるのは作業ディレクトリだけ)。
- ネットワーク経由の持ち出しと内部ネットワークへの到達 (既定)。
- メモリ、CPU、プロセス数の枯渇 (fork bomb を含む)。
- 常駐 (コンテナは実行ごとに消える。作業ディレクトリに置いたファイルは残る)。

防げないもの:
- 作業ディレクトリの中身の破壊と、そこに置かれた秘密の読み出し。作業ディレクトリには資格情報を置かないこと。
- カーネルやランタイムの脆弱性によるコンテナ脱出。rootless と cap-drop で被害は実行ユーザー (ai) の権限に限られる。ai に余計な権限を持たせない。
- `network: unrestricted` の場合の外部通信、`public` の場合の公開インターネットへの通信 (持ち出し自体は可能)。
- ディスク容量 (作業ディレクトリは書き放題)。必要ならホスト側でクォータを掛ける。

## 他のツールについての見解

`read` `write` `edit` `grep` `glob` は今はホストで動くが、`ToolCx::cwd` の外へは出られない作りになっている。そのため、コマンドを実行する `bash` だけをコンテナに入れれば、任意コードの実行という主な脅威は塞がる。これらをコンテナに入れても得るものは少なく、足す不利益が大きい (毎回 podman を起動する遅さ、tool-outputs の spill dir など複数ディレクトリのマウント、パス解決の二重化)。残る穴はシンボリックリンクで、コンテナ内の `bash` が作業ディレクトリに作ったリンクを、ホストの `read` が辿る可能性がある。公開運用でこれを塞ぐには、ファイルツール側で解決後のパスが cwd の内側か確認する (canonicalize) のが筋で、コンテナに移すより単純である。この確認は今回の範囲外。`web_fetch` と `web_search` はホスト側のネットワークを使うのでサンドボックスの対象外で、これが公開ボットの外部通信の経路になる。

## 範囲と既知の制限

- 適用先は `tools::configured` が作る `bash` と、タスクの worktree 用 `WorktreeBash` (どちらも同じ設定に従う)。
- 設定キー `sandbox` を ioti アプリの設定画面 (src-tauri の KEYS) から編集できるようにするには、アプリ側のリポジトリでの登録が要る。このリポジトリには src-tauri が無い。
