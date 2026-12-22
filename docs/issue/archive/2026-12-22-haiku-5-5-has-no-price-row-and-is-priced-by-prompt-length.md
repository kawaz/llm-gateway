---
title: Haiku 5.5 の料金表の行が無く、単価が prompt の長さで変わる
status: resolved
category: bug
created: 2026-12-22
origin: 自リポ TODO (Opus 5.6 / Sonnet 5.6 の料金表の修正中に判明)
close_reason: implemented
---

# Haiku 5.5 の料金表の行が無く、単価が prompt の長さで変わる

## 概要

`crates/llm-gateway/src/preset/pricing.rs` に `claude-haiku-5-5` の行が無い。起動時のログに `the price table does not describe this model gap=claude-haiku-5-5: no row in the price table` が出ており、Haiku 5.5 の利用はコストが計上されない。

行を 1 つ足すだけでは済まない。公式の [Pricing](https://platform.claude.com/docs/en/about-claude/pricing) (2026-12-22 取得) では、Haiku 5.5 は prompt の長さで単価が変わる。

| 区分 | input | 5m write | 1h write | cache read | output |
|---|---|---|---|---|---|
| prompt が 100,000 トークンまで | $0.10 | $0.125 | $0.20 | $0.01 | $0.50 |
| prompt が 100,000 トークン超 | $0.50 | $0.625 | $1 | $0.05 | $2.50 |

「Long context pricing」の節:

> Claude Haiku 5.5 is priced by prompt length: a request whose prompt is over 100,000 tokens pays higher prices. A request's prompt length counts all of its input tokens, including cache reads and cache writes. Each request is priced on its own: a request over the threshold pays the higher prices even when part of its prompt is a cache hit, and earlier requests keep the prices they were billed at.

今の `Row` は patterns と区分ごとの単価 1 組だけを持ち、request ごとの prompt の長さで単価を切り替える形を表せない。

## 決めること

- 単価表の行に「prompt の長さがしきい値を超えたら使う単価」を持たせる形 (prompt の長さ = input + cache read + cache write の合計を、request ごとに判定)
- 単価を当てる箇所が request 単位の usage を見ているか (日次の合計に単価を掛けている箇所があれば、そこでは切り替えを判定できない)

## 受け入れ条件

- [ ] `claude-haiku-5-5` が gap として報告されない
- [ ] prompt が 100,000 トークン以下の request と超の request で、公式の表どおりの単価が当たるテストがある (境界のちょうど 100,000 を含む)
