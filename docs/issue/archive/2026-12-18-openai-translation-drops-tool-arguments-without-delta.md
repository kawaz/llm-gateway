---
title: OpenAI 変換が delta の無い tool call の arguments を落とす
status: resolved
category: bug
created: 2026-12-18
origin: lab-claude からの指摘 (Claude Code 2.1.352 の検証)
close_reason: implemented
---

# OpenAI 変換が delta の無い tool call の arguments を落とす

## 概要

`crates/llm-gateway/src/preset/openai/response.rs` の `Translator::convert` は、tool call の引数を `response.function_call_arguments.delta` からだけ作る。`response.function_call_arguments.done` の `arguments` と、`response.output_item.done` の `item.arguments` (どちらも Responses API が確定値として載せる field) は読まない。

上流が delta を出さずに確定値だけを返すと、クライアントには `content_block_start` (`input: {}`) と `content_block_stop` だけが届く。Claude Code は 2.1.351 / 2.1.352 のどちらでも tool の入力を `{}` として実行し、「InputValidationError: ... The required parameter `command` is missing」で失敗する (lab-claude が代役 API の `nodelta` の形で再現済み)。

## 裏取り (2026-12-18、この issue の起票時)

- コード: `convert` の `match kind` に `response.function_call_arguments.done` の腕は無く、`response.output_item.done` は `close_block` だけを呼ぶ。指摘どおり
- 上流の既定は Codex backend (`https://chatgpt.com/backend-api/codex/responses`)。`base_url` は設定で差し替えられる
- 現行の Codex backend (`gpt-6-sol`) は delta を出す (lab-claude の relay の記録で start `{}` + delta 35 本)。delta なしで確定値だけが来る場面は**未観測**

## 判断

対処する。変換層の責務は上流の応答を欠けなく Messages の形へ写すことで、確定値の field を捨てて部分 (delta) だけに頼ると、上流が delta の出し方を変えた時や `base_url` の先が別の実装の時に、引数が黙って消える。消えても gateway はエラーにせず、クライアント側で tool の失敗として現れるので気づきにくい。

## 直し方

tool の block ごとに「`input_json_delta` を 1 本でも出したか」を持つ。出していないまま確定値 (`function_call_arguments.done` の `arguments`、無ければ `output_item.done` の `item.arguments`) が非空で届いたら、それを `input_json_delta` 1 本で出してから block を閉じる。delta を出した block では確定値を使わない (二重に出さない)。

## 一次資料

- lab-claude の `docs/findings/2026-12-18-claude-code-2-1-352.md` の「tool の入力を丸ごと送る gateway (#117301)」の節
- lab-claude の `experiments/31-2-1-352/gateway/` (`README.md`、`toolinput.sh`、`fakeapi.py` の `LAB_TOOL_INPUT`)

## 受け入れ条件

- [x] 現行の Codex backend の生の SSE を一時ダンプで採り、`function_call_arguments.done` と `output_item.done` に `arguments` が載る形 (delta の連結と一致するか、引数の無い tool でどう来るか、1 応答に tool call が複数ある時の順序) を findings に記録した
- [x] delta なし + `function_call_arguments.done` だけ、delta なし + `output_item.done` の item だけ、delta あり + 確定値あり (二重に出ない) の 3 つの形のテストがある
- [x] クライアントが `stream: false` の時 (`CollectMessagesSse`) も同じ結果になることを確かめた

## 結果

`crates/llm-gateway/src/preset/openai/response.rs` の `Translator` で、tool の block ごとに「非空の delta を出したか」と「最後に届いた引数の全体」を持ち、delta を出していない block は閉じる直前 (`close_block`) に引数の全体を `input_json_delta` 1 本で出すようにした。実測は `docs/findings/2026-12-18-openai-tool-arguments-delta-and-done.md`。

- **実測**: 現行の Codex backend は 9 本の応答の function_call 10 個すべてで delta を出し、delta の連結・`arguments.done`・item.done の `arguments`・`response.completed` の output は一致した。added の item の `arguments` は空文字。1 応答に複数の function_call がある時は item を 1 つずつ順に流す。delta の無い形は未観測
- **直し方の方針から変えた点**
  - 引数の全体は `arguments.done` を優先するのでなく、added の item・`arguments.done`・item.done の順に後から届いた非空の値で上書きする。どれも同じ item の状態で、後のものほど新しい。実測では 3 つが一致し、added は空文字なので、ふだんは差が出ない。added の item に引数が載り、その後に何も来ない形も同じ規則で拾う
  - 「delta を出したか」は非空の delta だけを数える。空文字の delta だけでは入力が作れず (非ストリームの集約は空文字を JSON として読めずに失敗する)、数えると確定値を捨てて入力が `{}` のまま残る
  - 確定値を出すのは `output_item.done` の時だけでなく、block を閉じる全ての経路 (次の item、`response.completed`) にした。item.done が来ないまま閉じても落とさない
  - `arguments.done` が tool の item より前に届いたら、delta と同じく上流の応答の誤りとして止める
- **テスト**: 3 つの形 (`sends_the_arguments_done_value_when_no_delta_came` / `sends_the_done_items_arguments_when_no_delta_came` / `does_not_repeat_the_arguments_after_deltas`)、空の delta、空の確定値、`response.completed` で閉じる、added の item だけ、2 個の function_call、順序の誤り、`stream: false` の集約で 3 つの形が同じ `input` になること (`collected_message_has_the_arguments_in_every_shape`)
- **非ストリームの集約**: `crates/llm-gateway/src/egress.rs` の `stop_block` は、tool の block に空文字の `input_json_delta` だけが届くと空文字を JSON として読んで応答全体を失敗にしていた。空なら start の `input` をそのまま使うようにした (`keeps_the_start_input_when_only_empty_tool_deltas_came`)
