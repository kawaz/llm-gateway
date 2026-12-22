# llm-gateway Manual

> English | [日本語](./MANUAL-ja.md)

A reference for the HTTP endpoints and CLI commands that llm-gateway provides.

The endpoints fall into three groups.

| Group | Path | Purpose |
| --- | --- | --- |
| Forwarding | `/v1/...`, `/ns-{name}/v1/...` | Speaks the Anthropic Messages API as-is |
| Operations | `/llm-gateway/...` | Liveness, usage, statistics, observation |
| Re-authorization | `/llm-gateway/login...` | Redo OAuth from a browser |

The examples below assume the gateway listens on `http://127.0.0.1:8402`. The examples for the operations endpoints read the unit's operations socket instead, with `$SOCK` holding its path ([The operations socket](#the-operations-socket-server-unix)).

## Paths written in the configuration

The path fields of the configuration (`extends`, `[server] binary_path`, `[server] unix`, `[store] dir`, `[stats] dir`, `[webhook] token_file`) expand `~` and environment variables once, when the file is read.

| Spelling | Meaning |
| --- | --- |
| A leading `~` / `~/` | `$HOME`. A `~` in the middle is just a character |
| `$VAR` | That environment variable |
| `${VAR}` | The same, for when text follows it |
| `${VAR:-fallback}` | The fallback when the variable is not set; it expands by the same rules (`${XDG_STATE_HOME:-~/.local/state}`) |

An empty variable counts as unset. A `$VAR` with no fallback that is not set stops the load and names the variable — letting it through as empty would leave a value meant as `~/.local` pointing at the root. There is no `\$` escape.

The defaults are built by the same rules (`~/.local/state` when `$XDG_STATE_HOME` is absent), so writing a default location into the configuration reads as `${XDG_STATE_HOME:-~/.local/state}/llm-gateway/stats`. The expanded paths are what `llm-gateway check --config <path>` prints, and what its existence checks look at.

## Namespaces

Forwarding paths may carry a namespace prefixed with `ns-`.

- `/ns-personal/v1/messages` → namespace `personal`
- `/v1/messages` → the default namespace (`default`)

The `ns-` prefix exists so a namespace name can be told apart from the API path (`/v1/...`) (DR-0006). The namespace segment is stripped before forwarding, so the upstream never sees it. Naming a namespace that is not configured returns 404, with the configured namespace names listed in the body.

Authentication is per namespace. Only a namespace with `auth_token` under `[ns.<name>]` inspects the `Authorization` header; a mismatch returns 401 (`authentication_error`). A namespace without `auth_token` passes traffic through unchecked — the boundary is expected to be drawn in front (tailnet / Caddy).

`GET` / `HEAD` on `/ns-<ns>/api/hello` returns 200 (no body) without authentication in every namespace, whatever its auth scheme, and is not forwarded upstream: Claude Code sends it to `ANTHROPIC_BASE_URL` without a token as a connectivity check. A namespace that is not configured still returns 404, as on any other path.

The gateway's own endpoints ([Operations](#operations)) are never under a namespace: `/ns-<ns>/llm-gateway/…` returns 404. To reach them from a client's `ANTHROPIC_BASE_URL`, drop a trailing `ns-<name>` segment and append `/llm-gateway/…` to what remains (`https://gw.example.net/ns-personal` → `https://gw.example.net/llm-gateway/sessions/<session_id>`).

### `jwt` namespaces

A namespace can instead accept Ed25519-signed JWTs (DR-0030 §6). The token is sent as `Authorization: Bearer <jwt>`, the same way as a fixed token, so a client such as Claude Code puts it in `ANTHROPIC_AUTH_TOKEN`.

```toml
[ns.claude]
auth = "jwt"
keys_file = "~/.config/llm-gateway/keys/claude.jwks.jsonl"   # required; the key ring, one JWK per line
max_ttl = "400d"          # required; a token living longer than this (exp - now, and exp - iat when iat is present) is refused
iss = "llm-gateway-cli"   # optional; when written, the token's iss must match
aud = "ns-claude"         # optional; when written, the token's aud (a string or an array) must contain it
key_rotation = "7d"       # optional; how often the gateway replaces the automatic key (default 7d, at least 1h)
```

The key ring `claude.jwks.jsonl` holds one JWK per line, each line exactly what `llm-gateway auth keygen` prints (private key included; make the file mode 600). During a rotation the old and new lines sit side by side:

```
{"kty":"OKP","crv":"Ed25519","kid":"claude-mbp-2026-09","d":"…","x":"…"}
{"kty":"OKP","crv":"Ed25519","kid":"claude-mbp-2027-03","d":"…","x":"…"}
```

- `auth` names the method: omit it and `auth_token` decides (`token` when present, unchecked when absent), or write `auth = "token"` / `auth = "jwt"`. Fields of the other method (`auth_token` with `jwt`, `keys_file` / `max_ttl` / `iss` / `aud` / `key_rotation` without it) are refused when the configuration is read. The name of a `jwt` namespace names the file of its automatic keys, so it may contain only letters, digits, `.`, `_` and `-`, and must not start with `.`
- `keys_file` expands `~` and environment variables like the other path fields. The file is the source of truth: add a key by appending a line, revoke one by deleting its line. Every line needs a `kid`; a non-Ed25519 line or a duplicate kid is a read error
- A token passes when its header names a `kid` in the key ring, its `alg` is `EdDSA` (the algorithm comes from the key's `kty` / `crv`; the header's `alg` is only compared), it carries no `crit`, the signature verifies, `exp` and `sub` are present, and the times hold within 60 seconds of skew (`exp` not passed, `iat` / `nbf` not in the future, the lifetime within `max_ttl`)
- Every failure returns the same 401 with `WWW-Authenticate: Bearer error="invalid_token"`; which check failed is only written to the log
- A file that `extends` another and writes `keys_file` replaces the key ring as a whole (keys are not merged one by one). The valid keys are exactly the contents of the one file the namespace's `keys_file` points to
- **Changes to the key ring take effect without a restart.** The gateway reads the key ring at startup and, on every verification, checks the mtime of `keys_file` and rereads it when it changed. Delete a line and that kid's tokens are refused from the next request on. A key ring that cannot be read at startup (missing, permissions, a bad line) stops the gateway from starting; a failed reread while running logs a warning (once per mtime) and keeps verifying with the previous key ring, and the next verification tries the file again (a key ring is only treated as read when it parsed and its mtime did not move while it was being read). Delete lines by writing a temporary file and replacing the key ring with `mv` (add lines by appending with `>>`). Reading a half-appended or empty key ring counts as a failed reread and keeps the previous key ring

#### Automatic keys (`key_rotation`)

In a `jwt` namespace, every unit's daemon also makes and replaces **automatic keys**, apart from `keys_file` (DR-0037). A client that asks for a token every time, such as Claude Code's `apiKeyHelper`, gets a short-lived token signed with them from `llm-gateway auth token`.

- They live in `<[stats] dir>/jwt-keys/<ns>.jwks.jsonl` (by default `~/.local/state/llm-gateway/stats/jwt-keys/`; the directory is 700 and the file 600). One JWK per line: a `keys_file` line plus `"auto":true`, `"created"` (when it was made, Unix seconds) and `"max_token_ttl"` (the longest lifetime of a token signed with it, in seconds)
- Verification looks at both `keys_file` and the automatic keys (a kid is looked up in `keys_file` first). The automatic file is also restatted on every verification and reread when its mtime changed; while it does not exist it counts as empty. A file that cannot be read does not stop the unit from starting (it logs a warning and tries again on the next verification). `llm-gateway check` tells a missing automatic file (`none yet`) from one it cannot read (`cannot read (<reason>)`), and warns about automatic files of namespaces that are no longer `jwt` namespaces in the configuration (they hold private keys and a namespace of the same name would accept them again; delete them once every unit has dropped the namespace)
- Without `[stats] dir`, the location follows the `XDG_STATE_HOME` of the process that reads the configuration, so a unit and a helper started with a different environment may look at different files. Write `[stats] dir`, or run `check` in the same environment as Claude Code and compare the `automatic keys` path
- `auth token` enforces `max_token_ttl`; `auth sign --key <the automatic file>` does not. A long token minted that way stops working as soon as the gateway deletes the key (successor + `max_token_ttl` + 1 hour), whatever its `exp` says. Use automatic keys through `auth token`
- At startup, and whenever the newest automatic key is `key_rotation` old or there is none, the unit appends a new key. Its kid is `<ns>-<date>-<4 hex digits>` (for example `lab-2026-10-06-3fa9`) and its `max_token_ttl` is the smaller of `key_rotation` and `max_ttl`
- An old automatic key is deleted once its successor has existed for the old key's `max_token_ttl` plus 1 hour (by writing a temporary file and renaming it). Only lines carrying the mark are deleted; `keys_file` is never touched
- When the automatic file cannot be read or is broken, the next time the rotation reads it (at startup, at a rotation or deletion time, or on `daemon reload`) it moves the file aside to `<ns>.jwks.jsonl.broken.<UTC date and time>` (for example `lab.jwks.jsonl.broken.20261006T070000Z`; `.1` and so on is added when the name is taken) and starts over with one new automatic key, logging a warning with where the file went. Tokens signed with the earlier automatic keys are then refused, and a client using `auth token` as its helper gets a 401 and fetches a new token. The moved file is never deleted (it may hold private keys); look into the cause, then delete it by hand
- The time of the next step is computed from when the keys were made, and a timer is set for it (each sleep lasts at most 1 hour, so that the wall clock corrects for macOS's monotonic clock stopping during sleep). `daemon reload` also makes it check every namespace again
- Units sharing a `[stats] dir` (such as stable and unstable) coordinate on the same file with a flock on `.lock`; whichever goes first, exactly one key is added
- Versions that do not read the automatic keys (0.67.0 and earlier) refuse their tokens with `unknown_kid`. Switch clients to `auth token` only after every unit they may reach runs a newer version. A configuration that writes `key_rotation` cannot be read by older versions either

## Prompt cache strategy (`[[ns.<name>.cache]]`)

Each namespace can say how the `cache_control` of a forwarded body is treated (DR-0024). Rules are ordered like `routing` — model globs, first match wins — and are matched against the model name after aliases are resolved.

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

| Field | Default | Meaning |
| --- | --- | --- |
| `models` | (required) | Patterns this rule applies to. An empty list is a config error |
| `main` | `passthrough` | Strategy for requests from the main conversation |
| `sub` | `passthrough` | Strategy for requests from a subagent |
| `keepalive_horizon` | `8h` | How long `keepalive` keeps resending a series |

The strategies:

| Value | Behavior |
| --- | --- |
| `passthrough` | The body is left alone |
| `none` | Every `cache_control` is stripped (for one-shot calls) |
| `5m` | Every breakpoint loses its `ttl` (= the default five minutes) |
| `1h` | Every breakpoint gets `ttl: "1h"` |
| `keepalive` | The body is written like `1h`, and when the conversation stops **the gateway sends the last forwarded body again, unchanged**, carrying the cache into the next hour. Nothing has to receive it and no answer is expected, so it works under `sub` too (DR-0027) |

`keepalive_horizon` can be written two ways:

| Form | Example | Meaning |
| --- | --- | --- |
| Hours | `"12h"` | Twelve hours. A whole number followed by `h` |
| Share | `0.3` | Three tenths of the **break-even time**. Any number above 0 (1 and up is allowed) |

The break-even time is `(1h write rate / cache read rate) x 55 minutes` — the point where resending for that long costs as much as rebuilding the cache once. It follows from the model's prices alone (80 pings, 73.3 hours, for Fable 5.1; 40 pings, 36.7 hours, for Opus 5.5; 20 pings, 18.3 hours, for Opus 5), so a share applies the same judgement to models that cost differently (`0.3` is 22 hours on Fable 5.1, 11 hours on Opus 5.5, and 5.5 hours on Opus 5). Measured against the last seven days, **0.2 to 0.35** is the useful range (`scripts/keepalive-horizon-sim.py`).

A model without both a 1h write rate and a cache read rate in the price table (a model the table does not cover, or an OpenAI row, which has no per-TTL cache write rate in the table) cannot turn a share into hours, so it falls back to the default of eight hours; the startup log and `llm-gateway check` name those combinations.

Only `cache_control` is touched; breakpoints are never added or moved. A request counts as a subagent (`sub`) when its `metadata.user_id` carries `parent_session_id`. Without one, the billing header in the first `system` block decides: any `cc_entrypoint` other than `cli` (`sdk-cli`, from `claude -p`) is a one-shot call (`oneshot`), while `cli` or no header at all is the main conversation (`main`). A caller that cannot be read (`unknown`) is treated as the main conversation. **The `sub` side applies to both `sub` and `oneshot`** — neither is continued, so treating them as a conversation to come pays nothing back.

### Running keepalive

A `keepalive` series keeps its last forwarded request in `<stats dir>/keepalive/<session>.<series>.json` and sends it again every 55 idle minutes with `max_tokens` set to 1. The answer is discarded (the cost is one output token plus a cache read of the whole prefix). What is kept is picked up again after a restart (`stats.dir` defaults to `~/.local/state/llm-gateway/stats`); a series is dropped once its cache has expired or its `keepalive_horizon` has passed.

What gets kept is the real request — the one carrying tools — and only when it actually landed on the cache. A series whose usage reports a miss is not kept, and any existing entry is dropped: resending a body with no cache to extend would only spend the full input again. When the route it last used (namespace / model / credential) is down, nothing is sent, and it tries again 55 minutes later.

**What is kept is the conversation body itself** (DR-0027 decision 4). There is no consent flag, no encryption, no masking — the same host already holds the session transcripts in full, so guarding only this one place would protect nothing. Treat the directory as holding conversation content. A series whose body exceeds 8MB is not kept, and is not extended.

### Requests that did not land

A request that did not land on the cache — not kept at the entrance, or dropped because a replay came back `none` — is set aside for study under `<stats dir>/keepalive/uncached/<session>.<series>.<sent at>.json`. It holds what the kept request holds (body, headers, model, route, namespace, session, series) plus the evidence: the usage read from the answer, the `cache` word, the response status, and where it was dropped (`entry` / `keepalive`).

```toml
[stats]
uncached_keep = 50   # how many to keep, newest first (default 50)
uncached_days = 7    # for how many days (default 7)
```

Anything past `uncached_keep` entries or older than `uncached_days` is dropped when a new one is written and again on startup. Setting either to `0` turns this off (what is already there is left alone). **These files hold the conversation body too**, with no more protection than the kept requests.

Several processes may share the directory. The `.lock` beside a series is taken right before sending, so only one of them ever touches it. On startup each process only reads its own naming (`<session>.<series>.json`) and ignores anything else in the directory. Prefer a priority policy (Caddy's `lb_policy first`) or sticky routing keyed on the `X-Claude-Code-Session-Id` header; round-robin also works correctly (the kept request is shared, so whichever process handles it sends the same one).

`POST /llm-gateway/keepalive/pause`, given that conversation's `session_id`, drops the kept request and stops resending. There is no separate resume endpoint — one real request from that conversation puts the kept request back. What is kept for a conversation, and when it is resent next, is read with [`GET /llm-gateway/sessions/{session_id}`](#get-llm-gatewaysessionssession_id); a paused conversation answers `series: []` there.

A resent request appears in the forwarding notices (DR-0012) with `origin: "keepalive"`, and is counted in usage / stats like any other request.

## Forwarding

### `POST /{ns}/v1/messages`

Relays to the Anthropic Messages API unchanged. The response is streamed without buffering, so `"stream": true` SSE passes straight through.

- Authentication: as configured for the namespace
- Request body limit: 64 MiB
- `model` selects a route according to the namespace routing, and is resolved to a real model name where needed before being handed to the upstream

When the namespace configures `thinking_display`, `thinking.display` is overridden — but only for requests where the client stated `thinking` (DR-0016). Requests without `thinking`, with `thinking.type` of `"disabled"` / `"between_tools"` (the latter accepts no field besides `type`, and adding `display` makes it a 400), with `tool_choice` of `any` / `tool`, or ending in an assistant message (prefill) are left completely untouched.

```bash
curl -sS http://127.0.0.1:8402/ns-personal/v1/messages \
  -H 'authorization: Bearer <token>' \
  -H 'content-type: application/json' \
  -d '{"model":"opus","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}'
```

#### Thinking in a session that crosses accounts or models (`account_bound_thinking` / `on_thinking_crossing`)

Thinking that comes back in the history can only be read by the model that generated it, and for some models only on the account that generated it (by default the models the official Preserved thinking page lists: Fable 5.2 / Mythos 5.2 / Opus 5.6 / Sonnet 5.6 / Sonnet 5.5 / Haiku 5.5, each written as its plain name (`claude-haiku-5-5`) and its dated form (`claude-haiku-5-5-*`)). Thinking that cannot be read is silently dropped by the API (still a 200). For each line of thinking, the gateway remembers which account and model each request with thinking in its history passed through (its sources), and treats a request as crossing when its destination disagrees with those sources: the sources include another model, or, for a model whose thinking is bound to the account, another account. What happens to a crossing request is chosen per namespace with `on_thinking_crossing` (DR-0035).

- A line of thinking is the conversation (session) plus, for a subagent, its agent (`x-claude-code-agent-id`). A subagent names the same conversation as the main agent but keeps its own history, so a subagent running on another model never makes the main agent cross. A request that names no agent belongs to the main line
- Only requests whose history (assistant content) has `thinking` / `redacted_thinking` count. The request's `thinking` setting is not looked at, so switching to a model with thinking disabled still treats the history's thinking as crossing. Side calls in the same conversation (permission checks or summaries) carry no history and are not counted as sources
- Accounts are told apart by credential (a route without a credential counts as its route name). Models are told apart by the resolved model name as-is
- A conversation on a model whose thinking is bound to the account tries every route of the account that first returned a 2xx for that model (the starting account) first. The spend-down promotion (`spend_down_within`) does not cross this either

```toml
# Write these at the top level of the file (before any [table])
account_bound_thinking = ["claude-sonnet-5-5", "claude-sonnet-5-5-*"]  # writing it replaces the default, [] disables. Same patterns as routing models. Top level only
on_thinking_crossing = "drop_thinking"          # default for every namespace

[ns.personal]
on_thinking_crossing = "thinking_as_text"       # overrides it for this namespace only
```

`on_thinking_crossing` is taken from the namespace, then the top level, then `drop_thinking`. The sources are shared across namespaces; when the same conversation passes through another namespace, that namespace's value applies.

| `on_thinking_crossing` | Behavior |
|---|---|
| `stay` | A conversation on a model whose thinking is bound to the account tries only the routes of the starting account, and when none is available returns the same 429 + `retry-after` as when every route is denied. A model change (the client's choice) is not stopped, and the body is sent unchanged |
| `drop_thinking` | Moves to another account when every route of the starting account is unavailable. A crossing request is sent with the body unchanged (the API drops the history's thinking) |
| `thinking_as_text` | Moves to another account when every route of the starting account is unavailable. From the first crossing on, every request of that conversation sends the history's `thinking` as an assistant `text` (the body alone, keeping its newlines and dropping only trailing newlines and spaces; `redacted_thinking` and empty thinking are dropped). The conversation's prompt cache is rebuilt once at the first conversion |

The sources are saved in `thinking-sources/sources.json` under `[stats] dir`, shared by the units that use the same directory (stable / unstable), and survive a restart and a configuration reload; they are forgotten 24 hours after the line last passed with a 2xx.

#### Claude Code's `/low-priority` (`anthropic-usage-limit: slow`)

Claude Code's `/low-priority` lets you keep working at a lower priority after hitting the regular (5h) limit, using your weekly limit. When it is on, requests carry `anthropic-usage-limit: slow`; the upstream answers a busy request with 429 (`slot_busy`) / 529 and puts how long to wait in the `anthropic-ratelimit-unified-slow-*` response headers. Claude Code reads them, waits on its own, and sends the request again.

The gateway treats a request with this header differently from a regular one in these ways (DR-0036). Nothing needs to be configured.

- **A 429 / 529 is returned as-is, headers included, instead of moving to the next route**. Moving to another credential would spend another subscription's limit on a request that would have gone through after waiting. The other low-priority states (`weekly_limit` / `budget_exhausted` / `ineligible` / `off`) are returned the same way, and Claude Code stops and tells you. To carry on, turn `/low-priority` off and send at the regular priority (a regular request still moves to the next route as before)
- **The refusing route is not held back**. A 2xx does not lift the hold that regular requests see either (passing at the low priority does not mean the regular limit has reopened)
- **When holds cover every route, the gateway does not answer with its own 429**: it tries the upstreams in the configured order. The gateway's own 429 carries none of the headers Claude Code reads to wait. While any route is available, it picks the same route a regular request would
- **`pace_cap` does not hold it back**. You chose to borrow ahead from the weekly limit
- 401 / 403 / 5xx and routes refused for OAuth use by the organization (`org_not_allowed`) are handled as for a regular request

Such requests carry `low_priority: true` in the `request` notice of [`GET /llm-gateway/events`](#get-llm-gatewayevents); that is how you can tell `/low-priority` is taking effect through the gateway.

The upstream response is returned as-is (`{"type":"message","content":[...]}`). When the gateway itself refuses, it answers with JSON in the Anthropic error shape.

```json
{"type": "error", "error": {"type": "invalid_request_error", "message": "..."}}
```

Errors:

| Situation | Status | `error.type` |
| --- | --- | --- |
| Namespace token mismatch | 401 | `authentication_error` |
| Body unreadable / not JSON | 400 | `invalid_request_error` |
| Body cannot be translated into the route's format (e.g. a `document` block inside `tool_result` on an OpenAI route), or has no `model` | 400 | `invalid_request_error` |
| Unknown namespace | 404 | `invalid_request_error` |
| Model on no route | 404 | `not_found_error` |
| Every route failed / upstream unreachable | 503 | `api_error` |
| The upstream answered but its response could not be used (unexpected stream shape, too large, broken off while reading) | 502 | `api_error` |
| A problem in the gateway itself or its configuration | 500 | `api_error` |

### `POST /{ns}/v1/responses`

The entry point for clients that speak the Responses API (the codex CLI, DR-0025). The body is passed to the upstream untouched apart from resolving the `model` alias, and the answer is streamed back without translation. The only thing the gateway replaces is authentication — the client's `Authorization` is dropped and the route's `codex_oauth` credential supplies the token and `chatgpt-account-id`.

- Authentication: as configured for the namespace (whatever token the client names never reaches the upstream)
- Only routes that speak the Responses API (`provider = "openai"`) are eligible. When the model has no such route the answer is 404 (`no route for model ... can carry a responses request`) — deliberately worded apart from "model on no route", because the same model may well be reachable through `/v1/messages`
- Prompt cache strategies (`[[ns.<name>.cache]]`) do not apply. `cache_control` belongs to the Messages shape and has nowhere to live in this body
- Events (`/llm-gateway/events`) carry `origin: "codex"`
- Spending shows up in `/llm-gateway/stats` and `/llm-gateway/usage` exactly as it does for Messages traffic

#### Pointing the codex CLI at the gateway

Add a custom provider to `~/.codex/config.toml` (or `CODEX_HOME/config.toml`). `model_provider` / `model_providers` have no effect in a project's `.codex/config.toml`, so write them in this per-user file. The gateway discards whatever `env_key` resolves to, so **any value works unless the namespace sets `auth_token`** (in which case use that token).

```toml
model = "gpt-5.6-sol"
model_provider = "llm-gateway"

[model_providers.llm-gateway]
name = "llm-gateway"
base_url = "http://127.0.0.1:8402/ns-personal/v1"
env_key = "LLM_GATEWAY_API_KEY"
wire_api = "responses"
```

The provider id cannot be `openai`, `ollama` or `lmstudio` (the codex CLI reserves them).

```bash
LLM_GATEWAY_API_KEY=dummy codex exec -m gpt-5.6-sol --skip-git-repo-check 'hi'
```

For a `jwt` namespace, have `[model_providers.<id>.auth]` run `llm-gateway auth token` as its `command` instead of using `env_key` ([`auth`](#auth--keys-and-tokens-for-jwt-namespaces)). The codex CLI sends the one line the command prints to stdout as `Authorization: Bearer` and runs it again every `refresh_interval_ms` (5 minutes by default) — the same fetch-a-short-lived-token shape as Claude Code's `apiKeyHelper`.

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

- The `auth` table cannot be combined with `env_key`, `experimental_bearer_token` or `requires_openai_auth`
- `command` is looked up on `PATH`, but `args` does not go through a shell, so `~` is not expanded. To read a configuration other than the default (`$XDG_CONFIG_HOME/llm-gateway/config.toml`), add `"--config", "<absolute path>"`
- Make the token's lifetime (`--ttl`, 1 hour by default) longer than `refresh_interval_ms`. A shorter one expires before the next run and is sent anyway, earning a 401
- The command has to finish within `timeout_ms` (5 seconds by default). `auth token` only reads local files and signs, so it never waits on the daemon

The codex CLI sends a `Session-Id` header, so route affinity works the same way as it does for Messages traffic.

### `POST /{ns}/v1/messages/count_tokens`

The same relay as `/v1/messages`. Asks the upstream for a token count estimate.

```bash
curl -sS http://127.0.0.1:8402/v1/messages/count_tokens \
  -H 'content-type: application/json' \
  -d '{"model":"opus","messages":[{"role":"user","content":"hi"}]}'
```

### `GET /{ns}/v1/models`

The models available from that namespace, as shown in a client's model picker. What is visible depends on the namespace routing configuration.

- Authentication: as configured for the namespace

```bash
curl -sS http://127.0.0.1:8402/ns-personal/v1/models
```

```json
{"object": "list", "data": [{"id": "claude-opus-5", "object": "model", "type": "model"}]}
```

## Pass-through (`/{ns}/{upstream}/{rest}`)

Relays a request unchanged to an upstream you registered (DR-0030 §2 / §4 / §5). The gateway swaps only the authentication: it drops the client's `Authorization` (and, when the secret goes into a named header, the client's value of that header), sets the registered secret, and passes the method, the rest of the headers, the body, the status, the response headers and the response body (SSE included) through untouched. `Host` is the upstream's.

```toml
[upstreams."api.x.ai"]      # the name; by convention the API's FQDN, any label is allowed
url = "https://api.x.ai"    # the origin; <rest> is appended to it as-is (a path prefix is allowed)
secret = "xai"              # the id of a static secret (secrets/xai.json)
auth = "bearer"             # how to send it: "bearer" (Authorization: Bearer) or { header = "x-api-key" }
allow = ["GET /v1/models", "POST /v1/chat/completions", "GET /v1/files/*"]

[secret_store]
type = "file"               # default directory: $XDG_STATE_HOME/llm-gateway/secrets/<id>.json
```

A secret file is kept apart from credentials. Its smallest form is `{"type":"static","payload":{"value":"..."}}`; `priority` / `disabled` may be omitted and are written back omitted. A change to the file is picked up on the next request (the file version, DR-0010).

- URL: `/ns-<ns>/<name>/<rest>`, always under a namespace. The namespace token is checked as on the LLM paths
- **A namespace relays only what its own allow list names** (`[ns.<name>.allow]`, below). A namespace without one relays nothing
- Names may contain only letters, digits, `.`, `_` and `-`. `v1`, `llm-gateway` and `llm` are reserved and refused when the configuration is read
- `allow` entries are `"METHOD path-pattern"` (`*` matches any run). Only the path of `<rest>` is matched; the query string is passed on as-is
- A `<rest>` that could be read as another path upstream is refused with **404** before the allow list is consulted: an empty segment (`//`), a `.` or `..` segment, a `\`, or an encoded `/` `\` `.` inside a segment (`%2F` / `%5C` / `%2E`, either case). Send the plain path; the gateway does not normalize it for you. A trailing `/` is fine
- A redirect (3xx) from the upstream is **not followed**; it is returned to the client as it is, `Location` included, so the gateway never leaves the registered upstream
- Not configured, or no allowed path matches: **404**. The path matches but the method does not: **405**. The secret cannot be read, or the upstream cannot be reached: **502**. In the first three cases nothing is sent to the upstream
- Each relay is announced on `/llm-gateway/events` as a `passthrough` event (`ns` / `upstream` / `method` / `path` without the query / `status` / `duration_ms` / `secret`). When the gateway itself refused, `refused` says why: `unknown_upstream` / `unsafe_path` / `ns_allow` / `upstream_allow` / `secret` / `unreachable` / `rate_limited` / `ratelimit_unavailable` (absent when the upstream answered, whatever its status). On a refusal, `status` is the refusal's status code returned to the client (404 / 405 / 429 / 502 / 503). Nothing is added to the daily totals

### Limits (`[secrets.<id>] limits`)

The gateway counts requests itself, per secret, and stops them before the upstream does (DR-0030 §3). The limit belongs to the secret, not to the upstream: two upstreams that share a secret share its limit.

```toml
[secrets.xai]
limits = [
  { requests = 60,  per = "minute" },
  { requests = 1000, per = "hour" },
  { requests = 5000, per = "day", tz = "America/Los_Angeles" },
  { requests = 100000, per = "month", tz = "+09:00" },
]
```

- `per` is `"minute"`, `"hour"`, `"day"` or `"month"`. Windows are fixed. Minutes and hours are cut on whole UTC minutes / hours (`tz` is refused on them) and their counts live in memory, starting over when the gateway restarts
- Days and months are cut at local midnight in `tz` (an IANA name or a `±HH:MM` offset; UTC when omitted). A DST day is 23 or 25 hours long and keeps the same limit. Their counts survive a restart: each gateway writes its own count to a file under `[ratelimit] dir` (default `$XDG_STATE_HOME/llm-gateway/ratelimit`) **before** sending, and every request sums the files of all gateways sharing that directory
- If another gateway's count cannot be read, or this gateway cannot write its own, the request is refused with **503** (`Retry-After: 60`) and nothing is sent. The limit is not known to be used up, so it is not a 429. The event carries `refused: "ratelimit_unavailable"`
- Gateways sharing a directory can pass a day / month limit by at most (number of gateways − 1) requests when they count at the same instant
- Each gateway's file is named after its listen address, and two gateways cannot listen on the same address, so a file has only one writer and needs no lock
- A window's count is removed from the file once the window ended more than one window ago. The current, the previous and any later window are kept, so a clock that steps back to the previous day or month finds its count still there
- Every declared limit must have room; if any one is used up, the request is refused. A request is counted when the gateway sends it, whatever the upstream answers. Requests refused earlier (allow lists, an unreadable secret) are not counted
- When the limit is used up: **429** with `Retry-After` (seconds until the latest-ending full window reopens), and nothing is sent to the upstream. The event carries `refused: "rate_limited"`, `bucket` (for example `minute`) and `retry_after_secs`
- Responses on a limited secret carry `X-RateLimit-Limit` / `-Remaining` / `-Reset` for the tightest limit (the lowest remaining share). `-Reset` is the seconds until that window ends. These are the gateway's own numbers: an upstream's headers of the same names (and its `Retry-After`) are dropped so the two are never mixed

### Namespace allow list (`[ns.<name>.allow]`)

```toml
[ns.app1.allow]
"api.x.ai" = ["GET /v1/models", "POST /v1/chat/completions"]
"api.example.com" = ["GET /v1/*"]
```

The keys are `[upstreams.<name>]` names; the values use the same `"METHOD path-pattern"` form. The method must be written out (`*` as a method is refused when the configuration is read), so every method with a side effect is named on purpose.

The two lists answer different questions: `[upstreams.<name>].allow` is what the key may be used for through the gateway, and `[ns.<name>.allow]` is what the holder of that namespace's token may use. A request goes out only when **both** allow it; a namespace cannot widen what the upstream allows. The namespace list is checked first, and a request it refuses gets the same 404 as an unknown upstream, so a namespace cannot tell which upstreams exist beyond its own list. It does not apply to the LLM paths (`/ns-<ns>/v1/...`).

```bash
curl -sS http://127.0.0.1:8402/ns-personal/api.x.ai/v1/models -H 'authorization: Bearer <namespace token>'
```

## Operations

These live under `/llm-gateway/` so they never collide with upstream API names (DR-0006). The ones that read conversations, credentials and usage, and the one that stops a keepalive, ask the caller for a signature once at least one `[callers.<name>]` is written; the rest trust the boundary drawn in front ([Signed callers](#signed-callers-callersname)). The same endpoints are also served on a Unix socket for the operator, without the signature ([The operations socket](#the-operations-socket-server-unix)).

**Every moment these endpoints report is a single number in Unix milliseconds.** The same instant is never spelled a second way, so rendering it for a human is the receiver's job. Only fields whose name carries a unit (`window_seconds`, `cache_ttl_secs`) are *durations*, and those are in seconds.

### Signed callers (`[callers.<name>]`)

A caller signs each request with its own short-lived Ed25519 key, and the gateway checks it against the public keys the caller publishes as a JWKS (DR-0043). Nothing secret is shared: the gateway is told only where the caller's JWKS lives, and the caller revokes a key by taking it out of its JWKS.

| Signature required | No signature |
| --- | --- |
| `GET /llm-gateway/sessions`<br>`GET /llm-gateway/sessions/{session_id}`<br>`GET /llm-gateway/usage`<br>`GET /llm-gateway/status`<br>`GET /llm-gateway/stats`<br>`GET /llm-gateway/events`<br>`POST /llm-gateway/keepalive/pause` | `GET /llm-gateway/healthz`<br>`GET /llm-gateway/version`<br>`GET /llm-gateway/self`<br>`GET /llm-gateway/login`<br>`GET /llm-gateway/login/{name}/start`<br>`POST /llm-gateway/login/{name}` |

- **With at least one `[callers.<name>]`**, every endpoint in the left column refuses a request without a valid token, `Authorization` missing included. There is no setting that lets unsigned requests through
- **With no `[callers]`**, nothing is checked and `Authorization` is not even read: the boundary in front (tailnet, a reverse proxy) is trusted, as for every endpoint in the right column
- The right column is asked by the supervisor (`daemon status` reads `/self` and `/version`, `restart` waits on `/healthz`), which holds no caller key, and by a browser (`login`), which cannot sign. When a reverse proxy exposes the gateway beyond the trusted network, expose only the left-column endpoints an outside caller reads and keep the right column inside

```toml
[callers.ccmsg]
jwks_url = "https://ccmsg.example/.well-known/jwks.json"   # required; where the caller publishes its public keys
iss = "ccmsg"                                              # optional; defaults to the table name
```

- `jwks_url` must be `https://` and carry neither userinfo nor a fragment
- `iss` is compared exactly with the token's `iss`, and picks whose keys verify the token: a token naming one caller's `iss` is checked only against that caller's keys
- `llm-gateway check` refuses: a `jwks_url` that is not an https URL or carries userinfo or a fragment, an empty `iss`, two callers with the same `iss`, two callers with the same `jwks_url` (either could then sign as the other), and a caller name that is not letters, digits, `.`, `_` and `-` (or starts with `.`). It does not fetch `jwks_url`; a URL that cannot be fetched shows up in the unit's log once it runs
- `[callers]` can be changed with `daemon reload`: keys of added callers are fetched, keys of removed ones dropped, and emptying it stops the checks
- A unit running a version that does not know `[callers]` refuses the whole configuration. When stable and unstable read the same file, write `[callers]` only once both run a version that knows it

#### Making a token

The caller signs every request on its own (it does not reuse a token across requests) and sends it as a Bearer token:

```
GET /llm-gateway/sessions/0f3c6d1a-… HTTP/1.1
Authorization: Bearer <compact JWS>

header:  {"alg": "EdDSA", "kid": "<kid>", "typ": "request+jwt"}
claims:  {"iss": "ccmsg", "aud": "GET /llm-gateway/sessions/0f3c6d1a-…", "iat": 1785600000, "exp": 1785600010, "jti": "<optional>"}
```

| Part | What to put |
| --- | --- |
| `alg` | `EdDSA` or `Ed25519`. When the JWK in the JWKS carries `alg`, the same value |
| `kid` | The `kid` of the signing key in the caller's JWKS |
| `typ` | `request+jwt` (compared case-insensitively; `application/request+jwt` also matches). Namespace tokens (`JWT`) do not pass here |
| `iss` | The caller's `iss` (`[callers.<name>] iss`, or the table name) |
| `aud` | The method as sent (`HEAD` for a HEAD request), one space, and the path **exactly as it is on the request line**: still percent-encoded, without scheme, host or query. `GET /llm-gateway/sessions?ns=personal` signs `GET /llm-gateway/sessions`; a session id `a b` sent as `/llm-gateway/sessions/a%20b` signs `GET /llm-gateway/sessions/a%20b` |
| `iat` | When it was signed (Unix seconds) |
| `exp` | `iat` + 10 |
| `jti` | Optional. When present, a string fresh for every request: a `jti` seen again before its `exp` is refused |

The gateway checks time in exactly two ways: `now < exp`, and `0 ≤ exp − iat ≤ 10`. There is no allowance for clock skew, an `iat` in the future is not refused, and `nbf` is not read, so keep both clocks synchronized by the OS. The query and the body are not covered by the signature. A reverse proxy in front must pass the path unchanged; a rewritten path no longer matches `aud`.

`events` is checked only on the request that connects. An open stream is not checked again and keeps flowing after the token's `exp`. A browser's `EventSource` cannot add the header, so it cannot open `events` on a unit with `[callers]`.

```bash
curl -sS https://gateway.example/llm-gateway/sessions -H "Authorization: Bearer $TOKEN"   # $TOKEN signed for "GET /llm-gateway/sessions" within the last 10 seconds
```

A refused request gets the same JSON error as namespace authentication, with one fixed `message` per status. Which check failed is never in the response; the unit logs it as a warning (`refused an operations caller` with the method, path, the `iss` the token claimed, and the reason).

| Status | Meaning | What the caller does |
| --- | --- | --- |
| 401 | No `Authorization` or a scheme other than `Bearer` (`Basic` …), an unknown `kid`, a signature that does not verify, an expired token, a reused `jti`, or keys the gateway can no longer trust | Sign again with fresh `iat` / `exp` and resend |
| 400 | The Bearer token cannot be parsed or carries `crit`, `alg` / `typ` / `kid` / `iss` / `aud` / `iat` / `exp` are missing or do not match this request (including `exp − iat` outside 0 to 10), or `jti` is not a string | Resending the same will not pass; fix how the token is made |

`WWW-Authenticate` follows RFC 6750: `Bearer realm="llm-gateway"` when the request carried no Bearer token (no `Authorization`, or another scheme such as `Basic`), `Bearer realm="llm-gateway", error="invalid_token"` on any other 401, and `Bearer realm="llm-gateway", error="invalid_request"` on 400.

```json
{"type":"error","error":{"type":"authentication_error","message":"caller authentication failed; sign the request again"}}
```

#### The caller's keys

- When a unit starts (and when `daemon reload` adds a caller), it fetches every caller's `jwks_url`. A failed fetch does not stop the unit; it is logged and tried again on the first request
- A token whose `kid` is not among the cached keys makes the unit fetch that caller's `jwks_url` again and check once more. Such fetches happen at most once every 30 seconds per URL; a token arriving inside that window is refused with 401 and passes once resent after the next fetch. Publish a new key in the JWKS before signing with it
- Every caller is also fetched again every 10 minutes
- A successful fetch replaces the caller's keys as a whole (a `kid` no longer listed stops passing). A failed fetch keeps the previous keys, trusted until 66 minutes after the last success; past that, every token of that caller is refused with 401, and each such request also triggers a fetch (with the same 30-second spacing)
- Only keys with `kty: "OKP"`, `crv: "Ed25519"`, `use: "sig"` (when present) and `alg` `Ed25519` / `EdDSA` (when present) are taken; other keys are skipped with a warning, and a `kid` listed twice is skipped. The fetch follows no redirect, gives up after 5 seconds, reads at most 64 KiB, and is not retried on the spot
- Seen `jti` values are kept per unit in memory until their `exp` (stable and unstable do not share them; a restart forgets them). Past 65,536 entries a `jti` is still checked but not recorded

### The operations socket (`[server] unix`)

Besides `[server] listen`, a unit serves the same endpoints on a Unix domain socket. This is what the operator reads: the CLI (`usage`, `stats`, `upstream status`) and `curl` by hand. The socket asks for no caller signature even when `[callers]` is written; who may connect is decided by the socket itself (DR-0043).

```toml
[server]
listen = "127.0.0.1:11301"
unix = "~/.local/state/llm-gateway/daemon/http/unstable.sock"   # optional; this is what the unit `unstable` opens by default
```

- By default each unit opens `$XDG_STATE_HOME/llm-gateway/daemon/http/<unit>.sock` (next to its control socket, named after the unit), so two units built on the same base configuration do not fight over one socket
- The socket file is mode 0600, and a connection is accepted only when the connecting process runs as the same user as the unit (`getpeereid` on macOS, `SO_PEERCRED` on Linux); anyone else is disconnected before HTTP is spoken. A missing parent directory is created with mode 0700; an existing one keeps its mode, but it must be owned by the unit's user and not writable by group or others (sticky included), or the socket is not opened — otherwise another user could swap the socket for a fake one the CLI would believe
- While the socket is open the unit holds a lock on `<path>.lock` next to it (left in place when the unit stops). A second unit pointed at the same path does not get the lock and does not open the socket
- At start, a socket left behind by a unit that died is removed. A socket some process still listens on, and a file that is not a socket, are left alone and the socket is not opened (the unit logs why and keeps serving TCP). The file is removed when the unit stops
- `llm-gateway check` refuses a `unix` that is not an absolute path (the unit and the CLI run in different directories). The default path depends on the unit's name, so `daemon add` checks it by the same rule
- The directory may be at any depth. The unit and the CLI open and reach a socket even past the Unix socket path limit (103 bytes on macOS, 107 on Linux). The CLI does so without forking, which can fail only in an unusual environment (a sandbox where neither `$TMPDIR` nor `/tmp` is writable, and on Linux no `/proc` either): it then reports `File name too long`, and a shorter path is needed. `curl --unix-socket` refuses such a path (`Unix socket path too long`), though; enter the socket's directory and pass just the name then (the second line of the example below)
- `unix` is taken when the unit starts; changing it needs `daemon restart`
- **Do not expose the socket through a reverse proxy.** Outside callers read the TCP endpoints, which ask for a signature once `[callers]` is written

```bash
SOCK=${XDG_STATE_HOME:-~/.local/state}/llm-gateway/daemon/http/unstable.sock
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/sessions
# when the path is too long for curl
(cd "$(dirname "$SOCK")" && curl -sS --unix-socket "$(basename "$SOCK")" http://localhost/llm-gateway/sessions)
```

The same request over TCP (`curl -sS http://127.0.0.1:8402/llm-gateway/sessions`) needs `-H "Authorization: Bearer $TOKEN"` signed by a caller's key on a unit with `[callers]` ([Making a token](#making-a-token)).

### `GET /llm-gateway/healthz`

Reports only that the process is alive. Touches neither credentials nor upstreams. Intended to be polled by a load balancer every few seconds.

```bash
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/healthz   # => ok
```

### `GET /llm-gateway/version`

Reports the version **this process is running**, not what is installed on disk (`{"version": "0.44.0"}`). Comparing the two is how `llm-gateway version` tells that a binary was replaced but never restarted.

```bash
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/version   # => {"version":"0.44.0"}
```

### `GET /llm-gateway/self`

Reports the state of **this running process**: its version, its start marker (`boot`, the start time in Unix ms; it changes on restart), and how many events (`/llm-gateway/events` and webhook) it dropped because a watcher could not keep up, counted since it started. `events.dropped` is present even when it is 0. While dumps (`dump`) are running, `dump` lists `{dump_id, ns, expires_at, bytes_written}` per series (without the directory). `daemon status` fills each row from this.

```bash
curl -sS --unix-socket "$SOCK" http://localhost/llm-gateway/self   # => {"version":"0.51.1","boot":1785320000000,"events":{"dropped":0}}
```

### `GET /llm-gateway/usage`

Usage per route (`[routes.<name>]`) (DR-0007). `credentials` holds one entry per route, in ascending order of route name: `name` is the route's name (not the name of a credential), and `type` is the `type` of the credential the route uses (`none` for a route without one). Two routes using the same credential make two entries. It reports utilization, reset times, and denial state — never tokens or organization ids.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `refresh` | absent | Only `true` / `1` starts an active probe |

By default it reports only what was read by riding along with forwarded traffic, so that **checking usage does not itself consume usage**. With `?refresh=true`, each route whose quota can be asked for is sent one minimal request to be read again, and what that cost is recorded under `probe`.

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

`denials` holds the denials the gateway is currently honoring, with their reason and scope (DR-0020). `limits` holds quotas asked for through the quota API, kept separate from the header-derived `snapshot` (the two do not necessarily describe the same quota). Fields with nothing to report are omitted entirely. `auth` is the state of the credential the route uses. When `auth.status` is `relogin_required` for a `claude_oauth` credential, `auth.login_path` gives the relative Web login page (the path carries the credential's name, not the route's). `auth.status` is `org_not_allowed` when the upstream refuses OAuth use for the whole organization: the login still works, so no `login_path` is offered. The refusal itself carries no reason, so when the route is first held the gateway asks the upstream (Claude's `/api/oauth/profile`) once for the subscription status and, if it answers, reports it in `auth.subscription_status` in the upstream's own words (for example, `past_due` means the payment is overdue). With `past_due`, `auth.hint` points to where to pay the overdue invoice; when the status could not be read or has another value, `auth.hint` carries a guess at the cause (an inactive subscription is one) rather than a verdict. Asking does not change how long the route is held.

### `GET /llm-gateway/status`

The official and observed state of the configured upstream services (DR-0021).

| Parameter | Default | Meaning |
| --- | --- | --- |
| `refresh` | absent | `true` / `1` re-fetches the official sources first |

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

`official` comes from the vendor status page; `observed` is what this gateway itself saw while forwarding. Both are shown so you can tell apart the cases where the official page says operational but traffic is not getting through — or the reverse.

- `official.source` is the kind of source: `statuspage_v2` (the status page is fetched), `link` (the page URL is only shown in `source_url`, and `state` is `unknown`), `none` (a route without a source; `source_url` is an empty string)
- `official.incidents` lists incidents in progress. `url` is the incident's own page; when the status page gives no per-incident URL, the field is omitted (the gateway does not make one up). `created_at` / `updated_at` are likewise omitted when the status page's time cannot be read. `scope` is `page` for an incident tied to no component (the whole page) and is omitted otherwise
- When fetching fails, `official.error` says why, and `state` and `incidents` keep the last values that were fetched
- `observed.state` is `reachable` (the latest observation succeeded), `failing` (the latest observation failed) or `unknown` (nothing observed, or the observation is older than the `[status]` observation lifetime)
- `observed.observed_at` / `expires_at` / `last_success_at` are always present, `null` when there is nothing. `expires_at` is when the observation stops counting as the current state (`observed_at` plus the observation lifetime). Only `last_failure` (the latest observed failure) is omitted when there is none

### `GET /llm-gateway/stats`

Daily usage totals (DR-0011, DR-0029): token counts per day × credential × model, plus a USD figure wherever a price table covers the model. Every model row carries a breakdown by who sent the request (`main` / `sub` / `oneshot` / `codex` / `keepalive` / `unknown`); the row itself is their sum. What was written is never kept.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `days` | `7` | Limit to the last N days. `0` for everything |

The default is 7 days because returning everything makes the response grow with time. A value that cannot be read as a number returns 400.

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

`total_usd` sums only the models the price table covers. If not a single row can be priced, the field is omitted — so the number shown is never mistaken for the whole bill.

`input` counts only the input that did not come from or go into the cache (`input_basis: "fresh"`); cache reads and writes have their own counts (`input.cache_read` / `input.cache_creation`). Upstreams disagree here — some report `input` as a total that already contains the cached tokens — so the stored files keep each upstream's own count and the gateway takes the cached part out when it answers, using the same price-table breakdown that the USD figure uses. A model the price table does not cover cannot be aligned: its `input` is left as recorded and marked `input_basis: "as_recorded"` (it may include cached tokens). In `llm-gateway stats` such cells, and any total they flow into, carry a `*` with a footnote under the table.

For a model whose prices depend on each request's prompt length (Haiku 5.5 charges five times as much on every kind of token for a request whose prompt is over 100,000 tokens; the OpenAI gpt-6 / gpt-5.6 models charge their Long prices on every kind of token for a request whose prompt is over 272,000 tokens), the requests over the threshold appear in the row and in each origin's breakdown as `long_context` (a share of the row's counts, shaped `{"tokens": {...}}`, with `input` counted the same cache-free way as the row). The USD figure prices that share at the higher prices and the rest at the regular ones. A prompt's length is input + cache read + cache write, and a request exactly at the threshold pays the regular prices. The gateway decides this per request when it records it, and the files keep which side each request went to: a price change still applies to past days, but a change of threshold does not, nor does a row added to the price table after the requests were recorded. The field is omitted when no request was over the threshold.

#### Usage history per window (files)

Under the same `[stats] dir` as the daily totals, `usage-history/<YYYY-MM-DD>.<writer>.jsonl` gets one line appended each time the utilization of a window moves — the `5h` / `7d` windows from response headers, and the windows the quota API returns, including per-model ones (DR-0044). There is no HTTP endpoint; read the files directly. The date is the local date of the observation and the writer is the listen address. Lines are written on the same 60-second save cycle as the daily totals and at shutdown. Old days are never deleted (removing them by hand is safe).

```json
{"observed_at":1785326460000,"credential":"claude-a","change":"step","source":"headers","window":"7d","utilization":0.31,"status":"allowed","reset":1785888000000,"window_seconds":604800,"from":0.30,"since":1785326400000,"tokens":{"claude-opus-5":{"requests":4,"tokens":{"input":120,"input.cache_read":480000,"output":3100}}}}
```

- `change`: `start` (this process saw the window for the first time; the baseline), `step` (the utilization went up), `rollover` (the window turned over or the value fell; the baseline is set again). An observation with an unchanged value writes no line
- `source`: `headers` is a window from the response headers, with the same fields as a window in the `snapshot` of `usage` (`window` names the field; the value is `utilization`, 0.0–1.0). `quota_api` is a window from the quota API, with the same fields as one entry of `limits[]` in `usage` (the value is `percent`, 0–100). The two are different yardsticks even for the same period
- In a `step`, `from` is the previous line's value, `since` is the previous line's time, and `tokens` is what this process sent with that credential in between (model → request count and tokens per kind; kinds and counting are the same as in the daily-total files)
- Only this process's own traffic is counted. Siblings sharing the credential (stable / unstable) have their own files, and use that bypasses the gateway (another machine, the web) appears nowhere

Per-model windows (such as the weekly Fable window) never appear in response headers, so the gateway asks the quota API (Claude's `/api/oauth/usage`, Codex's `wham/usage`) on a fixed period to keep their lines. It asks only the credentials this process has sent at least one request with since the last answer, and the query spends no tokens. The answer goes to the history and to the `snapshot` of `usage` (only for routes without a usable window); it is never used to hold a route back. A failed query is retried on the next period, repeated failures stretch the gap up to an hour, and a 429 makes it wait an hour.

```toml
[stats]
quota_poll_interval = "5m"   # how often to ask (default 5m). 0 turns it off; otherwise at least 1m
```

### `GET /llm-gateway/events`

Streams what happens on every forward, over SSE (DR-0012). You receive only what happens **after** you connect; there is no replay. A slow watcher that misses events does not stall the gateway (events are dropped and it moves on; the count is in `/llm-gateway/self`). A keep-alive is sent every 20 seconds.

`Access-Control-Allow-Origin: *` is set, so a browser can open it directly to watch on a unit without `[callers]` (a browser cannot send the signature, see [Signed callers](#signed-callers-callersname)). Neither bodies nor token counts are streamed.

```bash
curl -sSN --unix-socket "$SOCK" http://localhost/llm-gateway/events
```

```
event: request
id: 42
data: {"ts":1785326400000,"seq":42,"boot":1785320000000,"session_id":"s-1","ns":"default","model":"claude-opus-5","credential":"personal","status":200,"prefix":"3f9a1c02","origin":"main","cache_ttl_secs":3600,"cache_expires_at":1785330000000}
```

`seq` is a **gateway-wide sequence number**: it starts at 1 when the process starts and goes up by one for every event of any type (`request` / `response` / `cache_expired` / `passthrough`), so every watcher sees the same event under the same number. It is also sent as the SSE `id:`. A watcher that receives something other than the previous `seq` + 1 has missed events in between (the count of what was dropped is `events.dropped` in `/llm-gateway/self`; where the gap is shows in `seq`). The gateway keeps no history, so a reconnecting `Last-Event-ID` is ignored and nothing is replayed. `boot` identifies the process start (Unix ms, the same value as `boot` in `/llm-gateway/self`); when it changes, `seq` has restarted from 1 and the jump is not a loss. Webhook deliveries carry the same two fields on every item.

In a namespace that authenticates with `jwt`, `request`, `response` and `passthrough` events also carry `subject` (the token's `sub`) and `kid` right after `boot`, for example `{"ts":…,"seq":42,"boot":…,"subject":"kawaz-mbp","kid":"claude-mbp-2026-09","session_id":"s-1",…}`. In other namespaces the two fields are absent. A request refused by namespace authentication produces no event.

A request from a Claude Code subagent also carries `agent_id` (the value of the `x-claude-code-agent-id` request header) right after `session_id`. A subagent names the same `session_id` as the main agent, so this field tells which agent of the conversation sent the request. It is omitted for the main agent and for clients that do not name one. `response` events carry the same value.

`prefix` is an 8-digit hash of the first block of the system prompt, marking which conversation series a request belongs to; when it cannot be derived, the field is omitted. `origin` says who asked (`main` / `sub` / `oneshot` / `unknown`; a request received in the Responses shape is `codex`, and the gateway's own resend is `keepalive`). It is read from the shape the request came in, not from the route it goes to: a Messages request sent to an openai route still reads as `main` / `sub`. `cache_ttl_secs` is **how long the prefix this request leaves behind lives**, in seconds: it follows the strategy that was applied, and for an untouched body it reads the `cache_control` that was sent (3600 when any breakpoint carries `ttl:"1h"`, otherwise 300). `cache_expires_at` is that moment. A request that leaves no breakpoint omits both, and so does an attempt the upstream refused (non-2xx): it placed no cache, so it promises no lifetime and carries none of the `cache_*` fields below either. If routes were skipped during route selection, `skipped` lists each credential and the reason. `thinking_as_text` is `true` on a request that sent the thinking of a conversation crossing accounts or models as text, and `thinking_dropped_by_switch` is `true` on a request that `stay` / `drop_thinking` sent unchanged for a crossing conversation (the history's thinking is expected to be dropped by the API); otherwise the fields are omitted (see [Thinking in a session that crosses accounts or models](#thinking-in-a-session-that-crosses-accounts-or-models-account_bound_thinking--on_thinking_crossing)). `safeguards_dropped` is `true` on a request whose `safeguards` (the field Claude Code uses to ask the server to review auto mode actions) the answering route could not carry upstream (an openai route), and is omitted otherwise. That response carries no review result (`safeguard_results`), and Claude Code then stops asking the server for review, in the main agent and every subagent, until the process restarts (`/status` shows Auto mode server as Disabled). The gateway does not make up a result (that would forge a safety verdict). The same request also logs a warning listing the dropped fields with the conversation, agent, model and route. `low_priority` is `true` on a request the client sent at the low priority (Claude Code's `/low-priority`) and is omitted otherwise. Such a request does not move to the next route on a 429 / 529, so a refusal in the stream does not mean the routes ran out (see [Claude Code's `/low-priority`](#claude-codes-low-priority-anthropic-usage-limit-slow)).

A request the `keepalive` strategy will keep also carries the shape of its resend chain (all omitted for a request that will not be kept). What is kept is written only after the response finishes, but **these fields are there from the very first request** — the projection follows from the values at send time alone. When a request turns out to have landed on no cache, the `cache_expired` that follows withdraws the promise it made:

| Field | Meaning |
|---|---|
| `cache_since` | Where the chain starts: the last real request on this series |
| `next_keepalive_at` | When the next resend is due (omitted once no more go out) |
| `cache_count` | Which link this request is (a real request is 0, the k-th resend is k) |
| `cache_until` | **How far a resend can carry the cache**: when the hour the last one buys runs out |
| `cache_until_count` | How many resends the chain will send in total |
| `cache_breakeven_until` / `cache_breakeven_count` | The same, counted to the break-even time (omitted when the model has no known price) |

Where `cache_expires_at` is when the hour this one request bought runs out, `cache_until` is when the hour the *last* resend buys runs out. Resends go out every 55 minutes, and the one that crosses `keepalive_horizon` is the last. If a resend cannot go out, the cache dies earlier than this, so a watcher overwrites it with the latest notice.

When the response body closes, a second notice says how the turn ended.

```
event: response
id: 43
data: {"type":"response","ts":1785326412000,"seq":43,"boot":1785320000000,"request_ts":1785326400000,"session_id":"s-1","prefix":"3f9a1c02","ns":"default","model":"claude-opus-5","credential":"personal","origin":"main","status":200,"stop_reason":"end_turn","aborted":false,"cache":"hit"}
```

`request_ts` is the `ts` of the matching `request` notice, so the two pair up one to one even when several requests run on the same conversation. The identity fields (`session_id` / `agent_id` / `prefix` / `ns` / `model` / `credential` / `origin` / `status`) carry the same values as that notice. `stop_reason` is whatever word the upstream used (`end_turn` / `tool_use` / `max_tokens` …), passed through untouched; `end_turn` means that client is back to waiting for input. `aborted` says whether the body failed to reach its end (a client pressing Esc lands here) and is **always** present. A body that was cut short says nothing about how it ended, so `stop_reason` is omitted there.

`cache` says how the prompt cache actually worked for this request: `hit` (the cache that was there was read), `written` (nothing was left to extend, so the whole prefix was written), `partial` (part was read and the rest written on top), `none` (this request used no cache) or `unknown` (the usage could not be read). It is **always** present. The `cache_expires_at` of the `request` notice is an estimate made before sending, so a watcher overwrites it with this word. No token counts are included.

The notice goes out **only for the conversational endpoint** (`/v1/messages`). Counting tokens (`/v1/messages/count_tokens`) is a forward but not a turn, so it streams nothing. A request that did reach the conversational endpoint is announced even when the body was cut before a single byte arrived (`aborted: true`). A dialect with no single word for `stop_reason` (OpenAI) omits the field.

Every notice that promises a lifetime (a `request` carrying `cache_expires_at`) names that promise in `cache_notice`: 22 characters, freshly drawn per request. When a promised lifetime ends without being kept — the cache died first, across a suspend or a restart — a notice withdraws that name.

```
event: cache_expired
id: 57
data: {"type":"cache_expired","ts":1785330001000,"seq":57,"boot":1785320000000,"session_id":"s-1","prefix":"3f9a1c02","of":"kUu1xR4-tQ9nSp2Zc0dBvA"}
```

A receiver keeps the latest `cache_notice` per (conversation, series) and zeroes its countdown only when `of` matches it; otherwise it does nothing, because that promise has already been replaced by a newer one. Several gateways can watch the same series without confusing each other, since each names only its own promises. The end of the window it keeps resending for (`keepalive_horizon`) does not produce this notice: resending merely stops, and the cache the last resend placed lives on until `cache_until`.

To receive the same stream without holding a connection open (ccmsg on another host, say), write the endpoint roots under `[webhook]` and the gateway POSTs to them. Both `base_url` (one) and `base_urls` (several) are accepted, and **every notice goes to every endpoint** — the gateway does not pick a destination. Conversation ids are globally unique, so a receiver simply drops the conversations it does not know (DR-0012). One endpoint being down does not stop delivery to the others.

```toml
[webhook]
base_url = "http://127.0.0.1:7777"
base_urls = ["http://192.168.1.5:7777", "http://192.168.1.6:7777"]
```

### `GET /llm-gateway/sessions/{session_id}`

Reports the cache / keepalive state of one conversation (DR-0042): a copy of what the gateway keeps for it ([Running keepalive](#running-keepalive)) and of the limit marks on the routes it would use. `{session_id}` is the conversation id Claude Code sends in `X-Claude-Code-Session-Id`, percent-encoded in the path (a signed caller puts that encoded path in `aud`). Nothing is judged at the time of asking — whether a deadline has passed or a route is usable is decided by the gateway right before it sends; compare the times with the wall clock on your side.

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

`series` holds one entry per kept series, newest `cache_since` first. One conversation can hold several: a subagent kind beside the main agent under `sub = "keepalive"`, or an old and a new series after the first `system` block changed. Every field is always present, `routes` included (it may be an empty array); within `routes`, only `credential` and `limited` are omitted when they do not apply. Field names mean what they mean in the `request` notice of [`/llm-gateway/events`](#get-llm-gatewayevents) and in `denials` of [`/llm-gateway/usage`](#get-llm-gatewayusage).

| Field | Meaning |
|---|---|
| `prefix` | The series: the hash of the first `system` block, matching `prefix` in the notices |
| `ns` / `model` | The namespace and the resolved model the last real request went through |
| `route` | The route the last real request used (the notices carry the same value in `credential`). Resends go out only while it is usable |
| `cache_notice` | The name of the last lifetime promised for this series, matching `of` in `cache_expired`. `null` for a kept request written before the field existed |
| `cache_expires_at` | When the gateway treats the cache as gone: the last send plus one hour, minus a 30-second margin. 30 seconds earlier than `cache_expires_at` in the notices |
| `cache_since` | Where the chain starts: the last real request, moved to a resend's time when that resend came back `written` |
| `cache_count` | Resends sent so far (0 right after a real request) |
| `next_keepalive_at` | When the next resend is actually scheduled. After a resend was skipped because the route was down, this is the rescheduled time |
| `cache_until` / `cache_until_count` | How far resends can carry the cache, and how many the chain sends in total (the same projection as the notices) |
| `routes` | The routes this series' `ns` and `model` try, in the order they are tried, each `{route, credential?, limited?}`. `credential` is the credential name and is absent for a route without one (relay). `limited` appears only while the route carries a limit mark that applies to this `model`; `until` is when it becomes a candidate again (the later one if several apply). Busy and `org_not_allowed` marks are not listed here; `denials` in usage has them |

`routes` is drawn from **this unit's** current configuration (which routes, in what order, with which `credential`) and its marks (`limited`, which a sibling unit may not share). Every other field comes from the kept requests, which all units sharing the directory read alike. `routes` is empty only when no route in that namespace serves that model any more.

`{"session_id":"…","series":[]}` with 200 means the gateway is resending nothing for that conversation. The gateway knows only what it keeps, so it cannot tell an unknown conversation from one in a namespace without a `keepalive` strategy, a single call without tools, a paused one, or one whose cache or `keepalive_horizon` ran out. It is a state, not an error.

**The kept body is never included** — only ids, names, times and counts. Bodies are seen only through `dump`. A request still in flight is not reflected: the kept request is written after its response has been read in full, so ask after the turn has closed.

### `GET /llm-gateway/sessions`

Lists every conversation that has a kept series, each in the shape above, ordered by the `cache_since` of its newest series.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `ns` | absent | Keep only the series that went through this namespace; a conversation left with none drops out |

```bash
curl -sS --unix-socket "$SOCK" 'http://localhost/llm-gateway/sessions?ns=personal'
```

```json
{"sessions":[{"session_id":"0f3c6d1a-…","series":[{…}]}, …]}
```

Any unit sharing the keepalive directory gives the same list, except for `routes`, which each unit draws from its own configuration and marks.

## Re-authorization (login)

Endpoints for redoing OAuth from a browser once a refresh token has expired (DR-0023). **Only `claude_oauth` credentials** are covered; for `codex_oauth` the page points you at the CLI instead.

No extra authentication is placed here. The only thing that can be written is a token that passed a genuine authorization — it is not an endpoint for writing arbitrary values. Interception is prevented by state (CSRF) + PKCE + single-use TTL (10 minutes).

### `GET /llm-gateway/login`

An HTML page listing the credentials in the configuration. Each `claude_oauth` row has only a "Log in" link to its credential-specific page. Each `codex_oauth` row shows the CLI command to run.

```bash
open http://127.0.0.1:8402/llm-gateway/login
```

### `GET /llm-gateway/login/{name}/start`

Creates a state and a PKCE verifier, holds them in memory, and returns an HTML page for that credential. The page shows the credential name, an Anthropic authorization link that opens in a new tab (the same URL also sits in a read-only field with a Copy button, for pasting into another browser profile), short instructions, and the code-paste form. After approval, copy the `code#state` shown by the Anthropic console, return to the original page, paste it, and save.

An unconfigured name returns 404, and a credential that is not `claude_oauth` returns 400.

### `POST /llm-gateway/login/{name}`

The receiving end of the paste flow. Send `application/x-www-form-urlencoded` with a `code` field holding `code#state` (or a bare code with no `#`).

```bash
curl -sS http://127.0.0.1:8402/llm-gateway/login/personal \
  --data-urlencode 'code=<code>#<state>'
```

On success it returns HTML saying "Credential `<name>` was updated." An empty string, input missing either half of the `#`, or an expired or already-used state returns 400.

Saving goes through the same path as the CLI login (it takes the credential lock and writes back on top of what exists), so it never fights with the background refresh.

### Logging in again checks the account

When you log in again to a credential that is already saved (from the web page or with `llm-gateway login` on the CLI), the login is refused without saving if the approved account differs from the saved one. Even if you approve another account in the browser by mistake, the saved `<name>.json` stays unchanged.

- The fields compared are the email (`claude_oauth` / `codex_oauth`) and, for `codex_oauth`, the `account_id`. Emails are compared case-insensitively. A field with no value on either the saved side or the new side is not compared
- When the login is refused, the error shows both the saved account and the account you just approved (on the web, on the failure page). Approving again with the saved account goes through
- To switch a credential to another account, delete that credential's file (`<store>/<name>.json`) and log in again. There is no option to force an overwrite
- A first login to a name that has no file yet is not checked

## Making changes take effect

A running unit rereads each input on a different trigger. What to do after changing one:

| Input | Reread when | What to do |
| --- | --- | --- |
| Credentials (`<store>/<name>.json`) | The mtime is watched periodically and the file reread when it changed (`[discovery] watch_secs`) | Nothing |
| Key ring (`keys_file`) | Every JWT verification stats it and rereads it when the mtime changed | Nothing (effective from the next request) |
| Automatic keys (`<[stats] dir>/jwt-keys/<ns>.jwks.jsonl`) | The same; the gateway itself writes them | Do not edit them by hand |
| Callers' keys (`[callers.<name>] jwks_url`) | At start, on `daemon reload`, every 10 minutes, and on an unknown `kid` or stale keys (at most every 30 seconds per URL) | Publish a new key in the JWKS before signing with it |
| Configuration file (including its `extends` bases) | Only when told to by `daemon reload` | `llm-gateway daemon reload <unit>\|--all` |

The configuration file alone is not watched: watching would pick up a half-saved file, or a moment where an `extends` base is rewritten but the file deriving from it is not yet. Say it is finished with `daemon reload`. Some fields are taken when the unit starts and cannot change on a reload; changing them needs a restart (see `daemon reload`).

## CLI commands

```
llm-gateway <command> [options]
```

| Command | What it does | Matching endpoint |
| --- | --- | --- |
| `daemon` | The gateway processes of this installation (registry and running) | — |
| `service` | Registration with the operating system (the supervisor alone) | — |
| `upstream status` | Upstream service status (asks a running unit) | `/llm-gateway/status` |
| `check` | Read and verify the configuration (without starting) | — |
| `models` | List the models written in the configuration | — |
| `usage` | Usage per route (asks a running unit) | `/llm-gateway/usage` |
| `stats` | Token counts and USD per credential × model × day | `/llm-gateway/stats` |
| `dump` | Dump request / response bodies to disk for a limited time (asks a running unit). `dump diff` lists where two bodies differ, locally | — |
| `login` | Authorize in a browser and save to `<name>.json` | `/llm-gateway/login` |
| `version` | What is installed, what is running, and whether they differ | `/llm-gateway/version` |

Results are JSON (JSONL when following), errors are JSON on stderr with a non-zero exit, and only the help is text — printed even with no arguments (DR-0028).

`usage`, `stats` and `upstream status` read the unit through its [operations socket](#the-operations-socket-server-unix), not `[server] listen`, so they need no caller key on a unit with `[callers]`. When the socket cannot be reached they fail with `unit_unreachable` and do not fall back to TCP; a unit still running a version that does not open the socket needs updating and `daemon restart`.

### `daemon` — running the units

A **unit** is one configuration file. It is registered under a name in `$XDG_STATE_HOME/llm-gateway/daemon/units/<name>.toml`, and pointed at by that name from then on. A unit holds the path of its configuration file and the path of the binary to run (`[server] binary_path`, defaulting to whatever registered it).

| Command | What it does |
| --- | --- |
| `daemon run [unit]` | Run one unit in the foreground |
| `daemon supervise` | Run the supervisor in the foreground (it holds the registered units) |
| `daemon add <config>` | Register a configuration file as a unit (`--name <name>`) |
| `daemon remove <unit>` | Drop a unit from the registry |
| `daemon list` | List the registered units |
| `daemon start\|stop\|restart <unit>\|--all` | Ask the supervisor to move them |
| `daemon status [<unit>]\|--all` | How they are doing (`running` / `pid` / `version` / `events.dropped` / `dump` for running dumps / `restarts` / `last_exit` / `port`) |
| `daemon reload <unit>\|--all` | Have the units reread their configuration file (no restart) |
| `daemon log [<unit>]\|--all` | Show what they wrote (`--follow` to keep reading) |

`start` / `stop` / `restart` / `status` / `reload` ask the supervisor. If it is not running they refuse with `supervisor_not_running` rather than starting a child themselves — otherwise there would be no telling who owns the process. `restart --all` goes one at a time, waiting for `/llm-gateway/healthz` before moving on.

One supervisor runs per state directory. A second `daemon supervise` (say, typed in a terminal while the registered service is running) refuses with `supervisor_already_running` and exits non-zero, without touching the running supervisor, its socket, or its units: `daemon status` asks the running one, and `service stop` stops the registered one. A supervisor that died leaves its socket file behind; the next one clears it and comes up.

`port` says who holds the unit's listen port: `{listen, held, pids, foreign}`. `held` is whether something is listening there, `pids` the processes holding it (looked up with `lsof`; `null` when they cannot be named, empty when nobody holds it), and `foreign` is `true` when the holder is not the supervisor's current child (`null` when a child is running but the holder cannot be named). A supervisor that died by SIGKILL leaves its children behind, still holding their ports; the next supervisor does not adopt or kill them, so the new child keeps failing to listen, and `last_exit` names the holder. Folding them is a manual step: see the [runbook](./runbooks/supervisor-orphan-children.md). Units whose listen address cannot be read carry no `port`.

#### `daemon reload <unit>|--all`

Has running units reread their configuration file. The unit is not taken down, so what it has learned while running stays: which conversation is bound to which route, and each route's lockouts and quota observations (for routes whose name, credential, and provider are the same before and after). Without a name or `--all` it refuses.

- The supervisor first rereads the registry, then relays to the units pointed at. A unit takes the request on a control socket only the supervisor connects to (`$XDG_STATE_HOME/llm-gateway/daemon/control/<unit>.sock`)
- The unit reads the whole configuration the way `llm-gateway check` does (folding `extends`, through validation) and swaps it in only if that passes. If it cannot be read or fails validation, nothing is swapped and the unit keeps running the previous configuration
- Requests already running finish with the configuration they started with; the new one applies from the next request
- After swapping, the unit refetches the model lists over the new routes before answering (for up to 30 seconds). If some route could not be asked, the swap has still happened: the answer is `ok: true` with `warnings`
- `--all` keeps reloading the other units when one fails, and lists every result. If any unit is `ok: false`, the exit status is non-zero (the answer goes to stderr)

```
$ llm-gateway daemon reload --all
{"supervisor_version":"…","units":[{"unit":"stable","ok":true},{"unit":"unstable","ok":false,"error":{"kind":"restart_required","message":"[server] listen changed (127.0.0.1:11301 -> 127.0.0.1:11303); these are fixed when the unit starts, so the configuration was not reloaded. restart the unit to apply them","fields":["[server] listen"]}}]}
```

| `error.kind` | Meaning | The unit's configuration |
| --- | --- | --- |
| `invalid_config` | The configuration cannot be read or fails validation (`message` is what `check` says) | Unchanged |
| `restart_required` | A field taken at start changed (listed in `fields`), or the running version has no control socket | Unchanged |
| `not_running` | The unit is not running (it reads its configuration when it starts) | — |
| `no_answer` | The unit did not answer within 45 seconds; see `daemon log` for whether it reloaded | Unknown |
| `unreachable` | The control socket could not be reached | Unchanged |
| `bad_answer` | The unit's answer could not be read (`message` carries at most its first 200 bytes) | Unknown |

Fields a reload cannot change (use `daemon restart`): `[server]` `listen` / `binary_path` / `disabled` / `unix`, `[store]`, `[stats]`, `[discovery]`, `[webhook]`, `[status]`, `routes.<name>.status_source`, `[upstreams]`, `[secret_store]`, `[secrets]`, `[ratelimit]`. The `message` shows the old and new values (`[webhook]` / `[upstreams]` / `[secrets]` may hold secrets, so only the field is named).

### `dump` — dumping bodies for a limited time

Asks a running unit to write the request and response bodies passing through one namespace to disk, **for a limited time** (DR-0038; the general design is the claude-rules-personal reference `proxy-dump-design`). It is a temporary tool for checking the prompt cache or for seeing what the upstream actually returned, not continuous observation. Starting and stopping are never written to the configuration file; the request travels the same path as `daemon reload` (CLI → supervisor → the unit's control socket). Without a running supervisor it is refused with `supervisor_not_running`.

| Command | What it does |
| --- | --- |
| `dump start --ns <ns> [--timeout <duration>] [--max-bytes <n>] [--store raw] [--label <k>=<v>]... [--follow [--embed bodies [--no-persist]]]` | Start one series for that namespace, from now, for `--timeout`. Answers with the `dump_id` and the directory. With `--follow` it stays connected and streams the `index.jsonl` lines instead |
| `dump stop <dump_id>` | Stop that series without waiting for its time. Succeeds even if the series has already stopped, returning why it stopped. An unknown id is `unknown_dump` |
| `dump list [<selector>]...` | The unit's series, including stopped ones, those waiting to be deleted and those left from before a restart. Everything without a selector; `state=active` for the running ones only |
| `dump prune --dump-id <id>\|<selector>...` | Delete series, directory and all. A running series is stopped with `stop` first. Without `--dump-id` or a selector nothing is deleted (the help is shown) |
| `dump diff <a> <b>` / `dump diff --kept <session_id> <b>` | Compare two request bodies that should share a prefix and list every place where they differ. Asks no unit and reads local files ([below](#dump-diff--listing-where-two-requests-that-should-share-a-prefix-differ)) |

Selectors are `state=active` / `state=stopped` and, over labels, `owner=kawaz` / `pr!=1234` / `owner` (the key exists). Label keys and values are 1 to 63 letters, digits, `-`, `_` or `.`, starting and ending with a letter or digit. Labels stay in `index.jsonl` in plain text; keep secrets out of them.

- **One `start` is one series.** The unit gives it a `dump_id` (UUIDv7); time limit, cap, labels, bytes written, and directory all belong to the series. Any number of series may overlap on the same namespace, and while they overlap, each request is written to every running series (and takes disk space in each). To extend, `start` again (the earlier series stops at its own time); to cut short, `stop <dump_id>`
- `--timeout` defaults to 5 minutes and is at most 24 hours (longer is `invalid_duration`). It takes the same format as durations in the configuration (`10m` / `1h`). The unit keeps the end time in memory, and `daemon restart` clears it (a unit comes up with nothing being dumped). A series from before the restart leaves only its directory and is listed with `state: "stopped"` (`reason` from the `stop` line of its `index.jsonl`, or `"interrupted"` when there is none); `stop` answers it as stopped, and `prune` removes it. A request past the end time is not written even if the timer is late
- `--max-bytes` caps the body bytes written to that series (the `*.body` files together; `index.jsonl` and the metadata json are not counted), 209715200 (200 MiB) by default. Once exactly that much is written, the series stops without waiting for the time. A request that would cross the cap is not written and the series stops; a response is written up to the cap, cut off there (`truncated: true`), and the series stops. A series that tries to write past the overall cap (2 GiB across all running series) or below the filesystem's reserved free space (1 GiB; the free space is measured again every 10 seconds) also stops. Why it stopped is the `reason` in `stop` / `list` and on the `stop` line of `index.jsonl`: `timeout` / `max_bytes` / `total_limit` / `fs_min_free` / `stop` (stopped by `stop` or `prune`) / `disconnected` / `lagged` / `error` (the dump could not write; forwarding goes on). A stopped series does not resume. At most `max_concurrency` (16 by default) series run at once, and a `start` beyond it is refused with `too_many_dumps`
- The request is **what the gateway received** (what the client set out to send; the same thing as Claude Code's api-request records). The gateway's rewrites (thinking display, the model alias and per-route name, cache strategy and lifetime, thinking turned into text on a crossing, `anthropic-beta` flags dropped by beta negotiation with the reason `default` / `learned` / `retry` in `headers` and `beta_dropped`) are not in the body; they appear in `request_rewrites` of each attempt's `*.<attempt>.response.json` (alias resolution and cache rewriting apply per route, so they are not on the request side). The response is **the raw bytes the upstream returned** (for SSE, the `event:` / `data:` lines as they were): before a route translates its dialect, before the gateway collects an SSE into one JSON for a client that did not ask for `stream`, and before it replaces an upstream refusal with its own error body, so it can differ from what the client received. When a request was retried on another route, every upstream answer is kept, each attempt in its own files (earlier attempts are not removed, and they count toward the cap)
- Headers go into the metadata json (`*.request.json` / `*.response.json`) as an array of `{name, value}` (repeated names stay as they were). Only secret headers (`authorization` / `proxy-authorization` / `x-api-key` / `cookie`) are dropped; every other header is kept
- Each series is one directory, `<stats dir>/dumps/<unit>/<ns>/<dump_id>/` (directory 700, files 600). `start` and `list` answer with the expanded absolute path (`dump_dir`). Because the id is a UUIDv7, `ls` lists series in the order they started
- Inside: `index.jsonl`; per request `<ts>-<seq>.request.json` (headers, the body's file name, and other metadata) and `<ts>-<seq>.request.body` (the received body as is); per upstream attempt `<ts>-<seq>.<attempt>.response.json` (status, headers, whether it streamed, `request_rewrites`) and `<ts>-<seq>.<attempt>.response.body` (the raw bytes; `attempt` counts from 1). `<ts>` is when the request was received (Unix ms) and `<seq>` is the unit's request number (the same as `seq` in `/llm-gateway/events` and `req` in the unit's log). Tell what a body is from `content-type` in the json; the extension does not change
- `index.jsonl` is an append-only log of events at each point in time of the series (`start` / `request_headers` / `request_body_end` / `upstream_connect` / `upstream_headers` / `upstream_body_end` / `upstream_close` / `response_headers_sent` / `response_body_end` / `transport_close` / `stop`). Every line has `ts` (Unix ms) and `seq`, and a line that closes an interval has `duration_ms`, so you can tell which wait made a request slow. `adopted` on `response_headers_sent` is the number of the attempt returned to the client (`null` when the gateway returned an error it made itself). Lines are written within a second of happening, so a request whose response never finished still has its `request_headers`. Use `index.jsonl` as the entry point and open only the request you are after; to watch live, `dump start --follow` or `tail -f index.jsonl`
- `--follow` stays connected and prints the `index.jsonl` lines to stdout, one JSON per line (the first is `start`). Ctrl-C closes the connection and the series stops with `disconnected`; if it stops on time or cap, the `stop` line is printed and the stream ends. A reader too slow for the unit's send buffer is cut off with `lagged`. Files are written with `--follow` too. `--embed bodies` also streams the metadata json (`{"event":"file","file":…,"content":{…}}`) and the bodies (`{"event":"body","file":…,"data_base64":"…"}`, one per written chunk); these lines are not written to `index.jsonl`. `--no-persist` (only with follow + embed) deletes the directory when the series stops (while it runs the files are still written, and the caps count them)
- **A series older than 48 hours is deleted on its own, directory and all** (measured from when it started, with the `cleanup_ttl` of the unit that started it; `delete_after` in the `start` answer and on the `start` line of `index.jsonl`. A sibling unit with a different setting sweeps by the series' own `delete_after`). The sweep runs when a unit comes up and on every `dump start`, over everything under `dumps/` (other units' directories included). Since `--timeout` is at most 24 hours, a running series is never deleted. The directory holds conversation content as is; do not paste it into a repository or anything public, and delete by hand whatever you copied out
- While a series runs, each line of `daemon status` and `/llm-gateway/self` carry `dump` (`dump_id`, namespace, `expires_at`, bytes written) per series. That is where a forgotten dump shows up
- Whether a request is written is settled when it is received. A request already in flight when the series starts is not written. A request refused by namespace authentication is not written. Once namespace authentication passes, `request_headers` is written before the body is read, and a body that is not valid JSON, broke off, or exceeded 64 MiB is still kept as received, with `error` (`invalid_json` / `truncated` / `too_large`) on `request_body_end` and `*.request.json`. The authentication pass-through (`/{ns}/{upstream}/{rest}`) is not covered
- The guards and defaults live in `[dump]` in the configuration (every key has a default, so the table may be left out): `default_timeout` (`5m`) / `default_max_bytes` (`209715200`) / `max_timeout` (`24h`, at most `cleanup_ttl`; `llm-gateway check` verifies it) / `max_total_bytes` (`2147483648`) / `fs_min_free` (`1073741824`) / `cleanup_ttl` (`48h`) / `max_concurrency` (`16`). A change through `daemon reload` applies to later `start`s; running series keep the values they started with. Starting and stopping cannot be written there. Whether a dump is running is not shown in `/llm-gateway/events` or `stats`

```
$ llm-gateway dump start --ns lab --timeout 10m --label owner=kawaz --unit unstable
{"unit":"unstable","ok":true,"dump_id":"019a1b2c-3d4e-7f80-9123-456789abcdef","dump_dir":"<stats dir>/dumps/unstable/lab/019a1b2c-3d4e-7f80-9123-456789abcdef","ns":"lab","timeout_ms":600000,"max_bytes":209715200,"store":"raw","labels":{"owner":"kawaz"},"started_at":1792000000000,"expires_at":1792000600000,"delete_after":1792172800000,"concurrency":{"limit":16,"active":1},"storage":{"active_used_bytes":0,"active_requested_bytes":209715200,"total_available_bytes":2147483648,"total_limit_bytes":2147483648,"fs_min_free_bytes":1073741824,"fs_free_bytes":53687091200,"fs_checked_at":1792000000000}}
$ llm-gateway dump list state=active --unit unstable
{"unit":"unstable","ok":true,"dumps":[{"dump_id":"019a1b2c-3d4e-7f80-9123-456789abcdef","dump_dir":"…","ns":"lab","state":"active","reason":null,"labels":{"owner":"kawaz"},"started_at":1792000000000,"expires_at":1792000600000,"delete_after":1792172800000,"stopped_at":null,"bytes_written":1234567}]}
$ llm-gateway dump stop 019a1b2c-3d4e-7f80-9123-456789abcdef --unit unstable
{"unit":"unstable","ok":true,"dump_id":"019a1b2c-3d4e-7f80-9123-456789abcdef","dump_dir":"…","ns":"lab","state":"stopped","reason":"stop","stopped_at":1792000312000,"bytes_written":1234567}
$ llm-gateway dump prune owner=kawaz --unit unstable
{"unit":"unstable","ok":true,"pruned":["019a1b2c-3d4e-7f80-9123-456789abcdef"]}
```

Every answer starts with `unit` and `ok`, as `daemon reload` does; a refusal is `ok: false` with `error.kind`, printed to stderr with a non-zero exit status. The `start` answer is the series' id and directory, the parameters as applied (defaults filled in), and a snapshot of concurrency (`concurrency`) and capacity (`storage`: bytes used and requested by running series, the overall limit, the filesystem's free space). The capacity figures help you notice that you are stacking too many dumps; they do not guarantee that writes will succeed. Times are Unix milliseconds.

| `error.kind` | Meaning |
| --- | --- |
| `unknown_namespace` | The namespace is not in the running configuration |
| `invalid_namespace` | The namespace name cannot be a directory name (anything other than letters, digits, `.` `_` `-`, or a leading `.`) |
| `unknown_dump` | The unit does not know the `dump_id` (neither in memory nor in its directory) |
| `too_many_dumps` | Running series have reached `max_concurrency` |
| `invalid_duration` | `--timeout` is zero or longer than `max_timeout` (24 hours by default) |
| `bad_request` | `--max-bytes` is zero, `--store` is not `raw`, `--no-persist` without follow + embed, a label or selector that cannot be read, `prune` without `--dump-id` or a selector, or the unit's or supervisor's version does not know `dump` (for the supervisor, restart it) |
| `dump_dir_unwritable` | The series directory could not be made |
| `not_running` / `restart_required` / `unreachable` / `no_answer` / `bad_answer` / `unknown_unit` | The supervisor could not hand the request to the unit (same as the `daemon reload` table; `restart_required` means a version without a control socket is running) |
| `supervisor_not_running` / `unit_required` / `no_units` / `unknown_unit` | The CLI could not settle where to ask, or could not reach the supervisor (`unit` is absent when no unit was settled; `unit_required` carries the registered names in `units`) |

#### `dump diff` — listing where two requests that should share a prefix differ

Compares two request bodies from a dump, or one body and a keepalive copy (DR-0027), and lists **every** place where they differ, in the order of the prompt cache prefix (`tools` → `system` → `messages`). The prompt cache cannot read past a single difference, so it does not stop at the first one. It is a tool for finding out why a `--resume --fork-session` fork does not read its parent's cache. It asks no unit and only reads local files.

```
llm-gateway dump diff <a> <b>
llm-gateway dump diff --kept <session_id> [--prefix <prefix>] [--unit <name>] <b>
```

- `<a>` and `<b>` are request bodies as JSON files (such as a dump's `<ts>-<seq>.request.body`). Put the one sent first (the parent) as `<a>`
- `--kept <session_id>` makes that conversation's keepalive copy `<a>`. Copies are read from `keepalive/` under the unit's `[stats]` directory (which unit is `--unit`, or the only registered one; sibling units share the directory). If the conversation has more than one series it is refused with `prefix_required`, listing `{prefix, ns, model}` in `series`; pick one with `--prefix`. Without a copy it is `no_kept_copy`
- Left out before comparing: `cache_control` and the top-level `model`. A string content (and `system`, and a tool_result's content) counts the same as a single text block. Top-level fields other than `tools` / `system` / `messages` (`max_tokens` / `thinking` / `metadata` / `safeguards` and so on) are listed per field as `params` and are not counted as a prefix position
- Values that differ only in key order are differences too (`key_order: true`), since the cache compares bytes
- **The conversation itself is never printed.** Only positions (section, message / block / tool number, role), kinds, field names (including the keys of a tool_use `input`), types, sizes and hashes (the first 12 hex digits of SHA-256). It does not add a way to show the body of a kept copy (DR-0042 decision 1)
- A kept copy is what the gateway **sent** upstream; a dump is what it **received**. Comparing one with the other shows the gateway's rewrites (model, thinking display and thinking turned into text, cache lifetimes) as differences. The input line of the dumped side carries `request_rewrites` of the last attempt of that request, and the summary line says so in `note`
- The exit status is 0 whether or not they differ (non-zero only when they could not be compared, with the error as JSON on stderr)

The output is JSON Lines: two input lines (`record: "input"`, `side: "a"` / `"b"`, `form: "received"` / `"sent"`), one line per difference (`record: "difference"`), and a summary line at the end (`record: "summary"`).

| `kind` of a difference | Meaning |
| --- | --- |
| `count` | The number of tools / system blocks / messages differs (the number is the shorter length, the first position past it) |
| `role` | Messages at the same number have different roles (blocks are not compared) |
| `block_count` | Messages at the same number have a different number of blocks. Adds the block types and sizes of each side, and the comparison of the text blocks' text joined together (`text_joined`: `same` = only the split differs / `same_apart_from_whitespace` / `different`) |
| `block_type` | Blocks (tools) at the same number have a different `type` |
| `fields` | Blocks / tools of the same type, or a message's fields other than role and content (such as `output_config` of a role:system message), differ. `fields` lists the paths that differ and each side's shape (`type` / `bytes` / `len` for arrays and objects / `text_bytes` for strings). Strings also get the length of the common start and end (`common_prefix_bytes` / `common_suffix_bytes`). Up to 16 fields per place |
| `value` | A `params` field differs |

In the summary line, `first_difference` is the first position that differs in cache order (`params` excluded; `null` when all match), `matched_prefix` says whether `tools` / `system` match (`true` / `false`) and how many messages match from the start and their size, and `identical_messages` counts messages that match at the same number (whether or not they are contiguous).

```
$ llm-gateway dump diff --kept <parent conversation id> --unit unstable <body of the fork's request>
{"record":"input","side":"a","form":"sent","source":"kept","session_id":"…","prefix":"7b8d6b3c","ns":"personal","model":"claude-opus-5-5","bytes":4433896}
{"record":"input","side":"b","form":"received","source":"file","path":"…","bytes":4437343}
{"record":"difference","section":"messages","message":173,"role":"assistant","kind":"fields","block":1,"fields":[{"path":"input.commands","a":{"type":"string","bytes":222,"text_bytes":212},"b":{"type":"array","bytes":209,"len":1}}],"a":{"type":"tool_use","bytes":699,"hash":"baa717967b36"},"b":{"type":"tool_use","bytes":682,"hash":"4060a35b5dc5"}}
{"record":"difference","section":"messages","message":785,"role":"user","kind":"block_count","a":{"blocks":1,"types":["tool_result"],"bytes":[130]},"b":{"blocks":2,"types":["tool_result","text"],"bytes":[130,37]},"text_joined":"different"}
{"record":"summary","identical":false,"differences":12,"tools":{"a":15,"b":15},"system":{"a":3,"b":3},"messages":{"a":916,"b":917},"first_difference":{"section":"system","block":0},"matched_prefix":{"tools":true,"system":false,"messages":1,"message_bytes":117620},"identical_messages":911,"note":"…"}
```

| `error.kind` | Meaning |
| --- | --- |
| `body_unreadable` | A body file cannot be read, or is not a JSON object |
| `no_kept_copy` | There is no copy of that conversation (and `--prefix`). Only conversations kept alive have one, and it goes away when the series ends |
| `prefix_required` | The conversation has more than one kept series (candidates in `series`) |
| `unit_required` / `no_units` / `unit_config_unreadable` | The unit whose directory `--kept` reads cannot be chosen, or its configuration cannot be read |

### `auth` — keys and tokens for `jwt` namespaces

Everything is printed to stdout; nothing is saved. `token` reads the configuration and signs with the automatic key the gateway replaces. `keygen` / `jwks` / `sign` are tools for keys you make yourself and do not read the configuration. Appending to the key ring (`keys_file`) is up to you, with `>>`. The key ring is read from a file (`--key <file>`) or from stdin (`--key -`, the default).

```bash
llm-gateway auth token --config ~/.config/llm-gateway/config.toml --ns claude --sub kawaz-mbp   # a one-hour JWT on one line, signed with the automatic key
```

- `token [--config <path>] --ns <ns> --sub <subject> [--ttl <duration>] [--kid <kid>]`: prints one JWT signed with the namespace's newest automatic key. On failure it exits non-zero and prints nothing to stdout. It writes nothing (only the daemon makes keys). `--ttl` defaults to 1 hour and is refused beyond the key's `max_token_ttl` or `max_ttl`. The namespace's `iss` / `aud`, when written, are put in the token. While there is no automatic key yet (no unit has started, or the file cannot be read) it signs with the `keys_file` key named by `--kid` (capped by `max_ttl`), and without `--kid` it refuses. Once there is an automatic key, `--kid` is not used. `--config` defaults to `$XDG_CONFIG_HOME/llm-gateway/config.toml`

As Claude Code's `apiKeyHelper` (`settings.json`):

```json
{
  "apiKeyHelper": "llm-gateway auth token --config ~/.config/llm-gateway/config.toml --ns claude --sub kawaz-mbp",
  "env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:11300/ns-claude", "ANTHROPIC_AUTH_TOKEN": ""}
}
```

Claude Code calls the helper again once the JWT is past `exp - 30s`, so it never sends an expired token. `ANTHROPIC_AUTH_TOKEN` takes precedence over the helper and also works from the parent process's environment, so override it with an empty string (`docs/findings/2026-10-06-api-key-helper.md`).

For the codex CLI, put the same command in `[model_providers.<id>.auth]` `command` / `args` ([Pointing the codex CLI at the gateway](#pointing-the-codex-cli-at-the-gateway)).

```bash
llm-gateway auth keygen --kid claude-mbp-2026-09 >> ~/.config/llm-gateway/keys/claude.jwks.jsonl   # append one line to the key ring
chmod 600 ~/.config/llm-gateway/keys/claude.jwks.jsonl                                              # when the file is new
llm-gateway auth jwks --key ~/.config/llm-gateway/keys/claude.jwks.jsonl                            # public keys only, as a JWKS
llm-gateway auth sign --key ~/.config/llm-gateway/keys/claude.jwks.jsonl --kid claude-mbp-2026-09 --sub kawaz-mbp --ttl 180d   # one JWT on one line
```

- `keygen [--kid <kid>]`: prints an Ed25519 key pair as one JWK line (`{"kty":"OKP","crv":"Ed25519","kid":…,"d":…,"x":…}`). The kid defaults to today's date and four random hex digits
- `jwks [--key <jwks.jsonl|->] [--kid <kid>]`: prints the key ring's public keys only, as `{"keys":[…]}` (no `d`) on one line. `--kid` narrows it to one key (a kid not in the key ring is an error)
- `sign [--key <jwks.jsonl|->] [--kid <kid>] --sub <subject> --ttl <duration> [--iss <iss>] [--aud <aud>]...`: signs with the private key on the `--kid` line of the key ring. Without `--kid`, a one-line key ring uses that line and a longer one is an error. `iat` is now and `exp` is now + ttl; `--ttl` takes the same format as `max_ttl`. The namespace's `max_ttl` is checked by the gateway, not here (the configuration file is not read)

### `version` — installed against running

`--version` prints one line: the version of the CLI you just ran. `version` prints JSON, because there are two more versions worth knowing and they can disagree: what is **on disk** (asked of the binary with `--version`, so what comes up next) and what is **running** (asked of the live process, so what is being served right now).

```bash
llm-gateway version
{"cli":"0.44.0",
 "supervisor":{"running":"0.43.7","on_disk":"0.44.0",
               "binary_path":"/opt/homebrew/bin/llm-gateway","restart_needed":true},
 "units":[{"unit":"stable","running":"0.43.7","on_disk":"0.44.0",
           "binary_path":"/opt/homebrew/bin/llm-gateway","restart_needed":true}]}
```

`binary_path` is the file whose `--version` was read, because a version alone does not say which of several installed binaries to replace. `restart_needed` is true only when both versions are known and differ. A `null` means nobody could answer — the supervisor is not running, the binary is gone, or an older build without `/llm-gateway/version` is up — and that is not a reason to restart anything. `supervisor` is null when nothing is registered with the operating system.

### `service` — registering with the operating system

What is registered is the supervisor (`daemon supervise`) alone. Which units it holds is the registry's business, not the operating system's.

| Command | What it does |
| --- | --- |
| `service register` | Register the supervisor (launchd on macOS, systemd `--user` on Linux) |
| `service unregister` | Take it off again |
| `service start` / `stop` | Start or stop the registered supervisor |
| `service status` | Whether it is registered, whether it runs, and what it holds |
| `service log` | Show what the supervisor wrote (`--follow` to keep reading) |

`register --dry-run` prints the unit file it would write and the commands it would run, and touches nothing. The Linux side is written but unverified (there is no systemd here).

`register` settles on the same shape however many times it is run: it does nothing when the same unit is already loaded (`changed: false`), and swaps the unit in place when it differs (`changed: true`). The binary it bakes in is the stable place on PATH that points at this same binary (`/opt/homebrew/bin/llm-gateway` and the like); with no such place it bakes in the running binary and adds a `warning` (`--executable <path>` names one).

`register` also stops when the unit it would replace pins a different `XDG_STATE_HOME` / `XDG_CONFIG_HOME` than this shell resolves (the supervisor would otherwise come up looking at other directories, and nothing would say so). It exits non-zero with `error.kind` `environment_drift`, a `drift` list of `{key, from, to}` (`null` means unset) and the same difference in `message`; `--force` swaps anyway. Only these two variables stop it: a different binary path is still swapped silently. `--dry-run` never stops and shows the same list as `drift`.

The migration steps are in the [runbook](./runbooks/2026-09-09-migrate-launchd-to-service.md).

Options:

| Option | Applies to | Meaning |
| --- | --- | --- |
| `--config <path>` | `check` / `models` / `daemon add` / `login` | Only the commands that take a configuration file itself |
| `--unit <name>` | `usage` / `stats` / `upstream status` / `dump` | Which running unit to ask (the only one, if only one is registered). For `dump diff --kept`, whose directory holds the kept copies |
| `--ns <ns>` | `dump start` (required) | The namespace |
| `--timeout <duration>` | `dump start` | How long to dump from now (`10m` / `1h`; 5 minutes by default, 24 hours at most) |
| `--max-bytes <n>` | `dump start` | Cap on bytes written to that series; it stops on reaching it |
| `--store raw` | `dump start` | Keep bodies as the bytes on the wire (`raw` is the only value) |
| `--label <k>=<v>` | `dump start` | Free kv on the series (selectors for `list` / `prune`). Repeatable |
| `--dump-id <id>` | `dump prune` | A series to remove. Repeatable |
| `--kept <session_id>` | `dump diff` | Compare with that conversation's keepalive copy as `<a>` |
| `--prefix <prefix>` | `dump diff --kept` | Which kept series to use, when the conversation has more than one |
| `--embed bodies` | `dump start --follow` | Include the bodies in the streamed lines |
| `--no-persist` | `dump start --follow --embed bodies` | Stream only, keep nothing |
| `--name <name>` | `daemon add` | Name of the unit (default: the configuration file name without its extension) |
| `--all` | `daemon` start/stop/restart/status/log | Everything that is registered |
| `--follow` | `daemon log` / `service log` / `dump start` | Keep printing as more is written (with `dump start`, stay connected and stream the `index.jsonl` lines) |
| `--dry-run` | `service register` | Print what would happen instead of registering |
| `--force` | `service register` | Swap the unit in even when the pinned `XDG_STATE_HOME` / `XDG_CONFIG_HOME` differ from what this shell resolves |
| `--executable <path>` | `service register` | The binary to bake in (default: the stable path on PATH pointing at this same binary) |
| `--refresh` | `usage` / `upstream status` | Read again before showing (with `usage` this consumes a little) |
| `--days <N>` | `stats` | The last N days (default: 7, `0` for everything) |
| `--by origin` | `stats` | Split the breakdown by who sent the request (`main` / `sub` / `keepalive` …) |
| `--type <type>` | `login` | `claude_oauth` or `codex_oauth` |
| `--help`, `-h` | all commands | Show help |
| `--version` | — | Show the version |

Environment variables:

| Variable | Meaning |
| --- | --- |
| `LLM_GATEWAY_LOG` | Log verbosity (default: `info`) |
| `XDG_CONFIG_HOME` | Default location for the configuration |
| `XDG_STATE_HOME` | Default location for credentials, the unit registry, and logs |
