---
title: thinking の model の跨ぎの判定が、公開された「どのモデルがどの block を読めるか」の表を使っていない
status: open
category: design
created: 2026-12-22
origin: lab-claude からの指摘 (Claude Code 2.1.354 と Opus 5.6 / Sonnet 5.6 の検証)
---

# thinking の model の跨ぎの判定が、公開された「どのモデルがどの block を読めるか」の表を使っていない

## 概要

DR-0035 決定 1 は、履歴の thinking を読めるのは「生成したのと同じモデル」だけとみなし、モデル名の文字列が違えば跨ぎと判定する。理由は「どのモデルの組が互いの block を読めるかの表は公開されておらず、推測の規則を足さない」だった。

今は公式の [Preserved thinking](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking#which-model-switches-keep-reasoning) に表がある。DR の前提が変わったので、判定を表に合わせるかを決め直す。

## 公開された表 (2026-12-22 取得)

行が生成したモデル、列が送り先。✅ は送り先が block を読める。

| From \ To | Fable 5.2 / Mythos 5.2 | Fable 5.1 / Mythos 5.1 | Opus 5.6 | Opus 5.5 | Sonnet 5.6 | Sonnet 5.5 | Haiku 5.5 |
|---|---|---|---|---|---|---|---|
| Fable 5.2 / Mythos 5.2 | ✅ | — | ✅ | — | — | — | — |
| Fable 5.1 / Mythos 5.1 | ✅ | ✅ | — | — | — | — | — |
| Fable 5 / Mythos 5 | ✅ | ✅ | — | — | — | — | — |
| Opus 5.6 | — | — | ✅ | — | — | — | — |
| Opus 5.5 | ✅ | ✅ | ✅ | ✅ | ✅ | — | — |
| Opus 5 | ✅ | ✅ | ✅ | ✅ | ✅ | — | — |
| Sonnet 5.6 | — | — | ✅ | — | ✅ | — | — |
| Sonnet 5.5 | ✅ | — | ✅ | ✅ | ✅ | ✅ | — |
| Haiku 5.5 | ✅ | — | ✅ | ✅ | ✅ | ✅ | ✅ |

表に行や列の無いモデルは「Earlier models」の節: Opus 4.8・Sonnet 5・Haiku 4.5 とそれ以前の block はどのモデルも読む。逆向き (新しいモデルの block を古いモデルへ) は Opus 5 と Fable 5 / Mythos 5 に個別の規則がある。

## 今の判定で起きていること

- alias `opus` の解決先が `claude-opus-5-5` から `claude-opus-5-6` に替わった。5.5 の thinking を履歴に持つ会話が 5.6 へ送られると、今の判定は跨ぎとし、`on_thinking_crossing = "thinking_as_text"` の namespace (稼働中の personal 等) では以後の全リクエストの thinking を text にする。表では Opus 5.6 は Opus 5.5 の block を読めるので、この変換は推論を署名付きのまま運べる場面で捨てている (prompt cache も 1 度壊れる)
- lab-claude の実測 (`experiments/33-2-1-354/models/README.md` の `cross2` / `refork`): 5.5 → 5.6 で変換された会話を fork すると session id が変わって出所が空になり、元の履歴 (変換前) がそのまま送られる。変換後の prefix に対して生成された thinking block は prefix check に外れ、200 のまま `thinking_dropped` / `prefix_binding_mismatch` で捨てられた (1 account で確認)。5.6 の資料は prefix check の失敗を既定で 400 (「bound to a different conversation」) とするので、account によっては fork や、出所の寿命 (24 時間) が切れた後の再開が 400 になりうる。これは表の有無に関わらず `thinking_as_text` の既知の端 (DR-0035「24 時間より長く黙った session」) が、5.6 で黙った drop から 400 に変わりうるという点

## 決めること

1. model の跨ぎの判定に公開された表を使うか (読める組は跨ぎとしない)
2. 使うなら表の置き場 (コードに既定を持ち設定で差し替える `account_bound_thinking` と同じ形か、コードだけか) と、表に無いモデル名 (date 接尾辞付き、将来のモデル) の扱い (今のまま「違えば跨ぎ」に倒すか)
3. `thinking_as_text` で変換した会話が、出所を失った後 (fork・寿命切れ) に元の履歴で送られて 400 になりうる点への対処の要否

裁定は `docs/QUESTIONS.md` の TC-Q1。

## 一次資料

- 公式: Preserved thinking、[Opus 5.6 の移行ガイド](https://platform.claude.com/docs/en/models/opus-5-6/migration-guide) の「Model switches」「Editing earlier turns returns an error by default」
- lab-claude の `experiments/33-2-1-354/models/README.md` の「5.5 → 5.6 の跨ぎで gateway が thinking を text にした会話を fork する」
- DR-0035 (決定 1 の「同一性の定義」、既知の端)

## 受け入れ条件

- [ ] 判定に表を使うかの裁定があり、DR-0035 に反映されている
- [ ] 使う場合、読める組の跨ぎで変換も印も付かないテストと、読めない組で今の振る舞いが残るテストがある
