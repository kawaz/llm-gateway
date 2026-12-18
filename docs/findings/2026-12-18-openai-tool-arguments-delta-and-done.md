# Codex backend は function_call の引数を delta と確定値の両方で返し、両者は一致する (delta の無い形は未観測)

- Date: 2026-12-18
- 対象: llm-gateway v0.76.0 (unstable unit、namespace `bare`、経路は `codex-kawaz` / `codex-emrd` = Codex backend)。model は gpt-6-sol / gpt-6-astra / gpt-5.6-luna / gpt-5.6-terra
- 一次資料: issue `docs/issue/2026-12-18-openai-translation-drops-tool-arguments-without-delta.md`、lab-claude の `docs/findings/2026-12-18-claude-code-2-1-352.md` の「tool の入力を丸ごと送る gateway (#117301)」の節
- 観測は一時ダンプ (`dump start --ns bare`) で上流の生の SSE を採り、イベントの型・順序・field の有無・本数・長さだけを読んだ。系列は読み終えてから `dump prune` で消した

## 判明した事実

- 採った 9 本の応答の function_call 10 個すべてで、上流は `response.function_call_arguments.delta` を 1 本以上出した。delta の無い応答は 1 本も無かった
- 10 個すべてで、次の 4 つは文字列として一致した
  - delta の連結
  - `response.function_call_arguments.done` の `arguments`
  - `response.output_item.done` の `item.arguments`
  - `response.completed` の `response.output[]` の同じ function_call の `arguments`
- `response.output_item.added` の function_call の item は `arguments` の欄を持ち、値は 10 個とも空文字 (`""`)。added の時点で引数が載る形は見ていない
- 引数の無い tool (`properties: {}`) は、delta 1 本 (`{}`、2 文字) と `arguments: "{}"` の確定値で来た。空文字の delta や空文字の確定値は見ていない
- 1 応答に function_call が 2 つある時 (Responses 形で直接送り `parallel_tool_calls: true`)、上流は item を 1 つずつ順に流した: added (0) → delta (0) → arguments.done (0) → item.done (0) → added (1) → delta (1) → arguments.done (1) → item.done (1)。item をまたいで delta が入り組む形は無かった
- Messages 形で受けた 1 本は、gateway が `parallel_tool_calls: false` を付けて送る (`crates/llm-gateway/src/preset/openai/request.rs`)。2 つの tool を同じ turn で呼ぶよう頼んだ 1 本も、function_call は 1 つだった
- delta の本数は引数の長さに比例した (25 文字で 7 本、661 文字で 243 本)。Responses 形の並列の 2 個は、それぞれ引数の全体を delta 1 本で送った
- delta のイベントの欄は `type` / `item_id` / `output_index` / `sequence_number` / `delta` / `obfuscation` の 6 つ。`arguments.done` は `type` / `item_id` / `output_index` / `sequence_number` / `arguments` の 5 つ
- **delta を出さずに確定値だけを返す場面は未観測**。試した形は下の表の 9 本 (4 model、stream の有無、引数あり / なし、text を挟む、引数の長い 1 本、並列の 2 個)

## 実用的な示唆

- 現行の Codex backend では、delta だけから引数を作る変換でも引数は落ちない。issue の現象は今の上流では起きない
- それでも確定値は毎回届いているので、delta の無い block で確定値を使う直し (issue の対処) は、上流が delta の出し方を変えた時や `base_url` の先が別の実装の時の備えとして、追加の通信なしに成り立つ
- 確定値と delta の連結が一致するので、delta を出した block で確定値を捨てても情報は失わない (二重に出さない方針で欠けない)

## 検証の詳細

### 採った 9 本

| # | 受けた形 | model | client の `stream` | tool と頼み方 | function_call の数 | delta の本数 (引数の長さ) |
|---|---|---|---|---|---|---|
| 1 | Messages | gpt-6-sol | true | Bash 1 個、`tool_choice` で指定 | 1 | 7 (25) |
| 2 | Messages | gpt-6-sol | true | 引数の無い GetTime 1 個、指定 | 1 | 1 (2、`{}`) |
| 3 | Messages | gpt-6-sol | false | 1 と同じ | 1 | 7 (25) |
| 4 | Messages | gpt-6-sol | true | Bash と Read、`tool_choice` なし、先に 1 文話してから 2 つ呼ぶよう頼む | 1 (Bash だけ) | 6 (22) |
| 5 | Responses (素通し) | gpt-6-sol | true | Bash / Read / GetTime、`parallel_tool_calls: true`、`tool_choice: required`、2 つ同時に呼ぶよう頼む | 2 (Bash、Read) | 1 (23) と 1 (17) |
| 6 | Messages | gpt-6-astra | true | 1 と同じ | 1 | 7 (25) |
| 7 | Messages | gpt-5.6-luna | true | 1 と同じ | 1 | 7 (25) |
| 8 | Messages | gpt-5.6-terra | true | 1 と同じ | 1 | 7 (25) |
| 9 | Messages | gpt-6-sol | true | Bash 1 個、指定、60 個の echo を && でつないだ長いコマンドを頼む | 1 | 243 (661) |

- 上流への `stream` は、client の `stream` によらず gateway が常に `true` で送る (3 も上流は SSE)。3 の client への応答は非ストリームの JSON 1 本で、tool_use の `input` は `{"command":"echo lab-ok"}` (変換が delta を写し、egress が集め直した結果)
- どの 1 本も上流の status は 200、経路の試し直しは無かった (`adopted: 1`)

### イベントの順序

1・2・3・6〜9 (function_call だけ):

```
response.created → response.in_progress
→ response.output_item.added (function_call, arguments: "")
→ response.function_call_arguments.delta × N
→ response.function_call_arguments.done
→ response.output_item.done (function_call, arguments: 全体)
→ response.metadata → response.completed
```

4 (text を挟む):

```
response.created → response.in_progress
→ response.output_item.added (reasoning) → response.output_item.done (reasoning)
→ response.output_item.added (message) → response.content_part.added
→ response.output_text.delta × 10 → response.output_text.done → response.content_part.done
→ response.output_item.done (message)
→ response.output_item.added (function_call) → response.function_call_arguments.delta × 6
→ response.function_call_arguments.done → response.output_item.done (function_call)
→ response.metadata → response.completed
```

5 (並列の 2 個): 1 と同じ並びを item ごとに 2 回 (`output_index` 0 → 1)、間に他の item は無い。

### 手順

- `llm-gateway dump start --ns bare --timeout 15m --label owner=<任意> --unit unstable` で系列を始め、`127.0.0.1:11301/ns-bare/v1/messages` (5 だけ `/ns-bare/v1/responses`) へ curl で送った
- namespace の JWT は `~/.config/llm-gateway/claude-token-helper bare <kid> <sub>` で鋳造し、`Authorization: Bearer` で渡す (`x-api-key` では ns 認証を通らない)
- 上流の生の SSE は系列の `<ts>-<seq>.1.response.body`。読み終えてから `llm-gateway dump prune --dump-id <id> --unit unstable` で消した
