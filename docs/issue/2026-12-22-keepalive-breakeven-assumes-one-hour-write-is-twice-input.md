---
title: keepalive の分岐時間が 1 時間 write を「input の 2 倍」の固定値で出している
status: open
category: design
created: 2026-12-22
origin: 自リポ TODO (Haiku 5.5 の料金の対応中に判明)
---

# keepalive の分岐時間が 1 時間 write を「input の 2 倍」の固定値で出している

## 概要

`KeepaliveHorizon::resolve` (`crates/llm-gateway/src/config.rs`) は、分岐時間を `input × 2.0 ÷ cache read × 55 分` で出す。単価表の 1 時間 write の単価 (`CACHE_WRITE_1H`) を見ておらず、MANUAL の説明 (1 時間 write の単価 ÷ cache read) と `pricing.rs` の「倍率でなく実値で持つ」方針と食い違う。Anthropic の行はどれも 1 時間 write が input の 2 倍なので、今は値が一致している。

## 単価表の実値に替えると変わる振る舞い

1 時間 write の単価を持たない行 (OpenAI の行すべて) は、実値に替えると分岐時間が出せなくなる。今は input の 2 倍を仮定して値を出している。

稼働中の設定は全 namespace で `models = ["*"]`・`main = "keepalive"`・`keepalive_horizon = 0.3` なので、gpt 系のモデルにも比率指定が当たっている。実値に替えると、gpt 系は起動のたびに「比率を時間に直せない」警告が出て、送り直しの上限が既定の 8 時間になる (今は gpt-6-sol で約 5.5 時間)。

OpenAI の料金表は cache write を 30m write と 12h write の 2 列で持つ (2026-12-22 取得)。Anthropic の「1 時間 write」に当たる区分は無い。

## 実装の控え

単価表の実値に替える実装 (`KeepaliveHorizon::breakeven` の追加、起動時の警告と `llm-gateway check` の判定を「分岐時間が出せるか」に替える、MANUAL と DR-0024 の更新、テスト 2 本) は、main に載せていない jj の change に置いてある (説明文: `wip(keepalive): 分岐時間を単価表の 1 時間 write から出す`)。

## 決めること

1 時間 write の単価を持たない upstream の分岐時間の扱い。裁定は `docs/QUESTIONS.md` の KH-Q1。

## 受け入れ条件

- [ ] 裁定があり、DR-0024 に反映されている
- [ ] 分岐時間が単価表の 1 時間 write の単価から出ており、1 時間 write が input の 2 倍でない行で値が変わるテストがある
