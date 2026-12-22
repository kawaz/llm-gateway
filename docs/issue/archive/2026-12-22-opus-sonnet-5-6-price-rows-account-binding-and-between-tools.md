---
title: Opus 5.6 / Sonnet 5.6 の料金表の行と account 束縛の既定、between_tools への display の注入
status: resolved
category: bug
created: 2026-12-22
origin: lab-claude からの指摘 (Claude Code 2.1.354 と Opus 5.6 / Sonnet 5.6 の検証)
close_reason: implemented
---

# Opus 5.6 / Sonnet 5.6 の料金表の行と account 束縛の既定、between_tools への display の注入

## 概要

Claude Opus 5.6 / Sonnet 5.6 (2026-12-21 公開) を gateway 経由で検証した lab-claude から届いた指摘のうち、公式の資料で裏が取れて、既定の方針の中で直せる 4 点。gateway 経由の 5.6 の会話そのもの (tool を使う複数 turn、Opus 7 本・Sonnet 8 本) は全部 200 で通っている。

## 裏取り (2026-12-22)

### 1. 料金表に 5.6 の行が無い

`crates/llm-gateway/src/preset/pricing.rs` に `claude-opus-5-6` / `claude-sonnet-5-6` の行が無く、それぞれ `claude-opus-5-*` (input $5、output $25、cache read $0.50)・`claude-sonnet-5-*` (cache read $0.20) の glob に当たる。公式の [Pricing](https://platform.claude.com/docs/en/about-claude/pricing) の表:

| モデル | input | 5m write | 1h write | cache read | output |
|---|---|---|---|---|---|
| Claude Opus 5.6 | $4 | $5 | $8 | $0.20 | $20 |
| Claude Sonnet 5.6 | $2 | $2.50 | $4 | $0.10 | $10 |

脚注: 「Cache hits and refreshes on Claude Opus 5.6, Claude Opus 5.5, Claude Sonnet 5.6, and Claude Sonnet 5.5 are priced at 0.05x the base input price.」

### 2. Sonnet 5.5 の cache read が $0.20 になっている

同じ表で Claude Sonnet 5.5 の cache read は $0.10 (0.05 倍)。`pricing.rs` の `claude-sonnet-5-5` の行は `(CACHE_READ, 0.2)` で、行のコメント「Sonnet 5.5 は 5 と同額」も cache read については当たらない。Sonnet 5 は $0.20 で今の行のとおり。

### 3. `account_bound_thinking` の既定が Sonnet 5.5 だけ

`crates/llm-gateway/src/config.rs` の `default_account_bound_thinking()` は `["claude-sonnet-5-5"]`。公式の [Preserved thinking](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking#account-bound-thinking) の「Accounts and cloud platforms」:

> Thinking blocks from the following models work only in the account that produced them or a linked one:
>
> - Claude Fable 5.2
> - Claude Mythos 5.2
> - Claude Opus 5.6
> - Claude Sonnet 5.6
> - Claude Sonnet 5.5
> - Claude Haiku 5.5
>
> In any other account, the API drops those blocks with no error.

DR-0035 決定 1 は「他モデルに account 束縛が広がったら 1 行足す」としている。稼働中の 2 台の設定は `account_bound_thinking` を書いておらず、既定がそのまま効く。別 account へ移った時に実際に落ちることは、Sonnet 5.5 以外では実機で確かめていない。

### 4. `apply_thinking_display` が `between_tools` にも `display` を足す

`crates/llm-gateway-server/src/lib.rs` の `apply_thinking_display` は、`thinking.type` が `disabled` の時だけ外し、それ以外の `thinking` オブジェクトには `display` を入れる。Claude Sonnet 5.5 の `{"type": "between_tools"}` は他の欄を受け付けない (公式: `display`・`budget_tokens`・`block_binding` を並べると 400)。`thinking_display` を書いた namespace (稼働中の personal 等は `summarized`) を通る `between_tools` の 1 本は 400 になる見込み。実機では未確認。

## 直すこと

- 料金表に `claude-opus-5-6` と `claude-sonnet-5-6` の行を、5 系の glob より前に足す
- `claude-sonnet-5-5` の cache read を 0.1 にし、行のコメントを今の料金に合わせる
- `account_bound_thinking` の既定を公式の一覧 (Fable 5.2 / Mythos 5.2 / Opus 5.6 / Sonnet 5.6 / Sonnet 5.5 / Haiku 5.5) に合わせ、DR-0035 と MANUAL の既定の記述も合わせる
- `apply_thinking_display` は `thinking.type` が `between_tools` の時に `display` を足さない

## 一次資料

- lab-claude の `experiments/33-2-1-354/models/README.md` (再現の script と表)、`docs/findings/2026-12-22-claude-code-2-1-354.md`
- 公式: Pricing、Preserved thinking、[Opus 5.6 の移行ガイド](https://platform.claude.com/docs/en/models/opus-5-6/migration-guide)、[Sonnet 5.6 の移行ガイド](https://platform.claude.com/docs/en/models/sonnet-5-6/migration-guide)

## 関連

- model の跨ぎの判定を公開された表に合わせるかは別 issue (`2026-12-22-thinking-crossing-ignores-published-model-switch-table.md`)

## 受け入れ条件

- [x] `claude-opus-5-6` / `claude-sonnet-5-6` / `claude-sonnet-5-5` の単価が公式の表と一致し、5.6 が gap として報告されないテストがある
- [x] `account_bound_thinking` の既定が公式の一覧と一致し、DR-0035 と MANUAL (ja / en) の記述が揃っている
- [x] `between_tools` の 1 本に `display` が足されないテストがあり、Sonnet 5.5 への実際の 1 本で `between_tools` + `thinking_display` の namespace が 400 にならないことを確かめた (確かめられなければ未検証と明記)

## 実機確認 (2026-12-22)

Claude Code 形の system・header を付けた `{"model":"claude-sonnet-5-5","thinking":{"type":"between_tools"}}` の 1 本を、`thinking_display = "summarized"` の namespace に送った。

| 送り先 | 結果 |
|---|---|
| 稼働中の unstable (v0.76.2) の `ns-personal` | 400 `thinking.between_tools.display: Extra inputs are not permitted` |
| 手元でビルドした版を一時の設定で別ポートに立てた `ns-personal` (`thinking_display = "summarized"`、経路は claude-kawazzz) | 200、`end_turn` |
| 同上に `{"type":"adaptive"}` を送った対照 | 200、`end_turn` |
