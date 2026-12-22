# 裁定・確認待ち一覧 (ユーザ用)

## 運用規約

<details>
<summary>ゼロコンテキストエージェント向け（本セクションは消さない）</summary>

- 裁定/確認待ち項目を 1項目=1ラベル=1セクション で記載
- ラベル形式: XX-Q1（XX は 2-3 文字、バッチやセッション内で一意、Qn単独の使い回し禁止、長期一意性は不要)
- 依頼形式: 「👺XX-Q1 の裁定お願いします」（参照用途ではラベルに👺を付けない。誤陽性がユーザのハイライト/アラームを汚す）
- チャット提示と同一ターンで本ファイルに記録 + path 指定 commit (push はリリース窓に同乗)
- 裁定が下りたら該当セクションを即削除し、内容は正規の記録先 (DR / issue / journal / close_reason) へ反映。本ファイルは常に「現在待ち」だけを持つ
- 参照は[]()で提示（リポ内は相対、リポ外はフルパス）
- 初版質問/依頼は長文で書かない（ユーザが説明を求めらたら本ファイルに説明を追加し、チャットで👺ラベルで再依頼）
- **選択肢・確認項目は `- [ ] a: …` 形式（チェックボックス + ラベル）で書く**。Q / C で記法を分けない。回答は「チェックを付ける」でも「XX-Q1a」と言葉で返すでも通る（複数まとめてチェックし「チェックしたよ」の一言で済ませる運用を想定）
- **選択肢のラベルは半角の英小文字と数字だけ**。a, b, c … と振る。掘り下げる時は、親のラベルにハイフンで子を付け、子は英字と数字を交互に使う（項目 a1 の選択肢は a1-a, a1-b, a1-c。a1-b を掘り下げる時は a1b-1, a1b-2, a1b-3）。α β γ や丸数字など、返事で打ちにくい字は使わない

</details>

## 裁定待ち

### SAN-Q1 公開履歴に 1 語だけ残る業務先の組織名を、履歴の書き換えで消すか

今の HEAD には無いが、過去の findings (2026-07-29、commit 3235854〜99c8155 の間) に業務先の組織名が 1 語だけ残っている。業務の中身は書かれていない。GitHub の History と、tag v0.1.5〜v0.18.5 のソースアーカイブから辿れる。release の binary と本文には入っていない。

- [ ] a: 書き換えない (統括推し。露出は名前 1 語だけ。書き換えると全 tag の付け直しと force push が要り、SLSA provenance と署名が元の SHA と食い違い、手元の workspace も同期し直しになる。GitHub のキャッシュは Support への依頼なしには消えない)
- [ ] b: `git filter-repo --replace-text` でその 1 語を `emrd` に置き換え、全 tag の付け直し・force push・GitHub Support への purge 依頼まで行う

### LM-Q1 長い busy の締め出しも 1 時間ごとの枠照会の対象にするか

窓を伴わない 429 (Fable の週の枠切れ等) は `retry-after` で数日先までの `busy` になる。`claim_probe` は `limited` の締め出しにしか定期の枠照会を立てないので、`limited` の印が無い状況 (その場の照会が失敗した、照会直後に枠が尽きた) では外でリセットされても `retry-after` まで残る。枠照会はトークンを使わない。DR-0009 の「定期の様子見は上限で締め出している経路にだけ立てる」の変更になる。関係: [denial.rs の claim_probe](../crates/llm-gateway/src/denial.rs)

- [ ] a: 残り期限が `PROBE_INTERVAL` (1 時間) より先の `busy` も定期照会の対象にする (統括推し。増えるのはトークンを使わない照会が 1 時間に 1 回)
- [ ] b: 今のまま (再起動か日曜で解ける)

### LM-Q2 components で絞っている source で、紐づきの無い incident (scope=page) を表示するか

OpenAI の incident は components を持たないので、`components = ["Responses"]` で絞ると incident が全部落ちて 1 件も出ない。DR-0021 は「参考表示できる、severity は上げない」としか決めていない。

- [ ] a: 絞り込み中でも `scope = "page"` の incident は表示する (統括推し。severity は components から決まるので警告レベルは上がらない。Codex と無関係な障害も並ぶ)
- [ ] b: 今のまま (絞り込み中は紐づきの無い incident を出さない)

### LM-Q3 DR-0043 の「署名を求めない口」から未実装の hooks/jwks を書き分けるか

DR-0043 決定 2 と INDEX が `GET /llm-gateway/hooks/jwks` (DR-0041、Proposed で router に無い) を署名を求めない口として挙げている。

- [ ] a: 「DR-0041 を実装したら hooks/jwks もこちら」と書き分ける (統括推し)
- [ ] b: 決定 2 は変えず、DR 末尾に「hooks/jwks は DR-0041 (Proposed) の口で現時点で router に無い」の 1 行だけ足す

### LM-Q4 usage の型名と JSON 欄名を「経路」に合わせるか

`/llm-gateway/usage` の 1 件は経路 (`[routes.<name>]`) ごとだが、型は `CredentialUsage`、JSON の欄は `credentials`。コメントと MANUAL は「経路ごと」に直してある。

- [ ] a: 型名と JSON 欄名を経路の語に変える (読む側 = ccmsg 等の追従が要る)
- [ ] b: 型名だけ変え、JSON 欄名は据え置く
- [ ] c: 今のまま

### LM-Q5 締め出し中に subscription_status が active のとき、hint からサブスクリプションの話を外すか

組織ごと断られた経路の `auth` は、`past_due` 以外では既定の hint (「an inactive subscription is one cause」) を出す。`subscription_status: active` と並ぶと、状態は有効なのに hint が停止を示唆する形になる。

- [ ] a: `active` のときは hint からサブスクリプションの話を外す (統括推し。原因が契約の外にあると分かっているので)
- [ ] b: 今のまま

### TC-Q1 thinking の model の跨ぎの判定に、公開された「読める組」の表を使うか

DR-0035 は「読める組の表が公開されていない」ことを理由に、モデル名が違えば跨ぎとしている。今は公式に表があり、Opus 5.6 は Opus 5.5 の block を読める。alias `opus` が 5.6 に替わったので、`thinking_as_text` の namespace では 5.5 から続く会話の thinking が、読めるのに text にされている。詳細は [issue](issue/2026-12-22-thinking-crossing-ignores-published-model-switch-table.md)。

- [ ] a: 表をコードの既定として持ち、読める組は跨ぎとしない。表に無いモデル名は今のまま「違えば跨ぎ」(統括推し。署名付きの推論と prompt cache を保てる。表は資料の改定に追従する保守が要り、読めると見なした組が実際には落ちた時は何も見えない)
- [ ] b: a に加えて、表を設定で差し替えられるようにする (`account_bound_thinking` と同じ形。新モデルにリリースを待たず追従できるが、設定の面が増える)
- [ ] c: 今のまま (モデル名が違えば跨ぎ)

### KH-Q1 1 時間 write の単価を持たないモデル (gpt 系) の keepalive の分岐時間をどう出すか

分岐時間は今「input の 2 倍 ÷ cache read」の固定の倍率で出している。単価表の 1 時間 write の実値に替えると、その単価を持たない gpt 系は分岐時間が出せなくなる。稼働中の設定は gpt 系にも `keepalive_horizon = 0.3` が当たっている。詳細は [issue](issue/2026-12-22-keepalive-breakeven-assumes-one-hour-write-is-twice-input.md)。

- [ ] a: 実値に替え、単価の無いモデルは起動時に警告して既定の 8 時間にする (統括推し。実装は控えてある。仮定の倍率で送り直さなくなる。gpt 系は今の約 5.5 時間から 8 時間に延び、警告が毎回出るので、gpt 系に時間指定の cache 規則を足す設定変更が要る)
- [ ] b: 実値に替え、単価の無いモデルは今の「input の 2 倍」の仮定を残す (振る舞いは変わらないが、仮定がコードに残る)
- [ ] c: 今のまま

## 確認待ち

（現在なし）
