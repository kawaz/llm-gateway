---
title: 料金表の残りの抜け (Opus 4.5、gpt-6.1-terra) と、stats のモデル行の usd の丸め
status: resolved
category: bug
created: 2026-12-22
origin: 自リポ TODO (Haiku 5.5 の料金の対応中に判明)
close_reason: implemented
---

# 料金表の残りの抜け (Opus 4.5、gpt-6.1-terra) と、stats のモデル行の usd の丸め

## 概要

v0.76.4 の起動ログと、Haiku 5.5 の料金の実装時の報告で分かった残り。どれも額の表示・見積もりの正しさの話で、転送には影響しない。

## 1. 料金表に行が無いモデル

起動ログ (v0.76.4、unstable):

```
the price table does not describe this model gap=claude-opus-4-5-20251101: no row in the price table
the price table does not describe this model gap=gpt-6.1-terra: no row in the price table
```

- `claude-opus-4-5`: 公式の [Pricing](https://platform.claude.com/docs/en/about-claude/pricing) の表 (2026-12-22 取得) は input $5、5m write $6.25、1h write $10、cache read $0.50、output $25
- `gpt-6.1-terra`: 単価は未確認。`docs/research/2026-09-30-gpt-6-1.md` に gpt-6.1 の調査がある。OpenAI の公式の料金表で確かめてから足す。料金表に載っていなければ足さず、その旨を記録する

## 2. stats のモデル行の `usd` が丸められていない

`stats::price` のモデル行の `usd` は、素性ごとの額 (丸め済み) の和を丸めずに出している。素性の額が 0.1 と 0.2 なら JSON に 0.30000000000000004 が出うる (コードを読んだ報告で、実際の出力では未確認)。

## 受け入れ条件

- [x] `claude-opus-4-5` (日付付きの形を含む) が gap として報告されず、単価が公式の表と一致するテストがある
- [x] `gpt-6.1-terra` は、公式の単価を確かめて行を足したか、確かめられなかった理由が記録されている
- [x] モデル行の `usd` が素性の額と同じ桁で丸められているテストがある

## 結果

- `claude-opus-4-5` と `claude-opus-4-5-*` の行を公式の表の単価で足した
- `gpt-6.1-terra` と `gpt-6.1-terra-*` の行を足した。出典は developers.openai.com の料金表の Standard 表 (2026-12-22 取得、Short の値): input $1.00、output $5.00、cached input $0.05、30m write $1.25
- モデル行の `usd` を素性の額と同じ桁で丸め、日の合計は丸めた行の額を足してから丸める
- keepalive の分岐時間の件は `2026-12-22-keepalive-breakeven-assumes-one-hour-write-is-twice-input.md` に分けた
