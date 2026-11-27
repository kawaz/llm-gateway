---
title: credential の置き場に macOS keychain backend を足す
status: open
category: design
created: 2026-11-06T16:06:05+09:00
origin: 自リポ TODO (kawaz 発案 2026-11-06)
---

# credential の置き場に macOS keychain backend を足す

## 概要

credential の置き場 (`~/.local/state/llm-gateway/credentials/*.json`、0600) は同じユーザのプロセスなら誰でも読める。AI エージェントが同じユーザで多数走る環境ではここが実質の弱点なので、DR-0031 の (1) `Persistence` trait (`crates/gateway-core/src/credential.rs`、実装は `FileStore` のみ) の 2 つ目の backend として macOS keychain を足し、`store = "keychain"` (DR-0031 決定 4) で選べるようにする。cache-warden を待つ「つなぎ」ではなく恒久の backend として位置づける。

item には code signature の要件 (Team ID の designated requirement、ダイアログ無し) の ACL を付け、llm-gateway の binary 以外は読めなくする。

用語: これは Security.framework の keychain ACL で TCC ではない。

## 背景

kawaz 発案 (2026-11-06)。着手は DR-0042 / DR-0043 のリリース後。

## DR で決めること

1. 排他: `.lock` の flock を sidecar として残すか、item の attribute の版で楽観ロックにするか
2. 版: mtime の代わりに attribute の連番 / 更新時刻
3. 署名 identity: dev build と unstable を Developer ID でローカル署名する手順 (justfile)、未署名 binary の扱い
4. login keychain が locked の時 (再起動直後の未ログイン、ssh のみ) は fail-closed にし、file backend へ落ちない
5. Linux では variant を出さない

## 先に行う実機マトリクス (1 段)

`security-framework` crate か FFI で ACL 付き item を作り、次を確かめる。`SecAccess` / `SecTrustedApplication` は legacy API で crate の対応が薄い。

- 同 Team ID の別 binary から読める
- 別署名の binary から読めない
- 未署名の binary から読めない
- いずれの場合もダイアログが出ない

## 受け入れ条件

- [ ] 実機マトリクスの結果を `docs/findings/` に記録
- [ ] 上記 5 点を決めた DR を起こす
- [ ] `store = "keychain"` で選べる keychain backend を実装 (macOS のみ)
- [ ] dev build / unstable のローカル署名手順を justfile に追加

## 追記 (2026-11-27): 置き場の選び方と、署名のビルドに課す条件

reference の `macos-process-protection` (M3、M4) に照らすと、DR で決めることに次を足す。

1. **置き場は 2 通りから選ぶ**。llm-gateway の常駐は利用者のログインセッションの LaunchAgent (`daemon supervise`、DR-0028) なので、実行ファイルを app の形の bundle (`Contents/MacOS/` と `embedded.provisionprofile`) にできるなら (a) data protection keychain と access group が第一候補になる。(b) ファイル型の Keychain の ACL (上の本文の案、`SecAccess` / `SecTrustedApplication`) は API ごと非推奨で、(a) を使えない形 (bundle にしない素の実行ファイル) の時だけの選択肢 (一次資料: TN3137、SDK のヘッダの `API_DEPRECATED`)。bundle にすると、`PATH` の入口を symlink で保てることは pam-passkey の findings `2026-11-15-data-protection-keychain-stage1` が観測している
2. **ACL の requirement は Team ID だけにしない**。Team ID だけの requirement は、同じ Team の署名の任意のバイナリに読ませる。(b) を使うなら、信頼アプリは llm-gateway のバイナリ自身 (`SecTrustedApplicationCreateFromPath` が作る designated requirement。identifier と Developer ID の証明書の OID と Team ID を含む) にする。上の「先に行う実機マトリクス」の「同 Team ID の別 binary から読める」は、読めてよい相手かを決めてから期待値にする
3. **その身元を名乗る署名済みのビルドを全部 hardened にする**。ACL も access group も、プロセス本体の身元で判定し、差し込まれたライブラリを区別しない。hardened runtime でない、または `get-task-allow` 等の保護を緩める entitlement を持つ署名済みのビルドが 1 つでもあれば、そこに `DYLD_INSERT_LIBRARIES` で差し込んだライブラリから credential を読める (M3)。上の「3. 署名 identity」の dev build と unstable を Developer ID でローカル署名するなら、それらも同じ条件の対象で、署名の直後に hardened runtime のフラグと 4 つの entitlement の不在を検査し、落ちたら署名済みのファイルを消す手順 (M3 の `check_hardened`) を justfile の `sign` と release ワークフローの両方に入れる。今の `sign` と release ワークフローは `--options runtime` で署名するが、この検査は無い
4. **socket の相手の判定の前提が変わる**。DR-0043 は「同じ uid のプロセスは設定も credential も読める者なので、pid で見分けても信頼の境界は変わらない」を理由に peer の uid だけを見る。credential を keychain に移すと、同じ uid のプロセスは credential を読めなくなるので、socket の入口から credential を使わせる・出させる経路 (M5) が残る弱点になる。どの操作をどの相手に許すかを、この backend の DR で一緒に決める
