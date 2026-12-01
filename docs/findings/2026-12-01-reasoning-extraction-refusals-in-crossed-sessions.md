# `reasoning_extraction` の停止は、複数モデルの thinking を持つ (thinking の text 化を受ける) session に偏っている

- Date: 2026-12-01
- 対象: llm-gateway v0.76.0 (unstable unit、2026-11-27 起動)、Claude Code 2.1.332 の main の会話 (session 59915da1、Opus 5.5)
- 一次資料: DR-0035 (§3 §4 §5 と「既知の端」)、前回の findings `2026-11-10-fable-5-2-preserved-thinking-vs-gateway-rewrites.md` の「裁定 (kawaz 2026-11-10)」
- 調査は読み取りのみ (gateway のログ・設定・`~/.local/state/llm-gateway/stats/thinking-sources/sources.json`・コード、Claude Code の transcript)。upstream への新しいリクエストと dump は使っていない

## 判明した事実

- 2026-12-01 02:09 UTC に main の会話が `model_refusal_no_fallback` (`apiRefusalCategory: reasoning_extraction`) で止まった。gateway が断ったのでも経路を替えたのでもなく、**上流が 200 で返したストリームの末尾が `stop_reason: refusal`** だった (入力を受けた時点の拒否ではなく、出力の途中で止められた)。fail over は起きていない
- この session は、2026-11-29 05:39 UTC 以降、履歴に thinking を持つ全リクエストで、履歴の thinking が text に置き換えられて送られていた見込み。ただし**変換された本文そのものは観測していない** (その時間は dump を取っていなかった)
- この session では、モデルが推論を thinking block でなく text block に書いた疑いの応答が 2026-11-29 13:36 UTC 以降の 2 日間で 15 本あった。今回の 1 本目は、その形 (`thinking_tokens: 0`、text に推論 6,276 文字) の応答だった
- 2026-10-01 以降の main の transcript 321 本で、`reasoning_extraction` の停止 16 本のうち 15 本が、**複数モデルの thinking を持つ session** のものだった。推論を text に書いた疑いの応答も同じ側に偏る (複数モデルの session の 51% 対 1 種の session の 5.6%)
- `reasoning_extraction` の停止は新しい現象ではない。2026-10-01 以降、6 session で断続的に起きている。gateway の thinking の変換・判定の最後の変更は 2026-10-06 で、それ以降 v0.76.0 までに変えた commit は無い
- 確かめられていないこと
  - (a) 変換された本文の実物 (dump で `request_rewrites.thinking_as_text` を見れば分かる)
  - (b) 履歴の text 化が、モデルが推論を text に書く原因であること (偏りは見えたが、変換しない対照を取っていない)
  - (c) 分類器が何を見て止めたか (推論を text に書いた応答の大半は通っている)。Claude Code の版 (2.1.332) や上流の分類器が変わったかも調べていない (分類器は外から観測できない)
- DR-0035 §5 の実測は「変換した 1 本が入力として断られないこと」を確かめたもので、変換を続けた会話の出力がどうなるかは測っていない。2026-11-10 の裁定 (自動で新しい版に切り替わった時の変換は軽微な影響として受け入れる) は、この副作用を材料に含んでいない

## 実用的な示唆

- 今回は Claude Code が 1 度だけ自動で送り直し、それも止まって `model_refusal_no_fallback` を出した (画面の案内は「新しい会話を始める」)。止まった会話をそのまま続けられるかは確かめていない
- 対処は決まっていない。直し方の候補は末尾に並べるだけで、どれも採っていない (DR・issue は起こしていない)
- 次に確かめるなら (a)(b)。(a) は一時ダンプで足りる。(b) は同じ跨ぎを `drop_thinking` の namespace で回して、推論が text に出るかを比べる

## 検証の詳細

### 今回の 2 本 (gateway 側)

`unstable.log` の該当行 (時刻は UTC)。

| gateway の通し番号 | 受信 | 上流の応答ヘッダ | 転送終了 | 本文 (bytes) | 応答 (bytes) | 結果 |
|---|---|---|---|---|---|---|
| req=14777 | 02:08:30.606 | 02:08:39.911 (status=200) | 02:08:54.758 (14.8 秒、`max_gap_ms=68`) | 2,588,015 | 59,206 | transcript 上は `stop_reason: refusal` (`reasoning_extraction`) |
| req=14778 | 02:08:54.900 | 02:08:57.841 (status=200) | 02:09:01.583 (3.7 秒) | 2,594,727 | 12,186 | 同上。Claude Code はここで諦めて `model_refusal_no_fallback` を出した |

- 両方とも model=claude-opus-5-5、経路は同じ 1 本 (account A)。どちらも 200 でストリームが流れ、末尾で `stop_reason: refusal` になった
- gateway のログ (INFO) に残るのは「本文を受けた / 上流のヘッダを受けた / 最初の chunk を送った / 転送を終えた」の 4 行だけで、本文に当てた書き換え (`thinking_as_text` 等) は残らない。書き換えは events (流すだけで保存しない) と一時ダンプにしか出ない
- `sources.json` で、この session の main の連なりは出所を 3 つ持っていた

  | 出所 (account, model) | 決まった時刻 (UTC) |
  |---|---|
  | account A, claude-sonnet-5-5 | 2026-11-29 05:37 |
  | account A, claude-opus-5-5 | 2026-11-29 05:39 |
  | account B, claude-opus-5-5 | 2026-11-29 14:08 |

  3 つとも `seen` は 2026-12-01 02:04:46 UTC (5 分おきの書き込みなので 02:08 台はまだ書かれていない)
- stable / unstable の設定は全 namespace が `on_thinking_crossing = "thinking_as_text"`、`thinking_display = "summarized"`
- 出所が 3 つあり、Sonnet の出所があるので、Opus へ送る 1 本は model の跨ぎになる (DR-0035 §1、`crates/llm-gateway/src/thinking_sources.rs:144` の `crossed`)。跨ぎなら `crates/llm-gateway/src/router.rs:486` の `crossing` が `ThinkingAsText` を返し、`crates/llm-gateway/src/gateway.rs:1578` で `thinking::as_text` が当たる。DR-0035 §3 により対象は履歴に thinking を持つ 1 本。これらから、この session は 2026-11-29 05:39 UTC 以降、履歴に thinking を持つ全リクエストで text への置き換えを受けていた見込み (本文の実物は未観測)

### transcript に残っていた 2 本の応答

| 項目 | 1 本目 (req=14777) | 2 本目 (req=14778) |
|---|---|---|
| 出したもの | text block 1 個 (6,276 文字)、`thinking_tokens: 0` | thinking block 1 個 (要約 643 文字、`thinking_tokens: 264`) |
| 結果 | `refusal` (`reasoning_extraction`)。`output_tokens` は 2,029 | thinking を出したところで同じ refusal |
| `cache_read_input_tokens` | 654,473 | 655,977 |

- 1 本目の text は英語の推論そのもの (ユーザの質問を三人称で受けて、案を比べ、次にやる手順を自分に言い聞かせる文) で、ユーザ向けの回答ではない (この会話は日本語)
- Claude Code は 1 本目の後に「Your response above was stopped by a safety classifier ... Do not produce that content again, even reworded.」という user メッセージを足して送り直した (2 本目の本文が 6.7KB 大きいのはこのため)
- prompt cache は効いていた

### この session で、推論を text block に書いた応答

条件: text block が 300 文字以上、ASCII が 90% 以上 (日本語の会話なので、英語の長文 text は推論が text に出た疑い)。この条件で 15 本。最初は 2026-11-29 13:36 UTC (6,765 文字)。stop_reason は 12 本が `tool_use`、2 本が `end_turn`、1 本 (今回) が `refusal`。書き出しは「I'm working out how ...」「The user is asking ...」「I'm settling ...」のような、要約された thinking と同じ文体。

6 時間ごとの集計 (この session の Opus 5.5)。

| 時間帯 (UTC) | リクエスト | thinking block あり | thinking 無しで text が 1,500 文字以上 |
|---|---|---|---|
| 11-29 00h | 14 | 8 | 0 |
| 11-29 06h | 10 | 5 | 0 |
| 11-29 12h | 220 | 79 | 4 |
| 11-29 18h | 171 | 45 | 2 |
| 11-30 06h | 59 | 16 | 3 |
| 12-01 00h | 24 | 6 | 1 |

11-29 00h には別に Sonnet 5.5 が 15 本あり、うち 11 本が thinking block あり。

### 2026-10-01 以降の全 transcript での集計

- 対象: 2026-10-01 以降に更新された main の transcript 342 本 (個人面と業務面の 2 つの設定ディレクトリ)、うち claude 系の応答を持つ 321 本。sidechain (subagent) の行は除いた
- 集計の方法: session ごとに 1 行にした TSV (sid 先頭 8 桁 / 最初の日 / 最後の日 / リクエスト数 / 応答を出したモデル / thinking block を出したモデル / `reasoning_extraction` で止まった応答の数 / 推論を text に書いた疑いの text block の数) を作り、それを数えた
- 「thinking block を出したモデルの種類数」を跨ぎの近似に使った (2 種以上なら DR-0035 §1 の model の跨ぎが起きている見込み。1 種でも跨ぎ扱いになる場合があり、下の「1 種の session にも出ている推論 text」に書く)
- 「推論を text に書いた疑い」は、300 文字以上・ASCII 90% 以上・書き出しが `I'm ` / `I've ` / `The user ` / `I need ` / `Let me ` の text block

| thinking block を出したモデル | session | `reasoning_extraction` の停止があった session | 推論 text の疑いがあった session | 停止した応答の数 | 推論 text の数 | 総リクエスト |
|---|---|---|---|---|---|---|
| 2 種以上 | 39 | 5 (13%) | 20 (51%) | 15 | 176 | 13,217 |
| 1 種 | 270 | 1 (0.4%) | 15 (5.6%) | 1 | 107 | 45,364 |
| 0 種 | 12 | 0 | 0 | 0 | 0 | 33 |

- `reasoning_extraction` で止まった応答 16 本のうち 15 本が、複数モデルの thinking を持つ session のもの。残る 1 本は Sonnet 5.5 単独の session (cee8847e)

停止があった 6 session。

| session | 期間 | thinking を出したモデル | 停止した応答 |
|---|---|---|---|
| c090c467 | 2026-09-29〜10-01 | Fable 5.1 + Opus 5.5 | 2 |
| cee8847e | 2026-10-01〜10-02 | Sonnet 5.5 | 1 |
| 5a3754c0 | 2026-10-05〜10-27 | Fable 5.1 + Opus 5.5 | 1 |
| 1989c09d | 2026-11-05〜11-10 | Fable 5.1 + 5.2 | 6 |
| 3fb9c00b | 2026-11-11〜11-14 | Fable 5.2 + Opus 5.5 | 4 |
| 59915da1 | 2026-11-29〜12-01 | Sonnet 5.5 + Opus 5.5 | 2 |

- 止まった時点で出していたもの: thinking block を出した直後が大半。text に推論を書いていて止まったのは 59915da1 の 1 本目と 5a3754c0 の 1 本 (1,135 文字、`thinking_tokens: 0`)
- 8 月にも `reasoning_extraction` の停止が 2 session にある (Fable 5、Claude Code 2.1.237 / 2.1.238)。`thinking_as_text` の実装 (2026-09-30) より前で、この変換は関わっていない。この集計の対象外

### 1 種の session にも出ている推論 text

推論 text の疑いは 1 種の session にも 15 session・107 本ある。うち 4 本以上の session。

| session | 期間 | モデル | 推論 text の本数 |
|---|---|---|---|
| 02c9d7ea | 2026-11-23〜11-24 | Fable 5.2 | 20 |
| a6c95e87 | 2026-10-03〜10-06 | Opus 5.5 | 18 |
| a5d57230 | 2026-11-06〜11-19 | Opus 5.5 | 16 |
| 85b8d257 | 2026-10-02 | Opus 5.5 | 14 |
| 55e35821 | 2026-10-02〜10-05 | Opus 5.5 | 9 |
| 77538d72 | 2026-10-03〜10-05 | Opus 5.5 | 8 |
| f5ad8853 | 2026-10-05〜10-06 | Opus 5.5 | 7 |
| 14603db6 | 2026-10-06〜10-14 | Opus 5.5 | 4 |
| 236429fe | 2026-11-18〜11-19 | Opus 5.5 | 4 |

- この表のうち 2026-10-02〜10-05 に始まった 5 本 (85b8d257・55e35821・77538d72・a6c95e87・f5ad8853) は、DR-0035 §2 が書いている「session 単位で束ねていた間は、別モデルの subagent が main を跨ぎ扱いにした」時期に重なる (連なり単位への改定は 2026-10-06)。そうだったかは未確認
- 2026-10-06 以降に始まった 1 種の session (14603db6・a5d57230・236429fe・02c9d7ea) が跨ぎ扱いだったかは分からない。`sources.json` は 24 時間で忘れるので過去の状態が残っておらず、DR-0035 の既知の端にある「履歴ごと別モデルへ送る脇の呼び出し」は transcript の main のモデルには現れない

### 複数モデルになった経緯 (切り替わった点の分類)

複数モデルの thinking を持つ 39 session の main の応答を順に並べ、モデルが切り替わった点 (51 か所) の直前に transcript へ残っていた印で分けた。印は `SessionStart:resume` の hook の記録と、`/model` コマンドの記録。

| 切り替わった点の直前の印 | 件数 | 内訳 |
|---|---|---|
| 会話の再開 (`SessionStart:resume`) | 20 | |
| `/model` コマンド | 3 | |
| 印なし | 28 | 版の自動切り替え 10 (Fable 5.1 → 5.2 が 9、Opus 5 → 5.5 が 1)<br>それ以外 18 (Fable 5.2 → Opus 5.5 が 5、Sonnet 5.5 → Opus 5.5 が 4、Opus 5.5 → Fable 5.1 が 3、ほか 6) |

- 再開の直後の切り替えが 20 件ある。`--resume` / `--continue` は元の会話のモデルを引き継がず、指定が無ければ設定の既定モデルで起動する (kawaz の説明 2026-12-01。再開する側のスクリプトは、元の会話の最後のモデルと effort を transcript から取って指定する形に直してある)
- 「印なし」は自動の切り替えとは限らない。session 59915da1 の Sonnet 5.5 → Opus 5.5 は、tool のループの途中で外からモデルを変えたもので (起動スクリプトの不具合で意図と違うモデルで起動していた)、transcript に `/model` の記録が残っていない
- 集計はすべて main の transcript の、sidechain でない行だけを数えている (subagent の transcript は読んでいない)
- 版の自動切り替えは gateway の別名の解決で起きる。一時ダンプで実測した (2026-12-01、unstable、Claude Code を `fable[1m]` で起動した main の会話、履歴 130〜134 message の連続 3 本): 受けた本文の `model` は 3 本とも `fable` で、`request_rewrites.model` は `{"received":"fable","sent":"claude-fable-5-2"}`。応答の `message_start` は `claude-fable-5-2` を返しているが、Claude Code は次の 1 本でも `fable` を送る (応答で得た名前に切り替えない)。別名は名前が完全に一致した時だけ書き換え (`crates/llm-gateway/src/router.rs` の `resolve`)、値がパターンならその時点で一番新しい版を指す (`crates/llm-gateway/src/discovery.rs` の `resolve_alias`) ので、新しい版が一覧に現れた時点で、走っている会話も次の 1 本から新しい版へ移る。具体的な版の名前で届いた 1 本を別の版へ書き換える処理は無い
- 未確認: `fable` 以外の別名 (`opus` 等) で起動した会話と、会話の 1 本目が同じ形か

### 変わったもの・変わっていないもの

- gateway: thinking の変換 (`crates/llm-gateway/src/thinking.rs`) の最後の変更は 2026-10-02、跨ぎの判定の最後の変更は 2026-10-06 (連なり単位への改定)。それ以降 v0.76.0 までに thinking の変換・判定を変えた commit は無い (commit の説明文を `thinking` / `crossing` で検索した結果、2026-10-07 以降に当たるのは 2026-11-10 の docs の 2 件だけ)。設定ファイルの最終更新は 2026-11-15
- Claude Code の版や上流の分類器が変わったかは調べていない

## 直し方の候補 (並べるだけ。どれも採っていない)

- `on_thinking_crossing` を `drop_thinking` にする (本文を変えず、束縛外の thinking は API が捨てる)。跨ぐ前の推論は text としても残らない。変換中の会話で変換を止めると、変換中に作られた block が prefix の不一致になる (2026-11-10 の findings の 3b。Fable 5.2 は 400 の見込みで未実測)
- 今のまま受け入れる (停止が起きた会話は続けられず、新しい会話を始めることになる)
- 先に (a)(b) を確かめる: 一時ダンプで変換の実物を見る、同じ跨ぎを `drop_thinking` の namespace で回して、推論が text に出るかを比べる
