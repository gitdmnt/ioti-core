---
name: core-tool-rename
description: ioti-core の組み込みツールの名前を変える、ToolGroup にまとめる、まとまりを足すときに、旧名で書かれたツールリスト、MCP の出方、前置きの文言、テストを漏れなく合わせる手順。
---

# 組み込みツールの改名とグループ化

`core/src/tools/mod.rs` の `register_base` で、ツールの名前を変えるとき、または `ToolGroup`（`core/src/tools/group.rs`）にまとめるときに使う。

## 手順

1. **登録**: まとまりは `reg.register_group(name, members, make)` で登録する。`members` にはアクション名と旧ツール名（`<group>_<action>`）を両方入れる。`register` で登録すると、旧名だけのリスト（DB の `tool_lists`、Discord の `CHANNEL_DEFAULT`）でそのツールが消える。
2. **MCP の出方**: `ToolRegistry::from_sources` は、リストが登録済みの名前だけのとき MCP の取得元を呼ばない。この判定は `members` も見る。改名した旧名が登録済みとして扱われないと、旧名を含むリストに `mcp_list` と `mcp_call` が新しく現れる。`core/src/turns.rs` の `the_list_narrows_mcp_tools_by_name` に旧名の確認を足す。
3. **発言者による絞り込み**: `turns.rs` は、発言者のリストで `Tool::restrict` をかけ、`None` なら `Refused` に置き換える。グループの `restrict` は残るアクションが 0 件のとき `None` を返すので、この流れに乗る。
4. **新しい名前を案内する**: モデルが読む文言から旧名を探して直す。`grep -rn 'memory_get\|memory_search' core/src` のように、旧名ごとに調べる。主な置き場所は次の3つ。
   - `core/src/prefix.rs`（チャンネル用の前置き）
   - `core/src/memory.rs`（`INDEX_HEADER` と `more_line`）
   - `core/src/recall.rs`（`HEAD`）

   各ツールの説明文とエラー文は、グループの詳細に `tool`（元の名前）と `action` が並んで出るので、直さなくても対応が読み取れる。
5. **テスト**: 旧名で呼んでいるテストを直す。
   - `core/src/tools/routines.rs` の `call` ヘルパー。
   - `core/src/turns.rs` の `ScriptedLlm::tool_call(.., "<旧名>", ..)` と、`d.name == "<旧名>"` で定義を探している箇所。グループの中の定義は、引数 `{}` で `call` した結果の JSON から取る。
   - `core/src/agent.rs` の `testutil::CHANNEL_TOOLS` は旧名のまま残す。旧名での後方互換を確かめるテストになるため。

## 旧名のない新しいまとまりを足すとき

- `routine` の登録（`ROUTINE` の表、`routines::NAMES` との `zip`、`members(group, &TABLE)`）をそのまま真似る。`members` は `<group>_<action>` も入れておくと、設計書やユーザーの書く個別名でも絞り込める。
- アクション名が他のまとまりと重なる（`create`、`list` など）と、アクション名だけのリストは両方のまとまりに効く。`a_list_of_member_names_narrows_a_group` の `name == ...` の判定に新しいまとまりを足し、重なる名前の結果も確かめる。
- 新しいツールの説明文とエラー文で他のツールを案内するときは `routine (action create)` のようにまとまりとアクションで書く。
- 他のまとまりのツールと共有したい部品（`tools/routines.rs` の `Destinations` など）は、写さずに `pub(super)` にして使う。

## 注意

- `for_turn` で `restrict` を試すのは `register_group` で登録したものだけにする。全ツールを作ると、許可されていない `web_search` の初回生成で外部への確認（`x_search_available`）が走る。
- ツール定義と前置きが変わると、既存の会話のプロンプトキャッシュが一度外れる。報告に書く。
- ツール名の一覧（`ToolRegistry::names`）が変わるので、my-harness app への影響は `core-change-acceptance` で確かめる。

## 確認

`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。旧名だけのリストで絞り込まれることは、`core/src/tools/tests.rs` の `a_list_of_member_names_narrows_a_group` が確かめる。
