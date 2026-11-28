---
name: cli-provider-auth-debug
description: "外部 CLI（agy、Gemini CLI など）を子プロセスで動かすプロバイダのログインや認証情報の書き出しが失敗するとき、秘密を出さずに実 CLI の保存先と挙動を突き止めて実認証情報で検証する手順。"
---

# 外部 CLI プロバイダの認証失敗の調べ方

ioti-core の router が agy などの外部 CLI を起動してログインさせ、その CLI が書いたトークンファイルを読む方式のプロバイダで使う。「CLI は成功したのに認証情報が見つからない」「書き出しに失敗」の類いが対象。

## 手順
1. 保持ディレクトリを調べる。先に `find <dir> -ls` で一覧を取り、トークンファイルの有無を見る。JSON は値を出さず、キー名と型と長さだけを表示する（python で shape を出す）。ログは中身を読んでよいが、`ya29.`、`1//`、`code=` を伏せ字にしてから表示する。
2. CLI のログから、トークンの取得時刻と終了状態を読む。成功していてファイルが無いなら、保存先が別の場所（OS のキーチェーンなど）になっている疑いが強い。
3. macOS のキーチェーンを確かめる。`security dump-keychain ~/Library/Keychains/login.keychain-db | grep -B12 -A2 '"svce"<blob>="gemini"'` で `mdat` と `acct` を見る（このコマンドは秘密を出さない）。`mdat` がログのトークン取得時刻と秒まで一致すれば、そこに書かれている。
4. CLI バイナリを調べる。`strings -n 6 <binary> > /tmp/x.txt` で一度だけファイルに書き出し、以降は grep する（200MB 級のバイナリをパイプで毎回 grep すると 120 秒を超える）。環境変数の候補は `[A-Z_]*(FORCE|FILE|TOKEN|KEYRING)[A-Z_]*` で探す。バイナリには変更履歴（`## 1.5.16` のような見出し）が埋め込まれていることがあるので、保存先の変更を探す。
5. omp の実装と比べる。手元の実装は `~/.bun/install/global/node_modules/@oh-my-pi/pi-ai/src/providers/<name>/` と `registry/oauth/<name>.ts` にある。上流の issue と PR は GitHub API で調べる（`api.github.com/search/issues?q=repo:can1357/oh-my-pi+<環境変数名>`）。PR は `merged_at` を見て、本当に取り込まれたか確かめる。
6. 認証以外の挙動（ツール、フック、ACP の通知）を本物の agy で利用枠なしに確かめるときは、`references/agy-fake-backend.md` の偽 Gemini API を使う。
7. 回帰テストでは、偽の CLI に新しい版の動きを真似させる。たとえば「環境変数が無ければファイルを書かずに終了コード 0 で終わる」。修正を一時的に外してテストが落ちることも確かめる。

## 実認証情報での検証
- go-keyring が書いたキーチェーン項目は `/usr/bin/security` を信頼する設定なので、`security find-generic-password -s <svce> -a <acct> -w` でダイアログ無しに読める。値は `go-keyring-base64:` の後ろを base64 でデコードする。
- 取り出した値は `umask 077` の一時ディレクトリにだけ置き、標準出力には出さない。
- 環境変数で場所を渡す一時テスト（例: `IOTI_AGY_LIVE_GRANT`）を書き、`parse_credentials`、refresh、`Router::stream` で短い応答を返させる。検証の前後でキーチェーン項目の `mdat` が変わらないことも確かめる。
- API が 403 や契約不足を返しても、認証情報だけを原因と決めない。同じ認証情報と本文で、公式 CLI や omp が使う `User-Agent` などのヘッダーを一つずつ比較する。Antigravity の利用枠 API では `antigravity/hub/` の User-Agent の有無だけで成功と `SUBSCRIPTION_REQUIRED` が変わることがある。
- 別の認証情報を比較する場合も、値を表示せずメモリ内で読み、同一性、期限、HTTP 状態、応答のキーや件数だけを出す。アクセストークンをコマンド引数に渡さず、必要なら `curl --config -` に標準入力で渡す。
- 終わったら一時テストと一時ファイルを必ず消し、コミットには含めない。ユーザーの認証ストアへの取り込みやキーチェーン項目の削除はしない。必要なら decision として出す。

## 注意
- macOS には `timeout` コマンドが無い。時間制限は python の `subprocess.run(..., timeout=)` で付ける。
- ioti-core のテストはもとから不安定で、毎回違うテストが落ちる。workspace テストで落ちたら、`git stash` して修正前の状態でも落ちるかを比べて判断する。
