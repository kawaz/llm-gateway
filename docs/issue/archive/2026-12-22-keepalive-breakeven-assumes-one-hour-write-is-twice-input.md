---
title: keepalive の分岐時間が 1 時間 write を「input の 2 倍」の固定値で出している
status: resolved
category: design
created: 2026-12-22
origin: 自リポ TODO (Haiku 5.5 の料金の対応中に判明)
close_reason: implemented
---

# keepalive の分岐時間が 1 時間 write を「input の 2 倍」の固定値で出している

## 概要

`KeepaliveHorizon::resolve` (`crates/llm-gateway/src/config.rs`) は、分岐時間を `input × 2.0 ÷ cache read × 55 分` で出す。単価表の 1 時間 write の単価 (`CACHE_WRITE_1H`) を見ておらず、MANUAL の説明 (1 時間 write の単価 ÷ cache read) と `pricing.rs` の「倍率でなく実値で持つ」方針と食い違う。Anthropic の行はどれも 1 時間 write が input の 2 倍なので、今は値が一致している。

## 単価表の実値に替えると変わる振る舞い

1 時間 write の単価を持たない行 (OpenAI の行すべて) は、実値に替えると分岐時間が出せなくなる。今は input の 2 倍を仮定して値を出している。

稼働中の設定は全 namespace で `models = ["*"]`・`main = "keepalive"`・`keepalive_horizon = 0.3` なので、gpt 系のモデルにも比率指定が当たっている。実値に替えると、gpt 系は起動のたびに「比率を時間に直せない」警告が出て、送り直しの上限が既定の 8 時間になる (今は gpt-6-sol で約 5.5 時間)。

OpenAI の料金表は cache write を 30m write と 12h write の 2 列で持つ (2026-12-22 取得)。Anthropic の「1 時間 write」に当たる区分は無い。

## 裁定 (kawaz 2026-12-22)

単価表の実値に替える。gpt 系に keepalive を当てる意図は無く、`models = ["*"]` で巻き込まれていただけなので、稼働中の設定の cache 規則を `models = ["claude-*"]` に絞る。1 時間 write の単価を持たないモデルに比率指定が当たった場合は、起動時と `llm-gateway check` で名指しして既定の長さにする。

## 受け入れ条件

- [x] 裁定があり、DR-0024 に反映されている
- [x] 分岐時間が単価表の 1 時間 write の単価から出ており、1 時間 write が input の 2 倍でない行で値が変わるテストがある
