このファイルは local-issue が各 issue の frontmatter から生成する。手で編集しない (編集しても次の生成で戻る)。

| date | category | status | issue | title | blocked_by |
|---|---|---|---|---|---|
| 2026-12-22 | design | open | [keepalive-breakeven-assumes-one-hour-write-is-twice-input](./2026-12-22-keepalive-breakeven-assumes-one-hour-write-is-twice-input.md) | keepalive の分岐時間が 1 時間 write を「input の 2 倍」の固定値で出している |  |
| 2026-12-22 | bug | open | [openai-price-table-is-behind-the-published-table](./2026-12-22-openai-price-table-is-behind-the-published-table.md) | OpenAI の料金表が公式の表の改定に追従していない |  |
| 2026-12-22 | design | open | [thinking-crossing-ignores-published-model-switch-table](./2026-12-22-thinking-crossing-ignores-published-model-switch-table.md) | thinking の model の跨ぎの判定が、公開された「どのモデルがどの block を読めるか」の表を使っていない |  |
| 2026-11-22 | design | open | [align-declared-fork-to-parent-prefix](./2026-11-22-align-declared-fork-to-parent-prefix.md) | 親を名乗った fork の messages を、親の控えの bytes に揃えて prompt cache を当てる |  |
| 2026-11-06 | design | open | [keychain-persistence-backend-for-credentials](./2026-11-06-keychain-persistence-backend-for-credentials.md) | credential の置き場に macOS keychain backend を足す |  |
| 2026-11-06 | bug | open | [openai-translation-rejects-non-text-system-blocks](./2026-11-06-openai-translation-rejects-non-text-system-blocks.md) | OpenAI 変換が text 以外の system block で request 全体を断る |  |
| 2026-10-21 | design | open | [otel-observability-for-dev-environment](./2026-10-21-otel-observability-for-dev-environment.md) | 手元の開発全般で使う OpenTelemetry 観測基盤の検討 (Claude Code の classifier 理由から着手) |  |
| 2026-10-04 | design | open | [service-reregister-env-drift-not-detected](./2026-10-04-service-reregister-env-drift-not-detected.md) | service register は XDG を plist に固定しているが、re-register で値が変わっても止まらず、client 側の検知も無い |  |
| 2026-09-17 | design | open | [plan-command-routing-and-quota-forecast](./2026-09-17-plan-command-routing-and-quota-forecast.md) | plan command — routing 解決 + quota forecast を pull 型で出す |  |
| 2026-09-15 | design | open | [store-layer-for-replaceable-persistence](./2026-09-15-store-layer-for-replaceable-persistence.md) | 永続化の器を Store 層として責務で切り、file backend を差し替え可能にする |  |
| 2026-09-07 | request | open | [stats-per-session-and-subagent](./2026-09-07-stats-per-session-and-subagent.md) | stats / event で subagent 別・effort 別のコストを分離できるようにする (ccmsg からの要望) |  |
| 2026-11-17 | request | wip | [usage-history-per-window](./2026-11-17-usage-history-per-window.md) | 枠ごとの利用率の推移を、1 % 動くたびに 1 行・その間に流したトークンをモデル別に添えて貯める |  |
