# agy を利用枠なしで実バイナリのまま試す（偽の Gemini API）

agy の ACP、MCP 連携、フック、組み込みツールの挙動を、Google の利用枠も実認証情報も使わずに本物のバイナリで確かめる手順。模擬 agy（router/src/antigravity_cli_mock.py）では分からない「agy が実際にどう振る舞うか」を見るときに使う。

## 仕組み
- `GEMINI_API_KEY=<偽の値>` と `GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:<port>` を渡す。さらに `<gemini-dir>/antigravity-cli/settings.json` に `{"modelProvider":"gemini"}` を置くと、ACP の `authenticate` なしで API キー方式になる（置かない場合は `authenticate` を `{"methodId":"gemini-api-key"}` で呼ぶ）。
- agy は `POST /v1beta/models/<model>:streamGenerateContent?alt=sse` を呼ぶ。偽サーバーは `data: {"candidates":[{"content":{"role":"model","parts":[...]},"finishReason":"STOP"}],"usageMetadata":{...}}` を SSE で 1 件返せばよい。
- `parts` に `{"functionCall":{"name":"run_command","args":{...}}}` を入れると、モデルがツールを呼んだことにできる。要求の `tools` が空のもの（タイトル生成、安全監視の評価）には文字列を返す。
- 要求の本文をファイルに記録すると、systemInstruction の中身と大きさ、モデルに見えているツールの一覧と schema が分かる。

## 手順
1. `strings -n 6 <agy> > /tmp/agy-strings.txt` を一度だけ作る。`<gemini-dir>/antigravity-cli/builtin/skills/agy-customizations/docs/` には、版に合ったフックや MCP の文書が展開される（初回起動後）。
2. 偽サーバー（python の http.server）と ACP クライアントを 1 本の python に入れ、偽サーバーはデーモンスレッドで動かす。bash ツールで偽サーバーを `&` で裏に回すと、ツールがその終了を待って時間切れになる。
3. IOTI のツールを模すには、クライアント側で TCP を listen し、`--ide-mcp-port <port>` を渡す。agy は `server/discover`、`initialize`、`tools/list`、`tools/call` を送ってくる。
4. IOTI のコードそのものを通すときは、`PI_AGY_PATH` か `Host::start_with` に、上の環境変数と settings.json を足してから本物の agy を exec するラッパー sh を渡す。一時的に `#[ignore]` テストを書き、終わったら消す。
5. 新旧の方式を比べるときは、`git stash push <files>` で旧版に戻して同じラッパーで流す。

## 分かっていること（agy 1.5.18）
- 組み込みツールの引数には `toolSummary` が必須のものと、許されないもの（read_file）がある。偽の functionCall が引数検証で落ちると、フックまで届かない。ACP の `rawOutput` で確かめる。
- PreToolUse フックの matcher は、モデルが見ているツール名（`run_command`、`mcp_ide-tools_<name>`）と照合される。フックのコマンドが失敗すると拒否になる。
- ACP の `tool_call` と `tool_call_update` には agy 独自の `name` 欄があり、拒否されたツールは `in_progress` のあと `failed` になる。
- cloudcode-pa（OAuth）方式は `--cloud_code_endpoint` で偽サーバーに向けられる。ただし agy が本物の userinfo へ問い合わせて 401 になり、認証切れ扱いで止まるので、`requestType`（custom_agent かどうか）は手元では確かめられなかった。

## 注意
- 実認証情報を gemini-dir に置かない。HOME を一時ディレクトリにして、`~/.gemini` が作られていないことを最後に確かめる。
- 終わったら一時ディレクトリ、strings の写し、一時テストを消す。
