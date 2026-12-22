---
title: OpenAI の料金表が公式の表の改定に追従していない
status: resolved
category: bug
created: 2026-12-22
origin: 自リポ TODO (gpt-6.1-terra の単価の確認中に判明)
close_reason: implemented
---

# OpenAI の料金表が公式の表の改定に追従していない

## 概要

`gpt-6.1-terra` の単価を developers.openai.com の料金表 (Standard 表、2026-12-22 取得) で確かめた worker が、`crates/llm-gateway/src/preset/pricing.rs` の OpenAI の行との食い違いを報告した。この issue の起票時点で、統括は公式の表を自分では開いていない (worker の報告が根拠)。

- `gpt-5.6-sol`: 公式は input $5 / cached input $0.50 / write $6.25 / output $30。表に残っているのは導入価格 (期限 2026-11-21) の $4 / $20
- 表に行の無いモデル: `gpt-6.2-sol`、`gpt-6.2-astra`、`gpt-6.3-astra`
- cache write の列が 30m write と 12h write の 2 つに分かれた。`pricing.rs` 冒頭のコメント「OpenAI に TTL 別の値付けは無い」と食い違う
- 各列が Short / Long に分かれている。表は Short の値だけを持つ (応答から判別できないとして Long を採らない既存の判断)

## 調べること

- 公式の表を取り直し、OpenAI の全行を突き合わせる
- 12h write が usage のどの欄で届くか (届くなら区分を足せるか)
- Long の単価を、prompt の長さで切り替える仕組み (`Pricing::long_context`) で表せるか。公式の規則が「1 本の入力トークン数で全区分が切り替わる」かを確かめる

## 受け入れ条件

- [x] OpenAI の行が公式の表 (取得日つき) と一致し、gap として報告されるモデルが無い
- [x] 12h write と Long の扱い (足す / 足さない) が理由つきで決まっている

## 結果

実測と出典は `docs/findings/2026-12-22-openai-standard-price-table-short-long-and-12h-write.md`。

- `gpt-5.6-sol` を公式の値 (input $5、cached input $0.50、write $6.25、output $30) に直した
- `gpt-6.3-astra`・`gpt-6.2-astra`・`gpt-6.2-sol` の行を足した
- Long の単価を OpenAI の全行に足した。規則は「1 本の入力 (cached input を含む) が 272,000 トークンを超えると、その 1 本の全区分が Long の単価」で、`Pricing::long_context` の意味と一致する
- 12h write は足していない。この表を引く Codex backend の経路では 12 時間の寿命を頼めない (`prompt_cache_options` が 400、2026-12-22 実測)。platform API の preset を足すときに、cache write の内訳として input の 2.5 倍で足す
- 未確認: 272,000 を超える 1 本と、`ttl_12h_tokens` が 0 でない応答は実際には見ていない
