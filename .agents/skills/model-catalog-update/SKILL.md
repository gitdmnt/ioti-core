---
name: model-catalog-update
description: router/catalog.json を新しい omp pi-catalog から作り直すときの手順（omp を上げずに新版を入れる方法、消えるモデルと使用中モデルの突き合わせ、手で直した価格や未対応の思考レベルの扱い、壊れるテストの直し方）。
---

# モデルカタログの更新

## いつ使うか
pi-catalog の新版に合わせて `router/catalog.json` を作り直すとき、またはカタログに行（新モデル、新 API）を足すとき。
行はコードに直書きせず、必ず `scripts/dump-catalog.ts` を通す。手で `catalog.json` を書き換えると次の再生成で消える。

## 手順
1. 新版を omp を上げずに入れる（ユーザーの omp を勝手に更新しない）:
   `mkdir -p /tmp/pc && cd /tmp/pc && echo '{"name":"x","private":true}' > package.json && bun add @oh-my-pi/pi-catalog@<版>`
   版の一覧は `npm view @oh-my-pi/pi-catalog versions --json`、変更点は `node_modules/@oh-my-pi/pi-catalog/CHANGELOG.md`。
2. 書き出す前に `cp router/catalog.json /tmp/old.json`。
3. `bun scripts/dump-catalog.ts /tmp/pc/node_modules/@oh-my-pi/pi-catalog`（引数なしは omp が入れた版）。
   bun はハーネスのロック待ちで数分止まることがある。`bash` の timeout を 300 秒ほど取る。
4. 消えた行と増えた行を provider/id で比べる（python で old と new の集合差を取り、provider ごとに数える）。
5. 使用中モデルが残っているかを harness.db（`mode=ro`）で確かめる。見る列は `bots.model` と `bots.model_roles`（JSON）。
   settings 表を丸ごと読まない（webhook などの秘密が出る）。必要なキーだけ読む。
6. `cargo test -p ioti-router` を回し、壊れたテストを直す（下の落とし穴）。
7. fmt、clippy（`-D warnings`）、`cargo test --workspace`。

## 落とし穴
- **手で直した価格**: 過去に `catalog.json` を直接直したコミットがあれば（`git log -- router/catalog.json`）、その差分をスクリプトの `CORRECTIONS` に移す。費用は上流が 0 のときだけ、`long_context` は常に当てる。
- **未知の思考レベル**: 上流が `Effort` にないレベル（例: `persistent`）を足すと読み込みが `unknown variant` で落ちる。スクリプトの `EFFORTS` で落とす。頼まれずに `Effort` を増やさない。
- **新しい API の行**: `APIS`（会話）と `IMAGE_APIS`（`kind: image`）に API を足さないと行は出ない。逆に消した API は外す。
- **特定のモデルだけ足す頼み（例: 新しい Claude）で全体を作り直すと行が消える**: harness.db を読む許可がなく使用中か確かめられないときは、新版で書き出した結果から対象の id の行だけを取り出し、旧 `catalog.json` の同じ並び位置に差し込む（python で provider/id の集合差を取り、新版で直前にある既存行の後ろに入れる）。旧版に無い provider の行（例: `stencil`）は入れない。どちらも上流にある行なので、次に全体を作り直しても消えない。
- macOS には `timeout` コマンドが無い。`bash` ツールの timeout 引数を使う。
- **テストが名指しする行が消える**: `wire/thinking_tests.rs`、`catalog.rs` の価格テストなどが provider/id で行を引く。同じ compat の別の行に差し替える。上流が意図して設定を変えた場合（例: Vertex の thinking binding 無効化）は、上流の pi-ai ソースで確かめてからテストの期待値を上流に合わせる。
- **QUOTA_PROVIDER（antigravity-cli）の行**: 上流の価格が入る。`equivalent_cost` は自分の行を除いて他の行から換算する。
- 上流の 0 件化（例: google-antigravity）は、提供終了か持ち方の変更かを CHANGELOG で確かめてから決める。

## 結果の確かめ方
- 使用中モデルが全部新しい `catalog.json` にある。
- `Catalog::load` が通る（`catalog::tests::bundled_catalog_loads_with_compat`）。
- 報告に、消えた行の数（provider ごと）と、上流に合わせて変えたテストの期待値を書く。
