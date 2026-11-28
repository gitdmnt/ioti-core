---
name: quota-usage-reconcile
description: "サブスクリプション型プロバイダ（agy、Codex、Claude など）の利用枠の減り方が、IOTI に記録された usage から予想した値と合わないときに、記録の正しさ、集計期間、利用枠の実測、外部の既知の倍率を突き合わせて原因を切り分ける手順。"
---

# 利用枠と usage の突き合わせ

## 使うとき
- 「IOTI の統計ではこれだけなのに、利用枠がその数倍減っている」という調査の依頼。
- 読み取りだけで行う。実際にプロバイダへ問い合わせて前後の利用枠を比べる試験は、利用枠や料金を消費するので、許可がなければしない。

## 手順
1. **実 DB を読み取り専用で開く**: `sqlite3 "file:$HOME/Library/Application Support/net.udama.ioti/harness.db?mode=ro"`。写しは作らない（作ったら消す）。
2. **記録をプロバイダ別、stop_reason 別に集計する**:
   `SELECT provider, model, stop_reason, COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(cache_read_tokens), SUM(cache_write_tokens), datetime(MIN(ts)/1000,'unixepoch','localtime'), datetime(MAX(ts)/1000,'unixepoch','localtime') FROM requests WHERE provider=? GROUP BY 1,2,3`
   - 依頼者の数字がどの時点の累計かは、`SUM(...) OVER (ORDER BY id)` の累計で出力が一致する行を探して特定する。
   - 画面の「入力」の定義は my-harness の `src/views/Stats.tsx` で確かめる（`promptTokens` は input + cache_read + cache_write）。
3. **input がキャッシュを含むかを確かめる**: input < cache_read の行があれば、input はキャッシュを含まない。IOTI のキャッシュ率は cache_read / (input + cache_read + cache_write) で計算されている（`core/src/stats.rs`）。
4. **1行が何回分の呼び出しかを確かめる**: ACP 系（antigravity-cli）では、ツール途中の段は usage が 0 で、ターン末の stop 行に全呼び出しの合計が入る。stop 行の値と、それまでの tool_use 行の `sections` の合計（IOTI の推定トークン）を比べる。agy の値は推定のおよそ 1.2 から 1.5 倍になるのが普通。1 を大きく下回る行は、割り込み（steer）で捨てた usage の疑いがある。
5. **出力に思考が入っているかを確かめる**: events 表の assistant の content（thinking、text、tool_call の arguments の文字数）と output_tokens を比べる。output が見えている分より明らかに多ければ、思考トークンを含んでいる。
6. **利用枠の実測を時系列で出す**:
   `SELECT ts, window, used_fraction, resets_at, resets_at-ts FROM quota_snapshots WHERE provider=? ORDER BY ts`
   - 窓の開始時刻は resets_at から窓の長さ（5h、7d）を引いて出す。開始時刻の前後に、記録にない利用（他のタスクによる実 CLI の動作確認など）がないかを、tasks、task_reports、events の tool_call の引数で探す。
7. **仮説ごとに予想を計算する**: 前提の単価と重み（キャッシュの重み、利用枠の金額）は未検証として扱い、`router/catalog.json` の値と出典を分けて書く。全体の比と、キャッシュの効かない要求が多い区間の増え方の比を比べると、「キャッシュが効いていない」説と「一律の倍率」説を区別できる。
8. **外部の既知の問題を探す**: 公式の issue トラッカー（agy は google-antigravity/antigravity-cli）と omp の issue を、`curl -s https://api.github.com/search/issues?q=repo:<owner>/<repo>+<語>` と `/issues/<n>/comments` で探す。コメントの author_association（COLLABORATOR、MEMBER）で公式の回答かどうかを見分ける。

## 落とし穴
- 利用枠の値は単調に増えず、反映も遅れる（agy では要求がない区間で 0.5 ポイント下がったり、週の枠が遅れて追いついたりする）。差分だけで結論を出さず、弱い根拠として書く。
- agy 1.5.17 以降は、`--agent` で .md のエージェントを使うと requestType=custom_agent になり、利用枠を4倍消費する（Google は仕様と回答済み）。omp は `--agent bridge` のまま。IOTI はコミット 1848810 以降、既定エージェントで起動し、組み込みツールをフックで止めている。そのため既定エージェントの指示とツール定義、約1万トークンが要求ごとに足される。比べる期間がこのコミットの前か後かを、`git log router/src/antigravity_cli.rs` で確かめる。倍率がちょうど整数倍なら、まずこの種の要求種別による重みを疑う。
- agy のバックグラウンドの安全監視や、タイトル生成などの内部呼び出しも同じ利用枠から引かれることがあり、ACP の usage には出ない。
- antigravity-cli のカタログの料金は 0 なので、IOTI の金額は $0 と表示される。金額の換算は自分で行い、その単価の出典を書く。

## 確認
- 依頼者の数字が、DB のどの時点の何の合計かを特定できた。
- input とキャッシュの包含関係、1行が何回分か、思考を含むかを、それぞれ根拠の行つきで書いた。
- 各仮説の予想値と実測の比を数字で並べ、推測と根拠を分けた。
- 一時ファイルを消した。
