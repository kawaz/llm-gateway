# OpenAI の Standard 表は各列が Short / Long の 2 段で、cache write は 30m と 12h に分かれる (Codex backend では 12h を頼めない)

- Date: 2026-12-22 (料金表の取得は 2026-12-22 01:43 UTC)
- 対象: llm-gateway v0.76.5 の `crates/llm-gateway/src/preset/pricing.rs` の OpenAI の行。実際の応答は unstable unit、namespace `personal`、経路は Codex backend (ChatGPT subscription)
- 一次資料:
  - 料金表 <https://developers.openai.com/api/docs/pricing> (Standard 表)
  - prompt caching guide <https://developers.openai.com/api/docs/guides/prompt-caching>
- 料金表は `curl` で取った生の HTML から読んだ。表の値は 3 か所に分かれて載っている
  - HTML に描画済みの表: Latest models の先頭 4 行 (gpt-6.3-astra / gpt-6.2-sol / gpt-6.1-terra / gpt-6-luna) の全列
  - `TextTokenPricingTables` (tier `standard`) の props: 全行の Short の値。配列の並びは `[model, input, cached input, 30m write, output]` で、表示の列順 (Input / Output / Cached input / …) と違う
  - JS chunk `pricing-data.BVUpgRIh.js` の `standard`: 全行の Long の値。12h write は表示時に `input x 2.5` で出す (`pricing.C8Ia7DEV.js` の行の組み立て)
  - 描画済みの 4 行は props と JS chunk から組み立てた値と全列一致した

## 判明した事実

### 表の形

- 列見出し: `Model` / `Input` / `Output` / `Cached input` / `30m write` / `12h write`。後ろの 3 列の上に `Prompt caching` の見出しが掛かる
- 速度の切り替え: `Standard` / `Fast` / `Ultrafast` / `Batch/Flex` (`priority` は `fast` の別名)
- 文脈長の切り替え: `Short` (`≤272K input tokens`) / `Long` (`>272K input tokens`)。各セルが Short と Long の 2 つの値を持つ
- 30m write の注記: "The cache-write prices shown use the default 30-minute lifetime. Input tokens are either Input, Cached Input, or Cache Write and writes are not an additive fee."
- 12h write の注記: "12-hour cache writes cost 2.5× the input token price. The cache-write rate replaces the input rate for those tokens."
- Output の注記: "Output prices include visible output tokens and reasoning tokens"

### Short / Long の規則

- 表の上の本文: "For models and service tiers with Long rates, use Short for requests with up to 272,000 input tokens, including cached input. Above 272,000 input tokens, Long rates apply to all input and output tokens in that request."
- しきい値は 272,000。ちょうど 272,000 は Short、超えたら Long
- 数えるのは 1 本の入力トークン。cached input を含む。cache write も入力トークンの一種 (30m write の注記)
- Long になった 1 本は、入力 (cached と write を含む) も output も Long の単価
- 下の 11 行はすべて Long の値を持つ (Long の比は input・cached・write が Short の 2 倍、output が 1.5 倍)

### Standard 表の値 (USD / 100 万トークン、Short / Long)

| model | input | cached input | 30m write | 12h write | output |
|---|---|---|---|---|---|
| gpt-6.3-astra | 8 / 16 | 0.40 / 0.80 | 10 / 20 | 20 / 40 | 40 / 60 |
| gpt-6.2-astra | 8 / 16 | 0.40 / 0.80 | 10 / 20 | 20 / 40 | 40 / 60 |
| gpt-6-astra | 10 / 20 | 1 / 2 | 12.50 / 25 | 25 / 50 | 50 / 75 |
| gpt-6.2-sol | 2 / 4 | 0.10 / 0.20 | 2.50 / 5 | 5 / 10 | 10 / 15 |
| gpt-6.1-sol | 2 / 4 | 0.10 / 0.20 | 2.50 / 5 | 5 / 10 | 10 / 15 |
| gpt-6-sol | 2 / 4 | 0.20 / 0.40 | 2.50 / 5 | 5 / 10 | 10 / 15 |
| gpt-6.1-terra | 1 / 2 | 0.05 / 0.10 | 1.25 / 2.50 | 2.50 / 5 | 5 / 7.50 |
| gpt-6-luna | 0.10 / 0.20 | 0.01 / 0.02 | 0.125 / 0.25 | 0.25 / 0.50 | 0.50 / 0.75 |
| gpt-5.6-sol | 5 / 10 | 0.50 / 1 | 6.25 / 12.50 | 12.50 / 25 | 30 / 45 |
| gpt-5.6-terra | 2 / 4 | 0.20 / 0.40 | 2.50 / 5 | 5 / 10 | 12 / 18 |
| gpt-5.6-luna | 0.20 / 0.40 | 0.02 / 0.04 | 0.25 / 0.50 | 0.50 / 1 | 1.20 / 1.80 |

- Standard 表には、この 11 行のほかに、Latest models に cache write の無い gpt-5.5 / gpt-5.5-pro / gpt-5.4 / gpt-5.4-pro が、All models (展開して見る側) に旧世代の gpt-5.4-mini / gpt-5.4-nano / gpt-5.2 / gpt-5.2-pro / gpt-5.1 / gpt-4.1 / gpt-4.1-mini / gpt-4o / gpt-4o-mini が載る
- Standard 表の flagship の行に導入価格・期限の断りは無い。期限の断りがあるのは Ultrafast (GPT-6.2 Astra と Sol、2027-02-28 まで) と専門向けの構成 (law / healthcare / rosalind) だけ
- 料金表の脚注: 地域処理 (data residency) は 2026-03-05 以降に出たモデルで 10% 加算

### 12h write の usage の欄

- prompt caching guide: 12 時間の寿命は Responses API の `prompt_cache_options.ttl` (`"30m"` が既定、`"12h"`) か、breakpoint ごとの `prompt_cache_breakpoint.ttl` で頼む。write の単価は 30m が input の 1.25 倍、12h が 2.5 倍で、cache read の単価は寿命で変わらない
- 同 guide: usage は `input_tokens_details.cache_write_tokens_details` が `ttl_30m_tokens` と `ttl_12h_tokens` に分ける。"These counts do not overlap and sum to cache_write_tokens. Both fields are returned, including when one is zero."
- Codex backend の実際の応答 (下の 1 本目) も `cache_write_tokens_details` の 2 つの欄を返した (どちらも 0)
- Codex backend に `prompt_cache_options: {"ttl": "12h"}` を付けた 1 本は、gpt-6.1-terra でも gpt-5.6-luna でも 400 で断られた (`"code": "invalid_parameter"`, `"message": "prompt_cache_options is not supported on this model"`)
- gateway は Messages 形で受けた 1 本に `prompt_cache_options` を付けない (`crates/llm-gateway/src/preset/openai/request.rs` に該当の欄が無い)。Responses 形で受けた 1 本は本文を素通しする
- 同じ日の unstable の集計で、Messages 形で Codex backend へ送った gpt-6-sol の 94 本は `input.cache_creation` が 0、`input.cache_read` は 0 でない

## 実用的な示唆

- Long は `Row::over(272_000, ...)` で表せる。しきい値の向き (ちょうどは Short)、数える入力 (OpenAI の `input_tokens` は cached と write を含む総数で、`Pricing::prompt_tokens` はこの行でも総数を返す)、全区分が切り替わること、の 3 つが料金表の規則と合う
- 12h write は、この表を引く経路 (Codex backend) では頼めないので、単価表に区分を足しても課金に効く 1 本が無い。platform API の経路を足すときは、`ttl_12h_tokens` を cache write の内訳として読み、input の 2.5 倍の単価を置くのが料金表と guide に沿う
- 30m write の単価は 12h を含まない 30 分の寿命の値なので、今の表の cache write の単価 (input の 1.25 倍) はそのまま正しい

## 検証の詳細

### 送った 3 本

宛先は `POST /ns-personal/v1/responses` (unstable unit)。本文は 120 行のテキスト (約 2,700 トークン) を developer message に置き、user message に短い問いを 1 つ。`stream: true`、`store: false`、`reasoning.effort: low`。

| # | model | `prompt_cache_options` | 結果 |
|---|---|---|---|
| 1 | gpt-6.1-terra | 無し | 200。usage は下 |
| 2 | gpt-6.1-terra | `{"ttl": "12h"}` | 400 `prompt_cache_options is not supported on this model` |
| 3 | gpt-5.6-luna | `{"ttl": "12h"}` | 400 (同じ文言) |

1 本目の `response.completed` の usage (`attribution` を除く):

```json
{"input_tokens": 2782, "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0, "cache_write_tokens_details": {"ttl_30m_tokens": 0, "ttl_12h_tokens": 0}}, "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 2787}
```

### 未確認の点

- `ttl_12h_tokens` が 0 でない応答は見ていない (Codex backend では 12h を頼めない)。欄の意味は guide の記述による
- Codex backend が cache write を 0 以外で報告する場面は見ていない (上の 1 本目と、集計の gpt-6-sol 94 本はすべて 0)
- 272,000 を超える 1 本の応答は送っていない。しきい値で数える入力に cache write が入ることは、規則の本文 ("including cached input") と 30m write の注記 ("Input tokens are either Input, Cached Input, or Cache Write") の 2 つから読んだ
- Latest models の 5 行目以降 (gpt-6.2-astra 以下 7 行) は描画済みの HTML に無く、props と JS chunk の値で確かめた。描画済みの 4 行で両者の一致は確かめてある
