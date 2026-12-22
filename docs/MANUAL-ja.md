# llm-gateway マニュアル

> [English](./MANUAL.md) | 日本語

llm-gateway が生やす HTTP 口と CLI コマンドのリファレンス。

口は 3 系統に分かれる。

| 系統 | パス | 用途 |
| --- | --- | --- |
| 転送 | `/v1/...`、`/ns-{name}/v1/...` | Anthropic Messages API をそのまま話す |
| 運用 | `/llm-gateway/...` | 死活・利用状況・統計・観測 |
| 再認証 | `/llm-gateway/login...` | ブラウザから OAuth をやり直す |

以下の例では gateway を `http://127.0.0.1:8402` で待ち受けている前提で書く。運用系の口の例は、代わりに台の運用系の socket を読む形で書き、`$SOCK` にその path を入れてある ([運用系の socket](#運用系の-socket-server-unix))。

## 設定に書くパス

設定のパス欄 (`extends`、`[server] binary_path`、`[server] unix`、`[store] dir`、`[stats] dir`、`[webhook] token_file`) は、読み込むときに 1 回だけ `~` と環境変数を開く。

| 書き方 | 意味 |
| --- | --- |
| 先頭の `~` / `~/` | `$HOME`。途中の `~` はただの文字 |
| `$VAR` | その環境変数 |
| `${VAR}` | 同上。後ろに文字が続くときに使う |
| `${VAR:-代わり}` | 定まっていなければ「代わり」。こちらも同じ規則で開く (`${XDG_STATE_HOME:-~/.local/state}`) |

空の環境変数は「定まっていない」と数える。代わりを書いていない `$VAR` が定まっていなければ読み込みを止め、変数名を名指しで言う — 空として通すと、`~/.local` のつもりの値が根を指したまま動いてしまう。`\$` の逃がし方は無い。

省略したときの既定値も同じ規則で組み立てる (`$XDG_STATE_HOME` が無ければ `~/.local/state`) ので、既定の場所を設定に書き写すなら `${XDG_STATE_HOME:-~/.local/state}/llm-gateway/stats` と書けばよい。開いた後の実パスは `llm-gateway check --config <path>` が出力し、存在の確認もその値に対して行う。

## namespace

転送系のパスは先頭に `ns-` 付きの namespace を置ける。

- `/ns-personal/v1/messages` → namespace `personal`
- `/v1/messages` → 既定の namespace (`default`)

`ns-` 接頭辞を付けるのは、namespace 名と API のパス (`/v1/...`) を見分けるため (DR-0006)。upstream へ渡すときに namespace の部分は取り除かれるので、upstream は namespace を知らない。設定に無い namespace を指すと 404 が返り、本文に設定済みの namespace 名が列挙される。

認証は namespace ごと。`[ns.<name>]` に `auth_token` を書いた namespace だけが `Authorization` ヘッダを検査し、合わなければ 401 (`authentication_error`) を返す。`auth_token` を書かない namespace は検査せずに通す — 手前 (tailnet / Caddy) で境界を引く運用を前提にしているため。

`GET` / `HEAD` の `/ns-<ns>/api/hello` は、Claude Code が `ANTHROPIC_BASE_URL` に token を付けずに送る疎通確認のため、どの認証方式の namespace でも認証なしで 200 (本文なし) を返し、upstream には流さない。設定に無い namespace は他のパスと同じく 404。

gateway 自身の口 ([運用系](#運用系)) は namespace の下に無い (`/ns-<ns>/llm-gateway/…` は 404)。クライアントの `ANTHROPIC_BASE_URL` から辿るときは、末尾の `ns-<name>` の段を落とした根に `/llm-gateway/…` を足す (`https://gw.example.net/ns-personal` → `https://gw.example.net/llm-gateway/sessions/<session_id>`)。

### `jwt` の namespace

固定 token の代わりに、Ed25519 で署名した JWT を受ける namespace も作れる (DR-0030 §6)。送り方は固定 token と同じ `Authorization: Bearer <jwt>` なので、Claude Code なら `ANTHROPIC_AUTH_TOKEN` に入れる。

```toml
[ns.claude]
auth = "jwt"
keys_file = "~/.config/llm-gateway/keys/claude.jwks.jsonl"   # 必須。1 行 1 JWK の鍵束
max_ttl = "400d"          # 必須。これより長い寿命 (exp - now、iat があれば exp - iat も) の token は断る
iss = "llm-gateway-cli"   # 任意。書いたら token の iss の一致を要求する
aud = "ns-claude"         # 任意。書いたら token の aud (文字列か配列) に含まれることを要求する
key_rotation = "7d"       # 任意。gateway が自動の鍵を入れ替える周期 (既定 7d、1h 以上)
```

鍵束 `claude.jwks.jsonl` は 1 行 1 JWK で、各行は `llm-gateway auth keygen` の出力そのもの (秘密鍵込み。権限は 600 にする)。ローテ中は新旧 2 行が並ぶ:

```
{"kty":"OKP","crv":"Ed25519","kid":"claude-mbp-2026-09","d":"…","x":"…"}
{"kty":"OKP","crv":"Ed25519","kid":"claude-mbp-2027-03","d":"…","x":"…"}
```

- `auth` は方式名。省けば `auth_token` の有無で決まり (有れば `token`、無ければ無検査)、`auth = "token"` / `auth = "jwt"` と明示もできる。別の方式の欄 (`jwt` での `auth_token`、`jwt` 以外での `keys_file` / `max_ttl` / `iss` / `aud` / `key_rotation`) は設定の読み込みで断る。`jwt` の namespace の名前は自動の鍵のファイル名になるので、英数字と `.` `_` `-` だけ (`.` 始まりは不可)
- `keys_file` は他のパス欄と同じく `~` と環境変数を開く。鍵束はファイルが正本で、鍵の追加は行の追記、失効は行の削除。各行に `kid` が要り、Ed25519 でない行・kid の重複は読み込みエラー
- 通るのは、ヘッダの `kid` が鍵束にあり、`alg` が `EdDSA` (検証の方式は鍵の `kty` / `crv` から決め、ヘッダの `alg` は照合するだけ)、`crit` が無く、署名が合い、`exp` と `sub` があり、時刻が 60 秒の揺れの内で合う (`exp` を過ぎていない、`iat` / `nbf` が先の時刻でない、寿命が `max_ttl` 以内) token
- 通らなかった時は理由に関わらず同じ 401 と `WWW-Authenticate: Bearer error="invalid_token"` を返す。どの検査で落ちたかはログにだけ残す
- `extends` した派生のファイルで `keys_file` を書くと、鍵束はファイルごと差し替わる (鍵単位のマージはしない)。有効な鍵は、その ns の `keys_file` が指す 1 ファイルの中身だけで決まる
- **鍵束の変更は restart 無しで反映される**。gateway は起動時に鍵束を読み、検証のたびに `keys_file` の mtime を見て、変わっていれば読み直す。行を消せば次のリクエストからその kid の token は通らない。起動時に鍵束が読めない (無い・権限・不正な行) と起動を止める。稼働中の読み直しに失敗したら警告をログに出し (mtime ごとに 1 度)、前の鍵束で検証を続け、次の検証でまた読む (読めて、かつ読む間に mtime が動かなかった時だけ読めたものとして扱う)。行の削除は一時ファイルに書いて `mv` で置き換える (追加は `>>` の追記)。追記の途中や空の鍵束を拾っても、読み直しの失敗として前の鍵束を保つ

#### 自動の鍵 (`key_rotation`)

`jwt` の namespace では、各 unit の daemon が `keys_file` とは別に**自動の鍵**を作って入れ替える (DR-0037)。Claude Code の `apiKeyHelper` のように毎回 token を取りに来るクライアントは、`llm-gateway auth token` でこの鍵の短寿命の token を受け取る。

- 置き場は `<[stats] dir>/jwt-keys/<ns>.jwks.jsonl` (既定 `~/.local/state/llm-gateway/stats/jwt-keys/`、ディレクトリ 700・ファイル 600)。1 行 1 JWK で、`keys_file` の行に `"auto":true`・`"created"` (作成時刻、Unix 秒)・`"max_token_ttl"` (この鍵で発行できる token の寿命の上限、秒) を足した形
- 検証は `keys_file` と自動の鍵のファイルの両方を見る (kid は `keys_file` から先に引く)。自動の鍵のファイルも検証のたびに mtime を見て読み直し、無い間は空として扱う。読めなくても起動は止めない (警告を出し、次の検証でまた読む)。`llm-gateway check` は、自動の鍵のファイルがまだ無い (`none yet`) のか読めない (`cannot read (<理由>)`) のかを言い分け、設定に `jwt` の namespace として無い名前の自動の鍵のファイルを警告に挙げる (秘密鍵が残っていて、同じ名前の namespace を書くとまた効く。全 unit からその namespace が消えたら消す)
- `[stats] dir` を書かないと、置き場は設定を読むプロセスの `XDG_STATE_HOME` で決まり、unit と helper の env が違うと別のファイルを見る。`[stats] dir` を明示するか、Claude Code と同じ env で `check` を通して `automatic keys` の置き場を突き合わせる
- `max_token_ttl` を守らせるのは `auth token` だけ。`auth sign --key <自動の鍵のファイル>` で長い token を鋳造すると、`exp` に関わらず gateway がその鍵を消した時点 (後継 + `max_token_ttl` + 1 時間) で効かなくなる。自動の鍵は `auth token` で使う
- 起動時に確かめ、最新の自動の鍵が無いか `key_rotation` 以上古ければ新しい鍵を追記する。kid は `<ns>-<日付>-<16 進 4 桁>` (例 `lab-2026-10-06-3fa9`)。新しい鍵の `max_token_ttl` は `key_rotation` と `max_ttl` の小さい方
- 古い自動の鍵は、後継ができてから「その鍵の `max_token_ttl` + 1 時間」で消す (一時ファイル + rename)。消すのは印のある行だけで、`keys_file` には触らない
- 自動の鍵のファイルが読めない・壊れていたら、入れ替えの仕事が次にそのファイルを読む回 (起動時・入れ替えや削除の時刻・`daemon reload`) に `<ns>.jwks.jsonl.broken.<UTC の日時>` (例 `lab.jwks.jsonl.broken.20261006T070000Z`。名前が埋まっていれば `.1` … を足す) へ退避し、新しい自動の鍵 1 本で作り直す (警告に退避先を出す)。それまでの自動の鍵の token は断られ、`auth token` を helper にしたクライアントは 401 を受けて取り直す。退避したファイルは消さないので (秘密鍵を含みうる)、原因を見てから手で消す
- 次にやることの時刻は鍵の作成時刻から計算してタイマーを張る (寝るのは 1 回 1 時間まで。macOS のスリープで単調時計が止まる分を壁時計で補う)。`daemon reload` でも全 namespace を確かめ直す
- stable / unstable のように `[stats] dir` を共有する unit は、同じファイルを `.lock` の flock で調停する。どちらが先でも増える鍵は 1 本
- 自動の鍵のファイルを読まない版 (0.67.0 以前) は、自動の鍵の token を `unknown_kid` で断る。クライアントを `auth token` に切り替えるのは、届きうる全 unit が新しい版になってから。`key_rotation` を書いた設定も古い版では読めない

## prompt cache 戦略 (`[[ns.<name>.cache]]`)

namespace ごとに、転送する本文の `cache_control` をどう扱うかを書ける (DR-0024)。並びは `routing` と同じ「モデル glob + 先勝ち」で、照合するのは短い名前を解決した後のモデル名。

```toml
[[ns.personal.cache]]
models = ["claude-fable-5-1*"]
main = "keepalive"
keepalive_horizon = "12h"

[[ns.personal.cache]]
models = ["*"]
main = "1h"
sub = "none"
```

| 欄 | 既定 | 意味 |
| --- | --- | --- |
| `models` | (必須) | 当てるモデル名のパターン。空だと設定エラー |
| `main` | `passthrough` | メインの会話からのリクエストに効く戦略 |
| `sub` | `passthrough` | サブエージェントからのリクエストに効く戦略 |
| `keepalive_horizon` | `8h` | `keepalive` で送り直し続ける上限 |

戦略の語彙:

| 値 | 動作 |
| --- | --- |
| `passthrough` | 本文に触らない |
| `none` | `cache_control` を全て剥がす (使い捨ての 1 本向け) |
| `5m` | 全ブレークポイントの `ttl` 指定を落とす (= 既定の 5 分) |
| `1h` | 全ブレークポイントに `ttl: "1h"` を付ける |
| `keepalive` | `1h` と同じ本文にした上で、会話が止まったら **gateway が最後に転送した本文をそのまま送り直して** cache を次の 1 時間へ繋ぐ。会話を起こさないので届け先も戻りも要らず、`sub` にも書ける (DR-0027) |

`keepalive_horizon` は 2 通りの書き方ができる:

| 書き方 | 例 | 意味 |
| --- | --- | --- |
| 時間 | `"12h"` | そのまま 12 時間。整数 + `h` のみ |
| 比率 | `0.3` | **分岐時間の 3 割**。0 より大きい実数 (1 以上も可) |

分岐時間 = (1 時間 write の単価 ÷ cache read の単価) × 55 分。送り直し続ける費用が cache の作り直し 1 回に追いつく点で、モデルの単価だけで決まる (Fable 5.1 なら 80 回ぶん = 73.3 時間、Opus 5.5 なら 40 回ぶん = 36.7 時間、Opus 5 なら 20 回ぶん = 18.3 時間)。比率で書くと、単価の違うモデルに同じ判断基準を当てられる (`0.3` は Fable 5.1 で 22 時間、Opus 5.5 で 11 時間、Opus 5 で 5.5 時間)。過去 7 日の実測では **0.2〜0.35** が目安 (`scripts/keepalive-horizon-sim.py`)。

単価表に 1 時間 write と cache read の単価が無いモデル (表に無いモデルと、TTL 別の cache write の単価を表に持たない OpenAI の行) では比率を時間に直せないので、既定の 8 時間に落ちる。その組み合わせは起動時のログと `llm-gateway check` が名前を挙げる。

触るのは `cache_control` だけで、ブレークポイントの位置と数は変えない。呼び出し元は 4 通りに分かれる。`metadata.user_id` に `parent_session_id` があればサブエージェント (`sub`)。無い場合は `system` 先頭ブロックの請求ヘッダを見て、`cc_entrypoint` が `cli` 以外 (`sdk-cli` = `claude -p` 等) なら 1 回きりの呼び出し (`oneshot`)、`cli` か請求ヘッダ無しならメイン (`main`)。`metadata` が読めない相手 (`unknown`) はメイン扱い。**`sub` 側の戦略に乗るのは `sub` と `oneshot`** — どちらも続きが来ないので、続きを当て込んだ扱いをしても報われない。

### keepalive の運用

`keepalive` の系列は、最後に転送した 1 本を `<stats の置き場>/keepalive/<会話>.<系列>.json` に控え、idle 55 分ごとに `max_tokens` だけを 1 にして送り直す。応答は読み捨てる (費用は output 1 トークンと、プレフィックス全量の cache read)。控えは再起動で読み戻され、cache の期限か `keepalive_horizon` が過ぎた系列は捨てられる (`stats.dir` の既定は `~/.local/state/llm-gateway/stats`)。

控えるのは、道具を持つ本流の 1 本のうち **cache に乗ったもの**だけ。応答の usage が「乗らなかった」と答えた系列は控えない・畳む — 繋ぐ cache が無い本文を送り直しても、全量入力を払うだけになる。直前に通った先 (namespace / モデル / 経路) が塞がっているときは送らず、55 分後に改めて試す。

**控えるのは会話の本文そのもの**である (DR-0027 決定 4)。同意フラグ・暗号化・マスキングは持たない — 同じホストにはセッションの transcript が丸ごと置いてあるので、ここだけに保護を足しても守られるものは増えない。置き場を配る・共有するときは、会話の中身がそのまま入っている前提で扱うこと。1 系列 8MB を超える会話は控えず、その系列は延命しない。

### 乗らなかった request の退避

cache に乗らなかった 1 本 (入口で控えなかった / 自送信が `none` で畳んだ) は、研究用に `<stats の置き場>/keepalive/uncached/<会話>.<系列>.<送った時刻>.json` へ取っておく。中身は控えと同じ形 (本文・ヘッダ・model・route・ns・会話・系列) に、判定の材料 — 応答の usage、`cache` の語、応答の status、どこで捨てたか (`entry` / `keepalive`) — を添えたもの。

```toml
[stats]
uncached_keep = 50   # 新しい順にこの件数まで (既定 50)
uncached_days = 7    # この日数まで (既定 7)
```

新しい順に `uncached_keep` 件、かつ `uncached_days` 日を超えた分は、書くときと起動時に捨てる。どちらかを `0` にすると取っておかない (既にあるものも触らない)。**ここに載るのも会話の本文そのもの**で、控えと同じく保護策は持たない。

複数プロセスで同じ置き場を共有してよい。送る直前に系列ごとの `.lock` を掴むので、撫でるのは常に 1 台だけになる。起動時に読むのは自分の命名 (`<会話>.<系列>.json`) だけで、置き場にある他のファイルは無視する。振り分けは優先度型 (Caddy の `lb_policy first`) か、`X-Claude-Code-Session-Id` ヘッダを鍵にした sticky を推奨。round-robin でも正しく動く (控えは共有なので、どちらが撫でても同じ 1 本になる)。

`POST /llm-gateway/keepalive/pause` にその会話の `session_id` を渡すと、控えを落として送り直しを止められる。解除の口は持たない — その会話から実リクエストが 1 本来れば、そこで控えが置き直される。会話に何が控えてあり次にいつ送り直すかは [`GET /llm-gateway/sessions/{session_id}`](#get-llm-gatewaysessionssession_id) で読める。pause した会話はそこで `series: []` になる。

送り直した 1 本は、転送の知らせ (DR-0012) に `origin: "keepalive"` で並び、usage / stats にも通常どおり計上される。

## 転送系

### `POST /{ns}/v1/messages`

Anthropic Messages API へそのまま中継する。応答は本文を溜めずに流すので、`"stream": true` の SSE もそのまま通る。

- 認証: namespace の設定に従う
- リクエスト本文の上限: 64 MiB
- `model` は namespace の routing に従って経路が選ばれ、必要なら実モデル名へ解決してから upstream に渡す

namespace に `thinking_display` が設定されている場合、クライアントが `thinking` を明示したリクエストに限り `thinking.display` を上書きする (DR-0016)。`thinking` の無いリクエスト、`thinking.type` が `"disabled"` / `"between_tools"` (`type` 以外の欄を受け付けず、`display` を足すと 400)、`tool_choice` が `any` / `tool`、末尾が assistant メッセージ (prefill) のリクエストは一切書き換えない。

```bash
curl -sS http://127.0.0.1:8402/ns-personal/v1/messages \
  -H 'authorization: Bearer <token>' \
  -H 'content-type: application/json' \
  -d '{"model":"opus","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}'
```

#### account / model を跨ぐ session の thinking (`account_bound_thinking` / `on_thinking_crossing`)

履歴に載って戻ってきた thinking は、生成したのと同じモデルでしか読めず、モデルによっては生成した account でしか読めない (既定は公式の Preserved thinking が挙げる Fable 5.2 / Mythos 5.2 / Opus 5.6 / Sonnet 5.6 / Sonnet 5.5 / Haiku 5.5 で、それぞれ呼び名 (`claude-haiku-5-5`) と日付付きの形 (`claude-haiku-5-5-*`) を並べる)。読めない thinking は API が黙って捨てる (200 のまま)。gateway は thinking の連なりごとに、履歴に thinking を持つ 1 本がどの account とモデルで通ったか (出所) を覚え、送る 1 本の送り先が出所と食い違えば「跨いだ」とみなす。食い違いは、出所に別のモデルがあるか、account に束縛されるモデルで出所に別の account があること。跨いだ 1 本の扱いは namespace ごとに `on_thinking_crossing` で選ぶ (DR-0035)。

- 連なりは会話 (session) と、subagent ならその agent (`x-claude-code-agent-id`) で分かれる。subagent は main と同じ会話を名乗るが履歴は別に持つので、別のモデルで走る subagent が main を跨ぎ扱いにすることは無い。agent を名乗らない 1 本は main の連なりに入る
- 対象は履歴 (assistant の content) に `thinking` / `redacted_thinking` がある 1 本だけ。リクエストの `thinking` の設定は見ないので、thinking を無効にしたモデルへ切り替えても履歴の thinking は跨ぎとして扱う。同じ会話で走る脇の呼び出し (権限判定や要約) は履歴を持たないので出所に数えない
- account の同一性は credential で見る (credential を持たない経路は経路名)。モデルの同一性は解決後のモデル名そのまま
- account に束縛されるモデルの会話は、そのモデルで最初に 2xx を返した account (開始 account) の経路を先に全部試す。使い切りの繰り上げ (`spend_down_within`) もこれを越えない

```toml
# 設定ファイルの最上位 (どの [表] よりも前) に書く
account_bound_thinking = ["claude-sonnet-5-5", "claude-sonnet-5-5-*"]  # 書けば既定を置き換え、[] で無効。routing の models と同じパターン。最上位にだけ書ける
on_thinking_crossing = "drop_thinking"          # 各 namespace の既定

[ns.personal]
on_thinking_crossing = "thinking_as_text"       # この namespace だけ上書き
```

`on_thinking_crossing` は namespace の値 → 最上位の値 → `drop_thinking` の順に決まる。出所は namespace を跨いで共有され、同じ会話が別の namespace を通った時は、その namespace の値に従う。

| `on_thinking_crossing` | 振る舞い |
|---|---|
| `stay` | account に束縛されるモデルの会話は開始 account の経路だけを試し、全部使えなければ全経路が締め出された時と同じ 429 + `retry-after` を返す。モデルの跨ぎ (クライアントが選んだもの) は止めず、本文はそのまま送る |
| `drop_thinking` | 開始 account の経路が全部使えなければ他の account へ移る。跨いでも本文はそのまま送る (履歴の thinking は API に捨てられる) |
| `thinking_as_text` | 開始 account の経路が全部使えなければ他の account へ移る。跨いだ会話は以後すべての 1 本で、履歴の `thinking` を assistant の `text` にして送る (本文だけ。改行は残し、末尾の改行と半角空白だけを落とす。`redacted_thinking` と空の thinking は落とす)。変換した時点でその会話の prompt cache は 1 度作り直しになる |

出所は `[stats] dir` の `thinking-sources/sources.json` に保存され、同じ置き場を見る unit (stable / unstable) で共有し、restart や設定の読み直しでも残る。連なりが最後に 2xx で通ってから 24 時間で忘れる。

#### Claude Code の `/low-priority` (`anthropic-usage-limit: slow`)

Claude Code の `/low-priority` は、通常の枠 (5h) の壁に当たった後も低優先度で作業を続ける機能で、週の枠を使う。有効にすると request に `anthropic-usage-limit: slow` が付き、上流は混んでいる 1 本を 429 (`slot_busy`) / 529 で返して、待つ長さを応答ヘッダ `anthropic-ratelimit-unified-slow-*` に載せる。Claude Code はそれを読んで自分で待ち、送り直す。

gateway はこのヘッダを付けた 1 本を、通常の 1 本と次の点で違えて扱う (DR-0036)。設定は要らない。

- **429 / 529 では次の経路へ回さず、その応答をヘッダごと返す**。別の credential へ回すと、待てば通った 1 本で別の subscription の枠を使う。`slot_busy` 以外の低優先度の状態 (`weekly_limit` / `budget_exhausted` / `ineligible` / `off`) も同じく返し、Claude Code が中断して知らせる。続けるなら `/low-priority` を外して通常の優先度で送り直す (通常の 1 本は従来どおり次の経路へ回る)
- **断った経路を締め出さない**。2xx が返っても、通常の 1 本の締め出しは外さない (低優先度で通ることは、通常の枠が開いたことを意味しない)
- **締め出しで全経路が塞がっていても、gateway 自身の 429 を返さず**、設定の順に上流へ当てる。gateway が組む 429 には、Claude Code が待つのに読むヘッダが無い。使える経路があるうちは、通常の 1 本と同じ経路を選ぶ
- **`pace_cap` で外さない**。本人が週の枠の前借りを選んで送っている
- 401 / 403 / 5xx と、組織ごと OAuth を断られた経路 (`org_not_allowed`) は通常の 1 本と同じ

転送の知らせ ([`GET /llm-gateway/events`](#get-llm-gatewayevents)) の `request` には `low_priority: true` が付く。gateway 越しに `/low-priority` が効いているかはこれで確かめられる。

応答は upstream のものをそのまま返す (`{"type":"message","content":[...]}`)。gateway 側で断る場合は Anthropic のエラー形式に揃えた JSON を返す。

```json
{"type": "error", "error": {"type": "invalid_request_error", "message": "..."}}
```

エラーの対応:

| 状況 | ステータス | `error.type` |
| --- | --- | --- |
| namespace のトークン不一致 | 401 | `authentication_error` |
| 本文が読めない / JSON でない | 400 | `invalid_request_error` |
| 本文を経路の形式へ変換できない (例: OpenAI 経路で `tool_result` に `document` ブロックがある)、`model` が無い | 400 | `invalid_request_error` |
| 未知の namespace | 404 | `invalid_request_error` |
| モデルがどの経路にも無い | 404 | `not_found_error` |
| 全経路が失敗 / upstream に届かない | 503 | `api_error` |
| upstream は応えたが応答が使えない (ストリームの形が想定外、大きすぎる、読み取りが途中で切れた) | 502 | `api_error` |
| gateway 自身かその設定の問題 | 500 | `api_error` |

### `POST /{ns}/v1/responses`

Responses API を話すクライアント (codex CLI) の受け口 (DR-0025)。本文は `model` 欄の alias 解決以外そのままで上流へ渡し、応答も無変換で流す。gateway が差し替えるのは認証だけ — クライアントの `Authorization` は落とし、経路の credential (`codex_oauth`) の token と `chatgpt-account-id` を載せる。

- 認証: namespace の設定に従う (クライアントが名乗る token は upstream へ渡らない)
- 選ばれるのは **Responses API へ出る経路 (`provider = "openai"`) だけ**。そのモデルにそういう経路が無ければ 404 (`no route for model ... can carry a responses request`)。同じモデルでも `/v1/messages` からなら通ることがあるので、「モデルが無い」とは別の文言にしてある
- prompt cache 戦略 (`[[ns.<name>.cache]]`) は当たらない。`cache_control` は Messages 形式の語彙で、この本文には置き場所が無い
- 知らせ (`/llm-gateway/events`) には `origin: "codex"` で出る
- 消費は `/llm-gateway/stats` と `/llm-gateway/usage` に、Messages 経由の分と同じように載る

#### codex CLI の設定

`~/.codex/config.toml` (または `CODEX_HOME/config.toml`) にカスタム provider を書いて向ける。`model_provider` / `model_providers` はプロジェクトの `.codex/config.toml` では効かないので、このユーザ単位のファイルに書く。`env_key` の中身は gateway が捨てるので、**namespace に `auth_token` を書いていなければ何でもよい** (書いてあるならその token を入れる)。

```toml
model = "gpt-5.6-sol"
model_provider = "llm-gateway"

[model_providers.llm-gateway]
name = "llm-gateway"
base_url = "http://127.0.0.1:8402/ns-personal/v1"
env_key = "LLM_GATEWAY_API_KEY"
wire_api = "responses"
```

provider の名前に `openai` / `ollama` / `lmstudio` は使えない (codex CLI が予約している)。

```bash
LLM_GATEWAY_API_KEY=dummy codex exec -m gpt-5.6-sol --skip-git-repo-check 'hi'
```

namespace が `jwt` なら、`env_key` の代わりに `[model_providers.<id>.auth]` の `command` で `llm-gateway auth token` を呼ばせる ([`auth`](#auth--jwt-の-namespace-の鍵と-token))。codex CLI はコマンドが標準出力に出した 1 行を `Authorization: Bearer` で送り、`refresh_interval_ms` (既定 5 分) ごとに呼び直す。Claude Code の `apiKeyHelper` と同じく、短寿命の token を取りに来る形になる。

```toml
model = "gpt-5.6-sol"
model_provider = "llm-gateway"

[model_providers.llm-gateway]
name = "llm-gateway"
base_url = "http://127.0.0.1:8402/ns-personal/v1"
wire_api = "responses"

[model_providers.llm-gateway.auth]
command = "llm-gateway"
args = ["auth", "token", "--ns", "personal", "--sub", "kawaz-mbp-codex"]
```

- `auth` の表は `env_key` / `experimental_bearer_token` / `requires_openai_auth` と同時に書けない
- `command` は `PATH` から探されるが、`args` はシェルを通らないので `~` は展開されない。既定 (`$XDG_CONFIG_HOME/llm-gateway/config.toml`) 以外の設定を読ませる時は `"--config", "<絶対パス>"` を足す
- token の寿命 (`--ttl`、既定 1 時間) は `refresh_interval_ms` より長くする。短いと、次の呼び直しまでに切れた token を送って 401 になる
- コマンドは `timeout_ms` (既定 5 秒) の内に終わる必要がある。`auth token` は手元のファイルを読んで署名するだけなので、daemon への問い合わせで待つことはない

codex CLI は `Session-Id` ヘッダを送るので、会話と経路の貼り付け (affinity) は Messages 経由と同じように効く。

### `POST /{ns}/v1/messages/count_tokens`

`/v1/messages` と同じ中継。トークン数の見積もりを upstream に問い合わせる。

```bash
curl -sS http://127.0.0.1:8402/v1/messages/count_tokens \
  -H 'content-type: application/json' \
  -d '{"model":"opus","messages":[{"role":"user","content":"hi"}]}'
```

### `GET /{ns}/v1/models`

その namespace から使えるモデルの一覧。クライアントのモデル選択に出る。見える内容は namespace の routing 設定によって変わる。

- 認証: namespace の設定に従う

```bash
curl -sS http://127.0.0.1:8402/ns-personal/v1/models
```

```json
{"object": "list", "data": [{"id": "claude-opus-5", "object": "model", "type": "model"}]}
```

`originator` か `User-Agent` で codex を名乗る相手 (codex CLI) には、同じ一覧を ChatGPT backend の形 (`{"models": […]}`) で返す。中身は backend の記述そのままで、並ぶのはこの namespace が見せるモデルだけ (DR-0025 §7)。

## パススルー (`/{ns}/{upstream}/{rest}`)

登録した上流へ、1 本を変えずに中継する (DR-0030 §2 / §4 / §5)。gateway が差し替えるのは認証だけで、クライアントの `Authorization` (載せ方がヘッダ指定なら、そのヘッダのクライアントの値も) を落として登録済みの秘密を載せる。method・その他のヘッダ・本文・状態コード・応答ヘッダ・応答本文 (SSE を含む) はそのまま流す。`Host` は上流のもの。

```toml
[upstreams."api.x.ai"]      # 名前。上流の FQDN を書く慣習で、任意のラベルも書ける
url = "https://api.x.ai"    # 起点。<rest> をそのまま連結する (path prefix を含めてよい)
secret = "xai"              # 固定の秘密の id (secrets/xai.json)
auth = "bearer"             # 載せ方: "bearer" (Authorization: Bearer) か { header = "x-api-key" }
allow = ["GET /v1/models", "POST /v1/chat/completions", "GET /v1/files/*"]

[secret_store]
type = "file"               # 既定の置き場: $XDG_STATE_HOME/llm-gateway/secrets/<id>.json
```

秘密のファイルは認証情報とは別の置き場に置く。最小の形は `{"type":"static","payload":{"value":"..."}}` で、`priority` / `disabled` は省略でき、省略したまま書き戻される。ファイルを書き換えると次のリクエストで読み直す (ファイルの版、DR-0010)。

- URL は `/ns-<ns>/<名前>/<rest>` で、必ず namespace の下。namespace のトークンは LLM 経路と同じく検査する
- **namespace は自分の allowlist (`[ns.<name>.allow]`、下記) に書いたものだけを中継する**。書かない namespace は何も通さない
- 名前に使えるのは英数字と `.` `_` `-` だけ。`v1` / `llm-gateway` / `llm` は予約名で、設定の読み込みで断る
- `allow` は `"METHOD パスのパターン"` (`*` は任意の並び)。照合するのは `<rest>` のパスだけで、クエリ文字列はそのまま上流へ渡す
- 上流で別のパスに読み替わりうる `<rest>` は、許可の照合より前に **404** で断る。空の段 (`//`)、`.` や `..` の段、`\`、段の中の符号化された `/` `\` `.` (`%2F` / `%5C` / `%2E`、大小どちらも) が対象。正規化はしないので、素のパスで送る。末尾の `/` は通す
- 上流の redirect (3xx) は**追わない**。`Location` も含めてそのままクライアントへ返すので、gateway が登録した行き先の外へ出ることはない
- 設定に無い行き先・当たるパスが無い: **404**。パスは当たるが method が違う: **405**。秘密が読めない・上流に届かない: **502**。前の 3 つでは上流へ何も送らない
- 中継 1 本ごとに `/llm-gateway/events` へ `passthrough` の知らせを流す (`ns` / `upstream` / `method` / クエリを除いた `path` / `status` / `duration_ms` / `secret`)。gateway 自身が断った時は `refused` に理由が載る: `unknown_upstream` / `unsafe_path` / `ns_allow` / `upstream_allow` / `secret` / `unreachable` / `rate_limited` / `ratelimit_unavailable` (上流が答えた時は状態コードに関わらず無い)。断った時の `status` はクライアントへ返した断りの状態コード (404 / 405 / 429 / 502 / 503)。日次集計には積まない

### 枠 (`[secrets.<id>] limits`)

gateway が秘密ごとに自分で数え、上流に断られる前に止める (DR-0030 §3)。枠は行き先でなく秘密の持ち物で、同じ秘密を使う 2 つの行き先は枠を共有する。

```toml
[secrets.xai]
limits = [
  { requests = 60,  per = "minute" },
  { requests = 1000, per = "hour" },
  { requests = 5000, per = "day", tz = "America/Los_Angeles" },
  { requests = 100000, per = "month", tz = "+09:00" },
]
```

- `per` は `"minute"` / `"hour"` / `"day"` / `"month"`。窓は固定窓。分と時は UTC の整数分 / 整数時で切り (`tz` を書くと断る)、数はメモリで持つので再起動すると 0 から数え直す
- 日と月は `tz` (IANA 名か `±HH:MM`、省略時は UTC) の現地 0 時で切る。DST の切替日は 23 / 25 時間で、上限は変えない。数は再起動を跨ぐ: 各 gateway は送る**前に**自分の数を `[ratelimit] dir` (既定 `$XDG_STATE_HOME/llm-gateway/ratelimit`) の下のファイルに書き、判定のたびに同じ置き場を使う全 gateway の分を足し合わせる
- 他の gateway の数が読めない、または自分の数を書けない時は **503** (`Retry-After: 60`) で断り、上流へは送らない。枠が埋まったと分かったわけではないので 429 にはしない。知らせには `refused: "ratelimit_unavailable"` が載る
- 同じ置き場を使う gateway が同時に数えると、日 / 月の枠を最大 (gateway の数 − 1) 本まで超えうる
- 各 gateway のファイル名は待ち受け先で、同じ待ち受け先の gateway は 2 つ同時に立たないので、1 つのファイルの書き手は常に 1 つで排他は要らない
- 窓の数は、その窓が終わってから 1 窓分以上たったところでファイルから消す。今の窓・直前の窓・先の窓は残すので、時計が前の日 / 月へ戻っても、その窓の数は残っている
- 宣言した枠は全部に空きが要る。1 つでも埋まれば断る。数えるのは gateway が送った時点で、上流の応答に関わらず 1 と数える。手前で断った要求 (allowlist、秘密が読めない) は数えない
- 埋まった時: **429** と `Retry-After` (埋まった窓のうち最も遅く空くものまでの秒) を返し、上流には送らない。知らせには `refused: "rate_limited"`、`bucket` (例: `minute`)、`retry_after_secs` が載る
- 枠のある秘密の応答には、最も詰まっている枠 (残りの割合が最も小さいもの) の `X-RateLimit-Limit` / `-Remaining` / `-Reset` を付ける。`-Reset` はその窓が終わるまでの秒。これは gateway 自身の値で、上流の同名ヘッダ (と `Retry-After`) は落とす。2 つの値を混ぜない

### namespace の allowlist (`[ns.<name>.allow]`)

```toml
[ns.app1.allow]
"api.x.ai" = ["GET /v1/models", "POST /v1/chat/completions"]
"api.example.com" = ["GET /v1/*"]
```

キーは `[upstreams.<name>]` の名前で、値は同じ `"METHOD パスのパターン"` の形。method は 1 つずつ書く (method に `*` は設定の読み込みで断る)。副作用のある method を意図して書かせるため。

2 つの allow は問いが違う: `[upstreams.<name>].allow` は「そのキーで gateway 経由に使ってよい endpoint」、`[ns.<name>.allow]` は「その namespace のトークンを持つ相手が使ってよいもの」。**両方が通したものだけ**が上流へ出る (namespace の側で行き先の側を広げることはできない)。先に見るのは namespace の側で、そこで断った要求は未登録の行き先と同じ 404 になるので、namespace から自分の allowlist の外にどんな行き先があるかは探れない。LLM 経路 (`/ns-<ns>/v1/...`) には効かない。

```bash
curl -sS http://127.0.0.1:8402/ns-personal/api.x.ai/v1/models -H 'authorization: Bearer <namespace のトークン>'
```

## 運用系

`/llm-gateway/` の下にまとめてあるのは、upstream の API 名と衝突させないため (DR-0006)。会話・認証情報・使用量を読む口と keepalive を止める口は、`[callers.<name>]` を 1 つでも書くと呼び手の署名を求める。残りは手前で引いた境界を信頼する ([呼び手の署名](#呼び手の署名-callersname))。同じ口は運用者向けに Unix socket でも出していて、そちらは署名を求めない ([運用系の socket](#運用系の-socket-server-unix))。

**時刻の欄は数値 1 つで、単位は Unix ミリ秒**。同じ瞬間を 2 通りの形で並べないので、人が読む形へは受け取った側で直す。名前に単位が入っている欄 (`window_seconds` / `cache_ttl_secs`) だけが**長さ**で、こちらは秒。

### 呼び手の署名 (`[callers.<name>]`)

呼び手は request ごとに自分の短命の Ed25519 鍵で署名し、gateway は呼び手が JWKS として公開している公開鍵で確かめる (DR-0043)。秘密は共有しない: gateway に教えるのは呼び手の JWKS の置き場だけで、呼び手は鍵を JWKS から外せば失効させられる。

| 署名を求める | 求めない |
| --- | --- |
| `GET /llm-gateway/sessions`<br>`GET /llm-gateway/sessions/{session_id}`<br>`GET /llm-gateway/usage`<br>`GET /llm-gateway/status`<br>`GET /llm-gateway/stats`<br>`GET /llm-gateway/events`<br>`POST /llm-gateway/keepalive/pause` | `GET /llm-gateway/healthz`<br>`GET /llm-gateway/version`<br>`GET /llm-gateway/self`<br>`GET /llm-gateway/login`<br>`GET /llm-gateway/login/{name}/start`<br>`POST /llm-gateway/login/{name}` |

- **`[callers.<name>]` が 1 つでもあれば**、左の列の口は正しい token の無い request を断る (`Authorization` が無いものも)。署名の無い request を通す設定は無い
- **`[callers]` が無ければ**何も確かめず、`Authorization` も読まない。右の列と同じく手前の境界 (tailnet、リバースプロキシ) を信頼する
- 右の列を問うのは、呼び手の鍵を持たない監督者 (`daemon status` が `/self` と `/version` を読み、`restart` が `/healthz` を待つ) と、署名できないブラウザ (`login`)。リバースプロキシで信頼できる網の外へ出すなら、外の呼び手が読む左の列の口だけを出し、右の列は内側に留める

```toml
[callers.ccmsg]
jwks_url = "https://ccmsg.example/.well-known/jwks.json"   # 必須。呼び手が公開鍵を出している置き場
iss = "ccmsg"                                              # 省略可。省略時は表の名前
```

- `jwks_url` は `https://` で、userinfo も fragment も持たない
- `iss` は token の `iss` と完全一致で比べ、どの呼び手の鍵で確かめるかを決める: ある呼び手の `iss` を名乗った token は、その呼び手の鍵だけで確かめる
- `llm-gateway check` が断るのは、`jwks_url` が https の URL でない・userinfo か fragment を持つ、`iss` が空、`iss` が同じ呼び手が 2 つある、`jwks_url` が同じ呼び手が 2 つある (片方の鍵でもう片方を名乗れてしまう)、呼び手の名前が英数字と `.` / `_` / `-` 以外を含む (または `.` で始まる) 時。`jwks_url` へは取りに行かない。取れない URL は、走り出した台のログで分かる
- `[callers]` は `daemon reload` で変えられる: 増えた呼び手の鍵を取り、消えた呼び手の鍵を捨て、空にすれば確かめるのをやめる
- `[callers]` を知らない版の台は設定全体を断る。stable と unstable が同じファイルを読むなら、両方が `[callers]` を知る版で走ってから書く

#### token の作り方

呼び手は request ごとに署名し (token を使い回さない)、Bearer で送る:

```
GET /llm-gateway/sessions/0f3c6d1a-… HTTP/1.1
Authorization: Bearer <compact JWS>

header:  {"alg": "EdDSA", "kid": "<kid>", "typ": "request+jwt"}
claims:  {"iss": "ccmsg", "aud": "GET /llm-gateway/sessions/0f3c6d1a-…", "iat": 1785600000, "exp": 1785600010, "jti": "<任意>"}
```

| 欄 | 入れるもの |
| --- | --- |
| `alg` | `EdDSA` か `Ed25519`。JWKS の JWK が `alg` を持つなら同じ値 |
| `kid` | 呼び手の JWKS にある、署名した鍵の `kid` |
| `typ` | `request+jwt` (大文字小文字は問わず、`application/request+jwt` も合う)。namespace の token (`JWT`) はここを通らない |
| `iss` | 呼び手の `iss` (`[callers.<name>] iss`、無ければ表の名前) |
| `aud` | 送る method (HEAD の request なら `HEAD`)、空白 1 つ、**request line に載る path そのもの**: percent-encode されたまま、scheme・host・query を含めない。`GET /llm-gateway/sessions?ns=personal` なら `GET /llm-gateway/sessions`、会話の id `a b` を `/llm-gateway/sessions/a%20b` で送るなら `GET /llm-gateway/sessions/a%20b` |
| `iat` | 署名した時刻 (Unix 秒) |
| `exp` | `iat` + 10 |
| `jti` | 任意。付けるなら request ごとに新しい文字列。`exp` までに同じ `jti` が来たら断る |

gateway が時刻について見るのは `now < exp` と `0 ≤ exp − iat ≤ 10` の 2 つだけ。時計のずれの猶予は無く、`iat` が未来でも断らず、`nbf` は読まない。両側の時計は OS の時刻同期に任せる。query と body は署名で覆わない。手前のリバースプロキシは path を変えずに通すこと (書き換えた path は `aud` と合わなくなる)。

`events` は繋ぐ時の request だけを確かめる。繋がった stream は確かめ直さず、token の `exp` を過ぎても流れ続ける。ブラウザの `EventSource` は header を付けられないので、`[callers]` のある台の `events` は開けない。

```bash
curl -sS https://gateway.example/llm-gateway/sessions -H "Authorization: Bearer $TOKEN"   # $TOKEN は "GET /llm-gateway/sessions" 宛てに 10 秒以内に署名したもの
```

断った応答は namespace の認証と同じ JSON のエラーで、`message` は status ごとの固定文。どの検査で落ちたかは応答に出さず、台のログに警告として残す (`refused an operations caller` に method、path、token が名乗った `iss`、理由を添える)。

| status | 意味 | 呼び手がすること |
| --- | --- | --- |
| 401 | `Authorization` が無いか `Bearer` 以外の方式 (`Basic` 等)、未知の `kid`、署名が合わない、期限切れ、`jti` の使い回し、gateway が鍵を信じられなくなった | `iat` / `exp` を新しくして署名し直し、送り直す |
| 400 | Bearer の token が読めないか `crit` を持つ、`alg` / `typ` / `kid` / `iss` / `aud` / `iat` / `exp` が無いかこの request と合わない (`exp − iat` が 0〜10 の外を含む)、`jti` が文字列でない | 同じものを送り直しても通らない。token の作り方を直す |

`WWW-Authenticate` は RFC 6750 のとおり: Bearer の token の無い request (`Authorization` が無い、`Basic` 等の別の方式) には `Bearer realm="llm-gateway"`、それ以外の 401 には `Bearer realm="llm-gateway", error="invalid_token"`、400 には `Bearer realm="llm-gateway", error="invalid_request"` を付ける。

```json
{"type":"error","error":{"type":"authentication_error","message":"caller authentication failed; sign the request again"}}
```

#### 呼び手の鍵

- 台は起動時 (と `daemon reload` で呼び手が増えた時) に全呼び手の `jwks_url` を取る。取れなくても台は止まらず、ログに残して最初の request で取り直す
- token の `kid` が手元の鍵に無ければ、その呼び手の `jwks_url` を取り直してもう 1 度確かめる。この取り直しは URL ごとに 30 秒に 1 回までで、その間に来た token は 401 になり、次の取り直しの後に送り直せば通る。新しい鍵は JWKS に載せてから署名に使う
- これとは別に、全呼び手を 10 分ごとに取り直す
- 取れたら呼び手の鍵を丸ごと置き換える (載らなくなった `kid` は通らなくなる)。取れなければ前の鍵を保ち、最後に取れてから 66 分までは信じる。過ぎるとその呼び手の token は全部 401 になり、そうした request のたびに取り直しを試みる (30 秒の間隔は同じ)
- 取り込むのは `kty: "OKP"`、`crv: "Ed25519"`、`use: "sig"` (あれば)、`alg` が `Ed25519` / `EdDSA` (あれば) の鍵だけで、合わない鍵は警告を出して飛ばす。同じ `kid` が 2 つある鍵も飛ばす。取得は redirect を追わず、5 秒で諦め、64 KiB までしか読まず、その場では再試行しない
- 来た `jti` は台ごとにメモリで `exp` まで覚える (stable と unstable で共有せず、再起動で忘れる)。65,536 件を超えると、照合はするが記録はしない

### 運用系の socket (`[server] unix`)

台は `[server] listen` とは別に、同じ口を Unix domain socket でも出す。運用者が読むのはこちらで、CLI (`usage`、`stats`、`upstream status`) と手で叩く `curl` が使う。`[callers]` を書いた台でも socket の口は呼び手の署名を求めず、繋いでよい相手は socket 自体が決める (DR-0043)。

```toml
[server]
listen = "127.0.0.1:11301"
unix = "~/.local/state/llm-gateway/daemon/http/unstable.sock"   # 省略可。台 `unstable` の既定はこの path
```

- 既定では台ごとに `$XDG_STATE_HOME/llm-gateway/daemon/http/<unit>.sock` を開く (制御口の隣で、台の名前が付く)。同じ土台の設定から 2 台を走らせても 1 つの socket を取り合わない
- socket ファイルは 0600 で、繋いできたプロセスが台と同じユーザで動いている時だけ受ける (macOS は `getpeereid`、Linux は `SO_PEERCRED`)。それ以外は HTTP を話す前に切る。親ディレクトリが無ければ 0700 で作り、既にあるディレクトリの権限は変えないが、台のユーザのもので group / other が書き込めない (sticky でも不可) ディレクトリでなければ socket を開かない — 他のユーザが socket を偽物に差し替え、CLI がそれを信じてしまうため
- socket を開いている間、台は隣の `<path>.lock` を握る (台が止まってもファイルは残す)。同じ path を指した 2 台目は lock を取れず、socket を開かない
- 起動時、落ちた台が残した socket は片付ける。誰かがまだ待っている socket と、socket でないファイルは消さずに socket を開かない (台は理由をログに残し、TCP の口は動かし続ける)。台が止まると socket ファイルは消える
- `llm-gateway check` は、`unix` が絶対パスでないと断る (台と CLI は別のディレクトリで動く)。既定の path は台の名前で決まるので、`daemon add` が同じ規則で見る
- ディレクトリの深さは問わない。台と CLI は、Unix socket の path の上限 (macOS は 103 バイト、Linux は 107 バイト) を超える path にも socket を開いて繋ぐ。CLI は fork せずに繋ぐので、届かないのは珍しい環境 (`$TMPDIR` にも `/tmp` にも書けない sandbox で、Linux なら `/proc` も無い) だけで、その時は `File name too long` で断るので path を短くする。ただし `curl --unix-socket` はこの上限を超える path を断る (`Unix socket path too long`)。その時は socket のディレクトリに入って名前だけを渡す (下の例の 2 つ目)
- `unix` は台の起動時に読む。変えたら `daemon restart`
- **socket をリバースプロキシで外へ出さない。** 外の呼び手は TCP の口を読み、そちらは `[callers]` を書けば署名を求める

```bash
SOCK=${XDG_STATE_HOME:-~/.local/state}/llm-gateway/daemon/http/unstable.sock
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/sessions
# path が長くて curl が断る時
(cd "$(dirname "$SOCK")" && curl -sS --unix-socket "$(basename "$SOCK")" http://localhost/llm-gateway/sessions)
```

同じ request を TCP で送る (`curl -sS http://127.0.0.1:8402/llm-gateway/sessions`) なら、`[callers]` のある台では呼び手の鍵で署名した `-H "Authorization: Bearer $TOKEN"` が要る ([token の作り方](#token-の作り方))。

### `GET /llm-gateway/healthz`

生きているかだけを返す。credential にも upstream にも触らない。前段のロードバランサが数秒ごとに叩く前提。

```bash
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/healthz   # => ok
```

### `GET /llm-gateway/version`

**このプロセスが載せている版**を返す (`{"version": "0.44.0"}`)。ディスクに置かれた binary の版ではない。2 つを並べれば「入れ替えたのに上げ直していない」が分かる — `llm-gateway version` がやっているのはそれである。

```bash
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/version   # => {"version":"0.44.0"}
```

### `GET /llm-gateway/self`

**走っているこのプロセスの状態**を返す。版と、起動の印 (`boot`、起動時刻の Unix ミリ秒。再起動で変わる) と、見る側が追いつけずに落とした知らせ (`/llm-gateway/events` と webhook) の数 (起動からの累積)。`events.dropped` は 0 でも出る。一時ダンプ (`dump`) の系列が動いている間だけ、`dump` に系列ごとの `{dump_id, ns, expires_at, bytes_written}` が並ぶ (置き場は載せない)。`daemon status` の各行はここから埋める。

```bash
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/self   # => {"version":"0.51.1","boot":1785320000000,"events":{"dropped":0}}
```

### `GET /llm-gateway/usage`

経路 (`[routes.<name>]`) ごとの利用状況 (DR-0007)。`credentials` に経路 1 本につき 1 件が経路の名前の昇順で並び、`name` は経路の名前 (認証情報の名前ではない)、`type` はその経路が使う認証情報の `type` (認証情報を持たない経路は `none`)。同じ認証情報を使う経路が 2 本あれば 2 件になる。出すのは使用率・リセット時刻・締め出しの状態だけで、token も organization id も出さない。

| パラメータ | 既定 | 意味 |
| --- | --- | --- |
| `refresh` | なし | `true` / `1` のときだけ能動プローブに入る |

既定では転送に便乗して読んだ分しか出さない。**usage の確認自体が usage を消費する** 構図を避けるため。`?refresh=true` を付けると枠を聞ける経路に最小のリクエストを 1 本ずつ投げて読み直し、その消費量を `probe` に残す。

```bash
curl -sS --unix-socket "$SOCK" 'http://localhost/llm-gateway/usage?refresh=true'
```

```json
{
  "generated_at": 1785326400000,
  "probe": {"requests": 2, "model": "claude-haiku-4-5", "input_tokens": 18, "output_tokens": 1},
  "credentials": [
    {
      "name": "claude-personal",
      "type": "claude_oauth",
      "support": "observed",
      "auth": {
        "status": "relogin_required",
        "reason": "log in again",
        "login_path": "/llm-gateway/login/personal/start",
        "observed_at": 1785326390000
      },
      "snapshot": {
        "observed_at": 1785326390000,
        "5h": {"utilization": 0.71, "status": "allowed", "reset": 1785340800000, "window_seconds": 18000},
        "7d": {"utilization": 0.34, "status": "allowed"}
      }
    }
  ]
}
```

`denials` は gateway が現在控えている締め出しと、その理由・範囲 (DR-0020)。`limits` は枠照会 API から聞いた枠で、応答ヘッダ由来の `snapshot` とは別物として持つ (同じ枠を指すとは限らない)。値が取れない欄は出力ごと省かれる。`auth` は経路が使う認証情報の状態。`claude_oauth` の `auth.status` が `relogin_required` のときは、`auth.login_path` に Web login ページの相対パスが入る (パスに入るのは認証情報の名前で、経路の名前ではない)。組織ごと OAuth の利用を断られているときは `org_not_allowed` で、ログイン自体は生きているので `login_path` は付かない。断りの応答は理由を持たないので、締め出しが付いた時に 1 度だけ上流 (Claude の `/api/oauth/profile`) にサブスクリプションの状態を聞き、聞けたら `auth.subscription_status` に上流の語のまま入れる (例: `past_due` は支払いが滞っている)。`past_due` なら `auth.hint` は未払いの請求を払う先を示し、聞けなかった時やそれ以外の値では原因の推定 (サブスクリプションの停止はその一例) が入る。聞くかどうかで締め出しの長さは変わらない。

### `GET /llm-gateway/status`

設定した upstream サービスの公式状態と実測状態 (DR-0021)。

| パラメータ | 既定 | 意味 |
| --- | --- | --- |
| `refresh` | なし | `true` / `1` のとき公式ソースを取り直してから返す |

```bash
curl -sS --unix-socket "$SOCK" 'http://localhost/llm-gateway/status?refresh=true'
```

```json
{
  "schema_version": 2,
  "generated_at": 1785326400000,
  "overall": {"severity": "warning", "service_counts": {"ok": 1, "warning": 1, "critical": 0, "unknown": 0}},
  "services": [
    {
      "id": "anthropic",
      "name": "Anthropic",
      "severity": "ok",
      "routes": ["claude-personal"],
      "official": {
        "state": "operational",
        "source": "statuspage_v2",
        "source_url": "https://status.anthropic.com/",
        "observed_at": 1785326100000,
        "stale": false,
        "components": [{"id": "c1", "name": "Claude API", "state": "operational"}],
        "incidents": []
      },
      "observed": {"state": "reachable", "observed_at": 1785326390000, "expires_at": 1785326690000, "last_success_at": 1785326390000}
    },
    {
      "id": "openai",
      "name": "OpenAI",
      "severity": "warning",
      "routes": ["codex"],
      "official": {
        "state": "degraded",
        "source": "statuspage_v2",
        "source_url": "https://status.openai.com/",
        "observed_at": 1785326100000,
        "stale": false,
        "components": [{"id": "c2", "name": "Chat Completions", "state": "operational"}, {"id": "c3", "name": "Codex", "state": "degraded"}],
        "incidents": [
          {
            "id": "01K1EXAMPLE",
            "name": "Elevated error rates",
            "state": "investigating",
            "impact": "minor",
            "created_at": 1785325800000,
            "updated_at": 1785326000000,
            "latest_update": "We are investigating elevated error rates.",
            "scope": "page"
          }
        ]
      },
      "observed": {"state": "unknown", "observed_at": null, "expires_at": null, "last_success_at": null}
    }
  ]
}
```

`official` は公式ステータスページ由来、`observed` はこの gateway 自身が転送で観測した成否。両方を並べるのは、公式が operational でも実際には通っていない (あるいはその逆の) 場面を見分けるため。

- `official.source` は source の種類: `statuspage_v2` (ステータスページを取りに行く)、`link` (ページの URL を `source_url` に出すだけで、`state` は `unknown`)、`none` (source を持たない経路。`source_url` は空文字列)
- `official.incidents` は進行中の障害。`url` は障害の個別ページで、ステータスページが障害ごとの URL を載せていなければ欄ごと出ない (gateway は URL を組み立てない)。`created_at` / `updated_at` も、ステータスページの時刻が読めなければ欄ごと出ない。`scope` はどのコンポーネントにも紐づかない (ページ全体の) 障害で `page` になり、それ以外では欄ごと出ない
- 取りに行って失敗した時は `official.error` に理由が載り、`state` と `incidents` は最後に取れた値のまま残る
- `observed.state` は `reachable` (直近の観測が成功)、`failing` (直近の観測が失敗)、`unknown` (観測が無いか、`[status]` の観測の寿命を過ぎた)
- `observed.observed_at` / `expires_at` / `last_success_at` は欄として常に出て、無ければ `null`。`expires_at` はその観測を現在状態として扱わなくなる時刻 (`observed_at` に観測の寿命を足したもの)。`last_failure` (最後に観測した失敗) だけは、無ければ欄ごと出ない

### `GET /llm-gateway/stats`

使用量の日次集計 (DR-0011、DR-0029)。日 × credential × モデルのトークン数と、単価表がある分の USD 換算を返す。モデルの行には出した側 (`main` / `sub` / `oneshot` / `codex` / `keepalive` / `unknown`) ごとの内訳が付く — 行そのものは内訳の和。何を書いたかは残していない。

| パラメータ | 既定 | 意味 |
| --- | --- | --- |
| `days` | `7` | 直近 N 日に絞る。`0` で全期間 |

既定を 7 日にするのは、全期間を返すと日が経つほど応答が伸びるため。数字として読めない値を渡すと 400 を返す。

```bash
curl -sS --unix-socket "$SOCK" 'http://localhost/llm-gateway/stats?days=3'
```

```json
{
  "generated_at": 1785326400000,
  "days": {
    "2026-07-29": {
      "credentials": {
        "personal": {
          "claude-opus-5": {
            "requests": 12,
            "tokens": {"input": 1200, "output": 340, "input.cache_read": 8800},
            "usd": 0.42,
            "input_basis": "fresh",
            "origins": {
              "keepalive": {
                "requests": 2,
                "tokens": {"input": 200, "output": 40, "input.cache_read": 4800},
                "usd": 0.12,
                "input_basis": "fresh"
              },
              "main": {
                "requests": 10,
                "tokens": {"input": 1000, "output": 300, "input.cache_read": 4000},
                "usd": 0.30,
                "input_basis": "fresh"
              }
            }
          }
        }
      },
      "total_usd": 0.42
    }
  },
  "total_usd": 1.13
}
```

`total_usd` は単価表にあるモデルの分だけを足す。1 行も出せなければ欄ごと省く (出ている数字が全体の額に見えないようにするため)。

`input` は cache を読み書きしなかった入力だけを数える (`input_basis: "fresh"`)。cache の読み出し・書き込みはそれぞれの数 (`input.cache_read` / `input.cache_creation`) にある。upstream によっては `input` を cache 分込みの総数で返すため、ファイルには upstream の数のまま積み、gateway が答えるときに cache 分を引いて揃える。引く相手は USD の計算と同じ単価表の内訳の宣言。単価表に無いモデルは揃えられないので、`input` を積んだ数のまま出し `input_basis: "as_recorded"` を付ける (cache 分を含むことがある)。`llm-gateway stats` ではその欄と、それを足し込んだ合計の欄に `*` が付き、表の下に脚注が出る。

単価が 1 本ごとの prompt の長さで変わるモデル (Haiku 5.5 は prompt が 100,000 トークンを超えた 1 本が全区分 5 倍、OpenAI の gpt-6 / gpt-5.6 系は 272,000 トークンを超えた 1 本が全区分 Long の単価) では、超えた 1 本の分が行と素性の内訳に `long_context` として載る (行の数の内数。形は `{"tokens": {...}}` で、`input` は行と同じく cache でない入力)。USD はこの内数を高い側の単価で、残りを通常の単価で出す。prompt の長さは input + cache read + cache write で、ちょうどしきい値の 1 本は通常の単価。判定は gateway が 1 本を積むときに行い、どちらの側に積んだかはファイルに残る (単価の改定は過去日にも遡って効くが、しきい値の改定と、単価表に行が無かった頃に積んだ分は遡らない)。1 本も超えていなければ欄は出ない。

#### 枠の利用率の推移 (ファイル)

日次集計と同じ `[stats] dir` の下の `usage-history/<YYYY-MM-DD>.<書き手>.jsonl` に、枠 (応答ヘッダの `5h` / `7d` の窓、枠照会 API が返すモデル別の枠など) の利用率が動くたびに 1 行が追記される (DR-0044)。HTTP の口は無く、ファイルを直接読む。日付は観測時刻の地方時、書き手は待ち受け先で、書くのは日次集計と同じ 60 秒の保存の周回と終了時。古い日のファイルは消さない (手で消してもよい)。

```json
{"observed_at":1785326460000,"credential":"claude-a","change":"step","source":"headers","window":"7d","utilization":0.31,"status":"allowed","reset":1785888000000,"window_seconds":604800,"from":0.30,"since":1785326400000,"tokens":{"claude-opus-5":{"requests":4,"tokens":{"input":120,"input.cache_read":480000,"output":3100}}}}
```

- `change`: `start` (このプロセスがその枠を初めて見た起点)、`step` (利用率が上がった)、`rollover` (窓が切り替わったか値が下がった。起点を置き直す)。値が変わらない観測は行にならない
- `source`: `headers` は応答ヘッダの窓で、欄は `usage` の `snapshot` の窓と同じ (`window` が欄名、値は `utilization` 0.0〜1.0)。`quota_api` は枠照会 API の枠で、欄は `usage` の `limits[]` の 1 件と同じ (値は `percent` 0〜100)。両者は同じ周期でも別の物差し
- `step` の `from` は前の行の値、`since` は前の行の時刻、`tokens` はその間にこのプロセスがその credential で流した量 (モデル → 本数と区分ごとのトークン、区分と数え方は日次集計のファイルと同じ)
- 数えられるのはこのプロセスが流した分だけ。stable / unstable のように同じ credential を使う兄弟の分はそれぞれのファイルにあり、gateway を通らない利用 (別のマシン、Web) はどこにも無い

モデル別の枠 (Fable の週枠など) は応答ヘッダに出ないので、gateway は枠照会 API (Claude の `/api/oauth/usage`、Codex の `wham/usage`) を周期ごとに聞いてその行を残す。聞くのは前の周期で聞けてから、このプロセスが 1 本でも流した credential だけで、照会はトークンを使わない。答えは推移と `usage` の `snapshot` (使える窓が無い経路だけ) に入り、締め出しには使わない。聞けなければ次の周期で聞き直し、失敗が続けば 1 時間まで間を空け、429 を受けたら 1 時間控える。

```toml
[stats]
quota_poll_interval = "5m"   # 聞く周期 (既定 5m)。0 で聞かない。それ以外は 1m 以上
```

### `GET /llm-gateway/events`

転送のたびに起きたことを SSE で流し続ける (DR-0012)。届くのは**繋いだ後**に起きた分だけで、過去には遡らない。見ている側が遅れて取りこぼしても gateway は詰まらない (落として先へ進む。落とした数は `/llm-gateway/self` に出る)。20 秒ごとに keep-alive を送る。

`Access-Control-Allow-Origin: *` を付けているので、`[callers]` の無い台ならブラウザから直接開いて様子を見られる (ブラウザは署名を付けられない、[呼び手の署名](#呼び手の署名-callersname))。本文もトークン数も流さない。

```bash
curl -sSN --unix-socket "$SOCK" http://localhost/llm-gateway/events
```

```
event: request
id: 42
data: {"ts":1785326400000,"seq":42,"boot":1785320000000,"session_id":"s-1","ns":"default","model":"claude-opus-5","credential":"personal","status":200,"prefix":"3f9a1c02","origin":"main","cache_ttl_secs":3600,"cache_expires_at":1785330000000}
```

`seq` は **gateway 全体の通し番号**で、起動から 1 ずつ増える (最初の 1 件が 1)。`request` / `response` / `cache_expired` / `passthrough` の種類をまたいで同じ列を数えるので、どの見物人も同じ知らせを同じ番号で受け取る。SSE の `id:` にも同じ値が載る。前に受けた `seq` + 1 でない番号が来たら間が欠けている (落とした数は `/llm-gateway/self` の `events.dropped`、どこが欠けたかは `seq` の飛び)。gateway は履歴を持たないので、再接続時の `Last-Event-ID` は読まず、送り直さない。`boot` は起動の印 (Unix ミリ秒、`/llm-gateway/self` の `boot` と同じ値) で、変わったら `seq` が 1 から振り直されたと読む (欠落ではない)。webhook の各件も同じ 2 欄を持つ。

`jwt` で認証する namespace では、`request` / `response` / `passthrough` の知らせの `boot` の直後に `subject` (token の `sub`) と `kid` も載る (例: `{"ts":…,"seq":42,"boot":…,"subject":"kawaz-mbp","kid":"claude-mbp-2026-09","session_id":"s-1",…}`)。それ以外の namespace では 2 欄とも出ない。namespace の認証で断った要求は知らせに出さない。

Claude Code の subagent が出した 1 本には、`session_id` の直後に `agent_id` (リクエストヘッダ `x-claude-code-agent-id` の値) が載る。subagent は main と同じ `session_id` を名乗るので、同じ会話のどの agent の 1 本かはこの欄で分かれる。main の 1 本と名乗らないクライアントでは欄ごと出ない。`response` の知らせにも同じ値が載る。

`prefix` は system prompt の先頭ブロックのハッシュ (8 桁) で、同じ会話系列かを見分ける印。取れなければ欄ごと出ない。`origin` はその 1 本を出した側 (`main` / `sub` / `oneshot` / `unknown`、Responses 形式で受けた 1 本は `codex`、gateway 自身の送り直しは `keepalive`)。受けた形から読むので送り先の経路には依らず、Messages 形式を openai 経路へ送っても `main` / `sub` になる。`cache_ttl_secs` は**この 1 本が残すプレフィックスの寿命** (秒) で、効かせた戦略から決まり、本文に触らない場合は送った `cache_control` を読む (`ttl:"1h"` があれば 3600、無ければ 300)。`cache_expires_at` はその時刻。ブレークポイントの無い 1 本では 2 つとも欄ごと出ない。upstream に断られた試行 (2xx 以外) も cache を置いていないので寿命を約束せず、2 つとも以下の `cache_*` も出ない。経路選定で外した経路がある場合は `skipped` に credential と理由が並ぶ。`thinking_as_text` は account / model を跨いだ会話の thinking を text にして送った 1 本に、`thinking_dropped_by_switch` は `stay` / `drop_thinking` で跨いだ会話を本文のまま送った 1 本 (履歴の thinking が API に捨てられる見込み) に `true` で付き、当てはまらない 1 本では欄ごと出ない ([account / model を跨ぐ session の thinking](#account--model-を跨ぐ-session-の-thinking-account_bound_thinking--on_thinking_crossing))。`safeguards_dropped` は、クライアントが送った `safeguards` (Claude Code が auto mode の判定を server に頼む欄) を答えた経路が上流へ渡せなかった 1 本 (openai 経路) に `true` で付き、当てはまらない 1 本では欄ごと出ない。その応答には判定の結果 (`safeguard_results`) が載らず、Claude Code はそれを受けてプロセスが終わるまで main も subagent も server に判定を頼まなくなる (`/status` の Auto mode server が Disabled になる)。gateway は結果を作らない (作れば安全判定の偽装になる)。同じ 1 本で、落とした欄の一覧と会話・agent・モデル・経路を載せた警告がログに出る。`low_priority` はクライアントが低優先度で送った 1 本 (Claude Code の `/low-priority`) に `true` で付き、当てはまらない 1 本では欄ごと出ない。この 1 本は 429 / 529 でも次の経路へ回らないので、断りが並んでも経路が尽きたとは限らない ([Claude Code の `/low-priority`](#claude-code-の-low-priority-anthropic-usage-limit-slow))。

`keepalive` 戦略で繋ぐ 1 本には、送り直しの連鎖の姿が付く (繋ぐ対象でなければ欄ごと出ない)。控えが置かれるのは応答を読み切った後だが、この欄は**その 1 本目から**出る — 見立ては送る時点の値だけで決まるため。cache に乗らずに終わった 1 本では、直後の `cache_expired` がその約束を取り消す:

| 欄 | 意味 |
|---|---|
| `cache_since` | 連鎖の起点 = この系列で最後に来た実リクエストの時刻 |
| `next_keepalive_at` | 次の送り直しの予定時刻 (もう送らないなら欄ごと出ない) |
| `cache_count` | この 1 本が連鎖の何番目か (実リクエスト = 0、k 回目の送り直し = k) |
| `cache_until` | **送り直しで継ぎ足せる終わり** = 最後の 1 本が置く cache が消える時刻 |
| `cache_until_count` | 連鎖で送る総数 |
| `cache_breakeven_until` / `cache_breakeven_count` | 損益分岐時間まで繋いだ場合の終わりと本数 (単価が分からないモデルでは出ない) |

`cache_expires_at` が「この 1 本が置いた cache がいつ消えるか」なのに対して、`cache_until` は「最後に送る 1 本が置く cache がいつ消えるか」。送り直しは 55 分刻みで、`keepalive_horizon` を跨いだ 1 本が最後になる。送れなかった場合はここより早く切れるので、見る側は最新の 1 通で上書きする。

応答本文が閉じたら、終わり方を載せた 2 通目が流れる。

```
event: response
id: 43
data: {"type":"response","ts":1785326412000,"seq":43,"boot":1785320000000,"request_ts":1785326400000,"session_id":"s-1","prefix":"3f9a1c02","ns":"default","model":"claude-opus-5","credential":"personal","origin":"main","status":200,"stop_reason":"end_turn","aborted":false,"cache":"hit"}
```

`request_ts` は対応する `request` の `ts` で、同じ会話で何本も走っていても 1 対 1 に結べる。素性 (`session_id` / `agent_id` / `prefix` / `ns` / `model` / `credential` / `origin` / `status`) は `request` と同じ値が載る。`stop_reason` は upstream が言った終わり方をそのまま写したもの (`end_turn` / `tool_use` / `max_tokens` …) で、`end_turn` ならそのクライアントは入力待ちに戻っている。`aborted` は本文が最後まで流れなかったか (クライアントが Esc で切った場合がこれ) で、**常に** 出る。切れた 1 本に終わり方は載らないので、`stop_reason` は欄ごと出ない。

`cache` は、この 1 本で prompt cache が実際にどう働いたか。`hit` (置いてあった cache が効いた) / `written` (繋ぐものが無く全量を書いた) / `partial` (一部が効いて残りを書き足した) / `none` (cache を使わなかった) / `unknown` (usage を読めなかった) の 1 語で、**常に**出る。`request` の `cache_expires_at` は送る前の見込みなので、実際に効いたかはこの語で上書きする。トークン数は載らない。

流れるのは**会話の口 (`/v1/messages`) への 1 本だけ**。トークンを数える口 (`/v1/messages/count_tokens`) は転送ではあっても会話ではないので流れない。会話の口へ来た 1 本は、本文が 1 バイトも届かないうちに切られても流れる (`aborted: true`)。`stop_reason` にあたる 1 語を持たない方言 (OpenAI) では欄ごと出ない。

寿命を約束した知らせ (`cache_expires_at` を出す `request`) には、その約束の名前 `cache_notice` が載る。リクエストごとに新しく振る 22 文字。約束した寿命が果たされずに終わったとき (機械のサスペンドや停止を跨いで cache が先に消えたとき) は、その名前を名指しで取り消す 1 通が流れる。

```
event: cache_expired
id: 57
data: {"type":"cache_expired","ts":1785330001000,"seq":57,"boot":1785320000000,"session_id":"s-1","prefix":"3f9a1c02","of":"kUu1xR4-tQ9nSp2Zc0dBvA"}
```

受け取る側は (会話, 系列) ごとに最後の `cache_notice` を覚えておき、`of` がそれと一致したときだけ残りを 0 にする。一致しなければ何もしない — その約束は既に新しいもので置き換わっている (同じ系列を複数の gateway が見ていても、各 gateway は自分の約束にしか名前を振らないので取り違えない)。控え続ける期間 (`keepalive_horizon`) が終わっただけでは流れない。継ぎ足すのをやめるだけで、最後に送った 1 本が置いた cache は `cache_until` まで生きているため。

同じ内容を待たずに受け取りたい相手 (別ホストの ccmsg 等) には、`[webhook]` に受け口の根を書くと gateway 側から POST で届く。`base_url` (1 つ) と `base_urls` (複数) の両方が書け、**書いた全部へ同じ知らせを流す** — どの受け口宛かは gateway が選ばない。会話の id は世界で一意なので、受け取った側が自分の知らない会話を捨てればよい (DR-0012)。1 つが落ちていても他への配達は止まらない。

```toml
[webhook]
base_url = "http://127.0.0.1:7777"
base_urls = ["http://192.168.1.5:7777", "http://192.168.1.6:7777"]
```

### `GET /llm-gateway/sessions/{session_id}`

1 つの会話の cache / keepalive の状態を返す (DR-0042)。中身は gateway がその会話について持っている控え ([keepalive の運用](#keepalive-の運用)) と、その会話が使う経路に付いている上限の印の写し。`{session_id}` は Claude Code が `X-Claude-Code-Session-Id` に載せる会話の id で、path には percent-encode して置く (署名する呼び手は encode した path を `aud` に入れる)。問われた時点での判定はしない — 期限が過ぎたか・経路が使えるかは gateway が送る直前に決める。時刻は受け取った側で壁時計と比べる。

```bash
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/sessions/0f3c6d1a-…
```

```json
{"session_id":"0f3c6d1a-…","series":[
  {"prefix":"2cf24dba","ns":"personal","model":"claude-fable-5-1","route":"claude-main",
   "cache_notice":"kUu1xR4-tQ9nSp2Zc0dBvA","cache_expires_at":1785603570000,
   "cache_since":1785600000000,"cache_count":0,"next_keepalive_at":1785603300000,
   "cache_until":1785633300000,"cache_until_count":9,
   "routes":[
     {"route":"claude-main","credential":"main"},
     {"route":"claude-b","credential":"sub","limited":{"until":1785618060000}}
   ]}
]}
```

`series` には控えた系列が 1 系列 1 要素で、`cache_since` の新しい順に並ぶ。1 つの会話が複数の系列を持つことがある (`sub = "keepalive"` の面で main と並ぶ subagent の種類、`system` 先頭ブロックが変わった後の新旧)。欄は `routes` も含めて必ず出る (`routes` は空の配列のことがある)。当てはまらない時に欄ごと出ないのは `routes` の中の `credential` と `limited` だけ。欄の名前は [`/llm-gateway/events`](#get-llm-gatewayevents) の `request` の知らせと [`/llm-gateway/usage`](#get-llm-gatewayusage) の `denials` と同じ意味。

| 欄 | 意味 |
|---|---|
| `prefix` | 系列 (`system` 先頭ブロックのハッシュ)。知らせの `prefix` と突き合わせる |
| `ns` / `model` | 直前の実リクエストが通った namespace と、解決後のモデル |
| `route` | 直前の実リクエストが通った経路 (知らせでは `credential` の欄に同じ値が載る)。送り直しはこの経路が使える時だけ出る |
| `cache_notice` | この系列について最後に約束した寿命の名前。`cache_expired` の `of` と突き合わせる。欄が足される前に置かれた控えでは `null` |
| `cache_expires_at` | gateway が cache を「もう無い」と見なす時刻。最後に送った 1 本の時刻 + 1 時間から余裕の 30 秒を引いた値で、知らせの `cache_expires_at` より 30 秒早い |
| `cache_since` | 連鎖の起点 = 最後の実リクエスト。送り直しが `written` で返った時はその時刻に置き直される |
| `cache_count` | ここまでに送り直した本数 (実リクエストの直後は 0) |
| `next_keepalive_at` | 次の送り直しの実際の予定。経路が塞がって見送った後は置き直した予定が載る |
| `cache_until` / `cache_until_count` | 送り直しで継ぎ足せる終わりと、連鎖で送る総数 (知らせと同じ見立て) |
| `routes` | この系列の `ns` と `model` で試される経路を試す順に、経路ごとに `{route, credential?, limited?}`。`credential` は認証情報の名前で、持たない経路 (relay) では出ない。`limited` はその経路にこの `model` に効く上限の印が付いている間だけ出て、`until` は再び候補になる時刻 (複数効くなら遅い方)。混雑と `org_not_allowed` の印はここに載らない (usage の `denials` で読む) |

`routes` は**この unit の**今の設定 (どの経路をどの順に試すか、`credential`) と印 (`limited`。兄弟の unit とは違いうる) から組む。それ以外の欄は控えから組むので、置き場を共有する unit ならどれに問うても同じ。`routes` が空になるのは、その namespace にそのモデルを扱える経路がもう無い時だけ。

`{"session_id":"…","series":[]}` (200) は「この会話について gateway は何も送り直していない」という答え。gateway が知っているのは控えだけなので、知らない会話と、`keepalive` 戦略の無い面の会話・道具を持たない 1 本だけの会話・pause した会話・cache か `keepalive_horizon` が尽きた会話を区別しない。エラーではなく状態。

**控えの本文は載せない** — 出るのは id・名前・時刻・本数まで。本文を見る口は `dump` だけ。走行中の 1 本はまだ反映されない (控えは応答を読み切った後に置かれる) ので、turn が閉じてから問う。

### `GET /llm-gateway/sessions`

控えのある会話の一覧。1 件の形は上と同じで、各会話の先頭 (最新) の系列の `cache_since` の新しい順に並ぶ。

| パラメータ | 既定 | 意味 |
| --- | --- | --- |
| `ns` | なし | その namespace を通った系列だけを残す。系列が 1 つも残らない会話は落とす |

```bash
curl -sS --unix-socket "$SOCK" 'http://localhost/llm-gateway/sessions?ns=personal'
```

```json
{"sessions":[{"session_id":"0f3c6d1a-…","series":[{…}]}, …]}
```

置き場を共有する unit ならどれに問うても同じ一覧になる。違いうるのは、各 unit が自分の設定と印から組む `routes` だけ。

## 再認証 (login)

refresh token が失効したときに、ブラウザから OAuth をやり直す口 (DR-0023)。**`claude_oauth` の credential だけ**が対象。`codex_oauth` はページ上で CLI の実行を案内する。

追加の認証は置かない。書けるのは正規の認可を通った token だけで、任意値を書き込める口ではない。横取りは state (CSRF) + PKCE + 単回使用 TTL (10 分) で防ぐ。

### `GET /llm-gateway/login`

設定に書かれた credential を列挙する HTML ページ。`claude_oauth` の行には credential 専用ページへの「Log in」リンクだけを表示する。`codex_oauth` の行には CLI の実行方法を表示する。

```bash
open http://127.0.0.1:8402/llm-gateway/login
```

### `GET /llm-gateway/login/{name}/start`

state と PKCE verifier を作ってメモリに保持し、credential 専用の HTML ページを返す。ページには credential 名、別タブで開く Anthropic の認可リンク (同じ URL を読み取り専用の欄と Copy ボタンでも出す。別のブラウザプロファイルへ貼る用)、短い手順、コード貼り付けフォームがある。認可後に Anthropic console が表示する `code#state` をコピーし、元のページへ戻って貼り付けて保存する。

設定に無い名前は 404、`claude_oauth` 以外の credential は 400 を返す。

### `POST /llm-gateway/login/{name}`

貼り付け方式の受け口。`application/x-www-form-urlencoded` の `code` フィールドに `code#state` (または `#` の無いコード単体) を入れて送る。

```bash
curl -sS http://127.0.0.1:8402/llm-gateway/login/personal \
  --data-urlencode 'code=<code>#<state>'
```

成功すると「Credential `<name>` was updated.」を含む HTML を返す。空文字列や `#` の片側が欠けた入力、期限切れ・使用済みの state は 400。

保存は CLI の login と同じ経路を通る (credential のロックを取り、既存を土台に書き戻す)。常駐の refresh 処理と消し合わない。

### 再ログインはアカウントを照合する

既に保存されている credential にログインし直すとき (Web でも CLI の `llm-gateway login` でも)、承認したアカウントが保存済みのものと違えば保存せずに断る。ブラウザで別のアカウントを承認してしまっても、保存済みの `<name>.json` は変わらない。

- 比べるのは email (`claude_oauth` / `codex_oauth`) と、`codex_oauth` の `account_id`。email は大文字小文字を区別しない。保存済みの側か今回の側のどちらかに値が無い欄は比べない
- 断ったときは、保存済みのアカウントと今回承認したアカウントがエラーに出る (Web では失敗のページ)。保存済みのアカウントで承認し直せば通る
- credential を別のアカウントに替えたいときは、その credential のファイル (`<store>/<name>.json`) を消してからログインし直す。上書きを強制するオプションは無い
- まだファイルが無い名前への初回ログインは照合しない

## 書き換えを効かせる

走っている台は、入力ごとに違う契機で読み直す。書き換えた後に何をすれば効くかは次のとおり。

| 入力 | 読み直す契機 | すること |
| --- | --- | --- |
| credential (`<store>/<name>.json`) | 周期的に mtime を見張り、変わっていれば読み直す (`[discovery] watch_secs`) | 何もしない |
| 鍵束 (`keys_file`) | JWT を検証するたびに stat し、mtime が変わっていれば読み直す | 何もしない (次のリクエストから効く) |
| 自動の鍵 (`<[stats] dir>/jwt-keys/<ns>.jwks.jsonl`) | 同上。書くのは gateway 自身 | 手で書き換えない |
| 呼び手の鍵 (`[callers.<name>] jwks_url`) | 起動時、`daemon reload`、10 分ごと、未知の `kid` か鍵が古い時 (URL ごとに 30 秒に 1 回まで) | 新しい鍵は JWKS に載せてから署名に使う |
| 設定ファイル (`extends` の土台を含む) | `daemon reload` で命じた時だけ | `llm-gateway daemon reload <unit>\|--all` |

設定ファイルだけは見張らない。保存途中や、`extends` の土台と派生を順に書き換える途中を拾わないため、書き終えたことを `daemon reload` で伝える。一部の欄は起動時に掴むので reload では変えられず、変えたら restart が要る (`daemon reload` の節)。

## CLI コマンド対応表

```
llm-gateway <command> [options]
```

| コマンド | 内容 | 対応する口 |
| --- | --- | --- |
| `daemon` | この端末で走らせる台 (登録簿と起動) | — |
| `service` | OS への常駐登録 (監督者 1 つ) | — |
| `upstream status` | upstream サービスの状態 (走っている台に問い合わせる) | `/llm-gateway/status` |
| `check` | 設定を読んで検証する (起動はしない) | — |
| `models` | 設定に書かれたモデルを一覧する | — |
| `usage` | 経路ごとの利用状況 (走っている台に問い合わせる) | `/llm-gateway/usage` |
| `stats` | credential × モデル × 日のトークン数と USD | `/llm-gateway/stats` |
| `dump` | request / response の本文を時限で一時的にダンプする (走っている台に頼む)。`dump diff` は 2 本の本文の食い違いを手元で並べる | — |
| `login` | ブラウザで認可して `<name>.json` に保存する | `/llm-gateway/login` |
| `version` | 置いてある版と走っている版、食い違っているか | `/llm-gateway/version` |

出力は JSON (追従は JSONL)、エラーは JSON を stderr に出して exit が非 0。help だけはテキストで、引数なしでも出る (DR-0028)。

`usage`、`stats`、`upstream status` は `[server] listen` でなく台の[運用系の socket](#運用系の-socket-server-unix) を読むので、`[callers]` のある台でも呼び手の鍵は要らない。socket に繋げなければ `unit_unreachable` で断り、TCP には落ちない。socket を開かない版のまま走っている台は、版を上げて `daemon restart` する。

### `daemon` — 台の操作

**unit** は設定ファイル 1 つ。名前を付けて登録簿 (`$XDG_STATE_HOME/llm-gateway/daemon/units/<name>.toml`) に置き、以後はその名前で指す。unit は設定ファイルのパスと、走らせる binary のパス (`[server] binary_path`、省略時は登録した時点の自分自身) を持つ。

| コマンド | 内容 |
| --- | --- |
| `daemon run [unit]` | 1 台を foreground で走らせる |
| `daemon supervise` | 監督者を foreground で走らせる (登録された台を子として抱える) |
| `daemon add <config>` | 設定ファイルを unit として登録する (`--name <name>`) |
| `daemon remove <unit>` | 登録簿から外す |
| `daemon list` | 登録されている台を並べる |
| `daemon start\|stop\|restart <unit>\|--all` | 監督者に頼んで上げ下げする |
| `daemon status [<unit>]\|--all` | 台の様子 (`running` / `pid` / `version` / `events.dropped` / 動いている一時ダンプの `dump` / `restarts` / `last_exit` / `port`) |
| `daemon reload <unit>\|--all` | 台に設定ファイルを読み直させる (restart 無し) |
| `daemon log [<unit>]\|--all` | 台が書いたものを出す (`--follow` で追う) |

`start` / `stop` / `restart` / `status` / `reload` は監督者に頼む。監督者が動いていなければ `supervisor_not_running` で断り、代わりに子を起こしたりはしない (止める相手が分からなくなるため)。`restart --all` は 1 台ずつ、`/llm-gateway/healthz` が戻ってから次へ進む。

監督者は状態ディレクトリにつき 1 つだけ走る。2 つ目の `daemon supervise` (常駐の監督者が居る時に端末で叩いた等) は `supervisor_already_running` で断って非 0 で終わり、走っている監督者にも、その socket にも台にも触れない。走っている方の様子は `daemon status` で見て、登録した常駐を止めるなら `service stop`。落ちた監督者が残した socket ファイルは、次の監督者が片付けて上がる。

`port` は台の待ち受けポートを誰が握っているか: `{listen, held, pids, foreign}`。`held` はそこで誰かが待ち受けているか、`pids` は握っているプロセス (`lsof` で引く。引けなければ `null`、誰も握っていなければ空)、`foreign` は握っているのが監督者の今の子でなければ `true` (子が居て握っている者を引けなければ `null`)。SIGKILL で落ちた監督者の子は、ポートを握ったまま残る。次の監督者はそれを引き取りも畳みもしないので、新しい子は待ち受けられずに落ち続け、`last_exit` に握っている者が載る。畳むのは人で、手順は [runbook](./runbooks/supervisor-orphan-children.md) にある。待ち受け先を読めない台には `port` が付かない。

#### `daemon reload <unit>|--all`

走っている台に設定ファイルを読み直させる。台を落とさないので、会話と経路の結びつき・経路ごとの締め出しや枠の観測はそのまま残る (経路名と、その経路の credential / provider が前後で同じもの)。名前も `--all` も無ければ断る。

- 監督者は先に登録簿を読み直し、それから指された台へ中継する。台は監督者だけが繋ぐ制御口 (`$XDG_STATE_HOME/llm-gateway/daemon/control/<unit>.sock`) で受ける
- 台は `llm-gateway check` と同じ経路 (`extends` を畳み、検証まで) で設定全体を読み、通った時だけ差し替える。読めない・検証に落ちた時は何も差し替えず、旧設定のまま走り続ける
- 走行中のリクエストは始まった時の設定で最後まで走り、差し替えは次のリクエストから効く
- 差し替えた後、新しい経路でモデルの一覧を取り直してから答える (上限 30 秒)。取り直せなかった経路があっても差し替えは済んでいて、`ok: true` に `warnings` を添える
- `--all` は 1 台が失敗しても残りの台を読み直し、全台の結果を並べる。1 台でも `ok: false` なら exit は非 0 (答えは stderr)

```
$ llm-gateway daemon reload --all
{"supervisor_version":"…","units":[{"unit":"stable","ok":true},{"unit":"unstable","ok":false,"error":{"kind":"restart_required","message":"[server] listen changed (127.0.0.1:11301 -> 127.0.0.1:11303); these are fixed when the unit starts, so the configuration was not reloaded. restart the unit to apply them","fields":["[server] listen"]}}]}
```

| `error.kind` | 意味 | 台の設定 |
| --- | --- | --- |
| `invalid_config` | 設定が読めない・検証に落ちた (`message` は `check` と同じ) | 旧設定のまま |
| `restart_required` | 起動時に掴む欄が変わっている (`fields` にその欄)。または制御口を持たない版が走っている | 旧設定のまま |
| `not_running` | 台が走っていない (起きる時に設定を読む) | — |
| `no_answer` | 台が 45 秒以内に答えなかった。差し替わったかは `daemon log` で見る | 不明 |
| `unreachable` | 制御口に繋げなかった | 旧設定のまま |
| `bad_answer` | 台の答えが読めなかった (`message` には答えの先頭 200 バイトまで) | 不明 |

reload で変えられない欄 (変えたら `daemon restart`): `[server]` の `listen` / `binary_path` / `disabled` / `unix`、`[store]`、`[stats]`、`[discovery]`、`[webhook]`、`[status]`、`routes.<name>.status_source`、`[upstreams]`、`[secret_store]`、`[secrets]`、`[ratelimit]`。`message` には旧→新の値を並べる (`[webhook]` / `[upstreams]` / `[secrets]` は秘密を含みうるので欄名だけ)。

### `dump` — 本文の一時ダンプ

走っている台に、1 つの namespace を通る request と response の本文を**時限つきで**ディスクに書かせる (DR-0038。設計の一般形は claude-rules-personal の reference `proxy-dump-design`)。prompt cache の検証や「upstream が何を返したか」の調査のための一時手段で、常時の観測ではない。始める・止めるは設定ファイルに書かず、`daemon reload` と同じ経路 (CLI → 監督者 → 台の制御口) で頼む。監督者が動いていなければ `supervisor_not_running` で断る。

| コマンド | 内容 |
| --- | --- |
| `dump start --ns <ns> [--timeout <長さ>] [--max-bytes <n>] [--store raw] [--label <k>=<v>]... [--follow [--embed bodies [--no-persist]]]` | その namespace の系列を 1 つ、今から `--timeout` の間だけ始める。`dump_id` と置き場を答える。`--follow` は答える代わりに繋いだまま `index.jsonl` の行を流す |
| `dump stop <dump_id>` | その系列を時限を待たずに止める。既に止まっていても成功し、止まった理由を返す。知らない id は `unknown_dump` |
| `dump list [<選択子>]...` | その台の系列の一覧 (止まったもの・削除待ち・restart 前の分も)。選択子が無ければ全部。`state=active` で動いているものだけ |
| `dump prune --dump-id <id>\|<選択子>...` | 系列をディレクトリごと消す。動いていれば `stop` で止めてから消す。`--dump-id` も選択子も無ければ消さない (help を出す) |
| `dump diff <a> <b>` / `dump diff --kept <session_id> <b>` | 同じ prefix のはずの 2 本の request の本文を比べ、食い違う位置を全部並べる。台には聞かず手元のファイルを読む ([下](#dump-diff--同じ-prefix-のはずの-2-本の食い違いを並べる)) |

選択子は `state=active` / `state=stopped` と、labels に対する `owner=kawaz` / `pr!=1234` / `owner` (キーがある)。labels のキーと値は 1〜63 文字で、英数字と `-` `_` `.`、先頭と末尾は英数字。labels は `index.jsonl` に平文で残るので秘密を入れない。

- **`start` 1 回 = 1 系列**。系列には台が `dump_id` (UUIDv7) を振り、時限・上限・labels・書いた量・置き場はすべて系列ごと。同じ namespace に期間の重なる系列を何本始めてもよく、重なっている間の 1 本は動いている系列の全部に書かれる (その分ディスクも増える)。延長したければ新しく `start` する (前の系列は自分の時限で止まる)、短くしたければ `stop <dump_id>`
- `--timeout` の既定は 5 分、上限は 24 時間 (超えると `invalid_duration`)。書き方は設定の duration と同じ (`10m` / `1h`)。終わりの時刻は台がメモリに持ち、`daemon restart` で消える (上がった台はダンプしていない状態で始まる)。restart 前の系列はディレクトリだけが残り、`list` に `state: "stopped"` で並ぶ (`reason` は `index.jsonl` の `stop` の行の値、その行が無ければ `"interrupted"`)。`stop` はその系列にも止まった状態で答え、`prune` で消せる。時限を過ぎた 1 本は timer が遅れても書かない
- `--max-bytes` はその系列に書く本文 (`*.body` のファイルの合計。`index.jsonl` とメタ json は数えない) の上限で、既定は 209715200 (200 MiB)。上限ちょうどに達したら時限を待たずに止まる。request は書くと超えるなら書かずに止まり、response は収まる分まで書いて打ち切り (`truncated: true`)、止まる。全体の上限 (動いている全系列の合計 2 GiB) と fs の空き (1 GiB を残す。空き容量は 10 秒ごとに測り直す) でも、書こうとした系列が止まる。止まった理由は `stop` / `list` の `reason` と `index.jsonl` の `stop` の行に出る: `timeout` / `max_bytes` / `total_limit` / `fs_min_free` / `stop` (`stop` か `prune` で止めた) / `disconnected` / `lagged` / `error` (ダンプ側で書けなかった。中継は続く)。止まった系列は再開しない。同時に動かせる系列は `max_concurrency` (既定 16) までで、超える `start` は `too_many_dumps` で断る
- request は **gateway が受けた形** (クライアントが送ろうとしたもの。Claude Code の api-request 記録と同じ) で、gateway の書き換え (thinking の display、model の別名と経路ごとの名前、cache の戦略と寿命、thinking を text にした跨ぎ、beta の交渉で落とした `anthropic-beta` のフラグと理由 `default` / `learned` / `retry` を `headers` と `beta_dropped` に) は本文に載らず、試行ごとの `*.<attempt>.response.json` の `request_rewrites` に載る (別名の解決と cache の付け替えは経路ごとに効くので、request 側には置かない)。response は **upstream が返した生のバイト列** (SSE なら `event:` / `data:` の行そのまま)。経路が方言を通訳する前、`stream` を付けなかったクライアント向けに gateway が JSON 1 本へ集め直す前、upstream の断りを gateway のエラー本文に差し替える前の形で、クライアントが受け取った本文とは違うことがある。経路を替えて試し直した 1 本は、upstream が答えた試行を全部、試行ごとのファイルに残す (前の試行も消さず、書いた量にも数える)
- ヘッダはメタ json (`*.request.json` / `*.response.json`) に `{name, value}` の配列で入る (同じ名前も繋がずそのまま)。秘密のヘッダ (`authorization` / `proxy-authorization` / `x-api-key` / `cookie`) だけを落とし、残りは全部残す
- 置き場は系列ごとのディレクトリ `<stats の置き場>/dumps/<台>/<ns>/<dump_id>/` (ディレクトリ 700、ファイル 600)。`start` と `list` の答えに展開した絶対パス (`dump_dir`) が載る。UUIDv7 なので `ls` で始まった順に並ぶ
- ディレクトリの中は `index.jsonl` と、1 本ごとの `<ts>-<seq>.request.json` (ヘッダ・本文のファイル名などのメタ) と `<ts>-<seq>.request.body` (受けた本文そのまま)、upstream が答えた試行ごとの `<ts>-<seq>.<attempt>.response.json` (status・ヘッダ・stream かどうか・`request_rewrites`) と `<ts>-<seq>.<attempt>.response.body` (生のバイト列。`attempt` は 1 から)。`<ts>` は request を受けた時刻 (Unix ミリ秒)、`<seq>` は台の通し番号 (`/llm-gateway/events` の `seq`、台の log の `req` と同じ)。body の種類は json 側の `content-type` で見る (拡張子は変えない)
- `index.jsonl` は系列の進行を時刻点ごとに追記したイベントの行 (`start` / `request_headers` / `request_body_end` / `upstream_connect` / `upstream_headers` / `upstream_body_end` / `upstream_close` / `response_headers_sent` / `response_body_end` / `transport_close` / `stop`)。各行に `ts` (Unix ミリ秒) と `seq`、区間を閉じる行には `duration_ms` が付くので、どの待ちで遅いかを切り分けられる。`response_headers_sent` の `adopted` がクライアントへ返した試行の番号 (gateway が自分で組んだエラーを返した 1 本は `null`)。行は起きたら 1 秒以内に書かれるので、応答が終わらないまま切れた 1 本も `request_headers` までは残る。`index.jsonl` を入口にして、調べたい 1 本のファイルだけを開く。その場で見たければ `dump start --follow` か `tail -f index.jsonl`
- `--follow` は繋いだまま `index.jsonl` の行を 1 行 1 JSON で標準出力へ流す (最初の行は `start`)。Ctrl-C で繋ぎを切ると系列は `disconnected` で止まり、時限や上限で止まれば `stop` の行を流して終わる。読むのが遅くて台の送信が溢れると `lagged` で切られる。ファイルは `--follow` でも書く。`--embed bodies` でメタ json (`{"event":"file","file":…,"content":{…}}`) と本文 (`{"event":"body","file":…,"data_base64":"…"}`、書いたチャンクごと) の行も同梱する (これらは `index.jsonl` には書かない)。`--no-persist` (follow + embed の時だけ) は止まった時にディレクトリごと消す (動いている間はファイルも書き、上限の計数もファイルの側で数える)
- **48 時間より古い系列はディレクトリごと勝手に消える** (基準は始めた時刻と、始めた台の `cleanup_ttl`。`start` の答えと `index.jsonl` の `start` の行の `delete_after`。設定の違う兄弟の台が掃いても、その系列自身の `delete_after` で判断する)。掃くのは台が上がった時と `dump start` の時で、`dumps/` の下全体 (他の台の分も) が対象。`--timeout` が 24 時間以下なので、動いている系列は消えない。置き場の中身は会話の本文そのものなので、リポや公開物に貼らない。外へコピーした分は手で消す
- 動いている間は `daemon status` の各行と `/llm-gateway/self` に `dump` (`dump_id`・namespace・`expires_at`・書いた量) が系列ごとに出る。止め忘れはここで気づく
- 書くかどうかは request を受けた時点で決まる。系列を始めた時点で流れている 1 本は書かない。ns 認証に断られた 1 本は書かない。ns 認証を通ったら本文を読む前に `request_headers` が書かれ、本文が JSON として読めない・途中で切れた・64 MiB を超えた 1 本も、`request_body_end` と `*.request.json` に `error` (`invalid_json` / `truncated` / `too_large`) を付けて、受けた本文をそのまま残す。認証差し替えのパススルー (`/{ns}/{upstream}/{rest}`) は対象外
- 歯止めと既定値は設定の `[dump]` で変えられる (どれも既定値があるので書かなくてよい): `default_timeout` (`5m`) / `default_max_bytes` (`209715200`) / `max_timeout` (`24h`、`cleanup_ttl` 以下。`llm-gateway check` が確かめる) / `max_total_bytes` (`2147483648`) / `fs_min_free` (`1073741824`) / `cleanup_ttl` (`48h`) / `max_concurrency` (`16`)。`daemon reload` で変えると以後の `start` に効き、動いている系列は始めた時の値のまま。始める・止めるは設定に書けない。ダンプ中かどうかは `/llm-gateway/events` と `stats` には出さない

```
$ llm-gateway dump start --ns lab --timeout 10m --label owner=kawaz --unit unstable
{"unit":"unstable","ok":true,"dump_id":"019a1b2c-3d4e-7f80-9123-456789abcdef","dump_dir":"<stats の置き場>/dumps/unstable/lab/019a1b2c-3d4e-7f80-9123-456789abcdef","ns":"lab","timeout_ms":600000,"max_bytes":209715200,"store":"raw","labels":{"owner":"kawaz"},"started_at":1792000000000,"expires_at":1792000600000,"delete_after":1792172800000,"concurrency":{"limit":16,"active":1},"storage":{"active_used_bytes":0,"active_requested_bytes":209715200,"total_available_bytes":2147483648,"total_limit_bytes":2147483648,"fs_min_free_bytes":1073741824,"fs_free_bytes":53687091200,"fs_checked_at":1792000000000}}
$ llm-gateway dump list state=active --unit unstable
{"unit":"unstable","ok":true,"dumps":[{"dump_id":"019a1b2c-3d4e-7f80-9123-456789abcdef","dump_dir":"…","ns":"lab","state":"active","reason":null,"labels":{"owner":"kawaz"},"started_at":1792000000000,"expires_at":1792000600000,"delete_after":1792172800000,"stopped_at":null,"bytes_written":1234567}]}
$ llm-gateway dump stop 019a1b2c-3d4e-7f80-9123-456789abcdef --unit unstable
{"unit":"unstable","ok":true,"dump_id":"019a1b2c-3d4e-7f80-9123-456789abcdef","dump_dir":"…","ns":"lab","state":"stopped","reason":"stop","stopped_at":1792000312000,"bytes_written":1234567}
$ llm-gateway dump prune owner=kawaz --unit unstable
{"unit":"unstable","ok":true,"pruned":["019a1b2c-3d4e-7f80-9123-456789abcdef"]}
```

答えは `daemon reload` と同じく `unit` と `ok` で始まり、断る時は `ok: false` と `error.kind` で、答えは stderr に出て exit は非 0。`start` の答えは系列の id と置き場に、適用された引数 (既定値を補ったもの) と、その時点の並列度 (`concurrency`) と容量 (`storage`: 動いている系列の実使用量・申告の合計、全体の上限、fs の空き) を添えたもの。容量は重ねすぎに気づくための参考値で、書けることの保証ではない。時刻は Unix ミリ秒。

| `error.kind` | 意味 |
| --- | --- |
| `unknown_namespace` | 指した ns が走っている設定に無い |
| `invalid_namespace` | ns の名前がディレクトリ名にできない (英数字と `.` `_` `-` 以外を含む、`.` で始まる) |
| `unknown_dump` | 台が知らない `dump_id` (メモリにも置き場にも無い) |
| `too_many_dumps` | 動いている系列が `max_concurrency` に達している |
| `invalid_duration` | `--timeout` が 0 か `max_timeout` (既定 24 時間) を超える |
| `bad_request` | `--max-bytes` が 0、`--store` が `raw` 以外、`--no-persist` が follow + embed 以外に付いている、labels か選択子が読めない、`prune` に `--dump-id` も選択子も無い、台か監督者の版が `dump` を知らない (監督者の時は上げ直す) |
| `dump_dir_unwritable` | 系列のディレクトリを作れなかった |
| `not_running` / `restart_required` / `unreachable` / `no_answer` / `bad_answer` / `unknown_unit` | 監督者が台に渡せなかった (`daemon reload` の表と同じ。`restart_required` は制御口を持たない版が走っている) |
| `supervisor_not_running` / `unit_required` / `no_units` / `unknown_unit` | CLI が頼む先を決められなかった・監督者に届かなかった (頼む先が決まっていなければ `unit` は付かない。`unit_required` には登録されている名前の `units` が付く) |

#### `dump diff` — 同じ prefix のはずの 2 本の食い違いを並べる

ダンプの request の本文 2 本、または本文 1 本と keepalive の控え (DR-0027) を比べ、prompt cache の prefix の順 (`tools` → `system` → `messages`) で食い違う位置を**全部**並べる。prompt cache は 1 か所でも違えばそこから後ろを読めないので、最初の 1 か所で止めない。`--resume --fork-session` の fork が親の cache を読めない時に、どこが違うかを調べるための道具。台には聞かず、手元のファイルだけを読む。

```
llm-gateway dump diff <a> <b>
llm-gateway dump diff --kept <session_id> [--prefix <prefix>] [--unit <name>] <b>
```

- `<a>` と `<b>` は request の本文の JSON のファイル (ダンプの `<ts>-<seq>.request.body` など)。先に送られた方 (親) を `<a>` に置く
- `--kept <session_id>` はその会話の控えを `<a>` にする。控えは台の `[stats]` の置き場の `keepalive/` から読む (どの台の置き場かは `--unit`、登録が 1 つならその台。兄弟の台は同じ置き場を共有する)。1 つの会話に系列が複数あれば `prefix_required` で断り、`series` に `{prefix, ns, model}` を並べるので `--prefix` で選ぶ。控えが無ければ `no_kept_copy`
- 比べる前に除くもの: `cache_control`、top-level の `model`。文字列の content (と `system`、tool_result の content) は text block 1 つと同じに扱う。`tools` / `system` / `messages` 以外の top-level の欄 (`max_tokens` / `thinking` / `metadata` / `safeguards` など) は `params` として欄ごとに並べ、prefix の位置には数えない
- 鍵の順だけが違う値も違いとして出す (`key_order: true`)。cache は bytes で比べるため
- **会話の中身は出さない**。出るのは位置 (区分・message / block / tool の番号・role)・種類・欄の名前 (tool_use の `input` の鍵を含む)・型・大きさ・hash (SHA-256 の先頭 12 桁) だけ。控えの本文を見せる口は増やさない (DR-0042 決定 1)
- 控えは gateway が upstream へ**送った**形、ダンプは gateway が**受けた**形。混ぜて比べると、gateway の書き換え (model・thinking の display と text への変換・cache の寿命) が違いとして出る。ダンプの側の入力の行に、その 1 本の最後の試行の `request_rewrites` を添え、要約の行の `note` にもそのことを書く
- exit は、違いがあっても無くても 0 (比べられなかった時だけ非 0 で、エラーは JSON で stderr)

出力は JSON Lines で、入力の行が 2 行 (`record: "input"`、`side: "a"` / `"b"`、`form: "received"` / `"sent"`)、違いの行が 1 か所 1 行 (`record: "difference"`)、最後に要約の行 (`record: "summary"`)。

| 違いの行の `kind` | 意味 |
| --- | --- |
| `count` | tools / system の block / messages の数が違う (番号は短い方の長さ = はみ出した最初の位置) |
| `role` | 同じ番号の message の role が違う (block には降りない) |
| `block_count` | 同じ番号の message の block の数が違う。両側の block の型と大きさの並びと、text block の text をつなげて比べた結果 (`text_joined`: `same` = 割り方だけの違い / `same_apart_from_whitespace` / `different`) を添える |
| `block_type` | 同じ番号の block (tool) の `type` が違う |
| `fields` | 同じ型の block / tool、または message の role と content 以外の欄 (role:system の message の `output_config` など) が違う。`fields` に違う欄の path と両側の形 (`type` / `bytes` / 配列と object は `len` / 文字列は `text_bytes`) を並べる。文字列は先頭と末尾の一致の長さ (`common_prefix_bytes` / `common_suffix_bytes`) も出す。1 か所に 16 欄まで |
| `value` | `params` の欄の値が違う |

要約の行の `first_difference` は cache の順で最初に違った位置 (`params` は除く。全部一致なら `null`)、`matched_prefix` は `tools` / `system` が一致したか (`true` / `false`) と、先頭から続けて一致した messages の数と大きさ、`identical_messages` は同じ番号どうしで一致した messages の数 (続いていなくても数える)。

```
$ llm-gateway dump diff --kept <親の会話の id> --unit unstable <fork の request の本文>
{"record":"input","side":"a","form":"sent","source":"kept","session_id":"…","prefix":"7b8d6b3c","ns":"personal","model":"claude-opus-5-5","bytes":4433896}
{"record":"input","side":"b","form":"received","source":"file","path":"…","bytes":4437343}
{"record":"difference","section":"messages","message":173,"role":"assistant","kind":"fields","block":1,"fields":[{"path":"input.commands","a":{"type":"string","bytes":222,"text_bytes":212},"b":{"type":"array","bytes":209,"len":1}}],"a":{"type":"tool_use","bytes":699,"hash":"baa717967b36"},"b":{"type":"tool_use","bytes":682,"hash":"4060a35b5dc5"}}
{"record":"difference","section":"messages","message":785,"role":"user","kind":"block_count","a":{"blocks":1,"types":["tool_result"],"bytes":[130]},"b":{"blocks":2,"types":["tool_result","text"],"bytes":[130,37]},"text_joined":"different"}
{"record":"summary","identical":false,"differences":12,"tools":{"a":15,"b":15},"system":{"a":3,"b":3},"messages":{"a":916,"b":917},"first_difference":{"section":"system","block":0},"matched_prefix":{"tools":true,"system":false,"messages":1,"message_bytes":117620},"identical_messages":911,"note":"…"}
```

| `error.kind` | 意味 |
| --- | --- |
| `body_unreadable` | 本文のファイルが読めない、JSON の object でない |
| `no_kept_copy` | その会話 (と `--prefix`) の控えが無い。控えがあるのは keepalive の対象の会話だけで、系列が終わると消える |
| `prefix_required` | 会話に控えの系列が複数ある (`series` に候補) |
| `unit_required` / `no_units` / `unit_config_unreadable` | `--kept` の置き場を決める台を選べない・設定を読めない |

### `auth` — `jwt` の namespace の鍵と token

どれも標準出力に出すだけで、何も保存しない。`token` は設定を読み、gateway が入れ替える自動の鍵で署名する。`keygen` / `jwks` / `sign` は手で作る鍵の道具で、設定を読まない。鍵束 (`keys_file`) への追記は利用者が `>>` で行う。鍵束は `--key <file>` か標準入力 (`--key -`、既定) で渡す。

```bash
llm-gateway auth token --config ~/.config/llm-gateway/config.toml --ns claude --sub kawaz-mbp   # 自動の鍵で 1 時間の JWT を 1 行
```

- `token [--config <path>] --ns <ns> --sub <subject> [--ttl <長さ>] [--kid <kid>]`: その namespace の最新の自動の鍵で署名した JWT を 1 行出す。失敗したら非 0 で終わり、stdout には何も出さない。何も書かない (鍵を作るのは daemon だけ)。`--ttl` の既定は 1 時間で、鍵の `max_token_ttl` と `max_ttl` を超えると断る。namespace に `iss` / `aud` があれば token に載せる。自動の鍵がまだ無い (daemon を起動していない・ファイルが読めない) 間は `--kid` の `keys_file` の鍵で署名し (上限は `max_ttl`)、`--kid` も無ければ断る。自動の鍵がある間は `--kid` を使わない。`--config` の既定は `$XDG_CONFIG_HOME/llm-gateway/config.toml`

Claude Code の `apiKeyHelper` に置く例 (`settings.json`):

```json
{
  "apiKeyHelper": "llm-gateway auth token --config ~/.config/llm-gateway/config.toml --ns claude --sub kawaz-mbp",
  "env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:11300/ns-claude", "ANTHROPIC_AUTH_TOKEN": ""}
}
```

Claude Code は JWT の `exp - 30s` を過ぎると helper を呼び直すので、期限切れの token は送られない。`ANTHROPIC_AUTH_TOKEN` は helper より優先され親プロセスの env からも効くので、空文字で上書きしておく (`docs/findings/2026-10-06-api-key-helper.md`)。

codex CLI では `[model_providers.<id>.auth]` の `command` / `args` に同じコマンドを置く ([codex CLI の設定](#codex-cli-の設定))。

```bash
llm-gateway auth keygen --kid claude-mbp-2026-09 >> ~/.config/llm-gateway/keys/claude.jwks.jsonl   # 鍵束に 1 行追記
chmod 600 ~/.config/llm-gateway/keys/claude.jwks.jsonl                                              # 新規作成時
llm-gateway auth jwks --key ~/.config/llm-gateway/keys/claude.jwks.jsonl                            # 公開鍵だけの JWKS
llm-gateway auth sign --key ~/.config/llm-gateway/keys/claude.jwks.jsonl --kid claude-mbp-2026-09 --sub kawaz-mbp --ttl 180d   # JWT を 1 行
```

- `keygen [--kid <kid>]`: Ed25519 鍵ペアを JWK 1 行 (`{"kty":"OKP","crv":"Ed25519","kid":…,"d":…,"x":…}`) で出す。kid の既定は今日の日付と 16 進 4 桁の乱数
- `jwks [--key <jwks.jsonl|->] [--kid <kid>]`: 鍵束の公開鍵だけを `{"keys":[…]}` (`d` を含まない) で 1 行に出す。`--kid` で 1 本に絞れる (鍵束に無い kid はエラー)
- `sign [--key <jwks.jsonl|->] [--kid <kid>] --sub <subject> --ttl <長さ> [--iss <iss>] [--aud <aud>]...`: 鍵束から `--kid` の行の秘密鍵で署名する。`--kid` を省くと、鍵束が 1 行ならそれを使い、複数行ならエラー。`iat` は今、`exp` は今 + ttl。`--ttl` は `max_ttl` と同じ書式。namespace の `max_ttl` との照合は gateway 側で行い、ここでは見ない (設定ファイルは読まない)

### `version` — 置いてある版と走っている版

`--version` はテキスト 1 行で、今叩いた CLI 自身の版を言う。`version` が JSON なのは、知りたい版がもう 2 つあって、しかも食い違いうるため: **置いてある版** (`on_disk`、binary に `--version` を聞いたもの = 次に上がる版) と **走っている版** (`running`、動いているプロセスに聞いたもの = 今処理している版)。

```bash
llm-gateway version
{"cli":"0.44.0",
 "supervisor":{"running":"0.43.7","on_disk":"0.44.0",
               "binary_path":"/opt/homebrew/bin/llm-gateway","restart_needed":true},
 "units":[{"unit":"stable","running":"0.43.7","on_disk":"0.44.0",
           "binary_path":"/opt/homebrew/bin/llm-gateway","restart_needed":true}]}
```

`binary_path` は `on_disk` を読んだファイルそのもの。版だけでは「では何を入れ替えればよいのか」に届かない (同じ名前の binary が何箇所にも置かれる)。`restart_needed` が真になるのは、両方が分かって食い違うときだけ。`null` は誰も答えられなかったということ (監督者が居ない / binary が消えている / `/llm-gateway/version` を持たない古い build が走っている) で、上げ直す理由にはならない。OS に何も登録していなければ `supervisor` は `null`。

### `service` — OS への常駐登録

OS に載せるのは監督者 (`daemon supervise`) 1 つだけ。どの台を抱えるかは登録簿の話で、OS は知らない。

| コマンド | 内容 |
| --- | --- |
| `service register` | 監督者を登録する (macOS = launchd、Linux = systemd `--user`) |
| `service unregister` | 登録を外す |
| `service start` / `stop` | 登録した監督者を上げ下げする |
| `service status` | 登録の有無・生死・抱えている台 |
| `service log` | 監督者が書いたものを出す (`--follow` で追う) |

`register --dry-run` は、書く unit ファイルの中身と叩くコマンド列を出すだけで何も触らない。Linux 側は書いてあるが未検証 (手元に systemd が無い)。

`register` は何度実行しても同じ姿に落ち着く。同じ unit が既に載っていれば何もせず (`changed: false`)、違えば降ろして置き換えて載せ直す (`changed: true`)。焼き込む binary は今の自分と同じものを指す PATH 上の安定な場所 (`/opt/homebrew/bin/llm-gateway` 等) を選び、そこが無ければ今の自分を焼いて `warning` を添える (`--executable <path>` で明示もできる)。

`register` は、置き換える先の unit に固定された `XDG_STATE_HOME` / `XDG_CONFIG_HOME` が今の shell の導出結果と違うときも止まる (止めないと、監督者が別のディレクトリを見て上がり、そのことを誰も言わない)。exit は非 0、`error.kind` は `environment_drift`、`drift` に `{key, from, to}` の並び (`null` = 値が無い)、`message` にも同じ差分を入れる。`--force` で通す。止めるのはこの 2 変数の差だけで、binary のパスの差は従来どおり黙って置き換える。`--dry-run` は止まらず、同じ並びを `drift` に出す。

移行手順は [runbook](./runbooks/2026-09-09-migrate-launchd-to-service.md) にある。

オプション:

| オプション | 対象 | 意味 |
| --- | --- | --- |
| `--config <path>` | `check` / `models` / `daemon add` / `login` | 設定ファイルそのものを対象にするコマンドだけが取る |
| `--unit <name>` | `usage` / `stats` / `upstream status` / `dump` | どの台に聞くか (登録が 1 つならその台)。`dump diff --kept` ではどの台の置き場の控えを読むか |
| `--ns <ns>` | `dump start` (必須) | 対象の namespace |
| `--timeout <長さ>` | `dump start` | 今からどれだけの間ダンプするか (`10m` / `1h`。既定 5 分、上限 24 時間) |
| `--max-bytes <n>` | `dump start` | その系列に書く量の上限。達したら止まる |
| `--store raw` | `dump start` | 本文を通信上のバイト列のまま保存する (`raw` だけ) |
| `--label <k>=<v>` | `dump start` | 系列に付ける自由な kv (`list` / `prune` の選択子)。複数可 |
| `--dump-id <id>` | `dump prune` | 消す系列。複数可 |
| `--kept <session_id>` | `dump diff` | その会話の keepalive の控えを `<a>` として比べる |
| `--prefix <prefix>` | `dump diff --kept` | 会話に控えの系列が複数ある時に、どれを使うか |
| `--embed bodies` | `dump start --follow` | 流す行に本文も同梱する |
| `--no-persist` | `dump start --follow --embed bodies` | 流すだけで残さない |
| `--name <name>` | `daemon add` | unit の名前 (既定: 設定ファイル名から拡張子を落としたもの) |
| `--all` | `daemon` の上げ下げ・状態・ログ | 登録されている全部 |
| `--follow` | `daemon log` / `service log` / `dump start` | 書かれ続けるものを追う (`dump start` では繋いだまま `index.jsonl` の行を流す) |
| `--dry-run` | `service register` | 何が起きるかを出すだけで登録しない |
| `--force` | `service register` | 固定してある `XDG_STATE_HOME` / `XDG_CONFIG_HOME` が今の shell の導出結果と違っても置き換える |
| `--executable <path>` | `service register` | 焼き込む実行ファイル (既定: 同じ binary を指す PATH 上の安定な場所) |
| `--refresh` | `usage` / `upstream status` | 読み直してから表示する (`usage` では少し消費する) |
| `--days <N>` | `stats` | 直近 N 日 (既定: 7、`0` で全期間) |
| `--by origin` | `stats` | 内訳を出した側 (`main` / `sub` / `keepalive` …) で割る |
| `--type <type>` | `login` | `claude_oauth` または `codex_oauth` |
| `--help`, `-h` | 全コマンド | ヘルプ |
| `--version` | — | バージョン |

環境変数:

| 変数 | 意味 |
| --- | --- |
| `LLM_GATEWAY_LOG` | ログの詳細度 (既定: `info`) |
| `XDG_CONFIG_HOME` | 設定ファイルの既定の置き場 |
| `XDG_STATE_HOME` | credential・登録簿・ログの既定の置き場 |
